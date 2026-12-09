# loregraph — Architecture

> The internals: the durable graph store + crash-safe commit protocol, the
> content-addressed graph model, the ingest pipeline, the retrieval engine, the
> canvas, and the engine seams. For the phased build plan and the crate stack, see
> [`PLAN.md`](./PLAN.md); for what the graph holds and how recall ranks, the README's
> [Where it stands](./README.md#where-it-stands).
>
> Status: **early PoC — the core slice runs** (`index` / `ask` / `serve` / `mcp` /
> `doctor` / `intent`). Last updated 2026-09-22 (0.2.0: the judgment seam, §7.1).

loregraph (package `loregraph`, lib/bin `lore`) is **one process, one static binary** with
no external services. Two producers — chat transcript ingest and repo crunch — feed a
single durable **memory knowledge graph**; consumers — the canvas SPA and the read-only MCP
server — read it. The two halves are decoupled by a crash-safe **WAL → redb** commit
protocol so **heavy work runs off the ingest hot path**.

## 0. As-built vs design target

This doc describes both the **design** (the durable vision) and the **as-built** PoC. They
have diverged as the PoC favored concrete, dependency-light types over the fully-abstracted
seam design; this table is the single source of truth for what runs today. Sections below
carry **As-built** notes where they differ from the original design prose.

| Component | As-built today | Design target (deferred) |
|---|---|---|
| Ingest path | **Synchronous** — `ingest_session` / `ingest_repo` build a `WalRecord` batch → WAL append+fsync → apply to memory; `save()` checkpoints to redb | async single-writer task + bounded mpsc + background indexer |
| Refresh | **Incremental** — per-transcript `cursors` (fingerprint + offset): unchanged files skipped, grown ones tail-read; `lore watch` polls, `lore install-hooks` writes the triggers (§9.1) | filesystem-event watcher |
| Process model | **One writer, any number of snapshot readers** — a reader rehydrates and releases redb's lock; `Store::reload` catches it up; read-only notes go to an inbox the writer drains (§9.3–9.4) | a daemon owning the data-dir, thin clients over a socket |
| Continuity | **`context::build`** — budgeted, delta-aware brief over a `lore1:` cursor, on CLI / MCP / HTTP; `Continues` session lineage (§9.5) | — |
| WAL record | `WalRecord` = `Node \| Edge \| Vector` (CRC-framed) | `NormalizedEvent` stream |
| redb tables | `nodes`, `edges`, `vectors` (raw f32 LE bytes), `meta` (embedder id/dim), `cursors` (per-transcript read state) | `+ adj`, `chash`, `watermark`, Parquet tier |
| Dedup / re-index | content-addressed `NodeId` upsert (idempotent); **per-source cursors + delta checkpoint** (§9.1–9.2) | (shipped early) |
| Embedder | `DynEmbedder` enum (`HashEmbedder` default \| `StaticEmbedder` GloVe word-vectors \| `NeuralEmbedder` candle BERT, `--features neural`), **runtime-selected via env**; id+dim stamped in `meta`, mismatch refused | — |
| Vector index | `VectorIndex` enum: `BruteForceIndex` (exact cosine, id→slot map, O(1) upsert) default \| pure-Rust **HNSW** behind `--features index-hnsw` (build-time swap, same seam, rebuilt from redb on open) | usearch |
| Retriever | `ask::recall_with_plan(store, query, k, plan)` — R1 kind-prior + value-node semantic set, graph hop, exact-lexical, **BM25 fallback**, R4 centrality (value nodes) + supersession finalize, now scored through a `RetrievalPlan` (§7.1). `recall()` = the **baseline** plan, identical to 0.1.1 | `Retriever` trait + `HybridRetriever` + `RecallQuery{weights,seed,…}` |
| Judgment / intent | **`RetrievalPlan` + a 3-tier router** (§7.1): external System-1 provider, hosted or self-hosted (`--features systemone`) → `OnboardHead` (logistic regression over the store's own embeddings, trained on the user's labels) → cue heuristic. Opt-in via `LORE_INTENT_ROUTING`; the floor is deterministic and never fails | routing on by default once recall@k per intent is measured (PLAN.md §5.4 J7); re-ranking (J5) and the extraction gate (J6) |
| commit-provenance | **gix in the default build** — `Commit` nodes, `File`-`ChangedBy`, contemporaneous `commit` stamped on sessions (`same_git_tree` guard) | (was Beta; shipped early) |
| Decision extraction | deterministic cue-phrase + noise/substance filter (`is_low_value_turn`); **`byo-llm` scaffolded** behind a feature | byo-llm wired into ingest; Pattern/DebtSignal |
| Canvas | **hand-rolled Canvas2D force sim** in `frontend/app.js` (no build step) | vendored Cytoscape.js → Sigma.js, server-side layout precompute |
| MCP | **real `rmcp` stdio server** behind `--features mcp`, six tools (`memory.context` + the five read/note tools) | + Streamable-HTTP transport, resources/prompt (planned) |
| Transfer | **`lore export` / `lore import`** — a versioned JSONL bundle; merge is a content-addressed upsert (idempotent, union of two graphs), vectors rebased to the importer's embedder, `--dry-run` from a read-only snapshot (PLAN.md §5.5) | per-repo scoping; signed/attested bundles |
| Parquet / DataFusion | not built | Beta analytical tier |

Engine seams are **concrete types today** (`Store`, `MemGraph`, `BruteForceIndex`,
`DynEmbedder`, `ask::recall`), not the object-safe traits §7 sketches — that abstraction is
deferred until a second backend actually needs it.

## 1. System context

[![loregraph system context](docs/images/architecture-system-context.png)](docs/images/architecture-system-context.png)

<sub>Redrawn from the Mermaid source below. The drawing merges the three transcript
sources into one read-only node, merges the SessionSource connectors with the repo
crunch into one ingest stage, merges the axum/SPA and MCP surfaces with the developer
and agent that consume them, and does not draw the planned Parquet/DataFusion tier —
it is not built. Source:
[`docs/images/architecture-system-context.html`](docs/images/architecture-system-context.html).
The same topology as Mermaid, for diffing and for editing the drawing from:</sub>

```mermaid
flowchart TB
  subgraph sources ["sources (read-only — the user's own data)"]
    cc["Claude Code JSONL<br/>~/.claude/projects/&lt;slug&gt;/*.jsonl"]
    cdx["Codex CLI rollouts (JSONL)"]
    aid["aider history (markdown)"]
    repo["repo + git history (gix)"]
  end

  subgraph lore ["lore — single static binary · CLI: index / serve / ask / mcp / doctor"]
    direction TB
    ing["SessionSource connectors (claude_code · codex · aider)<br/>discover → read → lower + redact → CanonicalSession"]
    crunch["repo crunch — coderepo::scan + git::mine<br/>Repo/File/Symbol/Framework nodes · Commit + ChangedBy edges"]
    st["Store::ingest_session / ingest_repo — synchronous<br/>decision extract (cue-phrase) · embed (DynEmbedder)<br/>→ WalRecord batch"]
    wal[("WAL — CRC-framed<br/>append + fsync = the ACK boundary")]
    mem["MemGraph (petgraph) + VectorIndex<br/>BruteForce (default) / HNSW (--features index-hnsw)"]
    db[("redb store<br/>tables: nodes · edges · vectors · meta")]
    ret["ask::recall() — semantic seeds · graph hop ·<br/>exact-lexical · BM25 fallback · supersession finalize"]
    api["axum :7700 + canvas SPA (rust-embed)<br/>/v1/graph /v1/graph/neighbors /v1/search<br/>/v1/node/{id} /v1/timeline"]
    mcp["MCP server — rmcp stdio (--features mcp)<br/>memory.search / recall_decision / related / timeline / note"]
    pq[("Parquet + DataFusion analytics (planned — Beta)")]
  end

  agent["AI coding agent / MCP client"]
  human["developer (browser)"]

  cc & cdx & aid --> ing --> st
  repo --> crunch --> st
  st --> wal
  wal -->|"after fsync: apply batch"| mem
  st -->|"save() — ONE redb txn, then truncate WAL"| db
  db -->|"rehydrate on open (scan + WAL-tail replay)"| mem
  mem --> ret
  ret --> api & mcp
  api --> human
  mcp -. "self-recall before re-asking" .-> agent
  db -.-> pq
```

**Altitude boundary (stated once).** loregraph is the session-memory / knowledge-graph
layer; it is **not** a wire cache (that is recall, module 61 — it avoids re-*calling* the
model; loregraph avoids re-*asking* the agent), **not** a trace/eval store (that is
evald, module 62; loregraph *may* read through an evald store as one more source rather
than re-ingesting spans), and **not** an MCP gateway (that is MCPdef, module 58; loregraph
is one MCP *server* MCPdef can front and govern). They compose at different altitudes; no
runtime coupling, no cross-workspace build dependency.

## 2. The store + crash-safe commit protocol

The durability spine is the house WAL/watermark protocol (the same pattern evald uses
for its hot→cold Parquet commit, adapted here to graph mutations instead of columnar
blocks). The unsolved problem a naive design gets wrong: a single logical ingest crosses
three stores — the WAL, the redb graph index, and (Beta) the Parquet analytical tier — so
an unframed "just write everything" can double-count or lose data on a crash. The
protocol makes the redb txn the single linearization point.

> **As-built (§2.1–§2.3):** the durability *contract* below holds, but the PoC is
> **synchronous**, not the async writer-task/background-indexer design. `ingest_session` /
> `ingest_repo` build a batch of `WalRecord`s, `commit_mutations` appends them to the WAL
> with one `fsync` (the ACK), then applies them to the in-memory `MemGraph` +
> `BruteForceIndex`. `Store::save()` is the **checkpoint**: it folds the whole in-memory
> state into redb in one write transaction, then truncates the WAL. There is no mpsc writer
> task, no separate background-indexer thread, and no Parquet staging step yet — extraction
> and embedding run inline on the ingest call. The WAL frames `WalRecord` (`Node`/`Edge`/
> `Vector`), not `NormalizedEvent`.

### 2.1 The WAL is the ACK boundary

All ingest funnels through **one in-process writer task** fed by a bounded
`tokio::mpsc` channel (backpressure via `send().await`; on overload the hosted note path
sheds with `429 + Retry-After`, never a silent drop). The writer:

1. Frames each event `[len][crc32][serialized NormalizedEvent]`.
2. Appends to a durable WAL segment and **`fsync`s before the ACK** — so client-visible
   latency is decoupled from any indexing or layout stall downstream. The event is a
   content-addressed, idempotent `IngestEvent` (upsert-node / upsert-edge / observe).

The single writer removes the multi-process file-lock problem; it is also the throughput
ceiling, which is exactly why the ACK is taken at the WAL and not after indexing.

### 2.2 The background indexer commits in ONE redb transaction

Off the hot path, the indexer folds WAL events into a `GraphBatch` (structural
extraction, chat↔code fusion, re-embedding of new text), then commits with this exact
ordering:

1. (Beta) **stage** any analytical Parquet block under a **watermark-/content-hash-derived
   name** (temp path → `fsync` file → `fsync` dir) — do **not** publish it yet.
2. In **one redb write transaction**, update `{nodes, edges, adj, chash, vec}` **and**
   advance the **watermark** (the WAL offset / per-source cursor / per-repo HEAD oid that
   this batch covers) — together, atomically. This txn is the single linearization point.
3. **Only after** that commit is durable, **publish/promote the Parquet artifact** (atomic
   rename into place), **then** truncate the WAL up to that watermark (and drop the
   in-memory hot group). Because the artifact name is derived from the batch
   watermark/hash, a retry after a crash re-creates the *same* file rather than a second
   copy — so the analytical tier cannot double-count.

### 2.3 Recovery and dedup

- **Recovery:** on open, replay every WAL event **above the redb watermark**; the
  torn/corrupt tail is detected via the length + CRC frame and truncated. Replay is safe
  because every upsert is content-addressed (`content_hash → NodeId`), so re-applying an
  already-committed event is a no-op upsert — never a double-count.
- **Idempotent re-ingest:** the same protocol means re-reading a rewritten transcript
  (aider rewrites its markdown, Cursor vacuums its SQLite) produces no duplicate nodes;
  the `chash` table collapses re-reads.
- **Consistency:** traversal reads committed redb state (consistent-but-laggy); the raw
  event-log view may union WAL-pending events. The `MemGraph` (petgraph) is **rehydrated
  from redb at boot via `scan()` and is never the source of truth** — redb is.

### 2.4 redb table layout

**As-built** (`src/store.rs`):

| Table | Key → Value | Purpose |
|---|---|---|
| `nodes` | `u128 → JSON(Node)` | durable node truth |
| `edges` | `u128(edge_key) → JSON(Edge)` | durable edge truth |
| `vectors` | `u128 → raw little-endian f32 bytes` | vector sidecar; rehydrates `BruteForceIndex`. Raw bytes (not JSON) — formatting 256 floats/vector dominated `save()` |
| `meta` | `"embedder" → JSON{id,dim}` | which embedder built the vectors; a mismatched embedder is **refused at open** |
| `cursors` | `"<source>\u{1}<path>" → JSON(SourceCursor)` | per-transcript read state: offset, content fingerprint, next turn index, session header (§9.1) |

Differences from the design above (deferred):
- **No `adj` table** — adjacency is an **in-memory** `HashMap<NodeId, Vec<edge_idx>>` on
  `MemGraph` (O(degree) neighbor edges), rebuilt on rehydrate; redb isn't queried per hop.
- **No `chash` table** — dedup is intrinsic: `NodeId = blake3(kind ‖ identity)`, so a
  re-ingested node simply upserts the same key. There's no separate content-hash index.
- **`cursors` is present; a WAL `watermark` is not** — per-transcript cursors ship (§9.1), so a
  refresh skips unchanged transcripts and tail-reads grown ones, and `save()` writes only the
  delta (§9.2). The WAL itself is still replayed whole on open and truncated after `save()`;
  a WAL watermark remains the design target.
- The `vectors` value is raw f32 bytes; the embedder id/dim lives once in `meta`, not per
  vector.

> **redb pin note:** loregraph pins **redb 4.1** (evald precedent), *not* the repo-wide
> norm (forge/recall pin redb `2`). 4.1 is a major jump (2→3→4); the store uses the redb 4.x
> API and must not copy v2-era patterns.

Analytical history (decision churn, session→file heatmaps) over **time-partitioned Parquet +
DataFusion** is a **design target (Beta), not built**.

## 3. The graph model & content-addressed identity

A typed property graph. Identity is **content, not a fresh UUID**, so re-ingest is
idempotent by construction.

```rust
/// NodeId = blake3(kind_tag ‖ canonical_identity) -> u128.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub u128);

pub enum NodeKind {
    Session, Turn,                 // chat atoms
    Decision, Implementation,      // the value nodes (provenance-anchored)
    Pattern, DebtSignal,           // ADVISORY (heuristic; confidence + evidence)
    Repo, Module, File, Symbol,    // code graph
    Manifest, Package,             // PRECISE dependency graph
    Commit,                        // git history
    Framework, Tooling, DataSource, DesignDoc, Concept, Person,
}

pub struct Node {
    pub id: NodeId,
    pub kind: NodeKind,
    pub label: String,                 // human display label for the canvas
    pub props: serde_json::Value,      // kind-specific, schema-validated per kind
    pub content_hash: [u8; 32],        // blake3 of the canonical identity payload
    pub provenance: Provenance,        // where this fact came from
    pub status: NodeStatus,            // Proposed | Active | Superseded | Rejected
    pub first_seen_ts: i64,            // immutable formation time (drives time-scrub)
    pub last_updated_ts: i64,          // bumped on every re-ingest that touches it
    pub embedder: Option<EmbedderId>,  // which model produced this node's vector (drift guard)
}

pub enum EdgeKind {
    DecidedIn, Implements, Supersedes, Mentions, DerivedFrom,  // chat ↔ decision
    Touches,    // {turn, node, span, contemporaneous: Oid, stale: bool} — the fusion edge
    Produced,   // Decision/Implementation -> File/Symbol it shaped
    Contains, Defines, Imports, DependsOn, References,         // code graph
    ChangedBy, CoChangesWith, Exhibits, Uses, RelatesTo,
}

pub struct Edge { pub src: NodeId, pub dst: NodeId, pub kind: EdgeKind,
    pub weight: f32, pub provenance: Provenance, pub created_at: i64 }

pub struct Provenance {
    pub native_session_id: String, pub native_path: Option<PathBuf>,
    pub connector_version: String,     // version-gated parse branches
    pub commit: Option<String>, pub span: Option<(usize,usize)>,
    pub source_priority: u8,           // native > proxy > export (cross-source dedup)
    pub confidence: f32, pub extractor: ExtractorId, // deterministic-v1 | byo-llm-v1 | manual
}
```

> **As-built `Node`** (`src/model.rs`) — flatter than the design above:
> ```rust
> pub struct Node {
>     pub id: NodeId,                  // u128 = blake3(kind_tag ‖ identity)[..16]
>     pub kind: NodeKind,
>     pub label: String,               // short display/identity text
>     pub body: String,                // full searchable/embeddable text (redacted)
>     pub summary: String,             // T2: single-line distillation; what recall returns
>     pub provenance: Option<Provenance>,
>     pub attrs: BTreeMap<String, String>,   // kind-specific (e.g. file path, commit oid)
>     pub first_seen_ms: i64,          // immutable (time-scrub); last_updated_ms moves
>     pub last_updated_ms: i64,
> }
> ```
> Not yet present (design targets): a typed `props` blob (we use `attrs: BTreeMap`), an
> on-node `content_hash` (identity *is* the id), a `status` enum (supersession is an edge +
> a recall-time filter, §5), and an on-node `embedder` id (it's stamped once in the redb
> `meta` table). The `summary` field (T2) is **new** vs the original design. `Provenance` is
> as written, and `commit` is now populated by gix (the contemporaneous repo commit, §4).
> Re-read is a no-op upsert because the **id is content-addressed** — there is no separate
> `chash` table.

**Identity payloads** (canonicalized, then blake3'd): see PLAN.md §2.2.

**Provenance is non-negotiable** — it is the wedge. Every value node carries a hard edge
back to the exact `session_id` and repo `commit`, plus the source file/turn and a hash
the agent can cite and verify. This is the one thing the nearest OSS transcript-graph tools
do not do well: they infer session scope heuristically (e.g. a common directory prefix of
edited files), with no hard edges.

**Versioning / supersession.** Decisions are immutable; a change is a *new* `Decision`
node + a `Supersedes` edge, plus a derived `status`. Retrieval defaults to `Active` and
can return the superseded chain on request — so loregraph can answer "what did we *used*
to think, and why we changed."

## 4. The ingest pipeline

Every connector does **discover → read → lower**; the graph builder only ever sees
`NormalizedEvent`s, so it is format-agnostic. The default build (serde / serde_json /
serde_yaml / blake3 / redb / chrono / uuid) is pure-Rust, zero network; the Cursor SQLite
reader (`cursor`), the OpenRouter proxy (`proxy`), and BYO-key network (`reqwest`
rustls) live behind cargo features.

```mermaid
sequenceDiagram
    autonumber
    participant FS as ~/.claude/projects · repo
    participant C as SessionSource connector
    participant R as loregraph-redact
    participant S as Store (synchronous)
    participant WAL as WAL (fsync)
    participant M as MemGraph + VectorIndex
    participant DB as redb store
    C->>FS: discover() — glob both <slug>/*.jsonl and <slug>/sessions/*.jsonl
    C->>FS: read_session(file) — raw retained, lossless
    C->>C: lower() — lenient; unknown type -> MessageKind::Unknown, never Err
    C->>R: redact text BEFORE persist & BEFORE hashing
    R-->>C: <redacted:kind:blake3-8> tokens (dedup survives)
    C-->>S: CanonicalSession (+ contemporaneous commit via git::timeline, same_git_tree guard)
    S->>S: ingest_session — Session/Turn/Decision nodes + edges,<br/>embed inline (DynEmbedder) -> WalRecord batch
    S->>WAL: append [len][crc32][record] per record + ONE fsync
    WAL-->>S: durable — ACK taken here
    S->>M: apply batch — content-addressed upserts (idempotent)
    Note over S,DB: end of lore index — save() checkpoint
    S->>DB: fold whole in-memory state in ONE redb txn (nodes/edges/vectors/meta)
    S->>WAL: truncate — only after the redb commit succeeded
    Note over M,DB: next open: rehydrate MemGraph from redb, then replay the WAL tail (no-op on re-apply)
```

**Lenient + lossless parse contract** (the format-drift defense): (1) every event keeps
its raw original; (2) unknown record types lower to `MessageKind::Unknown`, never a hard
error; (3) per-connector `version`/`cli_version` capture drives version-gated parse
branches (Codex has 3 incompatible eras — gating is mandatory); (4) golden fixtures per
known producer version in `tests/`; (5) `lore doctor` surfaces "N unrecognized lines" so
drift is visible; (6) because raw is retained, a future parser upgrade re-derives better
nodes from already-ingested data.

**Two-level dedup + cross-source resolution:** the per-source `Cursor`
(`ByteOffset | RowId | BubbleId | GenerationId | Timestamp | None`) skips already-read
input; the `content_hash` makes the upsert idempotent even on file rewrite; cross-source
duplicates resolve by `source_priority` (native > proxy > export), keeping the richest
and linking the rest as alternate provenance.

**Redaction-on-ingest** (`loregraph-redact`, the scanner chassis heuristics: provider-key regex +
Shannon entropy + `.env`/`Authorization` patterns) runs inside `lower()` **before persist
and before hashing**, so the durable store never holds plaintext secrets and dedup still
works on the redacted form. `--raw` is local-only, off by default, and loud.

**Repo crunch** is the second producer: a four-stage `discover → extract → mine → link`
pipeline (PLAN.md §4) running off the hot path. The precise legs (manifest dep graph,
gix git history/churn) and the approximate legs (heuristic symbol scanner; tree-sitter
only behind the `treesitter` feature, the lone C dep) feed the same node/edge types; the
`link` stage emits the `Touches` fusion edges anchored at the contemporaneous commit,
carried forward via gix blame/rename, marked `stale` rather than dropped.

> **As-built ingest (`src/store.rs`, `src/ingest/{claude_code,codex,aider}.rs`,
> `src/git.rs`, `src/decision.rs`):**
> - **Connectors**: Claude Code JSONL, Codex CLI rollout JSONL, and aider markdown
>   (`.aider.chat.history.md`) all ship in the default build; Cursor is still the
>   remaining design target. All three follow the same `SessionSource` seam
>   (`discover → read → lower → redact`) — lenient parse, `MessageKind::Unknown`
>   fallback, raw retained (aider retains the raw `{line_range, block}` since the
>   markdown is lossy), redaction-on-ingest.
> - **Decision extraction** is deterministic cue-phrase (`decision::extract`) plus T1
>   filtering: `is_low_value_turn` drops slash-command/control noise (`<command-name>` …) so
>   it never becomes a `Turn` node or decision, and a substance floor drops bare cue matches.
>   `byo-llm-v1` is scaffolded behind `--features byo-llm` (`src/llm.rs`), not yet wired in.
> - **gix commit-provenance shipped in the default build** (was Beta): `git::mine` builds
>   `Commit` nodes + `File`-`ChangedBy` edges from first-parent diffs, and `git::timeline`
>   stamps each session's **contemporaneous** `commit` (the commit that was HEAD when the
>   chat happened) — only when the session's cwd is the indexed repo or a subdir in the
>   **same git tree** (`same_git_tree` guard), never false provenance. The repo file-set for
>   `ChangedBy` reuses `coderepo::scan`'s single skip-filtered walk (no second `target/`-
>   descending walk).

