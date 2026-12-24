//! **The deletion gate** (`STRATEGY-2026-2029.md` §5 gate 6, Y1 Q2).
//!
//! `ARCHITECTURE.md` §9.2 states the invariant this closes:
//!
//! > *The delta checkpoint assumes an append-only graph. A full rewrite implicitly drops whatever
//! > left memory; a delta rewrite does not. The first change that removes or merges nodes must
//! > land tombstones in the same commit, or deleted nodes survive in redb and reappear on the next
//! > rehydrate.*
//!
//! So the gate is not "forget returns Ok". It is **delete → checkpoint → reopen → still gone**,
//! asserted against every structure that could bring it back: the node table, the vector table,
//! the incident edges, the inverted label index, the adjacency/degree index, and recall itself.
//! A deletion that leaves a live vector is a leak with extra steps.

use std::path::Path;

use lore::model::{AgentKind, CanonicalSession, MessageKind, NodeKind, Turn};
use lore::store::Store;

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

/// A store holding a session plus a hand-written note carrying a distinctive secret-ish string.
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
    store.add_note(Some("ops"), "the vault unseal phrase is hunter2-correct-horse").unwrap();
    store.save().unwrap();
    store
}

/// The id of the manual note (the node class nothing can rebuild).
fn note_id(store: &Store) -> lore::model::NodeId {
    store
        .graph
        .nodes
        .values()
        .find(|n| lore::store::is_manual_note(n))
        .expect("the fixture has a manual note")
        .id
}

#[test]
fn a_forgotten_node_does_not_come_back_after_a_checkpoint_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let id;
    let before;
    {
        let mut store = populated(dir.path());
        id = note_id(&store);
        before = store.graph.node_count();

        assert!(store.graph.get(id).is_some());
        assert!(store.index.get(id).is_some(), "the note is embedded");

        assert!(store.forget(id).unwrap(), "forget reports it removed something");
        assert!(!store.forget(id).unwrap(), "and a repeat is a no-op, not an error");

        // Gone from memory immediately, in every structure.
        assert!(store.graph.get(id).is_none());
        assert!(store.index.get(id).is_none(), "the vector went with it");
        assert_eq!(store.graph.degree(id), 0, "adjacency cleared");
        assert!(
            store.graph.labels.matching("unseal").next().is_none(),
            "the label index must not still point at it"
        );

        store.save().unwrap(); // the tombstones reach redb here
    }

    // The actual gate: a fresh process rehydrates from redb and the WAL.
    let reopened = Store::open(dir.path()).unwrap();
    assert!(reopened.graph.get(id).is_none(), "the node came back from redb");
    assert!(reopened.index.get(id).is_none(), "the VECTOR came back from redb");
    assert_eq!(reopened.graph.node_count(), before - 1);
    assert!(reopened.graph.labels.matching("unseal").next().is_none());

    // And it is not recallable by the text that only it contained.
    let hit = lore::ask::recall(&reopened, "vault unseal phrase", 10);
    let blob = hit
        .results
        .iter()
        .map(|e| format!("{} {}", e.label, e.snippet))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(!blob.contains("hunter2"), "recall still surfaces the forgotten text: {blob}");
}

#[test]
fn forgetting_a_turn_takes_its_incident_edges_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let turn_id;
    let edges_before;
    {
        let mut store = populated(dir.path());
        turn_id = store
            .graph
            .nodes
            .values()
            .find(|n| n.kind == NodeKind::Turn)
            .expect("the session produced turns")
            .id;
        edges_before = store.graph.live_edges().count();
        assert!(store.graph.degree(turn_id) > 0, "a turn is linked to its session");

        store.forget(turn_id).unwrap();
        assert!(
            store.graph.live_edges().count() < edges_before,
            "its incident edges are no longer live"
        );
        // No live edge may reference it any more — that is the rule that keeps a forgotten node
        // from leaking through a bulk `edges` scan.
        assert!(
            store.graph.live_edges().all(|e| e.from != turn_id && e.to != turn_id),
            "a live edge still references the forgotten node"
        );
        store.save().unwrap();
    }

    let reopened = Store::open(dir.path()).unwrap();
    assert!(reopened.graph.get(turn_id).is_none());
    assert!(
        reopened.graph.live_edges().all(|e| e.from != turn_id && e.to != turn_id),
        "an incident edge was resurrected from redb"
    );
    // The neighbour walk must not reach it either.
    for n in reopened.graph.nodes.keys() {
        let (nodes, edges) = reopened.graph.neighbors(*n, 2);
        assert!(nodes.iter().all(|x| x.id != turn_id), "neighbors() reached a forgotten node");
        assert!(edges.iter().all(|e| e.from != turn_id && e.to != turn_id));
    }
}

