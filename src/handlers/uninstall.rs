//! Uninstall handler
//!
//! Removes all ccs artifacts: hooks, wrapper, config directory, sync repo, and binary.

use anyhow::{Context, Result};
use colored::Colorize;
use inquire::Confirm;

use crate::config::ConfigManager;
use crate::sync::MultiRepoState;
use crate::tr;

/// Run the uninstall flow
pub fn handle_uninstall(force: bool) -> Result<()> {
    println!();
    println!(
        "{}",
        tr!(
            "🗑️  卸载 Claude Code Sync",
            "🗑️  Uninstall Claude Code Sync"
        )
        .red()
        .bold()
    );
    println!("{}", "━━━━━━━━━━━━━━━━━━━━━━━━━".red());
    println!();

    // Gather info about what exists
    let config_dir = ConfigManager::config_dir().ok();
    let sync_repo_path = MultiRepoState::load()
        .ok()
        .and_then(|s| s.active().map(|r| r.sync_repo_path.clone()));
    let current_exe = std::env::current_exe().ok();

    // Show what will be removed
    println!("{}", tr!("将要执行以下操作:", "This will:").cyan());
    println!(
        "{}",
        tr!(
            "   1. 移除 Claude Code hooks",
            "   1. Remove Claude Code hooks"
        )
    );
    println!(
        "{}",
        tr!(
            "   2. 删除包装脚本 (claude-sync)",
            "   2. Delete the wrapper script (claude-sync)"
        )
    );
    if let Some(ref dir) = config_dir {
        println!(
            "{}",
            tr!(
                "   3. 删除配置目录 ({})",
                "   3. Delete the config directory ({})",
                dir.display()
            )
        );
    }
    if let Some(ref repo) = sync_repo_path {
        println!(
            "{}",
            tr!(
                "   4. 删除同步仓库 ({}) [需单独确认]",
                "   4. Delete the sync repo ({}) [asks separately]",
                repo.display()
            )
        );
    }
    if let Some(ref exe) = current_exe {
        println!(
            "{}",
            tr!(
                "   5. 删除 ccs 程序 ({}) [需单独确认]",
                "   5. Delete the ccs binary ({}) [asks separately]",
                exe.display()
            )
        );
    }
    println!();

    if !force {
        let confirm = Confirm::new(&tr!("确认卸载?", "Uninstall?"))
            .with_default(false)
            .prompt()
            .unwrap_or(false);

        if !confirm {
            println!("{}", tr!("已取消卸载。", "Uninstall cancelled.").yellow());
            return Ok(());
        }
        println!();
    }

    // Step 1: Uninstall hooks
    println!("{}", tr!("1. 移除 hooks...", "1. Removing hooks...").cyan());
    match crate::handlers::hooks::handle_hooks_uninstall() {
        Ok(()) => {}
        Err(e) => println!("   {} {}", tr!("跳过:", "Skipped:").yellow(), e),
    }

    // Step 2: Remove wrapper
    println!(
        "{}",
        tr!("2. 删除包装脚本...", "2. Deleting the wrapper script...").cyan()
    );
    match crate::handlers::wrapper::handle_wrapper_uninstall() {
        Ok(()) => {}
        Err(e) => println!("   {} {}", tr!("跳过:", "Skipped:").yellow(), e),
    }

    // Step 3: Remove config directory
    if let Some(ref dir) = config_dir {
        println!(
            "{}",
            tr!("3. 删除配置目录...", "3. Deleting the config directory...").cyan()
        );
        if dir.exists() {
            std::fs::remove_dir_all(dir).with_context(|| {
                tr!(
                    "删除配置目录失败: {}",
                    "Failed to delete the config directory: {}",
                    dir.display()
                )
            })?;
            println!("   {} {}", "✓".green(), dir.display());
        } else {
            println!(
                "{}",
                tr!(
                    "   {} 配置目录不存在，跳过",
                    "   {} Config directory does not exist, skipped",
                    "!".yellow()
                )
            );
        }
    }

    // Step 4: Remove sync repo (requires separate confirmation)
    if let Some(ref repo) = sync_repo_path {
        if repo.exists() {
            println!();
            println!(
                "{}",
                tr!(
                    "⚠️  同步仓库里可能有未推送的会话",
                    "⚠️  The sync repo may contain sessions that were never pushed"
                )
                .yellow()
                .bold()
            );
            println!("{}", tr!("   路径: {}", "   Path: {}", repo.display()));

            let delete_repo = if force {
                true
            } else {
                Confirm::new(&tr!("是否删除同步仓库?", "Delete the sync repo?"))
                    .with_default(false)
                    .prompt()
                    .unwrap_or(false)
            };

            if delete_repo {
                std::fs::remove_dir_all(repo).with_context(|| {
                    tr!(
                        "删除同步仓库失败: {}",
                        "Failed to delete the sync repo: {}",
                        repo.display()
                    )
                })?;
                println!(
                    "{}",
                    tr!(
                        "   {} 同步仓库已删除",
                        "   {} Sync repo deleted",
                        "✓".green()
                    )
                );
            } else {
                println!(
                    "{}",
                    tr!("   {} 保留同步仓库", "   {} Sync repo kept", "!".yellow())
                );
            }
        }
    }

    // Step 5: Remove binary (requires separate confirmation)
    if let Some(ref exe) = current_exe {
        println!();
        let delete_binary = if force {
            true
        } else {
            Confirm::new(&tr!(
                "是否删除 ccs 程序 ({})?",
                "Delete the ccs binary ({})?",
                exe.display()
            ))
            .with_default(false)
            .prompt()
            .unwrap_or(false)
        };

        if delete_binary {
            // Also remove wrapper in same directory (in case step 2 missed it)
            let exe_dir = exe.parent();
            if let Some(dir) = exe_dir {
                for name in &["claude-sync", "claude-sync.bat", "claude-sync.ps1"] {
                    let wrapper = dir.join(name);
                    if wrapper.exists() {
                        std::fs::remove_file(&wrapper).ok();
                    }
                }
            }

            std::fs::remove_file(exe).with_context(|| {
                tr!(
                    "删除 ccs 程序失败: {}",
                    "Failed to delete the binary: {}",
                    exe.display()
                )
            })?;
            println!(
                "{}",
                tr!(
                    "   {} ccs 程序已删除",
                    "   {} ccs binary deleted",
                    "✓".green()
                )
            );
        } else {
            println!(
                "{}",
                tr!("   {} 保留 ccs 程序", "   {} ccs binary kept", "!".yellow())
            );
        }
    }

    println!();
    println!("{}", tr!("✓ 卸载完成", "✓ Uninstalled").green().bold());
    println!();

    Ok(())
}
