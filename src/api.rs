//! HTTP API + canvas SPA (axum) — the renderer-blind JSON contract (PLAN.md §6).
//!
//! Endpoints (neutral JSON so Cytoscape/Sigma/the PoC renderer are interchangeable):
//! - `GET /healthz`
//! - `GET /v1/version`                       — which build is answering
//! - `GET /v1/graph?limit=&types=`           — a bounded slice (canvas boot)
//! - `GET /v1/graph/neighbors?id=&depth=&limit=` — BFS neighborhood, capped (anti-hairball on-open call)
//! - `GET /v1/summary?top=`                  — counts by kind + the most connected of each
//! - `GET /v1/search?q=&k=`                 — ranked recall (degrades to lexical, never errors)
//! - `GET /v1/context?repo=&focus=&since=&budget=` — the continuity brief (§9.5)
//! - `GET /v1/node/{id}`                     — side-panel detail + provenance
//! - `GET /v1/timeline?limit=`              — nodes by first-seen (time-scrub)
//! - `GET /v1/history?limit=`               — the dated events, oldest first (the replay's axis)
//! - `GET /v1/history/context?since=&until=&top=` — what a period amounts to: counts, sizes, who, where
//! - `GET /v1/history/frame?since=&until=&tail=&fanout=` — the graph as of a moment (one replay frame)
//! - `*` fallback                            — the embedded SPA (see [`crate::ui`])
//!
//! Node ids are `u128`, so the wire serializes them as **strings** (JS-number-safe).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::ask;
use crate::context::{ContextPack, ContextRequest};
use crate::model::{Edge, Node, NodeId, NodeKind, Provenance};
use crate::store::Store;

/// What every handler shares: the store, and what is worth working out once about it.
///
/// `serve` holds the store behind an `Arc` and never writes to it, so anything derived from
/// the graph is good for the life of the process.
struct App {
    store: Arc<Store>,
    /// The dated events, oldest first — see [`events`]. The replay asks for a frame on every
    /// step, and finding the events means reading every node in the graph; sorted once here,
    /// a frame costs its window rather than the whole store.
    events: std::sync::OnceLock<Vec<NodeId>>,
}

impl std::ops::Deref for App {
    type Target = Store;
    fn deref(&self) -> &Store {
        &self.store
    }
}

type Shared = Arc<App>;

/// Attributes kept out of bulk listings and sent only by `/v1/node/{id}`: a commit's whole
/// message and its path list are kilobytes each, and a frame carries forty commits.
const DETAIL_ONLY_ATTRS: [&str; 2] = ["message", "changed_paths"];

#[derive(Serialize)]
struct WireNode {
    id: String,
    kind: String,
    label: String,
    /// The distilled summary, not the full body (T2): bulk graph/neighbors responses stay
    /// small. The full `body` is only included on the `/v1/node/{id}` drill-down.
    summary: String,
    /// Full text — populated only by [`WireNode::detail`] (the per-node fetch); omitted from
    /// bulk responses so a 400-node graph payload doesn't carry every paragraph.
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<String>,
    provenance: Option<Provenance>,
    attrs: BTreeMap<String, String>,
    first_seen_ms: i64,
    last_updated_ms: i64,
}

