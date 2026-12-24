//! The context pack — continuity for a session that is starting, resuming, or reconnecting
//! after a crash (`ARCHITECTURE.md` §9.5).
//!
//! `ask::recall` answers "what do we know about X". This answers the other question, the one an
//! agent has every time it starts: **"I am the next session on this repo — what happened before
//! me, and what changed since I last looked?"**
//!
//! Three properties make it a continuity primitive rather than a nicer query:
//!
//! 1. **A cursor.** Every pack carries an opaque watermark the caller stores and hands back as
//!    `since`. With it, the reply is a *delta* — "nothing happened while you were gone" costs a
//!    few dozen tokens instead of a re-read of the whole brief. A cursor that is corrupt, from
//!    another scope, or unparseable degrades to a full pack with `reset_reason` set; it never
//!    errors, because a flaky session is the normal case.
//! 2. **A token budget.** Selection happens *before* rendering, per-section, and what did not
//!    fit is **reported** rather than silently truncated. A brief that overflows the caller's
//!    budget is a wrong answer, not a long one.
//! 3. **Determinism.** Same graph state + same request → byte-identical output, so the pack sits
//!    in the agent's prompt cache instead of invalidating it on every turn.
//!
//! The one honest limitation, stated here and in `dropped`: the watermark advances to the graph
//! state the pack *observed*, not to the last item that fit. An item the budget dropped is not
//! re-offered by the next delta — `dropped` is how the caller knows to ask for more.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;

use crate::ask;
use crate::model::{node_id, EdgeKind, Node, NodeId, NodeKind};
use crate::store::Store;

/// Cursor format tag. Bumped if the token's shape ever changes, so an old cursor is *reset*
/// rather than misread.
const CURSOR_V1: &str = "lore1";

/// Default token budget — roughly a screenful of brief, small enough to sit in a system prompt.
pub const DEFAULT_BUDGET: usize = 1500;

/// What the caller wants remembered.
#[derive(Debug, Clone, Default)]
pub struct ContextRequest {
    /// Repo path (or a suffix of one) to scope the pack to. `None` resolves to the repo
    /// enclosing the working directory, else the store's only repo, else every repo.
    pub scope: Option<String>,
    /// Optional free text to bias the pack toward the work at hand.
    pub focus: Option<String>,
    /// A cursor from a previous pack — makes this a delta.
    pub since: Option<String>,
    pub budget_tokens: usize,
}

impl ContextRequest {
    pub fn new() -> Self {
        ContextRequest { budget_tokens: DEFAULT_BUDGET, ..Default::default() }
    }
}

/// One recalled thing, in the shape every section shares.
#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub id: String,
    pub kind: String,
    /// The one-line gist (a decision's text, a session's label, a file's path).
    pub title: String,
    /// Extra context: rationale, turn counts, touch counts. Empty when the title says it all.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
    pub when_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Estimated tokens this item costs once rendered.
    pub tokens: usize,
}

