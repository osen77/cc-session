use anyhow::{Context, Result};
use colored::Colorize;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::filter::FilterConfig;
use crate::parser::ConversationSession;
use crate::path_security::{validate_directory_root, validate_regular_candidate};
use crate::session_diagnostics::{is_subagent_transcript, legacy_walk_entry};
use crate::tr;
use crate::unchanged_files::UnchangedFiles;

/// Threshold for warning about large conversation files (10 MB)
pub(crate) const LARGE_FILE_WARNING_THRESHOLD: u64 = 10 * 1024 * 1024;

/// Get the Claude Code projects directory
pub(crate) fn claude_projects_dir() -> Result<PathBuf> {
    let home = dirs::home_dir().context("Failed to get home directory")?;
    Ok(home.join(".claude").join("projects"))
}

/// What deduplication needs to know about a discovered session.
pub(crate) trait DiscoveredSession {
    fn session_id(&self) -> &str;
    fn file_path(&self) -> &str;
    fn message_count(&self) -> usize;
}

/// Version of a file that parsed without a malformed line.
///
/// Claude Code only appends, so an unchanged length and time mean unchanged content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceVersion {
    len: u64,
    modified: std::time::SystemTime,
}

impl SourceVersion {
    pub(crate) fn of(path: &Path) -> Option<Self> {
        Self::from_metadata(&fs::symlink_metadata(path).ok()?)
    }

    fn from_metadata(metadata: &fs::Metadata) -> Option<Self> {
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok()?,
        })
    }
}

/// Digest the session files at `physical` paths, naming each by its `logical` path.
///
/// Digests are kept in `store` below the config directory, so a file is parsed again only
/// after it changed. Unparseable files are left out; the order of the rest is preserved.
fn digest_files(store: &str, files: Vec<(PathBuf, PathBuf)>) -> Vec<SessionDigest> {
    use rayon::prelude::*;
    let store = crate::config::ConfigManager::config_dir()
        .ok()
        .map(|config_dir| config_dir.join(store));
    let known: UnchangedFiles<SessionDigest> = store
        .as_deref()
        .map(UnchangedFiles::load)
        .unwrap_or_default();
    let digested: Vec<_> = files
        .into_par_iter()
        .filter_map(|(physical, logical)| {
            let before = fs::symlink_metadata(&physical).ok()?;
            let mut digest = match known.get(&physical, &before) {
                Some(digest) => SessionDigest {
                    source: SourceVersion::from_metadata(&before),
                    ..digest.clone()
                },
                None => match parse_with_source(&physical) {
                    Ok((session, source)) => SessionDigest {
                        source,
                        ..session.into()
                    },
                    Err(_) => {
                        log::warn!(target: crate::logger::SCAN_DIAGNOSTICS_TARGET, "Claude session discovery skipped an unparseable file");
                        return None;
                    }
                },
            };
            digest.file_path = logical.to_string_lossy().into_owned();
            let after = fs::symlink_metadata(&physical).ok();
            Some((physical, before, after, digest))
        })
        .collect();

    let mut kept = UnchangedFiles::default();
    for (physical, before, after, digest) in &digested {
        // Without a source the file has malformed lines and must be looked at again.
        if let (Some(after), Some(_)) = (after, digest.source) {
            kept.insert(physical, before, after, SessionDigest { source: None, ..digest.clone() });
        }
    }
    if let Some(store) = store.filter(|_| kept != known) {
        kept.save(&store);
    }
    digested.into_iter().map(|(_, _, _, digest)| digest).collect()
}

/// Parse a session, noting the file version before reading it.
fn parse_with_source(path: &Path) -> Result<(ConversationSession, Option<SourceVersion>)> {
    let source = SourceVersion::of(path);
    let outcome = ConversationSession::from_file_with_report(path)?;
    Ok((outcome.value, source.filter(|_| outcome.malformed_lines == 0)))
}

impl DiscoveredSession for ConversationSession {
    fn session_id(&self) -> &str {
        &self.session_id
    }
    fn file_path(&self) -> &str {
        &self.file_path
    }
    fn message_count(&self) -> usize {
        ConversationSession::message_count(self)
    }
}

/// The facts push and pull need to compare a session, without its transcript in memory.
///
/// Holding every parsed transcript at once took more than 10 GB on a real history;
/// only the few sessions that changed are parsed again for writing.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct SessionDigest {
    pub(crate) session_id: String,
    pub(crate) file_path: String,
    pub(crate) project_name: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) message_count: usize,
    pub(crate) latest_timestamp: Option<String>,
    pub(crate) content_hash: String,
    /// Set when the file parsed completely, to recognize it as unchanged later.
    #[serde(skip)]
    pub(crate) source: Option<SourceVersion>,
}

impl From<ConversationSession> for SessionDigest {
    fn from(session: ConversationSession) -> Self {
        Self {
            source: None,
            project_name: session.project_name().map(str::to_string),
            cwd: session.cwd().map(str::to_string),
            message_count: session.message_count(),
            latest_timestamp: session.latest_timestamp(),
            content_hash: session.content_hash(),
            session_id: session.session_id,
            file_path: session.file_path,
        }
    }
}

impl DiscoveredSession for SessionDigest {
    fn session_id(&self) -> &str {
        &self.session_id
    }
    fn file_path(&self) -> &str {
        &self.file_path
    }
    fn message_count(&self) -> usize {
        self.message_count
    }
}

