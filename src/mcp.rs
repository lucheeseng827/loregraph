//! MCP memory server (the toil-reduction loop) — PLAN.md §5.
//!
//! The whole point: let the coding agent query the memory graph itself, over MCP, instead
//! of the user re-prompting the model. Built on the official `rmcp` SDK behind the `mcp`
//! cargo feature; **stdio** transport (local = trust, no token, air-gap-safe). The hosted
//! Streamable-HTTP transport is the commercial plane.
//!
//! Without the feature, the default build stays pure-Rust and `lore mcp` just prints the
//! tool contract (so the binary still documents the surface).

/// The read/write tools the MCP server exposes (the contract of record).
pub const TOOLS: &[(&str, &str)] = &[
    ("memory.context", "the continuity brief: what was decided/built before this session, budgeted to a token count, delta-aware via a cursor"),
    ("memory.search", "free-text recall over the memory graph → ranked evidence + provenance"),
    ("memory.recall_decision", "decisions about a topic, with rationale + the session/commit they were made in"),
    ("memory.related", "memories related to a file/symbol/topic (graph neighborhood)"),
    ("memory.timeline", "recent memory, newest first by when it was first seen"),
    ("memory.note", "append-only: record a new decision/note (never deletes; human-curated in the canvas)"),
];

/// Entrypoint for `lore mcp` when built WITHOUT the `mcp` feature: explain the contract and
/// how to query the same memory headlessly today.
pub fn explain() {
    crate::outln!("loregraph MCP server — build with `--features mcp` to run it over stdio (rmcp).");
    crate::outln!("Tools the agent calls instead of re-prompting the model:");
    for (name, desc) in TOOLS {
        crate::outln!("  • {name:<24} {desc}");
    }
    crate::outln!();
    crate::outln!("Today, without the feature, query the same memory headlessly:");
    crate::outln!("  lore ask \"what did we decide about <topic>\"");
    crate::outln!("See PLAN.md §5 and ARCHITECTURE.md for the MCP surface + transports.");
}

// ---------------------------------------------------------------------------
// The real rmcp stdio server (feature `mcp`).
// ---------------------------------------------------------------------------

