//! New / edit connection dialog.

use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use corrosion_core::{AuthMethod, Protocol, SessionProfile};
use gtk::{gio, glib};

use crate::login::local_username;

const PROTOCOLS: [Protocol; 5] = [
    Protocol::Ssh,
    Protocol::Sftp,
    Protocol::Ftp,
    Protocol::Ftps,
    Protocol::Rdp,
];

/// Auth choices without their data (the key path lives in its own row).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthKind {
    Password,
    PublicKey,
    Agent,
    KeyboardInteractive,
    None,
}

impl AuthKind {
    fn of(auth: &AuthMethod) -> Self {
        match auth {
            AuthMethod::Password => AuthKind::Password,
            AuthMethod::PublicKey { .. } => AuthKind::PublicKey,
            AuthMethod::Agent => AuthKind::Agent,
            AuthMethod::KeyboardInteractive => AuthKind::KeyboardInteractive,
            AuthMethod::Anonymous => AuthKind::None,
        }
    }

    fn label(self, protocol: Protocol) -> &'static str {
        match self {
            AuthKind::Password => "Password",
            AuthKind::PublicKey => "Private key file",
            AuthKind::Agent => "SSH agent",
            AuthKind::KeyboardInteractive => "Keyboard-interactive / 2FA",
            AuthKind::None if matches!(protocol, Protocol::Ftp | Protocol::Ftps) => "Anonymous",
            AuthKind::None => "None",
        }
    }
}

fn auth_kinds(protocol: Protocol) -> &'static [AuthKind] {
    match protocol {
        Protocol::Ssh | Protocol::Sftp => &[
            AuthKind::Password,
            AuthKind::PublicKey,
            AuthKind::Agent,
            AuthKind::KeyboardInteractive,
            AuthKind::None,
        ],
        Protocol::Ftp | Protocol::Ftps => &[AuthKind::Password, AuthKind::None],
        Protocol::Rdp => &[AuthKind::Password],
    }
}

/// What the user chose.
pub struct DialogResult {
    pub profile: SessionProfile,
    /// Password or key passphrase typed into the dialog, if any.
    pub secret: Option<String>,
    /// "Connect" (save and open a tab) rather than just "Save".
    pub connect: bool,
}

struct Form {
    dialog: adw::Dialog,
    protocol: adw::ComboRow,
    host: adw::EntryRow,
    port: adw::SpinRow,
    username: adw::EntryRow,
    auth: adw::ComboRow,
    key_path: adw::EntryRow,
    secret: adw::PasswordEntryRow,
    auth_group: adw::PreferencesGroup,
    name: adw::EntryRow,
    group: adw::EntryRow,
    initial_dir: adw::EntryRow,
    /// "None", then the saved SSH sessions in `jump_ids` order.
    jump: adw::ComboRow,
    jump_ids: Vec<uuid::Uuid>,
    x11: adw::SwitchRow,
    save: gtk::Button,
    connect: gtk::Button,
    editing: bool,
    base: SessionProfile,
}

impl Form {
    fn protocol(&self) -> Protocol {
        PROTOCOLS[self.protocol.selected() as usize % PROTOCOLS.len()]
    }

    fn auth_kind(&self) -> AuthKind {
        let kinds = auth_kinds(self.protocol());
        kinds[(self.auth.selected() as usize).min(kinds.len() - 1)]
    }

    fn set_auth_options(&self, protocol: Protocol, select: AuthKind) {
        let kinds = auth_kinds(protocol);
        let labels: Vec<&str> = kinds.iter().map(|k| k.label(protocol)).collect();
        self.auth.set_model(Some(&gtk::StringList::new(&labels)));
        let idx = kinds.iter().position(|k| *k == select).unwrap_or(0);
        self.auth.set_selected(idx as u32);
    }

    /// Show only the rows that apply to the chosen auth method.
    fn update_visibility(&self) {
        let kind = self.auth_kind();
        self.key_path.set_visible(kind == AuthKind::PublicKey);
        self.secret
            .set_visible(matches!(kind, AuthKind::Password | AuthKind::PublicKey));
        self.secret.set_title(if kind == AuthKind::PublicKey {
            "Key passphrase (optional)"
        } else {
            "Password (optional)"
        });
        let keep = if self.editing {
            "Leave empty to keep the saved one, or to be asked when connecting."
        } else {
            "Saved in the system keyring. Leave empty to be asked when connecting."
        };
        self.auth_group.set_description(Some(match kind {
            AuthKind::Password | AuthKind::PublicKey => keep,
            AuthKind::Agent => "Uses the keys loaded in your running ssh-agent.",
            AuthKind::KeyboardInteractive => {
                "The server asks its own questions, such as a password and a one-time code."
            }
            AuthKind::None => "",
        }));
        self.initial_dir
            .set_visible(self.protocol().has_file_browser());
        self.jump.set_visible(
            matches!(self.protocol(), Protocol::Ssh | Protocol::Sftp) && !self.jump_ids.is_empty(),
        );
        self.x11.set_visible(self.protocol() == Protocol::Ssh);
        self.validate();
    }

