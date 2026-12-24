//! `loadmaster report` counts every check that got in line by how it ended.

use std::fs::OpenOptions;
use std::io::Write;

use serde_json::{Value, json};

use crate::sandbox::*;

/// The checks of the machine's one setting.
fn section(sandbox: &Sandbox) -> Value {
    let report = sandbox.json("report");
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
    let sandbox = Sandbox::new(
        4,
        "
        tasks.passes = { weight = 1, cmd = ['true'] }
        tasks.fails = { weight = 1, cmd = ['false'] }
        tasks.is-killed = { weight = 1, cmd = ['sh', '-c', 'kill -TERM $$'] }
        tasks.exits-as-if-killed = { weight = 1, cmd = ['sh', '-c', 'exit 143'] }
        tasks.is-not-there = { weight = 1, cmd = ['no-such-program'] }
        tasks.may-exit-2 = { weight = 1, ok_exit_codes = [0, 2], cmd = ['sh', '-c', 'exit $0'] }
        ",
    );
    for (run, code) in [
        ("passes", 0),
        ("passes", 0),
        ("fails", 1),
        ("is-killed", 143),
        ("exits-as-if-killed", 143),
        ("is-not-there", 127),
        ("may-exit-2 -- 2", 2),
        ("may-exit-2 -- 3", 3),
    ] {
        sandbox.start(&format!("run {run}")).exits(code);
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
    let log = sandbox.path("state/history.jsonl");
    let mut log = OpenOptions::new().append(true).open(log).unwrap();
    log.write_all(b"{\"job\": 9, \"ta\n").unwrap();
    let lately = sandbox.run("report --since 1h").stdout;
    assert!(lately.contains("\npasses "), "{lately}");
    assert!(lately.contains("\nskipped 1 line: "), "{lately}");
    let before = sandbox.run("report --until 1h").stdout;
    assert!(before.ends_with("\nno checks\n"), "{before}");
}

#[test]
fn a_check_whose_loadmaster_was_killed_counts_too() {
    let sandbox = Sandbox::new(
        4,
        "
        tasks.hold = { weight = 4, cmd = ['hold'] }
        tasks.waits = { weight = 1, cmd = ['true'] }
        ",
    );
    let hold = sandbox.hold("hold");
    drop(sandbox.wait_in_line("waits"));
    drop(hold);
    sandbox.release("hold");
    until(|| sandbox.jobs().is_empty());
    assert_eq!(results(&sandbox, "hold"), "1 killed");
    assert_eq!(results(&sandbox, "waits"), "1 left_line");
}

#[test]
fn measure_only_records_what_would_have_waited() {
    let sandbox = Sandbox::new(
        2,
        "
        resources.db.capacity = 1
        tasks.a = { weight = 2, min_weight = 1, uses.db = 1, cmd = ['hold', 'a'] }
        tasks.b = { weight = 2, uses.db = 1, cmd = ['hold', 'b'] }
        ",
    );
    sandbox.configure_machine("capacity = 2\nmeasure_only = true\n");
    let mut runs = ["a", "b"].map(|task| sandbox.hold(task));
    let status = sandbox.run("status").stdout;
    assert!(status.contains("measure-only: "), "{status}");
    sandbox.release("a");
    sandbox.release("b");
    for run in &mut runs {
        run.exits(0);
    }
    let section = section(&sandbox);
    assert_eq!(section["mode"], "measure_only");
    assert_eq!(section["in_use"]["peak"], 4);
    assert_eq!(section["tasks"][0]["uses"], json!({"db": 1}));
}

#[test]
fn a_period_that_cannot_be_is_refused() {
    let sandbox = Sandbox::new(4, "");
    sandbox.start("report --since 1h --until 2h").exits(125);
    // Clocks in New York skip from 02:00 to 03:00 on 2026-03-08, and the first hours
    // of 1970 in Tokyo are before the Unix epoch.
    const NEW_YORK: &str = "EST5EDT,M3.2.0,M11.1.0";
    const TOKYO: &str = "JST-9";
    for (zone, since, code) in [
        (NEW_YORK, "2026-03-08T02:30", 125),
        (NEW_YORK, "2026-03-08T03:30", 0),
        (TOKYO, "1970-01-01", 0),
    ] {
        let mut report = sandbox.loadmaster(&format!("report --since {since}"));
        report.env("TZ", zone);
        Process::start(report).exits(code);
    }
}
