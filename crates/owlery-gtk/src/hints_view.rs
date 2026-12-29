// SPDX-License-Identifier: GPL-3.0-or-later

//! The strip of key hints along the bottom of the window: which keys it names,
//! in which order, and what it calls them.
//!
//! No widgets (invariant #3). `browser` draws what this returns.
//!
//! **Why there is one at all.** User research asks for it by name —
//! "keyboard-first with visible affordances… hint bar like TC/MC" — and the
//! shape of the thing is the product: "two panes, local on the left, server on
//! the right, F5 to copy", with the keys beside the two panes as a pair. A keyboard-first window that never says what the
//! keys are has the property and not the affordance, and the design has had
//! this bar from the start.
//!
//! **Why it is not the design's seven labels.** The design drew `F5 Copy`,
//! `F6 Move`, `F2 Rename`, `Tab Switch pane`, `/ Find`, `Ctrl K Commands` and
//! `Ctrl Z Undo`. Three of those name things this window does not have: there
//! is no command palette, there is no undo *shortcut* — a delete is put back
//! with Ctrl+H and nothing else is undoable — and `/` is not a find, because
//! typing in a pane already filters it, which is the decision that spent every
//! printable key (`keymap::Reserved`). A hint bar is a promise about the
//! keyboard, so a bar copied from the drawing would have been three lies in
//! seven slots.
//!
//! Two things follow from that, and they are the whole of this module:
//!
//! * **The keys come from the keymap, never from a table here.** Shortcuts are
//!   rebindable, so a hint bar with its own idea of what F5 does is wrong for
//!   every user who has moved anything and cannot be told it is wrong. An
//!   action the user has *unbound* is dropped rather than shown blank.
//! * **The hints follow the keyboard.** `Delete` means three different things
//!   in this window — remove the selected files, forget the selected bookmark,
//!   cancel the selected job — and it is only not a conflict because a press
//!   reaches exactly one list (`keymap::Scope`). A fixed bar would therefore be
//!   telling the user that Delete deletes files while their keyboard is in the
//!   queue, which is the one place that sentence is false.

use crate::keymap::{Action, Keymap, Scope};

/// One key and what it does, ready to draw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hint {
    /// The key as a person reads it — `F5`, `Ctrl+Shift+N` — from the keymap,
    /// so it is the key this user actually has.
    pub key: String,
    /// Two or three words. Not [`Action::title`], which is a sentence for a
    /// settings row with a column to itself: "Copy to the other pane" is the
    /// right explanation and the wrong label for a strip that has to fit seven
    /// of them across a window.
    pub label: &'static str,
}

/// How many hints the bar shows.
///
/// Seven, which is what the design drew and what fits the card's width at the
/// sizes in `style.css` without the bar deciding to wrap — a bottom strip that
/// grows a second line moves everything above it, which is the bug the queue
/// head's speed reading already taught us (`scripts/uitest/README.md`).
pub const MOST: usize = 7;

/// What a pane offers, most-used first.
///
/// The order is the answer to "which seven", so it is the order of the
/// research rather than of the enum: copy and move are what a transfer client
/// is, and `GoUp` and `GoToFolder` are above `NewFolder` because navigating is
/// what people do between transfers.
const PANE: [(Action, &str); 11] = [
    (Action::CopyToOtherPane, "Copy"),
    (Action::MoveToOtherPane, "Move"),
    (Action::Rename, "Rename"),
    (Action::DeleteSelection, "Delete"),
    (Action::GoUp, "Up"),
    (Action::GoToFolder, "Go to"),
    (Action::FocusNext, "Switch pane"),
    (Action::NewFolder, "New folder"),
    (Action::EditInPlace, "Edit"),
    (Action::BookmarkHere, "Save here"),
    (Action::SyncFolders, "Sync"),
];

