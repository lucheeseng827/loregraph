//! **The daemon's authorization boundary, end to end** (`OPTIMIZATION-BACKLOG` I2(b)).
//!
//! The backlog entry is unusually specific about what to get right, so these test that rather than
//! the happy path:
//!
//! > *"Loopback is not an authorization boundary: any local process, including a browser page via
//! > DNS rebinding, can reach it. Specify the transport (prefer a Unix socket / named pipe with
//! > owner-only mode over a TCP port), whether non-loopback binds require an explicit opt-in, and
//! > per-tool authz so read tools and mutating tools are not the same grant."*
//!
//! Three claims, three sections.

#![cfg(unix)]

use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

use lore::daemon::{socket_path, Capability, Client, Request, Response, SOCKET_MODE};
use lore::store::Store;

const LORE: &str = env!("CARGO_BIN_EXE_lore");

/// Start a daemon and wait for its socket to accept a connection.
///
/// Polls rather than sleeping a fixed time: a fixed sleep is either flaky on a loaded machine or
/// slow on an idle one, and this test suite runs in parallel with others.
///
/// **Panics instead of returning `None`.** It used to hand back an `Option`, and every caller
/// treated `None` as "skip this environment" — so a daemon that could not start at all made the
/// entire boundary suite pass, green, having asserted nothing about the boundary. For a suite whose
/// whole job is to hold an authorization claim, a silent skip is the one outcome worse than a
/// failure. The timeout path also dropped a live `Child`, and `Child`'s `Drop` does not kill: a
/// leaked daemon then held the data dir for the rest of the run.
fn start_daemon(data_dir: &Path, allow_write: bool) -> (Child, PathBuf) {
    let mut cmd = Command::new(LORE);
    cmd.arg("daemon").arg("--data-dir").arg(data_dir);
    if allow_write {
        cmd.arg("--allow-write");
    }
    let mut child = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("spawning {LORE} daemon: {e}"));

    let sock = socket_path(data_dir);
    for _ in 0..200 {
        if Client::connect(data_dir).is_some() {
            return (child, sock);
        }
        // A daemon that exited says why it exited; waiting for the full five seconds to report
        // "timed out" would bury it.
        if let Ok(Some(status)) = child.try_wait() {
            panic!("the daemon exited before it listened ({status}) — socket {}", sock.display());
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("the daemon did not listen on {} within 5s", sock.display());
}

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn seeded(dir: &Path) {
    let mut store = Store::open(dir).unwrap();
    store.add_note(Some("ops"), "the unseal phrase lives in the vault").unwrap();
    store.save().unwrap();
}

// --- 1. the transport is owner-only -------------------------------------------

#[test]
fn the_socket_is_owner_only() {
    // The entire authorization model of this daemon is this one permission bit. A socket created
    // under a permissive umask would be readable by every account on the box, and nothing else in
    // the design would notice.
    let dir = tempfile::tempdir().unwrap();
    seeded(dir.path());
    let (child, sock) = start_daemon(dir.path(), false);
    let _guard = Daemon(child);

    let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, SOCKET_MODE, "socket mode is {mode:o}, expected {SOCKET_MODE:o}");
}

#[test]
fn the_socket_is_owner_only_from_the_instant_it_exists() {
    // The mode at creation, not the mode once we get round to it. `bind` followed by a
    // `set_permissions` leaves a window in which the socket carries the process umask, and under a
    // permissive one another account can connect during that window and *keep* the accepted
    // connection after the mode changes. Checking the final mode, as the test above does, cannot see
    // this: the final mode is 0600 either way.
    //
    // So: start the daemon under umask 000 and read the mode the first instant the socket is there.
    // With `bind` under a restricting umask this is 0600 every time; without it, this observes 0777.
    let dir = tempfile::tempdir().unwrap();
    seeded(dir.path());
    let sock = socket_path(dir.path());

    let mut cmd = Command::new(LORE);
    cmd.arg("daemon").arg("--data-dir").arg(dir.path()).stdout(Stdio::null()).stderr(Stdio::null());
    // The umask is set in the child only — it is process-wide state, and these tests share a process
    // with the rest of the suite.
    unsafe {
        cmd.pre_exec(|| {
            libc::umask(0o000);
            Ok(())
        })
    };
    let child = cmd.spawn().unwrap_or_else(|e| panic!("spawning {LORE} daemon: {e}"));
    let _guard = Daemon(child);

    // Spin rather than sleep: the window being tested is microseconds wide.
    let mut first = None;
    for _ in 0..2_000_000 {
        if let Ok(md) = std::fs::metadata(&sock) {
            first = Some(md.permissions().mode() & 0o777);
            break;
        }
    }
    let mode = first.expect("the daemon never created its socket");
    assert_eq!(
        mode, SOCKET_MODE,
        "the socket existed as {mode:o} before it became {SOCKET_MODE:o} — anything that connected \
         in that window keeps its connection"
    );
}

