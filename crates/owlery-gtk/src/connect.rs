// SPDX-License-Identifier: GPL-3.0-or-later

//! The connect sheet: the first thing you see, and the only screen that has to
//! work before anything is configured.
//!
//! Widgets only — what the list says and where Connect goes are decided in
//! [`crate::connect_view`] and tested without a display.
//!
//! The sheet is built around one asymmetry. Reading the *names* out of an ssh
//! config is instant, so the list appears immediately; asking `ssh -G` what each
//! name resolves to costs a process each, so those answers arrive afterwards and
//! fill in. A sheet that waited for fifty resolutions before drawing anything
//! would feel broken on exactly the configs that most need a picker.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use crate::keys::deliberate_activation;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, Box as GBox, Button, CheckButton, Entry, Image, Label, ListBox, ListBoxRow, Orientation,
    PolicyType, ScrolledWindow, SelectionMode,
};
use owlery_transport::hosts::{self, Resolved};
use owlery_transport::Target;
use tokio::runtime::Handle;

use crate::connect_view::{
    matches, pane_question, provenance, settled_by_connecting, target_for, HostRow,
};
use crate::tabs::Tab;
use crate::tabs_view::{Chrome, Place};
use crate::window::{self, shell, text};

struct Sheet {
    /// The tab this sheet is in. The window it is for is `tab.window()`.
    tab: std::rc::Weak<Tab>,
    rt: Handle,
    config_file: Option<PathBuf>,
    /// Where the pane should open once connected — carried through untouched.
    start: window::Start,
    /// The file the list was actually read from, for the provenance line.
    ///
    /// Separate from `config_file` and that separation is the point: with no
    /// `-F` or `OWLERY_SSH_CONFIG` — the common case — `config_file` is `None`
    /// so that `ssh` reads its own default, but the list still came from
    /// `~/.ssh/config`. Using the same field for both made the sheet say "No ssh
    /// config found" underneath a list of seven hosts.
    read_from: Option<PathBuf>,
    load_generation: Cell<u64>,

    /// The bookmarks followed by SSH aliases, in file order.
    rows: RefCell<Vec<HostRow>>,
    /// The displayed rows. A display name can belong to several sites.
    visible: RefCell<Vec<HostRow>>,

    address: Entry,
    list: ListBox,
    hosts: GBox,
    heading: Label,
    hint: Label,
    note: Label,
    import_status: Label,
    connect: Button,
    /// The "files waiting" group, redrawn when the inbox changes.
    inbox_group: GBox,
    /// The inbox's callback into this sheet; the inbox holds it weakly.
    inbox_watch: RefCell<Option<Rc<dyn Fn()>>>,
}

/// Show the sheet.
pub fn present(tab: &Rc<Tab>, rt: Handle, config_file: Option<PathBuf>, start: window::Start) {
    // A sheet is about no host yet; the strip calls it "Connect".
    tab.set_place(Place::default());

    let sheet = Rc::new(Sheet {
        tab: Rc::downgrade(tab),
        rt: rt.clone(),
        // No `-F` given means ssh reads the user's own config, so that is the
        // one to enumerate. Resolved here rather than in the transport so the
        // sheet can say *which* file it read.
        config_file: config_file.clone(),
        start,
        read_from: config_file.or_else(hosts::default_config_path),
        load_generation: Cell::new(0),
        rows: RefCell::new(Vec::new()),
        visible: RefCell::new(Vec::new()),
        address: Entry::new(),
        list: ListBox::new(),
        hosts: shell(&[]),
        heading: text("SSH HOSTS", &["section-label"]),
        hint: text("", &["explanation"]),
        note: text("Reading SSH hosts…", &["footnote"]),
        import_status: text("", &["explanation"]),
        connect: Button::with_label("Connect"),
        inbox_group: shell(&[]),
        inbox_watch: RefCell::new(None),
    });

    let card = build(&sheet, tab);
    // Another tab may have saved, imported or removed a bookmark.
    card.connect_map(glib::clone!(
        #[weak(rename_to = s)]
        sheet,
        move |_| load(&s)
    ));
    tab.show(&card, Chrome::Decision);
    {
        let weak = Rc::downgrade(&sheet);
        let watch: Rc<dyn Fn()> = Rc::new(move || {
            if let Some(s) = weak.upgrade() {
                draw_inbox(&s);
            }
        });
        crate::inbox::watch(&watch);
        *sheet.inbox_watch.borrow_mut() = Some(watch);
    }
    draw_inbox(&sheet);

    focus_address(&sheet);
    tab.on_close(move || drop(sheet));
}

