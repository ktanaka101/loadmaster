//! The admission rule. A job decides only from the jobs ahead of it in line
//! and the measure-only ones that run, so nothing that gets in line later ever
//! delays it. It starts, with the most cores this leaves it, if on every
//! dimension it uses
//!
//! 1. it fits now, beside the jobs that run, and
//! 2. it will fit beside every job X ahead that has not started, when X starts:
//!    beside X at its most, and the most that other jobs ahead could use beside
//!    X at its least,
//!
//! within the smallest limit that any job counted got in line with. A job that
//! may start counts as running for the jobs behind it: all that may start are
//! to start together.
//!
//! Processes of different versions share a queue: a change in what this decides
//! needs another `PROTOCOL`.

use std::collections::BTreeMap;
use std::iter::once;
use std::mem;
use std::path::Path;

use super::outside::Outside;
use super::wait::{Cause, CpuOutside, JobRef, Need, Shortage, Wait};
use super::{Job, JobId, JobState};

/// The most room beside a start for a dimension to be worked out exactly; a
/// larger one is bounded by what the jobs could use together.
const TRACKED_ROOM: u64 = 64;
/// The most combinations worked out for one start.
const STATES: u64 = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    Admitted { cores: u32 },
    Waiting(Wait),
}

/// The rule for every job that does not run; `jobs` are in line order.
pub fn explain<'a>(
    jobs: impl IntoIterator<Item = &'a Job>,
    outside: Option<Outside>,
) -> BTreeMap<JobId, Admission> {
    judge_all(jobs, outside, true)
}

/// Finds the first thing each job is short of, or if `all_short`, every one.
fn judge_all<'a>(
    jobs: impl IntoIterator<Item = &'a Job>,
    outside: Option<Outside>,
    all_short: bool,
) -> BTreeMap<JobId, Admission> {
    let mut line: Vec<Claim> = jobs
        .into_iter()
        .map(|job| Claim::of(job, outside))
        .collect();
    let (measured, in_line): (Vec<usize>, Vec<usize>) =
        (0..line.len()).partition(|&i| line[i].job.runs_measured());
    let mut running: Vec<usize> = Vec::new();
    let mut starts: Vec<Start> = Vec::new();
    let mut admissions = BTreeMap::new();
    for &i in &in_line {
        let job = line[i].job;
        let mut runs = job.state == JobState::Running;
        if !runs {
            let now: Vec<usize> = running.iter().chain(&measured).copied().collect();
            let admission = if job.measure_only {
                Admission::Admitted {
                    cores: job.most_cores(),
                }
            } else {
                judge(&line, i, &now, &mut starts, all_short)
            };
            if let Admission::Admitted { cores } = admission
                && job.state == JobState::Waiting
                && !job.measure_only
            {
                line[i].start(cores);
                runs = true;
            }
            admissions.insert(job.id, admission);
        }
        for start in &mut starts {
            start.uncounted.push(i);
        }
        if runs {
            running.push(i);
        } else if !starts.iter().any(|x| line[x.at].demands == line[i].demands) {
            // One start stands for all with the same demands.
            let mut start = Start::of(&line, i);
            let ahead = in_line.iter().take_while(|&&other| other < i);
            start.uncounted.extend(ahead.chain(&measured));
            starts.push(start);
        }
    }
    admissions
}

pub fn decide(jobs: &[Job], id: JobId, outside: Option<Outside>) -> Option<Admission> {
    let job = jobs.iter().find(|job| job.id == id)?;
    if job.state == JobState::Running {
        let cores = job.cores();
        return Some(Admission::Admitted { cores });
    }
    let counted = jobs
        .iter()
        .filter(|job| job.id <= id || job.runs_measured());
    explain(counted, outside).remove(&id)
}

/// Without the measure-only jobs, which start by themselves.
pub fn starting(jobs: &[Job], outside: Option<Outside>) -> Vec<(JobId, u32)> {
    let admissions = judge_all(jobs, outside, false);
    jobs.iter()
        .filter(|job| job.state == JobState::Waiting && !job.measure_only)
        .filter_map(|job| match admissions.get(&job.id)? {
            Admission::Admitted { cores } => Some((job.id, *cores)),
            Admission::Waiting(_) => None,
        })
        .collect()
}

