// SPDX-License-Identifier: GPL-3.0-or-later

//! Saved sync jobs. GTK collects preferences; the daemon owns every run.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    ApplicationWindow, Button, CheckButton, Entry, Label, Orientation, ScrolledWindow, SpinButton,
};
use owlery_daemon::automation::View;
use tokio::runtime::Handle;

use crate::automation_view::Draft;
use crate::window::{shell, text};

#[zbus::proxy(
    interface = "io.owlery.Automation1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait Automation {
    fn add(&self, spec: &str) -> zbus::Result<u64>;
    fn list(&self) -> zbus::Result<String>;
    fn set_enabled(&self, id: u64, enabled: bool) -> zbus::Result<()>;
    fn run_now(&self, id: u64) -> zbus::Result<()>;
    fn remove(&self, id: u64) -> zbus::Result<()>;
}

#[derive(Clone)]
struct Client {
    rt: Handle,
    proxy: AutomationProxy<'static>,
}

impl Client {
    fn call<T: Send + 'static>(
        &self,
        call: impl std::future::Future<Output = zbus::Result<T>> + Send + 'static,
    ) -> tokio::sync::oneshot::Receiver<Result<T, String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.rt.spawn(async move {
            let _ = tx.send(call.await.map_err(crate::bus::describe));
        });
        rx
    }
}

