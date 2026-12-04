//! SSH tunnel manager: saved local, remote and SOCKS port forwards that can
//! be started and stopped from a dialog, like MobaXterm's MobaSSHTunnel.
//!
//! Each running tunnel has its own SSH connection (through the session's
//! jump hosts), owned by a task on the tokio runtime. Events come back to
//! the GTK main loop over a channel.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use adw::prelude::*;
use corrosion_core::{Error, Protocol, SessionProfile, Tunnel, TunnelKind};
use corrosion_ssh::{ForwardStats, SshConnection, run_local_forward, run_socks_proxy};
use corrosion_store::ProfileStore;
use gtk::glib;
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::login::{self, LoginRequest};
use crate::prompts::Prompter;

/// What a started tunnel is doing.
#[derive(Debug, Clone)]
enum RunState {
    /// Logging in; the latest progress line.
    Connecting(String),
    /// Forwarding. Where it listens, when the port was left to the OS
    /// or server (port 0); otherwise empty.
    Up(String),
    /// Stopped by an error.
    Failed(String),
}

struct Running {
    state: RunState,
    stats: Arc<ForwardStats>,
    /// Asks the task to close the connection cleanly.
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::AbortHandle>,
    /// Tells a restarted tunnel's events from the old run's.
    run: u64,
}

enum Event {
    Status(String),
    Up(String),
    Ended(Result<(), Error>),
}

pub struct TunnelManager {
    store: Rc<RefCell<ProfileStore>>,
    window: glib::WeakRef<adw::ApplicationWindow>,
    toasts: adw::ToastOverlay,
    /// Header button, highlighted while any tunnel runs.
    button: gtk::Button,
    running: RefCell<HashMap<Uuid, Running>>,
    next_run: Cell<u64>,
    /// The open manager dialog, refreshed on every change.
    dialog: RefCell<Weak<TunnelsDialog>>,
}

impl TunnelManager {
    pub fn new(
        store: Rc<RefCell<ProfileStore>>,
        window: &adw::ApplicationWindow,
        toasts: &adw::ToastOverlay,
        button: &gtk::Button,
    ) -> Rc<Self> {
        Rc::new(Self {
            store,
            window: window.downgrade(),
            toasts: toasts.clone(),
            button: button.clone(),
            running: RefCell::default(),
            next_run: Cell::new(0),
            dialog: RefCell::default(),
        })
    }

    fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    /// Start every tunnel marked "start when CorrosionShell opens".
    pub fn autostart(self: &Rc<Self>) {
        let ids: Vec<Uuid> = self
            .store
            .borrow()
            .tunnels()
            .iter()
            .filter(|t| t.autostart)
            .map(|t| t.id)
            .collect();
        for id in ids {
            self.start(id);
        }
    }

    fn is_active(&self, id: Uuid) -> bool {
        self.running
            .borrow()
            .get(&id)
            .is_some_and(|r| !matches!(r.state, RunState::Failed(_)))
    }

