use std::sync::Arc;
use std::time::Duration;

use corrosion_core::{Error, Result};
use russh::client;
use russh::keys::{self, PrivateKeyWithHashAlg};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::auth::Credentials;
use crate::sftp::SftpFs;
use crate::shell::{ShellChannel, ShellEvent};

/// What to do with the server's host key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyPolicy {
    /// Accept only keys already in `~/.ssh/known_hosts`.
    Strict,
    /// Accept and record unknown keys, reject changed keys (OpenSSH
    /// `accept-new`). The UI should ask the user before choosing this.
    AcceptNew,
}

struct Handler {
    host: String,
    port: u16,
    policy: HostKeyPolicy,
}

impl client::Handler for Handler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_key: &keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = match server_key {
            keys::PublicKeyOrCertificate::PublicKey { key, .. } => key,
            keys::PublicKeyOrCertificate::Certificate(_) => {
                // TODO(milestone 2): honour `@cert-authority` lines.
                warn!("host certificates are not supported yet; rejecting");
                return Ok(false);
            }
        };
        match keys::check_known_hosts(&self.host, self.port, key) {
            Ok(true) => Ok(true),
            Ok(false) if self.policy == HostKeyPolicy::AcceptNew => {
                if let Err(e) = keys::known_hosts::learn_known_hosts(&self.host, self.port, key) {
                    warn!("could not record host key: {e}");
                }
                Ok(true)
            }
            Ok(false) => Ok(false),
            // A *changed* key surfaces as an error: always reject.
            Err(e) => {
                warn!("host key check failed for {}: {e}", self.host);
                Ok(false)
            }
        }
    }
}

/// An authenticated SSH connection that can host several channels.
pub struct SshConnection {
    handle: client::Handle<Handler>,
    host: String,
}

impl SshConnection {
    pub async fn connect(
        host: &str,
        port: u16,
        user: &str,
        credentials: Credentials,
        policy: HostKeyPolicy,
    ) -> Result<Self> {
        let config = Arc::new(client::Config {
            inactivity_timeout: None,
            keepalive_interval: Some(Duration::from_secs(30)),
            ..Default::default()
        });
        let handler = Handler {
            host: host.to_owned(),
            port,
            policy,
        };
        let mut handle = client::connect(config, (host, port), handler)
            .await
            .map_err(|e| match e {
                russh::Error::UnknownKey => Error::HostKeyRejected {
                    host: host.to_owned(),
                },
                other => Error::Connect(other.to_string()),
            })?;
        debug!("connected to {host}:{port}, authenticating as {user}");

        let result = match credentials {
            Credentials::Password(pw) => handle.authenticate_password(user, pw).await,
            Credentials::PrivateKey { path, passphrase } => {
                let key = keys::load_secret_key(&path, passphrase.as_deref())
                    .map_err(|e| Error::Protocol(format!("cannot load {}: {e}", path.display())))?;
                let hash = handle
                    .best_supported_rsa_hash()
                    .await
                    .map_err(proto)?
                    .flatten();
                handle
                    .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
                    .await
            }
            Credentials::None => handle.authenticate_none(user).await,
        }
        .map_err(proto)?;

        if !result.success() {
            return Err(Error::AuthFailed);
        }
        Ok(Self {
            handle,
            host: host.to_owned(),
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    /// Open an interactive shell with a PTY of the given size.
    pub async fn open_shell(
        &self,
        cols: u32,
        rows: u32,
    ) -> Result<(ShellChannel, mpsc::UnboundedReceiver<ShellEvent>)> {
        let channel = self.handle.channel_open_session().await.map_err(proto)?;
        channel
            .request_pty(true, "xterm-256color", cols, rows, 0, 0, &[])
            .await
            .map_err(proto)?;
        channel.request_shell(true).await.map_err(proto)?;
        Ok(ShellChannel::spawn(channel))
    }

    /// Open the SFTP subsystem for the file browser.
    pub async fn open_sftp(&self) -> Result<SftpFs> {
        let channel = self.handle.channel_open_session().await.map_err(proto)?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(proto)?;
        SftpFs::new(channel.into_stream()).await
    }

    pub async fn disconnect(&self) -> Result<()> {
        self.handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await
            .map_err(proto)
    }
}

fn proto(e: russh::Error) -> Error {
    Error::Protocol(e.to_string())
}
