// SPDX-License-Identifier: GPL-3.0-or-later

//! Asking for a name — to rename something, or to make a folder.
//!
//! One dialog for both, because they ask the same question and enforce the same
//! rule: a name is a name, not a path. What differs is the title and what is
//! already in the box, and neither is worth a second dialog that would drift.
//!
//! The rule itself lives in [`crate::files_view::check_name`], with the
//! sentence explaining each refusal. This module renders that and nothing else
//! — so "a rename cannot move a file to another directory" is a unit test
//! rather than something to try by hand.
//!
//! **Except for Ctrl+G, whose answer is a path and not a name.** The dialog
//! was reused for it and so, silently, was the name rule — which refuses a
//! slash — so "go to folder" could not be given a folder. Found by
//! `scripts/uitest/tabs.sh` typing an absolute path and getting a disabled
//! button. [`Purpose::check`] is where the purposes part ways: a path is judged
//! by `path_bar::resolve` once it is answered, and the box refuses nothing.
//!
//! The confirming button is **disabled until the name is usable**, and the
//! reason appears under the box as you type. A dialog that lets you press OK
//! and then tells you no is one that made you do the work twice.

use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{Align, ApplicationWindow, Button, Entry, Orientation};

use crate::files_view::{check_name, BadName};
use crate::window::{shell, text};

/// What the dialog is for. Decides the wording, and nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Rename,
    NewFolder,
    /// Ctrl+G. Not a name at all — a path — which is why it is a variant here
    /// rather than a second dialog: the box, the escape key, the "in this
    /// directory" line and the single-answer contract are the same, and a
    /// second copy of them would be the one that forgot Escape.
    GoTo,
}

impl Purpose {
    const fn title(self) -> &'static str {
        match self {
            Purpose::Rename => "Rename",
            Purpose::NewFolder => "New folder",
            Purpose::GoTo => "Go to folder",
        }
    }

    const fn action(self) -> &'static str {
        match self {
            Purpose::Rename => "Rename",
            Purpose::NewFolder => "Create",
            Purpose::GoTo => "Go",
        }
    }

    /// Whether the box may be committed with this in it.
    ///
    /// A name is checked as a name. A path is not checked here at all: what
    /// `~`, `..` or an empty box mean is `path_bar::resolve`'s decision, made
    /// and tested there, and an empty answer is how the dialog is dismissed
    /// rather than a mistake.
    pub fn check(self, text: &str, current: &str) -> Result<(), BadName> {
        match self {
            Purpose::Rename | Purpose::NewFolder => check_name(text, current),
            Purpose::GoTo => Ok(()),
        }
    }
}

