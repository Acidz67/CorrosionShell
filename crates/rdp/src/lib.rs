//! RDP sessions for CorrosionShell, built on IronRDP.
//!
//! [`connect`] runs the whole connection sequence: TCP, TLS (with the
//! server certificate checked trust-on-first-use, see [`CertVerifier`]),
//! Network Level Authentication (CredSSP with NTLM), then the RDP
//! handshake. It then spawns the session loop on the current tokio
//! runtime and returns an [`RdpSession`] handle.
//!
//! The session loop decodes the server's screen updates into a frame
//! buffer and publishes a copy at most every [`FRAME_INTERVAL`] while it
//! changes, so a GUI can show the latest picture without being flooded.
//! Mouse and keyboard input goes the other way through [`RdpSession::send`].

mod keymap;
mod tls;

use std::sync::Arc;
use std::time::Duration;

use corrosion_core::{Error, Result};
use ironrdp_connector::connection_activation::ConnectionActivationState;
use ironrdp_connector::sspi::generator::NetworkRequest;
use ironrdp_connector::{
    BitmapConfig, ConnectionOutcome, ConnectionResult, ConnectorError, ConnectorErrorExt as _,
    ConnectorErrorKind, Credentials, DesktopSize, ServerName,
};
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_input::{MousePosition, Operation, Scancode, WheelRotations};
use ironrdp_pdu::gcc::{ConnectionType, KeyboardType};
use ironrdp_pdu::rdp::capability_sets::{MajorPlatformType, RailSupportLevel};
use ironrdp_pdu::rdp::client_info::{PerformanceFlags, TimezoneInfo};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use ironrdp_tokio::{Framed, FramedWrite as _, TokioStream};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

pub use ironrdp_input::MouseButton;
pub use keymap::{scancode_from_evdev, scancode_from_xkb};
pub use tls::{CertInfo, CertVerifier};

/// Shortest time between two published frames (about 30 per second).
pub const FRAME_INTERVAL: Duration = Duration::from_millis(33);

/// Connection settings for one session.
#[derive(Clone)]
pub struct RdpConfig {
    pub host: String,
    pub port: u16,
    /// User name, optionally as `DOMAIN\user` or `user@domain`.
    pub username: String,
    pub password: String,
    /// Requested desktop size; the server may pick another.
    pub width: u16,
    pub height: u16,
    /// File recording trusted server certificates.
    pub known_certs: std::path::PathBuf,
}

impl std::fmt::Debug for RdpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RdpConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// Split `DOMAIN\user` or `user@domain` into user and domain.
pub fn split_domain(username: &str) -> (String, Option<String>) {
    if let Some((domain, user)) = username.split_once('\\') {
        return (
            user.to_owned(),
            Some(domain.to_owned()).filter(|d| !d.is_empty()),
        );
    }
    // `user@domain` is passed whole: CredSSP accepts UPNs as they are.
    (username.to_owned(), None)
}

/// One picture of the remote desktop: tightly packed 8-bit RGBX rows.
pub struct Frame {
    pub width: u16,
    pub height: u16,
    pub data: Vec<u8>,
}

/// Input for the remote desktop. Coordinates are desktop pixels.
#[derive(Debug, Clone)]
pub enum Input {
    MouseMove {
        x: u16,
        y: u16,
    },
    MouseButton {
        button: MouseButton,
        pressed: bool,
    },
    /// `units` follow the Windows convention: 120 per wheel notch, positive
    /// for up (vertical) or right (horizontal).
    Wheel {
        vertical: bool,
        units: i16,
    },
    /// Scan code from [`scancode_from_xkb`].
    Key {
        scancode: u16,
        pressed: bool,
    },
    /// Release every pressed key and button (e.g. when focus is lost).
    ReleaseAll,
}

/// Why the session ended.
#[derive(Debug, Clone)]
pub enum Closed {
    /// The user or the server ended it normally.
    Graceful(String),
    /// The connection failed.
    Error(String),
}

/// Handle to a running session. Dropping it disconnects.
pub struct RdpSession {
    input: mpsc::UnboundedSender<Command>,
    /// Latest picture; `None` until the first update.
    pub frames: watch::Receiver<Option<Arc<Frame>>>,
    /// Resolves once when the session ends.
    pub closed: mpsc::UnboundedReceiver<Closed>,
    pub width: u16,
    pub height: u16,
}

