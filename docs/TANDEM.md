# Running loregraph in tandem with Jev, OpenAI and Anthropic

Your agent sessions already contain the answers. Claude Code and Codex write every
turn to disk; the decisions, the rationales and the rejected alternatives are all in
there. What is missing is a way to get them back without either re-reading everything
or asking a frontier model to remember something it was never told.

This guide wires three models together so that each does the job it is actually
shaped for, and shows you how to keep your Claude Code and Codex sessions flowing in
without thinking about it.

| | Job | Latency | Cost | What happens when it fails |
|---|---|---|---|---|
| **loregraph** | recall what you already decided, with `session_id` + `commit` | ~15ms | local, 0 tokens | degrades to a lexical scan |
| **A System-1 model** (Jev / openjev / von) | answer typed questions about that recall | ~100ms | ~400 input tokens | discarded; the local default runs |
| **A frontier model** (Anthropic / OpenAI) | write the answer, grounded in the brief | seconds | the expensive one | it is the only thing that can't be skipped — so don't call it unless you need it |

Everything below is runnable: [`examples/jev-tandem/`](../examples/jev-tandem/) has a
stub System-1 server, the orchestrator, and a `run.sh` that builds the lot from a
throwaway repo in one command, with no keys.

> **Watching the bill?** [`docs/EFFICIENCY.md`](./EFFICIENCY.md) is the measured cost
> model for all of this — what each layer costs, the six levers in payoff order, and
> the failure modes that spend money without producing an error message.

---

## 1. Get your sessions into the graph

```sh
# everything this machine can find, into one graph, in one run
lore index --source all --repo . --data-dir .lore
```

`--source` takes a connector id — `claude_code`, `codex`, `aider` — or `all`, and is
repeatable. Each connector is **read-only over your own files**, parses leniently (an
unrecognized record becomes an `Unknown` turn, never a hard error), and redacts
secrets *before* anything is persisted.

| Connector | Reads | Notes |
|---|---|---|
| `claude_code` | `~/.claude/projects/**/*.jsonl` | the transcript Claude Code writes per session |
| `codex` | `~/.codex/sessions/YYYY/MM/DD/rollout-<ISO>-<UUID>.jsonl` | an undocumented format with three incompatible eras; every field is probed in several spellings |
| `aider` | `.aider.chat.history.md` in the CWD (and `LORE_AIDER_DIR`) | |

Check what each one can see before you wonder why a session is missing:

```console
$ lore doctor
connector `claude_code`: discovered 72 transcript file(s)
  /home/me/.claude/projects/-home-me-src-app/2ca8eb19-….jsonl
connector `codex`: discovered 0 transcript file(s)
  (none found — is the agent installed, and have you run a session?)
connector `aider`: discovered 0 transcript file(s)
```

**Indexing is idempotent and incremental.** Node ids are content-addressed, so a
second run over unchanged transcripts reads no records and writes no rows; a
transcript that *grew* is read from where the last run stopped. That is what makes it
safe to put on a hook and forget.

A session is anchored to a repo by the `cwd` its transcript records, and to the
commit that was HEAD when the session ran — so every value node cites both. A session
in a *subdirectory* of a repo is anchored to the repo it lives under, not only an
exact path match.

### Keep it fresh without remembering to

```sh
# Claude Code SessionEnd hook + a git post-commit hook
lore install-hooks --repo . --git --print     # --print shows exactly what it would write
lore install-hooks --repo . --git
```

`SessionEnd` is the right trigger for the chat axis — the transcript is complete
exactly then — and `post-commit` covers the other half, because the code graph moves
when HEAD does. The hook is merged into `.claude/settings.local.json` (the gitignored
one) by default; `--scope project` shares it with your team, `--scope user` applies it
to every project. It never clobbers what is already there.

**Codex has no equivalent session hook**, so use the poller instead — which is also
what you want if several agents run at once:

```sh
lore watch --repo . --source all --data-dir .lore &   # one writer, tails transcripts, drains notes
lore mcp --read-only --data-dir .lore                 # any number of agents on one graph
```

A read-only agent's `memory.note` is not lost: it is fsynced to an append-only inbox
that the next writer folds in. The agent recalls its own note immediately; everyone
else sees it after that drain.

