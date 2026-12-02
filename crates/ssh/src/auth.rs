use std::path::PathBuf;

/// Secrets resolved by the app (from the keyring or a prompt) just before
/// connecting. Never persisted by this crate.
#[derive(Clone)]
pub enum Credentials {
    Password(String),
    PrivateKey {
        path: PathBuf,
        passphrase: Option<String>,
    },
    None,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print secrets.
        match self {
            Credentials::Password(_) => f.write_str("Password(***)"),
            Credentials::PrivateKey { path, .. } => f
                .debug_struct("PrivateKey")
                .field("path", path)
                .finish_non_exhaustive(),
            Credentials::None => f.write_str("None"),
        }
    }
}
