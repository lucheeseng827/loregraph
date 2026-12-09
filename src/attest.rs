//! **Signed evidence** — a detached attestation over a bundle (`STRATEGY-2026-2029.md` C4).
//!
//! A bundle (`crate::bundle`) is a portable graph. An *attestation* is a small, separate document
//! saying "the holder of this key asserts that these exact bytes are what they exported, at this
//! time". It is what turns a file you were emailed into something a compliance reviewer can act on.
//!
//! ## Two different questions, routinely conflated
//!
//! **"Are these the bytes that were signed?"** is what the signature answers. It covers the whole
//! file, timestamp and all.
//!
//! **"Can I re-derive this from the source graph?"** is a different question, and the answer is
//! *the body, yes; the file, no* — the manifest carries `created_ms`, which legitimately moves, and
//! `bundle`'s determinism test compares bodies for exactly that reason. So an auditor who re-exports
//! gets an identical record stream and a different first line.
//!
//! Both matter and neither substitutes for the other. A signature over re-derivable bytes would not
//! pin *when* the claim was made; a re-derivation without a signature would not say *who* claimed
//! it. The attestation records both digests so a reviewer can check either without re-reading the
//! whole file: [`Attestation::digest`] over everything, [`Attestation::body_digest`] over the part
//! that is reproducible.
//!
//! ## The verifier runs without us
//!
//! Verification lives **here**, in the Apache crate, behind a cargo feature — never behind a
//! licence. The requirement is that the verifier run with no network and no commercial component at
//! all, because an artifact only the vendor can check is not evidence, and an auditor should not need
//! our permission to disbelieve us.
//!
//! The feature exists because of gate 9 (*"compliance never degrades the free tool"*): a local
//! single-user install should not carry a signature library it never calls. `ed25519-dalek` is pure
//! Rust (curve25519, no C), so enabling it keeps the air-gap promise intact.

use serde::{Deserialize, Serialize};

/// The attestation document format. Bump on a breaking change; a reader refuses what it does not
/// know rather than guessing.
pub const ATTESTATION_FORMAT: u32 = 1;

/// The only signature algorithm this version defines.
pub const ALG_ED25519: &str = "ed25519";

/// A detached attestation over a bundle.
///
/// Detached on purpose: the bundle's bytes are untouched, so a reader that has never heard of
/// attestations still imports it, and a bundle can be signed after the fact — by a second party, or
/// by more than one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attestation {
    /// Always `"attestation"`, so a file that is not one is refused rather than misread.
    pub kind: String,
    pub attestation_format: u32,
    /// Signature algorithm. Only [`ALG_ED25519`] is defined; anything else is refused rather than
    /// ignored, because an unknown algorithm silently skipped is a signature check that passes.
    pub algorithm: String,
    /// `blake3` over the **whole** bundle file, hex. What the signature covers.
    pub digest: String,
    /// `blake3` over the bundle **body** — everything after the manifest line — hex.
    ///
    /// Recorded so a reviewer can answer "does my re-export match?" without the manifest's
    /// `created_ms` getting in the way. It is inside the signed digest, so it cannot be altered
    /// independently.
    pub body_digest: String,
    /// The public key, hex. Present so a reader can see *which* key signed without a keyring — but
    /// a verifier must still be told which key it expects, or it is only checking that the file is
    /// internally consistent.
    pub public_key: String,
    /// Detached signature over `digest`'s bytes, hex.
    pub signature: String,
    /// When the attestation was made. Informational and **not signed**: the signature covers the
    /// bundle digest only, so this field (like `signer`) can be changed without invalidating it.
    /// Even signed it would be the signer's claim; when an attestation was made is established
    /// only by an independent anchor (a transparency log, a trusted timestamp).
    pub signed_ms: i64,
    /// Free-form: who signed, and under what authority. Never inferred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signer: Option<String>,
}

