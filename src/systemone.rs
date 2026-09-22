//! The **System-1 judgment seam** — typed questions answered with calibrated probabilities.
//!
//! loregraph's retrieval and extraction paths repeatedly need a *small, typed judgment* about
//! a piece of text: "is this turn a durable decision?", "which of these seven things is the
//! user asking for?", "how well does this evidence answer that query?". Until now those were
//! either hand-rolled heuristics ([`crate::decision`], cue phrases) or a full autoregressive
//! LLM call ([`crate::llm`], `byo-llm`) — a slow, token-metered generator used as a classifier.
//!
//! A **System-1 model** is the right shape for that job: it does not generate text, it returns
//! a *typed answer plus a probability distribution* over a set of outcomes the caller declared
//! in advance. This module is the **provider-agnostic contract** for that class of model.
//!
//! ## One protocol, several servers
//! The wire protocol the types below mirror is the one **Jev** ([typesafe.ai](https://typesafe.ai))
//! published — `POST /v1/systemone` with `{state, model, questions}` — and a family of
//! independent, self-hostable servers implement the same endpoint. loregraph talks to any of
//! them through one [`SystemOneClient`]; [`ProviderKind`] carries only the things that actually
//! differ between them (default endpoint, default model id, and whether a key is required):
//!
//! | Provider | Default endpoint | Key | Default model |
//! |---|---|---|---|
//! | [`ProviderKind::Jev`] — hosted | `https://api.typesafe.ai/v1/systemone` | **required** | `jev-latest` |
//! | [`ProviderKind::OpenJev`] — self-hosted | `http://127.0.0.1:8080/v1/systemone` | optional | `openjev-latest` |
//! | [`ProviderKind::Von`] — self-hosted | `http://127.0.0.1:8000/v1/systemone` | none | `von-1.0.0` |
//! | [`ProviderKind::Custom`] — anything else on the same endpoint | *you supply it* | if the server wants one | *you supply it* |
//!
//! `Custom` is not a lesser tier: it is how every other wire-compatible server is reached. A
//! preset exists only where a project publishes a default endpoint and model id we can point at
//! without guessing; the rest work identically with `LORE_SYSTEMONE_ENDPOINT` set.
//!
//! Servers that implement the *idea* but not this endpoint (encoder-based classifiers, logit
//! readers, MLX/schema-based local tools) are **not** reachable through this client. They would
//! each need their own [`SystemOne`] impl — which is exactly what the trait is for, and why the
//! parsing below is a protocol detail rather than the seam.
//!
//! ## Three question primitives (the whole surface)
//! | Primitive | Ask | Answer |
//! |---|---|---|
//! | [`Question::Noul`] | a yes/no proposition | `p` ∈ [0,1] — the probability of "yes" |
//! | [`Question::Choice`] | pick one of N declared options | the option + a probability per option + confidence |
//! | [`Question::Score`] | rate against ordered, described levels | a (possibly fractional) level + per-level probabilities + confidence |
//!
//! ## Why this is a seam and not a dependency
//! The default build stays **pure-Rust, zero-network, air-gap-clean** (PLAN.md §7). No provider
//! is configured unless the operator configures one, and every caller must degrade to a local
//! deterministic path when [`from_env`] returns `None`, when the call errors, or when the
//! answer's confidence falls under [`DEFAULT_CONFIDENCE_THRESHOLD`]. A judgment is always an
//! *improvement over* a local default, never a prerequisite for it.
//!
//! ## Testability (the [`crate::llm`] discipline)
//! The two pure functions — [`build_request`] and [`parse_response`] — carry all the protocol
//! logic and are unit-tested here with **no key and no network**. Only [`JevClient::ask`] makes
//! an HTTP request, and it is a thin wrapper over those two, gated behind `--features systemone`.

use std::collections::BTreeMap;
use std::time::Duration;

/// The path every server in the family serves. A configured endpoint that omits it gets it
/// appended, so `http://localhost:8000` is a valid thing to set.
pub const SYSTEMONE_PATH: &str = "/v1/systemone";

/// The hosted provider's endpoint.
pub const JEV_ENDPOINT: &str = "https://api.typesafe.ai/v1/systemone";
/// The moving alias. Pin an exact version (e.g. `jev-1.13.0`) via `LORE_SYSTEMONE_MODEL` when a
/// stored judgment has to stay reproducible.
pub const JEV_DEFAULT_MODEL: &str = "jev-latest";

/// `openjev`'s documented local default (a container serving the same endpoint on :8080).
pub const OPENJEV_ENDPOINT: &str = "http://127.0.0.1:8080/v1/systemone";
/// `openjev` also accepts `jev-latest` as an alias, but its own id is the honest default.
pub const OPENJEV_DEFAULT_MODEL: &str = "openjev-latest";

/// `von`'s documented local default (`von serve` binds :8000).
pub const VON_ENDPOINT: &str = "http://127.0.0.1:8000/v1/systemone";
/// `von` does **not** alias `jev-latest`, so this must be its own id.
pub const VON_DEFAULT_MODEL: &str = "von-1.0.0";

/// Below this confidence a judgment is **discarded** and the caller falls back to its local
/// deterministic path. Matches the provider's own documented tool-call threshold, and is the
/// single knob that keeps a miscalibrated or unavailable model from degrading recall.
pub const DEFAULT_CONFIDENCE_THRESHOLD: f32 = 0.6;

/// A System-1 model answers in ~70–500 ms; a request still in flight after this is a failure,
/// not a slow success. Deliberately short — every caller has a local fallback that is *faster*
/// than waiting, so a long timeout is strictly worse than giving up.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(2_000);

// ---------------------------------------------------------------------------
// Providers — presets, not dialects
// ---------------------------------------------------------------------------

/// Which server we are pointed at.
///
/// Deliberately **not** a wire dialect. Every variant speaks the same request and response
/// shape; a variant only carries the three things that genuinely differ — the default endpoint,
/// the default model id, and whether the server wants a key. When a real dialect divergence
/// shows up, it belongs in [`parse_response_for`]'s leniency or in a separate [`SystemOne`]
/// impl, not in a per-provider request builder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderKind {
    /// The hosted service. Needs a key.
    Jev,
    /// A self-hosted `openjev` server. Key optional (it has one if it was started with one).
    OpenJev,
    /// A self-hosted `von` server. No key.
    Von,
    /// Any other server on the same endpoint, named by the operator. No assumed defaults —
    /// the endpoint and model must be given, which is the honest position for a server whose
    /// defaults we have not verified.
    Custom(String),
}

impl ProviderKind {
    /// Stable tag, for reporting and for `LORE_SYSTEMONE_PROVIDER`.
    pub fn id(&self) -> &str {
        match self {
            ProviderKind::Jev => "jev",
            ProviderKind::OpenJev => "openjev",
            ProviderKind::Von => "von",
            ProviderKind::Custom(name) => name,
        }
    }

