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
    /// Saved SSH session to connect through first (OpenSSH `ProxyJump`).
    /// That session may itself have a jump host, forming a chain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jump_host: Option<Uuid>,
    /// Show graphical programs started in the SSH shell on this desktop
    /// (X11 forwarding, like `ssh -Y`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub x11_forwarding: bool,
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
            jump_host: None,
            x11_forwarding: false,
        }
    }

    /// The jump hosts to go through to reach this session, outermost
    /// first. `lookup` finds saved sessions by id. Fails on a missing
    /// session, a non-SSH session, a loop, or a chain longer than
    /// [`MAX_JUMPS`].
    pub fn jump_chain<'a>(
        &self,
        lookup: impl Fn(Uuid) -> Option<&'a SessionProfile>,
    ) -> Result<Vec<SessionProfile>, String> {
        let mut chain: Vec<SessionProfile> = Vec::new();
        let mut next = self.jump_host;
        while let Some(id) = next {
            if id == self.id || chain.iter().any(|p| p.id == id) {
                return Err(format!("the jump hosts of “{}” form a loop", self.name));
            }
            if chain.len() == MAX_JUMPS {
                return Err(format!("more than {MAX_JUMPS} jump hosts"));
            }
            let jump = lookup(id).ok_or_else(|| {
                format!(
                    "the jump host of “{}” is no longer a saved session",
                    self.name
                )
            })?;
            if !matches!(jump.protocol, Protocol::Ssh | Protocol::Sftp) {
                return Err(format!("jump host “{}” is not an SSH session", jump.name));
            }
            next = jump.jump_host;
            chain.push(jump.clone());
        }
        chain.reverse();
        Ok(chain)
    }
}

/// Longest jump host chain we follow.
pub const MAX_JUMPS: usize = 8;

#[cfg(test)]
mod jump_tests {
    use super::*;

    fn ssh(name: &str) -> SessionProfile {
        SessionProfile::new(name, Protocol::Ssh, name)
    }

    #[test]
    fn chain_is_outermost_first() {
        let mut bastion = ssh("bastion");
        let mut inner = ssh("inner");
        let mut target = ssh("target");
        inner.jump_host = Some(bastion.id);
        target.jump_host = Some(inner.id);
        let all = [bastion.clone(), inner.clone(), target.clone()];
        let find = |id| all.iter().find(|p| p.id == id);
        let chain = target.jump_chain(find).unwrap();
        let names: Vec<_> = chain.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["bastion", "inner"]);
        assert!(bastion.jump_chain(find).unwrap().is_empty());

        // Loop.
        bastion.jump_host = Some(target.id);
        let all = [bastion.clone(), inner.clone(), target.clone()];
        let find = |id| all.iter().find(|p| p.id == id);
        assert!(target.jump_chain(find).unwrap_err().contains("loop"));

        // Missing.
        target.jump_host = Some(Uuid::new_v4());
        assert!(target.jump_chain(|_| None).is_err());

        // Not SSH.
        let ftp = SessionProfile::new("ftp", Protocol::Ftp, "f");
        inner.jump_host = Some(ftp.id);
        let all = [ftp, inner.clone()];
        let find = |id| all.iter().find(|p| p.id == id);
        assert!(inner.jump_chain(find).unwrap_err().contains("not an SSH"));
    }
}
