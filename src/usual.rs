//! How long checks usually run, from the history log: what an agent is told
//! to expect of the jobs it waits behind, and of its own.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use serde::Serialize;

use crate::history::{self, CheckResult, Record};
use crate::queue::Job;

/// Fewer passed runs than this say too little to be called usual.
const LEAST_RUNS: usize = 3;

/// A task as it was run: its workload (its repository, whose worktrees run
/// the same tasks; see [`crate::config::workload`]), name, weight (as it
/// counts on the machine), `min_weight` (if fewer than its weight),
/// resources and extra arguments. A task of another repository is another
/// workload, though it may share the name, and a run of one file of a
/// suite says little about the whole suite.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Setting {
    workload: String,
    task: String,
    weight: u32,
    min_weight: Option<u32>,
    uses: BTreeMap<String, u32>,
    args: Vec<String>,
}

impl Setting {
    fn of(check: &Record) -> Setting {
        Setting {
            workload: check.workload.clone(),
            task: check.task.clone(),
            weight: check.weight,
            min_weight: check.min_weight,
            uses: check.uses.clone(),
            args: check.args.clone(),
        }
    }
}

/// How long the passed runs of a setting took.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RunTime {
    pub median_ms: u64,
    pub runs: usize,
    /// When the latest of them ended.
    pub latest_at_ms: u64,
}

/// Run times of passed checks, by setting: each setting's, sorted, and when
/// its latest run ended.
#[derive(Debug, Default)]
pub struct Usual(HashMap<Setting, (Vec<u64>, u64)>);

impl Usual {
    pub fn load(state_dir: &Path) -> Usual {
        Usual::of(&history::checks(history::read_recent(state_dir)))
    }

    pub fn of(checks: &[Record]) -> Usual {
        let mut runs: HashMap<Setting, (Vec<u64>, u64)> = HashMap::new();
        for check in checks {
            let (CheckResult::Passed, Some(run_ms)) = (check.result(), check.run_ms) else {
                continue;
            };
            let (times, latest) = runs.entry(Setting::of(check)).or_default();
            times.push(run_ms);
            *latest = (*latest).max(check.ended_at());
        }
        for (times, _) in runs.values_mut() {
            times.sort_unstable();
        }
        Usual(runs)
    }

    /// The usual run time of `job`, if it passed often enough.
    pub fn run_time(&self, job: &Job) -> Option<RunTime> {
        let (times, latest_at) = self
            .0
            .get(&Setting::of(&Record::of(job)))
            .filter(|(times, _)| times.len() >= LEAST_RUNS)?;
        Some(RunTime {
            median_ms: times[times.len() / 2],
            runs: times.len(),
            latest_at_ms: *latest_at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn passed(job: i64, task: &str, weight: u32, run_ms: u64) -> Record {
        Record {
            job,
            task: task.to_owned(),
            weight,
            workload: "/repo".to_owned(),
            queued_at: 1_000 * job as u64,
            run_ms: Some(run_ms),
            ok: Some(true),
            ..Record::default()
        }
    }

    #[test]
    fn the_usual_run_time_is_the_median_of_passed_runs_of_one_setting() {
        // A checkout that is not there is a workload of its own, by its path.
        let job = |weight, args: &[&str]| Job {
            checkout: "/repo".into(),
            task: "test".to_owned(),
            weight,
            min_weight: weight,
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            ..Job::default()
        };
        let mut checks: Vec<Record> = [9_000, 1_000, 3_000, 5_000]
            .iter()
            .enumerate()
            .map(|(i, &ms)| passed(i as i64, "test", 4, ms))
            .collect();
        // A failed run, runs of another weight, of one file and of another
        // checkout, do not count.
        checks.push(Record {
            ok: Some(false),
            exit_code: Some(1),
            ..passed(10, "test", 4, 60_000)
        });
        checks.extend((20..25).map(|job| passed(job, "test", 2, 100)));
        checks.extend((30..35).map(|job| Record {
            args: vec!["a.test.ts".to_owned()],
            ..passed(job, "test", 4, 10)
        }));
        checks.extend((40..45).map(|job| Record {
            workload: "/other".to_owned(),
            ..passed(job, "test", 4, 77)
        }));
        let usual = Usual::of(&checks);
        let full = usual.run_time(&job(4, &[])).unwrap();
        assert_eq!((full.median_ms, full.runs), (5_000, 4));
        // The first got in line at 0 and ran 9 s: it ended last.
        assert_eq!(full.latest_at_ms, 9_000);
        let median = |job: &Job| usual.run_time(job).map(|run| run.median_ms);
        assert_eq!(median(&job(2, &[])), Some(100));
        assert_eq!(median(&job(4, &["a.test.ts"])), Some(10));
        // Too few runs, or none.
        assert_eq!(Usual::of(&checks[..2]).run_time(&job(4, &[])), None);
        let lint = Job {
            task: "lint".to_owned(),
            ..job(1, &[])
        };
        assert_eq!(median(&lint), None);
    }
}