---

## 2. Give your agent the graph — the efficient way

There are two ways in, and the difference between them is the whole cost story.

### The brief, with a cursor (cheap on the second call)

```console
$ lore context --repo . --focus "retry budget" --budget 900 --data-dir .lore
# loregraph context — /home/me/src/app
_repo at commit 9967ec0c_
_cursor `lore1:71adefc6:1757000000000` · memory as of 2026-09-20 09:12 UTC_

## Decisions of record
- Let's use redb for the durable store instead of sled — … · session 38168410 · commit ec584aa3…
…
```

**Keep the `cursor` and pass it back as `--since`.** The next call returns only what
changed — usually nothing, which comes back as `up_to_date: true` and a one-line
brief. Note the cursor and the `memory as of` stamp come back **unchanged**: both are
the scope's watermark, and nothing moved it, which is precisely the signal that a
cached brief built from the earlier pack is still valid.

```console
$ lore context --repo . --since 'lore1:71adefc6:1757000000000' --data-dir .lore
# loregraph context — /home/me/src/app
_repo at commit 9967ec0c_
_cursor `lore1:71adefc6:1757000000000` · memory as of 2026-09-20 09:12 UTC_
_delta: only what changed since your last cursor_

Nothing new since your cursor — your context is current.
```

That is the difference between resuming a session for a couple of dozen tokens and
re-reading everything you already had. In
[`tandem.py`](../examples/jev-tandem/tandem.py) the cursor is persisted to
`<data-dir>/tandem-cursor.json`, which is why the second run in the worked example
reports `brief 0 tokens (delta)`.

A cursor that is corrupt, or issued for another scope, returns a **full** brief with
`reset: true` and a `reset_reason`. It is never an error.

`--format md` is paste-ready for a system prompt, `CLAUDE.md` or `AGENTS.md`;
`--format json` gives you `sections` (`decisions` / `notes` / `focus` / `sessions` /
`files`) with provenance on every item, plus `dropped` — per-section counts of what
the budget could not fit. A non-zero `dropped` means "raise the budget or ask
something narrower", never that the brief quietly ended early.

### MCP, so the agent recalls for itself

Six tools over stdio JSON-RPC — five reads and **one append-only write**. Nothing
over MCP can delete or overwrite.

| Tool | What it answers |
|---|---|
| `memory.context` | **start here** — the continuity brief for a repo, with the same cursor |
| `memory.search` | free-text recall → ranked evidence + provenance |
| `memory.recall_decision` | prior decisions about a topic, with rationale and the session/commit |
| `memory.related` | the graph neighborhood around a file, symbol or topic |
| `memory.timeline` | recent nodes, newest first |
| `memory.note` | append a decision or note (secret-redacted before persist) |

**Claude Code:**

```sh
claude mcp add loregraph -- lore mcp --data-dir .lore
```

or commit it for the team in the project's `.mcp.json`:

```jsonc
{ "mcpServers": { "loregraph": { "command": "lore",
                                 "args": ["mcp", "--data-dir", ".lore"] } } }
```

**Codex** reads its MCP servers from `~/.codex/config.toml` (check `codex mcp --help`
for your version — the CLI has moved this more than once):

```toml
[mcp_servers.loregraph]
command = "lore"
args = ["mcp", "--data-dir", ".lore"]
```

Add `--read-only` to the args when several agents share one graph.

Then the agent calls `memory.recall_decision` instead of re-asking the model, and the
answer arrives with a `session_id` and a `commit` attached rather than as a
confident-sounding reconstruction.

### Which one to use

Use **both**, for different moments. The brief is what you want at the *start* of a
session — one pack, budgeted, delta-aware, pasted into the system prompt or
`AGENTS.md`. MCP is what you want *during* it, when the agent hits a question the
brief did not anticipate. Paying for the whole brief on every turn is the mistake;
so is making the agent search from cold for something the brief would have handed it
for free.

---

## 3. Put a judge in front of the expensive model

Now the part that makes this a tandem rather than a pipeline.

