# loregraph operations runbook

Running, backing up, upgrading, and debugging `lore`. It is a **single binary +
one local `--data-dir`** — no database server, no container, no sidecar. The
core operational fact: **the graph is a derived artifact.** The transcripts
(`~/.claude/projects`, `~/.codex/sessions`, `.aider.chat.history.md`) and the
repo remain the source of truth, are only ever read, and `lore index` is
idempotent — so the worst case for any store problem is "re-index into a fresh
dir". Internals (commit protocol, graph model) live in
[`ARCHITECTURE.md`](../ARCHITECTURE.md); measured numbers in
[`BENCHMARKS.md`](../BENCHMARKS.md).

## What the state is — `--data-dir` layout

Everything `lore` persists lives under one directory (default `.lore`,
see [CONFIG.md](./CONFIG.md)):

```text
.lore/
├── graph.redb   # the committed base: nodes / edges / vectors (raw f32) / meta (embedder id+dim)
│                #   + cursors (per-transcript read state: offset + content fingerprint)
├── wal.log      # CRC-framed WAL tail — [u32 len][u32 crc32][record] per mutation
└── inbox/       # notes written by read-only processes, same framing; each segment is
                 #   published whole (temp file → rename), drained by the next writer and
                 #   then deleted (absent when nothing is pending)
```

Write path (`lore index`, MCP `memory.note`): mutations are appended to
`wal.log` and **fsynced — that is the ACK boundary** — then applied in memory.
A checkpoint (`Store::save`, end of `lore index`) folds everything into
`graph.redb` in one ACID transaction and only then truncates the WAL — so after
a clean index, `wal.log` is 0 bytes and `graph.redb` is the whole graph.

### Crash recovery semantics

On every open (`serve`, `ask`, `index`, `mcp` all open the same store):

1. The graph is rebuilt from `graph.redb` (the committed base).
2. The `wal.log` tail is replayed. Replaying records that were already
   checkpointed is harmless — every upsert is content-addressed and idempotent.
3. A torn/corrupt final WAL frame (crash mid-append) stops replay at the last
   intact record; that final, never-ACKed mutation is the only thing a crash
   can lose. A *present but unreadable* WAL is an error, not a silent skip.
4. The vector index is rehydrated from the redb `vectors` table (rebuilt in
   memory — HNSW too, when built with `index-hnsw`).

## Deploy / run

```bash
lore index --sessions ~/.claude/projects --repo . --data-dir /var/lib/lore   # build / refresh
lore serve --addr 127.0.0.1:7700 --data-dir /var/lib/lore                    # canvas + API
```

- **One writer at a time; readers do not hold the lock.** redb's lock is
  exclusive for a writer, so only one `lore index` / `lore watch` / read-write
  `lore mcp` may hold a data-dir at a time (a second gets `Access is denied.
  (os error 5)` on Windows, `Database already open` on Linux). The read-only
  commands — `ask`, `context`, `serve`, and `mcp --read-only` — rehydrate and then
  **release** the lock, so any number of them coexist with each other *and* with a
  writer. `lore watch` opens per tick for the same reason.
- **Live refresh, per surface.** A read-only server notices when the writer has
  moved on and re-reads its snapshot (the MCP server does this before each tool
  call), so its memory is no longer frozen at process start. A read-write server
  still needs a restart to pick up another process's work — but nothing else has
  to stop for `lore index` to run.
- **A read-only server can still take notes.** `memory.note` is fsynced to
  `inbox/<pid>-<nonce>.log` and folded into the store by the next writer
  (`lore index`, or a `lore watch` tick). Nothing is lost and nothing blocks.
- `serve` is stateless beyond the store; Ctrl-C shuts it down gracefully. Run it
  under any supervisor.
- Refresh pattern: `lore index` is idempotent, content-addressed **and
  incremental** — unchanged transcripts are skipped on a content fingerprint and
  a transcript that grew is read from where the last run stopped, so a
  `SessionEnd` / post-commit hook re-running it costs close to nothing.
  `lore install-hooks [--git]` writes those hooks; `lore watch` is the polling
  alternative.
- Container image: see [`docs/DOCKERHUB.md`](./DOCKERHUB.md) and the
  [`Dockerfile`](../Dockerfile)s.

## Backup & restore

- The unit to snapshot is the **whole `--data-dir`** (`graph.redb` + `wal.log`
  together). Cleanest: stop the process (or just after `lore index` completes,
  when the WAL is empty) and copy the directory. Restore = put it back.
