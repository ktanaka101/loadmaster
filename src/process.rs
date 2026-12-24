//! Processes, known by PID and start time: the OS gives the PID of one that
//! exited to another.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;

use serde::Serialize;

use crate::words::join_few;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessId {
    pub pid: u32,
    /// In the OS's own unit.
    pub start_time: u64,
}

impl ProcessId {
    pub fn current() -> io::Result<ProcessId> {
        ProcessId::of(std::process::id())?
            .ok_or_else(|| io::Error::other("cannot read this process's start time"))
    }

    pub fn of(pid: u32) -> io::Result<Option<ProcessId>> {
        Ok(look(pid)?.map(|process| ProcessId {
            pid,
            start_time: process.start_time,
        }))
    }

    fn look(&self) -> io::Result<Option<Process>> {
        Ok(look(self.pid)?.filter(|process| process.start_time == self.start_time))
    }

    /// True if the OS does not tell: a slot in use must not go to another job.
    pub fn is_alive(&self) -> bool {
        !matches!(self.look(), Ok(None))
    }

    pub fn is_stopped(&self) -> bool {
        matches!(self.look(), Ok(Some(Process { stopped: true, .. })))
    }

    pub fn signal(&self, signal: i32) -> io::Result<()> {
        if self.look()?.is_none() {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        // SAFETY: kill has no memory-safety preconditions.
        checked(unsafe { libc::kill(self.pid as libc::pid_t, signal) })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessGroup {
    pub pgid: u32,
    pub leader_start_time: Option<u64>,
}

impl ProcessGroup {
    pub fn led_by(pid: u32) -> ProcessGroup {
        let leader = ProcessId::of(pid).ok().flatten();
        ProcessGroup {
            pgid: pid,
            leader_start_time: leader.map(|leader| leader.start_time),
        }
    }

    /// Like [`ProcessId::is_alive`], true if the OS does not tell.
    pub fn is_alive(&self) -> bool {
        match (look(self.pgid), self.leader_start_time) {
            // The OS gives no other process the PID while the group exists.
            (Ok(Some(leader)), Some(start_time)) => leader.start_time == start_time,
            (Ok(_), _) => has_running_member(self.pgid).unwrap_or(true),
            (Err(_), _) => true,
        }
    }

    pub fn leader_exited(&self) -> bool {
        self.leader_start_time.is_some_and(|start_time| {
            let leader = ProcessId {
                pid: self.pgid,
                start_time,
            };
            !leader.is_alive()
        })
    }

    pub fn members(&self) -> Vec<Process> {
        let members = list_group(self.pgid).map_or_else(|_| Vec::new(), |listing| listing.members);
        members
            .into_iter()
            .filter_map(|pid| look(pid).ok()?)
            .filter(|member| member.group == Some(self.pgid))
            .collect()
    }

    /// Continues them too: a stopped process acts on a signal only then.
    pub fn signal(&self, signal: i32) -> io::Result<()> {
        if !self.is_alive() {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        // SAFETY: killpg has no memory-safety preconditions.
        let send = |signal| checked(unsafe { libc::killpg(self.pgid as libc::pid_t, signal) });
        send(signal)?;
        let _ = send(libc::SIGCONT);
        Ok(())
    }
}

fn checked(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// A member can start another and exit while this looks, and neither is seen. So
/// a group has none only when two complete listings in a row are the same and
/// nothing in them runs: what the first had started would be in the second.
fn has_running_member(pgid: u32) -> io::Result<bool> {
    let Some(group) = pid_t(pgid).filter(|&group| group > 1) else {
        return Ok(false);
    };
    let mut previous = None;
    for _ in 0..10 {
        // SAFETY: killpg has no memory-safety preconditions.
        if let Err(e) = checked(unsafe { libc::killpg(group, 0) })
            && e.raw_os_error() == Some(libc::ESRCH)
        {
            return Ok(false);
        }
        let listing = list_group(pgid)?;
        for &pid in &listing.members {
            if look(pid)?.is_some() {
                return Ok(true);
            }
        }
        let listed = listing.complete.then_some(listing.members);
        if listed.is_some() && listed == previous {
            return Ok(false);
        }
        previous = listed;
    }
    Ok(true)
}

/// With those that exited and are not waited for yet.
struct Listing {
    members: Vec<u32>,
    /// False if there may be others.
    complete: bool,
}

/// One that has not exited.
#[derive(Debug, Clone, Serialize)]
pub struct Process {
    pub pid: u32,
    pub name: String,
    #[serde(skip)]
    start_time: u64,
    #[serde(skip)]
    stopped: bool,
    /// `None`, like `group`, if macOS does not tell: it is another user's.
    #[serde(skip)]
    parent: Option<u32>,
    #[serde(skip)]
    group: Option<u32>,
}

impl fmt::Display for Process {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} `{}`", self.pid, self.name)
    }
}

pub fn list(processes: &[Process]) -> String {
    join_few(processes.iter().map(Process::to_string))
}

pub fn describe_group(pgid: u32, members: &[Process]) -> String {
    if members.is_empty() {
        format!("process group {pgid}")
    } else {
        format!("process group {pgid}: {}", list(members))
    }
}

/// What a task started, seen by looking now and then for the children of its
/// command and of those found before. Only that tells which processes are its
/// once they leave its process group and their parent exits; one whose parent
/// exits between two looks is missed.
#[derive(Default)]
pub struct Descendants {
    seen: BTreeMap<u32, Process>,
}

impl Descendants {
    pub fn look(&mut self, command: &ProcessGroup) {
        self.seen.retain(|_, seen| again(seen).is_some());
        let mut parents: Vec<(u32, Option<u64>)> = self
            .seen
            .values()
            .map(|seen| (seen.pid, Some(seen.start_time)))
            .collect();
        parents.push((command.pgid, command.leader_start_time));
        let mut visited = BTreeSet::new();
        while let Some((pid, start_time)) = parents.pop() {
            if !visited.insert(pid) {
                continue;
            }
            let found: Vec<Process> = children(pid)
                .into_iter()
                .filter_map(|child| look(child).ok()?)
                .filter(|child| child.parent == Some(pid))
                .collect();
            // Only now is it certain whose children they are.
            let parent = look(pid).ok().flatten();
            if parent.is_none_or(|parent| start_time.is_some_and(|at| at != parent.start_time)) {
                continue;
            }
            for child in found {
                parents.push((child.pid, Some(child.start_time)));
                self.seen.insert(child.pid, child);
            }
        }
    }

    pub fn outside_group(&self, pgid: u32) -> Vec<Process> {
        let is_outside = |process: &Process| process.group.is_some_and(|group| group != pgid);
        self.seen
            .values()
            .filter_map(again)
            .filter(is_outside)
            .collect()
    }
}

fn again(seen: &Process) -> Option<Process> {
    look(seen.pid)
        .ok()?
        .filter(|process| process.start_time == seen.start_time)
}

fn pid_t(pid: u32) -> Option<libc::pid_t> {
    libc::pid_t::try_from(pid).ok().filter(|&pid| pid > 0)
}

#[cfg(target_os = "macos")]
fn look(pid: u32) -> io::Result<Option<Process>> {
    let Some(asked) = pid_t(pid) else {
        return Ok(None);
    };
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the buffer is valid for writes of `size` bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            asked,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ESRCH) => Ok(None),
            Some(libc::EPERM) => look_at_another_users(pid),
            _ => Err(error),
        };
    }
    // SAFETY: the call filled it in.
    let info = unsafe { info.assume_init() };
    let name = match info.pbi_name[0] {
        0 => &info.pbi_comm[..],
        _ => &info.pbi_name[..],
    };
    let name: Vec<u8> = name
        .iter()
        .map(|&c| c as u8)
        .take_while(|&c| c != 0)
        .collect();
    Ok(Some(Process {
        pid,
        name: String::from_utf8_lossy(&name).into_owned(),
        start_time: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        stopped: info.pbi_status == libc::SSTOP,
        parent: Some(info.pbi_ppid),
        group: Some(info.pbi_pgid),
    }))
}

