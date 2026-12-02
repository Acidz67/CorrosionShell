//! FTP / FTPS file access for CorrosionShell.
//!
//! FTP has one control connection that can only do one thing at a time, so
//! [`FtpFs`] serialises operations behind a mutex. The file browser opens a
//! second `FtpFs` for long transfers so browsing stays responsive.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use corrosion_core::{DirEntry, EntryKind, Error, RemoteFs, Result};
use suppaftp::list::{File, ListParser};
use suppaftp::tokio::{AsyncRustlsConnector, AsyncRustlsFtpStream};
use suppaftp::types::FileType;
use suppaftp::{FtpError, Status};
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;
use tokio_rustls::rustls::{self, ClientConfig, RootCertStore};
use tracing::{debug, warn};

/// Whether to upgrade the control connection to TLS (`AUTH TLS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FtpSecurity {
    Plain,
    ExplicitTls,
}

pub struct FtpFs {
    stream: Mutex<AsyncRustlsFtpStream>,
}

impl FtpFs {
    pub async fn connect(
        host: &str,
        port: u16,
        user: &str,
        password: &str,
        security: FtpSecurity,
    ) -> Result<Self> {
        let addr = tokio::net::lookup_host((host, port))
            .await?
            .next()
            .ok_or_else(|| Error::Connect(format!("cannot resolve {host}")))?;
        let mut stream = AsyncRustlsFtpStream::connect_timeout(addr, Duration::from_secs(15))
            .await
            .map_err(|e| Error::Connect(e.to_string()))?;

        if security == FtpSecurity::ExplicitTls {
            let connector = AsyncRustlsConnector::from(tokio_rustls::TlsConnector::from(Arc::new(
                tls_config()?,
            )));
            stream = stream.into_secure(connector, host).await.map_err(map_err)?;
        }

        stream.login(user, password).await.map_err(|e| match e {
            FtpError::UnexpectedResponse(r) if r.status == Status::NotLoggedIn => Error::AuthFailed,
            other => map_err(other),
        })?;
        stream
            .transfer_type(FileType::Binary)
            .await
            .map_err(map_err)?;
        debug!("FTP session to {host}:{port} ready");
        Ok(Self {
            stream: Mutex::new(stream),
        })
    }
}

/// TLS config trusting the distribution's CA bundle.
fn tls_config() -> Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for e in &native.errors {
        warn!("skipping unreadable system certificate: {e}");
    }
    roots.add_parsable_certificates(native.certs);
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Protocol(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

fn map_err(e: FtpError) -> Error {
    match e {
        FtpError::UnexpectedResponse(r) if r.status == Status::FileUnavailable => {
            Error::NotFound(String::from_utf8_lossy(&r.body).into_owned())
        }
        FtpError::ConnectionError(io) => Error::Io(io),
        other => Error::Protocol(other.to_string()),
    }
}

fn to_entry(f: &File) -> DirEntry {
    let kind = if f.is_directory() {
        EntryKind::Dir
    } else if f.is_symlink() {
        EntryKind::Symlink
    } else {
        EntryKind::File
    };
    DirEntry {
        name: f.name().to_owned(),
        kind,
        size: f.size() as u64,
        modified: Some(f.modified()),
        permissions: None,
    }
}

#[async_trait]
impl RemoteFs for FtpFs {
    async fn home_dir(&self) -> Result<String> {
        self.stream.lock().await.pwd().await.map_err(map_err)
    }

    async fn list_dir(&self, path: &str) -> Result<Vec<DirEntry>> {
        let mut ftp = self.stream.lock().await;
        // Prefer machine-readable MLSD (RFC 3659); fall back to LIST.
        let (lines, mlsd) = match ftp.mlsd(Some(path)).await {
            Ok(lines) => (lines, true),
            Err(_) => (ftp.list(Some(path)).await.map_err(map_err)?, false),
        };
        Ok(lines
            .iter()
            .filter_map(|l| {
                let parsed = if mlsd {
                    ListParser::parse_mlsd(l)
                } else {
                    File::try_from(l.as_str())
                };
                parsed.ok()
            })
            .filter(|f| f.name() != "." && f.name() != "..")
            .map(|f| to_entry(&f))
            .collect())
    }

    async fn read_file(&self, path: &str) -> Result<Vec<u8>> {
        let mut ftp = self.stream.lock().await;
        let mut transfer = ftp.retr_as_stream(path).await.map_err(map_err)?;
        let mut buf = Vec::new();
        transfer.read_to_end(&mut buf).await?;
        transfer.finish().await.map_err(map_err)?;
        Ok(buf)
    }

    async fn write_file(&self, path: &str, data: &[u8]) -> Result<()> {
        let mut reader = data;
        self.stream
            .lock()
            .await
            .put_file(path, &mut reader)
            .await
            .map(drop)
            .map_err(map_err)
    }

    async fn create_dir(&self, path: &str) -> Result<()> {
        self.stream.lock().await.mkdir(path).await.map_err(map_err)
    }

    async fn remove_file(&self, path: &str) -> Result<()> {
        self.stream.lock().await.rm(path).await.map_err(map_err)
    }

    async fn remove_dir(&self, path: &str) -> Result<()> {
        self.stream.lock().await.rmdir(path).await.map_err(map_err)
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.stream
            .lock()
            .await
            .rename(from, to)
            .await
            .map_err(map_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_posix_listing() {
        let f = File::try_from("drwxr-xr-x 2 ftp ftp 4096 Jan 01 12:00 pub").unwrap();
        assert_eq!(to_entry(&f).kind, EntryKind::Dir);
    }
}
