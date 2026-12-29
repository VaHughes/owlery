// SPDX-License-Identifier: GPL-3.0-or-later

//! How fast the user has asked a transfer to go.
//!
//! The sibling of [`crate::rate`], and the mirror image of it: that module
//! measures the speed a transfer *is* doing, this one decides the speed it is
//! *allowed* to do. They meet in the engine's reporter, and they must stay
//! separate — the reported rate is never derived from the cap. A queue row that
//! drew the number the user typed rather than the number the wire achieved
//! would be reassuring in exactly the case worth knowing about: a limit set to
//! 2 MB/s on a link that manages 300 KB/s.
//!
//! The shape is a token bucket, with one departure that is the whole reason it
//! is written out rather than taken from a crate: **an idle gap banks nothing
//! beyond [`BURST`]**. A plain bucket accumulates while nothing is transferring,
//! so a job that sat behind a connect, a host-key prompt or a snapshot fetch for
//! ten seconds is then allowed ten seconds' worth of bytes at once — the next
//! second runs at ten times the cap, which is not what anybody asked for when
//! they capped a link. The ceiling is what keeps "no more than this" true over
//! every window and not merely over the average.
//!
//! Debt is allowed to go the other way. A chunk larger than the whole bucket —
//! 64 KiB against a 20 KB/s cap — cannot be paid for in advance and is not worth
//! refusing, so it is transferred and the wait for it is taken afterwards. That
//! is the granularity floor of the whole feature: pacing happens between the
//! transport's chunks, so a cap is delivered as chunks spaced apart rather than
//! as a smooth stream, and the smaller the cap the more obviously so. The same
//! coarseness `owlery_testkit::chaos::throttle` documents about itself, for the
//! same reason.

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How much of a head start an idle transfer may bank.
///
/// A quarter of a second, which is the engine's own progress cadence: at that
/// size the smoothing is invisible to a person watching a progress bar, and the
/// worst case an idle gap of any length can buy is a quarter second of running
/// above the cap. Zero would be defensible and is worse in practice — a bucket
/// that can never hold a chunk sleeps on every single one, which turns a fast
/// link into a stutter for no gain.
pub const BURST: Duration = Duration::from_millis(250);

/// How often a pacing sleep looks up to see whether the job was stopped.
///
/// A transfer capped at 20 KB/s waits eight seconds between chunks, and a
/// cancel that was not honoured until the end of that is a Cancel button that
/// does nothing for eight seconds. The engine's reporter notices a pause or a
/// cancel on its own 250 ms timer, so this only has to be small next to that.
const SLICE: Duration = Duration::from_millis(25);

/// The speed limit in force for `host` right now, in bytes per second, or `0`
/// for no limit.
///
/// Read from the settings file at the moment it applies rather than held from
/// startup, for the same reason the snapshot ceiling is: someone who has just
/// turned a limit down means it about the transfer they are watching, not about
/// the next time the daemon restarts. `0` rather than an `Option` because the
/// caller keeps it in an `AtomicU64` that the pacing reads once per chunk.
#[must_use]
pub fn current_for(host: &str) -> u64 {
    owlery_settings::Settings::current()
        .bandwidth_now(host)
        .limit
        .map_or(0, NonZeroU64::get)
}

