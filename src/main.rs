//! loregraph (`lore`) — single-binary CLI entrypoint.
//!
//! `index` crunches chat transcripts + a repo into the memory graph; `serve` runs the API +
//! embedded canvas; `ask` is the headless recall (the MCP tool's CLI twin); `mcp` is the
//! agent-facing memory server; `doctor` shows what connectors discover. Headless-first,
//! loopback-by-default.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context;
use clap::{Parser, Subcommand};

use lore::ingest::{self, SessionSource};
use lore::outln;
use lore::store::Store;

/// `lore intent <...>` — the routing surface (PLAN.md §5.4 J2/J3).
#[derive(Subcommand)]
enum IntentCmd {
    /// Show which tiers are live, and what the onboard head was trained on.
    Status {
        #[arg(long, default_value = ".lore")]
        data_dir: PathBuf,
        /// Make one real request to the configured System-1 server to prove it is reachable and
        /// speaking the protocol. The only check a unit test cannot do for you — and the first
        /// thing to run after pointing at a self-hosted server. Needs `--features systemone`.
        #[arg(long)]
        probe: bool,
    },
    /// Classify a query and print the plan it implies — every tier's answer, so a surprising
    /// ranking can be traced to the classifier that caused it.
    Classify {
        /// The query to classify.
        query: String,
        #[arg(long, default_value = ".lore")]
        data_dir: PathBuf,
        /// Emit JSON instead of the human listing.
        #[arg(long)]
        json: bool,
    },
    /// Record `query -> intent` as a training label (append-only; a repeat corrects the
    /// earlier one).
    Label {
        /// The query, as you would actually type it.
        query: String,
        /// One of: decision, implementation, provenance, timeline, continuity, code_lookup,
        /// exploratory.
        intent: String,
        #[arg(long, default_value = ".lore")]
        data_dir: PathBuf,
    },
    /// Fit the onboard head to the labels recorded so far and write it to
    /// `<data_dir>/intent/head.json`.
    Train {
        #[arg(long, default_value = ".lore")]
        data_dir: PathBuf,
        /// Training passes over the label set.
        #[arg(long, default_value_t = lore::intent::TrainConfig::default().epochs)]
        epochs: usize,
        /// Learning rate.
        #[arg(long, default_value_t = lore::intent::TrainConfig::default().lr)]
        lr: f32,
        /// Fit and report the training accuracy without writing the head.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Parser)]
#[command(
    name = "lore",
    version,
    about = "loregraph — memory knowledge-graph for AI coding-agent sessions + repos (single binary)."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Crunch chat transcripts + a repo into the memory graph.
    Index {
        /// A transcript file, a directory of transcripts, or omit to auto-discover this
        /// source's transcripts on the machine (e.g. ~/.claude/projects).
        #[arg(long)]
        sessions: Option<PathBuf>,
        /// Repo to crunch (code graph + frameworks). Repeatable — pass `--repo` once per repo
        /// to crunch several into one graph in a single run (File identity is repo-scoped, so
        /// they never collide).
        #[arg(long = "repo")]
        repo: Vec<PathBuf>,
        /// Connector id (`claude_code`, `codex`, `aider`), or `all` for every connector.
        /// Repeatable — one run ingests them all into one graph with a single checkpoint.
        #[arg(long = "source", default_value = "claude_code")]
        source: Vec<String>,
        /// Where the graph snapshot is stored.
        #[arg(long, default_value = ".lore")]
        data_dir: PathBuf,
        /// Parse + report only; do not write the graph.
        #[arg(long)]
        dry_run: bool,
        /// Ignore the read cursors and re-read every transcript, then rewrite the whole store.
        /// The escape hatch for "I think the store drifted" — normally the incremental path
        /// (skip unchanged files, tail the ones that grew) is what you want.
        #[arg(long)]
        full: bool,
        /// How many of the newest commits become Commit nodes — how far back the timeline
        /// replays. 0 = the whole history. Sessions are anchored against at least the newest 1,000.
        #[arg(long, default_value_t = lore::store::DEFAULT_HISTORY)]
        history: usize,
    },
    /// Run the canvas + API (loopback by default).
    Serve {
        #[arg(long, default_value = "127.0.0.1:7700")]
        addr: String,
        /// Allow binding a non-loopback address.
        ///
        /// Required because these routes have **no authentication**: off loopback they publish
        /// every decision and every hand-written note to whoever can reach the port. Prefer
        /// `lore daemon`, whose Unix socket is owner-only and is an authorization boundary the
        /// kernel enforces.
        #[arg(long)]
        expose: bool,
        #[arg(long, default_value = ".lore")]
        data_dir: PathBuf,
    },
    /// Print the continuity brief for a scope: decisions of record, notes, recent sessions and
    /// the files in play — budgeted to a token count, and delta-aware via `--since`.
    Context {
        /// Repo to scope the brief to (a path, or the tail of one). Defaults to the repo the
        /// working directory is in, else the store's only repo when it has exactly one.
        #[arg(long)]
        repo: Option<String>,
        /// What you are about to work on — biases the brief toward it.
        #[arg(long)]
        focus: Option<String>,
        /// A cursor from a previous brief: returns only what changed since then.
        #[arg(long)]
        since: Option<String>,
        /// Token budget for the brief.
        #[arg(long, default_value_t = lore::context::DEFAULT_BUDGET)]
        budget: usize,
        /// `md` (paste-ready — also the CLAUDE.md / AGENTS.md bridge) or `json` (for agents).
        #[arg(long, default_value = "md")]
        format: String,
        #[arg(long, default_value = ".lore")]
        data_dir: PathBuf,
    },
    /// Recall memories for a query (the headless twin of the MCP `memory.search` tool).
    Ask {
        /// What to recall, e.g. "what did we decide about the storage engine".
        query: String,
        #[arg(long, default_value = ".lore")]
        data_dir: PathBuf,
        #[arg(short, long, default_value_t = 8)]
        k: usize,
        /// Emit the full `RecallResult` as JSON (for scripts / agents), instead of the
        /// human-readable listing.
        #[arg(long)]
        json: bool,
        /// Rank for a specific intent instead of the baseline pipeline: `decision`,
        /// `implementation`, `provenance`, `timeline`, `continuity`, `code_lookup`,
        /// `exploratory`. Omit to let the router classify when `LORE_INTENT_ROUTING=1`, else
        /// run the baseline. See `lore intent status`.
        #[arg(long)]
        intent: Option<String>,
    },
    /// Remove a memory from the graph — permanently, including its vector and its edges.
    ///
    /// The escape hatch for a secret that slipped past redaction, and the primitive retention
    /// policies are built on. Find an id with `lore ask --json` or the canvas.
    Forget {
        /// Node id, as `lore ask --json` prints it.
        id: String,
        /// Show what would be removed and write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Confirm the deletion. Required for every run that is not `--dry-run`.
        #[arg(long, short = 'y')]
        yes: bool,
        #[arg(long, default_value = ".lore")]
        data_dir: PathBuf,
    },
    /// Delete memory past a retention limit — the scheduled form of `lore forget`.
    ///
    /// "Older than N days" is ambiguous, so `--clock` says which age is meant: `held` is how long
    /// this store has had the data (what a retention clause usually means), `content` is how old
    /// the thing it describes is. They disagree whenever an old transcript is indexed late.
    Retention {
        /// Anything older than this many days is removed.
        #[arg(long)]
        max_age_days: i64,
        /// Which age to measure: `held` (default) or `content`.
        #[arg(long, default_value = "held")]
        clock: String,
        /// Restrict to these node kinds (repeatable). Default: every kind.
        #[arg(long = "kind")]
        kinds: Vec<String>,
        /// Also remove hand-written notes. Off by default — nothing can rebuild them.
        #[arg(long)]
        include_notes: bool,
        /// Treat nodes with no usable timestamp as expired. Off by default.
        #[arg(long)]
        sweep_undated: bool,
        /// Show what would be removed and write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Confirm the deletion. Required for every run that is not `--dry-run`.
        #[arg(long, short = 'y')]
        yes: bool,
        #[arg(long, default_value = ".lore")]
        data_dir: PathBuf,
    },
    /// Write the memory graph to one portable file, to hand to someone else or to another
    /// machine of your own.
    Export {
        /// Where to write it. Omit (or `-`) for stdout, so it pipes.
        #[arg(long, short)]
        out: Option<PathBuf>,
        /// `all` (the working graph — the recipient gets memory that performs) or `authored`
        /// (only what no re-index could rebuild: manual notes, intent labels, the trained head).
        #[arg(long, default_value = "all")]
        scope: String,
        /// Carry the raw embedding values. Only useful if the recipient runs the *same* embedder
        /// — e.g. another machine of your own. Much larger, and not portable across embedders;
        /// by default the bundle records which nodes had a vector and the importer recomputes
        /// them with its own embedder.
        #[arg(long)]
        with_vectors: bool,
        /// Attribution recorded in the manifest, for whoever receives this ("alice@acme",
        /// "platform team, 2026-Q3"). Never inferred, and written as given even with `--share`: it
        /// is the sender's own attribution, so put in it only what you mean the recipient to see.
        #[arg(long)]
        source: Option<String>,
        /// Only memory **ingested** on or after this date (`YYYY-MM-DD`, UTC) — a question about
        /// this store's records.
        #[arg(long)]
        since: Option<String>,
        /// Only memory ingested on or before this date (`YYYY-MM-DD`, UTC). Inclusive of the day.
        #[arg(long)]
        until: Option<String>,
        /// Only memory about work done at or after this git tag/branch/commit — a question about
        /// *the work*, so it measures content time, not when we learned it.
        ///
        /// This is how "the decisions behind release 4.2" is actually asked. Cannot be combined with
        /// **either** date bound: they measure different clocks, and one window on two clocks is not
        /// a window. Conflicting with only `--since` would let `--since D --until-tag T` parse, and
        /// the date would then be dropped in silence for a bundle wider than the one asked for.
        #[arg(long, conflicts_with_all = ["since", "until"])]
        since_tag: Option<String>,
        /// Only memory about work done at or before this git tag/branch/commit.
        #[arg(long, conflicts_with_all = ["since", "until"])]
        until_tag: Option<String>,
        /// The repo whose tags `--since-tag`/`--until-tag` name. Defaults to the working directory.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Scrub the bundle for handing to someone else: emails, URL credentials, IP addresses,
        /// phone numbers, home directories and the usernames they reveal, commit authors, and
        /// the owner in GitHub/GitLab/Bitbucket/Codeberg links and its @mentions are removed or
        /// pseudonymized, secrets are redacted again, transcript paths are dropped and
        /// node ids are re-keyed. Your store is not changed. Names in free-form prose with no
        /// recognisable shape are NOT caught — the manifest says so, and so does this command.
        #[arg(long)]
        share: bool,
        /// Like `--share`, under a key kept in FILE (created once the first such export succeeds;
        /// owner-only on Unix, and a warning if an existing one is readable by others), so that
        /// successive shares to the same peer give the same pseudonyms and ids and their import
        /// updates rather than duplicates. Keep the file private: anyone holding it can test a
        /// guess against the bundle's pseudonyms.
        #[arg(long, value_name = "FILE")]
        share_key: Option<PathBuf>,
        /// Encrypt the bundle so only these recipients can read it: a post-quantum age recipient
        /// (`age1pq1…`, from `lore keygen`) or a file of them, one per line. Repeatable — any one of
        /// them can open it. The bundle is sealed in memory; no plaintext copy is written.
        #[arg(long, value_name = "RECIPIENT|FILE")]
        encrypt_to: Vec<String>,
        #[arg(long, default_value = ".lore")]
        data_dir: PathBuf,
    },
    /// Make a key pair for receiving encrypted bundles. Writes the secret identity to FILE
    /// (owner-only; it must not exist yet) and prints the public recipient — the `age1pq1…` line to
    /// give whoever will send you a bundle (`lore export --encrypt-to`). Post-quantum (ML-KEM-768
    /// with X25519), in the age format.
    Keygen {
        /// Where to write the identity. Keep it private; `lore import --identity` reads it.
        file: PathBuf,
    },
    /// Run the local daemon: one process owns the data dir, and clients are thin.
    ///
    /// Listens on a Unix socket inside the data dir, owner-only. Not a network service — there is
    /// no address for one to reach.
    Daemon {
        /// Also honour mutating requests (notes). Off by default: a daemon serving recall to a
        /// swarm of agents should not be talkable into changing the graph.
        ///
        /// Note the trade — a writable daemon holds redb's exclusive lock for its life, so
        /// `lore index` cannot run against the same data dir while it is up. A read-only daemon
        /// holds no lock and composes with an external writer.
        #[arg(long)]
        allow_write: bool,
        #[arg(long, default_value = ".lore")]
        data_dir: PathBuf,
    },
    /// Sign a bundle, or check a signature someone else made.
    ///
    /// The verifier needs no network and no key of ours — an artifact only we can check is not
    /// evidence. Exit 0 verified, 1 refused, 2 could not check.
    Attest {
        #[command(subcommand)]
        cmd: AttestCmd,
    },
    /// Merge a bundle someone sent you into this graph.
    ///
    /// Merging is an upsert, not a reconciliation: node identity is content-addressed, so
    /// importing twice changes nothing and two people's graphs join by union.
    Import {
        /// The bundle to read. Omit (or `-`) for stdin.
        file: Option<PathBuf>,
        /// Report what would change and write nothing. Works while an agent is using the graph.
        #[arg(long)]
        dry_run: bool,
        /// Take only the graph — skip the sender's intent labels and trained head.
        #[arg(long)]
        graph_only: bool,
        /// Your identity file (from `lore keygen`), for a bundle that was encrypted to you.
        #[arg(long, value_name = "FILE")]
        identity: Option<PathBuf>,
        #[arg(long, default_value = ".lore")]
        data_dir: PathBuf,
    },
    /// Inspect and train the intent router — how a recall query is classified, and the onboard
    /// head that learns your phrasing.
    Intent {
        #[command(subcommand)]
        cmd: IntentCmd,
    },
    /// Run the MCP memory server over stdio (build with `--features mcp`); without the
    /// feature, prints the tool contract.
    Mcp {
        #[arg(long, default_value = ".lore")]
        data_dir: PathBuf,
        /// Open the store read-only (shared lock), so several agents can serve memory from one
        /// graph at once. `memory.note` still works: notes go to the inbox and are folded in by
        /// the next `lore index`.
        #[arg(long)]
        read_only: bool,
    },
    /// Keep the memory fresh: poll the transcripts + repos and ingest only what is new.
    ///
    /// The single-writer half of the swarm posture — agents run `lore mcp --read-only`
    /// alongside, and their notes are drained from the inbox on every tick.
    Watch {
        #[arg(long)]
        sessions: Option<PathBuf>,
        #[arg(long = "repo")]
        repo: Vec<PathBuf>,
        #[arg(long = "source", default_value = "all")]
        source: Vec<String>,
        #[arg(long, default_value = ".lore")]
        data_dir: PathBuf,
        /// Seconds between polls. A tick over unchanged transcripts costs a hash per file.
        #[arg(long, default_value_t = 15)]
        interval: u64,
        /// Stop after this many ticks (0 = run until interrupted). Mostly for testing.
        #[arg(long, default_value_t = 0)]
        ticks: u64,
        /// As for `lore index`: newest commits kept as Commit nodes (0 = all).
        #[arg(long, default_value_t = lore::store::DEFAULT_HISTORY)]
        history: usize,
    },
    /// Write the hooks that keep memory fresh without anyone remembering to: a Claude Code
    /// `SessionEnd` hook and/or a git `post-commit` hook that run `lore index`.
    InstallHooks {
        /// Where the Claude Code hook is written: `local` (.claude/settings.local.json — the
        /// gitignored one, the default), `project` (.claude/settings.json, shared with the
        /// team) or `user` (~/.claude/settings.json, every project).
        #[arg(long, default_value = "local")]
        scope: String,
        /// Also write `.git/hooks/post-commit` in this repo.
        #[arg(long)]
        git: bool,
        /// Repo the hook should crunch (defaults to the working directory).
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long, default_value = ".lore")]
        data_dir: PathBuf,
        /// Show what would be written, and where, without writing it.
        #[arg(long)]
        print: bool,
    },
    /// Show what each connector can discover on this machine.
    Doctor {
        /// Interrogate one connector; omit to sweep every connector (the useful default for
        /// "is this wired up?").
        #[arg(long)]
        source: Option<String>,
    },
    /// Print the version.
    Version,
}

