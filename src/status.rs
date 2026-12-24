//! `loadmaster status`.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::config::{self, MachineConfig, RepoConfig};
use crate::cpu;
use crate::error::Result;
use crate::history::{self, CheckResult, Record};
use crate::json::{Cpu, Ended, FORMAT, JobStatus, Resource, State, Status};
use crate::process::describe_group;
use crate::queue::{self, Admission, Job, JobId, JobState, PARK_TTL, PROTOCOL, Snapshot};
use crate::time::{self, format_ms, format_since};
use crate::usual::Usual;
use crate::words::{count, format_ahead, print, tilde};

#[derive(clap::Args)]
pub struct Args {
    /// List every job, not only this checkout's and the jobs in their way
    #[arg(long)]
    all: bool,
    /// Print it as JSON, for tools; it lists every job. Later versions may add
    /// fields; any other change comes with another `format`
    #[arg(long)]
    json: bool,
}

/// A check that ended earlier is for `loadmaster report`.
const LATELY: u64 = 30 * 60_000;
const MOST_ENDED: usize = 5;

pub fn run(args: Args) -> Result<i32> {
    let config = RepoConfig::find(&config::current_dir()?);
    let here = config.map(|config| config::checkout(&config));
    let status = Status::seen_from(here.as_deref())?;
    if args.json {
        let value = serde_json::to_value(status).expect("its keys are strings");
        print(&format!("{value:#}\n"));
    } else {
        print(&status.lines(args.all || here.is_none()));
    }
    Ok(0)
}

impl Status {
    fn seen_from(here: Option<&Path>) -> Result<Status> {
        let machine = MachineConfig::load()?;
        let (state_dir, queue) = queue::open()?;
        let Snapshot { jobs, reaped } = queue.snapshot()?;
        // A job adapts as the machine config said when it got in line.
        let outside = if machine.adapt_to_outside_cpu && !machine.measure_only {
            queue.outside(&jobs)?
        } else {
            queue.outside_for(&jobs)?
        };
        let mut admissions = queue::explain(&jobs, outside);
        let checks = history::checks(history::read_recent(&state_dir));
        let usual = Usual::of(&checks);
        Ok(Status {
            format: FORMAT,
            protocol: PROTOCOL,
            moving: (),
            other_queues: [],
            capacity: machine.capacity,
            capacity_source: machine.capacity_source.to_string(),
            measure_only: machine.measure_only,
            cores_in_use: queue::cores_in_use(&jobs),
            cpu: outside.map(|outside| Cpu::of(outside, machine.capacity)),
            load_average: cpu::load_average(),
            resources: resources(&jobs, &machine),
            reclaimed: reaped.len(),
            recent: here.map_or_else(Vec::new, |here| ended_lately(&checks, here, &jobs)),
            jobs: jobs
                .iter()
                .map(|job| JobStatus {
                    same_checkout: here == Some(&job.checkout),
                    wait: admissions.remove(&job.id),
                    usual_run: usual.run_time(job),
                    ..job.into()
                })
                .collect(),
        })
    }

    fn lines(&self, all: bool) -> String {
        let mut out = format!(
            "capacity {} ({}): {} in use\n",
            self.capacity, self.capacity_source, self.cores_in_use
        );
        for resource in &self.resources {
            let (name, in_use) = (&resource.name, resource.in_use);
            out += &match resource.capacity {
                Some(capacity) => format!("`{name}`: {in_use} of {capacity} in use\n"),
                None => format!("`{name}`: {in_use} in use (no machine-wide limit)\n"),
            };
        }
        if let Some(cpu) = &self.cpu {
            out += &format!(
                "CPU busy beyond what running jobs got: {:.1} of {} cores",
                cpu.busy_beyond_running_jobs, cpu.cores
            );
            if cpu.start_limit < self.capacity {
                out += &format!(
                    ", so jobs start with at most {}, or with their min_weight (without one, \
                     their weight) if that is more",
                    count(cpu.start_limit, "core")
                );
            }
            out += "\n";
        }
        if self.measure_only {
            out += "measure-only: jobs start at once and are only recorded (see `loadmaster \
                    report`)\n";
        }
        if self.reclaimed > 0 {
            out += &format!(
                "reclaimed {} whose processes were gone\n",
                count(self.reclaimed, "job")
            );
        }
        out += &if self.jobs.is_empty() {
            "no jobs\n".to_owned()
        } else if all {
            let jobs = self.jobs.iter().map(|job| job.line(true));
            format!("\njobs, in line order:\n{}", jobs.collect::<String>())
        } else {
            self.lines_here()
        };
        if !self.recent.is_empty() {
            out += "\nended lately, from this checkout:\n";
            out.extend(self.recent.iter().map(Ended::line));
        }
        out
    }

