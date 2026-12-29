// SPDX-License-Identifier: GPL-3.0-or-later

//! Which key does what — and who is allowed to say so.
//!
//! The window's shortcuts were written where they are pressed: four key
//! handlers in `browser`, each matching a `gdk::Key` against a literal and then
//! doing the thing. That is fine for a fixed set and impossible for a
//! configurable one, because nothing there can answer the two questions a user
//! who moves a shortcut immediately creates — *is anything else already on that
//! key*, and *what did I just take it away from*. Both are decisions, so by
//! invariant #3 they live here, in a module `cargo test` runs with no display,
//! and the handlers become a lookup.
//!
//! Three things this module is deliberately strict about.
//!
//! **The action set is closed.** [`Action`] is an enum, not a string key. A
//! settings file naming an action this build does not have is a *reported*
//! problem, not a binding that silently never fires — which is the failure a
//! string-keyed keymap has and cannot detect, since it cannot tell a typo from
//! a feature it has not shipped yet.
//!
//! **Nothing is resolved by guessing.** Two actions on one key have no
//! principled winner, so the rules below never pick one: either the user said
//! which (and the loser is named in the [`Report`]) or the entry is refused and
//! the defaults stand. A keymap that answers a keypress with two actions is a
//! keymap that will one day pick the destructive one.
//!
//! **Most keys are not available, and that is a feature of the panes.** Typing
//! in a pane jumps to a name, so every printable key is already spoken for.
//! See [`Reserved`].

use std::collections::BTreeMap;

use gtk4::gdk::{Key, ModifierType};
use owlery_settings::Shortcuts;

use crate::keys::Mods;

// ---- where the keyboard is ------------------------------------------------

/// Which part of the window a shortcut belongs to.
///
/// Not decoration: `Delete` means three different things in this window
/// already — remove the selected files, forget the selected bookmark, cancel
/// the selected job — and it is only not a conflict because a key press reaches
/// exactly one of those lists. A flat keymap would have to call today's
/// defaults a clash and pick a winner, which is both wrong and how the pane's
/// Delete would end up cancelling a transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    /// Anywhere in the browser window, whichever list has the keyboard.
    Window,
    /// A file pane, local or remote — the two are peers, so never one of them.
    Pane,
    /// The bookmark sidebar.
    Bookmarks,
    /// The panel under the panes: the queue, and the history it swaps with.
    Panel,
}

impl Scope {
    /// Could a key press ever reach both of these?
    ///
    /// Symmetric, and used only to decide whether two bindings clash.
    /// [`Action::applies_in`] is the other question — "does this action fire
    /// here" — and it is deliberately *not* symmetric.
    #[must_use]
    pub const fn overlaps(self, other: Scope) -> bool {
        matches!(
            (self, other),
            (Scope::Window, _)
                | (_, Scope::Window)
                | (Scope::Pane, Scope::Pane)
                | (Scope::Bookmarks, Scope::Bookmarks)
                | (Scope::Panel, Scope::Panel)
        )
    }
}

// ---- what can be bound ----------------------------------------------------

/// Everything in this window that a key can be asked to do.
///
/// Closed on purpose. The whole point of naming actions rather than keys is
/// that "this file binds something I have never heard of" is answerable, and it
/// stops being answerable the moment an unknown id can be stored and matched
/// later.
///
/// The list is what `browser` actually does today, plus the three things it
/// does from a button and nothing else — cancel everything, synchronised
/// browsing, comparison marks. Those three arrive here with **no default
/// binding**: they have never had a shortcut, and inventing one (for a
/// destructive one especially) is a decision for the commit that wires the
/// button, not for the module that describes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Action {
    /// Move the keyboard on round the cycle: bookmarks, local, remote, queue.
    FocusNext,
    /// The same cycle, backwards.
    FocusPrevious,
    /// Drop what has been typed into a list's filter.
    ClearFilter,
    /// Up one directory, in the pane that has the keyboard.
    GoUp,
    /// Copy the selection to the other pane's current directory.
    CopyToOtherPane,
    /// The same, and remove the original once the far end commits.
    MoveToOtherPane,
    /// Delete the selected files, after asking.
    DeleteSelection,
    Rename,
    NewFolder,
    /// Type a path to jump to.
    GoToFolder,
    /// List this pane's folder again, for changes made somewhere else.
    Refresh,
    /// Add up what is inside the selected folders.
    MeasureSize,
    /// Open the selected remote file in an editor, and send every save back.
    EditInPlace,
    /// Make the other pane's folder look like this one's, after showing what
    /// that would mean.
    SyncFolders,
    /// Stop editing the file the edit bar names.
    StopEditing,
    /// Open the server version and keep the previous working copy.
    ReloadEditing,
    /// Manage saved scheduled and watched sync jobs.
    Automations,
    RemoteCopy,
    AgentBridge,
    AgentReview,
    FileVersions,
    /// Save where the window is as a bookmark.
    BookmarkHere,
    /// Forget the selected bookmark.
    ForgetBookmark,
    /// Fold the bookmark sidebar away to its heading, or unfold it.
    ToggleBookmarks,
    /// Cancel the selected job.
    CancelJob,
    /// Cancel every job in the queue.
    CancelAll,
    /// Swap the panel between the queue and the history.
    TogglePanel,
    OpenSettings,
    /// Close the session and go back to the connect sheet.
    ConnectElsewhere,
    /// Make the two panes move together.
    ToggleSyncBrowsing,
    /// Mark rows that differ between the panes.
    ToggleComparison,
    /// Open the connect sheet in a new tab, beside this one.
    NewTab,
    /// Close this tab. The last one goes back to the connect sheet instead.
    CloseTab,
    /// The next tab along, wrapping.
    NextTab,
    /// The previous tab, wrapping.
    PreviousTab,
}

impl Action {
    /// Every action, in the order a settings screen should list them: what a
    /// pane does first, then the sidebar and the queue, then the window.
    pub const ALL: [Action; 35] = [
        Action::CopyToOtherPane,
        Action::MoveToOtherPane,
        Action::DeleteSelection,
        Action::Rename,
        Action::NewFolder,
        Action::GoToFolder,
        Action::Refresh,
        Action::MeasureSize,
        Action::EditInPlace,
        Action::StopEditing,
        Action::ReloadEditing,
        Action::Automations,
        Action::RemoteCopy,
        Action::AgentBridge,
        Action::AgentReview,
        Action::FileVersions,
        Action::SyncFolders,
        Action::GoUp,
        Action::BookmarkHere,
        Action::ForgetBookmark,
        Action::ToggleBookmarks,
        Action::CancelJob,
        Action::CancelAll,
        Action::TogglePanel,
        Action::ToggleSyncBrowsing,
        Action::ToggleComparison,
        Action::OpenSettings,
        Action::ConnectElsewhere,
        Action::NewTab,
        Action::CloseTab,
        Action::NextTab,
        Action::PreviousTab,
        Action::FocusNext,
        Action::FocusPrevious,
        Action::ClearFilter,
    ];

