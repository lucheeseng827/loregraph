# loregraph — Performance & headroom

> Measured numbers for capacity planning + docs. These are **performance** figures (time /
> memory / disk), not recall-quality (recall@k lands separately when the semantic embedder is
> benchmarked). Re-run the methodology below to refresh. Last measured 2026-06-29; the
> **incremental-refresh** section below was measured 2026-09-08 on different hardware and is
> kept separate rather than folded in, because mixing hosts in one table is how a benchmark
> starts lying.

## Test setup

| | |
|---|---|
| Build | **release** (`cargo build --release`) — the shipped size-opt profile (`opt-level="z"`, `lto`, `codegen-units=1`, `strip`) |
| Host | Windows 11, local SSD |
| Embedder | default `HashEmbedder` (256-dim, lexical) + `BruteForceIndex` (exact cosine) |
| Corpus | a real `~/.claude/projects` (72 Claude Code sessions, ~47k turns) **+** the loregraph monorepo |
| Graph | **24,686 nodes · 27,404 edges · 23,558 embeddings** (256×f32 = 1 KB/vector) |

## Headline numbers

| Operation | Time | Notes |
|---|---|---|
| **`lore index` (cold, full)** | **1.76 s** | 47k turns parsed/redacted/embedded + repo crunch + gix + redb checkpoint |
|  — sessions only | 0.92 s | 47k turns → chat nodes (incl. its own redb save) |
|  — repo only | 1.45 s | symbol scan + gix 400-commit history & diffs + save |
| **`lore ask` (open + recall)** | **~0.25 s** | dominated by rehydrating 24.7k nodes + 23.5k vectors from redb; recall itself is sub-ms |
| **`lore serve` resident RSS** | **148 MB** | the whole graph + vector index held in RAM (no spill) |

### `lore serve` API latency (warm, in-RAM)

| Endpoint | Latency | Payload |
|---|---|---|
| `/healthz` | 0.8 ms | 2 B |
| `/v1/graph?limit=400` (bulk) | 2.6 ms | 113 KB (T2: summaries, not full bodies) |
| `/v1/search?q=…&k=8` (recall) | 6.2 ms | 4.9 KB — BruteForce O(N) over 23.5k vectors |
| `/v1/graph/neighbors?id=…&depth=1–2` | 0.7–0.8 ms | adjacency-indexed (O(degree), not O(E)) |
| `/v1/node/{id}` (drill-down) | 0.8 ms | full body |

### On disk

| File | Size | |
|---|---|---|
| `graph.redb` | 129 MB | nodes/edges as JSON, vectors as raw f32 bytes; includes redb free pages, so logical data is less |
| `wal.log` | 0 B | truncated after the checkpoint (`save()`) |

## Overhead model (rules of thumb for headroom planning)

The whole graph is **RAM-resident** (rehydrated from redb at open; there is no paging/spill),
so RAM is the capacity ceiling — not throughput. From the figures above:

| Resource | Per-node | Project to scale |
|---|---|---|
| **RAM (resident)** | ~6 KB/node | 100k nodes ≈ **0.6 GB** · 500k ≈ **3 GB** · 1M ≈ **6 GB** |
| **Disk (redb)** | ~5 KB/node | 100k ≈ 0.5 GB · 1M ≈ 5 GB |
| **Index throughput** | ~14k nodes/s (≈27k turns/s ingest) | 1M nodes ≈ ~70 s cold |
| **Recall (BruteForce)** | ~0.25 µs/vector | 23.5k → 6 ms · 100k ≈ 26 ms · 500k ≈ 130 ms · 1M ≈ 260 ms |

> A node's resident cost is its `id`/kind/timestamps + `label`/`body`/`summary` strings +
> provenance, plus (for embedded nodes) a 1 KB vector in the index. Bodies dominate; a chat-heavy
> corpus skews larger, a code-heavy one smaller.

## Recommended headroom

| Scale (nodes) | RAM | CPU | Disk |
|---|---|---|---|
| Single repo, a few months of sessions (~10–30k) | **256 MB** | 1 core | ~150 MB |
| Busy dev, big repo, ~1 yr (~100k) | **1 GB** | 1–2 cores | ~0.5 GB |
| Monorepo + heavy history (~1M) | **8 GB** | 2–4 cores | ~5 GB |