/// What the pack is about.
#[derive(Debug, Clone, Serialize)]
pub struct ScopeInfo {
    /// The resolved repo path, or `"*"` when the pack spans every repo in the store.
    pub repo: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    pub nodes: usize,
    pub edges: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Sections {
    pub decisions: Vec<Item>,
    pub notes: Vec<Item>,
    pub focus: Vec<Item>,
    pub sessions: Vec<Item>,
    pub files: Vec<Item>,
}

/// The continuity brief.
#[derive(Debug, Clone, Serialize)]
pub struct ContextPack {
    /// Hand this back as `since` next time.
    pub cursor: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// True when `since` was honored and the sections carry only what changed.
    pub delta: bool,
    /// True when a `since` was supplied but could not be used.
    pub reset: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_reason: Option<String>,
    /// True when a delta found nothing new — the cheap "you are up to date" reply.
    pub up_to_date: bool,
    pub scope: ScopeInfo,
    pub sections: Sections,
    pub budget_tokens: usize,
    pub used_tokens: usize,
    /// Per-section counts of candidates the budget could not fit. Non-zero means "ask for more".
    pub dropped: BTreeMap<String, usize>,
    /// **The graph state this pack reflects** — the same watermark the `cursor` carries,
    /// exposed as a timestamp so a human can read it.
    ///
    /// Deliberately **not** wall-clock. It used to be `Utc::now()`, which meant two packs over
    /// an unchanged graph differed — and since the rendered header is the *front* of the brief,
    /// and a prompt cache is a prefix match, that re-billed the whole cached prefix at every
    /// minute boundary for nothing. Tying it to the memory instead makes the pack byte-identical
    /// whenever the memory is, which is the property that makes a brief safe to cache.
    ///
    /// `0` means nothing was observed in this scope (an empty or unknown repo); the renderer
    /// omits the clause rather than printing 1970.
    pub as_of_ms: i64,
    /// The rendered brief — paste-ready for a system prompt, `CLAUDE.md` or `AGENTS.md`.
    pub markdown: String,
}

/// Rough token estimate: ~4 characters per token, the usual English/code approximation. Cheap,
/// deterministic, and never under-counts enough to matter at these sizes.
fn est_tokens(s: &str) -> usize {
    s.chars().count().div_ceil(4)
}

fn short(s: &str, n: usize) -> String {
    let c: String = s.chars().take(n).collect();
    if s.chars().count() > n {
        format!("{c}…")
    } else {
        c
    }
}

/// Section priorities and their share of the budget. Decisions first because they are the thing
/// nobody should have to re-derive; files last because they are a pointer, not content.
const QUOTAS: [(&str, f32); 5] = [
    ("decisions", 0.45),
    ("notes", 0.20),
    ("focus", 0.15),
    ("sessions", 0.10),
    ("files", 0.10),
];

/// Build the continuity pack.
pub fn build(store: &Store, req: &ContextRequest) -> ContextPack {
    let (repo_scope, commit) = resolve_scope(store, req.scope.as_deref());
    // The clock this pack is scored and stamped against: the newest thing **this scope** has
    // observed, not the current time and not the whole store. Everything downstream of it is
    // therefore a pure function of the memory this brief can actually show — see
    // [`ContextPack::as_of_ms`] and `scope_clock`.
    let clock = scope_clock(store, repo_scope.as_deref());
    let scope_key = repo_scope.clone().unwrap_or_else(|| "*".to_string());
    let scope_hash = scope_fingerprint(&scope_key);

    // Parse the caller's cursor. Anything we cannot use resets to a full pack, with the reason
    // said out loud — never an error, because the caller is often a process that just crashed.
    let (since_ms, reset_reason) = match req.since.as_deref() {
        None => (None, None),
        Some(raw) => match parse_cursor(raw, &scope_hash) {
            Ok(ms) => (Some(ms), None),
            Err(why) => (None, Some(why)),
        },
    };

    let mut candidates = collect(store, repo_scope.as_deref(), &scope_key, req, since_ms, clock);
    // The watermark is the state this pack observed, not the last item that fit — see the module
    // docs. Computed over every *candidate* (dropped ones included) so a delta stays monotone.
    let watermark = candidates.watermark.max(since_ms.unwrap_or(0));

    let dropped = fit_to_budget(&mut candidates.sections, req.budget_tokens);
    let used_tokens: usize = section_iter(&candidates.sections)
        .flat_map(|(_, items)| items.iter().map(|i| i.tokens))
        .sum();

    let scope = ScopeInfo {
        repo: scope_key.clone(),
        commit,
        nodes: store.graph.node_count(),
        edges: store.graph.edge_count(),
    };
    // `candidates.sections` is post-budget here, so "all empty" is ALSO true when the budget threw
    // every candidate away — the opposite of up to date. The watermark has already moved past
    // those items and no later delta re-offers them (module docs), so answering "nothing happened"
    // would lose them for good. Nothing was new only if nothing was dropped either.
    let up_to_date = since_ms.is_some()
        && reset_reason.is_none()
        && dropped.is_empty()
        && section_iter(&candidates.sections).all(|(_, v)| v.is_empty());

    let mut pack = ContextPack {
        cursor: format!("{CURSOR_V1}:{scope_hash}:{watermark}"),
        since: req.since.clone(),
        delta: since_ms.is_some(),
        reset: req.since.is_some() && reset_reason.is_some(),
        reset_reason,
        up_to_date,
        scope,
        sections: candidates.sections,
        budget_tokens: req.budget_tokens,
        used_tokens,
        dropped,
        as_of_ms: watermark,
        markdown: String::new(),
    };
    pack.markdown = render(&pack);
    pack
}

/// Sections in priority order, for iteration that cannot drift from [`QUOTAS`].
fn section_iter(s: &Sections) -> impl Iterator<Item = (&'static str, &Vec<Item>)> {
    [
        ("decisions", &s.decisions),
        ("notes", &s.notes),
        ("focus", &s.focus),
        ("sessions", &s.sessions),
        ("files", &s.files),
    ]
    .into_iter()
}

fn section_mut<'a>(s: &'a mut Sections, name: &str) -> &'a mut Vec<Item> {
    match name {
        "decisions" => &mut s.decisions,
        "notes" => &mut s.notes,
        "focus" => &mut s.focus,
        "sessions" => &mut s.sessions,
        _ => &mut s.files,
    }
}

