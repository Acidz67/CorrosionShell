//! Remote file browser, over any [`RemoteFs`] (SFTP or FTP).
//!
//! In an SSH tab it sits beside the terminal and uses an SFTP channel on
//! the tab's own SSH connection, so it needs no second login. There it can
//! follow the terminal's working directory (the tab tells it via
//! [`FilePanel::terminal_dir`]) and "cd here" in the terminal.
//!
//! In SFTP and FTP tabs it fills the whole tab ([`FilePanel::standalone`])
//! and shows modification times and permissions too.
//!
//! Both support opening files in the editor, upload (button or drag and
//! drop), download, rename, delete and new folder. Rows can be dragged onto
//! the local side of a transfer tab ([`RemoteDrag`]) to download them.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use adw::prelude::*;
use corrosion_core::{DirEntry, EntryKind, Error, RemoteFs};
use gtk::{gdk, gio, glib};

use crate::editor;

/// Largest file opened in the editor; bigger ones should be downloaded.
const MAX_EDIT_SIZE: u64 = 8 * 1024 * 1024;

/// One row of the listing.
#[derive(Clone)]
struct Item {
    entry: DirEntry,
    path: String,
}

/// Progress reports from a transfer running on the tokio runtime.
enum Progress {
    File { name: String, size: u64 },
    Bytes(u64),
}

/// Sends [`Progress`] from tokio to the GTK main loop.
#[derive(Clone)]
struct Reporter(async_channel::Sender<Progress>);

impl Reporter {
    fn file(&self, name: &str, size: u64) {
        let _ = self.0.try_send(Progress::File {
            name: name.to_owned(),
            size,
        });
    }
    fn bytes(&self, n: u64) {
        let _ = self.0.try_send(Progress::Bytes(n));
    }
}

/// `cd`s the tab's terminal into a folder.
type CdTerminal = Box<dyn Fn(&str)>;

pub struct FilePanel {
    root: adw::ToastOverlay,
    actions: gio::SimpleActionGroup,
    path_entry: gtk::Entry,
    store: gio::ListStore,
    selection: gtk::MultiSelection,
    stack: gtk::Stack,
    placeholder: adw::StatusPage,
    follow: gtk::ToggleButton,
    transfer: gtk::Revealer,
    transfer_label: gtk::Label,
    transfer_bar: gtk::ProgressBar,
    transfer_task: RefCell<Option<tokio::task::AbortHandle>>,
    fs: RefCell<Option<Arc<dyn RemoteFs>>>,
    /// Separate session for long transfers (FTP can only do one thing at a
    /// time per connection). Falls back to `fs`.
    transfer_fs: RefCell<Option<Arc<dyn RemoteFs>>>,
    cwd: RefCell<Option<String>>,
    home: RefCell<Option<String>>,
    show_hidden: Cell<bool>,
    /// Bumped on each navigation so a slow listing cannot replace a newer one.
    load_gen: Cell<u64>,
    tab_view: glib::WeakRef<adw::TabView>,
    /// `cd`s the tab's terminal into a folder; `None` without a terminal.
    cd_terminal: Option<CdTerminal>,
    /// Full-tab browser: show dates and permissions in the rows.
    detailed: bool,
    /// Set by tabs that can log in again ("Reconnect" in the menu).
    reconnect: RefCell<Option<Box<dyn Fn()>>>,
    /// Set by tabs that can open a side-by-side transfer tab.
    open_transfer: RefCell<Option<Box<dyn Fn()>>>,
    transfer_button: gtk::Button,
    /// Called after every upload or download, whatever its outcome.
    transfer_finished: RefCell<Vec<Box<dyn Fn()>>>,
}

/// Remote rows being dragged, offered to drop targets inside the app as a
/// [`glib::BoxedAnyObject`]. Dropping them on a local folder downloads them.
pub struct RemoteDrag {
    panel: Weak<FilePanel>,
    items: Vec<Item>,
}

impl RemoteDrag {
    /// Download the dragged items into the local folder `dir`.
    pub fn download_into(&self, dir: PathBuf) -> bool {
        match self.panel.upgrade() {
            Some(p) if p.fs.borrow().is_some() && !self.items.is_empty() => {
                p.download(self.items.clone(), None, Some(dir));
                true
            }
            _ => false,
        }
    }
}

impl FilePanel {
    /// Panel beside a terminal. `cd_terminal` is called with a directory to
    /// `cd` the terminal into.
    pub fn new(tab_view: &adw::TabView, cd_terminal: impl Fn(&str) + 'static) -> Rc<Self> {
        Self::build(tab_view, Some(Box::new(cd_terminal)))
    }

    /// Browser filling a whole SFTP or FTP tab, with no terminal.
    pub fn standalone(tab_view: &adw::TabView) -> Rc<Self> {
        Self::build(tab_view, None)
    }

    fn build(tab_view: &adw::TabView, cd_terminal: Option<CdTerminal>) -> Rc<Self> {
        let has_terminal = cd_terminal.is_some();
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let selection = gtk::MultiSelection::new(Some(store.clone()));
        let list = gtk::ListView::builder()
            .model(&selection)
            .css_classes(["navigation-sidebar"])
            .build();

        let path_entry = gtk::Entry::builder()
            .hexpand(true)
            .placeholder_text("Remote path")
            .build();

        let follow = gtk::ToggleButton::builder()
            .icon_name("find-location-symbolic")
            .tooltip_text("Follow the terminal’s folder")
            .active(has_terminal)
            .visible(has_terminal)
            .build();

        let placeholder = adw::StatusPage::builder()
            .icon_name("folder-remote-symbolic")
            .title("Not connected")
            .build();
        if has_terminal {
            placeholder.add_css_class("compact");
        }

        let stack = gtk::Stack::new();
        stack.add_named(
            &gtk::ScrolledWindow::builder()
                .child(&list)
                .vexpand(true)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .build(),
            Some("list"),
        );
        stack.add_named(&placeholder, Some("placeholder"));
        stack.set_visible_child_name("placeholder");

        let transfer_label = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .hexpand(true)
            .css_classes(["caption"])
            .build();
        let transfer_bar = gtk::ProgressBar::new();
        let cancel = gtk::Button::builder()
            .icon_name("process-stop-symbolic")
            .tooltip_text("Cancel transfer")
            .css_classes(["flat", "circular"])
            .valign(gtk::Align::Center)
            .build();
        let transfer_text = gtk::Box::new(gtk::Orientation::Vertical, 4);
        transfer_text.append(&transfer_label);
        transfer_text.append(&transfer_bar);
        let transfer_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        transfer_box.set_margin_start(8);
        transfer_box.set_margin_end(4);
        transfer_box.set_margin_top(6);
        transfer_box.set_margin_bottom(6);
        transfer_box.append(&transfer_text);
        transfer_box.append(&cancel);
        let transfer = gtk::Revealer::builder()
            .child(&transfer_box)
            .transition_type(gtk::RevealerTransitionType::SlideUp)
            .build();

        let transfer_button = gtk::Button::builder()
            .icon_name("view-dual-symbolic")
            .tooltip_text("Open a side-by-side transfer tab (local ⇄ remote)")
            .action_name("panel.open-transfer")
            .css_classes(["flat"])
            .visible(false)
            .build();

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&toolbar(&follow, &transfer_button, has_terminal));
        let path_row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        path_row.set_margin_start(6);
        path_row.set_margin_end(6);
        path_row.set_margin_bottom(6);
        path_row.append(&path_entry);
        content.append(&path_row);
        content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        content.append(&stack);
        content.append(&transfer);
        if has_terminal {
            content.set_width_request(180);
        }

