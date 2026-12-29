// SPDX-License-Identifier: GPL-3.0-or-later

//! What the window already knows about a file, said out loud.
//!
//! Reached from the pane's right-click menu. It is the one item on that menu
//! that is not a second way to press a key, and it exists because the pane
//! deliberately shows less than it knows: `browse_view` draws no MODIFIED
//! column, on the reasoning that a column blank on half the servers reads as
//! "this file has no date" rather than "we did not look". That argument is
//! about a *column* — thirty rows of mostly-absent values — and it does not
//! apply to one file asked about on purpose. Here there is room to say "the
//! server did not send one" in words.
//!
//! **Nothing here goes to the network.** Every value comes from the listing
//! the pane already has, which is why it can answer instantly and why it can
//! be wrong in exactly one way: if the file changed since the listing, this
//! shows the listing. That is the same staleness the pane itself has, and
//! refreshing is the same key it has always been.
//!
//! The facts and the widgets are split for the reason every `*_view` module in
//! this crate splits them: what the dialog *says* is testable, and a dialog
//! whose wording is only checkable by opening it is a dialog whose wording
//! stops being checked.

use gtk4::prelude::*;
use gtk4::{Align, ApplicationWindow, Orientation};
use owlery_transport::Entry;

use crate::browse_view::{human_size, permission_string};
use crate::window::{shell, text};

/// One labelled line of the dialog.
pub type Fact = (String, String);

/// Everything the dialog will show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    /// What is being described: a filename, or "7 items".
    pub title: String,
    /// Where it is, in full. Kept out of [`Facts::rows`] because it is the one
    /// value long enough to need its own wrapping line.
    pub location: String,
    pub rows: Vec<Fact>,
    /// Shown in the danger colour when present.
    pub warning: Option<String>,
}

/// Describe what is selected.
///
/// `now` is passed in rather than read, so the relative times are testable
/// without waiting for the clock.
#[must_use]
pub fn facts(folder: &str, side: &str, entries: &[Entry], now: i64) -> Facts {
    match entries {
        [] => Facts {
            title: "Nothing selected".to_owned(),
            location: folder.to_owned(),
            rows: vec![("Where".to_owned(), side.to_owned())],
            warning: None,
        },
        [one] => one_file(folder, side, one, now),
        many => several(folder, side, many),
    }
}

fn one_file(folder: &str, side: &str, entry: &Entry, now: i64) -> Facts {
    let mut rows = vec![
        ("Where".to_owned(), side.to_owned()),
        (
            "Kind".to_owned(),
            if entry.is_dir { "Folder" } else { "File" }.to_owned(),
        ),
    ];

    // A directory's own inode size is a number about the filesystem, not about
    // the contents — `browse_view` refuses to draw it for that reason, and
    // this must not undo the decision in a dialog. Ctrl+I is the thing that
    // answers "how big is this folder", and it says so.
    if entry.is_dir {
        rows.push((
            "Size".to_owned(),
            "Not counted — Ctrl+I measures a folder".to_owned(),
        ));
    } else {
        // Both forms. The human one is what the question usually means; the
        // exact one is what a person comparing two copies needs, and rounding
        // is precisely what would hide a difference between them.
        let exact = entry.len;
        rows.push((
            "Size".to_owned(),
            if exact < 1024 {
                human_size(exact)
            } else {
                format!("{} ({exact} bytes)", human_size(exact))
            },
        ));
    }

    rows.push((
        "Permissions".to_owned(),
        match entry.mode {
            Some(mode) => format!(
                "{} ({:04o})",
                permission_string(mode, entry.is_dir),
                mode & 0o7777
            ),
            // Said in words rather than left blank. SFTP makes most attributes
            // optional, so absence is a fact about the server's answer and not
            // a fact about the file.
            None => "The server did not send any".to_owned(),
        },
    ));

    rows.push((
        "Modified".to_owned(),
        match entry.modified {
            Some(at) => modified_text(at, now),
            None => "The server did not send a time".to_owned(),
        },
    ));

    Facts {
        title: entry.name.clone(),
        location: crate::browse_view::child_of(folder, &entry.name),
        rows,
        warning: entry
            .mode
            .is_some_and(|m| m & 0o002 != 0)
            .then(|| "Anyone with an account on that machine can write to this.".to_owned()),
    }
}

