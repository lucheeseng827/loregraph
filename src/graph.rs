//! In-memory memory-graph over `petgraph`.
//!
//! `MemGraph` is the traversal/layout view; it is rehydrated from the durable store and is
//! never the source of truth (PLAN.md §3). Upserts are idempotent by content-addressed
//! [`NodeId`], and `neighbors()` is the bounded BFS that powers the canvas's neighbor-first
//! (anti-hairball) expansion and the retriever's graph-proximity signal.

use std::collections::{BTreeMap, HashMap, HashSet};

use petgraph::stable_graph::{NodeIndex, StableDiGraph};
use petgraph::Direction;

use crate::model::{Edge, EdgeKind, Node, NodeId};

#[derive(Default)]
pub struct MemGraph {
    g: StableDiGraph<NodeId, ()>,
    ix: HashMap<NodeId, NodeIndex>,
    pub nodes: HashMap<NodeId, Node>,
    pub edges: Vec<Edge>,
    /// Inverted token → node index over labels, maintained by `upsert_node`. Recall's lexical
    /// pass reads it instead of scanning every node (see [`LabelIndex`]).
    pub labels: LabelIndex,
    edge_keys: HashSet<(NodeId, NodeId, &'static str)>,
    /// Indices into `edges` of the ones dropped with a forgotten node. Kept, because the entries
    /// stay in `edges`, and an endpoint can come back without them.
    dead_edges: HashSet<usize>,
    /// node id → indices into `edges` incident to it (both directions). Lets `neighbors()`
    /// gather a node's induced edges without scanning all of `edges` (O(degree), not O(E)) —
    /// the canvas fires a neighbor query on every click/search hit.
    adj: HashMap<NodeId, Vec<usize>>,
    /// superseded node → its superseder. Maintained from `Supersedes` edges
    /// (`from` supersedes `to`). Drives the recall freshness filter (R4): a recalled node that
    /// was superseded is redirected to the decision that replaced it.
    superseded_by: HashMap<NodeId, NodeId>,
}

impl MemGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    pub fn get(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(&id)
    }

    /// Insert or merge a node. Preserves the earliest `first_seen_ms`, advances
    /// `last_updated_ms`, and merges attrs — so re-ingest never resets provenance time.
    pub fn upsert_node(&mut self, mut node: Node) {
        // Label-index maintenance. A re-upsert normally carries the identical label (identity is
        // content-addressed), so the common path indexes nothing and drops nothing.
        let mut index_label = true;
        let mut stale_label: Option<String> = None;
        if let Some(existing) = self.nodes.get(&node.id) {
            if existing.label == node.label {
                index_label = false;
            } else {
                stale_label = Some(existing.label.clone());
            }
            node.first_seen_ms = existing.first_seen_ms.min(node.first_seen_ms);
            // last_updated_ms only moves forward, never backward on re-ingest.
            node.last_updated_ms = existing.last_updated_ms.max(node.last_updated_ms);
            // Same for the store-side stamp: a replayed WAL record carries an older ingest time
            // than the copy already in memory, and must not drag it backwards.
            node.ingested_ms = existing.ingested_ms.max(node.ingested_ms);
            if node.body.is_empty() {
                node.body = existing.body.clone();
            }
            if node.summary.is_empty() {
                node.summary = existing.summary.clone();
            }
            // Keep the richer provenance: a lower-or-equal source_priority must not
            // clobber an existing higher-priority (native > proxy > export) citation.
            node.provenance = match (&existing.provenance, node.provenance.take()) {
                (Some(old), Some(new)) if old.source_priority >= new.source_priority => Some(old.clone()),
                (Some(old), None) => Some(old.clone()),
                (_, newer) => newer,
            };
            for (k, v) in &existing.attrs {
                node.attrs.entry(k.clone()).or_insert_with(|| v.clone());
            }
        } else {
            let nx = self.g.add_node(node.id);
            self.ix.insert(node.id, nx);
        }
        if let Some(old) = stale_label {
            self.labels.remove(node.id, &old);
        }
        if index_label {
            self.labels.insert(node.id, &node.label);
        }
        self.nodes.insert(node.id, node);
    }

