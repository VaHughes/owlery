// SPDX-License-Identifier: GPL-3.0-or-later

//! How big the window was, kept so the next launch opens the same size.
//!
//! **Size and maximized, never position.** GTK 4 has no call that places a
//! window — on Wayland a client is not allowed to, and GTK dropped the X11 one
//! to match — so "where the window was" is the compositor's to decide, and it
//! is also what answers the question that held this back: *what should a
//! restored window do on a different monitor?* It opens on whichever monitor
//! the compositor puts it on, at the remembered size clamped to that monitor.
//! A window saved on a 4K screen and opened on a laptop comes up as large as
//! the laptop allows rather than hanging off it, and **the clamp is never
//! written back**: the larger size is still there for the day the big screen
//! is plugged in again.
//!
//! **Only a size somebody chose is recorded**: one the window moved to while
//! floating, after Owlery's own sizing had settled. Not the size it happened to
//! be when the focus moved (a focus change notifies the same way a resize
//! does), not the size the restore asked for — possibly clamped — and not the
//! size the browser grows the card to. GDK keeps Wayland's `resizing` state to
//! itself, so "the user dragged it" is not something GTK can be asked; "it
//! changed, and we did not change it" is the nearest honest reading. A tiled
//! or maximized window's size is the compositor's: remembering half a screen
//! as the floating size would hand the next floating launch a shape nobody
//! asked for. Maximized is remembered as maximized, keeping the floating size
//! underneath it for when they un-maximize. Fullscreen is a mode people leave,
//! and changes nothing.
//!
//! **Some compositors' states mean nothing, and Hyprland's is one.** It sends
//! every toplevel all four tiled edges at creation and *maximized* at first
//! map — to stop clients drawing their own decorations, by its own comment —
//! and never takes either back, so a floating window there reads as maximized
//! and tiled for its whole life. Taken at face value that writes "maximized"
//! on every launch and never a size. The tell is the connect card: it is not
//! resizable, so no honest compositor maximizes it. **A compositor that says it
//! has gets nothing recorded for the rest of the run**, because nothing GTK can
//! see there separates a floating window from a tiled or maximized one, and a
//! wrong size is worse than none. Geometry there is the compositor's, and its
//! own window rules are the way to set it. A size remembered elsewhere is
//! still restored, clamped as usual.
//!
//! **State, not configuration**, beside `workspace.json` in
//! `$XDG_STATE_HOME/owlery/`, for the same reasons: nobody copies a window
//! size to a new machine, where the monitors differ, and nobody edits it by
//! hand. Kept out of the settings file on purpose — the Settings screen holds
//! a copy of that file for as long as it is open and writes the whole copy
//! back on every change, so a size recorded meanwhile would be quietly undone.

use std::cell::{Cell, RefCell};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk4::prelude::*;
use gtk4::{gdk, glib, ApplicationWindow};
use serde::{Deserialize, Serialize};

/// What the browser grows a window to when nothing has been remembered: two
/// panes and the sidebar, readable. The size the window has always opened at.
pub const FIRST: (i32, i32) = (1000, 620);

/// Room left on the monitor for bars and docks when a size is clamped to it.
pub const MARGIN: i32 = 64;

/// The window as last chosen. Logical pixels, as GTK measures widgets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    /// The floating size. `0` means none has been chosen yet.
    pub width: i32,
    pub height: i32,
    pub maximized: bool,
}

/// What the window is doing right now, read off GTK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    pub width: i32,
    pub height: i32,
    pub maximized: bool,
    pub fullscreen: bool,
    pub tiled: bool,
    /// The size moved since the last look, and not because Owlery moved it.
    pub size_moved: bool,
    /// The compositor has shown its maximized and tiled states to be noise —
    /// see the module comment.
    pub states_mean_nothing: bool,
    /// Whether the window is a workspace — resizable — rather than the fixed
    /// card the connect sheet and a host-key verdict are drawn on.
    pub workspace: bool,
}

