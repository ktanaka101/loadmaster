//! `loadmaster report`: what the history log says of the checks that ran. Those
//! that only recorded (measure-only) are a baseline for the others.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use anyhow::Result;
use serde::Serialize;

use crate::config;
use crate::cpu;
use crate::history::{self, CheckResult, Period, Record};
use crate::run::SATURATED;
use crate::time::{format_ms, format_time};
use crate::words::{count, format_uses, print, table};

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    period: Period,

    /// Only checks run from a directory whose path contains TEXT, e.g. a
    /// project name shared by its worktrees
    #[arg(long, value_name = "TEXT")]
    dir: Option<String>,
    /// Only checks with an extra argument (after `--`) that contains TEXT,
    /// e.g. a flag tried with a task
    #[arg(long, value_name = "TEXT")]
    args: Option<String>,
    /// Print it as JSON, for tools
    #[arg(long)]
    json: bool,
}

/// A task that keeps this many times its cores busy uses more than it asks for.
const OVER: f64 = 1.2;

pub fn run(args: Args) -> Result<i32> {
    let as_json = args.json;
    let state_dir = config::state_dir()?;
    let (records, skipped_lines) = history::read(&state_dir)?;
    let report = Report {
        history: history::path(&state_dir).display().to_string(),
        skipped_lines,
        ..Report::of(history::checks(records), args, cpu::cores())
    };
    if as_json {
        print(&format!("{:#}\n", serde_json::to_value(&report)?));
    } else {
        print(&report.lines());
    }
    Ok(0)
}

#[derive(Default, Serialize)]
struct Report {
    history: String,
    since_ms: Option<u64>,
    until_ms: Option<u64>,
    dir: Option<String>,
    args: Option<String>,
    skipped_lines: usize,
    /// Left out: stopped with `loadmaster cancel`.
    canceled: usize,
    sections: Vec<Section>,
}

/// The checks that ran under one setting of the machine.
#[derive(Serialize)]
struct Section {
    mode: Mode,
    capacity: u32,
    checks: usize,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    /// As if each had started when it got in line, and run as long as it did.
    demand: Stacking,
    /// As they ran.
    in_use: Stacking,
    /// The 1-minute load averages when tasks ended.
    load_average: Spread<f64>,
    cpus: Option<u32>,
    bad: Bad,
    tasks: Vec<Row>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    MeasureOnly,
    Admission,
}

/// What checks that ran at once added up to.
#[derive(Debug, PartialEq, Serialize)]
pub struct Stacking {
    /// The share of the time that any ran.
    pub over_capacity: f64,
    pub peak: u64,
}

#[derive(Debug, Serialize)]
pub struct Spread<T> {
    pub median: Option<T>,
    pub p90: Option<T>,
    pub max: Option<T>,
}

/// The checks that failed or were killed, where the CPUs were measured.
#[derive(Serialize)]
struct Bad {
    measured: usize,
    /// While they were [`SATURATED`]: the load may be why.
    saturated: usize,
}

/// The checks of a task that ran with the same setting.
#[derive(Serialize)]
struct Row {
    task: String,
    weight: u32,
    min_weight: Option<u32>,
    uses: BTreeMap<String, u32>,
    checks: usize,
    passed: usize,
    failed: usize,
    killed: usize,
    left_line: usize,
    not_run: usize,
    /// The cores that those that passed kept busy.
    cores: Spread<f64>,
    /// Their 90th percentile is [`OVER`] the weight.
    over_weight: bool,
    /// How many of them kept [`OVER`] the cores they got busy.
    over_grant: Option<usize>,
    /// Of those that passed.
    run_ms: Spread<u64>,
    wait_ms: Spread<u64>,
}

impl<T: Copy + PartialOrd> Spread<T> {
    /// By nearest rank.
    pub fn of(values: impl IntoIterator<Item = T>) -> Spread<T> {
        let mut sorted: Vec<T> = values.into_iter().collect();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
        let at = |share: f64| {
            let rank = (share * sorted.len() as f64).ceil() as usize;
            sorted.get(rank.saturating_sub(1)).copied()
        };
        Spread {
            median: at(0.5),
            p90: at(0.9),
            max: at(1.0),
        }
    }
}

