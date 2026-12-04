//! Split panes inside a terminal tab, and multi-exec.
//!
//! Every terminal tab (SSH or local) is a [`SplitTab`]: a tree of
//! `GtkPaned`s whose leaves are panes, each a whole session of its own.
//! Splitting a pane opens the same session again beside or below it.
//!
//! Multi-exec sends what is typed (or pasted) into one terminal to the
//! other terminals too: either the panes of the same tab, or every
//! terminal pane in every tab. Each pane can opt out.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use corrosion_core::SessionProfile;
use gtk::glib;
use vte::prelude::*;

/// Widget name of split-tab pages, so the window can tell them apart.
pub const SPLIT_PAGE_NAME: &str = "split-tab";

/// One session shown in a pane.
pub trait Pane {
    /// The pane's content, put under its header.
    fn widget(&self) -> gtk::Widget;
    /// The terminal that receives keyboard input.
    fn terminal(&self) -> vte::Terminal;
    /// What to open when this pane is split.
    fn split_spec(&self) -> PaneSpec;
    /// The pane is closing: stop logins and close connections.
    fn shutdown(&self);
}

/// What to open in a new pane.
#[derive(Clone)]
pub enum PaneSpec {
    Local,
    /// A saved SSH session and its jump hosts, outermost first.
    Ssh(Box<SessionProfile>, Vec<SessionProfile>),
}

/// Lets a pane report its title and state; the tab shows the focused
/// pane's title and the combined state of all panes.
#[derive(Clone, Default)]
pub struct PaneStatus(Rc<StatusInner>);

#[derive(Default)]
struct StatusInner {
    title: RefCell<String>,
    tooltip: RefCell<String>,
    loading: Cell<bool>,
    attention: Cell<bool>,
    changed: RefCell<Option<Box<dyn Fn()>>>,
}

impl PaneStatus {
    fn notify(&self) {
        if let Some(f) = self.0.changed.borrow().as_ref() {
            f();
        }
    }
    pub fn set_title(&self, title: &str) {
        self.0.title.replace(title.to_owned());
        self.notify();
    }
    pub fn set_tooltip(&self, tooltip: &str) {
        self.0.tooltip.replace(tooltip.to_owned());
        self.notify();
    }
    pub fn set_loading(&self, loading: bool) {
        self.0.loading.set(loading);
        self.notify();
    }
    pub fn set_needs_attention(&self, attention: bool) {
        self.0.attention.set(attention);
        self.notify();
    }
    fn title(&self) -> String {
        self.0.title.borrow().clone()
    }
}

/// Where multi-exec input goes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    Off,
    /// The other panes of the tab being typed in.
    Tab,
    /// Every terminal pane in every tab.
    All,
}

thread_local! {
    static TABS: RefCell<Vec<Weak<SplitTab>>> = const { RefCell::new(Vec::new()) };
    static SCOPE: Cell<Scope> = const { Cell::new(Scope::Off) };
    /// Set while copying input, so the copies are not copied again.
    static BROADCASTING: Cell<bool> = const { Cell::new(false) };
}

fn live_tabs() -> Vec<Rc<SplitTab>> {
    TABS.with(|t| {
        let mut tabs = t.borrow_mut();
        tabs.retain(|w| w.strong_count() > 0);
        tabs.iter().filter_map(Weak::upgrade).collect()
    })
}

pub fn scope() -> Scope {
    SCOPE.get()
}

/// Turn multi-exec on or off, and restyle every pane to match.
pub fn set_scope(scope: Scope) {
    SCOPE.set(scope);
    for tab in live_tabs() {
        tab.restyle();
    }
}

/// One pane: a header (shown when it helps) above the session.
struct Slot {
    pane: RefCell<Option<Rc<dyn Pane>>>,
    status: PaneStatus,
    frame: gtk::Box,
    header: gtk::Box,
    title: gtk::Label,
    /// Whether this pane takes part in multi-exec.
    receive: gtk::ToggleButton,
    exec_label: gtk::Label,
}

impl Slot {
    fn pane(&self) -> Option<Rc<dyn Pane>> {
        self.pane.borrow().clone()
    }
    fn terminal(&self) -> Option<vte::Terminal> {
        self.pane().map(|p| p.terminal())
    }
    fn focus(&self) {
        if let Some(t) = self.terminal() {
            t.grab_focus();
        }
    }
}

/// A tab holding one or more panes.
pub struct SplitTab {
    page: adw::TabPage,
    root: gtk::Box,
    tab_view: glib::WeakRef<adw::TabView>,
    slots: RefCell<Vec<Rc<Slot>>>,
    focused: RefCell<Weak<Slot>>,
}

