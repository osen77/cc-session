//! Configuration command handlers
//!
//! Handles interactive configuration management including wizard mode
//! and menu-based configuration editing.

use anyhow::{Context, Result};
use colored::Colorize;
use inquire::{Confirm, MultiSelect, Select, Text};

use crate::config::ConfigManager;
use crate::filter::{language_name, true_false, FilterConfig};
use crate::i18n::Language;
use crate::scm;
use crate::sync::{MultiRepoState, RepoConfig};
use crate::tr;
use crate::BINARY_NAME;
use std::collections::HashMap;

/// Settings offered by the interactive menu
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Setting {
    Language,
    ExcludeOlderThan,
    IncludePatterns,
    ExcludePatterns,
    ExcludeAttachments,
    MaxFileSize,
}

impl std::fmt::Display for Setting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&match self {
            Self::Language => tr!("界面语言", "Interface language"),
            Self::ExcludeOlderThan => tr!("不同步超过多少天的项目", "Exclude older than (days)"),
            Self::IncludePatterns => tr!("只同步匹配的项目", "Include patterns"),
            Self::ExcludePatterns => tr!("不同步匹配的项目", "Exclude patterns"),
            Self::ExcludeAttachments => tr!("不同步附件", "Exclude attachments"),
            Self::MaxFileSize => tr!("单文件大小上限", "Max file size"),
        })
    }
}

