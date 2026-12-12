use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use vte::prelude::*;

use crate::panes::{Pane, PaneSpec, PaneStatus};

/// A VTE terminal with our defaults and clipboard shortcuts
/// (Ctrl+Shift+C / Ctrl+Shift+V, as in GNOME Terminal).
pub fn new_terminal() -> vte::Terminal {
    let term = vte::Terminal::builder()
        .hexpand(true)
        .vexpand(true)
        .scrollback_lines(10_000)
        .build();
    term.set_font(Some(&gtk::pango::FontDescription::from_string(
        "Monospace 11",
    )));

    let keys = gtk::ShortcutController::new();
    keys.set_scope(gtk::ShortcutScope::Local);
    let shortcut = |trigger: &str, f: fn(&vte::Terminal)| {
        gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string(trigger),
            Some(gtk::CallbackAction::new(move |w, _| {
                if let Some(t) = w.downcast_ref::<vte::Terminal>() {
                    f(t);
                }
                glib::Propagation::Stop
            })),
        )
    };
    keys.add_shortcut(shortcut("<Control><Shift>c", |t| {
        if t.has_selection() {
            t.copy_clipboard_format(vte::Format::Text);
        }
    }));
    // Pasting goes through VTE, which emits `commit`, so remote shells get it.
    keys.add_shortcut(shortcut("<Control><Shift>v", |t| t.paste_clipboard()));
    term.add_controller(keys);
    install_context_menu(&term);
    term
}

/// PCRE2 flags VTE's search wants: UTF-8, and multiline (required).
const PCRE2_UTF: u32 = 0x0008_0000;
const PCRE2_MULTILINE: u32 = 0x0000_0400;
const PCRE2_CASELESS: u32 = 0x0000_0008;

/// The right-click menu (also on the Menu key and Shift+F10). Clipboard
/// and search items act on this terminal; the rest use the actions of
/// the pane, the SSH tab and the window around it, and are hidden where
/// those do not exist (a local shell has no file panel).
fn install_context_menu(term: &vte::Terminal) {
    let actions = gtk::gio::SimpleActionGroup::new();
    let add = |name: &str, f: fn(&vte::Terminal)| -> gtk::gio::SimpleAction {
        let a = gtk::gio::SimpleAction::new(name, None);
        let t = term.downgrade();
        a.connect_activate(move |_, _| {
            if let Some(t) = t.upgrade() {
                f(&t);
            }
        });
        actions.add_action(&a);
        a
    };
    let copy = add("copy", |t| t.copy_clipboard_format(vte::Format::Text));
    let copy_html = add("copy-html", |t| t.copy_clipboard_format(vte::Format::Html));
    copy.set_enabled(false);
    copy_html.set_enabled(false);
    term.connect_selection_changed(move |t| {
        copy.set_enabled(t.has_selection());
        copy_html.set_enabled(t.has_selection());
    });
    add("paste", |t| t.paste_clipboard());
    add("select-all", |t| t.select_all());
    add("reset", |t| t.reset(true, false));
    add("reset-clear", |t| t.reset(true, true));
    add("zoom-in", |t| {
        t.set_font_scale((t.font_scale() * 1.1).min(4.0))
    });
    add("zoom-out", |t| {
        t.set_font_scale((t.font_scale() / 1.1).max(0.4))
    });
    add("zoom-reset", |t| t.set_font_scale(1.0));

    let find = find_popover(term);
    let a = gtk::gio::SimpleAction::new("find", None);
    a.connect_activate(move |_, _| find());
    actions.add_action(&a);
    term.insert_action_group("term", Some(&actions));

    let item = |menu: &gtk::gio::Menu, label: &str, action: &str, accel: Option<&str>| {
        let item = gtk::gio::MenuItem::new(Some(label), Some(action));
        if let Some(accel) = accel {
            item.set_attribute_value("accel", Some(&accel.to_variant()));
        }
        // Only shown where the action exists.
        if !action.starts_with("term.") {
            item.set_attribute_value("hidden-when", Some(&"action-missing".to_variant()));
        }
        menu.append_item(&item);
    };
    let menu = gtk::gio::Menu::new();

    let clip = gtk::gio::Menu::new();
    item(&clip, "_Copy", "term.copy", Some("<Control><Shift>c"));
    item(&clip, "Copy as _HTML", "term.copy-html", None);
    item(&clip, "_Paste", "term.paste", Some("<Control><Shift>v"));
    item(&clip, "Select _All", "term.select-all", None);
    menu.append_section(None, &clip);

    let view = gtk::gio::Menu::new();
    item(&view, "_Find…", "term.find", None);
    let zoom = gtk::gio::Menu::new();
    item(&zoom, "Zoom _In", "term.zoom-in", None);
    item(&zoom, "Zoom _Out", "term.zoom-out", None);
    item(&zoom, "_Normal Size", "term.zoom-reset", None);
    view.append_submenu(Some("_Zoom"), &zoom);
    item(&view, "_Reset", "term.reset", None);
    item(&view, "Reset and C_lear", "term.reset-clear", None);
    menu.append_section(None, &view);

    let session = gtk::gio::Menu::new();
    item(
        &session,
        "Show/Hide _Files",
        "tab.toggle-files",
        Some("<Control><Shift>e"),
    );
    item(&session, "Open _Transfer Tab", "tab.open-transfer", None);
    menu.append_section(None, &session);

    let panes = gtk::gio::Menu::new();
    item(
        &panes,
        "Split _Right",
        "pane.split-right",
        Some("<Control><Shift>d"),
    );
    item(
        &panes,
        "Split _Down",
        "pane.split-down",
        Some("<Control><Shift>o"),
    );
    item(
        &panes,
        "Close _Pane",
        "pane.close",
        Some("<Control><Shift>w"),
    );
    menu.append_section(None, &panes);

    term.set_context_menu_model(Some(&menu));
}

