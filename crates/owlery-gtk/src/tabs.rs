// SPDX-License-Identifier: GPL-3.0-or-later

//! The tab strip, and the pages under it.
//!
//! A tab is a *whole window*: whatever the window used to show as its only
//! child — the connect sheet, the host-key card, the dual-pane browser — now
//! shows inside a [`Tab`], and there can be several. Each screen takes a
//! `&Rc<Tab>` where it used to take the window and calls [`Tab::show`] where
//! it used to call `set_child`; that is the entire change the screens see.
//! What is shared between tabs is what was already shared between windows:
//! the daemon, the bookmarks file, the settings. What is not shared is the
//! session and the two panes, which is what makes synchronised browsing and
//! comparison stay statements about one pair (`tabs_view` says why).
//!
//! No policy here. Titles, whether the strip shows, what closing does, where
//! a dragged tab lands and where the keyboard goes afterwards are all
//! `tabs_view`'s answers; this file draws them.
//!
//! **The strip is hidden while there is one tab.** The window then looks
//! exactly as it did before tabs existed — a user who never presses Ctrl+T
//! never sees a change — and the uitest scripts, which measure the window
//! with one session open, keep measuring the same window.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::{Rc, Weak};

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, ApplicationWindow, Box as GBox, Button, Label, Orientation, PropagationPhase, Stack,
};
use tokio::runtime::Handle;

use crate::bookmarks::Label as BookmarkLabel;
use crate::keymap;
use crate::tabs_view::{self, Chrome, Closing, Place};
use crate::window::{shell, CARD_WIDTH};
use crate::workspace::{self, Workspace};

/// The strip and every page under it. One per window.
pub struct Tabs {
    window: ApplicationWindow,
    rt: Handle,
    /// So a new tab's connect sheet lists the same hosts as the first one's.
    config_file: Option<PathBuf>,
    /// The whole strip: the tab buttons and the "+" after them.
    strip: GBox,
    /// Just the tab buttons, in order.
    row: GBox,
    stack: Stack,
    tabs: RefCell<Vec<Rc<Tab>>>,
    /// The user's shortcuts, for the four actions that belong to the strip
    /// rather than to anything inside a tab.
    keymap: RefCell<keymap::Keymap>,
    next_id: Cell<u64>,
    /// Where the open tabs are written, whenever they change.
    workspace_path: Option<PathBuf>,
    /// What was last written, so an unchanged strip is not rewritten on
    /// every navigation.
    written: RefCell<Option<Workspace>>,
    /// Last time's tabs, read once at launch and handed to whoever asks first
    /// — the connect sheet, or `present` when reopening is automatic.
    restorable: RefCell<Option<Workspace>>,
    /// The tab being dragged along the strip, while one is.
    ///
    /// Held here rather than read off the drop payload because the *other*
    /// handler needs it: hovering a tab switches to it after a beat, which is
    /// right for a file heading into a session you cannot see and wrong for a
    /// tab being carried past on its way somewhere else. `DropTarget` does not
    /// offer the payload on enter without preloading it, and the flag is the
    /// smaller of the two answers.
    dragging: Cell<Option<u64>>,
}

/// What a screen does with a drop on its tab. Returns whether it took it.
type DropHook = Box<dyn Fn(Dropped) -> bool>;

/// What landed on a tab's button.
#[derive(Debug)]
pub enum Dropped {
    /// One of our own drag payloads — see `drag::decode`.
    Ours(String),
    /// Files from another application.
    Files(gtk4::gdk::FileList),
}

/// One tab. Handed to the screens in place of the window.
pub struct Tab {
    id: u64,
    tabs: Weak<Tabs>,
    /// The page in the stack. A screen's card goes inside it.
    page: GBox,
    /// The tab's button and its close button, side by side in the strip.
    holder: GBox,
    button: Button,
    label: Label,
    /// The bookmark label's chip — PROD, STAGE, DEV — in front of the title,
    /// when the session is sitting on a labelled bookmark. The same chip the
    /// sidebar draws, so the strip spends no new colour on it and a
    /// production tab looks like a production bookmark.
    chip: Label,
    /// What to do with something dropped on the button. Set by a browser,
    /// cleared by [`Tab::show`] like the close hook, and for the same reason.
    on_drop: RefCell<Option<DropHook>>,
    place: RefCell<Place>,
    chrome: Cell<Chrome>,
    generation: Cell<u64>,
    /// What to do when the tab goes: close the session, for a browser. Set by
    /// the screen that owns something, cleared by [`Tab::show`] when the
    /// screen is replaced, so a hook never outlives the thing it closes.
    on_close: RefCell<Option<Box<dyn FnOnce()>>>,
    /// The widget that had the keyboard when the user last left this tab, so
    /// coming back lands where they were. See [`Tabs::activate`] for why this
    /// is ours to remember rather than the stack's.
    last_focus: RefCell<Option<gtk4::glib::WeakRef<gtk4::Widget>>>,
}