fn judge<'a>(
    line: &[Claim<'a>],
    at: usize,
    now: &[usize],
    starts: &mut [Start<'a>],
    all_short: bool,
) -> Admission {
    let claim = &line[at];
    let mut cores = claim.most(Dim::Cpu);
    let mut short = Vec::new();
    'demands: for demand in &claim.demands {
        if !all_short && !short.is_empty() {
            break;
        }
        let dim = demand.dim;
        let shortage = |used, limit, limit_set_by: Option<&Job>, cause| Shortage {
            need: dim.need(),
            resource: dim.resource().map(str::to_owned),
            amount: demand.least,
            used,
            limit,
            limit_set_by: limit_set_by.map(JobRef::from),
            cause,
        };

        let holders = || now.iter().map(|&i| &line[i]).filter(|c| c.uses(dim));
        let used: u64 = holders().map(|c| c.most(dim)).sum();
        let (mut limit, mut set_by) = demand.smallest_limit(holders());
        let mut cpu_outside = None;
        if let Some((left, outside)) = claim.cores_left_by_outside
            && dim == Dim::Cpu
            && left < limit
        {
            (limit, set_by, cpu_outside) = (left, None, Some(outside));
        }
        if used + demand.least > limit {
            let held_by = holders().map(|c| c.job.into()).collect();
            let cause = Cause::InUse {
                held_by,
                cpu_outside,
            };
            short.push(shortage(used, limit, set_by, cause));
            continue;
        }
        let mut room = limit - used;

        for start in starts.iter_mut() {
            start.count(line);
            let x = &line[start.at];
            let used = x.most(dim) + start.most_beside(line, dim);
            let (limit, set_by) = demand.smallest_limit(once(x).chain(start.binding(line, dim)));
            if used + demand.least > limit {
                let cause = Cause::BesideStart {
                    start: x.job.into(),
                    beside: start.jobs_beside(line, dim),
                };
                short.push(shortage(used, limit, set_by, cause));
                continue 'demands;
            }
            room = room.min(limit - used);
        }
        if dim == Dim::Cpu {
            cores = cores.min(room);
        }
    }
    if short.is_empty() {
        return Admission::Admitted {
            cores: cores as u32,
        };
    }
    let ahead = line[..at]
        .iter()
        .filter(|c| c.job.state != JobState::Running)
        .count();
    Admission::Waiting(Wait { ahead, short })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Dim<'a> {
    Cpu,
    Resource(&'a str),
    PerCheckout(&'a str, &'a Path),
}

impl<'a> Dim<'a> {
    fn need(self) -> Need {
        match self {
            Dim::Cpu => Need::Cores,
            Dim::Resource(_) => Need::Resource,
            Dim::PerCheckout(..) => Need::CheckoutResource,
        }
    }

    fn resource(self) -> Option<&'a str> {
        match self {
            Dim::Cpu => None,
            Dim::Resource(name) | Dim::PerCheckout(name, _) => Some(name),
        }
    }
}

/// What a job holds of a dimension while it runs, from `least` to `most`, and
/// the limit it got in line with (`u64::MAX`: none).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Demand<'a> {
    dim: Dim<'a>,
    least: u64,
    most: u64,
    limit: u64,
}

impl Demand<'_> {
    fn smallest_limit<'l, 'a: 'l>(
        &self,
        others: impl Iterator<Item = &'l Claim<'a>>,
    ) -> (u64, Option<&'a Job>) {
        others
            .filter_map(|other| Some((other.on(self.dim)?.limit, Some(other.job))))
            .min_by_key(|&(limit, _)| limit)
            .filter(|&(limit, _)| limit < self.limit)
            .unwrap_or((self.limit, None))
    }
}

struct Claim<'a> {
    job: &'a Job,
    demands: Vec<Demand<'a>>,
    cores_left_by_outside: Option<(u64, CpuOutside)>,
}

