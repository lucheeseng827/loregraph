# Using loregraph without burning tokens

loregraph exists to *stop* you paying a model to re-derive something you already
decided. It is easy to wire it up so that it does the opposite — a full brief on
every turn, `k=50` by default, a cache that never hits — and end up paying for
memory *and* for the model that ignored it.

This is the cost model, measured rather than asserted, and the six levers that
matter, in the order they pay off.

> **Reproduce these numbers on your own graph.** Every figure below came from
> [`examples/jev-tandem/measure.py`](../examples/jev-tandem/measure.py) against one
> graph — 48,403 nodes from a 468-turn session over this monorepo. Yours is a
> different size and shape. **The ratios generalize; the absolutes do not.**
>
> ```sh
> python3 examples/jev-tandem/measure.py --data-dir .lore --repo . \
>   --query "what did we decide about retries"
> ```
>
> It makes no frontier API calls and costs nothing. Token counts are `len(text)/4`
> — close enough to compare options against each other, which is all they are for.

---

## The cost model in one table

| Layer | What it costs | Scales with |
|---|---|---|
| `lore index` / `ask` / `context` | **nothing** — local, no network in the default build | — |
| a recall hit in the agent's context | **~60 tokens each**, linear in `k` | `k`, and how long it stays in the window |
| the continuity brief | ~150 tokens full, ~65 delta | your decisions of record, capped by `--budget` |
| a System-1 judgment | ~300 tokens, **flat in `k`** | the *questions*, not the evidence |
| a frontier call | thousands of input tokens, dollars | everything you put in front of it |

Two things in that table are the whole game, and both are counter-intuitive:

**`k` is a frontier cost, not a judge cost.** Raising `k` from 3 to 20 moved the
judge from 307 to 341 tokens — it barely noticed — while the same evidence costs
~60 tokens *per hit* in the agent's context and again in every frontier prompt
that carries it. So you can afford to **judge generously and escalate narrowly**.

**The expensive thing is repetition, not size.** A 150-token brief is nothing. A
150-token brief re-sent on all forty turns of a session is 6,000 tokens of pure
duplication, and that is before the agent's own history. Almost every lever below
is really the same lever: *stop sending the same bytes twice.*

---

## Lever 1 — answer locally, and don't call anything

The cheapest frontier call is the one the graph already answered. `lore ask` and
`lore context` are local reads over a redb snapshot: no network, no tokens, ~15ms.
The default build carries no HTTP client at all.

This is what the judgment gate in [`docs/TANDEM.md`](./TANDEM.md) is *for* — not to
make the frontier call better, but to establish that a large class of questions
("what did we decide about X", "which commit introduced Y") never needs one. Every
question that ends at this layer costs nothing.

Measure it honestly: log how often your gate escalates. If it escalates on
everything, the gate is costing you ~300 tokens a query and buying nothing, and you
should either fix the gate or remove it.

---

## Lever 2 — the cursor (the highest-value habit)

```
full brief   ~148t
delta brief   ~64t   up_to_date=True   (57% cheaper)
```

57% is the *floor*, measured on a brief that is already small. The saving is
proportional to how much you would otherwise re-read, and it repeats on every turn.

```sh
pack=$(lore context --repo . --format json)
cursor=$(jq -r .cursor <<<"$pack")
# next time
lore context --repo . --since "$cursor"
# -> "Nothing new since your cursor — your context is current."
```

Rules for cursor discipline:

* **Persist it** somewhere that outlives the turn — a file, the agent's session
  state, `<data-dir>/tandem-cursor.json` as the example does. A cursor you drop is
  a full brief you pay for again.
* **A bad cursor is not an error.** Corrupt, or issued for another scope, returns a
  *full* brief with `reset: true` and a `reset_reason`. Handle it as data, not as a
  failure — and log `reset_reason`, because a cursor resetting every time means you
  are paying full price and not noticing.
* **`up_to_date: true` is the cheap reply you are aiming for.** Most turns should
  hit it. If yours never do, something is re-indexing between calls.

---

## Lever 3 — pick the narrowest tool