- **CPU**: `index` is the only real load (1–2 cores, seconds for this corpus, largely
  sequential — extra cores help little). `serve`/`ask` are near-idle (sub-10 ms queries, one
  core). Idle `serve` ≈ 0% CPU (event-driven loopback).
- **Recall ceiling**: BruteForce is exact and fine to ~500k vectors (sub-150 ms). Past ~1M,
  query latency climbs linearly until the planned `index-hnsw` feature lands.
- **The hard limit is RAM** (full-resident design). A graph that doesn't fit RAM won't run; the
  DataFusion/Parquet off-load tier is design-only (not built).
- Release vs debug: index is ~**4–5× faster** in release (1.76 s vs ~8 s debug). Resident RAM is
  build-independent (~148 vs ~150 MB) — the graph dominates, not the code.

## Incremental refresh (2026-09-09)

A separate measurement, on **different hardware from the table above** — do not mix the two
numbers. This one isolates what the continuity change (`ARCHITECTURE.md` §9.1–9.2) did to a
*refresh*, which is the operation a `SessionEnd` hook or a watcher runs over and over.

Every row below was measured on the corpus the Methodology block's step 0 generates, so the
whole section is reproducible rather than merely reported. Times are the median of three runs on
a shared container and vary by ±15% between them; the **ratios** are the claim, not the
absolutes.

| | |
|---|---|
| Build | **release** (`cargo build --release`) |
| Host | Linux container, 2026-09-09 |
| Corpus | **synthetic**: 60 transcripts × 400 turns = 24,000 turns, 6.6 MB, no repo crunch |
| Graph | 36,105 nodes · 60,123 edges · 36,064 embeddings · 230 MB `graph.redb` |

| Operation | Time | What it does |
|---|---|---|
| `index` — cold, empty store | **3.72 s** | parse + redact + embed 24k turns, then checkpoint |
| `index` — **nothing changed** | **1.14 s** | hashes 60 files, reads/parses/embeds **nothing**, writes **no** redb rows |
| `index` — one transcript grew by a turn | **1.17 s** | tail-reads that turn; the other 59 files are skipped |
| `index --full` (the pre-change behaviour) | **4.74 s** | re-reads everything, rewrites the whole store |
| `ask` (open + recall) | **1.04 s** | the floor: `Store::open()` rehydrating 36k nodes + vectors |
| `context` — full brief, 1500-token budget | **1.09 s** | select + render, on top of the same open |
| `context --since <cursor>` — nothing new | **1.06 s** | same open; **0 tokens** of brief (220 chars) |

**Read the first three rows against the fourth.** A refresh went from 4.74 s to 1.14 s (4.2×),
and — more to the point — from "re-embed 24k turns and rewrite 230 MB" to "hash 6.6 MB and write
nothing". That is the difference between a hook people disable and one they forget is running.

**The remaining 1.14 s is not the feed; it is `Store::open()`** (the `ask` row is the same
1.04 s with no ingest at all). Rehydrating the whole graph from redb on every invocation is
backlog P8/I9, untouched by this change and the obvious next target — it is now ~90% of a no-op
refresh instead of ~25% of one.

**Token cost, which is the other half of the point.** The full brief cost 1,500 tokens of its
1,500 budget (and reported 11,965 decisions + 53 sessions + 18 files dropped — this synthetic
corpus makes a decision out of every assistant turn, so it is dense on purpose). The same brief
re-requested with its cursor cost **0 tokens**: one 220-character line saying the caller is up
to date. A session that crashes and reconnects pays for what changed, not for what it already
had.

## Methodology (to reproduce)

```bash
cargo build --release
LORE=target/release/lore.exe        # this block was measured on Windows; no .exe elsewhere
# cold index against your real corpus. `index` is incremental (ARCHITECTURE.md §9.1), so a
# reused data dir measures a *refresh*, not a cold build — start from an empty one.
rm -rf /tmp/bench
time $LORE index --sessions ~/.claude/projects --repo . --data-dir /tmp/bench
du -sh /tmp/bench                                  # on-disk size
# open + recall latency
time $LORE ask "storage engine decision" --data-dir /tmp/bench
# serve, then measure RSS + endpoint latency
$LORE serve --addr 127.0.0.1:7801 --data-dir /tmp/bench &
curl -s -o /dev/null -w "%{time_total}s %{size_download}B\n" "http://127.0.0.1:7801/v1/search?q=storage&k=8"
# RSS: ps / Get-Process lore | WorkingSet64
```