/// Keep one entry per session ID: the canonical `<session_id>.jsonl` wins over
/// KeepBoth/conflict copies, then the entry with more messages, then the first seen.
pub(crate) fn dedup_sessions<T: DiscoveredSession>(sessions: impl IntoIterator<Item = T>) -> Vec<T> {
    fn rank<T: DiscoveredSession>(session: &T) -> (bool, usize) {
        let canonical = Path::new(session.file_path())
            .file_stem()
            .and_then(|stem| stem.to_str())
            == Some(session.session_id());
        (canonical, session.message_count())
    }
    let mut by_id: HashMap<String, T> = HashMap::new();
    for session in sessions {
        match by_id.entry(session.session_id().to_string()) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(session);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                if rank(&session) > rank(slot.get()) {
                    slot.insert(session);
                }
            }
        }
    }
    by_id.into_values().collect()
}

/// Discover all conversation sessions below `base_path`, one per session ID.
pub(crate) fn discover_sessions(
    base_path: &Path,
    filter: &FilterConfig,
) -> Result<Vec<ConversationSession>> {
    // Parsing dominates the cost and each file is independent; parse in parallel.
    // par_iter + collect preserves candidate order, which dedup uses to break ties.
    use rayon::prelude::*;
    let sessions: Vec<ConversationSession> = collect_session_candidates(base_path, filter)
        .par_iter()
        .filter_map(|path| match ConversationSession::from_file(path) {
            Ok(session) => Some(session),
            Err(_) => {
                log::warn!(target: crate::logger::SCAN_DIAGNOSTICS_TARGET, "legacy Claude session discovery skipped an unparseable file");
                None
            }
        })
        .collect();
    Ok(dedup_sessions(sessions))
}

/// Digests of the sessions in the sync repository, one per session ID.
pub(crate) fn discover_repo_digests(
    base_path: &Path,
    filter: &FilterConfig,
) -> Result<Vec<SessionDigest>> {
    let files = collect_session_candidates(base_path, filter)
        .into_iter()
        .map(|path| (path.clone(), path))
        .collect();
    Ok(dedup_sessions(digest_files("digests-repo.json", files)))
}

/// Claude-only discovery: mappings never authorize paths in the sync repository.
pub(crate) fn discover_local_digests(
    roots: &[crate::project_roots::ResolvedProjectRoot],
    filter: &FilterConfig,
    strict: bool,
) -> Result<Vec<SessionDigest>> {
    let mut candidates = Vec::new();
    for root in roots {
        for entry in WalkDir::new(&root.physical_root).follow_links(false) {
            let entry = entry.context("failed to enumerate local session snapshot")?;
            if !entry.file_type().is_file()
                || entry.path().extension().and_then(|s| s.to_str()) != Some("jsonl")
            {
                continue;
            }
            let relative = entry.path().strip_prefix(&root.physical_root)?;
            if is_subagent_transcript(relative) {
                continue;
            }
            validate_regular_candidate(&root.physical_root, entry.path())?;
            let logical = root.logical_root.join(relative);
            if !filter.should_include(&logical) {
                continue;
            }
            super::push_diagnostics::candidate();
            candidates.push((entry.into_path(), logical));
        }
    }

    if !strict {
        return Ok(dedup_sessions(digest_files("digests-local.json", candidates)));
    }

    // Unattended runs upload only what they read completely just now.
    use rayon::prelude::*;
    let started = std::time::Instant::now();
    let parsed = candidates
        .into_par_iter()
        .map(|(physical, logical)| {
            let bytes = fs::metadata(&physical).map(|metadata| metadata.len()).unwrap_or(0);
            let mut digest = SessionDigest::from(ConversationSession::from_stable_snapshot(&physical)?);
            // Logical identity is stable across disk moves; consumers resolve before I/O.
            digest.file_path = logical.to_string_lossy().into_owned();
            Ok((digest, bytes))
        })
        .collect::<Result<Vec<_>>>()?;
    parsed.iter().for_each(|_| super::push_diagnostics::parsed()); // counted per thread
    super::push_diagnostics::snapshot(
        parsed.iter().map(|(_, bytes)| bytes).sum(),
        started.elapsed(),
    );
    Ok(dedup_sessions(parsed.into_iter().map(|(digest, _)| digest)))
}

/// Walk `base_path` and return the validated `.jsonl` candidates, applying the
/// same filter and path-security checks as `discover_sessions`.
pub(crate) fn collect_session_candidates(base_path: &Path, filter: &FilterConfig) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for entry in WalkDir::new(base_path).follow_links(false).into_iter() {
        let Some(entry) = legacy_walk_entry(entry, "claude") else {
            continue;
        };
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        if path.strip_prefix(base_path).is_ok_and(is_subagent_transcript)
            || !filter.should_include(path)
        {
            continue;
        }
        if validate_regular_candidate(base_path, path).is_err() {
            continue;
        }
        candidates.push(path.to_path_buf());
    }
    candidates
}

/// Count distinct sessions without fully parsing each file.
///
/// Mirrors `discover_sessions`' walk, filter and dedup semantics, but reads each
/// file only until its session ID is found (usually the first line), falling back
/// to the filename stem like the full parser does. Files that error before a
/// session ID is found are skipped, matching discovery's skip of unparseable
/// files. Intended for display counts (`ccs status`); sync flows that need the
/// session content must keep using `discover_sessions`.
pub(crate) fn count_unique_sessions(base_path: &Path, filter: &FilterConfig) -> Result<usize> {
    let mut ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for path in collect_session_candidates(base_path, filter) {
        match crate::parser::first_entry_value(&path, |entry| entry.session_id.clone()) {
            Ok(Some(id)) => {
                ids.insert(id);
            }
            Ok(None) => {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    ids.insert(stem.to_string());
                }
            }
            Err(_) => {
                log::warn!(target: crate::logger::SCAN_DIAGNOSTICS_TARGET, "session count skipped an unreadable file");
            }
        }
    }
    Ok(ids.len())
}

