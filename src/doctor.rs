//! `loadmaster doctor`: whether loadmaster works for the agents of this
//! machine, and what to change where it does not. Each finding is as sure as
//! what it rests on: what this process could or could not do is a problem;
//! what an agent tool's settings files suggest is a note, since settings
//! have layers (managed, project, local, command line) and defaults that a
//! file does not show.

use std::env;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

use crate::config::{self, MachineConfig, RepoConfig};
use crate::error::{Error, Result};
use crate::queue::{self, QUEUE_DB_FILE, other_queues};
use crate::run::max_wait_from_env;
use crate::words::{print, tilde};

#[derive(clap::Args)]
pub struct Args {
    /// Print the findings as JSON, for tools
    #[arg(long)]
    json: bool,
}

pub fn run(args: Args) -> Result<i32> {
    let mut findings = Vec::new();
    let home = env::var_os("HOME").map(PathBuf::from);
    findings.push(binary());
    let cwd = env::current_dir().map_err(|e| Error::io("cannot read the current directory", e))?;
    let repo = repo(&cwd, &mut findings);
    findings.push(match MachineConfig::load() {
        Ok(machine) => ok(
            "machine config",
            format!(
                "capacity {} cores ({})",
                machine.capacity, machine.capacity_source
            ),
        ),
        Err(e) => problem("machine config", e.to_string(), e.next()),
    });
    let max_wait = match max_wait_from_env() {
        Ok(max_wait) => max_wait,
        Err(e) => {
            findings.push(problem("LOADMASTER_MAX_WAIT", e.to_string(), e.next()));
            None
        }
    };
    match config::state_dir() {
        Ok(dir) => {
            findings.push(writable(&dir));
            findings.extend(queue_file(&dir));
            if let Some(others) = other_queues(&dir) {
                findings.push(note("other queues", others, None));
            }
            let root = repo.as_ref().map(|r| r.dir().to_owned());
            findings.extend(claude_code(
                &claude_settings(home.as_deref(), root.as_deref()),
                &dir,
                home.as_deref(),
                max_wait,
            ));
            let config = codex_config(home.as_deref());
            findings.extend(codex(
                config
                    .as_ref()
                    .map(|(path, text)| (path.as_path(), text.as_str())),
                &dir,
                home.as_deref(),
            ));
        }
        Err(e) => findings.push(problem("state directory", e.to_string(), e.next())),
    }
    if let Some(repo) = &repo {
        let files: Vec<(PathBuf, String)> = ["AGENTS.md", "CLAUDE.md"]
            .iter()
            .map(|name| repo.dir().join(name))
            .filter_map(|path| Some((path.clone(), fs::read_to_string(&path).ok()?)))
            .collect();
        let entry_points: Vec<(PathBuf, String)> = ENTRY_POINTS
            .iter()
            .map(|name| repo.dir().join(name))
            .filter_map(|path| Some((path.clone(), fs::read_to_string(&path).ok()?)))
            .collect();
        findings.push(instructions(repo.dir(), &files, routed(&entry_points)));
    }
    findings.sort_by_key(|f| f.level);
    let problems = findings
        .iter()
        .filter(|f| f.level == Level::Problem)
        .count();
    if args.json {
        let value = serde_json::json!({
            "problems": problems,
            "findings": findings.iter().map(|f| serde_json::json!({
                "level": f.level.word(),
                "check": f.check,
                "message": f.message,
                "fix": f.fix,
            })).collect::<Vec<_>>(),
        });
        print(&format!("{value:#}\n"));
    } else {
        let mut out = "loadmaster doctor: whether loadmaster works for agents here. It changes \
                       no settings and no jobs: it creates and removes a file in the state \
                       directory, to see whether this process may write there, and reading the \
                       queue files of 0.11 and before may fold their logs into them, as every \
                       loadmaster that reads them does.\n\n"
            .to_owned();
        for finding in &findings {
            out += &format!(
                "{}: {}: {}\n",
                finding.level.word(),
                finding.check,
                finding.message
            );
            if let Some(fix) = &finding.fix {
                out += &format!("  fix: {fix}\n");
            }
        }
        print(&out);
    }
    Ok(if problems > 0 { 1 } else { 0 })
}

