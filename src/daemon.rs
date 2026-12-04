//! **The local daemon** — one process owns the data dir; `ask` and friends are thin clients.
//!
//! `docs/OPTIMIZATION-BACKLOG.md` I2(b). Worth reading that entry first, because what this is *for*
//! changed after I2 landed by another route: the snapshot-drop in `Store::open_read_only` already
//! fixed frozen memory, so this is **not** the fix for that. What it adds is the thing the backlog
//! says to design rather than rush:
//!
//! > *"Design the authorization story before writing it, not after. … Loopback is not an
//! > authorization boundary: any local process, including a browser page via DNS rebinding, can
//! > reach it. Specify the transport (prefer a Unix socket / named pipe with owner-only mode over a
//! > TCP port), whether non-loopback binds require an explicit opt-in, and per-tool authz so read
//! > tools and mutating tools are not the same grant."*
//!
//! So, in order:
//!
//! ## 1. The transport is a boundary, not a convenience
//!
//! A Unix socket at `<data-dir>/lore.sock`, created with mode `0600`. That is an *actual*
//! authorization boundary — the kernel enforces it, and it is the same check that already protects
//! the redb file sitting beside it. A TCP port on loopback is not: every process on the box can
//! connect, and a web page can be made to as well.
//!
//! It also makes the air-gap claim structural rather than promised. A `AF_UNIX` socket has no
//! address the network can route to, so a deployment running this daemon opens **nothing** — which
//! is a stronger statement than a firewall rule, and one a test can check.
//!
//! ## 2. Read and mutate are different grants
//!
//! Every [`Request`] declares the [`Capability`] it needs, and the daemon is started with the set it
//! will honour. The default is [`Capability::Read`] alone: a daemon that can serve recall to a swarm
//! of agents cannot be talked into re-indexing or writing a note unless someone said so at startup.
//!
//! This is deliberately *coarse* and local. It is not role-based access control, it has no users,
//! and it should not pretend to — the unit of trust here is "who can open this file". Per-user
//! authorization belongs to a layer above, and this seam is where such a layer plugs in rather than
//! something it has to replace.
//!
//! ## 3. What it does not do
//!
//! **It does not remove the writer's exclusive lock.** A daemon started with `Capability::Write`
//! holds the redb lock for its life, so `lore index` against the same data dir will still be refused
//! while it runs — exactly as the backlog says. A read-only daemon holds no lock at all, because the
//! snapshot path drops it, so that configuration composes with an external writer. Those are the two
//! honest deployments and the docs say so rather than implying a third.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Wire protocol version. A client and daemon that disagree refuse rather than guess.
pub const PROTOCOL: u32 = 1;

/// The socket's filename inside the data dir.
pub const SOCKET_NAME: &str = "lore.sock";

/// Owner-only. The whole authorization model in one constant.
#[cfg(unix)]
pub const SOCKET_MODE: u32 = 0o600;

/// What a request is allowed to do.
///
/// Two, not one, and not five. The distinction that matters is whether the call can change the
/// graph; finer grades would imply a user model this layer does not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Reads the graph and nothing else.
    Read,
    /// Changes it — a note, an ingest, a forget.
    Write,
}

/// The socket path for a data dir.
pub fn socket_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SOCKET_NAME)
}

/// A request from a client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Liveness and what the daemon will allow — so a client can fail early and legibly rather than
    /// discovering a missing grant halfway through a session.
    Status,
    /// Recall.
    Ask { query: String, k: usize },
    /// Append a hand-written note.
    Note { topic: Option<String>, text: String },
}

impl Request {
    /// The capability this request needs.
    ///
    /// A method on the request rather than a table somewhere else, so adding a variant that forgets
    /// to declare itself does not compile.
    pub fn capability(&self) -> Capability {
        match self {
            Request::Status | Request::Ask { .. } => Capability::Read,
            Request::Note { .. } => Capability::Write,
        }
    }
}

/// What the daemon answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Response {
    Status {
        protocol: u32,
        lore_version: String,
        nodes: usize,
        /// The capabilities this daemon honours.
        grants: Vec<Capability>,
        /// Whether it holds the redb write lock — i.e. whether `lore index` can run alongside it.
        holds_write_lock: bool,
    },
    /// A `crate::ask::RecallResult` as JSON.
    ///
    /// JSON rather than the typed struct because `Evidence::why` is a `&'static str` — a deliberate
    /// choice in the scoring path, where the value is always one of four literals and allocating a
    /// `String` per result would be waste. Making the type deserializable to give this response a
    /// nicer signature would mean paying that cost on every recall, including the local ones that
    /// never touch a socket. The client re-parses what it needs; `lore ask --json` passes it
    /// straight through, which is what it did before there was a daemon.
    Ask(serde_json::Value),
    Noted {
        id: String,
    },
    /// Refused. `needed` is set when the refusal was a missing grant, so a client can say something
    /// useful instead of "error".
    Refused {
        why: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        needed: Option<Capability>,
    },
}