/// Count sessions across already-authorized Claude project roots.
///
/// The physical roots are supplied by the root resolver so an external whole
/// root never gets treated as a logical symlink directory. Returned identities
/// still follow the logical project path used by callers.
pub(crate) fn count_unique_sessions_in_roots(
    roots: &[crate::project_roots::ResolvedProjectRoot],
    filter: &FilterConfig,
) -> Result<usize> {
    let mut ids = std::collections::HashSet::new();
    for root in roots {
        for entry in WalkDir::new(&root.physical_root).follow_links(false) {
            let Some(entry) = legacy_walk_entry(entry, "claude") else {
                continue;
            };
            let path = entry.path();
            // Claude creates symlinked subagent transcripts for forked sessions;
            // skip non-regular entries like the discovery walk instead of failing.
            if !entry.file_type().is_file()
                || path.extension().and_then(|s| s.to_str()) != Some("jsonl")
            {
                continue;
            }
            let relative = path.strip_prefix(&root.physical_root)?;
            if is_subagent_transcript(relative) {
                continue;
            }
            validate_regular_candidate(&root.physical_root, path)?;
            if !filter.should_include(&root.logical_root.join(relative)) {
                continue;
            }
            match crate::parser::first_entry_value(path, |entry| entry.session_id.clone()) {
                Ok(Some(id)) => {
                    ids.insert(id);
                }
                Ok(None) => {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        ids.insert(stem.to_string());
                    }
                }
                Err(_) => {
                    log::warn!(target: crate::logger::SCAN_DIAGNOSTICS_TARGET, "session count skipped an unreadable file");
                }
            }
        }
    }
    Ok(ids.len())
}

/// Check for large conversation files and emit warnings
///
/// This helps users identify conversations that may be bloated with excessive
/// file history, token usage, or other data. Large conversations can slow down
/// sync operations and consume significant disk space.
///
/// # Arguments
/// * `file_paths` - Iterator of file paths to check
pub(crate) fn warn_large_files<P, I>(file_paths: I)
where
    P: AsRef<Path>,
    I: IntoIterator<Item = P>,
{
    for path in file_paths {
        let path = path.as_ref();

        if let Ok(metadata) = fs::metadata(path) {
            let size = metadata.len();

            if size >= LARGE_FILE_WARNING_THRESHOLD {
                let size_mb = size as f64 / (1024.0 * 1024.0);
                println!(
                    "{}",
                    tr!(
                        "  {} 会话文件较大: {}（{:.1} MB）",
                        "  {} Large conversation file detected: {} ({:.1} MB)",
                        "⚠️ ".yellow().bold(),
                        path.file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("unknown"),
                        size_mb
                    )
                );
                println!(
                    "     {}",
                    tr!(
                        "归档或清理这个会话可以加快同步",
                        "Consider archiving or cleaning up this conversation to improve sync performance"
                    )
                        .dimmed()
                );
            }
        }
    }
}

/// Extract project name from Claude's encoded project directory name.
///
/// Claude encodes project paths by replacing '/' with '-', so a project at
/// `/Users/abc/Documents/GitHub/myproject` becomes `-Users-abc-Documents-GitHub-myproject`.
/// This function extracts the last segment (the actual project name).
///
/// # Examples
/// - Input: `-Users-abc-Documents-GitHub-myproject` -> Output: `myproject`
/// - Input: `myproject` -> Output: `myproject`
/// - Input: `-root-projects-test` -> Output: `test`
pub fn extract_project_name(encoded_path: &str) -> &str {
    // The encoded path uses '-' as separator (from path encoding)
    // Take the last non-empty segment
    encoded_path
        .rsplit('-')
        .find(|s| !s.is_empty())
        .unwrap_or(encoded_path)
}

pub(crate) fn find_mapped_local_project_by_name(
    projects: &Path,
    mappings: &[crate::project_roots::ProjectRootMapping],
    name: &str,
) -> Result<Option<PathBuf>> {
    let roots = crate::project_roots::enumerate(projects, mappings)?;
    Ok(match local_projects_by_name(&roots).remove(name) {
        Some(mut matches) if matches.len() == 1 => matches.pop(),
        _ => None,
    })
}

/// Local project directories by the name they have in the sync repository.
///
/// No entry means the project is absent on this device; more than one directory
/// means the name is ambiguous. Build it once per operation: it reads every project.
pub(crate) fn local_projects_by_name(
    roots: &[crate::project_roots::ResolvedProjectRoot],
) -> HashMap<String, Vec<PathBuf>> {
    use rayon::prelude::*;
    let names: Vec<Option<String>> = roots
        .par_iter()
        .map(|root| {
            get_project_name_from_dir(&root.physical_root).or_else(|| {
                (!root.project_dir.ends_with('-'))
                    .then(|| extract_project_name(&root.project_dir).to_string())
            })
        })
        .collect();
    let mut projects: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for (root, name) in roots.iter().zip(names) {
        if let Some(name) = name {
            projects.entry(name).or_default().push(root.logical_root.clone());
        }
    }
    projects
}

/// Choose among the local directories of project `name` for a session started in `cwd`.
///
/// Several directories share a name when a project has worktrees or two projects end in
/// the same path component. `None` means the choice is a guess.
pub(crate) fn pick_local_project<'a>(
    matches: &'a [PathBuf],
    name: &str,
    cwd: Option<&str>,
) -> Option<&'a PathBuf> {
    if let [only] = matches {
        return Some(only);
    }
    let dir = |path: &&PathBuf| path.file_name().and_then(|name| name.to_str()).map(str::to_string);
    let exact = cwd.map(encode_project_dir);
    if let Some(found) = matches.iter().find(|path| exact.is_some() && dir(path) == exact) {
        return Some(found);
    }
    // The project's own directory rather than one that only held a session of it.
    let suffix = format!("-{}", encode_project_dir(name));
    let mut own = matches
        .iter()
        .filter(|path| dir(path).is_some_and(|dir| dir.ends_with(&suffix)));
    own.next().filter(|_| own.next().is_none())
}

