use thiserror::Error;
use uuid::Uuid;

const APP_ATTR: &str = "application";
const APP_ID: &str = "io.github.acidz67.CorrosionShell";

#[derive(Debug, Error)]
pub enum SecretStoreError {
    #[error("keyring error: {0}")]
    Keyring(#[from] oo7::Error),
    #[error("stored secret is not valid UTF-8")]
    NotUtf8,
}

/// Which secret of a profile we are talking about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretKind {
    Password,
    KeyPassphrase,
}

impl SecretKind {
    fn as_str(self) -> &'static str {
        match self {
            SecretKind::Password => "password",
            SecretKind::KeyPassphrase => "key-passphrase",
        }
    }
}

/// Thin wrapper over the system keyring, keyed by profile id.
pub struct SecretStore {
    keyring: oo7::Keyring,
}

impl SecretStore {
    pub async fn open() -> Result<Self, SecretStoreError> {
        Ok(Self {
            keyring: oo7::Keyring::new().await?,
        })
    }

    fn attrs(profile: Uuid, kind: SecretKind) -> [(&'static str, String); 3] {
        [
            (APP_ATTR, APP_ID.to_owned()),
            ("profile", profile.to_string()),
            ("kind", kind.as_str().to_owned()),
        ]
    }

    pub async fn set(
        &self,
        profile: Uuid,
        kind: SecretKind,
        label: &str,
        secret: &str,
    ) -> Result<(), SecretStoreError> {
        self.keyring
            .create_item(label, &Self::attrs(profile, kind), secret, true)
            .await?;
        Ok(())
    }

    pub async fn get(
        &self,
        profile: Uuid,
        kind: SecretKind,
    ) -> Result<Option<String>, SecretStoreError> {
        let items = self
            .keyring
            .search_items(&Self::attrs(profile, kind))
            .await?;
        let Some(item) = items.first() else {
            return Ok(None);
        };
        let secret = item.secret().await?;
        let text = std::str::from_utf8(secret.as_bytes()).map_err(|_| SecretStoreError::NotUtf8)?;
        Ok(Some(text.to_owned()))
    }

    pub async fn delete(&self, profile: Uuid, kind: SecretKind) -> Result<(), SecretStoreError> {
        self.keyring.delete(&Self::attrs(profile, kind)).await?;
        Ok(())
    }

    /// Remove every secret belonging to a profile (used when it is deleted).
    pub async fn delete_all(&self, profile: Uuid) -> Result<(), SecretStoreError> {
        for kind in [SecretKind::Password, SecretKind::KeyPassphrase] {
            self.delete(profile, kind).await?;
        }
        Ok(())
    }
}
