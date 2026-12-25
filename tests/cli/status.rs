//! `loadmaster status`: the whole queue as JSON, for tools, and in words what concerns
//! the checkout that it runs in.

use std::fs;

use serde_json::{Value, json};

use crate::sandbox::*;

/// With "#" for each number that differs from run to run.
fn steady(value: Value) -> Value {
    let varies = |name: &str| {
        let names = ["pid", "pgid", "load_average", "start_limit"];
        names.contains(&name) || name.ends_with("_ms") || name.starts_with("busy_")
    };
    let steady_field = |(name, value): (String, Value)| {
        let value = match value {
            Value::Number(_) if varies(&name) => json!("#"),
            value => steady(value),
        };
        (name, value)
    };
    match value {
        Value::Object(fields) => fields.into_iter().map(steady_field).collect(),
        Value::Array(values) => values.into_iter().map(steady).collect(),
        value => value,
    }
}

/// `value` with some fields of its own.
fn with(mut value: Value, changes: Value) -> Value {
    let Value::Object(changes) = changes else {
        unreachable!()
    };
    value.as_object_mut().unwrap().extend(changes);
    value
}

/// This is format 2: a field may be added, but any other change needs another format.
#[test]
fn the_json_lists_every_job_with_why_it_waits() {
    let config = "
        resources.db = { capacity = 1, per_checkout = 1 }
        tasks.e2e = { weight = 9, min_weight = 2, uses.db = 1, cmd = ['true'] }
        tasks.fails = { weight = 1, cmd = ['false'] }
        tasks.hold = { weight = 2, uses.db = 1, cmd = ['hold'] }
        tasks.leaves = { weight = 1, cmd = ['sh', '-c', 'hold leaves & exit 3'] }
        tasks.lint = { weight = 1, cmd = ['true'] }
    ";
    let sandbox = Sandbox::new(4, config);
    let other = sandbox.checkout("other", config);
    sandbox.start("run fails").exits(1);
    for _ in 0..3 {
        other.run("run lint");
    }
    sandbox.hold("leaves").exits(3);
    let mut hold = other.hold("hold");
    let mut e2e = sandbox.start("run e2e -- a b");
    until(|| sandbox.job("e2e")["state"] == "waiting");
    other.start("run lint --max-wait 0").exits(75);
    // What holds from now on; the jobs in line keep what they got there with.
    sandbox.configure_machine("capacity = 4\nresources.db = 3\n");

    let mut status = steady(sandbox.json("status"));
    let cpu = status["cpu"].as_object_mut().unwrap();
    assert!(cpu.remove("cores").unwrap().is_u64());
    let left_behind = status["jobs"][0]["processes"].take();
    assert_eq!(left_behind[0]["pid"], "#");
    assert!(left_behind[0]["name"].is_string());
    let job = json!({
        "args": [],
        "min_weight": 1,
        "cores": null,
        "uses": {},
        "dir": sandbox.repo,
        "checkout": sandbox.repo,
        "same_checkout": true,
        "capacity": 4,
        "adapts_to_outside_cpu": false,
        "measure_only": false,
        "pid": null,
        "pgid": null,
        "state_since_ms": "#",
        "enqueued_at_ms": "#",
        "started_at_ms": null,
        "parked_at_ms": null,
        "processes": null,
        "wait": null,
        "usual_run": null,
    });
    let job = |changes| with(job.clone(), changes);
    let others_job = |changes| {
        let theirs = json!({
            "dir": other.repo,
            "checkout": other.repo,
            "same_checkout": false,
        });
        with(job(theirs), changes)
    };
    let in_use = json!({
        "limit_set_by": null,
        "reason": "in_use",
        "cpu_outside": null,
    });
    let one_db = json!({"db": {"amount": 1, "capacity": 1, "per_checkout": 1}});
    let expected = json!({
        "format": 2,
        "protocol": 2,
        "moving": null,
        "other_queues": [],
        "capacity": 4,
        "capacity_source": format!("set in {}", sandbox.path("machine.toml").display()),
        "measure_only": false,
        "cores_in_use": 3,
        "cpu": {"busy_beyond_running_jobs": "#", "start_limit": "#"},
        "load_average": "#",
        "resources": [{"name": "db", "in_use": 1, "capacity": 3}],
        "reclaimed": 0,
        "jobs": [
            job(json!({
                "id": 5,
                "state": "lingering",
                "task": "leaves",
                "weight": 1,
                "cores": 1,
                "pgid": "#",
                "started_at_ms": "#",
            })),
            others_job(json!({
                "id": 6,
                "state": "running",
                "task": "hold",
                "weight": 2,
                "min_weight": 2,
                "cores": 2,
                "uses": one_db,
                "pid": "#",
                "pgid": "#",
                "started_at_ms": "#",
            })),
            job(json!({
                "id": 7,
                "state": "waiting",
                "task": "e2e",
                "args": ["a", "b"],
                "weight": 4,
                "min_weight": 2,
                "uses": one_db,
                "pid": "#",
                "wait": {
                    "starts_now": false,
                    "cores": null,
                    "ahead": 0,
                    "for": [
                        with(in_use.clone(), json!({
                            "need": "cores",
                            "resource": null,
                            "amount": 2,
                            "used": 3,
                            "limit": 4,
                            "held_by": [5, 6],
                        })),
                        with(in_use, json!({
                            "need": "resource",
                            "resource": "db",
                            "amount": 1,
                            "used": 1,
                            "limit": 1,
                            "held_by": [6],
                        })),
                    ],
                    "text": "2 cores (3 of 4 in use by #5 `leaves` and #6 `hold`) and \
                             `db` (1 of 1 in use by #6 `hold`)",
                },
            })),
            others_job(json!({
                "id": 8,
                "state": "parked",
                "task": "lint",
                "weight": 1,
                "parked_at_ms": "#",
                "wait": {
                    "starts_now": false,
                    "cores": null,
                    "ahead": 1,
                    "for": [{
                        "need": "cores",
                        "resource": null,
                        "amount": 1,
                        "used": 5,
                        "limit": 4,
                        "limit_set_by": null,
                        "reason": "beside_start",
                        "start": 7,
                        "beside": [5],
                    }],
                    "text": "1 core (5 of 4 could be in use when #7 `e2e` starts, beside #5 \
                             `leaves`)",
                },
                "usual_run": {"median_ms": "#", "runs": 3, "latest_at_ms": "#"},
            })),
        ],
        "recent": [{
            "id": 1,
            "task": "fails",
            "result": "failed",
            "exit_code": 1,
            "run_ms": "#",
            "wait_ms": "#",
            "ended_at_ms": "#",
        }],
    });
    assert_eq!(status, expected, "{status:#}\n{expected:#}");
    let text = sandbox.run("status --all").stdout;
    let e2e_waits = "#7 waiting `e2e` (weight 4, from 2), using `db`, for ";
    assert!(text.contains(e2e_waits), "{text}");
    // The usual run time is told of jobs that run.
    assert!(!text.contains("usually"), "{text}");

    sandbox.release("leaves");
    sandbox.release("hold");
    hold.exits(0);
    e2e.exits(0);
}

