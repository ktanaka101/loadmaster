use std::time::{Duration, Instant};

use super::super::{Job, JobId, JobState, Outside, PROTOCOL, Use};
use super::{Admission, Cause, decide, explain, starting};
use JobState::{Parked, Running, Waiting};

const NONE: [JobId; 0] = [];

fn waiting(weight: u32) -> Job {
    Job {
        weight,
        min_weight: weight,
        capacity: 8,
        checkout: "/a".into(),
        ..Job::default()
    }
}

fn running(cores: u32) -> Job {
    Job {
        state: Running,
        granted: Some(cores),
        ..waiting(cores)
    }
}

fn parked(weight: u32) -> Job {
    Job {
        state: Parked,
        ..waiting(weight)
    }
}

fn on(capacity: u32) -> impl Fn(Job) -> Job {
    move |job| Job { capacity, ..job }
}

fn from(min_weight: u32, job: Job) -> Job {
    Job { min_weight, ..job }
}

fn with(uses: Vec<Use>, job: Job) -> Job {
    let uses = [job.uses, uses].concat();
    Job { uses, ..job }
}

fn some(name: &str, amount: u32, capacity: u32) -> Vec<Use> {
    vec![Use {
        name: name.into(),
        amount,
        capacity: Some(capacity),
        per_checkout: None,
    }]
}

fn browser() -> Vec<Use> {
    some("browser", 1, 1)
}

/// Two on the machine, one in each checkout.
fn db() -> Vec<Use> {
    let mut db = some("db", 1, 2);
    db[0].per_checkout = Some(1);
    db
}

fn line(jobs: impl IntoIterator<Item = Job>) -> Vec<Job> {
    let number = |(id, job)| Job {
        id,
        task: format!("t{id}"),
        ..job
    };
    (1..).zip(jobs).map(number).collect()
}

/// What starts, as each job decides it for itself too.
fn starts_with(jobs: &[Job], outside: Option<Outside>) -> Vec<(JobId, u32)> {
    let admissions = explain(jobs, outside);
    for (&id, admission) in &admissions {
        let decided = decide(jobs, id, outside);
        assert_eq!(decided.as_ref(), Some(admission), "{jobs:#?}");
    }
    let start = |job: &Job| match admissions.get(&job.id)? {
        Admission::Admitted { cores } => Some((job.id, *cores)),
        Admission::Waiting(_) => None,
    };
    let could = jobs
        .iter()
        .filter(|job| job.state == Waiting && !job.measure_only);
    let starts = starting(jobs, outside);
    assert_eq!(starts, could.filter_map(start).collect::<Vec<_>>());
    starts
}

fn starts(jobs: impl IntoIterator<Item = Job>) -> Vec<JobId> {
    let starts = starts_with(&line(jobs), None);
    starts.into_iter().map(|(id, _)| id).collect()
}

#[test]
fn a_job_starts_ahead_of_one_it_cannot_delay() {
    // Job 3 starts once one of the others has ended: 3 + 4 are in use then.
    let behind = |weight| starts([running(3), running(3), waiting(4), waiting(weight)]);
    assert_eq!(behind(2), NONE);
    assert_eq!(behind(1), [4]);
    // Nothing that waits for the browser too runs beside job 2.
    let units = [(); 3].map(|()| with(browser(), waiting(4)));
    let capture = with(browser(), running(4));
    assert_eq!(
        starts([capture].into_iter().chain(units).chain([waiting(4)])),
        [5]
    );
    // Job 2 may still run when job 3 starts.
    assert_eq!(
        starts([
            with(browser(), running(1)),
            running(3),
            with(browser(), waiting(4)),
            waiting(2)
        ]),
        NONE
    );
}

#[test]
fn what_can_run_beside_a_start_counts() {
    // Of `mem`, jobs 2 and 4 need more than there is: only one of them runs
    // beside job 3.
    let behind = |weight| {
        starts([
            with(browser(), running(1)),
            with(some("mem", 6, 6), running(2)),
            with(browser(), waiting(4)),
            with(some("mem", 1, 6), parked(1)),
            waiting(weight),
        ])
    };
    assert_eq!(behind(2), [5]);
    assert_eq!(behind(3), NONE);
    // Job 1 got in line on a machine of 4 cores: job 2 starts once it ended.
    assert_eq!(starts([on(4)(running(3)), waiting(2), waiting(1)]), [3]);
}

