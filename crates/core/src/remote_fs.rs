//! Protocol-independent remote filesystem used by the file browser.

use std::time::SystemTime;

use async_trait::async_trait;

use crate::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Other,
}

#[derive(Debug, Clone)]
pub struct DirEntry {
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
    pub modified: Option<SystemTime>,
    /// Unix permission bits, when the protocol reports them.
    pub permissions: Option<u32>,
}

/// Progress callback for streamed transfers: called with the running byte
/// count of the current file.
pub type ProgressFn<'a> = &'a (dyn Fn(u64) + Send + Sync);

/// Implemented by SFTP and FTP backends. Paths are remote, `/`-separated.
#[async_trait]
pub trait RemoteFs: Send + Sync {
    /// Resolve the starting directory (usually the user's home).
    async fn home_dir(&self) -> Result<String>;
    async fn list_dir(&self, path: &str) -> Result<Vec<DirEntry>>;
    async fn read_file(&self, path: &str) -> Result<Vec<u8>>;
    async fn write_file(&self, path: &str, data: &[u8]) -> Result<()>;
    async fn create_dir(&self, path: &str) -> Result<()>;
    async fn remove_file(&self, path: &str) -> Result<()>;
    async fn remove_dir(&self, path: &str) -> Result<()>;
    async fn rename(&self, from: &str, to: &str) -> Result<()>;

    /// Change permission bits. Defaults to unsupported.
    async fn set_permissions(&self, _path: &str, _mode: u32) -> Result<()> {
        Err(crate::Error::Unsupported("chmod"))
    }

    /// Whether `path` is a directory, following symlinks.
    async fn is_dir(&self, path: &str) -> Result<bool>;

    /// Size in bytes of the file at `path`, following symlinks.
    async fn size(&self, path: &str) -> Result<u64>;

    /// Copy the remote file `remote` to the local file `local`, reporting
    /// progress.
    async fn download(
        &self,
        remote: &str,
        local: &std::path::Path,
        progress: ProgressFn<'_>,
    ) -> Result<u64> {
        self.download_at(remote, local, 0, progress).await
    }

    /// Copy the local file `local` to `remote`, creating or truncating it.
    async fn upload(
        &self,
        local: &std::path::Path,
        remote: &str,
        progress: ProgressFn<'_>,
    ) -> Result<u64> {
        self.upload_at(local, remote, 0, progress).await
    }

    /// Download starting at byte `offset`: the first `offset` bytes of
    /// `local` are kept and the rest is fetched (`0` starts afresh).
    /// Progress counts from `offset`; returns the final size.
    ///
    /// Backends should stream and seek; the default reads the whole file
    /// into memory and rewrites it.
    async fn download_at(
        &self,
        remote: &str,
        local: &std::path::Path,
        _offset: u64,
        progress: ProgressFn<'_>,
    ) -> Result<u64> {
        let data = self.read_file(remote).await?;
        std::fs::write(local, &data)?;
        progress(data.len() as u64);
        Ok(data.len() as u64)
    }

    /// Upload starting at byte `offset`: the remote file is assumed to
    /// hold the first `offset` bytes of `local` already (`0` truncates and
    /// starts afresh). Progress counts from `offset`; returns the final size.
    ///
    /// Backends should stream and append; the default reads the whole file
    /// into memory and rewrites it.
    async fn upload_at(
        &self,
        local: &std::path::Path,
        remote: &str,
        _offset: u64,
        progress: ProgressFn<'_>,
    ) -> Result<u64> {
        let data = std::fs::read(local)?;
        self.write_file(remote, &data).await?;
        progress(data.len() as u64);
        Ok(data.len() as u64)
    }

    /// How many transfers may run on this session at once.
    fn parallel_transfers(&self) -> usize {
        1
    }
}

#[cfg(test)]
mod tests {
    use crate::{Protocol, SessionProfile};

    #[test]
    fn default_ports() {
        assert_eq!(SessionProfile::new("a", Protocol::Ssh, "h").port, 22);
        assert_eq!(SessionProfile::new("a", Protocol::Ftps, "h").port, 21);
        assert_eq!(SessionProfile::new("a", Protocol::Rdp, "h").port, 3389);
    }
}
