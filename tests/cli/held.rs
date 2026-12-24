//! What runs inside a job, which `LOADMASTER_HELD` names: a nested `loadmaster run`
//! takes no slot of its own, and `loadmaster held` says whether there is one.

use std::fs;
use std::os::unix::fs::symlink;

use serde_json::Value;

use crate::sandbox::*;

#[test]
fn a_nested_run_runs_in_the_slot_of_its_job() {
    // Each takes the whole machine: the inner one would wait for the outer one.
    let sandbox = Sandbox::new(
        4,
        "
        tasks.outer = { weight = 4, cmd = ['loadmaster', 'run', 'inner', '--', 'a b'] }
        tasks.inner = { weight = 4, cmd = ['sh', '-c', '''
            loadmaster held && echo $LOADMASTER_HELD $LOADMASTER_WEIGHT \"$0\"
        '''] }
        ",
    );
    assert_eq!(sandbox.run("run outer").stdout, "1 4 a b\n");
}

#[test]
fn a_nested_command_finds_the_queue_and_the_machine_config_of_its_job() {
    let sandbox = Sandbox::new(
        8,
        "
        tasks.outer = { weight = 1, cmd = ['loadmaster', 'run', 'inner'] }
        tasks.inner = { weight = 1, cmd = ['loadmaster', 'status', '--json'] }
        ",
    );
    // From the repository, where the task runs, these would name the sandbox's own.
    let below = sandbox.repo.join("below");
    fs::create_dir(&below).unwrap();
    fs::write(sandbox.repo.join("machine.toml"), "capacity = 4\n").unwrap();
    let mut outer = sandbox.loadmaster("run outer");
    outer
        .current_dir(below)
        .env("LOADMASTER_CONFIG", "../machine.toml")
        .env("LOADMASTER_STATE_DIR", "../state");
    let status = Process::start(outer).exits(0).stdout;
    let status: Value = serde_json::from_str(&status).unwrap();
    assert_eq!(status["capacity"], 4);
    assert_eq!(status["jobs"][0]["task"], "outer");
}

#[test]
fn only_a_running_job_of_the_checkout_counts() {
    let config = "
        tasks.hold = { weight = 4, cmd = ['hold'] }
        tasks.next = { weight = 4, cmd = ['touch', 'ran'] }
    ";
    let sandbox = Sandbox::new(4, config);
    sandbox.run("run next");
    fs::remove_file(sandbox.repo.join("ran")).unwrap();
    let mut hold = sandbox.hold("hold");
    let mut next = sandbox.wait_in_line("next");
    let other = sandbox.checkout("other", config);
    let its_config = other.repo.join(".loadmaster.toml");
    fs::remove_file(&its_config).unwrap();
    symlink(sandbox.repo.join(".loadmaster.toml"), &its_config).unwrap();

    let inside = |checkout: &Sandbox, held: &str, args: &str| {
        let mut command = checkout.loadmaster(args);
        command.env("LOADMASTER_HELD", held);
        Process::start(command)
    };
    let not_running = "does not refer to a running job";
    for (checkout, held, why) in [
        (&sandbox, "1", not_running),
        (&sandbox, "3", not_running),
        (&sandbox, "999999", not_running),
        (&sandbox, "x", not_running),
        (&sandbox, " ", not_running),
        (&other, "2", "#2 `hold` is of another checkout"),
    ] {
        for (args, code) in [("held", 1), ("run next", 125)] {
            let said = inside(checkout, held, args).exits(code).stderr;
            assert!(said.contains(why), "{held}: {said}");
        }
        assert!(!checkout.repo.join("ran").exists());
    }
    let said = inside(&sandbox, "", "held").exits(1).stderr;
    assert!(said.contains("LOADMASTER_HELD is not set"), "{said}");

    inside(&sandbox, " 02", "held").exits(0);
    inside(&sandbox, "2", "run next").exits(0);
    assert!(sandbox.repo.join("ran").exists());
    sandbox.release("hold");
    hold.exits(0);
    next.exits(0);
}

