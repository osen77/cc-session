//! `ccs scope`: choose which projects this device keeps in sync.

use anyhow::{bail, ensure, Result};
use colored::Colorize;
use inquire::{InquireError, MultiSelect, Select};
use std::collections::{BTreeMap, BTreeSet};

use crate::filter::{FilterConfig, SyncScopeMode, SyncScopeSettings};
use crate::scm::{self, Scm};
use crate::sync::repo_lock::{RepoLock, RepoLockOutcome};
use crate::sync::{scope, SyncState};
use crate::tr;
use crate::BINARY_NAME;

/// Choice between a full and an on-demand checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ModeChoice(SyncScopeMode);

impl std::fmt::Display for ModeChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&match self.0 {
            SyncScopeMode::All => tr!("全部项目", "All projects"),
            SyncScopeMode::Used => tr!(
                "只同步用到的 - 本机已有的项目，加上你勾选的",
                "Only projects in use - those on this device, plus the ones you tick"
            ),
        })
    }
}

/// Ask for the sync mode. Returns `None` when the user cancels.
pub(crate) fn prompt_mode(current: SyncScopeMode) -> Result<Option<SyncScopeMode>> {
    let choices = vec![
        ModeChoice(SyncScopeMode::All),
        ModeChoice(SyncScopeMode::Used),
    ];
    let cursor = usize::from(current == SyncScopeMode::Used);
    let answer = Select::new(&tr!("同步范围:", "Sync scope:"), choices)
        .with_starting_cursor(cursor)
        .prompt();
    Ok(unless_cancelled(answer)?.map(|choice| choice.0))
}

fn unless_cancelled<T>(answer: Result<T, InquireError>) -> Result<Option<T>> {
    match answer {
        Ok(value) => Ok(Some(value)),
        Err(InquireError::OperationCanceled | InquireError::OperationInterrupted) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

struct ProjectChoice {
    name: String,
    sessions: usize,
    local: bool,
}

impl std::fmt::Display for ProjectChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            tr!("{}  {} 个会话", "{}  {} sessions", self.name, self.sessions)
        )?;
        if self.local {
            f.write_str(&tr!(
                "  本机已有，始终包含",
                "  on this device, always included"
            ))?;
        }
        Ok(())
    }
}

/// Let the user tick extra projects. Returns `None` when the user cancels.
pub(crate) fn prompt_pinned(
    projects: &BTreeMap<String, usize>,
    local: &BTreeSet<String>,
    pinned: &[String],
) -> Result<Option<Vec<String>>> {
    if projects.keys().all(|name| local.contains(name)) {
        return Ok(Some(pinned.to_vec()));
    }
    let choices: Vec<ProjectChoice> = projects
        .iter()
        .map(|(name, sessions)| ProjectChoice {
            name: name.clone(),
            sessions: *sessions,
            local: local.contains(name),
        })
        .collect();
    let ticked: Vec<usize> = choices
        .iter()
        .enumerate()
        .filter(|(_, choice)| choice.local || pinned.contains(&choice.name))
        .map(|(index, _)| index)
        .collect();
    let answer = MultiSelect::new(
        &tr!("还要同步哪些项目:", "Other projects to sync:"),
        choices,
    )
    .with_default(&ticked)
    .with_page_size(15)
    .with_help_message(&tr!(
        "空格勾选，回车确认，输入文字筛选",
        "Space to tick, Enter to confirm, type to filter"
    ))
    .prompt();
    Ok(unless_cancelled(answer)?.map(|chosen| {
        chosen
            .into_iter()
            .filter(|choice| !choice.local || pinned.contains(&choice.name))
            .map(|choice| choice.name)
            .collect()
    }))
}

/// `ccs scope`: interactive on a terminal, otherwise the same as `--show`.
pub fn handle_scope(show_only: bool) -> Result<()> {
    let state = SyncState::load()?;
    let filter = FilterConfig::load()?;
    let repo = scm::open(&state.sync_repo_path)?;
    if show_only || !crate::interactive_conflict::is_interactive() {
        return show(repo.as_ref(), &filter);
    }

    let Some(mode) = prompt_mode(filter.sync_scope.mode)? else {
        return cancelled();
    };
    if mode == SyncScopeMode::All {
        return use_all();
    }
    let projects = scope::repo_projects(repo.as_ref(), &filter)?;
    let local = scope::local_projects(&filter)?;
    match prompt_pinned(&projects, &local, &filter.sync_scope.pinned)? {
        Some(pinned) => apply_used(pinned),
        None => cancelled(),
    }
}

