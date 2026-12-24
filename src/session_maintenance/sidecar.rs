//! Moving a session's companion directory (`<session_id>/`: subagents, tool results)
//! between the Claude tree and the recycle store.
//!
//! Every step is safe to repeat: copies never overwrite, and a source file is only
//! removed once an identical copy exists on the other side. That lets the recycle
//! journal finish or undo an interrupted move by running the same steps again.

use crate::atomic_file::sync_parent_directory;
use crate::path_security::{safe_join_within_root, validate_directory_candidate};
use crate::session_cache::fingerprint_file;
use crate::tr;
use anyhow::{Context, Result};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tempfile::NamedTempFile;
use walkdir::WalkDir;

/// Free space that must remain on a volume after copying to it.
const SPACE_MARGIN: u64 = 256 * 1024 * 1024;

/// Totals of a companion directory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TreeStats {
    pub bytes: u64,
    /// Newest modification of any file below the directory.
    pub newest: Option<SystemTime>,
}

/// Path of a session's companion directory, relative to the same root as its JSONL file.
pub(crate) fn sidecar_relative_path(session_relative: &Path) -> PathBuf {
    session_relative.with_extension("")
}

/// Path of the recycled companion directory, beside the recycled JSONL file.
pub(crate) fn recycled_sidecar_relative_path(recycle_relative: &Path) -> PathBuf {
    recycle_relative.with_extension("sidecar")
}

/// Return the directory when it exists, rejecting links and anything else in its place.
pub(crate) fn existing_directory(root: &Path, relative: &Path) -> Result<Option<PathBuf>> {
    let path = safe_join_within_root(root, relative)?;
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            anyhow::bail!(
                "session directory is not a real directory: {}",
                path.display()
            )
        }
        Ok(_) => {
            validate_directory_candidate(root, &path)?;
            Ok(Some(path))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("inspect {}", path.display())),
    }
}

/// Measure a companion directory without following links.
pub(crate) fn tree_stats(directory: &Path) -> Result<TreeStats> {
    let mut stats = TreeStats::default();
    for entry in WalkDir::new(directory).follow_links(false) {
        let entry = entry?;
        if entry.file_type().is_file() {
            let metadata = entry.metadata()?;
            stats.bytes = stats.bytes.saturating_add(metadata.len());
            stats.newest = stats.newest.max(metadata.modified().ok());
        }
    }
    Ok(stats)
}

/// Whether moving between two existing paths needs a copy.
pub(crate) fn crosses_volumes(left: &Path, right: &Path) -> Result<bool> {
    if super::recycle::force_copy_fallback() {
        return Ok(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(fs::metadata(left)?.dev() != fs::metadata(right)?.dev())
    }
    #[cfg(not(unix))]
    {
        Ok(fs::canonicalize(left)?.components().next()
            != fs::canonicalize(right)?.components().next())
    }
}

/// Fail when `needed` more bytes would not comfortably fit on the volume of `directory`.
pub(crate) fn ensure_space(directory: &Path, needed: u64) -> Result<()> {
    let available = available_space(directory)?;
    if needed.saturating_add(SPACE_MARGIN) > available {
        anyhow::bail!(tr!(
            "空间不足：需要 {}，{} 所在磁盘剩余 {}（至少留出 {}），未移动任何文件",
            "Not enough space: {} needed, the disk holding {} has {} left (at least {} must stay free); no files were moved",
            crate::session_cleanup::format_bytes(needed),
            directory.display(),
            crate::session_cleanup::format_bytes(available),
            crate::session_cleanup::format_bytes(SPACE_MARGIN)
        ));
    }
    Ok(())
}

fn available_space(directory: &Path) -> Result<u64> {
    #[cfg(debug_assertions)]
    if let Some(value) = std::env::var_os("CCS_TEST_MAINTENANCE_FREE_BYTES") {
        return value
            .to_str()
            .and_then(|value| value.parse().ok())
            .context("invalid CCS_TEST_MAINTENANCE_FREE_BYTES");
    }
    fs4::available_space(directory)
        .with_context(|| format!("read free space of {}", directory.display()))
}

/// Make every file of `source` present in `destination`, by rename when possible.
///
/// After a copy the source is still complete; [`remove_copied`] drops it later.
pub(crate) fn transfer(source: &Path, destination: &Path) -> Result<()> {
    let parent = destination
        .parent()
        .context("session directory has no parent")?;
    fs::create_dir_all(parent)?;
    if !destination.exists() && !crosses_volumes(source, parent)? {
        fs::rename(source, destination).with_context(|| {
            format!(
                "move session directory {} to {}",
                source.display(),
                destination.display()
            )
        })?;
        sync_parent_directory(parent)?;
        return sync_parent_directory(source.parent().context("session directory has no parent")?);
    }
    if let Some(path) = first_conflict(source, destination)? {
        anyhow::bail!(
            "session directory already holds different content: {}",
            path.display()
        );
    }
    copy_missing(source, destination)?;
    sync_parent_directory(parent)
}

/// First path that exists on both sides with different content.
pub(crate) fn first_conflict(source: &Path, destination: &Path) -> Result<Option<PathBuf>> {
    if fs::symlink_metadata(destination).is_err() {
        return Ok(None);
    }
    for entry in WalkDir::new(source).follow_links(false) {
        let entry = entry?;
        let target = destination.join(entry.path().strip_prefix(source)?);
        if fs::symlink_metadata(&target).is_ok() && !same_item(entry.path(), &target)? {
            return Ok(Some(target));
        }
    }
    Ok(None)
}

/// Remove everything from `source` that `kept` holds identically; returns whether
/// `source` is gone. Differing or additional files stay where they are.
pub(crate) fn remove_copied(source: &Path, kept: &Path) -> Result<bool> {
    for entry in WalkDir::new(source)
        .follow_links(false)
        .contents_first(true)
    {
        let entry = entry?;
        let path = entry.path();
        let counterpart = kept.join(path.strip_prefix(source)?);
        if entry.file_type().is_dir() {
            match fs::remove_dir(path) {
                Ok(()) => {}
                // Something inside was kept on purpose.
                Err(_) if fs::read_dir(path)?.next().is_some() => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("remove {}", path.display()))
                }
            }
        } else if fs::symlink_metadata(&counterpart).is_ok()
            && (same_file_version(path, &counterpart)? || same_item(path, &counterpart)?)
        {
            fs::remove_file(path).with_context(|| format!("remove {}", path.display()))?;
        }
    }
    let gone = !source.exists();
    if gone {
        sync_parent_directory(source.parent().context("session directory has no parent")?)?;
    }
    Ok(gone)
}

