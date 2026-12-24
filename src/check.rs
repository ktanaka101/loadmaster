//! `loadmaster check`: what the configs mean on this machine, or, with
//! `--scenario`, what the admission rule makes of a queue. It opens no queue, so
//! CI can run it.

use std::fs;
use std::io;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::config::{self, MachineConfig, RepoConfig};
use crate::cpu;
use crate::json;
use crate::queue::{self, Admission, Job, JobState};
use crate::words::{count, format_uses, print, table, who};

#[derive(clap::Args)]
pub struct Args {
    /// Instead, judge the queue FILE describes, written as `status --json`
    /// writes it (`-` for stdin), by the admission rule, with the CPU busy
    /// outside the queue it gives; reads no config and no queue
    #[arg(long, value_name = "FILE")]
    scenario: Option<PathBuf>,
}

pub fn run(args: Args) -> Result<i32> {
    let out = match args.scenario {
        Some(file) => judge(&file)?,
        None => {
            let repo = RepoConfig::discover(&config::current_dir()?)?;
            describe(&repo, &MachineConfig::load()?)
        }
    };
    print(&out);
    Ok(0)
}

fn judge(file: &Path) -> Result<String> {
    let text = if file == Path::new("-") {
        io::read_to_string(io::stdin())
    } else {
        fs::read_to_string(file)
    };
    let text = text.with_context(|| format!("cannot read {}", file.display()))?;
    let (jobs, outside) =
        json::scenario(&text).with_context(|| format!("{} is not a scenario", file.display()))?;
    let mut out = match outside {
        Some(outside) => format!(
            "CPU busy beyond what running jobs got: {} of {} cores\n",
            outside.busy, outside.cores
        ),
        None => "no CPU busy outside the queue given\n".to_owned(),
    };
    let admissions = queue::explain(&jobs, outside);
    for job in &jobs {
        let (starts, waits) = match job.state {
            JobState::Parked => (
                "would start, if resumed now,",
                "would wait, if resumed now,",
            ),
            _ => ("starts now", "waits"),
        };
        let what = match admissions.get(&job.id) {
            None => format!("holds {}", count(job.cores(), "core")),
            Some(Admission::Admitted { cores }) => {
                format!("{starts} with {}", count(*cores, "core"))
            }
            Some(Admission::Waiting(wait)) => format!("{waits} for {wait}"),
        };
        out += &format!("{} {what}\n", who(job.id, &job.task));
    }
    Ok(out)
}

fn describe(repo: &RepoConfig, machine: &MachineConfig) -> String {
    let capacity = machine.capacity;
    let mut out = format!(
        "{}: valid\ncapacity: {capacity} ({})\n",
        repo.path.display(),
        machine.capacity_source
    );
    out += &if machine.measure_only {
        "measure-only: jobs start at once and are only recorded\n".to_owned()
    } else if let Some(cores) = cpu::cores().filter(|_| machine.adapt_to_outside_cpu) {
        format!(
            "CPU busy outside the queue, beyond the {} of {cores} cores that the capacity leaves \
             free: jobs start with fewer cores, down to their min_weight\n",
            cores.saturating_sub(capacity)
        )
    } else {
        "CPU busy outside the queue: ignored (adapt_to_outside_cpu = false)\n".to_owned()
    };

    let row = |cells: [&str; 3]| cells.map(str::to_owned).to_vec();
    let mut tasks = vec![row(["TASK", "WEIGHT", "USES"])];
    let mut warnings = String::new();
    for task in repo.tasks.values() {
        let job = Job::of(task, repo, machine);
        let mut weight = task.weight.to_string();
        if job.weight < task.weight.get() {
            weight += &format!(" (counts as {})", job.weight);
        }
        if job.min_weight < job.weight {
            weight += &format!(" (from {})", job.min_weight);
        }
        tasks.push(vec![task.name.clone(), weight, format_uses(&task.uses)]);
        if job.min_weight == capacity && capacity > 1 && !machine.measure_only {
            warnings += &format!(
                "warning: `{}` takes the whole machine: it runs alone, and every job behind it \
                 waits until it has finished; to keep only its own runs apart, give it a \
                 resource with capacity 1 instead\n",
                task.name
            );
        }
    }
    out += "\n";
    out += &table(&tasks);

    if !repo.resources.is_empty() {
        let mut resources = vec![row(["RESOURCE", "CAPACITY", "PER CHECKOUT"])];
        for (name, declared) in &repo.resources {
            let limit =
                |limit: Option<NonZeroU32>| limit.map_or("no limit".to_owned(), |n| n.to_string());
            let capacity = match machine.resources.get(name) {
                Some(capacity) => format!("{capacity} (machine config)"),
                None => limit(declared.capacity),
            };
            resources.push(vec![name.clone(), capacity, limit(declared.per_checkout)]);
        }
        out += "\n";
        out += &table(&resources);
    }
    if !warnings.is_empty() {
        out += "\n";
        out += &warnings;
    }
    out
}
