//! **Retention** — a scheduled, auditable sweep that deletes memory once it is too old.
//!
//! `STRATEGY-2026-2029.md` C2 driver 2: *"contractual retention — 'memory older than N months is
//! deleted' — needs a scheduled, auditable sweep."* This is the policy layer over
//! [`crate::store::Store::forget`], which Y1 Q2 made durable. It adds no new deletion mechanics:
//! everything here decides *which* nodes go, and `forget` is what makes them go.
//!
//! ## "Older than N months" is ambiguous, so a policy has to say which clock it means
//!
//! A node carries two unrelated times, and the distinction is already documented on
//! [`crate::model::Node`]: `first_seen_ms`/`last_updated_ms` are **content** times — a decision made
//! in May keeps May's timestamps however long after it is indexed — while `ingested_ms` is when the
//! *store* wrote it.
//!
//! They give opposite answers, and both are defensible:
//!
//! - A **contractual** retention clause almost always means how long we have *held* the data
//!   ("deleted twelve months after receipt"). That is [`Clock::Held`].
//! - "Delete memory about anything older than a year" means the content's own age. That is
//!   [`Clock::Content`].
//!
//! Picking one silently would be the kind of thing discovered in a deal. [`Policy`] therefore names
//! its clock, and `lore retention` prints which one it used.
//!
//! ## What it does not do
//!
//! **It does not cascade.** Each node is judged on its own age, so sweeping a `Session` whose turns
//! are newer leaves those turns without their session edge. That is not corruption —
//! [`crate::graph::MemGraph::live_edges`] already holds that an edge is live iff both endpoints are —
//! and it is the honest reading of a retention rule: what was too old went, what was not stayed. An
//! operator who wants a subtree gone wants **scope teardown** (C2 driver 3), which is a different
//! operation keyed on provenance rather than age, and is not this.
//!
//! **It does not reach exports.** A bundle already written is a copy, and deletion governs the system
//! of record only. C2 states that limit; `lore retention` repeats it rather than letting an operator
//! infer that a sweep recalled anything.

use std::collections::HashSet;

use crate::model::{Node, NodeId, NodeKind};
use crate::store::{is_manual_note, Store};

/// Which clock an age is measured against. See the module docs — this is the decision, not a detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clock {
    /// How long **we have held it** — `ingested_ms`, falling back to `last_updated_ms` for rows
    /// written before that field existed (the same fallback the continuity cursor uses).
    ///
    /// What a contractual retention clause normally means.
    Held,
    /// How old **the thing it describes** is — `last_updated_ms`.
    ///
    /// Note the consequence, because it surprises people: indexing an old transcript under a
    /// `Content` policy can make it immediately expired, so the sweep deletes memory the same day it
    /// was learned. That is arguably correct — the policy says we do not keep anything that old —
    /// but it has to be chosen, not stumbled into.
    Content,
}

impl Clock {
    /// The node's timestamp under this clock, or `None` when the node carries no usable one.
    ///
    /// `None` happens for exactly one reason: a `Held` policy over a row written before
    /// `ingested_ms` existed, where the fallback is also absent. Such a node has no knowable age and
    /// [`Undated`] decides what happens to it.
    pub fn stamp(self, n: &Node) -> Option<i64> {
        match self {
            Clock::Held => match (n.ingested_ms, n.last_updated_ms) {
                (0, 0) => None,
                (0, fallback) => Some(fallback),
                (ingested, _) => Some(ingested),
            },
            Clock::Content => (n.last_updated_ms != 0).then_some(n.last_updated_ms),
        }
    }
}

/// What to do with a node whose age cannot be determined.
///
/// Its own decision because both answers are wrong in a different direction, and neither should be a
/// default nobody noticed. `Keep` risks holding data past a contractual limit; `Sweep` risks
/// deleting memory that may be well inside it. The sweep reports the count either way, so an
/// undated population cannot be large and invisible at the same time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Undated {
    /// Leave it, and report how many were left. **The default**: deleting on the strength of "we
    /// cannot tell how old this is" destroys data to satisfy a rule it was never shown to breach.
    Keep,
    /// Treat it as expired. For an operator who has decided that unknown age is itself
    /// unacceptable — a defensible reading of a strict contractual limit.
    Sweep,
}

