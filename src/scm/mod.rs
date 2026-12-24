//! SCM (Source Control Management) abstraction layer.
//!
//! Provides a unified interface for Git and Mercurial using CLI commands.
//! Backend selection is controlled via the `Backend` enum.

mod git;
mod hg;
pub mod lfs;
mod sparse;

use crate::tr;
use anyhow::{anyhow, Error, Result};
use std::path::Path;

/// Classified git push failures.
#[derive(Debug)]
pub enum PushError {
    /// Remote rejected the push because local history is behind.
    NonFastForward,
    /// Any other push failure with source context preserved.
    Other(Error),
}

/// Rebase command outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebaseOutcome {
    /// Rebase completed successfully.
    Completed,
    /// Rebase still requires user or programmatic resolution.
    InProgress,
}

pub use git::GitScm;
pub use hg::HgScm;
pub use sparse::SparseCheckout;

/// SCM backend types.
///
/// Used for parameterized testing and explicit backend selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// Git version control
    Git,
    /// Mercurial version control
    Mercurial,
}

#[allow(dead_code)]
impl Backend {
    /// Check if this backend's binary is available on the system.
    pub fn is_available(&self) -> bool {
        let binary = match self {
            Backend::Git => "git",
            Backend::Mercurial => "hg",
        };
        std::process::Command::new(binary)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Get the marker directory for this backend (.git, .hg, etc).
    pub fn marker(&self) -> &'static str {
        match self {
            Backend::Git => ".git",
            Backend::Mercurial => ".hg",
        }
    }
}

/// Trait for source control management operations.
pub trait Scm: Send + Sync {
    /// Get the current branch name.
    fn current_branch(&self) -> Result<String>;

    /// Get the current commit hash.
    fn current_commit_hash(&self) -> Result<String>;

    /// Stage all changes (add and remove).
    fn stage_all(&self) -> Result<()>;

    /// Commit staged changes with a message.
    fn commit(&self, message: &str) -> Result<()>;

    /// Check if there are uncommitted changes.
    fn has_changes(&self) -> Result<bool>;

    /// Add a remote repository.
    fn add_remote(&self, name: &str, url: &str) -> Result<()>;

    /// Check if a remote exists.
    fn has_remote(&self, name: &str) -> bool;

    /// Get the URL for a remote.
    fn get_remote_url(&self, name: &str) -> Result<String>;

    /// Set or update the URL for a remote.
    fn set_remote_url(&self, name: &str, url: &str) -> Result<()>;

    /// Remove a remote.
    fn remove_remote(&self, name: &str) -> Result<()>;

    /// List all remote names.
    fn list_remotes(&self) -> Result<Vec<String>>;

    /// Push to a remote repository.
    fn push(&self, remote: &str, branch: &str) -> Result<()>;

    /// Push to a remote repository and classify recoverable failures.
    fn push_classified(&self, remote: &str, branch: &str) -> std::result::Result<(), PushError> {
        self.push(remote, branch).map_err(PushError::Other)
    }

    /// Fetch remote changes without updating the working tree.
    fn fetch(&self, _remote: &str) -> Result<()> {
        Err(anyhow!("fetch is not supported by this SCM backend"))
    }

    /// How many local commits the remote branch lacks, as of the last fetch.
    /// `None` when the remote is not known to have the branch.
    fn unpushed_commits(&self, _remote: &str, _branch: &str) -> Result<Option<usize>> {
        Ok(Some(0))
    }

    /// Rebase onto an upstream reference.
    fn rebase(&self, _upstream: &str) -> Result<RebaseOutcome> {
        Err(anyhow!("rebase is not supported by this SCM backend"))
    }

    /// Continue an in-progress rebase.
    #[allow(dead_code)]
    fn rebase_continue(&self) -> Result<RebaseOutcome> {
        Err(anyhow!(
            "rebase continue is not supported by this SCM backend"
        ))
    }