/// A daemon's configuration.
pub struct Config {
    pub data_dir: PathBuf,
    /// Capabilities this daemon honours. `Read` alone by default.
    pub grants: Vec<Capability>,
}

impl Config {
    pub fn read_only(data_dir: impl Into<PathBuf>) -> Self {
        Config { data_dir: data_dir.into(), grants: vec![Capability::Read] }
    }

    pub fn writable(data_dir: impl Into<PathBuf>) -> Self {
        Config { data_dir: data_dir.into(), grants: vec![Capability::Read, Capability::Write] }
    }

    fn allows(&self, c: Capability) -> bool {
        self.grants.contains(&c)
    }
}

/// Handle one request against a store. Pure, so the protocol can be tested without a socket.
///
/// Refuses before it touches the store: a request the daemon does not honour must not reach the
/// graph at all, so a missing grant cannot be a partially-applied one.
pub fn handle(
    cfg: &Config,
    store: &mut crate::store::Store,
    req: Request,
) -> Response {
    let needed = req.capability();
    if !cfg.allows(needed) {
        return Response::Refused {
            why: format!("this daemon was started without the {needed:?} grant"),
            needed: Some(needed),
        };
    }
    match req {
        Request::Status => Response::Status {
            protocol: PROTOCOL,
            lore_version: env!("CARGO_PKG_VERSION").to_string(),
            nodes: store.graph.node_count(),
            grants: cfg.grants.clone(),
            holds_write_lock: cfg.allows(Capability::Write),
        },
        Request::Ask { query, k } => {
            // A read-only daemon's snapshot can go stale under an external writer; catching it up
            // here is what makes a thin client see fresh memory without holding a lock of its own.
            if !cfg.allows(Capability::Write) && store.snapshot_is_stale() {
                if let Err(e) = store.reload() {
                    return Response::Refused { why: format!("could not refresh: {e}"), needed: None };
                }
            }
            match serde_json::to_value(crate::ask::recall(store, &query, k)) {
                Ok(v) => Response::Ask(v),
                Err(e) => Response::Refused { why: format!("could not encode: {e}"), needed: None },
            }
        }
        Request::Note { topic, text } => match store.add_note(topic.as_deref(), &text) {
            Ok(id) => match store.save() {
                Ok(()) => Response::Noted { id: id.to_string() },
                Err(e) => Response::Refused { why: format!("note written but not saved: {e}"), needed: None },
            },
            Err(e) => Response::Refused { why: e.to_string(), needed: None },
        },
    }
}

/// The process umask, lowered for the length of a scope and restored on the way out.
///
/// `umask` is process-wide, so this is deliberately narrow: it wraps one `bind` call and nothing
/// else. A daemon does not create other files while it holds this, and the guard restores the old
/// mask even if `bind` fails.
#[cfg(unix)]
struct Umask(libc::mode_t);

#[cfg(unix)]
impl Umask {
    fn restricting(bits: u32) -> Self {
        // SAFETY: `umask` cannot fail and returns the previous mask. It touches only this process.
        Umask(unsafe { libc::umask(bits as libc::mode_t) })
    }
}

#[cfg(unix)]
impl Drop for Umask {
    fn drop(&mut self) {
        // SAFETY: restoring the mask this guard replaced; same contract as above.
        unsafe { libc::umask(self.0) };
    }
}

/// An exclusive advisory lock over "who is claiming this data dir's socket right now".
///
/// A lock file rather than the socket itself, because the race being closed is precisely the one
/// where the socket is unlinked and recreated: a lock on a path that gets removed is no lock. The
/// file is created once and left in place; holding it is what matters, not its contents.
#[cfg(unix)]
struct StartupLock(std::fs::File);

