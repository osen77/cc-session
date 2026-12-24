//! Undo command handlers
//!
//! Handles the undo pull and undo push commands, including preview
//! and confirmation dialogs when running interactively.

use anyhow::{Context, Result};
use colored::Colorize;
use inquire::Confirm;

use crate::interactive_conflict;
use crate::sync;
use crate::tr;
use crate::undo;
use crate::BINARY_NAME;

/// Handle undo pull command
///
/// # Arguments
/// * `preview_only` - If true, only show preview without executing
/// * `verbosity` - Output verbosity level
pub fn handle_undo_pull(preview_only: bool, verbosity: crate::VerbosityLevel) -> Result<()> {
    // Convert main VerbosityLevel to undo VerbosityLevel
    let undo_verbosity = match verbosity {
        crate::VerbosityLevel::Quiet => undo::VerbosityLevel::Quiet,
        crate::VerbosityLevel::Normal => undo::VerbosityLevel::Normal,
        crate::VerbosityLevel::Verbose => undo::VerbosityLevel::Verbose,
    };

    if verbosity != crate::VerbosityLevel::Quiet {
        println!(
            "{}",
            tr!(
                "准备撤销上一次拉取...",
                "Preparing to undo last pull operation..."
            )
            .cyan()
        );
    }

    // Always show preview
    let preview = undo::preview_undo_pull(None)
        .with_context(|| tr!("无法预览撤销内容", "Failed to preview undo operation"))?;
    preview.display(undo_verbosity);

    // If preview-only mode, exit now
    if preview_only {
        if verbosity != crate::VerbosityLevel::Quiet {
            println!(
                "\n{}",
                tr!("仅预览，未做改动。", "Preview only - no changes made.").yellow()
            );
        }
        return Ok(());
    }

    // Check if we're in an interactive terminal
    let is_interactive = interactive_conflict::is_interactive();

    if is_interactive {
        // Ask for confirmation
        let confirm = Confirm::new(&tr!(
            "确认撤销？",
            "Do you want to proceed with this undo operation?"
        ))
        .with_default(false)
        .with_help_message(&tr!(
            "文件会恢复到拉取前的状态",
            "This will restore files to their pre-pull state"
        ))
        .prompt()
        .with_context(|| tr!("未能读取确认结果", "Failed to get confirmation"))?;

        if !confirm {
            println!(
                "\n{}",
                tr!("已取消撤销。", "Undo operation cancelled.").yellow()
            );
            return Ok(());
        }
    }

    if verbosity != crate::VerbosityLevel::Quiet {
        println!(
            "\n{}",
            tr!("正在撤销上一次拉取...", "Undoing last pull operation...").cyan()
        );
    }

    // Call undo_pull with None for both history_path and allowed_base_dir
    // This uses the default locations for production use
    let summary = undo::undo_pull(None, None)
        .with_context(|| tr!("撤销拉取失败", "Failed to undo pull operation"))?;

    if verbosity == crate::VerbosityLevel::Quiet {
        println!("{}", tr!("已撤销拉取", "Pull undone successfully"));
    } else {
        println!("\n{}", tr!("完成", "SUCCESS").green().bold());
        println!("{summary}");
    }

    Ok(())
}

/// Handle undo push command
///
/// # Arguments
/// * `preview_only` - If true, only show preview without executing
/// * `verbosity` - Output verbosity level
pub fn handle_undo_push(preview_only: bool, verbosity: crate::VerbosityLevel) -> Result<()> {
    // Convert main VerbosityLevel to undo VerbosityLevel
    let undo_verbosity = match verbosity {
        crate::VerbosityLevel::Quiet => undo::VerbosityLevel::Quiet,
        crate::VerbosityLevel::Normal => undo::VerbosityLevel::Normal,
        crate::VerbosityLevel::Verbose => undo::VerbosityLevel::Verbose,
    };

    if verbosity != crate::VerbosityLevel::Quiet {
        println!(
            "{}",
            tr!(
                "准备撤销上一次推送...",
                "Preparing to undo last push operation..."
            )
            .cyan()
        );
    }

    // Load sync state to get repository path
    let state = sync::SyncState::load().context(tr!(
        "尚未初始化同步，请先运行 '{} init'。",
        "Sync not initialized. Run '{} init' first.",
        BINARY_NAME
    ))?;

    // Always show preview
    let preview = undo::preview_undo_push(None)
        .with_context(|| tr!("无法预览撤销内容", "Failed to preview undo operation"))?;
    preview.display(undo_verbosity);

    // If preview-only mode, exit now
    if preview_only {
        if verbosity != crate::VerbosityLevel::Quiet {
            println!(
                "\n{}",
                tr!("仅预览，未做改动。", "Preview only - no changes made.").yellow()
            );
        }
        return Ok(());
    }

    // Check if we're in an interactive terminal
    let is_interactive = interactive_conflict::is_interactive();

    if is_interactive {
        // Ask for confirmation
        let confirm = Confirm::new(&tr!(
            "确认撤销？",
            "Do you want to proceed with this undo operation?"
        ))
        .with_default(false)
        .with_help_message(&tr!(
            "同步仓库会回到上一个提交",
            "This will reset the git repository to the previous commit"
        ))
        .prompt()
        .with_context(|| tr!("未能读取确认结果", "Failed to get confirmation"))?;

        if !confirm {
            println!(
                "\n{}",
                tr!("已取消撤销。", "Undo operation cancelled.").yellow()
            );
            return Ok(());
        }
    }

    if verbosity != crate::VerbosityLevel::Quiet {
        println!(
            "\n{}",
            tr!("正在撤销上一次推送...", "Undoing last push operation...").cyan()
        );
    }

    // Call undo_push with repository path and default history path
    let summary = undo::undo_push(&state.sync_repo_path, None)
        .with_context(|| tr!("撤销推送失败", "Failed to undo push operation"))?;

    if verbosity == crate::VerbosityLevel::Quiet {
        println!("{}", tr!("已撤销推送", "Push undone successfully"));
    } else {
        println!("\n{}", tr!("完成", "SUCCESS").green().bold());
        println!("{summary}");
    }

    Ok(())
}