impl Stacking {
    /// Of what runs from one time until before another.
    pub fn of(ran: impl IntoIterator<Item = (u64, u64, u64)>, capacity: u64) -> Stacking {
        let mut changes: BTreeMap<u64, i64> = BTreeMap::new();
        for (start, end, weight) in ran {
            *changes.entry(start).or_default() += weight.cast_signed();
            *changes.entry(end).or_default() -= weight.cast_signed();
        }
        let (mut busy, mut over, mut peak) = (0, 0, 0);
        let (mut level, mut since) = (0u64, 0);
        for (at, change) in changes {
            if level > 0 {
                busy += at - since;
            }
            if level > capacity {
                over += at - since;
            }
            level = level.saturating_add_signed(change);
            peak = peak.max(level);
            since = at;
        }
        Stacking {
            over_capacity: over as f64 / busy.max(1) as f64,
            peak,
        }
    }
}

impl Report {
    fn of(checks: Vec<Record>, args: Args, cpus: Option<u32>) -> Report {
        let has = |text: &Option<String>, within: &[String]| {
            let text = text.as_deref();
            text.is_none_or(|text| within.iter().any(|one| one.contains(text)))
        };
        let (canceled, checks): (Vec<Record>, Vec<Record>) = checks
            .into_iter()
            .filter(|check| args.period.has(check))
            .filter(|check| has(&args.dir, std::slice::from_ref(&check.dir)))
            .filter(|check| has(&args.args, &check.args))
            .partition(|check| check.result() == CheckResult::Canceled);
        let mut sections: BTreeMap<(Mode, u32), Vec<Record>> = BTreeMap::new();
        for check in checks {
            let mode = if check.measure_only {
                Mode::MeasureOnly
            } else {
                Mode::Admission
            };
            sections
                .entry((mode, check.capacity))
                .or_default()
                .push(check);
        }
        let section = |((mode, capacity), checks): (_, Vec<Record>)| {
            Section::of(mode, capacity, &checks, cpus)
        };
        Report {
            since_ms: args.period.since,
            until_ms: args.period.until,
            dir: args.dir,
            args: args.args,
            canceled: canceled.len(),
            sections: sections.into_iter().map(section).collect(),
            ..Report::default()
        }
    }

    fn lines(&self) -> String {
        let mut out = format!("history: {}\n", self.history);
        if let Some(since) = self.since_ms {
            out += &format!("only checks that got in line from {}\n", format_time(since));
        }
        if let Some(until) = self.until_ms {
            out += &format!(
                "only checks that got in line before {}\n",
                format_time(until)
            );
        }
        if let Some(dir) = &self.dir {
            out += &format!("only checks run from directories containing `{dir}`\n");
        }
        if let Some(text) = &self.args {
            out += &format!("only checks with an argument containing `{text}`\n");
        }
        if self.skipped_lines > 0 {
            out += &format!(
                "skipped {}: cut short, or written by loadmaster 0.15 or before\n",
                count(self.skipped_lines, "line")
            );
        }
        if self.canceled > 0 {
            out += &format!(
                "left out {} stopped with `loadmaster cancel`\n",
                count(self.canceled, "check")
            );
        }
        if self.sections.is_empty() {
            return out + "no checks\n";
        }
        for section in &self.sections {
            out += "\n";
            out += &section.lines();
        }
        out += "\nA check is one request, with its re-runs after exit code 75. KILLED: by a \
                signal while it ran\n(usually a timeout), or its loadmaster was. LEFT LINE: \
                stopped before it started, or gave up and\nwas not run again. NOT RUN: could not \
                start. CORES: kept busy by the checks that passed; RUN:\ntheirs. WAIT: from \
                getting in line to starting, or to leaving it.\n";
        let mut rows = self.sections.iter().flat_map(|section| &section.tasks);
        if rows.clone().any(|row| row.over_grant.unwrap_or(0) > 0) {
            out += &format!(
                "OVER: how many kept more than {OVER} times the cores they got busy: the task \
                 does not size itself by\nLOADMASTER_WEIGHT, or its weight is too low.\n"
            );
        }
        if rows.any(|row| row.over_weight) {
            out += &format!(
                "!: at least a tenth of its checks kept more than {OVER} times its weight busy: \
                 raise the weight.\n"
            );
        }
        out
    }
}