struct Candidates {
    sections: Sections,
    /// Newest `Node::observed_ms` (ingest time) seen across every candidate, before budgeting.
    watermark: i64,
}

/// Resolve the requested scope to a repo path (and its HEAD commit, when known).
///
/// A bare name or suffix is accepted (`--repo loregraph` for `/home/me/src/loregraph`) because
/// the caller is often an agent that only knows the project's name. Ambiguity resolves to the
/// longest match, then lexicographically, so it is deterministic.
fn resolve_scope(store: &Store, want: Option<&str>) -> (Option<String>, Option<String>) {
    let repos: Vec<(&String, Option<&String>)> = store
        .graph
        .nodes
        .values()
        .filter(|n| n.kind == NodeKind::Repo)
        .filter_map(|n| n.attrs.get("path").map(|p| (p, n.attrs.get("commit"))))
        .collect();
    match want {
        None => {
            // No scope asked for. The working directory is the strongest available signal —
            // a `lore context` run inside a repo, or an MCP server spawned in a project, means
            // *this* project. Most specific enclosing repo wins.
            let cwd = std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().replace('\\', "/"));
            if let Some(cwd) = cwd {
                let mut enclosing: Vec<&(&String, Option<&String>)> = repos
                    .iter()
                    .filter(|(p, _)| {
                        let pn = p.replace('\\', "/");
                        cwd == pn || cwd.starts_with(&format!("{}/", pn.trim_end_matches('/')))
                    })
                    .collect();
                enclosing.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(a.0.cmp(b.0)));
                if let Some((p, c)) = enclosing.first() {
                    return (Some((*p).clone()), c.cloned());
                }
            }
            // Otherwise: exactly one repo in the store means that is what the user meant.
            if repos.len() == 1 {
                (Some(repos[0].0.clone()), repos[0].1.cloned())
            } else {
                (None, None)
            }
        }
        Some(w) => {
            let canon = crate::paths::canonical(std::path::Path::new(w))
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| w.to_string());
            let norm = canon.replace('\\', "/");
            let mut matches: Vec<&(&String, Option<&String>)> = repos
                .iter()
                .filter(|(p, _)| {
                    let pn = p.replace('\\', "/");
                    pn == norm || pn.ends_with(&format!("/{}", norm.trim_start_matches('/')))
                })
                .collect();
            matches.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(a.0.cmp(b.0)));
            match matches.first() {
                Some((p, c)) => (Some((*p).clone()), c.cloned()),
                // Unknown scope: keep it as the label rather than silently widening to "*", so
                // the pack says which scope it could not find anything for.
                None => (Some(canon), None),
            }
        }
    }
}

/// `child -> container`, from the structural edges: a session `Contains` its turns, a repo its
/// files and commits, a file `Defines` its symbols. One pass over the edges, built only when a
/// scoped request actually has focus hits to test.
fn owners(store: &Store) -> HashMap<NodeId, NodeId> {
    let mut m: HashMap<NodeId, NodeId> = HashMap::new();
    for e in store.graph.live_edges() {
        if matches!(e.kind, EdgeKind::Contains | EdgeKind::Defines) {
            m.entry(e.to).or_insert(e.from);
        }
    }
    m
}

