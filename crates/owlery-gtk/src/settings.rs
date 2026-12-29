// SPDX-License-Identifier: GPL-3.0-or-later

//! The settings screen.
//!
//! Three things that were defaults with no visible control. Two of them are
//! promises about the user's own machine — whether a password may be written to
//! the keyring, and how much of a file Owlery will keep before replacing it —
//! and a promise nobody can see or change is one they have to take on trust,
//! which is the opposite of what this program is for.
//!
//! Every control applies and saves the moment it is touched. There is no OK and
//! no Cancel: a settings dialog with a Cancel button makes a user wonder which
//! of the things they just did have happened yet, and none of these is
//! expensive enough to need staging.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{Align, ApplicationWindow, Button, CheckButton, Entry, Orientation, SpinButton};
use tokio::runtime::Handle;

use owlery_settings::{ConflictDefault, Settings, Theme};

use crate::window::{shell, text};

/// Put the settings on screen.
pub fn present(parent: &ApplicationWindow, rt: &Handle) {
    let dialog = crate::dialog::modal(parent, "Settings", 520);

    let (loaded, problem) = match Settings::path() {
        Some(path) => Settings::load(&path),
        None => (Settings::default(), None),
    };
    let settings = Rc::new(RefCell::new(loaded));

    let card = shell(&["card", "settings"]);
    let body = shell(&["body"]);
    body.set_spacing(18);

    if let Some(problem) = problem {
        // Said plainly, and the controls below are still usable — they simply
        // will not save. Silently showing defaults over a file the user has
        // hand-edited into a syntax error would be the worse half of a lie.
        let warning = text(
            &format!(
                "{problem}\n\nNothing here will be saved until that file is fixed or removed."
            ),
            &["error"],
        );
        warning.set_wrap(true);
        warning.set_xalign(0.0);
        body.append(&warning);
    }

    // --- theme -------------------------------------------------------------
    body.append(&text("APPEARANCE", &["section-label"]));
    let themes = shell(&[]);
    themes.set_spacing(4);
    let mut group: Option<CheckButton> = None;
    for choice in Theme::ALL {
        let button = CheckButton::with_label(choice.label());
        if let Some(first) = &group {
            button.set_group(Some(first));
        } else {
            group = Some(button.clone());
        }
        button.set_active(settings.borrow().theme == choice);
        let s = Rc::clone(&settings);
        button.connect_toggled(move |b| {
            if !b.is_active() {
                return;
            }
            s.borrow_mut().theme = choice;
            // Applied before it is saved: the point of a theme control is that
            // you can see what you picked.
            crate::window::apply_theme(choice);
            store(&s.borrow());
        });
        themes.append(&button);
    }
    body.append(&themes);

    // --- the window --------------------------------------------------------
    body.append(&text("THE WINDOW", &["section-label"]));
    let single = CheckButton::with_label("Show only the remote pane");
    single.set_active(settings.borrow().single_pane);
    let s = Rc::clone(&settings);
    single.connect_toggled(move |b| {
        s.borrow_mut().single_pane = b.is_active();
        store(&s.borrow());
        // Applied at once, like the theme: a preference that only takes effect
        // next launch is one the user cannot tell they have changed.
        crate::browser::apply_layout_now();
    });
    body.append(&single);
    let single_note = text(
        "The local side is hidden, not forgotten: it keeps the folder you left \
         it in, so sending a file still has somewhere to go.",
        &["footnote"],
    );
    single_note.set_wrap(true);
    single_note.set_xalign(0.0);
    body.append(&single_note);

    let hints = CheckButton::with_label("Show the keyboard hints along the bottom");
    hints.set_active(settings.borrow().hints);
    let s = Rc::clone(&settings);
    hints.connect_toggled(move |b| {
        s.borrow_mut().hints = b.is_active();
        store(&s.borrow());
        crate::browser::apply_layout_now();
    });
    body.append(&hints);
    let hints_note = text(
        "The keys for wherever your keyboard is — the panes, the bookmarks or \
         the queue — and the keys you have actually got, not the ones Owlery \
         ships with.",
        &["footnote"],
    );
    hints_note.set_wrap(true);
    hints_note.set_xalign(0.0);
    body.append(&hints_note);

    let dense = CheckButton::with_label("Tighter rows");
    dense.set_active(settings.borrow().dense);
    let s = Rc::clone(&settings);
    dense.connect_toggled(move |b| {
        s.borrow_mut().dense = b.is_active();
        store(&s.borrow());
        crate::browser::apply_layout_now();
    });
    body.append(&dense);
    let dense_note = text(
        "More files on screen at once. Only the spacing changes — the columns, \
         the colours and what counts as a warning are the same either way.",
        &["footnote"],
    );
    dense_note.set_wrap(true);
    dense_note.set_xalign(0.0);
    body.append(&dense_note);

    let owl = CheckButton::with_label("Show transfers as a flying owl");
    owl.set_active(settings.borrow().playful_progress);
    let s = Rc::clone(&settings);
    owl.connect_toggled(move |b| {
        s.borrow_mut().playful_progress = b.is_active();
        store(&s.borrow());
        crate::browser::apply_layout_now();
    });
    body.append(&owl);
    let owl_note = text(
        "An owl carries each file across its row, and beats its wings at the rate the \
         transfer is actually moving — so a stalled one glides. Off gives you the plain \
         bar back. Either way, a transfer whose size the server never sent gets neither: \
         Owlery will not draw progress it cannot measure.",
        &["footnote"],
    );
    owl_note.set_wrap(true);
    owl_note.set_xalign(0.0);
    body.append(&owl_note);

    let reopen = CheckButton::with_label("Reopen last time's tabs when Owlery starts");
    reopen.set_active(settings.borrow().reopen_tabs);
    let s = Rc::clone(&settings);
    reopen.connect_toggled(move |b| {
        s.borrow_mut().reopen_tabs = b.is_active();
        store(&s.borrow());
    });
    body.append(&reopen);
    let reopen_note = text(
        "Off, the connect sheet offers them and waits for you. On, they reconnect \
         straight away — each still checks its host key first.",
        &["footnote"],
    );
    reopen_note.set_wrap(true);
    reopen_note.set_xalign(0.0);
    body.append(&reopen_note);

    // --- speed limits ------------------------------------------------------
    body.append(&text("SPEED", &["section-label"]));
    let capped = CheckButton::with_label("Limit how fast transfers run");
    capped.set_active(settings.borrow().speed_limits_on);
    body.append(&capped);

    let speed_row = shell(&[]);
    speed_row.set_orientation(Orientation::Horizontal);
    speed_row.set_spacing(10);
    let speed_label = text("No faster than", &["setting"]);
    speed_label.set_valign(Align::Center);
    speed_row.append(&speed_label);
    // A wide range and a coarse step: the number people reach for is "about
    // half my line", not a figure they have measured.
    let kb = SpinButton::with_range(0.0, 1_000_000.0, 64.0);
    kb.set_value(settings.borrow().speed_limit_kb as f64);
    kb.set_valign(Align::Center);
    speed_row.append(&kb);
    let speed_unit = text("KB/s", &["setting"]);
    // `text` wraps by default, and a unit squeezed beside a spin button came
    // out as "KB/" over "s".
    speed_unit.set_wrap(false);
    speed_unit.set_valign(Align::Center);
    speed_row.append(&speed_unit);
    body.append(&speed_row);

    let speed_note = text("", &["footnote"]);
    speed_note.set_wrap(true);
    speed_note.set_xalign(0.0);
    body.append(&speed_note);

    // The switch and the number are described together, because the state that
    // confuses people is "limits on, number zero" — which is no limit, and
    // looks like a limit.
    let n = speed_note.clone();
    let describe_speed = move |on: bool, value: u64| {
        n.set_text(&if !on {
            "Transfers run as fast as the connection allows.".to_owned()
        } else if value == 0 {
            "No number set, so nothing is limited yet.".to_owned()
        } else {
            format!(
                "Transfers are held to about {value} KB/s. Per-host exceptions live \
                 in the settings file — a host set to 0 there runs flat out while \
                 everything else stays capped."
            )
        });
    };
    describe_speed(
        settings.borrow().speed_limits_on,
        settings.borrow().speed_limit_kb,
    );

    let s = Rc::clone(&settings);
    let d = describe_speed.clone();
    let spin = kb.clone();
    capped.connect_toggled(move |b| {
        s.borrow_mut().speed_limits_on = b.is_active();
        store(&s.borrow());
        d(b.is_active(), spin.value() as u64);
    });
    let s = Rc::clone(&settings);
    let d = describe_speed;
    let switch = capped.clone();
    kb.connect_value_changed(move |spin| {
        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
        let value = spin.value().max(0.0) as u64;
        s.borrow_mut().speed_limit_kb = value;
        store(&s.borrow());
        d(switch.is_active(), value);
    });

    let schedule = Button::with_label("Bandwidth schedule…");
    schedule.add_css_class("vault-action");
    let owner = dialog.clone();
    let schedule_settings = Rc::clone(&settings);
    schedule
        .connect_clicked(move |_| crate::bandwidth::present(&owner, Rc::clone(&schedule_settings)));
    body.append(&schedule);

    // --- transfers at once -------------------------------------------------
    body.append(&text("TRANSFERS", &["section-label"]));
    let at_once = shell(&[]);
    at_once.set_orientation(Orientation::Horizontal);
    at_once.set_spacing(10);
    let at_once_label = text("Transfers at once", &["setting"]);
    at_once_label.set_valign(Align::Center);
    at_once.append(&at_once_label);
    // The same ceiling the daemon clamps to, so the control cannot offer a
    // number the engine will quietly read as something else.
    let count = SpinButton::with_range(1.0, f64::from(owlery_settings::MAX_TRANSFERS_AT_ONCE), 1.0);
    count.set_value(f64::from(settings.borrow().transfers_at_once()));
    count.set_valign(Align::Center);
    at_once.append(&count);
    body.append(&at_once);
    let at_once_note = text(
        "One is the default and the safe choice. Each extra one is another connection to \
         the server, and a speed limit is shared between them, so more at once does not go \
         faster on a capped link — it only lets a small file finish while a big one is moving.",
        &["footnote"],
    );
    at_once_note.set_wrap(true);
    at_once_note.set_xalign(0.0);
    body.append(&at_once_note);
    let s = Rc::clone(&settings);
    count.connect_value_changed(move |b| {
        // A float from a widget; the setting is a count of connections.
        s.borrow_mut().transfers_at_once = b.value().max(1.0).round() as u32;
        store(&s.borrow());
    });

    // --- editing in place --------------------------------------------------
    body.append(&text("EDITING", &["section-label"]));
    let editor_row = shell(&[]);
    editor_row.set_orientation(Orientation::Horizontal);
    editor_row.set_spacing(10);
    let editor_label = text("Open files with", &["setting"]);
    // `text` wraps by default, and beside a widget that wants the width this
    // came out as three lines of one word each. Same shape as "KB/s" breaking
    // to "KB/" over "s" beside the speed spinner a few rows up.
    editor_label.set_wrap(false);
    editor_label.set_valign(Align::Center);
    editor_row.append(&editor_label);
    let editor = Entry::new();
    // The same class the connect sheet's address field wears, and it has to be
    // said here rather than once for the screen: Adwaita puts a blue border
    // *and* an outline on `:focus-within`, and the fix belongs to the widget.
    // Attaching it to a screen instead is how Rename, New folder and Go to
    // folder all drew Adwaita's blue for months.
    editor.add_css_class("prompt");
    editor.set_hexpand(true);
    editor.set_placeholder_text(Some("whatever this desktop opens it with"));
    editor.set_text(&settings.borrow().editor);
    editor_row.append(&editor);
    body.append(&editor_row);
    let editor_note = text(
        "Ctrl+E on a file on the server fetches it, opens it here, and sends it back every \
         time you save — the previous version is kept, like any other overwrite. Leave this \
         empty for the application your desktop already uses. A command works too \
         (`gnome-text-editor`, `code --wait`); put %f where the file should go, or leave it \
         off and the file is added at the end. A terminal editor needs a terminal in the \
         command — `foot vi %f`, not `vi`.",
        &["footnote"],
    );
    editor_note.set_wrap(true);
    editor_note.set_xalign(0.0);
    body.append(&editor_note);
    let s = Rc::clone(&settings);
    // On every keystroke, like every other control here: this screen has no
    // Apply, and a text field that only saved on Enter would be the one control
    // that silently discarded what was typed when the dialog closed.
    editor.connect_changed(move |e| {
        s.borrow_mut().editor = e.text().trim().to_owned();
        store(&s.borrow());
    });

    // --- conflicts ---------------------------------------------------------
    // Two answers, one per direction — `conflict_view` says why one would be
    // wrong for half the people who set it. Radio groups rather than a
    // dropdown, so all four consequences are on screen at once and the one in
    // force is visibly the odd one out.
    body.append(&text("WHEN A FILE IS ALREADY THERE", &["section-label"]));
    let conflict_note = text("", &["footnote"]);
    conflict_note.set_wrap(true);
    conflict_note.set_xalign(0.0);
    let s = Rc::clone(&settings);
    let n = conflict_note.clone();
    let describe_conflicts = Rc::new(move || {
        let s = s.borrow();
        n.set_text(&crate::conflict_view::settings_note(
            s.conflict_upload,
            s.conflict_download,
        ));
    });
    for uploading in [true, false] {
        let row = shell(&[]);
        row.set_orientation(Orientation::Horizontal);
        row.set_spacing(10);
        let label = text(
            if uploading {
                "Uploading"
            } else {
                "Downloading"
            },
            &["setting"],
        );
        label.set_valign(Align::Center);
        label.set_width_chars(12);
        label.set_xalign(0.0);
        row.append(&label);
        let mut group: Option<CheckButton> = None;
        for choice in ConflictDefault::ALL {
            let button = CheckButton::with_label(choice.label());
            if let Some(first) = &group {
                button.set_group(Some(first));
            } else {
                group = Some(button.clone());
            }
            button.set_active(settings.borrow().conflict_default(uploading) == choice);
            let s = Rc::clone(&settings);
            let d = Rc::clone(&describe_conflicts);
            button.connect_toggled(move |b| {
                if !b.is_active() {
                    return;
                }
                {
                    let mut s = s.borrow_mut();
                    if uploading {
                        s.conflict_upload = choice;
                    } else {
                        s.conflict_download = choice;
                    }
                }
                d();
                store(&s.borrow());
            });
            row.append(&button);
        }
        body.append(&row);
    }
    describe_conflicts();
    body.append(&conflict_note);

    // --- passwords ---------------------------------------------------------
    body.append(&text("PASSWORDS", &["section-label"]));
    let keyring = CheckButton::with_label("Save a password when I tick \u{201c}remember\u{201d}");
    keyring.set_active(settings.borrow().save_passwords);
    body.append(&keyring);
    let note = text(
        "When this is off, the transfer service keeps new passwords in memory \
         until it stops. It can still use passwords you saved earlier.",
        &["footnote"],
    );
    note.set_wrap(true);
    note.set_xalign(0.0);
    body.append(&note);

    // Where a remembered password goes. Two answers, because the keyring is
    // the right one and not everybody has one: a bare window manager or a
    // broken gnome-keyring leaves "remember" meaning "type it every time"
    // unless Owlery can keep the file itself. Insensitive while saving is off,
    // so the screen does not offer a choice about something that will not
    // happen.
    let stores = shell(&[]);
    stores.set_spacing(4);
    stores.set_margin_start(24);
    let mut first_store: Option<CheckButton> = None;
    let store_note = text("", &["footnote"]);
    store_note.set_wrap(true);
    store_note.set_xalign(0.0);
    let describe_store = {
        let n = store_note.clone();
        move |choice: owlery_settings::PasswordStore| {
            n.set_text(match choice {
                owlery_settings::PasswordStore::Keyring => {
                    "The desktop's own store, unlocked when you log in. Owlery keeps \
                     nothing on disk itself."
                }
                owlery_settings::PasswordStore::Vault => {
                    "A file Owlery encrypts on this computer. The first time a password \
                     is remembered you choose a master password; it is asked for once per \
                     session, and there is no way to recover it if it is forgotten."
                }
            });
        }
    };
    let describe_store = Rc::new(describe_store);
    for choice in owlery_settings::PasswordStore::ALL {
        let button = CheckButton::with_label(choice.label());
        if let Some(first) = &first_store {
            button.set_group(Some(first));
        } else {
            first_store = Some(button.clone());
        }
        button.set_active(settings.borrow().password_store == choice);
        button.set_sensitive(settings.borrow().save_passwords);
        let s = Rc::clone(&settings);
        let d = Rc::clone(&describe_store);
        button.connect_toggled(move |b| {
            if !b.is_active() {
                return;
            }
            s.borrow_mut().password_store = choice;
            d(choice);
            store(&s.borrow());
        });
        stores.append(&button);
    }
    describe_store(settings.borrow().password_store);
    body.append(&stores);
    body.append(&store_note);

    // The vault's own controls, shown only once there is a vault. Both go to
    // the daemon: it holds the file and the key, and the prompts a change needs
    // arrive through the same listener as every other credential question.
    // What the sentences say is `secret_view`'s, and tested there.
    let vault_note = text("", &["footnote"]);
    vault_note.set_wrap(true);
    vault_note.set_xalign(0.0);
    vault_note.set_margin_start(24);
    body.append(&vault_note);
    let vault_row = shell(&[]);
    vault_row.set_orientation(Orientation::Horizontal);
    vault_row.set_spacing(10);
    vault_row.set_margin_start(24);
    vault_row.set_halign(Align::Start);
    vault_row.set_visible(false);
    let change = Button::with_label("Change master password…");
    change.add_css_class("vault-action");
    change.set_valign(Align::Center);
    vault_row.append(&change);
    let remove = Button::with_label("Remove the vault…");
    remove.add_css_class("vault-action");
    remove.add_css_class("accept");
    remove.set_valign(Align::Center);
    vault_row.append(&remove);
    body.append(&vault_row);
    let vault_entries = Rc::new(std::cell::Cell::new(0u32));
    let refresh_vault: Rc<dyn Fn()> = {
        let rt = rt.clone();
        let note = vault_note.clone();
        let row = vault_row.clone();
        let entries = Rc::clone(&vault_entries);
        Rc::new(move || {
            let rx = crate::secrets::vault_status(&rt);
            let note = note.clone();
            let row = row.clone();
            let entries = Rc::clone(&entries);
            glib::spawn_future_local(async move {
                match rx.await {
                    Ok(Some((exists, held, unlocked))) => {
                        entries.set(held);
                        note.set_text(&crate::secret_view::vault_summary(exists, held, unlocked));
                        row.set_visible(exists);
                    }
                    _ => {
                        note.set_text(
                            "The transfer daemon is not running, so nothing is known about the vault.",
                        );
                        row.set_visible(false);
                    }
                }
            });
        })
    };
    refresh_vault();
    {
        let rt = rt.clone();
        let note = vault_note.clone();
        change.connect_clicked(move |_| {
            let rx = crate::secrets::change_master(&rt);
            let note = note.clone();
            glib::spawn_future_local(async move {
                if let Ok(Err(why)) = rx.await {
                    note.set_text(&why);
                }
            });
        });
    }
    {
        let rt = rt.clone();
        let d = dialog.clone();
        let note = vault_note.clone();
        let refresh = Rc::clone(&refresh_vault);
        let entries = Rc::clone(&vault_entries);
        remove.connect_clicked(move |_| {
            let question = crate::secret_view::vault_remove_confirm(entries.get());
            let rt = rt.clone();
            let note = note.clone();
            let refresh = Rc::clone(&refresh);
            crate::confirm::ask_titled(&d, "Remove the vault", &question, &[], move |yes| {
                if !yes {
                    return;
                }
                let rx = crate::secrets::remove_vault(&rt);
                let note = note.clone();
                let refresh = Rc::clone(&refresh);
                glib::spawn_future_local(async move {
                    match rx.await {
                        Ok(Ok(n)) => {
                            tracing::info!(forgotten = n, "removed the vault");
                            refresh();
                        }
                        Ok(Err(why)) => note.set_text(&why),
                        Err(_) => {}
                    }
                });
            });
        });
    }
    let s = Rc::clone(&settings);
    let choices = stores.clone();
    keyring.connect_toggled(move |b| {
        s.borrow_mut().save_passwords = b.is_active();
        store(&s.borrow());
        let mut child = choices.first_child();
        while let Some(widget) = child {
            widget.set_sensitive(b.is_active());
            child = widget.next_sibling();
        }
    });

    // --- snapshots ---------------------------------------------------------
    body.append(&text("REPLACED FILES", &["section-label"]));
    let row = shell(&[]);
    row.set_orientation(Orientation::Horizontal);
    row.set_spacing(10);
    let label = text("Keep a copy of anything replaced, up to", &["setting"]);
    label.set_valign(Align::Center);
    row.append(&label);
    // A generous ceiling rather than none: the field is how big a file may be
    // copied *before* it is overwritten, and a number with no bound is a way to
    // fill a home directory by typing.
    let mb = SpinButton::with_range(0.0, 65536.0, 16.0);
    mb.set_value(settings.borrow().keep_replaced_mb as f64);
    mb.set_valign(Align::Center);
    row.append(&mb);
    let unit = text("MB", &["setting"]);
    unit.set_valign(Align::Center);
    row.append(&unit);
    body.append(&row);
    let kept_note = text("", &["footnote"]);
    kept_note.set_wrap(true);
    kept_note.set_xalign(0.0);
    body.append(&kept_note);

    let s = Rc::clone(&settings);
    let n = kept_note.clone();
    let describe = move |value: u64| {
        n.set_text(&if value == 0 {
            // Not dressed up. Undo is the feature being switched off here.
            "Nothing is kept, so nothing that gets replaced can be undone.".to_owned()
        } else {
            format!(
                "Anything larger than {value} MB is replaced without a copy, and \
                 the history says so rather than offering an undo that would fail."
            )
        });
    };
    let describe = Rc::new(describe);
    describe(settings.borrow().keep_replaced_mb);
    let d = Rc::clone(&describe);
    mb.connect_value_changed(move |b| {
        // `value()` is a float from a widget; the setting is a count of
        // megabytes, and a negative or fractional one is not a thing.
        let value = b.value().max(0.0).round() as u64;
        s.borrow_mut().keep_replaced_mb = value;
        d(value);
        store(&s.borrow());
    });

    // The body scrolls when the screen is shorter than the settings. Its
    // natural height was 1379 logical pixels, which fits a 1440-pixel monitor at
    // 100% and does not fit the same monitor at 125% — the first thing
    // fractional scaling broke, and the bottom of the window, "Done" included,
    // was simply off the screen. The footer stays outside the scroller so the
    // way out is always visible.
    let scroller = gtk4::ScrolledWindow::new();
    // Follow the window's actual focus, including the GtkText nested inside
    // entries and spinners. Viewport's scroll-to-focus alone left these controls
    // off screen on this dialog.
    let viewport = gtk4::Viewport::new(None::<&gtk4::Adjustment>, None::<&gtk4::Adjustment>);
    viewport.set_child(Some(&body));
    scroller.set_child(Some(&viewport));
    crate::dialog::follow_focus(&dialog, &viewport);
    scroller.set_hscrollbar_policy(gtk4::PolicyType::Never);
    scroller.set_propagate_natural_height(true);
    scroller.set_propagate_natural_width(true);
    scroller.set_max_content_height(crate::dialog::room_for_content(parent));
    scroller.set_vexpand(true);
    card.append(&scroller);

    let footer = shell(&["footer"]);
    footer.set_orientation(Orientation::Horizontal);
    footer.set_spacing(10);
    let where_kept = text(
        &Settings::path()
            .map(|p| format!("Kept in {}", p.display()))
            .unwrap_or_else(|| "No config directory; nothing can be saved.".to_owned()),
        &["footnote"],
    );
    where_kept.set_valign(Align::Center);
    where_kept.set_hexpand(true);
    where_kept.set_xalign(0.0);
    where_kept.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    footer.append(&where_kept);
    let done = Button::with_label("Done");
    done.add_css_class("suggested");
    done.set_valign(Align::Center);
    let d = dialog.clone();
    done.connect_clicked(move |_| d.close());
    done.connect_map(|b| {
        b.grab_focus();
    });
    footer.append(&done);
    card.append(&footer);

    crate::dialog::close_on_escape(&dialog);
    dialog.set_child(Some(&card));
    dialog.present();
}