    fn start(self: &Rc<Self>, id: Uuid) {
        if self.is_active(id) {
            return;
        }
        let run = self.next_run.get() + 1;
        self.next_run.set(run);
        let stats = Arc::new(ForwardStats::default());
        let prepared = self.prepare(id);
        let (tunnel, req) = match prepared {
            Ok(x) => x,
            Err(e) => {
                self.set_state(id, run, stats, RunState::Failed(e));
                return;
            }
        };
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let prompter = Prompter::new(&window);
        let (stop_tx, stop_rx) = oneshot::channel();
        let (events_tx, events_rx) = async_channel::unbounded();
        let (status_tx, status_rx) = async_channel::unbounded::<String>();

        // Login progress lines become status events.
        let tx = events_tx.clone();
        crate::runtime().spawn(async move {
            while let Ok(line) = status_rx.recv().await {
                let _ = tx.send(Event::Status(line)).await;
            }
        });
        let task_stats = stats.clone();
        let task = crate::runtime().spawn(async move {
            let result = run_tunnel(
                tunnel,
                req,
                prompter,
                status_tx,
                events_tx.clone(),
                task_stats,
                stop_rx,
            )
            .await;
            let _ = events_tx.send(Event::Ended(result)).await;
        });

        self.running.borrow_mut().insert(
            id,
            Running {
                state: RunState::Connecting("Starting…".into()),
                stats,
                stop: Some(stop_tx),
                task: Some(task.abort_handle()),
                run,
            },
        );
        self.changed();

        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(ev) = events_rx.recv().await {
                let Some(mgr) = weak.upgrade() else { return };
                let mut running = mgr.running.borrow_mut();
                let Some(r) = running.get_mut(&id).filter(|r| r.run == run) else {
                    return;
                };
                let ended = matches!(ev, Event::Ended(_));
                match ev {
                    Event::Status(line) => {
                        if matches!(r.state, RunState::Connecting(_)) {
                            r.state = RunState::Connecting(line);
                        }
                    }
                    Event::Up(desc) => r.state = RunState::Up(desc),
                    Event::Ended(Ok(())) => {
                        running.remove(&id);
                    }
                    Event::Ended(Err(Error::Cancelled)) => {
                        running.remove(&id);
                    }
                    Event::Ended(Err(e)) => {
                        r.state = RunState::Failed(login::tilde(&e.to_string()));
                        r.stop = None;
                        r.task = None;
                    }
                }
                drop(running);
                mgr.changed();
                if ended {
                    return;
                }
            }
        });
    }

    /// Look up everything the tunnel needs, or say what is missing.
    fn prepare(&self, id: Uuid) -> Result<(Tunnel, LoginRequest), String> {
        let store = self.store.borrow();
        let tunnel = store.tunnel(id).cloned().ok_or("tunnel was deleted")?;
        if let Some(problem) = tunnel.problem() {
            return Err(problem.to_owned());
        }
        let profile = store
            .get(tunnel.session)
            .cloned()
            .ok_or("its SSH session was deleted")?;
        if !matches!(profile.protocol, Protocol::Ssh | Protocol::Sftp) {
            return Err(format!("“{}” is not an SSH session", profile.name));
        }
        let jumps = store.jump_chain(&profile)?;
        Ok((
            tunnel,
            LoginRequest {
                profile,
                initial_secret: None,
                jumps,
            },
        ))
    }

    fn set_state(&self, id: Uuid, run: u64, stats: Arc<ForwardStats>, state: RunState) {
        self.running.borrow_mut().insert(
            id,
            Running {
                state,
                stats,
                stop: None,
                task: None,
                run,
            },
        );
        self.changed();
    }

    fn stop(&self, id: Uuid) {
        let Some(mut r) = self.running.borrow_mut().remove(&id) else {
            return;
        };
        match (r.stop.take(), r.task.take()) {
            // Connected: let it close the connection politely.
            (Some(stop), Some(task)) if matches!(r.state, RunState::Up(_)) => {
                if stop.send(()).is_err() {
                    task.abort();
                }
            }
            (_, Some(task)) => task.abort(),
            _ => {}
        }
        self.changed();
    }

    /// The tunnel changed on disk: restart it if it was running.
    fn restart_if_running(self: &Rc<Self>, id: Uuid) {
        if self.is_active(id) {
            self.stop(id);
            self.start(id);
        } else {
            // Clear a stale error.
            self.running.borrow_mut().remove(&id);
        }
    }

    fn save(&self) {
        if let Err(e) = self.store.borrow().save() {
            self.toast(&format!("Could not save tunnels: {e}"));
        }
    }

    fn changed(&self) {
        let active = self
            .running
            .borrow()
            .values()
            .filter(|r| matches!(r.state, RunState::Up(_)))
            .count();
        let failed = self
            .running
            .borrow()
            .values()
            .any(|r| matches!(r.state, RunState::Failed(_)));
        if active > 0 {
            self.button.add_css_class("accent");
        } else {
            self.button.remove_css_class("accent");
        }
        if failed {
            self.button.add_css_class("error");
        } else {
            self.button.remove_css_class("error");
        }
        self.button.set_tooltip_text(Some(&match active {
            0 => "SSH tunnels and port forwarding".to_owned(),
            1 => "SSH tunnels: 1 running".to_owned(),
            n => format!("SSH tunnels: {n} running"),
        }));
        if let Some(d) = self.dialog.borrow().upgrade() {
            d.refresh();
        }
    }

    /// Status line for a tunnel row.
    fn status(&self, id: Uuid) -> (String, bool) {
        match self.running.borrow().get(&id) {
            None => ("Stopped".into(), false),
            Some(r) => match &r.state {
                RunState::Connecting(line) => (format!("Connecting… {line}"), true),
                RunState::Up(bound) => {
                    let (open, total) = (r.stats.active(), r.stats.total());
                    let on = if bound.is_empty() {
                        String::new()
                    } else {
                        format!(" on {bound}")
                    };
                    (
                        format!(
                            "Running{on} · {open} open, {total} total, {}",
                            human_bytes(r.stats.bytes())
                        ),
                        true,
                    )
                }
                RunState::Failed(e) => (format!("Failed: {e}"), false),
            },
        }
    }

    pub fn show_dialog(self: &Rc<Self>) {
        if let Some(d) = self.dialog.borrow().upgrade() {
            d.dialog.present(self.window.upgrade().as_ref());
            return;
        }
        let d = TunnelsDialog::new(self);
        self.dialog.replace(Rc::downgrade(&d));
        d.dialog.present(self.window.upgrade().as_ref());
    }

    fn edit(self: &Rc<Self>, existing: Option<Tunnel>) {
        let sessions: Vec<SessionProfile> = self
            .store
            .borrow()
            .profiles()
            .iter()
            .filter(|p| matches!(p.protocol, Protocol::Ssh | Protocol::Sftp))
            .cloned()
            .collect();
        if sessions.is_empty() {
            self.toast("Save an SSH session first: tunnels run over one");
            return;
        }
        let weak = Rc::downgrade(self);
        let parent: gtk::Widget = match self.dialog.borrow().upgrade() {
            Some(d) => d.dialog.clone().upcast(),
            None => match self.window.upgrade() {
                Some(w) => w.upcast(),
                None => return,
            },
        };
        show_editor(&parent, existing, sessions, move |tunnel| {
            let Some(mgr) = weak.upgrade() else { return };
            let id = tunnel.id;
            mgr.store.borrow_mut().upsert_tunnel(tunnel);
            mgr.save();
            mgr.restart_if_running(id);
            mgr.changed();
        });
    }

    fn delete(&self, id: Uuid) {
        self.stop(id);
        self.store.borrow_mut().remove_tunnel(id);
        self.save();
        self.changed();
    }
}