    /// The word written to the settings file.
    ///
    /// Kept apart from [`Action::title`] for the reason `bookmarks::Label` keeps
    /// them apart: retitling a row in the UI must not be a migration of every
    /// user's file.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Action::FocusNext => "focus-next",
            Action::FocusPrevious => "focus-previous",
            Action::ClearFilter => "clear-filter",
            Action::GoUp => "go-up",
            Action::CopyToOtherPane => "copy-to-other-pane",
            Action::MoveToOtherPane => "move-to-other-pane",
            Action::DeleteSelection => "delete",
            Action::Rename => "rename",
            Action::NewFolder => "new-folder",
            Action::GoToFolder => "go-to-folder",
            Action::Refresh => "refresh",
            Action::MeasureSize => "measure-size",
            Action::EditInPlace => "edit-in-place",
            Action::SyncFolders => "sync-folders",
            Action::StopEditing => "stop-editing",
            Action::ReloadEditing => "reload-editing",
            Action::Automations => "automations",
            Action::RemoteCopy => "remote-copy",
            Action::AgentBridge => "agent-bridge",
            Action::AgentReview => "agent-review",
            Action::FileVersions => "file-versions",
            Action::BookmarkHere => "bookmark-here",
            Action::ForgetBookmark => "forget-bookmark",
            Action::ToggleBookmarks => "toggle-bookmarks",
            Action::CancelJob => "cancel-job",
            Action::CancelAll => "cancel-all",
            Action::TogglePanel => "toggle-panel",
            Action::OpenSettings => "open-settings",
            Action::ConnectElsewhere => "connect-elsewhere",
            Action::ToggleSyncBrowsing => "toggle-sync-browsing",
            Action::ToggleComparison => "toggle-comparison",
            Action::NewTab => "new-tab",
            Action::CloseTab => "close-tab",
            Action::NextTab => "next-tab",
            Action::PreviousTab => "previous-tab",
        }
    }

    /// Read an id back. Unknown is `None`, and the caller reports it — see
    /// [`Problem::UnknownAction`] for why that is not the same as ignoring it.
    #[must_use]
    pub fn from_id(raw: &str) -> Option<Action> {
        let raw = raw.trim();
        Action::ALL.into_iter().find(|a| a.id() == raw)
    }

    /// The sentence a settings screen puts beside the key.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Action::FocusNext => "Next pane",
            Action::FocusPrevious => "Previous pane",
            Action::ClearFilter => "Clear what you have typed",
            Action::GoUp => "Up one folder",
            Action::CopyToOtherPane => "Copy to the other pane",
            Action::MoveToOtherPane => "Move to the other pane",
            Action::DeleteSelection => "Delete the selection",
            Action::Rename => "Rename",
            Action::NewFolder => "New folder",
            Action::GoToFolder => "Go to folder",
            Action::Refresh => "Reload this folder",
            Action::MeasureSize => "Measure the selected folders",
            Action::EditInPlace => "Edit the file here",
            Action::SyncFolders => "Sync this folder to the other pane",
            Action::StopEditing => "Stop editing",
            Action::ReloadEditing => "Open server version — keeps local edits",
            Action::Automations => "Scheduled and watched sync",
            Action::RemoteCopy => "Copy to another saved server",
            Action::AgentBridge => "Agent access and approvals",
            Action::AgentReview => "Review agent activity",
            Action::FileVersions => "Versions and diff for selected history entry",
            Action::BookmarkHere => "Save a bookmark here",
            Action::ForgetBookmark => "Forget the bookmark",
            Action::ToggleBookmarks => "Show or hide the bookmarks",
            Action::CancelJob => "Cancel the selected job",
            Action::CancelAll => "Cancel everything queued",
            Action::TogglePanel => "Show the queue or the history",
            Action::OpenSettings => "Settings",
            Action::ConnectElsewhere => "Connect elsewhere",
            Action::ToggleSyncBrowsing => "Browse both panes together",
            Action::ToggleComparison => "Mark what differs",
            Action::NewTab => "New tab",
            Action::CloseTab => "Close the tab",
            Action::NextTab => "Next tab",
            Action::PreviousTab => "Previous tab",
        }
    }

    /// Where a press has to be for this to mean anything.
    #[must_use]
    pub const fn scope(self) -> Scope {
        match self {
            Action::CopyToOtherPane
            | Action::MoveToOtherPane
            | Action::DeleteSelection
            | Action::Rename
            | Action::NewFolder
            | Action::GoToFolder
            | Action::Refresh
            | Action::MeasureSize
            | Action::EditInPlace
            | Action::SyncFolders
            | Action::GoUp
            | Action::BookmarkHere => Scope::Pane,
            Action::ForgetBookmark => Scope::Bookmarks,
            Action::CancelJob | Action::CancelAll | Action::FileVersions => Scope::Panel,
            // Everything else works wherever the keyboard is, including the
            // filter-clearing Escape: each list clears its own.
            Action::FocusNext
            | Action::FocusPrevious
            | Action::ClearFilter
            | Action::TogglePanel
            | Action::OpenSettings
            | Action::ConnectElsewhere
            | Action::ToggleSyncBrowsing
            | Action::ToggleComparison
            | Action::ToggleBookmarks
            | Action::Automations
            | Action::RemoteCopy
            | Action::AgentBridge
            | Action::AgentReview
            | Action::ReloadEditing
            | Action::StopEditing
            | Action::NewTab
            | Action::CloseTab
            | Action::NextTab
            | Action::PreviousTab => Scope::Window,
        }
    }

    /// Does a press in `scope` reach this action?
    ///
    /// Asymmetric where [`Scope::overlaps`] is symmetric, and the difference
    /// matters: a window-wide action fires in a pane, but a pane action must
    /// not fire from a lookup that was handed `Scope::Window`. Handlers pass
    /// the scope of the widget the press arrived at, never `Window`.
    #[must_use]
    pub const fn applies_in(self, scope: Scope) -> bool {
        matches!(
            (self.scope(), scope),
            (Scope::Window, _)
                | (Scope::Pane, Scope::Pane)
                | (Scope::Bookmarks, Scope::Bookmarks)
                | (Scope::Panel, Scope::Panel)
        )
    }

    /// Does this action lose or move something the user has?
    ///
    /// The flag the safety rules in [`Keymap::from_overrides`] key off. A move
    /// counts: invariant #9 has the daemon unlink the source once the copy
    /// commits, so F6 is a key that removes a file, whatever its name suggests.
    /// Cancelling is here for a different reason — it throws away work in
    /// flight, and "cancel all" throws away four hundred of them.
    #[must_use]
    pub const fn destructive(self) -> bool {
        matches!(
            self,
            Action::DeleteSelection
                | Action::MoveToOtherPane
                | Action::ForgetBookmark
                | Action::CancelJob
                | Action::CancelAll
        )
    }

    /// The binding nobody may change, for the actions the window is unusable
    /// without.
    ///
    /// Four of them, and every one is a key whose behaviour is entangled with
    /// something that is not a shortcut at all:
    ///
    /// * Tab and Shift+Tab are the focus cycle. Left to GTK there is no way to
    ///   reach the other pane at all — that is a measured fact about this
    ///   window, not a preference — so a keymap that could take Tab away is one
    ///   that can make the window unnavigable from the keyboard.
    /// * Escape clears what has been typed, and every dialog in this application closes
    ///   on it. Rebinding it would leave the key everyone tries doing nothing.
    /// * Backspace shortens the filter and, with nothing typed, goes up. It is
    ///   filter editing that happens to navigate, not a shortcut that happens
    ///   to be on Backspace.
    ///
    /// A user entry naming one of these is refused and reported, rather than
    /// quietly dropped: the file said something, so the screen has to answer it.
    #[must_use]
    pub fn fixed_binding(self) -> Option<Binding> {
        match self {
            Action::FocusNext => Some(Binding::bare(Key::Tab)),
            Action::FocusPrevious => Some(Binding::bare(Key::Tab).with_shift()),
            Action::ClearFilter => Some(Binding::bare(Key::Escape)),
            Action::GoUp => Some(Binding::bare(Key::BackSpace)),
            _ => None,
        }
    }

    /// The key this action is on out of the box.
    ///
    /// Exactly what `browser` binds today — adding a settings file must not
    /// change what an existing install does — plus `None` for the three actions
    /// that have only ever been buttons.
    #[must_use]
    pub fn default_binding(self) -> Option<Binding> {
        if let Some(fixed) = self.fixed_binding() {
            return Some(fixed);
        }
        match self {
            // The Norton Commander lineage, which is where a dual-pane user's
            // hands already are.
            Action::CopyToOtherPane => Some(Binding::bare(Key::F5)),
            Action::MoveToOtherPane => Some(Binding::bare(Key::F6)),
            Action::Rename => Some(Binding::bare(Key::F2)),
            Action::DeleteSelection | Action::ForgetBookmark | Action::CancelJob => {
                Some(Binding::bare(Key::Delete))
            }
            // Ctrl+N is "new window" everywhere else, and a folder is not a
            // window.
            Action::NewFolder => Some(Binding::ctrl(Key::n).with_shift()),
            Action::GoToFolder => Some(Binding::ctrl(Key::g)),
            // Ctrl+R is reload in every browser and file manager, and was
            // free: the only way to see a change made elsewhere used to be
            // leaving the folder and coming back (2026-12-09).
            Action::Refresh => Some(Binding::ctrl(Key::r)),
            // "I" for information, and free: Ctrl+I is italics in editors and
            // page info in browsers, neither of which a file pane has. Total
            // Commander and Krusader use Space for this, but Space here is the
            // list's own selection key and taking it would be the Tab problem
            // again (see `fixed_binding`).
            Action::MeasureSize => Some(Binding::ctrl(Key::i)),
            // "E" for edit, and the key every client that has this feature uses
            // — FileZilla, WinSCP and Cyberduck all put "open in editor" on
            // Ctrl+E. A pane has no other claim on it: Ctrl+E is end-of-line in
            // a text field, and the panes have no text fields.
            Action::EditInPlace => Some(Binding::ctrl(Key::e)),
            // The pair of the one above, which is the whole reason it has a
            // default at all: Ctrl+E starts an edit session and, until this,
            // the only way to end one was to click the bar's button. A
            // keyboard-first program with an action that can only be undone
            // with a mouse has a hole in it, and this one was found by driving
            // the real window rather than by reading the code.
            Action::StopEditing => Some(Binding::ctrl(Key::e).with_shift()),
            Action::ReloadEditing => Some(Binding::ctrl(Key::e).with_alt()),
            Action::Automations => Some(Binding::ctrl(Key::j).with_shift()),
            Action::RemoteCopy => Some(Binding::ctrl(Key::r).with_shift()),
            Action::AgentBridge => Some(Binding::ctrl(Key::a).with_shift()),
            Action::AgentReview => Some(Binding::ctrl(Key::h).with_alt()),
            Action::FileVersions => Some(Binding::bare(Key::v)),
            // Ctrl+Shift+S rather than Ctrl+S. Ctrl+S is "save" everywhere and
            // there is nothing here to save, so binding it to the one action in
            // this window that can delete forty files would be a reflex
            // pointing at the wrong thing.
            Action::SyncFolders => Some(Binding::ctrl(Key::s).with_shift()),
            Action::BookmarkHere => Some(Binding::ctrl(Key::d)),
            // "B" for bookmarks, and free: Ctrl+B is bold in an editor, and
            // this window has no text to embolden. It is also the key every
            // application with a foldable side list puts this on — a browser's
            // bookmarks bar, an IDE's project tree — so the reflex already
            // points the right way. Ctrl+D saves a bookmark and Ctrl+B shows
            // the list of them, which keeps the pair adjacent on the keyboard
            // as well as in meaning.
            Action::ToggleBookmarks => Some(Binding::ctrl(Key::b)),
            Action::TogglePanel => Some(Binding::ctrl(Key::h)),
            Action::OpenSettings => Some(Binding::ctrl(Key::comma)),
            Action::ConnectElsewhere => Some(Binding::ctrl(Key::o)),
            Action::CancelAll | Action::ToggleSyncBrowsing | Action::ToggleComparison => None,
            // The keys every tabbed application uses, and every tabbed
            // file-transfer client too: FileZilla and WinSCP both switch on
            // Ctrl+Tab. Ctrl+Tab is bindable where bare Tab is not, because
            // the focus cycle only claims the plain key — the pane handlers
            // let Ctrl+Tab through by design, and always did.
            Action::NewTab => Some(Binding::ctrl(Key::t)),
            Action::CloseTab => Some(Binding::ctrl(Key::w)),
            Action::NextTab => Some(Binding::ctrl(Key::Tab)),
            Action::PreviousTab => Some(Binding::ctrl(Key::Tab).with_shift()),
            // Covered by `fixed_binding` above; listed so adding an action is a
            // compile error here rather than a silent `None`.
            Action::FocusNext | Action::FocusPrevious | Action::ClearFilter | Action::GoUp => None,
        }
    }
}

