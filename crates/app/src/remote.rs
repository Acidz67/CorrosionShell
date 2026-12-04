//! Opening saved sessions in tabs.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use adw::prelude::*;
use corrosion_core::{Error, Protocol, SessionProfile};
use corrosion_ssh::{ShellChannel, ShellEvent, SshConnection};
use gtk::glib;
use vte::prelude::*;

use crate::file_panel::{self, FilePanel};
use crate::login::{self, LoginRequest};
use crate::prompts::{self, Prompter};
use crate::terminal;
use crate::transfer_tab::{Source, TransferLinks};

/// Open `profile` in a new tab. `initial_secret` is a password or key
/// passphrase the user just typed in the connection dialog. `jumps` are
/// the jump hosts to go through, outermost first (SSH and SFTP only).
pub fn open_session(
    tab_view: &adw::TabView,
    profile: SessionProfile,
    initial_secret: Option<String>,
    jumps: Vec<SessionProfile>,
) {
    match profile.protocol {
        Protocol::Ssh => SshTab::open(tab_view, profile, initial_secret, jumps),
        Protocol::Sftp | Protocol::Ftp | Protocol::Ftps => {
            crate::files_tab::open(tab_view, profile, initial_secret, jumps)
        }
        Protocol::Rdp => crate::rdp_tab::open(tab_view, profile, initial_secret),
    }
}

/// Tab tooltip: `user@host:port`, and the jump hosts if any.
pub fn tooltip(profile: &SessionProfile, jumps: &[SessionProfile]) -> String {
    let mut text = format!("{}@{}:{}", profile.username, profile.host, profile.port);
    if !jumps.is_empty() {
        let names: Vec<&str> = jumps.iter().map(|j| j.name.as_str()).collect();
        text += &format!("\nvia {}", names.join(" → "));
    }
    text
}

/// Turn on X11 forwarding to this desktop's display (XWayland on Wayland),
/// or say in the terminal why it cannot be.
fn x11_forwarding(conn: &SshConnection, status: &async_channel::Sender<String>) {
    let result = corrosion_ssh::X11Display::from_env()
        .map_err(|e| e.to_string())
        .and_then(|d| {
            let name = d.name.clone();
            conn.enable_x11_forwarding(d)
                .map(|()| name)
                .map_err(|e| e.to_string())
        });
    let _ = status.try_send(match result {
        Ok(name) => format!("X11 forwarding to display {name}"),
        Err(e) => format!("X11 forwarding is off: {e}"),
    });
}

/// Widget name of SSH tab pages, so the window can tell them apart.
pub const SSH_PAGE_NAME: &str = "ssh-session";

/// Default width of the file panel.
const PANEL_WIDTH: i32 = 280;

/// One SSH terminal tab with a remote file panel on the left. Survives
/// disconnects: the banner offers to reconnect into the same terminal.
struct SshTab {
    profile: SessionProfile,
    /// Jump hosts, outermost first.
    jumps: Vec<SessionProfile>,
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
    panel: Rc<FilePanel>,
    paned: gtk::Paned,
    /// Marks this tab's shell on the server so its folder can be found.
    tag: String,
    /// Pending "where is the shell now?" check, debounced after Enter.
    cwd_check: Cell<Option<glib::SourceId>>,
    /// Whether finding the shell through `/proc` has worked on this server
    /// (`None` until the first check).
    proc_cwd: Cell<Option<bool>>,
    /// The shell reports its folder itself (OSC 7), so no polling needed.
    osc7: Cell<bool>,
    tab_view: glib::WeakRef<adw::TabView>,
    /// Side-by-side transfer tabs riding on this tab's connection.
    transfers: TransferLinks,
}