#[test]
fn a_job_that_may_start_with_fewer_cores_does_and_counts_at_its_weight() {
    let on_12 = |jobs: [Job; 4]| starts_with(&line(jobs.map(on(12))), None);
    assert_eq!(
        on_12([running(5), running(5), from(1, waiting(4)), waiting(2)]),
        [(3, 2)]
    );
    assert_eq!(
        on_12([running(5), running(5), waiting(4), waiting(2)]),
        [(4, 2)]
    );
    // Once job 2 is done, job 3 may start with 2 cores beside job 1.
    let r = |job| with(some("r", 1, 1), job);
    assert_eq!(
        starts([
            running(6),
            r(running(1)),
            r(from(1, waiting(4))),
            waiting(1)
        ]),
        NONE
    );
    // Job 3 may start beside job 2, so job 4 leaves room for both.
    let on_5 = [
        r(running(1)),
        r(waiting(3)),
        from(1, waiting(3)),
        waiting(1),
    ];
    assert_eq!(starts(on_5.map(on(5))), [3]);
}

#[test]
fn of_limits_that_differ_the_smallest_binds() {
    let r = |amount, capacity, job| with(some("r", amount, capacity), job);
    assert_eq!(
        starts([
            r(4, 10, waiting(1)),
            r(4, 10, waiting(1)),
            r(3, 7, waiting(1))
        ]),
        [1, 2]
    );
    // The limit of a job ahead binds its own start, and only that.
    let behind = |weight| {
        starts([
            on(12)(with(browser(), running(7))),
            on(8)(with(browser(), waiting(4))),
            on(12)(waiting(weight)),
        ])
    };
    assert_eq!(behind(4), [3]);
    assert_eq!(behind(5), NONE);
    // Jobs 2 and 3 run beside job 5, whatever the limit of job 4.
    assert_eq!(
        starts([
            with(browser(), running(1)),
            r(3, 6, running(2)),
            r(3, 6, running(2)),
            r(1, 1, parked(1)),
            with(browser(), waiting(4)),
            waiting(1),
        ]),
        NONE
    );
    // An amount above it is all of it.
    assert_eq!(starts([r(10, 6, waiting(1)), r(1, 6, waiting(1))]), [1]);
    // A job that knows of none counts for the others.
    let unlimited = |amount, job| {
        let mut job = r(amount, 1, job);
        job.uses[0].capacity = None;
        job
    };
    assert_eq!(
        starts([unlimited(1, running(1)), r(1, 1, waiting(1))]),
        NONE
    );
    assert_eq!(
        starts([unlimited(100, running(1)), unlimited(100, waiting(1))]),
        [2]
    );
}

#[test]
fn a_limit_per_checkout_counts_the_jobs_of_that_checkout() {
    let of = |checkout: &str, job| Job {
        checkout: checkout.into(),
        ..with(db(), job)
    };
    assert_eq!(starts([of("/a", running(2)), of("/b", waiting(2))]), [2]);
    // Job 2 starts once job 1 has ended, and takes the `db` that it frees.
    assert_eq!(
        starts([
            of("/a", running(2)),
            of("/a", waiting(2)),
            of("/b", waiting(2))
        ]),
        [3]
    );
    let no_limit_there = with(some("db", 1, 2), waiting(1));
    assert_eq!(starts([of("/a", running(1)), no_limit_there]), NONE);
}

#[test]
fn a_measure_only_job_counts_wherever_it_runs() {
    let measured = |job| Job {
        measure_only: true,
        ..job
    };
    let behind = |last| {
        starts([
            with(browser(), running(1)),
            with(browser(), waiting(4)),
            waiting(1),
            last,
        ])
    };
    assert_eq!(behind(waiting(1)), [3, 4]);
    // It may still run when job 2 starts.
    assert_eq!(behind(measured(running(4))), NONE);
    // It starts by itself, whatever runs.
    let jobs = line([running(8), measured(waiting(1))]);
    assert_eq!(starts_with(&jobs, None), []);
    assert_eq!(
        decide(&jobs, 2, None),
        Some(Admission::Admitted { cores: 1 })
    );
}

#[test]
fn cpu_busy_outside_leaves_a_job_fewer_cores_but_the_first_one_always_starts() {
    let start = |busy, jobs: [Job; 2]| {
        let adapting = jobs.map(|job| Job {
            adapt_cpu: true,
            ..job
        });
        starts_with(&line(adapting), Some(Outside { busy, cores: 14 }))
    };
    assert_eq!(start(10.2, [from(1, waiting(8)), waiting(1)]), [(1, 4)]);
    assert_eq!(start(10.2, [waiting(8), waiting(1)]), [(1, 8)]);
    // A running one keeps what it started with.
    assert_eq!(start(10.2, [running(4), waiting(1)]), []);
    assert_eq!(start(6.0, [running(4), waiting(4)]), [(2, 4)]);
    assert_eq!(start(6.0, [running(4), waiting(5)]), []);
    // One that is not back yet may find it gone.
    assert_eq!(start(10.2, [from(1, parked(8)), waiting(1)]), []);
}

