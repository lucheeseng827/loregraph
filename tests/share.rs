//! **A bundle you can hand to someone else** — `lore export --share` (0.4).
//!
//! The leak test is the one that matters: plant one of every kind of PII the scrubber claims to
//! remove — in a transcript, in a git history's authors and messages, in a home path — then share,
//! and grep the **raw bytes** of the bundle for each planted value. Not the parsed fields: a value
//! that survives anywhere in the file, in any field, fails it.

use std::path::{Path, PathBuf};
use std::process::Command;

const LORE: &str = env!("CARGO_BIN_EXE_lore");

/// Every value planted below, and so every value that must not survive a share.
const PLANTED: &[&str] = &[
    "alice.wonder@acme-corp.com", // email, in a transcript
    "bob.builder@acme-corp.com",  // email, in a commit trailer
    "10.20.30.40",                // IPv4
    "fe80::1ff:fe23:4567:890a",   // IPv6
    "+1 415 555 0123",            // phone
    "deploy:hunter2",             // URL credentials
    "hunter2",
    "/home/awonder",              // home directory
    "awonder",                    // the username it reveals, here also in a shell prompt
    "Alice Wonderland",           // commit author, and named in prose
    "Bob Builder",                // co-author named only in a commit trailer
    "wonderdev",                  // a forge handle, in a PR link and an @mention (share-v2)
];

fn lore(args: &[&str]) -> std::process::Output {
    Command::new(LORE).args(args).output().unwrap()
}