/// Open the store at `data_dir` and serve the MCP memory tools over stdio until the client
/// disconnects. stdout is the JSON-RPC channel, so we deliberately do NOT install a
/// stdout tracing subscriber here.
#[cfg(feature = "mcp")]
pub fn serve_stdio(data_dir: &std::path::Path, read_only: bool) -> anyhow::Result<()> {
    use rmcp::ServiceExt;

    use std::sync::{Arc, Mutex};

    // A swarm posture: `--read-only` takes redb's shared lock so several agents can serve
    // memory from one graph at once; otherwise prefer read-write and degrade if another
    // process already holds the store. `memory.note` works in both modes — in read-only it
    // lands in the inbox, which the next writer drains (§9.4).
    let opened = if read_only {
        crate::store::Store::open_read_only(data_dir)?
    } else {
        crate::store::Store::open_auto(data_dir)?
    };
    let access = opened.access();
    let store = Arc::new(Mutex::new(opened));

    // Build the runtime BEFORE spawning the checkpointer: if this fails we return without ever
    // having started a thread that outlives the function.
    let runtime = tokio::runtime::Runtime::new()?;

    // `memory.note` deliberately skips the checkpoint so note latency doesn't scale with graph
    // size — which leaves notes living only in the WAL for the life of the session, and notes
    // are the one node class no re-index can rebuild. This is the other half of that bargain.
    //
    // A plain thread, not a tokio task: `save()` is synchronous, holds a std `Mutex`, and can
    // take a while on a large graph. Parking a runtime worker on it would stall the tools.
    // `stop_tx` is the shutdown signal — dropping or sending on it wakes the loop immediately,
    // so the join below doesn't wait out a full tick.
    //
    // Read-only mode has no checkpoint to run: notes are already fsynced into an inbox segment,
    // and `save()` would fail on every tick. Skipping the thread is not a degradation — the
    // durability boundary just moved from the WAL to the inbox.
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let handle = match access {
        crate::store::Access::ReadWrite => {
            let checkpointer = Arc::clone(&store);
            Some(
                std::thread::Builder::new()
                    .name("lore-checkpoint".into())
                    .spawn(move || checkpoint_loop(checkpointer, stop_rx))?,
            )
        }
        crate::store::Access::ReadOnly => None,
    };

    let served = runtime.block_on({
        let store = Arc::clone(&store);
        async move {
            let service = server::MemoryServer::from_shared(store)
                .serve(rmcp::transport::stdio())
                .await?;
            service.waiting().await?;
            Ok::<(), anyhow::Error>(())
        }
    });

    // Drain in-flight store work BEFORE anything else. `block_on` returning only means the
    // serve future finished — rmcp keeps draining handlers for a few seconds after EOF, and
    // since handlers now hand their store access to `spawn_blocking`, a `memory.note` can
    // still be mid-flight here. Dropping the runtime waits for started blocking tasks, so any
    // such note is in the WAL before we decide whether to checkpoint. Skipping this would let
    // a late note land *after* the final checkpoint and stay WAL-only, which is the exact
    // failure this whole change exists to prevent. `store` deliberately outlives the runtime.
    drop(runtime);

    // Then stop and join the checkpointer, so it can't race the final checkpoint for the lock
    // and the thread never outlives this call.
    drop(stop_tx);
    if let Some(handle) = handle {
        if let Err(e) = handle.join() {
            tracing::warn!("checkpoint thread panicked: {e:?}");
        }
    }

    // Final checkpoint on the way out, so a clean shutdown never leaves notes WAL-only.
    if access == crate::store::Access::ReadWrite {
        if let Ok(mut s) = store.lock() {
            if s.uncheckpointed() > 0 {
                if let Err(e) = s.save() {
                    tracing::warn!("final checkpoint failed: {e}");
                }
            }
        }
    }
    served
}

/// How long the store must be quiet before an idle checkpoint fires.
#[cfg(feature = "mcp")]
const CHECKPOINT_IDLE_MS: i64 = 30_000;
/// Uncheckpointed records that force one regardless of activity.
#[cfg(feature = "mcp")]
const CHECKPOINT_MAX_RECORDS: usize = 64;
/// How often the policy is evaluated.
#[cfg(feature = "mcp")]
const CHECKPOINT_TICK: std::time::Duration = std::time::Duration::from_secs(5);

/// Fold WAL-only state into redb when the server goes quiet, or when enough has piled up.
///
/// Runs until `stop` is signalled (or its sender is dropped). Each tick takes the lock only
/// long enough to evaluate the policy, and only holds it across `save()` when one is due.
#[cfg(feature = "mcp")]
fn checkpoint_loop(
    store: std::sync::Arc<std::sync::Mutex<crate::store::Store>>,
    stop: std::sync::mpsc::Receiver<()>,
) {
    use std::sync::mpsc::RecvTimeoutError;
    loop {
        // Waiting on the channel rather than sleeping means shutdown is immediate instead of
        // up to a full tick late.
        match stop.recv_timeout(CHECKPOINT_TICK) {
            Err(RecvTimeoutError::Timeout) => {}
            // Signalled, or the sender was dropped: `serve_stdio` takes it from here.
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
        }
        let now = chrono::Utc::now().timestamp_millis();
        let Ok(mut s) = store.lock() else { return }; // poisoned: the server is going down
        if s.checkpoint_due(now, CHECKPOINT_IDLE_MS, CHECKPOINT_MAX_RECORDS) {
            let pending = s.uncheckpointed();
            match s.save() {
                Ok(()) => tracing::debug!("checkpointed {pending} WAL record(s)"),
                // Keep looping: the records are still durable in the WAL, and the next tick
                // retries. Giving up here would silently stop protecting notes.
                Err(e) => tracing::warn!("checkpoint failed ({pending} record(s) pending): {e}"),
            }
        }
    }
}

