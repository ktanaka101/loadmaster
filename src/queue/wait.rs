//! Why a job waits: as data for `status --json`, and in words.

use std::collections::BTreeSet;
use std::fmt;

use serde::Serialize;

use super::{Job, JobId};
use crate::words::{join_and, join_few, who};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wait {
    /// Jobs ahead in line that have not started.
    pub ahead: usize,
    /// Never empty.
    pub short: Vec<Shortage>,
}

/// Something a waiting job is short of: `used` of `limit` is, or could be,
/// taken.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Shortage {
    pub need: Need,
    /// `None` for cores.
    pub resource: Option<String>,
    pub amount: u64,
    pub used: u64,
    pub limit: u64,
    /// The job ahead whose limit this is, if smaller than the job's own.
    pub limit_set_by: Option<JobRef>,
    #[serde(flatten)]
    pub cause: Cause,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Need {
    Cores,
    Resource,
    CheckoutResource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Cause {
    InUse {
        held_by: Vec<JobRef>,
        /// What lowered the limit, if CPU outside the queue did.
        cpu_outside: Option<CpuOutside>,
    },
    BesideStart {
        start: JobRef,
        /// Jobs that could use that much beside `start`; `None` if `used` is
        /// only a bound.
        beside: Option<Vec<JobRef>>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CpuOutside {
    pub busy: u64,
    pub cores: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct JobRef {
    pub id: JobId,
    #[serde(skip)]
    pub task: String,
}

impl From<&Job> for JobRef {
    fn from(job: &Job) -> JobRef {
        JobRef {
            id: job.id,
            task: job.task.clone(),
        }
    }
}

impl Wait {
    /// Every job its reasons name.
    pub fn jobs(&self) -> BTreeSet<JobId> {
        self.short
            .iter()
            .flat_map(|short| {
                let named = match &short.cause {
                    Cause::InUse { held_by, .. } => held_by.iter().collect(),
                    Cause::BesideStart { start, beside } => {
                        let mut named = vec![start];
                        named.extend(beside.iter().flatten());
                        named
                    }
                };
                named.into_iter().chain(&short.limit_set_by)
            })
            .map(|job| job.id)
            .collect()
    }

    /// The jobs that hold what it waits for.
    pub fn holders(&self) -> BTreeSet<JobId> {
        self.short
            .iter()
            .filter_map(|short| match &short.cause {
                Cause::InUse { held_by, .. } => Some(held_by),
                Cause::BesideStart { .. } => None,
            })
            .flatten()
            .map(|job| job.id)
            .collect()
    }
}

/// "4 cores (8 of 8 in use by #41 `e2e`) and `db` (...)".
impl fmt::Display for Wait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&join_and(self.short.iter().map(Shortage::to_string)))
    }
}

impl fmt::Display for Shortage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.resource, self.amount) {
            (None, 1) => write!(f, "1 core")?,
            (None, n) => write!(f, "{n} cores")?,
            (Some(name), 1) => write!(f, "`{name}`")?,
            (Some(name), n) => write!(f, "{n} of `{name}`")?,
        }
        if self.need == Need::CheckoutResource {
            write!(f, " in its checkout")?;
        }
        write!(f, " ({} of {} ", self.used, self.limit)?;
        match &self.cause {
            Cause::InUse { held_by, .. } if held_by.is_empty() => write!(f, "in use")?,
            Cause::InUse { held_by, .. } => write!(f, "in use by {}", list(held_by))?,
            Cause::BesideStart { start, beside } => {
                write!(f, "could be in use when {start} starts")?;
                match beside.as_deref() {
                    None => write!(f, ", with jobs ahead that could run beside it")?,
                    Some([]) => {}
                    Some(jobs) => write!(f, ", beside {}", list(jobs))?,
                }
            }
        }
        if let Some(job) = &self.limit_set_by {
            write!(f, "; the limit is the one {job} got in line with")?;
        }
        if let Cause::InUse {
            cpu_outside: Some(CpuOutside { busy, cores }),
            ..
        } = self.cause
        {
            write!(
                f,
                "; {busy} of {cores} cores are busy beyond what running jobs got"
            )?;
        }
        write!(f, ")")
    }
}

impl fmt::Display for JobRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&who(self.id, &self.task))
    }
}

fn list(jobs: &[JobRef]) -> String {
    join_few(jobs.iter().map(JobRef::to_string))
}
