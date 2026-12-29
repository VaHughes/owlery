// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-file kept versions and exact, bounded text comparisons.
use gtk4::prelude::*;
use gtk4::{ApplicationWindow, Orientation, ScrolledWindow, TextView};
use owlery_daemon::{
    history_detail::{Difference, Version},
    service::OperationView,
};
use tokio::runtime::Handle;

#[zbus::proxy(
    interface = "io.owlery.History1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait History {
    fn versions_for_operation(&self, id: u64) -> zbus::Result<String>;
    fn diff_version(&self, id: u64) -> zbus::Result<String>;
    fn undo(&self, id: u64) -> zbus::Result<u64>;
}
pub fn present(parent: &ApplicationWindow, rt: &Handle, operation: &OperationView) {
    let dialog = crate::dialog::modal(parent, "File versions", 780);
    let body = crate::window::shell(&["card", "body"]);
    let heading = crate::window::text(&format!("Versions of {}", operation.path), &["headline"]);
    heading.set_wrap(true);
    heading.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    body.append(&heading);
    let explanation = crate::window::text("Each kept version contains the bytes before that operation. Comparison reads the current file. Restoring replaces it; kept-version settings apply.", &["explanation"]);
    explanation.set_wrap(true);
    body.append(&explanation);
    let status = crate::window::text("Loading versions…", &["footnote"]);
    status.set_wrap(true);
    body.append(&status);
    let rows = crate::window::shell(&[]);
    body.append(&rows);
    let content = TextView::new();
    content.set_editable(false);
    content.set_monospace(true);
    content.set_cursor_visible(false);
    content.set_wrap_mode(gtk4::WrapMode::WordChar);
    content.add_css_class("version-diff");
    let scroll = ScrolledWindow::builder()
        .min_content_height(180)
        .max_content_height(260)
        .propagate_natural_height(true)
        .child(&content)
        .build();
    body.append(&scroll);
    let close = crate::dialog::action("Close");
    close.set_halign(gtk4::Align::End);
    let d = dialog.clone();
    close.connect_clicked(move |_| d.close());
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
    let op = operation.clone();
    let handle = rt.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    rt.spawn(async move {
        let result = async {
            let conn = crate::bus::session().await.map_err(crate::bus::describe)?;
            let proxy = HistoryProxy::new(&conn)
                .await
                .map_err(crate::bus::describe)?;
            let raw = proxy
                .versions_for_operation(op.id)
                .await
                .map_err(crate::bus::describe)?;
            serde_json::from_str::<Vec<Version>>(&raw).map_err(|e| e.to_string())
        }
        .await;
        let _ = tx.send(result);
    });
    gtk4::glib::spawn_future_local(async move {
        match rx.await {
            Ok(Ok(versions)) => {
                status.set_text(if versions.is_empty() {
                    "No recorded versions for this path."
                } else {
                    "Select a version to compare or restore."
                });
                let mut focus_first = true;
                for version in versions {
                    let row = gtk4::Box::new(Orientation::Horizontal, 8);
                    let label = crate::window::text(
                        &format!(
                            "Before #{} · {} · {}",
                            version.operation,
                            crate::history_view::ago(
                                version.at,
                                std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map_or(0, |d| d.as_secs())
                            ),
                            if version.available {
                                "kept"
                            } else {
                                "not retained"
                            }
                        ),
                        &["footnote"],
                    );
                    label.set_hexpand(true);
                    label.set_xalign(0.0);
                    row.append(&label);
                    let compare = crate::dialog::action("Compare with current");
                    compare.set_sensitive(version.available);
                    row.append(&compare);
                    let restore = crate::dialog::action("Restore…");
                    restore.set_sensitive(version.available);
                    row.append(&restore);
                    rows.append(&row);
                    if version.available && focus_first {
                        compare.grab_focus();
                        focus_first = false;
                    }
                    let compare_handle = handle.clone();
                    let output = content.clone();
                    let compare_status = status.clone();
                    let id = version.operation;
                    compare.connect_clicked(move |button| {
                        button.set_sensitive(false);
                        let button = button.clone();
                        let status = compare_status.clone();
                        let output = output.clone();
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        compare_handle.spawn(async move {
                            let result = async {
                                let conn =
                                    crate::bus::session().await.map_err(crate::bus::describe)?;
                                let proxy = HistoryProxy::new(&conn)
                                    .await
                                    .map_err(crate::bus::describe)?;
                                let raw =
                                    proxy.diff_version(id).await.map_err(crate::bus::describe)?;
                                serde_json::from_str::<Difference>(&raw).map_err(|e| e.to_string())
                            }
                            .await;
                            let _ = tx.send(result);
                        });
                        gtk4::glib::spawn_future_local(async move {
                            let reply = rx.await;
                            button.set_sensitive(true);
                            match reply {
                                Ok(Ok(diff)) => output.buffer().set_text(&format!(
                                    "--- {}\n+++ {}\n{}",
                                    diff.old_label, diff.new_label, diff.text
                                )),
                                Ok(Err(e)) => status.set_text(&e),
                                Err(_) => status.set_text("The daemon disconnected."),
                            }
                        });
                    });
                    let handle = handle.clone();
                    let status = status.clone();
                    restore.connect_clicked(move |button| {
                        if button.label().as_deref() != Some("Confirm restore") {
                            button.set_label("Confirm restore");
                            return;
                        }
                        button.set_sensitive(false);
                        let status = status.clone();
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        handle.spawn(async move {
                            let result = async {
                                let conn = crate::bus::session().await?;
                                HistoryProxy::new(&conn).await?.undo(id).await
                            }
                            .await;
                            let _ = tx.send(result);
                        });
                        gtk4::glib::spawn_future_local(async move {
                            status.set_text(&match rx.await {
                                Ok(Ok(0)) => "Restored; the displaced version was kept.".into(),
                                Ok(Ok(id)) => format!("Restore queued as job {id}."),
                                Ok(Err(e)) => e.to_string(),
                                Err(_) => "The daemon disconnected.".into(),
                            });
                        });
                    });
                }
            }
            Ok(Err(e)) => status.set_text(&e),
            Err(_) => status.set_text("The daemon disconnected."),
        }
    });
}