fn ok(check: &'static str, message: impl Into<String>) -> Finding {
    found(Level::Ok, check, message, None)
}

fn note(check: &'static str, message: impl Into<String>, fix: Option<String>) -> Finding {
    found(Level::Note, check, message, fix)
}

fn problem(check: &'static str, message: impl Into<String>, fix: Option<String>) -> Finding {
    found(Level::Problem, check, message, fix)
}

fn found(
    level: Level,
    check: &'static str,
    message: impl Into<String>,
    fix: Option<String>,
) -> Finding {
    Finding {
        level,
        check,
        message: message.into(),
        fix,
    }
}

/// This binary, and whether `loadmaster` on PATH is the same one.
fn binary() -> Finding {
    let version = env!("CARGO_PKG_VERSION");
    let this = env::current_exe()
        .ok()
        .and_then(|p| fs::canonicalize(p).ok());
    let on_path = env::var_os("PATH").and_then(|path| {
        env::split_paths(&path)
            .map(|dir| dir.join("loadmaster"))
            .find(|candidate| candidate.is_file())
    });
    let resolved = on_path.as_ref().and_then(|p| fs::canonicalize(p).ok());
    match (&this, &on_path) {
        (Some(this), Some(found)) if resolved.as_ref() != Some(this) => note(
            "loadmaster",
            format!(
                "this is {version} at {}, but `loadmaster` on PATH is {}: agents run that one",
                this.display(),
                found.display()
            ),
            Some("give every agent the same loadmaster (one install on PATH)".to_owned()),
        ),
        (Some(this), _) => ok("loadmaster", format!("{version} at {}", this.display())),
        (None, _) => ok("loadmaster", version.to_owned()),
    }
}

/// The repository config here, if any.
fn repo(cwd: &Path, findings: &mut Vec<Finding>) -> Option<RepoConfig> {
    match RepoConfig::locate(cwd) {
        Err(e) => {
            findings.push(note(
                ".loadmaster.toml",
                e.to_string(),
                Some("`loadmaster guide` says how to set one up".to_owned()),
            ));
            None
        }
        Ok(path) => match RepoConfig::load(&path) {
            Ok(repo) => {
                let names: Vec<&str> = repo.tasks().map(|t| t.name.as_str()).collect();
                findings.push(ok(
                    ".loadmaster.toml",
                    format!("{}: tasks {}", tilde(&path), names.join(", ")),
                ));
                Some(repo)
            }
            Err(e) => {
                findings.push(problem(".loadmaster.toml", e.to_string(), e.next()));
                None
            }
        },
    }
}

/// Whether this process may write to the state directory, tried by
/// creating and removing a file there (the directory too, if missing).
fn writable(dir: &Path) -> Finding {
    const CHECK: &str = "state directory";
    // A name no other process uses, nor this one before.
    let nanos = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tried = DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .and_then(|()| {
            let probe = dir.join(format!(".doctor-{}-{nanos}", std::process::id()));
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&probe)
                .and_then(|_| fs::remove_file(&probe))
        });
    match tried {
        Ok(()) => ok(CHECK, format!("this process may write to {}", tilde(dir))),
        // What a sandbox does: its fix is in the tool's settings.
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            problem(
                CHECK,
                format!("this process may not write to {} ({e})", tilde(dir)),
                Error::StateDirNotWritable {
                    dir: dir.to_owned(),
                    detail: e.to_string(),
                }
                .next(),
            )
        }
        // Anything else (a full disk, say) is not the sandbox's.
        Err(e) => problem(
            CHECK,
            format!("writing a file in {} failed: {e}", tilde(dir)),
            None,
        ),
    }
}