/// The scope verdict a node can give from its own attributes — `None` when its kind carries no
/// repo identity at all and the answer has to come from whatever contains it.
fn own_scope(scope: &str, id: NodeId, n: &Node) -> Option<bool> {
    let manual = |n: &Node| {
        n.provenance
            .as_ref()
            .is_some_and(|p| p.extractor == "manual")
    };
    match n.kind {
        // A manual note is scoped by topic, not by repo — the notes section shows them in every
        // brief on purpose, and focus must not contradict that.
        NodeKind::Decision if manual(n) => Some(true),
        NodeKind::Decision => Some(in_scope(Some(scope), n.attrs.get("scope"))),
        NodeKind::Session => Some(in_scope(Some(scope), n.attrs.get("repo"))),
        NodeKind::Repo => Some(in_scope(Some(scope), n.attrs.get("path"))),
        // File identity *is* `blake3(repo \u{1} rel)`, so recomputing it under this scope is an
        // exact test rather than path guessing — the same one the files section uses.
        NodeKind::File => Some(n.attrs.get("path").is_some_and(|rel| {
            node_id(NodeKind::File, &format!("{scope}\u{1}{rel}")) == id
        })),
        _ => None,
    }
}

/// Does this node belong to the requested repo scope?
///
/// Kinds that carry no repo of their own — a turn, a symbol, a commit — are answered by the
/// thing that contains them: a turn's session, a symbol's file, a commit's repo. A node with no
/// such container is **excluded** from a scoped brief rather than guessed at; showing memory
/// that cannot be shown to belong here is the leak this exists to stop.
fn node_in_scope(
    store: &Store,
    scope: Option<&str>,
    owned_by: &HashMap<NodeId, NodeId>,
    id: NodeId,
) -> bool {
    let Some(scope) = scope else { return true };
    let mut cur = id;
    // Symbol → file → repo is the longest chain the graph builds; the bound also stops a cycle.
    for _ in 0..4 {
        let Some(n) = store.graph.get(cur) else { return false };
        if let Some(verdict) = own_scope(scope, cur, n) {
            return verdict;
        }
        let Some(up) = owned_by.get(&cur) else { return false };
        cur = *up;
    }
    false
}

/// Whether a node's recorded scope belongs to the requested one.
///
/// Exact match, **or** a subdirectory of it: an agent very often runs in `repo/crates/foo`, so
/// its sessions and decisions are scoped to that subdir while the brief is asked for the repo.
/// Treating those as out of scope would hand a session an empty brief for its own repo.
fn in_scope(want: Option<&str>, recorded: Option<&String>) -> bool {
    let Some(want) = want else { return true };
    let Some(rec) = recorded else { return false };
    let (w, r) = (want.replace('\\', "/"), rec.replace('\\', "/"));
    let w = w.trim_end_matches('/');
    r == w || r.starts_with(&format!("{w}/"))
}

fn scope_fingerprint(scope_key: &str) -> String {
    blake3::hash(scope_key.as_bytes()).to_hex().as_str()[..8].to_string()
}

/// Decode `lore1:<scope>:<ms>`; every failure mode is a reason string, never an error.
fn parse_cursor(raw: &str, scope_hash: &str) -> Result<i64, String> {
    let mut parts = raw.trim().split(':');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(CURSOR_V1), Some(scope), Some(ms), None) => {
            if scope != scope_hash {
                return Err("cursor was issued for a different scope".to_string());
            }
            ms.parse::<i64>()
                .map_err(|_| "cursor watermark is not a timestamp".to_string())
        }
        _ => Err("unrecognized cursor format".to_string()),
    }
}

/// The newest moment **this scope** has observed — the pack's clock.
///
/// Scoped rather than store-wide, and that distinction is the whole point. `as_of_ms` and the
/// `cursor` are computed from this scope's candidates, so a clock taken over every node would
/// let another repo's ingest move this brief: repo B gains memory, the global clock jumps, repo
/// A's focus section re-ranks against it (every `rec` decays by a new factor, so near-tied
/// candidates can swap) — while repo A's watermark, and therefore its cursor, has not moved. The
/// next delta from that cursor would then answer `up_to_date` about a brief whose bytes had
/// changed, which is exactly the staleness a cacheable brief must not have.
///
/// The membership test is `node_in_scope`, the same one the sections use, so the clock covers
/// precisely the nodes that could appear in this brief — hand-written notes included, since they
/// are scoped by topic and do show up in every brief, so a new note genuinely is new memory here.
/// An unscoped brief (`scope` = `*`) sees every node, which is the store-wide max it always was.
///
/// One pass over the nodes, which `collect` already does for the sessions and files sections.
/// `0` for an empty store or a scope with no memory, which the renderer handles.
pub fn scope_clock(store: &Store, repo_scope: Option<&str>) -> i64 {
    let owned_by = if repo_scope.is_some() { owners(store) } else { HashMap::new() };
    store
        .graph
        .nodes
        .values()
        .filter(|n| node_in_scope(store, repo_scope, &owned_by, n.id))
        .map(|n| n.observed_ms())
        .max()
        .unwrap_or(0)
}