    /// Insert an edge if both endpoints exist and the (from,to,kind) triple is new.
    ///
    /// Returns the new edge's index in [`MemGraph::edges`] when one was added, or `None` when
    /// it was rejected (a missing endpoint) or already present. The delta checkpoint keys off
    /// that index — an edge the graph refused must not be written to redb as if it existed.
    /// Forget `id` completely — the node, its label postings, its adjacency, its place in the
    /// traversal graph, and every edge incident to it.
    ///
    /// Returns the incident edges that were dropped, so the caller can delete their **durable**
    /// rows too: an edge row names a `from` and a `to`, so an edge touching a forgotten node is
    /// still that node's data, and leaving it behind would resurrect a reference to something
    /// that was erased.
    ///
    /// **`edges` is deliberately not compacted.** Its indices are positions that `adj` and the
    /// store's `Dirty` set both hold, so removing an element would silently re-point every index
    /// past it. The dropped entries stay as dead weight — unreachable, because both the node and
    /// every adjacency pointer to them are gone — and are reclaimed by the next full re-index.
    /// That is the concession `ARCHITECTURE.md` §9.2 anticipated when it said the first change
    /// that removes nodes must land tombstones rather than mutate in place.
    pub fn forget_node(&mut self, id: NodeId) -> Vec<Edge> {
        let Some(node) = self.nodes.remove(&id) else { return Vec::new() };
        self.labels.remove(id, &node.label);

        // Incident edges come from the adjacency index, so this is O(degree), not O(E).
        let incident = self.adj.remove(&id).unwrap_or_default();
        let mut removed = Vec::with_capacity(incident.len());
        for i in incident {
            let Some(edge) = self.edges.get(i).cloned() else { continue };
            self.edge_keys.remove(&(edge.from, edge.to, edge.kind.tag()));
            self.dead_edges.insert(i);
            // The same index is listed under BOTH endpoints. Drop it from the other one as well,
            // or a later `neighbors()` on that node walks an edge into a node that is gone.
            let other = if edge.from == id { edge.to } else { edge.from };
            if let Some(v) = self.adj.get_mut(&other) {
                v.retain(|x| *x != i);
            }
            if edge.kind == EdgeKind::Supersedes {
                self.superseded_by.remove(&edge.to);
            }
            removed.push(edge);
        }

        // `StableDiGraph` is what makes this safe: removing a node leaves every other
        // `NodeIndex` valid, so `ix` does not need rebuilding.
        if let Some(nx) = self.ix.remove(&id) {
            self.g.remove_node(nx);
        }
        // Whether the forgotten node was the superseded or the superseder, the relation goes.
        self.superseded_by.remove(&id);
        self.superseded_by.retain(|_, superseder| *superseder != id);
        removed
    }