impl Tabs {
    /// Put the strip and the stack in the window, and take the tab keys.
    ///
    /// Returns with no tabs; the caller opens the first with [`Tabs::open`]
    /// and decides what goes in it, because what the first tab shows depends
    /// on the command line and this module does not read it.
    pub fn install(
        window: &ApplicationWindow,
        rt: Handle,
        config_file: Option<PathBuf>,
    ) -> Rc<Tabs> {
        let strip = shell(&["tab-strip"]);
        strip.set_orientation(Orientation::Horizontal);
        strip.set_visible(false);
        let row = shell(&["tab-row"]);
        row.set_orientation(Orientation::Horizontal);
        row.set_hexpand(true);
        strip.append(&row);

        let stack = Stack::new();
        stack.set_hexpand(true);
        stack.set_vexpand(true);
        // No animation: switching tabs is switching *sessions*, and a slide
        // between two file listings reads as one of them moving.
        stack.set_transition_type(gtk4::StackTransitionType::None);

        let column = shell(&["tabs"]);
        column.append(&strip);
        column.append(&stack);
        window.set_child(Some(&column));

        let workspace_path = Workspace::path();
        let restorable = workspace_path
            .as_deref()
            .map(Workspace::load)
            .filter(|ws| !ws.is_empty());
        let tabs = Rc::new(Tabs {
            window: window.clone(),
            rt,
            config_file,
            strip,
            row,
            stack,
            tabs: RefCell::new(Vec::new()),
            keymap: RefCell::new(crate::browser::load_keymap()),
            next_id: Cell::new(1),
            workspace_path,
            written: RefCell::new(None),
            restorable: RefCell::new(restorable),
            dragging: Cell::new(None),
        });

        let plus = Button::from_icon_name("list-add-symbolic");
        plus.add_css_class("tab-new");
        crate::window::describe_icon(&plus, "New tab (Ctrl+T)");
        plus.set_valign(Align::Center);
        // Not a stop on the keyboard's way round: Ctrl+T is the key, and a
        // button that Tab lands on between the panes and the queue would be a
        // press that appears to do nothing.
        plus.set_focusable(false);
        plus.connect_clicked(glib::clone!(
            #[weak(rename_to = t)]
            tabs,
            move |_| {
                t.open_sheet();
            }
        ));
        tabs.strip.append(&plus);

        // The strip's four keys, taken in the capture phase. Bubble would be
        // too late: `GtkWindow` binds Ctrl+Tab to its own focus movement, and
        // its class-level controller runs before any we add. Capture also
        // means the sheet's address entry never sees Ctrl+W — it has no use
        // for it, and a key that closes a tab must close it from anywhere.
        let keys = gtk4::EventControllerKey::new();
        keys.set_propagation_phase(PropagationPhase::Capture);
        keys.connect_key_pressed(glib::clone!(
            #[weak(rename_to = t)]
            tabs,
            #[upgrade_or]
            gtk4::glib::Propagation::Proceed,
            move |_, key, _, state| {
                let action = t.keymap.borrow().pressed(keymap::Scope::Window, key, state);
                match action {
                    Some(keymap::Action::NewTab) => {
                        t.open_sheet();
                    }
                    Some(keymap::Action::CloseTab) => {
                        if let Some(tab) = t.active() {
                            t.close(tab.id);
                        }
                    }
                    Some(keymap::Action::NextTab) => t.step(true),
                    Some(keymap::Action::PreviousTab) => t.step(false),
                    _ => return gtk4::glib::Propagation::Proceed,
                }
                gtk4::glib::Propagation::Stop
            }
        ));
        window.add_controller(keys);

        tabs
    }

