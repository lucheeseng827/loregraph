//! Ingest seam — one [`SessionSource`] per agent on-disk format.
//!
//! Every connector lowers a vendor's volatile on-disk shape into the [`CanonicalSession`]
//! IR (PLAN.md §5). The PoC ships the Claude Code connector; Codex / aider / Cursor /
//! OpenRouter land in Beta, each behind a feature and gated by the producer's version
//! string (the formats are undocumented and drift). The cardinal rule: **lenient +
//! lossless, never hard-fail** — an unrecognized record becomes a `MessageKind::Unknown`
//! turn, never a parse error that drops the session.
//!
//! ## Incremental feed (`ARCHITECTURE.md` §9.1)
//!
//! A transcript is re-read on every `lore index`, so the second run re-parses, re-redacts and
//! **re-embeds** work it already did. [`SourceCursor`] + [`plan_read`] make that decision
//! explicit: skip a file that is provably unchanged, tail-read one that only grew, and fall
//! back to a full read for anything else (an in-place rewrite, a truncation, a replacement).
//!
//! The validity key is a **content fingerprint**, never `(mtime, size)`: a same-size rewrite,
//! a restored timestamp (`cp -p`, a backup restore, a checkout) or a swapped file all leave
//! metadata identical, and aider *rewrites* its markdown history in place rather than
//! appending. Hashing a transcript is trivial next to re-embedding it.

pub mod aider;
pub mod claude_code;
pub mod codex;

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::CanonicalSession;

/// The UTF-8 byte-order mark. Windows tools write one at the start of a file (PowerShell's
/// `Out-File`, Notepad), and it is not whitespace to `str::trim`.
const BOM: &[u8] = b"\xEF\xBB\xBF";

/// One transcript line as text: a leading byte-order mark removed, invalid UTF-8 replaced with
/// U+FFFD, surrounding whitespace trimmed. `None` for a blank line.
///
/// Both halves are about not losing a record to its encoding. A BOM left in place makes the first
/// record of the file `\u{feff}{…}`, which no JSON parser accepts — and for Codex that record is
/// `session_meta`, so the session lost its repo and producer version along with it. An invalid
/// byte inside a string value (binary tool output, a torn multi-byte character) used to drop the
/// whole line; decoded lossily it costs one replacement character and the record survives, still
/// valid JSON.
pub(crate) fn line_text(raw: &[u8]) -> Option<Cow<'_, str>> {
    let raw = raw.strip_prefix(BOM).unwrap_or(raw);
    match String::from_utf8_lossy(raw) {
        Cow::Borrowed(s) => {
            let t = s.trim();
            (!t.is_empty()).then_some(Cow::Borrowed(t))
        }
        Cow::Owned(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| Cow::Owned(t.to_string()))
        }
    }
}

/// A whole transcript as text, by the same rules as [`line_text`]: a leading BOM removed and
/// invalid UTF-8 replaced rather than refused. For the markdown connector, which reads a file whole
/// — refusing it over one bad byte dropped every session the file had ever accumulated.
pub(crate) fn file_text(bytes: &[u8]) -> Cow<'_, str> {
    String::from_utf8_lossy(bytes.strip_prefix(BOM).unwrap_or(bytes))
}

/// Session-level context that lives in a transcript's *early* records (`cwd`, the commit, the
/// producer's version, the start time). A tail read may never see those records, so the cursor
/// carries them forward — otherwise resuming a session would silently drop its provenance.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionHeader {
    pub native_session_id: String,
    pub repo_root: Option<String>,
    pub commit: Option<String>,
    pub connector_version: Option<String>,
    pub started_at_ms: Option<i64>,
}

impl SessionHeader {
    /// The header of an already-parsed session (what a full read learned).
    pub fn of(s: &CanonicalSession) -> Self {
        SessionHeader {
            native_session_id: s.native_session_id.clone(),
            repo_root: s.repo_root.clone(),
            commit: s.commit.clone(),
            connector_version: s.connector_version.clone(),
            started_at_ms: s.started_at_ms,
        }
    }

    /// Fill any field this header is missing from `other` (used when a tail read happens to
    /// re-learn something the cursor never captured).
    pub fn backfill(&mut self, other: &SessionHeader) {
        if self.native_session_id.is_empty() {
            self.native_session_id = other.native_session_id.clone();
        }
        self.repo_root = self.repo_root.take().or_else(|| other.repo_root.clone());
        self.commit = self.commit.take().or_else(|| other.commit.clone());
        self.connector_version = self
            .connector_version
            .take()
            .or_else(|| other.connector_version.clone());
        self.started_at_ms = self.started_at_ms.or(other.started_at_ms);
    }
}