/// The MCP tool server itself, public so a host can serve it over a transport other than stdio —
/// Streamable HTTP, say, with its own authorization in front. The tools and what they read and
/// write are the same either way.
#[cfg(feature = "mcp")]
pub mod server {
    use std::sync::{Arc, Mutex};

    use rmcp::handler::server::router::tool::ToolRouter;
    use rmcp::handler::server::wrapper::Parameters;
    use rmcp::model::*;
    use rmcp::{tool, tool_handler, tool_router, ErrorData as McpError, ServerHandler};
    use serde::Deserialize;

    use crate::ask;
    use crate::model::NodeId;
    use crate::store::Store;

    /// The MCP server over a shared, durable [`Store`]. Reads take a brief lock; the single
    /// write tool (`memory.note`) takes it mutably. Clone is cheap (Arc).
    #[derive(Clone)]
    pub struct MemoryServer {
        store: Arc<Mutex<Store>>,
        /// What this caller may see. Unrestricted for `lore mcp` — the local single-user server
        /// never scopes anything; a host serving several people narrows it per caller.
        lens: crate::lens::Lens,
        // Read by the `#[tool_handler]`-generated dispatch at runtime; the dead-code lint
        // doesn't trace into the macro-generated ServerHandler impl, so silence it.
        #[allow(dead_code)]
        tool_router: ToolRouter<Self>,
    }

    #[derive(Debug, Deserialize, schemars::JsonSchema)]
    struct ContextArgs {
        /// Repo to scope the brief to (a path, or the tail of one). Omit for the repo the
        /// server is running in, else the store's only repo.
        #[serde(default)]
        repo: Option<String>,
        /// What you are about to work on — biases the brief toward it.
        #[serde(default)]
        focus: Option<String>,
        /// The `cursor` from your previous brief: returns only what changed since then.
        #[serde(default)]
        since: Option<String>,
        /// Token budget for the brief (default 1500).
        #[serde(default)]
        budget: Option<usize>,
    }

    #[derive(Debug, Deserialize, schemars::JsonSchema)]
    struct SearchArgs {
        /// Free-text query to recall memory for.
        query: String,
        /// Max results (default 8).
        #[serde(default)]
        k: Option<usize>,
    }

    #[derive(Debug, Deserialize, schemars::JsonSchema)]
    struct TopicArgs {
        /// Topic to recall decisions about, e.g. "storage engine".
        topic: String,
    }

    #[derive(Debug, Deserialize, schemars::JsonSchema)]
    struct RelatedArgs {
        /// A file path, symbol, or free-text anchor to find related memory for.
        anchor: String,
    }

    #[derive(Debug, Deserialize, schemars::JsonSchema)]
    struct TimelineArgs {
        /// Max items, newest-first by first-seen (default 20).
        #[serde(default)]
        limit: Option<usize>,
    }

    #[derive(Debug, Deserialize, schemars::JsonSchema)]
    struct NoteArgs {
        /// The note / decision text to remember (append-only).
        text: String,
        /// Optional topic to scope the note under.
        #[serde(default)]
        topic: Option<String>,
    }

    fn ok_json(v: serde_json::Value) -> Result<CallToolResult, McpError> {
        let text = serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".to_string());
        Ok(CallToolResult::success(vec![Content::text(text)]))
    }

