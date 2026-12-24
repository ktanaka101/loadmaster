//! `loadmaster check`: what a repository's config means on this machine,
//! without touching the queue. Loading the configs validates them; this adds
//! what the admission rule will make of them here.

use std::cmp::Ordering;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::config::{self, MachineConfig, RepoConfig, Task};
use crate::error::{Error, Result};
use crate::json;
use crate::queue::{self, Admission, JobState};
use crate::words::{count, print, who};

#[derive(clap::Args)]
pub struct Args {
    /// Instead, judge the queue FILE describes, written as `status --json`
    /// writes it (`-` for stdin), by the admission rule, with the CPU busy
    /// outside the queue it gives; reads no config and no queue
    #[arg(long, value_name = "FILE")]
    scenario: Option<PathBuf>,
}

pub fn run(args: Args) -> Result<i32> {
    match args.scenario {
        Some(path) => check_scenario(&path),
        None => check(),
    }
}

fn check() -> Result<i32> {
    let repo = RepoConfig::discover(&config::current_dir()?)?;
    let machine = MachineConfig::load()?;
    print(&render(&repo, &machine));
    Ok(0)
}

/// `check --scenario`: what the admission rule makes of the queue a file
/// describes, job by job in line order.
fn check_scenario(path: &Path) -> Result<i32> {
    let text = if path == Path::new("-") {
        io::read_to_string(io::stdin()).map_err(|e| Error::io("cannot read stdin", e))?
    } else {
        fs::read_to_string(path)
            .map_err(|e| Error::io(format!("cannot read {}", path.display()), e))?
    };
    let invalid =
        |message: String| Error::Usage(format!("{} is not a scenario: {message}", path.display()));
    let (jobs, outside) = json::scenario(&text).map_err(invalid)?;
    let mut out = match outside {
        Some(o) => format!(
            "CPU busy beyond what running jobs got: {} of {} cores\n",
            o.busy, o.cores
        ),
        None => "no CPU busy outside the queue given\n".to_owned(),
    };
    let explained = queue::explain(&jobs, outside);
    for job in &jobs {
        let who = who(job.id, &job.task);
        let cores = |n: u32| count(n, "core");
        out += &match (job.state, explained.get(&job.id)) {
            (JobState::Running, _) => format!("{who} holds {}\n", cores(job.cores())),
            // It starts at once, whatever the line and the capacity.
            (JobState::Waiting, _) if job.measure_only => format!(
                "{who} is measure-only: it starts at once with {}\n",
                cores(job.most())
            ),
            (JobState::Parked, _) if job.measure_only => format!(
                "{who} is parked and measure-only: resumed, it starts at once with {}\n",
                cores(job.most())
            ),
            (JobState::Parked, Some(Admission::Admitted { cores: n })) => format!(
                "{who} is parked; resumed now, it would start with {}\n",
                cores(*n)
            ),
            (JobState::Parked, Some(Admission::Waiting(wait))) => {
                format!("{who} is parked; resumed now, it would wait for {wait}\n")
            }
            (JobState::Waiting, Some(Admission::Admitted { cores: n })) => {
                format!("{who} starts now with {}\n", cores(*n))
            }
            (JobState::Waiting, Some(Admission::Waiting(wait))) => {
                format!("{who} waits for {wait}\n")
            }
            (_, None) => String::new(),
        };
    }
    print(&out);
    Ok(0)
}

