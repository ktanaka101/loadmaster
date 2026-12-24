//! How long checks usually run, from the latest ones in the history log.

use std::path::Path;

use serde::Serialize;

use crate::history::{self, CheckResult, Record};
use crate::queue::Job;

/// Fewer say too little to be called usual.
const LEAST_RUNS: usize = 3;

/// The latest checks.
#[derive(Default)]
pub struct Usual(pub Vec<Record>);

/// Of the runs that passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RunTime {
    pub median_ms: u64,
    pub runs: usize,
    pub latest_at_ms: u64,
}

impl Usual {
    pub fn load(state_dir: &Path) -> Usual {
        Usual(history::checks(history::read_recent(state_dir)))
    }

    /// Of checks like `job`: in any worktree of its repository, but with the same
    /// setting and arguments, since one file says little about a whole suite.
    pub fn run_time(&self, job: &Job) -> Option<RunTime> {
        let job = Record::of(job);
        let is_alike = |check: &&Record| {
            (&check.task, &check.args, &check.uses) == (&job.task, &job.args, &job.uses)
                && (check.weight, check.min_weight) == (job.weight, job.min_weight)
                && check.workload == job.workload
        };
        let passed = self
            .0
            .iter()
            .filter(|check| check.result() == CheckResult::Passed);
        let alike: Vec<&Record> = passed.filter(is_alike).collect();
        let mut times: Vec<u64> = alike.iter().filter_map(|check| check.run_ms).collect();
        times.sort_unstable();
        (times.len() >= LEAST_RUNS).then_some(RunTime {
            median_ms: *times.get(times.len() / 2)?,
            runs: times.len(),
            latest_at_ms: alike.iter().map(|check| check.ended_at()).max()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_usual_run_time_is_the_median_of_passed_runs_of_one_setting() {
        // A checkout that is not there is a workload of its own, by its path.
        let job = |weight, args: &[&str]| Job {
            checkout: "/repo".into(),
            task: "test".to_owned(),
            weight,
            min_weight: weight,
            args: args.iter().map(|&arg| arg.to_owned()).collect(),
            ..Job::default()
        };
        let passed = |queued_at, run_ms| Record {
            queued_at,
            run_ms: Some(run_ms),
            ok: Some(true),
            ..Record::of(&job(4, &[]))
        };
        // The first got in line first and ended last.
        let mut checks = vec![
            passed(0, 9_000),
            passed(1_000, 1_000),
            passed(2_000, 3_000),
            passed(3_000, 5_000),
        ];
        let others = [
            Record {
                ok: Some(false),
                ..passed(0, 1)
            },
            Record {
                workload: "/other".to_owned(),
                ..passed(0, 1)
            },
            Record {
                task: "lint".to_owned(),
                ..passed(0, 1)
            },
            Record {
                weight: 2,
                ..passed(0, 2)
            },
            Record {
                args: vec!["a.test.ts".to_owned()],
                ..passed(0, 3)
            },
        ];
        for other in &others {
            checks.extend(vec![other.clone(); 5]);
        }
        let usual = Usual(checks);
        let expected = RunTime {
            median_ms: 5_000,
            runs: 4,
            latest_at_ms: 9_000,
        };
        assert_eq!(usual.run_time(&job(4, &[])), Some(expected));
        let median = |job: &Job| usual.run_time(job).map(|run| run.median_ms);
        assert_eq!(median(&job(2, &[])), Some(2));
        assert_eq!(median(&job(4, &["a.test.ts"])), Some(3));
        assert_eq!(median(&job(3, &[])), None);
        assert_eq!(Usual(usual.0[..2].to_vec()).run_time(&job(4, &[])), None);
    }
}