/// Dispatch (in [`run`]), then settle up with stdout.
///
/// The dispatch is split out so that a reader that walked away — `lore intent status | head -3`, a
/// `less` quit early — ends the process the way `head` itself does: **exit 0, no output on
/// stderr**. Rust ignores `SIGPIPE`, so without this the first write past the closed pipe
/// panics with a backtrace that reads like a crash in loregraph. See [`lore::out`] for why
/// the write error is handled here rather than by restoring the signal (a `libc` dep the
/// zero-C default build does not take).
fn main() -> ExitCode {
    let result = run();
    lore::out::flush();

    if let Err(e) = result {
        // `lore export`'s bundle goes straight to a `BufWriter`, not through `lore::out`, so
        // its EPIPE arrives here as an ordinary error. Same reader, same clean exit.
        if lore::out::is_broken_pipe(e.as_ref()) {
            return ExitCode::SUCCESS;
        }
        // What `fn main() -> anyhow::Result<()>` printed before, kept verbatim.
        eprintln!("Error: {e:?}");
        return ExitCode::FAILURE;
    }

    // A closed pipe is not a failure; any other stdout error (already reported) is.
    if lore::out::failed() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Parse the CLI and run the chosen subcommand. Errors go to [`main`], which decides what
/// they mean for the exit code.
fn run() -> anyhow::Result<()> {
    match Cli::parse().cmd {
        Cmd::Index {
            sessions,
            repo,
            source,
            data_dir,
            dry_run,
            full,
            history,
        } => cmd_index(sessions, &repo, &source, &data_dir, dry_run, full, history),
        Cmd::Serve { addr, expose, data_dir } => cmd_serve(&addr, expose, &data_dir),
        Cmd::Ask { query, data_dir, k, json, intent } => {
            cmd_ask(&query, &data_dir, k, json, intent.as_deref())
        }
        Cmd::Intent { cmd } => cmd_intent(cmd),
        Cmd::Forget { id, dry_run, yes, data_dir } => cmd_forget(&id, dry_run, yes, &data_dir),
        Cmd::Retention {
            max_age_days,
            clock,
            kinds,
            include_notes,
            sweep_undated,
            dry_run,
            yes,
            data_dir,
        } => cmd_retention(
            max_age_days,
            &clock,
            &kinds,
            include_notes,
            sweep_undated,
            dry_run,
            yes,
            &data_dir,
        ),
        Cmd::Export {
            out,
            scope,
            with_vectors,
            source,
            since,
            until,
            since_tag,
            until_tag,
            repo,
            share,
            share_key,
            encrypt_to,
            data_dir,
        } => cmd_export(
            out.as_deref(),
            &scope,
            with_vectors,
            source,
            share_key_for(share, share_key.as_deref())?,
            share_key.as_deref(),
            &encrypt_to,
            since.as_deref(),
            until.as_deref(),
            since_tag.as_deref(),
            until_tag.as_deref(),
            repo.as_deref(),
            &data_dir,
        ),
        Cmd::Attest { cmd } => cmd_attest(cmd),
        Cmd::Daemon { allow_write, data_dir } => cmd_daemon(allow_write, &data_dir),
        Cmd::Import { file, dry_run, graph_only, identity, data_dir } => {
            cmd_import(file.as_deref(), dry_run, graph_only, identity.as_deref(), &data_dir)
        }
        Cmd::Keygen { file } => cmd_keygen(&file),
        Cmd::Context { repo, focus, since, budget, format, data_dir } => {
            cmd_context(&data_dir, repo, focus, since, budget, &format)
        }
        Cmd::Mcp { data_dir, read_only } => cmd_mcp(&data_dir, read_only),
        Cmd::Watch { sessions, repo, source, data_dir, interval, ticks, history } => {
            cmd_watch(sessions, &repo, &source, &data_dir, interval, ticks, history)
        }
        Cmd::InstallHooks { scope, git, repo, data_dir, print } => {
            cmd_install_hooks(&scope, git, repo, &data_dir, print)
        }
        Cmd::Doctor { source } => cmd_doctor(source.as_deref()),
        Cmd::Version => {
            outln!("lore {}", lore::version());
            Ok(())
        }
    }
}

/// Resolve the transcript files to ingest: an explicit file, a dir of `*.jsonl`, or the
/// connector's auto-discovery.
fn resolve_sessions(
    connector: &dyn SessionSource,
    sessions: Option<PathBuf>,
) -> anyhow::Result<Vec<PathBuf>> {
    match sessions {
        Some(p) if p.is_file() => Ok(vec![p]),
        Some(p) if p.is_dir() => {
            let mut out = Vec::new();
            for entry in walkdir::WalkDir::new(&p).into_iter().filter_map(Result::ok) {
                let path = entry.path();
                if path.is_file() && path.extension().is_some_and(|e| e == "jsonl") {
                    out.push(path.to_path_buf());
                }
            }
            out.sort();
            Ok(out)
        }
        Some(p) => anyhow::bail!("--sessions path not found: {}", p.display()),
        None => connector.discover(),
    }
}

/// One repo to crunch, plus what's needed to anchor sessions to it.
struct RepoCtx {
    path: PathBuf,
    /// Canonical path, used to match a session's `repo_root`.
    canon: PathBuf,
    /// The commit axis: the last N commits, for resolving what was HEAD when a chat happened.
    timeline: Option<lore::git::History>,
    /// `--history`: the newest commits kept as Commit nodes (0 = all).
    history: usize,
}

/// The connector ids this build actually ships, for error messages that can't go stale.
/// Derived from the registry rather than typed out, so wiring up a new connector (Cursor is
/// the next one) updates every "known:" list for free instead of quietly making them wrong.
fn known_ids() -> String {
    ingest::registry().iter().map(|c| c.id()).collect::<Vec<_>>().join(", ")
}

/// Resolve `--source` values into connectors. `all` expands to the whole registry; explicit ids
/// are de-duplicated so `--source claude_code --source claude_code` doesn't ingest twice.
fn resolve_connectors(sources: &[String]) -> anyhow::Result<Vec<Box<dyn SessionSource>>> {
    if sources.iter().any(|s| s.eq_ignore_ascii_case("all")) {
        return Ok(ingest::registry());
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for s in sources {
        let c = ingest::by_id(s)
            .with_context(|| format!("unknown source `{s}` (known: {} — or `all`)", known_ids()))?;
        if seen.insert(c.id()) {
            out.push(c);
        }
    }
    Ok(out)
}

/// Say, on stderr, that `n` lines of `file` were not readable records and were left out.
fn report_unreadable(file: &Path, n: usize) {
    if n > 0 {
        eprintln!("  ! {}: {n} unreadable line(s) left out", file.display());
    }
}

/// `--sessions` names files in ONE connector's format, so it cannot be shared across several.
///
/// Split out of `cmd_index` so the rule is testable without a `Store` or a filesystem — the
/// guard is the kind of thing a later refactor of `cmd_index` can drop without anything noticing.
fn check_sessions_scope(has_sessions: bool, ids: &[&str]) -> anyhow::Result<()> {
    if has_sessions && ids.len() > 1 {
        anyhow::bail!(
            "--sessions names files in ONE connector's format; pass a single --source (got {})",
            ids.join(", ")
        );
    }
    Ok(())
}

/// Stamp the session's contemporaneous commit from whichever indexed repo it belongs to.
///
/// A session is anchored only when its working dir is a repo root or a subdirectory in the
/// *same* git tree (`same_git_tree` excludes nested repos / worktrees with their own `.git`) —
/// stamping anything else would be false provenance, which is the one thing the provenance
/// wedge cannot afford. With several `--repo`s the **most specific** match wins, so a session
/// under `--repo /a/sub` is anchored to `/a/sub` rather than to an enclosing `--repo /a`.
fn stamp_contemporaneous_commit(sess: &mut lore::model::CanonicalSession, repos: &[RepoCtx]) {
    let Some(sr) = sess.repo_root.as_deref() else { return };
    let Ok(cwd) = lore::paths::canonical(Path::new(sr)) else { return };

    let Some(rc) = most_specific_repo(&cwd, repos) else { return };
    let Some(t) = &rc.timeline else { return };
    let ts = sess
        .started_at_ms
        .or_else(|| sess.turns.iter().find_map(|tn| tn.ts_ms));
    // Store full OIDs so sess.commit keys match Commit node IDs.
    sess.commit = match ts {
        Some(ts) => t.commit_at(ts).map(|c| c.oid.clone()),
        None => t.head.clone(),
    };
}

/// The indexed repo a session's working dir belongs to, or `None` if it belongs to none.
///
/// Longest canonical path wins, so `--repo /a --repo /a/sub` anchors a session under `/a/sub`
/// to `/a/sub`. `same_git_tree` already excludes a nested repo that has its own `.git`, so this
/// only disambiguates plain nested directories the user explicitly asked us to crunch.
fn most_specific_repo<'a>(cwd: &Path, repos: &'a [RepoCtx]) -> Option<&'a RepoCtx> {
    repos
        .iter()
        .filter(|rc| same_git_tree(cwd, &rc.canon))
        .max_by_key(|rc| rc.canon.as_os_str().len())
}

