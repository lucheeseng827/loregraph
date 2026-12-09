//! **The portable bundle** — how a memory graph leaves one machine and arrives on another.
//!
//! ## Why a file, and not a server
//! Everything else about loregraph is local by construction, and the beachhead is shops that
//! cannot upload a transcript anywhere. So "share my graph" has to mean a **file you can hand
//! someone**, not an endpoint they connect to. One artifact, no service, no account, no network:
//! `lore export > team.lorebundle`, send it however you already send files, `lore import`.
//!
//! ## Why merging is safe
//! A bundle is imported by **upsert**, not by reconciliation. Node identity is
//! `blake3(kind ‖ identity)`, so the graph is a set of content-addressed facts — a join
//! semilattice for everything except deletion, which loregraph does not do. Two people who both
//! decided "use redb" converge on one node; two people who decided differently keep both, and
//! the existing `Supersedes` machinery (explicit, auditable) is how that gets resolved. **There
//! is no merge conflict to get wrong**, which is the property that makes this cheap.
//!
//! ## What is worth sending
//! Most of a graph is *derived* — turns, code atoms, commits — and rebuildable by re-running
//! `lore index` over transcripts and a repo that still exist. But those live on the *source*
//! machine, so a recipient cannot rebuild anything. And three things can never be rebuilt, by
//! anyone:
//!
//! | Irreplaceable | Why |
//! |---|---|
//! | manual notes (`memory.note`) | no upstream source exists — they were typed, not extracted |
//! | intent labels | the user's own judgments about their own phrasing |
//! | the trained onboard head | fitted from those labels against a specific embedder |
//!
//! Hence two scopes: [`Scope::All`] (the working graph, so a recipient gets something that
//! *performs*) and [`Scope::Authored`] (only the irreplaceable part — small, and the honest unit
//! of "my knowledge" as opposed to "my machine's cache").
//!
//! ## Why vectors are omitted by default
//! Embeddings are meaningless across embedders, and the store refuses a mismatch at open. Rather
//! than make a bundle only importable by someone running your exact embedder, a bundle records
//! **which nodes had a vector** and lets the importer reproduce that coverage with *its own*
//! embedder. A re-embedded vector is not bit-identical to the source's — it is a vector in the
//! recipient's space, which is the only kind that would have worked for them anyway.
//! `--with-vectors` carries them verbatim for the same-embedder case (a backup, a second machine
//! of your own), and import drops them rather than failing if the embedder turns out to differ.
//!
//! ## Format
//! JSONL: line 1 is a [`Manifest`], every later line is a [`Record`]. Deliberately the dullest
//! format available — streamable, `grep`-able, diffable in review, and readable by anything. The
//! bundle carries **its own** [`BUNDLE_FORMAT`] version, independent of the store's on-disk
//! format, because an artifact people send each other needs a compatibility promise that does
//! not move every time the store's internals do.

use std::io::{BufRead, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use anyhow::Context as _;

use crate::intent::{self, Label, OnboardHead};
use crate::model::{Edge, Node, NodeId};
use crate::store::{MergeStats, Store};

/// The bundle format version. Bump on any change a reader could misinterpret; a reader refuses a
/// **newer** bundle rather than guessing at fields it does not know.
pub const BUNDLE_FORMAT: u32 = 1;

/// The conventional file extension. Nothing enforces it — a bundle is JSONL and stdout works.
pub const EXTENSION: &str = "lorebundle";

/// How much of the graph to carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// The whole working graph, so the recipient gets a graph that performs rather than a seed
    /// they cannot grow. The default, and what "share my graph" ordinarily means.
    All,
    /// Only what no re-index could ever reproduce: manual notes, intent labels, the trained head.
    /// Small, and the right unit when the recipient has their own copy of the same repos and
    /// transcripts and only wants your judgments.
    Authored,
}

impl Scope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Scope::All => "all",
            Scope::Authored => "authored",
        }
    }

    pub fn parse(s: &str) -> Option<Scope> {
        match s.trim().to_lowercase().as_str() {
            "all" => Some(Scope::All),
            "authored" | "notes" => Some(Scope::Authored),
            _ => None,
        }
    }
}

impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a bundle says about itself. The first line of the file.
///
/// Read this before trusting the rest: it is how `lore import --dry-run` can tell you what you
/// are about to accept without applying any of it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    /// Always `"manifest"` — so a reader can reject a file whose first line is a record.
    pub kind: String,
    pub bundle_format: u32,
    /// The `lore` version that wrote it, for a human reading a failure.
    pub lore_version: String,
    /// The store format it was written from. Informational: a bundle is deliberately decoupled
    /// from it, so a mismatch here is not a reason to refuse.
    pub store_format_hint: Option<u32>,
    pub created_ms: i64,
    pub scope: Scope,
    /// The embedder the carried vectors belong to. `None` when no vectors are carried, which is
    /// the portable default.
    pub embedder: Option<String>,
    pub dim: Option<usize>,
    pub counts: Counts,
    /// Free-form attribution: who or what produced this, for a recipient deciding whether to
    /// trust it. Never inferred — only what the exporter chose to state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// A one-line reminder that travels with the file. Content was secret-redacted on ingest,
    /// but a bundle still carries real decisions and real file paths.
    pub note: String,
    /// Present when the bundle was scrubbed for sharing: which rules, what they removed, and what
    /// they cannot. Absent from a backup. A reader older than 0.4 ignores it and imports the
    /// graph, which is still a valid graph.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share: Option<ShareInfo>,
}

/// How a shared bundle was scrubbed. See [`crate::scrub`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareInfo {
    /// The rule set, e.g. `share-v2`.
    pub profile: String,
    /// What was removed, by kind, and how many times.
    pub removed: std::collections::BTreeMap<String, usize>,
    /// What scrubbing by pattern cannot catch. Read before forwarding the bundle on.
    pub warning: String,
}

/// Record counts, so a reader knows the shape before streaming the body.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub nodes: usize,
    pub edges: usize,
    /// Vector slots — nodes the source had an embedding for, whether or not the values travel.
    pub vectors: usize,
    pub labels: usize,
    pub head: bool,
}

/// What a body line is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordKind {
    Node,
    Edge,
    /// A node the source had an embedding for.
    Vector,
    Label,
    Head,
}

