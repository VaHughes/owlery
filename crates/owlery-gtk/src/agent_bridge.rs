// SPDX-License-Identifier: GPL-3.0-or-later
//! Explicit sharing and approval controls; no file bytes cross this UI.
use crate::window::{shell, text};
use gtk4::{
    glib, prelude::*, ApplicationWindow, Button, CheckButton, Entry, Label, ScrolledWindow,
};
use owlery_daemon::{
    bridge::{Grant, Started, View},
    commands::Command,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::Rc,
};
use tokio::runtime::Handle;
#[derive(Clone)]
struct Client {
    rt: Handle,
    proxy: zbus::Proxy<'static>,
}
impl Client {
    fn call<T: Send + 'static>(
        &self,
        future: impl std::future::Future<Output = zbus::Result<T>> + Send + 'static,
    ) -> tokio::sync::oneshot::Receiver<Result<T, String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.rt.spawn(async move {
            let _ = tx.send(future.await.map_err(crate::bus::describe));
        });
        rx
    }
}
pub fn present(parent: &ApplicationWindow, rt: &Handle) {
    let dialog = crate::dialog::modal(parent, "Agent Bridge", 760);
    let card = shell(&["card", "settings"]);
    let body = shell(&["body"]);
    body.set_spacing(12);
    let heading = text("Agent Bridge", &["headline"]);
    body.append(&heading);
    let explanation = text(
        "Share a saved SFTP session with a local agent. Every command, including listing files, needs approval here. Disable the bridge to end sharing. Approved transfers continue in the queue after you close this window.",
        &["explanation"],
    );
    explanation.set_wrap(true);
    explanation.set_xalign(0.0);
    body.append(&explanation);
    let status = text("Connecting to the daemon…", &["footnote"]);
    status.set_wrap(true);
    body.append(&status);
    let controls = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let enable = action("_Enable bridge");
    let disable = action("Disab_le bridge");
    controls.append(&enable);
    controls.append(&disable);
    body.append(&controls);
    enable.set_sensitive(false);
    disable.set_sensitive(false);
    let endpoint = text("", &["footnote"]);
    endpoint.set_selectable(true);
    endpoint.set_wrap(true);
    body.append(&endpoint);
    let token = Entry::new();
    token.add_css_class("prompt");
    token.set_placeholder_text(Some("Bearer token is shown only when enabling"));
    token.set_visibility(false);
    token.set_editable(false);
    body.append(&token);
    let token_controls = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let reveal = CheckButton::with_label("Show bearer token");
    let copy = action("_Copy token");
    copy.set_sensitive(false);
    token_controls.append(&reveal);
    token_controls.append(&copy);
    body.append(&token_controls);
    {
        let token = token.clone();
        reveal.connect_toggled(move |check| token.set_visibility(check.is_active()));
    }
    {
        let token = token.clone();
        copy.connect_clicked(move |_| token.clipboard().set_text(&token.text()));
    }
    let profile = Entry::new();
    profile.add_css_class("prompt");
    profile.set_placeholder_text(Some("Exact saved profile name"));
    let label = text("_Profile to share", &["setting"]);
    label.set_use_underline(true);
    label.set_mnemonic_widget(Some(&profile));
    body.append(&label);
    body.append(&profile);
    let share = action("_Share this session");
    share.set_sensitive(false);
    body.append(&share);
    let grants = shell(&[]);
    grants.set_spacing(8);
    body.append(&grants);
    let pending_title = text("Commands awaiting approval", &["setting"]);
    body.append(&pending_title);
    let pending = shell(&[]);
    pending.set_spacing(12);
    body.append(&pending);
    let viewport = gtk4::Viewport::builder().child(&body).build();
    let scroll = ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vexpand(true)
        .propagate_natural_height(true)
        .max_content_height(crate::dialog::room_for_content(parent).min(620))
        .child(&viewport)
        .build();
    crate::dialog::follow_focus(&dialog, &viewport);
    card.append(&scroll);
    let close = action("Close");
    card.append(&close);
    close.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        move |_| dialog.close()
    ));
    dialog.set_child(Some(&card));
    let client: Rc<RefCell<Option<Client>>> = Rc::default();
    {
        let client = client.clone();
        let status = status.clone();
        let endpoint = endpoint.clone();
        let token = token.clone();
        let copy = copy.clone();
        enable.connect_clicked(move |button| {
            let Some(client) = client.borrow().clone() else { return };
            button.set_sensitive(false);
            let proxy = client.proxy.clone();
            let receive = client.call(async move {
                proxy.call::<_, _, String>("Enable", &()).await
            });
            let (status, endpoint, token, copy) =
                (status.clone(), endpoint.clone(), token.clone(), copy.clone());
            let button = button.clone();
            glib::spawn_future_local(async move {
                let result = receive.await
                    .unwrap_or_else(|_| Err("Lost contact with the daemon. Reopen Agent Bridge.".into()))
                    .and_then(|json| serde_json::from_str::<Started>(&json)
                        .map_err(|_| "Could not read the bridge address. Check its status before trying again.".to_owned()));
                match result {
                    Ok(started) => {
                        endpoint.set_text(&started.endpoint);
                        token.set_text(&started.token);
                        copy.set_sensitive(true);
                        status.set_text("Enabled. Share a session below, then give its ID, endpoint and token only to your trusted local agent.");
                    }
                    Err(reason) => {
                        button.set_sensitive(true);
                        status.set_text(&reason);
                    }
                }
            });
        });
    }
    {
        let client = client.clone();
        let status = status.clone();
        disable.connect_clicked(move |button| {
            let Some(client) = client.borrow().clone() else {
                return;
            };
            button.set_sensitive(false);
            let proxy = client.proxy.clone();
            let receive = client.call(async move { proxy.call::<_, _, ()>("Disable", &()).await });
            report(
                receive,
                status.clone(),
                "Bridge disabled. All session grants were revoked.",
                Some(button.clone().upcast()),
            );
        });
    }
    {
        let client = client.clone();
        let status = status.clone();
        share.connect_clicked(move |_| {
            let Some(client) = client.borrow().clone() else {
                return;
            };
            let name = profile.text().to_string();
            let proxy = client.proxy.clone();
            let receive =
                client.call(async move { proxy.call::<_, _, String>("Grant", &(name,)).await });
            report(
                receive,
                status.clone(),
                "Session shared. Every command still requires approval.",
                None,
            );
        });
    }
    let (rt_clone, client_clone, status_clone) = (rt.clone(), client.clone(), status.clone());
    let (tx, rx) = tokio::sync::oneshot::channel();
    rt.spawn(async move {
        let result = async {
            let connection = crate::bus::session().await?;
            let proxy = zbus::Proxy::new_owned(
                connection,
                "io.owlery.Daemon",
                "/io/owlery/Daemon",
                "io.owlery.Bridge1",
            )
            .await?;
            Ok::<_, zbus::Error>(Client {
                rt: rt_clone,
                proxy,
            })
        }
        .await;
        let _ = tx.send(result);
    });
    glib::spawn_future_local(async move {
        match rx.await {
            Ok(Ok(c)) => {
                *client_clone.borrow_mut() = Some(c);
            }
            Ok(Err(e)) => status_clone.set_text(&crate::bus::describe(e)),
            Err(_) => status_clone.set_text("Daemon disconnected"),
        }
    });
    let busy = Rc::new(Cell::new(false));
    let last = Rc::new(RefCell::new(String::new()));
    let weak = dialog.downgrade();
    let initial_focus = enable.clone();
    glib::timeout_add_local(std::time::Duration::from_millis(500), move || {
        let Some(dialog) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        if !dialog.is_visible() {
            return glib::ControlFlow::Break;
        }
        if busy.get() {
            return glib::ControlFlow::Continue;
        }
        let Some(client) = client.borrow().clone() else {
            return glib::ControlFlow::Continue;
        };
        busy.set(true);
        let proxy = client.proxy.clone();
        let receive = client.call(async move { proxy.call::<_, _, String>("Status", &()).await });
        let (busy, last, status, enable, disable, share, endpoint, grants, pending) = (
            busy.clone(),
            last.clone(),
            status.clone(),
            enable.clone(),
            disable.clone(),
            share.clone(),
            endpoint.clone(),
            grants.clone(),
            pending.clone(),
        );
        let (token, copy, reveal) = (token.clone(), copy.clone(), reveal.clone());
        glib::spawn_future_local(async move {
            let received = receive.await;
            busy.set(false);
            match received {
                Ok(Ok(json)) => {
                    if *last.borrow() == json {
                        return;
                    }
                    match serde_json::from_str::<View>(&json) {
                        Ok(view) => {
                            if last.borrow().is_empty() {
                                status.set_text(if view.enabled {
                                    "Enabled. To get a new token, disable and enable the bridge again."
                                } else {
                                    "Disabled. Enable the bridge and share a saved session to accept requests."
                                });
                            }
                            if !view.enabled
                                || endpoint.text().as_str()
                                    != view.endpoint.as_deref().unwrap_or_default()
                            {
                                token.set_text("");
                                copy.set_sensitive(false);
                                reveal.set_active(false);
                            }
                            *last.borrow_mut() = json;
                            enable.set_sensitive(!view.enabled);
                            disable.set_sensitive(view.enabled);
                            share.set_sensitive(view.enabled);
                            endpoint
                                .set_text(view.endpoint.as_deref().unwrap_or("Bridge disabled"));
                            render(&grants, &pending, &client, &status, view);
                        }
                        Err(e) => status.set_text(&e.to_string()),
                    }
                }
                Ok(Err(e)) => status.set_text(&e),
                Err(_) => status.set_text("Daemon disconnected"),
            }
        });
        glib::ControlFlow::Continue
    });
    dialog.present();
    initial_focus.grab_focus();
}
fn action(label: &str) -> Button {
    let button = Button::with_mnemonic(label);
    button.add_css_class("automation-action");
    button
}
fn report<T: Send + 'static>(
    receive: tokio::sync::oneshot::Receiver<Result<T, String>>,
    status: Label,
    success: &'static str,
    disabled: Option<gtk4::Widget>,
) {
    glib::spawn_future_local(async move {
        let reason = match receive.await {
            Ok(Ok(_)) => {
                status.set_text(success);
                return;
            }
            Ok(Err(e)) => e,
            Err(_) => {
                "Lost contact with the daemon. Check Agent activity before trying again.".into()
            }
        };
        if let Some(widget) = disabled {
            widget.set_sensitive(true);
        }
        status.set_text(&reason);
    });
}

