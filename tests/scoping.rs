//! **Need-to-know scoping: filter before rank.** `STRATEGY-2026-2029.md` C3.
//!
//! The claim under test is not "forbidden rows are not returned" — that is easy and a post-filter
//! achieves it. The claim is *"a redacted result never influences a score it should not"*, and the
//! way to test it is a **differential**: build a graph, run the same query through a lens that can
//! see a sensitive node and one that cannot, and require that the rows the second lens IS entitled
//! to come back with **identical scores and identical order**.
//!
//! A post-filter fails that immediately, in ways that have nothing to do with which rows appear:
//! the hidden node still seeds the graph expansion, still counts toward its neighbours' centrality,
//! and still moves BM25's IDF and average document length.

use std::collections::BTreeMap;
use std::path::Path;

use lore::ask::{recall_with_lens, recall_with_plan};
use lore::intent::RetrievalPlan;
use lore::lens::{Lens, SCOPE_ATTR};
use lore::model::{Edge, EdgeKind, Node, NodeKind};
use lore::store::Store;

fn node(id: u128, kind: NodeKind, label: &str, body: &str, scope: Option<&str>) -> Node {
    let mut attrs = BTreeMap::new();
    if let Some(s) = scope {
        attrs.insert(SCOPE_ATTR.to_string(), s.to_string());
    }
    Node {
        id,
        kind,
        label: label.to_string(),
        body: body.to_string(),
        summary: String::new(),
        provenance: None,
        attrs,
        first_seen_ms: 1_000,
        last_updated_ms: 1_000,
        ingested_ms: 1_000,
    }
}

fn edge(from: u128, to: u128, kind: EdgeKind) -> Edge {
    Edge { from, to, kind, weight: 1.0, attrs: BTreeMap::new() }
}

/// A graph with a permitted decision, a **secret** decision, and a permitted node that only the
/// secret one links to. Built through `merge_records` so it goes down the real commit path.
fn graph(dir: &Path) -> Store {
    let mut store = Store::open(dir).unwrap();
    let nodes = vec![
        node(1, NodeKind::Decision, "use redb for the durable store", "redb storage engine decision", None),
        node(2, NodeKind::Decision, "rotate the signing key quarterly", "signing key rotation secret plan", Some("security")),
        node(3, NodeKind::Decision, "adopt cytoscape for the canvas", "canvas renderer decision", None),
        node(4, NodeKind::Implementation, "storage layer", "redb storage implementation", None),
    ];
    // 2 (secret) links to 1 and 4, so it inflates their centrality and can expand into them.
    let edges = vec![
        edge(2, 1, EdgeKind::Mentions),
        edge(2, 4, EdgeKind::Mentions),
        edge(1, 4, EdgeKind::Implements),
    ];
    store.merge_records(nodes, edges, Vec::new()).unwrap();
    store.save().unwrap();
    store
}

/// `(id, score)` pairs in returned order. `Evidence.id` is the `NodeId` rendered with `Display`,
/// so it is parsed back rather than compared as text — a test that matched on strings would pass
/// just as well if the rendering changed underneath it.
/// The same graph with the sensitive node and its edges **never added**.
///
/// This is the ground truth. "A redacted result never influences a score it should not" means a
/// scoped read of the full graph must be indistinguishable from an unrestricted read of a graph the
/// hidden node was never in — not merely that the restricted and privileged views agree on the rows
/// they share, which is a weaker claim and is *false* by design: the privileged caller's centrality
/// prior legitimately counts the hidden node's edges.
fn graph_without_the_secret(dir: &Path) -> Store {
    let mut store = Store::open(dir).unwrap();
    let nodes = vec![
        node(1, NodeKind::Decision, "use redb for the durable store", "redb storage engine decision", None),
        node(3, NodeKind::Decision, "adopt cytoscape for the canvas", "canvas renderer decision", None),
        node(4, NodeKind::Implementation, "storage layer", "redb storage implementation", None),
    ];
    let edges = vec![edge(1, 4, EdgeKind::Implements)];
    store.merge_records(nodes, edges, Vec::new()).unwrap();
    store.save().unwrap();
    store
}

fn scores(r: &lore::ask::RecallResult) -> Vec<(u128, f32)> {
    r.results.iter().map(|e| (e.id.parse().expect("an Evidence id is a NodeId"), e.score)).collect()
}

/// Whether the result set contains this node id.
fn has(r: &lore::ask::RecallResult, id: u128) -> bool {
    r.results.iter().any(|e| e.id == id.to_string())
}

#[test]
fn a_hidden_node_is_not_returned() {
    // The easy half, so a regression here is obvious.
    let dir = tempfile::tempdir().unwrap();
    let store = graph(dir.path());
    let lens = Lens::granting(["platform"]); // not "security"

    let r = recall_with_lens(&store, "signing key rotation", 10, &RetrievalPlan::baseline(), &lens);
    assert!(
        !has(&r, 2),
        "the secret decision was returned: {:?}",
        r.results.iter().map(|e| e.id.clone()).collect::<Vec<_>>()
    );

    // And the privileged lens does see it, so the query itself is not simply a miss.
    let privileged = Lens::granting(["security"]);
    let r = recall_with_lens(&store, "signing key rotation", 10, &RetrievalPlan::baseline(), &privileged);
    assert!(has(&r, 2), "the query does not reach the secret at all");
}

