//! `loadmaster check` says what the configs mean on this machine, and with
//! `--scenario` what the admission rule makes of a queue.

use std::fs;
use std::io::{self, Write};

use serde_json::{Value, json};

use crate::sandbox::*;

#[test]
fn a_config_is_shown_as_it_counts_here_without_making_a_queue() {
    let sandbox = Sandbox::new(
        4,
        "
        resources.db = { capacity = 1, per_checkout = 1 }
        resources.gpu = {}
        tasks.e2e = { weight = 8, uses = { db = 1, gpu = 2 }, cmd = ['true'] }
        tasks.test = { weight = 6, min_weight = 2, cmd = ['true'] }
        tasks.lint = { weight = 1, cmd = ['true'] }
        ",
    );
    fs::remove_dir(sandbox.path("state")).unwrap();
    // Which can be read only once, as what a shell makes of `<(...)`.
    let (machine, mut config) = io::pipe().unwrap();
    config
        .write_all(b"capacity = 4\nresources.db = 3\n")
        .unwrap();
    drop(config);
    let mut check = sandbox.loadmaster("check");
    check.env("LOADMASTER_CONFIG", "/dev/stdin").stdin(machine);
    let out = Process::start(check).exits(0).stdout;
    let row = |name: &str| {
        let row = out.lines().find(|line| line.starts_with(name)).unwrap();
        let cells = row.split("  ").map(str::trim);
        cells
            .filter(|cell| !cell.is_empty())
            .skip(1)
            .collect::<Vec<_>>()
    };
    assert_eq!(row("e2e "), ["8 (counts as 4)", "db=1,gpu=2"]);
    assert_eq!(row("test "), ["6 (counts as 4) (from 2)", "-"]);
    assert_eq!(row("lint "), ["1", "-"]);
    assert_eq!(row("db "), ["3 (machine config)", "1"]);
    assert_eq!(row("gpu "), ["no limit", "no limit"]);
    let warnings: Vec<&str> = out.lines().filter(|l| l.starts_with("warning: ")).collect();
    assert_eq!(warnings.len(), 1, "{out}");
    let why = "`e2e` takes the whole machine";
    assert!(warnings[0].contains(why), "{out}");
    assert!(!sandbox.path("state").exists());
}

/// A job of a scenario on a machine of 8 cores, waiting, with `changes`.
fn job(id: u32, weight: u32, changes: Value) -> Value {
    let mut job = json!({
        "id": id, "state": "waiting", "task": "t", "weight": weight, "min_weight": weight,
        "cores": null, "uses": {}, "checkout": "/repo", "capacity": 8,
        "adapts_to_outside_cpu": true, "measure_only": false,
    });
    let fields = job.as_object_mut().unwrap();
    fields.extend(changes.as_object().unwrap().clone());
    job
}

/// What the rule makes of each job.
#[track_caller]
fn judged(scenario: &str) -> Vec<String> {
    let sandbox = Sandbox::new(4, "");
    fs::write(sandbox.repo.join("scenario.json"), scenario).unwrap();
    let out = sandbox.run("check --scenario scenario.json").stdout;
    out.lines().skip(1).map(str::to_owned).collect()
}

fn scenario(cpu: &Value, jobs: &[Value]) -> String {
    json!({"format": 2, "cpu": cpu, "jobs": jobs}).to_string()
}

#[test]
fn a_status_can_be_judged_again_later() {
    let sandbox = Sandbox::new(
        4,
        "
        tasks.hold = { weight = 3, cmd = ['hold'] }
        tasks.e2e = { weight = 4, cmd = ['true'] }
        ",
    );
    let mut hold = sandbox.hold("hold");
    let mut e2e = sandbox.wait_in_line("e2e");
    let status = sandbox.run("status --json").stdout;
    sandbox.release("hold");
    hold.exits(0);
    e2e.exits(0);
    assert_eq!(
        judged(&status),
        [
            "#1 `hold` holds 3 cores",
            "#2 `e2e` waits for 4 cores (3 of 4 in use by #1 `hold`)",
        ]
    );
}

#[test]
fn a_scenario_gives_the_cpu_busy_outside_the_queue_and_kinds_of_jobs() {
    let adapts = [job(7, 4, json!({"min_weight": null}))];
    let starts = |cores: &str| [format!("#7 `t` starts now with {cores}")];
    assert_eq!(judged(&scenario(&Value::Null, &adapts)), starts("4 cores"));
    // The capacity leaves 6 of 14 cores free, and 6 more are busy.
    let busy = json!({"cores": 14, "busy_beyond_running_jobs": 12});
    assert_eq!(judged(&scenario(&busy, &adapts)), starts("2 cores"));

    let jobs = [
        job(3, 12, json!({"state": "parked", "measure_only": true})),
        job(1, 8, json!({"state": "orphaned", "cores": 8})),
        job(2, 8, json!({})),
    ];
    let judged = judged(&scenario(&busy, &jobs));
    assert_eq!(judged[0], "#1 `t` holds 8 cores");
    assert!(judged[1].starts_with("#2 `t` waits for 8 cores"));
    assert_eq!(
        judged[2],
        "#3 `t` would start, if resumed now, with 8 cores"
    );
}

#[test]
fn a_scenario_that_no_queue_can_be_in_is_refused() {
    let waiting = |changes| job(1, 8, changes);
    let sandbox = Sandbox::new(4, "");
    for (jobs, why) in [
        (
            vec![waiting(json!({})), waiting(json!({}))],
            "two jobs have the ID 1",
        ),
        (vec![waiting(json!({"min_weight": 0}))], "min_weight 0"),
        (vec![waiting(json!({"min_weight": 9}))], "min_weight 9"),
        (
            vec![waiting(json!({"state": "running"}))],
            "without `cores`",
        ),
        (vec![waiting(json!({"state": "gone"}))], "line 1 column"),
    ] {
        let file = sandbox.repo.join("scenario.json");
        fs::write(file, scenario(&Value::Null, &jobs)).unwrap();
        let refused = sandbox.start("check --scenario scenario.json").exits(125);
        assert!(refused.stderr.contains(why), "{}", refused.stderr);
    }
    let other_format = json!({"format": 1, "jobs": []}).to_string();
    fs::write(sandbox.repo.join("scenario.json"), other_format).unwrap();
    let refused = sandbox.start("check --scenario scenario.json").exits(125);
    assert!(refused.stderr.contains("format 2"), "{}", refused.stderr);
}