impl WireNode {
    /// Lightweight form for bulk listings (graph / neighbors / timeline / search): summary,
    /// no body.
    fn bulk(n: &Node) -> Self {
        WireNode {
            id: n.id.to_string(),
            kind: n.kind.tag().to_string(), // stable wire tag, not Debug output
            label: n.label.clone(),
            // Prefer the summary; for legacy nodes with no summary, derive from body; for code
            // atoms (no summary, no body) the label already is the gist.
            summary: if !n.summary.is_empty() {
                n.summary.clone()
            } else if !n.body.is_empty() {
                crate::model::summarize(&n.body)
            } else {
                n.label.clone()
            },
            body: None,
            provenance: n.provenance.clone(),
            attrs: n
                .attrs
                .iter()
                .filter(|(k, _)| !DETAIL_ONLY_ATTRS.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            first_seen_ms: n.first_seen_ms,
            last_updated_ms: n.last_updated_ms,
        }
    }

    /// Full form for the `/v1/node/{id}` drill-down: includes the complete `body`.
    fn detail(n: &Node) -> Self {
        let mut w = Self::bulk(n);
        w.body = Some(n.body.clone());
        w.attrs = n.attrs.clone();
        w
    }
}

impl From<&Node> for WireNode {
    fn from(n: &Node) -> Self {
        WireNode::bulk(n)
    }
}

#[derive(Serialize)]
struct WireEdge {
    from: String,
    to: String,
    kind: String,
    weight: f32,
}

impl From<&Edge> for WireEdge {
    fn from(e: &Edge) -> Self {
        WireEdge {
            from: e.from.to_string(),
            to: e.to.to_string(),
            kind: e.kind.tag().to_string(),
            weight: e.weight,
        }
    }
}

#[derive(Serialize)]
struct WireGraph {
    nodes: Vec<WireNode>,
    edges: Vec<WireEdge>,
    /// `/v1/graph/neighbors` only: how many neighbors the seed has, before `limit`. When it
    /// exceeds `nodes.len() - 1` the response is a part, and the caller can say so.
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<usize>,
}

/// Build the axum app (router + state + SPA fallback). Exposed so tests can drive it
/// without binding a socket.
pub fn build_router(store: Arc<Store>) -> Router {
    let app: Shared = Arc::new(App { store, events: std::sync::OnceLock::new() });
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/version", get(version))
        .route("/v1/graph", get(graph))
        .route("/v1/graph/neighbors", get(neighbors))
        .route("/v1/summary", get(summary))
        .route("/v1/search", get(search))
        .route("/v1/context", get(context))
        .route("/v1/node/{id}", get(node))
        .route("/v1/timeline", get(timeline))
        .route("/v1/history", get(history))
        .route("/v1/history/frame", get(history_frame))
        .route("/v1/history/context", get(history_context))
        .fallback(crate::ui::serve_asset)
        .with_state(app)
}

/// Run the API + canvas. Binds loopback by default so it never listens on the network unasked.
pub async fn serve(addr: SocketAddr, store: Store) -> anyhow::Result<()> {
    let app = build_router(Arc::new(store));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("loregraph canvas + API on http://{addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

#[derive(Serialize)]
struct Version {
    name: &'static str,
    version: &'static str,
    /// The opt-in cargo features this binary was built with, so "does this build sign?" has
    /// an answer that is not "try it and read the error".
    features: Vec<&'static str>,
}

/// Which build is answering. The canvas shows it beside the name; it is also what to quote
/// in a bug report.
async fn version() -> Json<Version> {
    let features = FEATURES.iter().filter(|(on, _)| *on).map(|(_, name)| *name).collect();
    Json(Version { name: "loregraph", version: env!("CARGO_PKG_VERSION"), features })
}

/// Every Cargo feature, and whether this build has it. A test holds it to `Cargo.toml`: `encrypt`
/// shipped in 0.4 without being added here, so `/v1/version` said a release build could not open
/// a sealed bundle when it could.
const FEATURES: &[(bool, &str)] = &[
    (cfg!(feature = "mcp"), "mcp"),
    (cfg!(feature = "attest"), "attest"),
    (cfg!(feature = "encrypt"), "encrypt"),
    (cfg!(feature = "neural"), "neural"),
    (cfg!(feature = "byo-llm"), "byo-llm"),
    (cfg!(feature = "systemone"), "systemone"),
    (cfg!(feature = "index-hnsw"), "index-hnsw"),
];

#[derive(Deserialize)]
struct GraphParams {
    limit: Option<usize>,
    /// comma-separated NodeKind debug names (e.g. `Decision,Session`)
    types: Option<String>,
}

async fn graph(State(s): State<Shared>, Query(p): Query<GraphParams>) -> Json<WireGraph> {
    let limit = p.limit.unwrap_or(400).min(5000);
    let want: Option<Vec<String>> = p
        .types
        .map(|t| t.split(',').map(|x| x.trim().to_string()).collect());

    let mut nodes: Vec<&Node> = s
        .graph
        .nodes
        .values()
        .filter(|n| match &want {
            Some(ks) => ks.iter().any(|k| k.eq_ignore_ascii_case(n.kind.tag())),
            None => true,
        })
        .collect();
    // newest first, then cap
    nodes.sort_by(|a, b| b.last_updated_ms.cmp(&a.last_updated_ms));
    nodes.truncate(limit);

    let ids: std::collections::HashSet<NodeId> =
        nodes.iter().map(|n| n.id).collect();
    let edges: Vec<WireEdge> = s
        .graph
        .edges
        .iter()
        .filter(|e| ids.contains(&e.from) && ids.contains(&e.to))
        .map(WireEdge::from)
        .collect();
    Json(WireGraph {
        nodes: nodes.iter().map(|n| WireNode::from(*n)).collect(),
        edges,
        total: None,
    })
}

/// The continuity brief (§9.5) — the same pack `lore context` and the MCP `memory.context` tool
/// return, over HTTP for anything that speaks neither.
///
/// A read: it takes no lock beyond the one this process already holds, so a swarm can poll it.
async fn context(State(s): State<Shared>, Query(p): Query<ContextParams>) -> Json<ContextPack> {
    let req = ContextRequest {
        scope: p.repo,
        focus: p.focus,
        since: p.since,
        budget_tokens: p.budget.unwrap_or(crate::context::DEFAULT_BUDGET).clamp(64, 32_000),
    };
    Json(crate::context::build(&s, &req))
}

#[derive(Deserialize)]
struct ContextParams {
    repo: Option<String>,
    focus: Option<String>,
    since: Option<String>,
    budget: Option<usize>,
}

#[derive(Deserialize)]
struct NeighborParams {
    id: String,
    depth: Option<usize>,
    limit: Option<usize>,
}

/// Bounded on purpose. A hub's neighborhood is most of the graph — a repo node touches nearly
/// every file and commit — and the canvas merges whatever comes back, so an uncapped answer
/// turned one click into thousands of nodes. `total` says what the cap left out.
async fn neighbors(State(s): State<Shared>, Query(p): Query<NeighborParams>) -> Json<WireGraph> {
    let Ok(id) = p.id.parse::<NodeId>() else {
        return Json(WireGraph { nodes: vec![], edges: vec![], total: None });
    };
    let depth = p.depth.unwrap_or(1).min(3);
    let limit = p.limit.unwrap_or(200).min(2000);
    let (ns, es, total) = s.graph.neighbors_capped(id, depth, limit);
    Json(WireGraph {
        nodes: ns.iter().map(WireNode::from).collect(),
        edges: es.iter().map(WireEdge::from).collect(),
        total: Some(total),
    })
}

#[derive(Deserialize)]
struct SummaryParams {
    top: Option<usize>,
}

#[derive(Serialize)]
struct SummaryNode {
    id: String,
    label: String,
    /// Edges touching this node, in the whole graph — what "top" is ranked by.
    degree: usize,
    last_updated_ms: i64,
}

#[derive(Serialize)]
struct KindSummary {
    kind: String,
    count: usize,
    top: Vec<SummaryNode>,
}

#[derive(Serialize)]
struct Summary {
    nodes: usize,
    edges: usize,
    kinds: Vec<KindSummary>,
    /// Which agents this memory came from, and the models they ran — see [`AgentUse`].
    agents: Vec<AgentUse>,
}

#[derive(Serialize)]
struct ModelUse {
    model: String,
    turns: usize,
}

/// One agent's share of some part of the graph.
#[derive(Serialize)]
struct AgentUse {
    /// The connector's tag: `claude_code`, `codex`, `aider`.
    agent: String,
    sessions: usize,
    turns: usize,
    /// The models that wrote its turns, most turns first. Empty when the transcripts did not
    /// name one, or were indexed before models were read — not when no model was used.
    models: Vec<ModelUse>,
    /// Commits made while one of this agent's sessions was open. **During, not by**: git
    /// records an author, not an agent, and two agents with sessions open at once both count
    /// the commit. Only on a period's context.
    #[serde(skip_serializing_if = "Option::is_none")]
    commits_during: Option<usize>,
}

/// The agent a node came from, for the kinds that come from one. A commit's source is git
/// and a manual note's is whoever wrote it; neither is an agent's work.
fn agent_of(n: &Node) -> Option<&str> {
    if !matches!(
        n.kind,
        NodeKind::Session
            | NodeKind::Turn
            | NodeKind::Decision
            | NodeKind::Implementation
            | NodeKind::Pattern
            | NodeKind::DebtSignal
    ) {
        return None;
    }
    n.attrs
        .get("agent")
        .map(String::as_str)
        .or_else(|| n.provenance.as_ref().map(|p| p.source_tool.as_str()))
        .filter(|a| !a.is_empty() && !matches!(*a, "git" | "mcp" | "manual"))
}

/// Count sessions, turns and models per agent over `nodes`. A session is counted from its own
/// node or from any of its turns, so a period that holds the middle of a session still counts
/// it once.
fn agent_use<'a>(nodes: impl Iterator<Item = &'a Node>) -> Vec<AgentUse> {
    #[derive(Default)]
    struct Acc<'a> {
        sessions: std::collections::BTreeSet<&'a str>,
        turns: usize,
        models: BTreeMap<&'a str, usize>,
    }
    let mut by_agent: BTreeMap<&str, Acc> = BTreeMap::new();
    for n in nodes {
        let Some(agent) = agent_of(n) else { continue };
        if !matches!(n.kind, NodeKind::Session | NodeKind::Turn) {
            continue;
        }
        let acc = by_agent.entry(agent).or_default();
        if let Some(sid) = n.provenance.as_ref().and_then(|p| p.native_session_id.as_deref()) {
            acc.sessions.insert(sid);
        }
        if n.kind == NodeKind::Turn {
            acc.turns += 1;
            if let Some(m) = n.attrs.get("model") {
                *acc.models.entry(m.as_str()).or_default() += 1;
            }
        }
    }
    let mut out: Vec<AgentUse> = by_agent
        .into_iter()
        .map(|(agent, acc)| {
            let mut models: Vec<ModelUse> =
                acc.models.into_iter().map(|(m, turns)| ModelUse { model: m.to_string(), turns }).collect();
            models.sort_by(|a, b| b.turns.cmp(&a.turns).then(a.model.cmp(&b.model)));
            AgentUse {
                agent: agent.to_string(),
                sessions: acc.sessions.len(),
                turns: acc.turns,
                models,
                commits_during: None,
            }
        })
        .collect();
    out.sort_by(|a, b| b.turns.cmp(&a.turns).then(a.agent.cmp(&b.agent)));
    out
}

/// What is in the graph, by kind: how many of each, and the most connected few. Counted over
/// the whole store, not the slice a canvas happens to hold — the canvas boots with 400 nodes
/// of a graph that may hold a hundred thousand, and its own chips can only describe those.
///
/// "Top" is by degree, ties to the most recently updated and then by id, so it is stable
/// between calls on an unchanged graph.
async fn summary(State(s): State<Shared>, Query(p): Query<SummaryParams>) -> Json<Summary> {
    let top = p.top.unwrap_or(5).min(50);
    let mut by_kind: BTreeMap<&'static str, Vec<&Node>> = BTreeMap::new();
    for n in s.graph.nodes.values() {
        by_kind.entry(n.kind.tag()).or_default().push(n);
    }
    let mut kinds: Vec<KindSummary> = by_kind
        .into_iter()
        .map(|(kind, nodes)| {
            let mut ranked: Vec<(usize, &Node)> =
                nodes.iter().map(|n| (s.graph.degree(n.id), *n)).collect();
            ranked.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then(b.1.last_updated_ms.cmp(&a.1.last_updated_ms))
                    .then(a.1.id.cmp(&b.1.id))
            });
            KindSummary {
                kind: kind.to_string(),
                count: nodes.len(),
                top: ranked
                    .into_iter()
                    .take(top)
                    .map(|(degree, n)| SummaryNode {
                        id: n.id.to_string(),
                        label: n.label.clone(),
                        degree,
                        last_updated_ms: n.last_updated_ms,
                    })
                    .collect(),
            }
        })
        .collect();
    kinds.sort_by(|a, b| b.count.cmp(&a.count).then(a.kind.cmp(&b.kind)));
    Json(Summary {
        nodes: s.graph.nodes.len(),
        // live, not `edges.len()`: a forgotten node's edge records stay in the list
        edges: s.graph.live_edges().count(),
        kinds,
        agents: agent_use(s.graph.nodes.values()),
    })
}