/// Gather every candidate, ranked, before the budget is applied.
fn collect(
    store: &Store,
    repo_scope: Option<&str>,
    scope_key: &str,
    req: &ContextRequest,
    since_ms: Option<i64>,
    clock: i64,
) -> Candidates {
    let mut watermark = 0i64;
    let mut sections = Sections::default();
    let after = since_ms.unwrap_or(i64::MIN);
    let mut seen: HashSet<NodeId> = HashSet::new();

    // --- decisions of record --------------------------------------------------------------
    // Superseded decisions never enter the pack; their superseder is already a candidate in its
    // own right, so redirecting here would double-count it.
    let mut decisions: Vec<(i64, usize, NodeId)> = Vec::new();
    let mut notes: Vec<(i64, NodeId)> = Vec::new();
    for n in store.graph.nodes.values() {
        if n.kind != NodeKind::Decision {
            continue;
        }
        let manual = n
            .provenance
            .as_ref()
            .is_some_and(|p| p.extractor == "manual");
        if manual {
            // Notes are scoped by topic, not by repo, so a repo filter would hide every one of
            // them. They are the agent's own hand-written memory — the last thing to hide.
            watermark = watermark.max(n.observed_ms());
            if n.observed_ms() > after {
                notes.push((n.last_updated_ms, n.id));
            }
            continue;
        }
        if !in_scope(repo_scope, n.attrs.get("scope")) {
            continue;
        }
        if store.graph.superseder_of(n.id).is_some() {
            continue;
        }
        watermark = watermark.max(n.observed_ms());
        if n.observed_ms() > after {
            decisions.push((n.last_updated_ms, store.graph.degree(n.id), n.id));
        }
    }
    // Newest first; degree (how much code/how many sessions it shaped) breaks ties; then id, so
    // the order is total and the rendering is byte-stable.
    decisions.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
    notes.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));

    for (_, _, id) in &decisions {
        if let Some(item) = decision_item(store, *id) {
            seen.insert(*id);
            sections.decisions.push(item);
        }
    }
    for (_, id) in &notes {
        if let Some(item) = decision_item(store, *id) {
            seen.insert(*id);
            sections.notes.push(item);
        }
    }

    // --- focus (what the caller is working on right now) ------------------------------------
    // `ask::recall` answers "what do we know about X" over the **whole** store — it has no
    // notion of scope. So every hit is re-tested here against the same per-kind rules the other
    // sections apply; without that, a brief asked for repo A quotes repo B's decisions back at
    // it, under the one section the caller reads most closely.
    if let Some(focus) = req.focus.as_deref().filter(|f| !f.trim().is_empty()) {
        let owned_by = if repo_scope.is_some() { owners(store) } else { HashMap::new() };
        // `recall_at`, not `recall`: the focus section is ranked against the graph's own clock
        // so that an unchanged graph produces an identical pack. A live `lore ask` keeps the
        // wall clock, where "recent" should mean recent to the person asking.
        for e in ask::recall_at(store, focus, 12, clock).results {
            let Ok(id) = e.id.parse::<NodeId>() else { continue };
            let Some(n) = store.graph.get(id) else { continue };
            if !node_in_scope(store, repo_scope, &owned_by, id) {
                continue;
            }
            watermark = watermark.max(n.observed_ms());
            // Already in the pack under its own section — don't pay for it twice.
            if !seen.insert(id) || n.observed_ms() <= after {
                continue;
            }
            let title = short(if e.snippet.is_empty() { &e.label } else { &e.snippet }, 200);
            sections.focus.push(item_of(store, id, &title, &format!("via {}", e.why)));
        }
    }

    // --- session lineage --------------------------------------------------------------------
    let mut sessions: Vec<(i64, NodeId)> = Vec::new();
    for n in store.graph.nodes.values() {
        if n.kind != NodeKind::Session {
            continue;
        }
        if !in_scope(repo_scope, n.attrs.get("repo")) {
            continue;
        }
        let when = n
            .attrs
            .get("last_activity_ms")
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(n.last_updated_ms);
        watermark = watermark.max(n.observed_ms());
        if n.observed_ms() > after {
            sessions.push((when, n.id));
        }
    }
    sessions.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    // One pass over the edges, not one per session: `predecessor` used to scan every edge for
    // each in-scope session, so a brief cost O(sessions × edges) — and the MCP server holds the
    // store's mutex for the whole of `build`, so that lands on every other tool call too.
    // `or_insert` keeps the first `Continues` edge in `edges` order, which is the same one the
    // previous linear `find` returned.
    let mut continues: HashMap<NodeId, NodeId> = HashMap::new();
    for e in store.graph.live_edges() {
        if e.kind == EdgeKind::Continues {
            continues.entry(e.from).or_insert(e.to);
        }
    }
    for (when, id) in sessions {
        let Some(n) = store.graph.get(id) else { continue };
        let agent = n.attrs.get("agent").cloned().unwrap_or_else(|| "unknown".into());
        let turns = n.attrs.get("turns").cloned().unwrap_or_else(|| "?".into());
        let mut detail = format!("{agent} · {turns} turns");
        // Walk one lineage hop so the brief says what this session followed.
        if let Some(prev) = continues.get(&id) {
            detail.push_str(&format!(" · follows {}", short_id(*prev)));
        }
        let title = if n.summary.is_empty() { n.label.clone() } else { short(&n.summary, 140) };
        let mut item = item_of(store, id, &title, &detail);
        item.when_ms = when;
        item.tokens = est_tokens(&format!("{title}{detail}"));
        sections.sessions.push(item);
    }

    // --- files in play ----------------------------------------------------------------------
    // Only files a chat turn or decision actually touched (the fusion edges), ranked by how
    // often. A repo's full file list is not context, it is noise.
    let mut touched: BTreeMap<NodeId, usize> = BTreeMap::new();
    for e in store.graph.live_edges() {
        if !matches!(e.kind, EdgeKind::Touches | EdgeKind::Produced) {
            continue;
        }
        *touched.entry(e.to).or_default() += 1;
    }
    let mut files: Vec<(usize, i64, NodeId)> = Vec::new();
    for (id, count) in touched {
        let Some(n) = store.graph.get(id) else { continue };
        if n.kind != NodeKind::File {
            continue;
        }
        // Exact scope test (`own_scope`): File identity is `blake3(repo_canon \u{1} rel)`, so
        // recomputing the id from this scope's root says whether the file belongs to it — no
        // path guessing. One definition, shared with the focus section's check.
        if let Some(scope) = repo_scope {
            if own_scope(scope, id, n) != Some(true) {
                continue;
            }
        }
        watermark = watermark.max(n.observed_ms());
        if n.observed_ms() > after {
            files.push((count, n.last_updated_ms, id));
        }
    }
    files.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
    for (count, _, id) in files {
        let Some(n) = store.graph.get(id) else { continue };
        let path = n.attrs.get("path").cloned().unwrap_or_else(|| n.label.clone());
        let detail = format!("{count} touch(es)");
        let mut item = item_of(store, id, &path, &detail);
        item.tokens = est_tokens(&format!("{path}{detail}"));
        sections.files.push(item);
    }

    let _ = scope_key; // the label lives on ScopeInfo; scoping itself uses repo_scope
    Candidates { sections, watermark }
}