/// The sidebar has exactly one action of its own.
///
/// `BookmarkHere` is not in this list and belongs in [`PANE`], where the
/// keymap puts it: saving a bookmark is a statement about where the *panes*
/// are, so the key fires in a pane and not here. Drawing it over the sidebar
/// would name a key that does nothing while the keyboard is on the row it
/// appears to be about — which is the same failure as telling the queue that
/// Delete deletes files, in the direction that is harder to notice.
const BOOKMARKS: [(Action, &str); 6] = [
    (Action::ForgetBookmark, "Forget"),
    // Window-scoped, so it is honest here in the way `BookmarkHere` would not
    // be: the key fires while the keyboard is on these rows, and this is the
    // one place in the window where somebody is looking straight at the thing
    // it folds.
    (Action::ToggleBookmarks, "Hide"),
    (Action::FocusNext, "Switch pane"),
    (Action::NewTab, "New tab"),
    (Action::ConnectElsewhere, "Connect elsewhere"),
    (Action::OpenSettings, "Settings"),
];

const PANEL: [(Action, &str); 4] = [
    (Action::TogglePanel, "Queue or history"),
    (Action::FocusNext, "Switch pane"),
    (Action::NewTab, "New tab"),
    (Action::OpenSettings, "Settings"),
];

/// What the bar says when the keyboard is on something that is not one of the
/// four lists — a toolbar button, the status area after a dialog closed.
///
/// Only window-wide actions, because those are the only ones that would fire:
/// offering `Copy` here would name a key that does nothing until the user gets
/// back to a pane.
const ELSEWHERE: [(Action, &str); 6] = [
    (Action::FocusNext, "Switch pane"),
    (Action::NewTab, "New tab"),
    (Action::CloseTab, "Close tab"),
    (Action::NextTab, "Next tab"),
    (Action::ConnectElsewhere, "Connect elsewhere"),
    (Action::OpenSettings, "Settings"),
];

/// Which hints belong under a keyboard sitting in `scope`.
///
/// `None` is "somewhere else in the window", which is a real state and not an
/// error — focus lands on buttons.
#[must_use]
pub fn hints(map: &Keymap, scope: Option<Scope>) -> Vec<Hint> {
    let table: &[(Action, &'static str)] = match scope {
        Some(Scope::Pane) => &PANE,
        Some(Scope::Bookmarks) => &BOOKMARKS,
        Some(Scope::Panel) => &PANEL,
        Some(Scope::Window) | None => &ELSEWHERE,
    };
    bound(map, table).take(MOST).collect()
}

fn bound<'a>(
    map: &'a Keymap,
    table: &'a [(Action, &'static str)],
) -> impl Iterator<Item = Hint> + 'a {
    table
        .iter()
        // An unbound action is left out rather than drawn with an empty key.
        // Three actions ship with no binding at all, and a user may take one
        // away from any of the rest; either way a hint with no key is a slot
        // spent saying nothing.
        .filter_map(|(action, label)| {
            Some(Hint {
                key: map.binding(*action)?.label(),
                label,
            })
        })
}

fn enter(label: &'static str) -> Hint {
    // Row activation is reserved in the keymap, including keypad Enter.
    Hint {
        key: "Enter".into(),
        label,
    }
}

#[must_use]
pub fn confirm_cancellation() -> Vec<Hint> {
    vec![
        enter("Confirm cancellation"),
        Hint {
            key: "Esc".into(),
            label: "Keep transfers",
        },
    ]
}

/// No operation, a read-only operation or one with a kept version.
#[must_use]
pub fn history(map: &Keymap, selected: Option<bool>) -> Vec<Hint> {
    let mut hints = Vec::new();
    if let Some(undoable) = selected {
        if undoable {
            hints.push(enter("Undo"));
        }
        hints.extend(bound(map, &[(Action::FileVersions, "Versions")]));
    }
    hints.extend(bound(map, &PANEL));
    hints
}

