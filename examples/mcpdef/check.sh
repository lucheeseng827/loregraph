#!/usr/bin/env bash
# Run both MCPdef setups in this directory against a graph built from
# loregraph's example sessions, and check what an agent gets from each:
#
#   bash examples/mcpdef/check.sh
#
# Needs Docker with Compose, git, curl and python3, and port 7878 free.
#   * compose.yaml: over HTTP, the recall tools are listed and answer, and
#     memory.note is refused by MCPdef;
#   * mcpdef.toml: over stdio, all six tools are listed and memory.note writes;
#   * each ledger holds the calls and verifies.
set -euo pipefail

kit=$(cd "$(dirname "$0")" && pwd)
examples=$(dirname "$kit")
work=$(mktemp -d)
project=lorekit-check-$$
compose() { LORE_DATA="$work/lore-data" docker compose -p "$project" -f "$kit/compose.yaml" "$@"; }
cleanup() {
  compose down -v >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT
fail() {
  echo "::error title=loregraph behind MCPdef::$*"
  compose logs --tail 40 2>/dev/null || true
  exit 1
}

# A graph from the example sessions and a one-commit copy of the example repo,
# written as this user so that the uid the containers run as can read it.
mkdir -p "$work/lore-data"
cp -r "$examples/repo_fixture" "$work/repo"
git -C "$work/repo" init -q
git -C "$work/repo" add .
git -C "$work/repo" -c user.name=check -c user.email=check@example.invalid commit -qm fixture
docker run --rm --user "$(id -u):$(id -g)" \
  -v "$examples/sessions:/sessions:ro" -v "$work/repo:/repo:ro" -v "$work/lore-data:/data" \
  mancube/loregraph:v0.2.0 index --sessions /sessions --repo /repo --data-dir /data >/dev/null

# --- compose.yaml: MCPdef over HTTP, the graph read-only -------------------------
compose up -d --build --quiet-pull >/dev/null 2>&1 || fail "compose up failed"
mcp() { # one JSON-RPC request to MCPdef; prints the response's body
  curl -sf http://127.0.0.1:7878/mcp -H 'content-type: application/json' \
    -H 'accept: application/json, text/event-stream' -d "$1"
}
ready=false
for _ in $(seq 1 60); do
  if mcp '{"jsonrpc":"2.0","id":0,"method":"ping"}' >/dev/null 2>&1; then ready=true; break; fi
  sleep 0.5
done
$ready || fail "MCPdef did not answer on 127.0.0.1:7878"

listed=$(mcp '{"jsonrpc":"2.0","id":1,"method":"tools/list"}') || fail "tools/list failed"
python3 -c '
import json, sys
names = sorted(t["name"] for t in json.loads(sys.argv[1])["result"]["tools"])
want = ["memory.context", "memory.recall_decision", "memory.related", "memory.search", "memory.timeline"]
assert names == want, names
' "$listed" || fail "tools/list over HTTP is not the five recall tools: $listed"

answer=$(mcp '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"memory.search","arguments":{"query":"retry"}}}') \
  || fail "memory.search failed"
python3 -c '
import json, sys
result = json.loads(sys.argv[1])["result"]
assert not result.get("isError") and result["content"], result
' "$answer" || fail "memory.search did not answer: $answer"

refused=$(mcp '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory.note","arguments":{"text":"from the shared box"}}}') \
  || fail "memory.note failed"
python3 -c '
import json, sys
result = json.loads(sys.argv[1])["result"]
assert result.get("isError") and "MCPdef denied" in result["content"][0]["text"], result
' "$refused" || fail "memory.note was not refused by MCPdef: $refused"

compose exec -T mcpdef mcpdef audit verify --path /var/lib/mcpdef/audit.log >/dev/null \
  || fail "the HTTP setup's ledger does not verify"
records=$(compose exec -T mcpdef mcpdef audit tail --path /var/lib/mcpdef/audit.log --format json)
python3 -c '
import json, sys
calls = [(r["tool"], r["decision"]) for r in map(json.loads, sys.argv[1].splitlines()) if r.get("tool")]
assert calls == [("memory.search", "allow"), ("memory.note", "deny")], calls
' "$records" || fail "the HTTP setup's ledger is not the two calls: $records"
image=$(compose images -q mcpdef | head -n 1)
compose down -v >/dev/null 2>&1

# --- mcpdef.toml: MCPdef over stdio, in a project with its .lore ---------------
mkdir -p "$work/project"
cp -r "$work/lore-data" "$work/project/.lore"
cp "$kit/mcpdef.toml" "$work/project/mcpdef.toml"
replies=$(printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"check","version":"0"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory.note","arguments":{"text":"retries back off exponentially","topic":"retry"}}}' |
  docker run -i --rm --user "$(id -u):$(id -g)" -v "$work/project:/project" -w /project \
    "$image" run --config mcpdef.toml 2>/dev/null) || fail "mcpdef run over stdio failed"
python3 -c '
import json, sys
by_id = {m.get("id"): m for m in map(json.loads, sys.argv[1].splitlines())}
names = sorted(t["name"] for t in by_id[2]["result"]["tools"])
assert len(names) == 6 and "memory.note" in names, names
note = by_id[3]["result"]
assert not note.get("isError"), note
' "$replies" || fail "the stdio setup did not list six tools and take the note: $replies"
docker run --rm --user "$(id -u):$(id -g)" -v "$work/project:/project" -w /project \
  "$image" audit verify --path .mcpdef/audit.log >/dev/null || fail "the stdio setup's ledger does not verify"

echo "loregraph behind MCPdef: both setups ok"
