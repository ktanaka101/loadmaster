//! The machine-wide queue: a SQLite database that every loadmaster on the
//! machine shares, with the jobs in the order they got in line.
//!
//! A job is in it for as long as someone holds it: a waiting one its
//! loadmaster, a running one its loadmaster or its task's process group, so
//! that killing loadmaster alone frees no cores that are still in use, and a
//! parked one nobody, for [`PARK_TTL`]. Every write first removes the others.

mod admission;
mod outside;
mod wait;

use std::cell::RefCell;
use std::cmp::Ordering;
use std::ffi::OsString;
use std::fs::{self, DirBuilder};
use std::io;
use std::num::NonZeroU32;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ValueRef};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};

use crate::config::{self, MachineConfig, RepoConfig, Task, VERSION};
use crate::history::{self, Outcome, Record};
use crate::process::{ProcessGroup, ProcessId};
use crate::time;
use crate::words::say;

pub use admission::{Admission, decide, explain, starting};
pub use outside::Outside;
pub use wait::{Shortage, Wait};

/// In the order the jobs got in line.
pub type JobId = i64;

/// The same in every version: those that used different files would not see
/// each other's jobs.
pub const QUEUE_DB_FILE: &str = "queue-v4.db";

/// How long a run that gave up waiting keeps its place, in milliseconds.
pub const PARK_TTL: u64 = 120_000;

/// For another process's lock on the database.
const BUSY_TIMEOUT: Duration = Duration::from_secs(60);

// AUTOINCREMENT, so that a LOADMASTER_HELD that leaked never names a later job.
//
// `cancel_requests`: the strongest stop asked for and done, by the job's
// loadmaster and by a `cancel` that signalled the task itself: -1 none, 0 the
// task's stop signal, 1 SIGKILL.
const SCHEMA: &str = "
CREATE TABLE jobs (
    job_id       INTEGER PRIMARY KEY AUTOINCREMENT,
    task         TEXT    NOT NULL,
    weight       INTEGER NOT NULL CHECK (weight > 0),
    state        TEXT    NOT NULL CHECK (state IN ('waiting', 'parked', 'running')),
    dir          BLOB    NOT NULL,
    args         TEXT    NOT NULL,
    command      TEXT    NOT NULL,
    owner_pid    INTEGER,
    owner_start  INTEGER,
    child_pgid   INTEGER,
    child_start  INTEGER,
    enqueued_at  INTEGER NOT NULL,
    parked_at    INTEGER,
    started_at   INTEGER,
    capacity     INTEGER NOT NULL,
    measure_only INTEGER NOT NULL,
    checkout     BLOB    NOT NULL,
    uses         TEXT    NOT NULL,
    adapt_cpu    INTEGER NOT NULL,
    stop_signal  INTEGER NOT NULL,
    granted      INTEGER,
    state_since  INTEGER,
    min_weight   INTEGER NOT NULL
);
CREATE TRIGGER jobs_enter_state_on_insert AFTER INSERT ON jobs
BEGIN
    UPDATE jobs SET state_since = CAST(ROUND((julianday('now') - 2440587.5) * 86400000) AS INTEGER)
    WHERE job_id = NEW.job_id;
END;
CREATE TRIGGER jobs_enter_state AFTER UPDATE OF state, owner_pid ON jobs
WHEN NEW.state IS NOT OLD.state OR (NEW.owner_pid IS NULL AND OLD.owner_pid IS NOT NULL)
BEGIN
    UPDATE jobs SET state_since = CAST(ROUND((julianday('now') - 2440587.5) * 86400000) AS INTEGER)
    WHERE job_id = NEW.job_id;