impl<'a> Claim<'a> {
    fn of(job: &'a Job, outside: Option<Outside>) -> Claim<'a> {
        let (least, most) = match job.state {
            JobState::Running => (job.cores(), job.cores()),
            _ => (job.least_cores(), job.most_cores()),
        };
        let mut demands = vec![Demand {
            dim: Dim::Cpu,
            least: least.into(),
            most: most.into(),
            limit: job.capacity.into(),
        }];
        for used in &job.uses {
            for (dim, limit) in [
                (Dim::Resource(&used.name), used.capacity),
                (
                    Dim::PerCheckout(&used.name, &job.checkout),
                    used.per_checkout,
                ),
            ] {
                let limit = limit.map_or(u64::MAX, u64::from);
                let amount = u64::from(used.amount).min(limit);
                demands.push(Demand {
                    dim,
                    least: amount,
                    most: amount,
                    limit,
                });
            }
        }
        let cores_left_by_outside = outside.filter(|_| job.adapt_cpu).map(|outside| {
            let left = outside.cpu_limit(job.capacity).max(job.least_cores());
            (left.into(), outside.rounded())
        });
        Claim {
            job,
            demands,
            cores_left_by_outside,
        }
    }

    fn start(&mut self, cores: u32) {
        self.demands[0].least = cores.into();
        self.demands[0].most = cores.into();
    }

    /// Whether the two could run together.
    fn fits_beside(&self, other: &Claim) -> bool {
        self.demands.iter().all(|mine| {
            let theirs = other.on(mine.dim);
            theirs.is_none_or(|theirs| mine.least + theirs.least <= mine.limit.min(theirs.limit))
        })
    }

    fn on(&self, dim: Dim) -> Option<&Demand<'a>> {
        self.demands.iter().find(|demand| demand.dim == dim)
    }

    fn uses(&self, dim: Dim) -> bool {
        self.on(dim).is_some()
    }

    fn least(&self, dim: Dim) -> u64 {
        self.on(dim).map_or(0, |demand| demand.least)
    }

    fn most(&self, dim: Dim) -> u64 {
        self.on(dim).map_or(0, |demand| demand.most)
    }

    fn limit(&self, dim: Dim) -> u64 {
        self.on(dim).map_or(u64::MAX, |demand| demand.limit)
    }
}

/// The start of X, the job at `at`, and what the jobs ahead of the one judged
/// could use beside it.
struct Start<'a> {
    at: usize,
    /// Jobs ahead that the rest leaves out: most starts are never asked about.
    uncounted: Vec<usize>,
    /// The limit that they keep on each dimension: X's, or if X does not use it,
    /// the largest that any of them got in line with.
    within: BTreeMap<Dim<'a>, u64>,
    /// Those that could run beside X.
    fitting: Vec<usize>,
    /// What all of `fitting` would use together.
    together: BTreeMap<Dim<'a>, Together>,
    /// The dimensions that `fitting` could fill, the least room first.
    tight: Vec<(u64, Dim<'a>)>,
    /// Those that are worked out exactly.
    tracked: Vec<Tracked<'a>>,
    /// By the dimension they use most of.
    sets: BTreeMap<Dim<'a>, Sets>,
}

struct Together {
    most: u64,
    /// The job that got in line with the smallest limit.
    binding: usize,
}

/// The states of a start are what a set of jobs takes of its tracked
/// dimensions, as digits of one number: `state / stride % (room + 1)`.
struct Tracked<'a> {
    dim: Dim<'a>,
    room: u64,
    stride: u64,
}

