# Jev, openjev, and the System-1 seam

loregraph's retrieval and extraction paths repeatedly need a *small, typed judgment*
about a piece of text: "is this turn a durable decision?", "which of these seven
things is the user asking for?", "how well does this evidence answer that query?".

Those are not generation problems. Until recently there were two ways to answer
them and both were wrong shapes:

* **hand-rolled heuristics** ([`src/decision.rs`](../src/decision.rs), cue phrases) —
  fast, free, deterministic, and blind to any phrasing nobody anticipated;
* **a full autoregressive LLM call** ([`src/llm.rs`](../src/llm.rs), the `byo-llm`
  feature) — a token-metered text generator used as a classifier, then parsed back
  into a category with a regex. Seconds of latency, a bill per query, and no
  calibrated number to gate on.

A **System-1 model** is the right shape for the job. It does not generate text: it
returns a *typed answer plus a probability distribution* over outcomes the caller
declared in advance, in ~70–500ms. [`src/systemone.rs`](../src/systemone.rs) is
loregraph's provider-agnostic contract for that class of model.

> **Naming.** *Jev* is the hosted service at [typesafe.ai](https://typesafe.ai) that
> published the protocol. *openjev* and *von* are independent, self-hostable servers
> implementing the same `POST /v1/systemone` endpoint. loregraph talks to all of them
> through one client, and to anything else on that endpoint through the same client
> with one variable set. The cargo feature is called `systemone`, not `jev` or
> `typesafe`, because the seam is the protocol and not the vendor. (`typesafe` remains
> as a deprecated alias — it is what the first cut was called.)

---

## One protocol, several servers

| `LORE_SYSTEMONE_PROVIDER` | Default endpoint | Key | Default model |
|---|---|---|---|
| `jev` (hosted) | `https://api.typesafe.ai/v1/systemone` | **required** | `jev-latest` |
| `openjev` (self-hosted) | `http://127.0.0.1:8080/v1/systemone` | optional | `openjev-latest` |
| `von` (self-hosted) | `http://127.0.0.1:8000/v1/systemone` | none | `von-1.0.0` |
| anything else | *set `LORE_SYSTEMONE_ENDPOINT`* | if the server wants one | *set `LORE_SYSTEMONE_MODEL`* |

**`Custom` is not a lesser tier.** It is how every other wire-compatible server is
reached, and the request it receives is byte-identical to the one a preset provider
gets. A preset exists only where a project publishes a default endpoint and model id
we can point at without guessing; inventing defaults for a server we have not
verified would mean silently sending it a wrong model id, which is worse than asking
for one.

Three deliberate non-features:

* **A port is never a provider signal.** An earlier cut read `:8000` as `von` and
  `:8080` as `openjev` — the two most generic ports in existence. Presets are opted
  into *by name*; only an unambiguous host (`typesafe.ai`, `openjev`, `von` as a whole
  token) is inferred from a URL.
* **A preset's own endpoint is not self-identifying.** `http://127.0.0.1:8080/v1/systemone`
  names nothing, which is why naming the provider is how you get its model id too.
* **Servers that implement the *idea* but not this endpoint** — encoder-based
  classifiers, logit readers, MLX/schema-based local tools — are **not** reachable
  through this client. They each need their own [`SystemOne`] impl, which is exactly
  what the trait is for.

---

## Three question primitives — the whole surface

| Primitive | Ask | Answer |
|---|---|---|
| `noul` | a yes/no proposition | `p` ∈ [0,1] — the probability of "yes" |
| `choice` | pick one of N declared options | the option + a probability per option + confidence |
| `score` | rate against ordered, described levels | a (possibly fractional) level + per-level probabilities + confidence |

The wire shape, both directions:

```jsonc
// POST /v1/systemone
{
  "state": "what did we decide about the storage engine",   // any JSON: string, object, array
  "model": "openjev-latest",
  "questions": {
    "intent": {
      "type": "choice",
      "instructions": "Which kind of answer are they asking for?",
      "criteria": { "decision": "…what was chosen, why, and what was rejected.",
                    "timeline": "…what happened recently, newest first." }
    },
    "durable": {
      "type": "noul",
      "instructions": "Is this turn a durable decision worth remembering?",
      "criteria": { "true": "a choice was made and a rationale given",
                    "false": "a question, or thinking out loud with nothing settled" }
    },
    "fit": {
      "type": "score",
      "instructions": "How completely does this evidence answer the question?",
      "criteria": ["unrelated", "mentioned but unanswered", "partially", "fully, with reasoning"]
    }
  }
}
```

```jsonc
{
  "model": "jev-1.13.0",            // the EXACT version that answered - stamp this on anything you keep
  "answers": {
    "intent":  { "type": "choice", "choice": "decision",
                 "probabilities": { "decision": 0.86, "timeline": 0.14 }, "confidence": 0.91 },
    "durable": { "type": "noul", "noul": 0.93 },
    "fit":     { "type": "score", "score": 2.71, "legend": [...], "probabilities": [...], "confidence": 0.83 }
  },
  "usage": { "input_tokens": 377, "output_tokens": 8 }
}
```

Three things about this shape are load-bearing:

**The question lives on the output side, never in the state.** The state is only
*what is being judged*. This is what makes the same recalled text reusable across
several questions, and it is the discipline that keeps a "prompt" from creeping back
in.

**Batch by subject, not blindly.** Several questions in one request is the
cost-efficient shape — the state is charged once and each question is answered
against it. But that only applies to questions *about the same subject*. Asking
"which kind of question is this?" over a state stuffed with recalled evidence
quietly corrupts the routing answer, because the classifier reads the evidence as
part of the question. Two subjects means two requests; see
[`examples/jev-tandem/tandem.py`](../examples/jev-tandem/tandem.py)'s `build_batches`.

**`confidence` is the number you gate on, and a `noul` does not have one.** The
reference protocol says a noul's single probability *is* the answer, so loregraph
derives a comparable stand-in from how far it sits from maximal uncertainty —
`|p − 0.5| · 2`, so `p = 0.5` → 0.0 and `p ∈ {0,1}` → 1.0. A server that *does*
report a confidence overrides that: it knows its calibration, we were only
inferring. One consequence worth internalising: **a noul needs `p ≤ 0.2` or
`p ≥ 0.8` to clear the default 0.6 threshold.** A judge that is genuinely unsure
about a yes/no question will be discarded, which is correct.

---

## The degradation contract

This is the part to read twice if you are adding a new call site.

> A judgment is an **improvement over** a local default, never a **prerequisite for**
> it.

Concretely, every caller must take its local deterministic path when *any* of these
holds — and all four are ordinary, not exceptional:

1. `systemone::from_env()` returns `None` (nothing configured — the default);
2. the call errors (server down, DNS, timeout, 401, malformed body);
3. the provider returned no answer for that question id;
4. the answer's confidence is below `LORE_SYSTEMONE_THRESHOLD` (default `0.6`).

`Verdict::get_confident(id, threshold)` exists so that (3) and (4) collapse into the
same `None`, because they mean the same thing to a caller: *no usable judgment, run
the fallback*. Reaching for `get()` instead is how an untrusted answer gets used.

There is a corollary about *which way* a missing judgment should fall. In the worked
example the gate escalates to a frontier model unless the judge is confident the
graph already answers the question, and every missing or discarded judgment falls to
the escalating side. That asymmetry is deliberate: a needless frontier call costs
money, a skipped one costs a wrong answer, and those are not the same mistake.
**Design your gate so that the judge failing entirely leaves you exactly where you
were before you added it.**

### The air-gap invariant

The default build is pure-Rust, zero-network, air-gap-clean ([`PLAN.md`](../PLAN.md)
§7). The HTTP client only exists behind `--features systemone`; in a binary built
without it, `from_env()` returns `None` **regardless of the environment**. No
variable can turn it on. `lore intent status` says so plainly:

```console
$ lore intent status
System-1 provider: disabled (built without --features systemone)
```

---

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `LORE_SYSTEMONE_PROVIDER` | inferred from the endpoint host, else `jev` when only a key is set | `jev` / `openjev` / `von`, or any other name (a custom server — reachable, just with no presets) |
| `LORE_SYSTEMONE_ENDPOINT` | the provider's preset | **A bare base URL is fine** — `http://localhost:8080` gets `/v1/systemone` appended; an already-complete path, including behind a gateway prefix, is left alone |
| `LORE_SYSTEMONE_API_KEY` (or `TYPESAFE_API_KEY`) | unset | Required only for the hosted provider. Read from the environment only; never logged or persisted |
| `LORE_SYSTEMONE_MODEL` | the provider's preset | Pin an exact version (`jev-1.13.0`) when a stored judgment has to stay reproducible |
| `LORE_SYSTEMONE_TIMEOUT_MS` | `2000` | Deliberately short — every caller has a local fallback that is *faster* than waiting |
| `LORE_SYSTEMONE_THRESHOLD` | `0.6` | Minimum confidence to use a judgment. A value outside `[0,1]` is ignored in favour of the default — a `2.0` is a typo, not an intent |

**The activation rule: setting *any* of provider / endpoint / key turns the seam on;
setting none of them leaves it off.** It used to be "the key is the switch", which
was wrong for this ecosystem — a local `von` needs no key, so keying activation to a
credential made every self-hosted server unreachable. What is preserved is the part
that matters: an install nobody configured makes no network call.

A *half*-configured provider is a mistake worth saying out loud, so it logs a warning
naming the missing variable rather than silently doing nothing:

```console
$ LORE_SYSTEMONE_PROVIDER=jev lore ask "…"
WARN System-1 provider not configured: provider `jev` needs a key — set LORE_SYSTEMONE_API_KEY
```

### Two things the client does for you

**A loopback or private-network endpoint bypasses `HTTP(S)_PROXY`.** An HTTP client
picks those up from the environment and `localhost` is *not* implicitly exempt — so
in any proxied environment (a corporate network, a sandboxed CI runner) a request to
a self-hosted server on loopback would be handed to a proxy that cannot route it.
127.0.0.0/8, 10/8, 192.168/16, 172.16–31/12, 169.254/16 and `localhost` are all
treated as local.

**An error never echoes the response body.** The state we sent can contain transcript
text; a provider echo in a log would put it there.

---

## Running one locally

### The stub in this repo — nothing to install

```console
$ python3 examples/jev-tandem/openjev_stub.py --port 8080
stub System-1 server on http://127.0.0.1:8080/v1/systemone (model openjev-stub-1.0.0, keyless)

$ export LORE_SYSTEMONE_ENDPOINT=http://127.0.0.1:8080
$ export LORE_SYSTEMONE_MODEL=openjev-stub-1.0.0
$ lore intent status --probe
System-1 provider: configured — provider=custom model=openjev-stub-1.0.0 endpoint=http://127.0.0.1:8080/v1/systemone key=none timeout=2000ms threshold=0.60
probe:             OK — server answered as `openjev-stub-1.0.0`
```

Stdlib-only, deterministic, keyless, and **it does not judge correctly** — its
probabilities come from a lexical overlap, not a model. It exists so the wiring, the
question shapes, and every branch of your gate are testable with no key, no network
and no bill. See [`examples/jev-tandem/README.md`](../examples/jev-tandem/README.md).

### A real server

```sh
LORE_SYSTEMONE_PROVIDER=von     lore intent status --probe   # keyless, endpoint + model from the preset
LORE_SYSTEMONE_PROVIDER=openjev lore intent status --probe   # key optional
LORE_SYSTEMONE_API_KEY=sk-…     lore intent status --probe   # the hosted one

# anything else on the same endpoint
LORE_SYSTEMONE_ENDPOINT=http://10.0.0.7:9000 LORE_SYSTEMONE_MODEL=some-model-1.0 \
  lore intent status --probe
```

**`--probe` first, always.** It makes one real request and reports the model the
server answered as — the only check a unit test cannot do for you, and the one that
separates "my config is wrong" from "my server is wrong". The pure protocol
functions (`build_request` / `parse_response`) are unit-tested with no key and no
network; `tests/systemone_server.rs` covers the socket. Neither can tell you whether
the thing you just started is listening.

---

## Where loregraph uses it today

**Intent routing** ([`src/intent.rs`](../src/intent.rs)) — classifying a recall query
so it is ranked the way it was asked. Three tiers, each gated on confidence, each
falling through to the next:

1. `Tier::SystemOne` — a typed `choice` over the seven intents. Needs a provider; off
   by default.
2. `Tier::Onboard` — a small classifier trained on *your* labelled queries. Pure
   Rust, no model download, air-gappable (`lore intent label` / `lore intent train`).
3. `Tier::Heuristic` — cue phrases. Always available, never wrong in a way the other
   two are not.

`lore ask --json` reports `routed_by` (`systemone` / `onboard` / `heuristic` /
`explicit`), so a ranking that looks surprising can be traced to the classifier that
caused it. Routing itself is **off by default** (`LORE_INTENT_ROUTING=1`): a ranking
change ships on a published recall@k, not on plausibility.

The question set is built from `Intent::ALL` and `Intent::describe`, so adding an
intent updates the model's options and the CLI's help from one place and they cannot
drift.

**Planned, same seam:** evidence re-ranking (a `score` per candidate) and a decision
gate on ingest (a `noul` replacing cue-phrase extraction). Both are already the right
shape; neither ships until a measured recall number says it should.

---

## Reproducibility, cost and privacy

**Stamp `Verdict::model` on anything you persist.** `jev-latest` is a moving alias.
If a stored judgment has to be re-derivable — an ingest-time decision gate writing
into the graph, say — pin `LORE_SYSTEMONE_MODEL=jev-1.13.0` and record it, so the
judgment can be invalidated when the model moves rather than silently drifting.

**Cost shape.** `usage.input_tokens` covers the state plus the questions; output
tokens are reported but not metered by the hosted provider. Measured, a judgment runs
~300 tokens and is **flat in the amount of evidence you send** — ~250 of those tokens
are the question definitions, which are identical on every request. So the lever is
*trimming the question set*, not trimming the evidence, and `k` is a frontier-model
cost rather than a judge cost. Full numbers and the rest of the cost model:
[`docs/EFFICIENCY.md`](./EFFICIENCY.md).

**What crosses the wire.** Whatever you put in `state`. For intent routing that is
the query string; for re-ranking it is recalled snippets — which come from your
transcripts. Ingest redacts secrets before anything is persisted, so what a judge
sees is already redacted, but *redacted is not the same as public*. If that matters,
self-host: `openjev` and `von` need no key and run on loopback, which is the whole
reason the key stopped being the on-switch.

---

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `disabled (built without --features systemone)` | the binary has no HTTP client | `cargo build --features systemone` |
| `not configured` | none of provider / endpoint / key is set | set one |
| `provider 'jev' needs a key` | hosted provider selected, no credential | `LORE_SYSTEMONE_API_KEY=…`, or name a self-hosted provider |
| `provider 'x' has no preset model id` | a custom server, no model given | `LORE_SYSTEMONE_MODEL=…` — we will not guess |
| probe times out against `localhost` | a proxy from the environment, or a server that is not up | loopback already bypasses the proxy; check the server, then `--latency-ms` against the stub to confirm the 2s timeout is what you are hitting |
| probe returns 401 | key wrong, or sent to a keyless server that rejects tokens | unset the key for a keyless server; a header is only sent when a key is set |
| `server answered but returned no answer for the probe question` | the server does not implement `noul` | it is wire-compatible but not feature-complete; use a `choice` call site, or another server |
| judgments always discarded | confidence under the threshold | check `lore ask --json`'s `routed_by`; for a `noul`, remember it needs `p ≤ 0.2` or `p ≥ 0.8` |
| answers look random | you are pointed at the stub | it is a stub — point at a real server |

---

## See also

* [`docs/TANDEM.md`](./TANDEM.md) — running this alongside OpenAI and Anthropic, and
  retrieving your Claude Code and Codex sessions efficiently.
* [`docs/EFFICIENCY.md`](./EFFICIENCY.md) — the measured token/API cost model, including
  the tier-order gotcha (the paid tier runs *first*) and why retrying a judgment
  inverts the design.
* [`examples/jev-tandem/`](../examples/jev-tandem/) — the runnable version of all of it.
* [`docs/CONFIG.md`](./CONFIG.md) — every `LORE_*` variable and cargo feature.
* [`src/systemone.rs`](../src/systemone.rs) — the contract, with the protocol logic in
  two pure functions that are tested without a key or a network.
