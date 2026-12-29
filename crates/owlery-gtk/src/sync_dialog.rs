// SPDX-License-Identifier: GPL-3.0-or-later

//! Showing a sync before it happens.
//!
//! The widget half of [`crate::sync`]. Every sentence on it is decided there
//! and unit-tested; this puts them on screen, collects the ticks, and hands
//! back what the user agreed to.
//!
//! It is the same promise as the import dialog and the conflict dialog, made in
//! the place it matters most: **nothing here has happened yet.** The two walks
//! are done, the plan is computed, and the window is holding it — one press of
//! Cancel and the two folders are exactly as they were.
//! That is worth a dialog rather than a progress bar: a sync is
//! the operation in a transfer client with the most ways to eat somebody's
//! work, and the clients people trust are the ones that show the list first.
//!
//! Two of the controls re-plan rather than filter the list. Changing the mode
//! or the exclusions asks [`crate::sync::plan`] again from the same two walks,
//! because the answer really is different — an exclusion does not merely hide a
//! row, it *protects* the file on the destination from a mirror's deletion, and
//! a dialog that dimmed rows instead would be showing a plan that was no longer
//! the one that would run.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{
    Align, ApplicationWindow, Button, CheckButton, Entry, Image, Orientation, ScrolledWindow,
};

use crate::sync::{Act, Mode, Plan, Step, Way};
use crate::transfer_plan::Found;
use crate::window::{shell, text};

/// What the user agreed to.
pub struct Agreed {
    /// The rows they left ticked, in the plan's order — which is the order they
    /// have to run in (`sync::plan` sorts so a folder is made before anything
    /// lands in it and removed after everything inside it has gone).
    pub steps: Vec<Step>,
    pub way: Way,
}

