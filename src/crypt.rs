//! **Encrypting a bundle to a recipient** — what `--encrypt-to` and `--identity` do (0.4).
//!
//! A scrubbed bundle ([`crate::scrub`]) is safe to *show* someone; it still carries engineering
//! decisions, so it should not be readable by everyone who handles it on the way. This seals it to
//! the people it is for.
//!
//! ## The format, and why not something of our own
//!
//! The [age](https://age-encryption.org/v1) file format, through the reference Rust implementation.
//! Nothing here is new cryptography: a file key encrypted to each recipient, the payload under
//! ChaCha20-Poly1305 in authenticated chunks, so a modified file is refused rather than decrypted
//! to something else. Because it is a published format, a recipient who does not run `lore` can
//! still open the bundle with any age implementation that supports the recipient type below.
//!
//! ## Post-quantum recipients only
//!
//! Recipients are age's `pq` type (`age1pq1…`): X-Wing, a hybrid of ML-KEM-768 and X25519, secure
//! while either half holds. Two reasons. A shared bundle is engineering history, which can stay
//! sensitive for years — the case "record now, decrypt once a quantum computer exists" is about.
//! And age 0.13 itself moved classic X25519 behind `legacy` feature flags it expects to switch off
//! by default, so building on it would be building on the way out. Classic `age1…` keys and SSH
//! keys are refused with a message saying so; the SSH path would also have pulled in an RSA
//! implementation with an open timing advisory, which has no place in this feature.
//!
//! One caveat, said plainly: the `age` crate marks its maintenance status experimental. The
//! *format* is a stable published specification; the implementation is the one its authors ship.

#[cfg(feature = "encrypt")]
use std::path::Path;

/// The first line of every age file — how `lore import` knows a bundle is sealed before it tries
/// to read it as JSON.
pub const MAGIC: &[u8] = b"age-encryption.org/v1\n";

/// Is `bytes` an age-encrypted file? Compiled into every build, so one without encryption support
/// can still say what it has been given instead of failing to parse it as a bundle.
pub fn is_encrypted(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

/// The message for a build that has no encryption support.
pub const NO_SUPPORT: &str = "this build has no bundle encryption — install a release binary, or \
build with `--features encrypt`";

#[cfg(feature = "encrypt")]
mod imp {
    use std::io::{Read, Write};
    use std::path::Path;
    use std::str::FromStr;

    use age::secrecy::ExposeSecret;
    use anyhow::Context as _;

    /// A new identity: `(secret, recipient)`. The secret is `AGE-SECRET-KEY-PQ-1…`; the recipient,
    /// `age1pq1…`, is what you give the people who will send you bundles.
    pub fn keygen() -> (String, String) {
        let id = age::pq::Identity::generate();
        (id.to_string().expose_secret().to_string(), id.to_public().to_string())
    }

    /// Recipients from `--encrypt-to` values. Each is a recipient (`age1pq1…`) or a file of them,
    /// one per line, `#` comments allowed — the shape `age` itself reads.
    pub fn recipients(args: &[String]) -> anyhow::Result<Vec<age::pq::Recipient>> {
        let mut out = Vec::new();
        for a in args {
            let a = a.trim();
            // Anything key-shaped goes to the parser, so a key of the wrong kind is told why it
            // was refused instead of being looked for as a file.
            if a.starts_with("age1") || a.starts_with("ssh-") {
                out.push(parse_recipient(a)?);
                continue;
            }
            let text = std::fs::read_to_string(a).with_context(|| {
                format!("`{a}` is neither a recipient (age1pq1…) nor a readable file of them")
            })?;
            let before = out.len();
            for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
                out.push(parse_recipient(line).with_context(|| format!("in {a}"))?);
            }
            anyhow::ensure!(out.len() > before, "{a} names no recipient");
        }
        anyhow::ensure!(!out.is_empty(), "no recipient to encrypt to");
        Ok(out)
    }

    fn parse_recipient(s: &str) -> anyhow::Result<age::pq::Recipient> {
        if s.starts_with("ssh-") {
            anyhow::bail!(
                "SSH keys are not accepted as recipients: lore encrypts to post-quantum age keys \
                 only. The recipient can make one with `lore keygen`"
            );
        }
        if s.starts_with("age1") && !s.starts_with("age1pq1") {
            anyhow::bail!(
                "`{}…` is a classic age key; lore encrypts to post-quantum recipients (age1pq1…) \
                 only. The recipient can make one with `lore keygen`",
                s.chars().take(12).collect::<String>()
            );
        }
        age::pq::Recipient::from_str(s).map_err(|e| anyhow::anyhow!("not a recipient: {e}"))
    }

    /// Seal `plain` to every recipient. Any one of them can open it.
    pub fn encrypt(plain: &[u8], recipients: &[age::pq::Recipient]) -> anyhow::Result<Vec<u8>> {
        let enc = age::Encryptor::with_recipients(recipients.iter().map(|r| r as &dyn age::Recipient))
            .map_err(|e| anyhow::anyhow!("encrypting: {e}"))?;
        let mut out = Vec::with_capacity(plain.len() + 512);
        let mut w = enc.wrap_output(&mut out).context("encrypting")?;
        w.write_all(plain).context("encrypting")?;
        w.finish().context("encrypting")?;
        Ok(out)
    }

    /// Open `cipher` with the identities in `identity_file` (`AGE-SECRET-KEY-PQ-1…` lines, `#`
    /// comments allowed — what `lore keygen` writes).
    pub fn decrypt(cipher: &[u8], identity_file: &Path) -> anyhow::Result<Vec<u8>> {
        let text = std::fs::read_to_string(identity_file)
            .with_context(|| format!("reading identity {}", identity_file.display()))?;
        let ids: Vec<age::pq::Identity> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| {
                age::pq::Identity::from_str(l)
                    .map_err(|e| anyhow::anyhow!("{} holds a line that is not a post-quantum identity: {e}", identity_file.display()))
            })
            .collect::<anyhow::Result<_>>()?;
        anyhow::ensure!(!ids.is_empty(), "{} holds no identity", identity_file.display());

        let dec = age::Decryptor::new(cipher).map_err(|e| anyhow::anyhow!("not a readable age file: {e}"))?;
        let mut r = dec
            .decrypt(ids.iter().map(|i| i as &dyn age::Identity))
            .map_err(|e| match e {
                age::DecryptError::NoMatchingKeys => anyhow::anyhow!(
                    "this bundle was not encrypted to any identity in {}",
                    identity_file.display()
                ),
                other => anyhow::anyhow!("decrypting: {other}"),
            })?;
        let mut plain = Vec::new();
        // Chunks are authenticated as they are read: a modified file fails here, not later.
        r.read_to_end(&mut plain).context("decrypting: the file was modified or is incomplete")?;
        Ok(plain)
    }
}