/// Resolve `--repo` paths into their commit timelines, de-duplicated.
///
/// Shared by `index` and `watch` so the two cannot disagree about which repo a session is
/// anchored to. `report` prints the per-repo line the CLI shows; the watcher stays quiet.
fn repo_contexts(repos: &[PathBuf], report: bool, history: usize) -> anyhow::Result<Vec<RepoCtx>> {
    let mut out: Vec<RepoCtx> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for r in repos {
        let canon = lore::paths::canonical(r)
            .with_context(|| format!("--repo path not found: {}", r.display()))?;
        // The same repo named twice (`.` and its absolute path both resolve here) must not be
        // mined and crunched twice — `--source` de-duplicates, so `--repo` should too.
        if !seen.insert(canon.clone()) {
            continue;
        }
        // Report a repo with no usable commit axis rather than going quiet. `timeline` is None
        // for a non-repo, a bare repo, or one with no commits — the repo is still crunched, but
        // every session under it stays unanchored, and commit provenance is the whole point.
        // Anchoring reads no diffs (~40 ms for 2,000 commits), so it goes at least as deep as the
        // commit nodes do: a session must be able to anchor to any commit the graph shows.
        let timeline = lore::git::timeline(r, lore::store::history_cap(history).max(1000));
        if report {
            match timeline.as_ref().and_then(|t| t.head_short().map(|h| (t, h))) {
                Some((t, head)) => outln!(
                    "repo {} at HEAD {head}: {} commit(s) for provenance anchoring",
                    r.display(),
                    t.commits.len()
                ),
                None => outln!(
                    "repo {}: no commit timeline — sessions under it stay unanchored",
                    r.display()
                ),
            }
        }
        out.push(RepoCtx { path: r.clone(), canon, timeline, history });
    }
    Ok(out)
}

/// Ingest transcripts and (optionally) repos into the durable graph, then save.
///
/// Every connector and every repo is folded into **one** `Store` in **one** run, ending in a
/// single checkpoint: a dev running Claude Code + Codex + aider across two repos refreshes with
/// one command instead of six, each of which would otherwise pay its own full rehydrate + save.
fn cmd_index(
    sessions: Option<PathBuf>,
    repos: &[PathBuf],
    sources: &[String],
    data_dir: &Path,
    dry_run: bool,
    full: bool,
    history: usize,
) -> anyhow::Result<()> {
    lore::init_tracing();
    let connectors = resolve_connectors(sources)?;

    // An explicit --sessions path is parsed by whichever connector is asked to read it, so it
    // only makes sense for one. Refuse rather than parse the same files three ways and litter
    // the graph with Unknown turns.
    check_sessions_scope(
        sessions.is_some(),
        &connectors.iter().map(|c| c.id()).collect::<Vec<_>>(),
    )?;

    // The commit axis of the provenance wedge: anchor each session to the commit that was HEAD
    // when the chat happened (cheap, diff-free walk), per repo.
    let repo_ctxs = repo_contexts(repos, true, history)?;

    let mut store = Store::open(data_dir)?;
    if full {
        store.mark_all_dirty();
    }
    let mut sessions_ok = 0usize;
    let mut turns_total = 0usize;
    let mut skipped = 0usize;
    let mut tailed = 0usize;
    // Lines that were not records, summed over every file. Reported per file as they happen and
    // again in the total, so a partial read is never presented as a complete one.
    let mut unreadable_total = 0usize;
    for connector in &connectors {
        let files = resolve_sessions(connector.as_ref(), sessions.clone())?;
        outln!("source {}: {} transcript file(s)", connector.id(), files.len());
        for f in &files {
            if dry_run {
                // A dry run must not move any cursor, so it reads rather than feeds.
                match connector.read_session(f) {
                    Ok(sess) => {
                        turns_total += sess.turns.len();
                        sessions_ok += 1;
                        unreadable_total += sess.unreadable_lines;
                        report_unreadable(f, sess.unreadable_lines);
                    }
                    // `{e:#}` prints the cause chain: "reading aider transcript …" alone hides
                    // whether the file was missing, unreadable, or something else.
                    Err(e) => eprintln!("  ! skipped {}: {e:#}", f.display()),
                }
                continue;
            }
            // The incremental feed: unchanged transcripts are never parsed or embedded, and one
            // that grew is read from where the last run stopped.
            let outcome = store.feed(connector.as_ref(), f, full, |sess| {
                // Stamp only when the connector didn't already carry a commit (a native
                // session_id+commit always wins).
                if sess.commit.is_none() {
                    stamp_contemporaneous_commit(sess, &repo_ctxs);
                }
            });
            match outcome {
                Ok(lore::store::FeedOutcome::Skipped) => skipped += 1,
                Ok(lore::store::FeedOutcome::Ingested { turns, incremental, unreadable }) => {
                    turns_total += turns;
                    sessions_ok += 1;
                    if incremental {
                        tailed += 1;
                    }
                    unreadable_total += unreadable;
                    report_unreadable(f, unreadable);
                }
                Err(e) => eprintln!("  ! skipped {}: {e:#}", f.display()),
            }
        }
    }
    outln!(
        "ingested {sessions_ok} session(s), {turns_total} turn(s) \
         ({tailed} tailed, {skipped} unchanged and skipped)"
    );
    if unreadable_total > 0 {
        eprintln!(
            "  ! {unreadable_total} line(s) across these transcripts were not readable records and \
             were left out — the files above marked with `!` say where"
        );
    }

    for rc in &repo_ctxs {
        if dry_run {
            outln!("(dry-run) would crunch repo {}", rc.path.display());
        } else {
            store.ingest_repo_with(&rc.path, rc.history)?;
            outln!("crunched repo {}", rc.path.display());
        }
    }

    if dry_run {
        outln!("(dry-run: nothing written)");
    } else {
        // Drift detection: link explicitly-superseded decisions (R4) over the full graph.
        let superseded = store.detect_supersessions()?;
        if superseded > 0 {
            outln!("supersedes: linked {superseded} superseded decision(s)");
        }
        // Session lineage: chain each session to the one it follows in the same repo, so a
        // resuming agent has a thread to pull rather than a pile of islands.
        store.link_session_lineage()?;
        store.stamp_session_models()?;
        let index_backend = store.index.backend();
        store.save()?;
        outln!(
            "graph: {} nodes, {} edges, {} embeddings ({}) → {}",
            store.graph.node_count(),
            store.graph.edge_count(),
            store.index.len(),
            index_backend,
            data_dir.display()
        );
    }
    Ok(())
}

/// Open a store for a command that only ever **reads** (`ask`, `context`, `serve`).
///
/// Read-only by default and by design: a reader takes a snapshot and releases redb's lock
/// (`ARCHITECTURE.md` §9.3), so running one never blocks a `lore index` or another agent. The
/// read-write path is the fallback for exactly one case — there is no store yet — so a first
/// run still creates one and the command reports an empty graph in its own words rather than
/// "no store at …".
fn open_for_read(data_dir: &Path) -> anyhow::Result<ReadStore> {
    match Store::open_read_only(data_dir) {
        Ok(s) => Ok(s.into()),
        // A real failure (held by a writer, or unreadable) when a store is actually there.
        Err(e) if data_dir.join("graph.redb").exists() => Err(e),
        // Nothing there yet. A read must not create the store it was asked to read — `lore intent
        // classify` in a fresh checkout used to leave an empty `.lore/` behind — so answer from an
        // empty store in a scratch dir that goes when the command does.
        Err(_) if !data_dir.exists() => {
            let scratch = Scratch::new().context("creating a scratch dir for an empty store")?;
            let store = Store::open(&scratch.0)?;
            Ok(ReadStore { store, _scratch: Some(scratch) })
        }
        Err(_) => Store::open_auto(data_dir).map(Into::into),
    }
}

/// A store opened for reading. When there was no store, it is an empty one in a scratch dir,
/// removed on drop — after the store, which is declared first and so dropped first.
struct ReadStore {
    store: Store,
    _scratch: Option<Scratch>,
}