    fn validate(&self) {
        let host_ok = !self.host.text().trim().is_empty() && !self.host.text().contains(' ');
        let key_ok =
            self.auth_kind() != AuthKind::PublicKey || !self.key_path.text().trim().is_empty();
        let ok = host_ok && key_ok;
        self.save.set_sensitive(ok);
        self.connect.set_sensitive(ok);
    }

    fn profile(&self) -> SessionProfile {
        let mut p = self.base.clone();
        p.protocol = self.protocol();
        p.host = self.host.text().trim().to_owned();
        p.port = self.port.value() as u16;
        p.username = self.username.text().trim().to_owned();
        p.auth = match self.auth_kind() {
            AuthKind::Password => AuthMethod::Password,
            AuthKind::PublicKey => AuthMethod::PublicKey {
                key_path: PathBuf::from(self.key_path.text().trim()),
            },
            AuthKind::Agent => AuthMethod::Agent,
            AuthKind::KeyboardInteractive => AuthMethod::KeyboardInteractive,
            AuthKind::None => AuthMethod::Anonymous,
        };
        let name = self.name.text().trim().to_owned();
        p.name = if !name.is_empty() {
            name
        } else if p.username.is_empty() {
            p.host.clone()
        } else {
            format!("{}@{}", p.username, p.host)
        };
        let group = self.group.text().trim().trim_matches('/').to_owned();
        p.group = (!group.is_empty()).then_some(group);
        let dir = self.initial_dir.text().trim().to_owned();
        p.initial_dir = (!dir.is_empty() && p.protocol.has_file_browser()).then_some(dir);
        p.jump_host = match p.protocol {
            Protocol::Ssh | Protocol::Sftp => (self.jump.selected() as usize)
                .checked_sub(1)
                .and_then(|i| self.jump_ids.get(i).copied()),
            _ => None,
        };
        p.x11_forwarding = p.protocol == Protocol::Ssh && self.x11.is_active();
        p
    }
}

