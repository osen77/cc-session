//! On-demand sync: which projects this device keeps in the repository checkout.
//!
//! In a sparse checkout "not in the working tree" does not mean "not in the
//! repository". A write to a hidden path succeeds, but `git add -A` leaves it out
//! without an error, and once the checkout is widened that stale copy is what gets
//! committed over the remote history. So every code path that reads or writes
//! `projects/` must call [`ensure_projects`] first. It widens the checkout or
//! fails before anything in the repository is touched.
//!
//! The guard follows the state of the repository, not the configured mode, so a
//! hand-edited or lost config cannot disable it.

use anyhow::{bail, ensure, Context, Result};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use walkdir::WalkDir;

use super::discovery::{claude_projects_dir, extract_project_name, get_project_name_from_dir};
use super::state::SyncState;
use crate::filter::{FilterConfig, SyncScopeMode};
use crate::path_security::validate_project_component;
use crate::scm::{self, Scm, SparseCheckout};
use crate::tr;

/// Directories outside `projects/` that ccs itself reads and writes: device
/// configuration and the deletion registry. Always part of the checkout.
const BASE_DIRS: [&str; 2] = ["_configs", ".ccs"];

fn unsupported() -> String {
    tr!(
        "按需同步只支持 git 仓库；请运行 `ccs scope all`",
        "A partial scope requires a git repository; run `ccs scope all`"
    )
}

fn projects_prefix(filter: &FilterConfig) -> Result<String> {
    let prefix = filter.sync_subdirectory.trim_matches('/');
    ensure!(
        !prefix.is_empty()
            && Path::new(prefix)
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            && !prefix.starts_with('-'),
        tr!(
            "按需同步不支持这个 sync_subdirectory：{:?}",
            "A partial scope does not support this sync_subdirectory: {:?}",
            filter.sync_subdirectory
        )
    );
    Ok(prefix.to_string())
}

fn project_of<'a>(prefix: &str, path: &'a str) -> Option<&'a str> {
    path.strip_prefix(prefix)?
        .strip_prefix('/')?
        .split_once('/')
        .map(|(project, _)| project)
}

/// Those of `wanted` that are in history but not fully in the working tree.
fn hidden_projects(
    sparse: &dyn SparseCheckout,
    prefix: &str,
    wanted: &BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    Ok(sparse
        .skipped_files(prefix)?
        .iter()
        .filter_map(|path| project_of(prefix, path))
        .filter(|project| wanted.contains(*project))
        .map(str::to_string)
        .collect())
}

fn modified_in(
    sparse: &dyn SparseCheckout,
    prefix: &str,
    projects: &BTreeSet<String>,
) -> Result<Option<String>> {
    Ok(sparse
        .modified_files()?
        .into_iter()
        .find(|path| project_of(prefix, path).is_some_and(|name| projects.contains(name))))
}

/// Make sure every project in `required` is fully present in the working tree.
///
/// A full checkout is a no-op and never evaluates `required`. On error nothing
/// may be written to the repository: some content could not be fetched, or a
/// hidden file was already overwritten in the working tree.
pub(crate) fn ensure_projects(
    repo: &dyn Scm,
    repo_path: &Path,
    filter: &FilterConfig,
    required: impl FnOnce() -> Result<BTreeSet<String>>,
) -> Result<()> {
    let Some(sparse) = repo.sparse() else {
        ensure!(filter.sync_scope.mode == SyncScopeMode::All, unsupported());
        return Ok(());
    };
    if !sparse.is_enabled()? {
        return Ok(());
    }
    let prefix = projects_prefix(filter)?;
    let required = required()?;
    widen(sparse, &prefix, required).with_context(|| {
        tr!(
            "扩大同步范围失败，已停止，同步仓库没有写入任何内容",
            "Could not widen the sync scope; stopped without writing to the sync repository"
        )
    })?;
    ensure_projects_dir(repo_path, &prefix)
}