        let root = adw::ToastOverlay::new();
        root.set_child(Some(&content));

        let panel = Rc::new(FilePanel {
            root,
            actions: gio::SimpleActionGroup::new(),
            path_entry: path_entry.clone(),
            store,
            selection,
            stack,
            placeholder,
            follow,
            transfer,
            transfer_label,
            transfer_bar,
            transfer_task: RefCell::default(),
            fs: RefCell::default(),
            transfer_fs: RefCell::default(),
            cwd: RefCell::default(),
            home: RefCell::default(),
            show_hidden: Cell::new(false),
            load_gen: Cell::new(0),
            tab_view: tab_view.downgrade(),
            cd_terminal,
            detailed: !has_terminal,
            reconnect: RefCell::default(),
            open_transfer: RefCell::default(),
            transfer_button,
            transfer_finished: RefCell::default(),
        });

        list.set_factory(Some(&row_factory(Rc::downgrade(&panel), panel.detailed)));
        panel.install_actions();

        let weak = Rc::downgrade(&panel);
        list.connect_activate(move |_, pos| {
            if let Some(p) = weak.upgrade()
                && let Some(item) = p.item(pos)
            {
                p.activate(item);
            }
        });

        let weak = Rc::downgrade(&panel);
        path_entry.connect_activate(move |e| {
            if let Some(p) = weak.upgrade() {
                let path = e.text().trim().to_owned();
                if !path.is_empty() {
                    p.navigate(path);
                }
            }
        });