/// The directory name Claude Code uses for sessions started in `cwd`.
pub(crate) fn encode_project_dir(cwd: &str) -> String {
    cwd.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Extract the real project name from a local project directory by reading its JSONL files.
pub(crate) fn get_project_name_from_dir(dir_path: &Path) -> Option<String> {
    validate_directory_root(dir_path).ok()?;
    let files = std::fs::read_dir(dir_path).ok()?;
    for file_entry in files.filter_map(|file| file.ok()) {
        let file_path = file_entry.path();
        if file_path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&file_path) else {
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            continue;
        }
        if validate_regular_candidate(dir_path, &file_path).is_err() {
            continue;
        }
        // Stream only until the first cwd: these files can be hundreds of MB and
        // a full parse here just to read one field dominated push startup.
        if let Ok(Some(name)) = crate::parser::first_entry_value(&file_path, |entry| {
            entry
                .cwd
                .as_deref()
                .and_then(crate::parser::project_name_from_cwd)
                .map(str::to_string)
        }) {
            return Some(name);
        }
    }
    None
}

/// Result of checking sync repo directory structure consistency
#[derive(Debug)]
#[allow(dead_code)]
pub struct DirectoryStructureCheck {
    /// Directories using full path format (e.g., -Users-abc-project)
    pub full_path_dirs: Vec<String>,
    /// Directories using project name only format (e.g., project)
    pub project_name_dirs: Vec<String>,
    /// Whether the structure is consistent with the given config
    pub is_consistent: bool,
    /// Warning message if inconsistent
    pub warning: Option<String>,
}

/// Check if the sync repo directory structure is consistent with the current config.
///
/// This helps detect when the user has switched modes and may have mixed directory formats.
///
/// # Arguments
/// * `sync_repo_projects_dir` - Path to the projects directory in the sync repo
/// * `use_project_name_only` - The current config setting
///
/// # Returns
/// A `DirectoryStructureCheck` with details about the directory structure
pub fn check_directory_structure_consistency(
    sync_repo_projects_dir: &Path,
    use_project_name_only: bool,
) -> DirectoryStructureCheck {
    let mut names = Vec::new();
    if let Ok(entries) = std::fs::read_dir(sync_repo_projects_dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_dir() {
                if let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) {
                    names.push(dir_name.to_string());
                }
            }
        }
    }
    check_directory_names(names, use_project_name_only)
}

/// [`check_directory_structure_consistency`] for names from another source, e.g.
/// git history when the working tree holds only some projects.
pub(crate) fn check_directory_names(
    names: impl IntoIterator<Item = String>,
    use_project_name_only: bool,
) -> DirectoryStructureCheck {
    let mut full_path_dirs = Vec::new();
    let mut project_name_dirs = Vec::new();
    for dir_name in names {
        // Skip hidden directories
        if dir_name.starts_with('.') {
            continue;
        }

        // Check if it looks like a full path (starts with - and contains multiple -)
        // e.g., -Users-abc-Documents-project
        let dash_count = dir_name.matches('-').count();
        if dir_name.starts_with('-') && dash_count >= 3 {
            full_path_dirs.push(dir_name);
        } else {
            project_name_dirs.push(dir_name);
        }
    }

    let has_full_path = !full_path_dirs.is_empty();
    let has_project_name = !project_name_dirs.is_empty();

    // Determine consistency
    let (is_consistent, warning) = if has_full_path && has_project_name {
        // Mixed mode - always inconsistent
        (
            false,
            Some(tr!(
                "检测到混合目录格式：{} 个完整路径格式，{} 个项目名格式。\n\
                 这可能导致数据重复。建议清理或统一目录格式。", "Mixed directory formats found: {} full-path, {} project-name.\nThis may duplicate data. Clean up or settle on one format.",
                full_path_dirs.len(),
                project_name_dirs.len()
            )),
        )
    } else if use_project_name_only && has_full_path && !has_project_name {
        // Config says project-name-only but repo has full paths
        (
            false,
            Some(tr!(
                "配置为「多设备同步」模式，但同步仓库中存在 {} 个完整路径格式的目录。\n\
                 建议清理这些目录或切换回「单设备备份」模式。", "The mode is multi-device sync, but the sync repository has {} full-path directories.\nClean them up or switch back to single-device backup mode.",
                full_path_dirs.len()
            )),
        )
    } else if !use_project_name_only && has_project_name && !has_full_path {
        // Config says full path but repo has project names only
        (
            false,
            Some(tr!(
                "配置为「单设备备份」模式，但同步仓库中存在 {} 个项目名格式的目录。\n\
                 建议切换到「多设备同步」模式以保持一致。", "The mode is single-device backup, but the sync repository has {} project-name directories.\nSwitch to multi-device sync mode to match.",
                project_name_dirs.len()
            )),
        )
    } else {
        (true, None)
    };

    DirectoryStructureCheck {
        full_path_dirs,
        project_name_dirs,
        is_consistent,
        warning,
    }
}

