//! `loadmaster tune` replays this machine's checks with other settings of this
//! repository's tasks.

mod common;

use std::fs;

use common::*;
use serde_json::{Value, json};

#[test]
fn other_weights_are_replayed_beside_the_current_ones() {
    let sandbox = Sandbox::new(4, &(task("test", 4, &["true"]) + "min_weight = 4\n"));
    // A `test` every second, each 5 s long and keeping 1.5 cores busy.
    let checkout = fs::canonicalize(&sandbox.repo).unwrap();
    let record = |i: u32| {
        json!({
            "job": i, "task": "test", "weight": 4, "capacity": 4, "measure_only": false,
            "dir": checkout, "checkout": checkout, "workload": checkout, "args": [],
            "outcome": "exited", "ok": true, "exit_code": 0, "signal": null, "load": null,
            "queued_at": 1_000 * i, "wait_ms": 0, "run_ms": 5_000, "cpu_ms": 7_500,
        })
    };
    let history = |checks| {
        let lines: String = (0..checks).map(|i| format!("{}\n", record(i))).collect();
        fs::write(sandbox.state.join("history.jsonl"), lines).unwrap();
    };
    let tune = |sets: &[&str]| -> Value {
        let sets = sets.iter().flat_map(|set| ["--set", set]);
        let args: Vec<&str> = ["tune", "--json"].into_iter().chain(sets).collect();
        serde_json::from_slice(&sandbox.run(&args).stdout).unwrap()
    };
    history(19);
    assert_eq!(tune(&[])["replayed"], false);

    history(30);
    // Taken together, whatever their order.
    let tuned = tune(&["test.min_weight=none", "test.weight=1"]);
    let scenario = |at: usize| {
        let scenario = &tuned["scenarios"][at];
        (
            scenario["name"].as_str().unwrap(),
            scenario["settings"]["test"].clone(),
            scenario["wait_ms"]["median"].as_u64().unwrap(),
            scenario["over_capacity"].as_f64().unwrap(),
        )
    };
    // One at a time, two at a time, and as many as there are, which keep more than
    // 4 cores busy.
    let [current, measured, yours] = [0, 1, 2].map(scenario);
    assert_eq!(current.0, "current");
    assert_eq!(current.1, json!({"weight": 4, "min_weight": 4}));
    assert_eq!(measured.0, "measured weights");
    assert_eq!(measured.1, json!({"weight": 2, "min_weight": 2}));
    assert_eq!(yours.0, "your changes");
    assert_eq!(yours.1, json!({"weight": 1, "min_weight": null}));
    assert!(current.2 > measured.2 && measured.2 > yours.2, "{tuned:#}");
    assert_eq!((current.3, measured.3), (0.0, 0.0));
    assert!(yours.3 > 0.0, "{tuned:#}");
    let text = stdout(&sandbox.run(&["tune"]));
    assert!(
        text.contains("[tasks.test] weight = 2, min_weight = 2"),
        "{text}"
    );
}

#[test]
fn a_change_that_no_config_could_have_is_refused() {
    let sandbox = Sandbox::new(4, &(task("test", 8, &["true"]) + "min_weight = 8\n"));
    for (set, is_valid) in [
        ("test.min_weight=1", true),
        ("test.weight=9", true),
        ("test.weight=7", false),
        ("test.weight=0", false),
        ("test.cores=2", false),
        ("nope.weight=2", false),
        ("test", false),
    ] {
        let output = sandbox.run(&["tune", "--set", set]);
        let code = if is_valid { 0 } else { 125 };
        assert_eq!(
            output.status.code(),
            Some(code),
            "{set}: {}",
            stderr(&output)
        );
    }
}
