# loregraph API reference

The two machine surfaces of `lore`: the **HTTP API** behind `lore serve`
(default `127.0.0.1:7700`) and the **MCP tools** behind `lore mcp` (stdio,
`--features mcp`). Source of truth: the axum router in
[`src/api.rs`](../src/api.rs) (`build_router`) and the `#[tool]` definitions in
[`src/mcp.rs`](../src/mcp.rs); regenerate this file when they change.

**Authentication: none — by design.** Both surfaces are local-trust: the HTTP
listener binds **loopback** by default and the MCP transport is stdio (the
process is the trust boundary). See
[OPERATIONS.md § Security posture](./OPERATIONS.md#security-posture) before
exposing `:7700` any wider.

The HTTP API is deliberately **read-only** (all routes are `GET`); the only
write path anywhere is the MCP `memory.note` tool — and in a read-only server that write goes
to an inbox segment the next writer drains (`ARCHITECTURE.md` §9.4), never into a store this
process does not own. Node ids are `u128`, so the
wire serializes them as **strings** (JS-number-safe). Bulk responses carry each
node's `summary`, never the full `body` — only the `/v1/node/{id}` drill-down
includes `body`.

---

## HTTP API (`lore serve`)

### GET /healthz

Liveness. `200` with body `ok`.

### GET /v1/graph

A bounded slice of the graph for canvas boot: the newest nodes (by
`last_updated_ms`) plus every edge whose two endpoints are both in the slice.

Query params: `limit` (default 400, max 5000), `types` (comma-separated node
kinds, case-insensitive — e.g. `Decision,Session`; kinds are the wire tags:
`decision`, `implementation`, `session`, `turn`, `file`, `symbol`, `commit`,
`repo`, …).

```bash
curl -s 'http://127.0.0.1:7700/v1/graph?limit=2&types=Decision'
# -> {"nodes":[{"id":"301303739861971787360242600591780780345","kind":"decision",
#      "label":"Let's use redb for the durable store instead of sled — …",
#      "summary":"…","provenance":{"source_tool":"claude_code",
#      "native_session_id":"demo-claude-code","commit":null,…},
#      "attrs":{…},"first_seen_ms":…,"last_updated_ms":…}],
#     "edges":[{"from":"…","to":"…","kind":"decided_in","weight":1.0}]}
```

### GET /v1/graph/neighbors

BFS neighborhood around one node — the canvas's anti-hairball on-open call.
Query params: `id` (required, a node id string), `depth` (default 1, max 3),
`limit` (default 200, max 2000).
An unparsable `id` returns an **empty graph** (`200`), not an error.

The answer is the seed plus at most `limit` neighbors — most recently updated
first — and the edges among them. `total` is how many neighbors the seed has
before the cap, so `total > nodes.length - 1` means you are looking at a part.
A hub such as a repo node has thousands.

```bash
curl -s 'http://127.0.0.1:7700/v1/graph/neighbors?id=3013037…&depth=1&limit=150'
# -> {"nodes":[…the seed + up to 150 neighbors…],"edges":[…],"total":5981}
```

### GET /v1/version

Which build is answering: its version and the opt-in features it was compiled
with. The canvas shows it beside the name.

```bash
curl -s 'http://127.0.0.1:7700/v1/version'
# -> {"name":"loregraph","version":"0.4.1","features":["mcp","attest","encrypt"]}   # a release build
```

### GET /v1/summary

What is in the graph, by kind — counted over the **whole store**, not the
slice a canvas holds. Query params: `top` (default 5, max 50), how many nodes
to name per kind.

`agents` says which agents the memory came from: for each, its `sessions`,
`turns`, and the `models` that wrote those turns (most turns first; empty when
the transcripts named none or were indexed before models were read).

`kinds` is ordered by count, largest first. Each kind's `top` is its most
connected nodes: by `degree` (edges touching the node), ties to the most
recently updated. This is the canvas's Overview panel.

```bash
curl -s 'http://127.0.0.1:7700/v1/summary?top=3'
# -> {"nodes":108280,"edges":113489,
#     "kinds":[{"kind":"symbol","count":…,
#               "top":[{"id":"…","label":"…","degree":…,"last_updated_ms":…}]},…]}
```

### GET /v1/history

The dated events in the graph, oldest first — the axis of the canvas's
timeline replay. An event is a node whose time is when it *happened*:
commits, sessions, turns, decisions, implementations, patterns, debt signals.
Files, symbols and frameworks are not events: they carry the time `lore index`
read them, which is one instant for a whole repo.

An event from an agent's session carries `agent` (`claude_code`, `codex`,
`aider`) and, for a turn whose transcript named one, `model`. Commits carry
neither.

