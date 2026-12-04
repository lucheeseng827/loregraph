# `jev-tandem` — loregraph + a System-1 judge + a frontier model, on your laptop

Three models, three jobs, one question:

| | Job | Cost | Fails how? |
|---|---|---|---|
| **loregraph** | recall what you already decided, with `session_id` + `commit` provenance | local, 0 tokens | degrades to a lexical scan |
| **A System-1 model** (Jev / openjev / von) | answer three *typed* questions about the recall in ~100ms | ~400 input tokens | discarded — the caller's local default runs |
| **A frontier model** (Anthropic / OpenAI) | write the answer, grounded in the brief | the expensive one | only called when the gate says so |

The gate is the point. Without it every question costs a frontier call. With it,
the questions your graph already answers cost a few hundred System-1 tokens and
nothing else — and **every judgment degrades**, so a judge that is down, slow, or
unsure cannot make the answer worse than not having it.

## Run it

```sh
./run.sh                       # builds lore, fabricates a repo + transcript, walks all four branches
./run.sh --keep                # leave the scratch dir behind to poke at
./run.sh --provider anthropic  # let a frontier model write the escalated answer (needs a key)
LORE_BIN=/path/to/lore ./run.sh   # skip the build
```

Needs `cargo`, `python3` and `git`. No keys, no pip installs, no network — unless
you pass `--provider`. Everything lands in one `mktemp -d` that is removed on exit.

Building `lore` needs a recent stable Rust (loregraph reaches a minimum supported
version transitively through `gix`); if `cargo build` complains about rustc, run
`rustup update stable` or point `LORE_BIN` at a binary you already have.

## What is in here

| File | What it is |
|---|---|
| `openjev_stub.py` | a **stub** System-1 server on `POST /v1/systemone` — stdlib only, deterministic, keyless |
| `tandem.py` | the orchestrator: recall → judge → route → answer, against Anthropic and/or OpenAI |
| `measure.py` | what all of it costs **on your graph** — briefs, cursors, `k`, cache-safety, judgments |
| `run.sh` | the whole walk-through, self-contained |

### `openjev_stub.py` is a stub, not openjev

It speaks the protocol correctly. It does **not** judge correctly — its
"probabilities" come from a crude lexical overlap with a four-character stemmer,
not from a calibrated model. Its purpose is that the guide runs on a laptop in CI
and on an air-gapped machine, and that you can exercise branches a real model
makes hard to reach:

```sh
python3 openjev_stub.py --flat                       # every answer under the threshold -> fallback path
python3 openjev_stub.py --latency-ms 2500            # trips the client's 2s timeout
python3 openjev_stub.py --require-key hunter2        # 401 without a bearer token
python3 openjev_stub.py --pin needs_synthesis=noul:0.05   # force one answer, test your own gate
python3 openjev_stub.py -v                           # print every request and answer
```

`--pin` is the one to reach for when testing your own routing: a lexical scorer
cannot decide "does this need synthesis?", so pin it to `0.05` and to `0.95` and
check that both branches of your code do what you meant.

Move to a real server — `LORE_SYSTEMONE_PROVIDER=openjev`, `=von`, or `=jev` for
the hosted one — the moment you care about the answer rather than the shape.

### `tandem.py`

```sh
python3 openjev_stub.py --port 8080 &
export LORE_SYSTEMONE_ENDPOINT=http://127.0.0.1:8080
export LORE_SYSTEMONE_MODEL=openjev-stub-1.0.0

python3 tandem.py "what did we decide about the storage engine" \
  --data-dir /tmp/lore-demo --repo . --provider anthropic
```

It reads the same `LORE_SYSTEMONE_*` variables `lore` itself reads, so pointing
the binary and this script at one server is a single export. `--json` emits the
whole run — recall, every raw judgment, the gate decision, the answer — as one
object, which is the shape to log if you want to tune thresholds against real
traffic later.

Two design decisions in it are worth copying:

* **The judged state and the cited context are different renderings of the same
  hits.** Provenance goes to the frontier model, which must attribute every claim;
  it is stripped from what the judge sees. Leaving `session …, commit …` in the
  judged state biases a classifier toward answering `provenance` for every
  question, because the words are right there.
* **Questions are grouped by subject, not batched blindly.** Routing judges the
  developer's *question*; sufficiency and synthesis judge *what was recalled for
  it*. Different subjects, so two requests — and the two questions that share a
  subject ride together in the second, because the state is charged once per
  request.

## Expected output

The cold run against the stub (`--pin needs_synthesis=noul:0.05`):

```
1. loregraph  5 hit(s), brief 138 tokens (full), 18.2ms, 0 frontier tokens

2. System-1 judgment  openjev-stub-1.0.0 via http://127.0.0.1:8085/v1/systemone (5.7ms, 377 input tokens)
   intent           decision                                       conf 0.97  used
   sufficiency      2.11 (partially answered - some of it is here, some is missing) conf 0.83  used
   needs_synthesis  p=0.05                                         conf 0.90  used

3. route  intent=decision  answer from the graph
   synthesis p=0.05, sufficiency 2.11/3

4. answer
   [from the graph, 0 frontier tokens]
     [Decision] Let's use redb for the durable store instead of sled — … (session demo-claude-code, commit 486c48ea)
```

Ask the same question again and the brief drops to **0 tokens (delta)** — the
cursor from the first run came back, nothing changed since, so there is nothing to
re-read. That is the difference between resuming a session for a couple of dozen
tokens and paying for the whole pack every time.

Kill the stub and ask again:

```
2. System-1 judgment  not used - provider call failed: <urlopen error [Errno 111] Connection refused>
   every gate below therefore took its local default

3. route  intent=exploratory  escalate to a frontier model
   no trusted judgment - conservative default
```

Still answered. That is the invariant.

### `measure.py` — don't trust my numbers, measure yours

```sh
python3 measure.py --data-dir .lore --repo . --query "what did we decide about retries"
```

No frontier calls, nothing to pay. It prints what a brief costs at each `--budget`,
what the cursor saves, whether the brief is a **cache-safe prefix** (it is — the
header's timestamp is the cursor's watermark, not the wall clock; section 3 checks
that byte-for-byte, and reports the workaround if you are on an older `lore` whose
header was wall-clock), what a recall hit costs at each `k`, and what a judgment costs
as the evidence grows. Every figure in
[`../../docs/EFFICIENCY.md`](../../docs/EFFICIENCY.md) came out of this script; the
ratios generalize, the absolutes do not.

The headline it will show you: **`k` is a frontier cost, not a judge cost.** Going
from `k=3` to `k=20` moved the judge 307 → 341 tokens, while the same evidence runs
~60 tokens *per hit* everywhere else. Judge generously, escalate narrowly.

## Next

* [`../../docs/EFFICIENCY.md`](../../docs/EFFICIENCY.md) — the measured cost model and
  the six levers, in payoff order.
* [`../../docs/JEV.md`](../../docs/JEV.md) — Jev, openjev and the System-1 seam: the
  protocol, the three primitives, configuration, and what a judgment is allowed to
  decide.
* [`../../docs/TANDEM.md`](../../docs/TANDEM.md) — running the graph alongside
  OpenAI and Anthropic, and retrieving your Claude Code and Codex sessions
  efficiently.
