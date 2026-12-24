//! `loadmaster tune`: what other settings of this repository's tasks would have
//! done to the checks of this machine, replayed through the admission rule itself.

use std::collections::{BTreeMap, BTreeSet};
use std::iter;
use std::num::NonZeroU32;

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::json;

use crate::config::{self, MachineConfig, RepoConfig};
use crate::history::{self, CheckResult, Period, Record};
use crate::queue::{self, Job, JobId, JobState, Use};
use crate::report::{Spread, Stacking};
use crate::time::{format_ms, format_time};
use crate::words::{count, print, table, tilde};

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    period: Period,

    /// Also replay a change of your own: TASK.weight=N or TASK.min_weight=N
    /// (or `none`); can be repeated, the changes taken together
    #[arg(long, value_name = "TASK.KEY=VALUE", value_parser = parse_change)]
    set: Vec<(String, Change)>,
    /// Print it as JSON, for tools
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Copy)]
enum Change {
    Weight(u32),
    MinWeight(Option<u32>),
}

/// As a config declares it, or as a check got in line.
#[derive(Clone, Copy, PartialEq, Serialize)]
struct Setting {
    weight: u32,
    /// Declares that the task sizes itself by the cores it gets.
    min_weight: Option<u32>,
}

type Settings = BTreeMap<String, Setting>;

const LEAST_CHECKS: usize = 20;
const LEAST_RUNS: usize = 5;

const ASSUMPTIONS: [&str; 6] = [
    "Checks arrive when they did: an agent that waited less might have asked for its next check \
     sooner, and a retried failure is demand another setting might not have had.",
    "No CPU is busy outside the queue, and the machine has the capacity it has now.",
    "A task with a min_weight runs longer on fewer cores than it had, as its CPU work would; one \
     without runs as long as it did, whatever cores it gets; more cores shorten nothing.",
    "Over capacity is estimated from the cores each check kept busy on average: checks may peak \
     at other times. A setting that raises it makes checks slower and can make them time out.",
    "Measure-only checks are replayed as admitted.",
    "Only this repository's tasks change; every other check keeps what it recorded.",
];

pub fn run(args: Args) -> Result<i32> {
    let repo = RepoConfig::discover(&config::current_dir()?)?;
    let capacity = MachineConfig::load()?.capacity;
    let workload = config::workload(repo.dir());
    let current: Settings = repo
        .tasks
        .values()
        .map(|task| {
            let setting = Setting {
                weight: task.weight.get(),
                min_weight: task.min_weight.map(NonZeroU32::get),
            };
            (task.name.clone(), setting)
        })
        .collect();
    let mut settings = vec![("current", current.clone())];
    if !args.set.is_empty() {
        settings.push(("your changes", changed(current.clone(), &args.set)?));
    }

    let (records, _) = history::read(&config::state_dir()?)?;
    let checks: Vec<Record> = history::checks(records)
        .into_iter()
        .filter(|check| args.period.has(check) && check.run_ms.is_some())
        .collect();
    let ours = checks.iter().filter(|check| check.workload == workload);
    let of_this_repository = ours.count();
    if checks.len() < LEAST_CHECKS || of_this_repository == 0 {
        let message = format!(
            "too few checks to replay: {} on this machine, {of_this_repository} of this \
             repository ({LEAST_CHECKS} at least, and some of it, are needed)",
            checks.len()
        );
        print(&if args.json {
            let value = json!({
                "checks": checks.len(),
                "of_this_repository": of_this_repository,
                "replayed": false,
                "message": message,
            });
            format!("{value:#}\n")
        } else {
            message + "\n"
        });
        return Ok(0);
    }

    let (measured, by_measure) = Measured::of(&current, &checks, &workload, capacity);
    if !measured.is_empty() {
        settings.insert(1, ("measured weights", by_measure));
    }
    let recorded = Spread::of(checks.iter().map(|check| check.wait_ms));
    let tuned = Tuned {
        checks: checks.len(),
        of_this_repository,
        capacity,
        from_ms: checks.iter().map(|check| check.queued_at).min(),
        to_ms: checks.iter().map(|check| check.queued_at).max(),
        recorded_wait_median_ms: recorded.median,
        scenarios: settings
            .into_iter()
            .map(|(name, settings)| {
                let ran = replay(&checks, capacity, &workload, &settings);
                Scenario::of(name, settings, &ran, capacity, &workload)
            })
            .collect(),
        measured,
        replayed: true,
        assumptions: ASSUMPTIONS,
    };
    print(&if args.json {
        format!("{:#}\n", serde_json::to_value(&tuned)?)
    } else {
        format!("{}: {}", tilde(&repo.path), tuned.lines())
    });
    Ok(0)
}

