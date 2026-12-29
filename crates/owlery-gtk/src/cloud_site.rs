// SPDX-License-Identifier: GPL-3.0-or-later

use crate::window::{shell, text};
use gtk4::prelude::*;
use gtk4::{ApplicationWindow, Button, DropDown, Entry};
use owlery_transport::{S3Address, S3Provider};

pub fn present(parent: &ApplicationWindow, chosen: impl Fn(String) + 'static) {
    let dialog = crate::dialog::modal(parent, "S3-compatible storage", 540);
    let card = shell(&["card", "settings"]);
    let body = shell(&["body"]);
    body.set_spacing(10);
    body.append(&text("S3-compatible storage", &["headline"]));
    let explanation = text("Owlery asks for your secret access key when you connect. After connecting, press Ctrl+D to save this site.", &["explanation"]);
    explanation.set_wrap(true);
    explanation.set_xalign(0.0);
    body.append(&explanation);
    let provider = DropDown::from_strings(&[
        "Amazon S3",
        "Cloudflare R2",
        "Backblaze B2",
        "Wasabi",
        "MinIO / custom endpoint",
        "DigitalOcean Spaces",
    ]);
    let provider_label = text("_Provider", &["setting"]);
    provider_label.set_use_underline(true);
    provider_label.set_xalign(0.0);
    provider_label.set_mnemonic_widget(Some(&provider));
    body.append(&provider_label);
    body.append(&provider);
    let field = |label: &str, hint: &str| {
        let title = text(label, &["setting"]);
        title.set_xalign(0.0);
        title.set_use_underline(true);
        let entry = Entry::new();
        entry.add_css_class("prompt");
        entry.set_placeholder_text(Some(hint));
        title.set_mnemonic_widget(Some(&entry));
        body.append(&title);
        body.append(&entry);
        entry
    };
    let key = field("_Access key ID", "Access key identifier, not the secret");
    let bucket = field("_Bucket", "my-bucket");
    let location = field("_Region, R2 account ID, or MinIO endpoint", "us-east-1");
    location.set_text("us-east-1");
    let location_hint = location.clone();
    provider.connect_selected_notify(move |p| {
        location_hint.set_text(match p.selected() {
            1 => "",
            2 => "us-west-004",
            4 => "https://",
            5 => "nyc3",
            _ => "us-east-1",
        });
    });
    let error = text("", &["footnote"]);
    error.set_wrap(true);
    body.append(&error);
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
    footer.set_orientation(gtk4::Orientation::Horizontal);
    footer.set_spacing(8);
    let spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    footer.append(&spacer);
    let cancel = Button::with_mnemonic("_Cancel");
    let d = dialog.clone();
    cancel.connect_clicked(move |_| d.close());
    footer.append(&cancel);
    let use_site = Button::with_mnemonic("_Use this address");
    use_site.add_css_class("suggested");
    let initial_focus = key.clone();
    let d = dialog.clone();
    use_site.connect_clicked(move |_| {
        let provider = match provider.selected() {
            1 => S3Provider::R2,
            2 => S3Provider::B2,
            3 => S3Provider::Wasabi,
            4 => S3Provider::Minio,
            5 => S3Provider::DigitalOcean,
            _ => S3Provider::Aws,
        };
        match S3Address::preset(
            provider,
            key.text().trim(),
            bucket.text().trim(),
            location.text().trim(),
        ) {
            Ok(site) => {
                chosen(site.render());
                d.close();
            }
            Err(e) => error.set_text(&e.to_string()),
        }
    });
    footer.append(&use_site);
    card.append(&footer);
    dialog.set_child(Some(&card));
    dialog.present();
    initial_focus.grab_focus();
}
