#!/usr/bin/env bash
# loregraph 0.4 workshop — every capability, run and checked, in a throwaway directory.
#
#   examples/workshop/lab.sh                # uses `lore` on PATH
#   LORE=./target/release/lore examples/workshop/lab.sh
#   KEEP=1 examples/workshop/lab.sh         # keep the lab directory to poke at afterwards
#
# Needs: lore 0.4 built with the release features (mcp, attest, encrypt — the published binaries
# and the image have them), git, curl. Nothing leaves the machine; nothing outside the lab
# directory is written. Each module prints what it ran and a ✓ per check; the first ✗ stops it.
# README.md beside this file walks the same steps with the reasoning.

set -euo pipefail

LORE="${LORE:-lore}"
# "Nothing leaves the machine" has to hold whatever the caller's environment says: a build with
# the BYO-LLM extractor or the System-1 client would otherwise send the lab's turns to whatever
# endpoint these name.
unset LORE_LLM_ENDPOINT LORE_LLM_API_KEY LORE_LLM_MODEL \
      LORE_SYSTEMONE_ENDPOINT LORE_SYSTEMONE_API_KEY LORE_SYSTEMONE_PROVIDER LORE_SYSTEMONE_MODEL \
      TYPESAFE_API_KEY
# Absolute, so module 13 can run it from inside the lab repo: `LORE=./target/release/lore` is a
# path relative to where the workshop started.
LORE="$(command -v "$LORE")" || { echo "lab.sh: no lore binary at '${LORE}' (set LORE=…)" >&2; exit 1; }
case "$LORE" in /*) ;; *) LORE="$PWD/$LORE" ;; esac
LAB="$(mktemp -d "${TMPDIR:-/tmp}/lore-workshop.XXXXXX")"
cleanup() {
  [[ -n "${SERVE_PID:-}" ]] && kill "$SERVE_PID" 2>/dev/null || true
  if [[ -n "${KEEP:-}" ]]; then echo "lab kept at $LAB"; else rm -rf "$LAB"; fi
}
trap cleanup EXIT

PASS=0
module() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
run()    { printf '$ %s\n' "$*" >&2; "$@"; }
ok()     { PASS=$((PASS + 1)); printf '  \033[32m✓\033[0m %s\n' "$*"; }
fail()   { printf '  \033[31m✗ %s\033[0m\n' "$*"; exit 1; }
has()    { grep -q -- "$2" <<<"$1" && ok "$3" || fail "$3 — expected to find: $2"; }
hasnt()  { grep -q -- "$2" <<<"$1" && fail "$3 — found: $2" || ok "$3"; }
field()  { grep -o "\"$1\": *\"[^\"]*\"" | head -1 | sed 's/.*: *"\(.*\)"/\1/'; } # first string field KEY in JSON on stdin

REPO="$LAB/repo"
SESS="$LAB/sessions"
STORE="$LAB/store"
mkdir -p "$REPO/src" "$SESS"

# ---------------------------------------------------------------------------------------------
module "0 · the binary"
V="$(run "$LORE" --version)"
has "$V" "lore 0.4" "lore 0.4.x"
has "$(run "$LORE" mcp --help 2>&1)" "stdio" "mcp is present"
DOC="$(run "$LORE" doctor 2>&1)"
has "$DOC" "claude_code" "doctor sweeps the connectors"

# ---------------------------------------------------------------------------------------------
module "1 · a repo and two sessions to remember"
git -C "$REPO" init -q
gitc() { git -C "$REPO" -c user.name="Workshop" -c user.email="workshop@example.invalid" "$@"; }
echo 'pub fn open() {}' > "$REPO/src/store.rs"
# Both dates: anchoring reads the committer time, and `--date` alone sets only the author's.
gitc add . && GIT_COMMITTER_DATE=2026-05-01T13:00:00Z gitc commit -q -m "store: open the durable graph" --date 2026-05-01T13:00:00Z
echo 'export function draw() {}' > "$REPO/src/canvas.js"
gitc add . && GIT_COMMITTER_DATE=2026-05-09T13:00:00Z gitc commit -q -m "canvas: first renderer" --date 2026-05-09T13:00:00Z
CANVAS="$(git -C "$REPO" rev-parse --short=8 HEAD)"

rec() { # rec TYPE UUID TIME TEXT [FILE] — one Claude Code record in $REPO
  local content
  if [[ "$1" == user ]]; then content="\"$4\""
  else
    content="[{\"type\":\"text\",\"text\":\"$4\"}"
    [[ -n "${5:-}" ]] && content+=",{\"type\":\"tool_use\",\"id\":\"t$2\",\"name\":\"Edit\",\"input\":{\"file_path\":\"$5\"}}"
    content+="]"
  fi
  printf '{"type":"%s","uuid":"%s","timestamp":"%s","cwd":"%s","version":"2.1.195","message":{"role":"%s","content":%s}}\n' \
    "$1" "$2" "$3" "$REPO" "$1" "$content"
}
{
  printf '\xEF\xBB\xBF' # a UTF-8 byte-order mark: 0.3 lost this file's first record to it
  rec user u1 2026-05-02T14:10:00Z "What storage engine should we use for the durable graph?"
  rec assistant a1 2026-05-02T14:11:00Z "Let's use redb for the durable store instead of sled — crash-safe transactions, pure Rust." src/store.rs
  rec user u2 2026-05-02T14:12:00Z "For the canvas renderer, going with Cytoscape for the MVP."
  echo '{"type":"assistant","uuid":"broken' # a truncated line, as a crash mid-write leaves one
} > "$SESS/2026-05-02-storage.jsonl"
{
  rec user u1 2026-05-09T15:00:00Z "Cytoscape's bundle is huge. Ping alice.smith@acme.example, she measured it on 10.20.30.40."
  rec assistant a1 2026-05-09T15:01:00Z "We'll hand-roll a Canvas2D renderer instead of Cytoscape, to keep the bundle small. Alice's notes are in /home/alice/notes/canvas.md." src/canvas.js
} > "$SESS/2026-05-09-canvas.jsonl"
ok "repo with 2 commits, 2 transcripts (one with a BOM and a truncated line, one with PII)"

# ---------------------------------------------------------------------------------------------
module "2 · index — and what it could not read"
OUT="$(run "$LORE" index --sessions "$SESS" --repo "$REPO" --data-dir "$STORE" 2>&1)"
echo "$OUT" | sed 's/^/    /'
has "$OUT" "unreadable line" "the truncated line is counted, not silently dropped"
has "$OUT" "2 commit" "the repo's commits are the provenance axis"
AGAIN="$(run "$LORE" index --sessions "$SESS" --repo "$REPO" --data-dir "$STORE" 2>&1)"
has "$AGAIN" "unchanged" "a second run skips what it already read"

# ---------------------------------------------------------------------------------------------
module "3 · recall — decisions, with where they came from"
A="$(run "$LORE" ask "what storage engine did we choose" --data-dir "$STORE")"
echo "$A" | head -6 | sed 's/^/    /'
has "$A" "redb" "the storage decision is recalled"
R="$(run "$LORE" ask "which canvas renderer" --intent decision --data-dir "$STORE")"
has "$R" "Canvas2D" "the current renderer decision is recalled"
has "$R" "commit $CANVAS" "…anchored to the commit that was HEAD when it was made (May 9's)"
J="$(run "$LORE" ask "storage engine" --json --data-dir "$STORE")"
has "$J" '"provenance"' "--json carries provenance for agents"
has "$J" '"results"' "--json is the RecallResult shape"

# ---------------------------------------------------------------------------------------------
module "4 · the continuity brief — what a new session should know"
C="$(run "$LORE" context --repo "$REPO" --data-dir "$STORE")"
echo "$C" | head -12 | sed 's/^/    /'
has "$C" "Canvas2D" "the brief carries the decision of record"
CUR="$(run "$LORE" context --repo "$REPO" --format json --data-dir "$STORE" | field cursor)"
[[ -n "$CUR" ]] && ok "a JSON brief hands back a cursor" || fail "no cursor in the JSON brief"
D="$(run "$LORE" context --repo "$REPO" --since "$CUR" --data-dir "$STORE")"
has "$D" "Nothing new" "asked again with the cursor: only what changed (nothing)"

# ---------------------------------------------------------------------------------------------
module "5 · intent — how a question is routed"
I="$(run "$LORE" intent classify "why did we pick redb" --data-dir "$STORE")"
has "$I" "decision" "a why-question routes to decisions"
run "$LORE" intent label "why did we pick redb" decision --data-dir "$STORE" >/dev/null
ok "a phrasing labelled for the onboard head"

# ---------------------------------------------------------------------------------------------
module "6 · MCP — the agent asks for itself"
M="$(printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"workshop","version":"1"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory.search","arguments":{"query":"storage engine","k":8}}}' \
  | run "$LORE" mcp --read-only --data-dir "$STORE" 2>/dev/null)"
has "$M" "memory.context" "tools/list offers memory.context"
has "$M" "memory.recall_decision" "…and memory.recall_decision"
has "$M" "redb" "memory.search answers from the graph"

# ---------------------------------------------------------------------------------------------
module "7 · the canvas and its API"
PORT=$((20000 + RANDOM % 20000))
"$LORE" serve --addr "127.0.0.1:$PORT" --data-dir "$STORE" >/dev/null 2>&1 &
SERVE_PID=$!
for _ in $(seq 50); do curl -fs "http://127.0.0.1:$PORT/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
# Answers on the port prove nothing if something else holds it and our server failed to bind.
kill -0 "$SERVE_PID" 2>/dev/null && ok "our server is the one listening on :$PORT" \
  || fail "lore serve exited (port $PORT taken?) — rerun the lab"
VER="$(curl -fs "http://127.0.0.1:$PORT/v1/version")"
has "$VER" "0.4" "GET /v1/version"
has "$VER" "encrypt" "…and it names the build's features (mcp, attest, encrypt)"
has "$(curl -fs "http://127.0.0.1:$PORT/v1/search?q=redb&k=3")" "redb" "GET /v1/search"
has "$(curl -fs "http://127.0.0.1:$PORT/v1/summary")" '"kind":"decision"' "GET /v1/summary counts by kind"
echo "    canvas: http://127.0.0.1:$PORT/ (while the lab runs)"
kill "$SERVE_PID"; wait "$SERVE_PID" 2>/dev/null || true; SERVE_PID=
ok "server stopped"

# ---------------------------------------------------------------------------------------------
module "8 · a backup — export and import as-is"
run "$LORE" export --out "$LAB/backup.lorebundle" --source "workshop" --data-dir "$STORE" 2>/dev/null
DRY="$(run "$LORE" import "$LAB/backup.lorebundle" --dry-run --data-dir "$LAB/second" 2>&1)"
has "$DRY" "would" "--dry-run says what would change"
[[ ! -e "$LAB/second/graph.redb" ]] && ok "…and writes nothing" || fail "--dry-run wrote a store"
run "$LORE" import "$LAB/backup.lorebundle" --data-dir "$LAB/second" >/dev/null 2>&1
has "$(run "$LORE" ask "storage engine" --data-dir "$LAB/second")" "redb" "the second store answers"
grep -q "alice.smith@acme.example" "$LAB/backup.lorebundle" \
  && ok "a backup is NOT scrubbed — it is your own copy (the email is in it)" \
  || fail "the backup was expected to carry the original text"

# ---------------------------------------------------------------------------------------------
module "9 · a share — scrubbed for someone else"
SH_ERR="$(run "$LORE" export --share-key "$LAB/peer.sharekey" --out "$LAB/share.lorebundle" --data-dir "$STORE" 2>&1 >/dev/null)"
echo "$SH_ERR" | sed 's/^/    /'
has "$SH_ERR" "scrubbed for sharing" "the sender is told what was removed"
for pii in "alice.smith@acme.example" "10.20.30.40" "/home/alice" "$REPO/"; do
  grep -qF "$pii" "$LAB/share.lorebundle" && fail "the share still carries $pii" || ok "gone from the share: $pii"
done
grep -q "<pii:email:" "$LAB/share.lorebundle" && ok "a keyed token stands where the email was" || fail "no email token"
[[ "$(stat -c %a "$LAB/peer.sharekey" 2>/dev/null || stat -f %Lp "$LAB/peer.sharekey")" == 600 ]] \
  && ok "the share key is owner-only" || fail "share key permissions"
run "$LORE" export --share-key "$LAB/peer.sharekey" --out "$LAB/share2.lorebundle" --data-dir "$STORE" 2>/dev/null
cmp -s <(tail -n +2 "$LAB/share.lorebundle") <(tail -n +2 "$LAB/share2.lorebundle") \
  && ok "same key, same pseudonyms: a peer's re-import updates instead of duplicating" \
  || fail "two shares under one key differ"
has "$(run "$LORE" export --share --with-vectors --data-dir "$STORE" 2>&1 >/dev/null || true)" "cannot carry vectors" \
  "vectors are refused in a share (they can be inverted to text)"

# ---------------------------------------------------------------------------------------------
module "10 · sealed to its recipient — keygen, encrypt-to, identity"
BOB="$(run "$LORE" keygen "$LAB/bob.identity" 2>/dev/null)"
has "$BOB" "age1pq1" "Bob's recipient is post-quantum (ML-KEM-768 + X25519)"
run "$LORE" export --share --encrypt-to "$BOB" --out "$LAB/for-bob.lorebundle" --data-dir "$STORE" 2>/dev/null
[[ "$(head -c 21 "$LAB/for-bob.lorebundle")" == "age-encryption.org/v1" ]] && ok "the file is standard age" || fail "not age"
grep -q "redb" "$LAB/for-bob.lorebundle" && fail "plaintext in the sealed file" || ok "no plaintext in it"
IMP="$(run "$LORE" import "$LAB/for-bob.lorebundle" --identity "$LAB/bob.identity" --data-dir "$LAB/bob" 2>&1)"
has "$IMP" "scrubbed by the sender" "Bob opens it, and is told it was scrubbed"
has "$(run "$LORE" ask "storage engine" --data-dir "$LAB/bob")" "redb" "Bob's store answers"
run "$LORE" keygen "$LAB/mallory.identity" >/dev/null 2>&1
MAL="$(run "$LORE" import "$LAB/for-bob.lorebundle" --identity "$LAB/mallory.identity" --data-dir "$LAB/mallory" 2>&1 || true)"
has "$MAL" "not encrypted to any identity" "anyone else is refused"
[[ ! -e "$LAB/mallory/graph.redb" ]] && ok "…before anything is written" || fail "a refused import wrote a store"

# ---------------------------------------------------------------------------------------------
module "11 · evidence — sign, verify, and catch a change"
head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$LAB/signing.key"; echo >> "$LAB/signing.key"
chmod 600 "$LAB/signing.key"
run "$LORE" export --out "$LAB/evidence.lorebundle" --since 2026-05-01 --until 2026-05-31 --data-dir "$STORE" 2>/dev/null
run "$LORE" attest sign "$LAB/evidence.lorebundle" --key "$LAB/signing.key" --signer "workshop (lab key)" -o "$LAB/evidence.att.json" 2>/dev/null
PUB="$(field public_key < "$LAB/evidence.att.json")"
V="$(run "$LORE" attest verify "$LAB/evidence.lorebundle" -a "$LAB/evidence.att.json" --key "$PUB" 2>&1)"
has "$V" "OK" "verified against the trusted public key"
cp "$LAB/evidence.lorebundle" "$LAB/tampered.lorebundle"; echo '{}' >> "$LAB/tampered.lorebundle"
set +e; "$LORE" attest verify "$LAB/tampered.lorebundle" -a "$LAB/evidence.att.json" --key "$PUB" >/dev/null 2>&1; RC=$?; set -e
[[ $RC == 1 ]] && ok "a changed bundle is refused (exit 1)" || fail "tampered bundle exit $RC, expected 1"

# ---------------------------------------------------------------------------------------------
module "12 · forgetting — one memory, and by age"
ID="$(run "$LORE" ask "storage engine" --json --data-dir "$STORE" | field id)"
has "$(run "$LORE" forget "$ID" --dry-run --data-dir "$STORE" 2>&1)" "$ID" "forget --dry-run names what would go"
run "$LORE" forget "$ID" -y --data-dir "$STORE" >/dev/null 2>&1
hasnt "$(run "$LORE" ask "storage engine" --json --data-dir "$STORE")" "$ID" "after forget it is not recalled"
has "$(run "$LORE" retention --max-age-days 30 --dry-run --data-dir "$STORE" 2>&1)" "nothing is past the limit" \
  "by the time the store has held it (the default clock), nothing is 30 days old"
has "$(run "$LORE" retention --max-age-days 30 --clock content --dry-run --data-dir "$STORE" 2>&1)" "past the limit:" \
  "by the age of what it describes (May 2026), the same policy would remove it"

# ---------------------------------------------------------------------------------------------
module "13 · keeping it fresh"
W="$(run "$LORE" watch --sessions "$SESS" --repo "$REPO" --source claude_code --ticks 1 --interval 1 --data-dir "$STORE" 2>&1)"
ok "watch ran one tick"
H="$(cd "$REPO" && run "$LORE" install-hooks --git --print --data-dir "$STORE" 2>&1)"
has "$H" "lore index" "install-hooks --print shows the hooks it would write"
[[ ! -e "$REPO/.git/hooks/post-commit" ]] && ok "…and --print wrote none" || fail "--print wrote a hook"

printf '\n\033[1;32mall %d checks passed\033[0m — loregraph %s\n' "$PASS" "$("$LORE" --version | cut -d' ' -f2)"