/// Put the plan on screen and call `run` with what was agreed, or not at all.
///
/// Unlike the conflict dialog this does **not** always call back: there is no
/// half-finished operation waiting on an answer, so Cancel and Escape simply
/// leave, and the caller has nothing to clean up. The conflict dialog answers
/// on every path because a transfer is mid-flight behind it; here nothing is.
pub fn ask(
    parent: &ApplicationWindow,
    way: Way,
    source: Vec<Found>,
    destination: Vec<Found>,
    run: impl Fn(Agreed) + 'static,
) {
    let dialog = crate::dialog::modal(parent, "Sync folders", 560);
    let card = shell(&["card", "tone-caution"]);

    let band = shell(&["band"]);
    band.set_orientation(Orientation::Horizontal);
    band.set_spacing(15);
    let icon = Image::from_icon_name("view-refresh-symbolic");
    icon.set_valign(Align::Start);
    band.append(&icon);
    let column = shell(&[]);
    column.set_spacing(6);
    column.set_hexpand(true);
    let headline = text("", &["headline"]);
    headline.set_xalign(0.0);
    headline.set_wrap(true);
    column.append(&headline);
    let explanation = text(
        &format!(
            "Copying from {} to {}. Nothing has happened yet — this is what would.",
            way.source(),
            way.destination()
        ),
        &["explanation"],
    );
    explanation.set_xalign(0.0);
    explanation.set_wrap(true);
    column.append(&explanation);
    band.append(&column);
    card.append(&band);

    let body = shell(&["body"]);
    body.set_spacing(10);

    // --- the two controls that change the answer ---------------------------
    let mirror = CheckButton::with_label(&format!(
        "Delete anything on {} that is not on {}",
        way.destination(),
        way.source()
    ));
    body.append(&mirror);
    let mirror_note = text(
        "Off, this only adds and replaces — nothing on the other side is removed, and \
         everything replaced is kept and can be put back. On, the other side ends up an \
         exact copy.",
        &["footnote"],
    );
    mirror_note.set_wrap(true);
    mirror_note.set_xalign(0.0);
    body.append(&mirror_note);

    let exclude_row = shell(&[]);
    exclude_row.set_orientation(Orientation::Horizontal);
    exclude_row.set_spacing(10);
    let exclude_label = text("Leave out", &["setting"]);
    // The documented gotcha, and it happened again: `text` wraps by default, so
    // a short label beside a widget that wants the width came out as "Leave"
    // over "out" — the same shape as "KB/s" breaking to "KB/" over "s" beside
    // the speed spinner in Settings.
    exclude_label.set_wrap(false);
    exclude_label.set_valign(Align::Center);
    exclude_row.append(&exclude_label);
    let exclude = Entry::new();
    // The documented gotcha: Adwaita's focus ring is attached to the widget,
    // never to the screen, or the next dialog to be written gets blue again.
    exclude.add_css_class("prompt");
    exclude.set_hexpand(true);
    exclude.set_placeholder_text(Some(".git  node_modules  *.log"));
    exclude_row.append(&exclude);
    body.append(&exclude_row);
    let exclude_note = text(
        "Space-separated, like a .gitignore line: a name with no slash in it matches at any \
         depth. Anything left out is also protected from being deleted over there.",
        &["footnote"],
    );
    exclude_note.set_wrap(true);
    exclude_note.set_xalign(0.0);
    body.append(&exclude_note);

    // --- the guard, when it has tripped ------------------------------------
    let guard = text("", &["footnote", "guard"]);
    guard.set_wrap(true);
    guard.set_xalign(0.0);
    guard.set_visible(false);
    body.append(&guard);

    // --- the list ----------------------------------------------------------
    let rows = shell(&["conflict-rows"]);
    rows.set_spacing(2);
    let scroller = ScrolledWindow::new();
    scroller.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
    // Bounded by the monitor this dialog is on. A sync of four thousand files
    // is an ordinary sync, and the natural height of four thousand rows is off
    // the bottom of every screen there is — with the buttons.
    scroller.set_max_content_height((crate::dialog::room_for_content(parent) - 340).max(200));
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
    let cancel = Button::with_label("Cancel");
    footer.append(&cancel);
    let go = Button::with_label("Sync");
    go.add_css_class("suggested");
    footer.append(&go);
    card.append(&footer);

    // The plan and its ticks, rebuilt whenever a control changes.
    let state: Rc<RefCell<(Plan, Vec<CheckButton>)>> = Rc::new(RefCell::new((
        crate::sync::plan(way, Mode::Additive, &source, &destination, &[]),
        Vec::new(),
    )));
    // The same ticks again, reachable from each tick's own handler. A second
    // handle rather than `state`, because a toggle fires while nothing else is
    // borrowing and must not have to reason about whether `redraw` is halfway
    // through writing the pair.
    let live: Rc<RefCell<Vec<CheckButton>>> = Rc::new(RefCell::new(Vec::new()));

    // The two walks, held so `redraw` can re-plan from them — and **released
    // when the dialog closes**, which is the part that is not merely tidiness.
    // A GTK dialog's closures reference the widgets that hold them, so a dialog
    // is a reference cycle by construction and every dialog in this crate is
    // one; what is different here is the size of what rides along. Two walks of
    // up to fifty thousand entries each, kept for the life of the process, once
    // per press of Ctrl+Shift+S.
    let walks: Rc<RefCell<(Vec<Found>, Vec<Found>)>> = Rc::new(RefCell::new((source, destination)));

    let redraw = {
        let state = Rc::clone(&state);
        let live = Rc::clone(&live);
        let walks = Rc::clone(&walks);
        let (rows, headline, guard, go) =
            (rows.clone(), headline.clone(), guard.clone(), go.clone());
        let (mirror, exclude) = (mirror.clone(), exclude.clone());
        Rc::new(move || {
            let patterns: Vec<String> = exclude
                .text()
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            let mode = if mirror.is_active() {
                Mode::Mirror
            } else {
                Mode::Additive
            };
            let (source, destination) = &*walks.borrow();
            let plan = crate::sync::plan(way, mode, source, destination, &patterns);

            while let Some(child) = rows.first_child() {
                rows.remove(&child);
            }
            headline.set_text(&plan.summary());
            match &plan.guard {
                Some(g) => {
                    guard.set_text(&g.to_string());
                    guard.set_visible(true);
                }
                None => guard.set_visible(false),
            }

            let mut ticks = Vec::with_capacity(plan.steps.len());
            for step in &plan.steps {
                let tick = CheckButton::with_label(&row_label(step));
                tick.set_active(step.ticked);
                // Sensitivity follows the *live* ticks, not the defaults.
                // Without this the button is dead in exactly the two places the
                // design most needs it live: the guard's own sentence ends
                // "tick them yourself if you meant it", and on a server that
                // reports no modification times every changed row is
                // `CannotTell` and therefore unticked — so the feature was
                // inert on the servers `CannotTell` was written for.
                let g = go.clone();
                let all = Rc::clone(&live);
                tick.connect_toggled(move |_| {
                    g.set_sensitive(all.borrow().iter().any(CheckButton::is_active));
                });
                // The reason under the tick it belongs to, indented, so the
                // choice and the fact it rests on are one thing to read rather
                // than two — the conflict dialog's shape, for its reason.
                tick.set_tooltip_text(Some(&step.rel));
                rows.append(&tick);
                let detail = text(&format!("    {}", step.why.wording()), &["footnote"]);
                detail.set_halign(Align::Start);
                detail.set_wrap(true);
                rows.append(&detail);
                ticks.push(tick);
            }
            // Listed after the rows, not omitted: a plan that quietly did less
            // than the folders would suggest is the other way to lose someone's
            // trust, so the things that will *not* happen say so and say why.
            if !plan.held.is_empty() {
                rows.append(&text("Not touched:", &["section-label"]));
                for held in &plan.held {
                    let line = text(&format!("{} — {}", held.rel, held.why), &["footnote"]);
                    line.set_halign(Align::Start);
                    line.set_wrap(true);
                    rows.append(&line);
                }
            }
            // A dialog whose confirming button does nothing is worse than one
            // that explains itself; here the headline is already the
            // explanation, so the button simply goes dead.
            go.set_sensitive(ticks.iter().any(CheckButton::is_active));
            *live.borrow_mut() = ticks.clone();
            *state.borrow_mut() = (plan, ticks);
        })
    };
    redraw();

    let r = Rc::clone(&redraw);
    mirror.connect_toggled(move |_| r());
    let r = Rc::clone(&redraw);
    // On every keystroke: the plan is pure and in memory, so re-asking it costs
    // nothing, and a field that only applied on Enter would be a control whose
    // effect the user has to guess at while reading the list it changes.
    exclude.connect_changed(move |_| r());

    // Whatever closed it — the button, Cancel, Escape, the title bar. The
    // widget tree may well outlive this through its own cycles; the megabytes
    // of listing must not.
    let held = Rc::clone(&walks);
    let plan_held = Rc::clone(&state);
    dialog.connect_close_request(move |_| {
        *held.borrow_mut() = (Vec::new(), Vec::new());
        plan_held.borrow_mut().1 = Vec::new();
        gtk4::glib::Propagation::Proceed
    });

    let d = dialog.clone();
    cancel.connect_clicked(move |_| d.close());
    let d = dialog.clone();
    let state = Rc::clone(&state);
    go.connect_clicked(move |_| {
        // Collected, then the borrow dropped, *before* anything that could run
        // other code. Nothing today re-enters `redraw` from `close` or `run` —
        // `run_sync` defers through `spawn_future_local` — but an
        // already-borrowed panic is one signal away, and the fix is one line.
        let steps: Vec<Step> = {
            let (plan, ticks) = &*state.borrow();
            plan.steps
                .iter()
                .zip(ticks.iter())
                .filter(|(_, tick)| tick.is_active())
                .map(|(step, _)| step.clone())
                .collect()
        };
        d.close();
        run(Agreed { steps, way });
    });

    crate::dialog::close_on_escape(&dialog);
    // Cancel holds the focus, like every dialog here whose other button does
    // something: the reflex Enter must not be the one that starts it.
    cancel.grab_focus();
    dialog.set_child(Some(&card));
    dialog.present();
}

