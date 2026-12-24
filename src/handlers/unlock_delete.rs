//! CLI handler for `ccs unlock-delete`.

use crate::sync::delete_unlock;
use crate::tr;
use anyhow::Result;
use colored::Colorize;

/// Handle `ccs unlock-delete`.
/// `off` and `status` take priority over opening a window.
pub fn handle_unlock_delete(minutes: u64, off: bool, status: bool) -> Result<()> {
    if off {
        delete_unlock::disable()?;
        println!(
            "{}",
            tr!(
                "{} 已关闭删除放行，恢复保护。",
                "{} Deletions are protected again.",
                "✓".green()
            )
        );
        return Ok(());
    }

    if status {
        match delete_unlock::status()? {
            Some(secs) => println!(
                "{}",
                tr!(
                    "{} 删除放行中，剩余约 {} 分钟。",
                    "{} Deletions are allowed for about {} more minute(s).",
                    "🔓".yellow(),
                    secs / 60
                )
            ),
            None => println!(
                "{}",
                tr!(
                    "{} 保护中，删除不会同步到云端。",
                    "{} Protected: deletions are not synced to the cloud.",
                    "🔒".green()
                )
            ),
        }
        return Ok(());
    }

    if minutes == 0 {
        anyhow::bail!(tr!(
            "时长至少 1 分钟；要关闭请用 `ccs unlock-delete --off`",
            "Duration must be at least 1 minute; to close the window use `ccs unlock-delete --off`"
        ));
    }

    let expires_at = delete_unlock::unlock(minutes)?;
    let expire_local = chrono::DateTime::from_timestamp(expires_at as i64, 0)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "?".to_string());

    println!(
        "{}",
        tr!(
            "{} 已允许同步删除 {} 分钟（{} 到期）。",
            "{} Deletions are allowed for {} minute(s) (until {}).",
            "🔓".yellow(),
            minutes,
            expire_local
        )
    );
    println!("{}", tr!("  {} 期间推送（含自动同步）会把本机已删除的会话从云端一并删除，请谨慎。", "  {} Until then, pushes (including automatic ones) also delete locally removed sessions from the cloud.",
        "⚠".yellow()
    ));
    Ok(())
}