Query params: `limit` (default 5000, max 20000). When the graph holds more,
the **oldest** are dropped and `total` says how many there are.

```bash
curl -s 'http://127.0.0.1:7700/v1/history'
# -> {"total":458,"events":[{"id":"…","kind":"commit","label":"c0ccc02f","t":1795…},…]}
```

### GET /v1/history/context

What a period of the history amounts to — the counts behind the replay's
running commentary. Where a frame is a picture of the period's tail, this is a
total over all of it.

Query params: `since`, `until` (ms since the epoch; default: everything),
`top` (default 8, max 50) for the length of each ranked list.

`agents` is the same breakdown as `/v1/summary`'s, over the period, plus
`commits_during`: commits whose time falls inside one of that agent's sessions.
It means *during*, not *by* — git records an author, not an agent — and two
agents with sessions open at once both count the commit.

`insertions` / `deletions` are summed over the commits that recorded a size,
and `sized_commits` says how many did: a graph indexed before sizes were kept
has commits and no sizes. `top_files` and `authors` rank by commits in the
period. An author's `id` is its `person` node, absent on a graph indexed before
authors were nodes.

```bash
curl -s 'http://127.0.0.1:7700/v1/history/context?since=1795000000000&until=1796000000000'
# -> {"from_ms":…,"to_ms":…,"events":{"commit":212,"turn":31,…},"commits":212,
#     "files_changed":4310,"insertions":88214,"deletions":20977,"sized_commits":212,
#     "files_touched":1422,"top_files":[{"id":"…","label":"store.rs","path":"src/store.rs","commits":19}],
#     "authors":[{"id":"…","label":"…","commits":212}],"decisions":[…]}
```

### GET /v1/history/frame

The graph as of a moment: the last `tail` events at or before `until`, each
with up to `fanout` of the nodes it touched, and the edges among them. One
frame of the replay; a frame depends only on its parameters, so stepping back
is the same call as stepping forward.

Query params: `until` (ms since the epoch; default: now), `since` (ms; default:
the beginning — the start of the period being replayed, which the trailing
window will not reach behind), `tail` (default 40, max 500), `fanout` (default
10, max 50). At most 2000 nodes come back, events first. `total` is the number
of events from `since` up to and including `until`.

```bash
curl -s 'http://127.0.0.1:7700/v1/history/frame?until=1795000000000&tail=40&fanout=10'
# -> {"nodes":[…],"edges":[…],"total":212}
```

### GET /v1/search

Ranked recall — the HTTP twin of `lore ask` / MCP `memory.search`. Query
params: `q` (required), `k` (default 12, max 100). Never errors on a thin
index: with no semantic vectors it **degrades** to a lexical scan and says so.

```bash
curl -s 'http://127.0.0.1:7700/v1/search?q=storage%20engine&k=2'
# -> {"query":"storage engine","degraded":false,"results":[
#      {"id":"1962679…","score":0.199,"kind":"Turn",
#       "label":"What storage engine should we use for the durabl",
#       "snippet":"What storage engine should we use for the durable graph?",
#       "why":"semantic",
#       "provenance":{"source_tool":"claude_code","native_session_id":"demo-claude-code",
#                     "commit":null,"confidence":1.0,"extractor":"deterministic-v1",…}}]}
```

