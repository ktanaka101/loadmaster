//! `loadmaster doctor`: whether loadmaster works for the agents here. What this
//! process tried and could not do is a problem; what the settings of an agent
//! tool suggest is a note, since other layers of them may say otherwise.

use std::env;
use std::fs;
use std::path::Path;

use anyhow::Result;
use serde::Serialize;
use serde_json::{Value, json};

use crate::config::{self, MachineConfig, RepoConfig, VERSION};
use crate::queue;
use crate::run::max_wait_from_env;
use crate::words::{count, print, tilde};

#[derive(clap::Args)]
pub struct Args {
    /// Print the findings as JSON, for tools
    #[arg(long)]
    json: bool,
}

/// In the order they are printed.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum Level {
    Problem,
    Note,
    Unknown,
    Ok,
}

#[derive(Serialize)]
struct Finding {
    level: Level,
    check: &'static str,
    message: String,
    fix: Option<String>,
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

    fn note(check: &'static str, message: String, fix: String) -> Finding {
        Finding {
            fix: Some(fix),
            ..Finding::new(Level::Note, check, message)
        }
    }

    /// Of what this process tried.
    fn of(check: &'static str, tried: Result<String>) -> Finding {
        match tried {
            Ok(message) => Finding::new(Level::Ok, check, message),
            Err(e) => Finding::new(Level::Problem, check, format!("{e:#}")),
        }
    }
}

pub fn run(args: Args) -> Result<i32> {
    let mut findings = vec![Finding::new(
        Level::Ok,
        "loadmaster",
        match env::current_exe() {
            Ok(path) => format!("{VERSION} at {}", tilde(&path)),
            Err(_) => VERSION.to_owned(),
        },
    )];
    let machine = MachineConfig::load().map(|machine| {
        format!(
            "capacity {} ({})",
            machine.capacity, machine.capacity_source
        )
    });
    findings.push(Finding::of("machine config", machine));
    match config::locate(&config::current_dir()?) {
        Ok(path) => {
            let dir = path.parent().unwrap_or(&path).to_owned();
            let tasks = |repo: RepoConfig| {
                let names: Vec<&str> = repo.tasks.keys().map(String::as_str).collect();
                format!("{}: tasks {}", tilde(&repo.path), names.join(", "))
            };
            let repo = RepoConfig::load(path).map(tasks);
            findings.push(Finding::of(".loadmaster.toml", repo));
            findings.push(instructions(&dir));
        }
        Err(e) => findings.push(Finding::new(Level::Note, ".loadmaster.toml", e.to_string())),
    }
    let max_wait = max_wait_from_env().unwrap_or_else(|e| {
        findings.push(Finding::of("LOADMASTER_MAX_WAIT", Err(e)));
        None
    });
    let state_dir = config::state_dir()?;
    let shown = tilde(&state_dir);
    let writes = queue::try_writing(&state_dir);
    findings.push(Finding::of(
        "state directory",
        writes.map(|()| format!("this process may write to {shown}")),
    ));
    let jobs = queue::inspect(&state_dir).map(|jobs| match jobs {
        Some(jobs) => format!("{} in it", count(jobs, "job")),
        None => "none yet: the first run makes it".to_owned(),
    });
    findings.push(Finding::of("queue", jobs));
    if let Some(settings) = claude_code_settings() {
        findings.extend(claude_code(&settings, &state_dir, max_wait));
    }
    if let Some(config) = codex_config() {
        findings.push(codex(&config, &state_dir));
    }

    findings.sort_by_key(|finding| finding.level);
    let problems = findings
        .iter()
        .filter(|finding| finding.level == Level::Problem)
        .count();
    if args.json {
        let value = json!({"problems": problems, "findings": findings});
        print(&format!("{value:#}\n"));
    } else {
        for finding in &findings {
            let level = json!(finding.level);
            let level = level.as_str().unwrap_or_default();
            print(&format!(
                "{level}: {}: {}\n",
                finding.check, finding.message
            ));
            if let Some(fix) = &finding.fix {
                print(&format!("  fix: {fix}\n"));
            }
        }
    }
    Ok(i32::from(problems > 0))
}

/// Whether what agents read, or run checks with, sends them through loadmaster.
fn instructions(checkout: &Path) -> Finding {
    const CHECK: &str = "instructions";
    const FILES: [&str; 8] = [
        "AGENTS.md",
        "CLAUDE.md",
        "package.json",
        "Makefile",
        "justfile",
        "Taskfile.yml",
        "mise.toml",
        "deno.json",
    ];
    let mentions = |file: &&str| {
        fs::read_to_string(checkout.join(file)).is_ok_and(|text| text.contains("loadmaster"))
    };
    match FILES.iter().find(|file| mentions(file)) {
        Some(file) => Finding::new(Level::Ok, CHECK, format!("{file} mentions loadmaster")),
        None => Finding::note(
            CHECK,
            format!("none of {} mentions loadmaster", FILES.join(", ")),
            "add this line to AGENTS.md or CLAUDE.md: Run checks only through loadmaster: before \
             running any, run `loadmaster guide` and follow it."
                .to_owned(),
        ),
    }
}

/// Its settings files as it takes them together: user, project, local, managed.
fn claude_code_settings() -> Option<Value> {
    let managed = if cfg!(target_os = "macos") {
        "/Library/Application Support/ClaudeCode/managed-settings.json"
    } else {
        "/etc/claude-code/managed-settings.json"
    };
    let home = config::home().unwrap_or_default();
    let project = config::this_checkout().unwrap_or_default();
    [
        home.join(".claude/settings.json"),
        project.join(".claude/settings.json"),
        project.join(".claude/settings.local.json"),
        managed.into(),
    ]
    .iter()
    .filter_map(|path| serde_json::from_str(&fs::read_to_string(path).ok()?).ok())
    .reduce(merged)
}

