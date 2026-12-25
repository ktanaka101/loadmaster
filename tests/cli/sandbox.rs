//! A machine for one test: a machine config, a queue and checkouts in a
//! directory of its own, and real `loadmaster` processes in them.

use std::env;
use std::fs;
use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::{NamedTempFile, TempDir};

const BIN: &str = env!("CARGO_BIN_EXE_loadmaster");
const TIMEOUT: Duration = Duration::from_secs(60);

pub struct Sandbox {
    root: Arc<TempDir>,
    /// The checkout that commands run in.
    pub repo: PathBuf,
}

impl Sandbox {
    /// With `config` as the `.loadmaster.toml` of its repository.
    pub fn new(capacity: u32, config: &str) -> Sandbox {
        let root = Arc::new(tempfile::tempdir().unwrap());
        let repo = fs::canonicalize(root.path()).unwrap().join("repo");
        let sandbox = Sandbox { root, repo };
        fs::create_dir_all(sandbox.path("state")).unwrap();
        // Whatever keeps the CPUs busy meanwhile, other tests above all.
        sandbox.configure_machine(&format!(
            "capacity = {capacity}\nadapt_to_outside_cpu = false\n"
        ));
        sandbox.configure(config);
        sandbox
    }

    /// Another checkout on the same machine.
    pub fn checkout(&self, name: &str, config: &str) -> Sandbox {
        let root = Arc::clone(&self.root);
        let repo = self.repo.with_file_name(name);
        let other = Sandbox { root, repo };
        other.configure(config);
        other
    }

    pub fn configure(&self, config: &str) {
        fs::create_dir_all(&self.repo).unwrap();
        fs::write(self.repo.join(".loadmaster.toml"), config).unwrap();
    }

    pub fn configure_machine(&self, config: &str) {
        fs::write(self.path("machine.toml"), config).unwrap();
    }

    /// Beside the checkouts.
    pub fn path(&self, name: &str) -> PathBuf {
        self.repo.with_file_name(name)
    }

    /// A file in the checkout, empty if it is not there.
    pub fn read(&self, name: &str) -> String {
        fs::read_to_string(self.repo.join(name)).unwrap_or_default()
    }

    /// Waits until that is what the file says.
    #[track_caller]
    pub fn reads(&self, name: &str, text: &str) {
        let is_so = soon(|| self.read(name) == text);
        assert!(is_so, "{name}: {:?}, not {text:?}", self.read(name));
    }

    /// What `loadmaster` logged of the runs that ended.
    pub fn history(&self) -> Vec<Value> {
        let log = fs::read_to_string(self.path("state/history.jsonl")).unwrap_or_default();
        log.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// `program`, run in the checkout. It finds `loadmaster`, and `hold`, by name.
    pub fn command(&self, program: &str) -> Command {
        let own = [Path::new(BIN).parent().unwrap().to_owned(), bin_dir()];
        let path = env::var_os("PATH").unwrap_or_default();
        let path = env::join_paths(own.into_iter().chain(env::split_paths(&path))).unwrap();
        let mut command = Command::new(program);
        command
            .current_dir(&self.repo)
            .env("PATH", path)
            .env("SANDBOX", self.path(""))
            .env("LOADMASTER_CONFIG", self.path("machine.toml"))
            .env("LOADMASTER_STATE_DIR", self.path("state"))
            .env_remove("LOADMASTER_HELD")
            .env_remove("LOADMASTER_MAX_WAIT")
            .env_remove("LOADMASTER_QUIET")
            .stdin(Stdio::null());
        // The tests themselves may run under `nohup`, or in the background of a script.
        // SAFETY: signal is async-signal-safe.
        unsafe { command.pre_exec(|| on_signals([libc::SIGHUP, libc::SIGINT], libc::SIG_DFL)) };
        command
    }

    /// `loadmaster` with these arguments, split at spaces.
    pub fn loadmaster(&self, args: &str) -> Command {
        let mut command = self.command(BIN);
        command.args(args.split_whitespace());
        command
    }

    pub fn start(&self, args: &str) -> Process {
        Process::start(self.loadmaster(args))
    }

    /// `loadmaster`, to its end, which is to be a good one.
    #[track_caller]
    pub fn run(&self, args: &str) -> Output {
        self.start(args).exits(0)
    }

    pub fn json(&self, args: &str) -> Value {
        serde_json::from_str(&self.run(&format!("{args} --json")).stdout).unwrap()
    }

    pub fn jobs(&self) -> Vec<Value> {
        self.json("status")["jobs"].as_array().unwrap().clone()
    }

    /// This checkout's job of `task`, null if there is none.
    pub fn job(&self, task: &str) -> Value {
        let mut jobs = self.jobs().into_iter();
        jobs.find(|job| job["task"] == task && job["same_checkout"] == true)
            .unwrap_or_default()
    }

    /// Runs a task that calls `hold` with its own name, until [`Sandbox::release`].
    #[track_caller]
    pub fn hold(&self, task: &str) -> Process {
        self.held(self.loadmaster(&format!("run {task}")), task)
    }

    #[track_caller]
    pub fn held(&self, command: Command, task: &str) -> Process {
        let run = Process::start(command);
        let started = self.path(&format!("{task}.started"));
        assert!(soon(|| started.exists()), "{}", run.stderr());
        run
    }

    pub fn release(&self, task: &str) {
        fs::write(self.path(&format!("{task}.release")), "").unwrap();
    }

    /// Runs a task that has to wait for its turn.
    #[track_caller]
    pub fn wait_in_line(&self, task: &str) -> Process {
        let run = self.start(&format!("run {task}"));
        let waits = || self.job(task)["state"] == "waiting";
        assert!(soon(waits), "{}", run.stderr());
        run
    }
}

impl Drop for Sandbox {
    /// Ends what a failed test left running.
    fn drop(&mut self) {
        if Arc::strong_count(&self.root) > 1 {
            return;
        }
        let status = self.loadmaster("status --json").output().unwrap();
        let status: Value = serde_json::from_slice(&status.stdout).unwrap_or_default();
        for job in status["jobs"].as_array().into_iter().flatten() {
            for (field, group) in [("pid", false), ("pgid", true)] {
                if let Some(pid) = job[field].as_u64() {
                    signal(pid, libc::SIGKILL, group);
                }
            }
        }
    }
}

fn bin_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/cli/bin")
}