    /// Closing the window must not lose the saved workspace. Bypass refresh()
    /// while retiring its screens.
    pub fn shutdown(&self) {
        let tabs = self.tabs.take();
        for tab in tabs {
            tab.retire_screen();
            self.row.remove(&tab.holder);
            self.stack.remove(&tab.page);
        }
    }

    /// A new, empty, current tab. The caller puts a screen in it.
    pub fn open(self: &Rc<Tabs>) -> Rc<Tab> {
        let id = self.next_id.get();
        self.next_id.set(id + 1);

        let page = shell(&["tab-page"]);
        page.set_hexpand(true);
        page.set_vexpand(true);

        let label = Label::new(Some("Connect"));
        label.set_single_line_mode(true);
        label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        label.set_max_width_chars(24);
        let chip = Label::new(None);
        chip.add_css_class("bookmark-tag");
        chip.set_visible(false);
        chip.set_valign(Align::Center);
        let face = shell(&[]);
        face.set_orientation(Orientation::Horizontal);
        face.set_spacing(6);
        face.append(&chip);
        face.append(&label);
        let button = Button::new();
        button.set_child(Some(&face));
        button.add_css_class("tab");
        button.set_focusable(false);
        let close = Button::from_icon_name("window-close-symbolic");
        close.add_css_class("tab-close");
        crate::window::describe_icon(&close, "Close tab (Ctrl+W)");
        close.set_focusable(false);
        close.set_valign(Align::Center);
        let holder = shell(&["tab-holder"]);
        holder.set_orientation(Orientation::Horizontal);
        holder.append(&button);
        holder.append(&close);

        let tab = Rc::new(Tab {
            id,
            tabs: Rc::downgrade(self),
            page,
            holder,
            button,
            label,
            chip,
            on_drop: RefCell::new(None),
            place: RefCell::new(Place::default()),
            chrome: Cell::new(Chrome::Decision),
            generation: Cell::new(0),
            on_close: RefCell::new(None),
            last_focus: RefCell::new(None),
        });

        tab.button.connect_clicked(glib::clone!(
            #[weak(rename_to = t)]
            self,
            move |_| t.activate(id)
        ));
        close.connect_clicked(glib::clone!(
            #[weak(rename_to = t)]
            self,
            move |_| t.close(id)
        ));
        // Middle click closes, as it does on every tab strip a user has met.
        let middle = gtk4::GestureClick::new();
        middle.set_button(2);
        middle.connect_released(glib::clone!(
            #[weak(rename_to = t)]
            self,
            move |_, _, _, _| t.close(id)
        ));
        tab.button.add_controller(middle);

        // A tab can be picked up and put down somewhere else in the strip.
        // WinSCP has this and Owlery did not; the
        // order is the user's, and until now the only way to get a tab into a
        // different place in it was to close it and open it again somewhere
        // else, which on a connected tab means dropping an ssh session to
        // express a preference about a button.
        //
        // MOVE, not COPY: nothing is duplicated, and the cursor should not
        // suggest it might be.
        let source = gtk4::DragSource::new();
        source.set_actions(gtk4::gdk::DragAction::MOVE);
        // The title is read here and kept, not looked up when the drag begins:
        // the same reason the panes do it, and one more — a reorder renames
        // its neighbours, so by the end of the drag the label may not say what
        // the user picked up.
        let carrying: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
        let c = Rc::clone(&carrying);
        let label = tab.label.clone();
        source.connect_prepare(move |_, _, _| {
            *c.borrow_mut() = label.text().to_string();
            Some(gtk4::gdk::ContentProvider::for_value(
                &crate::drag::encode_tab(id).to_value(),
            ))
        });
        // Left alone, GTK draws the payload — which is how the string
        // `owlery-selection:local` once followed the pointer across the
        // window. The same bug is available here, one marker later.
        source.connect_drag_begin(glib::clone!(
            #[weak(rename_to = t)]
            self,
            move |_, drag| {
                t.dragging.set(Some(id));
                let label = Label::new(Some(&carrying.borrow()));
                label.add_css_class("drag-icon");
                gtk4::DragIcon::for_drag(drag).set_child(Some(&label));
            }
        ));
        // Both ends, because a drag can finish either way and a flag left set
        // by a cancelled one would stop the *next* file drag from switching
        // tabs — a dead hover with nothing on screen to explain it.
        source.connect_drag_end(glib::clone!(
            #[weak(rename_to = t)]
            self,
            move |_, _, _| {
                t.dragging.set(None);
                t.clear_drop_marks();
            }
        ));
        source.connect_drag_cancel(glib::clone!(
            #[weak(rename_to = t)]
            self,
            #[upgrade_or]
            false,
            move |_, _, _| {
                t.dragging.set(None);
                t.clear_drop_marks();
                false
            }
        ));
        tab.button.add_controller(source);

        // A tab is a drop target for three reasons now. Dropping files *on* it
        // sends them to that session (WinSCP #851); *hovering* it during a
        // file drag switches to it, which is how every tabbed application lets
        // you drop into a tab you cannot see — and the pane you land on is
        // then an ordinary drop. The switch waits a beat so a drag that
        // crosses the strip on its way somewhere else does not flip through
        // every tab it passes. Dropping a *tab* on it is the third, and it
        // must not do either of the first two: switching tabs under a
        // rearrangement would move the strip while the user is aiming at it.
        let target = gtk4::DropTarget::new(
            gtk4::glib::Type::INVALID,
            gtk4::gdk::DragAction::COPY | gtk4::gdk::DragAction::MOVE,
        );
        target.set_types(&[gtk4::gdk::FileList::static_type(), String::static_type()]);
        let hovering = Rc::new(Cell::new(false));
        let h = Rc::clone(&hovering);
        target.connect_enter(glib::clone!(
            #[weak(rename_to = t)]
            self,
            #[upgrade_or]
            gtk4::gdk::DragAction::empty(),
            move |_, x, _| {
                if let Some(dragged) = t.dragging.get() {
                    t.mark_drop(id, dragged, x);
                    return gtk4::gdk::DragAction::MOVE;
                }
                h.set(true);
                let h = Rc::clone(&h);
                let t = Rc::clone(&t);
                gtk4::glib::timeout_add_local_once(
                    std::time::Duration::from_millis(350),
                    move || {
                        if h.get() {
                            t.activate(id);
                        }
                    },
                );
                gtk4::gdk::DragAction::COPY
            }
        ));
        // Which side of the button the pointer is on changes as it moves, and
        // the mark has to keep up: a line that stays on the left while the
        // pointer sits on the right half is an outright lie about where the
        // tab will land.
        target.connect_motion(glib::clone!(
            #[weak(rename_to = t)]
            self,
            #[upgrade_or]
            gtk4::gdk::DragAction::empty(),
            move |_, x, _| {
                if let Some(dragged) = t.dragging.get() {
                    t.mark_drop(id, dragged, x);
                    return gtk4::gdk::DragAction::MOVE;
                }
                gtk4::gdk::DragAction::COPY
            }
        ));
        let h = Rc::clone(&hovering);
        target.connect_leave(glib::clone!(
            #[weak(rename_to = t)]
            self,
            move |_| {
                h.set(false);
                t.clear_drop_marks();
            }
        ));
        let weak = Rc::downgrade(&tab);
        target.connect_drop(glib::clone!(
            #[weak(rename_to = t)]
            self,
            #[upgrade_or]
            false,
            move |target, value, x, _| {
                hovering.set(false);
                t.clear_drop_marks();
                let Some(tab) = weak.upgrade() else {
                    return false;
                };
                let dropped = if let Ok(list) = value.get::<gtk4::gdk::FileList>() {
                    Dropped::Files(list)
                } else if let Ok(text) = value.get::<String>() {
                    if !crate::browser::internal_drag(target) {
                        return false;
                    }
                    // A dragged tab is checked for first and answered here. It
                    // never reaches the screen's hook: `decode` refuses this
                    // marker, but a browser that saw the text would be one
                    // `starts_with` away from reading a rearrangement as a
                    // transfer.
                    if let Some(dragged) = crate::drag::decode_tab(&text) {
                        return t.reorder(dragged, id, x);
                    }
                    Dropped::Ours(text)
                } else {
                    return false;
                };
                let hook = tab.on_drop.borrow();
                hook.as_ref().is_some_and(|hook| hook(dropped))
            }
        ));
        tab.button.add_controller(target);

        self.stack.add_child(&tab.page);
        self.row.append(&tab.holder);
        self.tabs.borrow_mut().push(Rc::clone(&tab));
        // Logged, like every other thing the window does that a uitest has to
        // wait for: `scripts/uitest/tabs.sh` reads these lines.
        tracing::info!(tab = id, open = self.tabs.borrow().len(), "tab opened");
        self.activate(id);
        tab
    }