// ---- what can be pressed --------------------------------------------------

/// A key and the modifiers that have to be held with it.
///
/// Stored normalised, which is where all the toolkit reality lives — see
/// [`Binding::of`]. Two bindings that a user would call the same are the same
/// value here, so the conflict rules can be plain equality.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Binding {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub key: Key,
}

impl Binding {
    /// A key with nothing held.
    #[must_use]
    pub const fn bare(key: Key) -> Binding {
        Binding {
            ctrl: false,
            alt: false,
            shift: false,
            key,
        }
    }

    /// A key with Ctrl held. Alt is never part of a default: Ctrl+Alt
    /// combinations belong to the desktop, and swallowing one is how an
    /// application steals a workspace switch (see [`Mods::ctrl_only`]).
    #[must_use]
    pub const fn ctrl(key: Key) -> Binding {
        Binding {
            ctrl: true,
            alt: false,
            shift: false,
            key,
        }
    }

    #[must_use]
    pub const fn with_shift(self) -> Binding {
        Binding {
            shift: true,
            ..self
        }
    }

    #[must_use]
    pub const fn with_alt(self) -> Binding {
        Binding { alt: true, ..self }
    }

    /// What was actually pressed, as a binding.
    ///
    /// Every toolkit inconvenience is absorbed here so that nothing above has
    /// to remember it:
    ///
    /// * **Shift+Tab is not Tab.** X11 sends `ISO_Left_Tab`, which is why
    ///   `browser` matches both by hand at four call sites. Folded to
    ///   `shift+tab`, once.
    /// * **Case matters, and must not.** GTK delivers `N` for Shift+N and `n`
    ///   otherwise, so a binding stored as `n` would never match Ctrl+Shift+N —
    ///   the bug `matches!(key, Key::n | Key::N)` is working around today.
    ///   Letters are lowercased and the shift is carried in the flag.
    /// * **The numeric keypad is the same keys again.** `KP_Delete` is Delete;
    ///   a user who bound Delete meant both, which is what `browser` already
    ///   spells out with a `matches!` per handler.
    #[must_use]
    pub fn of(key: Key, state: ModifierType) -> Binding {
        let mods = Mods::of(state);
        let (key, shifted) = canonical(key);
        Binding {
            ctrl: mods.ctrl,
            alt: mods.alt,
            shift: mods.shift || shifted,
            key,
        }
    }

    /// Would this key press be typed into a pane's filter instead?
    ///
    /// The exact test `browser` uses to decide what goes into the filter: no
    /// Ctrl, no Alt, and a keyval with a printable Unicode value. Shift is not
    /// part of it, because Shift+A types a capital A.
    #[must_use]
    pub fn types_into_a_filter(self) -> bool {
        !self.ctrl && !self.alt && self.key.to_unicode().is_some_and(|c| !c.is_control())
    }

    /// Why this binding is not the user's to give away, if it is not.
    #[must_use]
    pub fn reserved(self) -> Option<Reserved> {
        if self.key == Key::Escape {
            return Some(Reserved::Escape);
        }
        if !self.ctrl && !self.alt {
            if self.key == Key::Tab {
                return Some(Reserved::FocusCycle);
            }
            if self.key == Key::Return {
                return Some(Reserved::Activation);
            }
            if self.key == Key::BackSpace {
                return Some(Reserved::Filter);
            }
        }
        if self.types_into_a_filter() {
            return Some(Reserved::Typing);
        }
        None
    }

    /// History and queue panels have no type-to-filter handler. Their bindings
    /// may use printable keys without taking typing away from either file pane.
    #[must_use]
    pub fn reserved_in(self, scope: Scope) -> Option<Reserved> {
        match self.reserved() {
            Some(Reserved::Typing) if scope == Scope::Panel => None,
            other => other,
        }
    }

    /// The stable text form written to the settings file: `"ctrl+shift+n"`.
    ///
    /// Lowercase throughout, modifiers in a fixed order, and shift always
    /// spelled out rather than implied by a capital — a file where `ctrl+N` and
    /// `ctrl+shift+n` are both writable is a file where two lines can mean the
    /// same key and only one of them is found.
    #[must_use]
    pub fn to_text(self) -> String {
        let mut s = String::new();
        if self.ctrl {
            s.push_str("ctrl+");
        }
        if self.alt {
            s.push_str("alt+");
        }
        if self.shift {
            s.push_str("shift+");
        }
        s.push_str(&key_text(self.key));
        s
    }

    /// The same thing for human eyes: `Ctrl+Shift+N`, `F5`, `Delete`.
    ///
    /// Separate from [`Binding::to_text`] deliberately — the file form has to
    /// stay put for ever, and this one is free to be prettied up.
    #[must_use]
    pub fn label(self) -> String {
        let mut s = String::new();
        if self.ctrl {
            s.push_str("Ctrl+");
        }
        if self.alt {
            s.push_str("Alt+");
        }
        if self.shift {
            s.push_str("Shift+");
        }
        let key = key_text(self.key);
        let mut chars = key.chars();
        match chars.next() {
            Some(first) => {
                s.extend(first.to_uppercase());
                s.push_str(chars.as_str());
            }
            None => s.push_str(&key),
        }
        s
    }

    /// Read a binding back from the settings file.
    ///
    /// Forgiving about how it is written — case, spacing, `control` for `ctrl`,
    /// `esc` for `escape` — because this is a hand-editable file and dropping
    /// somebody's line on a technicality is the small theft the bookmarks
    /// module already refuses. Unforgiving about what it *means*: an unknown
    /// key name is an error with a sentence, never a binding that quietly never
    /// fires.
    pub fn parse(text: &str) -> Result<Binding, Unreadable> {
        let text = text.trim();
        if text.is_empty() {
            return Err(Unreadable::Empty);
        }
        let mut binding = Binding {
            ctrl: false,
            alt: false,
            shift: false,
            key: Key::VoidSymbol,
        };
        let mut key = None;
        // `+` on its own is a key name, so a trailing or lone plus is the key
        // rather than a separator: "ctrl++" is Ctrl and the plus key.
        let parts = split_binding(text);
        let last = parts.len().saturating_sub(1);
        for (i, part) in parts.iter().enumerate() {
            let part = part.trim();
            if part.is_empty() {
                return Err(Unreadable::Unknown(text.to_string()));
            }
            if i == last {
                key =
                    Some(parse_key(part).ok_or_else(|| Unreadable::UnknownKey(part.to_string()))?);
                break;
            }
            match part.to_lowercase().as_str() {
                "ctrl" | "control" | "ctl" => binding.ctrl = true,
                "alt" => binding.alt = true,
                "shift" => binding.shift = true,
                // Deliberately not aliasing "super" or "meta" onto Alt.
                // `keys::Mods` knows three modifiers, so a binding on the
                // Super key cannot be represented — and quietly turning one
                // into an Alt binding would put a shortcut on a key the user
                // did not name. Refused with a sentence instead.
                other => return Err(Unreadable::UnknownModifier(other.to_string())),
            }
        }
        let key = key.ok_or_else(|| Unreadable::Unknown(text.to_string()))?;
        let (key, shifted) = canonical(key);
        binding.key = key;
        binding.shift = binding.shift || shifted;
        Ok(binding)
    }
}