END;
CREATE TABLE cancel_requests (
    job          INTEGER PRIMARY KEY,
    kill         INTEGER NOT NULL,
    owner_done   INTEGER NOT NULL DEFAULT -1,
    signal_done  INTEGER NOT NULL DEFAULT -1
);
CREATE TABLE cpu (
    id           INTEGER PRIMARY KEY CHECK (id = 1),
    at           INTEGER NOT NULL,
    cores        INTEGER NOT NULL,
    outside      REAL
);
CREATE TABLE protocol (
    id           INTEGER PRIMARY KEY CHECK (id = 1),
    version      INTEGER NOT NULL
);
INSERT INTO protocol (id, version) VALUES (1, 2);
PRAGMA user_version = 3;
";
const LAYOUT: i64 = 3;

/// The rule that every process sharing the queue starts jobs by.
pub const PROTOCOL: i64 = 2;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum JobState {
    #[default]
    Waiting,
    /// Gave up waiting, and keeps its place for a re-run.
    Parked,
    Running,
}

/// Times are Unix milliseconds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Job {
    pub id: JobId,
    pub task: String,
    /// At most `capacity`.
    pub weight: u32,
    /// The least cores it may start with.
    pub min_weight: u32,
    pub state: JobState,
    /// Where it was asked for. A run with the same `dir`, `task` and `args`
    /// resumes a parked one.
    pub dir: PathBuf,
    pub args: Vec<String>,
    /// See [`RepoConfig::checkout`].
    pub checkout: PathBuf,
    /// `None` once parked, or handed over to `child`.
    pub owner: Option<ProcessId>,
    pub child: Option<ProcessGroup>,
    pub enqueued_at: u64,
    pub parked_at: Option<u64>,
    pub started_at: Option<u64>,
    pub state_since: Option<u64>,
    /// The machine's, as the job got in line.
    pub capacity: u32,
    pub measure_only: bool,
    pub adapt_cpu: bool,
    pub uses: Vec<Use>,
    pub stop_signal: i32,
    /// The cores it started with.
    pub granted: Option<u32>,
}

/// A resource a job uses, and the limits it got in line with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Use {
    pub name: String,
    pub amount: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_checkout: Option<u32>,
}

impl Job {
    /// A run of `task` on this machine, as it gets in line.
    pub fn of(task: &Task, repo: &RepoConfig, machine: &MachineConfig) -> Job {
        let weight = task.weight.get().min(machine.capacity);
        let limited = |(name, amount): (&String, &NonZeroU32)| {
            let declared = repo.resources.get(name).cloned().unwrap_or_default();
            let capacity = machine.resources.get(name).copied().or(declared.capacity);
            Use {
                name: name.clone(),
                amount: amount.get(),
                capacity: capacity.map(NonZeroU32::get),
                per_checkout: declared.per_checkout.map(NonZeroU32::get),
            }
        };
        Job {
            task: task.name.clone(),
            weight,
            min_weight: task
                .min_weight
                .map_or(weight, |least| weight.min(least.get())),
            checkout: repo.checkout(),
            capacity: machine.capacity,
            measure_only: machine.measure_only,
            adapt_cpu: machine.adapt_to_outside_cpu,
            uses: task.uses.iter().map(limited).collect(),
            stop_signal: task.stop_signal,
            ..Job::default()
        }
    }

    /// The most cores it may start with.
    pub fn most(&self) -> u32 {
        self.weight.min(self.capacity).max(1)
    }

    /// The least cores it may start with.
    pub fn least(&self) -> u32 {
        self.min_weight.clamp(1, self.most())
    }

    /// The cores it holds while it runs.
    pub fn cores(&self) -> u32 {
        self.granted.unwrap_or(self.weight)
    }

    /// What a cancel, with or without `--kill`, sends it.
    pub fn signal_to_stop(&self, kill: bool) -> i32 {
        if kill {
            libc::SIGKILL
        } else {
            self.stop_signal
        }
    }

    fn runs_measured(&self) -> bool {
        self.state == JobState::Running && self.measure_only
    }

    fn has_owner(&self) -> bool {
        self.owner.is_some_and(|owner| owner.is_alive())
    }