    /// Last time's tabs, if there were any and nobody has taken them yet.
    pub fn take_restorable(&self) -> Option<Workspace> {
        self.restorable.borrow_mut().take()
    }

    /// The window the strip lives in.
    #[must_use]
    pub fn window(&self) -> ApplicationWindow {
        self.window.clone()
    }

    /// The runtime every screen in this window shares.
    #[must_use]
    pub fn rt(&self) -> Handle {
        self.rt.clone()
    }

    /// The ssh config the first sheet read, so a later tab reads the same one.
    #[must_use]
    pub fn config_file(&self) -> Option<PathBuf> {
        self.config_file.clone()
    }

    /// Open every saved tab, the first into `into`, and end on the one that
    /// was current.
    ///
    /// Each goes through the host-key check like any other connection — a
    /// saved tab is a shortcut through the *navigation*, never through the
    /// checks, the same rule a bookmark follows. An already trusted SSH key
    /// proceeds after verification; new, changed and revoked keys still show
    /// their decision card. Network password prompts remain separate.
    pub fn reopen(self: &Rc<Tabs>, into: &Rc<Tab>, ws: Workspace) {
        tracing::info!(tabs = ws.tabs.len(), "reopening last time's tabs");
        let mut opened: Vec<Rc<Tab>> = Vec::new();
        for (i, saved) in ws.tabs.iter().enumerate() {
            let tab = if i == 0 { Rc::clone(into) } else { self.open() };
            crate::window::check_restored_host_key(
                &tab,
                self.rt.clone(),
                owlery_transport::Target {
                    host: saved.host.clone(),
                    config_file: self.config_file.clone(),
                },
                crate::window::Start {
                    remote: Some(saved.remote.clone()),
                    local: saved.local.clone(),
                },
                true,
            );
            opened.push(tab);
        }
        if let Some(current) = opened.get(ws.current).or_else(|| opened.first()) {
            self.activate(current.id);
        }
    }

