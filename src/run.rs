use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::mem;
use std::ops::ControlFlow;
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime};

use crate::cli::Args;
use crate::clock::{Clock, rfc3339};
use crate::condition::{self, Condition};
use crate::diff::diff;
use crate::envelope::{
    self, EXIT_ERROR, EXIT_FORGOTTEN, Envelope, ErrorKind, Forge, Outcome, Summary,
};
use crate::exec::Exec;
use crate::forge::{Backend, Failure, Hints, Poll, Snapshot, Target};
use crate::reference::Reference;
use crate::rule::{self, Unruled};
use crate::snapshot_file::{self, Entry, SnapshotFile};
use crate::target::{self, Locator};

/// The most calls in flight to one host.
const CALLS_PER_HOST: usize = 16;
/// Consecutive failures of one call, quick retries aside, that end the run.
const GIVE_UP_AFTER: u32 = 10;
/// Kept well inside GitHub's `RECENT_OVERLAP`: an edit made during a longer poll can be lost.
const POLL_LIMIT: Duration = Duration::from_hours(1);
/// The longest a failed call may have run and still be retried quickly, so that hangs never are.
const QUICK_FAILURE_MAX: Duration = Duration::from_secs(10);
/// The waits before a streak's quick retries, made ahead of the one due at the interval.
const QUICK_RETRIES: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];
const RATE_LIMIT_WAIT: Duration = Duration::from_secs(60);
const RATE_LIMIT_WAIT_MAX: Duration = Duration::from_mins(15);

pub struct Backends<'a> {
    pub github: &'a dyn Backend,
    pub gitlab: &'a dyn Backend,
    pub slack: &'a dyn Backend,
}

impl<'a> Backends<'a> {
    fn of(&self, forge: Forge) -> &'a dyn Backend {
        match forge {
            Forge::GitHub => self.github,
            Forge::GitLab => self.gitlab,
            Forge::Slack => self.slack,
        }
    }
}

/// A usage error found after argument parsing, such as an unreadable snapshot file.
#[derive(Debug)]
pub struct UsageError(pub String);

/// Watches the targets until the run ends; prints, saves, and returns the exit code.
pub fn run(
    args: &Args,
    backends: &Backends,
    exec: &impl Exec,
    clock: &impl Clock,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<u8, UsageError> {
    let now = clock.now();
    let reach = |flag: &str, duration| {
        now.checked_add(duration).ok_or_else(|| {
            UsageError(format!(
                "{flag} reaches past the latest time the clock can hold"
            ))
        })
    };
    reach("--interval", args.interval)?;
    check_out(args)?;
    let deadline = args
        .timeout
        .map(|timeout| reach("--timeout", timeout))
        .transpose()?;
    let schedule = Schedule::new(args, deadline);
    let call_deadline = schedule.call_deadline;
    let snapshot_path = args.snapshot.display();
    let mut file = match SnapshotFile::open(&args.snapshot) {
        Ok(file) => file,
        Err(error) => {
            let envelope = snapshot_file_failure(&args.snapshot, error)?;
            return Ok(print(&envelope, stdout, args.out.as_deref(), stderr));
        }
    };
    // Taking the lock creates its file, so a link there now shows where it leads.
    check_out(args)?;
    let located = Locator::new(exec, call_deadline).locate_all(&args.targets);
    let references = match located {
        Ok(references) => references,
        Err((given, error)) => {
            let envelope = unresolved(given, error)?;
            return Ok(print(&envelope, stdout, args.out.as_deref(), stderr));
        }
    };
    // A run that ends without an envelope then leaves no earlier run's to mistake for its own.
    if let Some(out) = &args.out
        && let Err(error) = snapshot_file::remove_if_present(out)
    {
        let _ = writeln!(
            stderr,
            "babysit: could not clear {}: {error}",
            out.display()
        );
        return Ok(EXIT_ERROR);
    }
    let mut watch = Watch::new(args, references, schedule, now);
    let watched = watch.run(args, backends, clock, &mut file, stderr);
    let (mut envelope, write_failed) = match watched {
        Ok(envelope) => (envelope, false),
        Err(error) => {
            let message = format!("{snapshot_path}: {error}");
            (local_failure(ErrorKind::SnapshotIo, message), true)
        }
    };
    envelope.targets = watch
        .tracked
        .iter()
        .filter_map(|tracked| {
            let snapshot = tracked.polled.as_ref()?;
            Some(Summary::new(&tracked.target, snapshot))
        })
        .collect();
    if !wrote(&envelope, stdout, args.out.as_deref(), stderr) {
        return Ok(EXIT_ERROR);
    }
    // The envelope has already reported the write that failed.
    if write_failed {
        return Ok(envelope.exit_code());
    }
    let woke = envelope.outcome == Outcome::Woke;
    let entries: Vec<_> = watch
        .tracked
        .into_iter()
        .filter(|tracked| tracked.evaluated || !woke)
        .filter_map(|tracked| Some(entry(&tracked.target, tracked.polled?)))
        .collect();
    if !entries.is_empty()
        && let Err(error) = file.save(entries)
    {
        let _ = writeln!(stderr, "babysit: could not save {snapshot_path}: {error}");
        return Ok(EXIT_ERROR);
    }
    Ok(envelope.exit_code())
}

/// Refuses an `--out` that would write over the snapshot's files or over something not a file,
/// such as `/dev/null`, which replacing it would delete.
fn check_out(args: &Args) -> Result<(), UsageError> {
    let Some(out) = &args.out else {
        return Ok(());
    };
    if snapshot_file::collides(&args.snapshot, out) {
        return Err(UsageError(
            "--out must not write over the snapshot file, its `.lock`, or its `.tmp`".to_owned(),
        ));
    }
    if fs::metadata(out).is_ok_and(|metadata| !metadata.is_file()) {
        return Err(UsageError(format!(
            "--out must name a file babysit can replace, and {} isn't one",
            out.display()
        )));
    }
    Ok(())
}

/// Every call the run still has to make: names to resolve, viewers to look up, targets to poll.
struct Watch<'a> {
    pending: Vec<Pending<'a>>,
    schedule: Schedule,
    /// In the order their names first occur.
    tracked: Vec<Tracked>,
    /// One per host when a rule names `@me`; a host's targets are polled once its viewer is known.
    viewers: Vec<Viewer>,
}

/// When a call may next be made, and how many in a row have failed.
struct Attempts {
    /// Leaves out the failures of quick retries.
    failures: u32,
    next: SystemTime,
    quick_retries: usize,
    /// When the call is due at the interval: later than `next` when that is a quick retry.
    spaced: SystemTime,
}

impl Attempts {
    fn new(now: SystemTime) -> Self {
        Self {
            failures: 0,
            next: now,
            quick_retries: 0,
            spaced: now,
        }
    }
}

/// A name not yet resolved to a target.
struct Pending<'a> {
    attempts: Attempts,
    given: &'a str,
    /// Where the name occurs among the targets given.
    order: usize,
    reference: Reference,
}

/// A target through the run: the baseline the file held for it, then its last evaluated poll.
struct Tracked {
    attempts: Attempts,
    /// Whether the latest round polled it successfully.
    evaluated: bool,
    /// Where its name first occurs among the targets given.
    order: usize,
    polled: Option<Snapshot>,
    stored: Option<Snapshot>,
    target: Target,
}

/// The viewer's account id on a host, looked up once.
struct Viewer {
    attempts: Attempts,
    /// The forge of the first name given on the host.
    forge: Forge,
    host: String,
    id: Option<String>,
    /// The first name given on the host.
    name: String,
}

/// A call to `host` that may be made once `attempts` and the host allow it.
struct Request<'a, T> {
    argument: T,
    attempts: &'a Attempts,
    host: &'a str,
}

/// What a call answered, when, and when it started.
struct Landed<A> {
    answer: Result<(A, Hints), Failure>,
    at: SystemTime,
    started: SystemTime,
    /// When the host may next be called, on the first request given whose answer holds it.
    wait: Option<SystemTime>,
}

/// A failed call.
struct Call<'a> {
    kind: &'a str,
    name: &'a str,
    started: SystemTime,
}

/// What a failed call leaves the run to do.
enum Fallout {
    /// The deadline killed the call.
    Deadline,
    End(Envelope),
    Retry,
}

impl Tracked {
    fn baseline(&self) -> Option<&Snapshot> {
        self.polled.as_ref().or(self.stored.as_ref())
    }

    /// Polls the target, failing a poll that overran `POLL_LIMIT`.
    fn poll(
        &self,
        backend: &dyn Backend,
        clock: &impl Clock,
        deadline: Option<SystemTime>,
    ) -> Result<(Poll, Hints), Failure> {
        let known = self.baseline().map(|baseline| &baseline.poll);
        let started = clock.now();
        let (poll, hints) = backend.poll(&self.target, known, deadline)?;
        let took = clock.now().duration_since(started);
        if took.is_ok_and(|took| took > POLL_LIMIT) {
            let message = format!("the poll took over {}s", POLL_LIMIT.as_secs());
            return Err(Failure::transient(self.target.forge, &message).paced(hints));
        }
        Ok((poll, hints))
    }
}

