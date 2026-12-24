//! Which side of an auto-memory file is newer.
//!
//! Memory files are plain text edited on every device, and copying one side over the
//! other loses edits. Remembering the content both sides last agreed on tells an
//! outdated copy from an edited one, and a deleted file from one never seen here.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::atomic_file::persist_json_atomic;
use crate::config::ConfigManager;
use crate::scm::Scm;

/// The side of a memory file that changed since both sides last agreed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Changed {
    Neither,
    Local,
    Repository,
    Both,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Agreed {
    /// Content hash by path below the repository's projects directory.
    #[serde(default)]
    files: BTreeMap<String, String>,
}

/// Local-only record of the last synced memory contents. Use under the repository lock.
pub(crate) struct MemoryVersions<'a> {
    path: PathBuf,
    agreed: Agreed,
    /// Asked about files synced before this record existed.
    repo: Option<&'a dyn Scm>,
    projects_dir: String,
}

fn key(relative: &Path) -> String {
    relative.to_string_lossy().replace('\\', "/")
}

fn hash(content: &[u8]) -> String {
    blake3::hash(content).to_hex().to_string()
}

impl<'a> MemoryVersions<'a> {
    pub(crate) fn load(repo: &'a dyn Scm, projects_dir: &str) -> Result<Self> {
        let path = ConfigManager::config_dir()?.join("memory-sync.json");
        let agreed = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                log::warn!("Ignoring unreadable memory sync record: {error}");
                Agreed::default()
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Agreed::default(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            path,
            agreed,
            repo: Some(repo),
            projects_dir: projects_dir.trim_matches('/').to_string(),
        })
    }

    /// No record and no history: every difference counts as a local edit.
    #[cfg(test)]
    pub(crate) fn blank() -> Self {
        Self {
            path: PathBuf::new(),
            agreed: Agreed::default(),
            repo: None,
            projects_dir: "projects".to_string(),
        }
    }

    pub(crate) fn save(&self) -> Result<()> {
        persist_json_atomic(&self.path, &self.agreed)
    }

    /// Compare both sides of the file at `relative`.
    pub(crate) fn changed(&self, relative: &Path, local: &[u8], repository: &[u8]) -> Result<Changed> {
        if local == repository {
            return Ok(Changed::Neither);
        }
        if let Some(agreed) = self.agreed.files.get(&key(relative)) {
            return Ok(match (*agreed == hash(local), *agreed == hash(repository)) {
                (true, _) => Changed::Repository,
                (false, true) => Changed::Local,
                (false, false) => Changed::Both,
            });
        }
        // An earlier version of the file in history is outdated, not edited.
        let path = format!("{}/{}", self.projects_dir, key(relative));
        let outdated = match self.repo {
            Some(repo) => repo.was_committed(&path, local)?,
            None => false,
        };
        Ok(if outdated {
            Changed::Repository
        } else {
            Changed::Local
        })
    }

    /// Combine edits of both sides, if they do not contradict each other.
    pub(crate) fn merge(
        &self,
        relative: &Path,
        local: &[u8],
        repository: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let (Some(repo), Some(agreed)) = (self.repo, self.agreed.files.get(&key(relative))) else {
            return Ok(None);
        };
        let path = format!("{}/{}", self.projects_dir, key(relative));
        let past = repo.past_contents(&path)?;
        match past.iter().find(|content| *agreed == hash(content)) {
            Some(base) => repo.merge_text(base, local, repository),
            None => Ok(None),
        }
    }

    /// Whether the file existed here at the last sync, with this content if given.
    pub(crate) fn had(&self, relative: &Path, content: Option<&[u8]>) -> bool {
        self.agreed
            .files
            .get(&key(relative))
            .is_some_and(|agreed| content.is_none_or(|content| *agreed == hash(content)))
    }

    /// This device has settled how its file relates to this repository content: both
    /// sides have it now, or the user's own edit is kept over it.
    pub(crate) fn agree(&mut self, relative: &Path, content: &[u8]) {
        self.agreed.files.insert(key(relative), hash(content));
    }

    /// The file is gone on both sides.
    pub(crate) fn forget(&mut self, relative: &Path) {
        self.agreed.files.remove(&key(relative));
    }
}
