//! Opening saved sessions in tabs.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use adw::prelude::*;
use corrosion_core::{Error, Protocol, SessionProfile};
use corrosion_ssh::{ShellChannel, ShellEvent, SshConnection};
use gtk::glib;
use vte::prelude::*;

use crate::login::{self, LoginRequest};
use crate::prompts::{self, Prompter};
use crate::terminal;

/// Open `profile` in a new tab. `initial_secret` is a password or key
/// passphrase the user just typed in the connection dialog.
pub fn open_session(
    tab_view: &adw::TabView,
    profile: SessionProfile,
    initial_secret: Option<String>,
) {
    match profile.protocol {
        Protocol::Ssh => SshTab::open(tab_view, profile, initial_secret),
        other => {
            let page = adw::StatusPage::builder()
                .icon_name("dialog-information-symbolic")
                .title(&profile.name)
                .description(format!("{other:?} sessions are not wired into the UI yet."))
                .build();
            let tab = tab_view.append(&page);
            tab.set_title(&profile.name);
            tab_view.set_selected_page(&tab);
        }
    }
}

/// One SSH terminal tab. Survives disconnects: the banner offers to
/// reconnect into the same terminal.
struct SshTab {
    profile: SessionProfile,
    initial_secret: RefCell<Option<String>>,
    term: vte::Terminal,
    banner: adw::Banner,
    page: adw::TabPage,
    /// Live shell and the connection that carries it.
    shell: RefCell<Option<ShellChannel>>,
    conn: RefCell<Option<Arc<SshConnection>>>,
    /// The in-flight login task, aborted if the tab closes.
    login_task: RefCell<Option<tokio::task::AbortHandle>>,
    /// Bumped on every (re)connect and on close, so stale events are ignored.
    generation: Cell<u64>,
    last_size: Cell<(u32, u32)>,
}

impl SshTab {
    fn open(tab_view: &adw::TabView, profile: SessionProfile, initial_secret: Option<String>) {
        let term = terminal::new_terminal();
        let banner = adw::Banner::new("");
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&banner);
        root.append(&term);

        let page = tab_view.append(&root);
        page.set_title(&profile.name);
        page.set_tooltip(&glib::markup_escape_text(&format!(
            "{}@{}:{}",
            profile.username, profile.host, profile.port
        )));
        page.set_icon(Some(&gtk::gio::ThemedIcon::new(
            "utilities-terminal-symbolic",
        )));
        tab_view.set_selected_page(&page);

        let tab = Rc::new(SshTab {
            profile,
            initial_secret: RefCell::new(initial_secret),
            term: term.clone(),
            banner: banner.clone(),
            page: page.clone(),
            shell: RefCell::default(),
            conn: RefCell::default(),
            login_task: RefCell::default(),
            generation: Cell::new(0),
            last_size: Cell::new((0, 0)),
        });

        // Widgets only hold weak references to the tab, so closing the
        // page frees everything.
        let weak = Rc::downgrade(&tab);
        term.connect_commit(move |_, text, _| {
            if let Some(shell) = weak.upgrade().and_then(|t| t.shell.borrow().clone()) {
                shell.write(text.as_bytes());
            }
        });

        // VTE has no grid-resize signal, so check on each frame.
        let weak = Rc::downgrade(&tab);
        term.add_tick_callback(move |t, _| {
            let Some(tab) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let size = (t.column_count() as u32, t.row_count() as u32);
            if size != tab.last_size.get()
                && size.0 > 0
                && let Some(shell) = tab.shell.borrow().as_ref()
            {
                tab.last_size.set(size);
                shell.resize(size.0, size.1);
            }
            glib::ControlFlow::Continue
        });

        let weak = Rc::downgrade(&tab);
        banner.connect_button_clicked(move |_| {
            if let Some(tab) = weak.upgrade() {
                tab.connect();
            }
        });

        // Keep the tab alive until its page is closed, then tear down.
        let handler = Rc::new(Cell::new(None));
        let h = handler.clone();
        let owned = RefCell::new(Some(tab.clone()));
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

