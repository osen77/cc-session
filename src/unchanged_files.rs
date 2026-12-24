//! Results derived from a file's content, reused while the file is provably the same.
//!
//! The session index trusts size and mtime only for files older than a day. Files that
//! may be active need stronger evidence: inode, length and nanosecond mtime *and* ctime. Every write
//! moves ctime and programs cannot set it back, so equal evidence means equal content.

use serde::de::DeserializeOwned;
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

/// Values by path. Losing the file only costs time.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct UnchangedFiles<V> {
    /// Values computed by another version may mean something else.
    version: String,
    files: HashMap<PathBuf, (Evidence, V)>,
}

impl<V> Default for UnchangedFiles<V> {
    fn default() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            files: HashMap::new(),
        }
    }
}

impl<V: Serialize + DeserializeOwned> UnchangedFiles<V> {
    pub(crate) fn load(file: &Path) -> Self {
        std::fs::read(file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
            .filter(|stored| stored.version == env!("CARGO_PKG_VERSION"))
            .unwrap_or_default()
    }

    pub(crate) fn save(&self, file: &Path) {
        if let Err(error) = persist_json_atomic(file, self) {
            log::debug!("Cannot keep {}: {error:#}", file.display());
        }
    }

    /// The value for `path`, if the file is still the one it was derived from.
    pub(crate) fn get(&self, path: &Path, metadata: &Metadata) -> Option<&V> {
        let (evidence, value) = self.files.get(path)?;
        (Some(evidence) == Evidence::of(metadata).as_ref()).then_some(value)
    }

    /// Take over the entries of `fresh` and drop those of files that no longer exist.
    /// Returns whether anything was taken over.
    pub(crate) fn absorb(&mut self, fresh: Self) -> bool {
        if fresh.files.is_empty() {
            return false;
        }
        self.files.extend(fresh.files);
        self.files.retain(|path, _| std::fs::symlink_metadata(path).is_ok());
        true
    }

    /// Keep a value derived between the two observations of the file.
    pub(crate) fn insert(&mut self, path: &Path, before: &Metadata, after: &Metadata, value: V) {
        if let (Some(before), Some(after)) = (Evidence::of(before), Evidence::of(after)) {
            if before == after && after.settled() {
                self.files.insert(path.to_path_buf(), (after, value));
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
    fn remember(store: &mut UnchangedFiles<String>, path: &Path) {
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
        let mut store = UnchangedFiles::<String>::default();
        remember(&mut store, &path);
        let before = fs::symlink_metadata(&path).unwrap();
        assert_eq!(store.get(&path, &before), Some(&"digest".to_string()));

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
        let mut store = UnchangedFiles::<String>::default();
        remember(&mut store, &path);
        let other = temp.path().join("other");
        fs::write(&other, "bbbb").unwrap();
        fs::rename(&other, &path).unwrap();
        assert_eq!(store.get(&path, &fs::symlink_metadata(&path).unwrap()), None);
    }

    #[test]
    fn absorbing_keeps_other_files_and_drops_deleted_ones() {
        let temp = tempfile::tempdir().unwrap();
        let [one, two, gone] = ["one", "two", "gone"].map(|name| temp.path().join(name));
        let mut store = UnchangedFiles::<String>::default();
        for path in [&one, &gone] {
            fs::write(path, "aaaa").unwrap();
            remember(&mut store, path);
        }
        fs::remove_file(&gone).unwrap();
        assert!(!store.absorb(UnchangedFiles::default()));

        fs::write(&two, "aaaa").unwrap();
        let mut fresh = UnchangedFiles::<String>::default();
        remember(&mut fresh, &two);
        assert!(store.absorb(fresh));
        let mut kept: Vec<_> = store.files.into_keys().collect();
        kept.sort();
        assert_eq!(kept, [one, two]);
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
        let mut store = UnchangedFiles::<String>::default();
        store.insert(&path, &metadata, &metadata, "digest".to_string());
        assert_eq!(store.get(&path, &metadata), None);
    }

    #[test]
    fn values_of_another_version_are_dropped() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("s.jsonl");
        fs::write(&path, "aaaa").unwrap();
        let file = temp.path().join("store.json");
        let mut store = UnchangedFiles::<String>::default();
        remember(&mut store, &path);
        store.save(&file);
        assert_eq!(UnchangedFiles::<String>::load(&file), store);
        store.version = "0.0.0".to_string();
        store.save(&file);
        assert!(UnchangedFiles::<String>::load(&file).files.is_empty());
    }
}
