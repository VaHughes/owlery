// SPDX-License-Identifier: GPL-3.0-or-later

//! How fast a transfer is actually going.
//!
//! A rate is a *measurement*, and the only place with the two things a
//! measurement needs — a byte count and a clock — is the daemon. The window sees
//! byte counts arriving over D-Bus at whatever moment the bus delivers them, so
//! a rate derived there would be measuring the bus rather than the transfer, and
//! would go to zero every time the window was busy.
//!
//! It is also the only number in the queue that must **not** survive a restart.
//! `bytes_done` is a resume point and is written to the queue file; a speed read
//! back from disk is a speed from before the daemon died, attached to a job that
//! is not moving. So this type is held in memory by the running transfer and
//! nowhere else — see [`crate::queue::Job::bytes_per_second`], which is skipped
//! by serde rather than merely never set.
//!
//! The maths is a sliding window rather than an exponential average because it
//! answers the stall correctly for free: samples are taken on a timer whether or
//! not any bytes moved, so a transfer that stops feeding data keeps sampling the
//! same count and the rate falls honestly to zero. An average weighted by
//! arrival would instead hold the last good speed for as long as nothing new
//! arrived — which is exactly the moment a user is staring at the number
//! wondering whether anything is happening.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How far back a rate looks.
///
/// Long enough to ride out the chunk-sized jitter of a single SFTP read, short
/// enough that slowing down shows up while the user is still watching. At the
/// engine's 250 ms sampling cadence this is about twenty samples.
const WINDOW: Duration = Duration::from_secs(5);

/// Refuse to report a rate measured over less time than this.
///
/// The first sample pair of a transfer spans one timer tick, and dividing a
/// chunk by a quarter of a second produces a number that is arithmetically
/// correct and wildly wrong as a description of the transfer — it is the burst
/// speed of one buffer. Showing nothing for the first second is better than
/// showing "412 MB/s" and then correcting it downwards.
const MIN_SPAN: Duration = Duration::from_millis(750);

/// A sliding-window rate meter for one running transfer.
///
/// Created per *run*, not per job: a retry or a resume gets a new one, which is
/// why nothing here has to detect either. The only case it does have to detect
/// is a byte count that goes backwards within a single run, which cannot happen
/// today and would be a silent negative if it ever did.
#[derive(Debug, Default)]
pub struct Meter {
    samples: VecDeque<(Instant, u64)>,
}

impl Meter {
    #[must_use]
    pub fn new() -> Meter {
        Meter {
            samples: VecDeque::new(),
        }
    }