Once the graph has recalled something, *something has to decide what to do with it* —
is this the kind of question the recall was even ranked for? Does the evidence
actually answer it? Is a frontier model needed, or is the answer already sitting
there to be quoted? Those are three typed questions, and a System-1 model answers
them in one or two requests in ~100ms. See [`docs/JEV.md`](./JEV.md) for the protocol
and the providers.

```sh
python3 examples/jev-tandem/openjev_stub.py --port 8080 &   # or a real openjev / von / Jev
export LORE_SYSTEMONE_ENDPOINT=http://127.0.0.1:8080
export LORE_SYSTEMONE_MODEL=openjev-stub-1.0.0

python3 examples/jev-tandem/tandem.py "what did we decide about the storage engine" \
  --data-dir .lore --repo .
```

```
1. loregraph  5 hit(s), brief 138 tokens (full), 18.2ms, 0 frontier tokens

2. System-1 judgment  openjev-stub-1.0.0 via http://127.0.0.1:8080/v1/systemone (5.7ms, 377 input tokens)
   intent           decision                                       conf 0.97  used
   sufficiency      2.11 (partially answered - some of it is here, some is missing) conf 0.83  used
   needs_synthesis  p=0.05                                         conf 0.90  used

3. route  intent=decision  answer from the graph
   synthesis p=0.05, sufficiency 2.11/3

4. answer
   [from the graph, 0 frontier tokens]
     [Decision] Let's use redb for the durable store instead of sled — … (session demo-claude-code, commit 486c48ea)
```

Four rules make this safe to put in front of a model:

**Escalate unless the judge is confident you don't need to.** Every missing or
discarded judgment falls to the escalating side. A needless frontier call costs
money; a skipped one costs a wrong answer. Those are not the same mistake, so the
gate is not symmetric.

**Gate on confidence, and treat "no answer" and "an answer I don't trust"
identically.** Both mean *run the local path*. In Rust that is
`Verdict::get_confident(id, threshold)`; in the example it is one `if` in the loop
that fills `judgment["used"]`.

**Strip provenance from what the judge sees.** `session …, commit …` in the judged
state biases a classifier toward answering `provenance` for every question, because
the words are right there. Provenance is citation material for the frontier model,
not judgment material. The example keeps two renderings of the same hits for exactly
this reason.

**Group questions by subject.** Routing judges the developer's *question*;
sufficiency and synthesis judge *what was recalled for it*. Batching all three over
one state is the tempting shortcut and it quietly corrupts the routing answer.

Both failure modes are worth running once so you have seen them:

```sh
python3 examples/jev-tandem/openjev_stub.py --flat   # every answer under the threshold
# ...then kill the stub entirely and ask again
```

```
2. System-1 judgment  not used - provider call failed: Connection refused
   every gate below therefore took its local default

3. route  intent=exploratory  escalate to a frontier model
   no trusted judgment - conservative default
```

Still answered.

---

## 4. Ground the frontier call

When the gate does say to escalate, the frontier model gets the brief — so it cites
your sessions instead of reconstructing them.

```python
SYSTEM_PREAMBLE = (
    "You are answering a developer's question about their own project. The context below "
    "is recalled from loregraph, a memory graph built from their past agent sessions and "
    "their repository; every item carries the session and the commit it came from.\n\n"
    "Rules: answer from this context. Cite the session id or commit for each claim you "
    "take from it. If the context does not settle the question, say exactly what is "
    "missing rather than filling the gap from general knowledge."
)
```

**Anthropic** — the stable brief goes in `system` behind a cache breakpoint, the
volatile question goes in `messages`:

```python
import anthropic

client = anthropic.Anthropic()          # resolves ANTHROPIC_API_KEY, or an `ant auth login` profile
response = client.messages.create(
    model="claude-opus-5",
    max_tokens=1500,
    system=[
        {"type": "text", "text": SYSTEM_PREAMBLE},
        {"type": "text", "text": brief, "cache_control": {"type": "ephemeral"}},
    ],
    messages=[{"role": "user", "content": query}],
)
text = "".join(b.text for b in response.content if b.type == "text")
```