/// Handle interactive configuration menu
///
/// Shows all configuration options and allows user to select which ones to modify
pub fn handle_config_interactive() -> Result<()> {
    println!(
        "{}",
        tr!("修改设置", "Interactive Configuration").cyan().bold()
    );
    println!("{}", "=".repeat(80).cyan());
    println!();

    // Load current configuration
    let current_config = FilterConfig::load()
        .with_context(|| tr!("读取当前设置失败", "Failed to load current configuration"))?;

    // Display current configuration
    println!("{}", tr!("当前设置:", "Current Settings:").bold());
    display_config_summary(&current_config);
    println!();

    // Define available configuration options
    let options = vec![
        Setting::Language,
        Setting::ExcludeOlderThan,
        Setting::IncludePatterns,
        Setting::ExcludePatterns,
        Setting::ExcludeAttachments,
        Setting::MaxFileSize,
    ];

    // Let user select which settings to modify
    let selections = MultiSelect::new(
        &tr!(
            "选择要改的设置（空格选中，回车确认）:",
            "Select settings to modify (Space to select, Enter to confirm):"
        ),
        options,
    )
    .with_help_message(&tr!(
        "方向键移动，空格选中或取消，回车完成",
        "Use arrow keys to navigate, Space to select/deselect, Enter when done"
    ))
    .prompt()
    .with_context(|| tr!("没有完成选择", "Failed to get user selections"))?;

    if selections.is_empty() {
        println!(
            "{}",
            tr!(
                "没有选择任何设置，未做修改。",
                "No settings selected. Configuration unchanged."
            )
            .yellow()
        );
        return Ok(());
    }

    println!();
    println!(
        "{}",
        tr!("修改所选设置:", "Modifying selected settings:")
            .cyan()
            .bold()
    );
    println!();

    // Process each selected setting
    let mut modified_config = current_config.clone();

    for selection in selections {
        match selection {
            Setting::Language => {
                let languages = [Language::Zh, Language::En];
                let current = modified_config.interface_language();
                let chosen = Select::new(
                    &tr!("界面语言:", "Interface language:"),
                    languages.map(language_name).to_vec(),
                )
                .with_help_message(&tr!(
                    "方向键移动，回车选择",
                    "↑↓ to move, enter to select, type to filter"
                ))
                .with_starting_cursor(languages.iter().position(|l| *l == current).unwrap_or(0))
                .raw_prompt()?;
                modified_config.language = Some(languages[chosen.index].code().to_string());
                println!(
                    "{}",
                    tr!(
                        "  {} 界面语言: {}",
                        "  {} Interface language: {}",
                        "✓".green(),
                        chosen.value
                    )
                );
            }

            Setting::ExcludeOlderThan => {
                let current = modified_config
                    .exclude_older_than_days
                    .map(|d| d.to_string())
                    .unwrap_or_else(|| tr!("未设置", "Not set"));

                let input = Text::new(&tr!(
                    "不同步超过多少天的项目:",
                    "Exclude older than (days):"
                ))
                .with_help_message(&tr!(
                    "当前: {}。填天数，留空则不限制",
                    "Current: {}. Enter a number or leave empty to unset",
                    current
                ))
                .prompt()?;

                if input.trim().is_empty() {
                    modified_config.exclude_older_than_days = None;
                    println!(
                        "{}",
                        tr!(
                            "  {} 已取消天数限制",
                            "  {} Unset exclude_older_than_days",
                            "✓".green()
                        )
                    );
                } else {
                    let days: u32 = input.trim().parse().with_context(|| {
                        tr!(
                            "需要填正整数",
                            "Invalid number. Must be a positive integer."
                        )
                    })?;
                    modified_config.exclude_older_than_days = Some(days);
                    println!(
                        "{}",
                        tr!(
                            "  {} 不同步超过 {} 天的项目",
                            "  {} Set exclude_older_than_days to {} days",
                            "✓".green(),
                            days
                        )
                    );
                }
            }

            Setting::IncludePatterns => {
                let current = if modified_config.include_patterns.is_empty() {
                    tr!("无", "None")
                } else {
                    modified_config.include_patterns.join(", ")
                };

                let input = Text::new(&tr!(
                    "只同步匹配的项目（逗号分隔）:",
                    "Include patterns (comma-separated):"
                ))
                .with_help_message(&tr!(
                    "当前: {}。支持通配符，如 '*work*' 或 '/path/to/project'",
                    "Current: {}. Glob patterns like '*work*' or '/path/to/project'",
                    current
                ))
                .prompt()?;

                if input.trim().is_empty() {
                    modified_config.include_patterns = Vec::new();
                    println!(
                        "{}",
                        tr!(
                            "  {} 已清空，同步全部项目",
                            "  {} Cleared include patterns",
                            "✓".green()
                        )
                    );
                } else {
                    modified_config.include_patterns = input
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    println!(
                        "{}",
                        tr!(
                            "  {} 只同步匹配的项目: {:?}",
                            "  {} Set include patterns: {:?}",
                            "✓".green(),
                            modified_config.include_patterns
                        )
                    );
                }
            }

            Setting::ExcludePatterns => {
                let current = if modified_config.exclude_patterns.is_empty() {
                    tr!("无", "None")
                } else {
                    modified_config.exclude_patterns.join(", ")
                };

                let input = Text::new(&tr!(
                    "不同步匹配的项目（逗号分隔）:",
                    "Exclude patterns (comma-separated):"
                ))
                .with_help_message(&tr!(
                    "当前: {}。支持通配符，如 '*test*' 或 '/tmp/*'",
                    "Current: {}. Glob patterns like '*test*' or '/tmp/*'",
                    current
                ))
                .prompt()?;

                if input.trim().is_empty() {
                    modified_config.exclude_patterns = Vec::new();
                    println!(
                        "{}",
                        tr!(
                            "  {} 已清空，不排除任何项目",
                            "  {} Cleared exclude patterns",
                            "✓".green()
                        )
                    );
                } else {
                    modified_config.exclude_patterns = input
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    println!(
                        "{}",
                        tr!(
                            "  {} 不同步匹配的项目: {:?}",
                            "  {} Set exclude patterns: {:?}",
                            "✓".green(),
                            modified_config.exclude_patterns
                        )
                    );
                }
            }

            Setting::ExcludeAttachments => {
                let current = modified_config.exclude_attachments;

                let exclude = Confirm::new(&tr!(
                    "不同步附件（图片、PDF 等）?",
                    "Exclude attachments (images, PDFs, etc.)?"
                ))
                .with_default(current)
                .with_help_message(&tr!(
                    "当前: {}。选是则只同步 .jsonl 文件",
                    "Current: {}. If yes, only .jsonl files will be synced",
                    true_false(current)
                ))
                .prompt()?;

                modified_config.exclude_attachments = exclude;
                println!(
                    "{}",
                    tr!(
                        "  {} 不同步附件: {}",
                        "  {} Set exclude_attachments to {}",
                        "✓".green(),
                        true_false(exclude)
                    )
                );
            }

            Setting::MaxFileSize => {
                let current_mb = modified_config.max_file_size_bytes as f64 / (1024.0 * 1024.0);

                let input = Text::new(&tr!("单文件大小上限（MB）:", "Max file size (MB):"))
                    .with_default(&format!("{:.1}", current_mb))
                    .with_help_message(&tr!(
                        "超过上限的文件不同步（如 10 表示 10 MB）",
                        "Maximum size for individual files (e.g., 10 for 10MB)"
                    ))
                    .prompt()?;

                let size_mb: f64 = input.trim().parse().with_context(|| {
                    tr!("需要填正数", "Invalid number. Must be a positive number.")
                })?;

                modified_config.max_file_size_bytes = (size_mb * 1024.0 * 1024.0) as u64;
                println!(
                    "{}",
                    tr!(
                        "  {} 单文件大小上限: {:.1} MB",
                        "  {} Set max_file_size to {:.1} MB",
                        "✓".green(),
                        size_mb
                    )
                );
            }
        }
        println!();
    }

    // Show final configuration and confirm
    println!(
        "{}",
        tr!("修改后的设置:", "New Configuration:").cyan().bold()
    );
    display_config_summary(&modified_config);
    println!();

    let confirm = Confirm::new(&tr!("保存这些设置?", "Save this configuration?"))
        .with_default(true)
        .prompt()?;

    if confirm {
        modified_config
            .save()
            .with_context(|| tr!("保存设置失败", "Failed to save configuration"))?;
        if modified_config.language != current_config.language {
            crate::i18n::set(modified_config.interface_language());
        }
        println!(
            "{}",
            tr!(
                "\n{} 设置已保存",
                "\n{} Configuration saved successfully!",
                "✓".green().bold()
            )
        );
    } else {
        println!("\n{}", tr!("未保存。", "Configuration not saved.").yellow());
    }

    Ok(())
}

