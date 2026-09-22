//! **Intent routing + the onboard head** — what is this query actually asking for, and which
//! retrieval plan answers it?
//!
//! ## The problem
//! `ask::recall` runs **one fixed pipeline** for every query: one set of fusion weights, one
//! per-kind prior table, one pool size, code atoms admitted on exact match only. But the
//! queries an agent sends are not one thing:
//!
//! | The question | What actually answers it |
//! |---|---|
//! | "what did we decide about retries" | a `Decision` + its rationale, recency almost irrelevant |
//! | "how is the WAL implemented" | an `Implementation` **and** the `File`/`Symbol` it names |
//! | "which commit introduced this" | a `Commit`, a `File`, the session that produced it |
//! | "what happened yesterday" | newest-first `Session`/`Turn` — recency *is* the ranking |
//! | "where was I on the auth module" | the continuity brief's shape: decisions of record + open threads |
//! | "find `create_invoice`" | the `Symbol`, exactly, first |
//!
//! Ranking all six the same way is why a one-token `Symbol` can out-rank a real decision, and
//! why "what happened yesterday" returns a decision from May. The six MCP tools exist partly to
//! work around this — the agent is asked to pick the right tool, and in practice reaches for
//! `memory.search` for everything.
//!
//! ## The shape of the fix
//! Classify the query into an [`Intent`], derive a [`RetrievalPlan`] from it, and let recall run
//! *that* plan. Three tiers answer the classification, in descending order of capability and
//! ascending order of what they require:
//!
//! 1. **[`Tier::SystemOne`]** — a typed `choice` question to a System-1 model
//!    ([`crate::systemone`], e.g. Jev). Needs a key + network; off by default.
//! 2. **[`Tier::Onboard`]** — [`OnboardHead`], a multinomial logistic-regression layer over the
//!    store's own 256-dim embeddings, **trained on this user's own labelled queries**. Pure
//!    Rust, no new dependency, trains in milliseconds, runs air-gapped. This is the
//!    "finetune it to how *I* ask" layer.
//! 3. **[`heuristic`]** — deterministic cue phrases. Always available, never fails, and the
//!    floor that makes the two tiers above strictly optional.
//!
//! Every tier is gated on confidence ([`crate::systemone::confidence_threshold`]): an
//! unconfident judgment is discarded and the next tier down answers. The last tier always
//! answers, so classification cannot fail — at worst it returns [`Intent::Exploratory`], whose
//! plan is **byte-identical to today's hard-coded pipeline**.
//!
//! ## Default-off, on purpose
//! `ask::recall` still runs [`RetrievalPlan::baseline`] unless routing is explicitly enabled
//! ([`routing_enabled`], `LORE_INTENT_ROUTING=1`) or an intent is passed in. Re-ranking is only
//! an improvement once it is *measured* to be one, and that measurement (recall@k per intent
//! against a labelled query set) is the gate for making it the default — see PLAN.md §5.4 J7.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::embed::DIM;
use crate::model::NodeKind;
use crate::systemone::{self, Answer, Ask, Question, SystemOne};

// ---------------------------------------------------------------------------
// Intent
// ---------------------------------------------------------------------------

/// What a recall query is *for*. Deliberately small and closed: seven coarse classes a cue
/// heuristic can hit and a few dozen labels can train, not a taxonomy nobody can label
/// consistently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Intent {
    /// A past choice and why it was made.
    Decision,
    /// How something is built, and where.
    Implementation,
    /// Who/when/which commit — the provenance axis.
    Provenance,
    /// What happened recently, newest first.
    Timeline,
    /// Where we left off; the state of a thing in flight.
    Continuity,
    /// A named code atom, exactly.
    CodeLookup,
    /// No clear signal. Runs the baseline pipeline unchanged.
    Exploratory,
}

impl Intent {
    /// Every intent, in a stable order. The order is load-bearing: it fixes the class order of a
    /// trained [`OnboardHead`], so it must never be reordered without bumping
    /// [`OnboardHead::FORMAT`].
    pub const ALL: [Intent; 7] = [
        Intent::Decision,
        Intent::Implementation,
        Intent::Provenance,
        Intent::Timeline,
        Intent::Continuity,
        Intent::CodeLookup,
        Intent::Exploratory,
    ];

    /// Stable wire/CLI tag.
    pub fn as_str(&self) -> &'static str {
        match self {
            Intent::Decision => "decision",
            Intent::Implementation => "implementation",
            Intent::Provenance => "provenance",
            Intent::Timeline => "timeline",
            Intent::Continuity => "continuity",
            Intent::CodeLookup => "code_lookup",
            Intent::Exploratory => "exploratory",
        }
    }

    /// Parse a tag; hyphens and case are forgiven so a CLI flag is pleasant.
    pub fn parse(s: &str) -> Option<Intent> {
        let norm = s.trim().to_lowercase().replace('-', "_");
        Intent::ALL.iter().copied().find(|i| i.as_str() == norm)
    }

    /// The description handed to a System-1 model as this option's criteria, and printed by
    /// `lore intent status`. One line, written as a discriminating rule rather than a gloss —
    /// it is the entire prompt the model gets for this class.
    pub fn describe(&self) -> &'static str {
        match self {
            Intent::Decision => {
                "The user wants a past decision and its rationale: what was chosen, why, and what was rejected."
            }
            Intent::Implementation => {
                "The user wants to know how something is built or where it lives in the code."
            }
            Intent::Provenance => {
                "The user wants the origin of a change: who made it, when, in which commit or session."
            }
            Intent::Timeline => {
                "The user wants what happened recently, ordered newest first; recency matters more than topical fit."
            }
            Intent::Continuity => {
                "The user is resuming work and wants the current state of a thing: what is settled, what is still open."
            }
            Intent::CodeLookup => {
                "The user is naming a specific code atom — a function, type, file or module — and wants that exact thing."
            }
            Intent::Exploratory => {
                "None of the above, or too vague to tell: a broad topical question with no clear shape."
            }
        }
    }
}

impl std::fmt::Display for Intent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// The retrieval plan
// ---------------------------------------------------------------------------

/// The fusion coefficients recall scores with. [`FusionWeights::BASELINE`] holds the exact
/// constants that were hard-coded in `ask::recall` before this module existed, so the default
/// path is unchanged by construction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FusionWeights {
    /// Cosine similarity coefficient on a semantic seed.
    pub semantic: f32,
    /// Recency coefficient on a semantic seed.
    pub recency: f32,
    /// How much of a seed's score a one-hop neighbour inherits.
    pub graph_seed: f32,
    /// Recency coefficient on a graph-expanded node.
    pub graph_recency: f32,
    /// Flat score an exact lexical match on a code atom earns.
    pub lexical_base: f32,
    /// Recency coefficient on an exact lexical match.
    pub lexical_recency: f32,
    /// Degree-centrality prior weight (value nodes only).
    pub centrality: f32,
}