/// `proc_pidinfo` tells nothing of another user's process; `sysctl` does, at 40
/// times the cost.
#[cfg(target_os = "macos")]
fn look_at_another_users(pid: u32) -> io::Result<Option<Process>> {
    use std::ffi::{c_char, c_int, c_void};

    /// The start of `struct kinfo_proc`, which `libc` lacks. `ps` reads the same.
    #[repr(C)]
    #[allow(dead_code)]
    struct KinfoProc {
        p_starttime: libc::timeval,
        p_vmspace: *mut c_void,
        p_sigacts: *mut c_void,
        p_flag: c_int,
        p_stat: c_char,
    }

    let mut buffer = [0u8; 2048];
    let mut len = buffer.len();
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_PID,
        pid as c_int,
    ];
    // SAFETY: `buffer` is valid for writes of `len` bytes.
    let result = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buffer.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    match checked(result) {
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Ok(None),
        result => result?,
    }
    if len == 0 {
        return Ok(None);
    }
    if len < size_of::<KinfoProc>() {
        return Err(io::Error::other("short kinfo_proc from sysctl"));
    }
    // SAFETY: the buffer holds that much, and the read may be unaligned.
    let info: KinfoProc = unsafe { std::ptr::read_unaligned(buffer.as_ptr().cast()) };
    let status = info.p_stat as u32;
    Ok((status != libc::SZOMB).then(|| Process {
        pid,
        name: String::new(),
        start_time: info.p_starttime.tv_sec as u64 * 1_000_000 + info.p_starttime.tv_usec as u64,
        stopped: status == libc::SSTOP,
        parent: None,
        group: None,
    }))
}

