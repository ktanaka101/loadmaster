use super::*;

pub struct Fixture {
    dir: tempfile::TempDir,
    pub queue: Queue,
}

pub fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path()).unwrap();
    Fixture { dir, queue }
}

impl Fixture {
    pub fn enqueue(&self, job: &Job) -> Ticket<'_> {
        self.queue.enqueue(job, me()).unwrap()
    }

    /// As another process, or time, would.
    fn change(&self, id: JobId, columns: &str) {
        let sql = format!("UPDATE jobs SET {columns} WHERE job_id = {id}");
        self.queue.conn.execute(&sql, []).unwrap();
    }

    fn jobs(&self) -> Vec<Job> {
        self.queue.snapshot().unwrap().jobs
    }
}

fn me() -> ProcessId {
    ProcessId::current().unwrap()
}

pub fn job(task: &str, weight: u32) -> Job {
    Job {
        task: task.to_owned(),
        weight,
        min_weight: weight,
        capacity: 8,
        dir: "/repo".into(),
        checkout: "/repo".into(),
        enqueued_at: time::now(),
        stop_signal: libc::SIGTERM,
        ..Job::default()
    }
}

/// A process group that ends when dropped.
struct Group {
    leader: std::process::Child,
}

impl Group {
    fn start() -> Group {
        use std::os::unix::process::CommandExt;
        let mut sleep = std::process::Command::new("sleep");
        let leader = sleep.arg("30").process_group(0).spawn().unwrap();
        Group { leader }
    }

