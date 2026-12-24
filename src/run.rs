//! `loadmaster run`: waits for the task's turn, then runs it.

mod overload;

use std::env;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use crate::EXIT_ERROR;
use crate::config::{self, MachineConfig, RepoConfig, Task};
use crate::error::{Error, Result};
use crate::held::{run_nested, take_refusals};
use crate::history::{Outcome, Record};
use crate::process::{self, ProcessId};
use crate::queue::{self, Admission, Job, PARK_TTL, Queue, Ticket, Wait};
use crate::runner::{self, HELD_ENV, Signals, SpawnError, WEIGHT_ENV};
use crate::time::{self, format_duration, format_ms, format_since, millis};
use crate::usual::Usual;
use crate::words::{display_command, format_ahead, join_few, quiet, say, tell, who};

pub use overload::SATURATED;

#[derive(clap::Args)]
pub struct Args {
    /// Task name, as defined under [tasks] in .loadmaster.toml
    task: String,

    /// Give up after waiting this long and exit with code 75, keeping the place
    /// in line: running the same command again from the same directory resumes
    /// it. Defaults to $LOADMASTER_MAX_WAIT; empty or unset means no limit
    #[arg(long, value_name = "SECONDS")]
    max_wait: Option<u64>,

    /// Extra arguments, appended to the task's cmd
    #[arg(last = true, value_name = "ARGS")]
    args: Vec<String>,
}

const MAX_WAIT_ENV: &str = "LOADMASTER_MAX_WAIT";

/// EX_TEMPFAIL.
const EXIT_GAVE_UP: i32 = 75;
const EXIT_CANNOT_EXECUTE: i32 = 126;
const EXIT_NOT_FOUND: i32 = 127;

pub const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How long processes that left the task's process group get to exit with it.
const LEFT_GRACE: Duration = Duration::from_millis(500);

pub fn run(args: Args) -> Result<i32> {
    let dir = config::current_dir()?;
    let repo = RepoConfig::discover(&dir)?;
    let task = repo.task(&args.task)?;
    let max_wait = match args.max_wait {
        Some(secs) => Some(secs),
        None => max_wait_from_env()?,
    };
    if let Some(held) = env::var_os(HELD_ENV).filter(|held| !held.is_empty()) {
        return run_nested(&held.to_string_lossy(), &repo, task, &args.args);
    }
    let machine = MachineConfig::load()?;
    let signals = Signals::install().map_err(|e| Error::io("cannot install signal handlers", e))?;
    let (state_dir, queue) = queue::open()?;
    let owner = ProcessId::current().map_err(|e| Error::io("cannot identify this process", e))?;
    let run = Run {
        task,
        repo: &repo,
        again: again(&args),
        job: Job {
            dir,
            args: args.args,
            enqueued_at: time::now(),
            ..Job::of(task, &repo, &machine)
        },
        queue: &queue,
        state_dir: &state_dir,
        signals,
        since: Instant::now(),
        max_wait: max_wait.map(Duration::from_secs),
    };
    if let Some(code) = run.wait_out_overload()? {
        return Ok(code);
    }
    let ticket = queue.enqueue(&run.job, owner)?;
    let who = who(ticket.id, &task.name);
    if ticket.resumed {
        tell!("loadmaster: {who} resumed its place in line");
    }
    let mut record = Record {
        job: ticket.id,
        sizes_itself: task.min_weight.is_some(),
        ..Record::of(&run.job)
    };
    let result = run.in_line(ticket, &who, &mut record);
    if result.is_err() {
        record.outcome = Outcome::Error;
    }
    let code = *result.as_ref().unwrap_or(&EXIT_ERROR);
    record.exit_code = Some(code);
    let refusals = take_refusals(&state_dir, record.job);
    if record.ok == Some(false) || record.signal.is_some() {
        for refusal in refusals {
            say!(
                "loadmaster: note: inside it, {refusal}; what asked must run through a task that \
                 has what it checks for (`loadmaster guide` lists them)"
            );
        }
        run.say_overload(&record);
    }
    queue.log(&record);
    // Last, for whoever reads only the end.
    if let Some(ended) = ended(&record) {
        let mut line = format!("loadmaster: {who} {ended}");
        if let Some(ms) = record.run_ms {
            line += &format!(" in {}", format_ms(ms));
        }
        line += &format!(" (exit {code}");
        if record.wait_ms >= 1_000 {
            line += &format!("; waited {}", format_ms(record.wait_ms));
        }
        tell!("{line})");
    }
    result
}