/// One body line: a `kind` discriminant plus the one field that kind uses.
///
/// **This is deliberately a struct with a `kind` string, not a `#[serde(tag = "kind")]` enum.**
/// An internally-tagged enum buffers the content through serde's `Content` type on the way in,
/// and that buffer cannot represent 128-bit integers — so a `Node`, whose `id` is a `u128`,
/// serializes fine and then fails to deserialize with "u128 is not supported". A tagged enum here
/// silently produces write-only bundles. (Externally tagged would work, but `{"Node":{…}}` is a
/// worse format to hand a human than `{"kind":"node","node":{…}}`.) Do not "tidy" this into an
/// enum without a round-trip test that actually reads a node back.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub kind: RecordKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<Node>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge: Option<Edge>,
    /// Stringified `u128`, matching how ids cross every other loregraph wire boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Present = adopt this vector (same embedder only); absent = reproduce the coverage with the
    /// importer's own embedder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v: Option<Vec<f32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<Label>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<OnboardHead>,
}

impl Record {
    fn blank(kind: RecordKind) -> Self {
        Record { kind, node: None, edge: None, id: None, v: None, label: None, head: None }
    }
    pub fn node(node: Node) -> Self {
        Record { node: Some(node), ..Self::blank(RecordKind::Node) }
    }
    pub fn edge(edge: Edge) -> Self {
        Record { edge: Some(edge), ..Self::blank(RecordKind::Edge) }
    }
    pub fn vector(id: NodeId, v: Option<Vec<f32>>) -> Self {
        Record { id: Some(id.to_string()), v, ..Self::blank(RecordKind::Vector) }
    }
    pub fn label(label: Label) -> Self {
        Record { label: Some(label), ..Self::blank(RecordKind::Label) }
    }
    pub fn head(head: OnboardHead) -> Self {
        Record { head: Some(head), ..Self::blank(RecordKind::Head) }
    }
}

/// Export knobs.
#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub scope: Scope,
    /// Which clock [`ExportOptions::since_ms`] and `until_ms` are measured against.
    ///
    /// Default [`RangeClock::Ingested`]. The two answer different questions and a release range
    /// wants the other one — see [`RangeClock`].
    pub range_clock: RangeClock,
    /// Only export memory at or after this instant, if set.
    ///
    /// A node with no usable timestamp under the chosen clock is **excluded** from a ranged export.
    /// Fail closed: a bundle claiming to cover a window must not carry memory that cannot be shown
    /// to be in it.
    pub since_ms: Option<i64>,
    /// Only export memory at or before this instant, if set. Inclusive, like `since_ms`.
    pub until_ms: Option<i64>,
    /// Carry the raw embedding values. Only useful when the recipient runs the same embedder;
    /// makes the bundle much larger and non-portable across embedders.
    pub with_vectors: bool,
    /// Attribution to record in the manifest.
    pub source: Option<String>,
    /// Scrub the bundle for handing to someone else, under this key — see [`crate::scrub`].
    /// `None` writes the store as it is: a backup of your own, for your own machines.
    pub share: Option<[u8; 32]>,
}

impl Default for ExportOptions {
    fn default() -> Self {
        ExportOptions {
            scope: Scope::All,
            range_clock: RangeClock::Ingested,
            since_ms: None,
            until_ms: None,
            with_vectors: false,
            source: None,
            share: None,
        }
    }
}

/// Which time a ranged export measures.
///
/// Two questions wear the same words, and a release range wants the opposite answer from a date
/// range — so the clock is named rather than assumed. `crate::retention::Clock` draws the same
/// distinction for the same reason; `crate::model::Node` documents where the two timestamps come
/// from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RangeClock {
    /// When this store **learned** it — `ingested_ms`, falling back to `last_updated_ms` for rows
    /// written before that field existed.
    ///
    /// The right clock for an explicit date window, which is a question about *our records*: "what
    /// did you hold between January and March". A transcript from last year indexed in February is
    /// part of that answer.
    Ingested,
    /// When the thing it describes **happened** — `last_updated_ms`.
    ///
    /// The right clock for a release window, which is a question about *the work*: "what was decided
    /// while 4.2 was being built". A decision made during that window belongs in the answer however
    /// long afterwards it was indexed — and under `Ingested` it would be missing, which is exactly
    /// the material a reviewer asking about a release is looking for.
    Content,
}

impl RangeClock {
    /// The node's timestamp under this clock, or `None` when it carries no usable one.
    fn stamp(self, n: &Node) -> Option<i64> {
        match self {
            // `ingested_ms: 0` means "written before this field existed", not "written at the
            // epoch" — reading it as a time would place every legacy node in 1970.
            RangeClock::Ingested => match (n.ingested_ms, n.last_updated_ms) {
                (0, 0) => None,
                (0, fallback) => Some(fallback),
                (ingested, _) => Some(ingested),
            },
            RangeClock::Content => (n.last_updated_ms != 0).then_some(n.last_updated_ms),
        }
    }
}