`why` says how each hit surfaced: `semantic` (vector index), `graph`
(neighborhood hop from a hit), or `lexical` (exact/BM25 text match).
`provenance` is the wedge: `source_tool`, `native_session_id`, `commit`,
`confidence`, `extractor` — citable who-decided-what-when.

### GET /v1/context

The continuity brief (`ARCHITECTURE.md` §9.5) — the same pack `lore context` prints and the
MCP `memory.context` tool returns. Read-only, like every route here.

| Param | Type | Default | Meaning |
|---|---|---|---|
| `repo` | string | the working directory's repo, else the store's only one | scope: a repo path, or the tail of one |
| `focus` | string | — | what the caller is about to work on; biases the brief (still inside `repo` — see below) |
| `since` | string | — | a `cursor` from a previous pack → returns only what changed |
| `budget` | int | 1500 | token budget (clamped to 64…32000) |

```console
$ curl -s '127.0.0.1:7700/v1/context?repo=.&budget=800' | jq '{cursor, up_to_date, used_tokens, dropped}'
{
  "cursor": "lore1:71adefc6:1757000000000",
  "up_to_date": false,
  "used_tokens": 612,
  "dropped": { "files": 3 }
}
```

The response carries `sections` (`decisions`/`notes`/`focus`/`sessions`/`files`, each an array
of items with provenance) and `markdown` — the paste-ready rendering.

`as_of_ms` is **the graph state the pack reflects** — the same watermark inside `cursor`,
rendered into the brief's header as `· memory as of <ts>`. It is deliberately not the time the
pack was produced: the whole pack is a pure function of the store's contents, so two calls over
an unchanged graph return byte-identical responses and a brief is safe to use as a cached prompt
prefix. `0` means nothing was observed in this scope, and the header omits the clause rather
than printing 1970. (It replaces `generated_ms`, which was wall-clock and invalidated a cached
prefix at every minute boundary — see [`EFFICIENCY.md`](./EFFICIENCY.md).) `dropped` counts what the
budget could not fit, per section; a non-zero count means "raise `budget` or ask something
narrower", never that the brief silently ended early. An unusable `since` (corrupt, or issued
for another scope) returns a **full** brief with `reset: true` and `reset_reason`, never an
error.

Every section obeys `repo`, `focus` included: its results come from the same whole-store recall
`/v1/search` uses, so each is re-tested against the scope before it reaches the brief and
another project's memory cannot arrive through it. Hand-written notes are the exception on
purpose — they are scoped by topic and appear in every brief.

### GET /v1/node/{id}

Side-panel drill-down: the full node **including `body`** (the complete text).
Always `200`; an unknown or unparsable id yields `{"node":null}`.

```bash
curl -s http://127.0.0.1:7700/v1/node/301303739861971787360242600591780780345
# -> {"node":{"id":"…","kind":"decision","label":"…","summary":"…","body":"…",
#             "provenance":{…},"attrs":{…},…}}
```

### GET /v1/timeline

Nodes ordered by `first_seen_ms` (oldest first) for the canvas time-scrub.
Query params: `limit` (default 200, max 2000).

```bash
curl -s 'http://127.0.0.1:7700/v1/timeline?limit=1'
# -> [{"id":"…","kind":"session","label":"session demo-cla","summary":"…",…}]
```

### Everything else — the embedded canvas SPA

Any unmatched path falls through to the embedded pan/zoom canvas
([`src/ui.rs`](../src/ui.rs), rust-embed — no Node toolchain, works
air-gapped). Registered as the router fallback so it can never shadow a
`/v1/*` route.

```bash
curl -s -o /dev/null -w '%{http_code} %{content_type}\n' http://127.0.0.1:7700/
# -> 200 text/html; charset=utf-8
```