/// Name only actions that the selected job can accept.
#[must_use]
pub fn queue(
    map: &Keymap,
    selected: Option<&crate::queue_view::State>,
    can_cancel_all: bool,
) -> Vec<Hint> {
    use crate::queue_view::{primary_action, JobAction, State};
    let mut hints = Vec::new();
    if let Some(state) = selected {
        match primary_action(state) {
            Some(JobAction::Pause) => hints.push(enter("Pause")),
            Some(JobAction::Resume) => hints.push(enter("Resume")),
            Some(JobAction::Retry) => hints.push(enter("Retry")),
            Some(JobAction::Cancel) | None => {}
        }
        if state.can_remove() {
            let label = if *state == State::Review {
                "Remove"
            } else {
                "Cancel"
            };
            hints.extend(bound(map, &[(Action::CancelJob, label)]));
        }
    }
    if can_cancel_all {
        hints.extend(bound(map, &[(Action::CancelAll, "Cancel all")]));
    }
    hints.extend(bound(map, &PANEL));
    hints
}

#[cfg(test)]
mod tests {
    use super::*;
    use owlery_settings::Shortcuts;

    fn keys(hints: &[Hint]) -> Vec<(&str, &str)> {
        hints
            .iter()
            .map(|h| (h.key.as_str(), h.label))
            .collect::<Vec<_>>()
    }

    #[test]
    fn a_pane_is_told_what_a_pane_does() {
        let got = hints(&Keymap::defaults(), Some(Scope::Pane));
        assert_eq!(
            keys(&got),
            vec![
                ("F5", "Copy"),
                ("F6", "Move"),
                ("F2", "Rename"),
                ("Delete", "Delete"),
                ("Backspace", "Up"),
                ("Ctrl+G", "Go to"),
                ("Tab", "Switch pane"),
            ]
        );
    }

    #[test]
    fn the_queue_is_not_told_that_delete_deletes_files() {
        // The whole reason the bar follows the keyboard. Delete cancels a job
        // here, and a bar that still said "Delete — Delete" would be naming
        // the one key in this window whose meaning moved.
        let got = queue(
            &Keymap::defaults(),
            Some(&crate::queue_view::State::Running),
            true,
        );
        let labels: Vec<&str> = got.iter().map(|h| h.label).collect();
        assert!(labels.contains(&"Cancel"), "{labels:?}");
        assert!(!labels.contains(&"Delete"), "{labels:?}");
        assert!(keys(&got).contains(&("Delete", "Cancel")));
        assert!(keys(&got).contains(&("Enter", "Pause")));
    }

    #[test]
    fn history_offers_only_the_actions_available_on_that_row() {
        let mut overrides = Shortcuts::new();
        overrides.set(Action::FileVersions.id(), "x");
        let (map, _) = Keymap::from_overrides(&overrides);
        for selected in [None, Some(false), Some(true)] {
            let hints = history(&map, selected);
            let keys = keys(&hints);
            assert!(!keys.iter().any(|(key, _)| *key == "Delete"));
            assert_eq!(keys.contains(&("Enter", "Undo")), selected == Some(true));
            assert_eq!(keys.contains(&("X", "Versions")), selected.is_some());
            assert!(keys.len() <= MOST);
        }
    }

    #[test]
    fn a_job_under_review_cannot_be_retried_or_cancelled_in_flight() {
        use crate::queue_view::State;
        let mut overrides = Shortcuts::new();
        overrides.set(Action::CancelJob.id(), "ctrl+u");
        let (map, _) = Keymap::from_overrides(&overrides);
        let review = queue(&map, Some(&State::Review), false);
        assert!(keys(&review).contains(&("Ctrl+U", "Remove")));
        assert!(!keys(&review).iter().any(|(key, _)| *key == "Enter"));
        for selected in [None, Some(&State::Finishing), Some(&State::Done)] {
            let row = queue(&map, selected, false);
            assert!(!keys(&row)
                .iter()
                .any(|(key, _)| matches!(*key, "Ctrl+U" | "Enter" | "Delete")));
        }
    }