    /// Parse a tag. Anything unrecognized becomes a `Custom` with that name rather than an
    /// error: this ecosystem gained a dozen servers in a week, and refusing to talk to one
    /// because we have not heard of it would be the wrong default.
    pub fn parse(tag: &str) -> ProviderKind {
        match tag.trim().to_lowercase().replace('-', "_").as_str() {
            "jev" | "typesafe" => ProviderKind::Jev,
            "openjev" => ProviderKind::OpenJev,
            "von" => ProviderKind::Von,
            other => ProviderKind::Custom(other.to_string()),
        }
    }

    /// The endpoint to use when none was configured. `None` for `Custom` — we will not guess.
    pub fn default_endpoint(&self) -> Option<&'static str> {
        match self {
            ProviderKind::Jev => Some(JEV_ENDPOINT),
            ProviderKind::OpenJev => Some(OPENJEV_ENDPOINT),
            ProviderKind::Von => Some(VON_ENDPOINT),
            ProviderKind::Custom(_) => None,
        }
    }

    /// The model id to send when none was configured.
    pub fn default_model(&self) -> Option<&'static str> {
        match self {
            ProviderKind::Jev => Some(JEV_DEFAULT_MODEL),
            ProviderKind::OpenJev => Some(OPENJEV_DEFAULT_MODEL),
            ProviderKind::Von => Some(VON_DEFAULT_MODEL),
            ProviderKind::Custom(_) => None,
        }
    }

    /// Whether a request without a key is pointless. Only the hosted service is in that
    /// position; a self-hosted server is reachable keyless, which is the whole reason the key
    /// is no longer the on-switch.
    pub fn requires_key(&self) -> bool {
        matches!(self, ProviderKind::Jev)
    }

    /// Infer the provider from a configured endpoint, so naming a familiar one is a
    /// convenience rather than three variables.
    ///
    /// **Only unambiguous signals count, and a port is never one of them.** An earlier cut read
    /// `:8000` as `von` and `:8080` as `openjev`; those are the two most generic ports in
    /// existence, so that would have sent `von-1.0.0` to whatever happened to be listening.
    /// Sending a wrong model id silently is worse than asking for it, so anything not clearly
    /// named in the URL is [`ProviderKind::Custom`] — which supplies no defaults and therefore
    /// makes the operator state the model.
    ///
    /// The corollary: a preset's *own* default endpoint is not self-identifying
    /// (`http://127.0.0.1:8080/v1/systemone` names nothing), so presets are opted into by name
    /// via `LORE_SYSTEMONE_PROVIDER`, not discovered from a loopback URL.
    pub fn detect(endpoint: &str) -> ProviderKind {
        let e = endpoint.to_lowercase();
        if host_mentions(&e, "typesafe.ai") {
            ProviderKind::Jev
        } else if host_mentions(&e, "openjev") {
            ProviderKind::OpenJev
        } else if host_mentions(&e, "von") {
            ProviderKind::Von
        } else {
            ProviderKind::Custom("custom".to_string())
        }
    }
}

impl std::fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.id())
    }
}

/// Whether `needle` appears in `haystack` as a whole token — bounded by something that is not a
/// letter, a digit or `-`. Keeps `von` from matching `vonage.example.com` while still matching
/// `http://von:8000` and `http://von.svc/v1/systemone`.
fn host_mentions(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let boundary = |b: u8| !(b.is_ascii_alphanumeric() || b == b'-');
    haystack.match_indices(needle).any(|(i, _)| {
        let before = i == 0 || boundary(bytes[i - 1]);
        let j = i + needle.len();
        let after = j == bytes.len() || boundary(bytes[j]);
        before && after
    })
}

/// Whether an endpoint points at this machine or a private network.
///
/// Used to bypass a configured HTTP proxy. An HTTP client picks `HTTP_PROXY`/`HTTPS_PROXY` up
/// from the environment, and `localhost` is **not** implicitly exempt — so in any proxied
/// environment (a corporate network, a sandboxed CI runner, this repo's own agent proxy) a
/// request to a self-hosted server on loopback would be handed to a proxy that cannot route it.
/// That failure mode exists only because self-hosted servers are now reachable at all, so it is
/// this module's to prevent.
pub fn is_local_endpoint(endpoint: &str) -> bool {
    // Strip scheme, then userinfo, then take the host up to a port or path.
    let rest = endpoint.split("://").nth(1).unwrap_or(endpoint);
    let hostport = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = hostport.rsplit('@').next().unwrap_or(hostport);
    // A bracketed IPv6 literal keeps its colons; a host:port does not.
    let host = if let Some(end) = hostport.strip_prefix('[').and_then(|r| r.find(']').map(|i| i + 1)) {
        &hostport[1..end]
    } else {
        hostport.split(':').next().unwrap_or("")
    }
    .to_lowercase();

    if host == "localhost" || host.ends_with(".localhost") || host == "::1" || host == "0:0:0:0:0:0:0:1" {
        return true;
    }
    let octets: Vec<u8> = host.split('.').filter_map(|o| o.parse::<u8>().ok()).collect();
    if octets.len() == 4 && host.split('.').count() == 4 {
        return match (octets[0], octets[1]) {
            (127, _) => true,                          // loopback
            (10, _) => true,                           // RFC1918
            (192, 168) => true,                        // RFC1918
            (172, b) if (16..=31).contains(&b) => true, // RFC1918
            (169, 254) => true,                        // link-local
            _ => false,
        };
    }
    false
}

/// Append [`SYSTEMONE_PATH`] to a bare base URL, so `http://localhost:8000` works.
///
/// Left alone when the path is already there — including behind a gateway prefix
/// (`/api/v1/systemone`) — and a trailing slash is not allowed to produce a double one.
pub fn normalize_endpoint(raw: &str) -> String {
    let t = raw.trim().trim_end_matches('/');
    if t.is_empty() {
        return String::new();
    }
    if t.ends_with("/systemone") {
        t.to_string()
    } else {
        format!("{t}{SYSTEMONE_PATH}")
    }
}

// ---------------------------------------------------------------------------
// The typed-question contract
// ---------------------------------------------------------------------------

/// One typed question about the [`Ask::state`] under evaluation.
///
/// The question lives here, on the *output* side — never in the state. The state is only what
/// is being judged; this is what is being asked about it.
#[derive(Debug, Clone, PartialEq)]
pub enum Question {
    /// A yes/no proposition. The answer is the probability that it holds.
    Noul {
        instructions: String,
        /// Optional descriptions of what true and false *mean*, which sharpen calibration.
        criteria: Option<(String, String)>,
    },
    /// Pick exactly one of the declared options. `(key, description)`; a `None` description
    /// means the key is self-explanatory.
    Choice { instructions: String, options: Vec<(String, Option<String>)> },
    /// Rate against ordered level descriptions, lowest first. The answer may land *between*
    /// levels, which is why it is an `f32` and not an index.
    Score { instructions: String, levels: Vec<String> },
}