fn short_id(id: NodeId) -> String {
    format!("{:x}", id).chars().take(8).collect()
}

fn decision_item(store: &Store, id: NodeId) -> Option<Item> {
    let n = store.graph.get(id)?;
    let title = if n.summary.is_empty() { short(&n.label, 200) } else { short(&n.summary, 200) };
    // The rationale, when the extractor found one, is the part that stops the next session
    // re-litigating the decision — worth its tokens.
    let detail = n
        .body
        .split_once("Rationale: ")
        .map(|(_, r)| short(r.trim(), 160))
        .unwrap_or_default();
    let mut item = item_of(store, id, &title, &detail);
    item.tokens = est_tokens(&format!("{title}{detail}"));
    Some(item)
}

fn item_of(store: &Store, id: NodeId, title: &str, detail: &str) -> Item {
    let n = store.graph.get(id);
    let prov = n.and_then(|n| n.provenance.as_ref());
    Item {
        id: id.to_string(),
        kind: n.map(|n| n.kind.tag().to_string()).unwrap_or_default(),
        title: title.to_string(),
        detail: detail.to_string(),
        when_ms: n.map(|n| n.last_updated_ms).unwrap_or(0),
        session: prov
            .and_then(|p| p.native_session_id.as_ref())
            .map(|s| short(s, 8)),
        commit: prov.and_then(|p| p.commit.as_ref()).map(|c| short(c, 7)),
        tokens: est_tokens(&format!("{title}{detail}")),
    }
}