/// A directory under the system temp dir, removed (with everything in it) on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> anyhow::Result<Self> {
        let mut r = [0u8; 8];
        getrandom::fill(&mut r).map_err(|e| anyhow::anyhow!("no OS randomness: {e}"))?;
        let name: String = r.iter().map(|b| format!("{b:02x}")).collect();
        let tmp = std::env::temp_dir();
        Self::sweep(&tmp);
        let dir = tmp.join(format!("lore-empty-{name}"));
        std::fs::create_dir(&dir)?;
        Ok(Scratch(dir))
    }

    /// Remove scratch dirs a day old or more. `Drop` does not run when a process is killed — a
    /// `lore serve` over no store is ended by Ctrl-C — so the next one cleans up after it. A day,
    /// so a server that is still running keeps its own.
    fn sweep(tmp: &Path) {
        let Ok(entries) = std::fs::read_dir(tmp) else { return };
        let day = std::time::Duration::from_secs(24 * 3600);
        for e in entries.flatten() {
            let stale = e.file_name().to_string_lossy().starts_with("lore-empty-")
                && e.metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age >= day);
            if stale {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl From<Store> for ReadStore {
    fn from(store: Store) -> Self {
        ReadStore { store, _scratch: None }
    }
}

impl std::ops::Deref for ReadStore {
    type Target = Store;
    fn deref(&self) -> &Store {
        &self.store
    }
}

impl std::ops::DerefMut for ReadStore {
    fn deref_mut(&mut self) -> &mut Store {
        &mut self.store
    }
}

/// Load the graph and start the axum HTTP canvas + API on `addr`.
/// `lore daemon` — one process owns the data dir.
#[cfg(unix)]
fn cmd_daemon(allow_write: bool, data_dir: &Path) -> anyhow::Result<()> {
    use lore::daemon::{socket_path, Config};
    lore::init_tracing();
    let cfg = if allow_write { Config::writable(data_dir) } else { Config::read_only(data_dir) };
    eprintln!("listening on {} (owner-only)", socket_path(data_dir).display());
    if allow_write {
        // The trade an operator has to know about before they hit it, not after.
        eprintln!(
            "  --allow-write holds redb's exclusive lock, so `lore index` cannot run against
        this data dir until this exits. Without it, a daemon holds no lock and an
        external writer can index alongside."
        );
    }
    lore::daemon::serve(cfg)
}

#[cfg(not(unix))]
fn cmd_daemon(_allow_write: bool, _data_dir: &Path) -> anyhow::Result<()> {
    anyhow::bail!(
        "the daemon needs a Unix socket, which this platform does not have. The authorization \
         model is the socket's owner-only mode; a TCP port would not be the same thing, so there \
         is no fallback rather than a weaker one."
    )
}

fn cmd_serve(addr: &str, expose: bool, data_dir: &Path) -> anyhow::Result<()> {
    lore::init_tracing();
    let store = open_for_read(data_dir)?;
    if store.graph.node_count() == 0 {
        eprintln!("note: graph is empty — run `lore index` first.");
    }
    let addr: SocketAddr = addr
        .parse()
        .with_context(|| format!("invalid --addr {addr:?}"))?;

    // The API is unauthenticated by design — it is a local canvas, not a service. Binding it off
    // loopback therefore publishes the whole graph, including hand-written notes, to anyone who can
    // reach the port. That has to be a deliberate act, not a typo in an address.
    if !addr.ip().is_loopback() && !expose {
        anyhow::bail!(
            "{addr} is not a loopback address, and these routes have no authentication — binding \
             there publishes every decision and every hand-written note to anyone who can reach \
             the port. Re-run with --expose if that is genuinely what you want, or use \
             `lore daemon`, whose Unix socket is owner-only."
        );
    }
    if expose && !addr.ip().is_loopback() {
        eprintln!("WARNING: serving an unauthenticated graph on {addr}. Anyone who can reach this
         port can read every decision and every note in it.");
    }
    let rt = tokio::runtime::Runtime::new()?;
    // The scratch dir (when there was no store) must outlive the server, so it is held here.
    let ReadStore { store, _scratch } = store;
    rt.block_on(lore::api::serve(addr, store))
}

/// Run a recall query against the graph; `--json` emits `RecallResult` for scripts/agents.
///
/// Plan selection, in order: an explicit `--intent` wins; else the router classifies when
/// `LORE_INTENT_ROUTING=1`; else the baseline pipeline runs and nothing is classified at all.
fn cmd_ask(
    query: &str,
    data_dir: &Path,
    k: usize,
    json: bool,
    intent: Option<&str>,
) -> anyhow::Result<()> {
    use lore::intent::{RetrievalPlan, Router};

    // If a daemon owns this data dir, ask it. Not for freshness — `open_for_read` drops its redb
    // handle and reloads a stale snapshot, so a direct read is already current — but because the
    // daemon may hold the write lock, in which case opening the store here would fail outright.
    //
    // Silent, and a fallback rather than a requirement: no daemon, a stale socket from one that was
    // killed, or a daemon that refuses, and this opens the store itself. A memory tool that stops
    // working because a helper process is not running would be a worse tool.
    if let Some(result) = ask_via_daemon(data_dir, query, k) {
        return print_recall(&result, json, None);
    }

    let store = open_for_read(data_dir)?;
    let plan = match intent {
        Some(tag) => RetrievalPlan::for_intent(parse_intent(tag)?),
        None if lore::intent::routing_enabled() => {
            let router = Router::from_env(data_dir);
            let qv = store.embed_query(query);
            router.plan(query, Some(&qv), &store.embedder_id())
        }
        None => RetrievalPlan::baseline(),
    };
    let result = lore::ask::recall_with_plan(&store, query, k, &plan);
    print_recall(&serde_json::to_value(&result)?, json, Some(plan.confidence))
}

/// Ask a running daemon, or `None` if there is not one (or it would not answer).
#[cfg(unix)]
fn ask_via_daemon(data_dir: &Path, query: &str, k: usize) -> Option<serde_json::Value> {
    use lore::daemon::{Client, Request, Response};
    let mut client = Client::connect(data_dir)?;
    match client.send(&Request::Ask { query: query.to_string(), k }).ok()? {
        Response::Ask(v) => Some(v),
        // A refusal here means a daemon is up but will not serve recall, which is unusual enough to
        // be worth a word rather than a silent fallback that hides a misconfigured daemon.
        Response::Refused { why, .. } => {
            eprintln!("note: the daemon refused ({why}); reading the store directly");
            None
        }
        _ => None,
    }
}

#[cfg(not(unix))]
fn ask_via_daemon(_d: &Path, _q: &str, _k: usize) -> Option<serde_json::Value> {
    None
}

/// Render a recall result — from the local path or from the daemon, which returns the same shape.
///
/// Takes JSON rather than the typed struct so both callers share one renderer; see
/// `daemon::Response::Ask` on why that type does not cross the wire.
fn print_recall(
    result: &serde_json::Value,
    json: bool,
    confidence: Option<f32>,
) -> anyhow::Result<()> {
    if json {
        // Machine-readable: the whole RecallResult (query, degraded, ranked evidence +
        // provenance). stdout only, so it pipes cleanly.
        outln!("{}", serde_json::to_string_pretty(result)?);
        return Ok(());
    }
    let query = result["query"].as_str().unwrap_or_default();
    if result["degraded"].as_bool().unwrap_or(false) {
        eprintln!("(no semantic index — lexical fallback; set LORE_EMBED_BACKEND=static + LORE_EMBED_MODEL for real embeddings)");
    }
    if let (Some(i), Some(by)) = (result["intent"].as_str(), result["routed_by"].as_str()) {
        match confidence {
            Some(c) => eprintln!("(ranked for intent `{i}` — routed by {by}, confidence {c:.2})"),
            None => eprintln!("(ranked for intent `{i}` — routed by {by})"),
        }
    }
    let empty = Vec::new();
    let results = result["results"].as_array().unwrap_or(&empty);
    if results.is_empty() {
        outln!("nothing recalled for: {query}");
        return Ok(());
    }
    outln!("recalled {} memor(ies) for: {query}\n", results.len());
    for (i, e) in results.iter().enumerate() {
        outln!(
            "{}. [{}] {} (score {:.3}, via {})",
            i + 1,
            e["kind"].as_str().unwrap_or("?"),
            e["label"].as_str().unwrap_or(""),
            e["score"].as_f64().unwrap_or(0.0),
            e["why"].as_str().unwrap_or("?")
        );
        let snippet = e["snippet"].as_str().unwrap_or("");
        if !snippet.is_empty() && Some(snippet) != e["label"].as_str() {
            outln!("   {snippet}");
        }
        if let Some(p) = e["provenance"].as_object() {
            outln!(
                "   ↳ source {} · session {} · commit {} · conf {:.2}",
                p.get("source_tool").and_then(|v| v.as_str()).unwrap_or("—"),
                p.get("native_session_id").and_then(|v| v.as_str()).unwrap_or("—"),
                p.get("commit").and_then(|v| v.as_str()).unwrap_or("—"),
                p.get("confidence").and_then(|v| v.as_f64()).unwrap_or(0.0)
            );
        }
    }
    Ok(())
}

/// Print the continuity brief (§9.5) — the thing a starting or resuming session reads first.
fn cmd_context(
    data_dir: &Path,
    repo: Option<String>,
    focus: Option<String>,
    since: Option<String>,
    budget: usize,
    format: &str,
) -> anyhow::Result<()> {
    let store = open_for_read(data_dir)?;
    let req = lore::context::ContextRequest {
        scope: repo,
        focus,
        since,
        budget_tokens: budget.max(64),
    };
    let pack = lore::context::build(&store, &req);
    match format {
        "json" => outln!("{}", serde_json::to_string_pretty(&pack)?),
        "md" | "markdown" => lore::out::write_str(&pack.markdown),
        other => anyhow::bail!("unknown --format {other:?} (known: md, json)"),
    }
    Ok(())
}

/// Start the MCP stdio memory server (feature `mcp`), or print the tool contract when absent.
#[allow(unused_variables)]
fn cmd_mcp(data_dir: &Path, read_only: bool) -> anyhow::Result<()> {
    #[cfg(feature = "mcp")]
    {
        lore::mcp::serve_stdio(data_dir, read_only)
    }
    #[cfg(not(feature = "mcp"))]
    {
        lore::mcp::explain();
        Ok(())
    }
}

/// Poll transcripts + repos and ingest only what changed (`ARCHITECTURE.md` §9.1).
///
/// A **poll loop**, deliberately, not an inotify watcher: a filesystem watcher means a new
/// dependency (`notify`) for a workload whose per-tick cost is now one blake3 hash per
/// transcript, and the default build's zero-dependency invariant is worth more than the
/// latency difference. State the mechanism rather than implying events.
///
/// **The store is opened and closed per tick, on purpose.** redb's write lock excludes readers
/// as well as writers, so a watcher that held it for its whole life would block every
/// `lore mcp`/`lore context` on the machine — the exact starvation this workstream exists to
/// remove. Holding it only for the ingest costs one rehydrate per tick and leaves the store
/// free the rest of the time, which is what makes "one watcher + a swarm of read-only agents"
/// an arrangement that actually runs.
fn cmd_watch(
    sessions: Option<PathBuf>,
    repos: &[PathBuf],
    sources: &[String],
    data_dir: &Path,
    interval: u64,
    ticks: u64,
    history: usize,
) -> anyhow::Result<()> {
    lore::init_tracing();
    let connectors = resolve_connectors(sources)?;
    check_sessions_scope(
        sessions.is_some(),
        &connectors.iter().map(|c| c.id()).collect::<Vec<_>>(),
    )?;
    let repo_ctxs = repo_contexts(repos, false, history)?;
    let period = std::time::Duration::from_secs(interval.max(1));
    outln!(
        "watching {} source(s) and {} repo(s) every {}s → {} (ctrl-c to stop)",
        connectors.len(),
        repo_ctxs.len(),
        period.as_secs(),
        data_dir.display()
    );

    // Re-crunching a repo is the expensive half (a symbol scan plus a git walk), so it only
    // happens when HEAD actually moved — a commit is the event that changes the code graph.
    // `None` on the first tick means "crunch it once to establish the baseline".
    let mut heads: Vec<Option<String>> = vec![None; repo_ctxs.len()];
    let mut first = true;
    let mut tick = 0u64;
    loop {
        // A tick's failure is never the watcher's death. `Store::open` gives up on a lock
        // conflict after a fraction of a second, which is exactly what a concurrent `lore index`
        // causes — and every other call in here can fail transiently too. Exiting on the first
        // one would stop the single writer a swarm of read-only agents is reading behind, which
        // is the arrangement this command exists to provide. Log it and take the next tick.
        // Startup validation (an unreadable `--repo`) already happened above, outside the loop.
        match watch_tick(data_dir, &connectors, sessions.clone(), &repo_ctxs, &mut heads, first) {
            // Only a tick that actually ran advances `first`; otherwise a failed first tick
            // would skip the initial repo crunch forever.
            Ok(()) => first = false,
            Err(e) => eprintln!("  ! tick failed ({e}); retrying in {}s", period.as_secs()),
        }

        tick += 1;
        if ticks > 0 && tick >= ticks {
            return Ok(());
        }
        std::thread::sleep(period);
    }
}

/// One polling tick: feed what is new, re-crunch a repo whose HEAD moved, drain the inbox, and
/// checkpoint if anything landed. Fallible as a whole so [`cmd_watch`] can survive a bad tick.
///
/// The store is opened and dropped inside this function, so the write lock is held for the
/// ingest and released for the rest of the interval (`ARCHITECTURE.md` §9.3).
fn watch_tick(
    data_dir: &Path,
    connectors: &[Box<dyn SessionSource>],
    sessions: Option<PathBuf>,
    repo_ctxs: &[RepoCtx],
    heads: &mut [Option<String>],
    first: bool,
) -> anyhow::Result<()> {
    let mut store = Store::open(data_dir)?;
    let mut ingested = 0usize;
    let mut turns = 0usize;
    for connector in connectors {
        for f in resolve_sessions(connector.as_ref(), sessions.clone())? {
            match store.feed(connector.as_ref(), &f, false, |sess| {
                if sess.commit.is_none() {
                    stamp_contemporaneous_commit(sess, repo_ctxs);
                }
            }) {
                Ok(lore::store::FeedOutcome::Ingested { turns: t, .. }) if t > 0 => {
                    ingested += 1;
                    turns += t;
                }
                Ok(_) => {}
                Err(e) => eprintln!("  ! {}: {e}", f.display()),
            }
        }
    }
    let mut crunched = 0usize;
    for (i, rc) in repo_ctxs.iter().enumerate() {
        let head = lore::git::timeline(&rc.path, 1).and_then(|t| t.head);
        if first || head != heads[i] {
            store.ingest_repo_with(&rc.path, rc.history)?;
            heads[i] = head;
            crunched += 1;
        }
    }
    // Notes written by read-only agents in the swarm become everyone's memory here.
    let drained = store.drain_inbox()?;
    if ingested > 0 || drained > 0 || crunched > 0 {
        store.detect_supersessions()?;
        store.link_session_lineage()?;
        store.stamp_session_models()?;
        store.save()?;
        outln!(
            "+{turns} turn(s) from {ingested} session(s), {crunched} repo crunch(es), \
             {drained} inbox record(s) → saved"
        );
    } else if store.cursors_dirty() {
        // Nothing new, but a cursor moved to its canonical key: save it, or every tick reopens
        // the old one and migrates it again.
        store.save()?;
    }
    Ok(())
}

/// The `lore index` invocation a hook should run.
///
/// `--source all` because a hook cannot know which agent fired it, and the incremental feed
/// makes the connectors it finds nothing for free.
fn hook_command(repo: &Path, data_dir: &Path) -> String {
    format!(
        "lore index --source all --repo {} --data-dir {}",
        repo.display(),
        data_dir.display()
    )
}

/// Merge a Claude Code hook into an existing settings file **without clobbering it**.
///
/// Returns the new file contents, or `None` when the hook is already installed (so re-running
/// `install-hooks` is a no-op rather than a pile of duplicate hooks). Split out as a pure
/// function over the JSON so the merge rules are testable without touching anyone's home
/// directory — which is exactly the code that must not be "probably fine".
fn merge_claude_hook(existing: &str, command: &str) -> anyhow::Result<Option<String>> {
    let mut root: serde_json::Value = if existing.trim().is_empty() {
        serde_json::json!({})
    } else {
        // Never overwrite a settings file we could not parse: the user has real configuration
        // in there and a rewrite would destroy it.
        serde_json::from_str(existing)
            .context("settings file is not valid JSON — refusing to rewrite it")?
    };
    if !root.is_object() {
        anyhow::bail!("settings file is not a JSON object — refusing to rewrite it");
    }
    let hooks = root
        .as_object_mut()
        .expect("checked above")
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}));
    if !hooks.is_object() {
        anyhow::bail!("`hooks` in the settings file is not an object — refusing to rewrite it");
    }
    let events = hooks
        .as_object_mut()
        .expect("checked above")
        .entry("SessionEnd")
        .or_insert_with(|| serde_json::json!([]));
    let Some(list) = events.as_array_mut() else {
        anyhow::bail!("`hooks.SessionEnd` is not an array — refusing to rewrite it");
    };
    // Idempotent: any existing entry that already runs this command means there is nothing to do.
    // Compare the *decoded* command strings, never the serialized JSON — serialization doubles
    // every backslash, so on Windows (where `repo` canonicalizes to `\\?\C:\...`) the text could
    // never match `command` and every `install-hooks` run appended another SessionEnd entry.
    // `contains` rather than `==` keeps a hand-edited wrapper (`lore index … || true`) counting as
    // installed, and an entry with no `hooks` array is matched against itself, so the flat
    // `{"type":"command","command":…}` shape is still recognised.
    let installed = list.iter().any(|entry| {
        let inner = entry
            .get("hooks")
            .and_then(|h| h.as_array())
            .map(|v| v.as_slice())
            .unwrap_or(std::slice::from_ref(entry));
        inner
            .iter()
            .filter_map(|h| h.get("command").and_then(serde_json::Value::as_str))
            .any(|c| c.contains(command))
    });
    if installed {
        return Ok(None);
    }
    list.push(serde_json::json!({
        "hooks": [ { "type": "command", "command": command } ]
    }));
    Ok(Some(serde_json::to_string_pretty(&root)? + "\n"))
}

