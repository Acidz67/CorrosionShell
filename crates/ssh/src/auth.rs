//! Authentication helpers: private key loading and keyboard-interactive.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use russh::keys::{self, PrivateKey};

/// A decrypted private key, ready to authenticate with. Its `Debug` output
/// never contains key material.
#[derive(Clone)]
pub struct LoadedKey {
    pub(crate) key: Arc<PrivateKey>,
    path: PathBuf,
}

impl LoadedKey {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Key algorithm, e.g. `ssh-ed25519`.
    pub fn algorithm(&self) -> String {
        self.key.algorithm().to_string()
    }
}

impl std::fmt::Debug for LoadedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedKey")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum KeyLoadError {
    #[error("the key is encrypted and needs a passphrase")]
    NeedsPassphrase,
    #[error("wrong passphrase")]
    WrongPassphrase,
    #[error("cannot read {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot load {path}: {message}")]
    Invalid { path: PathBuf, message: String },
}

/// Load an OpenSSH or PEM private key. Call with `None` first; if that
/// returns [`KeyLoadError::NeedsPassphrase`], ask the user and retry.
pub fn load_private_key(path: &Path, passphrase: Option<&str>) -> Result<LoadedKey, KeyLoadError> {
    let text = std::fs::read_to_string(path).map_err(|source| KeyLoadError::Io {
        path: path.to_owned(),
        source,
    })?;
    // Treat an empty passphrase as "none" so an unencrypted key still loads.
    let passphrase = passphrase.filter(|p| !p.is_empty());
    match keys::decode_secret_key(&text, passphrase) {
        Ok(key) => Ok(LoadedKey {
            key: Arc::new(key),
            path: path.to_owned(),
        }),
        Err(keys::Error::KeyIsEncrypted) => Err(if passphrase.is_some() {
            KeyLoadError::WrongPassphrase
        } else {
            KeyLoadError::NeedsPassphrase
        }),
        // With a passphrase, decryption failures surface as assorted
        // crypto/padding/format errors; they all mean "wrong passphrase".
        Err(_) if passphrase.is_some() && looks_encrypted(&text) => {
            Err(KeyLoadError::WrongPassphrase)
        }
        Err(e) => Err(KeyLoadError::Invalid {
            path: path.to_owned(),
            message: e.to_string(),
        }),
    }
}

fn looks_encrypted(text: &str) -> bool {
    if text.contains("ENCRYPTED") {
        return true;
    }
    // OpenSSH format: the cipher name is inside the base64 body.
    keys::ssh_key::PrivateKey::from_openssh(text)
        .map(|k| k.is_encrypted())
        .unwrap_or(false)
}

/// One question in a keyboard-interactive round (e.g. "Password:", "OTP:").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KbdPrompt {
    pub prompt: String,
    /// Whether the answer may be shown while typing.
    pub echo: bool,
}

/// Answers keyboard-interactive rounds. Return `None` to cancel.
#[async_trait]
pub trait KbdInteractiveResponder: Send + Sync {
    async fn respond(
        &self,
        name: &str,
        instructions: &str,
        prompts: &[KbdPrompt],
    ) -> Option<Vec<String>>;
}

/// Outcome of one authentication attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthOutcome {
    Success,
    /// Rejected. `remaining` lists the methods the server will still
    /// accept (`password`, `publickey`, `keyboard-interactive`, ...).
    /// `partial` is true when this method succeeded but the server wants
    /// another one as well (multi-factor).
    Failure {
        remaining: Vec<String>,
        partial: bool,
    },
}

impl AuthOutcome {
    pub fn success(&self) -> bool {
        matches!(self, AuthOutcome::Success)
    }

    pub fn allows(&self, method: &str) -> bool {
        match self {
            AuthOutcome::Success => false,
            AuthOutcome::Failure { remaining, .. } => remaining.iter().any(|m| m == method),
        }
    }

    pub(crate) fn from_russh(r: russh::client::AuthResult) -> Self {
        match r {
            russh::client::AuthResult::Success => AuthOutcome::Success,
            russh::client::AuthResult::Failure {
                remaining_methods,
                partial_success,
            } => AuthOutcome::Failure {
                remaining: methods(&remaining_methods),
                partial: partial_success,
            },
        }
    }
}

pub(crate) fn methods(set: &russh::MethodSet) -> Vec<String> {
    set.iter()
        .map(|m| <&'static str>::from(m).to_owned())
        .collect()
}
