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
    term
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
