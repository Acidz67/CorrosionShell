//! Side-by-side transfer tab: this computer on the left, the server on the
//! right. Opened from an SSH, SFTP or FTP tab, it borrows that tab's
//! connection (a new SFTP channel, or new FTP logins with the same
//! settings), so it needs no login of its own.
//!
//! Files move by dragging between the sides, with the arrow buttons in the
//! middle, or from the right-click menus. The tab follows its session tab:
//! when that disconnects the transfer tab goes idle, and it picks the
//! connection up again after a reconnect.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use adw::prelude::*;
use corrosion_core::{RemoteFs, SessionProfile};
use corrosion_ftp::FtpFs;
use corrosion_ssh::SshConnection;
use gtk::glib;

use crate::file_panel::FilePanel;
use crate::local_panel::LocalPanel;

/// Widget name of transfer tab pages.
pub const TRANSFER_PAGE_NAME: &str = "transfer-session";

/// The live connection of a session tab, shared with its transfer tabs.
#[derive(Clone)]
pub enum Source {
    Ssh(Arc<SshConnection>),
    Ftp(Arc<FtpFs>),
}

pub struct TransferTab {
    remote: Rc<FilePanel>,
    local: Rc<LocalPanel>,
    toasts: adw::ToastOverlay,
    page: adw::TabPage,
    /// FTP sessions this tab opened, logged out when it detaches.
    ftp: RefCell<Vec<Arc<FtpFs>>>,
    /// Bumped on every attach, detach and close, so stale results are ignored.
    generation: Cell<u64>,
}

/// Transfer tabs opened from one session tab.
#[derive(Default)]
pub struct TransferLinks(RefCell<Vec<Weak<TransferTab>>>);

impl TransferLinks {
    /// Open a transfer tab for `profile` on `source`, starting the remote
    /// side in `remote_dir`.
    pub fn open(
        &self,
        tab_view: &adw::TabView,
        profile: &SessionProfile,
        source: Source,
        remote_dir: Option<String>,
    ) {
        let tab = TransferTab::open(tab_view, profile, remote_dir);
        tab.attach(source);
        let mut links = self.0.borrow_mut();
        links.retain(|t| t.strong_count() > 0);
        links.push(Rc::downgrade(&tab));
    }

    /// The session tab (re)connected.
    pub fn attach_all(&self, source: &Source) {
        for tab in self.0.borrow().iter().filter_map(Weak::upgrade) {
            tab.attach(source.clone());
        }
    }

    /// The session tab disconnected or closed.
    pub fn detach_all(&self) {
        for tab in self.0.borrow().iter().filter_map(Weak::upgrade) {
            tab.detach();
        }
    }
}

impl TransferTab {
    fn open(
        tab_view: &adw::TabView,
        profile: &SessionProfile,
        remote_dir: Option<String>,
    ) -> Rc<Self> {
        let local = LocalPanel::new();
        let remote = FilePanel::standalone(tab_view);
        if let Some(dir) = remote_dir
            .or_else(|| profile.initial_dir.clone())
            .filter(|d| !d.is_empty())
        {
            remote.set_start_dir(&dir);
        }

        let side = |title: &str, icon: &str, child: &gtk::Widget| {
            let heading = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            heading.set_margin_start(12);
            heading.set_margin_end(12);
            heading.set_margin_top(8);
            heading.append(&gtk::Image::from_icon_name(icon));
            heading.append(
                &gtk::Label::builder()
                    .label(title)
                    .xalign(0.0)
                    .ellipsize(gtk::pango::EllipsizeMode::End)
                    .css_classes(["heading"])
                    .build(),
            );
            let b = gtk::Box::new(gtk::Orientation::Vertical, 0);
            b.set_hexpand(true);
            b.append(&heading);
            child.set_vexpand(true);
            b.append(child);
            b
        };
        let local_side = side(
            "This computer",
            "computer-symbolic",
            local.widget().upcast_ref(),
        );
        let remote_side = side(
            &format!("{}@{}", profile.username, profile.host),
            "folder-remote-symbolic",
            remote.widget().upcast_ref(),
        );

        let upload = gtk::Button::builder()
            .icon_name("go-next-symbolic")
            .tooltip_text("Upload the selected local files to the server")
            .css_classes(["circular", "suggested-action"])
            .build();
        let download = gtk::Button::builder()
            .icon_name("go-previous-symbolic")
            .tooltip_text("Download the selected server files to this computer")
            .css_classes(["circular", "suggested-action"])
            .build();
        let middle = gtk::Box::new(gtk::Orientation::Vertical, 12);
        middle.set_valign(gtk::Align::Center);
        middle.set_margin_start(6);
        middle.set_margin_end(6);
        middle.append(&upload);
        middle.append(&download);

        // Resizable split; the arrows ride on the remote side's edge.
        let right = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        right.append(&middle);
        right.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        right.append(&remote_side);
        let split = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .start_child(&local_side)
            .end_child(&right)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .vexpand(true)
            .build();
        // Start with the two file lists the same width.
        let centred = Cell::new(false);
        split.add_tick_callback(move |p, _| {
            let width = p.width();
            if width > 0 && !centred.replace(true) {
                let arrows = middle.width() + middle.margin_start() + middle.margin_end();
                p.set_position((width - arrows) / 2);
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });

        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&split));
        toasts.set_widget_name(TRANSFER_PAGE_NAME);

