use anyhow::{anyhow, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

use super::snapshot::Snapshot;
use crate::history::{OperationHistory, OperationType};
use crate::scm;
use crate::tr;

/// Undo the last pull operation
///
/// This function:
/// 1. Loads the operation history
/// 2. Finds the most recent pull operation
/// 3. Loads the snapshot that was taken before that pull
/// 4. Restores all files to their pre-pull state
/// 5. Updates the operation history to mark the pull as undone
///
/// # Arguments
/// * `history_path` - Optional custom path for operation history (for testing)
/// * `allowed_base_dir` - Optional base directory for path validation (for testing)
///
/// # Returns
/// A summary message describing what was undone
pub fn undo_pull(history_path: Option<PathBuf>, allowed_base_dir: Option<&Path>) -> Result<String> {
    // Load operation history
    let history = OperationHistory::from_path(history_path.clone())?;

    // Find the last pull operation
    let last_pull = history
        .get_last_operation_by_type(OperationType::Pull)
        .ok_or_else(|| {
            anyhow!(tr!(
                "没有可撤销的拉取记录",
                "No pull operation found in history to undo"
            ))
        })?;

    // Get the snapshot path
    let snapshot_path = last_pull.snapshot_path.as_ref().ok_or_else(|| {
        anyhow!(tr!(
            "上一次拉取没有快照，无法撤销。",
            "No snapshot found for last pull operation. \
                Cannot undo without a snapshot."
        ))
    })?;

    // Verify snapshot exists
    if !snapshot_path.exists() {
        return Err(anyhow!(tr!(
            "找不到快照文件: {}，可能已被删除。",
            "Snapshot file not found: {}. \
            The snapshot may have been deleted.",
            snapshot_path.display()
        )));
    }

    // Load the snapshot
    let snapshot = Snapshot::load_from_disk(snapshot_path)?;

    // Verify this is indeed a pull snapshot
    if snapshot.operation_type != OperationType::Pull {
        return Err(anyhow!(
            "Snapshot type mismatch: expected pull, found {}",
            snapshot.operation_type.as_str()
        ));
    }

    // Get the list of files that will be restored
    let restored_files: Vec<String> = snapshot.files.keys().cloned().collect();
    let file_count = restored_files.len();

    // Failed validation or restoration must retain both history and snapshot.
    snapshot
        .restore_with_base(allowed_base_dir)
        .with_context(|| tr!("恢复快照失败", "Failed to restore snapshot"))?;
    let mut history = OperationHistory::from_path(history_path.clone())?;
    history
        .remove_last_operation_by_type(OperationType::Pull, history_path.clone())
        .with_context(|| {
            tr!(
                "无法从操作记录中移除这次拉取",
                "Failed to remove pull operation from history"
            )
        })?;

    // Step 3: Clean up the snapshot file (only after successful restoration)
    if let Err(e) = fs::remove_file(snapshot_path) {
        eprintln!(
            "{}",
            tr!(
                "警告: 无法删除快照文件 {}: {}",
                "Warning: Failed to remove snapshot file {}: {}",
                snapshot_path.display(),
                e
            )
        );
    }

    Ok(tr!(
        "已撤销上一次拉取。\n{} 个文件恢复到拉取前的状态。\n快照时间: {}",
        "Successfully undone last pull operation.\n\
        Restored {} files to their pre-pull state.\n\
        Snapshot taken at: {}",
        file_count,
        snapshot.timestamp.format("%Y-%m-%d %H:%M:%S UTC")
    ))
}

/// Undo the last push operation
///
/// This function:
/// 1. Loads the operation history
/// 2. Finds the most recent push operation
/// 3. Gets the commit hash from the operation record (no snapshot needed!)
/// 4. Uses SCM abstraction to reset the repository to the previous commit
/// 5. Updates the operation history to mark the push as undone
/// 6. Warns the user if they need to force push to the remote
///
/// Note: Push operations no longer create file snapshots. Git/Mercurial already
/// tracks history, so we just store the commit hash and use `reset` to undo.
///
/// # Arguments
/// * `repo_path` - Path to the SCM repository
/// * `history_path` - Optional custom path for operation history (for testing)
///
/// # Returns
/// A summary message describing what was undone and any required follow-up actions
pub fn undo_push(repo_path: &Path, history_path: Option<PathBuf>) -> Result<String> {
    // Load operation history
    let history = OperationHistory::from_path(history_path.clone())?;

    // Find the last push operation
    let last_push = history
        .get_last_operation_by_type(OperationType::Push)
        .ok_or_else(|| {
            anyhow!(tr!(
                "没有可撤销的推送记录",
                "No push operation found in history to undo"
            ))
        })?;

    // Get the commit hash to reset to
    // New operations store this in commit_hash field directly
    // Legacy operations may have it in a snapshot file
    let target_commit = if let Some(ref hash) = last_push.commit_hash {
        hash.clone()
    } else if let Some(ref snapshot_path) = last_push.snapshot_path {
        // Legacy: load from snapshot file
        if !snapshot_path.exists() {
            return Err(anyhow!(tr!(
                "操作记录中没有提交号，也找不到快照文件: {}",
                "No commit hash in operation record and snapshot file not found: {}",
                snapshot_path.display()
            )));
        }
        let snapshot = Snapshot::load_from_disk(snapshot_path)?;
        snapshot
            .git_commit_hash
            .ok_or_else(|| anyhow!(tr!("快照中没有提交号", "No commit hash found in snapshot")))?
    } else {
        return Err(anyhow!(tr!(
            "上一次推送没有记录提交号，无法撤销。",
            "No commit hash found for last push operation. Cannot undo."
        )));
    };

    // Open the SCM repository
    let repo = scm::open(repo_path).with_context(|| {
        tr!(
            "无法打开仓库 {}",
            "Failed to open repository at {}",
            repo_path.display()
        )
    })?;

    // Check if we need to warn about remote (before reset)
    let branch_name = last_push
        .branch
        .clone()
        .unwrap_or_else(|| tr!("未知", "unknown"));
    let needs_force_push = repo.has_remote("origin");

    // Keep the operation and legacy snapshot intact unless reset succeeds.
    repo.reset_soft(&target_commit).with_context(|| {
        tr!(
            "仓库未能回到上一个提交",
            "Failed to reset repository to previous commit"
        )
    })?;

    // Remove the selected record from current history, not a later push.
    OperationHistory::remove_operation(last_push, history_path).with_context(|| {
        tr!(
            "无法从操作记录中移除这次推送",
            "Failed to remove push operation from history"
        )
    })?;

    // Clean up legacy snapshot only after reset and history persistence succeed.
    if let Some(ref snapshot_path) = last_push.snapshot_path {
        if snapshot_path.exists() {
            if let Err(e) = fs::remove_file(snapshot_path) {
                eprintln!(
                    "{}",
                    tr!(
                        "警告: 无法删除快照文件 {}: {}",
                        "Warning: Failed to remove snapshot file {}: {}",
                        snapshot_path.display(),
                        e
                    )
                );
            }
        }
    }

    let short_commit = if target_commit.len() >= 8 {
        &target_commit[..8]
    } else {
        &target_commit
    };

    let mut summary = tr!(
        "已撤销上一次推送。\n仓库回到提交: {}\n分支: {}\n推送时间: {}",
        "Successfully undone last push operation.\n\
        Reset repository to commit: {}\n\
        Branch: {}\n\
        Operation was at: {}",
        short_commit,
        branch_name,
        last_push.timestamp.format("%Y-%m-%d %H:%M:%S UTC")
    );

    if needs_force_push {
        summary.push_str(&tr!(
            "\n\n注意: 远端仍是推送后的内容。\n要让远端一起回退，需要强制推送:\n（Git: git push --force origin {branch_name}）", "\n\n\
            WARNING: The remote repository was updated by the push.\n\
            You will need to force push to update the remote:\n\
            (For Git: git push --force origin {branch_name})"
        ));
    }

    Ok(summary)
}
