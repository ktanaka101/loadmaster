//! What loadmaster says: lines on stderr, and the words its commands share.

use std::collections::BTreeMap;
use std::env;
use std::fmt::{self, Display};
use std::io::{self, Write};
use std::path::Path;
use std::sync::OnceLock;

use crate::config;
use crate::queue::JobId;

/// Says a line on stderr.
macro_rules! say {
    ($($arg:tt)*) => {
        crate::words::say_line(format_args!($($arg)*))
    };
}

/// [`say!`] for a line that only informs (a job started, waits, ended),
/// which `LOADMASTER_QUIET` leaves out; what asks for action is always said.
macro_rules! tell {
    ($($arg:tt)*) => {
        if !crate::words::quiet() {
            crate::words::say!($($arg)*);
        }
    };
}

pub(crate) use {say, tell};

pub fn say_line(line: fmt::Arguments) {
    // In one write, to stay whole among what the task writes; and `eprintln!`
    // would panic where stderr is a closed pipe.
    let _ = io::stderr().write_all(format!("loadmaster: {line}\n").as_bytes());
}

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
    let home = config::home();
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

pub fn print(text: &str) {
    // Ignore EPIPE (e.g. `loadmaster status | head`).
    let _ = io::stdout().lock().write_all(text.as_bytes());
}

/// "a", "a and b", "a, b and c".
pub fn join_and(parts: impl IntoIterator<Item = String>) -> String {
    let mut parts: Vec<String> = parts.into_iter().collect();
    match parts.pop() {
        None => String::new(),
        Some(last) if parts.is_empty() => last,
        Some(last) => format!("{} and {last}", parts.join(", ")),
    }
}

/// "a, b, c and 2 more".
pub fn join_few(parts: impl IntoIterator<Item = String>) -> String {
    const SHOWN: usize = 3;
    let mut parts = parts.into_iter();
    let mut shown: Vec<String> = parts.by_ref().take(SHOWN).collect();
    let more = parts.count();
    if more > 0 {
        shown.push(format!("{more} more"));
    }
    join_and(shown)
}

pub fn format_ahead(ahead: usize) -> String {
    match ahead {
        0 => "next in line".to_owned(),
        n => format!("{} ahead", count(n, "job")),
    }
}

/// "1 core", "3 cores".
pub fn count(n: impl Display + PartialEq + From<u8>, what: &str) -> String {
    let s = if n == 1.into() { "" } else { "s" };
    format!("{n} {what}{s}")
}

/// "db=1,gpu=2".
pub fn format_uses(uses: &BTreeMap<String, impl Display>) -> String {
    if uses.is_empty() {
        return "-".to_owned();
    }
    let uses = uses.iter().map(|(name, amount)| format!("{name}={amount}"));
    uses.collect::<Vec<_>>().join(",")
}

/// Its first column to the left, and the others to the right.
pub fn table(rows: &[Vec<String>]) -> String {
    let columns = rows.first().map_or(0, Vec::len);
    let width = |at: usize| rows.iter().map(|row| row[at].chars().count()).max();
    let widths: Vec<usize> = (0..columns).filter_map(width).collect();
    let mut out = String::new();
    for row in rows {
        for (at, (cell, width)) in row.iter().zip(&widths).enumerate() {
            out += &match at {
                0 => format!("{cell:<width$}"),
                _ => format!("  {cell:>width$}"),
            };
        }
        out += "\n";
    }
    out
}

/// As one could type it in a shell.
pub fn display_command(words: &[String]) -> String {
    let quoted = words.iter().map(|word| {
        let plain = |c: char| c.is_ascii_alphanumeric() || "-_./=:,@%+".contains(c);
        if !word.is_empty() && word.chars().all(plain) {
            word.clone()
        } else {
            format!("'{}'", word.replace('\'', r"'\''"))
        }
    });
    quoted.collect::<Vec<_>>().join(" ")
}
