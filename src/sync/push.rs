use anyhow::{Context, Result};
use colored::Colorize;
use inquire::Confirm;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::ConfigManager;
use crate::filter::FilterConfig;
use crate::history::{
    ConversationSummary, OperationHistory, OperationRecord, OperationType, SyncOperation,
};
use crate::interactive_conflict;
use crate::parser::ConversationSession;
use crate::path_security::{
    safe_join_within_root, safe_join_within_sync_projects_root, safe_project_relative_path,
    safe_relative_path_within_root, validate_directory_candidate, validate_directory_root,
    validate_regular_candidate, validate_sync_projects_root,
};
use crate::scm;
use crate::session_maintenance::state::MaintenanceState;
use crate::session_diagnostics::is_subagent_transcript;
use crate::tr;
use crate::BINARY_NAME;

use super::discovery::{
    check_directory_names, check_directory_structure_consistency, claude_projects_dir,
    discover_repo_digests, SessionDigest,
};
use super::memory::{Changed, MemoryVersions};
use super::pull_guard::PullGuardRegistry;
use super::state::SyncState;
use super::MAX_CONVERSATIONS_TO_DISPLAY;

/// Scan the repo worktree for jsonl files containing git conflict markers.
///
/// Called while a rebase is in progress (before aborting it), so the working
/// tree still has the conflict markers embedded.  After this scan the caller
/// should abort the rebase to restore a clean working tree.
fn find_rebase_conflict_files(repo_path: &Path) -> Vec<PathBuf> {
    let mut conflicts = Vec::new();
    let dirs_to_scan = vec![repo_path.to_path_buf()];

    for dir in dirs_to_scan {
        scan_for_conflict_files(&dir, &mut conflicts);
    }

    conflicts
}

