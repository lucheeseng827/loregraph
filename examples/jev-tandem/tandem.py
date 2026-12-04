#!/usr/bin/env python3
"""Three models, three jobs: loregraph recalls, a System-1 model routes, a frontier model writes.

The point of this script is the *division of labour*, not the glue:

  1. **loregraph** (local, no network, no tokens) answers "what do we already know
     about this?" — ranked evidence with `session_id` + `commit` provenance, plus a
     continuity brief budgeted to a token count.
  2. **A System-1 model** (Jev hosted, openjev/von self-hosted, or the stub in this
     directory) answers three *typed* questions about what came back, in one
     request, in ~100ms: which kind of question is this, does the evidence actually
     answer it, and does answering need a frontier model at all. Typed answers with
     calibrated probabilities — not prose that has to be parsed.
  3. **A frontier model** (Anthropic or OpenAI) is called *only when step 2 says it
     is needed*, and when it is called it gets the graph's brief as grounding
     instead of guessing.

The judgment gate is the part worth stealing. Without it, every question costs a
frontier call; with it, the questions the graph already answers cost ~200 System-1
tokens and no frontier call at all. **Every judgment degrades**: if the server is
down, slow, or answers under the confidence threshold, the local path runs and the
answer is the same shape — a judgment is an improvement over a local default, never
a prerequisite for it.

    # everything local, nothing to pay for, no keys
    python3 openjev_stub.py --port 8080 &
    export LORE_SYSTEMONE_ENDPOINT=http://127.0.0.1:8080
    python3 tandem.py "what did we decide about the storage engine" --data-dir /tmp/lore-demo

    # same run, but let a frontier model write the answer when the gate says to
    export ANTHROPIC_API_KEY=...          # or OPENAI_API_KEY
    python3 tandem.py "..." --data-dir /tmp/lore-demo --provider anthropic

Reads the same `LORE_SYSTEMONE_*` variables `lore` itself reads, so pointing this
script and the binary at one server is one export.
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import shutil
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

# --------------------------------------------------------------------------------------
# 1. loregraph — the local half. No network, no tokens, full provenance.
# --------------------------------------------------------------------------------------


class LoreGraph:
    """Thin wrapper over the `lore` CLI's JSON output.

    The CLI rather than the HTTP API on purpose: it needs no server running, and
    `--json` / `--format json` are the same payloads `lore serve` and the MCP tools
    return, so nothing here is a private shape.
    """

    def __init__(self, binary: str, data_dir: str, repo: str) -> None:
        self.binary = binary
        self.data_dir = data_dir
        self.repo = repo

    # A recall over a large graph is fast (tens of ms), so a bounded wait costs nothing and
    # stops a wedged `lore` - a held store lock, a stuck daemon handshake - from hanging the
    # caller forever. Generous rather than tight: this is a ceiling on pathology, not a
    # latency budget.
    TIMEOUT_S = 60

    def _run(self, args: list[str]) -> str:
        cmd = [self.binary, *args, "--data-dir", self.data_dir]
        try:
            proc = subprocess.run(cmd, capture_output=True, text=True, timeout=self.TIMEOUT_S)
        except subprocess.TimeoutExpired:
            raise RuntimeError(
                f"`{' '.join(cmd)}` did not finish within {self.TIMEOUT_S}s - is another "
                f"process holding the data dir?"
            ) from None
        if proc.returncode != 0:
            raise RuntimeError(f"`{' '.join(cmd)}` failed:\n{proc.stderr.strip()}")
        return proc.stdout

    def ask(self, query: str, k: int) -> dict:
        """Ranked evidence for a query — the headless twin of MCP `memory.search`."""
        return json.loads(self._run(["ask", query, "--json", "--k", str(k)]))

    def context(self, focus: str, budget: int, since: str | None) -> dict:
        """The continuity brief, delta-aware.

        `since` is the whole efficiency story: pass back the cursor from last time
        and you get only what changed — usually nothing, which returns
        `up_to_date: true` and a one-line brief for a couple of dozen tokens
        instead of re-reading the whole pack.
        """
        args = ["context", "--repo", self.repo, "--focus", focus,
                "--budget", str(budget), "--format", "json"]
        if since:
            args += ["--since", since]
        return json.loads(self._run(args))


# --------------------------------------------------------------------------------------
# 2. The System-1 seam — typed questions, calibrated answers, one request.
# --------------------------------------------------------------------------------------

# loregraph's own intent taxonomy, verbatim from `src/intent.rs`. Reused rather than
# reinvented so this script routes the same way `lore ask` does.
INTENTS = {
    "decision": "The user wants a past decision and its rationale: what was chosen, why, and what was rejected.",
    "implementation": "The user wants to know how something is built or where it lives in the code.",
    "provenance": "The user wants the origin of a change: who made it, when, in which commit or session.",
    "timeline": "The user wants what happened recently, ordered newest first; recency matters more than topical fit.",
    "continuity": "The user is resuming work and wants the current state of a thing: what is settled, what is still open.",
    "code_lookup": "The user is naming a specific code atom - a function, type, file or module - and wants that exact thing.",
    "exploratory": "None of the above, or too vague to tell: a broad topical question with no clear shape.",
}

SUFFICIENCY_LEVELS = [
    "nothing here is about the question",
    "the topic is mentioned but the question is not answered",
    "partially answered - some of it is here, some is missing",
    "fully answered, with the reasoning that produced it",
]

PRESETS = {
    # provider -> (endpoint, default model, key required)
    "jev": ("https://api.typesafe.ai/v1/systemone", "jev-latest", True),
    "openjev": ("http://127.0.0.1:8080/v1/systemone", "openjev-latest", False),
    "von": ("http://127.0.0.1:8000/v1/systemone", "von-1.0.0", False),
}

SYSTEMONE_PATH = "/v1/systemone"


class NotConfigured(Exception):
    """No System-1 provider is configured — the ordinary default, not an error."""


class SystemOne:
    """A client for any server on `POST /v1/systemone`.

    Mirrors `src/systemone.rs` — same variables, same activation rule, same
    normalization — so this script and the binary cannot disagree about where the
    server is.
    """

    def __init__(self, endpoint: str, model: str, api_key: str | None, timeout_ms: int) -> None:
        self.endpoint = endpoint
        self.model = model
        self.api_key = api_key
        self.timeout = timeout_ms / 1000.0

    @classmethod
    def from_env(cls) -> "SystemOne":
        """Resolve from the environment. Raises `NotConfigured` when nothing is set.

        The activation rule: setting *any* of provider / endpoint / key turns the
        seam on; setting none leaves it off. (Not "the key is the switch" — a local
        `von` needs no key, and keying activation to a credential would make every
        self-hosted server unreachable.)
        """
        provider = os.environ.get("LORE_SYSTEMONE_PROVIDER", "").strip()
        endpoint = os.environ.get("LORE_SYSTEMONE_ENDPOINT", "").strip()
        api_key = (os.environ.get("LORE_SYSTEMONE_API_KEY")
                   or os.environ.get("TYPESAFE_API_KEY") or "").strip() or None

        if not provider and not endpoint and not api_key:
            raise NotConfigured(
                "no System-1 provider configured - set LORE_SYSTEMONE_ENDPOINT for a "
                "self-hosted server (the stub in this directory, openjev, von, ...), "
                "or LORE_SYSTEMONE_API_KEY for the hosted one"
            )

        # A bare key can only mean the hosted service; it is the one provider a
        # credential alone identifies.
        preset = PRESETS.get(provider or ("jev" if not endpoint else ""))
        if endpoint:
            endpoint = normalize_endpoint(endpoint)
        elif preset:
            endpoint = preset[0]
        else:
            raise NotConfigured(
                f"provider `{provider}` has no preset endpoint - set LORE_SYSTEMONE_ENDPOINT"
            )

        model = os.environ.get("LORE_SYSTEMONE_MODEL", "").strip()
        if not model:
            if not preset:
                raise NotConfigured(
                    f"provider `{provider or 'custom'}` has no preset model id - set "
                    "LORE_SYSTEMONE_MODEL (or name a known provider with "
                    "LORE_SYSTEMONE_PROVIDER=openjev|von|jev to use its default)"
                )
            model = preset[1]

        if preset and preset[2] and not api_key:
            raise NotConfigured(f"provider `{provider}` needs a key - set LORE_SYSTEMONE_API_KEY")

        timeout_ms = int(os.environ.get("LORE_SYSTEMONE_TIMEOUT_MS", "2000") or 2000)
        return cls(endpoint, model, api_key, timeout_ms)

    def ask(self, state, questions: dict[str, dict]) -> dict:
        """One request, N questions about one state. Returns `{id: answer}`.

        Batching is the cost-efficient shape: the state is charged once and each
        question is answered against it. Three separate requests would pay for the
        state three times and cost three round-trips.
        """
        body = json.dumps({"state": state, "model": self.model, "questions": questions}).encode()
        headers = {"Content-Type": "application/json"}
        if self.api_key:
            # Only when there is something to send: a self-hosted server started
            # without a key may reject a bearer token it cannot validate.
            headers["Authorization"] = f"Bearer {self.api_key}"

        req = urllib.request.Request(self.endpoint, data=body, headers=headers)
        # A loopback or private-network endpoint must bypass any HTTP(S)_PROXY from
        # the environment - `localhost` is not implicitly proxy-exempt, and in a
        # proxied shell the request would otherwise never reach a local server.
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({})) \
            if is_local_endpoint(self.endpoint) else urllib.request.build_opener()
        with opener.open(req, timeout=self.timeout) as resp:
            payload = json.load(resp)

        # `isinstance(payload, dict)` first: a proxy that answers 200 with a JSON list (or a
        # bare string) would otherwise make `.get` raise an AttributeError, which is a crash
        # rather than the fallback this seam promises.
        if not isinstance(payload, dict) or not isinstance(payload.get("answers"), dict):
            # No `answers` object at all is a protocol or auth failure - not a
            # low-confidence judgment.
            raise RuntimeError("no `answers` object in the System-1 response")

        # The values have to be objects too. `confidence_of` reaches for `.get`, so a `null`,
        # a list or a bare string in there would raise `AttributeError` - which the caller's
        # except tuple does not catch, and could not sensibly catch without swallowing real
        # bugs. Dropped rather than raised, which is the protocol's own leniency (docs/JEV.md):
        # an individual unparseable answer is skipped, the batch is not failed. Raising here
        # would throw away the *good* answers alongside the bad one, and the gate already
        # treats a missing answer and an untrusted one identically - both take the local path.
        answers = payload["answers"]
        usable = {qid: a for qid, a in answers.items() if isinstance(a, dict)}
        if len(usable) != len(answers):
            dropped = sorted(set(answers) - set(usable))
            print(
                f"note: System-1 returned {len(dropped)} malformed answer(s) "
                f"({', '.join(dropped)}); those gates take their local default",
                file=sys.stderr,
            )
        payload["answers"] = usable
        return payload


def normalize_endpoint(raw: str) -> str:
    """Append the protocol path to a bare base URL, so `http://localhost:8080` works."""
    trimmed = raw.strip().rstrip("/")
    return trimmed if trimmed.endswith("/systemone") else f"{trimmed}{SYSTEMONE_PATH}"


def is_local_endpoint(endpoint: str) -> bool:
    host = endpoint.split("://")[-1].split("/")[0].rsplit("@", 1)[-1]
    host = host.split("]")[0].lstrip("[") if host.startswith("[") else host.split(":")[0]
    host = host.lower()
    if host in ("localhost", "::1") or host.endswith(".localhost"):
        return True
    parts = host.split(".")
    if len(parts) == 4 and all(p.isdigit() and int(p) < 256 for p in parts):
        a, b = int(parts[0]), int(parts[1])
        return a == 127 or a == 10 or (a, b) == (192, 168) or (a, b) == (169, 254) or (a == 172 and 16 <= b <= 31)
    return False


def confidence_of(answer: dict) -> float:
    """How peaked the answer is — the number to gate on.

    A `noul` carries no separate confidence on the reference protocol (its single
    probability *is* the answer), so one is derived from how far it sits from
    maximal uncertainty. A server that does report one knows its own calibration
    and wins over the derived stand-in.
    """
    if answer.get("type") == "noul" and "confidence" not in answer:
        return abs(float(answer.get("noul", 0.5)) - 0.5) * 2.0
    return float(answer.get("confidence", 0.0))


# --------------------------------------------------------------------------------------
# 3. The frontier half — called only when the gate says it is needed.
# --------------------------------------------------------------------------------------

SYSTEM_PREAMBLE = (
    "You are answering a developer's question about their own project. The context below "
    "is recalled from loregraph, a memory graph built from their past agent sessions and "
    "their repository; every item carries the session and the commit it came from.\n\n"
    "Rules: answer from this context. Cite the session id or commit for each claim you "
    "take from it. If the context does not settle the question, say exactly what is "
    "missing rather than filling the gap from general knowledge."
)


def call_anthropic(brief: str, query: str, model: str, max_tokens: int) -> tuple[str, dict]:
    try:
        import anthropic
    except ImportError:
        raise RuntimeError("pip install anthropic")

    client = anthropic.Anthropic()
    response = client.messages.create(
        model=model,
        max_tokens=max_tokens,
        # The brief goes in `system` with a cache breakpoint, and the volatile
        # question goes in `messages`, so a second question against the same brief
        # re-reads the cached prefix instead of re-sending it. Note the minimum
        # cacheable prefix is model-dependent (512-4096 tokens) - a small demo brief
        # is under it and simply will not cache. Check
        # `usage.cache_read_input_tokens` rather than assuming.
        system=[
            {"type": "text", "text": SYSTEM_PREAMBLE},
            {"type": "text", "text": brief, "cache_control": {"type": "ephemeral"}},
        ],
        messages=[{"role": "user", "content": query}],
    )
    text = "".join(b.text for b in response.content if b.type == "text")
    usage = {
        "input_tokens": response.usage.input_tokens,
        "output_tokens": response.usage.output_tokens,
        "cache_read_input_tokens": getattr(response.usage, "cache_read_input_tokens", 0),
    }
    return text, usage


def call_openai(brief: str, query: str, model: str, max_tokens: int) -> tuple[str, dict]:
    try:
        from openai import OpenAI
    except ImportError:
        raise RuntimeError("pip install openai")

    # chat/completions rather than a provider-specific surface, so the same call
    # reaches OpenAI, OpenRouter, vLLM or anything else OpenAI-compatible - the same
    # posture `LORE_LLM_ENDPOINT` takes for loregraph's own BYO-LLM extractor.
    client = OpenAI(base_url=os.environ.get("OPENAI_BASE_URL") or None)
    response = client.chat.completions.create(
        model=model,
        max_completion_tokens=max_tokens,
        messages=[
            {"role": "system", "content": f"{SYSTEM_PREAMBLE}\n\n{brief}"},
            {"role": "user", "content": query},
        ],
    )
    usage = {
        "input_tokens": response.usage.prompt_tokens,
        "output_tokens": response.usage.completion_tokens,
    }
    return response.choices[0].message.content or "", usage


# --------------------------------------------------------------------------------------
# The run
# --------------------------------------------------------------------------------------


def build_batches(query: str, evidence_lines: list[str]) -> list[tuple[object, dict]]:
    """The judgment plan: `[(state, questions), ...]`, one entry per *subject*.

    Two rules decide how these are grouped, and they pull in opposite directions:

      * **The state is only the subject under judgment** - never the question being
        asked about it. Questions live on the output side.
      * **Questions about one subject belong in one request**, because the state is
        charged once per request and each question is answered against it. Three
        requests for three questions about the same text pays for that text three
        times and costs three round-trips.

    So: routing judges *the developer's question*, while sufficiency and synthesis
    judge *what was recalled for it*. Different subjects, therefore two requests -
    and the two questions that share a subject ride together in the second.

    Putting all three in one request (state = question + evidence) is the tempting
    shortcut, and it quietly corrupts the routing answer: a classifier asked "which
    kind of answer do they want?" over a state stuffed with recalled evidence is
    reading the evidence as part of the question.
    """
    routing = (
        query,
        {
            # Same taxonomy `lore ask` routes on, so a disagreement here is visible
            # rather than silent.
            "intent": {
                "type": "choice",
                "instructions": (
                    "The state is a developer's question to a memory system holding their "
                    "past chat sessions and their repository. Which kind of answer are they "
                    "asking for?"
                ),
                "criteria": dict(INTENTS),
            }
        },
    )

    grading = (
        {"recalled_evidence": evidence_lines},
        {
            # Does the recalled evidence actually answer it? The gate that decides
            # whether a frontier call is worth making.
            "sufficiency": {
                "type": "score",
                "instructions": (
                    f"How completely does this recalled evidence answer the question "
                    f"\u201c{query}\u201d, including the reasoning behind any decision it "
                    f"reports?"
                ),
                "criteria": list(SUFFICIENCY_LEVELS),
            },
            # Is this a question a frontier model should write, or one the graph can
            # answer by quoting what it already holds?
            "needs_synthesis": {
                "type": "noul",
                "instructions": (
                    f"Answering \u201c{query}\u201d from this evidence: does it require "
                    f"synthesis - reasoning across several items, weighing trade-offs, or "
                    f"writing new prose?"
                ),
                "criteria": {
                    "true": "the answer must combine or reason over several items, or produce "
                            "new explanation that is not already written down",
                    "false": "the answer is already stated in one recalled item and can simply "
                             "be quoted with its provenance",
                },
            },
        },
    )
    return [routing, grading]


def main() -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument("query", help="what to ask your own memory")
    ap.add_argument("--lore-bin", default=os.environ.get("LORE_BIN", "lore"))
    ap.add_argument("--data-dir", default=os.environ.get("LORE_DATA_DIR", ".lore"))
    ap.add_argument("--repo", default=".", help="repo scope for the continuity brief")
    ap.add_argument("--k", type=int, default=6, help="evidence items to recall")
    ap.add_argument("--budget", type=int, default=900, help="token budget for the brief")
    ap.add_argument("--state-file", default=None,
                    help="where the context cursor is kept between runs (default <data-dir>/tandem-cursor.json). "
                         "This is what makes the second run cost a couple of dozen tokens.")
    ap.add_argument("--threshold", type=float,
                    default=float(os.environ.get("LORE_SYSTEMONE_THRESHOLD", "0.6")),
                    help="minimum confidence for a judgment to be used")
    ap.add_argument("--provider", choices=["none", "anthropic", "openai", "both"], default="none",
                    help="which frontier model may be called when the gate says synthesis is needed")
    ap.add_argument("--anthropic-model", default=os.environ.get("LORE_TANDEM_ANTHROPIC_MODEL", "claude-opus-5"))
    ap.add_argument("--openai-model", default=os.environ.get("LORE_TANDEM_OPENAI_MODEL", "gpt-4o"))
    ap.add_argument("--max-tokens", type=int, default=1500)
    ap.add_argument("--dry-run", action="store_true",
                    help="never call a frontier model; print the grounded prompt that would be sent")
    ap.add_argument("--json", action="store_true", help="emit the whole run as one JSON object")
    args = ap.parse_args()

    if not shutil.which(args.lore_bin) and not Path(args.lore_bin).exists():
        print(f"`{args.lore_bin}` not found - build it or pass --lore-bin "
              f"(cargo build --features 'mcp systemone')", file=sys.stderr)
        return 2

    run: dict = {"query": args.query}
    lore = LoreGraph(args.lore_bin, args.data_dir, args.repo)

    # -- step 1: recall (local, free) ---------------------------------------------------
    t0 = time.perf_counter()
    recall = lore.ask(args.query, args.k)
    evidence = recall.get("results", [])

    state_path = Path(args.state_file or Path(args.data_dir) / "tandem-cursor.json")
    cursor = None
    if state_path.exists():
        try:
            cursor = json.loads(state_path.read_text()).get("cursor")
        except (OSError, json.JSONDecodeError):
            cursor = None  # a corrupt cursor resets to a full brief; it is never an error

    pack = lore.context(args.query, args.budget, cursor)
    try:
        state_path.parent.mkdir(parents=True, exist_ok=True)
        state_path.write_text(json.dumps({"cursor": pack["cursor"], "written_ms": int(time.time() * 1000)}))
    except OSError as exc:
        print(f"note: could not persist the context cursor ({exc}); next run re-reads the full brief",
              file=sys.stderr)

    recall_ms = (time.perf_counter() - t0) * 1000
    run["recall"] = {
        "hits": len(evidence),
        "degraded": recall.get("degraded", False),
        "routed_by": recall.get("routed_by"),
        "intent": recall.get("intent"),
        "brief_tokens": pack.get("used_tokens"),
        "delta": pack.get("delta"),
        "up_to_date": pack.get("up_to_date"),
        "cursor": pack.get("cursor"),
        "ms": round(recall_ms, 1),
    }

    def cite(e: dict) -> str:
        p = e.get("provenance") or {}
        where = ", ".join(
            filter(None, [
                f"session {p['native_session_id']}" if p.get("native_session_id") else None,
                f"commit {p['commit'][:8]}" if p.get("commit") else None,
            ])
        )
        return f"[{e.get('kind')}] {e.get('snippet') or e.get('label')}" + (f" ({where})" if where else "")

    # Two renderings of the same hits, on purpose:
    #   `cited` goes to the frontier model, which must attribute every claim;
    #   `judged` goes to the System-1 model, with the provenance stripped out.
    # Provenance is citation material, not judgment material - leaving "session ...,
    # commit ..." in the judged state biases a classifier toward answering
    # "provenance" for every question, because the words are right there.
    cited_lines = [cite(e) for e in evidence]
    judged_lines = [f"[{e.get('kind')}] {e.get('snippet') or e.get('label')}" for e in evidence]

    # -- step 2: judge (typed, ~100ms, degrades) ----------------------------------------
    judgment: dict = {"available": False, "used": {}, "fallback_reason": None}
    try:
        client = SystemOne.from_env()
        judgment["provider"] = {"endpoint": client.endpoint, "model": client.model,
                                "key": "set" if client.api_key else "none"}
        t1 = time.perf_counter()
        answers, tokens_in = {}, 0
        for state, questions in build_batches(args.query, judged_lines):
            verdict = client.ask(state, questions)
            answers.update(verdict["answers"])
            tokens_in += (verdict.get("usage") or {}).get("input_tokens", 0)
            judgment["model_stamp"] = verdict.get("model")
        judgment["ms"] = round((time.perf_counter() - t1) * 1000, 1)
        judgment["available"] = True
        judgment["usage"] = {"input_tokens": tokens_in}
        judgment["raw"] = answers
        # Gate every answer. Below the threshold is the same as no answer at all:
        # both take the local path.
        for qid, answer in answers.items():
            if confidence_of(answer) >= args.threshold:
                judgment["used"][qid] = answer
    except NotConfigured as why:
        judgment["fallback_reason"] = str(why)
    except (
        urllib.error.URLError,
        TimeoutError,
        RuntimeError,
        OSError,
        # `json.JSONDecodeError` (a gateway answering 200 with an HTML error page) and the
        # `int()` on a malformed `LORE_SYSTEMONE_TIMEOUT_MS` are both `ValueError`.
        ValueError,
        # `IncompleteRead` and friends are not `OSError`.
        http.client.HTTPException,
    ) as exc:
        # A judgment that fails is a judgment not used - never a failed run. That promise is
        # only as good as this tuple, so it lists every way the call above can end badly.
        judgment["fallback_reason"] = f"provider call failed: {exc}"

    run["judgment"] = judgment

    # -- step 3: route ------------------------------------------------------------------
    used = judgment["used"]
    intent = used.get("intent", {}).get("choice") or recall.get("intent") or "exploratory"
    sufficiency = used.get("sufficiency", {}).get("score")
    needs_synthesis = used.get("needs_synthesis", {}).get("noul")

    # **Escalate unless the judge is confident the graph already answers it.** Each
    # missing or discarded judgment falls back to the side that escalates: a
    # needless frontier call costs money, a skipped one costs a wrong answer, and
    # those are not the same mistake. This asymmetry is the whole reason a gate is
    # safe to put in front of a model - nothing it fails at can make the answer
    # worse than not having it.
    top = len(SUFFICIENCY_LEVELS) - 1
    if needs_synthesis is None and sufficiency is None:
        escalate = len(evidence) > 0
        why = "no trusted judgment - conservative default"
    else:
        synth = needs_synthesis if needs_synthesis is not None else 1.0  # unknown -> assume yes
        suff = sufficiency if sufficiency is not None else 0.0           # unknown -> assume no
        escalate = synth >= 0.5 or suff < 2.0
        why = (f"synthesis p={synth:.2f}{'' if needs_synthesis is not None else ' (assumed)'}, "
               f"sufficiency {suff:.2f}/{top}{'' if sufficiency is not None else ' (assumed)'}")

    run["route"] = {"intent": intent, "escalate": escalate, "why": why}

    # -- step 4: answer -----------------------------------------------------------------
    # The whole brief, header included - it is a cache-safe prefix as it stands. The
    # header carries the repo, the commit and `memory as of <t>`, where that timestamp
    # is a rendering of the cursor's watermark rather than the wall clock, so two briefs
    # over an unchanged graph are byte-identical and the prefix survives. When it does
    # change, it is because your memory moved, which is exactly when a cached brief
    # should be invalidated. (This header used to be wall-clock to the minute and
    # had to be stripped; see docs/EFFICIENCY.md.)
    brief = pack.get("markdown", "")
    if escalate and pack.get("delta"):
        # The cursor makes *resuming* cheap, but a frontier call is stateless: it never saw the
        # full brief this delta is a delta against, and from the second run on that delta is
        # usually just "Nothing new since your cursor". Sending it as grounding would leave the
        # model with no decisions of record at all. So the two levers apply at different
        # moments, exactly as docs/EFFICIENCY.md says: the delta decides *whether* the prefix
        # needs refreshing, and the full brief is what gets sent when one is.
        brief = lore.context(args.query, args.budget, None).get("markdown", "")
    if cited_lines:
        brief = brief + "\n\n## Recalled for this question\n" + "\n".join(
            f"- {line}" for line in cited_lines
        )

    answers: dict = {}
    if not escalate:
        answers["local"] = {
            "text": "\n".join(cited_lines) or "(nothing recalled)",
            "cost": "0 frontier tokens",
        }
    elif args.dry_run or args.provider == "none":
        answers["dry_run"] = {
            "system_chars": len(SYSTEM_PREAMBLE) + len(brief),
            "approx_tokens": round((len(SYSTEM_PREAMBLE) + len(brief) + len(args.query)) / 4),
            "user": args.query,
            "note": "not sent - rerun with --provider anthropic|openai|both and a key set",
        }
    else:
        targets = ["anthropic", "openai"] if args.provider == "both" else [args.provider]
        for target in targets:
            try:
                if target == "anthropic":
                    text, usage = call_anthropic(brief, args.query, args.anthropic_model, args.max_tokens)
                else:
                    text, usage = call_openai(brief, args.query, args.openai_model, args.max_tokens)
                answers[target] = {"text": text, "usage": usage}
            except Exception as exc:  # noqa: BLE001 - one provider failing must not sink the run
                answers[target] = {"error": str(exc)}

    run["answers"] = answers

    if args.json:
        print(json.dumps(run, indent=2))
        return 0

    render(run, args)
    return 0


def render(run: dict, args) -> None:
    r, j, route = run["recall"], run["judgment"], run["route"]
    print(f"\n\033[1mquestion\033[0m  {run['query']}")

    delta = "delta" if r["delta"] else ("full" if not r["up_to_date"] else "up to date")
    print(f"\n\033[1m1. loregraph\033[0m  {r['hits']} hit(s), brief {r['brief_tokens']} tokens ({delta}), "
          f"{r['ms']}ms, 0 frontier tokens"
          + (f"  [routed by {r['routed_by']} -> {r['intent']}]" if r["routed_by"] else ""))
    if r["degraded"]:
        print("   note: recall was degraded (no vector index) - lexical scan only")

    print("\n\033[1m2. System-1 judgment\033[0m", end="  ")
    if not j["available"]:
        print(f"\033[33mnot used\033[0m - {j['fallback_reason']}")
        print("   every gate below therefore took its local default")
    else:
        p = j["provider"]
        print(f"{j['model_stamp']} via {p['endpoint']} ({j['ms']}ms, "
              f"{j.get('usage', {}).get('input_tokens', '?')} input tokens)")
        for qid, answer in j["raw"].items():
            conf = confidence_of(answer)
            gate = "\033[32mused\033[0m" if qid in j["used"] else f"\033[33mdiscarded\033[0m (< {args.threshold})"
            if answer.get("type") == "choice":
                value = answer["choice"]
            elif answer.get("type") == "noul":
                value = f"p={answer['noul']:.2f}"
            else:
                legend = answer.get("legend") or []
                idx = min(int(round(answer["score"])), len(legend) - 1) if legend else 0
                value = f"{answer['score']:.2f} ({legend[idx] if legend else '?'})"
            print(f"   {qid:16} {value:46} conf {conf:.2f}  {gate}")

    print(f"\n\033[1m3. route\033[0m  intent={route['intent']}  "
          f"{'escalate to a frontier model' if route['escalate'] else 'answer from the graph'}")
    print(f"   {route['why']}")

    print("\n\033[1m4. answer\033[0m")
    for name, payload in run["answers"].items():
        if name == "local":
            print(f"   [from the graph, {payload['cost']}]")
            for line in payload["text"].splitlines():
                print(f"     {line}")
        elif name == "dry_run":
            print(f"   [dry run] would send {payload['system_chars']} chars of grounded context "
                  f"+ the question (~{payload['approx_tokens']} tokens)")
            print(f"   {payload['note']}")
        elif "error" in payload:
            print(f"   [{name}] \033[31mfailed\033[0m: {payload['error']}")
        else:
            u = payload["usage"]
            cached = u.get("cache_read_input_tokens")
            print(f"   [{name}] {u['input_tokens']} in / {u['output_tokens']} out"
                  + (f", {cached} read from cache" if cached else ""))
            for line in payload["text"].splitlines():
                print(f"     {line}")
    print()


if __name__ == "__main__":
    raise SystemExit(main())