/// Write a bundle for `store` to `out`.
///
/// Returns the manifest that was written, so a caller can report what it produced without
/// re-reading the file.
pub fn export<W: Write>(
    store: &Store,
    data_dir: &Path,
    opts: &ExportOptions,
    out: &mut W,
) -> anyhow::Result<Manifest> {
    if opts.share.is_some() && opts.with_vectors {
        // Embeddings are computed from the unscrubbed text, and text can be partly recovered from
        // an embedding. Carrying them would undo the scrub; the recipient re-embeds the scrubbed
        // text with its own embedder instead, which is what a bundle does by default anyway.
        anyhow::bail!(
            "a shared bundle cannot carry vectors: they were computed from the text before it was \
             scrubbed. Drop --with-vectors; the recipient re-embeds what it receives"
        );
    }
    let (mut nodes, mut edges) = select(store, opts);

    // Vector slots follow the nodes we are actually sending, so a bundle never references a node
    // it does not carry.
    let vectors: Vec<(NodeId, Option<Vec<f32>>)> = nodes
        .iter()
        .filter_map(|n| {
            store.index.get(n.id).map(|v| {
                (n.id, if opts.with_vectors { Some(v.to_vec()) } else { None })
            })
        })
        .collect();

    // Labels and the head are irreplaceable, so they travel in BOTH scopes.
    let mut labels = intent::read_labels(data_dir).unwrap_or_default();
    let head = OnboardHead::load(&intent::head_path(data_dir)).ok();

    // A share is scrubbed here, after selection and before anything is written: one place, so
    // nothing reaches `out` that this did not see. The head is weights and class tags — no text.
    let mut vectors = vectors;
    let share = match opts.share {
        Some(key) => {
            let mut sc = crate::scrub::Scrubber::new(key);
            scrub_for_share(&mut sc, &mut nodes, &mut edges, &mut labels)?;
            // Vector *slots* still travel (which nodes had an embedding, with no values — values
            // were refused above), so their ids are re-keyed like every other id.
            for (id, _) in vectors.iter_mut() {
                *id = sc.rekey(*id);
            }
            vectors.sort_unstable_by_key(|(id, _)| *id);
            Some(ShareInfo {
                profile: crate::scrub::PROFILE.to_string(),
                removed: sc.counts().clone(),
                warning: crate::scrub::RESIDUAL_RISK.to_string(),
            })
        }
        None => None,
    };

    let manifest = Manifest {
        kind: "manifest".to_string(),
        bundle_format: BUNDLE_FORMAT,
        lore_version: crate::version().to_string(),
        store_format_hint: Some(crate::store::FORMAT_VERSION),
        created_ms: chrono::Utc::now().timestamp_millis(),
        scope: opts.scope,
        embedder: opts.with_vectors.then(|| store.embedder_id()),
        dim: opts.with_vectors.then(|| store.embedder_dim()),
        counts: Counts {
            nodes: nodes.len(),
            edges: edges.len(),
            vectors: vectors.len(),
            labels: labels.len(),
            head: head.is_some(),
        },
        source: opts.source.clone(),
        note: if share.is_some() {
            "Scrubbed for sharing: see `share` for what was removed and what was not. It still \
             carries engineering decisions, repo-relative paths and commit ids."
                .to_string()
        } else {
            "Secrets were redacted on ingest, but this bundle carries real engineering \
             decisions, file paths and commit ids. Treat it like source code."
                .to_string()
        },
        share,
    };

    writeln!(out, "{}", serde_json::to_string(&manifest)?)?;
    for node in &nodes {
        writeln!(out, "{}", serde_json::to_string(&Record::node(node.clone()))?)?;
    }
    for edge in &edges {
        writeln!(out, "{}", serde_json::to_string(&Record::edge(edge.clone()))?)?;
    }
    for (id, v) in vectors {
        writeln!(out, "{}", serde_json::to_string(&Record::vector(id, v))?)?;
    }
    for label in labels {
        writeln!(out, "{}", serde_json::to_string(&Record::label(label))?)?;
    }
    if let Some(head) = head {
        writeln!(out, "{}", serde_json::to_string(&Record::head(head))?)?;
    }
    out.flush()?;
    Ok(manifest)
}

/// Scrub selected nodes, edges and labels in place for a shared bundle.
///
/// Two passes, because a name has to be known before it can be found. The first learns: commit
/// authors (from Person nodes and from each commit's `author`), and the usernames that any path in
/// any field gives away — a transcript path under `/home/alice/` names Alice even where nothing
/// else does. The second rewrites every field that travels.
fn scrub_for_share(
    sc: &mut crate::scrub::Scrubber,
    nodes: &mut [Node],
    edges: &mut [Edge],
    labels: &mut [Label],
) -> anyhow::Result<()> {
    use crate::model::NodeKind;

    for n in nodes.iter() {
        if n.kind == NodeKind::Person {
            sc.learn_person(&n.label);
        }
        if let Some(a) = n.attrs.get("author") {
            sc.learn_person(a);
        }
        for t in [&n.label, &n.body, &n.summary].into_iter().chain(n.attrs.values()) {
            sc.learn(t);
        }
        if let Some(p) = n.provenance.as_ref().and_then(|p| p.native_path.as_deref()) {
            sc.learn(p);
        }
    }
    // Edge attributes are rewritten below, so whatever they reveal is learned too.
    for e in edges.iter() {
        for v in e.attrs.values() {
            sc.learn(v);
        }
    }
    for l in labels.iter() {
        sc.learn(&l.query);
    }
    sc.seal()?;

    for n in nodes.iter_mut() {
        n.id = sc.rekey(n.id);
        if n.kind == NodeKind::Person {
            // The node *is* the name: its label becomes the pseudonym, and nothing else of it goes.
            n.label = sc.person(&n.label);
            n.body.clear();
            n.summary.clear();
        } else {
            n.label = sc.text(&n.label);
            n.body = sc.text(&n.body);
            n.summary = sc.text(&n.summary);
        }
        for (k, v) in n.attrs.iter_mut() {
            *v = if k == "author" { sc.person(v) } else { sc.text(v) };
        }
        if let Some(p) = n.provenance.as_mut() {
            // Where the transcript sits on the exporter's disk is theirs, not the recipient's.
            if p.native_path.take().is_some() {
                sc.note_removed("transcript_path");
            }
            if let Some(id) = p.native_session_id.as_mut() {
                *id = sc.pseudonym("session", id);
            }
        }
        if n.kind == NodeKind::Session {
            // Labelled from the native id ("session 3f2a1b9c"), which names a file on the
            // exporter's machine. The pseudonym keeps sessions apart without that.
            if let Some(id) = n.provenance.as_ref().and_then(|p| p.native_session_id.clone()) {
                n.label = format!("session {}", id.trim_start_matches("session-"));
            }
        }
    }
    for e in edges.iter_mut() {
        e.from = sc.rekey(e.from);
        e.to = sc.rekey(e.to);
        for v in e.attrs.values_mut() {
            *v = sc.text(v);
        }
    }
    for l in labels.iter_mut() {
        l.query = sc.text(&l.query);
    }
    // Re-sort by the new ids, so a share under a fixed key is byte-reproducible — the property a
    // signature over it depends on.
    nodes.sort_unstable_by_key(|n| n.id);
    edges.sort_unstable_by_key(|e| (e.from, e.to, e.kind as u8));
    Ok(())
}

