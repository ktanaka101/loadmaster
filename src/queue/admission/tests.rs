use std::time::{Duration, Instant};

use super::super::{Job, JobId, JobState, Outside, Use};
use super::{decide, explain, starting};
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

fn some(name: &str, amount: u32, capacity: u32) -> Use {
    Use {
        name: name.into(),
        amount,
        capacity: Some(capacity),
        per_checkout: None,
    }
}

fn browser() -> Vec<Use> {
    vec![some("browser", 1, 1)]
}

/// Two on the machine, one in each checkout.
fn db() -> Vec<Use> {
    vec![Use {
        per_checkout: Some(1),
        ..some("db", 1, 2)
    }]
}

fn line(jobs: impl IntoIterator<Item = Job>) -> Vec<Job> {
    let number = |(id, job)| Job {
        id,
        task: format!("t{id}"),
        ..job
    };
    (1..).zip(jobs).map(number).collect()
}

fn starts(jobs: impl IntoIterator<Item = Job>) -> Vec<JobId> {
    let starts = starting(&line(jobs), None);
    starts.into_iter().map(|(id, _)| id).collect()
}

fn on(capacity: u32) -> impl Fn(Job) -> Job {
    move |job| Job { capacity, ..job }
}

#[test]
fn a_job_starts_ahead_of_one_it_cannot_delay() {
    // Job 3 starts once one of the others has ended: 3 + 4 are in use then.
    assert_eq!(
        starts([running(3), running(3), waiting(4), waiting(2)]),
        NONE
    );
    assert_eq!(
        starts([running(3), running(3), waiting(4), waiting(1)]),
        [4]
    );
    let with = |uses: Vec<Use>, job| Job { uses, ..job };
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
    let mem = |amount, job| Job {
        uses: vec![some("mem", amount, 6)],
        ..job
    };
    let with_a_browser = |job| Job {
        uses: browser(),
        ..job
    };
    let jobs = |last| {
        [
            with_a_browser(running(1)),
            mem(6, running(2)),
            with_a_browser(waiting(4)),
            mem(
                1,
                Job {
                    state: Parked,
                    ..waiting(1)
                },
            ),
            last,
        ]
    };
    assert_eq!(starts(jobs(waiting(2))), [5]);
    assert_eq!(starts(jobs(waiting(3))), NONE);
    // Job 1 got in line on a machine of 4 cores: job 2 starts once it ended.
    let small = Job {
        capacity: 4,
        ..running(3)
    };
    assert_eq!(starts([small, waiting(2), waiting(1)]), [3]);
}

#[test]
fn a_job_that_may_start_with_fewer_cores_does_and_counts_at_its_weight() {
    let least = |min_weight, job| Job { min_weight, ..job };
    let r = |job| Job {
        uses: vec![some("r", 1, 1)],
        ..job
    };
    let on_12 = |jobs: [Job; 4]| starting(&line(jobs.map(on(12))), None);
    assert_eq!(
        on_12([running(5), running(5), least(1, waiting(4)), waiting(2)]),
        [(3, 2)]
    );
    assert_eq!(
        on_12([running(5), running(5), waiting(4), waiting(2)]),
        [(4, 2)]
    );
    // Once job 2 is done, job 3 may start with 2 cores beside job 1.
    assert_eq!(
        starts([
            running(6),
            r(running(1)),
            r(least(1, waiting(4))),
            waiting(1)
        ]),
        NONE
    );
    // Job 3 may start beside job 2, so job 4 leaves room for both.
    let on_5 = [
        r(running(1)),
        r(waiting(3)),
        least(1, waiting(3)),
        waiting(1),
    ]
    .map(on(5));
    assert_eq!(starts(on_5), [3]);
}