## 5. The retrieval engine

Recall fuses semantic, graph, and lexical signals — deterministic and unit-tested against
a fixture corpus. As-built the entry point is the free function `ask::recall(store, query,
k)` (`src/ask.rs`); the `Retriever` trait + weighted `RecallQuery` below are the design
target (§0). The shipped path:

```mermaid
sequenceDiagram
    autonumber
    participant A as agent (MCP) / browser / lore ask
    participant R as ask::recall(store, query, k)
    participant VI as VectorIndex (BruteForce / HNSW)
    participant MG as MemGraph
    A->>R: query text + k
    alt vector index has entries
        R->>R: embed the query (DynEmbedder — same backend that built the index)
        R->>VI: search(qv, pool = max(40·k, 256))
        VI-->>R: cosine-scored candidates
        R->>R: R1 — keep value/chat nodes only;<br/>0.7·cos + 0.15·recency, × kind prior, + centrality (Decision/Implementation only)
        R->>MG: neighbors(top-3 seeds, 1 hop)
        MG-->>R: structurally-relevant nodes (0.35·seed + recency, × kind prior)
        R->>MG: exact-lexical pass — code atoms (Symbol/File) enter only on an exact token match in the label
    else no vector index / nothing hit
        R->>MG: BM25 over node text (IDF-weighted, length-normalized), × kind prior — degraded flag when index is empty
    end
    R->>R: finalize — supersession redirect (superseded -> superseder), rank, truncate to k
    R-->>A: Evidence[] — summary (T2) + why + citable provenance (session · commit · confidence)
```

