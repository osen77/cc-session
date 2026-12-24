//! `ccs automate`: choose how this device keeps itself in sync.
//!
//! Claude Code hooks cover both directions, so `claude` is started as usual. The older
//! `claude-sync` wrapper remains available through `ccs wrapper` but is never required.

use anyhow::Result;
use colored::Colorize;
use inquire::validator::Validation;
use inquire::{InquireError, Select, Text};

use crate::tr;
use crate::BINARY_NAME;

use super::hooks::{
    are_hooks_installed, handle_hooks_install, handle_hooks_runtime, handle_hooks_uninstall,
    runtime_hooks_enabled,
};
use super::schedule::{self, ScheduleRule};
use super::wrapper::{handle_wrapper_uninstall, is_wrapper_installed};

const DEFAULT_PUSH_TIME: &str = "12:00";

/// How a device is kept in sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncMethod {
    Hooks,
    Scheduled,
    Manual,
}

impl std::fmt::Display for SyncMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&match self {
            Self::Hooks => tr!(
                "跟随 Claude Code（推荐）- 打开时拉取，每轮对话后推送",
                "With Claude Code (recommended) - pull on start, push after each turn"
            ),
            Self::Scheduled => tr!(
                "每天定时推送 - 拉取需手动运行",
                "Daily scheduled push - pull by hand"
            ),
            Self::Manual => tr!("手动同步", "By hand"),
        })
    }
}

impl SyncMethod {
    /// Methods this platform offers; system scheduling exists only on macOS.
    fn available() -> Vec<Self> {
        if cfg!(target_os = "macos") {
            vec![Self::Hooks, Self::Scheduled, Self::Manual]
        } else {
            vec![Self::Hooks, Self::Manual]
        }
    }
}

/// Without a terminal hooks are installed, as they need no further answers.
pub fn handle_automate_setup() -> Result<()> {
    if !crate::interactive_conflict::is_interactive() {
        return use_hooks();
    }
    if !choose_sync_method()? {
        println!(
            "{}",
            tr!(
                "已取消，同步方式没有变化。",
                "Cancelled; the sync method is unchanged."
            )
            .yellow()
        );
    }
    Ok(())
}

/// Ask for the sync method and apply it. Returns `false` when the user cancels.
pub(crate) fn choose_sync_method() -> Result<bool> {
    let methods = SyncMethod::available();
    let Some(method) = unless_cancelled(
        Select::new(&tr!("同步方式:", "Sync method:"), methods)
            .with_help_message(&tr!(
                "方向键移动，回车选择",
                "↑↓ to move, enter to select, type to filter"
            ))
            .prompt(),
    )?
    else {
        return Ok(false);
    };
    println!();
    match method {
        SyncMethod::Hooks => use_hooks()?,
        SyncMethod::Scheduled => {
            let answer = Text::new(&tr!("每天几点推送:", "Push every day at:"))
                .with_default(DEFAULT_PUSH_TIME)
                .with_validator(|time: &str| {
                    Ok(match ScheduleRule::parse(Some(time.trim()), None) {
                        Ok(_) => Validation::Valid,
                        Err(_) => Validation::Invalid(
                            tr!(
                                "请输入 24 小时制时间，例如 09:30",
                                "Enter a 24-hour time, e.g. 09:30"
                            )
                            .into(),
                        ),
                    })
                })
                .prompt();
            let Some(time) = unless_cancelled(answer)? else {
                return Ok(false);
            };
            // Schedule first: if it fails, the hooks that work now stay in place.
            schedule::set(Some(time.trim()), None)?;
            schedule::enable()?;
            handle_hooks_uninstall()?;
            println!(
                "{}",
                tr!(
                    "{} 每天 {} 自动推送",
                    "{} Pushes every day at {}",
                    "✓".green(),
                    time.trim()
                )
            );
            println!(
                "{}",
                tr!(
                    "  拉取其他设备的更新：{BINARY_NAME} pull",
                    "  To get updates from other devices: {BINARY_NAME} pull"
                )
            );
        }
        SyncMethod::Manual => {
            handle_hooks_uninstall()?;
            stop_schedule()?;
            println!(
                "{}",
                tr!(
                    "{} 已关闭自动同步，需要时运行 {BINARY_NAME} sync",
                    "{} Automatic sync is off; run {BINARY_NAME} sync when needed",
                    "✓".green()
                )
            );
        }
    }
    mention_wrapper()?;
    Ok(true)
}

fn unless_cancelled<T>(answer: Result<T, InquireError>) -> Result<Option<T>> {
    match answer {
        Ok(value) => Ok(Some(value)),
        Err(InquireError::OperationCanceled | InquireError::OperationInterrupted) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn use_hooks() -> Result<()> {
    handle_hooks_install()?;
    // Installed hooks do nothing while an earlier `hooks disable` is in effect.
    if !runtime_hooks_enabled() {
        handle_hooks_runtime(Some(true))?;
    }
    println!(
        "{}",
        tr!(
            "{} 自动同步已启用，照常用 claude 启动即可",
            "{} Automatic sync is on; start claude as usual",
            "✓".green()
        )
    );
    Ok(())
}

fn stop_schedule() -> Result<()> {
    if schedule::current()?.is_some_and(|config| config.enabled) {
        schedule::disable()?;
        println!(
            "{}",
            tr!("{} 已关闭定时推送", "{} Scheduled push is off", "✓".green())
        );
    }
    Ok(())
}

/// An alias may still point at the wrapper, so it is never removed unasked.
fn mention_wrapper() -> Result<()> {
    if is_wrapper_installed()? {
        println!("{}", tr!("  不再需要 claude-sync：先去掉指向它的别名，再运行 {BINARY_NAME} wrapper uninstall", "  claude-sync is no longer needed: remove any alias to it, then run {BINARY_NAME} wrapper uninstall"
        ));
    }
    Ok(())
}

/// Show automation configuration status
pub fn handle_automate_status() -> Result<()> {
    let hooks = match (are_hooks_installed()?, runtime_hooks_enabled()) {
        (true, true) => tr!("已启用", "on").green(),
        (true, false) => tr!(
            "已暂停，运行 {BINARY_NAME} hooks enable 恢复",
            "paused; run {BINARY_NAME} hooks enable to resume"
        )
        .yellow(),
        (false, _) => tr!(
            "未安装，或与当前版本不一致",
            "not installed, or out of date"
        )
        .dimmed(),
    };
    println!(
        "{}",
        tr!("跟随 Claude Code：{hooks}", "With Claude Code: {hooks}")
    );
    if cfg!(target_os = "macos") {
        let schedule = match schedule::current()? {
            Some(config) if config.enabled => config.rule.to_string().green(),
            _ => tr!("未启用", "off").dimmed(),
        };
        println!(
            "{}",
            tr!("定时推送：{schedule}", "Scheduled push: {schedule}")
        );
    }
    mention_wrapper()?;
    println!(
        "{}",
        tr!(
            "更改同步方式：{BINARY_NAME} automate",
            "Change the sync method: {BINARY_NAME} automate"
        )
    );
    Ok(())
}

/// Remove all automation configuration
pub fn handle_automate_uninstall() -> Result<()> {
    handle_hooks_uninstall()?;
    stop_schedule()?;
    if is_wrapper_installed()? {
        handle_wrapper_uninstall()?;
    }
    println!(
        "{}",
        tr!("✓ 已移除自动同步", "✓ Automatic sync removed").green()
    );
    Ok(())
}