#[test]
fn a_kept_place_says_whether_it_would_start_now() {
    let sandbox = Sandbox::new(
        4,
        "
        tasks.hold = { weight = 4, cmd = ['hold'] }
        tasks.next = { weight = 3, cmd = ['true'] }
        ",
    );
    let mut hold = sandbox.hold("hold");
    sandbox.start("run next --max-wait 0").exits(75);
    let next = || sandbox.job("next")["wait"].clone();
    assert_eq!(next()["starts_now"], false);
    sandbox.release("hold");
    hold.exits(0);
    let expected = json!({
        "starts_now": true,
        "cores": 3,
        "ahead": null,
        "for": [],
        "text": "about to start",
    });
    assert_eq!(next(), expected);
}

/// Such as "#1 running `lint`", for each job that is listed.
fn listed(status: &str) -> Vec<String> {
    let jobs = status.lines().filter(|line| line.starts_with('#'));
    jobs.map(|line| line.split(' ').take(3).collect::<Vec<_>>().join(" "))
        .collect()
}

#[test]
fn the_text_is_about_this_checkout_and_the_jobs_ahead_of_its_own() {
    let sandbox = Sandbox::new(
        4,
        "
        resources.db.capacity = 1
        tasks.unit = { weight = 1, uses.db = 1, cmd = ['true'] }
        ",
    );
    let other = sandbox.checkout(
        "other",
        "
        resources.db.capacity = 1
        tasks.serve = { weight = 1, cmd = ['hold', 'serve'] }
        tasks.e2e = { weight = 1, uses.db = 1, cmd = ['hold', 'e2e'] }
        tasks.whole = { weight = 4, cmd = ['true'] }
        tasks.late = { weight = 4, cmd = ['true'] }
        ",
    );
    let idle = sandbox.checkout("idle", "");
    let empty = sandbox.run("status").stdout;
    assert!(empty.ends_with(": 0 in use\nno jobs\n"), "{empty}");
    let mut runs = [
        other.hold("serve"),
        other.hold("e2e"),
        other.wait_in_line("whole"),
        sandbox.wait_in_line("unit"),
        other.wait_in_line("late"),
    ];

    let here = sandbox.run("status").stdout;
    assert_eq!(
        listed(&here),
        [
            "#1 running `serve`",
            "#2 running `e2e`",
            "#3 waiting `whole`",
            "#4 waiting `unit`"
        ]
    );
    let rest = "not listed: 1 job of other checkouts (1 waiting) ";
    assert!(here.contains(rest), "{here}");
    let why = "from this checkout: 1 waiting job ahead; waits for 1 core (4 of 4 could be in use when #3 \
               `whole` starts) and `db` (1 of 1 in use by #2 `e2e`)\n";
    assert!(here.contains(why), "{here}");
    assert_eq!(here.matches("waits for ").count(), 1, "{here}");
    assert!(here.contains("\n`db`: 1 of 1 in use\n"), "{here}");

    let none = idle.run("status").stdout;
    assert_eq!(listed(&none), Vec::<String>::new());
    let rest = "no jobs of this checkout; 5 jobs of other checkouts (2 running, 3 waiting): ";
    assert!(none.contains(rest), "{none}");

    let all = sandbox.run("status --all").stdout;
    let mut elsewhere = sandbox.loadmaster("status");
    elsewhere.current_dir(sandbox.path(""));
    let elsewhere = Process::start(elsewhere).exits(0).stdout;
    for every in [all, elsewhere] {
        assert_eq!(listed(&every).len(), 5, "{every}");
        assert_eq!(every.matches("waits for ").count(), 3, "{every}");
    }
    other.release("serve");
    other.release("e2e");
    for run in &mut runs {
        run.exits(0);
    }
}