fn widen(sparse: &dyn SparseCheckout, prefix: &str, wanted: BTreeSet<String>) -> Result<()> {
    let before = sparse.list()?;
    let added: BTreeSet<String> = wanted
        .iter()
        .filter(|project| !before.contains(&format!("{prefix}/{project}")))
        .cloned()
        .collect();
    let mut dirs: Vec<String> = added.iter().map(|p| format!("{prefix}/{p}")).collect();
    dirs.extend(
        BASE_DIRS
            .iter()
            .filter(|base| !before.iter().any(|dir| dir == *base))
            .map(|base| base.to_string()),
    );
    if dirs.is_empty() {
        let hidden = hidden_projects(sparse, prefix, &wanted)?;
        ensure!(
            hidden.is_empty(),
            tr!(
                "没有完整检出：{hidden:?}",
                "Not fully checked out: {hidden:?}"
            )
        );
        return Ok(());
    }

    // git keeps such files as they are, so they would later be committed over
    // the version in history.
    if let Some(path) = modified_in(sparse, prefix, &added)? {
        bail!(tr!(
            "范围外的文件已被改动：{path}。请在同步仓库里用 `git checkout -- <文件>` 还原后重试",
            "A file outside the scope was modified: {path}. Restore it in the sync repository with `git checkout -- <file>` and try again"
        ));
    }
    sparse.add(&dirs).with_context(|| {
        tr!(
            "取不到这些项目的历史，请检查网络后重试",
            "Could not fetch the history of these projects. Check the network and try again"
        )
    })?;

    let hidden = hidden_projects(sparse, prefix, &wanted)?;
    let modified = modified_in(sparse, prefix, &added)?;
    if !hidden.is_empty() || modified.is_some() {
        // Otherwise the next run would take the incomplete checkout for granted.
        sparse.restore(&before)?;
        let paths: Vec<String> = hidden.into_iter().chain(modified).collect();
        bail!(tr!(
            "没有完整检出：{}",
            "Not fully checked out: {}",
            paths.join(&tr!("、", ", "))
        ));
    }
    Ok(())
}

/// git drops empty directories, but callers validate the projects root.
fn ensure_projects_dir(repo_path: &Path, prefix: &str) -> Result<()> {
    std::fs::create_dir_all(repo_path.join(prefix)).with_context(|| {
        tr!(
            "无法创建同步仓库的项目目录",
            "Could not create the projects directory in the sync repository"
        )
    })
}

/// Projects that exist on this device, named the way push names them.
pub(crate) fn local_projects(filter: &FilterConfig) -> Result<BTreeSet<String>> {
    let claude_dir = claude_projects_dir()?;
    if filter.external_projects_root.is_none() && !claude_dir.exists() {
        return Ok(BTreeSet::new());
    }
    let roots = crate::project_roots::enumerate(&claude_dir, &filter.root_mappings()?)?;
    let mut names = BTreeSet::new();
    if filter.use_project_name_only {
        let mut files = Vec::new();
        for root in &roots {
            // Same rule as pull's matching of remote projects to local directories.
            match get_project_name_from_dir(&root.physical_root) {
                Some(name) => {
                    names.insert(name);
                }
                None if !root.project_dir.ends_with('-') => {
                    names.insert(extract_project_name(&root.project_dir).to_string());
                }
                None => {}
            }
            files.extend(
                WalkDir::new(&root.physical_root)
                    .follow_links(false)
                    .into_iter()
                    .filter_map(|entry| entry.ok())
                    .filter(|entry| {
                        entry.file_type().is_file()
                            && entry.path().extension().is_some_and(|ext| ext == "jsonl")
                    })
                    .map(|entry| entry.into_path()),
            );
        }
        // One directory can hold sessions from several working directories, and
        // push files each session under its own.
        names.par_extend(files.par_iter().filter_map(|path| {
            crate::parser::first_entry_value(path, |entry| {
                entry
                    .cwd
                    .as_deref()
                    .and_then(crate::parser::project_name_from_cwd)
                    .map(str::to_string)
            })
            .ok()
            .flatten()
        }));
    } else {
        names.extend(roots.into_iter().map(|root| root.project_dir));
    }
    names.retain(|name| validate_project_component(name).is_ok());
    Ok(names)
}

/// Local projects plus the ones the user picked explicitly.
pub(crate) fn projects_in_scope(filter: &FilterConfig) -> Result<BTreeSet<String>> {
    let mut names = local_projects(filter)?;
    names.extend(pinned(filter));
    Ok(names)
}

fn pinned(filter: &FilterConfig) -> impl Iterator<Item = String> + '_ {
    filter
        .sync_scope
        .pinned
        .iter()
        .filter(|name| validate_project_component(name).is_ok())
        .cloned()
}

/// Whether part of the repository is hidden from the working tree.
pub(crate) fn is_partial_checkout(repo: &dyn Scm) -> Result<bool> {
    repo.sparse()
        .map_or(Ok(false), |sparse| sparse.is_enabled())
}

/// Every project in the repository with its session count, read from history so
/// that projects outside the checkout are included.
pub(crate) fn repo_projects(
    repo: &dyn Scm,
    filter: &FilterConfig,
) -> Result<BTreeMap<String, usize>> {
    let sparse = repo.sparse().with_context(unsupported)?;
    let prefix = projects_prefix(filter)?;
    let mut projects = BTreeMap::new();
    for path in sparse.committed_files(&prefix)? {
        if let Some(project) = project_of(&prefix, &path) {
            let count = projects.entry(project.to_string()).or_insert(0);
            // Nested files are subagent transcripts of a session already counted.
            let file = &path[prefix.len() + project.len() + 2..];
            if file.ends_with(".jsonl") && !file.contains('/') {
                *count += 1;
            }
        }
    }
    Ok(projects)
}