fn default_key_path() -> String {
    let Some(home) = std::env::home_dir() else {
        return String::new();
    };
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .iter()
        .map(|f| home.join(".ssh").join(f))
        .find(|p| p.exists())
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

/// Show the dialog over `parent`. `existing` is `Some` when editing (or
/// duplicating, with a fresh id). `saved` is every saved session, offered
/// as jump hosts. `on_done` runs on Save / Connect.
pub fn show(
    parent: &impl IsA<gtk::Widget>,
    existing: Option<SessionProfile>,
    saved: &[SessionProfile],
    on_done: impl Fn(DialogResult) + 'static,
) {
    match existing {
        Some(p) => show_inner(parent, p, true, saved, on_done),
        None => show_new(parent, None, saved, on_done),
    }
}

/// A "New Connection" dialog, optionally prefilled from `template` (for a
/// quick-connect host, or just a folder). The template's name is ignored.
pub fn show_new(
    parent: &impl IsA<gtk::Widget>,
    template: Option<SessionProfile>,
    saved: &[SessionProfile],
    on_done: impl Fn(DialogResult) + 'static,
) {
    let mut base = template.unwrap_or_else(|| SessionProfile::new("", Protocol::Ssh, ""));
    base.id = uuid::Uuid::new_v4();
    if base.username.is_empty() && base.auth != AuthMethod::Anonymous {
        base.username = local_username();
    }
    show_inner(parent, base, false, saved, on_done);
}

fn show_inner(
    parent: &impl IsA<gtk::Widget>,
    base: SessionProfile,
    editing: bool,
    saved: &[SessionProfile],
    on_done: impl Fn(DialogResult) + 'static,
) {
    let dialog = adw::Dialog::builder()
        .title(if editing {
            "Edit Connection"
        } else {
            "New Connection"
        })
        .content_width(480)
        .build();

    // Server
    let protocol = adw::ComboRow::builder()
        .title("Protocol")
        .model(&gtk::StringList::new(
            &PROTOCOLS.map(crate::sidebar::protocol_name),
        ))
        .build();
    let host = adw::EntryRow::builder().title("Host").build();
    host.set_input_purpose(gtk::InputPurpose::Url);
    let port = adw::SpinRow::with_range(1.0, 65535.0, 1.0);
    port.set_title("Port");
    let username = adw::EntryRow::builder().title("Username").build();
    let server = adw::PreferencesGroup::builder().title("Server").build();
    for row in [
        protocol.upcast_ref::<gtk::Widget>(),
        host.upcast_ref(),
        port.upcast_ref(),
        username.upcast_ref(),
    ] {
        server.add(row);
    }

    // Authentication
    let auth = adw::ComboRow::builder().title("Method").build();
    let key_path = adw::EntryRow::builder().title("Private key file").build();
    let browse = gtk::Button::builder()
        .icon_name("document-open-symbolic")
        .tooltip_text("Choose a key file")
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    key_path.add_suffix(&browse);
    let secret = adw::PasswordEntryRow::builder().title("Password").build();
    let auth_group = adw::PreferencesGroup::builder()
        .title("Authentication")
        .build();
    auth_group.add(&auth);
    auth_group.add(&key_path);
    auth_group.add(&secret);

    // Session
    let name = adw::EntryRow::builder().title("Name (optional)").build();
    let group = adw::EntryRow::builder()
        .title("Folder (optional, e.g. Work/Prod)")
        .build();
    let initial_dir = adw::EntryRow::builder()
        .title("Start directory for file browser (optional)")
        .build();
    // Jump host: SSH sessions that do not (indirectly) go through this one.
    let jump_choices: Vec<&SessionProfile> = saved
        .iter()
        .filter(|p| matches!(p.protocol, Protocol::Ssh | Protocol::Sftp) && p.id != base.id)
        .filter(|p| {
            p.jump_chain(|id| saved.iter().find(|s| s.id == id))
                .is_ok_and(|chain| chain.iter().all(|j| j.id != base.id))
        })
        .collect();
    let mut jump_labels = vec!["None (connect directly)".to_owned()];
    jump_labels.extend(
        jump_choices
            .iter()
            .map(|p| format!("{} ({}@{})", p.name, p.username, p.host)),
    );
    let jump_labels: Vec<&str> = jump_labels.iter().map(String::as_str).collect();
    let jump = adw::ComboRow::builder()
        .title("Jump host")
        .subtitle("Connect through another saved SSH session")
        .model(&gtk::StringList::new(&jump_labels))
        .build();
    server.add(&jump);
    let jump_ids: Vec<uuid::Uuid> = jump_choices.iter().map(|p| p.id).collect();
    let jump_index = base
        .jump_host
        .and_then(|id| jump_ids.iter().position(|j| *j == id))
        .map_or(0, |i| i + 1);
    jump.set_selected(jump_index as u32);

    let session = adw::PreferencesGroup::builder().title("Session").build();
    session.add(&name);
    session.add(&group);
    session.add(&initial_dir);
    let x11 = adw::SwitchRow::builder()
        .title("X11 forwarding")
        .subtitle("Show graphical programs started on the server in windows on this desktop")
        .active(base.x11_forwarding)
        .build();
    session.add(&x11);

    let page = adw::PreferencesPage::new();
    page.add(&server);
    page.add(&auth_group);
    page.add(&session);

    let cancel = gtk::Button::with_mnemonic("_Cancel");
    let save = gtk::Button::with_mnemonic("_Save");
    let connect = gtk::Button::builder()
        .label("C_onnect")
        .use_underline(true)
        .css_classes(["suggested-action"])
        .tooltip_text("Save and connect")
        .build();
    let header = adw::HeaderBar::builder()
        .show_start_title_buttons(false)
        .show_end_title_buttons(false)
        .build();
    header.pack_start(&cancel);
    header.pack_end(&connect);
    header.pack_end(&save);

    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(&page));
    dialog.set_child(Some(&view));

    let form = Rc::new(Form {
        dialog: dialog.clone(),
        protocol,
        host,
        port,
        username,
        auth,
        key_path,
        secret,
        auth_group,
        name,
        group,
        initial_dir,
        jump,
        jump_ids,
        x11,
        save,
        connect,
        editing,
        base,
    });

    // Fill in.
    let b = &form.base;
    let pidx = PROTOCOLS.iter().position(|p| *p == b.protocol).unwrap_or(0);
    form.protocol.set_selected(pidx as u32);
    form.host.set_text(&b.host);
    form.port.set_value(b.port.into());
    form.username.set_text(&b.username);
    form.set_auth_options(b.protocol, AuthKind::of(&b.auth));
    form.key_path.set_text(&match &b.auth {
        AuthMethod::PublicKey { key_path } => key_path.display().to_string(),
        _ => default_key_path(),
    });
    if editing {
        form.name.set_text(&b.name);
    }
    form.group.set_text(b.group.as_deref().unwrap_or(""));
    form.initial_dir
        .set_text(b.initial_dir.as_deref().unwrap_or(""));
    form.update_visibility();

    // Behaviour.
    let f = Rc::downgrade(&form);
    let last_protocol = std::cell::Cell::new(form.protocol());
    form.protocol.connect_selected_notify(move |_| {
        let Some(f) = f.upgrade() else { return };
        let (old, new) = (last_protocol.get(), f.protocol());
        if old == new {
            return;
        }
        last_protocol.set(new);
        if f.port.value() as u16 == old.default_port() {
            f.port.set_value(new.default_port().into());
        }
        let keep = f.auth_kind();
        f.set_auth_options(new, keep);
        f.update_visibility();
    });
    let f = Rc::downgrade(&form);
    form.auth.connect_selected_notify(move |_| {
        if let Some(f) = f.upgrade() {
            f.update_visibility();
        }
    });
    for row in [&form.host, &form.key_path] {
        let f = Rc::downgrade(&form);
        row.connect_changed(move |_| {
            if let Some(f) = f.upgrade() {
                f.validate();
            }
        });
    }

    let f = Rc::downgrade(&form);
    browse.connect_clicked(move |_| {
        let Some(f) = f.upgrade() else { return };
        let chooser = gtk::FileDialog::builder()
            .title("Choose Private Key")
            .modal(true)
            .build();
        if let Some(ssh_dir) = std::env::home_dir().map(|h| h.join(".ssh"))
            && ssh_dir.is_dir()
        {
            chooser.set_initial_folder(Some(&gio::File::for_path(ssh_dir)));
        }
        let window = f.dialog.root().and_downcast::<gtk::Window>();
        let weak = Rc::downgrade(&f);
        glib::spawn_future_local(async move {
            if let Ok(file) = chooser.open_future(window.as_ref()).await
                && let (Some(path), Some(f)) = (file.path(), weak.upgrade())
            {
                f.key_path.set_text(&path.display().to_string());
            }
        });
    });

    let dlg = dialog.clone();
    cancel.connect_clicked(move |_| {
        dlg.close();
    });

    let on_done = Rc::new(on_done);
    for (button, connect) in [(&form.save, false), (&form.connect, true)] {
        let (f, done) = (Rc::downgrade(&form), on_done.clone());
        button.connect_clicked(move |_| {
            let Some(f) = f.upgrade() else { return };
            let secret = f.secret.text().to_string();
            let wants_secret = matches!(f.auth_kind(), AuthKind::Password | AuthKind::PublicKey);
            let result = DialogResult {
                profile: f.profile(),
                secret: (wants_secret && !secret.is_empty()).then_some(secret),
                connect,
            };
            f.dialog.close();
            done(result);
        });
    }

    // Enter in a text row = Connect.
    for row in [&form.host, &form.username, &form.name] {
        let f = Rc::downgrade(&form);
        row.connect_entry_activated(move |_| {
            if let Some(f) = f.upgrade()
                && f.connect.is_sensitive()
            {
                f.connect.emit_clicked();
            }
        });
    }
    let f = Rc::downgrade(&form);
    form.secret.connect_entry_activated(move |_| {
        if let Some(f) = f.upgrade()
            && f.connect.is_sensitive()
        {
            f.connect.emit_clicked();
        }
    });

    // The dialog owns the form for as long as it is open.
    // Closures only hold weak references, so this is the one strong
    // reference; it is dropped when the dialog closes.
    let keep = std::cell::RefCell::new(Some(form.clone()));
    dialog.connect_closed(move |_| {
        keep.borrow_mut().take();
    });

    dialog.present(Some(parent));
    let focus: &gtk::Widget = if form.base.host.is_empty() {
        form.host.upcast_ref()
    } else {
        form.connect.upcast_ref()
    };
    focus.grab_focus();
}
