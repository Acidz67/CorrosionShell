use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use corrosion_core::{DirEntry, EntryKind, Error, RemoteFs, Result};
use russh_sftp::client::SftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::protocol::{FileAttributes, StatusCode};
use tokio::io::{AsyncRead, AsyncWrite};

/// SFTP-backed [`RemoteFs`].
pub struct SftpFs {
    session: SftpSession,
}

impl SftpFs {
    pub(crate) async fn new<S>(stream: S) -> Result<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let session = SftpSession::new(stream).await.map_err(map_err)?;
        Ok(Self { session })
    }
}

fn map_err(e: SftpError) -> Error {
    match e {
        SftpError::Status(s) if s.status_code == StatusCode::NoSuchFile => {
            Error::NotFound(s.error_message)
        }
        SftpError::Status(s) if s.status_code == StatusCode::PermissionDenied => {
            Error::PermissionDenied(s.error_message)
        }
        other => Error::Protocol(other.to_string()),
    }
}

#[async_trait]
impl RemoteFs for SftpFs {
    async fn home_dir(&self) -> Result<String> {
        let p = self.session.canonicalize(".").await.map_err(map_err)?;
        Ok(p)
    }

    async fn list_dir(&self, path: &str) -> Result<Vec<DirEntry>> {
        let entries = self.session.read_dir(path).await.map_err(map_err)?;
        Ok(entries
            .map(|e| {
                let meta = e.metadata();
                let ft = e.file_type();
                let kind = if ft.is_dir() {
                    EntryKind::Dir
                } else if ft.is_symlink() {
                    EntryKind::Symlink
                } else if ft.is_file() {
                    EntryKind::File
                } else {
                    EntryKind::Other
                };
                DirEntry {
                    name: e.file_name(),
                    kind,
                    size: meta.size.unwrap_or(0),
                    modified: meta
                        .mtime
                        .map(|t| UNIX_EPOCH + Duration::from_secs(t.into())),
                    permissions: meta.permissions.map(|p| p & 0o7777),
                }
            })
            .collect())
    }

    async fn read_file(&self, path: &str) -> Result<Vec<u8>> {
        self.session.read(path).await.map_err(map_err)
    }

    async fn write_file(&self, path: &str, data: &[u8]) -> Result<()> {
        self.session.write(path, data).await.map_err(map_err)
    }

    async fn create_dir(&self, path: &str) -> Result<()> {
        self.session.create_dir(path).await.map_err(map_err)
    }

    async fn remove_file(&self, path: &str) -> Result<()> {
        self.session.remove_file(path).await.map_err(map_err)
    }

    async fn remove_dir(&self, path: &str) -> Result<()> {
        self.session.remove_dir(path).await.map_err(map_err)
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.session.rename(from, to).await.map_err(map_err)
    }

    async fn set_permissions(&self, path: &str, mode: u32) -> Result<()> {
        let attrs = FileAttributes {
            permissions: Some(mode),
            ..FileAttributes::empty()
        };
        self.session
            .set_metadata(path, attrs)
            .await
            .map_err(map_err)
    }
}