        let weak = Rc::downgrade(&panel);
        cancel.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade()
                && let Some(task) = p.transfer_task.take()
            {
                task.abort();
            }
        });

        // Keyboard shortcuts anywhere in the panel (the entry keeps its own keys).
        let keys = gtk::ShortcutController::new();
        for (trigger, action) in [
            ("Delete", "panel.delete"),
            ("F2", "panel.rename"),
            ("BackSpace", "panel.up"),
            ("<Alt>Up", "panel.up"),
            ("F5", "panel.refresh"),
            ("<Control>h", "panel.show-hidden"),
        ] {
            keys.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(trigger),
                Some(gtk::NamedAction::new(action)),
            ));
        }
        panel.root.add_controller(keys);

        // Drop files from the desktop to upload them here.
        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let weak = Rc::downgrade(&panel);
        drop.connect_drop(move |_, value, _, _| {
            let Some(p) = weak.upgrade() else {
                return false;
            };
            let Ok(files) = value.get::<gdk::FileList>() else {
                return false;
            };
            let paths: Vec<PathBuf> = files.files().iter().filter_map(|f| f.path()).collect();
            if paths.is_empty() || p.fs.borrow().is_none() {
                return false;
            }
            p.upload(paths);
            true
        });
        panel.root.add_controller(drop);

        panel
    }

    pub fn widget(&self) -> &adw::ToastOverlay {
        &self.root
    }

    /// Attach the session, or detach it when the connection drops.
    pub fn set_fs(self: &Rc<Self>, fs: Option<Arc<dyn RemoteFs>>) {
        self.set_fs_pair(fs, None);
    }

    /// Attach a session plus a second one used for uploads and downloads.
    pub fn set_fs_pair(
        self: &Rc<Self>,
        fs: Option<Arc<dyn RemoteFs>>,
        transfer_fs: Option<Arc<dyn RemoteFs>>,
    ) {
        self.transfer_fs.replace(transfer_fs);
        self.load_gen.set(self.load_gen.get() + 1);
        if let Some(task) = self.transfer_task.take() {
            task.abort();
        }
        self.transfer.set_reveal_child(false);
        let connected = fs.is_some();
        self.fs.replace(fs.clone());
        self.set_sensitive(connected);
        let Some(fs) = fs else {
            self.show_placeholder("Not connected", None);
            return;
        };
        let resume = self.cwd.borrow().clone();
        self.run(
            async move {
                let home = fs.home_dir().await;
                // After a reconnect, go back to where we were.
                let start = match &resume {
                    Some(dir) if fs.list_dir(dir).await.is_ok() => Some(dir.clone()),
                    _ => None,
                };
                (home, start)
            },
            |p, (home, start)| match home {
                Ok(home) => {
                    p.home.replace(Some(home.clone()));
                    p.navigate(start.unwrap_or(home));
                }
                Err(e) => p.show_placeholder("Could not open the file browser", Some(&e)),
            },
        );
    }

    /// Folder to open on first connect instead of the home folder.
    pub fn set_start_dir(&self, dir: &str) {
        if self.cwd.borrow().is_none() {
            self.cwd.replace(Some(dir.to_owned()));
        }
    }

    /// Show a message (e.g. "Connecting…") in place of the listing.
    pub fn show_message(&self, title: &str, description: Option<&str>) {
        self.placeholder.set_title(title);
        self.placeholder
            .set_description(description.map(glib::markup_escape_text).as_deref());
        self.stack.set_visible_child_name("placeholder");
        self.store.remove_all();
    }

    /// The listing, for focusing after connect.
    pub fn grab_focus(&self) {
        self.stack.child_focus(gtk::DirectionType::TabForward);
    }

    /// The connection is up but the server refused SFTP.
    pub fn set_unavailable(&self, error: &Error) {
        self.fs.replace(None);
        self.set_sensitive(false);
        self.show_placeholder("File browser unavailable", Some(error));
    }

    pub fn follows_terminal(&self) -> bool {
        self.cd_terminal.is_some() && self.follow.is_active()
    }

    /// The terminal moved to `dir`; follow it if the user wants that.
    pub fn terminal_dir(self: &Rc<Self>, dir: &str) {
        if self.follows_terminal()
            && self.fs.borrow().is_some()
            && self.cwd.borrow().as_deref() != Some(dir)
        {
            self.navigate(dir.to_owned());
        }
    }

    /// Offer "Reconnect" in the menu, calling `f`.
    pub fn connect_reconnect(&self, f: impl Fn() + 'static) {
        self.reconnect.replace(Some(Box::new(f)));
        if let Some(a) = self.action("reconnect") {
            a.set_enabled(true);
        }
    }

    /// Show the "transfer tab" button, calling `f` when it is pressed.
    pub fn connect_open_transfer(&self, f: impl Fn() + 'static) {
        self.open_transfer.replace(Some(Box::new(f)));
        self.transfer_button.set_visible(true);
        if let Some(a) = self.action("open-transfer") {
            a.set_enabled(self.fs.borrow().is_some());
        }
    }

    /// Call `f` after every upload or download ends.
    pub fn connect_transfer_finished(&self, f: impl Fn() + 'static) {
        self.transfer_finished.borrow_mut().push(Box::new(f));
    }

    /// The folder being shown, if connected.
    pub fn current_dir(&self) -> Option<String> {
        if self.fs.borrow().is_some() {
            self.cwd()
        } else {
            None
        }
    }

    /// Download the selected items into the local folder `dir`. Returns
    /// false when nothing is selected or the panel is not connected.
    pub fn download_selected_into(self: &Rc<Self>, dir: PathBuf) -> bool {
        let items = self.selected();
        if items.is_empty() || self.fs.borrow().is_none() {
            return false;
        }
        self.download(items, None, Some(dir));
        true
    }

    /// Called when the follow toggle is switched on.
    pub fn connect_follow_enabled(&self, f: impl Fn() + 'static) {
        self.follow.connect_toggled(move |b| {
            if b.is_active() {
                f();
            }
        });
    }

    fn set_sensitive(&self, connected: bool) {
        for name in [
            "up",
            "home",
            "refresh",
            "upload",
            "new-folder",
            "cd-terminal",
            "open",
            "download",
            "rename",
            "delete",
            "copy-path",
            "open-transfer",
        ] {
            if let Some(a) = self.action(name) {
                let available = match name {
                    "cd-terminal" => self.cd_terminal.is_some(),
                    "open-transfer" => self.open_transfer.borrow().is_some(),
                    _ => true,
                };
                a.set_enabled(connected && available);
            }
        }
        self.path_entry.set_sensitive(connected);
    }

    fn show_placeholder(&self, title: &str, error: Option<&Error>) {
        self.placeholder.set_title(title);
        self.placeholder.set_description(
            error
                .map(|e| glib::markup_escape_text(&e.to_string()))
                .as_deref(),
        );
        self.stack.set_visible_child_name("placeholder");
        self.store.remove_all();
    }

    fn toast(&self, text: &str) {
        self.root.add_toast(adw::Toast::new(text));
    }

    fn error(&self, what: &str, e: &Error) {
        self.root.add_toast(
            adw::Toast::builder()
                .title(format!("{what}: {e}"))
                .timeout(6)
                .build(),
        );
    }

    /// Run `fut` on the tokio runtime and hand its result to `done` on the
    /// GTK main loop, if the panel still exists.
    fn run<T, F>(self: &Rc<Self>, fut: F, done: impl FnOnce(Rc<Self>, T) + 'static)
    where
        T: Send + 'static,
        F: Future<Output = T> + Send + 'static,
    {
        let task = crate::runtime().spawn(fut);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            if let Ok(v) = task.await
                && let Some(p) = weak.upgrade()
            {
                done(p, v);
            }
        });
    }

    fn fs(&self) -> Option<Arc<dyn RemoteFs>> {
        self.fs.borrow().clone()
    }

    fn transfer_fs(&self) -> Option<Arc<dyn RemoteFs>> {
        self.transfer_fs.borrow().clone().or_else(|| self.fs())
    }

    fn cwd(&self) -> Option<String> {
        self.cwd.borrow().clone()
    }

    pub fn navigate(self: &Rc<Self>, path: String) {
        let Some(fs) = self.fs() else { return };
        let generation = self.load_gen.get() + 1;
        self.load_gen.set(generation);
        let p = path.clone();
        self.run(
            async move { fs.list_dir(&p).await },
            move |panel, result| {
                if panel.load_gen.get() != generation {
                    return;
                }
                match result {
                    Ok(entries) => panel.show_listing(path, entries),
                    Err(e) => {
                        panel.error(&format!("Cannot open {path}"), &e);
                        // Put the entry back to where we really are.
                        let cwd = panel.cwd();
                        panel.path_entry.set_text(cwd.as_deref().unwrap_or(""));
                    }
                }
            },
        );
    }

    fn refresh(self: &Rc<Self>) {
        if let Some(cwd) = self.cwd() {
            self.navigate(cwd);
        }
    }

    fn show_listing(&self, dir: String, mut entries: Vec<DirEntry>) {
        let same_dir = self.cwd.borrow().as_deref() == Some(dir.as_str());
        entries.retain(|e| e.name != "." && e.name != "..");
        if !self.show_hidden.get() {
            entries.retain(|e| !e.name.starts_with('.'));
        }
        entries.sort_by(|a, b| {
            (a.kind != EntryKind::Dir)
                .cmp(&(b.kind != EntryKind::Dir))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        let items: Vec<glib::BoxedAnyObject> = entries
            .into_iter()
            .map(|entry| {
                let path = join(&dir, &entry.name);
                glib::BoxedAnyObject::new(Item { entry, path })
            })
            .collect();
        self.store.splice(0, self.store.n_items(), &items);
        if !same_dir {
            self.selection.unselect_all();
        }
        let empty = items.is_empty();
        self.path_entry.set_text(&dir);
        self.cwd.replace(Some(dir));
        if empty {
            self.placeholder.set_title("Empty folder");
            self.placeholder.set_description(
                (!self.show_hidden.get()).then_some("Hidden files are not shown (Ctrl+H)"),
            );
            self.stack.set_visible_child_name("placeholder");
        } else {
            self.stack.set_visible_child_name("list");
        }
    }

    fn item(&self, pos: u32) -> Option<Item> {
        self.store
            .item(pos)
            .and_downcast::<glib::BoxedAnyObject>()
            .map(|o| o.borrow::<Item>().clone())
    }

    fn selected(&self) -> Vec<Item> {
        let set = self.selection.selection();
        (0..set.size())
            .filter_map(|i| self.item(set.nth(i as u32)))
            .collect()
    }

    /// Double click / Enter: open folders, edit files.
    fn activate(self: &Rc<Self>, item: Item) {
        match item.entry.kind {
            EntryKind::Dir => self.navigate(item.path),
            EntryKind::Symlink => {
                let Some(fs) = self.fs() else { return };
                let path = item.path.clone();
                self.run(async move { fs.is_dir(&path).await }, move |p, r| match r {
                    Ok(true) => p.navigate(item.path),
                    Ok(false) => p.edit(item),
                    Err(e) => p.error("Broken link", &e),
                });
            }
            _ => self.edit(item),
        }
    }

    fn edit(self: &Rc<Self>, item: Item) {
        let Some(fs) = self.fs() else { return };
        let path = item.path.clone();
        self.run(
            async move {
                let size = fs.size(&path).await?;
                if size > MAX_EDIT_SIZE {
                    return Ok(None);
                }
                fs.read_file(&path).await.map(Some)
            },
            move |p, r: Result<Option<Vec<u8>>, Error>| match r {
                Ok(None) => p.toast(&format!(
                    "{} is over {} MiB: download it instead",
                    item.entry.name,
                    MAX_EDIT_SIZE >> 20
                )),
                Ok(Some(bytes)) => match String::from_utf8(bytes) {
                    Ok(text) => p.open_editor(&item, &text),
                    Err(_) => p.toast(&format!(
                        "{} is not a text file: download it instead",
                        item.entry.name
                    )),
                },
                Err(e) => p.error(&format!("Cannot open {}", item.entry.name), &e),
            },
        );
    }

    fn open_editor(self: &Rc<Self>, item: &Item, text: &str) {
        let Some(tab_view) = self.tab_view.upgrade() else {
            return;
        };
        let weak = Rc::downgrade(self);
        let path = item.path.clone();
        let save: editor::SaveFn = Rc::new(move |contents, report| {
            // Use the panel's current session, so saving still works after
            // a reconnect.
            let Some(fs) = weak.upgrade().and_then(|p| p.fs()) else {
                report(Err("not connected".into()));
                return;
            };
            let path = path.clone();
            let task = crate::runtime()
                .spawn(async move { fs.write_file(&path, contents.as_bytes()).await });
            let weak = weak.clone();
            glib::spawn_future_local(async move {
                let r = match task.await {
                    Ok(r) => r.map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                };
                if r.is_ok()
                    && let Some(p) = weak.upgrade()
                {
                    p.refresh();
                }
                report(r);
            });
        });
        let host_path = format!("{} (remote)", item.path);
        editor::open(
            &tab_view,
            &item.entry.name,
            Some(&host_path),
            text,
            Some(save),
        );
    }

    fn window(&self) -> Option<gtk::Window> {
        self.root.root().and_downcast::<gtk::Window>()
    }

    fn action(&self, name: &str) -> Option<gio::SimpleAction> {
        self.actions
            .lookup_action(name)
            .and_downcast::<gio::SimpleAction>()
    }

    fn install_actions(self: &Rc<Self>) {
        let group = &self.actions;
        let add = |name: &str, f: fn(&Rc<FilePanel>)| {
            let action = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let Some(p) = weak.upgrade() {
                    f(&p);
                }
            });
            group.add_action(&action);
        };
        add("up", |p| {
            if let Some(cwd) = p.cwd() {
                p.navigate(parent(&cwd));
            }
        });
        add("home", |p| {
            if let Some(home) = p.home.borrow().clone() {
                p.navigate(home);
            }
        });
        add("refresh", |p| p.refresh());
        add("open", |p| {
            let sel = p.selected();
            // Several items: open the files, ignore folders.
            if sel.len() == 1 {
                p.activate(sel[0].clone());
            } else {
                for item in sel {
                    if item.entry.kind != EntryKind::Dir {
                        p.edit(item);
                    }
                }
            }
        });
        add("download", |p| p.ask_download());
        add("upload", |p| p.ask_upload());
        add("rename", |p| p.ask_rename());
        add("delete", |p| p.ask_delete());
        add("new-folder", |p| p.ask_new_folder());
        add("copy-path", |p| {
            let paths: Vec<String> = p.selected().into_iter().map(|i| i.path).collect();
            let text = if paths.is_empty() {
                p.cwd().unwrap_or_default()
            } else {
                paths.join(" ")
            };
            p.root.clipboard().set_text(&text);
            p.toast("Path copied");
        });
        add("open-transfer", |p| {
            if let Some(f) = p.open_transfer.borrow().as_ref() {
                f();
            }
        });
        add("reconnect", |p| {
            if let Some(f) = p.reconnect.borrow().as_ref() {
                f();
            }
        });
        add("cd-terminal", |p| {
            let sel = p.selected();
            let dir = match sel.as_slice() {
                [item] if item.entry.kind == EntryKind::Dir => Some(item.path.clone()),
                _ => p.cwd(),
            };
            if let (Some(dir), Some(cd)) = (dir, p.cd_terminal.as_ref()) {
                cd(&dir);
            }
        });

        let hidden = gio::SimpleAction::new_stateful("show-hidden", None, &false.to_variant());
        let weak = Rc::downgrade(self);
        hidden.connect_activate(move |a, _| {
            let Some(p) = weak.upgrade() else { return };
            let on = !p.show_hidden.get();
            p.show_hidden.set(on);
            a.set_state(&on.to_variant());
            p.refresh();
        });
        group.add_action(&hidden);

        self.root.insert_action_group("panel", Some(group));
        self.set_sensitive(false);
        if let Some(a) = self.action("reconnect") {
            a.set_enabled(false);
        }
    }

    fn ask_rename(self: &Rc<Self>) {
        let sel = self.selected();
        let [item] = sel.as_slice() else {
            self.toast("Select one item to rename");
            return;
        };
        let item = item.clone();
        let name = item.entry.name.clone();
        // Pre-select the name without its extension, as file managers do.
        let stem_len = match name.rfind('.') {
            Some(i) if i > 0 && item.entry.kind != EntryKind::Dir => name[..i].chars().count(),
            _ => name.chars().count(),
        };
        let weak = Rc::downgrade(self);
        self.prompt(
            &format!("Rename “{name}”"),
            "_Rename",
            &name,
            Some(stem_len as i32),
            move |new_name| {
                let Some(p) = weak.upgrade() else { return };
                if new_name == item.entry.name {
                    return;
                }
                let Some(fs) = p.fs() else { return };
                let to = if new_name.starts_with('/') {
                    new_name
                } else {
                    join(&parent(&item.path), &new_name)
                };
                let from = item.path.clone();
                p.run(async move { fs.rename(&from, &to).await }, move |p, r| {
                    if let Err(e) = r {
                        p.error(&format!("Cannot rename {}", item.entry.name), &e);
                    }
                    p.refresh();
                });
            },
        );
    }

    fn ask_new_folder(self: &Rc<Self>) {
        let Some(cwd) = self.cwd() else { return };
        let weak = Rc::downgrade(self);
        self.prompt("New folder", "_Create", "", None, move |name| {
            let Some(p) = weak.upgrade() else { return };
            let Some(fs) = p.fs() else { return };
            let path = join(&cwd, &name);
            p.run(async move { fs.create_dir(&path).await }, move |p, r| {
                if let Err(e) = r {
                    p.error(&format!("Cannot create {name}"), &e);
                }
                p.refresh();
            });
        });
    }

    fn ask_delete(self: &Rc<Self>) {
        let items = self.selected();
        if items.is_empty() {
            return;
        }
        let heading = match items.as_slice() {
            [one] => format!("Delete “{}”?", one.entry.name),
            many => format!("Delete {} items?", many.len()),
        };
        let has_dir = items.iter().any(|i| i.entry.kind == EntryKind::Dir);
        let body = if has_dir {
            "Folders are deleted with everything in them. This cannot be undone."
        } else {
            "This cannot be undone."
        };
        let dialog = adw::AlertDialog::builder()
            .heading(heading)
            .body(body)
            .build();
        dialog.add_responses(&[("cancel", "_Cancel"), ("delete", "_Delete")]);
        dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        dialog.set_close_response("cancel");
        dialog.set_default_response(Some("cancel"));
        let weak = Rc::downgrade(self);
        dialog.choose(Some(&self.root), gio::Cancellable::NONE, move |response| {
            if response != "delete" {
                return;
            }
            let Some(p) = weak.upgrade() else { return };
            let Some(fs) = p.fs() else { return };
            p.run(
                async move {
                    for item in &items {
                        if let Err(e) = remove_tree(&*fs, &item.path, item.entry.kind).await {
                            return Err((item.entry.name.clone(), e));
                        }
                    }
                    Ok(())
                },
                |p, r| {
                    if let Err((name, e)) = r {
                        p.error(&format!("Cannot delete {name}"), &e);
                    }
                    p.refresh();
                },
            );
        });
    }

    fn ask_upload(self: &Rc<Self>) {
        let dialog = gtk::FileDialog::builder()
            .title("Upload files")
            .accept_label("_Upload")
            .modal(true)
            .build();
        let weak = Rc::downgrade(self);
        dialog.open_multiple(self.window().as_ref(), gio::Cancellable::NONE, move |r| {
            let (Some(p), Ok(files)) = (weak.upgrade(), r) else {
                return;
            };
            let paths: Vec<PathBuf> = (0..files.n_items())
                .filter_map(|i| files.item(i).and_downcast::<gio::File>())
                .filter_map(|f| f.path())
                .collect();
            p.upload(paths);
        });
    }

    /// Upload local files and folders into the current folder.
    pub fn upload(self: &Rc<Self>, paths: Vec<PathBuf>) {
        let Some(dir) = self.cwd() else { return };
        let label = match paths.as_slice() {
            [one] => format!("Uploading {}", file_name(one)),
            many => format!("Uploading {} items", many.len()),
        };
        self.transfer_job(label, move |fs, rep| async move {
            let mut count = 0;
            for path in paths {
                let remote = join(&dir, &file_name(&path));
                count += upload_tree(&*fs, &path, &remote, &rep).await?;
            }
            Ok(count)
        });
    }

    fn ask_download(self: &Rc<Self>) {
        let items = self.selected();
        let window = self.window();
        let weak = Rc::downgrade(self);
        match items.as_slice() {
            [] => {}
            [one] if one.entry.kind == EntryKind::File => {
                let item = one.clone();
                let dialog = gtk::FileDialog::builder()
                    .title("Download")
                    .accept_label("_Download")
                    .initial_name(&item.entry.name)
                    .modal(true)
                    .build();
                dialog.save(window.as_ref(), gio::Cancellable::NONE, move |r| {
                    let (Some(p), Ok(file)) = (weak.upgrade(), r) else {
                        return;
                    };
                    let Some(local) = file.path() else { return };
                    p.download(vec![item], Some(local), None);
                });
            }
            _ => {
                let dialog = gtk::FileDialog::builder()
                    .title("Download to folder")
                    .accept_label("_Download")
                    .modal(true)
                    .build();
                dialog.select_folder(window.as_ref(), gio::Cancellable::NONE, move |r| {
                    let (Some(p), Ok(folder)) = (weak.upgrade(), r) else {
                        return;
                    };
                    let Some(dir) = folder.path() else { return };
                    p.download(items, None, Some(dir));
                });
            }
        }
    }

    /// Download `items` either to `target` (one file) or into `into`.
    fn download(self: &Rc<Self>, items: Vec<Item>, target: Option<PathBuf>, into: Option<PathBuf>) {
        let label = match items.as_slice() {
            [one] => format!("Downloading {}", one.entry.name),
            many => format!("Downloading {} items", many.len()),
        };
        self.transfer_job(label, move |fs, rep| async move {
            let mut count = 0;
            for item in items {
                let local = match (&target, &into) {
                    (Some(t), _) => t.clone(),
                    (None, Some(dir)) => dir.join(safe_local_name(&item.entry.name)),
                    (None, None) => continue,
                };
                count += download_tree(&*fs, &item.path, item.entry.kind, &local, &rep).await?;
            }
            Ok(count)
        });
    }

    /// Run a transfer with the progress strip shown; one at a time.
    fn transfer_job<F, Fut>(self: &Rc<Self>, label: String, job: F)
    where
        F: FnOnce(Arc<dyn RemoteFs>, Reporter) -> Fut,
        Fut: Future<Output = Result<usize, Error>> + Send + 'static,
    {
        let Some(fs) = self.transfer_fs() else { return };
        if self.transfer_task.borrow().is_some() {
            self.toast("Wait for the current transfer to finish");
            return;
        }
        let (tx, rx) = async_channel::bounded(64);
        let task = crate::runtime().spawn(job(fs, Reporter(tx)));
        self.transfer_task.replace(Some(task.abort_handle()));
        self.transfer_label.set_text(&label);
        self.transfer_bar.set_fraction(0.0);
        self.transfer.set_reveal_child(true);

        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let mut size = 0u64;
            let mut name = String::new();
            while let Ok(msg) = rx.recv().await {
                let Some(p) = weak.upgrade() else { return };
                match msg {
                    Progress::File { name: n, size: s } => {
                        name = n;
                        size = s;
                        p.transfer_bar.set_fraction(0.0);
                    }
                    Progress::Bytes(done) => {
                        if size > 0 {
                            p.transfer_bar.set_fraction(done as f64 / size as f64);
                        }
                        p.transfer_label.set_text(&format!(
                            "{name} · {} of {}",
                            human_size(done),
                            human_size(size)
                        ));
                    }
                }
            }
        });

        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = task.await;
            let Some(p) = weak.upgrade() else { return };
            p.transfer_task.replace(None);
            p.transfer.set_reveal_child(false);
            for f in p.transfer_finished.borrow().iter() {
                f();
            }
            match result {
                Ok(Ok(n)) => p.toast(&format!(
                    "{} {n} file{}",
                    if label.starts_with("Up") {
                        "Uploaded"
                    } else {
                        "Downloaded"
                    },
                    if n == 1 { "" } else { "s" }
                )),
                Ok(Err(e)) => p.error("Transfer failed", &e),
                Err(e) if e.is_cancelled() => p.toast("Transfer cancelled"),
                Err(e) => p.toast(&format!("Transfer failed: {e}")),
            }
            p.refresh();
        });
    }

    /// Ask for a single line of text.
    fn prompt(
        &self,
        heading: &str,
        accept: &str,
        initial: &str,
        select_to: Option<i32>,
        done: impl FnOnce(String) + 'static,
    ) {
        prompt_line(&self.root, heading, accept, initial, select_to, done);
    }
}