impl<'a> Watch<'a> {
    fn new(
        args: &Args,
        references: Vec<(&'a str, Reference)>,
        schedule: Schedule,
        now: SystemTime,
    ) -> Self {
        let mut viewers: Vec<Viewer> = Vec::new();
        if rule::names_me(args.on.iter().chain(&args.ignore)) {
            for (given, reference) in &references {
                if viewers.iter().all(|viewer| viewer.host != reference.host) {
                    viewers.push(Viewer {
                        attempts: Attempts::new(now),
                        forge: reference.forge,
                        host: reference.host.clone(),
                        id: None,
                        name: (*given).to_owned(),
                    });
                }
            }
        }
        let pending = references
            .into_iter()
            .enumerate()
            .map(|(order, (given, reference))| Pending {
                attempts: Attempts::new(now),
                given,
                order,
                reference,
            })
            .collect();
        Self {
            pending,
            schedule,
            tracked: Vec::new(),
            viewers,
        }
    }

    /// Runs round after round until one wakes or fails, the targets meet the conditions, or every
    /// call is due past the deadline.
    fn run(
        &mut self,
        args: &Args,
        backends: &Backends,
        clock: &impl Clock,
        file: &mut SnapshotFile,
        stderr: &mut impl Write,
    ) -> io::Result<Envelope> {
        loop {
            if let Some(ended) = self.round(args, backends, clock, file, stderr)? {
                return Ok(ended);
            }
            if self.met(&args.until) {
                return Ok(Envelope::ended(Outcome::Met));
            }
            let next = self.next_call();
            if self
                .schedule
                .deadline
                .is_some_and(|deadline| next >= deadline)
            {
                return Ok(Envelope::ended(Outcome::TimedOut));
            }
            clock.sleep_until(next);
        }
    }

    /// Whether there are conditions and every target's latest poll meets them.
    fn met(&self, conditions: &[Condition]) -> bool {
        !conditions.is_empty()
            && self.pending.is_empty()
            && self.tracked.iter().all(|tracked| {
                tracked.polled.as_ref().is_some_and(|snapshot| {
                    condition::met(conditions, &Summary::new(&tracked.target, snapshot))
                })
            })
    }

    fn next_call(&self) -> SystemTime {
        let schedule = &self.schedule;
        let resolves = self
            .pending
            .iter()
            .map(|pending| schedule.due(&pending.reference.host, &pending.attempts));
        let lookups = self
            .viewers
            .iter()
            .filter(|viewer| viewer.id.is_none())
            .map(|viewer| schedule.due(&viewer.host, &viewer.attempts));
        let polls = self
            .tracked
            .iter()
            .filter(|tracked| pollable(&self.viewers, &tracked.target.host))
            .map(|tracked| schedule.due(&tracked.target.host, &tracked.attempts));
        resolves
            .chain(lookups)
            .chain(polls)
            .min()
            .expect("every run has a call left to make")
    }

    /// Makes the calls that are due; returns the round's wake or failure.
    fn round(
        &mut self,
        args: &Args,
        backends: &Backends,
        clock: &impl Clock,
        file: &mut SnapshotFile,
        stderr: &mut impl Write,
    ) -> io::Result<Option<Envelope>> {
        let mut failed = None;
        if self
            .resolve_due(&args.until, backends, clock, file, stderr, &mut failed)
            .is_break()
            || self
                .look_up_due(backends, clock, stderr, &mut failed)
                .is_break()
        {
            return Ok(Some(Envelope::ended(Outcome::TimedOut)));
        }
        let (landed, unsaved) = self.poll_due(backends, clock, file);
        let Self {
            schedule,
            tracked,
            viewers,
            ..
        } = self;
        let mut events = Vec::new();
        let unruled = if args.until.is_empty() {
            Unruled::Every
        } else {
            Unruled::Nothing
        };
        for tracked in tracked.iter_mut() {
            tracked.evaluated = false;
        }
        let polled = tracked
            .iter_mut()
            .filter(|tracked| pollable(viewers, &tracked.target.host));
        for (tracked, landed) in polled.zip(landed) {
            let Some(Landed {
                answer,
                at,
                started,
                wait,
            }) = landed
            else {
                continue;
            };
            let host = &tracked.target.host;
            if let Some(until) = wait {
                notify_wait(stderr, host, until);
            }
            let poll = match answer {
                Ok((poll, hints)) => {
                    tracked.attempts = Attempts::new(at + schedule.spacing(hints));
                    poll
                }
                Err(failure) => {
                    let call = Call {
                        kind: "poll",
                        name: &tracked.target.url,
                        started,
                    };
                    let fallout =
                        schedule.failed(&mut tracked.attempts, &call, failure, at, stderr);
                    if settle(fallout, &mut failed).is_break() {
                        failed = Some(Envelope::ended(Outcome::TimedOut));
                    }
                    continue;
                }
            };
            tracked.evaluated = true;
            let Some(baseline) = tracked.baseline() else {
                tracked.polled = Some(Snapshot::first(poll, at));
                continue;
            };
            let (mut seen, next) = diff(baseline, poll, at);
            tracked.polled = Some(next);
            let me = viewer_on(viewers, host).and_then(|viewer| viewer.id.as_deref());
            seen.retain(|event| rule::wakes(&args.on, &args.ignore, unruled, event, me));
            if seen.is_empty() {
                continue;
            }
            let observed_at = rfc3339(at);
            events.extend(seen.into_iter().map(|mut seen| {
                let truncated = args.brief && seen.detail.body_mut().is_some_and(envelope::shorten);
                envelope::Event {
                    seen,
                    target: tracked.target.url.clone(),
                    observed_at: observed_at.clone(),
                    truncated,
                }
            }));
        }
        if let Some(error) = unsaved {
            return Err(error);
        }
        if events.is_empty() {
            return Ok(failed);
        }
        Ok(Some(Envelope {
            events,
            ..Envelope::ended(Outcome::Woke)
        }))
    }

    /// Polls the targets that are due, saving each first baseline as it lands; returns what landed
    /// for each pollable target, and the first save to fail.
    fn poll_due(
        &mut self,
        backends: &Backends,
        clock: &impl Clock,
        file: &mut SnapshotFile,
    ) -> (Vec<Option<Landed<Poll>>>, Option<io::Error>) {
        let requests: Vec<_> = self
            .tracked
            .iter()
            .filter(|tracked| pollable(&self.viewers, &tracked.target.host))
            .map(|tracked| Request {
                argument: tracked,
                attempts: &tracked.attempts,
                host: &tracked.target.host,
            })
            .collect();
        let deadline = self.schedule.call_deadline;
        let mut unsaved = None;
        let landed = self.schedule.make(
            clock,
            &requests,
            |tracked| {
                let backend = backends.of(tracked.target.forge);
                tracked.poll(backend, clock, deadline)
            },
            Schedule::polled,
            |tracked, poll, at| {
                if tracked.baseline().is_some() {
                    return ControlFlow::Continue(());
                }
                let first = Snapshot::first(poll.clone(), at);
                if let Err(error) = file.save([entry(&tracked.target, first)]) {
                    unsaved.get_or_insert(error);
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            },
        );
        (landed, unsaved)
    }

    /// Resolves the pending names that are due, tracking a new target in first-occurrence order;
    /// breaks when the deadline killed a call.
    fn resolve_due(
        &mut self,
        conditions: &[Condition],
        backends: &Backends,
        clock: &impl Clock,
        file: &mut SnapshotFile,
        stderr: &mut impl Write,
        failed: &mut Option<Envelope>,
    ) -> ControlFlow<()> {
        let requests: Vec<_> = self
            .pending
            .iter()
            .map(|pending| Request {
                argument: &pending.reference,
                attempts: &pending.attempts,
                host: &pending.reference.host,
            })
            .collect();
        let deadline = self.schedule.call_deadline;
        let landed = self.schedule.make(
            clock,
            &requests,
            |reference| backends.of(reference.forge).resolve(reference, deadline),
            Schedule::answered,
            |_, _, _| ControlFlow::Continue(()),
        );
        for (mut pending, landed) in mem::take(&mut self.pending).into_iter().zip(landed) {
            let Some(Landed {
                answer,
                at,
                started,
                wait,
            }) = landed
            else {
                self.pending.push(pending);
                continue;
            };
            let host = &pending.reference.host;
            if let Some(until) = wait {
                notify_wait(stderr, host, until);
            }
            let target = match answer {
                Ok((target, _)) => target,
                Err(failure) => {
                    let call = Call {
                        kind: "resolve",
                        name: pending.given,
                        started,
                    };
                    let attempts = &mut pending.attempts;
                    settle(
                        self.schedule.failed(attempts, &call, failure, at, stderr),
                        failed,
                    )?;
                    self.pending.push(pending);
                    continue;
                }
            };
            if let Err(failure) = target::check_host(pending.given, &pending.reference, &target) {
                failed.get_or_insert(Envelope::from_failure(failure, pending.given));
                continue;
            }
            if !condition::fit(conditions, target.kind) {
                failed.get_or_insert(unfit(&target));
                continue;
            }
            self.track(file, target, pending.order, at);
        }
        ControlFlow::Continue(())
    }

    /// Looks up the hosts' viewers that are due; breaks when the deadline killed a call.
    fn look_up_due(
        &mut self,
        backends: &Backends,
        clock: &impl Clock,
        stderr: &mut impl Write,
        failed: &mut Option<Envelope>,
    ) -> ControlFlow<()> {
        let requests: Vec<_> = self
            .viewers
            .iter()
            .filter(|viewer| viewer.id.is_none())
            .map(|viewer| Request {
                argument: (viewer.forge, viewer.host.as_str()),
                attempts: &viewer.attempts,
                host: &viewer.host,
            })
            .collect();
        let deadline = self.schedule.call_deadline;
        let landed = self.schedule.make(
            clock,
            &requests,
            |(forge, host)| backends.of(*forge).viewer(host, deadline),
            Schedule::answered,
            |_, _, _| ControlFlow::Continue(()),
        );
        let unknown = self.viewers.iter_mut().filter(|viewer| viewer.id.is_none());
        for (viewer, landed) in unknown.zip(landed) {
            let Some(Landed {
                answer,
                at,
                started,
                wait,
            }) = landed
            else {
                continue;
            };
            if let Some(until) = wait {
                notify_wait(stderr, &viewer.host, until);
            }
            match answer {
                Ok((id, _)) => viewer.id = Some(id),
                Err(failure) => {
                    let resolved = self
                        .tracked
                        .iter()
                        .find(|tracked| tracked.target.host == viewer.host);
                    let call = Call {
                        kind: "viewer lookup",
                        name: resolved.map_or(&viewer.name, |tracked| &tracked.target.url),
                        started,
                    };
                    let attempts = &mut viewer.attempts;
                    settle(
                        self.schedule.failed(attempts, &call, failure, at, stderr),
                        failed,
                    )?;
                }
            }
        }
        ControlFlow::Continue(())
    }

    /// Tracks `target` from the name at `order`, or moves an earlier-resolved one up to it.
    fn track(&mut self, file: &mut SnapshotFile, target: Target, order: usize, now: SystemTime) {
        match self
            .tracked
            .iter_mut()
            .find(|tracked| tracked.target.url == target.url)
        {
            Some(known) => known.order = known.order.min(order),
            None => self.tracked.push(Tracked {
                attempts: Attempts::new(now),
                evaluated: false,
                order,
                polled: None,
                stored: target::baseline(file, &target),
                target,
            }),
        }
        self.tracked.sort_by_key(|tracked| tracked.order);
    }
}

fn unfit(target: &Target) -> Envelope {
    Envelope::failed(envelope::Error {
        kind: ErrorKind::ConditionUnfit,
        forge: None,
        target: Some(target.url.clone()),
        message: format!(
            "{} can't meet any condition: every condition tests a field its summary doesn't \
             carry",
            target.url
        ),
    })
}

/// Records `fallout` in `failed`, breaking when the deadline killed the call.
fn settle(fallout: Fallout, failed: &mut Option<Envelope>) -> ControlFlow<()> {
    match fallout {
        Fallout::Deadline => return ControlFlow::Break(()),
        Fallout::End(envelope) => {
            failed.get_or_insert(envelope);
        }
        Fallout::Retry => {}
    }
    ControlFlow::Continue(())
}

/// Whether `host`'s targets may be polled: its viewer is known, or no rule needs one.
fn pollable(viewers: &[Viewer], host: &str) -> bool {
    viewer_on(viewers, host).is_none_or(|viewer| viewer.id.is_some())
}

fn viewer_on<'v>(viewers: &'v [Viewer], host: &str) -> Option<&'v Viewer> {
    viewers.iter().find(|viewer| viewer.host == host)
}

/// When a spent quota refills, if that is still to come.
fn refill(hints: Hints, now: SystemTime) -> Option<SystemTime> {
    hints.reset.filter(|reset| *reset > now)
}

/// When each host may next be called, and how a target's polls are spaced.
struct Schedule {
    call_deadline: Option<SystemTime>,
    deadline: Option<SystemTime>,
    give_up_after: u32,
    hosts: HashMap<String, Cooldown>,
    interval: Duration,
    /// `--timeout 0`: one round, its calls held for nothing.
    once: bool,
}

/// A host's rate-limit standing since calls last polled it with none limited.
#[derive(Default)]
struct Cooldown {
    /// Times calls made together were rate limited with no wait named, or one of zero.
    backoffs: u32,
    until: Option<SystemTime>,
    verdict: Verdict,
}

/// What calls made together say of their host's backoff; the greatest decides, in whatever order
/// they land.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Verdict {
    #[default]
    Silent,
    Polled,
    LimitedNamingWait,
    LimitedNamingNone,
}

impl Schedule {
    fn new(args: &Args, deadline: Option<SystemTime>) -> Self {
        let once = args.timeout.is_some_and(|timeout| timeout.is_zero());
        Self {
            // `--timeout 0` polls once, so its already-passed deadline must not kill that poll.
            call_deadline: deadline.filter(|_| !once),
            deadline,
            give_up_after: if once { 1 } else { GIVE_UP_AFTER },
            hosts: HashMap::new(),
            interval: args.interval,
            once,
        }
    }

    /// Makes each request that is due now on a thread of its own, and returns what landed in the
    /// order of `requests`. `pace` applies a success to its host's cooldown.
    ///
    /// A request is left unmade once its host's cooldown starts, the deadline kills a call, or
    /// `land`, called with each success as it arrives, breaks.
    fn make<T: Sync, A: Send>(
        &mut self,
        clock: &impl Clock,
        requests: &[Request<T>],
        call: impl Fn(&T) -> Result<(A, Hints), Failure> + Sync,
        pace: fn(&mut Self, &str, Hints, SystemTime) -> Option<SystemTime>,
        mut land: impl FnMut(&T, &A, SystemTime) -> ControlFlow<()>,
    ) -> Vec<Option<Landed<A>>> {
        let now = clock.now();
        let mut waiting: Vec<_> = requests
            .iter()
            .enumerate()
            .filter(|(_, request)| self.due(request.host, request.attempts) <= now)
            .collect();
        let mut landed: Vec<_> = requests.iter().map(|_| None).collect();
        let mut in_flight: HashMap<&str, usize> = HashMap::new();
        let (sender, answers) = mpsc::channel();
        thread::scope(|scope| {
            loop {
                waiting.retain(|&(index, request)| {
                    let calls = in_flight.entry(request.host).or_default();
                    let started = clock.now();
                    if *calls == CALLS_PER_HOST
                        || self.due(request.host, request.attempts) > started
                    {
                        return true;
                    }
                    *calls += 1;
                    let (call, sender) = (&call, sender.clone());
                    scope.spawn(move || {
                        // A panic that sent nothing would leave the round waiting for an answer.
                        let answer =
                            panic::catch_unwind(AssertUnwindSafe(|| call(&request.argument)));
                        sender.send((index, started, answer))
                    });
                    false
                });
                if in_flight.values().all(|calls| *calls == 0) {
                    break;
                }
                let (index, started, answer) = answers.recv().expect("`sender` outlives the loop");
                let answer = answer.unwrap_or_else(|panic| panic::resume_unwind(panic));
                let at = clock.now();
                let Request { argument, host, .. } = &requests[index];
                *in_flight.entry(host).or_default() -= 1;
                let wait = match &answer {
                    Ok((value, hints)) => {
                        if land(argument, value, at).is_break() {
                            waiting.clear();
                        }
                        pace(self, host, *hints, at)
                    }
                    Err(Failure::RateLimited { hints, .. }) => self.rate_limited(host, *hints, at),
                    Err(Failure::TimedOut) => {
                        waiting.clear();
                        None
                    }
                    Err(Failure::Fatal { .. } | Failure::Transient { .. }) => None,
                };
                landed[index] = Some(Landed {
                    answer,
                    at,
                    started,
                    wait,
                });
            }
        });
        self.settle_backoffs();
        let mut noted = HashSet::new();
        for (request, landed) in requests.iter().zip(&mut landed) {
            if let Some(landed) = landed
                && landed.wait.is_some()
            {
                let first = noted.insert(request.host);
                landed.wait = self.hosts[request.host].until.filter(|_| first);
            }
        }
        landed
    }

    /// `next`, unless `host`'s cooldown outlasts it: a quick retry then gives way to its slot.
    fn due(&self, host: &str, attempts: &Attempts) -> SystemTime {
        let cooldown = self.hosts.get(host).and_then(|cooldown| cooldown.until);
        cooldown
            .filter(|until| *until > attempts.next)
            .map_or(attempts.next, |until| until.max(attempts.spaced))
    }

    /// The interval, stretched to whatever the forge asked for.
    fn spacing(&self, hints: Hints) -> Duration {
        self.interval.max(hints.asked())
    }

    /// Records a complete successful poll at `now`: a spent quota holds the host until the refill
    /// it returns, unless `once`.
    fn polled(&mut self, host: &str, hints: Hints, now: SystemTime) -> Option<SystemTime> {
        let cooldown = self.hosts.entry(host.to_owned()).or_default();
        cooldown.verdict = cooldown.verdict.max(Verdict::Polled);
        if self.once {
            return None;
        }
        self.pause(host, refill(hints, now))
    }

    /// Holds `host` after a successful startup call at `now` for its `retry-after` and spent
    /// quota, returning the quota's refill, unless `once`.
    fn answered(&mut self, host: &str, hints: Hints, now: SystemTime) -> Option<SystemTime> {
        if self.once {
            return None;
        }
        let reset = refill(hints, now);
        self.pause(host, hints.retry_after.map(|after| now + after).max(reset));
        reset
    }

    /// Extends `host`'s cooldown after a successful call to `until`, which it returns.
    fn pause(&mut self, host: &str, until: Option<SystemTime>) -> Option<SystemTime> {
        let cooldown = self.hosts.entry(host.to_owned()).or_default();
        // A rate limit that landed first may hold the host for longer.
        cooldown.until = cooldown.until.max(until);
        until
    }

