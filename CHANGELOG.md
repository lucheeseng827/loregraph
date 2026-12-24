# Changelog

All notable changes to loregraph are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); the project aims to
follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.4.2] — 2026-12-23

Three fixes, mostly for programs that use `lore` as a library: ones that keep a store open and both
forget and add, and ones that search through a lens. The command line meets the first only after a
crash. The store format is the one 0.4.1 writes.

### Fixed

- **What is forgotten and added again before a save is no longer lost.** A save wrote the new row and
  then applied the deletion, so the node, its vector and its edges were gone from disk, with the log
  that still held them emptied next. Memory looked right until the store was reopened. Every `lore`
  command that forgets saves at once, so there it took a `lore forget` or `lore retention` killed
  before its save, and then the same memory indexed or imported again.
- **Adding a forgotten node again no longer brings back the edges erased with it**, in memory, on disk
  or in an exported bundle.
- **A search through a lens (`ask::recall_with_lens`) no longer loses memories the caller may see.**
  Candidates were drawn from every memory and filtered afterwards, so enough hidden ones that matched
  better left no room for visible ones. The lens now applies as they are drawn. Results change for
  scoped callers only.

## [0.4.1] — 2026-12-09

What the 0.4 self-lab found, fixed: every capability run against this project's own 4,062-turn
session and the repository it built. Recall on an indexed repository answers from the
conversation again, sessions are titled by what the user said, a transcript is read once however
its path is spelled, and a shared bundle no longer carries the forge handle of whoever wrote it.
Plus a workshop that runs every capability and checks it.

### Added

- **A workshop.** `examples/workshop/` walks every 0.4 capability in fourteen modules — index,
  recall, the brief, intent, MCP, the canvas and API, a backup, a scrubbed share, a sealed share,
  signed evidence, forgetting, keeping it fresh — on a repo and two sessions it makes itself.
  `lab.sh` runs the tour and checks 55 outcomes in under a minute, and keeps its promise that
  nothing leaves the machine whatever the caller's environment holds.

### Changed

- **`--share` takes the forge handle out too (`share-v2`).** The owner in a `github.com/<owner>/…`
  link — GitLab, Bitbucket and Codeberg too — becomes `owner-…`, and so does an `@<owner>`
  mention of it. On the self-lab's real store the author's handle was in a shared bundle 27
  times; now 0. The repository name and the rest of the path stay, so a link still says what it
  pointed to, but it no longer resolves. An owner is not hunted as a bare word: it is as often an
  organisation with an ordinary name (`google`, `pkg`) as a person. The manifest's profile reads
  `share-v2`.

### Fixed

- **A failed `lore export -o FILE` no longer destroys the bundle already at `FILE`.** The file was
  truncated before the export began, so a refused share or an error halfway through left it
  empty or half-written. The bundle is now written beside it and moved into place only once
  complete; encrypted exports to a file go the same way.
- **Recall on an indexed repo answers from the conversation again.** The semantic pass drew its
  candidate pool from every vector and filtered to memories afterwards. On a real store 99.7% of
  the vectors are code, so the pool was all symbols and every semantic hit was lost: five
  questions about decisions made in the session returned only files and symbols matching one
  word. The pool is now drawn from memory vectors only (`VectorIndex::search_where`: filtered
  during the scan for brute force; for HNSW a widened walk, then an exact filtered scan). The
  same five questions now answer from turns and decisions.
- **A session is titled by what the user said, not by the harness.** Claude Code writes its
  compaction summary, background-task notifications and hook feedback as `user` records; they
  became titles ("This session is being continued from a previous conversation…",
  `<task-notification>…`) and were mined for decisions. They are now read as a summary
  (`isCompactSummary`) and as system turns (`turnOrigin` other than `human`, `promptSource:
  system`, `isMeta`). This applies as transcripts are read: a store indexed before keeps the
  turns and decisions it made from those records (re-indexing adds, it never withdraws), so
  index into a fresh `--data-dir` to be rid of them.
- **One transcript is one read cursor, however its path is spelled.** The cursor was keyed by the
  path as given, so `lore watch --sessions session.jsonl` after `lore index` had read the file by
  its absolute path re-read every turn. It is keyed by the canonical path; a cursor recorded the
  old way is moved to that key on first read — also when the transcript is skipped as unchanged —
  and its old row deleted, by an ordinary save, a full one (`lore index --full`) and a `lore watch`
  tick alike.
- **A carried vector with a NaN or infinite component is refused on import**, beside the width
  check, and the HNSW fallback ranks a NaN score last as brute force does.
- **`/v1/version` lists `encrypt`.** The feature list predated it, so a release build said it
  could not open a sealed bundle. A test now holds the list to `Cargo.toml`.

## [0.4.0] — 2026-12-05

Sharing memory, and seeing where it came from. A bundle can now be scrubbed for a peer
(`--share`) and sealed to its recipients (`lore keygen`, `--encrypt-to`); a whole memory moves to
a new machine of your own and answers there exactly as it did; the MCP server can be served to
more than one person through a lens; the canvas replays the timeline and says which agent and
which model wrote each turn; and a store can be kept encrypted at rest by an embedder that
supplies the cipher.

### Added

- **Moving your whole memory to a new machine is documented and tested.** README §3f gives the
  recipe: `lore export --with-vectors --encrypt-to <new machine>`, then `lore import --identity`.
  `tests/machine_move.rs` holds it to what a move promises: the new machine recalls exactly what
  the old one did, the intent labels and trained head arrive intact, a `lore index --full` there
  keeps what was imported, and a bundle the 0.3.0 release wrote
  (`tests/fixtures/lore-0.3.0-bundle.jsonl`) still imports whole. Transcript files, read cursors
  and deletions do not travel, and the README says so.
- **A store an embedder keeps encrypted at rest: `lore::at_rest`.** `Store::open_at_rest` takes an
  `AtRest` implementation.
  - `graph.redb` is read and written through the `redb::StorageBackend` it builds.
  - Each WAL record is sealed before it is framed, and opened on replay, bound to its
    `RecordPlace`: the log's generation (kept in the database, moved on in the same commit as
    every checkpoint) and its index in the log. A record whose checksum holds but which does not
    open at its place stops the open: that is the wrong key, tampering, or a record moved, copied
    or brought back from an older log, never a torn tail.
  - The CLI ships no cipher. Every plain open (`lore index`, `ask`, `mcp`, a read-only snapshot)
    refuses a sealed store by name, recognised by `at_rest::MAGIC`, instead of reporting a corrupt
    database. A sealed open refuses a plain store.

- **The MCP server can be served to more than one person.** `mcp::server` is public, and
  `MemoryServer::from_shared_with_lens` sees the graph through a `lens::Lens`: `memory.search`
  and `memory.recall_decision` recall through it (filtered before ranking), `memory.related` and
  `memory.timeline` drop what it hides, and `memory.note` files a note only under a topic the lens
  grants — a note's topic is its scope. `memory.context` refuses under a restricted lens until the
  continuity brief takes one. `lore mcp` is unchanged: its lens is unrestricted.
