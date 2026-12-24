//! While CPU is busy outside the queue, a job that agreed to it starts with fewer
//! cores, and one that the load may have made fail waits before it tries again.

use std::fs;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, params};
use serde_json::Value;

use crate::sandbox::*;

/// Waits for something, while so many of 4 cores were just measured as busy.
#[track_caller]
fn until_with(busy: f64, sandbox: &Sandbox, mut condition: impl FnMut() -> bool) {
    let queue = Connection::open(sandbox.path("state/queue-v4.db")).unwrap();
    until(|| {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let measured = "REPLACE INTO cpu (id, at, cores, outside) VALUES (1, ?1, 4, ?2)";
        let now = i64::try_from(now.as_millis()).unwrap();
        queue.execute(measured, params![now, busy]).unwrap();
        condition()
    });
}

#[test]
fn a_run_that_the_load_may_have_failed_waits_for_the_cpu_and_then_gets_in_line() {
    let config = "
        tasks.hold = { weight = 4, cmd = ['hold'] }
        tasks.lint = { weight = 2, cmd = ['true'] }
        tasks.test = { weight = 2, cmd = ['false'] }
    ";
    let sandbox = Sandbox::new(4, config);
    let other = sandbox.checkout("other", config);
    sandbox.start("run test").exits(1);
    let failed = sandbox.history().remove(0);
    // As if it had taken 4 s, while every core was busy.
    let failed_under_load = |ms_ago: u64| {
        let mut failed = failed.clone();
        failed["run_ms"] = 4_000.into();
        failed["machine_busy"] = 1_000.0.into();
        failed["queued_at"] = (failed["queued_at"].as_u64().unwrap() - ms_ago).into();
        fs::write(sandbox.path("state/history.jsonl"), format!("{failed}\n")).unwrap();
    };
    let to_its_end = |mut run: Process, code: i32| {
        until_with(4.0, &sandbox, || !run.is_running());
        run.exits(code).stderr
    };
    let waits = |said: &str| said.contains(" waits for the CPU outside the queue");

    // The machine config says that it does not count.
    failed_under_load(0);
    assert!(!waits(&to_its_end(sandbox.start("run test"), 1)));
    sandbox.configure_machine("capacity = 4\n");
    // It was long ago, another task, or elsewhere.
    failed_under_load(3_600_000);
    assert!(!waits(&to_its_end(sandbox.start("run test"), 1)));
    failed_under_load(0);
    assert!(!waits(&to_its_end(sandbox.start("run lint"), 0)));
    assert!(!waits(&to_its_end(other.start("run test"), 1)));

    let gave_up = to_its_end(sandbox.start("run test --max-wait 1"), 75);
    assert!(gave_up.contains("not yet in line"), "{gave_up}");
    let stopped = sandbox.start("run test");
    until_with(4.0, &sandbox, || waits(&stopped.stderr()));
    stopped.signal(libc::SIGINT);
    to_its_end(stopped, 130);
    let mut test = sandbox.start("run test");
    until_with(3.0, &sandbox, || waits(&test.stderr()));
    assert!(sandbox.jobs().is_empty());
    until_with(2.0, &sandbox, || !test.is_running());
    test.exits(1);

    // A place that it kept could expire meanwhile.
    let mut hold = sandbox.hold("hold");
    sandbox.start("run test --max-wait 0").exits(75);
    failed_under_load(0);
    let mut test = sandbox.start("run test");
    until_with(4.0, &sandbox, || sandbox.job("test")["state"] == "waiting");
    sandbox.release("hold");
    hold.exits(0);
    test.exits(1);
}

/// Keep every core busy until dropped.
struct Burners(Vec<Child>);

impl Drop for Burners {
    fn drop(&mut self) {
        for burner in &mut self.0 {
            burner.kill().unwrap();
            burner.wait().unwrap();
        }
    }
}

#[test]
#[ignore = "keeps every core busy"]
fn cpu_busy_outside_the_queue_is_measured_and_told_of() {
    let cores = thread::available_parallelism().unwrap().get() as u32;
    let sandbox = Sandbox::new(
        cores,
        &format!(
            "
            tasks.mold = {{ weight = {cores}, min_weight = 1, cmd = ['sh', '-c', 'echo $LOADMASTER_WEIGHT'] }}
            tasks.fixed = {{ weight = {cores}, cmd = ['sh', '-c', 'echo $LOADMASTER_WEIGHT'] }}
            tasks.slow = {{ weight = 2, cmd = ['sh', '-c', 'sleep 3.5; exit 1'] }}
            "
        ),
    );
    sandbox.configure_machine(&format!("capacity = {cores}\n"));
    let burn = |_| {
        Command::new("sh")
            .args(["-c", "while :; do :; done"])
            .spawn()
    };
    let _burners = Burners((0..2 * cores).map(|i| burn(i).unwrap()).collect());
    thread::sleep(Duration::from_millis(500));

    let granted: u32 = sandbox.run("run mold").stdout.trim().parse().unwrap();
    assert!(granted < cores, "{granted}");
    assert_eq!(sandbox.run("run fixed").stdout, format!("{cores}\n"));
    let status = sandbox.run("status").stdout;
    assert!(status.contains(", so jobs start with at most "), "{status}");

    let slow = sandbox.start("run slow").exits(1).stderr;
    assert!(slow.contains("note: the machine's CPUs were "), "{slow}");
    assert!(
        slow.contains("next: run `loadmaster run slow` again from "),
        "{slow}"
    );

    let history = sandbox.history();
    let of = |task: &str| history.iter().find(|run| run["task"] == task).unwrap();
    assert_eq!(of("mold")["granted"], granted);
    assert_eq!(of("fixed")["granted"], Value::Null);
    let busy = of("slow")["machine_busy"].as_f64().unwrap();
    assert!(busy >= 0.95 * f64::from(cores), "{busy}");
}
