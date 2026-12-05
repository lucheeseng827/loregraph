//! Rule-based decision extraction (the PoC default extractor).
//!
//! Decisions are the value nodes (PLAN.md §2). The PoC extracts them with a deterministic
//! cue-phrase heuristic — zero-COGS, air-gap, and honest about being approximate
//! (`confidence ≈ 0.5`, extractor `deterministic-v1`). The BYO-key LLM extractor
//! (`byo-llm-v1`) is a Beta swap behind the same seam; the wedge does not depend on it.

use crate::model::{MessageKind, Turn};

/// Phrases that state a choice on their own. Lowercased match.
///
/// Deliberately not here: "instead of", "rather than", "rejected", "trade-off". They appear in
/// explanations far more often than in decisions — on a real 1,762-turn session six of the eight
/// candidates they produced were explanations ("the reader takes a path instead of a name so…")
/// — so they count only beside a commitment ([`COMMITMENTS`] + [`CHOICES`]). "instead of" still
/// names what a decision supersedes ([`SUPERSEDE_CUES`]).
const CUES: &[&str] = &[
    "we'll use",
    "let's use",
    "i'll use",
    "we will use",
    "we're using",
    "we should use",
    "decided to",
    "decided on",
    "we decided",
    "decision:",
    "go with",
    "going with", // "keep going with year 2" is stripped of "keep going" before matching
    "switch to",
    "switching to",
    "opted for",
    "opted to",
    "settled on",
    "we chose",
    "i chose",
    "the plan is",
];

/// Someone committing to a course of action. A decision when it is about a choice ([`CHOICES`]).
const COMMITMENTS: &[&str] = &[
    "i'll ", "we'll ", "let's ", "i will ", "we will ", "i'm going to", "we're going to",
    "i'm keeping", "we're keeping", "we keep ", "i keep ",
];

/// What makes a commitment a choice between alternatives rather than a step ("I'll run the tests").
const CHOICES: &[&str] = &[
    "instead of", "rather than", "by default", "the default", "as default", "keep it",
    "keeping it", "drop it", "drop the ", "stay with", "stick with", "leave it", "not use",
    "won't use", "no longer",
];

/// The verbs that make "…, so I'll <verb>" a choice rather than the next step of the work. An
/// allow-list: a deny-list of process verbs let every verb it did not name through ("so I'll add a
/// test", "so I'll push it").
const CHOICE_VERBS: &[&str] = &[
    "use", "keep", "leave", "drop", "switch", "revert", "gate", "ungate", "show", "wrap", "stick",
    "stay", "replace", "pick", "choose", "go", "prefer", "accept", "skip", "default",
];

/// At most this many decisions from one turn: a long reply can settle several things, but a turn
/// that "decides" ten is a list being described, not ten decisions being made.
const MAX_PER_TURN: usize = 3;

/// A candidate decision lifted from a turn.
#[derive(Clone)]
pub struct Candidate {
    pub turn_index: usize,
    pub text: String,
    pub confidence: f32,
    /// Why it was chosen (empty for the deterministic extractor; filled by `byo-llm`).
    pub rationale: String,
    /// Alternatives turned down (empty for deterministic; filled by `byo-llm`).
    pub rejected: Vec<String>,
    /// Which extractor produced this, stamped into provenance: `deterministic-v1` | `byo-llm-v1`.
    pub extractor: &'static str,
}

/// Markers Claude Code (and friends) wrap around non-memory chatter: slash-command
/// invocations, local-command output, and interrupt notices. A turn carrying one of these
/// is UI/control noise, not a memory — it must not become a `Turn` node or a decision
/// candidate (else recall surfaces `<command-name>/clear` as a "memory"). T1, PLAN.md §5.3.
const NOISE_MARKERS: &[&str] = &[
    "<command-name>",
    "<command-message>",
    "<command-args>",
    "<local-command-stdout>",
    "<local-command-stderr>",
    // The wrapped form of the caveat banner. `starts_with("Caveat:")` below only catches the bare
    // one; wrapped, it used to pass as the session's first real user turn and become its title.
    "<local-command-caveat>",
    "[Request interrupted",
];

