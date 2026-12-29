// SPDX-License-Identifier: GPL-3.0-or-later
//! Select a saved destination, review the fully staged tree, then copy.
use gtk4::{glib, prelude::*};
use gtk4::{ApplicationWindow, CheckButton, DropDown, ScrolledWindow};
use owlery_daemon::remote_copy::{Plan, Request};
use std::{cell::RefCell, rc::Rc};
use tokio::runtime::Handle;
#[zbus::proxy(
    interface = "io.owlery.RemoteCopy1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait RemoteCopy {
    fn prepare(&self, request: &str) -> zbus::Result<String>;
    fn execute(&self, id: &str) -> zbus::Result<()>;
    fn list(&self) -> zbus::Result<String>;
    fn cancel(&self, id: &str) -> zbus::Result<()>;
    fn remove(&self, id: &str) -> zbus::Result<()>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Execute,
    Cancel,
    Remove,
}

fn request_action(
    rt: &Handle,
    id: String,
    action: Action,
) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    rt.spawn(async move {
        let result = async {
            let conn = crate::bus::session().await?;
            let proxy = RemoteCopyProxy::new(&conn).await?;
            match action {
                Action::Execute => proxy.execute(&id).await,
                Action::Cancel => proxy.cancel(&id).await,
                Action::Remove => proxy.remove(&id).await,
            }
        }
        .await;
        let _ = tx.send(result.map_err(crate::bus::describe));
    });
    rx
}

