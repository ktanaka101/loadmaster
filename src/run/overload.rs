//! A check slowed down enough runs into a timeout. So a run that failed while
//! the CPUs were saturated is told that the load may be why, and the next run of
//! that task here waits, before it gets in line, until the CPU outside the queue
//! leaves it its cores: it would start into the same load.

use std::thread;
use std::time::Duration;

use anyhow::Result;

use super::{EXIT_GAVE_UP, Line, Run};
use crate::cpu;
use crate::history::{self, Record};
use crate::queue::JobState;
use crate::time::{self, format_duration};
use crate::words::{say, tell};

/// The share of the CPUs that is busy on a saturated machine.
pub const SATURATED: f64 = 0.95;

/// A failure faster than this is no timeout.
const LEAST_RUN: u64 = 3_000;
/// How long ago the last run may have failed for the next to wait.
const RECENT: u64 = 30 * 60_000;
/// The work outside the queue may never end.
const LONGEST: Duration = Duration::from_secs(600);

/// The share of the CPUs that were busy, if `run` failed and that may be why.
fn overloaded(run: &Record) -> Option<f64> {
    let share = run.machine_busy? / f64::from(cpu::cores()?);
    let failed = run.signal.is_some() || run.ok == Some(false);
    (failed && !run.stopped && run.run_ms? >= LEAST_RUN && share >= SATURATED).then_some(share)
}

impl Run<'_> {
    pub(super) fn say_overload(&self, record: &Record) {
        let Some(share) = overloaded(record) else {
            return;
        };
        say!(
            "note: the machine's CPUs were {:.0}% busy while `{}` ran, inside and \
             outside the queue: a check slowed that much can run into a timeout, so a failure may \
             come from the load rather than the code",
            100.0 * share,
            self.task.name
        );
        if self.adapts() {
            say!(
                "next: run `{}` again from {}: it waits for the CPU outside the queue \
                 to leave `{}` its {} cores (at most {}), then gets in line",
                self.again,
                self.job.dir.display(),
                self.task.name,
                self.job.weight,
                format_duration(LONGEST)
            );
        }
    }

    fn adapts(&self) -> bool {
        self.job.adapt_cpu && !self.job.measure_only
    }

    /// Returns the exit code to end with, if it is not to get in line.
    pub(super) fn wait_out_overload(&self) -> Result<Option<i32>> {
        if !self.adapts() {
            return Ok(None);
        }
        let Some(share) = self.last_overloaded() else {
            return Ok(None);
        };
        // A place that is kept could expire meanwhile.
        let keeps_a_place = self.queue.snapshot()?.jobs.iter().any(|job| {
            job.state == JobState::Parked
                && (&job.task, &job.checkout) == (&self.job.task, &self.job.checkout)
        });
        if keeps_a_place {
            return Ok(None);
        }
        let mut line = Line::default();
        loop {
            // First, since the queue may be locked for long.
            if let Some(&signal) = self.signals.take().first() {
                return Ok(Some(128 + signal));
            }
            let jobs = self.queue.snapshot()?.jobs;
            let Some(outside) = self.queue.outside(&jobs)? else {
                return Ok(None);
            };
            if outside.cpu_limit(self.job.capacity) >= self.job.weight {
                return Ok(None);
            }
            if self.out_of_time() {
                say!(
                    "`{}` gave up after {}, not yet in line: it waited for the CPU \
                     outside the queue (exit {EXIT_GAVE_UP}); no place in line was kept",
                    self.task.name,
                    format_duration(self.since.elapsed())
                );
                say!(
                    "next: run `{}` again from {}: it waits for the CPU outside the \
                     queue again, then gets in line",
                    self.again,
                    self.job.dir.display()
                );
                return Ok(Some(EXIT_GAVE_UP));
            }
            // After `--max-wait`, which may be just as long.
            if self.since.elapsed() >= LONGEST {
                return Ok(None);
            }
            if line.is_due() {
                tell!(
                    "`{}` waits for the CPU outside the queue before getting in line: \
                     its last run here failed while the CPUs were {:.0}% busy, and {:.1} of {} \
                     cores are busy outside the queue now; it gets in line once its {} cores are \
                     free, or after {}",
                    self.task.name,
                    100.0 * share,
                    outside.busy,
                    outside.cores,
                    self.job.weight,
                    format_duration(LONGEST)
                );
            }
            thread::sleep(Duration::from_secs(1));
        }
    }

    fn last_overloaded(&self) -> Option<f64> {
        let checkout = self.job.checkout.to_string_lossy();
        let records = history::read_recent(self.state_dir);
        let last = records
            .iter()
            .rfind(|run| run.task == self.job.task && run.checkout == checkout)?;
        overloaded(last).filter(|_| time::now().saturating_sub(last.ended_at()) <= RECENT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_failure_that_took_a_while_on_a_saturated_machine_counts() {
        let cores = f64::from(cpu::cores().unwrap());
        let failed = || Record {
            ok: Some(false),
            run_ms: Some(3_000),
            machine_busy: Some(0.95 * cores),
            ..Record::default()
        };
        let killed = Record {
            ok: None,
            signal: Some(libc::SIGKILL),
            ..failed()
        };
        assert!(overloaded(&failed()).is_some() && overloaded(&killed).is_some());
        for other in [
            Record {
                ok: Some(true),
                ..failed()
            },
            Record {
                stopped: true,
                ..failed()
            },
            Record {
                run_ms: Some(2_999),
                ..failed()
            },
            Record {
                machine_busy: Some(0.94 * cores),
                ..failed()
            },
        ] {
            assert_eq!(overloaded(&other), None, "{other:?}");
        }
    }
}
