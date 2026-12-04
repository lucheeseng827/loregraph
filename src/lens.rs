//! **Need-to-know scoping** — which nodes a caller may see, applied *before* ranking.
//!
//! `STRATEGY-2026-2029.md` C3: *"In a regulated org, 'everyone with a seat sees every decision' is
//! not acceptable. Recall must filter **before** ranking, so a redacted result never influences a
//! score it should not."*
//!
//! ## Why filtering afterwards is not the same thing
//!
//! Dropping forbidden nodes from the final list is the obvious implementation and it leaks, in four
//! distinct ways that have nothing to do with the rows returned:
//!
//! 1. **Top-k slots.** A forbidden node that out-scores a permitted one consumes a slot. Filter
//!    afterwards and the caller gets `k-1` results; the missing row is a signal.
//! 2. **Graph expansion.** Recall expands its strongest seeds one hop. A forbidden seed pulls in
//!    *permitted* neighbours that nothing else would have surfaced, and the neighbour's score is
//!    derived from the forbidden seed's — so the caller reads a number computed from data they may
//!    not see.
//! 3. **Centrality.** The prior is `ln(1+degree)`, and degree counts edges to nodes the caller
//!    cannot see. Two callers looking at the same permitted decision get different scores for it,
//!    and the difference measures how much hidden material links to it.
//! 4. **Corpus statistics.** BM25's IDF is a function of how many documents contain a term, and its
//!    length normalisation divides by the corpus average. Both range over every node. A permitted
//!    node's score therefore encodes the shape of the forbidden corpus.
//!
//! (1) is the one people notice. (3) and (4) are the ones a post-filter cannot fix at all, because
//! by then the number is already wrong. So the lens is threaded into candidate generation and into
//! both score components, and [`crate::ask::recall_with_lens`] is the entry point that carries it.
//!
//! ## The free tool pays nothing
//!
//! `STRATEGY` §5 gate 9: *"Compliance never degrades the free tool."* [`Lens::unrestricted`] is the
//! default everywhere, [`Lens::is_unrestricted`] is a bool check, and every filter short-circuits on
//! it — so the single-user local path runs the same code it did before, with no set lookups and no
//! second degree walk. The scoped path is the one that pays.

use std::collections::BTreeSet;

use crate::model::Node;

/// The node attribute a scope is read from.
///
/// An attribute rather than a new `Node` field: scopes are a deployment's policy, not part of what a
/// memory *is*, and a graph exported from a scoped deployment stays readable by one that has never
/// heard of scopes. `attrs` is already the extension point for exactly this.
pub const SCOPE_ATTR: &str = "scope";

/// What to do with a node that carries no scope at all.
///
/// Its own decision, and named rather than defaulted, for the same reason
/// [`crate::retention::Undated`] is: both answers are wrong in a different direction. Most graphs in
/// existence have no scope attribute on anything, so `Hidden` applied to one shows the caller
/// nothing — while `Visible` on a deployment that believes it has classified everything hands over
/// whatever was missed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unscoped {
    /// A node with no scope is visible to everyone. **The default**, and the only setting under
    /// which an existing graph keeps working.
    Visible,
    /// A node with no scope is visible to nobody. For a deployment that has labelled its graph and
    /// wants anything unlabelled to fail closed.
    Hidden,
}

/// Which nodes a caller may see.
///
/// Cheap to clone and `Eq`, so it can be compared in a test and carried through a call chain without
/// a trait object. That is deliberate: a `Box<dyn Fn(&Node) -> bool>` would be more flexible and
/// would make the two properties that matter here — that a lens is *deterministic* and that two
/// lenses can be *compared* — unprovable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lens {
    granted: BTreeSet<String>,
    unscoped: Unscoped,
    unrestricted: bool,
}

impl Default for Lens {
    fn default() -> Self {
        Lens::unrestricted()
    }
}

impl Lens {
    /// Sees everything. The default, and the only lens the local single-user path ever uses.
    pub fn unrestricted() -> Self {
        Lens { granted: BTreeSet::new(), unscoped: Unscoped::Visible, unrestricted: true }
    }

