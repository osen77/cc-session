use anyhow::{anyhow, Context, Result};
use colored::Colorize;

use crate::scm;
use crate::tr;
use crate::BINARY_NAME;

use super::state::SyncState;

/// Show current remote configuration
pub fn show_remote() -> Result<()> {
    let state = SyncState::load()?;
    let repo = scm::open(&state.sync_repo_path)?;

    println!(
        "{}",
        tr!("=== 远端设置 ===", "=== SCM Remote Configuration ===")
            .bold()
            .cyan()
    );
    println!();

    // Show sync repository directory
    println!(
        "{} {}",
        tr!("同步目录:", "Sync Directory:").bold(),
        state.sync_repo_path.display().to_string().cyan()
    );

    // Show backend type
    println!("{} Git", tr!("后端:", "Backend:").bold());

    // Show current branch
    if let Ok(branch) = repo.current_branch() {
        println!(
            "{} {}",
            tr!("当前分支:", "Current Branch:").bold(),
            branch.cyan()
        );
    }

    println!();

    // List all remotes
    let remotes = repo.list_remotes()?;

    if remotes.is_empty() {
        println!("{}", tr!("未设置远端", "No remotes configured").yellow());
        println!(
            "\n{} {} remote set origin <url>",
            tr!("提示:", "Hint:").cyan(),
            BINARY_NAME
        );
        return Ok(());
    }

    for name in &remotes {
        println!("{} {}", tr!("远端:", "Remote:").bold(), name.cyan());

        if let Ok(url) = repo.get_remote_url(name) {
            println!("{}", tr!("  地址: {url}", "  URL: {url}"));
        } else {
            println!(
                "{}",
                tr!("  地址: {}", "  URL: {}", tr!("无", "None").yellow())
            );
        }

        println!();
    }

    Ok(())
}

/// Set or update remote URL
pub fn set_remote(name: &str, url: &str) -> Result<()> {
    let state = SyncState::load()?;
    let repo = scm::open(&state.sync_repo_path)?;

    // Validate URL format
    if !url.starts_with("http://")
        && !url.starts_with("https://")
        && !url.starts_with("git@")
        && !url.starts_with("ssh://")
    {
        return Err(anyhow!(
            tr!(
                "地址格式不对: {url}\n\n地址要以下列之一开头:\n- https://（如 https://github.com/user/repo.git）\n- http://（如 http://gitlab.com/user/repo.git）\n- git@（如 git@github.com:user/repo.git）\n- ssh://（如 ssh://git@github.com/user/repo.git）",
                "Invalid URL format: {url}\n\
            \n\
            URL must start with:\n\
            - https:// (e.g., https://github.com/user/repo.git)\n\
            - http:// (e.g., http://gitlab.com/user/repo.git)\n\
            - git@ (e.g., git@github.com:user/repo.git)\n\
            - ssh:// (e.g., ssh://git@github.com/user/repo.git)"
            )));
    }

    // Check if remote exists
    let remote_exists = repo.has_remote(name);

    if remote_exists {
        // Update existing remote
        repo.set_remote_url(name, url).with_context(|| {
            tr!(
                "无法修改远端 '{name}' 的地址",
                "Failed to update remote '{name}' URL"
            )
        })?;

        println!(
            "{}",
            tr!(
                "{} 远端 '{}' 已改为: {}",
                "{} Updated remote '{}' to: {}",
                "✓".green().bold(),
                name.cyan(),
                url
            )
        );
    } else {
        // Create new remote
        repo.add_remote(name, url)
            .with_context(|| tr!("无法添加远端 '{name}'", "Failed to create remote '{name}'"))?;

        println!(
            "{}",
            tr!(
                "{} 已添加远端 '{}': {}",
                "{} Created remote '{}': {}",
                "✓".green().bold(),
                name.cyan(),
                url
            )
        );
    }

    // Update state if this is the origin remote
    if name == "origin" {
        let mut state = state;
        state.has_remote = true;
        state.save()?;
    }

    println!("\n{} {} push", tr!("下一步:", "Next:").cyan(), BINARY_NAME);

    Ok(())
}

/// Remove a remote
pub fn remove_remote(name: &str) -> Result<()> {
    let state = SyncState::load()?;
    let repo = scm::open(&state.sync_repo_path)?;

    // Check if remote exists
    if !repo.has_remote(name) {
        return Err(anyhow!(tr!(
            "没有名为 '{name}' 的远端",
            "Remote '{name}' not found"
        )));
    }

    // Remove the remote
    repo.remove_remote(name)
        .with_context(|| tr!("无法移除远端 '{name}'", "Failed to remove remote '{name}'"))?;

    println!(
        "{}",
        tr!(
            "{} 已移除远端 '{}'",
            "{} Removed remote '{}'",
            "✓".green().bold(),
            name.cyan()
        )
    );

    // Update state if this was the origin remote
    if name == "origin" {
        let mut state = state;
        state.has_remote = false;
        state.save()?;
    }

    Ok(())
}