/// A search box over the top right of the terminal. Returns a function
/// that shows it. Matching ignores case unless the text has capitals.
fn find_popover(term: &vte::Terminal) -> impl Fn() + 'static {
    let entry = gtk::SearchEntry::builder()
        .placeholder_text("Find in terminal")
        .width_chars(24)
        .build();
    let button = |icon: &str, tip: &str| {
        let b = gtk::Button::builder()
            .icon_name(icon)
            .tooltip_text(tip)
            .build();
        b.add_css_class("flat");
        b
    };
    let up = button("go-up-symbolic", "Previous match (Enter, Ctrl+Shift+G)");
    let down = button("go-down-symbolic", "Next match (Shift+Enter, Ctrl+G)");
    let close = button("window-close-symbolic", "Close (Escape)");
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    row.append(&entry);
    row.append(&up);
    row.append(&down);
    row.append(&close);

    let popover = gtk::Popover::builder()
        .child(&row)
        .autohide(false)
        .has_arrow(false)
        .position(gtk::PositionType::Bottom)
        // Right edge on the point it is shown at, so it stays inside.
        .halign(gtk::Align::End)
        .build();
    popover.set_parent(term);
    let p = popover.clone();
    term.connect_destroy(move |_| p.unparent());

    let t = term.downgrade();
    entry.connect_search_changed(move |e| {
        let Some(t) = t.upgrade() else { return };
        let text = e.text();
        if text.is_empty() {
            t.search_set_regex(None, 0);
            return;
        }
        let mut flags = PCRE2_UTF | PCRE2_MULTILINE;
        if !text.chars().any(char::is_uppercase) {
            flags |= PCRE2_CASELESS;
        }
        match vte::Regex::for_search(&escape_regex(&text), flags) {
            Ok(re) => {
                t.search_set_regex(Some(&re), 0);
                t.search_set_wrap_around(true);
                // Newest output is at the bottom, so look upwards first.
                t.search_find_previous();
            }
            Err(err) => tracing::warn!("terminal search: {err}"),
        }
    });
    let prev = {
        let t = term.downgrade();
        move || {
            if let Some(t) = t.upgrade() {
                t.search_find_previous();
            }
        }
    };
    let next = {
        let t = term.downgrade();
        move || {
            if let Some(t) = t.upgrade() {
                t.search_find_next();
            }
        }
    };
    let hide = {
        let (p, t) = (popover.clone(), term.downgrade());
        move || {
            p.popdown();
            if let Some(t) = t.upgrade() {
                t.search_set_regex(None, 0);
                t.grab_focus();
            }
        }
    };

    let f = prev.clone();
    entry.connect_activate(move |_| f());
    let f = prev.clone();
    entry.connect_previous_match(move |_| f());
    let f = next.clone();
    entry.connect_next_match(move |_| f());
    let f = hide.clone();
    entry.connect_stop_search(move |_| f());
    let f = prev;
    up.connect_clicked(move |_| f());
    let f = next.clone();
    down.connect_clicked(move |_| f());
    close.connect_clicked(move |_| hide());
    // Shift+Enter searches downwards.
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed(move |_, key, _, mods| {
        let enter = matches!(key, gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter);
        if enter && mods.contains(gtk::gdk::ModifierType::SHIFT_MASK) {
            next();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    entry.add_controller(keys);

    let t = term.downgrade();
    move || {
        let Some(t) = t.upgrade() else { return };
        let width = t.width();
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(
            (width - 12).max(0),
            4,
            1,
            1,
        )));
        popover.popup();
        entry.grab_focus();
        if let Some(text) = t
            .text_selected(vte::Format::Text)
            .filter(|s| !s.contains('\n'))
        {
            entry.set_text(&text);
        }
        entry.select_region(0, -1);
    }
}