    fn of(&self) -> ProcessGroup {
        let pgid = self.leader.id();
        ProcessGroup {
            pgid,
            leader_start_time: ProcessId::of(pgid).unwrap().map(|leader| leader.start_time),
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.leader.kill().unwrap();
        self.leader.wait().unwrap();
    }
}

#[test]
fn a_poll_starts_every_job_whose_turn_has_come() {
    let f = fixture();
    let mut first = f.enqueue(&job("first", 4));
    let second = f.enqueue(&job("second", 2));
    let third = f.enqueue(&job("third", 4));
    assert_eq!(
        second.try_admit().unwrap(),
        Admission::Admitted { cores: 2 }
    );
    assert_eq!(cores_in_use(&f.jobs()), 6);
    // It gives up just then, but runs instead.
    assert_eq!(first.park().unwrap(), Some(4));
    assert_eq!(first.try_admit().unwrap(), Admission::Admitted { cores: 4 });
    assert!(matches!(third.try_admit().unwrap(), Admission::Waiting(_)));
    drop(first);
    assert_eq!(third.try_admit().unwrap(), Admission::Admitted { cores: 4 });
}

#[test]
fn a_poll_sees_what_other_processes_change() {
    let f = fixture();
    let other = Queue::open(f.dir.path()).unwrap();
    let running = other.enqueue(&job("test", 8), me()).unwrap();
    running.try_admit().unwrap();
    let next = f.enqueue(&job("lint", 1));
    for _ in 0..2 {
        assert!(matches!(next.try_admit().unwrap(), Admission::Waiting(_)));
    }
    drop(running);
    assert_eq!(next.try_admit().unwrap(), Admission::Admitted { cores: 1 });
}

#[test]
fn a_poll_sees_that_the_cpu_is_free_again() {
    let f = fixture();
    let on_1_000 = |weight| Job {
        capacity: 1_000,
        adapt_cpu: true,
        ..job("test", weight)
    };
    let running = f.enqueue(&on_1_000(1));
    running.admit_now().unwrap();
    let next = f.enqueue(&on_1_000(200));
    // Half of it still counts once it is measured again, 3 s after this.
    f.queue
        .conn
        .execute(
            "INSERT INTO cpu (id, at, cores, outside) VALUES (1, ?1, 1000, 900.0)",
            [time::now() - 1_000],
        )
        .unwrap();
    assert!(matches!(next.try_admit().unwrap(), Admission::Waiting(_)));
    std::thread::sleep(Duration::from_secs(2));
    let starts = Admission::Admitted { cores: 200 };
    assert_eq!(next.try_admit().unwrap(), starts);
}

#[test]
fn a_measure_only_job_starts_whatever_the_line() {
    let f = fixture();
    let _ahead = f.enqueue(&job("e2e", 8));
    assert_eq!(f.enqueue(&job("test", 8)).admit_now().unwrap(), 8);
}

#[test]
fn a_job_is_in_the_queue_for_as_long_as_someone_holds_it() {
    let group = Group::start();
    let alive = group.of();
    let gone = Group::start().of();
    let killed = "owner_start = owner_start + 1";
    let long_ago = format!("parked_at = parked_at - {PARK_TTL}");
    let handed_over = "owner_pid = NULL, owner_start = NULL";
    // What becomes of it, whether it stays, and what is logged of its run.
    for (state, child, change, stays, started) in [
        ("waiting", None, "", true, None),
        ("waiting", None, killed, false, Some(false)),
        ("running", Some(alive), killed, true, None),
        ("running", Some(gone), killed, false, Some(true)),
        // Its task never ran.
        ("running", None, killed, false, Some(false)),
        ("running", Some(alive), handed_over, true, None),
        ("running", Some(gone), handed_over, false, None),
        ("parked", None, "", true, None),
        ("parked", None, &*long_ago, false, None),
    ] {
        let case = format!("{state}, {child:?}, {change}");
        let f = fixture();
        let mut ticket = f.enqueue(&job("test", 4));
        match state {
            "running" => _ = ticket.try_admit().unwrap(),
            "parked" => _ = ticket.park().unwrap(),
            _ => {}
        }
        if let Some(child) = child {
            f.queue.record_child(ticket.id, child).unwrap();
        }
        if !change.is_empty() {
            f.change(ticket.id, change);
        }
        std::mem::forget(ticket);

        let snapshot = f.queue.snapshot().unwrap();
        assert_eq!(snapshot.jobs.len(), usize::from(stays), "{case}");
        assert_eq!(snapshot.reaped.len(), usize::from(!stays), "{case}");
        f.jobs();
        let log = fs::read_to_string(history::path(f.dir.path())).unwrap_or_default();
        let logged: Vec<Record> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(logged.len(), usize::from(started.is_some()), "{case}");
        for record in logged {
            assert_eq!(
                (record.outcome, record.started),
                (Outcome::Lost, started),
                "{case}"
            );
        }
    }
}

#[test]
fn a_parked_place_is_for_a_run_of_the_same_command_with_the_same_demands() {
    let f = fixture();
    let db = |amount| Use {
        name: "db".into(),
        amount,
        capacity: Some(2),
        per_checkout: None,
    };
    let parked = Job {
        min_weight: 2,
        uses: vec![db(1)],
        ..job("e2e", 4)
    };
    let mut tickets = [(); 2].map(|()| f.enqueue(&parked));
    for ticket in &mut tickets {
        ticket.park().unwrap();
    }
    let changes: [fn(&mut Job); 9] = [
        |job| job.task = "test".into(),
        |job| job.args = vec!["--ui".into()],
        |job| job.dir = "/repo/web".into(),
        |job| job.checkout = "/other".into(),
        |job| job.weight = 3,
        |job| job.min_weight = 1,
        |job| job.capacity = 6,
        |job| job.uses[0].amount = 2,
        |job| job.adapt_cpu = true,
    ];
    for (i, change) in changes.iter().enumerate() {
        let mut other = parked.clone();
        change(&mut other);
        assert!(!f.enqueue(&other).resumed, "change {i}");
    }
    let again = Job {
        enqueued_at: parked.enqueued_at + 1,
        measure_only: true,
        stop_signal: libc::SIGINT,
        ..parked.clone()
    };
    let resumed = f.enqueue(&again);
    assert!(resumed.resumed);
    let first = f.jobs().remove(0);
    let expected = Job {
        id: tickets[0].id,
        owner: Some(me()),
        enqueued_at: parked.enqueued_at,
        state_since: first.state_since,
        ..again
    };
    assert_eq!((resumed.id, first), (tickets[0].id, expected));
}

#[test]
fn an_id_is_never_used_again() {
    let f = fixture();
    let first = f.enqueue(&job("test", 1)).id;
    assert!(f.jobs().is_empty());
    assert!(f.enqueue(&job("test", 1)).id > first);
}

#[test]
fn a_stop_is_asked_of_a_job_once_and_a_kill_after_it() {
    let f = fixture();
    let ticket = f.enqueue(&job("test", 4));
    let asked = |kill| {
        f.queue.stop(ticket.id, kill).unwrap().unwrap();
        ticket.cancel_requested().unwrap()
    };
    assert_eq!(ticket.cancel_requested().unwrap(), None);
    assert_eq!(asked(false), Some(false));
    assert_eq!(asked(false), None);
    assert_eq!(asked(true), Some(true));
    assert_eq!(asked(false), None);
    assert_eq!(f.queue.stop(ticket.id + 1, false).unwrap(), None);
}

#[test]
fn a_queue_that_another_process_is_making_opens_once_it_is_made() {
    // Before the other has changed the journal mode, and after.
    for mode in ["DELETE", "WAL"] {
        let dir = tempfile::tempdir().unwrap();
        let other = Connection::open(dir.path().join(QUEUE_DB_FILE)).unwrap();
        other
            .pragma_update_and_check(None, "journal_mode", mode, |_| Ok(()))
            .unwrap();
        other
            .execute_batch(&format!("BEGIN IMMEDIATE; {SCHEMA}"))
            .unwrap();
        std::thread::scope(|threads| {
            let opened = threads.spawn(|| Queue::open(dir.path())?.snapshot());
            std::thread::sleep(Duration::from_millis(300));
            assert!(!opened.is_finished(), "{mode}");
            other.execute_batch("COMMIT").unwrap();
            assert_eq!(opened.join().unwrap().unwrap().jobs, []);
        });
    }
}

#[test]
fn a_queue_of_another_layout_or_protocol_is_refused_and_left_alone() {
    let f = fixture();
    let ticket = f.enqueue(&job("test", 1));
    for (whose, change, back) in [
        (
            "a later loadmaster",
            "UPDATE protocol SET version = 3",
            "UPDATE protocol SET version = 2",
        ),
        (
            "a later loadmaster",
            "PRAGMA user_version = 4",
            "PRAGMA user_version = 3",
        ),
        // Layout 1 had no table for the protocol.
        (
            "loadmaster 0.14 or before",
            "ALTER TABLE protocol RENAME TO p; PRAGMA user_version = 1",
            "ALTER TABLE p RENAME TO protocol; PRAGMA user_version = 3",
        ),
    ] {
        let refused = |result: Result<()>| {
            let error = result.unwrap_err().to_string();
            assert!(error.contains(whose), "{change}: {error}");
        };
        f.queue.conn.execute_batch(change).unwrap();
        let since = Queue::open(f.dir.path()).unwrap();
        refused(since.enqueue(&job("lint", 1), me()).map(drop));
        // One that had it open before.
        refused(ticket.try_admit().map(drop));
        f.queue.conn.execute_batch(back).unwrap();
        assert_eq!(f.jobs().len(), 1);
    }
}

/// What 0.15 to 0.17 do in the queue that they share with this version: a
/// change that breaks one of these needs another [`LAYOUT`] or [`PROTOCOL`].
#[test]
fn versions_since_0_15_share_the_queue() {
    let f = fixture();
    let other = Connection::open(f.dir.path().join(QUEUE_DB_FILE)).unwrap();
    let first = || f.jobs().remove(0);
    let mut since = 0;
    // The database notes when, whoever changes the state.
    let mut entered_a_state = || {
        let now = first().state_since.unwrap();
        assert!(now > since, "{now} after {since}");
        since = now;
        std::thread::sleep(Duration::from_millis(5));
    };
    other
        .execute(
            "INSERT INTO jobs (task, weight, state, dir, args, command, owner_pid, owner_start,
                               enqueued_at, capacity, measure_only, checkout, uses, adapt_cpu,
                               stop_signal, min_weight)
             VALUES ('t', 4, 'waiting', x'2f72', '[\"a\"]', 't a', ?1, ?2, 1000, 8, 0, x'2f72',
                     '[{\"name\":\"db\",\"amount\":1,\"capacity\":2}]', 0, 15, 2)",
            params![me().pid, me().start_time],
        )
        .unwrap();
    entered_a_state();
    let db = Use {
        name: "db".into(),
        amount: 1,
        capacity: Some(2),
        per_checkout: None,
    };
    let waits = Job {
        id: 1,
        task: "t".into(),
        weight: 4,
        min_weight: 2,
        dir: "/r".into(),
        args: vec!["a".into()],
        checkout: "/r".into(),
        owner: Some(me()),
        enqueued_at: 1000,
        state_since: first().state_since,
        capacity: 8,
        uses: vec![db],
        stop_signal: 15,
        ..Job::default()
    };
    assert_eq!(first(), waits);

    let mine = f.enqueue(&job("mine", 1));
    assert_eq!(mine.id, 2);
    mine.try_admit().unwrap();
    assert_eq!(first().granted, Some(4));
    entered_a_state();

    other
        .execute("INSERT INTO cancel_requests (job, kill) VALUES (2, 0)", [])
        .unwrap();
    assert_eq!(mine.cancel_requested().unwrap(), Some(false));

    other
        .execute(
            "UPDATE jobs SET child_pgid = ?1, child_start = ?2, owner_pid = NULL,
                             owner_start = NULL
             WHERE rowid = 1",
            params![me().pid, me().start_time],
        )
        .unwrap();
    entered_a_state();
    assert!(first().is_orphaned());
    other
        .execute("DELETE FROM jobs WHERE rowid = 1", [])
        .unwrap();
    assert_eq!(first().id, 2);
}