impl Section {
    fn of(mode: Mode, capacity: u32, checks: &[Record], cpus: Option<u32>) -> Section {
        let ran = || {
            checks
                .iter()
                .filter_map(|check| Some((check, check.run_ms?)))
        };
        let demand = ran().map(|(check, run)| {
            let asked = check.queued_at;
            (asked, asked + run, check.weight.into())
        });
        let in_use = ran().map(|(check, _)| {
            let started = check.queued_at + check.wait_ms;
            (started, check.ended_at(), check.cores().into())
        });
        let bad = || {
            let is_bad = |check: &&Record| {
                matches!(check.result(), CheckResult::Failed | CheckResult::Killed)
            };
            let bad = checks.iter().filter(is_bad);
            bad.filter_map(|check| Some(check.machine_busy? / f64::from(cpus?)))
        };
        let mut tasks: BTreeMap<_, Vec<&Record>> = BTreeMap::new();
        for check in checks {
            let setting = (&check.task, check.weight, check.min_weight, &check.uses);
            tasks.entry(setting).or_default().push(check);
        }
        Section {
            mode,
            capacity,
            checks: checks.len(),
            from_ms: checks.iter().map(|check| check.queued_at).min(),
            to_ms: checks.iter().map(Record::ended_at).max(),
            demand: Stacking::of(demand, capacity.into()),
            in_use: Stacking::of(in_use, capacity.into()),
            load_average: Spread::of(checks.iter().filter_map(|check| check.load)),
            cpus,
            bad: Bad {
                measured: bad().count(),
                saturated: bad().filter(|&busy| busy >= SATURATED).count(),
            },
            tasks: tasks.values().map(|checks| Row::of(checks)).collect(),
        }
    }

    fn lines(&self) -> String {
        let time = |at: Option<u64>| at.map_or_else(String::new, format_time);
        let mode = match self.mode {
            Mode::MeasureOnly => "measure-only",
            Mode::Admission => "admission",
        };
        let mut out = format!(
            "== {mode} (capacity {}): {}, {} to {}\n",
            self.capacity,
            count(self.checks, "check"),
            time(self.from_ms),
            time(self.to_ms)
        );
        let share = |stacking: &Stacking| {
            format!(
                "above capacity {:.0}% of the time checks ran, peak {}",
                100.0 * stacking.over_capacity,
                stacking.peak
            )
        };
        if self.demand.peak > 0 {
            out += &match self.mode {
                Mode::MeasureOnly => format!("weight in use: {}\n", share(&self.in_use)),
                Mode::Admission => format!(
                    "demand: {} (held back by loadmaster; in use peaked at {})\n",
                    share(&self.demand),
                    self.in_use.peak
                ),
            };
        }
        if let (Some(median), Some(p90)) = (self.load_average.median, self.load_average.p90) {
            let cpus = self.cpus.map_or(String::new(), |n| format!(" ({n} CPUs)"));
            out +=
                &format!("load average when tasks ended: median {median:.1}, p90 {p90:.1}{cpus}\n");
        }
        if self.bad.measured > 0 {
            out += &format!(
                "failed or killed with the CPUs {:.0}% busy or more while they ran: {} of {}\n",
                SATURATED * 100.0,
                self.bad.saturated,
                self.bad.measured
            );
        }
        let header = [
            "TASK",
            "WEIGHT",
            "USES",
            "CORES MED",
            "CORES P90",
            "OVER",
            "CHECKS",
            "PASSED",
            "FAILED",
            "KILLED",
            "LEFT LINE",
            "NOT RUN",
            "RUN MED",
            "RUN P90",
            "WAIT MED",
            "WAIT P90",
            "WAIT MAX",
        ];
        let mut rows = vec![header.map(str::to_owned).to_vec()];
        rows.extend(self.tasks.iter().map(Row::cells));
        out + "\n" + &table(&rows)
    }
}

