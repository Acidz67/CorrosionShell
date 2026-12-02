//! RDP tabs: the remote desktop, scaled to fit the tab.
//!
//! The desktop size is picked from the tab's size when connecting. Mouse
//! and keyboard go to the server while the desktop has focus; keys are sent
//! as scan codes, so the server's own keyboard layout applies. The
//! server's mouse pointer is drawn into the picture, so the local one is
//! hidden over it.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use adw::prelude::*;
use async_trait::async_trait;
use corrosion_core::{Error, Result, SessionProfile};
use corrosion_rdp::{
    CertInfo, CertVerifier, Closed, Frame, Input, MouseButton, RdpConfig, RdpSession,
};
use corrosion_store::SecretKind;
use gtk::{gdk, glib};

use crate::keyring;
use crate::login;
use crate::prompts::{ConfirmRequest, Prompter, SecretRequest};

/// Widget name of RDP tab pages.
pub const RDP_PAGE_NAME: &str = "rdp-session";

const MAX_TRIES: usize = 3;

struct RdpTab {
    profile: SessionProfile,
    initial_secret: RefCell<Option<String>>,
    page: adw::TabPage,
    banner: adw::Banner,
    stack: gtk::Stack,
    status: adw::StatusPage,
    picture: gtk::Picture,
    size_label: gtk::Label,
    session: RefCell<Option<RdpSession>>,
    /// Desktop size of the live session.
    desktop: Cell<(u16, u16)>,
    login_task: RefCell<Option<tokio::task::AbortHandle>>,
    generation: Cell<u64>,
}