#[derive(Serialize)]
struct Tuned {
    checks: usize,
    of_this_repository: usize,
    capacity: u32,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    recorded_wait_median_ms: Option<u64>,
    scenarios: Vec<Scenario>,
    measured: Vec<Measured>,
    replayed: bool,
    assumptions: [&'static str; 6],
}

#[derive(Serialize)]
struct Scenario {
    name: &'static str,
    settings: Settings,
    wait_ms: Spread<u64>,
    in_line_to_end_ms: Spread<u64>,
    /// The share of the time any check ran that those running kept more cores busy
    /// than there are.
    over_capacity: f64,
    /// Of this repository.
    tasks: BTreeMap<String, Medians>,
}

#[derive(Serialize)]
struct Medians {
    wait_median_ms: Option<u64>,
    in_line_to_end_median_ms: Option<u64>,
}

#[derive(Debug, PartialEq, Serialize)]
struct Measured {
    task: String,
    from: u32,
    to: u32,
    /// What a `min_weight` above it comes down to.
    min_weight: Option<u32>,
    p90_cores: f64,
    runs: usize,
}

struct Ran<'a> {
    check: &'a Record,
    start: u64,
    end: u64,
    /// Cores, on average.
    busy: f64,
}

fn parse_change(text: &str) -> Result<(String, Change)> {
    let parsed = || {
        let (key, value) = text.split_once('=')?;
        let (task, field) = key.rsplit_once('.')?;
        let number = || value.parse().ok().map(NonZeroU32::get);
        let change = match field {
            "weight" => Change::Weight(number()?),
            "min_weight" if value == "none" => Change::MinWeight(None),
            "min_weight" => Change::MinWeight(Some(number()?)),
            _ => return None,
        };
        Some((task.to_owned(), change))
    };
    parsed().context("expected TASK.weight=N or TASK.min_weight=N (or `none`)")
}

fn changed(mut settings: Settings, changes: &[(String, Change)]) -> Result<Settings> {
    for (task, change) in changes {
        let setting = settings
            .get_mut(task)
            .with_context(|| format!("--set: no task `{task}` in .loadmaster.toml"))?;
        match *change {
            Change::Weight(weight) => setting.weight = weight,
            Change::MinWeight(least) => setting.min_weight = least,
        }
    }
    for (task, setting) in &settings {
        ensure!(
            setting.min_weight <= Some(setting.weight),
            "--set: the min_weight of `{task}` would be above its weight"
        );
    }
    Ok(settings)
}

impl Measured {
    /// The weights that are not the 90th percentile of the cores that the passed
    /// runs kept busy, and the settings with those instead.
    fn of(
        current: &Settings,
        checks: &[Record],
        workload: &str,
        capacity: u32,
    ) -> (Vec<Measured>, Settings) {
        let mut settings = current.clone();
        let mut measured = Vec::new();
        for (task, setting) in &mut settings {
            let passed = checks
                .iter()
                .filter(|check| check.workload == workload && check.task == *task)
                .filter(|check| check.result() == CheckResult::Passed);
            let busy: Vec<f64> = passed.filter_map(Record::cores_busy).collect();
            let runs = busy.len();
            let Some(p90_cores) = Spread::of(busy).p90.filter(|_| runs >= LEAST_RUNS) else {
                continue;
            };
            let to = (p90_cores.ceil() as u32).clamp(1, capacity);
            if to == setting.weight.min(capacity) {
                continue;
            }
            measured.push(Measured {
                task: task.clone(),
                from: setting.weight,
                to,
                min_weight: setting.min_weight.filter(|&least| least > to).map(|_| to),
                p90_cores,
                runs,
            });
            setting.weight = to;
            setting.min_weight = setting.min_weight.map(|least| least.min(to));
        }
        (measured, settings)
    }
}

