//! Scheduled retention, end to end against a real store.
//!
//! `STRATEGY-2026-2029.md` C2 driver 2. `tests/forget.rs` proves a single deletion is durable; this
//! proves the *policy* over it — that a sweep removes what the clock says it should, spares what it
//! must, and that what it removed stays removed across a reopen. A retention sweep that a rehydrate
//! undoes is a retention policy in name only, which is the same failure §9.2 warned about for single
//! deletions.

use std::path::Path;

use lore::model::{AgentKind, CanonicalSession, MessageKind, NodeKind, Turn};
use lore::retention::{plan, sweep, Clock, Policy, Spared, Undated, DAY_MS};
use lore::store::Store;

const NOW: i64 = 1_800_000_000_000; // a fixed "now", so no test depends on the wall clock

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

/// A store with a session, a repo-less graph and one hand-written note.
fn populated(dir: &Path) -> Store {
    let mut store = Store::open(dir).unwrap();
    store
        .ingest_session(&sess(
            "s1",
            &[
                (MessageKind::User, "which storage engine should we use"),
                (MessageKind::Assistant, "we decided to use redb for the durable store"),
            ],
        ))
        .unwrap();
    store.add_note(Some("ops"), "the oncall rota lives in the wiki").unwrap();
    store.save().unwrap();
    store
}

/// Force every node's clocks to a known age, so a policy boundary can be hit exactly.
///
/// Marks the store fully dirty afterwards. Reaching into `graph.nodes` bypasses the commit path
/// that normally records what changed, so without this a following `save()` writes none of it and a
/// separate process (the CLI tests) reads the original timestamps — which is exactly the way this
/// helper failed the first time.
fn age_everything(store: &mut Store, stamp_ms: i64) {
    let ids: Vec<_> = store.graph.nodes.keys().copied().collect();
    for id in ids {
        if let Some(n) = store.graph.nodes.get_mut(&id) {
            n.ingested_ms = stamp_ms;
            n.last_updated_ms = stamp_ms;
            n.first_seen_ms = stamp_ms;
        }
    }
    store.mark_all_dirty();
}

#[test]
fn a_sweep_removes_what_is_past_the_limit_and_keeps_what_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = populated(dir.path());

    // Half the nodes made old, half left fresh — split by id so the choice is deterministic.
    let mut ids: Vec<_> = store.graph.nodes.keys().copied().collect();
    ids.sort_unstable();
    let (old, fresh) = ids.split_at(ids.len() / 2);
    for id in old {
        let n = store.graph.nodes.get_mut(id).unwrap();
        n.ingested_ms = NOW - 400 * DAY_MS;
    }
    for id in fresh {
        let n = store.graph.nodes.get_mut(id).unwrap();
        n.ingested_ms = NOW - DAY_MS;
    }

    let policy = Policy::held_for(365 * DAY_MS).including_manual_notes();
    let p = plan(&store, &policy, NOW);
    assert!(!p.is_empty(), "something should be past a one-year limit");
    assert!(p.expired.iter().all(|e| old.contains(&e.id)), "only the aged nodes are expired");
    assert!(
        p.expired.iter().all(|e| e.age_ms.unwrap() > 365 * DAY_MS),
        "every expired node reports an age past the limit"
    );

    let report = sweep(&mut store, &policy, NOW).unwrap();
    assert_eq!(report.removed_count(), p.expired.len());
    for id in &report.removed {
        assert!(store.graph.get(*id).is_none(), "{id} survived the sweep");
    }
    for id in fresh {
        assert!(store.graph.get(*id).is_some(), "a fresh node was swept");
    }
}

#[test]
fn what_a_sweep_removed_stays_removed_across_a_reopen() {
    // The property §9.2 is about. A sweep that a rehydrate undoes is not a retention policy.
    let dir = tempfile::tempdir().unwrap();
    let removed;
    {
        let mut store = populated(dir.path());
        age_everything(&mut store, NOW - 400 * DAY_MS);
        let report =
            sweep(&mut store, &Policy::held_for(365 * DAY_MS).including_manual_notes(), NOW).unwrap();
        assert!(report.removed_count() > 0, "the fixture should have produced something to sweep");
        removed = report.removed.clone();
        assert!(store.graph.nodes.is_empty(), "everything was past the limit");
    }

    let reopened = Store::open(dir.path()).unwrap();
    for id in &removed {
        assert!(reopened.graph.get(*id).is_none(), "{id} came back from redb");
    }
    assert!(
        reopened.graph.live_edges().count() == 0,
        "edges survived a sweep that removed both their endpoints"
    );
}