fn build(sheet: &Rc<Sheet>, tab: &Rc<Tab>) -> GBox {
    let card = shell(&["card", "connect-sheet"]);

    let band = shell(&["band"]);
    band.set_orientation(Orientation::Horizontal);
    band.set_spacing(15);
    let icon = Image::from_icon_name("network-server-symbolic");
    icon.set_valign(Align::Start);
    band.append(&icon);
    let column = shell(&[]);
    column.set_spacing(6);
    column.set_hexpand(true);
    let title = shell(&[]);
    title.set_orientation(Orientation::Horizontal);
    let heading = text("Connect to a server", &["headline"]);
    heading.set_hexpand(true);
    title.append(&heading);
    title.append(&text(owlery_daemon::RELEASE, &["chip"]));
    column.append(&title);
    column.append(&text(
        "For SFTP, enter user@host or an alias from your SSH config.",
        &["explanation"],
    ));
    band.append(&column);
    card.append(&band);

    let form = shell(&["body"]);
    form.set_spacing(13);

    let address_group = shell(&[]);
    address_group.set_spacing(7);
    let label = text("SERVER ADDRESS", &["section-label"]);
    label.set_mnemonic_widget(Some(&sheet.address));
    address_group.append(&label);
    sheet
        .address
        .update_property(&[gtk4::accessible::Property::Label("Server address")]);
    sheet.address.add_css_class("address");
    sheet
        .address
        .set_placeholder_text(Some("alex@files.example.org"));
    // Enter in the address field connects. It is the only thing Enter could
    // sensibly mean here, and a form whose obvious key does nothing teaches the
    // user that the keyboard is not worth trying.
    sheet.address.connect_activate(glib::clone!(
        #[weak(rename_to = s)]
        sheet,
        move |_| connect(&s)
    ));
    // Typing filters the list *and* becomes the target, which is why the two are
    // driven from one handler — they must never disagree about the same text.
    sheet.address.connect_changed(glib::clone!(
        #[weak(rename_to = s)]
        sheet,
        move |_| {
            refilter(&s);
        }
    ));
    address_group.append(&sheet.address);
    address_group.append(&sheet.hint);
    update_connect(sheet);
    form.append(&address_group);
    let body = shell(&[]);
    body.set_spacing(13);
    let cloud = Button::with_label("Set up S3-compatible storage…");
    cloud.add_css_class("small");
    let address = sheet.address.clone();
    let window = tab.window();
    cloud.connect_clicked(move |_| {
        let address = address.clone();
        crate::cloud_site::present(&window, move |url| {
            address.set_text(&url);
            address.grab_focus();
        });
    });
    let setup = shell(&[]);
    setup.set_orientation(Orientation::Horizontal);
    setup.set_spacing(10);
    setup.append(&cloud);
    // Offer the importer only when there are saved sites to read.
    if crate::import::filezilla_path().is_some() || crate::import::putty_dir().is_some() {
        let import = Button::with_label("Import sites…");
        import.add_css_class("small");
        import.connect_clicked(glib::clone!(
            #[weak(rename_to = s)]
            sheet,
            move |_| begin_import(&s)
        ));
        setup.append(&import);
    }

    body.append(&setup);
    sheet.import_status.set_visible(false);
    sheet
        .import_status
        .set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    sheet
        .import_status
        .connect_label_notify(|label| label.set_visible(!label.label().is_empty()));
    body.append(&sheet.import_status);

    sheet.hosts.set_spacing(7);
    // Reserve the rows while the read is pending. A floating window may
    // grow down past the bottom of a small screen without being recentered.
    sheet.hosts.append(&sheet.heading);
    sheet
        .list
        .update_property(&[gtk4::accessible::Property::Label("Bookmarks and SSH hosts")]);

    sheet.list.set_selection_mode(SelectionMode::Single);
    sheet.list.add_css_class("hostlist");
    sheet.list.connect_row_selected(glib::clone!(
        #[weak(rename_to = s)]
        sheet,
        move |_, _| update_connect(&s)
    ));
    // Double-click or Enter on a row connects to it, without a trip to the
    // button — the shortest path through this screen is the one people repeat.
    // A *single* click only selects: it is how you read the list, and this
    // promised double-click while GtkListBox's default gave it single.
    deliberate_activation(&sheet.list);
    sheet.list.connect_row_activated(glib::clone!(
        #[weak(rename_to = s)]
        sheet,
        move |_, row| {
            let Ok(index) = usize::try_from(row.index()) else {
                return;
            };
            let picked = s.visible.borrow().get(index).cloned();
            if let Some(site) = picked {
                go(&s, site.alias, site.bookmark);
            }
        }
    ));

    let scroller = ScrolledWindow::new();
    scroller.set_policy(PolicyType::Never, PolicyType::Automatic);
    scroller.set_min_content_height(102);
    scroller.set_child(Some(&sheet.list));
    scroller.add_css_class("panel");
    sheet.hosts.append(&scroller);
    let saved = shell(&[]);
    saved.set_spacing(6);
    saved.append(&sheet.hosts);
    saved.append(&sheet.note);
    body.append(&saved);

    // Which shape the window should be, asked once ever. Above the restorable
    // tabs and below the list because it is about the window rather than about
    // where you are going — the two groups below it are both "what happens
    // when you connect", and this is not.
    if let Some(question) = pane_question(owlery_settings::Settings::current().pane_mode_chosen) {
        tracing::info!("asking which shape the window should be");
        let group = shell(&[]);
        group.set_spacing(7);
        group.append(&text(question.heading, &["section-label"]));
        let choices = shell(&[]);
        choices.set_spacing(4);
        let mut first: Option<CheckButton> = None;
        for option in question.options {
            let button = CheckButton::with_label(option.label);
            if let Some(first) = &first {
                button.set_group(Some(first));
            } else {
                button.set_active(!option.single);
                first = Some(button.clone());
            }
            button.connect_toggled(move |b| {
                if !b.is_active() {
                    return;
                }
                // Written the moment it is picked, and the window follows at
                // once: this sheet may sit beside a browser in another tab,
                // and a preference that waited for the next launch is one the
                // user cannot tell they have changed. The same rule the
                // settings screen's own toggles follow.
                answer_pane_mode(option.single);
            });
            choices.append(&button);
            let detail = text(option.detail, &["footnote"]);
            detail.set_wrap(true);
            detail.set_xalign(0.0);
            detail.set_margin_start(24);
            detail.set_margin_bottom(4);
            choices.append(&detail);
        }
        group.append(&choices);
        let note = text(question.note, &["footnote"]);
        note.set_wrap(true);
        note.set_xalign(0.0);
        group.append(&note);
        body.append(&group);
    }

    // Last time's tabs, offered once: the first sheet after launch takes them
    // and any later sheet finds nothing, so a Ctrl+T an hour in does not offer
    // to reopen a session that is already open.
    if let Some(ws) = tab.take_restorable() {
        if let Some(offer) = crate::workspace::offer(&ws) {
            tracing::info!(tabs = ws.tabs.len(), "offering last time's tabs");
            let group = shell(&[]);
            group.set_spacing(7);
            group.append(&text("LAST TIME", &["section-label"]));
            let row = shell(&[]);
            row.set_orientation(Orientation::Horizontal);
            row.set_spacing(10);
            let detail = text(&offer.detail, &["explanation"]);
            detail.set_hexpand(true);
            detail.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            detail.set_valign(Align::Center);
            row.append(&detail);
            let reopen = Button::with_label(&offer.button);
            reopen.add_css_class("small");
            reopen.set_valign(Align::Center);
            reopen.connect_clicked(glib::clone!(
                #[weak(rename_to = s)]
                sheet,
                move |_| if let Some(tab) = s.tab.upgrade() {
                    tab.reopen_here(ws.clone());
                }
            ));
            row.append(&reopen);
            group.append(&row);
            body.append(&group);
        }
    }

    // Files dropped on the icon before there was anywhere to send them. Named
    // here so the user knows the window did not lose them, and offered
    // nowhere: the sheet has no session, and `inbox` says why it never
    // guesses one.
    sheet.inbox_group.set_spacing(7);
    sheet.inbox_group.set_visible(false);
    body.append(&sheet.inbox_group);
    // Keep the address and its hint visible beside a scrolling list. A
    // typed filter still takes precedence over a selected site on Connect.
    // Leave room for the address group, spacing and the form's padding.
    let scroll = ScrolledWindow::new();
    scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
    scroll.set_propagate_natural_height(true);
    scroll.set_max_content_height((crate::dialog::room_for_content(&tab.window()) - 150).max(150));
    scroll.set_child(Some(&body));
    form.append(&scroll);
    card.append(&form);

    let footer = shell(&["footer"]);
    footer.set_orientation(Orientation::Horizontal);
    footer.set_spacing(10);
    // On the left, before the spacer: settings belong on the screen you land
    // on, because "do not save passwords" is a decision people make *before*
    // typing one, not after.
    let settings = Button::with_label("Settings");
    settings.set_valign(Align::Center);
    let window = tab.window();
    let rt = sheet.rt.clone();
    settings.connect_clicked(move |_| crate::settings::present(&window, &rt));
    footer.append(&settings);
    let automation = Button::with_label("Automations");
    let window = tab.window();
    let rt = sheet.rt.clone();
    automation
        .connect_clicked(move |_| crate::automation::present(&window, &rt, Default::default()));
    footer.append(&automation);
    let agents = Button::with_label("Agent access");
    let window = tab.window();
    let rt = sheet.rt.clone();
    agents.connect_clicked(move |_| crate::agent_bridge::present(&window, &rt));
    footer.append(&agents);

    let spacer = shell(&[]);
    spacer.set_hexpand(true);
    footer.append(&spacer);

    let quit = Button::with_label("Quit");
    quit.set_valign(Align::Center);
    let window = tab.window();
    quit.connect_clicked(move |_| window.close());
    footer.append(&quit);

    sheet.connect.add_css_class("suggested");
    sheet.connect.set_valign(Align::Center);
    // Nothing typed and nothing picked means nowhere to go, and a live button
    // that does nothing is worse than a dead one that explains itself.
    sheet.connect.set_sensitive(false);
    sheet.connect.connect_clicked(glib::clone!(
        #[weak(rename_to = s)]
        sheet,
        move |_| connect(&s)
    ));
    footer.append(&sheet.connect);
    card.append(&footer);
    card
}