#[cfg(feature = "encrypt")]
pub use imp::{decrypt, encrypt, keygen, recipients};

/// Write a new identity to `path` (owner-only from creation) and return its recipient.
#[cfg(feature = "encrypt")]
pub fn keygen_to(path: &Path) -> anyhow::Result<String> {
    use anyhow::Context as _;
    use std::io::Write as _;
    let (secret, recipient) = keygen();
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(path)
        .with_context(|| format!("creating {} (it must not exist yet)", path.display()))?;
    let written = writeln!(
        f,
        "# created: {}\n# public key: {recipient}\n{secret}",
        chrono::Utc::now().to_rfc3339()
    )
    .and_then(|()| f.sync_all());
    if let Err(e) = written {
        // A half-written identity would block the retry ("must not exist") and open nothing.
        drop(f);
        let _ = std::fs::remove_file(path);
        return Err(e).with_context(|| format!("writing {}", path.display()));
    }
    Ok(recipient)
}

#[cfg(all(test, feature = "encrypt"))]
mod tests {
    use super::*;

    #[test]
    fn a_sealed_bundle_opens_for_its_recipient_and_no_one_else() {
        let dir = tempfile::tempdir().unwrap();
        let mine = dir.path().join("me.key");
        let theirs = dir.path().join("them.key");
        let my_r = keygen_to(&mine).unwrap();
        keygen_to(&theirs).unwrap();
        assert!(my_r.starts_with("age1pq1"));

        let plain = b"{\"kind\":\"manifest\"}\n";
        let sealed = encrypt(plain, &recipients(&[my_r]).unwrap()).unwrap();
        assert!(is_encrypted(&sealed));
        assert!(!sealed.windows(plain.len()).any(|w| w == plain), "no plaintext in the ciphertext");
        assert_eq!(decrypt(&sealed, &mine).unwrap(), plain);

        let err = decrypt(&sealed, &theirs).unwrap_err().to_string();
        assert!(err.contains("not encrypted to any identity"), "{err}");
    }

    #[test]
    fn a_modified_file_is_refused_not_decrypted() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("me.key");
        let r = keygen_to(&key).unwrap();
        let mut sealed = encrypt(&vec![b'x'; 200_000], &recipients(&[r]).unwrap()).unwrap();
        let at = sealed.len() - 100;
        sealed[at] ^= 1;
        assert!(decrypt(&sealed, &key).is_err());
    }

    #[test]
    fn classic_and_ssh_keys_are_refused_with_a_reason() {
        let classic = "age1ql3z7hjy54pw3hyww5ayyfg7zqgvc7w3j2elw8zmrj2kg5sfn9aqmcac8p";
        let e = recipients(&[classic.to_string()]).unwrap_err().to_string();
        assert!(e.contains("classic age key") && e.contains("lore keygen"), "{e}");
        let e = recipients(&["ssh-ed25519 AAAAC3Nza me@host".to_string()]).unwrap_err().to_string();
        assert!(e.contains("SSH keys are not accepted"), "{e}");
    }

    #[test]
    fn a_recipients_file_is_read_like_age_reads_one() {
        let dir = tempfile::tempdir().unwrap();
        let (_, a) = keygen();
        let (_, b) = keygen();
        let f = dir.path().join("team.txt");
        std::fs::write(&f, format!("# the platform team\n{a}\n\n{b}\n")).unwrap();
        assert_eq!(recipients(&[f.display().to_string()]).unwrap().len(), 2);
    }

    #[test]
    fn the_identity_file_is_owner_only_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("me.key");
        keygen_to(&key).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&key).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(keygen_to(&key).is_err(), "an existing identity is never replaced");
    }
}