/// The report `loadmaster check` prints.
pub fn render(repo: &RepoConfig, machine: &MachineConfig) -> String {
    let capacity = machine.capacity;
    let mut out = format!(
        "{}: valid\ncapacity: {capacity} ({})\n",
        repo.path().display(),
        machine.capacity_source
    );
    if machine.measure_only {
        out += "measure-only: jobs start at once and are only recorded\n";
    } else if !machine.adapt_to_outside_cpu {
        out += "CPU busy beyond what running jobs got: ignored (adapt_to_outside_cpu = false)\n";
    } else if let Some(cores) = crate::cpu::cores() {
        let spare = cores.saturating_sub(capacity);
        out += &format!(
            "CPU busy beyond what running jobs got: lowers what jobs start with once it is more \
             than the {spare} of {cores} cores the capacity leaves free, down to their \
             min_weight (a task without one starts with its weight, once nothing runs ahead of \
             it)\n"
        );
    }

    let mut rows =
        vec![["TASK", "WEIGHT", "USES", "OK EXIT CODES", "STOP SIGNAL"].map(String::from)];
    for task in repo.tasks() {
        rows.push([
            task.name.clone(),
            {
                let weight = if task.weight > capacity {
                    format!("{} (counts as {capacity})", task.weight)
                } else {
                    task.weight.to_string()
                };
                match task
                    .min_weight
                    .filter(|&least| least < task.weight.min(capacity))
                {
                    Some(least) => format!("{weight} (from {least})"),
                    None => weight,
                }
            },
            if task.uses.is_empty() {
                "-".to_owned()
            } else {
                task.uses
                    .iter()
                    .map(|(name, amount)| format!("{name}={amount}"))
                    .collect::<Vec<_>>()
                    .join(",")
            },
            task.ok_exit_codes
                .iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join(", "),
            crate::runner::signal_name(task.stop_signal),
        ]);
    }
    if rows.len() == 1 {
        out += "\nno tasks defined\n";
    } else {
        out += "\n";
        out += &table(&rows);
    }

    if !repo.resources().is_empty() {
        let mut rows = vec![["RESOURCE", "CAPACITY", "PER CHECKOUT"].map(String::from)];
        for (name, resource) in repo.resources() {
            rows.push([
                name.clone(),
                match (machine.resources.get(name), resource.capacity) {
                    (Some(c), _) => format!("{c} (machine config)"),
                    (None, Some(c)) => c.to_string(),
                    (None, None) => "no limit".to_owned(),
                },
                resource
                    .per_checkout
                    .map_or("-".to_owned(), |limit| limit.to_string()),
            ]);
        }
        out += "\n";
        out += &table(&rows);
    }

    let warnings = warnings(repo, machine);
    if !warnings.is_empty() {
        out += "\n";
        for warning in warnings {
            out += &format!("warning: {warning}\n");
        }
    }
    out
}

/// What the admission rule will make of this config on this machine that
/// its author may not expect.
pub fn warnings(repo: &RepoConfig, machine: &MachineConfig) -> Vec<String> {
    // Measure-only admits every job at once: nothing waits, nothing is
    // limited.
    if machine.measure_only {
        return Vec::new();
    }
    // With a capacity of 1, as on a small CI runner, every task runs alone
    // and saying so for each says nothing.
    let mut warnings: Vec<String> = repo
        .tasks()
        .filter(|_| machine.capacity > 1)
        .filter_map(|task| whole_machine(task, machine.capacity))
        .collect();
    warnings.extend(unlimited_resources(repo, machine));
    warnings
}

/// A note for a task whose weight takes this machine's whole capacity.
pub fn whole_machine(task: &Task, capacity: u32) -> Option<String> {
    let what = match task.weight.cmp(&capacity) {
        Ordering::Less => return None,
        Ordering::Equal => format!(
            "`{}` has weight {}, this machine's whole capacity",
            task.name, task.weight
        ),
        Ordering::Greater => match task.min_weight.filter(|&least| least > capacity) {
            None => format!(
                "`{}` has weight {}, above this machine's capacity of {capacity}, so it counts \
                 as {capacity}",
                task.name, task.weight
            ),
            Some(least) => format!(
                "`{}` has weight {} and min_weight {least}, above this machine's capacity of \
                 {capacity}, so both count as {capacity}",
                task.name, task.weight
            ),
        },
    };
    // Jobs behind count it at its weight while it waits, and at what it
    // started with once it runs.
    let alone = match task.min_weight.filter(|&least| least < capacity) {
        None => "it runs alone, and every job that gets in line after it waits until it has \
                 finished"
            .to_owned(),
        Some(least) => format!(
            "every job that gets in line after it waits until it has started, though it may \
             start beside other jobs with as few as {least} cores (min_weight)"
        ),
    };
    Some(format!(
        "{what}: {alone}. If the point is to keep its runs from overlapping, give it a \
         resource with capacity 1 instead"
    ))
}

