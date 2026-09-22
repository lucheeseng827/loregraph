# Changelog

All notable changes to loregraph are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); the project aims to
follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.2.0] — unreleased

> **Tagging pending.** The intended next tag is `loregraph-oss-v0.2.0-rc.1` — a release candidate
> on purpose: the previous tag was `loregraph-oss-v0.1.0` (0.1.1 shipped without one), so the
> release pipeline has not been exercised for two versions, and the workflow gates crates.io and
> the Homebrew formula on non-pre-release tags. It is **not pushed yet**, so do not expect to
> install it. Once it exists and the pipeline is green end to end, `v0.2.0` follows.

The **judgment seam**: recall can now be ranked for the *kind of question being asked*, and the
classification behind that can come from a locally-trained head or from an external typed-judgment
model. See [PLAN.md](./PLAN.md) §5.4 and [ARCHITECTURE.md](./ARCHITECTURE.md) §7.1.

Nothing in this release changes the default behaviour of `lore ask`, the on-disk graph, or the
dependency graph of the default build. Routing is **opt-in** until its recall@k is measured.

### Added

- **A provider-agnostic contract for typed judgments** (`src/systemone.rs`). Three question
  primitives — `Noul` (yes/no → a probability), `Choice` (one of N declared options →
  the option, a probability per option, and a confidence) and `Score` (ordered, described levels
  → a possibly-fractional level) — plus the object-safe `SystemOne` trait a provider implements.

  A System-1 model answers a typed question with a calibrated probability in ~70–500 ms instead
  of generating text, which makes per-query and per-candidate judgment affordable where an
  autoregressive call is not.

  `build_request` / `parse_response` are **pure and always compiled**, and are unit-tested for
  all three primitives with no key and no network — the same split the `byo-llm` extractor uses.
  Parsing is lenient in the house style for third-party formats: a missing `type` is inferred
  from the fields present, and one unparseable answer is skipped rather than failing the batch.