---

## MCP tools (`lore mcp`, stdio)

Present in the released binaries and Docker image; when building from source, add
`--features mcp` (without it, `lore mcp` prints
this contract and exits). Transport is **stdio JSON-RPC** — wire it into an
agent, don't script it by hand:

```jsonc
// project .mcp.json (Claude Code)
{ "mcpServers": { "loregraph": { "command": "lore",
                                 "args": ["mcp", "--data-dir", ".lore"] } } }
// or: claude mcp add loregraph -- lore mcp --data-dir .lore
```

Six tools — five reads and **one append-only write** (`memory.note`; nothing
over MCP can delete or overwrite). Results come back as pretty-printed JSON in
the tool result's text content.

### memory.context

**Start here.** The continuity brief for a repo: decisions of record, notes, recent sessions,
files in play, and (given a `focus`) what is relevant to the work at hand — budgeted to a token
count and rendered as markdown the model can read directly.

| Arg | Type | Default |
|---|---|---|
| `repo` | string | the working directory's repo, else the store's only one |
| `focus` | string | — |
| `since` | string | — |
| `budget` | int | 1500 |

```jsonc
// → { "repo": ".", "focus": "retry budget" }
{
  "cursor": "lore1:71adefc6:1757000000000",
  "delta": false, "reset": false, "up_to_date": false,
  "used_tokens": 612, "budget_tokens": 1500,
  "dropped": { "files": 3 },
  "brief": "# loregraph context — /home/me/src/app\n\n## Decisions of record\n- …",
  "sections": { "decisions": [ … ], "notes": [ … ], "sessions": [ … ], "files": [ … ] }
}
```

**Keep the `cursor` and pass it back as `since`.** The next call then returns only what changed
— usually nothing, which comes back as `up_to_date: true` and a one-line brief. That is the
difference between resuming a session for a couple of dozen tokens and re-reading everything
you already had. A cursor that is corrupt or from another scope resets to a full brief with
`reset_reason` set; it is never an error.

### memory.search

Free-text recall → ranked evidence + provenance. The MCP twin of
`GET /v1/search` / `lore ask`.

| Arg | Type | Default |
|---|---|---|
| `query` | string | *required* |
| `k` | int | 8 (max 50) |

```json
// tools/call {"name":"memory.search","arguments":{"query":"storage engine","k":3}}
{ "query": "storage engine", "degraded": false,
  "results": [ { "id": "1962679…", "kind": "Turn", "label": "…", "snippet": "…",
                 "score": 0.199, "why": "semantic",
                 "provenance": { "source_tool": "claude_code",
                                 "native_session_id": "demo-claude-code",
                                 "commit": null, "confidence": 1.0, … } } ] }
```

`label` depends on `kind`: a `File` is its repo-relative path (`src/store.rs`, since 0.4 — it
was the basename, so several `main.rs` read the same), a `Symbol` is `name (path/of/its/file)`,
and every other kind is the node's own label.

### memory.recall_decision

Recall prior **decisions** about a topic (recall filtered to `Decision` nodes),
with the rationale text and the session/commit they were made in.

| Arg | Type | Default |
|---|---|---|
| `topic` | string | *required* |

```json
// tools/call {"name":"memory.recall_decision","arguments":{"topic":"durable store"}}
[ { "id": "3013037…", "topic": "durable store",
    "decision": "Let's use redb for the durable store instead of sled — …",
    "session": "demo-claude-code", "commit": "aa5c73d2…", "confidence": 0.5 } ]
```

### memory.related

Graph neighborhood (depth 1) around the best recall match for an anchor —
"what touches this file/symbol/topic".

| Arg | Type | Default |
|---|---|---|
| `anchor` | string (file path, symbol, or free text) | *required* |

Returns `{ anchor, seed, nodes: [{id, kind, label}], edges: [{from, to, kind}] }`;
an anchor with no match returns empty `nodes`/`edges`, not an error.

