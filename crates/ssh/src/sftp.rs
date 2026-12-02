use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use corrosion_core::{DirEntry, EntryKind, Error, RemoteFs, Result};
use russh_sftp::client::SftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::protocol::{FileAttributes, StatusCode};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Chunk size for streamed transfers.
const CHUNK: usize = 256 * 1024;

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

impl SftpFs {
    /// Follow symlinks and report whether `path` is a directory.
    pub async fn is_dir(&self, path: &str) -> Result<bool> {
        Ok(self.session.metadata(path).await.map_err(map_err)?.is_dir())
    }

    /// Size in bytes of the file at `path` (following symlinks).
    pub async fn size(&self, path: &str) -> Result<u64> {
        Ok(self.session.metadata(path).await.map_err(map_err)?.len())
    }

    /// Stream the remote file at `remote` into the local file `local`,
    /// calling `progress` with the running byte count. Unlike
    /// [`RemoteFs::read_file`] this never holds the whole file in memory.
    pub async fn download(
        &self,
        remote: &str,
        local: &std::path::Path,
        progress: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<u64> {
        let mut src = self.session.open(remote).await.map_err(map_err)?;
        let mut dst = tokio::fs::File::create(local).await?;
        let mut buf = vec![0u8; CHUNK];
        let mut total = 0u64;
        loop {
            let n = src.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).await?;
            total += n as u64;
            progress(total);
        }
        dst.flush().await?;
        let _ = src.shutdown().await;
        Ok(total)
    }

    /// Stream the local file `local` to `remote`, creating or truncating it.
    pub async fn upload(
        &self,
        local: &std::path::Path,
        remote: &str,
        progress: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<u64> {
        let mut src = tokio::fs::File::open(local).await?;
        let mut dst = self.session.create(remote).await.map_err(map_err)?;
        let mut buf = vec![0u8; CHUNK];
        let mut total = 0u64;
        loop {
            let n = src.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).await?;
            total += n as u64;
            progress(total);
        }
        dst.shutdown().await?;
        Ok(total)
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