/// True when a turn carries no recallable value (empty, a slash-command/control wrapper, or
/// a system caveat). Shared by the Turn-node and decision passes so both skip it identically.
pub fn is_low_value_turn(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return true;
    }
    if NOISE_MARKERS.iter().any(|m| t.contains(m)) {
        return true;
    }
    // The standing "Caveat: …" banner Claude Code prepends to some user turns.
    t.starts_with("Caveat:")
}

/// Minimum word count for a distilled decision — drops a bare cue match ("Rejected.",
/// "go with it") that carries the cue but no substance. A real decision names what was
/// chosen, so it clears this easily.
const MIN_DECISION_WORDS: usize = 5;

/// Scan a session's turns for decision-shaped sentences. Only considers `User`/`Assistant`
/// turns (matching the store layer), skips control/command-noise, and drops bare cue matches
/// with no substance (T1, PLAN.md §5.3).
pub fn extract(turns: &[Turn]) -> Vec<Candidate> {
    let mut out = Vec::new();
    for t in turns {
        if !matches!(t.kind, MessageKind::User | MessageKind::Assistant)
            || is_low_value_turn(&t.text)
        {
            continue;
        }
        let mut taken = 0;
        for sentence in prose_sentences(&t.text) {
            if taken == MAX_PER_TURN {
                break;
            }
            if !is_decision(&sentence) {
                continue;
            }
            if sentence.split_whitespace().count() < MIN_DECISION_WORDS {
                continue; // bare cue, no decision content — not worth a node
            }
            taken += 1;
            out.push(Candidate {
                turn_index: t.index,
                text: sentence.chars().take(280).collect(),
                confidence: 0.5,
                rationale: String::new(),
                rejected: Vec::new(),
                extractor: "deterministic-v1",
            });
        }
    }
    out
}

/// A sentence that states a choice: a [`CUES`] phrase, or a commitment about a choice.
fn is_decision(sentence: &str) -> bool {
    // ASCII-only case fold: the cue phrases are ASCII, and it never changes byte lengths.
    let l = unquoted(sentence)
        .to_ascii_lowercase()
        .replace(['\u{2019}', '\u{2018}'], "'")
        // "keep going" is momentum, not a choice to keep anything.
        .replace("keep going", "");
    if l.trim_end().ends_with('?') {
        return false; // a question asks for a decision; it does not make one
    }
    // "we use X" states the standing choice — at the start of a sentence or after a dash ("No —
    // we use redb instead of sled"), not inside a clause ("the library we use is…").
    let we_use = l.starts_with("we use ") || l.contains("— we use ") || l.contains("- we use ");
    // A reason, then a commitment: ", so I'll ungate it", ", so we'll keep the committed one".
    // Only when the verb chooses: "so I'll keep the committed one", not "so I'll add a test".
    let reasoned = [", so i'll ", ", so we'll "].iter().any(|m| {
        l.split(m).skip(1).any(|rest| {
            let verb = rest.split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("");
            CHOICE_VERBS.contains(&verb)
        })
    });
    we_use
        || reasoned
        || CUES.iter().any(|c| l.contains(c))
        || (COMMITMENTS.iter().any(|c| l.contains(c)) && CHOICES.iter().any(|c| l.contains(c)))
}

/// `s` without its quoted and backticked spans: a cue inside quotes is someone's words or a name
/// being discussed ("that test uses \"going with Cytoscape\""), not a choice being made here.
fn unquoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut close: Option<char> = None;
    for c in s.chars() {
        match close {
            Some(end) if c == end => close = None,
            Some(_) => {}
            None => match c {
                '"' => close = Some('"'),
                '`' => close = Some('`'),
                '\u{201C}' => close = Some('\u{201D}'),
                _ => out.push(c),
            },
        }
    }
    out
}

/// The prose sentences of a turn, in order. Lines that are not prose — fenced or indented code, a
/// table row, a quote — are skipped whole: a markdown table row was the only "decision" a real
/// 1,239-turn store yielded. A line is split at `.`, `!` or `?` followed by a space, so a version
/// ("0.4") or a file name ("main.rs") never ends a sentence.
fn prose_sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence
            || line.starts_with("    ")
            || line.starts_with('\t')
            || trimmed.starts_with('|')
            || trimmed.starts_with('>')
            || trimmed.starts_with('#')
            || trimmed.matches('|').count() >= 2
        {
            continue;
        }
        // A list marker is not part of the sentence.
        let body = trimmed
            .trim_start_matches(['-', '*', '+'])
            .trim_start();
        let mut start = 0;
        let bytes = body.as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            let ends = matches!(b, b'.' | b'!' | b'?')
                && bytes.get(i + 1).is_none_or(|n| *n == b' ');
            if ends {
                push_sentence(&mut out, &body[start..=i]);
                start = i + 1;
            }
        }
        push_sentence(&mut out, &body[start..]);
    }
    out
}

