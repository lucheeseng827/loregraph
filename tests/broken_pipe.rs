//! A reader that walks away is not a crash.
//!
//! `lore … | head -3`, or a `less` quit on the first page, closes the pipe under the
//! binary. Rust ignores `SIGPIPE`, so the next write returns `EPIPE` — and `println!`
//! panics on it, with a backtrace that reads like a crash in loregraph rather than the
//! ordinary closed pipe it is. `lore::out` turns that write error into a silent, clean
//! exit; these pin it end-to-end, on the real binary.
//!
//! Unix only: the setup hands the child a pipe whose read end is already closed, which is
//! what makes the failure *deterministic* rather than a race with how fast `head` exits.

#![cfg(unix)]

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const LORE: &str = env!("CARGO_BIN_EXE_lore");

/// An empty data dir, so these exercise printing and nothing else.
fn data_dir() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("lore");
    (tmp, path)
}

/// A write end whose reader has already exited — every write on it fails with `EPIPE`.
fn closed_pipe() -> Stdio {
    let mut reader = Command::new("true")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawning `true`");
    let write_end = reader.stdin.take().expect("piped stdin");
    reader.wait().expect("waiting for `true`"); // its read end is closed now
    Stdio::from(write_end)
}

/// Run `lore <args>` with a stdout nobody is reading; returns (success, stderr).
fn run_into_closed_pipe(args: &[&str]) -> (bool, String) {
    let child = Command::new(LORE)
        .args(args)
        .stdout(closed_pipe())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawning lore");
    let mut stderr = String::new();
    let mut child = child;
    child
        .stderr
        .take()
        .expect("piped stderr")
        .read_to_string(&mut stderr)
        .expect("reading stderr");
    let status = child.wait().expect("waiting for lore");
    (status.success(), stderr)
}

fn assert_clean(args: &[&str]) {
    let (ok, stderr) = run_into_closed_pipe(args);
    assert!(
        !stderr.contains("panicked"),
        "`lore {}` panicked on a closed stdout:\n{stderr}",
        args.join(" ")
    );
    assert!(
        ok,
        "`lore {}` exited non-zero on a closed stdout; stderr:\n{stderr}",
        args.join(" ")
    );
    // The exit code covers a misclassified EPIPE only on the path where the command itself
    // succeeded: `main` consults `out::failed()` there, so a write latched FAILED turns the
    // exit non-zero and the assertion above catches it. It does NOT cover the other path —
    // an `Err` whose chain carries a BrokenPipe returns SUCCESS early, without ever reading
    // `failed()`. So reject the report itself, and a misclassified write is caught whichever
    // way `main` exits. Not `stderr.is_empty()`: these run against an empty store, where
    // `lore ask` legitimately writes its `(no semantic index — lexical fallback; …)` note.
    assert!(
        !stderr.contains("writing to stdout"),
        "`lore {}` misclassified a closed stdout as a write failure:\n{stderr}",
        args.join(" ")
    );
}

#[test]
fn intent_status_survives_a_closed_reader() {
    let (_tmp, dir) = data_dir();
    assert_clean(&["intent", "status", "--data-dir", dir.to_str().expect("utf8 path")]);
}

#[test]
fn ask_survives_a_closed_reader() {
    let (_tmp, dir) = data_dir();
    assert_clean(&[
        "ask",
        "what did we decide about the store",
        "--data-dir",
        dir.to_str().expect("utf8 path"),
    ]);
}

#[test]
fn context_survives_a_closed_reader() {
    let (_tmp, dir) = data_dir();
    assert_clean(&["context", "--repo", ".", "--data-dir", dir.to_str().expect("utf8 path")]);
}

#[test]
fn doctor_and_version_survive_a_closed_reader() {
    assert_clean(&["doctor"]);
    assert_clean(&["version"]);
}

/// The other half of the contract: the unpiped output is untouched. `lore version` is the
/// one line whose exact shape is cheap to pin.
#[test]
fn normal_output_is_unchanged() {
    let out = Command::new(LORE).arg("version").output().expect("running lore version");
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    assert_eq!(stdout, format!("lore {}\n", env!("CARGO_PKG_VERSION")));

    let (_tmp, dir) = data_dir();
    let out = Command::new(LORE)
        .args(["intent", "status", "--data-dir", dir.to_str().expect("utf8 path")])
        .output()
        .expect("running lore intent status");
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    assert!(
        stdout.lines().count() > 3,
        "expected a multi-line status to pipe into `head -3`, got:\n{stdout}"
    );
    assert!(stdout.starts_with("intent routing:"), "unexpected first line:\n{stdout}");
}

/// Errors still reach stderr and still exit non-zero — the clean-exit path must not swallow
/// real failures just because stdout went away.
#[test]
fn a_real_error_still_fails_with_a_closed_reader() {
    let (_tmp, dir) = data_dir();
    let (ok, stderr) = run_into_closed_pipe(&[
        "context",
        "--format",
        "nonsense",
        "--data-dir",
        dir.to_str().expect("utf8 path"),
    ]);
    assert!(!ok, "an unknown --format must still exit non-zero");
    assert!(stderr.contains("unknown --format"), "expected the error on stderr:\n{stderr}");
}