#[test]
fn a_manual_note_is_spared_unless_the_policy_says_otherwise() {
    // The asymmetry that matters: a derived node is re-created by `lore index --full` over the same
    // transcript, a hand-written note is the only copy there is.
    let dir = tempfile::tempdir().unwrap();
    let mut store = populated(dir.path());
    age_everything(&mut store, NOW - 400 * DAY_MS);

    let note = store
        .graph
        .nodes
        .values()
        .find(|n| lore::store::is_manual_note(n))
        .expect("the fixture has a note")
        .id;

    let default = Policy::held_for(365 * DAY_MS);
    let p = plan(&store, &default, NOW);
    assert!(!p.expired.iter().any(|e| e.id == note), "the note was swept by a default policy");
    assert_eq!(p.spared_count(Spared::ManualNote), 1);
    assert!(p.spared.contains(&(note, Spared::ManualNote)));

    // Opting in reaches it.
    let p = plan(&store, &default.clone().including_manual_notes(), NOW);
    assert!(p.expired.iter().any(|e| e.id == note), "the opt-in did not reach the note");
    assert_eq!(p.spared_count(Spared::ManualNote), 0);

    // And the sweep honours the default, so a scheduled job cannot quietly destroy the one class
    // nothing can rebuild.
    sweep(&mut store, &default, NOW).unwrap();
    assert!(store.graph.get(note).is_some(), "a default sweep destroyed a hand-written note");
}

#[test]
fn the_two_clocks_sweep_different_nodes() {
    // An old transcript indexed today: held for a moment, describing something long past. Under
    // `Held` it stays; under `Content` it goes the same day it was learned. Both are correct
    // readings of a retention rule, which is why a policy has to name which one it is.
    let dir = tempfile::tempdir().unwrap();
    let mut store = populated(dir.path());
    let ids: Vec<_> = store.graph.nodes.keys().copied().collect();
    for id in &ids {
        let n = store.graph.nodes.get_mut(id).unwrap();
        n.ingested_ms = NOW - DAY_MS; // we received it yesterday
        n.last_updated_ms = NOW - 400 * DAY_MS; // it describes something from last year
    }

    let held = Policy { clock: Clock::Held, ..Policy::held_for(365 * DAY_MS) }.including_manual_notes();
    assert!(plan(&store, &held, NOW).is_empty(), "held for a day, so nothing is past a year");

    let content =
        Policy { clock: Clock::Content, ..Policy::held_for(365 * DAY_MS) }.including_manual_notes();
    assert_eq!(
        plan(&store, &content, NOW).expired.len(),
        ids.len(),
        "content is a year old, so all of it is past the limit"
    );
}

#[test]
fn a_node_of_unknowable_age_is_kept_by_default_and_counted() {
    // Both answers are wrong in a different direction, so neither may be silent. `Keep` is the
    // default because deleting on the strength of "we cannot tell how old this is" destroys data to
    // satisfy a rule it was never shown to breach — but the count is reported, so an undated
    // population cannot be both large and invisible.
    let dir = tempfile::tempdir().unwrap();
    let mut store = populated(dir.path());
    let ids: Vec<_> = store.graph.nodes.keys().copied().collect();
    for id in &ids {
        let n = store.graph.nodes.get_mut(id).unwrap();
        n.ingested_ms = 0; // written before the field existed
        n.last_updated_ms = 0; // and no content time either
    }

    let keep = Policy::held_for(DAY_MS).including_manual_notes();
    let p = plan(&store, &keep, NOW);
    assert!(p.is_empty(), "undated nodes were swept by a Keep policy");
    assert_eq!(p.spared_count(Spared::Undated), ids.len());

    let strict = Policy { undated: Undated::Sweep, ..keep };
    let p = plan(&store, &strict, NOW);
    assert_eq!(p.expired.len(), ids.len());
    assert!(
        p.expired.iter().all(|e| e.age_ms.is_none()),
        "an undated node is expired by rule, not by measurement, and must not report a fake age"
    );
}