impl FusionWeights {
    /// The shipped constants. Do not "tidy" these numbers — they are the recall baseline that
    /// `tests/e2e.rs` and `tests/continuity.rs` assert against.
    pub const BASELINE: FusionWeights = FusionWeights {
        semantic: 0.70,
        recency: 0.15,
        graph_seed: 0.35,
        graph_recency: 0.15,
        lexical_base: 0.60,
        lexical_recency: 0.10,
        centrality: 0.03,
    };
}

impl Default for FusionWeights {
    fn default() -> Self {
        FusionWeights::BASELINE
    }
}

/// How recall should run for one query.
#[derive(Debug, Clone)]
pub struct RetrievalPlan {
    pub intent: Intent,
    pub weights: FusionWeights,
    /// Semantic candidate pool = `max(k · pool_factor, pool_floor)`.
    pub pool_factor: usize,
    pub pool_floor: usize,
    /// How many top semantic seeds get expanded one hop.
    pub expand_seeds: usize,
    /// Whether the exact-lexical pass may admit code atoms at all.
    pub code_atoms: bool,
    /// Which tier classified this query (`"baseline"`, `"explicit"`, `"heuristic"`,
    /// `"onboard"`, `"systemone"`). Surfaced on the recall result so a ranking that looks
    /// wrong can be traced to the classifier that caused it.
    pub routed_by: &'static str,
    /// Classifier confidence in `[0,1]`; `1.0` when the intent was given explicitly.
    pub confidence: f32,
}

impl RetrievalPlan {
    /// The pre-routing pipeline, exactly. `Exploratory` + baseline weights + identity biases,
    /// so `recall()` through this plan is indistinguishable from the code it replaced.
    pub fn baseline() -> Self {
        RetrievalPlan {
            intent: Intent::Exploratory,
            weights: FusionWeights::BASELINE,
            pool_factor: 40,
            pool_floor: 256,
            expand_seeds: 3,
            code_atoms: true,
            routed_by: "baseline",
            confidence: 0.0,
        }
    }

    /// The plan for an intent. Every deviation from [`Self::baseline`] is a *nudge*: the
    /// per-kind priors in `ask` remain the base and these multiply them, so an intent can
    /// re-order results but never invent a candidate the baseline would have scored at zero.
    pub fn for_intent(intent: Intent) -> Self {
        let mut p = RetrievalPlan::baseline();
        p.intent = intent;
        p.routed_by = "explicit";
        p.confidence = 1.0;
        match intent {
            // A decision from May is still the answer; lean on topical fit, not freshness.
            Intent::Decision => {
                p.weights.semantic = 0.80;
                p.weights.recency = 0.08;
                p.weights.centrality = 0.05;
            }
            // The answer spans a value node *and* the code it names, so expand more widely.
            Intent::Implementation => {
                p.weights.graph_seed = 0.45;
                p.expand_seeds = 5;
            }
            // Provenance lives on edges, not in text: the graph leg carries this one.
            Intent::Provenance => {
                p.weights.semantic = 0.60;
                p.weights.graph_seed = 0.55;
                p.weights.lexical_base = 0.70;
                p.expand_seeds = 6;
            }
            // Recency *is* the ranking. Topical fit only breaks ties.
            Intent::Timeline => {
                p.weights.semantic = 0.40;
                p.weights.recency = 0.55;
                p.weights.graph_recency = 0.35;
                p.weights.centrality = 0.0;
            }
            // Resuming work: settled decisions first, but only the ones still live.
            Intent::Continuity => {
                p.weights.semantic = 0.65;
                p.weights.recency = 0.30;
                p.expand_seeds = 4;
            }
            // An exact name beats every fuzzy signal; widen the pool so a rare symbol is reached.
            Intent::CodeLookup => {
                p.weights.semantic = 0.45;
                p.weights.lexical_base = 0.95;
                p.weights.centrality = 0.0;
                p.pool_floor = 512;
            }
            Intent::Exploratory => {}
        }
        p
    }

    /// Per-kind multiplier applied **on top of** `ask::kind_weight`. `1.0` is "leave the
    /// baseline prior alone", and `Exploratory` returns `1.0` for every kind.
    pub fn kind_bias(&self, kind: NodeKind) -> f32 {
        // `Intent` and `NodeKind` share the names `Decision` and `Implementation`, so both are
        // aliased rather than glob-imported — a glob of each would make those two ambiguous.
        use Intent as I;
        use NodeKind as K;
        match (self.intent, kind) {
            (I::Exploratory, _) => 1.0,

            (I::Decision, K::Decision) => 1.25,
            (I::Decision, K::Implementation) => 1.05,
            (I::Decision, K::Turn) => 0.90,
            (I::Decision, K::Symbol | K::File) => 0.70,

            (I::Implementation, K::Implementation) => 1.25,
            (I::Implementation, K::File | K::Symbol) => 1.15,
            (I::Implementation, K::Module) => 1.10,
            (I::Implementation, K::Session) => 0.85,

            (I::Provenance, K::Commit) => 2.00,
            (I::Provenance, K::File) => 1.60,
            (I::Provenance, K::Person) => 1.50,
            (I::Provenance, K::Session) => 1.30,
            (I::Provenance, K::Symbol) => 1.20,
            (I::Provenance, K::Decision) => 0.90,

            (I::Timeline, K::Session) => 1.40,
            (I::Timeline, K::Turn) => 1.25,
            (I::Timeline, K::Commit) => 1.20,
            (I::Timeline, K::Symbol | K::File) => 0.80,

            (I::Continuity, K::Decision) => 1.15,
            (I::Continuity, K::Implementation) => 1.10,
            (I::Continuity, K::Session) => 1.20,
            (I::Continuity, K::DebtSignal) => 1.15,

            (I::CodeLookup, K::Symbol) => 2.20,
            (I::CodeLookup, K::File) => 2.00,
            (I::CodeLookup, K::Module) => 1.50,
            (I::CodeLookup, K::Turn) => 0.60,
            (I::CodeLookup, K::Decision) => 0.80,

            _ => 1.0,
        }
    }

    /// The semantic candidate pool for `k`.
    pub fn pool(&self, k: usize) -> usize {
        k.saturating_mul(self.pool_factor).max(self.pool_floor)
    }
}

impl Default for RetrievalPlan {
    fn default() -> Self {
        RetrievalPlan::baseline()
    }
}

// ---------------------------------------------------------------------------
// Tier 3 — the deterministic cue heuristic (always available)
// ---------------------------------------------------------------------------

/// Which tier answered a classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Heuristic,
    Onboard,
    SystemOne,
}