fn cancelled() -> Result<()> {
    println!(
        "{}",
        tr!(
            "已取消，同步范围没有变化。",
            "Cancelled. The sync scope is unchanged."
        )
        .yellow()
    );
    Ok(())
}

/// `ccs scope all`
pub fn use_all() -> Result<()> {
    let state = SyncState::load()?;
    let _lock = lock(&state)?;
    let repo = scm::open(&state.sync_repo_path)?;
    if scope::is_partial_checkout(repo.as_ref())? {
        println!(
            "{}",
            tr!("正在取回其余项目…", "Fetching the other projects…")
        );
    }
    scope::apply_all(repo.as_ref())?;
    FilterConfig::update_locked(|config| {
        config.sync_scope.mode = SyncScopeMode::All;
        Ok(())
    })?;
    println!(
        "{}",
        tr!(
            "{} 同步范围：全部项目",
            "{} Sync scope: all projects",
            "✓".green()
        )
    );
    Ok(())
}

/// `ccs scope used [--add …] [--remove …]`
pub fn use_used(add: &[String], remove: &[String]) -> Result<()> {
    let state = SyncState::load()?;
    let filter = FilterConfig::load()?;
    let repo = scm::open(&state.sync_repo_path)?;
    let projects = scope::repo_projects(repo.as_ref(), &filter)?;
    let local = scope::local_projects(&filter)?;
    let pinned = edit_pinned(&filter.sync_scope.pinned, add, remove, |name| {
        projects.contains_key(name) || local.contains(name)
    })?;
    for name in remove.iter().filter(|name| local.contains(name.trim())) {
        println!(
            "{}",
            tr!(
                "{} 本机已有 {}，仍会同步",
                "{} {} is on this device and will still be synced",
                "!".yellow(),
                name.trim()
            )
        );
    }
    apply_used(pinned)
}

fn edit_pinned(
    pinned: &[String],
    add: &[String],
    remove: &[String],
    known: impl Fn(&str) -> bool,
) -> Result<Vec<String>> {
    fn names(list: &[String]) -> BTreeSet<&str> {
        list.iter()
            .map(|name| name.trim())
            .filter(|name| !name.is_empty())
            .collect()
    }
    let (add, remove) = (names(add), names(remove));
    let unknown: Vec<&str> = add.iter().copied().filter(|name| !known(name)).collect();
    ensure!(
        unknown.is_empty(),
        tr!(
            "仓库里没有这些项目：{}。刚在别的设备上新建的，先运行 `{BINARY_NAME} pull`",
            "Not in the repository: {}. If just created on another device, run `{BINARY_NAME} pull` first",
            unknown.join(&tr!("、", ", "))
        ));
    let missing: Vec<&str> = remove
        .iter()
        .copied()
        .filter(|name| !known(name) && !pinned.iter().any(|pin| pin == name))
        .collect();
    ensure!(
        missing.is_empty(),
        tr!(
            "没有加入过这些项目：{}",
            "These projects were never added: {}",
            missing.join(&tr!("、", ", "))
        )
    );
    let mut result: BTreeSet<&str> = pinned.iter().map(String::as_str).collect();
    result.extend(add);
    result.retain(|name| !remove.contains(name));
    Ok(result.into_iter().map(str::to_string).collect())
}

fn lock(state: &SyncState) -> Result<RepoLock> {
    match RepoLock::acquire(&state.sync_repo_path)? {
        RepoLockOutcome::Acquired(lock) => Ok(lock),
        RepoLockOutcome::Busy => bail!(tr!(
            "另一个同步正在进行，请稍后重试",
            "Another sync is in progress. Try again later"
        )),
    }
}

