//! Jobs start in line, and never take more together than there is.

use serde_json::json;

use crate::sandbox::*;

#[test]
fn the_cores_in_use_never_exceed_the_capacity() {
    let weights = [1, 2, 3, 4, 8];
    let work = "echo $LOADMASTER_WEIGHT >> log; sleep 0.1; echo -$LOADMASTER_WEIGHT >> log";
    let task = |w| format!("tasks.w{w} = {{ weight = {w}, cmd = ['sh', '-c', '{work}'] }}\n");
    let sandbox = Sandbox::new(8, &weights.map(task).concat());
    let start = |i| sandbox.start(&format!("run w{}", weights[i % weights.len()]));
    let mut runs: Vec<Process> = (0..30).map(start).collect();
    for run in &mut runs {
        run.exits(0);
    }
    let mut in_use = 0;
    let log = sandbox.read("log");
    let in_use: Vec<i32> = log
        .lines()
        .map(|cores| {
            in_use += cores.parse::<i32>().unwrap();
            in_use
        })
        .collect();
    assert_eq!(in_use.len(), 2 * runs.len());
    assert!(in_use.iter().all(|cores| (0..=8).contains(cores)), "{log}");
    // Only jobs that run together use as many as these.
    assert!(in_use.iter().any(|cores| (5..=7).contains(cores)), "{log}");
}

#[test]
fn a_job_that_would_delay_one_ahead_of_it_waits_behind_it() {
    let sandbox = Sandbox::new(
        4,
        "
        tasks.hold = { weight = 3, cmd = ['hold'] }
        tasks.whole = { weight = 4, cmd = ['sh', '-c', 'echo whole >> log'] }
        tasks.lint = { weight = 1, cmd = ['sh', '-c', 'echo lint >> log'] }
        ",
    );
    let mut hold = sandbox.hold("hold");
    let mut whole = sandbox.wait_in_line("whole");
    let mut lint = sandbox.wait_in_line("lint");
    assert_eq!(sandbox.job("lint")["wait"]["starts_now"], false);
    sandbox.release("hold");
    for run in [&mut hold, &mut whole, &mut lint] {
        run.exits(0);
    }
    assert_eq!(sandbox.read("log"), "whole\nlint\n");
}

#[test]
fn a_job_starts_ahead_of_one_that_waits_for_what_it_does_not_use() {
    let sandbox = Sandbox::new(
        8,
        "
        resources.db.capacity = 1
        tasks.hold = { weight = 2, uses.db = 1, cmd = ['hold'] }
        tasks.e2e = { weight = 2, uses.db = 1, cmd = ['true'] }
        tasks.lint = { weight = 1, cmd = ['true'] }
        ",
    );
    let mut hold = sandbox.hold("hold");
    let mut e2e = sandbox.wait_in_line("e2e");
    sandbox.run("run lint");
    assert_eq!(sandbox.job("e2e")["state"], "waiting");
    let why = "`e2e` is waiting (weight 2, next in line) for `db` (1 of 1 in use by #1 `hold`); \
               running: #1 `hold` for ";
    assert!(e2e.stderr().contains(why), "{}", e2e.stderr());
    sandbox.release("hold");
    hold.exits(0);
    e2e.exits(0);
}

#[test]
fn a_resource_is_limited_on_the_machine_and_in_each_checkout() {
    let config = "
        resources.db = { capacity = 2, per_checkout = 1 }
        tasks.hold = { weight = 1, uses.db = 1, cmd = ['hold'] }
        tasks.hold2 = { weight = 1, uses.db = 1, cmd = ['hold', 'hold2'] }
        tasks.e2e = { weight = 1, uses.db = 1, cmd = ['true'] }
    ";
    let first = Sandbox::new(8, config);
    let second = first.checkout("second", config);
    let third = first.checkout("third", config);
    let mut runs = vec![first.hold("hold"), first.wait_in_line("e2e")];
    let short_of = |checkout: &Sandbox| checkout.job("e2e")["wait"]["for"][0]["need"].clone();
    assert_eq!(short_of(&first), "checkout_resource");
    second.run("run e2e");
    runs.extend([second.hold("hold2"), third.wait_in_line("e2e")]);
    assert_eq!(short_of(&third), "resource");
    first.release("hold");
    first.release("hold2");
    for run in &mut runs {
        run.exits(0);
    }
}

#[test]
fn the_machine_config_says_how_much_there_is_and_nothing_takes_more() {
    let sandbox = Sandbox::new(
        4,
        "
        resources.db.capacity = 1
        tasks.hold = { weight = 1, uses.db = 1, cmd = ['hold'] }
        tasks.e2e = { weight = 1, uses.db = 1, cmd = ['true'] }
        tasks.all = { weight = 9, uses.db = 9, cmd = ['hold', 'all'] }
        ",
    );
    sandbox.configure_machine("capacity = 4\nadapt_to_outside_cpu = false\nresources.db = 2\n");
    let mut hold = sandbox.hold("hold");
    sandbox.run("run e2e");
    let mut waits = sandbox.wait_in_line("all");
    sandbox.release("hold");
    hold.exits(0);
    until(|| sandbox.path("all.started").exists());
    let status = sandbox.json("status");
    assert_eq!(status["cores_in_use"], 4);
    let db = json!([{"name": "db", "in_use": 2, "capacity": 2}]);
    assert_eq!(status["resources"], db);
    sandbox.release("all");
    waits.exits(0);
}

#[test]
fn a_task_with_a_min_weight_starts_with_the_cores_that_are_left() {
    let sandbox = Sandbox::new(
        4,
        "
        tasks.hold = { weight = 3, cmd = ['hold'] }
        tasks.some = { weight = 4, min_weight = 1, cmd = ['sh', '-c', 'echo $LOADMASTER_WEIGHT; hold some'] }
        tasks.all = { weight = 4, cmd = ['true'] }
        ",
    );
    let mut hold = sandbox.hold("hold");
    let mut some = sandbox.hold("some");
    sandbox.release("hold");
    hold.exits(0);
    sandbox.start("run all --max-wait 0").exits(75);
    let status = sandbox.run("status").stdout;
    let runs = "#2 running `some` with 1 of its 4 cores, for ";
    assert!(status.contains(runs), "{status}");
    sandbox.release("some");
    let some = some.exits(0);
    assert_eq!(some.stdout, "1\n");
    let started = "`some` started with 1 of its 4 cores, the most that fit now";
    assert!(some.stderr.contains(started), "{}", some.stderr);
    let history = sandbox.history();
    let granted = history.iter().find(|run| run["task"] == "some").unwrap();
    assert_eq!(granted["granted"], 1);
}
