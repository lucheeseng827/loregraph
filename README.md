<img src="docs/images/loregraph-logo.svg" alt="" width="72">

# loregraph

**loregraph** turns the chat transcripts your AI coding agents already write to disk into a
memory graph of what was decided and built, with every memory cited to the session it came
from and the commit that was HEAD when that session ran. One static Rust binary, `lore`,
builds the graph and serves it three ways: a command line, an HTTP API with a canvas in the
browser, and an MCP server your agent queries itself.

[![License: Apache-2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)
[![Release](https://img.shields.io/github/v/release/lucheeseng827/loregraph?sort=semver)](https://github.com/lucheeseng827/loregraph/releases)
[![crates.io](https://img.shields.io/crates/v/loregraph)](https://crates.io/crates/loregraph)
[![Docker pulls](https://img.shields.io/docker/pulls/mancube/loregraph)](https://hub.docker.com/r/mancube/loregraph)
[![Image size](https://img.shields.io/docker/image-size/mancube/loregraph?sort=semver&label=image)](https://hub.docker.com/r/mancube/loregraph)
[![Platforms](https://img.shields.io/badge/platform-linux%20%7C%20macOS%20%7C%20windows-informational)](https://github.com/lucheeseng827/loregraph/releases)

![The loregraph canvas replaying a repository's history: a timeline slider across nine days with bars coloured by agent, the memory graph as of 6 November with sessions ringed in their agent's colour, a card for the current commit, and an overview panel totalling commits, files touched, lines added, authors and each agent's models.](docs/images/canvas-timeline.png)

<sub>`lore serve`: the memory graph on a canvas, replayed over time, every node tied to the
session and commit it came from. More in [What it looks like](#what-it-looks-like).</sub>

**Current release: 0.4.1.** Binaries for Linux, macOS and Windows, the
[`loregraph`](https://crates.io/crates/loregraph) crate, a Homebrew formula and a distroless
image ([`mancube/loregraph`](https://hub.docker.com/r/mancube/loregraph)). `main` may be ahead
of the release; [`CHANGELOG.md`](./CHANGELOG.md) says what each release holds. The brand name
`loregraph` (binary `lore`) is in public use on crates.io and GitHub; a formal trademark
clearance check is still pending — we do not assert availability.

## What it does

1. **Reads the transcripts your agents already keep**, read-only: Claude Code
   (`~/.claude/projects/…/*.jsonl`), Codex CLI rollouts and aider chat history. Secrets are
   redacted as they are read. There is nothing to call from your agent and nothing to install
   into it.
2. **Reads the repository**: files, symbols, manifests and git history.
3. **Builds one graph** of sessions, turns, decisions, files, symbols and commits, with the
   edges between them: which session a decision came from, which files a turn touched, which
   decision replaced which.
4. **Cites every memory** to its `session_id` and the commit that was HEAD when the session
   ran, so an answer can be checked against the conversation and the code.
5. **Answers questions** in three passes (by meaning, by graph neighbours, by the names of
   files and symbols) and hands the current decision ahead of one it replaced.
6. **Keeps up incrementally**: a refresh reads only what is new, so a hook or a watcher can
   run it on every session end and every commit.

The default build has no Python, C, ML runtime or network dependency. It runs on a laptop, in
CI, or on a host with no network at all.

## The API

Everything runs off one local store (`--data-dir`, `.lore` by default). The same recall,
brief and graph are reachable from four places.

### Command line

| Command | What it does |
|---|---|
| `lore index` | Ingest transcripts (`--source claude_code\|codex\|aider\|all`) and repos (`--repo`, repeatable) into the graph. Idempotent and incremental. |
| `lore ask "<question>"` | Ranked recall with provenance. `--json` for scripts, `--intent` to weight for a kind of question. |
| `lore context` | The continuity brief: decisions of record, notes, recent sessions and the files in play, within a token budget. Prints a cursor; `--since <cursor>` returns only what changed. |
| `lore serve` | The HTTP API and the canvas, on `127.0.0.1:7700`. |
| `lore mcp` | The MCP server over stdio. `--read-only` for any number of agents beside one writer. |
| `lore watch` / `lore install-hooks` | Keep the graph fresh: poll, or a Claude Code `SessionEnd` hook and a git `post-commit` hook. |
| `lore export` / `lore import` | One portable file. `--share` scrubs it for someone else, `--encrypt-to` seals it to a recipient (`lore keygen` makes one). |
| `lore attest sign` / `verify` | A detached Ed25519 signature over a bundle, checked offline. |
| `lore forget` / `lore retention` | Remove a memory, or everything past a retention limit. |
| `lore intent` | Inspect and train the query classifier on your own phrasing. |
| `lore doctor` | Show what each connector finds on this machine. |

Every flag and environment variable: [`docs/CONFIG.md`](./docs/CONFIG.md).

### HTTP (`lore serve`)

Read-only JSON on loopback by default (`--expose` to bind wider).

| Route | Returns |
|---|---|
| `GET /v1/search?q=…&k=…` | Ranked recall: the HTTP twin of `lore ask` |
| `GET /v1/context?repo=…&focus=…&since=…&budget=…` | The continuity brief and its cursor |
| `GET /v1/graph`, `GET /v1/graph/neighbors?id=…` | The graph, or one node's neighbourhood |
| `GET /v1/node/{id}` | One node with its provenance |
| `GET /v1/summary` | Counts per kind, the most connected nodes, and which agents and models the memory came from |
| `GET /v1/history`, `/v1/history/context`, `/v1/history/frame` | The dated history behind the timeline: events, a period's totals, the graph as of a moment |
| `GET /v1/timeline` | Nodes in the order they were first seen |
| `GET /v1/version`, `GET /healthz` | Build, features, liveness |

```console
$ curl -s 'http://127.0.0.1:7700/v1/search?q=storage+engine&k=1'
{"query":"storage engine","degraded":false,"results":[
  {"id":"1962679…","score":0.199,"kind":"Turn",
   "label":"What storage engine should we use for the durabl",
   "why":"semantic",
   "provenance":{"source_tool":"claude_code","native_session_id":"demo-claude-code",
                 "commit":null,"confidence":1.0,"extractor":"deterministic-v1",…}}]}
```

### MCP (`lore mcp`)

Six tools: five reads and one append-only write.

| Tool | Use it to |
|---|---|
| `memory.context` | Start a session: the brief, within a budget, with a cursor for the next call |
| `memory.search` | Ask anything; ranked, cited results |
| `memory.recall_decision` | Get the decision of record on a topic, not the one it replaced |
| `memory.related` | Find what is connected to a file, a symbol or a phrase |
| `memory.timeline` | See recent sessions in order |
| `memory.note` | Leave a note for later sessions (append-only; a read-only server queues it for the writer) |

```bash
claude mcp add loregraph -- lore mcp --data-dir .lore
# or in .mcp.json:
# { "mcpServers": { "loregraph": { "command": "lore", "args": ["mcp", "--data-dir", ".lore"] } } }
```

### Library

The `loregraph` crate exposes the store, recall and bundle format to Rust code, including a
store encrypted at rest through a cipher you supply (`lore::at_rest`).

Routes, tools, parameters and example responses in full: [`docs/API.md`](./docs/API.md).

## Quick start

```bash
# 1. build the graph from your agents' transcripts and the repo
lore index --source all --repo .

# 2. ask it
lore ask "what did we decide about retries?"

# 3. brief a session that is starting, then only what changed since
lore context --repo . --budget 1500
lore context --repo . --since '<cursor from the last brief>'

# 4. let the agent ask for itself
claude mcp add loregraph -- lore mcp --data-dir .lore

# 5. browse it
lore serve            # http://127.0.0.1:7700/

# 6. keep it fresh
lore install-hooks --git
```

New here? The [workshop](./examples/workshop/) walks every capability in about 20 minutes on a
lab repository, and `examples/workshop/lab.sh` runs the whole tour and checks each outcome.

### A real run

From the workshop, whose commit dates and authors are fixed so this reproduces exactly. A
decision is made in one session and replaced in a later one:

```console
$ lore index --sessions sessions --repo repo --data-dir store
repo repo at HEAD 126ee3ab: 2 commit(s) for provenance anchoring
source claude_code: 2 transcript file(s)
  ! sessions/2026-05-02-storage.jsonl: 1 unreadable line(s) left out
ingested 2 session(s), 5 turn(s) (0 tailed, 0 unchanged and skipped)
  ! 1 line(s) across these transcripts were not readable records and were left out — the files above marked with `!` say where
crunched repo repo
supersedes: linked 1 superseded decision(s)
graph: 18 nodes, 26 edges, 14 embeddings (brute-force (exact cosine)) → store

$ lore ask "which canvas renderer did we choose" -k 3 --data-dir store
recalled 3 memor(ies) for: which canvas renderer did we choose

1. [Decision] We'll hand-roll a Canvas2D renderer instead of Cytoscape, to keep the bundle small. (score 0.196, via semantic)
   ↳ source claude_code · session 2026-05-09-canvas · commit 126ee3ab97d7588f1616083cef9f5fb3bb67bb54 · conf 0.50
2. [Turn] We'll hand-roll a Canvas2D renderer instead of C (score 0.141, via semantic)
   We'll hand-roll a Canvas2D renderer instead of Cytoscape, to keep the bundle small.
   ↳ source claude_code · session 2026-05-09-canvas · commit 126ee3ab97d7588f1616083cef9f5fb3bb67bb54 · conf 1.00
3. [Turn] For the canvas renderer, going with Cytoscape fo (score 0.131, via semantic)
   For the canvas renderer, going with Cytoscape for the MVP.
   ↳ source claude_code · session 2026-05-02-storage · commit 90afd388a6ec9a5e3845fc382356f99322655238 · conf 1.00
```

The current decision comes first, cited to its session and commit. The one it replaced is not
offered as current, but the turn where it was made is still in the history with its own commit.
The unreadable line is counted, not silently dropped.

## How it compares

The closest tools are the ones that already give a coding agent a memory. They overlap with
loregraph in purpose and differ in where the memory comes from and what it records.

| | Agent memory files (`CLAUDE.md`, `AGENTS.md`, editor rules) | Agent-memory layers (an SDK or service an app writes memories to) | loregraph |
|---|---|---|---|
| **Where memory comes from** | Written by hand, or by the agent when asked | The application calls an `add` API; usually an LLM extracts the facts | Read from the transcripts the agents already wrote, and from the repo and git history |
| **What a memory records** | Instructions and conventions, as prose | Facts about a user or a conversation | Decisions, turns, files, symbols and commits, linked to each other |
| **Provenance** | None kept | Usually the conversation it came from | The session **and** the commit that was HEAD then |
| **When a decision changes** | Someone edits the file | Depends on the layer; often both facts stay | The replacement is linked to what it replaced; recall offers the current one |
| **How it reaches the agent** | Loaded whole into every session | An API call from your app's code | Queried on demand over MCP, or a budgeted brief (`memory.context`) |
| **Runs where** | In the repo | A library plus a vector or graph database, or a hosted service | One local binary and a local store; no network in the default build |
| **Built for** | Telling the agent how to work | Personalising an application's agent for its users | Keeping the history of a codebase's decisions across sessions, agents and people |

They combine: `lore context` prints paste-ready markdown, so a memory file can carry the
decisions of record and loregraph keeps the history and citations behind them. Two things
loregraph does not do: it does not extract decisions as well as a model would (the default
extractor is deterministic and favours precision; an LLM extractor is a build option), and its
recall quality per question type has not been measured and published yet.

## What it looks like

`lore serve` puts the graph on a canvas in your browser, served by the binary itself. The
repository in the pictures is a small synthetic one, built for the screenshots.

**Who did what.** Sessions, turns and decisions wear a ring in their agent's colour, and a
session its badge. The dashed links are hand-offs: a session that continues one run by a
different agent. The panel on the right names the agent and the model that wrote the turns.

![The canvas showing a repository's memory graph: three Claude Code sessions, one Codex session and one aider session, each ringed in its agent's colour and joined by dashed hand-off links. An overview panel lists sessions, turns and models per agent; a details panel shows the Codex session's agent, model and provenance.](docs/images/canvas-agents.png)

**What happened, in order.** The timeline replays the dated history — commits, sessions,
turns, decisions — and the canvas shows the graph as of the moment the slider is on. The
overview keeps a running total of what the period has covered so far.

![The timeline replay part-way through: a slider across nine days with bars coloured by agent, the graph as of 6 November, a card beside the current commit, and an overview panel totalling 8 commits, 15 files touched and 228 lines added, with the most changed files, the authors and each agent's models.](docs/images/canvas-timeline.png)

**Why a commit was made.** The commit under the cursor gets a card: who, when, the subject
and its size. "More" adds the rest of the message and the paths it changed — a summary on
purpose, not the diff.

![A commit card opened to its longer form: hash, author and date, the subject "Add a write-ahead log in front of the store", 2 files and 27 lines added, the body of the commit message, and the two paths it changed.](docs/images/canvas-commit-card.png)

## Install

Every channel ships the default build. The crate is **`loregraph`**; the binary is **`lore`**.

```bash
cargo binstall loregraph                                       # prebuilt binary, no toolchain
brew tap lucheeseng827/loregraph https://github.com/lucheeseng827/loregraph && brew install lore
docker run --rm mancube/loregraph:latest version               # linux/amd64, linux/arm64; nonroot
cargo install loregraph                                        # from crates.io
```

Or download an archive from [Releases](https://github.com/lucheeseng827/loregraph/releases) and
check it against `SHA256SUMS`. Release builds include `mcp`, `attest` and `encrypt`; the
`neural`, `byo-llm` and `index-hnsw` features are build options
(`cargo install loregraph --features <name>`).

## Documentation

| If you want to… | Read |
|---|---|
| Try every capability on a lab repository | [`examples/workshop/`](./examples/workshop/) |
| Call the HTTP API or the MCP tools | [`docs/API.md`](./docs/API.md) |
| Look up a flag, an environment variable, a connector or a build feature | [`docs/CONFIG.md`](./docs/CONFIG.md) |
| Run it: data directory, crash recovery, backup, upgrade, troubleshooting | [`docs/OPERATIONS.md`](./docs/OPERATIONS.md) |
| Understand the store, the graph model, recall and the MCP surface | [`ARCHITECTURE.md`](./ARCHITECTURE.md) |
| See speed, memory and size measured | [`BENCHMARKS.md`](./BENCHMARKS.md) |
| Work out what recall, briefs and model calls cost in tokens | [`docs/EFFICIENCY.md`](./docs/EFFICIENCY.md) |
| Put a fast classifier or a frontier model beside the graph | [`docs/JEV.md`](./docs/JEV.md), [`docs/TANDEM.md`](./docs/TANDEM.md), [`examples/jev-tandem/`](./examples/jev-tandem/) |
| Put an MCP gateway in front for a team | [`examples/mcpdef/`](./examples/mcpdef/) |
| See what changed in each release | [`CHANGELOG.md`](./CHANGELOG.md) |
| Follow the build plan | [`PLAN.md`](./PLAN.md) |
| Install from a channel, or cut a release | [`RELEASING.md`](./RELEASING.md) |
| Contribute | [`CONTRIBUTING.md`](./CONTRIBUTING.md) |

## License

Licensed under the **Apache License, Version 2.0**; see [`LICENSE`](./LICENSE) and
[`NOTICE`](./NOTICE). Your own local graph over your own chats and repo, on the local canvas
and queried by your own agent over the local MCP server, is free with no caps beyond your disk.

## Contributing

Contributions are accepted under the Developer Certificate of Origin (a `Signed-off-by` line,
`git commit -s`). See [`CONTRIBUTING.md`](./CONTRIBUTING.md).