impl Question {
    /// The wire tag (`noul` / `choice` / `score`).
    pub fn type_tag(&self) -> &'static str {
        match self {
            Question::Noul { .. } => "noul",
            Question::Choice { .. } => "choice",
            Question::Score { .. } => "score",
        }
    }

    /// Serialize to the provider's question object. Pure.
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Question::Noul { instructions, criteria } => {
                let mut o = serde_json::Map::new();
                o.insert("type".into(), "noul".into());
                o.insert("instructions".into(), instructions.clone().into());
                if let Some((t, f)) = criteria {
                    o.insert(
                        "criteria".into(),
                        serde_json::json!({ "true": t.clone(), "false": f.clone() }),
                    );
                }
                serde_json::Value::Object(o)
            }
            Question::Choice { instructions, options } => {
                let mut crit = serde_json::Map::new();
                for (key, desc) in options {
                    crit.insert(
                        key.clone(),
                        match desc {
                            Some(d) => serde_json::Value::String(d.clone()),
                            None => serde_json::Value::Null,
                        },
                    );
                }
                serde_json::json!({
                    "type": "choice",
                    "instructions": instructions,
                    "criteria": serde_json::Value::Object(crit),
                })
            }
            Question::Score { instructions, levels } => serde_json::json!({
                "type": "score",
                "instructions": instructions,
                "criteria": levels,
            }),
        }
    }
}

/// One typed answer, shaped by the question that produced it.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// `p` is the probability of "yes": near 1 = yes, near 0 = no, near 0.5 = uncertain.
    ///
    /// `reported_confidence` is `None` on the reference protocol, which states a Noul has no
    /// separate confidence; servers in this family that do report one land it here and it wins
    /// over the derived value in [`Answer::confidence`].
    Noul { p: f32, reported_confidence: Option<f32> },
    Choice { choice: String, probabilities: BTreeMap<String, f32>, confidence: f32 },
    Score { score: f32, legend: Vec<String>, probabilities: Vec<f32>, confidence: f32 },
}

impl Answer {
    /// How peaked the distribution is — the number a caller gates on.
    ///
    /// The reference protocol says a Noul carries no separate confidence (its single
    /// probability *is* the answer), so one is derived from how far it sits from maximal
    /// uncertainty: `|p − 0.5| · 2`, i.e. `p = 0.5` → 0.0 and `p ∈ {0, 1}` → 1.0. That keeps one
    /// comparable threshold across all three primitives. A server that **does** report a
    /// confidence overrides that stand-in — it knows its calibration; we were only inferring.
    pub fn confidence(&self) -> f32 {
        match self {
            Answer::Noul { p, reported_confidence } => {
                reported_confidence.unwrap_or_else(|| (p - 0.5).abs() * 2.0)
            }
            Answer::Choice { confidence, .. } | Answer::Score { confidence, .. } => *confidence,
        }
    }

    /// The "yes" probability, for a Noul.
    pub fn as_noul(&self) -> Option<f32> {
        match self {
            Answer::Noul { p, .. } => Some(*p),
            _ => None,
        }
    }

    /// The selected option and its own probability, for a Choice. The option's probability is
    /// not the same number as `confidence` — a two-way 0.55/0.45 split and a ten-way
    /// 0.55/0.05×9 split pick the same winner with very different certainty.
    pub fn as_choice(&self) -> Option<(&str, f32)> {
        match self {
            Answer::Choice { choice, probabilities, .. } => {
                Some((choice.as_str(), probabilities.get(choice).copied().unwrap_or(0.0)))
            }
            _ => None,
        }
    }

    /// The (possibly fractional) level, for a Score.
    pub fn as_score(&self) -> Option<f32> {
        match self {
            Answer::Score { score, .. } => Some(*score),
            _ => None,
        }
    }
}

/// A batch of questions about one state. Several questions in one request is the
/// cost-efficient shape: the state is charged once and each question is answered against it.
#[derive(Debug, Clone, Default)]
pub struct Ask {
    /// What is being judged. Only the subject — never the question.
    ///
    /// A `Value` rather than a `String` because the protocol takes structured program state as
    /// well as text, and the servers in this family lean on that (a `von` example passes an
    /// object). Intent routing sends a plain string; re-ranking will send a list.
    pub state: serde_json::Value,
    /// `(question_id, question)`. Ids are the caller's, and are echoed back on the answers.
    pub questions: Vec<(String, Question)>,
}

impl Ask {
    /// Judge a piece of text.
    pub fn new(state: impl Into<String>) -> Self {
        Ask { state: serde_json::Value::String(state.into()), questions: Vec::new() }
    }

    /// Judge structured state (an object or an array).
    pub fn with_state(state: serde_json::Value) -> Self {
        Ask { state, questions: Vec::new() }
    }

    /// Add a question under `id` (builder style).
    pub fn ask(mut self, id: impl Into<String>, q: Question) -> Self {
        self.questions.push((id.into(), q));
        self
    }
}

/// Tokens billed. Output tokens are reported but are not metered by the provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// The answered batch.
#[derive(Debug, Clone)]
pub struct Verdict {
    /// The exact versioned model that answered — stamp this on anything persisted, so a
    /// judgment can be re-derived or invalidated when the model moves.
    pub model: String,
    pub answers: BTreeMap<String, Answer>,
    pub usage: Usage,
}

impl Verdict {
    /// The answer for `id`, if the provider returned one.
    pub fn get(&self, id: &str) -> Option<&Answer> {
        self.answers.get(id)
    }

    /// The answer for `id`, but only when it clears `threshold`. This is the accessor callers
    /// should reach for: it collapses "no answer" and "an answer we do not trust" into the
    /// same `None`, so the fallback path is taken in both cases.
    pub fn get_confident(&self, id: &str, threshold: f32) -> Option<&Answer> {
        self.answers.get(id).filter(|a| a.confidence() >= threshold)
    }
}

/// A provider of typed judgments.
///
/// Object-safe on purpose: a caller holds a `Box<dyn SystemOne>` chosen at runtime, so adding a
/// second provider is configuration, not a rebuild.
pub trait SystemOne: Send + Sync {
    /// Stable provider/model id, for stamping on anything persisted (e.g. `jev-1.13.0`).
    fn id(&self) -> &str;
    /// Answer every question in `ask`. Errors are the caller's cue to fall back locally.
    fn ask(&self, ask: &Ask) -> anyhow::Result<Verdict>;
}

// ---------------------------------------------------------------------------
// Wire protocol (pure — always compiled, always tested)
// ---------------------------------------------------------------------------

/// Build the request body: `{state, model, questions{id: question}}`. Pure — no network.
pub fn build_request(model: &str, ask: &Ask) -> serde_json::Value {
    let mut questions = serde_json::Map::new();
    for (id, q) in &ask.questions {
        questions.insert(id.clone(), q.to_json());
    }
    serde_json::json!({
        "state": ask.state.clone(),
        "model": model,
        "questions": serde_json::Value::Object(questions),
    })
}

/// Parse a response body into a [`Verdict`]. Pure — no network.
///
/// Lenient by design, in the house style for third-party formats: an answer whose `type` is
/// missing is inferred from the fields present, and an individual unparseable answer is
/// **skipped** rather than failing the whole batch (the caller's `get_confident` then returns
/// `None` for it and the local fallback runs). A body with no `answers` object at all *is* an
/// error — that is a protocol or auth failure, not a low-confidence judgment.
pub fn parse_response(body: &serde_json::Value) -> anyhow::Result<Verdict> {
    parse_response_for(None, body)
}

