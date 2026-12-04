use std::cell::RefCell;
use std::rc::{Rc, Weak};

use adw::prelude::*;
use corrosion_core::SessionProfile;
use corrosion_core::session_tree::{self, folder_name, join_folder, parent_folder};
use corrosion_store::{ProfileStore, SecretKind};
use gtk::{gio, glib};
use tracing::warn;
use uuid::Uuid;

use crate::connection_dialog::{self, DialogResult};
use crate::sidebar::{self, Sidebar, SidebarAction};
use crate::tunnels::TunnelManager;
use crate::{editor, keyring, panes, remote, terminal};

/// Main window state: saved sessions on the left, tabbed sessions on the right.
pub struct MainWindow {
    window: adw::ApplicationWindow,
    tab_view: adw::TabView,
    toasts: adw::ToastOverlay,
    store: Rc<RefCell<ProfileStore>>,
    sidebar: Sidebar,
    tunnels: Rc<TunnelManager>,
    split: adw::OverlaySplitView,
}

pub fn build(app: &adw::Application) -> adw::ApplicationWindow {
    let main = MainWindow::new(app);
    main.window.clone()
}

impl MainWindow {
    fn new(app: &adw::Application) -> Rc<Self> {
        let tab_view = adw::TabView::new();
        let tab_bar = adw::TabBar::builder()
            .view(&tab_view)
            .autohide(false)
            .build();

        let content = adw::ToolbarView::new();
        let header = adw::HeaderBar::new();
        let sidebar_toggle = gtk::ToggleButton::builder()
            .icon_name("sidebar-show-symbolic")
            .tooltip_text("Show or hide sessions (Ctrl+Shift+B)")
            .active(true)
            .build();
        header.pack_start(&sidebar_toggle);
        header.pack_start(&new_tab_menu(&tab_view));
        header.pack_start(
            &gtk::Button::builder()
                .icon_name("folder-remote-symbolic")
                .tooltip_text("Show or hide remote files (Ctrl+Shift+E)")
                .action_name("win.toggle-files")
                .build(),
        );
        let panes_button = panes_menu();
        header.pack_start(&panes_button);
        header.pack_start(
            &gtk::Button::builder()
                .icon_name("view-dual-symbolic")
                .tooltip_text("Open a side-by-side transfer tab: this computer ⇄ server")
                .action_name("win.open-transfer")
                .build(),
        );
        let tunnels_button = gtk::Button::builder()
            .icon_name("network-transmit-receive-symbolic")
            .tooltip_text("SSH tunnels and port forwarding")
            .action_name("win.tunnels")
            .build();
        header.pack_end(&tunnels_button);
        content.add_top_bar(&header);
        content.add_top_bar(&tab_bar);
        content.set_content(Some(&tab_view));

        let (store, load_error) = load_store();

        let this = Rc::new_cyclic(|weak: &Weak<MainWindow>| {
            let w = weak.clone();
            let sidebar = Sidebar::new(move |action| {
                if let Some(main) = w.upgrade() {
                    main.on_sidebar(action);
                }
            });
            let split = adw::OverlaySplitView::builder()
                .sidebar(sidebar.widget())
                .content(&content)
                .min_sidebar_width(240.0)
                .max_sidebar_width(360.0)
                .sidebar_width_fraction(0.22)
                .build();
            split
                .bind_property("show-sidebar", &sidebar_toggle, "active")
                .bidirectional()
                .sync_create()
                .build();
            let toasts = adw::ToastOverlay::new();
            toasts.set_child(Some(&split));
            let store = Rc::new(RefCell::new(store));
            let window = adw::ApplicationWindow::builder()
                .application(app)
                .title("CorrosionShell")
                .default_width(1200)
                .default_height(760)
                .width_request(360)
                .height_request(320)
                .content(&toasts)
                .build();
            let tunnels = TunnelManager::new(store.clone(), &window, &toasts, &tunnels_button);

            // Narrow windows: the sidebar floats over the tabs instead.
            let narrow = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
                adw::BreakpointConditionLengthType::MaxWidth,
                720.0,
                adw::LengthUnit::Sp,
            ));
            narrow.add_setter(&split, "collapsed", Some(&true.to_value()));
            window.add_breakpoint(narrow);
            MainWindow {
                window,
                tab_view: tab_view.clone(),
                toasts,
                store,
                sidebar,
                tunnels,
                split,
            }
        });

        this.refresh_sidebar();
        if let Some(e) = load_error {
            this.toast(&e);
        }

        let action = gio::SimpleAction::new("new-connection", None);
        let w = Rc::downgrade(&this);
        action.connect_activate(move |_, _| {
            if let Some(main) = w.upgrade() {
                main.edit(None);
            }
        });
        this.window.add_action(&action);
        app.set_accels_for_action("win.new-connection", &["<Control>n"]);

        let action = gio::SimpleAction::new("tunnels", None);
        let w = Rc::downgrade(&this);
        action.connect_activate(move |_, _| {
            if let Some(main) = w.upgrade() {
                main.tunnels.show_dialog();
            }
        });
        this.window.add_action(&action);

        let action = gio::SimpleAction::new("toggle-sidebar", None);
        let w = Rc::downgrade(&this);
        action.connect_activate(move |_, _| {
            if let Some(main) = w.upgrade() {
                main.split.set_show_sidebar(!main.split.shows_sidebar());
            }
        });
        this.window.add_action(&action);
        app.set_accels_for_action("win.toggle-sidebar", &["<Control><Shift>b"]);

        let action = gio::SimpleAction::new("find-session", None);
        let w = Rc::downgrade(&this);
        action.connect_activate(move |_, _| {
            if let Some(main) = w.upgrade() {
                main.split.set_show_sidebar(true);
                main.sidebar.focus_search();
            }
        });
        this.window.add_action(&action);
        app.set_accels_for_action("win.find-session", &["<Control><Shift>f"]);

        // Toggle the file panel of the current SSH tab; disabled elsewhere.
        let toggle = gio::SimpleAction::new("toggle-files", None);
        let tv = tab_view.clone();
        toggle.connect_activate(move |_, _| {
            if let Some(page) = tv.selected_page() {
                let _ = panes::active_widget(&page).activate_action("tab.toggle-files", None);
            }
        });
        let is_ssh = |tv: &adw::TabView| {
            tv.selected_page()
                .is_some_and(|p| panes::active_widget(&p).widget_name() == remote::SSH_PAGE_NAME)
        };
        toggle.set_enabled(is_ssh(&tab_view));
        let t = toggle.clone();
        tab_view.connect_selected_page_notify(move |tv| t.set_enabled(is_ssh(tv)));
        this.window.add_action(&toggle);

        // Open a local/remote transfer tab for the current SSH, SFTP or
        // FTP tab; disabled elsewhere.
        let transfer = gio::SimpleAction::new("open-transfer", None);
        let tv = tab_view.clone();
        transfer.connect_activate(move |_, _| {
            if let Some(page) = tv.selected_page() {
                let _ = panes::active_widget(&page).activate_action("tab.open-transfer", None);
            }
        });
        let has_files = |tv: &adw::TabView| {
            tv.selected_page().is_some_and(|p| {
                let name = panes::active_widget(&p).widget_name();
                name == remote::SSH_PAGE_NAME || name == crate::files_tab::FILES_PAGE_NAME
            })
        };
        transfer.set_enabled(has_files(&tab_view));
        let t = transfer.clone();
        tab_view.connect_selected_page_notify(move |tv| t.set_enabled(has_files(tv)));
        this.window.add_action(&transfer);
        // Which pane has focus can change what the tab's buttons act on.
        let (a, b) = (toggle.clone(), transfer.clone());
        this.window.connect_focus_widget_notify(glib::clone!(
            #[weak]
            tab_view,
            move |_| {
                a.set_enabled(is_ssh(&tab_view));
                b.set_enabled(has_files(&tab_view));
            }
        ));

        add_pane_actions(&this.window, &tab_view, app, &panes_button);

        // Network tools, aimed at the selected session's server if any.
        let tools = gio::SimpleAction::new("open-nettools", None);
        let tv = tab_view.clone();
        tools.connect_activate(move |_, _| {
            let target = tv.selected_page().and_then(|p| session_target(&p));
            crate::nettools_tab::open(&tv, target);
        });
        this.window.add_action(&tools);
        app.set_accels_for_action("win.open-nettools", &["<Control><Shift>k"]);

        // The window holds the state for its lifetime.
        let keep = RefCell::new(Some(this.clone()));
        this.window.connect_destroy(move |_| {
            keep.borrow_mut().take();
        });

        // Start with a local shell so the window is never empty.
        terminal::open_local(&tab_view);

        // Once the window is up, so login prompts have a parent.
        let tunnels = Rc::downgrade(&this.tunnels);
        glib::idle_add_local_once(move || {
            if let Some(t) = tunnels.upgrade() {
                t.autostart();
            }
        });
        this
    }

    fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    fn refresh_sidebar(&self) {
        let store = self.store.borrow();
        self.sidebar
            .set_data(store.profiles(), store.folders(), store.collapsed());
    }

    fn profile(&self, id: Uuid) -> Option<SessionProfile> {
        self.store.borrow().get(id).cloned()
    }

    fn persist(&self) {
        if let Err(e) = self.store.borrow().save() {
            warn!("could not save sessions: {e}");
            self.toast(&format!("Could not save sessions: {e}"));
        }
        self.refresh_sidebar();
    }

    fn on_sidebar(self: &Rc<Self>, action: SidebarAction) {
        match action {
            SidebarAction::New { folder } => {
                let template = folder.map(|f| {
                    let mut p = SessionProfile::new("", corrosion_core::Protocol::Ssh, "");
                    p.group = Some(f);
                    p
                });
                self.edit_new(template);
            }
            SidebarAction::Open(id) => {
                if let Some(p) = self.profile(id) {
                    self.open(p, None);
                }
            }
            SidebarAction::Edit(id) => {
                if let Some(p) = self.profile(id) {
                    self.edit(Some(p));
                }
            }
            SidebarAction::Duplicate(id) => self.duplicate(id),
            SidebarAction::Delete(id) => self.confirm_delete(id),
            SidebarAction::MoveSession { id, folder } => {
                if self.store.borrow_mut().move_session(id, folder.as_deref()) {
                    if let Some(f) = &folder {
                        self.expand_to(f);
                    }
                    self.persist();
                }
            }
            SidebarAction::NewFolder { parent } => self.new_folder(parent),
            SidebarAction::RenameFolder(path) => self.rename_folder(path),
            SidebarAction::MoveFolder { from, into } => {
                let to = join_folder(into.as_deref(), folder_name(&from));
                let result = self.store.borrow_mut().rename_folder(&from, &to);
                match result {
                    Ok(()) => {
                        if let Some(into) = &into {
                            self.expand_to(into);
                        }
                        self.persist();
                    }
                    Err(e) => self.toast(&format!("Could not move folder: {e}")),
                }
            }
            SidebarAction::DeleteFolder(path) => self.confirm_delete_folder(path),
            SidebarAction::ConnectAll(path) => self.connect_all(path),
            SidebarAction::SetCollapsed { folders, collapsed } => {
                {
                    let mut store = self.store.borrow_mut();
                    for f in &folders {
                        store.set_collapsed(f, collapsed);
                    }
                }
                self.persist();
            }
            SidebarAction::QuickConnect(profile) => self.quick_connect(profile),
        }
    }

    /// Open a host typed in the search box, and offer to save it.
    fn quick_connect(self: &Rc<Self>, profile: SessionProfile) {
        self.open(profile.clone(), None);
        let toast = adw::Toast::builder()
            .title(format!(
                "Opened without saving: {}",
                sidebar::address(&profile)
            ))
            .button_label("_Save…")
            .timeout(8)
            .build();
        let w = Rc::downgrade(self);
        toast.connect_button_clicked(move |_| {
            if let Some(main) = w.upgrade() {
                // Saving only, the tab is already open.
                let w = Rc::downgrade(&main);
                let saved = main.store.borrow().profiles().to_vec();
                connection_dialog::show_new(
                    &main.window,
                    Some(profile.clone()),
                    &saved,
                    move |mut r| {
                        if let Some(main) = w.upgrade() {
                            r.connect = false;
                            main.dialog_done(r);
                        }
                    },
                );
            }
        });
        self.toasts.add_toast(toast);
    }

    /// Copy a session, including its stored password or passphrase.
    fn duplicate(self: &Rc<Self>, id: Uuid) {
        let Some(mut p) = self.profile(id) else {
            return;
        };
        p.id = Uuid::new_v4();
        p.name = format!("{} (copy)", p.name);
        let new_id = p.id;
        let label = |kind| keyring_label(&p, kind);
        let labels = [
            (SecretKind::Password, label(SecretKind::Password)),
            (SecretKind::KeyPassphrase, label(SecretKind::KeyPassphrase)),
        ];
        self.store.borrow_mut().upsert(p);
        self.persist();
        crate::runtime().spawn(async move {
            for (kind, label) in labels {
                if let Some(secret) = keyring::get(id, kind).await {
                    keyring::set(new_id, kind, &label, &secret).await;
                }
            }
        });
    }

    /// Expand `folder` and its parents so a moved item stays visible.
    fn expand_to(&self, folder: &str) {
        let mut store = self.store.borrow_mut();
        for f in session_tree::folder_and_ancestors(folder) {
            store.set_collapsed(f, false);
        }
    }

    fn new_folder(self: &Rc<Self>, parent: Option<String>) {
        let heading = match &parent {
            Some(p) => format!("New Folder in “{}”", folder_name(p)),
            None => "New Folder".to_owned(),
        };
        let w = Rc::downgrade(self);
        let p = parent.clone();
        self.ask_folder_name(&heading, "_Create", "", parent, move |name| {
            let Some(main) = w.upgrade() else { return };
            let path = join_folder(p.as_deref(), &name);
            main.store.borrow_mut().add_folder(&path);
            main.expand_to(&path);
            main.persist();
        });
    }

    fn rename_folder(self: &Rc<Self>, path: String) {
        let parent = parent_folder(&path).map(str::to_owned);
        let w = Rc::downgrade(self);
        let (from, p) = (path.clone(), parent.clone());
        self.ask_folder_name(
            &format!("Rename “{}”", folder_name(&path)),
            "_Rename",
            folder_name(&path),
            parent,
            move |name| {
                let Some(main) = w.upgrade() else { return };
                let to = join_folder(p.as_deref(), &name);
                let result = main.store.borrow_mut().rename_folder(&from, &to);
                match result {
                    Ok(()) => main.persist(),
                    Err(e) => main.toast(&format!("Could not rename folder: {e}")),
                }
            },
        );
    }

    /// Ask for a folder name that is valid and unused inside `parent`.
    fn ask_folder_name(
        &self,
        heading: &str,
        accept: &str,
        initial: &str,
        parent: Option<String>,
        on_ok: impl Fn(String) + 'static,
    ) {
        let entry = gtk::Entry::builder()
            .text(initial)
            .placeholder_text("Folder name")
            .activates_default(true)
            .build();
        let dialog = adw::AlertDialog::builder()
            .heading(heading)
            .extra_child(&entry)
            .build();
        dialog.add_responses(&[("cancel", "_Cancel"), ("ok", accept)]);
        dialog.set_response_appearance("ok", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("ok"));
        dialog.set_close_response("cancel");

        let initial = initial.to_owned();
        let existing = self.store.borrow().all_folders();
        let valid = move |name: &str| {
            let name = name.trim();
            if name.is_empty() || name.contains('/') {
                return false;
            }
            if name == initial {
                return true;
            }
            let path = join_folder(parent.as_deref(), name);
            !existing.iter().any(|f| f.eq_ignore_ascii_case(&path))
        };
        dialog.set_response_enabled("ok", valid(&entry.text()));
        let d = dialog.clone();
        entry.connect_changed(move |e| d.set_response_enabled("ok", valid(&e.text())));

        let e = entry.clone();
        dialog.choose(
            Some(&self.window),
            gio::Cancellable::NONE,
            move |response| {
                if response == "ok" {
                    on_ok(e.text().trim().to_owned());
                }
            },
        );
        entry.grab_focus();
    }

    fn confirm_delete_folder(self: &Rc<Self>, path: String) {
        let count = session_tree::sessions_in_folder(self.store.borrow().profiles(), &path).len();
        let body = match count {
            0 => "The folder and its subfolders are removed.".to_owned(),
            1 => "The folder, its subfolders and the session in them are removed, with any password stored for it. Open tabs stay connected.".to_owned(),
            n => format!("The folder, its subfolders and the {n} sessions in them are removed, with any passwords stored for them. Open tabs stay connected."),
        };
        let dialog = adw::AlertDialog::builder()
            .heading(format!("Delete Folder “{}”?", folder_name(&path)))
            .body(body)
            .build();
        dialog.add_responses(&[("cancel", "_Cancel"), ("delete", "_Delete")]);
        dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        dialog.set_close_response("cancel");
        let w = Rc::downgrade(self);
        dialog.choose(
            Some(&self.window),
            gio::Cancellable::NONE,
            move |response| {
                let Some(main) = w.upgrade() else { return };
                if response != "delete" {
                    return;
                }
                let removed = main.store.borrow_mut().remove_folder(&path);
                main.persist();
                for p in removed {
                    crate::runtime().spawn(keyring::delete_all(p.id));
                }
            },
        );
    }

    /// Open every session in a folder. Asks first when that is a lot.
    fn connect_all(self: &Rc<Self>, path: String) {
        let ids = session_tree::sessions_in_folder(self.store.borrow().profiles(), &path);
        const ASK_ABOVE: usize = 8;
        if ids.len() <= ASK_ABOVE {
            for id in ids {
                if let Some(p) = self.profile(id) {
                    self.open(p, None);
                }
            }
            return;
        }
        let dialog = adw::AlertDialog::builder()
            .heading(format!("Open {} Sessions?", ids.len()))
            .body(format!(
                "Every session in “{}” and its subfolders opens in its own tab.",
                folder_name(&path)
            ))
            .build();
        dialog.add_responses(&[("cancel", "_Cancel"), ("open", "_Open All")]);
        dialog.set_response_appearance("open", adw::ResponseAppearance::Suggested);
        dialog.set_close_response("cancel");
        let w = Rc::downgrade(self);
        dialog.choose(
            Some(&self.window),
            gio::Cancellable::NONE,
            move |response| {
                let Some(main) = w.upgrade() else { return };
                if response == "open" {
                    for id in &ids {
                        if let Some(p) = main.profile(*id) {
                            main.open(p, None);
                        }
                    }
                }
            },
        );
    }

    fn edit(self: &Rc<Self>, existing: Option<SessionProfile>) {
        let w = Rc::downgrade(self);
        let saved = self.store.borrow().profiles().to_vec();
        connection_dialog::show(&self.window, existing, &saved, move |result| {
            if let Some(main) = w.upgrade() {
                main.dialog_done(result);
            }
        });
    }

    fn edit_new(self: &Rc<Self>, template: Option<SessionProfile>) {
        let w = Rc::downgrade(self);
        let saved = self.store.borrow().profiles().to_vec();
        connection_dialog::show_new(&self.window, template, &saved, move |result| {
            if let Some(main) = w.upgrade() {
                main.dialog_done(result);
            }
        });
    }

    fn dialog_done(self: &Rc<Self>, result: DialogResult) {
        let DialogResult {
            profile,
            secret,
            connect,
        } = result;
        self.store.borrow_mut().upsert(profile.clone());
        if let Some(group) = &profile.group {
            self.expand_to(group);
        }
        self.persist();

        if let Some(secret) = secret.clone() {
            let kind = match profile.auth {
                corrosion_core::AuthMethod::PublicKey { .. } => SecretKind::KeyPassphrase,
                _ => SecretKind::Password,
            };
            let label = keyring_label(&profile, kind);
            let id = profile.id;
            let w = Rc::downgrade(self);
            glib::spawn_future_local(async move {
                let task = crate::runtime()
                    .spawn(async move { keyring::set(id, kind, &label, &secret).await });
                let stored = task.await.unwrap_or(false);
                if !stored && let Some(main) = w.upgrade() {
                    main.toast("No keyring available: the password was not saved");
                }
            });
        }

        if connect {
            self.open(profile, secret);
        }
    }

    /// Open a tab for `profile`, through its jump hosts.
    fn open(&self, profile: SessionProfile, secret: Option<String>) {
        let jumps = match profile.protocol {
            corrosion_core::Protocol::Ssh | corrosion_core::Protocol::Sftp => {
                match self.store.borrow().jump_chain(&profile) {
                    Ok(jumps) => jumps,
                    Err(e) => {
                        self.toast(&format!("Cannot connect: {e}"));
                        return;
                    }
                }
            }
            _ => Vec::new(),
        };
        remote::open_session(&self.tab_view, profile, secret, jumps);
        if self.split.is_collapsed() {
            self.split.set_show_sidebar(false);
        }
    }

    fn confirm_delete(self: &Rc<Self>, id: Uuid) {
        let Some(p) = self.profile(id) else { return };
        let dialog = adw::AlertDialog::builder()
            .heading(format!("Delete “{}”?", p.name))
            .body(delete_body(&self.store.borrow(), id))
            .build();
        dialog.add_responses(&[("cancel", "_Cancel"), ("delete", "_Delete")]);
        dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        dialog.set_close_response("cancel");
        let w = Rc::downgrade(self);
        dialog.choose(
            Some(&self.window),
            gio::Cancellable::NONE,
            move |response| {
                let Some(main) = w.upgrade() else { return };
                if response != "delete" {
                    return;
                }
                main.store.borrow_mut().remove(id);
                main.persist();
                crate::runtime().spawn(keyring::delete_all(id));
            },
        );
    }
}