    fn is_held(&self) -> bool {
        match self.state {
            JobState::Waiting => self.has_owner(),
            JobState::Parked => self
                .parked_at
                .is_some_and(|at| time::now().saturating_sub(at) < PARK_TTL),
            JobState::Running => {
                self.has_owner() || self.child.is_some_and(|child| child.is_alive())
            }
        }
    }

    /// Running without its loadmaster: only its process group holds the slot.
    pub fn is_orphaned(&self) -> bool {
        self.state == JobState::Running && !self.has_owner()
    }
}

pub fn cores_in_use(jobs: &[Job]) -> u64 {
    jobs.iter()
        .filter(|job| job.state == JobState::Running)
        .map(|job| u64::from(job.cores()))
        .sum()
}

pub struct Snapshot {
    pub jobs: Vec<Job>,
    /// Removed just now: nobody held them.
    pub reaped: Vec<Job>,
}

pub struct Queue {
    conn: Connection,
    state_dir: PathBuf,
}

/// The queue of this machine, and the state directory it is in.
pub fn open() -> Result<(PathBuf, Queue)> {
    let dir = config::state_dir()?;
    let queue = Queue::open(&dir).or_else(|e| {
        // SQLite's errors do not say that the directory is not writable.
        try_writing(&dir)?;
        Err(e.context(format!("cannot open the queue in {}", dir.display())))
    })?;
    Ok((dir, queue))
}

/// Makes a file in `state_dir`, and removes it again.
pub fn try_writing(state_dir: &Path) -> Result<()> {
    let name = format!(".write-test-{}-{}", std::process::id(), time::now());
    let probe = state_dir.join(name);
    make(state_dir)
        .and_then(|()| fs::File::create_new(&probe))
        .and_then(|_| fs::remove_file(&probe))
        .map_err(|e| {
            anyhow!(
                "cannot write to the state directory {}: {e}\nThe queue in it is the one that \
                 every agent on this machine shares: let this command write there, in the \
                 settings of the tool that runs it. Another LOADMASTER_STATE_DIR would be \
                 another queue",
                state_dir.display()
            )
        })
}

fn make(state_dir: &Path) -> io::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state_dir)
}

impl Queue {
    /// The queue in `state_dir`, both made if they are not there.
    pub fn open(state_dir: &Path) -> Result<Queue> {
        make(state_dir)?;
        let conn = Connection::open(state_dir.join(QUEUE_DB_FILE))?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        // SQLite falls back to this without saying so.
        if conn.is_readonly(rusqlite::MAIN_DB)? {
            bail!("its permissions let this process only read it");
        }
        enable_wal(&conn)?;
        // A queue lost with the power names only processes that are gone.
        conn.execute_batch("PRAGMA synchronous = NORMAL")?;
        if layout(&conn)? == 0 {
            let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
            // Unless another process made it since.
            if layout(&tx)? == 0 {
                tx.execute_batch(SCHEMA)?;
            }
            tx.commit()?;
        }
        Ok(Queue {
            conn,
            state_dir: state_dir.to_owned(),
        })
    }