/// The queue file in `dir`, as it is.
fn queue_file(dir: &Path) -> Option<Finding> {
    const CHECK: &str = "queue";
    let path = dir.join(QUEUE_DB_FILE);
    Some(match queue::inspect(&path) {
        Ok(None) => ok(CHECK, "none yet: the first run makes it"),
        Ok(Some(file)) if file.is_new() => ok(CHECK, "not set up yet: the first run does"),
        Ok(Some(file)) if file.is_current() => ok(
            CHECK,
            format!("{}: {} job(s) in it", tilde(&path), file.jobs),
        ),
        Ok(Some(file)) if file.is_older() => note(
            CHECK,
            format!(
                "{} keeps the admission protocol of loadmaster 0.12 to 0.14{}: the first \
                 `loadmaster run` of this version moves it, and from then on older agents' runs \
                 fail",
                tilde(&path),
                if file.closed { ", and is moving" } else { "" }
            ),
            Some("give every agent on this machine this version at once".to_owned()),
        ),
        Ok(Some(file)) => problem(
            CHECK,
            format!(
                "{} has layout {} and protocol {}, which this version does not know: a later \
                 loadmaster made it",
                tilde(&path),
                file.layout,
                file.protocol.map_or("none".to_owned(), |p| p.to_string())
            ),
            Some("upgrade loadmaster to the version the other agents use".to_owned()),
        ),
        Err(e) => found(
            Level::Unknown,
            CHECK,
            format!("{} could not be read: {e}", tilde(&path)),
            None,
        ),
    })
}

/// Claude Code's settings files, from the lowest precedence to the
/// highest: user, project, local, managed. Only those that exist.
fn claude_settings(home: Option<&Path>, root: Option<&Path>) -> Vec<Settings> {
    let managed = if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/ClaudeCode/managed-settings.json")
    } else {
        PathBuf::from("/etc/claude-code/managed-settings.json")
    };
    let paths = [
        home.map(|h| h.join(".claude/settings.json")),
        root.map(|r| r.join(".claude/settings.json")),
        root.map(|r| r.join(".claude/settings.local.json")),
        Some(managed),
    ];
    paths
        .into_iter()
        .flatten()
        .filter_map(|path| {
            let text = fs::read_to_string(&path).ok()?;
            Some(Settings {
                value: serde_json::from_str(&text).ok(),
                path,
            })
        })
        .collect()
}

/// Codex's config, `$CODEX_HOME/config.toml` or `~/.codex/config.toml`.
fn codex_config(home: Option<&Path>) -> Option<(PathBuf, String)> {
    let dir = env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".codex")))?;
    let path = dir.join("config.toml");
    let text = fs::read_to_string(&path).ok()?;
    Some((path, text))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Something that does not work, as this process found.
    Problem,
    /// Something that may not work, from what the files say.
    Note,
    /// Something that could not be told.
    Unknown,
    Ok,
}

impl Level {
    pub fn word(self) -> &'static str {
        match self {
            Level::Problem => "problem",
            Level::Note => "note",
            Level::Unknown => "unknown",
            Level::Ok => "ok",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub level: Level,
    /// What was checked, in a word or two: `state directory`, `Claude Code`.
    pub check: &'static str,
    pub message: String,
    /// What to change, where there is one thing to change.
    pub fix: Option<String>,
}

impl Finding {
    fn new(level: Level, check: &'static str, message: impl Into<String>) -> Finding {
        Finding {
            level,
            check,
            message: message.into(),
            fix: None,
        }
    }

