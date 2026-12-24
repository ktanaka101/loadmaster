//! The format of `loadmaster status --json`, whose `cpu` and `jobs` `loadmaster
//! check --scenario` reads. Fields may be added; any other change needs another
//! [`FORMAT`].

use std::collections::BTreeMap;
use std::fmt;

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize, Serializer};

use crate::history::{CheckResult, Record};
use crate::process::Process;
use crate::queue::{Admission, Job, JobId, JobState, Outside, Shortage, Use};
use crate::usual::RunTime;

pub const FORMAT: u32 = 2;

#[derive(Serialize)]
pub struct Status {
    pub format: u32,
    pub protocol: i64,
    /// Always null, and `other_queues` empty: what they told of is gone.
    pub moving: (),
    pub other_queues: [(); 0],
    pub capacity: u32,
    pub capacity_source: String,
    pub measure_only: bool,
    pub cores_in_use: u64,
    pub cpu: Option<Cpu>,
    pub load_average: Option<f64>,
    pub resources: Vec<Resource>,
    pub reclaimed: usize,
    pub jobs: Vec<JobStatus>,
    pub recent: Vec<Ended>,
}

#[derive(Serialize, Deserialize)]
pub struct Cpu {
    pub cores: u32,
    pub busy_beyond_running_jobs: f64,
    /// The most cores that a job may start with now.
    #[serde(default)]
    pub start_limit: u32,
}

#[derive(Serialize)]
pub struct Resource {
    pub name: String,
    pub in_use: u64,
    pub capacity: Option<u32>,
}

#[derive(Serialize)]
pub struct JobStatus {
    #[serde(flatten)]
    pub judged: JudgedJob,
    pub dir: String,
    /// Whether it is of the checkout that `status` runs in.
    pub same_checkout: bool,
    pub args: Vec<String>,
    pub pid: Option<u32>,
    pub pgid: Option<u32>,
    /// `None` if nobody saw it enter its state.
    pub state_since_ms: Option<u64>,
    pub enqueued_at_ms: u64,
    pub started_at_ms: Option<u64>,
    pub parked_at_ms: Option<u64>,
    /// What still runs of a lingering job.
    pub processes: Option<Vec<Process>>,
    /// `None` once it runs.
    pub wait: Option<Admission>,
    pub usual_run: Option<RunTime>,
}

/// What the admission rule reads of a job.
#[derive(Serialize, Deserialize)]
pub struct JudgedJob {
    pub id: JobId,
    pub state: State,
    pub task: String,
    pub weight: u32,
    /// Its weight if left out.
    pub min_weight: Option<u32>,
    /// `None` until it runs.
    pub cores: Option<u32>,
    pub uses: BTreeMap<String, Demand>,
    pub checkout: String,
    pub capacity: u32,
    pub adapts_to_outside_cpu: bool,
    pub measure_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Running,
    /// Its loadmaster is gone, and its task runs.
    Orphaned,
    /// Its task's command exited, and other processes in its group run.
    Lingering,
    Waiting,
    Parked,
}

#[derive(Serialize, Deserialize)]
pub struct Demand {
    pub amount: u32,
    pub capacity: Option<u32>,
    pub per_checkout: Option<u32>,
}

/// A check that ended lately.
#[derive(Serialize)]
pub struct Ended {
    pub id: JobId,
    pub task: String,
    pub result: CheckResult,
    pub exit_code: Option<i32>,
    pub run_ms: Option<u64>,
    pub wait_ms: u64,
    pub ended_at_ms: u64,
}

impl Serialize for Admission {
    fn serialize<S: Serializer>(&self, to: S) -> std::result::Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wait<'a> {
            starts_now: bool,
            cores: Option<u32>,
            ahead: Option<usize>,
            r#for: &'a [Shortage],
            text: String,
        }
        match self {
            Admission::Admitted { cores } => Wait {
                starts_now: true,
                cores: Some(*cores),
                ahead: None,
                r#for: &[],
                text: "about to start".to_owned(),
            },
            Admission::Waiting(wait) => Wait {
                starts_now: false,
                cores: None,
                ahead: Some(wait.ahead),
                r#for: &wait.short,
                text: wait.to_string(),
            },
        }
        .serialize(to)
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            State::Running => "running",
            State::Orphaned => "orphaned",
            State::Lingering => "lingering",
            State::Waiting => "waiting",
            State::Parked => "parked",
        })
    }
}

impl Cpu {
    pub fn of(outside: Outside, capacity: u32) -> Cpu {
        Cpu {
            cores: outside.cores,
            busy_beyond_running_jobs: outside.busy,
            start_limit: outside.cpu_limit(capacity),
        }
    }
}

impl From<&Job> for State {
    fn from(job: &Job) -> State {
        match job.state {
            JobState::Waiting => State::Waiting,
            JobState::Parked => State::Parked,
            JobState::Running if !job.is_orphaned() => State::Running,
            JobState::Running if job.child.is_some_and(|child| child.leader_exited()) => {
                State::Lingering
            }
            JobState::Running => State::Orphaned,
        }
    }
}

