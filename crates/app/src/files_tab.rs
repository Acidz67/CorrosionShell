//! SFTP and FTP/FTPS tabs: a full-width remote file browser, no terminal.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use adw::prelude::*;
use corrosion_core::{AuthMethod, Error, Protocol, RemoteFs, Result, SessionProfile};
use corrosion_ftp::{FtpConfig, FtpFs, FtpSecurity};
use corrosion_ssh::SshConnection;
use corrosion_store::SecretKind;
use gtk::glib;

use crate::file_panel::FilePanel;
use crate::keyring;
use crate::login::{self, LoginRequest};
use crate::prompts::{self, Prompter, SecretRequest};
use crate::transfer_tab::{Source, TransferLinks};

/// Widget name of file-browser tab pages.
pub const FILES_PAGE_NAME: &str = "files-session";

const MAX_TRIES: usize = 3;

/// What keeps a connected tab's sessions alive.
enum Live {
    Ssh(Arc<SshConnection>),
    Ftp(Arc<FtpFs>, Arc<FtpFs>),
}

struct FilesTab {
    profile: SessionProfile,
    /// Jump hosts for SFTP, outermost first.
    jumps: Vec<SessionProfile>,
    initial_secret: RefCell<Option<String>>,
    panel: Rc<FilePanel>,
    banner: adw::Banner,
    page: adw::TabPage,
    live: RefCell<Option<Live>>,
    login_task: RefCell<Option<tokio::task::AbortHandle>>,
    /// Bumped on every (re)connect and on close, so stale results are ignored.
    generation: Cell<u64>,
    tab_view: glib::WeakRef<adw::TabView>,
    /// Side-by-side transfer tabs riding on this tab's connection.
    transfers: TransferLinks,
}

