//! The machine's CPUs, and the time they are busy.

use std::time::Duration;

/// The cores online, more than this process may use where a container limits it.
pub fn cores() -> Option<u32> {
    // SAFETY: sysconf has no memory-safety preconditions.
    let n = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    u32::try_from(n).ok().filter(|&n| n > 0)
}

pub fn load_average() -> Option<f64> {
    let mut load = [0.0; 1];
    // SAFETY: the buffer holds the one element requested.
    let n = unsafe { libc::getloadavg(load.as_mut_ptr(), 1) };
    (n == 1 && load[0].is_finite()).then_some(load[0])
}

/// Of the children of this process that it has waited for, and theirs.
pub fn time_of_children() -> Option<Duration> {
    // SAFETY: an all-zero `rusage` is a valid value to be overwritten.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: the pointer is valid for the call.
    if unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) } != 0 {
        return None;
    }
    let time = |t: libc::timeval| {
        let secs = Duration::from_secs(t.tv_sec.try_into().ok()?);
        Some(secs + Duration::from_micros(t.tv_usec.try_into().ok()?))
    };
    Some(time(usage.ru_utime)? + time(usage.ru_stime)?)
}

/// The time all CPUs together were busy and idle so far, in clock ticks. Waiting
/// for a disk is idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticks {
    busy: u64,
    idle: u64,
}

impl Ticks {
    /// The share of the time since `earlier`.
    pub fn busy_since(&self, earlier: Ticks) -> Option<f64> {
        let busy = self.busy.checked_sub(earlier.busy)? as f64;
        let idle = self.idle.checked_sub(earlier.idle)? as f64;
        (busy + idle > 0.0).then_some(busy / (busy + idle))
    }

    /// Summed here over the CPUs: the sum that macOS keeps (`host_statistics`) is
    /// brought up to date only about once a second.
    #[cfg(target_os = "macos")]
    pub fn now() -> Option<Ticks> {
        use std::sync::OnceLock;
        // Each call of mach_host_self takes another reference to the port.
        static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
        // Deprecated for the mach2 crate, which these few calls are not worth.
        #[allow(deprecated)]
        // SAFETY: mach_host_self has no preconditions.
        let host = *HOST.get_or_init(|| unsafe { libc::mach_host_self() });
        let mut cpu_count = 0;
        let mut info: libc::processor_info_array_t = std::ptr::null_mut();
        let mut count = 0;
        // SAFETY: the out-pointers are valid for the call.
        let result = unsafe {
            libc::host_processor_info(
                host,
                libc::PROCESSOR_CPU_LOAD_INFO,
                &mut cpu_count,
                &mut info,
                &mut count,
            )
        };
        if result != libc::KERN_SUCCESS || info.is_null() {
            return None;
        }
        // SAFETY: the call allocated `count` integers at `info`.
        let ticks = unsafe { std::slice::from_raw_parts(info.cast::<u32>(), count as usize) };
        let (cpus, _) = ticks.as_chunks::<{ libc::CPU_STATE_MAX as usize }>();
        let idle = cpus.iter().map(|cpu| &cpu[libc::CPU_STATE_IDLE as usize]);
        let idle: u64 = idle.copied().map(u64::from).sum();
        let all: u64 = ticks.iter().copied().map(u64::from).sum();
        let now = Ticks {
            busy: all - idle,
            idle,
        };
        // SAFETY: this frees what the call allocated, which is not used after.
        #[allow(deprecated)]
        unsafe {
            libc::vm_deallocate(
                libc::mach_task_self(),
                info as libc::vm_address_t,
                size_of_val(ticks),
            );
        }
        Some(now)
    }

    #[cfg(target_os = "linux")]
    pub fn now() -> Option<Ticks> {
        let stat = std::fs::read_to_string("/proc/stat").ok()?;
        let all = stat.lines().next()?.strip_prefix("cpu ")?;
        // user nice system idle iowait irq softirq steal, and what is in user.
        let ticks: Vec<u64> = all
            .split_ascii_whitespace()
            .take(8)
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?;
        let idle = ticks.get(3)? + ticks.get(4).unwrap_or(&0);
        Some(Ticks {
            busy: ticks.iter().sum::<u64>() - idle,
            idle,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::thread::sleep;

    #[test]
    fn a_quarter_of_a_second_is_enough_to_measure() {
        for _ in 0..4 {
            let before = Ticks::now().unwrap();
            sleep(Duration::from_millis(250));
            let after = Ticks::now().unwrap();
            let ticks = (after.busy + after.idle) - (before.busy + before.idle);
            assert!(ticks >= u64::from(cores().unwrap()) * 10, "{ticks} ticks");
            let share = after.busy_since(before).unwrap();
            assert!((0.0..=1.0).contains(&share), "{share}");
        }
    }

    #[test]
    fn a_counter_that_went_back_or_stood_still_measures_nothing() {
        let ticks = |busy, idle| Ticks { busy, idle };
        let earlier = ticks(100, 900);
        assert_eq!(ticks(130, 910).busy_since(earlier), Some(0.75));
        assert_eq!(ticks(130, 4).busy_since(earlier), None);
        assert_eq!(ticks(90, 950).busy_since(earlier), None);
        assert_eq!(earlier.busy_since(earlier), None);
    }

    #[test]
    fn the_time_of_a_childs_children_counts_once_they_are_waited_for() {
        // The one's own time, and the system's for the other.
        for work in [
            "i=0; while [ $i -lt 200000 ]; do i=$((i + 1)); done",
            "exec dd if=/dev/zero of=/dev/null bs=1048576 count=4000",
        ] {
            let before = time_of_children().unwrap();
            let status = Command::new("sh")
                .args(["-c", "sh -c \"$0\"; exit $?", work])
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
            let used = time_of_children().unwrap() - before;
            assert!(used >= Duration::from_millis(50), "{work}: {used:?}");
        }
    }
}
