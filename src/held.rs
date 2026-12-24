//! `loadmaster held`, and the check of a holder that nested runs share.

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::config::RepoConfig;
use crate::error::{Error, Result};
use crate::queue::{self, Job, JobId, JobState, Queue};
use crate::runner::HELD_ENV;
use crate::words::say;

#[derive(clap::Args)]
pub struct Args {
    /// Also require the job to use this resource; can be repeated
    #[arg(long = "uses", value_name = "RESOURCE")]
    uses: Vec<String>,
}

/// `loadmaster held`: this process is not inside a job of this checkout.
const EXIT_NOT_HELD: i32 = 1;

/// Whether this process runs inside a job started from this checkout: the
/// check made for nested runs, plus the checkout. Silent when it does, so a
/// script can use it as a guard. Inside a running job's process group, the
/// answer is the script's to act on, and the job's own run says why only if
/// the job fails (see [`take_refusals`]); outside one, the agent that ran the
/// script reads why, and what to run instead.
pub fn run(args: Args) -> Result<i32> {
    let cwd = env::current_dir().map_err(|e| Error::io("cannot read the current directory", e))?;
    let checkout = RepoConfig::locate(&cwd)?;
    let asked = std::iter::once("loadmaster held".to_owned())
        .chain(args.uses.iter().map(|name| format!("--uses {name}")))
        .collect::<Vec<_>>()
        .join(" ");
    let not_held = |reason: String| -> Result<i32> {
        let (state_dir, queue) = queue::open()?;
        if let Some(job) = enclosing_job(&queue)? {
            record_refusal(&state_dir, &job, &format!("`{asked}` refused: {reason}"));
            return Ok(EXIT_NOT_HELD);
        }
        say!(
            "loadmaster: not running through loadmaster: {reason}\n\
             loadmaster: next: run it with `loadmaster run <task>` instead; `loadmaster guide` \
             lists the tasks of {}",
            checkout.display()
        );
        Ok(EXIT_NOT_HELD)
    };
    let Some(value) = env::var_os(HELD_ENV).filter(|v| !v.is_empty()) else {
        return not_held(format!("{HELD_ENV} is not set"));
    };
    let job = match holder_here(&value.to_string_lossy(), &checkout)? {
        Ok(job) => job,
        Err(reason) => return not_held(reason),
    };
    if let Some(missing) = args
        .uses
        .iter()
        .find(|name| !job.uses.iter().any(|u| &u.name == *name))
    {
        return not_held(format!(
            "job #{} (`{}`) does not use `{missing}`",
            job.id, job.task
        ));
    }
    Ok(0)
}

/// The job that `value` (a LOADMASTER_HELD) names, if it is running and was
/// started from the checkout of `config`, this checkout's .loadmaster.toml;
/// otherwise why not. Both `held` and nested runs check this.
pub fn holder_here(value: &str, config: &Path) -> Result<std::result::Result<Job, String>> {
    let (_, queue) = queue::open()?;
    let job = match value.trim().parse::<JobId>() {
        Ok(id) => queue.holder(id)?,
        Err(_) => None,
    };
    let Some(job) = job else {
        return Ok(Err(format!(
            "{HELD_ENV}={value} does not refer to a running job"
        )));
    };
    // A checkout is the resolved directory of its .loadmaster.toml, as for
    // per-checkout limits: a symlink to the same checkout matches, a worktree
    // whose config is a symlink to another's file does not.
    let here = config.parent().and_then(|dir| fs::canonicalize(dir).ok());
    if here.as_ref() != Some(&job.checkout) {
        return Ok(Err(format!(
            "job #{} (`{}`) was started from another checkout, in {}",
            job.id,
            job.task,
            job.dir.display()
        )));
    }
    Ok(Ok(job))
}

/// The running job whose task's process group this process is in, if any,
/// with its run still there to say the refusal at its end (not orphaned, or
/// handed over to processes its task left): inside it, whatever
/// `LOADMASTER_HELD` says, since a script may clear its environment; a value
/// copied into another shell is not.
fn enclosing_job(queue: &Queue) -> Result<Option<Job>> {
    // SAFETY: getpgrp has no preconditions and cannot fail.
    let group = unsafe { libc::getpgrp() };
    let Ok(group) = u32::try_from(group) else {
        return Ok(None);
    };
    Ok(queue.snapshot()?.jobs.into_iter().find(|job| {
        job.state == JobState::Running
            && !job.is_orphaned()
            && job.child.as_ref().is_some_and(|g| g.pgid == group)
    }))
}

/// Where the refusals inside a job are kept until its run ends. An ID can
/// come back in a queue made anew, so a run clears its file as it starts.
fn refusals_file(state_dir: &Path, job: JobId) -> PathBuf {
    state_dir.join("refusals").join(job.to_string())
}

fn record_refusal(state_dir: &Path, job: &Job, line: &str) {
    let file = refusals_file(state_dir, job.id);
    // Lost, the refusal is only not said: the exit code still answers.
    let _ = fs::create_dir_all(file.parent().unwrap_or(state_dir)).and_then(|()| {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&file)
            // One write() per line; O_APPEND keeps concurrent writers' lines whole.
            .and_then(|mut f| f.write_all(format!("{line}\n").as_bytes()))
    });
}

/// The refusals of `loadmaster held` inside job `job`, removed from where
/// they were kept.
pub fn take_refusals(state_dir: &Path, job: JobId) -> Vec<String> {
    let file = refusals_file(state_dir, job);
    let lines = fs::read_to_string(&file).unwrap_or_default();
    let _ = fs::remove_file(&file);
    lines.lines().map(str::to_owned).collect()
}