/// Trim the sections to the budget, per-section quota first, then redistribute what is left.
///
/// Returns the number of candidates dropped per section. A caller that sees a non-zero drop
/// count knows the brief is partial and can raise the budget deliberately — which is the whole
/// difference between a budget and a truncation.
fn fit_to_budget(sections: &mut Sections, budget: usize) -> BTreeMap<String, usize> {
    let mut dropped: BTreeMap<String, usize> = BTreeMap::new();
    let mut spent = 0usize;

    // Pass 1: each section up to its quota.
    let mut kept: BTreeMap<&str, Vec<Item>> = BTreeMap::new();
    let mut leftovers: Vec<(&str, Vec<Item>)> = Vec::new();
    for (name, share) in QUOTAS {
        let quota = (budget as f32 * share) as usize;
        let items = std::mem::take(section_mut(sections, name));
        let mut take = Vec::new();
        let mut rest = Vec::new();
        let mut used = 0usize;
        for it in items {
            if used + it.tokens <= quota {
                used += it.tokens;
                take.push(it);
            } else {
                rest.push(it);
            }
        }
        spent += used;
        kept.insert(name, take);
        leftovers.push((name, rest));
    }

    // Pass 2: hand the unclaimed budget back out, in the same priority order, so a pack with
    // only decisions in it still uses its whole budget on decisions.
    for (name, rest) in leftovers {
        let mut dropped_here = 0usize;
        for it in rest {
            if spent + it.tokens <= budget {
                spent += it.tokens;
                kept.get_mut(name).expect("section seeded in pass 1").push(it);
            } else {
                dropped_here += 1;
            }
        }
        if dropped_here > 0 {
            dropped.insert(name.to_string(), dropped_here);
        }
    }

    for (name, items) in kept {
        *section_mut(sections, name) = items;
    }
    dropped
}

fn ts(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| ms.to_string())
}

