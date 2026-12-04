use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use corrosion_core::{Error, Result};
use russh::client::{self, KeyboardInteractiveAuthResponse};
use russh::keys::{self, PrivateKeyWithHashAlg};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::auth::{AuthOutcome, KbdInteractiveResponder, KbdPrompt, LoadedKey, methods};
use crate::forward::{self, ForwardStats, RemoteForwards};
use crate::hostkey::{self, HostKeyInfo, HostKeyStatus, HostKeyVerifier};
use crate::sftp::SftpFs;
use crate::shell::{ShellChannel, ShellEvent};
use crate::x11::{self, X11Display, X11Forwarding};

/// X11 forwarding state shared with the handler; `None` while off.
type X11Slot = Arc<Mutex<Option<Arc<X11Forwarding>>>>;

/// Where to connect and which `known_hosts` file to trust.
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    pub host: String,
    pub port: u16,
    /// Defaults to `~/.ssh/known_hosts`.
    pub known_hosts: Option<PathBuf>,
    pub connect_timeout: Duration,
}

impl ConnectOptions {
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            known_hosts: None,
            connect_timeout: Duration::from_secs(15),
        }
    }
}

/// Why the handler rejected a key; read back after `connect` fails so the
/// error tells the user what happened.
#[derive(Debug, Clone)]
enum Rejection {
    Changed { fingerprint: String, line: usize },
    Declined,
    Certificate,
}

struct Handler {
    host: String,
    port: u16,
    known_hosts: PathBuf,
    verifier: Arc<dyn HostKeyVerifier>,
    rejection: Arc<Mutex<Option<Rejection>>>,
    /// Active remote forwards, by the port bound on the server.
    remote_forwards: RemoteForwards,
    x11: X11Slot,
}

impl Handler {
    fn reject(&self, r: Rejection) -> bool {
        *self.rejection.lock().unwrap() = Some(r);
        false
    }
}

impl client::Handler for Handler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_key: &keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = match server_key {
            keys::PublicKeyOrCertificate::PublicKey { key, .. } => key,
            keys::PublicKeyOrCertificate::Certificate(_) => {
                // TODO(milestone 2): honour `@cert-authority` lines.
                warn!("host certificates are not supported yet; rejecting");
                return Ok(self.reject(Rejection::Certificate));
            }
        };
        let fingerprint = hostkey::fingerprint(key);
        match hostkey::check(&self.host, self.port, key, &self.known_hosts) {
            HostKeyStatus::Known => {
                debug!("host key for {} is known ({fingerprint})", self.host);
                Ok(true)
            }
            HostKeyStatus::Changed { line } => {
                warn!("HOST KEY CHANGED for {}: {fingerprint}", self.host);
                Ok(self.reject(Rejection::Changed { fingerprint, line }))
            }
            HostKeyStatus::Unknown => {
                let info = HostKeyInfo {
                    host: self.host.clone(),
                    port: self.port,
                    algorithm: key.algorithm().to_string(),
                    fingerprint,
                    known_hosts: self.known_hosts.clone(),
                };
                if !self.verifier.confirm_unknown_key(&info).await {
                    return Ok(self.reject(Rejection::Declined));
                }
                if let Err(e) = hostkey::learn(&self.host, self.port, key, &self.known_hosts) {
                    // Still connect: the user said yes. They will be asked again next time.
                    warn!("could not record host key: {e}");
                }
                Ok(true)
            }
        }
    }

    /// The server opened a channel for one of our remote forwards.
    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<client::Msg>,
        connected_address: &str,
        connected_port: u32,
        originator_address: &str,
        originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        let target = self
            .remote_forwards
            .lock()
            .unwrap()
            .get(&connected_port)
            .cloned();
        let Some((host, port, stats)) = target else {
            warn!(
                "server forwarded {connected_address}:{connected_port}, which we did not ask for"
            );
            reply
                .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        };
        debug!(
            "remote forward {connected_address}:{connected_port} from {originator_address}:{originator_port} -> {host}:{port}"
        );
        reply.accept().await;
        tokio::spawn(forward::bridge_to_local(
            channel.into_stream(),
            host,
            port,
            stats,
        ));
        Ok(())
    }

    /// A remote X11 program connected to the display we asked for.
    async fn server_channel_open_x11(
        &mut self,
        channel: russh::Channel<client::Msg>,
        originator_address: &str,
        originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        let Some(fwd) = self.x11.lock().unwrap().clone() else {
            warn!("server opened an X11 channel, but X11 forwarding is off");
            reply
                .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        };
        reply.accept().await;
        tokio::spawn(x11::serve(
            channel.into_stream(),
            fwd,
            format!("{originator_address}:{originator_port}"),
        ));
        Ok(())
    }
}

