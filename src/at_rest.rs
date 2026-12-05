//! A store kept **encrypted at rest**: the seam an embedder plugs a cipher into.
//!
//! The engine ships no cipher of its own here. It owns where the bytes go: `graph.redb` and the
//! write-ahead log. [`Store::open_at_rest`](crate::store::Store::open_at_rest) hands both to an
//! [`AtRest`] implementation:
//!
//! - **`graph.redb`** goes through [`AtRest::graph_backend`], a [`redb::StorageBackend`] the
//!   implementation builds around the open file. redb reads and writes pages through it, so every
//!   byte the database puts on disk passes through the cipher.
//! - **Each WAL record** is sealed with [`AtRest::seal_record`] before it is framed, and opened
//!   with [`AtRest::open_record`] on replay. The frame's length and CRC are over the sealed bytes,
//!   so a torn tail is still found by the CRC, and a frame whose CRC holds but which does not open
//!   is an error: that is the wrong key, or tampering, never a crash.
//! - **Each record is bound to its [`RecordPlace`]**: the log's generation and the record's index
//!   in it. The generation lives in `graph.redb` (sealed with it) and moves on with every
//!   checkpoint, in the same commit, so a record moved, copied, duplicated, dropped from the
//!   middle, or carried over from an older log does not open where it is found. The one log of
//!   another generation a replay accepts is the previous one, alone (no record of the current one
//!   with it): a crash between a checkpoint's commit and the log's truncation leaves exactly that.
//!   Its records are already in the database, so it is emptied, not applied for what it says; a
//!   copy of it with its tail cut off is accepted the same way, and loses nothing. **Not detected:** the newest records cut off the end of the current log,
//!   which is what a crash before they were written leaves too.
//!
//! A store opened this way is read-write only. A read-only snapshot, a daemon, `lore ask` and
//! the rest of the CLI open `graph.redb` directly and cannot read it. An implementation starts
//! the file with [`MAGIC`], so a plain open can say why, instead of reporting a corrupt database.

use std::fmt::Debug;

/// The redb an implementation builds its [`redb::StorageBackend`] against: the engine's own, so
/// the two cannot disagree on its version.
pub use redb;

/// The first bytes of a `graph.redb` kept encrypted at rest. An [`AtRest::graph_backend`]
/// implementation writes them at offset 0 of the file, ahead of anything else.
pub const MAGIC: &[u8; 8] = b"LOREAR\x00\x01";

/// Where a WAL record sits: the log's generation (one per checkpoint) and the record's index in
/// that log, from 0. An implementation binds a record to it, so the record opens only there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordPlace {
    pub generation: u64,
    pub index: u64,
}

/// A cipher for a store kept encrypted at rest. See the [module docs](self).
pub trait AtRest: Send + Sync + Debug + 'static {
    /// The storage `graph.redb` is kept in, around `file`: opened read and write, created if it did
    /// not exist, empty when it was just created.
    fn graph_backend(&self, file: std::fs::File) -> std::io::Result<Box<dyn redb::StorageBackend>>;

    /// Seal one write-ahead-log record, bound to `place`.
    fn seal_record(&self, place: RecordPlace, plain: &[u8]) -> std::io::Result<Vec<u8>>;

    /// Open one record [`AtRest::seal_record`] sealed at `place`. An error, not a partial result,
    /// for a record that does not open, or that was sealed for another place.
    fn open_record(&self, place: RecordPlace, sealed: &[u8]) -> std::io::Result<Vec<u8>>;
}

/// Whether the file at `path` starts with [`MAGIC`].
pub fn is_sealed(path: &std::path::Path) -> bool {
    use std::io::Read as _;
    let mut head = [0u8; 8];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok_and(|()| &head == MAGIC)
}

/// A boxed backend as a backend: `redb::Builder::create_with_backend` takes `impl StorageBackend`.
#[derive(Debug)]
pub(crate) struct Boxed(pub(crate) Box<dyn redb::StorageBackend>);

impl redb::StorageBackend for Boxed {
    fn len(&self) -> std::io::Result<u64> {
        self.0.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> std::io::Result<()> {
        self.0.read(offset, out)
    }
    fn set_len(&self, len: u64) -> std::io::Result<()> {
        self.0.set_len(len)
    }
    fn sync_data(&self) -> std::io::Result<()> {
        self.0.sync_data()
    }
    fn write(&self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        self.0.write(offset, data)
    }
    fn close(&self) -> std::io::Result<()> {
        self.0.close()
    }
}
