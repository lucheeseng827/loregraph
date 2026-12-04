#!/usr/bin/env python3
"""A **stub** System-1 server on `POST /v1/systemone` — stdlib only, no key, no model.

This is *not* openjev, and it is not Jev. It is a deterministic, dependency-free
server that speaks the same wire protocol, so the whole guide
(`docs/JEV.md`, `docs/TANDEM.md`) is runnable on a laptop with nothing installed
and nothing to pay for — including in CI and on an air-gapped machine.

What it is for:
  * proving your loregraph build actually talks the protocol
    (`lore intent status --probe`) before you point it at a real server;
  * developing the question shapes (choice / noul / score) your own code sends;
  * exercising the *fallback* path on purpose — `--flat` makes every answer land
    under the confidence threshold, which is the branch that is hard to test
    against a good model and the one that decides whether recall degrades safely.

What it is NOT for: judgments you keep. Its "probabilities" come from a crude
lexical overlap, not from a calibrated model. Swap in `LORE_SYSTEMONE_PROVIDER=openjev`
(a real self-hosted server) or `=jev` (hosted) the moment you care about the answer.

    python3 openjev_stub.py --port 8080          # matches the `openjev` preset
    curl -s localhost:8080/healthz

Protocol, both directions (mirrors `src/systemone.rs`):

    -> {"state": <any JSON>, "model": "...", "questions": {"<id>": {...}}}
    <- {"model": "...", "answers": {"<id>": {...}}, "usage": {...}}
"""

from __future__ import annotations

import argparse
import json
import math
import re
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SYSTEMONE_PATH = "/v1/systemone"

# Words that carry no signal for a lexical match. Deliberately short: this is a
# stub, and a big stopword list would only make its guesses look more principled
# than they are.
STOPWORDS = frozenset(
    """a an and are as at be been but by can did do does for from had has have how i
    if in into is it its of on or our that the their them then there these they this
    to us was we were what when where which who why will with would you your""".split()
)

# A 4-character prefix is the whole stemmer. It collapses decide/decision/decided
# onto `deci`, which is the point; it also collapses commit/common onto `comm`,
# which is the cost. Good enough to route a demo query, not good enough to keep.
STEM_LEN = 4

TOKEN_RE = re.compile(r"[a-z0-9_]+")


def tokens(text: str) -> list[str]:
    """Lowercase → word tokens → stopwords dropped → 4-char stems (order kept)."""
    out = []
    for raw in TOKEN_RE.findall(text.lower()):
        if raw in STOPWORDS or len(raw) < 2:
            continue
        out.append(raw[:STEM_LEN])
    return out


def flatten(state) -> str:
    """Every string anywhere in the state, concatenated.

    The protocol takes arbitrary JSON as `state` — loregraph sends a bare string
    for intent routing and a list of evidence for re-ranking — so scoring has to
    work on whatever arrives.
    """
    if isinstance(state, str):
        return state
    if isinstance(state, dict):
        return " ".join(flatten(v) for v in state.values())
    if isinstance(state, list):
        return " ".join(flatten(v) for v in state)
    if isinstance(state, (int, float)):
        return str(state)
    return ""


def softmax(scores: list[float], temperature: float) -> list[float]:
    if not scores:
        return []
    scaled = [s / max(temperature, 1e-6) for s in scores]
    top = max(scaled)
    exps = [math.exp(s - top) for s in scaled]
    total = sum(exps) or 1.0
    return [e / total for e in exps]


def overlap_scores(state_text: str, candidates: list[str]) -> list[float]:
    """Score each candidate against the state by weighted stem overlap.

    A stem that appears in many candidates discriminates between them less, so it
    is weighted down (a one-line stand-in for IDF). The score is normalized by
    candidate length so a wordy option does not win on verbosity alone.
    """
    state = set(tokens(state_text))
    cand_tokens = [set(tokens(c)) for c in candidates]
    doc_freq: dict[str, int] = {}
    for ct in cand_tokens:
        for t in ct:
            doc_freq[t] = doc_freq.get(t, 0) + 1

    scores = []
    for ct in cand_tokens:
        hit = 0.0
        for t in ct & state:
            hit += 1.0 / doc_freq.get(t, 1)
        scores.append(hit / math.sqrt(len(ct) or 1))
    return scores