/// The nodes and edges a scope selects. Edges are kept only when **both** endpoints travel, so a
/// bundle is always internally consistent — an edge to a node the recipient never received would
/// be a dangling reference in their graph.
///
/// **Deterministic order.** Nodes come out of a `HashMap`, whose iteration order varies per
/// process, so the output is sorted — nodes by id, edges by `(from, to, kind)`. Two exports of an
/// unchanged graph must be **byte-identical**: a diff of two bundles should show what changed in
/// the graph, not what changed in a hash seed, and an evidence export that is going to carry a
/// signature has to be reproducible by whoever checks it (`STRATEGY-2026-2029.md` C4).
fn in_range(n: &Node, clock: RangeClock, since_ms: Option<i64>, until_ms: Option<i64>) -> bool {
    if since_ms.is_none() && until_ms.is_none() {
        return true;
    }
    // Undatable memory is excluded from a ranged export rather than included by default: a bundle
    // that claims to cover a window must not carry material that cannot be shown to be in it.
    let Some(at) = clock.stamp(n) else { return false };
    since_ms.is_none_or(|s| at >= s) && until_ms.is_none_or(|u| at <= u)
}

fn select(store: &Store, opts: &ExportOptions) -> (Vec<Node>, Vec<Edge>) {
    let scope = opts.scope;
    let mut nodes: Vec<Node> = store
        .graph
        .nodes
        .values()
        .filter(|n| match scope {
            Scope::All => true,
            Scope::Authored => crate::store::is_manual_note(n),
        })
        .filter(|n| in_range(n, opts.range_clock, opts.since_ms, opts.until_ms))
        .cloned()
        .collect();
    nodes.sort_unstable_by_key(|n| n.id);
    let keep: std::collections::HashSet<NodeId> = nodes.iter().map(|n| n.id).collect();
    let mut edges: Vec<Edge> = store
        .graph
        .edges
        .iter()
        .filter(|e| keep.contains(&e.from) && keep.contains(&e.to))
        .cloned()
        .collect();
    edges.sort_unstable_by_key(|e| (e.from, e.to, e.kind as u8));
    (nodes, edges)
}

/// A parsed bundle, held in memory.
///
/// Read in full before anything is applied: an import that half-succeeded because line 9000 was
/// corrupt would leave a store no one can reason about, and a bundle is small enough that
/// streaming is not worth that.
#[derive(Debug)]
pub struct Bundle {
    pub manifest: Manifest,
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub vectors: Vec<(NodeId, Option<Vec<f32>>)>,
    pub labels: Vec<Label>,
    pub head: Option<OnboardHead>,
    /// Lines that could not be parsed. Reported, never silently dropped — a bundle with skipped
    /// lines is a bundle you should look at before trusting.
    pub skipped: usize,
}

/// Parse a bundle.
///
/// Refuses a **newer** `bundle_format` rather than reading it partially: unknown fields in a
/// format we do not know could be the ones that matter. Refuses a file whose first line is not a
/// manifest, which is also what catches "you piped the wrong file in here".
pub fn read<R: BufRead>(input: R) -> anyhow::Result<Bundle> {
    let mut lines = input.lines();
    let first = lines
        .next()
        .transpose()?
        .ok_or_else(|| anyhow::anyhow!("the bundle is empty"))?;
    let manifest: Manifest = serde_json::from_str(&first)
        .map_err(|e| anyhow::anyhow!("the first line is not a bundle manifest ({e})"))?;
    if manifest.kind != "manifest" {
        anyhow::bail!("the first line is not a manifest (kind = `{}`)", manifest.kind);
    }
    if manifest.bundle_format > BUNDLE_FORMAT {
        anyhow::bail!(
            "this bundle is format v{} but this `lore` understands up to v{BUNDLE_FORMAT} \
             — upgrade `lore` to import it",
            manifest.bundle_format
        );
    }

    let mut b = Bundle {
        manifest,
        nodes: Vec::new(),
        edges: Vec::new(),
        vectors: Vec::new(),
        labels: Vec::new(),
        head: None,
        skipped: 0,
    };

    for line in lines {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        // A record whose `kind` and payload disagree is counted as skipped rather than trusted:
        // `{"kind":"node"}` with no node is a malformed line, not an empty node.
        match serde_json::from_str::<Record>(&line) {
            Ok(r) => {
                let ok = match r.kind {
                    RecordKind::Node => r.node.map(|n| b.nodes.push(n)).is_some(),
                    RecordKind::Edge => r.edge.map(|e| b.edges.push(e)).is_some(),
                    RecordKind::Vector => match r.id.as_deref().and_then(|s| s.parse::<NodeId>().ok())
                    {
                        Some(id) => {
                            b.vectors.push((id, r.v));
                            true
                        }
                        None => false,
                    },
                    RecordKind::Label => r.label.map(|l| b.labels.push(l)).is_some(),
                    RecordKind::Head => r.head.map(|h| b.head = Some(h)).is_some(),
                };
                if !ok {
                    b.skipped += 1;
                }
            }
            Err(_) => b.skipped += 1,
        }
    }
    Ok(b)
}

/// What an import did, or would do.
#[derive(Debug, Clone, Default)]
pub struct ImportReport {
    pub graph: MergeStats,
    pub labels_added: usize,
    /// The head was adopted (it matched this store's embedder).
    pub head_installed: bool,
    /// The head was carried but skipped, with the reason — an embedder mismatch, almost always.
    pub head_skipped: Option<String>,
    /// Carried vectors were discarded because the embedder differs, and coverage was reproduced
    /// locally instead.
    pub vectors_rebased: bool,
    pub skipped_lines: usize,
}

/// Import knobs.
#[derive(Debug, Clone, Default)]
pub struct ImportOptions {
    /// Report what would change and write nothing. Works on a read-only store, so a bundle can
    /// be inspected while an agent is using the graph.
    pub dry_run: bool,
    /// Skip the intent labels and the trained head, taking only the graph. For accepting
    /// somebody's decisions without adopting their idea of how *you* phrase queries.
    pub graph_only: bool,
}