### memory.timeline

Recent memory nodes, **newest first** by `first_seen_ms`.

| Arg | Type | Default |
|---|---|---|
| `limit` | int | 20 (max 200) |

Returns `[{ id, kind, label, first_seen_ms }]`.

### memory.note

The single write: append a decision/note to the graph so it can be recalled
later. Append-only — it never deletes or overwrites; notes are curated by
humans in the canvas. The text is **secret-redacted before persist**, exactly
like every other ingest path, and stored with `source_tool: "mcp"` /
`extractor: "manual"` provenance.

| Arg | Type | Default |
|---|---|---|
| `text` | string | *required* (empty → `invalid_params` error) |
| `topic` | string | none |

```json
// tools/call {"name":"memory.note","arguments":{"text":"We pin redb 2.x — 3.x changes the file format.","topic":"storage"}}
{ "ok": true, "id": "2874650…" }
```

---

## Library: a store encrypted at rest (`lore::at_rest`)

The engine ships no cipher. This is the seam an embedder that does ship one plugs into. Source of
truth: [`src/at_rest.rs`](../src/at_rest.rs) and `Store::open_at_rest` in
[`src/store.rs`](../src/store.rs).

| Item | What it is |
|---|---|
| `trait AtRest: Send + Sync + Debug + 'static` | the cipher. `graph_backend(File) -> io::Result<Box<dyn redb::StorageBackend>>` holds `graph.redb`; `seal_record(RecordPlace, &[u8])` / `open_record(RecordPlace, &[u8])` seal and open each WAL record, bound to its place |
| `struct RecordPlace { generation, index }` | where a WAL record sits: the log's generation, moved on in the same commit as every checkpoint (kept in the sealed database), and the record's index in that log |
| `Store::open_at_rest(dir, Arc<dyn AtRest>) -> anyhow::Result<Store>` | open (or create) a store read-write through the cipher |
| `const MAGIC: &[u8; 8]` | the first bytes of a sealed `graph.redb`, which an implementation writes at offset 0 |
| `fn is_sealed(&Path) -> bool` | whether a file starts with `MAGIC` |
| `pub use redb` | the engine's own redb, to implement `StorageBackend` against the same version |

```rust
use std::sync::Arc;
use lore::{at_rest::AtRest, store::Store};

fn open(dir: &std::path::Path, cipher: Arc<dyn AtRest>) -> anyhow::Result<Store> {
    let mut store = Store::open_at_rest(dir, cipher)?; // every byte of graph.redb and the WAL goes through it
    store.add_note(Some("ops"), "rotate the staging keys on the 1st")?;
    store.save()?;
    Ok(store)
}
```

Behaviour:
- **Read-write only.** A sealed store has no read-only snapshot, so no daemon or swarm of readers
  shares it.
- **Plain and sealed never mix.** Every plain open refuses a sealed store by name ("encrypted at
  rest; it opens only with its key"). That covers `Store::open`, `open_read_only`, `open_auto`,
  and so `lore index`, `ask`, `mcp` and `serve`. `open_at_rest` refuses a plain store ("not
  encrypted at rest").
- **A WAL frame whose CRC holds but which does not open at its place stops the open.** That is
  the wrong key, tampering, or a record moved, copied or brought back from an older log, never a
  torn tail. A torn tail is still found by the CRC and cut off, as for a plain store. The one
  other log accepted is one entirely of the previous generation: a crash between a checkpoint's
  commit and the log's truncation leaves exactly that. Its records are already in the database,
  so it is emptied on open, whole or with its tail cut off; neither loses anything.
- **A sealed store takes no inbox segments.** It is never opened read-only, so nothing of its own
  writes one; a segment found there is left in place with a warning.
- **The rest of the store API is unchanged** on a sealed store: ingest, notes, `forget`, `save`,
  checkpoint, export.