/// A classified query.
#[derive(Debug, Clone)]
pub struct Routed {
    pub intent: Intent,
    /// `[0,1]`. For the heuristic this is the winning cue mass over the total cue mass, so a
    /// query that fires cues for three intents scores low even when one of them wins.
    pub confidence: f32,
    pub by: &'static str,
}

impl Routed {
    /// The plan this routing implies, with the tier and confidence stamped on it.
    pub fn plan(&self) -> RetrievalPlan {
        let mut p = RetrievalPlan::for_intent(self.intent);
        p.routed_by = self.by;
        p.confidence = self.confidence;
        p
    }
}

/// Cue phrases per intent. Matched as substrings of the lowercased query, so a cue with a
/// trailing space (`"pr "`) only fires on a word, not inside another word.
const CUES: &[(Intent, &[&str])] = &[
    (
        Intent::Decision,
        &[
            "decide", "decided", "decision", "why did we", "why do we", "why are we", "chose",
            "choose", "chosen", "picked", "instead of", "rationale", "tradeoff", "trade-off",
            "settled on", "agreed", "rejected", "alternative",
        ],
    ),
    (
        Intent::Implementation,
        &[
            "how is", "how does", "how do we", "how are", "implement", "implemented",
            "implementation", "built", "wired", "architecture", "where is", "where does",
            "handled", "works",
        ],
    ),
    (
        Intent::Provenance,
        &[
            "who ", "who's", "whose", "when did", "which commit", "what commit", "commit",
            "author", "introduced", "landed", "blame", "pr ", "pull request", "changed by",
            "touched",
        ],
    ),
    (
        Intent::Timeline,
        &[
            "recent", "recently", "yesterday", "today", "last week", "this week", "latest",
            "what happened", "timeline", "lately", "past few", "since ",
        ],
    ),
    (
        Intent::Continuity,
        &[
            "where was i", "where did i", "where we left", "catch me up", "current state",
            "state of", "resume", "pick up", "what's left", "whats left", "still open",
            "in progress", "status of", "outstanding", "next step",
        ],
    ),
    (
        Intent::CodeLookup,
        &[
            "find ", "show me", "locate", "definition", "defined", "function ", "struct ",
            "enum ", "trait ", "fn ", "symbol", "class ", "method ", "grep",
        ],
    ),
];

/// A cue that leads the query counts for more — question shape is set by its first words.
const LEAD_BONUS: f32 = 0.5;
/// A code-ish token (`snake_case`, `camelCase`, `foo.rs`, `a::b`) nudges toward a code lookup,
/// but weighs less than an explicit cue so "what did we decide about `store.rs`" stays a
/// decision query.
const IDENTIFIER_WEIGHT: f32 = 0.75;
/// The floor is exactly **one signal**: a single cue phrase (`1.0`) or a single code-ish token
/// ([`IDENTIFIER_WEIGHT`]). Below that there is nothing to route on, so the baseline plan runs.
const MIN_CUE_MASS: f32 = IDENTIFIER_WEIGHT;

/// Classify by cue phrases. Never fails; an unrecognized query is
/// `Exploratory` with confidence `0.0`.
pub fn heuristic(query: &str) -> Routed {
    let q = query.to_lowercase();
    let mut scores = [0.0f32; Intent::ALL.len()];

    for (intent, cues) in CUES {
        let idx = Intent::ALL.iter().position(|i| i == intent).expect("cue intent is in ALL");
        for cue in *cues {
            if let Some(at) = q.find(cue) {
                scores[idx] += 1.0;
                if at <= 2 {
                    scores[idx] += LEAD_BONUS;
                }
            }
        }
    }

    if query.split_whitespace().any(looks_like_identifier) {
        let idx = Intent::ALL.iter().position(|i| *i == Intent::CodeLookup).unwrap();
        scores[idx] += IDENTIFIER_WEIGHT;
    }

    let total: f32 = scores.iter().sum();
    // Strictly-greater, scanning in `Intent::ALL` order: an exact tie is broken by that order,
    // which puts the value intents (Decision, Implementation) ahead of the structural ones. An
    // explicit cue is worth 1.0 and an identifier 0.75, so a cue never ties with an identifier.
    let (best, mass) = scores.iter().enumerate().fold((0usize, 0.0f32), |acc, (i, s)| {
        if *s > acc.1 {
            (i, *s)
        } else {
            acc
        }
    });

    if mass < MIN_CUE_MASS || total <= 0.0 {
        return Routed { intent: Intent::Exploratory, confidence: 0.0, by: "heuristic" };
    }
    Routed { intent: Intent::ALL[best], confidence: mass / total, by: "heuristic" }
}

/// Whether a whitespace token looks like a code identifier rather than prose.
fn looks_like_identifier(tok: &str) -> bool {
    let t = tok.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '.' && c != ':');
    if t.len() < 3 || !t.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_') {
        return false;
    }
    let snake = t.contains('_');
    let path = t.contains('.') && !t.ends_with('.');
    let sep = t.contains("::");
    // camelCase / PascalCase with an internal capital, and not just a capitalized word.
    let camel = t.chars().skip(1).any(|c| c.is_uppercase()) && t.chars().any(|c| c.is_lowercase());
    snake || path || sep || camel
}

// ---------------------------------------------------------------------------
// Tier 2 — the onboard head (the finetunable layer)
// ---------------------------------------------------------------------------

/// Hyperparameters for [`OnboardHead::train`]. The defaults train a few dozen labels in
/// single-digit milliseconds; they are exposed because a user with hundreds of labels will want
/// more epochs and a smaller step.
#[derive(Debug, Clone, Copy)]
pub struct TrainConfig {
    pub epochs: usize,
    pub lr: f32,
    /// L2 weight decay. Small but non-zero: with a handful of labels per class against a
    /// 256-dim input, an unregularized head memorizes the training queries.
    pub l2: f32,
    /// Shuffle seed. Fixed by default so a retrain on unchanged labels is reproducible.
    pub seed: u64,
}

impl Default for TrainConfig {
    fn default() -> Self {
        TrainConfig { epochs: 300, lr: 0.25, l2: 1e-4, seed: 0x5EED_1234_ABCD_0001 }
    }
}

/// A multinomial logistic-regression classifier over the store's query embeddings.
///
/// Why this and not something bigger: the embedding already exists (the store computes it for
/// every query), so a linear head costs one `dim × classes` matrix — a few KB — and its
/// gradient is closed-form. It trains on the **user's own labelled queries**, so it learns how
/// *they* phrase things rather than how the cue table guesses they might, and it runs with zero
/// new dependencies inside the air-gapped default build. It is a barebone that can be replaced
/// behind [`Router`] without touching a caller.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OnboardHead {
    /// On-disk format. Bump when the class order or the weight layout changes.
    pub format: u32,
    /// The embedder that produced the training vectors. A head is only valid against the
    /// embedder it was trained on — the same guard the store applies to its vector table.
    pub embedder: String,
    pub dim: usize,
    /// Class order, as `Intent::as_str` tags. Persisted rather than assumed, so a head trained
    /// before a class was added still loads and predicts over its own classes.
    pub classes: Vec<String>,
    /// `[class][dim]` weights.
    pub w: Vec<Vec<f32>>,
    /// `[class]` biases.
    pub b: Vec<f32>,
    pub trained_on: usize,
    pub trained_ms: i64,
}

