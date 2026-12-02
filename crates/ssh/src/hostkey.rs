//! Host key verification against an OpenSSH `known_hosts` file.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use russh::keys::{self, HashAlg, PublicKey};

/// What the user is shown when a server's key is not in `known_hosts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKeyInfo {
    pub host: String,
    pub port: u16,
    /// Key algorithm, e.g. `ssh-ed25519`.
    pub algorithm: String,
    /// OpenSSH style fingerprint, e.g. `SHA256:abc...`.
    pub fingerprint: String,
    /// The file the key will be recorded in if the user accepts it.
    pub known_hosts: PathBuf,
}

/// Result of looking a server key up in `known_hosts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyStatus {
    /// Recorded and matching.
    Known,
    /// No key of this type is recorded for the host.
    Unknown,
    /// A key of the same type is recorded but it differs.
    Changed { line: usize },
}

/// Asks the user whether to trust an unknown host key. Implemented by the
/// GUI (a dialog) and by tests.
#[async_trait]
pub trait HostKeyVerifier: Send + Sync {
    /// Return `true` to trust the key and record it in `known_hosts`.
    async fn confirm_unknown_key(&self, info: &HostKeyInfo) -> bool;
}

/// The user's `~/.ssh/known_hosts`, shared with OpenSSH.
pub fn default_known_hosts() -> Option<PathBuf> {
    std::env::home_dir().map(|h| h.join(".ssh").join("known_hosts"))
}

pub(crate) fn fingerprint(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

pub(crate) fn check(host: &str, port: u16, key: &PublicKey, path: &Path) -> HostKeyStatus {
    if !path.exists() {
        return HostKeyStatus::Unknown;
    }
    match keys::check_known_hosts_path(host, port, key, path) {
        Ok(true) => HostKeyStatus::Known,
        Ok(false) => HostKeyStatus::Unknown,
        Err(keys::Error::KeyChanged { line }) => HostKeyStatus::Changed { line },
        Err(e) => {
            // An unreadable file is treated as "unknown" so the user is asked,
            // which is the safe direction.
            tracing::warn!("could not read {}: {e}", path.display());
            HostKeyStatus::Unknown
        }
    }
}

pub(crate) fn learn(host: &str, port: u16, key: &PublicKey, path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Match OpenSSH: ~/.ssh is private.
            if dir.ends_with(".ssh") {
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
        }
    }
    // Same format as OpenSSH (unhashed): `host key` or `[host]:port key`.
    let pattern = if port == 22 {
        host.to_owned()
    } else {
        format!("[{host}]:{port}")
    };
    let key = key
        .to_openssh()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let existing = std::fs::read(path).unwrap_or_default();
    let mut line = String::new();
    if existing.last().is_some_and(|b| *b != b'\n') {
        line.push('\n');
    }
    line.push_str(&format!("{pattern} {key}\n"));
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    std::io::Write::write_all(&mut file, line.as_bytes())
}