/// Open `spec` in a new tab. `initial_secret` is a password or key
/// passphrase the user just typed in the connection dialog.
pub fn open(tab_view: &adw::TabView, spec: PaneSpec, initial_secret: Option<String>) {
    install_css();
    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.set_widget_name(SPLIT_PAGE_NAME);
    let page = tab_view.append(&root);
    page.set_icon(Some(&gtk::gio::ThemedIcon::new(
        "utilities-terminal-symbolic",
    )));
    tab_view.set_selected_page(&page);

    let tab = Rc::new(SplitTab {
        page: page.clone(),
        root: root.clone(),
        tab_view: tab_view.downgrade(),
        slots: RefCell::default(),
        focused: RefCell::default(),
    });
    TABS.with(|t| t.borrow_mut().push(Rc::downgrade(&tab)));
    tab.install_shortcuts();

    let slot = tab.new_slot(spec, initial_secret);
    root.append(&slot.frame);
    tab.focused.replace(Rc::downgrade(&slot));
    tab.restyle();
    slot.focus();

    // Keep the tab alive until its page is closed, then tear down.
    let handler = Rc::new(Cell::new(None));
    let h = handler.clone();
    let owned = RefCell::new(Some(tab));
    let id = tab_view.connect_close_page(move |tv, closing| {
        let is_ours = owned.borrow().as_ref().is_some_and(|t| &t.page == closing);
        if is_ours {
            if let Some(t) = owned.borrow_mut().take() {
                t.shutdown();
            }
            if let Some(id) = h.take() {
                tv.disconnect(id);
            }
        }
        glib::Propagation::Proceed
    });
    handler.set(Some(id));
}

/// The split tab shown in `page`, if it is one.
pub fn for_page(page: &adw::TabPage) -> Option<Rc<SplitTab>> {
    live_tabs().into_iter().find(|t| &t.page == page)
}

/// The widget that holds `page`'s `tab.*` actions: the focused pane's
/// content in split tabs, the page's child elsewhere.
pub fn active_widget(page: &adw::TabPage) -> gtk::Widget {
    for_page(page)
        .and_then(|t| t.focused_slot())
        .and_then(|s| s.pane())
        .map(|p| p.widget())
        .unwrap_or_else(|| page.child())
}