- **A backup you can hand to a peer: `lore export --share`.** A bundle used to carry everything
  the store did — absolute paths with your username in them, commit authors' names and emails,
  native session ids, whatever an agent had echoed into a transcript. `--share` scrubs before
  anything is written:
  - emails, IPv4/IPv6 addresses, international phone numbers, credentials in URLs and secrets
    are replaced with typed tokens (`<pii:email:…>`); home directories become `~` and the
    username they revealed is hunted down elsewhere in the text too;
  - commit authors and `Name <address>` trailers become stable pseudonyms (`person-…`), native
    session ids `session-…`; transcript paths are dropped;
  - every node id is re-keyed, so nothing in the bundle can be matched to a node in your store;
  - vectors are refused — an embedding can be inverted back to approximate text.

  Pseudonyms are keyed BLAKE3 (48 bits shown) under a random per-share key, so they cannot be
  reversed by hashing a guess; `--share-key FILE` (owner-only, written once the export succeeds,
  a warning if others can read it) keeps them stable across shares to the same peer. Learned
  names are matched in any case and spacing, and a share whose names cannot be matched is
  refused rather than written. The manifest records the profile (`share-v1`) and what was
  removed, and both `export` and `import` print it with the one warning that matters: this is
  pattern-based, so a first name, a customer or a codename in prose survives. `--source` is
  written as given. Your own store is not touched.
- **Sealed to its recipients: `lore keygen`, `--encrypt-to`, `--identity`.** `lore keygen FILE`
  writes a post-quantum age identity (X-Wing: ML-KEM-768 + X25519; 0600, never overwritten)
  and prints the `age1pq1…` recipient to hand out. `lore export --encrypt-to` takes recipients
  or a file of them (a team list), and `lore import --identity` opens the result — standard age
  v1, so the `age` CLI (1.3+) can too. A wrong identity, a missing one, or a single flipped bit
  is refused before anything reaches the store. Classic `age1…` and `ssh-` keys are refused
  with a pointer to `lore keygen` (the ssh path would pull in `rsa`, RUSTSEC-2023-0071).
- **Release binaries can verify a signature and open a sealed bundle.** The archives, the
  Homebrew formula and the Docker image are built with `--features mcp,attest,encrypt`; an
  installed `lore attest verify` used to stop at exit 2, "this build has no signature support".
  All pure Rust — the static musl, air-gap build is unchanged — at +0.6 MB (7.8 → 8.4 MB,
  stripped, x86_64 Linux). `make install-mcp` builds the same set.

- **Which agent, and which model.** A memory built from more than one agent used to look like
  one agent's: every session was the same dot.
  - **The model is now read.** Each assistant turn records the model that wrote it — from the
    record itself for Claude Code, from the last context record for Codex, from the
    `> Model:` / `> Main model:` banner for aider — and each session lists the models it
    used with a turn count. Per turn, because a session can switch models part-way.
    Transcripts already indexed are skipped by an ordinary run, so reading their models takes
    `lore index --full`; until then the canvas says "model not recorded", not a guess.
  - **On the canvas**, sessions, turns and decisions wear a ring in their agent's colour and
    a session its two-letter badge; a row of agent chips is the legend and switches each
    agent's work off and on; the details panel and the event card name the agent and model.
  - **A hand-off** — a session that continues one run by a different agent — is drawn as a
    dashed, bright link.
  - **On the timeline**, the density bars are stacked by agent, and the Overview's running
    totals gain an Agents block: sessions and turns per agent, the models each ran, and the
    commits made while its sessions were open. That last number is *during*, not *by*: git
    records an author, not an agent.
  - `GET /v1/summary` and `GET /v1/history/context` return `agents`; `GET /v1/history`
    events carry `agent` and `model`; turn nodes carry `agent`, `role` and `model`
    attributes and session nodes `models`.

- **A timeline replay on the canvas.** A Timeline button opens a bar under the graph: a
  slider across the whole dated history with the events' density drawn over it, play / pause,
  step, and a speed. The canvas shows the graph *as of the moment the slider is on* — the
  last 15 to 500 commits, sessions, turns and decisions, each with the files and symbols it
  touched — and playing moves that moment forward one event at a time, with a ring on each
  node as it arrives. Scrubbing backward is the same thing in reverse.

  The replay can be cut to a **period**: the last 24 hours, 3, 7, 14 or 30 days — counted
  back from the newest event, so an old graph's "last 7 days" is not an empty week — or any
  two moments typed into from / to. The slider, the counter and playback then cover only
  that period.

  Behind it, `GET /v1/history` (every dated event, oldest first) and
  `GET /v1/history/frame?since=&until=&tail=&fanout=` (the graph as of a moment).

  *What it does not show:* the code itself changing. A file or symbol node carries the time
  `lore index` read it, not the commit that created it, so they appear in a frame as what an
  event touched and never as events of their own.
- **Commits carry their message, their size and their author.** `lore index` now records, per
  commit, the whole message (redacted, then cut to 4,000 bytes), how many files it changed, the
  first 40 of their paths — so a file the commit deleted is still named — and the lines added
  and removed, and links each commit to a `person` node for whoever wrote it — the author
  name as git has it; no email is read. "What has this person been changing" is now a walk
  from one node. Graphs indexed before this have none of it until `lore index` runs again,
  and everything that shows these numbers says so rather than printing zero.
- **A commit card on the canvas.** The commit under the replay's cursor — or any commit you
  click — gets a card beside its node: hash, author, date, subject, files changed and
  `+added −removed`. "More" adds the rest of the message and the first dozen paths. It is a
  summary on purpose; the diff itself is not shown. A commit's message and path list are sent
  only by `GET /v1/node/{id}`; graph, neighbor and frame responses leave them out.
- **The replay's running totals, in the Overview panel.** While the timeline is open the
  panel leads with what the period has covered up to the cursor: commits, files touched,
  lines added and removed, sessions, turns and decisions, the most changed files and who
  made the commits — from `GET /v1/history/context?since=&until=`.
- **The side panels resize.** Drag the inner edge of the details panel or the overview (or
  focus it and use the arrow keys; double-click to reset). The width is remembered.
- **The canvas says which build it is.** The logo and the version now sit beside the name in
  the header (hover for the features the binary was built with), from `GET /v1/version`.
  The logo is also the tab's icon.
- **Back and forward on the canvas.** Opening one node after another used to leave no way
  back to the one before. The header now has ← and → (also Alt+← / Alt+→) that step through
  the nodes you opened, re-open each one's panel, and center the view on it. Opening a node
  any other way drops whatever was ahead, as a browser does.
- **An Overview panel, and `GET /v1/summary` behind it.** How many nodes of each kind the
  graph holds and the most connected few of each — files, commits, symbols, sessions — each
  one a click away. It counts the whole store: the canvas boots with 400 nodes of a graph
  that may hold a hundred thousand, and its filter chips can only describe those 400.

### Fixed

- **A record written after a crash's torn WAL tail survives the next crash.** Replay stopped at a
  torn frame but left it on disk, and the log was appended after it, so the next replay, which
  stops at the same place, dropped everything written since. A read-write open now cuts the log
  back to its last intact record first.
- **A log whose write failed takes nothing more until the store is reopened.** A failed append
  could leave part of a frame on disk; a later append landed behind it, where no replay reaches.
  The log now refuses further appends after a failed write, and the reopen's replay settles it.
- **A question about a conversation is answered by the conversation, not by file names.** The
  exact-name pass gave every code atom matching *any one* word of a question the same score, so
  "what was the release checklist in main" returned eight `main.rs` tied at 0.280 above the turn
  that answered it. A name now scores by the share of the question's informative words it
  matches. Files read as their repo-relative path (`crates/c3/src/main.rs`) and symbols with
  their file, so eight `main.rs` are eight results, not one repeated.
