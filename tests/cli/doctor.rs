//! `loadmaster doctor` says whether loadmaster works for the agents here, and what
//! to change where it does not.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use rusqlite::Connection;
use serde_json::{Value, json};

use crate::sandbox::*;

struct Machine {
    sandbox: Sandbox,
}

impl Machine {
    fn new() -> Machine {
        let sandbox = Sandbox::new(4, "tasks.lint = { weight = 1, cmd = ['true'] }");
        for dir in ["home/.claude", "home/.codex", "repo/.claude"] {
            fs::create_dir_all(sandbox.path(dir)).unwrap();
        }
        Machine { sandbox }
    }

    fn write(&self, file: &str, text: &str) {
        fs::write(self.sandbox.path(file), text).unwrap();
    }

    /// The level and the fix of each finding of `check`, with the exit code that is
    /// to come with them.
    #[track_caller]
    fn findings(&self, state_dir: &Path, check: &str, code: i32) -> Vec<(String, String)> {
        let mut doctor = self.sandbox.loadmaster("doctor --json");
        doctor
            .env("HOME", self.sandbox.path("home"))
            .env("LOADMASTER_STATE_DIR", state_dir)
            .env_remove("CODEX_HOME");
        let found = Process::start(doctor).exits(code).stdout;
        let found: Value = serde_json::from_str(&found).unwrap();
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let findings = found["findings"].as_array().unwrap().iter();
        findings
            .filter(|finding| finding["check"] == check)
            .map(|finding| (text(&finding["level"]), text(&finding["fix"])))
            .collect()
    }

    #[track_caller]
    fn levels(&self, check: &str, code: i32) -> Vec<String> {
        let findings = self.findings(&self.sandbox.path("state"), check, code);
        findings.into_iter().map(|(level, _)| level).collect()
    }
}

#[test]
fn what_does_not_work_is_a_problem() {
    let machine = Machine::new();
    for check in [".loadmaster.toml", "machine config", "queue"] {
        assert_eq!(machine.levels(check, 0), ["ok"], "{check}");
    }
    machine.write("repo/.loadmaster.toml", "[tasks.x]\nweight = 0\n");
    machine.write("machine.toml", "capacity = 0\n");
    // It opens, but is of a later loadmaster.
    let queue = machine.sandbox.path("state/queue-v4.db");
    let later = "PRAGMA user_version = 4";
    Connection::open(&queue)
        .unwrap()
        .execute_batch(later)
        .unwrap();
    for check in [".loadmaster.toml", "machine config", "queue"] {
        assert_eq!(machine.levels(check, 1), ["problem"], "{check}");
    }
    // Root may write anywhere.
    if !is_root() {
        let locked = machine.sandbox.path("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, Permissions::from_mode(0o500)).unwrap();
        let findings = machine.findings(&locked, "queue", 1);
        assert_eq!(findings[0].0, "problem");
    }
    let mut nowhere = machine.sandbox.loadmaster("doctor");
    nowhere.env("HOME", "relative");
    for name in ["LOADMASTER_STATE_DIR", "XDG_STATE_HOME"] {
        nowhere.env_remove(name);
    }
    let found = Process::start(nowhere).exits(1).stdout;
    assert!(found.contains("problem: queue: cannot find "), "{found}");
}

#[test]
fn a_queue_that_sqlite_cannot_use_is_no_more_than_unknown() {
    let machine = Machine::new();
    assert_eq!(machine.levels("queue", 0), ["ok"]);
    let queue = machine.sandbox.path("state/queue-v4.db");
    // Root may write to any file.
    if !is_root() {
        fs::set_permissions(&queue, Permissions::from_mode(0o400)).unwrap();
        assert_eq!(machine.levels("queue", 0), ["unknown"]);
        fs::remove_file(&queue).unwrap();
    }
    fs::write(&queue, "no database").unwrap();
    assert_eq!(machine.levels("queue", 0), ["unknown"]);
}

#[test]
fn claude_codes_settings_are_taken_together() {
    let machine = Machine::new();
    let state = machine.sandbox.path("state");
    let levels = || machine.levels("Claude Code", 0);
    let user = "home/.claude/settings.json";
    let project = "repo/.claude/settings.json";
    let local = "repo/.claude/settings.local.json";
    assert_eq!(levels(), Vec::<String>::new());

    machine.write(user, r#"{"sandbox": {"enabled": true}}"#);
    assert_eq!(levels(), ["note", "note"]);
    let findings = machine.findings(&state, "Claude Code", 0);
    assert!(findings[0].1.contains(&state.display().to_string()));

    // As long as the tool waits for a command, and shorter.
    machine.write(local, r#"{"env": {"LOADMASTER_MAX_WAIT": "120"}}"#);
    assert_eq!(levels(), ["note", "note"]);
    machine.write(local, r#"{"env": {"LOADMASTER_MAX_WAIT": "60"}}"#);
    assert_eq!(levels(), ["note", "ok"]);

    let allow = |path: &str| json!({"sandbox": {"filesystem": {"allowWrite": [path]}}}).to_string();
    machine.write(local, &allow("/elsewhere"));
    assert_eq!(levels(), ["note", "note"]);
    // They add up.
    machine.write(
        project,
        &allow(&format!("{}/**", state.parent().unwrap().display())),
    );
    assert_eq!(levels(), ["note", "ok"]);

    machine.write(project, "{}");
    machine.write(local, r#"{"sandbox": {"enabled": false}}"#);
    assert_eq!(levels(), ["note", "ok"]);
}

#[test]
fn codexs_config_says_what_its_sandbox_lets_commands_write() {
    let machine = Machine::new();
    let state = machine.sandbox.path("state").display().to_string();
    let workspace = "sandbox_mode = 'workspace-write'\n";
    let permission = |access: &str| {
        format!("default_permissions = 'lm'\n[permissions.lm.filesystem]\n'{state}' = '{access}'")
    };
    for (config, level) in [
        ("sandbox_mode = 'danger-full-access'".to_owned(), "ok"),
        ("sandbox_mode = 'read-only'".to_owned(), "note"),
        (workspace.to_owned(), "note"),
        (
            format!("{workspace}[sandbox_workspace_write]\nwritable_roots = ['{state}']"),
            "ok",
        ),
        (permission("write"), "ok"),
        (permission("read"), "unknown"),
        (String::new(), "unknown"),
    ] {
        machine.write("home/.codex/config.toml", &config);
        assert_eq!(machine.levels("Codex", 0), [level], "{config}");
    }
}

#[test]
fn a_repository_that_sends_its_checks_through_loadmaster_is_told_apart() {
    let machine = Machine::new();
    assert_eq!(machine.levels("instructions", 0), ["note"]);
    machine.write(
        "repo/package.json",
        r#"{"scripts": {"test": "loadmaster run test"}}"#,
    );
    assert_eq!(machine.levels("instructions", 0), ["ok"]);
}