/// An SSH connection that can host several channels. After
/// [`connect`](Self::connect) it must be authenticated with one of the
/// `auth_*` methods before opening channels.
pub struct SshConnection {
    handle: client::Handle<Handler>,
    host: String,
    authenticated: bool,
    /// The jump host this connection runs through, kept alive with it.
    via: Option<Arc<SshConnection>>,
    remote_forwards: RemoteForwards,
    x11: X11Slot,
    /// The server turned down the last X11 forwarding request.
    x11_refused: AtomicBool,
}

/// A TCP connection carried over SSH (a `direct-tcpip` channel).
pub type TcpChannel = russh::ChannelStream<client::Msg>;

impl SshConnection {
    /// Open the TCP connection, run the key exchange and verify the host key.
    /// Unknown keys are passed to `verifier`; changed keys are always rejected.
    pub async fn connect(
        opts: &ConnectOptions,
        verifier: Arc<dyn HostKeyVerifier>,
    ) -> Result<Self> {
        let host = opts.host.clone();
        let tcp = tokio::time::timeout(
            opts.connect_timeout,
            tokio::net::TcpStream::connect((host.as_str(), opts.port)),
        )
        .await
        .map_err(|_| Error::Connect(format!("timed out connecting to {host}:{}", opts.port)))?
        .map_err(|e| Error::Connect(format!("{host}:{}: {e}", opts.port)))?;
        let _ = tcp.set_nodelay(true);
        Self::handshake(opts, verifier, tcp, None).await
    }

    /// Like [`connect`](Self::connect), but reach the server through the
    /// already authenticated `jump` connection (OpenSSH `ProxyJump`). The
    /// host key is still checked against `opts.host`, end to end. `jump`
    /// stays open for as long as the new connection does.
    pub async fn connect_via(
        opts: &ConnectOptions,
        verifier: Arc<dyn HostKeyVerifier>,
        jump: Arc<SshConnection>,
    ) -> Result<Self> {
        let host = opts.host.clone();
        let stream = tokio::time::timeout(
            opts.connect_timeout,
            jump.open_direct_tcpip(&host, opts.port, "127.0.0.1", 0),
        )
        .await
        .map_err(|_| {
            Error::Connect(format!(
                "timed out reaching {host}:{} through {}",
                opts.port, jump.host
            ))
        })?
        .map_err(|e| {
            Error::Connect(format!(
                "jump host {} could not reach {host}:{}: {e}",
                jump.host, opts.port
            ))
        })?;
        Self::handshake(opts, verifier, stream, Some(jump)).await
    }

    async fn handshake<S>(
        opts: &ConnectOptions,
        verifier: Arc<dyn HostKeyVerifier>,
        stream: S,
        via: Option<Arc<SshConnection>>,
    ) -> Result<Self>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let config = Arc::new(client::Config {
            inactivity_timeout: None,
            keepalive_interval: Some(Duration::from_secs(30)),
            keepalive_max: 3,
            ..Default::default()
        });
        let known_hosts = opts
            .known_hosts
            .clone()
            .or_else(hostkey::default_known_hosts)
            .ok_or_else(|| Error::Connect("no home directory for known_hosts".into()))?;
        let rejection = Arc::new(Mutex::new(None));
        let remote_forwards = RemoteForwards::default();
        let x11 = X11Slot::default();
        let handler = Handler {
            host: opts.host.clone(),
            port: opts.port,
            known_hosts: known_hosts.clone(),
            verifier,
            rejection: rejection.clone(),
            remote_forwards: remote_forwards.clone(),
            x11: x11.clone(),
        };