class Judge:
    """Turns one question object into one answer object."""

    def __init__(self, temperature: float, flat: bool, pins: dict[str, dict] | None = None) -> None:
        self.temperature = temperature
        # `--flat` pins every distribution to uniform, so every answer lands under
        # any sane threshold and the caller must take its local fallback.
        self.flat = flat
        # `--pin <id>=<spec>` returns a fixed answer for that question id. The point
        # is testing *your* gate, not the stub's guess: a lexical scorer cannot
        # decide "does this need synthesis?", so pin it to 0.05 and to 0.95 and
        # check that both branches of your routing do what you meant.
        self.pins = pins or {}

    def answer(self, question: dict, qid: str = "") -> dict | None:
        if qid in self.pins:
            return dict(self.pins[qid])
        kind = question.get("type")
        if kind == "choice":
            return self._choice(question)
        if kind == "noul":
            return self._noul(question)
        if kind == "score":
            return self._score(question)
        return None  # an unknown primitive is skipped, not an error

    def _choice(self, q: dict) -> dict:
        criteria = q.get("criteria") or {}
        keys = list(criteria.keys())
        if not keys:
            return {"type": "choice", "choice": "", "probabilities": {}, "confidence": 0.0}
        # The option's own key is part of its text: `code_lookup` is a signal even
        # when the description is null.
        blobs = [f"{k} {criteria.get(k) or ''}" for k in keys]
        state = self._state_text(q)
        probs = (
            [1.0 / len(keys)] * len(keys)
            if self.flat
            else softmax(overlap_scores(state, blobs), self.temperature)
        )
        ranked = sorted(zip(keys, probs), key=lambda kv: kv[1], reverse=True)
        winner, top = ranked[0]
        runner_up = ranked[1][1] if len(ranked) > 1 else 0.0
        # Confidence folds in the *margin*, not just the top probability: a 0.55/0.45
        # split and a 0.55/0.05x9 split pick the same winner with very different
        # certainty, and the caller gates on this number. A clear match lands around
        # 0.75-0.9 (over loregraph's 0.6 default); a query that matches nothing
        # collapses to uniform and lands near 1/N, so the fallback runs.
        confidence = 0.0 if self.flat else round(min(1.0, top + (top - runner_up)), 4)
        return {
            "type": "choice",
            "choice": winner,
            "probabilities": {k: round(p, 4) for k, p in zip(keys, probs)},
            "confidence": confidence,
        }

    def _noul(self, q: dict) -> dict:
        criteria = q.get("criteria") or {}
        state = self._state_text(q)
        false_text = criteria.get("false") or ""
        # When both criteria are stated, weigh the state against *them* and not
        # against the instructions. Folding the instructions into the `true` side
        # (an earlier cut did) biases every answer toward yes, because the
        # instructions restate the proposition by construction.
        true_text = criteria.get("true") or q.get("instructions", "")
        if self.flat:
            p = 0.5
        elif false_text:
            t, f = overlap_scores(state, [true_text, false_text])
            p = softmax([t, f], self.temperature)[0]
        else:
            # With no stated `false` criterion there is nothing to weigh against, so
            # squash the raw overlap into (0,1) around 0.5.
            raw = overlap_scores(state, [true_text])[0]
            p = 1.0 / (1.0 + math.exp(-4.0 * (raw - 0.25)))
        # The reference protocol says a noul carries no separate confidence — its
        # probability IS the answer — so none is reported and the client derives
        # |p-0.5|*2 itself. Leaving it out is the honest shape.
        return {"type": "noul", "noul": round(p, 4)}

    def _score(self, q: dict) -> dict:
        """Rate the state against ordered levels.

        **This is the primitive a lexical stub is worst at, and the honest thing is
        to say so.** Score levels describe *degrees* ("partially answers it",
        "answers it with a rationale"), and degrees share no vocabulary with the
        text being graded — matching the state against the level strings returns a
        flat distribution every time, which is a broken demo rather than a humble
        one. So the stub grades what it actually can measure: how much of the
        *instructions'* subject matter appears in the state, mapped onto the level
        ladder. That is a coverage proxy, not a quality judgment. Use it to develop
        the shape of your `score` questions; never trust the number.
        """
        levels = list(q.get("criteria") or [])
        if not levels:
            return {"type": "score", "score": 0.0, "legend": [], "probabilities": [], "confidence": 0.0}
        state_tokens = set(tokens(self._state_text(q)))
        subject = set(tokens(q.get("instructions", "")))
        last = len(levels) - 1

        if self.flat or not subject or last == 0:
            probs = [1.0 / len(levels)] * len(levels)
        else:
            coverage = len(state_tokens & subject) / len(subject)
            # Full marks well before total coverage: a state never repeats every
            # word of the question it answers.
            position = min(1.0, coverage * 2.5) * last
            # A discretized bell around that position, so neighbouring levels keep
            # mass — which is what makes a fractional score meaningful instead of a
            # one-hot pretending to be a distribution.
            spread = max(self.temperature * 2.0, 0.2)
            probs = softmax([-((i - position) ** 2) / spread for i in range(len(levels))], 1.0)

        expected = sum(i * p for i, p in enumerate(probs))
        confidence = 0.0 if self.flat else round(max(probs), 4)
        return {
            "type": "score",
            "score": round(expected, 4),
            "legend": levels,
            "probabilities": [round(p, 4) for p in probs],
            "confidence": confidence,
        }

    def _state_text(self, q: dict) -> str:
        # The instructions describe the *task*, not the subject, so they are not
        # scored against the options — only the state is. Kept as a method so the
        # three primitives cannot drift on this.
        return q["__state_text"]