```rust
pub struct RecallQuery { pub seed: Seed, pub k: usize, pub weights: FusionWeights,
    pub include_superseded: bool, pub kinds: Option<Vec<NodeKind>> }
pub enum Seed { Text(String), CodeRegion { file: String, span: (u32,u32) }, Nodes(Vec<NodeId>) }
pub struct Evidence { pub node: NodeId, pub kind: NodeKind, pub score: f32,
    pub why: WhySurfaced,        // SemanticMatch{sim} | GraphPath{path} | Recency | Centrality
    pub snippet: String, pub provenance: Provenance }
```

**The graph leg is load-bearing.** Default-build retrieval is lexical/structural; real
semantic recall lights up by pointing `LORE_EMBED_BACKEND=static` at a local vectors file.
recall@k does **not** live or die on embedding quality — the exact + structural provenance
links carry the wedge, so the air-gap default is honest rather than crippled.

> **As-built recall** (`src/ask.rs`) — a **free function** `recall(store, query, k)`, not the
> `Retriever`/`HybridRetriever` trait + `RecallQuery{weights,seed,include_superseded}` above
> (those are the design target). The shipped pipeline (PLAN.md §5.3 R1–R4 / T1–T2):
> 1. **Semantic seeds** — `BruteForceIndex::search` over a wide pool, but only **value/chat
>    nodes** (`is_semantic_memory`: Decision/Implementation/Turn/Session/…) seed it; a code
>    atom's 1–2-token embedding is hash noise and is excluded (**R1**). Score
>    `0.7·cos + 0.15·recency`, then × a per-kind prior `kind_weight` (Decision 1.0 → Symbol
>    0.3, **R1**), plus a small **centrality** prior applied *only* to Decision/Implementation
>    (degree = how many files it shaped; structural hubs get none, **R4**).
> 2. **Graph hop** — expand the top seeds one hop for the structurally-relevant node.
> 3. **Exact-lexical** — code atoms (Symbol/File) enter only on an exact token match in the
>    label, never as a fuzzy semantic hit.
> 4. **Fallback** — when the index is empty / nothing hit, **BM25** over node text
>    (IDF-weighted, length-normalized; **R3**), still × `kind_weight`.
> 5. **`finalize`** — a shared step that applies the **supersession filter** (redirect a
>    superseded node to its superseder via `MemGraph.superseded_by`, **R4**; dormant until
>    `Supersedes` edges exist), ranks, and truncates. Each `Evidence` carries the distilled
>    **`summary`** (T2), not the full body, plus citable provenance.

