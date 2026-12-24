//! What runs inside a job: `loadmaster held`, and a nested `loadmaster run`.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::iter::once;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};

use crate::config::{self, RepoConfig, Task};
use crate::queue::{self, Job, JobId, JobState};
use crate::run::cannot_run;
use crate::runner::{self, HELD_ENV, signal_name};
use crate::words::{say, who};

#[derive(clap::Args)]
pub struct Args {
    /// Also require the job to use this resource; can be repeated
    #[arg(long = "uses", value_name = "RESOURCE")]
    uses: Vec<String>,
}

const EXIT_NOT_HELD: i32 = 1;

pub fn run(args: Args) -> Result<i32> {
    let here = config::this_checkout()?;
    let (state_dir, queue) = queue::open()?;
    let jobs = queue.snapshot()?.jobs;
    let held = env::var_os(HELD_ENV).unwrap_or_default();
    let refusal = holder(&jobs, &held.to_string_lossy(), &here).and_then(|job| {
        let used = |name: &str| job.uses.iter().any(|used| used.name == name);
        match args.uses.iter().find(|name| !used(name)) {
            Some(name) => Err(format!("{} does not use `{name}`", who(job.id, &job.task))),
            None => Ok(()),
        }
    });
    let Err(reason) = refusal else {
        return Ok(0);
    };
    if let Some(job) = enclosing_job(&jobs) {
        let asked = once("loadmaster held".to_owned())
            .chain(args.uses.iter().map(|name| format!(" --uses {name}")));
        let asked: String = asked.collect();
        record_refusal(
            &state_dir,
            job.id,
            &format!("`{asked}` refused: {reason}\n"),
        );
    } else {
        say!("not running through loadmaster: {reason}");
        say!(
            "next: run it with `loadmaster run <task>` instead; `loadmaster guide` lists the \
             tasks of {}",
            here.display()
        );
    }
    Ok(EXIT_NOT_HELD)
}

/// The running job that `held`, a [`HELD_ENV`], names, if it is of the checkout
/// `here`; else why not.
fn holder<'a>(jobs: &'a [Job], held: &str, here: &Path) -> Result<&'a Job, String> {
    if held.is_empty() {
        return Err(format!("{HELD_ENV} is not set"));
    }
    let is_named = |job: &&Job| job.state == JobState::Running && job.id.to_string() == held.trim();
    let Some(job) = jobs.iter().find(is_named) else {
        return Err(format!("{HELD_ENV}={held} does not refer to a running job"));
    };
    if job.checkout != here {
        return Err(format!(
            "{} is of another checkout, {}",
            who(job.id, &job.task),
            job.checkout.display()
        ));
    }
    Ok(job)
}

/// Runs `task` in the slot of the job that `held` names: to wait for more from
/// inside it could deadlock.
pub fn run_nested(held: &str, repo: &RepoConfig, task: &Task, args: &[String]) -> Result<i32> {
    let (_, queue) = queue::open()?;
    let jobs = queue.snapshot()?.jobs;
    let holder = holder(&jobs, held, &repo.checkout()).map_err(|reason| {
        anyhow!(
            "{reason}\n`loadmaster run` was started with {HELD_ENV} set, so it would run in that \
             job's slot; unset {HELD_ENV} if it leaked into this environment"
        )
    })?;
    if let Some(reason) = does_not_fit(task, holder) {
        bail!(
            "{reason}, or run `{}` on its own\na nested `loadmaster run` runs in the slot and the \
             process group of the job that it is started in",
            task.name
        );
    }
    let err = runner::command(&task.cmd, args, repo.dir()).exec();
    Ok(cannot_run(&task.cmd[0], &err))
}

/// Why `task` cannot run in the slot of `holder`, and what to change.
fn does_not_fit(task: &Task, holder: &Job) -> Option<String> {
    let holds = who(holder.id, &holder.task);
    let weight = task.weight.get().min(holder.capacity);
    let least = task
        .min_weight
        .map_or(weight, |least| weight.min(least.get()));
    if least > holder.cores() {
        let fix = if holder.cores() < holder.weight {
            format!(
                "give `{}` a min_weight of at most {}",
                task.name,
                holder.cores()
            )
        } else {
            format!("give `{}` a weight of at least {least}", holder.task)
        };
        return Some(format!(
            "`{}` needs {least} cores, more than the {} that job {holds}, which it would run in, \
             holds: {fix}",
            task.name,
            holder.cores()
        ));
    }
    for (name, amount) in &task.uses {
        let held = holder.uses.iter().find(|held| held.name == *name);
        let held = held.map_or(0, |held| held.amount);
        if amount.get() > held {
            return Some(format!(
                "`{}` uses {amount} of `{name}`, more than the {held} that job {holds}, which it \
                 would run in, holds: add `{name} = {amount}` to the `uses` of `{}`",
                task.name, holder.task
            ));
        }
    }
    if task.stop_signal != libc::SIGTERM && task.stop_signal != holder.stop_signal {
        let stop = signal_name(task.stop_signal);
        return Some(format!(
            "`{}` stops on {stop}, but job {holds}, which it would run in, is stopped with {}: \
             set `stop_signal = \"{stop}\"` for `{}`",
            task.name,
            signal_name(holder.stop_signal),
            holder.task
        ));
    }
    None
}

/// The job whose process group this process is in, if its loadmaster is there to
/// say a refusal at its end. The script that asked may handle one, as a test of
/// it does, so it is said only if the job fails.
fn enclosing_job(jobs: &[Job]) -> Option<&Job> {
    // SAFETY: getpgrp has no preconditions and cannot fail.
    let group = unsafe { libc::getpgrp() }.cast_unsigned();
    jobs.iter()
        .filter(|job| job.state == JobState::Running && !job.is_orphaned())
        .find(|job| job.child.is_some_and(|child| child.pgid == group))
}

fn refusals_file(state_dir: &Path, job: JobId) -> PathBuf {
    state_dir.join("refusals").join(job.to_string())
}

fn record_refusal(state_dir: &Path, job: JobId, line: &str) {
    let file = refusals_file(state_dir, job);
    // Lost, it is only not said: the exit code still answers.
    let _ = fs::create_dir_all(state_dir.join("refusals"))
        .and_then(|()| OpenOptions::new().create(true).append(true).open(file))
        // One write to a file opened for appending: concurrent lines stay whole.
        .and_then(|mut file| file.write_all(line.as_bytes()));
}

/// The refusals inside `job`, which are then forgotten.
pub fn take_refusals(state_dir: &Path, job: JobId) -> Vec<String> {
    let file = refusals_file(state_dir, job);
    let lines = fs::read_to_string(&file).unwrap_or_default();
    let _ = fs::remove_file(&file);
    lines.lines().map(str::to_owned).collect()
}