- **Decisions are found sentence by sentence, and explanations are no longer decisions.** On a
  real 1,794-turn session the extractor went from 8 candidates (two of them decisions) to 6
  (all of them). "instead of", "rather than", "rejected" and "trade-off" no longer count on their
  own: they mostly explain. A commitment about a choice does ("I'll keep it rather than…"), and so
  does a reason followed by a choosing verb (", so I'll ungate it", "…, so I'll keep the
  committed one") — but not by a next step ("so I'll add a test", "so I'll check the logs"). Every
  sentence of a turn is checked (up to three decisions a turn), and table rows, code blocks,
  quotes, headings, questions and quoted phrases are skipped — the only decision a 1,239-turn
  dogfood store yielded was a markdown table row.
- **Windows paths read as typed.** Repos and files resolved to the verbatim `\\?\C:\…` form,
  which the brief's header printed and which did not prefix-match the `C:\…` paths transcripts
  record; the prefix is now dropped wherever the plain form means the same. Repo-relative paths
  are `/`-separated on every OS (`store::tests::canon_is_resolved_once_per_path` failed on
  Windows because they were not).
- **A read no longer creates the store it reads.** `lore intent classify`, `lore ask` and the
  other read commands, run where there is no store, answered from an empty one and left an empty
  `.lore/` behind; they now use a scratch directory that is removed when they exit.
- **The timeline replays further back.** `lore index` and `lore watch` keep the newest 2,000
  commits as Commit nodes (was 400, a few weeks of an active repo), and `--history N` sets it —
  `0` for all. Sessions are anchored against at least as many.

- **A transcript's encoding no longer costs it its memory.** A UTF-8 byte-order mark made the
  first record of a Claude Code or Codex file unparseable, and one invalid byte made an aider
  history — every session in the repo — fail to read at all. Both are now decoded leniently
  (a bad byte becomes U+FFFD in that turn only).
- **Lines that are not records are counted, not silently dropped.** `lore index` names each
  transcript with unreadable lines and the total, so a truncated or corrupted file shows up;
  a well-formed record of a type lore does not know is not counted against it.
- **A session is no longer titled with the local-command caveat.** The wrapped
  `<local-command-caveat>` form passed as the first user turn; it is now harness noise like
  the bare `Caveat:` one.
- **A summary no longer stops at "The 0."** A sentence ends at `.`, `!` or `?` followed by a
  space or the end of the text, not inside a version number or a file name.
- A skipped file's error now prints its whole cause chain.

- **A commit's file count no longer includes directories.** A tree diff reports every
  directory on the way down to a changed file as a change of its own, so a commit that
  touched `src/orders/wal.rs` was recorded as changing `src`, `src/orders` and the file:
  three paths, a count of three, and two of them folders. `files_changed` and
  `changed_paths` now hold files only. The file links on the graph were never affected.
  Counts already in a graph are corrected the next time `lore index` reads the repository.
- **The canvas header no longer wraps three deep.** The kind and agent chips have a line of
  their own under the controls; beside the search box they squeezed it to a few words.
- **A commit body reads as paragraphs in the card.** It is hard-wrapped at 72 columns for a
  terminal, and in a narrower card every line broke twice; plain paragraphs are now joined
  and wrapped once, while lists, indented blocks and trailers keep their lines.
- **Clicking a hub node no longer hangs the canvas.** `GET /v1/graph/neighbors` returned a
  node's whole neighborhood, and a repo node's is most of the graph — one click on this
  repository's took the canvas from 400 nodes to 5,982, and the layout, which compared every
  node with every other on every frame, stopped the page. The endpoint now takes `limit`
  (default 200, max 2000), keeps the most recently updated neighbors, and returns `total` so
  a part is never shown as the whole; the canvas asks for 150 per click and the panel says
  "150 of 5,981 neighbors on the canvas". The layout now cools to a stop instead of running
  forever, samples repulsion past a per-frame budget, and opens a neighborhood out from the
  node you clicked instead of on top of the center.

  *For anyone calling the endpoint:* a neighborhood larger than 200 is now cut to 200 unless
  you pass `limit`. `MemGraph::neighbors` and the MCP `memory.related` tool are unchanged.
- **The empty red bar under the canvas header is gone.** The error banner is `hidden` until
  there is something to say, but its `display: flex` overrode the attribute, so it showed
  permanently, empty, and its × did nothing.

## [0.3.0] — 2026-12-05

Everything since 0.2.0, in one release. Each part below says what it adds, newest first.

### The continuity pack, byte-identical whenever the graph is; and loregraph behind MCPdef

#### Changed

- **The continuity pack is now byte-identical whenever the graph is.** `ContextPack`
  carried `generated_ms: Utc::now()`, rendered into the brief's header as
  `· generated <ts>` at minute precision. Since the header is the *front* of the brief and a
  prompt cache is a prefix match, that invalidated a cached brief at every minute boundary —
  re-billing the whole prefix for a change that said nothing had happened. The field is now
  **`as_of_ms`**, the same watermark the `cursor` already carries, rendered as
  `· memory as of <ts>`: the brief changes when your memory changes and not before, which is
  exactly when a cached prefix should be invalidated.

  A second wall clock sat behind the `focus` section, which ranks through `ask::recall`: its
  recency term decayed against `now`, so two near-tied candidates could swap places purely
  because time had passed. The pack now ranks through the new **`ask::recall_at`** against the
  graph's own clock. **Live query paths are unchanged** — `lore ask`, `memory.search` and
  `GET /v1/search` still measure recency against the wall clock, where "recent" should mean
  recent to the person asking.

  *Breaking, for anyone reading the JSON:* `generated_ms` is gone; read `as_of_ms`. Its meaning
  differs — it is the state the pack reflects, not when it was produced. The rendered header
  says `memory as of` instead of `generated`, and omits the clause entirely for a scope with no
  memory rather than printing 1970.

  Pinned by `tests/continuity.rs::an_unchanged_graph_renders_a_byte_identical_pack_and_a_changed_one_does_not`
  (which also de-flakes the pre-existing determinism check next to it — it compared two briefs
  that agreed only while they fell inside the same minute) and by
  `ask::tests::the_recall_clock_is_a_real_input_so_the_context_pack_can_pin_it`.

#### Added

- **`examples/mcpdef/`: loregraph behind MCPdef**, the MCP gateway: only the memory tools
  you list pass, and every call goes to a hash-chained ledger that `mcpdef audit verify`
  checks. Two setups:
  - `mcpdef.toml`, on your own machine: register `mcpdef run --config mcpdef.toml` where
    you registered `lore mcp`, and MCPdef starts `lore mcp` itself;
  - `compose.yaml`, one memory for a team's agents: MCPdef serves Streamable HTTP on
    loopback, runs `lore mcp --read-only` on a graph mounted read-only, and refuses
    `memory.note`, the graph's writer staying where the transcripts are. Its image is
    MCPdef's with `lore` copied in, since loregraph speaks MCP over stdio.

  `examples/mcpdef/check.sh` runs both on a graph of the example sessions, and the
  quick start's MCP step names the gateway.
- **`docs/EFFICIENCY.md`** — the measured token/API cost model for the memory + judge + frontier
  stack, and **`examples/jev-tandem/measure.py`**, which reproduces every figure in it against
  your own graph.
- **`docs/JEV.md`** and **`docs/TANDEM.md`** — the System-1 judgment seam (Jev, `openjev`, `von`
  and any other server on the shared `POST /v1/systemone` protocol), and the guide to running it
  alongside OpenAI/Anthropic with Claude Code and Codex sessions feeding the graph.
  Runnable end to end in **`examples/jev-tandem/`**.
### `lore daemon`, and a fix to `lore serve`

**`lore daemon`** — one process owns the data dir, and clients are thin. Plus a security fix in
`lore serve` that is worth reading first if you have ever passed it a `--addr`.

#### Fixed — the daemon socket was briefly world-accessible, and two daemons could both claim it

Two races in `lore daemon`, both found in review of the daemon (added below).

`UnixListener::bind` created the socket under the process umask and the mode was corrected
immediately after. "Immediately" is not "atomically": under a permissive umask the socket existed
as `0777` first, and anything that connected in that window kept its connection after the mode
changed. The whole authorization model of this daemon is that one permission bit. The socket is now
created under a restricting `umask`, so it is `0600` from the instant it exists — measured, not
assumed: `the_socket_is_owner_only_from_the_instant_it_exists` starts the daemon under `umask 000`
and reads the mode the first moment the path resolves. It observes `0777` without the fix.

Claiming the socket path is three steps — is anything listening, remove what is not, bind — and two
daemons starting together could interleave them so that the loser removed the *winner's* live socket
and bound its own: two daemons, only one reachable, and in write mode the loser then died on redb's
exclusive lock and left its own socket as the new stale one. Reproduced at roughly 1 start in 30.
The three steps now happen under an exclusive `flock`, released as soon as the socket is bound — the
first cut held it for the daemon's life, which turned the second daemon's "already listening"
refusal into an indefinite hang.

#### Fixed — a non-ASCII key made `lore attest verify` abort instead of refuse

The hex decoder sliced its input `&str` by byte index, which panics when the index lands inside a
multi-byte character. `public_key` and `signature` come out of a document someone else wrote, so a
key of `"aéb"` — four bytes, even length, a split character — aborted the process with exit 101.
That says neither "the evidence is not what it claims" (1) nor "we could not check" (2), so the exit
contract went with it. Decoded over bytes now, and strictly: `from_str_radix` accepts a leading `+`,
which let `"+f"` decode as `0x0f`.

#### Fixed — a negative retention limit selected every dated node

An age is always greater than a negative number, so `Policy { max_age_ms: -1, .. }` planned a sweep
over everything in scope. `lore retention` already refused a negative `--max-age-days`; the library
API did not, and `Policy`'s fields are public. `sweep` now refuses before it reads the store.

#### Fixed — `--since` could be silently dropped when mixed with `--until-tag`

`lore export` guarded `--since-tag` against `--since` and `--until-tag` against `--until`, so
`--since 2026-01-01 --until-tag v2.0` parsed, took the tag branch, and discarded the date bound
without a word — an evidence bundle wider than the one asked for, whose manifest does not say so.
All four pairings are refused now, and the test covers the cross pairs that were missing.

#### Fixed — a deletion receipt could stop halfway and still look whole

Each receipt batch is durable before the next one starts, so a sink that failed on batch two of four
left a chain that verified and named a prefix of what had been deleted, indistinguishable afterwards
from a complete receipt for a smaller sweep. Receipts now carry the sweep's name and each batch's
position, and a terminal completion record is written only once every batch is durable: batch `2/4`
with no `4/4` is visibly short. Making a *retry* idempotent is not solved and is not solvable in an
append-only log; the markers make the duplication legible instead.

#### Fixed — `lore serve` would bind any address, unauthenticated

`--addr` accepted anything and the API routes have no authentication, so `--addr 0.0.0.0:7700`
published every decision and every hand-written note to whoever could reach the port. The doc
comment said it "binds loopback by default so it never listens on the network unasked", which was
true of the *default* and did nothing about the flag.

A non-loopback bind now **requires `--expose`**, and the refusal says why rather than only that. With
`--expose` it still warns on every start. The guard is on the address, not the default, so a typo in
an address cannot publish a graph.

#### Added — the daemon

```sh
lore daemon --data-dir .lore            # read-only: holds no lock, serves recall
lore daemon --allow-write --data-dir .lore
```

`lore ask` uses it automatically when one is running and falls back to opening the store when not —
silently, because a memory tool that stops working when a helper process is not running would be a
worse tool. A stale socket from a killed daemon is a fallback, not an error, and a fresh daemon
reclaims it.

**The transport is the authorization boundary.** A Unix socket inside the data dir, mode `0600`. That
is a check the kernel enforces, and it is the same one already protecting the redb file beside it. A
TCP port on loopback is not a boundary: every local process can connect, and a web page can be made
to. It also makes the air-gap claim structural — an `AF_UNIX` socket has no address the network can
route to, and a test asserts the daemon holds no socket outside the unix table.

**Read and mutate are separate grants.** Every request declares the capability it needs, and the
default is read alone: a daemon serving recall to a swarm of agents cannot be talked into writing.
Refusals happen before the store is touched, so a missing grant is never a partly-applied one. This
is deliberately coarse — it has no users and should not pretend to; the unit of trust is "who can
open this file".

**The lock trade, stated up front.** `--allow-write` holds redb's exclusive lock for the daemon's
life, so `lore index` cannot run against that data dir until it exits. Without it the daemon holds no
lock and an external writer indexes alongside, with clients seeing the result because a read-only
daemon refreshes a stale snapshot per request. Those are the two honest deployments; `lore daemon`
prints the trade when you choose the first.

#### Fixed — a bug in the daemon's own first cut

Connections were handled **serially**. One client holding an open-but-idle connection blocked every
other client, so a swarm of agents would have deadlocked after the first one connected — the exact
failure the daemon exists to prevent. Requests still queue on the store's mutex, which is intended
and correct; connections no longer queue on each other. Caught by a test that hung, and now pinned by
one that fails in ten seconds with the right diagnosis.

### Scoping a bundle by release

**Scope a bundle by release.** `lore export --since-tag v4.1 --until-tag v4.2` — the other half of
"by release or date range", and the way the question is actually asked.

#### Added

- **`--since-tag` / `--until-tag`** take any git rev-spec (a tag, a branch, a sha) and resolve it to
  the commit it names. Annotated tags are **peeled to their commit**, so the window is bounded by
  commit time rather than by the tagger's — usually close, occasionally not, and wrong in a way
  nobody would think to check.
- **`--repo`** says whose tags those are; defaults to the working directory.
- **`git::resolve_rev`** is the resolver, returning the oid, commit time and subject. The CLI prints
  each resolution (`v4.1 → a1b2c3d4 (the commit subject)`) so an operator can see which commits
  bounded the window rather than trusting a date they never saw.

#### A release range measures a different clock, and says so

`--since/--until` are dates on **ingest** time: "what did this store hold in Q1" — a question about
*our records*. `--since-tag/--until-tag` are on **content** time: "what was decided while 4.2 was
built" — a question about *the work*.

They give opposite answers for the case that matters. A decision made during the 4.2 window but
indexed months later belongs in "the decisions behind 4.2", and an ingest-time range would omit it —
which is exactly the material a reviewer asking about a release is looking for. So `RangeClock` is an
explicit part of `ExportOptions`, each flag pair names its clock in `--help`, and **mixing a date
bound with a tag bound is refused**: one window on two clocks is not a window.

A node with no usable timestamp under the chosen clock is excluded either way — a bundle claiming to
cover a window must not carry material that cannot be shown to be in it.

### Signed evidence

**Signed evidence.** A bundle can now carry a detached attestation — a small separate document saying
"the holder of this key asserts these exact bytes are what they exported, at this time" — and a
bundle can be scoped to a date range, which is how a compliance reviewer asks the question.

#### Added

- **`lore attest sign` / `lore attest verify`** and the `attest` module. Exit 0 verified, 1 refused,
  2 could not check.

  **Verification lives in this crate, not behind a licence.** An artifact only the vendor can check
  is not evidence, and a reviewer should not need our permission to disbelieve us. Behind a cargo
  feature so a local single-user install does not carry a signature library it never calls;
  `ed25519-dalek` is pure Rust (curve25519, no C), so enabling it keeps the air-gap promise.

  Signing sits alongside it for a reason worth stating: putting the signer behind the paid layer
  would mean an air-gapped shop cannot attest to its **own** graph without a licence, which is the
  opposite of who this project is for. What a paid layer sells around this is the managed key, the
  rotation and issuance discipline, and the auditor-ready pack — not the ed25519 call.

- **`lore export --since / --until`** (`YYYY-MM-DD`, UTC). Ranges are on **ingest** time — what we
  learned in that window — so an old transcript indexed during it belongs in the answer. `--until`
  includes its own day; a range that silently excluded it would produce a bundle missing what was
  asked for and nobody would notice until they compared counts. An inverted or unparseable range is
  an error, not an empty bundle.

  Memory whose ingest time cannot be established is **excluded** from a ranged export. A bundle
  claiming to cover a window must not carry material that cannot be shown to be in it.

#### Two digests, because there are two different questions

*"Are these the bytes that were signed?"* is what the signature answers, over the whole file.
*"Can I re-derive this from the source graph?"* is different, and the honest answer is **the body,
yes; the file, no** — the manifest carries `created_ms`, which legitimately moves, which is why the
determinism test has always compared bodies. So the attestation records both digests: one over
everything, one over the record stream. Both are inside the signed message, so neither can be altered
alone.

A signature over re-derivable bytes would not pin *when* the claim was made; a re-derivation without
a signature would not say *who* made it. Neither substitutes for the other.

#### What the tool says it has not established

- **Without `--key`, a verify shows only that the file is internally consistent** — which anyone can
  arrange for any bytes with a key generated a moment ago. The tool prints that on every keyless run
  rather than letting `OK` imply more.
- **Without the `attest` feature, a build cannot check a signature at all**, so it exits 2 and says
  so. It will still compare digests, which catches corruption in transit and *not* tampering — an
  attacker who rewrites a bundle rewrites its digests too. Named `check_digests_only` so that cannot
  be misread.
- **Exit 2 is never a refusal.** An unreadable file or an unusable attestation is "could not check".
  Reporting those as 1 would tell a reviewer their artifact had been tampered with, and tell a
  pipeline to raise a security incident over a bad path.

#### Fixed

- **`lore attest verify` exited 1 on an unreadable file** in the first cut of this change — the
  `anyhow` path turns any returned error into exit 1, which collapses "could not check" into "this
  evidence is not what it claims". Caught by the test that asserts the code is exactly 2.

### Need-to-know scoping, filtered before ranking

**Need-to-know scoping, filtered before ranking.** Recall can now be run through a *lens* — a
visibility filter threaded into candidate generation and into the score components themselves, not
applied to the results afterwards.

#### Added

- **`lens::Lens`** and **`ask::recall_with_lens`**. A lens grants a set of scopes, read from a node's
  `scope` attribute (an attribute rather than a new field, so a graph exported from a scoped
  deployment stays readable by one that has never heard of scopes).

  `Unscoped::Visible` is the default, because every graph in existence is unlabelled and the
  alternative shows such a caller nothing. `hiding_unscoped()` is the closed policy for a deployment
  that has labelled its graph and wants anything unlabelled to fail closed. Scope matching is exact
  and case-sensitive: `payments` must not grant `payments-legal`, because the wider grant is the one
  nobody notices.

#### Why a post-filter is not the same thing

Dropping forbidden rows from the final list is the obvious implementation, and it leaks in four ways
that have nothing to do with the rows returned:

1. **Top-k slots.** A forbidden node that out-scores a permitted one consumes a slot; filter
   afterwards and the caller silently gets `k-1` rows.
2. **Graph expansion.** Recall expands its strongest seeds one hop, so a forbidden seed pulls in
   permitted neighbours nothing else would have surfaced — and their scores are derived from the
   forbidden seed's.
3. **Centrality.** The prior is `ln(1+degree)`, and degree counted edges to nodes the caller cannot
   see. Two callers reading the same permitted decision got different scores for it, and the
   difference measured how much hidden material links to it. `MemGraph::degree_where` fixes it.
4. **Corpus statistics.** BM25's IDF is a function of the document count and per-term document
   frequency, and its length normalisation divides by the corpus average. All three ranged over
   every node, so a permitted node's score encoded the shape of the forbidden corpus.

(3) and (4) are the ones a post-filter cannot repair at all: by the time it runs, the surviving
number is already wrong.

- **The freshness redirect never hands back a hidden superseder.** Recall redirects a superseded node
  to the decision that replaced it, and it is the *superseder's content* that gets returned — the
  most direct leak available. When the replacement is hidden the original stands, un-redirected. That
  has a cost worth naming: such a caller can act on a decision that has since been replaced.
  Withholding the original instead would hide a memory they are entitled to in order to conceal one
  they are not, which is a worse trade. Need-to-know means some callers hold a staler picture, not
  none.

- **The candidate pool widens under a restricted lens.** The pool is filled from the index and *then*
  filtered, so hidden vectors occupy slots in it and a caller whose nearest neighbours are all
  invisible would get few candidates even with permitted material just below. Widening does not
  eliminate that — the pool is finite, and in the worst case every vector in it is hidden, which
  scoping cannot fix and this does not pretend to.

#### The free tool pays nothing

`Lens::unrestricted()` is the default everywhere, `recall_with_plan` delegates to it, and every
filter short-circuits on a bool — so the local single-user read runs the code it always did, with no
set lookups and no second degree walk. A test asserts the two entry points return byte-identical
scores.

#### Tests

`tests/scoping.rs` states the property as a **differential against a graph the hidden node was never
in**, rather than as "the two lenses agree on the rows they share" — which is weaker and is *false*
by design, since a privileged caller's centrality prior legitimately counts the hidden node's edges.
Each of the two score fixes was reverted in turn to confirm the differential catches it.

### Retention

**Retention.** Deletion is the primitive (below); this is the policy over it. Contractual
retention — "memory older than N months is deleted" — needs a scheduled, reproducible sweep rather
than someone running `lore forget` in a loop.

#### Added

- **`lore retention --max-age-days N`** and the `retention` module behind it. Plans first, sweeps
  second: `--dry-run` reads from a read-only snapshot so inspecting never takes the write lock, and
  a real sweep requires `--yes`, exactly like `lore forget`.

- **`--clock held|content`, because "older than N days" is two different rules.** A node carries
  unrelated times, a distinction `Node` already documented: `ingested_ms` is when this store wrote
  it, `last_updated_ms` is when the thing it describes happened. They disagree whenever an old
  transcript is indexed late — held for a day, describing something from last year.

  A contractual clause almost always means how long we have **held** the data ("deleted twelve
  months after receipt"), so `held` is the default. `content` is the literal reading of "delete
  memory about anything older than a year", and it has a consequence worth knowing before choosing
  it: indexing an old transcript can make it immediately expired, so the sweep removes memory the
  same day it was learned. Picking one silently is the kind of thing discovered in a deal, so the
  policy names its clock and the CLI prints which one it used.

- **Hand-written notes are spared by default.** A derived node is re-created by `lore index --full`
  over the same transcript; a note is the one class **nothing can rebuild**. Sweeping those on a
  schedule destroys the only copy, so it takes `--include-notes`, and the CLI reports how many were
  skipped rather than leaving an operator to assume a sweep was exhaustive.

- **Nodes of unknowable age are kept, and counted.** A row written before `ingested_ms` existed can
  have no computable age. Both answers are wrong in a different direction — keeping risks holding
  data past a limit, sweeping risks deleting memory well inside it — so neither is silent: the
  default keeps them and reports the count, and `--sweep-undated` is the explicit other choice.
  Note that `ingested_ms: 0` means "written before this field existed", not "written at the epoch";
  reading it as a timestamp would make every legacy row infinitely old and sweep the lot.

- **`--kind` filters the sweep**, because retention is rarely uniform: transcripts may age out while
  the code graph, a derived view of a repo that still exists, need not. An unknown kind is an error
  rather than an ignored argument — silently dropping the filter would widen the sweep to every
  kind, which is the opposite of what was asked and is destructive.

- **`NodeKind::ALL` and `NodeKind::from_tag`** — the inverse of `tag()`, defined *through* it so the
  two cannot drift, with an exhaustive match that fails to compile if a variant is added without
  being registered.

#### What a sweep does not do, stated rather than discovered

- **It does not cascade.** Each node is judged on its own age, so sweeping a session whose turns are
  newer leaves those turns without their session edge. That is not corruption — an edge is live iff
  both endpoints are — and it is the honest reading of an age rule. Deleting a whole subtree is
  *scope teardown*, a different operation keyed on provenance, and it is not this.
- **It does not reach exports.** A bundle already written is a copy. Deletion governs the system of
  record; `lore retention` says so where an operator meets it rather than letting them infer that a
  sweep recalled anything.
- **A plan is reproducible byte for byte** — expired ids are sorted, because `nodes` is a `HashMap`
  whose iteration order is reseeded per process, and a retention report an auditor cannot re-derive
  is not evidence.
- **A sweep that removes nothing writes nothing.** A scheduled job runs on a timer and most runs
  have nothing to do; if each took the write lock, retention would cost most when it was working.

### Deletion

**Deletion.** The first Year-1 substrate item (`STRATEGY-2026-2029.md` C2): memory can now be
removed — permanently, from every structure that could bring it back. This is the architectural
prerequisite the three-year plan calls out, not a feature: retention sweeps, erasure requests and
deletion receipts all sit on top of it, and until now the graph was append-only by construction.

It also closes an existing bug-class with no previous remedy: **a secret that slipped past
redaction could not be removed from a graph at all.**

#### Added

- **`Store::forget(id)`** and **`lore forget <id>`** — drop a node, its vector and its incident
  edges, durably. `--dry-run` shows what would go (from a read-only snapshot, so it never takes the
  write lock), and a real delete requires `--yes`.

  The CLI says which kind of node it is, because the two cases differ in a way that matters: a
  hand-written note is **irreplaceable** (no re-index can rebuild it), while a derived node will be
  **re-created** by `lore index --full` over the same transcript. For a leaked secret, deleting here
  is necessary and not sufficient — fix the source too. That limit is stated in the CLI output, in
  the API docs and in OPERATIONS.md rather than left to be discovered.

- **`MemGraph::forget_node`** — cleans all seven structures a node touches: `nodes`, the inverted
  label index, `edge_keys`, `adj` (on *both* endpoints of each incident edge), the petgraph node,
  the supersession map, and returns the incident edges so their durable rows go too. An edge row
  names a `from` and a `to`, so an edge touching a forgotten node is still that node's data.

- **`MemGraph::live_edges()`** — the rule that keeps a forgotten node from leaking through a bulk
  `edges` scan: **an edge is live iff both of its endpoints are.** Both checkpoint paths apply it,
  the incremental one and the full rewrite. The full rewrite is the easy one to miss: `edges` is
  never compacted, so a `lore index --full` that iterated it raw would write the dropped entries
  back, and the tombstones that removed them belong to the session that did the forgetting. A
  reopen hides the damage — rehydration refuses an edge with a missing endpoint — so memory reads
  correctly while the bytes on disk contradict `ARCHITECTURE.md` §9.2. `tests/forget.rs` reads the
  raw `edges` table rather than the rehydrated graph, because that claim is about the bytes.

- **`VectorIndex::remove`**, with genuinely different implementations per backend. Brute force
  `swap_remove`s and fixes up the moved entry's slot, so the memory is reclaimed. HNSW *cannot*
  remove a slot — its neighbour lists reference slots by index — so it zeroes the vector and records
  the slot as deleted; search skips it and the checkpoint never writes it. **Zeroing is what makes
  that an erasure rather than a filter**: a soft delete that left the floats in place would satisfy
  search but not the reason anyone asked to delete them.

  A rebuild is the one place the slot *can* be reclaimed, because the index is constructed from
  scratch — so HNSW's rebuild now skips the deleted slots, making it a compaction. That is also the
  only correct behaviour: a rebuild that re-inserted every entry would bring each forgotten id back
  as a *live* one holding a zeroed vector, reachable from `search` and written to the vector table
  by the next checkpoint. The trigger says nothing about deletion — upserting an existing id with a
  changed vector (a re-embed, or a carried vector from a merge) rebuilds the graph — which is
  exactly why the first round of deletion tests walked past it.

- **`tests/forget.rs`** — the gate `STRATEGY-2026-2029.md` §5 gate 6 demands: delete → checkpoint →
  **reopen** → still gone, asserted against the node table, the vector table, the incident edges,
  the label index, the adjacency index and recall itself. Plus a crash case (forget, no checkpoint,
  reopen) and a test that a post-delete no-op checkpoint is still free. Green under the default
  build **and** `--features index-hnsw`.

#### Changed

- **The delta checkpoint can now delete.** `Dirty` carries `deleted_nodes` / `deleted_edges`, and
  `save()` issues `remove()` for them in the same write transaction as the inserts, *after* them —
  so a key both written and forgotten in one session ends up gone. `Dirty::is_empty` counts them, or
  a checkpoint whose only work is deletion would not run and the rows would stay.
- **`Dirty::clear` clears them too.** Left behind, `is_empty()` never returns true again and every
  later no-op refresh opens a write transaction — quietly costing the "a refresh that changed
  nothing is free" property that makes `lore index` viable from a hook. Pinned by a test.
- **`WalRecord::Forget`** (WAL tag 3) — deletion is a journalled record because a kill between the
  memory mutation and the checkpoint would otherwise replay the original insert and resurrect the
  node. An older binary reading a newer WAL returns `None` for the tag, which replay counts as an
  unreadable record rather than silently dropping a deletion.
- A dirty edge index whose endpoint has since been forgotten is skipped at write time rather than
  written, which is the same live-edge rule applied at the durable boundary.
- `VectorIndex::entries()` returns an iterator of references rather than a slice, so the HNSW
  backend can filter forgotten slots. Still zero-copy — nothing clones a vector.

#### Fixed

- **A closed stdout reader is no longer a panic.** Piping any `println!`-heavy subcommand into a
  reader that exits first — `lore intent status | head -3`, `lore ask … | head -2`,
  `lore context --repo . | head -5`, a `less` quit on the first page — printed
  `failed printing to stdout: Broken pipe (os error 32)`, a full backtrace and a non-zero exit.
  Rust sets `SIGPIPE` to `SIG_IGN` before `main`, so the write returns `EPIPE` and `println!`
  panics on it; nothing was wrong with loregraph, but it read like a crash in it.

  Fixed once at the process boundary, not per subcommand: the new **`lore::out`** module writes
  human output through a locked `io::stdout()` and *classifies* the error instead of panicking.
  The first `BrokenPipe` latches stdout closed — later writes are no-ops — and `main`, now
  returning `ExitCode`, exits **0** silently, the way `head` itself does. A stdout error that is
  *not* a closed pipe is still reported on stderr and still exits non-zero, and a real command
  error still prints `Error: …` exactly as `fn main() -> anyhow::Result<()>` did.

  **Not** the other available fix: restoring the default disposition with
  `libc::signal(SIGPIPE, SIG_DFL)` would add `libc` — a C-bindings crate — to the default build,
  against the ZERO ML / network / C dependency invariant (PLAN.md §7). The dependency posture is
  worth more than the shorter patch. **No new dependency; no subcommand's normal output changed.**

  `lore mcp` keeps its stdout behaviour unchanged (there stdout is the JSON-RPC transport, owned
  by rmcp), as does `lore export`'s bundle writer; a closed reader on either still exits 0, via
  `out::is_broken_pipe` on the error that surfaces. Pinned by `tests/broken_pipe.rs`, which hands
  the real binary a pipe whose read end is already closed, and by unit tests in `src/out.rs`.

#### Notes on posture

- **Deletion is the primitive the rest builds on.** Retention sweeps (above) and the deletion
  receipts in `ee` sit on top of it; this part describes the primitive alone.
- **Deletion governs this store.** It does not reach a transcript on disk, a repo in git, or a
  bundle someone already holds — the same honesty the bundle manifest carries about exports being
  copies.

## [0.2.0] — 2026-09-22

> **Tagged via a release candidate.** `loregraph-oss-v0.2.0-rc.1` went first — on purpose: the
> previous tag was `loregraph-oss-v0.1.0` (0.1.1 shipped without one), so the release pipeline had
> not been exercised for two versions, and the workflow gates crates.io and the Homebrew formula on
> non-pre-release tags. Both syncs ran green: `v0.2.0` followed on the same commit, and 0.2.0 is on
> crates.io and in the Homebrew formula.

The **judgment seam**: recall can now be ranked for the *kind of question being asked*, and the
classification behind that can come from a locally-trained head or from an external typed-judgment
model. See [PLAN.md](./PLAN.md) §5.4 and [ARCHITECTURE.md](./ARCHITECTURE.md) §7.1.

Nothing in this release changes the default behaviour of `lore ask`, the on-disk graph, or the
dependency graph of the default build. Routing is **opt-in** until its recall@k is measured.

### Added

- **A provider-agnostic contract for typed judgments** (`src/systemone.rs`). Three question
  primitives — `Noul` (yes/no → a probability), `Choice` (one of N declared options →
  the option, a probability per option, and a confidence) and `Score` (ordered, described levels
  → a possibly-fractional level) — plus the object-safe `SystemOne` trait a provider implements.

  A System-1 model answers a typed question with a calibrated probability in ~70–500 ms instead
  of generating text, which makes per-query and per-candidate judgment affordable where an
  autoregressive call is not.

  `build_request` / `parse_response` are **pure and always compiled**, and are unit-tested for
  all three primitives with no key and no network — the same split the `byo-llm` extractor uses.
  Parsing is lenient in the house style for third-party formats: a missing `type` is inferred
  from the fields present, and one unparseable answer is skipped rather than failing the batch.

- **One client for the whole System-1 server family**, behind `--features systemone`. The
  `POST /v1/systemone` protocol is implemented by the hosted service (**Jev**,
  [typesafe.ai](https://typesafe.ai)) and by a family of independent, self-hostable servers, and
  the same build reaches all of them. `ProviderKind` is a **preset registry, not a dialect
  layer** — it carries only the default endpoint, the default model id, and whether a key is
  wanted, and a test pins that the request bytes are identical across providers.

  | `LORE_SYSTEMONE_PROVIDER` | Default endpoint | Key | Default model |
  |---|---|---|---|
  | `jev` (hosted) | `https://api.typesafe.ai/v1/systemone` | **required** | `jev-latest` |
  | `openjev` (self-hosted) | `http://127.0.0.1:8080/v1/systemone` | optional | `openjev-latest` |
  | `von` (self-hosted) | `http://127.0.0.1:8000/v1/systemone` | none | `von-1.0.0` |
  | anything else | *set `LORE_SYSTEMONE_ENDPOINT`* | as the server wants | *set `LORE_SYSTEMONE_MODEL`* |

  A server with no preset is not second-class: it is how every other wire-compatible
  implementation is reached, and it receives the same request. Four behaviours make that work,
  each of which was a real failure mode rather than a hypothetical:

  - **A key is no longer the on-switch.** Only the hosted provider requires one; a local `von`
    takes none, so keying activation to a credential made every self-hosted server unreachable.
    Activation is now "provider, endpoint **or** key is set", and `Authorization` is sent only
    when a key exists — a keyless server can reject a token it cannot validate.
  - **A bare base URL works.** `http://localhost:8000` gets `/v1/systemone` appended; an
    already-complete path, including behind a gateway prefix, is left alone.
  - **A local endpoint bypasses `HTTP(S)_PROXY`.** `localhost` is not implicitly proxy-exempt, so
    in any proxied environment a request to a self-hosted server would otherwise be handed to a
    proxy that cannot route it.
  - **Divergent response shapes parse.** `choice` probabilities as an object *or* a positional
    array (labelled by the question's declared option order); `score` probabilities as an array
    *or* an index-keyed object ordered numerically, so `"10"` does not sort before `"2"`; and a
    `noul` `confidence` the server reports now wins over the derived `|p−0.5|·2` stand-in, since
    the server knows its own calibration.

  Provider **detection** reads the project name out of the endpoint host and deliberately
  **never a port**: reading `:8000` as one project would send its model id to whatever happened
  to be listening, so an unrecognized endpoint is `Custom`, which supplies no defaults and
  produces an actionable error instead of a silently wrong request.

  Servers implementing the Choice/Score/Noul *idea* over a different API (encoder classifiers,
  logit readers, MLX/schema-based tools) are **not** reachable through this client and are not
  claimed to be; each would need its own `SystemOne` impl.

- **The portable bundle — `lore export` / `lore import`** (`src/bundle.rs`). A memory graph can
  now leave the machine as **one file** you hand someone, rather than a directory copy that is
  byte-level, version-locked and impossible to merge. See [PLAN.md](./PLAN.md) §5.5.

  - **Merging is an upsert, not a reconciliation.** Node identity is `blake3(kind ‖ identity)`,
    so the graph is a set of content-addressed facts. Importing the same bundle twice changes
    nothing; two people's graphs join by union; two contradictory decisions produce two nodes and
    the existing `Supersedes` machinery settles them. There is no merge conflict to get wrong.
  - **Two scopes.** `all` carries the working graph, so a recipient gets memory that *performs*.
    `authored` carries only what no re-index could ever rebuild — manual `memory.note` entries,
    the intent labels, and the trained head — which on the demo fixture is 3 KB against 108 KB.
  - **Embeddings are rebased, not trusted.** A vector means nothing outside its own embedder, so
    by default a bundle records *which* nodes had one and the importer recomputes with its own
    embedder. `--with-vectors` carries values for the same-embedder case (a backup, a second
    machine of your own), and import discards a foreign embedder's values rather than failing.
    A trained head installs only under a matching embedder, else it is skipped with a pointer to
    `lore intent train`, which re-fits from the imported labels in milliseconds.
  - **Inspect before trusting.** `--dry-run` prints the manifest, the sender's stated attribution
    (a claim, never verified), how many nodes are genuinely new versus already known, and the
    vector work that would happen — from a read-only snapshot, so it runs while an agent is using
    the graph. `--graph-only` takes the graph without adopting the sender's labels or head.
  - **Format:** JSONL, manifest on line 1, one record per line after. It carries **its own**
    version, independent of the store's on-disk format, because an artifact people send each
    other needs a compatibility promise that does not move with the store's internals. A newer
    bundle is refused with advice rather than half-read; a corrupt body line is counted and
    reported, never silently dropped.
  - Human output goes to **stderr** and the bundle to stdout, so `lore export | lore import`
    works over a pipe or an ssh hop — pinned by a test, since one stray `println!` would corrupt
    every piped bundle.

- `Store::merge_records` / `Store::preview_merge` / `MergeStats`, and `store::is_manual_note` is
  now public — it is the line an export draws between derived and irreplaceable.

  A bundle's record stream is **deterministic** — nodes sorted by id, edges by `(from, to, kind)` —
  so two exports of an unchanged graph are byte-identical. A diff of two bundles shows what changed
  in the graph rather than what changed in a hash seed, and it is the precondition for ever signing
  one as an evidence artifact.

- **`lore intent status --probe`** — one real request to the configured server, reporting the
  model id it answered as. The first thing to run after pointing at a self-hosted server, and
  the only check a unit test cannot perform.

- **`tests/systemone_server.rs`** — the client driven over a **real socket** against a stub
  server built on `std::net::TcpListener` (no HTTP-server dependency added to a crate whose
  posture is a lean default build). Covers keyless calls, bearer auth, the divergent response
  shapes, structured state, the probe, and a dead endpoint.

- **Intent routing** (`src/intent.rs`). Seven intents — `decision`, `implementation`,
  `provenance`, `timeline`, `continuity`, `code_lookup`, `exploratory` — each with a
  `RetrievalPlan`: fusion weights, a per-kind bias, the candidate-pool size, and how many
  semantic seeds get expanded. `ask::recall_with_plan` scores through a plan;
  `ask::recall` is now a thin wrapper that passes `RetrievalPlan::baseline()`.

  A plan **biases, it does not filter**: `kind_bias` multiplies the existing per-kind priors
  (PLAN.md §5.3 R1) rather than replacing them, so an intent can re-order the candidates the
  baseline found but never conjure one it scored at zero.

- **The onboard head** — a multinomial logistic-regression classifier over the store's own
  256-dim query embeddings, trained on **your own** labelled queries. Pure Rust, no new
  dependency, fits a few dozen labels in single-digit milliseconds, runs air-gapped. It records
  the embedder id and width it was trained under and refuses to predict against a different one,
  the same guard the store applies to its `vectors` table.

- **`lore intent`** — `status` (which tiers are live, what the head was trained on),
  `classify` (the winning intent, the tier that decided, the plan it implies, and what the
  deterministic floor would have said), `label` (append a training label) and `train`
  (fit and write the head; `--dry-run` reports the fit without writing).

- **`lore ask --intent <i>`** to force a plan, and two optional fields on `RecallResult` —
  `intent` and `routed_by` — that record which intent a result was ranked for and which tier
  decided. Both are **omitted** on the baseline path, so `lore ask --json` and `GET /v1/search`
  return the same three top-level keys they always have.

- `Store::embedder_id()` / `Store::embedder_dim()`, so a model trained against a store's
  embeddings can be pinned to them.

### Changed

- **The cargo feature is `systemone`, not `typesafe`.** The protocol is not one vendor's, and a
  feature named after one was wrong once the self-hosted servers were in scope. `typesafe` is
  kept as a deprecated alias that enables `systemone`, so an existing invocation still works.
- `JevConfig` → `SystemOneConfig` (now carrying `provider` and an **optional** `api_key`), and
  `JevClient` → `SystemOneClient`. `JEV_ENDPOINT` / `JEV_DEFAULT_MODEL` remain, joined by the
  per-provider constants.
- `Ask::state` is a `serde_json::Value` rather than a `String`: the protocol takes structured
  program state as well as text, and the servers rely on it. `Ask::new("…")` is unchanged;
  `Ask::with_state(json!({…}))` is the structured form.
- `Answer::Noul` carries `reported_confidence: Option<f32>`.
- The recall scoring constants that were inline in `ask::recall` are now
  `intent::FusionWeights::BASELINE`. The values are unchanged, and a test compares `recall` and
  `recall_with_plan(baseline)` hit-for-hit and score-for-score on several queries, so the
  default ranking is pinned rather than assumed.
- `centrality_prior` takes its weight from the plan (a timeline query zeroes it, so a
  high-degree hub is not mistaken for something recent) and short-circuits when it is zero.

### Notes on posture

- **Default-off.** Routing runs only with `LORE_INTENT_ROUTING=1` or an explicit `--intent`.
  With it off, no classifier runs, no key is read and no extra vector is embedded. Turning it on
  by default is gated on publishing recall@k per intent (PLAN.md §5.4 J7).
- **The floor is deterministic and cannot fail.** Tier order is provider → onboard head → cue
  heuristic, each gated at a confidence threshold (default 0.6). A provider that is absent,
  slow, unauthorized, or that returns an unknown class costs a `debug` line; the heuristic
  always answers, and its worst answer runs the baseline plan.
- **The air-gap default is intact.** `systemone` is opt-in and reuses the `reqwest` dependency
  `byo-llm` already carries. Built without the feature, `systemone::from_env()` returns `None`
  whatever the environment says. Widening from one vendor to a family of self-hostable servers
  does not weaken this — a `von` or `openjev` container inside the perimeter is a judgment
  provider an air-gapped shop can actually run.
- **No on-disk format change.** The head and the labels are files under `<data_dir>/intent/`,
  not redb tables, so a store written by 0.1.1 opens unchanged.

### Still to come in this line

`J4` feedback capture (a caller's actual evidence use becomes a label, closing the finetune loop
without hand-labelling), `J5` evidence re-ranking via a `score` fan-out, `J6` a `noul` gate in
front of the `byo-llm` extractor, and `J7` the measurement that gates routing-on-by-default.

## [0.1.1] — 2026-06-30

The PoC/MVP core slice: Claude Code · Codex · aider transcript ingest, repo crunch with
commit provenance, the redb + WAL durable graph, the embedded canvas, the stdio MCP memory
server, the continuity brief, and `index` / `serve` / `ask` / `context` / `watch` /
`install-hooks` / `mcp` / `doctor`.