/// Ask for a single line of text (a file name) in a dialog over `parent`.
pub fn prompt_line(
    parent: &impl IsA<gtk::Widget>,
    heading: &str,
    accept: &str,
    initial: &str,
    select_to: Option<i32>,
    done: impl FnOnce(String) + 'static,
) {
    let entry = gtk::Entry::builder()
        .text(initial)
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
    let d = dialog.clone();
    entry.connect_changed(move |e| {
        let t = e.text();
        d.set_response_enabled("ok", valid_name(t.trim()));
    });
    dialog.set_response_enabled("ok", valid_name(initial));
    let e = entry.clone();
    dialog.choose(Some(parent), gio::Cancellable::NONE, move |response| {
        if response == "ok" {
            let text = e.text().trim().to_owned();
            if valid_name(&text) {
                done(text);
            }
        }
    });
    entry.grab_focus();
    if let Some(end) = select_to {
        entry.select_region(0, end);
    }
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".."
}

/// Top row of the panel.
fn toolbar(follow: &gtk::ToggleButton, transfer: &gtk::Button, has_terminal: bool) -> gtk::Box {
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    bar.set_margin_start(6);
    bar.set_margin_end(6);
    bar.set_margin_top(6);
    bar.set_margin_bottom(6);
    let button = |icon: &str, tip: &str, action: &str| {
        gtk::Button::builder()
            .icon_name(icon)
            .tooltip_text(tip)
            .action_name(action)
            .css_classes(["flat"])
            .build()
    };
    bar.append(&button(
        "go-up-symbolic",
        "Parent folder (Backspace)",
        "panel.up",
    ));
    bar.append(&button("go-home-symbolic", "Home folder", "panel.home"));
    bar.append(&button(
        "view-refresh-symbolic",
        "Refresh (F5)",
        "panel.refresh",
    ));
    follow.add_css_class("flat");
    bar.append(follow);

    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    bar.append(&spacer);

    bar.append(&button(
        "document-send-symbolic",
        "Upload files…",
        "panel.upload",
    ));
    bar.append(&button(
        "folder-new-symbolic",
        "New folder…",
        "panel.new-folder",
    ));
    bar.append(transfer);

    let menu = gio::Menu::new();
    menu.append(Some("_Show hidden files"), Some("panel.show-hidden"));
    if has_terminal {
        menu.append(Some("Open terminal _here"), Some("panel.cd-terminal"));
    }
    menu.append(Some("_Copy path"), Some("panel.copy-path"));
    if !has_terminal {
        menu.append(Some("Re_connect"), Some("panel.reconnect"));
    }
    bar.append(
        &gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text("More")
            .menu_model(&menu)
            .css_classes(["flat"])
            .build(),
    );
    bar
}