    #[test]
    fn the_sidebar_names_the_key_that_folds_it_away() {
        // The fold is otherwise undiscoverable from the keyboard: the arrow is
        // a mouse target, and a keyboard-first window whose only way to reach
        // a feature is the pointer has the feature without the affordance —
        // the same hole `StopEditing` was found to have.
        let got = hints(&Keymap::defaults(), Some(Scope::Bookmarks));
        let named: Vec<(&str, &str)> = got.iter().map(|h| (h.key.as_str(), h.label)).collect();
        assert!(named.contains(&("Ctrl+B", "Hide")), "{named:?}");
    }

    #[test]
    fn the_sidebar_and_the_panel_do_not_read_alike() {
        let map = Keymap::defaults();
        assert_ne!(
            hints(&map, Some(Scope::Bookmarks)),
            hints(&map, Some(Scope::Panel))
        );
    }

    #[test]
    fn focus_on_a_button_offers_only_what_would_fire_there() {
        // Every hint here is window-wide. Naming a pane key while the keyboard
        // is on a toolbar button would be a promise the press does not keep.
        let got = hints(&Keymap::defaults(), None);
        for hint in &got {
            let action = ELSEWHERE
                .iter()
                .find(|(_, label)| *label == hint.label)
                .expect("from the table");
            assert_eq!(action.0.scope(), Scope::Window, "{}", hint.label);
        }
        assert_eq!(got, hints(&Keymap::defaults(), Some(Scope::Window)));
    }

    #[test]
    fn the_keys_are_the_users_own() {
        // The point of reading the keymap rather than writing F5 in a table:
        // somebody who has moved copy onto F8 must see F8.
        let mut overrides = Shortcuts::new();
        overrides.set(Action::CopyToOtherPane.id(), "f8");
        let (map, report) = Keymap::from_overrides(&overrides);
        assert!(report.problems().is_empty(), "{:?}", report.problems());
        let got = hints(&map, Some(Scope::Pane));
        assert_eq!(got.first().map(|h| h.key.as_str()), Some("F8"));
    }

    #[test]
    fn an_unbound_action_gives_up_its_slot_rather_than_showing_a_blank_key() {
        let mut overrides = Shortcuts::new();
        // An empty string is how the settings file says "take this key away",
        // and it is a thing a user says on purpose — `keymap` reports it
        // rather than treating it as a typo.
        overrides.set(Action::CopyToOtherPane.id(), "");
        let (map, _) = Keymap::from_overrides(&overrides);
        let got = hints(&map, Some(Scope::Pane));
        assert!(
            !got.iter().any(|h| h.label == "Copy"),
            "an unbound action must not be drawn: {got:?}"
        );
        assert!(got.iter().all(|h| !h.key.is_empty()));
        // The slot is taken by the next hint along rather than left empty, so
        // the bar is still as full as it can be.
        assert_eq!(got.len(), MOST);
        assert!(got.iter().any(|h| h.label == "New folder"), "{got:?}");
    }

    #[test]
    fn no_table_names_an_action_that_could_not_fire_where_it_is_drawn() {
        // A table that lies is the failure mode this module exists to avoid,
        // and it is a typo away at any time: `applies_in` is the same question
        // the key handlers ask.
        for (scope, table) in [
            (Scope::Pane, &PANE[..]),
            (Scope::Bookmarks, &BOOKMARKS[..]),
            (Scope::Panel, &PANEL[..]),
            (Scope::Window, &ELSEWHERE[..]),
        ] {
            for (action, label) in table {
                assert!(
                    action.applies_in(scope),
                    "{label} ({scope:?}) would never fire"
                );
            }
        }
    }

    #[test]
    fn no_bar_is_wider_than_the_bar() {
        let map = Keymap::defaults();
        for scope in [
            Some(Scope::Pane),
            Some(Scope::Bookmarks),
            Some(Scope::Panel),
            None,
        ] {
            assert!(hints(&map, scope).len() <= MOST, "{scope:?}");
        }
    }
}