        tab.connect();
    }

    fn connect(self: &Rc<Self>) {
        if self.login_task.borrow().is_some() {
            return;
        }
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        self.banner.set_revealed(false);
        self.page.set_loading(true);
        self.page.set_needs_attention(false);

        let prompter = Prompter::new(&self.term);
        let (status_tx, status_rx) = async_channel::unbounded::<String>();
        let (done_tx, done_rx) = async_channel::bounded(1);
        let req = LoginRequest {
            profile: self.profile.clone(),
            initial_secret: self.initial_secret.take(),
        };
        let (cols, rows) = (
            self.term.column_count().max(20) as u32,
            self.term.row_count().max(5) as u32,
        );

        let task = crate::runtime().spawn(async move {
            let result = async {
                let conn = login::login(req, prompter, status_tx).await?;
                let (shell, events) = conn.open_shell(cols, rows).await?;
                Ok::<_, Error>((Arc::new(conn), shell, events))
            }
            .await;
            let _ = done_tx.send(result).await;
        });
        self.login_task.replace(Some(task.abort_handle()));

        // Progress lines.
        let term = self.term.clone();
        glib::spawn_future_local(async move {
            while let Ok(line) = status_rx.recv().await {
                terminal::feed_status(&term, &line);
            }
        });

        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(result) = done_rx.recv().await else {
                return;
            };
            let Some(tab) = weak.upgrade() else { return };
            if tab.generation.get() != generation {
                return;
            }
            tab.login_task.replace(None);
            tab.page.set_loading(false);
            match result {
                Ok((conn, shell, events)) => tab.attach(generation, conn, shell, events),
                Err(e) => tab.login_failed(e),
            }
        });
    }

    fn attach(
        self: &Rc<Self>,
        generation: u64,
        conn: Arc<SshConnection>,
        shell: ShellChannel,
        mut events: tokio::sync::mpsc::UnboundedReceiver<ShellEvent>,
    ) {
        self.conn.replace(Some(conn));
        self.shell.replace(Some(shell));
        self.last_size.set((0, 0));
        self.term.grab_focus();

        // Bridge tokio -> GTK main loop.
        let (tx, rx) = async_channel::unbounded();
        crate::runtime().spawn(async move {
            while let Some(ev) = events.recv().await {
                if tx.send(ev).await.is_err() {
                    break;
                }
            }
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let mut exit_status = None;
            while let Ok(ev) = rx.recv().await {
                let Some(tab) = weak.upgrade() else { return };
                match ev {
                    ShellEvent::Data(bytes) => tab.term.feed(&bytes),
                    ShellEvent::Exit(code) => exit_status = code,
                    ShellEvent::Closed => break,
                }
            }
            if let Some(tab) = weak.upgrade()
                && tab.generation.get() == generation
            {
                tab.disconnected(exit_status);
            }
        });
    }

    fn drop_connection(&self) {
        if let Some(shell) = self.shell.take() {
            shell.close();
        }
        if let Some(conn) = self.conn.take() {
            crate::runtime().spawn(async move {
                let _ = conn.disconnect().await;
            });
        }
    }

    fn disconnected(&self, exit_status: Option<u32>) {
        self.drop_connection();
        let msg = match exit_status {
            Some(0) | None => "[session closed]".to_owned(),
            Some(code) => format!("[session closed, exit status {code}]"),
        };
        terminal::feed_status(&self.term, &format!("\r\n{msg}"));
        self.show_banner(
            &format!("Disconnected from {}", self.profile.host),
            "_Reconnect",
        );
        self.page.set_needs_attention(true);
    }

    fn login_failed(&self, e: Error) {
        match &e {
            Error::Cancelled => {
                terminal::feed_status(&self.term, "Login cancelled.");
                self.show_banner("Not connected", "_Connect");
            }
            Error::HostKeyChanged { .. } => {
                terminal::feed_error(
                    &self.term,
                    &format!("Error: {}", login::tilde(&e.to_string())),
                );
                self.show_banner("Host key changed: connection refused", "_Retry");
                prompts::show_host_key_changed(
                    &self.term,
                    &self.profile.host,
                    self.profile.port,
                    &e.to_string(),
                );
            }
            _ => {
                terminal::feed_error(
                    &self.term,
                    &format!("Error: {}", login::tilde(&e.to_string())),
                );
                self.show_banner("Connection failed", "_Retry");
            }
        }
        self.page.set_needs_attention(true);
    }

    fn show_banner(&self, title: &str, button: &str) {
        self.banner.set_title(&glib::markup_escape_text(title));
        self.banner.set_button_label(Some(button));
        self.banner.set_revealed(true);
    }

    /// The tab is closing: stop the login and close the connection.
    fn shutdown(&self) {
        self.generation.set(self.generation.get() + 1);
        if let Some(task) = self.login_task.take() {
            task.abort();
        }
        self.drop_connection();
    }
}