/// Row widgets: icon, name, size; right click opens a context menu.
/// In detailed mode the rows also show the modification time and
/// permissions, in fixed-width columns.
fn row_factory(panel: Weak<FilePanel>, detailed: bool) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(move |_, obj| {
        let Some(list_item) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let icon = gtk::Image::new();
        let name = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        let column = |name: &str, chars: i32| {
            gtk::Label::builder()
                .name(name)
                .xalign(1.0)
                .width_chars(chars)
                .css_classes(["dim-label", "caption", "numeric"])
                .build()
        };
        icon.set_widget_name("icon");
        name.set_widget_name("name");
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.append(&icon);
        row.append(&name);
        if detailed {
            row.set_spacing(16);
            row.append(&column("modified", 16));
            row.append(&column("mode", 10));
        }
        row.append(&column("size", if detailed { 8 } else { 0 }));
        list_item.set_child(Some(&row));

        let click = gtk::GestureClick::builder()
            .button(gdk::BUTTON_SECONDARY)
            .build();
        let drag_panel = panel.clone();
        let weak_item = list_item.downgrade();
        let panel = panel.clone();
        click.connect_pressed(move |gesture, _, x, y| {
            let (Some(item), Some(p)) = (weak_item.upgrade(), panel.upgrade()) else {
                return;
            };
            let pos = item.position();
            if pos == gtk::INVALID_LIST_POSITION {
                return;
            }
            if !p.selection.is_selected(pos) {
                p.selection.select_item(pos, true);
            }
            gesture.set_state(gtk::EventSequenceState::Claimed);
            if let Some(row) = gesture.widget() {
                context_menu(&row, x, y, p.selected().len() > 1, p.cd_terminal.is_some());
            }
        });
        row.add_controller(click);

        // Drag rows onto the local side of a transfer tab to download
        // them: the selection if this row is in it, else just this row.
        let drag = gtk::DragSource::new();
        drag.set_actions(gdk::DragAction::COPY);
        let weak_item = list_item.downgrade();
        drag.connect_prepare(move |_, _, _| {
            let (item, p) = (weak_item.upgrade()?, drag_panel.upgrade()?);
            let pos = item.position();
            if pos == gtk::INVALID_LIST_POSITION || p.fs.borrow().is_none() {
                return None;
            }
            let items = if p.selection.is_selected(pos) {
                p.selected()
            } else {
                vec![p.item(pos)?]
            };
            let data = glib::BoxedAnyObject::new(RemoteDrag {
                panel: Rc::downgrade(&p),
                items,
            });
            Some(gdk::ContentProvider::for_value(&data.to_value()))
        });
        let r = row.downgrade();
        drag.connect_drag_begin(move |src, _| {
            if let Some(row) = r.upgrade() {
                src.set_icon(Some(&gtk::WidgetPaintable::new(Some(&row))), 0, 0);
            }
        });
        row.add_controller(drag);
    });
    factory.connect_bind(|_, obj| {
        let Some(list_item) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let (Some(row), Some(data)) = (
            list_item.child().and_downcast::<gtk::Box>(),
            list_item.item().and_downcast::<glib::BoxedAnyObject>(),
        ) else {
            return;
        };
        let item = data.borrow::<Item>();
        let e = &item.entry;
        let mut child = row.first_child();
        while let Some(w) = child {
            child = w.next_sibling();
            if let Some(icon) = w.downcast_ref::<gtk::Image>() {
                icon.set_icon_name(Some(icon_for(e)));
                continue;
            }
            let Some(label) = w.downcast_ref::<gtk::Label>() else {
                continue;
            };
            let text = match w.widget_name().as_str() {
                "name" => e.name.clone(),
                "size" if e.kind == EntryKind::File => human_size(e.size),
                "modified" => modified_text(e).unwrap_or_default(),
                "mode" => e
                    .permissions
                    .map(|m| mode_string(e.kind, m))
                    .unwrap_or_default(),
                _ => String::new(),
            };
            label.set_text(&text);
        }
        row.set_tooltip_text(Some(&tooltip(e)));
    });
    factory
}

