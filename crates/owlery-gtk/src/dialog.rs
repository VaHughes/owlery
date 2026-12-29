// SPDX-License-Identifier: GPL-3.0-or-later

//! The bits every modal in this window needs, in one place.
//!
//! Two dialogs — the credential prompt and the overwrite question — were
//! building the same window by hand: transient, modal, non-resizable, carrying
//! the application so it does not arrive as a stranger, and closing on Escape
//! because GTK4 windows do not.
//!
//! Extracted after the second one, not before the first. The shared part is
//! exactly the part that has a right answer; what each dialog *asks* stays its
//! own.

use gtk4::prelude::*;
use gtk4::ApplicationWindow;

/// A modal window over `parent`.
///
/// An `ApplicationWindow`, not a plain `Window`: a plain one takes its Wayland
/// app_id from the program name rather than the application id, so the dialog
/// does not group with Owlery in a dock and window rules written for the app do
/// not match it.
#[must_use]
pub fn modal(parent: &ApplicationWindow, title: &str, width: i32) -> ApplicationWindow {
    let mut builder = ApplicationWindow::builder()
        .transient_for(parent)
        .modal(true)
        .resizable(false)
        .title(title)
        .default_width(width);
    if let Some(app) = parent.application() {
        builder = builder.application(&app);
    }
    let dialog = builder.build();
    dialog.add_css_class("owlery");
    close_on_escape(&dialog);
    dialog
}

/// Body actions use the same sizing and focus outline as footer actions.
pub(crate) fn action(label: &str) -> gtk4::Button {
    let button = gtk4::Button::with_label(label);
    button.add_css_class("dialog-action");
    button
}

/// Make Escape close `dialog`.
///
/// GTK4 windows do not do this by themselves, and a dialog that ignores the key
/// everyone tries feels stuck. Closing goes through `close-request`, so whatever
/// a dialog does on close — refusing a prompt, cancelling a transfer — happens
/// for Escape too, without either of them having to remember.
pub fn close_on_escape(dialog: &ApplicationWindow) {
    let keys = gtk4::EventControllerKey::new();
    let d = dialog.clone();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk4::gdk::Key::Escape {
            d.close();
            return gtk4::glib::Propagation::Stop;
        }
        gtk4::glib::Propagation::Proceed
    });
    dialog.add_controller(keys);
}

/// How tall a dialog's scrolling body may be on the screen `parent` is on.
///
/// The monitor's logical height less what surrounds the body: the dialog's
/// footer and padding, and the desktop's own bars. Asked of the screen rather
/// than assumed, because the number that fits at 100% does not fit at 125%,
/// and a dialog taller than the screen has no bottom edge to reach. Falls back
/// to a height that fits any laptop when the surface cannot say.
#[must_use]
pub fn room_for_content(parent: &ApplicationWindow) -> i32 {
    let screen = parent
        .surface()
        .and_then(|surface| WidgetExt::display(parent).monitor_at_surface(&surface))
        .map_or(720, |monitor| monitor.geometry().height());
    (screen - 220).max(320)
}

/// Keep keyboard focus inside the visible part of a scrolling dialog body.
pub(crate) fn follow_focus(dialog: &ApplicationWindow, viewport: &gtk4::Viewport) {
    // There must be only one owner of the adjustment during a focus change.
    viewport.set_scroll_to_focus(false);
    let viewport = viewport.downgrade();
    dialog.connect_focus_widget_notify(move |dialog| {
        // Wait until GTK has finished moving focus. Weak references avoid
        // keeping a closed dialog (and all its controls) alive.
        let dialog = dialog.downgrade();
        let viewport = viewport.clone();
        gtk4::glib::idle_add_local_once(move || {
            let (Some(dialog), Some(viewport)) = (dialog.upgrade(), viewport.upgrade()) else {
                return;
            };
            let Some(mut focus) = GtkWindowExt::focus(&dialog) else {
                return;
            };
            if !focus.is_ancestor(&viewport) {
                return;
            }
            // Internal text is smaller than the outline of its Entry or
            // SpinButton. Reveal the whole control, not only its text cursor.
            while let Some(parent) = focus.parent() {
                if parent.is::<gtk4::Entry>() || parent.is::<gtk4::SpinButton>() {
                    focus = parent;
                } else {
                    break;
                }
            }
            let Some(bounds) = focus.compute_bounds(&viewport) else {
                return;
            };
            let Some(adjustment) = viewport.vadjustment() else {
                return;
            };
            // Bounds are in visible viewport coordinates; adjustments are in
            // content coordinates. GTK supplies logical pixels for both, so
            // wrapping, widget heights and fractional scaling need no guesses.
            let top = adjustment.value() + f64::from(bounds.y());
            let bottom = top + f64::from(bounds.height());
            adjustment.clamp_page(top - 4.0, bottom + 4.0);
        });
    });
}
