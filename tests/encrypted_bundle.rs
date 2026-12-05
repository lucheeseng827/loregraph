//! **A sealed bundle** — `lore export --encrypt-to`, `lore import --identity`, `lore keygen` (0.4).
//!
//! End to end through the binary: a bundle sealed to one person opens for them, is refused to
//! anyone else with a reason, carries no plaintext, and a modified file never reaches the store.

use std::path::{Path, PathBuf};
use std::process::Command;

const LORE: &str = env!("CARGO_BIN_EXE_lore");

fn lore(args: &[&str]) -> std::process::Output {
    Command::new(LORE).args(args).output().unwrap()
}

/// A store indexed from the repository's own golden fixture: one session that decides on redb.
fn store(root: &Path) -> PathBuf {
    let ex = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let data = root.join("store");
    let out = lore(&[
        "index", "--sessions", ex.join("sessions").to_str().unwrap(),
        "--data-dir", data.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    data
}

/// The data dir a refused import was pointed at is absent or empty — whatever the store calls its
/// files.
#[cfg(feature = "encrypt")]
fn untouched(dir: &Path) -> bool {
    std::fs::read_dir(dir).map_or(true, |mut d| d.next().is_none())
}

#[cfg(feature = "encrypt")]
mod sealed {
    use super::*;
    use std::process::Stdio;

    fn keygen(path: &Path) -> String {
        let out = lore(&["keygen", path.to_str().unwrap()]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    #[test]
    fn a_bundle_sealed_to_alice_opens_for_alice_and_carries_no_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let data = store(dir.path());
        let alice = dir.path().join("alice.key");
        let r = keygen(&alice);
        assert!(r.starts_with("age1pq1"), "a post-quantum recipient: {r}");

        let sealed = dir.path().join("b.lorebundle");
        let out = lore(&[
            "export", "--share", "--encrypt-to", &r, "--out", sealed.to_str().unwrap(),
            "--data-dir", data.to_str().unwrap(),
        ]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let bytes = std::fs::read(&sealed).unwrap();
        assert!(bytes.starts_with(b"age-encryption.org/v1\n"));
        for plain in ["manifest", "redb", "durable", "bundle_format"] {
            assert!(!String::from_utf8_lossy(&bytes).contains(plain), "plaintext {plain:?} in it");
        }

        let peer = dir.path().join("peer");
        let out = lore(&[
            "import", sealed.to_str().unwrap(), "--identity", alice.to_str().unwrap(),
            "--data-dir", peer.to_str().unwrap(),
        ]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let report = String::from_utf8_lossy(&out.stdout);
        assert!(report.contains("scrubbed by the sender"), "the recipient is told: {report}");

        let ans = lore(&["ask", "durable store", "--data-dir", peer.to_str().unwrap()]);
        assert!(String::from_utf8_lossy(&ans.stdout).contains("redb"));
    }

    #[test]
    fn anyone_else_is_refused_and_told_why() {
        let dir = tempfile::tempdir().unwrap();
        let data = store(dir.path());
        let r = keygen(&dir.path().join("alice.key"));
        let mallory = dir.path().join("mallory.key");
        keygen(&mallory);
        let sealed = dir.path().join("b.lorebundle");
        assert!(lore(&["export", "--encrypt-to", &r, "--out", sealed.to_str().unwrap(),
            "--data-dir", data.to_str().unwrap()]).status.success());

        let peer = dir.path().join("peer");
        let out = lore(&["import", sealed.to_str().unwrap(), "--identity", mallory.to_str().unwrap(),
            "--data-dir", peer.to_str().unwrap()]);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("not encrypted to any identity"));
        assert!(untouched(&peer), "nothing was written for a refused bundle");

        let out = lore(&["import", sealed.to_str().unwrap(), "--data-dir", peer.to_str().unwrap()]);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("pass the identity"), "no identity given");
    }

    #[test]
    fn a_modified_bundle_never_reaches_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let data = store(dir.path());
        let alice = dir.path().join("alice.key");
        let r = keygen(&alice);
        let sealed = dir.path().join("b.lorebundle");
        assert!(lore(&["export", "--encrypt-to", &r, "--out", sealed.to_str().unwrap(),
            "--data-dir", data.to_str().unwrap()]).status.success());
        let mut bytes = std::fs::read(&sealed).unwrap();
        let at = bytes.len() - 20;
        bytes[at] ^= 0x01;
        std::fs::write(&sealed, bytes).unwrap();

        let peer = dir.path().join("peer");
        let out = lore(&["import", sealed.to_str().unwrap(), "--identity", alice.to_str().unwrap(),
            "--data-dir", peer.to_str().unwrap()]);
        assert!(!out.status.success(), "a flipped bit must be refused");
        assert!(untouched(&peer), "nothing was written for a modified bundle");
    }

    #[test]
    fn a_team_file_seals_to_everyone_in_it_and_pipes_through_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let data = store(dir.path());
        let (a, b) = (dir.path().join("a.key"), dir.path().join("b.key"));
        let team = dir.path().join("team.txt");
        std::fs::write(&team, format!("# platform team\n{}\n{}\n", keygen(&a), keygen(&b))).unwrap();

        let sealed = lore(&["export", "--encrypt-to", team.to_str().unwrap(), "--data-dir", data.to_str().unwrap()]);
        assert!(sealed.status.success(), "{}", String::from_utf8_lossy(&sealed.stderr));

        for (who, key) in [("a", &a), ("b", &b)] {
            let peer = dir.path().join(format!("peer-{who}"));
            let mut child = Command::new(LORE)
                .args(["import", "-", "--identity", key.to_str().unwrap(), "--data-dir", peer.to_str().unwrap()])
                .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
                .spawn().unwrap();
            use std::io::Write as _;
            child.stdin.take().unwrap().write_all(&sealed.stdout).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "{who}: {}", String::from_utf8_lossy(&out.stderr));
        }
    }

    #[test]
    fn keygen_never_overwrites_an_identity() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("me.key");
        keygen(&key);
        let before = std::fs::read(&key).unwrap();
        let out = lore(&["keygen", key.to_str().unwrap()]);
        assert!(!out.status.success(), "a second keygen must not replace the first");
        assert_eq!(std::fs::read(&key).unwrap(), before);
    }
}

#[cfg(not(feature = "encrypt"))]
mod without_the_feature {
    use super::*;

    #[test]
    fn encrypting_says_this_build_cannot() {
        let dir = tempfile::tempdir().unwrap();
        let data = store(dir.path());
        let out = lore(&["export", "--encrypt-to", "age1pq1x", "--data-dir", data.to_str().unwrap()]);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("no bundle encryption"));
    }

    #[test]
    fn an_encrypted_bundle_is_recognised_not_misparsed() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("b.lorebundle");
        std::fs::write(&f, b"age-encryption.org/v1\n-> X25519 abc\nxyz\n--- 123\n\x00\x01").unwrap();
        let out = lore(&["import", f.to_str().unwrap(), "--identity", "/nonexistent",
            "--data-dir", dir.path().join("p").to_str().unwrap()]);
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("encrypted") && err.contains("no bundle encryption"), "{err}");
    }
}