/// Log in, set up the forward, and keep it up until stopped or the
/// connection drops.
async fn run_tunnel(
    tunnel: Tunnel,
    req: LoginRequest,
    prompter: Prompter,
    status: async_channel::Sender<String>,
    events: async_channel::Sender<Event>,
    stats: Arc<ForwardStats>,
    stop: oneshot::Receiver<()>,
) -> Result<(), Error> {
    // Bind first, so a busy port fails before any password prompt.
    let listener = match tunnel.kind {
        TunnelKind::Local | TunnelKind::Dynamic => {
            let addr = (tunnel.listen_host.as_str(), tunnel.listen_port);
            Some(tokio::net::TcpListener::bind(addr).await.map_err(|e| {
                Error::Connect(format!(
                    "cannot listen on {}: {e}",
                    corrosion_core::tunnel::host_port(&tunnel.listen_host, tunnel.listen_port)
                ))
            })?)
        }
        TunnelKind::Remote => None,
    };

    let conn = Arc::new(login::login(req, prompter, status).await?);
    let forward = async {
        match (tunnel.kind, listener) {
            (TunnelKind::Local, Some(listener)) => {
                let _ = events.send(Event::Up(local_addr(&listener, &tunnel))).await;
                run_local_forward(
                    conn.clone(),
                    listener,
                    tunnel.target_host.clone(),
                    tunnel.target_port,
                    stats.clone(),
                )
                .await
            }
            (TunnelKind::Dynamic, Some(listener)) => {
                let _ = events.send(Event::Up(local_addr(&listener, &tunnel))).await;
                run_socks_proxy(conn.clone(), listener, stats.clone()).await
            }
            _ => {
                let bound = conn
                    .request_remote_forward(
                        &tunnel.listen_host,
                        tunnel.listen_port,
                        &tunnel.target_host,
                        tunnel.target_port,
                        stats.clone(),
                    )
                    .await?;
                let bound = if tunnel.listen_port == 0 {
                    format!(
                        "server port {}",
                        corrosion_core::tunnel::host_port(&tunnel.listen_host, bound)
                    )
                } else {
                    String::new()
                };
                let _ = events.send(Event::Up(bound)).await;
                std::future::pending().await
            }
        }
    };

    let result = tokio::select! {
        r = forward => r,
        () = wait_closed(&conn) => Err(Error::Connect("the SSH connection was lost".into())),
        _ = stop => Ok(()),
    };
    let _ = conn.disconnect().await;
    result
}

