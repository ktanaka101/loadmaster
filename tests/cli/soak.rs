//! Simulated agents drive `loadmaster` the way Claude Code's Bash tool does, for
//! `$LOADMASTER_SOAK_SECS`, with timeouts, crashes and cancels at random, in two
//! checkouts.

use std::env;
use std::fs;
use std::os::unix::process::CommandExt;
use std::thread;
use std::time::{Duration, Instant};

use crate::sandbox::*;

/// What `claim` checks against.
const CONFIG: &str = "
    resources.db = { capacity = 2, per_checkout = 1 }
    resources.mem.capacity = 6

    [tasks]
    lint = { weight = 1, cmd = ['claim', '0', '0', 'sleep', '0.3'] }
    test = { weight = 4, min_weight = 1, uses.mem = 3, cmd = ['claim', '0', '3', 'sleep', '1'] }
    e2e = { weight = 2, uses = { db = 1, mem = 2 }, cmd = ['claim', '1', '2', 'sleep', '2'] }
    big = { weight = 8, min_weight = 3, cmd = ['claim', '0', '0', 'sleep', '1'] }

    [tasks.slow]
    weight = 2
    uses = { db = 1, mem = 4 }
    stop_signal = 'SIGINT'
    cmd = ['claim', '1', '4', 'sh', '-c', 'trap \"sleep 1; exit 130\" INT; sleep 3']
";
const TASKS: [&str; 5] = ["lint", "test", "e2e", "big", "slow"];
const AGENTS: u64 = 5;
const GAVE_UP: i32 = 75;

#[test]
#[ignore = "takes $LOADMASTER_SOAK_SECS"]
fn no_limit_is_passed_and_no_task_starves_under_timeouts_and_crashes() {
    let secs = env::var("LOADMASTER_SOAK_SECS").map_or(60, |secs| secs.parse().unwrap());
    let until_then = Instant::now() + Duration::from_secs(secs);
    let sandbox = Sandbox::new(8, CONFIG);
    let checkouts = [&sandbox, &sandbox.checkout("other", CONFIG)];
    let runs: Vec<Run> = thread::scope(|scope| {
        scope.spawn(|| cancel_now_and_then(&checkouts, until_then));
        let agents: Vec<_> = (1..=AGENTS)
            .map(|seed| scope.spawn(move || work(&checkouts, Rng(seed), until_then)))
            .collect();
        let runs = agents.into_iter().flat_map(|agent| agent.join().unwrap());
        runs.collect()
    });
    // Tasks whose loadmaster was killed end on their own.
    until(|| sandbox.jobs().is_empty());

    let excess = fs::read_to_string(sandbox.path("excess")).unwrap_or_default();
    assert_eq!(excess, "", "more in use than there is");
    let history = sandbox.history();
    let is_canceled = |record: &&serde_json::Value| record["outcome"] == "canceled";
    let canceled = history.iter().filter(is_canceled).count();
    let crashed = runs.iter().filter(|run| run.crashed).count();
    let passed = |task: &&str| {
        let passed = |run: &&Run| run.task == *task && run.code == 0;
        runs.iter().filter(passed).count()
    };
    let passed = TASKS.map(|task| (task, passed(&task)));
    println!(
        "{} runs, {crashed} crashed, {canceled} canceled; passed: {passed:?}",
        runs.len()
    );
    assert!(passed.iter().all(|&(_, count)| count > 0));
    // Each is logged once, by itself or by whoever found it dead. Only one that
    // crashed may never have been in line.
    let logged = history.len() - canceled;
    assert!(
        logged <= runs.len() && logged + crashed >= runs.len(),
        "{logged} logged"
    );
}

struct Run {
    task: &'static str,
    /// Negative if a signal ended it.
    code: i32,
    crashed: bool,
}

fn work(checkouts: &[&Sandbox], mut rng: Rng, until_then: Instant) -> Vec<Run> {
    let mut runs = Vec::new();
    while Instant::now() < until_then {
        let task = TASKS[rng.below(5)];
        let checkout = checkouts[rng.below(2)];
        let timeout = Duration::from_millis(1_500 + rng.below(6_500) as u64);
        let crash = Duration::from_millis(rng.below(2_000) as u64);
        // To its group, as the tool does it, but a crash is of `loadmaster` alone.
        let mut kills = vec![
            (timeout, libc::SIGTERM, true),
            (timeout + Duration::from_secs(1), libc::SIGKILL, true),
        ];
        if rng.below(10) == 0 {
            kills.insert(0, (crash, libc::SIGKILL, false));
        }
        loop {
            let run = run(checkout, task, &kills);
            runs.push(run);
            if runs.last().unwrap().code != GAVE_UP {
                break;
            }
        }
    }
    runs
}

fn run(checkout: &Sandbox, task: &'static str, kills: &[(Duration, i32, bool)]) -> Run {
    let mut command = checkout.loadmaster(&format!("run {task} --max-wait 2"));
    command.process_group(0);
    let mut run = Process::start(command);
    let since = Instant::now();
    let mut crashed = false;
    let mut kills = kills.iter().peekable();
    while run.is_running() {
        if let Some(&(_, kill, group)) = kills.next_if(|(at, ..)| since.elapsed() >= *at) {
            crashed |= !group;
            signal(run.pid(), kill, group);
        }
        thread::sleep(Duration::from_millis(10));
    }
    Run {
        task,
        code: run.code(),
        crashed,
    }
}

fn cancel_now_and_then(checkouts: &[&Sandbox], until_then: Instant) {
    let mut rng = Rng(99);
    while Instant::now() < until_then {
        thread::sleep(Duration::from_millis(500 + rng.below(2_000) as u64));
        let checkout = checkouts[rng.below(2)];
        let jobs = checkout.jobs();
        let what = match rng.below(3) {
            0 => "--here".to_owned(),
            _ if jobs.is_empty() => continue,
            _ => jobs[rng.below(jobs.len())]["id"].to_string(),
        };
        let kill = ["--kill ", "", "", ""][rng.below(4)];
        checkout.run(&format!("cancel {kill}{what}"));
    }
}

/// xorshift64*.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as usize % n
    }
}