- A point-in-time filesystem snapshot of a live dir behaves like crash
  recovery (above): everything ACKed up to the snapshot survives.
- **The cheap alternative is a rebuild**: the graph is derived, so
  `lore index` over the same transcripts + repo reproduces it — *except* for the
  three things nothing can rebuild: MCP `memory.note` entries, the intent labels
  in `intent/labels.jsonl`, and the trained head in `intent/head.json`.
- **To move a graph to another machine or person, use a bundle, not a directory
  copy**: `lore export --out g.lorebundle` / `lore import g.lorebundle`. A
  directory copy is byte-level and version-locked; a bundle is a documented
  format that **merges** into an existing graph (content-addressed upsert, so
  re-importing is a no-op) and re-derives embeddings under the receiver's own
  embedder. `lore export --scope authored` carries just the un-rebuildable part.
  See [CONFIG.md § `lore export` / `lore import`](./CONFIG.md#lore-export).
- **Moving your own memory to a new machine**: `lore export --with-vectors
  --encrypt-to <the new machine's recipient>` on the old one, `lore import
  --identity` on the new one (README §3f). The new machine answers exactly as
  the old one did: same recall, same intent labels, the same trained head
  (`tests/machine_move.rs`). What does not travel: the transcript files and the
  old machine's read cursors (the new machine re-reads anything it is pointed at;
  ingest is idempotent), and deletions (a merge is a union). `lore index --full`
  on the new machine keeps what was imported. A bundle from the 0.3.0 release
  imports whole; `tests/fixtures/lore-0.3.0-bundle.jsonl` holds that promise.

## Deleting memory

