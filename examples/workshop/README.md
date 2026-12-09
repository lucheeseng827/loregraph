# loregraph 0.4 workshop

Fourteen short modules that exercise everything `lore` 0.4 does, on a repo and two agent sessions
the lab makes for you. About 20 minutes to read along; under a minute to run.

```sh
examples/workshop/lab.sh                       # runs every module and checks each outcome
KEEP=1 examples/workshop/lab.sh                # …and keeps the lab directory to explore
LORE=./target/release/lore examples/workshop/lab.sh   # a binary that is not on PATH
```

**You need** `lore` 0.4 with the release features — the published binaries, the Homebrew formula
and the Docker image all have them (`curl …/v1/version` or module 7 tells you which you have) —
plus `git` and `curl`. Building from source: `cargo build --release --features mcp,attest,encrypt`.
Nothing leaves your machine, and nothing is written outside the lab's temporary directory.

`lab.sh` is the answer key: each module below is a few lines of it, and each ✓ it prints is a
claim this page makes. Run it first, then work through the modules with `KEEP=1` and the lab
directory it prints.

---

## 0 · The binary

```sh
lore --version          # lore 0.4.x
lore doctor             # which agents' transcripts this machine has, and where
```

`doctor` answers "is this wired up?" before anything is indexed: one line per connector (Claude
Code, Codex, aider) with what it found.

## 1 · Something to remember

The lab makes a git repo with two commits and two Claude Code transcripts whose working
directory is that repo:

- **May 2** — "what storage engine?" → *Let's use redb … instead of sled*; then *going with
  Cytoscape* for the canvas. The file starts with a UTF-8 byte-order mark and ends with a
  half-written line, as a crash leaves one.
- **May 9** — Cytoscape's bundle is too big → *We'll hand-roll a Canvas2D renderer instead of
  Cytoscape*. It names a colleague's email, an IP address and a path under her home directory.

## 2 · Index

```sh
lore index --sessions sessions/ --repo repo/ --data-dir store/
```

Notice:

- **`! … 1 unreadable line(s) left out`.** A line that is not a record is counted and named,
  never silently dropped; the byte-order mark costs nothing (0.3 lost that file's first record
  to it).
- **`2 commit(s) for provenance anchoring`.** Each session is stamped with the commit that was
  HEAD when it happened, so every memory can say *when in the code* it was made.
- **`supersedes: linked 1`.** *Canvas2D instead of Cytoscape* names what it replaces, so the
  Cytoscape decision is marked superseded — kept, but no longer offered as current.
- Run it again: `unchanged and skipped`. Indexing is incremental, so a hook can run it after
  every session.

`--history N` sets how many commits become nodes (default 2,000; `0` for all).

## 3 · Recall

```sh
lore ask "what storage engine did we choose" --data-dir store/
lore ask "which canvas renderer" --intent decision --data-dir store/
lore ask "storage engine" --json --data-dir store/
```

Every hit carries provenance — the agent, the session, the commit, a confidence — so an answer
can be checked rather than trusted. The renderer question returns **Canvas2D**, not Cytoscape:
recall follows supersession to the decision that is current. `--json` is the shape agents and
scripts read.

*Try:* ask about something that was never discussed. Recall says so instead of inventing.

## 4 · The continuity brief

```sh
lore context --repo repo/ --data-dir store/   # what a new session should know, in ~1,500 tokens
lore context --repo repo/ --format json --data-dir store/  # the same, with a cursor
lore context --repo repo/ --since <cursor> --data-dir store/  # only what changed since — here, nothing
```

The brief is the decisions of record, recent sessions and the files in play, sized to a token
budget — paste it into a prompt, or let the agent fetch it (module 6). The cursor makes the
second call cheap: "Nothing new since your cursor" costs a few tokens.

## 5 · Intent

```sh
lore intent classify "why did we pick redb" --data-dir store/  # → decision, and how it was routed
lore intent label "why did we pick redb" decision --data-dir store/
```

A question is classified before it is answered (decision, implementation, provenance, timeline,
continuity, code lookup, exploratory), and each kind is ranked differently. Labels teach the
onboard head your own phrasing; `lore intent train` fits it.

## 6 · MCP — the agent asks for itself

```sh
claude mcp add loregraph -- lore mcp --read-only --data-dir store/
```

`lab.sh` speaks the protocol directly: `initialize`, `tools/list` (six tools, `memory.context`
first), then `tools/call memory.search`. With this wired in, an agent recalls the redb decision
instead of asking you again. `--read-only` lets any number of agents share one store while
`lore index` or `lore watch` writes to it.

