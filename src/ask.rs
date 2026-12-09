//! Retrieval — "what do we already know about X?" (PLAN.md §5).
//!
//! Fuses a semantic signal (embedding ANN) with a recency signal, and falls back to a
//! lexical scan when no vector index is present (so the default build always answers, just
//! `degraded`). The full hybrid (semantic + graph-proximity + recency + centrality with the
//! supersession filter) is the MVP `Retriever`; this PoC ships the semantic+recency+lexical
//! core. Every result carries the provenance an agent can **cite**.

use serde::Serialize;

use crate::intent::RetrievalPlan;
use crate::model::{NodeId, NodeKind, Provenance};
use crate::store::Store;

/// Per-kind ranking prior (R1, PLAN.md §5.3). A recall query asks "what do we already *know*"
/// — the answer is a value node (a `Decision`/`Implementation`/`Turn`), not a code-graph atom.
/// Without this, a 1-token `Symbol` name (e.g. `create_invoice`) yields a sparse vector that
/// scores spuriously high against a short query and out-ranks the actual decision. Down-weight
/// (don't exclude): a query that genuinely is *about* a symbol/file still surfaces it, just
/// below a real memory of equal raw similarity.
fn kind_weight(kind: NodeKind) -> f32 {
    use NodeKind::*;
    match kind {
        Decision | Implementation => 1.0,
        DesignDoc => 0.9,
        Turn => 0.85,
        Concept => 0.8,
        Session => 0.65,
        Pattern | DebtSignal => 0.6,
        Repo | Module | Commit => 0.5,
        File | Manifest | Package | Framework | Tooling | DataSource | Person => 0.4,
        Symbol => 0.3,
    }
}

/// Whether a node belongs in the **semantic** candidate set. PLAN.md §5.1 ranks recall over
/// `Turn`/`Decision`/`Implementation` (chat + value) embeddings, not code atoms. A code
/// atom's embedding is a 1–2-token name bag — pure noise under `HashEmbedder` — so it must
/// not seed semantic recall (it floods "what did we decide" with `Symbol`s of coincidental
/// hash overlap). Code atoms still surface, but only the legitimate way: graph-expanded from
/// a real memory seed, or via an exact lexical name match. (When `localmodel` lands, R2 in
/// §5.3, this set can widen.)
fn is_semantic_memory(kind: NodeKind) -> bool {
    use NodeKind::*;
    matches!(
        kind,
        Decision | Implementation | Turn | Session | DesignDoc | Concept | Pattern | DebtSignal
    )
}