fn context_menu(parent: &gtk::Widget, x: f64, y: f64, many: bool, has_terminal: bool) {
    let menu = gio::Menu::new();
    let main = gio::Menu::new();
    main.append(
        Some(if many { "_Open files" } else { "_Open" }),
        Some("panel.open"),
    );
    main.append(Some("_Download…"), Some("panel.download"));
    if !many && has_terminal {
        main.append(Some("Open terminal _here"), Some("panel.cd-terminal"));
    }
    menu.append_section(None, &main);
    let edit = gio::Menu::new();
    if !many {
        edit.append(Some("_Rename…"), Some("panel.rename"));
    }
    edit.append(Some("_Copy path"), Some("panel.copy-path"));
    edit.append(Some("De_lete"), Some("panel.delete"));
    menu.append_section(None, &edit);

    let popover = gtk::PopoverMenu::from_model(Some(&menu));
    popover.set_parent(parent);
    popover.set_has_arrow(false);
    popover.set_halign(gtk::Align::Start);
    popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
    popover.connect_closed(|p| {
        // Unparent after the activated item's action has run.
        let p = p.clone();
        glib::idle_add_local_once(move || p.unparent());
    });
    popover.popup();
}

fn icon_for(e: &DirEntry) -> &'static str {
    match e.kind {
        EntryKind::Dir => "folder-symbolic",
        EntryKind::Symlink => "emblem-symbolic-link-symbolic",
        EntryKind::Other => "application-x-executable-symbolic",
        EntryKind::File if e.permissions.is_some_and(|m| m & 0o111 != 0) => {
            "application-x-executable-symbolic"
        }
        EntryKind::File => "text-x-generic-symbolic",
    }
}

