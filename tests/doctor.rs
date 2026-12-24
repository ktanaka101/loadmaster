//! `loadmaster doctor` says whether loadmaster works for the agents here, and
//! what to change where it does not.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use common::*;
use serde_json::{Value, json};

struct Machine {
    sandbox: Sandbox,
}

impl Machine {
    fn new() -> Machine {
        let sandbox = Sandbox::new(4, &sh_task("lint", 1, "true"));
        fs::create_dir_all(sandbox.path("home/.claude")).unwrap();
        fs::create_dir_all(sandbox.path("home/.codex")).unwrap();
        fs::create_dir_all(sandbox.repo.join(".claude")).unwrap();
        Machine { sandbox }
    }

    fn write(&self, file: &str, text: &str) {
        fs::write(self.sandbox.path(file), text).unwrap();
    }

    /// The exit code, and what is said of `check`: each finding's level and fix.
    fn findings(&self, state_dir: &Path, check: &str) -> (Option<i32>, Vec<(String, String)>) {
        let mut cmd = self.sandbox.cmd(&["doctor", "--json"]);
        cmd.env("HOME", self.sandbox.path("home"))
            .env("LOADMASTER_STATE_DIR", state_dir)
            .env_remove("CODEX_HOME");
        let output = output(cmd);
        let found: Value = serde_json::from_slice(&output.stdout).unwrap();
        let findings = found["findings"].as_array().unwrap().iter();
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let of_check = findings
            .filter(|finding| finding["check"] == check)
            .map(|finding| (text(&finding["level"]), text(&finding["fix"])));
        (output.status.code(), of_check.collect())
    }

    fn levels(&self, check: &str) -> Vec<String> {
        let (_, findings) = self.findings(&self.sandbox.state, check);
        findings.into_iter().map(|(level, _)| level).collect()
    }
}

#[test]
fn what_does_not_work_is_a_problem() {
    let machine = Machine::new();
    let state = &machine.sandbox.state;
    let checks = [
        ".loadmaster.toml",
        "machine config",
        "state directory",
        "queue",
    ];
    for check in checks {
        assert_eq!(machine.findings(state, check).0, Some(0));
        assert_eq!(machine.levels(check), ["ok"], "{check}");
    }
    machine.write("repo/.loadmaster.toml", "[tasks.x]\nweight = 0\n");
    machine.write("machine.toml", "capacity = 0\n");
    fs::create_dir(state.join("queue-v4.db")).unwrap();
    for check in [".loadmaster.toml", "machine config", "queue"] {
        assert_eq!(machine.levels(check), ["problem"], "{check}");
        assert_eq!(machine.findings(state, check).0, Some(1));
    }
    // Root may write anywhere.
    if unsafe { libc::geteuid() } != 0 {
        let locked = machine.sandbox.path("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        let (code, findings) = machine.findings(&locked, "state directory");
        assert_eq!((code, findings[0].0.as_str()), (Some(1), "problem"));
    }
}

#[test]
fn claude_codes_settings_are_taken_together() {
    let machine = Machine::new();
    let state = &machine.sandbox.state;
    let user = "home/.claude/settings.json";
    let project = "repo/.claude/settings.json";
    let local = "repo/.claude/settings.local.json";
    assert_eq!(machine.levels("Claude Code"), Vec::<String>::new());

    machine.write(user, r#"{"sandbox": {"enabled": true}}"#);
    let (code, findings) = machine.findings(state, "Claude Code");
    assert_eq!(code, Some(0), "a note is no problem");
    assert_eq!([&findings[0].0, &findings[1].0], ["note", "note"]);
    assert!(findings[0].1.contains(&state.display().to_string()));

    let parent = format!("{}/**", state.parent().unwrap().display());
    let allow = json!({"sandbox": {"filesystem": {"allowWrite": ["/elsewhere", parent]}}});
    machine.write(project, &allow.to_string());
    machine.write(local, r#"{"env": {"LOADMASTER_MAX_WAIT": "60"}}"#);
    assert_eq!(machine.levels("Claude Code"), ["ok", "ok"]);
    // As long as the tool waits for a command.
    machine.write(local, r#"{"env": {"LOADMASTER_MAX_WAIT": "120"}}"#);
    assert_eq!(machine.levels("Claude Code"), ["note", "ok"]);

    machine.write(project, "{}");
    machine.write(local, r#"{"sandbox": {"enabled": false}}"#);
    assert_eq!(machine.findings(state, "Claude Code").1[0].0, "note");
    assert_eq!(machine.levels("Claude Code"), ["note", "ok"]);
}

#[test]
fn codexs_config_says_what_its_sandbox_lets_commands_write() {
    let machine = Machine::new();
    let state = machine.sandbox.state.display().to_string();
    for (config, level) in [
        ("sandbox_mode = \"danger-full-access\"".to_owned(), "ok"),
        ("sandbox_mode = \"read-only\"".to_owned(), "note"),
        ("sandbox_mode = \"workspace-write\"".to_owned(), "note"),
        (
            format!(
                "sandbox_mode = \"workspace-write\"\n[sandbox_workspace_write]\n\
                 writable_roots = [\"{state}\"]"
            ),
            "ok",
        ),
        (
            format!(
                "default_permissions = \"lm\"\n[permissions.lm.filesystem]\n\"{state}\" = \"write\""
            ),
            "ok",
        ),
        (
            format!(
                "default_permissions = \"lm\"\n[permissions.lm.filesystem]\n\"{state}\" = \"read\""
            ),
            "unknown",
        ),
        (String::new(), "unknown"),
    ] {
        machine.write("home/.codex/config.toml", &config);
        assert_eq!(machine.levels("Codex"), [level], "{config}");
    }
}

#[test]
fn a_repository_that_sends_its_checks_through_loadmaster_is_told_apart() {
    let machine = Machine::new();
    assert_eq!(machine.levels("instructions"), ["note"]);
    machine.write(
        "repo/package.json",
        r#"{"scripts": {"test": "loadmaster run test"}}"#,
    );
    assert_eq!(machine.levels("instructions"), ["ok"]);
}