enum Command {
    Input(Input),
    Disconnect,
}

impl RdpSession {
    pub fn send(&self, input: Input) {
        let _ = self.input.send(Command::Input(input));
    }

    /// Ask the server to end the session.
    pub fn disconnect(&self) {
        let _ = self.input.send(Command::Disconnect);
    }
}

impl Drop for RdpSession {
    fn drop(&mut self) {
        let _ = self.input.send(Command::Disconnect);
    }
}

type Stream = tokio_rustls::client::TlsStream<TcpStream>;
type RdpFramed = Framed<TokioStream<Stream>>;

/// Kerberos would need network requests (to the KDC); only NTLM is
/// supported, which never makes any.
struct NoNetwork;

impl ironrdp_tokio::NetworkClient for NoNetwork {
    async fn send(
        &mut self,
        _request: &NetworkRequest,
    ) -> ironrdp_connector::ConnectorResult<Vec<u8>> {
        Err(ConnectorError::general(
            "Kerberos is not supported; use NTLM (a local or DOMAIN\\user account)",
        ))
    }
}

fn connector_config(cfg: &RdpConfig) -> ironrdp_connector::Config {
    let (username, domain) = split_domain(&cfg.username);
    let hostname = std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "corrosionshell".into());
    ironrdp_connector::Config {
        desktop_size: DesktopSize {
            width: cfg.width,
            height: cfg.height,
        },
        monitor_layout: None,
        desktop_scale_factor: 0,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        // Prefer NLA; allow TLS-only too, which xrdp and older servers need.
        // The server picks; Windows picks NLA when it is enabled there.
        enable_tls: true,
        enable_credssp: true,
        enable_standard_rdp_security: false,
        credentials: Credentials::UsernamePassword {
            username,
            password: cfg.password.clone(),
        },
        domain,
        client_build: 0,
        client_name: hostname,
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        // US English. Scan codes are layout-independent; the server applies
        // the user's own layout setting.
        keyboard_layout: 0x0409,
        connection_type: ConnectionType::Lan,
        ime_file_name: String::new(),
        bitmap: Some(BitmapConfig {
            lossy_compression: true,
            color_depth: 32,
            codecs: ironrdp_pdu::rdp::capability_sets::client_codecs_capabilities(&[])
                .unwrap_or_else(|_| ironrdp_pdu::rdp::capability_sets::BitmapCodecs(Vec::new())),
        }),
        dig_product_id: String::new(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".into(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: RailSupportLevel::empty(),
        platform: MajorPlatformType::UNIX,
        hardware_id: None,
        request_data: None,
        autologon: true,
        enable_audio_playback: false,
        enable_audio_capture: false,
        performance_flags: PerformanceFlags::default(),
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        compression_type: None,
        // The server's pointer is drawn into the frame buffer by IronRDP.
        enable_server_pointer: true,
        pointer_software_rendering: true,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: false,
    }
}

fn map_connector_error(e: ConnectorError) -> Error {
    let text = e.to_string();
    match e.kind() {
        ConnectorErrorKind::Credssp(_) => {
            let lower = text.to_ascii_lowercase();
            if lower.contains("logon") || lower.contains("password") || lower.contains("0x8009030c")
            {
                Error::AuthFailed
            } else {
                Error::Protocol(format!("Network Level Authentication failed: {text}"))
            }
        }
        _ => Error::Protocol(text),
    }
}