impl Row {
    fn of(checks: &[&Record]) -> Row {
        let setting = checks[0];
        let how_many = |result| checks.iter().filter(|c| c.result() == result).count();
        let passed = || checks.iter().filter(|c| c.result() == CheckResult::Passed);
        let cores = Spread::of(passed().filter_map(|check| check.cores_busy()));
        let over = |busy: f64, cores: u32| busy > OVER * f64::from(cores);
        Row {
            task: setting.task.clone(),
            weight: setting.weight,
            min_weight: setting.min_weight,
            uses: setting.uses.clone(),
            checks: checks.len(),
            passed: how_many(CheckResult::Passed),
            failed: how_many(CheckResult::Failed),
            killed: how_many(CheckResult::Killed),
            left_line: how_many(CheckResult::LeftLine),
            not_run: how_many(CheckResult::NotRun),
            over_weight: cores.p90.is_some_and(|busy| over(busy, setting.weight)),
            over_grant: cores.max.map(|_| {
                let over = |check: &Record| over(check.cores_busy().unwrap_or(0.0), check.cores());
                passed().filter(|check| over(check)).count()
            }),
            cores,
            run_ms: Spread::of(passed().filter_map(|check| check.run_ms)),
            wait_ms: Spread::of(checks.iter().map(|check| check.wait_ms)),
        }
    }

