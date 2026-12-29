// SPDX-License-Identifier: GPL-3.0-or-later

//! The tabs that were open, kept so the next launch can offer them back.
//!
//! The most-requested thing about tabs in the clients that have them:
//! FileZilla's tracker asks to "save and restore
//! opened tabs", WinSCP built workspaces for it. What is kept is small — for
//! each connected tab, the host alias and where its two panes were — and it is
//! written whenever the tabs change, so the file is always what the window
//! shows and quitting has nothing to do. **It is state, not configuration**:
//! `$XDG_STATE_HOME/owlery/workspace.json`, beside the daemon's queue, because
//! nobody copies it to a new machine and nobody edits it by hand — which is
//! also why an unreadable file is simply an empty one, where the bookmarks
//! file (hand-edited, precious) is loaded read-only and left alone.
//!
//! Two things it deliberately does not do:
//!
//! * **It does not reconnect on its own by default.** Every saved tab is a
//!   host-key check and possibly a credential prompt, and a program that
//!   opens three connections the moment it starts, to hosts the user has not
//!   named today, is spending their trust before they have typed anything.
//!   The connect sheet *offers* the tabs back; `Settings::reopen_tabs` makes it
//!   automatic for the people who want that, off by default.
//! * **It does not save a tab that never connected.** The sheet, a host-key
//!   card still waiting, a connection that failed — none of them is a place the
//!   user was, so none of them is a place to go back to.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::tabs_view::{self, Place};

/// One tab as it was: the host, and where each pane stood.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTab {
    pub host: String,
    pub remote: String,
    /// `None` when the local pane had not landed anywhere yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<String>,
}

/// Every connected tab, in strip order, and which one was on top.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Workspace {
    pub tabs: Vec<SavedTab>,
    pub current: usize,
}

impl Workspace {
    /// Where the file lives: `$XDG_STATE_HOME/owlery/workspace.json`.
    #[must_use]
    pub fn path() -> Option<PathBuf> {
        let dirs = directories::ProjectDirs::from("io", "owlery", "owlery")?;
        // `directories` only exposes state_dir on platforms that define one;
        // Linux does. The same fallback the daemon uses for its queue.
        let dir = dirs.state_dir().unwrap_or_else(|| dirs.data_dir());
        Some(dir.join("workspace.json"))
    }

    /// Read what was open. Missing or unreadable is empty: this is a
    /// convenience, and a first launch is not a failure.
    #[must_use]
    pub fn load(path: &Path) -> Workspace {
        match std::fs::read(path) {
            Ok(body) => match serde_json::from_slice::<Workspace>(&body) {
                Ok(ws) => ws,
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "workspace file ignored");
                    Workspace::default()
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => Workspace::default(),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "workspace file ignored");
                Workspace::default()
            }
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let body = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        // Beside it and renamed over, as `window_size` does: a crash or a full
        // disk mid-write left half a file, which read back as no tabs at all,
        // so the next start lost every tab the user had open (2026-12-09).
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, path)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }
}

/// What to keep, given what the strip shows.
///
/// Only tabs that are somewhere — a host *and* a remote folder — and the
/// current index re-counted among those, since a sheet tab to the left of the
/// current one is not saved and would otherwise shift it.
#[must_use]
pub fn snapshot(places: &[Place], active: usize) -> Workspace {
    let mut tabs = Vec::new();
    let mut current = 0;
    for (i, place) in places.iter().enumerate() {
        let (Some(host), Some(folder)) = (&place.host, &place.folder) else {
            continue;
        };
        if i == active {
            current = tabs.len();
        }
        tabs.push(SavedTab {
            host: host.clone(),
            remote: folder.clone(),
            local: place.local.clone(),
        });
    }
    Workspace { tabs, current }
}

/// What the connect sheet says about a saved workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    /// The button: "Reopen prod", or "Reopen 3 tabs".
    pub button: String,
    /// The tabs by name, the way the strip would name them, so the user can
    /// see what they are agreeing to before three host-key cards appear.
    pub detail: String,
}