/// Why an attestation was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invalid {
    /// The file is not an attestation document at all.
    Malformed(String),
    /// A format or algorithm this build does not know. Refused rather than skipped.
    Unsupported(String),
    /// The bundle's bytes do not hash to what the attestation says.
    DigestMismatch { expected: String, found: String },
    /// The body's bytes do not hash to what the attestation says — the record stream was altered
    /// even though the whole-file digest was made to agree.
    BodyDigestMismatch { expected: String, found: String },
    /// The signature is not valid for this digest under this key.
    BadSignature,
    /// The signature is valid, but under a different key than the caller required.
    WrongKey { expected: String, found: String },
}

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Invalid::Malformed(why) => write!(f, "not an attestation: {why}"),
            Invalid::Unsupported(what) => write!(f, "unsupported {what}"),
            Invalid::DigestMismatch { expected, found } => write!(
                f,
                "the bundle does not match the attestation — signed {expected}, got {found}"
            ),
            Invalid::BodyDigestMismatch { expected, found } => write!(
                f,
                "the bundle's records were altered — signed body {expected}, got {found}"
            ),
            Invalid::BadSignature => write!(f, "the signature is not valid for these bytes"),
            Invalid::WrongKey { expected, found } => {
                write!(f, "signed by {found}, but {expected} was required")
            }
        }
    }
}

impl std::error::Error for Invalid {}

/// What a passing check establishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    /// The key that signed, hex.
    pub public_key: String,
    pub signed_ms: i64,
    pub signer: Option<String>,
    /// The body digest, so a caller can compare a re-export without re-reading the attestation.
    pub body_digest: String,
}

/// `blake3` over the whole bundle, hex. Needs no signature support, so it is always available.
pub fn digest(bundle: &[u8]) -> String {
    blake3::hash(bundle).to_hex().to_string()
}

/// `blake3` over the bundle **body** — everything after the first line — hex.
///
/// Splits on the first `\n`. A bundle with no newline at all has no body, which hashes as empty
/// rather than as the manifest a second time: two different things must not collide.
pub fn body_digest(bundle: &[u8]) -> String {
    let body = match bundle.iter().position(|b| *b == b'\n') {
        Some(at) => &bundle[at + 1..],
        None => &[],
    };
    blake3::hash(body).to_hex().to_string()
}

