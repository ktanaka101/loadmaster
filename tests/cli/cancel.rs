//! `loadmaster cancel` stops the jobs that it names, and only those, and returns once
//! they are gone.

use std::thread;
use std::time::Duration;

use serde_json::Value;

use crate::sandbox::*;

const CONFIG: &str = "
    tasks.hold = { weight = 3, stop_signal = 'SIGINT', cmd = ['sh', '-c', '''
        for signal in INT TERM; do trap \"echo $signal >> signals; exit 3\" $signal; done; . hold
    '''] }
    tasks.next = { weight = 4, cmd = ['true'] }
";

#[test]
fn a_waiting_job_leaves_the_line() {
    let sandbox = Sandbox::new(4, CONFIG);
    let mut hold = sandbox.hold("hold");
    for (id, is_stopped) in [(2, false), (3, true)] {
        let mut next = sandbox.wait_in_line("next");
        if is_stopped {
            next.signal(libc::SIGSTOP);
        }
        let canceled = sandbox.run(&format!("cancel {id}")).stdout;
        let line = format!("canceled #{id} `next` (waiting for ");
        assert!(canceled.starts_with(&line), "{canceled}");
        assert_eq!(sandbox.job("next"), Value::Null);
        next.exits(143);
    }
    assert_eq!(sandbox.job("hold")["state"], "running");
    sandbox.release("hold");
    hold.exits(0);
    let report = sandbox.run("report").stdout;
    assert!(report.contains("left out 2 checks "), "{report}");
    assert!(!report.contains("\nnext "), "{report}");
}

#[test]
fn a_running_job_gets_its_stop_signal_once() {
    for is_stopped in [false, true] {
        let sandbox = Sandbox::new(4, CONFIG);
        let mut hold = sandbox.hold("hold");
        if is_stopped {
            let group = sandbox.job("hold")["pgid"].as_u64().unwrap();
            assert!(signal(group, libc::SIGSTOP, true));
            hold.signal(libc::SIGSTOP);
        }
        let canceled = sandbox.run("cancel 1 1").stdout;
        assert!(canceled.starts_with("canceled #1 `hold` (running for "));
        assert_eq!(canceled.lines().count(), 1, "{canceled}");
        assert!(sandbox.jobs().is_empty());
        let said = hold.exits(3).stderr;
        let why = "#1 `hold` was canceled with `loadmaster cancel`\n";
        assert!(said.contains(why), "{said}");
        assert_eq!(sandbox.read("signals"), "INT\n");
    }
}

#[test]
fn a_task_whose_loadmaster_is_gone_gets_it_too() {
    let sandbox = Sandbox::new(4, CONFIG);
    let mut hold = sandbox.hold("hold");
    hold.signal(libc::SIGKILL);
    hold.exits(-libc::SIGKILL);
    sandbox.run("cancel 1");
    assert_eq!(sandbox.read("signals"), "INT\n");
}

#[test]
fn a_task_that_does_not_stop_can_be_killed() {
    let sandbox = Sandbox::new(
        4,
        "tasks.hold = { weight = 1, cmd = ['sh', '-c', 'trap \"\" TERM; . hold'] }",
    );
    let mut hold = sandbox.hold("hold");
    sandbox.run("cancel --kill 1");
    hold.exits(137);
}

#[test]
fn here_is_this_checkout_without_the_job_that_asks() {
    let sandbox = Sandbox::new(4, CONFIG);
    let other = sandbox.checkout(
        "other",
        "
        tasks.theirs = { weight = 1, cmd = ['hold', 'theirs'] }
        tasks.sweep = { weight = 1, cmd = ['sh', '-c', '''
            loadmaster cancel --here; loadmaster cancel $LOADMASTER_HELD
        '''] }
        ",
    );
    let mut theirs = other.hold("theirs");
    let mut ours = sandbox.hold("hold");
    let canceled = sandbox.run("cancel --here").stdout;
    assert!(canceled.starts_with("canceled #2 `hold` "), "{canceled}");
    ours.exits(3);
    assert_eq!(sandbox.run("cancel --here").stdout, "no jobs to cancel\n");
    assert_eq!(other.job("theirs")["state"], "running");
    other.release("theirs");
    theirs.exits(0);

    let sweep = other.run("run sweep");
    assert_eq!(sweep.stdout, "no jobs to cancel\nno jobs to cancel\n");
    let why = "not canceling job #3: this command runs in it";
    assert_eq!(sweep.stderr.matches(why).count(), 2, "{}", sweep.stderr);
}

#[test]
fn a_kept_place_is_dropped_and_an_unknown_job_named() {
    let sandbox = Sandbox::new(4, CONFIG);
    let mut hold = sandbox.hold("hold");
    sandbox.start("run next --max-wait 0").exits(75);
    let output = sandbox.run("cancel 9 2");
    assert_eq!(output.stdout, "dropped the kept place of #2 `next`\n");
    assert_eq!(output.stderr, "loadmaster: job #9 is not in the queue\n");
    assert_eq!(sandbox.job("next"), Value::Null);
    sandbox.release("hold");
    hold.exits(0);
}

/// A tool may cut its clean-up short on a second one.
#[test]
fn what_has_had_its_stop_signal_gets_no_second_one() {
    let stop_twice = |first: &str, on_stop: &str| {
        let sandbox = Sandbox::new(
            4,
            &format!(
                "
                tasks.hold = {{ weight = 1, cmd = ['sh', '-c', '''
                    sh -c 'trap \"echo TERM >> signals\" TERM; . hold' - rest &
                    trap \"{on_stop}\" TERM; . hold
                '''] }}
                "
            ),
        );
        let mut hold = sandbox.hold("hold");
        until(|| sandbox.path("rest.started").exists());
        let mut cancels = Vec::new();
        match first {
            "a SIGTERM" => hold.signal(libc::SIGTERM),
            "a cancel" => cancels.push(sandbox.start("cancel 1")),
            _ => {
                hold.signal(libc::SIGKILL);
                hold.exits(-libc::SIGKILL);
                cancels.push(sandbox.start("cancel 1"));
            }
        }
        until(|| sandbox.read("signals") == "TERM\n");
        if on_stop == "exit 3" {
            let said = hold.exits(3).stderr;
            assert!(!said.contains("outside its process group"), "{said}");
            assert_eq!(sandbox.job("hold")["state"], "lingering");
        }
        cancels.push(sandbox.start("cancel 1"));
        thread::sleep(Duration::from_secs(1));
        for cancel in &mut cancels {
            assert!(cancel.is_running());
        }
        sandbox.release("rest");
        for cancel in &mut cancels {
            cancel.exits(0);
        }
        assert_eq!(sandbox.read("signals"), "TERM\n", "{first}, {on_stop}");
    };
    thread::scope(|rounds| {
        for first in ["a SIGTERM", "a cancel", "a cancel without its loadmaster"] {
            rounds.spawn(move || stop_twice(first, "wait; exit 3"));
        }
        // It leaves something behind.
        for first in ["a SIGTERM", "a cancel"] {
            rounds.spawn(move || stop_twice(first, "exit 3"));
        }
    });
}
