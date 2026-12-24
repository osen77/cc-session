//! History command handlers
//!
//! Handles viewing and managing sync operation history including
//! listing operations, viewing details, and clearing history.

use anyhow::{Context, Result};
use colored::Colorize;
use inquire::Select;

use crate::history;
use crate::interactive_conflict;
use crate::tr;

fn operation_label(operation: history::SyncOperation) -> String {
    match operation {
        history::SyncOperation::Added => tr!("新增", "added"),
        history::SyncOperation::Modified => tr!("修改", "modified"),
        history::SyncOperation::Conflict => tr!("冲突", "conflict"),
        history::SyncOperation::Unchanged => tr!("未变", "unchanged"),
    }
}

/// Handle history list command
pub fn handle_history_list(limit: usize) -> Result<()> {
    let history = history::OperationHistory::load()
        .with_context(|| tr!("无法读取操作记录", "Failed to load operation history"))?;

    if history.is_empty() {
        println!(
            "{}",
            tr!("没有操作记录。", "No operations in history.").yellow()
        );
        return Ok(());
    }

    println!("{}", tr!("操作记录", "Operation History").cyan().bold());
    println!("{}", "=".repeat(80).cyan());

    let operations = history.list_operations();
    let display_count = operations.len().min(limit);

    for (idx, op) in operations.iter().take(display_count).enumerate() {
        let num = format!("{}.", idx + 1);
        let op_type = match op.operation_type {
            history::OperationType::Pull => tr!("拉取", "PULL").green(),
            history::OperationType::Push => tr!("推送", "PUSH").blue(),
        };

        println!("\n{} {}", num.bold(), op_type.bold());
        println!(
            "   {} {}",
            tr!("时间:", "Time:").dimmed(),
            op.timestamp.format("%Y-%m-%d %H:%M:%S UTC")
        );

        if let Some(branch) = &op.branch {
            println!("   {} {}", tr!("分支:", "Branch:").dimmed(), branch);
        }

        println!(
            "   {} {}",
            tr!("会话:", "Conversations:").dimmed(),
            op.affected_conversations.len()
        );

        // Show operation statistics
        let stats = op.operation_stats();
        if !stats.is_empty() {
            let mut stat_parts = Vec::new();
            for (sync_op, count) in &stats {
                let stat_str = format!("{} {}", count, operation_label(*sync_op));
                stat_parts.push(stat_str);
            }
            println!(
                "   {} {}",
                tr!("变更:", "Changes:").dimmed(),
                stat_parts.join(", ")
            );
        }

        if op.snapshot_path.is_some() {
            println!(
                "   {} {}",
                tr!("快照:", "Snapshot:").dimmed(),
                tr!("可用", "Available").green()
            );
        }
    }

    if operations.len() > display_count {
        println!(
            "{}",
            tr!(
                "\n{} 显示 {} 条，共 {} 条",
                "\n{} Showing {} of {} operations",
                tr!("提示:", "Note:").yellow(),
                display_count,
                operations.len()
            )
        );
    }

    Ok(())
}