#[test]
fn the_text_says_what_became_of_the_latest_checks_of_this_checkout() {
    let sandbox = Sandbox::new(
        4,
        "
        tasks.passes = { weight = 1, cmd = ['true'] }
        tasks.fails = { weight = 1, cmd = ['sh', '-c', 'exit 3'] }
        tasks.hold = { weight = 4, cmd = ['hold'] }
        ",
    );
    let ended = || -> Vec<String> {
        let status = sandbox.run("status").stdout;
        let (_, ended) = status
            .split_once("\nended lately, from this checkout:\n")
            .unwrap();
        ended.lines().map(str::to_owned).collect()
    };
    let ids = || -> Vec<String> {
        let id = |line: String| line.split(' ').next().unwrap().to_owned();
        ended().into_iter().map(id).collect()
    };
    sandbox.run("run passes");
    let log = sandbox.path("state/history.jsonl");
    let mut hour_old = sandbox.history().remove(0);
    hour_old["queued_at"] = json!(hour_old["queued_at"].as_u64().unwrap() - 3_600_000);
    fs::write(&log, format!("{hour_old}\n")).unwrap();
    sandbox.start("run fails").exits(3);
    assert_eq!(ids(), ["#2"]);
    for _ in 0..5 {
        sandbox.start("run fails").exits(3);
    }
    let mut hold = sandbox.hold("hold");
    // It keeps its place, so it has not ended.
    sandbox.start("run passes --max-wait 0").exits(75);
    assert_eq!(ids(), ["#7", "#6", "#5", "#4", "#3"]);
    let latest = &ended()[0];
    assert!(latest.starts_with("#7 `fails` failed in "), "{latest}");
    assert!(latest.contains(" (exit 3), "), "{latest}");
    let other = sandbox.checkout("other", "").run("status").stdout;
    assert!(!other.contains("ended lately"), "{other}");
    sandbox.release("hold");
    hold.exits(0);
}
