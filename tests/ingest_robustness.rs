//! **Ingest that does not lose memory to its encoding** (0.4).
//!
//! Each case here was found by feeding hostile transcripts to the 0.3.0 reader. It never crashed,
//! but in each case it lost memory with exit 0:
//!
//! | Input | 0.3.0 | Now |
//! |---|---|---|
//! | UTF-8 byte-order mark at the start of a file | first record dropped (Claude Code); `session_meta` dropped, so the session lost its repo (Codex) | read |
//! | one invalid byte in an aider history | **every** session in the file dropped | one `U+FFFD`, sessions kept |
//! | invalid byte inside a JSON string | whole record dropped | record kept, one `U+FFFD` |
//! | a line that is not a record at all | dropped silently | dropped and **counted** |
//!
//! The cardinal rule (`ingest/mod.rs`) is lenient and lossless, never hard-fail. These pin the
//! "lossless" half, which the BOM and the strict decode had been breaking without a sound.

use std::path::Path;

use lore::ingest::aider::Aider;
use lore::ingest::claude_code::ClaudeCode;
use lore::ingest::codex::Codex;
use lore::ingest::SessionSource;

const BOM: &[u8] = b"\xEF\xBB\xBF";

fn cc_user(uuid: &str, text: &str) -> String {
    serde_json::json!({
        "type": "user", "uuid": uuid, "parentUuid": null,
        "timestamp": "2026-05-02T14:10:00Z", "cwd": "/work/demo", "version": "2.1.195",
        "message": {"role": "user", "content": text}
    })
    .to_string()
}

