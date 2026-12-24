//! `loadmaster run` passes everything through: what the task is given, what it says
//! and what it exits with.

use std::fs;
use std::io;

use serde_json::json;

use crate::sandbox::*;

#[test]
fn the_exit_code_is_the_tasks_and_the_last_line_says_what_it_means() {
    let sandbox = Sandbox::new(
        4,
        "
        tasks.exit = { weight = 1, cmd = ['sh', '-c', 'exit $0'] }
        tasks.killed = { weight = 1, cmd = ['sh', '-c', 'kill -KILL $$'] }
        tasks.missing = { weight = 1, cmd = ['no-such-program'] }
        tasks.directory = { weight = 1, cmd = ['/'] }
        ",
    );
    for (run, code, ending) in [
        ("exit -- 0", 0, "passed in "),
        ("exit -- 3", 3, "failed in "),
        ("exit -- 255", 255, "failed in "),
        ("killed", 137, "was killed by SIGKILL in "),
        ("missing", 127, "could not start"),
        ("directory", 126, "could not start"),
    ] {
        let output = sandbox.start(&format!("run {run}")).exits(code);
        let last = output.stderr.lines().last().unwrap();
        assert!(last.contains(ending), "{last}");
        assert!(last.ends_with(&format!("(exit {code})")), "{last}");
    }
    assert!(sandbox.jobs().is_empty());
}

#[test]
fn a_task_gets_its_arguments_as_they_are_and_runs_where_its_config_is() {
    let sandbox = Sandbox::new(
        4,
        "
        tasks.args = { weight = 1, cmd = ['printf', '[%s]'] }
        tasks.where = { weight = 3, cmd = ['sh', '-c', 'echo $LOADMASTER_WEIGHT; pwd -P'] }
        ",
    );
    let mut args = sandbox.loadmaster("run args --");
    args.args(["a b", "$HOME", "'q'", ""]);
    let output = Process::start(args).exits(0);
    assert_eq!(output.stdout, "[a b][$HOME]['q'][]");

    let below = sandbox.repo.join("packages/app");
    fs::create_dir_all(&below).unwrap();
    let mut from_below = sandbox.loadmaster("run where");
    from_below.current_dir(below);
    let output = Process::start(from_below).exits(0);
    assert_eq!(output.stdout, format!("3\n{}\n", sandbox.repo.display()));
}

#[test]
fn its_own_lines_are_marked_and_can_be_left_out() {
    let sandbox = Sandbox::new(
        4,
        "tasks.io = { weight = 1, cmd = ['sh', '-c', 'echo out; echo err >&2'] }",
    );
    let output = sandbox.run("run io");
    assert_eq!(output.stdout, "out\n");
    let lines: Vec<&str> = output.stderr.lines().collect();
    let ["loadmaster: #1 `io` started", "err", ended] = lines[..] else {
        panic!("{output:#?}");
    };
    assert!(ended.starts_with("loadmaster: #1 `io` passed in "));

    for (quiet, said) in [("1", 1), ("0", 3), ("", 3)] {
        let mut run = sandbox.loadmaster("run io");
        run.env("LOADMASTER_QUIET", quiet);
        let stderr = Process::start(run).exits(0).stderr;
        assert_eq!(stderr.lines().count(), said, "{quiet}: {stderr}");
    }
}

#[test]
fn a_reader_that_has_gone_away_is_no_error() {
    let sandbox = Sandbox::new(4, "tasks.lint = { weight = 1, cmd = ['true'] }");
    for args in ["run lint", "status"] {
        let (reader, writer) = io::pipe().unwrap();
        drop(reader);
        let mut command = sandbox.loadmaster(args);
        command.stdout(writer.try_clone().unwrap()).stderr(writer);
        assert!(command.status().unwrap().success(), "{args}");
    }
}

/// Versions share the log as they share the queue.
#[test]
fn each_run_is_logged() {
    let sandbox = Sandbox::new(
        4,
        "
        resources.db = { capacity = 2, per_checkout = 1 }
        tasks.t = { weight = 9, min_weight = 2, uses.db = 1, cmd = ['sh', '-c', 'sleep 0.1; exit 3'] }
        ",
    );
    let git = sandbox.repo.join(".git");
    fs::create_dir(&git).unwrap();
    sandbox.start("run t -- x").exits(3);
    let mut history = sandbox.history();
    assert_eq!(history.len(), 1);
    let record = history[0].as_object_mut().unwrap();
    let mut measured = |field: &str| record.remove(field).unwrap().as_f64();
    assert!(measured("queued_at") > Some(1.7e12));
    assert!(measured("run_ms") >= Some(100.0));
    assert!(measured("wait_ms") < Some(60_000.0));
    for field in ["cpu_ms", "load"] {
        assert!(measured(field).is_some(), "{field}");
    }
    record.remove("machine_busy");
    assert_eq!(
        history[0],
        json!({
            "job": 1,
            "task": "t",
            "args": ["x"],
            "weight": 4,
            "min_weight": 2,
            "sizes_itself": true,
            "capacity": 4,
            "uses": { "db": 1 },
            "limits": { "db": { "capacity": 2, "per_checkout": 1 } },
            "measure_only": false,
            "dir": sandbox.repo,
            "checkout": sandbox.repo,
            "workload": git,
            "outcome": "exited",
            "exit_code": 3,
            "ok": false,
            "signal": null,
        })
    );
}