#[derive(Clone, Copy)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl SplitTab {
    fn new_slot(self: &Rc<Self>, spec: PaneSpec, initial_secret: Option<String>) -> Rc<Slot> {
        let status = PaneStatus::default();
        let title = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        title.add_css_class("caption-heading");

        let receive = gtk::ToggleButton::builder()
            .icon_name("input-keyboard-symbolic")
            .active(true)
            .tooltip_text("Take part in multi-exec: send and receive typed input")
            .build();
        receive.add_css_class("flat");
        let exec_label = gtk::Label::new(Some("Multi-exec"));
        exec_label.add_css_class("caption");

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        header.add_css_class("cs-pane-header");
        header.append(&receive);
        header.append(&title);
        header.append(&exec_label);
        let button = |icon: &str, tip: &str, action: &str| {
            let b = gtk::Button::builder()
                .icon_name(icon)
                .tooltip_text(tip)
                .action_name(action)
                .build();
            b.add_css_class("flat");
            b
        };
        let split_right = button(
            "view-dual-symbolic",
            "Split right (Ctrl+Shift+D)",
            "pane.split-right",
        );
        let split_down = button(
            "view-paged-symbolic",
            "Split down (Ctrl+Shift+O)",
            "pane.split-down",
        );
        let close = button(
            "window-close-symbolic",
            "Close pane (Ctrl+Shift+W)",
            "pane.close",
        );
        header.append(&split_right);
        header.append(&split_down);
        header.append(&close);

        let frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
        frame.add_css_class("cs-pane");
        frame.append(&header);

        let slot = Rc::new(Slot {
            pane: RefCell::default(),
            status: status.clone(),
            frame: frame.clone(),
            header,
            title,
            receive: receive.clone(),
            exec_label,
        });

        // Header buttons act on their own pane, not the focused one.
        let actions = gtk::gio::SimpleActionGroup::new();
        let add = |name: &str, f: fn(&Rc<SplitTab>, &Rc<Slot>)| {
            let a = gtk::gio::SimpleAction::new(name, None);
            let (t, s) = (Rc::downgrade(self), Rc::downgrade(&slot));
            a.connect_activate(move |_, _| {
                if let (Some(t), Some(s)) = (t.upgrade(), s.upgrade()) {
                    f(&t, &s);
                }
            });
            actions.add_action(&a);
        };
        add("split-right", |t, s| {
            t.split_slot(s, gtk::Orientation::Horizontal)
        });
        add("split-down", |t, s| {
            t.split_slot(s, gtk::Orientation::Vertical)
        });
        add("close", |t, s| t.close_slot(s));
        frame.insert_action_group("pane", Some(&actions));

        let tab = Rc::downgrade(self);
        receive.connect_toggled(move |_| {
            if let Some(t) = tab.upgrade() {
                t.restyle();
            }
        });

        // Track which pane has the keyboard.
        let focus = gtk::EventControllerFocus::new();
        let (t, s) = (Rc::downgrade(self), Rc::downgrade(&slot));
        focus.connect_enter(move |_| {
            if let (Some(t), Some(s)) = (t.upgrade(), s.upgrade()) {
                t.focused.replace(Rc::downgrade(&s));
                t.restyle();
            }
        });
        frame.add_controller(focus);

        let tab = Rc::downgrade(self);
        let s = Rc::downgrade(&slot);
        status.0.changed.replace(Some(Box::new(move || {
            if let (Some(t), Some(s)) = (tab.upgrade(), s.upgrade()) {
                s.title.set_label(&s.status.title());
                t.update_page();
            }
        })));

        let Some(tab_view) = self.tab_view.upgrade() else {
            return slot;
        };
        let pane: Rc<dyn Pane> = match spec {
            PaneSpec::Local => crate::terminal::LocalPane::new(status),
            PaneSpec::Ssh(profile, jumps) => {
                crate::remote::SshTab::new_pane(&tab_view, *profile, initial_secret, jumps, status)
            }
        };
        let content = pane.widget();
        content.set_vexpand(true);
        content.set_hexpand(true);
        frame.append(&content);

        let s = Rc::downgrade(&slot);
        let tab = Rc::downgrade(self);
        pane.terminal().connect_commit(move |_, text, _| {
            if let (Some(t), Some(s)) = (tab.upgrade(), s.upgrade()) {
                t.broadcast(&s, text);
            }
        });
        slot.pane.replace(Some(pane));
        self.slots.borrow_mut().push(slot.clone());
        // The title the pane set before it was hooked up.
        slot.title.set_label(&slot.status.title());
        slot
    }

    fn focused_slot(&self) -> Option<Rc<Slot>> {
        self.focused
            .borrow()
            .upgrade()
            .or_else(|| self.slots.borrow().first().cloned())
    }

    /// Split the focused pane, opening the same session again.
    pub fn split(self: &Rc<Self>, orientation: gtk::Orientation) {
        if let Some(slot) = self.focused_slot() {
            self.split_slot(&slot, orientation);
        }
    }

    fn split_slot(self: &Rc<Self>, slot: &Rc<Slot>, orientation: gtk::Orientation) {
        let Some(spec) = slot.pane().map(|p| p.split_spec()) else {
            return;
        };
        let size = match orientation {
            gtk::Orientation::Horizontal => slot.frame.width(),
            _ => slot.frame.height(),
        };
        let paned = gtk::Paned::builder()
            .orientation(orientation)
            .wide_handle(true)
            .resize_start_child(true)
            .resize_end_child(true)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .hexpand(true)
            .vexpand(true)
            .build();
        replace_child(slot.frame.upcast_ref(), paned.upcast_ref());
        paned.set_start_child(Some(&slot.frame));
        let new = self.new_slot(spec, None);
        paned.set_end_child(Some(&new.frame));
        // Split SSH panes start as terminals only; Ctrl+Shift+E shows the
        // file panel.
        if let Some(content) = new.pane().map(|p| p.widget())
            && content.widget_name() == crate::remote::SSH_PAGE_NAME
        {
            let _ = content.activate_action("tab.toggle-files", None);
        }
        if size > 0 {
            paned.set_position(size / 2);
        }
        self.focused.replace(Rc::downgrade(&new));
        self.restyle();
        // After the new terminal is mapped.
        let n = Rc::downgrade(&new);
        glib::idle_add_local_once(move || {
            if let Some(n) = n.upgrade() {
                n.focus();
            }
        });
    }

    /// Close the focused pane; the last one closes the tab.
    pub fn close_focused(self: &Rc<Self>) {
        if let Some(slot) = self.focused_slot() {
            self.close_slot(&slot);
        }
    }

    fn close_slot(self: &Rc<Self>, slot: &Rc<Slot>) {
        let Some(parent) = slot.frame.parent().and_downcast::<gtk::Paned>() else {
            // The only pane: close the whole tab.
            if let Some(tv) = self.tab_view.upgrade() {
                tv.close_page(&self.page);
            }
            return;
        };
        let sibling = if parent.start_child().as_ref() == Some(slot.frame.upcast_ref()) {
            parent.end_child()
        } else {
            parent.start_child()
        };
        parent.set_start_child(None::<&gtk::Widget>);
        parent.set_end_child(None::<&gtk::Widget>);
        if let Some(sibling) = &sibling {
            replace_child(parent.upcast_ref(), sibling);
        }
        self.slots.borrow_mut().retain(|s| !Rc::ptr_eq(s, slot));
        if let Some(pane) = slot.pane.take() {
            pane.shutdown();
        }
        // Focus the nearest pane left in the closed one's place.
        let next = sibling.and_then(|w| {
            self.slots
                .borrow()
                .iter()
                .find(|s| s.frame.is_ancestor(&w) || s.frame.upcast_ref::<gtk::Widget>() == &w)
                .cloned()
        });
        let next = next.or_else(|| self.slots.borrow().first().cloned());
        if let Some(next) = &next {
            self.focused.replace(Rc::downgrade(next));
        }
        self.restyle();
        if let Some(next) = next {
            glib::idle_add_local_once(move || next.focus());
        }
    }

    /// Move the keyboard to the nearest pane in `dir`. Returns whether
    /// there was one.
    pub fn focus_direction(&self, dir: Direction) -> bool {
        let Some(cur) = self.focused_slot() else {
            return false;
        };
        let Some(a) = cur.frame.compute_bounds(&self.root) else {
            return false;
        };
        let overlap = |a0: f32, a1: f32, b0: f32, b1: f32| a0.max(b0) < a1.min(b1);
        let best = self
            .slots
            .borrow()
            .iter()
            .filter(|s| !Rc::ptr_eq(s, &cur))
            .filter_map(|s| Some((s.clone(), s.frame.compute_bounds(&self.root)?)))
            .filter_map(|(s, b)| {
                let (ax0, ay0, ax1, ay1) = (a.x(), a.y(), a.x() + a.width(), a.y() + a.height());
                let (bx0, by0, bx1, by1) = (b.x(), b.y(), b.x() + b.width(), b.y() + b.height());
                let dist = match dir {
                    Direction::Left if bx1 <= ax0 + 1.0 && overlap(ay0, ay1, by0, by1) => ax0 - bx1,
                    Direction::Right if bx0 >= ax1 - 1.0 && overlap(ay0, ay1, by0, by1) => {
                        bx0 - ax1
                    }
                    Direction::Up if by1 <= ay0 + 1.0 && overlap(ax0, ax1, bx0, bx1) => ay0 - by1,
                    Direction::Down if by0 >= ay1 - 1.0 && overlap(ax0, ax1, bx0, bx1) => by0 - ay1,
                    _ => return None,
                };
                Some((s, dist))
            })
            .min_by(|x, y| x.1.total_cmp(&y.1));
        match best {
            Some((s, _)) => {
                s.focus();
                true
            }
            None => false,
        }
    }

    fn install_shortcuts(self: &Rc<Self>) {
        let keys = gtk::ShortcutController::new();
        // Capture phase, so the terminal does not swallow the keys first.
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        for (trigger, action) in [
            ("<Control><Shift>d", "win.split-right"),
            ("<Control><Shift>o", "win.split-down"),
            ("<Control><Shift>w", "win.close-pane"),
            ("<Control><Shift>i", "win.multi-exec"),
        ] {
            keys.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(trigger),
                Some(gtk::NamedAction::new(action)),
            ));
        }
        // Alt+arrows move between panes; with one pane the key goes on to
        // the terminal as usual.
        for (trigger, dir) in [
            ("<Alt>Left", Direction::Left),
            ("<Alt>Right", Direction::Right),
            ("<Alt>Up", Direction::Up),
            ("<Alt>Down", Direction::Down),
        ] {
            let tab = Rc::downgrade(self);
            keys.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(trigger),
                Some(gtk::CallbackAction::new(move |_, _| {
                    let moved = tab.upgrade().is_some_and(|t| t.focus_direction(dir));
                    if moved {
                        glib::Propagation::Stop
                    } else {
                        glib::Propagation::Proceed
                    }
                })),
            ));
        }
        self.root.add_controller(keys);
    }

    /// Copy input typed into `from` to the other terminals multi-exec
    /// reaches.
    fn broadcast(self: &Rc<Self>, from: &Rc<Slot>, text: &str) {
        let scope = scope();
        if scope == Scope::Off || BROADCASTING.get() || !from.receive.is_active() {
            return;
        }
        // Focus-change reports (from programs like vim) are not typing.
        if text == "\x1b[I" || text == "\x1b[O" {
            return;
        }
        let tabs = match scope {
            Scope::All => live_tabs(),
            _ => vec![self.clone()],
        };
        let targets: Vec<vte::Terminal> = tabs
            .iter()
            .flat_map(|t| t.slots.borrow().clone())
            .filter(|s| !Rc::ptr_eq(s, from) && s.receive.is_active())
            .filter_map(|s| s.terminal())
            .collect();
        BROADCASTING.set(true);
        for term in targets {
            // Goes through the terminal as if typed there: local shells get
            // it on their pty, SSH panes through their `commit` handler.
            term.feed_child(text.as_bytes());
        }
        BROADCASTING.set(false);
    }

    /// Show headers, focus and multi-exec state on every pane.
    fn restyle(&self) {
        let scope = scope();
        let slots = self.slots.borrow();
        let many = slots.len() > 1;
        let focused = self.focused_slot();
        // Only panes that something can be copied to, or from, are marked.
        let reach = match scope {
            Scope::Off => 0,
            Scope::Tab => slots.len(),
            Scope::All => usize::MAX,
        };
        for s in slots.iter() {
            let on = reach > 1 && s.receive.is_active();
            s.header.set_visible(many || scope != Scope::Off);
            s.receive.set_visible(scope != Scope::Off);
            s.exec_label.set_visible(on);
            set_class(&s.frame, "multi-exec", on);
            let is_focused = focused.as_ref().is_some_and(|f| Rc::ptr_eq(f, s));
            set_class(&s.frame, "focused", many && is_focused);
        }
        drop(slots);
        self.update_page();
    }

    /// Tab title and state from the panes.
    fn update_page(&self) {
        let slots = self.slots.borrow();
        let Some(focused) = self.focused_slot() else {
            return;
        };
        let mut title = focused.status.title();
        if slots.len() > 1 {
            title = format!("{title} (+{})", slots.len() - 1);
        }
        self.page.set_title(&title);
        let tooltip = if slots.len() > 1 {
            slots
                .iter()
                .map(|s| s.status.0.tooltip.borrow().clone())
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            focused.status.0.tooltip.borrow().clone()
        };
        self.page.set_tooltip(&glib::markup_escape_text(&tooltip));
        self.page
            .set_loading(slots.iter().any(|s| s.status.0.loading.get()));
        self.page
            .set_needs_attention(slots.iter().any(|s| s.status.0.attention.get()));
    }

    fn shutdown(&self) {
        for slot in self.slots.take() {
            if let Some(pane) = slot.pane.take() {
                pane.shutdown();
            }
        }
    }
}