/// Connect, authenticate and start the session.
pub async fn connect(cfg: RdpConfig, verifier: Arc<dyn CertVerifier>) -> Result<RdpSession> {
    let host = cfg.host.trim().to_owned();
    let addr = tokio::net::lookup_host((host.as_str(), cfg.port))
        .await?
        .next()
        .ok_or_else(|| Error::Connect(format!("cannot resolve {host}")))?;
    let tcp = tokio::time::timeout(Duration::from_secs(15), TcpStream::connect(addr))
        .await
        .map_err(|_| Error::Connect(format!("{host}:{} did not answer", cfg.port)))?
        .map_err(|e| Error::Connect(e.to_string()))?;
    let client_addr = tcp.local_addr()?;
    tcp.set_nodelay(true)?;

    let config = connector_config(&cfg);
    let mut connector = ironrdp_connector::ClientConnector::new(config.clone(), client_addr);

    // X.224 negotiation happens in the clear, then TLS.
    let mut plain = Framed::<TokioStream<TcpStream>>::new(tcp);
    let should_upgrade = ironrdp_tokio::connect_begin(&mut plain, &mut connector)
        .await
        .map_err(map_connector_error)?;
    let (tcp, leftover) = plain.into_inner();
    if !leftover.is_empty() {
        return Err(Error::Protocol("unexpected data before TLS".into()));
    }
    let (tls, server_public_key, cert) = tls::upgrade(tcp, &host).await?;
    tls::check(&cert, &host, cfg.port, &cfg.known_certs, verifier.as_ref()).await?;
    let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);

    let mut framed: RdpFramed = Framed::new(tls);
    let outcome = ironrdp_tokio::connect_finalize(
        upgraded,
        connector,
        &mut framed,
        &mut NoNetwork,
        ServerName::new(host.clone()),
        server_public_key,
        None,
    )
    .await
    .map_err(map_connector_error)?;
    let result = match outcome {
        ConnectionOutcome::Connected(result) => result,
        ConnectionOutcome::Redirected(_) => {
            return Err(Error::Unsupported("RDP connection broker redirection"));
        }
    };
    info!(
        "RDP session to {host}:{} up at {}x{}",
        cfg.port, result.desktop_size.width, result.desktop_size.height
    );

    let (width, height) = (result.desktop_size.width, result.desktop_size.height);
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let (frame_tx, frame_rx) = watch::channel(None);
    let (closed_tx, closed_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let reason = match run(framed, result, input_rx, frame_tx).await {
            Ok(reason) => Closed::Graceful(reason),
            Err(e) => Closed::Error(e.to_string()),
        };
        debug!("RDP session ended: {reason:?}");
        let _ = closed_tx.send(reason);
    });
    Ok(RdpSession {
        input: input_tx,
        frames: frame_rx,
        closed: closed_rx,
        width,
        height,
    })
}

fn session_err(e: impl std::fmt::Display) -> Error {
    Error::Protocol(e.to_string())
}

fn snapshot(image: &DecodedImage) -> Arc<Frame> {
    Arc::new(Frame {
        width: image.width(),
        height: image.height(),
        data: image.data().to_vec(),
    })
}

