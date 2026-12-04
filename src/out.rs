//! Human stdout that survives a reader walking away.
//!
//! Rust sets `SIGPIPE` to `SIG_IGN` before `main`, so a write to a pipe whose reader has
//! gone (`lore intent status | head -3`, `lore context | less` quit early) returns `EPIPE`
//! instead of killing the process — and `println!` turns that error into a **panic with a
//! backtrace**, which reads like a crash in loregraph rather than the ordinary closed pipe
//! it is. Piping CLI output into `head` is not an error, and must not look like one.
//!
//! The other fix — restoring the default `SIGPIPE` disposition with
//! `libc::signal(SIGPIPE, SIG_DFL)` — is not available here: `libc` is a C-bindings crate,
//! and the **default build invariant is ZERO ML / network / C deps** (`PLAN.md` §7, the
//! header of `Cargo.toml`). One ergonomic wart is not worth spending that posture on, so
//! the write error is handled instead.
//!
//! So: [`outln!`] writes through a locked [`std::io::stdout`] and *classifies* the error
//! rather than panicking on it. The first `BrokenPipe` latches this module closed — every
//! later write is a cheap no-op, and `main` exits **0**, silently. Any other stdout error is
//! reported once on stderr and exits non-zero, which is what the panic used to mean.
//!
//! Scope: **human** output only. `lore mcp`'s stdout is the JSON-RPC transport (rmcp owns
//! the handle over tokio's `io-std`), and `lore export`'s stdout is a bundle written
//! straight to a `BufWriter` — neither goes through here. `main` still folds a `BrokenPipe`
//! surfacing from those paths into a clean exit via [`is_broken_pipe`].

use std::fmt::Arguments;
use std::io::{self, ErrorKind, Write};
use std::sync::atomic::{AtomicU8, Ordering};

/// stdout is still taking bytes.
const OPEN: u8 = 0;
/// The reader closed the pipe (`EPIPE`). Not an error: stop writing, exit 0.
const PIPE_CLOSED: u8 = 1;
/// stdout failed for some other reason, already reported on stderr. Exit non-zero.
const FAILED: u8 = 2;

/// Process-wide, because stdout is: once the reader is gone it is gone for every call site.
static STATE: AtomicU8 = AtomicU8::new(OPEN);

/// True once a write hit `BrokenPipe` — the reader (`head`, a quit `less`) went away.
///
/// Callers doing expensive work per line can check this to stop early; nothing has to.
pub fn pipe_closed() -> bool {
    STATE.load(Ordering::Relaxed) == PIPE_CLOSED
}

/// True if stdout failed for a reason that is *not* a closed pipe (already reported).
pub fn failed() -> bool {
    STATE.load(Ordering::Relaxed) == FAILED
}

fn open() -> bool {
    STATE.load(Ordering::Relaxed) == OPEN
}

/// Write `args` (plus a newline when `newline`) to `w`, reporting the state it leaves stdout
/// in. Pure in the state it touches, so the closed-pipe path is testable without a pipe.
fn classify<W: Write>(w: &mut W, args: Arguments<'_>, newline: bool) -> Result<(), io::Error> {
    w.write_fmt(args)?;
    if newline {
        w.write_all(b"\n")?;
    }
    Ok(())
}

/// Record how a stdout write failed, reporting a genuine failure (not a closed pipe) once.
fn latch(e: &io::Error) {
    if e.kind() == ErrorKind::BrokenPipe {
        STATE.store(PIPE_CLOSED, Ordering::Relaxed);
        return;
    }
    if STATE.swap(FAILED, Ordering::Relaxed) == OPEN {
        eprintln!("error: writing to stdout: {e}");
    }
}

/// The body of [`outln!`] — not called directly.
#[doc(hidden)]
pub fn write_args(args: Arguments<'_>, newline: bool) {
    if !open() {
        return;
    }
    let stdout = io::stdout();
    let mut w = stdout.lock();
    if let Err(e) = classify(&mut w, args, newline) {
        latch(&e);
    }
}

/// Write `s` with no trailing newline — the `print!` twin of [`outln!`], for content that
/// already carries its own line breaks (the `--format md` continuity brief).
pub fn write_str(s: &str) {
    write_args(format_args!("{s}"), false);
}

/// Flush stdout, classifying a late `EPIPE` the same way a write would.
///
/// `io::Stdout` is line-buffered, so this is usually a no-op; it matters for the tail of a
/// [`write_str`] that ended mid-line.
pub fn flush() {
    if !open() {
        return;
    }
    if let Err(e) = io::stdout().flush() {
        latch(&e);
    }
}

/// Is `err` (or anything it wraps) a closed pipe?
///
/// For the stdout paths that do **not** go through this module — `lore export`'s bundle
/// writer — whose `EPIPE` arrives as an ordinary error to be folded into a clean exit.
pub fn is_broken_pipe(err: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(err), |e| e.source()).any(|e| {
        e.downcast_ref::<io::Error>()
            .is_some_and(|io| io.kind() == ErrorKind::BrokenPipe)
    })
}

/// `println!` that treats a closed reader as a closed reader instead of a crash.
///
/// Drop-in for `println!` on every human-output path in the binary. See the module docs for
/// why this exists rather than a `SIGPIPE` reset.
#[macro_export]
macro_rules! outln {
    () => { $crate::out::write_args(::core::format_args!(""), true) };
    ($($arg:tt)*) => { $crate::out::write_args(::core::format_args!($($arg)*), true) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A writer that fails every write with a chosen kind — stands in for a pipe whose
    /// reader has exited.
    struct Broken(ErrorKind);

    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(self.0, "stand-in"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(self.0, "stand-in"))
        }
    }

    #[test]
    fn a_closed_reader_is_an_error_not_a_panic() {
        // The regression: this used to be a panic inside `println!`.
        let e = classify(&mut Broken(ErrorKind::BrokenPipe), format_args!("line"), true)
            .expect_err("a closed pipe must surface as an error");
        assert_eq!(e.kind(), ErrorKind::BrokenPipe);
    }

    #[test]
    fn other_stdout_failures_stay_distinguishable() {
        let e = classify(&mut Broken(ErrorKind::PermissionDenied), format_args!("x"), true)
            .expect_err("a failing writer must surface as an error");
        assert_ne!(e.kind(), ErrorKind::BrokenPipe, "must not be mistaken for a closed pipe");
    }

    #[test]
    fn a_working_writer_gets_the_bytes_and_the_newline() {
        let mut buf = Vec::new();
        classify(&mut buf, format_args!("a{}c", "b"), true).expect("in-memory write");
        classify(&mut buf, format_args!("tail"), false).expect("in-memory write");
        assert_eq!(String::from_utf8(buf).expect("utf8"), "abc\ntail");
    }

    #[test]
    fn broken_pipe_is_found_through_a_wrapped_error() {
        let wrapped = anyhow::Error::new(io::Error::new(ErrorKind::BrokenPipe, "epipe"))
            .context("exporting the bundle");
        assert!(is_broken_pipe(wrapped.as_ref()));

        let other = anyhow::Error::new(io::Error::new(ErrorKind::NotFound, "nope"))
            .context("opening the store");
        assert!(!is_broken_pipe(other.as_ref()));
    }
}