/// Handle wizard-mode configuration
///
/// Steps through each configuration option one by one
pub fn handle_config_wizard() -> Result<()> {
    println!("{}", tr!("设置向导", "Configuration Wizard").cyan().bold());
    println!("{}", "=".repeat(80).cyan());
    println!();
    println!(
        "{}",
        tr!(
            "逐项过一遍全部设置。",
            "This wizard will walk you through all configuration options."
        )
        .dimmed()
    );
    println!(
        "{}",
        tr!(
            "直接回车保留当前值，或输入新值。",
            "Press Enter to keep current value or enter a new value."
        )
        .dimmed()
    );
    println!();

    // Load current configuration
    let current_config = FilterConfig::load()
        .with_context(|| tr!("读取当前设置失败", "Failed to load current configuration"))?;
    let mut modified_config = current_config.clone();

    // 1. Exclude older than
    println!("{}", tr!("1. 时间限制", "1. Age Filter").bold().cyan());
    let current_age = modified_config
        .exclude_older_than_days
        .map(|d| d.to_string())
        .unwrap_or_else(|| tr!("未设置", "Not set"));
    println!(
        "{}",
        tr!("   当前: {}", "   Current: {}", current_age.yellow())
    );

    let exclude_old = Confirm::new(&tr!(
        "是否不同步较旧的项目?",
        "Do you want to exclude projects older than a certain number of days?"
    ))
    .with_default(modified_config.exclude_older_than_days.is_some())
    .prompt()?;

    if exclude_old {
        let default_days = modified_config
            .exclude_older_than_days
            .unwrap_or(30)
            .to_string();
        let input = Text::new(&tr!("超过多少天?", "How many days?"))
            .with_default(&default_days)
            .prompt()?;

        let days: u32 = input.trim().parse().with_context(|| {
            tr!(
                "需要填正整数",
                "Invalid number. Must be a positive integer."
            )
        })?;
        modified_config.exclude_older_than_days = Some(days);
        println!(
            "{}",
            tr!(
                "  {} 不同步超过 {} 天的项目\n",
                "  {} Will exclude projects older than {} days\n",
                "✓".green(),
                days
            )
        );
    } else {
        modified_config.exclude_older_than_days = None;
        println!(
            "{}",
            tr!(
                "  {} 不限制时间\n",
                "  {} Age filter disabled\n",
                "✓".green()
            )
        );
    }

    // 2. Include patterns
    println!(
        "{}",
        tr!("2. 只同步哪些项目", "2. Include Patterns")
            .bold()
            .cyan()
    );
    let current_include = if modified_config.include_patterns.is_empty() {
        tr!("无（同步全部项目）", "None (all projects included)")
    } else {
        modified_config.include_patterns.join(", ")
    };
    println!(
        "{}",
        tr!("   当前: {}", "   Current: {}", current_include.yellow())
    );

    let use_include = Confirm::new(&tr!(
        "是否只同步匹配的项目?",
        "Do you want to limit sync to specific project patterns?"
    ))
    .with_default(!modified_config.include_patterns.is_empty())
    .with_help_message(&tr!(
        "例如: *work*, /home/user/important/*",
        "Example: *work*, /home/user/important/*"
    ))
    .prompt()?;

    if use_include {
        let default = modified_config.include_patterns.join(", ");
        let input = Text::new(&tr!(
            "要同步的项目（逗号分隔）:",
            "Enter include patterns (comma-separated):"
        ))
        .with_default(&default)
        .with_help_message(&tr!(
            "支持通配符，如 '*work*' 或 '/specific/path'",
            "Glob patterns like '*work*' or '/specific/path'"
        ))
        .prompt()?;

        modified_config.include_patterns = input
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        println!(
            "{}",
            tr!(
                "  {} 只同步匹配的项目: {:?}\n",
                "  {} Include patterns set: {:?}\n",
                "✓".green(),
                modified_config.include_patterns
            )
        );
    } else {
        modified_config.include_patterns = Vec::new();
        println!(
            "{}",
            tr!(
                "  {} 同步全部项目\n",
                "  {} All projects will be included\n",
                "✓".green()
            )
        );
    }

    // 3. Exclude patterns
    println!(
        "{}",
        tr!("3. 不同步哪些项目", "3. Exclude Patterns")
            .bold()
            .cyan()
    );
    let current_exclude = if modified_config.exclude_patterns.is_empty() {
        tr!("无", "None")
    } else {
        modified_config.exclude_patterns.join(", ")
    };
    println!(
        "{}",
        tr!("   当前: {}", "   Current: {}", current_exclude.yellow())
    );

    let use_exclude = Confirm::new(&tr!(
        "是否排除匹配的项目?",
        "Do you want to exclude specific project patterns?"
    ))
    .with_default(!modified_config.exclude_patterns.is_empty())
    .with_help_message(&tr!(
        "例如: *test*, *tmp*, /temp/*",
        "Example: *test*, *tmp*, /temp/*"
    ))
    .prompt()?;

    if use_exclude {
        let default = modified_config.exclude_patterns.join(", ");
        let input = Text::new(&tr!(
            "要排除的项目（逗号分隔）:",
            "Enter exclude patterns (comma-separated):"
        ))
        .with_default(&default)
        .with_help_message(&tr!(
            "支持通配符，如 '*test*' 或 '/tmp/*'",
            "Glob patterns like '*test*' or '/tmp/*'"
        ))
        .prompt()?;

        modified_config.exclude_patterns = input
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        println!(
            "{}",
            tr!(
                "  {} 不同步匹配的项目: {:?}\n",
                "  {} Exclude patterns set: {:?}\n",
                "✓".green(),
                modified_config.exclude_patterns
            )
        );
    } else {
        modified_config.exclude_patterns = Vec::new();
        println!(
            "{}",
            tr!(
                "  {} 不排除任何项目\n",
                "  {} No exclusion patterns\n",
                "✓".green()
            )
        );
    }

    // 4. Exclude attachments
    println!(
        "{}",
        tr!("4. 文件类型", "4. File Type Filter").bold().cyan()
    );
    println!(
        "{}",
        tr!(
            "   当前: {}",
            "   Current: {}",
            if modified_config.exclude_attachments {
                tr!("不同步附件", "Exclude attachments").yellow()
            } else {
                tr!("同步全部文件", "Include all files").yellow()
            }
        )
    );

    let exclude_attachments = Confirm::new(&tr!(
        "不同步附件（图片、PDF 等）?",
        "Exclude attachments (images, PDFs, etc.)?"
    ))
    .with_default(modified_config.exclude_attachments)
    .with_help_message(&tr!(
        "选是则只同步 .jsonl 会话文件",
        "If yes, only .jsonl conversation files will be synced"
    ))
    .prompt()?;

    modified_config.exclude_attachments = exclude_attachments;
    println!(
        "{}",
        tr!(
            "  {} 附件: {}\n",
            "  {} Attachments will be {}\n",
            "✓".green(),
            if exclude_attachments {
                tr!("不同步", "excluded")
            } else {
                tr!("同步", "included")
            }
        )
    );

    // 5. Max file size
    println!("{}", tr!("5. 文件大小", "5. File Size Limit").bold().cyan());
    let current_mb = modified_config.max_file_size_bytes as f64 / (1024.0 * 1024.0);
    println!(
        "{}",
        tr!("   当前: {:.1} MB", "   Current: {:.1} MB", current_mb)
    );

    let change_size = Confirm::new(&tr!(
        "是否修改单文件大小上限?",
        "Do you want to change the maximum file size limit?"
    ))
    .with_default(false)
    .prompt()?;

    if change_size {
        let input = Text::new(&tr!("单文件大小上限（MB）:", "Max file size (MB):"))
            .with_default(&format!("{:.1}", current_mb))
            .prompt()?;

        let size_mb: f64 = input
            .trim()
            .parse()
            .with_context(|| tr!("需要填正数", "Invalid number. Must be a positive number."))?;

        modified_config.max_file_size_bytes = (size_mb * 1024.0 * 1024.0) as u64;
        println!(
            "{}",
            tr!(
                "  {} 单文件大小上限: {:.1} MB\n",
                "  {} Max file size set to {:.1} MB\n",
                "✓".green(),
                size_mb
            )
        );
    } else {
        println!(
            "{}",
            tr!(
                "  {} 保留当前上限\n",
                "  {} Keeping current max file size\n",
                "✓".green()
            )
        );
    }

    // Summary and confirmation
    println!("{}", "=".repeat(80).cyan());
    println!(
        "{}",
        tr!("设置摘要:", "Configuration Summary:").bold().cyan()
    );
    println!("{}", "=".repeat(80).cyan());
    display_config_summary(&modified_config);
    println!();

    let confirm = Confirm::new(&tr!("保存这些设置?", "Save this configuration?"))
        .with_default(true)
        .prompt()?;

    if confirm {
        modified_config
            .save()
            .with_context(|| tr!("保存设置失败", "Failed to save configuration"))?;
        println!(
            "{}",
            tr!(
                "\n{} 设置已保存",
                "\n{} Configuration saved successfully!",
                "✓".green().bold()
            )
        );
    } else {
        println!("\n{}", tr!("未保存。", "Configuration not saved.").yellow());
    }

    Ok(())
}