#[test]
fn a_crash_between_the_delete_and_the_checkpoint_still_forgets() {
    // The reason deletion is a WAL record rather than an out-of-band operation: without it, a
    // kill here replays the original upsert on the next open and resurrects the node.
    let dir = tempfile::tempdir().unwrap();
    let id;
    {
        let mut store = populated(dir.path());
        id = note_id(&store);
        store.forget(id).unwrap();
        // NO save() — simulate a kill after the fsynced WAL append, before the checkpoint.
    }

    let recovered = Store::open(dir.path()).unwrap();
    assert!(
        recovered.graph.get(id).is_none(),
        "the tombstone must be replayed, not the insert it superseded"
    );
    assert!(recovered.index.get(id).is_none());
}

#[test]
fn a_checkpoint_after_a_forget_goes_back_to_being_free() {
    // `Dirty::clear` has to clear the deletion sets too. If it does not, `is_empty()` never
    // returns true again and every later no-op refresh opens a write transaction — quietly
    // costing the property that makes `lore index` cheap enough to run from a hook.
    let dir = tempfile::tempdir().unwrap();
    let mut store = populated(dir.path());
    let id = note_id(&store);
    store.forget(id).unwrap();
    store.save().unwrap();

    assert_eq!(store.uncheckpointed(), 0, "the forget was checkpointed");
    // A second save with nothing new must be the free path.
    store.save().unwrap();
    assert_eq!(store.uncheckpointed(), 0);

    // And the node is still gone after both.
    store.save().unwrap();
    assert!(store.graph.get(id).is_none());
    let reopened = {
        drop(store);
        Store::open(dir.path()).unwrap()
    };
    assert!(reopened.graph.get(id).is_none());
}

#[test]
fn forgetting_something_absent_is_a_no_op() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = populated(dir.path());
    let before = store.graph.node_count();
    assert!(!store.forget(999_999_999_u128).unwrap());
    assert_eq!(store.graph.node_count(), before);
}

#[test]
fn a_full_rewrite_after_a_forget_does_not_write_dead_edge_rows_back() {
    // The hole every other test in this file left. They all assert through `live_edges()` or a
    // reopen, and both *filter*: rehydration refuses an edge whose endpoint is missing, so memory
    // looks correct while the bytes on disk say otherwise. `ARCHITECTURE.md` §9.2 is a claim about
    // the bytes, so this test reads them.
    //
    // The sequence that breaks it is ordinary — `lore forget` then `lore index --full` in one
    // long-lived process:
    //   1. forget      → the node goes, but `graph.edges` is never compacted, so the dead entry
    //                    stays in the vec and its key goes into `dirty.deleted_edges`
    //   2. save        → inserts, then tombstones, in one transaction. Disk is correct. `clear()`
    //                    empties `deleted_edges`.
    //   3. mark_all    → a full rewrite is requested
    //   4. save        → writes every element of `graph.edges`, and there is no tombstone left to
    //                    take the dead one out again
    // Same-session-without-the-intervening-save is safe, because the tombstones are still there;
    // it is step 2 clearing them that opens the window.
    let dir = tempfile::tempdir().unwrap();
    let turn_id;
    {
        let mut store = populated(dir.path());
        turn_id = store
            .graph
            .nodes
            .values()
            .find(|n| n.kind == NodeKind::Turn)
            .expect("the session produced turns")
            .id;
        assert!(store.graph.degree(turn_id) > 0, "a turn is linked to its session");

        store.forget(turn_id).unwrap();
        store.save().unwrap(); // step 2 — tombstones applied, then cleared

        store.mark_all_dirty(); // step 3 — what `lore index --full` does
        store.save().unwrap(); // step 4 — the full rewrite
    }

    // Read `T_EDGES` directly. redb identifies a table by its name, so re-declaring the
    // definition here opens the same one the store writes, without the store having to expose it.
    let dead: Vec<lore::model::Edge> = {
        use redb::{ReadableDatabase, ReadableTable};
        // Scoped, because redb takes an exclusive file lock — holding it would block the reopen
        // below.
        let db = redb::Database::open(dir.path().join("graph.redb")).expect("the checkpoint exists");
        let rtx = db.begin_read().unwrap();
        let table: redb::TableDefinition<u128, &[u8]> = redb::TableDefinition::new("edges");
        let te = rtx.open_table(table).unwrap();
        te.iter()
            .unwrap()
            .map(|row| {
                let (_k, v) = row.unwrap();
                serde_json::from_slice::<lore::model::Edge>(v.value()).unwrap()
            })
            .filter(|e| e.from == turn_id || e.to == turn_id)
            .collect()
    };
    assert!(
        dead.is_empty(),
        "a full rewrite put {} edge row(s) naming the forgotten node back on disk: {dead:?}",
        dead.len()
    );

    // And the graph still reads correctly — the fix filtered dead edges, it did not drop live ones.
    let reopened = Store::open(dir.path()).unwrap();
    assert!(reopened.graph.get(turn_id).is_none());
    assert!(reopened.graph.live_edges().count() > 0, "the full rewrite dropped every edge");
}