    /// Abort an in-progress rebase.
    fn rebase_abort(&self) -> Result<()> {
        Err(anyhow!("rebase abort is not supported by this SCM backend"))
    }

    /// Check whether a rebase is currently in progress.
    fn is_rebase_in_progress(&self) -> Result<bool> {
        Ok(false)
    }

    /// Pull from a remote repository (fetch + merge/update).
    fn pull(&self, remote: &str, branch: &str) -> Result<()>;

    /// Reset to a specific commit (soft reset - keeps working directory).
    fn reset_soft(&self, commit: &str) -> Result<()>;

    /// Whether some commit has `path` with exactly this content.
    ///
    /// Backends that cannot tell answer yes, which treats the content as outdated.
    fn was_committed(&self, _path: &str, _content: &[u8]) -> Result<bool> {
        Ok(true)
    }

    /// Every committed content of `path`, newest first. Empty where unsupported.
    fn past_contents(&self, _path: &str) -> Result<Vec<Vec<u8>>> {
        Ok(Vec::new())
    }

    /// Merge two edits of the text `base`. `None` when both changed the same lines or
    /// the backend cannot merge. Lines both sides added in one place are all kept.
    fn merge_text(&self, _base: &[u8], _ours: &[u8], _theirs: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }

    /// Partial working-tree support, or `None` when the backend has none.
    fn sparse(&self) -> Option<&dyn SparseCheckout> {
        None
    }
}

/// Check if a directory is a repository (Git or Mercurial).
pub fn is_repo(path: &Path) -> bool {
    path.join(".git").exists() || path.join(".hg").exists()
}

/// Open an existing repository (Git or Mercurial).
///
/// Automatically detects the backend based on the marker directory.
pub fn open(path: &Path) -> Result<Box<dyn Scm>> {
    if path.join(".git").exists() {
        Ok(Box::new(GitScm::open(path)?))
    } else if path.join(".hg").exists() {
        Ok(Box::new(HgScm::open(path)?))
    } else {
        Err(anyhow!(tr!(
            "'{}' 下没有仓库（缺少 .git 或 .hg 目录）。",
            "No repository found at '{}'. Expected .git or .hg directory.",
            path.display()
        )))
    }
}

/// Initialize a new Git repository.
pub fn init(path: &Path) -> Result<Box<dyn Scm>> {
    Ok(Box::new(GitScm::init(path)?))
}

/// Clone a repository from a URL.
pub fn clone(url: &str, path: &Path) -> Result<Box<dyn Scm>> {
    Ok(Box::new(GitScm::clone(url, path)?))
}

/// Clone a Git repository without file content, checking out only root files.
pub fn clone_sparse(url: &str, path: &Path) -> Result<Box<dyn Scm>> {
    Ok(Box::new(GitScm::clone_sparse(url, path)?))
}

/// Initialize a new repository with the specified backend.
///
/// This is useful for parameterized testing where you want to test
/// the same operations against different SCM backends.
#[allow(dead_code)]
pub fn init_with_backend(path: &Path, backend: Backend) -> Result<Box<dyn Scm>> {
    match backend {
        Backend::Git => Ok(Box::new(GitScm::init(path)?)),
        Backend::Mercurial => Ok(Box::new(HgScm::init(path)?)),
    }
}

/// Detect which backend a repository uses.
///
/// Returns `None` if the path is not a repository.
pub fn detect_backend(path: &Path) -> Option<Backend> {
    if path.join(".git").exists() {
        Some(Backend::Git)
    } else if path.join(".hg").exists() {
        Some(Backend::Mercurial)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_is_repo() {
        let temp = TempDir::new().unwrap();
        assert!(!is_repo(temp.path()));

        std::fs::create_dir(temp.path().join(".git")).unwrap();
        assert!(is_repo(temp.path()));
    }

    #[test]
    fn test_open_non_repo_fails() {
        let temp = TempDir::new().unwrap();
        assert!(open(temp.path()).is_err());
    }
}