        let host = opts.host.clone();
        let handle = client::connect_stream(config, stream, handler)
            .await
            .map_err(|e| {
                let rejected = rejection.lock().unwrap().take();
                match (e, rejected) {
                    (_, Some(Rejection::Changed { fingerprint, line })) => Error::HostKeyChanged {
                        host: host.clone(),
                        fingerprint,
                        known_hosts: known_hosts.display().to_string(),
                        line,
                    },
                    (_, Some(Rejection::Declined)) => Error::Cancelled,
                    (_, Some(Rejection::Certificate)) | (russh::Error::UnknownKey, None) => {
                        Error::HostKeyRejected { host: host.clone() }
                    }
                    (other, None) => Error::Connect(other.to_string()),
                }
            })?;
        debug!("connected to {host}:{}", opts.port);
        Ok(Self {
            handle,
            host,
            authenticated: false,
            via,
            remote_forwards,
            x11,
            x11_refused: AtomicBool::new(false),
        })
    }

    /// Whether the connection (or a jump host under it) has gone away.
    pub fn is_closed(&self) -> bool {
        self.handle.is_closed() || self.via.as_ref().is_some_and(|v| v.is_closed())
    }

    /// Open a TCP connection to `host:port` from the server (what `ssh -L`
    /// and `ssh -D` do for each client). `originator` is reported to the
    /// server as the connecting client.
    pub async fn open_direct_tcpip(
        &self,
        host: &str,
        port: u16,
        originator_addr: &str,
        originator_port: u16,
    ) -> Result<TcpChannel> {
        self.ensure_authenticated()?;
        let channel = self
            .handle
            .channel_open_direct_tcpip(host, port.into(), originator_addr, originator_port.into())
            .await
            .map_err(proto)?;
        Ok(channel.into_stream())
    }

    /// Ask the server to listen on `bind_host:bind_port` and send each
    /// connection back to us, to be passed on to `target_host:target_port`
    /// (`ssh -R`). Port 0 lets the server choose. Returns the bound port.
    pub async fn request_remote_forward(
        &self,
        bind_host: &str,
        bind_port: u16,
        target_host: &str,
        target_port: u16,
        stats: Arc<ForwardStats>,
    ) -> Result<u16> {
        self.ensure_authenticated()?;
        let bound = self
            .handle
            .tcpip_forward(bind_host, bind_port.into())
            .await
            .map_err(|e| match e {
                russh::Error::RequestDenied => Error::Protocol(format!(
                    "the server refused to listen on {bind_host}:{bind_port} (in use, privileged, or AllowTcpForwarding is off)"
                )),
                other => proto(other),
            })?;
        // Servers reply with the port only when we asked for port 0.
        let bound = if bind_port == 0 {
            bound
        } else {
            bind_port.into()
        };
        self.remote_forwards
            .lock()
            .unwrap()
            .insert(bound, (target_host.to_owned(), target_port, stats));
        u16::try_from(bound).map_err(|_| Error::Protocol(format!("server bound port {bound}")))
    }

    /// Stop a forward set up with [`request_remote_forward`](Self::request_remote_forward).
    pub async fn cancel_remote_forward(&self, bind_host: &str, bound_port: u16) -> Result<()> {
        self.remote_forwards
            .lock()
            .unwrap()
            .remove(&u32::from(bound_port));
        self.handle
            .cancel_tcpip_forward(bind_host, bound_port.into())
            .await
            .map_err(proto)
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn is_authenticated(&self) -> bool {
        self.authenticated
    }

    fn record(&mut self, outcome: AuthOutcome) -> AuthOutcome {
        self.authenticated |= outcome.success();
        outcome
    }

    /// `none` auth. Mostly useful to learn which methods the server offers.
    pub async fn auth_none(&mut self, user: &str) -> Result<AuthOutcome> {
        let r = self.handle.authenticate_none(user).await.map_err(proto)?;
        Ok(self.record(AuthOutcome::from_russh(r)))
    }

    pub async fn auth_password(&mut self, user: &str, password: &str) -> Result<AuthOutcome> {
        let r = self
            .handle
            .authenticate_password(user, password)
            .await
            .map_err(proto)?;
        Ok(self.record(AuthOutcome::from_russh(r)))
    }

    pub async fn auth_key(&mut self, user: &str, key: &LoadedKey) -> Result<AuthOutcome> {
        let hash = self
            .handle
            .best_supported_rsa_hash()
            .await
            .map_err(proto)?
            .flatten();
        let r = self
            .handle
            .authenticate_publickey(user, PrivateKeyWithHashAlg::new(key.key.clone(), hash))
            .await
            .map_err(proto)?;
        Ok(self.record(AuthOutcome::from_russh(r)))
    }

    /// Try every identity held by the ssh-agent at `$SSH_AUTH_SOCK`.
    pub async fn auth_agent(&mut self, user: &str) -> Result<AuthOutcome> {
        let mut agent = keys::agent::client::AgentClient::connect_env()
            .await
            .map_err(|e| Error::Connect(format!("cannot reach ssh-agent: {e}")))?;
        let identities = agent
            .request_identities()
            .await
            .map_err(|e| Error::Protocol(format!("ssh-agent: {e}")))?;
        if identities.is_empty() {
            return Err(Error::Protocol("ssh-agent holds no keys".into()));
        }
        let hash = self
            .handle
            .best_supported_rsa_hash()
            .await
            .map_err(proto)?
            .flatten();
        let mut last = AuthOutcome::Failure {
            remaining: Vec::new(),
            partial: false,
        };
        for id in identities {
            let keys::agent::AgentIdentity::PublicKey { key, comment } = id else {
                continue;
            };
            debug!("trying agent key {comment}");
            match self
                .handle
                .authenticate_publickey_with(user, key, hash, &mut agent)
                .await
            {
                Ok(r) => {
                    last = AuthOutcome::from_russh(r);
                    if last.success() {
                        break;
                    }
                }
                Err(e) => warn!("agent key {comment} failed: {e}"),
            }
        }
        Ok(self.record(last))
    }

    /// Run keyboard-interactive auth, asking `responder` for each round.
    /// Returns [`Error::Cancelled`] if the responder gives up.
    pub async fn auth_keyboard_interactive(
        &mut self,
        user: &str,
        responder: &dyn KbdInteractiveResponder,
    ) -> Result<AuthOutcome> {
        let mut reply = self
            .handle
            .authenticate_keyboard_interactive_start(user, None)
            .await
            .map_err(proto)?;
        loop {
            match reply {
                KeyboardInteractiveAuthResponse::Success => {
                    return Ok(self.record(AuthOutcome::Success));
                }
                KeyboardInteractiveAuthResponse::Failure {
                    remaining_methods,
                    partial_success,
                } => {
                    return Ok(AuthOutcome::Failure {
                        remaining: methods(&remaining_methods),
                        partial: partial_success,
                    });
                }
                KeyboardInteractiveAuthResponse::InfoRequest {
                    name,
                    instructions,
                    prompts,
                } => {
                    let answers = if prompts.is_empty() {
                        // Servers may send empty rounds; just acknowledge.
                        Vec::new()
                    } else {
                        let prompts: Vec<KbdPrompt> = prompts
                            .into_iter()
                            .map(|p| KbdPrompt {
                                prompt: p.prompt,
                                echo: p.echo,
                            })
                            .collect();
                        responder
                            .respond(&name, &instructions, &prompts)
                            .await
                            .ok_or(Error::Cancelled)?
                    };
                    reply = self
                        .handle
                        .authenticate_keyboard_interactive_respond(answers)
                        .await
                        .map_err(proto)?;
                }
            }
        }
    }

    fn ensure_authenticated(&self) -> Result<()> {
        if self.authenticated {
            Ok(())
        } else {
            Err(Error::AuthFailed)
        }
    }

    /// Open an interactive shell with a PTY of the given size.
    pub async fn open_shell(
        &self,
        cols: u32,
        rows: u32,
    ) -> Result<(ShellChannel, mpsc::UnboundedReceiver<ShellEvent>)> {
        self.ensure_authenticated()?;
        let mut channel = self.handle.channel_open_session().await.map_err(proto)?;
        self.request_x11(&mut channel).await;
        channel
            .request_pty(true, "xterm-256color", cols, rows, 0, 0, &[])
            .await
            .map_err(proto)?;
        channel.request_shell(true).await.map_err(proto)?;
        Ok(ShellChannel::spawn(channel))
    }

    /// Like [`open_shell`](Self::open_shell), but also asks the server to set
    /// `LC_CORROSIONSHELL_TAB=<tag>` in the shell's environment so that
    /// [`shell_cwd`](Self::shell_cwd) can find the shell later. Most OpenSSH
    /// servers accept `LC_*` variables (`AcceptEnv LANG LC_*`); if this one
    /// does not, the shell still opens and `shell_cwd` returns `None`.
    pub async fn open_tagged_shell(
        &self,
        cols: u32,
        rows: u32,
        tag: &str,
    ) -> Result<(ShellChannel, mpsc::UnboundedReceiver<ShellEvent>)> {
        self.ensure_authenticated()?;
        let mut channel = self.handle.channel_open_session().await.map_err(proto)?;
        // No reply wanted: a refusal is not an error.
        let _ = channel.set_env(false, TAG_VAR, tag).await;
        self.request_x11(&mut channel).await;
        channel
            .request_pty(true, "xterm-256color", cols, rows, 0, 0, &[])
            .await
            .map_err(proto)?;
        channel.request_shell(true).await.map_err(proto)?;
        Ok(ShellChannel::spawn(channel))
    }

    /// Forward X11 programs started from shells opened after this call to
    /// `display` (OpenSSH `ForwardX11Trusted`). The server only sees a
    /// random cookie; the display's real cookie, if it has one, is read from
    /// its Xauthority file now and stays local. Check
    /// [`x11_refused`](Self::x11_refused) after opening a shell to learn
    /// whether the server agreed.
    pub fn enable_x11_forwarding(&self, display: X11Display) -> Result<()> {
        let fake = x11::fake_cookie()?;
        let real = display.cookie();
        if real.is_none() {
            let name = &display.name;
            debug!("no X11 cookie for {name}; connecting without one");
        }
        *self.x11.lock().unwrap() = Some(Arc::new(X11Forwarding {
            display,
            fake,
            real,
        }));
        Ok(())
    }

    /// Stop asking for X11 forwarding on new shells. Programs already
    /// connected keep running; new ones on old shells are turned away.
    pub fn disable_x11_forwarding(&self) {
        *self.x11.lock().unwrap() = None;
    }

    /// Whether the server refused X11 forwarding for the last shell
    /// (`X11Forwarding no`, or `xauth` missing on the server).
    pub fn x11_refused(&self) -> bool {
        self.x11_refused.load(Ordering::Relaxed)
    }

    /// Ask for X11 forwarding on a fresh session channel, if enabled, and
    /// wait for the answer so it is not mistaken for the PTY's.
    async fn request_x11(&self, channel: &mut russh::Channel<client::Msg>) {
        let Some(fwd) = self.x11.lock().unwrap().clone() else {
            return;
        };
        let cookie = x11::hex(&fwd.fake);
        let screen = fwd.display.screen;
        let asked = channel
            .request_x11(true, false, x11::MIT_COOKIE, cookie, screen)
            .await
            .is_ok();
        let accepted = asked
            && tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match channel.wait().await {
                        Some(russh::ChannelMsg::Success) => return true,
                        Some(russh::ChannelMsg::Failure) | None => return false,
                        Some(_) => {}
                    }
                }
            })
            .await
            .unwrap_or(false);
        if !accepted {
            warn!("{} refused X11 forwarding", self.host);
        }
        self.x11_refused.store(!accepted, Ordering::Relaxed);
    }

    /// Run `command` on a separate channel and collect its output.
    pub async fn exec(&self, command: &str) -> Result<ExecOutput> {
        self.ensure_authenticated()?;
        let mut channel = self.handle.channel_open_session().await.map_err(proto)?;
        channel.exec(true, command).await.map_err(proto)?;
        let mut out = ExecOutput::default();
        while let Some(msg) = channel.wait().await {
            match msg {
                russh::ChannelMsg::Data { data } => out.stdout.extend_from_slice(&data),
                russh::ChannelMsg::ExtendedData { data, .. } => out.stderr.extend_from_slice(&data),
                russh::ChannelMsg::ExitStatus { exit_status } => out.status = Some(exit_status),
                russh::ChannelMsg::Close => break,
                _ => {}
            }
        }
        Ok(out)
    }

    /// Current directory of the shell opened with
    /// [`open_tagged_shell`](Self::open_tagged_shell) under `tag`.
    ///
    /// Looks through `/proc` on the server for the foreground process of the
    /// tagged shell, so it only works on Linux servers that accepted the
    /// tag. Returns `Ok(None)` when the directory cannot be determined.
    pub async fn shell_cwd(&self, tag: &str) -> Result<Option<String>> {
        if !tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(Error::Protocol("invalid shell tag".into()));
        }
        let out = self.exec(&shell_cwd_command(tag)).await?;
        let text = String::from_utf8_lossy(&out.stdout);
        Ok(text
            .lines()
            .map(str::trim_end)
            .find(|l| l.starts_with('/'))
            .map(str::to_owned))
    }

    /// Open the SFTP subsystem for the file browser.
    pub async fn open_sftp(&self) -> Result<SftpFs> {
        self.ensure_authenticated()?;
        let channel = self.handle.channel_open_session().await.map_err(proto)?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(proto)?;
        SftpFs::new(channel.into_stream()).await
    }

    /// Close the connection, and any jump hosts it runs through.
    pub async fn disconnect(&self) -> Result<()> {
        let result = self
            .handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await
            .map_err(proto);
        if let Some(via) = &self.via {
            let _ = Box::pin(via.disconnect()).await;
        }
        result
    }
}

/// Environment variable used to find a tab's shell on the server.
pub const TAG_VAR: &str = "LC_CORROSIONSHELL_TAB";

/// Output of [`SshConnection::exec`].
#[derive(Debug, Default, Clone)]
pub struct ExecOutput {
    pub status: Option<u32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// POSIX `sh` script printing the cwd of the tagged shell's foreground
/// process (the shell itself at a prompt, or the program it runs). Field 3
/// of `/proc/PID/stat` after the command name is the process group and
/// field 6 the terminal's foreground group. Wrapped in `sh -c` because the
/// login shell may not be POSIX (fish, nushell), and written without single
/// quotes so it can sit inside them.
fn shell_cwd_command(tag: &str) -> String {
    let script = format!(
        r#"for d in /proc/[0-9]*; do grep -qaF "{TAG_VAR}={tag}" "$d/environ" 2>/dev/null || continue; s=$(cat "$d/stat" 2>/dev/null) || continue; s=${{s##*) }}; set -- $s; [ "$3" = "$6" ] && readlink "$d/cwd"; done; true"#
    );
    format!("sh -c '{script}'")
}

fn proto(e: russh::Error) -> Error {
    Error::Protocol(e.to_string())
}