    /// A new tab showing the connect sheet — Ctrl+T, and the "+".
    pub fn open_sheet(self: &Rc<Tabs>) -> Rc<Tab> {
        let tab = self.open();
        crate::connect::present(
            &tab,
            self.rt.clone(),
            self.config_file.clone(),
            crate::window::Start::default(),
        );
        tab
    }

    fn index_of(&self, id: u64) -> Option<usize> {
        self.tabs.borrow().iter().position(|t| t.id == id)
    }

    fn active(&self) -> Option<Rc<Tab>> {
        let visible = self.stack.visible_child()?;
        self.tabs
            .borrow()
            .iter()
            .find(|t| t.page.upcast_ref::<gtk4::Widget>() == &visible)
            .cloned()
    }

    fn active_index(&self) -> usize {
        self.active().and_then(|t| self.index_of(t.id)).unwrap_or(0)
    }

    /// Make a tab current and put the keyboard in it.
    fn activate(&self, id: u64) {
        let Some(tab) = self.tabs.borrow().iter().find(|t| t.id == id).cloned() else {
            return;
        };
        // Focus is handled here and not left to `GtkStack`, which has its own
        // idea: when the page it is leaving holds the keyboard, it moves focus
        // to the *first focusable widget* of the page it is showing. For a
        // host-key card that is Cancel — the card had put the keyboard on
        // Connect as it mapped, and the stack then took it away again, so
        // Space on a freshly restored tab went back to the sheet. Taking the
        // keyboard out of the old page first means the stack does nothing,
        // and the rules are ours: where the user was in this tab, if they
        // have been here; otherwise whatever the page chose for itself as it
        // mapped; otherwise the first thing that will take it.
        if let Some(focus) = GtkWindowExt::focus(&self.window) {
            if let Some(old) = self.active() {
                if focus.is_ancestor(&old.page) {
                    *old.last_focus.borrow_mut() = Some(gtk4::glib::WeakRef::new());
                    if let Some(slot) = old.last_focus.borrow().as_ref() {
                        slot.set(Some(&focus));
                    }
                }
            }
            GtkWindowExt::set_focus(&self.window, None::<&gtk4::Widget>);
        }
        self.stack.set_visible_child(&tab.page);
        tracing::info!(tab = id, "tab current");
        self.refresh();
        let remembered = tab
            .last_focus
            .borrow()
            .as_ref()
            .and_then(gtk4::glib::WeakRef::upgrade)
            .filter(gtk4::prelude::WidgetExt::is_mapped);
        match remembered {
            Some(widget) => {
                widget.grab_focus();
            }
            None => {
                let taken =
                    GtkWindowExt::focus(&self.window).is_some_and(|f| f.is_ancestor(&tab.page));
                if !taken {
                    tab.page.child_focus(gtk4::DirectionType::TabForward);
                }
            }
        }
    }

