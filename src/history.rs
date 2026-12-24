//! `history.jsonl` in the state directory: one record for each run that got
//! in line, written when it ended, for `report`, `tune` and the usual run
//! times.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::queue::{Job, PARK_TTL};
use crate::time::parse_time;

/// Enough of the log's end for the usual run times and the latest checks.
const RECENT_BYTES: u64 = 4 << 20;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    #[default]
    Exited,
    /// `--max-wait` elapsed; the place in line is kept for a re-run.
    GaveUp,
    /// Left the line, or was stopped just before its task started.
    Interrupted,
    SpawnFailed,
    /// loadmaster itself failed.
    Error,
    /// Its loadmaster was killed; written by the process that reclaimed it.
    Lost,
    /// Written by `loadmaster cancel`, besides the record of the run itself.
    Canceled,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limit {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub per_checkout: Option<u32>,
}

/// Times are Unix milliseconds; paths that are not UTF-8 have their bytes
/// replaced.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub job: i64,
    pub task: String,
    pub weight: u32,
    pub capacity: u32,
    pub measure_only: bool,
    pub dir: String,
    pub checkout: String,
    /// See [`crate::config::workload`].
    pub workload: String,
    pub args: Vec<String>,
    pub outcome: Outcome,
    pub queued_at: u64,
    pub wait_ms: u64,
    pub run_ms: Option<u64>,
    /// Of the task and the descendants it waited for.
    pub cpu_ms: Option<u64>,
    /// The 1-minute load average as the task ended.
    pub load: Option<f64>,
    /// The machine's busy CPUs while the task ran, on average.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_busy: Option<f64>,
    pub signal: Option<i32>,
    pub exit_code: Option<i32>,
    /// Of a lost run: whether its task had started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started: Option<bool>,
    /// Of a task that exited by itself: whether that means it passed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// The task was asked to stop before it exited.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
    /// The cores it started with, if fewer than its weight.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub granted: Option<u32>,
    /// Its `min_weight`, if fewer than its weight.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_weight: Option<u32>,
    /// It has a `min_weight`, which may be as high as its weight.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sizes_itself: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub uses: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub limits: BTreeMap<String, Limit>,
}

/// Which checks to look at.
#[derive(Default, clap::Args)]
pub struct Period {
    /// Only checks that got in line from this time on: a period ago (12h,
    /// 7d, 2w) or a local time (2026-10-12T16:44, 2026-10-12)
    #[arg(long, value_name = "TIME", value_parser = parse_time)]
    pub since: Option<u64>,

    /// Only checks that got in line before this time, given like --since
    #[arg(long, value_name = "TIME", value_parser = parse_time)]
    pub until: Option<u64>,
}

impl Period {
    pub fn has(&self, check: &Record) -> bool {
        self.since.is_none_or(|since| since <= check.queued_at)
            && self.until.is_none_or(|until| check.queued_at < until)
    }
}

/// How a check ended, for whoever asked for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckResult {
    Passed,
    Failed,
    /// Ended by a signal, stopped as asked, or lost its loadmaster while it
    /// ran: usually a timeout.
    Killed,
    LeftLine,
    NotRun,
    Canceled,
}

impl Record {
    /// Of a run of `job`, as far as the queue knows it.
    pub fn of(job: &Job) -> Record {
        Record {
            job: job.id,
            task: job.task.clone(),
            weight: job.weight,
            capacity: job.capacity,
            measure_only: job.measure_only,
            dir: job.dir.to_string_lossy().into_owned(),
            checkout: job.checkout.to_string_lossy().into_owned(),
            workload: crate::config::workload(&job.checkout),
            args: job.args.clone(),
            queued_at: job.enqueued_at,
            granted: job.granted.filter(|&granted| granted < job.weight),
            min_weight: Some(job.min_weight).filter(|&least| least < job.weight),
            uses: job
                .uses
                .iter()
                .map(|u| (u.name.clone(), u.amount))
                .collect(),
            limits: job
                .uses
                .iter()
                .map(|u| {
                    let limit = Limit {
                        capacity: u.capacity,
                        per_checkout: u.per_checkout,
                    };
                    (u.name.clone(), limit)
                })
                .collect(),
            ..Record::default()
        }
    }

    pub fn result(&self) -> CheckResult {
        match self.outcome {
            Outcome::Exited if self.signal.is_some() => CheckResult::Killed,
            Outcome::Exited if self.ok == Some(true) => CheckResult::Passed,
            Outcome::Exited if self.stopped => CheckResult::Killed,
            Outcome::Exited => CheckResult::Failed,
            Outcome::Lost if self.started == Some(true) => CheckResult::Killed,
            Outcome::Lost | Outcome::Interrupted | Outcome::GaveUp => CheckResult::LeftLine,
            Outcome::SpawnFailed | Outcome::Error => CheckResult::NotRun,
            Outcome::Canceled => CheckResult::Canceled,
        }
    }

