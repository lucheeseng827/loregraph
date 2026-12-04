#!/usr/bin/env bash
# End-to-end, on your machine, with no keys and nothing to pay for.
#
# Builds `lore`, creates a throwaway repo + agent transcript, crunches them into a
# graph, starts the stub System-1 server from this directory, and walks the four
# branches of the judgment gate: judged-and-used, pinned-frugal, everything-
# discarded, and provider-unreachable. Every artifact lands in one scratch
# directory that is removed on exit.
#
#   ./run.sh                 # the whole walk-through
#   ./run.sh --keep          # leave the scratch dir behind to poke at
#   ./run.sh --provider anthropic   # let a frontier model write the escalated answer
#
# Requires: cargo, python3, git. No pip installs unless you pass --provider.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CRATE="$(cd "$HERE/../.." && pwd)"
KEEP=0
PROVIDER=none
PORT="${PORT:-8080}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --keep) KEEP=1; shift ;;
    --provider) PROVIDER="$2"; shift 2 ;;
    --port) PORT="$2"; shift 2 ;;
    -h|--help) sed -n '2,12p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown flag: $1" >&2; exit 2 ;;
  esac
done

DEMO="$(mktemp -d -t lore-jev-XXXXXX)"
STUB_PID=""
cleanup() {
  [[ -n "$STUB_PID" ]] && kill "$STUB_PID" 2>/dev/null || true
  if [[ $KEEP -eq 1 ]]; then
    echo; echo "scratch kept at $DEMO"
  else
    rm -rf "$DEMO"
  fi
}
trap cleanup EXIT

step() { printf '\n\033[1m== %s\033[0m\n' "$*"; }

# Run a command and print only lines FROM..TO of its output. Capture-then-trim rather
# than `cmd | sed`, so the producer never writes into a pipe whose reader has already
# gone away - the shape that avoids SIGPIPE entirely regardless of how the other side
# handles it.
trim() {
  local from="$1" to="$2"; shift 2
  local out; out="$("$@")"
  printf '%s\n' "$out" | sed -n "${from},${to}p"
}

# ---------------------------------------------------------------------------------
step "1/6  build lore with the two optional seams"
# `systemone` carries the System-1 client; `mcp` carries the agent-facing memory
# server. Neither is in the default build - it stays pure-Rust, makes no network
# call, and no environment variable can turn either on in a binary built without
# them.
#
# Already have a `lore`? Skip the build: LORE_BIN=/path/to/lore ./run.sh
if [[ -n "${LORE_BIN:-}" ]]; then
  LORE="$LORE_BIN"
else
  if ! ( cd "$CRATE" && cargo build --features "systemone mcp" --bin lore ); then
    cat >&2 <<'EOM'

The build failed. If the error names a minimum supported rustc (loregraph reaches
one transitively through `gix`), update your toolchain with `rustup update stable`
- or point this script at a binary you already have:

    LORE_BIN=/path/to/lore ./run.sh
EOM
    exit 1
  fi
  LORE="$(cd "$CRATE" && cargo metadata --format-version 1 --no-deps \
          | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')/debug/lore"
fi
[[ -x "$LORE" ]] || { echo "no lore binary at $LORE" >&2; exit 1; }
echo "  -> $LORE"

# ---------------------------------------------------------------------------------
step "2/6  make a throwaway repo and one agent transcript"
# Real use points `--sessions` at ~/.claude/projects or ~/.codex/sessions. Here we
# fabricate one session so the walk-through is self-contained and reproducible: the
# transcript's `cwd` must be the repo, which is how a session gets anchored to it.
mkdir -p "$DEMO/repo/src" "$DEMO/sessions"
cat > "$DEMO/repo/src/store.rs" <<'RS'
//! The durable graph store.
pub struct Store { path: String }
impl Store {
    pub fn open(path: &str) -> Self { Store { path: path.into() } }
}
RS
git -C "$DEMO/repo" init -q .
git -C "$DEMO/repo" config user.email demo@example.invalid
git -C "$DEMO/repo" config user.name  "loregraph demo"
git -C "$DEMO/repo" add -A
git -C "$DEMO/repo" commit -qm "add the durable store"

