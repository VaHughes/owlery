// SPDX-License-Identifier: GPL-3.0-or-later

//! Saying, once, that a connection has no encryption on it.
//!
//! The widget half of `owlery_transport::ftp::PlaintextWarning`. Every sentence
//! on it is decided there and unit-tested there; this puts them on screen and
//! decides nothing.
//!
//! It is built on the host-key alarm's rules rather than the conflict dialog's,
//! because it is the same *kind* of question — something about this connection
//! is not safe, and the user is about to decide whether to go anyway:
//!
//! - **The safe answer holds focus and Escape means cancel.** `default_action()`
//!   is `Cancel` and always will be; a warning whose default is "yes" is a
//!   warning that has already been clicked through.
//! - **The proceeding button says what proceeding means**, not "OK". It is the
//!   last thing read before the password goes out in the clear.
//! - **`suggested` and `accept` are exclusive.** Cancel is the filled default;
//!   proceeding is the danger *outline*. A button wearing both comes out filled
//!   for the dangerous case, which is the one rule this dialog and the host-key
//!   alarm both exist to keep.
//!
//! This is one of the three things the palette reserves `danger` for, and it
//! earns it: unlike a comparison mark or a bookmark label, the thing being
//! reported here is that the user's password is about to cross a network in
//! plain text.

use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{Align, ApplicationWindow, Button, Image, Orientation};

use owlery_transport::{PlaintextChoice, PlaintextWarning};

use crate::window::{shell, text};

/// Put the warning on screen and call `decided` with the answer.
///
/// Always calls back exactly once, including when the window is closed from the
/// title bar: a caller left waiting for an answer that never comes is a
/// connection that neither happened nor was refused.
pub fn ask(
    parent: &ApplicationWindow,
    warning: &PlaintextWarning,
    decided: impl Fn(PlaintextChoice) + 'static,
) {
    let dialog = crate::dialog::modal(parent, "Not encrypted", 500);
    let card = shell(&["card", "tone-alarm"]);

    let band = shell(&["band"]);
    band.set_orientation(Orientation::Horizontal);
    band.set_spacing(15);
    let icon = Image::from_icon_name("dialog-warning-symbolic");
    icon.set_valign(Align::Start);
    band.append(&icon);
    let column = shell(&[]);
    column.set_spacing(6);
    column.set_hexpand(true);
    column.append(&text(&warning.headline(), &["headline"]));
    let detail = text(&warning.detail(), &["explanation"]);
    detail.set_wrap(true);
    column.append(&detail);
    band.append(&column);
    card.append(&band);

    let footer = shell(&["footer"]);
    footer.set_orientation(Orientation::Horizontal);
    footer.set_spacing(10);
    let spacer = shell(&[]);
    spacer.set_hexpand(true);
    footer.append(&spacer);

    let decided = Rc::new(decided);
    let answered = Rc::new(std::cell::Cell::new(false));

    let cancel = Button::with_label(warning.cancel_label());
    cancel.set_valign(Align::Center);
    // Filled: it is the default, and the default is not connecting.
    cancel.add_css_class("suggested");
    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| dialog.close());
    }

    let go = Button::with_label(warning.proceed_label());
    go.set_valign(Align::Center);
    // Outlined in the danger colour, never filled — see the module doc.
    go.add_css_class("accept");
    {
        let decided = Rc::clone(&decided);
        let answered = Rc::clone(&answered);
        let dialog = dialog.clone();
        go.connect_clicked(move |_| {
            answered.set(true);
            decided(PlaintextChoice::Proceed);
            dialog.close();
        });
    }
    footer.append(&cancel);
    footer.append(&go);
    card.append(&footer);

    {
        let decided = Rc::clone(&decided);
        let answered = Rc::clone(&answered);
        // Closing without answering is a refusal, not a silence. Same shape as
        // the host-key alarm: the caller is waiting, and the safe answer is the
        // one a closed window should mean.
        dialog.connect_close_request(move |_| {
            if !answered.replace(true) {
                decided(PlaintextChoice::Cancel);
            }
            gtk4::glib::Propagation::Proceed
        });
    }

    dialog.set_child(Some(&card));
    dialog.present();
    // After the widget is in a window: `grab_focus` before that does nothing,
    // silently, and this is the dialog where which button holds the keyboard is
    // the whole safety property.
    cancel.grab_focus();
}
