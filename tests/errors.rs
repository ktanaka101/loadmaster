//! What cannot work is said at once, with exit code 125, and gets nothing in
//! line.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use common::*;

fn refused(cmd: Command) -> String {
    let what = format!("{cmd:?}");
    let output = output(cmd);
    let error = stderr(&output);
    assert_eq!(output.status.code(), Some(125), "{what}: {error}");
    assert!(stdout(&output).is_empty(), "{what}");
    error
}

#[test]
fn a_run_that_cannot_be_meant_gets_nothing_in_line() {
    let sandbox = Sandbox::new(4, "");
    let tasks = sh_task("hold", 4, &sandbox.hold_script("hold")) + &sh_task("lint", 1, "true");
    let config = sandbox.repo.join(".loadmaster.toml");
    fs::write(&config, &tasks).unwrap();
    let machine = fs::read_to_string(&sandbox.machine_config).unwrap();
    let mut holder = sandbox.spawn(&["run", "hold"]);
    wait_until("the task to start", || sandbox.started("hold"));

    let error = refused(sandbox.cmd(&["run", "lnit"]));
    assert!(error.contains("hold, lint"), "its tasks: {error}");
    refused(sandbox.cmd(&["run"]));
    refused(sandbox.cmd(&["run", "lint", "without-dashes"]));
    refused(sandbox.cmd(&["run", "lint", "--max-wait", "soon"]));
    let mut cmd = sandbox.cmd(&["run", "lint"]);
    cmd.env("LOADMASTER_MAX_WAIT", "soon");
    refused(cmd);

    fs::write(&config, "[tasks.lint]\nweight = 1\ncmd = \"true\"\n").unwrap();
    let error = refused(sandbox.cmd(&["run", "lint"]));
    assert!(
        error.contains(".loadmaster.toml") && error.contains("line 3"),
        "{error}"
    );
    fs::write(&config, &tasks).unwrap();
    fs::write(&sandbox.machine_config, "capasity = 4\n").unwrap();
    let error = refused(sandbox.cmd(&["run", "lint"]));
    assert!(
        error.contains("machine.toml") && error.contains("capasity"),
        "{error}"
    );
    fs::write(&sandbox.machine_config, machine).unwrap();

    assert_eq!(sandbox.status().jobs.len(), 1);
    sandbox.release("hold");
    assert!(wait(&mut holder).success());
}

#[test]
fn a_machine_config_that_is_named_must_be_there() {
    let script = "echo \"config=${LOADMASTER_CONFIG-unset}\"";
    let sandbox = Sandbox::new(4, &sh_task("lint", 1, script));
    let mut named = sandbox.cmd(&["run", "lint"]);
    named.env("LOADMASTER_CONFIG", sandbox.path("machien.toml"));
    assert!(refused(named).contains("machien.toml"));

    let mut default = sandbox.cmd(&["run", "lint"]);
    default
        .env_remove("LOADMASTER_CONFIG")
        .env("XDG_CONFIG_HOME", sandbox.path("xdg"));
    assert_eq!(stdout(&output(default)), "config=unset\n");
}

#[test]
fn without_a_home_it_does_not_guess_where_the_queue_is() {
    let sandbox = Sandbox::new(4, "");
    // It only reads, should it find the real one.
    let mut cmd = sandbox.cmd(&["report"]);
    for name in ["LOADMASTER_STATE_DIR", "XDG_STATE_HOME", "HOME"] {
        cmd.env_remove(name);
    }
    assert!(refused(cmd).contains("set HOME"));
}

#[test]
fn a_state_directory_that_it_may_not_write_is_named() {
    // Root may write anywhere.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let sandbox = Sandbox::new(4, &task("lint", 1, &["true"]));
    let [empty, with_a_queue] = ["empty", "with-a-queue"].map(|name| sandbox.path(name));
    fs::create_dir(&empty).unwrap();
    let mut first = sandbox.cmd(&["run", "lint"]);
    first.env("LOADMASTER_STATE_DIR", &with_a_queue);
    assert!(output(first).status.success());
    let allow = |mode| {
        for dir in [&empty, &with_a_queue] {
            fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
        }
    };
    allow(0o500);
    for dir in [&empty.join("state"), &empty, &with_a_queue] {
        for args in [&["run", "lint"][..], &["status"]] {
            let mut cmd = sandbox.cmd(args);
            cmd.env("LOADMASTER_STATE_DIR", dir);
            let error = refused(cmd);
            let named = format!("cannot write to the state directory {}", dir.display());
            assert!(error.contains(&named), "{error}");
        }
    }
    allow(0o700);

    fs::create_dir(sandbox.state.join("queue-v4.db")).unwrap();
    let error = refused(sandbox.cmd(&["status"]));
    assert!(!error.contains("cannot write"), "{error}");
}