        let page = tab_view.append(&toasts);
        page.set_title(&format!("Transfer: {}", profile.name));
        page.set_tooltip(&glib::markup_escape_text(&format!(
            "Local ⇄ {}@{}:{}",
            profile.username, profile.host, profile.port
        )));
        page.set_icon(Some(&gtk::gio::ThemedIcon::new("view-dual-symbolic")));
        tab_view.set_selected_page(&page);

        let tab = Rc::new(TransferTab {
            remote: remote.clone(),
            local: local.clone(),
            toasts,
            page: page.clone(),
            ftp: RefCell::default(),
            generation: Cell::new(0),
        });

        let weak = Rc::downgrade(&tab);
        upload.connect_clicked(move |_| {
            if let Some(tab) = weak.upgrade() {
                tab.upload(tab.local.selected_paths());
            }
        });
        let weak = Rc::downgrade(&tab);
        local.connect_upload(move |paths| {
            if let Some(tab) = weak.upgrade() {
                tab.upload(paths);
            }
        });
        let weak = Rc::downgrade(&tab);
        download.connect_clicked(move |_| {
            if let Some(tab) = weak.upgrade()
                && !tab.remote.download_selected_into(tab.local.cwd())
            {
                tab.toast("Select files on the right to download");
            }
        });
        // Show finished downloads right away.
        let weak = Rc::downgrade(&local);
        remote.connect_transfer_finished(move || {
            if let Some(local) = weak.upgrade() {
                local.refresh();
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
                    t.release();
                }
                if let Some(id) = h.take() {
                    tv.disconnect(id);
                }
            }
            glib::Propagation::Proceed
        });
        handler.set(Some(id));

        local.grab_focus();
        tab
    }

    fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    fn upload(&self, paths: Vec<std::path::PathBuf>) {
        if paths.is_empty() {
            self.toast("Select files on the left to upload");
        } else if self.remote.current_dir().is_none() {
            self.toast("Not connected to the server");
        } else {
            self.remote.upload(paths);
        }
    }

    /// Open this tab's own channel or logins on the session's connection.
    fn attach(self: &Rc<Self>, source: Source) {
        self.release();
        let generation = self.generation.get();
        self.page.set_loading(true);
        self.remote.show_message("Opening the file browser…", None);

        let task = crate::runtime().spawn(async move {
            match source {
                Source::Ssh(conn) => conn
                    .open_sftp()
                    .await
                    .map(|fs| (Arc::new(fs) as Arc<dyn RemoteFs>, None, Vec::new())),
                // Separate logins, so browsing and transfers here never
                // wait on the session tab's connection. They log in on
                // first use.
                Source::Ftp(fs) => {
                    let browse = Arc::new(fs.sibling());
                    let transfers = Arc::new(fs.sibling());
                    Ok((
                        browse.clone() as Arc<dyn RemoteFs>,
                        Some(transfers.clone() as Arc<dyn RemoteFs>),
                        vec![browse, transfers],
                    ))
                }
            }
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(result) = task.await else { return };
            let Some(tab) = weak.upgrade() else { return };
            if tab.generation.get() != generation {
                return;
            }
            tab.page.set_loading(false);
            match result {
                Ok((fs, transfers, ftp)) => {
                    tab.ftp.replace(ftp);
                    tab.remote.set_fs_pair(Some(fs), transfers);
                }
                Err(e) => tab.remote.set_unavailable(&e),
            }
        });
    }

    /// The session tab lost its connection.
    fn detach(&self) {
        self.release();
        self.page.set_loading(false);
        self.remote.show_message(
            "Disconnected",
            Some("Reconnect the session (or open it again) to keep transferring files."),
        );
    }

    /// Drop this tab's remote sessions.
    fn release(&self) {
        self.generation.set(self.generation.get() + 1);
        self.remote.set_fs(None);
        let ftp = self.ftp.take();
        if !ftp.is_empty() {
            crate::runtime().spawn(async move {
                for fs in ftp {
                    fs.quit().await;
                }
            });
        }
    }
}
