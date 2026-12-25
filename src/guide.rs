//! `loadmaster guide`: how an agent runs checks here. Instruction files send agents
//! to it, so it says the rules even where there is no config, or a broken one.

use anyhow::Result;

use crate::config::{self, MachineConfig, RepoConfig, VERSION};
use crate::queue::Job;
use crate::time::format_ms;
use crate::usual::Usual;
use crate::words::{print, tilde};

pub fn run() -> Result<i32> {
    let located = config::locate(&config::current_dir()?);
    let here = match (MachineConfig::load(), located.map(RepoConfig::load)) {
        (Err(e), _) | (_, Ok(Err(e))) => format!("{e:#}\n"),
        (_, Err(_)) => SETUP.to_owned(),
        (Ok(machine), Ok(Ok(repo))) => tasks(&repo, &machine),
    };
    print(&format!(
        "loadmaster {VERSION}: how AI agents run checks on this machine. Read it once per \
         session, and again after `.loadmaster.toml` changes.\n\n{here}{RULES}"
    ));
    Ok(0)
}

fn tasks(repo: &RepoConfig, machine: &MachineConfig) -> String {
    let usual = config::state_dir().map_or_else(|_| Usual::default(), |dir| Usual::load(&dir));
    let mut out = format!(
        "Tasks of {}, on a machine with a capacity of {} cores (extra arguments go after `--`, as \
         in `loadmaster run <task> -- path/to/one.test.ts`):\n",
        tilde(repo.dir()),
        machine.capacity,
    );
    for task in repo.tasks.values() {
        let job = Job::of(task, repo, machine);
        let mut facts = vec![format!("weight {}", job.weight)];
        if job.min_weight < job.weight {
            facts.push(format!("may start with {}", job.min_weight));
        }
        if !task.uses.is_empty() {
            let names: Vec<String> = task.uses.keys().map(|name| format!("`{name}`")).collect();
            facts.push(format!("uses {}", names.join(", ")));
        }
        if task.ok_exit_codes != [0] {
            let codes: Vec<String> = task.ok_exit_codes.iter().map(u8::to_string).collect();
            facts.push(format!("passes on exit {}", codes.join(" or ")));
        }
        if let Some(run) = usual.run_time(&job) {
            facts.push(format!("usually {}", format_ms(run.median_ms)));
        }
        let description = task.description.iter().map(|text| format!(": {text}"));
        out += &format!(
            "- {} ({}){}\n",
            task.name,
            facts.join("; "),
            description.collect::<String>()
        );
    }
    out
}

const SETUP: &str = "\
No checks here go through loadmaster: this directory has no `.loadmaster.toml`, nor have its \
parents up to the root of the repository. Run them as the repository says, or add the file at its \
root, commit it, and see what `loadmaster check` and `loadmaster doctor` say:

[tasks.test]
description = \"Unit tests; pass test files after --\"
weight = 4  # the CPU cores it keeps busy, which `loadmaster report` measures
cmd = [\"npx\", \"vitest\", \"run\", \"--maxWorkers=4\"]
";

const RULES: &str = "
Rules:
1. Run checks only with `loadmaster run`, never the commands behind them: one outside the line \
overloads the machine for every agent on it, and their checks time out.
2. One `loadmaster` command per tool call, with nothing after it (`; echo $?`, `| tail`, \
`&& ...`): its exit code is the check's.
3. Waiting is normal: do not stop the command, and do not start the same check again. If your \
tool hands back control before it ends, go on with that session.
4. Your tool's timeout must cover the wait, the run and its clean-up. Where it may not, \
`loadmaster run --max-wait <SECONDS> <task>` gives up waiting before that and keeps your place; \
LOADMASTER_MAX_WAIT is its default.
5. Its last `loadmaster:` line says how it ended:
   - `passed`, or `failed (exit N)`: the check's own result.
   - `gave up ... (exit 75)`: run what the `next:` line says, right away and from the same \
directory: your place is kept for 120 s.
   - `error: ...` (exit 125): loadmaster itself could not do it. Do what the line says; do not \
retry blindly.
   - `could not start` (exit 126 or 127): the task's program cannot be executed, or is missing.
   - `was killed by SIG...` or `stopped as asked` (exit 128+n): interrupted, so no result.
   A `note:` that the CPUs were busy says that a failure may come from the load: do what its \
`next:` line says. If you lost the last line, `loadmaster status` lists the latest results.
6. Inside a check, where LOADMASTER_HELD is set, `loadmaster run` runs the task in that check's \
slot and says nothing: its exit code is the task's.
7. Stop a check with `loadmaster cancel <ID>`. `--here` stops every job of this checkout, other \
agents' too. Never use `pkill`: other agents run the same commands.
8. A weight is the CPU cores that a check keeps busy. A task with a min_weight may start with \
fewer, and must size itself by LOADMASTER_WEIGHT. Every agent here shares `.loadmaster.toml`: \
change it only if that is your task.

`loadmaster --help` lists the other commands: what each job waits for, whether a config is valid, \
how checks fared, and what other weights would have done.
";