#[cfg(unix)]
impl StartupLock {
    fn acquire(data_dir: &Path) -> anyhow::Result<Self> {
        use std::os::unix::io::AsRawFd;
        let path = data_dir.join(format!("{SOCKET_NAME}.lock"));
        let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
        // SAFETY: a valid fd for a file this scope owns. `LOCK_EX` blocks until the lock is free;
        // the holder only keeps it across bind, so any wait is brief.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            let e = std::io::Error::last_os_error();
            anyhow::bail!("locking {}: {e}", path.display());
        }
        Ok(StartupLock(file))
    }
}

#[cfg(unix)]
impl Drop for StartupLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        // SAFETY: same fd, still open for the length of this guard.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Serve until the listener is closed.
///
/// **A thread per connection, with the store behind a mutex.** The first cut handled connections
/// serially, reasoning that requests share one mutable store and would serialize anyway. That
/// conflated two things: serializing *requests* is correct and intended, serializing *connections*
/// is not — one client holding an idle connection blocked every other client, which for "one warm
/// graph serving every client on the box" is the exact failure the daemon exists to prevent. A
/// swarm of agents would have deadlocked after the first one connected.
///
/// So connections are concurrent and requests still queue on the mutex, which is the property that
/// was wanted. `a_second_client_is_not_blocked_by_an_idle_first_one` holds it.
#[cfg(unix)]
pub fn serve(cfg: Config) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    std::fs::create_dir_all(&cfg.data_dir)?;
    let path = socket_path(&cfg.data_dir);

    // Claiming the socket path is three steps — is anything listening, remove what is not, bind — and
    // against a second daemon starting at the same instant they have to be one step. Without the
    // lock both can find the socket dead, and the loser then removes the winner's *live* socket and
    // binds its own: two daemons, only one of them reachable, and a write-mode loser that goes on to
    // die on redb's exclusive lock leaves its own socket behind as the stale one.
    //
    // The lock's scope is this block and no more. Held for the daemon's life instead, a second daemon
    // blocks on it indefinitely rather than reporting that the first one is already listening — which
    // is what the first cut of this did, and what `two_daemons_racing_a_stale_socket_leave_one`
    // caught. The socket, once bound, is its own mutual exclusion.
    let listener = {
        let _claim = StartupLock::acquire(&cfg.data_dir)?;

        if path.exists() {
            if std::os::unix::net::UnixStream::connect(&path).is_ok() {
                anyhow::bail!("a daemon is already listening on {}", path.display());
            }
            std::fs::remove_file(&path)?;
        }

        // The socket is created owner-only, not chmod-ed to owner-only a moment later. This whole
        // daemon's authorization model is that one permission bit, and under a permissive umask the
        // window between `bind` and a `set_permissions` call is a window in which another account can
        // connect — and keep the accepted connection after the mode changes. `umask` is the only way
        // to ask the kernel for the right mode at creation.
        let _mask = Umask::restricting(!SOCKET_MODE & 0o777);
        UnixListener::bind(&path)?
    };
    // Belt and braces: assert the mode rather than trust it, for a platform that ignores umask on a
    // socket. On Linux this is already true and the call changes nothing.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(SOCKET_MODE))?;

    let store = if cfg.allows(Capability::Write) {
        crate::store::Store::open(&cfg.data_dir)?
    } else {
        crate::store::Store::open_read_only(&cfg.data_dir)?
    };
    let state = std::sync::Arc::new((cfg, std::sync::Mutex::new(store)));

    tracing::info!(
        "loregraph daemon on {} (grants: {:?})",
        path.display(),
        state.0.grants
    );

    for conn in listener.incoming() {
        let conn = match conn {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!("accept failed: {e}");
                continue;
            }
        };
        let state = std::sync::Arc::clone(&state);
        // Detached: a client that goes away takes its thread with it, and nothing joins here
        // because the accept loop must not wait on a connection it has handed off.
        std::thread::spawn(move || serve_conn(&state, conn));
    }
    Ok(())
}

/// One connection's request loop. Requests queue on the store's mutex; connections do not queue on
/// each other.
#[cfg(unix)]
fn serve_conn(
    state: &(Config, std::sync::Mutex<crate::store::Store>),
    mut conn: std::os::unix::net::UnixStream,
) {
    let Ok(peer) = conn.try_clone() else { return };
    for line in BufReader::new(peer).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(&line) {
            Ok(req) => {
                // A panic while holding the store would poison the mutex and take the whole daemon
                // down with it for every other client. Answer, rather than die.
                match state.1.lock() {
                    Ok(mut store) => handle(&state.0, &mut store, req),
                    Err(_) => Response::Refused {
                        why: "the daemon's store is poisoned; restart it".into(),
                        needed: None,
                    },
                }
            }
            Err(e) => Response::Refused { why: format!("bad request: {e}"), needed: None },
        };
        let mut out = serde_json::to_vec(&resp).unwrap_or_default();
        out.push(b'\n');
        if conn.write_all(&out).is_err() {
            break;
        }
    }
}