/// Why a binding is not available to a user-chosen action.
///
/// **The sharp edge of this whole feature.** A pane filters its listing as you
/// type, which is not a search box you open first — it is how a keyboard user
/// finds a file among four hundred, and every file manager they have used does
/// it. The consequence is that *most of the keyboard is already spoken for*:
/// every printable key, with or without Shift, is a letter of a filename. A
/// keymap that let a user put "delete" on `d` would produce one of two
/// silences — the shortcut never fires because the filter ate the key, or the
/// filter stops working in a way nothing on screen explains. Both are the
/// silent no-op this module exists to make impossible, so the binding is
/// refused up front with a sentence saying why.
///
/// Shortcuts therefore need Ctrl or Alt, or a key with no character of its own:
/// the function keys, Delete, Insert, Home, End, the arrows. That is not a
/// small set, and it is the same set every dual-pane file manager works within
/// for the same reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reserved {
    /// A printable key with no Ctrl or Alt: this is filter text.
    Typing,
    /// Escape clears what has been typed and closes every dialog in the application.
    Escape,
    /// Tab and Shift+Tab are the focus cycle, and without them there is no way
    /// to reach the other pane at all.
    FocusCycle,
    /// Enter acts on the selected row. It is the deliberate half of the
    /// deliberate-activation rule, and the reflex key in every dialog.
    Activation,
    /// Backspace edits the filter, and goes up only when there is none.
    Filter,
}

impl Reserved {
    /// The sentence the settings screen shows. Written here rather than in the
    /// widget for the reason `secret_view`'s sentences are: the promise and the
    /// behaviour have to be one thing.
    #[must_use]
    pub const fn sentence(self) -> &'static str {
        match self {
            Reserved::Typing => {
                "typing in a pane jumps to the file you are spelling, so a key with no Ctrl \
                 or Alt is already part of a filename"
            }
            Reserved::Escape => "Escape clears what you have typed and closes dialogs",
            Reserved::FocusCycle => "Tab and Shift+Tab move between the panes",
            Reserved::Activation => "Enter acts on the selected row",
            Reserved::Filter => "Backspace edits the filter, and goes up when there is none",
        }
    }
}

/// Why a line in the settings file could not be read as a binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unreadable {
    Empty,
    UnknownModifier(String),
    UnknownKey(String),
    Unknown(String),
}

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unreadable::Empty => write!(f, "there is no key in it"),
            Unreadable::UnknownModifier(m) => {
                write!(f, "Owlery has no {m} modifier — only ctrl, alt and shift")
            }
            Unreadable::UnknownKey(k) => write!(f, "there is no key called {k}"),
            Unreadable::Unknown(t) => write!(f, "{t} is not a key combination"),
        }
    }
}

// ---- the map itself -------------------------------------------------------

/// What every action is bound to, after the user has had their say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    bound: BTreeMap<Action, Option<Binding>>,
}

impl Default for Keymap {
    fn default() -> Keymap {
        Keymap {
            bound: Action::ALL
                .into_iter()
                .map(|a| (a, a.default_binding()))
                .collect(),
        }
    }
}

impl Keymap {
    /// The keymap Owlery ships with: exactly the keys `browser` binds today.
    #[must_use]
    pub fn defaults() -> Keymap {
        Keymap::default()
    }

    /// Apply the user's overrides to the defaults, and say what it cost.
    ///
    /// The rules, and why each one is what it is:
    ///
    /// 1. An entry naming an action this build does not have, a binding that
    ///    will not parse, a [`Reserved`] key, or one of the four fixed
    ///    navigation keys is **refused**, and that entry alone. The rest of the
    ///    file stands — the same rule `StoredJob` and the bookmarks file follow,
    ///    because a downgrade must not cost somebody every shortcut they have.
    /// 2. Two user entries on one key, in scopes that overlap, are **both**
    ///    refused. There is no principled winner: the file is a map, so its
    ///    order means nothing, and deciding by the alphabet is a coin toss
    ///    dressed up as a rule. Both revert to their defaults, which is a state
    ///    the user can reason about, and the report names the key.
    /// 3. A user binding that lands on a key some *other* action holds by
    ///    default takes it — the user said so — and the displaced action is left
    ///    with no shortcut and **named in the report**. Displacement is allowed;
    ///    silence about it is not.
    /// 4. **Except** where the displaced action is destructive. Taking the key
    ///    that deletes, without saying where deleting goes, is refused outright:
    ///    the user asked for one thing and the consequence is that a key which
    ///    used to delete now does something else, which is exactly the surprise
    ///    invariants #7 and #10 spend the rest of this program preventing. Bind
    ///    the destructive action somewhere too and the move goes through — the
    ///    rule is not "you may not move Delete", it is "Owlery will not infer
    ///    anything about a key that deletes".
    /// 5. An **empty** binding text is an explicit "no shortcut", and is
    ///    honoured for destructive actions as well. It is a thing the user
    ///    said, in a file they can see, and it stays in the report for as long
    ///    as it is true.
    #[must_use]
    pub fn from_overrides(overrides: &Shortcuts) -> (Keymap, Report) {
        let mut map = Keymap::defaults();
        let mut report = Report::default();

        // 1. Read what can be read.
        let mut wanted: Vec<(Action, Option<Binding>)> = Vec::new();
        for (id, text) in overrides.iter() {
            let Some(action) = Action::from_id(id) else {
                report.push(Problem::UnknownAction { id: id.to_string() });
                continue;
            };
            if action.fixed_binding().is_some() {
                report.push(Problem::Fixed { action });
                continue;
            }
            if text.trim().is_empty() {
                wanted.push((action, None));
                continue;
            }
            let binding = match Binding::parse(text) {
                Ok(b) => b,
                Err(why) => {
                    report.push(Problem::Unreadable {
                        action,
                        text: text.to_string(),
                        why,
                    });
                    continue;
                }
            };
            if let Some(reserved) = binding.reserved_in(action.scope()) {
                report.push(Problem::Reserved {
                    action,
                    binding,
                    why: reserved,
                });
                continue;
            }
            wanted.push((action, Some(binding)));
        }

        // 2. Two of the user's own entries on one key: neither wins.
        let contested: Vec<Action> = wanted
            .iter()
            .filter(|(a, b)| {
                b.is_some()
                    && wanted.iter().any(|(other, other_b)| {
                        other != a && other_b == b && other.scope().overlaps(a.scope())
                    })
            })
            .map(|(a, _)| *a)
            .collect();
        for action in &contested {
            if let Some((_, Some(binding))) = wanted.iter().find(|(a, _)| a == action) {
                let mut also: Vec<Action> = contested
                    .iter()
                    .copied()
                    .filter(|o| o != action)
                    .filter(|o| {
                        wanted
                            .iter()
                            .any(|(a, b)| a == o && b.as_ref() == Some(binding))
                    })
                    .collect();
                also.sort_unstable();
                report.push(Problem::Contested {
                    action: *action,
                    also,
                    binding: *binding,
                });
            }
        }
        wanted.retain(|(a, _)| !contested.contains(a));

        // 3. Clear every mentioned action first, so an action moving *off* a
        //    key is never mistaken for a collision with the action moving on to
        //    it. Without this the answer would depend on which of the two the
        //    map happened to yield first.
        for (action, _) in &wanted {
            map.bound.insert(*action, None);
        }

        // 4. Place them, one at a time, checking what each one takes.
        let mut displaced: Vec<Action> = Vec::new();
        for (action, binding) in &wanted {
            let Some(binding) = *binding else { continue };
            let holder = map.holder_of(binding, action.scope());
            match holder {
                Some(held) if held.destructive() => {
                    report.push(Problem::WouldDisarm {
                        taker: *action,
                        destructive: held,
                        binding,
                    });
                    // Refused, so this action keeps what it had — unless the
                    // key it had has meanwhile gone to somebody else, in which
                    // case it has none and step 5 says so.
                    if let Some(back) = action.default_binding() {
                        if map.holder_of(back, action.scope()).is_none() {
                            map.bound.insert(*action, Some(back));
                        }
                    }
                }
                Some(held) => {
                    map.bound.insert(held, None);
                    displaced.push(held);
                    report.push(Problem::Displaced {
                        taker: *action,
                        displaced: held,
                        binding,
                    });
                    map.bound.insert(*action, Some(binding));
                }
                None => {
                    map.bound.insert(*action, Some(binding));
                }
            }
        }

        // 5. Anything that had a key and now has none. Said once per action:
        //    a displaced one is already named above.
        for action in Action::ALL {
            if action.default_binding().is_some()
                && map.binding(action).is_none()
                && !displaced.contains(&action)
            {
                report.push(Problem::Unbound { action });
            }
        }

        (map, report)
    }

