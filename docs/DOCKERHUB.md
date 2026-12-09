# loregraph (`mancube/loregraph`)

**A single static Rust binary that turns the chat transcripts your AI coding agents already write to disk into a persistent, provenance-anchored memory knowledge graph of your decisions and the code they shaped.**

loregraph reads on-disk agent transcripts (Claude Code JSONL, Codex CLI rollouts, aider's `.aider.chat.history.md`), fuses them with your repo + git history, and builds a graph of decisions, turns, commits and code — every value node linked by hard provenance edges back to the exact `session_id` **and** repo `commit`. Browse it on a canvas that replays the history, query it headless so an agent recalls instead of re-asking the model, or hand a scrubbed, sealed copy of it to someone else.

- **Image:** `mancube/loregraph` — static musl binary on **distroless/static**, runs as **nonroot** (uid `65532`), no shell, no package manager.
- **Arch:** `linux/amd64`, `linux/arm64` · **Binary inside:** `/usr/local/bin/lore` (entrypoint) · **Exposes:** `7700` (the `serve` canvas/API)
- **Build:** the default feature set **plus `mcp` and `attest`** — pure Rust, zero Python/C/ML, no network calls, a fully-static binary. The canvas is baked in (no Node). `neural` / `byo-llm` / `systemone` / `index-hnsw` stay **source-only**: each pulls something the image deliberately doesn't (model weights, or `reqwest` for a network call).
- **Source / full docs:** [github.com/lucheeseng827/loregraph](https://github.com/lucheeseng827/loregraph) · Apache-2.0

![The loregraph canvas replaying a repository's history: a timeline slider with bars coloured by agent, the graph as of one moment, a card beside the current commit, and a panel totalling the commits, files and lines so far.](https://raw.githubusercontent.com/lucheeseng827/loregraph/v0.4.0/docs/images/canvas-timeline.png)

*The picture is of a small synthetic repository made for it.*

## What's new in 0.4.0

Sharing memory, and seeing where it came from. Full detail in the [CHANGELOG](https://github.com/lucheeseng827/loregraph/blob/main/CHANGELOG.md).

- **A timeline you can play.** The canvas replays commits, sessions, turns and decisions in the order they happened, and shows the graph *as of* the moment the slider is on. Cut it to the last day, the last week, or any two moments. A panel keeps the running total: commits, files touched, lines added and removed, who, and which files changed most.
- **Which agent, and which model.** Sessions and turns are marked with the agent that produced them (Claude Code, Codex, aider) and the model that wrote each turn, read per turn because a session can switch models part-way. A hand-off — one agent's session continuing another's — is drawn as its own kind of link.
- **Commits carry their reason.** Each commit records its whole message, its author, the files it changed and the lines added and removed; the canvas shows them on a card beside the commit.
- **A copy you can hand to a peer: `lore export --share`.** Emails, URL credentials, IP addresses, phone numbers, home directories and commit authors are removed or pseudonymized, and the bundle says what was scrubbed.
- **Sealed to its recipients: `lore keygen`, `--encrypt-to`, `--identity`.** A bundle encrypted to a post-quantum age recipient opens only with that recipient's identity file.
- **This image can sign and verify.** `lore attest sign` / `verify` are in the image and the release binaries; in 0.3.0 they needed a source build.
- **Your whole memory moves to a new machine**, and answers there as it did: `export --with-vectors --encrypt-to …`, then `import --identity …`.

**Changed since 0.3.0 — check your scripts:**

- `lore serve` now **refuses a non-loopback address unless you pass `--expose`**. In a container you need both `--addr 0.0.0.0:7700` and `--expose`; see step 2 below.
- `GET /v1/graph/neighbors` returns at most 200 neighbors unless you pass `limit`.

**0.3.0, if you are coming from 0.2.0:** the continuity brief (`lore context`, with a cursor so the next call returns only what changed), deletion and retention (`lore forget`, `lore retention`), signed evidence export, release-scoped export (`--since-tag` / `--until-tag`), `lore watch` and `lore install-hooks` to keep memory fresh, and `lore mcp --read-only` so several agents can serve one graph.

## Tags

| Tag | Notes |
|---|---|
| `latest` | newest **stable** release |
| `v0.4.0` | timeline replay, agent and model markers, commit cards, `--share`, sealed bundles, sign/verify in the image |
| `v0.3.0` | continuity brief, forget and retention, signed and release-scoped export, `watch`, read-only MCP |
| `v0.2.0` | intent-routed recall, the System-1 seam, the portable bundle |
| `v0.1.1` | Claude Code + Codex + aider ingest, recall, canvas, `doctor` |
| `*-rc.*` | pre-release smoke builds (never tagged `latest`) — don't use in production |

Pin a version in production: `mancube/loregraph:v0.4.0`.

## Quick start

The binary is the entrypoint, so the `docker` args are just `lore` subcommands. Mount your transcripts and repo **read-only** and a data dir it can write; loregraph writes nothing but its graph.

```bash
docker run --rm mancube/loregraph:v0.4.0 version
# lore 0.4.0
```

> **Permissions:** the image runs as nonroot (uid `65532`), so the data dir must be writable by that uid: `mkdir -p .lore && sudo chown 65532:65532 .lore` (or `chmod 777 .lore`) before the first `index`. A fresh **named volume is root-owned and fails** with `Permission denied`; use a host directory, or chown the volume first. Docker Desktop handles this for you (checked on Windows).

**1. Build the graph** from the transcripts your agents already wrote and your repo:

```bash
docker run --rm \
  -v "$HOME/.claude/projects:/sessions:ro" \
  -v "$PWD:$PWD:ro" \
  -v "$PWD/.lore:/data" \
  mancube/loregraph:v0.4.0 \
  index --sessions /sessions --repo "$PWD" --data-dir /data
```

Mount the repo **at the path it has on the host** (`-v "$PWD:$PWD:ro"`), not at `/repo`. A transcript records the directory the agent ran in; mounted somewhere else, the sessions and the code become two separate repos in the graph, and `lore context --repo` finds one without the other.

**2. Browse it** — the canvas and the JSON API. Inside a container `serve` has to listen on `0.0.0.0`, which it only does with `--expose`; publish the port to **your own loopback** so the graph stays on your machine:

```bash
docker run --rm -p 127.0.0.1:7700:7700 \
  -v "$PWD/.lore:/data" \
  mancube/loregraph:v0.4.0 \
  serve --addr 0.0.0.0:7700 --expose --data-dir /data
# open http://127.0.0.1:7700/ — then Timeline to replay, Overview for the totals
```

These routes have **no authentication**. `-p 7700:7700` without the `127.0.0.1:` publishes every decision and note to your network.

**3. Ask it** — headless recall with citable provenance:

```bash
docker run --rm -v "$PWD/.lore:/data" \
  mancube/loregraph:v0.4.0 \
  ask "what did we decide about the order store?" --data-dir /data
# 1. [Decision] We will use redb for the order store. (score 0.366, via semantic)
#    ↳ source claude_code · session a1a1a1a1-… · commit 5acc0a97… · conf 0.50
```

Add `--json` for a machine-readable result, `-k 3` for fewer, `--intent decision` to route it.

## Examples to run

Every command here was run against `mancube/loregraph:v0.4.0`. To keep them short:

```bash
alias lore='docker run --rm -v "$PWD/.lore:/data" mancube/loregraph:v0.4.0'
```

### Try it in a minute, with the repo's own examples

No agent history needed — the source repo ships a small transcript and a fixture:

```bash
git clone --depth 1 --branch v0.4.0 https://github.com/lucheeseng827/loregraph && cd loregraph
mkdir -p .lore
docker run --rm \
  -v "$PWD/examples/sessions:/sessions:ro" \
  -v "$PWD/examples/repo_fixture:/repo:ro" \
  -v "$PWD/.lore:/data" \
  mancube/loregraph:v0.4.0 index --sessions /sessions --repo /repo --data-dir /data
# graph: 19 nodes, 18 edges, 16 embeddings (…) → /data

lore ask "redb durable store decision" --data-dir /data
# 1. [Decision] Let's use redb for the durable store instead of sled — …
```

### More than one agent in one graph

Run `index` once per agent into the same data dir. Each session keeps its agent, each turn its model, and the canvas marks a hand-off between them:

```bash
docker run --rm -v "$HOME/.codex/sessions:/sessions:ro" -v "$PWD/.lore:/data" \
  mancube/loregraph:v0.4.0 index --source codex --sessions /sessions --data-dir /data

docker run --rm -v "$PWD/.aider.chat.history.md:/aider.md:ro" -v "$PWD/.lore:/data" \
  mancube/loregraph:v0.4.0 index --source aider --sessions /aider.md --data-dir /data
```

Models are read as transcripts are ingested. For transcripts indexed by an earlier version, run `index --full` once.

### Brief a session that is starting

```bash
lore context --repo "$(basename "$PWD")" --budget 1500 --data-dir /data
# ## Decisions of record
# - We will use a write-ahead log in front of redb rather than one big transaction. · session b2b2b2b2… · commit 2203f1d…
# ## Recent sessions
# - A crash between two table writes left an order without its lines. — codex · 10 turns
```

It prints a cursor; pass it back as `--since '<cursor>'` and you get only what changed.

### Give an agent the memory, over MCP

The MCP server speaks stdio, so run the container with `-i`. `--read-only` lets several agents serve one graph:

```bash
docker run --rm -i -v "$PWD/.lore:/data" \
  mancube/loregraph:v0.4.0 mcp --read-only --data-dir /data
```

Register that command wherever your agent takes an MCP server. It offers `memory.search`, `memory.recall_decision`, `memory.related`, `memory.timeline`, `memory.context` and `memory.note`.

### Share a scrubbed, sealed copy

The receiver makes a key pair once and sends you the `age1pq1…` line it prints:

```bash
mkdir -p keys && docker run --rm -v "$PWD/keys:/keys" \
  mancube/loregraph:v0.4.0 keygen /keys/me.key
```

You export for them, scrubbed and encrypted, and say what was removed:

```bash
docker run --rm -v "$PWD/.lore:/data:ro" -v "$PWD/out:/out" \
  mancube/loregraph:v0.4.0 \
  export --share --encrypt-to "age1pq1…" -o /out/shared.lore --data-dir /data
# scrubbed for sharing (share-v1): 9 home_path, 16 person, 35 session_id, 35 transcript_path
```

They preview, then merge. Importing is an upsert, so doing it twice changes nothing:

```bash
docker run --rm -v "$PWD/in:/in:ro" -v "$PWD/keys:/keys:ro" -v "$PWD/.lore:/data" \
  mancube/loregraph:v0.4.0 \
  import /in/shared.lore --identity /keys/me.key --dry-run --data-dir /data
# would add    148 new node(s), 0 already known · 191 new edge(s), 0 already known
```

To move **your own** memory to a new machine, export with `--with-vectors` instead of `--share`.

### Sign an export, and check one

```bash
openssl rand -hex 32 > keys/sign.key          # a 32-byte Ed25519 key, hex — keep it private
docker run --rm -v "$PWD/.lore:/data:ro" -v "$PWD/out:/out" \
  mancube/loregraph:v0.4.0 export -o /out/graph.lore --data-dir /data
docker run --rm -v "$PWD/out:/out" -v "$PWD/keys:/keys:ro" \
  mancube/loregraph:v0.4.0 \
  attest sign --key /keys/sign.key --signer "platform team" -o /out/graph.att.json /out/graph.lore

docker run --rm -v "$PWD/out:/out:ro" mancube/loregraph:v0.4.0 \
  attest verify -a /out/graph.att.json --key <public key, hex> /out/graph.lore
# OK  /out/graph.lore: signed by ba748179… (platform team)
```

The public key is the `public_key` field of the attestation file; get it from the signer by a channel you trust. Pass `--key` when you verify: without it the check only shows the file is internally consistent. Exit `0` verified, `1` refused, `2` could not check.

### Keep it fresh

```bash
docker run -d --name lore-watch --restart unless-stopped \
  -v "$HOME/.claude/projects:/sessions:ro" -v "$PWD/.lore:/data" \
  mancube/loregraph:v0.4.0 \
  watch --source claude_code --sessions /sessions --data-dir /data --interval 30
```

`watch` reads only what is new. With `--sessions` it takes one `--source` at a time.

### Read the API

With `serve` running (step 2):

```bash
curl -s http://127.0.0.1:7700/v1/version
# {"name":"loregraph","version":"0.4.0","features":["mcp","attest"]}
curl -s 'http://127.0.0.1:7700/v1/summary?top=3'     # counts by kind, agents and their models
curl -s 'http://127.0.0.1:7700/v1/history'           # the dated events, oldest first
curl -s 'http://127.0.0.1:7700/v1/search?q=order%20store&k=5'
```

## Commands

| Command | What it does |
|---|---|
| `index --sessions <dir> --repo <dir> --data-dir <dir>` | ingest transcripts + repo into the graph (idempotent; redacts secrets on ingest). `--source claude_code\|codex\|aider\|all`, `--full` to re-read everything, `--history N` for how many commits the timeline keeps |
| `serve --addr 0.0.0.0:7700 --expose --data-dir <dir>` | the canvas + JSON API |
| `ask "<query>" [-k N] [--json] [--intent <kind>]` | headless recall → decision + session + file + commit |
| `context [--repo <name>] [--since <cursor>] [--budget N]` | the continuity brief for a session that is starting |
| `mcp [--read-only]` | the MCP memory server over stdio (run with `docker run -i`) |
| `watch --source <id> --sessions <dir> [--interval S]` | poll and ingest only what is new |
| `export [-o <file>] [--share] [--encrypt-to <recipient>] [--with-vectors] [--since-tag/--until-tag]` | write the graph to one file |
| `import <file> [--identity <file>] [--dry-run]` | merge a bundle in — an upsert, safe to run twice |
| `keygen <file>` | a key pair for receiving encrypted bundles |
| `attest sign` / `attest verify` | sign a bundle, or check a signature |
| `forget <id>` / `retention --max-age-days N` | delete a memory, or everything past a limit (`--dry-run` first) |
| `intent status/classify/label/train` | inspect and train the local intent router |
| `doctor` · `version` | what each connector discovers · the version |

Not useful in a container: `install-hooks` (it writes hooks into your agent's and git's config on the host) and `daemon` (a Unix socket for local clients). Use the release binaries for those.

## What's inside the graph

- **Value nodes** — decisions, implementations and turns, each anchored to a `session_id` **and** the contemporaneous repo `commit`, so you can answer *who decided what, when, and which code it shaped*.
- **History** — commits with their message, author and size; sessions with their agent and the models they used.
- **Provenance edges** — `DecidedIn`, `Implements`, `Touches` (turn ↔ file), `ChangedBy` (commit), `Continues` (session lineage, across agents), `Supersedes`.
- **Durable store** — redb + a crash-safe write-ahead log; re-running `index` is a content-addressed, idempotent upsert.

## Air-gap friendly

This image makes **zero network calls** — it only reads the local files you mount. It runs disconnected, on a laptop, in a locked-down CI runner, or on an air-gapped host; distroless/static + nonroot keeps the attack surface to just the binary. Signing, verifying, scrubbing and sealing a bundle are all local.

## Limits worth knowing

- A commit is counted for an agent when it was made **during** that agent's session, not **by** it: git records an author, not an agent.
- The timeline replays what each commit touched, not the code as it stood at that commit.
- The canvas is the PoC renderer: it opens on the newest 400 nodes of a graph and brings in more as you click, search or replay.

## License

Apache-2.0. The name `loregraph` (binary `lore`) is a working title.