    pub fn ended_at(&self) -> u64 {
        self.queued_at + self.wait_ms + self.run_ms.unwrap_or(0)
    }

    /// The cores its slot held while it ran.
    pub fn cores(&self) -> u32 {
        self.granted.unwrap_or(self.weight)
    }

    /// The cores it kept busy, on average.
    pub fn cores_busy(&self) -> Option<f64> {
        let run = self.run_ms.filter(|&run| run > 0)?;
        Some(self.cpu_ms? as f64 / run as f64)
    }

    /// Whether it took up the place in line that `earlier` gave up.
    fn resumes(&self, earlier: &Record) -> bool {
        // Parking and getting in line again can both wait for the database.
        const SLACK: u64 = 120_000;
        (&self.dir, &self.task, &self.args) == (&earlier.dir, &earlier.task, &earlier.args)
            && self.queued_at <= earlier.ended_at() + PARK_TTL + SLACK
    }
}

/// The checks asked for, one record each: the runs that resumed a place in
/// line are joined to the one that first got it, and the canceled ones marked.
pub fn checks(records: Vec<Record>) -> Vec<Record> {
    let mut canceled: HashSet<(i64, u64)> = HashSet::new();
    let mut gave_up: HashMap<i64, Record> = HashMap::new();
    let mut checks = Vec::new();
    for mut run in records {
        if run.outcome == Outcome::Canceled {
            canceled.insert((run.job, run.queued_at));
            continue;
        }
        if let Some(earlier) = gave_up.remove(&run.job) {
            if run.resumes(&earlier) {
                run.wait_ms = (run.queued_at + run.wait_ms).saturating_sub(earlier.queued_at);
                run.queued_at = earlier.queued_at;
            } else {
                checks.push(earlier);
            }
        }
        if run.outcome == Outcome::GaveUp {
            gave_up.insert(run.job, run);
        } else {
            checks.push(run);
        }
    }
    let mut abandoned: Vec<Record> = gave_up.into_values().collect();
    abandoned.sort_by_key(|check| check.queued_at);
    checks.extend(abandoned);
    for check in &mut checks {
        if canceled.contains(&(check.job, check.queued_at)) {
            check.outcome = Outcome::Canceled;
        }
    }
    checks
}

pub fn path(state_dir: &Path) -> PathBuf {
    state_dir.join("history.jsonl")
}

pub fn append(state_dir: &Path, record: &Record) -> io::Result<()> {
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    // One write to a file opened for appending: concurrent lines stay whole.
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path(state_dir))?
        .write_all(line.as_bytes())
}

/// Every record, in the order written, and the number of lines that are none.
pub fn read(state_dir: &Path) -> Result<(Vec<Record>, usize)> {
    let path = path(state_dir);
    match std::fs::read(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok((Vec::new(), 0)),
        read => {
            Ok(parse(&read.with_context(|| {
                format!("cannot read {}", path.display())
            })?))
        }
    }
}

/// The latest records, at a cost that does not grow with the log; none if it
/// cannot be read, since what they say only helps.
pub fn read_recent(state_dir: &Path) -> Vec<Record> {
    read_last(&path(state_dir), RECENT_BYTES).unwrap_or_default()
}

fn read_last(path: &Path, max_bytes: u64) -> io::Result<Vec<Record>> {
    let mut file = File::open(path)?;
    let from = file.metadata()?.len().saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(parse(&bytes).0)
}