/// Where a previous read of this file stopped, and what it knew.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Resume {
    /// Byte offset of the first unread record. Always a record boundary.
    pub offset: u64,
    /// The `Turn::index` to give the next turn. **Absolute**, because node identity is
    /// `session:index:hash(text)` — restarting the counter would fork every node in the file.
    pub next_index: usize,
    /// Session-level context learned by the earlier read.
    pub header: SessionHeader,
}

/// One (possibly partial) read of a transcript.
pub struct SessionSlice {
    pub session: CanonicalSession,
    /// Bytes of the file this read consumed — the next resume point. Stops at the **last
    /// complete record**, so a half-written trailing line (an agent writing right now) is
    /// re-read intact next run instead of being parsed in half.
    pub consumed: u64,
    /// The `Turn::index` the next read should start from.
    pub next_index: usize,
    /// True when only the bytes after [`Resume::offset`] were parsed.
    pub incremental: bool,
}

/// What a cursor says to do with a file.
#[derive(Debug, Clone, PartialEq)]
pub enum FeedAction {
    /// Provably unchanged since the last run — do not read, parse or embed it.
    Skip,
    /// Read the whole file (no cursor, an in-place rewrite, or a non-resumable format).
    Full,
    /// Parse only the tail after the recorded offset.
    Tail(Resume),
}

/// A durable per-file read cursor. Persisted by the store (`cursors` table); the *decision* it
/// drives lives in [`plan_read`] so it can be tested without a store or a filesystem.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceCursor {
    pub source_id: String,
    pub path: String,
    /// File length when it was last read.
    pub len: u64,
    /// Bytes consumed (a record boundary; equals `len` for a fully-consumed file).
    pub offset: u64,
    /// `blake3(bytes[..offset])` — the validity key. See the module docs for why not mtime.
    pub prefix_hash: String,
    pub next_index: usize,
    pub header: SessionHeader,
    pub turns_ingested: usize,
    pub updated_ms: i64,
}

impl SourceCursor {
    /// The cursor key: `"<source_id>\u{1}<path>"`. `\u{1}` cannot occur in a path, so the two
    /// halves can never run together.
    pub fn key(source_id: &str, path: &str) -> String {
        format!("{source_id}\u{1}{path}")
    }
}