#[derive(Deserialize)]
struct SearchParams {
    q: String,
    k: Option<usize>,
}

async fn search(State(s): State<Shared>, Query(p): Query<SearchParams>) -> Json<ask::RecallResult> {
    Json(ask::recall(&s, &p.q, p.k.unwrap_or(12).min(100)))
}

#[derive(Serialize)]
struct NodeResponse {
    node: Option<WireNode>,
}

async fn node(State(s): State<Shared>, Path(id): Path<String>) -> Json<NodeResponse> {
    let node = id
        .parse::<NodeId>()
        .ok()
        .and_then(|nid| s.graph.get(nid))
        .map(WireNode::detail);
    Json(NodeResponse { node })
}

#[derive(Deserialize)]
struct TimelineParams {
    limit: Option<usize>,
}

async fn timeline(State(s): State<Shared>, Query(p): Query<TimelineParams>) -> Json<Vec<WireNode>> {
    let limit = p.limit.unwrap_or(200).min(2000);
    let mut nodes: Vec<&Node> = s.graph.nodes.values().collect();
    nodes.sort_by(|a, b| a.first_seen_ms.cmp(&b.first_seen_ms));
    nodes.truncate(limit);
    Json(nodes.iter().map(|n| WireNode::from(*n)).collect())
}
/// The kinds whose `first_seen_ms` is when the thing *happened* — a commit's author time, a
/// turn's timestamp. Code atoms (files, symbols, frameworks) are stamped with when `lore index`
/// read them, which is one instant for the whole repo, so a replay over them would show
/// everything arriving at once and mean nothing. They enter a frame only as what an event
/// touched.
fn is_event(n: &Node) -> bool {
    matches!(
        n.kind,
        NodeKind::Session
            | NodeKind::Turn
            | NodeKind::Decision
            | NodeKind::Implementation
            | NodeKind::Pattern
            | NodeKind::DebtSignal
            | NodeKind::Commit
    )
}