**The MCP face.** **As-built**: a real `rmcp` **1.8** stdio server behind `--features mcp`
(`src/mcp.rs`), verified with an `initialize → tools/list → tools/call` round-trip; the
Streamable-HTTP transport, the `lore://…` resources, and the `recall-context` prompt are
design targets, not yet built. It exposes the retriever as four read tools (`memory.search`,
`memory.recall_decision`, `memory.related`, `memory.timeline`, all annotated
`readOnlyHint:true`), one append-only write tool (`memory.note`), the resources
`lore://node/{id}` / `lore://session/{id}` / `lore://subgraph/{id}`, and the
`recall-context` prompt. **stdio is the default** (local = trust, no token, zero network,
air-gap-safe); a **Streamable HTTP** transport (OAuth 2.1 resource server, RFC 8707 audience
validation) is planned behind a `http` feature. `memory.note` goes through the same WAL ACK
boundary; all deletion/merge is human-driven in the canvas.

## 6. The server-side layout pipeline (canvas)

The canvas SPA is a vanilla-JS SPA in `frontend/`, embedded via `rust-embed` 8 and served
as the axum fallback — no Node toolchain, no npm at build time.

> **As-built renderer** (`frontend/app.js`): a **hand-rolled Canvas2D force simulation**
> (Fruchterman-Reingold-ish — repulsion + edge springs, pan/zoom, click-to-expand). It is
> **not** the vendored Cytoscape.js → Sigma.js two-tier design below, and there is **no
> server-side layout precompute** (the client simulates on open) and **no vendored UMD
> bundles** yet. The renderer-blind JSON contract (`/v1/*`) holds, so the Cytoscape/Sigma
> swap remains a frontend-only change — it just hasn't happened. T2: bulk responses now ship
> each node's `summary`, not its full `body` (full body only on `/v1/node/{id}`).