Measured on the same question, as whole JSON results — which is what an MCP tool
actually puts in the agent's context:

| Call | Cost |
|---|---|
| `ask --k 3` | ~194t |
| `ask --k 8` | ~496t |
| `context` (no focus) | ~530t |
| `context --focus` | ~1068t |

And by `k`:

| `k` | Result size | Per hit |
|---|---|---|
| 3 | ~194t | 64t |
| 8 | ~496t | 62t |
| 20 | ~1228t | 61t |
| 50 | ~3114t | 62t |

Guidance that follows:

* **`k=8` is the default for a reason; `k=50` is a mistake you make once.** Three
  good hits beat twenty mediocre ones, and cost a sixth as much. Raise `k` when
  recall is *missing* something, never speculatively.
* **`memory.recall_decision` is the cheapest useful call in the set** — it filters
  to Decision nodes, so it returns the thing you asked for instead of everything
  adjacent to it. Reach for it before `memory.search` whenever the question is
  "what did we decide".
* **`memory.related` beats a second search.** One neighborhood walk around a known
  anchor costs less than re-ranking the whole store again with different words.
* **`--focus` is not free.** It adds a whole section. Use it when you are about to
  start work on something specific; skip it when you just want the decisions.

### Brief at the start, MCP during

Use both, at different moments. The brief is a *session-opening* artifact: one
pack, budgeted, delta-aware, pasted into the system prompt or `AGENTS.md`. MCP is
for *mid-session* questions the brief did not anticipate. Paying for the whole
brief on every turn is the mistake; so is making the agent search from cold for
something the brief would have handed it for free.

### On `--budget`

```
budget  300   ~148t   dropped={}
budget 8000   ~148t   dropped={}
```

On this graph the budget never binds, so raising it buys nothing. **`dropped` is
the only signal that matters**: non-zero means the budget truncated a section and
you should raise it or ask something narrower. Zero means a bigger budget is dead
weight. Do not tune this number by feel — read `dropped`.

---

## Lever 4 — prompt caching

If you send the brief to a frontier model repeatedly, cache it. The brief is built to
make that safe; one thing will still silently stop it working.

### The brief is a cache-safe prefix

```
cursor stable across two calls:    True
sections stable:                   True
whole brief byte-identical:        True
```

The pack is a pure function of the store's contents. Its header reads:

```
# loregraph context — /home/me/src/app
_repo at commit 9967ec0c_
_cursor `lore1:71adefc6:1757000112000` · memory as of 2026-09-20 09:31 UTC_
```

and that timestamp is a human rendering of **the watermark inside the cursor** — the
newest thing the graph has observed — not the clock at the moment you asked. So the
brief changes when your memory changes and not before, which is exactly when a cached
prefix *should* be invalidated. Cache `pack["markdown"]` as-is.

> **This used to be the other way round.** The header carried
> `generated = Utc::now()` rendered to the minute, so the *front* of the brief — the
> part a prefix cache is most sensitive to — flipped at every minute boundary even
> when nothing had happened, silently re-billing the whole cached prefix. A second,
> subtler one sat in the `focus` section, which is ranked through `ask::recall`: its
> recency term decayed against the wall clock, so two near-tied candidates could swap
> places purely because time had passed. Both are closed —
> [`ContextPack::as_of_ms`](../src/context.rs) is graph-derived, and the pack ranks
> through `ask::recall_at` against the graph's own clock. **On a `lore` predating that
> change, strip the header before caching:** `pack["markdown"].split("\n\n", 1)[1]`.
>
> `measure.py` section 3 tells you which behaviour your binary has.

### The trap: a small brief never caches

The minimum cacheable prefix is model-dependent — roughly 512–4096 tokens. A
150-token brief is under it on every model, so `cache_control` on it does
**nothing**, silently. At that size the lever is not caching, it is *not sending it
twice* (Lever 2).

So: **check, don't assume.**

```python
response.usage.cache_read_input_tokens   # zero across repeated calls = no cache
```

