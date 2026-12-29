// SPDX-License-Identifier: GPL-3.0-or-later

//! Answering `ssh` when it asks for a password.
//!
//! The daemon is the credential authority — it holds them, and it is what
//! `owlery-askpass` talks to — but it has no way to ask a person anything. This
//! is the other half: subscribe to its `SecretNeeded` signal, put the question
//! on screen, and send the answer back.
//!
//! Started once at launch rather than when a pane opens, because the first
//! prompt usually arrives *during* the very first connection, before there is
//! anything else on screen to attach it to.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{Align, ApplicationWindow, Button, CheckButton, Entry, Image, Orientation};
use tokio::runtime::Handle;

use crate::secret_view::{self, Prompt, Retention};
use crate::window::{shell, text};

#[zbus::proxy(
    interface = "io.owlery.Secrets1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait Secrets {
    fn provide_secret(&self, id: u64, secret: &str, remember: bool) -> zbus::Result<()>;
    fn cancel_secret(&self, id: u64) -> zbus::Result<()>;
    fn credential_uses(&self, tag: &str) -> zbus::Result<u64>;
    fn retry_secret(&self, tag: &str, before: u64) -> zbus::Result<bool>;
    fn ask(&self, tag: &str, prompt: &str) -> zbus::Result<String>;
    fn pending(&self) -> zbus::Result<Vec<u64>>;
    fn pending_questions(&self) -> zbus::Result<Vec<(u64, String, String)>>;
    fn vault_status(&self) -> zbus::Result<(bool, u32, bool)>;
    fn change_master_password(&self) -> zbus::Result<()>;
    fn remove_vault(&self) -> zbus::Result<u32>;

    #[zbus(signal)]
    fn secret_needed(&self, id: u64, tag: &str, prompt: &str) -> zbus::Result<()>;
}

/// One question from the daemon.
struct Question {
    // A restarted daemon can reuse an id for a completely different host.
    // Replies, refusals and polls must all go to the issuing connection.
    issuer: SecretsProxy<'static>,
    id: u64,
    tag: String,
    prompt: String,
}

/// Track only authentication, not the first directory listing. A missing
/// folder says nothing about the password. An older or absent daemon must
/// not prevent connecting with an agent or an unencrypted key.
pub async fn credential_uses(host: &str) -> Option<u64> {
    let conn = crate::bus::session().await.ok()?;
    SecretsProxy::new(&conn)
        .await
        .ok()?
        .credential_uses(host)
        .await
        .ok()
}

pub async fn retry_after(host: &str, before: Option<u64>) {
    let Some(before) = before else { return };
    if let Ok(conn) = crate::bus::session().await {
        if let Ok(proxy) = SecretsProxy::new(&conn).await {
            if proxy.retry_secret(host, before).await.unwrap_or(false) {
                tracing::info!(host, "will ask again after a failed connection");
            }
        }
    }
}

/// A password for `tag`, from the daemon — remembered, or asked for.
///
/// The same call `owlery-askpass` makes on `ssh`'s behalf, made here for the
/// window's own FTP session, which has no askpass to make it. The daemon puts
/// the question on screen through `watch` like any other and this waits, on
/// the runtime, for the human; nothing on the main thread is blocked.
pub async fn password_for(tag: &str, prompt: &str) -> Result<String, String> {
    let conn = crate::bus::session().await.map_err(crate::bus::describe)?;
    let proxy = SecretsProxy::new(&conn)
        .await
        .map_err(crate::bus::describe)?;
    proxy.ask(tag, prompt).await.map_err(crate::bus::describe)
}

/// Whether there is a vault, how many passwords it holds, and whether it is
/// open — `None` when the daemon cannot be reached.
pub fn vault_status(rt: &Handle) -> tokio::sync::oneshot::Receiver<Option<(bool, u32, bool)>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    rt.spawn(async move {
        let status = match crate::bus::session().await {
            Ok(conn) => match SecretsProxy::new(&conn).await {
                Ok(proxy) => proxy.vault_status().await.ok(),
                Err(_) => None,
            },
            Err(_) => None,
        };
        let _ = tx.send(status);
    });
    rx
}

/// Ask the daemon to change the master password. The prompts it needs —
/// the unlock if the vault is locked, then the new password — arrive through
/// `watch` like any other question, so nothing here waits for them.
pub fn change_master(rt: &Handle) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    rt.spawn(async move {
        let result = async {
            let conn = crate::bus::session().await.map_err(crate::bus::describe)?;
            let proxy = SecretsProxy::new(&conn)
                .await
                .map_err(crate::bus::describe)?;
            proxy
                .change_master_password()
                .await
                .map_err(crate::bus::describe)
        }
        .await;
        let _ = tx.send(result);
    });
    rx
}