/// The port the OS picked, when the tunnel asked for port 0.
fn local_addr(listener: &tokio::net::TcpListener, tunnel: &Tunnel) -> String {
    match listener.local_addr() {
        Ok(a) if tunnel.listen_port == 0 => a.to_string(),
        _ => String::new(),
    }
}

async fn wait_closed(conn: &SshConnection) {
    while !conn.is_closed() {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

fn human_bytes(n: u64) -> String {
    glib::format_size(n).to_string()
}

/// The OpenSSH flag letter, shown as a badge on each row.
fn kind_badge(kind: TunnelKind) -> gtk::Label {
    let (letter, tip) = match kind {
        TunnelKind::Local => ("-L", "Local forward"),
        TunnelKind::Remote => ("-R", "Remote forward"),
        TunnelKind::Dynamic => ("-D", "SOCKS proxy"),
    };
    gtk::Label::builder()
        .label(letter)
        .tooltip_text(tip)
        .width_chars(3)
        .css_classes(["monospace", "dim-label", "heading"])
        .build()
}

/// The manager dialog: one row per saved tunnel.
struct TunnelsDialog {
    dialog: adw::Dialog,
    manager: Weak<TunnelManager>,
    stack: gtk::Stack,
    group: adw::PreferencesGroup,
    rows: RefCell<Vec<(Uuid, adw::ActionRow, gtk::Switch)>>,
    /// Set while the code (not the user) flips a switch.
    updating: Rc<Cell<bool>>,
}

impl TunnelsDialog {
    fn new(manager: &Rc<TunnelManager>) -> Rc<Self> {
        let dialog = adw::Dialog::builder()
            .title("SSH Tunnels")
            .content_width(620)
            .content_height(460)
            .build();
        let add = gtk::Button::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text("New tunnel")
            .build();
        let header = adw::HeaderBar::new();
        header.pack_start(&add);

        let group = adw::PreferencesGroup::builder()
            .description(
                "Port forwards over your saved SSH sessions, through their jump hosts. \
                 Each running tunnel keeps its own connection.",
            )
            .build();
        let page = adw::PreferencesPage::new();
        page.add(&group);

        let add_first = gtk::Button::builder()
            .label("_New Tunnel")
            .use_underline(true)
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .build();
        let empty = adw::StatusPage::builder()
            .icon_name("network-transmit-receive-symbolic")
            .title("No Tunnels")
            .description(
                "Forward a local port to a server behind SSH, publish a local port on \
                 the server, or run a SOCKS proxy through it.",
            )
            .child(&add_first)
            .build();
        let stack = gtk::Stack::builder().hexpand(true).vexpand(true).build();
        stack.add_named(&empty, Some("empty"));
        stack.add_named(&page, Some("list"));

        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&stack));
        dialog.set_child(Some(&view));

        let this = Rc::new(Self {
            dialog: dialog.clone(),
            manager: Rc::downgrade(manager),
            stack,
            group,
            rows: RefCell::default(),
            updating: Rc::default(),
        });
        for b in [&add, &add_first] {
            let m = Rc::downgrade(manager);
            b.connect_clicked(move |_| {
                if let Some(m) = m.upgrade() {
                    m.edit(None);
                }
            });
        }

        // Live counters while open.
        let weak = Rc::downgrade(&this);
        glib::timeout_add_local(Duration::from_secs(1), move || match weak.upgrade() {
            Some(d) => {
                d.update();
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
        // The dialog owns itself while open.
        let keep = RefCell::new(Some(this.clone()));
        dialog.connect_closed(move |_| {
            keep.borrow_mut().take();
        });
        this.rebuild();
        this
    }

    /// Rebuild rows if tunnels were added or removed, else update them.
    fn refresh(&self) {
        let Some(m) = self.manager.upgrade() else {
            return;
        };
        let ids: Vec<Uuid> = m.store.borrow().tunnels().iter().map(|t| t.id).collect();
        let shown: Vec<Uuid> = self.rows.borrow().iter().map(|r| r.0).collect();
        if ids == shown {
            self.update_titles();
            self.update();
        } else {
            self.rebuild();
        }
    }

    fn rebuild(&self) {
        let Some(m) = self.manager.upgrade() else {
            return;
        };
        for (_, row, _) in self.rows.take() {
            self.group.remove(&row);
        }
        let tunnels = m.store.borrow().tunnels().to_vec();
        self.stack
            .set_visible_child_name(if tunnels.is_empty() { "empty" } else { "list" });
        let mut rows = Vec::new();
        for t in tunnels {
            let row = adw::ActionRow::builder().subtitle_lines(3).build();
            row.add_prefix(&kind_badge(t.kind));
            let switch = gtk::Switch::builder()
                .valign(gtk::Align::Center)
                .tooltip_text("Start or stop")
                .build();
            let edit = gtk::Button::builder()
                .icon_name("document-edit-symbolic")
                .tooltip_text("Edit")
                .valign(gtk::Align::Center)
                .css_classes(["flat"])
                .build();
            let delete = gtk::Button::builder()
                .icon_name("user-trash-symbolic")
                .tooltip_text("Delete")
                .valign(gtk::Align::Center)
                .css_classes(["flat"])
                .build();
            row.add_suffix(&switch);
            row.add_suffix(&edit);
            row.add_suffix(&delete);
            row.set_activatable_widget(Some(&switch));

            let id = t.id;
            let (mgr, updating) = (Rc::downgrade(&m), self.updating.clone());
            switch.connect_active_notify(move |sw| {
                if updating.get() {
                    return;
                }
                let on = sw.is_active();
                if let Some(m) = mgr.upgrade() {
                    // Deferred: starting refreshes this dialog.
                    glib::idle_add_local_once(move || {
                        if on {
                            m.start(id);
                        } else {
                            m.stop(id);
                        }
                    });
                }
            });
            let mgr = Rc::downgrade(&m);
            edit.connect_clicked(move |_| {
                let Some(m) = mgr.upgrade() else { return };
                let t = m.store.borrow().tunnel(id).cloned();
                if let Some(t) = t {
                    m.edit(Some(t));
                }
            });
            let (mgr, dialog) = (Rc::downgrade(&m), self.dialog.clone());
            delete.connect_clicked(move |_| {
                let Some(m) = mgr.upgrade() else { return };
                let name = m
                    .store
                    .borrow()
                    .tunnel(id)
                    .map(|t| {
                        if t.name.is_empty() {
                            t.summary()
                        } else {
                            t.name.clone()
                        }
                    })
                    .unwrap_or_default();
                let confirm = adw::AlertDialog::builder()
                    .heading(format!("Delete tunnel “{name}”?"))
                    .body("It is stopped if it is running.")
                    .build();
                confirm.add_responses(&[("cancel", "_Cancel"), ("delete", "_Delete")]);
                confirm.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
                confirm.set_close_response("cancel");
                let mgr = Rc::downgrade(&m);
                confirm.choose(Some(&dialog), gtk::gio::Cancellable::NONE, move |r| {
                    if r == "delete"
                        && let Some(m) = mgr.upgrade()
                    {
                        m.delete(id);
                    }
                });
            });
            self.group.add(&row);
            rows.push((id, row, switch));
        }
        self.rows.replace(rows);
        self.update_titles();
        self.update();
    }

    fn update_titles(&self) {
        let Some(m) = self.manager.upgrade() else {
            return;
        };
        let store = m.store.borrow();
        for (id, row, _) in self.rows.borrow().iter() {
            let Some(t) = store.tunnel(*id) else { continue };
            let session = store
                .get(t.session)
                .map_or("(deleted session)".to_owned(), |p| p.name.clone());
            let title = if t.name.is_empty() {
                format!("{} via {session}", t.kind.label())
            } else {
                t.name.clone()
            };
            row.set_title(&glib::markup_escape_text(&title));
            row.set_tooltip_text(Some(&format!("ssh -N {}", t.ssh_flag())));
        }
    }

    /// Status lines and switches.
    fn update(&self) {
        let Some(m) = self.manager.upgrade() else {
            return;
        };
        self.updating.set(true);
        let store = m.store.borrow();
        for (id, row, switch) in self.rows.borrow().iter() {
            let Some(t) = store.tunnel(*id) else { continue };
            let (status, on) = m.status(*id);
            let summary = t.summary();
            let session = store
                .get(t.session)
                .map_or("(deleted session)".to_owned(), |p| p.name.clone());
            row.set_subtitle(&glib::markup_escape_text(&format!(
                "{summary}\nvia {session} · {status}"
            )));
            if status.starts_with("Failed") {
                row.add_css_class("error");
            } else {
                row.remove_css_class("error");
            }
            if switch.is_active() != on {
                switch.set_active(on);
            }
        }
        self.updating.set(false);
    }
}

/// New / edit tunnel dialog.
fn show_editor(
    parent: &gtk::Widget,
    existing: Option<Tunnel>,
    sessions: Vec<SessionProfile>,
    on_save: impl Fn(Tunnel) + 'static,
) {
    let editing = existing.is_some();
    let base = existing.unwrap_or_else(|| Tunnel::new(TunnelKind::Local, sessions[0].id));
    let dialog = adw::Dialog::builder()
        .title(if editing { "Edit Tunnel" } else { "New Tunnel" })
        .content_width(500)
        .build();

    let name = adw::EntryRow::builder().title("Name (optional)").build();
    let kind_labels: Vec<&str> = TunnelKind::ALL.iter().map(|k| k.label()).collect();
    let kind = adw::ComboRow::builder()
        .title("Type")
        .model(&gtk::StringList::new(&kind_labels))
        .build();
    let session_labels: Vec<String> = sessions
        .iter()
        .map(|p| format!("{} ({}@{})", p.name, p.username, p.host))
        .collect();
    let session_labels: Vec<&str> = session_labels.iter().map(String::as_str).collect();
    let session = adw::ComboRow::builder()
        .title("SSH session")
        .model(&gtk::StringList::new(&session_labels))
        .build();
    let general = adw::PreferencesGroup::new();
    general.add(&name);
    general.add(&kind);
    general.add(&session);

    let listen_host = adw::EntryRow::builder().title("Address").build();
    let listen_port = adw::SpinRow::with_range(0.0, 65535.0, 1.0);
    listen_port.set_title("Port");
    let listen = adw::PreferencesGroup::new();
    listen.add(&listen_host);
    listen.add(&listen_port);

    let target_host = adw::EntryRow::builder().title("Host").build();
    let target_port = adw::SpinRow::with_range(0.0, 65535.0, 1.0);
    target_port.set_title("Port");
    let target = adw::PreferencesGroup::new();
    target.add(&target_host);
    target.add(&target_port);

    let autostart = adw::SwitchRow::builder()
        .title("Start when CorrosionShell opens")
        .build();
    let options = adw::PreferencesGroup::new();
    options.add(&autostart);

    let page = adw::PreferencesPage::new();
    for g in [&general, &listen, &target, &options] {
        page.add(g);
    }

    let cancel = gtk::Button::with_mnemonic("_Cancel");
    let save = gtk::Button::builder()
        .label("_Save")
        .use_underline(true)
        .css_classes(["suggested-action"])
        .build();
    let header = adw::HeaderBar::builder()
        .show_start_title_buttons(false)
        .show_end_title_buttons(false)
        .build();
    header.pack_start(&cancel);
    header.pack_end(&save);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(&page));
    dialog.set_child(Some(&view));

    // Fill in.
    name.set_text(&base.name);
    let kidx = TunnelKind::ALL
        .iter()
        .position(|k| *k == base.kind)
        .unwrap_or(0);
    kind.set_selected(kidx as u32);
    let sidx = sessions
        .iter()
        .position(|p| p.id == base.session)
        .unwrap_or(0);
    session.set_selected(sidx as u32);
    listen_host.set_text(&base.listen_host);
    listen_port.set_value(base.listen_port.into());
    target_host.set_text(&base.target_host);
    target_port.set_value(base.target_port.into());
    autostart.set_active(base.autostart);

    let sessions = Rc::new(sessions);
    let read = {
        let (name, kind, session, sessions) = (
            name.clone(),
            kind.clone(),
            session.clone(),
            sessions.clone(),
        );
        let (listen_host, listen_port) = (listen_host.clone(), listen_port.clone());
        let (target_host, target_port) = (target_host.clone(), target_port.clone());
        let autostart = autostart.clone();
        let base = base.clone();
        move || {
            let mut t = base.clone();
            t.name = name.text().trim().to_owned();
            t.kind = TunnelKind::ALL[(kind.selected() as usize).min(2)];
            t.session = sessions[(session.selected() as usize).min(sessions.len() - 1)].id;
            t.listen_host = listen_host.text().trim().to_owned();
            t.listen_port = listen_port.value() as u16;
            t.target_host = target_host.text().trim().to_owned();
            t.target_port = target_port.value() as u16;
            t.autostart = autostart.is_active();
            t
        }
    };
    let read = Rc::new(read);

    let update = {
        let read = read.clone();
        let (listen, target, options, save) = (
            listen.clone(),
            target.clone(),
            options.clone(),
            save.clone(),
        );
        let sessions = sessions.clone();
        move || {
            let t = read();
            let (listen_title, listen_desc, target_title, target_desc) = match t.kind {
                TunnelKind::Local => (
                    "Listen on this computer",
                    "Programs here connect to this address.",
                    "Destination, as seen from the server",
                    "For example a database only the server can reach, or localhost for the server itself.",
                ),
                TunnelKind::Remote => (
                    "Listen on the server",
                    "Port 0 lets the server choose. Listening on anything but localhost needs GatewayPorts on the server.",
                    "Destination, as seen from this computer",
                    "Where connections to the server's port end up, for example localhost:3000.",
                ),
                TunnelKind::Dynamic => (
                    "SOCKS proxy on this computer",
                    "Point a browser or other program at this SOCKS4/5 proxy; it reaches sites from the server.",
                    "",
                    "",
                ),
            };
            listen.set_title(listen_title);
            let mut desc = listen_desc.to_owned();
            let public = !matches!(
                t.listen_host.as_str(),
                "127.0.0.1" | "localhost" | "::1" | ""
            );
            if public && t.kind != TunnelKind::Remote {
                desc += " This address is reachable from other computers: anyone who can reach it can use the tunnel.";
            }
            listen.set_description(Some(&desc));
            target.set_title(target_title);
            target.set_description(Some(target_desc));
            target.set_visible(t.kind.has_target());
            let user_host = sessions
                .iter()
                .find(|p| p.id == t.session)
                .map(|p| format!("{}@{}", p.username, p.host))
                .unwrap_or_default();
            options.set_description(Some(&match t.problem() {
                Some(p) => format!("Not ready: {p}."),
                None => format!("Same as: ssh -N {} {user_host}", t.ssh_flag()),
            }));
            save.set_sensitive(t.problem().is_none());
        }
    };
    let update = Rc::new(update);
    update();
    for row in [&name, &listen_host, &target_host] {
        let u = update.clone();
        row.connect_changed(move |_| u());
    }
    for row in [&listen_port, &target_port] {
        let u = update.clone();
        row.connect_value_notify(move |_| u());
    }
    for row in [&kind, &session] {
        let u = update.clone();
        row.connect_selected_notify(move |_| u());
    }

    let dlg = dialog.clone();
    cancel.connect_clicked(move |_| {
        dlg.close();
    });
    let dlg = dialog.clone();
    save.connect_clicked(move |_| {
        let t = read();
        dlg.close();
        on_save(t);
    });
    dialog.present(Some(parent));
}
