// SPDX-License-Identifier: GPL-3.0-or-later

//! Daily wall-clock windows. Policy takes the minute explicitly so midnight,
//! boundaries and clock changes can be tested without waiting for the clock.

use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BandwidthSchedule {
    pub enabled: bool,
    pub start_minute: u16,
    pub end_minute: u16,
    /// Zero adds no ceiling; any ordinary per-host cap still applies.
    pub limit_kb: u64,
    pub pause_outside: bool,
}

impl Default for BandwidthSchedule {
    fn default() -> Self {
        Self {
            enabled: false,
            start_minute: 22 * 60,
            end_minute: 6 * 60,
            limit_kb: 0,
            pause_outside: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bandwidth {
    pub limit: Option<NonZeroU64>,
    pub paused: bool,
}

impl BandwidthSchedule {
    pub fn contains(&self, minute: u16) -> bool {
        // An invalid hand-edited window never grants permission to transfer.
        if self.start_minute >= 1440 || self.end_minute >= 1440 || minute >= 1440 {
            return false;
        }
        match self.start_minute.cmp(&self.end_minute) {
            std::cmp::Ordering::Less => (self.start_minute..self.end_minute).contains(&minute),
            std::cmp::Ordering::Greater => minute >= self.start_minute || minute < self.end_minute,
            std::cmp::Ordering::Equal => true, // Explicit all-day window.
        }
    }

    pub fn description(&self) -> String {
        if !self.enabled {
            return "No bandwidth schedule. Ordinary speed limits still apply.".into();
        }
        if self.start_minute >= 1440 || self.end_minute >= 1440 {
            return "The bandwidth schedule has invalid times. Transfers wait until it is corrected or disabled.".into();
        }
        let time = |m: u16| format!("{:02}:{:02}", m / 60, m % 60);
        let window = if self.start_minute == self.end_minute {
            "all day".into()
        } else {
            format!("{}–{}", time(self.start_minute), time(self.end_minute))
        };
        let speed = if self.limit_kb == 0 {
            "no additional speed limit".into()
        } else {
            format!("at most {} KB/s per server", self.limit_kb)
        };
        let outside = if self.pause_outside {
            "Outside this window, queued and active transfers wait automatically."
        } else {
            "Outside this window, ordinary speed limits apply."
        };
        format!("Every day {window}, in this machine's local time: {speed}. {outside} Midnight windows are supported; equal times mean all day.")
    }
}

impl crate::Settings {
    pub fn bandwidth_at(&self, host: &str, minute: u16) -> Bandwidth {
        let base = self.speed_limit_bytes(host);
        let schedule = &self.bandwidth_schedule;
        if !schedule.enabled {
            return Bandwidth {
                limit: base,
                paused: false,
            };
        }
        if schedule.start_minute >= 1440 || schedule.end_minute >= 1440 || minute >= 1440 {
            return Bandwidth {
                limit: base,
                paused: true,
            };
        }
        if !schedule.contains(minute) {
            return Bandwidth {
                limit: base,
                paused: schedule.pause_outside,
            };
        }
        let timed = NonZeroU64::new(schedule.limit_kb.saturating_mul(1024));
        let limit = match (base, timed) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        Bandwidth {
            limit,
            paused: false,
        }
    }

    pub fn bandwidth_now(&self, host: &str) -> Bandwidth {
        let now = jiff::ZonedDateTime::now();
        self.bandwidth_at(host, now.hour() as u16 * 60 + now.minute() as u16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overnight_window_has_precise_boundaries_and_resumes_after_midnight() {
        let mut s = crate::Settings::default();
        s.bandwidth_schedule.enabled = true;
        for minute in [0, 359, 1320, 1439] {
            assert!(!s.bandwidth_at("host", minute).paused);
        }
        for minute in [360, 800, 1319] {
            assert!(s.bandwidth_at("host", minute).paused);
        }
        s.bandwidth_schedule.enabled = false;
        assert!(!s.bandwidth_at("host", 800).paused);
    }

    #[test]
    fn day_window_and_all_day_are_unambiguous() {
        let mut window = BandwidthSchedule {
            start_minute: 480,
            end_minute: 1020,
            ..Default::default()
        };
        assert!(!window.contains(479));
        assert!(window.contains(480));
        assert!(window.contains(1019));
        assert!(!window.contains(1020));
        window.end_minute = 480;
        assert!(window.contains(0));
        assert!(window.contains(1439));
        window.start_minute = 1500;
        assert!(!window.contains(1500));
        assert!(!window.contains(0));
    }

    #[test]
    fn schedule_never_relaxes_an_explicit_host_cap() {
        let mut s = crate::Settings {
            speed_limits_on: true,
            speed_limit_kb: 128,
            ..Default::default()
        };
        s.bandwidth_schedule = BandwidthSchedule {
            enabled: true,
            limit_kb: 64,
            pause_outside: false,
            ..Default::default()
        };
        s.host_speed_limit_kb.insert("slow".into(), 32);
        assert_eq!(s.bandwidth_at("slow", 0).limit.unwrap().get(), 32 * 1024);
        assert_eq!(s.bandwidth_at("other", 0).limit.unwrap().get(), 64 * 1024);
        assert_eq!(
            s.bandwidth_at("other", 800).limit.unwrap().get(),
            128 * 1024
        );
    }
    #[test]
    fn invalid_enabled_window_cannot_become_unrestricted_outside_time() {
        let mut settings = crate::Settings {
            bandwidth_schedule: BandwidthSchedule {
                enabled: true,
                start_minute: 1440,
                end_minute: 0,
                pause_outside: false,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(settings.bandwidth_at("host", 0).paused);
        settings.bandwidth_schedule.start_minute = 0;
        assert!(settings.bandwidth_at("host", 1440).paused);
    }
}
