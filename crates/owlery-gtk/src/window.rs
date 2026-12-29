// SPDX-License-Identifier: GPL-3.0-or-later

//! Widgets. No policy: everything on screen comes from a [`View`], and the only
//! decisions made here are about boxes and spacing.
//!
//! Two things are worth knowing before editing this file.
//!
//! **The tone class goes on the card, not the widgets.** `style.css` styles the
//! band, the dots and the offered-key row through descendant selectors from
//! `.tone-alarm` / `.tone-caution` / `.tone-calm`. One class placed once means a
//! verdict cannot be half-rendered in the wrong colour, and adding a fourth tone
//! is a stylesheet change rather than a widget change.
//!
//! **GTK owns the main thread; tokio does not get it.** `hostkey::verify` and
//! `hostkey::trust` are async and tokio-flavoured (the `openssh` crate spawns
//! `ssh`), so they run on a runtime living on its own threads and the result
//! comes back over a oneshot that a `glib` local future awaits. The two loops
//! are never merged: driving tokio from a GTK tick would make every UI frame
//! wait on the network, which is exactly the freeze this app exists to not do.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GBox, Button, Entry, Image, Label, Orientation,
    Spinner,
};
use owlery_transport::hostkey::{self, OfferedKey};
use owlery_transport::{describe, Destination, PlaintextWarning, Target};
use tokio::runtime::Handle;

use crate::browser::{self, OpenError, Session};
use crate::connect;
use crate::hostkey_view::{Action, ConnectionIntent, Emphasis, Failure, KeyRow, Tone, View};
use crate::tabs::{Tab, Tabs};
use crate::tabs_view::{Chrome, Place};

/// Width of the card, from the design. Fixed rather than resizable because the
/// screen is a decision, not a workspace — and a fingerprint that reflows to a
/// different number of lines between runs is harder to compare by eye.
pub(crate) const CARD_WIDTH: i32 = 620;

/// Open the window.
///
/// With a host named on the command line the sheet is skipped entirely and the
/// host-key check starts immediately — someone who typed the host has already
/// chosen, and making them choose again in a dialog would be the app not
/// listening.
pub fn present(
    app: &Application,
    rt: Handle,
    config_file: Option<PathBuf>,
    host: Option<String>,
    start: Start,
) {
    let window = ApplicationWindow::builder()
        .application(app)
        .title("Owlery")
        .default_width(CARD_WIDTH + 40)
        .resizable(false)
        .build();
    window.add_css_class("owlery");
    window.present();
    // After `present`, because the size is read off the surface and a window
    // that has not been shown does not have one.
    crate::window_size::remember(&window);

    // Started before anything connects: the first credential prompt usually
    // arrives *during* the first connection, when there is nothing else on
    // screen to hang a dialog off.
    crate::secrets::watch(rt.clone(), &window);

    // Every screen lives in a tab from the first one on, so that opening a
    // second is adding a tab rather than restructuring the window. With one
    // tab the strip is hidden and nothing looks different.
    let tabs = Tabs::install(&window, rt.clone(), config_file.clone());
    TABS.with(|t| *t.borrow_mut() = Some(Rc::clone(&tabs)));
    window.connect_close_request(|_| {
        if let Some(tabs) = TABS.with(|t| t.take()) {
            tabs.shutdown();
        }
        glib::Propagation::Proceed
    });
    let tab = tabs.open();
    match host {
        // Straight in, and Cancel closes: there is no sheet behind this to go
        // back to, and inventing one would ignore a choice already made.
        Some(host) => check_host_key(&tab, rt, Target { host, config_file }, start, false),
        None => {
            // Last time's tabs, reopened without asking only if the user said
            // so in the settings. Otherwise the sheet offers them and waits.
            if owlery_settings::Settings::current().reopen_tabs {
                if let Some(ws) = tabs.take_restorable() {
                    tabs.reopen(&tab, ws);
                    return;
                }
            }
            connect::present(&tab, rt, config_file, start);
        }
    }
}

thread_local! {
    /// The strip of the one window, for a launch that arrives while it is
    /// already open. `GApplication` forwards a second `owlery` to the running
    /// instance rather than starting another, and what it asked for — a host,
    /// or files to send — has to reach the window that exists.
    static TABS: std::cell::RefCell<Option<Rc<Tabs>>> = const { std::cell::RefCell::new(None) };
}

/// A second launch while the window is open: raise it, and open `host` in a
/// new tab if one was named. The files it carried are already in the inbox,
/// which the screens watch.
///
/// A new tab rather than replacing the current one, for the reason a bookmark
/// on another host opens beside: the session on screen is somebody's work.
pub fn warm_launch(host: Option<String>, start: Start) {
    let Some(tabs) = TABS.with(|t| t.borrow().clone()) else {
        return;
    };
    tabs.window().present();
    if let Some(host) = host {
        let tab = tabs.open();
        let config_file = tabs.config_file();
        check_host_key(&tab, tabs.rt(), Target { host, config_file }, start, true);
    }
}