/// Grants and requests have immutable, one-use IDs. Retain the corresponding
/// widgets across polls so an unrelated arrival cannot reset a decision,
/// inherit a checked box, or move another command under a pointer press.
fn retain_rows<'a>(list: &gtk4::Box, ids: impl Iterator<Item = &'a str>) -> HashSet<String> {
    let current: HashSet<_> = ids.collect();
    let mut retained = HashSet::new();
    let mut next = list.first_child();
    while let Some(row) = next {
        next = row.next_sibling();
        let id = row.widget_name();
        if current.contains(id.as_str()) {
            retained.insert(id.to_string());
        } else {
            list.remove(&row);
        }
    }
    retained
}

fn session_details(grant: &Grant) -> String {
    format!(
        "{}\n{}:{}\nLocal folder  {}\nSession  {}",
        grant.profile.name, grant.profile.host, grant.profile.remote, grant.profile.local, grant.id
    )
}

fn render(grants: &gtk4::Box, pending: &gtk4::Box, client: &Client, status: &Label, view: View) {
    let shared = retain_rows(grants, view.grants.iter().map(|grant| grant.id.as_str()));
    let waiting = retain_rows(
        pending,
        view.pending.iter().map(|request| request.id.as_str()),
    );
    for grant in &view.grants {
        if shared.contains(&grant.id) {
            continue;
        }
        let row = shell(&[]);
        row.set_widget_name(&grant.id);
        let label = text(&session_details(grant), &["footnote"]);
        label.set_xalign(0.0);
        label.set_wrap(true);
        label.set_selectable(true);
        row.append(&label);
        let revoke = action("Stop sha_ring this session");
        let (client, status) = (client.clone(), status.clone());
        let grant_id = grant.id.clone();
        revoke.connect_clicked(move |button| {
            button.set_sensitive(false);
            let proxy = client.proxy.clone();
            let id = grant_id.clone();
            let receive =
                client.call(async move { proxy.call::<_, _, ()>("Revoke", &(id,)).await });
            report(
                receive,
                status.clone(),
                "Session revoked.",
                Some(button.clone().upcast()),
            );
        });
        row.append(&revoke);
        grants.append(&row);
    }
    if view.pending.is_empty() {
        pending.append(&text("No commands awaiting approval.", &["footnote"]));
    }
    let mut first_deny: Option<Button> = None;
    for request in view.pending {
        if waiting.contains(&request.id) {
            continue;
        }
        let row = shell(&[]);
        row.set_widget_name(&request.id);
        row.set_spacing(6);
        // A bookmark can have several active shares with the same name
        // and different roots. Show the frozen one for this exact request.
        let session = view.grants.iter().find(|grant| grant.id == request.session);
        let details = session.map_or_else(
            || "This session is no longer shared. Deny the command.".to_owned(),
            session_details,
        );
        let location = text(&details, &["footnote"]);
        location.set_xalign(0.0);
        location.set_wrap(true);
        location.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
        location.set_selectable(true);
        row.append(&location);
        let Ok(description) = serde_json::to_string_pretty(&request.command) else {
            row.append(&text(
                "This command could not be displayed. Revoke its session to refuse it.",
                &["error"],
            ));
            pending.append(&row);
            continue;
        };
        let label = text(&description, &["footnote"]);
        label.set_wrap(true);
        label.set_xalign(0.0);
        label.set_selectable(true);
        row.append(&label);
        let replace = CheckButton::with_label("Allow replacing the destination file");
        if session.is_some()
            && matches!(request.command, Command::Copy { .. } | Command::Move { .. })
        {
            row.append(&replace);
        }
        let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        for (name, allow) in [("_Deny", false), ("_Approve this command", true)] {
            if allow && session.is_none() {
                continue;
            }
            let button = action(name);
            if !allow && waiting.is_empty() && first_deny.is_none() {
                first_deny = Some(button.clone());
            }
            let (client, status, id, replace, row) = (
                client.clone(),
                status.clone(),
                request.id.clone(),
                replace.clone(),
                row.downgrade(),
            );
            button.connect_clicked(move |_| {
                let Some(row) = row.upgrade() else { return };
                row.set_sensitive(false);
                let proxy = client.proxy.clone();
                let id = id.clone();
                let replacing = replace.is_active();
                let receive = client.call(async move {
                    proxy
                        .call::<_, _, ()>("Decide", &(id, allow, replacing))
                        .await
                });
                report(
                    receive,
                    status.clone(),
                    if allow {
                        "Command approved. Check Agent activity for its result."
                    } else {
                        "Command denied."
                    },
                    Some(row.upcast()),
                );
            });
            buttons.append(&button);
        }
        row.append(&buttons);
        pending.append(&row);
    }
    if let Some(button) = first_deny {
        // A freshly inserted request has no bounds in the same idle cycle.
        // Wait for its first allocation before focusing the safe default, so
        // follow_focus can reveal the review and both decision buttons.
        button.add_tick_callback(|button, _| {
            if button.height() == 0 {
                return glib::ControlFlow::Continue;
            }
            button.grab_focus();
            glib::ControlFlow::Break
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use owlery_daemon::{bridge::PendingView, commands::Command, queue::Direction};

    #[test]
    #[ignore = "creates GTK controls. Use an isolated desktop and session bus"]
    fn an_arriving_approval_must_not_reset_or_inherit_another_choice() {
        gtk4::init().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let client = runtime.block_on(async {
            Client {
                rt: runtime.handle().clone(),
                proxy: zbus::Proxy::new_owned(
                    zbus::Connection::session().await.unwrap(),
                    "org.freedesktop.DBus",
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                )
                .await
                .unwrap(),
            }
        });
        let requests = |ids: &[&str]| View {
            enabled: true,
            endpoint: None,
            grants: ["first", "second"]
                .into_iter()
                .map(|id| owlery_daemon::bridge::Grant {
                    id: format!("session-{id}"),
                    profile: owlery_daemon::profiles::Bookmark {
                        name: "test".into(),
                        host: "studio".into(),
                        local: format!("/work/{id}"),
                        remote: format!("/srv/{id}"),
                    },
                })
                .collect(),
            pending: ids
                .iter()
                .map(|id| PendingView {
                    id: id.to_string(),
                    session: format!("session-{id}"),
                    created: 1,
                    command: Command::Copy {
                        profile: "test".into(),
                        direction: Direction::Upload,
                        local: id.to_string(),
                        remote: id.to_string(),
                    },
                })
                .collect(),
        };
        let grants = shell(&[]);
        let pending = shell(&[]);
        let status = text("", &[]);
        let draw = |ids: &[&str]| render(&grants, &pending, &client, &status, requests(ids));
        let tick = |row: gtk4::Widget| {
            let mut child = row.first_child();
            while let Some(widget) = child {
                if let Some(check) = widget.downcast_ref::<CheckButton>() {
                    return check.clone();
                }
                child = widget.next_sibling();
            }
            panic!("missing replacement choice");
        };
        draw(&["first"]);
        let first = pending.first_child().unwrap();
        let location = |row: &gtk4::Widget| {
            row.first_child()
                .unwrap()
                .downcast::<Label>()
                .unwrap()
                .text()
                .to_string()
        };
        assert!(location(&first).contains("/work/first"));
        assert!(location(&first).contains("studio:/srv/first"));
        assert!(location(&first).contains("session-first"));
        let original = tick(first.clone());
        original.set_active(true);
        draw(&["second", "first"]);
        assert_eq!(
            first.parent(),
            Some(pending.clone().upcast()),
            "a new request replaced the existing controls"
        );
        assert!(original.is_active());
        let other = if pending.first_child() == Some(first.clone()) {
            pending.last_child()
        } else {
            pending.first_child()
        };
        let other = other.unwrap();
        assert!(location(&other).contains("studio:/srv/second"));
        assert!(!location(&other).contains("/work/first"));
        assert!(!tick(other).is_active());
        draw(&["second"]);
        assert!(first.parent().is_none());
        assert!(!tick(pending.first_child().unwrap()).is_active());
    }
}
