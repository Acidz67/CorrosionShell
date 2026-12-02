//! Questions a login asks the user: unknown host keys, passwords and key
//! passphrases, and keyboard-interactive rounds.
//!
//! The login runs on the tokio runtime, but dialogs must be shown on the GTK
//! main thread. A [`Prompter`] (tokio side) sends [`UiRequest`]s over a
//! channel to a future on the GTK main loop, which shows one dialog at a
//! time and answers over a oneshot channel. If the UI side goes away, every
//! pending question resolves as "cancelled".

use adw::prelude::*;
use async_trait::async_trait;
use corrosion_ssh::{HostKeyInfo, HostKeyVerifier, KbdInteractiveResponder, KbdPrompt};
use gtk::glib;
use tokio::sync::oneshot;

/// A request for one secret (password or key passphrase).
#[derive(Debug, Clone)]
pub struct SecretRequest {
    pub heading: String,
    pub body: String,
    /// Placeholder in the entry, e.g. "Password".
    pub label: String,
    /// Shown in red above the entry, e.g. "Wrong password".
    pub error: Option<String>,
    /// Offer a "Remember in keyring" checkbox.
    pub offer_remember: bool,
}

/// A yes/no question, e.g. whether to trust a certificate.
#[derive(Debug, Clone)]
pub struct ConfirmRequest {
    pub heading: String,
    /// Pango markup.
    pub body_markup: String,
    pub accept: String,
    /// Show the accept button in red (risky choice).
    pub destructive: bool,
}

pub struct SecretAnswer {
    pub secret: String,
    pub remember: bool,
}

enum UiRequest {
    HostKey {
        info: HostKeyInfo,
        reply: oneshot::Sender<bool>,
    },
    Secret {
        request: SecretRequest,
        reply: oneshot::Sender<Option<SecretAnswer>>,
    },
    Confirm {
        request: ConfirmRequest,
        reply: oneshot::Sender<bool>,
    },
    KbdInteractive {
        name: String,
        instructions: String,
        prompts: Vec<KbdPrompt>,
        reply: oneshot::Sender<Option<Vec<String>>>,
    },
}

/// Tokio-side handle for asking the user things. Cheap to clone.
#[derive(Clone)]
pub struct Prompter {
    tx: async_channel::Sender<UiRequest>,
}

impl Prompter {
    /// Start answering requests with dialogs presented over `parent`.
    /// Must be called on the GTK main thread.
    pub fn new(parent: &impl IsA<gtk::Widget>) -> Self {
        let (tx, rx) = async_channel::unbounded::<UiRequest>();
        let parent = parent.clone().upcast::<gtk::Widget>();
        glib::spawn_future_local(async move {
            while let Ok(req) = rx.recv().await {
                match req {
                    UiRequest::HostKey { info, reply } => {
                        let _ = reply.send(ask_host_key(&parent, &info).await);
                    }
                    UiRequest::Secret { request, reply } => {
                        let _ = reply.send(ask_secret(&parent, &request).await);
                    }
                    UiRequest::Confirm { request, reply } => {
                        let _ = reply.send(ask_confirm(&parent, &request).await);
                    }
                    UiRequest::KbdInteractive {
                        name,
                        instructions,
                        prompts,
                        reply,
                    } => {
                        let _ = reply.send(ask_kbd(&parent, &name, &instructions, &prompts).await);
                    }
                }
            }
        });
        Self { tx }
    }

    pub async fn ask_secret(&self, request: SecretRequest) -> Option<SecretAnswer> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(UiRequest::Secret { request, reply })
            .await
            .ok()?;
        rx.await.ok().flatten()
    }
}

impl Prompter {
    pub async fn confirm(&self, request: ConfirmRequest) -> bool {
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(UiRequest::Confirm { request, reply })
            .await
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }
}

#[async_trait]
impl HostKeyVerifier for Prompter {
    async fn confirm_unknown_key(&self, info: &HostKeyInfo) -> bool {
        let (reply, rx) = oneshot::channel();
        let req = UiRequest::HostKey {
            info: info.clone(),
            reply,
        };
        if self.tx.send(req).await.is_err() {
            return false;
        }
        rx.await.unwrap_or(false)
    }
}

#[async_trait]
impl KbdInteractiveResponder for Prompter {
    async fn respond(
        &self,
        name: &str,
        instructions: &str,
        prompts: &[KbdPrompt],
    ) -> Option<Vec<String>> {
        let (reply, rx) = oneshot::channel();
        let req = UiRequest::KbdInteractive {
            name: name.to_owned(),
            instructions: instructions.to_owned(),
            prompts: prompts.to_vec(),
            reply,
        };
        self.tx.send(req).await.ok()?;
        rx.await.ok().flatten()
    }
}

fn host_label(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_owned()
    } else {
        format!("{host}:{port}")
    }
}