/// Switch the repository first, then save: if saving fails, sync still follows
/// the actual checkout.
fn apply_used(pinned: Vec<String>) -> Result<()> {
    let state = SyncState::load()?;
    let _lock = lock(&state)?;
    let repo = scm::open(&state.sync_repo_path)?;
    let mut filter = FilterConfig::load()?;
    filter.sync_scope = SyncScopeSettings {
        mode: SyncScopeMode::Used,
        pinned,
    };
    let was_full = !scope::is_partial_checkout(repo.as_ref())?;
    let in_scope = scope::apply_used(repo.as_ref(), &state.sync_repo_path, &filter)?;
    let settings = filter.sync_scope.clone();
    FilterConfig::update_locked(|config| {
        config.sync_scope = settings;
        Ok(())
    })?;

    println!(
        "{}",
        tr!(
            "{} 同步范围：只同步用到的，共 {} 个项目",
            "{} Sync scope: only projects in use, {} in total",
            "✓".green(),
            in_scope.len()
        )
    );
    if was_full
        && !repo
            .sparse()
            .is_some_and(|sparse| sparse.is_partial_clone())
    {
        println!(
            "{}",
            tr!(
                "  已下载的历史仍占用磁盘，重新克隆仓库才能释放",
                "  History already downloaded still takes up disk space; clone the repository again to free it"
            )
        );
    }
    Ok(())
}

fn show(repo: &dyn Scm, filter: &FilterConfig) -> Result<()> {
    if repo.sparse().is_none() {
        println!(
            "{}",
            tr!(
                "同步范围：全部项目（这个仓库不是 git，不支持按需同步）",
                "Sync scope: all projects (this repository is not git, so a partial scope is not supported)"
            )
        );
        return Ok(());
    }
    let projects = scope::repo_projects(repo, filter)?;
    let sessions: usize = projects.values().sum();
    let partial = scope::is_partial_checkout(repo)?;
    if filter.sync_scope.mode == SyncScopeMode::All {
        println!(
            "{}",
            tr!(
                "同步范围：全部项目（{} 个项目，{sessions} 个会话）",
                "Sync scope: all projects ({} projects, {sessions} sessions)",
                projects.len()
            )
        );
        if partial {
            println!(
                "{}",
                tr!(
                    "仓库目前只检出了一部分，运行 `{BINARY_NAME} scope all` 取回其余项目",
                    "Only part of the repository is checked out. Run `{BINARY_NAME} scope all` to fetch the other projects"
                )
            );
        }
        return Ok(());
    }

    let local = scope::local_projects(filter)?;
    let in_scope = scope::projects_in_scope(filter)?;
    println!(
        "{}",
        tr!(
            "同步范围：只同步用到的（{} 个项目，仓库共 {} 个）",
            "Sync scope: only projects in use ({} of {} in the repository)",
            in_scope.len(),
            projects.len()
        )
    );
    if !partial {
        println!(
            "{}",
            tr!(
                "仓库目前是全量检出，运行 `{BINARY_NAME} scope used` 生效",
                "The repository is fully checked out. Run `{BINARY_NAME} scope used` to apply this scope"
            )
        );
    }
    for name in &in_scope {
        let count = match projects.get(name) {
            Some(count) => tr!("{count} 个会话", "{count} sessions"),
            None => tr!("仓库里还没有", "not in the repository yet"),
        };
        let origin = if local.contains(name) {
            tr!("本机已有", "on this device")
        } else {
            tr!("已加入", "added")
        };
        println!("  {name}  {count}  {origin}");
    }
    let outside: Vec<String> = projects
        .iter()
        .filter(|(name, _)| !in_scope.contains(*name))
        .map(|(name, count)| format!("{name} ({count})"))
        .collect();
    if !outside.is_empty() {
        println!(
            "{}",
            tr!(
                "未同步：{}",
                "Not synced: {}",
                outside.join(&tr!("、", ", "))
            )
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn edit_pinned_adds_removes_and_deduplicates() {
        let known = |name: &str| ["a", "b", "c"].contains(&name);
        assert_eq!(
            edit_pinned(
                &list(&["a", "b"]),
                &list(&["c ", "a", ""]),
                &list(&["b"]),
                known
            )
            .unwrap(),
            list(&["a", "c"])
        );
        // A pinned project that has since left the repository can still be removed.
        assert!(edit_pinned(&list(&["gone"]), &[], &list(&["gone"]), known)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn edit_pinned_rejects_unknown_names() {
        let known = |name: &str| name == "a";
        assert!(edit_pinned(&[], &list(&["typo"]), &[], known).is_err());
        assert!(edit_pinned(&[], &[], &list(&["typo"]), known).is_err());
    }
}