    /// Draw where a dropped tab would land: a line down the side of the button
    /// the pointer is nearer.
    ///
    /// Nothing is drawn for a drop that would change nothing — on the tab
    /// itself, or into the gap it already occupies. A line promising a move
    /// that will not happen is worse than no line, because the user lets go
    /// expecting it.
    fn mark_drop(&self, onto: u64, dragged: u64, x: f64) {
        self.clear_drop_marks();
        let (Some(from), Some(target)) = (self.index_of(dragged), self.index_of(onto)) else {
            return;
        };
        let tabs = self.tabs.borrow();
        let Some(tab) = tabs.get(target) else {
            return;
        };
        let before = tabs_view::lands_before(x, f64::from(tab.button.width()));
        if tabs_view::moved(from, target, before).is_none() {
            return;
        }
        tab.holder
            .add_css_class(if before { "drop-before" } else { "drop-after" });
    }

    /// Take the landing line off every tab.
    fn clear_drop_marks(&self) {
        for tab in self.tabs.borrow().iter() {
            tab.holder.remove_css_class("drop-before");
            tab.holder.remove_css_class("drop-after");
        }
    }

    /// Put the tab `dragged` where the pointer let go of it, on the button of
    /// `onto`. Returns whether anything moved, which GTK reports to the source.
    ///
    /// Only the strip changes. The session, the panes, the queue and which tab
    /// is current are all untouched: rearranging the buttons is a statement
    /// about the buttons, and a reorder that also switched tabs would be a
    /// gesture with a side effect nobody asked for.
    fn reorder(&self, dragged: u64, onto: u64, x: f64) -> bool {
        let (Some(from), Some(target)) = (self.index_of(dragged), self.index_of(onto)) else {
            return false;
        };
        let before = {
            let tabs = self.tabs.borrow();
            let Some(tab) = tabs.get(target) else {
                return false;
            };
            tabs_view::lands_before(x, f64::from(tab.button.width()))
        };
        let Some(to) = tabs_view::moved(from, target, before) else {
            return false;
        };
        let holder = {
            let mut tabs = self.tabs.borrow_mut();
            let tab = tabs.remove(from);
            let holder = tab.holder.clone();
            tabs.insert(to, tab);
            holder
        };
        // The widget follows the list rather than the list following the
        // widget: `after` is read from the order that has already been decided
        // above, so the two cannot disagree about where the tab went.
        let after = (to > 0).then(|| self.tabs.borrow()[to - 1].holder.clone());
        self.row.reorder_child_after(&holder, after.as_ref());
        tracing::info!(tab = dragged, from, to, "tab moved");
        // Titles are relative to the neighbours — "prod · www (2)" is which of
        // them came first — and the workspace records the order, so both are
        // rewritten by the same refresh every other change goes through.
        self.refresh();
        true
    }

    fn step(&self, forward: bool) {
        let count = self.tabs.borrow().len();
        let next = tabs_view::neighbour(count, self.active_index(), forward);
        if let Some(tab) = self.tabs.borrow().get(next).cloned() {
            self.activate(tab.id);
        }
    }