/// A retention policy: what counts as too old, measured how, over which nodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// Anything older than this is expired.
    pub max_age_ms: i64,
    /// Which clock `max_age_ms` is measured against.
    pub clock: Clock,
    /// Restrict the sweep to these kinds. Empty means every kind.
    ///
    /// A `HashSet` rather than a `BTreeSet` because `NodeKind` does not derive `Ord`, and adding it
    /// to a shared model type for this one convenience would fix an ordering on a discriminant
    /// nothing else sorts by. Set membership is all that is needed, and `Policy`'s equality stays
    /// order-independent either way. Plan determinism comes from sorting by node id, not from here.
    ///
    /// Useful because retention is rarely uniform: transcripts may age out while the code graph,
    /// which is a derived view of a repo that still exists, need not.
    pub kinds: HashSet<NodeKind>,
    /// Whether hand-written notes may be swept.
    ///
    /// `false` by default, and the asymmetry is deliberate. A derived node is re-created by
    /// `lore index --full` over the same transcript; a manual note is the one class **nothing can
    /// rebuild** ([`is_manual_note`]). Sweeping those on a schedule destroys the only copy, so it
    /// takes an explicit opt-in rather than a shared age limit.
    pub include_manual_notes: bool,
    /// What to do with nodes of unknowable age.
    pub undated: Undated,
}

impl Policy {
    /// A policy over every kind, measured on how long we have held the data, protecting manual notes
    /// and keeping undated rows — the conservative reading of a retention clause.
    ///
    /// A negative `max_age_ms` is *constructible* and not executable: clamping it to zero here would
    /// turn a nonsense input into a policy that deletes everything dated, which is the opposite of
    /// safe. [`sweep`] refuses it instead, before it reads the store.
    pub fn held_for(max_age_ms: i64) -> Self {
        Policy {
            max_age_ms,
            clock: Clock::Held,
            kinds: HashSet::new(),
            include_manual_notes: false,
            undated: Undated::Keep,
        }
    }

    /// Narrow the policy to specific node kinds (builder style).
    pub fn only(mut self, kinds: impl IntoIterator<Item = NodeKind>) -> Self {
        self.kinds = kinds.into_iter().collect();
        self
    }

    /// Allow the sweep to remove hand-written notes too (builder style). See the field docs.
    pub fn including_manual_notes(mut self) -> Self {
        self.include_manual_notes = true;
        self
    }

    /// Treat nodes of unknowable age as expired (builder style).
    pub fn sweeping_undated(mut self) -> Self {
        self.undated = Undated::Sweep;
        self
    }

    fn covers_kind(&self, kind: NodeKind) -> bool {
        self.kinds.is_empty() || self.kinds.contains(&kind)
    }
}

/// Why a node was not swept, when it was in scope but survived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spared {
    /// A hand-written note, and the policy does not include them.
    ManualNote,
    /// No usable timestamp, and the policy keeps undated nodes.
    Undated,
}

/// One node the sweep would remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expired {
    pub id: NodeId,
    pub kind: NodeKind,
    /// How old it is under the policy's clock, in milliseconds. `None` for an undated node swept
    /// under [`Undated::Sweep`] — it is expired by rule, not by measurement.
    pub age_ms: Option<i64>,
    /// The label, for an operator reading a dry run. Not used by the sweep itself.
    pub label: String,
}

/// What a sweep would do, computed without writing anything.
///
/// Deterministic: `expired` is sorted by id, so two plans over the same graph and policy are
/// byte-identical. A retention report an auditor cannot reproduce is not evidence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub expired: Vec<Expired>,
    /// Nodes in scope by kind and age that were spared, with the reason. Reported rather than
    /// silently skipped, because "the sweep ran and removed nothing" and "the sweep ran and spared
    /// four hundred notes" are different facts.
    pub spared: Vec<(NodeId, Spared)>,
    /// Nodes the policy's `kinds` filter did not cover at all.
    pub out_of_scope: usize,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.expired.is_empty()
    }

    /// How many were spared for this reason.
    pub fn spared_count(&self, why: Spared) -> usize {
        self.spared.iter().filter(|(_, w)| *w == why).count()
    }

    /// The ids this plan would remove, in order — what a deletion receipt records.
    pub fn ids(&self) -> Vec<NodeId> {
        self.expired.iter().map(|e| e.id).collect()
    }
}

/// What a sweep actually did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// The plan it executed, so the receipt and the dry run describe the same thing.
    pub plan: Plan,
    /// Ids actually removed. Normally equal to `plan.ids()`; shorter only if a node disappeared
    /// between planning and sweeping, which `forget` reports by returning `false`.
    pub removed: Vec<NodeId>,
    /// The policy that produced it, so a report is self-describing.
    pub policy: Policy,
    /// The clock reading the sweep was judged against.
    pub now_ms: i64,
}

impl Report {
    pub fn removed_count(&self) -> usize {
        self.removed.len()
    }
}