**Two-tier renderer design target, one renderer-blind JSON contract.** Cytoscape.js 3.x +
cytoscape-fcose (Canvas2D, ~3–5k nodes) for the single-dev case; Sigma.js v3 + graphology +
an off-main-thread ForceAtlas2 worker (WebGL, 5k–100k) as the flagged scale tier; cosmos.gl
(GPU) parked. Both hide behind one internal `Renderer` interface; swapping Cytoscape→Sigma is
frontend-only because the backend never knows which renderer is active. Prebuilt UMD bundles
would be vendored into `frontend/vendor/<lib>/`, pinned by version + SHA-256, refreshed by an
offline `ops/vendor-frontend.sh` (never at user build time), under CSP `default-src 'self'`.

**Anti-hairball by construction.** The canvas never renders everything: it opens on a BFS
neighborhood (`/v1/graph/neighbors`) and expands on demand. Server-side layout precompute +
level-of-detail are the design target (today the client simulates); full-graph render is out
of scope.

**Renderer-blind endpoints**: `GET /v1/graph`, `GET /v1/graph/neighbors` (the on-open call),
`GET /v1/search` (degrades to lexical with a banner if there is no vector index — not an
error), `GET /v1/node/{id}` (the drill-down — the only endpoint that returns full `body`).
**Time-scrub** filters on the immutable `first_seen_ms`. **XSS guard:** all node/edge/code
text via `textContent`/`escapeHtml`, CSP blocks inline script (repo + session content is
untrusted).