impl From<&Job> for JudgedJob {
    fn from(job: &Job) -> JudgedJob {
        let demand = |used: &Use| Demand {
            amount: used.amount,
            capacity: used.capacity,
            per_checkout: used.per_checkout,
        };
        JudgedJob {
            id: job.id,
            state: job.into(),
            task: job.task.clone(),
            weight: job.weight,
            min_weight: Some(job.least_cores()),
            cores: job.granted.filter(|_| job.state == JobState::Running),
            uses: job
                .uses
                .iter()
                .map(|used| (used.name.clone(), demand(used)))
                .collect(),
            checkout: job.checkout.to_string_lossy().into_owned(),
            capacity: job.capacity,
            adapts_to_outside_cpu: job.adapt_cpu,
            measure_only: job.measure_only,
        }
    }
}

impl TryFrom<JudgedJob> for Job {
    type Error = anyhow::Error;

    fn try_from(job: JudgedJob) -> Result<Job> {
        let state = match job.state {
            State::Running | State::Orphaned | State::Lingering => JobState::Running,
            State::Waiting => JobState::Waiting,
            State::Parked => JobState::Parked,
        };
        if state == JobState::Running && job.cores.is_none() {
            bail!("job #{} is {} without `cores`", job.id, job.state);
        }
        // 0.14 wrote none: it let every job that adapts start with one core.
        let any = if job.adapts_to_outside_cpu {
            1
        } else {
            job.weight
        };
        let min_weight = job.min_weight.unwrap_or(any);
        ensure!(
            (1..=job.weight).contains(&min_weight),
            "job #{} has min_weight {min_weight}, which is not from 1 to its weight {}",
            job.id,
            job.weight
        );
        let used = |(name, demand): (String, Demand)| Use {
            name,
            amount: demand.amount,
            capacity: demand.capacity,
            per_checkout: demand.per_checkout,
        };
        Ok(Job {
            id: job.id,
            state,
            task: job.task,
            weight: job.weight,
            min_weight,
            granted: job.cores,
            uses: job.uses.into_iter().map(used).collect(),
            checkout: job.checkout.into(),
            capacity: job.capacity,
            adapt_cpu: job.adapts_to_outside_cpu,
            measure_only: job.measure_only,
            ..Job::default()
        })
    }
}

impl From<&Job> for JobStatus {
    fn from(job: &Job) -> JobStatus {
        let judged = JudgedJob::from(job);
        let is_orphaned = matches!(judged.state, State::Orphaned | State::Lingering);
        // Its loadmaster handed it over, or was killed, which nobody saw.
        let seen = !is_orphaned || job.owner.is_none();
        let lingering = job.child.filter(|_| judged.state == State::Lingering);
        JobStatus {
            dir: job.dir.to_string_lossy().into_owned(),
            same_checkout: false,
            args: job.args.clone(),
            pid: job.owner.map(|owner| owner.pid),
            pgid: job.child.map(|child| child.pgid),
            state_since_ms: job.state_since.filter(|_| seen),
            enqueued_at_ms: job.enqueued_at,
            started_at_ms: job.started_at,
            parked_at_ms: job.parked_at,
            processes: lingering.map(|group| group.members()),
            wait: None,
            usual_run: None,
            judged,
        }
    }
}

impl From<&Record> for Ended {
    fn from(check: &Record) -> Ended {
        Ended {
            id: check.job,
            task: check.task.clone(),
            result: check.result(),
            exit_code: check.exit_code,
            run_ms: check.run_ms,
            wait_ms: check.wait_ms,
            ended_at_ms: check.ended_at(),
        }
    }
}

/// The jobs of a status, in line order, and the CPU busy outside the queue.
pub fn scenario(status: &str) -> Result<(Vec<Job>, Option<Outside>)> {
    #[derive(Deserialize)]
    struct Scenario {
        cpu: Option<Cpu>,
        jobs: Vec<JudgedJob>,
    }
    let value: serde_json::Value = serde_json::from_str(status)?;
    ensure!(
        value["format"] == FORMAT,
        "it is not a status of format {FORMAT}"
    );
    let Scenario { cpu, jobs } = serde_json::from_str(status)?;
    let jobs: Result<Vec<Job>> = jobs.into_iter().map(Job::try_from).collect();
    let mut jobs = jobs?;
    jobs.sort_by_key(|job| job.id);
    if let Some([job, _]) = jobs.array_windows().find(|[a, b]| a.id == b.id) {
        bail!("two jobs have the ID {}", job.id);
    }
    let outside = cpu.map(|cpu| Outside {
        busy: cpu.busy_beyond_running_jobs,
        cores: cpu.cores,
    });
    Ok((jobs, outside))
}
