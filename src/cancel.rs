//! `loadmaster cancel` and `loadmaster clean`.

use std::collections::BTreeSet;
use std::env;
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{self, RepoConfig};
use crate::error::{Error, Result};
use crate::history::{Outcome, Record};
use crate::process::ProcessId;
use crate::queue::{self, Job, JobId, JobState};
use crate::run::POLL_INTERVAL;
use crate::runner::HELD_ENV;
use crate::time::{self, format_since};
use crate::words::{print, say};

#[derive(clap::Args)]
pub struct Args {
    /// Job IDs, as `loadmaster status` shows them
    #[arg(
        value_name = "ID",
        required_unless_present = "here",
        conflicts_with = "here"
    )]
    ids: Vec<JobId>,

    /// Every job started from this checkout, except the one this runs in
    #[arg(long)]
    here: bool,

    /// SIGKILL instead of SIGTERM: for a task that does not stop. A running
    /// task gets it directly, so it has no chance to clean up
    #[arg(long)]
    kill: bool,
}

pub fn clean() -> Result<i32> {
    let (_, queue) = queue::open()?;
    let reaped = queue.snapshot()?.reaped;
    let mut out = String::new();
    if reaped.is_empty() {
        out += "nothing to reclaim\n";
    } else {
        out += &format!("reclaimed {} job(s):\n", reaped.len());
        for job in &reaped {
            out += &format!(
                "  #{} {} (weight {}) in {}\n",
                job.id,
                job.task,
                job.weight,
                job.dir.display()
            );
        }
    }
    print(&out);
    Ok(0)
}

/// After this long, `cancel` says which jobs are still stopping.
const CANCEL_HINT_AFTER: Duration = Duration::from_secs(10);

pub fn run(args: Args) -> Result<i32> {
    let (_, queue) = queue::open()?;
    // The job this runs in, if any: canceling it would end this command.
    let own = env::var(HELD_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<JobId>().ok());
    // Each once: a second SIGTERM would reach the task again.
    let ids: BTreeSet<JobId> = if args.here {
        let config = RepoConfig::locate(&config::current_dir()?)?;
        let here = config::checkout(&config);
        let jobs = queue.snapshot()?.jobs.into_iter();
        jobs.filter(|job| job.checkout == here)
            .map(|job| job.id)
            .collect()
    } else {
        args.ids.iter().copied().collect()
    };
    let mut out = String::new();
    // Each job asked to stop, and what it was doing for how long.
    let mut stopping: Vec<(Job, String)> = Vec::new();
    for id in ids {
        if Some(id) == own {
            say!("loadmaster: not canceling job #{id}: this command runs in it");
            continue;
        }
        let Some(job) = queue.stop(id, args.kill)? else {
            if !args.here {
                say!("loadmaster: job #{id} is not in the queue");
            }
            continue;
        };
        let now = time::now();
        queue.log(&Record {
            outcome: Outcome::Canceled,
            wait_ms: job
                .started_at
                .unwrap_or(now)
                .saturating_sub(job.enqueued_at),
            run_ms: job.started_at.map(|at| now.saturating_sub(at)),
            ..Record::of(&job)
        });
        let what = match (job.state, job.started_at) {
            (JobState::Parked, _) => {
                out += &format!("dropped the kept place of #{id} `{}`\n", job.task);
                continue;
            }
            (JobState::Running, Some(at)) => format!("running for {}", format_since(at)),
            (JobState::Running, None) => "running".to_owned(),
            (JobState::Waiting, _) => format!("waiting for {}", format_since(job.enqueued_at)),
        };
        stopping.push((job, what));
    }
    if stopping.is_empty() && out.is_empty() {
        print("no jobs to cancel\n");
        return Ok(0);
    }
    // Gone once its loadmaster has left the line, or its task has exited and
    // freed the slot. The request in the queue records what was asked and
    // what was done, so nothing is sent twice (see `Queue::stop`). A job's
    // loadmaster acts on it; one stopped with Ctrl-Z acts on nothing, so it
    // is continued. A job whose loadmaster is gone has its task signalled.
    // A job can change meanwhile: one that gave up waiting (exit code 75)
    // keeps its place, which is dropped rather than left to expire, and a
    // re-run that resumes the place takes the request on.
    let started = Instant::now();
    let mut hinted = false;
    loop {
        let jobs = queue.snapshot()?.jobs;
        let left: Vec<&Job> = jobs
            .iter()
            .filter(|job| stopping.iter().any(|(stopped, _)| stopped.id == job.id))
            .collect();
        if left.is_empty() {
            break;
        }
        for job in &left {
            if job.state == JobState::Parked || job.is_orphaned() {
                queue.stop(job.id, args.kill)?;
            } else if let Some(owner) = job.owner.filter(ProcessId::is_stopped)
                && let Err(source) = owner.signal(libc::SIGCONT)
            {
                // Only if it still holds the job, stopped: since the
                // snapshot it may have parked the job, handed it over or
                // died, and the next look then stops the job without it.
                let jobs = queue.snapshot()?.jobs;
                if owner.is_stopped()
                    && jobs
                        .iter()
                        .any(|j| j.id == job.id && j.owner == Some(owner))
                {
                    return Err(Error::CannotSignal {
                        id: job.id,
                        why: format!(
                            "its loadmaster (process {}) is stopped, and could not be continued \
                             to act on the request",
                            owner.pid
                        ),
                        source,
                    });
                }
            }
        }
        if !hinted && started.elapsed() >= CANCEL_HINT_AFTER {
            hinted = true;
            for job in left {
                say!(
                    "loadmaster: #{} `{}` is still stopping{}",
                    job.id,
                    job.task,
                    if args.kill {
                        String::new()
                    } else {
                        format!("; `loadmaster cancel --kill {}` ends it at once", job.id)
                    }
                );
            }
        }
        thread::sleep(POLL_INTERVAL);
    }
    for (job, what) in &stopping {
        out += &format!("canceled #{} `{}` ({what})\n", job.id, job.task);
    }
    print(&out);
    Ok(0)
}
