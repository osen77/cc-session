use anyhow::{anyhow, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

use super::snapshot::Snapshot;
use crate::history::{OperationHistory, OperationType};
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