pub fn open(
    tab_view: &adw::TabView,
    profile: SessionProfile,
    initial_secret: Option<String>,
    jumps: Vec<SessionProfile>,
) {
    let banner = adw::Banner::new("");
    let panel = FilePanel::standalone(tab_view);
    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.set_widget_name(FILES_PAGE_NAME);
    root.append(&banner);
    panel.widget().set_vexpand(true);
    root.append(panel.widget());
    if let Some(dir) = profile.initial_dir.as_deref().filter(|d| !d.is_empty()) {
        panel.set_start_dir(dir);
    }

    let page = tab_view.append(&root);
    page.set_title(&profile.name);
    page.set_tooltip(&glib::markup_escape_text(&format!(
        "{} {}",
        crate::sidebar::protocol_name(profile.protocol),
        crate::remote::tooltip(&profile, &jumps)
    )));
    page.set_icon(Some(&gtk::gio::ThemedIcon::new("folder-remote-symbolic")));
    tab_view.set_selected_page(&page);

    let tab = Rc::new(FilesTab {
        profile,
        jumps,
        initial_secret: RefCell::new(initial_secret),
        panel: panel.clone(),
        banner: banner.clone(),
        page: page.clone(),
        live: RefCell::default(),
        login_task: RefCell::default(),
        generation: Cell::new(0),
        tab_view: tab_view.downgrade(),
        transfers: TransferLinks::default(),
    });

    // "Transfer tab": from the panel's toolbar or the window's header.
    let actions = gtk::gio::SimpleActionGroup::new();
    let transfer = gtk::gio::SimpleAction::new("open-transfer", None);
    let weak = Rc::downgrade(&tab);
    transfer.connect_activate(move |_, _| {
        if let Some(tab) = weak.upgrade() {
            tab.open_transfer();
        }
    });
    actions.add_action(&transfer);
    root.insert_action_group("tab", Some(&actions));
    let weak = Rc::downgrade(&tab);
    panel.connect_open_transfer(move || {
        if let Some(tab) = weak.upgrade() {
            tab.open_transfer();
        }
    });

    let weak = Rc::downgrade(&tab);
    banner.connect_button_clicked(move |_| {
        if let Some(tab) = weak.upgrade() {
            tab.connect();
        }
    });
    let weak = Rc::downgrade(&tab);
    panel.connect_reconnect(move || {
        if let Some(tab) = weak.upgrade() {
            tab.drop_connection();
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

/// Result of a login, carried back to the main loop.
enum Connected {
    Sftp(Arc<SshConnection>, Arc<dyn RemoteFs>),
    Ftp(Arc<FtpFs>),
}

impl FilesTab {
    fn connect(self: &Rc<Self>) {
        if self.login_task.borrow().is_some() {
            return;
        }
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        self.banner.set_revealed(false);
        self.page.set_loading(true);
        self.page.set_needs_attention(false);
        self.panel
            .show_message(&format!("Connecting to {}…", self.profile.host), None);

        let prompter = Prompter::new(self.panel.widget());
        let (status_tx, status_rx) = async_channel::unbounded::<String>();
        let (done_tx, done_rx) = async_channel::bounded(1);
        let profile = self.profile.clone();
        let secret = self.initial_secret.take();
        let jumps = self.jumps.clone();

        let task = crate::runtime().spawn(async move {
            let result = match profile.protocol {
                Protocol::Sftp => {
                    let req = LoginRequest {
                        profile,
                        initial_secret: secret,
                        jumps,
                    };
                    async {
                        let conn = login::login(req, prompter, status_tx).await?;
                        let fs = conn.open_sftp().await?;
                        Ok(Connected::Sftp(
                            Arc::new(conn),
                            Arc::new(fs) as Arc<dyn RemoteFs>,
                        ))
                    }
                    .await
                }
                _ => ftp_login(&profile, secret, &prompter, &status_tx)
                    .await
                    .map(|fs| Connected::Ftp(Arc::new(fs))),
            };
            let _ = done_tx.send(result).await;
        });
        self.login_task.replace(Some(task.abort_handle()));

        // Progress lines go under the "Connecting" heading.
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(line) = status_rx.recv().await {
                let Some(tab) = weak.upgrade() else { return };
                if tab.generation.get() == generation && tab.login_task.borrow().is_some() {
                    tab.panel
                        .show_message(&format!("Connecting to {}…", tab.profile.host), Some(&line));
                }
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
                Ok(Connected::Sftp(conn, fs)) => {
                    tab.transfers.attach_all(&Source::Ssh(conn.clone()));
                    tab.live.replace(Some(Live::Ssh(conn)));
                    tab.panel.set_fs(Some(fs));
                    tab.panel.grab_focus();
                }
                Ok(Connected::Ftp(fs)) => {
                    // A second login for uploads and downloads, made on
                    // first use, so browsing works during a transfer.
                    tab.transfers.attach_all(&Source::Ftp(fs.clone()));
                    let transfers = Arc::new(fs.sibling());
                    tab.live
                        .replace(Some(Live::Ftp(fs.clone(), transfers.clone())));
                    tab.panel.set_fs_pair(
                        Some(fs as Arc<dyn RemoteFs>),
                        Some(transfers as Arc<dyn RemoteFs>),
                    );
                    tab.panel.grab_focus();
                }
                Err(e) => tab.login_failed(e),
            }
        });
    }

    fn login_failed(&self, e: Error) {
        let (title, button) = match &e {
            Error::Cancelled => ("Not connected".to_owned(), "_Connect"),
            Error::AuthFailed => ("Login failed".to_owned(), "_Retry"),
            Error::HostKeyChanged { .. } => {
                prompts::show_host_key_changed(
                    self.panel.widget(),
                    &self.profile.host,
                    self.profile.port,
                    &e.to_string(),
                );
                ("Host key changed: connection refused".to_owned(), "_Retry")
            }
            _ => ("Connection failed".to_owned(), "_Retry"),
        };
        let detail = match &e {
            Error::Cancelled => None,
            other => Some(login::tilde(&other.to_string())),
        };
        self.panel.show_message(&title, detail.as_deref());
        self.banner.set_title(&glib::markup_escape_text(&title));
        self.banner.set_button_label(Some(button));
        self.banner.set_revealed(true);
        self.page.set_needs_attention(true);
    }

    /// Open a side-by-side local/remote transfer tab on this connection.
    fn open_transfer(&self) {
        let source = match self.live.borrow().as_ref() {
            Some(Live::Ssh(conn)) => Source::Ssh(conn.clone()),
            Some(Live::Ftp(fs, _)) => Source::Ftp(fs.clone()),
            None => return,
        };
        let Some(tab_view) = self.tab_view.upgrade() else {
            return;
        };
        self.transfers
            .open(&tab_view, &self.profile, source, self.panel.current_dir());
    }

    fn drop_connection(&self) {
        self.panel.set_fs(None);
        self.transfers.detach_all();
        match self.live.take() {
            Some(Live::Ssh(conn)) => {
                crate::runtime().spawn(async move {
                    let _ = conn.disconnect().await;
                });
            }
            Some(Live::Ftp(a, b)) => {
                crate::runtime().spawn(async move {
                    a.quit().await;
                    b.quit().await;
                });
            }
            None => {}
        }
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

/// Log in to an FTP server. Password order: the one typed in the
/// connection dialog, then the keyring, then a prompt (three tries).
async fn ftp_login(
    profile: &SessionProfile,
    typed: Option<String>,
    prompter: &Prompter,
    status: &async_channel::Sender<String>,
) -> Result<FtpFs> {
    let say = |msg: String| {
        let _ = status.try_send(msg);
    };
    let anonymous = profile.auth == AuthMethod::Anonymous || profile.username.trim().is_empty();
    let user = if anonymous {
        String::new()
    } else {
        profile.username.trim().to_owned()
    };
    let config = |password: String| FtpConfig {
        host: profile.host.trim().to_owned(),
        port: profile.port,
        user: user.clone(),
        password,
        security: if profile.protocol == Protocol::Ftps {
            FtpSecurity::ExplicitTls
        } else {
            FtpSecurity::Plain
        },
    };

    if anonymous {
        say("Logging in anonymously…".into());
        return FtpFs::connect(config(String::new())).await;
    }

    let target = format!("{user}@{}", profile.host);
    let mut error = None;
    let known = match typed.filter(|s| !s.is_empty()) {
        Some(s) => Some(s),
        None => keyring::get(profile.id, SecretKind::Password).await,
    };
    if let Some(pw) = known {
        say(format!("Logging in as {user}…"));
        match FtpFs::connect(config(pw)).await {
            Err(Error::AuthFailed) => error = Some("The password was rejected, try again.".into()),
            other => return other,
        }
    }

    for _ in 0..MAX_TRIES {
        let answer = prompter
            .ask_secret(SecretRequest {
                heading: "Password Required".into(),
                body: format!("Enter the password for {target}."),
                label: "Password".into(),
                error: error.take(),
                offer_remember: true,
            })
            .await
            .ok_or(Error::Cancelled)?;
        say(format!("Logging in as {user}…"));
        match FtpFs::connect(config(answer.secret.clone())).await {
            Ok(fs) => {
                if answer.remember {
                    let label = format!("CorrosionShell password for {target}");
                    if !keyring::set(profile.id, SecretKind::Password, &label, &answer.secret).await
                    {
                        tracing::warn!("no keyring: the FTP password was not saved");
                    }
                }
                return Ok(fs);
            }
            Err(Error::AuthFailed) => error = Some("Wrong password, try again.".into()),
            Err(e) => return Err(e),
        }
    }
    Err(Error::AuthFailed)
}
