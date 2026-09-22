//! Intent routing against a **real indexed graph**, not synthetic vectors (PLAN.md §5.4).
//!
//! The unit tests in `src/intent.rs` prove the pieces; these prove the three properties that
//! only show up once a store is involved:
//!
//! 1. the baseline plan is indistinguishable from `recall` on a real graph,
//! 2. a plan actually re-orders that graph's results, and
//! 3. the label -> train -> route loop works through the public API, end to end.

use std::path::PathBuf;

use lore::intent::{
    append_label, head_path, read_labels, training_samples, Intent, Label, OnboardHead,
    RetrievalPlan, Router, TrainConfig,
};
use lore::ingest::claude_code::ClaudeCode;
use lore::ingest::SessionSource;
use lore::store::Store;

/// Index the golden transcript + fixture repo into a fresh store.
fn indexed(dir: &std::path::Path) -> Store {
    let manifest = env!("CARGO_MANIFEST_DIR");
    let fixture = PathBuf::from(manifest).join("examples/sessions/demo-claude-code.jsonl");
    let repo = PathBuf::from(manifest).join("examples/repo_fixture");

    let mut store = Store::open(dir).unwrap();
    store.ingest_session(&ClaudeCode.read_session(&fixture).unwrap()).unwrap();
    store.ingest_repo(&repo).unwrap();
    store.save().unwrap();
    store
}

#[test]
fn the_baseline_plan_is_indistinguishable_from_recall_on_a_real_graph() {
    let dir = tempfile::tempdir().unwrap();
    let store = indexed(dir.path());

    for q in [
        "what storage engine did we choose",
        "what happened yesterday",
        "create_invoice",
        "a phrase that matches absolutely nothing at all",
    ] {
        let plain = lore::ask::recall(&store, q, 10);
        let planned = lore::ask::recall_with_plan(&store, q, 10, &RetrievalPlan::baseline());

        assert_eq!(plain.degraded, planned.degraded, "{q}");
        assert_eq!(plain.results.len(), planned.results.len(), "{q}");
        for (a, b) in plain.results.iter().zip(planned.results.iter()) {
            assert_eq!(a.id, b.id, "ranking drifted for {q:?}");
            assert_eq!(a.score, b.score, "score drifted for {q:?}");
        }
        // The baseline never stamps routing, so the JSON shape existing consumers read is
        // byte-for-byte what 0.1.1 produced.
        assert!(plain.intent.is_none() && planned.intent.is_none(), "{q}");
        assert!(planned.routed_by.is_none(), "{q}");
    }
}

#[test]
fn a_plan_reorders_a_real_graph_without_changing_the_candidate_set() {
    let dir = tempfile::tempdir().unwrap();
    let store = indexed(dir.path());
    let q = "storage engine";

    let base = lore::ask::recall_with_plan(&store, q, 10, &RetrievalPlan::baseline());
    let code =
        lore::ask::recall_with_plan(&store, q, 10, &RetrievalPlan::for_intent(Intent::CodeLookup));

    assert_eq!(code.intent.as_deref(), Some("code_lookup"));
    assert_eq!(code.routed_by.as_deref(), Some("explicit"));

    // A plan biases, it does not filter: the candidate *set* is unchanged, only the order and
    // the scores move. This is the property that keeps a wrong classification from making an
    // answer disappear — the worst it can do is rank it badly.
    let sorted = |r: &lore::ask::RecallResult| {
        let mut v: Vec<String> = r.results.iter().map(|e| e.id.clone()).collect();
        v.sort();
        v
    };
    assert_eq!(sorted(&base), sorted(&code), "a plan must not add or drop candidates");
    assert!(!base.results.is_empty());

    // …and it must actually re-order. Under `code_lookup` the chat atoms are down-weighted
    // (Turn x0.60, Decision x0.80), so the ranking this fixture produces is not the baseline's.
    let order = |r: &lore::ask::RecallResult| -> Vec<String> {
        r.results.iter().map(|e| e.id.clone()).collect()
    };
    assert_ne!(order(&base), order(&code), "a code_lookup plan should re-rank chat atoms");
}