// Both helpers serve the signature path only: a build without `attest` verifies digests and has
// no key or signature bytes to decode.
#[cfg(feature = "attest")]
fn unhex(s: &str) -> Option<Vec<u8>> {
    // Decoded over bytes, not by slicing the `&str`. `&s[i..i + 2]` panics when the index is not a
    // char boundary, and these strings come out of an attacker-supplied JSON document: a `public_key`
    // of "aéb" is four bytes, passes the even-length check, and splits a multi-byte char. A panic
    // there would exit 101, which says neither "refused" (1) nor "could not check" (2).
    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    // Digits checked by hand rather than through `from_str_radix`, which accepts a leading `+`: it
    // would decode "+f" as 15, so a string that is not hex at all could still produce key bytes.
    fn nibble(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    bytes.chunks_exact(2).map(|pair| Some(nibble(pair[0])? << 4 | nibble(pair[1])?)).collect()
}

#[cfg(feature = "attest")]
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Structural checks that need no crypto: the shape, the format, the algorithm, both digests.
///
/// Separated from the signature check so that the digest comparison — the part that catches an
/// edited bundle — is available in a build without `attest`, and so the signature path has one job.
fn check_shape(att: &Attestation, bundle: &[u8]) -> Result<(), Invalid> {
    if att.kind != "attestation" {
        return Err(Invalid::Malformed(format!("kind is {:?}", att.kind)));
    }
    if att.attestation_format != ATTESTATION_FORMAT {
        return Err(Invalid::Unsupported(format!(
            "attestation_format {} (this build knows {ATTESTATION_FORMAT})",
            att.attestation_format
        )));
    }
    if att.algorithm != ALG_ED25519 {
        return Err(Invalid::Unsupported(format!("algorithm {:?}", att.algorithm)));
    }
    let found = digest(bundle);
    if found != att.digest {
        return Err(Invalid::DigestMismatch { expected: att.digest.clone(), found });
    }
    // Checked as well as the whole-file digest, not instead: they are different claims, and an
    // attacker who rewrote records *and* fixed the outer digest would still have to match this one.
    let found = body_digest(bundle);
    if found != att.body_digest {
        return Err(Invalid::BodyDigestMismatch { expected: att.body_digest.clone(), found });
    }
    Ok(())
}

/// Parse an attestation document.
pub fn parse(json: &str) -> Result<Attestation, Invalid> {
    serde_json::from_str(json).map_err(|e| Invalid::Malformed(e.to_string()))
}

/// Verify `att` against `bundle`, requiring the signer to be `expect_key` when one is given.
///
/// **Pass `expect_key`.** Without it this establishes only that the file is internally consistent —
/// that whoever produced it also produced a matching signature — which anyone can do for any bytes
/// with a key they generated a moment ago. The key is the whole trust anchor; the attestation
/// carrying its own public key is a convenience for *identifying* it, never a substitute for
/// knowing which one you trust.
#[cfg(feature = "attest")]
pub fn verify(bundle: &[u8], att: &Attestation, expect_key: Option<&str>) -> Result<Verified, Invalid> {
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};

    check_shape(att, bundle)?;

    if let Some(want) = expect_key {
        if !want.eq_ignore_ascii_case(&att.public_key) {
            return Err(Invalid::WrongKey {
                expected: want.to_string(),
                found: att.public_key.clone(),
            });
        }
    }

    let key_bytes: [u8; 32] = unhex(&att.public_key)
        .and_then(|v| v.try_into().ok())
        .ok_or_else(|| Invalid::Malformed("public_key is not 32 hex-encoded bytes".into()))?;
    let sig_bytes: [u8; 64] = unhex(&att.signature)
        .and_then(|v| v.try_into().ok())
        .ok_or_else(|| Invalid::Malformed("signature is not 64 hex-encoded bytes".into()))?;

    let vk = VerifyingKey::from_bytes(&key_bytes).map_err(|_| Invalid::BadSignature)?;
    vk.verify(att.digest.as_bytes(), &Signature::from_bytes(&sig_bytes))
        .map_err(|_| Invalid::BadSignature)?;

    Ok(Verified {
        public_key: att.public_key.clone(),
        signed_ms: att.signed_ms,
        signer: att.signer.clone(),
        body_digest: att.body_digest.clone(),
    })
}

/// The digest half of [`verify`], available with no signature support compiled in.
///
/// Answers "are these the bytes the attestation describes?" but **not** "did anyone vouch for
/// them" — an attacker who rewrites a bundle can rewrite its attestation's digests too. Useful for
/// spotting corruption in transit; not a security check. Named so that cannot be misread.
pub fn check_digests_only(bundle: &[u8], att: &Attestation) -> Result<(), Invalid> {
    check_shape(att, bundle)
}