#[test]
fn a_scoped_read_is_indistinguishable_from_a_graph_without_the_hidden_node() {
    // THE property, and the reason it is stated this way rather than as "the two lenses agree":
    // the privileged caller's centrality prior *should* count the hidden node's edges, so the two
    // views legitimately differ. What must hold is that the scoped caller's numbers are a function
    // of the visible subgraph alone.
    //
    // A post-filter fails this on every count — the hidden node seeds the one-hop expansion, raises
    // its neighbours' centrality, and moves the BM25 corpus statistics.
    let full_dir = tempfile::tempdir().unwrap();
    let cut_dir = tempfile::tempdir().unwrap();
    let full = graph(full_dir.path());
    let cut = graph_without_the_secret(cut_dir.path());

    let restricted = Lens::granting(Vec::<String>::new()); // unscoped only — cannot see node 2
    let plan = RetrievalPlan::baseline();

    for query in ["redb storage engine", "canvas renderer", "decision", "storage"] {
        let scoped = recall_with_lens(&full, query, 10, &plan, &restricted);
        let truth = recall_with_plan(&cut, query, 10, &plan);
        assert_eq!(
            scores(&scoped),
            scores(&truth),
            "query {query:?}: a scoped read of the full graph differs from a read of a graph the \
             hidden node was never in — so the hidden node still influenced a score"
        );
    }
}

#[test]
fn the_privileged_view_legitimately_scores_higher_where_hidden_edges_exist() {
    // The other side of the same coin, asserted so the test above cannot be "passing" because the
    // lens does nothing. Node 2 links to 1 and 4, so a caller who can see it gets a larger
    // centrality prior on both — and that is correct, not a leak.
    let dir = tempfile::tempdir().unwrap();
    let store = graph(dir.path());
    let plan = RetrievalPlan::baseline();

    let restricted = recall_with_lens(&store, "redb storage engine", 10, &plan, &Lens::granting(Vec::<String>::new()));
    let privileged = recall_with_lens(&store, "redb storage engine", 10, &plan, &Lens::granting(["security"]));

    let r1 = scores(&restricted).into_iter().find(|(id, _)| *id == 1).expect("node 1 in scoped view");
    let p1 = scores(&privileged).into_iter().find(|(id, _)| *id == 1).expect("node 1 in full view");
    assert!(
        p1.1 > r1.1,
        "the privileged view should score node 1 higher — it can see an extra edge into it \
         ({} vs {})",
        p1.1,
        r1.1
    );
}

#[test]
fn hiding_a_node_does_not_cost_a_top_k_slot() {
    // If the filter ran after ranking, a hidden node that out-scored a permitted one would consume
    // a slot and the caller would get k-1 rows — and the gap itself is a signal.
    let dir = tempfile::tempdir().unwrap();
    let store = graph(dir.path());
    let restricted = Lens::granting(Vec::<String>::new());

    // The query has to be one where a *permitted* node is also relevant, or an empty result is the
    // correct answer rather than evidence of a stolen slot. "rotate the signing key" hits the
    // secret hardest; "storage" keeps a permitted node in play.
    let r = recall_with_lens(&store, "rotate the signing key for redb storage", 1, &RetrievalPlan::baseline(), &restricted);
    assert_eq!(r.results.len(), 1, "a hidden winner ate the only slot: {:?}", r.results);
    assert!(!has(&r, 2));

    // Sanity: the privileged caller's single slot goes to the secret, so the secret really does
    // out-score the permitted material on this query — otherwise the assertion above is vacuous.
    let privileged = recall_with_lens(&store, "rotate the signing key for redb storage", 1, &RetrievalPlan::baseline(), &Lens::granting(["security"]));
    assert!(has(&privileged, 2), "the secret does not win this query, so the test proves nothing");
}

#[test]
fn the_hidden_node_does_not_inflate_a_neighbours_centrality() {
    // The prior is ln(1+degree), and node 4 has three incident edges of which one comes from the
    // secret. A plain degree count would give two callers different scores for the same permitted
    // node, and the difference measures how much hidden material links to it.
    let dir = tempfile::tempdir().unwrap();
    let store = graph(dir.path());

    assert_eq!(store.graph.degree(4), 2, "node 4 is linked by both the secret and node 1");
    let restricted = Lens::granting(Vec::<String>::new());
    assert_eq!(
        store.graph.degree_where(4, |n| restricted.can_see(n)),
        1,
        "the visible degree must drop the edge from the hidden node"
    );
    // And the privileged view still counts it.
    let privileged = Lens::granting(["security"]);
    assert_eq!(store.graph.degree_where(4, |n| privileged.can_see(n)), 2);
}

