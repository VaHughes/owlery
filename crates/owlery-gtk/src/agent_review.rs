// SPDX-License-Identifier: GPL-3.0-or-later
//! Searchable agent audit: session attribution, approved command, queued work.
use gtk4::prelude::*;
use gtk4::{ApplicationWindow, Entry, ScrolledWindow};
use owlery_daemon::bridge::AuditEntry;
use tokio::runtime::Handle;
#[zbus::proxy(
    interface = "io.owlery.Bridge1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait Bridge {
    fn audit(&self, limit: u32) -> zbus::Result<String>;
}
#[zbus::proxy(
    interface = "io.owlery.Queue1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait AuditQueue {
    fn list(&self) -> zbus::Result<Vec<owlery_daemon::service::JobView>>;
}
pub fn present(parent: &ApplicationWindow, rt: &Handle) {
    let dialog = crate::dialog::modal(parent, "Agent activity", 820);
    let body = crate::window::shell(&["card", "body"]);
    body.append(&crate::window::text("Agent activity", &["headline"]));
    let info=crate::window::text("Review session permissions and exact commands. Completed commands may have queued transfers; check their job IDs in the queue for final transfer outcomes.",&["explanation"]);
    info.set_wrap(true);
    body.append(&info);
    let filter = Entry::builder()
        .placeholder_text("Filter by session, profile, operation or path")
        .build();
    filter.add_css_class("prompt");
    body.append(&filter);
    let status = crate::window::text("Loading the latest 500 audit events…", &["footnote"]);
    status.set_wrap(true);
    body.append(&status);
    let rows = crate::window::shell(&[]);
    body.append(&rows);
    let refresh = crate::dialog::action("Refresh");
    let footer = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    footer.set_halign(gtk4::Align::End);
    footer.append(&refresh);
    let close = crate::dialog::action("Close");
    let d = dialog.clone();
    close.connect_clicked(move |_| d.close());
    footer.append(&close);
    body.append(&footer);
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
    filter.grab_focus();
    let entries = std::rc::Rc::new(std::cell::RefCell::new(Vec::<AuditEntry>::new()));
    let jobs = std::rc::Rc::new(std::cell::RefCell::new(Vec::<
        owlery_daemon::service::JobView,
    >::new()));
    let data = entries.clone();
    let filter_jobs = jobs.clone();
    let list = rows.clone();
    filter.connect_changed(move |entry| {
        render(
            &list,
            &data.borrow(),
            &filter_jobs.borrow(),
            entry.text().as_str(),
        )
    });
    let handle = rt.clone();
    refresh.connect_clicked(move |button| {
        button.set_sensitive(false);
        let button = button.clone();
        let status = status.clone();
        let entries = entries.clone();
        let jobs = jobs.clone();
        let rows = rows.clone();
        let filter = filter.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        handle.spawn(async move {
            let result = async {
                let conn = crate::bus::session().await.map_err(crate::bus::describe)?;
                let proxy = BridgeProxy::new(&conn)
                    .await
                    .map_err(crate::bus::describe)?;
                let raw = proxy.audit(500).await.map_err(crate::bus::describe)?;
                let entries =
                    serde_json::from_str::<Vec<AuditEntry>>(&raw).map_err(|e| e.to_string())?;
                let jobs = match AuditQueueProxy::new(&conn).await {
                    Ok(proxy) => proxy.list().await.unwrap_or_default(),
                    Err(_) => Vec::new(),
                };
                Ok::<_, String>((entries, jobs))
            }
            .await;
            let _ = tx.send(result);
        });
        gtk4::glib::spawn_future_local(async move {
            let reply = rx.await;
            button.set_sensitive(true);
            match reply {
                Ok(Ok((data, current_jobs))) => {
                    status.set_text(&format!("{} recent events", data.len()));
                    *entries.borrow_mut() = data;
                    *jobs.borrow_mut() = current_jobs;
                    render(
                        &rows,
                        &entries.borrow(),
                        &jobs.borrow(),
                        filter.text().as_str(),
                    );
                }
                Ok(Err(e)) => status.set_text(&e),
                Err(_) => status.set_text("The daemon disconnected."),
            }
        });
    });
    refresh.emit_clicked();
}
fn render(
    rows: &gtk4::Box,
    entries: &[AuditEntry],
    jobs: &[owlery_daemon::service::JobView],
    filter: &str,
) {
    while let Some(child) = rows.first_child() {
        rows.remove(&child);
    }
    let filter = filter.to_lowercase();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    for entry in entries {
        let text = format!(
            "{}{}",
            crate::history_view::agent_event(entry, now),
            crate::history_view::agent_job_states(&entry.jobs, jobs)
        );
        if !text.to_lowercase().contains(&filter) {
            continue;
        }
        let label = crate::window::text(&text, &["footnote"]);
        label.add_css_class("agent-event");
        label.set_wrap(true);
        label.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
        label.set_selectable(true);
        label.set_xalign(0.0);
        rows.append(&label);
    }
}