pub fn open(tab_view: &adw::TabView, profile: SessionProfile, initial_secret: Option<String>) {
    let banner = adw::Banner::new("");
    let picture = gtk::Picture::builder()
        .can_shrink(true)
        .content_fit(gtk::ContentFit::Contain)
        .focusable(true)
        .hexpand(true)
        .vexpand(true)
        .build();
    picture.set_cursor_from_name(Some("none"));
    let status = adw::StatusPage::builder()
        .icon_name("preferences-desktop-remote-desktop-symbolic")
        .build();
    let stack = gtk::Stack::new();
    stack.add_named(&status, Some("status"));
    stack.add_named(&picture, Some("desktop"));
    stack.set_vexpand(true);

    let size_label = gtk::Label::builder()
        .css_classes(["dim-label", "caption", "numeric"])
        .hexpand(true)
        .xalign(0.0)
        .build();
    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    toolbar.set_margin_start(8);
    toolbar.set_margin_end(4);
    toolbar.set_margin_top(2);
    toolbar.set_margin_bottom(2);
    toolbar.append(&size_label);
    let cad = gtk::Button::builder()
        .label("Ctrl+Alt+Del")
        .tooltip_text("Send Ctrl+Alt+Del to the remote computer")
        .css_classes(["flat", "caption"])
        .build();
    let reconnect = gtk::Button::builder()
        .icon_name("view-refresh-symbolic")
        .tooltip_text("Reconnect (also fits the desktop to the tab)")
        .css_classes(["flat"])
        .build();
    toolbar.append(&cad);
    toolbar.append(&reconnect);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.set_widget_name(RDP_PAGE_NAME);
    root.append(&banner);
    root.append(&toolbar);
    root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    root.append(&stack);

    let page = tab_view.append(&root);
    page.set_title(&profile.name);
    page.set_tooltip(&glib::markup_escape_text(&format!(
        "RDP {}@{}:{}",
        profile.username, profile.host, profile.port
    )));
    page.set_icon(Some(&gtk::gio::ThemedIcon::new(
        "preferences-desktop-remote-desktop-symbolic",
    )));
    tab_view.set_selected_page(&page);

    let tab = Rc::new(RdpTab {
        profile,
        initial_secret: RefCell::new(initial_secret),
        page: page.clone(),
        banner: banner.clone(),
        stack,
        status,
        picture: picture.clone(),
        size_label,
        session: RefCell::default(),
        desktop: Cell::new((0, 0)),
        login_task: RefCell::default(),
        generation: Cell::new(0),
    });
    tab.install_input();

    let weak = Rc::downgrade(&tab);
    banner.connect_button_clicked(move |_| {
        if let Some(tab) = weak.upgrade() {
            tab.connect();
        }
    });
    let weak = Rc::downgrade(&tab);
    reconnect.connect_clicked(move |_| {
        if let Some(tab) = weak.upgrade() {
            tab.drop_session();
            tab.connect();
        }
    });
    let weak = Rc::downgrade(&tab);
    cad.connect_clicked(move |_| {
        if let Some(tab) = weak.upgrade() {
            tab.send_ctrl_alt_del();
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

    // Connect once the tab has a size, so the desktop can match it.
    let weak = Rc::downgrade(&tab);
    glib::idle_add_local_once(move || {
        if let Some(tab) = weak.upgrade() {
            tab.connect();
        }
    });
}

/// Asks about RDP server certificates with a dialog.
struct DialogCertVerifier(Prompter);

#[async_trait]
impl CertVerifier for DialogCertVerifier {
    async fn confirm_cert(&self, info: &CertInfo) -> bool {
        let esc = |s: &str| glib::markup_escape_text(s).to_string();
        let host = esc(&info.host);
        let subject = if info.subject.is_empty() {
            String::new()
        } else {
            format!("Certificate subject: <tt>{}</tt>\n", esc(&info.subject))
        };
        let (heading, body, accept, destructive) = match &info.previous {
            None => (
                "Unknown Certificate",
                format!(
                    "CorrosionShell has not connected to <b>{host}</b> before. RDP servers \
                     usually use a self-signed certificate, so it cannot be checked \
                     automatically.\n\n{subject}SHA-256 fingerprint:\n<tt>{fp}</tt>\n\n\
                     Only continue if you trust this network or the fingerprint matches the \
                     server's certificate.",
                    fp = esc(&info.fingerprint),
                ),
                "_Trust and Connect",
                false,
            ),
            Some(old) => (
                "Certificate Changed",
                format!(
                    "<b>{host}</b> presents a different certificate than last time. Windows \
                     renews its self-signed RDP certificate every few months, but this can \
                     also mean someone is intercepting the connection.\n\n{subject}\
                     New fingerprint:\n<tt>{fp}</tt>\n\nPrevious fingerprint:\n<tt>{old}</tt>",
                    fp = esc(&info.fingerprint),
                    old = esc(old),
                ),
                "_Trust New Certificate",
                true,
            ),
        };
        self.0
            .confirm(ConfirmRequest {
                heading: heading.into(),
                body_markup: body,
                accept: accept.into(),
                destructive,
            })
            .await
    }
}

fn known_certs_path() -> PathBuf {
    corrosion_store::ProfileStore::default_path()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("rdp_known_certs")))
        .unwrap_or_else(|| std::env::temp_dir().join("corrosionshell_rdp_known_certs"))
}

/// Desktop size for a tab of `w`×`h` pixels: a multiple of 4 wide, within
/// what servers accept.
fn desktop_size(w: i32, h: i32) -> (u16, u16) {
    let w = (w.clamp(640, 8192) / 4 * 4) as u16;
    let h = h.clamp(480, 8192) as u16;
    (w, h)
}

impl RdpTab {
    fn connect(self: &Rc<Self>) {
        if self.login_task.borrow().is_some() {
            return;
        }
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        self.banner.set_revealed(false);
        self.page.set_loading(true);
        self.page.set_needs_attention(false);
        self.show_status(&format!("Connecting to {}…", self.profile.host), None);

        // Fill the tab, in device pixels so HiDPI screens stay sharp.
        let scale = self.stack.scale_factor().max(1);
        let (w, h) = (self.stack.width(), self.stack.height());
        let (width, height) = if w > 0 && h > 0 {
            desktop_size(w * scale, h * scale)
        } else {
            (1280, 800)
        };

        let prompter = Prompter::new(&self.stack);
        let profile = self.profile.clone();
        let typed = self.initial_secret.take();
        let (done_tx, done_rx) = async_channel::bounded(1);
        let task = crate::runtime().spawn(async move {
            let r = rdp_login(profile, typed, prompter, width, height).await;
            let _ = done_tx.send(r).await;
        });
        self.login_task.replace(Some(task.abort_handle()));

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
                Ok(session) => tab.attach(generation, session),
                Err(e) => tab.failed(&e),
            }
        });
    }

    fn attach(self: &Rc<Self>, generation: u64, mut session: RdpSession) {
        self.desktop.set((session.width, session.height));
        self.size_label.set_text(&format!(
            "{} · {}×{}",
            self.profile.host, session.width, session.height
        ));
        let mut frames = session.frames.clone();
        let mut closed = std::mem::replace(
            &mut session.closed,
            tokio::sync::mpsc::unbounded_channel().1,
        );
        self.session.replace(Some(session));
        self.show_status("Waiting for the desktop…", None);

        // Show each new picture.
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while frames.changed().await.is_ok() {
                let frame = frames.borrow_and_update().clone();
                let Some(tab) = weak.upgrade() else { return };
                if tab.generation.get() != generation {
                    return;
                }
                if let Some(frame) = frame {
                    tab.show_frame(&frame);
                }
            }
        });

        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let reason = closed.recv().await;
            let Some(tab) = weak.upgrade() else { return };
            if tab.generation.get() != generation {
                return;
            }
            tab.session.replace(None);
            tab.picture.set_paintable(None::<&gdk::Paintable>);
            let (title, detail) = match reason {
                Some(Closed::Graceful(why)) => ("Disconnected".to_owned(), Some(why)),
                Some(Closed::Error(e)) => ("Connection lost".to_owned(), Some(e)),
                None => ("Disconnected".to_owned(), None),
            };
            tab.show_status(&title, detail.as_deref());
            tab.show_banner(&format!("{title} from {}", tab.profile.host), "_Reconnect");
            tab.page.set_needs_attention(true);
        });
    }

    fn show_frame(&self, frame: &Frame) {
        let bytes = glib::Bytes::from(&frame.data[..]);
        let texture = gdk::MemoryTexture::new(
            frame.width.into(),
            frame.height.into(),
            gdk::MemoryFormat::R8g8b8x8,
            &bytes,
            usize::from(frame.width) * 4,
        );
        self.picture.set_paintable(Some(&texture));
        if self.stack.visible_child_name().as_deref() != Some("desktop") {
            self.stack.set_visible_child_name("desktop");
            self.picture.grab_focus();
        }
    }

    fn show_status(&self, title: &str, detail: Option<&str>) {
        self.status.set_title(title);
        self.status
            .set_description(detail.map(glib::markup_escape_text).as_deref());
        self.stack.set_visible_child_name("status");
    }

    fn show_banner(&self, title: &str, button: &str) {
        self.banner.set_title(&glib::markup_escape_text(title));
        self.banner.set_button_label(Some(button));
        self.banner.set_revealed(true);
    }

    fn failed(&self, e: &Error) {
        let (title, button) = match e {
            Error::Cancelled => ("Not connected", "_Connect"),
            Error::AuthFailed => ("Login failed", "_Retry"),
            Error::HostKeyRejected { .. } => ("Certificate not trusted", "_Retry"),
            _ => ("Connection failed", "_Retry"),
        };
        let detail = match e {
            Error::Cancelled | Error::HostKeyRejected { .. } => None,
            other => Some(login::tilde(&other.to_string())),
        };
        self.show_status(title, detail.as_deref());
        self.show_banner(title, button);
        self.page.set_needs_attention(true);
    }

    fn send(&self, input: Input) {
        if let Some(s) = self.session.borrow().as_ref() {
            s.send(input);
        }
    }

    fn send_ctrl_alt_del(&self) {
        const CTRL: u16 = 0x1D;
        const ALT: u16 = 0x38;
        const DEL: u16 = 0xE053;
        for sc in [CTRL, ALT, DEL] {
            self.send(Input::Key {
                scancode: sc,
                pressed: true,
            });
        }
        for sc in [DEL, ALT, CTRL] {
            self.send(Input::Key {
                scancode: sc,
                pressed: false,
            });
        }
        self.picture.grab_focus();
    }

    /// Widget coordinates to desktop pixels, accounting for the scaling
    /// and letterboxing of the picture.
    fn to_desktop(&self, x: f64, y: f64) -> Option<(u16, u16)> {
        let (dw, dh) = self.desktop.get();
        let (ww, wh) = (self.picture.width() as f64, self.picture.height() as f64);
        if dw == 0 || dh == 0 || ww <= 0.0 || wh <= 0.0 {
            return None;
        }
        let scale = (ww / dw as f64).min(wh / dh as f64);
        let (ox, oy) = (
            (ww - dw as f64 * scale) / 2.0,
            (wh - dh as f64 * scale) / 2.0,
        );
        let px = ((x - ox) / scale).clamp(0.0, (dw - 1) as f64);
        let py = ((y - oy) / scale).clamp(0.0, (dh - 1) as f64);
        Some((px as u16, py as u16))
    }

    fn install_input(self: &Rc<Self>) {
        let pic = &self.picture;

        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        motion.connect_motion(move |_, x, y| {
            if let Some(tab) = weak.upgrade()
                && let Some((x, y)) = tab.to_desktop(x, y)
            {
                tab.send(Input::MouseMove { x, y });
            }
        });
        pic.add_controller(motion);

        let click = gtk::GestureClick::builder().button(0).build();
        let weak = Rc::downgrade(self);
        click.connect_pressed(move |g, _, x, y| {
            let Some(tab) = weak.upgrade() else { return };
            tab.picture.grab_focus();
            if let Some((x, y)) = tab.to_desktop(x, y) {
                tab.send(Input::MouseMove { x, y });
            }
            if let Some(button) = MouseButton::from_native_button(g.current_button() as u16) {
                tab.send(Input::MouseButton {
                    button,
                    pressed: true,
                });
            }
        });
        let weak = Rc::downgrade(self);
        click.connect_released(move |g, _, _, _| {
            let Some(tab) = weak.upgrade() else { return };
            if let Some(button) = MouseButton::from_native_button(g.current_button() as u16) {
                tab.send(Input::MouseButton {
                    button,
                    pressed: false,
                });
            }
        });
        pic.add_controller(click);

        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
        let weak = Rc::downgrade(self);
        scroll.connect_scroll(move |_, dx, dy| {
            let Some(tab) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            // GTK: positive dy scrolls down; Windows: positive is up.
            let units = |d: f64| (-d * 120.0).round().clamp(-32768.0, 32767.0) as i16;
            if dy != 0.0 {
                tab.send(Input::Wheel {
                    vertical: true,
                    units: units(dy),
                });
            }
            if dx != 0.0 {
                tab.send(Input::Wheel {
                    vertical: false,
                    units: -units(dx),
                });
            }
            glib::Propagation::Stop
        });
        pic.add_controller(scroll);

        // Capture phase, so Tab, F10, Alt etc. go to the server rather
        // than moving focus or opening menus here.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, _, keycode, _| {
            let Some(tab) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            match corrosion_rdp::scancode_from_xkb(keycode) {
                Some(scancode) if tab.session.borrow().is_some() => {
                    tab.send(Input::Key {
                        scancode,
                        pressed: true,
                    });
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        let weak = Rc::downgrade(self);
        keys.connect_key_released(move |_, _, keycode, _| {
            if let Some(tab) = weak.upgrade()
                && let Some(scancode) = corrosion_rdp::scancode_from_xkb(keycode)
            {
                tab.send(Input::Key {
                    scancode,
                    pressed: false,
                });
            }
        });
        pic.add_controller(keys);

        // Leaving the tab with keys held would leave them stuck remotely.
        let focus = gtk::EventControllerFocus::new();
        let weak = Rc::downgrade(self);
        focus.connect_leave(move |_| {
            if let Some(tab) = weak.upgrade() {
                tab.send(Input::ReleaseAll);
            }
        });
        pic.add_controller(focus);
    }

    fn drop_session(&self) {
        // Dropping the handle ends the session politely.
        self.session.replace(None);
        self.generation.set(self.generation.get() + 1);
    }

    fn shutdown(&self) {
        if let Some(task) = self.login_task.take() {
            task.abort();
        }
        self.drop_session();
    }
}

/// Log in. Password order: typed in the connection dialog, keyring, then
/// a prompt (three tries).
async fn rdp_login(
    profile: SessionProfile,
    typed: Option<String>,
    prompter: Prompter,
    width: u16,
    height: u16,
) -> Result<RdpSession> {
    let verifier: Arc<dyn CertVerifier> = Arc::new(DialogCertVerifier(prompter.clone()));
    let config = |password: String| RdpConfig {
        host: profile.host.trim().to_owned(),
        port: profile.port,
        username: profile.username.trim().to_owned(),
        password,
        width,
        height,
        known_certs: known_certs_path(),
    };
    let target = format!("{}@{}", profile.username.trim(), profile.host);

    let mut error = None;
    let known = match typed.filter(|s| !s.is_empty()) {
        Some(s) => Some(s),
        None => keyring::get(profile.id, SecretKind::Password).await,
    };
    if let Some(pw) = known {
        match corrosion_rdp::connect(config(pw), verifier.clone()).await {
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
        match corrosion_rdp::connect(config(answer.secret.clone()), verifier.clone()).await {
            Ok(session) => {
                if answer.remember {
                    let label = format!("CorrosionShell password for {target}");
                    if !keyring::set(profile.id, SecretKind::Password, &label, &answer.secret).await
                    {
                        tracing::warn!("no keyring: the RDP password was not saved");
                    }
                }
                return Ok(session);
            }
            Err(Error::AuthFailed) => error = Some("Wrong password, try again.".into()),
            Err(e) => return Err(e),
        }
    }
    Err(Error::AuthFailed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(desktop_size(1001, 700), (1000, 700));
        assert_eq!(desktop_size(100, 100), (640, 480));
        assert_eq!(desktop_size(20000, 20000), (8192, 8192));
    }
}
