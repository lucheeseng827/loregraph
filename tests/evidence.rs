//! **Signed evidence, end to end through the binary** (`STRATEGY-2026-2029.md` C4).
//!
//! The library tests cover the format. These cover what only the CLI can get wrong, plus the claim
//! that matters: a reviewer can check an artifact with no network and no commercial component. That
//! is established here by construction — this is the Apache crate's own test binary, and nothing on
//! its path opens a socket or requires a licence.

use std::path::Path;
#[cfg(feature = "attest")]
use std::path::PathBuf;
use std::process::Output;

use lore::model::{AgentKind, CanonicalSession, MessageKind, Turn};
use lore::store::Store;

const LORE: &str = env!("CARGO_BIN_EXE_lore");

fn lore(args: &[&str]) -> Output {
    std::process::Command::new(LORE).args(args).output().expect("lore should run")
}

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

fn populated(dir: &Path) {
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
    store.save().unwrap();
}

/// A deterministic 32-byte key, hex, written to a file the way an operator would hold one.
#[cfg(feature = "attest")]
fn keyfile(dir: &Path) -> PathBuf {
    let path = dir.join("signing.key");
    std::fs::write(&path, "2a".repeat(32)).unwrap();
    path
}

#[test]
#[cfg(feature = "attest")]
fn a_bundle_signs_and_verifies_through_the_binary() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("lore");
    populated(&data);

    let bundle = dir.path().join("evidence.jsonl");
    let out = lore(&["export", "--out", bundle.to_str().unwrap(), "--data-dir", data.to_str().unwrap()]);
    assert!(out.status.success(), "export: {}", String::from_utf8_lossy(&out.stderr));

    let att = dir.path().join("evidence.att.json");
    let key = keyfile(dir.path());
    let out = lore(&[
        "attest", "sign", bundle.to_str().unwrap(),
        "--key", key.to_str().unwrap(),
        "--out", att.to_str().unwrap(),
        "--signer", "acme compliance",
    ]);
    assert!(out.status.success(), "sign: {}", String::from_utf8_lossy(&out.stderr));

    // The public key for [42u8; 32], read back out of the document we just wrote — the test should
    // not hard-code a curve constant it cannot check.
    let doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&att).unwrap()).unwrap();
    let pubkey = doc["public_key"].as_str().unwrap().to_string();
    assert_eq!(doc["kind"], "attestation");
    assert_eq!(doc["algorithm"], "ed25519");
    assert_eq!(doc["signer"], "acme compliance");

    let out = lore(&[
        "attest", "verify", bundle.to_str().unwrap(),
        "--attestation", att.to_str().unwrap(),
        "--key", &pubkey,
    ]);
    assert!(out.status.success(), "verify: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.starts_with("OK  "), "{stdout}");
    assert!(stdout.contains("acme compliance"), "{stdout}");
    // With a key given, the tool must not also warn about not having one.
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("no --key given"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[cfg(feature = "attest")]
fn an_edited_bundle_is_refused_with_a_non_zero_exit() {
    // The whole point. A verifier that prints a complaint and exits 0 passes every pipeline.
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("lore");
    populated(&data);
    let bundle = dir.path().join("evidence.jsonl");
    lore(&["export", "--out", bundle.to_str().unwrap(), "--data-dir", data.to_str().unwrap()]);

    let att = dir.path().join("evidence.att.json");
    let key = keyfile(dir.path());
    lore(&[
        "attest", "sign", bundle.to_str().unwrap(),
        "--key", key.to_str().unwrap(), "--out", att.to_str().unwrap(),
    ]);

    // Append a record — the tamper someone would actually attempt.
    let mut bytes = std::fs::read(&bundle).unwrap();
    bytes.extend_from_slice(b"{\"kind\":\"node\",\"label\":\"forged\"}\n");
    std::fs::write(&bundle, &bytes).unwrap();

    let out = lore(&[
        "attest", "verify", bundle.to_str().unwrap(), "--attestation", att.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1), "an edited bundle must exit 1");
    assert!(String::from_utf8_lossy(&out.stderr).contains("REFUSED"));
    assert!(out.stdout.is_empty(), "a refusal must not print a verdict on stdout");
}

#[test]
#[cfg(feature = "attest")]
fn a_foreign_key_is_refused_when_one_was_required() {
    // Anyone can sign any bytes with a key they generated a moment ago, so the check that matters
    // is against a key the reviewer already trusts.
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("lore");
    populated(&data);
    let bundle = dir.path().join("evidence.jsonl");
    lore(&["export", "--out", bundle.to_str().unwrap(), "--data-dir", data.to_str().unwrap()]);

    let att = dir.path().join("evidence.att.json");
    let other = dir.path().join("other.key");
    std::fs::write(&other, "07".repeat(32)).unwrap();
    lore(&[
        "attest", "sign", bundle.to_str().unwrap(),
        "--key", other.to_str().unwrap(), "--out", att.to_str().unwrap(),
    ]);

    // Internally consistent — and that is exactly why a bare verify is not enough.
    let bare = lore(&["attest", "verify", bundle.to_str().unwrap(), "--attestation", att.to_str().unwrap()]);
    assert!(bare.status.success(), "the foreign attestation is self-consistent");
    assert!(
        String::from_utf8_lossy(&bare.stderr).contains("no --key given"),
        "the tool must say what it did not establish: {}",
        String::from_utf8_lossy(&bare.stderr)
    );

    // Against the key we actually trust, it is refused.
    let mine = "2a".repeat(32);
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&att).unwrap()).unwrap();
    assert_ne!(doc["public_key"].as_str().unwrap(), mine, "the fixture keys must differ");
    let out = lore(&[
        "attest", "verify", bundle.to_str().unwrap(),
        "--attestation", att.to_str().unwrap(),
        "--key", "1111111111111111111111111111111111111111111111111111111111111111",
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("REFUSED"));
}

#[test]
fn an_unreadable_file_is_exit_two_and_not_a_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let out = lore(&[
        "attest", "verify", dir.path().join("nope.jsonl").to_str().unwrap(),
        "--attestation", dir.path().join("nope.json").to_str().unwrap(),
    ]);
    // Exit 2, specifically. `1` means "this evidence is not what it claims" — reporting a missing
    // file that way tells a reviewer their artifact was tampered with.
    assert_eq!(out.status.code(), Some(2), "not checking is neither a pass nor a refusal");
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot read"));

    // A malformed attestation is the same category: the document is unusable, which is different
    // from a bundle failing a check the document defined.
    let bundle = dir.path().join("b.jsonl");
    std::fs::write(&bundle, "{}\n").unwrap();
    let bad_att = dir.path().join("bad.json");
    std::fs::write(&bad_att, "not json at all").unwrap();
    let out = lore(&[
        "attest", "verify", bundle.to_str().unwrap(), "--attestation", bad_att.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(2), "an unusable attestation is not a refusal");
}

// --- the scoped export (C4's "by release or date range") ----------------------

#[test]
fn a_date_range_narrows_the_bundle() {
    // How a compliance reviewer asks: "the decisions behind release 4.2", not "the whole graph".
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("lore");
    populated(&data);

    // Everything in the fixture was ingested now, so a window ending yesterday must be empty and
    // one covering today must not.
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let long_ago = "2001-01-01";

    let full = dir.path().join("full.jsonl");
    lore(&["export", "--out", full.to_str().unwrap(), "--data-dir", data.to_str().unwrap()]);
    let full_lines = std::fs::read_to_string(&full).unwrap().lines().count();
    assert!(full_lines > 1, "the fixture should export records");

    let empty = dir.path().join("empty.jsonl");
    let out = lore(&[
        "export", "--out", empty.to_str().unwrap(),
        "--since", "2001-01-01", "--until", long_ago,
        "--data-dir", data.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        std::fs::read_to_string(&empty).unwrap().lines().count(),
        1,
        "a window before anything was ingested should hold the manifest and nothing else"
    );

    let covering = dir.path().join("covering.jsonl");
    lore(&[
        "export", "--out", covering.to_str().unwrap(),
        "--since", long_ago, "--until", &today,
        "--data-dir", data.to_str().unwrap(),
    ]);
    assert_eq!(
        std::fs::read_to_string(&covering).unwrap().lines().count(),
        full_lines,
        "a window covering today should match the unranged export"
    );
}

#[test]
fn an_inverted_or_malformed_range_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("lore");
    populated(&data);
    let out = dir.path().join("x.jsonl");

    let inverted = lore(&[
        "export", "--out", out.to_str().unwrap(),
        "--since", "2026-06-01", "--until", "2026-01-01",
        "--data-dir", data.to_str().unwrap(),
    ]);
    assert!(!inverted.status.success(), "an empty range must be an error, not an empty bundle");
    let e = String::from_utf8_lossy(&inverted.stderr);
    assert!(e.contains("starts after it ends"), "{e}");
    // The message names which pair of flags to check, since there are now two.
    assert!(e.contains("--since / --until"), "{e}");

    let bad = lore(&[
        "export", "--out", out.to_str().unwrap(),
        "--since", "last tuesday",
        "--data-dir", data.to_str().unwrap(),
    ]);
    assert!(!bad.status.success(), "an unparseable date must not be ignored");
    assert!(String::from_utf8_lossy(&bad.stderr).contains("YYYY-MM-DD"));
}

#[test]
#[cfg(feature = "attest")]
fn a_signed_ranged_bundle_still_imports() {
    // Signing is detached, so the bundle's bytes are untouched and a reader that has never heard of
    // attestations still takes it. That is the property that keeps evidence and transfer the same
    // artifact rather than two.
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    populated(&src);

    let bundle = dir.path().join("evidence.jsonl");
    lore(&["export", "--out", bundle.to_str().unwrap(), "--data-dir", src.to_str().unwrap()]);
    let key = keyfile(dir.path());
    let att = dir.path().join("a.json");
    lore(&[
        "attest", "sign", bundle.to_str().unwrap(),
        "--key", key.to_str().unwrap(), "--out", att.to_str().unwrap(),
    ]);
    let before = std::fs::read(&bundle).unwrap();

    let out = lore(&["import", bundle.to_str().unwrap(), "--data-dir", dst.to_str().unwrap()]);
    assert!(out.status.success(), "import: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read(&bundle).unwrap(), before, "signing or import mutated the bundle");
    assert!(!Store::open(&dst).unwrap().graph.nodes.is_empty(), "nothing was imported");

    // And the attestation still verifies after the round trip.
    let out = lore(&[
        "attest", "verify", bundle.to_str().unwrap(), "--attestation", att.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

// --- scoping by release (C4's other half) -------------------------------------

/// A throwaway git repo with two tagged commits, ~an hour apart.
fn tagged_repo(dir: &Path) -> anyhow::Result<()> {
    let sh = |args: &[&str], env: &[(&str, &str)]| -> anyhow::Result<()> {
        let mut c = std::process::Command::new("git");
        c.args(args).current_dir(dir);
        for (k, v) in env {
            c.env(k, v);
        }
        let out = c.output()?;
        anyhow::ensure!(
            out.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    };
    std::fs::create_dir_all(dir)?;
    sh(&["init", "-q"], &[])?;
    sh(&["config", "user.email", "t@example.invalid"], &[])?;
    sh(&["config", "user.name", "t"], &[])?;

    fn ident(iso: &str) -> [(&str, &str); 2] {
        [("GIT_AUTHOR_DATE", iso), ("GIT_COMMITTER_DATE", iso)]
    }

    std::fs::write(dir.join("a.txt"), "a")?;
    sh(&["add", "."], &[])?;
    sh(&["commit", "-q", "-m", "first"], &ident("2026-01-01T00:00:00Z"))?;
    // Annotated, so the peel-through-tag-objects path is the one under test.
    sh(&["tag", "-a", "v1.0", "-m", "release 1.0"], &ident("2026-01-01T00:00:00Z"))?;

    std::fs::write(dir.join("b.txt"), "b")?;
    sh(&["add", "."], &[])?;
    sh(&["commit", "-q", "-m", "second"], &ident("2026-06-01T00:00:00Z"))?;
    sh(&["tag", "-a", "v2.0", "-m", "release 2.0"], &ident("2026-06-01T00:00:00Z"))?;
    Ok(())
}

#[test]
fn a_tag_resolves_to_its_commit_time_through_an_annotated_tag() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("r");
    if tagged_repo(&repo).is_err() {
        eprintln!("skipping: no usable git binary in this environment");
        return;
    }

    let one = lore::git::resolve_rev(&repo, "v1.0").expect("v1.0 should resolve");
    let two = lore::git::resolve_rev(&repo, "v2.0").expect("v2.0 should resolve");

    // Peeled to the commit, so the summary is the commit's and not the tag message's — the bug this
    // guards is an annotated tag reporting the tagger's time instead of the commit's.
    assert_eq!(one.summary, "first", "did not peel to the commit");
    assert_eq!(two.summary, "second");
    assert!(one.time_ms < two.time_ms, "{} !< {}", one.time_ms, two.time_ms);
    assert_eq!(one.oid.len(), 40);

    // A sha and a branch resolve too — the flag takes any rev-spec, not only tags.
    assert_eq!(lore::git::resolve_rev(&repo, &one.oid).unwrap().time_ms, one.time_ms);
    assert!(lore::git::resolve_rev(&repo, "no-such-tag").is_err());
}

#[test]
fn a_release_range_measures_content_time_not_ingest_time() {
    // The distinction that makes this feature worth having. A decision made during the 4.2 window
    // but indexed months later belongs in "the decisions behind 4.2" — and would be missing from an
    // ingest-time range, which is exactly the material a reviewer asks about.
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("r");
    if tagged_repo(&repo).is_err() {
        eprintln!("skipping: no usable git binary in this environment");
        return;
    }
    let data = dir.path().join("lore");
    populated(&data);

    // Pin every node's *content* time inside the v1.0..v2.0 window while its *ingest* time stays
    // now — the late-indexed case.
    {
        let mut store = Store::open(&data).unwrap();
        let ids: Vec<_> = store.graph.nodes.keys().copied().collect();
        let march = chrono::DateTime::parse_from_rfc3339("2026-03-01T00:00:00Z")
            .unwrap()
            .timestamp_millis();
        for id in ids {
            let n = store.graph.nodes.get_mut(&id).unwrap();
            n.last_updated_ms = march;
            n.first_seen_ms = march;
        }
        store.mark_all_dirty();
        store.save().unwrap();
    }

    let by_tag = dir.path().join("release.jsonl");
    let out = lore(&[
        "export", "--out", by_tag.to_str().unwrap(),
        "--since-tag", "v1.0", "--until-tag", "v2.0",
        "--repo", repo.to_str().unwrap(),
        "--data-dir", data.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let tag_lines = std::fs::read_to_string(&by_tag).unwrap().lines().count();
    assert!(tag_lines > 1, "the release window should carry records: {tag_lines}");

    // The same window as dates, on ingest time, is empty — because the material was indexed today.
    let by_date = dir.path().join("dates.jsonl");
    lore(&[
        "export", "--out", by_date.to_str().unwrap(),
        "--since", "2026-01-01", "--until", "2026-06-01",
        "--data-dir", data.to_str().unwrap(),
    ]);
    assert_eq!(
        std::fs::read_to_string(&by_date).unwrap().lines().count(),
        1,
        "an ingest-time window over the same dates should be empty for late-indexed memory — \
         if this matches the tag export, the two clocks are not actually different"
    );

    // And the resolution is reported, so an operator can see which commits bounded the window.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("v1.0 →") && stderr.contains("v2.0 →"), "stderr: {stderr}");
}

#[test]
fn a_date_and_a_tag_bound_cannot_be_mixed() {
    // One window on two clocks is not a window. clap refuses it rather than us picking one.
    //
    // All four pairings, not just the matching ones. Guarding `--since-tag` against `--since` alone
    // left `--since D --until-tag T` parsing: the tag branch then reads only the tag bounds, and the
    // date lower bound is dropped without a word — an evidence bundle wider than the one requested,
    // whose manifest does not say so. The cross pairs are the ones that failed.
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("lore");
    populated(&data);
    for pair in [
        ["--since", "2026-01-01", "--since-tag", "v1.0"],
        ["--until", "2026-01-01", "--until-tag", "v1.0"],
        ["--since", "2026-01-01", "--until-tag", "v1.0"],
        ["--until", "2026-01-01", "--since-tag", "v1.0"],
    ] {
        let out = lore(&[
            "export", "--out", "-", pair[0], pair[1], pair[2], pair[3],
            "--data-dir", data.to_str().unwrap(),
        ]);
        assert!(
            !out.status.success(),
            "mixing {} with {} must be refused",
            pair[0],
            pair[2]
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("cannot be used with"), "{} + {}: {stderr}", pair[0], pair[2]);
    }
}

#[test]
fn an_unknown_tag_is_an_error_naming_what_was_typed() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("r");
    if tagged_repo(&repo).is_err() {
        return;
    }
    let data = dir.path().join("lore");
    populated(&data);
    let out = lore(&[
        "export", "--out", "-", "--since-tag", "v9.9",
        "--repo", repo.to_str().unwrap(),
        "--data-dir", data.to_str().unwrap(),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("v9.9"), "the error must name the rev");
}