    /// Records `call` failing at `now`: a rate limit waits out its host's cooldown, a transient
    /// failure is retried until the give-up count, and anything else ends the run.
    fn failed(
        &mut self,
        attempts: &mut Attempts,
        call: &Call,
        failure: Failure,
        now: SystemTime,
        stderr: &mut impl Write,
    ) -> Fallout {
        // One held up until the retry due at the interval stands in for it.
        let quick = call.started < attempts.spaced;
        if quick {
            attempts.quick_retries += 1;
        }
        match failure {
            Failure::TimedOut => Fallout::Deadline,
            Failure::RateLimited { .. } => Fallout::Retry,
            Failure::Transient { hints, message, .. }
                if quick || attempts.failures + 1 < self.give_up_after =>
            {
                let wait = self.retry(attempts, call, hints, quick, now);
                notify_retry(stderr, call, wait, &message);
                Fallout::Retry
            }
            failure => Fallout::End(Envelope::from_failure(failure, call.name)),
        }
    }

    fn retry(
        &self,
        attempts: &mut Attempts,
        call: &Call,
        hints: Hints,
        quick: bool,
        now: SystemTime,
    ) -> Duration {
        let failed_fast = now
            .duration_since(call.started)
            .is_ok_and(|took| took <= QUICK_FAILURE_MAX);
        if !quick {
            attempts.failures += 1;
        }
        // A slow quick retry that ran past its slot must not be called again at once.
        if !quick || (!failed_fast && attempts.spaced <= now) {
            attempts.spaced = now + self.interval;
        }
        attempts.spaced = attempts.spaced.max(now + hints.asked());
        attempts.next = attempts.spaced;
        if failed_fast && let Some(wait) = QUICK_RETRIES.get(attempts.quick_retries) {
            attempts.next = attempts.spaced.min(now + hints.asked().max(*wait));
        }
        attempts.next.duration_since(now).unwrap_or_default()
    }

    /// When the host may be called again: a `retry-after` above zero, the quota reset, or a
    /// doubling backoff, unless it is held for longer already; `once` holds nothing.
    fn rate_limited(&mut self, host: &str, hints: Hints, now: SystemTime) -> Option<SystemTime> {
        if self.once {
            return None;
        }
        let cooldown = self.hosts.entry(host.to_owned()).or_default();
        let named = hints
            .retry_after
            .filter(|after| !after.is_zero())
            .map(|after| now + after)
            .or(refill(hints, now));
        let (until, verdict) = match named {
            Some(until) => (until, Verdict::LimitedNamingWait),
            None => (now + backoff(cooldown.backoffs), Verdict::LimitedNamingNone),
        };
        cooldown.until = cooldown.until.max(Some(until));
        cooldown.verdict = cooldown.verdict.max(verdict);
        cooldown.until
    }

    /// Moves each host's backoff on by what the calls that have all landed said of it.
    fn settle_backoffs(&mut self) {
        for cooldown in self.hosts.values_mut() {
            match mem::take(&mut cooldown.verdict) {
                Verdict::Silent | Verdict::LimitedNamingWait => {}
                Verdict::Polled => cooldown.backoffs = 0,
                Verdict::LimitedNamingNone => cooldown.backoffs += 1,
            }
        }
    }
}

/// The wait after a rate limit naming none, `backoffs` of them having come before it.
fn backoff(backoffs: u32) -> Duration {
    RATE_LIMIT_WAIT
        .saturating_mul(2u32.saturating_pow(backoffs))
        .min(RATE_LIMIT_WAIT_MAX)
}

fn notify_retry(stderr: &mut impl Write, call: &Call, wait: Duration, reason: &str) {
    let Call { kind, name, .. } = call;
    let wait = wait.as_secs();
    let _ = writeln!(
        stderr,
        "babysit: {kind} failed for {name}, retrying in {wait}s: {reason}"
    );
}

fn notify_wait(stderr: &mut impl Write, host: &str, until: SystemTime) {
    let until = rfc3339(until);
    let _ = writeln!(
        stderr,
        "babysit: rate limited on {host}, waiting until {until}"
    );
}

fn entry(target: &Target, snapshot: Snapshot) -> Entry {
    Entry {
        forge_id: target.forge_id.clone(),
        url: target.url.clone(),
        snapshot,
    }
}

/// Deletes the snapshot file at `path`, touching no forge.
pub fn forget(path: &Path, stdout: &mut impl Write) -> Result<u8, UsageError> {
    match snapshot_file::forget(path) {
        Ok(()) => Ok(EXIT_FORGOTTEN),
        Err(error) => {
            let envelope = snapshot_file_failure(path, error)?;
            Ok(print(&envelope, stdout, None, &mut io::sink()))
        }
    }
}

fn snapshot_file_failure(path: &Path, error: snapshot_file::Error) -> Result<Envelope, UsageError> {
    let (kind, message) = match error {
        snapshot_file::Error::Invalid(message) => return Err(UsageError(message)),
        snapshot_file::Error::LockHeld => (
            ErrorKind::LockHeld,
            format!("{} is locked by another babysit run", path.display()),
        ),
        snapshot_file::Error::Io(error) => (
            ErrorKind::SnapshotIo,
            format!("{}: {error}", path.display()),
        ),
    };
    Ok(local_failure(kind, message))
}

fn local_failure(kind: ErrorKind, message: String) -> Envelope {
    Envelope::failed(envelope::Error {
        kind,
        forge: None,
        target: None,
        message,
    })
}

fn unresolved(given: &str, error: target::Error) -> Result<Envelope, UsageError> {
    let envelope = match error {
        target::Error::Fatal {
            forge,
            kind,
            message,
        } => Envelope::failed(envelope::Error {
            kind,
            forge,
            target: Some(given.to_owned()),
            message,
        }),
        target::Error::TimedOut => Envelope::ended(Outcome::TimedOut),
        target::Error::Usage(message) => return Err(UsageError(message)),
    };
    Ok(envelope)
}

/// Writes the envelope, returning the run's exit code.
fn print(
    envelope: &Envelope,
    stdout: &mut impl Write,
    out: Option<&Path>,
    stderr: &mut impl Write,
) -> u8 {
    if wrote(envelope, stdout, out, stderr) {
        envelope.exit_code()
    } else {
        EXIT_ERROR
    }
}

