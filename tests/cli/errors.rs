//! What cannot work is said at once, with exit code 125, and gets nothing in line.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use crate::sandbox::*;

#[track_caller]
fn refused(command: Command) -> String {
    let output = Process::start(command).exits(125);
    assert_eq!(output.stdout, "");
    output.stderr
}

#[test]
fn a_run_that_cannot_be_meant_gets_nothing_in_line() {
    let config = "
        tasks.hold = { weight = 4, cmd = ['hold'] }
        tasks.lint = { weight = 1, cmd = ['true'] }
    ";
    let sandbox = Sandbox::new(4, config);
    let mut hold = sandbox.hold("hold");
    let refused_run = |args: &str| refused(sandbox.loadmaster(&format!("run {args}")));

    let error = refused_run("lnit");
    assert!(error.contains("hold, lint"), "its tasks: {error}");
    refused_run("");
    refused_run("lint without-dashes");
    refused_run("lint --max-wait soon");
    let mut run = sandbox.loadmaster("run lint");
    run.env("LOADMASTER_MAX_WAIT", "soon");
    refused(run);

    sandbox.configure("[tasks.lint]\nweight = 1\ncmd = 'true'\n");
    let error = refused_run("lint");
    assert!(error.contains(".loadmaster.toml"), "{error}");
    assert!(error.contains("line 3"), "{error}");
    sandbox.configure(config);
    let machine = fs::read_to_string(sandbox.path("machine.toml")).unwrap();
    sandbox.configure_machine("capasity = 4\n");
    let error = refused_run("lint");
    assert!(error.contains("machine.toml"), "{error}");
    assert!(error.contains("capasity"), "{error}");
    sandbox.configure_machine(&machine);

    assert_eq!(sandbox.jobs().len(), 1);
    sandbox.release("hold");
    hold.exits(0);
}

/// A slot that nobody knows of would go to another job as well.
#[test]
fn a_task_that_cannot_be_recorded_does_not_run() {
    let does_not_run = |once: fn(&Path), why: &str| {
        let sandbox = Sandbox::new(
            4,
            "
            tasks.hold = { weight = 4, cmd = ['hold'] }
            tasks.next = { weight = 4, cmd = ['touch', 'ran'] }
            ",
        );
        let mut hold = sandbox.hold("hold");
        let mut next = sandbox.wait_in_line("next");
        once(&sandbox.path("state"));
        sandbox.release("hold");
        hold.exits(0);
        let error = next.exits(125).stderr;
        assert!(error.contains(why), "{error}");
        assert!(!sandbox.repo.join("ran").exists());
        assert_eq!(sandbox.history().last().unwrap()["outcome"], "error");
    };
    // Root may write to any file.
    if !is_root() {
        let read_only = |state: &Path| {
            let queue = state.join("queue-v4.db");
            fs::set_permissions(queue, Permissions::from_mode(0o400)).unwrap();
        };
        does_not_run(read_only, "state/queue-v4.db");
    }
    let moved = |state: &Path| fs::rename(state, state.with_extension("old")).unwrap();
    does_not_run(moved, "no longer in the queue");
}

#[test]
fn a_machine_config_that_is_named_must_be_there() {
    let sandbox = Sandbox::new(
        4,
        "tasks.lint = { weight = 1, cmd = ['sh', '-c', 'echo ${LOADMASTER_CONFIG-unset}'] }",
    );
    let mut named = sandbox.loadmaster("run lint");
    named.env("LOADMASTER_CONFIG", sandbox.path("machien.toml"));
    assert!(refused(named).contains("machien.toml"));

    let mut default = sandbox.loadmaster("run lint");
    default
        .env_remove("LOADMASTER_CONFIG")
        .env("XDG_CONFIG_HOME", sandbox.path("xdg"));
    assert_eq!(Process::start(default).exits(0).stdout, "unset\n");
}

#[test]
fn without_a_home_it_does_not_guess_where_the_queue_is() {
    let sandbox = Sandbox::new(4, "");
    // It only reads, should it find the real one.
    let mut report = sandbox.loadmaster("report");
    for name in ["LOADMASTER_STATE_DIR", "XDG_STATE_HOME", "HOME"] {
        report.env_remove(name);
    }
    assert!(refused(report).contains("set HOME"));
}

#[test]
fn a_state_directory_that_it_may_not_write_is_named() {
    // Root may write anywhere.
    if is_root() {
        return;
    }
    let sandbox = Sandbox::new(4, "tasks.lint = { weight = 1, cmd = ['true'] }");
    let [empty, with_a_queue] = ["empty", "with-a-queue"].map(|name| sandbox.path(name));
    fs::create_dir(&empty).unwrap();
    let mut first = sandbox.loadmaster("run lint");
    first.env("LOADMASTER_STATE_DIR", &with_a_queue);
    Process::start(first).exits(0);
    let allow = |mode| {
        for dir in [&empty, &with_a_queue] {
            fs::set_permissions(dir, Permissions::from_mode(mode)).unwrap();
        }
    };
    allow(0o500);
    for dir in [&empty.join("state"), &empty, &with_a_queue] {
        for args in ["run lint", "status"] {
            let mut command = sandbox.loadmaster(args);
            command.env("LOADMASTER_STATE_DIR", dir);
            let error = refused(command);
            let named = format!("cannot write to the state directory {}", dir.display());
            assert!(error.contains(&named), "{error}");
        }
    }
    allow(0o700);

    fs::create_dir(sandbox.path("state/queue-v4.db")).unwrap();
    let error = refused(sandbox.loadmaster("status"));
    assert!(!error.contains("cannot write"), "{error}");
}
