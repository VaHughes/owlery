// SPDX-License-Identifier: GPL-3.0-or-later

//! Asking before something is destroyed.
//!
//! The conflict dialog asks before a file is *replaced*, and a replacement can
//! be put back. This one asks before a file is deleted, which sometimes cannot
//! be — so it is built on the same rules and one more.
//!
//! - **The safe answer holds focus, and Escape means cancel.** Pressing Enter
//!   without reading costs nothing, which is the property that makes it
//!   acceptable to put a modal in front of someone in a hurry.
//! - **The confirming button says what it will do**, not "OK". It is the last
//!   thing read before an act that cannot be taken back, and it should read
//!   back the size of that act — [`crate::files_view::Confirm::confirm_label`]
//!   is where that sentence is decided and tested.
//! - **`suggested` and `accept` are exclusive.** `suggested` is the filled
//!   default and `accept` is the danger outline; a button wearing both comes
//!   out *filled* for the destructive case, which is the one rule the host-key
//!   alarm and the conflict dialog both exist to keep. Cancel is the filled
//!   default here. Delete is outlined.

use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{Align, ApplicationWindow, Button, Image, Orientation, ScrolledWindow};

use crate::files_view::Confirm;
use crate::window::{shell, text};

/// Put the question on screen and call `decided` with the answer.
///
/// Always calls back exactly once, including when the window is closed with the
/// title bar: a caller left waiting for an answer that never comes is a delete
/// that neither happened nor was refused.
///
/// `losing` is the paths that cannot be put back. They are listed rather than
/// counted, because "3 files cannot be undone" leaves the user guessing which
/// three, and the whole reason to show this dialog is so the guess is not
/// necessary.
pub fn ask(
    parent: &ApplicationWindow,
    confirm: &Confirm,
    losing: &[String],
    decided: impl Fn(bool) + 'static,
) {
    ask_titled(parent, "Delete", confirm, losing, decided);
}

/// The same question under another window title — the vault's removal is
/// asked with the delete dialog's shape and rules, because "gone for good,
/// default is no" is the same question whatever is going.
pub fn ask_titled(
    parent: &ApplicationWindow,
    window_title: &str,
    confirm: &Confirm,
    losing: &[String],
    decided: impl Fn(bool) + 'static,
) {
    let dialog = crate::dialog::modal(parent, window_title, 480);

    // The alarm tone only when something is going for good. `confirm.alarming`
    // decides that, in `files_view`, where it is tested — a delete Owlery can
    // put back is an ordinary question with a safe default, and painting it the
    // same red as the host-key mismatch would spend the alarm colour on the
    // routine case.
    let card = shell(&[
        "card",
        if confirm.alarming {
            "tone-alarm"
        } else {
            "tone-caution"
        },
    ]);

    let band = shell(&["band"]);
    band.set_orientation(Orientation::Horizontal);
    band.set_spacing(15);
    let icon = Image::from_icon_name("dialog-warning-symbolic");
    icon.set_valign(Align::Start);
    band.append(&icon);
    let column = shell(&[]);
    column.set_spacing(6);
    column.set_hexpand(true);
    column.append(&text(&confirm.title, &["headline"]));
    column.append(&text(&confirm.detail, &["explanation"]));
    band.append(&column);
    card.append(&band);

    let body = shell(&["body"]);
    body.set_spacing(10);
    body.append(&text(&confirm.warning, &["footnote"]));

    if !losing.is_empty() {
        body.append(&text("Gone for good:", &["section-label"]));
        let rows = shell(&["conflict-rows"]);
        rows.set_spacing(2);
        for path in losing {
            let row = text(&crate::browse_view::basename(path), &["explanation"]);
            row.set_halign(Align::Start);
            row.set_tooltip_text(Some(path));
            rows.append(&row);
        }
        let scroller = ScrolledWindow::new();
        scroller.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
        // Capped, so a hundred oversized files cannot produce a dialog taller
        // than the screen with its buttons off the bottom.
        scroller.set_max_content_height(180);
        scroller.set_propagate_natural_height(true);
        scroller.add_css_class("panel");
        scroller.set_child(Some(&rows));
        body.append(&scroller);
    }
    card.append(&body);

    let footer = shell(&["footer"]);
    footer.set_orientation(Orientation::Horizontal);
    footer.set_spacing(10);
    let spacer = shell(&[]);
    spacer.set_hexpand(true);
    footer.append(&spacer);

    let decided = Rc::new(decided);
    // Answered exactly once. The close handler below is the safety net for the
    // title bar and Escape, and it must not fire a second answer after a button
    // already gave one.
    let answered = Rc::new(std::cell::Cell::new(false));

    // Mnemonics, so both answers have a keyboard route that does not depend on
    // where Tab happens to land. On a dialog whose safe answer holds the focus,
    // the *destructive* one is otherwise reachable only by tabbing to it, which
    // is an undiscoverable step on the one screen where the user most needs to
    // know exactly what they are about to press. Alt+C cancels, Alt+D deletes.
    //
    // GTK underlines the letter only while Alt is held, so this is a route in
    // rather than a label — it does not advertise itself at rest. That is the
    // platform's behaviour in every GTK application and not worth diverging
    // from, but it does mean the mnemonic is a second way to reach the button
    // and never the only one: the pointer, and Tab, still have to work.
    let cancel = Button::with_mnemonic("_Cancel");
    cancel.set_valign(Align::Center);
    cancel.add_css_class("suggested");
    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| dialog.close());
    }

    let go = Button::with_mnemonic(&mnemonic(&confirm.confirm_label));
    go.set_valign(Align::Center);
    // Outlined in the danger colour, never filled: the two classes are
    // exclusive and wearing both produces a filled destructive default.
    go.add_css_class("accept");
    {
        let decided = Rc::clone(&decided);
        let answered = Rc::clone(&answered);
        let dialog = dialog.clone();
        go.connect_clicked(move |_| {
            if !answered.replace(true) {
                decided(true);
            }
            dialog.close();
        });
    }

    footer.append(&go);
    footer.append(&cancel);
    card.append(&footer);

    dialog.set_child(Some(&card));

    // The safe answer takes focus, and takes it on `map` — `grab_focus` before
    // the widget is in a window does nothing, silently.
    let c = cancel.clone();
    dialog.connect_map(move |_| {
        c.grab_focus();
    });

    // Closing without pressing anything is a refusal, not silence.
    dialog.connect_close_request(move |_| {
        if !answered.replace(true) {
            decided(false);
        }
        gtk4::glib::Propagation::Proceed
    });

    dialog.present();
}

