//! Continuity: the incremental feed, the delta checkpoint, swarm access, and the context pack.
//!
//! The four failures `ARCHITECTURE.md` §9 exists to close, each pinned to a test:
//! history is not re-scanned, a checkpoint is not a full rewrite, several agents can read one
//! store (and still record notes), and a resuming session gets a budgeted delta instead of the
//! whole brief again.

use std::io::Write;
use std::path::{Path, PathBuf};

use lore::context::{self, ContextRequest};
use lore::ingest::claude_code::ClaudeCode;
use lore::store::{Access, FeedOutcome, Store};

/// One Claude Code JSONL record.
fn user_line(text: &str, ts: &str) -> String {
    format!(
        r#"{{"type":"user","timestamp":"{ts}","cwd":"/repo","version":"2.1.195","message":{{"role":"user","content":{}}}}}"#,
        serde_json::to_string(text).unwrap()
    )
}

fn assistant_line(text: &str, ts: &str, file: &str) -> String {
    format!(
        r#"{{"type":"assistant","timestamp":"{ts}","cwd":"/repo","message":{{"role":"assistant","content":[{{"type":"text","text":{}}},{{"type":"tool_use","name":"Edit","input":{{"file_path":"{file}"}}}}]}}}}"#,
        serde_json::to_string(text).unwrap()
    )
}

fn append(path: &Path, lines: &[String]) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    for l in lines {
        writeln!(f, "{l}").unwrap();
    }
    f.flush().unwrap();
}

fn transcript(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(format!("{name}.jsonl"));
    append(
        &p,
        &[
            user_line("let's pick a storage engine", "2026-05-02T14:11:00Z"),
            assistant_line(
                "We'll use redb for the durable store because it is pure Rust and ACID.",
                "2026-05-02T14:12:00Z",
                "src/store.rs",
            ),
        ],
    );
    p
}

#[test]
fn a_grown_transcript_is_tailed_and_an_unchanged_one_is_never_read_again() {
    let work = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let path = transcript(work.path(), "session-a");

    let (nodes_after_first, nodes_after_skip);
    {
        let mut store = Store::open(data.path()).unwrap();
        let first = store.feed(&ClaudeCode, &path, false, |_| {}).unwrap();
        assert_eq!(first, FeedOutcome::Ingested { turns: 2, incremental: false, unreadable: 0 });
        nodes_after_first = store.graph.node_count();

        // Nothing changed on disk: the second run must not parse, embed, or upsert anything.
        let second = store.feed(&ClaudeCode, &path, false, |_| {}).unwrap();
        assert_eq!(second, FeedOutcome::Skipped, "an unchanged transcript is skipped outright");
        nodes_after_skip = store.graph.node_count();
        assert_eq!(nodes_after_skip, nodes_after_first);
        store.save().unwrap();
    }

    // The cursor is durable, so a *new process* skips it too — which is what makes a
    // per-session hook affordable.
    {
        let mut store = Store::open(data.path()).unwrap();
        assert_eq!(store.cursor_count(), 1, "the cursor survived the checkpoint");
        assert_eq!(store.feed(&ClaudeCode, &path, false, |_| {}).unwrap(), FeedOutcome::Skipped);

        // Now the agent says two more things. Only those two are read.
        append(
            &path,
            &[
                user_line("actually, what about sled?", "2026-05-02T15:00:00Z"),
                assistant_line(
                    "No — we use redb instead of sled, because sled is unmaintained.",
                    "2026-05-02T15:01:00Z",
                    "src/store.rs",
                ),
            ],
        );
        let third = store.feed(&ClaudeCode, &path, false, |_| {}).unwrap();
        assert_eq!(
            third,
            FeedOutcome::Ingested { turns: 2, incremental: true, unreadable: 0 },
            "only the two new turns are parsed, not all four"
        );

        // Turn identity is `session:index:hash`, so continuing the absolute index means the
        // tail adds new turns rather than forking the ones already ingested.
        let turns = store
            .graph
            .nodes
            .values()
            .filter(|n| n.kind == lore::model::NodeKind::Turn)
            .count();
        assert_eq!(turns, 4, "four turns total, no duplicates from the resume");
        store.save().unwrap();
    }

    // A full re-read of the same file must land on exactly the same graph (idempotence is what
    // lets the cursor be conservative).
    {
        let mut store = Store::open(data.path()).unwrap();
        let before = store.graph.node_count();
        assert!(matches!(
            store.feed(&ClaudeCode, &path, true, |_| {}).unwrap(),
            FeedOutcome::Ingested { turns: 4, incremental: false, unreadable: 0 }
        ));
        assert_eq!(store.graph.node_count(), before, "--full re-read adds nothing new");
    }
}

