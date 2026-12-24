//! `loadmaster report` counts every check that got in line by how it ended.

mod common;

use std::fs;

use common::*;
use serde_json::{Value, json};

/// The checks of the machine's one setting.
fn section(sandbox: &Sandbox) -> Value {
    let report = stdout(&sandbox.run(&["report", "--json"]));
    let report: Value = serde_json::from_str(&report).unwrap();
    let sections = report["sections"].as_array().unwrap();
    assert_eq!(sections.len(), 1, "{report:#}");
    sections[0].clone()
}

/// Such as "2 passed, 1 failed".
fn results(sandbox: &Sandbox, task: &str) -> String {
    let section = section(sandbox);
    let mut rows = section["tasks"].as_array().unwrap().iter();
    let row = rows.find(|row| row["task"] == task).unwrap();
    ["passed", "failed", "killed", "left_line", "not_run"]
        .iter()
        .filter(|how| row[how] != 0)
        .map(|how| format!("{} {how}", row[how]))
        .collect::<Vec<_>>()
        .join(", ")
}

#[test]
fn a_check_counts_by_how_it_ended() {
    let tasks = task("passes", 1, &["true"])
        + &task("fails", 1, &["false"])
        + &sh_task("is-killed", 1, "kill -TERM $$")
        + &sh_task("exits-as-if-killed", 1, "exit 143")
        + &task("is-not-there", 1, &["no-such-program"])
        + &sh_task("may-exit-2", 1, "exit $1")
        + "ok_exit_codes = [0, 2]\n";
    let sandbox = Sandbox::new(4, &tasks);
    for args in [
        &["passes"][..],
        &["passes"],
        &["fails"],
        &["is-killed"],
        &["exits-as-if-killed"],
        &["is-not-there"],
        &["may-exit-2", "--", "2"],
        &["may-exit-2", "--", "3"],
    ] {
        sandbox.run(&[&["run"], args].concat());
    }
    for (task, expected) in [
        ("passes", "2 passed"),
        ("fails", "1 failed"),
        ("is-killed", "1 killed"),
        ("exits-as-if-killed", "1 failed"),
        ("is-not-there", "1 not_run"),
        ("may-exit-2", "1 passed, 1 failed"),
    ] {
        assert_eq!(results(&sandbox, task), expected, "{task}");
    }
    let text = stdout(&sandbox.run(&["report", "--since", "1h"]));
    assert!(
        text.lines().any(|line| line.starts_with("passes ")),
        "{text}"
    );
    let text = stdout(&sandbox.run(&["report", "--until", "1h"]));
    assert!(text.ends_with("\nno checks\n"), "{text}");
}

#[test]
fn a_check_whose_loadmaster_was_killed_counts_too() {
    let sandbox = Sandbox::new(4, "");
    let tasks = sh_task("hold", 4, &sandbox.hold_script("hold")) + &sh_task("waits", 1, "true");
    fs::write(sandbox.repo.join(".loadmaster.toml"), tasks).unwrap();
    let mut holder = sandbox.spawn(&["run", "hold"]);
    wait_until("the task to start", || sandbox.started("hold"));
    let mut waiter = sandbox.spawn(&["run", "waits"]);
    sandbox.wait_for_state("waits", "waiting");
    for loadmaster in [&mut waiter, &mut holder] {
        loadmaster.kill().unwrap();
        loadmaster.wait().unwrap();
    }
    sandbox.release("hold");
    wait_until("the jobs to be gone", || sandbox.status().jobs.is_empty());
    assert_eq!(results(&sandbox, "hold"), "1 killed");
    assert_eq!(results(&sandbox, "waits"), "1 left_line");
}

#[test]
fn measure_only_records_what_would_have_waited() {
    let sandbox = Sandbox::new(2, "");
    let tasks = sh_task("a", 2, &sandbox.hold_script("a"))
        + "uses = { db = 1 }\n"
        + &sh_task("b", 2, &sandbox.hold_script("b"))
        + "uses = { db = 1 }\n[resources.db]\ncapacity = 1\n";
    fs::write(sandbox.repo.join(".loadmaster.toml"), tasks).unwrap();
    fs::write(
        &sandbox.machine_config,
        "capacity = 2\nmeasure_only = true\n",
    )
    .unwrap();
    let mut runs = ["a", "b"].map(|task| sandbox.spawn(&["run", task]));
    wait_until("both to run", || {
        sandbox.started("a") && sandbox.started("b")
    });
    sandbox.release("a");
    sandbox.release("b");
    assert!(runs.iter_mut().all(|run| wait(run).success()));

    let section = section(&sandbox);
    assert_eq!(section["mode"], "measure_only");
    assert_eq!(section["in_use"]["peak"], 4);
    assert_eq!(section["tasks"][0]["uses"], json!({"db": 1}));
}

#[test]
fn a_time_that_does_not_exist_is_rejected() {
    let sandbox = Sandbox::new(4, "");
    // Clocks in New York skip from 02:00 to 03:00 on 2026-03-08, and the first
    // hours of 1970 in Tokyo are before the Unix epoch.
    for (zone, since, code) in [
        ("America/New_York", "2026-03-08T02:30", 125),
        ("America/New_York", "2026-03-08T03:30", 0),
        ("Asia/Tokyo", "1970-01-01", 0),
    ] {
        let mut cmd = sandbox.cmd(&["report", "--since", since]);
        cmd.env("TZ", zone);
        assert_eq!(output(cmd).status.code(), Some(code), "{zone} {since}");
    }
}

#[test]
fn a_period_that_ends_before_it_starts_is_rejected() {
    let backwards = Sandbox::new(4, "").run(&["report", "--since", "1h", "--until", "2h"]);
    assert_eq!(backwards.status.code(), Some(125));
}