fn several(folder: &str, side: &str, entries: &[Entry]) -> Facts {
    let folders = entries.iter().filter(|e| e.is_dir).count();
    let files = entries.len() - folders;
    // Only the files are added up, and the dialog says so rather than
    // presenting a total that quietly omits whatever is inside the folders.
    let bytes: u64 = entries.iter().filter(|e| !e.is_dir).map(|e| e.len).sum();

    let mut rows = vec![("Where".to_owned(), side.to_owned())];
    rows.push((
        "Selected".to_owned(),
        match (files, folders) {
            (f, 0) => format!("{f} {}", plural(f, "file", "files")),
            (0, d) => format!("{d} {}", plural(d, "folder", "folders")),
            (f, d) => format!(
                "{f} {} and {d} {}",
                plural(f, "file", "files"),
                plural(d, "folder", "folders")
            ),
        },
    ));
    if files > 0 {
        rows.push((
            if folders > 0 {
                "Size of the files".to_owned()
            } else {
                "Total size".to_owned()
            },
            format!("{} ({bytes} bytes)", human_size(bytes)),
        ));
    }
    if folders > 0 {
        rows.push((
            "Inside the folders".to_owned(),
            "Not counted — Ctrl+I measures them".to_owned(),
        ));
    }

    Facts {
        title: format!(
            "{} {}",
            entries.len(),
            plural(entries.len(), "item", "items")
        ),
        location: folder.to_owned(),
        rows,
        warning: None,
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 { one } else { many }.to_owned()
}

/// An absolute time and a relative one, because the two answer different
/// questions and a dialog has room for both: "when exactly" and "recently?".
fn modified_text(at: i64, now: i64) -> String {
    let absolute = gtk4::glib::DateTime::from_unix_local(at)
        .and_then(|t| t.format("%-d %b %Y, %H:%M"))
        .map_or_else(|_| at.to_string(), |s| s.to_string());
    // `ago` counts in unsigned seconds from a past instant. A file dated in
    // the future — a bad clock on either end, which is common enough on a NAS
    // — would otherwise be reported as an enormous age.
    if at > now {
        return format!("{absolute} (in the future — check the clocks)");
    }
    let since = crate::history_view::ago(at.unsigned_abs(), now.unsigned_abs());
    format!("{absolute} ({since})")
}

/// Show the dialog.
///
/// Built out of the same `card` / `band` / `body` / `footer` parts every other
/// modal in this window uses, so it inherits their padding, their rules and
/// their type scale rather than arriving with a private idea of what a dialog
/// looks like.
pub fn present(parent: &ApplicationWindow, facts: &Facts) {
    let dialog = crate::dialog::modal(parent, "Properties", 430);

    let card = shell(&["card"]);
    let band = shell(&["band"]);
    band.set_spacing(6);
    band.append(&text(&facts.title, &["headline"]));
    let path = text(&facts.location, &["explanation"]);
    path.set_wrap(true);
    // Selectable, because the reason to open this dialog about a path is
    // usually to put the path somewhere else.
    path.set_selectable(true);
    band.append(&path);
    card.append(&band);

    let body = shell(&["body"]);
    body.set_spacing(8);

    let grid = gtk4::Grid::new();
    grid.set_row_spacing(7);
    grid.set_column_spacing(16);
    for (i, (name, value)) in facts.rows.iter().enumerate() {
        let row = i32::try_from(i).unwrap_or(0);
        let label = text(name, &["properties-label"]);
        label.set_valign(Align::Start);
        grid.attach(&label, 0, row, 1, 1);
        let shown = text(value, &["properties-value"]);
        shown.set_wrap(true);
        shown.set_selectable(true);
        shown.set_hexpand(true);
        grid.attach(&shown, 1, row, 1, 1);
    }
    body.append(&grid);

    if let Some(warning) = &facts.warning {
        // `danger` is the palette's own alarm colour, the one the pane already
        // draws a world-writable mode in. Saying it twice in two colours would
        // be two different degrees of the same warning.
        let note = text(warning, &["footnote", "danger"]);
        note.set_wrap(true);
        body.append(&note);
    }
    card.append(&body);

    let footer = shell(&["footer"]);
    footer.set_orientation(Orientation::Horizontal);
    footer.set_spacing(10);
    let spacer = shell(&[]);
    spacer.set_hexpand(true);
    footer.append(&spacer);
    let close = crate::dialog::action("Close");
    close.add_css_class("suggested");
    close.set_valign(Align::Center);
    let d = dialog.clone();
    close.connect_clicked(move |_| d.close());
    footer.append(&close);
    card.append(&footer);

    dialog.set_child(Some(&card));
    dialog.present();
    close.grab_focus();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(
        name: &str,
        len: u64,
        is_dir: bool,
        mode: Option<u32>,
        modified: Option<i64>,
    ) -> Entry {
        Entry {
            name: name.to_owned(),
            len,
            is_dir,
            mode,
            modified,
        }
    }

    fn value<'a>(facts: &'a Facts, label: &str) -> &'a str {
        facts
            .rows
            .iter()
            .find(|(k, _)| k == label)
            .map(|(_, v)| v.as_str())
            .unwrap_or_else(|| panic!("no {label} row in {facts:?}"))
    }

    #[test]
    fn a_files_size_is_given_exactly_as_well_as_roundly() {
        // Rounding is what would hide the difference between two copies that
        // are nearly the same size, which is the reason somebody opens this.
        let f = facts(
            "/srv",
            "ghost",
            &[entry("clip.mkv", 2_400_000, false, Some(0o644), None)],
            0,
        );
        assert!(value(&f, "Size").contains("2400000 bytes"), "{f:?}");
        assert!(value(&f, "Size").contains("2.3 MB"), "{f:?}");
    }

    #[test]
    fn a_small_file_is_not_given_twice() {
        // Under a kilobyte `human_size` already prints the exact number, so
        // the long form would read "840 B (840 bytes)".
        let f = facts("/srv", "ghost", &[entry("id", 840, false, None, None)], 0);
        assert_eq!(value(&f, "Size"), "840 B");
    }

    #[test]
    fn a_folder_is_not_given_its_inode_size() {
        // The decision `browse_view` made about the SIZE column, held here:
        // a directory's own size is a fact about the filesystem, and printing
        // it invites "this folder is 4 KB".
        let f = facts("/srv", "ghost", &[entry("TV", 4096, true, None, None)], 0);
        assert!(!value(&f, "Size").contains("4096"), "{f:?}");
        assert!(value(&f, "Size").contains("Ctrl+I"), "{f:?}");
    }

    #[test]
    fn absent_attributes_are_said_rather_than_left_blank() {
        // SFTP makes most attributes optional, so "we were not told" is a
        // different statement from "there is none" — and a blank line in a
        // dialog about one file reads as the second.
        let f = facts("/srv", "ghost", &[entry("x", 1, false, None, None)], 0);
        assert!(value(&f, "Permissions").contains("did not send"), "{f:?}");
        assert!(value(&f, "Modified").contains("did not send"), "{f:?}");
    }

    #[test]
    fn a_world_writable_file_is_called_out() {
        let f = facts(
            "/srv",
            "ghost",
            &[entry("x", 1, false, Some(0o777), None)],
            0,
        );
        assert!(f.warning.is_some(), "{f:?}");
        let safe = facts(
            "/srv",
            "ghost",
            &[entry("x", 1, false, Some(0o644), None)],
            0,
        );
        assert!(safe.warning.is_none(), "{safe:?}");
    }

    #[test]
    fn a_future_timestamp_does_not_become_an_enormous_age() {
        // `ago` takes unsigned seconds from a past instant; a NAS with a bad
        // clock hands out dates in the future, and subtracting the wrong way
        // round is how that becomes "584942417355 years ago".
        let f = facts(
            "/srv",
            "ghost",
            &[entry("x", 1, false, None, Some(2_000_000_000))],
            1_000_000_000,
        );
        assert!(value(&f, "Modified").contains("future"), "{f:?}");
    }

    #[test]
    fn several_files_are_counted_and_added_up() {
        let f = facts(
            "/srv",
            "ghost",
            &[
                entry("a", 100, false, None, None),
                entry("b", 200, false, None, None),
            ],
            0,
        );
        assert_eq!(f.title, "2 items");
        assert_eq!(value(&f, "Selected"), "2 files");
        assert!(value(&f, "Total size").contains("300 bytes"), "{f:?}");
    }

    #[test]
    fn a_mixed_selection_does_not_pretend_the_total_covers_the_folders() {
        // The number would otherwise silently omit everything inside them,
        // which is the one way a size in a dialog can be actively misleading.
        let f = facts(
            "/srv",
            "ghost",
            &[
                entry("a", 100, false, None, None),
                entry("TV", 4096, true, None, None),
            ],
            0,
        );
        assert_eq!(value(&f, "Selected"), "1 file and 1 folder");
        assert!(
            f.rows.iter().any(|(k, _)| k == "Size of the files"),
            "{f:?}"
        );
        assert!(
            value(&f, "Inside the folders").contains("Not counted"),
            "{f:?}"
        );
    }

    #[test]
    fn one_of_each_is_singular() {
        let f = facts("/srv", "ghost", &[entry("a", 1, false, None, None)], 0);
        assert_eq!(f.title, "a");
        let two = facts(
            "/srv",
            "ghost",
            &[
                entry("a", 1, false, None, None),
                entry("b", 1, false, None, None),
            ],
            0,
        );
        assert_eq!(two.title, "2 items");
    }
}