#[test]
fn a_half_written_record_is_held_back_until_it_is_complete() {
    let work = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let path = transcript(work.path(), "live");

    let mut store = Store::open(data.path()).unwrap();
    store.feed(&ClaudeCode, &path, false, |_| {}).unwrap();

    // The agent is mid-write: a record with no trailing newline.
    {
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        write!(f, "{}", &user_line("half a thou", "2026-05-02T16:00:00Z")[..40]).unwrap();
    }
    let outcome = store.feed(&ClaudeCode, &path, false, |_| {}).unwrap();
    assert_eq!(
        outcome,
        FeedOutcome::Ingested { turns: 0, incremental: true, unreadable: 0 },
        "the partial record is not parsed"
    );

    // It completes; now it is read exactly once, in full.
    {
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        let line = user_line("half a thou", "2026-05-02T16:00:00Z");
        writeln!(f, "{}", &line[40..]).unwrap();
    }
    let outcome = store.feed(&ClaudeCode, &path, false, |_| {}).unwrap();
    assert_eq!(outcome, FeedOutcome::Ingested { turns: 1, incremental: true, unreadable: 0 });
}

#[test]
fn a_delta_checkpoint_persists_the_new_without_losing_the_old() {
    let work = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let path = transcript(work.path(), "session-b");

    let baseline;
    {
        let mut store = Store::open(data.path()).unwrap();
        store.feed(&ClaudeCode, &path, false, |_| {}).unwrap();
        store.save().unwrap();
        baseline = store.graph.node_count();
    }
    {
        // A note is one node + one vector. The checkpoint after it writes those, not the graph.
        let mut store = Store::open(data.path()).unwrap();
        store.add_note(Some("ops"), "the canvas binds loopback only").unwrap();
        store.save().unwrap();
    }
    let reopened = Store::open(data.path()).unwrap();
    assert_eq!(reopened.graph.node_count(), baseline + 1, "the note landed, nothing else left");
    let hit = lore::ask::recall(&reopened, "canvas loopback", 5);
    assert!(
        hit.results.iter().any(|e| e.snippet.contains("loopback")),
        "and everything already committed is still recallable"
    );
}