    /// Changes whenever the database does: with the commits of other
    /// connections, and with the rows this one changes.
    fn version(&self) -> Result<(i64, u64)> {
        let others = self
            .conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))?;
        Ok((others, self.conn.total_changes()))
    }

    /// Checked every time: a later loadmaster may have changed the queue since
    /// this process opened it.
    fn begin(&self) -> Result<Transaction<'_>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_shared(&tx, &self.state_dir)?;
        Ok(tx)
    }

    /// Runs `f` once the jobs that nobody holds are removed, and returns them.
    fn write<T>(&self, f: impl FnOnce(&Transaction) -> Result<T>) -> Result<(T, Vec<Job>)> {
        let tx = self.begin()?;
        let (_, reaped): (Vec<Job>, Vec<Job>) = load_jobs(&tx)?.into_iter().partition(Job::is_held);
        for job in &reaped {
            remove(&tx, job.id)?;
        }
        let value = f(&tx)?;
        tx.commit()?;
        for job in &reaped {
            self.log_lost(job);
        }
        Ok((value, reaped))
    }

    /// Logs the run of a job whose loadmaster was killed before it could. One
    /// that parked it or handed it over did.
    fn log_lost(&self, job: &Job) {
        if job.owner.is_none() {
            return;
        }
        // The task runs only once its group is recorded.
        let started_at = job.started_at.filter(|_| job.child.is_some());
        self.log(&Record {
            outcome: Outcome::Lost,
            started: Some(started_at.is_some()),
            wait_ms: started_at
                .unwrap_or_else(time::now)
                .saturating_sub(job.enqueued_at),
            ..Record::of(job)
        });
    }

    pub fn log(&self, record: &Record) {
        if let Err(e) = history::append(&self.state_dir, record) {
            say!("warning: cannot write the history log: {e}");
        }
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        let (jobs, reaped) = self.write(|tx| load_jobs(tx))?;
        Ok(Snapshot { jobs, reaped })
    }

    /// Gets in line, or takes over the place of a parked run of the same
    /// command.
    pub fn enqueue(&self, job: &Job, owner: ProcessId) -> Result<Ticket<'_>> {
        let args = serde_json::to_string(&job.args).expect("strings are valid JSON");
        let uses = serde_json::to_string(&job.uses).expect("uses are valid JSON");
        let (dir, checkout) = (bytes(&job.dir), bytes(&job.checkout));
        let ((id, resumed), _) = self.write(|tx| {
            // Only with the same demands: jobs behind may have started beside
            // what the parked one keeps free.
            let parked = tx
                .query_row(
                    "UPDATE jobs SET state = 'waiting', parked_at = NULL, owner_pid = ?1,
                            owner_start = ?2, measure_only = ?3, stop_signal = ?4
                     WHERE job_id = (
                         SELECT min(job_id) FROM jobs
                         WHERE state = 'parked' AND dir = ?5 AND task = ?6 AND args = ?7
                           AND weight = ?8 AND min_weight = ?9 AND capacity = ?10
                           AND uses = ?11 AND checkout = ?12 AND adapt_cpu = ?13)
                     RETURNING job_id",
                    params![
                        owner.pid,
                        owner.start_time,
                        job.measure_only,
                        job.stop_signal,
                        dir,
                        job.task,
                        args,
                        job.weight,
                        job.min_weight,
                        job.capacity,
                        uses,
                        checkout,
                        job.adapt_cpu,
                    ],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = parked {
                return Ok((id, true));
            }
            tx.execute(
                "INSERT INTO jobs (task, weight, min_weight, state, dir, args, command, owner_pid,
                                   owner_start, enqueued_at, capacity, measure_only, checkout,
                                   uses, adapt_cpu, stop_signal)
                 VALUES (?1, ?2, ?3, 'waiting', ?4, ?5, '', ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    job.task,
                    job.weight,
                    job.min_weight,
                    dir,
                    args,
                    owner.pid,
                    owner.start_time,
                    job.enqueued_at,
                    job.capacity,
                    job.measure_only,
                    checkout,
                    uses,
                    job.adapt_cpu,
                    job.stop_signal,
                ],
            )?;
            Ok((tx.last_insert_rowid(), false))
        })?;
        Ok(Ticket {
            queue: self,
            id,
            resumed,
            held: true,
            last: RefCell::new(None),
        })
    }

    /// Records the process group that holds the slot of job `id` too.
    pub fn record_child(&self, id: JobId, child: ProcessGroup) -> Result<()> {
        let tx = self.begin()?;
        tx.execute(
            "UPDATE jobs SET child_pgid = ?2, child_start = ?3 WHERE job_id = ?1",
            params![id, child.pgid, child.leader_start_time],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Asks for job `id` to be stopped, and returns it as it was. Its loadmaster
    /// stops it, since a sandbox may let a command signal only what it started
    /// itself; the task of one whose loadmaster is gone is signalled from here,
    /// and a parked one loses its place.
    pub fn stop(&self, id: JobId, kill: bool) -> Result<Option<Job>> {
        let (job, _) = self.write(|tx| {
            let Some(job) = load_jobs(tx)?.into_iter().find(|job| job.id == id) else {
                return Ok(None);
            };
            if job.state == JobState::Parked {
                remove(tx, id)?;
                return Ok(Some(job));
            }
            tx.execute(
                "INSERT INTO cancel_requests (job, kill) VALUES (?1, ?2)
                 ON CONFLICT (job) DO UPDATE SET kill = max(kill, excluded.kill)",
                params![id, kill],
            )?;
            if !job.has_owner() {
                signal_task(tx, &job)?;
            }
            Ok(Some(job))
        })?;
        Ok(job)
    }
}

/// Does what is asked of a job whose loadmaster is gone, unless that was done:
/// a second SIGTERM can cut a task's clean-up short.
fn signal_task(tx: &Transaction, job: &Job) -> Result<()> {
    let (kill, done): (bool, bool) = tx.query_row(
        "SELECT kill, max(owner_done, signal_done) >= 0 FROM cancel_requests WHERE job = ?1",
        [job.id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let Some(child) = job.child.filter(|_| kill || !done) else {
        return Ok(());
    };
    match child.signal(job.signal_to_stop(kill)) {
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Ok(()),
        sent => sent.with_context(|| {
            format!(
                "cannot stop job #{}: its loadmaster is gone, and this process may not signal its \
                 process group {}, as in a sandbox",
                job.id, child.pgid
            )
        })?,
    }
    tx.execute(
        "UPDATE cancel_requests SET signal_done = max(signal_done, kill) WHERE job = ?1",
        [job.id],
    )?;
    Ok(())
}

/// A place in line, and then a slot: dropped, the job leaves the queue.
pub struct Ticket<'q> {
    queue: &'q Queue,
    pub id: JobId,
    /// It took over the place of a run that gave up.
    pub resumed: bool,
    held: bool,
    last: RefCell<Option<Poll>>,
}

const NOT_IN_LINE: &str = "this job is no longer in the queue";

/// The queue as [`Ticket::try_admit`] last read it, and what came of it.
struct Poll {
    version: (i64, u64),
    jobs: Vec<Job>,
    judged: Option<(Option<Outside>, Option<Admission>)>,
}

impl Ticket<'_> {
    /// Starts the job if its turn has come, and with it every other whose turn
    /// has: they count for each other as running.
    pub fn try_admit(&self) -> Result<Admission> {
        // Most polls change nothing: they take no lock, and judge the line again
        // only if it changed.
        let mut last = self.last.borrow_mut();
        let version = self.queue.version()?;
        if last.as_ref().is_none_or(|poll| poll.version != version) {
            *last = Some(Poll {
                version,
                jobs: load_jobs(&self.queue.conn)?,
                judged: None,
            });
        }
        let poll = last.as_mut().expect("read above");
        let outside = self.queue.outside_for(&poll.jobs)?;
        // Measuring it changes nothing but the measurement.
        poll.version.1 = self.queue.conn.total_changes();
        let all_held = poll
            .jobs
            .iter()
            .filter(|job| job.id < self.id || job.state == JobState::Running)
            .all(Job::is_held);
        if all_held {
            if poll
                .judged
                .as_ref()
                .is_none_or(|(with, _)| *with != outside)
            {
                let admission = decide(&poll.jobs, self.id, outside);
                poll.judged = Some((outside, admission));
            }
            if let Some((_, Some(waiting @ Admission::Waiting(_)))) = &poll.judged {
                return Ok(waiting.clone());
            }
        }
        let (admission, _) = self.queue.write(|tx| {
            let jobs = load_jobs(tx)?;
            for (id, cores) in starting(&jobs, outside) {
                tx.execute(
                    "UPDATE jobs SET state = 'running', started_at = ?2, granted = ?3
                     WHERE job_id = ?1",
                    params![id, time::now(), cores],
                )?;
            }
            decide(&jobs, self.id, outside).context(NOT_IN_LINE)
        })?;
        Ok(admission)
    }

    /// Starts the job whatever the line, with its weight, which it returns.
    pub fn admit_now(&self) -> Result<u32> {
        let (cores, _) = self.queue.write(|tx| {
            let started = tx.query_row(
                "UPDATE jobs SET state = 'running', started_at = ?2, granted = weight
                 WHERE job_id = ?1 AND state = 'waiting' RETURNING granted",
                params![self.id, time::now()],
                |r| r.get(0),
            );
            started.optional()?.context(NOT_IN_LINE)
        })?;
        Ok(cores)
    }

    /// Leaves the line but keeps the place in it, unless another process started
    /// the job meanwhile: then returns the cores it is to run with.
    pub fn park(&mut self) -> Result<Option<u32>> {
        let tx = self.queue.begin()?;
        let parked = tx.execute(
            "UPDATE jobs SET state = 'parked', owner_pid = NULL, owner_start = NULL, parked_at = ?2
             WHERE job_id = ?1 AND state = 'waiting'",
            params![self.id, time::now()],
        )?;
        let started = tx
            .query_row(
                "SELECT granted FROM jobs WHERE job_id = ?1 AND state = 'running'",
                [self.id],
                |r| r.get(0),
            )
            .optional()?;
        tx.commit()?;
        if parked == 0 && started.is_none() {
            bail!(NOT_IN_LINE);
        }
        self.held = parked == 0;
        Ok(started)
    }

    /// What `loadmaster cancel` asked for and this job's loadmaster has not done,
    /// told once: whether to kill the task.
    pub fn cancel_requested(&self) -> Result<Option<bool>> {
        // Almost always there is nothing, and no lock is taken.
        let asked: bool = self.queue.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM cancel_requests WHERE job = ?1 AND kill > owner_done)",
            [self.id],
            |r| r.get(0),
        )?;
        if !asked {
            return Ok(None);
        }
        let tx = self.queue.begin()?;
        let kill = tx
            .query_row(
                "UPDATE cancel_requests SET owner_done = kill
                 WHERE job = ?1 AND kill > owner_done RETURNING kill",
                [self.id],
                |r| r.get(0),
            )
            .optional()?;
        tx.commit()?;
        Ok(kill)
    }

    /// Leaves the slot to the processes that the task left in its group.
    /// `asked_to_stop`, called with the queue locked, forwards the last signals to
    /// them and says whether they have had one, so that a cancel sends them no
    /// second.
    pub fn hand_over(mut self, asked_to_stop: impl FnOnce() -> bool) -> Result<()> {
        self.held = false;
        let tx = self.queue.begin()?;
        if asked_to_stop() {
            tx.execute(
                "INSERT INTO cancel_requests (job, kill, owner_done) VALUES (?1, 0, 0)
                 ON CONFLICT (job) DO UPDATE SET owner_done = max(owner_done, 0)",
                [self.id],
            )?;
        }
        tx.execute(
            "UPDATE jobs SET owner_pid = NULL, owner_start = NULL WHERE job_id = ?1",
            [self.id],
        )?;
        tx.commit()?;
        Ok(())
    }
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        if !self.held {
            return;
        }
        if let Err(e) = self.queue.write(|tx| remove(tx, self.id)) {
            say!(
                "warning: could not release job #{}: {e} (it will be reclaimed once \
                 this process exits)",
                self.id
            );
        }
    }
}