fn parse(bytes: &[u8]) -> (Vec<Record>, usize) {
    let mut records = Vec::new();
    let mut unreadable = 0;
    for line in bytes.split(|&b| b == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice(line) {
            Ok(record) => records.push(record),
            Err(_) => unreadable += 1,
        }
    }
    (records, unreadable)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(job: i64, outcome: Outcome, queued_at: u64, wait_ms: u64) -> Record {
        Record {
            job,
            task: "test".to_owned(),
            dir: "/repo".to_owned(),
            outcome,
            queued_at,
            wait_ms,
            ..Record::default()
        }
    }

    fn passed(job: i64, queued_at: u64) -> Record {
        Record {
            run_ms: Some(10),
            ok: Some(true),
            ..record(job, Outcome::Exited, queued_at, 0)
        }
    }

    #[test]
    fn records_read_back_and_other_lines_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        let full = Record {
            weight: 4,
            capacity: 8,
            measure_only: true,
            checkout: "/repo".to_owned(),
            workload: "/repo/.git".to_owned(),
            args: vec!["a".to_owned()],
            cpu_ms: Some(600),
            load: Some(2.5),
            machine_busy: Some(3.5),
            exit_code: Some(1),
            stopped: true,
            granted: Some(2),
            min_weight: Some(1),
            sizes_itself: true,
            uses: BTreeMap::from([("db".to_owned(), 1)]),
            limits: BTreeMap::from([(
                "db".to_owned(),
                Limit {
                    capacity: Some(2),
                    per_checkout: None,
                },
            )]),
            ..passed(7, 1_000)
        };
        let lost = Record {
            started: Some(false),
            ..record(8, Outcome::Lost, 1_000, 20)
        };
        for record in [&full, &lost] {
            append(dir.path(), record).unwrap();
        }
        let mut log = OpenOptions::new()
            .append(true)
            .open(path(dir.path()))
            .unwrap();
        log.write_all(b"\n{\"job\":9,\"ta\n{}\n").unwrap();
        assert_eq!(read(dir.path()).unwrap(), (vec![full, lost], 2));
    }

    #[test]
    fn the_latest_records_are_read_from_the_end_of_the_log() {
        let dir = tempfile::tempdir().unwrap();
        for job in 1..=3 {
            append(dir.path(), &passed(job, 1_000)).unwrap();
        }
        let path = path(dir.path());
        let line = std::fs::metadata(&path).unwrap().len() / 3;
        let jobs = |max| -> Vec<i64> {
            let records = read_last(&path, max).unwrap();
            records.iter().map(|r| r.job).collect()
        };
        assert_eq!(jobs(line * 3 / 2), [3]);
        assert_eq!(jobs(u64::MAX), [1, 2, 3]);
    }

    #[test]
    fn runs_that_resume_a_place_are_one_check() {
        let started = record(3, Outcome::Lost, 5_000, 90_000);
        let checks = checks(vec![
            record(1, Outcome::GaveUp, 0, 60_000),
            passed(2, 1_200),
            record(1, Outcome::GaveUp, 100_000, 60_000),
            Record {
                wait_ms: 300,
                ..passed(1, 200_000)
            },
            record(3, Outcome::GaveUp, 5_000, 60_000),
            // The queue's record, which has the time the place was first got.
            started.clone(),
            record(4, Outcome::GaveUp, 9_000, 60_000),
        ]);
        let told: Vec<_> = checks
            .iter()
            .map(|c| (c.job, c.queued_at, c.wait_ms, c.outcome))
            .collect();
        use Outcome::*;
        assert_eq!(
            told,
            [
                (2, 1_200, 0, Exited),
                (1, 0, 200_300, Exited),
                (3, 5_000, 90_000, Lost),
                (4, 9_000, 60_000, GaveUp),
            ]
        );
    }

    #[test]
    fn only_the_same_command_resumes_a_place_and_only_while_it_is_kept() {
        let gave_up = record(1, Outcome::GaveUp, 0, 1_000);
        let same = passed(1, 2_000);
        let others = [
            Record {
                dir: "/other".to_owned(),
                ..same.clone()
            },
            Record {
                args: vec!["b".to_owned()],
                ..same.clone()
            },
            Record {
                task: "lint".to_owned(),
                ..same.clone()
            },
            // Job 1 of a queue made anew.
            passed(1, 86_400_000),
        ];
        assert_eq!(checks(vec![gave_up.clone(), same]).len(), 1);
        for other in others {
            assert_eq!(checks(vec![gave_up.clone(), other]).len(), 2);
        }
    }

    #[test]
    fn canceled_checks_are_marked_by_the_record_of_the_cancel() {
        let cancel = |job, queued_at| record(job, Outcome::Canceled, queued_at, 0);
        let results: Vec<(i64, CheckResult)> = checks(vec![
            cancel(1, 1_000),
            record(1, Outcome::Interrupted, 1_000, 500),
            passed(2, 2_000),
            cancel(2, 2_000),
            record(3, Outcome::GaveUp, 3_000, 60_000),
            cancel(3, 3_000),
            // Job 1 of a queue made anew.
            passed(1, 10_000_000),
        ])
        .iter()
        .map(|c| (c.job, c.result()))
        .collect();
        use CheckResult::*;
        assert_eq!(
            results,
            [(1, Canceled), (2, Canceled), (1, Passed), (3, Canceled)]
        );
    }

    #[test]
    fn a_result_is_what_the_caller_would_call_it() {
        let exited = |ok, stopped, signal| Record {
            ok,
            stopped,
            signal,
            ..record(1, Outcome::Exited, 0, 0)
        };
        let lost = |started| Record {
            started: Some(started),
            ..record(1, Outcome::Lost, 0, 0)
        };
        let of = |outcome| record(1, outcome, 0, 0);
        use CheckResult::*;
        for (record, result) in [
            (exited(Some(true), false, None), Passed),
            (exited(Some(true), true, None), Passed),
            (exited(Some(false), false, None), Failed),
            (exited(Some(false), true, None), Killed),
            (exited(None, false, Some(15)), Killed),
            (lost(true), Killed),
            (lost(false), LeftLine),
            (of(Outcome::Interrupted), LeftLine),
            (of(Outcome::GaveUp), LeftLine),
            (of(Outcome::SpawnFailed), NotRun),
            (of(Outcome::Error), NotRun),
        ] {
            assert_eq!(record.result(), result, "{record:?}");
        }
    }
}