/// What to remember, given what was remembered and what the window is doing.
/// `None` when there is nothing new worth writing.
#[must_use]
pub fn record(before: Saved, seen: Seen) -> Option<Saved> {
    // The card's size is the card's, fixed by design, and recording it would
    // open the next browser at the width of a host-key verdict.
    if !seen.workspace || seen.fullscreen {
        return None;
    }
    if seen.states_mean_nothing {
        return None;
    }
    let by_hand = seen.size_moved && seen.width > 0 && seen.height > 0;
    let after = if seen.maximized {
        Saved {
            maximized: true,
            ..before
        }
    } else if by_hand && !seen.tiled {
        Saved {
            width: seen.width,
            height: seen.height,
            maximized: false,
        }
    } else {
        // Un-maximized, tiled, or merely looked at: whatever the size is now,
        // nobody dragged it there.
        Saved {
            maximized: false,
            ..before
        }
    };
    (after != before).then_some(after)
}

/// How the browser should size a window that was the connect card a moment
/// ago.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Restore {
    pub width: i32,
    pub height: i32,
    pub maximize: bool,
}

/// The size to grow to: the remembered one if there is one, else [`FIRST`];
/// either way no larger than the monitor the window is on, when that is known,
/// less [`MARGIN`] for its bars. A size request is a minimum, so a window asked
/// to be the whole monitor is pushed under a panel with its bottom edge off
/// screen, and a compositor that sends no bounds (Hyprland sends none) gives
/// GTK nothing to correct it with.
///
/// No floor is imposed on a remembered size. The user dragged the window to
/// it, so the widgets already allowed it, and they will refuse anything
/// smaller by themselves.
#[must_use]
pub fn restore(saved: Saved, monitor: Option<(i32, i32)>) -> Restore {
    let (mut width, mut height) = if saved.width > 0 && saved.height > 0 {
        (saved.width, saved.height)
    } else {
        FIRST
    };
    if let Some((mw, mh)) = monitor.filter(|&(w, h)| w > MARGIN && h > MARGIN) {
        width = width.min(mw - MARGIN);
        height = height.min(mh - MARGIN);
    }
    Restore {
        width,
        height,
        maximize: saved.maximized,
    }
}

/// Sway centers the initial card, then leaves its top left corner in place
/// when it grows into the browser. A small "Connecting" card can put the
/// entire queue below the screen. Reserve only the space needed to fit the
/// browser after that growth. GTK still accounts for the card's own size.
fn initial_request(saved: Saved, monitor: (i32, i32)) -> (i32, i32) {
    if monitor.0 <= MARGIN || monitor.1 <= MARGIN {
        return (0, 0);
    }
    let plan = restore(saved, Some(monitor));
    let space = |browser: i32, screen: i32| {
        // With equal space on both sides, the card can grow by the
        // unused space left beside the finished browser.
        let spare = screen - MARGIN - browser;
        (browser - spare).max(0)
    };
    (space(plan.width, monitor.0), space(plan.height, monitor.1))
}

impl Saved {
    /// `$XDG_STATE_HOME/owlery/window.json`.
    #[must_use]
    pub fn path() -> Option<PathBuf> {
        let dirs = directories::ProjectDirs::from("io", "owlery", "owlery")?;
        let dir = dirs.state_dir().unwrap_or_else(|| dirs.data_dir());
        Some(dir.join("window.json"))
    }

    /// Missing or unreadable is nothing remembered: a first launch, not a
    /// failure, the same rule `workspace.json` follows.
    #[must_use]
    pub fn load(path: &Path) -> Saved {
        match std::fs::read(path) {
            Ok(body) => serde_json::from_slice(&body).unwrap_or_else(|e| {
                tracing::warn!(path = %path.display(), error = %e, "window size file ignored");
                Saved::default()
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Saved::default(),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "window size file ignored");
                Saved::default()
            }
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let body = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        // Beside it and renamed over, so a crash mid-write leaves the old
        // size rather than half a file.
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, path)
    }
}