/// What deleting session `id` takes with it.
fn delete_body(store: &ProfileStore, id: Uuid) -> String {
    let mut body = "The saved session and any password stored for it in the keyring are removed. Open tabs stay connected.".to_owned();
    let jumpers = store
        .profiles()
        .iter()
        .filter(|p| p.jump_host == Some(id))
        .count();
    let tunnels = store.tunnels().iter().filter(|t| t.session == id).count();
    if jumpers > 0 {
        body += &format!(
            "\n\n{jumpers} other session(s) use it as their jump host and will stop connecting."
        );
    }
    if tunnels > 0 {
        body += &format!("\n\n{tunnels} tunnel(s) run over it and will stop working.");
    }
    body
}

fn keyring_label(profile: &SessionProfile, kind: SecretKind) -> String {
    format!(
        "CorrosionShell {} for {}@{}",
        if kind == SecretKind::Password {
            "password"
        } else {
            "key passphrase"
        },
        profile.username,
        profile.host
    )
}

fn load_store() -> (ProfileStore, Option<String>) {
    let path = match ProfileStore::default_path() {
        Ok(p) => p,
        Err(e) => {
            let tmp = std::env::temp_dir().join("corrosionshell-sessions.toml");
            return (
                ProfileStore::load(&tmp).unwrap_or_else(|_| ProfileStore::empty(tmp)),
                Some(format!("{e}; sessions will not be kept")),
            );
        }
    };
    match ProfileStore::load(&path) {
        Ok(store) => (store, None),
        Err(e) => {
            // Never overwrite a file we could not read: save elsewhere.
            warn!("could not load saved sessions: {e}");
            let fallback = path.with_extension("recovered.toml");
            (
                ProfileStore::empty(fallback.clone()),
                Some(format!(
                    "Could not read {}: {e}. New sessions are saved to {}.",
                    path.display(),
                    fallback.display()
                )),
            )
        }
    }
}