#[test]
fn of_limits_that_differ_the_smallest_binds() {
    let r = |amount, capacity| Job {
        uses: vec![some("r", amount, capacity)],
        ..waiting(1)
    };
    assert_eq!(starts([r(4, 10), r(4, 10), r(3, 7)]), [1, 2]);
    // The limit of a job ahead binds its own start, and only that.
    let with_a_browser = |job| Job {
        uses: browser(),
        ..job
    };
    let behind = |weight| {
        let ahead = on(8)(with_a_browser(waiting(4)));
        starts([
            on(12)(with_a_browser(running(7))),
            ahead,
            on(12)(waiting(weight)),
        ])
    };
    assert_eq!(behind(4), [3]);
    assert_eq!(behind(5), NONE);
    // An amount above it is all of it.
    assert_eq!(starts([r(10, 6), r(1, 6)]), [1]);
    // A job that knows of none counts for the others.
    let unlimited = |amount, job| Job {
        uses: vec![Use {
            capacity: None,
            ..some("r", amount, 0)
        }],
        ..job
    };
    assert_eq!(starts([unlimited(1, running(1)), r(1, 1)]), NONE);
    assert_eq!(
        starts([unlimited(100, running(1)), unlimited(100, waiting(1))]),
        [2]
    );
    // What ran beside job 1 within the 2 of job 4 is not all that can within
    // the 6 of job 5.
    let d_and = |r: Vec<Use>, job| Job {
        uses: [r, vec![some("d", 1, 3)]].concat(),
        ..job
    };
    let parked = |job| Job {
        state: Parked,
        ..job
    };
    let jobs = |fourth, fifth| {
        [
            parked(d_and(vec![], waiting(1))),
            d_and(vec![some("r", 1, 2)], running(1)),
            d_and(vec![some("r", 1, 2)], running(1)),
            parked(r(2, fourth)),
            parked(r(2, fifth)),
            d_and(vec![], waiting(1)),
        ]
    };
    assert_eq!(starts(jobs(2, 6)), NONE);
    assert_eq!(starts(jobs(6, 2)), NONE);
}