impl<'a> Tracked<'a> {
    fn of(tight: &[(u64, Dim<'a>)]) -> Vec<Tracked<'a>> {
        let mut states = 1;
        let mut tracked = Vec::new();
        for &(room, dim) in tight {
            if room <= TRACKED_ROOM && states * (room + 1) <= STATES {
                tracked.push(Tracked {
                    dim,
                    room,
                    stride: states,
                });
                states *= room + 1;
            }
        }
        tracked
    }
}

impl<'a> Start<'a> {
    fn of(line: &[Claim<'a>], at: usize) -> Start<'a> {
        Start {
            at,
            uncounted: Vec::new(),
            within: line[at].demands.iter().map(|d| (d.dim, d.limit)).collect(),
            fitting: Vec::new(),
            together: BTreeMap::new(),
            tight: Vec::new(),
            tracked: Vec::new(),
            sets: BTreeMap::new(),
        }
    }

    fn count(&mut self, line: &[Claim<'a>]) {
        if self.uncounted.is_empty() {
            return;
        }
        for other in mem::take(&mut self.uncounted) {
            self.add(line, other);
        }
        let tight = self.find_tight(line);
        if self.tight != tight {
            self.tracked = Tracked::of(&tight);
            self.tight = tight;
            self.sets.clear();
        }
    }

    fn add(&mut self, line: &[Claim<'a>], other: usize) {
        let (x, claim) = (&line[self.at], &line[other]);
        for demand in &claim.demands {
            if !x.uses(demand.dim) {
                let within = self.within.entry(demand.dim).or_default();
                *within = demand.limit.max(*within);
            }
        }
        if x.fits_beside(claim) {
            self.fitting.push(other);
            for demand in &claim.demands {
                let together = self.together.entry(demand.dim).or_insert(Together {
                    most: 0,
                    binding: other,
                });
                together.most += demand.most;
                if demand.limit < line[together.binding].limit(demand.dim) {
                    together.binding = other;
                }
            }
        }
    }

    fn room(&self, line: &[Claim], dim: Dim) -> u64 {
        self.within[&dim].saturating_sub(line[self.at].least(dim))
    }

    fn find_tight(&self, line: &[Claim<'a>]) -> Vec<(u64, Dim<'a>)> {
        let mut tight: Vec<(u64, Dim)> = self
            .together
            .iter()
            .map(|(&dim, together)| (self.room(line, dim), dim, together.most))
            .filter(|&(room, _, most)| most > room)
            .map(|(room, dim, _)| (room, dim))
            .collect();
        tight.sort();
        tight
    }

    fn binding<'l>(&self, line: &'l [Claim<'a>], dim: Dim) -> Option<&'l Claim<'a>> {
        self.together.get(&dim).map(|t| &line[t.binding])
    }

    /// The most of `dim` that a set of `fitting` which fits beside X on the
    /// tracked dimensions could use.
    fn most_beside(&mut self, line: &[Claim<'a>], dim: Dim<'a>) -> u64 {
        if !self.together.contains_key(&dim) {
            return 0;
        }
        let room = self.room(line, dim);
        let states = self.tracked.last().map_or(1, |t| t.stride * (t.room + 1));
        let sets = self
            .sets
            .entry(dim)
            .or_insert_with(|| Sets::none(states as usize));
        for &i in &self.fitting[sets.jobs_added..] {
            if sets.top.0 == room {
                break;
            }
            let takes: Vec<(&Tracked, u64)> = self
                .tracked
                .iter()
                .map(|tracked| (tracked, line[i].least(tracked.dim)))
                .filter(|&(_, least)| least > 0)
                .collect();
            sets.add(i, &takes, line[i].most(dim), room);
        }
        sets.top.0
    }

    /// Such a set, if it is sure that it could run beside X.
    fn jobs_beside(&self, line: &[Claim<'a>], dim: Dim) -> Option<Vec<JobRef>> {
        let Some(sets) = self.sets.get(&dim) else {
            return Some(Vec::new());
        };
        let agrees = |(dim, t): (&Dim, &Together)| line[t.binding].limit(*dim) >= self.within[dim];
        let sure = self.tight.len() == self.tracked.len() && self.together.iter().all(agrees);
        sure.then(|| {
            let mut jobs: Vec<usize> = sets.jobs_at_top().collect();
            jobs.sort();
            jobs.into_iter().map(|i| line[i].job.into()).collect()
        })
    }
}

/// For every state that a set of jobs reaches, the most of one dimension that
/// such a set could use.
struct Sets {
    jobs_added: usize,
    reached: Vec<usize>,
    best: Vec<Option<(u64, SetId)>>,
    top: (u64, SetId),
    /// Each a job added to another set.
    sets: Vec<Option<(usize, SetId)>>,
}

type SetId = usize;

const EMPTY: SetId = 0;

impl Sets {
    fn none(states: usize) -> Sets {
        let mut best = vec![None; states];
        best[0] = Some((0, EMPTY));
        Sets {
            jobs_added: 0,
            reached: vec![0],
            best,
            top: (0, EMPTY),
            sets: vec![None],
        }
    }

    fn add(&mut self, job: usize, takes: &[(&Tracked, u64)], most: u64, room: u64) {
        self.jobs_added += 1;
        let with_it: Vec<(usize, u64, SetId)> = self
            .reached
            .iter()
            .filter_map(|&state| {
                let mut next = state as u64;
                for (tracked, least) in takes {
                    let taken = state as u64 / tracked.stride % (tracked.room + 1);
                    if taken + least > tracked.room {
                        return None;
                    }
                    next += least * tracked.stride;
                }
                let (used, set) = self.best[state]?;
                Some((next as usize, (used + most).min(room), set))
            })
            .collect();
        for (state, used, rest) in with_it {
            match self.best[state] {
                Some((most, _)) if most >= used => continue,
                Some(_) => {}
                None => self.reached.push(state),
            }
            let set = self.sets.len();
            self.sets.push(Some((job, rest)));
            self.best[state] = Some((used, set));
            if used > self.top.0 {
                self.top = (used, set);
            }
        }
    }

    fn jobs_at_top(&self) -> impl Iterator<Item = usize> {
        std::iter::successors(self.sets[self.top.1], |&(_, rest)| self.sets[rest])
            .map(|(job, _)| job)
    }
}

#[cfg(test)]
mod tests;