impl OnboardHead {
    pub const FORMAT: u32 = 1;

    /// Fit a head to `samples` (`(embedding, intent)`).
    ///
    /// Errors — rather than returning a head that cannot discriminate — when there are fewer
    /// than two distinct classes, when a vector's width disagrees with `dim`, or when a class
    /// has no examples. A caller that gets an `Err` keeps using the heuristic.
    pub fn train(
        embedder: &str,
        dim: usize,
        samples: &[(Vec<f32>, Intent)],
        cfg: &TrainConfig,
    ) -> anyhow::Result<Self> {
        if samples.is_empty() {
            anyhow::bail!("no labelled queries to train on");
        }
        // Class order follows `Intent::ALL`, restricted to the classes actually present.
        let classes: Vec<Intent> =
            Intent::ALL.iter().copied().filter(|i| samples.iter().any(|(_, s)| s == i)).collect();
        if classes.len() < 2 {
            anyhow::bail!(
                "need labelled queries for at least 2 intents to train (got {}: {})",
                classes.len(),
                classes.iter().map(|c| c.as_str()).collect::<Vec<_>>().join(", ")
            );
        }
        for (v, _) in samples {
            if v.len() != dim {
                anyhow::bail!("embedding width {} does not match dim {dim}", v.len());
            }
        }

        let n_c = classes.len();
        let mut w = vec![vec![0.0f32; dim]; n_c];
        let mut b = vec![0.0f32; n_c];
        let class_of = |i: Intent| classes.iter().position(|c| *c == i).expect("class present");

        let mut order: Vec<usize> = (0..samples.len()).collect();
        let mut rng = cfg.seed | 1; // xorshift64 must not be seeded with 0
        let mut probs = vec![0.0f32; n_c];

        for _ in 0..cfg.epochs {
            // Deterministic Fisher-Yates, so a retrain on unchanged labels is reproducible.
            for i in (1..order.len()).rev() {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                order.swap(i, (rng % (i as u64 + 1)) as usize);
            }
            for &si in &order {
                let (x, y) = (&samples[si].0, class_of(samples[si].1));
                // forward: softmax over logits, max-shifted for numerical stability
                let mut max = f32::NEG_INFINITY;
                for c in 0..n_c {
                    let z = dot(&w[c], x) + b[c];
                    probs[c] = z;
                    if z > max {
                        max = z;
                    }
                }
                let mut sum = 0.0;
                for p in probs.iter_mut() {
                    *p = (*p - max).exp();
                    sum += *p;
                }
                for p in probs.iter_mut() {
                    *p /= sum;
                }
                // backward: dL/dz = p - onehot(y)
                for c in 0..n_c {
                    let g = probs[c] - if c == y { 1.0 } else { 0.0 };
                    let step = cfg.lr * g;
                    let decay = 1.0 - cfg.lr * cfg.l2;
                    let wc = &mut w[c];
                    for (wi, xi) in wc.iter_mut().zip(x.iter()) {
                        *wi = *wi * decay - step * xi;
                    }
                    b[c] -= step;
                }
            }
        }

        Ok(OnboardHead {
            format: Self::FORMAT,
            embedder: embedder.to_string(),
            dim,
            classes: classes.iter().map(|c| c.as_str().to_string()).collect(),
            w,
            b,
            trained_on: samples.len(),
            trained_ms: chrono::Utc::now().timestamp_millis(),
        })
    }

    /// Predict an intent and its probability for `v`.
    ///
    /// Refuses a head trained under a different embedder or width: comparing a query embedded
    /// by one backend against weights fitted on another is meaningless, and silently doing it
    /// would look like a badly-tuned classifier rather than a misconfiguration.
    /// Check the head's internal shape is self-consistent.
    ///
    /// [`Self::train`] can only produce a consistent head, so this is about heads that arrived
    /// from **outside**: `head.json` on disk (hand-edited, truncated by a full disk, restored from
    /// a bad backup) or one carried in an imported bundle. Without it, `predict` indexes `b[c]`
    /// and `classes[best.0]` by a position taken from `w` and **panics** on a length mismatch —
    /// and a panic is not something [`Router::classify`] can catch and degrade from, unlike the
    /// `Err` every other failure here returns. A weight row of the wrong width is worse than a
    /// panic: `dot` zips and stops at the shorter slice, so it silently scores against a
    /// truncated vector.
    pub fn check_shape(&self) -> anyhow::Result<()> {
        if self.classes.is_empty() {
            anyhow::bail!("onboard head carries no classes");
        }
        if self.w.len() != self.classes.len() || self.b.len() != self.classes.len() {
            anyhow::bail!(
                "onboard head is inconsistent: {} classes, {} weight rows, {} biases",
                self.classes.len(),
                self.w.len(),
                self.b.len()
            );
        }
        if let Some(bad) = self.w.iter().position(|row| row.len() != self.dim) {
            anyhow::bail!(
                "onboard head weight row {bad} is {} wide but the head declares dim {}",
                self.w[bad].len(),
                self.dim
            );
        }
        Ok(())
    }

    pub fn predict(&self, embedder: &str, v: &[f32]) -> anyhow::Result<(Intent, f32)> {
        if self.format != Self::FORMAT {
            anyhow::bail!("onboard head format {} is not {}", self.format, Self::FORMAT);
        }
        // Before any positional indexing below.
        self.check_shape()?;
        if self.embedder != embedder {
            anyhow::bail!(
                "onboard head was trained under embedder `{}`, store is `{embedder}` — retrain it",
                self.embedder
            );
        }
        if v.len() != self.dim {
            anyhow::bail!("query width {} does not match head dim {}", v.len(), self.dim);
        }
        let mut best = (0usize, f32::NEG_INFINITY);
        let mut zs = Vec::with_capacity(self.classes.len());
        for (c, wc) in self.w.iter().enumerate() {
            let z = dot(wc, v) + self.b[c];
            zs.push(z);
            if z > best.1 {
                best = (c, z);
            }
        }
        let max = best.1;
        let sum: f32 = zs.iter().map(|z| (z - max).exp()).sum();
        let p = 1.0 / sum; // exp(max - max) / sum
        let intent = Intent::parse(&self.classes[best.0])
            .ok_or_else(|| anyhow::anyhow!("unknown class `{}` in head", self.classes[best.0]))?;
        Ok((intent, p))
    }