#[test]
fn a_limit_per_checkout_counts_the_jobs_of_that_checkout() {
    let of = |checkout: &str, job| Job {
        uses: db(),
        checkout: checkout.into(),
        ..job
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
    let no_limit_there = Job {
        uses: vec![some("db", 1, 2)],
        ..waiting(1)
    };
    assert_eq!(starts([of("/a", running(1)), no_limit_there]), NONE);
}

#[test]
fn a_parked_job_keeps_its_place() {
    let parked = Job {
        state: Parked,
        ..waiting(8)
    };
    assert_eq!(starts([running(1), parked, waiting(1)]), NONE);
}

#[test]
fn a_measure_only_job_counts_wherever_it_runs() {
    let measured = |job| Job {
        measure_only: true,
        uses: browser(),
        ..job
    };
    let with_a_browser = |job| Job {
        uses: browser(),
        ..job
    };
    assert_eq!(
        starts([with_a_browser(waiting(4)), measured(running(4)), waiting(4)]),
        [3]
    );
    // It started whatever the line: beside the start of job 3 it may have
    // ended, and then job 2 runs beside that.
    let r = |job: Job| Job {
        uses: vec![some("r", 1, 2)],
        ..job
    };
    let jobs = [
        r(measured(running(1))),
        r(running(5)),
        r(waiting(5)),
        waiting(6),
    ];
    assert_eq!(starts(jobs.map(on(12))), NONE);
    // It starts by itself.
    assert_eq!(starts([measured(waiting(1))]), NONE);
}

#[test]
fn cpu_busy_outside_leaves_a_job_fewer_cores_but_the_first_one_always_starts() {
    let start = |busy, jobs: [Job; 2]| {
        let adapting = jobs.map(|job| Job {
            adapt_cpu: true,
            ..job
        });
        starting(&line(adapting), Some(Outside { busy, cores: 14 }))
    };
    let from_1 = Job {
        min_weight: 1,
        ..waiting(8)
    };
    assert_eq!(start(10.2, [from_1, waiting(1)]), [(1, 4)]);
    assert_eq!(start(10.2, [waiting(8), waiting(1)]), [(1, 8)]);
    // A running one keeps what it started with.
    assert!(start(10.2, [running(4), waiting(1)]).is_empty());
    assert_eq!(start(6.0, [running(4), waiting(4)]), [(2, 4)]);
    assert!(start(6.0, [running(4), waiting(5)]).is_empty());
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

/// A job, and what it does in time, in steps.
#[derive(Clone)]
struct Arrival {
    at: u32,
    runs_for: u32,
    job: Job,
    /// It gives up waiting at a time, and at another it is back, or it leaves.
    gives_up: Option<(u32, u32, bool)>,
}

/// With limits that all jobs agree on, or some that they do not.
fn arrivals(rng: &mut Rng, n: usize, agreed: bool) -> Vec<Arrival> {
    let mut at = 0;
    let arrival = |_| {
        at += rng.below(3);
        let capacity = if agreed { 8 } else { rng.pick(&[6, 8, 8, 8]) };
        let weight = rng.pick(&[1, 1, 2, 3, 4, 5, 8]).min(capacity);
        let mut uses = Vec::new();
        for kind in [db(), vec![some("mem", 1 + rng.below(6), 6)], browser()] {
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
        let gives_up = rng.one_in(4).then(|| {
            let from = at + rng.below(4);
            (from, from + rng.below(6), !rng.one_in(3))
        });
        Arrival {
            at,
            runs_for: 1 + rng.below(8),
            job: Job {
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
            },
            gives_up,
        }
    };
    (0..n).map(arrival).collect()
}

/// When each job starts and with how many cores (`None` for one that leaves),
/// while what `outside` says for the time is busy. `see` is called with the
/// line before each start, and what starts.
fn simulate(
    arrivals: &[Arrival],
    outside: impl Fn(u32) -> Option<Outside>,
    mut see: impl FnMut(&[Job], &[(JobId, u32)]),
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
        let starts = starting(&jobs, outside(now));
        see(&jobs, &starts);
        for (id, cores) in starts {
            let job = jobs.iter_mut().find(|job| job.id == id).unwrap();
            job.state = Running;
            job.granted = Some(cores);
            started[id as usize - 1] = Some((now, cores));
        }
        assert!(starting(&jobs, outside(now)).is_empty(), "not in one go");
        assert!(fit(&all_running(&jobs)), "beyond a limit: {jobs:#?}");
        now += 1;
    }
    started
}

fn all_running(jobs: &[Job]) -> Vec<(&Job, u32)> {
    jobs.iter()
        .filter(|job| job.state == Running)
        .map(|job| (job, job.cores()))
        .collect()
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

#[test]
fn no_job_is_delayed_by_those_behind_it() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for round in 0..400 {
        let mut arrivals = arrivals(&mut rng, 12, false);
        if round % 4 == 0 {
            // Too many to work out every combination.
            for arrival in &mut arrivals {
                arrival.job.capacity *= 10;
                arrival.job.weight *= 10;
            }
        }
        let busy: Vec<f64> = (0..20).map(|_| f64::from(rng.below(15))).collect();
        let outside = |now: u32| {
            (round % 2 == 0).then(|| Outside {
                busy: busy[now as usize / 3 % busy.len()],
                cores: 14,
            })
        };
        let all = simulate(&arrivals, outside, |jobs, _| {
            let explained = explain(jobs, outside(0));
            for (id, admission) in explained {
                assert_eq!(decide(jobs, id, outside(0)), Some(admission));
            }
        });
        for k in 0..arrivals.len() {
            let alone = simulate(&arrivals[..=k], outside, |_, _| {});
            assert_eq!(alone[k], all[k], "round {round}, job {}", k + 1);
        }
    }
}

/// Every set of the jobs ahead that can run beside one of them as it starts
/// may be what runs then, and may hold as much as it can get.
fn may_start_with(ahead: &[Job], job: &Job, cores: u32) -> bool {
    let mut now = all_running(ahead);
    now.push((job, cores));
    fit(&now)
        && (0_u32..1 << ahead.len()).all(|set| {
            let set = || {
                (0..ahead.len())
                    .filter(move |i| set >> i & 1 == 1)
                    .map(|i| &ahead[i])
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
    let mut decided = 0;
    for _ in 0..200 {
        simulate(
            &arrivals(&mut rng, 11, true),
            |_| None,
            |jobs, starts| {
                let mut jobs = jobs.to_vec();
                let mut safe = Vec::new();
                for i in 0..jobs.len() {
                    if jobs[i].state != Waiting {
                        continue;
                    }
                    let job = &jobs[i];
                    let most = (job.least_cores()..=job.most_cores())
                        .rev()
                        .find(|&cores| may_start_with(&jobs[..i], job, cores));
                    if let Some(cores) = most {
                        safe.push((job.id, cores));
                        jobs[i].state = Running;
                        jobs[i].granted = Some(cores);
                    }
                    decided += 1;
                }
                assert_eq!(starts, safe, "{jobs:#?}");
            },
        );
    }
    assert!(decided > 2_000, "{decided}");
}

#[test]
fn a_long_line_is_judged_in_little_time() {
    let lines = [
        // Each uses a resource of its own.
        line((1..=28).map(|i| Job {
            uses: vec![some(&format!("r{i}"), 1, 1)],
            ..on(32)(waiting(1))
        })),
        // The room beside a start grows with every job.
        line((1..=200).map(|i| match i {
            ..=100 => Job {
                state: Parked,
                ..waiting(1)
            },
            _ => Job {
                uses: vec![some("r", 1, i)],
                ..waiting(1)
            },
        })),
        line([running(1), waiting(1_000_000), waiting(1)].map(on(1_000_000))),
    ];
    for line in lines {
        let from = Instant::now();
        explain(&line, None);
        let took = from.elapsed();
        assert!(took < Duration::from_secs(2), "{took:?}: {line:#?}");
    }
}