#[test]
fn the_jobs_beside_a_start_are_named_only_if_they_could_all_run_there() {
    let named = |amounts: [(u32, u32); 2]| {
        let [second, third] = amounts.map(|(r, limit)| with(some("r", r, limit), parked(2)));
        let jobs = line([parked(4), second, third, waiting(2)]);
        let Some(Admission::Waiting(wait)) = decide(&jobs, 4, None) else {
            panic!("it starts");
        };
        let Cause::BesideStart { start, beside } = &wait.short[0].cause else {
            panic!("{wait:?}");
        };
        assert_eq!((start.id, wait.short[0].used), (1, 8));
        let ids = |jobs: &Vec<_>| jobs.iter().map(|job: &super::JobRef| job.id).collect();
        beside.as_ref().map(ids)
    };
    assert_eq!(named([(3, 6), (3, 6)]), Some(vec![2, 3]));
    // Too much room to work out that they do not fit together,
    assert_eq!(named([(60, 100), (60, 100)]), None);
    // and limits that differ.
    assert_eq!(named([(1, 1), (3, 6)]), None);
}

#[test]
fn as_much_is_worked_out_exactly_as_the_protocol_says() {
    // Only one of jobs 2 and 3 can run beside job 1, and only one of 4 and 5: that
    // leaves job 6 what it needs of `s`, if it is worked out.
    let is_worked_out = |[r, s]: [u32; 2]| {
        let pair = |name, limit| [(); 2].map(|()| with(some(name, 40, limit), parked(1)));
        let ahead = [parked(1)]
            .into_iter()
            .chain(pair("r", r))
            .chain(pair("s", s));
        starts(ahead.chain([with(some("s", s - 40, s), waiting(1))])) == [6]
    };
    // Room for all of `r`, and up to 64 of `s`.
    assert!(is_worked_out([80, 64]));
    assert!(!is_worked_out([80, 65]));
    // Of both as long as that makes up to 4096 combinations, the least room first.
    assert!(is_worked_out([63, 63]));
    assert!(!is_worked_out([63, 64]));
    assert!(is_worked_out([64, 63]));
}

/// xorshift64*
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u32) -> u32 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) % u64::from(n)) as u32
    }

    fn one_in(&mut self, n: u32) -> bool {
        self.below(n) == 0
    }

    fn pick<T: Clone>(&mut self, of: &[T]) -> T {
        of[self.below(of.len() as u32) as usize].clone()
    }
}

/// With limits that all jobs agree on, or some that they do not.
fn any_job(rng: &mut Rng, agreed: bool) -> Job {
    let capacity = if agreed { 8 } else { rng.pick(&[6, 8, 8, 8]) };
    let weight = rng.pick(&[1, 1, 2, 3, 4, 5, 8]).min(capacity);
    let mut uses = Vec::new();
    for kind in [db(), some("mem", 1 + rng.below(6), 6), browser()] {
        if rng.one_in(3) {
            uses.extend(kind);
        }
    }
    if !agreed {
        for used in &mut uses {
            used.capacity = rng.pick(&[used.capacity, used.capacity, None, Some(2)]);
            used.per_checkout = used.per_checkout.filter(|_| !rng.one_in(3));
        }
    }
    Job {
        weight,
        min_weight: if rng.one_in(2) {
            1 + rng.below(weight)
        } else {
            weight
        },
        uses,
        checkout: rng.pick(&["/a", "/b"]).into(),
        capacity,
        adapt_cpu: !rng.one_in(3),
        ..Job::default()
    }
}

/// Of jobs in any state, whether or not a queue can get there.
fn any_line(rng: &mut Rng, agreed: bool) -> Vec<Job> {
    let jobs = 1 + rng.below(8);
    let job = |_| {
        let job = any_job(rng, agreed);
        let state = rng.pick(&[Waiting, Waiting, Parked, Running]);
        Job {
            state,
            granted: (state == Running).then(|| 1 + rng.below(job.weight)),
            measure_only: rng.one_in(8),
            ..job
        }
    };
    line((0..jobs).map(job))
}

fn scaled(by: u32, job: Job) -> Job {
    let uses = job.uses.into_iter().map(|used| Use {
        amount: by * used.amount,
        capacity: used.capacity.map(|limit| by * limit),
        ..used
    });
    Job {
        weight: by * job.weight,
        min_weight: by * job.min_weight,
        granted: job.granted.map(|cores| by * cores),
        capacity: by * job.capacity,
        uses: uses.collect(),
        ..job
    }
}

