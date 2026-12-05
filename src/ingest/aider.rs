//! aider connector.
//!
//! Reads the plaintext/markdown transcripts aider writes into the repo working dir:
//! `.aider.chat.history.md` (primary — user turns are `#### `-prefixed, assistant text is
//! plain markdown, edits show as `> Applied edit to <path>`), plus `.aider.input.history`
//! for fine user timestamps. These are **lossy text, not JSON** (PLAN.md §3.1): we retain
//! the raw block per turn, parse leniently (an unrecognized block → `MessageKind::Unknown`,
//! never an Err), and redact secrets before persist. Unlike Claude Code there is no global
//! transcript dir — aider files live at the repo root, so `discover()` scans CWD +
//! `LORE_AIDER_DIR`. One file accumulates many `# aider chat started at` blocks; the MVP-2
//! cut treats a file as one session (splitting on the header is a deferred follow-up).

use std::path::{Path, PathBuf};

use anyhow::Context;

use super::SessionSource;
use crate::model::{AgentKind, CanonicalSession, MessageKind, Turn};
use crate::redact;

#[derive(Default)]
pub struct Aider;

impl Aider {
    /// Dirs to scan for aider files: CWD first, then colon-separated `LORE_AIDER_DIR`.
    fn scan_dirs() -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        if let Ok(cwd) = std::env::current_dir() {
            dirs.push(cwd);
        }
        if let Some(extra) = std::env::var_os("LORE_AIDER_DIR") {
            for p in std::env::split_paths(&extra) {
                if !dirs.contains(&p) {
                    dirs.push(p);
                }
            }
        }
        dirs
    }
}

impl SessionSource for Aider {
    fn id(&self) -> &'static str {
        "aider"
    }

    fn discover(&self) -> anyhow::Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        for dir in Self::scan_dirs() {
            let md = dir.join(".aider.chat.history.md");
            if md.is_file() {
                out.push(md);
            }
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    fn read_session(&self, path: &Path) -> anyhow::Result<CanonicalSession> {
        // Read as bytes and decode leniently: aider appends every session in the repo to this
        // one file, so refusing it over a single invalid byte dropped all of them.
        let bytes = std::fs::read(path)
            .with_context(|| format!("reading aider transcript {}", path.display()))?;
        let text = super::file_text(&bytes);

        let repo_root = path.parent().map(|p| p.display().to_string());
        let mut started_at_ms: Option<i64> = None;
        let mut turns: Vec<Turn> = Vec::new();

        // Streaming block parse: a `#### ` line opens a User turn; subsequent non-`####`,
        // non-header lines accrue as the Assistant response until the next `#### ` / header.
        let mut pending_kind: Option<MessageKind> = None;
        let mut buf = String::new();
        let mut touched: Vec<String> = Vec::new();
        let mut block_start = 0usize;
        // aider prints `> Model: <name> with <format> edit format` (older) or
        // `> Main model: <name> …` (newer) each time it starts; the replies that follow are that
        // model's until the next banner.
        let mut current_model: Option<String> = None;

        let flush = |kind: Option<MessageKind>,
                     model: &Option<String>,
                     buf: &mut String,
                     touched: &mut Vec<String>,
                     turns: &mut Vec<Turn>,
                     start: usize,
                     end: usize| {
            let Some(kind) = kind else { return };
            let body = buf.trim().to_string();
            if body.is_empty() && touched.is_empty() {
                buf.clear();
                return;
            }
            let raw = serde_json::json!({ "line_range": [start, end], "block": buf.as_str() });
            turns.push(Turn {
                index: turns.len(),
                kind,
                text: redact::redact(&body),
                // aider .md carries no reliable per-turn ts; only the session start header.
                ts_ms: None,
                touched_files: std::mem::take(touched),
                model: (kind == MessageKind::Assistant).then(|| model.clone()).flatten(),
                raw,
            });
            buf.clear();
        };

        for (i, line) in text.lines().enumerate() {
            // Session header: `# aider chat started at 2026-05-02 14:11:22`
            if let Some(ts) = line.strip_prefix("# aider chat started at ") {
                flush(pending_kind.take(), &current_model, &mut buf, &mut touched, &mut turns, block_start, i);
                if started_at_ms.is_none() {
                    started_at_ms = parse_aider_ts(ts.trim());
                }
                continue;
            }
            // User turn opener.
            if let Some(rest) = line.strip_prefix("#### ") {
                flush(pending_kind.take(), &current_model, &mut buf, &mut touched, &mut turns, block_start, i);
                pending_kind = Some(MessageKind::User);
                block_start = i;
                buf.push_str(rest);
                buf.push('\n');
                continue;
            }
            if let Some(rest) = line.strip_prefix("> Model:").or_else(|| line.strip_prefix("> Main model:")) {
                if let Some(name) = rest.split_whitespace().next() {
                    // closes the reply before it: that one was the previous model's
                    flush(pending_kind.take(), &current_model, &mut buf, &mut touched, &mut turns, block_start, i);
                    current_model = Some(name.to_string());
                }
            }
            // `> Applied edit to <path>.` = a touched file. Attributed to whichever turn
            // is currently open — in real aider output that's the Assistant reply.
            if let Some(p) = line.strip_prefix("> Applied edit to ") {
                let p = p.trim().trim_end_matches('.').to_string();
                if !p.is_empty() && !touched.contains(&p) {
                    touched.push(p);
                }
            }
            match pending_kind {
                Some(MessageKind::User) => {
                    // First non-`####` line after a user opener flips to the assistant reply.
                    flush(
                        Some(MessageKind::User),
                        &current_model,
                        &mut buf,
                        &mut touched,
                        &mut turns,
                        block_start,
                        i,
                    );
                    pending_kind = Some(MessageKind::Assistant);
                    block_start = i;
                }
                None => {
                    // Preamble / `> Model:` banner before any `####` opener.
                    pending_kind = Some(MessageKind::Unknown);
                    block_start = i;
                }
                _ => {}
            }
            buf.push_str(line);
            buf.push('\n');
        }
        flush(
            pending_kind.take(),
            &current_model,
            &mut buf,
            &mut touched,
            &mut turns,
            block_start,
            text.lines().count(),
        );

        let native_session_id = format!(
            "aider:{}",
            blake3_8(&format!(
                "{}|{}",
                repo_root.as_deref().unwrap_or(""),
                started_at_ms.unwrap_or(0)
            ))
        );

        Ok(CanonicalSession {
            native_session_id,
            agent: AgentKind::Aider,
            repo_root,
            // Stamped by index.rs from the contemporaneous-commit timeline; aider's .md
            // carries no commit SHA.
            commit: None,
            started_at_ms,
            source_path: Some(path.display().to_string()),
            // aider .md has no version marker; `lore doctor` notes it as absent.
            connector_version: None,
            turns,
            // Markdown has no record boundaries to fail on: every line is text to something.
            unreadable_lines: 0,
        })
    }
}