/// Write `contents` to `path` atomically (temp file in the same directory, then rename), so an
/// interrupted write can never leave a half-written settings file behind.
fn write_atomic(path: &Path, contents: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("lore-tmp");
    std::fs::write(&tmp, contents)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Install the triggers that keep memory fresh without anyone remembering to (§9.1).
///
/// The Claude Code `SessionEnd` hook is the right trigger: the transcript is complete exactly
/// when the session ends, which is precisely when its decisions become ingestible. The git
/// `post-commit` hook covers the other half — the code graph moves when HEAD does.
fn cmd_install_hooks(
    scope: &str,
    git: bool,
    repo: Option<PathBuf>,
    data_dir: &Path,
    print: bool,
) -> anyhow::Result<()> {
    let repo = match repo {
        Some(r) => r,
        None => std::env::current_dir()?,
    };
    let repo = lore::paths::canonical(&repo).unwrap_or(repo);
    let command = hook_command(&repo, data_dir);

    let settings = match scope {
        "local" => repo.join(".claude/settings.local.json"),
        "project" => repo.join(".claude/settings.json"),
        "user" => {
            let home = std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .context("no HOME/USERPROFILE for --scope user")?;
            PathBuf::from(home).join(".claude/settings.json")
        }
        other => anyhow::bail!("unknown --scope {other:?} (known: local, project, user)"),
    };

    let existing = std::fs::read_to_string(&settings).unwrap_or_default();
    let merged = merge_claude_hook(&existing, &command)
        .with_context(|| format!("merging the SessionEnd hook into {}", settings.display()))?;

    let post_commit = repo.join(".git/hooks/post-commit");
    let post_commit_body = format!("#!/bin/sh\n# installed by `lore install-hooks`\n{command}\n");

    if print {
        outln!("would write {} :\n{}", settings.display(), merged.as_deref().unwrap_or("(already installed)"));
        if git {
            outln!("would write {} :\n{post_commit_body}", post_commit.display());
        }
        return Ok(());
    }

    match merged {
        Some(text) => {
            write_atomic(&settings, &text)?;
            outln!("SessionEnd hook installed → {}", settings.display());
        }
        None => outln!("SessionEnd hook already present in {}", settings.display()),
    }

    if git {
        if !repo.join(".git").exists() {
            anyhow::bail!("{} is not a git repository (no .git)", repo.display());
        }
        if post_commit.exists() {
            // Someone else's hook is not ours to rewrite. Say what to add and where.
            let body = std::fs::read_to_string(&post_commit).unwrap_or_default();
            if body.contains(&command) {
                outln!("post-commit hook already runs lore → {}", post_commit.display());
            } else {
                outln!(
                    "{} already exists — add this line to it yourself:\n  {command}",
                    post_commit.display()
                );
            }
        } else {
            write_atomic(&post_commit, &post_commit_body)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&post_commit, std::fs::Permissions::from_mode(0o755))?;
            }
            outln!("post-commit hook installed → {}", post_commit.display());
        }
    }

    outln!("\nmemory now refreshes on session end{}. Read it back with:", if git { " and on commit" } else { "" });
    outln!("  lore context --repo {}", repo.display());
    Ok(())
}

/// Report what transcripts each connector discovers on this machine.
///
/// Sweeps every connector by default: this is the "is this thing wired up?" command, and asking
/// the user to guess which connector to interrogate — one at a time — is the opposite of that.
/// A connector whose discovery errors is reported and skipped rather than aborting the sweep.
fn cmd_doctor(source: Option<&str>) -> anyhow::Result<()> {
    let connectors = match source {
        Some(s) => vec![ingest::by_id(s)
            .with_context(|| format!("unknown source `{s}` (known: {})", known_ids()))?],
        None => ingest::registry(),
    };

    let mut total = 0usize;
    let mut failures = 0usize;
    for connector in &connectors {
        match connector.discover() {
            Ok(files) => {
                total += files.len();
                outln!(
                    "connector `{}`: discovered {} transcript file(s)",
                    connector.id(),
                    files.len()
                );
                for f in files.iter().take(10) {
                    outln!("  {}", f.display());
                }
                if files.len() > 10 {
                    outln!("  … and {} more", files.len() - 10);
                }
                if files.is_empty() {
                    outln!("  (none found — is the agent installed, and have you run a session?)");
                }
            }
            Err(e) => {
                failures += 1;
                eprintln!("connector `{}`: discovery failed: {e}", connector.id());
            }
        }
    }

    // "Found nothing" and "couldn't look" are different answers, and only one of them is the
    // user's to act on. Telling someone to go run a session when discovery itself broke sends
    // them off to reproduce work they may already have hundreds of.
    if !connectors.is_empty() && failures == connectors.len() {
        anyhow::bail!("every connector failed discovery; see the errors above");
    }
    // Keyed on sweep mode, not connector count, so this still prints if the registry ever
    // ships a single connector.
    if total == 0 && source.is_none() {
        outln!(
            "\nNo transcripts from any connector. loregraph reads what your agents already \
             write to disk — run a session in Claude Code, Codex, or aider first."
        );
    }
    Ok(())
}

/// Return `true` when `session_cwd` belongs to the same git tree as `repo_root` — i.e. it
/// is the root itself or a subdirectory with no intervening `.git` between them. Returns
/// `false` for a nested repo (submodule / inner worktree with its own `.git`) so those
/// sessions don't inherit the outer repo's commit as false provenance.
fn same_git_tree(session_cwd: &Path, repo_root: &Path) -> bool {
    let mut cursor = session_cwd;
    loop {
        if cursor == repo_root {
            return true;
        }
        if !cursor.starts_with(repo_root) {
            return false;
        }
        if cursor.join(".git").exists() {
            return false;
        }
        match cursor.parent() {
            Some(parent) => cursor = parent,
            None => return false,
        }
    }
}