/// Versions that share a queue must start the same jobs: 0.15 to 0.17 start as many in
/// these lines, with as many cores. A change here needs another `PROTOCOL`.
#[test]
fn what_starts_is_what_the_protocol_says() {
    let mut rng = Rng(0x0123_4567_89AB_CDEF);
    let (mut started, mut with_cores) = (0, 0);
    for _ in 0..4_000 {
        // The more room, the less of it is worked out exactly.
        let by = rng.pick(&[1, 4, 16]);
        let jobs = any_line(&mut rng, false).into_iter();
        let jobs: Vec<Job> = jobs.map(|job| scaled(by, job)).collect();
        let outside = rng.one_in(2).then(|| Outside {
            busy: f64::from(rng.below(15 * by)),
            cores: 14 * by,
        });
        for (_, cores) in starts_with(&jobs, outside) {
            started += 1;
            with_cores += cores;
        }
    }
    assert_eq!((PROTOCOL, started, with_cores), (2, 2_880, 56_749));
}

/// Whether the jobs can run at once with these cores, by the smallest limits
/// that any of them got in line with.
fn fit(jobs: &[(&Job, u32)]) -> bool {
    fn within(amounts: &[(u32, Option<u32>)]) -> bool {
        let limits = amounts.iter().filter_map(|&(_, limit)| limit);
        let used = amounts
            .iter()
            .map(|&(amount, limit)| amount.min(limit.unwrap_or(amount)));
        limits.min().is_none_or(|limit| used.sum::<u32>() <= limit)
    }
    let cores: Vec<_> = jobs
        .iter()
        .map(|&(job, cores)| (cores, Some(job.capacity)))
        .collect();
    let uses = || {
        jobs.iter()
            .flat_map(|(job, _)| job.uses.iter().map(|used| (*job, used)))
    };
    within(&cores)
        && uses().all(|(job, used)| {
            let same = || uses().filter(|(_, other)| other.name == used.name);
            let machine: Vec<_> = same().map(|(_, u)| (u.amount, u.capacity)).collect();
            let checkout: Vec<_> = same()
                .filter(|(other, _)| other.checkout == job.checkout)
                .map(|(_, u)| (u.amount, u.per_checkout))
                .collect();
            within(&machine) && within(&checkout)
        })
}

fn all_running<'a>(jobs: impl IntoIterator<Item = &'a Job>) -> Vec<(&'a Job, u32)> {
    jobs.into_iter()
        .filter(|job| job.state == Running)
        .map(|job| (job, job.cores()))
        .collect()
}

/// Every set of the jobs ahead that can run beside one of them as it starts
/// may be what runs then, and may hold as much as it can get.
fn may_start_with(ahead: &[&Job], job: &Job, cores: u32) -> bool {
    let mut now = all_running(ahead.iter().copied());
    now.push((job, cores));
    fit(&now)
        && (0_u32..1 << ahead.len()).all(|set| {
            let set = || {
                (0..ahead.len())
                    .filter(move |i| set >> i & 1 == 1)
                    .map(|i| ahead[i])
            };
            let held = |job: &Job, cores| {
                if job.state == Running {
                    job.cores()
                } else {
                    cores
                }
            };
            let least: Vec<_> = set()
                .map(|job| (job, held(job, job.least_cores())))
                .collect();
            let mut most: Vec<_> = set()
                .map(|job| (job, held(job, job.most_cores())))
                .collect();
            most.push((job, cores));
            set().all(|job| job.state == Running) || !fit(&least) || fit(&most)
        })
}

#[test]
fn every_job_starts_as_soon_as_that_is_safe_with_all_it_safely_can() {
    let mut rng = Rng(0x5EED_1234_0000_0002);
    let mut lines = 0;
    while lines < 1_000 {
        let mut jobs = any_line(&mut rng, true);
        let starts = starts_with(&jobs, None);
        let mut safe = Vec::new();
        for i in 0..jobs.len() {
            let job = &jobs[i];
            if job.state != Waiting || job.measure_only {
                continue;
            }
            let ahead = jobs.iter().enumerate();
            let ahead = ahead.filter(|(at, other)| *at < i || other.runs_measured());
            let ahead: Vec<&Job> = ahead.map(|(_, other)| other).collect();
            let most = (job.least_cores()..=job.most_cores())
                .rev()
                .find(|&cores| may_start_with(&ahead, job, cores));
            if let Some(cores) = most {
                safe.push((job.id, cores));
                jobs[i].state = Running;
                jobs[i].granted = Some(cores);
            }
        }
        // No queue comes to a line where these would run together otherwise.
        if fit(&all_running(&jobs)) {
            assert_eq!(starts, safe, "{jobs:#?}");
            lines += 1;
        }
    }
}

