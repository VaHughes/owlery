// SPDX-License-Identifier: GPL-3.0-or-later

//! Saved places, the folders they are filed in, and the file all of it lives in.
//!
//! A bookmark is a host plus the two directories you were looking at, so
//! returning to a site is one keystroke instead of a connect sheet, two
//! navigations and remembering which of four staging boxes it was.
//!
//! There are two things on top of that, and both are about a sidebar that has
//! stopped being six rows long: **folders**, so forty sites are not one column,
//! and a **label** for the prod/staging/dev distinction, so the row you must not
//! drop onto does not look exactly like the row you meant.
//!
//! No GTK here. What a bookmark is, when two of them are the same place, which
//! folder a row belongs to, what a label is allowed to be painted with, and what
//! happens to a file we cannot read are all decisions, and they are tested as
//! such.

use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

/// One saved place.
///
/// Deliberately still just the place. Where a row is *filed* and how it is
/// *labelled* live on [`Row`], one level out: two people can bookmark the same
/// directory and file it under different folders, and `same_place_as` has to
/// keep meaning "the same directory on the same host" and nothing else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    /// What the user calls it. Shown in the sidebar; theirs to change.
    pub name: String,
    /// The address, exactly as the connect sheet would take it — an `ssh_config`
    /// alias or a `user@host`. Stored verbatim so `ssh_config` stays the source
    /// of truth for how to reach it.
    pub host: String,
    /// Where the remote pane was.
    pub remote: String,
    /// Where the local pane was.
    pub local: String,
}

impl Bookmark {
    /// Two bookmarks are the same place when they point at the same directory
    /// on the same host.
    ///
    /// The local side is deliberately not part of this: opening the same remote
    /// folder from two different local ones is one place you visit two ways,
    /// not two places, and the alternative is a sidebar that slowly fills with
    /// rows that all do the same thing.
    ///
    /// The *folder* is not part of it either, for the same reason it is not part
    /// of the bookmark: filing something under "Clients" does not make it a
    /// second copy of the place, and if it did, dragging a row into a folder
    /// would silently license a duplicate of it outside.
    #[must_use]
    pub fn same_place_as(&self, other: &Bookmark) -> bool {
        self.host == other.host && self.remote == other.remote
    }

    /// A name to offer when saving this place.
    ///
    /// The host plus the last path segment, because a sidebar of six rows all
    /// reading `prod` is no better than no sidebar.
    #[must_use]
    pub fn suggested_name(host: &str, remote: &str) -> String {
        let leaf = remote
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or("");
        if leaf.is_empty() {
            host.to_owned()
        } else {
            format!("{host} · {leaf}")
        }
    }
}

// ---- labels ---------------------------------------------------------------

/// The palette tokens a label is allowed to be painted with.
///
/// This is a closed enum of *token names* rather than a string, and that is the
/// whole design. Invariant #1 says no literal hex leaves
/// `owlery-theme/src/palette.rs`, so a label cannot carry a colour; it carries
/// the name of one. But a name that is merely a `&str` re-opens both holes at
/// once — a typo becomes a CSS declaration GTK drops in silence (the
/// `@text_high` bug), and `"danger"` becomes a colour a *user's* label can wear.
///
/// Invariant #2 exists because the host-key alarm's red must mean exactly one
/// thing. A label reading "Production" in alarm red is that promise spent on
/// something ordinary: the day the key on that host really does change, the row
/// already looked like that. So `danger` and `ok` are not options here — not
/// discouraged, not filtered out at the end, but absent from the type, which is
/// the same way `Semantic` refuses a theme backend. Nothing downstream has to
/// remember the rule because nothing downstream can express breaking it.
///
/// What is left is the themeable set, and there is only one strong colour in it
/// (`accent`, the lantern amber the app already uses for "this is the far
/// side"). Prod gets it; the other two are graded down the text ramp. A richer
/// spread wants new `label_*` tokens in `palette.rs`, which is a palette change
/// and not a sidebar change — [`Label::ink`] is the one line per variant it
/// would touch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ink {
    /// `@accent` — lantern amber, the loudest thing the theme will hand us.
    Accent,
    /// `@text_hi` — primary text weight.
    TextHi,
    /// `@text_mid` — secondary, metadata weight.
    TextMid,
}

impl Ink {
    /// The `@define-color` token name. Checked against what the theme actually
    /// emits by a test, because a token that does not exist fails silently.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Ink::Accent => "accent",
            Ink::TextHi => "text_hi",
            Ink::TextMid => "text_mid",
        }
    }
}

/// What kind of box a saved place is on.
///
/// A closed set, not a free-form colour picker, and the closure is load-bearing
/// twice over: it is what keeps a user's choice inside the palette (see [`Ink`]),
/// and it is what makes the label *mean* something a client can act on. An
/// arbitrary swatch per site tells servers apart only for someone who remembers
/// their own scheme; three named environments read
/// the same on someone else's machine and survive being described out loud.
///
/// Three, and no "other": a label the user can define is a label we cannot paint
/// from a token, and "prod/staging/dev" is the distinction people make.
/// Rows that fit none of them simply have no label, which is the default and
/// costs nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Label {
    Production,
    Staging,
    Development,
}

impl Label {
    /// Every label, in the order a menu should offer them — most dangerous
    /// first, because that is the one people are looking for.
    pub const ALL: [Label; 3] = [Label::Production, Label::Staging, Label::Development];