/// Shrink or widen the checkout to exactly local plus pinned projects.
///
/// Returns the projects now in scope. History is never removed.
pub(crate) fn apply_used(
    repo: &dyn Scm,
    repo_path: &Path,
    filter: &FilterConfig,
) -> Result<BTreeSet<String>> {
    let sparse = repo.sparse().with_context(unsupported)?;
    let prefix = projects_prefix(filter)?;
    ensure_clean(repo)?;
    let wanted = projects_in_scope(filter)?;
    let mut dirs = BTreeSet::from(BASE_DIRS.map(String::from));
    dirs.extend(wanted.iter().map(|name| format!("{prefix}/{name}")));
    sparse
        .set(&dirs.into_iter().collect::<Vec<_>>())
        .with_context(|| {
            tr!(
                "切换同步范围失败，请检查网络后重试",
                "Could not switch the sync scope. Check the network and try again"
            )
        })?;
    let hidden = hidden_projects(sparse, &prefix, &wanted)?;
    ensure!(
        hidden.is_empty(),
        tr!(
            "没有完整检出：{hidden:?}",
            "Not fully checked out: {hidden:?}"
        )
    );
    ensure_projects_dir(repo_path, &prefix)?;
    Ok(wanted)
}

/// Bring every project back into the working tree.
pub(crate) fn apply_all(repo: &dyn Scm) -> Result<()> {
    let Some(sparse) = repo.sparse() else {
        return Ok(());
    };
    if !sparse.is_enabled()? {
        return Ok(());
    }
    ensure_clean(repo)?;
    sparse.disable().with_context(|| {
        tr!(
            "取不到其余项目的历史，请检查网络后重试",
            "Could not fetch the history of the other projects. Check the network and try again"
        )
    })
}

fn ensure_clean(repo: &dyn Scm) -> Result<()> {
    ensure!(
        !repo.has_changes()?,
        tr!(
            "同步仓库里有未提交的改动，没有切换同步范围；请先运行 `ccs push`",
            "The sync repository has uncommitted changes, so the scope was not switched; run `ccs push` first"
        ));
    Ok(())
}

/// [`ensure_projects`] for repository files about to be deleted, given relative
/// to the projects directory. The caller must hold the repository lock.
pub(crate) fn ensure_files(
    state: &SyncState,
    filter: &FilterConfig,
    files: impl IntoIterator<Item = PathBuf>,
) -> Result<()> {
    if filter.sync_scope.mode == SyncScopeMode::All && !scm::is_repo(&state.sync_repo_path) {
        return Ok(()); // nothing can be hidden; later steps report the missing repository
    }
    let repo = scm::open(&state.sync_repo_path)?;
    ensure_projects(repo.as_ref(), &state.sync_repo_path, filter, || {
        Ok(files
            .into_iter()
            .filter_map(|file| match file.components().next() {
                Some(Component::Normal(project)) => project.to_str().map(str::to_string),
                _ => None,
            })
            .collect())
    })
}