/// Every event, oldest first; ties by id so the order is the same on every call. The order is
/// worked out on the first call and kept (see [`App::events`]).
fn events(s: &App) -> Vec<&Node> {
    let ids = s.events.get_or_init(|| {
        let mut ev: Vec<&Node> = s.graph.nodes.values().filter(|n| is_event(n)).collect();
        ev.sort_by(|a, b| a.first_seen_ms.cmp(&b.first_seen_ms).then(a.id.cmp(&b.id)));
        ev.into_iter().map(|n| n.id).collect()
    });
    ids.iter().filter_map(|id| s.graph.nodes.get(id)).collect()
}

#[derive(Deserialize)]
struct HistoryParams {
    limit: Option<usize>,
}

#[derive(Serialize)]
struct HistoryEvent {
    id: String,
    kind: String,
    label: String,
    /// When it happened, ms since the epoch.
    t: i64,
    /// The agent whose session this came from; absent for a commit.
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    /// The model that wrote it, for a turn whose transcript named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
}

#[derive(Serialize)]
struct History {
    /// How many events the graph holds. More than `events.len()` means `limit` cut the list,
    /// and it cut the *oldest*: the replay keeps the recent end.
    total: usize,
    events: Vec<HistoryEvent>,
}

/// The replay's axis: what happened and when, without bodies or edges — a few dozen bytes an
/// event, so a client can hold the whole history and scrub it without asking again.
async fn history(State(s): State<Shared>, Query(p): Query<HistoryParams>) -> Json<History> {
    let limit = p.limit.unwrap_or(5000).min(20_000);
    let ev = events(&s);
    let total = ev.len();
    let skip = total.saturating_sub(limit);
    Json(History {
        total,
        events: ev[skip..]
            .iter()
            .map(|n| HistoryEvent {
                id: n.id.to_string(),
                kind: n.kind.tag().to_string(),
                label: n.label.clone(),
                t: n.first_seen_ms,
                agent: agent_of(n).map(str::to_string),
                model: n.attrs.get("model").cloned(),
            })
            .collect(),
    })
}

