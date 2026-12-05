//! Paths as people read them.
//!
//! On Windows `std::fs::canonicalize` returns the verbatim form, `\\?\C:\repo`. It is a correct
//! path, but it is not the one anyone typed, it does not prefix-match the `C:\repo\src\x.rs` a
//! transcript records, and it leaks into everything a user reads (the brief's header said
//! `\\?\C:\…`). [`canonical`] resolves a path the same way and then drops the verbatim prefix
//! where the plain form means the same thing.

use std::path::{Path, PathBuf};

/// Windows' classic path limit. A verbatim path at or past it needs the prefix to be opened.
const MAX_PATH: usize = 260;

/// `canonicalize`, without the `\\?\` prefix where it is not needed. Only a verbatim path that is
/// valid UTF-8 is rewritten; every other path is returned exactly as `canonicalize` gave it, so a
/// non-UTF-8 path is never made lossy.
pub fn canonical(p: &Path) -> std::io::Result<PathBuf> {
    let c = p.canonicalize()?;
    Ok(match c.to_str() {
        Some(s) if s.starts_with(r"\\?\") => PathBuf::from(simplify(s)),
        _ => c,
    })
}

/// The plain spelling of a verbatim Windows path: `\\?\C:\x` → `C:\x`, `\\?\UNC\srv\share\x` →
/// `\\srv\share\x`. Anything else — a Unix path, a verbatim path too long for the plain form, a
/// device or volume-GUID path — is returned unchanged. String-based, so it is the same function
/// (and is tested) on every platform.
pub fn simplify(p: &str) -> String {
    let plain = if let Some(rest) = p.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = p.strip_prefix(r"\\?\") {
        let b = rest.as_bytes();
        let drive = b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':';
        if !drive {
            return p.to_string(); // \\?\Volume{…}\ and other device paths have no plain form
        }
        rest.to_string()
    } else {
        return p.to_string();
    };
    // A reserved device name (`CON`, `NUL`, `COM1`, …) or a trailing dot/space means something
    // else without the prefix; keep the verbatim form for those.
    let odd = plain.split('\\').any(|c| {
        let stem = c.split('.').next().unwrap_or("").to_ascii_uppercase();
        let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.as_bytes()[3].is_ascii_digit());
        reserved || (!c.is_empty() && (c.ends_with('.') || c.ends_with(' ')) && c != "." && c != "..")
    });
    if odd || plain.len() >= MAX_PATH {
        return p.to_string();
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_verbatim_drive_path_reads_as_typed() {
        assert_eq!(simplify(r"\\?\C:\Users\me\repo"), r"C:\Users\me\repo");
        assert_eq!(simplify(r"\\?\UNC\srv\share\repo"), r"\\srv\share\repo");
    }

    #[test]
    fn paths_with_no_plain_form_keep_the_prefix() {
        let long = format!(r"\\?\C:\{}", "a".repeat(300));
        assert_eq!(simplify(&long), long);
        assert_eq!(simplify(r"\\?\C:\repo\NUL"), r"\\?\C:\repo\NUL");
        assert_eq!(simplify(r"\\?\C:\repo\com1.txt"), r"\\?\C:\repo\com1.txt");
        assert_eq!(simplify(r"\\?\C:\repo\trailing."), r"\\?\C:\repo\trailing.");
        let vol = r"\\?\Volume{0b1c}\repo";
        assert_eq!(simplify(vol), vol);
    }

    #[test]
    fn ordinary_paths_are_untouched() {
        assert_eq!(simplify("/home/me/repo"), "/home/me/repo");
        assert_eq!(simplify(r"C:\repo"), r"C:\repo");
        assert_eq!(simplify(r"\\srv\share"), r"\\srv\share");
        assert_eq!(simplify(r"C:\repo\console.rs"), r"C:\repo\console.rs");
    }

    #[cfg(unix)]
    #[test]
    fn a_non_utf8_path_comes_back_byte_for_byte() {
        use std::os::unix::ffi::OsStrExt;
        let d = tempfile::tempdir().unwrap();
        let name = std::ffi::OsStr::from_bytes(b"caf\xe9");
        let p = d.path().join(name);
        if std::fs::create_dir(&p).is_err() {
            return; // a filesystem that refuses non-UTF-8 names has nothing to lose
        }
        assert_eq!(canonical(&p).unwrap(), p.canonicalize().unwrap());
    }

    #[test]
    fn canonical_resolves_like_canonicalize_on_this_platform() {
        let d = tempfile::tempdir().unwrap();
        let c = canonical(d.path()).unwrap();
        assert!(c.is_absolute());
        assert!(!c.to_string_lossy().starts_with(r"\\?\"));
    }
}
