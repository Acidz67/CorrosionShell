use std::path::{Path, PathBuf};

use corrosion_core::session_tree::{folder_and_ancestors, is_in_folder, normalize_folder};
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
    /// Sidebar folders, including empty ones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    folders: Vec<String>,
    /// Folders the user collapsed in the sidebar.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    collapsed: Vec<String>,
    #[serde(default, rename = "session")]
    sessions: Vec<SessionProfile>,
    #[serde(default, rename = "tunnel", skip_serializing_if = "Vec::is_empty")]
    tunnels: Vec<Tunnel>,
}

/// In-memory list of saved sessions, sidebar folders and tunnels, backed by
/// a TOML file.
///
/// Folders persist until deleted, like in MobaXterm: moving the last
/// session out of a folder leaves the folder in place.
#[derive(Debug)]
pub struct ProfileStore {
    path: PathBuf,
    profiles: Vec<SessionProfile>,
    tunnels: Vec<Tunnel>,
    /// Sorted, normalized, without duplicates. Parents of a folder are
    /// implied and not necessarily listed.
    folders: Vec<String>,
    collapsed: Vec<String>,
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
        let mut store = Self {
            path,
            profiles: Vec::new(),
            tunnels: file.tunnels,
            folders: Vec::new(),
            collapsed: file.collapsed,
        };
        for folder in file.folders {
            store.add_folder(&folder);
        }
        for profile in file.sessions {
            store.upsert(profile);
        }
        Ok(store)
    }

    /// An empty store that will be written to `path` on [`save`](Self::save).
    pub fn empty(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            profiles: Vec::new(),
            tunnels: Vec::new(),
            folders: Vec::new(),
            collapsed: Vec::new(),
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
            folders: self.folders.clone(),
            collapsed: self.collapsed.clone(),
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

    /// Insert a new profile or replace the one with the same id. Its folder
    /// is created if needed.
    pub fn upsert(&mut self, mut profile: SessionProfile) {
        let group = normalize_folder(profile.group.as_deref().unwrap_or(""));
        self.add_folder(&group);
        profile.group = (!group.is_empty()).then_some(group);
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
    /// Move a session into `folder` (`None` or empty for the top level).
    pub fn move_session(&mut self, id: Uuid, folder: Option<&str>) -> bool {
        let Some(mut p) = self.get(id).cloned() else {
            return false;
        };
        p.group = folder.map(normalize_folder).filter(|f| !f.is_empty());
        self.upsert(p);
        true
    }

    /// Known folders, sorted. Parents of listed folders are implied.
    pub fn folders(&self) -> &[String] {
        &self.folders
    }

    /// Every folder including implied parents, sorted.
    pub fn all_folders(&self) -> Vec<String> {
        let mut all: Vec<String> = self
            .folders
            .iter()
            .flat_map(|f| folder_and_ancestors(f))
            .map(str::to_owned)
            .collect();
        all.sort();
        all.dedup();
        all
    }

    pub fn folder_exists(&self, path: &str) -> bool {
        let path = normalize_folder(path);
        !path.is_empty() && self.folders.iter().any(|f| is_in_folder(f, &path))
    }

    /// Create a folder (and implicitly its parents). Returns the normalized
    /// path, which is empty for the top level.
    pub fn add_folder(&mut self, path: &str) -> String {
        let path = normalize_folder(path);
        if !path.is_empty() && !self.folders.contains(&path) {
            // A listed child already implies this folder.
            self.folders
                .retain(|f| !is_in_folder(&path, f) || *f == path);
            if !self.folders.iter().any(|f| is_in_folder(f, &path)) {
                self.folders.push(path.clone());
                self.folders.sort();
            }
        }
        path
    }

    /// Rename or move a folder, with everything in it. `to` is the new full
    /// path. Fails if `to` is inside `from` or already exists.
    pub fn rename_folder(&mut self, from: &str, to: &str) -> Result<(), FolderError> {
        let (from, to) = (normalize_folder(from), normalize_folder(to));
        if from.is_empty() || to.is_empty() {
            return Err(FolderError::Empty);
        }
        if from == to {
            return Ok(());
        }
        if is_in_folder(&to, &from) {
            return Err(FolderError::IntoItself);
        }
        if self.folder_exists(&to) {
            return Err(FolderError::Exists(to));
        }
        let rebase = |path: &str| -> Option<String> {
            is_in_folder(path, &from).then(|| format!("{to}{}", &path[from.len()..]))
        };
        for p in &mut self.profiles {
            if let Some(new) = p.group.as_deref().and_then(rebase) {
                p.group = Some(new);
            }
        }
        let folders = std::mem::take(&mut self.folders);
        for f in folders {
            let new = rebase(&f).unwrap_or(f);
            self.add_folder(&new);
        }
        // Keep the old parent if this was its only child, so a move does
        // not make it vanish.
        if let Some(parent) = corrosion_core::session_tree::parent_folder(&from) {
            self.add_folder(parent);
        }
        for c in &mut self.collapsed {
            if let Some(new) = rebase(c) {
                *c = new;
            }
        }
        Ok(())
    }

    /// Delete a folder, its subfolders and every session in them. Returns
    /// the removed sessions so their secrets can be deleted too.
    pub fn remove_folder(&mut self, path: &str) -> Vec<SessionProfile> {
        let path = normalize_folder(path);
        if path.is_empty() {
            return Vec::new();
        }
        let inside = |g: &Option<String>| g.as_deref().is_some_and(|g| is_in_folder(g, &path));
        let (removed, kept) = std::mem::take(&mut self.profiles)
            .into_iter()
            .partition(|p| inside(&p.group));
        self.profiles = kept;
        self.folders.retain(|f| !is_in_folder(f, &path));
        if let Some(parent) = corrosion_core::session_tree::parent_folder(&path) {
            self.add_folder(parent);
        }
        self.collapsed.retain(|c| !is_in_folder(c, &path));
        removed
    }

    /// Folders the user collapsed in the sidebar.
    pub fn collapsed(&self) -> &[String] {
        &self.collapsed
    }

    pub fn set_collapsed(&mut self, path: &str, collapsed: bool) {
        let path = normalize_folder(path);
        self.collapsed.retain(|c| *c != path);
        if collapsed && !path.is_empty() {
            self.collapsed.push(path);
            self.collapsed.sort();
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum FolderError {
    #[error("folder name is empty")]
    Empty,
    #[error("a folder cannot be moved into itself")]
    IntoItself,
    #[error("folder “{0}” already exists")]
    Exists(String),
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

    fn temp_store() -> (ProfileStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!("cs-test-{}", Uuid::new_v4()));
        (ProfileStore::empty(dir.join("sessions.toml")), dir)
    }

    fn in_folder(store: &mut ProfileStore, name: &str, group: &str) -> Uuid {
        let mut p = SessionProfile::new(name, Protocol::Ssh, "h");
        p.group = Some(group.into());
        let id = p.id;
        store.upsert(p);
        id
    }

    #[test]
    fn folders_round_trip_and_survive_moves() {
        let (mut store, dir) = temp_store();
        store.add_folder("Empty");
        store.add_folder(" Work / Prod ");
        let id = in_folder(&mut store, "web", "Work/Prod");
        store.set_collapsed("Work", true);
        assert_eq!(store.folders(), ["Empty", "Work/Prod"]);
        assert_eq!(store.all_folders(), ["Empty", "Work", "Work/Prod"]);

        // Moving the only session out keeps the folder.
        assert!(store.move_session(id, None));
        assert_eq!(store.get(id).unwrap().group, None);
        assert!(store.folder_exists("Work/Prod"));

        store.save().unwrap();
        let reloaded = ProfileStore::load(store.path()).unwrap();
        assert_eq!(reloaded.folders(), store.folders());
        assert_eq!(reloaded.collapsed(), ["Work"]);
        assert_eq!(reloaded.profiles(), store.profiles());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn loading_old_files_creates_folders_from_groups() {
        let (store, dir) = temp_store();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            store.path(),
            "[[session]]\nid = \"6f9619ff-8b86-d011-b42d-00cf4fc964ff\"\nname = \"a\"\n\
             group = \"Lab/Pis\"\nprotocol = \"ssh\"\nhost = \"pi\"\nport = 22\n\
             username = \"\"\nauth = { kind = \"agent\" }\n",
        )
        .unwrap();
        let store = ProfileStore::load(store.path()).unwrap();
        assert_eq!(store.folders(), ["Lab/Pis"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rename_and_move_folders() {
        let (mut store, _dir) = temp_store();
        let web = in_folder(&mut store, "web", "Work/Prod");
        let stage = in_folder(&mut store, "stage", "Work");
        store.add_folder("Home");
        store.set_collapsed("Work/Prod", true);

        store.rename_folder("Work", "Job").unwrap();
        assert_eq!(store.get(web).unwrap().group.as_deref(), Some("Job/Prod"));
        assert_eq!(store.get(stage).unwrap().group.as_deref(), Some("Job"));
        assert_eq!(store.collapsed(), ["Job/Prod"]);

        // Move Prod under Home; its old parent stays.
        store.rename_folder("Job/Prod", "Home/Prod").unwrap();
        assert_eq!(store.get(web).unwrap().group.as_deref(), Some("Home/Prod"));
        assert!(store.folder_exists("Job"));

        assert_eq!(
            store.rename_folder("Home", "Home/Prod/x"),
            Err(FolderError::IntoItself)
        );
        assert_eq!(
            store.rename_folder("Job", "Home/Prod"),
            Err(FolderError::Exists("Home/Prod".into()))
        );
        assert!(
            store.rename_folder("Job", "Hom").is_ok(),
            "prefix is not a match"
        );
    }

    #[test]
    fn remove_folder_removes_contents() {
        let (mut store, _dir) = temp_store();
        let web = in_folder(&mut store, "web", "Work/Prod");
        let stage = in_folder(&mut store, "stage", "Work");
        let other = in_folder(&mut store, "other", "Workshop");
        let removed: Vec<Uuid> = store
            .remove_folder("Work/Prod")
            .iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(removed, [web]);
        assert!(store.folder_exists("Work"), "parent stays");
        let removed: Vec<Uuid> = store.remove_folder("Work").iter().map(|p| p.id).collect();
        assert_eq!(removed, [stage]);
        assert!(store.get(other).is_some());
        assert_eq!(store.all_folders(), ["Workshop"]);
    }
}