/// The active session: returns the reason for a graceful end.
async fn run(
    mut framed: RdpFramed,
    result: ConnectionResult,
    mut input_rx: mpsc::UnboundedReceiver<Command>,
    frame_tx: watch::Sender<Option<Arc<Frame>>>,
) -> Result<String> {
    let io_channel_id = result.io_channel_id;
    let user_channel_id = result.user_channel_id;
    let activation = result.activation_factory;
    let mut image = DecodedImage::new(
        PixelFormat::RgbA32,
        result.desktop_size.width,
        result.desktop_size.height,
    );
    let mut stage: ActiveStage = ActiveStageBuilder {
        static_channels: result.static_channels,
        user_channel_id,
        io_channel_id,
        message_channel_id: result.message_channel_id,
        share_id: result.share_id,
        compression_type: result.compression_type,
        enable_server_pointer: result.enable_server_pointer,
        pointer_software_rendering: result.pointer_software_rendering,
    }
    .build();
    let mut keys = ironrdp_input::Database::new();
    let mut dirty = false;
    let mut tick = tokio::time::interval(FRAME_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        let outputs = tokio::select! {
            pdu = framed.read_pdu() => {
                let (action, payload) = pdu.map_err(|e| match e.kind() {
                    std::io::ErrorKind::UnexpectedEof => Error::Connect("the server closed the connection".into()),
                    _ => Error::Io(e),
                })?;
                stage
                    .process(&mut image, action, &payload, framed.last_read_at())
                    .map_err(session_err)?
            }
            cmd = input_rx.recv() => {
                let ops: Vec<Operation> = match cmd {
                    // Handle dropped: end the session.
                    None | Some(Command::Disconnect) => {
                        if let Ok(outputs) = stage.graceful_shutdown() {
                            for o in outputs {
                                if let ActiveStageOutput::ResponseFrame(f) = o {
                                    let _ = framed.write_all(&f).await;
                                }
                            }
                        }
                        return Ok("disconnected".into());
                    }
                    Some(Command::Input(input)) => match input {
                        Input::MouseMove { x, y } => vec![Operation::MouseMove(MousePosition { x, y })],
                        Input::MouseButton { button, pressed: true } => vec![Operation::MouseButtonPressed(button)],
                        Input::MouseButton { button, pressed: false } => vec![Operation::MouseButtonReleased(button)],
                        Input::Wheel { vertical, units } => vec![Operation::WheelRotations(WheelRotations {
                            is_vertical: vertical,
                            rotation_units: units,
                        })],
                        Input::Key { scancode, pressed } => {
                            let sc = Scancode::from_u16(scancode);
                            vec![if pressed { Operation::KeyPressed(sc) } else { Operation::KeyReleased(sc) }]
                        }
                        Input::ReleaseAll => {
                            let events = keys.release_all();
                            stage.process_fastpath_input(&mut image, &events).map_err(session_err)?;
                            Vec::new()
                        }
                    },
                };
                let events = keys.apply(ops);
                stage.process_fastpath_input(&mut image, &events).map_err(session_err)?
            }
            _ = tick.tick() => {
                if dirty {
                    dirty = false;
                    frame_tx.send_replace(Some(snapshot(&image)));
                }
                continue;
            }
        };

        for output in outputs {
            match output {
                ActiveStageOutput::ResponseFrame(frame) => {
                    if !frame.is_empty() {
                        framed.write_all(&frame).await?;
                    }
                }
                ActiveStageOutput::GraphicsUpdate(_) => dirty = true,
                ActiveStageOutput::Terminate(reason) => return Ok(reason.description()),
                ActiveStageOutput::DeactivateAll => {
                    // Deactivation-Reactivation (e.g. the desktop size
                    // changed): run capabilities exchange again.
                    let mut seq = activation.create();
                    let mut buf = ironrdp_pdu::WriteBuf::new();
                    loop {
                        ironrdp_tokio::single_sequence_step(&mut framed, &mut seq, &mut buf)
                            .await
                            .map_err(map_connector_error)?;
                        if let ConnectionActivationState::Finalized {
                            desktop_size,
                            share_id,
                            static_channel_chunk_size,
                            enable_server_pointer,
                            pointer_software_rendering,
                            ..
                        } = seq.connection_activation_state()
                        {
                            if !stage.reactivate(
                                io_channel_id,
                                user_channel_id,
                                share_id,
                                enable_server_pointer,
                                pointer_software_rendering,
                                static_channel_chunk_size,
                            ) {
                                return Err(Error::Protocol(
                                    "server sent invalid channel settings".into(),
                                ));
                            }
                            if (desktop_size.width, desktop_size.height)
                                != (image.width(), image.height())
                            {
                                image = DecodedImage::new(
                                    PixelFormat::RgbA32,
                                    desktop_size.width,
                                    desktop_size.height,
                                );
                            }
                            dirty = true;
                            break;
                        }
                        if let ConnectionActivationState::Redirected { .. } =
                            seq.connection_activation_state()
                        {
                            return Err(Error::Unsupported("RDP connection broker redirection"));
                        }
                    }
                }
                ActiveStageOutput::ServerRedirection(_) => {
                    return Err(Error::Unsupported("RDP connection broker redirection"));
                }
                other => {
                    debug!("ignoring RDP output {:?}", std::mem::discriminant(&other));
                }
            }
        }
        if stage.take_bitmap_recovery_request() {
            warn!("RDP: a screen update was damaged; it will be fixed by the next redraw");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domains() {
        assert_eq!(
            split_domain(r"CORP\alice"),
            ("alice".to_owned(), Some("CORP".to_owned()))
        );
        assert_eq!(split_domain("alice"), ("alice".to_owned(), None));
        assert_eq!(
            split_domain("alice@corp.example"),
            ("alice@corp.example".to_owned(), None)
        );
        assert_eq!(split_domain(r"\alice"), ("alice".to_owned(), None));
    }

    #[test]
    fn config_debug_hides_password() {
        let c = RdpConfig {
            host: "h".into(),
            port: 3389,
            username: "u".into(),
            password: "hunter2".into(),
            width: 800,
            height: 600,
            known_certs: "/tmp/x".into(),
        };
        assert!(!format!("{c:?}").contains("hunter2"));
        let cc = connector_config(&c);
        assert!(cc.enable_credssp && cc.enable_tls && !cc.enable_standard_rdp_security);
    }
}