/// Gather what the other clients have saved, show the plan, and write it if the
/// user agrees.
///
/// The whole act is: read two files Owlery does not own, append to a third that
/// it also does not own, add rows to a fourth that it *does*, and re-read the
/// sheet. Nothing is cached and there is no import state to go stale — running
/// it twice is safe, because a name already in the config and an address
/// already in the sidebar are both skipped rather than duplicated.
///
/// The fourth file is the FTP half. A FileZilla FTP site used to be reported as
/// skipped, and the reason was true while an FTP server had nowhere in
/// `ssh_config` to live; since an address *is* a host string it has somewhere
/// to live that is not `ssh_config` at all, and that place is the sidebar.
fn begin_import(sheet: &Rc<Sheet>) {
    use crate::import::{self, Source};

    // The aliases the config already defines, so the plan can say which sites
    // are already there rather than proposing a duplicate.
    let target = sheet.read_from.clone();
    sheet.import_status.set_text("");
    let Some(target) = target else {
        sheet
            .import_status
            .set_text("No ssh config path to import into on this machine.");
        return;
    };
    let aliases = owlery_transport::hosts::aliases(&target);
    // Read from disk each time rather than held: the sidebar belongs to
    // whichever tab has it open, and a list captured when the sheet was built
    // would propose duplicates of anything bookmarked since.
    let bookmarks_path = crate::bookmarks::Bookmarks::path();
    let bookmarked: Vec<String> = bookmarks_path
        .as_deref()
        .map(|p| crate::bookmarks::Bookmarks::load(p).0)
        .map(|b| {
            b.items()
                .iter()
                .map(|r| r.place().host.clone())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let existing = import::Existing {
        aliases: &aliases,
        bookmarked: &bookmarked,
    };

    let mut sources = Vec::new();
    if let Some(path) = import::filezilla_path() {
        match std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|xml| import::from_filezilla(&xml))
        {
            Ok(sites) => sources.push((Source::FileZilla, sites)),
            // A file we found and could not read is worth saying out loud: the
            // user knows they have FileZilla sites, and silence would read as
            // "Owlery looked and there were none".
            Err(reason) => {
                sheet
                    .import_status
                    .set_text(&format!("Could not read {}: {reason}", path.display()));
                return;
            }
        }
    }
    if let Some(dir) = import::putty_dir() {
        sources.push((Source::PuTTY, import::read_putty(&dir)));
    }
    let plans = import::plan_sources(sources, existing);

    let nothing = plans
        .iter()
        .all(|p| p.add.is_empty() && p.skipped.is_empty());
    if nothing {
        sheet
            .import_status
            .set_text("No saved sites found to import.");
        return;
    }

    let s = Rc::clone(sheet);
    let plans_for_write = plans.clone();
    let Some(tab) = sheet.tab.upgrade() else {
        return;
    };
    crate::import_dialog::ask(&tab.window(), &plans, move |yes| {
        if !yes {
            return;
        }
        let hosts = match import::append_reviewed(&target, &plans_for_write, &today()) {
            Ok(count) => count,
            Err(e) => {
                s.import_status
                    .set_text(&format!("Could not update {}. {e}", target.display()));
                load(&s);
                return;
            }
        };

        let rows = match save_imported_bookmarks(&plans_for_write) {
            Ok(n) => n,
            // The hosts are already in the config at this point and saying
            // nothing about them would be the wrong half of the truth. The
            // sentence reports both, because an import that half worked is
            // exactly when a user needs to know which half.
            Err(e) => {
                load(&s);
                s.import_status.set_text(&format!(
                    "Added {hosts} host{} to {}, but the FTP bookmarks could not be saved: {e}",
                    if hosts == 1 { "" } else { "s" },
                    target.display()
                ));
                return;
            }
        };

        // Re-read rather than adding rows by hand: the sheet's contract is that
        // it shows what is in the file, and a list built from what we *think* we
        // wrote is a second source of truth that can disagree with the first.
        load(&s);
        let mut said = Vec::new();
        if hosts > 0 {
            said.push(format!(
                "Added {hosts} host{} to {}",
                if hosts == 1 { "" } else { "s" },
                target.display()
            ));
        }
        if rows > 0 {
            said.push(format!(
                "Added {} FTP bookmark{}",
                rows,
                if rows == 1 { "" } else { "s" }
            ));
        }
        if said.is_empty() {
            said.push("Nothing to add — everything was already here".to_owned());
        }
        if hosts + rows > 0 {
            s.address.set_text("");
            s.list.unselect_all();
        }
        s.import_status.set_text(&format!("{}.", said.join(". ")));
    });
}

/// Add the FTP half of an import to the bookmark sidebar.
///
/// Load, add, save — deliberately re-loading here rather than reusing the list
/// read a moment ago for the plan: between the two the user agreed to a dialog,
/// and another tab may have saved a bookmark while it was up. The window this
/// leaves open is the dialog's lifetime rather than the sheet's.
///
/// Each row lands where its owner filed it, and the folder is created if the
/// sidebar has not got one by that name. A row whose address is already there
/// is left alone — the plan said so, and this re-checks rather than trusting
/// it, because the list it is checking against is not the one the plan saw.
///
/// # Errors
/// The sentence to show. A bookmarks file that would not parse refuses to be
/// written at all (`Bookmarks::save`), so a corrupt file costs the FTP half of
/// an import and never the bookmarks the user already had.
pub(super) fn save_imported_bookmarks(plans: &[crate::import::Plan]) -> Result<usize, String> {
    use crate::bookmarks::{Bookmark, Bookmarks};

    let wanted: Vec<_> = plans
        .iter()
        .flat_map(crate::import::Plan::to_bookmarks)
        .collect();
    if wanted.is_empty() {
        return Ok(0);
    }
    let path = Bookmarks::path().ok_or("there is nowhere to keep bookmarks on this machine")?;
    let (mut list, complaint) = Bookmarks::load(&path);
    if let Some(complaint) = complaint {
        return Err(complaint);
    }

    let mut added = 0usize;
    for row in wanted {
        if list.items().iter().any(|r| r.place().host == row.address) {
            continue;
        }
        let index = list.save_place(Bookmark {
            name: row.name.to_owned(),
            host: row.address.to_owned(),
            // `.` is what every other route into a session means by "wherever
            // the server puts us" (`window::connect_and_browse`), and it is the
            // only honest answer: FileZilla's own remembered directory is in a
            // length-prefixed encoding of its own, and a folder guessed wrong
            // is a bookmark that opens somewhere the user did not save.
            remote: ".".to_owned(),
            local: crate::local::start_dir().to_string_lossy().into_owned(),
        });
        if let Some(group) = row.group {
            if !list.groups().iter().any(|g| g == group) {
                list.create_group(group);
            }
            list.set_group(index, Some(group));
        }
        added += 1;
    }
    if added != 0 {
        list.save(&path).map_err(|e| e.to_string())?;
        crate::browser::bookmarks_changed(None);
    }
    Ok(added)
}

/// Today, as `YYYY-MM-DD`, for the comment above an imported block.
///
/// Hand-rolled from the epoch rather than adding a date crate for one line: the
/// only consumer is a comment a human reads, and being a day out at a timezone
/// boundary costs nothing there.
fn today() -> String {
    ymd(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()))
}

