// SPDX-License-Identifier: GPL-3.0-or-later

//! Showing an import before it happens.
//!
//! The widget half of [`crate::import`]. Every sentence on it is decided there
//! and unit-tested; this puts them on screen and nothing else.
//!
//! It asks *before* writing, because what it writes is the user's `~/.ssh/config`
//! — a file they have very likely edited by hand, that other tools read, and
//! that Owlery has no business changing without showing the diff first. That is
//! the same reasoning as the conflict dialog checking destinations before
//! anything is queued: an operation that reports what it did after doing it is
//! one the user can only undo by hand.
//!
//! The safe answer holds the focus and Escape cancels, per `confirm.rs`. Unlike
//! that one, this is not destructive — it only appends — so the confirming
//! button is the filled default rather than an outlined warning.

use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{Align, ApplicationWindow, Button, Image, Orientation, ScrolledWindow};

use crate::import::Plan;
use crate::window::{shell, text};

/// Put the plan on screen and call `decided(true)` if the user accepts it.
///
/// Always calls back exactly once, including on Escape and the title-bar close,
/// so a caller is never left waiting on an answer that never comes.
pub fn ask(parent: &ApplicationWindow, plans: &[Plan], decided: impl Fn(bool) + 'static) {
    let dialog = crate::dialog::modal(parent, "Import saved sites", 560);
    let card = shell(&["card", "tone-caution"]);

    let total: usize = plans.iter().map(|p| p.add.len()).sum();
    let passwords: usize = plans.iter().map(Plan::passwords_found).sum();

    let band = shell(&["band"]);
    band.set_orientation(Orientation::Horizontal);
    band.set_spacing(15);
    let icon = Image::from_icon_name("document-save-symbolic");
    icon.set_valign(Align::Start);
    band.append(&icon);
    let column = shell(&[]);
    column.set_spacing(6);
    column.set_hexpand(true);
    column.append(&text(&crate::import::headline(plans), &["headline"]));
    // Says where they are going, in the same breath as how many. An import that
    // did not name what it was about to edit would be asking the user to agree
    // to something they cannot check — and since an import can now land in two
    // places, "how many" no longer says where on its own.
    column.append(&text(&crate::import::explanation(plans), &["explanation"]));
    band.append(&column);
    card.append(&band);

    let body = shell(&["body"]);
    body.set_spacing(10);

    if passwords > 0 {
        // Above the list, not below it. It is the one line here about the
        // user's credentials, and the promise it describes is the reason
        // anybody distrusts the client they are leaving.
        let line = if passwords == 1 {
            "One saved password will stay in FileZilla. Owlery will ask for it when needed."
                .to_owned()
        } else {
            format!("{passwords} saved passwords will stay in FileZilla. Owlery will ask for them when needed.")
        };
        body.append(&text(&line, &["footnote"]));
    }

    let rows = shell(&["import-items"]);
    rows.set_spacing(9);
    for plan in plans {
        for planned in &plan.add {
            let row = shell(&[]);
            row.set_spacing(2);
            let name = text(planned.shown_name(), &["import-name"]);
            name.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
            row.append(&name);
            let detail = text(&planned.endpoint(), &["explanation"]);
            detail.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
            row.append(&detail);
            if let Some(key) = &planned.site.key_file {
                if !key.to_lowercase().ends_with(".ppk") {
                    let file = text(&format!("Key file  {key}"), &["explanation"]);
                    file.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
                    row.append(&file);
                }
            }
            // The name the user knew it by, so a slugified alias is still
            // recognisable as the site they had.
            row.set_tooltip_text(Some(&format!(
                "{} — from {}",
                planned.site.name, plan.source
            )));
            rows.append(&row);
            for note in &planned.notes {
                let n = text(&format!("    {note}"), &["footnote"]);
                n.set_halign(Align::Start);
                n.set_wrap(true);
                rows.append(&n);
            }
        }
    }
    // Skipped sites are listed, not counted, for the same reason the delete
    // confirmation names files: "4 skipped" leaves the user wondering which
    // four, and whether the one they actually came for is among them.
    let skipped: Vec<String> = plans
        .iter()
        .flat_map(|p| p.skipped.iter().map(|s| format!("{} — {}", s.name, s.why)))
        .collect();
    if !skipped.is_empty() {
        rows.append(&text("Not imported:", &["section-label"]));
        for line in &skipped {
            let row = text(line, &["footnote"]);
            row.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
            row.set_halign(Align::Start);
            row.set_wrap(true);
            rows.append(&row);
        }
    }

    let scroller = ScrolledWindow::new();
    scroller.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
    // Capped: forty sites must not produce a dialog taller than the screen with
    // its buttons off the bottom.
    scroller.set_max_content_height(260);
    scroller.set_propagate_natural_height(true);
    scroller.add_css_class("panel");
    scroller.set_child(Some(&rows));
    body.append(&scroller);
    card.append(&body);

    let footer = shell(&["footer"]);
    footer.set_orientation(Orientation::Horizontal);
    footer.set_spacing(10);
    let spacer = shell(&[]);
    spacer.set_hexpand(true);
    footer.append(&spacer);

    let decided = Rc::new(decided);
    let answered = Rc::new(std::cell::Cell::new(false));

    let cancel = Button::with_mnemonic("_Cancel");
    cancel.set_valign(Align::Center);
    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| dialog.close());
    }

    let go = Button::with_mnemonic(if total == 1 {
        "_Import site"
    } else {
        "_Import sites"
    });
    go.set_valign(Align::Center);
    // Filled, not outlined: this appends and changes nothing that was there, so
    // it is the ordinary default rather than the danger case the `accept`
    // outline is reserved for.
    go.add_css_class("suggested");
    go.set_sensitive(total > 0);
    {
        let decided = Rc::clone(&decided);
        let answered = Rc::clone(&answered);
        let dialog = dialog.clone();
        go.connect_clicked(move |_| {
            answered.set(true);
            decided(true);
            dialog.close();
        });
    }
    footer.append(&cancel);
    footer.append(&go);
    card.append(&footer);

    {
        let decided = Rc::clone(&decided);
        let answered = Rc::clone(&answered);
        dialog.connect_close_request(move |_| {
            if !answered.replace(true) {
                decided(false);
            }
            gtk4::glib::Propagation::Proceed
        });
    }

    dialog.set_child(Some(&card));
    dialog.present();
    // The safe answer holds focus, and only once the widget is in a window —
    // `grab_focus` before that does nothing, silently.
    cancel.grab_focus();
}