    /// The value written to the file. Kept separate from [`Label::title`] so
    /// retitling a label in the UI is not a migration.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Label::Production => "production",
            Label::Staging => "staging",
            Label::Development => "development",
        }
    }

    /// Read a label back, forgivingly.
    ///
    /// The bookmarks file is hand-editable user data, so the short forms people
    /// actually type are accepted: someone who wrote `"prod"` meant Production,
    /// and dropping their label on a technicality is the kind of small theft
    /// this module already refuses elsewhere. Anything genuinely unrecognised is
    /// `None` rather than an error — see [`label_or_none`].
    #[must_use]
    pub fn from_id(raw: &str) -> Option<Label> {
        match raw.trim().to_lowercase().as_str() {
            "production" | "prod" => Some(Label::Production),
            "staging" | "stage" => Some(Label::Staging),
            "development" | "dev" => Some(Label::Development),
            _ => None,
        }
    }

    /// The word shown in a menu or a tooltip.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Label::Production => "Production",
            Label::Staging => "Staging",
            Label::Development => "Development",
        }
    }

    /// The chip drawn on the row. Short because it sits beside a name that is
    /// already ellipsized, and upper-case because the shape is doing as much of
    /// the work as the colour is — the sidebar has one strong colour to spend
    /// and three things to tell apart.
    #[must_use]
    pub const fn tag(self) -> &'static str {
        match self {
            Label::Production => "PROD",
            Label::Staging => "STAGE",
            Label::Development => "DEV",
        }
    }

    /// Which palette token paints it. See [`Ink`] for why the answer can never
    /// be `danger`.
    #[must_use]
    pub const fn ink(self) -> Ink {
        match self {
            Label::Production => Ink::Accent,
            Label::Staging => Ink::TextHi,
            Label::Development => Ink::TextMid,
        }
    }

    /// The CSS class the widget half puts on the chip. Named here rather than in
    /// the widget so the class, the token and the word cannot drift apart.
    #[must_use]
    pub const fn css_class(self) -> &'static str {
        match self {
            Label::Production => "bookmark-label-production",
            Label::Staging => "bookmark-label-staging",
            Label::Development => "bookmark-label-development",
        }
    }
}

/// Read `label` without letting an unknown value take the file down with it.
///
/// A plain enum field would make `"label": "canary"` — a value written by a
/// newer Owlery, or by a user guessing — a parse error, and a parse error here
/// is not a lost label: [`Bookmarks::load`] marks the whole file read-only, so
/// the sidebar would come up empty and refuse to save. Downgrading one version
/// must not cost somebody every bookmark they have, so an unrecognised label is
/// no label.
fn label_or_none<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Label>, D::Error> {
    Ok(Option::<String>::deserialize(d)?.and_then(|raw| Label::from_id(&raw)))
}

// ---- rows -----------------------------------------------------------------

/// A bookmark as the sidebar holds it: the place, plus where it is filed and
/// what kind of box it is.
///
/// The place is flattened into the same JSON object it has always been written
/// as, and both new fields are omitted when unset — so a user who never makes a
/// folder gets a file byte-identical to the one this version's predecessor
/// wrote, and an older Owlery can still read a newer one's.
///
/// `Deref` to [`Bookmark`] is deliberate and narrow: a row *is* a place with
/// filing attached, every existing reader wants the place, and the two mutable
/// things — which folder, which label — are reached only through [`Bookmarks`],
/// which is where the rules about folder names live. A public `group` field
/// would let a caller invent a folder that is in no group list, and the sidebar
/// would then draw a row that is in a folder it cannot show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    #[serde(flatten)]
    place: Bookmark,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    #[serde(
        default,
        deserialize_with = "label_or_none",
        skip_serializing_if = "Option::is_none"
    )]
    label: Option<Label>,
}

impl Row {
    /// Validate old and hand-edited entries before exposing them in an
    /// interface. Keep the original data and indices intact for repair.
    #[must_use]
    pub fn address(&self) -> Option<String> {
        owlery_transport::Target {
            host: self.place.host.trim().to_owned(),
            config_file: None,
        }
        .canonical_host()
        .ok()
    }

    /// The place this row points at.
    #[must_use]
    pub fn place(&self) -> &Bookmark {
        &self.place
    }

    /// The folder it is filed in, or `None` for the unfiled section.
    #[must_use]
    pub fn group(&self) -> Option<&str> {
        self.group.as_deref()
    }

    /// Its label, if it has one.
    #[must_use]
    pub fn label(&self) -> Option<Label> {
        self.label
    }
}

impl From<Bookmark> for Row {
    fn from(place: Bookmark) -> Row {
        Row {
            place,
            group: None,
            label: None,
        }
    }
}

impl Deref for Row {
    type Target = Bookmark;

    fn deref(&self) -> &Bookmark {
        &self.place
    }
}

/// One heading's worth of sidebar: the folder, and the rows in it with their
/// real indices.
///
/// This is the render plan, and it is the reason folders are a decision in this
/// module rather than a `GtkTreeListModel` in the widget. What is in a section,
/// what order it is in, and whether an empty one is drawn at all are all things
/// a test can hold; a tree model would make them things only a running desktop
/// could answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section<'a> {
    /// `None` is the unfiled rows, which always come first.
    pub group: Option<&'a str>,
    pub rows: Vec<(usize, &'a Row)>,
}

// ---- the list -------------------------------------------------------------

/// The saved list, in the user's order.
///
/// **Folders are one level deep, and that is a decision, not a stage.** Cyberduck
/// has had an open request for bookmark folders since 2014, which is long enough
/// that the shape is worth arguing about rather than defaulting into. What the
/// people in that thread describe is a sidebar that has outgrown one column —
/// clients, environments, the handful of boxes at work — and one level answers
/// all of it. Nesting answers a case nobody there raised, and charges for it in
/// exactly the places a drag can lose something: a move has to refuse dropping a
/// folder into its own descendant, a row needs a path rather than a name, the
/// expanded/collapsed state becomes persistent state of its own, and every drop
/// target splits into "into this" and "between these". A sidebar is also not a
/// file manager — depth hides rows, and the thing that actually finds one row in
/// two hundred is the filter, which searches every row at every level for free.
///
/// A flat file is also the shape a nested one could read later if that argument
/// ever loses: a folder called "Clients" is a valid path of length one.
///
/// Order is the user's, twice over: `items` is the order rows were arranged in
/// and `groups` is the order the folders sit in. Neither is sorted, ever —
/// alphabetising somebody's sidebar on their behalf is the same theft as
/// renaming their bookmark.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Stored")]
pub struct Bookmarks {
    #[serde(default)]
    items: Vec<Row>,
    /// The folders, in the user's order. Held separately from the rows rather
    /// than derived from them so that a folder the user has just made, and not
    /// yet dragged anything into, still exists — an empty folder that vanishes
    /// on the next save is a folder you cannot fill, because the drop target is
    /// gone before you can drop on it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    groups: Vec<String>,
    /// False when the file on disk could not be read. Never serialised: it is a
    /// fact about this run, not about the list.
    #[serde(skip)]
    read_only: bool,
}