#[test]
fn a_nested_run_must_fit_in_its_job() {
    let sandbox = Sandbox::new(
        8,
        "
        resources.db.capacity = 1
        tasks.small = { weight = 2, cmd = ['loadmaster', 'run'] }
        tasks.large = { weight = 4, uses.db = 1, stop_signal = 'SIGINT', cmd = ['loadmaster', 'run'] }

        tasks.heavy = { weight = 4, cmd = ['echo', 'ran'] }
        tasks.e2e = { weight = 1, uses.db = 1, cmd = ['echo', 'ran'] }
        tasks.ui = { weight = 1, stop_signal = 'SIGINT', cmd = ['echo', 'ran'] }
        tasks.mold = { weight = 4, min_weight = 2, cmd = ['echo', 'ran'] }
        tasks.lint = { weight = 1, cmd = ['echo', 'ran'] }

        tasks.hold = { weight = 6, cmd = ['hold'] }
        tasks.some = { weight = 4, min_weight = 1, cmd = ['loadmaster', 'run'] }
        ",
    );
    for (nested, fix) in [
        ("heavy", "give `small` a weight of at least 4"),
        ("e2e", "add `db = 1` to the `uses` of `small`"),
        ("ui", "set `stop_signal = \"SIGINT\"` for `small`"),
    ] {
        let refused = sandbox.start(&format!("run small -- {nested}")).exits(125);
        assert!(refused.stderr.contains(fix), "{}", refused.stderr);
        assert_eq!(refused.stdout, "");
    }
    for fits in [
        "large -- heavy",
        "large -- e2e",
        "large -- ui",
        "large -- lint",
        "small -- mold",
    ] {
        assert_eq!(sandbox.run(&format!("run {fits}")).stdout, "ran\n");
    }
    let mut hold = sandbox.hold("hold");
    let refused = sandbox.start("run some -- heavy").exits(125).stderr;
    let fix = "give `heavy` a min_weight of at most 2";
    assert!(refused.contains(fix), "{refused}");
    sandbox.release("hold");
    hold.exits(0);
}

/// The script that asked may have an answer to it.
#[test]
fn a_refusal_inside_a_job_is_said_at_its_end_and_only_if_it_fails() {
    let sandbox = Sandbox::new(
        4,
        "
        resources.db.capacity = 1
        tasks.e2e = { weight = 1, uses.db = 1, cmd = ['loadmaster', 'held', '--uses', 'db'] }
        tasks.lint = { weight = 1, cmd = ['sh', '-c', 'loadmaster held --uses db; echo $?'] }
        tasks.fails = { weight = 1, cmd = ['loadmaster', 'held', '--uses', 'db'] }
        tasks.unset = { weight = 1, cmd = ['env', '-u', 'LOADMASTER_HELD', 'loadmaster', 'held'] }
        ",
    );
    sandbox.run("run e2e");
    let lint = sandbox.run("run lint");
    assert_eq!(lint.stdout, "1\n");
    assert!(!lint.stderr.contains("held"), "{}", lint.stderr);
    // Of a job with this ID in a queue that was deleted.
    fs::write(sandbox.path("state/refusals/3"), "stale\n").unwrap();
    for (task, refusal) in [
        (
            "fails",
            "`loadmaster held --uses db` refused: #3 `fails` does not use `db`",
        ),
        (
            "unset",
            "`loadmaster held` refused: LOADMASTER_HELD is not set",
        ),
    ] {
        let said = sandbox.start(&format!("run {task}")).exits(1).stderr;
        let lines: Vec<&str> = said.lines().collect();
        let [_, note, ended] = lines[..] else {
            panic!("{said}");
        };
        assert!(note.contains(refusal), "{said}");
        assert!(ended.contains(" failed in "), "{said}");
    }
    assert_eq!(
        fs::read_dir(sandbox.path("state/refusals"))
            .unwrap()
            .count(),
        0
    );
}