/// Compute what a policy would remove from `store`, as of `now_ms`. Writes nothing.
///
/// Takes the clock reading rather than reading one, so a dry run and the sweep that follows it can
/// be judged against the same instant, and so a test can place a node either side of a boundary
/// exactly.
pub fn plan(store: &Store, policy: &Policy, now_ms: i64) -> Plan {
    let mut out = Plan::default();
    // Sorted by id: a plan is a report, and a report an auditor cannot reproduce byte for byte is
    // not evidence. `nodes` is a HashMap, whose iteration order is reseeded per process.
    let mut ids: Vec<NodeId> = store.graph.nodes.keys().copied().collect();
    ids.sort_unstable();

    for id in ids {
        let Some(n) = store.graph.nodes.get(&id) else { continue };
        if !policy.covers_kind(n.kind) {
            out.out_of_scope += 1;
            continue;
        }
        if is_manual_note(n) && !policy.include_manual_notes {
            out.spared.push((id, Spared::ManualNote));
            continue;
        }
        match policy.clock.stamp(n) {
            Some(stamp) => {
                let age = now_ms.saturating_sub(stamp);
                if age > policy.max_age_ms {
                    out.expired.push(Expired {
                        id,
                        kind: n.kind,
                        age_ms: Some(age),
                        label: n.label.clone(),
                    });
                }
            }
            None => match policy.undated {
                Undated::Keep => out.spared.push((id, Spared::Undated)),
                Undated::Sweep => out.expired.push(Expired {
                    id,
                    kind: n.kind,
                    age_ms: None,
                    label: n.label.clone(),
                }),
            },
        }
    }
    out
}

/// Run the sweep: plan, then `forget` every expired node, then checkpoint once.
///
/// One checkpoint at the end rather than per node, because a sweep of ten thousand nodes should not
/// be ten thousand write transactions — and because a crash mid-sweep replays from the WAL, where
/// every `Forget` is already journalled, so the partial work is not lost either way.
///
/// The caller is expected to hand [`Report`] to whatever records the deletion receipt. Nothing here
/// writes one: a receipt belongs in the tamper-evident chain, which is not in this crate.
pub fn sweep(store: &mut Store, policy: &Policy, now_ms: i64) -> anyhow::Result<Report> {
    // A negative limit is not a very short retention window, it is every dated node: an age is
    // always greater than a negative number, so the plan selects everything in scope and the sweep
    // deletes it. Checked here rather than only in the constructor because `Policy`'s fields are
    // public and a caller can assemble one without going through `held_for`. This is the one input
    // whose mistake is unrecoverable, so it fails before anything is read.
    anyhow::ensure!(
        policy.max_age_ms >= 0,
        "a retention limit cannot be negative ({} ms) — every dated node is older than that",
        policy.max_age_ms
    );
    let plan = plan(store, policy, now_ms);
    let mut removed = Vec::with_capacity(plan.expired.len());
    for e in &plan.expired {
        if store.forget(e.id)? {
            removed.push(e.id);
        }
    }
    if !removed.is_empty() {
        store.save()?;
    }
    Ok(Report { plan, removed, policy: policy.clone(), now_ms })
}

/// Milliseconds in a day, for readable policies.
pub const DAY_MS: i64 = 24 * 60 * 60 * 1000;

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: NodeId, kind: NodeKind, ingested_ms: i64, last_updated_ms: i64) -> Node {
        Node {
            id,
            kind,
            label: format!("n{id}"),
            body: String::new(),
            summary: String::new(),
            provenance: None,
            attrs: Default::default(),
            first_seen_ms: last_updated_ms,
            last_updated_ms,
            ingested_ms,
        }
    }

    #[test]
    fn the_two_clocks_give_opposite_answers_on_the_same_node() {
        // The whole reason `Policy` names its clock. An old transcript indexed today: held for a
        // moment, describing something a year old.
        let n = node(1, NodeKind::Decision, 1_000_000, 1_000);
        assert_eq!(Clock::Held.stamp(&n), Some(1_000_000));
        assert_eq!(Clock::Content.stamp(&n), Some(1_000));
    }

    #[test]
    fn held_falls_back_for_rows_written_before_ingested_ms_existed() {
        // `ingested_ms: 0` means "written before this field existed", not "written at the epoch".
        // Reading it as a timestamp would make every legacy row infinitely old and sweep the lot.
        let legacy = node(1, NodeKind::Decision, 0, 5_000);
        assert_eq!(Clock::Held.stamp(&legacy), Some(5_000), "must fall back, not read 0 as a time");

        // With neither, there is genuinely no age to compute.
        let undatable = node(2, NodeKind::Decision, 0, 0);
        assert_eq!(Clock::Held.stamp(&undatable), None);
        assert_eq!(Clock::Content.stamp(&undatable), None);
    }
}
