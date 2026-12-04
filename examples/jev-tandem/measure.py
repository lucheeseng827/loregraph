#!/usr/bin/env python3
"""Measure what loregraph actually costs *your* agent, on *your* graph.

Every number in `docs/EFFICIENCY.md` came out of this script against one
particular graph. Yours is a different size and shape, so run it rather than
trusting the table — the ratios are what generalize, not the absolutes.

    python3 measure.py --data-dir .lore --repo . --query "what did we decide about retries"

It makes no frontier API calls and costs nothing. If a System-1 provider is
configured it makes a few judgment requests; `--no-judge` skips those.

    == 1. the continuity brief, by budget ==
      budget  1500   full ~148t    delta ~64t    dropped {}

    == 2. recall, by k ==
      k= 8   ~496t     62t/hit

Token counts are `len(text) / 4`, the usual rough rule. That is close enough to
compare options against each other, which is all these numbers are for; for a
billed number, count with your provider's own tokenizer.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from tandem import (  # noqa: E402  - a sibling module, not a package
    INTENTS,
    NotConfigured,
    SUFFICIENCY_LEVELS,
    SystemOne,
    build_batches,
)

CHARS_PER_TOKEN = 4


def tok(text: str) -> int:
    return round(len(text) / CHARS_PER_TOKEN)


class Lore:
    def __init__(self, binary: str, data_dir: str, repo: str) -> None:
        self.binary, self.data_dir, self.repo = binary, data_dir, repo

    # Same ceiling-on-pathology as tandem.py's wrapper: a wedged store lock should surface as
    # an error, not as a script that never returns.
    TIMEOUT_S = 60

    def raw(self, args: list[str]) -> str:
        try:
            proc = subprocess.run(
                [self.binary, *args, "--data-dir", self.data_dir],
                capture_output=True,
                text=True,
                timeout=self.TIMEOUT_S,
            )
        except subprocess.TimeoutExpired:
            raise SystemExit(
                f"`lore {' '.join(args)}` did not finish within {self.TIMEOUT_S}s - is another "
                f"process holding the data dir?"
            ) from None
        if proc.returncode != 0:
            raise SystemExit(f"`lore {' '.join(args)}` failed:\n{proc.stderr.strip()}")
        return proc.stdout


def section(title: str) -> None:
    print(f"\n\033[1m== {title} ==\033[0m")


def main() -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument("--lore-bin", default=os.environ.get("LORE_BIN", "lore"))
    ap.add_argument("--data-dir", default=os.environ.get("LORE_DATA_DIR", ".lore"))
    ap.add_argument("--repo", default=".")
    ap.add_argument("--query", default="what did we decide about the storage engine")
    ap.add_argument("--no-judge", action="store_true", help="skip the System-1 measurements")
    args = ap.parse_args()

    lore = Lore(args.lore_bin, args.data_dir, args.repo)

    # -- 1. the brief -----------------------------------------------------------------
    section("1. the continuity brief, by budget (the markdown you paste into a prompt)")
    print("  A budget that never binds means `dropped` stays empty and a bigger number buys")
    print("  nothing. Raise it only when `dropped` is non-zero.\n")
    packs = {}
    for budget in (300, 900, 1500, 4000, 8000):
        p = json.loads(
            lore.raw(["context", "--repo", args.repo, "--budget", str(budget), "--format", "json"])
        )
        packs[budget] = p
        print(
            f"  budget {budget:<5} ~{tok(p['markdown']):>5}t  "
            f"(used_tokens {p['used_tokens']:>5})  dropped={p['dropped'] or '{}'}"
        )

    section("2. the cursor — what resuming costs")
    base = packs[1500]
    delta = json.loads(
        lore.raw(
            ["context", "--repo", args.repo, "--budget", "1500",
             "--since", base["cursor"], "--format", "json"]
        )
    )
    full_t, delta_t = tok(base["markdown"]), tok(delta["markdown"])
    saved = (1 - delta_t / full_t) * 100 if full_t else 0
    print(f"  full brief   ~{full_t:>5}t")
    print(f"  delta brief  ~{delta_t:>5}t   up_to_date={delta['up_to_date']}   ({saved:.0f}% cheaper)")
    print("  Persist the cursor and pass it back as --since. Not doing this is the single")
    print("  most expensive habit available, because it repeats on every turn.")

    # -- 3. cache-stability of the brief ----------------------------------------------
    section("3. is the brief a cache-safe prefix?")
    again = json.loads(
        lore.raw(["context", "--repo", args.repo, "--budget", "1500", "--format", "json"])
    )
    head, _, body = base["markdown"].partition("\n\n")
    head2, _, body2 = again["markdown"].partition("\n\n")
    stable = base["markdown"] == again["markdown"]
    print(f"  cursor stable across two calls:    {base['cursor'] == again['cursor']}")
    print(f"  sections stable:                   {base['sections'] == again['sections']}")
    print(f"  header stable:                     {head == head2}")
    print(f"  body stable:                       {body == body2}")
    print(f"  whole brief byte-identical:        {stable}")
    if stable and base.get("as_of_ms") == again.get("as_of_ms"):
        print("  -> safe to use as a cached prompt prefix. The header's timestamp is the")
        print("     cursor's watermark, not the wall clock, so the brief changes when your")
        print("     memory changes and not before - which is exactly when a cached prefix")
        print("     SHOULD be invalidated.")
    else:
        print("  -> NOT cache-safe: something in the brief moved while the graph did not.")
        print("     On an older loregraph the header carried a wall-clock timestamp")
        print("     rendered to the minute; strip it before caching:")
        print("        brief = pack['markdown'].split('\\n\\n', 1)[1]")

    # -- 4. recall by k ---------------------------------------------------------------
    section("4. recall, by k — what one memory.search costs in agent context")
    per_hit = []
    for k in (3, 8, 20, 50):
        raw = lore.raw(["ask", args.query, "--json", "--k", str(k)])
        hits = len(json.loads(raw)["results"]) or 1
        print(f"  k={k:<3} ~{tok(raw):>6}t   {tok(raw) // hits:>3}t/hit   ({hits} hit(s))")
        per_hit.append(tok(raw) // hits)
    print(f"  Roughly {sum(per_hit) // len(per_hit)}t per hit, linear in k. k is a *context* cost:")
    print("  every hit is tokens the agent reads on every turn it stays in the window.")

    # -- 5. narrower tools ------------------------------------------------------------
    section("5. the same question, through different tools")
    # Measured as the whole JSON payload, because that is what an MCP tool result
    # actually puts in the agent's context - `sections` and provenance included.
    # Section 1 measured only `markdown`, which is the smaller thing you would paste
    # into a system prompt yourself. Do not compare the two columns across sections.
    options = [
        ("ask --k 3", ["ask", args.query, "--json", "--k", "3"]),
        ("ask --k 8", ["ask", args.query, "--json", "--k", "8"]),
        ("context (no focus)", ["context", "--repo", args.repo, "--budget", "900", "--format", "json"]),
        ("context --focus", ["context", "--repo", args.repo, "--focus", args.query,
                             "--budget", "900", "--format", "json"]),
    ]
    for label, cmd in options:
        print(f"  {label:<22} ~{tok(lore.raw(cmd)):>6}t")
    print("  (Whole JSON results, as an MCP tool would deliver them - not comparable to")
    print("   the markdown-only numbers in section 1.)")
    print("  Pick the narrowest thing that answers the question. `memory.recall_decision`")
    print("  filters to Decision nodes and is the cheapest useful call in the set.")

    # -- 6. the judge -----------------------------------------------------------------
    if args.no_judge:
        return 0
    section("6. the System-1 judge, by evidence size")
    try:
        client = SystemOne.from_env()
    except NotConfigured as why:
        print(f"  skipped - {why}")
        print("  (start examples/jev-tandem/openjev_stub.py to measure the shape for free)")
        return 0

    print(f"  provider {client.model} at {client.endpoint}\n")
    for k in (3, 8, 20):
        recall = json.loads(lore.raw(["ask", args.query, "--json", "--k", str(k)]))
        lines = [
            f"[{e.get('kind')}] {e.get('snippet') or e.get('label')}"
            for e in recall.get("results", [])
        ]
        total, t0 = 0, time.perf_counter()
        for state, questions in build_batches(args.query, lines):
            total += (client.ask(state, questions).get("usage") or {}).get("input_tokens", 0)
        ms = (time.perf_counter() - t0) * 1000
        print(f"  k={k:<3} judge input {total:>5}t   {ms:>6.1f}ms")

    fixed = tok(json.dumps({"i": INTENTS, "s": SUFFICIENCY_LEVELS}))
    print(f"\n  The question definitions are ~{fixed}t of that, and they do not change with k.")
    print("  So the judge's cost is dominated by the QUESTIONS, not the evidence: raising k")
    print("  barely moves it. k is a frontier-model cost, not a judge cost - which means you")
    print("  can afford to judge generously and escalate narrowly.")
    print("  If the judge's own cost ever matters, trim the option set and the descriptions;")
    print("  trimming evidence will not help.")
    print("\n  (Token counts here come from the server's own `usage`. The stub counts")
    print("   whitespace-separated words, so treat its numbers as indicative only.)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