class Handler(BaseHTTPRequestHandler):
    server_version = "openjev-stub/1.0"
    judge: Judge
    model_id: str
    required_key: str | None
    latency_ms: int
    verbose: bool

    def do_GET(self) -> None:  # noqa: N802 (stdlib naming)
        if self.path.split("?")[0] in ("/healthz", "/health", "/"):
            self._json(200, {"ok": True, "model": self.model_id, "path": SYSTEMONE_PATH})
        else:
            self._json(404, {"error": "not found"})

    def do_POST(self) -> None:  # noqa: N802
        path = self.path.split("?")[0]
        # Accept any path ending in the protocol path so a gateway prefix
        # (`/api/v1/systemone`) works, exactly as the client's normalize_endpoint does.
        if not path.endswith(SYSTEMONE_PATH):
            self._json(404, {"error": f"POST {SYSTEMONE_PATH}, got {path}"})
            return

        if self.required_key is not None:
            sent = self.headers.get("Authorization", "")
            if sent != f"Bearer {self.required_key}":
                # 401 is what the client surfaces as "endpoint returned an error
                # status" — the failure you want to see while wiring up a key.
                self._json(401, {"error": "missing or wrong bearer token"})
                return

        try:
            length = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(length) or b"{}")
        except (ValueError, json.JSONDecodeError) as exc:
            self._json(400, {"error": f"body was not JSON: {exc}"})
            return

        state = body.get("state")
        questions = body.get("questions") or {}
        if not isinstance(questions, dict) or not questions:
            self._json(400, {"error": "no `questions` object in request"})
            return

        state_text = flatten(state)
        answers = {}
        for qid, question in questions.items():
            if not isinstance(question, dict):
                continue
            question = dict(question, __state_text=state_text)
            answer = self.judge.answer(question, qid)
            if answer is not None:
                answers[qid] = answer

        if self.latency_ms:
            time.sleep(self.latency_ms / 1000.0)

        # Input tokens are the state plus the questions, which is why batching
        # several questions about one state is the cheap shape: the state is
        # charged once. The stub counts words so the arithmetic is visible.
        input_tokens = len(state_text.split()) + sum(
            len(json.dumps(q).split()) for q in questions.values()
        )
        reply = {
            "model": body.get("model") or self.model_id,
            "answers": answers,
            "usage": {"input_tokens": input_tokens, "output_tokens": len(answers) * 4},
        }
        if self.verbose:
            print(
                f"  state={state_text[:60]!r} questions={list(questions)} "
                f"-> {json.dumps(answers)}",
                file=sys.stderr,
            )
        self._json(200, reply)

    def _json(self, status: int, payload: dict) -> None:
        raw = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def log_message(self, fmt: str, *args) -> None:
        if self.verbose:
            super().log_message(fmt, *args)


