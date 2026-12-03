//! SSH sessions for CorrosionShell.
//!
//! One [`SshConnection`] is one authenticated TCP connection. A terminal tab
//! opens a [`ShellChannel`] on it, and the file browser opens an
//! [`SftpFs`] on the *same* connection, so a single login drives both.
//!
//! Connecting is two steps so the UI can retry a password without
//! reconnecting:
//!
//! 1. [`SshConnection::connect`] runs the key exchange and verifies the host
//!    key against `known_hosts`, asking a [`HostKeyVerifier`] about unknown
//!    keys. Changed keys are always rejected.
//! 2. One or more `auth_*` calls (password, key, agent,
//!    keyboard-interactive) until one returns [`AuthOutcome::Success`].
//!
//! [`SshConnection::connect_via`] reaches a server through another
//! connection (a jump host), and the [`forward`](run_local_forward)
//! functions run local, remote and SOCKS port forwards over one.
//! [`SshConnection::enable_x11_forwarding`] shows remote X11 programs on the
//! local display.

mod auth;
mod connection;
mod forward;
mod hostkey;
mod sftp;
mod shell;
mod x11;

pub use auth::{
    AuthOutcome, KbdInteractiveResponder, KbdPrompt, KeyLoadError, LoadedKey, load_private_key,
};
pub use connection::{ConnectOptions, ExecOutput, SshConnection, TAG_VAR, TcpChannel};
pub use forward::{ForwardStats, run_local_forward, run_socks_proxy};
pub use hostkey::{HostKeyInfo, HostKeyStatus, HostKeyVerifier, default_known_hosts};
pub use sftp::SftpFs;
pub use shell::{ShellChannel, ShellEvent};
pub use x11::{X11Display, X11Error, X11Socket};
