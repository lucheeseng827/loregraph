//! The store — fuses chat + repo into the memory graph and persists it durably.
//!
//! Durability is the redb + write-ahead-log (WAL) crash-safe commit protocol from
//! `ARCHITECTURE.md`:
//!
//! - **Ingest** builds a batch of mutations ([`WalRecord`]s), appends them to the WAL, and
//!   `fsync`s — that fsync is the **ACK boundary** — *then* applies them to the in-memory
//!   [`MemGraph`] + [`BruteForceIndex`]. A crash after the fsync loses nothing: the records
//!   are replayed on next open.
//! - **Checkpoint** ([`Store::save`]) folds the in-memory state into **redb** in one ACID
//!   write transaction (redb's own fsync), and *only then* truncates the WAL.
//! - **Recovery** ([`Store::open`]) rebuilds the graph from redb (the committed base), then
//!   replays the WAL tail. Replaying records that a crash left in the WAL *after* a redb
//!   commit is harmless because every upsert is **content-addressed and idempotent** — the
//!   same `(kind, identity)` always yields the same id, so a double-apply is a no-op.
//!
//! redb is pure-Rust ACID (no C deps), keeping the air-gap / static-musl property.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;

use anyhow::Context as _;
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};

use crate::at_rest::{AtRest, RecordPlace};
use crate::coderepo;
use crate::decision;
use crate::embed::{DynEmbedder, Embedder};
use crate::git;
use crate::graph::MemGraph;
use crate::index::VectorIndex;
use crate::ingest::{self, FeedAction, SessionHeader, SessionSource, SourceCursor};
use crate::model::{
    summarize, CanonicalSession, Edge, EdgeKind, MessageKind, Node, NodeId, NodeKind, Provenance,
};

// redb tables: content-addressed key → JSON-serialized value.
const T_NODES: TableDefinition<u128, &[u8]> = TableDefinition::new("nodes");
const T_EDGES: TableDefinition<u128, &[u8]> = TableDefinition::new("edges");
const T_VECS: TableDefinition<u128, &[u8]> = TableDefinition::new("vectors");
// Small key→value store for index metadata (e.g. which embedder built the vectors).
const T_META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
// Per-transcript read cursors (`ARCHITECTURE.md` §9.1): what was read, how far, and the
// content fingerprint that says whether it is still the same file. Key is
// `"<source_id>\u{1}<path>"`; value is a JSON `SourceCursor`.
const T_CURSORS: TableDefinition<&str, &[u8]> = TableDefinition::new("cursors");

/// Which embedder produced the stored vectors. Persisted so a later run can't silently mix
/// vectors of a different model/dimension into the index (cosine across mismatched dims is
/// meaningless and would quietly break recall).
#[derive(Serialize, Deserialize)]
struct EmbedderMeta {
    id: String,
    dim: usize,
}

/// One durable mutation. Ordered so a node always precedes edges that reference it.
#[derive(Clone, Serialize, Deserialize)]
enum WalRecord {
    Node(Node),
    Edge(Edge),
    Vector(NodeId, Vec<f32>),
    /// Forget a node: drop it, its vector and its incident edges, durably.
    ///
    /// A record rather than an out-of-band operation because deletion has to survive a crash
    /// exactly as an insert does. Without it, a kill between the memory mutation and the
    /// checkpoint would replay the *original* upsert on the next open and resurrect what was
    /// deleted — which is the failure mode `ARCHITECTURE.md` §9.2 warns about, arrived at from
    /// the other direction.
    Forget(NodeId),
}

/// On-disk format of the durable state. Bumped when a stored encoding changes in a way an
/// older binary cannot read. Absent from a store written before versioning existed — which is
/// fine, because the redb table encodings are unchanged since then; only the WAL payload moved
/// (see [`encode_wal_record`]), and that is detected on its own bytes.
pub const FORMAT_VERSION: u32 = 1;

// WAL payload tags, inside the `[len][crc32][payload]` envelope. A legacy (pre-binary) payload
// is serde_json, so it always begins with `{` — a value no tag here will ever take.
const WAL_TAG_NODE: u8 = 0;
const WAL_TAG_EDGE: u8 = 1;
const WAL_TAG_VECTOR: u8 = 2;
/// A tombstone. Appended, never a new tag value reused: an older binary reading a WAL that
/// contains one returns `None` from the decoder, which the replay counts as an unreadable record
/// rather than silently ignoring a deletion.
const WAL_TAG_FORGET: u8 = 3;
const LEGACY_JSON_FIRST_BYTE: u8 = b'{';

/// Encode one record as `[tag][payload]`.
///
/// Nodes and edges stay JSON — they are text anyway, and their shape still moves. Vectors do
/// not: JSON-encoding 256 floats means formatting 256 decimals *per vector*, which is exactly
/// the cost [`vec_to_bytes`] removed from the redb path and left on this one. Raw little-endian
/// f32 makes the encode a memcpy and roughly a third of the bytes, on every embedded node of
/// every index run, ahead of an fsync.
fn encode_wal_record(r: &WalRecord) -> Vec<u8> {
    match r {
        WalRecord::Node(n) => {
            let mut b = vec![WAL_TAG_NODE];
            b.extend_from_slice(&serde_json::to_vec(n).expect("serialize wal node"));
            b
        }
        WalRecord::Edge(e) => {
            let mut b = vec![WAL_TAG_EDGE];
            b.extend_from_slice(&serde_json::to_vec(e).expect("serialize wal edge"));
            b
        }
        WalRecord::Forget(id) => {
            let mut b = Vec::with_capacity(1 + 16);
            b.push(WAL_TAG_FORGET);
            b.extend_from_slice(&id.to_le_bytes());
            b
        }
        WalRecord::Vector(id, v) => {
            let mut b = Vec::with_capacity(1 + 16 + v.len() * 4);
            b.push(WAL_TAG_VECTOR);
            b.extend_from_slice(&id.to_le_bytes());
            for x in v {
                b.extend_from_slice(&x.to_le_bytes());
            }
            b
        }
    }
}

/// Decode one `[tag][payload]`. `None` for an unknown tag or a malformed body — the caller
/// treats that like a torn frame and stops, rather than guessing at the rest of the log.
fn decode_wal_record(payload: &[u8]) -> Option<WalRecord> {
    let (&tag, rest) = payload.split_first()?;
    match tag {
        WAL_TAG_NODE => serde_json::from_slice(rest).ok().map(WalRecord::Node),
        WAL_TAG_EDGE => serde_json::from_slice(rest).ok().map(WalRecord::Edge),
        WAL_TAG_VECTOR => {
            if rest.len() < 16 || (rest.len() - 16) % 4 != 0 {
                return None;
            }
            let id = u128::from_le_bytes(rest[..16].try_into().ok()?);
            let vec = rest[16..]
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            Some(WalRecord::Vector(id, vec))
        }
        WAL_TAG_FORGET => {
            if rest.len() != 16 {
                return None;
            }
            Some(WalRecord::Forget(u128::from_le_bytes(rest.try_into().ok()?)))
        }
        _ => None,
    }
}

/// Frame a batch as `[u32 len][u32 crc32][payload]` per record — the on-disk shape shared by
/// the WAL and the read-only inbox, so an inbox segment is replayable by the same code.
///
/// With `seal`, each payload is sealed first, bound to its place (the generation, and indexes
/// counting up from the one given), and the frame is over the sealed bytes ([`crate::at_rest`]).
fn frame_batch(
    recs: &[WalRecord],
    seal: Option<(&dyn AtRest, u64, u64)>,
) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    for (k, r) in recs.iter().enumerate() {
        let payload = match seal {
            Some((seal, generation, first)) => {
                let place = RecordPlace { generation, index: first + k as u64 };
                seal.seal_record(place, &encode_wal_record(r))?
            }
            None => encode_wal_record(r),
        };
        buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        buf.extend_from_slice(&crc32fast::hash(&payload).to_le_bytes());
        buf.extend_from_slice(&payload);
    }
    Ok(buf)
}

/// Publish one batch into the inbox as a **complete, immutable segment**: write a temp file,
/// fsync it, then rename it into place.
///
/// Deliberately one file per batch rather than one long-lived append handle. Two failures come
/// free with that choice, and both are real:
///
/// - **A drained segment cannot be written into a hole.** With an append handle, a writer that
///   drains and deletes the segment leaves this process appending to an unlinked inode — notes
///   that are durable nowhere and that no drain will ever find.
/// - **There is no drain race.** A segment appears atomically and complete, so a writer can
///   never replay a file that is half-written or that grows between its read and its delete.
///
/// Notes are rare and small (a human or an agent typed them), so a file apiece costs nothing.
///
/// The name must be unique, or `rename` silently replaces a segment that is already fsynced and
/// ACKed. `pid` separates processes; nothing separated two publishes by the *same* process inside
/// one millisecond — the first cut hashed `pid:now_ms`, both of which were already in the name, so
/// it added no uniqueness at all. A publish is two fsyncs of a couple of KB, far shorter than a
/// clock tick, so an agent taking several notes in one turn hits this readily.
static SEGMENT_SEQ: AtomicU64 = AtomicU64::new(0);

fn publish_inbox_segment(dir: &Path, recs: &[WalRecord]) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    // Sortable by time first, so a drain applies segments in the order they were published; the
    // counter breaks a same-millisecond tie in that same order (fixed-width hex, so lexicographic
    // order is numeric order) and makes the name unique, so no publish can rename over a durable
    // segment. `tmp` derives from `name`, so it is unique for free.
    let name = format!(
        "{:013}-{}-{:016x}",
        now_ms().max(0),
        std::process::id(),
        SEGMENT_SEQ.fetch_add(1, AtomicOrdering::Relaxed)
    );
    let tmp = dir.join(format!(".{name}.tmp"));
    let dest = dir.join(format!("{name}.log"));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(&frame_batch(recs, None)?)?;
        f.sync_all()?; // the bytes are durable BEFORE the name exists
    }
    std::fs::rename(&tmp, &dest)?;
    // fsync the directory so the rename itself survives a crash, not just the bytes.
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(dest)
}

/// Where rescued notes go when a legacy WAL is refused: `<parent>/<dir-name>-salvaged-notes.jsonl`.
///
/// Deliberately a **sibling** of the data-dir rather than a file inside it. The refusal tells
/// the user to start a fresh `--data-dir`; if the rescue lived in the directory being
/// abandoned, following that advice would delete it.
fn salvage_path(dir: &Path) -> PathBuf {
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "lore".to_string());
    let parent = dir.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!("{name}-salvaged-notes.jsonl"))
}

/// A manual note — the one node class with no upstream source, so the one that cannot be
/// rebuilt by re-indexing. Matches the provenance [`Store::add_note`] stamps.
///
/// Public because it is the line an export draws: everything else in the graph is derived from
/// transcripts and a repo that still exist, and can be rebuilt; these cannot.
pub fn is_manual_note(n: &Node) -> bool {
    n.provenance
        .as_ref()
        .is_some_and(|p| p.extractor == "manual" && p.source_tool == "mcp")
}

/// What a WAL replay found.
struct Replay {
    /// Records in the current format, ready to apply.
    records: Vec<WalRecord>,
    /// Set when the WAL is in the pre-binary JSON format; `records` is then empty and
    /// `salvaged_notes` carries whatever manual notes could be rescued from it.
    legacy: bool,
    salvaged_notes: Vec<Node>,
    /// Where the last intact frame ends. Anything past it is a torn or corrupt tail.
    intact: u64,
    /// How many intact frames there were: the index the next record takes.
    frames: u64,
    /// A sealed log entirely of the previous generation: the records of a checkpoint whose commit
    /// landed and whose truncation did not. They are already in the database, so it does not
    /// matter whether the log is whole: none of it carries anything the database lacks.
    stale: bool,
}

/// CRC-framed write-ahead log: `[u32 len][u32 crc32][payload]` per record.
struct Wal {
    file: File,
    path: PathBuf,
    /// Seals each record before it is framed, for a store kept encrypted at rest.
    seal: Option<Arc<dyn AtRest>>,
    /// This log's generation and the index the next record takes: each sealed record is bound
    /// to both (`RecordPlace`). Unused for a plain store.
    generation: u64,
    next: u64,
    /// Set when a write to the log failed part-way. What is on disk may then be ahead of `next`, or
    /// end in a torn frame, and appending more would reuse an index or land behind the tear, where
    /// replay never reaches. So the log takes nothing more until the store is reopened, and the
    /// reopen's replay settles what is on disk.
    broken: Option<String>,
}