/// Where a session should open, when something already knows.
///
/// Both panes, because a bookmark is a *place* — the remote folder and the
/// local one you work on it from. Carrying them together rather than as two
/// loose `Option<String>`s is what stops the local half being quietly dropped
/// on one of the six paths that lead into a connection.
#[derive(Debug, Clone, Default)]
pub struct Start {
    /// Where the remote pane opens. `None` means wherever the server puts us.
    pub remote: Option<String>,
    /// Where the local pane opens. `None` means the usual home directory.
    pub local: Option<String>,
}

impl Start {
    /// The command line and the connect sheet only ever know the remote half.
    #[must_use]
    pub fn at_remote(remote: Option<String>) -> Start {
        Start {
            remote,
            local: None,
        }
    }
}

/// Probe `target`'s host key and render the verdict.
///
/// The window exists before the answer does: the probe runs `ssh`, which takes
/// long enough to notice, and a window that appears only once the network has
/// replied looks like an app that failed to launch.
/// `return_to_sheet` decides what Cancel means here, which is the whole reason
/// it is a parameter rather than a guess: arriving from the connect sheet, the
/// way back is the sheet, and closing the app instead would punish a user for
/// changing their mind about one host.
pub fn check_host_key(
    tab: &Rc<Tab>,
    rt: Handle,
    target: Target,
    start: Start,
    return_to_sheet: bool,
) {
    check_host_key_mode(
        tab,
        rt,
        target,
        start,
        return_to_sheet,
        ConnectionIntent::New,
    );
}

pub fn check_restored_host_key(
    tab: &Rc<Tab>,
    rt: Handle,
    target: Target,
    start: Start,
    return_to_sheet: bool,
) {
    check_host_key_mode(
        tab,
        rt,
        target,
        start,
        return_to_sheet,
        ConnectionIntent::Restore,
    );
}

fn check_host_key_mode(
    tab: &Rc<Tab>,
    rt: Handle,
    target: Target,
    start: Start,
    return_to_sheet: bool,
    intent: ConnectionIntent,
) {
    // A CLI launch or a restored bookmark bypasses the sheet. Never put
    // an unvalidated address into the title, workspace or logs.
    let tab = Rc::clone(tab);
    let back = back_to_sheet(&tab, &rt, &target, &start);
    let mut target = target;
    target.host = match target.canonical_host() {
        Ok(host) => host,
        Err(refused) => {
            tab.set_place(Place::default());
            tab.show(
                &failure(Failure::Address, &refused.to_string(), back, None),
                Chrome::Decision,
            );
            return;
        }
    };
    let host = target.host.clone();
    tab.set_place(Place::heading_for(&host));
    // An FTP address has no host key. FTPS is vouched for by the system's
    // trust store and gets a calm card; plain FTP gets the alarm, with Cancel
    // as the default — both decided in `hostkey_view`, rendered by the same
    // card as an SSH verdict so Cancel, "try another host" and the focus rules
    // are the ones already tested. Nothing here runs `ssh` for either.
    let network_view = match target.destination() {
        Ok(Destination::Ftp(address)) => Some(if address.encrypted {
            View::for_ftps(&address.host)
        } else {
            View::for_plaintext_ftp(&PlaintextWarning::for_host(&address.host))
        }),
        Ok(Destination::S3(address)) => Some(View::for_http_store(
            &address.endpoint,
            "S3",
            address.endpoint.starts_with("https:"),
        )),
        Ok(Destination::WebDav(address)) => Some(View::for_http_store(
            &address.endpoint,
            "WebDAV",
            address.endpoint.starts_with("https:"),
        )),
        Ok(Destination::Ssh(_)) => None,
        Err(refused) => {
            tab.show(
                &failure(Failure::Address, &refused.to_string(), back, None),
                Chrome::Decision,
            );
            return;
        }
    };
    if let Some(view) = network_view {
        let ctx = Rc::new(Context {
            tab: Rc::clone(&tab),
            rt,
            target,
            known_hosts: None,
            start,
            return_to_sheet,
        });
        let card = card_for(&ctx, &view);
        tab.show(&card, Chrome::Decision);
        tracing::info!(host = %host, "protocol connection gate shown");
        return;
    }
    tab.show(
        &busy(&format!("Checking the host key for {host}…"), back.clone()),
        Chrome::Decision,
    );
    let probe_target = target.clone();
    let task = rt.spawn(async move {
        let verdict = hostkey::verify(&probe_target).await;
        let path = hostkey::known_hosts_path(&probe_target).await;
        (verdict, path)
    });
    let generation = tab.track(&task);
    glib::spawn_future_local(async move {
        let outcome = task.await;
        if !tab.is_current(generation) {
            return;
        }
        match outcome {
            Ok((Ok(trust), path)) => {
                let ctx = Rc::new(Context {
                    tab: Rc::clone(&tab),
                    rt,
                    target,
                    known_hosts: path,
                    start,
                    return_to_sheet,
                });
                if intent.continue_without_prompt(&trust) {
                    tracing::info!(host = %host, verdict = "trusted", "host key checked");
                    connect_and_browse(&ctx);
                    return;
                }
                let card = card_for(&ctx, &View::of(&host, &trust, ctx.known_hosts.as_deref()));
                tab.show(&card, Chrome::Decision);
                tracing::info!(host = %host, verdict = crate::hostkey_view::verdict_name(&trust), "host key checked");
            }
            Ok((Err(e), _)) => {
                tracing::warn!(cause = %describe(&e), "transport failure");
                let reason = owlery_transport::plain(&e);
                tracing::warn!(host = %host, %reason, "host-key check failed");
                tab.show(
                    &failure(Failure::HostKey(&host), &reason, back, None),
                    Chrome::Decision,
                );
            }
            // The runtime went away before answering. Nothing useful to say
            // beyond that it did not finish — and saying nothing at all would
            // leave a spinner turning forever.
            Err(_) => tab.show(
                &failure(
                    Failure::HostKey(&host),
                    "The host-key check did not finish.",
                    back,
                    None,
                ),
                Chrome::Decision,
            ),
        }
    });
}

