//! `loadmaster cancel` and `loadmaster clean`.

use std::collections::BTreeMap;
use std::env;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::config;
use crate::history::{Outcome, Record};
use crate::process::ProcessId;
use crate::queue::{self, Job, JobId, JobState, Queue};
use crate::run::POLL_INTERVAL;
use crate::runner::HELD_ENV;
use crate::time::{self, format_since};
use crate::words::{count, print, say, who};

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

const HINT_AFTER: Duration = Duration::from_secs(10);

pub fn clean() -> Result<i32> {
    let (_, queue) = queue::open()?;
    let reaped = queue.snapshot()?.reaped;
    if reaped.is_empty() {
        print("nothing to reclaim\n");
        return Ok(0);
    }
    let mut out = format!("reclaimed {}:\n", count(reaped.len(), "job"));
    for job in &reaped {
        out += &format!(
            "  {} (weight {}) in {}\n",
            who(job.id, &job.task),
            job.weight,
            job.dir.display()
        );
    }
    print(&out);
    Ok(0)
}

pub fn run(args: Args) -> Result<i32> {
    let (_, queue) = queue::open()?;
    let mut ids: Vec<JobId> = if args.here {
        let here = config::this_checkout()?;
        let jobs = queue.snapshot()?.jobs.into_iter();
        jobs.filter(|job| job.checkout == here)
            .map(|job| job.id)
            .collect()
    } else {
        args.ids
    };
    ids.sort_unstable();
    ids.dedup();
    let own = env::var(HELD_ENV).unwrap_or_default();
    let mut out = String::new();
    let mut stopping: BTreeMap<JobId, String> = BTreeMap::new();
    for id in ids {
        if id.to_string() == own.trim() {
            say!("not canceling job #{id}: this command runs in it");
            continue;
        }
        let Some(job) = queue.stop(id, args.kill)? else {
            if !args.here {
                say!("job #{id} is not in the queue");
            }
            continue;
        };
        log(&queue, &job);
        let who = who(id, &job.task);
        let (doing, since) = match (job.state, job.started_at) {
            (JobState::Parked, _) => {
                out += &format!("dropped the kept place of {who}\n");
                continue;
            }
            (_, Some(started_at)) => ("running", started_at),
            (_, None) => ("waiting", job.enqueued_at),
        };
        let canceled = format!("canceled {who} ({doing} for {})\n", format_since(since));
        stopping.insert(id, canceled);
    }
    if stopping.is_empty() && out.is_empty() {
        print("no jobs to cancel\n");
        return Ok(0);
    }
    let since = Instant::now();
    let mut hinted = false;
    loop {
        let mut left = queue.snapshot()?.jobs;
        left.retain(|job| stopping.contains_key(&job.id));
        if left.is_empty() {
            break;
        }
        for job in &left {
            keep_stopping(&queue, job, args.kill)?;
        }
        if !hinted && since.elapsed() >= HINT_AFTER {
            hinted = true;
            for job in &left {
                let hint = if args.kill {
                    String::new()
                } else {
                    format!("; `loadmaster cancel --kill {}` ends it at once", job.id)
                };
                say!("{} is still stopping{hint}", who(job.id, &job.task));
            }
        }
        thread::sleep(POLL_INTERVAL);
    }
    out.extend(stopping.into_values());
    print(&out);
    Ok(0)
}

fn log(queue: &Queue, job: &Job) {
    let now = time::now();
    let started_at = job.started_at.unwrap_or(now);
    queue.log(&Record {
        outcome: Outcome::Canceled,
        wait_ms: started_at.saturating_sub(job.enqueued_at),
        run_ms: job.started_at.map(|at| now.saturating_sub(at)),
        ..Record::of(job)
    });
}

/// Does what the job's loadmaster cannot do itself: it may have given up, died or
/// been stopped with Ctrl-Z since.
fn keep_stopping(queue: &Queue, job: &Job, kill: bool) -> Result<()> {
    if job.state == JobState::Parked || job.is_orphaned() {
        queue.stop(job.id, kill)?;
    } else if let Some(owner) = job.owner.filter(ProcessId::is_stopped)
        && let Err(e) = owner.signal(libc::SIGCONT)
        && owner.is_stopped()
    {
        return Err(e).with_context(|| {
            format!(
                "cannot stop job #{}: its loadmaster (process {}) is stopped, and this process \
                 may not continue it, as in a sandbox",
                job.id, owner.pid
            )
        });
    }
    Ok(())
}