thread_local! {
    /// Restored once per run. Going back to the sheet and connecting again
    /// must not snap a window the user has resized since launch back to last
    /// time's size — the browser is drawn again, but the window is not new.
    static RESTORED: Cell<bool> = const { Cell::new(false) };
    /// Size changes before this are Owlery's own — the grow, its release, the
    /// compositor's answer — and are taken as the new baseline, not a choice.
    static QUIET_UNTIL: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// How long after Owlery sizes the window a change is still that sizing.
const SETTLING: Duration = Duration::from_millis(1500);

/// Grow a window that was the connect card into a browser.
///
/// `set_size_request` rather than `set_default_size`, because a default only
/// applies to a window that has never been shown and this one is already up
/// at the card's size. Released on the next idle, because a size request left
/// in place is a permanent floor in the window's hints — a tiling window
/// manager's instruction never to tile it smaller (see `browser::present`).
pub fn grow_to_browser(window: &ApplicationWindow) {
    QUIET_UNTIL.with(|q| q.set(Some(Instant::now() + SETTLING)));
    if RESTORED.with(|r| r.replace(true)) {
        // Not the first browser of this run: the old floor, and nothing else.
        let floor = restore(Saved::default(), monitor_size(window));
        request_then_release(window, floor.width, floor.height, false);
        return;
    }
    let saved = Saved::path().map(|p| Saved::load(&p)).unwrap_or_default();
    let plan = restore(saved, monitor_size(window));
    tracing::info!(
        width = plan.width,
        height = plan.height,
        maximize = plan.maximize,
        "restoring the window size"
    );
    // The default size too, which is what GTK goes back to when a window that
    // opened maximized is un-maximized; without it that is the card's width.
    window.set_default_size(plan.width, plan.height);
    request_then_release(window, plan.width, plan.height, plan.maximize);
}

/// Maximizing waits for the idle too: at this point the window is still the
/// card, which is not resizable until the tab says it is a workspace, and a
/// compositor is entitled to ignore a request to maximize a fixed-size window.
fn request_then_release(window: &ApplicationWindow, width: i32, height: i32, maximize: bool) {
    window.set_size_request(width, height);
    let w = window.clone();
    glib::idle_add_local_once(move || {
        w.set_size_request(-1, -1);
        if maximize {
            w.maximize();
        }
    });
}

/// The logical size of the monitor the window is on, if GTK knows yet.
fn monitor_size(window: &ApplicationWindow) -> Option<(i32, i32)> {
    let surface = window.surface()?;
    let monitor = gdk::Display::default()?.monitor_at_surface(&surface)?;
    let g = monitor.geometry();
    Some((g.width(), g.height()))
}

/// Prepare the first card and write down each size the user settles on.
///
/// Off the surface's own size and state notifications, debounced: a drag
/// resizes sixty times a second and the file wants the size it ends at. Every
/// way the window can change shape — a drag, a tile, maximize — passes through
/// the surface, which `GtkWindow`'s default size does not reliably notify for.
/// Written on each settle rather than at close, because a window killed with
/// the session never gets to close.
pub fn remember(window: &ApplicationWindow) {
    let Some(path) = Saved::path() else {
        return;
    };
    let Some(surface) = window.surface() else {
        return;
    };
    let saved = Saved::load(&path);
    // This compensates for Sway's placement of floating windows. Other
    // compositors have their own rules. Mutter can interpret a large
    // fixed card as an instruction to maximize it.
    let sway = std::env::var_os("SWAYSOCK").is_some()
        || std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|names| {
            names
                .split(':')
                .any(|name| name.eq_ignore_ascii_case("sway"))
        });
    if let Some(monitor) = monitor_size(window).filter(|_| sway) {
        let (width, height) = initial_request(saved, monitor);
        window.set_size_request(width, height);
        // Ctrl+T can make the window resizable before any connection.
        // Free the minimum and let the tab strip use the existing space.
        // A browser releases its own request in grow_to_browser.
        window.connect_resizable_notify(|w| {
            if w.is_resizable() && !RESTORED.with(Cell::get) {
                QUIET_UNTIL.with(|q| q.set(Some(Instant::now() + SETTLING)));
                w.set_size_request(-1, -1);
                if w.width() > 0 && w.height() > 0 {
                    w.set_default_size(w.width(), w.height());
                }
            }
        });
    }
    let watch = Rc::new(Watch {
        path,
        last: Cell::new(saved),
        pending: RefCell::new(None),
        size: Cell::new((0, 0)),
        states_mean_nothing: Cell::new(false),
        floating: Cell::new(true),
    });
    // Before the first notification too: the card may already have been
    // configured by the time this is connected.
    watch.notice(window);
    let weak = window.downgrade();
    for property in ["width", "height", "state"] {
        let watch = Rc::clone(&watch);
        let weak = weak.clone();
        surface.connect_notify_local(Some(property), move |_, _| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            watch.notice(&window);
            watch.schedule(&window);
        });
    }
}