pub fn present(
    parent: &ApplicationWindow,
    rt: &Handle,
    source_host: &str,
    source_root: &str,
    paths: Vec<String>,
) {
    let dialog = crate::dialog::modal(parent, "Copy to another server", 720);
    let body = crate::window::shell(&["card", "body"]);
    let title = crate::window::text("Copy to another server", &["headline"]);
    body.append(&title);
    let note = crate::window::text(
        "Choose a bookmark. Owlery saves a local copy for review and sends it only after you approve. The originals stay on the source server.",
        &["explanation"],
    );
    note.set_wrap(true);
    body.append(&note);
    let sites = crate::bookmarks::Bookmarks::path()
        .map(|p| crate::bookmarks::Bookmarks::load(&p).0)
        .unwrap_or_default();
    let places: Vec<_> = sites
        .items()
        .iter()
        .filter(|r| r.address().is_some())
        .map(|r| r.place().clone())
        .collect();
    let names: Vec<_> = places
        .iter()
        .map(|place| format!("{} · {}:{}", place.name, place.host, place.remote))
        .collect();
    let labels: Vec<_> = names.iter().map(String::as_str).collect();
    let target = DropDown::from_strings(&labels);
    // Saved roots can be much wider than a monitor. Ellipsize the selected
    // label instead of allowing it to widen the whole scrolling form.
    let factory = gtk4::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        let label = gtk4::Label::new(None);
        label.set_xalign(0.0);
        label.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
        label.set_max_width_chars(48);
        item.set_child(Some(&label));
    });
    factory.connect_bind(|_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        let value = item.item().and_downcast::<gtk4::StringObject>().unwrap();
        let label = item.child().and_downcast::<gtk4::Label>().unwrap();
        label.set_text(&value.string());
        label.set_tooltip_text(Some(&value.string()));
    });
    target.set_factory(Some(&factory));

    body.append(&target);
    let replace =
        CheckButton::with_label("Allow replacing existing files (kept-version settings apply)");
    body.append(&replace);
    let status = crate::window::text(
        if places.is_empty() {
            "Save a destination bookmark first."
        } else {
            "Choose a destination and review the selected files."
        },
        &["footnote"],
    );
    status.set_wrap(true);
    body.append(&status);
    let preview = gtk4::TextView::new();
    preview.set_editable(false);
    preview.set_wrap_mode(gtk4::WrapMode::WordChar);
    preview.set_monospace(true);
    preview.set_cursor_visible(false);
    let scroll = ScrolledWindow::builder()
        .min_content_height(160)
        .max_content_height(300)
        .propagate_natural_height(true)
        .child(&preview)
        .build();
    body.append(&scroll);
    let review = crate::dialog::action("Prepare review");
    review.set_sensitive(!places.is_empty() && !paths.is_empty());
    body.append(&review);
    let execute = crate::dialog::action("Copy reviewed files");
    execute.set_sensitive(false);
    body.append(&execute);
    let saved_plans = crate::dialog::action("Saved copy plans…");
    let saved_rt = rt.clone();
    saved_plans.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        move |_| present_saved(&dialog, &saved_rt)
    ));
    body.append(&saved_plans);
    let close = crate::dialog::action("Close");
    close.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        move |_| dialog.close()
    ));
    body.append(&close);
    let viewport = gtk4::Viewport::new(None::<&gtk4::Adjustment>, None::<&gtk4::Adjustment>);
    viewport.set_child(Some(&body));
    let outer = ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .max_content_height(crate::dialog::room_for_content(parent))
        .propagate_natural_height(true)
        .child(&viewport)
        .build();
    dialog.set_child(Some(&outer));
    crate::dialog::follow_focus(&dialog, &viewport);
    dialog.present();
    target.grab_focus();
    let plan: Rc<RefCell<Option<Plan>>> = Rc::new(RefCell::new(None));
    let handle = rt.clone();
    let host = source_host.to_owned();
    let root = source_root.to_owned();
    let saved = plan.clone();
    let reset = (
        review.downgrade(),
        target.clone(),
        replace.clone(),
        preview.clone(),
    );
    let ready = execute.clone();
    let message = status.clone();
    review.connect_clicked(move |button| {
        let Some(destination) = places.get(target.selected() as usize) else {
            message.set_text("Choose a destination bookmark first.");
            return;
        };
        let request = Request {
            source_host: host.clone(),
            source_root: root.clone(),
            destination_host: destination.host.clone(),
            destination_root: destination.remote.clone(),
            paths: paths.clone(),
            replace: replace.is_active(),
        };
        button.set_sensitive(false);
        target.set_sensitive(false);
        replace.set_sensitive(false);
        ready.set_sensitive(false);
        message.set_text("Reading both servers and staging the selected tree…");
        let button = button.clone();
        let target = target.clone();
        let replace = replace.clone();
        let ready = ready.clone();
        let message = message.clone();
        let preview = preview.clone();
        let saved = saved.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        handle.spawn(async move {
            let result = async {
                let conn = crate::bus::session().await.map_err(crate::bus::describe)?;
                let proxy = RemoteCopyProxy::new(&conn)
                    .await
                    .map_err(crate::bus::describe)?;
                let raw = proxy
                    .prepare(&serde_json::to_string(&request).map_err(|e| e.to_string())?)
                    .await
                    .map_err(crate::bus::describe)?;
                serde_json::from_str::<Plan>(&raw).map_err(|e| e.to_string())
            }
            .await;
            let _ = tx.send(result);
        });
        gtk4::glib::spawn_future_local(async move {
            match rx.await {
                Ok(Ok(plan)) => {
                    preview
                        .buffer()
                        .set_text(&crate::history_view::remote_copy_summary(&plan));
                    message.set_text("Review every path, then approve this exact copy.");
                    *saved.borrow_mut() = Some(plan);
                    ready.set_sensitive(true);
                    ready.grab_focus();
                }
                result => {
                    message.set_text(&match result {
                        Ok(Err(e)) => e,
                        _ => "The daemon disconnected.".into(),
                    });
                    button.set_sensitive(true);
                    target.set_sensitive(true);
                    replace.set_sensitive(true);
                    button.grab_focus();
                }
            }
        });
    });
    let handle = rt.clone();
    execute.connect_clicked(move |button| {
        let Some(plan) = plan.borrow_mut().take() else {
            return;
        };
        button.set_sensitive(false);
        status.set_text("Starting the reviewed copy…");
        let reply = request_action(&handle, plan.id.clone(), Action::Execute);
        let status = status.clone();
        let (review, target, replace, preview) = reset.clone();
        glib::spawn_future_local(async move {
            let result = reply.await;
            let Some(review) = review.upgrade() else {
                return;
            };
            if let Ok(Ok(())) = result {
                status.set_text(&format!(
                    "Copy {} started. You can close this window and follow progress in Transfers.",
                    plan.id
                ));
                return;
            }
            // Another window may have started or discarded this plan. Never
            // reuse an old approval, especially when the reply was lost.
            let reason = match result {
                Ok(Err(reason)) => reason,
                _ => "The daemon did not answer.".into(),
            };
            status.set_text(&format!(
                "{}. Check Saved copy plans before preparing a new review.",
                reason.trim_end_matches('.')
            ));
            preview.buffer().set_text("");
            target.set_sensitive(true);
            replace.set_sensitive(true);
            review.set_sensitive(true);
            review.grab_focus();
        });
    });
}