    /// Run `f` against the locked store on a blocking thread, off the async workers.
    ///
    /// The store sits behind a `std::sync::Mutex`, so taking it inside an `async fn` parks the
    /// whole worker thread until it's free — and the background checkpointer holds that mutex
    /// across a `save()` — now a delta write (§9.2), but still a redb commit and an
    /// fsync. Enough concurrent tool calls could therefore occupy every worker for the length
    /// of a checkpoint. `spawn_blocking` moves both the wait and the work onto the blocking pool,
    /// where stalling a thread is the expected cost rather than a runtime-wide one.
    async fn with_store<T, F>(store: &Arc<Mutex<Store>>, f: F) -> Result<T, McpError>
    where
        F: FnOnce(&mut Store) -> T + Send + 'static,
        T: Send + 'static,
    {
        let store = Arc::clone(store);
        tokio::task::spawn_blocking(move || {
            let mut guard = store.lock().expect("store lock");
            // A read-only server holds a *snapshot*, so its memory would otherwise be frozen at
            // process start — the failure where "anything decided today is unrecallable until
            // tomorrow's restart". Refresh it when the writer has moved on. The check is a
            // stat; the reload only happens when the file actually changed, and a failure to
            // reload is not a reason to fail the tool call — the older snapshot still answers.
            if guard.snapshot_is_stale() {
                match guard.reload() {
                    Ok(true) => tracing::debug!("refreshed the read-only snapshot"),
                    Ok(false) => {}
                    Err(e) => tracing::warn!("could not refresh the snapshot: {e}"),
                }
            }
            f(&mut guard)
        })
        .await
        .map_err(|e| McpError::internal_error(format!("store task failed: {e}"), None))
    }

    #[tool_router]
    impl MemoryServer {
        /// Share an already-wrapped store, so the background checkpointer and the tools
        /// operate on the same one.
        ///
        /// (There is deliberately no `new(store: Store)` convenience constructor: the server
        /// must not be the sole owner, or the checkpointer has nothing to checkpoint.)
        pub fn from_shared(store: Arc<Mutex<Store>>) -> Self {
            Self::from_shared_with_lens(store, crate::lens::Lens::unrestricted())
        }

        /// [`MemoryServer::from_shared`], seen through `lens`: every tool reads only what the lens
        /// shows — recall filters *before* ranking (see [`crate::lens`]), the neighbourhood and the
        /// timeline drop what it hides — and a note is written only into a scope it grants.
        ///
        /// `memory.context` refuses under a restricted lens: the continuity brief is built from the
        /// whole graph and does not take a lens yet, and a brief that leaked would be worse than
        /// none. `memory.search` answers the same questions, scoped.
        pub fn from_shared_with_lens(store: Arc<Mutex<Store>>, lens: crate::lens::Lens) -> Self {
            Self {
                store,
                lens,
                tool_router: Self::tool_router(),
            }
        }

        /// The topic a note is filed under, held to the lens. A note's topic is its scope (see
        /// [`Store::add_note`]), so under a restricted lens it must be one the lens grants — or,
        /// when none is named and the lens grants exactly one, that one. Unrestricted: as asked.
        fn note_topic(&self, asked: Option<String>) -> Result<Option<String>, McpError> {
            if self.lens.is_unrestricted() {
                return Ok(asked);
            }
            let granted = self.lens.granted();
            match asked {
                Some(t) if granted.contains(&t) => Ok(Some(t)),
                Some(t) => Err(McpError::invalid_params(
                    format!("you may not write under topic {t:?}: it is not a scope you hold"),
                    None,
                )),
                None if granted.len() == 1 => Ok(granted.iter().next().cloned()),
                None => Err(McpError::invalid_params(
                    "name a topic: a note is filed under one of your scopes",
                    None,
                )),
            }
        }

