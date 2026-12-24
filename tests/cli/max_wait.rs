//! A run gives up with exit code 75 after `--max-wait`, and its place in line is
//! kept for a re-run.

use std::fs;
use std::thread;
use std::time::{Duration, Instant};

use crate::sandbox::*;

const CONFIG: &str = "
    tasks.hold = { weight = 4, cmd = ['hold'] }
    tasks.test = { weight = 4, cmd = ['sh', '-c', 'echo test $0 >> log'] }
    tasks.lint = { weight = 4, cmd = ['sh', '-c', 'echo lint >> log'] }
";

#[test]
fn the_same_command_resumes_the_place_that_was_kept() {
    let sandbox = Sandbox::new(4, CONFIG);
    let mut hold = sandbox.hold("hold");
    let since = Instant::now();
    let gave_up = sandbox.start("run test --max-wait 1 -- a").exits(75).stderr;
    assert!(since.elapsed() >= Duration::from_secs(1));
    let next = format!(
        "next: run `loadmaster run test --max-wait 1 -- a` again from {} within 120s",
        sandbox.repo.display()
    );
    assert!(gave_up.contains(&next), "{gave_up}");
    assert_eq!(sandbox.job("test")["state"], "parked");
    assert_eq!(sandbox.history()[0]["outcome"], "gave_up");

    let mut lint = sandbox.wait_in_line("lint");
    // One asks for something else, and one from elsewhere.
    sandbox.start("run test --max-wait 0 -- b").exits(75);
    let below = sandbox.repo.join("below");
    fs::create_dir(&below).unwrap();
    let mut from_below = sandbox.loadmaster("run test --max-wait 0 -- a");
    from_below.current_dir(&below);
    Process::start(from_below).exits(75);
    let status = sandbox.run("status").stdout;
    let kept = format!(", from {}: gave up waiting; ", below.display());
    assert!(status.contains(&kept), "{status}");
    let mut again = sandbox.start("run test -- a");
    until(|| again.stderr().contains("resumed its place in line"));
    sandbox.release("hold");
    for run in [&mut hold, &mut again, &mut lint] {
        run.exits(0);
    }
    assert_eq!(sandbox.read("log"), "test a\nlint\n");
}

#[test]
fn the_environment_sets_the_limit_and_an_empty_one_is_none() {
    let sandbox = Sandbox::new(4, CONFIG);
    let with_limit = |secs| {
        let mut run = sandbox.loadmaster("run test");
        run.env("LOADMASTER_MAX_WAIT", secs);
        Process::start(run)
    };
    with_limit("0").exits(0);
    let mut hold = sandbox.hold("hold");
    with_limit("0").exits(75);
    let mut waits = with_limit("");
    until(|| sandbox.job("test")["state"] == "waiting");
    thread::sleep(Duration::from_millis(300));
    assert!(waits.is_running());
    sandbox.release("hold");
    hold.exits(0);
    waits.exits(0);
}