fn replay<'a>(
    checks: &'a [Record],
    capacity: u32,
    workload: &str,
    settings: &Settings,
) -> Vec<Ran<'a>> {
    let mut checks: Vec<(&Record, Setting)> = checks
        .iter()
        .map(|check| {
            let ours = settings.get(&check.task);
            let setting = ours.filter(|_| check.workload == workload);
            (check, setting.copied().unwrap_or(Setting::of(check)))
        })
        .collect();
    checks.sort_by_key(|(check, _)| (check.queued_at, check.job));
    let mut arriving = checks.iter().zip(1..).peekable();
    // The jobs in line, with when the running ones end.
    let mut line: Vec<(Job, Option<u64>)> = Vec::new();
    let mut ran = Vec::new();
    let mut now = 0;
    loop {
        line.retain(|(_, end)| end.is_none_or(|end| end > now));
        while let Some(((check, setting), id)) =
            arriving.next_if(|((check, _), _)| check.queued_at <= now)
        {
            line.push((setting.job(id, check, capacity), None));
        }
        if line.iter().any(|(_, end)| end.is_none()) {
            let jobs: Vec<Job> = line.iter().map(|(job, _)| job.clone()).collect();
            for (id, cores) in queue::starting(&jobs, None) {
                let (check, setting) = checks[id as usize - 1];
                let (run, busy) = setting.run(check, cores);
                ran.push(Ran {
                    check,
                    start: now,
                    end: now + run,
                    busy,
                });
                let started = line.iter_mut().find(|(job, _)| job.id == id);
                let (job, end) = started.expect("it is in line");
                job.state = JobState::Running;
                job.granted = Some(cores);
                *end = Some(now + run);
            }
        }
        let next_end = line.iter().filter_map(|(_, end)| *end).min();
        let next_arrival = arriving.peek().map(|((check, _), _)| check.queued_at);
        let Some(next) = next_end.into_iter().chain(next_arrival).min() else {
            return ran;
        };
        now = next;
    }
}

impl Setting {
    fn of(check: &Record) -> Setting {
        let as_its_weight = check.sizes_itself.then_some(check.weight);
        Setting {
            weight: check.weight,
            min_weight: check.min_weight.or(as_its_weight),
        }
    }

    fn job(self, id: JobId, check: &Record, capacity: u32) -> Job {
        let weight = self.weight.min(capacity);
        let uses = check.uses.iter().map(|(name, &amount)| {
            let limit = check.limits.get(name).copied().unwrap_or_default();
            Use {
                name: name.clone(),
                amount,
                capacity: limit.capacity,
                per_checkout: limit.per_checkout,
            }
        });
        Job {
            id,
            weight,
            min_weight: self.min_weight.map_or(weight, |least| least.min(weight)),
            capacity,
            uses: uses.collect(),
            checkout: check.checkout.clone().into(),
            ..Job::default()
        }
    }

    /// How long `check` runs with `cores`, and how many it keeps busy on average.
    fn run(self, check: &Record, cores: u32) -> (u64, f64) {
        let run = check.run_ms.unwrap_or(0);
        let had = f64::from(check.cores());
        let busy = check.cores_busy().unwrap_or(had);
        let cores = f64::from(cores);
        if self.min_weight.is_none() || cores >= had {
            return (run, busy);
        }
        let run = run as f64;
        let work = busy * run;
        // It had all its cores busy for a time, and waited for something else in
        // the rest.
        let on_all_its_cores = (work / had).min(run);
        let longer = run - on_all_its_cores + work / cores;
        (longer.ceil() as u64, work / longer)
    }
}

impl Ran<'_> {
    fn wait(&self) -> u64 {
        self.start - self.check.queued_at
    }

    fn in_line_to_end(&self) -> u64 {
        self.end - self.check.queued_at
    }
}

impl Scenario {
    fn of(
        name: &'static str,
        settings: Settings,
        ran: &[Ran],
        capacity: u32,
        workload: &str,
    ) -> Scenario {
        let thousandths = |ran: &Ran| (ran.start, ran.end, (1_000.0 * ran.busy) as u64);
        let mut tasks: BTreeMap<&str, Vec<&Ran>> = BTreeMap::new();
        for ran in ran.iter().filter(|ran| ran.check.workload == workload) {
            tasks.entry(&ran.check.task).or_default().push(ran);
        }
        let medians = |ran: Vec<&Ran>| Medians {
            wait_median_ms: Spread::of(ran.iter().map(|ran| ran.wait())).median,
            in_line_to_end_median_ms: Spread::of(ran.iter().map(|ran| ran.in_line_to_end())).median,
        };
        Scenario {
            name,
            settings,
            wait_ms: Spread::of(ran.iter().map(Ran::wait)),
            in_line_to_end_ms: Spread::of(ran.iter().map(Ran::in_line_to_end)),
            over_capacity: Stacking::of(ran.iter().map(thousandths), 1_000 * u64::from(capacity))
                .over_capacity,
            tasks: tasks
                .into_iter()
                .map(|(task, ran)| (task.to_owned(), medians(ran)))
                .collect(),
        }
    }
}