    /// The edges that have not been forgotten.
    ///
    /// Anything that reads `edges` in bulk rather than through `neighbors()` must come through here.
    /// Checking that both endpoints exist is **not** the same: a node forgotten and later added again
    /// is present, and the edges it had before are still erased. Nor is it needed: `upsert_edge` is the
    /// only way in, reading a store from disk included, and refuses an edge without both endpoints, and
    /// `forget_node` is the only way an endpoint leaves.
    pub fn live_edges(&self) -> impl Iterator<Item = &Edge> + '_ {
        self.edges.iter().enumerate().filter(|(i, _)| !self.dead_edges.contains(i)).map(|(_, e)| e)
    }

    /// The edge at `index` of `edges`, unless it was forgotten.
    pub fn live_edge(&self, index: usize) -> Option<&Edge> {
        self.edges.get(index).filter(|_| !self.dead_edges.contains(&index))
    }

    pub fn upsert_edge(&mut self, edge: Edge) -> Option<usize> {
        let key = (edge.from, edge.to, edge.kind.tag());
        if !self.ix.contains_key(&edge.from) || !self.ix.contains_key(&edge.to) {
            return None;
        }
        if !self.edge_keys.insert(key) {
            return None;
        }
        let (a, b) = (self.ix[&edge.from], self.ix[&edge.to]);
        self.g.add_edge(a, b, ());
        let idx = self.edges.len();
        self.adj.entry(edge.from).or_default().push(idx);
        if edge.to != edge.from {
            self.adj.entry(edge.to).or_default().push(idx);
        }
        if edge.kind == EdgeKind::Supersedes {
            // `from` supersedes `to`: record that `to` is now superseded by `from`.
            self.superseded_by.insert(edge.to, edge.from);
        }
        self.edges.push(edge);
        Some(idx)
    }

    /// Edge degree (incident edge count) — a cheap centrality proxy for the recall prior (R4).
    pub fn degree(&self, id: NodeId) -> usize {
        self.adj.get(&id).map_or(0, |v| v.len())
    }

    /// The ids one hop from `id`, either direction, each once, in ascending order. No nodes
    /// are cloned — for a caller that wants to look at a hub's neighbors, not carry them.
    pub fn neighbor_ids(&self, id: NodeId) -> Vec<NodeId> {
        let Some(incident) = self.adj.get(&id) else { return Vec::new() };
        let mut out: Vec<NodeId> = incident
            .iter()
            .filter_map(|&ix| self.edges.get(ix))
            .map(|e| if e.from == id { e.to } else { e.from })
            .filter(|other| *other != id)
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Degree counting only edges whose *other* endpoint passes `visible`.
    ///
    /// The centrality prior is `ln(1+degree)`, so a plain degree count leaks: two callers looking at
    /// the same permitted decision would score it differently, and the difference measures how much
    /// material they cannot see links to it. This is the version a scoped read must use — see
    /// `crate::lens`.
    ///
    /// Both endpoints are tested against `visible`, not just the far one, because an edge from a node
    /// the caller cannot see is not a link they may count either. `centrality_prior` only ever scores
    /// a node that already passed the lens, so testing `id` changes nothing there — it is here so
    /// that a future caller who forgets gets zero rather than a number it was not entitled to.
    pub fn degree_where(&self, id: NodeId, visible: impl Fn(&Node) -> bool) -> usize {
        if !self.nodes.get(&id).is_some_and(&visible) {
            return 0;
        }
        let Some(incident) = self.adj.get(&id) else { return 0 };
        incident
            .iter()
            .filter(|&&ix| {
                let Some(e) = self.edges.get(ix) else { return false };
                let other = if e.from == id { e.to } else { e.from };
                self.nodes.get(&other).is_some_and(&visible)
            })
            .count()
    }

    /// The current node that supersedes `id`, following the `Supersedes` chain to its head
    /// (newest decision). Returns `None` if `id` was never superseded. Cycle-guarded.
    pub fn superseder_of(&self, id: NodeId) -> Option<NodeId> {
        let mut cur = *self.superseded_by.get(&id)?;
        let mut seen = HashSet::new();
        seen.insert(id);
        seen.insert(cur);
        while let Some(&next) = self.superseded_by.get(&cur) {
            if !seen.insert(next) {
                return None;
            }
            cur = next;
        }
        Some(cur)
    }

    /// Depth-bounded BFS neighborhood (both directions), returning cloned nodes + the
    /// induced edges. Unbounded in size: a hub (a repo node touches nearly every file) returns
    /// its whole neighborhood. Anything that renders the result wants
    /// [`Self::neighbors_capped`].
    pub fn neighbors(&self, start: NodeId, depth: usize) -> (Vec<Node>, Vec<Edge>) {
        match self.reach(start, depth) {
            Some(ids) => self.induced(&ids),
            None => (Vec::new(), Vec::new()),
        }
    }

    /// [`Self::neighbors`], bounded: the seed plus at most `limit` of its neighborhood, and the
    /// edges among what was kept. The third value is how many neighbors there were before the
    /// cap (the seed not counted), so a caller can say "150 of 5,981" instead of showing a
    /// part as the whole. This is the on-open `/v1/graph/neighbors` call.
    ///
    /// Which neighbors survive is deterministic — most recently updated first, ties by id — so
    /// the same click shows the same nodes.
    pub fn neighbors_capped(
        &self,
        start: NodeId,
        depth: usize,
        limit: usize,
    ) -> (Vec<Node>, Vec<Edge>, usize) {
        let Some(mut ids) = self.reach(start, depth) else {
            return (Vec::new(), Vec::new(), 0);
        };
        let total = ids.len().saturating_sub(1);
        if total > limit {
            let mut rest: Vec<(i64, NodeId)> = ids
                .iter()
                .filter(|id| **id != start)
                .filter_map(|id| self.nodes.get(id).map(|n| (n.last_updated_ms, *id)))
                .collect();
            rest.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            rest.truncate(limit);
            ids = rest.into_iter().map(|(_, id)| id).collect();
            ids.insert(start);
        }
        let (mut nodes, edges) = self.induced(&ids);
        // The order promised: the seed, then most recently updated first. `induced` reads a
        // set, so without this a caller showing "the first forty" shows an arbitrary forty.
        nodes.sort_by(|a, b| {
            (b.id == start)
                .cmp(&(a.id == start))
                .then(b.last_updated_ms.cmp(&a.last_updated_ms))
                .then(a.id.cmp(&b.id))
        });
        (nodes, edges, total)
    }

    /// The ids within `depth` hops of `start` (both directions), `start` included. `None` when
    /// `start` is not in the graph.
    fn reach(&self, start: NodeId, depth: usize) -> Option<HashSet<NodeId>> {
        let &start_ix = self.ix.get(&start)?;
        let mut visited: HashSet<NodeIndex> = HashSet::new();
        visited.insert(start_ix);
        let mut frontier = vec![start_ix];
        for _ in 0..depth {
            let mut next = Vec::new();
            for &nx in &frontier {
                for dir in [Direction::Outgoing, Direction::Incoming] {
                    for nb in self.g.neighbors_directed(nx, dir) {
                        if visited.insert(nb) {
                            next.push(nb);
                        }
                    }
                }
            }
            frontier = next;
        }

        Some(
            visited
                .iter()
                .filter_map(|nx| self.g.node_weight(*nx).copied())
                .collect(),
        )
    }

    /// Cloned nodes for `ids`, and every edge with both ends in `ids`.
    fn induced(&self, ids: &HashSet<NodeId>) -> (Vec<Node>, Vec<Edge>) {
        let mut nodes_out = Vec::new();
        let mut edges_out = Vec::new();
        for id in ids {
            if let Some(n) = self.nodes.get(id) {
                nodes_out.push(n.clone());
            }
        }
        // Via the adjacency index: only edges incident to a kept node, each added once (dedup
        // by edge index — an edge is listed under both endpoints).
        let mut seen_edge: HashSet<usize> = HashSet::new();
        for id in ids {
            let Some(eidxs) = self.adj.get(id) else { continue };
            for &i in eidxs {
                let e = &self.edges[i];
                if ids.contains(&e.to) && ids.contains(&e.from) && seen_edge.insert(i) {
                    edges_out.push(e.clone());
                }
            }
        }
        (nodes_out, edges_out)
    }
}

