//! The CPU busy outside the queue, measured in turn by the processes that
//! wait in it.

use std::time::Duration;

use rusqlite::{OptionalExtension, params};

use super::wait::CpuOutside;
use super::{Job, JobState, Queue, cores_in_use, load_jobs};
use crate::error::Result;
use crate::process;
use crate::time;

/// How long a measurement stands.
const FRESH: u64 = 3_000;
const SAMPLE: Duration = Duration::from_millis(250);
/// One this recent is averaged with the next, so that a moment's burst does
/// not decide what a job starts with.
const RECENT: u64 = 10_000;

/// All the machine's busy cores but those that running jobs were granted: a
/// job that uses more than it was granted counts as outside.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Outside {
    pub busy: f64,
    pub cores: u32,
}

impl Outside {
    /// The most cores a job may start with: `capacity`, less what is busy
    /// beyond the cores that `capacity` leaves free, and at least one, so that
    /// the first in line always starts in the end.
    pub fn cpu_limit(&self, capacity: u32) -> u32 {
        let spare = f64::from(self.cores.saturating_sub(capacity));
        let taken = (self.busy - spare).max(0.0);
        ((f64::from(capacity) - taken).round().max(1.0) as u32).min(capacity)
    }

    pub(super) fn rounded(&self) -> CpuOutside {
        CpuOutside {
            busy: self.busy.round() as u64,
            cores: self.cores,
        }
    }
}

impl Queue {
    /// [`Queue::outside`], if a job that has not started adapts to it.
    pub fn outside_for(&self, jobs: &[Job]) -> Result<Option<Outside>> {
        let adapts = |job: &Job| job.state != JobState::Running && job.adapt_cpu;
        if jobs.iter().any(adapts) {
            self.outside(jobs)
        } else {
            Ok(None)
        }
    }

    /// `None` if the OS does not report CPU time.
    pub fn outside(&self, jobs: &[Job]) -> Result<Option<Outside>> {
        let last = self.last_measured()?;
        if let Some((at, outside)) = last
            && younger_than(FRESH, at)
        {
            return Ok(outside);
        }
        let (Some(cores), Some(from)) = (process::online_cpus(), process::cpu_ticks()) else {
            return Ok(None);
        };
        std::thread::sleep(SAMPLE);
        let Some(to) = process::cpu_ticks() else {
            return Ok(None);
        };
        // A job that ended meanwhile counts as the queue's.
        let granted = cores_in_use(jobs).max(cores_in_use(&load_jobs(&self.conn)?));
        let busy = to.busy_since(from).map(|share| {
            let cores = f64::from(cores);
            (share * cores - granted as f64).clamp(0.0, cores)
        });
        let recent = last
            .filter(|&(at, _)| younger_than(RECENT, at))
            .and_then(|(_, outside)| Some(outside?.busy));
        let busy = smoothed(busy, recent);
        let tx = self.begin()?;
        // Unless another process stored a later one meanwhile.
        tx.execute(
            "INSERT INTO cpu (id, at, cores, outside) VALUES (1, ?1, ?2, ?3)
             ON CONFLICT (id) DO UPDATE SET at = ?1, cores = ?2, outside = ?3
             WHERE cpu.at < ?1",
            params![time::now(), cores, busy],
        )?;
        tx.commit()?;
        Ok(busy.map(|busy| Outside { busy, cores }))
    }

    fn last_measured(&self) -> Result<Option<(u64, Option<Outside>)>> {
        Ok(self
            .conn
            .query_row("SELECT at, cores, outside FROM cpu WHERE id = 1", [], |r| {
                let (cores, busy): (u32, Option<f64>) = (r.get(1)?, r.get(2)?);
                Ok((r.get(0)?, busy.map(|busy| Outside { busy, cores })))
            })
            .optional()?)
    }
}

/// False for a time to come: the clock went back.
fn younger_than(age: u64, at: u64) -> bool {
    time::now().checked_sub(at).is_some_and(|is| is < age)
}

fn smoothed(now: Option<f64>, recent: Option<f64>) -> Option<f64> {
    match (now, recent) {
        (Some(now), Some(recent)) => Some((now + recent) / 2.0),
        (now, recent) => now.or(recent),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::fixture;
    use super::*;

    #[test]
    fn a_job_may_start_with_what_is_free_within_the_capacity() {
        let limit = |busy, capacity| Outside { busy, cores: 14 }.cpu_limit(capacity);
        assert_eq!(limit(0.0, 12), 12);
        assert_eq!(limit(2.4, 12), 12, "within the 2 cores it leaves free");
        assert_eq!(limit(2.6, 12), 11);
        assert_eq!(limit(14.0, 12), 1, "never below one core");
        assert_eq!(limit(3.0, 20), 17, "a capacity above the cores is meant");
        assert_eq!(limit(f64::NAN, 12), 12);
    }

    #[test]
    fn a_measurement_stands_for_a_while_and_a_later_one_stays() {
        let queue = &fixture().queue;
        let stored = |at: u64| {
            queue
                .conn
                .execute(
                    "INSERT INTO cpu (id, at, cores, outside) VALUES (1, ?1, 14, 3.0)
                     ON CONFLICT (id) DO UPDATE SET at = ?1",
                    [at],
                )
                .unwrap();
            let from = std::time::Instant::now();
            let outside = queue.outside(&[]).unwrap().unwrap();
            (outside.busy, from.elapsed() >= SAMPLE)
        };
        assert_eq!(stored(time::now() - 1_000), (3.0, false));
        assert!(stored(time::now() - 5_000).1);
        let to_come = time::now() + 60_000;
        assert!(stored(to_come).1);
        assert_eq!(queue.last_measured().unwrap().unwrap().0, to_come);
    }

    #[test]
    fn a_measurement_is_averaged_with_a_recent_one() {
        assert_eq!(smoothed(Some(8.0), Some(2.0)), Some(5.0));
        assert_eq!(smoothed(None, Some(2.0)), Some(2.0));
        assert_eq!(smoothed(Some(8.0), None), Some(8.0));
    }
}
