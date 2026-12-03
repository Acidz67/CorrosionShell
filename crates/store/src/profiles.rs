use std::path::{Path, PathBuf};

use corrosion_core::{SessionProfile, Tunnel};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum ProfileStoreError {
    #[error("could not determine the user's config directory")]
    NoConfigDir,
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("sessions file is invalid: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("could not serialize sessions: {0}")]
    Serialize(#[from] toml::ser::Error),
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SessionsFile {
    #[serde(default, rename = "session")]
    sessions: Vec<SessionProfile>,
    #[serde(default, rename = "tunnel", skip_serializing_if = "Vec::is_empty")]
    tunnels: Vec<Tunnel>,
}

/// In-memory list of saved sessions and tunnels, backed by a TOML file.
#[derive(Debug)]
pub struct ProfileStore {
    path: PathBuf,
    profiles: Vec<SessionProfile>,
    tunnels: Vec<Tunnel>,
}

impl ProfileStore {
    /// Default location: `$XDG_CONFIG_HOME/corrosionshell/sessions.toml`.
    pub fn default_path() -> Result<PathBuf, ProfileStoreError> {
        let dirs = directories::ProjectDirs::from("", "", "corrosionshell")
            .ok_or(ProfileStoreError::NoConfigDir)?;
        Ok(dirs.config_dir().join("sessions.toml"))
    }

    /// Load from `path`, starting empty if the file does not exist yet.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, ProfileStoreError> {
        let path = path.into();
        let file = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str::<SessionsFile>(&text)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => SessionsFile::default(),
            Err(source) => return Err(ProfileStoreError::Io { path, source }),
        };
        Ok(Self {
            path,
            profiles: file.sessions,
            tunnels: file.tunnels,
        })
    }

    /// An empty store that will be written to `path` on [`save`](Self::save).
    pub fn empty(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            profiles: Vec::new(),
            tunnels: Vec::new(),
        }
    }

    /// Write atomically (temp file + rename) so a crash never truncates it.
    pub fn save(&self) -> Result<(), ProfileStoreError> {
        let io = |source| ProfileStoreError::Io {
            path: self.path.clone(),
            source,
        };
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(io)?;
        }
        let text = toml::to_string_pretty(&SessionsFile {
            sessions: self.profiles.clone(),
            tunnels: self.tunnels.clone(),
        })?;
        let tmp = self.path.with_extension("toml.tmp");
        std::fs::write(&tmp, text).map_err(io)?;
        std::fs::rename(&tmp, &self.path).map_err(io)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn profiles(&self) -> &[SessionProfile] {
        &self.profiles
    }

    pub fn get(&self, id: Uuid) -> Option<&SessionProfile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    /// Insert a new profile or replace the one with the same id.
    pub fn upsert(&mut self, profile: SessionProfile) {
        match self.profiles.iter_mut().find(|p| p.id == profile.id) {
            Some(existing) => *existing = profile,
            None => self.profiles.push(profile),
        }
    }

    pub fn remove(&mut self, id: Uuid) -> Option<SessionProfile> {
        let idx = self.profiles.iter().position(|p| p.id == id)?;
        Some(self.profiles.remove(idx))
    }

    /// The jump hosts to reach `profile`, outermost first.
    pub fn jump_chain(&self, profile: &SessionProfile) -> Result<Vec<SessionProfile>, String> {
        profile.jump_chain(|id| self.get(id))
    }

    pub fn tunnels(&self) -> &[Tunnel] {
        &self.tunnels
    }

    pub fn tunnel(&self, id: Uuid) -> Option<&Tunnel> {
        self.tunnels.iter().find(|t| t.id == id)
    }

    /// Insert a new tunnel or replace the one with the same id.
    pub fn upsert_tunnel(&mut self, tunnel: Tunnel) {
        match self.tunnels.iter_mut().find(|t| t.id == tunnel.id) {
            Some(existing) => *existing = tunnel,
            None => self.tunnels.push(tunnel),
        }
    }

    pub fn remove_tunnel(&mut self, id: Uuid) -> Option<Tunnel> {
        let idx = self.tunnels.iter().position(|t| t.id == id)?;
        Some(self.tunnels.remove(idx))
    }
}

#[cfg(test)]
mod tests {
    use corrosion_core::{AuthMethod, Protocol, TunnelKind};

    use super::*;

    #[test]
    fn round_trip() {
        let dir = std::env::temp_dir().join(format!("cs-test-{}", Uuid::new_v4()));
        let path = dir.join("sessions.toml");

        let mut store = ProfileStore::load(&path).unwrap();
        assert!(store.profiles().is_empty());

        let mut p = SessionProfile::new("prod web", Protocol::Ssh, "web01.example.com");
        p.username = "deploy".into();
        p.auth = AuthMethod::PublicKey {
            key_path: "/home/me/.ssh/id_ed25519".into(),
        };
        p.group = Some("Work/Prod".into());
        let bastion = SessionProfile::new("bastion", Protocol::Ssh, "gw.example.com");
        p.jump_host = Some(bastion.id);
        store.upsert(bastion.clone());
        store.upsert(p.clone());
        let mut t = Tunnel::new(TunnelKind::Local, p.id);
        t.listen_port = 15432;
        t.target_host = "db".into();
        t.target_port = 5432;
        store.upsert_tunnel(t.clone());
        store.save().unwrap();

        let reloaded = ProfileStore::load(&path).unwrap();
        assert_eq!(reloaded.profiles(), &[bastion.clone(), p.clone()]);
        assert_eq!(reloaded.tunnels(), &[t]);
        assert_eq!(reloaded.jump_chain(&p).unwrap(), vec![bastion]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