/// Inverted index from a label token to the nodes carrying it.
///
/// Recall's exact-lexical pass used to iterate **every** node and `to_lowercase()` its label —
/// a fresh `String` per node, per query, on the indexed path (so on every single recall, not
/// just the fallback). This turns that into a range lookup per query term. It is built
/// incrementally by [`MemGraph::upsert_node`], which means it is correct after a redb rehydrate,
/// after a WAL replay, and after a live `memory.note` alike, with no separate build step.
///
/// **Matching is prefix-of-token**, not arbitrary substring. Because a query term is itself
/// alphanumeric, the old `label_lc.contains(term)` could only ever match *within* one
/// alphanumeric run of a label — so indexing those runs (plus their camel/Pascal sub-words,
/// which is how code symbols carry their word boundaries) preserves every match that starts at
/// a word boundary, and every match the tokenizer sees is one the scan would have seen too: no
/// new false positives. The one case that no longer matches is a term starting *mid-word*
/// (`voice` against `createInvoice`), which is a fragment nobody queries.
///
/// Every node is indexed, not just the kinds recall currently reads — which side of the graph
/// is a "code atom" is retrieval policy (`ask::is_semantic_memory`), and callers filter.
#[derive(Default)]
pub struct LabelIndex {
    by_token: BTreeMap<String, Vec<NodeId>>,
}

