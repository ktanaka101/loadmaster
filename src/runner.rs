//! Starting a task, and passing signals on to it.

use std::io::{self, IsTerminal, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use anyhow::Result;

use crate::process::{Descendants, Process, ProcessGroup};

/// In a task's environment, the job whose slot it runs in.
pub const HELD_ENV: &str = "LOADMASTER_HELD";
/// In a task's environment, the cores that the job got.
pub const WEIGHT_ENV: &str = "LOADMASTER_WEIGHT";

pub const STOP_SIGNALS: [(&str, i32); 6] = [
    ("SIGTERM", libc::SIGTERM),
    ("SIGINT", libc::SIGINT),
    ("SIGHUP", libc::SIGHUP),
    ("SIGQUIT", libc::SIGQUIT),
    ("SIGUSR1", libc::SIGUSR1),
    ("SIGUSR2", libc::SIGUSR2),
];

pub fn signal_name(signal: i32) -> String {
    match STOP_SIGNALS.iter().find(|&&(_, s)| s == signal) {
        Some((name, _)) => (*name).to_owned(),
        None if signal == libc::SIGKILL => "SIGKILL".to_owned(),
        None => format!("signal {signal}"),
    }
}

pub fn command(cmd: &[String], args: &[String], dir: &Path) -> Command {
    let mut command = Command::new(&cmd[0]);
    command.args(&cmd[1..]).args(args).current_dir(dir);
    command
}

pub struct Signals([(i32, Arc<AtomicBool>); 3]);

impl Signals {
    pub fn install() -> io::Result<Signals> {
        // Inherited as ignored, it would leave no child to wait for.
        // SAFETY: this only restores the default action.
        unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
        let signals =
            [libc::SIGINT, libc::SIGHUP, libc::SIGTERM].map(|signal| (signal, Arc::default()));
        for (signal, came) in &signals {
            // `nohup` ignores SIGHUP for the task too.
            if !is_ignored(*signal)? {
                signal_hook::flag::register(*signal, Arc::clone(came))?;
            }
        }
        Ok(Signals(signals))
    }

    /// SIGTERM last: see [`Task::pass_on`].
    pub fn take(&self) -> Vec<i32> {
        self.0
            .iter()
            .filter(|(_, came)| came.swap(false, Ordering::SeqCst))
            .map(|(signal, _)| *signal)
            .collect()
    }
}

fn is_ignored(signal: i32) -> io::Result<bool> {
    let mut action = MaybeUninit::<libc::sigaction>::zeroed();
    // SAFETY: with no new action, sigaction only reports the current one.
    if unsafe { libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call filled it in.
    Ok(unsafe { action.assume_init() }.sa_sigaction == libc::SIG_IGN)
}

/// A running task, in a process group of its own: coding agents end a command
/// with SIGTERM and soon SIGKILL to its whole group, which would leave the task no
/// time to clean up.
pub struct Task {
    pub child: Child,
    pub group: ProcessGroup,
    stop_signal: i32,
    pub stop_sent: bool,
    descendants: Descendants,
}

impl Task {
    /// SIGTERM asks for a stop: it goes as the task's stop signal, and only once,
    /// since tools cut their clean-up short on a second. Any other goes as it
    /// came, each time.
    pub fn pass_on(&mut self, received: i32) {
        let asks_to_stop = received == libc::SIGTERM;
        if asks_to_stop && self.stop_sent {
            return;
        }
        let signal = if asks_to_stop {
            self.stop_signal
        } else {
            received
        };
        // The signal may end the processes that lead to others.
        self.look();
        let sent = self.group.signal(signal).is_ok();
        self.stop_sent |= sent && signal == self.stop_signal;
    }

    pub fn look(&mut self) {
        self.descendants.look(&self.group);
    }

    pub fn left_outside_group(&self) -> Vec<Process> {
        self.descendants.outside_group(self.group.pgid)
    }
}

pub enum SpawnError {
    Spawn(io::Error),
    Record(anyhow::Error),
}

/// Starts `command` once `record` has stored its process group, which holds the
/// slot from then on, even if this process is killed. Until then the child waits,
/// and it runs nothing if this process dies first.
pub fn spawn(
    command: &mut Command,
    stop_signal: i32,
    record: impl FnOnce(ProcessGroup) -> Result<()> + Send + 'static,
) -> std::result::Result<Task, SpawnError> {
    let (mut pid_read, pid_write) = io::pipe().map_err(SpawnError::Spawn)?;
    let (gate_read, mut gate_write) = io::pipe().map_err(SpawnError::Spawn)?;
    let (pid, gate, far_side) = (
        pid_write.as_raw_fd(),
        gate_read.as_raw_fd(),
        gate_write.as_raw_fd(),
    );
    command.process_group(0);
    // To read from the terminal would stop a background process group.
    if io::stdin().is_terminal() {
        command.stdin(Stdio::null());
    }
    // SAFETY: what runs between fork and exec is async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            // The jobs that a script starts in the background ignore SIGINT, and a
            // shell cannot trap a signal that it starts with ignored.
            libc::signal(stop_signal, libc::SIG_DFL);
            wait_at_gate(pid, gate, far_side)
        });
    }
    // `Command::spawn` returns only once the child has passed the gate.
    let gatekeeper = thread::Builder::new()
        .spawn(move || {
            let mut pid = [0; 4];
            pid_read.read_exact(&mut pid).ok()?;
            let group = ProcessGroup::led_by(u32::from_ne_bytes(pid));
            let recorded = record(group);
            if recorded.is_ok() {
                // It fails only if the child is gone, which `spawn` reports.
                let _ = gate_write.write_all(&[1]);
            }
            Some(recorded.map(|()| group))
        })
        .map_err(SpawnError::Spawn)?;
    let spawned = command.spawn();
    // Else the gatekeeper waits for ever for a child that was never forked.
    drop(pid_write);
    let recorded = gatekeeper.join().ok().flatten().transpose();
    let recorded = recorded.map_err(SpawnError::Record)?;
    let child = spawned.map_err(SpawnError::Spawn)?;
    Ok(Task {
        // One that was killed before it told its PID is a task that was killed.
        group: recorded.unwrap_or_else(|| ProcessGroup::led_by(child.id())),
        child,
        stop_signal,
        stop_sent: false,
        descendants: Descendants::default(),
    })
}