/// The date `secs` after the epoch, UTC. Split out so the leap-year arithmetic
/// is testable — it is the only part that can be wrong, and it is wrong on
/// exactly the days nobody runs a test.
fn ymd(secs: u64) -> String {
    let days = secs / 86_400;
    let (mut y, mut d) = (1970i64, days as i64);
    loop {
        let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
        let len = if leap { 366 } else { 365 };
        if d < len {
            break;
        }
        d -= len;
        y += 1;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let months = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut m = 0;
    while m < 12 && d >= months[m] {
        d -= months[m];
        m += 1;
    }
    format!("{y:04}-{:02}-{:02}", m + 1, d + 1)
}

/// Read the config, show the names, then ask ssh what they mean.
fn load(sheet: &Rc<Sheet>) {
    let generation = sheet.load_generation.get().wrapping_add(1);
    sheet.load_generation.set(generation);

    let (tx, rx) = tokio::sync::oneshot::channel();
    let read = sheet.read_from.clone();
    // `spawn_blocking`, not `spawn`: this reads files, and one of them could be
    // on a network mount that takes a moment.
    sheet.rt.spawn_blocking(move || {
        use crate::bookmarks::Bookmarks;
        let aliases = read.as_deref().map(hosts::aliases).unwrap_or_default();
        let (bookmarks, problem) = Bookmarks::path()
            .as_deref()
            .map(Bookmarks::load)
            .unwrap_or_default();
        let _ = tx.send((aliases, bookmarks, problem));
    });

    let weak = Rc::downgrade(sheet);
    glib::spawn_future_local(async move {
        let (aliases, bookmarks, problem) = rx.await.unwrap_or_default();
        let Some(sheet) = weak.upgrade() else { return };
        if sheet.load_generation.get() != generation {
            return;
        }
        let mut rows: Vec<_> = bookmarks
            .items()
            .iter()
            .filter_map(HostRow::saved)
            .collect();
        if let Some(message) = problem {
            sheet.import_status.set_text(&message);
        } else if rows.len() != bookmarks.items().len() {
            sheet.import_status.set_text(
                "Some bookmark addresses are invalid. Check bookmarks.json and remove any passwords.",
            );
        }
        rows.extend(aliases.iter().map(|a| HostRow::pending(a)));
        *sheet.rows.borrow_mut() = rows;
        refilter(&sheet);
        resolve_all(&sheet, aliases, generation);
    });
}

/// Ask `ssh -G` about each host, filling rows in as answers arrive.
///
/// One process per host, in order, rather than all at once: a config with
/// eighty entries would otherwise fork eighty `ssh` processes in a burst, and
/// the list is already usable — this only adds detail to it.
fn resolve_all(sheet: &Rc<Sheet>, aliases: Vec<String>, generation: u64) {
    let weak = Rc::downgrade(sheet);
    glib::spawn_future_local(async move {
        for alias in aliases {
            let Some(sheet) = weak.upgrade() else { return };
            let (tx, rx) = tokio::sync::oneshot::channel();
            let target = Target {
                host: alias.clone(),
                config_file: sheet.config_file.clone(),
            };
            sheet.rt.spawn(async move {
                let _ = tx.send(hosts::resolve(&target).await);
            });
            // A host ssh cannot resolve keeps its name and loses its detail:
            // the row still connects, and ssh will say why if it fails.
            drop(sheet);
            if let Ok(Ok(resolved)) = rx.await {
                let Some(sheet) = weak.upgrade() else { return };
                if sheet.load_generation.get() != generation {
                    return;
                }
                apply(&sheet, &alias, &resolved);
            }
        }
    });
}

fn apply(sheet: &Rc<Sheet>, alias: &str, resolved: &Resolved) {
    {
        let mut rows = sheet.rows.borrow_mut();
        let Some(row) = rows
            .iter_mut()
            .find(|r| r.bookmark.is_none() && r.alias == alias)
        else {
            return;
        };
        *row = HostRow::resolved(alias, resolved);
    }
    // Re-render rather than patching one widget: the filter may now match this
    // row for the first time, since it searches what a host resolves to.
    refilter(sheet);
}

/// Rebuild the visible list from `rows` and the current filter.
fn refilter(sheet: &Rc<Sheet>) {
    let filter = sheet.address.text().to_string();
    let rows = sheet.rows.borrow();
    let shown: Vec<&HostRow> = rows.iter().filter(|r| matches(r, &filter)).collect();

    // Keep the selection across a rebuild where the row survives the filter,
    // so typing does not silently move where Connect would go.
    let selected = selected_site(sheet);
    let had_focus = sheet.list.focus_child().is_some();

    while let Some(child) = sheet.list.first_child() {
        sheet.list.remove(&child);
    }
    for row in &shown {
        sheet.list.append(&row_widget(row));
    }
    *sheet.visible.borrow_mut() = shown.iter().copied().cloned().collect();

    if let Some(site) = selected {
        if let Some(i) = shown.iter().position(|r| r.same_site(&site)) {
            if let Some(row) = sheet.list.row_at_index(i as i32) {
                sheet.list.select_row(Some(&row));
                if had_focus {
                    row.grab_focus();
                }
            }
        }
    }

    // Keep the height stable while typing a filter, but a first run
    // with no config should have no empty list taking up the screen.
    sheet.hosts.set_visible(!rows.is_empty());
    let saved = rows.iter().filter(|r| r.bookmark.is_some()).count();
    sheet.heading.set_text(if saved == 0 {
        "SSH HOSTS"
    } else {
        "SAVED SITES"
    });
    if !rows.is_empty() && shown.is_empty() {
        let empty = text("No matching sites.", &["explanation"]);
        empty.set_halign(Align::Center);
        empty.set_valign(Align::Center);
        sheet.list.set_placeholder(Some(&empty));
    }
    let path = &sheet.read_from;
    let config = match path.as_deref() {
        Some(p)
            if sheet.config_file.is_none()
                && Some(p) == hosts::default_config_path().as_deref() =>
        {
            Some(std::path::Path::new("~/.ssh/config"))
        }
        other => other,
    };
    let note = if saved == 0 {
        provenance(config, rows.len(), shown.len())
    } else {
        let mut note = if shown.len() == rows.len() {
            "Double-click a site or select it and press Enter.".to_owned()
        } else {
            format!("Showing {} of {} sites.", shown.len(), rows.len())
        };
        if let Some(path) = config.filter(|_| saved != rows.len()) {
            note.push_str(&format!(" SSH hosts from {}.", path.display()));
        }
        note
    };
    sheet.note.set_text(&note);
    drop(rows);
    update_connect(sheet);
}

fn row_widget(row: &HostRow) -> ListBoxRow {
    let line = shell(&["host-row"]);
    line.set_orientation(Orientation::Horizontal);
    line.set_spacing(11);

    let icon = Image::from_icon_name("network-server-symbolic");
    icon.add_css_class("row-icon");
    icon.set_valign(Align::Center);
    line.append(&icon);

    let alias = text(row.name(), &["host-alias"]);
    alias.set_size_request(140, -1);
    alias.set_wrap(false);
    alias.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    line.append(&alias);

    // Blank until ssh answers. Deliberately blank rather than a placeholder:
    // "resolving…" on every row of a long list is more noise than the detail is
    // worth, and the row already works without it.
    let detail = text(&row.detail, &["host-detail"]);
    detail.set_hexpand(true);
    detail.set_wrap(false);
    detail.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    line.append(&detail);

    if let Some(badge) = &row.badge {
        let chip = text(badge, &["chip"]);
        chip.set_valign(Align::Center);
        line.append(&chip);
    }

    let container = ListBoxRow::new();
    if let Some(place) = &row.bookmark {
        container.set_tooltip_text(Some(&format!(
            "{}\n{}\n{}",
            place.name, row.detail, place.local
        )));
    }
    container.set_child(Some(&line));
    container
}

fn selected_site(sheet: &Rc<Sheet>) -> Option<HostRow> {
    let row = sheet.list.selected_row()?;
    let index = usize::try_from(row.index()).ok()?;
    sheet.visible.borrow().get(index).cloned()
}

fn update_connect(sheet: &Rc<Sheet>) {
    let selected = selected_site(sheet);
    let target = target_for(
        &sheet.address.text(),
        selected.as_ref().map(|r| r.alias.as_str()),
    );
    sheet.connect.set_sensitive(matches!(target, Ok(Some(_))));
    if let Err(refused) = target {
        sheet.hint.add_css_class("error");
        sheet.hint.set_text(&refused.to_string());
    } else {
        sheet.hint.remove_css_class("error");
        sheet.hint.set_text(if selected.is_some() && !sheet.address.text().trim().is_empty() {
            "Connect uses the typed address. Double-click a row or press Enter on it to use that site."
        } else {
            "Other addresses can start with ftps://, ftp://, webdavs://, webdav:// or s3://."
        });
    }
}

/// The cursor belongs in the address field: it is the only control that works
/// before anything is configured, and Tab reaches the list from there.
fn focus_address(sheet: &Rc<Sheet>) {
    let entry = sheet.address.clone();
    if entry.is_mapped() {
        entry.grab_focus();
    } else {
        entry.connect_map(|e| {
            e.grab_focus();
        });
    }
}

fn connect(sheet: &Rc<Sheet>) {
    let typed = sheet.address.text();
    let selected = selected_site(sheet).filter(|_| typed.trim().is_empty());
    let host = match target_for(&typed, selected.as_ref().map(|r| r.alias.as_str())) {
        Ok(Some(host)) => host,
        Ok(None) => return,
        // The inline hint already explains what needs to change.
        Err(_) => return,
    };
    go(sheet, host, selected.and_then(|site| site.bookmark));
}

/// Hand off to the host-key check. The sheet's job ends here.
/// Write the answer to the window-shape question, and put it on screen.
///
/// One function for both halves — the preference and the flag that stops the
/// question being asked again — because a build where those two can be written
/// separately is a build where the window changes shape and asks again next
/// launch, or settles the question without changing anything.
fn answer_pane_mode(single: bool) {
    let Some(path) = owlery_settings::Settings::path() else {
        return;
    };
    let mut settings = owlery_settings::Settings::current();
    settings.single_pane = single;
    settings.pane_mode_chosen = true;
    if let Err(e) = settings.save(&path) {
        // Reported and not fatal. A settings file that cannot be written is
        // worth a line in the log; it is not worth refusing to connect over,
        // and the window still does what the user just asked for this session.
        tracing::warn!(error = %e, "could not save the window shape");
    }
    crate::browser::apply_layout_now();
}

fn go(sheet: &Rc<Sheet>, host: String, bookmark: Option<crate::bookmarks::Bookmark>) {
    // Connecting is an answer. The two-pane option is preselected, so somebody
    // who read the question and pressed Connect has chosen it as surely as
    // somebody who clicked it — and somebody who ignored it has said they do
    // not mind, which is not a thing to ask again tomorrow.
    // `connect_view::settled_by_connecting` is the decision.
    if settled_by_connecting(owlery_settings::Settings::current().pane_mode_chosen) {
        answer_pane_mode(owlery_settings::Settings::current().single_pane);
    }
    tracing::info!("connecting from the sheet");
    let Some(tab) = sheet.tab.upgrade() else {
        return;
    };
    let start = bookmark.map_or_else(
        || sheet.start.clone(),
        |place| window::Start {
            local: Some(place.local),
            remote: Some(place.remote),
        },
    );
    window::check_host_key(
        &tab,
        sheet.rt.clone(),
        Target {
            host,
            config_file: sheet.config_file.clone(),
        },
        start,
        true,
    );
}

/// Redraw the sheet's "files waiting" group from the inbox.
fn draw_inbox(sheet: &Rc<Sheet>) {
    let group = &sheet.inbox_group;
    while let Some(child) = group.first_child() {
        group.remove(&child);
    }
    let waiting = crate::inbox::waiting();
    let Some(banner) = crate::inbox::banner(&waiting, None) else {
        group.set_visible(false);
        return;
    };
    group.append(&text("WAITING TO BE SENT", &["section-label"]));
    let row = shell(&[]);
    row.set_orientation(Orientation::Horizontal);
    row.set_spacing(10);
    let words = shell(&[]);
    words.set_spacing(2);
    words.set_hexpand(true);
    words.set_valign(Align::Center);
    let head = text(&banner.headline, &["setting"]);
    head.set_xalign(0.0);
    words.append(&head);
    let detail = text(&banner.detail, &["explanation"]);
    detail.set_xalign(0.0);
    detail.set_wrap(false);
    detail.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    words.append(&detail);
    row.append(&words);
    let forget = Button::with_label("Forget them");
    forget.add_css_class("small");
    forget.set_valign(Align::Center);
    forget.connect_clicked(|_| {
        crate::inbox::take();
    });
    row.append(&forget);
    group.append(&row);
    group.set_visible(true);
}

#[cfg(test)]
mod tests {
    use super::ymd;

    #[test]
    fn the_date_survives_the_days_that_break_date_arithmetic() {
        assert_eq!(ymd(0), "1970-01-01");
        assert_eq!(ymd(86_400), "1970-01-02");
        // A leap day in a year divisible by 400, which the naive rule gets wrong.
        assert_eq!(ymd(951_782_400), "2000-02-29");
        assert_eq!(ymd(951_868_800), "2000-03-01");
        // An ordinary leap day, and the day after.
        assert_eq!(ymd(1_709_164_800), "2024-02-29");
        assert_eq!(ymd(1_709_251_200), "2024-03-01");
        // Non-leap February, where an off-by-one shows up as the 29th.
        assert_eq!(ymd(1_677_628_800), "2023-03-01");
        // Year boundaries in both directions.
        assert_eq!(ymd(1_767_225_600), "2026-01-01");
        assert_eq!(ymd(1_767_139_200), "2025-12-31");
    }
}