/// What `remember` keeps between notifications.
struct Watch {
    path: PathBuf,
    last: Cell<Saved>,
    pending: RefCell<Option<glib::SourceId>>,
    /// The size at the last look, so a look prompted by a focus change — which
    /// notifies `state` exactly as a resize does — can tell nothing moved.
    size: Cell<(i32, i32)>,
    /// Sticky for the run, once the compositor has called the card maximized.
    states_mean_nothing: Cell<bool>,
    /// Whether the window was floating at the last look: not maximized,
    /// tiled or fullscreen. See [`by_hand`].
    floating: Cell<bool>,
}

impl Watch {
    fn notice(&self, window: &ApplicationWindow) {
        let state = state_of(window);
        if state.contains(gdk::ToplevelState::MAXIMIZED)
            && !window.is_resizable()
            && !self.states_mean_nothing.replace(true)
        {
            tracing::info!(
                "the compositor calls a fixed-size window maximized, so its \
                 states mean nothing; the window size is left to it"
            );
        }
    }

    fn schedule(self: &Rc<Self>, window: &ApplicationWindow) {
        if let Some(id) = self.pending.borrow_mut().take() {
            id.remove();
        }
        let me = Rc::clone(self);
        let weak = window.downgrade();
        let id = glib::timeout_add_local_once(Duration::from_millis(400), move || {
            me.pending.borrow_mut().take();
            if let Some(window) = weak.upgrade() {
                me.settle(&window);
            }
        });
        *self.pending.borrow_mut() = Some(id);
    }

    /// Read the window and write it down if it is a choice worth keeping.
    fn settle(&self, window: &ApplicationWindow) {
        let state = state_of(window);
        let now = (window.width(), window.height());
        let moved = self.size.replace(now) != now;
        let ours = QUIET_UNTIL
            .with(Cell::get)
            .is_some_and(|t| Instant::now() < t);
        let maximized = window.is_maximized();
        let fullscreen = window.is_fullscreen();
        let tiled = state.intersects(
            gdk::ToplevelState::TILED
                | gdk::ToplevelState::LEFT_TILED
                | gdk::ToplevelState::RIGHT_TILED
                | gdk::ToplevelState::TOP_TILED
                | gdk::ToplevelState::BOTTOM_TILED,
        );
        let was_floating = self.floating.replace(!(maximized || fullscreen || tiled));
        let seen = Seen {
            width: now.0,
            height: now.1,
            maximized,
            fullscreen,
            tiled,
            size_moved: by_hand(moved, ours, was_floating),
            states_mean_nothing: self.states_mean_nothing.get(),
            workspace: window.is_resizable(),
        };
        // Every look, kept or not: a tile or a focus change rightly writes
        // nothing, and without this a test cannot tell "seen and refused"
        // from "never seen" (`scripts/uitest/geometry-honest.sh`).
        tracing::debug!(?seen, "the window settled");
        let Some(after) = record(self.last.get(), seen) else {
            return;
        };
        tracing::info!(?seen, ?after, "remembering the window size");
        if let Err(e) = after.save(&self.path) {
            tracing::warn!(path = %self.path.display(), error = %e, "could not save the window size");
            return;
        }
        self.last.set(after);
    }
}

/// Whether a size change was somebody's choice: it moved, Owlery did not move
/// it, and **the window was already floating before it moved**.
///
/// The last clause is the compositor's restore. Leaving maximized, a tile or
/// fullscreen hands the window back a floating size the compositor picked,
/// and it need not be one anybody chose. Found on GNOME (mutter 51,
/// `scripts/uitest/geometry-honest.sh`): a window restored at a size clamped
/// to the monitor, tiled and untiled, came back at the clamp and wrote it
/// over the larger size — the one thing the clamp promises not to do. And a
/// window restored maximized with no floating size underneath that fits was
/// un-maximized by mutter to a size of its own, 1431×872 on a 1600×1000
/// monitor, which was then remembered as the user's.
#[must_use]
pub fn by_hand(moved: bool, ours: bool, was_floating: bool) -> bool {
    moved && !ours && was_floating
}