impl Wal {
    fn open(
        path: &Path,
        seal: Option<Arc<dyn AtRest>>,
        generation: u64,
        next: u64,
    ) -> std::io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Wal {
            file,
            path: path.to_path_buf(),
            seal,
            generation,
            next,
            broken: None,
        })
    }

    /// Empty the log and start `generation` at index 0. Called only after the commit that
    /// recorded `generation` in the database.
    fn begin_generation(&mut self, generation: u64) -> std::io::Result<()> {
        // The database already names `generation`: from here, a record sealed for the old one
        // would be taken on replay for the previous log and dropped. So the log moves on first,
        // and if it cannot be emptied it takes nothing more until a reopen recovers it.
        self.generation = generation;
        self.next = 0;
        self.truncate().inspect_err(|e| {
            self.broken = Some(format!("emptying it after a checkpoint failed: {e}"));
        })
    }

    /// Append a batch and `fsync` once — the ACK boundary.
    fn append_batch(&mut self, recs: &[WalRecord]) -> std::io::Result<()> {
        if recs.is_empty() {
            return Ok(());
        }
        if let Some(why) = &self.broken {
            return Err(std::io::Error::other(format!(
                "the write-ahead log takes no more records until the store is reopened ({why})"
            )));
        }
        let buf = frame_batch(
            recs,
            self.seal.as_deref().map(|s| (s, self.generation, self.next)),
        )?;
        let written = self
            .file
            .write_all(&buf)
            .and_then(|()| self.file.flush())
            .and_then(|()| self.file.sync_data()); // fsync = durable ACK
        if let Err(e) = written {
            self.broken = Some(format!("an append failed: {e}"));
            return Err(e);
        }
        self.next += recs.len() as u64;
        Ok(())
    }

    /// Empty the WAL after a successful checkpoint.
    ///
    /// Reopen with `truncate(true)` rather than `set_len(0)` on the live handle: on Windows
    /// the WAL handle is append-only (`FILE_APPEND_DATA` without `FILE_WRITE_DATA`), and
    /// `SetEndOfFile` on such a handle fails with `Access denied (os error 5)`. Recreating the
    /// file zeroes it portably, then we swap back to an append handle for subsequent records.
    fn truncate(&mut self) -> std::io::Result<()> {
        let f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)?;
        f.sync_data()?;
        self.file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        Ok(())
    }

    /// [`Wal::replay_sealed`] for a plain WAL.
    #[cfg(test)]
    fn replay(path: &Path) -> std::io::Result<Replay> {
        Self::replay_sealed(path, None)
    }

    /// Read every intact record; stop at the first torn/corrupt frame (a partial tail from a
    /// crash mid-append) rather than erroring. A missing WAL is an empty replay, but any
    /// other read error propagates — silently dropping an unreadable-but-present WAL would
    /// lose ACKed-but-uncheckpointed mutations and break the durability contract.
    /// The envelope — length, CRC, intact-prefix recovery — is unchanged; only the payload
    /// encoding moved. A payload starting with `{` is a pre-binary JSON record, which this
    /// binary cannot apply; rather than mis-decode it, replay switches to salvage mode and
    /// rescues the manual notes, which are the only records with nothing upstream to rebuild
    /// them from.
    ///
    /// With `seal`, each record is opened first, at its place: the generation given and its index
    /// in the log. A frame whose CRC holds but which does not open there is an error, not a torn
    /// tail: it was written whole, under another key, at another place, or by someone without
    /// one. The one exception is a log entirely of the previous generation
    /// ([`Replay::stale`]).
    fn replay_sealed(path: &Path, seal: Option<(&dyn AtRest, u64)>) -> std::io::Result<Replay> {
        let empty = Replay {
            records: Vec::new(),
            legacy: false,
            salvaged_notes: Vec::new(),
            intact: 0,
            frames: 0,
            stale: false,
        };
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(empty),
            Err(e) => return Err(e),
        };
        let mut recs = Vec::new();
        let mut legacy = false;
        let mut salvaged_notes = Vec::new();
        let mut i = 0usize;
        let mut frames = 0u64;
        let mut stale = false;
        while i + 8 <= bytes.len() {
            let len = u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
            let crc = u32::from_le_bytes(bytes[i + 4..i + 8].try_into().unwrap());
            let start = i + 8;
            let Some(end) = start.checked_add(len) else { break };
            if end > bytes.len() {
                break; // torn tail
            }
            let framed = &bytes[start..end];
            if crc32fast::hash(framed) != crc {
                break; // corrupt tail
            }
            let opened;
            let payload = match seal {
                Some((seal, generation)) => {
                    let here = RecordPlace { generation, index: frames };
                    let misplaced = |why: String| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "WAL record {frames} (byte offset {i}) does not open at its place \
                                 in generation {generation}: {why}"
                            ),
                        )
                    };
                    opened = if stale {
                        // Once the log is the previous generation's, every record must be.
                        let previous = RecordPlace { generation: generation - 1, ..here };
                        seal.open_record(previous, framed).map_err(|e| misplaced(e.to_string()))?
                    } else {
                        match seal.open_record(here, framed) {
                            Ok(p) => p,
                            // Only a log that starts in the previous generation may be one.
                            Err(e) if frames == 0 && generation > 0 => {
                                let previous = RecordPlace { generation: generation - 1, ..here };
                                let p = seal
                                    .open_record(previous, framed)
                                    .map_err(|_| misplaced(e.to_string()))?;
                                stale = true;
                                p
                            }
                            Err(e) => return Err(misplaced(e.to_string())),
                        }
                    };
                    &opened[..]
                }
                None => framed,
            };
            if payload.first() == Some(&LEGACY_JSON_FIRST_BYTE) {
                legacy = true;
                // Keep scanning: a note can sit anywhere in the log, and every frame here is
                // CRC-intact, so there is no reason to stop at the first one.
                if let Ok(WalRecord::Node(n)) = serde_json::from_slice::<WalRecord>(payload) {
                    if is_manual_note(&n) {
                        salvaged_notes.push(n);
                    }
                }
            } else {
                match decode_wal_record(payload) {
                    Some(r) => recs.push(r),
                    // This frame passed both its length and CRC checks, so it is not a torn
                    // tail — it is a record we do not understand, and everything after it is
                    // equally ACKed. Breaking here would return success while silently
                    // dropping all of it. The realistic path: a newer binary writes a tag this
                    // one doesn't know and crashes before `save()` stamps `format_version`, so
                    // the version guard never fires and only the bytes give it away.
                    None => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("unrecognized WAL payload at byte offset {i}"),
                        ))
                    }
                }
            }
            i = end;
            frames += 1;
        }
        if legacy {
            recs.clear();
        }
        Ok(Replay { records: recs, legacy, salvaged_notes, intact: i as u64, frames, stale })
    }
}

/// What one [`Store::feed`] call did with a transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedOutcome {
    /// Provably unchanged since the last run — not read, not parsed, not embedded.
    Skipped,
    /// Ingested `turns` turns; `incremental` when only the file's tail was parsed;
    /// `unreadable` lines of the slice that were not records and were skipped.
    Ingested { turns: usize, incremental: bool, unreadable: usize },
}

/// How this process holds the durable store.
///
/// redb takes an **exclusive** advisory lock for a writer and a **shared** one for a reader, so
/// the two modes are what the process model is made of: one writer, or any number of readers
/// (`ARCHITECTURE.md` §9.3). A swarm of recall-only agents runs read-only; the one process
/// that refreshes memory runs read-write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    ReadWrite,
    ReadOnly,
}

impl Access {
    pub fn tag(self) -> &'static str {
        match self {
            Access::ReadWrite => "read-write",
            Access::ReadOnly => "read-only",
        }
    }
}

/// The redb handle this process keeps, if any.
///
/// A writer holds the database — and therefore redb's **exclusive** lock — for its whole life.
/// A reader does not: it rehydrates into memory and then **drops** the handle, releasing the
/// lock within milliseconds of opening. That asymmetry is what makes a swarm work at all,
/// because redb's exclusive lock excludes readers too: a long-lived reader that kept its lock
/// would block every `lore index`, which is the same starvation with the roles swapped.
///
/// Releasing costs nothing here because the graph is already fully RAM-resident — `MemGraph`
/// and the vector index are rehydrated at open and redb is never consulted per query
/// (`ARCHITECTURE.md` §2.4). The reader's cost is that its snapshot ages; [`Store::reload`] is
/// how it catches up.
enum Db {
    Rw(Database),
    Snapshot,
}

/// Where durable mutations are appended before they reach redb.
///
/// In read-write mode that is the store's own WAL. In read-only mode the redb lock belongs to
/// someone else, so an append-only **inbox segment** private to this process takes its place
/// (§9.4): same framing, same CRC, same fsync-is-the-ACK contract — it is a WAL segment that a
/// later writer drains. That is what lets an agent in a read-only swarm still record a note.
enum Journal {
    Main(Wal),
    /// No file handle: each batch is published as its own complete segment (see
    /// [`publish_inbox_segment`]). `mine` keeps what this process wrote so a snapshot
    /// [`Store::reload`] can re-apply it — a refresh must never cost an agent the note it just
    /// took, whether or not a writer has drained it yet.
    Inbox { dir: PathBuf, mine: Vec<WalRecord> },
}

/// Ids mutated since the last checkpoint — what [`Store::save`] has to write.
///
/// **Invariant (delta checkpoint): the graph is append-only.** A full rewrite implicitly drops
/// whatever left memory; a delta rewrite does not. The first change that removes or merges nodes
/// must land tombstones in the same commit, or deleted nodes survive in redb and come back on
/// the next rehydrate. See `ARCHITECTURE.md` §9.2.
#[derive(Default)]
struct Dirty {
    nodes: std::collections::HashSet<NodeId>,
    /// Indices into `MemGraph::edges` (stable: edges are only ever appended).
    edges: std::collections::HashSet<usize>,
    vecs: std::collections::HashSet<NodeId>,
    cursors: std::collections::HashSet<String>,
    /// Nodes (and their vectors) to **remove** from redb at the next checkpoint.
    ///
    /// The delta checkpoint only ever inserted, so a node that left memory simply kept its
    /// durable row and came back on the next rehydrate. These are the tombstones that close
    /// that hole: `save()` issues real `remove()` calls for them.
    deleted_nodes: std::collections::HashSet<NodeId>,
    /// Durable edge keys to remove — incident edges of a forgotten node.
    deleted_edges: std::collections::HashSet<u128>,
    /// Rewrite everything regardless (`lore index --full`, or a store whose encoding changed).
    all: bool,
}

impl Dirty {
    fn is_empty(&self) -> bool {
        !self.all
            && self.nodes.is_empty()
            && self.edges.is_empty()
            && self.vecs.is_empty()
            && self.cursors.is_empty()
            // A checkpoint whose only work is deletion must still run, or the rows it was meant
            // to remove stay on disk and the deletion silently does not happen.
            && self.deleted_nodes.is_empty()
            && self.deleted_edges.is_empty()
    }
    fn clear(&mut self) {
        self.all = false;
        self.nodes.clear();
        self.edges.clear();
        self.vecs.clear();
        self.cursors.clear();
        // Must be cleared too. Left behind, `is_empty()` never returns true again, so every
        // later no-op refresh opens a write transaction and re-issues the same removals — which
        // would quietly cost the "a refresh that changed nothing is free" property that makes
        // `lore index` viable from a hook.
        self.deleted_nodes.clear();
        self.deleted_edges.clear();
    }
}

pub struct Store {
    dir: PathBuf,
    pub graph: MemGraph,
    pub index: VectorIndex,
    embedder: DynEmbedder,
    db: Db,
    journal: Journal,
    access: Access,
    canon: CanonCache,
    /// Per-transcript read cursors, keyed by [`SourceCursor::key`].
    cursors: HashMap<String, SourceCursor>,
    dirty: Dirty,
    /// `(len, mtime)` of `graph.redb` when this snapshot was taken — how a read-only store
    /// notices the writer moved on. Meaningless (and unused) in read-write mode, where this
    /// process *is* the writer.
    snapshot: Option<(u64, std::time::SystemTime)>,
    /// WAL records written since the last successful checkpoint. Drives [`Store::checkpoint_due`].
    uncheckpointed: usize,
    /// When the last mutation landed, for the idle half of the checkpoint policy.
    last_mutation_ms: i64,
    /// The cipher for a store kept encrypted at rest ([`Store::open_at_rest`]); `None` for a plain
    /// one.
    at_rest: Option<Arc<dyn AtRest>>,
}

/// What a merge changed, or would change. Returned by [`Store::preview_merge`] and
/// [`Store::merge_records`] so `lore import --dry-run` and a real import report the same shape.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeStats {
    /// Content-addressed ids this store had never seen.
    pub nodes_new: usize,
    /// Ids it already held — a re-send, or knowledge you both have.
    pub nodes_existing: usize,
    pub edges_new: usize,
    pub edges_existing: usize,
    /// Vectors adopted verbatim (same embedder on both sides).
    pub vectors_carried: usize,
    /// Vectors recomputed locally because the bundle carried none, or a different embedder's.
    pub vectors_reembedded: usize,
}

impl MergeStats {
    /// Whether this merge would change anything at all.
    pub fn is_noop(&self) -> bool {
        self.nodes_new == 0 && self.edges_new == 0
    }
}

/// Memoized [`canon`], for the life of the `Store`.
///
/// `canonicalize()` is a filesystem syscall, and `rel_path` calls it for **every touched file
/// of every turn** — tens of thousands of `stat`s per index run over the same handful of paths,
/// since a session touches the same files again and again.
///
/// Caching means a path resolved before the run created it keeps its unresolved spelling for
/// the rest of the run. That is the pre-existing behaviour of a path that does not exist
/// (`canon` falls back to the input either way), and ingest reads a transcript of work that has
/// already happened — the files it names are not appearing mid-run.
#[derive(Default)]
struct CanonCache(HashMap<String, String>);

impl CanonCache {
    fn resolve(&mut self, p: &str) -> &str {
        if !self.0.contains_key(p) {
            self.0.insert(p.to_string(), canon(p));
        }
        &self.0[p]
    }
}

/// How many commits `lore index` keeps as Commit nodes by default — how far back a timeline replay
/// goes. Mining costs about half a millisecond a commit with its diff (2,381 commits in 1.2 s on a
/// deep repo), so 2,000 is a second at most; it was 400, a few weeks of an active repo.
pub const DEFAULT_HISTORY: usize = 2000;