    /// Sees nodes in `scopes`, plus unscoped nodes (see [`Unscoped`]).
    ///
    /// Granting *no* scopes is a real lens and not a mistake: it means "only what is unscoped", which
    /// combined with [`Lens::hiding_unscoped`] is a lens that sees nothing. Recall through it returns
    /// an empty result rather than erroring, because "you may see nothing here" is an answer.
    pub fn granting(scopes: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Lens {
            granted: scopes.into_iter().map(Into::into).collect(),
            unscoped: Unscoped::Visible,
            unrestricted: false,
        }
    }

    /// Hide nodes that carry no scope (builder style).
    pub fn hiding_unscoped(mut self) -> Self {
        self.unscoped = Unscoped::Hidden;
        self.unrestricted = false;
        self
    }

    /// Whether this lens filters anything. The fast-path check every call site makes first.
    pub fn is_unrestricted(&self) -> bool {
        self.unrestricted
    }

    /// The scopes this lens grants.
    pub fn granted(&self) -> &BTreeSet<String> {
        &self.granted
    }

    /// Whether `node` is visible through this lens.
    pub fn can_see(&self, node: &Node) -> bool {
        if self.unrestricted {
            return true;
        }
        match node.attrs.get(SCOPE_ATTR) {
            Some(scope) => self.granted.contains(scope.as_str()),
            None => self.unscoped == Unscoped::Visible,
        }
    }

    /// Whether the node with this id is visible, resolving it through `graph` first.
    ///
    /// A node that is not in the graph is **not** visible. Fail closed: the alternative would make a
    /// dangling id — from a stale index entry, say — bypass the lens entirely.
    pub fn can_see_id(&self, graph: &crate::graph::MemGraph, id: crate::model::NodeId) -> bool {
        if self.unrestricted {
            // Still require existence, so the two paths agree on a dangling id.
            return graph.get(id).is_some();
        }
        graph.get(id).is_some_and(|n| self.can_see(n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::NodeKind;

    fn node(scope: Option<&str>) -> Node {
        let mut attrs = std::collections::BTreeMap::new();
        if let Some(s) = scope {
            attrs.insert(SCOPE_ATTR.to_string(), s.to_string());
        }
        Node {
            id: 1,
            kind: NodeKind::Decision,
            label: "l".into(),
            body: String::new(),
            summary: String::new(),
            provenance: None,
            attrs,
            first_seen_ms: 0,
            last_updated_ms: 0,
            ingested_ms: 0,
        }
    }

    #[test]
    fn an_unrestricted_lens_sees_everything_and_says_so() {
        let lens = Lens::unrestricted();
        assert!(lens.is_unrestricted(), "the fast path depends on this being cheap and true");
        assert!(lens.can_see(&node(None)));
        assert!(lens.can_see(&node(Some("payments"))));
        assert_eq!(lens, Lens::default(), "the default must be the free tool's lens");
    }

    #[test]
    fn a_scoped_lens_sees_its_scopes_and_not_others() {
        let lens = Lens::granting(["payments", "platform"]);
        assert!(!lens.is_unrestricted());
        assert!(lens.can_see(&node(Some("payments"))));
        assert!(lens.can_see(&node(Some("platform"))));
        assert!(!lens.can_see(&node(Some("legal"))), "a scope it was not granted");
        assert!(lens.can_see(&node(None)), "unscoped is visible by default");
    }

    #[test]
    fn hiding_unscoped_fails_closed() {
        let lens = Lens::granting(["payments"]).hiding_unscoped();
        assert!(lens.can_see(&node(Some("payments"))));
        assert!(!lens.can_see(&node(None)), "unlabelled must not leak under a closed policy");

        // Granting nothing and hiding unscoped is a lens that sees nothing. A real configuration,
        // not a mistake — recall through it is empty rather than an error.
        let blind = Lens::granting(Vec::<String>::new()).hiding_unscoped();
        assert!(!blind.can_see(&node(None)));
        assert!(!blind.can_see(&node(Some("payments"))));
    }

    #[test]
    fn scope_matching_is_exact_not_prefix() {
        // "payments" must not grant "payments-legal". A prefix match here would silently widen
        // every grant, and the wider grant is the one nobody notices.
        let lens = Lens::granting(["payments"]);
        assert!(!lens.can_see(&node(Some("payments-legal"))));
        assert!(!lens.can_see(&node(Some("payments/eu"))));
        assert!(!lens.can_see(&node(Some("Payments"))), "and it is case-sensitive");
    }
}
