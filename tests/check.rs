//! `loadmaster check` says what the configs mean on this machine, and with
//! `--scenario` what the admission rule makes of a queue.

mod common;

use std::fs;

use common::*;
use serde_json::{Value, json};

#[test]
fn a_config_is_shown_as_it_counts_here_without_making_a_queue() {
    let tasks = "[resources.db]\ncapacity = 1\nper_checkout = 1\n\n[resources.gpu]\n\n".to_owned()
        + &task("e2e", 8, &["true"])
        + "uses = { db = 1, gpu = 2 }\n\n"
        + &task("test", 6, &["true"])
        + "min_weight = 2\n\n"
        + &task("lint", 1, &["true"]);
    let sandbox = Sandbox::new(4, &tasks);
    let machine = fs::read_to_string(&sandbox.machine_config).unwrap();
    fs::write(&sandbox.machine_config, machine + "[resources]\ndb = 3\n").unwrap();
    fs::remove_dir(&sandbox.state).unwrap();
    let output = sandbox.run(&["check"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    let row = |name: &str| {
        let row = out.lines().find(|line| line.starts_with(name)).unwrap();
        let cells = row
            .split("  ")
            .map(str::trim)
            .filter(|cell| !cell.is_empty());
        cells.skip(1).collect::<Vec<_>>()
    };
    assert_eq!(row("e2e "), ["8 (counts as 4)", "db=1,gpu=2"]);
    assert_eq!(row("test "), ["6 (counts as 4) (from 2)", "-"]);
    assert_eq!(row("lint "), ["1", "-"]);
    assert_eq!(row("db "), ["3 (machine config)", "1"]);
    assert_eq!(row("gpu "), ["no limit", "no limit"]);
    let warnings: Vec<&str> = out.lines().filter(|l| l.starts_with("warning: ")).collect();
    assert_eq!(warnings.len(), 1, "{out}");
    assert!(
        warnings[0].contains("`e2e` takes the whole machine"),
        "{out}"
    );
    assert!(!sandbox.state.exists());

    fs::write(&sandbox.machine_config, "capasity = 4\n").unwrap();
    assert_eq!(sandbox.run(&["check"]).status.code(), Some(125));
}

/// A job of a scenario on a machine of 8 cores, waiting, with `changes`.
fn job(id: u32, weight: u32, changes: Value) -> Value {
    let mut job = json!({
        "id": id, "state": "waiting", "task": "t", "weight": weight, "cores": null, "uses": {},
        "checkout": "/repo", "capacity": 8, "adapts_to_outside_cpu": true, "measure_only": false,
    });
    let fields = job.as_object_mut().unwrap();
    fields.extend(changes.as_object().unwrap().clone());
    job
}

/// What the rule makes of each job, or what is wrong with the scenario.
fn judged(cpu: Value, jobs: &[Value]) -> Result<Vec<String>, String> {
    let sandbox = Sandbox::new(4, "");
    let file = sandbox.path("scenario.json");
    fs::write(
        &file,
        json!({"format": 2, "cpu": cpu, "jobs": jobs}).to_string(),
    )
    .unwrap();
    let output = sandbox.run(&["check", "--scenario", file.to_str().unwrap()]);
    if output.status.success() {
        let out = stdout(&output);
        Ok(out.lines().skip(1).map(str::to_owned).collect())
    } else {
        assert_eq!(output.status.code(), Some(125));
        Err(stderr(&output))
    }
}

#[test]
fn a_scenario_is_judged_as_the_queue_it_was_captured_from() {
    let sandbox = Sandbox::new(4, "");
    let tasks = sh_task("hold", 3, &sandbox.hold_script("hold"))
        + &task("e2e", 4, &["true"])
        + &task("lint", 1, &["true"]);
    fs::write(sandbox.repo.join(".loadmaster.toml"), tasks).unwrap();
    let mut holder = sandbox.spawn(&["run", "hold"]);
    wait_until("the task to start", || sandbox.started("hold"));
    let mut waiter = sandbox.spawn(&["run", "e2e"]);
    sandbox.wait_for_state("e2e", "waiting");
    let captured = sandbox.path("status.json");
    fs::write(&captured, sandbox.run(&["status", "--json"]).stdout).unwrap();
    sandbox.release("hold");
    assert!(wait(&mut holder).success() && wait(&mut waiter).success());

    let output = sandbox.run(&["check", "--scenario", captured.to_str().unwrap()]);
    let out = stdout(&output);
    assert_eq!(
        out.lines().skip(1).collect::<Vec<_>>(),
        [
            "#1 `hold` holds 3 cores",
            "#2 `e2e` waits for 4 cores (3 of 4 in use by #1 `hold`)",
        ],
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_scenario_gives_the_cpu_busy_outside_the_queue_and_kinds_of_jobs() {
    let adapts = [job(7, 4, json!({"min_weight": 1}))];
    let start = |cores: &str| Ok(vec![format!("#7 `t` starts now with {cores}")]);
    assert_eq!(judged(Value::Null, &adapts), start("4 cores"));
    // The capacity leaves 6 of 14 cores free, and 6 more are busy.
    let busy = json!({"cores": 14, "busy_beyond_running_jobs": 12});
    assert_eq!(judged(busy.clone(), &adapts), start("2 cores"));

    let jobs = [
        job(3, 12, json!({"state": "parked", "measure_only": true})),
        job(1, 8, json!({"state": "orphaned", "cores": 8})),
        job(2, 8, json!({})),
    ];
    let judged = judged(busy, &jobs).unwrap();
    assert_eq!(judged[0], "#1 `t` holds 8 cores");
    assert!(judged[1].starts_with("#2 `t` waits for 8 cores"));
    assert_eq!(
        judged[2],
        "#3 `t` would start, if resumed now, with 8 cores"
    );
}

#[test]
fn a_scenario_that_no_queue_can_be_in_is_refused() {
    for (jobs, why) in [
        (
            vec![job(1, 8, json!({})), job(1, 1, json!({}))],
            "two jobs have the ID 1",
        ),
        (vec![job(1, 8, json!({"min_weight": 0}))], "min_weight 0"),
        (vec![job(1, 8, json!({"min_weight": 9}))], "min_weight 9"),
        (
            vec![job(1, 8, json!({"state": "running"}))],
            "without `cores`",
        ),
        (vec![job(1, 8, json!({"state": "gone"}))], "line 1 column"),
    ] {
        let error = judged(Value::Null, &jobs).unwrap_err();
        assert!(error.contains(why), "{error}");
    }
    let sandbox = Sandbox::new(4, "");
    let file = sandbox.path("scenario.json");
    fs::write(&file, r#"{"format": 1, "jobs": []}"#).unwrap();
    let output = sandbox.run(&["check", "--scenario", file.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(125));
    assert!(stderr(&output).contains("format 2"), "{}", stderr(&output));
}