/// One ranked piece of recalled memory.
#[derive(Debug, Clone, Serialize)]
pub struct Evidence {
    pub id: String, // stringified u128 (JS-safe)
    pub score: f32,
    pub kind: String,
    pub label: String,
    pub snippet: String,
    /// Why this surfaced: `semantic` | `lexical` | `recency`.
    pub why: &'static str,
    pub provenance: Option<Provenance>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecallResult {
    pub query: String,
    /// True when no vector index was available and we fell back to a lexical scan.
    pub degraded: bool,
    pub results: Vec<Evidence>,
    /// The [`crate::intent::Intent`] this query was routed to, when intent routing ran. Absent
    /// on the baseline path, so the default build's wire JSON is unchanged byte for byte.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intent: Option<String>,
    /// Which tier classified it (`heuristic` / `onboard` / `systemone` / `explicit`). Absent on
    /// the baseline path. Present, it explains a ranking that looks surprising.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routed_by: Option<String>,
}

/// Truncate `body` to at most `n` chars, appending an ellipsis when clipped.
fn snippet(body: &str, n: usize) -> String {
    let s: String = body.chars().take(n).collect();
    if body.chars().count() > n {
        format!("{s}…")
    } else {
        s
    }
}

/// Build an `Evidence` entry for `id`; returns `None` if the node no longer exists.
fn evidence(store: &Store, id: NodeId, score: f32, why: &'static str) -> Option<Evidence> {
    let n = store.graph.get(id)?;
    // Return the distilled summary (T2) — a few tokens — not the full body; full detail is a
    // drill-down via `/v1/node/{id}`. Fall back to a body slice, then the label.
    // A file is labelled by its basename (the name index matches on it), but eight `main.rs`
    // are eight different files: show the repo-relative path, and a symbol's file beside it.
    let label = match (n.kind, n.attrs.get("path"), n.attrs.get("file")) {
        (NodeKind::File, Some(p), _) if !p.is_empty() => p.clone(),
        (NodeKind::Symbol, _, Some(f)) if !f.is_empty() => format!("{} ({f})", n.label),
        _ => n.label.clone(),
    };
    let snippet = if !n.summary.is_empty() {
        n.summary.clone()
    } else if !n.body.is_empty() {
        snippet(&n.body, 240)
    } else {
        label.clone()
    };
    Some(Evidence {
        id: id.to_string(),
        score,
        kind: format!("{:?}", n.kind),
        label,
        snippet,
        why,
        provenance: n.provenance.clone(),
    })
}

/// Recall the top-`k` memories for a free-text query.
///
/// Hybrid of two signals (PLAN.md §5): a **semantic** pass (embedding ANN + recency) and a
/// **graph-proximity** pass that expands the top semantic seeds one hop. The graph pass is
/// what surfaces the *answer* when the query only matches the *question* — e.g. "what
/// storage engine did we choose" lands on the user's question turn, then expands through its
/// session to the assistant's decision. Falls back to a lexical scan when no vector index
/// is present (so the default build always answers, just `degraded`).
///
/// Runs the **baseline plan** — the fixed pipeline, unchanged. To rank for a classified intent,
/// go through [`recall_with_plan`].
pub fn recall(store: &Store, query: &str, k: usize) -> RecallResult {
    recall_with_plan(store, query, k, &RetrievalPlan::baseline())
}

/// [`recall`], with the clock the **recency** signal is measured against supplied explicitly.
///
/// Exists for one caller: [`crate::context`], which must produce a pack that is byte-identical
/// whenever the graph is unchanged, so that a brief is safe to use as a cached prompt prefix.
/// A wall-clock `now` makes the blended score `w.semantic * sem + w.recency * rec` drift — every
/// `rec` decays by the same factor, which shrinks the recency term's contribution relative to the
/// semantic one, so two near-tied candidates can swap places purely because time passed. Rare,
/// but it is a real wall-clock dependence and it is the caller's to remove, not to hope about.
///
/// **Live query paths keep the wall clock** ([`recall`], `lore ask`, `memory.search`,
/// `GET /v1/search`): asking "what is recent" at 09:00 and at 17:00 *should* be able to differ.
/// It is only the continuity pack that wants a clock tied to the memory rather than to the
/// question.
pub fn recall_at(store: &Store, query: &str, k: usize, now_ms: i64) -> RecallResult {
    recall_with_plan_at(store, query, k, &RetrievalPlan::baseline(), now_ms)
}

/// [`recall`], but scored with an explicit [`RetrievalPlan`].
///
/// The plan supplies the fusion weights, the candidate-pool size, how many seeds get expanded,
/// and a per-kind bias applied **on top of** [`kind_weight`] — so a plan re-orders what the
/// baseline would have found and never conjures a candidate the baseline scored at zero.
/// [`RetrievalPlan::baseline`] reproduces the pre-routing behaviour exactly.
pub fn recall_with_plan(
    store: &Store,
    query: &str,
    k: usize,
    plan: &RetrievalPlan,
) -> RecallResult {
    recall_with_lens(store, query, k, plan, &crate::lens::Lens::unrestricted())
}

/// [`recall_with_plan`], against an explicit clock. See [`recall_at`] for why that is a knob.
pub fn recall_with_plan_at(
    store: &Store,
    query: &str,
    k: usize,
    plan: &RetrievalPlan,
    now: i64,
) -> RecallResult {
    recall_with_lens_at(store, query, k, plan, now, &crate::lens::Lens::unrestricted())
}

/// [`recall_with_plan`], restricted to what `lens` can see — and restricted **before** ranking.
///
/// `STRATEGY-2026-2029.md` C3 requires that "a redacted result never influences a score it should
/// not", which is a stronger claim than "forbidden rows are not returned". A node the lens hides
/// must not:
///
/// - occupy a top-k slot,
/// - seed the one-hop graph expansion, or be pulled in by it,
/// - contribute to any other node's centrality prior, or
/// - contribute to the BM25 corpus statistics (document frequency, average length)
///
/// The last two are why this is threaded rather than bolted on: by the time a post-filter runs, the
/// surviving scores are already functions of the hidden corpus. `tests/scoping.rs` holds the
/// property directly — the same query through two lenses must give the permitted rows identical
/// scores.
///
/// An unrestricted lens takes the same path it always did; see [`crate::lens`] on gate 9.
pub fn recall_with_lens(
    store: &Store,
    query: &str,
    k: usize,
    plan: &RetrievalPlan,
    lens: &crate::lens::Lens,
) -> RecallResult {
    recall_with_lens_at(store, query, k, plan, chrono::Utc::now().timestamp_millis(), lens)
}

/// [`recall_with_lens`], against an explicit clock — the one body the other five delegate to.
///
/// The two dimensions compose rather than multiply: `lens` decides **what may be scored at all**
/// (before ranking, per the note above), `now` decides **what recency is measured against**. Every
/// other entry point here is one of those two fixed to its default — an unrestricted lens, or the
/// wall clock — so there is exactly one copy of the ranking logic.
pub fn recall_with_lens_at(
    store: &Store,
    query: &str,
    k: usize,
    plan: &RetrievalPlan,
    now: i64,
    lens: &crate::lens::Lens,
) -> RecallResult {
    use std::collections::HashMap;

    let w = plan.weights;
    // The per-kind prior and the plan's bias, folded once.
    let kw = |kind: NodeKind| kind_weight(kind) * plan.kind_bias(kind);

    // Pre-compute query tokens once; reused by both the exact-match lexical step
    // inside the indexed path and by the lexical-only fallback below.
    let tokens_lc: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() > 1)
        .map(|t| t.to_lowercase())
        .collect();