fn tooltip(e: &DirEntry) -> String {
    let mut parts = vec![e.name.clone()];
    if e.kind == EntryKind::File {
        parts.push(human_size(e.size));
    }
    if let Some(mode) = e.permissions {
        parts.push(format!("{} ({mode:o})", mode_string(e.kind, mode)));
    }
    if let Some(s) = modified_text(e) {
        parts.push(format!("Modified {s}"));
    }
    parts.join("\n")
}

fn modified_text(e: &DirEntry) -> Option<String> {
    let secs = e.modified?.duration_since(UNIX_EPOCH).ok()?;
    let dt = glib::DateTime::from_unix_local(secs.as_secs() as i64).ok()?;
    dt.format("%Y-%m-%d %H:%M").ok().map(|s| s.to_string())
}

/// `ls -l` style permission string.
fn mode_string(kind: EntryKind, mode: u32) -> String {
    let mut s = String::with_capacity(10);
    s.push(match kind {
        EntryKind::Dir => 'd',
        EntryKind::Symlink => 'l',
        _ => '-',
    });
    for shift in [6, 3, 0] {
        let bits = (mode >> shift) & 7;
        s.push(if bits & 4 != 0 { 'r' } else { '-' });
        s.push(if bits & 2 != 0 { 'w' } else { '-' });
        s.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    s
}

pub fn human_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else if v < 10.0 {
        format!("{v:.1} {}", UNITS[unit])
    } else {
        format!("{v:.0} {}", UNITS[unit])
    }
}