#[test]
fn a_kind_filter_narrows_the_sweep() {
    // Retention is rarely uniform: transcripts may age out while the code graph, a derived view of a
    // repo that still exists, need not.
    let dir = tempfile::tempdir().unwrap();
    let mut store = populated(dir.path());
    age_everything(&mut store, NOW - 400 * DAY_MS);

    let turns_only = Policy::held_for(365 * DAY_MS).only([NodeKind::Turn]);
    let p = plan(&store, &turns_only, NOW);
    assert!(!p.expired.is_empty(), "the fixture has turns");
    assert!(p.expired.iter().all(|e| e.kind == NodeKind::Turn), "the filter leaked");
    assert!(p.out_of_scope > 0, "other kinds should be reported as out of scope");

    sweep(&mut store, &turns_only, NOW).unwrap();
    assert!(
        store.graph.nodes.values().all(|n| n.kind != NodeKind::Turn),
        "a turn survived a sweep that targeted turns"
    );
    assert!(
        store.graph.nodes.values().any(|n| n.kind == NodeKind::Session),
        "the session was swept by a turns-only policy"
    );
}

#[test]
fn a_plan_is_reproducible_byte_for_byte() {
    // A retention report an auditor cannot re-derive is not evidence. `graph.nodes` is a HashMap
    // whose iteration order is reseeded per process, so the sort is load-bearing.
    let dir = tempfile::tempdir().unwrap();
    let mut store = populated(dir.path());
    age_everything(&mut store, NOW - 400 * DAY_MS);
    let policy = Policy::held_for(DAY_MS).including_manual_notes();

    let a = plan(&store, &policy, NOW);
    let b = plan(&store, &policy, NOW);
    assert_eq!(a, b);
    let ids = a.ids();
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "ids must be sorted: {ids:?}");
}

#[test]
fn a_sweep_that_removes_nothing_writes_nothing() {
    // A scheduled job runs on a timer, and most runs have nothing to do. If each one took the write
    // lock and opened a transaction, retention would cost more when it was working correctly.
    let dir = tempfile::tempdir().unwrap();
    let mut store = populated(dir.path());
    age_everything(&mut store, NOW); // nothing is old

    let before = store.uncheckpointed();
    let report = sweep(&mut store, &Policy::held_for(365 * DAY_MS), NOW).unwrap();
    assert_eq!(report.removed_count(), 0);
    assert!(report.plan.is_empty());
    assert_eq!(store.uncheckpointed(), before, "an empty sweep wrote to the WAL");
}

#[test]
fn a_report_describes_itself() {
    // The receipt is written from this, in another crate, so it has to carry the policy and the
    // instant rather than assume the reader still has them.
    let dir = tempfile::tempdir().unwrap();
    let mut store = populated(dir.path());
    age_everything(&mut store, NOW - 400 * DAY_MS);

    let policy = Policy::held_for(365 * DAY_MS).including_manual_notes();
    let report = sweep(&mut store, &policy, NOW).unwrap();
    assert_eq!(report.policy, policy);
    assert_eq!(report.now_ms, NOW);
    assert_eq!(report.removed, report.plan.ids(), "the receipt and the dry run must agree");
}

// --- through the actual CLI ---------------------------------------------------
//
// The library tests above prove the policy. These cover what only the binary can get wrong: that
// the warnings an operator depends on actually print, and that the confirmation gate holds. The
// sparing warning is the safety-critical line — it is how someone running this from cron learns
// their irreplaceable notes were skipped rather than silently included.

const LORE: &str = env!("CARGO_BIN_EXE_lore");

fn lore(args: &[&str]) -> std::process::Output {
    std::process::Command::new(LORE).args(args).output().expect("lore should run")
}