/// In the child, before exec: tells its PID, and waits until it is let go.
fn wait_at_gate(pid_write: RawFd, gate_read: RawFd, gate_write: RawFd) -> io::Result<()> {
    // SAFETY: these are system calls on this process's own descriptors.
    unsafe {
        // Else the gate would stay open when the parent dies.
        libc::close(gate_write);
        let pid = libc::getpid().to_ne_bytes();
        if libc::write(pid_write, pid.as_ptr().cast(), pid.len()) != pid.len() as isize {
            return Err(io::Error::last_os_error());
        }
        let mut go = 0u8;
        loop {
            match libc::read(gate_read, (&raw mut go).cast(), 1) {
                1 => return Ok(()),
                0 => return Err(io::Error::from_raw_os_error(libc::ECANCELED)),
                _ => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::time::Duration;

    /// One test: a child forked meanwhile by another `spawn` would hold this one's
    /// gate open.
    #[test]
    fn a_task_runs_only_once_it_is_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let spawn_with = |record: fn(&Path, ProcessGroup) -> Result<()>| {
            let mut touch = Command::new("touch");
            touch.arg(&marker);
            let path = marker.clone();
            spawn(&mut touch, libc::SIGTERM, move |group| record(&path, group))
        };

        let lost = spawn_with(|_, _| anyhow::bail!("the database is gone"));
        assert!(matches!(lost, Err(SpawnError::Record(_))));
        let died = spawn_with(|_, _| panic!("as if loadmaster died here"));
        assert!(matches!(died, Err(SpawnError::Spawn(_))));
        thread::sleep(Duration::from_millis(100));
        assert!(!marker.exists());

        let task = spawn_with(|marker, group| {
            thread::sleep(Duration::from_millis(200));
            assert!(group.is_alive() && !marker.exists());
            Ok(())
        });
        let Ok(mut task) = task else {
            panic!("it does not start");
        };
        assert_eq!(task.group.pgid, task.child.id());
        assert!(task.child.wait().unwrap().success());
        assert!(marker.exists());

        let mut killed = Command::new("true");
        // SAFETY: raise is async-signal-safe.
        unsafe {
            killed.pre_exec(|| {
                libc::raise(libc::SIGKILL);
                Ok(())
            })
        };
        let Ok(mut task) = spawn(&mut killed, libc::SIGTERM, |_| Ok(())) else {
            panic!("it does not start");
        };
        assert_eq!(task.child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }
}