#[test]
fn several_readers_share_one_store_and_can_still_record_notes() {
    let work = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let path = transcript(work.path(), "session-c");
    {
        let mut store = Store::open(data.path()).unwrap();
        store.feed(&ClaudeCode, &path, false, |_| {}).unwrap();
        store.save().unwrap();
    }

    // The swarm: two agents hold the same graph at once. redb's shared lock allows this; the
    // exclusive one would not, which is the whole reason read-only mode exists.
    let agent_a = Store::open_read_only(data.path()).unwrap();
    let mut agent_b = Store::open_read_only(data.path()).unwrap();
    assert_eq!(agent_a.access(), Access::ReadOnly);
    assert!(!lore::ask::recall(&agent_a, "storage engine", 5).results.is_empty());

    // A read-only agent must not silently half-write: ingest refuses outright…
    let err = agent_b.ingest_repo(Path::new(".")).unwrap_err().to_string();
    assert!(err.contains("read-only"), "got: {err}");
    assert!(agent_b.save().is_err(), "a read-only store cannot checkpoint");

    // …but a note still works, because it goes to the inbox, and the agent can recall its own.
    agent_b.add_note(Some("ops"), "agent B learned the retry budget is 3").unwrap();
    assert!(lore::ask::recall(&agent_b, "retry budget", 5)
        .results
        .iter()
        .any(|e| e.snippet.contains("retry budget")));
    // The other reader does NOT see it yet — stated in the docs, asserted here.
    assert!(lore::ask::recall(&agent_a, "retry budget", 5)
        .results
        .iter()
        .all(|e| !e.snippet.contains("retry budget")));

    // One complete segment per note batch — published by rename, so a writer can never drain a
    // half-written one, and a drained one can never be written into afterwards.
    let inbox: Vec<PathBuf> = std::fs::read_dir(data.path().join("inbox"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    assert_eq!(inbox.len(), 1, "one segment for the one note taken");
    assert!(inbox[0].extension().is_some_and(|e| e == "log"));

    // The failure this design removes: a writer drains and deletes the segment, and the agent
    // then takes another note. With a long-lived append handle that note would land in an
    // unlinked inode — durable nowhere, and invisible to every future drain.
    {
        let mut mid = Store::open(data.path()).unwrap();
        mid.drain_inbox().unwrap();
        mid.save().unwrap();
    }
    agent_b.add_note(Some("ops"), "agent B also learned the timeout is 30s").unwrap();
    {
        let mut writer = Store::open(data.path()).unwrap();
        writer.save().unwrap();
        assert!(lore::ask::recall(&writer, "timeout 30s", 5)
            .results
            .iter()
            .any(|e| e.snippet.contains("timeout is 30s")),
            "a note taken after a drain is still picked up by the next one");
    }
    drop(agent_a);
    drop(agent_b);

    // The next writer drains it, and from then on everyone sees it.
    let mut writer = Store::open(data.path()).unwrap();
    assert!(!std::fs::read_dir(data.path().join("inbox"))
        .unwrap()
        .any(|e| e.is_ok()), "the drained segment is removed");
    assert!(lore::ask::recall(&writer, "retry budget", 5)
        .results
        .iter()
        .any(|e| e.snippet.contains("retry budget")));
    writer.save().unwrap();
    drop(writer); // the exclusive lock must be released before another writer can open
    let after = Store::open(data.path()).unwrap();
    assert!(lore::ask::recall(&after, "retry budget", 5)
        .results
        .iter()
        .any(|e| e.snippet.contains("retry budget")), "and it is durable");
}

#[test]
fn the_context_pack_briefs_a_new_session_then_costs_nothing_to_resume() {
    let work = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let path = transcript(work.path(), "session-d");

    let mut store = Store::open(data.path()).unwrap();
    store.feed(&ClaudeCode, &path, false, |_| {}).unwrap();
    store.link_session_lineage().unwrap();
    store.save().unwrap();

    let req = ContextRequest { budget_tokens: 1500, ..ContextRequest::new() };
    let pack = context::build(&store, &req);
    assert!(!pack.delta, "the first call is a full brief");
    assert!(
        pack.markdown.to_lowercase().contains("redb"),
        "the decision of record is in the brief:\n{}",
        pack.markdown
    );
    assert!(pack.used_tokens <= pack.budget_tokens);
    assert!(!pack.sections.sessions.is_empty(), "the session lineage is part of the brief");

    // The session dies here. It reconnects with the cursor it kept.
    let resume = ContextRequest {
        since: Some(pack.cursor.clone()),
        budget_tokens: 1500,
        ..ContextRequest::new()
    };
    let delta = context::build(&store, &resume);
    assert!(delta.delta && !delta.reset);
    assert!(delta.up_to_date, "nothing changed, so nothing is re-sent");
    assert!(
        delta.used_tokens * 10 < pack.used_tokens.max(10),
        "resuming costs an order of magnitude less than re-reading: {} vs {}",
        delta.used_tokens,
        pack.used_tokens
    );

    // Something happens while it is away; the next delta carries exactly that.
    store.add_note(Some("ops"), "the fleet link uses mTLS, not a bearer token").unwrap();
    let delta2 = context::build(&store, &resume);
    assert!(!delta2.up_to_date);
    assert!(delta2.markdown.contains("mTLS"), "{}", delta2.markdown);
    assert!(
        !delta2.markdown.to_lowercase().contains("redb"),
        "and does NOT re-send what the caller already has:\n{}",
        delta2.markdown
    );

    // The case that makes a content-timestamp watermark wrong: memory whose *content* is old
    // but which was ingested just now. It must appear in the delta, or indexing a back-catalogue
    // of transcripts would add memory no resuming session ever sees.
    let old_news = work.path().join("old.jsonl");
    append(
        &old_news,
        &[
            user_line("what did we settle on for IDs?", "2024-01-05T09:00:00Z"),
            assistant_line(
                "We use blake3 for content addressing instead of sha256 — it is already a dep.",
                "2024-01-05T09:01:00Z",
                "src/model.rs",
            ),
        ],
    );
    store.feed(&ClaudeCode, &old_news, false, |_| {}).unwrap();
    let delta3 = context::build(&store, &resume);
    assert!(
        delta3.markdown.contains("blake3"),
        "a two-year-old decision indexed today is new *to the caller*:\n{}",
        delta3.markdown
    );

    // A cursor from a session that was working on another repo must not filter this one's
    // memory away — it resets, loudly, instead of returning a misleading empty delta.
    let foreign = ContextRequest {
        since: Some("lore1:deadbeef:1757000000000".to_string()),
        budget_tokens: 1500,
        ..ContextRequest::new()
    };
    let reset = context::build(&store, &foreign);
    assert!(reset.reset && reset.reset_reason.is_some());
    assert!(reset.markdown.to_lowercase().contains("redb"), "a reset returns the full brief");

    // Determinism: the same state and request render byte-identically, so the brief stays in
    // the agent's prompt cache instead of invalidating it every call.
    let a = context::build(&store, &req);
    let b = context::build(&store, &req);
    assert_eq!(a.markdown, b.markdown);
    assert_eq!(a.cursor, b.cursor);
}

#[test]
fn an_unchanged_graph_renders_a_byte_identical_pack_and_a_changed_one_does_not() {
    // The property that makes a brief safe to use as a cached prompt prefix: the pack is a pure
    // function of the store's contents, so nothing about it moves until the memory does.
    //
    // This used to be false in two places, both wall clocks. The header carried
    // `generated = Utc::now()` rendered to the minute, so the front of the brief — the part a
    // prefix cache is most sensitive to — flipped at every minute boundary; and the `focus`
    // section is ranked through `ask::recall`, whose recency term decayed against `now`, so two
    // near-tied candidates could swap places purely because time passed.
    //
    // What this test can and cannot prove, stated plainly so nobody reads more into a pass than
    // is there. The stamp assertion below is a *proof*: a graph-derived stamp must predate the
    // mark taken between the two builds, a build-time one cannot. The byte-comparisons are a
    // regression net, not a proof — they would catch the old header only when two calls
    // happened to straddle a minute boundary (which is also why the pre-existing determinism
    // check in the test above was quietly flaky), and they cannot reach the recency drift at
    // all, since two builds milliseconds apart decay a 30-day half-life by nothing measurable.
    // The focus clock is closed *structurally* instead: `ask::recall_at` takes it as an
    // argument, so there is no wall clock left in that path to drift, and
    // `ask::tests::the_recall_clock_is_a_real_input_so_the_context_pack_can_pin_it` pins that
    // the argument actually reaches the scoring.
    //
    // `focus` is set here deliberately even so: it is what puts the recall-ranked section in
    // the pack at all, so a future regression there has something to be caught by.
    let work = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let path = transcript(work.path(), "session-stable");

    let mut store = Store::open(data.path()).unwrap();
    store.feed(&ClaudeCode, &path, false, |_| {}).unwrap();
    store.link_session_lineage().unwrap();
    store.save().unwrap();

    let req = ContextRequest {
        focus: Some("durable store".to_string()),
        budget_tokens: 1500,
        ..ContextRequest::new()
    };

    let first = context::build(&store, &req);

    // Everything the graph observed is already in the past: `observed_ms` is ingest time,
    // stamped when a node became durable, and the ingest above has finished. So a stamp taken
    // from the graph must sit *below* this mark, while one taken from the wall clock at build
    // time would sit above it. That makes the next assertion a proof rather than a hope — a
    // byte-comparison alone would only catch the old header by luck, since a minute-precision
    // clock agrees with itself for most of every minute.
    let before_second = chrono::Utc::now().timestamp_millis();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let second = context::build(&store, &req);

    assert!(
        second.as_of_ms > 0 && second.as_of_ms < before_second,
        "the stamp comes from the graph ({}), not from the clock at build time ({})",
        second.as_of_ms,
        before_second
    );
    assert_eq!(first.as_of_ms, second.as_of_ms, "and it does not move while the graph does not");
    assert_eq!(first.markdown, second.markdown, "the rendered brief must not move on its own");
    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap(),
        "the whole pack is a pure function of the store, not only its markdown"
    );
    assert!(
        !first.markdown.contains("generated"),
        "no wall-clock wording survives in the header:\n{}",
        first.markdown
    );

    // The other half of the claim: stability must not be staleness. New memory has to move it,
    // or a cached prefix would outlive the thing it summarizes.
    append(
        &path,
        &[
            user_line("should the canvas use cytoscape?", "2026-05-03T10:00:00Z"),
            assistant_line(
                "We decided to use Cytoscape for the durable store's canvas renderer.",
                "2026-05-03T10:01:00Z",
                "src/ui.rs",
            ),
        ],
    );
    store.feed(&ClaudeCode, &path, false, |_| {}).unwrap();
    store.save().unwrap();

    let after = context::build(&store, &req);
    assert_ne!(first.markdown, after.markdown, "new memory must change the brief");
    assert!(after.as_of_ms > first.as_of_ms, "and advance the stamp");
}

#[test]
fn another_repos_ingest_does_not_move_a_scoped_brief() {
    // The clock the focus section ranks against must come from *this scope*, not the whole
    // store. `as_of_ms` and the cursor are scoped, so a store-wide clock would let repo B's
    // ingest re-rank repo A's focus section — every recency term decays by a new factor, so
    // near-tied candidates can swap — while repo A's cursor stayed put, and the next delta from
    // that cursor would answer `up_to_date` about a brief whose bytes had changed.
    //
    // **What can and cannot be proven here.** The rendered-brief assertions below are a
    // regression net, not the proof: `observed_ms` is *ingest* time, so two feeds inside one
    // test are milliseconds apart, `0.5^(ms/30d)` is indistinguishable from 1, and no ordering
    // can flip. The drift needs the scopes to be indexed days apart, which a fast test cannot
    // stage. So the property is pinned on `scope_clock` itself, where it is exact and
    // deterministic: an out-of-scope ingest must not move it, while the store-wide maximum it
    // replaced does move. That assertion fails against the old global clock; the brief
    // comparison alone does not.
    let work = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let a = work.path().join("repo-a.jsonl");
    append(
        &a,
        &[
            user_line("what storage engine should we use?", "2026-05-02T14:10:00Z"),
            assistant_line(
                "We decided to use redb for the durable store.",
                "2026-05-02T14:11:00Z",
                "src/store.rs",
            ),
        ],
    );

    let mut store = Store::open(data.path()).unwrap();
    store.feed(&ClaudeCode, &a, false, |_| {}).unwrap();
    store.link_session_lineage().unwrap();
    store.save().unwrap();

    // The fixture's transcripts record `/repo` as their cwd.
    let scope = Some("/repo".to_string());
    let req = ContextRequest {
        scope: scope.clone(),
        focus: Some("durable store".to_string()),
        budget_tokens: 1500,
        ..ContextRequest::new()
    };
    let before = context::build(&store, &req);
    assert!(!before.sections.focus.is_empty(), "the focus section has to be populated");
    let clock_before = lore::context::scope_clock(&store, scope.as_deref());
    let global_before = store.graph.nodes.values().map(|n| n.observed_ms()).max().unwrap_or(0);

    // A *different* repo gains memory. Nothing this brief can show has changed.
    let b = work.path().join("repo-b.jsonl");
    append(
        &b,
        &[format!(
            r#"{{"type":"user","timestamp":"2026-05-04T09:00:00Z","cwd":"/elsewhere","version":"2.1.195","message":{{"role":"user","content":"unrelated question about billing"}}}}"#
        )],
    );
    store.feed(&ClaudeCode, &b, false, |_| {}).unwrap();
    store.link_session_lineage().unwrap();
    store.save().unwrap();

    // The proof: the scoped clock is unmoved, the store-wide one is not.
    let clock_after = lore::context::scope_clock(&store, scope.as_deref());
    let global_after = store.graph.nodes.values().map(|n| n.observed_ms()).max().unwrap_or(0);
    assert_eq!(
        clock_before, clock_after,
        "an out-of-scope ingest must not advance this scope's clock"
    );
    assert!(
        global_after > global_before,
        "the fixture has to actually add newer memory, or this proves nothing \
         (store-wide max {global_before} -> {global_after})"
    );

    // The regression net.
    let after = context::build(&store, &req);
    assert_eq!(before.as_of_ms, after.as_of_ms, "nor advance this scope's stamp");
    assert_eq!(before.cursor, after.cursor, "nor its cursor");
    assert_eq!(before.markdown, after.markdown, "nor re-rank what the brief renders");
}

#[test]
fn a_small_budget_reports_what_it_dropped_instead_of_truncating_silently() {
    let work = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let path = work.path().join("busy.jsonl");
    let mut lines = Vec::new();
    for i in 0..40 {
        lines.push(user_line(&format!("what about topic {i}?"), "2026-05-02T14:11:00Z"));
        lines.push(assistant_line(
            &format!("We decided to use approach {i} for the pipeline stage {i}."),
            "2026-05-02T14:12:00Z",
            "src/lib.rs",
        ));
    }
    append(&path, &lines);

    let mut store = Store::open(data.path()).unwrap();
    store.feed(&ClaudeCode, &path, false, |_| {}).unwrap();
    store.save().unwrap();

    let tight = ContextRequest { budget_tokens: 200, ..ContextRequest::new() };
    let pack = context::build(&store, &tight);
    assert!(pack.used_tokens <= 200, "the budget is a budget: {}", pack.used_tokens);
    assert!(!pack.dropped.is_empty(), "and what didn't fit is reported, not hidden");
    assert!(pack.markdown.contains("did not fit"), "{}", pack.markdown);

    let roomy = ContextRequest { budget_tokens: 4000, ..ContextRequest::new() };
    let big = context::build(&store, &roomy);
    assert!(big.used_tokens > pack.used_tokens, "a bigger budget really does return more");
}

#[test]
fn a_superseded_decision_leaves_the_brief_and_the_session_summary_stays_put() {
    let work = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let path = work.path().join("renderer.jsonl");
    append(
        &path,
        &[
            user_line("which renderer should the canvas use?", "2026-05-02T09:00:00Z"),
            assistant_line(
                "For the canvas renderer, going with Cytoscape.",
                "2026-05-02T09:01:00Z",
                "frontend/app.js",
            ),
        ],
    );

    let mut store = Store::open(data.path()).unwrap();
    store.feed(&ClaudeCode, &path, false, |_| {}).unwrap();
    store.detect_supersessions().unwrap();
    let first = context::build(&store, &ContextRequest::new());
    assert!(first.markdown.contains("Cytoscape"));
    let opening = first.sections.sessions[0].title.clone();

    // Later in the *same* session, the decision is reversed.
    append(
        &path,
        &[
            user_line("cytoscape's bundle is huge though", "2026-05-02T11:00:00Z"),
            assistant_line(
                "We'll hand-roll a Canvas2D renderer instead of Cytoscape, to avoid the bundle.",
                "2026-05-02T11:01:00Z",
                "frontend/app.js",
            ),
        ],
    );
    store.feed(&ClaudeCode, &path, false, |_| {}).unwrap();
    assert_eq!(
        store.detect_supersessions().unwrap(),
        1,
        "a decision is stamped at its own turn, so it can supersede an earlier one from the \
         same session — the common case"
    );

    let second = context::build(&store, &ContextRequest::new());
    assert!(second.markdown.contains("Canvas2D"), "{}", second.markdown);
    assert!(
        !second.markdown.contains("going with Cytoscape"),
        "the superseded decision is out of the brief — a stale memory is worse than none:\n{}",
        second.markdown
    );
    assert_eq!(
        second.sections.sessions[0].title, opening,
        "a tail read must not rewrite what the session was about"
    );
}

#[test]
fn a_reader_never_blocks_the_writer_and_catches_up_on_its_own() {
    let work = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let path = transcript(work.path(), "session-e");
    {
        let mut store = Store::open(data.path()).unwrap();
        store.feed(&ClaudeCode, &path, false, |_| {}).unwrap();
        store.save().unwrap();
    }

    // Two agents are reading. Under redb's exclusive lock a *held* reader would block every
    // `lore index` on the machine, so a read-only open takes its snapshot and lets go.
    let mut agent = Store::open_read_only(data.path()).unwrap();
    let _other = Store::open_read_only(data.path()).unwrap();
    assert!(!agent.snapshot_is_stale());

    // The writer gets in while both agents are live — this is the assertion the whole
    // snapshot design exists for.
    {
        let mut writer = Store::open(data.path()).unwrap();
        writer
            .add_note(Some("ops"), "the deploy runbook lives in ops/release.yml")
            .unwrap();
        writer.save().unwrap();
    }

    // The agent's snapshot is now behind, notices, and catches up without restarting —
    // "memory frozen at process start" is what this removes.
    assert!(agent.snapshot_is_stale());
    assert!(lore::ask::recall(&agent, "deploy runbook", 5).results.is_empty());
    assert!(agent.reload().unwrap());
    assert!(lore::ask::recall(&agent, "deploy runbook", 5)
        .results
        .iter()
        .any(|e| e.snippet.contains("runbook")));
    assert!(!agent.reload().unwrap(), "a current snapshot does not re-read");

    // A note this agent wrote itself survives its own reload, even though the writer has not
    // drained it yet.
    agent.add_note(Some("ops"), "agent E measured the p99 at 40ms").unwrap();
    {
        let mut writer = Store::open(data.path()).unwrap();
        writer.add_note(Some("ops"), "someone else's note").unwrap();
        writer.save().unwrap();
    }
    assert!(agent.reload().unwrap());
    assert!(
        lore::ask::recall(&agent, "p99", 5)
            .results
            .iter()
            .any(|e| e.snippet.contains("p99")),
        "refreshing must not cost an agent the note it just recorded"
    );
}

#[test]
fn a_delta_the_budget_emptied_is_not_reported_as_up_to_date() {
    // The watermark advances to the state the pack *observed*, not to the last item that fit, and
    // no later delta re-offers a dropped item — `dropped` is the caller's only signal. So a delta
    // whose entire payload the budget threw away must never render as "you are current": that
    // would move the cursor past memory the caller was never shown.
    let work = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let path = transcript(work.path(), "session-budget");

    let mut store = Store::open(data.path()).unwrap();
    store.feed(&ClaudeCode, &path, false, |_| {}).unwrap();
    store.save().unwrap();
    let base = context::build(&store, &ContextRequest::new());

    // One note costing more than the smallest budget any surface accepts (64).
    let head = "the vendored toolchain wins over the system one ".repeat(6);
    let why = "it keeps the build hermetic which matters more than image size ".repeat(4);
    store.add_note(Some("build"), &format!("{head} Rationale: {why}")).unwrap();

    let tight = ContextRequest {
        since: Some(base.cursor.clone()),
        budget_tokens: 64,
        ..ContextRequest::new()
    };
    let delta = context::build(&store, &tight);
    assert_eq!(delta.dropped.get("notes"), Some(&1), "the note really did not fit");
    assert!(
        !delta.up_to_date,
        "a delta the budget emptied is not 'nothing happened':\n{}",
        delta.markdown
    );
    assert!(
        delta.markdown.contains("did not fit"),
        "and the brief says what the budget hid, so the caller can raise it:\n{}",
        delta.markdown
    );
    assert!(
        !delta.markdown.contains("context is current") && !delta.markdown.contains("No memory recorded"),
        "neither early return may swallow the drop notice:\n{}",
        delta.markdown
    );
}

/// A transcript whose records say they happened in `repo`: `cwd` is what scopes a session, its
/// turns and its decisions to a repository.
fn repo_transcript(dir: &Path, name: &str, repo: &Path, decision: &str) -> PathBuf {
    let cwd = repo.display().to_string().replace('\\', "/");
    let p = dir.join(format!("{name}.jsonl"));
    append(
        &p,
        &[
            format!(
                r#"{{"type":"user","timestamp":"2026-05-02T14:11:00Z","cwd":"{cwd}","version":"2.1.195","message":{{"role":"user","content":"what are we using here?"}}}}"#
            ),
            format!(
                r#"{{"type":"assistant","timestamp":"2026-05-02T14:12:00Z","cwd":"{cwd}","message":{{"role":"assistant","content":[{{"type":"text","text":{}}},{{"type":"tool_use","name":"Edit","input":{{"file_path":"src/lib.rs"}}}}]}}}}"#,
                serde_json::to_string(decision).unwrap()
            ),
        ],
    );
    p
}

#[test]
fn a_focus_query_never_leaks_another_repos_memory_into_a_scoped_brief() {
    // `ask::recall` searches the whole store — it has no notion of scope. The focus section is
    // the one place a scoped brief consumes those results, so it is the one place another
    // project's memory can walk in.
    let work = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let (repo_a, repo_b) = (work.path().join("repo-a"), work.path().join("repo-b"));
    std::fs::create_dir_all(&repo_a).unwrap();
    std::fs::create_dir_all(&repo_b).unwrap();

    let a = repo_transcript(
        work.path(),
        "on-a",
        &repo_a,
        "We'll use redb for the durable store because it is pure Rust and ACID.",
    );
    let b = repo_transcript(
        work.path(),
        "on-b",
        &repo_b,
        "We'll use kafka for the event bus because it replays partitions on demand.",
    );

    let mut store = Store::open(data.path()).unwrap();
    store.feed(&ClaudeCode, &a, false, |_| {}).unwrap();
    store.feed(&ClaudeCode, &b, false, |_| {}).unwrap();
    store.save().unwrap();

    // Takes the store by reference rather than capturing it, so the note below can still be
    // written between calls.
    let scoped = |store: &Store, repo: &Path, focus: &str| {
        context::build(
            store,
            &ContextRequest {
                scope: Some(repo.display().to_string()),
                focus: Some(focus.to_string()),
                budget_tokens: 1500,
                ..ContextRequest::new()
            },
        )
    };

    // Repo B asking about its own work finds it — otherwise the assertion below proves nothing.
    let on_b = scoped(&store, &repo_b, "kafka event bus");
    assert!(
        on_b.sections.focus.iter().any(|i| i.title.to_lowercase().contains("kafka")),
        "recall does surface repo B's memory for its own brief:\n{}",
        on_b.markdown
    );

    // The same query asked for repo A must come back with nothing of B's, in any section.
    let on_a = scoped(&store, &repo_a, "kafka event bus");
    assert!(
        !on_a.markdown.to_lowercase().contains("kafka"),
        "repo A's brief must not quote repo B's memory:\n{}",
        on_a.markdown
    );
    assert!(
        on_a.sections.focus.iter().all(|i| !i.title.to_lowercase().contains("kafka")),
        "…and the focus section is where it would have got in"
    );

    // The filter is a scope test, not a blanket drop: A's own turns still answer A's query.
    let own = scoped(&store, &repo_a, "redb storage engine");
    assert!(
        !own.sections.focus.is_empty(),
        "an in-scope focus hit still reaches the brief:\n{}",
        own.markdown
    );

    // Manual notes stay deliberately global (they are scoped by topic, not by repo) — the
    // notes section shows them in every brief, and the focus filter must not contradict it.
    store.add_note(Some("ops"), "the fleet link uses mTLS, not a bearer token").unwrap();
    let with_note = scoped(&store, &repo_a, "mTLS fleet link");
    assert!(
        with_note.markdown.contains("mTLS"),
        "a note the agent wrote by hand is visible from any repo:\n{}",
        with_note.markdown
    );
}