/// A decision, a second one that supersedes it, and the edge between them.
fn pair() -> (lore::model::Node, lore::model::Node, lore::model::Edge) {
    let node = |name: &str, text: &str| {
        lore::model::Node::new(NodeKind::Decision, name, text, 1_000).with_body(text)
    };
    let (old, new) = (node("old", "we use sled for storage"), node("new", "we use redb for storage"));
    let edge = lore::model::Edge::new(new.id, old.id, lore::model::EdgeKind::Supersedes);
    (old, new, edge)
}

/// What is on disk after a save must be what memory held, and memory what was last asked for.
fn saved(store: Store, dir: &Path) -> Store {
    let mut store = store;
    store.save().unwrap();
    drop(store);
    Store::open(dir).unwrap()
}

#[test]
fn what_is_forgotten_and_added_again_before_a_save_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (old, new, edge) = pair();
    let mut store = Store::open(dir.path()).unwrap();
    let vectors = vec![(old.id, None), (new.id, None)];
    store.merge_records(vec![old.clone(), new.clone()], vec![edge.clone()], vectors.clone()).unwrap();
    let mut store = saved(store, dir.path());

    assert!(store.forget(old.id).unwrap());
    store.merge_records(vec![old.clone(), new.clone()], vec![edge], vectors).unwrap();
    let store = saved(store, dir.path());
    assert!(store.graph.get(old.id).is_some(), "the node");
    assert_eq!(store.graph.superseder_of(old.id), Some(new.id), "its edge");
    let q = store.embed_query("we use sled for storage");
    assert!(store.index.search(&q, 5).iter().any(|(id, _)| *id == old.id), "its vector");
}

#[test]
fn adding_a_node_again_does_not_bring_back_what_was_forgotten_with_it() {
    for full in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (old, new, edge) = pair();
        let mut store = Store::open(dir.path()).unwrap();
        store.merge_records(vec![old.clone(), new.clone()], vec![edge], vec![(old.id, None)]).unwrap();
        // Unsaved, so the edge is still waiting to be written when its node goes.
        assert!(store.forget(old.id).unwrap());
        store.merge_records(vec![old.clone()], vec![], vec![]).unwrap();
        assert_eq!(store.graph.live_edges().count(), 0, "in memory");
        if full {
            store.mark_all_dirty();
        }
        let store = saved(store, dir.path());
        assert!(store.graph.get(old.id).is_some());
        assert_eq!(store.graph.live_edges().count(), 0, "on disk, full rewrite: {full}");
        let q = store.embed_query("we use sled for storage");
        assert!(store.index.search(&q, 5).iter().all(|(id, _)| *id != old.id), "nor its vector");
    }
}

/// How `lore` itself could lose data: every command that forgets saves at once, so it took a crash
/// between the two, and then the same memory indexed or imported again.
#[test]
fn what_a_crash_left_forgotten_can_be_added_again() {
    let dir = tempfile::tempdir().unwrap();
    let (old, new, edge) = pair();
    let mut store = Store::open(dir.path()).unwrap();
    store.merge_records(vec![old.clone(), new.clone()], vec![edge.clone()], vec![(old.id, None)]).unwrap();
    let mut store = saved(store, dir.path());
    assert!(store.forget(old.id).unwrap());
    drop(store); // killed before the save; the log has the deletion

    let mut store = Store::open(dir.path()).unwrap();
    assert!(store.graph.get(old.id).is_none(), "replayed");
    store.merge_records(vec![old.clone()], vec![edge], vec![(old.id, None)]).unwrap();
    let store = saved(store, dir.path());
    assert!(store.graph.get(old.id).is_some());
    assert_eq!(store.graph.superseder_of(old.id), Some(new.id));
}
