//! Writing to stdout and stderr when nobody may be reading any more, as after
//! `| head`. The standard macros panic then, wherever the command had got to: a
//! remote start stopped between naming its session and hearing of it. These take
//! their place in the whole crate and only remember it, so a command goes on to
//! its end and its exit code is its own.

use std::fmt::Arguments;
use std::io::{ErrorKind, Write};
use std::sync::OnceLock;

/// Why stdout takes no more, from the first write that failed.
static STDOUT: OnceLock<ErrorKind> = OnceLock::new();

pub fn stdout_line(line: Arguments) {
    if STDOUT.get().is_none()
        && let Err(e) = writeln!(std::io::stdout(), "{line}")
    {
        let _ = STDOUT.set(e.kind());
    }
}

pub fn stderr_line(line: Arguments) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// Why the result did not arrive, other than that its reader left: a full disk,
/// which a caller who kept the file has to hear of.
pub fn undelivered() -> Option<ErrorKind> {
    STDOUT.get().copied().filter(|k| *k != ErrorKind::BrokenPipe)
}

macro_rules! println {
    ($($line:tt)*) => { $crate::out::stdout_line(format_args!($($line)*)) };
}

macro_rules! eprintln {
    ($($line:tt)*) => { $crate::out::stderr_line(format_args!($($line)*)) };
}