    /// What this action is on, if anything.
    #[must_use]
    pub fn binding(&self, action: Action) -> Option<Binding> {
        self.bound.get(&action).copied().flatten()
    }

    /// What a press in this part of the window means, if anything.
    ///
    /// The lookup the key handlers use. Unambiguous by construction: nothing
    /// above ever leaves two actions that can both be reached from one scope
    /// holding one binding.
    #[must_use]
    pub fn action(&self, scope: Scope, binding: Binding) -> Option<Action> {
        self.bound
            .iter()
            .find(|(action, held)| **held == Some(binding) && action.applies_in(scope))
            .map(|(action, _)| *action)
    }

    /// What a key press means: the whole dispatch, in one call.
    ///
    /// `scope` is the widget the press arrived at — `Scope::Pane` from a pane's
    /// handler, never `Scope::Window`.
    #[must_use]
    pub fn pressed(&self, scope: Scope, key: Key, state: ModifierType) -> Option<Action> {
        self.action(scope, Binding::of(key, state))
    }

    /// Change one binding, for the settings screen to hand back to
    /// [`Keymap::from_overrides`].
    ///
    /// Deliberately *not* where the rules are re-implemented: the screen edits
    /// the overrides and reloads, so a change made there goes through exactly
    /// the checks a hand-edited file goes through. Two copies of the conflict
    /// rules would be two answers to "may I have this key".
    #[must_use]
    pub fn to_overrides(&self) -> Shortcuts {
        let mut out = Shortcuts::new();
        for action in Action::ALL {
            if action.fixed_binding().is_some() {
                continue;
            }
            let now = self.binding(action);
            if now == action.default_binding() {
                continue;
            }
            out.set(action.id(), now.map(Binding::to_text).unwrap_or_default());
        }
        out
    }

    /// Which action holds this key, among those a press in `scope` could also
    /// reach.
    fn holder_of(&self, binding: Binding, scope: Scope) -> Option<Action> {
        self.bound
            .iter()
            .find(|(action, held)| **held == Some(binding) && action.scope().overlaps(scope))
            .map(|(action, _)| *action)
    }
}

// ---- what it cost ---------------------------------------------------------

/// Everything the settings file asked for that Owlery did not do, or did with a
/// consequence worth saying out loud.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    problems: Vec<Problem>,
}

impl Report {
    fn push(&mut self, problem: Problem) {
        self.problems.push(problem);
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.problems.is_empty()
    }

    #[must_use]
    pub fn problems(&self) -> &[Problem] {
        &self.problems
    }

    /// The ones about a key that destroys something. A settings screen that has
    /// room for one line shows one of these.
    pub fn safety(&self) -> impl Iterator<Item = &Problem> {
        self.problems.iter().filter(|p| p.is_safety())
    }
}

/// One thing the file said that Owlery had to answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// An action this build has never heard of — a typo, or a file written by a
    /// newer Owlery. Reported rather than ignored: a binding that names nothing
    /// is a shortcut the user believes in and will never see fire.
    UnknownAction { id: String },
    /// A binding text that is not a key combination.
    Unreadable {
        action: Action,
        text: String,
        why: Unreadable,
    },
    /// A key that is not anybody's to give away. See [`Reserved`].
    Reserved {
        action: Action,
        binding: Binding,
        why: Reserved,
    },
    /// One of the four keys the window cannot work without.
    Fixed { action: Action },
    /// Two of the user's own entries want one key.
    Contested {
        action: Action,
        also: Vec<Action>,
        binding: Binding,
    },
    /// The user took a key, and something else lost it.
    Displaced {
        taker: Action,
        displaced: Action,
        binding: Binding,
    },
    /// The user took a key that deletes something, without saying where the
    /// deleting goes. Refused.
    WouldDisarm {
        taker: Action,
        destructive: Action,
        binding: Binding,
    },
    /// An action that had a shortcut and now has none.
    Unbound { action: Action },
}

impl Problem {
    /// Does this one concern a key that destroys something?
    #[must_use]
    pub fn is_safety(&self) -> bool {
        match self {
            Problem::WouldDisarm { .. } => true,
            Problem::Displaced { displaced, .. } => displaced.destructive(),
            Problem::Unbound { action } | Problem::Reserved { action, .. } => action.destructive(),
            Problem::Contested { action, also, .. } => {
                action.destructive() || also.iter().any(|a| a.destructive())
            }
            Problem::UnknownAction { .. } | Problem::Unreadable { .. } | Problem::Fixed { .. } => {
                false
            }
        }
    }

    /// The sentence the settings screen shows, written here so the words and
    /// the behaviour cannot drift apart.
    #[must_use]
    pub fn sentence(&self) -> String {
        match self {
            Problem::UnknownAction { id } => {
                format!("This version of Owlery has nothing called \"{id}\", so that shortcut does nothing.")
            }
            Problem::Unreadable { action, text, why } => format!(
                "\"{text}\" is not a shortcut Owlery can read — {why} — so {} is still on {}.",
                action.title(),
                said(action.default_binding()),
            ),
            Problem::Reserved {
                action,
                binding,
                why,
            } => format!(
                "{} cannot be {}: {}.",
                binding.label(),
                action.title().to_lowercase(),
                why.sentence(),
            ),
            Problem::Fixed { action } => format!(
                "{} is always {} and cannot be moved.",
                action.title(),
                said(action.fixed_binding()),
            ),
            Problem::Contested {
                action,
                also,
                binding,
            } => {
                let names: Vec<&str> = also.iter().map(|a| a.title()).collect();
                format!(
                    "{} is asked for by {} and {} — Owlery will not choose between them, so both keep the key they had.",
                    binding.label(),
                    action.title(),
                    names.join(", "),
                )
            }
            Problem::Displaced {
                taker,
                displaced,
                binding,
            } => format!(
                "{} now means {}, so {} has no shortcut.",
                binding.label(),
                taker.title().to_lowercase(),
                displaced.title(),
            ),
            Problem::WouldDisarm {
                taker,
                destructive,
                binding,
            } => format!(
                "{} still means {} — give {} a key of its own before taking that one.",
                binding.label(),
                destructive.title().to_lowercase(),
                taker.title(),
            ),
            Problem::Unbound { action } => {
                format!("{} has no shortcut.", action.title())
            }
        }
    }
}

fn said(binding: Option<Binding>) -> String {
    binding.map_or_else(|| "no key".to_string(), |b| b.label())
}

// ---- key names ------------------------------------------------------------

/// The keys with a name of their own in the settings file.
///
/// Our own table rather than GDK's, because GDK's names are the X11 keysym
/// names — `BackSpace`, `Page_Up`, `ISO_Left_Tab` — and `gdk_keyval_from_name`
/// is case-sensitive, so a file could not say `backspace`. Letters and digits
/// are not in the table: their GDK names are already `a` and `0`.
///
/// First match wins when writing, so the canonical spelling comes first and the
/// aliases after it.
const NAMES: &[(&str, Key)] = &[
    ("escape", Key::Escape),
    ("esc", Key::Escape),
    ("tab", Key::Tab),
    ("return", Key::Return),
    ("enter", Key::Return),
    ("space", Key::space),
    ("backspace", Key::BackSpace),
    ("delete", Key::Delete),
    ("del", Key::Delete),
    ("insert", Key::Insert),
    ("home", Key::Home),
    ("end", Key::End),
    ("pageup", Key::Page_Up),
    ("pagedown", Key::Page_Down),
    ("up", Key::Up),
    ("down", Key::Down),
    ("left", Key::Left),
    ("right", Key::Right),
    ("menu", Key::Menu),
    ("comma", Key::comma),
    ("period", Key::period),
    ("slash", Key::slash),
    ("backslash", Key::backslash),
    ("minus", Key::minus),
    ("equal", Key::equal),
    ("semicolon", Key::semicolon),
    ("apostrophe", Key::apostrophe),
    ("grave", Key::grave),
    ("bracketleft", Key::bracketleft),
    ("bracketright", Key::bracketright),
    ("plus", Key::plus),
    ("f1", Key::F1),
    ("f2", Key::F2),
    ("f3", Key::F3),
    ("f4", Key::F4),
    ("f5", Key::F5),
    ("f6", Key::F6),
    ("f7", Key::F7),
    ("f8", Key::F8),
    ("f9", Key::F9),
    ("f10", Key::F10),
    ("f11", Key::F11),
    ("f12", Key::F12),
    // The punctuation people actually type when they mean the key. GDK cannot
    // help here: `gdk_unicode_to_keyval` is one of the few keyval calls that
    // demands an initialised main thread, so it is unusable from a module whose
    // whole point is being testable with no display.
    (",", Key::comma),
    (".", Key::period),
    ("/", Key::slash),
    ("\\", Key::backslash),
    ("-", Key::minus),
    ("=", Key::equal),
    (";", Key::semicolon),
    ("'", Key::apostrophe),
    ("`", Key::grave),
    ("[", Key::bracketleft),
    ("]", Key::bracketright),
    ("+", Key::plus),
];