/// Remove the vault and every password in it; how many went.
pub fn remove_vault(rt: &Handle) -> tokio::sync::oneshot::Receiver<Result<u32, String>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    rt.spawn(async move {
        let result = async {
            let conn = crate::bus::session().await.map_err(crate::bus::describe)?;
            let proxy = SecretsProxy::new(&conn)
                .await
                .map_err(crate::bus::describe)?;
            proxy.remove_vault().await.map_err(crate::bus::describe)
        }
        .await;
        let _ = tx.send(result);
    });
    rx
}

/// The unique destination does not move when the daemon restarts.
async fn issuer(
    conn: &zbus::Connection,
    owner: zbus::names::OwnedUniqueName,
) -> zbus::Result<SecretsProxy<'static>> {
    SecretsProxy::builder(conn).destination(owner).build().await
}

async fn unanswered(
    conn: &zbus::Connection,
) -> zbus::Result<(zbus::names::OwnedUniqueName, Vec<Question>)> {
    let bus = zbus::fdo::DBusProxy::new(conn).await?;
    let owner = bus
        .get_name_owner(
            owlery_daemon::BUS_NAME
                .try_into()
                .expect("valid daemon name"),
        )
        .await?;
    let pinned = issuer(conn, owner.clone()).await?;
    let pending = pinned
        .pending_questions()
        .await?
        .into_iter()
        .map(|(id, tag, prompt)| Question {
            issuer: pinned.clone(),
            id,
            tag,
            prompt,
        })
        .collect();
    Ok((owner, pending))
}

/// Watch for credential prompts and answer them, for as long as `parent` lives.
pub fn watch(rt: Handle, parent: &ApplicationWindow) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Question>();
    let handle = rt.clone();
    rt.spawn(async move {
        let Ok(conn) = crate::bus::session().await else {
            return;
        };
        let Ok(proxy) = SecretsProxy::new(&conn).await else {
            // No daemon. Nothing to answer, and the queue panel already says so.
            return;
        };
        let Ok(mut stream) = proxy.receive_secret_needed().await else {
            return;
        };
        // Subscribe first, then recover the prompts issued with no window
        // open. Only those ids can also be waiting in the signal stream.
        let mut recovered = std::collections::HashSet::new();
        if let Ok((owner, pending)) = unanswered(&conn).await {
            for question in pending {
                recovered.insert((owner.clone(), question.id));
                if tx.send(question).is_err() {
                    return;
                }
            }
        }
        use futures::StreamExt as _;
        while let Some(signal) = stream.next().await {
            let Ok(args) = signal.args() else { continue };
            let header = signal.message().header();
            let Some(sender) = header.sender() else {
                continue;
            };
            let owner: zbus::names::OwnedUniqueName = sender.clone().into();
            if recovered.remove(&(owner.clone(), *args.id())) {
                continue;
            }
            let Ok(issuer) = issuer(&conn, owner).await else {
                continue;
            };
            if tx
                .send(Question {
                    issuer,
                    id: *args.id(),
                    tag: args.tag().to_string(),
                    prompt: args.prompt().to_string(),
                })
                .is_err()
            {
                return;
            }
        }
    });

    let parent = parent.clone();
    glib::spawn_future_local(async move {
        while let Some(question) = rx.recv().await {
            ask(&handle, &parent, question);
        }
    });
}

/// The checkbox is always off initially. Offer it only for questions the
/// service can save. Single-use answers have no retention options.
fn remember_choice(body: &gtk4::Box, kind: secret_view::Kind) -> Option<CheckButton> {
    if !kind.offers_remember() {
        return None;
    }
    let settings = owlery_settings::Settings::current();
    let Some(label) = kind.remember_label(settings.save_passwords) else {
        body.append(&text(
            "Saving is off in Settings. The transfer service keeps this in memory until it stops.",
            &["footnote"],
        ));
        return None;
    };
    let button = CheckButton::with_label(label);
    let retention = text(
        &secret_view::retention_sentence(Retention::Session),
        &["footnote"],
    );
    body.append(&button);
    body.append(&retention);
    button.connect_toggled(move |b| {
        retention.set_text(&secret_view::retention_sentence(if b.is_active() {
            Retention::of(owlery_settings::Settings::current().password_store)
        } else {
            Retention::Session
        }));
    });
    Some(button)
}