/// aider header stamp `2026-05-02 14:11:22` (local, no tz) → epoch millis (assume UTC).
fn parse_aider_ts(s: &str) -> Option<i64> {
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|dt| dt.and_utc().timestamp_millis())
}

/// First 8 hex chars of a blake3 digest — enough entropy for a per-session id suffix.
fn blake3_8(s: &str) -> String {
    let h = blake3::hash(s.as_bytes());
    h.to_hex()[..8].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn parses_aider_md_user_assistant_edits_and_redaction() {
        // Assemble the fake key at runtime so no token-shaped literal lives in source (keeps
        // the OSS secret scanner happy); it still triggers the redactor's `sk-ant-…` rule.
        let secret = format!("sk-ant-{}", "a".repeat(30));
        let md = format!(
            "# aider chat started at 2026-05-02 14:11:22\n\
             > Model: gpt-4\n\n\
             #### let's use redb\n\n\
             Switching to redb. key is {secret}\n\
             > Applied edit to src/store.rs.\n"
        );
        let mut f = tempfile::Builder::new().suffix(".md").tempfile().unwrap();
        f.write_all(md.as_bytes()).unwrap();
        f.flush().unwrap();

        let s = Aider.read_session(f.path()).unwrap();
        assert_eq!(s.agent, AgentKind::Aider);
        assert_eq!(s.started_at_ms, parse_aider_ts("2026-05-02 14:11:22"));
        assert!(s.native_session_id.starts_with("aider:"));

        let user = s
            .turns
            .iter()
            .find(|t| t.kind == MessageKind::User)
            .expect("user turn parsed");
        assert!(user.text.contains("redb"));

        let asst = s
            .turns
            .iter()
            .find(|t| t.kind == MessageKind::Assistant)
            .expect("assistant turn parsed");
        assert_eq!(asst.touched_files, vec!["src/store.rs"]);
        assert!(!asst.text.contains(&secret), "secret redacted");
    }

    #[test]
    fn empty_file_is_zero_turns_not_a_panic() {
        let f = tempfile::Builder::new().suffix(".md").tempfile().unwrap();
        let s = Aider.read_session(f.path()).unwrap();
        assert_eq!(s.agent, AgentKind::Aider);
        assert!(s.turns.is_empty());
    }

    #[test]
    fn replies_take_the_model_of_the_banner_before_them() {
        let md = [
            "# aider chat started at 2026-05-02 14:11:22",
            "> Model: gpt-4 with diff edit format",
            "",
            "#### first question",
            "",
            "first answer",
            "",
            "# aider chat started at 2026-05-03 09:00:00",
            "> Main model: claude-sonnet-5-5 with diff edit format",
            "> Weak model: claude-haiku-5-5",
            "",
            "#### second question",
            "",
            "second answer",
            "",
        ]
        .join("\n");
        let mut f = tempfile::Builder::new().suffix(".md").tempfile().unwrap();
        f.write_all(md.as_bytes()).unwrap();
        f.flush().unwrap();

        let s = Aider.read_session(f.path()).unwrap();
        let replies: Vec<(&str, Option<&str>)> = s
            .turns
            .iter()
            .filter(|t| t.kind == MessageKind::Assistant)
            .map(|t| (t.text.as_str(), t.model.as_deref()))
            .collect();
        assert_eq!(
            replies,
            vec![("first answer", Some("gpt-4")), ("second answer", Some("claude-sonnet-5-5"))],
            "the main model, not the weak one, and the second banner does not rename the first reply"
        );
        assert!(s.turns.iter().filter(|t| t.kind == MessageKind::User).all(|t| t.model.is_none()));
    }
}