python3 - "$DEMO/repo" "$DEMO/sessions/demo-claude-code.jsonl" <<'PY'
import json, sys
repo, out = sys.argv[1], sys.argv[2]
meta = {"cwd": repo, "gitBranch": "main", "version": "2.1.195"}
rows = [
    {"type": "user", "uuid": "u1", "parentUuid": None, "timestamp": "2026-09-20T09:10:00Z", **meta,
     "message": {"role": "user", "content": "What storage engine should we use for the durable graph?"}},
    {"type": "assistant", "uuid": "a1", "parentUuid": "u1", "timestamp": "2026-09-20T09:11:00Z", **meta,
     "message": {"role": "assistant", "content": [
         {"type": "text", "text": "Let's use redb for the durable store instead of sled - it has "
                                  "clean crash-safe transactions and stays pure-Rust for a clean "
                                  "static musl build."},
         {"type": "tool_use", "id": "t1", "name": "Edit", "input": {"file_path": "src/store.rs"}}]}},
]
open(out, "w").write("\n".join(json.dumps(r) for r in rows) + "\n")
PY
echo "  repo:     $DEMO/repo"
echo "  sessions: $DEMO/sessions"

# ---------------------------------------------------------------------------------
step "3/6  crunch chats + repo into the graph"
"$LORE" index --sessions "$DEMO/sessions" --repo "$DEMO/repo" --data-dir "$DEMO/lore"

# ---------------------------------------------------------------------------------
step "4/6  start the stub System-1 server and probe it"
python3 "$HERE/openjev_stub.py" --port "$PORT" --pin needs_synthesis=noul:0.05 &
STUB_PID=$!
sleep 1

# Pointing at any wire-compatible server is one variable. A bare base URL is fine -
# `/v1/systemone` is appended - and a loopback endpoint bypasses any HTTP(S)_PROXY.
export LORE_SYSTEMONE_ENDPOINT="http://127.0.0.1:$PORT"
export LORE_SYSTEMONE_MODEL="openjev-stub-1.0.0"

# `--probe` is the one check a unit test cannot do for you: one real request, and it
# reports the model the server answered as. Run it first, always.
#
# Captured rather than piped into `head`: `lore` prints a long status block, and a
# reader that closes early is the classic SIGPIPE shape. Capture-then-trim avoids it
# for every `lore` call below too.
status="$("$LORE" intent status --probe --data-dir "$DEMO/lore")"
printf '%s\n' "$status" | sed -n '1,3p'

# ---------------------------------------------------------------------------------
step "5/6  the tandem run - recall, judge, route, answer"
TANDEM=(python3 "$HERE/tandem.py"
        --lore-bin "$LORE" --data-dir "$DEMO/lore" --repo "$DEMO/repo" --provider "$PROVIDER")

echo "--- cold: full brief, judged, routed ---"
"${TANDEM[@]}" "what did we decide about the storage engine"

echo "--- warm: same question, cursor handed back -> delta brief ---"
# The brief drops to ~0 tokens because nothing changed since the cursor. This is the
# difference between resuming a session for a couple of dozen tokens and re-reading
# everything you already had.
trim 3 5 "${TANDEM[@]}" "what did we decide about the storage engine"

echo "--- a different shape of question ---"
trim 3 17 "${TANDEM[@]}" "which commit and session did the redb change come from"

# ---------------------------------------------------------------------------------
step "6/6  the two failure modes - both degrade, neither breaks"
echo "--- judge answers, but under the confidence threshold ---"
kill "$STUB_PID" 2>/dev/null || true; sleep 0.3
python3 "$HERE/openjev_stub.py" --port "$PORT" --flat & STUB_PID=$!
sleep 1
trim 5 13 "${TANDEM[@]}" "what did we decide about the storage engine"

echo "--- judge unreachable ---"
kill "$STUB_PID" 2>/dev/null || true; STUB_PID=""; sleep 0.3
trim 5 11 "${TANDEM[@]}" "what did we decide about the storage engine"

cat <<EON

Both degraded to the local path and still answered. That is the invariant: a
judgment is an improvement over a local default, never a prerequisite for it.

Next, on your own machine:
  $LORE index --repo . --source all --data-dir .lore      # your real sessions
  $LORE mcp --data-dir .lore                              # serve them to your agent
  claude mcp add loregraph -- $LORE mcp --data-dir .lore   # wire it into Claude Code
See ../../docs/JEV.md and ../../docs/TANDEM.md.
EON