/// blake3 hex of a byte range — the cursor validity key.
pub fn fingerprint(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Decide how to read `bytes` given what a previous run recorded.
///
/// Conservative by construction: every uncertain case widens to [`FeedAction::Full`], and a full
/// read is always correct because node ids are content-addressed (re-ingest is an idempotent
/// upsert). A cursor may only ever cause *more* work, never less-than-correct work.
pub fn plan_read(cursor: Option<&SourceCursor>, resumable: bool, bytes: &[u8]) -> FeedAction {
    let len = bytes.len() as u64;
    let Some(c) = cursor else {
        return FeedAction::Full;
    };
    // Shorter than what we already consumed: truncated, rotated, or a different file entirely.
    if c.offset > len {
        return FeedAction::Full;
    }
    // The bytes we previously consumed must still be exactly those bytes. This is the check
    // that catches an in-place rewrite of the same length — the one `(mtime, size)` misses.
    if fingerprint(&bytes[..c.offset as usize]) != c.prefix_hash {
        return FeedAction::Full;
    }
    if c.offset == len {
        return FeedAction::Skip;
    }
    if resumable {
        return FeedAction::Tail(Resume {
            offset: c.offset,
            next_index: c.next_index,
            header: c.header.clone(),
        });
    }
    FeedAction::Full
}

/// Split the bytes at or after `from` into **complete** lines, and report how far that
/// consumes the file.
///
/// A trailing fragment with no newline is deliberately left unconsumed: transcripts are written
/// live, and parsing half a JSON record — or worse, recording that we consumed it — would drop
/// that record forever. Returns `(lines, consumed_offset)` where `consumed_offset` is absolute.
pub fn complete_lines(bytes: &[u8], from: u64) -> (Vec<&[u8]>, u64) {
    let start = (from as usize).min(bytes.len());
    let tail = &bytes[start..];
    let end_rel = match tail.iter().rposition(|b| *b == b'\n') {
        Some(i) => i + 1,
        None => 0,
    };
    let lines: Vec<&[u8]> = tail[..end_rel]
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .collect();
    (lines, (start + end_rel) as u64)
}

/// A connector over one agent's transcript format.
pub trait SessionSource {
    /// Stable connector id (`claude_code`, `codex`, …).
    fn id(&self) -> &'static str;

    /// Find candidate transcript files for this source on the local machine.
    fn discover(&self) -> anyhow::Result<Vec<PathBuf>>;

    /// Parse one transcript file into a normalized session (secrets already redacted).
    fn read_session(&self, path: &Path) -> anyhow::Result<CanonicalSession>;

    /// Whether a byte offset into this format is a valid resume point — i.e. the producer
    /// **appends** and never rewrites. True for the JSONL transcripts (Claude Code, Codex);
    /// false for aider, which rewrites its markdown in place.
    fn resumable(&self) -> bool {
        false
    }

    /// Parse `bytes` (the whole file, already read by the caller) into a slice, resuming from
    /// `resume` when the connector supports it.
    ///
    /// The default implementation is a **full read from disk** and ignores `resume`; it is
    /// correct for any connector, which is why it is the default. It records
    /// `consumed = bytes.len()` — the length of what the *caller* hashed — so a file that
    /// changed between the caller's read and this one is simply re-read in full next run
    /// rather than being recorded as consumed past what we validated.
    fn read_slice(
        &self,
        path: &Path,
        bytes: &[u8],
        _resume: Option<&Resume>,
    ) -> anyhow::Result<SessionSlice> {
        let session = self.read_session(path)?;
        let next_index = session.turns.len();
        Ok(SessionSlice {
            session,
            consumed: bytes.len() as u64,
            next_index,
            incremental: false,
        })
    }
}

/// The connectors available in this build. Cursor/OpenRouter join here behind their cargo
/// features as they land.
pub fn registry() -> Vec<Box<dyn SessionSource>> {
    vec![
        Box::new(claude_code::ClaudeCode),
        Box::new(codex::Codex),
        Box::new(aider::Aider),
    ]
}

/// Look up a connector by id.
pub fn by_id(id: &str) -> Option<Box<dyn SessionSource>> {
    registry().into_iter().find(|s| s.id() == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cursor(offset: u64, len: u64, hash: &str) -> SourceCursor {
        SourceCursor {
            source_id: "claude_code".into(),
            path: "/t.jsonl".into(),
            len,
            offset,
            prefix_hash: hash.to_string(),
            next_index: 3,
            header: SessionHeader::default(),
            turns_ingested: 3,
            updated_ms: 0,
        }
    }

    #[test]
    fn unchanged_file_is_skipped_and_grown_file_is_tailed() {
        let base = b"a\nb\nc\n";
        let c = cursor(base.len() as u64, base.len() as u64, &fingerprint(base));
        assert_eq!(plan_read(Some(&c), true, base), FeedAction::Skip);

        let grown = b"a\nb\nc\nd\n";
        match plan_read(Some(&c), true, grown) {
            FeedAction::Tail(r) => {
                assert_eq!(r.offset, base.len() as u64);
                assert_eq!(r.next_index, 3, "turn numbering continues, never restarts");
            }
            other => panic!("expected a tail read, got {other:?}"),
        }
        // A non-resumable format (aider rewrites in place) re-reads the whole thing instead.
        assert_eq!(plan_read(Some(&c), false, grown), FeedAction::Full);
    }

    #[test]
    fn same_size_rewrite_is_not_mistaken_for_unchanged() {
        // The exact failure `(mtime, size)` misses: identical length, different bytes.
        let base = b"a\nb\nc\n";
        let rewritten = b"a\nb\nX\n";
        let c = cursor(base.len() as u64, base.len() as u64, &fingerprint(base));
        assert_eq!(plan_read(Some(&c), true, rewritten), FeedAction::Full);
        // Truncation (log rotation, a fresh file that reused the path) also re-reads.
        assert_eq!(plan_read(Some(&c), true, b"a\n"), FeedAction::Full);
        assert_eq!(plan_read(None, true, base), FeedAction::Full);
    }

    #[test]
    fn a_partial_trailing_record_is_never_consumed() {
        let (lines, consumed) = complete_lines(b"{\"a\":1}\n{\"b\":2}\n{\"c\"", 0);
        assert_eq!(lines.len(), 2, "the half-written third record is held back");
        assert_eq!(consumed, 16, "consumed stops at the last newline");
        // Resuming from there picks the third record up once it is complete.
        let (lines, consumed) = complete_lines(b"{\"a\":1}\n{\"b\":2}\n{\"c\":3}\n", consumed);
        assert_eq!(lines.len(), 1);
        assert_eq!(consumed, 24);
        // An empty tail consumes nothing.
        assert_eq!(complete_lines(b"", 0).1, 0);
    }
}