    // `degraded` means the vector index is unavailable — NOT merely that semantic recall
    // returned nothing (in which case we still lexically answer, undegraded).
    let have_index = !store.index.is_empty();
    if have_index {
        let qv = store.embed_query(query);
        // id -> (score, why). Keep the highest score; semantic beats graph on ties.
        let mut scored: HashMap<NodeId, (f32, &'static str)> = HashMap::new();
        let bump = |m: &mut HashMap<NodeId, (f32, &'static str)>, id: NodeId, s: f32, why| {
            m.entry(id)
                .and_modify(|e| {
                    if s > e.0 {
                        *e = (s, why);
                    }
                })
                .or_insert((s, why));
        };

        // 1) semantic seeds. Pull a wide candidate pool: most embeddings are code atoms that
        // the `is_semantic_memory` filter drops, so value nodes can sit deep in the cosine
        // ranking. BruteForce scans every vector regardless, so a larger pool is ~free.
        // saturating_mul guards against overflow on a large k.
        // Under a restricted lens, widen the pool. The pool is drawn from the index and *then*
        // filtered, so hidden vectors consume slots in it: a caller whose top-`pool` neighbours are
        // all invisible gets few candidates, or none, even though permitted material sits just
        // below. Widening does not eliminate that — the pool is finite and in the worst case every
        // vector in it is hidden, which scoping cannot fix and this does not pretend to — but it
        // makes the common case behave, and it costs nothing on the unrestricted path.
        let semantic_pool = if lens.is_unrestricted() {
            plan.pool(k)
        } else {
            plan.pool(k).saturating_mul(SCOPED_POOL_WIDENING)
        };
        // Drawn from memory vectors only: filtered after the draw, the pool was all code atoms on
        // any indexed repo and semantic recall returned nothing (see `VectorIndex::search_where`).
        let is_memory = |id: NodeId| store.graph.get(id).is_some_and(|n| is_semantic_memory(n.kind));
        for (id, sem) in store.index.search_where(&qv, semantic_pool, is_memory) {
            if sem <= 0.01 {
                continue;
            }
            let Some(n) = store.graph.get(id) else { continue };
            // Hidden nodes never enter `scored`, so they cannot take a top-k slot, and — because
            // the seed list below is drawn from `scored` — cannot expand the graph either.
            if !lens.can_see(n) {
                continue;
            }
            // Only value/chat nodes seed semantic recall; code atoms enter via the
            // graph hop below or the exact-match lexical step, never as a fuzzy semantic hit.
            if !is_semantic_memory(n.kind) {
                continue;
            }
            let rec = recency_boost(now, n.last_updated_ms);
            let s = (w.semantic * sem + w.recency * rec) * kw(n.kind)
                + centrality_prior(store, id, w.centrality, lens);
            bump(&mut scored, id, s, "semantic");
        }

        // 2) graph proximity — expand the strongest seeds one hop
        //
        // Tie-broken by id, not left to `Vec::sort_by`'s stability over `scored`'s own order:
        // `scored` is a `HashMap`, so its iteration order (and so the pre-sort order two equal
        // scores land in) is reseeded per call — `recall` and `recall_with_plan(baseline)` build
        // two independent maps for the same data and could otherwise pick a *different* seed to
        // expand on a tie, changing which neighbors even enter `scored`, not just their order.
        let mut seeds: Vec<(NodeId, f32)> = scored.iter().map(|(id, (s, _))| (*id, *s)).collect();
        seeds.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        for (sid, sscore) in seeds.into_iter().take(plan.expand_seeds) {
            for nb in store.graph.neighbors(sid, 1).0 {
                if nb.id == sid {
                    continue;
                }
                if !lens.can_see(&nb) {
                    continue;
                }
                let rec = recency_boost(now, nb.last_updated_ms);
                let s = (w.graph_seed * sscore + w.graph_recency * rec) * kw(nb.kind)
                    + centrality_prior(store, nb.id, w.centrality, lens);
                bump(&mut scored, nb.id, s, "graph");
            }
        }

        // 3) exact-match lexical pass for code atoms (Symbol/File/…). Merged into
        // `scored` here — not relegated to the fallback — so a direct query for
        // `create_invoice` can surface alongside semantic memories rather than being
        // swallowed by the early return below.
        //
        // Served by the graph's inverted label index: a range lookup per query term, against
        // the previous full scan that lowercased all ~24.7k labels into a fresh `String` each,
        // per query. Only the matched ids are visited, so the pass now costs what it returns.
        //
        // Scaled by how much of the question the name answers: a node matching one term of five
        // is not as good a hit as one matching all of them. Unscaled, every code atom that shared
        // any one word with a question tied at the same score — eight `main.rs` at 0.280, above
        // the turns that actually answered it (dogfood, 2026-12-05).
        let informative: Vec<&String> =
            tokens_lc.iter().filter(|t| !STOPWORDS.contains(&t.as_str())).collect();
        let terms = if informative.is_empty() { tokens_lc.iter().collect() } else { informative };
        let mut hits: HashMap<NodeId, usize> = HashMap::new();
        if plan.code_atoms {
            for t in &terms {
                let mut ids: Vec<NodeId> = store.graph.labels.matching(t).collect();
                ids.sort_unstable();
                ids.dedup(); // a term counts once per node
                for id in ids {
                    *hits.entry(id).or_default() += 1;
                }
            }
        }
        let mut lexical: Vec<(NodeId, usize)> = hits.into_iter().collect();
        lexical.sort_unstable(); // HashMap order is reseeded per call; scoring must not depend on it
        for (id, matched) in lexical {
            let coverage = matched.min(terms.len()) as f32 / terms.len().max(1) as f32;
            let Some(n) = store.graph.get(id) else { continue };
            if !lens.can_see(n) {
                continue;
            }
            if is_semantic_memory(n.kind) {
                continue; // already covered by semantic seed pass
            }
            let rec = recency_boost(now, n.last_updated_ms);
            let s = (w.lexical_base + w.lexical_recency * rec) * kw(n.kind) * coverage
                + centrality_prior(store, n.id, w.centrality, lens);
            bump(&mut scored, n.id, s, "lexical");
        }

        if !scored.is_empty() {
            return finalize(store, scored, k, query, false, plan, lens);
        }
    }

    // Lexical fallback (no usable vector index / no hits from the indexed path): BM25 over
    // node text — IDF-weighted + length-normalized, so rare query terms matter and a long
    // node body doesn't win on sheer length (R3, PLAN.md §5.3).
    let scored = bm25_scored(store, &tokens_lc, plan, lens);
    finalize(store, scored, k, query, !have_index, plan, lens)
}

/// How much wider the semantic candidate pool is when a lens restricts what may be seen.
///
/// Hidden vectors still occupy the pool — it is filled from the index and filtered afterwards — so
/// without this a scoped caller's recall quietly degrades whenever the nearest neighbours are
/// material they may not see. Four is a judgement, not a derivation: it is enough that a scope
/// holding a quarter of the graph still fills `k`, and small enough that the brute-force backend's
/// scan (which reads every vector regardless) is unaffected.
const SCOPED_POOL_WIDENING: usize = 4;

/// Centrality prior — applied ONLY to value nodes (`Decision`/`Implementation`). For those,
/// a high degree means the decision shaped many files / was reached across many sessions: a
/// real importance signal. For structural nodes (a `Session` with hundreds of turns, a `Repo`
/// with thousands of files) degree is just fanout, and boosting it floods recall with hubs —
/// so they get no prior.
///
/// `weight` comes from the plan — `ln(1+degree)` keeps it a nudge, never enough to override a
/// strong direct match. The shipped default (0.03) lives in
/// [`crate::intent::FusionWeights::BASELINE`], the single source of truth for every scoring
/// coefficient; a plan may raise it (a decision query wants hubs) or zero it (a timeline query
/// must not mistake a hub for something recent).
fn centrality_prior(store: &Store, id: NodeId, weight: f32, lens: &crate::lens::Lens) -> f32 {
    if weight == 0.0 {
        return 0.0;
    }
    match store.graph.get(id).map(|n| n.kind) {
        Some(NodeKind::Decision | NodeKind::Implementation) => {
            // Degree over *visible* neighbours only. A plain count would make this prior a
            // measurement of the hidden graph: two callers reading the same permitted decision
            // would see different scores for it, and the gap would say how much they cannot see
            // links to it. The unrestricted path short-circuits to the plain count, so the local
            // single-user read does not pay for the second walk.
            let degree = if lens.is_unrestricted() {
                store.graph.degree(id)
            } else {
                store.graph.degree_where(id, |n| lens.can_see(n))
            };
            (degree as f32).ln_1p() * weight
        }
        _ => 0.0,
    }
}

/// Resolve scored candidates into ranked `Evidence`, applying the R4 supersession filter:
/// a superseded node is redirected to the decision that replaced it (keeping the better
/// score), so a stale memory never out-ranks — or hides — its superseder. A no-op until
/// `Supersedes` edges exist (auto-detection is deferred; see PLAN.md §5.3 R4).
fn finalize(
    store: &Store,
    scored: std::collections::HashMap<NodeId, (f32, &'static str)>,
    k: usize,
    query: &str,
    degraded: bool,
    plan: &RetrievalPlan,
    lens: &crate::lens::Lens,
) -> RecallResult {
    use std::collections::HashMap;
    let mut fresh: HashMap<NodeId, (f32, &'static str)> = HashMap::with_capacity(scored.len());
    for (id, (s, why)) in scored {
        // The freshness redirect (R4) must not hand back a node the lens hides — that would be the
        // most direct leak of all, since the *content* of the superseder is what gets returned.
        //
        // When the superseder is hidden the original stands, un-redirected. That is deliberate and
        // it has a cost worth naming: this caller can act on a decision that has since been
        // replaced. The alternative — returning nothing — withholds a memory they are entitled to
        // in order to hide one they are not, which is a worse trade. Need-to-know means some
        // callers hold a staler picture; it does not mean they hold none.
        let (target, why2) = match store.graph.superseder_of(id) {
            Some(sup) if lens.can_see_id(&store.graph, sup) => (sup, "supersedes"),
            Some(_) => (id, why),
            None => (id, why),
        };
        fresh
            .entry(target)
            .and_modify(|e| {
                if s > e.0 {
                    *e = (s, why2);
                }
            })
            .or_insert((s, why2));
    }
    // Sorted (and tie-broken by id) before building `Evidence`, not after: `fresh` is a
    // `HashMap`, so `.into_iter()`'s order is reseeded per call and a plain `sort_by` on score
    // alone is stable over THAT order — two calls scoring the same data identically (`recall`
    // vs. `recall_with_plan(baseline)`, each with its own map) could then disagree on which of
    // two equally-scored nodes comes first. Breaking the tie by id makes the order a pure
    // function of the scores, not of which process/call happened to hash them which way — and
    // sorting before `evidence()` means a large `fresh` only pays for `k` store lookups.
    let mut ranked: Vec<(NodeId, f32, &'static str)> = fresh
        .into_iter()
        .map(|(id, (s, why))| (id, s, why))
        .collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    ranked.truncate(k);
    let results: Vec<Evidence> = ranked
        .into_iter()
        .filter_map(|(id, s, why)| evidence(store, id, s, why))
        .collect();
    // The baseline plan leaves both stamps absent, so its serialized shape is unchanged.
    let (intent, routed_by) = if plan.routed_by == "baseline" {
        (None, None)
    } else {
        (Some(plan.intent.as_str().to_string()), Some(plan.routed_by.to_string()))
    };
    RecallResult { query: query.to_string(), degraded, results, intent, routed_by }
}

/// Question words that name nothing. A code atom matched only on one of these is not an answer.
const STOPWORDS: &[&str] = &[
    "the", "and", "for", "are", "was", "were", "did", "does", "do", "we", "our", "us", "you",
    "what", "why", "how", "when", "where", "which", "who", "is", "it", "its", "in", "on", "of",
    "to", "a", "an", "at", "by", "be", "this", "that", "with", "about", "from", "or", "as", "so",
    "can", "should", "would", "could", "there", "here", "any", "all", "not", "no", "yes", "me",
    "my", "i", "decide", "decided", "use", "used", "using", "pick", "picked", "chose",
];

/// Lowercased alphanumeric tokens, length > 1 — the same rule the embedder uses, so lexical
/// and semantic paths agree on what a "term" is.
fn lex_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() > 1)
        .map(|t| t.to_lowercase())
        .collect()
}

/// BM25 over every node's `label + body`, weighted by [`kind_weight`]. One pass collects each
/// doc's length and per-query-term frequency plus the document frequencies; a second computes
/// the IDF-weighted, length-normalized score. Standard Okapi params (k1=1.2, b=0.75).
fn bm25_scored(
    store: &Store,
    query_tokens: &[String],
    plan: &RetrievalPlan,
    lens: &crate::lens::Lens,
) -> std::collections::HashMap<NodeId, (f32, &'static str)> {
    use std::collections::HashMap;
    const K1: f32 = 1.2;
    const B: f32 = 0.75;

    let mut out: HashMap<NodeId, (f32, &'static str)> = HashMap::new();
    // Unique query terms (dedup so a repeated query word isn't double-counted).
    let mut qterms: Vec<&str> = query_tokens.iter().map(|s| s.as_str()).collect();
    qterms.sort_unstable();
    qterms.dedup();
    if qterms.is_empty() {
        return out;
    }

    // Pass 1: per-doc length + query-term frequencies; document frequency per query term.
    struct Doc {
        id: NodeId,
        dl: usize,
        tf: Vec<usize>, // per qterm
        kind: crate::model::NodeKind,
    }
    let mut docs: Vec<Doc> = Vec::new();
    let mut df = vec![0usize; qterms.len()];
    let mut total_len = 0usize;
    // The corpus IS the visible corpus. `idf` is a function of `n_docs` and the per-term document
    // frequency, and the length normalisation divides by the corpus average — so counting hidden
    // nodes here would make every permitted node's score encode the shape of the material the
    // caller may not see. This is the leak a post-filter cannot repair, because by then the number
    // is already wrong.
    let mut n_visible = 0usize;
    for n in store.graph.nodes.values() {
        if !lens.can_see(n) {
            continue;
        }
        n_visible += 1;
        let toks = lex_tokens(&format!("{} {}", n.label, n.body));
        let dl = toks.len();
        total_len += dl;
        let mut tf = vec![0usize; qterms.len()];
        for t in &toks {
            if let Ok(qi) = qterms.binary_search(&t.as_str()) {
                tf[qi] += 1;
            }
        }
        if tf.iter().any(|c| *c > 0) {
            for (qi, c) in tf.iter().enumerate() {
                if *c > 0 {
                    df[qi] += 1;
                }
            }
            docs.push(Doc { id: n.id, dl, tf, kind: n.kind });
        }
    }
    let n_docs = n_visible.max(1) as f32;
    let avgdl = (total_len as f32 / n_docs).max(1.0);

    // Pass 2: BM25 score per matching doc.
    for d in &docs {
        let mut score = 0.0f32;
        for (qi, &tf) in d.tf.iter().enumerate() {
            if tf == 0 {
                continue;
            }
            let dfi = df[qi] as f32;
            let idf = (1.0 + (n_docs - dfi + 0.5) / (dfi + 0.5)).ln();
            let tf = tf as f32;
            let denom = tf + K1 * (1.0 - B + B * d.dl as f32 / avgdl);
            score += idf * (tf * (K1 + 1.0)) / denom;
        }
        let score = score * kind_weight(d.kind) * plan.kind_bias(d.kind)
            + centrality_prior(store, d.id, plan.weights.centrality, lens);
        if score > 0.0 {
            out.insert(d.id, (score, "lexical"));
        }
    }
    out
}

/// Newer memory scores slightly higher (30-day half-life), in [0,1].
fn recency_boost(now_ms: i64, ts_ms: i64) -> f32 {
    let age_days = ((now_ms - ts_ms).max(0) as f64) / 86_400_000.0;
    0.5f64.powf(age_days / 30.0) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::model::{AgentKind, CanonicalSession, EdgeKind, Edge, MessageKind, NodeKind, Turn};
    use crate::store::Store;

    fn sess(id: &str, turns: &[(MessageKind, &str)]) -> CanonicalSession {
        CanonicalSession {
            native_session_id: id.into(),
            agent: AgentKind::ClaudeCode,
            repo_root: None,
            commit: None,
            started_at_ms: Some(1000),
            source_path: None,
            connector_version: None,
            unreadable_lines: 0,
            turns: turns
                .iter()
                .enumerate()
                .map(|(i, (k, t))| Turn {
                    index: i,
                    kind: *k,
                    text: t.to_string(),
                    ts_ms: Some(1000 + i as i64),
                    touched_files: vec![],
                    model: None,
                    raw: serde_json::Value::Null,
                })
                .collect(),
        }
    }

    #[test]
    fn bm25_scores_the_term_bearing_doc() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store
            .ingest_session(&sess(
                "s1",
                &[
                    (MessageKind::User, "how do we expose the gateway"),
                    (MessageKind::Assistant, "we configured kubernetes ingress for the gateway"),
                    (MessageKind::Assistant, "and also a lot of common filler words here"),
                ],
            ))
            .unwrap();
        // "kubernetes" appears in exactly one turn → BM25 must score that doc and not the
        // filler turn (which shares none of the query terms).
        let scored = bm25_scored(
            &store,
            &["kubernetes".to_string()],
            &RetrievalPlan::baseline(),
            &crate::lens::Lens::unrestricted(),
        );
        assert!(!scored.is_empty(), "the kubernetes turn is scored");
        let top = scored
            .iter()
            .max_by(|a, b| a.1 .0.partial_cmp(&b.1 .0).unwrap())
            .map(|(id, _)| store.graph.get(*id).unwrap().body.clone())
            .unwrap();
        assert!(top.contains("kubernetes"), "top BM25 hit carries the rare term, got: {top}");
    }

    #[test]
    fn supersession_redirects_to_the_newer_decision() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store
            .ingest_session(&sess(
                "s1",
                &[
                    (MessageKind::Assistant, "Let's use sled for the durable store."),
                    (MessageKind::Assistant, "Switch to redb for the durable store instead of sled."),
                ],
            ))
            .unwrap();
        // Find the two decision nodes and wire a Supersedes edge (redb supersedes sled).
        // The redb decision also mentions "sled" ("instead of sled"), so match on redb
        // explicitly and take the sled decision as the one without "redb".
        let decision = |pred: &dyn Fn(&str) -> bool| {
            store
                .graph
                .nodes
                .values()
                .find(|n| n.kind == NodeKind::Decision && pred(&n.body.to_lowercase()))
                .map(|n| n.id)
                .unwrap()
        };
        let redb = decision(&|b| b.contains("redb"));
        let sled = decision(&|b| b.contains("sled") && !b.contains("redb"));
        store.graph.upsert_edge(Edge::new(redb, sled, EdgeKind::Supersedes));

        let res = recall(&store, "durable store", 10);
        let ids: Vec<NodeId> = res.results.iter().filter_map(|e| e.id.parse().ok()).collect();
        assert!(ids.contains(&redb), "the current (superseding) decision surfaces");
        assert!(!ids.contains(&sled), "the superseded decision is filtered out");
    }

    /// The exact-lexical pass (now served by the inverted label index) must still surface a
    /// code atom by name, on the *indexed* path, alongside the semantic hits.
    #[test]
    fn lexical_pass_surfaces_a_code_atom_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let mut s = sess("s1", &[(MessageKind::Assistant, "wire up the checkout flow")]);
        s.turns[0].touched_files = vec!["src/payment_gateway.rs".into()];
        store.ingest_session(&s).unwrap();
        assert!(!store.index.is_empty(), "the turn is embedded → the indexed path, not the fallback");

        let res = recall(&store, "payment_gateway", 10);
        let file = res
            .results
            .iter()
            .find(|e| e.label == "src/payment_gateway.rs")
            .expect("the File node surfaces for a direct name query, by its repo-relative path");
        assert_eq!(file.why, "lexical");
        assert!(!res.degraded);
    }