## 7 · The canvas and its API

```sh
lore serve --data-dir store/        # http://127.0.0.1:7700
```

The canvas draws the graph, replays it along the commit timeline, and shows each decision with
the session and commit it came from. The same server is a JSON API: `/v1/version` (which build,
which features), `/v1/search`, `/v1/summary`, `/v1/context`, `/v1/history`. Loopback only unless
you pass `--expose`.

## 8 · A backup

```sh
lore export --out backup.lorebundle --source "me, laptop" --data-dir store/
lore import backup.lorebundle --dry-run --data-dir second/
lore import backup.lorebundle --data-dir second/
```

One file, no service. `--dry-run` shows what would change and writes nothing. Import is a union:
importing twice changes nothing, and two people's graphs join. **A backup is your own copy and is
not scrubbed** — the colleague's email is in it. Do not send it to anyone else; that is module 9.

## 9 · A share — scrubbed for someone else

```sh
lore export --share-key peer.sharekey --out share.lorebundle --data-dir store/
```

Before a byte is written, `--share`:

- replaces emails, IP addresses, phone numbers, credentials in URLs and secrets with keyed tokens
  (`<pii:email:…>`);
- turns home directories into `~` and removes the username they revealed wherever else it
  appears;
- pseudonymizes commit authors and `Name <address>` (`person-…`), and the owner in a
  `github.com/<owner>/…` link or an `@<owner>` mention (`owner-…`);
- drops transcript paths, re-keys every node id, and refuses vectors (an embedding can be turned
  back into approximate text).

The tokens are keyed under the share key, so nobody can test a guess against them; the same key
gives the same pseudonyms, so a peer's second import updates instead of duplicating. Your store
is untouched.

*Notice what it does not catch:* "Alice's notes" still says Alice. A first name, a customer or a
codename in prose has no shape to match. The command says so, and so does the bundle — read it
before you forward it.

## 10 · Sealed to its recipient

```sh
lore keygen bob.identity                                  # Bob, once: prints age1pq1…
lore export --share --encrypt-to age1pq1… --out for-bob.lorebundle --data-dir store/
lore import for-bob.lorebundle --identity bob.identity --data-dir bob/  # Bob
```

The file is standard age (the `age` CLI 1.3+ opens it too), sealed to a post-quantum recipient
(ML-KEM-768 with X25519). `--encrypt-to` also takes a file of recipients — a team. Anyone else's
identity is refused before anything is written, and so is a file changed by a single bit. Bob's
import tells him the sender scrubbed it, and what was removed.

## 11 · Evidence — sign and verify

```sh
lore export --since 2026-05-01 --until 2026-05-31 --out evidence.lorebundle --data-dir store/
lore attest sign evidence.lorebundle --key signing.key --signer "who, under what authority" -o evidence.att.json
lore attest verify evidence.lorebundle -a evidence.att.json --key <public key you trust>
```

A ranged export is "what this store held for May". The signature is detached, so the bundle
still imports anywhere. Verification needs no network and no key of ours: exit `0` verified, `1`
refused (append one byte and see), `2` could not check. **Always pass `--key`** — without it a
check shows only that the file is consistent with itself, which anyone can arrange. The lab's key
is a throwaway; a real one needs a decided custody.

## 12 · Forgetting

```sh
lore forget <id> --dry-run --data-dir store/ ; lore forget <id> -y --data-dir store/
lore retention --max-age-days 30 --dry-run --data-dir store/
lore retention --max-age-days 30 --clock content --dry-run --data-dir store/
```

`forget` removes a memory with its vector and edges, permanently. `retention` is the same as a
policy. "Older than 30 days" has two meanings: the default clock is how long the store has held
it (nothing — the lab indexed it a minute ago); `--clock content` is how old the work is (May —
all of it). Pick the one your retention clause means.

## 13 · Keeping it fresh

```sh
lore watch --repo repo/ --ticks 1 --sessions sessions/ --data-dir store/  # or run it as a service: --interval 15
lore install-hooks --git --print --data-dir store/  # a SessionEnd hook and a post-commit hook
```

`watch` polls and ingests only what is new. `install-hooks` writes the hooks that run
`lore index` when a session ends or a commit lands; `--print` shows them without writing.

---

**Where next:** `lore <command> --help` documents every flag; [`README.md`](../../README.md) has
the install channels and agent wiring, [`ARCHITECTURE.md`](../../ARCHITECTURE.md) how the graph
is built, and [`CHANGELOG.md`](../../CHANGELOG.md) what changed in 0.4.
