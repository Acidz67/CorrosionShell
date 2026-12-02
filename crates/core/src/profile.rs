//! Saved session profiles.
//!
//! A profile holds everything needed to open a session *except* secrets.
//! Passwords and key passphrases live in the system keyring, looked up by
//! the profile's [`SessionProfile::id`].

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    /// Interactive shell, with an SFTP file browser on the same connection.
    Ssh,
    /// File browser only, over SSH.
    Sftp,
    /// Plain FTP.
    Ftp,
    /// FTP over explicit TLS.
    Ftps,
    /// Remote desktop.
    Rdp,
}

impl Protocol {
    pub const fn default_port(self) -> u16 {
        match self {
            Protocol::Ssh | Protocol::Sftp => 22,
            Protocol::Ftp | Protocol::Ftps => 21,
            Protocol::Rdp => 3389,
        }
    }

    /// Whether sessions of this protocol get a remote file browser.
    pub const fn has_file_browser(self) -> bool {
        !matches!(self, Protocol::Rdp)
    }

    /// Whether sessions of this protocol get a terminal.
    pub const fn has_terminal(self) -> bool {
        matches!(self, Protocol::Ssh)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthMethod {
    /// Password stored in the keyring (or prompted if absent).
    Password,
    /// OpenSSH / PEM private key on disk. The passphrase, if any, is stored
    /// in the keyring.
    PublicKey { key_path: PathBuf },
    /// Keys held by a running ssh-agent.
    Agent,
    /// Server-driven prompts (OTP, 2FA).
    KeyboardInteractive,
    /// Anonymous FTP, or SSH `none` auth.
    Anonymous,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionProfile {
    pub id: Uuid,
    pub name: String,
    /// Folder in the session sidebar, e.g. "Work/Prod".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthMethod,
    /// Directory the file browser opens in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_dir: Option<String>,
}

impl SessionProfile {
    pub fn new(name: impl Into<String>, protocol: Protocol, host: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            group: None,
            protocol,
            host: host.into(),
            port: protocol.default_port(),
            username: String::new(),
            auth: AuthMethod::Password,
            initial_dir: None,
        }
    }
}