/// The on-disk shape, read through so that older files still load.
///
/// Same pattern, and the same reason, as the daemon's `StoredJob`: a file
/// written before rows could be filed has no `group`, no `label` and no
/// `groups`, and it has to come back as a list of unfiled rows rather than as a
/// parse error. Losing somebody's bookmarks on an upgrade and losing them in a
/// crash are the same event from the user's side.
///
/// It also does the normalising that [`Bookmarks`]'s own methods guarantee but a
/// text editor does not — see [`From<Stored>`](Bookmarks::from).
#[derive(Debug, Deserialize)]
struct Stored {
    #[serde(default)]
    items: Vec<Row>,
    #[serde(default)]
    groups: Vec<String>,
}

impl From<Stored> for Bookmarks {
    fn from(stored: Stored) -> Bookmarks {
        let mut list = Bookmarks {
            items: stored.items,
            groups: Vec::with_capacity(stored.groups.len()),
            read_only: false,
        };
        // Keep the user's folder order, dropping blanks and names that differ
        // only in case: two folders that look identical in the sidebar are one
        // folder as far as anyone reading it is concerned, and leaving both
        // means half the rows land in the one you did not mean.
        for name in stored.groups {
            list.remember_group(&name);
        }
        // A row can name a folder the list does not have — a hand-edited file,
        // or a `groups` array someone tidied. Recovering it is strictly better
        // than the alternatives: dropping the row's folder loses the filing, and
        // keeping a folder nothing lists means a row the sidebar never draws.
        for i in 0..list.items.len() {
            let named = list.items[i].group.clone();
            let canonical = named.as_deref().and_then(|n| list.remember_group(n));
            list.items[i].group = canonical;
        }
        list
    }
}

impl Bookmarks {
    #[must_use]
    pub fn items(&self) -> &[Row] {
        &self.items
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// True when the file could not be parsed, so nothing may be written back.
    ///
    /// See [`Bookmarks::load`] for why that is not the same as an empty list.
    #[must_use]
    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Save a place, or update the one that already points at it.
    ///
    /// Returns the index of the row to select afterwards, which is the point:
    /// bookmarking somewhere you already have saved should take you to the row
    /// you already have, not give you a second one.
    pub fn save_place(&mut self, bookmark: Bookmark) -> usize {
        if let Some(i) = self
            .items
            .iter()
            .position(|r| r.place.same_place_as(&bookmark))
        {
            // Keep the name the user gave it, and the folder and label they
            // filed it under. They chose all three on purpose, and Ctrl+D on a
            // place you already have is not a request to unfile it.
            self.items[i].place.local = bookmark.local;
            return i;
        }
        self.items.push(bookmark.into());
        self.items.len() - 1
    }

    /// Forget a row. Out-of-range is a no-op, not a panic: the index comes from
    /// a widget, and a list that changed under it is ordinary.
    pub fn remove(&mut self, index: usize) -> Option<Row> {
        (index < self.items.len()).then(|| self.items.remove(index))
    }

    /// Rename a row. An empty name is refused — an unnamed row cannot be picked
    /// out of a list, and the user would have to edit the file to fix it.
    pub fn rename(&mut self, index: usize, name: &str) -> bool {
        let name = name.trim();
        if name.is_empty() {
            return false;
        }
        match self.items.get_mut(index) {
            Some(r) => {
                r.place.name = name.to_owned();
                true
            }
            None => false,
        }
    }

    /// Record where the panes ended up, for the row the user is sitting on.
    ///
    /// This is what makes a bookmark a place you return to rather than a place
    /// you once were.
    pub fn remember_folders(&mut self, index: usize, local: &str, remote: &str) -> bool {
        match self.items.get_mut(index) {
            Some(r) if r.place.local != local || r.place.remote != remote => {
                r.place.local = local.to_owned();
                r.place.remote = remote.to_owned();
                true
            }
            _ => false,
        }
    }

    /// Put a label on a row, or take it off. Reports whether anything changed,
    /// so the caller does not rewrite the file for a no-op.
    pub fn set_label(&mut self, index: usize, label: Option<Label>) -> bool {
        match self.items.get_mut(index) {
            Some(r) if r.label != label => {
                r.label = label;
                true
            }
            _ => false,
        }
    }

    /// Rows matching a filter, with their real indices.
    ///
    /// Case-insensitive, and matches the host as well as the name: people
    /// remember `nas` when the row is called "Backups". The folder and the label
    /// are searched for the same reason — typing `prod` should find the boxes
    /// labelled Production, and typing a client's name should find the folder
    /// full of their sites even when no row repeats it.
    #[must_use]
    pub fn matching(&self, filter: &str) -> Vec<(usize, &Row)> {
        let needle = filter.trim().to_lowercase();
        self.items
            .iter()
            .enumerate()
            .filter(|(_, r)| r.address().is_some())
            .filter(|(_, r)| {
                needle.is_empty()
                    || r.place.name.to_lowercase().contains(&needle)
                    || r.place.host.to_lowercase().contains(&needle)
                    || r.group()
                        .is_some_and(|g| g.to_lowercase().contains(&needle))
                    || r.label
                        .is_some_and(|l| l.title().to_lowercase().contains(&needle))
            })
            .collect()
    }

    // ---- folders ----------------------------------------------------------

    /// The folders, in the user's order.
    #[must_use]
    pub fn groups(&self) -> &[String] {
        &self.groups
    }

    /// The sidebar, section by section: the unfiled rows first, then each folder
    /// in the user's order.
    ///
    /// Unfiled first because that is what every existing list becomes on upgrade
    /// — a user who has never made a folder must see exactly the sidebar they
    /// had — and because a heading over rows that are in no folder is a heading
    /// that says nothing.
    ///
    /// An empty folder is drawn when nothing is being filtered, because the user
    /// made it and needs somewhere to drop onto; it is hidden while filtering,
    /// because "no matches" said five times over is worse than said once.
    #[must_use]
    pub fn sections(&self, filter: &str) -> Vec<Section<'_>> {
        let visible = self.matching(filter);
        let filtering = !filter.trim().is_empty();
        let mut out = Vec::with_capacity(self.groups.len() + 1);

        let unfiled: Vec<_> = visible
            .iter()
            .filter(|(_, r)| r.group.is_none())
            .copied()
            .collect();
        if !unfiled.is_empty() {
            out.push(Section {
                group: None,
                rows: unfiled,
            });
        }

        for name in &self.groups {
            let rows: Vec<_> = visible
                .iter()
                .filter(|(_, r)| r.group() == Some(name.as_str()))
                .copied()
                .collect();
            if rows.is_empty() && filtering {
                continue;
            }
            out.push(Section {
                group: Some(name.as_str()),
                rows,
            });
        }
        out
    }