/// Permanently delete a recycled companion directory.
pub(crate) fn delete_recycled(recycle_root: &Path, recycle_relative: &Path) -> Result<()> {
    let relative = recycled_sidecar_relative_path(recycle_relative);
    if let Some(path) = existing_directory(recycle_root, &relative)? {
        fs::remove_dir_all(&path).with_context(|| format!("remove {}", path.display()))?;
        sync_parent_directory(path.parent().context("session directory has no parent")?)?;
    }
    Ok(())
}

fn copy_missing(source: &Path, destination: &Path) -> Result<()> {
    let mut directories = Vec::new();
    for entry in WalkDir::new(source).follow_links(false) {
        let entry = entry?;
        let path = entry.path();
        let target = destination.join(path.strip_prefix(source)?);
        let file_type = entry.file_type();
        if file_type.is_dir() {
            if !target.exists() {
                fs::create_dir(&target)?;
                directories.push((target, entry.metadata()?.permissions()));
            }
        } else if fs::symlink_metadata(&target).is_ok() {
            // `first_conflict` already proved it identical.
        } else if file_type.is_symlink() {
            copy_link(path, &target)?;
        } else if file_type.is_file() {
            copy_file(path, &target)?;
        } else {
            anyhow::bail!("unsupported file in session directory: {}", path.display());
        }
    }
    // Deepest first, once their contents are in place: a read-only directory
    // could not have been filled otherwise.
    for (directory, permissions) in directories.into_iter().rev() {
        flush(&File::open(&directory)?)?;
        fs::set_permissions(&directory, permissions)?;
    }
    Ok(())
}

fn copy_file(source: &Path, target: &Path) -> Result<()> {
    let before = fs::metadata(source)?;
    let mut temp = NamedTempFile::new_in(target.parent().context("file has no parent")?)?;
    std::io::copy(&mut File::open(source)?, temp.as_file_mut())
        .with_context(|| format!("copy {}", source.display()))?;
    if fingerprint_file(source)?.digest != fingerprint_file(temp.path())?.digest {
        anyhow::bail!("file changed while copying: {}", source.display());
    }
    temp.as_file().set_modified(before.modified()?)?;
    temp.as_file().set_permissions(before.permissions())?;
    flush(temp.as_file())?;
    temp.persist_noclobber(target)
        .map_err(|error| error.error)
        .with_context(|| format!("create {}", target.display()))?;
    Ok(())
}