fn scan_for_conflict_files(dir: &Path, conflicts: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            // Skip hidden directories (.git, etc.)
            let is_hidden = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with('.'))
                .unwrap_or(false);
            if !is_hidden {
                scan_for_conflict_files(&path, conflicts);
            }
        } else if path.extension().map(|e| e == "jsonl").unwrap_or(false) {
            if let Ok(content) = std::fs::read_to_string(&path) {
                if content.contains("<<<<<<<") || content.contains(">>>>>>>") {
                    log::info!("Found rebase conflict file: {}", path.display());
                    conflicts.push(path.to_path_buf());
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Push orchestration types and helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum PushResult {
    Clean,
    Degraded {
        conflicts: Vec<PathBuf>,
    },
    #[allow(dead_code)]
    NothingToPush,
}

fn has_last_synced_commit_drift(
    last_synced_commit: Option<&str>,
    current_head: &str,
    is_ancestor: bool,
) -> bool {
    match last_synced_commit {
        Some(last) => last != current_head && !is_ancestor,
        None => false,
    }
}

fn git_is_ancestor(repo_path: &Path, older: &str, newer: &str) -> bool {
    std::process::Command::new("git")
        .args(["merge-base", "--is-ancestor", older, newer])
        .current_dir(repo_path)
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn ensure_clean_rebase_state(repo: &dyn scm::Scm) -> Result<()> {
    if repo.is_rebase_in_progress()? {
        log::warn!("Detected stale rebase state, aborting before push");
        repo.rebase_abort()?;
    }
    Ok(())
}

/// Bring the sync repository up to date with the remote before anything is read from it.
///
/// Commits made here that never reached the remote are moved on top of it. Every failure is
/// returned: going on with an outdated repository would report a sync that did not happen.
pub(super) fn update_from_remote(
    repo: &dyn scm::Scm,
    repo_path: &Path,
    branch_name: &str,
) -> Result<()> {
    ensure_clean_rebase_state(repo)?;
    let Err(pull_error) = repo.pull("origin", branch_name) else {
        return Ok(());
    };
    if repo.fetch("origin").is_err() {
        return Err(pull_error.context(tr!(
            "无法从远端获取更新，没有同步",
            "Could not fetch updates from the remote; nothing was synced"
        )));
    }
    if repo.unpushed_commits("origin", branch_name)?.is_none() {
        // A new remote has nothing to offer yet; the first push creates the branch.
        return Ok(());
    }
    if repo.has_changes()? {
        return Err(pull_error.context(tr!(
            "同步仓库里有未提交的改动，无法更新；请先运行 `{} push`", "The sync repository has uncommitted changes and cannot be updated; run `{} push` first",
            crate::BINARY_NAME
        )));
    }
    match repo.rebase(&format!("origin/{branch_name}"))? {
        scm::RebaseOutcome::Completed => Ok(()),
        scm::RebaseOutcome::InProgress => {
            let conflicts = find_rebase_conflict_files(repo_path);
            repo.rebase_abort()?;
            Err(diverged_error(repo_path, &conflicts))
        }
    }
}

/// The remote and this device changed the same files and git cannot combine them.
fn diverged_error(repo_path: &Path, conflicts: &[PathBuf]) -> anyhow::Error {
    let files: Vec<String> = conflicts
        .iter()
        .take(5)
        .map(|path| {
            let path = path.strip_prefix(repo_path).unwrap_or(path);
            format!("  {}", path.display())
        })
        .collect();
    anyhow::anyhow!(
        tr!("本机和远端改动了同样的文件，无法自动合并，没有同步到远端。冲突文件 {} 个：\n{}\n\
         本机提交仍在 {}，合并前不要删除它。可先备份到远端的单独分支：\n  \
         git -C \"{}\" push origin HEAD:refs/heads/ccs-rescue", "This device and the remote changed the same files and they cannot be merged automatically; nothing was synced to the remote. Conflicting files ({}):\n{}\nThe local commits are still in {}; do not delete it before merging. You can back them up to a separate remote branch first:\n  git -C \"{}\" push origin HEAD:refs/heads/ccs-rescue",
        conflicts.len(),
        files.join("\n"),
        repo_path.display(),
        repo_path.display()))
}

/// Try to push with automatic rebase-and-retry on non-fast-forward rejection.
///
/// Loop up to 3 times: push -> if non-fast-forward, fetch & rebase -> retry.
/// Returns `Clean` on success, `Degraded` if rebase conflicts were encountered,
/// or `NothingToPush` if there was nothing to push.
fn push_with_rebase_auto_heal(
    repo: &dyn scm::Scm,
    repo_path: &Path,
    state: &mut SyncState,
    branch_name: &str,
    verbosity: crate::VerbosityLevel,
) -> Result<PushResult> {
    ensure_clean_rebase_state(repo)?;

    // Drift detection
    let current_head = repo.current_commit_hash().ok();
    if let (Some(last), Some(head)) = (state.last_synced_commit.as_deref(), current_head.as_deref())
    {
        let drift =
            has_last_synced_commit_drift(Some(last), head, git_is_ancestor(repo_path, last, head));
        if drift {
            log::warn!("Detected sync drift before push; auto-heal path will be used if needed");
        }
    }

    // Bounded retry loop (max 3)
    for attempt in 1..=3 {
        match repo.push_classified("origin", branch_name) {
            Ok(()) => {
                state.last_synced_commit = repo.current_commit_hash().ok();
                state.save()?;
                if verbosity != crate::VerbosityLevel::Quiet && attempt > 1 {
                    println!(
                        "{}",
                        tr!(
                            "  {} 已合并远端更新，第 {} 次推送成功",
                            "  {} Rebased and pushed on attempt {}",
                            "✓".green(),
                            attempt
                        )
                    );
                }
                return Ok(PushResult::Clean);
            }
            Err(scm::PushError::NonFastForward) => {
                repo.fetch("origin")?;
                match repo.rebase(&format!("origin/{branch_name}"))? {
                    scm::RebaseOutcome::Completed => continue,
                    scm::RebaseOutcome::InProgress => {
                        // Scan for conflict markers while the rebase is still
                        // in progress (aborting would remove them from disk).
                        let conflicts = find_rebase_conflict_files(repo_path);
                        repo.rebase_abort()?;
                        return Ok(PushResult::Degraded { conflicts });
                    }
                }
            }
            Err(scm::PushError::Other(e)) => return Err(e.context(tr!("推送失败", "Push failed"))),
        }
    }
    Err(anyhow::anyhow!(tr!(
        "远端一直有新的提交，3 次推送都没有成功，请稍后重试",
        "Remote remained busy after 3 push attempts"
    )))
}

/// Push the commits of the sync repository, reporting progress. Any outcome that leaves
/// them unpushed is an error.
fn push_commits(
    repo: &dyn scm::Scm,
    state: &mut SyncState,
    branch_name: &str,
    verbosity: crate::VerbosityLevel,
) -> Result<()> {
    let quiet = verbosity == crate::VerbosityLevel::Quiet;
    if !quiet {
        println!(
            "{}",
            tr!(
                "  正在{}到远端...",
                "  {} to remote...",
                tr!("推送", "Pushing").cyan()
            )
        );
    }
    let repo_path = state.sync_repo_path.clone();
    let result = match push_with_rebase_auto_heal(repo, &repo_path, state, branch_name, verbosity) {
        Ok(PushResult::Degraded { conflicts }) => Err(diverged_error(&repo_path, &conflicts)),
        Ok(PushResult::Clean | PushResult::NothingToPush) => Ok(()),
        Err(error) => Err(error),
    };
    match &result {
        Ok(()) if !quiet => println!(
            "{}",
            tr!(
                "  {} 已推送到 origin/{}",
                "  {} Pushed to origin/{}",
                "✓".green(),
                branch_name
            )
        ),
        Ok(()) => {}
        Err(error) => log::warn!("Failed to push: {error:#}"),
    }
    result
}

/// How to handle sessions present in the sync repo but missing locally.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MissingAction {
    /// Keep them in the repo (accidental-loss protection).
    Protect,
    /// User passed `--prune`: physical sync, "Pruned N" wording.
    PruneManual,
    /// Delete-unlock window active: prune + 🔓 wording. Carries remaining minutes.
    PruneUnlock(u64),
}

/// Decide the action for locally-missing sessions.
/// Explicit `--prune` always wins over the window (and keeps the plain wording).
/// Read a transcript for writing, as strictly as discovery read it.
fn source_session(path: &Path, strict: bool) -> Result<ConversationSession> {
    if strict {
        ConversationSession::from_stable_snapshot(path)
    } else {
        ConversationSession::from_file(path)
    }
}

/// Skip rewriting a session only when identical content is already at the exact
/// destination path. An Unchanged session discovered under a different layout
/// (e.g. after a sync-mode switch) must still be written, or the current-mode
/// destination would never be created.
fn should_write_session(
    operation: SyncOperation,
    existing_path: Option<&Path>,
    dest_path: &Path,
) -> bool {
    operation != SyncOperation::Unchanged || existing_path != Some(dest_path)
}

pub(crate) fn decide_missing_action(prune: bool, unlock_remaining: Option<u64>) -> MissingAction {
    if prune {
        MissingAction::PruneManual
    } else if let Some(secs) = unlock_remaining {
        MissingAction::PruneUnlock(secs / 60)
    } else {
        MissingAction::Protect
    }
}

/// Scan the sync repo's project dirs and return sessions that exist in the
/// repo but are missing locally.
///
/// Only sync-repo project dirs that have a corresponding local project are
/// considered, so sessions pushed by other devices for projects absent on
/// this machine are never flagged. The two layout modes
/// (`use_project_name_only` vs full-path) share the same collection logic;
/// only the local-file grouping differs.
fn collect_missing_repo_sessions(
    projects_dir: &Path,
    filter: &FilterConfig,
    sessions: &[SessionDigest],
    local_files_by_project: &HashMap<String, std::collections::HashSet<String>>,
) -> Vec<PathBuf> {
    let mut missing = Vec::new();

    // Return only validated relative paths. Callers must reconstruct the
    // destination under the guarded projects root before deleting anything.
    let mut collect_files = |sync_project_dir: &Path,
                             local_files: &std::collections::HashSet<String>,
                             project_name: &str| {
        let Ok(project_metadata) = fs::symlink_metadata(sync_project_dir) else {
            return;
        };
        if project_metadata.file_type().is_symlink() || !project_metadata.is_dir() {
            return;
        }
        let Ok(files) = fs::read_dir(sync_project_dir) else {
            return;
        };
        for file in files.filter_map(|f| f.ok()) {
            let file_path = file.path();
            let Ok(file_name) = file.file_name().into_string() else {
                continue;
            };
            if !file_name.ends_with(".jsonl")
                || local_files.contains(&file_name)
                || is_subagent_transcript(Path::new(&file_name))
            {
                continue;
            }
            if validate_regular_candidate(projects_dir, &file_path).is_err() {
                continue;
            }
            if let Ok(relative) = safe_relative_path_within_root(projects_dir, &file_path) {
                if relative.starts_with(project_name) {
                    missing.push(relative);
                }
            }
        }
    };

    if filter.use_project_name_only {
        let project_name_has_local: std::collections::HashSet<&str> = sessions
            .iter()
            .filter_map(|session| session.project_name.as_deref())
            .collect();
        // Compare with every file on disk, not with `sessions`: those are filtered by
        // size and age, and a session that is merely too large or too old to sync was
        // never deleted. Pruning it would destroy its only copy outside this machine.
        let local_files: std::collections::HashSet<String> =
            local_files_by_project.values().flatten().cloned().collect();

        let Ok(entries) = fs::read_dir(projects_dir) else {
            return missing;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let sync_project_dir = entry.path();
            let Some(project_name) = sync_project_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !project_name_has_local.contains(project_name) {
                continue;
            }
            collect_files(&sync_project_dir, &local_files, project_name);
        }
    } else {
        let Ok(entries) = fs::read_dir(projects_dir) else {
            return missing;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let sync_project_dir = entry.path();
            let Some(dir_name) = sync_project_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(local_files) = local_files_by_project.get(dir_name) else {
                continue;
            };
            collect_files(&sync_project_dir, local_files, dir_name);
        }
    }

    missing
}

fn partition_missing_repo_sessions(
    missing: &[PathBuf],
    maintenance: Option<&MaintenanceState>,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    missing.iter().cloned().partition(|relative| {
        maintenance.is_some_and(|state| state.is_suppressed_missing_session(relative))
    })
}

fn missing_for_action(
    missing: &[PathBuf],
    maintenance: Option<&MaintenanceState>,
    action: &MissingAction,
) -> Vec<PathBuf> {
    let (suppressed, ordinary) = partition_missing_repo_sessions(missing, maintenance);
    match action {
        MissingAction::Protect => Vec::new(),
        MissingAction::PruneUnlock(_) => ordinary,
        MissingAction::PruneManual => suppressed.into_iter().chain(ordinary).collect(),
    }
}

fn prune_missing_repo_sessions(
    sync_repo_path: &Path,
    projects_dir: &Path,
    missing: &[PathBuf],
) -> Result<usize> {
    let _ = validate_sync_projects_root(sync_repo_path, projects_dir)?;
    let mut deleted = 0;
    for relative in missing {
        let file_path =
            safe_join_within_sync_projects_root(sync_repo_path, projects_dir, relative)?;
        let canonical_root = validate_sync_projects_root(sync_repo_path, projects_dir)?;
        validate_regular_candidate(&canonical_root, &file_path)?;
        fs::remove_file(&file_path)
            .with_context(|| format!("failed to prune session: {}", relative.display()))?;
        deleted += 1;
    }
    Ok(deleted)
}

struct MemorySnapshot {
    root: crate::project_roots::ResolvedProjectRoot,
    sync_project: PathBuf,
    files: Vec<(std::ffi::OsString, Vec<u8>)>,
}

fn read_memory_snapshot(path: &Path) -> Result<Vec<u8>> {
    let snapshot_started = std::time::Instant::now();
    use std::io::{Read, Seek, SeekFrom};
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(path)?;
    let before = file.metadata()?;
    anyhow::ensure!(before.is_file(), "memory source is not a regular file");
    let size = usize::try_from(before.len()).context("memory snapshot too large")?;
    let mut bytes = vec![0; size];
    file.read_exact(&mut bytes)?;
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = blake3::Hasher::new();
    let mut remaining = size;
    let mut buffer = [0u8; 65536];
    while remaining > 0 {
        let count = remaining.min(buffer.len());
        file.read_exact(&mut buffer[..count])?;
        hasher.update(&buffer[..count]);
        remaining -= count;
    }
    anyhow::ensure!(
        hasher.finalize() == blake3::hash(&bytes),
        "memory changed during snapshot"
    );
    let after = fs::symlink_metadata(path)?;
    anyhow::ensure!(
        after.is_file() && !after.file_type().is_symlink() && after.len() == before.len(),
        "memory snapshot path or length changed"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        anyhow::ensure!(
            before.dev() == after.dev() && before.ino() == after.ino(),
            "memory snapshot identity changed"
        );
    }
    super::push_diagnostics::snapshot(bytes.len() as u64, snapshot_started.elapsed());
    Ok(bytes)
}

fn prepare_memory_snapshots(
    roots: &crate::project_roots::ProjectRootIndex<'_>,
    project_dir_to_sync: &HashMap<PathBuf, PathBuf>,
) -> Result<Vec<MemorySnapshot>> {
    let mut snapshots = Vec::new();
    for (local_dir, sync_project) in project_dir_to_sync {
        let root = roots.resolve(local_dir)?;
        let local_memory = root.physical_root.join("memory");
        let metadata = match fs::symlink_metadata(&local_memory) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        anyhow::ensure!(
            !metadata.file_type().is_symlink(),
            "local auto-memory path must not be a symlink"
        );
        if !metadata.is_dir() {
            continue;
        }
        validate_directory_candidate(&root.physical_root, &local_memory)?;
        let mut files = Vec::new();
        for entry in fs::read_dir(&local_memory)? {
            let entry = entry?;
            let metadata = fs::symlink_metadata(entry.path())?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                continue;
            }
            validate_regular_candidate(&root.physical_root, &entry.path())?;
            let bytes = read_memory_snapshot(&entry.path())?;
            validate_regular_candidate(&root.physical_root, &entry.path())?;
            files.push((entry.file_name(), bytes));
        }
        anyhow::ensure!(
            roots.resolve(local_dir)? == root,
            "memory project mapping changed during snapshot"
        );
        snapshots.push(MemorySnapshot {
            root,
            sync_project: sync_project.clone(),
            files,
        });
    }
    Ok(snapshots)
}

fn sync_auto_memory_directories(
    sync_repo_path: &Path,
    projects_dir: &Path,
    roots: &crate::project_roots::ProjectRootIndex<'_>,
    project_dir_to_sync: &HashMap<PathBuf, PathBuf>,
    preserve_missing: bool,
    prepared: Option<&[MemorySnapshot]>,
    versions: &mut MemoryVersions<'_>,
) -> Result<(usize, usize)> {
    validate_sync_projects_root(sync_repo_path, projects_dir)?;
    let owned;
    let snapshots = match prepared {
        Some(snapshots) => snapshots,
        None => {
            owned = prepare_memory_snapshots(roots, project_dir_to_sync)?;
            &owned
        }
    };

    let mut synced_count = 0;
    let mut local_memory_by_sync: HashMap<PathBuf, std::collections::HashSet<std::ffi::OsString>> =
        HashMap::new();

    for snapshot in snapshots {
        let sync_project = &snapshot.sync_project;
        anyhow::ensure!(
            roots.resolve(&snapshot.root.logical_root)? == snapshot.root,
            "memory project mapping changed before write"
        );
        let memory_relative = sync_project.join("memory");
        let dest_memory_dir =
            safe_join_within_sync_projects_root(sync_repo_path, projects_dir, &memory_relative)?;
        fs::create_dir_all(&dest_memory_dir)?;

        // Recheck the created directory and all of its parents before reading
        // or writing below it.
        let dest_memory_dir =
            safe_join_within_sync_projects_root(sync_repo_path, projects_dir, &memory_relative)?;
        let memory_metadata = fs::symlink_metadata(&dest_memory_dir)?;
        if memory_metadata.file_type().is_symlink() || !memory_metadata.is_dir() {
            anyhow::bail!(
                "auto-memory destination is not a regular directory: {}",
                memory_relative.display()
            );
        }

        let file_set = local_memory_by_sync
            .entry(sync_project.clone())
            .or_default();
        for (file_name, bytes) in &snapshot.files {
            file_set.insert(file_name.clone());
            let relative = memory_relative.join(file_name);
            let destination =
                safe_join_within_sync_projects_root(sync_repo_path, projects_dir, &relative)?;
            if let Ok(metadata) = fs::symlink_metadata(&destination) {
                if metadata.file_type().is_symlink() || !metadata.is_file() {
                    anyhow::bail!(
                        "auto-memory destination is not a regular file: {}",
                        relative.display()
                    );
                }
            }

            // Final fail-safe revalidation immediately before copy.
            let destination =
                safe_join_within_sync_projects_root(sync_repo_path, projects_dir, &relative)?;
            if let Ok(metadata) = fs::symlink_metadata(&destination) {
                if metadata.file_type().is_symlink() || !metadata.is_file() {
                    anyhow::bail!(
                        "auto-memory destination is not a regular file: {}",
                        relative.display()
                    );
                }
            }
            anyhow::ensure!(
                roots.resolve(&snapshot.root.logical_root)? == snapshot.root,
                "memory project mapping changed before write"
            );
            if let Ok(repository) = fs::read(&destination) {
                match versions.changed(&relative, bytes, &repository)? {
                    Changed::Neither => {
                        versions.agree(&relative, bytes);
                        continue;
                    }
                    // Another device has a newer version; the next pull settles it.
                    Changed::Repository | Changed::Both => continue,
                    Changed::Local => {}
                }
            }
            fs::write(&destination, bytes)?;
            versions.agree(&relative, bytes);
        }

        synced_count += 1;
    }
    if preserve_missing {
        return Ok((synced_count, 0));
    }

    let mut deleted_memory_count = 0;
    for (sync_project, local_files) in &local_memory_by_sync {
        let memory_relative = sync_project.join("memory");
        let remote_memory =
            safe_join_within_sync_projects_root(sync_repo_path, projects_dir, &memory_relative)?;
        let metadata = match fs::symlink_metadata(&remote_memory) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            anyhow::bail!(
                "auto-memory destination is not a regular directory: {}",
                memory_relative.display()
            );
        }

        for entry in fs::read_dir(&remote_memory)? {
            let entry = entry?;
            let file_name = entry.file_name();
            let entry_path = entry.path();
            let metadata = fs::symlink_metadata(&entry_path)?;
            if metadata.file_type().is_symlink() {
                anyhow::bail!(
                    "auto-memory destination contains a symlink: {}",
                    file_name.to_string_lossy()
                );
            }
            if !metadata.is_file() || local_files.contains(&file_name) {
                continue;
            }

            let relative = memory_relative.join(&file_name);
            if !versions.had(&relative, Some(&fs::read(&entry_path)?)) {
                continue; // new or changed on another device, so not deleted here
            }
            let canonical_root = validate_sync_projects_root(sync_repo_path, projects_dir)?;
            let candidate = safe_join_within_root(&canonical_root, &relative)?;
            validate_regular_candidate(&canonical_root, &candidate)?;
            // Final fail-safe revalidation immediately before unlink.
            let canonical_root = validate_sync_projects_root(sync_repo_path, projects_dir)?;
            let candidate = safe_join_within_root(&canonical_root, &relative)?;
            for snapshot in snapshots.iter().filter(|snapshot| &snapshot.sync_project == sync_project) {
                roots.resolve(&snapshot.root.logical_root)?;
            }
            validate_regular_candidate(&canonical_root, &candidate)?;
            fs::remove_file(candidate)?;
            versions.forget(&relative);
            deleted_memory_count += 1;
        }
    }

    Ok((synced_count, deleted_memory_count))
}

/// Push local Claude Code history to sync repository
///
/// `prune` controls the accidental-deletion policy:
/// - `false` (default): sessions present in the sync repo but missing locally
///   are treated as accidental loss and **protected** — they are kept in the
///   repo and a warning is printed. Use `ccs restore` to recover them.
/// - `true`: the missing sessions are force-deleted from the repo (physical
///   prune), which is the escape hatch for users who deliberately removed
///   files outside `ccs` and want the deletion propagated.
#[allow(clippy::too_many_arguments)]
pub fn push_history(
    commit_message: Option<&str>,
    push_remote: bool,
    branch: Option<&str>,
    exclude_attachments: bool,
    sync_config: bool,
    interactive: bool,
    prune: bool,
    scheduled: bool,
    verbosity: crate::VerbosityLevel,
) -> Result<()> {
    use crate::VerbosityLevel;
    let _diagnostics = super::push_diagnostics::Operation::start(scheduled || std::env::var_os("CCS_PUSH_PERF").is_some());
    let _push_stage = super::push_diagnostics::Stage::start("push");
    let lock_stage = super::push_diagnostics::Stage::start("state_lock");
    anyhow::ensure!(
        !scheduled || (!prune && !interactive),
        "scheduled push cannot prune or prompt"
    );
    let sync_config = sync_config && !scheduled;

    if verbosity != VerbosityLevel::Quiet {
        println!(
            "{}",
            tr!("正在推送会话...", "Pushing Claude Code history...")
                .cyan()
                .bold()
        );
    }

    let mut state = SyncState::load()?;

    // Serialize against any other process writing this repository. Held for the
    // rest of the function; a busy repository means someone else is already
    // syncing, so skipping is correct and must not be reported as a failure.
    let Some(_repo_lock) = crate::sync::repo_lock::RepoLock::acquire_or_report(
        &state.sync_repo_path,
        &tr!("推送", "push"),
        verbosity,
    )?
    else {
        if scheduled {
            crate::handlers::schedule::record_result(
                crate::handlers::schedule::ScheduledOutcome::LockBusy,
                None,
            )?;
        }
        return Ok(());
    };
    if std::env::var_os("CCS_AUTOMATIC_HOOK").is_some()
        && !crate::handlers::hooks::runtime_hooks_enabled()
    {
        return Ok(());
    }
    if scheduled {
        crate::handlers::schedule::record_result(
            crate::handlers::schedule::ScheduledOutcome::Running,
            None,
        )?;
    }
    let mut scheduled_changed = false;
    drop(lock_stage);
    let result = (|| -> Result<()> {
        let repo = scm::open(&state.sync_repo_path)?;
        let mut filter = FilterConfig::load()?;
        let root_mappings = filter.root_mappings()?;

        let claude_dir = claude_projects_dir()?;
        let roots_stage = super::push_diagnostics::Stage::start("root_validation");
        let roots = crate::project_roots::ProjectRootIndex::new(&claude_dir, &root_mappings)?;
        drop(roots_stage);
        // Override exclude_attachments if specified in command
        if exclude_attachments {
            filter.exclude_attachments = true;
        }
        // Read all local sessions before any repository mutation, including LFS setup.
        let discovery_stage = super::push_diagnostics::Stage::start("discovery_snapshot");
        let sessions: Vec<SessionDigest> = super::discovery::discover_local_digests(roots.roots(), &filter, scheduled)?;
        drop(discovery_stage);
        let routing_stage = super::push_diagnostics::Stage::start("session_routing");
        // Mapping from local project dir -> sync repo project dir (for memory sync)
        let mut project_dir_to_sync: HashMap<PathBuf, PathBuf> = HashMap::new();
        let mut session_projects = std::collections::BTreeSet::new();

        // Closure to compute the relative path for a session, respecting use_project_name_only
        let compute_relative_path =
            |session: &SessionDigest| -> Result<Option<PathBuf>> {
                if filter.use_project_name_only {
                    let filename = Path::new(&session.file_path)
                        .file_name()
                        .ok_or_else(|| anyhow::anyhow!("session file has no filename"))?;
                    let Some(project_name) = session.project_name.as_deref() else {
                        return Ok(None);
                    };
                    Ok(Some(safe_project_relative_path(project_name, filename)?))
                } else {
                    let logical = Path::new(&session.file_path).strip_prefix(&claude_dir)?;
                    anyhow::ensure!(logical.components().all(|component| matches!(component, std::path::Component::Normal(_))), "invalid logical session path");
                    Ok(Some(logical.to_path_buf()))
                }
            };
        for session in &sessions {
            if let Some(relative) = compute_relative_path(session)? {
                let root = roots.session_project_root(Path::new(&session.file_path))?;
                let Some(std::path::Component::Normal(sync_project)) = relative.components().next() else {
                    anyhow::bail!("invalid sync project component");
                };
                let project_name = sync_project.to_str().context("sync project is not UTF-8")?;
                crate::path_security::validate_project_component(project_name)?;
                session_projects.insert(project_name.to_string());
                project_dir_to_sync.entry(root.logical_root).or_insert_with(|| PathBuf::from(sync_project));
            }
        }
        drop(routing_stage);
        let memory_stage = super::push_diagnostics::Stage::start("memory_snapshot");
        // Scheduled runs must read every memory byte before LFS, mkdir, or session writes.
        let memory_snapshots = if scheduled && filter.auto_memory.enabled {
            Some(prepare_memory_snapshots(
                &roots,
                &project_dir_to_sync,
            )?)
        } else {
            None
        };
        drop(memory_stage);
        let setup_stage = super::push_diagnostics::Stage::start("repository_setup");

        // Must precede every repository read or write below: files outside a
        // partial checkout look absent and would be overwritten in history.
        super::scope::ensure_projects(repo.as_ref(), &state.sync_repo_path, &filter, || {
            let mut projects = super::scope::local_projects(&filter)?;
            projects.extend(session_projects);
            Ok(projects)
        })?;

        // Set up LFS if enabled
        if filter.enable_lfs {
            if verbosity != VerbosityLevel::Quiet {
                println!(
                    "{}",
                    tr!(
                        "  正在{} Git LFS...",
                        "  {} Git LFS...",
                        tr!("设置", "Configuring").cyan()
                    )
                );
            }
            scm::lfs::setup(&state.sync_repo_path, &filter.lfs_patterns)
                .with_context(|| tr!("设置 Git LFS 失败", "Failed to set up Git LFS"))?;
        }

        // The Claude root and every external mapping were checked before repository writes.
        if filter.external_projects_root.is_none() {
            validate_directory_root(&claude_dir)?;
        }

        // Check directory structure consistency before pushing. The projects root
        // is an untrusted checkout boundary: it must be a real directory inside
        // the sync repository, never a symlink to an external tree.
        let projects_dir = state.sync_repo_path.join(&filter.sync_subdirectory);
        if !projects_dir.exists() {
            fs::create_dir_all(&projects_dir)?;
        }
        let projects_dir = validate_sync_projects_root(&state.sync_repo_path, &projects_dir)?;
        {
            let structure_check = if super::scope::is_partial_checkout(repo.as_ref())? {
                check_directory_names(
                    super::scope::repo_projects(repo.as_ref(), &filter)?.into_keys(),
                    filter.use_project_name_only,
                )
            } else {
                check_directory_structure_consistency(&projects_dir, filter.use_project_name_only)
            };

            if !structure_check.is_consistent {
                if let Some(warning) = &structure_check.warning {
                    if verbosity != VerbosityLevel::Quiet {
                        println!();
                        println!(
                            "{}",
                            tr!(
                                "⚠️  目录结构不一致警告",
                                "⚠️  Inconsistent directory structure"
                            )
                            .yellow()
                            .bold()
                        );
                        println!("{}", "─".repeat(50).dimmed());
                        println!("{}", warning.yellow());
                        println!();
                    }

                    if interactive && interactive_conflict::is_interactive() {
                        let proceed = Confirm::new(&tr!("是否继续推送？", "Continue pushing?"))
                            .with_default(false)
                            .with_help_message(&tr!(
                                "建议先清理目录结构再继续",
                                "Cleaning up the directory structure first is recommended"
                            ))
                            .prompt()
                            .with_context(|| tr!("取消确认", "Failed to get confirmation"))?;

                        if !proceed {
                            println!("\n{}", tr!("推送已取消。", "Push cancelled.").yellow());
                            println!(
                                "{}",
                                tr!(
                                    "提示：使用 '{}' 可以切换同步模式",
                                    "Hint: use '{}' to switch the sync mode",
                                    format!(
                                        "{} config --use-project-name-only <true|false>",
                                        BINARY_NAME
                                    )
                                    .cyan()
                                )
                            );
                            return Ok(());
                        }
                    } else if verbosity != VerbosityLevel::Quiet {
                        println!(
                            "{}",
                            tr!(
                                "使用 --interactive 选项可以在不一致时选择是否继续",
                                "Use --interactive to choose whether to continue when this happens"
                            )
                            .dimmed()
                        );
                    }
                }
            }
        }

        // Get the current branch name for operation record
        let branch_name = branch
            .map(|s| s.to_string())
            .or_else(|| repo.current_branch().ok())
            .unwrap_or_else(|| "main".to_string());

        // Discover all sessions
        if verbosity != VerbosityLevel::Quiet {
            println!(
                "{}",
                tr!(
                    "  正在{}会话...",
                    "  {} conversation sessions...",
                    tr!("查找", "Discovering").cyan()
                )
            );
        }
        if verbosity != VerbosityLevel::Quiet {
            println!(
                "{}",
                tr!(
                    "  {} {} 个会话",
                    "  {} {} sessions",
                    tr!("找到", "Found").green(),
                    sessions.len()
                )
            );
        }

        // Check for project name collisions when using project-name-only mode
        if filter.use_project_name_only {
            let mut collisions = super::discovery::local_projects_by_name(roots.roots());
            collisions.retain(|_, paths| paths.len() > 1);
            if !collisions.is_empty() && verbosity != VerbosityLevel::Quiet {
                println!();
                println!(
                    "{}",
                    tr!(
                        "注意: 有多个项目同名:",
                        "Warning: Multiple projects map to the same name:"
                    )
                    .yellow()
                    .bold()
                );
                for (name, paths) in &collisions {
                    println!(
                        "{}",
                        tr!(
                            "  {} -> {} 个位置:",
                            "  {} -> {} locations:",
                            name.cyan(),
                            paths.len()
                        )
                    );
                    for path in paths.iter().take(3) {
                        let display_path = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("unknown");
                        println!("    - {}", display_path);
                    }
                    if paths.len() > 3 {
                        println!(
                            "{}",
                            tr!("    ... 还有 {} 个", "    ... and {} more", paths.len() - 3)
                        );
                    }
                }
                println!();
                println!(
                    "{}",
                    tr!(
                        "同名项目的会话会放进同一个目录。",
                        "Sessions from colliding projects will be merged into the same directory."
                    )
                    .yellow()
                );
                println!();
            }
        }

        // ============================================================================
        // COPY SESSIONS AND TRACK CHANGES
        // ============================================================================
        // Note: projects_dir was validated above as the trusted sync root.

        // Discover existing sessions in sync repo to determine operation type
        if verbosity != VerbosityLevel::Quiet {
            println!(
                "{}",
                tr!(
                    "  正在{}会话到同步仓库...",
                    "  {} sessions to sync repository...",
                    tr!("复制", "Copying").cyan()
                )
            );
        }
        drop(setup_stage);
        let existing_stage = super::push_diagnostics::Stage::start("existing_discovery");
        let existing_sessions: Vec<SessionDigest> = discover_repo_digests(&projects_dir, &filter)?;
        let existing_map: HashMap<_, _> = existing_sessions
            .iter()
            .map(|s| (s.session_id.clone(), s))
            .collect();
        drop(existing_stage);
        // A previous incomplete pull protects the guarded session/path across all
        // later remote revisions until a pull completes the current revision.
        // Corrupt guard state fails closed.
        let pull_guard = PullGuardRegistry::load()?;

        let write_stage = super::push_diagnostics::Stage::start("session_writes");

        // Track pushed conversations for operation record
        let mut pushed_conversations: Vec<ConversationSummary> = Vec::new();
        let mut added_count = 0;
        let mut modified_count = 0;
        let mut unchanged_count = 0;

        // Track sessions skipped due to missing cwd
        let mut skipped_no_cwd = 0;
        let mut skipped_pull_guard = 0;
        let mut skipped_changing = 0;

        for session in &sessions {
            let logical = Path::new(&session.file_path).strip_prefix(&claude_dir)?;
            let (source_root, source_relative) =
                roots.file_boundary(logical)?;
            validate_regular_candidate(&source_root, &source_root.join(source_relative))?;
            let relative_path = match compute_relative_path(session)? {
                Some(path) => path,
                None => {
                    skipped_no_cwd += 1;
                    log::debug!("Skipping session {} (no cwd)", session.session_id);
                    continue;
                }
            };

            let dest_path = safe_join_within_root(&projects_dir, &relative_path)?;

            let existing = existing_map.get(&session.session_id);
            if let Some(existing_remote) = existing {
                if pull_guard.suppresses_push(
                    &session.session_id,
                    &relative_path,
                    Path::new(&existing_remote.file_path),
                )? {
                    skipped_pull_guard += 1;
                    log::warn!(
                        "Skipping push for unresolved pull session {} at {}",
                        session.session_id,
                        relative_path.display()
                    );
                    continue;
                }
            }

            // Determine operation type based on existing state
            let operation = match existing {
                Some(existing) if existing.content_hash == session.content_hash => {
                    SyncOperation::Unchanged
                }
                Some(_) => SyncOperation::Modified,
                None => SyncOperation::Added,
            };

            // Write the session file unless identical content is already there
            if should_write_session(
                operation,
                existing.map(|s| Path::new(s.file_path.as_str())),
                &dest_path,
            ) {
                roots.session_project_root(Path::new(&session.file_path))?;
                // Discovery kept only a digest, so read the transcript again. A file that
                // was replaced or is mid-write in the meantime waits for the next push.
                let source = roots.file_boundary(logical)?;
                let current = source_session(&source.0.join(&source.1), scheduled)
                    .ok()
                    .filter(|current| {
                        current.session_id == session.session_id
                            && current.project_name() == session.project_name.as_deref()
                    });
                let Some(current) = current else {
                    skipped_changing += 1;
                    log::warn!(
                        "Deferring session {} because it changed while being pushed",
                        session.session_id
                    );
                    continue;
                };
                current.write_to_file(&dest_path)?;
            }
            match operation {
                SyncOperation::Added => added_count += 1,
                SyncOperation::Modified => modified_count += 1,
                _ => unchanged_count += 1,
            }

            // Track this session in pushed conversations
            let relative_path_str = relative_path.to_string_lossy().to_string();
            match ConversationSummary::new(
                session.session_id.clone(),
                relative_path_str.clone(),
                session.latest_timestamp.clone(),
                session.message_count,
                operation,
            ) {
                Ok(summary) => pushed_conversations.push(summary),
                Err(e) => log::warn!("Failed to create summary for {}: {}", relative_path_str, e),
            }
        }
        drop(write_stage);
        let missing_stage = super::push_diagnostics::Stage::start("missing_sessions");

        // ============================================================================
        // SHOW SUMMARY AND INTERACTIVE CONFIRMATION
        // ============================================================================
        if verbosity != VerbosityLevel::Quiet {
            println!();
            println!("{}", tr!("推送概览:", "Push Summary:").bold().cyan());
            println!(
                "{}",
                tr!("  {} 新增: {}", "  {} Added: {}", "•".green(), added_count)
            );
            println!(
                "{}",
                tr!(
                    "  {} 修改: {}",
                    "  {} Modified: {}",
                    "•".yellow(),
                    modified_count
                )
            );
            println!(
                "{}",
                tr!(
                    "  {} 未变: {}",
                    "  {} Unchanged: {}",
                    "•".dimmed(),
                    unchanged_count
                )
            );
            let total_with_cwd = sessions.len().saturating_sub(skipped_no_cwd);
            println!(
                "{}",
                tr!(
                    "  {} 已跳过（没有 cwd）: {}",
                    "  {} Skipped (no cwd): {}",
                    "•".dimmed(),
                    skipped_no_cwd
                )
            );
            let oversized = crate::session_diagnostics::oversized_sessions_under(&claude_dir);
            if oversized > 0 {
                println!(
                    "{}",
                    tr!(
                        "  {} 已跳过（超过 {}）: {}",
                        "  {} Skipped (>{}): {}",
                        "•".yellow(),
                        crate::session_diagnostics::format_mb(filter.max_file_size_bytes),
                        oversized
                    )
                );
            }
            println!(
                "{}",
                tr!(
                    "  {} 已跳过（上次拉取未完成）: {}",
                    "  {} Skipped (incomplete pull guard): {}",
                    "•".yellow(),
                    skipped_pull_guard
                )
            );
            if skipped_changing > 0 {
                println!(
                    "{}",
                    tr!(
                        "  {} 暂缓（推送时有变化）: {}",
                        "  {} Deferred (changed during push): {}",
                        "•".yellow(),
                        skipped_changing
                    )
                );
            }
            println!(
                "{}",
                tr!(
                    "  {} 会话（能识别项目）: {}",
                    "  {} Sessions (with project context): {}",
                    "•".cyan(),
                    total_with_cwd
                )
            );
            println!();
        }

        // Show detailed file list in verbose mode
        if verbosity == VerbosityLevel::Verbose {
            println!("{}", tr!("将推送的文件:", "Files to be pushed:").bold());
            for (idx, session) in sessions.iter().enumerate().take(20) {
                let Some(relative_path) = compute_relative_path(session)? else {
                    continue;
                };

                let status = match existing_map.get(&session.session_id) {
                    Some(existing) if existing.content_hash == session.content_hash => {
                        tr!("未变", "unchanged").dimmed()
                    }
                    Some(_) => tr!("修改", "modified").yellow(),
                    None => tr!("新增", "new").green(),
                };

                println!("  {}. {} [{}]", idx + 1, relative_path.display(), status);
            }
            if sessions.len() > 20 {
                println!(
                    "{}",
                    tr!("  ... 还有 {} 个", "  ... and {} more", sessions.len() - 20)
                );
            }
            println!();
        }

        // Interactive confirmation
        if interactive && interactive_conflict::is_interactive() {
            let confirm = Confirm::new(&tr!(
                "确认推送？",
                "Do you want to proceed with pushing these changes?"
            ))
            .with_default(true)
            .with_help_message(&tr!(
                "会提交并推送到同步仓库",
                "This will commit and push to the sync repository"
            ))
            .prompt()
            .with_context(|| tr!("未能读取确认结果", "Failed to get confirmation"))?;

            if !confirm {
                println!("\n{}", tr!("已取消推送。", "Push cancelled.").yellow());
                return Ok(());
            }
        }

        // ============================================================================
        // SYNC DEVICE CONFIGURATION (if enabled)
        // ============================================================================
        if sync_config && filter.config_sync.enabled && filter.config_sync.push_with_config {
            if verbosity != VerbosityLevel::Quiet {
                println!();
                println!(
                    "{}",
                    tr!(
                        "  正在{}设备配置...",
                        "  {} device configuration...",
                        tr!("同步", "Syncing").cyan()
                    )
                );
            }

            // Use config_sync handler to push configuration files (no commit)
            match crate::handlers::config_sync::push_config_files(&filter.config_sync) {
                Ok(synced_files) => {
                    if !synced_files.is_empty() {
                        if verbosity != VerbosityLevel::Quiet {
                            println!(
                                "{}",
                                tr!(
                                    "  {} 已同步设备配置:",
                                    "  {} Device configuration synced:",
                                    "✓".green()
                                )
                            );
                            for file in &synced_files {
                                println!("    - {}", file.dimmed());
                            }
                        }
                    } else if verbosity == VerbosityLevel::Verbose {
                        println!(
                            "{}",
                            tr!(
                                "  {} 没有要同步的配置文件",
                                "  {} No configuration files to sync",
                                "ℹ".dimmed()
                            )
                        );
                    }
                }
                Err(e) => {
                    log::warn!("Failed to sync device configuration: {}", e);
                    if verbosity != VerbosityLevel::Quiet {
                        println!(
                            "{}",
                            tr!(
                                "  {} 同步设备配置失败: {}",
                                "  {} Failed to sync device configuration: {}",
                                "⚠".yellow(),
                                e
                            )
                        );
                    }
                }
            }
        }

        // ============================================================================
        // DETECT LOCALLY-MISSING SESSIONS IN SYNC REPO
        // ============================================================================
        // Compare sync repo files against local files to find sessions that exist
        // in the repo but are missing locally. Only consider sync-repo project
        // dirs that have a corresponding local project dir — this prevents
        // touching sessions pushed by other devices for projects absent here.
        //
        // These missing sessions are either:
        //   * accidental local loss → protected by default (kept in repo),
        //   * force-pruned when `--prune` is set.
        let mut deleted_from_repo = 0;

        let missing_in_repo: Vec<PathBuf> = {
            // Build a set of local session file names grouped by project dir name
            // (the encoded directory name under ~/.claude/projects/)
            let mut local_files_by_project: HashMap<String, std::collections::HashSet<String>> =
                HashMap::new();

            for expected in roots.roots() {
                let root = roots.resolve(&expected.logical_root)?;
                let mut file_names = std::collections::HashSet::new();
                for file in fs::read_dir(&root.physical_root)? {
                    let file = file?;
                    if let Some(name) = file.file_name().to_str() {
                        if name.ends_with(".jsonl") {
                            file_names.insert(name.to_string());
                        }
                    }
                }
                local_files_by_project.insert(root.project_dir, file_names);
            }

            collect_missing_repo_sessions(
                &projects_dir,
                &filter,
                &sessions,
                &local_files_by_project,
            )
        };

        // Delete-unlock window: when active, treat ordinary locally-missing sessions as
        // intentional deletions (same as --prune, no tombstone). Maintenance-suppressed
        // Claude sessions remain protected unless the user explicitly passes --prune.
        let unlock_remaining = if scheduled {
            None
        } else {
            crate::sync::delete_unlock::status().ok().flatten()
        };
        let action = decide_missing_action(prune, unlock_remaining);
        let maintenance_state = if missing_in_repo.is_empty() {
            None
        } else {
            match ConfigManager::config_dir().and_then(|config_dir| {
                crate::session_maintenance::state::StateStore::from_config_dir(&config_dir).load()
            }) {
                Ok(state) => Some(state),
                Err(error) => {
                    if matches!(action, MissingAction::PruneUnlock(_)) {
                        return Err(error).context(
                            tr!(
                                "无法读取维护状态，没有按删除放行窗口执行删除。请修复状态文件，或改用 --prune",
                                "maintenance state is unavailable; refusing delete-unlock prune. \
                                 Repair the state file or use explicit --prune"
                            ),
                        );
                    }
                    log::warn!(
                    "Failed to load maintenance state; continuing without suppression classification: {}",
                    error
                );
                    None
                }
            }
        };
        let (_suppressed_missing, ordinary_missing) =
            partition_missing_repo_sessions(&missing_in_repo, maintenance_state.as_ref());

        if missing_in_repo.is_empty() {
            // Nothing missing locally — no protection or pruning needed.
        } else {
            match action {
                MissingAction::PruneManual | MissingAction::PruneUnlock(_) => {
                    let mut actionable_missing =
                        missing_for_action(&missing_in_repo, maintenance_state.as_ref(), &action);
                    actionable_missing.retain(|relative| {
                        let remote_file = projects_dir.join(relative);
                        !pull_guard
                            .protects_remote_path(relative, &remote_file)
                            .unwrap_or(true)
                    });
                    // Physical sync of the deletion. No tombstone is written —
                    // prune/window are physical syncs, not intentional-delete
                    // registrations.
                    match prune_missing_repo_sessions(
                        &state.sync_repo_path,
                        &projects_dir,
                        &actionable_missing,
                    ) {
                        Ok(count) => {
                            deleted_from_repo = count;
                            for relative in &actionable_missing {
                                log::debug!("Pruned missing session: {}", relative.display());
                            }
                        }
                        Err(error) => {
                            log::warn!("Failed to prune missing sessions safely: {}", error);
                        }
                    }
                    if verbosity != VerbosityLevel::Quiet {
                        match action {
                            MissingAction::PruneUnlock(mins) => {
                                println!(
                                "{}", tr!(
                                    "  {} 删除放行窗口生效中，已同步删除 {} 个 session（剩余 {} 分钟）",
                                    "  {} Deletion window is open: deleted {} sessions from the sync repo ({} minutes left)",
                                    "🔓".yellow(),
                                    deleted_from_repo,
                                    mins
                                ));
                            }
                            _ => {
                                println!(
                                    "{}",
                                    tr!(
                                        "  {} 已从同步仓库删除 {} 个本机没有的会话",
                                        "  {} Pruned {} missing sessions from sync repo",
                                        "✓".green(),
                                        deleted_from_repo
                                    )
                                );
                            }
                        }
                    }
                }
                MissingAction::Protect => {
                    // Protection mode: refuse to propagate the local absence. The
                    // repo keeps these sessions so they survive as a recoverable
                    // backup. Suppressed maintenance sessions are intentionally
                    // omitted from this warning because their absence is expected.
                    if !ordinary_missing.is_empty() && verbosity != VerbosityLevel::Quiet {
                        println!(
                        "{}", tr!(
                            "  {} 同步仓库中有 {} 个会话本机没有，已保留，不会删除。",
                            "  {} Detected {} session(s) missing locally but present in sync repo — protected from deletion.",
                            "⚠".yellow(),
                            ordinary_missing.len()
                        ));
                        println!(
                            "{}",
                            tr!(
                                "    {} 用 '{}' 恢复，或用 '{}' 强制删除。",
                                "    {} Use '{}' to recover them, or '{}' to force-delete.",
                                "→".cyan(),
                                format!("{} session restore", BINARY_NAME).cyan(),
                                format!("{} push --prune", BINARY_NAME).cyan()
                            )
                        );
                    }
                    if !ordinary_missing.is_empty() {
                        log::info!(
                        "Protected {} missing sessions from deletion (use --prune or unlock-delete to force)",
                        ordinary_missing.len()
                    );
                    }
                }
            }
        }
        drop(missing_stage);
        let memory_write_stage = super::push_diagnostics::Stage::start("memory_writes");

        // ============================================================================
        // SYNC AUTO MEMORY DIRECTORIES
        // ============================================================================
        if filter.auto_memory.enabled {
            if verbosity != VerbosityLevel::Quiet {
                println!();
                println!(
                    "{}",
                    tr!(
                        "  正在{}自动记忆目录...",
                        "  {} auto memory directories...",
                        tr!("同步", "Syncing").cyan()
                    )
                );
            }

            let mut versions = MemoryVersions::load(repo.as_ref(), &filter.sync_subdirectory)?;
            let (synced_count, deleted_memory_count) = sync_auto_memory_directories(
                &state.sync_repo_path,
                &projects_dir,
                &roots,
                &project_dir_to_sync,
                scheduled,
                memory_snapshots.as_deref(),
                &mut versions,
            )?;
            versions.save()?;

            if synced_count > 0 {
                if verbosity != VerbosityLevel::Quiet {
                    println!(
                        "{}",
                        tr!(
                            "  {} 已同步 {} 个记忆目录",
                            "  {} Synced {} memory directories",
                            "✓".green(),
                            synced_count
                        )
                    );
                }
            } else if verbosity == VerbosityLevel::Verbose {
                println!(
                    "{}",
                    tr!(
                        "  {} 没有记忆目录",
                        "  {} No memory directories found",
                        "ℹ".dimmed()
                    )
                );
            }

            if deleted_memory_count > 0 && verbosity != VerbosityLevel::Quiet {
                println!(
                    "{}",
                    tr!(
                        "  {} 已从同步仓库移除 {} 个删掉的记忆文件",
                        "  {} Removed {} deleted memory files from sync repo",
                        "✓".green(),
                        deleted_memory_count
                    )
                );
            }
        }
        drop(memory_write_stage);
        let commit_stage = super::push_diagnostics::Stage::start("commit_remote");

        // ============================================================================
        // COMMIT AND PUSH CHANGES
        // ============================================================================
        repo.stage_all()?;

        let has_changes = repo.has_changes()?;
        scheduled_changed = has_changes;
        if has_changes {
            // Get the current commit hash before making any changes
            // This allows us to undo the push later by resetting to this commit
            // Note: We don't create file snapshots for push - git already has history!
            // Undo push simply does `git reset` to this commit.
            // On a brand new repo with no commits, this will be None (no undo available for first push)
            let commit_before_push = repo.current_commit_hash().ok();

            if let Some(ref hash) = commit_before_push {
                if verbosity != VerbosityLevel::Quiet {
                    println!(
                        "{}",
                        tr!(
                            "  {} 已记录提交 {}，可用于撤销",
                            "  {} Recorded commit {} for undo",
                            "✓".green(),
                            &hash[..8]
                        )
                    );
                }
            } else if verbosity != VerbosityLevel::Quiet {
                println!(
                    "{}",
                    tr!(
                        "  {} 首次推送，没有可撤销到的提交",
                        "  {} First push - no previous commit to undo to",
                        "ℹ".cyan()
                    )
                );
            }

            let default_message = format!(
                "Sync {} sessions at {}",
                sessions.len(),
                chrono::Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
            );
            let message = commit_message.unwrap_or(&default_message);

            if verbosity != VerbosityLevel::Quiet {
                println!(
                    "{}",
                    tr!(
                        "  正在{}改动...",
                        "  {} changes...",
                        tr!("提交", "Committing").cyan()
                    )
                );
            }
            repo.commit(message)?;
            if verbosity != VerbosityLevel::Quiet {
                println!(
                    "{}",
                    tr!(
                        "  {} 已提交: {}",
                        "  {} Committed: {}",
                        "✓".green(),
                        message
                    )
                );
            }

            // Kept until the operation record (undo information) is saved.
            let push_error = if push_remote && state.has_remote {
                push_commits(repo.as_ref(), &mut state, &branch_name, verbosity).err()
            } else {
                None
            };

            // ============================================================================
            // CREATE AND SAVE OPERATION RECORD
            // ============================================================================
            let mut operation_record = OperationRecord::new(
                OperationType::Push,
                Some(branch_name.clone()),
                pushed_conversations.clone(),
            );

            // Store commit hash for undo (no file snapshot needed - git has history)
            // On first push (no prior commits), this will be None
            operation_record.commit_hash = commit_before_push;

            // Load operation history and add this operation
            let mut history = match OperationHistory::load() {
                Ok(h) => h,
                Err(e) => {
                    log::warn!("Failed to load operation history: {}", e);
                    log::info!("Creating new history...");
                    OperationHistory::default()
                }
            };

            if let Err(e) = history.add_operation(operation_record) {
                log::warn!("Failed to save operation to history: {}", e);
                log::info!("Push completed successfully, but history was not updated.");
            }

            // If push failed, propagate the error so the process exits with non-zero code.
            // The operation record is already saved above, preserving undo capability.
            if let Some(e) = push_error {
                return Err(e);
            }
        } else {
            if verbosity != VerbosityLevel::Quiet {
                println!(
                    "{}",
                    tr!(
                        "  {} 没有要提交的改动",
                        "  {} No changes to commit",
                        tr!("提示:", "Note:").yellow()
                    )
                );
            }
            // An earlier push may have failed after its commit was made.
            if push_remote
                && state.has_remote
                && repo.current_commit_hash().is_ok()
                && repo.unpushed_commits("origin", &branch_name)? != Some(0)
            {
                push_commits(repo.as_ref(), &mut state, &branch_name, verbosity)?;
                scheduled_changed = true;
            }
        }
        drop(commit_stage);

        // ============================================================================
        // DISPLAY SUMMARY TO USER
        // ============================================================================
        if verbosity != VerbosityLevel::Quiet {
            println!(
                "\n{}",
                tr!("=== 推送结果 ===", "=== Push Summary ===")
                    .bold()
                    .cyan()
            );

            // Show operation statistics
            let stats_msg = if deleted_from_repo > 0 {
                tr!(
                    "  新增 {}    修改 {}    删除 {}    未变 {}",
                    "  {} Added    {} Modified    {} Deleted    {} Unchanged",
                    format!("{added_count}").green(),
                    format!("{modified_count}").cyan(),
                    format!("{deleted_from_repo}").red(),
                    format!("{unchanged_count}").dimmed(),
                )
            } else {
                tr!(
                    "  新增 {}    修改 {}    未变 {}",
                    "  {} Added    {} Modified    {} Unchanged",
                    format!("{added_count}").green(),
                    format!("{modified_count}").cyan(),
                    format!("{unchanged_count}").dimmed(),
                )
            };
            println!("{stats_msg}");
            println!();

            // Group conversations by project (top-level directory)
            let mut by_project: HashMap<String, Vec<&ConversationSummary>> = HashMap::new();
            for conv in &pushed_conversations {
                // Skip unchanged conversations in detailed output
                if conv.operation == SyncOperation::Unchanged {
                    continue;
                }

                let project = conv
                    .project_path
                    .split('/')
                    .next()
                    .unwrap_or("unknown")
                    .to_string();
                by_project.entry(project).or_default().push(conv);
            }

            // Display conversations grouped by project
            if !by_project.is_empty() {
                println!("{}", tr!("已推送的会话:", "Pushed Conversations:").bold());

                let mut projects: Vec<_> = by_project.keys().collect();
                projects.sort();

                for project in projects {
                    let conversations = &by_project[project];
                    println!(
                        "\n  {} {}/",
                        tr!("项目:", "Project:").bold(),
                        project.cyan()
                    );

                    for conv in conversations.iter().take(MAX_CONVERSATIONS_TO_DISPLAY) {
                        let operation_str = match conv.operation {
                            SyncOperation::Added => tr!("新增", "ADD").green(),
                            SyncOperation::Modified => tr!("修改", "MOD").cyan(),
                            SyncOperation::Conflict => tr!("冲突", "CONFLICT").yellow(),
                            SyncOperation::Unchanged => "---".dimmed(),
                        };

                        let timestamp_str = conv
                            .timestamp
                            .as_ref()
                            .and_then(|t| {
                                // Extract just the date portion for compact display
                                t.split('T').next()
                            })
                            .map(str::to_string)
                            .unwrap_or_else(|| tr!("未知", "unknown"));

                        println!(
                            "{}",
                            tr!(
                                "    {} {}（{} 条消息，{}）",
                                "    {} {} ({}msg, {})",
                                operation_str,
                                conv.project_path,
                                conv.message_count,
                                timestamp_str.dimmed()
                            )
                        );
                    }

                    if conversations.len() > MAX_CONVERSATIONS_TO_DISPLAY {
                        println!(
                            "{}",
                            tr!(
                                "    {} 还有 {} 个会话",
                                "    {} ... and {} more conversations",
                                "...".dimmed(),
                                conversations.len() - MAX_CONVERSATIONS_TO_DISPLAY
                            )
                        );
                    }
                }
            }

            println!("\n{}", tr!("推送完成", "Push complete!").green().bold());
        }

        // Scheduled runs do not mutate unrelated snapshot maintenance state.
        if !scheduled {
            if let Err(e) = crate::undo::cleanup_old_snapshots(None, false) {
                log::warn!("Failed to cleanup old snapshots: {}", e);
            }
        }
        Ok(())
    })();
    if scheduled {
        use crate::handlers::schedule::{record_result, ScheduledOutcome};
        let outcome = match &result {
            Err(_) => ScheduledOutcome::Error,
            Ok(()) if scheduled_changed => ScheduledOutcome::Success,
            Ok(()) => ScheduledOutcome::NoChanges,
        };
        record_result(
            outcome,
            result
                .as_ref()
                .err()
                .map(|_| "scheduled push failed; inspect CCS log"),
        )?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_session_at_same_path_skips_rewrite() {
        let dest = Path::new("/repo/projects/myproj/s1.jsonl");

        // Identical content already at the destination: nothing to write.
        assert!(!should_write_session(
            SyncOperation::Unchanged,
            Some(dest),
            dest
        ));
        // Unchanged but found at a different layout path: still write, or the
        // current-mode destination would never be created.
        assert!(should_write_session(
            SyncOperation::Unchanged,
            Some(Path::new("/repo/projects/-Users-abc-myproj/s1.jsonl")),
            dest
        ));
        assert!(should_write_session(SyncOperation::Added, None, dest));
        assert!(should_write_session(
            SyncOperation::Modified,
            Some(dest),
            dest
        ));
    }

    #[test]
    fn test_is_degraded_result_not_error() {
        let result = PushResult::Degraded {
            conflicts: vec![PathBuf::from("session-conflict-1.jsonl")],
        };
        assert!(matches!(result, PushResult::Degraded { .. }));
    }

    #[test]
    fn test_drift_check_returns_false_without_pointer() {
        assert!(!has_last_synced_commit_drift(None, "abc123", true));
    }

    #[test]
    fn test_drift_check_true_when_diverged() {
        assert!(has_last_synced_commit_drift(
            Some("old-hash"),
            "new-hash",
            false
        ));
    }

    #[test]
    fn test_drift_check_false_when_ancestor() {
        assert!(!has_last_synced_commit_drift(
            Some("ancestor"),
            "descendant",
            true
        ));
    }

    #[test]
    fn test_drift_check_false_when_same_hash() {
        assert!(!has_last_synced_commit_drift(
            Some("same-hash"),
            "same-hash",
            true
        ));
    }

    #[test]
    fn test_find_rebase_conflict_files_detects_markers() {
        let dir = tempfile::TempDir::new().unwrap();

        // File with conflict markers
        let conflict_file = dir.path().join("session.jsonl");
        std::fs::write(
            &conflict_file,
            "<<<<<<< HEAD\nline1\n=======\nline2\n>>>>>>> branch\n",
        )
        .unwrap();

        // Normal file without markers
        let normal_file = dir.path().join("other.jsonl");
        std::fs::write(&normal_file, "{\"key\": \"value\"}\n").unwrap();

        // Non-jsonl file with markers (should be skipped)
        let txt_file = dir.path().join("notes.txt");
        std::fs::write(&txt_file, "<<<<<<< HEAD\nconflict\n").unwrap();

        let conflicts = find_rebase_conflict_files(dir.path());
        assert_eq!(conflicts.len(), 1, "should find exactly one conflict file");
        assert_eq!(
            conflicts[0], conflict_file,
            "should find the jsonl file with conflict markers"
        );
    }

    #[test]
    fn test_find_rebase_conflict_files_empty_when_no_conflicts() {
        let dir = tempfile::TempDir::new().unwrap();

        let normal_file = dir.path().join("session.jsonl");
        std::fs::write(&normal_file, "{\"key\": \"value\"}\n").unwrap();

        let conflicts = find_rebase_conflict_files(dir.path());
        assert!(conflicts.is_empty(), "should find no conflict files");
    }

    #[test]
    fn test_find_rebase_conflict_files_skips_hidden_dirs() {
        let dir = tempfile::TempDir::new().unwrap();

        // File in .git dir with conflict markers (should be skipped)
        let git_dir = dir.path().join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(git_dir.join("conflict.jsonl"), "<<<<<<< HEAD\nconflict\n").unwrap();

        // File in normal dir with conflict markers (should be found)
        let nested = dir.path().join("projects").join("my-project");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("session.jsonl"), "<<<<<<< HEAD\nconflict\n").unwrap();

        let conflicts = find_rebase_conflict_files(dir.path());
        assert_eq!(
            conflicts.len(),
            1,
            "should skip .git but find conflict in projects dir"
        );
        assert!(conflicts[0].ends_with("session.jsonl"));
    }

    #[cfg(unix)]
    #[test]
    fn rebase_conflict_scan_skips_directory_and_file_symlinks() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_conflict = outside.path().join("conflict.jsonl");
        fs::write(&outside_conflict, "<<<<<<< HEAD\nconflict\n").unwrap();
        symlink(outside.path(), temp.path().join("escape")).unwrap();
        symlink(&outside_conflict, temp.path().join("alias.jsonl")).unwrap();

        assert!(find_rebase_conflict_files(temp.path()).is_empty());
    }

    #[test]
    fn auto_memory_snapshot_preserves_preflight_bytes_and_scheduled_missing_files() {
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().join("local");
        let project = local.join("project");
        let memory = project.join("memory");
        let repo = temp.path().join("repo");
        let projects = repo.join("projects");
        let remote = projects.join("project/memory");
        fs::create_dir_all(&memory).unwrap();
        fs::create_dir_all(&remote).unwrap();
        fs::write(memory.join("note.md"), b"preflight\0\xff").unwrap();
        fs::write(remote.join("missing.md"), b"retain scheduled").unwrap();
        let destinations = HashMap::from([(project, PathBuf::from("project"))]);
        let roots = crate::project_roots::ProjectRootIndex::new(&local, &[]).unwrap();
        let snapshots = prepare_memory_snapshots(&roots, &destinations).unwrap();
        fs::write(memory.join("note.md"), b"changed after preflight").unwrap();
        let result = sync_auto_memory_directories(
            &repo,
            &projects,
            &roots,
            &destinations,
            true,
            Some(&snapshots), &mut MemoryVersions::blank())
        .unwrap();
        assert_eq!(result, (1, 0));
        assert_eq!(
            fs::read(remote.join("note.md")).unwrap(),
            b"preflight\0\xff"
        );
        assert_eq!(
            fs::read(remote.join("missing.md")).unwrap(),
            b"retain scheduled"
        );
        // A file never seen here may be new from another device; only one that was synced
        // here before counts as deleted.
        let mut versions = MemoryVersions::blank();
        let push = |versions: &mut MemoryVersions<'_>| {
            sync_auto_memory_directories(
                &repo,
                &projects,
                &roots,
                &destinations,
                false,
                None,
                versions,
            )
            .unwrap()
        };
        assert_eq!(push(&mut versions), (1, 0));
        versions.agree(Path::new("project/memory/missing.md"), b"retain scheduled");
        assert_eq!(push(&mut versions), (1, 1));
        assert_eq!(
            fs::read(remote.join("note.md")).unwrap(),
            b"changed after preflight"
        );
        assert!(!remote.join("missing.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn auto_memory_preflight_failure_does_not_write_any_destination() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().join("local");
        let repo = temp.path().join("repo");
        let projects = repo.join("projects");
        let good = local.join("good");
        let bad = local.join("bad");
        fs::create_dir_all(good.join("memory")).unwrap();
        fs::create_dir_all(&bad).unwrap();
        fs::create_dir_all(&projects).unwrap();
        fs::write(good.join("memory/note.md"), b"must not publish").unwrap();
        symlink(good.join("memory"), bad.join("memory")).unwrap();
        let destinations =
            HashMap::from([(good, PathBuf::from("good")), (bad, PathBuf::from("bad"))]);
        let roots = crate::project_roots::ProjectRootIndex::new(&local, &[]).unwrap();
        assert!(prepare_memory_snapshots(&roots, &destinations).is_err());
        assert!(sync_auto_memory_directories(
            &repo,
            &projects,
            &roots,
            &destinations,
            true,
            None, &mut MemoryVersions::blank())
        .is_err());
        assert!(!projects.join("good").exists());
        assert!(!projects.join("bad").exists());
    }

    #[cfg(unix)]
    #[test]
    fn mapped_memory_snapshot_rejects_changed_link_without_destination_write() {
        use std::os::unix::fs::{symlink, MetadataExt};
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let local = base.join("local");
        let mount = base.join("volume");
        let trusted = mount.join("trusted");
        let target = trusted.join("project");
        let logical = local.join("project");
        let repo = base.join("repo");
        let projects = repo.join("projects");
        fs::create_dir_all(target.join("memory")).unwrap();
        fs::create_dir_all(&local).unwrap();
        fs::create_dir_all(&projects).unwrap();
        fs::write(target.join("memory/note.md"), b"must not publish").unwrap();
        symlink(&target, &logical).unwrap();
        let volume_uuid = "AF9C9871-18AE-40C9-8D18-624E415520C6".to_owned();
        let volume = crate::project_roots::VolumeIdentity {
            device_id: fs::metadata(&mount).unwrap().dev(), mount_point: mount, volume_uuid: volume_uuid.clone(),
        };
        let mappings = [crate::project_roots::ProjectRootMapping {
            project_dir: "project".into(), target: target.clone(), trusted_root: trusted, volume_uuid,
        }];
        crate::project_roots::with_test_volume(volume, || {
            let roots = crate::project_roots::ProjectRootIndex::new(&local, &mappings).unwrap();
            let destinations = HashMap::from([(logical.clone(), PathBuf::from("project"))]);
            let snapshots = prepare_memory_snapshots(&roots, &destinations).unwrap();
            fs::remove_file(&logical).unwrap();
            symlink(&projects, &logical).unwrap();
            assert!(sync_auto_memory_directories(&repo, &projects, &roots, &destinations, true, Some(&snapshots), &mut MemoryVersions::blank()).is_err());
            assert!(!projects.join("project").exists());
            assert_eq!(fs::read(target.join("memory/note.md")).unwrap(), b"must not publish");
        });
    }

    #[cfg(unix)]
    #[test]
    fn auto_memory_snapshot_rechecks_project_before_write() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().join("local");
        let project = local.join("project");
        let repo = temp.path().join("repo");
        let projects = repo.join("projects");
        fs::create_dir_all(project.join("memory")).unwrap();
        fs::create_dir_all(&projects).unwrap();
        fs::write(project.join("memory/note.md"), b"must not publish").unwrap();
        let destinations = HashMap::from([(project.clone(), PathBuf::from("project"))]);
        let roots = crate::project_roots::ProjectRootIndex::new(&local, &[]).unwrap();
        let snapshots = prepare_memory_snapshots(&roots, &destinations).unwrap();
        let moved = temp.path().join("moved");
        fs::rename(&project, &moved).unwrap();
        symlink(&moved, &project).unwrap();
        assert!(sync_auto_memory_directories(&repo, &projects, &roots, &destinations, true, Some(&snapshots), &mut MemoryVersions::blank()).is_err());
        assert!(!projects.join("project").exists());
    }

    #[test]
    fn auto_memory_sync_writes_normal_destination_under_guarded_projects_root() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let projects = repo.join("projects");
        let local_project = temp.path().join("local/project");
        let local_memory = local_project.join("memory");
        fs::create_dir_all(&local_memory).unwrap();
        fs::write(local_memory.join("note.md"), b"local memory").unwrap();
        fs::create_dir_all(&projects).unwrap();

        let mut mappings = HashMap::new();
        mappings.insert(local_project, PathBuf::from("project"));

        let (synced, deleted) = sync_auto_memory_directories(
            &repo,
            &projects,
            &crate::project_roots::ProjectRootIndex::new(&temp.path().join("local"), &[]).unwrap(),
            &mappings,
            false,
            None, &mut MemoryVersions::blank())
        .unwrap();
        assert_eq!((synced, deleted), (1, 0));
        assert_eq!(
            fs::read(projects.join("project/memory/note.md")).unwrap(),
            b"local memory"
        );
    }

    #[cfg(unix)]
    #[test]
    fn auto_memory_sync_rejects_root_project_memory_and_file_symlinks() {
        use std::os::unix::fs::symlink;

        fn run_case(repo: &Path, projects: &Path, local_project: &Path, outside_marker: &Path) {
            let mut mappings = HashMap::new();
            mappings.insert(local_project.to_path_buf(), PathBuf::from("project"));
            assert!(sync_auto_memory_directories(
                repo,
                projects,
                &crate::project_roots::ProjectRootIndex::new(local_project.parent().unwrap(), &[]).unwrap(),
                &mappings,
                false,
                None, &mut MemoryVersions::blank())
            .is_err());
            assert_eq!(fs::read(outside_marker).unwrap(), b"must survive");
        }

        // A symlink at the projects root must never redefine the sync boundary.
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let projects = repo.join("projects");
        let outside = temp.path().join("outside");
        let outside_marker = outside.join("marker");
        let local_project = temp.path().join("local/project");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(&outside_marker, b"must survive").unwrap();
        fs::create_dir_all(local_project.join("memory")).unwrap();
        fs::write(local_project.join("memory/note.md"), b"local").unwrap();
        symlink(&outside, &projects).unwrap();
        run_case(&repo, &projects, &local_project, &outside_marker);

        // Project, memory, and destination file symlinks are each rejected.
        for mode in ["project", "memory", "file"] {
            let temp = tempfile::tempdir().unwrap();
            let repo = temp.path().join("repo");
            let projects = repo.join("projects");
            let outside = temp.path().join("outside");
            let outside_marker = outside.join("marker");
            let local_project = temp.path().join("local/project");
            fs::create_dir_all(&projects).unwrap();
            fs::create_dir_all(&outside).unwrap();
            fs::write(&outside_marker, b"must survive").unwrap();
            fs::create_dir_all(local_project.join("memory")).unwrap();
            fs::write(local_project.join("memory/note.md"), b"local").unwrap();

            match mode {
                "project" => symlink(&outside, projects.join("project")).unwrap(),
                "memory" => {
                    fs::create_dir_all(projects.join("project")).unwrap();
                    symlink(&outside, projects.join("project/memory")).unwrap();
                }
                "file" => {
                    fs::create_dir_all(projects.join("project/memory")).unwrap();
                    symlink(&outside_marker, projects.join("project/memory/note.md")).unwrap();
                }
                _ => unreachable!(),
            }
            run_case(&repo, &projects, &local_project, &outside_marker);
        }
    }

    #[cfg(unix)]
    #[test]
    fn auto_memory_sync_rejects_local_project_and_memory_symlinks_without_copy_or_prune() {
        use std::os::unix::fs::symlink;

        for mode in ["project", "memory"] {
            let temp = tempfile::tempdir().unwrap();
            let repo = temp.path().join("repo");
            let projects = repo.join("projects");
            let local_root = temp.path().join("local");
            let local_project = local_root.join("project");
            let outside_project = temp.path().join("outside-project");
            let outside_memory = outside_project.join("memory");
            fs::create_dir_all(&projects).unwrap();
            fs::create_dir_all(&outside_memory).unwrap();
            fs::write(outside_memory.join("secret.md"), b"must not copy").unwrap();

            let remote_memory = projects.join("project/memory");
            fs::create_dir_all(&remote_memory).unwrap();
            let remote_marker = remote_memory.join("keep.md");
            fs::write(&remote_marker, b"must survive").unwrap();

            match mode {
                "project" => {
                    fs::create_dir_all(&local_root).unwrap();
                    symlink(&outside_project, &local_project).unwrap();
                }
                "memory" => {
                    fs::create_dir_all(&local_project).unwrap();
                    symlink(&outside_memory, local_project.join("memory")).unwrap();
                }
                _ => unreachable!(),
            }

            let mut mappings = HashMap::new();
            mappings.insert(local_project, PathBuf::from("project"));
            let result = crate::project_roots::ProjectRootIndex::new(&local_root, &[])
                .and_then(|roots| sync_auto_memory_directories(&repo, &projects, &roots, &mappings, false, None, &mut MemoryVersions::blank()));
            assert!(result.is_err());
            assert!(!remote_memory.join("secret.md").exists());
            assert_eq!(fs::read(&remote_marker).unwrap(), b"must survive");
        }
    }

    #[cfg(unix)]
    #[test]
    fn auto_memory_sync_rejects_local_projects_root_symlink() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let projects = repo.join("projects");
        let outside = temp.path().join("outside");
        let outside_memory = outside.join("project/memory");
        let local_root = temp.path().join("local-link");
        fs::create_dir_all(&projects).unwrap();
        fs::create_dir_all(&outside_memory).unwrap();
        fs::write(outside_memory.join("secret.md"), b"must not copy").unwrap();
        symlink(&outside, &local_root).unwrap();

        let remote_memory = projects.join("project/memory");
        fs::create_dir_all(&remote_memory).unwrap();
        let remote_marker = remote_memory.join("keep.md");
        fs::write(&remote_marker, b"must survive").unwrap();

        let mut mappings = HashMap::new();
        mappings.insert(local_root.join("project"), PathBuf::from("project"));
        let result = crate::project_roots::ProjectRootIndex::new(&local_root, &[])
            .and_then(|roots| sync_auto_memory_directories(&repo, &projects, &roots, &mappings, false, None, &mut MemoryVersions::blank()));
        assert!(result.is_err());
        assert!(!remote_memory.join("secret.md").exists());
        assert_eq!(fs::read(&remote_marker).unwrap(), b"must survive");
    }

    #[cfg(unix)]
    #[test]
    fn push_and_prune_reject_projects_root_symlink_without_external_write_or_delete() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let sync_repo = temp.path().join("repo");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&sync_repo).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let outside_file = outside.join("demo/session.jsonl");
        fs::create_dir_all(outside_file.parent().unwrap()).unwrap();
        fs::write(&outside_file, b"must survive\n").unwrap();
        let projects = sync_repo.join("projects");
        symlink(&outside, &projects).unwrap();

        assert!(validate_sync_projects_root(&sync_repo, &projects).is_err());
        assert!(prune_missing_repo_sessions(
            &sync_repo,
            &projects,
            &[PathBuf::from("demo/session.jsonl")],
        )
        .is_err());
        assert_eq!(fs::read_to_string(&outside_file).unwrap(), "must survive\n");
    }

    #[test]
    fn test_decide_missing_action_protect() {
        assert_eq!(decide_missing_action(false, None), MissingAction::Protect);
    }

    #[test]
    fn test_decide_missing_action_manual_prune_wins_over_window() {
        assert_eq!(
            decide_missing_action(true, None),
            MissingAction::PruneManual
        );
        assert_eq!(
            decide_missing_action(true, Some(600)),
            MissingAction::PruneManual
        );
    }

    #[test]
    fn test_decide_missing_action_window_prune_reports_minutes() {
        assert_eq!(
            decide_missing_action(false, Some(600)),
            MissingAction::PruneUnlock(10)
        );
        assert_eq!(
            decide_missing_action(false, Some(59)),
            MissingAction::PruneUnlock(0)
        );
    }

    #[test]
    fn suppressed_missing_sessions_follow_protection_policy() {
        use crate::session_maintenance::state::{
            identity_key, LifecycleState, MaintenanceEntry, MaintenanceState,
        };
        use crate::session_model::{SessionIdentity, SessionSource};
        use std::path::PathBuf;

        let identity = SessionIdentity {
            source: SessionSource::Claude,
            session_id: "session-suppressed".to_string(),
        };
        let mut state = MaintenanceState::default();
        state.entries.insert(
            identity_key(&identity),
            MaintenanceEntry {
                identity,
                original_relative_path: PathBuf::from("project/session-suppressed.jsonl"),
                project_name: "project".to_string(),
                fingerprint: "fingerprint".to_string(),
                lifecycle: LifecycleState::PurgedLocal,
                classifier_version: 1,
                score: 0,
                reason_codes: vec![],
                hidden_since: None,
                recycled_at: None,
                purged_at: None,
                keep: false,
                explicit_test: false,
            },
        );
        let missing = vec![
            PathBuf::from("project/session-suppressed.jsonl"),
            PathBuf::from("project/session-ordinary.jsonl"),
        ];

        let (suppressed, ordinary) = partition_missing_repo_sessions(&missing, Some(&state));
        assert_eq!(
            suppressed,
            vec![PathBuf::from("project/session-suppressed.jsonl")]
        );
        assert_eq!(
            ordinary,
            vec![PathBuf::from("project/session-ordinary.jsonl")]
        );
        assert!(missing_for_action(&missing, Some(&state), &MissingAction::Protect).is_empty());
        assert_eq!(
            missing_for_action(&missing, Some(&state), &MissingAction::PruneUnlock(5)),
            ordinary
        );
        assert_eq!(
            missing_for_action(&missing, Some(&state), &MissingAction::PruneManual),
            missing
        );

        let (suppressed_on_error, ordinary_on_error) =
            partition_missing_repo_sessions(&missing, None);
        assert!(suppressed_on_error.is_empty());
        assert_eq!(ordinary_on_error, missing);
    }
}
