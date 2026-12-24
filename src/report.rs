//! `loadmaster report`: what the history log says about the checks that ran,
//! so a user can tell whether admission helps on their machine.
//!
//! Runs are grouped by machine setting (measure-only or admission, and the
//! capacity), so a measure-only baseline can be compared with admission.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::config;
use crate::error::{Error, Result};
use crate::history::{self, CheckResult, Record};
use crate::process;
use crate::words::print;

#[derive(clap::Args)]
pub struct Args {
    /// Only checks that got in line from this time on: a period ago (12h,
    /// 7d, 2w) or a local time (2026-10-12T16:44, 2026-10-12)
    #[arg(long, value_name = "TIME", value_parser = parse_time)]
    since: Option<Time>,

    /// Only checks that got in line before this time, given like --since
    #[arg(long, value_name = "TIME", value_parser = parse_time)]
    until: Option<Time>,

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

pub fn run(args: Args) -> Result<i32> {
    let state_dir = config::state_dir()?;
    let (records, unreadable) = history::read(&state_dir)?;
    let now = history::unix_ms(SystemTime::now());
    let since = args.since.map(|time| time.at(now));
    let until = args.until.map(|time| time.at(now));
    if let (Some(since), Some(until)) = (since, until)
        && until <= since
    {
        return Err(Error::Usage("--until must be after --since".to_owned()));
    }
    let options = Options {
        source: &history::path(&state_dir),
        since,
        until,
        dir: args.dir.as_deref(),
        args: args.args.as_deref(),
        unreadable,
        cpus: process::online_cpus(),
    };
    if args.json {
        print(&format!("{:#}\n", json(records, &options)));
    } else {
        print(&render(records, &options));
    }
    Ok(0)
}

/// How the weights of checks running at once stacked up over time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stacking {
    /// Time during which at least one check was running.
    pub busy_ms: u64,
    /// The part of `busy_ms` in which their weights exceeded the capacity.
    pub over_ms: u64,
    /// The largest total weight at any moment.
    pub peak: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Overlap {
    /// As if each check had started the moment it got in line. Runs under
    /// contention would have taken longer, so this is an underestimate.
    pub demand: Stacking,
    /// As the checks really ran.
    pub in_use: Stacking,
}

/// Replays the checks whose run time is known, twice: as demanded and as run.
/// The time a task's leftover processes kept its slot is not known, so it is
/// not counted.
pub fn overlap(checks: &[Record], capacity: u32) -> Overlap {
    let ran: Vec<(&Record, u64)> = checks.iter().filter_map(|c| Some((c, c.run_ms?))).collect();
    let demand = ran
        .iter()
        .map(|&(c, run)| (c.queued_at, c.queued_at + run, c.weight));
    // What each held: its weight, or the fewer cores it started with.
    let in_use = ran.iter().map(|&(c, run)| {
        let start = c.queued_at + c.wait_ms;
        (start, start + run, c.cores())
    });
    Overlap {
        demand: stacking(demand, capacity),
        in_use: stacking(in_use, capacity),
    }
}

/// Sweeps half-open intervals `(start, end, weight)`.
fn stacking(intervals: impl Iterator<Item = (u64, u64, u32)>, capacity: u32) -> Stacking {
    let mut changes: BTreeMap<u64, i64> = BTreeMap::new();
    for (start, end, weight) in intervals.filter(|&(start, end, _)| end > start) {
        *changes.entry(start).or_default() += i64::from(weight);
        *changes.entry(end).or_default() -= i64::from(weight);
    }
    let mut result = Stacking::default();
    let mut level = 0u64;
    let mut since = 0u64;
    for (at, delta) in changes {
        if level > 0 {
            result.busy_ms += at - since;
        }
        if level > u64::from(capacity) {
            result.over_ms += at - since;
        }
        level = level.saturating_add_signed(delta);
        result.peak = result.peak.max(level);
        since = at;
    }
    result
}

/// Nearest-rank percentile of an unsorted sample.
pub fn percentile<T: Copy + PartialOrd>(values: &[T], p: f64) -> Option<T> {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let rank = (p * sorted.len() as f64).ceil() as usize;
    sorted.get(rank.max(1) - 1).copied()
}

pub struct Options<'a> {
    pub source: &'a Path,
    /// Only checks that got in line at or after this time (Unix ms).
    pub since: Option<u64>,
    /// Only checks that got in line before this time (Unix ms).
    pub until: Option<u64>,
    /// Only checks run from a directory whose path contains this.
    pub dir: Option<&'a str>,
    /// Only checks with an extra argument that contains this.
    pub args: Option<&'a str>,
    /// Lines of the log that could not be read.
    pub unreadable: usize,
    pub cpus: Option<usize>,
}