Ordering matters: a cache is a **prefix** match, so anything volatile after the
breakpoint invalidates everything behind it. Put the frozen preamble and the brief
first, the question last. And check `response.usage.cache_read_input_tokens` rather
than assuming — the minimum cacheable prefix is model-dependent (512–4096 tokens), so
a small brief simply will not cache, and a brief that changes on every call never
will either.

**OpenAI** — `chat/completions`, so the same call also reaches OpenRouter, vLLM or
anything else OpenAI-compatible:

```python
from openai import OpenAI

client = OpenAI(base_url=os.environ.get("OPENAI_BASE_URL") or None)
response = client.chat.completions.create(
    model="gpt-4o",
    max_completion_tokens=1500,
    messages=[
        {"role": "system", "content": f"{SYSTEM_PREAMBLE}\n\n{brief}"},
        {"role": "user", "content": query},
    ],
)
```

`tandem.py --provider both` calls them side by side, which is a cheap way to see
whether a disagreement is the models or your grounding.

The brief is a cache-safe prefix: the pack is a pure function of the store, so it is
byte-identical until your memory actually moves. Cache `pack["markdown"]` as-is. (On
an older `lore` the header carried a wall-clock timestamp and had to be
stripped first — [`docs/EFFICIENCY.md`](./EFFICIENCY.md) has the details and a check.)
The gotcha that remains: a brief under the minimum cacheable prefix — 512–4096 tokens,
model-dependent — never caches at all, silently, so read
`usage.cache_read_input_tokens` rather than assuming.

---

## 5. The other frontier seam: BYO-LLM on ingest

Separate from all of the above, loregraph can use **your** OpenAI or Anthropic key at
*ingest* time to distil a turn into `{decision, rationale, rejected}` — a richer
extractor than the cue-phrase default. It is the `byo-llm` feature, off by default
because it needs network and a key:

| Variable | Meaning |
|---|---|
| `LORE_LLM_ENDPOINT` | full chat-completions URL — OpenAI-compatible `/v1/chat/completions`, or Anthropic `/v1/messages` |
| `LORE_LLM_API_KEY` | your key. Environment only; never logged or persisted |
| `LORE_LLM_MODEL` | the model id |
| `LORE_LLM_PROVIDER` | `openai` \| `anthropic` — forces the dialect when the endpoint host doesn't say |

All three of endpoint / key / model must be non-empty or the extractor stays off, and
any failure falls back to the deterministic extractor. Note the trade: this runs once
per candidate turn *at ingest*, so it is the one place where a frontier model is
cheap in aggregate — you pay once and every later recall is free. The System-1 gate
is the opposite trade: pennies per query, forever. They compose; neither replaces the
other.

---

## Putting it together

A setup that stays out of your way:

```sh
# once
cargo build --features "mcp systemone" --bin lore     # or use a release binary, which has both
lore index --source all --repo . --data-dir .lore
lore install-hooks --repo . --git                     # Claude Code SessionEnd + git post-commit
claude mcp add loregraph -- lore mcp --data-dir .lore

# ~/.codex/config.toml
# [mcp_servers.loregraph]
# command = "lore"
# args = ["mcp", "--data-dir", ".lore"]

# per shell, when you want the judge
export LORE_SYSTEMONE_PROVIDER=von        # or openjev, or LORE_SYSTEMONE_API_KEY=… for hosted
lore intent status --probe                # prove it is reachable before you rely on it
```

From there: Claude Code and Codex sessions land in the graph on their own, both
agents can recall from it over MCP, `lore context --since` keeps resumption nearly
free, and the judge decides when a question is worth a frontier model — while
degrading to exactly the behaviour you had before you added it.

---

## See also

* [`docs/EFFICIENCY.md`](./EFFICIENCY.md) — the measured cost model for everything
  above, and how not to burn tokens on it.
* [`docs/JEV.md`](./JEV.md) — the System-1 seam in full: protocol, primitives,
  providers, the degradation contract, troubleshooting.
* [`examples/jev-tandem/`](../examples/jev-tandem/) — stub server, orchestrator, and a
  one-command walk-through.
* [`docs/API.md`](./API.md) — the `:7700` HTTP routes and the six MCP tools, with
  example calls and responses.
* [`docs/CONFIG.md`](./CONFIG.md) — every CLI flag, `LORE_*` variable and cargo feature.