    /// Record where the transfer had got to at `now`.
    ///
    /// `now` is a parameter rather than read from the clock so the maths can be
    /// tested without sleeping — a rate test that waits for real seconds is a
    /// test that is either slow or flaky, and usually both.
    pub fn observe(&mut self, now: Instant, bytes: u64) {
        // A count that went backwards means this is no longer a continuation of
        // what we were measuring. Keeping the older samples would report a
        // negative span as a saturating zero and hold it there; starting again
        // reports "unknown" for MIN_SPAN and then the truth.
        if self.samples.back().is_some_and(|&(_, b)| bytes < b) {
            self.samples.clear();
        }
        self.samples.push_back((now, bytes));

        // Drop samples that have fallen out of the window, but always keep one
        // that straddles its far edge: pruning to only what is *inside* the
        // window shortens the span every time and, at a steady cadence, would
        // leave a single sample and no measurable span at all.
        let cutoff = now.checked_sub(WINDOW);
        while self.samples.len() > 1 {
            let second_oldest = self.samples[1].0;
            if cutoff.is_some_and(|c| second_oldest <= c) {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    /// Bytes per second over the window, or `None` when there is not yet enough
    /// to say.
    ///
    /// `None` and `Some(0)` are different answers and both are useful: the first
    /// is "we do not know yet", the second is "it is stalled". Collapsing them
    /// would make a transfer that has just started indistinguishable from one
    /// that has stopped, at the two moments a user most wants to tell them
    /// apart.
    #[must_use]
    pub fn rate(&self) -> Option<u64> {
        let (t0, b0) = *self.samples.front()?;
        let (t1, b1) = *self.samples.back()?;
        let span = t1.checked_duration_since(t0)?;
        if span < MIN_SPAN {
            return None;
        }
        let moved = b1.checked_sub(b0)?;
        // f64 rather than integer division: at 5 seconds and a few hundred
        // bytes, integer arithmetic rounds a slow-but-moving transfer to a flat
        // zero, which reads as stalled.
        Some((moved as f64 / span.as_secs_f64()).round() as u64)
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

    #[test]
    fn one_sample_is_not_a_rate() {
        let base = t0();
        let mut m = Meter::new();
        assert_eq!(m.rate(), None, "an empty meter knows nothing");
        m.observe(base, 0);
        assert_eq!(m.rate(), None);
    }

    #[test]
    fn a_span_shorter_than_the_minimum_is_not_a_rate() {
        let base = t0();
        let mut m = Meter::new();
        m.observe(at(base, 0), 0);
        m.observe(at(base, 250), 1_000_000);
        // Arithmetically 4 MB/s, and it is the size of one buffer arriving.
        assert_eq!(m.rate(), None, "one tick is a burst, not a speed");
    }

    #[test]
    fn a_steady_transfer_reports_its_speed() {
        let base = t0();
        let mut m = Meter::new();
        for i in 0..=8 {
            m.observe(at(base, i * 250), i * 250_000);
        }
        // 250 KB every 250 ms is 1 MB/s.
        assert_eq!(m.rate(), Some(1_000_000));
    }

    #[test]
    fn a_stall_falls_to_zero_rather_than_holding_the_last_good_speed() {
        let base = t0();
        let mut m = Meter::new();
        for i in 0..=8 {
            m.observe(at(base, i * 250), i * 250_000);
        }
        assert_eq!(m.rate(), Some(1_000_000));

        // The reporter keeps sampling on its timer even though the transfer has
        // stopped feeding it bytes. Once the window holds only stalled samples
        // the answer must be zero, not the megabyte a second it was doing.
        let stalled_at = 8 * 250_000;
        for i in 9..=40 {
            m.observe(at(base, i * 250), stalled_at);
        }
        assert_eq!(
            m.rate(),
            Some(0),
            "a stalled transfer is stalled, and saying otherwise is the bug"
        );
    }

    #[test]
    fn the_window_forgets_speeds_older_than_itself() {
        let base = t0();
        let mut m = Meter::new();
        // Fast for two seconds: 1 MB per 250 ms, so 4 MB/s.
        for i in 0..=8 {
            m.observe(at(base, i * 250), i * 1_000_000);
        }
        assert_eq!(m.rate(), Some(4_000_000));

        // Then slow, for well over the window: 100 KB per 250 ms, 400 KB/s.
        let mut bytes = 8 * 1_000_000;
        for i in 9..=48 {
            bytes += 100_000;
            m.observe(at(base, i * 250), bytes);
        }
        assert_eq!(
            m.rate(),
            Some(400_000),
            "the fast opening has left the window entirely"
        );
    }

    #[test]
    fn the_window_keeps_a_span_to_measure_over() {
        let base = t0();
        let mut m = Meter::new();
        // Sample far more slowly than the window is long. Pruning to only what
        // is inside the window would leave one sample and no answer at all.
        for i in 0..4 {
            m.observe(at(base, i * 30_000), i * 30_000_000);
        }
        assert_eq!(
            m.rate(),
            Some(1_000_000),
            "a sample straddling the window's edge is what gives it a span"
        );
    }

    #[test]
    fn a_count_that_goes_backwards_starts_the_measurement_again() {
        let base = t0();
        let mut m = Meter::new();
        for i in 0..=8 {
            m.observe(at(base, i * 250), i * 250_000);
        }
        assert_eq!(m.rate(), Some(1_000_000));

        // Whatever this is, it is not a continuation of what was being measured.
        m.observe(at(base, 2250), 0);
        assert_eq!(
            m.rate(),
            None,
            "unknown, rather than a number about nothing"
        );

        for i in 1..=4 {
            m.observe(at(base, 2250 + i * 250), i * 500_000);
        }
        assert_eq!(m.rate(), Some(2_000_000), "and then measures what is there");
    }

    #[test]
    fn a_slow_transfer_is_not_rounded_to_stalled() {
        let base = t0();
        let mut m = Meter::new();
        // 300 bytes a second, which integer division over a 5-second window
        // would floor to zero and draw as a stall.
        for i in 0..=20 {
            m.observe(at(base, i * 250), i * 75);
        }
        assert_eq!(m.rate(), Some(300));
    }
}