/// Sign `bundle` with `signing_key` (32 raw bytes), producing a detached attestation.
///
/// Signing lives here alongside verification, and that is a decision worth stating. `MONETIZATION.md`
/// §1 is titled *"our beachhead cannot buy our product"* — the air-gapped, regulated shop this
/// project targets. Putting the signer behind the paid crate would mean that buyer cannot attest to
/// their **own** graph without a licence, which contradicts the segment the plan is aimed at. What
/// the paid layer sells is the managed key, the issuance and rotation discipline, and the
/// auditor-ready evidence pack around this — not the ed25519 call.
#[cfg(feature = "attest")]
pub fn sign(
    bundle: &[u8],
    signing_key: &[u8; 32],
    signer: Option<String>,
    signed_ms: i64,
) -> Attestation {
    use ed25519_dalek::{Signer, SigningKey};

    let sk = SigningKey::from_bytes(signing_key);
    let digest = digest(bundle);
    // The signature covers the *digest's hex text*, not the raw bundle: it keeps the signed message
    // small and fixed-length, and the digest is what an attestation transports anyway. Both digests
    // are inside the document, and the document's `digest` field is the signed message, so neither
    // can be altered without breaking the signature.
    let signature = sk.sign(digest.as_bytes());
    Attestation {
        kind: "attestation".into(),
        attestation_format: ATTESTATION_FORMAT,
        algorithm: ALG_ED25519.into(),
        digest,
        body_digest: body_digest(bundle),
        public_key: hex(&sk.verifying_key().to_bytes()),
        signature: hex(&signature.to_bytes()),
        signed_ms,
        signer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUNDLE: &[u8] = b"{\"kind\":\"manifest\",\"created_ms\":7}\n{\"kind\":\"node\"}\n";

    #[test]
    fn the_body_digest_skips_the_manifest_line() {
        // The manifest carries `created_ms`, so the whole-file digest moves between exports of an
        // unchanged graph while the body digest does not. That is the point of carrying both.
        let a = BUNDLE;
        let b: &[u8] = b"{\"kind\":\"manifest\",\"created_ms\":9}\n{\"kind\":\"node\"}\n";
        assert_ne!(digest(a), digest(b), "a different timestamp is a different file");
        assert_eq!(body_digest(a), body_digest(b), "the record stream is unchanged");
    }

    #[test]
    fn a_bundle_with_no_newline_has_an_empty_body_not_a_repeated_manifest() {
        // Two different things must not collide: "manifest only" and "manifest plus a body that
        // happens to equal it" have to hash differently.
        let only = b"{\"kind\":\"manifest\"}";
        assert_eq!(body_digest(only), blake3::hash(b"").to_hex().to_string());
        assert_ne!(body_digest(only), digest(only));
    }

    #[cfg(feature = "attest")]
    mod signed {
        use super::*;

        fn key() -> [u8; 32] {
            [42u8; 32]
        }

        #[test]
        fn a_signed_bundle_verifies_and_names_its_signer() {
            let att = sign(BUNDLE, &key(), Some("acme compliance".into()), 1_700_000_000_000);
            let v = verify(BUNDLE, &att, None).expect("its own signature must verify");
            assert_eq!(v.signer.as_deref(), Some("acme compliance"));
            assert_eq!(v.signed_ms, 1_700_000_000_000);
            assert_eq!(v.body_digest, body_digest(BUNDLE));
            assert_eq!(att.algorithm, ALG_ED25519);
        }

        #[test]
        fn a_non_ascii_key_is_refused_rather_than_a_panic() {
            // The regression: `unhex` sliced the `&str` by byte index, which panics when the index
            // lands inside a multi-byte char. These fields come out of a JSON document someone else
            // wrote, so "aéb" — four bytes, even length, a split char — aborted the process. Exit 101
            // says neither "refused" (1) nor "could not check" (2), so the contract went with it.
            let signed = sign(BUNDLE, &key(), None, 0);
            for bad in ["aéb", "é", "ff€", "\u{7f}\u{80}"] {
                let att = Attestation { public_key: bad.to_string(), ..signed.clone() };
                assert!(
                    matches!(verify(BUNDLE, &att, None), Err(Invalid::Malformed(_))),
                    "a public_key of {bad:?} must be refused as malformed"
                );
                let att = Attestation { signature: bad.to_string(), ..signed.clone() };
                assert!(
                    matches!(verify(BUNDLE, &att, None), Err(Invalid::Malformed(_))),
                    "a signature of {bad:?} must be refused as malformed"
                );
            }
        }

        #[test]
        fn a_plus_sign_is_not_a_hex_digit() {
            // `u8::from_str_radix("+f", 16)` is `Ok(15)`, so decoding pair-by-pair through it let a
            // string that is not hex at all produce key bytes.
            assert_eq!(unhex("+f"), None);
            assert_eq!(unhex("0x"), None);
            assert_eq!(unhex("ff"), Some(vec![0xff]));
            assert_eq!(unhex("FF"), Some(vec![0xff]));
            assert_eq!(unhex("f"), None, "an odd length is not a byte string");
        }

        #[test]
        fn an_edited_bundle_is_refused() {
            let att = sign(BUNDLE, &key(), None, 0);
            let tampered: &[u8] = b"{\"kind\":\"manifest\",\"created_ms\":7}\n{\"kind\":\"node\",\"evil\":1}\n";
            match verify(tampered, &att, None) {
                Err(Invalid::DigestMismatch { .. }) => {}
                other => panic!("an edited bundle must not verify: {other:?}"),
            }
        }

        #[test]
        fn rewriting_the_digest_to_match_still_fails_on_the_signature() {
            // The obvious forgery: edit the bundle, then edit the attestation's digests so they
            // agree. The signature is over the digest text, so it no longer matches.
            let att = sign(BUNDLE, &key(), None, 0);
            let tampered: &[u8] = b"{\"kind\":\"manifest\",\"created_ms\":7}\n{\"kind\":\"node\",\"evil\":1}\n";
            let forged = Attestation {
                digest: digest(tampered),
                body_digest: body_digest(tampered),
                ..att
            };
            assert_eq!(verify(tampered, &forged, None), Err(Invalid::BadSignature));
        }

        #[test]
        fn a_signature_from_another_key_is_refused_when_a_key_is_required() {
            let mine = sign(BUNDLE, &key(), None, 0);
            let theirs = sign(BUNDLE, &[7u8; 32], None, 0);

            // Both are internally consistent, which is exactly why `expect_key` matters: anyone can
            // sign any bytes with a key they made a moment ago.
            assert!(verify(BUNDLE, &theirs, None).is_ok());

            match verify(BUNDLE, &theirs, Some(&mine.public_key)) {
                Err(Invalid::WrongKey { .. }) => {}
                other => panic!("a foreign key must be refused when one was required: {other:?}"),
            }
            assert!(verify(BUNDLE, &mine, Some(&mine.public_key)).is_ok());
            // Hex case must not decide trust.
            assert!(verify(BUNDLE, &mine, Some(&mine.public_key.to_uppercase())).is_ok());
        }

        #[test]
        fn an_unknown_algorithm_or_format_is_refused_not_skipped() {
            // A check that silently passes on something it does not understand is worse than none.
            let att = sign(BUNDLE, &key(), None, 0);
            let alg = Attestation { algorithm: "rsa-pkcs1".into(), ..att.clone() };
            assert!(matches!(verify(BUNDLE, &alg, None), Err(Invalid::Unsupported(_))));
            let fmt = Attestation { attestation_format: 99, ..att };
            assert!(matches!(verify(BUNDLE, &fmt, None), Err(Invalid::Unsupported(_))));
        }

        #[test]
        fn the_attestation_round_trips_as_json() {
            // It travels beside the bundle as a file, so the document itself has to survive a write
            // and a read by something that is not this build.
            let att = sign(BUNDLE, &key(), Some("acme".into()), 42);
            let text = serde_json::to_string(&att).unwrap();
            assert_eq!(parse(&text).unwrap(), att);
            assert!(matches!(parse("not json"), Err(Invalid::Malformed(_))));
            assert!(matches!(parse("{\"kind\":\"bundle\"}"), Err(Invalid::Malformed(_))));
        }

        #[test]
        fn a_body_rewrite_that_preserves_the_whole_file_digest_is_still_caught() {
            // Contrived, but it is why both digests are checked rather than one: they are separate
            // claims, and an attacker who satisfies the outer one still has to satisfy this.
            let att = sign(BUNDLE, &key(), None, 0);
            let forged = Attestation { body_digest: blake3::hash(b"other").to_hex().to_string(), ..att };
            match check_digests_only(BUNDLE, &forged) {
                Err(Invalid::BodyDigestMismatch { .. }) => {}
                other => panic!("{other:?}"),
            }
        }
    }
}
