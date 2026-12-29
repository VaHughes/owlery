// SPDX-License-Identifier: GPL-3.0-or-later

//! Asking before replacing something.
//!
//! A transfer stages through `.filepart` and renames into place, so a file that
//! is already at the destination is replaced without a word. User research
//! puts "it never eats their work" at the top of why people stay with clients
//! they otherwise dislike, and this is the one place Owlery could quietly do the
//! opposite.
//!
//! One clash gets three buttons, and the safe one is the default: Skip leaves
//! what is there, Replace overwrites, Cancel does nothing at all.
//!
//! Several clashes get a list with a tick per file, because "replace this one,
//! keep that one" is the answer people actually have and a batch-wide question
//! cannot express it. The ticks start empty, so the dialog still has a safe
//! default and pressing Enter without reading still costs nothing — and the
//! button says which of the two you are about to do rather than a neutral
//! "Continue" that could mean either.
//!
//! Either shape also offers "keep both": the new file arrives under a free name
//! and the old one stays. It is the only answer that loses nothing, so it sits
//! beside the others rather than behind a menu.
//!
//! A checklist is not offered for a single file: a list of one is a worse way
//! of asking the same question.
//!
//! Under the buttons sits one box: remember this answer for every transfer in
//! this direction. Only the three whole-batch answers can be remembered, and
//! `conflict_view` says why and what the box is called; this file only draws
//! it and reports whether it was ticked.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{
    glib, Align, ApplicationWindow, Button, CheckButton, Image, Orientation, ScrolledWindow,
};

use crate::transfer_plan::{continue_label, Conflict};
use crate::window::{shell, text};

/// What the user decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// Transfer only the files that are not already there.
    Skip,
    /// Transfer everything, replacing what is there.
    Replace,
    /// Transfer nothing.
    Cancel,
    /// Transfer everything, giving the clashing ones names that are free.
    KeepBoth,
    /// Replace exactly these destinations and keep the rest.
    Each(BTreeSet<String>),
}