/// Handle history last command
pub fn handle_history_last(operation_type: Option<&str>) -> Result<()> {
    let history = history::OperationHistory::load()
        .with_context(|| tr!("无法读取操作记录", "Failed to load operation history"))?;

    let operation = if let Some(op_type) = operation_type {
        // Filter by operation type
        let filter_type = match op_type.to_lowercase().as_str() {
            "pull" => history::OperationType::Pull,
            "push" => history::OperationType::Push,
            _ => {
                return Err(anyhow::anyhow!(tr!(
                    "无效的操作类型 '{op_type}'，只能是 'pull' 或 'push'。",
                    "Invalid operation type '{op_type}'. Must be 'pull' or 'push'."
                )));
            }
        };

        history
            .get_last_operation_by_type(filter_type)
            .ok_or_else(|| {
                anyhow::anyhow!(tr!(
                    "没有 {} 操作记录。",
                    "No {} operation found in history.",
                    filter_type.as_str()
                ))
            })?
    } else {
        // Get the last operation of any type
        history
            .get_last_operation()
            .ok_or_else(|| anyhow::anyhow!(tr!("没有操作记录。", "No operations in history.")))?
    };

    println!(
        "{}",
        tr!("最近一次操作", "Last Operation Details").cyan().bold()
    );
    println!("{}", "=".repeat(80).cyan());

    let op_type = match operation.operation_type {
        history::OperationType::Pull => tr!("拉取", "PULL").green(),
        history::OperationType::Push => tr!("推送", "PUSH").blue(),
    };

    println!("\n{} {}", tr!("类型:", "Type:").bold(), op_type.bold());
    println!(
        "{} {}",
        tr!("时间:", "Time:").bold(),
        operation.timestamp.format("%Y-%m-%d %H:%M:%S UTC")
    );

    if let Some(branch) = &operation.branch {
        println!("{} {}", tr!("分支:", "Branch:").bold(), branch);
    }

    println!(
        "{} {}",
        tr!("会话总数:", "Total Conversations:").bold(),
        operation.affected_conversations.len()
    );

    // Show operation statistics
    let stats = operation.operation_stats();
    if !stats.is_empty() {
        println!("\n{}", tr!("变更:", "Changes:").bold());
        for (sync_op, count) in &stats {
            let label = match sync_op {
                history::SyncOperation::Added => tr!("新增", "Added").green(),
                history::SyncOperation::Modified => tr!("修改", "Modified").yellow(),
                history::SyncOperation::Conflict => tr!("冲突", "Conflicts").red(),
                history::SyncOperation::Unchanged => tr!("未变", "Unchanged").dimmed(),
            };
            println!("  {label} {count}");
        }
    }

    if let Some(snapshot_path) = &operation.snapshot_path {
        println!(
            "\n{} {}",
            tr!("快照:", "Snapshot:").bold(),
            snapshot_path.display().to_string().dimmed()
        );
    }

    // Show some conversation details
    if !operation.affected_conversations.is_empty() {
        println!("\n{}", tr!("涉及的会话:", "Affected Conversations:").bold());
        let display_count = operation.affected_conversations.len().min(10);

        for (idx, conv) in operation
            .affected_conversations
            .iter()
            .take(display_count)
            .enumerate()
        {
            let status = match conv.operation {
                history::SyncOperation::Added => tr!("新增", "added").green(),
                history::SyncOperation::Modified => tr!("修改", "modified").yellow(),
                history::SyncOperation::Conflict => tr!("冲突", "conflict").red(),
                history::SyncOperation::Unchanged => tr!("未变", "unchanged").dimmed(),
            };

            println!(
                "{}",
                tr!(
                    "  {}. {}（{} 条消息）- {}",
                    "  {}. {} ({} messages) - {}",
                    idx + 1,
                    conv.project_path.dimmed(),
                    conv.message_count,
                    status
                )
            );
        }

        if operation.affected_conversations.len() > display_count {
            println!(
                "{}",
                tr!(
                    "  {} 还有 {} 个",
                    "  {} and {} more...",
                    "...".dimmed(),
                    operation.affected_conversations.len() - display_count
                )
            );
        }
    }

    Ok(())
}

/// Handle history clear command
pub fn handle_history_clear() -> Result<()> {
    // Load the history
    let mut history = history::OperationHistory::load()
        .with_context(|| tr!("无法读取操作记录", "Failed to load operation history"))?;

    if history.is_empty() {
        println!(
            "{}",
            tr!("没有可清空的记录。", "No history to clear.").yellow()
        );
        return Ok(());
    }

    let count = history.len();

    // Clear the history
    history
        .clear()
        .with_context(|| tr!("清空操作记录失败", "Failed to clear history"))?;

    println!(
        "{}",
        tr!(
            "{} 已清空 {} 条操作记录。",
            "{} Cleared {} operation(s) from history.",
            tr!("完成:", "SUCCESS:").green().bold(),
            count
        )
    );

    Ok(())
}