    /// Close a tab, or — for the last one — turn it back into the sheet.
    fn close(self: &Rc<Tabs>, id: u64) {
        let Some(closed) = self.index_of(id) else {
            return;
        };
        let count = self.tabs.borrow().len();
        match tabs_view::closing(count, closed, self.active_index()) {
            Closing::ReturnToSheet => {
                let tab = self.tabs.borrow()[closed].clone();
                // Already the sheet: nothing to close, and re-presenting it
                // would throw away whatever has been typed into it.
                if tab.place.borrow().host.is_none() {
                    return;
                }
                tracing::info!(tab = id, "last tab closed; back to the sheet");
                crate::connect::present(
                    &tab,
                    self.rt.clone(),
                    self.config_file.clone(),
                    crate::window::Start::default(),
                );
            }
            Closing::Remove { then_active } => {
                let tab = self.tabs.borrow_mut().remove(closed);
                tracing::info!(tab = id, open = self.tabs.borrow().len(), "tab closed");
                tab.retire_screen();
                self.row.remove(&tab.holder);
                self.stack.remove(&tab.page);
                let next = self.tabs.borrow().get(then_active).map(|t| t.id);
                if let Some(next) = next {
                    self.activate(next);
                } else {
                    self.refresh();
                }
            }
        }
    }

    /// Bring the strip, the labels, the window title and the frame back in
    /// line with the tabs there are.
    fn refresh(&self) {
        let tabs = self.tabs.borrow();
        let places: Vec<Place> = tabs.iter().map(|t| t.place.borrow().clone()).collect();
        let titles = tabs_view::titles(&places);
        let visible = self.stack.visible_child();
        let mut current = None;
        for (tab, title) in tabs.iter().zip(&titles) {
            tab.label.set_text(title);
            tab.button.set_tooltip_text(Some(title));
            let is_current = visible
                .as_ref()
                .is_some_and(|v| v == tab.page.upcast_ref::<gtk4::Widget>());
            if is_current {
                tab.holder.add_css_class("current");
                current = Some(title.clone());
            } else {
                tab.holder.remove_css_class("current");
            }
        }
        self.strip.set_visible(tabs_view::strip_shown(tabs.len()));
        self.remember(
            &places,
            visible.as_ref().map_or(0, |v| {
                tabs.iter()
                    .position(|t| t.page.upcast_ref::<gtk4::Widget>() == v)
                    .unwrap_or(0)
            }),
        );
        let chromes: Vec<Chrome> = tabs.iter().map(|t| t.chrome.get()).collect();
        self.window.set_resizable(tabs_view::resizable(&chromes));
        // The window is named after the tab on top: it is what a window
        // switcher shows, and "Owlery" alone would make four windows' worth of
        // sessions indistinguishable there.
        self.window
            .set_title(Some(&tabs_view::window_title(current.as_deref(), &chromes)));
    }
}

impl Tabs {
    /// Write the connected tabs down, if they have changed.
    ///
    /// Not while the strip has never held a connected tab: the first sheet of
    /// a launch is empty, and writing that would erase last time's tabs before
    /// the sheet had offered them. Once something has connected, an empty strip
    /// is a fact worth recording — the user closed their tabs on purpose.
    fn remember(&self, places: &[Place], active: usize) {
        let Some(path) = self.workspace_path.as_deref() else {
            return;
        };
        let ws = workspace::snapshot(places, active);
        let mut written = self.written.borrow_mut();
        if ws.is_empty() && written.is_none() {
            return;
        }
        if written.as_ref() == Some(&ws) {
            return;
        }
        if let Err(e) = ws.save(path) {
            tracing::warn!(path = %path.display(), error = %e, "could not save the workspace");
        }
        *written = Some(ws);
    }
}

impl Tab {
    /// Which tab this is. Stable for the tab's life, never reused within a
    /// window; what a drag payload carries to name its source.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The window, for parenting a dialog.
    #[must_use]
    pub fn window(&self) -> ApplicationWindow {
        self.tabs
            .upgrade()
            .map(|t| t.window.clone())
            .expect("a tab outlived its window")
    }

    /// Put a screen in the tab, replacing whatever was there.
    ///
    /// The last tab is reused when closed. Retire the screen even if the
    /// tab itself stays in the strip, so its replies cannot replace this one.
    pub fn show(&self, content: &impl IsA<gtk4::Widget>, chrome: Chrome) {
        self.retire_screen();
        self.set_label(None);
        let content = content.upcast_ref::<gtk4::Widget>();
        match chrome {
            Chrome::Decision => {
                // The card's width, from the design, plus its own margins. Held
                // rather than left to fill: in a window sized for a browser a
                // decision card that stretched to a thousand pixels would put
                // its buttons a screen away from its text.
                content.set_size_request(CARD_WIDTH + 20, -1);
                content.set_halign(Align::Center);
                content.set_valign(Align::Center);
                content.set_hexpand(false);
                content.set_vexpand(true);
            }
            Chrome::Workspace => {
                content.set_size_request(-1, -1);
                content.set_halign(Align::Fill);
                content.set_valign(Align::Fill);
                content.set_hexpand(true);
                content.set_vexpand(true);
            }
        }
        self.page.append(content);
        self.chrome.set(chrome);
        if let Some(tabs) = self.tabs.upgrade() {
            tabs.refresh();
        }
    }