def parse_pin(raw: str) -> tuple[str, dict]:
    """`<id>=<spec>` -> a fixed answer object.

        intent=choice:decision:0.95        a choice, with its confidence
        needs_synthesis=noul:0.05          a noul (confidence is derived by the client)
        sufficiency=score:3.0:0.9          a score level, with its confidence
    """
    qid, _, spec = raw.partition("=")
    parts = spec.split(":")
    kind = parts[0] if parts else ""
    try:
        if kind == "noul":
            return qid, {"type": "noul", "noul": float(parts[1])}
        if kind == "choice":
            answer = {"type": "choice", "choice": parts[1], "probabilities": {}}
            answer["confidence"] = float(parts[2]) if len(parts) > 2 else 0.9
            answer["probabilities"] = {parts[1]: answer["confidence"]}
            return qid, answer
        if kind == "score":
            answer = {"type": "score", "score": float(parts[1]), "legend": [], "probabilities": []}
            answer["confidence"] = float(parts[2]) if len(parts) > 2 else 0.9
            return qid, answer
    except (IndexError, ValueError):
        pass
    raise argparse.ArgumentTypeError(
        f"bad --pin {raw!r}; expected <id>=noul:<p> | <id>=choice:<key>[:<conf>] | "
        f"<id>=score:<level>[:<conf>]"
    )


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=8080, help="8080 matches the `openjev` preset; 8000 matches `von`")
    ap.add_argument("--model", default="openjev-stub-1.0.0", help="model id echoed back and stamped on judgments")
    ap.add_argument("--require-key", metavar="KEY", default=None, help="reject requests without this bearer token")
    ap.add_argument("--temperature", type=float, default=0.2, help="lower = more peaked distributions")
    ap.add_argument("--flat", action="store_true", help="answer everything at uniform probability, so every judgment falls under the threshold and the caller's local fallback runs")
    ap.add_argument("--pin", action="append", default=[], metavar="ID=SPEC",
                    help="return a fixed answer for question ID, e.g. needs_synthesis=noul:0.05 "
                         "or intent=choice:decision:0.95 - for exercising a specific branch of "
                         "your own gate. Repeatable.")
    ap.add_argument("--latency-ms", type=int, default=0, help="delay each reply; >2000 trips the client's default timeout")
    ap.add_argument("-v", "--verbose", action="store_true")
    args = ap.parse_args()

    Handler.judge = Judge(args.temperature, args.flat, dict(parse_pin(p) for p in args.pin))
    Handler.model_id = args.model
    Handler.required_key = args.require_key
    Handler.latency_ms = args.latency_ms
    Handler.verbose = args.verbose

    server = ThreadingHTTPServer((args.host, args.port), Handler)
    print(
        f"stub System-1 server on http://{args.host}:{args.port}{SYSTEMONE_PATH} "
        f"(model {args.model}{', flat' if args.flat else ''}"
        f"{', key required' if args.require_key else ', keyless'})",
        file=sys.stderr,
    )
    print(
        f"  point loregraph at it:  LORE_SYSTEMONE_ENDPOINT=http://{args.host}:{args.port} "
        f"LORE_SYSTEMONE_MODEL={args.model} lore intent status --probe",
        file=sys.stderr,
    )
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
