//! Keyring access with a timeout, so a missing or hung Secret Service never
//! blocks a login. Every function logs and degrades instead of failing:
//! without a keyring the user is simply asked for secrets each time.

use std::time::Duration;

use corrosion_store::{SecretKind, SecretStore};
use tokio::time::timeout;
use uuid::Uuid;

const TIMEOUT: Duration = Duration::from_secs(5);

async fn open() -> Option<SecretStore> {
    match timeout(TIMEOUT, SecretStore::open()).await {
        Ok(Ok(store)) => Some(store),
        Ok(Err(e)) => {
            tracing::warn!("keyring unavailable: {e}");
            None
        }
        Err(_) => {
            tracing::warn!("keyring did not answer within {TIMEOUT:?}");
            None
        }
    }
}

pub async fn get(profile: Uuid, kind: SecretKind) -> Option<String> {
    let store = open().await?;
    match timeout(TIMEOUT, store.get(profile, kind)).await {
        Ok(Ok(secret)) => secret,
        Ok(Err(e)) => {
            tracing::warn!("keyring read failed: {e}");
            None
        }
        Err(_) => None,
    }
}

/// Returns whether the secret was stored.
pub async fn set(profile: Uuid, kind: SecretKind, label: &str, secret: &str) -> bool {
    let Some(store) = open().await else {
        return false;
    };
    match timeout(TIMEOUT, store.set(profile, kind, label, secret)).await {
        Ok(Ok(())) => true,
        Ok(Err(e)) => {
            tracing::warn!("keyring write failed: {e}");
            false
        }
        Err(_) => false,
    }
}

pub async fn delete_all(profile: Uuid) {
    if let Some(store) = open().await
        && let Ok(Err(e)) = timeout(TIMEOUT, store.delete_all(profile)).await
    {
        tracing::warn!("keyring delete failed: {e}");
    }
}