/// Ask for a name and call `named` with it, or not at all if cancelled.
///
/// `current` is what the thing is called now — empty when making a folder. It
/// pre-fills the box and is what "that is already its name" is checked against.
///
/// `where_at` is the directory this happens in, shown so that the two panes
/// cannot be confused for one another at the moment it matters.
pub fn ask(
    parent: &ApplicationWindow,
    purpose: Purpose,
    current: &str,
    where_at: &str,
    named: impl Fn(String) + 'static,
) {
    let dialog = crate::dialog::modal(parent, purpose.title(), 420);

    let card = shell(&["card"]);
    let band = shell(&["band"]);
    band.set_spacing(6);
    band.append(&text(purpose.title(), &["headline"]));
    band.append(&text(&format!("In {where_at}"), &["explanation"]));
    card.append(&band);

    let body = shell(&["body"]);
    body.set_spacing(8);

    let entry = Entry::new();
    entry.add_css_class("prompt");
    entry.set_text(current);
    entry.set_activates_default(false);
    // The stem, not the extension. Renaming `report.txt` almost always means
    // changing `report`, and selecting the whole thing makes the common case
    // start with retyping `.txt`.
    if let Some(dot) = stem_end(current) {
        entry.select_region(0, dot);
    } else {
        entry.select_region(0, -1);
    }
    body.append(&entry);

    // Always present, so the dialog does not change height as you type — a box
    // that jumps when a message appears is a box that moves the button out from
    // under the pointer.
    let why = text(" ", &["footnote"]);
    why.set_halign(Align::Start);
    body.append(&why);
    card.append(&body);

    let footer = shell(&["footer"]);
    footer.set_orientation(Orientation::Horizontal);
    footer.set_spacing(10);
    let spacer = shell(&[]);
    spacer.set_hexpand(true);
    footer.append(&spacer);

    let cancel = Button::with_label("Cancel");
    cancel.set_valign(Align::Center);
    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| dialog.close());
    }

    let go = Button::with_label(purpose.action());
    go.set_valign(Align::Center);
    go.add_css_class("suggested");

    let named = Rc::new(named);
    let answered = Rc::new(std::cell::Cell::new(false));

    let commit = {
        let entry = entry.clone();
        let named = Rc::clone(&named);
        let answered = Rc::clone(&answered);
        let dialog = dialog.clone();
        let current = current.to_owned();
        move || {
            let name = entry.text().to_string();
            if purpose.check(&name, &current).is_err() {
                return;
            }
            if !answered.replace(true) {
                named(name);
            }
            dialog.close();
        }
    };

    {
        let commit = commit.clone();
        go.connect_clicked(move |_| commit());
    }
    // Enter in the box is the same as pressing the button. `activates_default`
    // is not used: there is no default here, because the confirming button is
    // disabled whenever the name is unusable and a disabled default is a key
    // that does nothing with no explanation.
    {
        let commit = commit.clone();
        entry.connect_activate(move |_| commit());
    }

    footer.append(&cancel);
    footer.append(&go);
    card.append(&footer);

    // Live validation. The button is the only thing that can commit, so
    // disabling it is enough — but the reason still has to be visible, or a
    // dead button is the whole feedback.
    let revalidate = {
        let go = go.clone();
        let why = why.clone();
        let current = current.to_owned();
        move |entry: &Entry| {
            let name = entry.text().to_string();
            match purpose.check(&name, &current) {
                Ok(()) => {
                    go.set_sensitive(true);
                    // A space, not empty: an empty label collapses and the
                    // dialog changes height as you type.
                    why.set_text(" ");
                    why.remove_css_class("error");
                }
                Err(bad) => {
                    go.set_sensitive(false);
                    why.set_text(bad.message());
                    why.add_css_class("error");
                }
            }
        }
    };
    revalidate(&entry);
    entry.connect_changed(revalidate);

    dialog.set_child(Some(&card));

    let e = entry.clone();
    dialog.connect_map(move |_| {
        e.grab_focus();
    });

    dialog.present();
}

/// Where the name stops and the extension begins, for the initial selection.
///
/// `None` when there is nothing to split — a dotfile with no second dot, or a
/// name with no dot at all — in which case the whole thing is selected. The
/// leading dot of `.bashrc` is deliberately not an extension: selecting nothing
/// but the empty string before it would be a rename dialog that appears to have
/// selected nothing.
fn stem_end(name: &str) -> Option<i32> {
    let dot = name.rfind('.')?;
    if dot == 0 {
        return None;
    }
    i32::try_from(name[..dot].chars().count()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_not_refused_for_being_a_path() {
        // The bug: Ctrl+G borrowed the rename rule, which forbids a slash, so
        // the one dialog whose whole answer is a path could not take one.
        assert_eq!(Purpose::GoTo.check("/srv/www", ""), Ok(()));
        assert_eq!(Purpose::GoTo.check("../logs", ""), Ok(()));
        // Empty is dismissal, decided by `resolve`, so the box allows it.
        assert_eq!(Purpose::GoTo.check("", ""), Ok(()));
        // And the rule still holds where it belongs.
        assert!(Purpose::Rename.check("a/b", "x").is_err());
        assert!(Purpose::NewFolder.check("", "").is_err());
    }

    #[test]
    fn the_extension_is_left_out_of_the_initial_selection() {
        // Renaming `report.txt` almost always means changing `report`. Selecting
        // the lot makes the common case begin by retyping `.txt`.
        assert_eq!(stem_end("report.txt"), Some(6));
        assert_eq!(stem_end("archive.tar.gz"), Some(11), "the last dot wins");
    }

    #[test]
    fn a_name_with_nothing_to_split_selects_all_of_itself() {
        assert_eq!(stem_end("Makefile"), None);
        assert_eq!(stem_end(""), None);
        // A dotfile's leading dot is not an extension. Treating it as one would
        // select the empty string and look like nothing was selected at all.
        assert_eq!(stem_end(".bashrc"), None);
    }

    #[test]
    fn the_selection_is_counted_in_characters_not_bytes() {
        // GTK's `select_region` counts characters. Using byte offsets would put
        // the cursor mid-name for anyone whose files are not named in ASCII.
        assert_eq!(stem_end("résumé.pdf"), Some(6));
    }
}