/// A connection can succeed even though the requested save failed. The
/// prompt has already closed and the window may now show a different tab.
fn credential_notice(parent: &ApplicationWindow, reason: &str) {
    let dialog = crate::dialog::modal(parent, "Credential notice", 460);
    let card = shell(&["card"]);
    let body = shell(&["body"]);
    body.set_spacing(10);
    let (headline, detail) = reason
        .split_once(". ")
        .filter(|(first, rest)| first.len() < 90 && !rest.is_empty())
        .unwrap_or(("Credential notice", reason));
    body.append(&text(headline, &["headline"]));
    let message = text(detail, &["explanation"]);
    message.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    body.append(&message);
    card.append(&body);
    let footer = shell(&["footer"]);
    let ok = Button::with_label("Close");
    ok.add_css_class("suggested");
    ok.set_halign(Align::End);
    let weak = dialog.downgrade();
    ok.connect_clicked(move |_| {
        if let Some(dialog) = weak.upgrade() {
            dialog.close();
        }
    });
    footer.append(&ok);
    card.append(&footer);
    dialog.set_child(Some(&card));
    dialog.present();
    ok.grab_focus();
}

/// Put one question on screen.
///
/// Three shapes from one function: a host's password (one field, a remember
/// box), the vault's master password (one field, no box — the master password
/// is the remembering), and a *new* master password (two fields that must
/// agree, and a warning that there is no way back). Which is which is
/// `secret_view`'s call; this only lays the widgets out.
fn ask(rt: &Handle, parent: &ApplicationWindow, question: Question) {
    let prompt = Prompt::of(&question.tag, &question.prompt);
    tracing::info!(id = question.id, tag = %question.tag, kind = ?prompt.kind, "asking for a credential");

    let dialog = crate::dialog::modal(parent, prompt.window_title(), 460);
    retire_abandoned_prompt(rt, &dialog, question.id, question.issuer.clone());

    let card = shell(&["card"]);

    let band = shell(&["band"]);
    band.set_orientation(Orientation::Horizontal);
    band.set_spacing(15);
    let icon = Image::from_icon_name("dialog-password-symbolic");
    icon.set_valign(Align::Start);
    band.append(&icon);
    let column = shell(&[]);
    column.set_spacing(6);
    column.set_hexpand(true);
    let title = text(&prompt.title, &["headline"]);
    title.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    column.append(&title);
    let detail = text(&prompt.detail, &["explanation"]);
    detail.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    detail.set_xalign(0.0);
    column.append(&detail);
    band.append(&column);
    card.append(&band);

    let body = shell(&["body"]);
    body.set_spacing(10);

    let password_entry = |placeholder: Option<&str>| {
        let entry = Entry::new();
        // `prompt`, not `address`: the class that carries the focus-ring fix
        // for every entry that is not the connect sheet's.
        entry.add_css_class("prompt");
        // The whole point of this widget: never render the characters.
        entry.set_visibility(false);
        entry.set_input_purpose(gtk4::InputPurpose::Password);
        entry.set_activates_default(false);
        entry.set_placeholder_text(placeholder);
        entry
    };

    let entry = password_entry(prompt.placeholder());
    entry.update_property(&[gtk4::accessible::Property::Label(&prompt.title)]);
    entry.connect_map(|e| {
        e.grab_focus();
    });
    body.append(&entry);

    // The second field, only when a password is being chosen.
    let confirm_entry = prompt.kind.confirms().then(|| {
        let again = password_entry(Some("The same password again"));
        again.update_property(&[gtk4::accessible::Property::Label("Confirm master password")]);
        body.append(&again);
        again
    });

    let confirm = Button::with_label(prompt.confirm_label());
    confirm.add_css_class("suggested");
    confirm.set_valign(Align::Center);

    let remember = remember_choice(&body, prompt.kind);

    if let Some(again) = &confirm_entry {
        let warning = text(secret_view::vault_create_sentence(), &["footnote"]);
        warning.set_wrap(true);
        warning.set_xalign(0.0);
        body.append(&warning);
        // The mismatch line, shown only when there is one; the button follows
        // the same rule.
        let note = text("", &["footnote", "error"]);
        note.set_wrap(true);
        note.set_xalign(0.0);
        note.set_visible(false);
        body.append(&note);
        confirm.set_sensitive(false);
        let check = {
            let first = entry.clone();
            let second = again.clone();
            let button = confirm.clone();
            move || {
                let readiness = secret_view::Readiness::of(&first.text(), &second.text());
                button.set_sensitive(readiness.ready());
                match readiness.note() {
                    Some(line) => {
                        note.set_text(line);
                        note.set_visible(true);
                    }
                    None => note.set_visible(false),
                }
            }
        };
        let c = check.clone();
        entry.connect_changed(move |_| c());
        again.connect_changed(move |_| check());
    }
    card.append(&body);

    let footer = shell(&["footer"]);
    footer.set_orientation(Orientation::Horizontal);
    footer.set_spacing(10);
    let spacer = shell(&[]);
    spacer.set_hexpand(true);
    footer.append(&spacer);

    // Whether the daemon has been told anything yet. Closing the window without
    // an answer must still *cancel*, or `ssh` waits three minutes for a dialog
    // that is no longer on screen.
    let answered = Rc::new(RefCell::new(false));

    let cancel = Button::with_label("Cancel");
    cancel.set_valign(Align::Center);
    let d = dialog.clone();
    cancel.connect_clicked(move |_| d.close());
    footer.append(&cancel);
    footer.append(&confirm);
    card.append(&footer);

    let submit = {
        let parent = parent.downgrade();
        let rt = rt.clone();
        let entry = entry.clone();
        let confirm_entry = confirm_entry.clone();
        let dialog = dialog.clone();
        let answered = Rc::clone(&answered);
        let remember = remember.clone();
        let id = question.id;
        let proxy = question.issuer.clone();
        move || {
            // Enter in either field of a create prompt must not send a
            // password the button would have refused.
            if let Some(again) = &confirm_entry {
                if !secret_view::Readiness::of(&entry.text(), &again.text()).ready() {
                    return;
                }
            }
            let secret = entry.text().to_string();
            let keep = remember.as_ref().is_some_and(CheckButton::is_active);
            *answered.borrow_mut() = true;
            let proxy = proxy.clone();
            let response = rt.spawn(async move { proxy.provide_secret(id, &secret, keep).await });
            let parent = parent.clone();
            glib::spawn_future_local(async move {
                let reason = match response.await {
                    Ok(Ok(())) => return,
                    Ok(Err(e)) => crate::bus::describe(e),
                    Err(_) => {
                        "The credential request stopped. Reopen Owlery and try again.".to_owned()
                    }
                };
                if let Some(parent) = parent.upgrade().filter(|w| w.is_visible()) {
                    credential_notice(&parent, &reason);
                }
            });
            dialog.close();
        }
    };

    let s = submit.clone();
    confirm.connect_clicked(move |_| s());
    // Enter submits. It is the only thing it could mean in a one-field dialog,
    // and a password box where Enter does nothing is a password box people
    // retype into. In the two-field dialog Enter in the first field moves on
    // to the second, which is what every "confirm your password" form does.
    match &confirm_entry {
        Some(again) => {
            let a = again.clone();
            entry.connect_activate(move |_| {
                a.grab_focus();
            });
            again.connect_activate(move |_| submit());
        }
        None => {
            entry.connect_activate(move |_| submit());
        }
    }

    let rt = rt.clone();
    let id = question.id;
    let proxy = question.issuer;
    dialog.connect_close_request(move |_| {
        // Clear both hidden entries on every exit, including cancellation.
        entry.set_text("");
        if let Some(again) = &confirm_entry {
            again.set_text("");
        }
        if !*answered.borrow() {
            // Closing without answering is a refusal, and has to be said out
            // loud: otherwise ssh sits on the request until the daemon's
            // timeout, holding a connection open for a dialog that is gone.
            let proxy = proxy.clone();
            rt.spawn(async move {
                let _ = proxy.cancel_secret(id).await;
            });
        }
        glib::Propagation::Proceed
    });

    dialog.set_child(Some(&card));
    dialog.present();
}