/// The checks `options` keep, and those of them stopped with `loadmaster
/// cancel`, which are left out of the counts.
fn selected(records: Vec<Record>, options: &Options) -> (Vec<Record>, Vec<Record>) {
    let (canceled, checks): (Vec<Record>, Vec<Record>) = history::checks(records)
        .into_iter()
        .filter(|c| options.since.is_none_or(|since| c.queued_at >= since))
        .filter(|c| options.until.is_none_or(|until| c.queued_at < until))
        .filter(|c| options.dir.is_none_or(|dir| c.dir.contains(dir)))
        .filter(|c| {
            options
                .args
                .is_none_or(|text| c.args.iter().any(|a| a.contains(text)))
        })
        .partition(|c| c.result() == CheckResult::Canceled);
    (checks, canceled)
}

/// Measure-only first: it is the baseline to compare against.
fn sections(checks: Vec<Record>) -> BTreeMap<(bool, u32), Vec<Record>> {
    let mut sections: BTreeMap<(bool, u32), Vec<Record>> = BTreeMap::new();
    for check in checks {
        sections
            .entry((!check.measure_only, check.capacity))
            .or_default()
            .push(check);
    }
    sections
}

/// The report as JSON, for tools: what the text says, as data.
pub fn json(records: Vec<Record>, options: &Options) -> serde_json::Value {
    use serde_json::json;
    let (checks, canceled) = selected(records, options);
    let sections: Vec<serde_json::Value> = sections(checks)
        .iter()
        .map(|((admission, capacity), checks)| {
            let o = overlap(checks, *capacity);
            let share = |s: Stacking| s.over_ms as f64 / s.busy_ms.max(1) as f64;
            let loads: Vec<f64> = checks.iter().filter_map(|c| c.load).collect();
            json!({
                "mode": if *admission { "admission" } else { "measure_only" },
                "capacity": capacity,
                "checks": checks.len(),
                "from_ms": checks.iter().map(|c| c.queued_at).min(),
                "to_ms": checks.iter().map(Record::ended_at).max(),
                "demand": {"over_capacity": share(o.demand), "peak": o.demand.peak},
                "in_use": {"over_capacity": share(o.in_use), "peak": o.in_use.peak},
                "load_average": {"median": percentile(&loads, 0.5), "p90": percentile(&loads, 0.9)},
                "tasks": rows(checks).iter().map(|r| json!({
                    "task": r.task,
                    "weight": r.weight,
                    "min_weight": r.min_weight,
                    "uses": r.uses,
                    "checks": r.checks,
                    "passed": r.passed,
                    "failed": r.failed,
                    "killed": r.killed,
                    "left_line": r.left_line,
                    "not_run": r.not_run,
                    "cores": {"median": r.cores_median, "p90": r.cores_p90},
                    "over_weight": r.over_weight,
                    "over_grant": r.over_grant,
                    "run_ms": {"median": r.run_median_ms, "p90": r.run_p90_ms},
                    "wait_ms": {"median": r.wait_median_ms, "p90": r.wait_p90_ms, "max": r.wait_max_ms},
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "history": options.source.display().to_string(),
        "since_ms": options.since,
        "until_ms": options.until,
        "dir": options.dir,
        "args": options.args,
        "skipped_lines": options.unreadable,
        "canceled": canceled.len(),
        "sections": sections,
    })
}

/// The whole report, as printed by `loadmaster report`.
pub fn render(records: Vec<Record>, options: &Options) -> String {
    let (checks, canceled) = selected(records, options);
    let mut out = format!("history: {}\n", options.source.display());
    match (options.since, options.until) {
        (Some(since), Some(until)) => {
            out += &format!(
                "only checks that got in line from {} and before {}\n",
                format_time(since),
                format_time(until)
            );
        }
        (Some(since), None) => {
            out += &format!("only checks that got in line from {}\n", format_time(since));
        }
        (None, Some(until)) => {
            out += &format!(
                "only checks that got in line before {}\n",
                format_time(until)
            );
        }
        (None, None) => {}
    }
    if let Some(dir) = options.dir {
        out += &format!("only checks run from directories containing `{dir}`\n");
    }
    if let Some(text) = options.args {
        out += &format!("only checks with an argument containing `{text}`\n");
    }
    if options.unreadable > 0 {
        out += &format!(
            "skipped {} line(s) that are not records of this version's format (cut short, \
             or written by an older version)\n",
            options.unreadable
        );
    }
    if !canceled.is_empty() {
        out += &format!(
            "left out {} check(s) stopped with `loadmaster cancel`\n",
            canceled.len()
        );
    }
    if checks.is_empty() {
        out += if options.since.is_some() || options.until.is_some() {
            "no checks in this period\n"
        } else if options.dir.is_some() && options.args.is_some() {
            "no such checks\n"
        } else if options.dir.is_some() {
            "no checks run from such directories\n"
        } else if options.args.is_some() {
            "no checks with such arguments\n"
        } else {
            "no checks recorded yet\n"
        };
        return out;
    }

    let mut flagged = Flags::default();
    for ((admission, capacity), checks) in &sections(checks) {
        out += "\n";
        let (text, flags) = section(!admission, *capacity, checks, options.cpus);
        out += &text;
        flagged.weight |= flags.weight;
        flagged.grant |= flags.grant;
    }
    out += "\nA check is one request, re-runs after exit code 75 included. KILLED: ended by a \
            signal while it\nran (usually a timeout) or loadmaster was killed meanwhile. \
            LEFT LINE: stopped before it started\n(a timeout or interrupt while waiting, or \
            it gave up and was not re-run). NOT RUN: could not\nbe started. CORES: CPU time / \
            run time of passed checks. RUN: passed checks. WAIT: from first\ngetting in line \
            to starting (or to the end, if it never started).\n";
    if flagged.grant {
        out += &format!(
            "OVER: passed checks that kept more than {OVER_WEIGHT} times the cores they got \
             busy (their weight,\nor fewer while CPU was busy outside the queue): they do not \
             size themselves by LOADMASTER_WEIGHT,\nor their weight is too low.\n"
        );
    }
    if flagged.weight {
        out += &format!(
            "!: at least a tenth of the runs kept more than {OVER_WEIGHT} times their weight in \
             cores busy:\nthey use more than their slot accounts for; raise the weight.\n"
        );
    }
    out
}

/// CORES P90 above this many times the weight is flagged: the task often
/// keeps more cores busy than its slot accounts for. So is a check that kept
/// more than this many times the cores it got busy.
const OVER_WEIGHT: f64 = 1.2;

/// What a table flags: tasks that often use more cores than their weight,
/// and checks that used more than they got.
#[derive(Default, Clone, Copy)]
struct Flags {
    weight: bool,
    grant: bool,
}

/// One section of the report, and whether its table flags a task.
fn section(
    measure_only: bool,
    capacity: u32,
    checks: &[Record],
    cpus: Option<usize>,
) -> (String, Flags) {
    let mode = if measure_only {
        "measure-only"
    } else {
        "admission"
    };
    let first = checks.iter().map(|c| c.queued_at).min().unwrap_or(0);
    let last = checks.iter().map(Record::ended_at).max().unwrap_or(0);
    let mut out = format!(
        "== {mode} (capacity {capacity}): {} check(s), {} to {}\n",
        checks.len(),
        format_time(first),
        format_time(last)
    );
    let o = overlap(checks, capacity);
    let share = |s: Stacking| 100.0 * s.over_ms as f64 / s.busy_ms.max(1) as f64;
    if measure_only && o.in_use.busy_ms > 0 {
        out += &format!(
            "weight in use: above capacity {:.0}% of the time checks ran, peak {}\n",
            share(o.in_use),
            o.in_use.peak
        );
    } else if o.demand.busy_ms > 0 {
        out += &format!(
            "demand: above capacity {:.0}% of the time checks ran, peak {} \
             (held back by loadmaster; in use peaked at {})\n",
            share(o.demand),
            o.demand.peak,
            o.in_use.peak
        );
    }
    let loads: Vec<f64> = checks.iter().filter_map(|c| c.load).collect();
    if let (Some(median), Some(p90)) = (percentile(&loads, 0.5), percentile(&loads, 0.9)) {
        let cpus = cpus.map_or(String::new(), |n| format!(" ({n} CPUs)"));
        out += &format!("load average when tasks ended: median {median:.1}, p90 {p90:.1}{cpus}\n");
    }
    out += &saturated_line(checks, cpus);
    out += "\n";
    let (table, flags) = task_table(checks);
    out += &table;
    (out, flags)
}

/// How many of the checks that failed or were killed ran while the machine's
/// CPUs were nearly all busy, inside the queue or outside it: those may have
/// failed from the load rather than the code.
fn saturated_line(checks: &[Record], cpus: Option<usize>) -> String {
    let Some(cpus) = cpus else {
        return String::new();
    };
    let bad: Vec<&Record> = checks
        .iter()
        .filter(|c| matches!(c.result(), CheckResult::Failed | CheckResult::Killed))
        .filter(|c| c.machine_busy.is_some())
        .collect();
    if bad.is_empty() {
        return String::new();
    }
    let saturated = bad
        .iter()
        .filter(|c| c.machine_busy.is_some_and(|b| b >= SATURATED * cpus as f64))
        .count();
    format!(
        "failed or killed with the CPUs {:.0}% busy or more while they ran: {saturated} of {}\n",
        SATURATED * 100.0,
        bad.len()
    )
}

/// The share of the CPUs busy above which a failed check counts as run on a
/// saturated machine; `loadmaster run` notes those as they happen.
pub const SATURATED: f64 = 0.95;

/// A task with one weight, one least it may start with, and one set of
/// resources: a row of the table.
type Setting<'a> = (&'a str, u32, Option<u32>, &'a BTreeMap<String, u32>);

/// One row of the per-task table: a task with one setting, and how its
/// checks fared. The table and `report --json` both show these.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub task: String,
    pub weight: u32,
    /// The least it may start with, if fewer than its weight.
    pub min_weight: Option<u32>,
    pub uses: BTreeMap<String, u32>,
    pub checks: usize,
    pub passed: usize,
    pub failed: usize,
    pub killed: usize,
    pub left_line: usize,
    pub not_run: usize,
    /// The cores its passed runs kept busy: median and 90th percentile.
    pub cores_median: Option<f64>,
    pub cores_p90: Option<f64>,
    /// Whether the 90th percentile is above [`OVER_WEIGHT`] times its weight.
    pub over_weight: bool,
    /// Passed runs that kept more than [`OVER_WEIGHT`] times the cores they
    /// got busy; `None` if none was measured.
    pub over_grant: Option<usize>,
    pub run_median_ms: Option<u64>,
    pub run_p90_ms: Option<u64>,
    pub wait_median_ms: Option<u64>,
    pub wait_p90_ms: Option<u64>,
    pub wait_max_ms: Option<u64>,
}

/// The rows of `checks`, one per setting of a task: during a switch-over,
/// old branches run it with another weight or other resources.
pub fn rows(checks: &[Record]) -> Vec<Row> {
    let mut by_task: BTreeMap<Setting, Vec<&Record>> = BTreeMap::new();
    for check in checks {
        by_task
            .entry((&check.task, check.weight, check.min_weight, &check.uses))
            .or_default()
            .push(check);
    }
    by_task
        .into_iter()
        .map(|((task, weight, min_weight, uses), checks)| {
            let count = |result| checks.iter().filter(|c| c.result() == result).count();
            let passed = || checks.iter().filter(|c| c.result() == CheckResult::Passed);
            let runs: Vec<u64> = passed().filter_map(|c| c.run_ms).collect();
            let measured: Vec<(f64, u32)> = passed()
                .filter_map(|c| Some((c.cores_busy()?, c.cores())))
                .collect();
            let cores: Vec<f64> = measured.iter().map(|&(cores, _)| cores).collect();
            let cores_p90 = percentile(&cores, 0.9);
            let waits: Vec<u64> = checks.iter().map(|c| c.wait_ms).collect();
            Row {
                task: task.to_owned(),
                weight,
                min_weight,
                uses: uses.clone(),
                checks: checks.len(),
                passed: count(CheckResult::Passed),
                failed: count(CheckResult::Failed),
                killed: count(CheckResult::Killed),
                left_line: count(CheckResult::LeftLine),
                not_run: count(CheckResult::NotRun),
                cores_median: percentile(&cores, 0.5),
                cores_p90,
                over_weight: cores_p90.is_some_and(|c| c > OVER_WEIGHT * f64::from(weight)),
                // Each against the cores it got.
                over_grant: (!measured.is_empty()).then(|| {
                    measured
                        .iter()
                        .filter(|&&(cores, got)| cores > OVER_WEIGHT * f64::from(got))
                        .count()
                }),
                run_median_ms: percentile(&runs, 0.5),
                run_p90_ms: percentile(&runs, 0.9),
                wait_median_ms: percentile(&waits, 0.5),
                wait_p90_ms: percentile(&waits, 0.9),
                wait_max_ms: waits.iter().copied().max(),
            }
        })
        .collect()
}

/// The per-task table, and what it flags.
fn task_table(checks: &[Record]) -> (String, Flags) {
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
    let mut rows = vec![header.map(String::from).to_vec()];
    let mut flags = Flags::default();
    let ms = |v: Option<u64>| {
        v.map_or("-".to_owned(), |ms| {
            format_duration(Duration::from_millis(ms))
        })
    };
    for row in self::rows(checks) {
        flags.weight |= row.over_weight;
        flags.grant |= row.over_grant.is_some_and(|n| n > 0);
        rows.push(vec![
            row.task.clone(),
            match row.min_weight {
                Some(least) => format!("{} (from {least})", row.weight),
                None => row.weight.to_string(),
            },
            if row.uses.is_empty() {
                "-".to_owned()
            } else {
                row.uses
                    .iter()
                    .map(|(name, amount)| format!("{name}={amount}"))
                    .collect::<Vec<_>>()
                    .join(",")
            },
            row.cores_median
                .map_or("-".to_owned(), |c| format!("{c:.1}")),
            row.cores_p90.map_or("-".to_owned(), |c| {
                format!("{c:.1}{}", if row.over_weight { "!" } else { "" })
            }),
            row.over_grant.map_or("-".to_owned(), |n| n.to_string()),
            row.checks.to_string(),
            row.passed.to_string(),
            row.failed.to_string(),
            row.killed.to_string(),
            row.left_line.to_string(),
            row.not_run.to_string(),
            ms(row.run_median_ms),
            ms(row.run_p90_ms),
            ms(row.wait_median_ms),
            ms(row.wait_p90_ms),
            ms(row.wait_max_ms),
        ]);
    }
    let widths: Vec<usize> = (0..header.len())
        .map(|col| {
            rows.iter()
                .map(|r| r[col].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    for row in &rows {
        let cells: Vec<String> = row
            .iter()
            .zip(&widths)
            .enumerate()
            .map(|(col, (cell, width))| {
                if col == 0 {
                    format!("{cell:<width$}")
                } else {
                    format!("{cell:>width$}")
                }
            })
            .collect();
        out += &cells.join("  ");
        out += "\n";
    }
    (out, flags)
}

/// A point in time for `--since` and `--until`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Time {
    /// That long before now.
    Ago(Duration),
    /// Unix milliseconds.
    At(u64),
}

impl Time {
    /// In Unix milliseconds, `now_ms` being the current time.
    pub fn at(self, now_ms: u64) -> u64 {
        match self {
            Time::Ago(period) => {
                now_ms.saturating_sub(u64::try_from(period.as_millis()).unwrap_or(u64::MAX))
            }
            Time::At(ms) => ms,
        }
    }
}

/// Parses `--since` and `--until`: a period ago (a number followed by `m`,
/// `h`, `d` or `w`) or a local time (`2026-10-12T16:44`, `2026-10-12 16:44`
/// or `2026-10-12`), so a report can cover the time around a change.
pub fn parse_time(text: &str) -> std::result::Result<Time, String> {
    parse_period(text)
        .map(Time::Ago)
        .or_else(|_| local_time(text).map(Time::At).ok_or(()))
        .map_err(|()| {
            format!(
                "expected a period like 7d or 12h, or a local time like 2026-10-12T16:44 or \
                 2026-10-12; got `{text}`"
            )
        })
}

/// A local date and time as Unix milliseconds, if it exists.
fn local_time(text: &str) -> Option<u64> {
    let (date, time) = match text.split_once(['T', ' ']) {
        Some((date, time)) => (date, Some(time)),
        None => (text, None),
    };
    let number = |s: &str, digits: usize| -> Option<i32> {
        (s.len() == digits && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    };
    let mut parts = date.split('-');
    let year = number(parts.next()?, 4)?;
    let month = number(parts.next()?, 2)?;
    let day = number(parts.next()?, 2)?;
    if parts.next().is_some() {
        return None;
    }
    let (hour, minute) = match time {
        None => (0, 0),
        Some(time) => {
            let (hour, minute) = time.split_once(':')?;
            (number(hour, 2)?, number(minute, 2)?)
        }
    };
    if !(1..=12).contains(&month) || !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }
    // SAFETY: an all-zero `tm` is a valid value to fill in.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = month - 1;
    tm.tm_mday = day;
    tm.tm_hour = hour;
    tm.tm_min = minute;
    // Let the C library decide whether daylight saving time applies.
    tm.tm_isdst = -1;
    // SAFETY: `tm` is valid for the duration of the call.
    let secs = unsafe { libc::mktime(&mut tm) };
    // mktime moves a time that does not exist into one that does: February
    // 30 into March, 02:30 on the night clocks skip from 02:00 to 03:00 into
    // 03:30. Such a time is not accepted.
    let moved = (tm.tm_mon, tm.tm_mday, tm.tm_hour, tm.tm_min) != (month - 1, day, hour, minute);
    if secs == -1 || moved {
        return None;
    }
    // A time before 1970 in UTC (midnight on 1970-01-01 east of Greenwich)
    // means "from the start".
    u64::try_from(secs.max(0)).ok()?.checked_mul(1000)
}

/// A number followed by `m`, `h`, `d` or `w`.
fn parse_period(text: &str) -> std::result::Result<Duration, String> {
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let unit_secs = match unit {
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        "w" => 7 * 86_400,
        _ => {
            return Err(format!(
                "expected a number followed by m, h, d or w, like 7d; got `{text}`"
            ));
        }
    };
    let number: u64 = number.parse().map_err(|_| {
        format!("expected a number followed by m, h, d or w, like 7d; got `{text}`")
    })?;
    Ok(Duration::from_secs(number.saturating_mul(unit_secs)))
}

/// A short human-readable duration: `0.4s`, `12s`, `3m05s`, `2h10m`.
pub fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    match secs {
        0..10 => format!("{:.1}s", d.as_secs_f64()),
        10..60 => format!("{secs}s"),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
    }
}

/// Unix milliseconds as local time, `2026-10-11 09:12`.
pub fn format_time(unix_ms: u64) -> String {
    // libc deprecates `time_t` on musl ahead of a change in its size; this
    // works with either size.
    #[allow(deprecated)]
    let secs = libc::time_t::try_from(unix_ms / 1000).unwrap_or(libc::time_t::MAX);
    // SAFETY: an all-zero `tm` is a valid value to be overwritten.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the duration of the call.
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return format!("{unix_ms} ms");
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::Outcome;

    fn render(records: &[Record], options: &Options) -> String {
        super::render(records.to_vec(), options)
    }

    fn record(job: i64, outcome: Outcome, queued_at: u64, wait_ms: u64) -> Record {
        Record {
            job,
            task: "test".to_owned(),
            weight: 4,
            capacity: 8,
            dir: "/src/app-wt1".to_owned(),
            outcome,
            queued_at,
            wait_ms,
            ..Record::default()
        }
    }

    fn exited(job: i64, queued_at: u64, wait_ms: u64, run_ms: u64, code: i32) -> Record {
        Record {
            run_ms: Some(run_ms),
            exit_code: Some(code),
            ok: Some(code == 0),
            ..record(job, Outcome::Exited, queued_at, wait_ms)
        }
    }

    fn options<'a>() -> Options<'a> {
        Options {
            source: Path::new("/state/history.jsonl"),
            since: None,
            until: None,
            dir: None,
            args: None,
            unreadable: 0,
            cpus: None,
        }
    }

    #[test]
    fn canceled_checks_are_left_out() {
        let text = render(
            &[
                exited(1, 0, 0, 10, 143),
                record(1, Outcome::Canceled, 0, 0),
                exited(2, 0, 0, 10, 0),
            ],
            &options(),
        );
        assert!(
            text.contains("left out 1 check(s) stopped with `loadmaster cancel`\n"),
            "{text}"
        );
        assert!(text.contains(": 1 check(s), "), "{text}");
    }

    #[test]
    fn failures_on_a_saturated_machine_are_counted() {
        let busy = |entry: Record, busy| Record {
            machine_busy: Some(busy),
            ..entry
        };
        let entries = [
            busy(exited(1, 0, 0, 10, 1), 13.5),
            busy(exited(2, 0, 0, 10, 1), 5.0),
            Record {
                signal: Some(15),
                ok: None,
                ..busy(exited(3, 0, 0, 10, 143), 14.0)
            },
            // Passed: not counted, however busy.
            busy(exited(4, 0, 0, 10, 0), 14.0),
            // Not measured: not counted.
            exited(5, 0, 0, 10, 1),
        ];
        let text = render(
            &entries,
            &Options {
                cpus: Some(14),
                ..options()
            },
        );
        assert!(
            text.contains(
                "failed or killed with the CPUs 95% busy or more while they ran: 2 of 3\n"
            ),
            "{text}"
        );
        let unknown = render(&entries, &options());
        assert!(!unknown.contains("failed or killed with"), "{unknown}");
    }

    #[test]
    fn rows_are_split_by_weight_and_resources() {
        // During a switch-over, old branches run the same task with another
        // weight or without the resource; each setting gets its own row.
        let with = |job, weight, uses: &[(&str, u32)]| Record {
            weight,
            uses: uses.iter().map(|&(n, a)| (n.to_owned(), a)).collect(),
            ..exited(job, 0, 0, 10, 0)
        };
        let text = render(
            &[
                with(1, 8, &[("db", 1)]),
                with(2, 8, &[]),
                with(3, 8, &[("db", 1)]),
                with(4, 12, &[]),
            ],
            &options(),
        );
        let rows: Vec<Vec<&str>> = text
            .lines()
            .filter(|l| l.starts_with("test "))
            .map(|l| l.split_whitespace().take(5).collect())
            .collect();
        // TASK WEIGHT USES CORES-MED CORES-P90 OVER ... CHECKS is the 7th
        // cell.
        assert_eq!(
            rows.iter().map(|r| r[..3].to_vec()).collect::<Vec<_>>(),
            [
                vec!["test", "8", "-"],
                vec!["test", "8", "db=1"],
                vec!["test", "12", "-"]
            ],
            "{text}"
        );
        let checks: Vec<&str> = text
            .lines()
            .filter(|l| l.starts_with("test "))
            .map(|l| l.split_whitespace().nth(6).unwrap())
            .collect();
        assert_eq!(checks, ["1", "2", "1"], "{text}");
    }

    #[test]
    fn overlap_compares_demand_with_what_ran() {
        // Three weight-4 checks asked at once with capacity 8: one waited.
        let checks = history::checks(vec![
            exited(1, 0, 0, 1_000, 0),
            exited(2, 0, 0, 1_000, 0),
            exited(3, 0, 1_000, 1_000, 0),
        ]);
        let o = overlap(&checks, 8);
        assert_eq!(
            o.demand,
            Stacking {
                busy_ms: 1_000,
                over_ms: 1_000,
                peak: 12
            }
        );
        assert_eq!(
            o.in_use,
            Stacking {
                busy_ms: 2_000,
                over_ms: 0,
                peak: 8
            }
        );
    }

    #[test]
    fn what_is_in_use_is_what_each_started_with() {
        // Started with 2 of its 8 cores, beside a check of 6: 8 held, though
        // 14 were asked for.
        let checks = history::checks(vec![
            Record {
                weight: 8,
                granted: Some(2),
                ..exited(1, 0, 0, 1_000, 0)
            },
            Record {
                weight: 6,
                ..exited(2, 0, 0, 1_000, 0)
            },
        ]);
        let o = overlap(&checks, 8);
        assert_eq!((o.demand.peak, o.in_use.peak, o.in_use.over_ms), (14, 8, 0));
    }

    #[test]
    fn measure_only_reports_what_really_ran_at_once() {
        // Got in line apart, but started together.
        let checks = [
            Record {
                measure_only: true,
                ..exited(1, 0, 200, 80, 0)
            },
            Record {
                measure_only: true,
                ..exited(2, 100, 100, 80, 0)
            },
        ];
        let text = render(&checks, &options());
        assert!(
            text.contains("weight in use: above capacity 0% of the time checks ran, peak 8"),
            "{text}"
        );
        let o = overlap(&checks, 4);
        assert_eq!(o.in_use.over_ms, 80);
        assert_eq!(o.demand.peak, 4);
    }

    #[test]
    fn percentiles_use_nearest_rank() {
        let values = [5, 1, 4, 2, 3];
        assert_eq!(percentile(&values, 0.5), Some(3));
        assert_eq!(percentile(&values, 0.9), Some(5));
        assert_eq!(percentile::<u64>(&[], 0.5), None);
    }

    #[test]
    fn render_separates_measure_only_from_admission() {
        let baseline = Record {
            measure_only: true,
            load: Some(20.0),
            ..exited(1, 0, 0, 30_000, 1)
        };
        let admitted = Record {
            cpu_ms: Some(38_000),
            ..exited(2, 100_000, 5_000, 10_000, 0)
        };
        let text = render(
            &[baseline, admitted],
            &Options {
                unreadable: 2,
                cpus: Some(14),
                ..options()
            },
        );
        let measure = text
            .find("== measure-only (capacity 8): 1 check(s)")
            .unwrap();
        let admission = text.find("== admission (capacity 8): 1 check(s)").unwrap();
        assert!(measure < admission, "{text}");
        assert!(
            text.contains("skipped 2 line(s) that are not records of this version's format"),
            "{text}"
        );
        assert!(text.contains("median 20.0, p90 20.0 (14 CPUs)"), "{text}");
        assert!(text.contains("demand: above capacity 0%"), "{text}");
        let row = text
            .lines()
            .filter(|l| l.starts_with("test "))
            .nth(1)
            .unwrap();
        let cells: Vec<&str> = row.split_whitespace().collect();
        // TASK WEIGHT USES CORES-MED CORES-P90 OVER CHECKS PASSED FAILED
        // KILLED LEFT-LINE NOT-RUN RUN-MED RUN-P90 WAIT-MED WAIT-P90 WAIT-MAX
        assert_eq!(
            cells,
            [
                "test", "4", "-", "3.8", "3.8", "0", "1", "1", "0", "0", "0", "0", "10s", "10s",
                "5.0s", "5.0s", "5.0s"
            ]
        );
    }

    #[test]
    fn runs_that_use_more_cores_than_the_weight_are_flagged() {
        let run = |job, cpu_ms| Record {
            cpu_ms: Some(cpu_ms),
            ..exited(job, 0, 0, 10_000, 0)
        };
        let cells = |entries: &[Record]| -> Vec<String> {
            let text = render(entries, &options());
            let row = text.lines().find(|l| l.starts_with("test ")).unwrap();
            row.split_whitespace().map(String::from).collect()
        };
        // Weight 4; most runs keep about 4 cores busy, one in ten keeps 6.
        let mut entries: Vec<Record> = (1..=9).map(|job| run(job, 40_000)).collect();
        entries.push(run(10, 60_000));
        assert_eq!(cells(&entries)[3..5], ["4.0", "4.0"]);
        entries.push(run(11, 60_000));
        let flagged = cells(&entries);
        assert_eq!(flagged[3..5], ["4.0", "6.0!"]);
        let text = render(&entries, &options());
        assert!(
            text.contains(
                "!: at least a tenth of the runs kept more than 1.2 times their weight in cores busy"
            ),
            "{text}"
        );
        // Within a fifth of the weight: no flag.
        let close: Vec<Record> = (1..=10).map(|job| run(job, 46_000)).collect();
        assert_eq!(cells(&close)[4], "4.6");
        assert!(!render(&close, &options()).contains("!:"));
    }

    #[test]
    fn runs_that_use_more_cores_than_they_got_are_counted() {
        // Weight 4: one run got 4 cores and used 4, two got 2 while CPU was
        // busy outside the queue and used 4 all the same; one used 6 of 4.
        let run = |job, cpu_ms, granted| Record {
            cpu_ms: Some(cpu_ms),
            granted,
            ..exited(job, 0, 0, 10_000, 0)
        };
        let entries = [
            run(1, 40_000, None),
            run(2, 40_000, Some(2)),
            run(3, 40_000, Some(2)),
            run(4, 60_000, None),
        ];
        let text = render(&entries, &options());
        let row = text.lines().find(|l| l.starts_with("test ")).unwrap();
        assert_eq!(row.split_whitespace().nth(5), Some("3"), "{text}");
        assert!(
            text.contains("OVER: passed checks that kept more than 1.2 times the cores they got"),
            "{text}"
        );
        let fine = render(&entries[..1], &options());
        assert!(!fine.contains("OVER:"), "{fine}");
    }

    #[test]
    fn waits_of_checks_that_never_started_count() {
        let text = render(
            &[
                exited(1, 0, 0, 10, 0),
                record(2, Outcome::Interrupted, 0, 60_000),
            ],
            &options(),
        );
        let row = text.lines().find(|l| l.starts_with("test ")).unwrap();
        assert!(row.ends_with("1m00s"), "{row}");
    }

    #[test]
    fn filters_by_time_and_directory() {
        let other = Record {
            dir: "/src/other".to_owned(),
            ..exited(2, 9_000, 0, 10, 0)
        };
        let entries = [exited(1, 1_000, 0, 10, 0), other];
        let since = |since| Options {
            since: Some(since),
            ..options()
        };
        assert!(render(&entries, &since(5_000)).contains("1 check(s)"));
        assert!(render(&entries, &since(10_000)).contains("no checks in this period"));
        let until = Options {
            until: Some(5_000),
            ..options()
        };
        let text = render(&entries, &until);
        assert!(text.contains("1 check(s)"), "{text}");
        assert!(
            text.contains("only checks that got in line before "),
            "{text}"
        );
        assert!(render(&[], &options()).contains("no checks recorded yet"));
        let text = render(
            &entries,
            &Options {
                dir: Some("app-wt"),
                ..options()
            },
        );
        assert!(text.contains("directories containing `app-wt`"), "{text}");
        assert!(text.contains("1 check(s)"), "{text}");
        let tried = Record {
            args: vec!["--maxWorkers=4".to_owned()],
            ..exited(3, 9_000, 0, 10, 0)
        };
        let entries = [exited(1, 1_000, 0, 10, 0), tried];
        let args = |text| Options {
            args: Some(text),
            ..options()
        };
        let text = render(&entries, &args("maxWorkers"));
        assert!(
            text.contains("an argument containing `maxWorkers`"),
            "{text}"
        );
        assert!(text.contains("1 check(s)"), "{text}");
        let text = render(&entries, &args("--watch"));
        assert!(text.contains("no checks with such arguments"), "{text}");
    }

    #[test]
    fn a_point_in_time_is_a_period_ago_or_a_local_time() {
        assert_eq!(parse_time("90m"), Ok(Time::Ago(Duration::from_secs(5_400))));
        assert_eq!(
            parse_time("7d"),
            Ok(Time::Ago(Duration::from_secs(604_800)))
        );
        assert_eq!(
            parse_time("2w"),
            Ok(Time::Ago(Duration::from_secs(1_209_600)))
        );
        let at = |text| match parse_time(text) {
            Ok(Time::At(ms)) => format_time(ms),
            other => panic!("{text}: {other:?}"),
        };
        assert_eq!(at("2026-10-12T16:44"), "2026-10-12 16:44");
        assert_eq!(at("2026-10-12 16:44"), "2026-10-12 16:44");
        assert_eq!(at("2026-10-12"), "2026-10-12 00:00");
        for bad in [
            "",
            "7",
            "d",
            "7s",
            "-1d",
            "1.5h",
            "2026-13-01",
            "2026-02-30",
            "2026-10-12T24:00",
            "2026-10-12T16:60",
            "2026-10-12T16",
            "yesterday",
        ] {
            assert!(parse_time(bad).is_err(), "{bad}");
        }
        assert_eq!(Time::Ago(Duration::from_secs(60)).at(100_000), 40_000);
        assert_eq!(Time::At(7).at(100_000), 7);
    }
}
