use anyhow::Result;
use colored::Colorize;
use std::collections::HashMap;
use std::path::Path;

use crate::scm;
use crate::tr;
use crate::BINARY_NAME;

use super::state::{MultiRepoState, RepoConfig};

/// Initialize sync repository from onboarding config
pub fn init_from_onboarding(
    repo_path: &Path,
    remote_url: Option<&str>,
    is_cloned: bool,
) -> Result<()> {
    crate::config::ConfigManager::ensure_config_dir()?;

    // If this is a cloned repo and it already exists, just open it
    // Otherwise, initialize a new one
    let scm = if repo_path.exists() && scm::is_repo(repo_path) {
        scm::open(repo_path)?
    } else {
        scm::init(repo_path)?
    };

    // Add remote if specified
    let has_remote = if let Some(url) = remote_url {
        if !scm.has_remote("origin") {
            scm.add_remote("origin", url)?;
        }
        true
    } else {
        false
    };

    // Create repo config
    let repo_name = "default".to_string();
    let repo_config = RepoConfig {
        name: repo_name.clone(),
        sync_repo_path: repo_path.to_path_buf(),
        has_remote,
        is_cloned_repo: is_cloned,
        remote_url: remote_url.map(String::from),
        description: None,
    };

    // Save multi-repo state (v2 format)
    let mut repos = HashMap::new();
    repos.insert(repo_name.clone(), repo_config);
    let state = MultiRepoState {
        version: 2,
        active_repo: repo_name,
        repos,
    };
    state.save()?;

    Ok(())
}

/// Initialize a new sync repository
pub fn init_sync_repo(repo_path: &Path, remote_url: Option<&str>) -> Result<()> {
    // Ensure config directory exists
    crate::config::ConfigManager::ensure_config_dir()?;

    println!(
        "{}",
        tr!(
            "正在初始化同步仓库...",
            "Initializing Claude Code sync repository..."
        )
        .cyan()
        .bold()
    );

    // Create/open the repository
    let scm = if repo_path.exists() && scm::is_repo(repo_path) {
        println!(
            "{}",
            tr!(
                "  {}已有仓库 {}",
                "  {} existing repository at {}",
                tr!("使用", "Using").green(),
                repo_path.display()
            )
        );
        scm::open(repo_path)?
    } else {
        println!(
            "{}",
            tr!(
                "  {}仓库 {}",
                "  {} new repository at {}",
                tr!("新建", "Creating").green(),
                repo_path.display()
            )
        );
        scm::init(repo_path)?
    };

    // Add remote if specified
    let has_remote = if let Some(url) = remote_url {
        if !scm.has_remote("origin") {
            scm.add_remote("origin", url)?;
            println!(
                "{}",
                tr!(
                    "  {}远端 'origin' -> {}",
                    "  {} remote 'origin' -> {}",
                    tr!("已添加", "Added").green(),
                    url
                )
            );
        } else {
            println!(
                "{}",
                tr!(
                    "  {} 远端 'origin' 已存在",
                    "  {} Remote 'origin' already exists",
                    tr!("提示:", "Note:").yellow()
                )
            );
        }
        true
    } else {
        false
    };

    // Create repo config
    let repo_name = "default".to_string();
    let repo_config = RepoConfig {
        name: repo_name.clone(),
        sync_repo_path: repo_path.to_path_buf(),
        has_remote,
        is_cloned_repo: false,
        remote_url: remote_url.map(String::from),
        description: None,
    };

    // Save multi-repo state (v2 format)
    let mut repos = HashMap::new();
    repos.insert(repo_name.clone(), repo_config);
    let state = MultiRepoState {
        version: 2,
        active_repo: repo_name,
        repos,
    };
    state.save()?;

    // Create the default filter configuration only if absent, while preserving
    // any concurrent root authorization update under the same lock.
    crate::filter::FilterConfig::update_locked(|_| Ok(()))?;

    println!(
        "{}",
        tr!(
            "同步仓库初始化完成",
            "Sync repository initialized successfully!"
        )
        .green()
        .bold()
    );
    println!(
        "\n{} {} push",
        tr!("下一步:", "Next steps:").cyan().bold(),
        BINARY_NAME
    );

    Ok(())
}