- **One client for the whole System-1 server family**, behind `--features systemone`. The
  `POST /v1/systemone` protocol is implemented by the hosted service (**Jev**,
  [typesafe.ai](https://typesafe.ai)) and by a family of independent, self-hostable servers, and
  the same build reaches all of them. `ProviderKind` is a **preset registry, not a dialect
  layer** — it carries only the default endpoint, the default model id, and whether a key is
  wanted, and a test pins that the request bytes are identical across providers.

  | `LORE_SYSTEMONE_PROVIDER` | Default endpoint | Key | Default model |
  |---|---|---|---|
  | `jev` (hosted) | `https://api.typesafe.ai/v1/systemone` | **required** | `jev-latest` |
  | `openjev` (self-hosted) | `http://127.0.0.1:8080/v1/systemone` | optional | `openjev-latest` |
  | `von` (self-hosted) | `http://127.0.0.1:8000/v1/systemone` | none | `von-1.0.0` |
  | anything else | *set `LORE_SYSTEMONE_ENDPOINT`* | as the server wants | *set `LORE_SYSTEMONE_MODEL`* |

  A server with no preset is not second-class: it is how every other wire-compatible
  implementation is reached, and it receives the same request. Four behaviours make that work,
  each of which was a real failure mode rather than a hypothetical:

  - **A key is no longer the on-switch.** Only the hosted provider requires one; a local `von`
    takes none, so keying activation to a credential made every self-hosted server unreachable.
    Activation is now "provider, endpoint **or** key is set", and `Authorization` is sent only
    when a key exists — a keyless server can reject a token it cannot validate.
  - **A bare base URL works.** `http://localhost:8000` gets `/v1/systemone` appended; an
    already-complete path, including behind a gateway prefix, is left alone.
  - **A local endpoint bypasses `HTTP(S)_PROXY`.** `localhost` is not implicitly proxy-exempt, so
    in any proxied environment a request to a self-hosted server would otherwise be handed to a
    proxy that cannot route it.
  - **Divergent response shapes parse.** `choice` probabilities as an object *or* a positional
    array (labelled by the question's declared option order); `score` probabilities as an array
    *or* an index-keyed object ordered numerically, so `"10"` does not sort before `"2"`; and a
    `noul` `confidence` the server reports now wins over the derived `|p−0.5|·2` stand-in, since
    the server knows its own calibration.

  Provider **detection** reads the project name out of the endpoint host and deliberately
  **never a port**: reading `:8000` as one project would send its model id to whatever happened
  to be listening, so an unrecognized endpoint is `Custom`, which supplies no defaults and
  produces an actionable error instead of a silently wrong request.

  Servers implementing the Choice/Score/Noul *idea* over a different API (encoder classifiers,
  logit readers, MLX/schema-based tools) are **not** reachable through this client and are not
  claimed to be; each would need its own `SystemOne` impl.

- **The portable bundle — `lore export` / `lore import`** (`src/bundle.rs`). A memory graph can
  now leave the machine as **one file** you hand someone, rather than a directory copy that is
  byte-level, version-locked and impossible to merge. See [PLAN.md](./PLAN.md) §5.5.

  - **Merging is an upsert, not a reconciliation.** Node identity is `blake3(kind ‖ identity)`,
    so the graph is a set of content-addressed facts. Importing the same bundle twice changes
    nothing; two people's graphs join by union; two contradictory decisions produce two nodes and
    the existing `Supersedes` machinery settles them. There is no merge conflict to get wrong.
  - **Two scopes.** `all` carries the working graph, so a recipient gets memory that *performs*.
    `authored` carries only what no re-index could ever rebuild — manual `memory.note` entries,
    the intent labels, and the trained head — which on the demo fixture is 3 KB against 108 KB.
  - **Embeddings are rebased, not trusted.** A vector means nothing outside its own embedder, so
    by default a bundle records *which* nodes had one and the importer recomputes with its own
    embedder. `--with-vectors` carries values for the same-embedder case (a backup, a second
    machine of your own), and import discards a foreign embedder's values rather than failing.
    A trained head installs only under a matching embedder, else it is skipped with a pointer to
    `lore intent train`, which re-fits from the imported labels in milliseconds.
  - **Inspect before trusting.** `--dry-run` prints the manifest, the sender's stated attribution
    (a claim, never verified), how many nodes are genuinely new versus already known, and the
    vector work that would happen — from a read-only snapshot, so it runs while an agent is using
    the graph. `--graph-only` takes the graph without adopting the sender's labels or head.
  - **Format:** JSONL, manifest on line 1, one record per line after. It carries **its own**
    version, independent of the store's on-disk format, because an artifact people send each
    other needs a compatibility promise that does not move with the store's internals. A newer
    bundle is refused with advice rather than half-read; a corrupt body line is counted and
    reported, never silently dropped.
  - Human output goes to **stderr** and the bundle to stdout, so `lore export | lore import`
    works over a pipe or an ssh hop — pinned by a test, since one stray `println!` would corrupt
    every piped bundle.

- `Store::merge_records` / `Store::preview_merge` / `MergeStats`, and `store::is_manual_note` is
  now public — it is the line an export draws between derived and irreplaceable.

  A bundle's record stream is **deterministic** — nodes sorted by id, edges by `(from, to, kind)` —
  so two exports of an unchanged graph are byte-identical. A diff of two bundles shows what changed
  in the graph rather than what changed in a hash seed, and it is the precondition for ever signing
  one as an evidence artifact.

- **`lore intent status --probe`** — one real request to the configured server, reporting the
  model id it answered as. The first thing to run after pointing at a self-hosted server, and
  the only check a unit test cannot perform.

- **`tests/systemone_server.rs`** — the client driven over a **real socket** against a stub
  server built on `std::net::TcpListener` (no HTTP-server dependency added to a crate whose
  posture is a lean default build). Covers keyless calls, bearer auth, the divergent response
  shapes, structured state, the probe, and a dead endpoint.

- **Intent routing** (`src/intent.rs`). Seven intents — `decision`, `implementation`,
  `provenance`, `timeline`, `continuity`, `code_lookup`, `exploratory` — each with a
  `RetrievalPlan`: fusion weights, a per-kind bias, the candidate-pool size, and how many
  semantic seeds get expanded. `ask::recall_with_plan` scores through a plan;
  `ask::recall` is now a thin wrapper that passes `RetrievalPlan::baseline()`.

  A plan **biases, it does not filter**: `kind_bias` multiplies the existing per-kind priors
  (PLAN.md §5.3 R1) rather than replacing them, so an intent can re-order the candidates the
  baseline found but never conjure one it scored at zero.

- **The onboard head** — a multinomial logistic-regression classifier over the store's own
  256-dim query embeddings, trained on **your own** labelled queries. Pure Rust, no new
  dependency, fits a few dozen labels in single-digit milliseconds, runs air-gapped. It records
  the embedder id and width it was trained under and refuses to predict against a different one,
  the same guard the store applies to its `vectors` table.

- **`lore intent`** — `status` (which tiers are live, what the head was trained on),
  `classify` (the winning intent, the tier that decided, the plan it implies, and what the
  deterministic floor would have said), `label` (append a training label) and `train`
  (fit and write the head; `--dry-run` reports the fit without writing).

- **`lore ask --intent <i>`** to force a plan, and two optional fields on `RecallResult` —
  `intent` and `routed_by` — that record which intent a result was ranked for and which tier
  decided. Both are **omitted** on the baseline path, so `lore ask --json` and `GET /v1/search`
  return the same three top-level keys they always have.

- `Store::embedder_id()` / `Store::embedder_dim()`, so a model trained against a store's
  embeddings can be pinned to them.

### Changed

- **The cargo feature is `systemone`, not `typesafe`.** The protocol is not one vendor's, and a
  feature named after one was wrong once the self-hosted servers were in scope. `typesafe` is
  kept as a deprecated alias that enables `systemone`, so an existing invocation still works.
- `JevConfig` → `SystemOneConfig` (now carrying `provider` and an **optional** `api_key`), and
  `JevClient` → `SystemOneClient`. `JEV_ENDPOINT` / `JEV_DEFAULT_MODEL` remain, joined by the
  per-provider constants.
- `Ask::state` is a `serde_json::Value` rather than a `String`: the protocol takes structured
  program state as well as text, and the servers rely on it. `Ask::new("…")` is unchanged;
  `Ask::with_state(json!({…}))` is the structured form.
- `Answer::Noul` carries `reported_confidence: Option<f32>`.
- The recall scoring constants that were inline in `ask::recall` are now
  `intent::FusionWeights::BASELINE`. The values are unchanged, and a test compares `recall` and
  `recall_with_plan(baseline)` hit-for-hit and score-for-score on several queries, so the
  default ranking is pinned rather than assumed.
- `centrality_prior` takes its weight from the plan (a timeline query zeroes it, so a
  high-degree hub is not mistaken for something recent) and short-circuits when it is zero.

### Notes on posture

- **Default-off.** Routing runs only with `LORE_INTENT_ROUTING=1` or an explicit `--intent`.
  With it off, no classifier runs, no key is read and no extra vector is embedded. Turning it on
  by default is gated on publishing recall@k per intent (PLAN.md §5.4 J7).
- **The floor is deterministic and cannot fail.** Tier order is provider → onboard head → cue
  heuristic, each gated at a confidence threshold (default 0.6). A provider that is absent,
  slow, unauthorized, or that returns an unknown class costs a `debug` line; the heuristic
  always answers, and its worst answer runs the baseline plan.
- **The air-gap default is intact.** `systemone` is opt-in and reuses the `reqwest` dependency
  `byo-llm` already carries. Built without the feature, `systemone::from_env()` returns `None`
  whatever the environment says. Widening from one vendor to a family of self-hostable servers
  does not weaken this — a `von` or `openjev` container inside the perimeter is a judgment
  provider an air-gapped shop can actually run.
- **No on-disk format change.** The head and the labels are files under `<data_dir>/intent/`,
  not redb tables, so a store written by 0.1.1 opens unchanged.

### Still to come in this line

`J4` feedback capture (a caller's actual evidence use becomes a label, closing the finetune loop
without hand-labelling), `J5` evidence re-ranking via a `score` fan-out, `J6` a `noul` gate in
front of the `byo-llm` extractor, and `J7` the measurement that gates routing-on-by-default.

## [0.1.1] — 2026-09-20

The PoC/MVP core slice: Claude Code · Codex · aider transcript ingest, repo crunch with
commit provenance, the redb + WAL durable graph, the embedded canvas, the stdio MCP memory
server, the continuity brief, and `index` / `serve` / `ask` / `context` / `watch` /
`install-hooks` / `mcp` / `doctor`.
