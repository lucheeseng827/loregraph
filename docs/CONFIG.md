# loregraph configuration reference

Every knob `lore` reads, in one place. The PoC is configured by **CLI flags** and
a handful of **`LORE_*` environment variables** — that is all the binary reads
today. Source of truth: the clap derive in [`src/main.rs`](../src/main.rs) and
the `env::var` reads in [`src/embed.rs`](../src/embed.rs) /
[`src/llm.rs`](../src/llm.rs) / [`src/ingest/`](../src/ingest); regenerate this
file when they change.

> **`lore.toml` is a sample, not a config file the binary reads.** The
> [`lore.toml`](../lore.toml) at the module root documents the *planned* MVP
> config surface; there is **no `--config` flag today** and no key in that file
> changes runtime behavior. Everything real is below.

## `lore index`

Crunch chat transcripts + a repo into the memory graph. Idempotent
(content-addressed upserts) — safe to re-run / cron.

| Flag | Type | Default | What it does / when to change it |
|---|---|---|---|
| `--sessions` | path | auto-discover | A transcript **file**, a **directory** (recursively globs `*.jsonl`), or omit to use the connector's own discovery (see connectors below). Errors if the path doesn't exist. |
| `--repo` | path (**repeatable**) | none | Repo to crunch into the code half of the graph (files, symbols, git history via gix). Pass once per repo to fold several into one graph in a single run; repeats of the same repo (`.` and its absolute path both resolve to one canonical path) are de-duplicated, so it is never mined or crunched twice — `File` identity is repo-scoped, so paths never collide across repos. Also enables the commit axis of provenance: each session whose working dir is inside one of these repos (same git tree — nested repos/worktrees excluded) is anchored to the commit that was HEAD when the chat happened (at least the newest 1000 commits walked per repo, and as many as `--history` keeps). With several repos the **most specific** match wins. |
| `--source` | `claude_code` \| `codex` \| `aider` \| `all` (**repeatable**) | `claude_code` | Which connector(s) parse the transcripts. Repeat the flag, or pass `all`, to ingest every connector in **one run with one checkpoint** instead of one `lore index` per agent. Duplicate ids are de-duplicated. Selecting **more than one** connector alongside an explicit `--sessions` path is refused (that path names files in one connector's format, so it cannot be parsed several ways); one connector plus `--sessions` is the ordinary single-file case and is supported. |
| `--data-dir` | path | `.lore` | Where the durable graph lives (`graph.redb` + `wal.log`; layout in [OPERATIONS.md](./OPERATIONS.md#what-the-state-is----data-dir-layout)). Pass the **same** dir to every subcommand so they share one store. |
| `--dry-run` | flag | off | Parse + report only; nothing written (and no cursor moved). |
| `--history` | int | `2000` | How many of the newest commits become `Commit` nodes (with their changed files) — how far back the canvas timeline replays. `0` = the whole history. Mining costs about half a millisecond a commit, so the default is about a second on a deep repo. Was a fixed 400 before 0.4. |
| `--full` | flag | off | Ignore the read cursors: re-read every transcript and rewrite the whole store. The escape hatch for "I think the store drifted" — the incremental path (skip unchanged, tail the grown) is the normal one, and both produce the same graph. |

The refresh is **incremental** ([ARCHITECTURE.md §9.1](../ARCHITECTURE.md)): a `cursors` table
records how far each transcript was read plus a blake3 fingerprint of those bytes, so an
unchanged file is not parsed or embedded at all and a file that grew is read from where the
last run stopped. Output reports both (`… (N tailed, M unchanged and skipped)`).

## `lore context`

The continuity brief for a starting or resuming session — budgeted, delta-aware, paste-ready.

| Flag | Type | Default | What it does |
|---|---|---|---|
| `--repo` | string | the working directory's repo, else the store's only one | Scope: a repo path or the tail of one. A session that ran in a *subdirectory* of the scope is included. |
| `--focus` | string | none | What you are about to work on; adds a "relevant to your focus" section. |
| `--since` | cursor | none | A `cursor` from a previous brief → only what changed since. Unusable cursors (corrupt, or issued for another scope) return a full brief with the reason, never an error. |
| `--budget` | int | `1500` | Token budget. Sections are selected to fit and what did not fit is reported per section. |
| `--format` | `md` \| `json` | `md` | `md` is paste-ready (and the CLAUDE.md / AGENTS.md bridge); `json` carries the cursor, sections, and drop counts. |
| `--data-dir` | path | `.lore` | The graph to brief from. |

## `lore watch`

Poll transcripts + repos and ingest only what is new; drains the note inbox each tick. Opens
the store per tick, so it does not block anything else on the machine.

| Flag | Type | Default | What it does |
|---|---|---|---|
| `--sessions` / `--repo` / `--source` / `--data-dir` | | as `lore index` (`--source` defaults to `all` here) | Same meanings. With an explicit `--sessions`, pass a single `--source`. |
| `--interval` | int (s) | `15` | Seconds between polls. A tick over unchanged transcripts costs one hash per file. |
| `--ticks` | int | `0` (forever) | Stop after N ticks. |
| `--history` | int | `2000` | As `lore index`. A tick that sees a new HEAD re-mines that many commits with their diffs — about a second at 2,000, so with a `post-commit` hook it is a second per commit. Lower it for a watcher on a busy repo. |

## `lore install-hooks`

Write the triggers that keep memory fresh: a Claude Code `SessionEnd` hook (the transcript is
complete exactly when the session ends) and optionally a git `post-commit` hook.

| Flag | Type | Default | What it does |
|---|---|---|---|
| `--scope` | `local` \| `project` \| `user` | `local` | `local` = `.claude/settings.local.json` (gitignored, per-user), `project` = `.claude/settings.json` (shared), `user` = `~/.claude/settings.json`. |
| `--git` | flag | off | Also write `.git/hooks/post-commit`. An existing hook is never overwritten — the line to add is printed instead. |
| `--repo` | path | working directory | The repo the hook indexes. |
| `--data-dir` | path | `.lore` | The store the hook writes to. |
| `--print` | flag | off | Show exactly what would be written, and where, without writing. |

Settings are **merged**, never rewritten: an unparseable or unexpectedly-shaped settings file is
refused rather than clobbered, unrelated keys survive, and installing twice is a no-op.

## `lore serve`

| Flag | Type | Default | What it does |
|---|---|---|---|
| `--addr` | `host:port` | `127.0.0.1:7700` | Bind address for the canvas + `/v1/*` API. Loopback by default — it never listens on the network unasked (see [OPERATIONS.md § Security posture](./OPERATIONS.md#security-posture)). |
| `--data-dir` | path | `.lore` | The graph to serve. |

`serve`, `ask` and `context` **never take the write lock**: they snapshot the store and release
it (`ARCHITECTURE.md` §9.3), so running them never blocks a `lore index` or another agent. The
one exception is a data-dir that does not exist yet, where they fall back to creating it so the
"run `lore index` first" message comes from the command rather than from the store. A `serve`
serves the snapshot it opened; restart it to pick up later indexing.

## `lore ask <query>`

| Flag | Type | Default | What it does |
|---|---|---|---|
| *(positional)* `query` | string | *required* | What to recall. |
| `--data-dir` | path | `.lore` | The graph to query. |
| `-k` / `--k` | int | `8` | Max results. |
| `--json` | flag | off | Emit the full `RecallResult` as JSON on stdout (for scripts/agents) instead of the human listing. |
| `--intent` | `decision` \| `implementation` \| `provenance` \| `timeline` \| `continuity` \| `code_lookup` \| `exploratory` | *(omit)* | Rank for a specific question shape instead of the baseline pipeline (see [`lore intent`](#lore-intent) below). Omitted, the router classifies the query **only** when `LORE_INTENT_ROUTING` is on; otherwise the baseline plan runs and nothing is classified. An unknown tag is an error that lists the valid ones. When a plan is in force, the JSON carries two extra top-level keys, `intent` and `routed_by`; on the baseline path both are **absent**, so an existing consumer sees the same `{query, degraded, results}` it always did. |

## `lore forget`

Remove a memory permanently — the node, its vector and its incident edges. The escape hatch for a
secret that slipped past redaction, and the primitive [`lore retention`](#lore-retention) is built
on.

| Flag | Type | Default | What it does |
|---|---|---|---|
| *(positional)* `id` | node id | *required* | As `lore ask --json` prints it. |
| `--dry-run` | flag | off | Show what would be removed and write nothing. Uses a read-only snapshot, so it never takes the write lock. |
| `--yes` / `-y` | flag | off | Required to actually delete. Without it the command refuses. |
| `--data-dir` | path | `.lore` | The graph to delete from. |

**Scope, because this is the part that is easy to get wrong.** `forget` erases from *this store*. It
does not reach a transcript still on disk, a repo still in git, or a bundle someone already holds:

- A **hand-written note** (`memory.note`) is irreplaceable — nothing can rebuild it, so forgetting
  it is final unless you hold a bundle export.
- A **derived** node (a turn, a decision, a file, a symbol) will be **re-created** by
  `lore index --full` over the same source. For a leaked secret, deleting here is necessary and not
  sufficient: fix the transcript or the repo too.

The command says which of the two it is before asking for confirmation.

```sh
lore ask "the thing I want gone" --json      # find the id
lore forget <id> --dry-run                   # look first
lore forget <id> --yes
```

Deletion propagates to every derived structure — the label index, the adjacency index, the vector
index (reclaimed under the default brute-force backend; zeroed and filtered under `index-hnsw`, which
cannot free a slot) — and the durable rows are removed at the next checkpoint. It survives a crash:
the deletion is a journalled record, so a kill before the checkpoint replays the tombstone rather
than the insert it superseded.

## `lore attest`

Sign a bundle, or check a signature someone else made. Requires `--features attest`, which the
release binaries and the Docker image carry (since 0.4). A build without it says it cannot check a
signature (exit `2`) rather than reporting a pass.

```sh
lore export --out evidence.jsonl --since 2026-01-01 --until 2026-03-31
lore attest sign evidence.jsonl --key signing.key --out evidence.att.json --signer "acme compliance"
lore attest verify evidence.jsonl --attestation evidence.att.json --key "$TRUSTED_PUBKEY"
```

**Exit codes:** `0` verified · `1` refused — the bundle is not what the attestation claims · `2`
could not check (unreadable file, unusable attestation, or a build with no signature support). `2` is
never a refusal: reporting a missing file as `1` would tell a reviewer their artifact had been
tampered with.

**Pass `--key`.** Without it, the check shows only that the file is internally consistent — which
anyone can arrange for any bytes with a key they generated a moment ago. The attestation carries its
own public key so you can *identify* the signer, never so you can trust them. The tool prints this
caveat on every keyless run.

**The signature is detached**, so the bundle's bytes are untouched: a signed bundle still imports
into a reader that has never heard of attestations, and the same file serves as evidence and as
transfer.

**Two digests, two questions.** `digest` covers the whole file and is what the signature protects.
`body_digest` covers everything after the manifest line — the part that is byte-reproducible, since
the manifest's `created_ms` legitimately moves between exports of an unchanged graph. So "did anyone
vouch for this?" and "can I re-derive it?" are separate checks, and neither substitutes for the other.

## Need-to-know scoping

A node may carry a `scope` attribute, and a caller may hold a set of scopes. Recall through a
restricted lens sees only what its scopes permit — filtered **before** ranking, so a node the caller
cannot see does not take a result slot, does not expand the graph, and does not contribute to any
other node's score.

There is no CLI flag for this yet: the local single-user path is unrestricted by construction, and
the scoped path is the library API (`ask::recall_with_lens`) for an embedding deployment to call.
What matters for anyone reading a graph today:

- **Unscoped nodes are visible by default.** Every graph in existence is unlabelled, so the
  alternative would show a scoped caller nothing. A deployment that has labelled its graph can flip
  that (`Lens::hiding_unscoped`) so anything unlabelled fails closed.
- **Scope names match exactly** and are case-sensitive. `payments` does not grant `payments-legal`.
- **A scoped caller may hold a staler picture.** If a decision was superseded by one they cannot see,
  they get the original rather than nothing — withholding it would hide a memory they are entitled to
  in order to conceal one they are not.
- **Scoping can reduce recall, not only filter it.** Candidates are drawn from the vector index and
  then filtered, so a caller whose nearest neighbours are all invisible gets fewer results. The pool
  is widened under a restricted lens, which helps the common case and cannot fix the worst one.

## `lore retention`

The scheduled form of `forget`: delete everything past an age limit. Safe to run from cron — a sweep
that removes nothing writes nothing.

| Flag | Default | What it does |
|---|---|---|
| `--max-age-days N` | *required* | Anything older than this goes. |
| `--clock held\|content` | `held` | **Which age is meant.** See below — this is the decision, not a detail. |
| `--kind <tag>` | every kind | Narrow the sweep; repeat for several. An unknown tag is an error, not an ignored argument. |
| `--include-notes` | off | Also sweep hand-written notes. Nothing can rebuild them. |
| `--sweep-undated` | off | Treat nodes with no usable timestamp as expired. |
| `--dry-run` | off | Plan and print; write nothing. Reads from a read-only snapshot. |
| `--yes` | off | Required for every run that is not `--dry-run`. |

**"Older than N days" is two different rules.** A node carries unrelated times: when this store
*wrote* it, and when the thing it *describes* happened. They disagree whenever an old transcript is
indexed late.

- `--clock held` measures how long this store has had the data. A contractual clause almost always
  means this, so it is the default.
- `--clock content` measures the age of what the memory is about. Note the consequence before
  choosing it: a backfill of old transcripts can be swept the same day it is indexed.

The command prints which clock it used.

```sh
lore retention --max-age-days 365 --dry-run     # look first; says what it would remove
lore retention --max-age-days 365 --yes
lore retention --max-age-days 90 --kind turn --kind session --yes
```

**What it spares, and says it spared:** hand-written notes (unless `--include-notes`) and nodes
whose age cannot be determined (unless `--sweep-undated`). Both counts are printed, so a sweep is
never quietly partial.

**What it does not do:** it does not cascade — each node is judged on its own age, so sweeping a
session whose turns are newer leaves those turns without their session edge. And like `forget`, it
governs this store only: a bundle you already exported is a copy and is not reached.

## `lore export`

Write the memory graph to **one portable file** — to hand to a teammate, or to move to another
machine of your own. Human output goes to stderr, the bundle to stdout, so it pipes.

| Flag | Type | Default | What it does |
|---|---|---|---|
| `--out` / `-o` | path | stdout | Where to write. Omit, or pass `-`, to stream (`lore export \| ssh host lore import`). |
| `--scope` | `all` \| `authored` | `all` | `all` carries the working graph, so the recipient gets memory that *performs*. `authored` carries only what no re-index could rebuild — manual notes, intent labels, the trained head — which is small and is the honest unit of "my knowledge" rather than "my machine's cache". |
| `--with-vectors` | flag | off | Carry raw embedding values. Only useful when the recipient runs the **same** embedder (another machine of your own); much larger, and not portable. By default the bundle records *which* nodes had a vector and the importer recomputes them with its own embedder. |
| `--source` | string | none | Attribution recorded in the manifest, for whoever receives it. Never inferred, and never verified on import — it is a claim by the sender. Written **as given** even with `--share`: put in it only what you mean the recipient to see. |
| `--since` | `YYYY-MM-DD` | none | Only memory **ingested** on or after this day (UTC). |
| `--until` | `YYYY-MM-DD` | none | Only memory ingested on or before this day. Inclusive of the whole day. |
| `--share` | flag | off | Scrub the bundle for someone else — see [Sharing with a peer](#sharing-with-a-peer). Refuses `--with-vectors`. |
| `--share-key` | path | none | Implies `--share`, under the key kept in FILE, so successive shares to the same peer give the same pseudonyms and node ids and their re-import updates rather than duplicates. A missing file is created once the export succeeds (owner-only on Unix); an existing one readable by group or others is used, with a warning. 64 hex characters. |
| `--encrypt-to` | recipient or path, repeatable | none | Seal the bundle to post-quantum age recipients (`age1pq1…`, from `lore keygen`) or files of them, one per line, `#` comments allowed. Any one recipient can open it. Built in memory; no plaintext copy is written. Needs `--features encrypt`. |
| `--data-dir` | path | `.lore` | The graph to export. |

**A range is on ingest time, not content time** — what this store *learned* in the window. An old
transcript indexed during it therefore belongs in the answer, which is what a reviewer asking for
"the decisions behind release 4.2" means. (`lore retention` lets you choose between the two clocks;
here there is no choice, because a range that silently used content time would omit exactly the
late-indexed material most likely to be asked about.)

Memory whose ingest time cannot be established is **excluded** from a ranged export: a bundle
claiming to cover a window must not carry material that cannot be shown to be in it. An inverted or
unparseable range is an error rather than an empty file.

See [`lore attest`](#lore-attest) to sign what you exported.

### Sharing with a peer

`--share` rewrites a copy of the selection before a byte is written; the store is not touched.

| What | Becomes |
|---|---|
| emails (not `git@`, not `noreply@`), IPv4/IPv6 (not loopback), international phone numbers, credentials in URLs | `<pii:kind:…>` tokens |
| secrets | redacted again with the ingest rules |
| home directories (`/home/u`, `/Users/u`, `C:\Users\u`) | `~`, and the username is removed wherever else it appears |
| commit authors, Person nodes, `Name <address>` | `person-…`; full names (two words or more) are also hunted in prose, in any case and spacing |
| the owner in `github.com/<owner>/…` (GitLab, Bitbucket, Codeberg too), and `@<owner>` | `owner-…`, so those links no longer resolve; the repository name and path are kept. Not hunted as a bare word: an owner is as often an organisation with an ordinary name (`google`, `pkg`) as a person (`share-v2`, 0.4.1) |
| native session ids | `session-…` |
| transcript paths | dropped |
| node ids | re-keyed, so nothing maps back to a node in your store |
| vectors | refused — an embedding can be inverted to approximate text; slots travel, values do not |

Tokens and pseudonyms are keyed BLAKE3 (48 bits shown) under a random per-share key, or the
`--share-key` one: hashing a guess does not reveal whether it is in the bundle. The manifest
carries `share` — the profile (`share-v2` since 0.4.1; `share-v1` in 0.4.0), counts of what was removed, and the residual risk — and
both `export` and `import` print it. **It is pattern-based**: a first name, a customer, a codename
or an internal hostname in prose has no shape to match and survives. A trained intent head, if the
scope includes one, was fitted on the unscrubbed queries. If the names to hunt cannot be compiled
into a matcher, the share is refused rather than written under a profile that claims they were.

## `lore import`

Merge a bundle into this graph.

| Flag | Type | Default | What it does |
|---|---|---|---|
| *(positional)* `file` | path | stdin | The bundle. Omit, or pass `-`, to read a pipe. |
| `--dry-run` | flag | off | Print the manifest and exactly what would change, and write nothing. Uses a read-only snapshot, so it works while an agent is using the graph. |
| `--graph-only` | flag | off | Take the graph, skip the sender's intent labels and trained head — accept somebody's decisions without adopting their idea of how *you* phrase queries. |
| `--identity` | path | none | Open an encrypted bundle with the age identities in FILE (what `lore keygen` wrote). A wrong identity, a missing one, or any modification is refused before anything is written. Needs `--features encrypt`. |
| `--data-dir` | path | `.lore` | The graph to merge into. |

A bundle starting `age-encryption.org/v1` is recognised as encrypted in every build; one without
the feature says so instead of misparsing it.

**Merging is an upsert, not a reconciliation.** Node identity is `blake3(kind ‖ identity)`, so the
graph is a set of content-addressed facts: importing the same bundle twice changes nothing, and two
people's graphs join by union. Two contradictory decisions produce two nodes, and the existing
`Supersedes` machinery (explicit, auditable) is how that gets settled — nothing here guesses.

**Embeddings are rebased, not trusted.** Vectors only mean something within one embedder, and the
store refuses a mismatch at open. So a bundle carries vector *coverage* rather than values by
default, and the importer recomputes with its own embedder; a `--with-vectors` bundle from a
different embedder has its values discarded and coverage reproduced instead, with a line saying so.
A trained head is embedder-pinned the same way: it installs under a matching embedder, and is
otherwise skipped with a pointer to `lore intent train`, which re-fits from the imported labels in
milliseconds.

**The bundle has its own format version**, independent of the store's, because an artifact people
send each other needs a compatibility promise that does not move when the store's internals do. A
bundle from a newer `lore` is refused with advice rather than half-read.

```sh
# hand a colleague a working graph
lore export --out team.lorebundle --source "alice@acme"
lore import team.lorebundle --dry-run     # look before you trust it
lore import team.lorebundle

# just your own judgments (small), for someone who has the same repos
lore export --scope authored --out mine.lorebundle

# a second machine of your own — same embedder, so carry the vectors
lore export --with-vectors --out backup.lorebundle

# a peer: they make a key once, you scrub and seal to it
lore keygen ~/.lore-identity                   # prints their age1pq1… recipient
lore export --share-key bob.sharekey --encrypt-to age1pq1… --out for-bob.lorebundle
lore import for-bob.lorebundle --identity ~/.lore-identity
```

## `lore keygen`

`lore keygen FILE` writes a new post-quantum age identity (X-Wing: ML-KEM-768 + X25519) to FILE and
prints its recipient (`age1pq1…`) on stdout — the line to hand to whoever will send you bundles.
FILE must not exist (an identity is never overwritten) and is created owner-only on Unix; a write
that fails part-way removes it. The format is standard age, so the `age` CLI (1.3+) reads the same
files. Needs `--features encrypt`.

## `lore intent`

Inspect and train the intent router (PLAN.md §5.4). Every subcommand takes `--data-dir`
(default `.lore`); the router's state lives in `<data_dir>/intent/`, **not** in the graph, so
none of this changes the on-disk graph format.

| Subcommand | What it does |
|---|---|
| `status` | Whether routing is on, which System-1 provider is configured (never printing the key), what the onboard head was trained on, how many labels exist, the providers with presets, and the seven intents with the description each is classified against. The first thing to run when a ranking surprises you. `--probe` additionally makes **one real request** to the configured server to prove it is reachable and speaking the protocol — the first thing to run after pointing at a self-hosted server, and the only check a unit test cannot do for you. |
| `classify <query>` | The winning intent, its confidence, **which tier decided**, the plan it implies (weights, expansion, pool), and — when a higher tier won — what the deterministic floor would have said. `--json` for scripts. |
| `label <query> <intent>` | Append a training label. Append-only: re-labelling the same query corrects it (newest wins at read time) rather than editing history. |
| `train` | Fit the onboard head to the labels and write `<data_dir>/intent/head.json`. `--epochs` / `--lr` tune the fit; `--dry-run` reports the training accuracy without writing. Needs labels for **at least two** intents. |

The head is trained on the **store's own query embeddings**, so it is pinned to the embedder
that built them: it records that embedder's id and width and refuses to predict against a
different one. Changing `LORE_EMBED_BACKEND` means re-running `lore intent train`.

> The training accuracy `train` prints is a **fit report, not a generalization estimate** — on a
> few dozen labels it will look flattering. The held-out figure is measured separately.

Typical loop:

```sh
lore intent classify "what did we decide about retries"   # heuristic: decision
lore intent label "the storage engine" decision           # teach it your own phrasing
lore intent label "anything new this week" timeline
lore intent train                                         # fit + write the head
LORE_INTENT_ROUTING=1 lore ask "the storage engine"       # ranked for `decision`
```

## `lore mcp`

| Flag | Type | Default | What it does |
|---|---|---|---|
| `--data-dir` | path | `.lore` | The graph the MCP tools serve. |
| `--read-only` | flag | off | Serve from a snapshot without holding redb's write lock — the posture for **several agents sharing one graph**. `memory.note` still works: it is fsynced to `inbox/` and folded in by the next writer. A read-only server also refreshes its snapshot when the writer moves on, so its memory is not frozen at process start. |

The released binaries and Docker image carry `mcp`, so this runs the stdio MCP memory server (tools in
[API.md](./API.md#mcp-tools-lore-mcp-stdio)). Built **without** it: prints the
tool contract and exits 0.

## `lore doctor`

| Flag | Type | Default | What it does |
|---|---|---|---|
| `--source` | `claude_code` \| `codex` \| `aider` | *(omit — sweeps all)* | Restrict the report to one connector. **Omitted, `doctor` sweeps every connector**, which is the useful default for "is this wired up?". A connector whose discovery errors is reported and skipped, never aborting the sweep. Prints the first 10 discovered files per connector. |

## Environment variables

| Env var | Read by | Default | What it does |
|---|---|---|---|
| `LORE_EMBED_BACKEND` | every store open | `hash` | Embedder tier: `hash` (deps-free lexical token-bag — no synonyms), `static` (alias `localmodel`; semantic, local GloVe-format vectors file, no inference/network), `neural` (contextual BERT-family via candle; needs a binary built with `--features neural`). Anything else is an error. |
| `LORE_EMBED_MODEL` | `static` / `neural` backends | *required for those backends* | `static`: path to a GloVe-text vectors file (`token f1 … fN` per line). `neural`: a model directory with `config.json` + `tokenizer.json` + `model.safetensors` (e.g. all-MiniLM-L6-v2). |
| `LORE_LLM_ENDPOINT` | ingest, `--features byo-llm` only | unset | Full chat-completions URL — OpenAI-compatible `/v1/chat/completions` (OpenAI, OpenRouter, vLLM, …) or Anthropic `/v1/messages`. All three `LORE_LLM_*` below must be non-empty or the BYO-LLM extractor stays off (deterministic extraction is used). |
| `LORE_LLM_API_KEY` | ditto | unset | BYO key. Read from the environment only; never logged or persisted. |
| `LORE_LLM_MODEL` | ditto | unset | Model id sent to the endpoint. |
| `LORE_LLM_PROVIDER` | ditto | inferred from endpoint host | `openai` \| `anthropic` — forces the request dialect when the endpoint host doesn't say. |
| `LORE_INTENT_ROUTING` | `lore ask` | off | `1`/`true`/`on`/`yes` lets the router classify a query and rank for the intent it picks. **Off by default**: routing changes ranking, and that change ships on a published recall@k, not on plausibility (PLAN.md §5.4 J7). With it off no classifier runs, no key is read and no extra vector is embedded, so the default path is untouched. `lore ask --intent` works either way. |
| `LORE_SYSTEMONE_PROVIDER` | intent routing, `--features systemone` only | inferred from the endpoint host, else `jev` when only a key is set | Which server: `jev` (hosted), `openjev`, `von`, or any other name (treated as a custom server — reachable, just with no presets). Naming a preset provider supplies its endpoint **and** model id, so pointing at a local server is one variable. |
| `LORE_SYSTEMONE_ENDPOINT` | ditto | the provider's preset (see below) | Where the server is. A **bare base URL is fine** — `http://localhost:8000` gets `/v1/systemone` appended; an already-complete path (including behind a gateway prefix) is left alone. A loopback or private-network endpoint **bypasses any `HTTP(S)_PROXY`** from the environment, since `localhost` is not implicitly proxy-exempt and a proxied environment would otherwise never reach a local server. |
| `LORE_SYSTEMONE_API_KEY` | ditto | unset | Credential, when the server wants one; `TYPESAFE_API_KEY` is accepted as a fallback since that is what the hosted provider's own tooling exports. **Required only for the hosted provider** — a self-hosted server usually takes none, and the `Authorization` header is sent only when a key is set (a keyless server can reject a token it cannot validate). Read from the environment only; never logged or persisted. |
| `LORE_SYSTEMONE_MODEL` | ditto | the provider's preset (see below) | Model id. Required for a server with no preset. Pin an exact version (e.g. `jev-1.13.0`) when a stored judgment has to stay reproducible. |
| `LORE_SYSTEMONE_TIMEOUT_MS` | ditto | `2000` | Request timeout. Deliberately short: every caller has a local fallback that is faster than waiting, so a long timeout is strictly worse than giving up. |
| `LORE_SYSTEMONE_THRESHOLD` | intent routing | `0.6` | Minimum confidence for a judgment to be used. Below it the tier is skipped and the next one down answers. A value outside `[0,1]` is ignored in favour of the default. |
| `LORE_AIDER_DIR` | `aider` connector discovery | unset | Extra director(ies) (OS path-separator-joined) scanned for `.aider.chat.history.md`, in addition to the CWD. |
| `HOME` / `USERPROFILE` | `claude_code` / `codex` discovery | OS | Locates `~/.claude/projects` and `~/.codex/sessions`. |

### System-1 providers

> Full write-up — the protocol, the three question primitives, the degradation contract, how to
> run a server locally and a troubleshooting table: [`docs/JEV.md`](./JEV.md). A runnable
> walk-through with a stdlib stub server: [`examples/jev-tandem/`](../examples/jev-tandem/).

One client speaks the shared `POST /v1/systemone` protocol, so the same build reaches the hosted
service and the self-hostable servers that implement the same endpoint. Presets exist only where a
project publishes a default endpoint and model id:

| `LORE_SYSTEMONE_PROVIDER` | Default endpoint | Key | Default model |
|---|---|---|---|
| `jev` (hosted) | `https://api.typesafe.ai/v1/systemone` | **required** | `jev-latest` |
| `openjev` (self-hosted) | `http://127.0.0.1:8080/v1/systemone` | optional | `openjev-latest` |
| `von` (self-hosted) | `http://127.0.0.1:8000/v1/systemone` | none | `von-1.0.0` |
| anything else | *set `LORE_SYSTEMONE_ENDPOINT`* | if the server wants one | *set `LORE_SYSTEMONE_MODEL`* |

A server with no preset is **not** second-class — it is how every other wire-compatible
implementation is reached, and the request it receives is byte-identical to the one a preset
provider gets. Only the hosted service is refused without a key.

```sh
# a local server, by name — endpoint and model come from the preset
LORE_SYSTEMONE_PROVIDER=von lore intent status --probe

# any other wire-compatible server
LORE_SYSTEMONE_ENDPOINT=http://10.0.0.7:9000 LORE_SYSTEMONE_MODEL=some-model-1.0 \
  lore intent status --probe

# the hosted service
LORE_SYSTEMONE_API_KEY=... lore intent status --probe
```

**The activation rule:** setting *any* of provider / endpoint / key turns the seam on; setting none
of them leaves it off. (It was "the key is the switch" in the first cut, which made every keyless
self-hosted server unreachable.) A half-configured provider logs a warning naming the missing
variable rather than silently doing nothing, and `lore intent status` prints the same reason.
Regardless of configuration, a binary built **without** `--features systemone` carries no HTTP
client and makes no request.

Servers that implement the Choice/Score/Noul idea over a *different* API (encoder-based
classifiers, logit readers, MLX/schema-based local tools) are not reachable through this client.

**Embedder pinning:** the store stamps which embedder (id + dimension) built its
vectors and **refuses to open under a different one** — mixing vector spaces
would silently break recall. Switching `LORE_EMBED_BACKEND`/`MODEL` means
re-running `lore index` into a **fresh** `--data-dir`.

## Connectors — what each one reads

All connectors are read-only over the user's own files, parse leniently (an
unrecognized record becomes an `Unknown` turn, never a hard error), and redact
secrets **before** anything is persisted, embedded, or hashed.

| `--source` | Auto-discovery root | Format |
|---|---|---|
| `claude_code` | `~/.claude/projects/<slug>/*.jsonl` (flat or `sessions/` layout, both globbed) | Claude Code JSONL |
| `codex` | `~/.codex/sessions/*.jsonl` | Codex CLI rollout JSONL |
| `aider` | CWD + `LORE_AIDER_DIR`, file `.aider.chat.history.md` | aider markdown history (lossy text; one file = one session in this cut) |

## Cargo features (build-time)

From [`Cargo.toml`](../Cargo.toml). Every build is pure-Rust, static, zero
Python/C/ML/network deps.

**What you get depends on how you obtained the binary.** A plain `cargo build`
enables **no** features. The **distributed artifacts** — the release binaries
built by [`ops/release.yml`](../ops/release.yml) and the Docker image — enable
**`mcp`, `attest` and `encrypt`**: a `lore mcp` that only prints its own tool contract is not a
usable integration, and neither is a `lore attest verify` that cannot verify. All three are pure
Rust, so the static-musl / air-gap property is unchanged. `index-hnsw` is **not** enabled in either, and `neural` /
`byo-llm` are source-only in all cases.

| Feature | Adds | Runtime knobs |
|---|---|---|
| `mcp` | the rmcp stdio MCP memory server behind `lore mcp`. **Enabled in the released binaries and the Docker image** — rmcp + schemars are pure Rust, so the static-musl / air-gap invariant is unchanged. Build it yourself only if you are compiling from source. | — |
| `attest` | Ed25519 signing and verification behind `lore attest` (ed25519-dalek). **Enabled in the released binaries and the Docker image.** | — |
| `encrypt` | `lore keygen`, `lore export --encrypt-to`, `lore import --identity` (age 0.13, post-quantum recipients only; no ssh/rsa). **Enabled in the released binaries and the Docker image.** | — |
| `byo-llm` | LLM decision re-distillation during ingest (reqwest) | `LORE_LLM_*` (above); any failure falls back to the deterministic extractor. |
| `neural` | the contextual embedder (candle; heavy build) | `LORE_EMBED_BACKEND=neural` + `LORE_EMBED_MODEL=<dir>` |
| `systemone` | the System-1 judgment client (reqwest) — typed questions to a server on the shared `POST /v1/systemone` protocol, hosted or self-hosted. Build it with `cargo build --features systemone`. Without it the binary carries no HTTP client and no variable can turn it on. (`typesafe` is a deprecated alias for this feature.) | `LORE_SYSTEMONE_*` (above) |
| `index-hnsw` | swaps the exact BruteForce vector index for pure-Rust HNSW (zero new deps) | — (build-time swap; the store is rebuilt from redb on open) |

Planned, intentionally **not** wired yet (kept honest in `Cargo.toml`):
`treesitter`, `usearch`, `localmodel`, `proxy`, `cursor`.

## Data-format & compatibility

- `--data-dir` holds `graph.redb` (redb, ACID: `nodes` / `edges` / `vectors` /
  `meta` / `cursors` tables, JSON-serialized values; vectors as raw
  little-endian `f32` bytes), `wal.log` (CRC-framed records,
  `[u32 len][u32 crc32][payload]`) and, when a read-only process has taken a
  note, `inbox/*.log` in the same framing — details + recovery semantics in
  [ARCHITECTURE.md](../ARCHITECTURE.md) and
  [OPERATIONS.md](./OPERATIONS.md#what-the-state-is----data-dir-layout).
- The `meta` table pins the embedder (id + dim); a mismatch is refused at open
  with a clear error.
- A pre-raw-f32 store (vectors stored as JSON text) is detected and refused
  with `re-run lore index into a fresh --data-dir`.
- A store written before `cursors` existed simply has no cursor rows: the first
  refresh reads everything once and records them.
- **No upgrade/downgrade promise at PoC** (a `format_version` is stamped in
  `meta`, and a store from a *newer* binary is refused rather than misread) — the
  graph is always cheaply rebuildable by re-running `lore index` over the
  original transcripts + repo, which remain the source of truth.