/// Host and port of a session tab, read from its tooltip
/// (`[protocol] user@host:port`).
fn session_target(page: &adw::TabPage) -> Option<(String, u16)> {
    let name = page.child().widget_name();
    if name == crate::nettools_tab::NETTOOLS_PAGE_NAME {
        return None;
    }
    // Tooltips are markup-escaped.
    let text = page
        .tooltip()?
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    let last = text.split_whitespace().last()?;
    let (_, host_port) = last.rsplit_once('@')?;
    let (host, port) = host_port.rsplit_once(':')?;
    Some((host.to_string(), port.parse().ok()?))
}

fn new_tab_menu(tab_view: &adw::TabView) -> gtk::MenuButton {
    let popover = gtk::Popover::new();
    let list = gtk::Box::new(gtk::Orientation::Vertical, 4);

    let new_conn = gtk::Button::with_mnemonic("_New connection…");
    new_conn.set_action_name(Some("win.new-connection"));
    let pop = popover.clone();
    new_conn.connect_clicked(move |_| pop.popdown());

    let local = gtk::Button::with_mnemonic("_Local terminal");
    let tv = tab_view.clone();
    let pop = popover.clone();
    local.connect_clicked(move |_| {
        terminal::open_local(&tv);
        pop.popdown();
    });

    let scratch = gtk::Button::with_mnemonic("_Scratch editor");
    let tv = tab_view.clone();
    let pop = popover.clone();
    scratch.connect_clicked(move |_| {
        editor::open(&tv, "untitled.txt", None, "", None);
        pop.popdown();
    });

    let tools = gtk::Button::with_mnemonic("Net_work tools");
    tools.set_action_name(Some("win.open-nettools"));
    tools.set_tooltip_text(Some(
        "Ping, port scan, DNS lookup and network info (Ctrl+Shift+K)",
    ));
    let pop = popover.clone();
    tools.connect_clicked(move |_| pop.popdown());

    for b in [&new_conn, &local, &scratch, &tools] {
        b.add_css_class("flat");
        if let Some(label) = b.child().and_downcast::<gtk::Label>() {
            label.set_xalign(0.0);
        }
        list.append(b);
    }
    popover.set_child(Some(&list));

    gtk::MenuButton::builder()
        .icon_name("tab-new-symbolic")
        .tooltip_text("New tab")
        .popover(&popover)
        .build()
}