/// `--history` as a cap: 0 means the whole history.
pub fn history_cap(history: usize) -> usize {
    if history == 0 { usize::MAX } else { history }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn canon(p: &str) -> String {
    crate::paths::canonical(Path::new(p))
        .ok()
        .map(|x| x.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string())
}

fn basename(p: &str) -> String {
    p.rsplit(['/', '\\']).next().unwrap_or(p).to_string()
}

/// Encode an embedding as raw little-endian `f32` bytes for the redb vectors table. JSON-text
/// encoding of a 256-float vector means formatting 256 floats to decimal *per vector* — at
/// ~23k vectors that dominated `save()`. Raw bytes make the encode a memcpy and shrink the
/// stored size ~4×.
fn vec_to_bytes(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

/// Decode a raw little-endian `f32` byte blob (see [`vec_to_bytes`]). A length that isn't a
/// multiple of 4 means the blob predates the raw-bytes format (was JSON) — surface it rather
/// than return a corrupt vector.
fn bytes_to_vec(b: &[u8]) -> anyhow::Result<Vec<f32>> {
    if b.len() % 4 != 0 {
        anyhow::bail!(
            "vector blob is {} bytes (not a multiple of 4) — this store predates the raw-f32 \
             vector format; re-run `lore index` into a fresh --data-dir",
            b.len()
        );
    }
    Ok(b.chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect())
}

/// `(len, mtime)` of the redb file, for cheap staleness detection by a read-only snapshot.
///
/// Only ever used to decide whether to *re-read* — never to skip work — so the usual "mtime is
/// not a content check" objection does not bite: a missed change costs freshness until the next
/// call, and a spurious change costs one rehydrate.
fn snapshot_stamp(db_path: &Path) -> Option<(u64, std::time::SystemTime)> {
    let m = std::fs::metadata(db_path).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// Treat a missing table as absent rather than an error.
///
/// A read-only opener cannot create tables, and a store checkpointed by an older binary has no
/// `cursors` table — neither is a failure. Any other table error still propagates.
fn optional_table<T>(r: Result<T, redb::TableError>) -> anyhow::Result<Option<T>> {
    match r {
        Ok(t) => Ok(Some(t)),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Whether an open failed because another process already holds the store.
///
/// redb reports this as `DatabaseAlreadyOpen` on every platform with file locks; the string
/// check is the fallback for the (unlikely) case that it arrives wrapped past downcasting.
fn is_lock_conflict(e: &anyhow::Error) -> bool {
    if let Some(redb::DatabaseError::DatabaseAlreadyOpen) = e.downcast_ref::<redb::DatabaseError>()
    {
        return true;
    }
    e.to_string().contains("already open")
}

impl Edge {
    fn into_record(self) -> WalRecord {
        WalRecord::Edge(self)
    }
}

/// Content-addressed edge key (so re-checkpointing the same edge is an idempotent upsert).
fn edge_key(e: &Edge) -> u128 {
    let mut h = blake3::Hasher::new();
    h.update(&e.from.to_le_bytes());
    h.update(&e.to.to_le_bytes());
    h.update(e.kind.tag().as_bytes());
    let mut a = [0u8; 16];
    a.copy_from_slice(&h.finalize().as_bytes()[..16]);
    u128::from_le_bytes(a)
}

/// Repo-scoped `File` identity: the same relative path in two different repos must map to
/// two distinct nodes, or `Touches`/`Contains`/`Defines`/`Produced` edges leak across repos.
/// The display `path` attr stays the bare relative path; only the identity is namespaced.
fn file_identity(repo_ns: &str, rel: &str) -> String {
    format!("{repo_ns}\u{1}{rel}")
}

/// Apply one durable record to memory, recording what the next checkpoint has to write.
fn apply(graph: &mut MemGraph, index: &mut VectorIndex, dirty: &mut Dirty, rec: WalRecord) {
    match rec {
        WalRecord::Node(n) => {
            dirty.nodes.insert(n.id);
            graph.upsert_node(n);
        }
        WalRecord::Edge(e) => {
            if let Some(idx) = graph.upsert_edge(e) {
                dirty.edges.insert(idx);
            }
        }
        WalRecord::Vector(id, v) => {
            dirty.vecs.insert(id);
            index.upsert(id, v);
        }
        WalRecord::Forget(id) => {
            for e in graph.forget_node(id) {
                dirty.deleted_edges.insert(edge_key(&e));
            }
            index.remove(id);
            dirty.deleted_nodes.insert(id);
            // Drop it from the write sets too. A node upserted and then forgotten in the same
            // session is in both, and a checkpoint that inserted before removing would be
            // writing a row it is about to delete — or worse, in a different order, keeping it.
            dirty.nodes.remove(&id);
            dirty.vecs.remove(&id);
        }
    }
}

/// Decision candidates for a session: the deterministic cue extractor by default. With
/// `--features byo-llm` AND `LORE_LLM_*` configured, the candidate-bearing turns are
/// re-distilled by the LLM into richer `{decision, rationale, rejected}` (stamped
/// `byo-llm-v1`); any failure falls back to the deterministic result for that turn, so a
/// missing key / network blip never drops decisions.
fn extract_decisions(s: &CanonicalSession) -> Vec<decision::Candidate> {
    let deterministic = decision::extract(&s.turns);
    #[cfg(feature = "byo-llm")]
    {
        if let Some(cfg) = crate::llm::LlmConfig::from_env() {
            return llm_augment(&cfg, s, deterministic);
        }
    }
    deterministic
}

/// Re-distill each deterministic-candidate turn through the LLM (bounded to those turns to
/// cap API cost). Falls back to the deterministic candidate(s) for a turn on any error/empty.
#[cfg(feature = "byo-llm")]
fn llm_augment(
    cfg: &crate::llm::LlmConfig,
    s: &CanonicalSession,
    deterministic: Vec<decision::Candidate>,
) -> Vec<decision::Candidate> {
    use std::collections::BTreeSet;
    let turn_idxs: BTreeSet<usize> = deterministic.iter().map(|c| c.turn_index).collect();
    let mut out = Vec::new();
    for ti in turn_idxs {
        let det_for_turn = || deterministic.iter().filter(|c| c.turn_index == ti).cloned();
        let Some(turn) = s.turns.get(ti) else {
            out.extend(det_for_turn());
            continue;
        };
        match crate::llm::extract(cfg, &turn.text) {
            Ok(decs) if !decs.is_empty() => {
                for d in decs {
                    out.push(decision::Candidate {
                        turn_index: ti,
                        text: d.decision,
                        confidence: 0.9,
                        rationale: d.rationale,
                        rejected: d.rejected,
                        extractor: "byo-llm-v1",
                    });
                }
            }
            Ok(_) => out.extend(det_for_turn()), // LLM found none → keep the heuristic hit
            Err(e) => {
                tracing::warn!("byo-llm extract failed on turn {ti}: {e}; using deterministic");
                out.extend(det_for_turn());
            }
        }
    }
    out
}

impl Store {
    /// Open a store at `dir` for reading **and writing**: rebuild from redb, replay the WAL tail
    /// (crash recovery), then drain any inbox segments a read-only process left behind.
    ///
    /// Takes redb's exclusive lock, so exactly one process at a time can hold this.
    pub fn open(dir: impl AsRef<Path>) -> anyhow::Result<Self> {
        let mut store = Self::open_retrying(dir, Access::ReadWrite)?;
        let drained = store.drain_inbox()?;
        if drained > 0 {
            tracing::info!("drained {drained} note record(s) from the inbox");
        }
        Ok(store)
    }

    /// Open a store at `dir` for **reading only**, taking redb's *shared* lock — so any number
    /// of processes can hold it at once (§9.3). A swarm of recall-only agents runs this way.
    ///
    /// Writes are not silently dropped: [`Store::save`] and the `ingest_*` methods refuse, and
    /// [`Store::add_note`] writes to a private inbox segment the next writer drains (§9.4).
    pub fn open_read_only(dir: impl AsRef<Path>) -> anyhow::Result<Self> {
        Self::open_retrying(dir, Access::ReadOnly)
    }

    /// Open, riding out the brief windows in which someone else holds the lock.
    ///
    /// Contention between a reader and a writer is now measured in the milliseconds each of
    /// them needs to rehydrate or checkpoint, not in session lifetimes — so a short bounded
    /// retry converts "your agent failed to start" into "your agent started 200 ms later".
    /// It deliberately does **not** wait out a long-lived holder: that is a different problem
    /// and gets a real error message.
    fn open_retrying(dir: impl AsRef<Path>, access: Access) -> anyhow::Result<Self> {
        const BACKOFF_MS: [u64; 4] = [25, 50, 100, 200];
        let dir = dir.as_ref();
        let mut last = match Self::open_with(dir, access, None) {
            Ok(s) => return Ok(s),
            Err(e) if is_lock_conflict(&e) => e,
            Err(e) => return Err(e),
        };
        for ms in BACKOFF_MS {
            std::thread::sleep(std::time::Duration::from_millis(ms));
            match Self::open_with(dir, access, None) {
                Ok(s) => return Ok(s),
                Err(e) if is_lock_conflict(&e) => last = e,
                Err(e) => return Err(e),
            }
        }
        Err(last)
    }

    /// Whether the durable store has moved on since this read-only snapshot was taken.
    ///
    /// Always false for a read-write store: it holds the lock, so nobody else can have moved it.
    pub fn snapshot_is_stale(&self) -> bool {
        if self.access == Access::ReadWrite {
            return false;
        }
        snapshot_stamp(&self.dir.join("graph.redb")) != self.snapshot
    }

    /// Re-read a read-only snapshot from redb, picking up everything the writer has committed
    /// since (§9.3) — the fix for "memory is frozen at process start" on the read path.
    ///
    /// This process's own un-drained notes are re-applied afterwards, so refreshing never costs
    /// an agent the thing it just recorded. Returns false when the snapshot was already current.
    pub fn reload(&mut self) -> anyhow::Result<bool> {
        if self.access == Access::ReadWrite {
            return Ok(false); // this process is the writer; its memory is the truth
        }
        if !self.snapshot_is_stale() {
            return Ok(false);
        }
        let fresh = Self::open_retrying(&self.dir, Access::ReadOnly)?;
        self.graph = fresh.graph;
        self.index = fresh.index;
        self.cursors = fresh.cursors;
        self.snapshot = fresh.snapshot;
        // Re-apply what this process wrote. Held in memory rather than re-read from the inbox
        // precisely because the writer may have drained and deleted those segments already —
        // and if it did, the fresh snapshot has them anyway, so re-applying is an idempotent
        // no-op. Either way the agent keeps the note it just took.
        if let Journal::Inbox { mine, .. } = &self.journal {
            for rec in mine.clone() {
                apply(&mut self.graph, &mut self.index, &mut self.dirty, rec);
            }
        }
        Ok(true)
    }

    /// Open read-write if the lock is free, else read-only.
    ///
    /// This is what a *client* surface (`ask`, `mcp`, `serve`) should call: it prefers the mode
    /// that can write, and degrades instead of failing when another process already holds the
    /// store. Reports which mode it got so the caller can say so out loud.
    ///
    /// Note the asymmetry, because it decides the process model: a **writer** excludes
    /// everyone, so degrading works when the incumbent holders are readers, and fails when the
    /// incumbent is a writer. The error names the way out.
    pub fn open_auto(dir: impl AsRef<Path>) -> anyhow::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        match Self::open(&dir) {
            Ok(s) => Ok(s),
            Err(e) if is_lock_conflict(&e) => match Self::open_read_only(&dir) {
                Ok(s) => {
                    tracing::warn!(
                        "{} is held by another process — opened read-only (notes go to the \
                         inbox and land on the next `lore index`)",
                        dir.display()
                    );
                    Ok(s)
                }
                Err(e2) if is_lock_conflict(&e2) => anyhow::bail!(
                    "the store at {} is held read-write by another process (an MCP server or \
                     `lore index`). Stop it, or point this command at a copy with --data-dir.",
                    dir.display()
                ),
                Err(e2) => Err(e2),
            },
            Err(e) => Err(e),
        }
    }

    /// Open a store kept **encrypted at rest**, read-write: `graph.redb` through
    /// `at_rest`'s storage backend, and every WAL record sealed by it. See [`crate::at_rest`].
    ///
    /// Refuses a plain store rather than mixing a plaintext database with sealed records, and is
    /// refused in turn by every plain open of the store it creates.
    pub fn open_at_rest(dir: impl AsRef<Path>, at_rest: Arc<dyn AtRest>) -> anyhow::Result<Self> {
        let dir = dir.as_ref();
        let db_path = dir.join("graph.redb");
        let plain_db =
            db_path.metadata().is_ok_and(|m| m.len() > crate::at_rest::MAGIC.len() as u64)
            && !crate::at_rest::is_sealed(&db_path);
        // With no sealed database yet, a WAL already there is checked before anything is created:
        // a plain one (a store whose `graph.redb` was lost) must be refused without leaving a
        // sealed database beside it, which would make the store unopenable either way.
        let plain_wal = !plain_db
            && !crate::at_rest::is_sealed(&db_path)
            && Wal::replay_sealed(&dir.join("wal.log"), Some((at_rest.as_ref(), 0))).is_err();
        if plain_db || plain_wal {
            anyhow::bail!(
                "the store at {} is not encrypted at rest; it cannot be opened as one",
                dir.display()
            );
        }
        let mut store = Self::open_with(dir, Access::ReadWrite, Some(at_rest))?;
        let drained = store.drain_inbox()?;
        if drained > 0 {
            tracing::info!("drained {drained} note record(s) from the inbox");
        }
        Ok(store)
    }

    fn open_with(
        dir: impl AsRef<Path>,
        access: Access,
        at_rest: Option<Arc<dyn AtRest>>,
    ) -> anyhow::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        let db_path = dir.join("graph.redb");
        if at_rest.is_none() && crate::at_rest::is_sealed(&db_path) {
            anyhow::bail!(
                "the store at {} is encrypted at rest; it opens only with its key, through the \
                 server that keeps it",
                dir.display()
            );
        }
        // `ro` is a *local* handle: it holds the shared lock only for the rehydrate below and is
        // dropped at the end of this function. `db` is what the store keeps.
        let (db, ro) = match (access, &at_rest) {
            (Access::ReadWrite, Some(at_rest)) => {
                std::fs::create_dir_all(&dir)?;
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&db_path)?;
                let backend = crate::at_rest::Boxed(at_rest.graph_backend(file)?);
                (Db::Rw(redb::Builder::new().create_with_backend(backend)?), None)
            }
            (Access::ReadOnly, Some(_)) => {
                anyhow::bail!("a store encrypted at rest opens read-write only")
            }
            (Access::ReadWrite, None) => {
                std::fs::create_dir_all(&dir)?;
                (Db::Rw(Database::create(&db_path)?), None)
            }
            (Access::ReadOnly, None) => {
                if !db_path.exists() {
                    anyhow::bail!(
                        "no store at {} — run `lore index` first (read-only mode cannot \
                         create one)",
                        dir.display()
                    );
                }
                (Db::Snapshot, Some(redb::Builder::new().open_read_only(&db_path)?))
            }
        };

        // The active embedder, selected from the environment (hash default; static = R2).
        let embedder = DynEmbedder::from_env()?;

        // Ensure the tables exist (so the read path below never hits TableDoesNotExist). A
        // read-only opener cannot create them; it tolerates their absence instead.
        if let Db::Rw(db) = &db {
            let wtx = db.begin_write()?;
            wtx.open_table(T_NODES)?;
            wtx.open_table(T_EDGES)?;
            wtx.open_table(T_VECS)?;
            wtx.open_table(T_META)?;
            wtx.open_table(T_CURSORS)?;
            wtx.commit()?;
        }

        let mut graph = MemGraph::new();
        let mut index = VectorIndex::new();
        let mut cursors: HashMap<String, SourceCursor> = HashMap::new();

        // Load the committed base from redb (nodes before edges, so endpoints exist).
        // Deserialize persisted embedder metadata here but defer the mismatch check until
        // after WAL replay — otherwise WAL-only vectors (not yet in redb) bypass the guard.
        let stored_meta: Option<EmbedderMeta>;
        // The WAL generation a sealed store's records are bound to (`at_rest::RecordPlace`).
        let wal_generation: u64;
        {
            let rtx = match (&db, &ro) {
                (Db::Rw(db), _) => db.begin_read()?,
                (_, Some(ro)) => ro.begin_read()?,
                (Db::Snapshot, None) => unreachable!("a snapshot open always holds `ro` here"),
            };
            if let Some(tn) = optional_table(rtx.open_table(T_NODES))? {
                for item in tn.iter()? {
                    let (_k, v) = item?;
                    let node: Node = serde_json::from_slice(v.value())?;
                    graph.upsert_node(node);
                }
            }
            if let Some(te) = optional_table(rtx.open_table(T_EDGES))? {
                for item in te.iter()? {
                    let (_k, v) = item?;
                    let edge: Edge = serde_json::from_slice(v.value())?;
                    graph.upsert_edge(edge);
                }
            }
            if let Some(tv) = optional_table(rtx.open_table(T_VECS))? {
                for item in tv.iter()? {
                    let (k, v) = item?;
                    let id: u128 = k.value();
                    let vec = bytes_to_vec(v.value())?;
                    index.upsert(id, vec);
                }
            }
            // Read cursors are advice, never truth: a cursor that fails to decode (written by a
            // newer binary, or corrupt) is dropped, and the file it described is simply read in
            // full next run. Never fail an open over one.
            if let Some(tc) = optional_table(rtx.open_table(T_CURSORS))? {
                for item in tc.iter()? {
                    let (k, v) = item?;
                    match serde_json::from_slice::<SourceCursor>(v.value()) {
                        Ok(c) => {
                            cursors.insert(k.value().to_string(), c);
                        }
                        Err(e) => tracing::warn!("ignoring unreadable cursor {}: {e}", k.value()),
                    }
                }
            }
            let Some(tm) = optional_table(rtx.open_table(T_META))? else {
                anyhow::bail!(
                    "the store at {} has no `meta` table — it was never checkpointed; run \
                     `lore index` first",
                    dir.display()
                )
            };
            stored_meta = tm
                .get("embedder")?
                .map(|raw| serde_json::from_slice::<EmbedderMeta>(raw.value()))
                .transpose()?;
            wal_generation = tm
                .get("wal_generation")?
                .map(|raw| serde_json::from_slice::<u64>(raw.value()))
                .transpose()?
                .unwrap_or(0);
            // Forward-compat guard: a store written by a newer binary may use encodings this
            // one would silently mis-read. Absent means pre-versioning, whose redb layout is
            // identical to v1 — only its WAL differs, and that is caught on its own bytes.
            if let Some(raw) = tm.get("format_version")? {
                let found: u32 = serde_json::from_slice(raw.value())?;
                if found > FORMAT_VERSION {
                    anyhow::bail!(
                        "this store is format v{found}, but this build understands up to \
                         v{FORMAT_VERSION} — upgrade `lore`, or index into a fresh --data-dir"
                    );
                }
            }
        }

        // Replay the WAL tail (records not yet folded into redb). Idempotent.
        let wal_path = dir.join("wal.log");
        let replay =
            Wal::replay_sealed(&wal_path, at_rest.as_deref().map(|s| (s, wal_generation)))?;
        // A stale log's records are already in the database: replaying them is a no-op, and the
        // log is emptied below so the current generation starts clean.
        let (wal_keep, wal_next) = if replay.stale { (0, 0) } else { (replay.intact, replay.frames) };
        if replay.legacy {
            // A pre-binary WAL survived a crash. Everything in it except manual notes is
            // re-derivable by re-indexing the transcripts and repo; notes are not, so they are
            // rescued before we refuse.
            //
            // The destination is a SIBLING of the data-dir, never inside it. The very next
            // thing we tell the user is to abandon this directory — writing the rescue into it
            // means `rm -rf` on the dead store takes the notes too, which is the same data
            // loss one step later and harder to notice.
            let salvaged = salvage_path(&dir);
            let count = replay.salvaged_notes.len();
            if count > 0 {
                use std::io::Write as _;
                // Temp file alongside the destination so the rename is same-filesystem, hence
                // atomic: the file is either absent or complete, never half-written.
                let tmp = salvaged.with_extension("jsonl.tmp");
                let mut f = File::create(&tmp)?;
                for n in &replay.salvaged_notes {
                    writeln!(f, "{}", serde_json::to_string(n)?)?;
                }
                f.sync_all()?;
                std::fs::rename(&tmp, &salvaged)?;
            }
            anyhow::bail!(
                "this store's write-ahead log predates the binary WAL format and cannot be \
                 replayed by this build.\n  \
                 Recovered {count} manual note(s){}\n  \
                 Everything else in the log is re-derivable: re-run `lore index` into a fresh \
                 --data-dir.",
                if count > 0 {
                    format!(" → {}", salvaged.display())
                } else {
                    " (none were pending)".to_string()
                }
            );
        }
        // Replayed records are durable in the WAL but NOT in redb, so they are dirty by
        // definition — the delta checkpoint has to write them or crash recovery would be
        // undone by the next `save()`.
        let mut dirty = Dirty::default();
        let replayed = replay.records.len();
        for rec in replay.records {
            apply(&mut graph, &mut index, &mut dirty, rec);
        }

        // Guard: refuse to continue with an embedder that disagrees with the one that built
        // the persisted vectors — the query vector would be a different model/dim and recall
        // would silently return garbage. Checked after WAL replay so WAL-only vectors (not yet
        // checkpointed into redb) are also covered. A store without metadata yet has no
        // checkpoint — all its vectors came from the current session's embedder, so it's fine.
        if !index.is_empty() {
            if let Some(ref meta) = stored_meta {
                if meta.id != embedder.id() || meta.dim != embedder.dim() {
                    anyhow::bail!(
                        "this store was indexed with embedder `{}` (dim {}), but the active \
                         embedder is `{}` (dim {}). Re-run `lore index` into a fresh --data-dir, \
                         or set LORE_EMBED_BACKEND/LORE_EMBED_MODEL to match.",
                        meta.id,
                        meta.dim,
                        embedder.id(),
                        embedder.dim()
                    );
                }
            }
        }

        // The reader is done with redb: drop the handle here, explicitly, so the shared lock is
        // released before this function returns and a writer is never blocked by a long-lived
        // reader. Everything the reader needs is now in memory.
        drop(ro);
        let stamp = snapshot_stamp(&db_path);

        // Read-write appends to the store's own WAL; read-only appends to a private inbox
        // segment, created on first write so a pure reader leaves nothing behind.
        let journal = match access {
            Access::ReadWrite => {
                // Cut a torn tail off before appending. Left in place, it would sit between the
                // intact records and every record appended from now on, and the next replay, which
                // stops at it, would drop all of those: acknowledged writes lost on the next crash.
                if wal_path.metadata().is_ok_and(|m| m.len() > wal_keep) {
                    let f = OpenOptions::new().write(true).open(&wal_path)?;
                    f.set_len(wal_keep)?;
                    f.sync_all()?;
                }
                Journal::Main(Wal::open(&wal_path, at_rest.clone(), wal_generation, wal_next)?)
            }
            Access::ReadOnly => Journal::Inbox { dir: dir.join("inbox"), mine: Vec::new() },
        };

        Ok(Store {
            dir,
            graph,
            index,
            embedder,
            db,
            journal,
            access,
            cursors,
            dirty,
            snapshot: stamp,
            canon: CanonCache::default(),
            // Replayed WAL records are already durable; they are uncheckpointed by definition,
            // so a server that opens a crash-recovered store checkpoints them promptly.
            uncheckpointed: replayed,
            last_mutation_ms: now_ms(),
            at_rest,
        })
    }

    /// How this process holds the store.
    pub fn access(&self) -> Access {
        self.access
    }

    /// The data directory this store lives in.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The id of the embedder that built this store's vectors (e.g. `hash-256`).
    ///
    /// Anything that trains or evaluates a model against these embeddings must stamp and check
    /// this id — a query embedded by one backend cannot be compared with weights fitted under
    /// another. The store already refuses to open under a mismatched embedder; this exposes the
    /// same identity to the [`crate::intent::OnboardHead`] guard.
    pub fn embedder_id(&self) -> String {
        self.embedder.id()
    }

    /// The embedding width of this store's embedder.
    pub fn embedder_dim(&self) -> usize {
        self.embedder.dim()
    }

    fn require_write(&self, what: &str) -> anyhow::Result<()> {
        if self.access == Access::ReadOnly {
            anyhow::bail!(
                "cannot {what}: the store at {} is open read-only (another process holds the \
                 write lock). Run `lore index` from the process that owns it.",
                self.dir.display()
            );
        }
        Ok(())
    }

    /// Checkpoint: fold the mutated state into redb in one ACID txn, then truncate the WAL.
    ///
    /// **Delta, not a full rewrite.** Only ids touched since the last checkpoint are written, so
    /// recording one note costs one row instead of re-serializing the whole graph. The
    /// correctness condition is the append-only invariant on [`Dirty`]: nothing is ever removed
    /// from memory, so "not dirty" always means "already correct in redb". One exception, handled
    /// here: a read cursor migrated to its canonical key (`feed`) leaves its old key dirty and
    /// absent, and that row is deleted.
    pub fn save(&mut self) -> anyhow::Result<()> {
        self.require_write("checkpoint")?;
        let Db::Rw(db) = &self.db else {
            unreachable!("require_write guarantees read-write access")
        };
        if self.dirty.is_empty() {
            // Nothing reached memory that redb doesn't already hold, so there is no write
            // transaction and no fsync to pay for — this is what makes a no-op `lore index`
            // (every transcript skipped by its cursor) genuinely free.
            //
            // The WAL is still truncated: anything in it produced no dirty entry, which for an
            // append-only graph means only records the graph rejected as duplicates — no-ops on
            // replay, and there is no reason to replay them again on the next open.
            if let Journal::Main(wal) = &mut self.journal {
                if self.at_rest.is_some() {
                    // A sealed log may not restart its indexes in the same generation: a record
                    // emptied away now could otherwise be put back where a new one will be. So the
                    // generation moves on, durably, before the log is emptied.
                    if wal.next > 0 {
                        let next = wal.generation + 1;
                        let wtx = db.begin_write()?;
                        wtx.open_table(T_META)?
                            .insert("wal_generation", serde_json::to_vec(&next)?.as_slice())?;
                        wtx.commit()?;
                        wal.begin_generation(next)?;
                    }
                } else {
                    wal.truncate()?;
                }
            }
            self.uncheckpointed = 0;
            return Ok(());
        }
        let wtx = db.begin_write()?;
        {
            let mut tn = wtx.open_table(T_NODES)?;
            if self.dirty.all {
                for n in self.graph.nodes.values() {
                    tn.insert(n.id, serde_json::to_vec(n)?.as_slice())?;
                }
            } else {
                for id in &self.dirty.nodes {
                    // A dirty id with no node would mean the graph dropped something, which the
                    // append-only invariant forbids — skip rather than panic, and never write a
                    // stale row.
                    if let Some(n) = self.graph.get(*id) {
                        tn.insert(n.id, serde_json::to_vec(n)?.as_slice())?;
                    }
                }
            }
            let mut te = wtx.open_table(T_EDGES)?;
            if self.dirty.all {
                // `live_edges()`, not `edges` — and for the same reason the incremental branch
                // below filters. `edges` is never compacted, so after a forget it still holds the
                // dropped entries, and a full rewrite (`lore index --full`) would write every one
                // of them back. The `deleted_edges` tombstones that removed them belonged to the
                // session that did the forgetting and were cleared with it, so nothing would take
                // them out again: the result is a durable `T_EDGES` row naming a node the store
                // erased. Rehydration hides it — `upsert_edge` refuses an edge whose endpoint is
                // missing — which is exactly what makes it dangerous, because memory looks right
                // while the bytes on disk contradict `ARCHITECTURE.md` §9.2.
                for e in self.graph.live_edges() {
                    te.insert(edge_key(e), serde_json::to_vec(e)?.as_slice())?;
                }
            } else {
                for idx in &self.dirty.edges {
                    if let Some(e) = self.graph.edges.get(*idx) {
                        // An edge is live iff both endpoints are. `edges` is never compacted, so
                        // a dirty index can still point at one whose node was forgotten after it
                        // was marked — writing it would restore a reference to erased data.
                        if self.graph.get(e.from).is_none() || self.graph.get(e.to).is_none() {
                            continue;
                        }
                        te.insert(edge_key(e), serde_json::to_vec(e)?.as_slice())?;
                    }
                }
            }
            // Tombstones, applied AFTER the inserts in this same transaction: a key that was
            // both written and forgotten in one session must end up gone, and doing it in the
            // other order would leave it. One transaction means a crash cannot land the inserts
            // without the deletions.
            for id in &self.dirty.deleted_nodes {
                tn.remove(*id)?;
            }
            for key in &self.dirty.deleted_edges {
                te.remove(*key)?;
            }

            let mut tv = wtx.open_table(T_VECS)?;
            if self.dirty.all {
                for entry in self.index.entries() {
                    tv.insert(entry.id, vec_to_bytes(&entry.vec).as_slice())?;
                }
            } else {
                for id in &self.dirty.vecs {
                    if let Some(v) = self.index.get(*id) {
                        tv.insert(*id, vec_to_bytes(v).as_slice())?;
                    }
                }
            }
            // A forgotten node's vector goes with it, in every backend: the brute-force index
            // reclaims the slot, HNSW zeroes it and stops returning it, and this removes the
            // durable copy that would otherwise rebuild it on the next open.
            for id in &self.dirty.deleted_nodes {
                tv.remove(*id)?;
            }
            let mut tc = wtx.open_table(T_CURSORS)?;
            if self.dirty.all {
                for (k, c) in &self.cursors {
                    tc.insert(k.as_str(), serde_json::to_vec(c)?.as_slice())?;
                }
                // A full rewrite inserts what is in memory; a key migrated away (see `feed`) is
                // not, so its row would otherwise survive `lore index --full` and come back.
                for k in self.dirty.cursors.iter().filter(|k| !self.cursors.contains_key(*k)) {
                    tc.remove(k.as_str())?;
                }
            } else {
                for k in &self.dirty.cursors {
                    match self.cursors.get(k) {
                        Some(c) => {
                            tc.insert(k.as_str(), serde_json::to_vec(c)?.as_slice())?;
                        }
                        // A dirty key with no cursor was migrated away (see `feed`): drop its row.
                        None => {
                            tc.remove(k.as_str())?;
                        }
                    }
                }
            }
            // Stamp which embedder built these vectors so a future open can detect a mismatch.
            let mut tmeta = wtx.open_table(T_META)?;
            let meta = EmbedderMeta { id: self.embedder.id(), dim: self.embedder.dim() };
            tmeta.insert("embedder", serde_json::to_vec(&meta)?.as_slice())?;
            tmeta.insert("format_version", serde_json::to_vec(&FORMAT_VERSION)?.as_slice())?;
            // A sealed store's next WAL generation, in the same commit as the data: from here the
            // old log's records are in the database, and none of them opens in the new log.
            if let (Some(_), Journal::Main(wal)) = (&self.at_rest, &self.journal) {
                let next = wal.generation + 1;
                tmeta.insert("wal_generation", serde_json::to_vec(&next)?.as_slice())?;
            }
        }
        wtx.commit()?; // redb fsync — the data is now durably in the cold store
        if let Journal::Main(wal) = &mut self.journal {
            // Safe only after the commit above succeeded.
            if self.at_rest.is_some() {
                let next = wal.generation + 1;
                wal.begin_generation(next)?;
            } else {
                wal.truncate()?;
            }
        }
        self.dirty.clear();
        self.uncheckpointed = 0;
        Ok(())
    }

    /// Force the next [`Store::save`] to rewrite everything (`lore index --full`).
    pub fn mark_all_dirty(&mut self) {
        self.dirty.all = true;
    }

    /// Persist a batch durably (fsync = ACK), then apply it to memory.
    ///
    /// Read-write appends to the store's WAL; read-only publishes a self-contained inbox
    /// segment. Either way the bytes are on disk before the batch is visible in memory.
    fn commit_mutations(&mut self, mut recs: Vec<WalRecord>) -> anyhow::Result<()> {
        if recs.is_empty() {
            return Ok(());
        }
        // Stamp the store-side write time here — the one place every mutation passes through —
        // so a continuity cursor can order by *ingest*, not by the content times the nodes
        // carry. Done before the append, so the durable record and memory agree.
        let now = now_ms();
        for r in recs.iter_mut() {
            if let WalRecord::Node(n) = r {
                n.ingested_ms = now;
            }
        }
        match &mut self.journal {
            Journal::Main(w) => w.append_batch(&recs)?,
            Journal::Inbox { dir, mine } => {
                publish_inbox_segment(dir, &recs)?;
                mine.extend(recs.iter().cloned());
            }
        }
        self.uncheckpointed += recs.len();
        self.last_mutation_ms = now;
        for rec in recs {
            apply(&mut self.graph, &mut self.index, &mut self.dirty, rec);
        }
        Ok(())
    }

    /// Fold any inbox segments (notes written by read-only processes, F6) into this store.
    ///
    /// Called at every read-write `open()`, and periodically by `lore watch` — the long-lived
    /// writer is the natural drain point for a swarm of read-only agents.
    ///
    /// Records are appended to the main WAL — durable — **before** the segment is deleted, so a
    /// crash mid-drain re-drains next time and is a no-op (content-addressed ids). A segment we
    /// cannot decode is left in place with a warning rather than deleted: it is more likely a
    /// newer binary's format than corruption, and no drain may destroy the one record class
    /// with no upstream source.
    pub fn drain_inbox(&mut self) -> anyhow::Result<usize> {
        let inbox = self.dir.join("inbox");
        let Ok(entries) = std::fs::read_dir(&inbox) else {
            return Ok(0); // no inbox — the common case
        };
        if self.at_rest.is_some() {
            // A sealed store opens read-write only, so nothing of its own writes an inbox: a
            // segment here is plain, written by someone else. It is never folded in.
            if entries.filter_map(Result::ok).next().is_some() {
                tracing::warn!(
                    "{} holds segments, but a store encrypted at rest takes none; left in place",
                    inbox.display()
                );
            }
            return Ok(0);
        }
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "log"))
            .collect();
        paths.sort();
        let mut drained = 0usize;
        for path in paths {
            let replay = match Wal::replay_sealed(&path, None) {
                Ok(r) if r.legacy => {
                    tracing::warn!("inbox segment {} is in a legacy format — left in place", path.display());
                    continue;
                }
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!("inbox segment {} could not be read ({e}) — left in place", path.display());
                    continue;
                }
            };
            let n = replay.records.len();
            if n > 0 {
                self.commit_mutations(replay.records)?;
            }
            std::fs::remove_file(&path)?;
            drained += n;
        }
        Ok(drained)
    }

    /// The read cursor for one transcript, if this store has ever read it.
    pub fn cursor(&self, source_id: &str, path: &str) -> Option<&SourceCursor> {
        self.cursors.get(&SourceCursor::key(source_id, path))
    }

    /// Whether a read cursor changed since the last save — including a cursor only migrated to
    /// its canonical key by a feed that otherwise skipped the transcript, which a caller that
    /// saves only after ingesting something would never persist.
    pub fn cursors_dirty(&self) -> bool {
        !self.dirty.cursors.is_empty()
    }

    /// How many transcripts this store is tracking.
    pub fn cursor_count(&self) -> usize {
        self.cursors.len()
    }

    fn record_cursor(&mut self, c: SourceCursor) {
        let key = SourceCursor::key(&c.source_id, &c.path);
        self.dirty.cursors.insert(key.clone());
        self.cursors.insert(key, c);
    }

    /// Read one transcript **incrementally** and ingest whatever is new (§9.1).
    ///
    /// This is the single feed path every surface shares (`lore index` today; `lore watch` and a
    /// `memory.reindex` tool next), so the skip/tail/full decision cannot drift between them.
    /// `prepare` runs on the parsed session before it is ingested — that is where `lore index`
    /// stamps the contemporaneous commit.
    ///
    /// The cursor's header is captured **before** `prepare`, deliberately: anything derived
    /// (like the stamped commit) stays derived and re-computable on the next run instead of
    /// being frozen into durable state.
    pub fn feed<F>(
        &mut self,
        src: &dyn SessionSource,
        path: &Path,
        full: bool,
        prepare: F,
    ) -> anyhow::Result<FeedOutcome>
    where
        F: FnOnce(&mut CanonicalSession),
    {
        self.require_write("ingest a transcript")?;
        let bytes = std::fs::read(path)
            .with_context(|| format!("reading transcript {}", path.display()))?;
        // Keyed by the canonical path, so one file is one cursor however it was named: given as
        // `session.jsonl` to `lore watch` after `lore index` read it as an absolute path, it was a
        // different key and all 4,062 turns were read again (self-lab, 2026-12-05). A cursor a
        // store recorded under the path as typed (before 0.4.1) is still honoured.
        let typed = path.display().to_string();
        let cursor_path = crate::paths::canonical(path)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| typed.clone());
        let key = SourceCursor::key(src.id(), &cursor_path);
        // Migrate a cursor recorded the old way to the canonical key before anything else — also
        // before an early `Skipped` — so the transcript is never left with two rows, or with only
        // a row a later spelling cannot find. The checkpoint deletes the old row.
        let legacy = SourceCursor::key(src.id(), &typed);
        if legacy != key && !self.cursors.contains_key(&key) {
            if let Some(mut c) = self.cursors.remove(&legacy) {
                self.dirty.cursors.insert(legacy);
                c.path = cursor_path.clone();
                self.record_cursor(c);
            }
        }
        let cursor = if full { None } else { self.cursors.get(&key) };
        let action = ingest::plan_read(cursor, src.resumable(), &bytes);
        let resume = match &action {
            FeedAction::Skip => return Ok(FeedOutcome::Skipped),
            FeedAction::Full => None,
            FeedAction::Tail(r) => Some(r.clone()),
        };

        let slice = src.read_slice(path, &bytes, resume.as_ref())?;
        let mut header = SessionHeader::of(&slice.session);
        if let Some(r) = &resume {
            header.backfill(&r.header);
        }
        let turns = slice.session.turns.len();
        let unreadable = slice.session.unreadable_lines;
        let mut session = slice.session;
        prepare(&mut session);
        // An empty tail (the file grew by blank lines, or only records we skip) still advances
        // the cursor — otherwise every run re-reads the same tail forever.
        if turns > 0 {
            self.ingest_session(&session)?;
        }
        let consumed = slice.consumed.min(bytes.len() as u64) as usize;
        self.record_cursor(SourceCursor {
            source_id: src.id().to_string(),
            path: cursor_path,
            len: bytes.len() as u64,
            offset: consumed as u64,
            prefix_hash: ingest::fingerprint(&bytes[..consumed]),
            next_index: slice.next_index,
            header,
            turns_ingested: slice.next_index,
            updated_ms: now_ms(),
        });
        Ok(FeedOutcome::Ingested { turns, incremental: slice.incremental, unreadable })
    }

    /// Records written since the last checkpoint — i.e. how much currently lives *only* in
    /// the WAL.
    pub fn uncheckpointed(&self) -> usize {
        self.uncheckpointed
    }

    /// Whether a long-lived server should checkpoint now.
    ///
    /// The note path deliberately does not checkpoint (see [`Store::add_note`]): a full `save()`
    /// was O(whole graph) before the delta checkpoint (§9.2), so folding one into every note would
    /// make note latency scale with graph size. The cost of that choice is that a long MCP
    /// session leaves notes living **only** in the WAL — and notes are the one node class with
    /// no upstream source, so a WAL lost or left in an old format takes them with it.
    ///
    /// This is the compromise: checkpoint when the process has gone quiet (so the cost lands
    /// between requests, not inside one), or when enough has piled up that the exposure window
    /// is no longer small. Pure function of state so the policy is testable without a server.
    pub fn checkpoint_due(&self, now_ms: i64, idle_ms: i64, max_records: usize) -> bool {
        if self.uncheckpointed == 0 {
            return false;
        }
        self.uncheckpointed >= max_records || now_ms.saturating_sub(self.last_mutation_ms) >= idle_ms
    }

    /// Embed an arbitrary query string with the store's embedder (used by `ask`/search).
    pub fn embed_query(&self, q: &str) -> Vec<f32> {
        self.embedder.embed(q)
    }

    /// Append-only "note": record a manual `Decision` node (the MCP `memory.note` write path)
    /// and persist it durably. Never deletes or overwrites existing memory — re-noting the
    /// same text under the same topic is an idempotent upsert (content-addressed identity).
    ///
    /// Works in **both** access modes, which is the point of the inbox (§9.4): a read-only agent
    /// in a swarm can still record what it learned. Its note is durable immediately (fsynced
    /// into a private inbox segment) and applied to its own in-memory graph, so it can recall
    /// what it just wrote; other processes see it after the next writer drains the inbox.
    /// What merging a set of external records did (or would do).
    ///
    /// `nodes_existing` is the number the store already had under the same content-addressed id
    /// — the number that tells you whether a bundle is mostly new knowledge or mostly a re-send.
    pub fn preview_merge(&self, nodes: &[Node], edges: &[Edge]) -> MergeStats {
        let mut st = MergeStats::default();
        // Dedup within the incoming set too: a bundle that names the same node twice must not
        // be counted twice, or the report overstates what arrives.
        let mut seen_nodes: std::collections::HashSet<NodeId> = std::collections::HashSet::new();
        for n in nodes {
            if !seen_nodes.insert(n.id) {
                continue;
            }
            if self.graph.get(n.id).is_some() {
                st.nodes_existing += 1;
            } else {
                st.nodes_new += 1;
            }
        }
        let have: std::collections::HashSet<(NodeId, NodeId, EdgeKind)> =
            self.graph.edges.iter().map(|e| (e.from, e.to, e.kind)).collect();
        let mut seen_edges: std::collections::HashSet<(NodeId, NodeId, EdgeKind)> =
            std::collections::HashSet::new();
        for e in edges {
            let key = (e.from, e.to, e.kind);
            if !seen_edges.insert(key) {
                continue;
            }
            if have.contains(&key) {
                st.edges_existing += 1;
            } else {
                st.edges_new += 1;
            }
        }
        st
    }

    /// Merge externally-authored graph records into this store, durably.
    ///
    /// This is the write half of graph transfer. It is safe to call with records that overlap
    /// what is already here: node identity is `blake3(kind ‖ identity)`, so a re-sent node
    /// upserts the same key rather than duplicating — which is what makes importing a bundle an
    /// idempotent merge with **no conflict resolution to get wrong**. Two people's graphs join
    /// by upsert because the graph is a set of content-addressed facts.
    ///
    /// `vectors` carries one entry per node the source had an embedding for. `Some(v)` is a
    /// vector to adopt as-is (only valid when the source and this store share an embedder);
    /// `None` means "the source embedded this node, reproduce that coverage with *your*
    /// embedder" — which is how a bundle stays portable across embedders. A re-embedded vector
    /// is computed from the node's own text, so it will not be bit-identical to the source's.
    ///
    /// Every merged node has its `ingested_ms` stamped to now by the commit path, which is
    /// correct rather than incidental: a continuity cursor orders by when *this* store learned
    /// something, so imported memory must appear as newly arrived or a resuming session would
    /// never see it.
    ///
    /// Durable on return (the WAL is fsynced); call [`Store::save`] to checkpoint into redb.
    pub fn merge_records(
        &mut self,
        nodes: Vec<Node>,
        edges: Vec<Edge>,
        vectors: Vec<(NodeId, Option<Vec<f32>>)>,
    ) -> anyhow::Result<MergeStats> {
        self.require_write("import a bundle")?;
        let mut stats = self.preview_merge(&nodes, &edges);

        // Text to embed from, for any vector the bundle asked us to reproduce. Prefer the
        // incoming node (it is the authority for what arrived); fall back to what we hold.
        let incoming: HashMap<NodeId, &Node> = nodes.iter().map(|n| (n.id, n)).collect();

        let mut recs: Vec<WalRecord> = Vec::with_capacity(nodes.len() + edges.len() + vectors.len());
        // Nodes first: `apply` requires a node to precede the edges that reference it.
        for n in &nodes {
            recs.push(WalRecord::Node(n.clone()));
        }
        for e in edges {
            recs.push(WalRecord::Edge(e));
        }
        for (id, v) in vectors {
            match v {
                Some(v) => {
                    // A carried vector is only meaningful at this store's width. The bundle
                    // importer already refuses a foreign embedder, but it decides that from the
                    // bundle's OWN manifest — which is exactly the untrusted part — and this is a
                    // public API anyone can call. An undersized vector is not a loud failure
                    // either: brute-force cosine scores it 0.0, so it silently sinks in every
                    // ranking, from the durable WAL, after a restart.
                    if v.len() != self.embedder.dim() {
                        anyhow::bail!(
                            "a carried vector is {} wide but this store's embedder `{}` is {} wide \
                             — re-export the bundle without --with-vectors so the vectors are \
                             recomputed here, or re-index",
                            v.len(),
                            self.embedder.id(),
                            self.embedder.dim()
                        );
                    }
                    // A NaN or infinite component makes every cosine with it NaN, which no ranking
                    // orders consistently; refuse it at the boundary like a wrong width.
                    if v.iter().any(|x| !x.is_finite()) {
                        anyhow::bail!(
                            "a carried vector has a non-finite component — re-export the bundle \
                             without --with-vectors so the vectors are recomputed here"
                        );
                    }
                    stats.vectors_carried += 1;
                    recs.push(WalRecord::Vector(id, v));
                }
                None => {
                    // Re-embed from the node's own text. `body` is the full searchable text and
                    // is what ingest embeds; `label` is the fallback for a node with no body.
                    let text = incoming
                        .get(&id)
                        .copied()
                        .or_else(|| self.graph.get(id))
                        .map(|n| if n.body.is_empty() { n.label.clone() } else { n.body.clone() });
                    if let Some(text) = text {
                        stats.vectors_reembedded += 1;
                        recs.push(WalRecord::Vector(id, self.embedder.embed(&text)));
                    }
                    // A vector for a node the bundle never sent is skipped rather than fatal:
                    // a truncated bundle should import what it does carry.
                }
            }
        }

        self.commit_mutations(recs)?;
        Ok(stats)
    }

    /// Forget a node: remove it, its vector and its incident edges, durably.
    ///
    /// Returns `false` when the store never had it, so a repeat is a no-op rather than an error.
    /// Durable on return (the WAL is fsynced, and a replay re-applies the deletion rather than the
    /// original insert); call [`Store::save`] to remove the redb rows.
    ///
    /// **Scope, stated plainly because it is the part people get wrong:** this erases the node
    /// from *this store*. It does not reach a transcript still on disk, a repo still in git, or a
    /// bundle someone already holds. A `lore index --full` over an unredacted transcript will
    /// re-derive what was deleted — so for a secret that slipped past redaction, deleting here is
    /// necessary and not sufficient: fix the source too. The same honesty the bundle manifest
    /// carries about exports being copies.
    pub fn forget(&mut self, id: NodeId) -> anyhow::Result<bool> {
        self.require_write("forget a node")?;
        if self.graph.get(id).is_none() {
            return Ok(false);
        }
        self.commit_mutations(vec![WalRecord::Forget(id)])?;
        Ok(true)
    }

    pub fn add_note(&mut self, topic: Option<&str>, text: &str) -> anyhow::Result<NodeId> {
        if text.trim().is_empty() {
            anyhow::bail!("note text must not be empty");
        }
        // Redact secrets BEFORE anything is persisted, embedded, or hashed — the same
        // contract every other ingest path honors (Node.body is always redacted).
        let text = crate::redact::redact(text);
        let now = now_ms();
        let scope = topic.unwrap_or("note");
        let identity = format!("manual-note::{}::{}", scope, blake3::hash(text.as_bytes()).to_hex());
        let label: String = text.chars().take(80).collect();
        let node = Node::new(NodeKind::Decision, &identity, label, now)
            .with_body(text.clone())
            .with_summary(summarize(&text))
            .attr("scope", scope)
            .with_provenance(Provenance {
                source_tool: "mcp".into(),
                extractor: "manual".into(),
                confidence: 1.0,
                source_priority: 3,
                ..Default::default()
            });
        let id = node.id;
        let recs = vec![
            WalRecord::Node(node),
            WalRecord::Vector(id, self.embedder.embed(&text)),
        ];
        // commit_mutations fsyncs the WAL (durable). No full-store checkpoint on the hot
        // note path — that would rewrite redb + truncate the WAL under the shared lock,
        // making note latency scale with total graph size.
        self.commit_mutations(recs)?;
        Ok(id)
    }

    /// Ingest one normalized session: Session/Turn/Decision nodes + the fusion edges.
    ///
    /// Accepts a **partial** session (a tail read): turn indices are absolute, so ingesting
    /// turns 40..48 of a session already holding 0..40 upserts the same Session node and adds
    /// only the new turns. Prefer [`Store::feed`], which decides what to read in the first place.
    pub fn ingest_session(&mut self, s: &CanonicalSession) -> anyhow::Result<()> {
        self.require_write("ingest a session")?;
        let now = now_ms();
        let started = s.started_at_ms.unwrap_or(now);
        let repo_canon = s.repo_root.as_deref().map(|r| self.canon.resolve(r).to_string());
        let emb = &self.embedder;
        let mut recs: Vec<WalRecord> = Vec::new();
        // push a node + its embedding together
        let push_node = |recs: &mut Vec<WalRecord>, node: Node, embed_text: &str| {
            let id = node.id;
            recs.push(WalRecord::Node(node));
            if !embed_text.trim().is_empty() {
                recs.push(WalRecord::Vector(id, emb.embed(embed_text)));
            }
            id
        };

        // Session node
        let session_identity = format!("{}:{}", s.agent.tag(), s.native_session_id);
        // The intro is the session's *opening* — so it is only computed when this slice actually
        // contains the opening turn. A tail read leaves it empty, and `upsert_node` keeps what is
        // already there; otherwise every incremental ingest would rewrite a session's summary to
        // whatever it happened to say most recently, which is not what "what this session was
        // about" means.
        let has_opening = s.turns.first().map(|t| t.index) == Some(0);
        let intro: String = if has_opening {
            s.turns
                .iter()
                .find(|t| {
                    matches!(t.kind, MessageKind::User) && !decision::is_low_value_turn(&t.text)
                })
                .map(|t| t.text.chars().take(200).collect())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let prov = Provenance {
            source_tool: s.agent.tag().to_string(),
            native_session_id: Some(s.native_session_id.clone()),
            native_path: s.source_path.clone(),
            connector_version: s.connector_version.clone(),
            commit: s.commit.clone(),
            span: None,
            source_priority: 2,
            confidence: 1.0,
            extractor: "deterministic-v1".into(),
        };
        // Continuity attrs (§9.5): who ran it, where, how far it got, and when it last moved.
        // `turns` is the absolute count (last index + 1), not this slice's length, so a tail
        // read reports the session's real size rather than the size of the increment.
        let turn_high_water = s.turns.last().map(|t| t.index + 1).unwrap_or(0);
        let last_activity = s.turns.iter().filter_map(|t| t.ts_ms).max().unwrap_or(started);
        let mut session_node = Node::new(
            NodeKind::Session,
            &session_identity,
            format!("session {}", s.native_session_id.chars().take(8).collect::<String>()),
            started,
        )
        .with_body(intro.clone())
        .with_summary(summarize(&intro))
        .attr("agent", s.agent.tag())
        .attr("turns", turn_high_water.to_string())
        .attr("last_activity_ms", last_activity.to_string())
        .with_provenance(prov.clone());
        if let Some(rc) = &repo_canon {
            session_node = session_node.attr("repo", rc.clone());
        }
        let session_id = push_node(&mut recs, session_node, &intro);

        // Repo node + Session-derived-from-Repo edge
        if let Some(rc) = &repo_canon {
            let repo_node = Node::new(NodeKind::Repo, rc, basename(rc), now).attr("path", rc.clone());
            let repo_id = repo_node.id;
            recs.push(WalRecord::Node(repo_node));
            recs.push(WalRecord::Edge(Edge::new(session_id, repo_id, EdgeKind::DerivedFrom)));
        }

        // Turns
        for t in &s.turns {
            // Skip non-chat turns, empties, and control/command noise (slash-commands,
            // local-command output, interrupts) so they never become recallable Turn nodes.
            if !matches!(t.kind, MessageKind::User | MessageKind::Assistant)
                || decision::is_low_value_turn(&t.text)
            {
                continue;
            }
            let content_hash = blake3::hash(t.text.as_bytes());
            let turn_identity = format!("{}:{}:{}", session_identity, t.index, content_hash.to_hex());
            let label: String = t.text.chars().take(48).collect();
            let mut turn_node = Node::new(NodeKind::Turn, &turn_identity, label, t.ts_ms.unwrap_or(started))
                .with_body(t.text.clone())
                .with_summary(summarize(&t.text))
                // Which agent, on the node itself and not only in its provenance: it is what
                // a reader filters and colours by, and provenance is a citation.
                .attr("agent", s.agent.tag())
                .attr("role", if t.kind == MessageKind::User { "user" } else { "assistant" })
                .with_provenance(Provenance {
                    span: Some((t.index, t.index)),
                    ..prov.clone()
                });
            if let Some(m) = t.model.as_deref().filter(|m| !m.is_empty()) {
                turn_node = turn_node.attr("model", m);
            }
            let turn_id = push_node(&mut recs, turn_node, &t.text);
            recs.push(WalRecord::Edge(Edge::new(session_id, turn_id, EdgeKind::Contains)));

            for tp in &t.touched_files {
                let rel = rel_path(&mut self.canon, repo_canon.as_deref(), tp);
                let fid = file_identity(repo_canon.as_deref().unwrap_or(""), &rel);
                let file_node = Node::new(NodeKind::File, &fid, basename(&rel), now).attr("path", rel.clone());
                let file_id = file_node.id;
                recs.push(WalRecord::Node(file_node));
                recs.push(WalRecord::Edge(Edge::new(turn_id, file_id, EdgeKind::Touches)));
            }
        }

        // Decisions: deterministic cue extractor by default; the byo-llm extractor distills
        // richer {decision, rationale, rejected} when configured (T3, feature-gated).
        for cand in extract_decisions(s) {
            // Redact BEFORE persist/hash — the byo-llm extractor's output is not covered by
            // the ingest-time redaction (only turn text is), so a model could echo a token.
            // Idempotent for the deterministic path (its text is already-redacted turn text).
            let text = crate::redact::redact(&cand.text);
            let rationale = crate::redact::redact(&cand.rationale);
            let rejected: Vec<String> = cand.rejected.iter().map(|r| crate::redact::redact(r)).collect();

            let scope = repo_canon.clone().unwrap_or_else(|| session_identity.clone());
            let dec_identity = format!("{}::{}", scope, text.to_lowercase());
            // Stamp the decision at the turn that made it, not at the session's start. Every
            // decision in a session used to share one timestamp, which made them
            // indistinguishable in time — and `detect_supersessions` requires the superseder to
            // be strictly newer, so a decision could never supersede an earlier one from the
            // *same* session ("we'll use X instead of Y", said an hour later, is the common
            // case). Falls back to the session start when a turn carries no timestamp.
            let decided_at = s
                .turns
                .iter()
                .find(|t| t.index == cand.turn_index)
                .and_then(|t| t.ts_ms)
                .unwrap_or(started);
            // Keep the rationale in the body (drill-down); the summary stays the decision itself.
            let body = if rationale.is_empty() {
                text.clone()
            } else {
                format!("{text}\n\nRationale: {rationale}")
            };
            let mut dec_node = Node::new(NodeKind::Decision, &dec_identity, text.clone(), decided_at)
                .with_body(body)
                .with_summary(summarize(&text))
                // `scope` (repo or session) groups decisions for supersession detection.
                .attr("scope", scope.clone())
                .with_provenance(Provenance {
                    confidence: cand.confidence,
                    extractor: cand.extractor.to_string(),
                    ..prov.clone()
                });
            if !rejected.is_empty() {
                dec_node = dec_node.attr("rejected", rejected.join("; "));
            }
            let dec_id = push_node(&mut recs, dec_node, &text);
            recs.push(WalRecord::Edge(Edge::new(dec_id, session_id, EdgeKind::DecidedIn)));

            // `decision::extract` stamps the turn's **absolute** `Turn::index`, which is only
            // the same as its position in `turns` on a full read. On a tail read the two
            // diverge, and a positional lookup would hang `Produced` edges on the wrong turn's
            // files (or none) — silently, since both are in range.
            if let Some(turn) = s.turns.iter().find(|t| t.index == cand.turn_index) {
                for tp in &turn.touched_files {
                    let rel = rel_path(&mut self.canon, repo_canon.as_deref(), tp);
                    // re-assert the File node so the Produced edge always has both endpoints
                    let fid = file_identity(repo_canon.as_deref().unwrap_or(""), &rel);
                    let file_node = Node::new(NodeKind::File, &fid, basename(&rel), now).attr("path", rel.clone());
                    let file_id = file_node.id;
                    recs.push(WalRecord::Node(file_node));
                    recs.push(WalRecord::Edge(Edge::new(dec_id, file_id, EdgeKind::Produced)));
                }
            }
        }

        self.commit_mutations(recs)
    }

    /// Crunch a repo into Repo/File/Symbol/Framework nodes + edges, with the newest
    /// [`DEFAULT_HISTORY`] commits.
    pub fn ingest_repo(&mut self, root: &Path) -> anyhow::Result<()> {
        self.ingest_repo_with(root, DEFAULT_HISTORY)
    }

    /// [`Self::ingest_repo`], keeping the newest `history` commits as Commit nodes (0 = all).
    pub fn ingest_repo_with(&mut self, root: &Path, history: usize) -> anyhow::Result<()> {
        self.require_write("crunch a repo")?;
        let now = now_ms();
        let scan = coderepo::scan(root)?;
        let root_canon = self.canon.resolve(&root.to_string_lossy()).to_string();
        let emb = &self.embedder;
        let mut recs: Vec<WalRecord> = Vec::new();

        // Git history → the commit axis of the provenance wedge (best-effort; None if no repo).
        let git = git::mine(root, history_cap(history));
        // The complete on-disk file set (not just symbol-bearing scan.files) so commits
        // touching non-symbol files (e.g. .md, .toml, .json) still generate ChangedBy edges.
        // Reuses scan's single skip-filtered walk — a second raw `walkdir` here re-descended
        // `target/`/`.git/`/`node_modules/` and dominated repo-crunch time. Paths are
        // root-relative, forward-slashed, matching scan.files keys and the git paths below.
        let scanned: std::collections::HashSet<String> = scan.all_files.iter().cloned().collect();
        // Prefix to strip from git repo-root-relative paths when `root` is a sub-directory
        // of the repo (e.g. `--repo ./crates/foo` → strip "crates/foo/" from git paths).
        let git_path_prefix: String = git
            .as_ref()
            .and_then(|g| g.workdir.as_ref())
            .and_then(|wd| crate::paths::canonical(root).ok().map(|cr| (wd.clone(), cr)))
            .and_then(|(wd, cr)| cr.strip_prefix(&wd).ok().map(|p| p.to_path_buf()))
            .map(|rel| {
                let s = rel.to_string_lossy().replace('\\', "/");
                if s.is_empty() { s } else { format!("{s}/") }
            })
            .unwrap_or_default();

        let mut repo_node =
            Node::new(NodeKind::Repo, &root_canon, scan.repo_label.clone(), now).attr("path", root_canon.clone());
        if let Some(head) = git.as_ref().and_then(|g| g.head_short()) {
            repo_node = repo_node.attr("commit", head);
        }
        let repo_id = repo_node.id;
        recs.push(WalRecord::Node(repo_node));

        for fw in &scan.frameworks {
            let fw_node = Node::new(NodeKind::Framework, fw, fw.clone(), now);
            let fw_id = fw_node.id;
            recs.push(WalRecord::Node(fw_node));
            recs.push(WalRecord::Edge(Edge::new(repo_id, fw_id, EdgeKind::DependsOn)));
        }

        for (rel, syms) in &scan.files {
            let fid = file_identity(&root_canon, rel);
            let file_node = Node::new(NodeKind::File, &fid, basename(rel), now).attr("path", rel.clone());
            let file_id = file_node.id;
            recs.push(WalRecord::Node(file_node));
            recs.push(WalRecord::Edge(Edge::new(repo_id, file_id, EdgeKind::Contains)));
            let sym_names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
            recs.push(WalRecord::Vector(file_id, emb.embed(&format!("{} {}", rel, sym_names.join(" ")))));

            for sym in syms {
                let sym_identity = format!("{}\u{1}{}\u{1}{}", fid, sym.kind, sym.name);
                let sym_node = Node::new(NodeKind::Symbol, &sym_identity, sym.name.clone(), now)
                    .attr("kind", sym.kind)
                    .attr("file", rel.clone());
                let sym_id = sym_node.id;
                recs.push(WalRecord::Node(sym_node));
                recs.push(WalRecord::Edge(Edge::new(file_id, sym_id, EdgeKind::Defines)));
                recs.push(WalRecord::Vector(sym_id, emb.embed(&sym.name)));
            }
        }

        // Commit nodes (citable provenance) + File-ChangedBy-Commit fusion edges. Each commit
        // carries its own oid as provenance so a recalled commit is itself citable.
        if let Some(g) = &git {
            for c in &g.commits {
                let summary = crate::redact::redact(&c.summary);
                let author = crate::redact::redact(&c.author);
                let mut commit_node = Node::new(NodeKind::Commit, &c.oid, c.short.clone(), c.time_ms)
                    .with_body(summary)
                    .attr("oid", c.oid.clone())
                    .attr("author", author.clone())
                    // every path the commit changed, scanned or not — the ChangedBy edges
                    // below only reach files this index run read
                    .attr("files_changed", c.changed.len().to_string());
                if c.message.lines().nth(1).is_some() {
                    // only when there is more than the subject, which is already the body
                    // redact the whole message, then shorten — never the other way round
                    commit_node = commit_node
                        .attr("message", crate::git::cap_message(&crate::redact::redact(&c.message)));
                }
                if !c.changed.is_empty() {
                    // The paths themselves, not only the edges: a file this commit deleted, or
                    // one outside what the index reads, has no File node to hang an edge on,
                    // and would otherwise be a number with nothing behind it.
                    let paths: Vec<&str> =
                        c.changed.iter().take(crate::git::CHANGED_PATHS_CAP).map(String::as_str).collect();
                    commit_node = commit_node.attr("changed_paths", paths.join("\n"));
                }
                if let Some(st) = c.stats {
                    commit_node = commit_node
                        .attr("insertions", st.insertions.to_string())
                        .attr("deletions", st.deletions.to_string());
                }
                let commit_node = commit_node
                    .with_provenance(Provenance {
                        source_tool: "git".into(),
                        commit: Some(c.oid.clone()),
                        source_priority: 3,
                        confidence: 1.0,
                        extractor: "repo-git-v1".into(),
                        ..Default::default()
                    });
                let commit_id = commit_node.id;
                recs.push(WalRecord::Node(commit_node));
                recs.push(WalRecord::Edge(Edge::new(repo_id, commit_id, EdgeKind::Contains)));
                // Who wrote it, as a node: "what has this person been changing" is a walk
                // from one Person, and an attribute on four hundred commits is not walkable.
                // Identity is the author name as git records it — the same person under two
                // spellings is two nodes, and no email is read or stored.
                if !author.trim().is_empty() {
                    let person = Node::new(NodeKind::Person, author.trim(), author.trim().to_string(), c.time_ms);
                    let person_id = person.id;
                    recs.push(WalRecord::Node(person));
                    recs.push(WalRecord::Edge(Edge::new(person_id, commit_id, EdgeKind::Produced)));
                }
                // Commits are provenance anchors, not recallable "memories" — recall ranks
                // over Turn/Decision/Implementation (PLAN.md §5.1), so they are NOT embedded
                // into the search index (else a busy history floods every query).

                for rel in c.changed.iter().filter_map(|git_path| {
                    let p = git_path.strip_prefix(&git_path_prefix).unwrap_or(git_path);
                    scanned.contains(p).then(|| p.to_string())
                }) {
                    let fid = file_identity(&root_canon, &rel);
                    // Re-assert the File node so the ChangedBy edge always has both endpoints
                    // (a commit may touch a file with no extracted symbols, hence no scan node).
                    let file_node = Node::new(NodeKind::File, &fid, basename(&rel), now).attr("path", rel.clone());
                    let file_id = file_node.id;
                    recs.push(WalRecord::Node(file_node));
                    recs.push(WalRecord::Edge(Edge::new(file_id, commit_id, EdgeKind::ChangedBy)));
                }
            }
        }

        self.commit_mutations(recs)
    }

    /// Link each session to the one it follows in the same scope — the lineage chain (§9.5).
    ///
    /// Scope is the repo a session ran in; sessions with no repo are skipped rather than
    /// chained into a global pile, because "the previous session on this machine" is not a
    /// meaningful predecessor. Ordering is `(first_seen_ms, id)` so it is deterministic when two
    /// sessions start in the same millisecond. Cross-agent by design: for a swarm, the session
    /// before yours matters whether it was Claude Code, Codex or aider.
    ///
    /// Idempotent (edges are content-addressed) and, like `detect_supersessions`, a whole-graph
    /// pass at the end of an index run. **Known imprecision, stated rather than hidden:** a
    /// session ingested out of order lands between two already-linked ones, and the older,
    /// coarser link stays (nothing is ever removed). The chain remains connected and exact order
    /// is always recoverable from `first_seen_ms`; only the "immediately follows" reading of an
    /// individual stale edge weakens.
    pub fn link_session_lineage(&mut self) -> anyhow::Result<usize> {
        let mut by_scope: std::collections::BTreeMap<String, Vec<(i64, NodeId)>> =
            std::collections::BTreeMap::new();
        for n in self.graph.nodes.values() {
            if n.kind != NodeKind::Session {
                continue;
            }
            let Some(repo) = n.attrs.get("repo").filter(|r| !r.is_empty()) else { continue };
            by_scope.entry(repo.clone()).or_default().push((n.first_seen_ms, n.id));
        }
        let mut recs: Vec<WalRecord> = Vec::new();
        for (_scope, mut sessions) in by_scope {
            sessions.sort_unstable();
            for pair in sessions.windows(2) {
                let (earlier, later) = (pair[0].1, pair[1].1);
                recs.push(Edge::new(later, earlier, EdgeKind::Continues).into_record());
            }
        }
        // Every edge here may already exist; `upsert_edge` drops the duplicates, so the count
        // reported is edges *considered*, and re-running adds nothing.
        let n = recs.len();
        if n > 0 {
            self.commit_mutations(recs)?;
        }
        Ok(n)
    }

    /// Write onto each session which models wrote its turns, and how many turns each:
    /// `models = "claude-fable-5-2:411,claude-opus-5-5:12"`, most turns first.
    ///
    /// A whole-graph pass at the end of an index run rather than something ingest stamps,
    /// because ingest often sees only a session's tail: a count taken from the forty new turns
    /// of a four-hundred-turn session would overwrite the truth with a fraction of it. The
    /// turns are all in the graph by now, so this counts them there.
    ///
    /// Idempotent, and quiet when nothing changed — a session whose `models` is already right
    /// is not rewritten. Returns the number of sessions updated.
    pub fn stamp_session_models(&mut self) -> anyhow::Result<usize> {
        let mut recs: Vec<WalRecord> = Vec::new();
        for s in self.graph.nodes.values().filter(|n| n.kind == NodeKind::Session) {
            let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
            for id in self.graph.neighbor_ids(s.id) {
                let Some(t) = self.graph.nodes.get(&id).filter(|t| t.kind == NodeKind::Turn) else { continue };
                if let Some(m) = t.attrs.get("model") {
                    *counts.entry(m.as_str()).or_default() += 1;
                }
            }
            let mut ranked: Vec<(&str, usize)> = counts.into_iter().collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            let models = ranked.iter().map(|(m, c)| format!("{m}:{c}")).collect::<Vec<_>>().join(",");
            if models.is_empty() || s.attrs.get("models") == Some(&models) {
                continue;
            }
            recs.push(WalRecord::Node(s.clone().attr("models", models)));
        }
        let n = recs.len();
        if n > 0 {
            self.commit_mutations(recs)?;
        }
        Ok(n)
    }

    /// Detect + record `Supersedes` edges over the whole graph (R4 drift detection, PLAN.md
    /// §5.3). **Conservative + high-precision:** a decision that *explicitly* names what it
    /// replaces (`… instead of <X>`) supersedes the **unique** older decision in the **same
    /// scope** whose text contains `<X>` as a word. Ambiguous (0 or >1 candidate) or same-time
    /// pairs are skipped — supersession is never guessed, because the recall filter redirects a
    /// superseded decision and a false positive would hide a still-valid one. Idempotent:
    /// `Supersedes` edges are content-addressed, so re-running re-asserts the same edges.
    /// Returns the number of edges recorded.
    pub fn detect_supersessions(&mut self) -> anyhow::Result<usize> {
        struct Dec {
            id: NodeId,
            scope: String,
            text: String,
            ts: i64,
        }
        let decisions: Vec<Dec> = self
            .graph
            .nodes
            .values()
            .filter(|n| n.kind == NodeKind::Decision)
            .map(|n| Dec {
                id: n.id,
                scope: n.attrs.get("scope").cloned().unwrap_or_default(),
                text: n.label.to_lowercase(),
                ts: n.first_seen_ms,
            })
            .collect();

        let mut recs: Vec<WalRecord> = Vec::new();
        for d in &decisions {
            let Some(x) = decision::superseded_subject(&d.text) else { continue };
            let matches: Vec<&Dec> = decisions
                .iter()
                .filter(|o| {
                    o.id != d.id
                        && !o.scope.is_empty()
                        && o.scope == d.scope
                        && o.ts < d.ts // the superseder is strictly newer
                        && contains_word(&o.text, &x)
                })
                .collect();
            if matches.len() == 1 {
                // `from` supersedes `to` (graph.superseded_by records to → from).
                recs.push(WalRecord::Edge(Edge::new(d.id, matches[0].id, EdgeKind::Supersedes)));
            }
        }
        let n = recs.len();
        if n > 0 {
            self.commit_mutations(recs)?;
        }
        Ok(n)
    }
}