fn write(dir: &Path, name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

// --- the byte-order mark -------------------------------------------------------------------

#[test]
fn a_bom_does_not_cost_claude_code_its_first_record() {
    let dir = tempfile::tempdir().unwrap();
    let mut bytes = BOM.to_vec();
    bytes.extend(cc_user("u1", "we decided to keep redb as the store").as_bytes());
    bytes.extend(b"\r\n");
    bytes.extend(cc_user("u2", "and Cytoscape for the canvas").as_bytes());
    bytes.extend(b"\r\n");
    let path = write(dir.path(), "s.jsonl", &bytes);

    let s = ClaudeCode.read_session(&path).unwrap();
    let texts: Vec<&str> = s.turns.iter().map(|t| t.text.as_str()).collect();
    assert_eq!(texts.len(), 2, "both records read, BOM and CRLF notwithstanding: {texts:?}");
    assert!(texts[0].contains("keep redb"), "the record after the BOM survives: {texts:?}");
    assert_eq!(s.repo_root.as_deref(), Some("/work/demo"));
    assert_eq!(s.unreadable_lines, 0);
}

#[test]
fn a_bom_does_not_cost_a_codex_session_its_provenance() {
    // The first Codex record is `session_meta` — the one that carries the repo and the producer
    // version. Behind a BOM it failed to parse, and the session arrived with neither.
    let dir = tempfile::tempdir().unwrap();
    let meta = serde_json::json!({"timestamp": "2026-05-02T14:10:00Z", "type": "session_meta",
        "payload": {"id": "cx1", "cwd": "/work/demo", "cli_version": "0.40.0"}});
    let msg = serde_json::json!({"timestamp": "2026-05-02T14:10:01Z", "type": "response_item",
        "payload": {"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "we decided to keep redb"}]}});
    let mut bytes = BOM.to_vec();
    bytes.extend(format!("{meta}\n{msg}\n").as_bytes());
    let path = write(dir.path(), "rollout-2026-05-02T14-10-00-cx1.jsonl", &bytes);

    let s = Codex.read_session(&path).unwrap();
    assert_eq!(s.repo_root.as_deref(), Some("/work/demo"), "session_meta read through the BOM");
    assert!(s.connector_version.is_some(), "the producer version survives too");
    // `session_meta` is itself kept as an `Unknown` turn (lossless by design), so assert on the
    // user turn rather than on a count.
    assert!(s.turns.iter().any(|t| t.text.contains("keep redb")), "the message is read too");
}

#[test]
fn a_bom_does_not_cost_aider_its_header() {
    let dir = tempfile::tempdir().unwrap();
    let mut bytes = BOM.to_vec();
    bytes.extend(
        b"# aider chat started at 2026-05-02 14:10:00\n\n#### let's use redb\n\nOk, redb it is.\n",
    );
    let path = write(dir.path(), ".aider.chat.history.md", &bytes);

    let s = Aider.read_session(&path).unwrap();
    assert!(s.started_at_ms.is_some(), "the header behind the BOM still dates the session");
    assert!(s.turns.iter().any(|t| t.text.contains("redb")));
}

// --- invalid UTF-8 ---------------------------------------------------------------------------

#[test]
fn one_bad_byte_does_not_drop_an_aider_history() {
    // aider appends every session in a repo to this one file, so refusing the file over one byte
    // lost all of them — 0 sessions, exit 0.
    let dir = tempfile::tempdir().unwrap();
    let mut bytes = b"# aider chat started at 2026-05-02 14:10:00\n\n#### let's use redb\n\nOk.\n\n\
        #### a later question with a bad byte "
        .to_vec();
    bytes.push(0xFF);
    bytes.extend(b" here\n\nanswer\n");
    let path = write(dir.path(), ".aider.chat.history.md", &bytes);

    let s = Aider.read_session(&path).expect("a bad byte is not a reason to refuse the file");
    assert!(s.turns.iter().any(|t| t.text.contains("redb")), "the earlier session survives");
    let later = s.turns.iter().find(|t| t.text.contains("bad byte")).expect("the later turn too");
    assert!(later.text.contains('\u{FFFD}'), "the byte becomes a replacement character");
}

#[test]
fn a_bad_byte_inside_a_record_costs_a_character_not_the_record() {
    // Binary tool output pasted into a transcript, or a multi-byte character torn by a crash.
    let dir = tempfile::tempdir().unwrap();
    let line = cc_user("u1", "we decided to keep redb XX as the store");
    let mut bytes = line.replace("XX", "\u{1}").into_bytes();
    let at = bytes.iter().position(|b| *b == 1).unwrap();
    bytes[at] = 0xC3; // a lead byte with no continuation: invalid UTF-8, inside a JSON string
    bytes.push(b'\n');
    let path = write(dir.path(), "s.jsonl", &bytes);

    let s = ClaudeCode.read_session(&path).unwrap();
    assert_eq!(s.turns.len(), 1, "the record is kept");
    assert!(s.turns[0].text.contains("keep redb"));
    assert!(s.turns[0].text.contains('\u{FFFD}'));
    assert_eq!(s.unreadable_lines, 0, "repaired, not skipped");
}

// --- counting what is left out -------------------------------------------------------------

#[test]
fn lines_that_are_not_records_are_counted_not_hidden() {
    let dir = tempfile::tempdir().unwrap();
    let mut bytes = Vec::new();
    bytes.extend(b"\xff\xfe not json at all\n"); // garbage, and not UTF-8 either
    bytes.extend(b"{\"type\": \"user\", \"message\": \n"); // a complete line that is not JSON
    bytes.extend(b"\x00\x00\x00\x00\n"); // NUL padding, as a crashed writer leaves
    bytes.extend(b"\n   \n"); // blank lines are not unreadable — there is nothing to read
    bytes.extend(cc_user("u1", "we decided to keep redb").as_bytes());
    bytes.push(b'\n');
    let path = write(dir.path(), "s.jsonl", &bytes);

    let s = ClaudeCode.read_session(&path).unwrap();
    assert_eq!(s.turns.len(), 1, "the good record is still read");
    assert_eq!(s.unreadable_lines, 3, "and the three that were not records are counted");
}

#[test]
fn valid_json_that_is_not_a_known_record_still_becomes_unknown_not_unreadable() {
    // The other half of the contract: a well-formed record of an unknown type is kept as an
    // `Unknown` turn. Only lines that are not records at all count as unreadable.
    let dir = tempfile::tempdir().unwrap();
    let odd = serde_json::json!({"type": "some-future-record", "uuid": "f1", "payload": {"x": 1}});
    let path = write(dir.path(), "s.jsonl", format!("{odd}\n[1,2,3]\n").as_bytes());

    let s = ClaudeCode.read_session(&path).unwrap();
    assert_eq!(s.unreadable_lines, 0, "both lines are JSON: neither is unreadable");
}

// --- end to end: `lore index` says so ------------------------------------------------------

#[test]
fn lore_index_reports_a_partial_read_instead_of_a_clean_one() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    std::fs::create_dir(&sessions).unwrap();
    let mut bytes = b"not a record\nalso not a record\n".to_vec();
    bytes.extend(cc_user("u1", "we decided to keep redb").as_bytes());
    bytes.push(b'\n');
    write(&sessions, "s.jsonl", &bytes);

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_lore"))
        .arg("index")
        .arg("--sessions")
        .arg(&sessions)
        .arg("--data-dir")
        .arg(dir.path().join("store"))
        .output()
        .unwrap();
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("2 unreadable line(s) left out"), "per file: {stderr}");
    assert!(stderr.contains("2 line(s) across these transcripts"), "in the total: {stderr}");
}
