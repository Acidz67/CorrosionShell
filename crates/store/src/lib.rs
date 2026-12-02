//! Persistence for CorrosionShell.
//!
//! * [`ProfileStore`]: saved session profiles as TOML in
//!   `$XDG_CONFIG_HOME/corrosionshell/sessions.toml`. Contains no secrets.
//! * [`SecretStore`]: passwords and key passphrases in the freedesktop
//!   Secret Service (GNOME Keyring, KWallet). Inside a Flatpak sandbox oo7
//!   transparently uses the portal-backed encrypted file keyring instead.

mod profiles;
mod secrets;

pub use profiles::{FolderError, ProfileStore, ProfileStoreError};
pub use secrets::{SecretKind, SecretStore, SecretStoreError};