/// Merge `bundle` into `store`.
///
/// On `dry_run` nothing is written and the returned report is what *would* happen — the same
/// shape either way, so the preview cannot drift from the real thing.
pub fn import(
    store: &mut Store,
    data_dir: &Path,
    bundle: &Bundle,
    opts: &ImportOptions,
) -> anyhow::Result<ImportReport> {
    let mut report = ImportReport { skipped_lines: bundle.skipped, ..Default::default() };

    // Carried vectors belong to the exporter's embedder. If it is not ours they are noise, so
    // drop the values and reproduce the *coverage* locally instead. Dropping beats refusing:
    // the graph is the point, and an embedder mismatch is a property of two setups, not an error
    // either side made.
    let same_embedder = match (&bundle.manifest.embedder, bundle.manifest.dim) {
        (Some(id), Some(dim)) => *id == store.embedder_id() && dim == store.embedder_dim(),
        _ => false,
    };
    let vectors: Vec<(NodeId, Option<Vec<f32>>)> = bundle
        .vectors
        .iter()
        .map(|(id, v)| (*id, if same_embedder { v.clone() } else { None }))
        .collect();
    report.vectors_rebased =
        bundle.manifest.embedder.is_some() && !same_embedder && !bundle.vectors.is_empty();

    // Validate a head we would actually adopt BEFORE anything is written, so a bundle carrying a
    // malformed head fails wholly rather than leaving a merged graph plus a head that errors on
    // every query. A head for a *foreign* embedder is deliberately not validated — it is skipped
    // either way, and refusing the whole import over a head we were never going to install would
    // throw away a perfectly good graph.
    if !opts.graph_only {
        if let Some(head) = &bundle.head {
            if head.embedder == store.embedder_id() && head.dim == store.embedder_dim() {
                head.check_shape().context("the bundle's onboard head is malformed")?;
            }
        }
    }

    if opts.dry_run {
        report.graph = store.preview_merge(&bundle.nodes, &bundle.edges);
        // Report the vector work the real path would do, without doing it.
        report.graph.vectors_carried = if same_embedder { vectors.len() } else { 0 };
        report.graph.vectors_reembedded = if same_embedder { 0 } else { vectors.len() };
    } else {
        report.graph =
            store.merge_records(bundle.nodes.clone(), bundle.edges.clone(), vectors)?;
    }

    if opts.graph_only {
        return Ok(report);
    }

    // Labels are append-only and newest-wins per query, so importing someone else's labels is
    // the same operation as recording your own — no merge rule needed here either.
    for label in &bundle.labels {
        if !opts.dry_run {
            intent::append_label(data_dir, label)?;
        }
        report.labels_added += 1;
    }

    // The head is embedder-pinned by construction (it refuses to predict against another), so
    // adopting one trained elsewhere is only valid under a matching embedder. Otherwise: carry
    // the labels, skip the weights, and say so — `lore intent train` re-fits locally in
    // milliseconds, which is the better answer than a head that would refuse at every query.
    if let Some(head) = &bundle.head {
        if head.embedder == store.embedder_id() && head.dim == store.embedder_dim() {
            if !opts.dry_run {
                head.save(&intent::head_path(data_dir))?;
            }
            report.head_installed = true;
        } else {
            report.head_skipped = Some(format!(
                "trained under embedder `{}` (dim {}), this store is `{}` (dim {}) — \
                 run `lore intent train` to re-fit from the imported labels",
                head.embedder,
                head.dim,
                store.embedder_id(),
                store.embedder_dim()
            ));
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AgentKind, CanonicalSession, MessageKind, Turn};

    fn sess(id: &str, turns: &[(MessageKind, &str)]) -> CanonicalSession {
        CanonicalSession {
            native_session_id: id.into(),
            agent: AgentKind::ClaudeCode,
            repo_root: None,
            commit: None,
            started_at_ms: Some(1000),
            source_path: None,
            connector_version: None,
            unreadable_lines: 0,
            turns: turns
                .iter()
                .enumerate()
                .map(|(i, (k, t))| Turn {
                    index: i,
                    kind: *k,
                    text: t.to_string(),
                    ts_ms: Some(1000 + i as i64),
                    touched_files: vec![],
                    model: None,
                    raw: serde_json::Value::Null,
                })
                .collect(),
        }
    }

    /// A store with a session, a manual note, a label and a trained head — one of each thing a
    /// bundle has to carry.
    fn populated(dir: &Path) -> Store {
        let mut store = Store::open(dir).unwrap();
        store
            .ingest_session(&sess(
                "s1",
                &[
                    (MessageKind::User, "which storage engine should we use"),
                    (MessageKind::Assistant, "we decided to use redb for the durable store"),
                ],
            ))
            .unwrap();
        store.add_note(Some("ops"), "the staging cluster is rebuilt every Friday").unwrap();
        store.save().unwrap();

        for (q, i, ts) in [
            ("the storage engine", intent::Intent::Decision, 1),
            ("anything new this week", intent::Intent::Timeline, 2),
        ] {
            intent::append_label(
                dir,
                &Label {
                    query: q.into(),
                    intent: i.as_str().into(),
                    ts_ms: ts,
                    source: "manual".into(),
                },
            )
            .unwrap();
        }
        let labels = intent::read_labels(dir).unwrap();
        let samples = intent::training_samples(&labels, |q| store.embed_query(q));
        let head = OnboardHead::train(
            &store.embedder_id(),
            store.embedder_dim(),
            &samples,
            &intent::TrainConfig::default(),
        )
        .unwrap();
        head.save(&intent::head_path(dir)).unwrap();
        store
    }

    fn roundtrip(store: &Store, dir: &Path, opts: &ExportOptions) -> Bundle {
        let mut buf = Vec::new();
        export(store, dir, opts, &mut buf).unwrap();
        read(std::io::Cursor::new(buf)).unwrap()
    }

    #[test]
    fn a_bundle_round_trips_the_whole_graph() {
        let dir = tempfile::tempdir().unwrap();
        let store = populated(dir.path());
        let b = roundtrip(&store, dir.path(), &ExportOptions::default());

        assert_eq!(b.manifest.bundle_format, BUNDLE_FORMAT);
        assert_eq!(b.manifest.scope, Scope::All);
        assert_eq!(b.nodes.len(), store.graph.node_count());
        assert_eq!(b.manifest.counts.nodes, b.nodes.len(), "the manifest must not lie");
        assert_eq!(b.manifest.counts.edges, b.edges.len());
        assert_eq!(b.labels.len(), 2);
        assert!(b.head.is_some());
        assert_eq!(b.skipped, 0);
        // Portable by default: no embedder claimed, no vector values carried.
        assert!(b.manifest.embedder.is_none());
        assert!(b.vectors.iter().all(|(_, v)| v.is_none()), "values omitted by default");
        assert!(!b.vectors.is_empty(), "but the coverage still travels");
    }

    #[test]
    fn the_authored_scope_carries_only_what_cannot_be_rebuilt() {
        let dir = tempfile::tempdir().unwrap();
        let store = populated(dir.path());
        let b = roundtrip(
            &store,
            dir.path(),
            &ExportOptions { scope: Scope::Authored, ..Default::default() },
        );

        assert_eq!(b.manifest.scope, Scope::Authored);
        assert_eq!(b.nodes.len(), 1, "just the manual note");
        assert!(crate::store::is_manual_note(&b.nodes[0]));
        assert!(b.nodes[0].body.contains("staging cluster"));
        assert!(b.nodes.len() < store.graph.node_count(), "strictly smaller than the graph");
        // Labels and the head are irreplaceable too, so they travel in this scope as well.
        assert_eq!(b.labels.len(), 2);
        assert!(b.head.is_some());
    }

    #[test]
    fn edges_never_dangle() {
        let dir = tempfile::tempdir().unwrap();
        let store = populated(dir.path());
        for scope in [Scope::All, Scope::Authored] {
            let b = roundtrip(&store, dir.path(), &ExportOptions { scope, ..Default::default() });
            let ids: std::collections::HashSet<NodeId> = b.nodes.iter().map(|n| n.id).collect();
            for e in &b.edges {
                assert!(ids.contains(&e.from) && ids.contains(&e.to), "dangling edge in {scope}");
            }
            // Same for vectors: never a slot for a node we did not send.
            for (id, _) in &b.vectors {
                assert!(ids.contains(id), "vector for an unsent node in {scope}");
            }
        }
    }

    #[test]
    fn importing_into_an_empty_store_reconstructs_the_graph_and_it_answers() {
        let src_dir = tempfile::tempdir().unwrap();
        let bundle = {
            let store = populated(src_dir.path());
            roundtrip(&store, src_dir.path(), &ExportOptions::default())
        };

        let dst_dir = tempfile::tempdir().unwrap();
        let mut dst = Store::open(dst_dir.path()).unwrap();
        let report = import(&mut dst, dst_dir.path(), &bundle, &ImportOptions::default()).unwrap();
        dst.save().unwrap();

        assert_eq!(report.graph.nodes_existing, 0, "an empty store has none of it");
        assert!(report.graph.nodes_new > 0);
        assert_eq!(report.graph.vectors_reembedded, bundle.vectors.len(), "rebuilt locally");
        assert_eq!(report.graph.vectors_carried, 0);
        assert_eq!(report.labels_added, 2);
        assert!(report.head_installed, "same embedder on both sides");

        // The real test: the transferred memory actually answers.
        let hit = crate::ask::recall(&dst, "what storage engine did we choose", 10);
        let blob = hit
            .results
            .iter()
            .map(|e| format!("{} {}", e.label, e.snippet))
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        assert!(blob.contains("redb"), "imported graph should recall the decision; got {blob}");

        // …including the note, which nothing could have rebuilt.
        let note = crate::ask::recall(&dst, "staging cluster rebuilt", 10);
        assert!(
            note.results.iter().any(|e| e.snippet.contains("staging cluster")),
            "the manual note must survive transfer"
        );
    }

    #[test]
    fn importing_twice_is_idempotent() {
        // The property that makes merging safe: content-addressed ids upsert.
        let src_dir = tempfile::tempdir().unwrap();
        let bundle = {
            let store = populated(src_dir.path());
            roundtrip(&store, src_dir.path(), &ExportOptions::default())
        };

        let dst_dir = tempfile::tempdir().unwrap();
        let mut dst = Store::open(dst_dir.path()).unwrap();
        let first = import(&mut dst, dst_dir.path(), &bundle, &ImportOptions::default()).unwrap();
        dst.save().unwrap();
        let count_after_first = dst.graph.node_count();

        let second = import(&mut dst, dst_dir.path(), &bundle, &ImportOptions::default()).unwrap();
        dst.save().unwrap();

        assert_eq!(dst.graph.node_count(), count_after_first, "no duplicates on re-import");
        assert_eq!(second.graph.nodes_new, 0, "everything was already known");
        assert_eq!(second.graph.nodes_existing, first.graph.nodes_new);
        assert!(second.graph.is_noop());
    }

    #[test]
    fn two_graphs_merge_by_union_without_conflict_resolution() {
        // Two people, disjoint knowledge, one graph afterwards.
        let a_dir = tempfile::tempdir().unwrap();
        let mut a = Store::open(a_dir.path()).unwrap();
        a.add_note(Some("ops"), "we roll back with the previous image tag").unwrap();
        a.save().unwrap();

        let b_dir = tempfile::tempdir().unwrap();
        let mut b = Store::open(b_dir.path()).unwrap();
        b.add_note(Some("ops"), "the incident channel is #ops-fire").unwrap();
        b.save().unwrap();

        let from_b = {
            let mut buf = Vec::new();
            export(&b, b_dir.path(), &ExportOptions::default(), &mut buf).unwrap();
            read(std::io::Cursor::new(buf)).unwrap()
        };
        import(&mut a, a_dir.path(), &from_b, &ImportOptions::default()).unwrap();
        a.save().unwrap();

        for probe in ["previous image tag", "incident channel"] {
            let r = crate::ask::recall(&a, probe, 10);
            assert!(!r.results.is_empty(), "merged graph lost {probe:?}");
        }
    }

    #[test]
    fn a_dry_run_changes_nothing_and_predicts_the_real_thing() {
        let src_dir = tempfile::tempdir().unwrap();
        let bundle = {
            let store = populated(src_dir.path());
            roundtrip(&store, src_dir.path(), &ExportOptions::default())
        };

        let dst_dir = tempfile::tempdir().unwrap();
        let mut dst = Store::open(dst_dir.path()).unwrap();
        let before = dst.graph.node_count();

        let preview =
            import(&mut dst, dst_dir.path(), &bundle, &ImportOptions { dry_run: true, ..Default::default() })
                .unwrap();
        assert_eq!(dst.graph.node_count(), before, "a dry run must write nothing");
        assert!(!intent::head_path(dst_dir.path()).exists(), "…including the head");
        assert!(!intent::labels_path(dst_dir.path()).exists(), "…and the labels");

        let real = import(&mut dst, dst_dir.path(), &bundle, &ImportOptions::default()).unwrap();
        assert_eq!(preview.graph.nodes_new, real.graph.nodes_new, "the preview must not drift");
        assert_eq!(preview.graph.edges_new, real.graph.edges_new);
        assert_eq!(preview.labels_added, real.labels_added);
        assert_eq!(preview.graph.vectors_reembedded, real.graph.vectors_reembedded);
    }

    #[test]
    fn carried_vectors_are_adopted_under_the_same_embedder() {
        let src_dir = tempfile::tempdir().unwrap();
        let bundle = {
            let store = populated(src_dir.path());
            roundtrip(
                &store,
                src_dir.path(),
                &ExportOptions { with_vectors: true, ..Default::default() },
            )
        };
        assert!(bundle.manifest.embedder.is_some(), "with_vectors claims an embedder");
        assert!(bundle.vectors.iter().all(|(_, v)| v.is_some()));

        let dst_dir = tempfile::tempdir().unwrap();
        let mut dst = Store::open(dst_dir.path()).unwrap();
        let r = import(&mut dst, dst_dir.path(), &bundle, &ImportOptions::default()).unwrap();
        assert_eq!(r.graph.vectors_carried, bundle.vectors.len());
        assert_eq!(r.graph.vectors_reembedded, 0);
        assert!(!r.vectors_rebased);
    }

    #[test]
    fn a_foreign_embedders_vectors_and_head_are_dropped_not_fatal() {
        let src_dir = tempfile::tempdir().unwrap();
        let mut bundle = {
            let store = populated(src_dir.path());
            roundtrip(
                &store,
                src_dir.path(),
                &ExportOptions { with_vectors: true, ..Default::default() },
            )
        };
        // Pretend it came from a machine running a different embedder.
        bundle.manifest.embedder = Some("some-other-embedder".into());
        if let Some(h) = bundle.head.as_mut() {
            h.embedder = "some-other-embedder".into();
        }

        let dst_dir = tempfile::tempdir().unwrap();
        let mut dst = Store::open(dst_dir.path()).unwrap();
        let r = import(&mut dst, dst_dir.path(), &bundle, &ImportOptions::default()).unwrap();
        dst.save().unwrap();

        assert!(r.vectors_rebased, "must say the vectors were rebased");
        assert_eq!(r.graph.vectors_carried, 0, "foreign vectors are noise, not data");
        assert_eq!(r.graph.vectors_reembedded, bundle.vectors.len());
        assert!(!r.head_installed);
        let why = r.head_skipped.expect("must explain the skipped head");
        assert!(why.contains("lore intent train"), "must say how to recover: {why}");
        // The labels still arrived, which is what makes re-fitting possible.
        assert_eq!(r.labels_added, 2);
        // And the graph works regardless.
        assert!(!crate::ask::recall(&dst, "storage engine", 5).results.is_empty());
    }

    #[test]
    fn a_carried_vector_of_the_wrong_width_is_refused() {
        // The manifest is the untrusted part: a bundle can claim a matching embedder and dim while
        // its body carries vectors of another width. Those would reach the durable WAL and the
        // index, where brute-force cosine scores them 0.0 — a silent ranking corruption that
        // survives a restart.
        let src_dir = tempfile::tempdir().unwrap();
        let mut bundle = {
            let store = populated(src_dir.path());
            roundtrip(&store, src_dir.path(), &ExportOptions { with_vectors: true, ..Default::default() })
        };
        assert!(!bundle.vectors.is_empty());
        // Keep the manifest honest-looking, corrupt the body.
        for (_, v) in bundle.vectors.iter_mut() {
            if let Some(v) = v.as_mut() {
                v.truncate(8);
            }
        }

        let dst_dir = tempfile::tempdir().unwrap();
        let mut dst = Store::open(dst_dir.path()).unwrap();
        let err = import(&mut dst, dst_dir.path(), &bundle, &ImportOptions::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("wide"), "the error should name the width problem: {err}");
        assert!(err.contains("--with-vectors"), "and how to recover: {err}");
    }

    #[test]
    fn a_malformed_head_fails_the_import_before_anything_is_written() {
        let src_dir = tempfile::tempdir().unwrap();
        let mut bundle = {
            let store = populated(src_dir.path());
            roundtrip(&store, src_dir.path(), &ExportOptions::default())
        };
        // Same embedder, so we WOULD adopt it — but its shape is broken.
        bundle.head.as_mut().unwrap().b.pop();

        let dst_dir = tempfile::tempdir().unwrap();
        let mut dst = Store::open(dst_dir.path()).unwrap();
        let err = import(&mut dst, dst_dir.path(), &bundle, &ImportOptions::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("malformed"), "{err}");
        // Nothing was written: no graph, no labels, no head.
        assert_eq!(dst.graph.node_count(), 0, "the import must fail wholly, not halfway");
        assert!(!intent::labels_path(dst_dir.path()).exists());
        assert!(!intent::head_path(dst_dir.path()).exists());
    }

    #[test]
    fn a_malformed_head_for_a_foreign_embedder_does_not_block_the_graph() {
        // We were never going to install it, so refusing the whole import over it would throw
        // away a perfectly good graph.
        let src_dir = tempfile::tempdir().unwrap();
        let mut bundle = {
            let store = populated(src_dir.path());
            roundtrip(&store, src_dir.path(), &ExportOptions::default())
        };
        let head = bundle.head.as_mut().unwrap();
        head.embedder = "some-other-embedder".into();
        head.b.pop();

        let dst_dir = tempfile::tempdir().unwrap();
        let mut dst = Store::open(dst_dir.path()).unwrap();
        let r = import(&mut dst, dst_dir.path(), &bundle, &ImportOptions::default()).unwrap();
        dst.save().unwrap();
        assert!(r.graph.nodes_new > 0, "the graph still arrives");
        assert!(!r.head_installed);
        assert!(r.head_skipped.is_some());
        assert!(!crate::ask::recall(&dst, "storage engine", 5).results.is_empty());
    }

    #[test]
    fn graph_only_declines_the_labels_and_the_head() {
        let src_dir = tempfile::tempdir().unwrap();
        let bundle = {
            let store = populated(src_dir.path());
            roundtrip(&store, src_dir.path(), &ExportOptions::default())
        };
        let dst_dir = tempfile::tempdir().unwrap();
        let mut dst = Store::open(dst_dir.path()).unwrap();
        let r = import(
            &mut dst,
            dst_dir.path(),
            &bundle,
            &ImportOptions { graph_only: true, ..Default::default() },
        )
        .unwrap();
        assert!(r.graph.nodes_new > 0, "the graph still arrives");
        assert_eq!(r.labels_added, 0);
        assert!(!r.head_installed);
        assert!(!intent::head_path(dst_dir.path()).exists());
    }

    #[test]
    fn a_newer_bundle_format_is_refused_with_advice() {
        let manifest = serde_json::json!({
            "kind": "manifest", "bundle_format": BUNDLE_FORMAT + 1,
            "lore_version": "9.9.9", "created_ms": 0, "scope": "all",
            "counts": { "nodes": 0, "edges": 0, "vectors": 0, "labels": 0, "head": false },
            "note": ""
        });
        let err = read(std::io::Cursor::new(manifest.to_string())).unwrap_err().to_string();
        assert!(err.contains("upgrade `lore`"), "{err}");
    }

    #[test]
    fn junk_input_is_rejected_at_the_first_line() {
        assert!(read(std::io::Cursor::new("")).unwrap_err().to_string().contains("empty"));
        assert!(read(std::io::Cursor::new("not json at all")).is_err());
        // A body record where the manifest should be — i.e. someone concatenated two bundles.
        let rec = serde_json::to_string(&Record::vector(1u128, None)).unwrap();
        assert!(read(std::io::Cursor::new(rec)).is_err());
    }

    #[test]
    fn a_corrupt_body_line_is_counted_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let store = populated(dir.path());
        let mut buf = Vec::new();
        export(&store, dir.path(), &ExportOptions::default(), &mut buf).unwrap();
        let mut text = String::from_utf8(buf).unwrap();
        text.push_str("{\"kind\":\"node\",\"node\":{\"truncated\":\n");
        text.push_str("{\"kind\":\"vector\",\"id\":\"not-a-number\"}\n");

        let b = read(std::io::Cursor::new(text)).unwrap();
        assert_eq!(b.skipped, 2, "both bad lines counted");
        assert_eq!(b.nodes.len(), store.graph.node_count(), "the good records survive");

        // …and the count reaches the import report, so a user sees it.
        let dst_dir = tempfile::tempdir().unwrap();
        let mut dst = Store::open(dst_dir.path()).unwrap();
        let r = import(&mut dst, dst_dir.path(), &b, &ImportOptions::default()).unwrap();
        assert_eq!(r.skipped_lines, 2);
    }

    #[test]
    fn the_on_disk_line_shape_is_the_documented_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = populated(dir.path());
        let mut buf = Vec::new();
        export(&store, dir.path(), &ExportOptions::default(), &mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        let mut lines = text.lines();

        // Line 1 is the manifest, and says so.
        let m: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(m["kind"], "manifest");
        assert_eq!(m["bundle_format"], BUNDLE_FORMAT);

        // Body lines are {"kind":"<tag>", "<tag>": {...}} — flat, self-describing, greppable.
        let node_line: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(node_line["kind"], "node");
        assert!(node_line["node"]["id"].is_number(), "a node id travels as a JSON number");
        assert!(node_line.get("edge").is_none(), "unused fields are omitted, not null");
    }

    #[test]
    fn a_node_id_survives_the_round_trip() {
        // The regression this pins: `Record` was once a #[serde(tag = "kind")] enum, which
        // serializes a u128 node id happily and then fails to read it back ("u128 is not
        // supported" — serde's internal Content buffer). Every bundle was write-only.
        let big: NodeId = u128::MAX - 7;
        let rec = Record::vector(big, Some(vec![0.5, 0.25]));
        let back: Record = serde_json::from_str(&serde_json::to_string(&rec).unwrap()).unwrap();
        assert_eq!(back.kind, RecordKind::Vector);
        assert_eq!(back.id.unwrap().parse::<NodeId>().unwrap(), big);
        assert_eq!(back.v.unwrap(), vec![0.5, 0.25]);

        let dir = tempfile::tempdir().unwrap();
        let store = populated(dir.path());
        let b = roundtrip(&store, dir.path(), &ExportOptions::default());
        let ids: std::collections::HashSet<NodeId> = b.nodes.iter().map(|n| n.id).collect();
        assert_eq!(ids, store.graph.nodes.keys().copied().collect(), "every id read back exactly");
    }

    #[test]
    fn a_kind_without_its_payload_is_skipped_not_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let store = populated(dir.path());
        let mut buf = Vec::new();
        export(&store, dir.path(), &ExportOptions::default(), &mut buf).unwrap();
        let mut text = String::from_utf8(buf).unwrap();
        let before = read(std::io::Cursor::new(text.clone())).unwrap().nodes.len();
        text.push_str("{\"kind\":\"node\"}\n");
        let b = read(std::io::Cursor::new(text)).unwrap();
        assert_eq!(b.nodes.len(), before, "no phantom node was admitted");
        assert_eq!(b.skipped, 1);
    }

    #[test]
    fn two_exports_of_an_unchanged_graph_are_byte_identical() {
        // The precondition for ever signing one of these: an evidence export has to be
        // reproducible by whoever verifies it, and a diff of two bundles should show what changed
        // in the graph rather than what changed in a HashMap's iteration order.
        let dir = tempfile::tempdir().unwrap();
        let store = populated(dir.path());

        let once = {
            let mut b = Vec::new();
            export(&store, dir.path(), &ExportOptions::default(), &mut b).unwrap();
            b
        };
        let twice = {
            let mut b = Vec::new();
            export(&store, dir.path(), &ExportOptions::default(), &mut b).unwrap();
            b
        };
        // `created_ms` is the one field that legitimately moves, so compare everything after
        // the manifest line plus the manifest's stable fields.
        let body = |v: &[u8]| {
            String::from_utf8(v.to_vec()).unwrap().split_once('\n').unwrap().1.to_string()
        };
        assert_eq!(body(&once), body(&twice), "the record stream must be byte-identical");

        // And the order is the documented one: ascending node id.
        let b = read(std::io::Cursor::new(once)).unwrap();
        let ids: Vec<NodeId> = b.nodes.iter().map(|n| n.id).collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        assert_eq!(ids, sorted, "nodes are emitted in ascending id order");
    }

    #[test]
    fn scope_tags_round_trip() {
        for s in [Scope::All, Scope::Authored] {
            assert_eq!(Scope::parse(s.as_str()), Some(s));
        }
        assert_eq!(Scope::parse("NOTES"), Some(Scope::Authored), "alias, case-insensitive");
        assert_eq!(Scope::parse("nonsense"), None);
    }
}