If it is zero every time, something in your prefix is moving. Usual suspects, in
order: the brief header above, a timestamp or request id you added yourself,
unsorted JSON, a tool list that varies, and the question placed *before* the
breakpoint instead of after.

### Ordering

Render order is `tools` → `system` → `messages`. Stable content first, volatile
content last:

```python
system=[
    {"type": "text", "text": SYSTEM_PREAMBLE},                       # frozen
    {"type": "text", "text": brief, "cache_control": {"type": "ephemeral"}},
],
messages=[{"role": "user", "content": query}],                       # volatile
```

### Caching and the cursor pull in opposite directions

Worth stating plainly, because it is the one place the two levers fight. A *delta*
brief is small but changes every time you take one — a moving prefix, so it never
caches. A *full* brief is stable while the graph is, so it caches well but costs
more the first time.

The resolution is to use them at different timescales: **a full brief as the cached
prefix for a session**, and **deltas** to decide whether that prefix needs
regenerating at all. A delta that answers `up_to_date: true` costs ~65 tokens and
tells you the cached prefix is still correct; only when it reports something new do
you take a fresh full brief and pay to re-establish the cache. Refresh on the
cursor, in other words — not on a timer, and not every turn.

---

## Lever 5 — the judgment gate

~300 tokens per query, ~5ms against a local server. What that buys is skipping
frontier calls you did not need. The arithmetic: if a frontier call costs ~3,000
input tokens, the gate pays for itself the moment it prevents **one call in ten**.

Three ways to keep it cheap:

**Trim the questions, not the evidence.** ~250 of those ~300 tokens are the question
definitions — seven intent options with descriptions, four sufficiency levels — and
they are identical on every request. Shrinking the evidence saves ~1 token per hit;
shrinking the option set saves on every query forever. If judge cost ever shows up
in your bill, that is the only place to look.

**Batch by subject, not blindly.** The state is charged once per request, so
questions about the same subject should ride together. But questions about
*different* subjects must not — see [`docs/JEV.md`](./JEV.md); batching them
corrupts the routing answer, and a wrong route costs more than a second request.

**Don't let it retry.** The default timeout is 2,000ms and there is no retry, on
purpose: every caller has a local fallback that is *faster than waiting*. If you add
retries around a judgment you have inverted the whole design — you are now paying
latency and tokens for something whose entire contract is that it is optional.

### The tier-order gotcha

With intent routing on and a provider configured, the order in
[`src/intent.rs`](../src/intent.rs) is:

1. **`Tier::SystemOne`** — the paid one
2. `Tier::Onboard` — your trained head, free and local
3. `Tier::Heuristic` — cue phrases, free

**The paid tier runs first, on every routed query.** That order is right for
accuracy — most capable first, each falling through on low confidence — but it is
the *expensive* order, and it has one consequence people get wrong: **training the
onboard head does not reduce your System-1 calls.** The head is only consulted when
the provider is absent or under-confident.

The levers, then:

* **Routing is off by default** (`LORE_INTENT_ROUTING=1` turns it on). Off means no
  classifier runs at all — no key read, no vector embedded for routing's sake.
* **Unset the provider** and the free head becomes tier 1. If your labelled head is
  good on your phrasing, this is the cheap configuration and costs you very little
  accuracy.
* **`lore ask --intent <i>`** skips classification entirely when you already know
  the shape of your question.
* Check what actually answered: `lore ask --json` reports `routed_by`
  (`systemone` / `onboard` / `heuristic` / `explicit`).

---

## Lever 6 — pay at ingest or pay at query, and know which

Two seams can spend money, with opposite economics:

| | `byo-llm` (ingest) | System-1 (query) |
|---|---|---|
| When | once per candidate turn, at `lore index` | every routed query |
| Cost | a frontier call per turn | ~300 tokens per query |
| Amortizes | **yes** — every later recall is free | no — forever, per query |

If a turn is recalled more than once, distilling it at ingest is the cheaper side of
the trade. If your graph is large and your query volume low, the reverse. They
compose; neither replaces the other. The deterministic extractor is free and is
what runs when neither is configured.