    /// Make a folder, or find the one that is already there. Returns its index,
    /// or `None` for a name that is only whitespace — an unnamed folder is
    /// unclickable and unfixable without a text editor, the same argument as
    /// [`Bookmarks::rename`].
    pub fn create_group(&mut self, name: &str) -> Option<usize> {
        let canonical = self.remember_group(name)?;
        self.groups.iter().position(|g| *g == canonical)
    }

    /// Rename a folder, taking everything in it along.
    ///
    /// Refuses a blank name, and refuses to merge into an existing folder: two
    /// folders becoming one is a bigger act than a rename looks like, and it is
    /// not undoable from the sidebar.
    pub fn rename_group(&mut self, index: usize, name: &str) -> bool {
        let name = name.trim();
        if name.is_empty() || index >= self.groups.len() {
            return false;
        }
        let lowered = name.to_lowercase();
        if self
            .groups
            .iter()
            .enumerate()
            .any(|(i, g)| i != index && g.to_lowercase() == lowered)
        {
            return false;
        }
        let old = std::mem::replace(&mut self.groups[index], name.to_owned());
        for row in &mut self.items {
            if row.group.as_deref() == Some(old.as_str()) {
                row.group = Some(name.to_owned());
            }
        }
        true
    }

    /// Remove a folder. **Everything in it becomes unfiled; nothing is deleted.**
    ///
    /// The alternative — a folder that takes its contents with it — is the one
    /// shape this feature must not have. Every other destructive act in Owlery
    /// keeps a copy of what it removed (invariants #7 and #10), and a sidebar
    /// cannot: there is no snapshot store for a bookmark. So the delete that
    /// cannot be undone is the delete that is not offered. Forgetting a row is
    /// still one keystroke, and it is a keystroke about one row.
    pub fn forget_group(&mut self, index: usize) -> bool {
        if index >= self.groups.len() {
            return false;
        }
        let gone = self.groups.remove(index);
        for row in &mut self.items {
            if row.group.as_deref() == Some(gone.as_str()) {
                row.group = None;
            }
        }
        true
    }

    /// Drag a folder to a new place in the order. Out-of-range is a no-op, for
    /// the same reason [`Bookmarks::remove`] is.
    pub fn move_group(&mut self, from: usize, to: usize) -> bool {
        if from >= self.groups.len() || to >= self.groups.len() || from == to {
            return false;
        }
        let name = self.groups.remove(from);
        self.groups.insert(to, name);
        true
    }

    /// File a row into a folder (or out of one), at the end of it.
    ///
    /// The folder is made if it does not exist yet, because the gesture that
    /// reaches this is "drop onto a name" and refusing it would need an error
    /// message for a case the user cannot see the difference of.
    pub fn set_group(&mut self, index: usize, group: Option<&str>) -> Option<usize> {
        self.move_row(index, group, usize::MAX)
    }