/// Manage existing jobs even without a connected browsing session. When invoked
/// from a browser, the creation form starts with the two folders being viewed.
pub fn present(parent: &ApplicationWindow, rt: &Handle, defaults: Draft) {
    let previous_focus = gtk4::prelude::GtkWindowExt::focus(parent).map(|w| w.downgrade());
    let dialog = crate::dialog::modal(parent, "Scheduled and watched sync", 720);
    let card = shell(&["card", "settings"]);
    let body = shell(&["body"]);
    body.set_spacing(12);
    let heading = text("Scheduled and watched sync", &["headline"]);
    heading.set_xalign(0.0);
    body.append(&heading);
    let promise = text(crate::automation_view::PROMISE, &["explanation"]);
    promise.set_xalign(0.0);
    promise.set_wrap(true);
    body.append(&promise);
    let error = text("Connecting to the transfer daemon…", &["footnote"]);
    error.set_xalign(0.0);
    error.set_wrap(true);
    body.append(&error);
    let jobs = shell(&[]);
    jobs.set_spacing(10);
    body.append(&jobs);

    let form = shell(&[]);
    form.set_spacing(8);
    let title = text("New automation", &["setting"]);
    title.set_xalign(0.0);
    form.append(&title);
    let name = field(&form, "Name", &defaults.name, "Site backup");
    let host = field(&form, "Server", &defaults.host, "SSH alias");
    let local = field(
        &form,
        "Local folder",
        &defaults.local_root,
        "/home/me/project",
    );
    let remote = field(
        &form,
        "Server folder",
        &defaults.remote_root,
        "/srv/project",
    );
    let watch = CheckButton::with_label("Watch local changes continuously");
    form.append(&watch);
    let download = CheckButton::with_label("Copy from the server to this machine");
    form.append(&download);
    let (interval_row, minutes) = number(&form, "Repeat every (minutes)", 1.0, 525600.0, 60.0);
    let (debounce_row, debounce) = number(
        &form,
        "Wait for changes to settle (seconds)",
        2.0,
        3600.0,
        3.0,
    );
    debounce_row.set_visible(false);
    let exclude = field(
        &form,
        "Leave out",
        &defaults.excludes,
        ".git node_modules *.log",
    );
    let overwrite = CheckButton::with_label(crate::automation_view::REPLACE);
    // Wrap the long authorization text, preserving the actual checkbox label
    // and therefore its accessible name.
    if let Some(label) = overwrite.last_child().and_downcast::<Label>() {
        label.set_wrap(true);
    }
    form.append(&overwrite);
    {
        let (download, interval_row, debounce_row) =
            (download.clone(), interval_row.clone(), debounce_row.clone());
        watch.connect_toggled(move |watch| {
            if watch.is_active() {
                download.set_active(false);
            }
            download.set_sensitive(!watch.is_active());
            interval_row.set_visible(!watch.is_active());
            debounce_row.set_visible(watch.is_active());
        });
    }
    let save = Button::with_label("Save and enable automation");
    save.add_css_class("automation-action");
    save.add_css_class("accept");
    save.set_sensitive(false);
    form.append(&save);
    body.append(&form);

    let scroll = ScrolledWindow::new();
    scroll.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
    scroll.set_max_content_height((crate::dialog::room_for_content(parent) - 100).max(240));
    scroll.set_propagate_natural_height(true);
    let viewport = gtk4::Viewport::new(None::<&gtk4::Adjustment>, None::<&gtk4::Adjustment>);
    viewport.set_child(Some(&body));
    scroll.set_child(Some(&viewport));
    crate::dialog::follow_focus(&dialog, &viewport);
    card.append(&scroll);
    let footer = shell(&["footer"]);
    let close = Button::with_label("Close");
    let d = dialog.clone();
    close.connect_clicked(move |_| d.close());
    footer.append(&close);
    card.append(&footer);
    dialog.set_child(Some(&card));
    dialog.present();
    // GTK otherwise chooses Close outside the viewport, so typing a new job's
    // name would do nothing and the first Space could dismiss the whole form.
    name.grab_focus();

    let client: Rc<RefCell<Option<Client>>> = Rc::new(RefCell::new(None));
    let live = Rc::new(Cell::new(true));
    let last = Rc::new(RefCell::new(String::new()));
    let refreshing = Rc::new(Cell::new(false));
    let pending = Rc::new(RefCell::new(HashSet::new()));
    let stopped = Rc::clone(&live);
    dialog.connect_close_request(move |_| {
        stopped.set(false);
        let previous = previous_focus.clone();
        glib::idle_add_local_once(move || {
            if let Some(widget) = previous.and_then(|w| w.upgrade()) {
                widget.grab_focus();
            }
        });
        glib::Propagation::Proceed
    });
    let refresh: Rc<dyn Fn()> = {
        let pending = pending.clone();
        let (client, live, last, refreshing, jobs, error) = (
            client.clone(),
            live.clone(),
            last.clone(),
            refreshing.clone(),
            jobs.clone(),
            error.clone(),
        );
        Rc::new(move || {
            if !live.get() || refreshing.get() {
                return;
            }
            let Some(client) = client.borrow().clone() else {
                return;
            };
            refreshing.set(true);
            let proxy = client.proxy.clone();
            let rx = client.call(async move { proxy.list().await });
            let (live, last, refreshing, jobs, error) = (
                live.clone(),
                last.clone(),
                refreshing.clone(),
                jobs.clone(),
                error.clone(),
            );
            let pending = pending.clone();
            glib::spawn_future_local(async move {
                let result = rx.await;
                refreshing.set(false);
                if !live.get() {
                    return;
                }
                match result {
                    Ok(Ok(json)) => match serde_json::from_str::<Vec<View>>(&json) {
                        Ok(views) if *last.borrow() != json => {
                            *last.borrow_mut() = json;
                            draw_jobs(&jobs, &error, &client, views, &pending, &last);
                        }
                        Ok(_) => {}
                        Err(e) => error.set_text(&format!("Could not read saved automations: {e}")),
                    },
                    Ok(Err(e)) => error.set_text(&e),
                    Err(_) => error.set_text("The daemon did not answer."),
                }
            });
        })
    };
    {
        let (client, error, refresh) = (client.clone(), error.clone(), refresh.clone());
        save.connect_clicked(move |button| {
            let draft = Draft {
                name: name.text().into(),
                host: host.text().into(),
                local_root: local.text().into(),
                remote_root: remote.text().into(),
                watch: watch.is_active(),
                download: download.is_active(),
                minutes: minutes.value_as_int() as u64,
                debounce: debounce.value_as_int() as u64,
                excludes: exclude.text().into(),
                allow_overwrite: overwrite.is_active(),
            };
            let spec = match draft
                .spec()
                .and_then(|s| serde_json::to_string(&s).map_err(|e| e.to_string()))
            {
                Ok(s) => s,
                Err(e) => {
                    error.set_text(&e);
                    return;
                }
            };
            let Some(client) = client.borrow().clone() else {
                return;
            };
            button.set_sensitive(false);
            let proxy = client.proxy.clone();
            let rx = client.call(async move { proxy.add(&spec).await });
            let (button, error, refresh) = (button.clone(), error.clone(), refresh.clone());
            glib::spawn_future_local(async move {
                match rx.await {
                    Ok(Ok(id)) => {
                        error.set_text(&format!("Automation {id} saved and enabled."));
                        refresh();
                    }
                    Ok(Err(e)) => error.set_text(&e),
                    Err(_) => error.set_text("The daemon did not answer."),
                }
                button.set_sensitive(true);
            });
        });
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    let runtime = rt.clone();
    rt.spawn(async move {
        let result = async {
            let conn = crate::bus::session().await.map_err(crate::bus::describe)?;
            let proxy = AutomationProxy::new(&conn)
                .await
                .map_err(crate::bus::describe)?;
            Ok::<_, String>(Client { rt: runtime, proxy })
        }
        .await;
        let _ = tx.send(result);
    });
    let refresh_first = refresh.clone();
    glib::spawn_future_local(async move {
        match rx.await {
            Ok(Ok(connected)) => {
                *client.borrow_mut() = Some(connected);
                save.set_sensitive(true);
                error.set_text("");
                refresh_first();
            }
            Ok(Err(e)) => error.set_text(&format!("Could not reach the transfer daemon: {e}")),
            Err(_) => error.set_text("The daemon did not answer."),
        }
    });
    glib::timeout_add_local(std::time::Duration::from_secs(1), move || {
        if !live.get() {
            return glib::ControlFlow::Break;
        }
        refresh();
        glib::ControlFlow::Continue
    });
}

fn field(parent: &gtk4::Box, label: &str, value: &str, hint: &str) -> Entry {
    let row = shell(&[]);
    row.set_spacing(3);
    let title = text(label, &["setting"]);
    title.set_xalign(0.0);
    row.append(&title);
    let entry = Entry::new();
    entry.add_css_class("prompt");
    entry.set_text(value);
    entry.set_placeholder_text(Some(hint));
    entry.set_hexpand(true);
    title.set_mnemonic_widget(Some(&entry));
    row.append(&entry);
    parent.append(&row);
    entry
}

fn number(
    parent: &gtk4::Box,
    label: &str,
    min: f64,
    max: f64,
    value: f64,
) -> (gtk4::Box, SpinButton) {
    let row = shell(&[]);
    row.set_orientation(Orientation::Horizontal);
    row.set_spacing(10);
    let title = text(label, &["setting"]);
    title.set_xalign(0.0);
    title.set_hexpand(true);
    row.append(&title);
    let value_widget = SpinButton::with_range(min, max, 1.0);
    value_widget.add_css_class("prompt");
    value_widget.set_value(value);
    title.set_mnemonic_widget(Some(&value_widget));
    row.append(&value_widget);
    parent.append(&row);
    (row, value_widget)
}

fn draw_jobs(
    parent: &gtk4::Box,
    error: &Label,
    client: &Client,
    views: Vec<View>,
    pending: &Rc<RefCell<HashSet<u64>>>,
    last: &Rc<RefCell<String>>,
) {
    let focused = parent
        .root()
        .and_downcast::<gtk4::Window>()
        .and_then(|window| gtk4::prelude::GtkWindowExt::focus(&window))
        .map(|widget| widget.widget_name().to_string());
    let mut restore_focus = None;
    while let Some(child) = parent.first_child() {
        parent.remove(&child);
    }
    if views.is_empty() {
        let empty = text("No saved automations yet.", &["footnote"]);
        empty.set_xalign(0.0);
        parent.append(&empty);
    }
    for view in views {
        let row = shell(&["panel"]);
        row.set_spacing(4);
        let name = text(&view.spec.name, &["setting"]);
        name.set_xalign(0.0);
        row.append(&name);
        let detail = text(&crate::automation_view::description(&view), &["footnote"]);
        detail.set_xalign(0.0);
        detail.set_wrap(true);
        row.append(&detail);
        let status = text(&view.status, &["footnote"]);
        status.set_xalign(0.0);
        status.set_wrap(true);
        row.append(&status);
        let buttons = shell(&[]);
        buttons.set_orientation(Orientation::Horizontal);
        buttons.set_spacing(8);
        for (label, action) in [
            (if view.enabled { "Pause" } else { "Resume" }, 0),
            ("Run now", 1),
            ("Remove", 2),
        ] {
            let button = Button::with_label(label);
            button.add_css_class("automation-action");
            let key = format!("automation-{}-{action}", view.id);
            button.set_widget_name(&key);
            if focused.as_deref() == Some(&key) {
                restore_focus = Some(button.clone());
            }
            let (pending, last) = (pending.clone(), last.clone());
            let (client, error) = (client.clone(), error.clone());
            let (id, enabled) = (view.id, view.enabled);
            button.connect_clicked(move |_| {
                if !pending.borrow_mut().insert(id) {
                    return;
                }
                // Insensitivity clears GTK's focus before the polling redraw
                // can remember this action. Keep it focusable; the pending set
                // rejects duplicate keyboard and pointer requests for the job.
                error.set_text("Updating automation…");
                let proxy = client.proxy.clone();
                let rx = client.call(async move {
                    match action {
                        0 => proxy.set_enabled(id, !enabled).await,
                        1 => proxy.run_now(id).await,
                        _ => proxy.remove(id).await,
                    }
                });
                let (error, pending, last) = (error.clone(), pending.clone(), last.clone());
                glib::spawn_future_local(async move {
                    match rx.await {
                        Ok(Ok(())) => error.set_text(""),
                        Ok(Err(e)) => error.set_text(&e),
                        Err(_) => error.set_text("The daemon did not answer."),
                    }
                    pending.borrow_mut().remove(&id);
                    last.borrow_mut().clear();
                });
            });
            buttons.append(&button);
        }
        row.append(&buttons);
        parent.append(&row);
    }
    if let Some(button) = restore_focus {
        button.grab_focus();
    }
}