/// Closing a queue job also closes its last credential question. Weak window
/// references keep this polling task from retaining a dismissed dialog.
fn retire_abandoned_prompt(
    rt: &Handle,
    dialog: &ApplicationWindow,
    id: u64,
    issuer: SecretsProxy<'static>,
) {
    let rt = rt.clone();
    let dialog = dialog.downgrade();
    let busy = Rc::new(std::cell::Cell::new(false));
    glib::timeout_add_local(std::time::Duration::from_secs(1), move || {
        let Some(window) = dialog.upgrade().filter(|w| w.is_visible()) else {
            return glib::ControlFlow::Break;
        };
        drop(window);
        if busy.replace(true) {
            return glib::ControlFlow::Continue;
        }
        let proxy = issuer.clone();
        let poll = rt.spawn(async move {
            use zbus::fdo::Error::{NameHasNoOwner, ServiceUnknown};
            match proxy.pending().await {
                Ok(ids) => !ids.contains(&id),
                Err(zbus::Error::FDO(e)) => matches!(*e, ServiceUnknown(_) | NameHasNoOwner(_)),
                Err(_) => false,
            }
        });
        let dialog = dialog.clone();
        let busy = Rc::clone(&busy);
        glib::spawn_future_local(async move {
            let retired = poll.await.unwrap_or(false);
            busy.set(false);
            if retired {
                if let Some(dialog) = dialog.upgrade() {
                    dialog.close();
                }
            }
        });
        glib::ControlFlow::Continue
    });
}