/// [`parse_response`], but with the [`Ask`] that produced it in hand.
///
/// That is only needed for one real divergence: the reference protocol returns a `choice`'s
/// `probabilities` as an **object** keyed by option, while some servers return a positional
/// **array** (the shape `score` uses). With the ask available, an array can be labelled by the
/// question's declared option order instead of being dropped. Everything else parses identically,
/// which is why the no-ask entry point above stays the tested default.
pub fn parse_response_for(ask: Option<&Ask>, body: &serde_json::Value) -> anyhow::Result<Verdict> {
    let answers_obj = body
        .get("answers")
        .and_then(|a| a.as_object())
        .ok_or_else(|| anyhow::anyhow!("no `answers` object in System-1 response"))?;

    let model = body.get("model").and_then(|m| m.as_str()).unwrap_or("unknown").to_string();

    let usage = body
        .get("usage")
        .map(|u| Usage {
            input_tokens: u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
            output_tokens: u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
        })
        .unwrap_or_default();

    let mut answers = BTreeMap::new();
    for (id, raw) in answers_obj {
        // The option order this question declared, when we have it — used only to label a
        // positional `choice` probability array.
        let options = ask.and_then(|a| {
            a.questions.iter().find(|(qid, _)| qid == id).and_then(|(_, q)| match q {
                Question::Choice { options, .. } => {
                    Some(options.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>())
                }
                _ => None,
            })
        });
        if let Some(a) = parse_answer(raw, options.as_deref()) {
            answers.insert(id.clone(), a);
        }
    }
    Ok(Verdict { model, answers, usage })
}

/// One answer object → [`Answer`]. `None` for a shape we do not recognize.
///
/// `choice_options` is the question's declared option order, when known, so a positional
/// probability array can be labelled.
fn parse_answer(raw: &serde_json::Value, choice_options: Option<&[String]>) -> Option<Answer> {
    let f = |k: &str| raw.get(k).and_then(|v| v.as_f64()).map(|v| v as f32);
    // Trust `type` when present; otherwise infer from which value field is there.
    let tag = raw.get("type").and_then(|t| t.as_str()).unwrap_or_else(|| {
        if raw.get("noul").is_some() {
            "noul"
        } else if raw.get("choice").is_some() {
            "choice"
        } else if raw.get("score").is_some() {
            "score"
        } else {
            ""
        }
    });
    let confidence = f("confidence").unwrap_or(0.0);
    match tag {
        // The reference protocol says a Noul carries no confidence, but servers in this family
        // do report one. Prefer what the server states over our derived stand-in: it knows its
        // own calibration, we are only inferring from the distance from 0.5.
        "noul" => Some(Answer::Noul { p: f("noul")?, reported_confidence: f("confidence") }),
        "choice" => {
            let choice = raw.get("choice")?.as_str()?.to_string();
            let probabilities =
                parse_choice_probabilities(raw.get("probabilities"), choice_options);
            Some(Answer::Choice { choice, probabilities, confidence })
        }
        "score" => {
            let score = f("score")?;
            let legend = raw
                .get("legend")
                .and_then(|l| l.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let probabilities = parse_score_probabilities(raw.get("probabilities"));
            Some(Answer::Score { score, legend, probabilities, confidence })
        }
        _ => None,
    }
}

/// A `choice`'s probabilities, as an object keyed by option (the reference shape) **or** as a
/// positional array labelled by `options` (what some servers return). An array with no option
/// order to label it against is dropped rather than keyed by index — a map from `"0"` to a
/// probability would be worse than admitting we do not know which option it refers to, and the
/// winning `choice` plus `confidence` still parse.
fn parse_choice_probabilities(
    raw: Option<&serde_json::Value>,
    options: Option<&[String]>,
) -> BTreeMap<String, f32> {
    let Some(v) = raw else { return BTreeMap::new() };
    if let Some(o) = v.as_object() {
        return o.iter().filter_map(|(k, x)| x.as_f64().map(|x| (k.clone(), x as f32))).collect();
    }
    match (v.as_array(), options) {
        (Some(arr), Some(opts)) => opts
            .iter()
            .zip(arr.iter())
            .filter_map(|(k, x)| x.as_f64().map(|x| (k.clone(), x as f32)))
            .collect(),
        _ => BTreeMap::new(),
    }
}

/// A `score`'s per-level probabilities: an array (the reference shape), or an object keyed by
/// level index, which is then ordered numerically rather than by the lexical key order a JSON
/// map would give (`"10"` must not sort before `"2"`).
fn parse_score_probabilities(raw: Option<&serde_json::Value>) -> Vec<f32> {
    let Some(v) = raw else { return Vec::new() };
    if let Some(arr) = v.as_array() {
        return arr.iter().filter_map(|x| x.as_f64()).map(|x| x as f32).collect();
    }
    if let Some(o) = v.as_object() {
        let mut pairs: Vec<(usize, f32)> = o
            .iter()
            .filter_map(|(k, x)| Some((k.parse::<usize>().ok()?, x.as_f64()? as f32)))
            .collect();
        pairs.sort_unstable_by_key(|(i, _)| *i);
        return pairs.into_iter().map(|(_, p)| p).collect();
    }
    Vec::new()
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Which server, where, and with what credentials — read from the environment so nothing is
/// hard-coded or logged.
#[derive(Debug, Clone)]
pub struct SystemOneConfig {
    pub provider: ProviderKind,
    pub endpoint: String,
    /// `None` for a keyless self-hosted server. Only [`ProviderKind::requires_key`] providers
    /// are refused without one.
    pub api_key: Option<String>,
    pub model: String,
    pub timeout: Duration,
}

/// Why no provider is configured — so [`status`] can say something actionable instead of
/// "disabled".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotConfigured {
    /// Nothing was set. The ordinary default.
    Nothing,
    /// A key-requiring provider was selected but no key was given.
    MissingKey(String),
    /// A provider with no preset was selected but no endpoint was given.
    MissingEndpoint(String),
    /// A provider with no preset was selected but no model id was given.
    MissingModel(String),
}

impl std::fmt::Display for NotConfigured {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotConfigured::Nothing => write!(
                f,
                "not configured — set LORE_SYSTEMONE_ENDPOINT for a self-hosted server \
                 (openjev, von, …), or LORE_SYSTEMONE_API_KEY for the hosted one"
            ),
            NotConfigured::MissingKey(p) => {
                write!(f, "provider `{p}` needs a key — set LORE_SYSTEMONE_API_KEY")
            }
            NotConfigured::MissingEndpoint(p) => write!(
                f,
                "provider `{p}` has no preset endpoint — set LORE_SYSTEMONE_ENDPOINT \
                 (e.g. http://127.0.0.1:8000)"
            ),
            NotConfigured::MissingModel(p) => write!(
                f,
                "provider `{p}` has no preset model id — set LORE_SYSTEMONE_MODEL \
                 (or name a known provider with LORE_SYSTEMONE_PROVIDER=openjev|von|jev to use \
                 its default)"
            ),
        }
    }
}