/// Hand data to the drive. The directory sync closing each transfer issues the full
/// barrier; paying for one per file would take minutes on large sessions.
fn flush(file: &File) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: the descriptor belongs to `file`, which outlives the call.
        if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        // Directories cannot be flushed through a read-only handle here.
        if file.metadata()?.is_file() {
            file.sync_all()?;
        }
        Ok(())
    }
}

#[cfg(unix)]
fn copy_link(source: &Path, target: &Path) -> Result<()> {
    std::os::unix::fs::symlink(fs::read_link(source)?, target)
        .with_context(|| format!("create link {}", target.display()))
}

#[cfg(not(unix))]
fn copy_link(source: &Path, _target: &Path) -> Result<()> {
    anyhow::bail!(
        "cannot move link in session directory: {}",
        source.display()
    )
}

/// Copies keep size and mtime, so equality means the source was not touched since.
fn same_file_version(left: &Path, right: &Path) -> Result<bool> {
    let (left, right) = (fs::symlink_metadata(left)?, fs::symlink_metadata(right)?);
    Ok(left.is_file()
        && right.is_file()
        && left.len() == right.len()
        && left.modified()? == right.modified()?)
}

fn same_item(left: &Path, right: &Path) -> Result<bool> {
    let (left_meta, right_meta) = (fs::symlink_metadata(left)?, fs::symlink_metadata(right)?);
    if left_meta.is_dir() || right_meta.is_dir() {
        return Ok(left_meta.is_dir() && right_meta.is_dir());
    }
    if left_meta.file_type().is_symlink() || right_meta.file_type().is_symlink() {
        return Ok(left_meta.file_type().is_symlink()
            && right_meta.file_type().is_symlink()
            && fs::read_link(left)? == fs::read_link(right)?);
    }
    Ok(left_meta.is_file()
        && right_meta.is_file()
        && left_meta.len() == right_meta.len()
        && fingerprint_file(left)?.digest == fingerprint_file(right)?.digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample(root: &Path) -> PathBuf {
        let source = root.join("session");
        fs::create_dir_all(source.join("subagents")).unwrap();
        fs::create_dir_all(source.join("empty")).unwrap();
        fs::write(source.join("subagents/agent.jsonl"), b"agent").unwrap();
        fs::write(source.join("result.txt"), b"result").unwrap();
        source
    }

    #[test]
    fn copied_tree_keeps_content_and_mtime_and_source_is_removed_after() {
        let temp = tempdir().unwrap();
        let source = sample(temp.path());
        let modified = fs::metadata(source.join("result.txt")).unwrap().modified();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/nowhere/outside", source.join("link")).unwrap();
        let target = temp.path().join("target");
        copy_missing(&source, &target).unwrap();
        assert!(source.join("subagents/agent.jsonl").exists());
        assert_eq!(
            fs::metadata(target.join("result.txt"))
                .unwrap()
                .modified()
                .unwrap(),
            modified.unwrap()
        );
        assert!(target.join("empty").is_dir());
        #[cfg(unix)]
        assert_eq!(
            fs::read_link(target.join("link")).unwrap(),
            Path::new("/nowhere/outside")
        );
        assert!(remove_copied(&source, &target).unwrap());
        assert!(!source.exists());
        assert_eq!(
            fs::read(target.join("subagents/agent.jsonl")).unwrap(),
            b"agent"
        );
    }

    #[test]
    fn interrupted_copy_resumes_and_conflicts_never_overwrite() {
        let temp = tempdir().unwrap();
        let source = sample(temp.path());
        let target = temp.path().join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("result.txt"), b"result").unwrap();
        transfer(&source, &target).unwrap();
        assert_eq!(
            fs::read(target.join("subagents/agent.jsonl")).unwrap(),
            b"agent"
        );

        fs::write(source.join("result.txt"), b"newer").unwrap();
        assert!(transfer(&source, &target).is_err());
        assert_eq!(fs::read(target.join("result.txt")).unwrap(), b"result");
        assert!(!remove_copied(&source, &target).unwrap());
        assert_eq!(fs::read(source.join("result.txt")).unwrap(), b"newer");
        assert!(!source.join("subagents").exists());
    }

    #[cfg(unix)]
    #[test]
    fn linked_session_directory_is_rejected() {
        let temp = tempdir().unwrap();
        sample(temp.path());
        std::os::unix::fs::symlink(temp.path().join("session"), temp.path().join("link")).unwrap();
        assert!(existing_directory(temp.path(), Path::new("link")).is_err());
        assert!(existing_directory(temp.path(), Path::new("absent"))
            .unwrap()
            .is_none());
    }
}
