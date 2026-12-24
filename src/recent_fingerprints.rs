//! Content fingerprints of recently modified session files, reused while the file is
//! provably the same.
//!
//! The session index trusts size and mtime only for files older than a day. Active files
//! need stronger evidence: inode, length and nanosecond mtime *and* ctime. Every write
//! moves ctime and programs cannot set it back, so equal evidence means equal content.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::Metadata;
use std::path::{Path, PathBuf};

use crate::atomic_file::persist_json_atomic;

/// A file changed this recently may change again within one tick of a coarse file
/// system clock, so its fingerprint is not kept.
#[cfg(unix)]
const SETTLED_SECS: i64 = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Evidence {
    device: u64,
    inode: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Evidence {
    #[cfg(unix)]
    fn of(metadata: &Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            len: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    /// No change time to rely on: such files are always read.
    #[cfg(not(unix))]
    fn of(_metadata: &Metadata) -> Option<Self> {
        None
    }

    #[cfg(unix)]
    fn settled(&self) -> bool {
        let now = chrono::Utc::now().timestamp();
        now - self.changed.0.max(self.modified.0) >= SETTLED_SECS
    }

    #[cfg(not(unix))]
    fn settled(&self) -> bool {
        false
    }
}

/// Fingerprints by canonical path. Losing the file only costs time.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct RecentFingerprints {
    files: HashMap<PathBuf, (Evidence, String)>,
}

impl RecentFingerprints {
    fn file(config_dir: &Path) -> PathBuf {
        config_dir.join("recent-fingerprints.json")
    }

    pub(crate) fn load(config_dir: &Path) -> Self {
        std::fs::read(Self::file(config_dir))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub(crate) fn save(&self, config_dir: &Path) {
        if let Err(error) = persist_json_atomic(&Self::file(config_dir), self) {
            log::debug!("Cannot keep recent fingerprints: {error:#}");
        }
    }

    /// The fingerprint of `path`, if the file is still the one it was measured on.
    pub(crate) fn get(&self, path: &Path, metadata: &Metadata) -> Option<&str> {
        let (evidence, digest) = self.files.get(path)?;
        (Some(evidence) == Evidence::of(metadata).as_ref()).then_some(digest.as_str())
    }

    /// Keep a fingerprint measured between the two observations of the file.
    pub(crate) fn insert(
        &mut self,
        path: &Path,
        before: &Metadata,
        after: &Metadata,
        digest: &str,
    ) {
        if let (Some(before), Some(after)) = (Evidence::of(before), Evidence::of(after)) {
            if before == after && after.settled() {
                self.files
                    .insert(path.to_path_buf(), (after, digest.to_string()));
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, SystemTime};

    /// Evidence as if the file had settled long ago; ctime cannot be set from a test.
    fn remember(store: &mut RecentFingerprints, path: &Path) {
        let evidence = Evidence::of(&fs::symlink_metadata(path).unwrap()).unwrap();
        store
            .files
            .insert(path.to_path_buf(), (evidence, "digest".to_string()));
    }

    #[test]
    fn a_rewrite_with_the_same_length_and_restored_mtime_is_noticed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("s.jsonl");
        fs::write(&path, "aaaa").unwrap();
        let mut store = RecentFingerprints::default();
        remember(&mut store, &path);
        let before = fs::symlink_metadata(&path).unwrap();
        assert_eq!(store.get(&path, &before), Some("digest"));

        std::thread::sleep(Duration::from_millis(20));
        fs::write(&path, "bbbb").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(before.modified().unwrap())
            .unwrap();
        let after = fs::symlink_metadata(&path).unwrap();
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        assert_eq!(store.get(&path, &after), None);
    }

    #[test]
    fn a_replaced_file_is_noticed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("s.jsonl");
        fs::write(&path, "aaaa").unwrap();
        let mut store = RecentFingerprints::default();
        remember(&mut store, &path);
        let other = temp.path().join("other");
        fs::write(&other, "bbbb").unwrap();
        fs::rename(&other, &path).unwrap();
        assert_eq!(store.get(&path, &fs::symlink_metadata(&path).unwrap()), None);
    }

    #[test]
    fn a_file_that_just_changed_is_not_kept() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("s.jsonl");
        fs::write(&path, "aaaa").unwrap();
        // An old mtime does not hide the recent change.
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        let metadata = fs::symlink_metadata(&path).unwrap();
        let mut store = RecentFingerprints::default();
        store.insert(&path, &metadata, &metadata, "digest");
        assert_eq!(store.get(&path, &metadata), None);
    }
}