/// Turn a button label into one GTK will read a mnemonic out of.
///
/// The confirming label is decided in `files_view` and changes with the
/// selection — "Delete", "Delete 3 files", "Delete 2 folders" — so the
/// underscore is put on here rather than baked into a sentence that a pure
/// module has no business knowing GTK's markup for. Every one of them starts
/// with "Delete", so the mnemonic is always Alt+D.
///
/// Existing underscores are doubled first. None of these labels has one today,
/// but a label built from a count is a label that will eventually be built from
/// something else, and a stray `_` would silently eat the character after it
/// and move the mnemonic somewhere nobody chose.
fn mnemonic(label: &str) -> String {
    format!("_{}", label.replace('_', "__"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mnemonic_is_always_the_first_letter_of_the_label() {
        // Which is "D", because `files_view` starts every one of these with
        // "Delete". If that ever stops being true this is where it shows.
        assert_eq!(mnemonic("Delete"), "_Delete");
        assert_eq!(mnemonic("Delete 3 files"), "_Delete 3 files");
        assert_eq!(
            mnemonic("Delete 1 file and 2 folders"),
            "_Delete 1 file and 2 folders"
        );
    }

    #[test]
    fn a_literal_underscore_does_not_become_a_mnemonic() {
        // GTK reads `_` as "the next character is the accelerator", so an
        // unescaped one would swallow a letter and move the shortcut to
        // whatever followed it.
        assert_eq!(mnemonic("Delete a_b"), "_Delete a__b");
    }

    #[test]
    fn every_label_files_view_produces_still_starts_with_delete() {
        // The pure module decides the words; this is the seam where a change
        // there would quietly cost the dialog its keyboard shortcut.
        use crate::files_view::{confirm, delete_plan};
        use crate::transfer_plan::Found;

        let limit = 256 * 1024 * 1024;
        for found in [
            vec![Found::file("a")],
            vec![Found::file("a"), Found::file("b")],
            vec![Found::dir("d")],
            vec![Found::dir("d"), Found::file("d/a"), Found::file("d/b")],
        ] {
            let plan = delete_plan("/srv", &found, limit);
            let label = confirm(&plan, "/srv", limit).confirm_label;
            assert!(
                label.starts_with("Delete"),
                "the mnemonic is Alt+D only while this holds: {label:?}"
            );
            assert_eq!(mnemonic(&label), format!("_{label}"));
        }
    }
}
