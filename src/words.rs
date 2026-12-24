//! What loadmaster says: lines on stderr, and the words its commands share.

use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::queue::JobId;

/// Writes a line to stderr, ignoring errors: `eprintln!` would panic if stderr
/// is a closed pipe (e.g. `loadmaster run test 2>&1 | head -1`).
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

/// [`say!`] for a line that only informs (a job started, waits, ended),
/// which `LOADMASTER_QUIET` leaves out; what asks for action is always said.
macro_rules! tell {
    ($($arg:tt)*) => {{
        if !crate::words::quiet() {
            crate::words::say!($($arg)*);
        }
    }};
}

pub(crate) use {say, tell};

/// Set (not empty, not `0`): `run` says only what asks for action
/// (warnings, errors, giving up, `next:`), so the task's stderr passes
/// through as it is.
const QUIET_ENV: &str = "LOADMASTER_QUIET";

pub fn quiet() -> bool {
    static QUIET: OnceLock<bool> = OnceLock::new();
    *QUIET.get_or_init(|| env::var_os(QUIET_ENV).is_some_and(|v| !v.is_empty() && v != "0"))
}

/// "#42 `test`".
pub fn who(id: JobId, task: &str) -> String {
    format!("#{id} `{task}`")
}

/// `path` with the home directory as `~`: shorter, for an agent's context.
pub fn tilde(path: &Path) -> String {
    let home = env::var_os("HOME").map(PathBuf::from);
    match home
        .as_deref()
        .and_then(|home| path.strip_prefix(home).ok())
    {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

pub fn print(text: &str) {
    // Ignore EPIPE (e.g. `loadmaster status | head`).
    let _ = io::stdout().lock().write_all(text.as_bytes());
}

pub fn format_ahead(ahead: u32) -> String {
    match ahead {
        0 => "next in line".to_owned(),
        1 => "1 job ahead".to_owned(),
        n => format!("{n} jobs ahead"),
    }
}

pub fn display_command(cmd: &[String], args: &[String]) -> String {
    cmd.iter()
        .chain(args)
        .map(|arg| {
            let plain = !arg.is_empty()
                && arg
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./=:,@%+".contains(c));
            if plain {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}
