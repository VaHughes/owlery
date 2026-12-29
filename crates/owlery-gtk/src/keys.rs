// SPDX-License-Identifier: GPL-3.0-or-later

//! Reading an input event the same way everywhere.
//!
//! Three key handlers in the window each classified modifiers by hand, and they
//! had already drifted: the panes' Ctrl+H excluded Alt and the history list's
//! did not, so Ctrl+Alt+H did two different things depending on where the
//! cursor was. That is the failure mode of a rule written out three times.
//!
//! Small on purpose. This is not an abstraction over GTK's event controllers —
//! each list still says what *it* does with a key. It only makes "which
//! modifiers are held" one answer instead of three.

use gtk4::gdk::ModifierType;

/// Require Enter or a double click to act on a row, never a single click.
///
/// Every `row-activated` handler in this application does something the user
/// has to mean: transfer a file, cancel a job, undo an operation, open a
/// connection. `GtkListBox` fires all of them on the click that was only meant
/// to select, so with the default, clicking a file to see what it is uploads it
/// and clicking a history line to read it puts the old file back.
///
/// Written once for the same reason the modifier rules are: the connect sheet
/// already carried a comment promising "double-click or Enter" while doing
/// neither, which is what a rule spelled out per call site looks like after a
/// while.
pub fn deliberate_activation(list: &gtk4::ListBox) {
    list.set_activate_on_single_click(false);
}

/// The modifiers a shortcut in this application cares about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Mods {
    #[must_use]
    pub fn of(state: ModifierType) -> Mods {
        Mods {
            ctrl: state.contains(ModifierType::CONTROL_MASK),
            alt: state.contains(ModifierType::ALT_MASK),
            shift: state.contains(ModifierType::SHIFT_MASK),
        }
    }

    /// No modifier that changes what a key means. Shift is not one of those —
    /// Shift+Tab is still "Tab, backwards" — so it is asked for separately.
    #[must_use]
    pub const fn plain(self) -> bool {
        !self.ctrl && !self.alt
    }

    /// Exactly Ctrl. Alt is excluded because Ctrl+Alt combinations belong to the
    /// desktop, and swallowing one is how an application steals a workspace
    /// switch.
    #[must_use]
    pub const fn ctrl_only(self) -> bool {
        self.ctrl && !self.alt
    }

    /// Plain, with no Shift either.
    #[must_use]
    pub const fn bare(self) -> bool {
        self.plain() && !self.shift
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_ignores_shift_but_not_ctrl_or_alt() {
        // Shift+Tab is still Tab, so `plain` must not reject it.
        assert!(Mods::of(ModifierType::SHIFT_MASK).plain());
        assert!(Mods::of(ModifierType::empty()).plain());
        assert!(!Mods::of(ModifierType::CONTROL_MASK).plain());
        assert!(!Mods::of(ModifierType::ALT_MASK).plain());
    }

    #[test]
    fn ctrl_only_excludes_alt() {
        // The drift this type exists to prevent: one handler checked Alt and
        // another did not, so Ctrl+Alt+H meant different things in different
        // halves of the same window — and Ctrl+Alt combinations belong to the
        // desktop.
        assert!(Mods::of(ModifierType::CONTROL_MASK).ctrl_only());
        assert!(!Mods::of(ModifierType::CONTROL_MASK | ModifierType::ALT_MASK).ctrl_only());
        assert!(!Mods::of(ModifierType::empty()).ctrl_only());
    }

    #[test]
    fn bare_is_no_modifier_at_all() {
        assert!(Mods::of(ModifierType::empty()).bare());
        assert!(!Mods::of(ModifierType::SHIFT_MASK).bare());
        assert!(!Mods::of(ModifierType::CONTROL_MASK).bare());
    }
}