/// Render the pack as the markdown an agent actually pastes into its context.
///
/// Deterministic and stable: no wall-clock anywhere, including the header (see
/// [`ContextPack::as_of_ms`]),
/// fixed section order, fixed bullet shape.
pub fn render(p: &ContextPack) -> String {
    let mut out = String::new();
    out.push_str(&format!("# loregraph context — {}\n", p.scope.repo));
    if let Some(c) = &p.scope.commit {
        out.push_str(&format!("_repo at commit {c}_\n"));
    }
    // The cursor and a human rendering of the watermark inside it. No wall-clock anywhere in
    // the pack, so two briefs over an unchanged graph are byte-identical and a cached prompt
    // prefix built from one stays valid until the memory actually moves.
    if p.as_of_ms > 0 {
        out.push_str(&format!("_cursor `{}` · memory as of {}_\n", p.cursor, ts(p.as_of_ms)));
    } else {
        out.push_str(&format!("_cursor `{}`_\n", p.cursor));
    }
    if let Some(r) = &p.reset_reason {
        out.push_str(&format!("_(full brief: {r})_\n"));
    } else if p.delta {
        out.push_str("_delta: only what changed since your last cursor_\n");
    }
    out.push('\n');

    if p.up_to_date {
        out.push_str("Nothing new since your cursor — your context is current.\n");
        return out;
    }
    if section_iter(&p.sections).all(|(_, v)| v.is_empty()) && p.dropped.is_empty() {
        // An empty brief is a real answer ("this scope has no memory yet"), and saying so is
        // what stops an agent concluding the memory server is broken. Guarded on `dropped`:
        // when the budget is what emptied the sections there *is* memory, and returning here
        // would swallow the drop notice below — the caller's only signal to ask for more.
        out.push_str(
            "No memory recorded for this scope yet — run `lore index --repo <path>` for it.\n",
        );
        return out;
    }

    let render_section = |out: &mut String, title: &str, items: &[Item], with_prov: bool| {
        if items.is_empty() {
            return;
        }
        out.push_str(&format!("## {title}\n"));
        for it in items {
            out.push_str(&format!("- {}", it.title));
            if !it.detail.is_empty() {
                out.push_str(&format!(" — {}", it.detail));
            }
            if with_prov {
                match (&it.session, &it.commit) {
                    (Some(s), Some(c)) => out.push_str(&format!(" · session {s} · commit {c}")),
                    (Some(s), None) => out.push_str(&format!(" · session {s}")),
                    (None, Some(c)) => out.push_str(&format!(" · commit {c}")),
                    (None, None) => {}
                }
            }
            out.push('\n');
        }
        out.push('\n');
    };

    render_section(&mut out, "Decisions of record", &p.sections.decisions, true);
    render_section(&mut out, "Notes", &p.sections.notes, false);
    render_section(&mut out, "Relevant to your focus", &p.sections.focus, true);
    render_section(&mut out, "Recent sessions", &p.sections.sessions, false);
    render_section(&mut out, "Files in play", &p.sections.files, false);

    if !p.dropped.is_empty() {
        let list: Vec<String> = p.dropped.iter().map(|(k, v)| format!("{v} {k}")).collect();
        out.push_str(&format!(
            "_{} did not fit the {}-token budget — raise `budget` or ask a focused question._\n",
            list.join(", "),
            p.budget_tokens
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(tokens: usize) -> Item {
        Item {
            id: "1".into(),
            kind: "decision".into(),
            title: "x".repeat(tokens * 4),
            detail: String::new(),
            when_ms: 0,
            session: None,
            commit: None,
            tokens,
        }
    }

    #[test]
    fn a_cursor_round_trips_and_every_bad_one_resets_instead_of_erroring() {
        let hash = scope_fingerprint("/repo");
        let raw = format!("{CURSOR_V1}:{hash}:1757000000000");
        assert_eq!(parse_cursor(&raw, &hash), Ok(1_757_000_000_000));
        // A cursor from another scope must not silently filter this one's memory away.
        assert!(parse_cursor(&raw, &scope_fingerprint("/other")).is_err());
        assert!(parse_cursor("garbage", &hash).is_err());
        assert!(parse_cursor(&format!("lore9:{hash}:1"), &hash).is_err());
        assert!(parse_cursor(&format!("{CURSOR_V1}:{hash}:notanumber"), &hash).is_err());
    }

    #[test]
    fn the_budget_selects_and_reports_instead_of_truncating() {
        // 10 decisions of 20 tokens each against a 100-token budget: 45 tokens of quota, then
        // the unclaimed 55 handed back — 5 fit, 5 are reported.
        let mut s = Sections { decisions: (0..10).map(|_| item(20)).collect(), ..Default::default() };
        let dropped = fit_to_budget(&mut s, 100);
        let used: usize = s.decisions.iter().map(|i| i.tokens).sum();
        assert!(used <= 100, "never exceeds the budget: {used}");
        assert_eq!(s.decisions.len() + dropped["decisions"], 10, "nothing vanishes silently");
        assert_eq!(dropped["decisions"], 5);
    }

    #[test]
    fn unclaimed_quota_is_redistributed_not_wasted() {
        // 100 tokens against a 45% quota of a 200-token budget.
        let mut s = Sections { decisions: vec![item(50), item(50)], ..Default::default() };
        let dropped = fit_to_budget(&mut s, 200);
        assert_eq!(s.decisions.len(), 2, "the empty sections' budget goes to decisions");
        assert!(dropped.is_empty());
    }
}