/// The kernel copies them in one go. For up to half a second after the last one
/// exited it lists nobody, while the group can still be signalled.
#[cfg(target_os = "macos")]
fn list_group(pgid: u32) -> io::Result<Listing> {
    let mut members = list_pids(libc::proc_listpgrppids, pgid)?;
    members.sort_unstable();
    Ok(Listing {
        members,
        complete: true,
    })
}

#[cfg(target_os = "macos")]
fn children(pid: u32) -> Vec<u32> {
    list_pids(libc::proc_listchildpids, pid).unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn list_pids(
    list: unsafe extern "C" fn(libc::pid_t, *mut libc::c_void, libc::c_int) -> libc::c_int,
    of: u32,
) -> io::Result<Vec<u32>> {
    let Some(of) = pid_t(of) else {
        return Ok(Vec::new());
    };
    let mut pids: Vec<u32> = vec![0; 64];
    loop {
        let size = libc::c_int::try_from(size_of_val(&pids[..])).map_err(io::Error::other)?;
        // SAFETY: the buffer is valid for writes of `size` bytes, and __error
        // returns this thread's errno.
        let count = unsafe {
            // They report a failure as none found, with errno set.
            *libc::__error() = 0;
            list(of, pids.as_mut_ptr().cast(), size)
        };
        let error = io::Error::last_os_error();
        if count < 0 || (count == 0 && error.raw_os_error() != Some(0)) {
            return Err(error);
        }
        // Of PIDs, not of bytes as from `proc_listpids`.
        let count = count as usize;
        if count < pids.len() {
            pids.truncate(count);
            pids.retain(|&pid| pid > 0);
            return Ok(pids);
        }
        pids.resize(2 * count, 0);
    }
}

#[cfg(target_os = "linux")]
fn look(pid: u32) -> io::Result<Option<Process>> {
    let stat = read_stat(pid)?.filter(|stat| stat.runs);
    Ok(stat.map(|stat| stat.process))
}

#[cfg(target_os = "linux")]
struct Stat {
    process: Process,
    runs: bool,
}

#[cfg(target_os = "linux")]
fn read_stat(pid: u32) -> io::Result<Option<Stat>> {
    match std::fs::read(format!("/proc/{pid}/stat")) {
        Ok(stat) => parse_stat(pid, &stat)
            .map(Some)
            .ok_or_else(|| io::Error::other(format!("unexpected /proc/{pid}/stat format"))),
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// `41 (name) S 1 41 ...`, where the name can hold spaces and parentheses.
#[cfg(target_os = "linux")]
fn parse_stat(pid: u32, stat: &[u8]) -> Option<Stat> {
    let open = stat.iter().position(|&b| b == b'(')?;
    let close = stat.iter().rposition(|&b| b == b')')?;
    let after: Vec<&str> = std::str::from_utf8(&stat[close + 1..])
        .ok()?
        .split_ascii_whitespace()
        .collect();
    // Numbered as in proc(5), from the state, which is field 3.
    let field = |n: usize| after.get(n - 3).copied();
    let number = |n: usize| field(n)?.parse::<u64>().ok();
    let state = field(3)?;
    Some(Stat {
        process: Process {
            pid,
            name: String::from_utf8_lossy(stat.get(open + 1..close)?).into_owned(),
            start_time: number(22)?,
            stopped: state == "T",
            parent: u32::try_from(number(4)?).ok(),
            group: u32::try_from(number(5)?).ok(),
        },
        runs: match state {
            "X" | "x" => false,
            // Its main thread exited; it runs while others do.
            "Z" => number(20)? > 1,
            _ => true,
        },
    })
}

#[cfg(target_os = "linux")]
fn list_group(pgid: u32) -> io::Result<Listing> {
    let mut listing = Listing {
        members: Vec::new(),
        complete: !hides_processes(),
    };
    for entry in std::fs::read_dir("/proc")? {
        let Some(pid) = entry?.file_name().to_str().and_then(|s| s.parse().ok()) else {
            continue;
        };
        match read_stat(pid) {
            Ok(Some(stat)) if stat.process.group == Some(pgid) => listing.members.push(pid),
            Ok(Some(_)) => {}
            // It may have been a member, and may have started another.
            Ok(None) | Err(_) => listing.complete = false,
        }
    }
    // One that is there was missed, or has gone since.
    listing.complete &= !listing.members.is_empty();
    listing.members.sort_unstable();
    Ok(listing)
}

#[cfg(target_os = "linux")]
fn hides_processes() -> bool {
    static HIDES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HIDES.get_or_init(|| {
        let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
        // proc /proc proc rw,nosuid,hidepid=invisible 0 0
        let options = mounts.lines().rev().find_map(|mount| {
            let mut fields = mount.split(' ').skip(1);
            (fields.next()? == "/proc").then(|| fields.nth(1))?
        });
        options.is_none_or(|options| {
            options
                .split(',')
                .filter_map(|option| option.strip_prefix("hidepid="))
                .any(|value| !matches!(value, "0" | "off"))
        })
    })
}

#[cfg(target_os = "linux")]
fn children(pid: u32) -> Vec<u32> {
    let Ok(threads) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    threads
        .flatten()
        .filter_map(|thread| std::fs::read_to_string(thread.path().join("children")).ok())
        .flat_map(|children| {
            let children = children.split_ascii_whitespace();
            children
                .filter_map(|pid| pid.parse().ok())
                .collect::<Vec<u32>>()
        })
        .collect()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("loadmaster supports macOS and Linux only");

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn wait_until(condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_process_runs_until_it_exits_waited_for_or_not() {
        let mut sleep = Command::new("sleep").arg("30").spawn().unwrap();
        let id = ProcessId::of(sleep.id()).unwrap().unwrap();
        assert!(id.is_alive());
        sleep.kill().unwrap();
        wait_until(|| !id.is_alive());
        assert_eq!(ProcessId::of(sleep.id()).unwrap(), None);
        sleep.wait().unwrap();
        assert!(!id.is_alive());
    }

    #[test]
    fn another_process_with_its_pid_is_not_it() {
        // PID 1 is another user's.
        for pid in [std::process::id(), 1] {
            let id = ProcessId::of(pid).unwrap().unwrap();
            assert!(id.is_alive());
            let exited = ProcessId {
                start_time: id.start_time - 1,
                ..id
            };
            assert!(!exited.is_alive());
            assert!(exited.signal(0).is_err());
            let group = ProcessGroup {
                pgid: pid,
                leader_start_time: Some(exited.start_time),
            };
            assert!(group.leader_exited());
            assert!(!group.is_alive());
            let gone = group.signal(0).unwrap_err().raw_os_error();
            assert_eq!(gone, Some(libc::ESRCH));
        }
    }

    #[test]
    fn a_stopped_process_runs_until_it_exits() {
        let mut sleep = Command::new("sleep").arg("30").spawn().unwrap();
        let id = ProcessId::of(sleep.id()).unwrap().unwrap();
        for (signal, stopped) in [(libc::SIGSTOP, true), (libc::SIGCONT, false)] {
            id.signal(signal).unwrap();
            wait_until(|| id.is_stopped() == stopped);
            assert!(id.is_alive());
            #[cfg(target_os = "macos")]
            {
                let seen = look_at_another_users(id.pid).unwrap().unwrap();
                assert_eq!((seen.start_time, seen.stopped), (id.start_time, stopped));
            }
        }
        sleep.kill().unwrap();
        sleep.wait().unwrap();
    }

    #[test]
    fn a_group_is_alive_while_any_member_runs() {
        let mut leader = Command::new("sh")
            .args(["-c", "sleep 30 >/dev/null & echo $!; read _"])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let group = ProcessGroup::led_by(leader.id());
        assert!(group.is_alive() && !group.leader_exited());
        drop(leader.stdin.take());
        let sleep = std::io::read_to_string(leader.stdout.take().unwrap()).unwrap();
        leader.wait().unwrap();
        assert!(group.is_alive() && group.leader_exited());
        let unread = ProcessGroup {
            leader_start_time: None,
            ..group
        };
        assert!(unread.is_alive() && !unread.leader_exited());
        wait_until(|| list(&group.members()) == format!("{} `sleep`", sleep.trim()));

        group.signal(libc::SIGKILL).unwrap();
        wait_until(|| !group.is_alive());
        assert!(!unread.is_alive());
    }

    #[test]
    fn a_group_is_alive_while_each_member_starts_the_next_and_exits() {
        let dir = tempfile::tempdir().unwrap();
        let end = dir.path().join("end");
        let mut first = Command::new("perl")
            .args(["-e", "for (1..1000) { exit if fork } mkdir $ARGV[0]"])
            .arg(&end)
            .process_group(0)
            .spawn()
            .unwrap();
        let group = ProcessGroup::led_by(first.id());
        first.wait().unwrap();
        while group.is_alive() {}
        assert!(end.exists());
    }

    #[test]
    fn a_group_is_gone_as_soon_as_its_last_member_is_waited_for() {
        for _ in 0..50 {
            let mut only = Command::new("true");
            // Forked, as tasks are: of a spawned one macOS forgets the group at once.
            // SAFETY: it does nothing.
            unsafe { only.pre_exec(|| Ok(())) };
            let mut only = only.process_group(0).spawn().unwrap();
            let group = ProcessGroup::led_by(only.id());
            only.wait().unwrap();
            assert!(!group.is_alive());
        }
    }

    /// Its other threads keep it running, while Linux shows it as a zombie.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_whose_main_thread_exited_runs() {
        let dir = tempfile::tempdir().unwrap();
        let (source, program) = (dir.path().join("t.c"), dir.path().join("t"));
        std::fs::write(
            &source,
            "#include <pthread.h>\n#include <unistd.h>\n\
             static void *work(void *a) { (void)a; sleep(30); return 0; }\n\
             int main(void) { pthread_t t; pthread_create(&t, 0, work, 0); pthread_exit(0); }\n",
        )
        .unwrap();
        let mut cc = Command::new("cc");
        cc.arg("-pthread").arg("-o").args([&program, &source]);
        assert!(cc.status().unwrap().success());
        let mut child = Command::new(&program).spawn().unwrap();
        let id = ProcessId::of(child.id()).unwrap().unwrap();
        let stat = format!("/proc/{}/stat", child.id());
        wait_until(|| std::fs::read_to_string(&stat).unwrap().contains(") Z "));
        assert!(id.is_alive());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!id.is_alive());
    }
}