    /// Write the head as JSON, creating the parent directory.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }

    /// Read a head from JSON, rejecting one whose shape is not self-consistent.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let bytes = std::fs::read(path)?;
        let head: Self = serde_json::from_slice(&bytes)?;
        head.check_shape()?;
        Ok(head)
    }
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

// ---------------------------------------------------------------------------
// Labels — the training corpus
// ---------------------------------------------------------------------------

/// One labelled query. Append-only JSONL, in the house style: nothing is ever rewritten, and a
/// corrected label is a newer record for the same query (the last one wins at read time).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Label {
    pub query: String,
    pub intent: String,
    pub ts_ms: i64,
    /// Where the label came from: `"manual"` today; `"feedback"` once recall outcomes are
    /// captured (PLAN.md §5.4 J4).
    #[serde(default)]
    pub source: String,
}

/// `<data_dir>/intent/labels.jsonl`
pub fn labels_path(data_dir: &Path) -> PathBuf {
    data_dir.join("intent").join("labels.jsonl")
}

/// `<data_dir>/intent/head.json`
pub fn head_path(data_dir: &Path) -> PathBuf {
    data_dir.join("intent").join("head.json")
}

/// Append a label. Creates `<data_dir>/intent/` on first use.
pub fn append_label(data_dir: &Path, label: &Label) -> anyhow::Result<()> {
    use std::io::Write;
    let path = labels_path(data_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
    writeln!(f, "{}", serde_json::to_string(label)?)?;
    Ok(())
}

/// Read every label, newest-wins per query. A malformed line is skipped, not fatal — the file
/// is append-only and a torn last write must not cost the whole corpus.
pub fn read_labels(data_dir: &Path) -> anyhow::Result<Vec<Label>> {
    let path = labels_path(data_dir);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(&path)?;
    let mut by_query: std::collections::BTreeMap<String, Label> = std::collections::BTreeMap::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        if let Ok(l) = serde_json::from_str::<Label>(line) {
            let key = l.query.trim().to_lowercase();
            match by_query.get(&key) {
                Some(prev) if prev.ts_ms > l.ts_ms => {}
                _ => {
                    by_query.insert(key, l);
                }
            }
        }
    }
    Ok(by_query.into_values().collect())
}

// ---------------------------------------------------------------------------
// The router
// ---------------------------------------------------------------------------

/// Whether recall should route by intent instead of running the baseline plan.
///
/// Default **off**. Routing changes ranking, and ranking changes are only shipped on evidence;
/// until the per-intent recall@k gate in PLAN.md §5.4 J7 is measured, this is opt-in.
pub fn routing_enabled() -> bool {
    matches!(
        std::env::var("LORE_INTENT_ROUTING").ok().as_deref().map(str::trim),
        Some("1") | Some("true") | Some("on") | Some("yes")
    )
}

/// Picks the best available classifier for a query, falling back down the tiers.
pub struct Router {
    threshold: f32,
    head: Option<OnboardHead>,
    provider: Option<Box<dyn SystemOne>>,
}

impl Router {
    /// The heuristic alone — no head, no provider. What the default build uses.
    pub fn heuristic_only() -> Self {
        Router { threshold: systemone::confidence_threshold(), head: None, provider: None }
    }

    /// Load whatever is configured: the trained head at `<data_dir>/intent/head.json` if it is
    /// there and readable, and a System-1 provider if one is configured *and* the binary was
    /// built with it. Neither is required, and a broken one is a `debug` line, not an error —
    /// classification must not be a reason `lore ask` fails.
    pub fn from_env(data_dir: &Path) -> Self {
        let head = match OnboardHead::load(&head_path(data_dir)) {
            Ok(h) => Some(h),
            Err(e) => {
                let p = head_path(data_dir);
                if p.exists() {
                    tracing::warn!("ignoring unreadable onboard head at {}: {e}", p.display());
                }
                None
            }
        };
        Router { threshold: systemone::confidence_threshold(), head, provider: systemone::from_env() }
    }

    /// Override the confidence gate (builder style).
    pub fn with_threshold(mut self, t: f32) -> Self {
        self.threshold = t;
        self
    }

    /// Install a provider directly — the seam a test double plugs into.
    pub fn with_provider(mut self, p: Box<dyn SystemOne>) -> Self {
        self.provider = Some(p);
        self
    }

    /// Install a head directly.
    pub fn with_head(mut self, h: OnboardHead) -> Self {
        self.head = Some(h);
        self
    }

    /// Which tiers are live, for `lore intent status`.
    pub fn tiers(&self) -> Vec<Tier> {
        let mut t = Vec::new();
        if self.provider.is_some() {
            t.push(Tier::SystemOne);
        }
        if self.head.is_some() {
            t.push(Tier::Onboard);
        }
        t.push(Tier::Heuristic);
        t
    }

    /// Classify `query`.
    ///
    /// `embedding` is the query vector from the store's embedder (pass `None` to skip the
    /// onboard tier), and `embedder_id` is that embedder's id, checked against the head.
    /// Always returns a `Routed` — the heuristic is the floor.
    pub fn classify(&self, query: &str, embedding: Option<&[f32]>, embedder_id: &str) -> Routed {
        if let Some(p) = &self.provider {
            match self.classify_via_provider(p.as_ref(), query) {
                Ok(Some(r)) => return r,
                Ok(None) => tracing::debug!("System-1 intent below threshold; falling back"),
                Err(e) => tracing::debug!("System-1 intent routing failed ({e}); falling back"),
            }
        }
        if let (Some(h), Some(v)) = (&self.head, embedding) {
            match h.predict(embedder_id, v) {
                Ok((intent, p)) if p >= self.threshold => {
                    return Routed { intent, confidence: p, by: "onboard" }
                }
                Ok((_, p)) => tracing::debug!("onboard head confidence {p:.2} below threshold"),
                Err(e) => tracing::debug!("onboard head unusable ({e}); falling back"),
            }
        }
        heuristic(query)
    }

    /// The plan for `query`. Honours [`routing_enabled`]: when routing is off this is the
    /// baseline plan and no classifier runs at all (so no key is read and no vector is embedded
    /// for routing's sake).
    pub fn plan(&self, query: &str, embedding: Option<&[f32]>, embedder_id: &str) -> RetrievalPlan {
        if !routing_enabled() {
            return RetrievalPlan::baseline();
        }
        self.classify(query, embedding, embedder_id).plan()
    }