    fn fix(mut self, fix: impl Into<String>) -> Finding {
        self.fix = Some(fix.into());
        self
    }
}

/// Whether a path an agent tool lets commands write to covers `dir`: the
/// path itself, a parent of it, or a parent followed by `/**` or `/*`. `~`
/// is `home`.
fn covers(entry: &str, dir: &Path, home: Option<&Path>) -> bool {
    let entry = entry.trim_end_matches("/**").trim_end_matches("/*");
    let path = match (entry.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => home.join(rest),
        _ if entry == "~" => match home {
            Some(home) => home.to_owned(),
            None => return false,
        },
        _ => PathBuf::from(entry),
    };
    dir.starts_with(&path)
}

/// `dir` as a tool's settings would name it: under home as `~/...`.
fn named(dir: &Path, home: Option<&Path>) -> String {
    match home.and_then(|home| dir.strip_prefix(home).ok()) {
        Some(rest) => format!("~/{}", rest.display()),
        None => dir.display().to_string(),
    }
}

/// A Claude Code settings file: where it is, and what it says (`None` if it
/// could not be read as JSON).
pub struct Settings {
    pub path: PathBuf,
    pub value: Option<Value>,
}

/// What Claude Code's settings files say of its sandbox and its timeouts,
/// for a state directory `state_dir` and `LOADMASTER_MAX_WAIT` `max_wait`
/// (seconds, if set). `files` are from the lowest precedence to the
/// highest: user, project, local, managed.
pub fn claude_code(
    files: &[Settings],
    state_dir: &Path,
    home: Option<&Path>,
    max_wait: Option<u64>,
) -> Vec<Finding> {
    const CHECK: &str = "Claude Code";
    let mut out = Vec::new();
    for file in files.iter().filter(|f| f.value.is_none()) {
        out.push(Finding::new(
            Level::Unknown,
            CHECK,
            format!(
                "{} is not valid JSON, so it was not read",
                file.path.display()
            ),
        ));
    }
    let values: Vec<(&Path, &Value)> = files
        .iter()
        .filter_map(|f| Some((f.path.as_path(), f.value.as_ref()?)))
        .collect();
    if values.is_empty() {
        return out;
    }
    // The highest file that says decides; the lists add up.
    let sandbox = values
        .iter()
        .rev()
        .find_map(|(path, v)| Some((*path, v["sandbox"]["enabled"].as_bool()?)));
    let allowed: Vec<&str> = values
        .iter()
        .filter_map(|(_, v)| v["sandbox"]["filesystem"]["allowWrite"].as_array())
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let user = files.first().map(|f| f.path.display().to_string());
    match sandbox {
        Some((path, true)) if !allowed.iter().any(|e| covers(e, state_dir, home)) => {
            out.push(
                Finding::new(
                    Level::Note,
                    CHECK,
                    format!(
                        "its sandbox is on ({}), and no `sandbox.filesystem.allowWrite` lists {}: \
                         unless another setting does, `loadmaster` fails there with exit code \
                         125; `loadmaster doctor` run by Claude Code itself tells for sure",
                        path.display(),
                        named(state_dir, home)
                    ),
                )
                .fix(format!(
                    "add to {}: {{\"sandbox\": {{\"filesystem\": {{\"allowWrite\": [\"{}\"]}}}}}}",
                    user.as_deref().unwrap_or("~/.claude/settings.json"),
                    named(state_dir, home)
                )),
            );
        }
        Some((_, true)) => out.push(Finding::new(
            Level::Ok,
            CHECK,
            "its sandbox lets commands write to the state directory",
        )),
        _ => {}
    }
    // Its Bash tool's timeouts include the wait in line.
    let env = |name: &str| {
        values
            .iter()
            .rev()
            .find_map(|(_, v)| match &v["env"][name] {
                Value::String(s) => s.trim().parse::<u64>().ok(),
                Value::Number(n) => n.as_u64(),
                _ => None,
            })
    };
    let timeout_ms = env("BASH_DEFAULT_TIMEOUT_MS").unwrap_or(120_000);
    let max_wait = max_wait.or_else(|| env("LOADMASTER_MAX_WAIT"));
    match max_wait {
        None => out.push(
            Finding::new(
                Level::Note,
                CHECK,
                format!(
                    "its Bash tool's timeout is {}s by default, the wait in line included, and \
                     LOADMASTER_MAX_WAIT is not set: a check that waits that long is either \
                     moved to the background (then follow it there; do not start another) or \
                     ended, which loses its place",
                    timeout_ms / 1000
                ),
            )
            .fix(format!(
                "add to {}: {{\"env\": {{\"BASH_DEFAULT_TIMEOUT_MS\": \"1800000\", \
                 \"BASH_MAX_TIMEOUT_MS\": \"3600000\", \"LOADMASTER_MAX_WAIT\": \"600\"}}}}",
                user.as_deref().unwrap_or("~/.claude/settings.json")
            )),
        ),
        Some(secs) if secs * 1000 >= timeout_ms => out.push(
            Finding::new(
                Level::Note,
                CHECK,
                format!(
                    "LOADMASTER_MAX_WAIT is {secs}s, but its Bash tool's timeout is {}s by \
                     default, the wait in line included: where the tool ends a command at its \
                     timeout rather than moving it to the background, loadmaster cannot give up \
                     first",
                    timeout_ms / 1000
                ),
            )
            .fix(
                "set LOADMASTER_MAX_WAIT well below BASH_DEFAULT_TIMEOUT_MS, leaving time for \
                 the run itself",
            ),
        ),
        Some(secs) => out.push(Finding::new(
            Level::Ok,
            CHECK,
            format!(
                "LOADMASTER_MAX_WAIT ({secs}s) is below its default timeout ({}s)",
                timeout_ms / 1000
            ),
        )),
    }
    out
}

/// What Codex's config (`~/.codex/config.toml`, if read) says of its
/// sandbox, for a state directory `state_dir`.
pub fn codex(config: Option<(&Path, &str)>, state_dir: &Path, home: Option<&Path>) -> Vec<Finding> {
    const CHECK: &str = "Codex";
    let Some((path, text)) = config else {
        return Vec::new();
    };
    let value: toml::Table = match text.parse() {
        Ok(value) => value,
        Err(e) => {
            return vec![Finding::new(
                Level::Unknown,
                CHECK,
                format!("{} could not be read: {e}", path.display()),
            )];
        }
    };
    let roots: Vec<&str> = value
        .get("sandbox_workspace_write")
        .and_then(|t| t.get("writable_roots"))
        .and_then(toml::Value::as_array)
        .map(|a| a.iter().filter_map(toml::Value::as_str).collect())
        .unwrap_or_default();
    // A permission profile, which Codex ignores where `sandbox_mode` is set.
    let profile = value
        .get("default_permissions")
        .and_then(toml::Value::as_str)
        .and_then(|name| value.get("permissions")?.get(name));
    let profile_writes = profile
        .and_then(|p| p.get("filesystem"))
        .and_then(toml::Value::as_table)
        .is_some_and(|fs| {
            fs.iter().any(|(entry, access)| {
                access.as_str() == Some("write") && covers(entry, state_dir, home)
            })
        });
    let mode = value.get("sandbox_mode").and_then(toml::Value::as_str);
    let dir = state_dir.display();
    let finding = match mode {
        Some("danger-full-access") => Finding::new(Level::Ok, CHECK, "its sandbox is off"),
        Some("workspace-write") if roots.iter().any(|r| covers(r, state_dir, home)) => {
            Finding::new(
                Level::Ok,
                CHECK,
                "its `writable_roots` cover the state directory",
            )
        }
        Some("workspace-write") => Finding::new(
            Level::Note,
            CHECK,
            format!(
                "`sandbox_mode = \"workspace-write\"` in {}, and no `writable_roots` covers {dir}: \
                 unless a profile or an override does, `loadmaster` fails there with exit code 125",
                path.display()
            ),
        )
        .fix(format!(
            "add to {}: [sandbox_workspace_write] writable_roots = [\"{dir}\"]",
            path.display()
        )),
        Some("read-only") => Finding::new(
            Level::Note,
            CHECK,
            format!(
                "`sandbox_mode = \"read-only\"` in {}: no command may write, so `loadmaster` \
                 fails there with exit code 125",
                path.display()
            ),
        )
        .fix(format!(
            "set sandbox_mode = \"workspace-write\" and [sandbox_workspace_write] writable_roots \
             = [\"{dir}\"] in {}",
            path.display()
        )),
        _ if profile_writes => Finding::new(
            Level::Ok,
            CHECK,
            "its permission profile lets commands write there",
        ),
        _ => Finding::new(
            Level::Unknown,
            CHECK,
            format!(
                "{} sets no sandbox that shows whether commands may write to {dir}; `loadmaster \
                 doctor` run by Codex itself tells for sure",
                path.display()
            ),
        ),
    };
    vec![finding]
}

/// The files a repository's own commands are defined in, where a check
/// that goes through loadmaster says `loadmaster run` or `loadmaster held`.
pub const ENTRY_POINTS: &[&str] = &[
    "package.json",
    "Makefile",
    "GNUmakefile",
    "makefile",
    "justfile",
    "Justfile",
    ".justfile",
    "Taskfile.yml",
    "Taskfile.yaml",
    "mise.toml",
    ".mise.toml",
    "deno.json",
    "deno.jsonc",
];

/// Whether a repository's own commands route checks through loadmaster:
/// the first of `entry_points` (those found, with their text) that runs a
/// task with `loadmaster run` or guards one with `loadmaster held`.
pub fn routed(entry_points: &[(PathBuf, String)]) -> Option<&Path> {
    entry_points
        .iter()
        .find(|(_, text)| text.contains("loadmaster run") || text.contains("loadmaster held"))
        .map(|(path, _)| path.as_path())
}

/// Whether agents are told to run checks through loadmaster, or need not
/// be: `files` are the instruction files found (`AGENTS.md`, `CLAUDE.md`)
/// with their text, `routed` the entry point that already routes checks
/// through loadmaster (see [`routed`]), if any: an agent that runs the
/// repository's own commands then goes through the queue without knowing.
pub fn instructions(root: &Path, files: &[(PathBuf, String)], routed: Option<&Path>) -> Finding {
    const CHECK: &str = "instructions";
    const LINE: &str = "Run checks only through loadmaster: before running any, run `loadmaster \
                        guide` and follow it.";
    if let Some((path, _)) = files.iter().find(|(_, text)| text.contains("loadmaster")) {
        return Finding::new(
            Level::Ok,
            CHECK,
            format!("{} tells agents of loadmaster", path.display()),
        );
    }
    if let Some(path) = routed {
        return Finding::new(
            Level::Ok,
            CHECK,
            format!(
                "{} runs checks through loadmaster, so an agent that uses it goes through the \
                 queue without being told; no instruction is needed for those checks",
                path.display()
            ),
        );
    }
    let to = match files.first() {
        Some((path, _)) => path.display().to_string(),
        None => root.join("AGENTS.md").display().to_string(),
    };
    Finding::new(
        Level::Note,
        CHECK,
        "no AGENTS.md or CLAUDE.md in the repository tells agents of loadmaster (their \
         instructions may come from elsewhere)",
    )
    .fix(format!("add this line to {to}: {LINE}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(path: &str, json: &str) -> Settings {
        Settings {
            path: PathBuf::from(path),
            value: Some(serde_json::from_str(json).unwrap()),
        }
    }

    #[test]
    fn a_path_covers_the_directories_under_it() {
        let home = Path::new("/home/u");
        let dir = Path::new("/home/u/.local/state/loadmaster");
        for entry in [
            "~/.local/state/loadmaster",
            "~/.local/state",
            "~/.local/state/**",
            "/home/u",
            "~",
        ] {
            assert!(covers(entry, dir, Some(home)), "{entry}");
        }
        for entry in ["~/.local/share", "/tmp", "~/.local/state/loadmaster-other"] {
            assert!(!covers(entry, dir, Some(home)), "{entry}");
        }
    }

    #[test]
    fn claude_codes_sandbox_is_read_as_its_layers_say() {
        let home = Path::new("/home/u");
        let dir = Path::new("/home/u/.local/state/loadmaster");
        let user = settings(
            "/home/u/.claude/settings.json",
            r#"{"sandbox": {"enabled": true}}"#,
        );
        // A wait well within the default timeout: only the sandbox counts.
        let level = |files: &[Settings]| {
            claude_code(files, dir, Some(home), Some(60))
                .iter()
                .map(|f| f.level)
                .min()
        };
        // On, and nothing lets it write: a note, with the fix.
        let found = claude_code(std::slice::from_ref(&user), dir, Some(home), Some(60));
        assert_eq!(found[0].level, Level::Note);
        assert!(
            found[0]
                .fix
                .as_deref()
                .unwrap()
                .contains("\"allowWrite\": [\"~/.local/state/loadmaster\"]"),
            "{found:?}"
        );
        // A project file's list adds to it.
        let project = settings(
            "/repo/.claude/settings.json",
            r#"{"sandbox": {"filesystem": {"allowWrite": ["~/.local/state/loadmaster"]}}}"#,
        );
        assert_eq!(level(&[user, project]), Some(Level::Ok));
        // A higher file that turns it off decides.
        let on = settings(
            "/home/u/.claude/settings.json",
            r#"{"sandbox": {"enabled": true}}"#,
        );
        let off = settings(
            "/repo/.claude/settings.local.json",
            r#"{"sandbox": {"enabled": false}}"#,
        );
        assert_eq!(level(&[on, off]), Some(Level::Ok));
    }

    #[test]
    fn a_wait_that_outlasts_claude_codes_timeout_is_noted() {
        let dir = Path::new("/s");
        let files = [settings(
            "/u.json",
            r#"{"env": {"BASH_DEFAULT_TIMEOUT_MS": "300000"}}"#,
        )];
        let level = |max_wait| claude_code(&files, dir, None, max_wait)[0].level;
        assert_eq!(level(None), Level::Note);
        assert_eq!(level(Some(300)), Level::Note);
        assert_eq!(level(Some(200)), Level::Ok);
    }

    #[test]
    fn codexs_sandbox_is_read_from_its_config() {
        let home = Path::new("/home/u");
        let dir = Path::new("/home/u/.local/state/loadmaster");
        let path = Path::new("/home/u/.codex/config.toml");
        let level = |text: &str| codex(Some((path, text)), dir, Some(home))[0].level;
        assert_eq!(level("sandbox_mode = \"workspace-write\""), Level::Note);
        assert_eq!(
            level(
                "sandbox_mode = \"workspace-write\"\n[sandbox_workspace_write]\n\
                 writable_roots = [\"/home/u/.local/state/loadmaster\"]"
            ),
            Level::Ok
        );
        assert_eq!(level("sandbox_mode = \"read-only\""), Level::Note);
        assert_eq!(
            level(
                "default_permissions = \"lm\"\n[permissions.lm]\nextends = \":workspace\"\n\
                 [permissions.lm.filesystem]\n\"~/.local/state/loadmaster\" = \"write\""
            ),
            Level::Ok
        );
        assert_eq!(level("model = \"x\""), Level::Unknown);
    }

    #[test]
    fn instruction_files_are_checked_for_loadmaster() {
        let root = Path::new("/repo");
        let agents = (
            root.join("AGENTS.md"),
            "Run tests with npm test.".to_owned(),
        );
        let found = instructions(root, std::slice::from_ref(&agents), None);
        assert_eq!(found.level, Level::Note);
        assert!(
            found
                .fix
                .unwrap()
                .starts_with("add this line to /repo/AGENTS.md: ")
        );
        let told = (
            root.join("CLAUDE.md"),
            "Use `loadmaster run test`.".to_owned(),
        );
        assert_eq!(instructions(root, &[agents, told], None).level, Level::Ok);
    }

    #[test]
    fn entry_points_that_route_checks_through_the_queue_need_no_instruction() {
        let root = Path::new("/repo");
        let agents = (
            root.join("AGENTS.md"),
            "Run tests with npm test.".to_owned(),
        );
        let scripts = [
            (
                root.join("Makefile"),
                "lint:\n\tnpx biome check .\n".to_owned(),
            ),
            (
                root.join("package.json"),
                r#"{"scripts": {"test": "loadmaster run test"}}"#.to_owned(),
            ),
        ];
        let through = routed(&scripts);
        assert_eq!(through, Some(root.join("package.json").as_path()));
        let found = instructions(root, std::slice::from_ref(&agents), through);
        assert_eq!(found.level, Level::Ok);
        assert!(found.fix.is_none());
        // A guard counts too; a file that calls the tools directly does not.
        let guarded = [(
            root.join("justfile"),
            "e2e:\n  loadmaster held && npx playwright test\n".to_owned(),
        )];
        assert!(routed(&guarded).is_some());
        assert_eq!(routed(&scripts[..1]), None);
    }
}
