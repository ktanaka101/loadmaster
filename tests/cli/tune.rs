//! `loadmaster tune` replays this machine's checks with other settings of this
//! repository's tasks.

use std::fs;

use serde_json::json;

use crate::sandbox::*;

#[test]
fn other_weights_are_replayed_beside_the_current_ones() {
    let sandbox = Sandbox::new(
        4,
        "tasks.test = { weight = 4, min_weight = 4, cmd = ['true'] }",
    );
    // A `test` every second, each 5 s long and keeping 1.5 cores busy, and one in
    // ten of another repository.
    let record = |i: u32| {
        let whose = if i % 10 == 9 {
            "/theirs".as_ref()
        } else {
            &*sandbox.repo
        };
        json!({
            "job": i, "task": "test", "weight": 4, "capacity": 4, "measure_only": false,
            "dir": whose, "checkout": whose, "workload": whose, "args": [],
            "outcome": "exited", "ok": true, "exit_code": 0, "signal": null, "load": null,
            "queued_at": 1_000 * i, "wait_ms": 0, "run_ms": 5_000, "cpu_ms": 7_500,
        })
    };
    let log = |checks| {
        let lines: String = (0..checks).map(|i| format!("{}\n", record(i))).collect();
        fs::write(sandbox.path("state/history.jsonl"), lines).unwrap();
    };
    log(19);
    assert_eq!(sandbox.json("tune")["replayed"], false);

    log(30);
    // Taken together, whatever their order.
    let tuned = sandbox.json("tune --set test.min_weight=none --set test.weight=1");
    assert_eq!(
        (&tuned["checks"], &tuned["of_this_repository"]),
        (&json!(30), &json!(27))
    );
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
    let text = sandbox.run("tune").stdout;
    let to_paste = "[tasks.test] weight = 2, min_weight = 2";
    assert!(text.contains(to_paste), "{text}");
}

#[test]
fn a_change_that_no_config_could_have_is_refused() {
    let sandbox = Sandbox::new(
        4,
        "tasks.test = { weight = 8, min_weight = 8, cmd = ['true'] }",
    );
    for (set, code) in [
        ("test.min_weight=1", 0),
        ("test.weight=9", 0),
        ("test.weight=7", 125),
        ("test.weight=0", 125),
        ("test.cores=2", 125),
        ("nope.weight=2", 125),
        ("test", 125),
    ] {
        sandbox.start(&format!("tune --set {set}")).exits(code);
    }
}
