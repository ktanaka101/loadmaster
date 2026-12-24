//! `loadmaster guide` tells an agent how to run checks here, whatever the state of
//! the configs.

mod common;

use std::fs;

use common::*;

#[test]
fn an_agent_can_choose_a_task_from_it() {
    let tasks = task("lint", 1, &["true"])
        + "description = \"Lint the repository\"\n"
        + &task("test", 8, &["true"])
        + "min_weight = 2\nuses = { db = 1 }\nok_exit_codes = [0, 2]\n[resources.db]\n";
    let sandbox = Sandbox::new(4, &tasks);
    for _ in 0..3 {
        assert!(sandbox.run(&["run", "lint"]).status.success());
    }
    let guide = stdout(&sandbox.run(&["guide"]));
    let line = |name: &str| guide.lines().find(|line| line.starts_with(name)).unwrap();
    let lint = line("- lint ");
    assert!(lint.starts_with("- lint (weight 1; usually "), "{lint}");
    assert!(lint.ends_with("): Lint the repository"), "{lint}");
    assert_eq!(
        line("- test "),
        "- test (weight 4; may start with 2; uses `db`; passes on exit 0 or 2)"
    );
}

#[test]
fn it_says_the_rules_without_a_working_setup() {
    let sandbox = Sandbox::new(4, "");
    let config = sandbox.repo.join(".loadmaster.toml");
    let says = |what: &str| {
        let output = sandbox.run(&["guide"]);
        assert!(output.status.success());
        let guide = stdout(&output);
        assert!(
            guide.contains(what) && guide.contains("\nRules:\n"),
            "{guide}"
        );
    };
    fs::remove_file(&config).unwrap();
    says("[tasks.test]\n");
    fs::write(&config, "[tasks.x]\nweight = 0\n").unwrap();
    says("line 2, column 10");
    fs::write(&sandbox.machine_config, "capacity = 0\n").unwrap();
    says("line 1, column 12");
}