impl LabelIndex {
    /// Node ids whose label carries a token starting with `term`. May yield the same id more
    /// than once when several of its tokens match; callers that care should dedup.
    pub fn matching<'a>(&'a self, term: &'a str) -> impl Iterator<Item = NodeId> + 'a {
        self.by_token
            .range(term.to_string()..)
            .take_while(move |(t, _)| t.starts_with(term))
            .flat_map(|(_, ids)| ids.iter().copied())
    }

    /// Distinct indexed tokens (test/diagnostic hook).
    pub fn token_count(&self) -> usize {
        self.by_token.len()
    }

    fn insert(&mut self, id: NodeId, label: &str) {
        for t in label_tokens(label) {
            self.by_token.entry(t).or_default().push(id);
        }
    }

    fn remove(&mut self, id: NodeId, label: &str) {
        for t in label_tokens(label) {
            let Some(ids) = self.by_token.get_mut(&t) else { continue };
            ids.retain(|x| *x != id);
            if ids.is_empty() {
                self.by_token.remove(&t);
            }
        }
    }
}

/// A label's index terms: each alphanumeric run lowercased, plus that run's camel/Pascal
/// sub-words (`createInvoice` → `createinvoice`, `create`, `invoice`). Snake, kebab, dot and
/// path separators are already run boundaries. Single-character terms are dropped — a query
/// term is always 2+ chars, so nothing 1 char long can ever be matched.
fn label_tokens(label: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: &str| {
        if s.len() > 1 {
            let lc = s.to_lowercase();
            if !out.contains(&lc) {
                out.push(lc);
            }
        }
    };
    for run in label.split(|c: char| !c.is_alphanumeric()) {
        if run.is_empty() {
            continue;
        }
        push(run);
        let subs = camel_words(run);
        if subs.len() > 1 {
            for s in subs {
                push(s);
            }
        }
    }
    out
}