    /// Say what this tab is about, for its title.
    ///
    /// The local folder is kept across this — it is the remote side that
    /// names a tab, and a remote navigation must not forget where the local
    /// pane is — unless the host changed, in which case nothing carries over.
    pub fn set_place(&self, mut place: Place) {
        {
            let now = self.place.borrow();
            if now.host == place.host && place.local.is_none() {
                place.local.clone_from(&now.local);
            }
            if *now == place {
                return;
            }
        }
        *self.place.borrow_mut() = place;
        if let Some(tabs) = self.tabs.upgrade() {
            tabs.refresh();
        }
    }

    /// Where the local pane is now.
    pub fn set_local(&self, local: &str) {
        if self.place.borrow().local.as_deref() == Some(local) {
            return;
        }
        self.place.borrow_mut().local = Some(local.to_owned());
        if let Some(tabs) = self.tabs.upgrade() {
            tabs.refresh();
        }
    }

    /// Last time's tabs, if this window still has them to give.
    pub fn take_restorable(&self) -> Option<Workspace> {
        self.tabs.upgrade().and_then(|t| t.take_restorable())
    }

    /// Reopen a workspace, the first of its tabs into this one.
    pub fn reopen_here(self: &Rc<Tab>, ws: Workspace) {
        if let Some(tabs) = self.tabs.upgrade() {
            tabs.reopen(self, ws);
        }
    }

    /// Runs once when this screen is replaced or the tab is closed.
    pub fn on_close(&self, hook: impl FnOnce() + 'static) {
        *self.on_close.borrow_mut() = Some(Box::new(hook));
    }

    /// What to do with something dropped on this tab's button. Returns
    /// whether the drop was taken, which GTK reports back to the source.
    ///
    /// Register it *after* [`Tab::show`], which clears the hooks of the screen
    /// it replaces — set before, it is cleared before it can ever run.
    pub fn on_drop(&self, hook: impl Fn(Dropped) -> bool + 'static) {
        *self.on_drop.borrow_mut() = Some(Box::new(hook));
    }

    /// Wear the chip of the bookmark this tab is sitting on, or none.
    pub fn set_label(&self, label: Option<BookmarkLabel>) {
        for l in BookmarkLabel::ALL {
            self.chip.remove_css_class(l.css_class());
        }
        match label {
            Some(l) => {
                self.chip.set_text(l.tag());
                self.chip.add_css_class(l.css_class());
                self.chip.set_tooltip_text(Some(l.title()));
                self.chip.set_visible(true);
            }
            None => self.chip.set_visible(false),
        }
    }

    /// Cancelling the screen should also drop a pending probe or connection,
    /// so ssh cannot start asking questions after the user has moved on.
    #[must_use]
    pub fn track<T>(&self, task: &tokio::task::JoinHandle<T>) -> u64 {
        let abort = task.abort_handle();
        self.on_close(move || abort.abort());
        self.generation()
    }

    /// Capture after showing a screen, then check again after an await.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation.get()
    }

    #[must_use]
    pub fn is_current(&self, generation: u64) -> bool {
        self.generation.get() == generation
            && self
                .tabs
                .upgrade()
                .is_some_and(|t| t.index_of(self.id).is_some())
    }

    /// A new tab after this one, current, with nothing in it yet.
    ///
    /// Where a bookmark on another host opens. Opening it *here* would close
    /// this tab's session under the user, which is the FileZilla behaviour
    /// ("abort previous connection?") that a tab strip exists to end.
    #[must_use]
    pub fn open_beside(&self) -> Option<Rc<Tab>> {
        self.tabs.upgrade().map(|t| t.open())
    }

    fn retire_screen(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        let hook = self.on_close.borrow_mut().take();
        if let Some(hook) = hook {
            hook();
        }
        *self.on_drop.borrow_mut() = None;
        *self.last_focus.borrow_mut() = None;
        while let Some(old) = self.page.first_child() {
            self.page.remove(&old);
        }
    }
}