fn state_of(window: &ApplicationWindow) -> gdk::ToplevelState {
    window
        .surface()
        .and_then(|s| s.downcast::<gdk::Toplevel>().ok())
        .map_or_else(gdk::ToplevelState::empty, |t| t.state())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A floating window whose size has just moved, not by Owlery's doing.
    fn dragged(width: i32, height: i32) -> Seen {
        Seen {
            width,
            height,
            maximized: false,
            fullscreen: false,
            tiled: false,
            size_moved: true,
            states_mean_nothing: false,
            workspace: true,
        }
    }

    const CHOSEN: Saved = Saved {
        width: 1300,
        height: 800,
        maximized: false,
    };

    #[test]
    fn a_floating_size_the_user_moved_to_is_remembered() {
        let after = record(Saved::default(), dragged(1300, 800)).unwrap();
        assert_eq!(after, CHOSEN);
        // The same size again is nothing to write.
        assert_eq!(record(after, dragged(1300, 800)), None);
    }

    #[test]
    fn a_size_nobody_dragged_is_not() {
        // The focus moved, or the restore landed (perhaps clamped to a smaller
        // monitor), or the browser grew the card: the window has a size, and
        // nobody chose it.
        let looked_at = Seen {
            size_moved: false,
            ..dragged(1920, 1016)
        };
        assert_eq!(record(CHOSEN, looked_at), None);
        assert_eq!(record(Saved::default(), looked_at), None);
    }

    #[test]
    fn the_card_is_never_remembered() {
        let card = Seen {
            workspace: false,
            ..dragged(660, 480)
        };
        assert_eq!(record(Saved::default(), card), None);
    }

    #[test]
    fn maximized_keeps_the_floating_size_under_it() {
        let seen = Seen {
            maximized: true,
            size_moved: false,
            ..dragged(2048, 1152)
        };
        assert_eq!(
            record(CHOSEN, seen),
            Some(Saved {
                maximized: true,
                ..CHOSEN
            }),
            "the screen's size is not the size the user chose"
        );
        // And un-maximizing says so, without inventing a size.
        let back = Seen {
            size_moved: false,
            ..dragged(1300, 800)
        };
        let maximized = Saved {
            maximized: true,
            ..CHOSEN
        };
        assert_eq!(record(maximized, back), Some(CHOSEN));
    }

    #[test]
    fn a_tile_is_not_a_size_anybody_chose() {
        let maximized = Saved {
            maximized: true,
            ..CHOSEN
        };
        let tiled = Seen {
            tiled: true,
            ..dragged(1024, 1152)
        };
        assert_eq!(record(maximized, tiled), Some(CHOSEN));
        assert_eq!(record(CHOSEN, tiled), None, "not even a dragged tile");
    }

    #[test]
    fn only_a_size_moved_while_floating_is_by_hand() {
        assert!(by_hand(true, false, true), "a drag of a floating window");
        assert!(
            !by_hand(false, false, true),
            "a focus change: nothing moved"
        );
        assert!(!by_hand(true, true, true), "Owlery's own grow");
        // Leaving maximized, a tile or fullscreen: the compositor hands back a
        // floating size it picked — the clamp, or its own guess.
        assert!(!by_hand(true, false, false));
    }

    /// The sequence mutter produced, end to end through `record`: restored at
    /// the clamp, tiled, untiled. The remembered larger size survives.
    #[test]
    fn leaving_a_tile_does_not_write_the_clamp_back() {
        let big = Saved {
            width: 2900,
            height: 1600,
            maximized: false,
        };
        let tile = Seen {
            tiled: true,
            size_moved: by_hand(true, false, true),
            ..dragged(800, 1000)
        };
        assert_eq!(record(big, tile), None);
        let untiled = Seen {
            size_moved: by_hand(true, false, false),
            ..dragged(1536, 936)
        };
        assert_eq!(record(big, untiled), None);
    }

    #[test]
    fn leaving_maximized_keeps_the_size_under_it() {
        let saved = Saved {
            width: 2900,
            height: 1600,
            maximized: true,
        };
        let back = Seen {
            size_moved: by_hand(true, false, false),
            ..dragged(1431, 872)
        };
        assert_eq!(
            record(saved, back),
            Some(Saved {
                maximized: false,
                ..saved
            })
        );
    }

    #[test]
    fn fullscreen_changes_nothing() {
        let seen = Seen {
            fullscreen: true,
            ..dragged(2048, 1152)
        };
        assert_eq!(record(Saved::default(), seen), None);
    }

    /// Hyprland: maximized and tiled from map to close, whatever the window
    /// is really doing. Nothing it says can be believed, so nothing is kept —
    /// not "maximized", and not a size that may be a tile's.
    #[test]
    fn a_compositor_whose_states_mean_nothing_gets_nothing_recorded() {
        let noise = Seen {
            maximized: true,
            tiled: true,
            states_mean_nothing: true,
            ..dragged(1234, 777)
        };
        assert_eq!(record(Saved::default(), noise), None);
        assert_eq!(
            record(CHOSEN, noise),
            None,
            "and a size from elsewhere survives"
        );
    }

    #[test]
    fn nothing_remembered_opens_at_the_first_size() {
        let plan = restore(Saved::default(), Some((2048, 1152)));
        assert_eq!((plan.width, plan.height, plan.maximize), (1000, 620, false));
        // Monitor not known yet: the same, unclamped.
        assert_eq!(restore(Saved::default(), None).width, 1000);
        // And a monitor smaller than that first size still gets a window on it.
        let small = restore(Saved::default(), Some((960, 540)));
        assert_eq!((small.width, small.height), (960 - MARGIN, 540 - MARGIN));
    }

    #[test]
    fn a_centered_card_can_grow_without_losing_the_queue_or_right_pane() {
        for monitor in [(1024, 600), (1280, 720), (1366, 768), (1440, 900)] {
            for saved in [Saved::default(), CHOSEN] {
                let (w, h) = initial_request(saved, monitor);
                let browser = restore(saved, Some(monitor));
                assert!((monitor.0 - w) / 2 + browser.width <= monitor.0 - MARGIN / 2);
                assert!((monitor.1 - h) / 2 + browser.height <= monitor.1 - MARGIN / 2);
                assert!(w <= browser.width && h <= browser.height);
            }
        }
        // Where the browser fits even from screen center, keep the card compact.
        assert_eq!(initial_request(Saved::default(), (2560, 1440)), (0, 0));
        assert_eq!(initial_request(CHOSEN, (0, 0)), (0, 0));
    }

    #[test]
    fn a_size_from_a_bigger_screen_is_clamped_to_this_one() {
        let saved = Saved {
            width: 2900,
            height: 1600,
            maximized: false,
        };
        let plan = restore(saved, Some((2048, 1152)));
        assert_eq!(
            (plan.width, plan.height),
            (2048 - MARGIN, 1152 - MARGIN),
            "room left for the bars, so the bottom edge stays on screen"
        );
        // And unclamped where it fits.
        let plan = restore(saved, Some((3072, 1728)));
        assert_eq!((plan.width, plan.height), (2900, 1600));
    }

    #[test]
    fn a_small_size_the_user_chose_is_honored() {
        let saved = Saved {
            width: 820,
            height: 520,
            maximized: false,
        };
        let plan = restore(saved, Some((2048, 1152)));
        assert_eq!((plan.width, plan.height), (820, 520));
    }

    #[test]
    fn maximized_is_restored_as_maximized() {
        let saved = Saved {
            maximized: true,
            ..CHOSEN
        };
        assert!(restore(saved, Some((2048, 1152))).maximize);
    }

    #[test]
    fn the_file_round_trips_and_a_broken_one_is_nothing() {
        let dir = std::env::temp_dir().join(format!("owlery-winsize-{}", std::process::id()));
        let path = dir.join("window.json");
        assert_eq!(Saved::load(&path), Saved::default());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, b"{ not json").unwrap();
        assert_eq!(Saved::load(&path), Saved::default());
        CHOSEN.save(&path).unwrap();
        assert_eq!(Saved::load(&path), CHOSEN);
        assert!(
            !path.with_extension("json.tmp").exists(),
            "no temp file left"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