#[test]
fn the_cli_warns_that_hand_written_notes_were_spared() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap();
    {
        let mut store = populated(dir.path());
        // 1ms past the epoch: ancient, but *dated*. `0` means "no usable timestamp"
        // and would be spared as undated instead, which is a different code path.
        age_everything(&mut store, 1);
        store.save().unwrap();
    }

    let out = lore(&["retention", "--max-age-days", "1", "--dry-run", "--data-dir", path]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);

    assert!(stdout.contains("by ingest time"), "the clock must be stated: {stdout}");
    assert!(stdout.contains("SPARED"), "no sparing warning: {stdout}");
    assert!(stdout.contains("--include-notes"), "the warning must say how to override: {stdout}");
    assert!(stdout.contains("--dry-run: nothing was written."), "{stdout}");

    // A dry run really wrote nothing.
    let reopened = Store::open(dir.path()).unwrap();
    assert!(
        reopened.graph.nodes.values().any(lore::store::is_manual_note),
        "the note is gone after a dry run"
    );
}

#[test]
fn the_cli_states_which_clock_it_used() {
    // Two different rules wear the same words. An operator reading cron output should not have to
    // read the source to know which one they configured.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap();
    populated(dir.path());

    let held = lore(&["retention", "--max-age-days", "1", "--dry-run", "--data-dir", path]);
    assert!(String::from_utf8_lossy(&held.stdout).contains("by ingest time"));

    let content = lore(&[
        "retention", "--max-age-days", "1", "--clock", "content", "--dry-run", "--data-dir", path,
    ]);
    assert!(String::from_utf8_lossy(&content.stdout).contains("by content time"));

    let bad = lore(&[
        "retention", "--max-age-days", "1", "--clock", "yesterday", "--dry-run", "--data-dir", path,
    ]);
    assert!(!bad.status.success(), "an unknown clock must not fall back to a default");
    assert!(String::from_utf8_lossy(&bad.stderr).contains("`held` or `content`"));
}

#[test]
fn the_cli_refuses_to_delete_without_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap();
    {
        let mut store = populated(dir.path());
        age_everything(&mut store, 1); // ancient, but dated — see above
        store.save().unwrap();
    }
    let before = Store::open(dir.path()).unwrap().graph.nodes.len();

    let out = lore(&["retention", "--max-age-days", "1", "--data-dir", path]);
    assert!(!out.status.success(), "a sweep without --yes must fail");
    assert!(String::from_utf8_lossy(&out.stderr).contains("refusing to delete without confirmation"));
    assert_eq!(
        Store::open(dir.path()).unwrap().graph.nodes.len(),
        before,
        "a refused sweep still deleted something"
    );

    // With --yes it goes through, and says what it does not reach.
    let out = lore(&["retention", "--max-age-days", "1", "--yes", "--data-dir", path]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("removed"), "{stdout}");
    assert!(
        stdout.contains("already exported is a copy"),
        "the export limit must be stated where an operator meets it: {stdout}"
    );
    assert!(Store::open(dir.path()).unwrap().graph.nodes.len() < before);
}

#[test]
fn the_cli_rejects_a_kind_it_does_not_know_rather_than_ignoring_it() {
    // Silently ignoring an unknown --kind would widen the sweep to every kind, which is the
    // opposite of what the operator asked for and is destructive.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap();
    populated(dir.path());

    let out = lore(&[
        "retention", "--max-age-days", "1", "--kind", "sessions", "--dry-run", "--data-dir", path,
    ]);
    assert!(!out.status.success(), "an unknown kind must not be ignored");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("is not a node kind"), "{stderr}");
    assert!(stderr.contains("session"), "the error should list the valid kinds: {stderr}");
}

#[test]
fn a_negative_retention_limit_is_refused_rather_than_sweeping_everything() {
    // A negative limit is not a very short window, it is every dated node: an age is always greater
    // than a negative number, so the plan selects everything in scope. The CLI already rejects
    // `--max-age-days` below zero; `Policy`'s fields are public, so the library had the hole.
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    store.add_note(Some("ops"), "the only copy of anything").unwrap();
    store.save().unwrap();
    let before = store.graph.nodes.len();
    assert!(before > 0, "the fixture must have something to lose");

    let mut policy = Policy::held_for(30 * DAY_MS);
    policy.max_age_ms = -1;
    policy.include_manual_notes = true;

    let err = sweep(&mut store, &policy, 1_700_000_000_000)
        .expect_err("a negative limit must not reach the store");
    assert!(
        err.to_string().contains("cannot be negative"),
        "the refusal must name the reason: {err}"
    );
    assert_eq!(store.graph.nodes.len(), before, "nothing may be deleted by a refused sweep");
}