#[derive(Deserialize)]
struct FrameParams {
    since: Option<i64>,
    until: Option<i64>,
    tail: Option<usize>,
    fanout: Option<usize>,
}

/// One frame of the replay: the last `tail` events at or before `until`, each with up to
/// `fanout` of what it touched, and the edges among all of it.
///
/// Stateless on purpose — a frame is a function of `until`, so scrubbing backward is the same
/// request as playing forward and nothing has to be undone. A trailing window rather than
/// everything-so-far, because "so far" grows into the hairball the canvas exists to avoid.
///
/// `total` is how many events there are at or before `until` (and, given `since`, at or
/// after it).
async fn history_frame(State(s): State<Shared>, Query(p): Query<FrameParams>) -> Json<WireGraph> {
    let tail = p.tail.unwrap_or(40).clamp(1, 500);
    let fanout = p.fanout.unwrap_or(10).min(50);
    // "Now", as documented — not the end of time, which would put a commit with a clock set
    // ahead into a frame of the present.
    let until = p.until.unwrap_or_else(|| chrono::Utc::now().timestamp_millis());

    let ev = events(&s);
    let upto = ev.partition_point(|n| n.first_seen_ms <= until);
    // `since` is the start of the period being replayed: the trailing window stops there
    // instead of reaching back into what the viewer cut off.
    let from = p
        .since
        .map_or(0, |since| ev.partition_point(|n| n.first_seen_ms < since))
        .min(upto);
    let window = &ev[upto.saturating_sub(tail).max(from)..upto];

    // Events first, so the cap below can never drop one in favour of something it touched.
    const MAX_NODES: usize = 2000;
    let mut ids: Vec<NodeId> = window.iter().map(|n| n.id).collect();
    let mut seen: std::collections::HashSet<NodeId> = ids.iter().copied().collect();
    // Newest event first: when the cap bites, it is the oldest events that go without context.
    // Whoever wrote a commit always comes with it. The fan-out below keeps the most recently
    // updated neighbors, and a commit's files — all stamped by the last index run — would
    // otherwise push its author out of every frame.
    for n in window.iter().filter(|n| n.kind == NodeKind::Commit) {
        for id in s.graph.neighbor_ids(n.id) {
            if s.graph.nodes.get(&id).is_some_and(|x| x.kind == NodeKind::Person) && seen.insert(id) {
                ids.push(id);
            }
        }
    }
    'fill: for n in window.iter().rev() {
        let (near, _, _) = s.graph.neighbors_capped(n.id, 1, fanout);
        // An event reaches other events — a session contains every one of its turns — and the
        // ones after `until` have not happened yet in this frame.
        let mut near: Vec<NodeId> = near
            .iter()
            .filter(|x| !(is_event(x) && x.first_seen_ms > until))
            .map(|x| x.id)
            .collect();
        near.sort_unstable(); // `neighbors_capped` returns a set's order; keep frames stable
        for id in near {
            if seen.insert(id) {
                if ids.len() >= MAX_NODES {
                    break 'fill;
                }
                ids.push(id);
            }
        }
    }

    let kept: std::collections::HashSet<NodeId> = ids.iter().copied().collect();
    let edges: Vec<WireEdge> = s
        .graph
        .live_edges()
        .filter(|e| kept.contains(&e.from) && kept.contains(&e.to))
        .map(WireEdge::from)
        .collect();
    Json(WireGraph {
        nodes: ids
            .iter()
            .filter_map(|id| s.graph.nodes.get(id))
            .map(WireNode::from)
            .collect(),
        edges,
        total: Some(upto - from),
    })
}
#[derive(Deserialize)]
struct ContextRangeParams {
    since: Option<i64>,
    until: Option<i64>,
    top: Option<usize>,
}