/// One in the background, and what it has said so far.
pub struct Process {
    child: Child,
    stdout: NamedTempFile,
    stderr: NamedTempFile,
}

#[derive(Debug)]
pub struct Output {
    pub stdout: String,
    pub stderr: String,
}

impl Process {
    pub fn start(mut command: Command) -> Process {
        // A task may leave a process behind that would keep a pipe open.
        let [stdout, stderr] = [(); 2].map(|()| NamedTempFile::new().unwrap());
        let child = command
            .stdout(stdout.reopen().unwrap())
            .stderr(stderr.reopen().unwrap())
            .spawn()
            .unwrap();
        Process {
            child,
            stdout,
            stderr,
        }
    }

    pub fn pid(&self) -> u64 {
        self.child.id().into()
    }

    pub fn signal(&self, signal: i32) {
        assert!(self::signal(self.pid(), signal, false));
    }

    pub fn stderr(&self) -> String {
        fs::read_to_string(&self.stderr).unwrap()
    }

    pub fn is_running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    /// Waits for its end: with this exit code, or if negative by this signal.
    #[track_caller]
    pub fn exits(&mut self, code: i32) -> Output {
        assert!(soon(|| !self.is_running()), "{}", self.stderr());
        let output = Output {
            stdout: fs::read_to_string(&self.stdout).unwrap(),
            stderr: self.stderr(),
        };
        assert_eq!(self.code(), code, "{output:#?}");
        output
    }

    /// Once it has ended.
    pub fn code(&mut self) -> i32 {
        let status = self.child.wait().unwrap();
        status.code().unwrap_or_else(|| -status.signal().unwrap())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Whether it comes true in time.
fn soon(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + TIMEOUT;
    while !condition() {
        if Instant::now() > deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
    true
}

#[track_caller]
pub fn until(condition: impl FnMut() -> bool) {
    assert!(soon(condition), "timed out");
}

/// False if there is no such process, or group.
pub fn signal(pid: u64, signal: i32, group: bool) -> bool {
    let pid = libc::pid_t::try_from(pid).unwrap();
    // SAFETY: kill has no memory-safety preconditions.
    unsafe { libc::kill(if group { -pid } else { pid }, signal) == 0 }
}

pub fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// For [`CommandExt::pre_exec`].
pub fn on_signals(signals: [i32; 2], action: libc::sighandler_t) -> io::Result<()> {
    for signal in signals {
        // SAFETY: this only changes what the signal does.
        unsafe { libc::signal(signal, action) };
    }
    Ok(())
}