/// Put the question on screen and call `decided` with the answer, and with
/// whether the user asked for it to be remembered.
///
/// Always calls back exactly once, including when the window is closed with the
/// title bar: a caller left waiting for an answer that never comes is a
/// transfer that silently did not happen.
///
/// `remember_label` is the sentence on the remember box, already naming the
/// direction; the second argument to `decided` is only ever true for an answer
/// `conflict_view::remembered_as` accepts, because the box is consulted by
/// those buttons and no other.
pub fn ask(
    parent: &ApplicationWindow,
    conflict: &Conflict,
    clashing: &[(String, String)],
    // What each clash would replace, keyed by destination — see
    // `transfer_plan::comparison_line`. A file with no entry simply gets no
    // line: absence here means we could not compare, and inventing a
    // reassuring one would be the opposite of what this dialog is for.
    comparisons: &std::collections::BTreeMap<String, String>,
    remember_label: &str,
    decided: impl Fn(Choice, bool) + 'static,
) {
    let dialog = crate::dialog::modal(parent, "Already there", 480);

    let card = shell(&["card", "tone-caution"]);

    let band = shell(&["band"]);
    band.set_orientation(Orientation::Horizontal);
    band.set_spacing(15);
    let icon = Image::from_icon_name("dialog-question-symbolic");
    icon.set_valign(Align::Start);
    band.append(&icon);
    let column = shell(&[]);
    column.set_spacing(6);
    column.set_hexpand(true);
    column.append(&text(&conflict.title, &["headline"]));
    column.append(&text(&conflict.detail, &["explanation"]));
    // The single-clash shape has no checklist to hang the comparison under, and
    // it is the shape where the answer matters most: one file, one decision,
    // and until now nothing on screen said which copy was newer.
    if clashing.len() == 1 {
        if let Some(line) = comparisons.get(&clashing[0].1) {
            column.append(&text(line, &["footnote"]));
        }
    }
    band.append(&column);
    card.append(&band);

    let body = shell(&["body"]);
    body.set_spacing(10);
    body.append(&text(&conflict.warning, &["footnote"]));

    // More than one clash: a tick per file, rather than one answer for all of
    // them. `ticks` is empty to begin with, so the default is still "keep
    // everything".
    let ticks: Rc<Vec<(String, CheckButton)>> = Rc::new(if clashing.len() > 1 {
        clashing
            .iter()
            .map(|(_, dest)| {
                let name = dest.rsplit('/').next().unwrap_or(dest);
                let tick = CheckButton::with_label(name);
                // The full path, because two directories in one transfer can
                // hold the same name and the row would otherwise be ambiguous.
                tick.set_tooltip_text(Some(dest));
                (dest.clone(), tick)
            })
            .collect()
    } else {
        Vec::new()
    });

    if !ticks.is_empty() {
        body.append(&text(
            "Tick the ones to replace. Anything left unticked is kept as it is.",
            &["section-label"],
        ));
        let rows = shell(&["conflict-rows"]);
        rows.set_spacing(2);
        for (dest, tick) in ticks.iter() {
            rows.append(tick);
            // Under the tick it belongs to, indented, so the choice and the
            // facts it rests on are one thing to read rather than two.
            if let Some(line) = comparisons.get(dest) {
                let detail = text(&format!("    {line}"), &["footnote"]);
                detail.set_halign(Align::Start);
                detail.set_wrap(true);
                rows.append(&detail);
            }
        }
        let scroller = ScrolledWindow::new();
        scroller.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
        // Tall enough for a handful, capped so forty clashes cannot produce a
        // dialog taller than the screen with its buttons off the bottom.
        scroller.set_max_content_height(240);
        scroller.set_propagate_natural_height(true);
        scroller.add_css_class("panel");
        scroller.set_child(Some(&rows));
        body.append(&scroller);
    }
    // Off by default, like every box in this program that makes something
    // happen without asking next time. Below the list and above the buttons,
    // so it is read after the question and before the answer.
    let remember = CheckButton::with_label(remember_label);
    remember.add_css_class("remember");
    body.append(&remember);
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

    let button = |label: &str, choice: Choice, primary: bool| {
        let b = Button::with_label(label);
        b.set_valign(Align::Center);
        if primary {
            b.add_css_class("suggested");
        }
        if choice == Choice::Replace {
            // The consequential one, styled the way accepting a changed host key
            // is: outlined in danger, never the filled default.
            b.add_css_class("accept");
        }
        let decided = Rc::clone(&decided);
        let answered = Rc::clone(&answered);
        let remember = remember.clone();
        b.connect_clicked(glib::clone!(
            #[weak]
            dialog,
            move |_| {
                if !answered.replace(true) {
                    // The box binds only an answer that can be replayed. Cancel
                    // decided nothing, so a ticked box beside it is ignored rather
                    // than remembered as "cancel every upload".
                    let keep = remember.is_active()
                        && crate::conflict_view::remembered_as(&choice).is_some();
                    decided(choice.clone(), keep);
                }
                dialog.close();
            }
        ));
        b
    };

    footer.append(&button("Cancel", Choice::Cancel, false));
    // Between refusing and overwriting there is a third answer, and it is the
    // one that loses nothing at all: take the new file *and* keep the old, by
    // numbering the new one. Offered in both shapes of this dialog, because it
    // answers the whole question either way.
    footer.append(&button(
        if clashing.len() == 1 {
            "Keep both"
        } else {
            "Keep them all"
        },
        Choice::KeepBoth,
        false,
    ));

    if ticks.is_empty() {
        footer.append(&button("Replace them", Choice::Replace, false));
        // The safe choice holds focus and the default styling: a user who
        // presses Enter without reading gets the outcome that loses nothing.
        let skip = button("Skip existing", Choice::Skip, true);
        skip.connect_map(|b| {
            b.grab_focus();
        });
        footer.append(&skip);
    } else {
        // "Tick all" is a convenience, not a decision — it fills the boxes in
        // front of the user rather than answering for them, so what happens
        // next is still something they pressed a button to confirm.
        let all = Button::with_label("Tick all");
        all.add_css_class("small");
        all.set_valign(Align::Center);
        let t = Rc::clone(&ticks);
        let none_ticked = Rc::new(Cell::new(true));
        let flag = Rc::clone(&none_ticked);
        all.connect_clicked(move |b| {
            let turning_on = flag.get();
            for (_, tick) in t.iter() {
                tick.set_active(turning_on);
            }
            flag.set(!turning_on);
            b.set_label(if turning_on { "Untick all" } else { "Tick all" });
        });
        footer.insert_child_after(&all, None::<&gtk4::Widget>);

        let go = Button::with_label(&continue_label(0));
        go.add_css_class("suggested");
        go.set_valign(Align::Center);
        // The two styles are exclusive, not additive: `suggested` is the filled
        // default and `accept` is the danger outline this window uses for
        // anything that overwrites. Wearing both at once produced a filled
        // button for the destructive case, which is the one rule the host-key
        // alarm and this dialog both exist to keep.
        // Reads back the decision as it changes. A button that said "Continue"
        // throughout would leave the count in the boxes and the consequence in
        // the user's head.
        let t = Rc::downgrade(&ticks);
        let g = go.downgrade();
        let restyle = move || {
            let (Some(t), Some(g)) = (t.upgrade(), g.upgrade()) else {
                return;
            };
            let n = t.iter().filter(|(_, tick)| tick.is_active()).count();
            g.set_label(&continue_label(n));
            if n == 0 {
                g.remove_css_class("accept");
                g.add_css_class("suggested");
            } else {
                g.remove_css_class("suggested");
                g.add_css_class("accept");
            }
        };
        let restyle = Rc::new(restyle);
        for (_, tick) in ticks.iter() {
            let restyle = Rc::clone(&restyle);
            tick.connect_toggled(move |_| restyle());
        }
        let r = Rc::clone(&restyle);
        all.connect_clicked(move |_| r());

        let t = Rc::clone(&ticks);
        let decided = Rc::clone(&decided);
        let answered = Rc::clone(&answered);
        go.connect_clicked(glib::clone!(
            #[weak]
            dialog,
            move |_| {
                let picked: BTreeSet<String> = t
                    .iter()
                    .filter(|(_, tick)| tick.is_active())
                    .map(|(dest, _)| dest.clone())
                    .collect();
                if !answered.replace(true) {
                    // A tick list is an answer about these files; there is nothing
                    // to replay next time, whatever the box says.
                    decided(Choice::Each(picked), false);
                }
                dialog.close();
            }
        ));
        go.connect_map(|b| {
            b.grab_focus();
        });
        footer.append(&go);
    }
    card.append(&footer);

    let d = Rc::clone(&decided);
    let a = Rc::clone(&answered);
    dialog.connect_close_request(move |_| {
        // Closing without choosing is a refusal, and has to be reported: the
        // caller is holding a plan and waiting.
        if !a.replace(true) {
            d(Choice::Cancel, false);
        }
        gtk4::glib::Propagation::Proceed
    });

    dialog.set_child(Some(&card));
    dialog.present();
}