#[test]
fn the_bm25_fallback_corpus_is_the_visible_corpus() {
    // No vector index, so recall takes the BM25 path — where `idf` is a function of the document
    // count and per-term document frequency, and the length normalisation divides by the corpus
    // average. All three ranged over every node before this change.
    let dir = tempfile::tempdir().unwrap();
    let mut store = graph(dir.path());
    // Drop the index so the lexical fallback is the path under test.
    store.index = lore::index::VectorIndex::new();
    assert!(store.index.is_empty(), "the fallback path needs an empty index");

    let cut_dir = tempfile::tempdir().unwrap();
    let mut cut = graph_without_the_secret(cut_dir.path());
    cut.index = lore::index::VectorIndex::new();

    let restricted = Lens::granting(Vec::<String>::new());
    let scoped = recall_with_lens(&store, "decision", 10, &RetrievalPlan::baseline(), &restricted);
    let truth = recall_with_plan(&cut, "decision", 10, &RetrievalPlan::baseline());
    assert!(scoped.degraded && truth.degraded, "both should report the degraded (no-index) path");

    assert_eq!(
        scores(&scoped),
        scores(&truth),
        "the hidden node moved IDF or the average document length"
    );
}

#[test]
fn the_freshness_redirect_never_hands_back_a_hidden_superseder() {
    // The most direct leak available: recall redirects a superseded node to the decision that
    // replaced it, and it is the *superseder's content* that gets returned.
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let nodes = vec![
        node(10, NodeKind::Decision, "use sled for the durable store", "sled storage decision", None),
        node(11, NodeKind::Decision, "use redb instead of sled", "redb supersedes sled, secret rationale", Some("security")),
    ];
    store
        .merge_records(nodes, vec![edge(11, 10, EdgeKind::Supersedes)], Vec::new())
        .unwrap();
    store.save().unwrap();
    assert_eq!(store.graph.superseder_of(10), Some(11), "the fixture must supersede");

    let restricted = Lens::granting(Vec::<String>::new());
    let r = recall_with_lens(&store, "sled durable store", 10, &RetrievalPlan::baseline(), &restricted);
    assert!(!r.results.is_empty(), "the permitted original should still be reachable");
    assert!(
        !has(&r, 11),
        "recall redirected to a superseder the caller may not see"
    );
    // The original stands, un-redirected. Documented consequence: this caller holds a staler
    // picture rather than none.
    assert!(has(&r, 10), "the original was withheld too: {:?}", r.results);

    // A privileged lens does get the redirect.
    let privileged = Lens::granting(["security"]);
    let p = recall_with_lens(&store, "sled durable store", 10, &RetrievalPlan::baseline(), &privileged);
    assert!(has(&p, 11), "the privileged caller lost the redirect");
}

#[test]
fn an_unrestricted_lens_is_indistinguishable_from_the_old_path() {
    // Gate 9: compliance must not change the free tool. `recall_with_plan` delegates to
    // `recall_with_lens` with an unrestricted lens, so the two must agree exactly — including on
    // the sensitive node, which an unrestricted caller is entitled to.
    let dir = tempfile::tempdir().unwrap();
    let store = graph(dir.path());
    let plan = RetrievalPlan::baseline();

    for query in ["redb storage engine", "signing key rotation", "canvas"] {
        let old = recall_with_plan(&store, query, 10, &plan);
        let new = recall_with_lens(&store, query, 10, &plan, &Lens::unrestricted());
        assert_eq!(scores(&old), scores(&new), "query {query:?} diverged under the default lens");
    }
}

#[test]
fn a_lens_that_sees_nothing_returns_nothing_rather_than_erroring() {
    // A real configuration — grant no scopes and hide unscoped nodes — not a mistake. "You may see
    // nothing here" is an answer.
    let dir = tempfile::tempdir().unwrap();
    let store = graph(dir.path());
    let blind = Lens::granting(Vec::<String>::new()).hiding_unscoped();
    let r = recall_with_lens(&store, "redb storage engine", 10, &RetrievalPlan::baseline(), &blind);
    assert!(r.results.is_empty(), "a blind lens returned {:?}", r.results);
}

/// Candidates used to be drawn from every memory and the hidden ones dropped after, so enough hidden
/// memories on a subject pushed out visible ones that matched it less closely.
#[test]
fn many_hidden_memories_do_not_crowd_out_a_visible_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let close = node(1, NodeKind::Decision, "retry policy", "retry policy", Some("mine"));
    let far = node(
        2,
        NodeKind::Decision,
        "failures",
        "what happens on failure: the retry policy, in full, with all of its many exceptions",
        Some("mine"),
    );
    let mut nodes = vec![close, far];
    nodes.extend((0..4_000u128).map(|i| {
        node(100 + i, NodeKind::Decision, "retry policy", &format!("retry policy {i}"), Some("theirs"))
    }));
    let vectors = nodes.iter().map(|n| (n.id, None)).collect();
    store.merge_records(nodes, vec![], vectors).unwrap();
    let lens = Lens::granting(["mine"]).hiding_unscoped();
    let found = recall_with_lens(&store, "retry policy", 5, &RetrievalPlan::baseline(), &lens);
    let mut ids: Vec<&str> = found.results.iter().map(|e| e.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["1", "2"]);
}
