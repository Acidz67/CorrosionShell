use adw::prelude::*;
use corrosion_ssh::{ShellChannel, ShellEvent};
use gtk::glib;
use tokio::sync::mpsc;
use vte::prelude::*;

fn new_terminal() -> vte::Terminal {
    let term = vte::Terminal::builder()
        .hexpand(true)
        .vexpand(true)
        .scrollback_lines(10_000)
        .build();
    term.set_font(Some(&gtk::pango::FontDescription::from_string(
        "Monospace 11",
    )));
    term
}

/// A local shell, mostly useful as a smoke test of the terminal widget.
pub fn open_local(tab_view: &adw::TabView) {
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
    let page = tab_view.append(&term);
    page.set_title("Local");
    tab_view.set_selected_page(&page);
    term.grab_focus();
}

/// Bind a VTE widget to a remote SSH shell: keystrokes go to the channel,
/// channel output is fed into the widget, and size changes are forwarded.
pub fn attach_remote(
    term: &vte::Terminal,
    shell: ShellChannel,
    mut events: mpsc::UnboundedReceiver<ShellEvent>,
    keepalive: impl std::any::Any,
) {
    let input = shell.clone();
    term.connect_commit(move |_, text, _| input.write(text.as_bytes()));

    // VTE has no resize signal for the grid, so check on each frame.
    let resize = shell.clone();
    let last = std::cell::Cell::new((0, 0));
    term.add_tick_callback(move |t, _| {
        let size = (t.column_count() as u32, t.row_count() as u32);
        if size != last.get() && size.0 > 0 {
            last.set(size);
            resize.resize(size.0, size.1);
        }
        glib::ControlFlow::Continue
    });

    // Bridge tokio -> GTK main loop.
    let (tx, rx) = async_channel::unbounded();
    crate::runtime().spawn(async move {
        while let Some(ev) = events.recv().await {
            if tx.send(ev).await.is_err() {
                break;
            }
        }
    });
    let term = term.clone();
    glib::spawn_future_local(async move {
        // Owning `keepalive` here keeps the SSH connection open until the
        // shell ends.
        let _keepalive = keepalive;
        while let Ok(ev) = rx.recv().await {
            match ev {
                ShellEvent::Data(bytes) => term.feed(&bytes),
                ShellEvent::Exit(_) | ShellEvent::Closed => {
                    term.feed(b"\r\n[session closed]\r\n");
                    break;
                }
            }
        }
    });
}

pub fn new_remote_terminal() -> vte::Terminal {
    new_terminal()
}