> ⚠️ **`lore index --full` re-reads every transcript and rewrites the whole store.**
> With `byo-llm` configured that means **re-distilling every candidate turn** —
> hundreds of frontier calls, at once, silently. The incremental path (unchanged
> files skipped by fingerprint, grown files tailed from where the last run stopped)
> reads nothing and costs nothing, which is what makes `lore install-hooks` safe to
> leave on. Use `--full` when you believe the store has drifted, and **unset
> `LORE_LLM_*` first** unless you actually mean to pay for that.

---

## The quiet money-burners — a checklist

Things that cost real money and produce no error message:

- [ ] **The full brief on every turn.** The single most expensive habit, because it
      repeats. → Lever 2.
- [ ] **`k` raised speculatively.** ~60 tokens per hit, on every turn it stays in the
      window. → Lever 3.
- [ ] **A cache that never hits.** `cache_read_input_tokens == 0` across repeated
      calls — a brief under the minimum cacheable prefix, a volatile prefix of your own,
      or an older `lore` whose brief header was wall-clock. → Lever 4.
- [ ] **A cursor that resets every time.** You are paying full price and the only
      sign is `reset_reason` in a field you are not logging. → Lever 2.
- [ ] **Retries around a judgment.** It has a local fallback; waiting is strictly
      worse than giving up. → Lever 5.
- [ ] **`--full` with `LORE_LLM_*` set.** Hundreds of frontier calls in one command.
      → Lever 6.
- [ ] **A gate that escalates on everything.** ~300 tokens a query for nothing.
      Check your escalation rate before trusting the gate.
- [ ] **The agent re-searching because the brief was too narrow.** Three
      `memory.search` calls at ~500t each cost more than one `--focus` brief. If you
      see a search loop, widen the brief instead of tuning `k` down.
- [ ] **A budget raised by feel.** If `dropped` is empty, a bigger budget buys
      nothing. → Lever 3.

---

## What to log

You cannot tune any of this without numbers. The minimum worth recording per query:

| Field | Where from | Tells you |
|---|---|---|
| `used_tokens`, `dropped`, `delta`, `up_to_date`, `reset_reason` | `lore context --format json` | whether the cursor and budget are working |
| `routed_by`, `degraded`, hit count | `lore ask --json` | which tier answered, and whether recall fell back to a lexical scan |
| System-1 `usage.input_tokens`, latency | the verdict | judge cost, and whether it is timing out |
| escalation rate | your own gate | whether the gate is earning its keep |
| `cache_read_input_tokens` | the Anthropic response | whether caching works at all |

[`tandem.py --json`](../examples/jev-tandem/tandem.py) emits all of the loregraph and
judgment fields as one object per run, which is the shape to append to a log and
aggregate later.

---

## A default configuration that behaves

```sh
# free, local, no network — the floor
lore index --source all --repo . --data-dir .lore
lore install-hooks --repo . --git          # incremental; reads nothing when nothing changed

# serve memory to the agent, read-only if several share the graph
lore mcp --read-only --data-dir .lore

# routing: leave off until you have a recall number that says otherwise
# LORE_INTENT_ROUTING=1

# the judge: local and keyless, so a judgment costs latency and nothing else
export LORE_SYSTEMONE_PROVIDER=von
lore intent status --probe
```

In the agent: `memory.context` **once** at session start with a persisted cursor,
`memory.recall_decision` / `memory.search --k 8` for what the brief did not cover,
and a frontier call only when the gate says the graph cannot answer. That setup
costs tokens roughly in proportion to how much genuinely new work you are doing,
which is the only cost curve worth having.

---

## See also

* [`docs/TANDEM.md`](./TANDEM.md) — the full wiring: sessions in, memory out, the
  gate in front of the frontier call.
* [`docs/JEV.md`](./JEV.md) — the System-1 seam, the primitives, and the degradation
  contract.
* [`examples/jev-tandem/measure.py`](../examples/jev-tandem/measure.py) — reproduce
  every number above against your own graph.
* [`BENCHMARKS.md`](../BENCHMARKS.md) — measured *performance* (index time, RSS,
  recall latency, on-disk size), as opposed to token cost.