/// Display a compact configuration summary
fn display_config_summary(config: &FilterConfig) {
    println!(
        "  {} {}",
        tr!("界面语言:", "Interface language:").cyan(),
        language_name(config.interface_language())
    );

    println!(
        "  {} {}",
        tr!("不同步超过:", "Exclude older than:").cyan(),
        config
            .exclude_older_than_days
            .map(|d| tr!("{} 天", "{} days", d))
            .unwrap_or_else(|| tr!("未设置", "Not set").dimmed().to_string())
    );

    println!(
        "  {} {}",
        tr!("只同步匹配的项目:", "Include patterns:").cyan(),
        if config.include_patterns.is_empty() {
            tr!("无（同步全部）", "None (all included)")
                .dimmed()
                .to_string()
        } else {
            config.include_patterns.join(", ")
        }
    );

    println!(
        "  {} {}",
        tr!("不同步匹配的项目:", "Exclude patterns:").cyan(),
        if config.exclude_patterns.is_empty() {
            tr!("无", "None").dimmed().to_string()
        } else {
            config.exclude_patterns.join(", ")
        }
    );

    println!(
        "  {} {:.1} MB",
        tr!("单文件大小上限:", "Max file size:").cyan(),
        config.max_file_size_bytes as f64 / (1024.0 * 1024.0)
    );

    println!(
        "  {} {}",
        tr!("不同步附件:", "Exclude attachments:").cyan(),
        if config.exclude_attachments {
            tr!("是（只同步 .jsonl 文件）", "Yes (only .jsonl files)")
                .green()
                .to_string()
        } else {
            tr!("否（同步全部文件）", "No (all files)")
                .yellow()
                .to_string()
        }
    );
}