impl SshTab {
    fn open(
        tab_view: &adw::TabView,
        profile: SessionProfile,
        initial_secret: Option<String>,
        jumps: Vec<SessionProfile>,
    ) {
        let term = terminal::new_terminal();
        let banner = adw::Banner::new("");
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.set_widget_name(SSH_PAGE_NAME);
        root.append(&banner);

        // Filled in once the tab exists: the panel needs to reach the shell.
        let tab_ref: Rc<RefCell<Weak<SshTab>>> = Rc::default();
        let t = tab_ref.clone();
        let panel = FilePanel::new(tab_view, move |dir| {
            if let Some(tab) = t.borrow().upgrade() {
                tab.cd_terminal(dir);
            }
        });
        let paned = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .start_child(panel.widget())
            .end_child(&term)
            .resize_start_child(false)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .position(PANEL_WIDTH)
            .vexpand(true)
            .build();
        root.append(&paned);

        let page = tab_view.append(&root);
        page.set_title(&profile.name);
        page.set_tooltip(&glib::markup_escape_text(&tooltip(&profile, &jumps)));
        page.set_icon(Some(&gtk::gio::ThemedIcon::new(
            "utilities-terminal-symbolic",
        )));
        tab_view.set_selected_page(&page);

        let tab = Rc::new(SshTab {
            profile,
            jumps,
            initial_secret: RefCell::new(initial_secret),
            term: term.clone(),
            banner: banner.clone(),
            page: page.clone(),
            shell: RefCell::default(),
            conn: RefCell::default(),
            login_task: RefCell::default(),
            generation: Cell::new(0),
            last_size: Cell::new((0, 0)),
            panel: panel.clone(),
            paned: paned.clone(),
            tag: uuid::Uuid::new_v4().to_string(),
            cwd_check: Cell::default(),
            proc_cwd: Cell::default(),
            osc7: Cell::new(false),
            tab_view: tab_view.downgrade(),
            transfers: TransferLinks::default(),
        });
        tab_ref.replace(Rc::downgrade(&tab));
        if let Some(dir) = tab.profile.initial_dir.as_deref().filter(|d| !d.is_empty()) {
            panel.set_start_dir(dir);
        }

        // Show/hide the file panel: Ctrl+Shift+E here, or the window's
        // header button (which activates this action on the current tab).
        let actions = gtk::gio::SimpleActionGroup::new();
        let toggle = gtk::gio::SimpleAction::new("toggle-files", None);
        let weak = Rc::downgrade(&tab);
        toggle.connect_activate(move |_, _| {
            if let Some(tab) = weak.upgrade() {
                tab.toggle_panel();
            }
        });
        actions.add_action(&toggle);
        let transfer = gtk::gio::SimpleAction::new("open-transfer", None);
        let weak = Rc::downgrade(&tab);
        transfer.connect_activate(move |_, _| {
            if let Some(tab) = weak.upgrade() {
                tab.open_transfer();
            }
        });
        actions.add_action(&transfer);
        let weak = Rc::downgrade(&tab);
        panel.connect_open_transfer(move || {
            if let Some(tab) = weak.upgrade() {
                tab.open_transfer();
            }
        });
        root.insert_action_group("tab", Some(&actions));
        let keys = gtk::ShortcutController::new();
        // Capture phase, so the terminal does not swallow the keys first.
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control><Shift>e"),
            Some(gtk::NamedAction::new("tab.toggle-files")),
        ));
        root.add_controller(keys);

        // Follow the terminal's folder: shells that report it (OSC 7) are
        // tracked directly; otherwise ask the server after each Enter.
        let weak = Rc::downgrade(&tab);
        term.connect_current_directory_uri_changed(move |t| {
            let Some(tab) = weak.upgrade() else { return };
            if let Some(dir) = t
                .current_directory_uri()
                .and_then(|u| file_panel::path_from_uri(&u))
            {
                tab.osc7.set(true);
                tab.panel.terminal_dir(&dir);
            }
        });
        let weak = Rc::downgrade(&tab);
        panel.connect_follow_enabled(move || {
            if let Some(tab) = weak.upgrade() {
                tab.check_cwd(Duration::ZERO);
            }
        });

        // Widgets only hold weak references to the tab, so closing the
        // page frees everything.
        let weak = Rc::downgrade(&tab);
        term.connect_commit(move |_, text, _| {
            let Some(tab) = weak.upgrade() else { return };
            if let Some(shell) = tab.shell.borrow().clone() {
                shell.write(text.as_bytes());
            }
            if text.contains('\r') {
                // Give the command a moment to run (e.g. `cd`), then look.
                tab.check_cwd(Duration::from_millis(400));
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
            jumps: self.jumps.clone(),
        };
        let (cols, rows) = (
            self.term.column_count().max(20) as u32,
            self.term.row_count().max(5) as u32,
        );

        let tag = self.tag.clone();
        let x11 = self.profile.x11_forwarding;
        let task = crate::runtime().spawn(async move {
            let result = async {
                let x11_status = status_tx.clone();
                let conn = login::login(req, prompter, status_tx).await?;
                if x11 {
                    x11_forwarding(&conn, &x11_status);
                }
                let (shell, events) = conn.open_tagged_shell(cols, rows, &tag).await?;
                if x11 && conn.x11_refused() {
                    let _ = x11_status.try_send(
                        "X11 forwarding was refused by the server (it needs X11Forwarding yes in sshd_config and xauth installed)".into(),
                    );
                }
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
        self.conn.replace(Some(conn.clone()));
        self.shell.replace(Some(shell));
        self.transfers.attach_all(&Source::Ssh(conn.clone()));
        self.last_size.set((0, 0));
        self.term.grab_focus();

        // File panel: SFTP on the same connection, no second login.
        let task = crate::runtime().spawn(async move { conn.open_sftp().await });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(result) = task.await else { return };
            let Some(tab) = weak.upgrade() else { return };
            if tab.generation.get() != generation {
                return;
            }
            match result {
                Ok(fs) => {
                    tab.panel
                        .set_fs(Some(Arc::new(fs) as Arc<dyn corrosion_core::RemoteFs>));
                    // Once the shell has started, sync to its folder,
                    // unless the profile names a folder to start in.
                    if tab.profile.initial_dir.is_none() {
                        tab.check_cwd(Duration::from_millis(1500));
                    }
                }
                Err(e) => tab.panel.set_unavailable(&e),
            }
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

    /// Open a side-by-side local/remote transfer tab on this connection.
    fn open_transfer(&self) {
        let (Some(conn), Some(tab_view)) = (self.conn.borrow().clone(), self.tab_view.upgrade())
        else {
            return;
        };
        self.transfers.open(
            &tab_view,
            &self.profile,
            Source::Ssh(conn),
            self.panel.current_dir(),
        );
    }

    fn toggle_panel(&self) {
        let w = self.panel.widget();
        let show = !w.is_visible();
        w.set_visible(show);
        if show {
            if self.paned.position() < 120 {
                self.paned.set_position(PANEL_WIDTH);
            }
        } else {
            self.term.grab_focus();
        }
    }

    /// `cd` the remote shell into `dir` (from the panel's menu).
    fn cd_terminal(&self, dir: &str) {
        let Some(shell) = self.shell.borrow().clone() else {
            return;
        };
        // Leading space keeps it out of most shells' history.
        shell.write(format!(" cd {}\r", file_panel::shell_quote(dir)).into_bytes());
        self.panel.terminal_dir(dir);
        // After the menu that asked for this has closed and restored focus.
        let term = self.term.clone();
        glib::idle_add_local_once(move || {
            term.grab_focus();
        });
    }

    /// Ask the server for the shell's folder after `delay`, then point the
    /// panel there. Skipped while the shell reports its folder itself, and
    /// given up once the server has shown it cannot answer.
    fn check_cwd(self: &Rc<Self>, delay: Duration) {
        if self.osc7.get()
            || self.proc_cwd.get() == Some(false)
            || !self.panel.follows_terminal()
            || !self.panel.widget().is_visible()
        {
            return;
        }
        let weak = Rc::downgrade(self);
        file_panel::debounce(&self.cwd_check, delay, move || {
            let Some(tab) = weak.upgrade() else { return };
            tab.cwd_check.set(None);
            let Some(conn) = tab.conn.borrow().clone() else {
                return;
            };
            let generation = tab.generation.get();
            let tag = tab.tag.clone();
            let task = crate::runtime().spawn(async move { conn.shell_cwd(&tag).await });
            let weak = Rc::downgrade(&tab);
            glib::spawn_future_local(async move {
                let Ok(result) = task.await else { return };
                let Some(tab) = weak.upgrade() else { return };
                if tab.generation.get() != generation {
                    return;
                }
                match result {
                    Ok(Some(dir)) => {
                        tab.proc_cwd.set(Some(true));
                        tab.panel.terminal_dir(&dir);
                    }
                    // Never worked here (not Linux, or LC_* refused).
                    Ok(None) | Err(_) if tab.proc_cwd.get().is_none() => {
                        tracing::info!(
                            "cannot track the shell's folder on {}; the file panel will not follow it",
                            tab.profile.host
                        );
                        tab.proc_cwd.set(Some(false));
                    }
                    // Worked before: probably `sudo -i` or similar.
                    Ok(None) | Err(_) => {}
                }
            });
        });
    }

    fn drop_connection(&self) {
        if let Some(id) = self.cwd_check.take() {
            id.remove();
        }
        self.panel.set_fs(None);
        self.transfers.detach_all();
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
