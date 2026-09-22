//! Shutdown durability of the MCP server: a note written over the wire must be in redb, and
//! the WAL empty, once `lore mcp` exits cleanly.
//!
//! This is a regression for a specific ordering bug. `memory.note` skips the checkpoint on
//! purpose (note latency must not scale with graph size), so between the write and the next
//! checkpoint a note lives *only* in the WAL — and notes are the one node class no re-index
//! can rebuild. `serve_stdio` therefore takes a final checkpoint on the way out.
//!
//! Moving handler store access to `spawn_blocking` opened a window in that: `block_on`
//! returning means the serve future finished, not that in-flight blocking work has. rmcp keeps
//! draining handlers for a few seconds after EOF, so a `memory.note` could still complete
//! *after* the final checkpoint and be left WAL-only. The fix is to drop the runtime — which
//! waits for started blocking tasks — before checkpointing.
//!
//! **What this test does and does not cover.** It holds the end-to-end durability contract: a
//! note written over the wire is in redb, and the WAL empty, after a clean exit. It does
//! **not** reproduce the ordering race — verified by reverting the fix, with which it still
//! passes, because a single small note finishes well before `block_on` returns. Reproducing
//! the race reliably would need the blocking work to still be outstanding at EOF, which is a
//! timing dependency this suite is better off without. The fix rests on Tokio's documented
//! drop semantics (a dropped runtime waits for started blocking tasks), not on this test.

#![cfg(feature = "mcp")]

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long the server gets to exit after EOF before we call it hung.
///
/// Generous next to a clean shutdown (milliseconds) and short next to a test-runner timeout.
/// The point is to fail with a message naming the problem rather than to time the shutdown.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(10);

/// Drive `lore mcp` over stdio: initialize, write a note, then close stdin and let it exit.
#[test]
fn a_note_survives_clean_shutdown_with_an_empty_wal() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("store");

    let mut child = Command::new(env!("CARGO_BIN_EXE_lore"))
        .args(["mcp", "--data-dir", data_dir.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn lore mcp");

    {
        let stdin = child.stdin.as_mut().expect("stdin");
        for line in [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"memory.note","arguments":{"text":"shutdown regression: this note must reach redb","topic":"shutdown"}}}"#,
        ] {
            writeln!(stdin, "{line}").expect("write request");
        }
        stdin.flush().expect("flush");
        // Dropping stdin at the end of this scope is the EOF that starts shutdown.
    }
    child.stdin.take();

    // Bounded wait rather than `wait_with_output()`. A hang during EOF handling is one of the
    // failures this test exists to catch, and an unbounded wait would express it as the whole
    // suite stalling until the runner's timeout — with no indication of which test or why.
    let deadline = Instant::now() + SHUTDOWN_DEADLINE;
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll lore mcp") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait(); // reap, so we don't leave a zombie behind
            panic!("lore mcp did not exit within {SHUTDOWN_DEADLINE:?} of stdin EOF");
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    // Safe to read after exit: the responses here are a few hundred bytes, far short of the
    // pipe buffer, so the child never blocks on a full stdout while we poll.
    let mut output = Vec::new();
    child.stdout.take().expect("stdout").read_to_end(&mut output).expect("read stdout");
    assert!(status.success(), "server exited with {status:?}");

    // The note was acknowledged over the wire. The tool result is a JSON string *inside* the
    // envelope, so its own quotes arrive escaped — match on the envelope instead.
    let stdout = String::from_utf8_lossy(&output);
    assert!(stdout.contains(r#""id":2"#), "no response to the note call: {stdout}");
    assert!(stdout.contains(r#""isError":false"#), "note call errored: {stdout}");

    // ...and the final checkpoint folded it in: an empty WAL means nothing is left living
    // only there. A non-empty WAL here is the bug this test exists for.
    let wal = std::fs::metadata(data_dir.join("wal.log")).map(|m| m.len()).unwrap_or(0);
    assert_eq!(wal, 0, "WAL must be empty after a clean shutdown, found {wal} byte(s)");

    // Reopening finds the note in the durable store, not via WAL replay.
    let store = lore::store::Store::open(&data_dir).expect("reopen");
    assert_eq!(store.uncheckpointed(), 0, "nothing should need replaying");
    let hit = store
        .graph
        .nodes
        .values()
        .any(|n| n.body.contains("this note must reach redb"));
    assert!(hit, "the note is not in the checkpointed graph");
}