    fn lines_here(&self) -> String {
        let concerns_us = self.concerning_this_checkout();
        let (shown, rest): (Vec<&JobStatus>, Vec<&JobStatus>) = self
            .jobs
            .iter()
            .partition(|job| concerns_us.contains(&job.judged.id));
        let others = format!(
            "{} of other checkouts ({})",
            count(rest.len(), "job"),
            count_by_state(&rest)
        );
        if shown.is_empty() {
            return format!(
                "\nno jobs of this checkout; {others}: `loadmaster status --all` lists them\n"
            );
        }
        let mut out = "\njobs of this checkout, in line order, with the jobs ahead of them or in \
                       their way:\n"
            .to_owned();
        out.extend(shown.iter().map(|job| job.line(job.same_checkout)));
        if !rest.is_empty() {
            out += &format!(
                "not listed: {others} that none of these waits for; `loadmaster status --all` \
                 lists every job\n"
            );
        }
        out
    }

    /// Its jobs, and for each that waits, the jobs ahead that have not started
    /// and those that it waits for.
    fn concerning_this_checkout(&self) -> BTreeSet<JobId> {
        let mut ids = BTreeSet::new();
        for (at, job) in self.jobs.iter().enumerate() {
            if !job.same_checkout {
                continue;
            }
            ids.insert(job.judged.id);
            if let (State::Waiting, Some(Admission::Waiting(wait))) = (job.judged.state, &job.wait)
            {
                let ahead = self.jobs[..at].iter().filter(|job| job.wait.is_some());
                ids.extend(ahead.map(|job| job.judged.id));
                ids.extend(wait.jobs());
            }
        }
        ids
    }
}

/// How much of each resource that a job uses the running ones take.
fn resources(jobs: &[Job], machine: &MachineConfig) -> Vec<Resource> {
    let mut resources: BTreeMap<&str, Resource> = BTreeMap::new();
    for job in jobs {
        for used in &job.uses {
            let resource = resources.entry(&used.name).or_insert_with(|| Resource {
                name: used.name.clone(),
                in_use: 0,
                capacity: machine.resources.get(&used.name).copied(),
            });
            resource.capacity = resource.capacity.or(used.capacity);
            if job.state == JobState::Running {
                resource.in_use += u64::from(used.amount.min(used.capacity.unwrap_or(u32::MAX)));
            }
        }
    }
    resources.into_values().collect()
}

/// For an agent that did not see its run end, as when its tool timed out.
fn ended_lately(checks: &[Record], here: &Path, jobs: &[Job]) -> Vec<Ended> {
    let here = here.to_string_lossy();
    // One that gave up may be parked, and an ID can come back in a queue made
    // anew.
    let is_in_line = |check: &Record| {
        let job = (check.job, check.queued_at);
        jobs.iter().any(|j| (j.id, j.enqueued_at) == job)
    };
    let mut ended: Vec<Ended> = checks
        .iter()
        .filter(|check| check.checkout == here && !is_in_line(check))
        .map(Ended::from)
        .filter(|check| check.ended_at_ms + LATELY >= time::now())
        .collect();
    ended.sort_by_key(|check| Reverse(check.ended_at_ms));
    ended.truncate(MOST_ENDED);
    ended
}