async fn ask_host_key(parent: &gtk::Widget, info: &HostKeyInfo) -> bool {
    let esc = |s: &str| glib::markup_escape_text(s).to_string();
    let body = format!(
        "CorrosionShell has not connected to <b>{host}</b> before, so it cannot \
         confirm this is the right server.\n\n\
         {alg} key fingerprint:\n<tt>{fp}</tt>\n\n\
         Only continue if this matches the fingerprint your server administrator \
         gave you (on the server: <tt>ssh-keygen -lf /etc/ssh/ssh_host_*_key.pub</tt>). \
         Accepting saves it to <tt>{kh}</tt>.",
        host = esc(&host_label(&info.host, info.port)),
        alg = esc(&info.algorithm),
        fp = esc(&info.fingerprint),
        kh = esc(&crate::login::display_path(&info.known_hosts)),
    );
    let dialog = adw::AlertDialog::builder()
        .heading("Unknown Host Key")
        .body(&body)
        .body_use_markup(true)
        .build();
    dialog.add_responses(&[("cancel", "_Cancel"), ("accept", "_Trust and Connect")]);
    dialog.set_response_appearance("accept", adw::ResponseAppearance::Suggested);
    dialog.set_close_response("cancel");
    dialog.set_default_response(Some("cancel"));
    dialog.choose_future(Some(parent)).await == "accept"
}

async fn ask_confirm(parent: &gtk::Widget, req: &ConfirmRequest) -> bool {
    let dialog = adw::AlertDialog::builder()
        .heading(&req.heading)
        .body(&req.body_markup)
        .body_use_markup(true)
        .build();
    dialog.add_responses(&[("cancel", "_Cancel"), ("accept", &req.accept)]);
    dialog.set_response_appearance(
        "accept",
        if req.destructive {
            adw::ResponseAppearance::Destructive
        } else {
            adw::ResponseAppearance::Suggested
        },
    );
    dialog.set_close_response("cancel");
    dialog.set_default_response(Some("cancel"));
    dialog.choose_future(Some(parent)).await == "accept"
}

fn error_label(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .wrap(true)
        .xalign(0.0)
        .css_classes(["error"])
        .build()
}

async fn ask_secret(parent: &gtk::Widget, req: &SecretRequest) -> Option<SecretAnswer> {
    let dialog = adw::AlertDialog::builder()
        .heading(&req.heading)
        .body(&req.body)
        .build();
    dialog.add_responses(&[("cancel", "_Cancel"), ("ok", "C_onnect")]);
    dialog.set_response_appearance("ok", adw::ResponseAppearance::Suggested);
    dialog.set_close_response("cancel");
    dialog.set_default_response(Some("ok"));

    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    if let Some(err) = &req.error {
        content.append(&error_label(err));
    }
    let entry = gtk::PasswordEntry::builder()
        .show_peek_icon(true)
        .activates_default(true)
        .placeholder_text(&req.label)
        .build();
    content.append(&entry);
    let remember = gtk::CheckButton::builder()
        .label("_Remember in keyring")
        .use_underline(true)
        .active(true)
        .build();
    if req.offer_remember {
        content.append(&remember);
    }
    dialog.set_extra_child(Some(&content));
    dialog.set_focus(Some(&entry));

    if dialog.choose_future(Some(parent)).await != "ok" {
        return None;
    }
    Some(SecretAnswer {
        secret: entry.text().to_string(),
        remember: req.offer_remember && remember.is_active(),
    })
}

async fn ask_kbd(
    parent: &gtk::Widget,
    name: &str,
    instructions: &str,
    prompts: &[KbdPrompt],
) -> Option<Vec<String>> {
    let heading = if name.trim().is_empty() {
        "Authentication Required"
    } else {
        name.trim()
    };
    let dialog = adw::AlertDialog::builder()
        .heading(heading)
        .body(instructions.trim())
        .build();
    dialog.add_responses(&[("cancel", "_Cancel"), ("ok", "_Continue")]);
    dialog.set_response_appearance("ok", adw::ResponseAppearance::Suggested);
    dialog.set_close_response("cancel");
    dialog.set_default_response(Some("ok"));

    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let mut entries: Vec<gtk::Editable> = Vec::new();
    for p in prompts {
        content.append(
            &gtk::Label::builder()
                .label(p.prompt.trim())
                .xalign(0.0)
                .wrap(true)
                .build(),
        );
        let entry: gtk::Editable = if p.echo {
            gtk::Entry::builder()
                .activates_default(true)
                .build()
                .upcast()
        } else {
            gtk::PasswordEntry::builder()
                .show_peek_icon(true)
                .activates_default(true)
                .build()
                .upcast()
        };
        content.append(&entry);
        entries.push(entry);
    }
    dialog.set_extra_child(Some(&content));
    if let Some(first) = entries.first() {
        dialog.set_focus(Some(first));
    }

    if dialog.choose_future(Some(parent)).await != "ok" {
        return None;
    }
    Some(entries.iter().map(|e| e.text().to_string()).collect())
}

/// Explain a rejected (changed) host key. Informational only: there is
/// deliberately no way to accept it from here.
pub fn show_host_key_changed(parent: &impl IsA<gtk::Widget>, host: &str, port: u16, detail: &str) {
    let esc = |s: &str| glib::markup_escape_text(s).to_string();
    let pattern = if port == 22 {
        host.to_owned()
    } else {
        format!("[{host}]:{port}")
    };
    let body = format!(
        "The server sent a different host key than the one saved before. This \
         can happen after the server was reinstalled, but it can also mean \
         someone is intercepting the connection.\n\n<small>{detail}</small>\n\n\
         If you have confirmed the change with the server administrator, remove \
         the old key and connect again:\n<tt>ssh-keygen -R '{pattern}'</tt>",
        detail = esc(&crate::login::tilde(detail)),
        pattern = esc(&pattern),
    );
    let dialog = adw::AlertDialog::builder()
        .heading("Host Key Changed")
        .body(&body)
        .body_use_markup(true)
        .build();
    dialog.add_responses(&[("close", "_Close")]);
    dialog.present(Some(parent));
}
