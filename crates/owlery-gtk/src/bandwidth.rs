// SPDX-License-Identifier: GPL-3.0-or-later

use crate::window::{shell, text};
use gtk4::prelude::*;
use gtk4::{ApplicationWindow, Button, CheckButton, Entry, SpinButton};
use owlery_settings::{BandwidthSchedule, Settings};
use std::{cell::RefCell, rc::Rc};

pub fn present(parent: &ApplicationWindow, settings: Rc<RefCell<Settings>>) {
    let dialog = crate::dialog::modal(parent, "Bandwidth schedule", 540);
    let card = shell(&["card", "settings"]);
    let body = shell(&["body"]);
    body.set_spacing(10);
    body.append(&text("Bandwidth schedule", &["headline"]));
    body.append(&text("A daily window in this machine’s local time. Changes apply to active transfers and survive restart. Ordinary per-server limits still apply.", &["explanation"]));
    let initial = settings.borrow().bandwidth_schedule.clone();
    let enabled = CheckButton::with_label("Use a bandwidth schedule");
    enabled.set_active(initial.enabled);
    body.append(&enabled);
    let field = |label: &str, minute: u16| {
        let title = text(label, &["setting"]);
        title.set_xalign(0.0);
        let entry = Entry::new();
        entry.add_css_class("prompt");
        entry.set_text(&format!("{:02}:{:02}", minute / 60, minute % 60));
        title.set_mnemonic_widget(Some(&entry));
        body.append(&title);
        body.append(&entry);
        entry
    };
    let start = field("From (HH:MM)", initial.start_minute);
    let end = field("Until (HH:MM)", initial.end_minute);
    body.append(&text(
        "Maximum KB/s per server during the window (0 adds no limit)",
        &["setting"],
    ));
    let limit = SpinButton::with_range(0.0, 1_000_000.0, 64.0);
    limit.set_value(initial.limit_kb as f64);
    body.append(&limit);
    let outside =
        CheckButton::with_label("Wait outside this window; resume automatically when it opens");
    if let Some(label) = outside.last_child().and_downcast::<gtk4::Label>() {
        label.set_wrap(true);
    }
    outside.set_active(initial.pause_outside);
    body.append(&outside);
    let note = text(&initial.description(), &["footnote"]);
    note.set_xalign(0.0);
    note.set_wrap(true);
    body.append(&note);
    let scroll = gtk4::ScrolledWindow::new();
    scroll.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
    scroll.set_max_content_height((crate::dialog::room_for_content(parent) - 100).max(240));
    scroll.set_propagate_natural_height(true);
    let viewport = gtk4::Viewport::new(None::<&gtk4::Adjustment>, None::<&gtk4::Adjustment>);
    viewport.set_child(Some(&body));
    scroll.set_child(Some(&viewport));
    crate::dialog::follow_focus(&dialog, &viewport);
    card.append(&scroll);
    let footer = shell(&["footer"]);
    let cancel = Button::with_label("Cancel");
    let d = dialog.clone();
    cancel.connect_clicked(move |_| d.close());
    footer.append(&cancel);
    let save = Button::with_label("Save schedule");
    save.add_css_class("suggested");
    save.set_sensitive(!settings.borrow().read_only());
    let d = dialog.clone();
    save.connect_clicked(move |_| {
        let (Some(from), Some(until)) = (parse_time(&start.text()), parse_time(&end.text())) else {
            note.set_text("Enter both times as HH:MM, from 00:00 to 23:59. Nothing has changed.");
            return;
        };
        let schedule = BandwidthSchedule {
            enabled: enabled.is_active(),
            start_minute: from,
            end_minute: until,
            limit_kb: limit.value() as u64,
            pause_outside: outside.is_active(),
        };
        let mut candidate = settings.borrow().clone();
        candidate.bandwidth_schedule = schedule;
        let Some(path) = Settings::path() else {
            note.set_text("Could not find the settings folder.");
            return;
        };
        match candidate.save(&path) {
            Ok(()) => {
                *settings.borrow_mut() = candidate;
                d.close();
            }
            Err(e) => note.set_text(&format!("Could not save the schedule: {e}")),
        }
    });
    footer.append(&save);
    card.append(&footer);
    dialog.set_child(Some(&card));
    dialog.present();
}

fn parse_time(value: &str) -> Option<u16> {
    let (hour, minute) = value.trim().split_once(':')?;
    if hour.len() != 2
        || minute.len() != 2
        || !hour
            .bytes()
            .chain(minute.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let hour: u16 = hour.parse().ok()?;
    let minute: u16 = minute.parse().ok()?;
    (hour < 24 && minute < 60).then_some(hour * 60 + minute)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn time_entry_refuses_ambiguous_and_out_of_range_times() {
        assert_eq!(parse_time("22:30"), Some(1350));
        assert_eq!(parse_time("00:00"), Some(0));
        for bad in ["24:00", "12:60", "9:00", "+1:00", "12:0", "12:00:00"] {
            assert_eq!(parse_time(bad), None);
        }
    }
}