    /// Dogfood, 2026-12-05: a question about a session returned eight files tied at 0.280 "via
    /// lexical" — each matched one word of the question — and no turn.
    #[test]
    fn a_name_matching_one_word_of_a_question_does_not_bury_the_turn_that_answers_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let mut s = sess(
            "s1",
            &[(MessageKind::Assistant, "The release checklist for evald: tag, publish the crate, then the image.")],
        );
        s.turns[0].touched_files =
            (0..8).map(|i| format!("crates/c{i}/src/main.rs")).collect();
        store.ingest_session(&s).unwrap();

        let res = recall(&store, "what is the release checklist in main", 10);
        assert_eq!(res.results[0].kind, "Turn", "{:#?}", res.results);
        let files: Vec<&str> =
            res.results.iter().filter(|e| e.kind == "File").map(|e| e.label.as_str()).collect();
        let distinct: std::collections::BTreeSet<&&str> = files.iter().collect();
        assert_eq!(distinct.len(), files.len(), "each file reads as itself: {files:?}");
    }

    #[test]
    fn recall_result_serializes_for_the_json_flag() {
        // Locks the `lore ask --json` wire shape: top-level {query, degraded, results[]} and
        // per-hit {id, score, kind, label, snippet, why, provenance}.
        let r = RecallResult {
            query: "storage".into(),
            degraded: false,
            results: vec![Evidence {
                id: "42".into(),
                score: 0.61,
                kind: "Decision".into(),
                label: "Use redb".into(),
                snippet: "Use redb for the durable store.".into(),
                why: "semantic",
                provenance: None,
            }],
            intent: None,
            routed_by: None,
        };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["query"], "storage");
        assert_eq!(v["degraded"], false);
        assert_eq!(v["results"].as_array().map(|a| a.len()), Some(1));
        assert_eq!(v["results"][0]["id"], "42");
        assert_eq!(v["results"][0]["score"].as_f64().unwrap(), 0.61f32 as f64);
        assert_eq!(v["results"][0]["kind"], "Decision");
        assert_eq!(v["results"][0]["label"], "Use redb");
        assert_eq!(v["results"][0]["why"], "semantic");
        assert!(v["results"][0].get("snippet").is_some());
        assert!(v["results"][0].get("provenance").is_some()); // null, but present
        // The 0.2.0 routing stamps are ABSENT on the baseline path, so an existing consumer
        // sees the same three top-level keys it always did.
        assert!(v.get("intent").is_none(), "baseline recall adds no intent key");
        assert!(v.get("routed_by").is_none());
        assert_eq!(v.as_object().unwrap().len(), 3, "exactly {{query, degraded, results}}");
    }

    #[test]
    fn a_routed_recall_stamps_the_intent_and_the_tier() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store
            .ingest_session(&sess(
                "s1",
                &[
                    (MessageKind::User, "which storage engine should we use"),
                    (MessageKind::Assistant, "we decided to use redb for the durable store"),
                ],
            ))
            .unwrap();

        let plan = RetrievalPlan::for_intent(crate::intent::Intent::Decision);
        let res = recall_with_plan(&store, "storage engine", 5, &plan);
        assert_eq!(res.intent.as_deref(), Some("decision"));
        assert_eq!(res.routed_by.as_deref(), Some("explicit"));
        let v = serde_json::to_value(&res).unwrap();
        assert_eq!(v["intent"], "decision", "present once routing ran");
    }

    #[test]
    fn the_recall_clock_is_a_real_input_so_the_context_pack_can_pin_it() {
        // `recall_at` exists so `context::build` can rank the focus section against the graph's
        // own clock instead of the wall clock, which is what makes a brief byte-identical until
        // the memory moves. That is only worth anything if the parameter actually reaches the
        // scoring: a clock that were quietly ignored would pass every stability test by
        // accident, and drift the day someone put the wall clock back.
        //
        // Both clocks are chosen relative to the fixture's own content time, so this test never
        // reads the real clock and cannot rot. That matters here more than usual - `sess()`
        // stamps its turns at epoch 1000, so against a *present-day* clock every candidate is
        // ~57 years old, `0.5^(age/30d)` underflows f32 to zero for any clock you pick, and the
        // scores come out identical no matter what. A recency assertion has to be made in the
        // neighbourhood of the data it is about.
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store
            .ingest_session(&sess(
                "s1",
                &[
                    (MessageKind::User, "how do we expose the gateway"),
                    (MessageKind::Assistant, "we decided to use redb for the durable store"),
                ],
            ))
            .unwrap();

        let t0 = 1_000i64; // the fixture's turn timestamps
        let sixty_days = 60 * 86_400_000i64; // two half-lives: boost 1.0 -> 0.25
        let fresh = recall_at(&store, "durable store", 5, t0);
        let aged = recall_at(&store, "durable store", 5, t0 + sixty_days);

        assert!(!fresh.results.is_empty(), "the fixture has to recall something");
        assert_eq!(
            fresh.results.len(),
            aged.results.len(),
            "the clock re-scores candidates; it never changes which ones exist"
        );
        assert!(
            fresh.results.iter().zip(aged.results.iter()).any(|(a, b)| a.score != b.score),
            "the clock must reach the scoring, and it did not change a single score:\n{:?}\n{:?}",
            fresh.results.iter().map(|r| r.score).collect::<Vec<_>>(),
            aged.results.iter().map(|r| r.score).collect::<Vec<_>>()
        );
        assert!(
            fresh.results[0].score > aged.results[0].score,
            "and older memory must score lower, not merely differently"
        );

        // The default entry point still means "now", so every live query path is unchanged.
        assert_eq!(recall(&store, "durable store", 5).results.len(), fresh.results.len());
    }

    #[test]
    fn the_baseline_plan_reproduces_recall_exactly() {
        // The contract that makes 0.2.0 safe: routing is additive. Scoring through
        // `RetrievalPlan::baseline()` must be indistinguishable from the fixed pipeline.
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store
            .ingest_session(&sess(
                "s1",
                &[
                    (MessageKind::User, "how do we expose the gateway"),
                    (MessageKind::Assistant, "we configured kubernetes ingress for the gateway"),
                    (MessageKind::Assistant, "we decided to use redb for the durable store"),
                ],
            ))
            .unwrap();

        for q in ["storage engine", "kubernetes ingress", "gateway", "nothing matches this"] {
            let a = recall(&store, q, 5);
            let b = recall_with_plan(&store, q, 5, &RetrievalPlan::baseline());
            assert_eq!(a.degraded, b.degraded, "{q}");
            assert_eq!(a.results.len(), b.results.len(), "{q}");
            for (x, y) in a.results.iter().zip(b.results.iter()) {
                assert_eq!(x.id, y.id, "ranking changed for {q:?}");
                assert_eq!(x.score, y.score, "score changed for {q:?}");
                assert_eq!(x.why, y.why);
            }
        }
    }

    #[test]
    fn value_nodes_outweigh_code_atoms() {
        // A Decision/Turn must out-rank a Symbol/File at equal raw similarity, so a query
        // like "stripe billing" lands on the decision, not a `create_invoice` symbol.
        assert!(kind_weight(NodeKind::Decision) > kind_weight(NodeKind::Symbol));
        assert!(kind_weight(NodeKind::Turn) > kind_weight(NodeKind::File));
        assert_eq!(kind_weight(NodeKind::Decision), kind_weight(NodeKind::Implementation));
        // ...but a symbol is down-weighted, not excluded — it can still surface.
        assert!(kind_weight(NodeKind::Symbol) > 0.0);
    }
}
