//! What asks a running `loadmaster` to stop goes to the whole process group of its
//! task, and what the task leaves running outside that group is named.

use std::fs;
use std::os::unix::process::CommandExt;
use std::thread;
use std::time::Duration;

use rusqlite::Connection;

use crate::sandbox::*;

/// `hold` logs each signal, and goes on.
const CONFIG: &str = "
    tasks.hold = { weight = 4, stop_signal = 'SIGINT', cmd = ['sh', '-c', '''
        for signal in HUP INT TERM; do trap \"echo $signal >> signals\" $signal; done; . hold
    '''] }
    tasks.next = { weight = 4, cmd = ['touch', 'ran'] }
";

#[test]
fn a_sigterm_goes_to_the_task_once_as_its_stop_signal() {
    let sandbox = Sandbox::new(4, CONFIG);
    let mut hold = sandbox.hold("hold");
    // Any other goes as it came, and is no stop.
    hold.signal(libc::SIGHUP);
    until(|| sandbox.read("signals") == "HUP\n");
    hold.signal(libc::SIGTERM);
    until(|| sandbox.read("signals") == "HUP\nINT\n");
    hold.signal(libc::SIGTERM);
    thread::sleep(Duration::from_millis(300));
    sandbox.release("hold");
    let said = hold.exits(0).stderr;
    assert!(said.contains("`hold` stopped as asked in "), "{said}");
    assert_eq!(sandbox.read("signals"), "HUP\nINT\n");
    assert_eq!(sandbox.history()[0]["stopped"], true);
}

#[test]
fn ctrl_c_goes_to_the_task_each_time_and_is_its_stop() {
    let sandbox = Sandbox::new(4, CONFIG);
    let mut hold = sandbox.hold("hold");
    for signals in ["INT\n", "INT\nINT\n"] {
        hold.signal(libc::SIGINT);
        until(|| sandbox.read("signals") == signals);
    }
    hold.signal(libc::SIGTERM);
    thread::sleep(Duration::from_millis(300));
    sandbox.release("hold");
    hold.exits(0);
    assert_eq!(sandbox.read("signals"), "INT\nINT\n");
}

#[test]
fn every_process_of_the_group_gets_it_and_the_exit_code_is_the_tasks() {
    // The trap waits for the `sleep`, which lasts longer than a test may.
    let sandbox = Sandbox::new(
        4,
        "
        tasks.serve = { weight = 1, cmd = ['sh', '-c', '''
            trap \"exit 42\" TERM; sh -c \"touch ready; exec sleep 100\"
        '''] }
        ",
    );
    let mut serve = sandbox.start("run serve");
    until(|| sandbox.repo.join("ready").exists());
    serve.signal(libc::SIGTERM);
    serve.exits(42);
}

#[test]
fn a_signal_that_was_ignored_stays_so_unless_it_is_the_stop_signal() {
    let sandbox = Sandbox::new(4, CONFIG);
    let mut hold = sandbox.loadmaster("run hold");
    // As under `nohup`, and in a job that a script runs in the background.
    // SAFETY: signal is async-signal-safe.
    unsafe { hold.pre_exec(|| ignore(libc::SIGHUP).and_then(|()| ignore(libc::SIGINT))) };
    let mut hold = sandbox.held(hold, "hold");
    hold.signal(libc::SIGHUP);
    let group = sandbox.job("hold")["pgid"].as_u64().unwrap();
    assert!(signal(group, libc::SIGHUP, true));
    hold.signal(libc::SIGTERM);
    until(|| sandbox.read("signals") == "INT\n");
    sandbox.release("hold");
    hold.exits(0);
}

#[test]
fn asked_to_stop_while_it_waits_a_job_leaves_the_line() {
    let sandbox = Sandbox::new(4, CONFIG);
    let mut hold = sandbox.hold("hold");
    for (signal, code) in [(libc::SIGTERM, 143), (libc::SIGINT, 130)] {
        let mut next = sandbox.wait_in_line("next");
        next.signal(signal);
        next.exits(code);
        assert_eq!(sandbox.history().last().unwrap()["outcome"], "interrupted");
        let status = sandbox.json("status");
        assert_eq!(status["jobs"].as_array().unwrap().len(), 1);
        assert_eq!(status["reclaimed"], 0);
    }
    sandbox.release("hold");
    hold.exits(0);
    assert!(!sandbox.repo.join("ran").exists());
}

#[test]
fn a_signal_as_the_command_exits_goes_to_what_it_left() {
    let sandbox = Sandbox::new(
        4,
        "
        tasks.hold = { weight = 1, cmd = ['sh', '-c', '''
            sh -c '
                for signal in HUP TERM; do trap \"echo $signal >> signals\" $signal; done
                . hold
            ' - rest &
            trap : TERM; . hold
        '''] }
        ",
    );
    let mut hold = sandbox.hold("hold");
    until(|| sandbox.path("rest.started").exists());
    let queue = Connection::open(sandbox.path("state/queue-v4.db")).unwrap();
    queue.execute_batch("BEGIN IMMEDIATE").unwrap();
    // So that it finds both at one look.
    hold.signal(libc::SIGSTOP);
    sandbox.release("hold");
    thread::sleep(Duration::from_millis(300));
    hold.signal(libc::SIGTERM);
    hold.signal(libc::SIGCONT);
    // At once: whoever asks for a stop may kill `loadmaster` soon after.
    until(|| sandbox.read("signals") == "TERM\n");
    until(|| hold.stderr().contains("its slot stays taken"));
    hold.signal(libc::SIGHUP);
    queue.execute_batch("COMMIT").unwrap();
    hold.exits(0);
    until(|| sandbox.read("signals") == "TERM\nHUP\n");
    sandbox.release("rest");
}

fn pid_of_stray(sandbox: &Sandbox) -> u64 {
    let pid = fs::read_to_string(sandbox.path("stray.started")).unwrap();
    pid.trim().parse().unwrap()
}

#[test]
fn a_process_left_outside_the_group_is_named_and_holds_no_slot() {
    // Long enough for a look at what a task started, which comes every second.
    let sandbox = Sandbox::new(
        4,
        "
        tasks.leaves = { weight = 1, cmd = ['sh', '-c', 'apart hold stray & sleep 3'] }
        tasks.tidy = { weight = 1, cmd = ['sh', '-c', '''
            apart sh -c \"while kill -0 $$; do sleep 0.05; done\" & sleep 3
        '''] }
        ",
    );
    let mut tidy = sandbox.start("run tidy");
    let said = sandbox.run("run leaves").stderr;
    let named = format!(
        "warning: `leaves` exited, but processes it started outside its process group are still \
         running ({} `",
        pid_of_stray(&sandbox)
    );
    assert!(said.contains(&named), "{said}");
    sandbox.release("stray");
    let said = tidy.exits(0).stderr;
    assert!(!said.contains("warning"), "{said}");
    assert!(sandbox.jobs().is_empty());
}

#[test]
fn a_process_that_left_the_group_just_before_a_stop_is_named_too() {
    let sandbox = Sandbox::new(
        4,
        "
        tasks.leaves = { weight = 1, cmd = ['sh', '-c', '''
            sleep 0.3; sh -c \"apart hold stray & wait\" & wait
        '''] }
        ",
    );
    let mut leaves = sandbox.start("run leaves");
    until(|| sandbox.path("stray.started").exists());
    leaves.signal(libc::SIGTERM);
    let said = leaves.exits(143).stderr;
    let named = format!("still running ({} `", pid_of_stray(&sandbox));
    assert!(said.contains(&named), "{said}");
    sandbox.release("stray");
}
