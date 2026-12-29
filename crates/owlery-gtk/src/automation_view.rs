// SPDX-License-Identifier: GPL-3.0-or-later

//! The saved automation form and its explanatory text, without GTK.

use owlery_daemon::automation::{Spec, Trigger, View};
use owlery_daemon::queue::Direction;

#[derive(Default, Clone)]
pub struct Draft {
    pub name: String,
    pub host: String,
    pub local_root: String,
    pub remote_root: String,
    pub watch: bool,
    pub download: bool,
    pub minutes: u64,
    pub debounce: u64,
    pub excludes: String,
    pub allow_overwrite: bool,
}

impl Draft {
    pub fn spec(&self) -> Result<Spec, String> {
        if self.watch && self.download {
            return Err(
                "Watching follows changes on this machine and sends them to the server.".into(),
            );
        }
        let spec = Spec {
            name: self.name.trim().into(),
            host: self.host.trim().into(),
            local_root: self.local_root.clone(),
            remote_root: self.remote_root.clone(),
            direction: if self.download {
                Direction::Download
            } else {
                Direction::Upload
            },
            trigger: if self.watch {
                Trigger::Watch {
                    debounce_seconds: self.debounce,
                }
            } else {
                Trigger::Interval {
                    seconds: self
                        .minutes
                        .checked_mul(60)
                        .ok_or("The interval is too large.")?,
                }
            },
            excludes: self
                .excludes
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
            allow_overwrite: self.allow_overwrite,
        };
        spec.validate()?;
        Ok(spec)
    }
}

pub const PROMISE: &str = "SFTP folders only. Runs in the transfer daemon, even after this window closes. Adds missing files and folders; never deletes destination files. Newer or uncertain destination copies are left alone and reported.";
pub const REPLACE: &str = "Allow future runs to replace older destination files (previous versions follow your history settings)";

pub fn description(view: &View) -> String {
    let direction = match view.spec.direction {
        Direction::Upload => "Local → server",
        Direction::Download => "Server → local",
    };
    let trigger = match view.spec.trigger {
        Trigger::Interval { seconds } => match seconds / 60 {
            1 => "every minute".to_owned(),
            minutes => format!("every {minutes} minutes"),
        },
        Trigger::Watch { debounce_seconds } => format!(
            "watching local changes, {} seconds to settle",
            debounce_seconds
        ),
    };
    format!(
        "{direction} · {trigger}\n{}: {} ↔ {}",
        view.spec.host, view.spec.local_root, view.spec.remote_root
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watching_never_silently_reverses_a_download() {
        let draft = Draft {
            watch: true,
            download: true,
            ..Draft::default()
        };
        assert!(draft.spec().unwrap_err().contains("this machine"));
    }

    #[test]
    fn huge_intervals_do_not_wrap_into_frequent_runs() {
        let draft = Draft {
            minutes: u64::MAX,
            ..Draft::default()
        };
        assert!(draft.spec().unwrap_err().contains("too large"));
    }
}
