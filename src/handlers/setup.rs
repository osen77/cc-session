//! Setup wizard handler
//!
//! Provides an interactive setup wizard for first-time configuration.
//! This is a simplified, user-friendly alternative to the `init` command.

use anyhow::{Context, Result};
use colored::Colorize;
use inquire::{Confirm, Select, Text};
use std::path::Path;
use std::process::Command;

use crate::config::ConfigManager;
use crate::filter::{FilterConfig, SyncScopeMode};
use crate::handlers::scope;
use crate::onboarding::{expand_tilde, is_valid_git_url};
use crate::scm;
use crate::sync;
use crate::tr;
use crate::BINARY_NAME;

/// Sync mode options
#[derive(Debug, Clone)]
enum SyncMode {
    MultiDevice,
    SingleDevice,
}

impl std::fmt::Display for SyncMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncMode::MultiDevice => write!(
                f,
                "{}",
                tr!(
                    "多设备同步 (推荐) - 支持不同电脑同步同一项目",
                    "Multi-device sync (recommended) - sync the same project across computers"
                )
            ),
            SyncMode::SingleDevice => write!(
                f,
                "{}",
                tr!(
                    "单设备备份 - 仅本机备份，使用完整路径",
                    "Single-device backup - this device only, using full paths"
                )
            ),
        }
    }
}

/// Repository source options
#[derive(Debug, Clone)]
enum RepoSource {
    Existing,
    CreateNew,
}

impl std::fmt::Display for RepoSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RepoSource::Existing => write!(
                f,
                "{}",
                tr!(
                    "使用已有仓库 - 输入仓库地址",
                    "Use an existing repo - enter its URL"
                )
            ),
            RepoSource::CreateNew => write!(
                f,
                "{}",
                tr!(
                    "创建新仓库 - 自动在 GitHub 创建",
                    "Create a new repo - on GitHub, automatically"
                )
            ),
        }
    }
}

/// What to do when the remote repository cannot be found
#[derive(Debug, Clone, Copy)]
enum MissingRepoAction {
    LogIn,
    CreateNew,
    Cancel,
}

impl std::fmt::Display for MissingRepoAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&match self {
            Self::LogIn => tr!(
                "先登录 GitHub 再重试 (私有仓库推荐)",
                "Log in to GitHub and retry (recommended for private repos)"
            ),
            Self::CreateNew => tr!("创建新仓库", "Create a new repo"),
            Self::Cancel => tr!("取消", "Cancel"),
        })
    }
}