    /// The drag-and-drop primitive: put a row at `position` within `group`,
    /// where `group` of `None` is the unfiled section.
    ///
    /// Returns the row's new index, because the caller is holding the old one
    /// and every index after the move is different. A `position` past the end of
    /// the section means the end of it, which is what dropping below the last
    /// row means and saves every caller a bounds check it would get wrong.
    ///
    /// Order within a section is the order of `items`, not a number stored on a
    /// row. One list to keep consistent rather than two, and no way for a
    /// position to be duplicated or missing — which is how hand-maintained sort
    /// keys fail, silently and only after a restart.
    pub fn move_row(
        &mut self,
        index: usize,
        group: Option<&str>,
        position: usize,
    ) -> Option<usize> {
        if index >= self.items.len() {
            return None;
        }
        let target = match group {
            Some(name) => self.remember_group(name),
            None => None,
        };
        let mut row = self.items.remove(index);
        row.group.clone_from(&target);

        let members: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, r)| r.group == target)
            .map(|(i, _)| i)
            .collect();
        // A section is defined by which rows claim it, not by them being
        // adjacent, so only their order *relative to each other* is the user's
        // choice — everything else about where the row lands is free. Spend that
        // freedom on disturbing as few indices as possible: the sidebar is
        // holding them, and a move that shunts the row to the end of the file
        // renumbers every row after it for no reason anyone can see. Dropping
        // past the last row of a section therefore lands just after it, and
        // filing into an empty section leaves the row where it already was.
        let at = match (members.get(position), members.last()) {
            (Some(&nth), _) => nth,
            (None, Some(&last)) => last + 1,
            (None, None) => index.min(self.items.len()),
        };
        self.items.insert(at, row);
        Some(at)
    }

    /// Canonicalise a folder name, adding it to the list if it is new.
    ///
    /// Comparison is case-insensitive and the *existing* spelling wins, so
    /// dropping a row onto "clients" when the folder is called "Clients" files
    /// it in the folder that is there rather than making a second one nobody can
    /// tell apart.
    fn remember_group(&mut self, name: &str) -> Option<String> {
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        let lowered = name.to_lowercase();
        if let Some(existing) = self.groups.iter().find(|g| g.to_lowercase() == lowered) {
            return Some(existing.clone());
        }
        self.groups.push(name.to_owned());
        Some(name.to_owned())
    }

    // ---- persistence ------------------------------------------------------

    /// Where the list lives: `$XDG_CONFIG_HOME/owlery/bookmarks.json`.
    ///
    /// Config rather than state, because this is the user's own list — the kind
    /// of file people copy to a new machine — not something we derived.
    #[must_use]
    pub fn path() -> Option<PathBuf> {
        directories::ProjectDirs::from("io", "owlery", "owlery")
            .map(|d| d.config_dir().join("bookmarks.json"))
    }

    /// Read the list.
    ///
    /// A missing file is an empty list: a first run is not a failure. A file
    /// that will not parse is an empty list **marked read-only**, and that
    /// distinction is the whole point. This is hand-editable user data; if a
    /// typo made it unreadable, starting empty and then saving over it would
    /// destroy every bookmark they had over a misplaced comma. Better to show
    /// nothing, say so, and leave the file alone for them to fix.
    ///
    /// A file from an older Owlery is not one of those cases and must never
    /// become one — see [`Stored`].
    pub fn load(path: &Path) -> (Self, Option<String>) {
        let body = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return (Self::default(), None),
            Err(e) => {
                return (
                    Self {
                        read_only: true,
                        ..Self::default()
                    },
                    Some(format!("could not read {}: {e}", path.display())),
                )
            }
        };
        match serde_json::from_slice::<Bookmarks>(&body) {
            Ok(list) => (list, None),
            Err(e) => (
                Self {
                    read_only: true,
                    ..Self::default()
                },
                Some(format!("{} is not readable: {e}", path.display())),
            ),
        }
    }

    /// Write the list, or refuse to.
    ///
    /// Temp file, fsync, rename — the same shape as the queue, and for the same
    /// reason: a crash mid-write must leave the old list, never half of a new
    /// one. Refuses outright when the load was read-only, so a parse error can
    /// never turn into data loss on the next keystroke.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::other(
                "refusing to overwrite a bookmarks file that could not be read",
            ));
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        let body = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&body)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bm(name: &str, host: &str, remote: &str) -> Bookmark {
        Bookmark {
            name: name.to_owned(),
            host: host.to_owned(),
            remote: remote.to_owned(),
            local: "/home/a".to_owned(),
        }
    }

    #[test]
    fn invalid_saved_addresses_are_never_sidebar_rows_but_stay_available_for_repair() {
        let mut list = Bookmarks::default();
        list.save_place(bm("Private", "ftps://u:secret@example.org", "/docs"));
        list.save_place(bm("Music", "studio", "/audio"));
        assert_eq!(list.items().len(), 2);
        let sections = list.sections("");
        assert_eq!(sections.len(), 1);
        assert_eq!(names(&sections[0]), ["Music"]);
        assert_eq!(
            sections[0].rows[0].0, 1,
            "selection keeps the original index"
        );
        assert!(list.matching("secret").is_empty());
    }

    /// The names in a section, for readable assertions about order.
    fn names(section: &Section<'_>) -> Vec<String> {
        section
            .rows
            .iter()
            .map(|(_, r)| r.place.name.clone())
            .collect()
    }

    #[test]
    fn saving_the_same_place_twice_does_not_make_two_rows() {
        let mut list = Bookmarks::default();
        assert_eq!(list.save_place(bm("prod", "web-1", "/srv/www")), 0);
        assert_eq!(list.save_place(bm("prod again", "web-1", "/srv/www")), 0);
        assert_eq!(list.items().len(), 1);
    }

    #[test]
    fn saving_over_a_row_keeps_the_name_the_user_chose() {
        // A generated name silently replacing a chosen one is a small theft.
        let mut list = Bookmarks::default();
        list.save_place(bm("The important one", "web-1", "/srv/www"));
        let mut incoming = bm("web-1 · www", "web-1", "/srv/www");
        incoming.local = "/home/b".to_owned();
        list.save_place(incoming);
        assert_eq!(list.items()[0].name, "The important one");
        assert_eq!(list.items()[0].local, "/home/b", "the local side follows");
    }

    #[test]
    fn saving_over_a_row_keeps_the_folder_and_label_it_was_filed_under() {
        // Ctrl+D on a place you already have is a request to update where the
        // panes are, not to unfile the row and drop its PROD chip.
        let mut list = Bookmarks::default();
        list.save_place(bm("prod", "web-1", "/srv/www"));
        list.set_group(0, Some("Clients"));
        list.set_label(0, Some(Label::Production));
        list.save_place(bm("web-1 · www", "web-1", "/srv/www"));
        assert_eq!(list.items()[0].group(), Some("Clients"));
        assert_eq!(list.items()[0].label(), Some(Label::Production));
    }

    #[test]
    fn the_same_remote_from_two_local_folders_is_one_place() {
        let mut list = Bookmarks::default();
        let mut a = bm("a", "web-1", "/srv/www");
        a.local = "/home/one".to_owned();
        let mut b = bm("b", "web-1", "/srv/www");
        b.local = "/home/two".to_owned();
        list.save_place(a);
        list.save_place(b);
        assert_eq!(list.items().len(), 1);
    }

    #[test]
    fn different_folders_on_one_host_are_different_places() {
        let mut list = Bookmarks::default();
        list.save_place(bm("www", "web-1", "/srv/www"));
        list.save_place(bm("logs", "web-1", "/var/log"));
        assert_eq!(list.items().len(), 2);
    }

    #[test]
    fn a_suggested_name_distinguishes_rows_on_one_host() {
        assert_eq!(Bookmark::suggested_name("web-1", "/srv/www"), "web-1 · www");
        assert_eq!(
            Bookmark::suggested_name("web-1", "/srv/www/"),
            "web-1 · www"
        );
        // Nothing to add at the root, so the host alone.
        assert_eq!(Bookmark::suggested_name("web-1", "/"), "web-1");
        assert_eq!(Bookmark::suggested_name("web-1", ""), "web-1");
    }

    #[test]
    fn the_filter_finds_a_row_by_its_host_as_well_as_its_name() {
        let mut list = Bookmarks::default();
        list.save_place(bm("Backups", "homelab-nas", "/pool"));
        list.save_place(bm("Website", "web-1", "/srv/www"));
        assert_eq!(list.matching("NAS").len(), 1, "case-insensitive, by host");
        assert_eq!(list.matching("back").len(), 1, "by name");
        assert_eq!(list.matching("").len(), 2, "empty filter shows everything");
        assert_eq!(list.matching("  ").len(), 2, "so does whitespace");
        assert!(list.matching("zzz").is_empty());
    }

    #[test]
    fn the_filter_finds_a_row_by_its_folder_and_by_its_label() {
        // The reason folders can be deep-ish without hurting: the filter is what
        // finds one row in two hundred, and it has to see the filing too or
        // putting a row in a folder makes it harder to find, not easier.
        let mut list = Bookmarks::default();
        list.save_place(bm("Website", "web-1", "/srv/www"));
        list.set_group(0, Some("Acme Ltd"));
        list.set_label(0, Some(Label::Production));
        list.save_place(bm("Backups", "nas", "/pool"));
        assert_eq!(list.matching("acme").len(), 1, "by folder");
        assert_eq!(list.matching("PRODUC").len(), 1, "by label");
    }

    #[test]
    fn the_filter_reports_real_indices_not_filtered_ones() {
        // The sidebar acts on what it reports, so a filtered row that removes
        // the wrong bookmark is the bug this guards.
        let mut list = Bookmarks::default();
        list.save_place(bm("one", "a", "/1"));
        list.save_place(bm("two", "b", "/2"));
        list.save_place(bm("three", "c", "/3"));
        let found = list.matching("three");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, 2);
    }

    #[test]
    fn a_row_cannot_be_renamed_to_nothing() {
        let mut list = Bookmarks::default();
        list.save_place(bm("prod", "web-1", "/srv"));
        assert!(!list.rename(0, "   "));
        assert_eq!(list.items()[0].name, "prod");
        assert!(list.rename(0, "  staging  "), "and it is trimmed");
        assert_eq!(list.items()[0].name, "staging");
    }

    #[test]
    fn acting_on_a_row_that_is_gone_does_nothing() {
        // Indices come from a widget; a list that changed underneath is normal.
        let mut list = Bookmarks::default();
        assert!(list.remove(3).is_none());
        assert!(!list.rename(3, "x"));
        assert!(!list.remember_folders(3, "/a", "/b"));
        assert!(!list.set_label(3, Some(Label::Staging)));
        assert!(list.move_row(3, Some("Clients"), 0).is_none());
        assert!(!list.rename_group(3, "x"));
        assert!(!list.forget_group(3));
        assert!(!list.move_group(3, 0));
    }

    #[test]
    fn remembering_folders_reports_whether_anything_changed() {
        // The caller saves to disk on a change, so "nothing moved" must not
        // rewrite the file on every navigation.
        let mut list = Bookmarks::default();
        list.save_place(bm("prod", "web-1", "/srv"));
        assert!(list.remember_folders(0, "/home/b", "/srv/www"));
        assert!(!list.remember_folders(0, "/home/b", "/srv/www"));
        assert_eq!(list.items()[0].remote, "/srv/www");
        // Same rule for a label: re-applying the one already there is not a
        // change, and a file rewritten on every menu press is a file rewritten
        // while the previous write is still landing.
        assert!(list.set_label(0, Some(Label::Staging)));
        assert!(!list.set_label(0, Some(Label::Staging)));
    }

    // ---- labels -----------------------------------------------------------

    #[test]
    fn no_label_can_wear_the_colour_the_host_key_alarm_wears() {
        // Invariant #2 as a test rather than a memo. The type makes `danger`
        // unrepresentable, so this fails only if someone widens `Ink` — which is
        // exactly the change that needs stopping, because the alarm's red means
        // one thing and a row labelled Production is not it.
        for label in Label::ALL {
            let token = label.ink().token();
            assert_ne!(token, "danger", "{label:?}");
            assert_ne!(token, "ok", "{label:?}");
        }
    }

    #[test]
    fn a_label_survives_the_round_trip_through_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bookmarks.json");
        let mut list = Bookmarks::default();
        list.save_place(bm("prod", "web-1", "/srv"));
        list.set_label(0, Some(Label::Production));
        list.save(&path).expect("save");

        let (back, err) = Bookmarks::load(&path);
        assert!(err.is_none());
        assert_eq!(back.items()[0].label(), Some(Label::Production));
    }

    #[test]
    fn a_label_this_version_does_not_know_is_no_label_and_not_a_broken_file() {
        // The bug: a plain enum field turns `"label": "canary"` into a parse
        // error, `load` marks the whole file read-only, and one downgrade or one
        // guessed word costs the user every bookmark they have.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bookmarks.json");
        std::fs::write(
            &path,
            br#"{"items":[{"name":"prod","host":"web-1","remote":"/srv","local":"/home/a","label":"canary"}]}"#,
        )
        .expect("write");

        let (list, err) = Bookmarks::load(&path);
        assert!(err.is_none(), "not an error");
        assert!(!list.read_only(), "and the file stays writable");
        assert_eq!(list.items().len(), 1, "the bookmark is still here");
        assert_eq!(list.items()[0].label(), None);
    }

    #[test]
    fn a_hand_written_short_label_is_taken_at_its_word() {
        // This file is meant to be editable. Someone who typed "prod" said what
        // they meant, and dropping it on a technicality is theft of the same
        // small kind as overwriting a chosen name.
        assert_eq!(Label::from_id("prod"), Some(Label::Production));
        assert_eq!(Label::from_id(" DEV "), Some(Label::Development));
        assert_eq!(Label::from_id("stage"), Some(Label::Staging));
        assert_eq!(Label::from_id("scarlet"), None);
        for label in Label::ALL {
            assert_eq!(Label::from_id(label.id()), Some(label), "{label:?}");
        }
    }

    // ---- folders ----------------------------------------------------------

    #[test]
    fn two_folders_that_look_the_same_are_one_folder() {
        // A sidebar showing "Clients" twice is a sidebar where half the rows are
        // in the one you did not mean, and nothing on screen says which.
        let mut list = Bookmarks::default();
        list.save_place(bm("a", "a", "/1"));
        list.save_place(bm("b", "b", "/2"));
        list.set_group(0, Some("Clients"));
        list.set_group(1, Some("  clients  "));
        assert_eq!(list.groups(), ["Clients"], "the existing spelling wins");
        assert_eq!(list.items()[0].group(), Some("Clients"));
        assert_eq!(list.items()[1].group(), Some("Clients"));
    }

    #[test]
    fn a_folder_with_no_name_is_refused() {
        let mut list = Bookmarks::default();
        assert!(list.create_group("   ").is_none());
        assert!(list.groups().is_empty());
        assert_eq!(list.create_group(" Clients "), Some(0), "and it is trimmed");
        assert_eq!(list.create_group("Clients"), Some(0), "not a second one");
        assert_eq!(list.groups(), ["Clients"]);
    }

    #[test]
    fn an_empty_folder_stays_until_the_user_removes_it() {
        // Derived from the rows instead, a folder you have just made vanishes on
        // the next save — so the drop target is gone before you can drop on it.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bookmarks.json");
        let mut list = Bookmarks::default();
        list.create_group("Clients");
        list.save(&path).expect("save");

        let (back, _) = Bookmarks::load(&path);
        assert_eq!(back.groups(), ["Clients"]);
        assert_eq!(back.sections("").len(), 1, "and it is drawn, empty");
    }

    #[test]
    fn forgetting_a_folder_does_not_forget_what_was_in_it() {
        // The one shape this feature must not have. Everything else destructive
        // in Owlery keeps a copy of what it removed; a sidebar has no snapshot
        // store, so the unrecoverable delete is simply not offered.
        let mut list = Bookmarks::default();
        list.save_place(bm("one", "a", "/1"));
        list.save_place(bm("two", "b", "/2"));
        list.set_group(0, Some("Clients"));
        list.set_group(1, Some("Clients"));

        assert!(list.forget_group(0));
        assert_eq!(list.items().len(), 2, "both bookmarks survive");
        assert!(list.groups().is_empty());
        assert!(list.items().iter().all(|r| r.group().is_none()));
        assert_eq!(names(&list.sections("")[0]), ["one", "two"]);
    }

    #[test]
    fn renaming_a_folder_takes_everything_in_it_along() {
        let mut list = Bookmarks::default();
        list.save_place(bm("one", "a", "/1"));
        list.set_group(0, Some("Clients"));
        assert!(list.rename_group(0, " Acme Ltd "));
        assert_eq!(list.groups(), ["Acme Ltd"]);
        assert_eq!(
            list.items()[0].group(),
            Some("Acme Ltd"),
            "a row left behind is a row in a folder nothing draws"
        );
    }

    #[test]
    fn a_folder_cannot_be_renamed_onto_another_one() {
        // Merging two folders is a bigger act than a rename looks like, and
        // nothing in the sidebar can put it back.
        let mut list = Bookmarks::default();
        list.create_group("Clients");
        list.create_group("Personal");
        assert!(!list.rename_group(1, "clients"));
        assert!(!list.rename_group(1, "  "));
        assert_eq!(list.groups(), ["Clients", "Personal"]);
        assert!(list.rename_group(1, "Personal"), "itself is fine");
    }

    #[test]
    fn moving_a_folder_reorders_the_sidebar_and_nothing_else() {
        let mut list = Bookmarks::default();
        list.save_place(bm("one", "a", "/1"));
        list.create_group("Clients");
        list.create_group("Personal");
        list.set_group(0, Some("Personal"));
        assert!(list.move_group(1, 0));
        assert_eq!(list.groups(), ["Personal", "Clients"]);
        assert_eq!(list.items()[0].group(), Some("Personal"));
        assert!(!list.move_group(0, 0), "a move to where it already is");
    }

    #[test]
    fn unfiled_rows_come_first_and_folders_follow_in_the_users_order() {
        // Upgrade behaviour, stated as an ordering rule: every existing list is
        // entirely unfiled, so it has to come back looking exactly as it did.
        let mut list = Bookmarks::default();
        list.save_place(bm("loose", "a", "/1"));
        list.save_place(bm("filed", "b", "/2"));
        list.set_group(1, Some("Clients"));

        let sections = list.sections("");
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].group, None);
        assert_eq!(names(&sections[0]), ["loose"]);
        assert_eq!(sections[1].group, Some("Clients"));
        assert_eq!(names(&sections[1]), ["filed"]);
    }

    #[test]
    fn a_filtered_sidebar_hides_the_folders_with_nothing_in_them() {
        // "No matches" printed once beats it printed under every heading.
        let mut list = Bookmarks::default();
        list.save_place(bm("Website", "web-1", "/srv"));
        list.set_group(0, Some("Acme Ltd"));
        list.create_group("Empty");

        assert_eq!(list.sections("").len(), 2, "both drawn unfiltered");
        let filtered = list.sections("website");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].group, Some("Acme Ltd"));
    }

    #[test]
    fn a_section_reports_real_indices_so_a_drop_acts_on_the_row_it_drew() {
        // Same bug as the filter's, one level up: a section that renumbers its
        // rows makes every drag act on somebody else's bookmark.
        let mut list = Bookmarks::default();
        list.save_place(bm("one", "a", "/1"));
        list.save_place(bm("two", "b", "/2"));
        list.save_place(bm("three", "c", "/3"));
        list.set_group(1, Some("Clients"));

        let sections = list.sections("");
        assert_eq!(sections[1].rows[0].0, 1);
        assert_eq!(sections[0].rows[1].0, 2, "and the unfiled ones too");
    }

    // ---- ordering ---------------------------------------------------------

    #[test]
    fn a_row_dropped_into_a_folder_lands_where_it_was_dropped() {
        let mut list = Bookmarks::default();
        for n in ["a", "b", "c"] {
            let i = list.save_place(bm(n, n, &format!("/{n}")));
            list.set_group(i, Some("Clients"));
        }
        assert_eq!(names(&list.sections("")[0]), ["a", "b", "c"]);

        // Drag "c" to the top of its own folder.
        let moved = list.move_row(2, Some("Clients"), 0).expect("moved");
        assert_eq!(moved, 0);
        assert_eq!(names(&list.sections("")[0]), ["c", "a", "b"]);

        // And past the end, which is what dropping below the last row means.
        list.move_row(0, Some("Clients"), 99).expect("moved");
        assert_eq!(names(&list.sections("")[0]), ["a", "b", "c"]);
    }

    #[test]
    fn filing_a_row_does_not_renumber_the_rows_around_it() {
        // Found by writing this module's own tests: an earlier draft appended
        // the moved row to the end of the list, so filing the first of three
        // rows shifted the other two up and the caller's next index — held by
        // the sidebar, one gesture behind — acted on somebody else's bookmark.
        let mut list = Bookmarks::default();
        list.save_place(bm("one", "a", "/1"));
        list.save_place(bm("two", "b", "/2"));
        list.save_place(bm("three", "c", "/3"));

        assert_eq!(list.set_group(1, Some("Clients")), Some(1));
        assert_eq!(list.items()[0].name, "one");
        assert_eq!(list.items()[2].name, "three");
    }

    #[test]
    fn a_row_moved_between_folders_keeps_the_order_of_the_ones_it_left() {
        // Sections are defined by what claims them, not by being contiguous in
        // the file, so a move out of the middle of one must not shuffle it.
        let mut list = Bookmarks::default();
        for n in ["a", "b", "c"] {
            let i = list.save_place(bm(n, n, &format!("/{n}")));
            list.set_group(i, Some("Clients"));
        }
        list.move_row(1, Some("Personal"), 0).expect("moved");

        let sections = list.sections("");
        assert_eq!(sections[0].group, Some("Clients"));
        assert_eq!(names(&sections[0]), ["a", "c"]);
        assert_eq!(sections[1].group, Some("Personal"));
        assert_eq!(names(&sections[1]), ["b"]);
    }

    #[test]
    fn a_row_dragged_out_of_a_folder_becomes_unfiled() {
        let mut list = Bookmarks::default();
        list.save_place(bm("one", "a", "/1"));
        list.set_group(0, Some("Clients"));
        list.move_row(0, None, 0).expect("moved");
        assert_eq!(list.items()[0].group(), None);
        assert_eq!(
            list.groups(),
            ["Clients"],
            "the folder stays; emptying is not deleting"
        );
    }

    #[test]
    fn the_order_the_user_dragged_things_into_survives_a_restart() {
        // The whole point of a hand-arranged sidebar. Order lives in the list
        // itself rather than in a sort key on each row, because two lists to
        // keep consistent is how a position ends up duplicated or missing —
        // and only after a restart, which is the worst time to find out.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bookmarks.json");
        let mut list = Bookmarks::default();
        for n in ["a", "b", "c"] {
            let i = list.save_place(bm(n, n, &format!("/{n}")));
            list.set_group(i, Some("Clients"));
        }
        list.create_group("Personal");
        list.move_row(2, Some("Clients"), 0).expect("moved");
        list.move_group(1, 0);
        list.save(&path).expect("save");

        let (back, err) = Bookmarks::load(&path);
        assert!(err.is_none());
        assert_eq!(back.groups(), ["Personal", "Clients"]);
        let sections = back.sections("");
        assert_eq!(sections[0].group, Some("Personal"));
        assert_eq!(sections[1].group, Some("Clients"));
        assert_eq!(names(&sections[1]), ["c", "a", "b"]);
    }

    // ---- persistence ------------------------------------------------------

    #[test]
    fn a_missing_file_is_a_first_run_and_a_broken_one_is_not() {
        let dir = tempfile::tempdir().expect("tempdir");

        let (fresh, err) = Bookmarks::load(&dir.path().join("nothing-here.json"));
        assert!(fresh.is_empty() && err.is_none() && !fresh.read_only());

        let broken = dir.path().join("broken.json");
        std::fs::write(&broken, b"{ this is not json").expect("write");
        let (list, err) = Bookmarks::load(&broken);
        assert!(list.is_empty());
        assert!(err.is_some(), "the user has to be told");
        assert!(list.read_only(), "and nothing may be written back");
    }

    #[test]
    fn an_unreadable_file_is_never_overwritten() {
        // The failure this prevents: a typo in a hand-edited file becomes an
        // empty list, and the next keystroke saves it over every bookmark.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bookmarks.json");
        std::fs::write(&path, b"{ oops").expect("write");

        let (mut list, _) = Bookmarks::load(&path);
        list.save_place(bm("new", "web-1", "/srv"));
        assert!(list.save(&path).is_err());
        assert_eq!(std::fs::read(&path).expect("still there"), b"{ oops");
    }

    #[test]
    fn a_saved_list_comes_back_the_same_and_in_the_same_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bookmarks.json");
        let mut list = Bookmarks::default();
        // Insertion order, not sorted: it is the user's order, and dragging is
        // the only thing that changes it.
        list.save_place(bm("zeta", "z", "/z"));
        list.save_place(bm("alpha", "a", "/a"));
        list.save(&path).expect("save");

        let (back, err) = Bookmarks::load(&path);
        assert!(err.is_none());
        assert_eq!(back.items(), list.items());
        assert_eq!(back.items()[0].name, "zeta");
    }

    #[test]
    fn a_file_written_before_folders_existed_still_loads() {
        // The upgrade case, written out literally rather than round-tripped,
        // because a round trip only ever proves this version agrees with itself.
        // A user's bookmarks disappearing on upgrade is the same event as losing
        // them in a crash.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bookmarks.json");
        std::fs::write(
            &path,
            br#"{
  "items": [
    {
      "name": "zeta",
      "host": "z",
      "remote": "/z",
      "local": "/home/a"
    },
    {
      "name": "alpha",
      "host": "a",
      "remote": "/a",
      "local": "/home/a"
    }
  ]
}"#,
        )
        .expect("write");

        let (back, err) = Bookmarks::load(&path);
        assert!(err.is_none(), "{err:?}");
        assert!(!back.read_only());
        assert_eq!(back.items().len(), 2);
        assert_eq!(back.items()[0].name, "zeta", "and in the order it was in");
        assert_eq!(back.items()[1].host, "a");
        assert!(back.groups().is_empty());
        assert!(back.items().iter().all(|r| r.group().is_none()));
        assert!(back.items().iter().all(|r| r.label().is_none()));
        assert_eq!(back.sections("")[0].group, None, "all of it unfiled");
    }

    #[test]
    fn a_list_with_no_folders_is_written_exactly_as_it_always_was() {
        // The other half of the compatibility promise, and the cheaper half to
        // lose: an upgrade that rewrites every file with `"group": null` cannot
        // be read by the version the user just came from, so a downgrade — or a
        // config directory shared between two machines — loses the lot.
        let mut list = Bookmarks::default();
        list.save_place(bm("zeta", "z", "/z"));
        let written = serde_json::to_string_pretty(&list).expect("serialize");
        assert_eq!(
            written,
            r#"{
  "items": [
    {
      "name": "zeta",
      "host": "z",
      "remote": "/z",
      "local": "/home/a"
    }
  ]
}"#
        );
    }

    #[test]
    fn a_folder_only_a_bookmark_mentions_is_recovered() {
        // Hand-edited files are expected here. A row naming a folder that the
        // `groups` list does not have would otherwise be drawn nowhere: the
        // sidebar has no section for it, so the bookmark is simply absent.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bookmarks.json");
        std::fs::write(
            &path,
            br#"{"items":[{"name":"one","host":"a","remote":"/1","local":"/h","group":"Clients"}]}"#,
        )
        .expect("write");

        let (back, err) = Bookmarks::load(&path);
        assert!(err.is_none());
        assert_eq!(back.groups(), ["Clients"]);
        assert_eq!(back.sections("").len(), 1);
        assert_eq!(names(&back.sections("")[0]), ["one"]);
    }

    #[test]
    fn a_hand_edited_file_cannot_produce_two_folders_with_one_name() {
        // Normalising on load and not only on the methods, for the same reason
        // the daemon's `StoredJob` normalises: the file is not only ever written
        // by us.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bookmarks.json");
        std::fs::write(
            &path,
            br#"{"items":[{"name":"one","host":"a","remote":"/1","local":"/h","group":"clients"}],
                "groups":["Clients","  ","clients",""]}"#,
        )
        .expect("write");

        let (back, err) = Bookmarks::load(&path);
        assert!(err.is_none());
        assert_eq!(back.groups(), ["Clients"]);
        assert_eq!(
            back.items()[0].group(),
            Some("Clients"),
            "the row is pulled onto the spelling that survived"
        );
    }
}