fn push_sentence(out: &mut Vec<String>, s: &str) {
    let s = s.trim();
    if !s.is_empty() {
        out.push(s.to_string());
    }
}

/// Cues that EXPLICITLY name a superseded prior choice. The text immediately after one of
/// these is the replaced subject (e.g. "switch to redb **instead of sled**").
const SUPERSEDE_CUES: &[&str] = &[
    "instead of ",
    "rather than ",
    "in place of ",
    "switch from ",
    "switching from ",
    "migrate off ",
    "moving off ",
    "replacing ",
    "supersedes ",
    "deprecates ",
];

/// Tokens skipped when reading the replaced subject (so "instead of the sled store" → "sled").
const SUBJECT_STOP: &[&str] = &["the", "a", "an", "our", "its", "this", "that", "using", "use", "old"];

/// If a decision **explicitly** names what it replaces (`… instead of <X> …`), return the first
/// significant token of `<X>` (the prior choice, e.g. `"sled"`), lowercased. Returns `None`
/// otherwise. High-precision by design: supersession is only ever asserted from an explicit
/// cue, never inferred from topic similarity — a false positive would *hide* a still-valid
/// decision in recall (R4, PLAN.md §5.3).
pub fn superseded_subject(text_lower: &str) -> Option<String> {
    for cue in SUPERSEDE_CUES {
        if let Some(pos) = text_lower.find(cue) {
            let after = &text_lower[pos + cue.len()..];
            for tok in after.split(|c: char| !c.is_alphanumeric()) {
                if tok.len() > 2 && !SUBJECT_STOP.contains(&tok) {
                    return Some(tok.to_string());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{MessageKind, Turn};

    #[test]
    fn the_wrapped_caveat_banner_is_harness_noise_not_a_title() {
        // Dogfood, 2026-12-05: a session whose first user record was this block was titled with
        // it, because only the bare `Caveat:` form was recognised.
        let wrapped = "<local-command-caveat>Caveat: The messages below were generated by the user \
                       while running local commands. DO NOT respond.</local-command-caveat>";
        assert!(is_low_value_turn(wrapped));
        assert!(is_low_value_turn("Caveat: The messages below were generated by the user"));
        assert!(!is_low_value_turn("what should the retry policy be?"));
    }

    fn turn(i: usize, k: MessageKind, text: &str) -> Turn {
        Turn {
            index: i,
            kind: k,
            text: text.to_string(),
            ts_ms: None,
            touched_files: vec![],
            model: None,
            raw: serde_json::Value::Null,
        }
    }

    fn texts(t: &str) -> Vec<String> {
        extract(&[turn(0, MessageKind::Assistant, t)]).into_iter().map(|c| c.text).collect()
    }

    #[test]
    fn a_table_row_a_code_block_or_a_quote_is_not_a_decision() {
        // Dogfood, 2026-12-05: the only decision in 1,239 turns was a markdown table row.
        let t = "| Option | Notes |\n|---|---|\n| redb | we'll use redb for the durable store |\n\
                 ```\nlet's use this snippet for the durable store\n```\n\
                 > we decided to go with sled for the store last year";
        assert!(texts(t).is_empty(), "{:?}", texts(t));
    }

    #[test]
    fn an_explanation_with_instead_of_is_not_a_decision() {
        let t = "The reader takes a path instead of a proc name so all three outcomes are exercised.";
        assert!(texts(t).is_empty(), "{:?}", texts(t));
        assert_eq!(texts("We'll hand-roll a Canvas2D renderer instead of Cytoscape, to avoid the bundle.").len(), 1);
        assert_eq!(texts("No — we use redb instead of sled, because sled is unmaintained.").len(), 1);
        assert!(texts("The age library we use is marked experimental by its maintainers.").is_empty());
    }

    #[test]
    fn a_reason_then_a_commitment_is_a_decision_but_a_next_step_is_not() {
        assert_eq!(
            texts("The regenerated lock moves 29 packages, so I'll keep the committed one.").len(),
            1
        );
        assert!(texts("The build is red on main, so I'll check the logs first.").is_empty());
        assert!(texts("This clone is shallow, so I'll clone a deeper one to measure.").is_empty());
        assert!(texts("If you want to keep going, I'll start from fresh main.").is_empty());
        // From review: a next step is not a choice, whatever its verb.
        for step in [
            "The suite has a gap there, so I'll add a test for it.",
            "That is stale, so I'll update the docs to match.",
            "It is a one-character slip, so I'll fix the typo now.",
            "CI is green, so I'll push it to the branch.",
            "I'll look over the logs before changing anything.",
            "I'll make it pass by fixing the fixture first.",
            "I'll drop a note on the thread when it lands.",
        ] {
            assert!(texts(step).is_empty(), "{step}: {:?}", texts(step));
        }
    }

    #[test]
    fn a_question_or_a_quoted_cue_decides_nothing() {
        assert!(texts("Should we go with redb for the durable store?").is_empty());
        assert!(texts("That test uses \"going with Cytoscape\" as its decision phrase.").is_empty());
    }

    #[test]
    fn every_decision_in_a_turn_is_found_up_to_a_cap() {
        let t = "We'll use redb for the durable store. Then the tests. \
                 We decided to ship attest in the release build. \
                 Let's use age for the bundle encryption. We'll go with blake3 for the ids. \
                 We'll use clap for the command line.";
        let got = texts(t);
        assert_eq!(got.len(), MAX_PER_TURN, "{got:?}");
        assert!(got[1].starts_with("We decided"), "in order, sentence by sentence: {got:?}");
    }

    #[test]
    fn a_version_number_does_not_cut_a_decision_short() {
        let got = texts("We'll go with age 0.13 and drop the ssh feature entirely.");
        assert_eq!(got, vec!["We'll go with age 0.13 and drop the ssh feature entirely."]);
    }

    #[test]
    fn lifts_decision_sentences() {
        let turns = vec![
            turn(0, MessageKind::User, "hey can you look at the store"),
            turn(1, MessageKind::Assistant, "Sure. Let's use redb for durability instead of sled. It has clean txns."),
            turn(2, MessageKind::Summary, "we'll use something"),
        ];
        let got = extract(&turns);
        assert_eq!(got.len(), 1, "only the assistant turn (summary skipped)");
        assert!(got[0].text.to_lowercase().contains("let's use redb"));
    }

    #[test]
    fn skips_command_noise_and_bare_cues() {
        let turns = vec![
            // slash-command wrapper — control noise, even though it could match a cue
            turn(0, MessageKind::User, "<command-name>/clear</command-name>"),
            // a cue ("rejected") but no substance — under the word floor
            turn(1, MessageKind::Assistant, "Rejected."),
            // a real decision survives both filters
            turn(2, MessageKind::Assistant, "We'll switch to redb instead of sled for the durable store."),
        ];
        let got = extract(&turns);
        assert_eq!(got.len(), 1, "only the substantive decision survives");
        assert!(got[0].text.to_lowercase().contains("redb"));
    }

    #[test]
    fn reads_explicit_superseded_subject_only() {
        assert_eq!(superseded_subject("switch to redb instead of sled for the store"), Some("sled".into()));
        assert_eq!(superseded_subject("use redb rather than the old sqlite db"), Some("sqlite".into()));
        assert_eq!(superseded_subject("migrate off postgres to sqlite"), Some("postgres".into()));
        // no explicit cue -> no supersession asserted
        assert_eq!(superseded_subject("we'll use redb for durability"), None);
        // cue but only stop/short words after -> None (never guess)
        assert_eq!(superseded_subject("do it instead of it"), None);
    }

    #[test]
    fn low_value_turn_detection() {
        assert!(is_low_value_turn("  "));
        assert!(is_low_value_turn("<command-name>/model</command-name>"));
        assert!(is_low_value_turn("<local-command-stdout>ok</local-command-stdout>"));
        assert!(is_low_value_turn("Caveat: the user ran ..."));
        assert!(!is_low_value_turn("Let's use redb for the durable store."));
    }
}