/// A client connection to a running daemon.
#[cfg(unix)]
pub struct Client {
    stream: std::os::unix::net::UnixStream,
}

#[cfg(unix)]
impl Client {
    /// Connect to the daemon for `data_dir`, or `None` if there is not one running.
    ///
    /// `None` rather than an error, because the caller's right move is to open the store directly —
    /// a daemon is an optimisation, never a requirement. A stale socket file left by a killed
    /// daemon also lands here, since connecting to it fails.
    pub fn connect(data_dir: &Path) -> Option<Client> {
        std::os::unix::net::UnixStream::connect(socket_path(data_dir))
            .ok()
            .map(|stream| Client { stream })
    }

    /// Send one request and read the answer.
    pub fn send(&mut self, req: &Request) -> anyhow::Result<Response> {
        let mut line = serde_json::to_vec(req)?;
        line.push(b'\n');
        self.stream.write_all(&line)?;
        self.stream.flush()?;

        let mut reader = BufReader::new(self.stream.try_clone()?);
        let mut buf = String::new();
        if reader.read_line(&mut buf)? == 0 {
            anyhow::bail!("the daemon closed the connection without answering");
        }
        Ok(serde_json::from_str(&buf)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_request_declares_a_capability_and_only_notes_mutate() {
        // The exhaustive match is the point: a new request variant will not compile until someone
        // decides whether it changes the graph.
        for (req, want) in [
            (Request::Status, Capability::Read),
            (Request::Ask { query: "q".into(), k: 1 }, Capability::Read),
            (Request::Note { topic: None, text: "t".into() }, Capability::Write),
        ] {
            assert_eq!(req.capability(), want, "{req:?}");
        }
    }

    #[test]
    fn a_read_only_daemon_refuses_a_write_before_touching_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::store::Store::open(dir.path()).unwrap();
        let cfg = Config::read_only(dir.path());

        let before = store.graph.node_count();
        let resp = handle(&cfg, &mut store, Request::Note { topic: None, text: "secret".into() });
        match resp {
            Response::Refused { needed: Some(Capability::Write), .. } => {}
            other => panic!("a read-only daemon must refuse a note: {other:?}"),
        }
        assert_eq!(store.graph.node_count(), before, "the refused write still reached the graph");
    }

    #[test]
    fn a_writable_daemon_accepts_a_note_and_a_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::store::Store::open(dir.path()).unwrap();
        let cfg = Config::writable(dir.path());

        match handle(&cfg, &mut store, Request::Note { topic: Some("ops".into()), text: "the rota".into() }) {
            Response::Noted { id } => assert!(!id.is_empty()),
            other => panic!("{other:?}"),
        }
        match handle(&cfg, &mut store, Request::Ask { query: "rota".into(), k: 5 }) {
            Response::Ask(v) => assert!(
                !v["results"].as_array().expect("results is an array").is_empty(),
                "the note should be recallable"
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn status_reports_the_grants_and_whether_it_holds_the_write_lock() {
        // An operator has to be able to tell, without reading the source, whether `lore index` can
        // run alongside this daemon. That is the whole difference between the two deployments.
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::store::Store::open(dir.path()).unwrap();

        match handle(&Config::read_only(dir.path()), &mut store, Request::Status) {
            Response::Status { grants, holds_write_lock, protocol, .. } => {
                assert_eq!(grants, vec![Capability::Read]);
                assert!(!holds_write_lock, "a read-only daemon must not claim the lock");
                assert_eq!(protocol, PROTOCOL);
            }
            other => panic!("{other:?}"),
        }
        match handle(&Config::writable(dir.path()), &mut store, Request::Status) {
            Response::Status { holds_write_lock, .. } => assert!(holds_write_lock),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_wire_format_round_trips() {
        for req in [
            Request::Status,
            Request::Ask { query: "why redb".into(), k: 3 },
            Request::Note { topic: Some("ops".into()), text: "x".into() },
        ] {
            let line = serde_json::to_string(&req).unwrap();
            assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), req, "{line}");
            // Line-delimited: a request must never contain a newline of its own.
            assert!(!line.contains('\n'), "{line}");
        }
    }
}