/// The offer for a workspace, or `None` when there is nothing to offer.
#[must_use]
pub fn offer(ws: &Workspace) -> Option<Offer> {
    if ws.tabs.is_empty() {
        return None;
    }
    let places: Vec<Place> = ws
        .tabs
        .iter()
        .map(|t| Place::at(&t.host, &t.remote))
        .collect();
    let names = tabs_view::titles(&places);
    let button = match ws.tabs.len() {
        1 => format!("Reopen {}", names[0]),
        n => format!("Reopen {n} tabs"),
    };
    Some(Offer {
        button,
        detail: names.join(", "),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_tabs_that_are_somewhere_are_kept() {
        // A sheet, a tab still checking a host key, and two connected tabs.
        let places = [
            Place::default(),
            Place::heading_for("staging"),
            Place::at("prod", "/srv/www").with_local("/home/me"),
            Place::at("prod", "/var/log"),
        ];
        let ws = snapshot(&places, 3);
        assert_eq!(ws.tabs.len(), 2);
        assert_eq!(ws.tabs[0].host, "prod");
        assert_eq!(ws.tabs[0].remote, "/srv/www");
        assert_eq!(ws.tabs[0].local.as_deref(), Some("/home/me"));
        assert_eq!(ws.tabs[1].local, None);
        // The current tab was the fourth in the strip and is the second kept.
        assert_eq!(ws.current, 1);
    }

    #[test]
    fn a_current_tab_that_is_not_kept_falls_back_to_the_first() {
        let places = [Place::at("prod", "/srv"), Place::default()];
        assert_eq!(snapshot(&places, 1).current, 0);
    }

    #[test]
    fn nothing_connected_is_an_empty_workspace_with_no_offer() {
        let ws = snapshot(&[Place::default(), Place::heading_for("x")], 0);
        assert!(ws.is_empty());
        assert_eq!(offer(&ws), None);
    }

    #[test]
    fn the_offer_names_the_tabs_the_way_the_strip_would() {
        let ws = snapshot(
            &[
                Place::at("prod", "/srv/www"),
                Place::at("staging", "/srv/www"),
                Place::at("prod", "/var/log"),
            ],
            0,
        );
        let o = offer(&ws).unwrap();
        assert_eq!(o.button, "Reopen 3 tabs");
        assert_eq!(o.detail, "prod · www, staging, prod · log");
        // One tab is named, not counted.
        let one = snapshot(&[Place::at("prod", "/srv/www")], 0);
        assert_eq!(offer(&one).unwrap().button, "Reopen prod");
    }

    #[test]
    fn the_file_round_trips_and_an_older_file_without_local_still_reads() {
        let ws = snapshot(
            &[
                Place::at("prod", "/srv").with_local("/home/me"),
                Place::at("dev", "/"),
            ],
            1,
        );
        let text = serde_json::to_string(&ws).unwrap();
        assert_eq!(serde_json::from_str::<Workspace>(&text).unwrap(), ws);
        let older = r#"{"tabs":[{"host":"prod","remote":"/srv"}]}"#;
        let back: Workspace = serde_json::from_str(older).unwrap();
        assert_eq!(back.tabs[0].local, None);
        assert_eq!(back.current, 0);
    }

    #[test]
    fn a_missing_or_broken_file_is_empty_not_an_error() {
        let dir = std::env::temp_dir().join(format!("owlery-ws-{}", std::process::id()));
        let path = dir.join("workspace.json");
        assert!(Workspace::load(&path).is_empty());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, b"{ not json").unwrap();
        assert!(Workspace::load(&path).is_empty());
        let ws = snapshot(&[Place::at("prod", "/srv")], 0);
        ws.save(&path).unwrap();
        assert_eq!(Workspace::load(&path), ws);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