/// Split, close-pane and multi-exec actions, for the header menu and
/// keyboard shortcuts. The split actions act on the selected tab.
fn add_pane_actions(
    window: &adw::ApplicationWindow,
    tab_view: &adw::TabView,
    app: &adw::Application,
    button: &gtk::MenuButton,
) {
    let is_split = |tv: &adw::TabView| tv.selected_page().and_then(|p| panes::for_page(&p));
    // By name: the tab registers itself only after its page exists.
    let shows_split = |tv: &adw::TabView| {
        tv.selected_page()
            .is_some_and(|p| p.child().widget_name() == panes::SPLIT_PAGE_NAME)
    };
    let mut split_actions = Vec::new();
    for (name, accel, f) in [
        (
            "split-right",
            "<Control><Shift>d",
            (|t| t.split(gtk::Orientation::Horizontal)) as fn(&Rc<panes::SplitTab>),
        ),
        ("split-down", "<Control><Shift>o", |t| {
            t.split(gtk::Orientation::Vertical)
        }),
        ("close-pane", "<Control><Shift>w", |t| t.close_focused()),
    ] {
        let action = gio::SimpleAction::new(name, None);
        let tv = tab_view.clone();
        action.connect_activate(move |_, _| {
            if let Some(t) = is_split(&tv) {
                f(&t);
            }
        });
        action.set_enabled(shows_split(tab_view));
        window.add_action(&action);
        app.set_accels_for_action(&format!("win.{name}"), &[accel]);
        split_actions.push(action);
    }
    tab_view.connect_selected_page_notify(move |tv| {
        let on = shows_split(tv);
        for a in &split_actions {
            a.set_enabled(on);
        }
    });

    // Multi-exec: on/off, and whether it reaches every tab or only the
    // panes of the tab being typed in.
    let multi = gio::SimpleAction::new_stateful("multi-exec", None, &false.to_variant());
    let all = gio::SimpleAction::new_stateful("multi-exec-all", None, &false.to_variant());
    let apply = {
        let (multi, all, button) = (multi.clone(), all.clone(), button.clone());
        move || {
            let on = multi.state().and_then(|v| v.get::<bool>()).unwrap_or(false);
            let every = all.state().and_then(|v| v.get::<bool>()).unwrap_or(false);
            // Hard to miss while keys go to more than one terminal.
            if on {
                button.add_css_class("destructive-action");
            } else {
                button.remove_css_class("destructive-action");
            }
            panes::set_scope(match (on, every) {
                (false, _) => panes::Scope::Off,
                (true, false) => panes::Scope::Tab,
                (true, true) => panes::Scope::All,
            });
        }
    };
    let f = apply.clone();
    multi.connect_state_notify(move |_| f());
    all.connect_state_notify(move |_| apply());
    window.add_action(&multi);
    window.add_action(&all);
    app.set_accels_for_action("win.multi-exec", &["<Control><Shift>i"]);
}

fn panes_menu() -> gtk::MenuButton {
    let menu = gio::Menu::new();
    let split = gio::Menu::new();
    split.append(Some("Split _right"), Some("win.split-right"));
    split.append(Some("Split _down"), Some("win.split-down"));
    split.append(Some("_Close pane"), Some("win.close-pane"));
    menu.append_section(None, &split);
    let multi = gio::Menu::new();
    multi.append(
        Some("_Multi-exec: type into all panes"),
        Some("win.multi-exec"),
    );
    multi.append(
        Some("Multi-exec reaches _every tab"),
        Some("win.multi-exec-all"),
    );
    menu.append_section(None, &multi);

    gtk::MenuButton::builder()
        .icon_name("view-grid-symbolic")
        .tooltip_text("Split panes and multi-exec (Alt+arrow keys move between panes)")
        .menu_model(&menu)
        .build()
}
