//! loregraph (`lore`) — a memory knowledge-graph for AI coding-agent sessions + repos.
//!
//! Reads the chat transcripts your agents already write to disk (Claude Code today; Codex /
//! aider / Cursor / OpenRouter in later phases), fuses them with your repo, and builds a
//! persistent graph of **decisions and implementations** linked by hard provenance edges
//! (`session_id` + `commit`) back to the exact turn and code that produced them — browsable
//! on a canvas and queryable read-only by the agents themselves over MCP, so nobody
//! re-asks the model what was already decided.
//!
//! Status: PoC. See `PLAN.md` for the phased plan and `ARCHITECTURE.md` for the engine.
//!
//! The engine is built from swappable seams, each with a pure-Rust default and a
//! feature-gated heavy impl (the recall/recall pattern):
//! [`ingest::SessionSource`] · [`embed::Embedder`] · [`index::BruteForceIndex`] ·
//! [`graph::MemGraph`] · [`store::Store`] · [`systemone::SystemOne`].

pub mod api;
pub mod ask;
/// Signed evidence — detached attestations over a bundle (`STRATEGY` C4). Verification is here,
/// in the open crate, because an artifact only the vendor can check is not evidence.
pub mod attest;
/// The portable bundle — export a memory graph to one file, import/merge it on another machine.
/// Merging is an upsert, not a reconciliation (PLAN.md §5.5).
pub mod bundle;
pub mod coderepo;
/// The continuity brief — a budgeted, delta-aware context pack for a session that is starting,
/// resuming, or reconnecting (`ARCHITECTURE.md` §9.5).
pub mod context;
/// The local daemon — one process owns the data dir, clients are thin (`OPTIMIZATION-BACKLOG` I2(b)).
pub mod daemon;
pub mod decision;
pub mod embed;
pub mod git;
pub mod graph;
pub mod index;
pub mod ingest;
/// Intent routing + the onboard, finetunable classifier head: what a recall query is *for*,
/// and which [`intent::RetrievalPlan`] answers it (PLAN.md §5.4 J2/J3).
pub mod intent;
/// BYO-key LLM decision extractor (T3). The pure request-build / response-parse logic always
/// compiles + is tested; the network `extract()` is gated behind the `byo-llm` feature.
/// Need-to-know scoping — the visibility filter recall applies *before* ranking (`STRATEGY` C3).
pub mod lens;
pub mod llm;
pub mod mcp;
pub mod model;
/// Human stdout that survives a closed reader (`| head`, a quit `less`) — the
/// panic-free `println!` every subcommand prints through.
pub mod out;
pub mod redact;
/// Paths as people read them: `canonicalize` without Windows' verbatim `\\?\` prefix.
pub mod paths;
/// Peer-safe scrubbing for `lore export --share`: PII out, keyed pseudonyms in.
pub mod scrub;
/// Sealing a bundle to its recipients (`--encrypt-to`, `--identity`): the age format, post-quantum keys.
pub mod crypt;
/// Scheduled retention — the policy layer over `store::Store::forget` (`STRATEGY` C2 driver 2).
pub mod retention;
pub mod store;
/// The seam a cipher plugs into to keep a store encrypted at rest ([`store::Store::open_at_rest`]).
pub mod at_rest;
/// The System-1 judgment seam — typed questions answered with calibrated probabilities by any
/// server on the shared `POST /v1/systemone` protocol, hosted or self-hosted, behind the
/// `systemone` feature (`typesafe` is a deprecated alias). PLAN.md §5.4 J1.
pub mod systemone;
pub mod ui;

/// Crate version, surfaced by `lore version`.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Initialize tracing once (honors `RUST_LOG`; defaults to `info`).
pub fn init_tracing() {
    use tracing_subscriber::{fmt, EnvFilter};
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = fmt().with_env_filter(filter).with_target(false).try_init();
}
