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

    /// Change permission bits. Defaults to unsupported (plain FTP).
    async fn set_permissions(&self, _path: &str, _mode: u32) -> Result<()> {
        Err(crate::Error::Unsupported("chmod"))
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