/// Get list of memory files that exist in a directory
#[allow(dead_code)]
pub fn list_memory_files(memory_dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();

    if let Ok(entries) = fs::read_dir(memory_dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            if entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                files.push(entry.path());
            }
        }
    }

    files
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kept digests must never hide a change, and must equal what parsing yields.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn kept_digests_are_reused_only_for_unchanged_complete_files() {
        let temp = tempdir().unwrap();
        let previous = std::env::var_os(crate::config::CONFIG_DIR_ENV);
        std::env::set_var(crate::config::CONFIG_DIR_ENV, temp.path());
        let entry = |id: &str, parent: &str| {
            format!("{{\"type\":\"user\",\"uuid\":\"{id}\",\"parentUuid\":{parent},\"sessionId\":\"s\",\"cwd\":\"/w/app\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"message\":{{\"role\":\"user\",\"content\":\"{id}\"}}}}\n")
        };
        let good = temp.path().join("s.jsonl");
        let damaged = temp.path().join("damaged.jsonl");
        fs::write(&good, entry("a", "null")).unwrap();
        fs::write(&damaged, entry("b", "null") + "{broken\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(4100));

        let store = temp.path().join("digests-test.json");
        let run = || {
            let files = [&good, &damaged].map(|file| (file.clone(), file.clone()));
            digest_files("digests-test.json", files.to_vec())
        };
        let parsed = run();
        let kept = UnchangedFiles::<SessionDigest>::load(&store);
        assert!(kept.get(&good, &fs::symlink_metadata(&good).unwrap()).is_some());
        assert!(kept.get(&damaged, &fs::symlink_metadata(&damaged).unwrap()).is_none());
        assert_eq!(run(), parsed);

        let mut file = fs::OpenOptions::new().append(true).open(&good).unwrap();
        file.write_all(entry("c", "\"a\"").as_bytes()).unwrap();
        drop(file);
        let changed = run();
        match previous {
            Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
            None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
        }
        assert_eq!(changed[0].message_count, 2);
        assert_ne!(changed[0].content_hash, parsed[0].content_hash);
        assert_eq!(changed[1], parsed[1]);
    }

    #[test]
    fn same_named_projects_are_told_apart_by_cwd_then_by_directory() {
        let dirs = |names: &[&str]| -> Vec<PathBuf> {
            names.iter().map(|name| Path::new("/p").join(name)).collect()
        };
        let worktrees = dirs(&["-w-app-wt-one", "-w-app", "-w-app-wt-two"]);
        let pick = |matches: &[PathBuf], cwd: Option<&str>| {
            pick_local_project(matches, "app", cwd).cloned()
        };
        assert_eq!(pick(&worktrees, Some("/w/app-wt-two")), Some("/p/-w-app-wt-two".into()));
        assert_eq!(pick(&worktrees, Some("/other/device/app")), Some("/p/-w-app".into()));
        assert_eq!(pick(&worktrees, None), Some("/p/-w-app".into()));

        let namesakes = dirs(&["-a-app", "-b-app"]);
        assert_eq!(pick(&namesakes, Some("/b/app")), Some("/p/-b-app".into()));
        assert_eq!(pick(&namesakes, Some("/c/app")), None);
        assert_eq!(pick(&[], Some("/c/app")), None);
    }

    fn projects_by_name(projects_dir: &Path) -> HashMap<String, Vec<PathBuf>> {
        crate::project_roots::enumerate(projects_dir, &[])
            .map(|roots| local_projects_by_name(&roots))
            .unwrap_or_default()
    }

    fn find_local_project_by_name(projects_dir: &Path, name: &str) -> Option<PathBuf> {
        find_mapped_local_project_by_name(projects_dir, &[], name)
            .ok()
            .flatten()
    }

    fn find_colliding_projects(projects_dir: &Path) -> HashMap<String, Vec<PathBuf>> {
        let mut projects = projects_by_name(projects_dir);
        projects.retain(|_, paths| paths.len() > 1);
        projects
    }

    use std::fs;
    use std::io::Write;
    use tempfile::tempdir;

    #[test]
    fn test_extract_project_name_basic() {
        // Standard encoded path
        assert_eq!(
            extract_project_name("-Users-abc-Documents-GitHub-myproject"),
            "myproject"
        );
    }

    #[test]
    fn test_extract_project_name_simple() {
        // Already just a project name
        assert_eq!(extract_project_name("myproject"), "myproject");
    }

    #[test]
    fn test_extract_project_name_short_path() {
        // Short encoded path
        assert_eq!(extract_project_name("-root-project"), "project");
    }

    #[test]
    fn test_extract_project_name_empty() {
        // Empty string edge case
        assert_eq!(extract_project_name(""), "");
    }

    #[test]
    fn test_extract_project_name_single_segment() {
        // Path with trailing dash
        assert_eq!(extract_project_name("-myproject"), "myproject");
    }

    #[test]
    fn test_find_local_project_by_name_single_match() {
        let temp_dir = tempdir().unwrap();
        let projects_dir = temp_dir.path();

        // Create a project directory
        fs::create_dir(projects_dir.join("-Users-abc-Documents-myproject")).unwrap();

        let result = find_local_project_by_name(projects_dir, "myproject");
        assert!(result.is_some());
        assert!(result.unwrap().ends_with("-Users-abc-Documents-myproject"));
    }

    #[test]
    fn test_find_local_project_by_name_no_match() {
        let temp_dir = tempdir().unwrap();
        let projects_dir = temp_dir.path();

        // Create a project directory with different name
        fs::create_dir(projects_dir.join("-Users-abc-Documents-otherproject")).unwrap();

        let result = find_local_project_by_name(projects_dir, "myproject");
        assert!(result.is_none());
    }

    #[test]
    fn test_find_local_project_by_name_multiple_matches() {
        let temp_dir = tempdir().unwrap();
        let projects_dir = temp_dir.path();

        // Create two project directories with same project name
        fs::create_dir(projects_dir.join("-Users-abc-work-myproject")).unwrap();
        fs::create_dir(projects_dir.join("-Users-abc-personal-myproject")).unwrap();

        // Should return None for ambiguous matches
        let result = find_local_project_by_name(projects_dir, "myproject");
        assert!(result.is_none());
    }

    #[test]
    fn test_find_colliding_projects_no_collisions() {
        let temp_dir = tempdir().unwrap();
        let projects_dir = temp_dir.path();

        // Create directories with unique project names
        fs::create_dir(projects_dir.join("-Users-abc-project1")).unwrap();
        fs::create_dir(projects_dir.join("-Users-abc-project2")).unwrap();

        let collisions = find_colliding_projects(projects_dir);
        assert!(collisions.is_empty());
    }

    #[test]
    fn test_find_colliding_projects_with_collisions() {
        let temp_dir = tempdir().unwrap();
        let projects_dir = temp_dir.path();

        // Create directories that map to the same project name
        fs::create_dir(projects_dir.join("-Users-abc-work-myapp")).unwrap();
        fs::create_dir(projects_dir.join("-Users-abc-personal-myapp")).unwrap();
        fs::create_dir(projects_dir.join("-Users-abc-unique")).unwrap();

        let collisions = find_colliding_projects(projects_dir);
        assert_eq!(collisions.len(), 1);
        assert!(collisions.contains_key("myapp"));
        assert_eq!(collisions.get("myapp").unwrap().len(), 2);
    }

    #[test]
    fn count_unique_sessions_dedups_ids_and_falls_back_to_filename() {
        let temp_dir = tempdir().unwrap();
        let projects_dir = temp_dir.path();

        let sub = projects_dir.join("proj");
        fs::create_dir(&sub).unwrap();
        for name in ["main.jsonl", "agent.jsonl"] {
            let mut file = fs::File::create(sub.join(name)).unwrap();
            writeln!(
                file,
                r#"{{"type":"user","sessionId":"shared-id","timestamp":"2026-08-21T00:00:00Z"}}"#
            )
            .unwrap();
        }
        // No sessionId anywhere: counted once under its filename stem.
        let mut file = fs::File::create(sub.join("snapshot-only.jsonl")).unwrap();
        writeln!(file, r#"{{"type":"file-history-snapshot"}}"#).unwrap();
        // Non-jsonl files are ignored.
        fs::write(sub.join("notes.txt"), "ignored").unwrap();

        let filter = crate::filter::FilterConfig::default();
        assert_eq!(count_unique_sessions(projects_dir, &filter).unwrap(), 2);
    }

    #[test]
    fn get_project_name_from_dir_stops_reading_after_cwd() {
        let temp_dir = tempdir().unwrap();
        let dir = temp_dir.path().join("-Users-abc-myproj");
        fs::create_dir(&dir).unwrap();

        let mut file = fs::File::create(dir.join("session.jsonl")).unwrap();
        writeln!(
            file,
            r#"{{"type":"user","sessionId":"s1","cwd":"/Users/abc/myproj","timestamp":"2026-08-21T00:00:00Z"}}"#
        )
        .unwrap();
        // Corruption after the cwd line must not prevent name extraction.
        file.write_all(&[0xFF, 0xFE, 0xFD, b'\n']).unwrap();

        assert_eq!(get_project_name_from_dir(&dir).as_deref(), Some("myproj"));
    }

    #[test]
    fn test_discover_sessions_deduplicates_by_session_id() {
        let temp_dir = tempdir().unwrap();
        let projects_dir = temp_dir.path();

        // Create a main conversation file with many messages
        let main_file = projects_dir.join("session-123.jsonl");
        let mut file = fs::File::create(&main_file).unwrap();
        // Write 10 user/assistant message pairs
        for i in 0..10 {
            writeln!(
                file,
                r#"{{"type":"user","sessionId":"session-123","uuid":"user-{i}","timestamp":"2025-01-01T{i:02}:00:00Z"}}"#,
            )
            .unwrap();
            writeln!(
                file,
                r#"{{"type":"assistant","sessionId":"session-123","uuid":"assistant-{i}","parentUuid":"user-{i}","timestamp":"2025-01-01T{i:02}:01:00Z"}}"#,
            )
            .unwrap();
        }

        // Create an agent subprocess file with only 2 messages (same session ID)
        let agent_file = projects_dir.join("agent-abc.jsonl");
        let mut file = fs::File::create(&agent_file).unwrap();
        writeln!(
            file,
            r#"{{"type":"user","sessionId":"session-123","uuid":"agent-user-1","timestamp":"2025-01-01T00:00:00Z"}}"#,
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"assistant","sessionId":"session-123","uuid":"agent-assistant-1","parentUuid":"agent-user-1","timestamp":"2025-01-01T00:01:00Z"}}"#,
        )
        .unwrap();

        // Discover sessions
        let filter = crate::filter::FilterConfig::default();
        let sessions = discover_sessions(projects_dir, &filter).unwrap();

        // Should only have 1 session (deduplicated)
        assert_eq!(sessions.len(), 1, "Should deduplicate to 1 session");

        // The session should have 20 messages (from main file), not 2 (from agent file)
        let session = &sessions[0];
        assert_eq!(session.session_id, "session-123");
        assert_eq!(
            session.message_count(),
            20,
            "Should keep the session with more messages"
        );
    }

    #[test]
    fn test_discover_sessions_no_duplicates() {
        let temp_dir = tempdir().unwrap();
        let projects_dir = temp_dir.path();

        // Create two files with different session IDs
        let file1 = projects_dir.join("session-1.jsonl");
        let mut file = fs::File::create(&file1).unwrap();
        writeln!(
            file,
            r#"{{"type":"user","sessionId":"session-1","uuid":"1","timestamp":"2025-01-01T00:00:00Z"}}"#,
        )
        .unwrap();

        let file2 = projects_dir.join("session-2.jsonl");
        let mut file = fs::File::create(&file2).unwrap();
        writeln!(
            file,
            r#"{{"type":"user","sessionId":"session-2","uuid":"2","timestamp":"2025-01-01T00:00:00Z"}}"#,
        )
        .unwrap();

        // Discover sessions
        let filter = crate::filter::FilterConfig::default();
        let sessions = discover_sessions(projects_dir, &filter).unwrap();

        // Should have 2 sessions (no deduplication needed)
        assert_eq!(sessions.len(), 2, "Should have 2 distinct sessions");
    }

    /// Helper: create a JSONL file with a cwd field to simulate a real session
    fn create_session_with_cwd(dir: &Path, session_id: &str, cwd: &str) {
        let file_path = dir.join(format!("{}.jsonl", session_id));
        let mut file = fs::File::create(&file_path).unwrap();
        writeln!(
            file,
            r#"{{"type":"user","sessionId":"{session_id}","uuid":"u1","timestamp":"2025-01-01T00:00:00Z","cwd":"{cwd}","message":{{"role":"user","content":"hello"}}}}"#,
        )
        .unwrap();
    }

    /// Helper: create a JSONL file WITHOUT a cwd field (e.g. a snapshot/summary
    /// file). Such files make get_project_name_from_dir fall back to the
    /// encoded directory name.
    fn create_session_without_cwd(dir: &Path, session_id: &str) {
        let file_path = dir.join(format!("{}.jsonl", session_id));
        let mut file = fs::File::create(&file_path).unwrap();
        writeln!(
            file,
            r#"{{"type":"user","sessionId":"{session_id}","uuid":"u1","timestamp":"2025-01-01T00:00:00Z","message":{{"role":"user","content":"hello"}}}}"#,
        )
        .unwrap();
    }

    #[test]
    fn test_find_local_project_hyphenated_name() {
        let temp_dir = tempdir().unwrap();
        let projects_dir = temp_dir.path();

        // "-Users-abc-ux-workspace" — extract_project_name returns "workspace", not "ux-workspace"
        let project_dir = projects_dir.join("-Users-abc-ux-workspace");
        fs::create_dir(&project_dir).unwrap();
        create_session_with_cwd(&project_dir, "sess-1", "/Users/abc/ux-workspace");

        let result = find_local_project_by_name(projects_dir, "ux-workspace");
        assert!(result.is_some(), "Should match via JSONL cwd");
        assert!(result.unwrap().ends_with("-Users-abc-ux-workspace"));
    }

    #[test]
    fn test_find_local_project_cwd_overrides_suffix_guess() {
        let temp = tempdir().unwrap();
        let creator = temp.path().join("-Volumes-Data-Projects-creator");
        let skill = temp.path().join("-plugins-skill-creator");
        fs::create_dir(&creator).unwrap();
        fs::create_dir(&skill).unwrap();
        create_session_with_cwd(
            &creator,
            "creator-session",
            "/Volumes/Data/Projects/creator",
        );
        create_session_with_cwd(&skill, "skill-session", "/plugins/skill-creator");
        assert_eq!(
            find_local_project_by_name(temp.path(), "creator"),
            Some(creator)
        );
        assert_eq!(
            find_local_project_by_name(temp.path(), "skill-creator"),
            Some(skill)
        );
    }

    #[test]
    fn test_find_local_project_hyphenated_multiple_dirs_ambiguous() {
        let temp_dir = tempdir().unwrap();
        let projects_dir = temp_dir.path();

        // Two directories both resolve to project name "ux-workspace" via cwd
        let dir1 = projects_dir.join("-Users-abc-Documents-ux-workspace");
        fs::create_dir(&dir1).unwrap();
        create_session_with_cwd(&dir1, "sess-1", "/Users/abc/Documents/ux-workspace");

        let dir2 = projects_dir.join("-Users-abc-Coding-ux-workspace");
        fs::create_dir(&dir2).unwrap();
        create_session_with_cwd(&dir2, "sess-2", "/Users/abc/Coding/ux-workspace");

        let result = find_local_project_by_name(projects_dir, "ux-workspace");
        assert!(result.is_none(), "Should return None for ambiguous match");
    }

    #[test]
    fn test_find_local_project_non_ascii_sibling_no_false_ambiguity() {
        // Regression: a project whose name contains non-ASCII chars (e.g. Chinese
        // "安装环境") is encoded by Claude Code as trailing dashes in the directory
        // name. extract_project_name() then misreads the PARENT segment as the
        // project name, falsely colliding with a real sibling project of that name.
        //
        // Real layout that triggered this on the user's machine:
        //   -Users-mini-Documents-Projects            cwd=/Users/mini/Documents/Projects
        //   -Users-mini-Documents-Projects-----       cwd=/Users/mini/Documents/Projects/安装环境
        // Looking up "Projects" must resolve to the first dir only, NOT None.
        let temp_dir = tempdir().unwrap();
        let projects_dir = temp_dir.path();

        let real_projects = projects_dir.join("-Users-mini-Documents-Projects");
        fs::create_dir(&real_projects).unwrap();
        create_session_with_cwd(&real_projects, "sess-1", "/Users/mini/Documents/Projects");

        // Non-ASCII project name "安装环境" (4 chars) -> 4 trailing dashes after the
        // separator dash, so the encoded dir name ends with "Projects-----".
        let non_ascii_sibling = projects_dir.join("-Users-mini-Documents-Projects-----");
        fs::create_dir(&non_ascii_sibling).unwrap();
        create_session_with_cwd(
            &non_ascii_sibling,
            "sess-2",
            "/Users/mini/Documents/Projects/安装环境",
        );

        let result = find_local_project_by_name(projects_dir, "Projects");
        assert!(
            result.is_some(),
            "Non-ASCII sibling must not cause false ambiguity with parent-named project"
        );
        assert!(result.unwrap().ends_with("-Users-mini-Documents-Projects"));
    }

    #[test]
    fn test_find_colliding_projects_hyphenated_names() {
        let temp_dir = tempdir().unwrap();
        let projects_dir = temp_dir.path();

        // Two dirs with hyphenated project names that collide
        let dir1 = projects_dir.join("-Users-abc-my-app");
        fs::create_dir(&dir1).unwrap();
        create_session_with_cwd(&dir1, "sess-1", "/Users/abc/my-app");

        let dir2 = projects_dir.join("-Users-abc-work-my-app");
        fs::create_dir(&dir2).unwrap();
        create_session_with_cwd(&dir2, "sess-2", "/Users/abc/work/my-app");

        let collisions = find_colliding_projects(projects_dir);
        assert_eq!(collisions.len(), 1);
        assert!(collisions.contains_key("my-app"));
        assert_eq!(collisions.get("my-app").unwrap().len(), 2);
    }

    #[test]
    fn test_find_colliding_projects_non_ascii_sibling_no_false_collision() {
        // Companion to test_find_local_project_non_ascii_sibling_no_false_ambiguity:
        // a non-ASCII project (cwd known) must NOT be grouped under the parent
        // project name by find_colliding_projects. "安装环境" is distinct from
        // "Projects", so no collision should be reported.
        let temp_dir = tempdir().unwrap();
        let projects_dir = temp_dir.path();

        let real_projects = projects_dir.join("-Users-mini-Documents-Projects");
        fs::create_dir(&real_projects).unwrap();
        create_session_with_cwd(&real_projects, "sess-1", "/Users/mini/Documents/Projects");

        let non_ascii_sibling = projects_dir.join("-Users-mini-Documents-Projects-----");
        fs::create_dir(&non_ascii_sibling).unwrap();
        create_session_with_cwd(
            &non_ascii_sibling,
            "sess-2",
            "/Users/mini/Documents/Projects/安装环境",
        );

        let collisions = find_colliding_projects(projects_dir);
        assert!(
            collisions.is_empty(),
            "Non-ASCII sibling with known cwd must not collide with parent-named project"
        );
    }

    #[test]
    fn legacy_claude_parser_warning_uses_safe_diagnostics_record() {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/sync/discovery.rs"
        ));
        let implementation = source.split("#[cfg(test)]").next().unwrap();

        assert!(implementation.contains("target: crate::logger::SCAN_DIAGNOSTICS_TARGET"));
        assert!(
            implementation.contains("legacy Claude session discovery skipped an unparseable file")
        );
        assert!(!implementation.contains("Failed to parse {}: {}"));
        assert!(!implementation.contains("path.display(), e"));
    }

    #[test]
    fn test_find_colliding_projects_non_ascii_no_cwd_no_false_collision() {
        // When a non-ASCII project dir has NO cwd (only snapshot/summary files),
        // get_project_name_from_dir returns None and the code falls back to
        // extract_project_name(dir_name). For "...-Projects-----" (安装环境) that
        // misreads the parent segment "Projects" as the project name, falsely
        // colliding with a real sibling project of that name and producing a
        // spurious push warning. A dir whose real name cannot be determined
        // must not be grouped under a misread parent name.
        let temp_dir = tempdir().unwrap();
        let projects_dir = temp_dir.path();

        let real_projects = projects_dir.join("-Users-mini-Documents-Projects");
        fs::create_dir(&real_projects).unwrap();
        create_session_with_cwd(&real_projects, "sess-1", "/Users/mini/Documents/Projects");

        // Non-ASCII sibling whose only JSONL has no cwd -> triggers the fallback.
        let non_ascii_sibling = projects_dir.join("-Users-mini-Documents-Projects-----");
        fs::create_dir(&non_ascii_sibling).unwrap();
        create_session_without_cwd(&non_ascii_sibling, "sess-2");

        let collisions = find_colliding_projects(projects_dir);
        assert!(
            collisions.is_empty(),
            "Non-ASCII dir without cwd must not collide with parent-named project via fallback"
        );
    }

    #[cfg(unix)]
    #[test]
    fn project_matching_rejects_root_and_project_symlinks() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        let outside = temp.path().join("outside");
        let outside_project = outside.join("myproject");
        fs::create_dir_all(&outside_project).unwrap();

        let root_link = temp.path().join("projects-link");
        symlink(&outside, &root_link).unwrap();
        assert!(find_local_project_by_name(&root_link, "myproject").is_none());
        assert!(find_colliding_projects(&root_link).is_empty());

        let projects = temp.path().join("projects");
        fs::create_dir_all(&projects).unwrap();
        symlink(&outside_project, projects.join("myproject")).unwrap();
        assert!(find_local_project_by_name(&projects, "myproject").is_none());
        assert!(find_colliding_projects(&projects).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn discover_sessions_rejects_file_symlink_candidates() {
        use std::os::unix::fs::symlink;

        let temp_dir = tempdir().unwrap();
        let root = temp_dir.path().join("projects");
        fs::create_dir_all(&root).unwrap();
        let outside = temp_dir.path().join("outside.jsonl");
        create_session_with_cwd(temp_dir.path(), "outside", "/tmp/outside");
        symlink(&outside, root.join("alias.jsonl")).unwrap();

        let sessions =
            discover_sessions(&root, &crate::filter::FilterConfig::no_size_limit()).unwrap();
        assert!(
            sessions.is_empty(),
            "file symlink must not be parsed as a session"
        );
    }
    #[test]
    fn canonical_session_file_wins_over_larger_keep_both_copy() {
        let temp = tempdir().unwrap();
        let project = temp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let make = |uuid: &str| {
            serde_json::json!({
                "type": "user",
                "uuid": uuid,
                "sessionId": "session",
                "cwd": "/tmp/project"
            })
            .to_string()
        };
        fs::write(
            project.join("session.jsonl"),
            format!("{}\n", make("canonical")),
        )
        .unwrap();
        fs::write(
            project.join("session-conflict-20260912.jsonl"),
            format!("{}\n{}\n", make("copy-1"), make("copy-2")),
        )
        .unwrap();

        let sessions =
            discover_sessions(temp.path(), &crate::filter::FilterConfig::no_size_limit()).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            Path::new(&sessions[0].file_path).file_name().unwrap(),
            "session.jsonl"
        );
        assert_eq!(sessions[0].entries[0].uuid.as_deref(), Some("canonical"));
    }
}
