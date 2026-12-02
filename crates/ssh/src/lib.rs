//! SSH sessions for CorrosionShell.
//!
//! One [`SshConnection`] is one authenticated TCP connection. A terminal tab
//! opens a [`ShellChannel`] on it, and the file browser opens an
//! [`SftpFs`] on the *same* connection, so a single login drives both.

mod auth;
mod connection;
mod sftp;
mod shell;

pub use auth::Credentials;
pub use connection::{HostKeyPolicy, SshConnection};
pub use sftp::SftpFs;
pub use shell::{ShellChannel, ShellEvent};