/// Put `new` where `old` is in the widget tree.
fn replace_child(old: &gtk::Widget, new: &gtk::Widget) {
    let Some(parent) = old.parent() else { return };
    if let Some(p) = parent.downcast_ref::<gtk::Paned>() {
        if p.start_child().as_ref() == Some(old) {
            p.set_start_child(Some(new));
        } else {
            p.set_end_child(Some(new));
        }
    } else if let Some(b) = parent.downcast_ref::<gtk::Box>() {
        b.insert_child_after(new, Some(old));
        b.remove(old);
    }
}

fn set_class(w: &impl IsA<gtk::Widget>, class: &str, on: bool) {
    if on {
        w.add_css_class(class);
    } else {
        w.remove_css_class(class);
    }
}

fn install_css() {
    thread_local!(static DONE: Cell<bool> = const { Cell::new(false) });
    if DONE.replace(true) {
        return;
    }
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };
    let css = gtk::CssProvider::new();
    css.load_from_string(
        ".cs-pane-header { padding: 1px 4px; background: alpha(currentColor, 0.06); }
         .cs-pane-header button { min-height: 22px; min-width: 22px; padding: 0 2px; }
         .cs-pane.focused > .cs-pane-header { background: alpha(@accent_bg_color, 0.35); }
         .cs-pane.multi-exec > .cs-pane-header { background: alpha(@error_bg_color, 0.35); }
         .cs-pane.multi-exec.focused > .cs-pane-header { background: alpha(@error_bg_color, 0.7); color: @error_fg_color; }",
    );
    gtk::style_context_add_provider_for_display(
        &display,
        &css,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}