/// Whether the envelope was written; a failed `--out` notes why on stderr, while a failed stdout
/// has nowhere better to say so.
fn wrote(
    envelope: &Envelope,
    stdout: &mut impl Write,
    out: Option<&Path>,
    stderr: &mut impl Write,
) -> bool {
    let Err(error) = envelope.write(stdout) else {
        return true;
    };
    if let Some(out) = out {
        let _ = writeln!(
            stderr,
            "babysit: could not write {}: {error}",
            out.display()
        );
    }
    false
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs::{self, File};
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process;
    use std::sync::Mutex;
    use std::time::{Duration, Instant, UNIX_EPOCH};

    use serde_json::{Value, json};

    use super::*;
    use crate::envelope::{BRIEF_BODY_CHARS, Forge};
    use crate::exec::{Output, Script};
    use crate::forge::{
        Absence, Account, Assessment, Merge, TargetKind, TargetState, check, octocat, on, poll,
    };
    use crate::out_file::OutFile;
    use crate::reference::{self, Locus, Reference};

    const ENTERPRISE: &str = "https://ghe.example.com/o/r/pull/3";
    const HOST: &str = "github.com";
    const ISSUE: &str = "https://github.com/o/r/issues/7";
    const JOB: &str = "https://gitlab.com/g/p/-/jobs/4";
    const NODE_ID: &str = "PR_1";
    const OTHER: &str = "https://github.com/o/r/pull/2";
    const SETTLED: &str = "colour=green,red,amber";
    /// How long a poll waits for another in flight beside it before failing its test.
    const SIBLING_LIMIT: Duration = Duration::from_secs(10);
    const STARTED: u64 = 1_792_523_957;
    const URL: &str = "https://github.com/o/r/pull/1";
    const VIEWER_ID: &str = "U_1";

    struct FakeClock(Mutex<SystemTime>);

    impl Clock for FakeClock {
        fn now(&self) -> SystemTime {
            *self.0.lock().unwrap()
        }

        fn sleep_until(&self, until: SystemTime) {
            let mut now = self.0.lock().unwrap();
            *now = until.max(*now);
        }
    }

    /// The target a poll must name, and its answer.
    type Step = (
        &'static str,
        Box<dyn FnOnce(&FakeClock) -> Result<(Poll, Hints), Failure> + Send>,
    );

    struct FakeBackend<'a> {
        clock: &'a FakeClock,
        /// Each call's target and its time in seconds since the run started.
        log: Mutex<Vec<(String, u64)>>,
        polls: Mutex<Vec<Step>>,
        /// What `resolve` answers for a name as given, each `Ok` its success's hints, before
        /// succeeding without any.
        resolves: Mutex<Vec<(&'static str, Result<Hints, Failure>)>>,
        /// What `viewer` answers for a host, as `resolves` does.
        viewers: Mutex<Vec<(&'static str, Result<Hints, Failure>)>>,
    }

    /// Takes the first answer scripted for `key`.
    fn take<A>(script: &Mutex<Vec<(&'static str, A)>>, key: &str) -> Option<A> {
        let mut script = script.lock().unwrap();
        let index = script.iter().position(|(scripted, _)| *scripted == key)?;
        Some(script.remove(index).1)
    }

    impl Backend for FakeBackend<'_> {
        fn resolve(
            &self,
            reference: &Reference,
            _: Option<SystemTime>,
        ) -> Result<(Target, Hints), Failure> {
            let hints = take(&self.resolves, &reference.given).unwrap_or(Ok(Hints::default()))?;
            let Reference {
                forge,
                host,
                locus:
                    Locus::Numbered {
                        kind,
                        number,
                        project,
                    },
                ..
            } = reference
            else {
                unreachable!("the run tests name no Slack thread");
            };
            let (id, path) = match (forge, kind) {
                (Forge::GitHub, TargetKind::ChangeRequest) => ("PR", "pull"),
                (Forge::GitHub, TargetKind::Issue) => ("I", "issues"),
                (Forge::GitHub, TargetKind::Job | TargetKind::Pipeline) => {
                    unreachable!("only a GitLab URL names a job or pipeline")
                }
                (Forge::GitLab, TargetKind::Job) => ("JOB", "-/jobs"),
                (Forge::GitLab, TargetKind::Pipeline) => ("PIPELINE", "-/pipelines"),
                (Forge::GitLab, _) => ("MR", "-/merge_requests"),
                (Forge::Slack, _) => unreachable!("the run tests name no Slack thread"),
            };
            let target = Target {
                forge: *forge,
                forge_id: format!("{id}_{number}"),
                host: host.clone(),
                kind: *kind,
                url: format!("https://{host}/{project}/{path}/{number}"),
            };
            Ok((target, hints))
        }

        fn poll(
            &self,
            target: &Target,
            _: Option<&Poll>,
            _: Option<SystemTime>,
        ) -> Result<(Poll, Hints), Failure> {
            self.log
                .lock()
                .unwrap()
                .push((target.url.clone(), elapsed(self.clock)));
            take(&self.polls, &target.url).expect("unexpected poll")(self.clock)
        }

        fn viewer(&self, host: &str, _: Option<SystemTime>) -> Result<(String, Hints), Failure> {
            let hints = take(&self.viewers, host).unwrap_or(Ok(Hints::default()))?;
            Ok((VIEWER_ID.to_owned(), hints))
        }
    }

    impl Drop for FakeBackend<'_> {
        fn drop(&mut self) {
            if !std::thread::panicking() {
                assert!(
                    self.polls.lock().unwrap().is_empty(),
                    "polls left in the script"
                );
                assert!(
                    self.resolves.lock().unwrap().is_empty(),
                    "resolves left in the script"
                );
                assert!(
                    self.viewers.lock().unwrap().is_empty(),
                    "viewers left in the script"
                );
            }
        }
    }

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Sandbox {
        dir: PathBuf,
    }

    impl Sandbox {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("babysit-{}-{name}", process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self { dir }
        }

        fn snapshot(&self) -> PathBuf {
            self.dir.join("snapshot.json")
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o755));
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn start() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(STARTED)
    }

    fn at(seconds: u64) -> SystemTime {
        start() + Duration::from_secs(seconds)
    }

    fn elapsed(clock: &FakeClock) -> u64 {
        clock.now().duration_since(start()).unwrap().as_secs()
    }

    fn returns(url: &'static str, poll: Poll) -> Step {
        paced(url, poll, Hints::default())
    }

    fn paced(url: &'static str, poll: Poll, hints: Hints) -> Step {
        step(url, Ok((poll, hints)))
    }

    fn fails(url: &'static str, failure: Failure) -> Step {
        step(url, Err(failure))
    }

    /// A step that takes `seconds` of the fake clock before answering.
    fn slow(url: &'static str, seconds: u64, result: Result<(Poll, Hints), Failure>) -> Step {
        let answer = move |clock: &FakeClock| {
            clock.sleep_until(clock.now() + Duration::from_secs(seconds));
            result
        };
        (url, Box::new(answer))
    }

    fn step(url: &'static str, result: Result<(Poll, Hints), Failure>) -> Step {
        (url, Box::new(move |_| result))
    }

    thread_local! {
        /// Dropped as the call's thread ends, which is after its answer is sent.
        static ANSWERED: Cell<Option<mpsc::Sender<()>>> = const { Cell::new(None) };
    }

    /// Polls made together whose answers land in the order of `steps`.
    fn in_turn(steps: impl IntoIterator<Item = Step>) -> Vec<Step> {
        let mut previous: Option<mpsc::Receiver<()>> = None;
        let ordered = steps.into_iter().map(|(url, answer)| {
            let (answered, next) = mpsc::channel();
            let turn = previous.replace(next);
            let answer = move |clock: &FakeClock| {
                if let Some(turn) = turn {
                    let ended = turn.recv_timeout(SIBLING_LIMIT);
                    assert_eq!(ended, Err(mpsc::RecvTimeoutError::Disconnected));
                }
                ANSWERED.set(Some(answered));
                answer(clock)
            };
            (url, Box::new(answer) as _)
        });
        ordered.collect()
    }

    fn auth_failure() -> Failure {
        Failure::Fatal {
            forge: Forge::GitHub,
            kind: ErrorKind::Auth,
            message: "gh auth login".to_owned(),
        }
    }

    fn transient(reason: &str) -> Failure {
        Failure::Transient {
            forge: Forge::GitHub,
            hints: Hints::default(),
            message: reason.to_owned(),
        }
    }

    fn rate_limited(hints: Hints) -> Failure {
        Failure::RateLimited {
            forge: Forge::GitHub,
            hints,
        }
    }

    fn args(targets: &[&str], snapshot: &Path, timeout: Option<u64>) -> Args {
        Args {
            brief: false,
            ignore: Vec::new(),
            on: Vec::new(),
            out: None,
            until: Vec::new(),
            targets: targets
                .iter()
                .map(|target| reference::parse_name(target).unwrap())
                .collect(),
            snapshot: snapshot.to_owned(),
            interval: Duration::from_secs(30),
            timeout: timeout.map(Duration::from_secs),
        }
    }

    fn seed(snapshot: &Path, url: &str, forge_id: &str, ids: &[&str]) {
        seed_snapshot(
            snapshot,
            url,
            forge_id,
            Snapshot::first(poll(ids), UNIX_EPOCH),
        );
    }

    fn seed_snapshot(path: &Path, url: &str, forge_id: &str, snapshot: Snapshot) {
        let mut file = SnapshotFile::open(path).unwrap();
        file.save([Entry {
            forge_id: forge_id.to_owned(),
            url: url.to_owned(),
            snapshot,
        }])
        .unwrap();
    }

    /// Polls are each target with its second since the start; `ended` is the run's last second.
    struct Ran {
        code: Result<u8, UsageError>,
        ended: u64,
        polls: Vec<(String, u64)>,
        stderr: String,
    }

    /// The answers of the calls before the first poll.
    #[derive(Default)]
    struct Startup {
        resolves: Vec<(&'static str, Result<Hints, Failure>)>,
        viewers: Vec<(&'static str, Result<Hints, Failure>)>,
    }

    fn run_into(args: &Args, startup: Startup, polls: Vec<Step>, stdout: &mut impl Write) -> Ran {
        let clock = FakeClock(Mutex::new(start()));
        let backend = FakeBackend {
            clock: &clock,
            log: Mutex::default(),
            polls: Mutex::new(polls),
            resolves: Mutex::new(startup.resolves),
            viewers: Mutex::new(startup.viewers),
        };
        let mut stderr = Vec::new();
        let code = run(
            args,
            &Backends {
                github: &backend,
                gitlab: &backend,
                slack: &backend,
            },
            &Script::new([]),
            &clock,
            stdout,
            &mut stderr,
        );
        let mut polls = mem::take(&mut *backend.log.lock().unwrap());
        polls.sort_by_key(|(url, second)| (*second, url.clone()));
        Ran {
            code,
            ended: elapsed(&clock),
            polls,
            stderr: String::from_utf8(stderr).unwrap(),
        }
    }

    struct Traced {
        code: u8,
        ended: u64,
        envelope: Value,
        polls: Vec<(String, u64)>,
        stderr: String,
    }

    fn trace(args: &Args, polls: Vec<Step>) -> Traced {
        trace_starting(args, Startup::default(), polls)
    }

    fn trace_starting(args: &Args, startup: Startup, polls: Vec<Step>) -> Traced {
        let mut stdout = Vec::new();
        let ran = run_into(args, startup, polls, &mut stdout);
        Traced {
            code: ran.code.unwrap(),
            ended: ran.ended,
            envelope: serde_json::from_slice(&stdout).unwrap(),
            polls: ran.polls,
            stderr: ran.stderr,
        }
    }

    fn watch_into(
        args: &Args,
        polls: Vec<Step>,
        stdout: &mut impl Write,
    ) -> (Result<u8, UsageError>, String) {
        let ran = run_into(args, Startup::default(), polls, stdout);
        (ran.code, ran.stderr)
    }

    fn watch(args: &Args, polls: Vec<Step>) -> (u8, Value) {
        let mut stdout = Vec::new();
        let (code, stderr) = watch_into(args, polls, &mut stdout);
        assert_eq!(stderr, "");
        (code.unwrap(), serde_json::from_slice(&stdout).unwrap())
    }

    fn saved(snapshot: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(snapshot).unwrap()).unwrap()
    }

    fn summary(url: &str) -> Value {
        json!({
            "target": url,
            "state": "open",
            "head": "abc123",
            "colour": null,
            "absent_ci": false,
            "merge": null,
            "unresolved_threads": 0,
        })
    }

    fn timed_out(targets: &[Value]) -> Value {
        json!({ "outcome": "timed_out", "events": [], "targets": targets, "error": null })
    }

    #[test]
    fn each_target_is_resolved_and_polled_by_its_forges_backend() {
        let sandbox = Sandbox::new("routing");
        let merge_request = "https://gitlab.com/g/sub/p/-/merge_requests/4";
        let clock = FakeClock(Mutex::new(start()));
        let backend = |polls: Vec<Step>| FakeBackend {
            clock: &clock,
            log: Mutex::default(),
            polls: Mutex::new(polls),
            resolves: Mutex::default(),
            viewers: Mutex::default(),
        };
        let github = backend(vec![returns(URL, poll(&[]))]);
        let gitlab = backend(vec![returns(merge_request, poll(&[]))]);
        let backends = Backends {
            github: &github,
            gitlab: &gitlab,
            slack: &github,
        };

        let code = run(
            &args(&[merge_request, URL], &sandbox.snapshot(), Some(0)),
            &backends,
            &Script::new([]),
            &clock,
            &mut Vec::new(),
            &mut Vec::new(),
        );

        assert_eq!(code.unwrap(), 3);
        assert_eq!(*github.log.lock().unwrap(), [(URL.to_owned(), 0)]);
        assert_eq!(*gitlab.log.lock().unwrap(), [(merge_request.to_owned(), 0)]);
    }

    #[test]
    fn a_first_run_with_timeout_zero_saves_the_baseline_and_times_out() {
        let sandbox = Sandbox::new("first-run");

        let (code, envelope) = watch(
            &args(&[URL], &sandbox.snapshot(), Some(0)),
            vec![returns(URL, poll(&["1"]))],
        );

        assert_eq!(code, 3);
        assert_eq!(envelope, timed_out(&[summary(URL)]));
        assert_eq!(
            saved(&sandbox.snapshot()),
            json!({
                "version": 1,
                "targets": {
                    URL: {
                        "forge_id": NODE_ID,
                        "url": URL,
                        "snapshot": {
                            "comments": [{
                                "actor": { "bot": null, "login": "octocat" },
                                "at": "2026-10-20T19:00:00Z",
                                "body": "comment 1",
                                "edited_at": null,
                                "editor": null,
                                "id": "1",
                                "reply_to": null,
                                "review_id": null,
                                "url": format!("{URL}#issuecomment-1"),
                            }],
                            "head": "abc123",
                            "reviews": [],
                            "state": "open",
                            "threads": [],
                        },
                    },
                },
            }),
        );
    }

    #[test]
    fn a_first_run_saves_its_baseline_while_another_call_is_in_flight() {
        let sandbox = Sandbox::new("baseline-at-once");
        let snapshot = sandbox.snapshot();
        let check = move |_: &FakeClock| {
            let started = Instant::now();
            while !snapshot.exists() {
                assert!(started.elapsed() < SIBLING_LIMIT, "no baseline saved");
                thread::yield_now();
            }
            assert_eq!(
                saved(&snapshot)["targets"][URL]["snapshot"],
                json!(poll(&["1"]))
            );
            Err(Failure::TimedOut)
        };

        let (code, envelope) = watch(
            &args(&[URL, OTHER], &sandbox.snapshot(), Some(600)),
            vec![returns(URL, poll(&["1"])), (OTHER, Box::new(check))],
        );

        assert_eq!(code, 3);
        assert_eq!(envelope, timed_out(&[summary(URL)]));
    }

    #[test]
    fn a_later_run_wakes_on_a_new_comment_then_saves() {
        let sandbox = Sandbox::new("wake");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);

        let (code, envelope) = watch(
            &args(&[URL], &sandbox.snapshot(), None),
            vec![returns(URL, poll(&["1"])), returns(URL, poll(&["1", "2"]))],
        );

        assert_eq!(code, 0);
        assert_eq!(
            envelope,
            json!({
                "outcome": "woke",
                "events": [{
                    "kind": "comment.created",
                    "comment_id": "2",
                    "body": "comment 2",
                    "url": format!("{URL}#issuecomment-2"),
                    "at": "2026-10-20T19:00:00Z",
                    "actor": { "bot": null, "login": "octocat" },
                    "target": URL,
                    "observed_at": "2026-10-20T19:19:47Z",
                }],
                "targets": [summary(URL)],
                "error": null,
            }),
        );
        assert_eq!(
            saved(&sandbox.snapshot())["targets"][URL]["snapshot"],
            json!(poll(&["1", "2"]))
        );
    }

    #[test]
    fn the_summary_carries_the_reported_mergeability() {
        let sandbox = Sandbox::new("merge-summary");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let conflicted = Poll {
            merge: Some(Merge::Conflicted),
            ..poll(&["1"])
        };

        let (code, envelope) = watch(
            &args(&[URL], &sandbox.snapshot(), Some(0)),
            vec![returns(URL, conflicted)],
        );

        let mut expected = summary(URL);
        expected["merge"] = json!("conflicted");
        assert_eq!(code, 3);
        assert_eq!(envelope["targets"], json!([expected]));
    }

    #[test]
    fn a_later_run_hides_mergeability_saved_for_an_earlier_head() {
        let sandbox = Sandbox::new("merge-head");
        let clean = Poll {
            merge: Some(Merge::Clean),
            ..poll(&["1"])
        };
        seed_snapshot(
            &sandbox.snapshot(),
            URL,
            NODE_ID,
            Snapshot::first(clean, UNIX_EPOCH),
        );
        let pushed = Poll {
            head: Some("def456".to_owned()),
            ..poll(&["1"])
        };

        let (_, envelope) = watch(
            &args(&[URL], &sandbox.snapshot(), Some(0)),
            vec![returns(URL, pushed)],
        );

        assert_eq!(envelope["targets"][0]["head"], "def456");
        assert_eq!(envelope["targets"][0]["merge"], Value::Null);
        assert_eq!(
            saved(&sandbox.snapshot())["targets"][URL]["snapshot"]["reported"]["merge_head"],
            "abc123"
        );
    }

    #[test]
    fn a_target_that_is_not_open_summarises_no_mergeability() {
        let sandbox = Sandbox::new("merged-summary");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let conflicted = Poll {
            merge: Some(Merge::Conflicted),
            ..poll(&["1"])
        };
        let merged = Poll {
            state: TargetState::Merged,
            ..conflicted.clone()
        };

        let (code, envelope) = watch(
            &args(&[URL], &sandbox.snapshot(), None),
            vec![returns(URL, conflicted), returns(URL, merged)],
        );

        let mut expected = summary(URL);
        expected["state"] = json!("merged");
        assert_eq!(code, 0);
        assert_eq!(envelope["targets"], json!([expected]));
        assert_eq!(
            saved(&sandbox.snapshot())["targets"][URL]["snapshot"]["reported"]["merge"],
            "conflicted"
        );
    }

    #[test]
    fn a_snapshot_file_from_0_6_1_resumes_without_reporting_red_ci_that_already_finished() {
        let sandbox = Sandbox::new("from-0.6.1");
        let recorded = json!({
            "version": 1,
            "targets": {
                URL: {
                    "forge_id": NODE_ID,
                    "url": URL,
                    "snapshot": {
                        "comments": [],
                        "head": "abc123",
                        "reviews": [],
                        "state": "open",
                        "threads": [],
                        "reported": {
                            "colour": "red",
                            "merge": "clean",
                            "merge_head": "abc123",
                        },
                    },
                },
            },
        });
        fs::write(sandbox.snapshot(), recorded.to_string()).unwrap();
        let red = on("abc123", vec![check("test", true, Assessment::Failed)]);

        let (code, envelope) = watch(
            &args(&[URL], &sandbox.snapshot(), Some(0)),
            vec![returns(URL, red)],
        );

        assert_eq!(code, 3);
        assert_eq!(envelope["events"], json!([]));
    }

    #[test]
    fn an_ignored_event_is_saved_as_seen_for_later_runs() {
        let sandbox = Sandbox::new("ignored");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let every_event = args(&[URL], &sandbox.snapshot(), Some(0));
        let ignoring = Args {
            ignore: vec![rule::parse("comment.created").unwrap()],
            ..args(&[URL], &sandbox.snapshot(), Some(0))
        };

        let (ignored, envelope) = watch(&ignoring, vec![returns(URL, poll(&["1", "2"]))]);
        let (later, _) = watch(&every_event, vec![returns(URL, poll(&["1", "2"]))]);

        assert_eq!(ignored, 3);
        assert_eq!(envelope, timed_out(&[summary(URL)]));
        assert_eq!(later, 3);
    }

    #[test]
    fn me_wakes_on_the_viewers_account_alone_whatever_its_login() {
        let sandbox = Sandbox::new("me");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let mut next = poll(&["1", "2", "3"]);
        next.comments[1].actor = Some(Account {
            id: Some(VIEWER_ID.to_owned()),
            ..octocat()
        });
        let mine = Args {
            on: vec![rule::parse("actor=@me").unwrap()],
            ..args(&[URL], &sandbox.snapshot(), Some(0))
        };

        let (code, envelope) = watch(&mine, vec![returns(URL, next)]);

        assert_eq!(code, 0);
        assert_eq!(envelope["events"].as_array().unwrap().len(), 1);
        assert_eq!(envelope["events"][0]["comment_id"], "2");
    }

    #[test]
    fn brief_rules_match_the_full_body_and_print_it_cut() {
        let sandbox = Sandbox::new("brief");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let long = format!("{}tail", "a".repeat(BRIEF_BODY_CHARS));
        let mut next = poll(&["1", "2", "3"]);
        next.comments[1].body = long.clone();
        let brief = Args {
            brief: true,
            on: vec![
                rule::parse(&format!("body^={long}")).unwrap(),
                rule::parse("body^=comment").unwrap(),
            ],
            ..args(&[URL], &sandbox.snapshot(), Some(0))
        };

        let (code, envelope) = watch(&brief, vec![returns(URL, next)]);

        assert_eq!(code, 0);
        let [cut, short] = &envelope["events"].as_array().unwrap()[..] else {
            panic!("expected two events");
        };
        assert_eq!(
            cut["body"],
            format!("{}…", "a".repeat(BRIEF_BODY_CHARS - 1))
        );
        assert_eq!(cut["truncated"], true);
        assert_eq!(short["body"], "comment 3");
        assert_eq!(short.get("truncated"), None);
    }

    #[test]
    fn timeout_zero_against_a_baseline_polls_once() {
        let sandbox = Sandbox::new("timeout-zero");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let once = args(&[URL], &sandbox.snapshot(), Some(0));

        let (quiet, _) = watch(&once, vec![returns(URL, poll(&["1"]))]);
        let (woke, envelope) = watch(&once, vec![returns(URL, poll(&["1", "2"]))]);

        assert_eq!(quiet, 3);
        assert_eq!(woke, 0);
        assert_eq!(envelope["events"][0]["comment_id"], "2");
    }

    #[test]
    fn the_timeout_ends_the_run_at_the_deadline() {
        let sandbox = Sandbox::new("timeout");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);

        let (code, envelope) = watch(
            &args(&[URL], &sandbox.snapshot(), Some(45)),
            vec![returns(URL, poll(&["1"])), returns(URL, poll(&["1"]))],
        );

        assert_eq!(code, 3);
        assert_eq!(envelope, timed_out(&[summary(URL)]));
    }

    #[test]
    fn a_call_killed_at_the_deadline_times_out_leaving_the_baseline() {
        let sandbox = Sandbox::new("killed");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let before = saved(&sandbox.snapshot());

        let (code, envelope) = watch(
            &args(&[URL], &sandbox.snapshot(), Some(600)),
            vec![fails(URL, Failure::TimedOut)],
        );

        assert_eq!(code, 3);
        assert_eq!(envelope, timed_out(&[]));
        assert_eq!(saved(&sandbox.snapshot()), before);
    }

    #[test]
    fn a_fatal_failure_reports_the_error() {
        let sandbox = Sandbox::new("fatal");
        let failure = fails(URL, auth_failure());

        let (code, envelope) = watch(&args(&[URL], &sandbox.snapshot(), None), vec![failure]);

        assert_eq!(code, 1);
        assert_eq!(
            envelope["error"],
            json!({ "kind": "auth", "forge": "github", "target": URL, "message": "gh auth login" }),
        );
    }

    #[test]
    fn a_remote_host_claimed_by_both_clis_is_auth_naming_the_target_as_given() {
        let sandbox = Sandbox::new("claimed-by-both");
        let args = args(&["#1"], &sandbox.snapshot(), None);
        let exec = Script::new([
            (
                "git remote -v".to_owned(),
                Ok(Output::exited(
                    0,
                    "origin\thttps://forge.example.com/o/r.git (fetch)\n\
                     origin\thttps://forge.example.com/o/r.git (push)\n",
                )),
            ),
            (
                "gh auth token --hostname forge.example.com".to_owned(),
                Ok(Output::exited(0, "gho_x\n")),
            ),
            (
                "glab config get token --host forge.example.com".to_owned(),
                Ok(Output::exited(0, "glpat-x\n")),
            ),
        ]);
        let clock = FakeClock(Mutex::new(start()));
        let backend = FakeBackend {
            clock: &clock,
            log: Mutex::default(),
            polls: Mutex::default(),
            resolves: Mutex::default(),
            viewers: Mutex::default(),
        };
        let mut stdout = Vec::new();

        let code = run(
            &args,
            &Backends {
                github: &backend,
                gitlab: &backend,
                slack: &backend,
            },
            &exec,
            &clock,
            &mut stdout,
            &mut Vec::new(),
        );

        let envelope: Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(code.unwrap(), 1);
        assert_eq!(envelope["error"]["kind"], "auth");
        assert_eq!(envelope["error"]["forge"], Value::Null);
        assert_eq!(envelope["error"]["target"], "#1");
        assert!(
            envelope["error"]["message"]
                .as_str()
                .unwrap()
                .contains("forge.example.com"),
        );
        assert!(!sandbox.snapshot().exists());
    }

    #[test]
    fn a_duration_past_the_clocks_reach_is_a_usage_error_before_any_write() {
        let sandbox = Sandbox::new("overflow");
        let out = sandbox.dir.join("out.json");
        let mut too_long = Args {
            out: Some(out.clone()),
            ..args(&[URL], &sandbox.snapshot(), Some(u64::MAX))
        };

        let (timeout, _) = watch_into(&too_long, vec![], &mut OutFile::new(&out));
        too_long.timeout = None;
        too_long.interval = Duration::from_secs(u64::MAX);
        let (interval, _) = watch_into(&too_long, vec![], &mut OutFile::new(&out));

        assert!(timeout.is_err());
        assert!(interval.is_err());
        assert_eq!(fs::read_dir(&sandbox.dir).unwrap().count(), 0);
    }

    #[test]
    fn a_held_lock_is_lock_held() {
        let sandbox = Sandbox::new("lock");
        let lock = File::create(sandbox.dir.join("snapshot.json.lock")).unwrap();
        lock.try_lock().unwrap();

        let (code, envelope) = watch(&args(&[URL], &sandbox.snapshot(), None), vec![]);

        assert_eq!(code, 1);
        assert_eq!(envelope["outcome"], "error");
        assert_eq!(envelope["error"]["kind"], "lock_held");
    }

    #[test]
    fn an_unreadable_or_other_version_snapshot_file_is_a_usage_error() {
        let sandbox = Sandbox::new("usage");
        for contents in [
            &b"not json"[..],
            br#"{"version": 2, "targets": {}}"#,
            b"\xff",
        ] {
            fs::write(sandbox.snapshot(), contents).unwrap();

            let (code, _) = watch_into(
                &args(&[URL], &sandbox.snapshot(), None),
                vec![],
                &mut Vec::new(),
            );

            assert!(code.is_err(), "{contents:?}");
            assert_eq!(fs::read(sandbox.snapshot()).unwrap(), contents);
        }
    }

    fn forget_into(snapshot: &Path) -> (Result<u8, UsageError>, String) {
        let mut stdout = Vec::new();
        let code = forget(snapshot, &mut stdout);
        (code, String::from_utf8(stdout).unwrap())
    }

    #[test]
    fn forgetting_a_snapshot_file_deletes_it_and_its_temp_file_but_keeps_the_lock() {
        let sandbox = Sandbox::new("forget");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        fs::write(sandbox.snapshot().with_added_extension("tmp"), "{").unwrap();

        let (code, stdout) = forget_into(&sandbox.snapshot());

        assert_eq!(code.unwrap(), 0);
        assert_eq!(stdout, "");
        let left: Vec<_> = fs::read_dir(&sandbox.dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["snapshot.json.lock"]);
    }

    #[test]
    fn forgetting_where_neither_the_file_nor_its_lock_exists_creates_nothing() {
        let sandbox = Sandbox::new("forget-nothing");

        for snapshot in [
            sandbox.snapshot(),
            sandbox.dir.join("missing/snapshot.json"),
        ] {
            let (code, stdout) = forget_into(&snapshot);

            assert_eq!(code.unwrap(), 0);
            assert_eq!(stdout, "");
        }
        assert_eq!(fs::read_dir(&sandbox.dir).unwrap().count(), 0);
    }

    #[test]
    fn forgetting_a_snapshot_file_another_run_holds_is_lock_held() {
        let sandbox = Sandbox::new("forget-lock");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let before = saved(&sandbox.snapshot());
        let _run = SnapshotFile::open(&sandbox.snapshot()).unwrap();

        let (code, stdout) = forget_into(&sandbox.snapshot());

        assert_eq!(code.unwrap(), 1);
        let envelope: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(envelope["error"]["kind"], "lock_held");
        assert_eq!(envelope["error"]["forge"], Value::Null);
        assert_eq!(envelope["error"]["target"], Value::Null);
        assert_eq!(saved(&sandbox.snapshot()), before);
    }

    #[test]
    fn forgetting_a_file_that_isnt_a_snapshot_file_is_a_usage_error() {
        let sandbox = Sandbox::new("forget-foreign");
        for contents in [
            &b"not json"[..],
            b"[]",
            br#"{"targets": {}}"#,
            br#"{"version": 1, "targets": []}"#,
            br#"{"version": "1", "targets": {}}"#,
        ] {
            fs::write(sandbox.snapshot(), contents).unwrap();

            let (code, stdout) = forget_into(&sandbox.snapshot());

            assert!(code.is_err(), "{contents:?}");
            assert_eq!(stdout, "");
            assert_eq!(fs::read(sandbox.snapshot()).unwrap(), contents);
        }
    }

    #[test]
    fn forgetting_a_snapshot_file_of_another_version_deletes_it() {
        let sandbox = Sandbox::new("forget-version");
        for contents in [
            r#"{"version": 0, "targets": {}}"#,
            r#"{"version": 2, "targets": {"u": {"shape": "unknown"}}}"#,
        ] {
            fs::write(sandbox.snapshot(), contents).unwrap();

            let (code, _) = forget_into(&sandbox.snapshot());

            assert_eq!(code.unwrap(), 0, "{contents}");
            assert!(!sandbox.snapshot().exists());
        }
    }

    #[test]
    fn forgetting_a_file_babysit_cannot_delete_is_snapshot_io() {
        let sandbox = Sandbox::new("forget-io");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        fs::set_permissions(&sandbox.dir, fs::Permissions::from_mode(0o555)).unwrap();

        let (code, stdout) = forget_into(&sandbox.snapshot());

        assert_eq!(code.unwrap(), 1);
        let envelope: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(envelope["error"]["kind"], "snapshot_io");
        assert!(sandbox.snapshot().exists());
    }

    #[test]
    fn a_run_after_forgetting_records_a_fresh_baseline() {
        let sandbox = Sandbox::new("forget-rerun");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        forget_into(&sandbox.snapshot()).0.unwrap();

        let (code, envelope) = watch(
            &args(&[URL], &sandbox.snapshot(), Some(0)),
            vec![returns(URL, poll(&["1", "2"]))],
        );

        assert_eq!(code, 3);
        assert_eq!(envelope, timed_out(&[summary(URL)]));
    }

    #[test]
    fn a_failed_stdout_write_exits_1_without_saving() {
        let sandbox = Sandbox::new("stdout");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let before = saved(&sandbox.snapshot());

        let (code, stderr) = watch_into(
            &args(&[URL], &sandbox.snapshot(), None),
            vec![returns(URL, poll(&["1", "2"]))],
            &mut FailingWriter,
        );

        assert_eq!(code.unwrap(), 1);
        assert_eq!(stderr, "");
        assert_eq!(saved(&sandbox.snapshot()), before);
    }

    #[test]
    fn an_out_file_holds_the_one_envelope_stdout_would_have_printed() {
        let printed = Sandbox::new("printed");
        let written = Sandbox::new("written");
        let out = written.dir.join("out.json");
        for sandbox in [&printed, &written] {
            seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        }

        let (printed_code, envelope) = watch(
            &args(&[URL], &printed.snapshot(), None),
            vec![returns(URL, poll(&["1", "2"]))],
        );
        let (written_code, stderr) = watch_into(
            &Args {
                out: Some(out.clone()),
                ..args(&[URL], &written.snapshot(), None)
            },
            vec![returns(URL, poll(&["1", "2"]))],
            &mut OutFile::new(&out),
        );

        assert_eq!(written_code.unwrap(), printed_code);
        assert_eq!(stderr, "");
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&out).unwrap()).unwrap(),
            envelope
        );
        assert_eq!(saved(&written.snapshot()), saved(&printed.snapshot()));
    }

    #[test]
    fn a_run_ending_without_an_envelope_leaves_no_earlier_runs_out_file() {
        let sandbox = Sandbox::new("stale");
        let out = sandbox.dir.join("out.json");
        fs::write(&out, "earlier").unwrap();

        let (code, _) = watch_into(
            &Args {
                out: Some(out.clone()),
                ..args(&[URL], &sandbox.snapshot(), Some(0))
            },
            vec![returns(URL, poll(&["1"]))],
            &mut FailingWriter,
        );

        assert_eq!(code.unwrap(), 1);
        assert!(!out.exists());
    }

    #[test]
    fn an_out_file_over_the_snapshot_file_is_a_usage_error_that_touches_nothing() {
        let sandbox = Sandbox::new("collide");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let before = saved(&sandbox.snapshot());
        let snapshot = sandbox.dir.join("./snapshot.json");

        let (code, _) = watch_into(
            &Args {
                out: Some(snapshot.clone()),
                ..args(&[URL], &sandbox.snapshot(), None)
            },
            Vec::new(),
            &mut OutFile::new(&snapshot),
        );

        assert!(code.is_err());
        assert_eq!(saved(&sandbox.snapshot()), before);
    }

    #[test]
    fn an_out_file_a_dangling_lock_link_leads_to_is_a_usage_error_once_locked() {
        let sandbox = Sandbox::new("lock-link");
        let out = sandbox.dir.join("wait.json");
        std::os::unix::fs::symlink(&out, sandbox.dir.join("snapshot.json.lock")).unwrap();

        let (code, _) = watch_into(
            &Args {
                out: Some(out.clone()),
                ..args(&[URL], &sandbox.snapshot(), None)
            },
            Vec::new(),
            &mut OutFile::new(&out),
        );

        assert!(code.is_err());
        assert!(out.exists());
    }

    #[test]
    fn an_early_failure_that_cannot_write_its_out_file_says_so_on_stderr() {
        let sandbox = Sandbox::new("early-out");
        let out = sandbox.dir.join("missing/out.json");

        let (code, stderr) = watch_into(
            &Args {
                out: Some(out.clone()),
                ..args(&[URL], &sandbox.dir.join("missing/s.json"), None)
            },
            Vec::new(),
            &mut OutFile::new(&out),
        );

        assert_eq!(code.unwrap(), 1);
        assert!(stderr.starts_with(&format!("babysit: could not write {}: ", out.display())));
    }

    #[test]
    fn an_out_that_is_not_a_file_is_a_usage_error() {
        let sandbox = Sandbox::new("not-a-file");
        let out = Path::new("/dev/null");

        let (code, _) = watch_into(
            &Args {
                out: Some(out.to_owned()),
                ..args(&[URL], &sandbox.snapshot(), None)
            },
            Vec::new(),
            &mut OutFile::new(out),
        );

        assert!(code.is_err());
        assert!(out.exists());
    }

    #[test]
    fn an_out_file_that_cannot_be_written_exits_1_without_saving() {
        let sandbox = Sandbox::new("out");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let before = saved(&sandbox.snapshot());
        let out = sandbox.dir.join("missing/out.json");

        let (code, stderr) = watch_into(
            &Args {
                out: Some(out.clone()),
                ..args(&[URL], &sandbox.snapshot(), None)
            },
            vec![returns(URL, poll(&["1", "2"]))],
            &mut OutFile::new(&out),
        );

        assert_eq!(code.unwrap(), 1);
        assert!(stderr.starts_with(&format!("babysit: could not write {}: ", out.display())));
        assert_eq!(saved(&sandbox.snapshot()), before);
    }

    #[test]
    fn a_save_failing_after_a_printed_wake_exits_1_with_one_stderr_line() {
        let sandbox = Sandbox::new("save");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        fs::set_permissions(&sandbox.dir, fs::Permissions::from_mode(0o555)).unwrap();
        let mut stdout = Vec::new();

        let (code, stderr) = watch_into(
            &args(&[URL], &sandbox.snapshot(), None),
            vec![returns(URL, poll(&["1", "2"]))],
            &mut stdout,
        );

        let envelope: Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(code.unwrap(), 1);
        assert_eq!(envelope["outcome"], "woke");
        assert_eq!(stderr.lines().count(), 1);
        assert!(stderr.starts_with("babysit: could not save "), "{stderr}");
    }

    #[test]
    fn several_targets_report_in_invocation_order_once_each() {
        let sandbox = Sandbox::new("several");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        seed(&sandbox.snapshot(), OTHER, "PR_2", &["1"]);
        let args = args(
            &[OTHER, URL, "http://github.com/o/r/pull/2"],
            &sandbox.snapshot(),
            None,
        );

        let (code, envelope) = watch(
            &args,
            in_turn([
                returns(URL, poll(&["1", "2"])),
                returns(OTHER, poll(&["1", "3"])),
            ]),
        );

        assert_eq!(code, 0);
        let events: Vec<_> = envelope["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| {
                (
                    event["target"].as_str().unwrap(),
                    event["comment_id"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(events, [(OTHER, "3"), (URL, "2")]);
        assert_eq!(envelope["targets"], json!([summary(OTHER), summary(URL)]));
        let saved = saved(&sandbox.snapshot());
        assert_eq!(
            saved["targets"][OTHER]["snapshot"],
            json!(poll(&["1", "3"]))
        );
        assert_eq!(saved["targets"][URL]["snapshot"], json!(poll(&["1", "2"])));
    }

    #[test]
    fn a_failed_poll_leaves_its_entry_while_another_target_wakes_and_saves() {
        let sandbox = Sandbox::new("partial");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1", "2"]);
        seed(&sandbox.snapshot(), OTHER, "PR_2", &["1"]);
        let before = saved(&sandbox.snapshot());

        let (code, envelope) = watch(
            &args(&[URL, OTHER], &sandbox.snapshot(), None),
            vec![
                // A deletion fires nothing but changes the snapshot.
                returns(URL, poll(&["1"])),
                returns(OTHER, poll(&["1"])),
                fails(URL, auth_failure()),
                returns(OTHER, poll(&["1", "2"])),
            ],
        );

        assert_eq!(code, 0);
        assert_eq!(envelope["outcome"], "woke");
        assert_eq!(envelope["events"].as_array().unwrap().len(), 1);
        assert_eq!(envelope["events"][0]["target"], OTHER);
        assert_eq!(envelope["error"], Value::Null);
        assert_eq!(envelope["targets"], json!([summary(URL), summary(OTHER)]));
        let saved = saved(&sandbox.snapshot());
        assert_eq!(saved["targets"][URL], before["targets"][URL]);
        assert_eq!(
            saved["targets"][OTHER]["snapshot"],
            json!(poll(&["1", "2"]))
        );
    }

    #[test]
    fn a_failed_poll_without_a_wake_ends_the_run_once_the_round_finishes() {
        let sandbox = Sandbox::new("round");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);

        let (code, envelope) = watch(
            &args(&[URL, OTHER], &sandbox.snapshot(), None),
            vec![fails(URL, auth_failure()), returns(OTHER, poll(&["5"]))],
        );

        assert_eq!(code, 1);
        assert_eq!(envelope["error"]["target"], URL);
        assert_eq!(envelope["targets"], json!([summary(OTHER)]));
        assert_eq!(
            saved(&sandbox.snapshot())["targets"][OTHER]["snapshot"],
            json!(poll(&["5"]))
        );
    }

    #[test]
    fn a_deadline_killing_a_later_poll_times_out_over_an_earlier_failure() {
        let sandbox = Sandbox::new("timeout-over-error");

        let (code, envelope) = watch(
            &args(&[URL, OTHER], &sandbox.snapshot(), Some(600)),
            vec![fails(URL, auth_failure()), fails(OTHER, Failure::TimedOut)],
        );

        assert_eq!(code, 3);
        assert_eq!(envelope, timed_out(&[]));
    }

    #[test]
    fn a_reused_path_is_replaced_by_a_fresh_baseline() {
        let sandbox = Sandbox::new("reused");
        seed(&sandbox.snapshot(), URL, "PR_deleted", &["1"]);

        let (code, envelope) = watch(
            &args(&[URL], &sandbox.snapshot(), Some(0)),
            vec![returns(URL, poll(&["1", "2"]))],
        );

        assert_eq!(code, 3);
        assert_eq!(envelope, timed_out(&[summary(URL)]));
        let saved = saved(&sandbox.snapshot());
        assert_eq!(saved["targets"][URL]["forge_id"], NODE_ID);
        assert_eq!(saved["targets"][URL]["snapshot"], json!(poll(&["1", "2"])));
    }

    #[test]
    fn a_renamed_target_is_rekeyed_and_diffed() {
        let sandbox = Sandbox::new("renamed");
        let old_url = "https://github.com/o/old/pull/1";
        seed(&sandbox.snapshot(), old_url, NODE_ID, &["1"]);

        let (code, envelope) = watch(
            &args(&[URL], &sandbox.snapshot(), None),
            vec![returns(URL, poll(&["1", "2"]))],
        );

        assert_eq!(code, 0);
        assert_eq!(envelope["events"][0]["comment_id"], "2");
        let saved = saved(&sandbox.snapshot());
        assert_eq!(saved["targets"].as_object().unwrap().len(), 1);
        assert_eq!(saved["targets"][URL]["url"], URL);
        assert_eq!(saved["targets"][URL]["snapshot"], json!(poll(&["1", "2"])));
    }

    #[test]
    fn the_same_forge_id_on_another_host_is_no_rename() {
        let sandbox = Sandbox::new("other-host");
        let enterprise = "https://ghe.example.com/o/r/pull/1";
        seed(&sandbox.snapshot(), enterprise, NODE_ID, &["1"]);
        let before = saved(&sandbox.snapshot());

        let (code, envelope) = watch(
            &args(&[URL], &sandbox.snapshot(), Some(0)),
            vec![returns(URL, poll(&["1", "2"]))],
        );

        assert_eq!(code, 3);
        assert_eq!(envelope, timed_out(&[summary(URL)]));
        let saved = saved(&sandbox.snapshot());
        assert_eq!(saved["targets"][enterprise], before["targets"][enterprise]);
        assert_eq!(saved["targets"][URL]["snapshot"], json!(poll(&["1", "2"])));
    }

    #[test]
    fn a_failed_baseline_save_still_summarises_the_evaluated_targets() {
        let sandbox = Sandbox::new("baseline-save");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        fs::set_permissions(&sandbox.dir, fs::Permissions::from_mode(0o555)).unwrap();

        let (code, envelope) = watch(
            &args(&[URL, OTHER], &sandbox.snapshot(), None),
            vec![returns(URL, poll(&["1"])), returns(OTHER, poll(&["5"]))],
        );

        assert_eq!(code, 1);
        assert_eq!(envelope["error"]["kind"], "snapshot_io");
        assert_eq!(envelope["targets"], json!([summary(URL), summary(OTHER)]));
    }

    #[test]
    fn a_new_target_is_baselined_and_entries_outside_the_run_are_untouched() {
        let sandbox = Sandbox::new("new-target");
        let elsewhere = "https://github.com/o/r/pull/9";
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        seed(&sandbox.snapshot(), elsewhere, "PR_9", &["7"]);
        let before = saved(&sandbox.snapshot());

        let (code, envelope) = watch(
            &args(&[URL, OTHER], &sandbox.snapshot(), None),
            vec![
                returns(URL, poll(&["1", "2"])),
                returns(OTHER, poll(&["5"])),
            ],
        );

        assert_eq!(code, 0);
        assert_eq!(envelope["events"].as_array().unwrap().len(), 1);
        assert_eq!(envelope["events"][0]["target"], URL);
        let saved = saved(&sandbox.snapshot());
        assert_eq!(saved["targets"][elsewhere], before["targets"][elsewhere]);
        assert_eq!(saved["targets"][OTHER]["snapshot"], json!(poll(&["5"])));
    }

    fn seconds(traced: &Traced) -> Vec<u64> {
        traced.polls.iter().map(|(_, second)| *second).collect()
    }

    fn woke(traced: &Traced) -> bool {
        traced.code == 0 && traced.envelope["outcome"] == "woke"
    }

    fn retry_after(seconds: u64) -> Hints {
        Hints {
            retry_after: Some(Duration::from_secs(seconds)),
            ..Hints::default()
        }
    }

    #[test]
    fn ten_failed_polls_besides_two_quick_retries_give_up_naming_the_target() {
        let sandbox = Sandbox::new("give-up");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let before = saved(&sandbox.snapshot());
        let failed = |attempt| Err(transient(&format!("HTTP 502: attempt {attempt}")));
        let failures = (1..=8)
            .map(|attempt| slow(URL, 60, failed(attempt)))
            .chain((9..=12).map(|attempt| step(URL, failed(attempt))))
            .collect();

        let traced = trace(&args(&[URL], &sandbox.snapshot(), None), failures);

        assert_eq!(traced.code, 1);
        assert_eq!(
            traced.envelope["error"],
            json!({
                "kind": "poll_failed",
                "forge": "github",
                "target": URL,
                "message": "HTTP 502: attempt 12",
            }),
        );
        assert_eq!(
            seconds(&traced),
            [0, 90, 180, 270, 360, 450, 540, 630, 720, 722, 727, 750]
        );
        assert_eq!(traced.stderr.lines().count(), 11);
        assert_eq!(
            traced.stderr.lines().next().unwrap(),
            format!("babysit: poll failed for {URL}, retrying in 30s: HTTP 502: attempt 1"),
        );
        assert_eq!(saved(&sandbox.snapshot()), before);
    }

    #[test]
    fn a_successful_poll_resets_the_failure_count() {
        let sandbox = Sandbox::new("reset-count");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let streak = || (0..11).map(|_| fails(URL, transient("HTTP 502")));
        let polls = streak()
            .chain([returns(URL, poll(&["1"]))])
            .chain(streak())
            .chain([returns(URL, poll(&["1", "2"]))])
            .collect();

        let traced = trace(&args(&[URL], &sandbox.snapshot(), None), polls);

        assert!(woke(&traced), "{}", traced.envelope);
    }

    #[test]
    fn a_poll_that_hung_gets_no_quick_retry() {
        let sandbox = Sandbox::new("hung-poll");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);

        let traced = trace(
            &args(&[URL], &sandbox.snapshot(), None),
            vec![
                fails(URL, transient("HTTP 502")),
                slow(URL, 60, Err(transient("gh did not answer within 60s"))),
                returns(URL, poll(&["1", "2"])),
            ],
        );

        assert!(woke(&traced));
        assert_eq!(seconds(&traced), [0, 2, 92]);
    }

    #[test]
    fn a_wait_starts_once_a_slow_poll_answers() {
        let sandbox = Sandbox::new("slow-poll");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let unavailable = Failure::Transient {
            forge: Forge::GitHub,
            hints: retry_after(60),
            message: "HTTP 503".to_owned(),
        };

        let traced = trace(
            &args(&[URL], &sandbox.snapshot(), None),
            vec![
                slow(URL, 40, Err(unavailable)),
                returns(URL, poll(&["1", "2"])),
            ],
        );

        assert!(woke(&traced));
        assert_eq!(seconds(&traced), [0, 100]);
    }

    #[test]
    fn a_poll_that_overruns_its_limit_is_retried_against_the_old_baseline() {
        let sandbox = Sandbox::new("overrun-poll");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let answer = || poll(&["1", "2"]);

        let traced = trace(
            &args(&[URL], &sandbox.snapshot(), None),
            vec![
                slow(URL, 3601, Ok((answer(), Hints::default()))),
                returns(URL, answer()),
            ],
        );

        assert!(woke(&traced));
        assert_eq!(seconds(&traced), [0, 3631]);
    }

    #[test]
    fn resolution_retries_a_transient_failure_and_waits_out_a_rate_limit() {
        let sandbox = Sandbox::new("startup-retry");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);

        let startup = Startup {
            resolves: vec![
                (URL, Err(transient("HTTP 502"))),
                (URL, Err(rate_limited(retry_after(5)))),
                (URL, Err(rate_limited(retry_after(100)))),
            ],
            ..Startup::default()
        };

        let traced = trace_starting(
            &args(&[URL], &sandbox.snapshot(), None),
            startup,
            vec![returns(URL, poll(&["1", "2"]))],
        );

        assert!(woke(&traced));
        assert_eq!(seconds(&traced), [130]);
        assert_eq!(
            traced.stderr,
            format!(
                "babysit: resolve failed for {URL}, retrying in 2s: HTTP 502\n\
                 babysit: rate limited on github.com, waiting until 2026-10-20T19:19:24Z\n\
                 babysit: rate limited on github.com, waiting until 2026-10-20T19:21:27Z\n"
            ),
        );
    }

    #[test]
    fn ten_failed_resolutions_give_up_naming_the_target_as_given() {
        let sandbox = Sandbox::new("startup-give-up");
        let startup = Startup {
            resolves: (0..12).map(|_| (URL, Err(transient("HTTP 502")))).collect(),
            ..Startup::default()
        };

        let traced = trace_starting(&args(&[URL], &sandbox.snapshot(), None), startup, vec![]);

        assert_eq!(traced.code, 1);
        assert_eq!(traced.envelope["error"]["kind"], "poll_failed");
        assert_eq!(traced.envelope["error"]["target"], URL);
        assert_eq!(traced.ended, 270);
    }

    #[test]
    fn a_resolution_rate_limited_past_the_deadline_times_out() {
        let sandbox = Sandbox::new("startup-timeout");

        let startup = Startup {
            resolves: vec![(URL, Err(rate_limited(retry_after(100))))],
            ..Startup::default()
        };

        let traced = trace_starting(
            &args(&[URL], &sandbox.snapshot(), Some(60)),
            startup,
            vec![],
        );

        assert_eq!(traced.code, 3);
        assert_eq!(traced.envelope, timed_out(&[]));
        assert_eq!(traced.ended, 0);
    }

    #[test]
    fn other_hosts_resolve_and_poll_while_one_waits_out_a_startup_rate_limit() {
        let sandbox = Sandbox::new("startup-other-hosts");
        seed(&sandbox.snapshot(), ENTERPRISE, "PR_3", &["1"]);
        let startup = Startup {
            resolves: vec![(URL, Err(rate_limited(retry_after(3600))))],
            ..Startup::default()
        };

        let traced = trace_starting(
            &args(&[URL, ENTERPRISE], &sandbox.snapshot(), Some(60)),
            startup,
            vec![
                returns(ENTERPRISE, poll(&["1"])),
                returns(ENTERPRISE, poll(&["1", "2"])),
            ],
        );

        assert!(woke(&traced), "{}", traced.envelope);
        assert_eq!(seconds(&traced), [0, 30]);
        assert_eq!(traced.envelope["targets"], json!([summary(ENTERPRISE)]));
    }

    #[test]
    fn a_name_resolving_late_to_a_tracked_url_moves_it_to_its_first_occurrence() {
        let sandbox = Sandbox::new("late-merge");
        let renamed = "http://github.com/o/r/pull/2";
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        seed(&sandbox.snapshot(), OTHER, "PR_2", &["1"]);
        let startup = Startup {
            resolves: vec![(renamed, Err(transient("HTTP 502")))],
            ..Startup::default()
        };

        let traced = trace_starting(
            &args(&[renamed, URL, OTHER], &sandbox.snapshot(), None),
            startup,
            vec![
                returns(URL, poll(&["1"])),
                returns(OTHER, poll(&["1"])),
                returns(OTHER, poll(&["1", "3"])),
                returns(URL, poll(&["1", "2"])),
            ],
        );

        assert!(woke(&traced));
        let targets: Vec<_> = traced.envelope["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["target"].as_str().unwrap())
            .collect();
        assert_eq!(targets, [OTHER, URL]);
        assert_eq!(
            traced.envelope["targets"],
            json!([summary(OTHER), summary(URL)])
        );
    }

    #[test]
    fn a_resolution_that_spends_the_quota_delays_the_first_poll() {
        let sandbox = Sandbox::new("startup-spent");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let startup = Startup {
            resolves: vec![(
                URL,
                Ok(Hints {
                    reset: Some(at(300)),
                    ..Hints::default()
                }),
            )],
            ..Startup::default()
        };

        let traced = trace_starting(
            &args(&[URL], &sandbox.snapshot(), None),
            startup,
            vec![returns(URL, poll(&["1", "2"]))],
        );

        assert!(woke(&traced));
        assert_eq!(seconds(&traced), [300]);
    }

    #[test]
    fn a_resolution_asking_for_a_retry_after_delays_the_first_poll() {
        let sandbox = Sandbox::new("startup-retry-after");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let startup = Startup {
            resolves: vec![(URL, Ok(retry_after(90)))],
            ..Startup::default()
        };

        let traced = trace_starting(
            &args(&[URL], &sandbox.snapshot(), None),
            startup,
            vec![returns(URL, poll(&["1", "2"]))],
        );

        assert!(woke(&traced));
        assert_eq!(seconds(&traced), [90]);
        assert_eq!(traced.stderr, "");
    }

    #[test]
    fn timeout_zero_polls_every_target_once_after_a_poll_spends_the_quota() {
        let sandbox = Sandbox::new("once-spent");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        seed(&sandbox.snapshot(), OTHER, "PR_2", &["1"]);
        let spent = Hints {
            reset: Some(at(300)),
            ..Hints::default()
        };

        let traced = trace(
            &args(&[URL, OTHER], &sandbox.snapshot(), Some(0)),
            vec![
                paced(URL, poll(&["1"]), spent),
                returns(OTHER, poll(&["1", "2"])),
            ],
        );

        assert!(woke(&traced));
        assert_eq!(traced.envelope["events"][0]["target"], OTHER);
    }

    #[test]
    fn timeout_zero_polls_past_a_rate_limited_target_and_wakes() {
        let sandbox = Sandbox::new("once-limited-wake");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        seed(&sandbox.snapshot(), OTHER, "PR_2", &["1"]);

        let traced = trace(
            &args(&[URL, OTHER], &sandbox.snapshot(), Some(0)),
            vec![
                fails(URL, rate_limited(retry_after(60))),
                returns(OTHER, poll(&["1", "2"])),
            ],
        );

        assert!(woke(&traced));
        assert_eq!(traced.stderr, "");
    }

    #[test]
    fn timeout_zero_with_only_a_rate_limit_times_out_after_polling_every_target() {
        let sandbox = Sandbox::new("once-limited-quiet");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        seed(&sandbox.snapshot(), OTHER, "PR_2", &["1"]);

        let traced = trace(
            &args(&[URL, OTHER], &sandbox.snapshot(), Some(0)),
            vec![
                fails(URL, rate_limited(retry_after(60))),
                returns(OTHER, poll(&["1"])),
            ],
        );

        assert_eq!(traced.code, 3);
        assert_eq!(seconds(&traced), [0, 0]);
    }

    #[test]
    fn timeout_zero_polls_once_whatever_a_resolution_asks_to_wait() {
        let sandbox = Sandbox::new("startup-once");
        let startup = Startup {
            resolves: vec![(URL, Ok(retry_after(90)))],
            ..Startup::default()
        };

        let traced = trace_starting(
            &args(&[URL], &sandbox.snapshot(), Some(0)),
            startup,
            vec![returns(URL, poll(&["1"]))],
        );

        assert_eq!(traced.code, 3);
        assert_eq!(seconds(&traced), [0]);
        assert_eq!(
            saved(&sandbox.snapshot())["targets"][URL]["snapshot"],
            json!(poll(&["1"]))
        );
    }

    #[test]
    fn other_hosts_poll_while_one_waits_out_a_rate_limited_viewer_lookup() {
        let sandbox = Sandbox::new("viewer-other-hosts");
        seed(&sandbox.snapshot(), ENTERPRISE, "PR_3", &["1"]);
        let mine = Args {
            on: vec![rule::parse("actor=@me").unwrap()],
            ..args(&[URL, ENTERPRISE], &sandbox.snapshot(), Some(60))
        };
        let mut next = poll(&["1", "2"]);
        next.comments[1].actor = Some(Account {
            id: Some(VIEWER_ID.to_owned()),
            ..octocat()
        });
        let startup = Startup {
            viewers: vec![(HOST, Err(rate_limited(retry_after(3600))))],
            ..Startup::default()
        };

        let traced = trace_starting(
            &mine,
            startup,
            vec![returns(ENTERPRISE, poll(&["1"])), returns(ENTERPRISE, next)],
        );

        assert!(woke(&traced), "{}", traced.envelope);
        assert_eq!(seconds(&traced), [0, 30]);
    }

    #[test]
    fn a_failed_viewer_lookup_names_the_resolved_target() {
        let sandbox = Sandbox::new("viewer-failed");
        let mine = Args {
            on: vec![rule::parse("actor=@me").unwrap()],
            ..args(&["http://github.com/o/r/pull/1"], &sandbox.snapshot(), None)
        };
        let startup = Startup {
            viewers: vec![(HOST, Err(auth_failure()))],
            ..Startup::default()
        };

        let traced = trace_starting(&mine, startup, vec![]);

        assert_eq!(traced.code, 1);
        assert_eq!(traced.envelope["error"]["target"], URL);
    }

    #[test]
    fn the_viewer_lookup_waits_out_a_rate_limit() {
        let sandbox = Sandbox::new("viewer-limited");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let mine = Args {
            on: vec![rule::parse("actor=@me").unwrap()],
            ..args(&[URL], &sandbox.snapshot(), None)
        };
        let mut next = poll(&["1", "2"]);
        next.comments[1].actor = Some(Account {
            id: Some(VIEWER_ID.to_owned()),
            ..octocat()
        });
        let startup = Startup {
            viewers: vec![(HOST, Err(rate_limited(retry_after(100))))],
            ..Startup::default()
        };

        let traced = trace_starting(&mine, startup, vec![returns(URL, next)]);

        assert!(woke(&traced));
        assert_eq!(seconds(&traced), [100]);
    }

    #[test]
    fn a_startup_success_leaves_the_backoff_to_a_complete_poll() {
        let sandbox = Sandbox::new("startup-backoff");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let startup = Startup {
            resolves: vec![(URL, Err(rate_limited(Hints::default())))],
            ..Startup::default()
        };

        let traced = trace_starting(
            &args(&[URL], &sandbox.snapshot(), None),
            startup,
            vec![
                fails(URL, rate_limited(Hints::default())),
                returns(URL, poll(&["1", "2"])),
            ],
        );

        assert!(woke(&traced));
        assert_eq!(seconds(&traced), [60, 180]);
    }

    #[test]
    fn a_retry_waits_out_a_longer_retry_after() {
        let sandbox = Sandbox::new("retry-after");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let unavailable = Failure::Transient {
            forge: Forge::GitHub,
            hints: retry_after(90),
            message: "HTTP 503".to_owned(),
        };

        let traced = trace(
            &args(&[URL], &sandbox.snapshot(), None),
            vec![
                fails(URL, transient("HTTP 502")),
                fails(URL, unavailable),
                returns(URL, poll(&["1", "2"])),
            ],
        );

        assert!(woke(&traced));
        assert_eq!(seconds(&traced), [0, 2, 92]);
        assert_eq!(
            traced.stderr,
            format!(
                "babysit: poll failed for {URL}, retrying in 2s: HTTP 502\n\
                 babysit: poll failed for {URL}, retrying in 90s: HTTP 503\n"
            )
        );
    }

    #[test]
    fn timeout_zero_with_a_failed_attempt_is_poll_failed() {
        let sandbox = Sandbox::new("timeout-zero-failed");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);

        let traced = trace(
            &args(&[URL], &sandbox.snapshot(), Some(0)),
            vec![fails(URL, transient("HTTP 502"))],
        );

        assert_eq!(traced.code, 1);
        assert_eq!(traced.envelope["error"]["kind"], "poll_failed");
        assert_eq!(traced.stderr, "");
    }

    #[test]
    fn a_timeout_during_a_failure_streak_is_timed_out() {
        let sandbox = Sandbox::new("streak-timeout");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);

        let traced = trace(
            &args(&[URL], &sandbox.snapshot(), Some(5)),
            vec![
                fails(URL, transient("HTTP 502")),
                fails(URL, transient("HTTP 502")),
            ],
        );

        assert_eq!(traced.code, 3);
        assert_eq!(traced.envelope, timed_out(&[]));
    }

    #[test]
    fn an_unhinted_rate_limit_waits_60s_doubling_to_15_minutes_until_a_success() {
        let sandbox = Sandbox::new("doubling");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let limited = || fails(URL, rate_limited(Hints::default()));
        let polls = [fails(URL, rate_limited(retry_after(0)))]
            .into_iter()
            .chain((0..4).map(|_| limited()))
            .chain([returns(URL, poll(&["1"])), limited()])
            .chain([returns(URL, poll(&["1", "2"]))])
            .collect();

        let traced = trace(&args(&[URL], &sandbox.snapshot(), None), polls);

        assert!(woke(&traced));
        assert_eq!(seconds(&traced), [0, 60, 180, 420, 900, 1800, 1830, 1890]);
        assert_eq!(traced.stderr.lines().count(), 6);
        assert_eq!(
            traced.stderr.lines().next().unwrap(),
            "babysit: rate limited on github.com, waiting until 2026-10-20T19:20:17Z",
        );
    }

    #[test]
    fn rate_limits_landing_together_share_one_backoff_that_a_sibling_success_keeps() {
        let sandbox = Sandbox::new("limited-together");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let third = "https://github.com/o/r/pull/3";
        let limited = |url, hints| fails(url, rate_limited(hints));
        let mut polls = in_turn([
            limited(URL, Hints::default()),
            limited(OTHER, Hints::default()),
            returns(third, poll(&["1"])),
        ]);
        polls.extend(in_turn([
            returns(third, poll(&["1"])),
            limited(URL, retry_after(5)),
            limited(OTHER, Hints::default()),
        ]));
        polls.extend([
            returns(URL, poll(&["1", "2"])),
            returns(OTHER, poll(&["1"])),
            returns(third, poll(&["1"])),
        ]);

        let traced = trace(
            &args(&[URL, OTHER, third], &sandbox.snapshot(), None),
            polls,
        );

        assert!(woke(&traced));
        assert_eq!(seconds(&traced), [0, 0, 0, 60, 60, 60, 180, 180, 180]);
        assert_eq!(
            traced.stderr,
            "babysit: rate limited on github.com, waiting until 2026-10-20T19:20:17Z\n\
             babysit: rate limited on github.com, waiting until 2026-10-20T19:22:17Z\n"
        );
    }

    #[test]
    fn a_rate_limit_that_names_its_wait_leaves_the_backoff_at_60s() {
        let sandbox = Sandbox::new("named-wait");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);

        let traced = trace(
            &args(&[URL], &sandbox.snapshot(), None),
            vec![
                fails(URL, rate_limited(retry_after(120))),
                fails(URL, rate_limited(Hints::default())),
                returns(URL, poll(&["1", "2"])),
            ],
        );

        assert!(woke(&traced));
        assert_eq!(seconds(&traced), [0, 120, 180]);
    }

    #[test]
    fn a_rate_limit_waits_for_retry_after_before_the_quota_reset() {
        let sandbox = Sandbox::new("rate-limit-hints");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let reset = Hints {
            reset: Some(at(500)),
            ..Hints::default()
        };

        let traced = trace(
            &args(&[URL], &sandbox.snapshot(), None),
            vec![
                fails(
                    URL,
                    rate_limited(Hints {
                        reset: reset.reset,
                        ..retry_after(100)
                    }),
                ),
                fails(URL, rate_limited(reset)),
                returns(URL, poll(&["1", "2"])),
            ],
        );

        assert!(woke(&traced));
        assert_eq!(seconds(&traced), [0, 100, 500]);
    }

    #[test]
    fn a_quick_retry_a_rate_limit_holds_up_waits_for_the_interval() {
        let sandbox = Sandbox::new("held-quick-retry");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let args = Args {
            interval: Duration::from_mins(10),
            ..args(&[URL, OTHER], &sandbox.snapshot(), None)
        };

        let traced = trace(
            &args,
            vec![
                fails(URL, transient("HTTP 502")),
                fails(OTHER, transient("HTTP 502").paced(retry_after(5))),
                fails(URL, rate_limited(Hints::default())),
                returns(URL, poll(&["1", "2"])),
                returns(OTHER, poll(&["1"])),
            ],
        );

        assert!(woke(&traced));
        assert_eq!(seconds(&traced), [0, 0, 2, 600, 600]);
    }

    #[test]
    fn other_hosts_keep_polling_through_a_rate_limit() {
        let sandbox = Sandbox::new("other-hosts");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        seed(&sandbox.snapshot(), ENTERPRISE, "PR_3", &["1"]);
        let quiet = || returns(ENTERPRISE, poll(&["1"]));

        let traced = trace(
            &args(&[URL, ENTERPRISE], &sandbox.snapshot(), None),
            vec![
                fails(URL, rate_limited(retry_after(100))),
                quiet(),
                quiet(),
                quiet(),
                quiet(),
                returns(URL, poll(&["1"])),
                returns(ENTERPRISE, poll(&["1", "2"])),
            ],
        );

        assert!(woke(&traced));
        let polls: Vec<_> = traced
            .polls
            .iter()
            .map(|(url, second)| (url.as_str(), *second))
            .collect();
        assert_eq!(
            polls,
            [
                (ENTERPRISE, 0),
                (URL, 0),
                (ENTERPRISE, 30),
                (ENTERPRISE, 60),
                (ENTERPRISE, 90),
                (URL, 100),
                (ENTERPRISE, 120),
            ],
        );
    }

    #[test]
    fn a_poll_paces_the_next_by_its_interval_and_a_spent_quota() {
        let sandbox = Sandbox::new("paced");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let slower = Hints {
            poll_interval: Some(Duration::from_secs(45)),
            ..Hints::default()
        };
        let spent = Hints {
            reset: Some(at(300)),
            ..Hints::default()
        };

        let traced = trace(
            &args(&[URL], &sandbox.snapshot(), None),
            vec![
                paced(URL, poll(&["1"]), slower),
                paced(URL, poll(&["1"]), spent),
                returns(URL, poll(&["1", "2"])),
            ],
        );

        assert!(woke(&traced));
        assert_eq!(seconds(&traced), [0, 45, 300]);
        assert_eq!(
            traced.stderr,
            "babysit: rate limited on github.com, waiting until 2026-10-20T19:24:17Z\n"
        );
    }

    #[test]
    fn the_run_times_out_early_once_every_target_is_due_past_the_deadline() {
        let sandbox = Sandbox::new("early-timeout");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);

        let traced = trace(
            &args(&[URL], &sandbox.snapshot(), Some(600)),
            vec![fails(URL, rate_limited(retry_after(900)))],
        );

        assert_eq!(traced.code, 3);
        assert_eq!(traced.envelope, timed_out(&[]));
        assert_eq!(traced.ended, 0);
    }

    #[test]
    fn a_wake_beats_a_deadline_killing_a_later_poll() {
        let sandbox = Sandbox::new("wake-over-timeout");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);

        let traced = trace(
            &args(&[URL, OTHER], &sandbox.snapshot(), Some(600)),
            vec![
                returns(URL, poll(&["1", "2"])),
                fails(OTHER, Failure::TimedOut),
            ],
        );

        assert!(woke(&traced));
        assert_eq!(
            saved(&sandbox.snapshot())["targets"][URL]["snapshot"],
            json!(poll(&["1", "2"]))
        );
    }

    fn with_conditions(args: Args, conditions: &[&str]) -> Args {
        Args {
            until: conditions
                .iter()
                .map(|given| condition::parse(given).unwrap())
                .collect(),
            ..args
        }
    }

    fn with_ci(ids: &[&str], assessment: Assessment) -> Poll {
        Poll {
            comments: poll(ids).comments,
            ..on("abc123", vec![check("test", true, assessment)])
        }
    }

    fn green() -> Poll {
        with_ci(&["1"], Assessment::Passed)
    }

    fn ci_pending() -> Poll {
        with_ci(&["1"], Assessment::Pending)
    }

    fn coloured(url: &str, colour: Option<&str>) -> Value {
        let mut summary = summary(url);
        summary["colour"] = json!(colour);
        summary
    }

    #[test]
    fn a_wait_for_settled_ci_that_has_settled_ends_met_after_the_first_poll() {
        let sandbox = Sandbox::new("met-at-once");
        let args = with_conditions(args(&[URL], &sandbox.snapshot(), None), &[SETTLED]);

        let traced = trace(&args, vec![returns(URL, green())]);

        assert_eq!(traced.code, 0);
        assert_eq!(
            traced.envelope,
            json!({
                "outcome": "met",
                "events": [],
                "targets": [coloured(URL, Some("green"))],
                "error": null,
            }),
        );
        assert_eq!(
            saved(&sandbox.snapshot())["targets"][URL]["snapshot"]["reported"]["colour"],
            "green"
        );
    }

    #[test]
    fn a_wait_for_settled_ci_that_is_running_ends_met_on_the_poll_it_settles() {
        let sandbox = Sandbox::new("met-later");
        let args = with_conditions(args(&[URL], &sandbox.snapshot(), None), &[SETTLED]);

        let traced = trace(
            &args,
            vec![returns(URL, ci_pending()), returns(URL, green())],
        );

        assert_eq!(traced.code, 0);
        assert_eq!(seconds(&traced), [0, 30]);
        assert_eq!(traced.envelope["outcome"], "met");
        assert_eq!(
            traced.envelope["targets"],
            json!([coloured(URL, Some("green"))])
        );
    }

    #[test]
    fn the_ci_wait_ends_met_on_a_merged_target_whose_ci_never_settled() {
        let sandbox = Sandbox::new("met-merged");
        let args = Args {
            on: vec![rule::parse("state.*").unwrap()],
            ..with_conditions(
                args(&[URL], &sandbox.snapshot(), None),
                &[SETTLED, "absent_ci=true", "state=closed,merged"],
            )
        };
        let merged = Poll {
            state: TargetState::Merged,
            ..ci_pending()
        };

        let traced = trace(&args, vec![returns(URL, merged)]);

        assert_eq!(traced.code, 0);
        assert_eq!(traced.envelope["outcome"], "met");
        assert_eq!(traced.envelope["targets"][0]["state"], "merged");
    }

    #[test]
    fn a_round_that_wakes_and_meets_the_conditions_ends_woke() {
        let sandbox = Sandbox::new("woke-over-met");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let args = Args {
            on: vec![rule::parse("comment.*").unwrap()],
            ..with_conditions(args(&[URL], &sandbox.snapshot(), None), &[SETTLED])
        };

        let (code, envelope) = watch(
            &args,
            vec![returns(URL, with_ci(&["1", "2"], Assessment::Passed))],
        );

        assert_eq!(code, 0);
        assert_eq!(envelope["outcome"], "woke");
        assert_eq!(envelope["events"][0]["kind"], "comment.created");
    }

    #[test]
    fn a_wait_with_conditions_and_no_rule_wakes_on_no_event() {
        let sandbox = Sandbox::new("until-no-on");
        seed(&sandbox.snapshot(), URL, NODE_ID, &["1"]);
        let args = with_conditions(args(&[URL], &sandbox.snapshot(), None), &[SETTLED]);

        let pushed = Poll {
            head: Some("def456".to_owned()),
            ..with_ci(&["1", "2"], Assessment::Pending)
        };
        let settled = Poll {
            head: Some("def456".to_owned()),
            ..with_ci(&["1", "2"], Assessment::Passed)
        };
        let traced = trace(&args, vec![returns(URL, pushed), returns(URL, settled)]);

        assert_eq!(seconds(&traced), [0, 30]);
        assert_eq!(traced.envelope["outcome"], "met");
        assert_eq!(traced.envelope["events"], json!([]));
    }

    #[test]
    fn several_targets_meet_the_conditions_only_once_every_one_does() {
        let sandbox = Sandbox::new("met-several");
        let args = with_conditions(args(&[URL, OTHER], &sandbox.snapshot(), None), &[SETTLED]);

        let traced = trace(
            &args,
            vec![
                returns(URL, green()),
                returns(OTHER, ci_pending()),
                returns(URL, green()),
                returns(OTHER, green()),
            ],
        );

        assert_eq!(seconds(&traced), [0, 0, 30, 30]);
        assert_eq!(traced.envelope["outcome"], "met");
        assert_eq!(
            traced.envelope["targets"],
            json!([coloured(URL, Some("green")), coloured(OTHER, Some("green"))]),
        );
    }

    #[test]
    fn a_target_still_resolving_holds_the_conditions_unmet() {
        let sandbox = Sandbox::new("met-pending");
        let args = with_conditions(args(&[URL, OTHER], &sandbox.snapshot(), None), &[SETTLED]);
        let startup = Startup {
            resolves: vec![(OTHER, Err(transient("timeout")))],
            ..Startup::default()
        };

        let traced = trace_starting(
            &args,
            startup,
            vec![returns(URL, green()), returns(OTHER, green())],
        );

        assert_eq!(seconds(&traced), [0, 2]);
        assert_eq!(traced.envelope["outcome"], "met");
    }

    #[test]
    fn an_issue_cannot_meet_a_condition_on_ci_but_can_on_its_state() {
        let sandbox = Sandbox::new("unfit");
        let closed = Poll {
            head: None,
            state: TargetState::Closed,
            ..poll(&[])
        };

        let (code, unfit) = watch(
            &with_conditions(args(&[ISSUE], &sandbox.snapshot(), None), &["colour=green"]),
            Vec::new(),
        );
        let (_, fits) = watch(
            &with_conditions(
                args(&[ISSUE], &sandbox.snapshot(), None),
                &["colour=green", "state=closed,merged"],
            ),
            vec![returns(ISSUE, closed)],
        );

        assert_eq!(code, 1);
        assert_eq!(unfit["error"]["kind"], "condition_unfit");
        assert_eq!(unfit["error"]["target"], ISSUE);
        assert_eq!(fits["outcome"], "met");
    }

    #[test]
    fn a_job_meets_a_condition_on_its_colour_but_never_one_on_merging() {
        let sandbox = Sandbox::new("job");
        let failed = Poll {
            state: TargetState::Closed,
            ..with_ci(&[], Assessment::Failed)
        };

        let (_, met) = watch(
            &with_conditions(args(&[JOB], &sandbox.snapshot(), None), &[SETTLED]),
            vec![returns(JOB, failed)],
        );
        let (code, unfit) = watch(
            &with_conditions(args(&[JOB], &sandbox.snapshot(), None), &["merge=clean"]),
            Vec::new(),
        );

        assert_eq!(met["outcome"], "met");
        assert_eq!(
            met["targets"],
            json!([{"target": JOB, "state": "closed", "head": "abc123", "colour": "red"}]),
        );
        assert_eq!(code, 1);
        assert_eq!(unfit["error"]["kind"], "condition_unfit");
    }

    #[test]
    fn absent_ci_an_earlier_run_reported_still_meets_a_later_wait() {
        let sandbox = Sandbox::new("absent-later");
        let no_ci = Poll {
            ci: None,
            ..poll(&["1"])
        };
        let mut reported = Snapshot::first(no_ci.clone(), UNIX_EPOCH);
        reported.reported.absence = Some(Absence::Reported);
        seed_snapshot(&sandbox.snapshot(), URL, NODE_ID, reported);
        let args = with_conditions(args(&[URL], &sandbox.snapshot(), None), &["absent_ci=true"]);

        let traced = trace(&args, vec![returns(URL, no_ci)]);

        assert_eq!(traced.code, 0);
        assert_eq!(traced.envelope["outcome"], "met");
        assert_eq!(traced.envelope["targets"][0]["absent_ci"], true);
    }

    #[test]
    fn timeout_zero_ends_met_on_a_first_poll_meeting_the_conditions_and_timed_out_otherwise() {
        let met = Sandbox::new("once-met");
        let unmet = Sandbox::new("once-unmet");
        let once = |sandbox: &Sandbox| {
            with_conditions(
                args(&[URL], &sandbox.snapshot(), Some(0)),
                &["colour=green"],
            )
        };

        let (met_code, met_envelope) = watch(&once(&met), vec![returns(URL, green())]);
        let (unmet_code, unmet_envelope) = watch(&once(&unmet), vec![returns(URL, ci_pending())]);

        assert_eq!((met_code, &met_envelope["outcome"]), (0, &json!("met")));
        assert_eq!(unmet_code, 3);
        assert_eq!(unmet_envelope, timed_out(&[coloured(URL, None)]));
    }
}
