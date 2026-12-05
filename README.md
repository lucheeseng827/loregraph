<img src="docs/images/loregraph-logo.svg" alt="" width="72">

# loregraph

**loregraph** is a single static, zero-dependency Rust binary that reads the chat
transcripts your AI coding agents already write to disk (Claude Code JSONL, aider
history, Codex CLI rollouts), fuses them with your repo, and builds a persistent
**memory knowledge graph of decisions and implementations** — every node linked by
**hard provenance edges back to the exact `session_id` and repo `commit`** —
browsable by humans on a pan/zoom canvas and queryable by the agents
themselves over MCP (read tools plus one append-only note), so nobody re-asks the
model what was already decided.

[![License: Apache-2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)
[![Release](https://img.shields.io/github/v/release/lucheeseng827/loregraph?sort=semver)](https://github.com/lucheeseng827/loregraph/releases)
[![crates.io](https://img.shields.io/crates/v/loregraph)](https://crates.io/crates/loregraph)
[![Docker pulls](https://img.shields.io/docker/pulls/mancube/loregraph)](https://hub.docker.com/r/mancube/loregraph)
[![Image size](https://img.shields.io/docker/image-size/mancube/loregraph?sort=semver&label=image)](https://hub.docker.com/r/mancube/loregraph)
[![Platforms](https://img.shields.io/badge/platform-linux%20%7C%20macOS%20%7C%20windows-informational)](https://github.com/lucheeseng827/loregraph/releases)

![The loregraph canvas replaying a repository's history: a timeline slider across nine days with bars coloured by agent, the memory graph as of 6 November with sessions ringed in their agent's colour, a card for the current commit, and an overview panel totalling commits, files touched, lines added, authors and each agent's models.](docs/images/canvas-timeline.png)

<sub>`lore serve`: the memory graph on a canvas, replayed over time, every node tied to the
session and commit it came from. More in [What it looks like](#what-it-looks-like).</sub>

**Status: released.** The current release is **0.4.0** (2026-12-05). `main` may be ahead of
it, so what `main` documents may not be in the release you install. Each tagged release
publishes:
- `lore` binaries: static-musl builds for Linux (`x86_64`, `aarch64`), macOS
  (`x86_64`, Apple silicon) and Windows (`x86_64`), with a `SHA256SUMS`, on the
  [release page](https://github.com/lucheeseng827/loregraph/releases);
- the [`loregraph`](https://crates.io/crates/loregraph) crate on crates.io;
- the Homebrew formula in this repository (`brew install lore`);
- a distroless multi-arch image (`linux/amd64`, `linux/arm64`),
  [`mancube/loregraph`](https://hub.docker.com/r/mancube/loregraph).

> **The core slice runs today.** `lore index` / `ask` / `context` /
> `serve` (canvas) / `watch` / `install-hooks` / `doctor` work now, and the MCP server ships
> **in the released binaries** (see
> [Quick start](#quick-start)). Still planned per
> [`PLAN.md`](./PLAN.md) (phases PoC → MVP → Beta → GA): the Cursor / OpenRouter connectors
> and the Cytoscape/Sigma renderer tiers (the PoC canvas is a hand-rolled Canvas2D renderer).
> Internals are in [`ARCHITECTURE.md`](./ARCHITECTURE.md). The brand name `loregraph` (binary
> `lore`) is in public use on crates.io and GitHub; a formal trademark clearance check is still
> pending — we do not assert availability. Last updated 2026-09-24.

## What it is

loregraph is one process / one binary that does four things no incumbent does all
at once:

1. **Ingests, read-only, the on-disk transcripts your agents already produce** —
   Claude Code JSONL (`~/.claude/projects/<slug>/*.jsonl`) and Codex CLI rollouts today
   (aider / Cursor next) — not a write-API you have to call, not OS screen-capture.
2. **Fuses them with the repo** — files, symbols, manifests, git history — into one
   durable graph of `Decision` and `Implementation` nodes.
3. **Anchors every value node with hard provenance** — a `session_id` + a repo
   `commit` — so you can answer *who decided what, when, and which code it shaped*,
   and the agent can **cite** it.
4. **Serves that graph two ways** — a human pan/zoom canvas (embedded SPA, no Node
   toolchain), and a **read-mostly MCP server** (read tools plus one append-only
   `memory.note`) the coding agent queries to self-recall instead of re-asking the model.
5. **Keeps that memory continuous across sessions** — a refresh reads only what is new, a
   `memory.context` brief hands a starting session what was already decided within a token
   budget, and a cursor makes the next call a delta, so reconnecting after a crash costs
   almost nothing. Several agents share one graph without a server (see
   [Running several agents](#running-several-agents-against-one-memory)).

The default build is **pure Rust, static musl, with zero Python / C / ML / network
dependencies** — it runs disconnected, on a laptop, in a locked-down CI runner, or on
an air-gapped host.

## Honest positioning — what is and isn't a moat

**The category is crowded, and we say so up front.** "A knowledge graph of your chats" /
"agent memory" / "second brain" is one of the most active spaces in dev tooling. We are not
going to pretend our wedge is bigger than it is.

### What is NOT a moat (stated bluntly)

- **"Transcript ingest → decision graph" is not unowned.** Parsing the on-disk transcripts
  into a decision graph is being done elsewhere, local-first. We do not claim this leg is ours.
- **MCP exposure is table stakes, not a moat.** Read-only-over-MCP is commodity on the code side.
- **We will not win a retrieval benchmark at v1.** A v1 pure-Rust HNSW won't beat the
  published retrieval numbers in the field. We do not compete on benchmark.
- **Visualization is not a moat.** Force-directed graph rendering is a vendored commodity
  (Cytoscape / Sigma, both MIT) — we did not invent it.

### The defensible cut — a four-way intersection

1. **Provenance-grade decision edges** (`session_id` + repo `commit`). The lead, because it is
   the one thing the local transcript-graph tools demonstrably do *not* do well (they infer
   session scope heuristically, with no hard edges). Thin-but-real, and easy to copy — so we
   ship it fast and make it the headline.
2. **Transcript-native ingest** of the on-disk formats agents already write — not a write-API
   you have to call, not OS screen-capture.
3. **Read-only over MCP** so the agent self-recalls. Commodity, but it completes the loop.
4. **Air-gapped pure-Rust binary, zero Python / C / ML / network in the default build** — the
   most durable, least-contested leg. Hosted/funded memory products are disqualified offline,
   and the existing OSS transcript tools are TypeScript / Python supply chains that lack hard
   provenance.

**We lead with provenance + air-gap, NOT "a knowledge graph of your chats."** If you live
inside one agent's cloud, you do not need us. If you need verifiable who-decided-what-when
memory that runs disconnected — regulated, classified, offline shops — you do.

## Architecture

Two producers (chat ingest + repo crunch) feed one durable memory graph through a
crash-safe WAL → redb commit protocol; consumers (canvas, MCP) read it. The diagram is the
**as-built** PoC — solid edges run today, dashed boxes are the design target.

```mermaid
flowchart TB
  subgraph sources ["sources — read-only, the user's own data"]
    cc["Claude Code JSONL<br/>~/.claude/projects/&lt;slug&gt;/*.jsonl"]
    cdx["Codex CLI rollouts<br/>~/.codex/sessions/*.jsonl"]
    aid["aider markdown<br/>.aider.chat.history.md (repo root · $LORE_AIDER_DIR)"]
    repo["repo + git history (gix) + ADRs"]
    cur["Cursor<br/>(design target)"]
  end
  subgraph ingest ["ingest (synchronous) — redact → WalRecord batch"]
    redact["redact-on-ingest (secrets) → &lt;redacted:kind:hash&gt;"]
    extract["extract: decisions (cue + noise filter)<br/>byo-llm augment (--features byo-llm)<br/>repo symbols · gix Commit/ChangedBy<br/>embed (hash · static · neural)"]
  end
  subgraph engine ["loregraph engine"]
    wal[("WAL — CRC-framed, the ACK boundary")]
    store[("redb: nodes · edges · vectors(raw f32) · meta(embedder)")]
    mem["MemGraph (petgraph) + VectorIndex<br/>BruteForce (exact) | HNSW (--features index-hnsw)<br/>rehydrated from redb"]
  end
  subgraph recall ["recall — ask::recall()"]
    sup["supersedes drift-detection (index-time)<br/>explicit 'instead of X' → Supersedes edge"]
    rk["R1 kind-prior · semantic(value nodes) · graph hop<br/>exact-lexical · BM25 fallback · centrality · R4 supersession filter"]
    sup --> rk
  end
  subgraph consumers ["consumers"]
    canvas["canvas SPA — rust-embed, hand-rolled Canvas2D"]
    mcp["MCP server — rmcp stdio (--features mcp)"]
  end
  agent["coding agent"]
  cc --> ingest
  cdx --> ingest
  aid --> ingest
  repo --> ingest
  cur -. planned .-> ingest
  ingest --> wal --> store --> mem --> rk
  rk --> canvas & mcp
  store --> canvas
  mcp -. "agent self-recall" .-> agent
```

**Components (as-built).** Embedder is runtime-selected (`LORE_EMBED_BACKEND`) across three
tiers — `HashEmbedder` (default, lexical, deps-free), `StaticEmbedder` (semantic, local GloVe
vectors, no inference) and `NeuralEmbedder` (contextual BERT via candle, `--features neural`)
— with the embedder id/dim stamped in redb and a mismatched embedder refused at open. Every
value node cites its `session_id` **and** the contemporaneous repo `commit` (gix, in the
default build). Supersedes drift-detection links an explicit `… instead of <X> …` decision to
the unique older same-scope choice at index time, lighting up the R4 supersession filter in
recall. The BYO-key LLM decision extractor is wired into ingest behind `--features byo-llm`
(deterministic fallback on error). The vector index is a `VectorIndex` enum — exact
`BruteForceIndex` by default, or a pure-Rust zero-dep **HNSW** behind `--features index-hnsw`
(a build-time swap at the same seam, rebuilt from redb on open, pinned at recall@1 ≥ 0.98 vs
the exact oracle at the 256-dim embedding width).

See [`ARCHITECTURE.md`](./ARCHITECTURE.md) for the **as-built vs design-target** map, the
store / commit protocol, the graph model, the recall pipeline (R1–R4 / T1–T2), the MCP
surface, and the engine seams.

## Boundary vs neighbors

loregraph sits at a different altitude from its closest neighbors in this repo. It
does not cannibalize them; they compose.

| Module | What it is | loregraph relationship |
|---|---|---|
| **recall (61)** | semantic **wire cache** in front of an LLM proxy; on a hit it replays a stored completion | loregraph is NOT a cache and never sits on the request hot path. recall avoids re-*calling* the model; loregraph avoids re-*asking* the agent. No runtime coupling. |
| **evald (62)** | **OTLP / OpenInference trace store** + offline eval runner (`:4318`) | loregraph is NOT a trace store. evald answers "was this run good?"; loregraph answers "what did we decide and build?". loregraph *may* read evald spans as one more source (read-through, not re-ingest). |
| **MCPdef (58)** | MCP **gateway & governance plane** in the data path | loregraph IS one MCP *server* (a memory provider) that MCPdef can front; it is governed BY MCPdef, it does not govern. They stack. |

The composition is: MCPdef in front, loregraph behind, loregraph reading recall / evald
output as additional sources.

## What it looks like

`lore serve` puts the graph on a canvas in your browser, served by the binary itself. The
timeline, the commit card and the agent markers are new in 0.4.0. The repository in the
pictures is a small synthetic one, built for the screenshots.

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

Every channel ships the **default build** — pure-Rust, static, zero Python/C/ML/network deps.
Each tagged release publishes static-musl (`x86_64` + `aarch64`) tarballs, macOS + Windows
archives, a `SHA256SUMS`, and a distroless container.

The crate is **`loregraph`**; it installs a binary named **`lore`**.

```bash
# prebuilt binary (no toolchain) — picks the right release asset for your platform
cargo binstall loregraph

# Homebrew (this repo is its own tap) — macOS + Linux
brew tap lucheeseng827/loregraph https://github.com/lucheeseng827/loregraph
brew install lore

# distroless container (linux/amd64 + linux/arm64), runs as nonroot
docker run --rm mancube/loregraph:latest version

# from crates.io (needs a Rust toolchain)
cargo install loregraph

# or from source
cargo install --git https://github.com/lucheeseng827/loregraph loregraph
```

Or grab a tarball from [Releases](https://github.com/lucheeseng827/loregraph/releases) and
verify it against `SHA256SUMS`. Opt-in features (`mcp`, `neural`, `byo-llm`, `index-hnsw`) are
`mcp` is **built into the released binaries and the Docker image** (pure Rust, so the air-gap
invariant holds). `neural` / `byo-llm` / `index-hnsw` remain source-only — build with
`cargo install loregraph --features <name>`.

## Quick start

> **Status: the PoC slice works today.** `index` / `ask` / `serve` (canvas) / `intent` /
> `doctor` run now, and the MCP server ships in the released binaries. The Claude Code, Codex, and aider
> connectors ingest today. Still planned per [`PLAN.md`](./PLAN.md): the Cursor / OpenRouter
> connectors and the Cytoscape/Sigma renderer tiers
> (the PoC canvas is a hand-rolled Canvas2D renderer).

```bash
# 1. build the graph from the chats your agents already wrote + your repo   ✅ works today
lore index --sessions ~/.claude/projects --repo .
#    reads transcripts read-only, redacts secrets on ingest, fuses with the repo,
#    and commits to a local redb graph (WAL + crash-safe checkpoint). Idempotent.

# 2. browse it — humans, on a pan/zoom canvas                              ✅ works today
lore serve                      # axum API + embedded canvas (no Node, air-gapped)
#    open http://127.0.0.1:7700/ — decisions linked to the code they shaped.

# 3. ask it — headless                                                     ✅ works today
lore ask "what did we decide about retries?"
#    returns the decision + the session it was decided in + the file it shaped,
#    each with citable provenance (session_id + commit).
lore ask "..." --json        # machine-readable RecallResult for scripts / agents

# 3b. brief a session that is starting (or resuming)                       ✅ works today
lore context --repo . --budget 1500
#    decisions of record, notes, recent sessions, files in play — budgeted to a token
#    count and printed as paste-ready markdown (also the CLAUDE.md / AGENTS.md bridge).
#    It prints a cursor; pass it back and you get only what changed since:
lore context --repo . --since 'lore1:ab12cd34:1757000000000'
#    → "Nothing new since your cursor" costs a couple of dozen tokens instead of a re-read.

# 3c. tune recall to the question you actually asked                       ✅ new in 0.2.0
lore intent classify "what happened yesterday"
#    → timeline (confidence 1.00, via heuristic). A "what did we decide" query and a
#      "what happened yesterday" query want opposite weightings; ranking both the same way
#      is why a decision from May can answer "yesterday". Force a plan per query:
lore ask "the storage engine" --intent decision
#
#    …or teach it YOUR phrasing. The onboard head is a small classifier trained on your own
#    labelled queries — pure Rust, no model download, no network, runs air-gapped:
lore intent label "the storage engine" decision
lore intent label "anything new this week" timeline
lore intent train                       # fits in milliseconds, writes .lore/intent/head.json
LORE_INTENT_ROUTING=1 lore ask "the storage engine"
#    Routing is OFF by default — a ranking change ships on a published recall@k, not on
#    plausibility (PLAN.md §5.4). `lore intent status` shows which tier is answering.
#
#    Optional: hand the classifying to a System-1 model — one that returns a typed answer plus a
#    calibrated probability in ~100ms instead of generating text. Built with
#    `--features systemone`, one client speaks the shared `POST /v1/systemone` protocol, so it
#    reaches the hosted service OR a server you run yourself:
#      LORE_SYSTEMONE_PROVIDER=von      lore intent status --probe   # self-hosted, no key
#      LORE_SYSTEMONE_PROVIDER=openjev  lore intent status --probe   # self-hosted, key optional
#      LORE_SYSTEMONE_ENDPOINT=http://10.0.0.7:9000 LORE_SYSTEMONE_MODEL=…   # any other
#      LORE_SYSTEMONE_API_KEY=…         lore intent status --probe   # the hosted one
#    `--probe` makes one real request and reports the model the server answered as. A local
#    endpoint needs no credential and bypasses any HTTP_PROXY. Whatever you point it at, it
#    degrades to the onboard head and then to cue phrases, so nothing it does can fail a recall.
#    The protocol, the three question primitives and the degradation contract: docs/JEV.md.
#    No server handy? examples/jev-tandem/ has a stdlib stub and a one-command walk-through
#    that also wires the graph to an Anthropic / OpenAI call: docs/TANDEM.md.

# 3d. hand the graph to someone else — or to another machine                ✅ new in 0.2.0
lore export --out team.lorebundle --source "alice@acme"
#    one file, no service and no account. Send it however you already send files.
lore import team.lorebundle --dry-run   # what would change, without changing anything
lore import team.lorebundle
#    Merging is an UPSERT, not a reconciliation: node ids are content-addressed, so importing
#    twice is a no-op and two people's graphs join by union. Nothing guesses at a conflict.
lore export --scope authored            # just the part no re-index could rebuild:
#                                         your notes, your intent labels, your trained head
#    Embeddings are rebased to the importer's own embedder, so a bundle is portable even when
#    the two sides run different ones (`--with-vectors` carries them for your own 2nd machine).

# 3e. share it with a peer — scrubbed, and sealed to them                    ✅ new in 0.4.0
lore keygen ~/.lore-identity           # the peer, once: prints their age1pq1… recipient
lore export --share --encrypt-to age1pq1… --out for-bob.lorebundle
lore import for-bob.lorebundle --identity ~/.lore-identity
#    --share pseudonymizes before anything is written: emails, IPs, phone numbers, URL
#    credentials, secrets, home paths and the usernames they reveal, commit authors; node ids
#    are re-keyed, transcript paths dropped, vectors refused (they can be inverted to text).
#    Pseudonyms are keyed per share; `--share-key FILE` keeps them stable across shares.
#    It is pattern-based: a first name or codename in prose survives. Read before forwarding.
#    --encrypt-to takes a recipient or a file of them (a team list) and writes standard age,
#    so the `age` CLI (1.3+) opens it too. Post-quantum (ML-KEM-768 + X25519); a modified file is
#    refused before anything reaches the store. Sign it as well with `lore attest sign`.

# 3f. move your whole memory to a new machine of your own                     ✅ new in 0.4.0
lore keygen ~/.lore-identity                 # on the NEW machine: prints its age1pq1… recipient
lore export --with-vectors --encrypt-to age1pq1… --out move.lorebundle   # on the OLD one
lore import move.lorebundle --identity ~/.lore-identity                  # on the new one
#    Every node and edge, every session the old machine ingested, its vectors, your notes,
#    intent labels and trained head: the new machine answers exactly as the old one did, and
#    keeps indexing its own work on top (even `lore index --full` keeps what was imported).
#    Not carried: the transcript files themselves and the old machine's read cursors (the memory
#    built from them travels, the files stay put), and deletions: a merge is a union, so a
#    `forget` on one machine does not reach the other. A bundle from 0.3.0 imports into 0.4.

# 4. let the agent recall it itself — over MCP (stdio)            ✅ works today, in the release build
#    (building from source? add --features mcp; the published binaries already have it)
lore mcp --data-dir .lore       # stdio MCP server: memory.context (start here) +
#                                 memory.search / recall_decision / related / timeline +
#                                 memory.note (append-only)
#
#    Wire it into Claude Code — project .mcp.json:
#      { "mcpServers": { "loregraph": { "command": "lore",
#                                       "args": ["mcp", "--data-dir", ".lore"] } } }
#    or:  claude mcp add loregraph -- lore mcp --data-dir .lore
#    then the agent calls memory.recall_decision instead of re-asking the model.
#
#    Or with MCPdef in front: only the tools you list pass, and every call is recorded
#    in a hash-chained ledger. examples/mcpdef/ has the config, and a compose file for one
#    memory shared by a team's agents over HTTP:
#      claude mcp add loregraph -- mcpdef run --config mcpdef.toml

# 5. keep it fresh without remembering to                                 ✅ works today
lore install-hooks --git        # a Claude Code SessionEnd hook + a git post-commit hook
#    (merged into .claude/settings.local.json; never clobbers what is already there,
#     and `--print` shows exactly what it would write)
lore watch --repo . --interval 15   # or poll: tails transcripts, re-crunches on a new commit

# diagnostics                                                              ✅ works today
lore doctor --source claude_code   # lists the transcript files that connector discovers
```

### Running several agents against one memory

A refresh is incremental (unchanged transcripts are skipped by a content fingerprint; a
transcript that grew is read from where the last run stopped), and reads never take the write
lock — `ask`, `context` and `serve` snapshot the store and let go, so they never block an index:

```bash
lore watch --repo . &                    # one writer: tails transcripts, drains notes
lore mcp --read-only --data-dir .lore    # any number of agents, sharing one graph
```

A read-only agent's `memory.note` is not lost: it is fsynced to an append-only inbox segment
that the next writer folds in. The agent recalls its own note immediately; everyone else sees
it after that drain. And a read-only server refreshes its snapshot when the writer moves on,
so its memory is not frozen at process start.

### Worked example (a real run)

Indexing a real `~/.claude/projects` against this monorepo. `--data-dir` keeps the graph
out of the repo; pass it to every subcommand so they share one store.

```console
$ lore index --sessions ~/.claude/projects --repo . --data-dir /tmp/lore
source claude_code: 72 transcript file(s)
repo at HEAD 9967ec0c: 1000 commit(s) for provenance anchoring
ingested 72 session(s), 45560 turn(s)
crunched repo .
graph: 24421 nodes, 27155 edges, 23270 embeddings (brute-force (exact cosine)) → /tmp/lore

$ lore ask "redb durable store decision" --data-dir /tmp/lore
recalled 3 memor(ies) for: redb durable store decision
1. [Turn] durable store (score 0.615, via semantic)
   ↳ source claude_code · session 38168410-… · commit ec584aa3… · conf 1.00
2. [Symbol] ts (score 0.500, via semantic)
3. [Symbol] diff (score 0.500, via semantic)

$ lore serve --addr 127.0.0.1:7700 --data-dir /tmp/lore
loregraph canvas + API on http://127.0.0.1:7700   # open it; query /v1/graph, /v1/search
```

Every value node cites `session_id` **and** the contemporaneous `commit` — the commit that
was HEAD when that session ran (a session in a *subdirectory* of the repo is anchored to the
repo it lives under, not just an exact-path match). Re-running `index` is idempotent
(content-addressed) **and incremental** — a second run over unchanged transcripts reads no
records and writes no rows — which is what makes `lore install-hooks` a hook you leave on.

> **Provenance vs ranking, honestly:** as the run above shows, the right memory surfaces
> *with* full provenance — but short symbol names (`ts`, `diff`) also crowd the list. The
> wedge is the provenance + graph structure, which is solid; the *default* embedder
> (`HashEmbedder`, a deps-free lexical token-bag) is weak at semantic ranking. Real local
> embeddings are a runtime switch — `LORE_EMBED_BACKEND=static` with a local vectors file
> (no build change), or `LORE_EMBED_BACKEND=neural` with `--features neural` — see
> [`docs/CONFIG.md`](./docs/CONFIG.md); the PoC leads with exact + structural links, not
> default-embedder ranking (see [`PLAN.md`](./PLAN.md) §5).

## License

Licensed under the **Apache License, Version 2.0**; see [`LICENSE`](./LICENSE) and
[`NOTICE`](./NOTICE). Your own local graph over your own chats + repo — on the local
canvas, queried by your own agent over the local stdio MCP server — is **free forever
with no artificial caps** (the only limit is disk).

## Contributing

Contributions are accepted under the Developer Certificate of Origin (a
`Signed-off-by` line, `git commit -s`).

## Docs

- [`PLAN.md`](./PLAN.md) — phased build plan (PoC → MVP → Beta → GA), architecture,
  data model, crate stack. *(public)*
- [`ARCHITECTURE.md`](./ARCHITECTURE.md) — store / commit protocol, graph model, layout
  pipeline, MCP surface, the four seams, and §9 continuity (incremental feed, snapshot
  readers, the note inbox, the context pack). *(public)*
- [`docs/CONFIG.md`](./docs/CONFIG.md) — every knob: CLI flags per subcommand, the
  `LORE_*` env vars, connectors, cargo features, on-disk format/compat notes. *(public)*
- [`docs/API.md`](./docs/API.md) — the `:7700` HTTP routes and the six MCP tools, with
  example calls and responses. *(public)*
- [`docs/JEV.md`](./docs/JEV.md) — the System-1 judgment seam: Jev, `openjev`, `von` and
  any other server on the shared `POST /v1/systemone` protocol — the three question
  primitives, the degradation contract, configuration and troubleshooting. *(public)*
- [`docs/TANDEM.md`](./docs/TANDEM.md) — running the graph alongside a System-1 judge and
  a frontier model (Anthropic / OpenAI): getting Claude Code and Codex sessions in,
  serving them back over MCP and the context cursor, and gating the expensive call.
  Runnable in [`examples/jev-tandem/`](./examples/jev-tandem/). *(public)*
- [`docs/EFFICIENCY.md`](./docs/EFFICIENCY.md) — the token/API cost model, measured: what
  a recall hit, a brief, a judgment and a frontier call each cost, the six levers in
  payoff order, and the quiet money-burners (a cache the brief's own header keeps
  invalidating; `--full` with a BYO-LLM key set). Reproduce every figure on your own
  graph with [`measure.py`](./examples/jev-tandem/measure.py). *(public)*
- [`docs/OPERATIONS.md`](./docs/OPERATIONS.md) — ops runbook: the `--data-dir` state +
  crash-recovery semantics, backup (the graph is a derived artifact), upgrade,
  symptom-first troubleshooting, security posture. *(public)*
- [`BENCHMARKS.md`](./BENCHMARKS.md) — measured performance + headroom (index time, RSS,
  recall/API latency, on-disk size) and the per-node overhead model. *(public)*
- [`CHANGELOG.md`](./CHANGELOG.md) — what changed per release, and the posture notes that go
  with it. *(public)*
