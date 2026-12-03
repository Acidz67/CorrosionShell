use std::io::SeekFrom;
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use corrosion_core::{DirEntry, EntryKind, Error, ProgressFn, RemoteFs, Result};
use russh_sftp::client::SftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::protocol::{FileAttributes, OpenFlags, StatusCode};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};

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

    /// Follow symlinks and report whether `path` is a directory.
    async fn is_dir(&self, path: &str) -> Result<bool> {
        Ok(self.session.metadata(path).await.map_err(map_err)?.is_dir())
    }

    /// Size in bytes of the file at `path` (following symlinks).
    async fn size(&self, path: &str) -> Result<u64> {
        Ok(self.session.metadata(path).await.map_err(map_err)?.len())
    }

    /// Stream the remote file at `remote` into the local file `local`
    /// from byte `offset` on, calling `progress` with the running byte
    /// count. Unlike [`RemoteFs::read_file`] this never holds the whole
    /// file in memory.
    async fn download_at(
        &self,
        remote: &str,
        local: &std::path::Path,
        offset: u64,
        progress: ProgressFn<'_>,
    ) -> Result<u64> {
        let mut src = self.session.open(remote).await.map_err(map_err)?;
        let mut dst = if offset == 0 {
            tokio::fs::File::create(local).await?
        } else {
            let mut f = tokio::fs::OpenOptions::new()
                .write(true)
                .open(local)
                .await?;
            f.set_len(offset).await?;
            f.seek(SeekFrom::Start(offset)).await?;
            src.seek(SeekFrom::Start(offset)).await?;
            f
        };
        let mut buf = vec![0u8; CHUNK];
        let mut total = offset;
        progress(total);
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

    /// Stream the local file `local` to `remote` from byte `offset` on;
    /// at `0` the remote file is created or truncated.
    async fn upload_at(
        &self,
        local: &std::path::Path,
        remote: &str,
        offset: u64,
        progress: ProgressFn<'_>,
    ) -> Result<u64> {
        let mut src = tokio::fs::File::open(local).await?;
        let mut dst = if offset == 0 {
            self.session.create(remote).await.map_err(map_err)?
        } else {
            let mut f = self
                .session
                .open_with_flags(remote, OpenFlags::WRITE)
                .await
                .map_err(map_err)?;
            f.seek(SeekFrom::Start(offset)).await?;
            src.seek(SeekFrom::Start(offset)).await?;
            f
        };
        let mut buf = vec![0u8; CHUNK];
        let mut total = offset;
        progress(total);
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

    /// SFTP multiplexes requests on one channel, so a few files can move
    /// at once.
    fn parallel_transfers(&self) -> usize {
        3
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
