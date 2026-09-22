//! Graph transfer through the **actual CLI**, end to end.
//!
//! `src/bundle.rs` unit-tests the library round-trip. This covers what only the binary can break:
//! that `lore export` writes a bundle to stdout and *nothing else* — every human-readable word
//! goes to stderr — so `lore export | lore import` works over a pipe or an ssh hop. A single
//! stray `println!` on the export path would corrupt every piped bundle, and no library test
//! would notice.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The binary under test, built by Cargo for this integration test.
const LORE: &str = env!("CARGO_BIN_EXE_lore");

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(name)
}

fn run(args: &[&str]) -> std::process::Output {
    let out = Command::new(LORE).args(args).output().expect("lore should run");
    assert!(
        out.status.success(),
        "`lore {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// Index the golden transcript + fixture repo into `dir`.
fn index_into(dir: &Path) {
    run(&[
        "index",
        "--sessions",
        fixture("examples/sessions/demo-claude-code.jsonl").to_str().unwrap(),
        "--repo",
        fixture("examples/repo_fixture").to_str().unwrap(),
        "--data-dir",
        dir.to_str().unwrap(),
    ]);
}

#[test]
fn export_puts_the_bundle_on_stdout_and_the_prose_on_stderr() {
    let src = tempfile::tempdir().unwrap();
    index_into(src.path());

    let out = run(&["export", "--data-dir", src.path().to_str().unwrap()]);
    let stdout = String::from_utf8(out.stdout).expect("a bundle is UTF-8 JSONL");
    let stderr = String::from_utf8_lossy(&out.stderr);

    // Every stdout line must be a JSON object — that is the whole contract for piping.
    let mut lines = stdout.lines();
    let first: serde_json::Value =
        serde_json::from_str(lines.next().expect("at least a manifest")).expect("line 1 is JSON");
    assert_eq!(first["kind"], "manifest");
    let mut n = 1;
    for line in lines {
        serde_json::from_str::<serde_json::Value>(line)
            .unwrap_or_else(|e| panic!("stdout line {} is not JSON ({e}): {line:?}", n + 1));
        n += 1;
    }
    assert!(n > 10, "the fixture graph should produce many records, got {n}");

    // The human report exists — on stderr, where it cannot corrupt the stream.
    assert!(stderr.contains("exported scope"), "stderr should carry the report: {stderr}");
    assert!(!stdout.contains("exported scope"), "prose must never reach stdout");
}

#[test]
fn a_graph_survives_a_pipe_between_two_data_dirs_and_still_answers() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    index_into(src.path());

    // Export to a file, then import it — the two-machine journey, minus the machines.
    let bundle = src.path().join("transfer.lorebundle");
    run(&[
        "export",
        "--out",
        bundle.to_str().unwrap(),
        "--source",
        "integration-test",
        "--data-dir",
        src.path().to_str().unwrap(),
    ]);
    assert!(bundle.exists());

    let imported = run(&[
        "import",
        bundle.to_str().unwrap(),
        "--data-dir",
        dst.path().to_str().unwrap(),
    ]);
    let report = String::from_utf8_lossy(&imported.stdout);
    assert!(report.contains("integration-test"), "the stated source is surfaced: {report}");
    assert!(report.contains("new node(s)"), "{report}");

    // The point of the whole exercise: the destination can now answer.
    let asked = run(&[
        "ask",
        "what storage engine did we choose",
        "--data-dir",
        dst.path().to_str().unwrap(),
        "--json",
    ]);
    let v: serde_json::Value = serde_json::from_slice(&asked.stdout).unwrap();
    let blob = v["results"].to_string().to_lowercase();
    assert!(blob.contains("redb"), "the transferred graph should recall the decision: {blob}");
    // Provenance has to survive too, or a recalled memory is uncitable.
    assert!(blob.contains("claude_code"), "provenance must transfer: {blob}");
}

#[test]
fn a_dry_run_writes_nothing_then_the_real_import_applies_it() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    index_into(src.path());
    let bundle = src.path().join("b.lorebundle");
    run(&["export", "--out", bundle.to_str().unwrap(), "--data-dir", src.path().to_str().unwrap()]);

    let dry = run(&[
        "import",
        bundle.to_str().unwrap(),
        "--dry-run",
        "--data-dir",
        dst.path().to_str().unwrap(),
    ]);
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_out.contains("would add"), "{dry_out}");
    assert!(dry_out.contains("nothing was written"), "{dry_out}");
    // Nothing recalls yet, because nothing was applied.
    let asked = run(&["ask", "storage engine", "--data-dir", dst.path().to_str().unwrap(), "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&asked.stdout).unwrap();
    assert_eq!(v["results"].as_array().map(|a| a.len()), Some(0), "dry run must not populate");

    // Now for real, then a second time to prove idempotence at the CLI level.
    run(&["import", bundle.to_str().unwrap(), "--data-dir", dst.path().to_str().unwrap()]);
    let again = run(&["import", bundle.to_str().unwrap(), "--data-dir", dst.path().to_str().unwrap()]);
    let again_out = String::from_utf8_lossy(&again.stdout);
    assert!(
        again_out.contains("already knew everything"),
        "a re-import should be a no-op: {again_out}"
    );
}

#[test]
fn a_corrupt_bundle_is_refused_before_the_store_is_touched() {
    let dst = tempfile::tempdir().unwrap();
    let junk = dst.path().join("junk.lorebundle");
    std::fs::write(&junk, "this is not a bundle\n").unwrap();

    let out = Command::new(LORE)
        .args(["import", junk.to_str().unwrap(), "--data-dir", dst.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out.status.success(), "a junk file must not import");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("bundle"), "the error should name what went wrong: {err}");
    // And it must not have created a store as a side effect of failing.
    assert!(!dst.path().join("graph.redb").exists(), "a bad bundle must not leave a store behind");
}