/// Handle history review command (interactive selection)
pub fn handle_history_review(limit: usize) -> Result<()> {
    // Check if we're in an interactive terminal
    if !interactive_conflict::is_interactive() {
        println!(
            "{}",
            tr!(
                "逐条查看需要在交互终端中运行。",
                "Review mode requires an interactive terminal."
            )
            .yellow()
        );
        println!(
            "{}",
            tr!(
                "非交互环境请用 'history list'。",
                "Use 'history list' for non-interactive viewing."
            )
            .dimmed()
        );
        return Ok(());
    }

    let history = history::OperationHistory::load()
        .with_context(|| tr!("无法读取操作记录", "Failed to load operation history"))?;

    if history.is_empty() {
        println!(
            "{}",
            tr!("没有操作记录。", "No operations in history.").yellow()
        );
        return Ok(());
    }

    println!(
        "{}",
        tr!("查看操作记录", "Interactive Operation Review")
            .cyan()
            .bold()
    );
    println!("{}", "=".repeat(80).cyan());
    println!();

    let operations = history.list_operations();
    let display_count = operations.len().min(limit);

    // Create selection options
    let options: Vec<String> = operations
        .iter()
        .take(display_count)
        .enumerate()
        .map(|(idx, op)| {
            let op_type = match op.operation_type {
                history::OperationType::Pull => tr!("拉取", "PULL"),
                history::OperationType::Push => tr!("推送", "PUSH"),
            };

            let timestamp = op.timestamp.format("%Y-%m-%d %H:%M").to_string();
            let branch = op.branch.clone().unwrap_or_else(|| tr!("未知", "unknown"));
            let conv_count = op.affected_conversations.len();

            tr!(
                "{:2}. [{}] {} | {} | {} 个会话",
                "{:2}. [{}] {} | {} | {} conversations",
                idx + 1,
                op_type,
                timestamp,
                branch,
                conv_count
            )
        })
        .collect();

    // Add an option to exit
    let mut options_with_exit = options.clone();
    options_with_exit.push(tr!("← 退出", "← Exit review"));

    loop {
        let selection = Select::new(
            &tr!(
                "选择要查看的操作:",
                "Select an operation to review (or Exit):"
            ),
            options_with_exit.clone(),
        )
        .with_help_message(&tr!(
            "方向键移动，回车选择",
            "Use arrow keys to navigate, Enter to select"
        ))
        .raw_prompt();

        match selection {
            Ok(selected) => {
                if selected.index == options.len() {
                    println!("\n{}", tr!("已退出。", "Exiting review.").dimmed());
                    break;
                }

                let operation = &operations[selected.index];

                // Display detailed information
                println!("\n{}", "=".repeat(80).yellow());
                println!("{}", tr!("操作详情", "Operation Details").bold().yellow());
                println!("{}", "=".repeat(80).yellow());

                let op_type = match operation.operation_type {
                    history::OperationType::Pull => tr!("拉取", "PULL").green(),
                    history::OperationType::Push => tr!("推送", "PUSH").blue(),
                };

                println!("\n{} {}", tr!("类型:", "Type:").bold(), op_type.bold());
                println!(
                    "{} {}",
                    tr!("时间:", "Time:").bold(),
                    operation.timestamp.format("%Y-%m-%d %H:%M:%S UTC")
                );

                if let Some(branch) = &operation.branch {
                    println!("{} {}", tr!("分支:", "Branch:").bold(), branch);
                }

                println!(
                    "{} {}",
                    tr!("会话总数:", "Total Conversations:").bold(),
                    operation.affected_conversations.len()
                );

                // Show operation statistics
                let stats = operation.operation_stats();
                if !stats.is_empty() {
                    println!("\n{}", tr!("变更:", "Changes:").bold());
                    for (sync_op, count) in &stats {
                        let label = match sync_op {
                            history::SyncOperation::Added => tr!("新增", "Added").green(),
                            history::SyncOperation::Modified => tr!("修改", "Modified").yellow(),
                            history::SyncOperation::Conflict => tr!("冲突", "Conflicts").red(),
                            history::SyncOperation::Unchanged => tr!("未变", "Unchanged").dimmed(),
                        };
                        println!("  {} {}", label, count);
                    }
                }

                if let Some(snapshot_path) = &operation.snapshot_path {
                    println!(
                        "\n{} {}",
                        tr!("快照:", "Snapshot:").bold(),
                        if snapshot_path.exists() {
                            tr!("可用", "Available").green()
                        } else {
                            tr!("已丢失", "Missing").red()
                        }
                    );
                    println!("  {}", snapshot_path.display().to_string().dimmed());
                }

                // Show affected conversations
                if !operation.affected_conversations.is_empty() {
                    println!("\n{}", tr!("涉及的会话:", "Affected Conversations:").bold());
                    let conv_display_count = operation.affected_conversations.len().min(20);

                    for (idx, conv) in operation
                        .affected_conversations
                        .iter()
                        .take(conv_display_count)
                        .enumerate()
                    {
                        let status = match conv.operation {
                            history::SyncOperation::Added => tr!("新增", "added").green(),
                            history::SyncOperation::Modified => tr!("修改", "modified").yellow(),
                            history::SyncOperation::Conflict => tr!("冲突", "conflict").red(),
                            history::SyncOperation::Unchanged => tr!("未变", "unchanged").dimmed(),
                        };

                        println!(
                            "{}",
                            tr!(
                                "  {}. {}（{} 条消息）- {}",
                                "  {}. {} ({} messages) - {}",
                                idx + 1,
                                conv.project_path.dimmed(),
                                conv.message_count,
                                status
                            )
                        );
                    }

                    if operation.affected_conversations.len() > conv_display_count {
                        println!(
                            "{}",
                            tr!(
                                "  {} 还有 {} 个",
                                "  {} and {} more...",
                                "...".dimmed(),
                                operation.affected_conversations.len() - conv_display_count
                            )
                        );
                    }
                }

                println!("{}", "=".repeat(80).yellow());
                println!();
            }
            Err(_) => {
                // User cancelled (Ctrl+C)
                println!("\n{}", tr!("已取消查看。", "Review cancelled.").yellow());
                break;
            }
        }
    }

    Ok(())
}