/// Whether `word` appears as a standalone alphanumeric token in `text` (both lowercased).
fn contains_word(text: &str, word: &str) -> bool {
    text.split(|c: char| !c.is_alphanumeric()).any(|t| t == word)
}

/// Make a touched-file path repo-relative against the session's repo root when possible, so
/// it shares identity with the repo-crunch File nodes (enabling the fusion edges).
///
/// The canonicalization goes through [`CanonCache`]: this is the per-turn, per-touched-file
/// call site, and the same paths recur constantly across a session.
fn rel_path(cache: &mut CanonCache, repo_canon: Option<&str>, touched: &str) -> String {
    let tc = cache.resolve(touched);
    if let Some(rr) = repo_canon {
        // Repo-relative paths are `/`-separated whatever the OS: they are graph identity, and a
        // Windows index must name `src/store.rs` exactly as a Unix one does.
        // (Only on Windows: on Unix a backslash is a legal character in a file name.)
        let slashed = |p: &str| if cfg!(windows) { p.replace('\\', "/") } else { p.to_string() };
        if let Some(stripped) = tc.strip_prefix(rr) {
            return slashed(stripped.trim_start_matches(['/', '\\']));
        }
        if let Some(stripped) = touched.strip_prefix(rr) {
            return slashed(stripped.trim_start_matches(['/', '\\']));
        }
    }
    touched.replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AgentKind, CanonicalSession, MessageKind, Turn};

    #[test]
    fn a_burst_of_inbox_segments_never_renames_over_a_durable_one() {
        // A read-only agent taking several notes in one turn publishes far faster than the
        // millisecond clock ticks. Every segment must survive: a note is the one record class
        // with no upstream source, and `publish_inbox_segment` returning Ok is the durability
        // ACK the agent was given.
        let dir = tempfile::tempdir().unwrap();
        let inbox = dir.path().join("inbox");
        const N: usize = 64;
        for i in 0..N {
            let node = Node::new(NodeKind::Decision, &format!("burst::{i}"), format!("note {i}"), 0);
            publish_inbox_segment(&inbox, &[WalRecord::Node(node)]).unwrap();
        }

        let mut segs: Vec<PathBuf> = std::fs::read_dir(&inbox)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "log"))
            .collect();
        assert_eq!(segs.len(), N, "every published segment is still on disk");

        // …and a drain still applies them in publication order (the same sort `drain_inbox` uses).
        segs.sort();
        let labels: Vec<String> = segs
            .iter()
            .flat_map(|p| Wal::replay(p).unwrap().records)
            .map(|r| match r {
                WalRecord::Node(n) => n.label,
                _ => unreachable!("the burst published nodes only"),
            })
            .collect();
        assert_eq!(
            labels,
            (0..N).map(|i| format!("note {i}")).collect::<Vec<_>>(),
            "drained in the order they were published"
        );
    }

    #[test]
    fn wal_vector_payload_is_raw_bytes_and_roundtrips() {
        use crate::embed::Embedder as _;
        let v = crate::embed::HashEmbedder.embed("the durable store decision, redb over sled");
        assert_eq!(v.len(), crate::embed::DIM);
        let payload = encode_wal_record(&WalRecord::Vector(42u128, v.clone()));

        // The point of the change: a tag, an id, and the floats verbatim — no decimal text.
        assert_eq!(payload[0], WAL_TAG_VECTOR);
        assert_eq!(payload.len(), 1 + 16 + v.len() * 4, "1 tag + u128 id + 4 bytes per float");

        // Size: the encode-cost win (no float→decimal formatting) is unconditional, but the
        // *byte* win depends on the embedder. `HashEmbedder` is sparse — mostly exact zeros,
        // which JSON writes as "0.0" in the same 4 bytes an f32 takes — so here binary merely
        // isn't worse. The saving lands on the dense semantic backends, asserted below.
        let as_json = serde_json::to_vec(&WalRecord::Vector(42u128, v.clone())).unwrap();
        assert!(payload.len() <= as_json.len(), "never larger: {} vs {}", payload.len(), as_json.len());

        // A dense, full-precision vector — what `static` / `neural` emit — is where it pays.
        let dense: Vec<f32> = (0..crate::embed::DIM)
            .map(|i| 0.061_237_243 + i as f32 * 1e-7)
            .collect();
        let dense_bin = encode_wal_record(&WalRecord::Vector(7, dense.clone()));
        let dense_json = serde_json::to_vec(&WalRecord::Vector(7, dense)).unwrap();
        assert!(
            dense_bin.len() * 2 < dense_json.len(),
            "dense vectors more than halve: {} vs {}",
            dense_bin.len(),
            dense_json.len()
        );

        match decode_wal_record(&payload) {
            Some(WalRecord::Vector(id, got)) => {
                assert_eq!(id, 42u128);
                assert_eq!(got, v, "every float survives the round-trip exactly");
            }
            _ => panic!("vector record must decode back to a vector"),
        }
    }

    /// A frame that passed length + CRC but carries a tag we don't know is ACKed data, not a
    /// torn tail — replay must refuse rather than return success having dropped it.
    #[test]
    fn replay_refuses_a_crc_valid_frame_it_cannot_decode() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut store = Store::open(dir.path()).unwrap();
            store.add_note(None, "a real note that must not be dropped").unwrap();
        }
        // Append a well-formed frame carrying a tag from the future.
        {
            use std::io::Write as _;
            let payload = vec![42u8, 1, 2, 3]; // unknown tag, intact CRC
            let mut f = OpenOptions::new().append(true).open(dir.path().join("wal.log")).unwrap();
            f.write_all(&(payload.len() as u32).to_le_bytes()).unwrap();
            f.write_all(&crc32fast::hash(&payload).to_le_bytes()).unwrap();
            f.write_all(&payload).unwrap();
        }
        let err = match Store::open(dir.path()) {
            Ok(_) => panic!("opening must not succeed while discarding an intact ACKed record"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("unrecognized WAL payload"), "says what it hit: {err}");
    }

    #[test]
    fn wal_rejects_a_malformed_or_unknown_payload() {
        assert!(decode_wal_record(&[]).is_none(), "empty payload has no tag");
        assert!(decode_wal_record(&[99, 1, 2, 3]).is_none(), "unknown tag");
        // A vector body that isn't id + whole floats must not be half-decoded into garbage.
        assert!(decode_wal_record(&[WAL_TAG_VECTOR, 1, 2, 3]).is_none(), "truncated id");
        let mut ragged = vec![WAL_TAG_VECTOR];
        ragged.extend_from_slice(&7u128.to_le_bytes());
        ragged.extend_from_slice(&[0u8; 6]); // 6 bytes is not a whole number of f32
        assert!(decode_wal_record(&ragged).is_none(), "ragged float tail");
    }

    /// A legacy WAL must not be mis-decoded, and must not take manual notes down with it.
    #[test]
    fn legacy_wal_salvages_notes_then_refuses() {
        let dir = tempfile::tempdir().unwrap();
        // Build a store, add a note, and deliberately do NOT checkpoint — the note now lives
        // only in the WAL, which is exactly the state a crashed MCP session leaves behind.
        let note_id = {
            let mut store = Store::open(dir.path()).unwrap();
            let id = store.add_note(Some("storage"), "we chose redb for the durable store").unwrap();
            assert!(store.uncheckpointed() > 0, "the note is WAL-only");
            id
        };

        // Rewrite that WAL in the pre-binary JSON framing, as an older binary would have.
        {
            let recs = Wal::replay(&dir.path().join("wal.log")).unwrap().records;
            assert!(!recs.is_empty(), "fixture must have records to downgrade");
            let mut buf = Vec::new();
            for r in &recs {
                let payload = serde_json::to_vec(r).unwrap();
                buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
                buf.extend_from_slice(&crc32fast::hash(&payload).to_le_bytes());
                buf.extend_from_slice(&payload);
            }
            std::fs::write(dir.path().join("wal.log"), buf).unwrap();
        }

        let err = match Store::open(dir.path()) {
            Ok(_) => panic!("a WAL this build cannot replay must not be silently applied"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("Recovered 1 manual note"), "reports the rescue: {err}");
        assert!(err.contains("fresh --data-dir"), "says how to recover: {err}");

        // The note is OUT of the doomed data-dir, in a sibling file that survives `rm -rf`ing
        // it — which is exactly what the refusal message tells the user to do next.
        let salvaged_at = salvage_path(dir.path());
        assert_ne!(salvaged_at.parent(), Some(dir.path()), "must not live inside the dead store");
        assert!(!salvaged_at.starts_with(dir.path()), "must survive deleting the data-dir");
        let salvaged = std::fs::read_to_string(&salvaged_at).unwrap();
        let n: Node = serde_json::from_str(salvaged.trim()).unwrap();
        assert_eq!(n.id, note_id);
        assert!(n.body.contains("redb"), "the note's text is intact, not just its id");
        assert!(is_manual_note(&n));
    }

    #[test]
    fn checkpoint_is_due_when_idle_or_when_enough_piles_up() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();

        // Nothing pending: never checkpoint, however long it has been quiet.
        assert!(!store.checkpoint_due(now_ms() + 10_000_000, 30_000, 64));

        store.add_note(None, "a decision worth keeping").unwrap();
        let pending = store.uncheckpointed();
        assert!(pending > 0);
        // Read the clock *after* the mutation — `add_note` stamps `last_mutation_ms` itself,
        // so a `now` captured earlier makes the idle window look shorter than it is.
        let now = now_ms();

        // Busy and below the cap: leave it alone, that's the whole reason notes skip save().
        assert!(!store.checkpoint_due(now, 30_000, 1_000));
        // Quiet for long enough: fold it in between requests.
        assert!(store.checkpoint_due(now + 30_000, 30_000, 1_000));
        // Enough piled up: fold it in even while busy, so the exposure window stays bounded.
        assert!(store.checkpoint_due(now, 30_000, pending));

        // After a checkpoint the WAL is empty again, so nothing is due.
        store.save().unwrap();
        assert_eq!(store.uncheckpointed(), 0);
        assert!(!store.checkpoint_due(now + 10_000_000, 30_000, 1));
    }

    #[test]
    fn a_newer_format_version_is_refused_rather_than_misread() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut store = Store::open(dir.path()).unwrap();
            store.ingest_session(&demo_session()).unwrap();
            store.save().unwrap();
        }
        // Stamp a version from the future, as a newer binary would.
        {
            let db = Database::create(dir.path().join("graph.redb")).unwrap();
            let wtx = db.begin_write().unwrap();
            {
                let mut tm = wtx.open_table(T_META).unwrap();
                let future = FORMAT_VERSION + 1;
                tm.insert("format_version", serde_json::to_vec(&future).unwrap().as_slice())
                    .unwrap();
            }
            wtx.commit().unwrap();
        }
        let err = match Store::open(dir.path()) {
            Ok(_) => panic!("a store from a newer build must not be read on a guess"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("format v"), "names the mismatch: {err}");
    }

    #[test]
    fn vec_codec_roundtrips_and_rejects_legacy() {
        let v = vec![0.0f32, 1.5, -2.25, f32::MIN_POSITIVE, 3.14159];
        let bytes = vec_to_bytes(&v);
        assert_eq!(bytes.len(), v.len() * 4);
        assert_eq!(bytes_to_vec(&bytes).unwrap(), v);
        // A legacy JSON blob ("[0.0,1.5]") has a length not divisible by 4 here → rejected,
        // not silently mis-decoded into garbage floats.
        assert!(bytes_to_vec(b"[0.0,1.5]").is_err());
    }

    #[test]
    fn canon_is_resolved_once_per_path() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join("src")).unwrap();
        let file = repo.path().join("src").join("store.rs");
        std::fs::write(&file, b"").unwrap();
        let root = canon(&repo.path().to_string_lossy());
        let touched = file.to_string_lossy().to_string();

        let mut cache = CanonCache::default();
        let first = rel_path(&mut cache, Some(&root), &touched);
        assert_eq!(first, "src/store.rs");
        // A session touches the same handful of files on turn after turn; every repeat must be
        // a map hit, not another `canonicalize` syscall.
        for _ in 0..5 {
            assert_eq!(rel_path(&mut cache, Some(&root), &touched), first);
        }
        assert_eq!(cache.0.len(), 1, "one path, resolved once");
    }

    /// Proof that a repeat never reaches the filesystem: resolved through a symlink, an
    /// uncached `canonicalize` failure would fall back to the raw path and stop stripping the
    /// repo root, so an unchanged answer can only have come from the cache.
    #[cfg(unix)]
    #[test]
    fn a_cached_path_is_not_re_stated() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(real.join("src")).unwrap();
        std::fs::write(real.join("src").join("store.rs"), b"").unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let root = canon(&real.to_string_lossy());
        let touched = link.join("src").join("store.rs").to_string_lossy().to_string();

        let mut cache = CanonCache::default();
        assert_eq!(rel_path(&mut cache, Some(&root), &touched), "src/store.rs", "resolved through the symlink");
        std::fs::remove_file(&link).unwrap();
        assert_eq!(rel_path(&mut cache, Some(&root), &touched), "src/store.rs", "served from the cache");
    }

    fn turn(i: usize, k: MessageKind, text: &str, files: &[&str]) -> Turn {
        Turn {
            index: i,
            kind: k,
            text: text.to_string(),
            ts_ms: Some(1000 + i as i64),
            touched_files: files.iter().map(|s| s.to_string()).collect(),
            model: None,
            raw: serde_json::Value::Null,
        }
    }

    fn demo_session() -> CanonicalSession {
        CanonicalSession {
            native_session_id: "s-123".into(),
            agent: AgentKind::ClaudeCode,
            repo_root: None,
            commit: Some("abc123".into()),
            started_at_ms: Some(1000),
            source_path: Some("/x/s-123.jsonl".into()),
            connector_version: Some("2.1.195".into()),
            unreadable_lines: 0,
            turns: vec![
                turn(0, MessageKind::User, "what store should we use", &[]),
                turn(1, MessageKind::Assistant, "Let's use redb for the durable store.", &["src/store.rs"]),
            ],
        }
    }

    /// A session anchored to `repo` (so decisions share a scope) with one decision turn.
    #[test]
    fn three_decisions_in_one_turn_are_three_nodes() {
        // The extractor takes up to three per turn; identity is (scope, text), so they must not
        // collapse into one node keyed on the turn.
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let repo = tempfile::tempdir().unwrap();
        let rp = repo.path().to_string_lossy().to_string();
        store
            .ingest_session(&decision_sess(
                "s1",
                1000,
                &rp,
                "We'll use redb for the durable store. We decided to ship attest in the release. \
                 Let's use age for the bundle encryption.",
            ))
            .unwrap();
        let decisions = store.graph.nodes.values().filter(|n| n.kind == NodeKind::Decision).count();
        assert_eq!(decisions, 3);
    }

    #[test]
    fn a_carried_vector_with_a_non_finite_component_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let node = Node::new(NodeKind::Decision, "nan::1", "use redb", 0);
        let mut v = vec![0.0f32; store.embedder_dim()];
        v[0] = f32::NAN;
        let err = store.merge_records(vec![node.clone()], vec![], vec![(node.id, Some(v))]).unwrap_err();
        assert!(err.to_string().contains("non-finite"), "{err}");
        assert!(store.index.get(node.id).is_none(), "nothing reached the index");
    }

    #[test]
    fn a_cursor_recorded_under_the_typed_path_moves_to_the_canonical_key() {
        // A store from before cursors were canonical holds `session.jsonl`-style keys. The first
        // feed under any spelling must move it — even when it returns Skipped — and the save must
        // drop the old row, so one transcript is one cursor in memory and in redb.
        let work = tempfile::tempdir().unwrap();
        let file = work.path().join("s.jsonl");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/sessions/demo-claude-code.jsonl"),
            &file,
        )
        .unwrap();
        let data = tempfile::tempdir().unwrap();
        let src = crate::ingest::claude_code::ClaudeCode;
        let typed = work.path().join(".").join("s.jsonl");
        let legacy = SourceCursor::key("claude_code", &typed.display().to_string());
        {
            let mut store = Store::open(data.path()).unwrap();
            store.feed(&src, &file, false, |_| {}).unwrap();
            // Rewrite it as an old store would have kept it.
            let canonical = store.cursors.keys().next().unwrap().clone();
            let mut c = store.cursors.remove(&canonical).unwrap();
            c.path = typed.display().to_string();
            store.dirty.cursors.insert(canonical);
            store.record_cursor(c);
            store.save().unwrap();
        }
        let mut store = Store::open(data.path()).unwrap();
        assert!(store.cursors.contains_key(&legacy));
        assert!(matches!(store.feed(&src, &typed, false, |_| {}).unwrap(), FeedOutcome::Skipped));
        assert!(!store.cursors.contains_key(&legacy), "moved off the typed key");
        assert_eq!(store.cursor_count(), 1);
        assert!(store.cursors_dirty(), "a skip that migrated a cursor still has something to save");
        store.save().unwrap();
        drop(store);
        let store = Store::open(data.path()).unwrap();
        assert_eq!(store.cursor_count(), 1, "and the old row is gone from redb");
        assert!(!store.cursors.contains_key(&legacy));
    }

    fn decision_sess(id: &str, started: i64, repo: &str, decision: &str) -> CanonicalSession {
        CanonicalSession {
            native_session_id: id.into(),
            agent: AgentKind::ClaudeCode,
            repo_root: Some(repo.into()),
            commit: None,
            started_at_ms: Some(started),
            source_path: None,
            connector_version: None,
            // The turn's own timestamp must agree with the session start: a decision is now
            // stamped at the turn that made it, and a fixture whose session starts at 2000 while
            // its only turn claims 1000 is not a session any connector could produce.
            turns: vec![Turn { ts_ms: Some(started), ..turn(0, MessageKind::Assistant, decision, &[]) }],
            unreadable_lines: 0,
        }
    }

    #[test]
    fn a_migrated_cursor_row_is_dropped_by_a_full_checkpoint_too() {
        // A store from before cursors were canonical holds `session.jsonl`-style keys. The first
        // feed under any spelling must move it — even when it returns Skipped — and the save must
        // drop the old row, so one transcript is one cursor in memory and in redb.
        let work = tempfile::tempdir().unwrap();
        let file = work.path().join("s.jsonl");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/sessions/demo-claude-code.jsonl"),
            &file,
        )
        .unwrap();
        let data = tempfile::tempdir().unwrap();
        let src = crate::ingest::claude_code::ClaudeCode;
        let typed = work.path().join(".").join("s.jsonl");
        let legacy = SourceCursor::key("claude_code", &typed.display().to_string());
        {
            let mut store = Store::open(data.path()).unwrap();
            store.feed(&src, &file, false, |_| {}).unwrap();
            // Rewrite it as an old store would have kept it.
            let canonical = store.cursors.keys().next().unwrap().clone();
            let mut c = store.cursors.remove(&canonical).unwrap();
            c.path = typed.display().to_string();
            store.dirty.cursors.insert(canonical);
            store.record_cursor(c);
            store.save().unwrap();
        }
        let mut store = Store::open(data.path()).unwrap();
        assert!(store.cursors.contains_key(&legacy));
        assert!(matches!(store.feed(&src, &typed, false, |_| {}).unwrap(), FeedOutcome::Skipped));
        assert!(!store.cursors.contains_key(&legacy), "moved off the typed key");
        assert_eq!(store.cursor_count(), 1);
        assert!(store.cursors_dirty(), "a skip that migrated a cursor still has something to save");
        // `lore index --full` rewrites every row instead of the dirty ones.
        store.mark_all_dirty();
        store.save().unwrap();
        drop(store);
        let store = Store::open(data.path()).unwrap();
        assert_eq!(store.cursor_count(), 1, "and the old row is gone from redb");
        assert!(!store.cursors.contains_key(&legacy));
    }

    #[test]
    fn supersession_detection_links_explicit_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap(); // a real path so repo_root canonicalizes
        let rp = repo.path().to_string_lossy().to_string();
        let mut store = Store::open(dir.path()).unwrap();
        // older decision: sled; newer decision: redb, explicitly replacing sled.
        store.ingest_session(&decision_sess("s1", 1000, &rp, "Let's use sled for the durable store.")).unwrap();
        store
            .ingest_session(&decision_sess("s2", 2000, &rp, "Switch to redb for the durable store instead of sled."))
            .unwrap();

        assert_eq!(store.detect_supersessions().unwrap(), 1, "the redb decision supersedes the unique older sled one");

        let dec = |needle: &str, exclude: &str| {
            store
                .graph
                .nodes
                .values()
                .find(|n| {
                    n.kind == NodeKind::Decision
                        && n.body.to_lowercase().contains(needle)
                        && !n.body.to_lowercase().contains(exclude)
                })
                .map(|n| n.id)
                .unwrap()
        };
        let sled = dec("sled", "redb");
        let redb = dec("redb", "zzz");
        assert_eq!(store.graph.superseder_of(sled), Some(redb), "recall redirects sled → redb");

        // No explicit cue → no supersession (a plain second choice is NOT linked).
        let mut s2 = Store::open(tempfile::tempdir().unwrap().path()).unwrap();
        let r2 = tempfile::tempdir().unwrap();
        let rp2 = r2.path().to_string_lossy().to_string();
        s2.ingest_session(&decision_sess("a", 1000, &rp2, "Let's use sled for the store.")).unwrap();
        s2.ingest_session(&decision_sess("b", 2000, &rp2, "Let's use redb for the store.")).unwrap();
        assert_eq!(s2.detect_supersessions().unwrap(), 0, "no 'instead of' cue → never guessed");
    }

    #[test]
    fn checkpoint_then_reopen_from_redb() {
        let dir = tempfile::tempdir().unwrap();
        let count;
        {
            let mut store = Store::open(dir.path()).unwrap();
            store.ingest_session(&demo_session()).unwrap();
            store.save().unwrap(); // checkpoint → redb, WAL truncated
            count = store.graph.node_count();
            assert!(count >= 5);
            // WAL is empty after checkpoint
            assert_eq!(std::fs::metadata(dir.path().join("wal.log")).unwrap().len(), 0);
        }
        let reopened = Store::open(dir.path()).unwrap();
        assert_eq!(reopened.graph.node_count(), count, "loads from redb");
        assert!(!reopened.index.is_empty());
    }

    #[test]
    fn wal_recovers_ingest_without_checkpoint() {
        // Simulates a crash: data is ingested (WAL fsynced) but save() is never called.
        let dir = tempfile::tempdir().unwrap();
        let count;
        {
            let mut store = Store::open(dir.path()).unwrap();
            store.ingest_session(&demo_session()).unwrap();
            count = store.graph.node_count();
            assert!(std::fs::metadata(dir.path().join("wal.log")).unwrap().len() > 0);
            // no save() — drop as if the process died
        }
        let recovered = Store::open(dir.path()).unwrap();
        assert_eq!(recovered.graph.node_count(), count, "WAL replay recovers everything");
        let hits = recovered
            .index
            .search(&recovered.embed_query("durable store redb"), 3);
        assert!(!hits.is_empty(), "embeddings recovered too");
    }

    #[test]
    fn a_log_whose_write_failed_takes_nothing_more_until_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let mut wal = Wal::open(&dir.path().join("wal.log"), None, 0, 0).unwrap();
        let rec = WalRecord::Forget(7);
        wal.append_batch(std::slice::from_ref(&rec)).unwrap();
        wal.broken = Some("an append failed: disk full".into());
        let err = wal.append_batch(std::slice::from_ref(&rec)).unwrap_err();
        assert!(err.to_string().contains("until the store is reopened"), "{err}");
        assert_eq!(Wal::replay(&dir.path().join("wal.log")).unwrap().records.len(), 1);
    }

    #[test]
    fn torn_wal_tail_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut store = Store::open(dir.path()).unwrap();
            store.ingest_session(&demo_session()).unwrap();
        }
        // append a garbage partial frame (a crash mid-append) to the WAL
        {
            use std::io::Write;
            let mut f = OpenOptions::new().append(true).open(dir.path().join("wal.log")).unwrap();
            f.write_all(&999u32.to_le_bytes()).unwrap(); // claims 999 bytes that aren't there
            f.write_all(&0u32.to_le_bytes()).unwrap();
            f.write_all(b"partial").unwrap();
        }
        // open still succeeds; the intact records are recovered, the torn tail dropped.
        let note = {
            let mut store = Store::open(dir.path()).unwrap();
            assert!(store.graph.node_count() >= 5);
            // A record written after that recovery, and only to the WAL (no checkpoint)...
            store.add_note(None, "written after a torn tail").unwrap()
        };
        // ...survives the next open: the tail was cut off, not appended after.
        let store = Store::open(dir.path()).unwrap();
        assert!(
            store.graph.get(note).is_some(),
            "a record appended after a torn tail was lost on the next replay"
        );
    }
}