/// The one spelling of a key.
///
/// Two keys are the same binding when GTK would deliver either for the same
/// press: `ISO_Left_Tab` is Shift+Tab, and every keypad key is the key it is
/// printed as. Returns the key and whether the *shape* of it already implies
/// Shift.
fn canonical(key: Key) -> (Key, bool) {
    match key {
        Key::ISO_Left_Tab => (Key::Tab, true),
        Key::KP_Delete => (Key::Delete, false),
        Key::KP_Enter => (Key::Return, false),
        Key::KP_Insert => (Key::Insert, false),
        Key::KP_Home => (Key::Home, false),
        Key::KP_End => (Key::End, false),
        Key::KP_Page_Up => (Key::Page_Up, false),
        Key::KP_Page_Down => (Key::Page_Down, false),
        Key::KP_Up => (Key::Up, false),
        Key::KP_Down => (Key::Down, false),
        Key::KP_Left => (Key::Left, false),
        Key::KP_Right => (Key::Right, false),
        // Lowercased, so a binding stored as `n` matches the `N` GTK delivers
        // when Shift is held. Non-letters come back unchanged.
        other => (other.to_lower(), false),
    }
}

fn key_text(key: Key) -> String {
    if let Some((name, _)) = NAMES.iter().find(|(_, k)| *k == key) {
        return (*name).to_string();
    }
    // GDK's own name, which for letters and digits is already what we want, and
    // for anything exotic at least round-trips through `from_name`.
    // A keyval with no name at all cannot round-trip, and nothing this side can
    // give it one. It is written recognisably rather than dropped, so a user
    // looking at the file sees a shortcut Owlery could not spell instead of an
    // entry that vanished.
    key.name()
        .map_or_else(|| format!("{key:?}"), |n| n.to_string())
}

fn parse_key(raw: &str) -> Option<Key> {
    let lower = raw.to_lowercase();
    if let Some((_, key)) = NAMES.iter().find(|(name, _)| *name == lower) {
        return Some(*key);
    }
    // A single character is itself: `a`, `5`, `,`. Then GDK's table, which is
    // how an exotic key we wrote out finds its way back.
    Key::from_name(raw)
        .or_else(|| Key::from_name(lower.as_str()))
        .filter(|k| *k != Key::VoidSymbol)
}