/// Retried here: SQLite does not wait for this lock, whatever the busy timeout,
/// and processes that open a new database at once contend for it.
fn enable_wal(conn: &Connection) -> rusqlite::Result<()> {
    let deadline = Instant::now() + BUSY_TIMEOUT;
    loop {
        match conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(())) {
            Err(e)
                if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

/// How many jobs the queue in `state_dir` has, without making or changing it;
/// `None` if there is none.
pub fn inspect(state_dir: &Path) -> Result<Option<usize>> {
    let path = state_dir.join(QUEUE_DB_FILE);
    if !path.exists() {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(1))?;
    if layout(&conn)? == 0 {
        return Ok(None);
    }
    check_shared(&conn, state_dir)?;
    Ok(Some(load_jobs(&conn)?.len()))
}

fn check_shared(conn: &Connection, state_dir: &Path) -> Result<()> {
    let layout = layout(conn)?;
    // Layout 1 had no table for it.
    let protocol = if layout < 2 { 1 } else { protocol(conn)? };
    let path = state_dir.join(QUEUE_DB_FILE);
    let queue = path.display();
    match (layout, protocol).cmp(&(LAYOUT, PROTOCOL)) {
        Ordering::Equal => Ok(()),
        Ordering::Greater => bail!(
            "{queue} is of a later loadmaster than this one, {VERSION}: upgrade to the one that \
             the other agents on this machine use"
        ),
        Ordering::Less => bail!(
            "{queue} is of loadmaster 0.14 or before, which this one, {VERSION}, cannot share: \
             delete it once none of those runs on this machine"
        ),
    }
}

/// 0 if the database was not set up yet.
fn layout(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA user_version", [], |r| r.get(0))
}

fn protocol(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT version FROM protocol", [], |r| r.get(0))
}

fn remove(tx: &Transaction, id: JobId) -> Result<()> {
    tx.execute("DELETE FROM jobs WHERE job_id = ?1", [id])?;
    tx.execute("DELETE FROM cancel_requests WHERE job = ?1", [id])?;
    Ok(())
}

fn load_jobs(conn: &Connection) -> Result<Vec<Job>> {
    let mut stmt = conn.prepare("SELECT * FROM jobs ORDER BY job_id")?;
    let jobs = stmt.query_map([], |row| {
        let path = |column| {
            row.get(column)
                .map(|b| PathBuf::from(OsString::from_vec(b)))
        };
        let owner: Option<u32> = row.get("owner_pid")?;
        let owner_start: Option<u64> = row.get("owner_start")?;
        let child: Option<u32> = row.get("child_pgid")?;
        let leader_start_time = row.get("child_start")?;
        Ok(Job {
            id: row.get("job_id")?,
            task: row.get("task")?,
            weight: row.get("weight")?,
            min_weight: row.get("min_weight")?,
            state: row.get("state")?,
            dir: path("dir")?,
            args: row.get::<_, Json<_>>("args")?.0,
            checkout: path("checkout")?,
            owner: owner
                .zip(owner_start)
                .map(|(pid, start_time)| ProcessId { pid, start_time }),
            child: child.map(|pgid| ProcessGroup {
                pgid,
                leader_start_time,
            }),
            enqueued_at: row.get("enqueued_at")?,
            parked_at: row.get("parked_at")?,
            started_at: row.get("started_at")?,
            state_since: row.get("state_since")?,
            capacity: row.get("capacity")?,
            measure_only: row.get("measure_only")?,
            adapt_cpu: row.get("adapt_cpu")?,
            uses: row.get::<_, Json<_>>("uses")?.0,
            stop_signal: row.get("stop_signal")?,
            granted: row.get("granted")?,
        })
    })?;
    Ok(jobs.collect::<rusqlite::Result<_>>()?)
}

/// Raw, since two paths may differ only in bytes that are not UTF-8.
fn bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

struct Json<T>(T);

impl<T: serde::de::DeserializeOwned> FromSql for Json<T> {
    fn column_result(value: ValueRef) -> FromSqlResult<Self> {
        serde_json::from_str(value.as_str()?)
            .map(Json)
            .map_err(|e| FromSqlError::Other(e.into()))
    }
}

impl FromSql for JobState {
    fn column_result(value: ValueRef) -> FromSqlResult<JobState> {
        match value.as_str()? {
            "waiting" => Ok(JobState::Waiting),
            "parked" => Ok(JobState::Parked),
            "running" => Ok(JobState::Running),
            other => Err(FromSqlError::Other(format!("state {other}").into())),
        }
    }
}

#[cfg(test)]
mod tests;