/// "1 running, 2 waiting".
fn count_by_state(jobs: &[&JobStatus]) -> String {
    let mut counts: BTreeMap<State, usize> = BTreeMap::new();
    for job in jobs {
        *counts.entry(job.judged.state).or_default() += 1;
    }
    let counts = counts.iter().map(|(state, n)| format!("{n} {state}"));
    counts.collect::<Vec<_>>().join(", ")
}

impl JobStatus {
    fn line(&self, says_why: bool) -> String {
        let job = &self.judged;
        let least = job.min_weight.unwrap_or(job.weight);
        let mut line = format!("#{} {} `{}`", job.id, job.state, job.task);
        line += &match job.cores {
            Some(cores) if cores < job.weight => {
                format!(" with {cores} of its {} cores", job.weight)
            }
            Some(cores) => format!(" with {}", count(cores, "core")),
            None if least < job.weight => format!(" (weight {}, from {least})", job.weight),
            None => format!(" (weight {})", job.weight),
        };
        if !job.uses.is_empty() {
            let uses = job.uses.iter().map(|(name, used)| match used.amount {
                1 => format!("`{name}`"),
                n => format!("{n} of `{name}`"),
            });
            line += &format!(", using {}", uses.collect::<Vec<_>>().join(" and "));
        }
        if let Some(since) = self.state_since_ms {
            line += &format!(", for {}", format_since(since));
        }
        if let Some(usual) = self.usual_run.filter(|_| job.cores.is_some()) {
            line += &format!(" (usually {})", format_ms(usual.median_ms));
        }
        line += &match (self.same_checkout, self.dir == job.checkout) {
            (true, true) => ", from this checkout".to_owned(),
            (true, false) => format!(", from {} (this checkout)", tilde(self.dir.as_ref())),
            (false, _) => format!(", from {}", tilde(self.dir.as_ref())),
        };
        if let Some(why) = self.why().filter(|_| says_why) {
            line += &format!(": {why}");
        }
        line + "\n"
    }

    fn why(&self) -> Option<String> {
        let job = &self.judged;
        Some(match (job.state, &self.wait) {
            (State::Running, _) => return None,
            (State::Orphaned, _) => "its loadmaster is gone; the task still runs and holds the \
                                     slot until its process group exits"
                .to_owned(),
            (State::Lingering, _) => format!(
                "its command exited, but {} still runs and holds the slot; `loadmaster cancel {}` \
                 stops it",
                describe_group(self.pgid?, self.processes.as_deref()?),
                job.id
            ),
            (State::Parked, _) => format!(
                "gave up waiting; its place is kept {} more for a re-run of the same command from \
                 there",
                format_ms((self.parked_at_ms? + PARK_TTL).saturating_sub(time::now()))
            ),
            (State::Waiting, _) if job.measure_only => return None,
            (State::Waiting, Some(Admission::Admitted { cores })) if *cores < job.weight => {
                format!("about to start, with {cores} of its {} cores", job.weight)
            }
            (State::Waiting, Some(Admission::Waiting(wait))) => {
                format!("{}; waits for {wait}", format_ahead(wait.ahead))
            }
            (State::Waiting, _) => "about to start".to_owned(),
        })
    }
}

impl Ended {
    fn line(&self) -> String {
        let how = match self.result {
            CheckResult::Passed => "passed",
            CheckResult::Failed => "failed",
            CheckResult::Killed => "was killed or stopped",
            CheckResult::LeftLine => "left the line without running",
            CheckResult::NotRun => "could not start",
            CheckResult::Canceled => "was canceled",
        };
        let mut line = format!("#{} `{}` {how}", self.id, self.task);
        if let Some(ms) = self.run_ms {
            line += &format!(" in {}", format_ms(ms));
        }
        if let Some(code) = self.exit_code {
            line += &format!(" (exit {code})");
        }
        line + &format!(", {} ago\n", format_since(self.ended_at_ms))
    }
}