/// Split on `+`, treating a `+` that has nothing after it as the key itself.
fn split_binding(text: &str) -> Vec<&str> {
    let mut parts: Vec<&str> = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'+' && i + 1 < bytes.len() && start < i {
            parts.push(&text[start..i]);
            start = i + 1;
        }
    }
    parts.push(&text[start..]);
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overrides(pairs: &[(&str, &str)]) -> Shortcuts {
        pairs
            .iter()
            .map(|(a, b)| ((*a).to_string(), (*b).to_string()))
            .collect()
    }

    // ---- the text form ----

    #[test]
    fn every_default_binding_survives_the_round_trip_through_text() {
        // The settings file is the only place a binding is ever stored, so a
        // binding that cannot be written and read back is a shortcut that
        // silently reverts on the next launch.
        for action in Action::ALL {
            let Some(binding) = action.default_binding() else {
                continue;
            };
            let text = binding.to_text();
            assert_eq!(
                Binding::parse(&text),
                Ok(binding),
                "{} wrote {text}",
                action.id()
            );
        }
    }

    #[test]
    fn the_text_form_is_lowercase_and_in_a_fixed_order() {
        // Two spellings of one key means a file where the entry the user reads
        // and the entry Owlery matches are different lines.
        let b = Binding::ctrl(Key::n).with_shift();
        assert_eq!(b.to_text(), "ctrl+shift+n");
        assert_eq!(b.label(), "Ctrl+Shift+N");
        assert_eq!(Binding::bare(Key::F5).to_text(), "f5");
        assert_eq!(Binding::ctrl(Key::comma).to_text(), "ctrl+comma");
    }

    #[test]
    fn a_capital_letter_and_a_lowercase_one_are_the_same_binding() {
        // GTK delivers `N` for Shift+N and `n` otherwise, which is why
        // `browser` matches `Key::n | Key::N` by hand. A keymap that stored
        // them apart would have Ctrl+Shift+N never firing.
        assert_eq!(
            Binding::parse("ctrl+shift+N"),
            Binding::parse("ctrl+shift+n")
        );
        assert_eq!(
            Binding::of(
                Key::N,
                ModifierType::CONTROL_MASK | ModifierType::SHIFT_MASK
            ),
            Binding::ctrl(Key::n).with_shift()
        );
    }

    #[test]
    fn shift_tab_arrives_as_a_different_key_and_is_folded_back() {
        // X11 sends ISO_Left_Tab for Shift+Tab, so a keymap that took the
        // keyval at face value would have Shift+Tab bound to nothing — the
        // exact bug the four hand-written handlers avoid with a `matches!`.
        assert_eq!(
            Binding::of(Key::ISO_Left_Tab, ModifierType::SHIFT_MASK),
            Binding::bare(Key::Tab).with_shift()
        );
        // And even without the modifier reported, the key itself says Shift.
        assert_eq!(
            Binding::of(Key::ISO_Left_Tab, ModifierType::empty()),
            Binding::bare(Key::Tab).with_shift()
        );
    }

    #[test]
    fn the_keypad_delete_is_the_delete_key() {
        // `browser` writes `matches!(key, Delete | KP_Delete)` at three call
        // sites; a user who binds Delete means both, and the rule is written
        // once here so a fourth call site cannot forget it.
        assert_eq!(
            Binding::of(Key::KP_Delete, ModifierType::empty()),
            Binding::bare(Key::Delete)
        );
    }

    #[test]
    fn a_binding_owlery_cannot_read_says_why() {
        // The alternative is a shortcut that quietly never fires, which the
        // user has no way to tell from one that does not work.
        assert_eq!(Binding::parse(""), Err(Unreadable::Empty));
        assert!(matches!(
            Binding::parse("super+k"),
            Err(Unreadable::UnknownModifier(_))
        ));
        assert!(matches!(
            Binding::parse("ctrl+wobble"),
            Err(Unreadable::UnknownKey(_))
        ));
    }

    #[test]
    fn spelling_a_binding_by_hand_is_forgiving_about_form() {
        // A hand-editable file that rejects `Control+Delete` teaches people to
        // stop hand-editing it.
        let expected = Binding::ctrl(Key::Delete);
        for text in [
            "ctrl+delete",
            "Control+Delete",
            " CTRL + del ",
            "ctl+Delete",
        ] {
            assert_eq!(Binding::parse(text), Ok(expected), "{text}");
        }
    }

    #[test]
    fn a_plus_key_is_a_key_and_not_a_separator() {
        assert_eq!(Binding::parse("ctrl++"), Ok(Binding::ctrl(Key::plus)));
    }

    // ---- what may be bound ----

    #[test]
    fn a_bare_letter_cannot_be_a_shortcut_because_it_is_filter_text() {
        // The sharpest rule in this module. Typing in a pane filters the
        // listing, so binding "delete" to `d` produces one of two silences: the
        // shortcut never fires, or the filter stops working. Refused with a
        // reason instead.
        assert_eq!(Binding::bare(Key::d).reserved(), Some(Reserved::Typing));
        assert_eq!(
            Binding::bare(Key::d).with_shift().reserved(),
            Some(Reserved::Typing),
            "Shift+D types a capital D"
        );
        assert_eq!(Binding::bare(Key::space).reserved(), Some(Reserved::Typing));
        assert_eq!(Binding::bare(Key::_1).reserved(), Some(Reserved::Typing));
        // Ctrl and Alt take a key out of the filter's hands, and so do the keys
        // with no character of their own.
        assert_eq!(Binding::ctrl(Key::d).reserved(), None);
        assert_eq!(Binding::bare(Key::d).with_alt().reserved(), None);
        assert_eq!(Binding::bare(Key::F7).reserved(), None);
        assert_eq!(Binding::bare(Key::Home).reserved(), None);
    }

    #[test]
    fn the_four_keys_the_window_cannot_work_without_are_not_on_offer() {
        assert_eq!(
            Binding::bare(Key::Escape).reserved(),
            Some(Reserved::Escape)
        );
        assert_eq!(
            Binding::ctrl(Key::Escape).reserved(),
            Some(Reserved::Escape),
            "with any modifier: Escape is the key everyone tries"
        );
        assert_eq!(
            Binding::bare(Key::Tab).reserved(),
            Some(Reserved::FocusCycle)
        );
        assert_eq!(
            Binding::bare(Key::Return).reserved(),
            Some(Reserved::Activation)
        );
        assert_eq!(
            Binding::bare(Key::BackSpace).reserved(),
            Some(Reserved::Filter)
        );
    }

    #[test]
    fn no_default_a_user_could_take_over_is_one_they_could_never_reach() {
        // A default sitting on a reserved key would be a shortcut the settings
        // screen offers, refuses to let anyone else have, and cannot itself
        // explain.
        for action in Action::ALL {
            let Some(binding) = action.default_binding() else {
                continue;
            };
            if action.fixed_binding().is_some() {
                continue;
            }
            assert_eq!(
                binding.reserved_in(action.scope()),
                None,
                "{} defaults to {}",
                action.id(),
                binding.to_text()
            );
        }
    }

    // ---- the defaults ----

    #[test]
    fn the_defaults_are_the_keys_the_window_already_had() {
        // Adding a keymap must not move a single shortcut. These are the
        // literals in `browser`'s four key handlers.
        let map = Keymap::defaults();
        let is = |action: Action, text: &str| {
            assert_eq!(
                map.binding(action).map(Binding::to_text).as_deref(),
                Some(text),
                "{}",
                action.id()
            );
        };
        is(Action::CopyToOtherPane, "f5");
        is(Action::MoveToOtherPane, "f6");
        is(Action::Rename, "f2");
        is(Action::DeleteSelection, "delete");
        is(Action::ForgetBookmark, "delete");
        is(Action::CancelJob, "delete");
        is(Action::NewFolder, "ctrl+shift+n");
        is(Action::GoToFolder, "ctrl+g");
        is(Action::BookmarkHere, "ctrl+d");
        is(Action::TogglePanel, "ctrl+h");
        is(Action::OpenSettings, "ctrl+comma");
        is(Action::ConnectElsewhere, "ctrl+o");
        is(Action::FocusNext, "tab");
        is(Action::FocusPrevious, "shift+tab");
        // Three that have only ever been buttons. Inventing a shortcut for
        // "cancel everything" is not this module's decision to make.
        for action in [
            Action::CancelAll,
            Action::ToggleSyncBrowsing,
            Action::ToggleComparison,
        ] {
            assert_eq!(map.binding(action), None, "{}", action.id());
        }
    }

    #[test]
    fn one_key_can_mean_three_things_in_three_places_and_that_is_not_a_clash() {
        // Delete already means remove the files, forget the bookmark and cancel
        // the job. A flat keymap would have to call that a conflict and pick a
        // winner; a press only ever reaches one of the three lists.
        let map = Keymap::defaults();
        let del = Binding::bare(Key::Delete);
        assert_eq!(map.action(Scope::Pane, del), Some(Action::DeleteSelection));
        assert_eq!(
            map.action(Scope::Bookmarks, del),
            Some(Action::ForgetBookmark)
        );
        assert_eq!(map.action(Scope::Panel, del), Some(Action::CancelJob));
    }

    #[test]
    fn a_window_wide_shortcut_fires_wherever_the_keyboard_is() {
        let map = Keymap::defaults();
        for scope in [Scope::Pane, Scope::Bookmarks, Scope::Panel] {
            assert_eq!(
                map.action(scope, Binding::ctrl(Key::comma)),
                Some(Action::OpenSettings),
                "{scope:?}"
            );
        }
        // And a pane's own shortcut does not fire from the queue.
        assert_eq!(map.action(Scope::Panel, Binding::bare(Key::F5)), None);
    }

    #[test]
    fn dispatch_takes_the_key_gtk_actually_delivers() {
        // The whole point of the module: a handler passes the keyval and the
        // modifier state straight through and gets an action, with none of the
        // folding spelled out at the call site.
        let map = Keymap::defaults();
        assert_eq!(
            map.pressed(
                Scope::Pane,
                Key::N,
                ModifierType::CONTROL_MASK | ModifierType::SHIFT_MASK
            ),
            Some(Action::NewFolder)
        );
        assert_eq!(
            map.pressed(Scope::Pane, Key::KP_Delete, ModifierType::empty()),
            Some(Action::DeleteSelection)
        );
        assert_eq!(
            map.pressed(Scope::Pane, Key::ISO_Left_Tab, ModifierType::SHIFT_MASK),
            Some(Action::FocusPrevious)
        );
        // Explicit Ctrl+Alt bindings are distinct from Ctrl alone; an unbound
        // chord must never fall through to the corresponding Ctrl action.
        assert_eq!(
            map.pressed(
                Scope::Pane,
                Key::h,
                ModifierType::CONTROL_MASK | ModifierType::ALT_MASK
            ),
            Some(Action::AgentReview)
        );
        assert_eq!(
            map.pressed(
                Scope::Pane,
                Key::h,
                ModifierType::CONTROL_MASK | ModifierType::ALT_MASK | ModifierType::SHIFT_MASK
            ),
            None
        );
    }

    #[test]
    fn panel_shortcuts_do_not_take_printable_keys_from_file_filters() {
        let (map, report) = Keymap::from_overrides(&overrides(&[("file-versions", "x")]));
        assert!(report.is_empty());
        assert_eq!(
            map.action(Scope::Panel, Binding::bare(Key::x)),
            Some(Action::FileVersions)
        );
        assert_eq!(map.action(Scope::Pane, Binding::bare(Key::x)), None);
        assert_eq!(map.action(Scope::Bookmarks, Binding::bare(Key::x)), None);
        let (_, report) = Keymap::from_overrides(&overrides(&[("rename", "x")]));
        assert!(!report.is_empty(), "file-filter typing stays reserved");
        assert_eq!(
            Binding::bare(Key::x).reserved_in(Scope::Window),
            Some(Reserved::Typing)
        );
    }

    // ---- overrides ----

    #[test]
    fn an_override_moves_the_action_and_leaves_the_rest_alone() {
        let (map, report) = Keymap::from_overrides(&overrides(&[("rename", "f4")]));
        assert!(report.is_empty(), "{:?}", report.problems());
        assert_eq!(map.binding(Action::Rename), Some(Binding::bare(Key::F4)));
        assert_eq!(map.action(Scope::Pane, Binding::bare(Key::F2)), None);
        assert_eq!(
            map.binding(Action::CopyToOtherPane),
            Some(Binding::bare(Key::F5))
        );
    }

    #[test]
    fn an_action_this_build_does_not_have_costs_that_entry_and_nothing_else() {
        // A file written by a newer Owlery, or a typo. Losing every other
        // shortcut over it would be the same class of surprise as losing a
        // queue file on an upgrade.
        let (map, report) =
            Keymap::from_overrides(&overrides(&[("teleport", "ctrl+t"), ("rename", "f4")]));
        assert_eq!(map.binding(Action::Rename), Some(Binding::bare(Key::F4)));
        assert!(matches!(
            report.problems(),
            [Problem::UnknownAction { id }] if id == "teleport"
        ));
    }

    #[test]
    fn a_binding_that_will_not_parse_leaves_that_action_where_it_was() {
        let (map, report) = Keymap::from_overrides(&overrides(&[
            ("rename", "ctrl+wobble"),
            ("go-to-folder", "f3"),
        ]));
        assert_eq!(
            map.binding(Action::Rename),
            Some(Binding::bare(Key::F2)),
            "still on its default"
        );
        assert_eq!(
            map.binding(Action::GoToFolder),
            Some(Binding::bare(Key::F3))
        );
        assert_eq!(report.problems().len(), 1);
        assert!(report.problems()[0].sentence().contains("F2"));
    }

    #[test]
    fn a_reserved_key_is_refused_with_the_reason_on_screen() {
        let (map, report) = Keymap::from_overrides(&overrides(&[("rename", "r")]));
        assert_eq!(map.binding(Action::Rename), Some(Binding::bare(Key::F2)));
        assert!(matches!(
            report.problems(),
            [Problem::Reserved {
                why: Reserved::Typing,
                ..
            }]
        ));
        assert!(report.problems()[0]
            .sentence()
            .contains("jumps to the file"));
    }

    #[test]
    fn the_fixed_navigation_keys_are_refused_rather_than_ignored() {
        // The file said something; the screen has to answer it. Silently
        // dropping the line is how a user concludes the feature is broken.
        let (map, report) = Keymap::from_overrides(&overrides(&[("focus-next", "ctrl+right")]));
        assert_eq!(
            map.binding(Action::FocusNext),
            Some(Binding::bare(Key::Tab))
        );
        assert!(matches!(report.problems(), [Problem::Fixed { .. }]));
    }

    #[test]
    fn two_of_the_users_own_entries_on_one_key_leave_both_where_they_were() {
        // There is no principled winner: the file is a map, so its order means
        // nothing, and choosing by the alphabet is a coin toss dressed up as a
        // rule. Both revert, and the report names the key.
        let (map, report) = Keymap::from_overrides(&overrides(&[
            ("rename", "ctrl+t"),
            ("go-to-folder", "ctrl+t"),
        ]));
        assert_eq!(map.binding(Action::Rename), Some(Binding::bare(Key::F2)));
        assert_eq!(map.binding(Action::GoToFolder), Some(Binding::ctrl(Key::g)));
        assert_eq!(report.problems().len(), 2);
        assert!(report
            .problems()
            .iter()
            .all(|p| matches!(p, Problem::Contested { .. })));
    }

    #[test]
    fn two_entries_on_one_key_in_places_a_press_cannot_both_reach_are_fine() {
        // The same rule that lets Delete mean three things: a clash needs two
        // actions one press could reach.
        // Ctrl+U: Ctrl+T became "new tab" and Ctrl+R "reload", and this
        // test is about a key nothing holds by default.
        let (map, report) = Keymap::from_overrides(&overrides(&[
            ("rename", "ctrl+u"),
            ("cancel-job", "ctrl+u"),
        ]));
        assert!(report.is_empty(), "{:?}", report.problems());
        assert_eq!(
            map.action(Scope::Pane, Binding::ctrl(Key::u)),
            Some(Action::Rename)
        );
        assert_eq!(
            map.action(Scope::Panel, Binding::ctrl(Key::u)),
            Some(Action::CancelJob)
        );
    }

    #[test]
    fn taking_a_key_from_something_harmless_works_and_says_what_it_took() {
        // Displacement is allowed — the user said so — but never silent, or the
        // shortcut they used yesterday is gone with nothing to explain it.
        let (map, report) = Keymap::from_overrides(&overrides(&[("go-to-folder", "ctrl+d")]));
        assert_eq!(map.binding(Action::GoToFolder), Some(Binding::ctrl(Key::d)));
        assert_eq!(map.binding(Action::BookmarkHere), None);
        assert!(matches!(
            report.problems(),
            [Problem::Displaced {
                displaced: Action::BookmarkHere,
                ..
            }]
        ));
    }

    #[test]
    fn the_key_that_deletes_cannot_be_taken_by_accident() {
        // The safety rule. A user who puts "copy to the other pane" on Delete
        // has not said anything about deleting, and the consequence of guessing
        // is a key that used to delete now doing something else — the surprise
        // invariants #7 and #10 exist to prevent.
        let (map, report) = Keymap::from_overrides(&overrides(&[("copy-to-other-pane", "delete")]));
        assert_eq!(
            map.binding(Action::DeleteSelection),
            Some(Binding::bare(Key::Delete)),
            "Delete still deletes"
        );
        assert_eq!(
            map.binding(Action::CopyToOtherPane),
            Some(Binding::bare(Key::F5)),
            "and the entry that asked is refused, not half-applied"
        );
        assert!(matches!(
            report.problems(),
            [Problem::WouldDisarm {
                destructive: Action::DeleteSelection,
                ..
            }]
        ));
        assert!(report.safety().count() == 1);
    }

    #[test]
    fn saying_where_deleting_goes_lets_the_key_move_after_all() {
        // The rule is not "you may not move Delete". It is "Owlery will not
        // infer anything about a key that deletes" — so a user who says both
        // halves gets both.
        let (map, report) = Keymap::from_overrides(&overrides(&[
            ("copy-to-other-pane", "delete"),
            ("delete", "ctrl+delete"),
        ]));
        assert_eq!(
            map.binding(Action::CopyToOtherPane),
            Some(Binding::bare(Key::Delete))
        );
        assert_eq!(
            map.binding(Action::DeleteSelection),
            Some(Binding::ctrl(Key::Delete))
        );
        assert!(report.is_empty(), "{:?}", report.problems());
    }

    #[test]
    fn a_destructive_action_left_with_no_key_at_all_is_still_visible() {
        // Unbinding is allowed — an empty string is a thing the user said, in a
        // file they can see — but it stays in the report for as long as it is
        // true, so the screen can show "Delete the selection: no shortcut"
        // rather than leaving them to discover it.
        let (map, report) = Keymap::from_overrides(&overrides(&[("delete", "")]));
        assert_eq!(map.binding(Action::DeleteSelection), None);
        assert_eq!(map.action(Scope::Pane, Binding::bare(Key::Delete)), None);
        assert!(matches!(
            report.problems(),
            [Problem::Unbound {
                action: Action::DeleteSelection
            }]
        ));
        assert_eq!(report.safety().count(), 1);
    }

    #[test]
    fn an_unbound_action_never_leaves_two_meanings_on_one_key() {
        // The property the lookup depends on: after any overrides at all, no
        // scope answers a binding with two actions. Checked over every pair,
        // because a rule that holds for the cases someone thought of is the
        // rule that breaks on the one they did not.
        let (map, _) = Keymap::from_overrides(&overrides(&[
            ("go-to-folder", "ctrl+d"),
            ("rename", "ctrl+t"),
            ("cancel-job", "ctrl+t"),
            ("new-folder", "f4"),
        ]));
        for a in Action::ALL {
            for b in Action::ALL {
                if a == b {
                    continue;
                }
                let (Some(x), Some(y)) = (map.binding(a), map.binding(b)) else {
                    continue;
                };
                assert!(
                    x != y || !a.scope().overlaps(b.scope()),
                    "{} and {} both on {}",
                    a.id(),
                    b.id(),
                    x.to_text()
                );
            }
        }
    }

    #[test]
    fn an_empty_settings_file_is_the_defaults_exactly() {
        // Backward compatibility, in one line: every install that exists today
        // has no shortcuts in its file.
        let (map, report) = Keymap::from_overrides(&Shortcuts::new());
        assert_eq!(map, Keymap::defaults());
        assert!(report.is_empty());
    }

    #[test]
    fn a_pane_is_the_thing_that_must_handle_escape_and_backspace() {
        // The bug this pins down shipped in `browser`'s pane key handler, which
        // dispatched on this lookup and then let anything it did not recognise
        // fall through to `Proceed` — under a comment claiming the fixed keys
        // were "matched above" and never seen here. Tab is matched above.
        // Escape and Backspace are not: they are bound actions, so they arrive
        // *through* this lookup, were swallowed by the catch-all, and the code
        // further down that cleared the type-ahead and went up a directory was
        // unreachable. The window's symptom was that typing a letter could not
        // be undone by any key.
        //
        // If this ever answers `None`, the pane handler's fall-through becomes
        // correct and these two keys need handling somewhere else instead.
        let map = Keymap::defaults();
        assert_eq!(
            map.pressed(Scope::Pane, Key::Escape, ModifierType::empty()),
            Some(Action::ClearFilter),
            "Escape reaches a pane as a bound action, so the pane must act on it"
        );
        assert_eq!(
            map.pressed(Scope::Pane, Key::BackSpace, ModifierType::empty()),
            Some(Action::GoUp),
            "Backspace reaches a pane as a bound action, so the pane must act on it"
        );
    }

    #[test]
    fn what_the_screen_saves_is_what_it_loads_back() {
        // The settings screen edits the overrides and reloads, so this is the
        // only path a change takes — and a round trip that lost an entry would
        // silently revert a shortcut on the next launch.
        let (map, _) = Keymap::from_overrides(&overrides(&[
            ("rename", "f4"),
            ("delete", ""),
            ("cancel-all", "ctrl+alt+c"),
        ]));
        let saved = map.to_overrides();
        let (again, report) = Keymap::from_overrides(&saved);
        assert_eq!(again, map);
        assert_eq!(
            again.binding(Action::CancelAll),
            Some(Binding::ctrl(Key::c).with_alt())
        );
        // The one thing still worth saying after a clean round trip.
        assert!(matches!(
            report.problems(),
            [Problem::Unbound {
                action: Action::DeleteSelection
            }]
        ));
    }

    #[test]
    fn nothing_at_its_default_is_written_to_the_file() {
        // A settings file that lists all nineteen shortcuts every save is one
        // where changing a default in a later version changes nothing for
        // anybody who has ever opened the screen.
        let saved = Keymap::defaults().to_overrides();
        assert!(saved.is_empty(), "{saved:?}");
    }

    #[test]
    fn every_action_has_an_id_a_title_and_no_duplicate() {
        // The ids are a file format: two actions sharing one is a file whose
        // meaning depends on iteration order.
        let mut ids: Vec<&str> = Action::ALL.iter().map(|a| a.id()).collect();
        ids.sort_unstable();
        let before = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), before);
        for action in Action::ALL {
            assert_eq!(Action::from_id(action.id()), Some(action));
            assert!(!action.title().is_empty());
        }
    }

    #[test]
    fn every_problem_says_something_a_person_can_act_on() {
        // The report is the whole of "not silent", so an empty or generic
        // sentence is the feature failing quietly.
        let (_, report) = Keymap::from_overrides(&overrides(&[
            ("teleport", "ctrl+t"),
            ("rename", "ctrl+wobble"),
            ("new-folder", "q"),
            ("focus-next", "ctrl+right"),
            ("copy-to-other-pane", "delete"),
            ("go-to-folder", "ctrl+d"),
        ]));
        assert_eq!(report.problems().len(), 6, "{:?}", report.problems());
        for problem in report.problems() {
            let sentence = problem.sentence();
            assert!(sentence.len() > 20, "{sentence}");
            assert!(sentence.ends_with('.'), "{sentence}");
        }
    }
}