/// What every card needs to act on the user's choice.
struct Context {
    tab: Rc<Tab>,
    rt: Handle,
    target: Target,
    known_hosts: Option<std::path::PathBuf>,
    /// Where to open the panes. See [`Start`]; the remote half being `None`
    /// which is `.` — deliberately not spelled `/home/<user>`, because that is
    /// the server's business and guessing it is how a client ends up wrong on
    /// every system that does not look like the developer's.
    start: Start,
    /// Whether Cancel goes back to the connect sheet or closes the window.
    return_to_sheet: bool,
}

// ---------------------------------------------------------------------------
// The three whole-window states
// ---------------------------------------------------------------------------

fn back_to_sheet(tab: &Rc<Tab>, rt: &Handle, target: &Target, start: &Start) -> Rc<dyn Fn()> {
    let tab = Rc::downgrade(tab);
    let rt = rt.clone();
    let config_file = target.config_file.clone();
    let local = start.local.clone();
    Rc::new(move || {
        if let Some(tab) = tab.upgrade() {
            // A different server has its own starting folder.
            connect::present(
                &tab,
                rt.clone(),
                config_file.clone(),
                Start {
                    local: local.clone(),
                    remote: None,
                },
            );
        }
    })
}

/// The card shown while something slow is happening. One shape for both waits —
/// probing the host key and opening the session — because they read the same to
/// the user and differ only in the sentence.
fn busy(message: &str, on_cancel: Rc<dyn Fn()>) -> GBox {
    let card = shell(&["card"]);
    let body = shell(&["body"]);
    body.set_spacing(12);
    body.set_orientation(Orientation::Horizontal);
    body.set_halign(Align::Center);
    body.set_margin_top(40);
    body.set_margin_bottom(40);

    let spinner = Spinner::new();
    spinner.start();
    spinner.set_valign(Align::Center);
    body.append(&spinner);
    let label = text(message, &["explanation"]);
    label.set_wrap(true);
    label.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    body.append(&label);
    let cancel = Button::with_label("Cancel");
    cancel.set_valign(Align::Center);
    cancel.connect_map(|b| {
        b.grab_focus();
    });
    cancel.connect_clicked(move |_| on_cancel());
    let keys = gtk4::EventControllerKey::new();
    keys.connect_key_pressed(move |controller, key, _, _| {
        if key == gtk4::gdk::Key::Escape {
            if let Some(button) = controller.widget().and_downcast::<Button>() {
                button.emit_clicked();
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    cancel.add_controller(keys);
    body.append(&cancel);
    card.append(&body);
    card
}

fn failure(
    step: Failure<'_>,
    message: &str,
    on_back: Rc<dyn Fn()>,
    retry: Option<Rc<Context>>,
) -> GBox {
    let card = shell(&["card", Tone::Alarm.css_class()]);
    let (headline, explanation) = crate::hostkey_view::failure_words(step);
    card.append(&band(Tone::Alarm, &headline, &explanation));
    let body = shell(&["body"]);
    body.set_spacing(10);
    let reason = text(message, &["fingerprint"]);
    reason.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    reason.set_selectable(true);
    body.append(&reason);
    card.append(&body);

    // A way out. This card had none at all: mistype a host on the connect sheet,
    // press Connect, and the only exit from the resulting screen was closing the
    // application — in the one screen whose whole job is telling you something
    // went wrong.
    let footer = shell(&["footer"]);
    footer.set_orientation(Orientation::Horizontal);
    footer.set_spacing(10);
    let spacer = shell(&[]);
    spacer.set_hexpand(true);
    footer.append(&spacer);
    if let Some(ctx) = retry {
        let home = matches!(step, Failure::Folder(_))
            && ctx.start.remote.as_deref().is_some_and(|p| p != ".");
        let retry = Button::with_label(if home {
            "Open home folder"
        } else {
            "Try again"
        });
        retry.connect_clicked(move |_| {
            let mut start = ctx.start.clone();
            if home {
                start.remote = None;
            }
            check_host_key_mode(
                &ctx.tab,
                ctx.rt.clone(),
                ctx.target.clone(),
                start,
                true,
                ConnectionIntent::Retry,
            );
        });
        footer.append(&retry);
    }
    let back = Button::with_label("Try another host");
    back.add_css_class("suggested");
    back.set_valign(Align::Center);
    back.connect_map(|b| {
        b.grab_focus();
    });
    back.connect_clicked(move |_| on_back());
    footer.append(&back);
    card.append(&footer);
    card
}

/// The real thing: a rendered verdict.
///
/// Takes only the `View`. It used to take the `Trust` as well, so the renderer
/// could dig the offered key back out of it — which meant widget code deciding
/// which verdicts have a key you may accept, a question `hostkey_view` already
/// answers. The key rides on the action now, and this signature is the evidence
/// the duplication is gone.
fn card_for(ctx: &Rc<Context>, view: &View) -> GBox {
    let card = shell(&["card", view.tone.css_class()]);
    card.append(&band(view.tone, &view.headline, &view.explanation));

    let body = shell(&["body"]);
    body.set_spacing(16);

    if !view.keys.is_empty() {
        let section = shell(&[]);
        section.set_spacing(9);
        section.append(&text("FINGERPRINTS", &["section-label"]));
        section.append(&key_panel(&view.keys));
        body.append(&section);
    }

    if !view.facts.is_empty() {
        body.append(&fact_panel(&view.facts));
    }

    if let Some(promise) = &view.assurance {
        body.append(&assurance(promise));
    }

    let error = text("", &["error"]);
    error.set_visible(false);
    body.append(&error);

    card.append(&body);
    card.append(&footer(ctx, view, &error));
    card
}

// ---------------------------------------------------------------------------
// Pieces
// ---------------------------------------------------------------------------

fn band(tone: Tone, headline: &str, explanation: &str) -> GBox {
    let row = shell(&["band"]);
    row.set_orientation(Orientation::Horizontal);
    row.set_spacing(15);

    let icon = Image::from_icon_name(tone.icon_name());
    icon.set_valign(Align::Start);
    row.append(&icon);

    let column = shell(&[]);
    column.set_spacing(6);
    column.set_hexpand(true);
    column.append(&text(headline, &["headline"]));
    column.append(&text(explanation, &["explanation"]));
    row.append(&column);
    row
}

fn key_panel(keys: &[KeyRow]) -> GBox {
    let panel = shell(&["panel"]);
    for (i, key) in keys.iter().enumerate() {
        let mut classes = vec!["key-row"];
        if key.emphasis == Emphasis::Offered {
            classes.push("offered");
        }
        if i > 0 {
            classes.push("divided");
        }
        let row = shell(&classes);
        row.set_spacing(6);

        let caption = shell(&[]);
        caption.set_orientation(Orientation::Horizontal);
        caption.set_spacing(8);

        let dot = shell(&[
            "dot",
            match key.emphasis {
                Emphasis::Established => "established",
                Emphasis::Offered => "offered",
            },
        ]);
        dot.set_valign(Align::Center);
        caption.append(&dot);
        caption.append(&text(&key.caption, &["caption"]));
        caption.append(&text(&key.keytype, &["fact-value"]));
        row.append(&caption);

        // Selectable: comparing a fingerprint usually means pasting it next to
        // one from somewhere else, and an app that shows a value it will not let
        // you copy is asking the user to transcribe 43 base64 characters by eye.
        //
        // Not focusable, though. A selectable label joins the focus chain, and
        // two of them ahead of the buttons means Tab from the top lands on a
        // fingerprint instead of on the decision — which is how the confirmation
        // gate ended up being typed into a label the first time this was driven
        // by keyboard.
        let fingerprint = text(&key.fingerprint, &["fingerprint"]);
        fingerprint.set_selectable(true);
        fingerprint.set_focusable(false);
        fingerprint.set_wrap(true);
        row.append(&fingerprint);

        panel.append(&row);
    }
    panel
}

fn fact_panel(facts: &[(String, String)]) -> GBox {
    let panel = shell(&["panel"]);
    panel.set_spacing(5);
    panel.set_margin_top(0);
    let inner = shell(&["key-row"]);
    inner.set_spacing(5);
    for (label, value) in facts {
        let row = shell(&[]);
        row.set_orientation(Orientation::Horizontal);
        row.set_spacing(10);
        let l = text(label, &["fact-label"]);
        l.set_size_request(110, -1);
        l.set_xalign(0.0);
        row.append(&l);
        let v = text(value, &["fact-value"]);
        v.set_selectable(true);
        v.set_focusable(false);
        v.set_hexpand(true);
        row.append(&v);
        inner.append(&row);
    }
    panel.append(&inner);
    panel
}

fn assurance(promise: &str) -> GBox {
    let row = shell(&["assurance"]);
    row.set_orientation(Orientation::Horizontal);
    row.set_spacing(10);
    let icon = Image::from_icon_name("security-high-symbolic");
    icon.set_valign(Align::Start);
    row.append(&icon);
    let label = text(promise, &[]);
    label.set_hexpand(true);
    row.append(&label);
    row
}

fn footer(ctx: &Rc<Context>, view: &View, error: &Label) -> GBox {
    let row = shell(&["footer"]);
    row.set_orientation(Orientation::Horizontal);
    row.set_spacing(10);
    row.set_valign(Align::Center);
    // Whether something in the footer is already taking up the slack.
    let mut expanded = false;
    // Where the keyboard should start. A gated screen puts it in the gate —
    // there is nothing to press until something is typed. Every other screen
    // puts it on the default action, so Enter does the safe thing without the
    // user hunting for a control first.
    let gated = matches!(
        view.accept(),
        Some(Action::Accept {
            confirm: Some(_),
            ..
        })
    );

    for action in &view.actions {
        match action {
            Action::Accept {
                label,
                confirm,
                offered,
                connect_after_save,
            } => {
                let button = Button::with_label(label);
                button.add_css_class("accept");
                button.set_valign(Align::Center);

                let mut gate_entry = None;
                if let Some(confirm) = confirm {
                    // The gate is the point: the button stays dead until the
                    // user has typed characters they could only have got by
                    // reading the fingerprint above.
                    button.set_sensitive(false);
                    let entry = Entry::new();
                    entry.add_css_class("confirm");
                    entry.set_max_width_chars(8);
                    entry.set_width_chars(8);
                    entry.set_valign(Align::Center);
                    entry.set_placeholder_text(Some("……"));

                    let gate = confirm.clone();
                    entry.update_property(&[gtk4::accessible::Property::Label(
                        "Last six fingerprint characters",
                    )]);
                    entry.connect_changed(glib::clone!(
                        #[weak]
                        button,
                        move |e| button.set_sensitive(gate.is_satisfied_by(&e.text()))
                    ));
                    gate_entry = Some(entry.clone());
                    row.append(&entry);
                    // The gate is where the cursor belongs: a user who has read
                    // the fingerprint and decided should be able to type without
                    // hunting for the field. On `map` rather than now — the card
                    // is not in the window yet, and a `grab_focus` on a widget
                    // with no window silently does nothing.
                    entry.connect_map(|e| {
                        e.grab_focus();
                    });

                    let hint = text(&confirm.prompt, &["footnote"]);
                    hint.set_wrap(true);
                    hint.set_hexpand(true);
                    hint.set_max_width_chars(34);
                    row.append(&hint);
                    expanded = true;
                } else {
                    let spacer = shell(&[]);
                    spacer.set_hexpand(true);
                    row.append(&spacer);
                    expanded = true;
                }

                let offered = offered.clone();
                let ctx = Rc::clone(ctx);
                let error = error.clone();
                let connect = *connect_after_save;
                button.connect_clicked(move |b| {
                    b.set_sensitive(false);
                    // Freeze a satisfied challenge while the write is pending.
                    // A failed write may then safely offer Retry.
                    if let Some(entry) = &gate_entry {
                        entry.set_editable(false);
                    }
                    accept(
                        &ctx,
                        offered.clone(),
                        error.clone(),
                        b.clone(),
                        gate_entry.clone(),
                        connect,
                    );
                });
                row.append(&button);
            }

            Action::Proceed { label, .. } | Action::Cancel { label, .. } => {
                let proceeds = matches!(action, Action::Proceed { .. });
                // Whatever is left of the footer, before the trailing buttons.
                // Without this the calm screen — which has no accept action and
                // so no hint to expand — bunches its buttons against the left
                // edge instead of the right.
                if !expanded {
                    let spacer = shell(&[]);
                    spacer.set_hexpand(true);
                    row.append(&spacer);
                    expanded = true;
                }

                let button = Button::with_label(label);
                if action.is_primary() {
                    button.add_css_class("suggested");
                    if !gated {
                        // On `map`, for the same reason the gate is: the button
                        // is not in a window yet.
                        button.connect_map(|b| {
                            b.grab_focus();
                        });
                    }
                }
                button.set_valign(Align::Center);
                let ctx = Rc::clone(ctx);
                button.connect_clicked(move |_| {
                    if proceeds {
                        connect_and_browse(&ctx);
                    } else if ctx.return_to_sheet {
                        // One level up, not out. The sheet is where the user
                        // chose this host, so it is where they can choose
                        // another one.
                        connect::present(
                            &ctx.tab,
                            ctx.rt.clone(),
                            ctx.target.config_file.clone(),
                            ctx.start.clone(),
                        );
                    } else {
                        ctx.tab.window().close();
                    }
                });
                row.append(&button);
            }
        }
    }
    row
}

// ---------------------------------------------------------------------------
// Acting on the decision
// ---------------------------------------------------------------------------

fn accept(
    ctx: &Rc<Context>,
    offered: OfferedKey,
    error: Label,
    button: Button,
    gate: Option<Entry>,
    connect: bool,
) {
    // An approved write can finish, but it cannot claim a different screen.
    let generation = ctx.tab.generation();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let target = ctx.target.clone();
    ctx.rt.spawn(async move {
        let _ = tx.send(hostkey::trust(&target, &offered).await);
    });

    let ctx = Rc::clone(ctx);
    glib::spawn_future_local(async move {
        let result = rx.await;
        if !ctx.tab.is_current(generation) {
            return;
        }
        if let Some(entry) = gate {
            entry.set_editable(true);
        }
        let outcome = match result {
            Ok(r) => r,
            Err(_) => {
                button.set_sensitive(true);
                error.set_text("The key could not be recorded. Try again.");
                error.set_visible(true);
                return;
            }
        };
        match outcome {
            Ok(()) if connect => connect_and_browse(&ctx),
            Ok(()) => {
                let view = View::recorded(&ctx.target.host, ctx.known_hosts.as_deref());
                let card = card_for(&ctx, &view);
                ctx.tab.show(&card, Chrome::Decision);
            }
            Err(e) => {
                tracing::warn!(cause = %describe(&e), "transport failure");
                button.set_sensitive(true);
                error.set_text(&owlery_transport::plain(&e));
                error.set_visible(true);
            }
        }
    });
}

/// The user is through the host-key gate: open the session and show what is
/// there.
///
/// A second connection, not the probe's. The probe deliberately authenticates
/// with nothing (`PreferredAuthentications=none`) so that no credential is
/// offered before the user has judged the key — which means it cannot be
/// promoted into a working session, and this is the first time Owlery offers
/// anything at all.
fn connect_and_browse(ctx: &Rc<Context>) {
    let back = back_to_sheet(&ctx.tab, &ctx.rt, &ctx.target, &ctx.start);
    ctx.tab.show(
        &busy(&format!("Connecting to {}…", ctx.target.host), back.clone()),
        Chrome::Decision,
    );
    let task = Session::open(
        ctx.rt.clone(),
        ctx.target.clone(),
        ctx.start.remote.clone().unwrap_or_else(|| ".".to_owned()),
    );
    let generation = ctx.tab.track(&task);
    let ctx = Rc::clone(ctx);
    glib::spawn_future_local(async move {
        let outcome = task.await;
        if !ctx.tab.is_current(generation) {
            if let Ok(Ok((session, _, _))) = outcome {
                session.close();
            }
            return;
        }
        match outcome {
            Ok(Ok((session, path, entries))) => {
                tracing::info!(host = %ctx.target.host, %path, items = entries.len(), "connected");
                browser::present(
                    &ctx.tab,
                    session,
                    &ctx.target.host,
                    ctx.target.config_file.clone(),
                    path,
                    &entries,
                    &ctx.start,
                );
            }
            // Already a sentence: `Session::open` walks the cause chain on the
            // runtime side, so every path into the pane reports failures the
            // same way.
            outcome => {
                let host = &ctx.target.host;
                let (step, reason) = match outcome {
                    Ok(Err(OpenError::Connect(reason))) => (Failure::Connect(host), reason),
                    Ok(Err(OpenError::Folder(reason))) => (Failure::Folder(host), reason),
                    _ => (
                        Failure::Connect(host),
                        "The connection attempt did not finish.".into(),
                    ),
                };
                tracing::warn!(%host, %reason, "connect failed");
                ctx.tab.show(
                    &failure(step, &reason, back, Some(ctx.clone())),
                    Chrome::Decision,
                );
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Small helpers, so the builders above read as layout and nothing else
// ---------------------------------------------------------------------------

pub(crate) fn shell(classes: &[&str]) -> GBox {
    let b = GBox::new(Orientation::Vertical, 0);
    for c in classes {
        b.add_css_class(c);
    }
    b
}

/// An icon's meaning belongs to keyboard and screen reader users too.
/// Keep the accessible name and the hover hint together, including when
/// the action changes (for example when the bookmarks pane opens).
pub(crate) fn describe_icon(widget: &impl IsA<gtk4::Widget>, label: &str) {
    let widget = widget.as_ref();
    widget.update_property(&[gtk4::accessible::Property::Label(label)]);
    widget.set_tooltip_text(Some(label));
}

pub(crate) fn text(content: &str, classes: &[&str]) -> Label {
    let label = Label::new(Some(content));
    label.set_xalign(0.0);
    label.set_wrap(true);
    label.set_valign(Align::Start);
    for c in classes {
        label.add_css_class(c);
    }
    label
}

/// Load the widget stylesheet onto `display`, above the theme's colour block.
///
/// Compiled in with `include_str!` rather than read from disk: a stylesheet the
/// app can fail to find is a way for the window to come up unstyled on someone
/// else's machine, and there is nothing here a user is meant to edit.
pub fn install_stylesheet(display: &gtk4::gdk::Display) {
    let provider = gtk4::CssProvider::new();
    provider.load_from_string(include_str!("style.css"));
    gtk4::style_context_add_provider_for_display(
        display,
        &provider,
        gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

thread_local! {
    /// Kept alive for the process. GTK holds its own reference to the provider,
    /// so the styling would survive dropping this — what would not survive is
    /// the ability to *reload* it, which is the whole mechanism `SystemPreference`
    /// will need. Storing it now costs a pointer and saves rediscovering why.
    static THEME: RefCell<Option<owlery_theme::ThemeManager>> = const { RefCell::new(None) };

    /// The preference the manager reads, kept so a user override can drive it.
    static PREFERENCE: RefCell<Option<owlery_theme::SystemPreference>> = const { RefCell::new(None) };

    /// What the user asked for. `System` means the desktop decides; anything
    /// else means the desktop's own changes are ignored, because a person who
    /// picked "Dark" did not pick "dark until something else changes its mind".
    static CHOICE: Cell<owlery_settings::Theme> = const { Cell::new(owlery_settings::Theme::System) };

    /// The last thing the desktop said, kept so that switching back to
    /// "match the desktop" has an answer without asking again — the portal is
    /// another process and a settings dialog should not wait on it.
    static DESKTOP: Cell<owlery_theme::ColorScheme> =
        const { Cell::new(owlery_theme::ColorScheme::NoPreference) };
}

/// Wear `choice`, and remember it for the next desktop change.
///
/// Live, like the desktop's own switch: regenerate the one `@define-color`
/// block and reload the one provider. No restart and no widget rebuild.
pub fn apply_theme(choice: owlery_settings::Theme) {
    use owlery_theme::ColorScheme;
    CHOICE.with(|c| c.set(choice));

    // "Use the desktop's colours" is a different *source*, not a different
    // scheme, so it is handled before the scheme question arises. It still
    // hands the source the desktop's light/dark answer as its fallback, so a
    // machine with no readable theme file lands on the right side of the ramp
    // rather than on a guess.
    if choice == owlery_settings::Theme::Desktop {
        let fallback = match DESKTOP.with(Cell::get) {
            ColorScheme::PrefersLight => owlery_theme::Variant::Light,
            _ => owlery_theme::Variant::Dark,
        };
        // `current()` is None when the desktop publishes no theme file we can
        // find. Falling back to the builtin rather than refusing the mode: the
        // user asked for the desktop's colours and this machine has none to
        // give, which is a reason to look ordinary, not a reason to fail.
        match owlery_theme::desktop::DesktopTheme::current() {
            Some(desktop) => THEME.with(|t| {
                if let Some(manager) = t.borrow_mut().as_mut() {
                    manager.set_source(Box::new(desktop.with_fallback(fallback)));
                }
            }),
            None => {
                tracing::info!("no desktop theme file to read; using the built-in palette");
                set_scheme(DESKTOP.with(Cell::get));
            }
        }
        return;
    }
    // Coming back from Desktop mode: the source has to be put back, or a user
    // who tried it once stays on it for ever whatever they pick afterwards.
    THEME.with(|t| {
        if let Some(manager) = t.borrow_mut().as_mut() {
            PREFERENCE.with(|p| {
                if let Some(preference) = p.borrow().as_ref() {
                    manager.set_source(Box::new(preference.clone()));
                }
            });
        }
    });

    let scheme = match choice {
        // An explicit choice is a preference, stated. It goes in as one rather
        // than as a variant, so there is a single thing the palette is derived
        // from and no second path that could derive it differently.
        owlery_settings::Theme::Light => ColorScheme::PrefersLight,
        owlery_settings::Theme::Dark => ColorScheme::PrefersDark,
        // Back to whatever the desktop last said, which may be the opposite of
        // what was on screen a moment ago — that is what "match the desktop"
        // means.
        owlery_settings::Theme::System => DESKTOP.with(Cell::get),
        // Handled above, and unreachable — but a `_` arm here would silently
        // absorb whatever the next variant is.
        owlery_settings::Theme::Desktop => DESKTOP.with(Cell::get),
    };
    set_scheme(scheme);
}

/// Put `scheme` in front of the theme source and repaint.
///
/// The one place either happens, so "the palette changed" and "the window was
/// repainted" cannot come apart.
fn set_scheme(scheme: owlery_theme::ColorScheme) {
    PREFERENCE.with(|p| {
        if let Some(preference) = p.borrow().as_ref() {
            preference.set_scheme(scheme);
        }
    });
    THEME.with(|t| {
        if let Some(manager) = t.borrow().as_ref() {
            manager.reload();
        }
    });
}

/// Install Owlery's colour tokens and widget styles, following the desktop's
/// light/dark preference.
///
/// The signal is the **appearance portal**, read directly. It used to be
/// `GtkSettings::gtk-application-prefer-dark-theme`, on the belief that a modern
/// desktop fed the portal into it. It does not: that property is a hint an
/// *application* sets to ask GTK for a dark variant, and nothing on the desktop
/// writes it — so it read `false` for ever and "match the desktop" meant "always
/// light", on every machine. Measured on a desktop answering `color-scheme = 1`
/// with `gtk-theme-name = Adwaita-dark`, where GTK still said `false`.
///
/// This is deliberately the *only* thing here that knows where the preference
/// comes from: it updates the shared preference and fires the one internal
/// "theme changed" event, which is `ThemeManager::reload`. Swapping the
/// mechanism later — an inotify watch on Omarchy's `theme.name` for
/// `DesktopTheme` — replaces this and nothing else.
pub fn install_theme(display: &gtk4::gdk::Display, rt: &tokio::runtime::Handle) {
    let preference = owlery_theme::SystemPreference::default();
    let manager = owlery_theme::ThemeManager::install(display, Box::new(preference.clone()));
    THEME.with(|t| *t.borrow_mut() = Some(manager));
    PREFERENCE.with(|p| *p.borrow_mut() = Some(preference));
    install_stylesheet(display);

    // Asked before anything is drawn, and briefly blocking on purpose — see
    // `appearance::read`. A window that appears light and turns dark a moment
    // later looks broken; a fifth of a second of nothing does not.
    let settings = gtk4::Settings::for_display(display);
    let desktop = crate::appearance::read(rt).unwrap_or_else(|| {
        crate::appearance::from_gtk_theme_name(settings.gtk_theme_name().as_deref())
    });
    DESKTOP.with(|d| d.set(desktop));
    tracing::info!(?desktop, "the desktop's colour scheme");

    // Whatever the user chose last time, applied before anything is drawn.
    apply_theme(owlery_settings::Settings::current().theme);

    crate::appearance::watch(rt, move |scheme| {
        DESKTOP.with(|d| d.set(scheme));
        if CHOICE.with(Cell::get) != owlery_settings::Theme::System {
            // The user picked a side. The desktop changing its mind is not a
            // reason to overrule them — but it is still recorded above, so
            // switching back to "match the desktop" has an answer at once.
            return;
        }
        // Live: regenerate the one `@define-color` block and reload the one
        // provider. No restart and no widget rebuild, which is the whole reason
        // colour reaches widgets as a token rather than as a value.
        set_scheme(scheme);
        tracing::info!(?scheme, "the desktop changed its colour scheme");
    });

    // The other half of "match the desktop": its *palette* changing, not its
    // light/dark preference. Only meaningful in Desktop mode, but watched
    // unconditionally — starting the watch when the mode is chosen would mean
    // the first theme swap after choosing it is the one that does not repaint.
    let watching = crate::appearance::watch_desktop_theme(|| {
        if CHOICE.with(Cell::get) != owlery_settings::Theme::Desktop {
            return;
        }
        THEME.with(|t| {
            if let Some(manager) = t.borrow().as_ref() {
                // `DesktopTheme` re-reads the file on every resolution, so the
                // whole repaint is this one call.
                manager.reload();
            }
        });
        tracing::info!("the desktop changed its theme");
    });
    tracing::info!(watching, "watching the desktop theme file");
}

#[cfg(test)]
mod stylesheet_tests {
    use owlery_theme::{Palette, Semantic, Variant};
    use std::collections::BTreeSet;

    /// Every `@token` the stylesheet names must be one the theme defines.
    ///
    /// GTK drops a declaration whose colour it cannot resolve and carries on, so
    /// a typo does not fail, log usefully, or look broken in an obvious way — it
    /// renders one element slightly wrong. The drag icon shipped invisible text
    /// for exactly this reason: `@text_high` and `@surface`, where the palette
    /// says `text_hi` and `bg_raised`. Nothing else in the build could have
    /// caught it, so this does.
    #[test]
    fn the_stylesheet_only_names_colours_the_theme_defines() {
        let palette = Palette::builtin(Variant::Light);
        let defined: BTreeSet<String> = owlery_theme::css::define_colors(
            &palette,
            &Semantic::for_background(palette.bg_window),
        )
        .lines()
        .filter_map(|l| l.strip_prefix("@define-color "))
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_owned)
        .collect();
        assert!(!defined.is_empty(), "no tokens parsed out of define_colors");

        // Comments talk *about* tokens, so they are stripped rather than scanned.
        let raw = include_str!("style.css");
        let mut css = String::with_capacity(raw.len());
        let mut rest = raw;
        while let Some(open) = rest.find("/*") {
            css.push_str(&rest[..open]);
            let after = &rest[open + 2..];
            let Some(close) = after.find("*/") else { break };
            rest = &after[close + 2..];
        }
        css.push_str(rest);

        let mut used: BTreeSet<String> = BTreeSet::new();
        for (i, chunk) in css.split('@').enumerate() {
            if i == 0 {
                continue;
            }
            let name: String = chunk
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            // `@define-color` and `@media` are CSS keywords, not colour uses.
            if name.is_empty() || name == "define" || name == "media" {
                continue;
            }
            used.insert(name);
        }
        assert!(!used.is_empty(), "no @tokens found; did the parse break?");

        let unknown: Vec<&String> = used.difference(&defined).collect();
        assert!(
            unknown.is_empty(),
            "style.css names colours the theme does not define: {unknown:?}\ndefined: {defined:?}"
        );
    }
}
