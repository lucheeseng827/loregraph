//! Moving a whole memory to another machine, through the actual CLI.
//!
//! `bundle_transfer.rs` proves a bundle survives a pipe and answers. This proves the stronger thing a
//! person moving machines is relying on:
//!
//! - the new machine answers **the same** as the old one, not merely "something";
//! - the intent labels and the trained head come along too;
//! - the new machine keeps indexing its own work without losing what it imported, even with
//!   `--full`, which rewrites the store;
//! - a bundle written by the last release still imports whole. The bundle format is a promise
//!   between versions, so it is tested against a file the released binary wrote, not one this
//!   build wrote.

use std::path::{Path, PathBuf};
use std::process::Command;

const LORE: &str = env!("CARGO_BIN_EXE_lore");

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(name)
}

fn run(args: &[&str]) -> std::process::Output {
    let out = Command::new(LORE)
        .args(args)
        .output()
        .expect("lore should run");
    assert!(
        out.status.success(),
        "`lore {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// The golden transcript and fixture repo, two intent labels, and a head trained on them: a
/// machine whose memory includes all three things a re-index could not rebuild.
fn a_machine_in_use(dir: &Path) {
    run(&[
        "index",
        "--sessions",
        s(&fixture("examples/sessions/demo-claude-code.jsonl")),
        "--repo",
        s(&fixture("examples/repo_fixture")),
        "--data-dir",
        s(dir),
    ]);
    run(&[
        "intent",
        "label",
        "why did we pick redb",
        "decision",
        "--data-dir",
        s(dir),
    ]);
    run(&[
        "intent",
        "label",
        "what changed in the store last week",
        "timeline",
        "--data-dir",
        s(dir),
    ]);
    run(&["intent", "train", "--data-dir", s(dir)]);
}

fn ask(dir: &Path, query: &str) -> serde_json::Value {
    let out = run(&["ask", query, "--data-dir", s(dir), "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    v["results"].clone()
}

/// The same answer: the same memories, in the same order, saying the same things, with scores
/// equal to within 1e-6. Not bit-equal: the graph-spreading pass sums floats in hash-map order,
/// which differs from run to run, so a score can differ in its last bits on the same store.
fn assert_same_answer(was: &serde_json::Value, is: &serde_json::Value, q: &str) {
    let (was, is) = (was.as_array().unwrap(), is.as_array().unwrap());
    assert_eq!(
        was.len(),
        is.len(),
        "the new machine recalls a different number for {q:?}"
    );
    for (k, (a, b)) in was.iter().zip(is).enumerate() {
        let (mut a, mut b) = (a.clone(), b.clone());
        let (sa, sb) = (a["score"].as_f64().unwrap(), b["score"].as_f64().unwrap());
        assert!(
            (sa - sb).abs() < 1e-6,
            "result {k} of {q:?} scores {sa} then {sb}"
        );
        a["score"] = serde_json::Value::Null;
        b["score"] = serde_json::Value::Null;
        assert_eq!(a, b, "result {k} of {q:?} differs on the new machine");
    }
}

const QUERIES: [&str; 3] = [
    "what storage engine did we choose",
    "store.rs",
    "why did we pick redb",
];

#[test]
fn a_machine_moved_with_its_vectors_answers_exactly_as_the_old_one_did() {
    let old = tempfile::tempdir().unwrap();
    let new = tempfile::tempdir().unwrap();
    a_machine_in_use(old.path());

    let bundle = old.path().join("move.lorebundle");
    run(&[
        "export",
        "--with-vectors",
        "--out",
        s(&bundle),
        "--data-dir",
        s(old.path()),
    ]);
    let imported = run(&["import", s(&bundle), "--data-dir", s(new.path())]);
    let report = String::from_utf8_lossy(&imported.stdout);
    assert!(
        report.contains("adopted from the bundle"),
        "the vectors travel as they are: {report}"
    );
    assert!(report.contains("labels    2 recorded"), "{report}");
    assert!(report.contains("head      installed"), "{report}");

    for q in QUERIES {
        let (was, is) = (ask(old.path(), q), ask(new.path(), q));
        assert!(
            was.as_array().is_some_and(|r| !r.is_empty()),
            "nothing recalled for {q:?}"
        );
        assert_same_answer(&was, &is, q);
    }

    // The irreplaceable part: every label (the log's order is not carried, and nothing reads it),
    // and the trained head byte for byte.
    let labels = |d: &Path| {
        let mut l: Vec<String> = std::fs::read_to_string(d.join("intent/labels.jsonl"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        l.sort();
        l
    };
    assert_eq!(
        labels(old.path()),
        labels(new.path()),
        "the intent labels did not arrive intact"
    );
    assert_eq!(
        std::fs::read(old.path().join("intent/head.json")).unwrap(),
        std::fs::read(new.path().join("intent/head.json")).unwrap(),
        "the trained head did not arrive intact"
    );
}

#[test]
fn the_new_machine_keeps_indexing_and_keeps_what_it_imported() {
    let old = tempfile::tempdir().unwrap();
    let new = tempfile::tempdir().unwrap();
    a_machine_in_use(old.path());
    let bundle = old.path().join("move.lorebundle");
    run(&[
        "export",
        "--with-vectors",
        "--out",
        s(&bundle),
        "--data-dir",
        s(old.path()),
    ]);
    run(&["import", s(&bundle), "--data-dir", s(new.path())]);

    // The old machine's transcripts are not here. Its read cursors did not travel either, so the
    // new machine's first index starts from nothing of its own — and `--full`, the run that
    // rewrites the whole store, must not take that as licence to drop what was imported.
    let no_sessions = tempfile::tempdir().unwrap();
    run(&[
        "index",
        "--full",
        "--sessions",
        s(no_sessions.path()),
        "--repo",
        s(&fixture("examples/repo_fixture")),
        "--data-dir",
        s(new.path()),
    ]);
    let blob = ask(new.path(), "what storage engine did we choose")
        .to_string()
        .to_lowercase();
    assert!(
        blob.contains("redb"),
        "a full re-index dropped the imported decision: {blob}"
    );

    // And re-importing the same move is still a no-op afterwards.
    let again = run(&["import", s(&bundle), "--data-dir", s(new.path())]);
    let again = String::from_utf8_lossy(&again.stdout);
    assert!(again.contains("already knew everything"), "{again}");
}

#[test]
fn a_bundle_written_by_lore_0_3_0_imports_whole() {
    // Written by the released 0.3.0 binary: the golden transcript and fixture repo, two intent
    // labels, a trained head, `--with-vectors`. Regenerate only from a released build.
    // Named `.jsonl`, not `.lorebundle`: the OSS sync refuses any path containing ".lore", the
    // data-directory name it keeps out of the mirror.
    let bundle = fixture("tests/fixtures/lore-0.3.0-bundle.jsonl");
    let new = tempfile::tempdir().unwrap();

    let imported = run(&["import", s(&bundle), "--data-dir", s(new.path())]);
    let report = String::from_utf8_lossy(&imported.stdout);
    assert!(
        report.contains("added    19 new node(s), 0 already known"),
        "{report}"
    );
    assert!(report.contains("18 new edge(s)"), "{report}");
    assert!(report.contains("16 adopted from the bundle"), "{report}");
    assert!(report.contains("labels    2 recorded"), "{report}");
    assert!(report.contains("head      installed"), "{report}");

    let blob = ask(new.path(), "what storage engine did we choose")
        .to_string()
        .to_lowercase();
    assert!(
        blob.contains("redb"),
        "the 0.3.0 memory does not answer: {blob}"
    );
    assert!(
        blob.contains("claude_code"),
        "its provenance did not survive: {blob}"
    );
}