/// Escape PCRE2 special characters, so the search text matches literally.
fn escape_regex(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if "\\^$.|?*+()[]{}".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A local shell in a new tab.
pub fn open_local(tab_view: &adw::TabView) {
    crate::panes::open(tab_view, crate::panes::PaneSpec::Local, None);
}

/// A pane running the user's shell on this computer.
pub struct LocalPane {
    term: vte::Terminal,
}

impl LocalPane {
    pub fn new(status: PaneStatus) -> Rc<LocalPane> {
        let term = new_terminal();
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        term.spawn_async(
            vte::PtyFlags::DEFAULT,
            None,
            &[shell.as_str()],
            &[],
            glib::SpawnFlags::DEFAULT,
            || {},
            -1,
            gtk::gio::Cancellable::NONE,
            |res| {
                if let Err(e) = res {
                    tracing::error!("could not start local shell: {e}");
                }
            },
        );
        term.connect_child_exited(|t, _| feed_status(t, "\r\n[process exited]"));
        status.set_title("Local");
        status.set_tooltip("Local shell");
        Rc::new(LocalPane { term })
    }
}

impl Pane for LocalPane {
    fn widget(&self) -> gtk::Widget {
        self.term.clone().upcast()
    }
    fn terminal(&self) -> vte::Terminal {
        self.term.clone()
    }
    fn split_spec(&self) -> PaneSpec {
        PaneSpec::Local
    }
    fn shutdown(&self) {}
}

/// Write a status line in dim text, so it stands apart from remote output.
pub fn feed_status(term: &vte::Terminal, text: &str) {
    term.feed(format!("\x1b[2m{}\x1b[0m\r\n", text.replace('\n', "\r\n")).as_bytes());
}

/// Write an error line in bold red.
pub fn feed_error(term: &vte::Terminal, text: &str) {
    term.feed(format!("\x1b[1;31m{}\x1b[0m\r\n", text.replace('\n', "\r\n")).as_bytes());
}