/// Write the settings out, complaining to the log rather than to the user.
///
/// The screen already says when the file is unreadable, which is the failure a
/// person can act on. A write that fails for some other reason should not put a
/// second dialog in front of someone who is in the middle of ticking boxes.
fn store(settings: &Settings) {
    let Some(path) = Settings::path() else {
        return;
    };
    if let Err(e) = settings.save(&path) {
        tracing::warn!(error = %e, "could not save settings");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn settle() {
        let until = Instant::now() + Duration::from_millis(150);
        let context = glib::MainContext::default();
        while Instant::now() < until {
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn descendant<T: IsA<gtk4::Widget> + glib::object::ObjectType>(
        widget: &gtk4::Widget,
    ) -> Option<T> {
        if let Ok(found) = widget.clone().downcast::<T>() {
            return Some(found);
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(found) = descendant(&widget) {
                return Some(found);
            }
            child = widget.next_sibling();
        }
        None
    }

    #[test]
    #[ignore = "opens the real Settings window; needs an idle desktop and isolated XDG_CONFIG_HOME"]
    fn settings_keyboard_focus_stays_visible() {
        gtk4::init().expect("a GTK display is required");
        let app = gtk4::Application::builder()
            .application_id("io.owlery.SettingsFocusTest")
            .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gtk4::gio::Cancellable>).unwrap();
        let parent = ApplicationWindow::builder().application(&app).build();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        crate::window::install_theme(&gtk4::gdk::Display::default().unwrap(), runtime.handle());
        present(&parent, runtime.handle());
        settle();
        let dialog = app
            .windows()
            .into_iter()
            .find(|window| window.title().as_deref() == Some("Settings"))
            .unwrap();
        let viewport: gtk4::Viewport = descendant(dialog.upcast_ref()).unwrap();
        let scroller: gtk4::ScrolledWindow = descendant(dialog.upcast_ref()).unwrap();

        // The actual Settings controls include internal GtkText children,
        // radios, different row heights and wrapping notes. Exercise the same
        // traversal GTK uses for Tab and Shift+Tab, without activating controls
        // or writing any preferences. Repeat with a much shorter viewport.
        for height in [520, 240] {
            scroller.set_max_content_height(height);
            settle();
            for direction in [
                gtk4::DirectionType::TabForward,
                gtk4::DirectionType::TabBackward,
            ] {
                let mut visited = 0;
                let mut reached_bottom = false;
                for _ in 0..64 {
                    dialog.child_focus(direction);
                    settle();
                    let focus = GtkWindowExt::focus(&dialog).expect("focus remains in Settings");
                    if !focus.is_ancestor(&viewport) {
                        if visited > 0 {
                            break;
                        }
                        continue;
                    }
                    let control = focus
                        .ancestor(SpinButton::static_type())
                        .or_else(|| focus.ancestor(Entry::static_type()))
                        .unwrap_or(focus);
                    let bounds = control.compute_bounds(&viewport).unwrap();
                    assert!(
                        bounds.y() >= -1.0
                            && bounds.y() + bounds.height() <= viewport.height() as f32 + 1.0,
                        "{direction:?}: {} at {bounds:?} is outside viewport height {}",
                        control.type_().name(),
                        viewport.height(),
                    );
                    reached_bottom |= viewport.vadjustment().unwrap().value() > 400.0;
                    visited += 1;
                }
                assert!(visited >= 10, "traversed only {visited} controls");
                assert!(reached_bottom, "never reached the below-fold controls");
            }
        }
        dialog.close();
        parent.close();
        settle();
    }
}
