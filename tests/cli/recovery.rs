//! What a killed `loadmaster` held is free again as soon as nothing of its task
//! runs, and no sooner.

use serde_json::Value;

use crate::sandbox::*;

#[test]
fn a_slot_is_taken_while_the_task_runs_without_its_loadmaster() {
    let sandbox = Sandbox::new(
        4,
        "
        tasks.hold = { weight = 4, cmd = ['hold'] }
        tasks.next = { weight = 4, cmd = ['true'] }
        ",
    );
    let mut hold = sandbox.hold("hold");
    hold.signal(libc::SIGKILL);
    hold.exits(-libc::SIGKILL);
    let job = sandbox.job("hold");
    assert_eq!(job["state"], "orphaned");
    // Nobody saw it end.
    assert_eq!(job["state_since_ms"], Value::Null);
    let status = sandbox.run("status").stdout;
    assert!(status.contains("its loadmaster is gone; the task still runs"));
    let mut next = sandbox.wait_in_line("next");
    sandbox.release("hold");
    next.exits(0);
}

#[test]
fn a_slot_is_taken_while_processes_that_the_task_left_behind_run() {
    let sandbox = Sandbox::new(
        4,
        "
        tasks.leaves = { weight = 4, cmd = ['sh', '-c', 'hold leaves &'] }
        tasks.next = { weight = 4, cmd = ['true'] }
        ",
    );
    let said = sandbox.hold("leaves").exits(0).stderr;
    let job = sandbox.job("leaves");
    assert_eq!(job["state"], "lingering");
    let group = format!(
        "process group {}: {} `",
        job["pgid"], job["processes"][0]["pid"]
    );
    let taken = format!("still running in its process group ({group}");
    assert!(said.contains(&taken), "{said}");
    let status = sandbox.run("status").stdout;
    let why = format!("its command exited, but {group}");
    assert!(status.contains(&why), "{status}");
    let mut next = sandbox.wait_in_line("next");
    sandbox.release("leaves");
    next.exits(0);
}

#[test]
fn a_waiting_job_whose_loadmaster_was_killed_is_in_nobodys_way() {
    let sandbox = Sandbox::new(
        4,
        "
        tasks.hold = { weight = 3, cmd = ['hold'] }
        tasks.whole = { weight = 4, cmd = ['true'] }
        tasks.lint = { weight = 1, cmd = ['true'] }
        ",
    );
    let mut hold = sandbox.hold("hold");
    let whole = sandbox.wait_in_line("whole");
    let mut lint = sandbox.wait_in_line("lint");
    whole.signal(libc::SIGKILL);
    lint.exits(0);
    sandbox.release("hold");
    hold.exits(0);
}

#[test]
fn the_next_command_reclaims_what_nobody_holds() {
    let sandbox = Sandbox::new(4, "tasks.hold = { weight = 4, cmd = ['hold'] }");
    let mut hold = sandbox.hold("hold");
    let mut waits = sandbox.start("run hold");
    until(|| sandbox.jobs().len() == 2);
    waits.signal(libc::SIGKILL);
    waits.exits(-libc::SIGKILL);
    let status = sandbox.json("status");
    assert_eq!(
        (&status["reclaimed"], &status["cores_in_use"]),
        (&1.into(), &4.into())
    );

    let group = sandbox.job("hold")["pgid"].as_u64().unwrap();
    hold.signal(libc::SIGKILL);
    hold.exits(-libc::SIGKILL);
    assert!(signal(group, libc::SIGKILL, true));
    until(|| !signal(group, 0, true));
    let clean = sandbox.run("clean").stdout;
    assert!(
        clean.starts_with("reclaimed 1 job:\n  #1 `hold` "),
        "{clean}"
    );
    assert_eq!(sandbox.run("clean").stdout, "nothing to reclaim\n");
}