/// Widen the checkout before `session restore` looks for missing sessions.
///
/// With a session ID the whole history is searched, so sessions of projects
/// outside the scope can be restored too. Returns whether projects outside the
/// scope remain hidden.
pub(crate) fn prepare_restore(
    state: &SyncState,
    filter: &FilterConfig,
    session_id: Option<&str>,
) -> Result<bool> {
    use super::repo_lock::{RepoLock, RepoLockOutcome};

    if !scm::is_repo(&state.sync_repo_path) {
        return Ok(false);
    }
    let repo = scm::open(&state.sync_repo_path)?;
    let unsupported = filter.sync_scope.mode == SyncScopeMode::Used && repo.sparse().is_none();
    if !unsupported && !is_partial_checkout(repo.as_ref())? {
        return Ok(false);
    }
    let _lock = match RepoLock::acquire(&state.sync_repo_path)? {
        RepoLockOutcome::Acquired(lock) => lock,
        RepoLockOutcome::Busy => bail!(tr!(
            "另一个同步正在进行，请稍后重试",
            "Another sync is in progress. Try again later"
        )),
    };
    ensure_projects(repo.as_ref(), &state.sync_repo_path, filter, || {
        let mut names = projects_in_scope(filter)?;
        if let (Some(id), Some(sparse)) = (session_id, repo.sparse()) {
            let prefix = projects_prefix(filter)?;
            names.extend(
                sparse
                    .committed_files(&prefix)?
                    .iter()
                    .filter(|path| path.ends_with(&format!("/{id}.jsonl")))
                    .filter_map(|path| project_of(&prefix, path))
                    .map(str::to_string),
            );
        }
        Ok(names)
    })?;
    is_partial_checkout(repo.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn names(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    fn used_filter() -> FilterConfig {
        let mut filter = FilterConfig::default();
        filter.sync_scope.mode = SyncScopeMode::Used;
        filter
    }

    /// A committed repository with projects `alpha` and `beta`.
    fn repo_with_projects(path: &Path) -> Box<dyn Scm> {
        let repo = scm::init(path).unwrap();
        for project in ["alpha", "beta"] {
            let dir = path.join("projects").join(project);
            fs::create_dir_all(dir.join("sub/subagents")).unwrap();
            fs::write(dir.join("one.jsonl"), "remote history\n").unwrap();
            fs::write(dir.join("sub/subagents/agent.jsonl"), "agent\n").unwrap();
        }
        repo.stage_all().unwrap();
        repo.commit("projects").unwrap();
        repo
    }

    #[test]
    fn without_the_guard_a_hidden_file_ends_up_overwritten() {
        // Documents the git behaviour this module exists for: no step fails.
        let temp = tempfile::tempdir().unwrap();
        let repo = repo_with_projects(temp.path());
        let sparse = repo.sparse().unwrap();
        sparse.set(&["projects/beta".to_string()]).unwrap();
        let hidden = temp.path().join("projects/alpha/one.jsonl");
        assert!(!hidden.exists());
        fs::create_dir_all(hidden.parent().unwrap()).unwrap();
        fs::write(&hidden, "local only\n").unwrap();

        repo.stage_all().unwrap();
        sparse.add(&["projects/alpha".to_string()]).unwrap();
        repo.stage_all().unwrap();
        repo.commit("overwritten").unwrap();
        sparse.set(&["projects/beta".to_string()]).unwrap();
        sparse.add(&["projects/alpha".to_string()]).unwrap();
        assert_eq!(fs::read_to_string(&hidden).unwrap(), "local only\n");
    }

    #[test]
    fn ensure_projects_widens_only_to_what_is_needed() {
        let temp = tempfile::tempdir().unwrap();
        let repo = repo_with_projects(temp.path());
        let sparse = repo.sparse().unwrap();
        let ensure = |projects: &[&str]| {
            ensure_projects(repo.as_ref(), temp.path(), &used_filter(), || {
                Ok(names(projects))
            })
        };

        // A full checkout needs nothing and must not be converted.
        ensure(&["beta"]).unwrap();
        assert!(!sparse.is_enabled().unwrap());

        sparse.set(&["_configs".to_string()]).unwrap();
        ensure(&[]).unwrap();
        assert!(temp.path().join("projects").is_dir());
        assert!(!temp.path().join("projects/beta").exists());
        ensure(&["beta", "brand-new"]).unwrap();
        assert!(temp.path().join("projects/beta/one.jsonl").exists());
        assert!(!temp.path().join("projects/alpha").exists());
        let list = sparse.list().unwrap();
        for dir in ["_configs", ".ccs", "projects/beta", "projects/brand-new"] {
            assert!(list.contains(&dir.to_string()), "{dir}: {list:?}");
        }
    }

    #[test]
    fn repo_projects_counts_sessions_from_history() {
        let temp = tempfile::tempdir().unwrap();
        let repo = repo_with_projects(temp.path());
        repo.sparse()
            .unwrap()
            .set(&["_configs".to_string()])
            .unwrap();
        let projects = repo_projects(repo.as_ref(), &used_filter()).unwrap();
        assert_eq!(
            projects,
            BTreeMap::from([("alpha".to_string(), 1), ("beta".to_string(), 1)])
        );
        let empty = tempfile::tempdir().unwrap();
        let repo = scm::init(empty.path()).unwrap();
        assert!(repo_projects(repo.as_ref(), &used_filter())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn mercurial_is_refused_instead_of_syncing_everything() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join(".hg")).unwrap();
        let repo = scm::open(temp.path()).unwrap();
        let run = |filter: &FilterConfig| {
            ensure_projects(repo.as_ref(), temp.path(), filter, || {
                panic!("must not look at projects")
            })
        };
        run(&FilterConfig::default()).unwrap();
        let error = run(&used_filter()).unwrap_err();
        assert!(error.to_string().contains("git"), "{error}");
        assert!(apply_used(repo.as_ref(), temp.path(), &used_filter()).is_err());
    }
}