/// The later file decides, and lists add up.
fn merged(earlier: Value, later: Value) -> Value {
    match (earlier, later) {
        (Value::Object(mut into), Value::Object(from)) => {
            for (key, value) in from {
                let earlier = into.remove(&key).unwrap_or_default();
                into.insert(key, merged(earlier, value));
            }
            Value::Object(into)
        }
        (Value::Array(mut into), Value::Array(from)) => {
            into.extend(from);
            Value::Array(into)
        }
        (_, later) => later,
    }
}

fn claude_code(settings: &Value, state_dir: &Path, max_wait: Option<u64>) -> [Finding; 2] {
    const CHECK: &str = "Claude Code";
    const FILE: &str = "~/.claude/settings.json";
    let dir = tilde(state_dir);
    let sandbox = &settings["sandbox"];
    let sandbox = if sandbox["enabled"] != true {
        Finding::new(Level::Ok, CHECK, "its settings turn no sandbox on")
    } else if any_covers(&sandbox["filesystem"]["allowWrite"], state_dir) {
        Finding::new(
            Level::Ok,
            CHECK,
            format!("its sandbox lets commands write to {dir}"),
        )
    } else {
        let allow = json!({"sandbox": {"filesystem": {"allowWrite": [dir]}}});
        Finding::note(
            CHECK,
            format!("its sandbox is on, and no `allowWrite` covers {dir}, where the queue is"),
            format!("add to {FILE}: {allow}"),
        )
    };

    let env = |name: &str| match &settings["env"][name] {
        Value::String(text) => text.trim().parse().ok(),
        value => value.as_u64(),
    };
    let timeout = env("BASH_DEFAULT_TIMEOUT_MS").unwrap_or(120_000) / 1000;
    let timeouts = match max_wait.or_else(|| env("LOADMASTER_MAX_WAIT")) {
        Some(wait) if wait < timeout => Finding::new(
            Level::Ok,
            CHECK,
            format!("LOADMASTER_MAX_WAIT, {wait}s, is below its default timeout, {timeout}s"),
        ),
        wait => {
            let wait = wait.map_or("not set".to_owned(), |wait| format!("{wait}s"));
            let longer = json!({"env": {
                "BASH_DEFAULT_TIMEOUT_MS": "1800000",
                "BASH_MAX_TIMEOUT_MS": "3600000",
                "LOADMASTER_MAX_WAIT": "600",
            }});
            Finding::note(
                CHECK,
                format!(
                    "its Bash tool stops waiting for a command after {timeout}s, the wait in line \
                     included, and LOADMASTER_MAX_WAIT is {wait}: a check that waits that long \
                     can lose its place instead of giving up and keeping it"
                ),
                format!("add to {FILE}: {longer}"),
            )
        }
    };
    [sandbox, timeouts]
}

fn codex_config() -> Option<Value> {
    let dir = match env::var_os("CODEX_HOME") {
        Some(dir) => dir.into(),
        None => config::home()?.join(".codex"),
    };
    toml::from_str(&fs::read_to_string(dir.join("config.toml")).ok()?).ok()
}

fn codex(config: &Value, state_dir: &Path) -> Finding {
    const CHECK: &str = "Codex";
    let dir = state_dir.display();
    let ok = |message: &str| Finding::new(Level::Ok, CHECK, message);
    // It ignores the permission profile where `sandbox_mode` is set.
    let profile = config["default_permissions"].as_str().unwrap_or_default();
    let profile = config["permissions"][profile]["filesystem"].as_object();
    let writes: Value = profile
        .into_iter()
        .flatten()
        .filter(|(_, access)| *access == "write")
        .map(|(path, _)| path.as_str())
        .collect();
    match config["sandbox_mode"].as_str() {
        Some("danger-full-access") => ok("its sandbox is off"),
        Some("workspace-write")
            if any_covers(
                &config["sandbox_workspace_write"]["writable_roots"],
                state_dir,
            ) =>
        {
            ok("its `writable_roots` cover the state directory")
        }
        None if any_covers(&writes, state_dir) => {
            ok("its permission profile lets commands write to the state directory")
        }
        Some(mode) => Finding::note(
            CHECK,
            format!(
                "its `sandbox_mode`, {mode}, lets no command write to {dir}, where the queue is"
            ),
            format!(
                "in ~/.codex/config.toml, set sandbox_mode = \"workspace-write\" and, under \
                 [sandbox_workspace_write], writable_roots = [\"{dir}\"]"
            ),
        ),
        None => Finding::new(
            Level::Unknown,
            CHECK,
            format!(
                "its config does not show whether commands may write to {dir}: `loadmaster doctor` \
                 run by Codex itself does"
            ),
        ),
    }
}

/// Whether one of the `paths` that a tool lets commands write to has `dir` in it:
/// itself or a parent, which may end in `/**`.
fn any_covers(paths: &Value, dir: &Path) -> bool {
    let home = config::home().unwrap_or_default();
    let covers = |path: &str| {
        let path = path.trim_end_matches("/**").trim_end_matches("/*");
        let path = match path.strip_prefix('~') {
            Some(rest) => home.join(rest.trim_start_matches('/')),
            None => path.into(),
        };
        path.is_absolute() && dir.starts_with(path)
    };
    let mut paths = paths.as_array().into_iter().flatten();
    paths.any(|path| path.as_str().is_some_and(covers))
}