## 7. The four seams

> **As-built:** the seams are **concrete types**, not the object-safe traits below. There is
> no `GraphStore`/`EmbeddingIndex`/`Retriever` trait yet — recall is a free function over a
> concrete `Store { MemGraph, VectorIndex, DynEmbedder, redb Database, Wal }`. The one
> real trait is `Embedder` (implemented by `HashEmbedder`, `StaticEmbedder`, `NeuralEmbedder`,
> and the `DynEmbedder` enum that dispatches between them). Its as-built signature differs from
> the design — `fn id(&self) -> String; fn dim(&self) -> usize; fn embed(&self, &str) -> Vec<f32>`
> (infallible, plus `dim()` for the store's mismatch guard). The vector index follows the same
> shape: a `VectorIndex` enum dispatching `BruteForceIndex` (default) or the `index-hnsw` HNSW
> backend — concrete enums over a `dyn` trait, chosen at build time.

The design: every engine seam has a **deps-free default impl** plus a **feature-gated heavy
impl**, so a backend swap is never a rewrite. Core traits are object-safe, no async in core.

```rust
/// 1. GraphStore — durable, object-safe. Upserts idempotent by content_hash.
pub trait GraphStore: Send + Sync {
    fn upsert_node(&self, node: &Node) -> Result<NodeId>;
    fn upsert_edge(&self, edge: &Edge) -> Result<()>;
    fn get_node(&self, id: NodeId) -> Result<Option<Node>>;
    fn neighbors(&self, id: NodeId, filter: EdgeFilter, dir: Dir) -> Result<Vec<(Edge, NodeId)>>;
    fn expand(&self, seeds: &[NodeId], hops: u8, filter: EdgeFilter, cap: usize) -> Result<Subgraph>;
    fn scan(&self) -> Result<(Vec<Node>, Vec<Edge>)>;          // rehydrate MemGraph at boot
    fn commit(&self, batch: GraphBatch, watermark: Watermark) -> Result<()>; // redb impl = one txn
}
/// 2. EmbeddingIndex — EmbedderId-stamped to refuse cross-embedder comparison.
pub trait EmbeddingIndex: Send + Sync {
    fn insert(&self, id: NodeId, vector: &[f32], by: EmbedderId) -> Result<()>;
    fn search(&self, query: &[f32], k: usize, filter: NodeFilter) -> Result<Vec<Scored>>;
    fn remove(&self, id: NodeId) -> Result<()>;
    fn embedder(&self) -> EmbedderId;
}
/// 3. Embedder — L2-normalized output; id = model ‖ dim ‖ version (drift guard).
pub trait Embedder: Send + Sync { fn id(&self) -> EmbedderId; fn embed(&self, text: &str) -> Result<Vec<f32>>; }
/// 4. Retriever — the heart of the product.
pub trait Retriever: Send + Sync { fn recall(&self, q: &RecallQuery) -> Result<RecallResult>; }
```

| Seam | Default impl (zero ML/network/C) | Heavier impl | As-built status |
|---|---|---|---|
| Graph store | `MemGraph` (petgraph) + redb always-on | — | ✅ redb is the durable base today (not a `persist` feature) |
| Vector index | `BruteForceIndex` (exact cosine, O(1) upsert) | HNSW (`index-hnsw`), usearch | ✅ brute force (default) + pure-Rust HNSW behind `index-hnsw` (recall@1 ≥ 0.98 vs oracle at 256-dim); usearch deferred |
| `Embedder` | `HashEmbedder` (token-bag) | `StaticEmbedder` (GloVe word-vectors, **runtime-selected**, no dep); neural (candle) feature-gated | ✅ Hash + Static + neural (`--features neural`) |
| Retriever | `ask::recall` free function (R1–R4) | — | ✅ shipped; not a trait yet |
| **Judgment** | cue heuristic → `OnboardHead` (pure-Rust logistic regression, no new dep) | `SystemOne` provider — any server on the shared `POST /v1/systemone` protocol: hosted Jev, or a self-hosted `openjev`/`von` (`systemone`) | ✅ 0.2.0; the one seam that **is** an object-safe trait |

The `SessionSource` and `SymbolExtractor` seams follow the same rule: connectors default
to pure-Rust file/JSONL parsers (Cursor SQLite behind `cursor`), and symbol extraction
defaults to the heuristic scanner with tree-sitter AST behind `treesitter` (the only C
dependency, opt-in) as the design target. **Default-build invariant: zero ML / network / C
deps; air-gap-clean.** Today, real **semantic** recall is turned on at runtime
(`LORE_EMBED_BACKEND=static LORE_EMBED_MODEL=…`, no rebuild); the `mcp` and `byo-llm`
features add the MCP server and the LLM extractor; the `index-hnsw` (sublinear vector search)
and `neural` (candle embedder) features are implemented and opt-in; `treesitter` / DataFusion
remain deferred.

### 7.1 The judgment seam (0.2.0)

The fifth seam is the only one built as the object-safe trait §7 sketches, because it is the
only one that shipped with two real implementations on day one — a local classifier and a remote
model — and because the remote one must be swappable without a rebuild.

```rust
/// Typed questions, answered with calibrated probabilities. `src/systemone.rs`.
pub trait SystemOne: Send + Sync {
    fn id(&self) -> &str;                                  // stamp this on anything persisted
    fn ask(&self, ask: &Ask) -> anyhow::Result<Verdict>;
}
pub enum Question { Noul{..}, Choice{..}, Score{..} }       // yes/no · one-of-N · ordered levels
pub enum Answer   { Noul{p}, Choice{choice,probabilities,confidence}, Score{score,legend,..} }
```

Three primitives are the whole surface, and they mirror the shared wire protocol 1:1 so the
client is a serializer, not a translation layer. `build_request` / `parse_response` are pure and
always compiled — the protocol is unit-tested with no key and no network, in the same discipline as
the `byo-llm` extractor (`src/llm.rs`) — and `tests/systemone_server.rs` drives the client over a
real socket against a stub server, which is the part pure functions cannot cover.

**One client, many servers.** The protocol is implemented by the hosted service and by several
independent self-hostable servers. `ProviderKind` is a **preset registry, not a dialect layer**: it
supplies a default endpoint, a default model id, and whether a key is wanted, and nothing else. A
test pins that the request bytes are identical across providers, so a server with no preset is
reached by configuration alone. Four things make that work in practice, each of which was a real
failure mode rather than a hypothetical:

| Concern | What the client does |
|---|---|
| A local server takes **no key** | The key is not the on-switch (provider / endpoint / key, any one activates), and `Authorization` is sent only when a key exists — a keyless server can reject a token it cannot validate |
| Operators export a **base URL** | `normalize_endpoint` appends `/v1/systemone`, and leaves an already-complete path alone, including behind a gateway prefix |
| `localhost` is **not proxy-exempt** | A loopback or RFC1918 endpoint is built with `no_proxy()`, so a corporate/CI `HTTP(S)_PROXY` does not swallow the request |
| Response shapes **diverge** | `choice` probabilities parse as an object *or* a positional array (labelled by the question's declared option order); `score` probabilities as an array *or* an index-keyed object, numerically ordered; a `noul` `confidence` the server reports wins over our derived `\|p−0.5\|·2` stand-in |

Provider **detection** is deliberately narrow: it reads the project name out of the host, and
never a port. Reading `:8000` as one project would send its model id to whatever was listening, so
an unrecognized endpoint is `Custom`, which supplies no defaults and makes the operator state the
model — an actionable error instead of a silently wrong request.

Servers that implement the Choice/Score/Noul *idea* over a different API (encoder classifiers,
logit readers, MLX/schema tools) are **not** reachable through this client and are not pretended
to be; each would need its own `SystemOne` impl, which is what the trait is for.

**The routing pipeline** (`src/intent.rs`):

```mermaid
flowchart LR
    Q["query"] --> SW{"LORE_INTENT_ROUTING<br/>or --intent?"}
    SW -->|no| BASE["RetrievalPlan::baseline()<br/>= the 0.1.1 pipeline"]
    SW -->|yes| T1{"System-1 server<br/>configured?<br/>(hosted or self-hosted)"}
    T1 -->|"choice ≥ threshold"| P["Intent"]
    T1 -->|"absent · error · low conf"| T2{"OnboardHead<br/>trained?"}
    T2 -->|"p ≥ threshold"| P
    T2 -->|"absent · wrong embedder · low conf"| T3["cue heuristic<br/>(never fails)"]
    T3 --> P
    P --> PLAN["RetrievalPlan: weights · kind bias · pool · expansion"]
    PLAN --> R["ask::recall_with_plan"]
    BASE --> R
```

Three properties make this safe to add to a retrieval path that already works:

- **The floor cannot fail.** The cue heuristic is the last tier and always answers; its worst
  answer is `Exploratory`, whose plan is the baseline. So no configuration, outage, or
  miscalibration can make recall *error* — only rank differently.
- **A plan biases, it does not filter.** `RetrievalPlan::kind_bias` multiplies the §5.3 per-kind
  priors rather than replacing them, so an intent re-orders the candidate set it was given.
- **The head is embedder-pinned.** `OnboardHead` records the embedder id and width it was
  trained under and refuses to predict against another — the same guard the store applies to its
  `vectors` table. Comparing a query embedded by one backend against weights fitted on another
  would look like a badly-tuned classifier rather than a misconfiguration.

**On-disk footprint:** `<data_dir>/intent/labels.jsonl` (append-only; newest record per query
wins, a torn final line is skipped) and `<data_dir>/intent/head.json`. Neither is in redb, so
**no graph format version changes** and a 0.1.1 store opens unmodified.

## 8. Workspace shape

loregraph ships as a **single crate** today; it graduates to a **standalone multi-crate
workspace** (`crates/loregraph-{core,ingest,coderepo,graph,embed,store,api,mcp,cli}`) once it
outgrows one package. Each crate keeps the deps-free-default / feature-gated-heavy discipline,
and the split is purely internal — the binary, CLI, and on-disk store are unchanged. See
[`PLAN.md`](./PLAN.md) §8.

## 9. Continuity — the incremental feed, snapshots, and the context pack

Sections 2–7 describe how one process builds and queries the graph. This one describes what
happens when there are **many** processes, over **many** sessions, some of which crash: the
machinery that keeps a memory graph usable by a swarm of agents without re-reading history and
without re-spending the tokens that history already cost.

### 9.1 The incremental feed — cursors, tail reads, and partial records

A `cursors` table records, per transcript, how far it was read (`offset`, always a record
boundary), what the file looked like then (`len` + `prefix_hash`), and what the read learned
(`next_index`, plus the session header). `ingest::plan_read` turns that into one of three
actions:

| Condition | Action |
|---|---|
| no cursor | `Full` — read everything |
| `blake3(bytes[..offset]) == prefix_hash` and `offset == len` | **`Skip`** — provably unchanged; not parsed, not embedded |
| `blake3(bytes[..offset]) == prefix_hash`, file grew, connector is `resumable()` | **`Tail`** — parse only the bytes after `offset` |
| anything else (rewrite, truncation, replacement) | `Full` |

Three properties make this safe rather than merely fast:

- **The validity key is a content fingerprint, not `(mtime, size)`.** A same-size rewrite, a
  restored timestamp (`cp -p`, a backup restore, a checkout) or a swapped file all leave
  metadata identical — and aider *rewrites* its markdown history in place. Hashing a transcript
  is trivial next to re-embedding it.
- **A partial trailing record is never consumed.** `ingest::complete_lines` stops at the last
  newline, so a transcript being written *right now* is read up to its last complete record and
  the rest is picked up intact next time. This is what makes tailing a live session safe.
- **Turn numbering is absolute.** `Turn::index` continues from the cursor, because node identity
  is `session:index:hash(text)` — a restarted counter would fork every node in the file.

A cursor may only ever cause *more* work, never less-than-correct work: every uncertain case
widens to a full read, which is always correct because ids are content-addressed. `lore index
--full` ignores cursors entirely.

### 9.2 The delta checkpoint

`Store::save()` writes only the ids mutated since the last checkpoint (tracked as records pass
through `commit_mutations`, and seeded from WAL replay at open so crash-recovered records are
not skipped). When nothing is dirty there is no write transaction at all, which is what makes a
no-op refresh free enough to run from a hook.

**Invariant (closed in 0.3.0): the delta checkpoint no longer assumes an append-only graph.**
A full rewrite implicitly drops whatever left memory; a delta rewrite does not — so a node that
left memory used to keep its durable row and come back on the next rehydrate. `Dirty` now carries
`deleted_nodes` / `deleted_edges`, and `save()` issues real `remove()` calls for them **in the same
write transaction as the inserts**, after them, so a key both written and forgotten in one session
ends up gone. Deletion is also a WAL record (`WalRecord::Forget`), because a kill between the
memory mutation and the checkpoint would otherwise replay the *original insert* and resurrect what
was deleted. `MemGraph::forget_node` cleans every derived structure — nodes, the inverted label
index, `edge_keys`, `adj`, the petgraph node, and the supersession map — and returns the incident
edges so their rows go too.

`edges` itself is still never compacted: its indices are positions that `adj` and `Dirty` both
hold, so removing an element would silently re-point every index past it. Dropped entries stay as
dead weight, unreachable (both the node and every adjacency pointer to them are gone) and reclaimed
by the next full re-index; `MemGraph::live_edges()` is the rule for bulk readers — **an edge is
live iff both of its endpoints are.**

### 9.3 Process model — one writer, any number of snapshot readers

redb takes an **exclusive** lock for a writer and a **shared** one for a reader, and the
exclusive lock excludes readers too. Two rules follow, and together they are the process model:

- **A reader does not hold its lock.** `Store::open_read_only` rehydrates and then *drops* the
  redb handle, keeping only the in-memory graph — which costs nothing, because the graph is
  RAM-resident and redb is never consulted per query (§2.4). A long-lived reader therefore
  never blocks `lore index`. Its snapshot ages instead; `Store::snapshot_is_stale` (a `stat`)
  and `Store::reload` are how it catches up, and the MCP server refreshes before each tool call
  so a read-only agent's memory is not frozen at process start.
- **A writer holds its lock only while writing.** `lore watch` opens and closes the store per
  tick rather than holding it for its life.

Both open paths retry briefly on a lock conflict, so overlapping with someone's
millisecond-long rehydrate delays a start rather than failing it.

### 9.4 The note inbox — writes without the lock

`memory.note` is the one write an agent makes, and a read-only agent must not lose it. In
read-only mode `add_note` publishes the same CRC-framed records the WAL uses as a **complete,
immutable segment**: written to `<data-dir>/inbox/.<name>.tmp`, fsynced, then renamed to
`<name>.log` (and the directory fsynced, so the name survives a crash too). One segment per
batch, not one long-lived append handle — that choice buys two things:

- **A drained segment cannot be written into a hole.** With an append handle, a writer that
  drains and deletes the segment leaves the agent appending to an unlinked inode: notes durable
  nowhere, invisible to every future drain.
- **There is no drain race.** A segment appears atomically and complete, so a writer can never
  replay one that is half-written or that grows between its read and its delete.

The next writer **drains** the inbox: replay → append to the main WAL (durable) → delete the
segment only then, so a crash mid-drain re-drains and is a no-op. A segment that cannot be
decoded is left in place with a warning, never deleted: no recovery path may discard the one
node class with no upstream source.

The writing agent applies its own note to its own in-memory graph, so it can recall what it just
wrote (and `Store::reload` re-applies those records from memory, so refreshing a snapshot never
costs it that note); other processes see it after the next drain.

### 9.5 The context pack — a budgeted, resumable brief

`ask::recall` answers "what do we know about X". `context::build` answers the question a session
has when it *starts*: what was decided before me, and what changed since I last looked. One
primitive, three surfaces — `lore context`, the MCP tool `memory.context`, `GET /v1/context`.

- **A cursor.** Every pack carries `lore1:<scope>:<watermark>`; hand it back as `since` and the
  reply carries only what changed. A corrupt, foreign or unparseable cursor degrades to a full
  brief with `reset_reason` set — never an error, because a flaky session is the normal case.
- **Ingest order, not content time.** The watermark is over `Node::ingested_ms` (stamped
  centrally when a mutation becomes durable), not the content timestamps a node carries.
  Indexing a two-year-old transcript today adds memory that is *new to the caller*, and a
  content-time watermark would hide it forever.
- **A token budget.** Sections have quotas, unclaimed budget is redistributed, and what did not
  fit is **reported** per section rather than silently truncated. The watermark advances to the
  state the pack observed, so a dropped item is not re-offered by the next delta — `dropped` is
  the caller's signal to raise the budget.
- **Deterministic rendering.** Same state + same request → identical bytes, so a brief stays in
  the agent's prompt cache instead of invalidating it every call.
- **Scope holds for every section.** Including `focus`, which is seeded by `ask::recall` — a
  whole-store search with no notion of scope. Each hit is re-tested against the repo, by kind:
  a decision's `scope`, a session's `repo`, a file's recomputed identity, and for a turn, symbol
  or commit the repo of whatever contains it. Anything that cannot be shown to belong to the
  requested repo is left out. Hand-written notes are the one deliberate exception — they are
  scoped by topic, not by repo, and appear in every brief.

Sessions are chained by a `Continues` edge (each session to the one it follows in the same repo,
cross-agent), so "recent sessions" is a thread rather than a pile.