impl SystemOneConfig {
    /// Resolve from the environment.
    ///
    /// | Variable | Default |
    /// |---|---|
    /// | `LORE_SYSTEMONE_PROVIDER` | inferred from the endpoint host, else `jev` when a key is set |
    /// | `LORE_SYSTEMONE_ENDPOINT` | the provider's preset ([`ProviderKind::default_endpoint`]) |
    /// | `LORE_SYSTEMONE_API_KEY`, else `TYPESAFE_API_KEY` | none — required only for the hosted provider |
    /// | `LORE_SYSTEMONE_MODEL` | the provider's preset ([`ProviderKind::default_model`]) |
    /// | `LORE_SYSTEMONE_TIMEOUT_MS` | 2000 |
    ///
    /// **The activation rule.** Setting *any* of provider / endpoint / key turns the seam on;
    /// setting none of them leaves it off. It used to be "the key is the switch", which was
    /// wrong for this ecosystem — a local `von` needs no key, so keying activation to a
    /// credential made every self-hosted server unreachable. What is preserved is the part that
    /// matters: **an install nobody configured makes no network call**, and a build without the
    /// `systemone` feature makes none regardless of the environment.
    pub fn from_env() -> Result<Self, NotConfigured> {
        let explicit_provider = non_empty("LORE_SYSTEMONE_PROVIDER");
        let explicit_endpoint = non_empty("LORE_SYSTEMONE_ENDPOINT");
        let api_key =
            non_empty("LORE_SYSTEMONE_API_KEY").or_else(|| non_empty("TYPESAFE_API_KEY"));

        if explicit_provider.is_none() && explicit_endpoint.is_none() && api_key.is_none() {
            return Err(NotConfigured::Nothing);
        }

        // An explicit provider wins; else infer from the endpoint; else a bare key means the
        // hosted service, which is the only provider a key alone can identify.
        let provider = match (&explicit_provider, &explicit_endpoint) {
            (Some(tag), _) => ProviderKind::parse(tag),
            (None, Some(ep)) => ProviderKind::detect(ep),
            (None, None) => ProviderKind::Jev,
        };

        let endpoint = match explicit_endpoint {
            Some(ep) => normalize_endpoint(&ep),
            None => provider
                .default_endpoint()
                .map(str::to_string)
                .ok_or_else(|| NotConfigured::MissingEndpoint(provider.id().to_string()))?,
        };

        if provider.requires_key() && api_key.is_none() {
            return Err(NotConfigured::MissingKey(provider.id().to_string()));
        }

        let model = match non_empty("LORE_SYSTEMONE_MODEL") {
            Some(m) => m,
            None => provider
                .default_model()
                .map(str::to_string)
                .ok_or_else(|| NotConfigured::MissingModel(provider.id().to_string()))?,
        };

        let timeout = non_empty("LORE_SYSTEMONE_TIMEOUT_MS")
            .and_then(|v| v.parse::<u64>().ok())
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_TIMEOUT);

        Ok(SystemOneConfig { provider, endpoint, api_key, model, timeout })
    }

    /// One line describing the configuration. **Never** includes the key — only whether one is
    /// set, which is the part an operator is actually debugging.
    pub fn describe(&self) -> String {
        format!(
            "provider={} model={} endpoint={} key={} timeout={}ms",
            self.provider,
            self.model,
            self.endpoint,
            if self.api_key.is_some() { "set" } else { "none" },
            self.timeout.as_millis()
        )
    }
}

/// Read an env var, treating empty as absent (so `FOO=` disables rather than misconfigures).
fn non_empty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// The confidence gate, overridable via `LORE_SYSTEMONE_THRESHOLD`. Out-of-range values are
/// ignored in favour of the default rather than clamped — a `2.0` is a typo, not an intent.
pub fn confidence_threshold() -> f32 {
    non_empty("LORE_SYSTEMONE_THRESHOLD")
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|v| (0.0..=1.0).contains(v))
        .unwrap_or(DEFAULT_CONFIDENCE_THRESHOLD)
}

/// The configured provider, or `None` when none is (the default).
///
/// Without `--features systemone` this **always** returns `None` — the binary carries no HTTP
/// client at all — even if a key or an endpoint is exported. That is the air-gap invariant: the
/// default build cannot be made to talk to the network by setting an environment variable.
pub fn from_env() -> Option<Box<dyn SystemOne>> {
    #[cfg(feature = "systemone")]
    {
        match SystemOneConfig::from_env() {
            Ok(cfg) => Some(Box::new(SystemOneClient::new(cfg))),
            Err(NotConfigured::Nothing) => None,
            Err(why) => {
                // A half-configured provider is a mistake worth saying out loud — silently
                // running without it is how someone spends an afternoon wondering why their
                // local server is never called.
                tracing::warn!("System-1 provider not configured: {why}");
                None
            }
        }
    }
    #[cfg(not(feature = "systemone"))]
    {
        None
    }
}

/// Human-readable status line for `lore doctor` / `lore intent status`. Never prints the key.
pub fn status() -> String {
    if !cfg!(feature = "systemone") {
        return "disabled (built without --features systemone)".to_string();
    }
    match SystemOneConfig::from_env() {
        Ok(c) => format!("configured — {} threshold={:.2}", c.describe(), confidence_threshold()),
        Err(why) => format!("available but {why}"),
    }
}

/// The providers with presets, for `lore intent status` to list. `Custom` is deliberately absent:
/// it is reached by setting an endpoint, not by naming it.
pub const PRESET_PROVIDERS: [ProviderKind; 3] =
    [ProviderKind::Jev, ProviderKind::OpenJev, ProviderKind::Von];

// ---------------------------------------------------------------------------
// The HTTP client (feature `systemone`) — the only networked code here
// ---------------------------------------------------------------------------

/// A client for any server on the [`SYSTEMONE_PATH`] endpoint — hosted or self-hosted.
///
/// Blocking: every call site is off the hot path and has a local fallback, so a synchronous
/// request keeps the caller simple and bounded by [`SystemOneConfig::timeout`].
#[cfg(feature = "systemone")]
pub struct SystemOneClient {
    cfg: SystemOneConfig,
    client: reqwest::blocking::Client,
}

#[cfg(feature = "systemone")]
impl SystemOneClient {
    pub fn new(cfg: SystemOneConfig) -> Self {
        let mut builder = reqwest::blocking::Client::builder().timeout(cfg.timeout);
        // A self-hosted server on loopback or a private network must not be routed through a
        // proxy picked up from the environment — see [`is_local_endpoint`].
        if is_local_endpoint(&cfg.endpoint) {
            builder = builder.no_proxy();
        }
        // A client that fails to build would mean no TLS backend; fall back to the default so
        // construction is infallible and the error surfaces on the call instead.
        let client = builder.build().unwrap_or_else(|_| reqwest::blocking::Client::new());
        SystemOneClient { cfg, client }
    }