        #[tool(
            name = "memory.context",
            description = "Start here. The continuity brief for this repo: decisions of record, \
                           notes, recent sessions and the files in play — with the provenance to \
                           cite. Pass the `cursor` from your last call as `since` and you get \
                           only what changed, which is usually nothing and costs almost no \
                           tokens. Call it once when a session starts, and again after a gap."
        )]
        async fn memory_context(
            &self,
            Parameters(args): Parameters<ContextArgs>,
        ) -> Result<CallToolResult, McpError> {
            if !self.lens.is_unrestricted() {
                return Err(McpError::invalid_request(
                    "memory.context is not available to a scoped caller yet; use memory.search",
                    None,
                ));
            }
            let req = crate::context::ContextRequest {
                scope: args.repo,
                focus: args.focus,
                since: args.since,
                budget_tokens: args.budget.unwrap_or(crate::context::DEFAULT_BUDGET).clamp(64, 32_000),
            };
            let pack = with_store(&self.store, move |s| crate::context::build(s, &req)).await?;
            // The brief itself is markdown (that is what the model reads); the cursor and the
            // drop counts ride alongside so the caller can resume and can tell when the budget
            // hid something.
            ok_json(serde_json::json!({
                "cursor": pack.cursor,
                "delta": pack.delta,
                "reset": pack.reset,
                "reset_reason": pack.reset_reason,
                "up_to_date": pack.up_to_date,
                "scope": pack.scope,
                "used_tokens": pack.used_tokens,
                "budget_tokens": pack.budget_tokens,
                "dropped": pack.dropped,
                "brief": pack.markdown,
                "sections": pack.sections,
            }))
        }

        #[tool(
            name = "memory.search",
            description = "Recall memory (decisions, implementations, chat turns, code) for a free-text query; returns ranked results with provenance you can cite."
        )]
        async fn memory_search(
            &self,
            Parameters(args): Parameters<SearchArgs>,
        ) -> Result<CallToolResult, McpError> {
            let k = args.k.unwrap_or(8).min(50);
            let query = args.query.clone();
            let lens = self.lens.clone();
            let res = with_store(&self.store, move |s| {
                ask::recall_with_lens(
                    s,
                    &query,
                    k,
                    &crate::intent::RetrievalPlan::baseline(),
                    &lens,
                )
            })
            .await?;
            let results: Vec<_> = res
                .results
                .iter()
                .map(|e| {
                    serde_json::json!({
                        "id": e.id,
                        "kind": e.kind,
                        "label": e.label,
                        "snippet": e.snippet,
                        "score": e.score,
                        "why": e.why,
                        "provenance": e.provenance,
                    })
                })
                .collect();
            ok_json(serde_json::json!({
                "query": res.query,
                "degraded": res.degraded,
                "results": results,
            }))
        }

        #[tool(
            name = "memory.recall_decision",
            description = "Recall prior DECISIONS about a topic, with the rationale text and the session/commit they were made in — so you don't re-ask the model what was already decided."
        )]
        async fn memory_recall_decision(
            &self,
            Parameters(args): Parameters<TopicArgs>,
        ) -> Result<CallToolResult, McpError> {
            let topic = args.topic.clone();
            let lens = self.lens.clone();
            let res = with_store(&self.store, move |s| {
                ask::recall_with_lens(
                    s,
                    &topic,
                    20,
                    &crate::intent::RetrievalPlan::baseline(),
                    &lens,
                )
            })
            .await?;
            let decisions: Vec<_> = res
                .results
                .iter()
                .filter(|e| e.kind == "Decision")
                .map(|e| {
                    let p = e.provenance.as_ref();
                    serde_json::json!({
                        "id": e.id,
                        "topic": args.topic,
                        "decision": e.snippet,
                        "session": p.and_then(|p| p.native_session_id.clone()),
                        "commit": p.and_then(|p| p.commit.clone()),
                        "confidence": p.map(|p| p.confidence).unwrap_or(0.0),
                    })
                })
                .collect();
            ok_json(serde_json::json!(decisions))
        }

        #[tool(
            name = "memory.related",
            description = "Find memory related to a file, symbol, or topic: the graph neighborhood around the best match."
        )]
        async fn memory_related(
            &self,
            Parameters(args): Parameters<RelatedArgs>,
        ) -> Result<CallToolResult, McpError> {
            let anchor = args.anchor.clone();
            let lens = self.lens.clone();
            let found = with_store(&self.store, move |store| {
                let plan = crate::intent::RetrievalPlan::baseline();
                let res = ask::recall_with_lens(store, &anchor, 1, &plan, &lens);
                let seed = res.results.first()?;
                let id = seed.id.parse::<NodeId>().ok()?;
                let (nodes, edges) = store.graph.neighbors(id, 1);
                // The neighbourhood of a visible seed can hold hidden nodes: drop them, and every
                // edge that touches one, so the shape of what is hidden does not show either.
                let nodes: Vec<_> = nodes.into_iter().filter(|n| lens.can_see(n)).collect();
                let seen: std::collections::HashSet<_> = nodes.iter().map(|n| n.id).collect();
                let edges: Vec<_> = edges
                    .into_iter()
                    .filter(|e| seen.contains(&e.from) && seen.contains(&e.to))
                    .collect();
                let n: Vec<_> = nodes
                    .iter()
                    .map(|x| serde_json::json!({ "id": x.id.to_string(), "kind": x.kind.tag(), "label": x.label }))
                    .collect();
                let ed: Vec<_> = edges
                    .iter()
                    .map(|x| serde_json::json!({ "from": x.from.to_string(), "to": x.to.to_string(), "kind": x.kind.tag() }))
                    .collect();
                Some((seed.id.clone(), n, ed))
            })
            .await?;
            match found {
                Some((seed, n, ed)) => ok_json(
                    serde_json::json!({ "anchor": args.anchor, "seed": seed, "nodes": n, "edges": ed }),
                ),
                None => ok_json(serde_json::json!({ "anchor": args.anchor, "nodes": [], "edges": [] })),
            }
        }

        #[tool(
            name = "memory.timeline",
            description = "List recent memory nodes (newest first by when they were first seen) for a quick sense of what was decided/built lately."
        )]
        async fn memory_timeline(
            &self,
            Parameters(args): Parameters<TimelineArgs>,
        ) -> Result<CallToolResult, McpError> {
            let limit = args.limit.unwrap_or(20).min(200);
            let lens = self.lens.clone();
            let items = with_store(&self.store, move |store| {
                let mut nodes: Vec<_> = store
                    .graph
                    .nodes
                    .values()
                    .filter(|n| lens.can_see(n))
                    .collect();
                nodes.sort_by(|a, b| b.first_seen_ms.cmp(&a.first_seen_ms));
                nodes.truncate(limit);
                nodes
                    .iter()
                    .map(|x| {
                        serde_json::json!({
                            "id": x.id.to_string(),
                            "kind": x.kind.tag(),
                            "label": x.label,
                            "first_seen_ms": x.first_seen_ms,
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .await?;
            ok_json(serde_json::json!(items))
        }

        #[tool(
            name = "memory.note",
            description = "Remember a new decision/note (append-only — never deletes or overwrites). Record something you figured out so it can be recalled later."
        )]
        async fn memory_note(
            &self,
            Parameters(args): Parameters<NoteArgs>,
        ) -> Result<CallToolResult, McpError> {
            let text = args.text.trim();
            if text.is_empty() {
                return Err(McpError::invalid_params("note text cannot be empty", None));
            }
            let text = text.to_string();
            let topic = self.note_topic(args.topic.clone())?;
            let noted = with_store(&self.store, move |store| {
                store.add_note(topic.as_deref(), &text).map_err(|e| e.to_string())
            })
            .await?;
            match noted {
                Ok(id) => ok_json(serde_json::json!({ "ok": true, "id": id.to_string() })),
                Err(e) => Err(McpError::internal_error(format!("note failed: {e}"), None)),
            }
        }
    }

    #[tool_handler]
    impl ServerHandler for MemoryServer {
        fn get_info(&self) -> ServerInfo {
            // ServerInfo (InitializeResult) is #[non_exhaustive] — mutate fields off
            // default() rather than a struct literal.
            let mut info = ServerInfo::default();
            info.capabilities = ServerCapabilities::builder().enable_tools().build();
            info.instructions = Some(
                "loregraph memory: recall prior decisions/implementations from your AI chat \
                 history + repo so you don't re-ask. Call memory.context FIRST — it is the \
                 continuity brief for this repo and returns a cursor; pass that cursor back as \
                 `since` later and you only pay tokens for what changed. Then memory.search, \
                 memory.recall_decision, memory.related, memory.timeline, and memory.note \
                 (append-only) for anything specific."
                    .to_string(),
            );
            info
        }
    }
}