struct Run<'a> {
    task: &'a Task,
    repo: &'a RepoConfig,
    job: Job,
    /// The command that asks for the same again.
    again: String,
    queue: &'a Queue,
    state_dir: &'a Path,
    signals: Signals,
    /// `max_wait` is one budget for all it waits for from here on.
    since: Instant,
    max_wait: Option<Duration>,
}

enum Turn {
    Started(u32),
    GaveUp(Wait),
    /// Asked to stop, with this signal.
    Left(i32),
}

impl Run<'_> {
    fn in_line(&self, mut ticket: Ticket, who: &str, record: &mut Record) -> Result<i32> {
        let turn = if self.job.measure_only {
            ticket.admit_now().map(Turn::Started)
        } else {
            self.wait_turn(&ticket, who)
        };
        record.wait_ms = millis(self.since.elapsed());
        let cores = match turn? {
            Turn::Started(cores) => cores,
            Turn::Left(signal) => {
                record.outcome = Outcome::Interrupted;
                return Ok(128 + signal);
            }
            Turn::GaveUp(wait) => match ticket.park()? {
                // Another process started it meanwhile.
                Some(cores) => cores,
                None => {
                    record.outcome = Outcome::GaveUp;
                    say!(
                        "loadmaster: {who} gave up after waiting {} ({}) for {wait} (exit \
                         {EXIT_GAVE_UP})",
                        format_duration(self.since.elapsed()),
                        format_ahead(wait.ahead),
                    );
                    say!(
                        "loadmaster: next: run `{}` again from {} within {}s: it resumes its \
                         place in line",
                        self.again,
                        self.job.dir.display(),
                        PARK_TTL / 1000,
                    );
                    return Ok(EXIT_GAVE_UP);
                }
            },
        };
        self.start(ticket, who, cores, record)
    }

    fn wait_turn(&self, ticket: &Ticket, who: &str) -> Result<Turn> {
        let mut line = Line::default();
        loop {
            if let Some(signal) = self.asked_to_stop(ticket, who)? {
                return Ok(Turn::Left(signal));
            }
            let wait = match ticket.try_admit()? {
                Admission::Admitted { cores } => return Ok(Turn::Started(cores)),
                Admission::Waiting(wait) => wait,
            };
            if self.out_of_time() {
                // Asked to stop meanwhile, it keeps no place.
                let stop = self.asked_to_stop(ticket, who)?;
                return Ok(stop.map_or(Turn::GaveUp(wait), Turn::Left));
            }
            if line.is_due() {
                tell!(
                    "loadmaster: {who} is waiting (weight {}, {}) for {wait}{}",
                    self.job.weight,
                    format_ahead(wait.ahead),
                    self.running(&wait).unwrap_or_default(),
                );
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    fn out_of_time(&self) -> bool {
        self.max_wait.is_some_and(|max| self.since.elapsed() >= max)
    }

    /// The signal to end with, if a signal came or the job was canceled.
    fn asked_to_stop(&self, ticket: &Ticket, who: &str) -> Result<Option<i32>> {
        if let Some(&signal) = self.signals.take().first() {
            return Ok(Some(signal));
        }
        let Some(kill) = ticket.cancel_requested()? else {
            return Ok(None);
        };
        say!("loadmaster: {who} was canceled with `loadmaster cancel`");
        Ok(Some(self.job.signal_to_stop(kill)))
    }

    /// "; running: #41 `e2e` for 1m02s (usually 3m10s)": who holds what it waits
    /// for.
    fn running(&self, wait: &Wait) -> Option<String> {
        let holders = wait.holders();
        let jobs = self.queue.snapshot().ok()?.jobs;
        let usual = Usual::load(self.state_dir);
        let running = jobs
            .iter()
            .filter(|job| holders.contains(&job.id))
            .filter_map(|job| {
                let ran = format_since(job.started_at?);
                let usually = usual.run_time(job).map_or(String::new(), |run| {
                    format!(" (usually {})", format_ms(run.median_ms))
                });
                Some(format!("{} for {ran}{usually}", who(job.id, &job.task)))
            });
        Some(join_few(running))
            .filter(|running| !running.is_empty())
            .map(|running| format!("; running: {running}"))
    }

    fn start(&self, ticket: Ticket, who: &str, cores: u32, record: &mut Record) -> Result<i32> {
        if let Some(signal) = self.asked_to_stop(&ticket, who)? {
            record.outcome = Outcome::Interrupted;
            return Ok(128 + signal);
        }
        if cores < self.job.weight {
            record.granted = Some(cores);
            tell!(
                "loadmaster: {who} started with {cores} of its {} cores, the most that fit now \
                 ({WEIGHT_ENV}={cores})",
                self.job.weight
            );
        } else {
            tell!("loadmaster: {who} started");
        }
        let mut command = runner::command(&self.task.cmd, &self.job.args, self.repo.dir());
        command
            .env(HELD_ENV, ticket.id.to_string())
            .env(WEIGHT_ENV, cores.to_string())
            // Absolute: the task runs in another directory.
            .env(config::STATE_DIR_ENV, self.state_dir);
        if let Some(path) = config::machine_config_override()? {
            command.env(config::CONFIG_ENV, path);
        }
        runner::deliver_stop_signal(&mut command, self.task.stop_signal);
        // Of a job of the same ID, in a queue made anew since.
        take_refusals(self.state_dir, ticket.id);
        let (state_dir, id) = (self.state_dir.to_owned(), ticket.id);
        // On another thread, so with a connection of its own.
        let register = move |group| Queue::open(&state_dir)?.record_child(id, group);
        let cpu_before = process::children_cpu_time();
        let mut child = match runner::spawn(&mut command, register) {
            Ok(child) => child,
            Err(SpawnError::Register(e)) => return Err(e),
            Err(SpawnError::Spawn(e)) => {
                record.outcome = Outcome::SpawnFailed;
                return Ok(cannot_run(&self.task.cmd[0], &e));
            }
        };
        let started = Instant::now();
        let machine_before = process::cpu_ticks();
        record.wait_ms = millis(started.duration_since(self.since));
        let canceled = |stop_sent: bool| {
            // A look that fails (a busy database) is made again soon.
            let kill = ticket.cancel_requested().ok()??;
            if !kill && stop_sent {
                return None;
            }
            say!(
                "loadmaster: {who} was canceled with `loadmaster cancel`; sending it {}",
                runner::signal_name(self.job.signal_to_stop(kill))
            );
            Some(if kill { libc::SIGKILL } else { libc::SIGTERM })
        };
        let mut forwarder = runner::Forwarder::new(self.task.stop_signal);
        let mut descendants = process::Descendants::default();
        let (status, stopped) = runner::wait(
            &mut child,
            &self.signals,
            &mut forwarder,
            &mut descendants,
            canceled,
        )
        .map_err(|e| Error::io("cannot wait for the task", e))?;
        // Before the slot is released, which may wait for the database.
        record.run_ms = Some(millis(started.elapsed()));
        record.cpu_ms = process::children_cpu_time()
            .zip(cpu_before)
            .and_then(|(after, before)| after.checked_sub(before))
            .map(millis);
        record.load = process::load_average();
        record.machine_busy = machine_busy(machine_before);
        record.signal = status.signal();
        record.stopped = stopped;
        record.ok = status
            .code()
            .map(|code| self.task.ok_exit_codes.contains(&code));
        self.warn_of_processes_left(&child.group, &mut descendants);
        if child.group.is_alive() {
            say!(
                "loadmaster: `{}` exited, but processes it started are still running in its \
                 process group ({}); its slot stays taken until they exit",
                self.task.name,
                name_group(&child.group)
            );
            let handed_over = ticket.hand_over(|| {
                forwarder.forward_pending(&child.group, &self.signals);
                forwarder.stop_sent()
            });
            if let Err(e) = handed_over {
                forwarder.forward_pending(&child.group, &self.signals);
                say!(
                    "loadmaster: warning: could not hand over job #{id}: {e} (it will be \
                     reclaimed once its processes exit)"
                );
            }
        }
        Ok(runner::exit_code(status))
    }

    /// They may keep ports or files that a later run needs. Not stopped: some are
    /// meant to stay, such as a build tool's daemon.
    fn warn_of_processes_left(
        &self,
        group: &process::ProcessGroup,
        seen: &mut process::Descendants,
    ) {
        seen.look(group);
        let since = Instant::now();
        let mut left = seen.outside_group(group.pgid);
        while !left.is_empty() && since.elapsed() < LEFT_GRACE {
            thread::sleep(POLL_INTERVAL);
            left = seen.outside_group(group.pgid);
        }
        if !left.is_empty() {
            say!(
                "loadmaster: warning: `{}` exited, but processes it started outside its process \
                 group are still running ({}); nothing holds a slot for them, and they may hold \
                 ports or files that a later run needs",
                self.task.name,
                name_processes(&left)
            );
        }
    }
}

/// When to say a line that tells it is still waiting: at once, and then before
/// an agent's tool ends the command for its silence (Gemini CLI does so after 5
/// minutes).
#[derive(Default)]
struct Line(Option<Instant>);

impl Line {
    fn is_due(&mut self) -> bool {
        const EVERY: Duration = Duration::from_secs(240);
        let due = self.0.is_none_or(|last| last.elapsed() >= EVERY);
        if due {
            self.0 = Some(Instant::now());
        }
        due && !quiet()
    }
}

fn name_processes(processes: &[process::Descendant]) -> String {
    join_few(processes.iter().map(|p| format!("{} `{}`", p.pid, p.name)))
}

/// "process group 41: 41 `sh`, 42 `node` and 2 more".
pub fn name_group(group: &process::ProcessGroup) -> String {
    let members = group.members();
    if members.is_empty() {
        format!("process group {}", group.pgid)
    } else {
        format!("process group {}: {}", group.pgid, name_processes(&members))
    }
}

/// The machine's busy cores since `before`, on average, to one decimal.
fn machine_busy(before: Option<process::CpuTicks>) -> Option<f64> {
    let share = process::cpu_ticks()?.busy_since(before?)?;
    let cores = f64::from(process::online_cpus()?);
    Some((share * cores * 10.0).round() / 10.0)
}

/// `None` where more was said already.
fn ended(record: &Record) -> Option<String> {
    let how = match record.outcome {
        Outcome::Exited => match (record.signal, record.ok) {
            (Some(signal), _) => {
                return Some(format!("was killed by {}", runner::signal_name(signal)));
            }
            _ if record.stopped => "stopped as asked",
            (None, Some(true)) => "passed",
            (None, _) => "failed",
        },
        Outcome::Interrupted => "left the line without running",
        Outcome::SpawnFailed => "could not start",
        Outcome::GaveUp | Outcome::Error | Outcome::Lost | Outcome::Canceled => return None,
    };
    Some(how.to_owned())
}

/// `$LOADMASTER_MAX_WAIT` in seconds; empty is unset, so that a script can turn
/// it off for its steps.
pub fn max_wait_from_env() -> Result<Option<u64>> {
    let value = env::var_os(MAX_WAIT_ENV).unwrap_or_default();
    let value = value.to_string_lossy();
    if value.trim().is_empty() {
        return Ok(None);
    }
    let secs = value.trim().parse().map_err(|_| Error::InvalidEnv {
        var: MAX_WAIT_ENV,
        value: value.into_owned(),
        expected: "a whole number of seconds",
    })?;
    Ok(Some(secs))
}

fn again(args: &Args) -> String {
    let mut words = vec!["loadmaster".to_owned(), "run".to_owned(), args.task.clone()];
    if let Some(secs) = args.max_wait {
        words.extend(["--max-wait".to_owned(), secs.to_string()]);
    }
    if !args.args.is_empty() {
        words.push("--".to_owned());
        words.extend(args.args.iter().cloned());
    }
    display_command(&words)
}

/// Says why, and returns the exit code that a shell would.
pub fn cannot_run(program: &str, why: &io::Error) -> i32 {
    say!("loadmaster: error: cannot run `{program}`: {why}");
    if why.kind() == io::ErrorKind::NotFound {
        EXIT_NOT_FOUND
    } else {
        EXIT_CANNOT_EXECUTE
    }
}