fn git(dir: &Path, args: &[&str], env: &[(&str, &str)]) {
    let mut c = Command::new("git");
    c.args(args).current_dir(dir);
    for (k, v) in env {
        c.env(k, v);
    }
    let out = c.output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

/// A store holding every planted value, built through the real CLI.
fn planted_store(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"], &[]);
    git(&repo, &["config", "user.email", "alice.wonder@acme-corp.com"], &[]);
    git(&repo, &["config", "user.name", "Alice Wonderland"], &[]);
    std::fs::write(repo.join("store.rs"), "fn main() {}").unwrap();
    git(&repo, &["add", "."], &[]);
    git(
        &repo,
        &["commit", "-q", "-m", "use redb for the durable store\n\nReviewed-by: Bob Builder <bob.builder@acme-corp.com>\nHost 10.20.30.40"],
        &[("GIT_AUTHOR_DATE", "2026-05-02T14:00:00Z"), ("GIT_COMMITTER_DATE", "2026-05-02T14:00:00Z")],
    );

    let sessions = root.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let line = |uuid: &str, text: &str| {
        serde_json::json!({
            "type": "user", "uuid": uuid, "timestamp": "2026-05-02T14:10:00Z",
            "cwd": "/home/awonder/work/acme", "version": "2.1.195",
            "message": {"role": "user", "content": text}
        })
        .to_string()
    };
    let text = [
        line("u1", "we decided to keep redb as the durable store; ask alice.wonder@acme-corp.com"),
        line("u2", "the db is at 10.20.30.40 and fe80::1ff:fe23:4567:890a, on-call +1 415 555 0123"),
        line("u3", "clone https://deploy:hunter2@git.acme-corp.com/acme.git from awonder@laptop"),
        line("u4", "Alice Wonderland signed off on the redb decision"),
        line("u5", "merged https://github.com/WonderDev/acme-store/pull/7, thanks @wonderdev"),
    ]
    .join("\n");
    std::fs::write(sessions.join("3f2a1b9c-planted.jsonl"), text + "\n").unwrap();

    let store = root.join("store");
    let out = lore(&[
        "index", "--sessions", sessions.to_str().unwrap(),
        "--repo", repo.to_str().unwrap(), "--data-dir", store.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    store
}

fn export(store: &Path, extra: &[&str]) -> (std::process::Output, Vec<u8>) {
    let out = lore(&[&["export", "--out", "-", "--data-dir", store.to_str().unwrap()][..], extra].concat());
    let bytes = out.stdout.clone();
    (out, bytes)
}

#[test]
fn nothing_planted_survives_a_share() {
    let dir = tempfile::tempdir().unwrap();
    let store = planted_store(dir.path());

    // Control: the planted values really are in the store, so a clean share is a real result and
    // not a store that never held them.
    let (_, backup) = export(&store, &[]);
    let backup = String::from_utf8_lossy(&backup);
    for v in ["alice.wonder@acme-corp.com", "10.20.30.40", "Alice Wonderland", "/home/awonder", "WonderDev"] {
        assert!(backup.contains(v), "control: the backup should still hold {v:?}");
    }

    let (out, shared) = export(&store, &["--share"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let shared = String::from_utf8_lossy(&shared);
    let leaked: Vec<&&str> = PLANTED.iter().filter(|v| shared.contains(**v)).collect();
    assert!(leaked.is_empty(), "survived the share: {leaked:?}");
    assert!(!shared.to_lowercase().contains("awonder"), "the username, in any case");
    assert!(!shared.to_lowercase().contains("wonderdev"), "the forge handle, in any case");
    assert!(shared.contains("/acme-store/pull/7"), "the repository and the path stay");
}

#[test]
fn a_share_keeps_the_graph_and_says_what_it_removed() {
    let dir = tempfile::tempdir().unwrap();
    let store = planted_store(dir.path());
    let (_, backup) = export(&store, &[]);
    let (out, shared) = export(&store, &["--share"]);

    let manifest = |b: &[u8]| -> serde_json::Value {
        serde_json::from_str(String::from_utf8_lossy(b).lines().next().unwrap()).unwrap()
    };
    let (m_backup, m_shared) = (manifest(&backup), manifest(&shared));
    assert_eq!(m_backup["counts"], m_shared["counts"], "the same graph, node for node");
    assert!(m_backup.get("share").is_none(), "a backup is not marked as a share");

    let share = &m_shared["share"];
    assert_eq!(share["profile"], "share-v2");
    for kind in ["email", "ip", "phone", "url_credentials", "home_path", "person", "transcript_path"] {
        assert!(share["removed"][kind].as_u64().unwrap_or(0) > 0, "nothing counted for {kind}: {share}");
    }
    assert!(share["warning"].as_str().unwrap().contains("not"), "the limits travel with it");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("scrubbed for sharing"), "the exporter is told: {stderr}");
    assert!(stderr.contains("were not"), "including what it could not do: {stderr}");
}

#[test]
fn a_shared_bundle_imports_and_still_answers() {
    let dir = tempfile::tempdir().unwrap();
    let store = planted_store(dir.path());
    let path = dir.path().join("shared.lorebundle");
    let out = lore(&["export", "--share", "--out", path.to_str().unwrap(), "--data-dir", store.to_str().unwrap()]);
    assert!(out.status.success());

    let peer = dir.path().join("peer");
    let out = lore(&["import", path.to_str().unwrap(), "--data-dir", peer.to_str().unwrap()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let out = lore(&["ask", "durable store", "--data-dir", peer.to_str().unwrap()]);
    let answer = String::from_utf8_lossy(&out.stdout);
    assert!(answer.contains("redb"), "the decision is still there to recall: {answer}");
    assert!(!answer.contains("alice.wonder@"), "and the address is not: {answer}");
}

#[test]
fn sharing_does_not_touch_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = planted_store(dir.path());
    let (_, before) = export(&store, &[]);
    let (out, _) = export(&store, &["--share"]);
    assert!(out.status.success());
    let (_, after) = export(&store, &[]);
    let body = |b: &[u8]| String::from_utf8_lossy(b).lines().skip(1).collect::<Vec<_>>().join("\n");
    assert_eq!(body(&before), body(&after), "the store is exactly as it was");
}

#[test]
fn no_original_node_id_survives_a_share() {
    // Ids are unkeyed hashes of identities that embed paths and names. A share that rewrote every
    // label but kept them would still let anyone with a guess check it.
    let dir = tempfile::tempdir().unwrap();
    let store = planted_store(dir.path());
    let ids = |b: &[u8]| -> std::collections::HashSet<String> {
        String::from_utf8_lossy(b)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter_map(|r| r["node"]["id"].as_str().map(str::to_string)
                .or_else(|| r["node"]["id"].as_u64().map(|n| n.to_string()))
                .or_else(|| r["node"]["id"].as_number().map(|n| n.to_string())))
            .collect()
    };
    let (_, backup) = export(&store, &[]);
    let (_, shared) = export(&store, &["--share"]);
    let (a, b) = (ids(&backup), ids(&shared));
    assert!(!a.is_empty() && a.len() == b.len(), "{} vs {}", a.len(), b.len());
    assert!(a.is_disjoint(&b), "an original id survived");
}

#[test]
fn the_same_share_key_gives_the_same_bundle_and_a_new_one_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let store = planted_store(dir.path());
    let key = dir.path().join("peer.sharekey");
    let k = key.to_str().unwrap();

    let body = |b: &[u8]| String::from_utf8_lossy(b).lines().skip(1).collect::<Vec<_>>().join("\n");
    let (out, first) = export(&store, &["--share-key", k]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (_, second) = export(&store, &["--share-key", k]);
    assert_eq!(body(&first), body(&second), "same key: a peer's re-import updates, never duplicates");

    let (_, fresh) = export(&store, &["--share"]);
    assert_ne!(body(&first), body(&fresh), "a fresh key shares no pseudonym with it");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the key file is owner-only");
    }
}

#[test]
fn a_malformed_share_key_is_refused_not_misread() {
    // `from_str_radix` reads "+f" as 0x0f, so a loose parser would take this for a different key.
    let dir = tempfile::tempdir().unwrap();
    let store = planted_store(dir.path());
    let key = dir.path().join("bad.sharekey");
    std::fs::write(&key, "+f".repeat(32)).unwrap();
    let (out, _) = export(&store, &["--share-key", key.to_str().unwrap()]);
    assert!(!out.status.success(), "a malformed key must not be used");
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a share key"));
}

#[test]
fn a_refused_share_leaves_no_key_file_behind() {
    // The key is only worth keeping if a bundle was made under it; an orphan would also block
    // nothing and confuse the next run.
    let dir = tempfile::tempdir().unwrap();
    let store = planted_store(dir.path());
    let key = dir.path().join("peer.sharekey");
    let (out, _) = export(&store, &["--share-key", key.to_str().unwrap(), "--with-vectors"]);
    assert!(!out.status.success());
    assert!(!key.exists(), "no key file for an export that was refused");
}

#[cfg(unix)]
#[test]
fn a_share_key_others_can_read_is_warned_about() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let store = planted_store(dir.path());
    let key = dir.path().join("peer.sharekey");
    std::fs::write(&key, "ab".repeat(32)).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (out, _) = export(&store, &["--share-key", key.to_str().unwrap()]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("readable by others"));
}

#[test]
fn a_share_refuses_to_carry_vectors() {
    // Embeddings come from the text before it was scrubbed, and text can be partly recovered from
    // them. Carrying them would undo the scrub.
    let dir = tempfile::tempdir().unwrap();
    let store = planted_store(dir.path());
    let (out, _) = export(&store, &["--share", "--with-vectors"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot carry vectors"));
}