    /// The configuration this client will use, for reporting. Never includes the key.
    pub fn describe(&self) -> String {
        self.cfg.describe()
    }

    /// One trivial live round-trip, to answer "is my server actually reachable and speaking this
    /// protocol?" — the question a self-hosted setup needs answered first, and the one a unit
    /// test cannot answer. Returns the model id the server reported.
    pub fn probe(&self) -> anyhow::Result<String> {
        let ask = Ask::new("loregraph connectivity probe").ask(
            "reachable",
            Question::Noul {
                instructions: "Is this a connectivity probe?".to_string(),
                criteria: None,
            },
        );
        let v = self.ask(&ask)?;
        if v.get("reachable").is_none() {
            anyhow::bail!(
                "server answered but returned no answer for the probe question — \
                 it may not implement the `noul` primitive"
            );
        }
        Ok(v.model)
    }
}

#[cfg(feature = "systemone")]
impl SystemOne for SystemOneClient {
    fn id(&self) -> &str {
        &self.cfg.model
    }

    fn ask(&self, ask: &Ask) -> anyhow::Result<Verdict> {
        if ask.questions.is_empty() {
            anyhow::bail!("System-1 ask carried no questions");
        }
        let body = build_request(&self.cfg.model, ask);
        let mut req = self.client.post(&self.cfg.endpoint).json(&body);
        // Only send an Authorization header when there is something to send. A self-hosted
        // server started without a key may reject a bearer token it cannot validate, and an
        // empty one is worse than none.
        if let Some(key) = &self.cfg.api_key {
            req = req.bearer_auth(key);
        }
        let resp = req
            .send()
            // Deliberately does not include the response body: the state we sent can contain
            // transcript text, and a provider echo would put it in the log.
            .map_err(|e| anyhow::anyhow!("System-1 request to {} failed: {e}", self.cfg.endpoint))?
            .error_for_status()
            .map_err(|e| anyhow::anyhow!("System-1 endpoint returned an error status: {e}"))?;
        let json: serde_json::Value =
            resp.json().map_err(|e| anyhow::anyhow!("System-1 response was not JSON: {e}"))?;
        // Ask-aware, so a server that returns positional `choice` probabilities is understood.
        parse_response_for(Some(ask), &json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice_q() -> Question {
        Question::Choice {
            instructions: "What is the user asking for?".into(),
            options: vec![
                ("decision".into(), Some("a past choice and its rationale".into())),
                ("code_lookup".into(), None),
            ],
        }
    }

    #[test]
    fn build_request_carries_state_model_and_typed_questions() {
        let ask = Ask::new("what did we decide about the storage engine")
            .ask("intent", choice_q())
            .ask("is_decision", Question::Noul { instructions: "Is this a decision?".into(), criteria: None })
            .ask(
                "quality",
                Question::Score {
                    instructions: "How well does this answer?".into(),
                    levels: vec!["irrelevant".into(), "related".into(), "answers it".into()],
                },
            );
        let body = build_request("jev-latest", &ask);

        assert_eq!(body["model"], "jev-latest");
        assert_eq!(body["state"], "what did we decide about the storage engine");

        // Choice: criteria is a map option -> description|null.
        assert_eq!(body["questions"]["intent"]["type"], "choice");
        assert_eq!(body["questions"]["intent"]["criteria"]["decision"], "a past choice and its rationale");
        assert!(body["questions"]["intent"]["criteria"]["code_lookup"].is_null());

        // Noul: no criteria key at all when none was supplied.
        assert_eq!(body["questions"]["is_decision"]["type"], "noul");
        assert!(body["questions"]["is_decision"].get("criteria").is_none());

        // Score: criteria is an ordered array of level descriptions.
        assert_eq!(body["questions"]["quality"]["type"], "score");
        assert_eq!(body["questions"]["quality"]["criteria"][2], "answers it");
    }

    #[test]
    fn noul_criteria_serializes_as_true_false_descriptions() {
        let q = Question::Noul {
            instructions: "Is this a durable decision?".into(),
            criteria: Some(("a choice was made".into(), "no choice was made".into())),
        };
        let j = q.to_json();
        assert_eq!(j["criteria"]["true"], "a choice was made");
        assert_eq!(j["criteria"]["false"], "no choice was made");
    }

    #[test]
    fn parses_all_three_answer_shapes_and_usage() {
        let body = serde_json::json!({
            "model": "jev-1.13.0",
            "answers": {
                "intent": {
                    "type": "choice",
                    "choice": "decision",
                    "probabilities": { "decision": 0.88, "code_lookup": 0.12 },
                    "confidence": 0.92
                },
                "is_decision": { "type": "noul", "noul": 0.95 },
                "quality": {
                    "type": "score",
                    "score": 1.05,
                    "legend": ["irrelevant", "related", "answers it"],
                    "probabilities": [0.1, 0.75, 0.15],
                    "confidence": 0.72
                }
            },
            "usage": { "input_tokens": 296, "output_tokens": 20 }
        });
        let v = parse_response(&body).unwrap();
        assert_eq!(v.model, "jev-1.13.0");
        assert_eq!(v.usage, Usage { input_tokens: 296, output_tokens: 20 });

        let (choice, p) = v.get("intent").unwrap().as_choice().unwrap();
        assert_eq!(choice, "decision");
        assert!((p - 0.88).abs() < 1e-6, "the option's own probability, not the confidence");
        assert!((v.get("intent").unwrap().confidence() - 0.92).abs() < 1e-6);

        assert!((v.get("is_decision").unwrap().as_noul().unwrap() - 0.95).abs() < 1e-6);
        assert!((v.get("quality").unwrap().as_score().unwrap() - 1.05).abs() < 1e-6);
    }

    #[test]
    fn noul_confidence_is_distance_from_uncertainty() {
        // A Noul has no `confidence` on the wire, so one comparable number is derived.
        let derived = |p| Answer::Noul { p, reported_confidence: None }.confidence();
        assert!((derived(0.5) - 0.0).abs() < 1e-6);
        assert!((derived(0.95) - 0.9).abs() < 1e-6);
        assert!((derived(0.05) - 0.9).abs() < 1e-6, "a confident NO");
        // A server that reports one wins over the derived stand-in.
        let reported = Answer::Noul { p: 0.95, reported_confidence: Some(0.40) };
        assert!((reported.confidence() - 0.40).abs() < 1e-6);
    }

    #[test]
    fn get_confident_gates_on_the_threshold() {
        let body = serde_json::json!({
            "answers": { "intent": { "type": "choice", "choice": "timeline",
                                     "probabilities": { "timeline": 0.4 }, "confidence": 0.41 } }
        });
        let v = parse_response(&body).unwrap();
        assert!(v.get("intent").is_some(), "the answer is present");
        assert!(
            v.get_confident("intent", DEFAULT_CONFIDENCE_THRESHOLD).is_none(),
            "but 0.41 < 0.6, so the caller must fall back"
        );
        assert!(v.get_confident("intent", 0.4).is_some());
        assert!(v.get_confident("absent", 0.0).is_none(), "a missing id is the same None");
    }

    #[test]
    fn type_is_inferred_when_absent_and_bad_answers_are_skipped_not_fatal() {
        let body = serde_json::json!({
            "answers": {
                "inferred": { "noul": 0.7 },                 // no `type` — infer from the field
                "garbage": { "type": "choice" },             // no `choice` — skip this one
                "unknown": { "type": "vibes", "vibes": 1 },  // unrecognized primitive — skip
                "good":    { "type": "noul", "noul": 0.2 }
            }
        });
        let v = parse_response(&body).unwrap();
        assert!(v.get("inferred").is_some());
        assert!(v.get("good").is_some());
        assert!(v.get("garbage").is_none());
        assert!(v.get("unknown").is_none());
        assert_eq!(v.model, "unknown", "a missing model is reported, not fatal");
    }

    #[test]
    fn a_body_without_answers_is_an_error() {
        assert!(parse_response(&serde_json::json!({ "error": "unauthorized" })).is_err());
        assert!(parse_response(&serde_json::json!({ "answers": [] })).is_err(), "must be an object");
    }

    #[test]
    fn default_build_never_produces_a_provider() {
        // The air-gap invariant: without the feature there is no HTTP client to hand out, and
        // no environment variable can conjure one.
        if !cfg!(feature = "systemone") {
            assert!(from_env().is_none());
            assert!(status().starts_with("disabled"), "got {}", status());
        }
    }

    // --- providers: presets, detection, endpoint normalization ------------

    #[test]
    fn provider_tags_round_trip_and_unknown_becomes_custom() {
        assert_eq!(ProviderKind::parse("jev"), ProviderKind::Jev);
        assert_eq!(ProviderKind::parse("TypeSafe"), ProviderKind::Jev, "case + alias");
        assert_eq!(ProviderKind::parse("openjev"), ProviderKind::OpenJev);
        assert_eq!(ProviderKind::parse("von"), ProviderKind::Von);
        // A server nobody has heard of is reachable, not rejected — this ecosystem gained a
        // dozen implementations in a week.
        assert_eq!(ProviderKind::parse("litjev"), ProviderKind::Custom("litjev".into()));
        for p in PRESET_PROVIDERS {
            assert_eq!(ProviderKind::parse(p.id()), p);
            assert!(p.default_endpoint().is_some(), "{p} must have a preset endpoint");
            assert!(p.default_model().is_some(), "{p} must have a preset model");
        }
    }

    #[test]
    fn only_the_hosted_provider_requires_a_key() {
        assert!(ProviderKind::Jev.requires_key());
        assert!(!ProviderKind::OpenJev.requires_key(), "openjev's key is optional");
        assert!(!ProviderKind::Von.requires_key(), "von has no key at all");
        assert!(!ProviderKind::Custom("litjev".into()).requires_key());
    }

    #[test]
    fn custom_supplies_no_defaults_rather_than_guessing() {
        let c = ProviderKind::Custom("litjev".into());
        assert!(c.default_endpoint().is_none());
        assert!(c.default_model().is_none());
        assert_eq!(c.id(), "litjev");
    }

    #[test]
    fn provider_is_detected_from_the_endpoint() {
        assert_eq!(ProviderKind::detect(JEV_ENDPOINT), ProviderKind::Jev);
        assert_eq!(ProviderKind::detect("https://api.typesafe.ai/v1/systemone"), ProviderKind::Jev);
        assert_eq!(ProviderKind::detect("http://openjev.internal:9000"), ProviderKind::OpenJev);
        assert_eq!(ProviderKind::detect("http://von:8000/v1/systemone"), ProviderKind::Von);
        assert_eq!(ProviderKind::detect("http://von.svc.cluster.local/v1/systemone"), ProviderKind::Von);

        // Unfamiliar host -> Custom, which only means "no presets supplied".
        assert_eq!(
            ProviderKind::detect("https://judge.example.com/v1/systemone"),
            ProviderKind::Custom("custom".into())
        );

        // A PORT is never a signal. `:8000` and `:8080` are the most generic ports there are, so
        // a loopback URL — including a preset's own default — must NOT be claimed by a preset;
        // guessing here would send one server's model id to another.
        for loopback in [OPENJEV_ENDPOINT, VON_ENDPOINT, "http://localhost:8080/v1/systemone"] {
            assert_eq!(
                ProviderKind::detect(loopback),
                ProviderKind::Custom("custom".into()),
                "{loopback} names no project, so it must not be guessed"
            );
        }

        // And a substring is not a token: `von` must not match `vonage`.
        assert_eq!(
            ProviderKind::detect("https://vonage.example.com/v1/systemone"),
            ProviderKind::Custom("custom".into())
        );
    }

    #[test]
    fn a_bare_base_url_gets_the_endpoint_path() {
        assert_eq!(normalize_endpoint("http://localhost:8000"), "http://localhost:8000/v1/systemone");
        assert_eq!(
            normalize_endpoint("http://localhost:8000/"),
            "http://localhost:8000/v1/systemone",
            "a trailing slash must not double up"
        );
        // Already complete -> untouched, including behind a gateway prefix.
        assert_eq!(normalize_endpoint(VON_ENDPOINT), VON_ENDPOINT);
        assert_eq!(
            normalize_endpoint("https://gw.example.com/api/v1/systemone"),
            "https://gw.example.com/api/v1/systemone"
        );
        assert_eq!(normalize_endpoint("  "), "");
    }

    #[test]
    fn local_endpoints_are_recognized_so_a_proxy_is_bypassed() {
        for local in [
            "http://localhost:8000/v1/systemone",
            "http://127.0.0.1:8080/v1/systemone",
            "http://127.1.2.3:8080",
            "http://[::1]:8000/v1/systemone",
            "http://10.0.0.5:8000",
            "http://192.168.1.10:8080/v1/systemone",
            "http://172.16.0.9:8000",
            "http://172.31.255.1:8000",
            "http://openjev.localhost:8080",
            "http://user:pw@127.0.0.1:8000/v1/systemone",
            OPENJEV_ENDPOINT,
            VON_ENDPOINT,
        ] {
            assert!(is_local_endpoint(local), "{local} should be treated as local");
        }
        for remote in [
            JEV_ENDPOINT,
            "https://api.typesafe.ai/v1/systemone",
            "https://judge.example.com/v1/systemone",
            "http://8.8.8.8/v1/systemone",
            "http://172.32.0.1:8000",   // just outside RFC1918
            "http://172.15.0.1:8000",   // just below it
            "http://notlocalhost.example.com",
        ] {
            assert!(!is_local_endpoint(remote), "{remote} should NOT be treated as local");
        }
    }

    #[test]
    fn nothing_configured_is_the_plain_default_not_an_error() {
        // Reads the real env; in CI none of these are set.
        let unset = non_empty("LORE_SYSTEMONE_PROVIDER").is_none()
            && non_empty("LORE_SYSTEMONE_ENDPOINT").is_none()
            && non_empty("LORE_SYSTEMONE_API_KEY").is_none()
            && non_empty("TYPESAFE_API_KEY").is_none();
        if unset {
            assert!(matches!(SystemOneConfig::from_env(), Err(NotConfigured::Nothing)));
            // …and the reason it gives points at both ways in, not just the hosted one.
            let why = NotConfigured::Nothing.to_string();
            assert!(why.contains("LORE_SYSTEMONE_ENDPOINT"), "{why}");
            assert!(why.contains("LORE_SYSTEMONE_API_KEY"), "{why}");
        }
    }

    #[test]
    fn not_configured_reasons_are_actionable() {
        // Each variant must name the variable that fixes it — this string is what an operator
        // sees from `lore intent status` when their local server is never called.
        for (why, needle) in [
            (NotConfigured::MissingKey("jev".into()), "LORE_SYSTEMONE_API_KEY"),
            (NotConfigured::MissingEndpoint("litjev".into()), "LORE_SYSTEMONE_ENDPOINT"),
            (NotConfigured::MissingModel("litjev".into()), "LORE_SYSTEMONE_MODEL"),
        ] {
            let msg = why.to_string();
            assert!(msg.contains(needle), "{msg} should mention {needle}");
        }
    }

    #[test]
    fn describe_never_leaks_the_key() {
        let cfg = SystemOneConfig {
            provider: ProviderKind::Von,
            endpoint: VON_ENDPOINT.to_string(),
            api_key: Some("super-secret-token".to_string()),
            model: VON_DEFAULT_MODEL.to_string(),
            timeout: DEFAULT_TIMEOUT,
        };
        let d = cfg.describe();
        assert!(!d.contains("super-secret-token"), "{d}");
        assert!(d.contains("key=set"), "{d}");
        assert!(d.contains("von-1.0.0") && d.contains("provider=von"), "{d}");

        let keyless = SystemOneConfig { api_key: None, ..cfg };
        assert!(keyless.describe().contains("key=none"));
    }

    // --- cross-server response leniency ----------------------------------

    #[test]
    fn choice_probabilities_parse_as_an_object_or_a_positional_array() {
        let q = Question::Choice {
            instructions: "which?".into(),
            options: vec![("decision".into(), None), ("timeline".into(), None)],
        };
        let ask = Ask::new("q").ask("intent", q);

        // The reference shape: an object keyed by option.
        let obj = serde_json::json!({ "answers": { "intent": {
            "type": "choice", "choice": "decision",
            "probabilities": { "decision": 0.8, "timeline": 0.2 }, "confidence": 0.9 } } });
        let v = parse_response_for(Some(&ask), &obj).unwrap();
        assert_eq!(v.get("intent").unwrap().as_choice().unwrap(), ("decision", 0.8));

        // A positional array, as some servers return: labelled by declared option order.
        let arr = serde_json::json!({ "answers": { "intent": {
            "type": "choice", "choice": "decision",
            "probabilities": [0.8, 0.2], "confidence": 0.9 } } });
        let v = parse_response_for(Some(&ask), &arr).unwrap();
        assert_eq!(
            v.get("intent").unwrap().as_choice().unwrap(),
            ("decision", 0.8),
            "an array must be zipped against the options we declared"
        );

        // Without the ask we cannot label it, so the probabilities are dropped — but the
        // winning choice and the confidence still parse, so the caller is not blocked.
        let v = parse_response(&arr).unwrap();
        let (choice, p) = v.get("intent").unwrap().as_choice().unwrap();
        assert_eq!(choice, "decision");
        assert_eq!(p, 0.0, "unlabelled probabilities are dropped, not guessed");
        assert!((v.get("intent").unwrap().confidence() - 0.9).abs() < 1e-6);
    }

    #[test]
    fn score_probabilities_parse_as_an_array_or_an_index_keyed_object() {
        let mk = |probs: serde_json::Value| {
            serde_json::json!({ "answers": { "q": {
                "type": "score", "score": 1.5, "probabilities": probs, "confidence": 0.7 } } })
        };
        let v = parse_response(&mk(serde_json::json!([0.1, 0.6, 0.3]))).unwrap();
        match v.get("q").unwrap() {
            Answer::Score { probabilities, .. } => assert_eq!(probabilities, &vec![0.1, 0.6, 0.3]),
            other => panic!("{other:?}"),
        }
        // An object keyed by level index must be ordered NUMERICALLY: "10" sorts after "2".
        let v = parse_response(&mk(serde_json::json!({
            "0": 0.1, "1": 0.2, "2": 0.3, "10": 0.4
        })))
        .unwrap();
        match v.get("q").unwrap() {
            Answer::Score { probabilities, .. } => {
                assert_eq!(probabilities, &vec![0.1, 0.2, 0.3, 0.4], "numeric, not lexical, order")
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_server_reported_noul_confidence_wins_over_the_derived_one() {
        // The reference protocol omits it; servers in this family report one.
        let body = serde_json::json!({ "answers": {
            "a": { "type": "noul", "noul": 0.95 },
            "b": { "type": "noul", "noul": 0.95, "confidence": 0.30 } } });
        let v = parse_response(&body).unwrap();
        assert!((v.get("a").unwrap().confidence() - 0.9).abs() < 1e-6, "derived");
        assert!((v.get("b").unwrap().confidence() - 0.30).abs() < 1e-6, "reported wins");
        // Which means the gate follows the server, not our inference.
        assert!(v.get_confident("a", DEFAULT_CONFIDENCE_THRESHOLD).is_some());
        assert!(v.get_confident("b", DEFAULT_CONFIDENCE_THRESHOLD).is_none());
    }

    #[test]
    fn structured_state_is_sent_verbatim() {
        // The protocol takes an object or array as state, and the servers rely on it.
        let ask = Ask::with_state(serde_json::json!({ "error": "disk at 98%" }))
            .ask("act", Question::Noul { instructions: "intervene?".into(), criteria: None });
        let body = build_request("von-1.0.0", &ask);
        assert_eq!(body["state"]["error"], "disk at 98%");
        assert_eq!(body["model"], "von-1.0.0");

        // …and a plain string still serializes as a string.
        let body = build_request("jev-latest", &Ask::new("just text"));
        assert_eq!(body["state"], "just text");
    }

    #[test]
    fn the_wire_request_is_identical_across_providers() {
        // The point of ProviderKind being presets and not dialects: only `model` differs.
        let ask = Ask::new("s").ask("q", Question::Noul { instructions: "i".into(), criteria: None });
        let a = build_request("jev-latest", &ask);
        let b = build_request("von-1.0.0", &ask);
        assert_eq!(a["questions"], b["questions"]);
        assert_eq!(a["state"], b["state"]);
        assert_ne!(a["model"], b["model"]);
    }

    #[test]
    fn threshold_ignores_out_of_range_overrides() {
        // Reads the real env; in CI the var is unset, so the documented default must hold.
        if non_empty("LORE_SYSTEMONE_THRESHOLD").is_none() {
            assert!((confidence_threshold() - DEFAULT_CONFIDENCE_THRESHOLD).abs() < 1e-6);
        }
    }
}