/// Join a remote directory and a name.
pub fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// Parent of a remote path; `/` is its own parent.
pub fn parent(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some(("", _)) | None => "/".to_owned(),
        Some((p, _)) => p.to_owned(),
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "upload".into())
}

/// A remote name is not trusted as a local path component.
fn safe_local_name(name: &str) -> String {
    match name {
        "" | "." | ".." => "_".into(),
        n => n.replace(['/', '\0'], "_"),
    }
}

/// Delete a file, link, or a folder with everything in it. Links to
/// folders are removed as links, never followed.
async fn remove_tree(fs: &dyn RemoteFs, path: &str, kind: EntryKind) -> Result<(), Error> {
    if kind != EntryKind::Dir {
        return fs.remove_file(path).await;
    }
    for e in fs.list_dir(path).await? {
        if e.name == "." || e.name == ".." {
            continue;
        }
        Box::pin(remove_tree(fs, &join(path, &e.name), e.kind)).await?;
    }
    fs.remove_dir(path).await
}

/// Download a file or folder; returns the number of files copied. Links to
/// folders are skipped so a link loop cannot recurse forever.
async fn download_tree(
    fs: &dyn RemoteFs,
    remote: &str,
    kind: EntryKind,
    local: &Path,
    rep: &Reporter,
) -> Result<usize, Error> {
    match kind {
        EntryKind::Dir => {
            tokio::fs::create_dir_all(local).await?;
            let mut count = 0;
            for e in fs.list_dir(remote).await? {
                if e.name == "." || e.name == ".." {
                    continue;
                }
                count += Box::pin(download_tree(
                    fs,
                    &join(remote, &e.name),
                    e.kind,
                    &local.join(safe_local_name(&e.name)),
                    rep,
                ))
                .await?;
            }
            Ok(count)
        }
        EntryKind::Symlink if fs.is_dir(remote).await.unwrap_or(false) => Ok(0),
        _ => {
            let size = fs.size(remote).await.unwrap_or(0);
            rep.file(&remote_name(remote), size);
            let r = rep.clone();
            fs.download(remote, local, &move |n| r.bytes(n)).await?;
            Ok(1)
        }
    }
}

/// Upload a local file or folder; returns the number of files copied.
async fn upload_tree(
    fs: &dyn RemoteFs,
    local: &Path,
    remote: &str,
    rep: &Reporter,
) -> Result<usize, Error> {
    let meta = tokio::fs::symlink_metadata(local).await?;
    if meta.is_dir() {
        if let Err(e) = fs.create_dir(remote).await {
            // Fine if it already exists.
            if !fs.is_dir(remote).await.unwrap_or(false) {
                return Err(e);
            }
        }
        let mut count = 0;
        let mut dir = tokio::fs::read_dir(local).await?;
        while let Some(e) = dir.next_entry().await? {
            let name = e.file_name().to_string_lossy().into_owned();
            count += Box::pin(upload_tree(fs, &e.path(), &join(remote, &name), rep)).await?;
        }
        Ok(count)
    } else if meta.is_file() || meta.file_type().is_symlink() {
        let size = tokio::fs::metadata(local)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        rep.file(&file_name(local), size);
        let r = rep.clone();
        fs.upload(local, remote, &move |n| r.bytes(n)).await?;
        Ok(1)
    } else {
        Ok(0)
    }
}

fn remote_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_owned()
}

/// Quote a path for a POSIX shell.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Remote path from an OSC 7 `file://host/path` URI.
pub fn path_from_uri(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let path = &rest[rest.find('/')?..];
    glib::Uri::unescape_string(path, None::<&str>).map(|s| s.to_string())
}

/// Debounce helper: run `f` after `delay`, cancelling any earlier pending run.
pub fn debounce(slot: &Cell<Option<glib::SourceId>>, delay: Duration, f: impl FnOnce() + 'static) {
    if let Some(id) = slot.take() {
        id.remove();
    }
    let mut f = Some(f);
    let id = glib::timeout_add_local_once(delay, move || {
        if let Some(f) = f.take() {
            f();
        }
    });
    slot.set(Some(id));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(join("/", "etc"), "/etc");
        assert_eq!(join("/home/u", "a b"), "/home/u/a b");
        assert_eq!(parent("/home/u"), "/home");
        assert_eq!(parent("/home/u/"), "/home");
        assert_eq!(parent("/home"), "/");
        assert_eq!(parent("/"), "/");
        assert_eq!(safe_local_name(".."), "_");
        assert_eq!(safe_local_name("a/b"), "a_b");
    }

    #[test]
    fn quoting_and_uris() {
        assert_eq!(shell_quote("/tmp/it's here"), r"'/tmp/it'\''s here'");
        assert_eq!(
            path_from_uri("file://box/home/u/My%20Docs").as_deref(),
            Some("/home/u/My Docs")
        );
        assert_eq!(path_from_uri("file:///srv").as_deref(), Some("/srv"));
        assert_eq!(path_from_uri("http://x/y"), None);
    }

    #[test]
    fn formatting() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(50 * 1024 * 1024), "50 MB");
        assert_eq!(mode_string(EntryKind::Dir, 0o755), "drwxr-xr-x");
        assert_eq!(mode_string(EntryKind::File, 0o640), "-rw-r-----");
    }
}