/// Parse an intent tag, listing the valid ones on failure (a typo should not need the manual).
fn parse_intent(tag: &str) -> anyhow::Result<lore::intent::Intent> {
    lore::intent::Intent::parse(tag).with_context(|| {
        format!(
            "unknown intent `{tag}` — expected one of: {}",
            lore::intent::Intent::ALL
                .iter()
                .map(|i| i.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

/// `lore forget` — remove a memory permanently.
/// `lore retention` — the scheduled form of `lore forget`.
///
/// Prints the policy it is about to apply, including **which clock**, because "older than N days"
/// is two different rules and an operator running this from cron should be able to see which one
/// they configured without reading the source.
#[allow(clippy::too_many_arguments)]
fn cmd_retention(
    max_age_days: i64,
    clock: &str,
    kinds: &[String],
    include_notes: bool,
    sweep_undated: bool,
    dry_run: bool,
    yes: bool,
    data_dir: &Path,
) -> anyhow::Result<()> {
    use lore::retention::{plan, sweep, Clock, Policy, Spared, Undated, DAY_MS};

    if max_age_days < 0 {
        anyhow::bail!("--max-age-days must not be negative");
    }
    let clock = match clock {
        "held" => Clock::Held,
        "content" => Clock::Content,
        other => anyhow::bail!("--clock must be `held` or `content`, got `{other}`"),
    };
    let mut selected = std::collections::HashSet::new();
    for tag in kinds {
        let kind = lore::model::NodeKind::from_tag(tag).ok_or_else(|| {
            let all: Vec<&str> = lore::model::NodeKind::ALL.iter().map(|k| k.tag()).collect();
            anyhow::anyhow!("`{tag}` is not a node kind — one of: {}", all.join(", "))
        })?;
        selected.insert(kind);
    }

    let policy = Policy {
        max_age_ms: max_age_days.saturating_mul(DAY_MS),
        clock,
        kinds: selected,
        include_manual_notes: include_notes,
        undated: if sweep_undated { Undated::Sweep } else { Undated::Keep },
    };

    // Read-only for a dry run, so inspecting costs nobody the write lock.
    let mut store = if dry_run { open_for_read(data_dir)? } else { Store::open_auto(data_dir)?.into() };
    // One clock reading for the plan and the sweep, so the dry run and what follows it are judged
    // against the same instant rather than two a few milliseconds apart.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(i64::MAX);
    let p = plan(&store, &policy, now);

    outln!(
        "policy: older than {max_age_days} day(s) by {} time{}{}{}",
        match clock {
            Clock::Held => "ingest",
            Clock::Content => "content",
        },
        if kinds.is_empty() { String::new() } else { format!(", kinds: {}", kinds.join(",")) },
        if include_notes { ", including hand-written notes" } else { "" },
        if sweep_undated { ", sweeping undated nodes" } else { "" },
    );
    if p.is_empty() {
        outln!("nothing is past the limit in {}", data_dir.display());
    } else {
        outln!("{} node(s) past the limit:", p.expired.len());
        for e in p.expired.iter().take(20) {
            match e.age_ms {
                Some(age) => outln!(
                    "  {:?}  {}  ({} day(s) old)",
                    e.kind,
                    e.label,
                    age / DAY_MS
                ),
                None => outln!("  {:?}  {}  (no usable timestamp)", e.kind, e.label),
            }
        }
        if p.expired.len() > 20 {
            outln!("  … and {} more", p.expired.len() - 20);
        }
    }

    let notes = p.spared_count(Spared::ManualNote);
    if notes > 0 {
        outln!(
            "
  {notes} hand-written note(s) were SPARED. Nothing can rebuild those — no re-index,
        no transcript — so they need --include-notes to be swept."
        );
    }
    let undated = p.spared_count(Spared::Undated);
    if undated > 0 {
        outln!(
            "
  {undated} node(s) have no usable timestamp and were SPARED. Their age cannot be
        known, so they are kept rather than deleted on a guess; --sweep-undated treats
        them as expired."
        );
    }

    if dry_run {
        outln!("
--dry-run: nothing was written.");
        return Ok(());
    }
    if p.is_empty() {
        return Ok(());
    }
    if !yes {
        anyhow::bail!(
            "refusing to delete without confirmation — re-run with --yes (or --dry-run to look first)"
        );
    }

    let report = sweep(&mut store, &policy, now)?;
    outln!(
        "
removed {} node(s), and checkpointed into {}",
        report.removed_count(),
        data_dir.display()
    );
    // The limit C2 states, repeated where an operator meets it rather than left to be inferred.
    outln!(
        "  NOTE: this governs THIS store. A bundle already exported is a copy and is not
        reached — deletion governs the system of record, exports are governed by
        whoever holds them."
    );
    Ok(())
}

fn cmd_forget(id: &str, dry_run: bool, yes: bool, data_dir: &Path) -> anyhow::Result<()> {
    let id: lore::model::NodeId = id
        .trim()
        .parse()
        .with_context(|| format!("`{id}` is not a node id — `lore ask --json` prints them"))?;

    // Read-only for a dry run, so inspecting costs nobody the write lock.
    let mut store = if dry_run { open_for_read(data_dir)? } else { Store::open_auto(data_dir)?.into() };
    let Some(node) = store.graph.get(id).cloned() else {
        outln!("nothing to forget: no node {id} in {}", data_dir.display());
        return Ok(());
    };

    let degree = store.graph.degree(id);
    outln!("{:?}  {}", node.kind, node.label);
    if !node.summary.is_empty() {
        outln!("  {}", node.summary);
    }
    if let Some(p) = &node.provenance {
        outln!(
            "  ↳ source {} · session {} · extractor {}",
            p.source_tool,
            p.native_session_id.as_deref().unwrap_or("—"),
            p.extractor
        );
    }
    outln!("  {degree} incident edge(s){}", if store.index.get(id).is_some() { ", 1 vector" } else { "" });

    if lore::store::is_manual_note(&node) {
        outln!("
  NOTE: this is a hand-written note. Nothing can rebuild it — no re-index, no");
        outln!("        transcript. Once forgotten it is gone unless you hold a bundle export.");
    } else {
        outln!("
  This node is DERIVED. `lore index --full` over the same transcript or repo");
        outln!("        will re-create it. If you are removing a leaked secret, fix the source");
        outln!("        too — deleting here is necessary and not sufficient.");
    }

    if dry_run {
        outln!("
--dry-run: nothing was written.");
        return Ok(());
    }
    if !yes {
        anyhow::bail!(
            "refusing to delete without confirmation — re-run with --yes (or --dry-run to look first)"
        );
    }

    if store.forget(id)? {
        store.save()?;
        outln!("
forgotten, and checkpointed into {}", data_dir.display());
    } else {
        outln!("
nothing to forget.");
    }
    Ok(())
}

/// `lore attest` subcommands.
///
/// `verify` is present in every build; `sign` only with `--features attest`. That asymmetry is the
/// point of `STRATEGY` gate 7: a reviewer must be able to check an artifact, and a build that cannot
/// check a signature says so and exits 2 rather than reporting a pass it did not establish.
#[derive(Subcommand)]
enum AttestCmd {
    /// Check a bundle against its attestation.
    Verify {
        /// The bundle file.
        bundle: PathBuf,
        /// The detached attestation (JSON).
        #[arg(long, short)]
        attestation: PathBuf,
        /// The public key you trust, hex. **Pass this.** Without it the check shows only that the
        /// file is internally consistent — which anyone can arrange for any bytes.
        #[arg(long)]
        key: Option<String>,
        /// Suppress the success line; the exit code still says everything.
        #[arg(long, short)]
        quiet: bool,
    },
    /// Sign a bundle, producing a detached attestation.
    #[cfg(feature = "attest")]
    Sign {
        /// The bundle file.
        bundle: PathBuf,
        /// A file holding the 32-byte Ed25519 signing key, hex.
        #[arg(long)]
        key: PathBuf,
        /// Where to write the attestation. Omit for stdout.
        #[arg(long, short)]
        out: Option<PathBuf>,
        /// Who is signing, and under what authority. Recorded, never inferred.
        #[arg(long)]
        signer: Option<String>,
    },
}

/// A `YYYY-MM-DD` day in UTC, as epoch milliseconds.
///
/// `end_of_day` pushes to 23:59:59.999 so `--until 2026-03-31` includes the 31st. A range that
/// silently excluded its own last day would produce an evidence bundle missing the material a
/// reviewer asked for, and nobody would notice until they compared counts.
fn parse_day(day: &str, end_of_day: bool) -> anyhow::Result<i64> {
    let d = chrono::NaiveDate::parse_from_str(day.trim(), "%Y-%m-%d")
        .with_context(|| format!("`{day}` is not a date — expected YYYY-MM-DD"))?;
    let t = if end_of_day {
        d.and_hms_milli_opt(23, 59, 59, 999)
    } else {
        d.and_hms_opt(0, 0, 0)
    }
    .ok_or_else(|| anyhow::anyhow!("`{day}` is not a valid instant"))?;
    Ok(t.and_utc().timestamp_millis())
}

/// Exit 2 — the tool could not do its job, which is neither a pass nor a refusal.
///
/// Kept distinct from the `anyhow` path on purpose. `main` turns a returned error into exit 1, and 1
/// is the code that means "this evidence is not what it claims". A missing file reported as 1 tells a
/// reviewer their artifact was tampered with, and tells a pipeline to raise a security incident over
/// a bad path. `lore-audit` draws the same line for the same reason.
fn could_not_check(why: &str) -> ! {
    eprintln!("lore attest: {why}");
    std::process::exit(2);
}

/// `lore attest` — sign a bundle, or check a signature.
fn cmd_attest(cmd: AttestCmd) -> anyhow::Result<()> {
    match cmd {
        AttestCmd::Verify { bundle, attestation, key, quiet } => {
            let Ok(bytes) = std::fs::read(&bundle) else {
                could_not_check(&format!("cannot read {}", bundle.display()));
            };
            let Ok(text) = std::fs::read_to_string(&attestation) else {
                could_not_check(&format!("cannot read {}", attestation.display()));
            };
            // A malformed attestation is also "could not check": the document is unusable, which is
            // a different thing from a bundle that failed a check the document defined.
            let att = match lore::attest::parse(&text) {
                Ok(a) => a,
                Err(e) => could_not_check(&format!("{}: {e}", attestation.display())),
            };

            #[cfg(feature = "attest")]
            {
                match lore::attest::verify(&bytes, &att, key.as_deref()) {
                    Ok(v) => {
                        if !quiet {
                            outln!(
                                "OK  {}: signed by {}{}",
                                bundle.display(),
                                v.public_key,
                                v.signer.map(|s| format!(" ({s})")).unwrap_or_default()
                            );
                            outln!("  body digest: {}", v.body_digest);
                        }
                        if key.is_none() {
                            // Say what was NOT established. Anyone can sign any bytes with a key
                            // they generated a moment ago, so a check with no expected key proves
                            // only internal consistency.
                            eprintln!(
                                "note: no --key given, so this only shows the file is internally \
                                 consistent. Pass the key you trust."
                            );
                        }
                        Ok(())
                    }
                    Err(e) => {
                        eprintln!("REFUSED  {}: {e}", bundle.display());
                        std::process::exit(1);
                    }
                }
            }
            #[cfg(not(feature = "attest"))]
            {
                let _ = (&att, &key, quiet);
                match lore::attest::check_digests_only(&bytes, &att) {
                    Ok(()) => {
                        // Deliberately not "OK": without the feature this build cannot check a
                        // signature at all, and reporting success would be a lie of omission.
                        eprintln!(
                            "cannot verify: this build has no signature support (rebuild with \
                             --features attest). The digests match, which catches corruption and \
                             NOT tampering — an attacker who rewrites a bundle rewrites these too."
                        );
                        std::process::exit(2);
                    }
                    Err(e) => {
                        eprintln!("REFUSED  {}: {e}", bundle.display());
                        std::process::exit(1);
                    }
                }
            }
        }
        #[cfg(feature = "attest")]
        AttestCmd::Sign { bundle, key, out, signer } => {
            let Ok(bytes) = std::fs::read(&bundle) else {
                could_not_check(&format!("cannot read {}", bundle.display()));
            };
            let Ok(raw) = std::fs::read_to_string(&key) else {
                could_not_check(&format!("cannot read {}", key.display()));
            };
            let Some(key_bytes) = parse_hex32(raw.trim()) else {
                could_not_check(&format!("{} is not 32 hex-encoded bytes", key.display()));
            };
            let now = chrono::Utc::now().timestamp_millis();
            let att = lore::attest::sign(&bytes, &key_bytes, signer, now);
            let json = serde_json::to_string_pretty(&att)?;
            match out {
                Some(path) => {
                    std::fs::write(&path, format!("{json}\n"))?;
                    eprintln!("wrote {}", path.display());
                }
                None => outln!("{json}"),
            }
            Ok(())
        }
    }
}

/// 64 hex characters → 32 bytes. Strict: `from_str_radix` accepts a leading `+`, so `"+f"` would
/// read as `0x0f` and a malformed key would be taken for a different one instead of refused — the
/// same fault the attestation decoder had (`attest::unhex`).
fn parse_hex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, c) in s.as_bytes().chunks_exact(2).enumerate() {
        out[i] = u8::from_str_radix(std::str::from_utf8(c).ok()?, 16).ok()?;
    }
    Some(out)
}

/// Build a bundle in memory and seal it to `encrypt_to`. Returns the manifest and the ciphertext.
#[cfg(feature = "encrypt")]
fn seal_bundle(
    store: &lore::store::Store,
    data_dir: &Path,
    opts: &lore::bundle::ExportOptions,
    encrypt_to: &[String],
) -> anyhow::Result<(lore::bundle::Manifest, Vec<u8>, usize)> {
    let recipients = lore::crypt::recipients(encrypt_to)?;
    let mut plain = Vec::new();
    let manifest = lore::bundle::export(store, data_dir, opts, &mut plain)?;
    let sealed = lore::crypt::encrypt(&plain, &recipients)?;
    Ok((manifest, sealed, recipients.len()))
}

#[cfg(not(feature = "encrypt"))]
fn seal_bundle(
    _: &lore::store::Store,
    _: &Path,
    _: &lore::bundle::ExportOptions,
    _: &[String],
) -> anyhow::Result<(lore::bundle::Manifest, Vec<u8>, usize)> {
    anyhow::bail!("--encrypt-to: {}", lore::crypt::NO_SUPPORT)
}

/// `lore keygen` — a new identity for receiving encrypted bundles.
#[cfg(feature = "encrypt")]
fn cmd_keygen(file: &Path) -> anyhow::Result<()> {
    let recipient = lore::crypt::keygen_to(file)?;
    eprintln!("wrote identity {} — keep it private", file.display());
    eprintln!("your recipient (give this to whoever will send you a bundle):");
    outln!("{recipient}");
    Ok(())
}

#[cfg(not(feature = "encrypt"))]
fn cmd_keygen(_: &Path) -> anyhow::Result<()> {
    anyhow::bail!("{}", lore::crypt::NO_SUPPORT)
}

/// Read a bundle's bytes and, if they are sealed, open them with `identity`.
fn open_bundle_bytes(bytes: Vec<u8>, identity: Option<&Path>) -> anyhow::Result<Vec<u8>> {
    if !lore::crypt::is_encrypted(&bytes) {
        return Ok(bytes);
    }
    let Some(id) = identity else {
        anyhow::bail!(
            "this bundle is encrypted — pass the identity it was encrypted to with --identity FILE"
        );
    };
    #[cfg(feature = "encrypt")]
    {
        lore::crypt::decrypt(&bytes, id)
    }
    #[cfg(not(feature = "encrypt"))]
    {
        let _ = id;
        anyhow::bail!("this bundle is encrypted, and {}", lore::crypt::NO_SUPPORT)
    }
}

/// The share key `lore export` should scrub under: none for a backup, a fresh one for `--share`,
/// or the one kept in `--share-key FILE`. A new key file is NOT written here — only once the
/// export has succeeded ([`save_new_share_key`]), so a refused export leaves no orphan key behind.
fn share_key_for(share: bool, file: Option<&Path>) -> anyhow::Result<Option<[u8; 32]>> {
    let fresh = || -> anyhow::Result<[u8; 32]> {
        let mut k = [0u8; 32];
        getrandom::fill(&mut k).map_err(|e| anyhow::anyhow!("no OS randomness for a share key: {e}"))?;
        Ok(k)
    };
    let Some(file) = file else {
        return if share { fresh().map(Some) } else { Ok(None) };
    };
    if !file.exists() {
        return fresh().map(Some);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(file)?.permissions().mode();
        if mode & 0o077 != 0 {
            eprintln!(
                "  ! {} is readable by others (mode {:o}); anyone who can read it can link every \
                 pseudonym in every bundle shared under it. chmod 600 it.",
                file.display(),
                mode & 0o777
            );
        }
    }
    let text = std::fs::read_to_string(file)
        .with_context(|| format!("reading share key {}", file.display()))?;
    parse_hex32(text.trim())
        .map(Some)
        .with_context(|| format!("{} is not a share key (64 hex characters)", file.display()))
}

/// Write a share key to a `--share-key` file that did not exist when the export began. Owner-only
/// from creation on Unix (0600, not chmod-ed after); elsewhere it gets the directory's default
/// permissions, which the message says.
fn save_new_share_key(file: &Path, key: &[u8; 32]) -> anyhow::Result<()> {
    let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    use std::io::Write as _;
    opts.open(file)
        .and_then(|mut f| writeln!(f, "{hex}"))
        .with_context(|| {
            format!(
                "the bundle was written, but its share key could not be saved to {} — shares to the \
                 same peer will not reuse its pseudonyms",
                file.display()
            )
        })?;
    if cfg!(unix) {
        eprintln!("created share key {} (owner-only) — keep it private", file.display());
    } else {
        eprintln!(
            "created share key {} — keep it private; restrict who can read it, this OS has no 0600",
            file.display()
        );
    }
    Ok(())
}

/// `lore export` — write a portable bundle.
#[allow(clippy::too_many_arguments)]
/// Write `path` only once `fill` has produced all of it: into a temporary file beside it, synced,
/// then renamed over `path`. A failed export — a refused share, a store error halfway through —
/// leaves whatever was at `path` before untouched, instead of truncated or half-written.
fn write_atomically<T>(
    path: &Path,
    fill: impl FnOnce(&mut std::io::BufWriter<std::fs::File>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    use std::io::Write as _;
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let name = path.file_name().with_context(|| format!("{} names no file", path.display()))?;
    let tmp = dir.join(format!(".{}.tmp-{}", name.to_string_lossy(), std::process::id()));
    let result = (|| {
        let file = std::fs::File::create(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        let mut w = std::io::BufWriter::new(file);
        let value = fill(&mut w)?;
        w.flush().with_context(|| format!("writing {}", tmp.display()))?;
        w.get_ref().sync_all().with_context(|| format!("syncing {}", tmp.display()))?;
        drop(w);
        std::fs::rename(&tmp, path)
            .with_context(|| format!("moving the finished bundle to {}", path.display()))?;
        Ok(value)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn cmd_export(
    out: Option<&Path>,
    scope: &str,
    with_vectors: bool,
    source: Option<String>,
    share: Option<[u8; 32]>,
    share_key_file: Option<&Path>,
    encrypt_to: &[String],
    since: Option<&str>,
    until: Option<&str>,
    since_tag: Option<&str>,
    until_tag: Option<&str>,
    repo: Option<&Path>,
    data_dir: &Path,
) -> anyhow::Result<()> {
    use lore::bundle::{self, ExportOptions, RangeClock, Scope};

    let scope = Scope::parse(scope)
        .with_context(|| format!("unknown scope `{scope}` — expected `all` or `authored`"))?;

    // Dates and tags are deliberately separate flags on separate clocks, and clap refuses the
    // combination. A tag range asks about the work ("what was decided while 4.2 was built"), a date
    // range asks about our records ("what did you hold in Q1") — and a decision made during the 4.2
    // window but indexed months later belongs in the first answer and not the second.
    let by_tag = since_tag.is_some() || until_tag.is_some();
    let range_clock = if by_tag { RangeClock::Content } else { RangeClock::Ingested };

    let (since_ms, until_ms) = if by_tag {
        let root = repo.map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
        let resolve = |rev: &str| -> anyhow::Result<lore::git::ResolvedRev> {
            let r = lore::git::resolve_rev(&root, rev)?;
            eprintln!("{rev} → {} ({})", &r.oid[..8.min(r.oid.len())], r.summary);
            Ok(r)
        };
        let s = since_tag.map(resolve).transpose()?.map(|r| r.time_ms);
        let u = until_tag.map(resolve).transpose()?.map(|r| r.time_ms);
        (s, u)
    } else {
        (
            since.map(|d| parse_day(d, false)).transpose()?,
            until.map(|d| parse_day(d, true)).transpose()?,
        )
    };

    if let (Some(s), Some(u)) = (since_ms, until_ms) {
        if s > u {
            anyhow::bail!(
                "the range starts after it ends, so it is empty — check the order of {}",
                if by_tag { "--since-tag / --until-tag" } else { "--since / --until" }
            );
        }
    }
    let store = open_for_read(data_dir)?;
    let opts =
        ExportOptions { scope, range_clock, since_ms, until_ms, with_vectors, source, share };

    // stdout when no path (or `-`), so `lore export | ssh host lore import` works.
    let to_stdout = out.is_none_or(|p| p.as_os_str() == "-");
    let manifest = if !encrypt_to.is_empty() {
        // Sealed: build the bundle in memory, encrypt, then write only ciphertext. Recipients are
        // parsed first, so a bad one fails before any work is done.
        let (manifest, bytes, recipients) = seal_bundle(&store, data_dir, &opts, encrypt_to)?;
        if to_stdout {
            use std::io::Write as _;
            let stdout = std::io::stdout();
            let mut w = stdout.lock();
            w.write_all(&bytes).context("writing the encrypted bundle")?;
            w.flush()?;
        } else {
            let path = out.expect("checked above");
            write_atomically(path, |w| {
                use std::io::Write as _;
                Ok(w.write_all(&bytes)?)
            })?;
        }
        eprintln!(
            "encrypted to {recipients} recipient(s) — only their identities can open it"
        );
        manifest
    } else if to_stdout {
        let stdout = std::io::stdout();
        let mut w = std::io::BufWriter::new(stdout.lock());
        bundle::export(&store, data_dir, &opts, &mut w)?
    } else {
        let path = out.expect("checked above");
        write_atomically(path, |w| bundle::export(&store, data_dir, &opts, w))?
    };

    if let (Some(key), Some(file)) = (share, share_key_file) {
        if !file.exists() {
            save_new_share_key(file, &key)?;
        }
    }

    // Everything human goes to stderr, so it never contaminates a piped bundle.
    let c = &manifest.counts;
    eprintln!(
        "exported scope `{}`: {} node(s), {} edge(s), {} vector slot(s), {} label(s){}",
        manifest.scope,
        c.nodes,
        c.edges,
        c.vectors,
        c.labels,
        if c.head { ", the trained head" } else { "" }
    );
    if let Some(p) = out.filter(|_| !to_stdout) {
        eprintln!("wrote {}", p.display());
    }
    if let Some(share) = &manifest.share {
        // Said here, to the person about to send it, and not only in the manifest the recipient
        // reads: the decision to forward a bundle is made on this side.
        let removed = if share.removed.is_empty() {
            "nothing matched".to_string()
        } else {
            share.removed.iter().map(|(k, n)| format!("{n} {k}")).collect::<Vec<_>>().join(", ")
        };
        eprintln!("scrubbed for sharing ({}): {removed}", share.profile);
        eprintln!("  ! {}", share.warning);
    }
    match &manifest.embedder {
        Some(id) => eprintln!(
            "vectors carried verbatim for embedder `{id}` — only importable under the same one"
        ),
        None => eprintln!(
            "vectors omitted (portable): the importer recomputes them with its own embedder"
        ),
    }
    eprintln!("note: {}", manifest.note);
    Ok(())
}

/// `lore import` — merge a bundle in.
fn cmd_import(
    file: Option<&Path>,
    dry_run: bool,
    graph_only: bool,
    identity: Option<&Path>,
    data_dir: &Path,
) -> anyhow::Result<()> {
    use lore::bundle::{self, ImportOptions};
    use std::io::Read as _;

    // Read and validate the whole bundle BEFORE opening the store for writing: a bad file should
    // not have cost anyone the write lock. Read as bytes first, so a sealed bundle is recognised
    // and opened in memory before anything tries to parse it.
    let bytes = match file {
        Some(p) if p.as_os_str() != "-" => {
            std::fs::read(p).with_context(|| format!("opening {}", p.display()))?
        }
        _ => {
            let mut b = Vec::new();
            std::io::stdin().lock().read_to_end(&mut b).context("reading stdin")?;
            b
        }
    };
    let bytes = open_bundle_bytes(bytes, identity)?;
    let parsed = bundle::read(&bytes[..]).context("reading the bundle")?;

    let m = &parsed.manifest;
    let created = chrono::DateTime::from_timestamp_millis(m.created_ms)
        .map(|d| d.to_rfc3339())
        .unwrap_or_else(|| m.created_ms.to_string());
    outln!("bundle    format v{} · written by lore {} · {created}", m.bundle_format, m.lore_version);
    outln!("scope     {} — {} node(s), {} edge(s), {} label(s){}",
        m.scope, m.counts.nodes, m.counts.edges, m.counts.labels,
        if m.counts.head { ", a trained head" } else { "" });
    if let Some(src) = &m.source {
        outln!("source    {src}   (as stated by the sender — not verified)");
    }
    if let Some(share) = &m.share {
        // The recipient is who decides whether to forward it on, so they are told what the scrub
        // did and could not do — the same words the sender saw.
        let removed: Vec<String> = share.removed.iter().map(|(k, n)| format!("{n} {k}")).collect();
        outln!("shared    scrubbed by the sender ({}): {}", share.profile,
            if removed.is_empty() { "nothing matched".into() } else { removed.join(", ") });
        outln!("          {}", share.warning);
    }
    if parsed.skipped > 0 {
        outln!("WARNING   {} line(s) could not be parsed and will be ignored", parsed.skipped);
    }
    outln!("note      {}", m.note);
    outln!();

    // A dry run only reads, so it can use a snapshot and never contends for the write lock.
    let mut store = if dry_run { open_for_read(data_dir)? } else { Store::open_auto(data_dir)?.into() };
    let report = bundle::import(
        &mut store,
        data_dir,
        &parsed,
        &ImportOptions { dry_run, graph_only },
    )?;

    let g = &report.graph;
    let verb = if dry_run { "would add" } else { "added" };
    outln!(
        "{verb}    {} new node(s), {} already known · {} new edge(s), {} already known",
        g.nodes_new, g.nodes_existing, g.edges_new, g.edges_existing
    );
    if g.vectors_carried > 0 {
        outln!("vectors   {} adopted from the bundle (same embedder)", g.vectors_carried);
    }
    if g.vectors_reembedded > 0 {
        outln!("vectors   {} recomputed with this store's embedder", g.vectors_reembedded);
    }
    if report.vectors_rebased {
        outln!("          (the bundle's own vectors were from a different embedder, so they were discarded)");
    }
    if report.labels_added > 0 {
        outln!("labels    {} {}", report.labels_added, if dry_run { "would be recorded" } else { "recorded" });
    }
    if report.head_installed {
        outln!(
            "head      {} — `LORE_INTENT_ROUTING=1` to use it",
            if dry_run { "would be installed" } else { "installed" }
        );
    }
    if let Some(why) = &report.head_skipped {
        outln!("head      SKIPPED — {why}");
    }

    if dry_run {
        outln!("\n--dry-run: nothing was written. Re-run without it to apply.");
        return Ok(());
    }

    store.save()?;
    if g.is_noop() {
        outln!("\nnothing new — this graph already knew everything in the bundle.");
    } else {
        outln!("\ncheckpointed into {}", data_dir.display());
    }
    Ok(())
}

/// One live round-trip against the configured System-1 server (`lore intent status --probe`).
///
/// Split out so the `status` arm reads the same in both builds: without the feature there is no
/// client to probe with, which is a configuration answer rather than a failure.
#[cfg(feature = "systemone")]
fn probe_systemone() -> anyhow::Result<String> {
    let cfg = lore::systemone::SystemOneConfig::from_env()
        .map_err(|why| anyhow::anyhow!("{why}"))?;
    let describe = cfg.describe();
    let model = lore::systemone::SystemOneClient::new(cfg).probe()?;
    Ok(format!("OK — server answered as `{model}` ({describe})"))
}

#[cfg(not(feature = "systemone"))]
fn probe_systemone() -> anyhow::Result<String> {
    anyhow::bail!("this binary was built without --features systemone, so there is nothing to probe")
}

/// `lore intent <...>` — inspect and train the router.
fn cmd_intent(cmd: IntentCmd) -> anyhow::Result<()> {
    use lore::intent::{
        self, append_label, head_path, labels_path, read_labels, training_samples, Label,
        OnboardHead, Router, TrainConfig,
    };

    match cmd {
        IntentCmd::Status { data_dir, probe } => {
            outln!("intent routing: {}", if intent::routing_enabled() {
                "ON (LORE_INTENT_ROUTING)"
            } else {
                "off — set LORE_INTENT_ROUTING=1 to rank by intent, or pass `lore ask --intent <i>`"
            });
            outln!("System-1 provider: {}", lore::systemone::status());
            if probe {
                match probe_systemone() {
                    Ok(msg) => outln!("probe:             {msg}"),
                    Err(e) => outln!("probe:             FAILED — {e}"),
                }
            }

            let head = OnboardHead::load(&head_path(&data_dir));
            match &head {
                Ok(h) => outln!(
                    "onboard head:      trained on {} labels over {} classes ({}), embedder {}, dim {}",
                    h.trained_on,
                    h.classes.len(),
                    h.classes.join("/"),
                    h.embedder,
                    h.dim
                ),
                Err(_) => outln!(
                    "onboard head:      none yet — label some queries, then `lore intent train`"
                ),
            }

            let labels = read_labels(&data_dir).unwrap_or_default();
            outln!("labels:            {} at {}", labels.len(), labels_path(&data_dir).display());

            outln!("\nSystem-1 providers with presets (any other server on the same");
            outln!("`POST /v1/systemone` endpoint works via LORE_SYSTEMONE_ENDPOINT):");
            for p in lore::systemone::PRESET_PROVIDERS {
                outln!(
                    "  {:<10} {:<42} key {:<9} model {}",
                    p.id(),
                    p.default_endpoint().unwrap_or("-"),
                    if p.requires_key() { "required" } else { "optional" },
                    p.default_model().unwrap_or("-")
                );
            }

            outln!("\nintents:");
            for i in intent::Intent::ALL {
                outln!("  {:<15} {}", i.as_str(), i.describe());
            }
            Ok(())
        }

        IntentCmd::Classify { query, data_dir, json } => {
            let store = open_for_read(&data_dir)?;
            let qv = store.embed_query(&query);
            let embedder = store.embedder_id();

            // Show every tier, not just the winner: that is what makes a surprising ranking
            // diagnosable rather than mysterious.
            let heur = intent::heuristic(&query);
            let routed = Router::from_env(&data_dir).classify(&query, Some(&qv), &embedder);
            let plan = routed.plan();

            if json {
                outln!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "query": query,
                        "intent": routed.intent.as_str(),
                        "confidence": routed.confidence,
                        "routed_by": routed.by,
                        "heuristic": { "intent": heur.intent.as_str(), "confidence": heur.confidence },
                        "plan": {
                            "semantic": plan.weights.semantic,
                            "recency": plan.weights.recency,
                            "graph_seed": plan.weights.graph_seed,
                            "lexical_base": plan.weights.lexical_base,
                            "centrality": plan.weights.centrality,
                            "expand_seeds": plan.expand_seeds,
                            "pool_at_k8": plan.pool(8),
                        },
                    }))?
                );
                return Ok(());
            }

            outln!("query:      {query}");
            outln!("intent:     {} (confidence {:.2}, via {})", routed.intent, routed.confidence, routed.by);
            outln!("            {}", routed.intent.describe());
            if routed.by != "heuristic" {
                outln!("heuristic:  {} ({:.2}) — what the deterministic floor would have said",
                    heur.intent, heur.confidence);
            }
            outln!(
                "plan:       semantic {:.2} · recency {:.2} · graph {:.2} · lexical {:.2} · centrality {:.2}",
                plan.weights.semantic,
                plan.weights.recency,
                plan.weights.graph_seed,
                plan.weights.lexical_base,
                plan.weights.centrality
            );
            outln!("            expand {} seeds · pool {} at k=8", plan.expand_seeds, plan.pool(8));
            if !intent::routing_enabled() {
                outln!("\nnote: LORE_INTENT_ROUTING is off, so `lore ask` still runs the baseline plan.");
            }
            Ok(())
        }

        IntentCmd::Label { query, intent: tag, data_dir } => {
            let parsed = parse_intent(&tag)?;
            append_label(
                &data_dir,
                &Label {
                    query: query.clone(),
                    intent: parsed.as_str().to_string(),
                    ts_ms: chrono::Utc::now().timestamp_millis(),
                    source: "manual".to_string(),
                },
            )?;
            let n = read_labels(&data_dir).unwrap_or_default().len();
            outln!("labelled `{query}` as {parsed} ({n} label(s) total)");
            outln!("next: `lore intent train` once at least 2 intents have labels.");
            Ok(())
        }

        IntentCmd::Train { data_dir, epochs, lr, dry_run } => {
            let store = open_for_read(&data_dir)?;
            let labels = read_labels(&data_dir)?;
            if labels.is_empty() {
                anyhow::bail!(
                    "no labels at {} — record some with `lore intent label \"<query>\" <intent>`",
                    labels_path(&data_dir).display()
                );
            }
            let samples = training_samples(&labels, |q| store.embed_query(q));
            let cfg = TrainConfig { epochs, lr, ..TrainConfig::default() };
            let head = OnboardHead::train(&store.embedder_id(), store.embedder_dim(), &samples, &cfg)?;

            // Training accuracy is the honest number to print here: it is a fit report, NOT a
            // generalization estimate, and on a few dozen labels it will look flattering. The
            // held-out figure is the release gate (PLAN.md §5.4 J7), measured separately.
            let correct = samples
                .iter()
                .filter(|(v, want)| {
                    head.predict(&store.embedder_id(), v).map(|(got, _)| got == *want).unwrap_or(false)
                })
                .count();
            outln!(
                "fitted {} labels over {} classes ({}) — training accuracy {}/{}",
                head.trained_on,
                head.classes.len(),
                head.classes.join("/"),
                correct,
                samples.len()
            );
            outln!("(training accuracy is a fit report, not a generalization estimate)");

            if dry_run {
                outln!("--dry-run: head not written");
                return Ok(());
            }
            let path = head_path(&data_dir);
            head.save(&path)?;
            outln!("wrote {}", path.display());
            outln!("enable it with LORE_INTENT_ROUTING=1 (or `lore ask --intent <i>` to force a plan).");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_failed_export_leaves_the_previous_bundle_untouched() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.lorebundle");
        std::fs::write(&path, b"the previous bundle").unwrap();

        let r: anyhow::Result<()> = super::write_atomically(&path, |w| {
            w.write_all(b"half a new bun")?;
            anyhow::bail!("the share was refused")
        });
        assert!(r.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"the previous bundle");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "no temporary file left");

        super::write_atomically(&path, |w| Ok(w.write_all(b"the new bundle")?)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"the new bundle");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    use super::*;

    #[test]
    fn the_session_end_hook_merges_and_never_clobbers() {
        let cmd = "lore index --source all --repo /r --data-dir .lore";
        // Fresh file.
        let out = merge_claude_hook("", cmd).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["hooks"]["SessionEnd"][0]["hooks"][0]["command"], cmd);

        // Existing settings survive intact, and a second install is a no-op rather than a
        // duplicate hook.
        let existing = r#"{"model":"opus","hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"echo hi"}]}]}}"#;
        let merged = merge_claude_hook(existing, cmd).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(v["model"], "opus", "unrelated settings are preserved");
        assert_eq!(v["hooks"]["SessionEnd"].as_array().unwrap().len(), 2, "the other hook stays");
        assert!(merge_claude_hook(&merged, cmd).unwrap().is_none(), "installing twice is a no-op");

        // A Windows repo path is all backslashes (canonicalize gives the `\\?\C:\…` form), and
        // JSON escapes every one of them. Matching against the serialized text missed the entry
        // and appended a duplicate hook on every `install-hooks` run.
        let win = r"lore index --source all --repo \\?\C:\Users\me\proj --data-dir .lore";
        let once = merge_claude_hook("", win).unwrap().unwrap();
        assert!(
            merge_claude_hook(&once, win).unwrap().is_none(),
            "installing twice with a Windows path is a no-op"
        );

        // A hook someone hand-edited, or wrote without the `hooks` wrapper, still counts as
        // installed — the idempotency check must not get stricter than it was.
        let flat = format!(r#"{{"hooks":{{"SessionEnd":[{{"type":"command","command":"{cmd}"}}]}}}}"#);
        assert!(merge_claude_hook(&flat, cmd).unwrap().is_none(), "a flat entry is recognised");
        let wrapped = format!(
            r#"{{"hooks":{{"SessionEnd":[{{"hooks":[{{"type":"command","command":"{cmd} || true"}}]}}]}}}}"#
        );
        assert!(
            merge_claude_hook(&wrapped, cmd).unwrap().is_none(),
            "a wrapped command counts as installed"
        );

        // Anything we cannot parse or cannot merge into is refused, never rewritten.
        assert!(merge_claude_hook("{not json", cmd).is_err());
        assert!(merge_claude_hook("[1,2,3]", cmd).is_err());
        assert!(merge_claude_hook(r#"{"hooks":{"SessionEnd":"nope"}}"#, cmd).is_err());
    }

    fn ctx(canon: &Path) -> RepoCtx {
        RepoCtx { path: canon.to_path_buf(), canon: canon.to_path_buf(), timeline: None, history: 0 }
    }

    fn ids(cs: &[Box<dyn SessionSource>]) -> Vec<&'static str> {
        cs.iter().map(|c| c.id()).collect()
    }

    #[test]
    fn source_all_expands_to_every_connector() {
        let all = resolve_connectors(&["all".to_string()]).unwrap();
        assert_eq!(ids(&all), ids(&ingest::registry()), "`all` is the whole registry");
        assert!(all.len() >= 3, "claude_code + codex + aider ship today");
        // case-insensitive, and wins even when mixed with explicit ids
        let mixed = resolve_connectors(&["codex".into(), "ALL".into()]).unwrap();
        assert_eq!(ids(&mixed), ids(&all));
    }

    #[test]
    fn explicit_sources_keep_order_and_dedupe() {
        let cs = resolve_connectors(&["codex".into(), "claude_code".into()]).unwrap();
        assert_eq!(ids(&cs), vec!["codex", "claude_code"], "user order is preserved");
        // A repeated id must not ingest the same transcripts twice.
        let dup = resolve_connectors(&["aider".into(), "aider".into(), "codex".into()]).unwrap();
        assert_eq!(ids(&dup), vec!["aider", "codex"]);
    }

    #[test]
    fn unknown_source_names_the_valid_ids() {
        // `Vec<Box<dyn SessionSource>>` isn't Debug, so unwrap_err() doesn't apply here.
        let err = match resolve_connectors(&["cursor".to_string()]) {
            Ok(_) => panic!("an unknown connector id must be rejected, not silently skipped"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("cursor"), "echoes what was passed: {err}");
        assert!(err.contains("claude_code") && err.contains("all"), "lists the options: {err}");
    }

    #[test]
    fn sessions_path_is_refused_only_for_several_connectors() {
        // The ordinary single-file case must keep working.
        assert!(check_sessions_scope(true, &["claude_code"]).is_ok());
        // No --sessions: any number of connectors is fine (that's the point of --source all).
        assert!(check_sessions_scope(false, &["claude_code", "codex", "aider"]).is_ok());

        let err = match check_sessions_scope(true, &["claude_code", "codex"]) {
            Ok(()) => panic!("one transcript path cannot be parsed by two connectors"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("claude_code, codex"), "names the offenders: {err}");
    }

    #[test]
    fn known_ids_comes_from_the_registry() {
        // Hardcoding the list is how error messages start lying once a connector is added.
        let ids = known_ids();
        for c in ingest::registry() {
            assert!(ids.contains(c.id()), "`{}` missing from {ids:?}", c.id());
        }
    }

    #[test]
    fn most_specific_repo_wins_over_an_enclosing_one() {
        // /root and /root/nested both crunched, no intervening .git: a session in the nested
        // dir must anchor to the nested repo, not inherit the outer repo's HEAD.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let nested = root.join("nested");
        std::fs::create_dir_all(nested.join("src")).unwrap();

        let repos = [ctx(&root), ctx(&nested)];
        let picked = most_specific_repo(&nested.join("src"), &repos).unwrap();
        assert_eq!(picked.canon, nested, "longest matching path wins");

        // Order must not matter.
        let reversed = [ctx(&nested), ctx(&root)];
        assert_eq!(most_specific_repo(&nested.join("src"), &reversed).unwrap().canon, nested);

        // A dir under the outer repo only still anchors to the outer repo.
        assert_eq!(most_specific_repo(&root, &repos).unwrap().canon, root);
    }

    #[test]
    fn a_session_outside_every_repo_is_never_anchored() {
        // The provenance wedge depends on never stamping a commit we can't justify.
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let repos = [ctx(&a.path().canonicalize().unwrap())];
        assert!(most_specific_repo(&b.path().canonicalize().unwrap(), &repos).is_none());
        assert!(most_specific_repo(&a.path().canonicalize().unwrap(), &[]).is_none());
    }

    #[test]
    fn a_nested_repo_with_its_own_git_is_not_anchored_to_the_outer() {
        // Submodule / inner worktree: same_git_tree rejects it, so an outer --repo must not
        // claim it even though the path is a prefix.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let inner = root.join("vendor/inner");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::create_dir(inner.join(".git")).unwrap();
        assert!(most_specific_repo(&inner, &[ctx(&root)]).is_none());
    }

    #[test]
    fn same_git_tree_exact_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        assert!(same_git_tree(&root, &root));
    }

    #[test]
    fn same_git_tree_plain_subdir() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let sub = root.join("crate/src");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(same_git_tree(&sub, &root));
    }

    #[test]
    fn same_git_tree_rejects_nested_git_dir() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let nested = root.join("vendor/inner");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir(nested.join(".git")).unwrap();
        assert!(!same_git_tree(&nested, &root));
    }

    #[test]
    fn same_git_tree_rejects_nested_git_file() {
        // git worktrees use a `.git` file (not dir) pointing back to the main worktree.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let nested = root.join("worktrees/feat");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join(".git"), "gitdir: ../../.git/worktrees/feat\n").unwrap();
        assert!(!same_git_tree(&nested, &root));
    }

    #[test]
    fn same_git_tree_rejects_outside_path() {
        let root_dir = tempfile::tempdir().unwrap();
        let other_dir = tempfile::tempdir().unwrap();
        let root = root_dir.path().canonicalize().unwrap();
        let other = other_dir.path().canonicalize().unwrap();
        assert!(!same_git_tree(&other, &root));
    }
}