/// Resources used by a task and limited nowhere on this machine.
fn unlimited_resources(repo: &RepoConfig, machine: &MachineConfig) -> Vec<String> {
    repo.resources()
        .iter()
        .filter(|(name, resource)| {
            resource.capacity.is_none()
                && resource.per_checkout.is_none()
                && !machine.resources.contains_key(*name)
                && repo.tasks().any(|task| task.uses.contains_key(*name))
        })
        .map(|(name, _)| {
            format!(
                "`{name}` has no capacity in this file or the machine config, so runs that use \
                 it are not kept apart: set one under [resources] in the machine config"
            )
        })
        .collect()
}

fn table<const N: usize>(rows: &[[String; N]]) -> String {
    let widths: Vec<usize> = (0..N)
        .map(|col| {
            rows.iter()
                .map(|r| r[col].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    for row in rows {
        let cells: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        out += cells.join("  ").trim_end();
        out += "\n";
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CapacitySource;

    fn machine(capacity: u32) -> MachineConfig {
        MachineConfig {
            capacity,
            capacity_source: CapacitySource::Default { cores: capacity },
            measure_only: false,
            adapt_to_outside_cpu: true,
            resources: Default::default(),
        }
    }

    fn repo(text: &str) -> RepoConfig {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".loadmaster.toml");
        std::fs::write(&path, text).unwrap();
        RepoConfig::load(&path).unwrap()
    }

    fn task(name: &str, weight: u32, uses: &str) -> String {
        format!("[tasks.{name}]\nweight = {weight}\nuses = {{ {uses} }}\ncmd = [\"true\"]\n")
    }

    #[test]
    fn a_weight_at_or_above_the_capacity_takes_the_machine() {
        let repo = repo(&(task("e2e", 64, "") + &task("all", 12, "") + &task("lint", 1, "")));
        let warnings = warnings(&repo, &machine(12));
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0]
                .starts_with("`all` has weight 12, this machine's whole capacity: it runs alone")
        );
        assert!(warnings[1].starts_with(
            "`e2e` has weight 64, above this machine's capacity of 12, so it counts as 12"
        ));
        assert!(warnings[1].ends_with("give it a resource with capacity 1 instead"));
        assert!(super::warnings(&repo, &machine(1)).is_empty());
    }

    fn warnings_of(text: &str, capacity: u32) -> Vec<String> {
        warnings(&repo(text), &machine(capacity))
    }

    #[test]
    fn a_resource_without_a_limit_is_pointed_out() {
        let text = "[resources.gpu]\n\n".to_owned() + &task("train", 1, "gpu = 1");
        assert_eq!(
            warnings_of(&text, 8),
            [
                "`gpu` has no capacity in this file or the machine config, so runs that use it \
              are not kept apart: set one under [resources] in the machine config"
            ]
        );
        let mut limited = machine(8);
        limited.resources.insert("gpu".into(), 1);
        assert!(warnings(&repo(&text), &limited).is_empty());
    }

    #[test]
    fn renders_tasks_resources_and_warnings() {
        let text = "[resources.db]\ncapacity = 2\nper_checkout = 1\n\n".to_owned()
            + &task("e2e", 9, "db = 1")
            + "[tasks.ui]\nweight = 2\nok_exit_codes = [0, 2]\nstop_signal = \"SIGINT\"\n\
               cmd = [\"true\"]\n";
        let repo = repo(&text);
        let out = render(&repo, &machine(8));
        let cores = crate::cpu::cores().unwrap();
        let expected = format!(
            "{}: valid\ncapacity: 8 (default: 8 cores minus 2)\n\
             CPU busy beyond what running jobs got: lowers what jobs start with once it is more \
             than the {} of {cores} cores the capacity leaves free, down to their min_weight (a \
             task without one starts with its weight, once nothing runs ahead of it)\n\n\
             TASK  WEIGHT           USES  OK EXIT CODES  STOP SIGNAL\n\
             e2e   9 (counts as 8)  db=1  0              SIGTERM\n\
             ui    2                -     0, 2           SIGINT\n\n\
             RESOURCE  CAPACITY  PER CHECKOUT\n\
             db        2         1\n\n\
             warning: `e2e` has weight 9",
            repo.path().display(),
            cores.saturating_sub(8)
        );
        assert!(out.starts_with(&expected), "{out}");
        let fixed = MachineConfig {
            adapt_to_outside_cpu: false,
            ..machine(8)
        };
        assert!(render(&repo, &fixed).contains(
            "\nCPU busy beyond what running jobs got: ignored (adapt_to_outside_cpu = false)\n"
        ));
    }
}
