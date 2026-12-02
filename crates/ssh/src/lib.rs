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

mod auth;
mod connection;
mod hostkey;
mod sftp;
mod shell;

pub use auth::{
    AuthOutcome, KbdInteractiveResponder, KbdPrompt, KeyLoadError, LoadedKey, load_private_key,
};
pub use connection::{ConnectOptions, ExecOutput, SshConnection, TAG_VAR};
pub use hostkey::{HostKeyInfo, HostKeyStatus, HostKeyVerifier, default_known_hosts};
pub use sftp::SftpFs;
pub use shell::{ShellChannel, ShellEvent};