- `lore forget <id>` removes a node, its vector and its incident edges, durably. `--dry-run`
  first; `--yes` to commit. See
  [CONFIG.md § `lore forget`](./CONFIG.md#lore-forget) for the flags and the scope limits.
- **It governs this store only.** A derived node comes back on `lore index --full` over the same
  transcript or repo; a hand-written note does not come back at all. A bundle you already exported
  is a copy and is not reached.
- **Reclaiming space:** the node, edge and vector rows go at the next checkpoint. The in-memory
  edge vector is not compacted (its indices are load-bearing), so a store that has seen many
  deletions reclaims that last slack on the next `lore index --full` into a fresh `--data-dir`.
### Retention sweeps

- `lore retention --max-age-days N` is the scheduled form, built on `forget`. `--dry-run` first;
  `--yes` to commit. Safe to run from cron: a sweep that removes nothing writes nothing.
- **Choose the clock deliberately.** `--clock held` (the default) measures how long *this store has
  had* the data — what a retention clause normally means. `--clock content` measures how old the
  thing it describes is. They disagree whenever an old transcript is indexed late, and under
  `content` a backfill can be swept the same day it is learned. The command prints which clock it
  used, so check your cron output if you are unsure which you configured.
- **Hand-written notes are spared** unless you pass `--include-notes`, and the count of skipped
  notes is printed. Nothing can rebuild them.
- **Nodes with no usable timestamp are kept** and counted; `--sweep-undated` treats them as expired.
  Choose rather than inherit: keeping risks holding data past a limit, sweeping risks deleting
  memory well inside it.
- **It does not cascade.** Each node is judged on its own age, so sweeping a session whose turns are
  newer leaves those turns without their session edge. Deleting a whole scope is a different
  operation and is not this.
- `--kind <tag>` narrows the sweep — repeat it for several. An unknown kind is an error, not an
  ignored argument.

## Running a daemon

`lore daemon` gives one process ownership of a data dir; `lore ask` finds it automatically.

```sh
lore daemon --data-dir .lore                 # read-only (default)
lore daemon --allow-write --data-dir .lore
```

Two deployments, and the difference is the redb lock:

| | Holds the write lock | `lore index` alongside | Serves notes |
|---|---|---|---|
| default (read-only) | no | **yes** | no |
| `--allow-write` | yes | no | yes |

The read-only shape is what a swarm wants: many agents reading, one external writer indexing, and
clients seeing fresh memory because the daemon refreshes a stale snapshot per request.

**Authorization is the socket's mode.** It lives at `<data-dir>/lore.sock`, owner-only (`0600`) —
the same protection as the graph file beside it. There is no port, no address and nothing for the
network to reach. `lore ask` falls back to reading the store directly if no daemon is running.

## Exposing the canvas

`lore serve`'s routes are **unauthenticated**. Off loopback that publishes every decision and every
hand-written note to whoever can reach the port, so a non-loopback `--addr` is refused unless you
also pass `--expose`, and warns on every start when you do. Prefer `lore daemon` for anything that is
not a browser on the same machine.

## Upgrade

- Stop `lore`, swap the binary, restart. A `format_version` **is** stamped in the
  `meta` table and a store written by a *newer* binary is refused rather than
  misread — but there is **no forward-migration promise at PoC**: an older store
  a new binary cannot read is re-indexed, not migrated
  (see [CONFIG.md § Data-format & compatibility](./CONFIG.md#data-format--compatibility)).
  The **bundle** format (`lore export`) is versioned separately and is the
  cross-version path: a bundle from an older `lore` imports into a newer one.
- If a new binary refuses a store (e.g. the pre-raw-f32 vector-blob error, or
  an embedder-mismatch error), the sanctioned path is the one in the error
  message: **re-run `lore index` into a fresh `--data-dir`**. Keep the old dir
  until the new one answers `lore ask` correctly; then delete it.
- Rollback = the old binary + the old data-dir (or a re-index).

## Monitoring

`lore serve` logs via `tracing` to stderr; there is no metrics endpoint
(label: planned — this is a PoC).

| Signal | How | Alert on |
|---|---|---|
| liveness | `curl -fs localhost:7700/healthz` → `ok` | non-200 |
| graph actually has content | `curl -s 'localhost:7700/v1/graph?limit=1'` — non-empty `nodes` | empty after an index that should have found sessions |
| index freshness | re-run `lore index`; it prints `graph: N nodes, M edges, K embeddings` | N not growing while agents are active |
| disk | data-dir size | grows with transcript volume; measured ~5 KB/node on disk (see [`BENCHMARKS.md`](../BENCHMARKS.md)) |

## Troubleshooting (symptom → cause → fix)

**`Error: the store at … is held read-write by another process` / `Access is denied. (os error 5)` (Windows) / `Database already open` (Linux)**
Another `lore` process holds the data-dir's **write** lock — a `lore index`, a
`lore watch`, or a read-write `lore mcp`. Opens already retry briefly, so this
means a genuinely long-lived holder, not a passing overlap. Either stop it
(`Stop-Process -Name lore` / `pkill lore`), or use a command that does not need
the write lock: `ask` / `context` / `serve` already avoid it, and a swarm of
agents should run `lore mcp --read-only`. The same stray process holds
`lore.exe` open on Windows, making `cargo build` fail with os error 5.

**A note taken by a read-only agent is not visible to the others**
Expected until a writer drains it: it is durable in `inbox/<ms>-<pid>-<nonce>.log` and lands
in the graph on the next `lore index` or `lore watch` tick, at which point every
reader picks it up on its next snapshot refresh. If `inbox/` is growing, no
writer is running.

**`memory.context` returns "No memory recorded for this scope yet"**
The brief is scoped to a repo, and no session in the store ran in that one. Check
the scope it resolved (the first line of the brief) against
`lore ask "…" --json`'s provenance, and pass `--repo`/`repo` explicitly. A
brief scoped to a repo you *have* indexed but never chatted in is correct and
empty — the decisions live under the directory the agent actually ran in.

**`note: graph is empty — run \`lore index\` first.` from `lore serve`**
The data-dir you served isn't the one you indexed (the default is `.lore` in
the *current* directory). Pass the same `--data-dir` to every subcommand.

**`(no semantic index — lexical fallback; set LORE_EMBED_BACKEND=static + LORE_EMBED_MODEL for real embeddings)` on stderr from `lore ask`**
The store has no usable vectors for this query, so recall degraded to a lexical
scan (`"degraded": true` in `--json` / `/v1/search`). Results still work, just
rank worse. Re-index with a semantic embedder if you want better ranking.

**`Error: this store was indexed with embedder \`X\` (dim N), but the active embedder is \`Y\` …`**
`LORE_EMBED_BACKEND`/`LORE_EMBED_MODEL` changed since the store was built.
Mixing vector spaces would silently break recall, so `lore` refuses. Either
restore the original env, or re-run `lore index` into a fresh `--data-dir`.

**`Error: unknown LORE_EMBED_BACKEND "…" (expected: hash | static | localmodel | neural)`** /
**`… needs LORE_EMBED_MODEL=<vectors.txt>`** /
**`LORE_EMBED_BACKEND=neural requires building with \`--features neural\``**
The embedder env is half-configured. See the env table in
[CONFIG.md](./CONFIG.md#environment-variables).

**`Error: vector blob is N bytes (not a multiple of 4) — this store predates the raw-f32 vector format`**
An old-format store under a new binary. Re-run `lore index` into a fresh
`--data-dir` (the transcripts are the source of truth; nothing is lost).

**`connector \`claude_code\`: discovered 0 transcript file(s)` from `lore doctor`**
Discovery found nothing under `~/.claude/projects` (resolved via
`HOME`/`USERPROFILE`). Is the agent installed, and has a session actually run?
For aider, discovery scans the **current directory** (+ `LORE_AIDER_DIR`) for
`.aider.chat.history.md` — run it from the repo root.

**`! skipped <file>: …` lines during `lore index`**
That transcript failed to parse and was skipped; everything else ingested.
Connectors are deliberately lenient (unrecognized records become `Unknown`
turns), so a hard skip usually means a truncated/non-transcript file. Re-run
with the file removed, or file an issue with the (redacted) first lines.

**Recall surfaces junk short symbols (`ts`, `diff`) above real decisions**
Known PoC behavior of the default `hash` embedder (lexical token-bag — no
synonyms, weak ranking). The provenance + graph structure are the wedge, not
default-embedder ranking. Use `LORE_EMBED_BACKEND=static` with a local vectors
file (or the `neural` feature) and re-index.

**`lore … | head -3` prints nothing, or used to panic with `failed printing to stdout: Broken pipe`**
Fixed in 0.3.0 and pinned by `tests/broken_pipe.rs`. Rust ignores `SIGPIPE`, so
when the reader of a pipe exits first (`head`, a `less` you quit on the first
page) the next write returns `EPIPE`, and `println!` **panics** on that — a
backtrace that looks like a crash in loregraph for what is ordinary shell usage.
Every human-output path now prints through `lore::out` instead: the first closed
pipe stops further writes and the process exits **0, silently**, the way `head`
itself does. Output you *do* see is byte-for-byte what it always was; output past
the point the reader left is simply not written. Two stdout paths deliberately
stay outside this — `lore mcp`'s stdout is the JSON-RPC transport, and
`lore export`'s is the bundle — but a closed reader still exits 0 for both.
If you instead want a hard failure when a consumer goes away, check the exit
status of the *reader*, not of `lore`.

**Session shows `commit —` (no commit) in results**
Commit anchoring only happens when `lore index` ran with `--repo` **and** the
session's working directory is inside that repo's git tree (nested
repos/worktrees are deliberately excluded — stamping them would be false
provenance). Sessions from other directories keep `commit: null` honestly.

## Security posture

- **Listens:** nothing by default. `lore serve` binds `127.0.0.1:7700`
  (loopback) unless `--addr` says otherwise; `lore mcp` is stdio only — no
  socket at all (the hosted/HTTP MCP transport is a design target, not built).
- **Authn/z: none — by design.** The HTTP API is unauthenticated but
  **read-only** (every route is GET); the only write anywhere is the MCP
  `memory.note` tool, which rides the local-process trust boundary. The threat
  model is your own machine / a trusted LAN at most. To expose the canvas
  wider, put a reverse proxy with authn + TLS in front of `:7700` — `lore`
  itself does no TLS.
- **What the data is:** your chat transcripts, distilled — treat the data-dir
  like the transcripts themselves. Secrets are **redacted on ingest**
  (`<redacted:kind:hash>` placeholders, [`src/redact.rs`](../src/redact.rs))
  before anything is persisted, embedded, or hashed — including MCP notes —
  but redaction is pattern-based, not a guarantee; protect the data-dir with
  filesystem permissions / volume encryption anyway.
- **Network egress: none in the default build.** Ingest reads local files
  read-only; embeddings are local. The only optional egress is the BYO-LLM
  extractor (`--features byo-llm` + `LORE_LLM_*` env): candidate turn text is
  sent to *your* configured endpoint; the key is read from the environment at
  call time and never logged or persisted.
- The default build is pure-Rust/static with zero Python/C/ML deps — the
  supply-chain surface is the Cargo lockfile.