#[test]
fn a_code_lookup_plan_raises_the_code_atoms_it_is_for() {
    let dir = tempfile::tempdir().unwrap();
    let store = indexed(dir.path());
    // A query that names a file is exactly what `code_lookup` exists for. (The "storage engine"
    // query above surfaces no code atom at all, which is why the re-rank is asserted there and
    // the bias direction is asserted here.)
    let q = "lib.rs";

    let base = lore::ask::recall_with_plan(&store, q, 8, &RetrievalPlan::baseline());
    let code =
        lore::ask::recall_with_plan(&store, q, 8, &RetrievalPlan::for_intent(Intent::CodeLookup));

    let file_hit = base
        .results
        .iter()
        .find(|e| e.kind == "File")
        .expect("the fixture repo's lib.rs is indexed as a File node");
    let after = code
        .results
        .iter()
        .find(|e| e.id == file_hit.id)
        .expect("the same node is still a candidate");

    assert!(
        after.score > file_hit.score,
        "code_lookup must raise a File: {:.4} -> {:.4}",
        file_hit.score,
        after.score
    );
}

#[test]
fn the_label_train_route_loop_works_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let store = indexed(dir.path());
    let data_dir = dir.path();

    // 1. label a couple of queries per intent, the way `lore intent label` does.
    let label = |q: &str, i: Intent, ts: i64| Label {
        query: q.into(),
        intent: i.as_str().into(),
        ts_ms: ts,
        source: "manual".into(),
    };
    for (q, i, ts) in [
        ("the storage engine", Intent::Decision, 1),
        ("which db did we pick", Intent::Decision, 2),
        ("anything new this week", Intent::Timeline, 3),
        ("the canvas lately", Intent::Timeline, 4),
    ] {
        append_label(data_dir, &label(q, i, ts)).unwrap();
    }
    let labels = read_labels(data_dir).unwrap();
    assert_eq!(labels.len(), 4);

    // 2. train on the store's OWN embeddings, and persist where the router looks for it.
    let samples = training_samples(&labels, |q| store.embed_query(q));
    let head = OnboardHead::train(
        &store.embedder_id(),
        store.embedder_dim(),
        &samples,
        &TrainConfig::default(),
    )
    .unwrap();
    head.save(&head_path(data_dir)).unwrap();

    // 3. the router picks the head up off disk and routes with it. "the storage engine" carries
    //    no cue phrase, so the heuristic alone would say `exploratory` — only the trained head
    //    can get this right, which is what makes this the finetuning test and not a cue test.
    assert_eq!(lore::intent::heuristic("the storage engine").intent, Intent::Exploratory);

    let router = Router::from_env(data_dir);
    let qv = store.embed_query("the storage engine");
    let routed = router.classify("the storage engine", Some(&qv), &store.embedder_id());
    assert_eq!(routed.intent, Intent::Decision, "the head learned this phrasing");
    assert_eq!(routed.by, "onboard");
    assert!(routed.confidence > 0.5, "got {:.3}", routed.confidence);

    // 4. and the plan it implies runs against the store.
    let res = lore::ask::recall_with_plan(&store, "the storage engine", 5, &routed.plan());
    assert_eq!(res.routed_by.as_deref(), Some("onboard"));
    assert_eq!(res.intent.as_deref(), Some("decision"));
}

#[test]
fn a_head_trained_under_another_embedder_is_refused_not_silently_wrong() {
    let dir = tempfile::tempdir().unwrap();
    let store = indexed(dir.path());
    let data_dir = dir.path();

    let labels = vec![
        Label { query: "a".into(), intent: "decision".into(), ts_ms: 1, source: String::new() },
        Label { query: "b".into(), intent: "timeline".into(), ts_ms: 2, source: String::new() },
    ];
    let samples = training_samples(&labels, |q| store.embed_query(q));

    // Train claiming a different embedder than the store actually uses, then persist it.
    let mut head =
        OnboardHead::train("some-other-embedder", store.embedder_dim(), &samples, &TrainConfig::default())
            .unwrap();
    head.embedder = "some-other-embedder".into();
    head.save(&head_path(data_dir)).unwrap();

    let router = Router::from_env(data_dir);
    let qv = store.embed_query("a");
    // The head loads, refuses to predict, and the deterministic floor answers instead — a
    // misconfiguration must not look like a badly-tuned classifier.
    let routed = router.classify("find create_invoice", Some(&qv), &store.embedder_id());
    assert_eq!(routed.by, "heuristic");
    assert_eq!(routed.intent, Intent::CodeLookup);
}