/// Wait for a daily transfer window without consuming an async worker thread.
/// The reporter refreshes `paused`; the ordinary cancel flag always wins.
pub fn wait_for_window(paused: &AtomicBool, stop: &AtomicBool) -> ControlFlow<()> {
    if !paused.load(Ordering::Relaxed) {
        return ControlFlow::Continue(());
    }
    blocking(|| {
        while paused.load(Ordering::Relaxed) {
            if stop.load(Ordering::Relaxed) {
                return ControlFlow::Break(());
            }
            std::thread::sleep(SLICE);
        }
        if stop.load(Ordering::Relaxed) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
}

/// `block_in_place` where the runtime allows it, and inline where it would
/// panic (a current-thread runtime, as the in-process tests use).
pub(crate) fn blocking<R>(work: impl FnOnce() -> R) -> R {
    if matches!(
        tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()),
        Ok(tokio::runtime::RuntimeFlavor::MultiThread)
    ) {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}

/// Revisit a pacing debt when its cap changes, and observe daily windows
/// throughout the wait. A previous minute's tiny cap must not delay resume.
pub fn pace_dynamic(
    wait: Duration,
    initial_cap: u64,
    cap: &AtomicU64,
    paused: &AtomicBool,
    stop: &AtomicBool,
    mut reprice: impl FnMut(u64) -> Duration,
) -> ControlFlow<()> {
    blocking(|| {
        let mut started = Instant::now();
        let mut wait = wait;
        let mut seen_cap = initial_cap;
        loop {
            if stop.load(Ordering::Relaxed) {
                return ControlFlow::Break(());
            }
            let current = cap.load(Ordering::Relaxed);
            if current != seen_cap {
                wait = reprice(current);
                started = Instant::now();
                seen_cap = current;
            }
            if paused.load(Ordering::Relaxed) {
                std::thread::sleep(SLICE);
                continue;
            }
            let left = wait.saturating_sub(started.elapsed());
            if left.is_zero() {
                return ControlFlow::Continue(());
            }
            std::thread::sleep(left.min(SLICE));
        }
    })
}

/// Holds one transfer to a cap.
///
/// One per *run*, like [`crate::rate::Meter`]: a retry or a resume gets a fresh
/// one, so no credit and no debt survives a transfer that stopped.
#[derive(Debug)]
pub struct Limiter {
    /// The cap the last charge was made against, so a change can be noticed.
    cap: Option<NonZeroU64>,
    /// Bytes of credit. Negative is debt owed to the cap, which is how a chunk
    /// bigger than the bucket is paid for.
    allowance: f64,
    /// When the allowance was last brought up to date.
    last: Instant,
}

impl Limiter {
    #[must_use]
    pub fn new(now: Instant) -> Limiter {
        Limiter {
            cap: None,
            allowance: 0.0,
            last: now,
        }
    }

    /// Charge `bytes` against the cap and say how long to wait before asking
    /// for more.
    ///
    /// `now` is a parameter rather than read from the clock, exactly as
    /// [`crate::rate::Meter::observe`] takes one: a pacing test that waits real
    /// seconds is slow, flaky, and asserts the machine's load as much as the
    /// arithmetic.
    ///
    /// `cap` is a parameter too, and passed on *every* call rather than held as
    /// state with a setter, because the setting is allowed to change while a
    /// transfer runs and there is then no call site that can forget to look. No
    /// limit costs a compare and a return: no clock arithmetic, no bookkeeping,
    /// no sleep — which matters, because the common case is that nobody has set
    /// one and this runs once per 64 KiB for the life of the daemon.
    pub fn charge(&mut self, now: Instant, bytes: u64, cap: Option<NonZeroU64>) -> Duration {
        if cap != self.cap {
            // A cap that has just changed must not be applied to credit earned
            // under the old one: turning 10 MB/s down to 100 KB/s would
            // otherwise hand the transfer 2.5 MB of head start at the moment the
            // user was watching for it to slow down. Debt is kept as it is —
            // it is a number of bytes, and turning the cap *up* should shorten
            // the wait for them, which falls out of dividing by the new cap.
            self.allowance = self.allowance.min(burst_bytes(cap));
            self.cap = cap;
        }

        let Some(cap) = cap else {
            // Unlimited, and the clock still has to move on: leaving `last`
            // behind would let a minute of unlimited transferring be banked as
            // credit the moment a limit was switched back on.
            self.last = now;
            return Duration::ZERO;
        };

        let cap = cap.get() as f64;
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        // Ceiling applied before the charge, which is what makes an idle gap
        // worth at most BURST rather than however long it happened to last.
        self.allowance = (self.allowance + elapsed * cap).min(burst_seconds() * cap);
        self.allowance -= bytes as f64;

        if self.allowance >= 0.0 {
            return Duration::ZERO;
        }
        // `try_from_secs_f64` rather than the panicking form: the settings file
        // is hand-editable, and a cap of one byte a second against a 64 KiB
        // chunk is a legal thing to ask for. Saturating at `Duration::MAX` is
        // the honest answer to "you asked for a speed nothing will ever reach";
        // the sleep below is sliced, so it is still cancellable.
        Duration::try_from_secs_f64(-self.allowance / cap).unwrap_or(Duration::MAX)
    }
}

/// One limiter per host, shared by every transfer running to that host.
///
/// A cap is a statement about a *link* — "no more than this to prod" — and
/// the engine now runs several transfers at once. If each paced itself, three
/// concurrent uploads to a host capped at 1 MB/s would move 3 MB/s, which is
/// the cap ignored precisely when the user reached for it. So a host's
/// transfers charge one bucket between them, and the wait each is told is the
/// wait for its own bytes behind everyone else's.
///
/// A host's limiter lives only while something is running to it. The
/// per-run rule in [`Limiter`]'s docs still holds — a transfer that starts on
/// a quiet host starts with an empty bucket, not with credit or debt left by
/// the last one — and it is kept by counting leases rather than by clearing
/// on a timer, which would have to guess how long "quiet" is.
#[derive(Debug, Default)]
pub struct Shared {
    hosts: Mutex<HashMap<String, Slot>>,
}

#[derive(Debug)]
struct Slot {
    limiter: Limiter,
    /// How many transfers are charging it. Zero removes the slot.
    users: usize,
}

/// One transfer's handle on its host's limiter. Dropped when the run ends.
#[derive(Debug)]
pub struct Lease {
    shared: Arc<Shared>,
    host: String,
}

impl Shared {
    /// Join the limiter for `host`, creating it if this is the first transfer.
    #[must_use]
    pub fn join(self: &Arc<Shared>, host: &str, now: Instant) -> Lease {
        let mut hosts = self
            .hosts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = hosts.entry(host.to_owned()).or_insert_with(|| Slot {
            limiter: Limiter::new(now),
            users: 0,
        });
        slot.users += 1;
        Lease {
            shared: Arc::clone(self),
            host: host.to_owned(),
        }
    }

    /// How many hosts currently have a limiter. For tests.
    #[must_use]
    pub fn hosts(&self) -> usize {
        self.hosts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

impl Lease {
    /// [`Limiter::charge`], against the host's shared bucket.
    ///
    /// The lock is held for the arithmetic only — never across the sleep the
    /// returned wait asks for — so one transfer pacing does not stall another
    /// to the same host from being charged, or from being told to stop.
    pub fn charge(&self, now: Instant, bytes: u64, cap: Option<NonZeroU64>) -> Duration {
        let mut hosts = self
            .shared
            .hosts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match hosts.get_mut(&self.host) {
            Some(slot) => slot.limiter.charge(now, bytes, cap),
            // Cannot happen while a lease is alive; answering "no wait" is the
            // failure that costs a fast chunk rather than a stalled transfer.
            None => Duration::ZERO,
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut hosts = self
            .shared
            .hosts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(slot) = hosts.get_mut(&self.host) {
            slot.users = slot.users.saturating_sub(1);
            if slot.users == 0 {
                hosts.remove(&self.host);
            }
        }
    }
}

/// [`BURST`] as a plain number of seconds.
fn burst_seconds() -> f64 {
    BURST.as_secs_f64()
}

/// How many bytes the bucket holds at `cap`.
fn burst_bytes(cap: Option<NonZeroU64>) -> f64 {
    match cap {
        Some(c) => c.get() as f64 * burst_seconds(),
        // No cap holds no bytes, and clamping to it is what stops an unlimited
        // stretch from becoming credit against a limit set later.
        None => 0.0,
    }
}

/// Wait out a pacing delay, and give up the moment the job is stopped.
///
/// Blocking rather than `tokio::time::sleep`, and that is forced: the only hook
/// into the transport's chunk loop is [`owlery_transport::Progress`], which is a
/// plain synchronous `FnMut` and cannot await. Making it async would change the
/// `Transport` trait for every implementation and every caller, to reach a place
/// four lines away.
///
/// So the thread is blocked, and told so: `block_in_place` hands the rest of
/// this worker's tasks to another thread, which is what keeps the reporter
/// ticking — and the reporter is the thing that sets `stop`. Without it, on a
/// single-core machine with one worker thread, a paced transfer would be a
/// daemon that stops answering the bus and can no longer be told to stop, which
/// is the bug this whole function exists to avoid.
///
/// The sleep is sliced so a cancel costs at most [`SLICE`] rather than the whole
/// wait. A transfer that ignored a cancel for eight seconds because it was
/// pacing would be a Cancel button that visibly does nothing.
pub fn pace(wait: Duration, stop: &AtomicBool) -> ControlFlow<()> {
    if wait.is_zero() {
        return ControlFlow::Continue(());
    }
    if stop.load(Ordering::Relaxed) {
        return ControlFlow::Break(());
    }
    // `block_in_place` panics on a current-thread runtime, and the daemon is
    // not the only thing that runs this code — a unit test's runtime is
    // single-threaded by default. Ask, rather than assume.
    let hand_off = matches!(
        tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()),
        Ok(tokio::runtime::RuntimeFlavor::MultiThread)
    );
    if hand_off {
        tokio::task::block_in_place(|| doze(wait, stop))
    } else {
        doze(wait, stop)
    }
}

/// Sleep until `wait` is up, checking `stop` every [`SLICE`].
fn doze(wait: Duration, stop: &AtomicBool) -> ControlFlow<()> {
    let started = Instant::now();
    loop {
        let left = wait.saturating_sub(started.elapsed());
        if left.is_zero() {
            return ControlFlow::Continue(());
        }
        std::thread::sleep(left.min(SLICE));
        if stop.load(Ordering::Relaxed) {
            return ControlFlow::Break(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixed origin, so every test's timeline is written in plain
    /// milliseconds from zero.
    fn t0() -> Instant {
        Instant::now()
    }

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    fn cap(bytes_per_second: u64) -> Option<NonZeroU64> {
        NonZeroU64::new(bytes_per_second)
    }

    /// 64 KiB, the transport's chunk. Every wait below is a multiple of what
    /// one of these costs, because that is the unit pacing actually works in.
    const CHUNK: u64 = 64 * 1024;

    #[test]
    fn two_transfers_to_one_host_share_the_cap_and_two_hosts_do_not() {
        // Three concurrent uploads to a host capped at 1 MB/s must move 1 MB/s
        // between them, not 3. Proved at the granularity pacing works at: the
        // second chunk charged to a shared bucket in the same instant is told
        // to wait for the first chunk's bytes as well as its own.
        let base = t0();
        let shared = Arc::new(Shared::default());
        let a = shared.join("prod", base);
        let b = shared.join("prod", base);
        let elsewhere = shared.join("staging", base);
        assert_eq!(shared.hosts(), 2);

        let first = a.charge(base, CHUNK, cap(1024 * 1024));
        let second = b.charge(base, CHUNK, cap(1024 * 1024));
        let other_host = elsewhere.charge(base, CHUNK, cap(1024 * 1024));
        assert_eq!(
            first, other_host,
            "a different host has a bucket of its own"
        );
        assert!(
            second > first,
            "the second transfer to the same host must be charged for the first's \
             bytes: {second:?} is not longer than {first:?}"
        );
        let per_chunk = Duration::from_secs_f64(CHUNK as f64 / (1024.0 * 1024.0));
        let gap = second - first;
        assert!(
            (gap.as_millis() as i128 - per_chunk.as_millis() as i128).abs() <= 1,
            "the extra wait is exactly one chunk at the cap: {gap:?} vs {per_chunk:?}"
        );

        // The slot goes when the last transfer to that host lets go, so the
        // next transfer there starts with an empty bucket rather than inheriting
        // this one's debt.
        drop(a);
        assert_eq!(shared.hosts(), 2, "b still holds prod");
        drop(b);
        assert_eq!(shared.hosts(), 1);
        drop(elsewhere);
        assert_eq!(shared.hosts(), 0);
    }

    #[test]
    fn no_limit_never_waits() {
        let base = t0();
        let mut l = Limiter::new(base);
        for i in 0..100 {
            assert_eq!(
                l.charge(at(base, i), 8 * 1024 * 1024, None),
                Duration::ZERO,
                "the common case is no limit, and it must cost nothing"
            );
        }
    }

    #[test]
    fn a_chunk_larger_than_the_whole_cap_is_paid_for_afterwards() {
        let base = t0();
        let mut l = Limiter::new(base);
        // 8 KB/s against a 64 KiB chunk: the bucket could never hold it, so
        // refusing to transfer it would be refusing to transfer at all.
        let wait = l.charge(base, CHUNK, cap(8 * 1024));
        assert_eq!(wait, Duration::from_secs(8));
    }

    #[test]
    fn a_transfer_already_slower_than_the_cap_is_never_held_up() {
        let base = t0();
        let mut l = Limiter::new(base);
        // 100 KB/s of link under a 1 MB/s cap.
        for i in 1..=40 {
            let wait = l.charge(at(base, i * 250), 25_000, cap(1_000_000));
            assert_eq!(wait, Duration::ZERO, "sample {i}");
        }
    }

    #[test]
    fn a_transfer_faster_than_the_cap_is_held_to_it() {
        let base = t0();
        let mut l = Limiter::new(base);
        // An infinitely fast link: every chunk arrives the instant the previous
        // wait is over, so the only thing setting the pace is this. The clock is
        // advanced by each answer, which is what the caller does by sleeping —
        // asking again without doing so reports the same debt twice.
        let mut now = base;
        let mut total = Duration::ZERO;
        for _ in 0..16 {
            let wait = l.charge(now, CHUNK, cap(1_000_000));
            total += wait;
            now += wait;
        }
        // 16 chunks is 1 MiB, and at 1 MB/s that is what it costs. Nothing is
        // knocked off for the bucket: it starts empty, and this transfer never
        // gave it an idle moment to fill in.
        let expected = Duration::from_secs_f64((16 * CHUNK) as f64 / 1_000_000.0);
        assert!(
            total.abs_diff(expected) < Duration::from_millis(1),
            "waited {total:?} to move a MiB through a 1 MB/s cap, expected about {expected:?}"
        );
    }

    #[test]
    fn a_long_idle_gap_banks_no_more_than_a_burst() {
        let base = t0();
        let mut l = Limiter::new(base);
        // A minute of nothing — a connect, a host-key prompt, a snapshot fetch,
        // a job sitting behind another one. A plain token bucket would now owe
        // this transfer six megabytes and let it run at wire speed until they
        // were spent.
        let wait = l.charge(at(base, 60_000), CHUNK, cap(100_000));
        let banked = 100_000.0 * BURST.as_secs_f64();
        let expected = Duration::from_secs_f64((CHUNK as f64 - banked) / 100_000.0);
        assert!(
            wait.abs_diff(expected) < Duration::from_millis(1),
            "a minute of idling bought {wait:?} of head start, not {expected:?}"
        );
        assert!(
            wait > Duration::ZERO,
            "an idle transfer that is then allowed to run unpaced is the bug \
             this ceiling exists for"
        );
    }

    #[test]
    fn turning_the_cap_down_takes_effect_at_the_next_chunk() {
        let base = t0();
        let mut l = Limiter::new(base);
        // Running comfortably under a generous cap, banking the full bucket.
        for i in 1..=10 {
            assert_eq!(
                l.charge(at(base, i * 250), 25_000, cap(10_000_000)),
                Duration::ZERO
            );
        }
        // The user turns it down to 50 KB/s. The 2.5 MB of credit earned under
        // the old cap must not come with it — that would be fifty seconds of
        // running at the old speed while the user watched for it to slow down.
        let wait = l.charge(at(base, 2750), CHUNK, cap(50_000));
        let banked = 50_000.0 * BURST.as_secs_f64();
        let expected = Duration::from_secs_f64((CHUNK as f64 - banked) / 50_000.0);
        assert!(
            wait.abs_diff(expected) < Duration::from_millis(1),
            "waited {wait:?} after the cap was turned down, expected about {expected:?}"
        );
    }

    #[test]
    fn turning_the_cap_up_shortens_a_wait_already_owed() {
        let base = t0();
        let mut fast = Limiter::new(base);
        let mut slow = Limiter::new(base);
        // Both owe for one chunk at 50 KB/s.
        let slow_wait = slow.charge(base, CHUNK, cap(50_000));
        fast.charge(base, CHUNK, cap(50_000));
        // One of them is then raised. The debt is bytes, not seconds, so it
        // costs less time at the higher speed.
        let fast_wait = fast.charge(base, 0, cap(500_000));
        assert!(
            fast_wait < slow_wait / 5,
            "a raised cap left {fast_wait:?} owing against {slow_wait:?}"
        );
    }

    #[test]
    fn a_stretch_with_no_limit_is_not_credit_towards_one_set_later() {
        let base = t0();
        let mut l = Limiter::new(base);
        // A minute of unlimited transfer, then a limit is switched on. If the
        // unlimited stretch counted, the first chunk after it would be free —
        // which is the toggle appearing not to work.
        for i in 1..=60 {
            assert_eq!(
                l.charge(at(base, i * 1000), 8 * 1024 * 1024, None),
                Duration::ZERO
            );
        }
        let wait = l.charge(at(base, 60_000), CHUNK, cap(100_000));
        // Paid for in full, because the bucket was clamped to what a *capped*
        // transfer could have banked and no capped time has passed at all.
        let expected = Duration::from_secs_f64(CHUNK as f64 / 100_000.0);
        assert!(
            wait.abs_diff(expected) < Duration::from_millis(1),
            "the first chunk under a fresh limit waited {wait:?}, expected {expected:?} — \
             the unlimited minute bought it a head start"
        );
    }

    #[test]
    fn an_absurd_cap_is_a_long_wait_and_not_a_panic() {
        let base = t0();
        let mut l = Limiter::new(base);
        // The settings file is hand-editable and one byte a second is a legal
        // thing to write in it.
        let wait = l.charge(base, u64::MAX, cap(1));
        assert!(wait > Duration::from_secs(1_000_000));
    }

    #[test]
    fn nothing_transferred_is_nothing_owed() {
        let base = t0();
        let mut l = Limiter::new(base);
        assert_eq!(l.charge(base, 0, cap(1000)), Duration::ZERO);
    }

    #[test]
    fn pacing_a_stopped_job_stops_it_rather_than_sleeping() {
        // No sleeping in a unit test, so the two answers asserted here are the
        // two that do not sleep: nothing to wait for, and a job that has already
        // been told to stop. The slicing in between is what SLICE is for, and it
        // is exercised end to end against the rig.
        let stop = AtomicBool::new(true);
        assert_eq!(
            pace(Duration::from_secs(600), &stop),
            ControlFlow::Break(())
        );
        assert_eq!(
            pace(Duration::ZERO, &AtomicBool::new(false)),
            ControlFlow::Continue(())
        );
        assert!(
            SLICE < Duration::from_millis(100),
            "a cancel must not wait out a whole pacing sleep"
        );
    }
    #[test]
    fn a_changed_cap_releases_existing_debt_promptly() {
        let cap = AtomicU64::new(1);
        let paused = AtomicBool::new(false);
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(30));
                cap.store(0, Ordering::Relaxed);
            });
            let start = Instant::now();
            assert!(pace_dynamic(Duration::MAX, 1, &cap, &paused, &stop, |new| {
                assert_eq!(new, 0);
                Duration::ZERO
            })
            .is_continue());
            assert!(start.elapsed() < Duration::from_millis(500));
        });
    }
    #[test]
    fn a_window_closing_during_a_pacing_wait_holds_the_next_chunk() {
        let cap = AtomicU64::new(1);
        let paused = AtomicBool::new(false);
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(10));
                paused.store(true, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(120));
                paused.store(false, Ordering::Relaxed);
            });
            let start = Instant::now();
            assert!(pace_dynamic(
                Duration::from_millis(60),
                1,
                &cap,
                &paused,
                &stop,
                |_| unreachable!()
            )
            .is_continue());
            assert!(start.elapsed() >= Duration::from_millis(120));
        });
    }
    #[tokio::test]
    async fn daily_pause_is_cancellable_on_current_thread_test_runtime() {
        let paused = AtomicBool::new(true);
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(30));
                stop.store(true, Ordering::Relaxed);
            });
            assert!(wait_for_window(&paused, &stop).is_break());
        });
    }
}