/// Try to recover an existing repo if state.json is missing but repo exists
///
/// This handles the case where a user has a valid repo in the default location
/// but the state.json file is missing (e.g., from an older version or deletion).
fn try_recover_existing_repo() -> Result<Option<MultiRepoState>> {
    // Check if default repo directory exists and is a valid git repo
    let default_repo = match ConfigManager::default_repo_dir() {
        Ok(path) => path,
        Err(_) => return Ok(None),
    };

    if !default_repo.exists() || !scm::is_repo(&default_repo) {
        return Ok(None);
    }

    // Try to detect if it has a remote
    let (has_remote, remote_url) = match scm::open(&default_repo) {
        Ok(repo) => {
            let has_remote = repo.has_remote("origin");
            let remote_url = if has_remote {
                repo.get_remote_url("origin").ok()
            } else {
                None
            };
            (has_remote, remote_url)
        }
        Err(_) => (false, None),
    };

    println!(
        "{}",
        tr!(
            "{} 发现已有仓库: {}",
            "{} Found existing repo at: {}",
            "!".yellow(),
            default_repo.display()
        )
    );
    if let Some(ref url) = remote_url {
        println!("{}", tr!("  远端: {}", "  Remote: {}", url.cyan()));
    }
    println!(
        "{}",
        tr!("  正在恢复设置...", "  Recovering configuration...")
    );
    println!();

    // Create the recovered state
    let repo_config = RepoConfig {
        name: "default".to_string(),
        sync_repo_path: default_repo,
        has_remote,
        is_cloned_repo: false, // We can't know this for sure
        remote_url,
        description: Some("Recovered from existing repository".to_string()),
    };

    let mut repos = HashMap::new();
    repos.insert("default".to_string(), repo_config);

    let state = MultiRepoState {
        version: 2,
        active_repo: "default".to_string(),
        repos,
    };

    // Save the recovered state
    state.save()?;

    Ok(Some(state))
}

