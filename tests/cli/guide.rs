//! `loadmaster guide` tells an agent how to run checks here, whatever the state of
//! the configs.

use std::fs;

use crate::sandbox::*;

#[test]
fn an_agent_can_choose_a_task_from_it() {
    let sandbox = Sandbox::new(
        4,
        "
        resources = { db = {}, port = {} }
        tasks.lint = { weight = 1, description = 'Lint the repository', cmd = ['true'] }

        [tasks.test]
        weight = 8
        min_weight = 2
        uses = { db = 1, port = 1 }
        ok_exit_codes = [0, 2]
        cmd = ['true']
        ",
    );
    for _ in 0..3 {
        sandbox.run("run lint");
    }
    let guide = sandbox.run("guide").stdout;
    let line = |name: &str| guide.lines().find(|line| line.starts_with(name)).unwrap();
    let lint = line("- lint ");
    assert!(lint.starts_with("- lint (weight 1; usually "), "{lint}");
    assert!(lint.ends_with("): Lint the repository"), "{lint}");
    assert_eq!(
        line("- test "),
        "- test (weight 4; may start with 2; uses `db`, `port`; passes on exit 0 or 2)"
    );
}

#[test]
fn it_says_the_rules_without_a_working_setup() {
    let sandbox = Sandbox::new(4, "");
    let says = |what: &str| {
        let guide = sandbox.run("guide").stdout;
        assert!(guide.contains(what), "{guide}");
        assert!(guide.contains("\nRules:\n"), "{guide}");
    };
    fs::remove_file(sandbox.repo.join(".loadmaster.toml")).unwrap();
    says("[tasks.test]\n");
    sandbox.configure("[tasks.x]\nweight = 0\n");
    says("line 2, column 10");
    sandbox.configure_machine("capacity = 0\n");
    says("line 1, column 12");
}