    /// Ask a System-1 provider to pick the intent. `Ok(None)` means it answered but not
    /// confidently enough.
    fn classify_via_provider(
        &self,
        provider: &dyn SystemOne,
        query: &str,
    ) -> anyhow::Result<Option<Routed>> {
        let verdict = provider.ask(&Ask::new(query).ask("intent", intent_question()))?;
        let Some(answer) = verdict.get_confident("intent", self.threshold) else {
            return Ok(None);
        };
        let Answer::Choice { choice, .. } = answer else {
            anyhow::bail!("intent answer was not a choice");
        };
        let intent = Intent::parse(choice)
            .ok_or_else(|| anyhow::anyhow!("provider returned unknown intent `{choice}`"))?;
        Ok(Some(Routed { intent, confidence: answer.confidence(), by: "systemone" }))
    }
}

/// The typed `choice` question that asks a System-1 model to route a query.
///
/// Built from [`Intent::ALL`] and [`Intent::describe`], so adding an intent updates the model's
/// option set and the CLI's help from one place and cannot drift between them.
pub fn intent_question() -> Question {
    Question::Choice {
        instructions: "The state is a developer's question to a memory system holding their past \
                       chat sessions and their repository. Which kind of answer are they asking \
                       for?"
            .to_string(),
        options: Intent::ALL
            .iter()
            .map(|i| (i.as_str().to_string(), Some(i.describe().to_string())))
            .collect(),
    }
}

/// Embed a label set with `embed`, ready for [`OnboardHead::train`]. Labels whose intent tag no
/// longer parses are dropped (a class was renamed), rather than failing the whole training run.
pub fn training_samples(
    labels: &[Label],
    embed: impl Fn(&str) -> Vec<f32>,
) -> Vec<(Vec<f32>, Intent)> {
    labels
        .iter()
        .filter_map(|l| Intent::parse(&l.intent).map(|i| (embed(&l.query), i)))
        .collect()
}