#[test]
fn a_second_daemon_is_told_the_first_one_is_listening() {
    // Not "eventually starts", not "blocks": *refused, with a reason*. The startup lock that makes
    // claiming the socket atomic has to be released the moment the claim is done — held for the
    // daemon's life, as the first cut of it was, this second process waits on the lock forever and a
    // human reads that as a hang.
    let dir = tempfile::tempdir().unwrap();
    seeded(dir.path());
    let (child, _) = start_daemon(dir.path(), false);
    let _guard = Daemon(child);

    // Bounded rather than a blocking `output()`: the regression is a *hang*, and a test that hangs
    // costs a CI job its whole timeout and reports nothing. Ten seconds is far past a refusal.
    let mut second = Command::new(LORE)
        .arg("daemon")
        .arg("--data-dir")
        .arg(dir.path())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawning a second daemon");

    let mut settled = None;
    for _ in 0..400 {
        if let Ok(Some(status)) = second.try_wait() {
            settled = Some(status);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let Some(status) = settled else {
        let _ = second.kill();
        let _ = second.wait();
        panic!(
            "the second daemon neither refused nor exited in 10s — is the startup lock still held \
             for the first daemon's life?"
        );
    };
    assert!(!status.success(), "a second daemon must refuse, not join in");

    let mut stderr = String::new();
    use std::io::Read;
    if let Some(mut pipe) = second.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    assert!(
        stderr.contains("already listening"),
        "the refusal must say why rather than just failing: {stderr}"
    );
}

#[test]
fn two_daemons_racing_a_stale_socket_leave_one() {
    // The race the lock closes: both find the stale socket dead, and the loser removes the *winner's*
    // live socket and binds its own. That leaves two daemons with only one of them reachable — and in
    // write mode the loser then dies on redb's lock, leaving its own socket as the new stale one.
    //
    // Probabilistic by nature: unlocked, this reproduced in roughly 1 round in 30. The invariant is
    // checked rather than the interleaving forced, so a regression shows up across runs rather than
    // on the first one. `a_second_daemon_is_told_the_first_one_is_listening` is the deterministic
    // half of the same property.
    for round in 0..12 {
        let dir = tempfile::tempdir().unwrap();
        seeded(dir.path());
        let sock = socket_path(dir.path());

        // A real socket with nothing listening on it — what a killed daemon leaves behind.
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());

        let spawn = || {
            Command::new(LORE)
                .arg("daemon")
                .arg("--data-dir")
                .arg(dir.path())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawning a daemon")
        };
        let mut racers = [spawn(), spawn()];

        // Wait for the outcome to settle rather than sampling once: the loser needs a moment to
        // print its refusal and exit, and "still running" read too early is not the race.
        let mut answered = false;
        let mut alive = 2;
        for _ in 0..200 {
            answered = Client::connect(dir.path()).is_some();
            alive = 0;
            for r in &mut racers {
                if matches!(r.try_wait(), Ok(None)) {
                    alive += 1;
                }
            }
            if answered && alive == 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        for r in &mut racers {
            let _ = r.kill();
            let _ = r.wait();
        }

        assert!(answered, "round {round}: neither daemon ended up reachable");
        assert_eq!(alive, 1, "round {round}: {alive} daemons survived — only one can own the socket");
    }
}

/// The inodes of every socket `pid` holds open. `None` where there is no `/proc` to read.
fn open_socket_inodes(pid: u32) -> Option<HashSet<String>> {
    let entries = std::fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    Some(
        entries
            .flatten()
            .filter_map(|e| std::fs::read_link(e.path()).ok())
            .filter_map(|target| {
                let t = target.to_string_lossy();
                Some(t.strip_prefix("socket:[")?.strip_suffix(']')?.to_string())
            })
            .collect(),
    )
}

/// What reading one `/proc/net` table produced.
///
/// Three outcomes rather than two, because the difference decides this test's verdict. A table that
/// does not exist has genuinely nothing in it — the address family is not configured in this kernel
/// or namespace, so no socket can be in it. A table that exists and refused us is "could not check".
/// Folding the second into an empty set lets a socket in that family pass unnoticed, and folding the
/// first into a refusal skips the test on any host without IPv6, which is this one.
enum Table {
    Inodes(HashSet<String>),
    /// ENOENT — that family is not configured here.
    Absent,
    /// It is there and we were not allowed to read it.
    Unreadable(std::io::Error),
}

impl Table {
    /// For an assertion message that names what came back.
    fn describe(&self) -> String {
        match self {
            Table::Inodes(set) => format!("Inodes({} rows)", set.len()),
            Table::Absent => "Absent".into(),
            Table::Unreadable(e) => format!("Unreadable({e})"),
        }
    }
}

/// The inode column of one `/proc/net` table.
fn table_inodes(name: &str, column: usize) -> Table {
    table_at(Path::new(&format!("/proc/net/{name}")), column)
}

/// The inode column of one table read from `path`.
///
/// Column-indexed rather than substring-matched: inode 2362 is a substring of a line holding 23620,
/// and a check that can match the wrong row is not a check.
///
/// Takes a path rather than a `/proc/net` name so that all three outcomes can be exercised against
/// real files — see `the_table_reader_tells_absent_from_unreadable`.
fn table_at(path: &Path, column: usize) -> Table {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Table::Absent,
        Err(e) => return Table::Unreadable(e),
    };
    Table::Inodes(
        text.lines()
            .skip(1) // header
            .filter_map(|l| l.split_whitespace().nth(column))
            .map(str::to_string)
            .collect(),
    )
}

#[test]
fn the_table_reader_tells_absent_from_unreadable() {
    // The distinction the verdict rests on. Treating "refused" as an empty table lets a socket in
    // that family pass unnoticed; treating "not there" as a refusal skips the whole test on any host
    // without IPv6, which is most containers — including the one this runs in.
    let dir = tempfile::tempdir().unwrap();

    let table = dir.path().join("tcpish");
    std::fs::write(&table, "  sl  local_address rem_address st … inode
 a b c d e f g h i 4242 j
")
        .unwrap();
    match table_at(&table, 9) {
        Table::Inodes(set) => assert!(set.contains("4242"), "wrong column: {set:?}"),
        other => panic!("a readable table must parse, got {}", other.describe()),
    }

    match table_at(&dir.path().join("no-such-table"), 9) {
        Table::Absent => {}
        other => panic!("a missing table is Absent, got {}", other.describe()),
    }

    // A directory read as a file is EISDIR — present, and not readable as a table. Stands in for the
    // EACCES case, which cannot be produced here because the tests run as root.
    match table_at(dir.path(), 9) {
        Table::Unreadable(_) => {}
        other => panic!("an unreadable path is Unreadable, got {}", other.describe()),
    }
}

/// Every socket inode on this host that something on a network could reach.
///
/// `None` is "we could not check", which must never be mistaken for "nothing was reachable" — the
/// caller skips rather than passing. Any table that exists but refuses us produces that. A table that
/// is absent contributes nothing, because nothing can be in a family the kernel is not carrying.
///
/// `/proc/net/tcp` is required rather than merely preferred: a TCP listener is the failure this test
/// exists to catch, so without that table there is no verdict to give.
fn routable_inodes() -> Option<HashSet<String>> {
    let mut all = match table_inodes("tcp", 9) {
        Table::Inodes(set) => set,
        Table::Absent => {
            eprintln!("/proc/net/tcp does not exist — nothing here can see a TCP listener");
            return None;
        }
        Table::Unreadable(e) => {
            eprintln!("/proc/net/tcp exists and could not be read: {e}");
            return None;
        }
    };
    for (name, column) in [("udp", 9), ("tcp6", 9), ("udp6", 9), ("packet", 8)] {
        match table_inodes(name, column) {
            Table::Inodes(set) => all.extend(set),
            Table::Absent => {}
            Table::Unreadable(e) => {
                eprintln!("/proc/net/{name} exists and could not be read: {e}");
                return None;
            }
        }
    }
    Some(all)
}

#[test]
fn the_daemon_opens_no_network_socket() {
    // The air-gap claim, made structural rather than promised: an AF_UNIX socket has no address the
    // network can route to. Checked against the process's own open sockets rather than by trusting
    // the code — if a TCP listener ever appears here, this is where it shows up.
    let dir = tempfile::tempdir().unwrap();
    seeded(dir.path());
    let (child, _) = start_daemon(dir.path(), false);
    let pid = child.id();
    let _guard = Daemon(child);

    let Some(held) = open_socket_inodes(pid) else {
        eprintln!("skipping: no /proc on this platform");
        return;
    };

    // Asked by elimination — "every socket the daemon holds is in the unix table" — this races the
    // daemon's own accepted connections: a client that disconnects between reading the fds and
    // reading the table leaves an inode in neither table, which reads as a network socket. So ask
    // what the claim actually says. A socket that has since closed is trivially in none of these.
    let Some(routable) = routable_inodes() else {
        eprintln!("skipping: /proc/net is not readable in this environment");
        return;
    };
    let reachable: Vec<_> = held.intersection(&routable).cloned().collect();
    assert!(
        reachable.is_empty(),
        "the daemon holds socket inode(s) {reachable:?} on a network table — it opened something \
         the network can reach"
    );

    // And prove the assertion above was capable of failing: the listener must be visible to us as a
    // unix socket. Without this, a /proc we cannot read passes having tested nothing.
    let unix = match table_inodes("unix", 6) {
        Table::Inodes(set) => set,
        _ => HashSet::new(),
    };
    assert!(
        held.iter().any(|inode| unix.contains(inode)),
        "none of the daemon's sockets {held:?} is in the unix table — this check cannot see the \
         process's sockets, so its verdict means nothing"
    );
}

// --- 2. read and mutate are different grants ----------------------------------

#[test]
fn a_read_only_daemon_serves_recall_and_refuses_a_write() {
    let dir = tempfile::tempdir().unwrap();
    seeded(dir.path());
    let (child, _) = start_daemon(dir.path(), false);
    let _guard = Daemon(child);

    let mut client = Client::connect(dir.path()).expect("a daemon is listening");
    match client.send(&Request::Ask { query: "unseal phrase".into(), k: 5 }).unwrap() {
        Response::Ask(v) => {
            assert!(!v["results"].as_array().unwrap().is_empty(), "recall returned nothing");
        }
        other => panic!("{other:?}"),
    }

    let mut client = Client::connect(dir.path()).unwrap();
    match client.send(&Request::Note { topic: None, text: "forged".into() }).unwrap() {
        Response::Refused { needed: Some(Capability::Write), .. } => {}
        other => panic!("a read-only daemon must refuse a note over the wire: {other:?}"),
    }

    // And the refusal is real, not cosmetic: nothing was written.
    let store = Store::open_read_only(dir.path()).unwrap();
    assert!(
        !store.graph.nodes.values().any(|n| n.body.contains("forged")),
        "a refused write reached the graph"
    );
}

#[test]
fn status_tells_a_client_what_it_may_do_before_it_tries() {
    let dir = tempfile::tempdir().unwrap();
    seeded(dir.path());
    let (child, _) = start_daemon(dir.path(), false);
    let _guard = Daemon(child);

    let mut client = Client::connect(dir.path()).unwrap();
    match client.send(&Request::Status).unwrap() {
        Response::Status { grants, holds_write_lock, protocol, .. } => {
            assert_eq!(grants, vec![Capability::Read]);
            assert!(!holds_write_lock, "a read-only daemon must not hold the lock");
            assert_eq!(protocol, lore::daemon::PROTOCOL);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_read_only_daemon_leaves_the_write_lock_free_for_an_indexer() {
    // The deployment shape the backlog says is the honest one for a swarm: read-only agents plus a
    // writer that can always get in. If this fails, the two cannot coexist and the daemon is a
    // regression rather than a feature.
    let dir = tempfile::tempdir().unwrap();
    seeded(dir.path());
    let (child, _) = start_daemon(dir.path(), false);
    let _guard = Daemon(child);

    let mut writer = Store::open(dir.path()).expect("the write lock must be free");
    writer.add_note(Some("ops"), "written while the daemon was up").unwrap();
    writer.save().unwrap();
    drop(writer);

    // And a client sees it, because a read-only daemon refreshes a stale snapshot per request.
    let mut client = Client::connect(dir.path()).unwrap();
    match client.send(&Request::Ask { query: "written while the daemon was up".into(), k: 5 }).unwrap() {
        Response::Ask(v) => {
            let hits = v["results"].as_array().unwrap();
            assert!(!hits.is_empty(), "the daemon served a stale snapshot");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_second_client_is_not_blocked_by_an_idle_first_one() {
    // The regression test for a real bug in the first cut of this daemon: connections were handled
    // serially, so one client holding an open-but-idle connection blocked every other client. For
    // "one warm graph serving every client on the box" that is fatal — a swarm of agents would
    // deadlock after the first one connected. Requests still queue on the store's mutex, which is
    // intended; connections must not queue on each other.
    let dir = tempfile::tempdir().unwrap();
    seeded(dir.path());
    let (child, _) = start_daemon(dir.path(), false);
    let _guard = Daemon(child);

    // Connect and deliberately do nothing with it.
    let _idle = Client::connect(dir.path()).expect("first client connects");

    // A second client must still be served. Answered on another thread with a timeout, because the
    // failure mode is a hang and a hanging test tells you nothing about which end hung.
    let dir2 = dir.path().to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let served = Client::connect(&dir2)
            .and_then(|mut c| c.send(&Request::Status).ok())
            .is_some();
        let _ = tx.send(served);
    });

    match rx.recv_timeout(std::time::Duration::from_secs(10)) {
        Ok(true) => {}
        Ok(false) => panic!("the second client connected but was not answered"),
        Err(_) => panic!(
            "the second client was never answered — an idle connection is blocking the daemon"
        ),
    }
}

#[test]
fn lore_ask_uses_the_daemon_when_one_holds_the_write_lock() {
    // The thin-client point. A writable daemon holds redb's exclusive lock, so a direct
    // `open_for_read` would be the thing that fails — asking the daemon is what keeps `lore ask`
    // working at all in that deployment.
    let dir = tempfile::tempdir().unwrap();
    seeded(dir.path());
    let (child, _) = start_daemon(dir.path(), true);
    let _guard = Daemon(child);

    let out = Command::new(LORE)
        .args(["ask", "unseal phrase", "--json", "--data-dir", dir.path().to_str().unwrap()])
        .output()
        .expect("lore should run");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("--json emits JSON");
    assert!(
        !v["results"].as_array().expect("results").is_empty(),
        "the client got nothing back: {v}"
    );
}

#[test]
fn lore_ask_falls_back_when_no_daemon_is_running() {
    // A memory tool that stops working because a helper process is not running would be a worse
    // tool. The daemon is an optimisation, never a requirement.
    let dir = tempfile::tempdir().unwrap();
    seeded(dir.path());
    assert!(Client::connect(dir.path()).is_none(), "no daemon should be running");

    let out = Command::new(LORE)
        .args(["ask", "unseal phrase", "--json", "--data-dir", dir.path().to_str().unwrap()])
        .output()
        .expect("lore should run");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!v["results"].as_array().unwrap().is_empty());
}

#[test]
fn a_stale_socket_does_not_break_the_client_or_the_next_daemon() {
    // A killed daemon leaves its socket file behind. Neither a client nor a fresh daemon may be
    // stopped by it — the first must fall back, the second must take the address over.
    let dir = tempfile::tempdir().unwrap();
    seeded(dir.path());
    let sock = socket_path(dir.path());
    std::fs::write(&sock, b"").unwrap();
    assert!(sock.exists());

    assert!(Client::connect(dir.path()).is_none(), "a stale socket must not look like a daemon");

    let out = Command::new(LORE)
        .args(["ask", "unseal", "--json", "--data-dir", dir.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success(), "a stale socket broke the fallback");

    // And a new daemon reclaims it.
    std::fs::remove_file(&sock).ok();
    std::fs::write(&sock, b"").unwrap();
    let (child, _) = start_daemon(dir.path(), false);
    let _guard = Daemon(child);
    assert!(Client::connect(dir.path()).is_some(), "a new daemon could not take over the socket");
}

// --- 3. a non-loopback bind is an explicit act --------------------------------

#[test]
fn serving_off_loopback_requires_an_explicit_opt_in() {
    // `lore serve`'s routes are unauthenticated. Binding them off loopback publishes every decision
    // and every hand-written note to whoever can reach the port, so it must not be reachable by a
    // typo in an address.
    let dir = tempfile::tempdir().unwrap();
    seeded(dir.path());

    let out = Command::new(LORE)
        .args(["serve", "--addr", "0.0.0.0:0", "--data-dir", dir.path().to_str().unwrap()])
        .output()
        .expect("lore should run");
    assert!(!out.status.success(), "a non-loopback bind must be refused without --expose");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--expose"), "the refusal must name the opt-in: {stderr}");
    assert!(
        stderr.contains("no authentication"),
        "the refusal must say why, not just that: {stderr}"
    );
}

#[test]
fn a_loopback_bind_needs_no_opt_in() {
    // The default has to stay frictionless, or the guard above gets worked around rather than read.
    // Port 0 would bind and serve forever, so this checks the *guard* does not fire rather than
    // running the server: a refusal exits immediately with the message above.
    let dir = tempfile::tempdir().unwrap();
    seeded(dir.path());

    let mut child = Command::new(LORE)
        .args(["serve", "--addr", "127.0.0.1:0", "--data-dir", dir.path().to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("lore should run");
    std::thread::sleep(std::time::Duration::from_millis(400));
    let still_running = child.try_wait().expect("try_wait").is_none();
    let _ = child.kill();
    let _ = child.wait();
    assert!(still_running, "a loopback bind exited instead of serving — the guard fired wrongly");
}