/// Handle the repository selector menu
///
/// Shows when `ccs config` is run with no arguments.
/// Displays all configured repositories and allows switching between them.
pub fn handle_repo_selector() -> Result<()> {
    println!(
        "{}",
        tr!("同步仓库", "Repository Configuration").cyan().bold()
    );
    println!("{}", "=".repeat(60).cyan());
    println!();

    // Try to load state, but handle "not initialized" gracefully
    let mut state = match MultiRepoState::load() {
        Ok(s) => s,
        Err(e) => {
            if e.is::<crate::sync::NotInitialized>() {
                // Check if there's an existing repo in the default location that we can recover
                if let Some(recovered) = try_recover_existing_repo()? {
                    println!(
                        "{}",
                        tr!(
                            "已从现有仓库恢复设置",
                            "Found existing repository - recovered configuration!"
                        )
                        .green()
                    );
                    println!();
                    recovered
                } else {
                    println!(
                        "{}",
                        tr!("还没有设置同步仓库。", "No repositories configured.").yellow()
                    );
                    println!();
                    println!(
                        "{}",
                        tr!(
                            "运行 '{}' 设置第一个仓库。",
                            "Run '{}' to set up your first repository.",
                            format!("{} init", BINARY_NAME).cyan()
                        )
                    );
                    return Ok(());
                }
            } else {
                return Err(e);
            }
        }
    };

    if state.repos.is_empty() {
        println!(
            "{}",
            tr!("还没有设置同步仓库。", "No repositories configured.").yellow()
        );
        println!();
        println!(
            "{}",
            tr!(
                "运行 '{}' 设置第一个仓库。",
                "Run '{}' to set up your first repository.",
                format!("{} init", BINARY_NAME).cyan()
            )
        );
        return Ok(());
    }

    // Build sorted list of repos (active first, then alphabetical)
    let mut repo_entries: Vec<_> = state.repos.values().collect();
    repo_entries.sort_by(|a, b| {
        // Active repo first
        if a.name == state.active_repo {
            std::cmp::Ordering::Less
        } else if b.name == state.active_repo {
            std::cmp::Ordering::Greater
        } else {
            a.name.cmp(&b.name)
        }
    });

    // Build display options
    let mut options: Vec<String> = repo_entries
        .iter()
        .map(|repo| {
            let active_marker = if repo.name == state.active_repo {
                format!(" {}", tr!("[当前]", "[ACTIVE]").green().bold())
            } else {
                String::new()
            };

            let path_str = repo.sync_repo_path.display().to_string();
            let remote_info = repo
                .remote_url
                .as_ref()
                .map(|u| format!(" ({})", u.dimmed()))
                .unwrap_or_default();

            format!(
                "{}{} - {}{}",
                repo.name, active_marker, path_str, remote_info
            )
        })
        .collect();

    let repo_names: Vec<String> = repo_entries.iter().map(|repo| repo.name.clone()).collect();

    // Add separator and management options
    options.push(format!(
        "{}",
        tr!("─── 操作 ───", "─── Actions ───").dimmed()
    ));
    let configure_index = options.len();
    options.push(tr!(
        "修改设置（当前仓库）",
        "Configure filters (current repo)"
    ));
    options.push(tr!("退出", "Exit"));

    let selection = Select::new(
        &tr!("选择要使用的仓库:", "Select a repository to make active:"),
        options,
    )
    .with_help_message(&tr!(
        "方向键移动，回车选择",
        "Use arrow keys to navigate, Enter to select"
    ))
    .raw_prompt()
    .with_context(|| tr!("没有完成选择", "Failed to get user selection"))?;

    if selection.index == configure_index {
        return handle_config_interactive();
    }

    // The separator and "Exit" have no repository behind them
    let Some(repo_name) = repo_names.get(selection.index).map(String::as_str) else {
        return Ok(());
    };

    // Check if this repo is already active
    if repo_name == state.active_repo {
        println!();
        println!(
            "{}",
            tr!(
                "{} 当前已在使用仓库 '{}'。",
                "{} '{}' is already the active repository.",
                "ℹ".blue(),
                repo_name.cyan()
            )
        );
        return Ok(());
    }

    // Switch to selected repo
    if state.repos.contains_key(repo_name) {
        state.active_repo = repo_name.to_string();
        state.save()?;

        println!();
        println!(
            "{}",
            tr!(
                "{} 已切换到仓库 '{}'",
                "{} Switched to repository '{}'",
                "✓".green().bold(),
                repo_name.cyan()
            )
        );

        // Show repo details
        if let Some(repo) = state.repos.get(repo_name) {
            println!(
                "{}",
                tr!("  路径: {}", "  Path: {}", repo.sync_repo_path.display())
            );
            if let Some(ref url) = repo.remote_url {
                println!("{}", tr!("  远端: {}", "  Remote: {}", url));
            }
            if repo.has_remote {
                println!(
                    "{}",
                    tr!(
                        "  已设置远端: {}",
                        "  Has remote: {}",
                        tr!("是", "Yes").green()
                    )
                );
            } else {
                println!(
                    "{}",
                    tr!(
                        "  已设置远端: {}",
                        "  Has remote: {}",
                        tr!("否（仅本机）", "No (local only)").yellow()
                    )
                );
            }
        }
    } else {
        return Err(anyhow::anyhow!(tr!(
            "没有找到仓库 '{}'",
            "Repository '{}' not found",
            repo_name
        )));
    }

    Ok(())
}