/// The embedding width a head is trained at, for callers that need it before a store is open.
pub const HEAD_DIM: usize = DIM;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_plan_is_the_pre_routing_pipeline() {
        let p = RetrievalPlan::baseline();
        assert_eq!(p.intent, Intent::Exploratory);
        assert_eq!(p.weights, FusionWeights::BASELINE);
        assert_eq!(p.pool(8), 320, "max(8*40, 256)");
        assert_eq!(p.pool(1), 256, "the floor applies for small k");
        assert_eq!(p.expand_seeds, 3);
        assert!(p.code_atoms);
        // Exploratory must not touch any prior — that is what makes the default path identical.
        for k in [
            NodeKind::Decision,
            NodeKind::Symbol,
            NodeKind::Commit,
            NodeKind::Session,
            NodeKind::File,
        ] {
            assert_eq!(p.kind_bias(k), 1.0, "{k:?} must be unbiased under Exploratory");
        }
    }

    #[test]
    fn plans_bias_toward_what_answers_their_intent() {
        let d = RetrievalPlan::for_intent(Intent::Decision);
        assert!(d.kind_bias(NodeKind::Decision) > 1.0);
        assert!(d.kind_bias(NodeKind::Symbol) < 1.0);
        assert!(d.weights.recency < FusionWeights::BASELINE.recency, "age is not a demerit");

        let t = RetrievalPlan::for_intent(Intent::Timeline);
        assert!(t.weights.recency > t.weights.semantic, "recency dominates a timeline query");
        assert_eq!(t.weights.centrality, 0.0, "a hub is not 'recent'");

        let c = RetrievalPlan::for_intent(Intent::CodeLookup);
        assert!(c.kind_bias(NodeKind::Symbol) > 2.0);
        assert!(c.weights.lexical_base > FusionWeights::BASELINE.lexical_base);
        assert_eq!(c.pool(1), 512, "a rare symbol needs a wider pool");

        let pr = RetrievalPlan::for_intent(Intent::Provenance);
        assert!(pr.kind_bias(NodeKind::Commit) > pr.kind_bias(NodeKind::Decision));
        assert!(pr.expand_seeds > RetrievalPlan::baseline().expand_seeds);
    }

    #[test]
    fn heuristic_routes_the_representative_queries() {
        let cases = [
            ("what did we decide about the storage engine", Intent::Decision),
            ("why did we choose redb instead of sled", Intent::Decision),
            ("how is the WAL implemented", Intent::Implementation),
            ("which commit introduced the retry budget", Intent::Provenance),
            ("what happened yesterday", Intent::Timeline),
            ("catch me up on the auth module", Intent::Continuity),
            ("find create_invoice", Intent::CodeLookup),
        ];
        for (q, want) in cases {
            let got = heuristic(q);
            assert_eq!(got.intent, want, "query {q:?} routed to {} ({:.2})", got.intent, got.confidence);
            assert!(got.confidence > 0.0);
            assert_eq!(got.by, "heuristic");
        }
    }

    #[test]
    fn heuristic_falls_back_to_exploratory_without_signal() {
        for q in ["retries", "the graph", "", "redb"] {
            let r = heuristic(q);
            assert_eq!(r.intent, Intent::Exploratory, "{q:?}");
            assert_eq!(r.confidence, 0.0);
            // And the plan it implies leaves the pipeline alone.
            assert_eq!(r.plan().weights, FusionWeights::BASELINE);
        }
    }

    #[test]
    fn an_explicit_cue_outweighs_a_bare_identifier() {
        // `store.rs` reads as an identifier, but the decision cue is the stronger signal.
        assert_eq!(heuristic("what did we decide about store.rs").intent, Intent::Decision);
        // With no cue at all, the identifier carries it.
        assert_eq!(heuristic("store.rs").intent, Intent::CodeLookup);
        assert_eq!(heuristic("MemGraph::neighbors").intent, Intent::CodeLookup);
    }

    #[test]
    fn identifier_detection_rejects_prose() {
        assert!(looks_like_identifier("create_invoice"));
        assert!(looks_like_identifier("store.rs"));
        assert!(looks_like_identifier("MemGraph::neighbors"));
        assert!(looks_like_identifier("parseResponse"));
        assert!(!looks_like_identifier("Decision"), "a capitalized word is prose");
        assert!(!looks_like_identifier("the"));
        assert!(!looks_like_identifier("we"));
    }

    #[test]
    fn confidence_falls_when_several_intents_fire() {
        // One clean cue set vs. a query that trips decision *and* provenance cues.
        let clean = heuristic("what happened yesterday");
        let muddy = heuristic("who decided this and when did it land");
        assert!(
            muddy.confidence < clean.confidence,
            "muddy {:.2} should be less certain than clean {:.2}",
            muddy.confidence,
            clean.confidence
        );
    }

    #[test]
    fn intent_tags_round_trip() {
        for i in Intent::ALL {
            assert_eq!(Intent::parse(i.as_str()), Some(i));
            assert_eq!(Intent::parse(&i.as_str().to_uppercase().replace('_', "-")), Some(i));
            assert!(!i.describe().is_empty());
        }
        assert_eq!(Intent::parse("nonsense"), None);
    }

    // --- the onboard head -------------------------------------------------

    /// A crude separable embedding: three disjoint one-hot-ish bands, so training must find a
    /// perfect boundary without depending on the real embedder.
    fn vec_for(band: usize) -> Vec<f32> {
        let mut v = vec![0.0; DIM];
        for i in 0..8 {
            v[band * 8 + i] = 1.0;
        }
        v
    }

    fn samples() -> Vec<(Vec<f32>, Intent)> {
        vec![
            (vec_for(0), Intent::Decision),
            (vec_for(0), Intent::Decision),
            (vec_for(1), Intent::Timeline),
            (vec_for(1), Intent::Timeline),
            (vec_for(2), Intent::CodeLookup),
            (vec_for(2), Intent::CodeLookup),
        ]
    }

    #[test]
    fn head_trains_predicts_and_round_trips_on_disk() {
        let s = samples();
        let head = OnboardHead::train("hash-256", DIM, &s, &TrainConfig::default()).unwrap();
        assert_eq!(head.trained_on, 6);
        assert_eq!(head.classes, vec!["decision", "timeline", "code_lookup"], "ALL order, present only");

        for (v, want) in &s {
            let (got, p) = head.predict("hash-256", v).unwrap();
            assert_eq!(got, *want);
            assert!(p > 0.5, "separable bands should train confidently, got {p:.3}");
        }

        let dir = tempfile::tempdir().unwrap();
        let path = head_path(dir.path());
        head.save(&path).unwrap();
        let back = OnboardHead::load(&path).unwrap();
        assert_eq!(back.classes, head.classes);
        let (got, _) = back.predict("hash-256", &vec_for(1)).unwrap();
        assert_eq!(got, Intent::Timeline);
    }

    #[test]
    fn a_malformed_head_errors_instead_of_panicking() {
        // `train` cannot produce these; a hand-edited or truncated head.json can, and `predict`
        // used to index `b[c]` / `classes[best.0]` positionally and panic — which `Router` cannot
        // catch, unlike the Err every other failure returns.
        let good = OnboardHead::train("hash-256", DIM, &samples(), &TrainConfig::default()).unwrap();
        assert!(good.check_shape().is_ok());

        // Fewer biases than weight rows -> the old `self.b[c]` panic.
        let mut short_b = good.clone();
        short_b.b.pop();
        let e = short_b.predict("hash-256", &vec_for(0)).unwrap_err().to_string();
        assert!(e.contains("inconsistent"), "{e}");

        // Fewer classes than weight rows -> the old `self.classes[best.0]` panic.
        let mut short_classes = good.clone();
        short_classes.classes.pop();
        assert!(short_classes.predict("hash-256", &vec_for(0)).is_err());

        // No classes at all.
        let mut empty = good.clone();
        empty.classes.clear();
        empty.w.clear();
        empty.b.clear();
        assert!(empty.check_shape().unwrap_err().to_string().contains("no classes"));

        // A wrong-width weight row scored against a silently truncated vector.
        let mut narrow = good.clone();
        narrow.w[1].truncate(DIM - 1);
        let e = narrow.predict("hash-256", &vec_for(1)).unwrap_err().to_string();
        assert!(e.contains("weight row 1"), "{e}");
    }

    #[test]
    fn loading_a_malformed_head_is_refused_at_the_door() {
        let dir = tempfile::tempdir().unwrap();
        let path = head_path(dir.path());
        let mut head =
            OnboardHead::train("hash-256", DIM, &samples(), &TrainConfig::default()).unwrap();
        head.b.pop();
        // Write it past `save`'s back, the way a truncated file or a bad restore would.
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_vec(&head).unwrap()).unwrap();

        assert!(OnboardHead::load(&path).is_err(), "load must validate, not defer to predict");
        // And the router treats an unloadable head as absent rather than failing a query.
        let r = Router::from_env(dir.path());
        assert_eq!(r.tiers(), vec![Tier::Heuristic]);
        assert_eq!(r.classify("find create_invoice", None, "hash-256").intent, Intent::CodeLookup);
    }

    #[test]
    fn the_baseline_weights_are_pinned_to_their_0_1_1_literals() {
        // The equivalence tests prove `recall` delegates with the baseline plan; they cannot
        // notice the baseline VALUES changing, because both sides would move together. These are
        // the seven 0.1.1 constants, asserted literally, so editing one fails here.
        let w = FusionWeights::BASELINE;
        assert_eq!(w.semantic, 0.70);
        assert_eq!(w.recency, 0.15);
        assert_eq!(w.graph_seed, 0.35);
        assert_eq!(w.graph_recency, 0.15);
        assert_eq!(w.lexical_base, 0.60);
        assert_eq!(w.lexical_recency, 0.10);
        assert_eq!(w.centrality, 0.03);

        // And the rest of the baseline plan's shape.
        let p = RetrievalPlan::baseline();
        assert_eq!((p.pool_factor, p.pool_floor, p.expand_seeds), (40, 256, 3));
        assert!(p.code_atoms);
    }

    #[test]
    fn head_refuses_a_mismatched_embedder_or_width() {
        let head = OnboardHead::train("hash-256", DIM, &samples(), &TrainConfig::default()).unwrap();
        let err = head.predict("glove-100", &vec_for(0)).unwrap_err().to_string();
        assert!(err.contains("retrain"), "must say what to do: {err}");
        assert!(head.predict("hash-256", &[0.0; 4]).is_err(), "width mismatch");
    }

    #[test]
    fn training_needs_two_classes_and_consistent_widths() {
        let one_class = vec![(vec_for(0), Intent::Decision), (vec_for(0), Intent::Decision)];
        let err = OnboardHead::train("hash-256", DIM, &one_class, &TrainConfig::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("at least 2 intents"), "{err}");

        assert!(OnboardHead::train("hash-256", DIM, &[], &TrainConfig::default()).is_err());

        let bad_width = vec![(vec![0.0; 4], Intent::Decision), (vec_for(1), Intent::Timeline)];
        assert!(OnboardHead::train("hash-256", DIM, &bad_width, &TrainConfig::default()).is_err());
    }

    #[test]
    fn training_is_reproducible() {
        let a = OnboardHead::train("hash-256", DIM, &samples(), &TrainConfig::default()).unwrap();
        let b = OnboardHead::train("hash-256", DIM, &samples(), &TrainConfig::default()).unwrap();
        assert_eq!(a.w, b.w, "a fixed seed must give identical weights");
        assert_eq!(a.b, b.b);
    }

    // --- labels -----------------------------------------------------------

    #[test]
    fn labels_append_and_newest_wins_per_query() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        assert!(read_labels(d).unwrap().is_empty(), "no file yet is not an error");

        let l = |q: &str, i: Intent, ts: i64| Label {
            query: q.into(),
            intent: i.as_str().into(),
            ts_ms: ts,
            source: "manual".into(),
        };
        append_label(d, &l("what happened yesterday", Intent::Decision, 100)).unwrap();
        append_label(d, &l("find create_invoice", Intent::CodeLookup, 110)).unwrap();
        // A correction for the first query.
        append_label(d, &l("What happened yesterday", Intent::Timeline, 200)).unwrap();

        let got = read_labels(d).unwrap();
        assert_eq!(got.len(), 2, "the correction replaces, not duplicates: {got:?}");
        let fixed = got.iter().find(|x| x.query.eq_ignore_ascii_case("what happened yesterday")).unwrap();
        assert_eq!(fixed.intent, "timeline");
    }

    #[test]
    fn a_torn_line_does_not_cost_the_corpus() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        append_label(d, &Label {
            query: "how is the WAL implemented".into(),
            intent: "implementation".into(),
            ts_ms: 1,
            source: "manual".into(),
        })
        .unwrap();
        // Simulate a kill mid-write: a half-written final line.
        let mut f = std::fs::OpenOptions::new().append(true).open(labels_path(d)).unwrap();
        write!(f, "{{\"query\":\"trunc").unwrap();
        drop(f);

        let got = read_labels(d).unwrap();
        assert_eq!(got.len(), 1, "the good record survives");
    }

    // --- the router -------------------------------------------------------

    /// A provider that answers the intent question with a fixed choice + confidence.
    struct FakeJev {
        choice: &'static str,
        confidence: f32,
    }
    impl SystemOne for FakeJev {
        fn id(&self) -> &str {
            "fake-jev"
        }
        fn ask(&self, ask: &Ask) -> anyhow::Result<crate::systemone::Verdict> {
            // Assert the router really asks a `choice` question over every intent.
            let (_, q) = ask.questions.first().expect("a question was asked");
            match q {
                Question::Choice { options, .. } => {
                    assert_eq!(options.len(), Intent::ALL.len());
                }
                other => panic!("expected a choice question, got {}", other.type_tag()),
            }
            let body = serde_json::json!({
                "model": "fake-jev",
                "answers": { "intent": {
                    "type": "choice",
                    "choice": self.choice,
                    "probabilities": { self.choice: self.confidence },
                    "confidence": self.confidence
                } }
            });
            crate::systemone::parse_response(&body)
        }
    }

    /// A provider that always fails, to prove the router degrades rather than erroring.
    struct BrokenJev;
    impl SystemOne for BrokenJev {
        fn id(&self) -> &str {
            "broken"
        }
        fn ask(&self, _: &Ask) -> anyhow::Result<crate::systemone::Verdict> {
            anyhow::bail!("network unreachable")
        }
    }

    #[test]
    fn provider_wins_when_confident() {
        let r = Router::heuristic_only()
            .with_provider(Box::new(FakeJev { choice: "provenance", confidence: 0.9 }));
        // The heuristic would say Decision; a confident provider overrides it.
        let got = r.classify("what did we decide about retries", None, "hash-256");
        assert_eq!(got.intent, Intent::Provenance);
        assert_eq!(got.by, "systemone");
    }

    #[test]
    fn unconfident_or_broken_provider_falls_through_to_the_heuristic() {
        let unconfident = Router::heuristic_only()
            .with_provider(Box::new(FakeJev { choice: "provenance", confidence: 0.2 }));
        let got = unconfident.classify("what did we decide about retries", None, "hash-256");
        assert_eq!(got.intent, Intent::Decision, "the heuristic answered");
        assert_eq!(got.by, "heuristic");

        let broken = Router::heuristic_only().with_provider(Box::new(BrokenJev));
        let got = broken.classify("what happened yesterday", None, "hash-256");
        assert_eq!(got.intent, Intent::Timeline);
        assert_eq!(got.by, "heuristic");
    }

    #[test]
    fn an_unknown_intent_from_a_provider_is_rejected_not_trusted() {
        let r = Router::heuristic_only()
            .with_provider(Box::new(FakeJev { choice: "vibes", confidence: 0.99 }));
        let got = r.classify("find create_invoice", None, "hash-256");
        assert_eq!(got.by, "heuristic", "an unparseable class must not become an intent");
        assert_eq!(got.intent, Intent::CodeLookup);
    }

    #[test]
    fn onboard_tier_sits_between_provider_and_heuristic() {
        let head = OnboardHead::train("hash-256", DIM, &samples(), &TrainConfig::default()).unwrap();
        let r = Router::heuristic_only().with_head(head).with_threshold(0.5);

        // Band 1 trains to Timeline; the query text has no cue, so only the head can answer.
        let got = r.classify("the graph", Some(&vec_for(1)), "hash-256");
        assert_eq!(got.intent, Intent::Timeline);
        assert_eq!(got.by, "onboard");

        // No embedding passed -> the tier is skipped entirely.
        assert_eq!(r.classify("the graph", None, "hash-256").by, "heuristic");
        // Wrong embedder -> the head refuses and the heuristic answers.
        assert_eq!(r.classify("the graph", Some(&vec_for(1)), "glove-100").by, "heuristic");

        assert_eq!(r.tiers(), vec![Tier::Onboard, Tier::Heuristic]);
    }

    #[test]
    fn plan_respects_the_routing_switch() {
        // The env var is process-global; assert against whatever it is set to rather than
        // mutating it, so this test is safe under the parallel test harness.
        let r = Router::heuristic_only();
        let plan = r.plan("what happened yesterday", None, "hash-256");
        if routing_enabled() {
            assert_eq!(plan.intent, Intent::Timeline);
            assert_eq!(plan.routed_by, "heuristic");
        } else {
            assert_eq!(plan.intent, Intent::Exploratory);
            assert_eq!(plan.routed_by, "baseline");
            assert_eq!(plan.weights, FusionWeights::BASELINE);
        }
    }

    #[test]
    fn the_intent_question_is_built_from_the_enum() {
        match intent_question() {
            Question::Choice { options, instructions } => {
                assert_eq!(options.len(), Intent::ALL.len());
                assert!(!instructions.is_empty());
                for (key, desc) in &options {
                    assert!(Intent::parse(key).is_some(), "option {key} must parse back");
                    assert!(desc.as_ref().is_some_and(|d| !d.is_empty()), "every option is described");
                }
            }
            other => panic!("intent routing must be a choice, not {}", other.type_tag()),
        }
    }

    #[test]
    fn training_samples_drops_unknown_classes() {
        let labels = vec![
            Label { query: "a".into(), intent: "decision".into(), ts_ms: 1, source: String::new() },
            Label { query: "b".into(), intent: "retired_class".into(), ts_ms: 2, source: String::new() },
        ];
        let s = training_samples(&labels, |_| vec![0.0; DIM]);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].1, Intent::Decision);
    }
}