#[derive(Serialize)]
struct Ranked {
    /// The node to open, when there is one. An author named on a commit indexed before
    /// authors were nodes has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    label: String,
    /// For a file, its repo-relative path — basenames collide.
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    /// How many commits in the period.
    commits: usize,
}

#[derive(Serialize)]
struct PeriodContext {
    /// First and last event in the period; `None` when nothing happened in it.
    from_ms: Option<i64>,
    to_ms: Option<i64>,
    /// Events in the period, by kind.
    events: BTreeMap<String, usize>,
    commits: usize,
    /// Summed over the commits that recorded them. `sized_commits` says how many did: a
    /// graph indexed before diff sizes were kept has commits and no sizes, and a total over
    /// some of them must not read as a total over all.
    files_changed: u64,
    insertions: u64,
    deletions: u64,
    sized_commits: usize,
    /// Distinct files touched, among the files the index read.
    files_touched: usize,
    top_files: Vec<Ranked>,
    authors: Vec<Ranked>,
    /// The newest decisions in the period, newest first.
    decisions: Vec<Ranked>,
    /// Who did the period's agent work, with the models they ran and the commits made while
    /// their sessions were open.
    agents: Vec<AgentUse>,
}

/// What a period of the history amounts to — the replay's running commentary. The same
/// `since`/`until` as a frame, but a count of everything in between rather than a picture of
/// its tail: a frame shows a sample of what forty commits touched, this says how much all of
/// them changed, where, and who did it.
async fn history_context(
    State(s): State<Shared>,
    Query(p): Query<ContextRangeParams>,
) -> Json<PeriodContext> {
    let top = p.top.unwrap_or(8).min(50);
    let until = p.until.unwrap_or(i64::MAX);
    let ev = events(&s);
    let upto = ev.partition_point(|n| n.first_seen_ms <= until);
    let from = p
        .since
        .map_or(0, |since| ev.partition_point(|n| n.first_seen_ms < since))
        .min(upto);
    let window = &ev[from..upto];

    let num = |n: &Node, k: &str| n.attrs.get(k).and_then(|v| v.parse::<u64>().ok());
    let mut events_by_kind: BTreeMap<String, usize> = BTreeMap::new();
    let (mut commits, mut sized, mut files_changed, mut ins, mut del) = (0usize, 0usize, 0u64, 0u64, 0u64);
    let mut by_file: std::collections::HashMap<NodeId, usize> = std::collections::HashMap::new();
    let mut by_author: BTreeMap<String, usize> = BTreeMap::new();
    for n in window {
        *events_by_kind.entry(n.kind.tag().to_string()).or_default() += 1;
        if n.kind != NodeKind::Commit {
            continue;
        }
        commits += 1;
        files_changed += num(n, "files_changed").unwrap_or(0);
        if let (Some(a), Some(d)) = (num(n, "insertions"), num(n, "deletions")) {
            sized += 1;
            ins += a;
            del += d;
        }
        if let Some(a) = n.attrs.get("author").filter(|a| !a.trim().is_empty()) {
            *by_author.entry(a.trim().to_string()).or_default() += 1;
        }
        for id in s.graph.neighbor_ids(n.id) {
            if s.graph.nodes.get(&id).is_some_and(|x| x.kind == NodeKind::File) {
                *by_file.entry(id).or_default() += 1;
            }
        }
    }

    // Commits "during" an agent: the commit's time falls inside one of that agent's sessions,
    // from its first turn to its last activity. Sessions from anywhere in the graph, not only
    // this period — a session that began before `since` is still open inside it.
    let spans: Vec<(&str, i64, i64)> = s
        .graph
        .nodes
        .values()
        .filter(|n| n.kind == NodeKind::Session)
        .filter_map(|n| {
            let agent = agent_of(n)?;
            let end = n.attrs.get("last_activity_ms").and_then(|v| v.parse::<i64>().ok())?;
            Some((agent, n.first_seen_ms, end))
        })
        .collect();
    let mut during: BTreeMap<&str, usize> = BTreeMap::new();
    for c in window.iter().filter(|n| n.kind == NodeKind::Commit) {
        let open: std::collections::BTreeSet<&str> = spans
            .iter()
            .filter(|(_, from, to)| (*from..=*to).contains(&c.first_seen_ms))
            .map(|(a, _, _)| *a)
            .collect();
        for a in open {
            *during.entry(a).or_default() += 1;
        }
    }
    let mut agents = agent_use(window.iter().copied());
    for a in &mut agents {
        a.commits_during = Some(during.get(a.agent.as_str()).copied().unwrap_or(0));
    }

    let files_touched = by_file.len();
    let mut files: Vec<(usize, &Node)> = by_file
        .into_iter()
        .filter_map(|(id, c)| s.graph.nodes.get(&id).map(|n| (c, n)))
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.id.cmp(&b.1.id)));
    let mut authors: Vec<(usize, String)> = by_author.into_iter().map(|(a, c)| (c, a)).collect();
    authors.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));

    Json(PeriodContext {
        from_ms: window.first().map(|n| n.first_seen_ms),
        to_ms: window.last().map(|n| n.first_seen_ms),
        events: events_by_kind,
        commits,
        files_changed,
        insertions: ins,
        deletions: del,
        sized_commits: sized,
        files_touched,
        top_files: files
            .into_iter()
            .take(top)
            .map(|(c, n)| Ranked {
                id: Some(n.id.to_string()),
                label: n.label.clone(),
                path: n.attrs.get("path").cloned(),
                commits: c,
            })
            .collect(),
        authors: authors
            .into_iter()
            .take(top)
            .map(|(c, a)| {
                let id = crate::model::node_id(NodeKind::Person, &a);
                Ranked {
                    id: s.graph.nodes.contains_key(&id).then(|| id.to_string()),
                    label: a,
                    path: None,
                    commits: c,
                }
            })
            .collect(),
        decisions: window
            .iter()
            .rev()
            .filter(|n| n.kind == NodeKind::Decision)
            .take(top)
            .map(|n| Ranked { id: Some(n.id.to_string()), label: n.label.clone(), path: None, commits: 0 })
            .collect(),
        agents,
    })
}

#[cfg(test)]
mod feature_list_tests {
    use super::*;

    #[test]
    fn version_lists_every_cargo_feature() {
        // `typesafe` is a deprecated alias of `systemone`; `default` is not a feature of its own.
        let manifest = include_str!("../Cargo.toml");
        let section = manifest.split("[features]").nth(1).expect("a [features] table");
        let section = section.split("\n[").next().unwrap();
        let declared: Vec<&str> = section
            .lines()
            .filter_map(|l| l.split_once('=').map(|(k, _)| k.trim()))
            .filter(|k| !k.is_empty() && !k.starts_with('#') && *k != "default" && *k != "typesafe")
            .collect();
        assert!(declared.contains(&"encrypt"), "parsed the table: {declared:?}");
        let listed: Vec<&str> = FEATURES.iter().map(|(_, n)| *n).collect();
        for f in &declared {
            assert!(listed.contains(f), "feature `{f}` is missing from /v1/version's FEATURES");
        }
    }
}