    fn cells(&self) -> Vec<String> {
        let or_dash = |cell: Option<String>| cell.unwrap_or_else(|| "-".to_owned());
        let cores = |cores: Option<f64>| or_dash(cores.map(|cores| format!("{cores:.1}")));
        let time = |ms: Option<u64>| or_dash(ms.map(format_ms));
        let mut weight = self.weight.to_string();
        if let Some(least) = self.min_weight {
            weight += &format!(" (from {least})");
        }
        let flag = if self.over_weight { "!" } else { "" };
        vec![
            self.task.clone(),
            weight,
            format_uses(&self.uses),
            cores(self.cores.median),
            cores(self.cores.p90) + flag,
            or_dash(self.over_grant.map(|n| n.to_string())),
            self.checks.to_string(),
            self.passed.to_string(),
            self.failed.to_string(),
            self.killed.to_string(),
            self.left_line.to_string(),
            self.not_run.to_string(),
            time(self.run_ms.median),
            time(self.run_ms.p90),
            time(self.wait_ms.median),
            time(self.wait_ms.p90),
            time(self.wait_ms.max),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A check that ran at once, for 10 s, and passed.
    fn passed(queued_at: u64) -> Record {
        Record {
            task: "test".to_owned(),
            weight: 4,
            capacity: 8,
            queued_at,
            run_ms: Some(10_000),
            ok: Some(true),
            ..Record::default()
        }
    }

    fn failed(machine_busy: Option<f64>) -> Record {
        Record {
            ok: Some(false),
            machine_busy,
            ..passed(0)
        }
    }

    fn report(checks: Vec<Record>) -> Report {
        let args = Args {
            period: Period::default(),
            dir: None,
            args: None,
            json: false,
        };
        Report::of(checks, args, Some(14))
    }

    #[test]
    fn a_spread_is_by_nearest_rank() {
        let spread = Spread::of([5, 1, 4, 2, 3]);
        assert_eq!(
            [spread.median, spread.p90, spread.max],
            [Some(3), Some(5), Some(5)]
        );
        assert_eq!(Spread::<u64>::of([]).max, None);
    }

    #[test]
    fn demand_is_what_would_have_run_without_a_line() {
        // Three checks of 4 asked for at once, with a capacity of 8: one waited.
        // And one that started with 2 of its 8 cores.
        let waited = Record {
            wait_ms: 10_000,
            ..passed(0)
        };
        let granted = Record {
            weight: 8,
            granted: Some(2),
            ..passed(100_000)
        };
        let report = report(vec![passed(0), passed(0), waited, granted]);
        let section = &report.sections[0];
        assert_eq!((section.demand.peak, section.in_use.peak), (12, 8));
        assert_eq!(section.demand.over_capacity, 0.5);
        assert_eq!(section.in_use.over_capacity, 0.0);
    }

    #[test]
    fn checks_are_apart_by_the_machines_setting_and_the_tasks() {
        let with = |weight, uses: &[&str]| Record {
            weight,
            uses: uses.iter().map(|&name| (name.to_owned(), 1)).collect(),
            ..passed(0)
        };
        let measured = Record {
            measure_only: true,
            ..passed(0)
        };
        let checks = vec![
            with(8, &["db"]),
            with(8, &[]),
            with(8, &["db"]),
            with(6, &[]),
            measured,
        ];
        let report = report(checks);
        let modes = report.sections.iter().map(|section| section.mode);
        assert!(modes.eq([Mode::MeasureOnly, Mode::Admission]));
        let rows = report.sections[1].tasks.iter();
        let rows: Vec<_> = rows
            .map(|row| (row.weight, row.uses.len(), row.checks))
            .collect();
        assert_eq!(rows, [(6, 0, 1), (8, 0, 1), (8, 1, 2)]);
    }

    #[test]
    fn checks_that_used_more_than_they_asked_for_or_got_are_flagged() {
        let used = |cores: u64, granted| Record {
            cpu_ms: Some(cores * 10_000),
            granted,
            ..passed(0)
        };
        // One in ten above its weight of 4 is not enough, two in eleven are.
        let mut checks = vec![used(4, None); 9];
        checks.push(used(6, None));
        let flags = |checks: &[Record]| {
            let row = &report(checks.to_vec()).sections[0].tasks[0];
            (row.over_weight, row.over_grant)
        };
        assert_eq!(flags(&checks), (false, Some(1)));
        checks.push(used(6, None));
        assert_eq!(flags(&checks), (true, Some(2)));
        assert_eq!(flags(&[used(4, Some(2)), used(4, None)]), (false, Some(1)));
        assert_eq!(flags(&[passed(0)]), (false, None));
    }

    #[test]
    fn failures_on_a_saturated_machine_are_told_apart() {
        let passed = Record {
            machine_busy: Some(14.0),
            ..passed(0)
        };
        let checks = vec![failed(Some(13.5)), failed(Some(5.0)), failed(None), passed];
        let bad = &report(checks).sections[0].bad;
        assert_eq!((bad.saturated, bad.measured), (1, 2));
    }

    #[test]
    fn checks_can_be_chosen() {
        let ours = Record {
            dir: "/src/app-wt1".to_owned(),
            args: vec!["--workers=4".to_owned()],
            ..passed(5_000)
        };
        let canceled = Record {
            outcome: history::Outcome::Canceled,
            ..ours.clone()
        };
        let chosen = |since, until, dir: Option<&str>, text: Option<&str>| {
            let args = Args {
                period: Period { since, until },
                dir: dir.map(str::to_owned),
                args: text.map(str::to_owned),
                json: false,
            };
            let report = Report::of(vec![ours.clone(), canceled.clone()], args, None);
            let checks: usize = report.sections.iter().map(|section| section.checks).sum();
            assert_eq!(checks, report.canceled);
            checks == 1
        };
        assert!(chosen(
            Some(5_000),
            Some(5_001),
            Some("app"),
            Some("workers")
        ));
        assert!(!chosen(Some(5_001), None, None, None));
        assert!(!chosen(None, Some(5_000), None, None));
        assert!(!chosen(None, None, Some("other"), None));
        assert!(!chosen(None, None, None, Some("watch")));
    }
}