/// What one row is called.
///
/// The act first, then the path. A checklist of forty rows is read down its left
/// edge, so the word that says *which kind of thing this is* has to be the one
/// the eye lands on — the path is what distinguishes rows from each other, and
/// the act is what distinguishes a copy from a deletion.
fn row_label(step: &Step) -> String {
    let act = match (step.act, step.is_dir) {
        (Act::Copy, true) => "make",
        (Act::Copy, false) => "copy",
        (Act::Replace, _) => "replace",
        (Act::Delete, true) => "remove folder",
        (Act::Delete, false) => "delete",
    };
    if step.is_dir || step.bytes == 0 {
        format!("{act}  {}", step.rel)
    } else {
        format!(
            "{act}  {}  ({})",
            step.rel,
            crate::browse_view::human_size(step.bytes)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::Why;

    fn step(rel: &str, act: Act, is_dir: bool, bytes: u64) -> Step {
        Step {
            rel: rel.to_owned(),
            is_dir,
            act,
            why: Why::Missing,
            bytes,
            ticked: true,
        }
    }

    #[test]
    fn a_row_leads_with_what_it_would_do() {
        // Forty rows are read down the left edge, and the word that has to be
        // there is the one separating a copy from a deletion.
        assert_eq!(
            row_label(&step("a/b.txt", Act::Copy, false, 2048)),
            "copy  a/b.txt  (2.0 KB)"
        );
        assert_eq!(row_label(&step("a", Act::Copy, true, 0)), "make  a");
        assert_eq!(
            row_label(&step("old.txt", Act::Delete, false, 10)),
            "delete  old.txt  (10 B)"
        );
        assert_eq!(
            row_label(&step("old", Act::Delete, true, 0)),
            "remove folder  old"
        );
        // A file whose side reported no size says nothing about it rather than
        // claiming it is empty — the same rule `browse_view` follows for a
        // listing with no size in it.
        assert_eq!(
            row_label(&step("x.txt", Act::Replace, false, 0)),
            "replace  x.txt"
        );
    }
}