impl Tuned {
    fn lines(&self) -> String {
        let time = |ms: Option<u64>| ms.map_or("-".to_owned(), format_ms);
        let at = |at: Option<u64>| at.map_or_else(String::new, format_time);
        let mut out = format!(
            "what other settings would have done to the {} of this machine that got in line from \
             {} to {} ({} of this repository), replayed through the admission rule itself on {}\n\n",
            count(self.checks, "check"),
            at(self.from_ms),
            at(self.to_ms),
            self.of_this_repository,
            count(self.capacity, "core"),
        );
        let header = [
            "SETTING",
            "WAIT MED",
            "WAIT P90",
            "IN LINE TO END MED",
            "P90",
            "OVER CAPACITY",
        ];
        let mut rows = vec![header.map(str::to_owned).to_vec()];
        rows.extend(self.scenarios.iter().map(|scenario| {
            vec![
                scenario.name.to_owned(),
                time(scenario.wait_ms.median),
                time(scenario.wait_ms.p90),
                time(scenario.in_line_to_end_ms.median),
                time(scenario.in_line_to_end_ms.p90),
                format!("{:.1}%", 100.0 * scenario.over_capacity),
            ]
        }));
        out += &table(&rows);

        out += "\nthis repository, wait median / in line to end median:\n";
        let names = self.scenarios.iter().map(|scenario| scenario.name);
        let names = iter::once("TASK").chain(names).map(str::to_owned);
        let mut rows: Vec<Vec<String>> = vec![names.collect()];
        let tasks = self
            .scenarios
            .iter()
            .flat_map(|scenario| scenario.tasks.keys());
        for task in tasks.collect::<BTreeSet<_>>() {
            let of_scenario = self.scenarios.iter().map(|scenario| {
                let medians = &scenario.tasks[task];
                let end = time(medians.in_line_to_end_median_ms);
                format!("{} / {end}", time(medians.wait_median_ms))
            });
            rows.push(iter::once(task.clone()).chain(of_scenario).collect());
        }
        out += &table(&rows);

        out += "\nmeasured weights, the 90th percentile of the cores that the passed runs kept \
                busy: ";
        if self.measured.is_empty() {
            out += &format!("every task with {LEAST_RUNS} of them or more has its own already\n");
        }
        for (i, measured) in self.measured.iter().enumerate() {
            let Measured {
                task,
                from,
                to,
                min_weight,
                p90_cores,
                runs,
            } = measured;
            let least = min_weight.map_or(String::new(), |least| format!(", min_weight = {least}"));
            out += if i == 0 { "\n" } else { "" };
            out += &format!(
                "[tasks.{task}] weight = {to}{least}  # now {from}; {p90_cores:.1} in {runs} runs\n"
            );
        }
        out += &format!(
            "\nThe median wait was {} as recorded, and {} as replayed with the current settings: \
             the closer, the better the replay fits this machine. {}\n",
            time(self.recorded_wait_median_ms),
            time(self.scenarios[0].wait_ms.median),
            ASSUMPTIONS.join(" "),
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::Limit;

    const ON_4_CORES: u32 = 4;

    fn check(queued_at: u64, weight: u32, run_ms: u64, busy: u64) -> Record {
        Record {
            task: "test".to_owned(),
            workload: "ours".to_owned(),
            weight,
            queued_at,
            run_ms: Some(run_ms),
            cpu_ms: Some(busy * run_ms),
            ok: Some(true),
            ..Record::default()
        }
    }

    fn setting(weight: u32, min_weight: Option<u32>) -> Settings {
        let setting = Setting { weight, min_weight };
        Settings::from([("test".to_owned(), setting)])
    }

    /// When each check starts and ends, and the share of the time that they keep more
    /// cores busy than there are.
    fn replayed(checks: &[Record], settings: &Settings) -> (Vec<(u64, u64)>, f64) {
        let ran = replay(checks, ON_4_CORES, "ours", settings);
        let scenario = Scenario::of("", settings.clone(), &ran, ON_4_CORES, "ours");
        let times = ran.iter().map(|ran| (ran.start, ran.end)).collect();
        (times, scenario.over_capacity)
    }

    #[test]
    fn checks_run_at_once_as_far_as_they_fit() {
        let checks = [check(0, 4, 10_000, 4), check(1_000, 4, 10_000, 4)];
        let as_recorded = replayed(&checks, &Settings::new());
        assert_eq!(as_recorded, (vec![(0, 10_000), (10_000, 20_000)], 0.0));
        // Both for 9 s of 11, on twice the cores that there are.
        let lighter = replayed(&checks, &setting(2, None));
        assert_eq!(
            lighter,
            (vec![(0, 10_000), (1_000, 11_000)], 9_000.0 / 11_000.0)
        );
        // And one that only waits for something, for 9 s more.
        let [first, second] = checks;
        let idle = check(11_000, 4, 9_000, 0);
        let (_, over) = replayed(&[first, second, idle], &setting(2, None));
        assert_eq!(over, 9_000.0 / 20_000.0);
        // Beside one that keeps every core busy, it adds nothing.
        let full = [check(0, 2, 10_000, 4), check(0, 2, 10_000, 0)];
        assert_eq!(replayed(&full, &Settings::new()).1, 0.0);
    }

    #[test]
    fn only_what_sizes_itself_runs_longer_on_fewer_cores() {
        // 8 cores busy for 50 s, and then 50 s of waiting.
        let waits_half_the_time = check(0, 8, 100_000, 4);
        let end = |check: &Record, settings: &Settings| {
            replayed(std::slice::from_ref(check), settings).0[0].1
        };
        assert_eq!(end(&waits_half_the_time, &setting(8, None)), 100_000);
        assert_eq!(end(&waits_half_the_time, &setting(8, Some(1))), 150_000);
        assert_eq!(end(&waits_half_the_time, &setting(4, Some(4))), 150_000);
        // As it was recorded.
        assert_eq!(end(&waits_half_the_time, &Settings::new()), 100_000);
        let sizes_itself = Record {
            sizes_itself: true,
            ..waits_half_the_time.clone()
        };
        assert_eq!(end(&sizes_itself, &Settings::new()), 150_000);
        let had_fewer = Record {
            granted: Some(4),
            ..sizes_itself
        };
        assert_eq!(end(&had_fewer, &Settings::new()), 100_000);
        let unmeasured = Record {
            cpu_ms: None,
            ..waits_half_the_time
        };
        assert_eq!(end(&unmeasured, &setting(8, Some(1))), 200_000);
    }

    #[test]
    fn checks_of_other_repositories_keep_their_settings() {
        let theirs = Record {
            workload: "theirs".to_owned(),
            ..check(0, 4, 10_000, 4)
        };
        let checks = [theirs, check(1_000, 4, 10_000, 4)];
        let (times, _) = replayed(&checks, &setting(1, None));
        assert_eq!(times, [(0, 10_000), (10_000, 20_000)]);
    }

    #[test]
    fn checks_wait_for_resources_too() {
        let at_once = |capacity, per_checkout, checkouts: [&str; 2]| {
            let limit = Limit {
                capacity,
                per_checkout,
            };
            let checks = checkouts.map(|checkout| Record {
                checkout: checkout.to_owned(),
                uses: BTreeMap::from([("db".to_owned(), 1)]),
                limits: BTreeMap::from([("db".to_owned(), limit)]),
                ..check(0, 1, 10_000, 1)
            });
            let (times, _) = replayed(&checks, &Settings::new());
            times[0] == times[1]
        };
        assert!(at_once(Some(2), None, ["/a", "/a"]));
        assert!(!at_once(Some(1), None, ["/a", "/b"]));
        assert!(at_once(None, Some(1), ["/a", "/b"]));
        assert!(!at_once(None, Some(1), ["/a", "/a"]));
    }

    #[test]
    fn a_measured_weight_is_the_p90_of_the_cores_kept_busy() {
        let mut checks = [4, 1, 1, 2, 3, 1].map(|busy| check(0, 4, 1_000, busy));
        checks[0].ok = Some(false);
        let measured = |checks: &[Record], from, min_weight| {
            let current = setting(from, min_weight);
            let (mut measured, _) = Measured::of(&current, checks, "ours", ON_4_CORES);
            let measured = measured.pop()?;
            Some((measured.to, measured.min_weight, measured.runs))
        };
        assert_eq!(measured(&checks, 4, None), Some((3, None, 5)));
        assert_eq!(measured(&checks, 4, Some(2)), Some((3, None, 5)));
        assert_eq!(measured(&checks, 4, Some(4)), Some((3, Some(3), 5)));
        assert_eq!(measured(&checks, 3, None), None);
        assert_eq!(measured(&checks[..5], 4, None), None);
    }
}