/// A job, and what it does in time, in steps.
#[derive(Clone)]
struct Arrival {
    at: u32,
    runs_for: u32,
    job: Job,
    /// It gives up waiting at a time, and at another it is back, or it leaves.
    gives_up: Option<(u32, u32, bool)>,
}

fn arrivals(rng: &mut Rng, by: u32) -> Vec<Arrival> {
    let mut at = 0;
    let arrival = |_| {
        at += rng.below(3);
        let gives_up = rng.one_in(4).then(|| {
            let from = at + rng.below(4);
            (from, from + rng.below(6), !rng.one_in(3))
        });
        Arrival {
            at,
            runs_for: 1 + rng.below(8),
            job: scaled(by, any_job(rng, false)),
            gives_up,
        }
    };
    (0..12).map(arrival).collect()
}

/// When each job starts and with how many cores (`None` for one that leaves),
/// while what `outside` says for the time is busy.
fn simulate(
    arrivals: &[Arrival],
    outside: impl Fn(u32) -> Option<Outside>,
) -> Vec<Option<(u32, u32)>> {
    let mut started = vec![None; arrivals.len()];
    let mut jobs: Vec<Job> = Vec::new();
    let mut now = 0;
    while now <= arrivals.last().unwrap().at || !jobs.is_empty() {
        assert!(now < 1_000, "stalled: {jobs:#?}");
        jobs.retain_mut(|job| {
            let i = job.id as usize - 1;
            if let Some((at, _)) = started[i] {
                return at + arrivals[i].runs_for > now;
            }
            if let Some((from, to, is_back)) = arrivals[i].gives_up {
                job.state = if (from..to).contains(&now) {
                    Parked
                } else {
                    Waiting
                };
                return now < to || is_back;
            }
            true
        });
        let new = (1..).zip(arrivals).filter(|(_, arrival)| arrival.at == now);
        jobs.extend(new.map(|(id, arrival)| Job {
            id,
            ..arrival.job.clone()
        }));
        for (id, cores) in starting(&jobs, outside(now)) {
            let job = jobs.iter_mut().find(|job| job.id == id).unwrap();
            job.state = Running;
            job.granted = Some(cores);
            started[id as usize - 1] = Some((now, cores));
        }
        assert_eq!(starting(&jobs, outside(now)), [], "not in one go");
        assert!(fit(&all_running(&jobs)), "beyond a limit: {jobs:#?}");
        now += 1;
    }
    started
}

#[test]
fn no_job_is_delayed_by_those_behind_it() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for round in 0..400 {
        // Of some, too much to work out every combination.
        let arrivals = arrivals(&mut rng, if round % 4 == 0 { 10 } else { 1 });
        let busy: Vec<f64> = (0..20).map(|_| f64::from(rng.below(15))).collect();
        let outside = |now: u32| {
            (round % 2 == 0).then(|| Outside {
                busy: busy[now as usize / 3 % busy.len()],
                cores: 14,
            })
        };
        let all = simulate(&arrivals, outside);
        for k in 0..arrivals.len() {
            let alone = simulate(&arrivals[..=k], outside);
            assert_eq!(alone[k], all[k], "round {round}, job {}", k + 1);
        }
    }
}

#[test]
fn a_long_line_is_judged_in_little_time() {
    let lines = [
        // Each uses a resource of its own.
        line((1..=28).map(|i| with(some(&format!("r{i}"), 1, 1), on(32)(waiting(1))))),
        // The room beside a start grows with every job.
        line((1..=200).map(|i| match i {
            ..=100 => parked(1),
            _ => with(some("r", 1, i), waiting(1)),
        })),
        line([running(1), waiting(1_000_000), waiting(1)].map(on(1_000_000))),
    ];
    for line in lines {
        let from = Instant::now();
        explain(&line, None);
        let took = from.elapsed();
        assert!(took < Duration::from_secs(2), "{took:?}: {line:#?}");
    }
    // `tune` asks only what starts, for every check there was.
    let checkout = |i| Job {
        checkout: format!("/{i}").into(),
        ..with(db(), waiting(1))
    };
    let full = line([running(8)].into_iter().chain((1..=400).map(checkout)));
    let from = Instant::now();
    assert_eq!(starting(&full, None), []);
    let took = from.elapsed();
    assert!(took < Duration::from_secs(2), "{took:?}");
}