/// Plans remain inspectable across restarts, including reviewed copies that were
/// never approved. Discarding one touches only its private daemon staging.
pub fn present_saved(parent: &ApplicationWindow, rt: &Handle) {
    let dialog = crate::dialog::modal(parent, "Saved server copies", 760);
    let body = crate::window::shell(&["card", "body"]);
    body.append(&crate::window::text("Saved server copies", &["headline"]));
    let note = crate::window::text(
        "Expand a plan to review its files. Cancelling stops pending work and leaves completed files in place. Discard removes the plan and its local review copies.",
        &["explanation"],
    );
    note.set_wrap(true);
    body.append(&note);
    let status = crate::window::text("Loading…", &["footnote"]);
    status.set_wrap(true);
    body.append(&status);
    let rows = crate::window::shell(&[]);
    body.append(&rows);
    let refresh = crate::dialog::action("Refresh");
    body.append(&refresh);
    let close = crate::dialog::action("Close");
    close.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        move |_| dialog.close()
    ));
    body.append(&close);
    let viewport = gtk4::Viewport::new(None::<&gtk4::Adjustment>, None::<&gtk4::Adjustment>);
    viewport.set_child(Some(&body));
    let scroll = ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .max_content_height(crate::dialog::room_for_content(parent))
        .propagate_natural_height(true)
        .child(&viewport)
        .build();
    dialog.set_child(Some(&scroll));
    crate::dialog::follow_focus(&dialog, &viewport);
    dialog.present();
    let handle = rt.clone();
    refresh.connect_clicked(move |button| {
        button.set_sensitive(false);
        let refresh = button.clone();
        let rows = rows.clone();
        let status = status.clone();
        let actions_rt = handle.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        handle.spawn(async move {
            let result = async {
                let conn = crate::bus::session().await.map_err(crate::bus::describe)?;
                let proxy = RemoteCopyProxy::new(&conn)
                    .await
                    .map_err(crate::bus::describe)?;
                let raw = proxy.list().await.map_err(crate::bus::describe)?;
                serde_json::from_str::<Vec<Plan>>(&raw).map_err(|e| e.to_string())
            }
            .await;
            let _ = tx.send(result);
        });
        gtk4::glib::spawn_future_local(async move {
            let reply = rx.await;
            refresh.set_sensitive(true);
            match reply {
                Ok(Ok(plans)) => {
                    while let Some(child) = rows.first_child() {
                        rows.remove(&child);
                    }
                    status.set_text(&format!("{} saved plans", plans.len()));
                    let mut focus_first = true;
                    for plan in plans {
                        let expander = gtk4::Expander::new(Some(&format!(
                            "{} · {} · {}/{} steps",
                            plan.id,
                            plan.status,
                            plan.next,
                            plan.steps.len()
                        )));
                        if let Some(label) = expander.label_widget().and_downcast::<gtk4::Label>() {
                            label.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
                            label.set_max_width_chars(64);
                            label.set_tooltip_text(Some(&format!("{} · {}", plan.id, plan.status)));
                        }
                        let inside = crate::window::shell(&[]);
                        let detail = crate::window::text(
                            &crate::history_view::remote_copy_summary(&plan),
                            &["footnote"],
                        );
                        detail.set_wrap(true);
                        detail.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
                        detail.set_selectable(true);
                        inside.append(&detail);
                        let actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
                        for (label, operation, visible) in [
                            (
                                "Copy reviewed files",
                                Action::Execute,
                                plan.status == "Awaiting review",
                            ),
                            (
                                "Cancel remaining work",
                                Action::Cancel,
                                plan.status == "Copying",
                            ),
                            (
                                "Discard staged copy…",
                                Action::Remove,
                                plan.status != "Copying",
                            ),
                        ] {
                            if !visible {
                                continue;
                            }
                            let action = crate::dialog::action(label);
                            actions.append(&action);
                            let handle = actions_rt.clone();
                            let id = plan.id.clone();
                            let status = status.clone();
                            let refresh = refresh.downgrade();
                            action.connect_clicked(move |button| {
                                if operation == Action::Remove
                                    && button.label().as_deref() != Some("Confirm discard")
                                {
                                    button.set_label("Confirm discard");
                                    return;
                                }
                                button.set_sensitive(false);
                                let id = id.clone();
                                let status = status.clone();
                                let refresh = refresh.clone();
                                let button = button.clone();
                                let rx = request_action(&handle, id, operation);
                                gtk4::glib::spawn_future_local(async move {
                                    let reply = rx.await;
                                    button.set_sensitive(true);
                                    match reply {
                                        Ok(Ok(())) => {
                                            if let Some(refresh) = refresh.upgrade() {
                                                refresh.emit_clicked();
                                            }
                                        }
                                        Ok(Err(e)) => status.set_text(&e),
                                        Err(_) => status.set_text("The daemon disconnected."),
                                    }
                                });
                            });
                        }
                        inside.append(&actions);
                        expander.set_child(Some(&inside));
                        rows.append(&expander);
                        if focus_first {
                            expander.grab_focus();
                            focus_first = false;
                        }
                    }
                }
                Ok(Err(e)) => status.set_text(&e),
                Err(_) => status.set_text("The daemon disconnected."),
            }
        });
    });
    refresh.emit_clicked();
}