For the incremental-refresh table, the corpus is generated rather than personal (so it is
reproducible), and the interesting runs are the *second* and third:

```bash
# Measured on Linux (see this section's Host row), so the binary is `lore` — re-point $LORE
# rather than inheriting the .exe the Windows block above sets.
LORE=target/release/lore

# 0. the corpus, and an empty data dir. Both matter: `index` reads only what changed, so a
#    reused /tmp/bench makes step 1 a refresh rather than a cold build, and a missing
#    sess-007.jsonl makes step 3 a first read rather than a tail read (`cat >>` would create
#    it). Deterministic; reproduces the corpus row's shape — 60 transcripts × 400 turns,
#    ~6.4 MB — not its exact bytes, so re-measure rather than expecting these times. The
#    decision text varies per session on purpose: decisions are content-addressed, so repeating
#    one collapses 12,000 of them into 200 and the graph stops resembling the row above.
rm -rf ./sessions /tmp/bench && mkdir -p ./sessions
python3 - <<'GEN'
import json, pathlib
out = pathlib.Path("./sessions")
for s in range(60):
    lines = []
    for t in range(200):
        ts = f"2026-05-02T{t // 60 + 8:02d}:{t % 60:02d}:00Z"
        lines.append(json.dumps({"type": "user", "timestamp": ts, "cwd": "/work/bench",
                                 "version": "2.1.195",
                                 "message": {"role": "user",
                                             "content": f"session {s}: what should stage {t} do about retries?"}}))
        lines.append(json.dumps({"type": "assistant", "timestamp": ts, "cwd": "/work/bench",
                                 "message": {"role": "assistant", "content": [
                                     {"type": "text",
                                      "text": f"We'll use approach {t} for pipeline stage {t} of session {s} because it keeps the retry budget bounded and the failure mode observable."},
                                     {"type": "tool_use", "name": "Edit",
                                      "input": {"file_path": f"src/stage_{t % 40}.rs"}}]}}))
    (out / f"sess-{s:03d}.jsonl").write_text("\n".join(lines) + "\n")
GEN
# 1. cold
time $LORE index --sessions ./sessions --source claude_code --data-dir /tmp/bench
# 2. immediately again — every transcript is skipped on its content fingerprint
time $LORE index --sessions ./sessions --source claude_code --data-dir /tmp/bench
# 3. append a few turns to one transcript, then again — only that tail is read. The guard is
#    the point of the step: appending to a file that is not there measures the wrong thing.
test -f ./sessions/sess-007.jsonl || { echo "fixture missing — run step 0 first"; exit 1; }
cat >> ./sessions/sess-007.jsonl <<'TURN'
{"type":"user","timestamp":"2026-05-03T10:00:00Z","cwd":"/work/bench","message":{"role":"user","content":"and the retry budget?"}}
TURN
time $LORE index --sessions ./sessions --source claude_code --data-dir /tmp/bench
# 4. the old behaviour, for comparison
time $LORE index --sessions ./sessions --source claude_code --data-dir /tmp/bench --full
# 5. the brief, and the same brief resumed from its cursor
BRIEF=$($LORE context --data-dir /tmp/bench --format json)
echo "$BRIEF" | jq '{used_tokens, dropped, cursor}'
# Capture the cursor rather than eyeballing it: an unset $CURSOR is not a loud failure —
# `--since ""` reaches the parser as Some(""), which resets to a *full* brief with
# up_to_date=false, silently disproving the very row this step checks.
CURSOR=$(echo "$BRIEF" | jq -r .cursor)
$LORE context --data-dir /tmp/bench --since "$CURSOR" --format json | jq '{used_tokens, up_to_date}'
```

Numbers scale with graph size and corpus shape; re-measure on your hardware for an exact figure.