/// Check if gh CLI is installed
fn is_gh_installed() -> bool {
    Command::new("gh")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Check if gh is authenticated
fn is_gh_authenticated() -> bool {
    Command::new("gh")
        .args(["auth", "status"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Get current OS type
fn get_os() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "unknown"
    }
}

/// Install gh CLI based on OS
fn install_gh_cli() -> Result<()> {
    let os = get_os();

    println!(
        "{}",
        tr!(
            "📦 正在安装 GitHub CLI (gh)...",
            "📦 Installing GitHub CLI (gh)..."
        )
        .cyan()
    );
    println!();

    let (cmd, args): (&str, Vec<&str>) = match os {
        "macos" => {
            println!(
                "{}",
                tr!("   使用 Homebrew 安装...", "   Installing with Homebrew...").cyan()
            );
            // Check if brew is installed
            if !Command::new("brew")
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
            {
                return Err(anyhow::anyhow!(tr!("未安装 Homebrew。请先安装: /bin/bash -c \"$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)\"", "Homebrew is not installed. Install it first: /bin/bash -c \"$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)\""
                )));
            }
            ("brew", vec!["install", "gh"])
        }
        "linux" => {
            // Try to detect package manager
            if Command::new("apt-get")
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
            {
                println!(
                    "{}",
                    tr!("   使用 apt 安装...", "   Installing with apt...").cyan()
                );
                // Need to add GitHub's apt repository first
                println!(
                    "{}",
                    tr!(
                        "   添加 GitHub APT 源...",
                        "   Adding the GitHub APT source..."
                    )
                    .cyan()
                );

                let add_key = Command::new("sh")
                    .args(["-c", "curl -fsSL https://cli.github.com/packages/githubcli-archive-keyring.gpg | sudo dd of=/usr/share/keyrings/githubcli-archive-keyring.gpg"])
                    .status();

                if add_key.is_err() {
                    return Err(anyhow::anyhow!(tr!(
                        "添加 GitHub GPG key 失败",
                        "Failed to add the GitHub GPG key"
                    )));
                }

                let add_repo = Command::new("sh")
                    .args(["-c", "echo \"deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/githubcli-archive-keyring.gpg] https://cli.github.com/packages stable main\" | sudo tee /etc/apt/sources.list.d/github-cli.list > /dev/null"])
                    .status();

                if add_repo.is_err() {
                    return Err(anyhow::anyhow!(tr!(
                        "添加 GitHub APT 源失败",
                        "Failed to add the GitHub APT source"
                    )));
                }

                // Update and install
                let _ = Command::new("sudo").args(["apt-get", "update"]).status();
                ("sudo", vec!["apt-get", "install", "-y", "gh"])
            } else if Command::new("dnf")
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
            {
                println!(
                    "{}",
                    tr!("   使用 dnf 安装...", "   Installing with dnf...").cyan()
                );
                ("sudo", vec!["dnf", "install", "-y", "gh"])
            } else if Command::new("pacman")
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
            {
                println!(
                    "{}",
                    tr!("   使用 pacman 安装...", "   Installing with pacman...").cyan()
                );
                ("sudo", vec!["pacman", "-S", "--noconfirm", "github-cli"])
            } else {
                return Err(anyhow::anyhow!(tr!("未检测到支持的包管理器。请手动安装 gh: https://github.com/cli/cli#installation", "No supported package manager found. Install gh manually: https://github.com/cli/cli#installation"
                )));
            }
        }
        "windows" => {
            // Try winget first, then scoop
            if Command::new("winget")
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
            {
                println!(
                    "{}",
                    tr!("   使用 winget 安装...", "   Installing with winget...").cyan()
                );
                ("winget", vec!["install", "--id", "GitHub.cli", "-e"])
            } else if Command::new("scoop")
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
            {
                println!(
                    "{}",
                    tr!("   使用 scoop 安装...", "   Installing with scoop...").cyan()
                );
                ("scoop", vec!["install", "gh"])
            } else {
                return Err(anyhow::anyhow!(tr!("未检测到 winget 或 scoop。请手动安装 gh: https://github.com/cli/cli#installation", "Neither winget nor scoop found. Install gh manually: https://github.com/cli/cli#installation"
                )));
            }
        }
        _ => {
            return Err(anyhow::anyhow!(tr!("不支持的操作系统。请手动安装 gh: https://github.com/cli/cli#installation", "Unsupported operating system. Install gh manually: https://github.com/cli/cli#installation"
            )));
        }
    };

    let status = Command::new(cmd)
        .args(&args)
        .status()
        .with_context(|| tr!("执行安装命令失败", "Failed to run the install command"))?;

    if !status.success() {
        return Err(anyhow::anyhow!(tr!(
            "gh CLI 安装失败",
            "Failed to install the gh CLI"
        )));
    }

    println!(
        "{}",
        tr!("✓ GitHub CLI 安装成功", "✓ GitHub CLI installed").green()
    );
    Ok(())
}

/// Authenticate with GitHub using web browser
fn authenticate_gh() -> Result<()> {
    println!();
    println!(
        "{}",
        tr!("🔐 需要登录 GitHub 账号", "🔐 GitHub login required")
            .cyan()
            .bold()
    );
    println!(
        "{}",
        tr!(
            "   即将打开浏览器，请在浏览器中完成登录。",
            "   A browser will open; finish logging in there."
        )
        .cyan()
    );
    println!();

    let status = Command::new("gh")
        .args(["auth", "login", "--web", "--git-protocol", "https"])
        .status()
        .with_context(|| tr!("启动 gh auth login 失败", "Failed to start gh auth login"))?;

    if !status.success() {
        return Err(anyhow::anyhow!(tr!(
            "GitHub 认证失败",
            "GitHub login failed"
        )));
    }

    println!(
        "{}",
        tr!("✓ GitHub 认证成功", "✓ Logged in to GitHub").green()
    );
    Ok(())
}

/// Create a new GitHub repository
fn create_github_repo(repo_name: &str, private: bool) -> Result<String> {
    println!();
    println!(
        "{}",
        tr!("📦 正在创建仓库 {}...", "📦 Creating repo {}...", repo_name).cyan()
    );

    let output = Command::new("gh")
        .args([
            "repo",
            "create",
            repo_name,
            if private { "--private" } else { "--public" },
            "--clone=false",
        ])
        .output()
        .with_context(|| tr!("创建仓库失败", "Failed to create the repo"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow::anyhow!(tr!(
            "创建仓库失败: {}",
            "Failed to create the repo: {}",
            stderr
        )));
    }

    // Get the repo URL
    let output = Command::new("gh")
        .args(["repo", "view", repo_name, "--json", "url", "-q", ".url"])
        .output()
        .with_context(|| tr!("获取仓库地址失败", "Failed to get the repo URL"))?;

    let url = String::from_utf8_lossy(&output.stdout).trim().to_string();

    if url.is_empty() {
        // Fallback: construct URL from repo name
        let username_output = Command::new("gh")
            .args(["api", "user", "-q", ".login"])
            .output()
            .with_context(|| tr!("获取用户名失败", "Failed to get the username"))?;
        let username = String::from_utf8_lossy(&username_output.stdout)
            .trim()
            .to_string();
        return Ok(format!("https://github.com/{}/{}.git", username, repo_name));
    }

    println!("{}", tr!("✓ 仓库创建成功", "✓ Repo created").green());
    Ok(format!("{}.git", url))
}

/// Ensure gh CLI is installed and authenticated
fn ensure_gh_ready() -> Result<()> {
    // Check if gh is installed
    if !is_gh_installed() {
        println!();
        println!(
            "{}",
            tr!(
                "⚠️  未检测到 GitHub CLI (gh)",
                "⚠️  GitHub CLI (gh) not found"
            )
            .yellow()
        );

        let install = Confirm::new(&tr!("是否自动安装 GitHub CLI?", "Install GitHub CLI now?"))
            .with_default(true)
            .with_help_message(&tr!(
                "创建仓库和登录需要用到 gh",
                "gh is needed to create repos and log in"
            ))
            .prompt()
            .unwrap_or(false);

        if install {
            install_gh_cli()?;
        } else {
            return Err(anyhow::anyhow!(tr!("需要 GitHub CLI。请手动安装: https://github.com/cli/cli#installation", "GitHub CLI is required. Install it manually: https://github.com/cli/cli#installation"
            )));
        }
    }

    // Check if authenticated
    if !is_gh_authenticated() {
        authenticate_gh()?;
    } else {
        println!(
            "{}",
            tr!("✓ GitHub CLI 已登录", "✓ GitHub CLI is logged in").green()
        );
    }

    Ok(())
}

/// Prompt user to confirm overwriting a directory, then delete and clone.
/// Returns Ok(true) if cloned, Ok(false) if user cancelled.
fn confirm_overwrite_and_clone(
    local_path: &Path,
    remote_url: &str,
    prompt: &str,
    mode: SyncScopeMode,
) -> Result<bool> {
    let overwrite = Confirm::new(prompt)
        .with_default(false)
        .prompt()
        .unwrap_or(false);

    if overwrite {
        std::fs::remove_dir_all(local_path).with_context(|| {
            tr!(
                "删除已有目录失败",
                "Failed to delete the existing directory"
            )
        })?;
        println!(
            "{}",
            tr!("📥 正在克隆仓库...", "📥 Cloning the repo...").cyan()
        );
        clone_with_retry(remote_url, local_path, mode)?;
        Ok(true)
    } else {
        println!(
            "{}",
            tr!(
                "已取消。请手动清理目录后重试。",
                "Cancelled. Clean up the directory and try again."
            )
            .yellow()
        );
        Ok(false)
    }
}

/// Normalize a git URL for comparison (strip .git suffix, trailing slashes, protocol differences).
fn normalize_git_url(url: &str) -> String {
    url.trim()
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .to_lowercase()
}

fn clone_repo(remote_url: &str, local_path: &Path, mode: SyncScopeMode) -> Result<()> {
    match mode {
        SyncScopeMode::All => scm::clone(remote_url, local_path)?,
        SyncScopeMode::Used => scm::clone_sparse(remote_url, local_path)?,
    };
    Ok(())
}

/// Clone with retry logic for authentication and repo-not-found errors.
fn clone_with_retry(remote_url: &str, local_path: &Path, mode: SyncScopeMode) -> Result<()> {
    let clone_result = clone_repo(remote_url, local_path, mode);

    if let Err(e) = clone_result {
        let handle_result = handle_clone_failure(&e, remote_url);

        match handle_result {
            Ok(()) => {
                // Retry clone after authentication
                println!();
                println!(
                    "{}",
                    tr!("📥 重新尝试克隆...", "📥 Retrying the clone...").cyan()
                );
                clone_repo(remote_url, local_path, mode)
                    .with_context(|| tr!("重试克隆仍然失败", "The clone failed again"))?;
            }
            Err(ref retry_err) if retry_err.to_string() == "REPO_NOT_FOUND_CREATE_NEW" => {
                // User wants to create new repo
                ensure_gh_ready()?;

                let repo_name = Text::new(&tr!("新仓库名称:", "New repo name:"))
                    .with_default("claude-code-history")
                    .prompt()
                    .with_context(|| tr!("没有填写仓库名称", "No repo name entered"))?;

                let private = Confirm::new(&tr!("设为私有仓库?", "Make it private?"))
                    .with_default(true)
                    .prompt()
                    .unwrap_or(true);

                let new_url = create_github_repo(&repo_name, private)?;

                println!();
                println!(
                    "{}",
                    tr!("📥 正在克隆新仓库...", "📥 Cloning the new repo...").cyan()
                );
                clone_repo(&new_url, local_path, mode)
                    .with_context(|| tr!("克隆新仓库失败", "Failed to clone the new repo"))?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Pick extra projects for an on-demand clone and check them out.
fn choose_projects(
    local_path: &Path,
    use_project_name_only: bool,
    pinned: &[String],
) -> Result<Vec<String>> {
    // The wizard has not saved its answers yet, so apply them to a copy.
    let mut filter = FilterConfig::load().unwrap_or_default();
    filter.use_project_name_only = use_project_name_only;
    filter.sync_subdirectory = "projects".to_string();
    filter.sync_scope.mode = SyncScopeMode::Used;

    let repo = scm::open(local_path)?;
    let projects = sync::scope::repo_projects(repo.as_ref(), &filter)?;
    let local = sync::scope::local_projects(&filter)?;
    println!();
    let pinned = scope::prompt_pinned(&projects, &local, pinned)?.unwrap_or_default();
    filter.sync_scope.pinned = pinned.clone();
    match sync::scope::apply_used(repo.as_ref(), local_path, &filter) {
        Ok(in_scope) => println!(
            "{}",
            tr!(
                "{} 已取回 {} 个项目，其余可用 '{} scope' 加入",
                "{} Checked out {} project(s); add others with '{} scope'",
                "✓".green(),
                in_scope
                    .iter()
                    .filter(|name| projects.contains_key(*name))
                    .count(),
                BINARY_NAME
            )
        ),
        // Sync widens the checkout by itself before touching a project, so the
        // rest of the wizard can go on.
        Err(error) => println!(
            "{}",
            tr!(
                "{} {error:#}\n   可以稍后运行 '{} scope used' 重试",
                "{} {error:#}\n   Run '{} scope used' later to retry",
                tr!("⚠️  没有取回项目:", "⚠️  Projects were not checked out:").yellow(),
                BINARY_NAME
            )
        ),
    }
    Ok(pinned)
}

/// Handle clone failure with helpful guidance
fn handle_clone_failure(error: &anyhow::Error, remote_url: &str) -> Result<()> {
    let error_msg = error.to_string().to_lowercase();

    println!();
    println!(
        "{}",
        tr!("❌ 克隆仓库失败", "❌ Failed to clone the repo")
            .red()
            .bold()
    );
    println!();

    if error_msg.contains("no such file or directory")
        || error_msg.contains("not recognized")
        || error_msg.contains("command not found")
    {
        // Git not installed (shouldn't happen if pre-flight check passes, but just in case)
        println!(
            "{}",
            tr!(
                "💡 未找到 git 命令。请先安装 Git:",
                "💡 git not found. Install Git first:"
            )
            .yellow()
        );
        print_git_install_instructions();
    } else if error_msg.contains("authentication")
        || error_msg.contains("auth")
        || error_msg.contains("permission")
        || error_msg.contains("403")
        || error_msg.contains("401")
    {
        // Authentication error
        println!(
            "{}",
            tr!(
                "💡 可能是没有登录或权限不足，可以这样解决:",
                "💡 This looks like a login or permission problem. You can:"
            )
            .yellow()
        );
        println!();
        println!(
            "{}",
            tr!(
                "   {} 用 GitHub CLI 网页登录 (推荐)",
                "   {} Log in through the browser with GitHub CLI (recommended)",
                tr!("方式一:", "Option 1:").cyan()
            )
        );
        println!(
            "{}",
            tr!(
                "      运行: gh auth login --web",
                "      Run: gh auth login --web"
            )
        );
        println!();
        println!(
            "{}",
            tr!(
                "   {} 使用 Personal Access Token",
                "   {} Use a Personal Access Token",
                tr!("方式二:", "Option 2:").cyan()
            )
        );
        println!(
            "{}",
            tr!(
                "      1. 访问 https://github.com/settings/tokens",
                "      1. Open https://github.com/settings/tokens"
            )
        );
        println!(
            "{}",
            tr!(
                "      2. 创建 token (需要 repo 权限)",
                "      2. Create a token (needs the repo scope)"
            )
        );
        println!(
            "{}",
            tr!(
                "      3. 使用格式: https://<token>@github.com/user/repo.git",
                "      3. Use this form: https://<token>@github.com/user/repo.git"
            )
        );
        println!();

        let retry_auth = Confirm::new(&tr!(
            "现在用 GitHub CLI 登录?",
            "Log in with GitHub CLI now?"
        ))
        .with_default(true)
        .prompt()
        .unwrap_or(false);

        if retry_auth {
            ensure_gh_ready()?;
            return Ok(()); // Signal to retry clone
        }
    } else if error_msg.contains("not found")
        || error_msg.contains("404")
        || error_msg.contains("does not exist")
    {
        // Repository not found — could be genuinely missing OR a private repo without access
        // (GitHub returns "not found" for unauthorized access to private repos)
        println!(
            "{}",
            tr!(
                "💡 仓库不存在，或没有访问权限。",
                "💡 The repo does not exist, or you have no access to it."
            )
            .yellow()
        );
        println!();
        println!("{}", tr!("   可能的原因:", "   Possible causes:"));
        println!(
            "{}",
            tr!("   1. 仓库地址不正确", "   1. The repo URL is wrong")
        );
        println!(
            "{}",
            tr!(
                "   2. 仓库尚未创建",
                "   2. The repo has not been created yet"
            )
        );
        println!(
            "   3. {}",
            tr!(
                "这是一个私有仓库，需要先登录 GitHub",
                "It is a private repo and needs a GitHub login"
            )
            .cyan()
        );
        println!();
        println!(
            "{}",
            tr!("   当前地址: {}", "   Current URL: {}", remote_url.cyan())
        );
        println!();

        let action = Select::new(
            &tr!("请选择:", "What next?"),
            vec![
                MissingRepoAction::LogIn,
                MissingRepoAction::CreateNew,
                MissingRepoAction::Cancel,
            ],
        )
        .with_help_message(&tr!(
            "方向键移动，回车选择",
            "↑↓ to move, enter to select, type to filter"
        ))
        .prompt()
        .unwrap_or(MissingRepoAction::Cancel);

        match action {
            MissingRepoAction::LogIn => {
                ensure_gh_ready()?;
                return Ok(()); // Signal to retry clone
            }
            MissingRepoAction::CreateNew => {
                return Err(anyhow::anyhow!("REPO_NOT_FOUND_CREATE_NEW"));
            }
            MissingRepoAction::Cancel => {}
        }
    } else {
        // Generic error
        println!("{}", tr!("   错误信息: {}", "   Error: {}", error));
        println!();
        println!("{}", tr!("💡 可能的原因:", "💡 Possible causes:").yellow());
        println!("{}", tr!("   - 网络连接问题", "   - Network problems"));
        println!(
            "{}",
            tr!("   - 仓库地址不正确", "   - The repo URL is wrong")
        );
        println!("{}", tr!("   - 没有访问权限", "   - No access to the repo"));
    }

    Err(anyhow::anyhow!(tr!(
        "克隆失败，请解决上述问题后重试",
        "Clone failed; fix the problem above and try again"
    )))
}

/// Print git installation instructions for each platform.
fn print_git_install_instructions() {
    println!("   macOS:   brew install git");
    println!("   Ubuntu:  sudo apt-get install git");
    println!("   Windows: https://git-scm.com/download/win");
}

/// Run the interactive setup wizard
pub fn handle_setup(skip_sync: bool) -> Result<()> {
    println!();
    println!(
        "{}",
        tr!("🔧 Claude Code Sync 设置向导", "🔧 Claude Code Sync Setup")
            .cyan()
            .bold()
    );
    println!("{}", "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".cyan());
    println!();

    // Pre-flight: ensure git is installed
    if !scm::Backend::Git.is_available() {
        println!(
            "{}",
            tr!("❌ 未检测到 Git", "❌ Git not found").red().bold()
        );
        println!();
        println!(
            "{}",
            tr!("💡 请先安装 Git:", "💡 Install Git first:").yellow()
        );
        print_git_install_instructions();
        return Err(anyhow::anyhow!(tr!(
            "需要安装 Git 才能使用 Claude Code Sync",
            "Claude Code Sync needs Git"
        )));
    }

    // Step 1: Select sync mode
    let sync_mode = Select::new(
        &tr!("选择同步模式:", "Sync mode:"),
        vec![SyncMode::MultiDevice, SyncMode::SingleDevice],
    )
    .with_help_message(&tr!(
        "多设备同步会合并不同电脑上同名项目的会话",
        "Multi-device sync merges sessions of same-named projects across computers"
    ))
    .prompt()
    .with_context(|| tr!("没有选择同步模式", "No sync mode selected"))?;

    let use_project_name_only = matches!(sync_mode, SyncMode::MultiDevice);

    // Check if existing config has different mode
    if let Ok(existing_config) = crate::filter::FilterConfig::load() {
        if existing_config.use_project_name_only != use_project_name_only {
            println!();
            println!(
                "{}",
                tr!("⚠️  同步模式有变化", "⚠️  Sync mode is changing")
                    .yellow()
                    .bold()
            );
            println!("{}", "─".repeat(50).dimmed());

            let old_mode = if existing_config.use_project_name_only {
                tr!("多设备同步", "Multi-device sync")
            } else {
                tr!("单设备备份", "Single-device backup")
            };
            let new_mode = if use_project_name_only {
                tr!("多设备同步", "Multi-device sync")
            } else {
                tr!("单设备备份", "Single-device backup")
            };

            println!(
                "{}",
                tr!(
                    "当前: {} → 改为: {}",
                    "Current: {} → New: {}",
                    old_mode.cyan(),
                    new_mode.green()
                )
            );
            println!();
            println!(
                "{}",
                tr!(
                    "切换后，同步仓库里会同时存在两种目录格式。",
                    "After switching, the sync repo may contain both directory formats."
                )
                .yellow()
            );
            println!(
                "{}",
                tr!(
                    "建议手动清理旧格式的目录，避免数据重复。",
                    "Remove the old-format directories by hand to avoid duplicates."
                )
                .yellow()
            );
            println!("{}", "─".repeat(50).dimmed());
            println!();

            let confirm = Confirm::new(&tr!("确认切换模式？", "Switch mode?"))
                .with_default(true)
                .prompt()
                .with_context(|| tr!("没有确认", "Not confirmed"))?;

            if !confirm {
                return Err(anyhow::anyhow!(tr!("已取消设置", "Setup cancelled")));
            }
        }
    }

    println!();

    // Step 2: Select repository source
    let repo_source = Select::new(
        &tr!("仓库来源:", "Repo source:"),
        vec![RepoSource::Existing, RepoSource::CreateNew],
    )
    .with_help_message(&tr!(
        "用已有仓库，还是新建一个",
        "Use an existing repo or create a new one"
    ))
    .prompt()
    .with_context(|| tr!("没有选择仓库来源", "No repo source selected"))?;

    let joins_existing = matches!(repo_source, RepoSource::Existing);
    let remote_url = match repo_source {
        RepoSource::CreateNew => {
            // Ensure gh is ready
            ensure_gh_ready()?;

            println!();

            let repo_name = Text::new(&tr!("新仓库名称:", "New repo name:"))
                .with_default("claude-code-history")
                .with_help_message(&tr!(
                    "会创建在你的 GitHub 账号下",
                    "It is created under your GitHub account"
                ))
                .prompt()
                .with_context(|| tr!("没有填写仓库名称", "No repo name entered"))?;

            let private = Confirm::new(&tr!("设为私有仓库?", "Make it private?"))
                .with_default(true)
                .with_help_message(&tr!(
                    "私有仓库只有你能访问，适合存会话",
                    "Only you can access a private repo; recommended for sessions"
                ))
                .prompt()
                .unwrap_or(true);

            create_github_repo(&repo_name, private)?
        }
        RepoSource::Existing => {
            println!();

            Text::new(&tr!("远端仓库地址:", "Remote repo URL:"))
                .with_placeholder("https://github.com/username/claude-code-history.git")
                .with_help_message(&tr!(
                    "用来备份和同步会话的 git 仓库",
                    "The git repo used to back up and sync sessions"
                ))
                .prompt()
                .with_context(|| tr!("没有填写远端仓库地址", "No remote repo URL entered"))?
        }
    };

    // Validate URL
    if !is_valid_git_url(&remote_url) {
        return Err(anyhow::anyhow!(tr!(
            "无效的 git 地址，必须以 https://、http://、git@ 或 ssh:// 开头",
            "Invalid git URL. Must start with 'https://', 'http://', 'git@', or 'ssh://'"
        )));
    }

    println!();

    // Step 3: Get local directory (with default)
    let default_path = ConfigManager::default_repo_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "~/claude-history-backup".to_string());

    let local_path_str = Text::new(&tr!(
        "同步仓库存放位置:",
        "Local directory for the sync repo:"
    ))
    .with_default(&default_path)
    .with_help_message(&tr!(
        "会话会同步到这个目录",
        "Sessions are synced into this directory"
    ))
    .prompt()
    .with_context(|| tr!("没有填写本机目录", "No local directory entered"))?;

    let local_path = expand_tilde(&local_path_str)?;

    // Only a fresh clone can skip downloading the rest; a checkout that already
    // exists keeps its scope until `ccs scope` changes it.
    let reuses_checkout = scm::is_repo(&local_path)
        && scm::open(&local_path)
            .and_then(|repo| repo.get_remote_url("origin"))
            .is_ok_and(|url| normalize_git_url(&url) == normalize_git_url(&remote_url));
    let scope_mode = if joins_existing && !reuses_checkout {
        let current = FilterConfig::load().unwrap_or_default().sync_scope.mode;
        Some(
            scope::prompt_mode(current)?
                .with_context(|| tr!("没有选择同步范围", "No sync scope selected"))?,
        )
    } else {
        None
    };
    let clone_mode = scope_mode.unwrap_or_default();

    println!();

    // Show configuration summary
    println!("{}", tr!("📋 设置摘要", "📋 Summary").cyan().bold());
    println!(
        "   {} {}",
        tr!("模式:", "Mode:").cyan(),
        if use_project_name_only {
            tr!("多设备同步", "Multi-device sync")
        } else {
            tr!("单设备备份", "Single-device backup")
        }
    );
    println!("   {} {}", tr!("远端:", "Remote:").cyan(), remote_url);
    println!(
        "   {} {}",
        tr!("本机:", "Local:").cyan(),
        local_path.display()
    );
    println!();

    // Confirm
    let confirm = Confirm::new(&tr!("确认以上设置?", "Continue with these settings?"))
        .with_default(true)
        .prompt()
        .with_context(|| tr!("没有确认", "Not confirmed"))?;

    if !confirm {
        println!("{}", tr!("已取消设置。", "Setup cancelled.").yellow());
        return Ok(());
    }

    println!();

    // Step 4: Clone repository (with retry logic)
    // Check if the target directory already exists
    if local_path.exists() {
        if scm::is_repo(&local_path) {
            // It's already a git repo — check if it's the same remote
            let existing_scm = scm::open(&local_path)
                .with_context(|| tr!("无法打开已有仓库", "Cannot open the existing repo"))?;
            let existing_remote = existing_scm.get_remote_url("origin").unwrap_or_default();

            let remote_matches =
                normalize_git_url(&existing_remote) == normalize_git_url(&remote_url);

            if remote_matches {
                println!(
                    "{}",
                    tr!(
                        "📦 本机已有这个仓库，正在拉取更新...",
                        "📦 Repo already here, pulling the latest changes..."
                    )
                    .cyan()
                );
                let branch = existing_scm
                    .current_branch()
                    .unwrap_or_else(|_| "main".to_string());
                existing_scm.pull("origin", &branch).ok(); // best-effort pull
            } else {
                println!(
                    "{}",
                    tr!(
                        "⚠️  目标目录里是另一个仓库",
                        "⚠️  The target directory holds a different repo"
                    )
                    .yellow()
                    .bold()
                );
                println!(
                    "{}",
                    tr!("   现有远端: {}", "   Existing remote: {}", existing_remote)
                );
                println!(
                    "{}",
                    tr!("   新的远端: {}", "   New remote: {}", remote_url)
                );
                println!();

                if !confirm_overwrite_and_clone(
                    &local_path,
                    &remote_url,
                    &tr!(
                        "是否删除已有仓库并重新克隆?",
                        "Delete the existing repo and clone again?"
                    ),
                    clone_mode,
                )? {
                    return Ok(());
                }
            }
        } else {
            // Directory exists but is not a git repo
            let is_empty = local_path
                .read_dir()
                .map(|mut d| d.next().is_none())
                .unwrap_or(false);
            if is_empty {
                // Empty directory — remove it so clone can proceed
                std::fs::remove_dir(&local_path).ok();
                println!(
                    "{}",
                    tr!("📥 正在克隆仓库...", "📥 Cloning the repo...").cyan()
                );
                clone_with_retry(&remote_url, &local_path, clone_mode)?;
            } else {
                println!(
                    "{}",
                    tr!(
                        "⚠️  目标目录已存在，且不是 git 仓库",
                        "⚠️  The target directory exists and is not a git repo"
                    )
                    .yellow()
                    .bold()
                );
                println!(
                    "{}",
                    tr!("   路径: {}", "   Path: {}", local_path.display())
                );
                println!();

                if !confirm_overwrite_and_clone(
                    &local_path,
                    &remote_url,
                    &tr!(
                        "是否删除该目录并重新克隆?",
                        "Delete this directory and clone again?"
                    ),
                    clone_mode,
                )? {
                    return Ok(());
                }
            }
        }
    } else {
        println!(
            "{}",
            tr!("📥 正在克隆仓库...", "📥 Cloning the repo...").cyan()
        );
        clone_with_retry(&remote_url, &local_path, clone_mode)?;
    }

    println!("{}", tr!("✓ 仓库已就绪", "✓ Repo ready").green());

    // Step 5: Initialize sync state
    sync::init_from_onboarding(&local_path, Some(&remote_url), true)
        .with_context(|| tr!("初始化同步状态失败", "Failed to initialize the sync state"))?;

    let mut sync_scope = FilterConfig::load().unwrap_or_default().sync_scope;
    if let Some(mode) = scope_mode {
        sync_scope.mode = mode;
        if mode == SyncScopeMode::Used {
            sync_scope.pinned =
                choose_projects(&local_path, use_project_name_only, &sync_scope.pinned)?;
        }
    } else if !joins_existing {
        // A repository created just now was cloned in full.
        sync_scope = Default::default();
    }

    // Step 6: Filter preferences
    let exclude_attachments = Confirm::new(&tr!(
        "不同步附件 (图片、PDF 等)?",
        "Exclude attachments (images, PDFs, etc.)?"
    ))
    .with_default(true)
    .with_help_message(&tr!(
        "只同步 .jsonl 会话文件，节省空间",
        "Syncs only .jsonl session files and saves space"
    ))
    .prompt()
    .unwrap_or(true);

    let exclude_old = Confirm::new(&tr!("不同步较旧的会话?", "Exclude old sessions?"))
        .with_default(false)
        .with_help_message(&tr!(
            "只同步近期有改动的会话",
            "Syncs only recently modified sessions"
        ))
        .prompt()
        .unwrap_or(false);

    let exclude_older_than_days = if exclude_old {
        let days_str = Text::new(&tr!(
            "不同步超过多少天的会话:",
            "Exclude sessions older than (days):"
        ))
        .with_default("30")
        .prompt()
        .unwrap_or_else(|_| "30".to_string());

        days_str.parse::<u32>().ok()
    } else {
        None
    };

    // Build filter configuration (will be saved after all preferences are collected)
    let mut filter_config = FilterConfig {
        use_project_name_only,
        sync_subdirectory: "projects".to_string(),
        exclude_attachments,
        exclude_older_than_days,
        ..Default::default()
    };

    // Step 7: Configure config sync (settings.json, CLAUDE.md, etc.)
    println!();
    let sync_config = Confirm::new(&tr!("是否同步配置文件？", "Sync configuration files?"))
        .with_default(true)
        .with_help_message(&tr!(
            "把 settings.json、CLAUDE.md 等配置同步到远端仓库",
            "Syncs settings.json, CLAUDE.md and so on to the remote repo"
        ))
        .prompt()
        .unwrap_or(true);

    // Update config sync settings on the same filter_config
    filter_config.config_sync.enabled = sync_config;

    if sync_config {
        // Let user choose what to sync
        println!();
        println!(
            "{}",
            tr!("选择要同步的配置:", "Choose what to sync:").cyan()
        );

        filter_config.config_sync.sync_settings = Confirm::new(&tr!(
            "  同步 settings.json (权限、模型配置)?",
            "  Sync settings.json (permissions, model)?"
        ))
        .with_default(true)
        .prompt()
        .unwrap_or(true);

        filter_config.config_sync.sync_claude_md = Confirm::new(&tr!(
            "  同步 CLAUDE.md (用户指令)?",
            "  Sync CLAUDE.md (user instructions)?"
        ))
        .with_default(true)
        .prompt()
        .unwrap_or(true);

        filter_config.config_sync.sync_hooks =
            Confirm::new(&tr!("  同步 hooks 脚本?", "  Sync hook scripts?"))
                .with_default(false)
                .with_help_message(&tr!(
                    "hooks 里的路径换一台设备可能不可用",
                    "Paths in hooks may not work on other platforms"
                ))
                .prompt()
                .unwrap_or(false);

        filter_config.config_sync.sync_skills_list = Confirm::new(&tr!(
            "  同步 skills/plugins 列表?",
            "  Sync the skills/plugins list?"
        ))
        .with_default(true)
        .with_help_message(&tr!(
            "只同步列表，每台设备要自己安装",
            "Syncs only the list; install them on each device yourself"
        ))
        .prompt()
        .unwrap_or(true);
    }

    let selected_use_project_name_only = filter_config.use_project_name_only;
    let selected_sync_subdirectory = filter_config.sync_subdirectory.clone();
    let selected_exclude_attachments = filter_config.exclude_attachments;
    let selected_exclude_older_than_days = filter_config.exclude_older_than_days;
    let selected_config_sync = filter_config.config_sync.clone();
    FilterConfig::update_locked(|current| {
        // Apply only fields managed by this wizard. Root authorizations and
        // all other fields are reloaded under the lock and preserved.
        current.use_project_name_only = selected_use_project_name_only;
        current.sync_subdirectory = selected_sync_subdirectory;
        current.exclude_attachments = selected_exclude_attachments;
        current.exclude_older_than_days = selected_exclude_older_than_days;
        current.config_sync = selected_config_sync;
        current.sync_scope = sync_scope;
        Ok(())
    })
    .with_context(|| tr!("保存设置失败", "Failed to save the settings"))?;
    println!("{}", tr!("✓ 设置已保存", "✓ Settings saved").green());

    // Step 8: Optional initial sync. The configuration must already be on disk:
    // sync reads it from there, not from this wizard.
    if !skip_sync {
        let do_sync = Confirm::new(&tr!("现在同步?", "Sync now?"))
            .with_default(true)
            .with_help_message(&tr!(
                "先从远端拉取，再推送本机会话",
                "Pulls from the remote, then pushes local sessions"
            ))
            .prompt()
            .unwrap_or(false);

        if do_sync {
            println!();
            println!("{}", tr!("🔄 正在同步...", "🔄 Syncing...").cyan());

            match sync::sync_bidirectional(
                None,
                None,
                false,
                false,
                false,
                crate::VerbosityLevel::Normal,
            ) {
                Ok(()) => {
                    println!("{}", tr!("✓ 同步完成", "✓ Sync complete").green());
                }
                Err(e) => {
                    println!(
                        "{} {}",
                        tr!("⚠️  同步没有完成:", "⚠️  Sync did not finish:").yellow(),
                        e
                    );
                    println!(
                        "{}",
                        tr!(
                            "   可以稍后运行 '{} sync' 重试",
                            "   Run '{} sync' later to retry",
                            BINARY_NAME
                        )
                        .yellow()
                    );
                }
            }
        }
    }

    // Step 9: How this device keeps itself in sync
    println!();
    if let Err(error) = crate::handlers::automate::choose_sync_method() {
        println!(
            "{} {:#}",
            tr!(
                "⚠️  同步方式设置失败:",
                "⚠️  Failed to set the sync method:"
            )
            .yellow(),
            error
        );
        println!(
            "{}",
            tr!(
                "   可以稍后运行 '{BINARY_NAME} automate' 重试",
                "   Run '{BINARY_NAME} automate' later to retry"
            )
        );
    }

    println!();
    println!("{}", "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".green());
    println!("{}", tr!("🎉 设置完成", "🎉 Setup complete").green().bold());
    println!();

    println!("{}", tr!("常用命令:", "Common commands:").cyan());
    println!(
        "{}",
        tr!(
            "   {} - 双向同步",
            "   {} - pull, then push",
            format!("{BINARY_NAME} sync").bold()
        )
    );
    println!(
        "{}",
        tr!(
            "   {} - 查看状态",
            "   {} - show the status",
            format!("{BINARY_NAME} status").bold()
        )
    );
    println!(
        "{}",
        tr!(
            "   {} - 更改同步方式",
            "   {} - change the sync method",
            format!("{BINARY_NAME} automate").bold()
        )
    );
    println!();

    Ok(())
}