/// Split an identifier run at its camel/Pascal boundaries: a lowercase→uppercase transition
/// (`createInvoice`), and the acronym tail (`HTTPServer` → `HTTP`, `Server`).
fn camel_words(run: &str) -> Vec<&str> {
    let chars: Vec<(usize, char)> = run.char_indices().collect();
    let mut out = Vec::new();
    let mut start = 0usize;
    for i in 1..chars.len() {
        let (off, c) = chars[i];
        let prev = chars[i - 1].1;
        let boundary = (c.is_uppercase() && prev.is_lowercase())
            || (c.is_uppercase()
                && prev.is_uppercase()
                && chars.get(i + 1).is_some_and(|(_, n)| n.is_lowercase()));
        if boundary {
            out.push(&run[start..off]);
            start = off;
        }
    }
    out.push(&run[start..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Edge, EdgeKind, Node, NodeKind};

    #[test]
    fn idempotent_upsert_and_bfs() {
        let mut g = MemGraph::new();
        let a = Node::new(NodeKind::Session, "s1", "session 1", 10);
        let b = Node::new(NodeKind::Decision, "use redb", "use redb", 20);
        let c = Node::new(NodeKind::File, "src/store.rs", "store.rs", 30);
        let (ai, bi, ci) = (a.id, b.id, c.id);
        g.upsert_node(a.clone());
        g.upsert_node(a); // re-ingest is a no-op
        g.upsert_node(b);
        g.upsert_node(c);
        g.upsert_edge(Edge::new(bi, ai, EdgeKind::DecidedIn));
        g.upsert_edge(Edge::new(bi, ci, EdgeKind::Produced));
        g.upsert_edge(Edge::new(bi, ci, EdgeKind::Produced)); // dup ignored
        assert_eq!(g.node_count(), 3);
        assert_eq!(g.edge_count(), 2);
        let (ns, es) = g.neighbors(bi, 1);
        assert_eq!(ns.len(), 3, "decision + both neighbors");
        assert_eq!(es.len(), 2);
    }

    #[test]
    fn a_hub_neighborhood_is_capped_and_says_how_much_it_left_out() {
        let mut g = MemGraph::new();
        let repo = Node::new(NodeKind::Repo, "repo", "repo", 1);
        let hub = repo.id;
        g.upsert_node(repo);
        let mut files = Vec::new();
        for i in 0..50i64 {
            let f = Node::new(NodeKind::File, &format!("f{i}.rs"), format!("f{i}.rs"), 100 + i);
            files.push(f.id);
            g.upsert_node(f);
            g.upsert_edge(Edge::new(hub, files[i as usize], EdgeKind::Produced));
        }
        // one edge between two of the newest files, and one reaching back to the oldest
        g.upsert_edge(Edge::new(files[49], files[48], EdgeKind::Produced));
        g.upsert_edge(Edge::new(files[49], files[0], EdgeKind::Produced));

        let (ns, es, total) = g.neighbors_capped(hub, 1, 10);
        assert_eq!(total, 50, "the count is of the whole neighborhood, not the kept part");
        assert_eq!(ns.len(), 11, "the seed plus the cap");
        let kept: HashSet<NodeId> = ns.iter().map(|n| n.id).collect();
        assert!(kept.contains(&hub), "the seed is always kept");
        for id in &files[40..] {
            assert!(kept.contains(id), "the most recently updated neighbors are the ones kept");
        }
        assert!(
            es.iter().all(|e| kept.contains(&e.from) && kept.contains(&e.to)),
            "no edge dangles off the kept set"
        );
        assert_eq!(es.len(), 11, "10 hub edges + the one between two kept files");

        let again: HashSet<NodeId> =
            g.neighbors_capped(hub, 1, 10).0.iter().map(|n| n.id).collect();
        assert_eq!(kept, again, "the same click shows the same nodes");
        assert_eq!(ns[0].id, hub, "the seed leads");
        let order: Vec<NodeId> = ns[1..].iter().map(|n| n.id).collect();
        let newest_first: Vec<NodeId> = files.iter().rev().take(10).copied().collect();
        assert_eq!(order, newest_first, "then the neighbors, most recently updated first");

        // under the cap it is exactly `neighbors`
        let (ns, es, total) = g.neighbors_capped(hub, 1, 500);
        assert_eq!((ns.len(), es.len(), total), (51, 52, 50));
        assert_eq!(g.neighbors_capped(12345, 1, 10).2, 0, "an unknown seed is empty");
    }

    #[test]
    fn supersedes_chain_and_degree() {
        let mut g = MemGraph::new();
        let a = Node::new(NodeKind::Decision, "use sled", "use sled", 10);
        let b = Node::new(NodeKind::Decision, "use redb", "use redb", 20);
        let c = Node::new(NodeKind::Decision, "use redb v2", "use redb v2", 30);
        let (ai, bi, ci) = (a.id, b.id, c.id);
        g.upsert_node(a);
        g.upsert_node(b);
        g.upsert_node(c);
        g.upsert_edge(Edge::new(bi, ai, EdgeKind::Supersedes)); // b supersedes a
        g.upsert_edge(Edge::new(ci, bi, EdgeKind::Supersedes)); // c supersedes b
        assert_eq!(g.superseder_of(ai), Some(ci), "follows the chain a→b→c to the head");
        assert_eq!(g.superseder_of(bi), Some(ci));
        assert_eq!(g.superseder_of(ci), None, "the head is not superseded");
        assert_eq!(g.degree(ai), 1, "one incident edge");
        assert_eq!(g.degree(bi), 2, "superseded by c, supersedes a");
    }

    fn hits(g: &MemGraph, term: &str) -> Vec<NodeId> {
        let mut v: Vec<NodeId> = g.labels.matching(term).collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    #[test]
    fn label_index_finds_runs_camel_subwords_and_prefixes() {
        let mut g = MemGraph::new();
        let f = Node::new(NodeKind::File, "repo\u{1}src/payment_gateway.rs", "payment_gateway.rs", 10);
        let s = Node::new(NodeKind::Symbol, "sym", "createInvoice", 20);
        let h = Node::new(NodeKind::Symbol, "sym2", "HTTPServer", 30);
        let (fi, si, hi) = (f.id, s.id, h.id);
        g.upsert_node(f);
        g.upsert_node(s);
        g.upsert_node(h);

        assert_eq!(hits(&g, "payment"), vec![fi], "snake-case run");
        assert_eq!(hits(&g, "gateway"), vec![fi], "the run after the separator");
        assert_eq!(hits(&g, "createinvoice"), vec![si], "the whole run, lowercased");
        assert_eq!(hits(&g, "invoice"), vec![si], "camelCase sub-word");
        assert_eq!(hits(&g, "http"), vec![hi], "acronym head");
        assert_eq!(hits(&g, "server"), vec![hi], "acronym tail");
        assert_eq!(hits(&g, "gate"), vec![fi], "a prefix of a token still matches");
        assert!(hits(&g, "zzz").is_empty());
        // A term that starts mid-word is the documented non-match (the scan used to find it).
        assert!(hits(&g, "voice").is_empty());
    }

    #[test]
    fn label_index_is_idempotent_and_drops_stale_labels() {
        let mut g = MemGraph::new();
        let n = Node::new(NodeKind::Decision, "identity", "use sled", 10);
        let id = n.id;
        g.upsert_node(n.clone());
        g.upsert_node(n.clone()); // re-ingest — the graph's whole contract
        assert_eq!(g.labels.matching("sled").count(), 1, "re-upsert must not duplicate postings");

        let mut relabeled = n;
        relabeled.label = "use redb".into();
        g.upsert_node(relabeled);
        assert_eq!(hits(&g, "sled"), Vec::<NodeId>::new(), "the old label stops matching");
        assert_eq!(hits(&g, "redb"), vec![id], "the new one matches");
        assert_eq!(g.labels.token_count(), 2, "and no empty token entries are left behind");
    }

    #[test]
    fn label_tokens_are_the_matchable_terms() {
        assert_eq!(label_tokens("payment_gateway.rs"), vec!["payment", "gateway", "rs"]);
        assert_eq!(label_tokens("createInvoice"), vec!["createinvoice", "create", "invoice"]);
        // Single-character runs can never be matched (query terms are 2+ chars) → not indexed.
        assert_eq!(label_tokens("a b cd"), vec!["cd"]);
        // No duplicate terms when the run is already one word.
        assert_eq!(label_tokens("redb redb"), vec!["redb"]);
        assert!(label_tokens("").is_empty());
    }
}
