//! Findings from the 2026-12-05 dogfood run that the rest of the suite did not cover.

use std::path::Path;
use std::process::Command;

use lore::model::NodeKind;
use lore::store::Store;

const LORE: &str = env!("CARGO_BIN_EXE_lore");

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

/// A repo with `n` commits, one file each.
fn repo(n: usize) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    git(d.path(), &["init", "-q"]);
    for i in 0..n {
        std::fs::write(d.path().join(format!("f{i}.md")), "x").unwrap();
        git(d.path(), &["add", "."]);
        git(d.path(), &["commit", "-q", "-m", &format!("c{i}")]);
    }
    d
}

fn commits(store: &Store) -> usize {
    store.graph.nodes.values().filter(|n| n.kind == NodeKind::Commit).count()
}

#[test]
fn a_read_in_a_fresh_checkout_leaves_no_store_behind() {
    // `lore intent classify` with no --data-dir used to create an empty `.lore/` here.
    let cwd = tempfile::tempdir().unwrap();
    let out = Command::new(LORE)
        .args(["intent", "classify", "why did we pick redb"])
        .current_dir(cwd.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("decision"));
    assert_eq!(std::fs::read_dir(cwd.path()).unwrap().count(), 0, "nothing was created");

    let out = Command::new(LORE).args(["ask", "redb"]).current_dir(cwd.path()).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read_dir(cwd.path()).unwrap().count(), 0, "nor by a query");
}

#[test]
fn history_sets_how_many_commits_become_nodes() {
    let r = repo(5);
    let data = tempfile::tempdir().unwrap();
    let mut s = Store::open(data.path()).unwrap();
    s.ingest_repo_with(r.path(), 2).unwrap();
    assert_eq!(commits(&s), 2, "the newest two");

    let data = tempfile::tempdir().unwrap();
    let mut s = Store::open(data.path()).unwrap();
    s.ingest_repo_with(r.path(), 0).unwrap();
    assert_eq!(commits(&s), 5, "0 is the whole history");
}

#[test]
fn index_history_flag_reaches_the_store() {
    let r = repo(4);
    let data = tempfile::tempdir().unwrap();
    let empty = tempfile::tempdir().unwrap();
    let out = Command::new(LORE)
        .args(["index", "--sessions", empty.path().to_str().unwrap()])
        .args(["--repo", r.path().to_str().unwrap(), "--history", "3"])
        .args(["--data-dir", data.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let s = Store::open_read_only(data.path()).unwrap();
    assert_eq!(commits(&s), 3);
}

#[test]
fn a_repo_full_of_code_does_not_crowd_the_conversation_out_of_recall() {
    // Self-lab, 2026-12-05: on a real store 99.7% of the vectors were code atoms, the semantic
    // pool (drawn from all vectors, filtered after) held only symbols, and no turn or decision was
    // ever recalled. Here: 400 functions whose names share the question's words, against one
    // session that answers it.
    let r = tempfile::tempdir().unwrap();
    git(r.path(), &["init", "-q"]);
    std::fs::create_dir_all(r.path().join("src")).unwrap();
    for i in 0..400 {
        std::fs::write(
            r.path().join("src").join(format!("m{i}.rs")),
            format!("pub fn storage_engine_choice_{i}() {{}}\n"),
        )
        .unwrap();
    }
    git(r.path(), &["add", "."]);
    git(r.path(), &["commit", "-q", "-m", "code"]);

    let sessions = tempfile::tempdir().unwrap();
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples").join("sessions");
    for e in std::fs::read_dir(&examples).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), sessions.path().join(e.file_name())).unwrap();
    }

    let data = tempfile::tempdir().unwrap();
    let mut s = Store::open(data.path()).unwrap();
    for e in std::fs::read_dir(sessions.path()).unwrap() {
        s.feed(&lore::ingest::claude_code::ClaudeCode, &e.unwrap().path(), false, |_| {}).unwrap();
    }
    s.ingest_repo(r.path()).unwrap();

    let res = lore::ask::recall(&s, "which storage engine did we choose", 3);
    assert!(
        res.results.iter().any(|e| e.why == "semantic" && (e.kind == "Turn" || e.kind == "Decision")),
        "the conversation answers: {:#?}",
        res.results.iter().map(|e| (&e.kind, &e.label, e.why)).collect::<Vec<_>>()
    );
}

#[test]
fn one_transcript_is_one_cursor_however_its_path_is_spelled() {
    // Self-lab, 2026-12-05: `lore watch --sessions session.jsonl` after `lore index` had read the
    // same file by its absolute path re-read every turn.
    let work = tempfile::tempdir().unwrap();
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples").join("sessions");
    let file = work.path().join("s.jsonl");
    std::fs::copy(examples.join("demo-claude-code.jsonl"), &file).unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut s = Store::open(data.path()).unwrap();
    let src = lore::ingest::claude_code::ClaudeCode;
    assert!(!matches!(s.feed(&src, &file, false, |_| {}).unwrap(), lore::store::FeedOutcome::Skipped));
    let roundabout = work.path().join(".").join("s.jsonl");
    assert!(
        matches!(s.feed(&src, &roundabout, false, |_| {}).unwrap(), lore::store::FeedOutcome::Skipped),
        "the same unchanged file by another spelling is skipped, not re-read"
    );
    assert_eq!(s.cursor_count(), 1);
}
