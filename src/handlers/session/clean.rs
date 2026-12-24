//! `ccs session clean`: move throwaway sessions into the recycle store.

use super::*;
use crate::nav_select::truncate_to_width;
use crate::session_cleanup::{
    categorize, format_bytes, group, protection, CleanupCategory, CleanupGroup, Offered,
    Protection, SessionFacts, SHORT_SCRIPT_RECORDS,
};
use crate::session_maintenance::classifier::{is_temporary_cwd, temporary_roots};
use crate::session_maintenance::recycle::{clean_session, reconcile_pending, MutationAccess};
use crate::session_maintenance::sidecar;
use crate::session_maintenance::state::MaintenanceState;
use crate::sync::repo_lock::{RepoLock, RepoLockOutcome};
use chrono::{DateTime, Utc};
use inquire::MultiSelect;
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::fmt;

/// Groups printed per category before the rest is summed up.
const PREVIEW_GROUPS: usize = 8;
const PROJECT_WIDTH: usize = 28;
const SAMPLE_WIDTH: usize = 36;

/// Options of `ccs session clean`.
#[derive(Debug, Clone, Default)]
pub struct CleanOptions {
    /// Clean exactly these sessions instead of what the rules find.
    pub sessions: Vec<String>,
    pub project: Option<String>,
    pub dry_run: bool,
    pub yes: bool,
    pub remote: bool,
    pub json: bool,
}

/// One local session file with the path the maintenance state knows it by.
#[derive(Debug, Clone)]
struct LocalSession {
    summary: SessionSummary,
    source: SessionSource,
    /// Path below the logical source root, also when the project is stored elsewhere.
    relative: PathBuf,
    fingerprint: String,
    modified: Option<DateTime<Utc>>,
}

/// One session offered for cleaning.
struct Candidate {
    session: LocalSession,
    offered: Offered,
}

struct Plan {
    candidates: Vec<Candidate>,
    groups: Vec<CleanupGroup>,
    protected: BTreeMap<Protection, usize>,
}

impl Plan {
    fn selection(&self, groups: &[usize]) -> Vec<usize> {
        groups
            .iter()
            .flat_map(|index| self.groups[*index].members.iter().copied())
            .collect()
    }

    fn default_groups(&self) -> Vec<usize> {
        (0..self.groups.len())
            .filter(|index| self.groups[*index].category.selected_by_default())
            .collect()
    }

    fn bytes(&self, members: &[usize]) -> u64 {
        members
            .iter()
            .map(|index| self.candidates[*index].offered.bytes)
            .sum()
    }
}

#[derive(Debug, Default)]
struct CleanOutcome {
    cleaned: usize,
    bytes: u64,
    remote_deleted: usize,
    failed: Vec<(String, String)>,
}

/// Read the inventory a scan just refreshed. Unlike scan summaries it also covers
/// sessions without messages, which listings leave out.
fn local_sessions(
    source: SessionSourceFilter,
    roots: &SessionRoots,
    config_dir: &Path,
) -> Result<Vec<LocalSession>> {
    let status = SessionIndexCache::load_with_status(config_dir);
    if let Some(warning) = status.warning {
        bail!(tr!(
            "会话索引不可用，无法识别可清理的会话：{warning}",
            "The session index is unavailable, so sessions to clean cannot be identified: {warning}"
        ));
    }
    let mut claude_projects: HashMap<PathBuf, String> = HashMap::new();
    if source.includes_claude() && roots.claude_projects.exists() {
        let mappings = StateStore::from_config_dir(config_dir)
            .filter_config()?
            .root_mappings()?;
        for project in crate::project_roots::enumerate(&roots.claude_projects, &mappings)? {
            claude_projects.insert(
                fs::canonicalize(project.physical_root)?,
                project.project_dir,
            );
        }
    }

    let mut sessions = Vec::new();
    for (key, entry) in &status.cache.entries {
        let Ok(session_source) = SessionSource::try_from(entry.source.as_str()) else {
            continue;
        };
        if !source.includes(session_source) {
            continue;
        }
        let path = PathBuf::from(key);
        let relative = match session_source {
            SessionSource::Claude => {
                // Subagent transcripts belong to the session named in their path or
                // content; only `<project>/<session_id>.jsonl` is a session of its own.
                let project = path.parent().and_then(|parent| claude_projects.get(parent));
                let (Some(project), Some(name)) = (project, path.file_name()) else {
                    continue;
                };
                if path.file_stem().and_then(|stem| stem.to_str()) != Some(&entry.session_id) {
                    continue;
                }
                Path::new(project).join(name)
            }
            SessionSource::Codex | SessionSource::Omp => {
                let root = match session_source {
                    SessionSource::Codex => &roots.codex_sessions,
                    _ => &roots.omp_sessions,
                };
                match safe_relative_path_within_root(root, &path) {
                    Ok(relative) => relative,
                    Err(_) => continue,
                }
            }
            // Read-only, and never part of the index anyway.
            SessionSource::Agy => continue,
        };
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        let modified = metadata.modified().ok().map(DateTime::<Utc>::from);
        let Some(summary) = status.cache.lookup_with_fingerprint(
            key,
            &path,
            entry.file_size,
            entry.mtime_secs,
            &entry.content_fingerprint,
        ) else {
            continue;
        };
        sessions.push(LocalSession {
            summary,
            source: session_source,
            relative,
            fingerprint: entry.content_fingerprint.clone(),
            modified,
        });
    }
    sessions.sort_by(|left, right| left.relative.cmp(&right.relative));
    Ok(sessions)
}

/// How a session was started and how many conversation records it has, reading only as
/// far as needed to tell a short script run from anything else.
fn launch_facts(path: &Path) -> Result<(Option<String>, usize)> {
    let mut entrypoint: Option<String> = None;
    let mut records = 0;
    crate::parser::first_entry_value(path, |entry| {
        if entrypoint.is_none() {
            entrypoint = entry
                .extra
                .get("entrypoint")
                .and_then(|value| value.as_str())
                .map(str::to_string);
        }
        if matches!(entry.entry_type.as_str(), "user" | "assistant") {
            records += 1;
        }
        let script = entrypoint
            .as_deref()
            .is_none_or(|entrypoint| entrypoint.starts_with("sdk"));
        let settled = records > SHORT_SCRIPT_RECORDS || (records > 0 && !script);
        settled.then_some(())
    })?;
    Ok((entrypoint, records))
}

/// Whether a working directory is gone. Paths on a volume that is not mounted do not
/// count: the project is only out of reach.
fn cwd_is_missing(cwd: &str) -> bool {
    let path = Path::new(cwd);
    if !path.is_absolute() {
        return false;
    }
    let mut components = path.components().skip(1);
    if components.next().map(|part| part.as_os_str()) == Some("Volumes".as_ref()) {
        if let Some(volume) = components.next() {
            if !Path::new("/Volumes").join(volume).exists() {
                return false;
            }
        }
    }
    matches!(fs::metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

/// Collect the facts, apply the rules and group what may be cleaned.
fn build_plan(
    sessions: Vec<LocalSession>,
    state: &MaintenanceState,
    project_filter: Option<&str>,
    named: &[String],
    current_session: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Plan> {
    // Project and ID counts need every session, also those `-p` leaves out.
    let mut project_sizes: HashMap<String, usize> = HashMap::new();
    let mut ids: HashMap<(SessionSource, String), usize> = HashMap::new();
    for session in &sessions {
        *project_sizes
            .entry(session.summary.project_name.clone())
            .or_default() += 1;
        *ids.entry((session.source, session.summary.session_id.clone()))
            .or_default() += 1;
    }
    let sessions: Vec<LocalSession> = sessions
        .into_iter()
        .filter(|session| {
            project_filter
                .is_none_or(|name| project_name_matches(&session.summary.project_name, name))
                && (named.is_empty() || named.contains(&session.summary.session_id))
        })
        .collect();
    let unknown: Vec<&str> = named
        .iter()
        .filter(|id| {
            !sessions
                .iter()
                .any(|session| session.summary.session_id == **id)
        })
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        bail!(tr!(
            "找不到这些会话（需要完整 ID），未清理任何会话：{}",
            "These sessions were not found (full IDs are required); nothing was cleaned: {}",
            unknown.join(&tr!("、", ", "))
        ));
    }
    let temporary = temporary_roots();
    let missing: HashMap<String, bool> = sessions
        .iter()
        .filter_map(|session| session.summary.cwd.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .map(|cwd| {
            let missing = cwd_is_missing(&cwd);
            (cwd, missing)
        })
        .collect();

    let assessed = sessions
        .into_par_iter()
        .map(|session| {
            let summary = &session.summary;
            let entry = summary
                .identity()
                .ok()
                .and_then(|identity| maintenance_state_for(state, &identity));
            let (entrypoint, records) = if session.source == SessionSource::Claude {
                launch_facts(&summary.file_path)?
            } else {
                (None, summary.message_count)
            };
            let spoken = summary
                .last_activity
                .as_deref()
                .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
                .map(|time| time.with_timezone(&Utc));
            let mut facts = SessionFacts {
                user_messages: summary.user_message_count,
                assistant_messages: summary.assistant_message_count,
                records,
                entrypoint,
                temporary_cwd: is_temporary_cwd(summary.cwd.as_deref().map(Path::new), &temporary),
                cwd_missing: summary.cwd.as_ref().is_some_and(|cwd| missing[cwd]),
                project_sessions: project_sizes[&summary.project_name],
                last_active: spoken.max(session.modified),
                // Naming a session is a clearer statement than the title it carries.
                custom_title: summary.has_custom_title && named.is_empty(),
                keep: entry.is_some_and(|entry| entry.keep),
                current: current_session == Some(summary.session_id.as_str()),
                recycled: entry.is_some_and(|entry| entry.lifecycle == LifecycleState::Recycled),
                duplicate: ids[&(session.source, summary.session_id.clone())] > 1,
            };
            let category = if named.is_empty() {
                categorize(&facts)
            } else {
                Some(CleanupCategory::Named)
            };
            let Some(category) = category else {
                return Ok(None);
            };
            if let Some(reason) = protection(&facts, now) {
                return Ok(Some(Err(reason)));
            }
            let mut bytes = summary.file_size;
            let directory = match summary.file_path.parent() {
                Some(project) if session.source == SessionSource::Claude => {
                    sidecar::existing_directory(project, Path::new(&summary.session_id))?
                }
                _ => None,
            };
            if let Some(directory) = directory {
                let stats = sidecar::tree_stats(&directory)?;
                bytes = bytes.saturating_add(stats.bytes);
                // A subagent may still be writing although the main file is quiet.
                facts.last_active = facts
                    .last_active
                    .max(stats.newest.map(DateTime::<Utc>::from));
                if let Some(reason) = protection(&facts, now) {
                    return Ok(Some(Err(reason)));
                }
            }
            let first_prompt = Some(summary.classification_title().trim())
                .filter(|title| !title.is_empty() && *title != "(No title)")
                .map(|title| title.split_whitespace().collect::<Vec<_>>().join(" "));
            let offered = Offered {
                category,
                project: summary.project_name.clone(),
                bytes,
                // Shown to the user, so prefer the conversation over the file date.
                last_active: spoken.or(facts.last_active),
                first_prompt,
            };
            Ok(Some(Ok(Candidate { session, offered })))
        })
        .collect::<Result<Vec<Option<Result<Candidate, Protection>>>>>()?;

    let mut candidates = Vec::new();
    let mut protected = BTreeMap::new();
    for item in assessed.into_iter().flatten() {
        match item {
            Ok(candidate) => candidates.push(candidate),
            Err(reason) => *protected.entry(reason).or_default() += 1,
        }
    }
    let offered: Vec<Offered> = candidates.iter().map(|c| c.offered.clone()).collect();
    Ok(Plan {
        groups: group(&offered),
        candidates,
        protected,
    })
}

/// A row of the selection menu.
struct GroupRow<'a> {
    index: usize,
    group: &'a CleanupGroup,
}

impl fmt::Display for GroupRow<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}  {}",
            self.group.category.text(),
            describe(self.group)
        )
    }
}

fn describe(group: &CleanupGroup) -> String {
    let last = group
        .last_active
        .map(|time| format_compact_relative_time(&time.to_rfc3339()))
        .unwrap_or_else(|| "?".to_string());
    let mut text = tr!(
        "{}  {} 个  {}  {}",
        "{}  {} sessions  {}  {}",
        truncate_to_width(&group.project, PROJECT_WIDTH),
        group.members.len(),
        format_bytes(group.bytes),
        last
    );
    if let Some(sample) = &group.sample {
        text.push_str(&format!("  “{}”", truncate_to_width(sample, SAMPLE_WIDTH)));
    }
    text
}

fn print_preview(plan: &Plan) {
    let mut start = 0;
    while start < plan.groups.len() {
        let category = plan.groups[start].category;
        let end = start
            + plan.groups[start..]
                .iter()
                .take_while(|group| group.category == category)
                .count();
        let groups = &plan.groups[start..end];
        let (sessions, bytes) = totals(groups);
        println!(
            "{}",
            tr!(
                "{} {}  {} 个  {}",
                "{} {}  {} sessions  {}",
                if category.selected_by_default() {
                    "[x]"
                } else {
                    "[ ]"
                },
                category.text().bold(),
                sessions,
                format_bytes(bytes)
            )
        );
        for group in groups.iter().take(PREVIEW_GROUPS) {
            println!("      {}", describe(group));
        }
        if groups.len() > PREVIEW_GROUPS {
            let (sessions, bytes) = totals(&groups[PREVIEW_GROUPS..]);
            println!(
                "{}",
                tr!(
                    "      另有 {} 个项目  {} 个  {}",
                    "      {} more projects  {} sessions  {}",
                    groups.len() - PREVIEW_GROUPS,
                    sessions,
                    format_bytes(bytes)
                )
            );
        }
        start = end;
    }
    let selected = plan.selection(&plan.default_groups());
    println!();
    println!(
        "{}",
        tr!(
            "默认清理 [x]：{} 个会话，{}",
            "Cleaned by default [x]: {} sessions, {}",
            selected.len(),
            format_bytes(plan.bytes(&selected))
        )
    );
    print_protected(plan);
}

fn print_protected(plan: &Plan) {
    if !plan.protected.is_empty() {
        let reasons: Vec<String> = plan
            .protected
            .iter()
            .map(|(reason, count)| format!("{} {count}", reason.text()))
            .collect();
        println!(
            "{}",
            tr!(
                "符合条件但受保护：{}",
                "Matching but protected: {}",
                reasons.join(&tr!("，", ", "))
            )
        );
    }
}

fn totals(groups: &[CleanupGroup]) -> (usize, u64) {
    (
        groups.iter().map(|group| group.members.len()).sum(),
        groups.iter().map(|group| group.bytes).sum(),
    )
}

fn plan_json(plan: &Plan, selected: &[usize], outcome: Option<&CleanOutcome>) -> serde_json::Value {
    let mut categories: BTreeMap<CleanupCategory, (usize, u64)> = BTreeMap::new();
    for group in &plan.groups {
        let total = categories.entry(group.category).or_default();
        total.0 += group.members.len();
        total.1 += group.bytes;
    }
    let mut value = serde_json::json!({
        "categories": categories.iter().map(|(category, (sessions, bytes))| serde_json::json!({
            "category": category,
            "label": category.label(),
            "selected_by_default": category.selected_by_default(),
            "sessions": sessions,
            "bytes": bytes,
        })).collect::<Vec<_>>(),
        "groups": plan.groups.iter().map(|group| serde_json::json!({
            "category": group.category,
            "project": group.project,
            "sessions": group.members.len(),
            "bytes": group.bytes,
            "last_activity": group.last_active.map(|time| time.to_rfc3339()),
            "sample": group.sample,
            "session_ids": group.members.iter().map(|index| {
                plan.candidates[*index].session.summary.session_id.as_str()
            }).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "protected": plan.protected.iter().map(|(reason, count)| {
            serde_json::json!({ "reason": reason, "sessions": count })
        }).collect::<Vec<_>>(),
        "selected": { "sessions": selected.len(), "bytes": plan.bytes(selected) },
        "executed": outcome.is_some(),
    });
    if let Some(outcome) = outcome {
        value["result"] = serde_json::json!({
            "recycled": outcome.cleaned,
            "bytes": outcome.bytes,
            "remote_deleted": outcome.remote_deleted,
            "failed": outcome.failed.iter().map(|(id, error)| {
                serde_json::json!({ "session_id": id, "error": error })
            }).collect::<Vec<_>>(),
        });
    }
    value
}

/// Access to the sync repository for one clean run.
struct RepoCopies {
    state: SyncState,
    projects_dir: PathBuf,
    use_project_name_only: bool,
    /// Subagent transcripts per repository project directory, by owning session.
    agents: HashMap<PathBuf, HashMap<String, Vec<PathBuf>>>,
}

/// A session's files in the sync repository, relative to its projects directory.
#[derive(Default)]
struct SessionCopies {
    main: Vec<PathBuf>,
    agents: Vec<PathBuf>,
}

impl RepoCopies {
    fn new(mut state: SyncState, filter: &FilterConfig) -> Self {
        // The boundary checks refuse links inside a path, also those leading to the
        // repository itself.
        if let Ok(path) = fs::canonicalize(&state.sync_repo_path) {
            state.sync_repo_path = path;
        }
        Self {
            projects_dir: state.sync_repo_path.join(&filter.sync_subdirectory),
            state,
            use_project_name_only: filter.use_project_name_only,
            agents: HashMap::new(),
        }
    }

    /// Repository paths a session may have been pushed to, the usual one first.
    fn main_paths(&self, session: &LocalSession) -> Result<Vec<PathBuf>> {
        if !self.use_project_name_only {
            return Ok(vec![session.relative.clone()]);
        }
        let name = session
            .summary
            .file_path
            .file_name()
            .context("session path has no filename")?;
        let mut paths = Vec::new();
        // Push names the directory after the working directory; listings may use the
        // name shared by the whole project folder.
        let from_cwd = session
            .summary
            .cwd
            .as_deref()
            .and_then(crate::parser::project_name_from_cwd);
        for project in from_cwd
            .into_iter()
            .chain([session.summary.project_name.as_str()])
        {
            let path = safe_project_relative_path(project, name)?;
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        Ok(paths)
    }

    fn find(&mut self, session: &LocalSession) -> Result<SessionCopies> {
        let mut copies = SessionCopies::default();
        for main in self.main_paths(session)? {
            let project = main.parent().unwrap_or(Path::new("")).to_path_buf();
            if sync_repo_file_exists_safely(&self.state.sync_repo_path, &self.projects_dir, &main)?
            {
                copies.main.push(main);
            }
            if let Some(agents) = self
                .agents_of(&project)?
                .get(session.summary.session_id.as_str())
            {
                copies.agents.extend(agents.iter().cloned());
            }
        }
        Ok(copies)
    }

    fn agents_of(&mut self, project: &Path) -> Result<&HashMap<String, Vec<PathBuf>>> {
        if !self.agents.contains_key(project) {
            let mut found: HashMap<String, Vec<PathBuf>> = HashMap::new();
            let entries = match fs::read_dir(self.projects_dir.join(project)) {
                Ok(entries) => entries.collect::<std::io::Result<Vec<_>>>()?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(error) => return Err(error.into()),
            };
            for entry in entries {
                let name = entry.file_name();
                let is_agent = name
                    .to_str()
                    .is_some_and(|name| name.starts_with("agent-") && name.ends_with(".jsonl"));
                if !is_agent {
                    continue;
                }
                let relative = project.join(&name);
                if !sync_repo_file_exists_safely(
                    &self.state.sync_repo_path,
                    &self.projects_dir,
                    &relative,
                )? {
                    continue;
                }
                let owner = crate::parser::first_entry_value(&entry.path(), |entry| {
                    entry.session_id.clone()
                })?;
                if let Some(owner) = owner {
                    found.entry(owner).or_default().push(relative);
                }
            }
            self.agents.insert(project.to_path_buf(), found);
        }
        Ok(&self.agents[project])
    }

    /// Digests of repository copies that add nothing to the local session. Without them
    /// the next pull would take the normalized copy for a new revision and undo the clean.
    fn redundant_digests(&mut self, session: &LocalSession) -> Result<Vec<String>> {
        let copies = self.find(session)?;
        if copies.main.is_empty() && copies.agents.is_empty() {
            return Ok(Vec::new());
        }
        let known = entry_ids(&session.summary.file_path)?;
        for main in &copies.main {
            if !entry_ids(&self.projects_dir.join(main))?.is_subset(&known) {
                // Another device continued this session; let the pull bring it back.
                return Ok(Vec::new());
            }
        }
        copies
            .main
            .iter()
            .chain(&copies.agents)
            .map(|relative| Ok(fingerprint_file(&self.projects_dir.join(relative))?.digest))
            .collect()
    }

    /// Delete a session's copies and return the tombstone that tells other devices.
    fn delete(&mut self, session: &LocalSession) -> Result<DeletionRecord> {
        let copies = self.find(session)?;
        for relative in copies.main.iter().chain(&copies.agents) {
            remove_sync_repo_file(&self.state.sync_repo_path, &self.projects_dir, relative)?;
        }
        let path = match copies.main.first() {
            Some(path) => path.clone(),
            None => self.main_paths(session)?.swap_remove(0),
        };
        Ok(build_deletion_record(
            &session.summary,
            &path,
            DeleteReason::Cleanup,
        ))
    }
}

fn entry_ids(path: &Path) -> Result<HashSet<String>> {
    Ok(ConversationSession::from_file(path)?
        .entries
        .into_iter()
        .filter_map(|entry| entry.uuid)
        .collect())
}

fn clean_entry(session: &LocalSession) -> Result<MaintenanceEntry> {
    Ok(MaintenanceEntry {
        identity: session.summary.identity()?,
        original_relative_path: session.relative.clone(),
        project_name: session.summary.project_name.clone(),
        fingerprint: session.fingerprint.clone(),
        lifecycle: LifecycleState::Visible,
        classifier_version: CLASSIFIER_VERSION,
        score: 0,
        reason_codes: Vec::new(),
        hidden_since: None,
        recycled_at: None,
        purged_at: None,
        keep: false,
        explicit_test: false,
    })
}

/// Fail before touching anything when the recycle store cannot take the whole selection.
fn ensure_batch_fits(plan: &Plan, selected: &[usize], recycle: &Path) -> Result<()> {
    fs::create_dir_all(recycle)?;
    let mut needed = 0u64;
    for index in selected {
        let candidate = &plan.candidates[*index];
        if sidecar::crosses_volumes(&candidate.session.summary.file_path, recycle)? {
            needed = needed.saturating_add(candidate.offered.bytes);
        }
    }
    if needed > 0 {
        sidecar::ensure_space(recycle, needed)?;
    }
    Ok(())
}

fn execute(
    plan: &Plan,
    selected: &[usize],
    remote: bool,
    roots: &SessionRoots,
    config_dir: &Path,
    quiet: bool,
) -> Result<CleanOutcome> {
    let maintenance_roots = maintenance_roots_for_handler(config_dir, roots);
    let store = StateStore::from_config_dir(config_dir);
    let filter = FilterConfig::load()?;
    let sync_state = match (SyncState::load(), remote) {
        (Ok(state), _) => Some(state),
        (Err(error), true) => {
            return Err(error.context(tr!(
                "没有可用的同步仓库，无法使用 --remote",
                "No sync repository is available, so --remote cannot be used"
            )))
        }
        (Err(_), false) => None,
    };
    // Held for the whole run so no push or pull sees half of it.
    let _repo_lock = match &sync_state {
        Some(state) => match RepoLock::acquire(&state.sync_repo_path)? {
            RepoLockOutcome::Acquired(lock) => Some(lock),
            RepoLockOutcome::Busy => bail!(tr!(
                "另一个同步正在进行，未清理任何会话；请稍后重试",
                "Another sync is running; nothing was cleaned. Try again later"
            )),
        },
        None => None,
    };
    let mut repo = sync_state.map(|state| RepoCopies::new(state, &filter));

    ensure_batch_fits(plan, selected, &maintenance_roots.recycle)?;
    reconcile_pending(
        &store,
        &maintenance_roots,
        Utc::now(),
        MutationAccess::UserRequested,
    )
    .with_context(|| {
        tr!(
            "上次中断的回收操作未能完成",
            "An interrupted recycle operation could not be finished"
        )
    })?;

    let mut outcome = CleanOutcome::default();
    let mut records = Vec::new();
    for (position, index) in selected.iter().enumerate() {
        if !quiet && position > 0 && position % 50 == 0 {
            println!("  {position}/{}", selected.len());
        }
        let candidate = &plan.candidates[*index];
        let session = &candidate.session;
        let claude = session.source == SessionSource::Claude;
        let result = (|| {
            let digests = match &mut repo {
                Some(repo) if claude => repo.redundant_digests(session)?,
                _ => Vec::new(),
            };
            clean_session(
                &store,
                &maintenance_roots,
                &clean_entry(session)?,
                digests,
                Utc::now(),
            )
        })();
        if let Err(error) = result {
            outcome
                .failed
                .push((session.summary.session_id.clone(), format!("{error:#}")));
            if store.load()?.pending.is_some() {
                // Nothing else can move until the journal is settled.
                break;
            }
            continue;
        }
        outcome.cleaned += 1;
        outcome.bytes += candidate.offered.bytes;
        if let (true, true, Some(repo)) = (remote, claude, &mut repo) {
            match repo.delete(session) {
                Ok(record) => records.push(record),
                Err(error) => outcome.failed.push((
                    session.summary.session_id.clone(),
                    tr!(
                        "已移入回收区，但同步仓库中的副本未删除：{error:#}",
                        "Moved to the recycle store, but the copy in the sync repository was not deleted: {error:#}"
                    ),
                )),
            }
        }
    }
    if let (Some(repo), false) = (&repo, records.is_empty()) {
        outcome.remote_deleted = records.len();
        let message = format!("cleanup(session): {} throwaway sessions", records.len());
        commit_batch_deletion(&repo.state, records, &message)
            .with_context(|| tr!(
                "会话已移入回收区，但同步仓库的删除未能提交",
                "Sessions were moved to the recycle store, but the deletion in the sync repository could not be committed"
            ))?;
    }
    Ok(outcome)
}

/// Forget that a session was deleted for all devices, before it comes back.
///
/// The registry outlives the recycled copy: left in place, the next pull would delete the
/// restored session again.
pub(super) fn clear_tombstone(session_id: &str) -> Result<()> {
    let Ok(state) = SyncState::load() else {
        return Ok(());
    };
    if !TombstoneRegistry::load(&state.sync_repo_path)?.contains(session_id) {
        return Ok(());
    }
    let _repo_lock = match RepoLock::acquire(&state.sync_repo_path)? {
        RepoLockOutcome::Acquired(lock) => lock,
        RepoLockOutcome::Busy => bail!(tr!(
            "另一个同步正在进行，未恢复会话；请稍后重试",
            "Another sync is running; the session was not restored. Try again later"
        )),
    };
    let mut registry = TombstoneRegistry::load(&state.sync_repo_path)?;
    registry
        .records
        .retain(|record| record.session_id != session_id);
    registry.save(&state.sync_repo_path)?;
    let repo = scm::open(&state.sync_repo_path)?;
    repo.stage_all()?;
    if repo.has_changes()? {
        repo.commit(&format!("restore(session): {session_id}"))?;
    }
    Ok(())
}

fn print_outcome(outcome: &CleanOutcome, recycle: &Path) {
    println!(
        "{}",
        tr!(
            "{} 已将 {} 个会话（{}）移入回收区 {}",
            "{} Moved {} sessions ({}) to the recycle store {}",
            "✓".green(),
            outcome.cleaned,
            format_bytes(outcome.bytes),
            recycle.display()
        )
    );
    if outcome.remote_deleted > 0 {
        println!("{}", tr!(
            "  同步仓库已删除 {} 个会话并提交到本地，下次推送后其他设备也会删除",
            "  Deleted {} sessions from the sync repository and committed locally; other devices drop them after the next push",
            outcome.remote_deleted
        ));
    }
    if outcome.cleaned > 0 {
        println!(
            "{}",
            tr!(
                "  恢复：ccs session restore <会话 ID>",
                "  Restore: ccs session restore <session ID>"
            )
        );
    }
    for (id, error) in &outcome.failed {
        eprintln!(
            "{} {}",
            tr!("失败", "Failed").red(),
            tr!("{id}：{error}", "{id}: {error}")
        );
    }
}

/// Handle `ccs session clean --repo-subagents`.
///
/// Subagent transcripts used to be pushed under their parent's session ID. They are not
/// synced any more, so the copies only take up space on every device.
pub fn handle_repo_subagents_clean(dry_run: bool, yes: bool) -> Result<()> {
    let state = SyncState::load()
        .with_context(|| tr!("没有可用的同步仓库", "No sync repository is available"))?;
    let filter = FilterConfig::load()?;
    let _lock = match RepoLock::acquire(&state.sync_repo_path)? {
        RepoLockOutcome::Acquired(lock) => lock,
        RepoLockOutcome::Busy => bail!(tr!(
            "另一个同步正在进行，请稍后重试",
            "Another sync is running. Try again later"
        )),
    };
    let repo = scm::open(&state.sync_repo_path)?;
    if crate::sync::scope::is_partial_checkout(repo.as_ref())? {
        bail!(tr!(
            "这台设备只检出了部分项目，请在同步全部项目的设备上运行",
            "This device has only some projects checked out; run this on a device that syncs every project"
        ));
    }
    let projects = state.sync_repo_path.join(&filter.sync_subdirectory);
    let projects = validate_sync_projects_root(&state.sync_repo_path, &projects)?;

    let mut files = Vec::new();
    let mut bytes = 0;
    for entry in walkdir::WalkDir::new(&projects).follow_links(false) {
        let entry = entry?;
        let relative = entry.path().strip_prefix(&projects)?;
        if entry.file_type().is_file()
            && relative
                .extension()
                .is_some_and(|extension| extension == "jsonl")
            && crate::session_diagnostics::is_subagent_transcript(relative)
        {
            bytes += entry.metadata()?.len();
            files.push(entry.into_path());
        }
    }
    if files.is_empty() {
        println!(
            "{}",
            tr!(
                "同步仓库里没有子代理记录。",
                "There are no subagent transcripts in the sync repository."
            )
        );
        return Ok(());
    }
    println!(
        "{}",
        tr!(
            "同步仓库里有 {} 个子代理记录，{}。",
            "The sync repository holds {} subagent transcripts, {}.",
            files.len(),
            format_bytes(bytes)
        )
    );
    if dry_run {
        return Ok(());
    }
    if !yes {
        let terminal = atty::is(atty::Stream::Stdin) && atty::is(atty::Stream::Stdout);
        if !terminal {
            println!(
                "{}",
                tr!(
                    "以上为预览，没有改动任何文件。加 --yes 删除。",
                    "This is a preview; no files were changed. Add --yes to delete."
                )
            );
            return Ok(());
        }
        let confirmed = Confirm::new(&tr!(
            "从同步仓库删除？本机文件不动，git 历史仍保留。",
            "Delete from the sync repository? Local files are not touched, and git history is kept."
        ))
        .with_default(false)
        .prompt_skippable()?;
        if confirmed != Some(true) {
            println!(
                "{}",
                tr!("已取消，没有改动。", "Cancelled, nothing changed.")
            );
            return Ok(());
        }
    }
    if repo.has_changes()? {
        bail!(tr!(
            "同步仓库里有未提交的改动，没有删除任何文件；请先运行 `ccs push`",
            "The sync repository has uncommitted changes, so nothing was deleted; run `ccs push` first"
        ));
    }
    for file in &files {
        validate_regular_candidate(&projects, file)?;
        fs::remove_file(file).with_context(|| format!("remove {}", file.display()))?;
    }
    repo.stage_all()?;
    repo.commit(&format!("cleanup: {} subagent transcripts", files.len()))?;
    println!(
        "{}",
        tr!(
        "{} 已删除并提交到本地同步仓库，下次推送后生效",
        "{} Deleted and committed to the local sync repository; takes effect after the next push",
        "✓".green()
    )
    );
    Ok(())
}

/// Handle `ccs session clean`.
pub fn handle_session_clean(source: SessionSourceFilter, options: CleanOptions) -> Result<()> {
    if source == SessionSourceFilter::Agy {
        bail!(tr!(
            "Agy 会话是只读的，不能清理",
            "Agy sessions are read-only and cannot be cleaned"
        ));
    }
    // Observing only: a preview must never set off automatic maintenance.
    let scan = scan_all_session_summaries_with_report_mode(
        None,
        source,
        MaintenanceScanMode::ObserveOnly,
    )?;
    let incomplete = scan.diagnostics.degraded();
    emit_scan_warning(&scan.diagnostics);

    let config_dir = ConfigManager::config_dir()?;
    let roots = SessionRoots::discover()?;
    let state = StateStore::from_config_dir(&config_dir).load()?;
    let current = std::env::var("CLAUDE_CODE_SESSION_ID").ok();
    let plan = build_plan(
        local_sessions(source, &roots, &config_dir)?,
        &state,
        options.project.as_deref(),
        &options.sessions,
        current.as_deref(),
        Utc::now(),
    )?;

    let terminal = atty::is(atty::Stream::Stdin) && atty::is(atty::Stream::Stdout);
    let interactive = terminal && !options.yes && !options.dry_run && !options.json;
    let execute_defaults = options.yes && !options.dry_run;
    let defaults = plan.default_groups();
    let mut selected = plan.selection(&defaults);

    if !interactive && !execute_defaults {
        if options.json {
            let value = plan_json(&plan, &selected, None);
            println!("{}", serde_json::to_string_pretty(&value)?);
        } else if plan.candidates.is_empty() {
            println!("{}", tr!("没有需要清理的会话。", "No sessions to clean."));
        } else {
            print_preview(&plan);
            println!("{}", tr!(
                "以上为预览，没有改动任何文件。加 --yes 清理带 [x] 的部分。",
                "This is a preview; no files were changed. Add --yes to clean the groups marked [x]."
            ));
        }
        return Ok(());
    }
    if incomplete {
        bail!(tr!(
            "会话没有扫描完整，未清理任何会话；请先处理上面的警告",
            "The session scan was incomplete, so nothing was cleaned; resolve the warning above first"
        ));
    }

    let mut remote = options.remote;
    if interactive {
        if plan.candidates.is_empty() {
            println!("{}", tr!("没有需要清理的会话。", "No sessions to clean."));
            return Ok(());
        }
        let rows: Vec<GroupRow> = plan
            .groups
            .iter()
            .enumerate()
            .map(|(index, group)| GroupRow { index, group })
            .collect();
        let chosen = MultiSelect::new(
            &tr!("清理哪些会话？", "Which sessions should be cleaned?"),
            rows,
        )
        .with_default(&defaults)
        .with_page_size(15)
        .with_help_message(&tr!(
            "空格勾选，输入文字筛选，回车继续，Esc 取消",
            "Space to toggle, type to filter, Enter to continue, Esc to cancel"
        ))
        .with_formatter(&|chosen| tr!("{} 组", "{} groups", chosen.len()))
        .prompt_skippable()?;
        let Some(chosen) = chosen.filter(|chosen| !chosen.is_empty()) else {
            println!(
                "{}",
                tr!("已取消，没有改动。", "Cancelled, nothing changed.")
            );
            return Ok(());
        };
        let chosen: Vec<usize> = chosen.iter().map(|row| row.index).collect();
        selected = plan.selection(&chosen);
        println!(
            "{}",
            tr!(
                "共 {} 个会话，{}",
                "{} sessions, {}",
                selected.len(),
                format_bytes(plan.bytes(&selected))
            )
        );
        let synced = selected
            .iter()
            .any(|index| plan.candidates[*index].session.source == SessionSource::Claude);
        if !remote && synced && SyncState::load().is_ok() {
            let answer = Confirm::new(&tr!(
                "同时从同步仓库删除，让其他设备也删掉？",
                "Also delete from the sync repository, so other devices drop them?"
            ))
            .with_default(false)
            .prompt_skippable()?;
            let Some(answer) = answer else {
                println!(
                    "{}",
                    tr!("已取消，没有改动。", "Cancelled, nothing changed.")
                );
                return Ok(());
            };
            remote = answer;
        }
        let confirmed = Confirm::new(&tr!("移入回收区？", "Move to the recycle store?"))
            .with_default(false)
            .prompt_skippable()?;
        if confirmed != Some(true) {
            println!(
                "{}",
                tr!("已取消，没有改动。", "Cancelled, nothing changed.")
            );
            return Ok(());
        }
    }

    let outcome = if selected.is_empty() {
        CleanOutcome::default()
    } else {
        execute(&plan, &selected, remote, &roots, &config_dir, options.json)?
    };
    if !options.json && !options.sessions.is_empty() {
        // Asked for by name, so say when some of them stayed.
        print_protected(&plan);
    }
    if options.json {
        let value = plan_json(&plan, &selected, Some(&outcome));
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else if selected.is_empty() {
        println!("{}", tr!("没有需要清理的会话。", "No sessions to clean."));
    } else {
        print_outcome(&outcome, &config_dir.join("session-recycle"));
    }
    if !outcome.failed.is_empty() {
        if options.json {
            // The document above already names every failure.
            std::io::Write::flush(&mut std::io::stdout())?;
            std::process::exit(1);
        }
        bail!(tr!(
            "{} 个会话未能完全清理",
            "{} sessions could not be fully cleaned",
            outcome.failed.len()
        ));
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::filter::SessionMaintenanceSettings;
    use crate::project_roots::{with_test_volume, ExternalProjectsRoot, VolumeIdentity};
    use crate::session_maintenance::recycle::{purge_session, recycle_session};
    use serial_test::serial;
    use std::os::unix::fs::{symlink, MetadataExt};
    use std::time::{Duration, SystemTime};

    const AGENT: &[u8] =
        b"{\"type\":\"user\",\"sessionId\":\"script\",\"message\":{\"role\":\"user\",\"content\":\"x\"}}\n";
    const VOLUME: &str = "AF9C9871-18AE-40C9-8D18-624E415520C6";

    struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl EnvGuard {
        fn set(values: &[(&'static str, &Path)]) -> Self {
            let saved = values
                .iter()
                .map(|(name, value)| {
                    let previous = std::env::var_os(name);
                    std::env::set_var(name, value);
                    (*name, previous)
                })
                .collect();
            Self(saved)
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, previous) in &self.0 {
                match previous {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    /// The projects directory is a link to another volume, as on the user's machine.
    struct ExternalFixture {
        _temp: tempfile::TempDir,
        _env: EnvGuard,
        config: PathBuf,
        project: PathBuf,
        volume: VolumeIdentity,
    }

    impl ExternalFixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let base = temp.path().canonicalize().unwrap();
            let config = base.join("config");
            let mount = base.join("volume");
            let trusted_root = mount.join("Claude");
            let target = trusted_root.join("projects");
            let project = target.join("-work-demo");
            for directory in [&config, &project, &base.join("home/.claude")] {
                fs::create_dir_all(directory).unwrap();
            }
            symlink(&target, base.join("home/.claude/projects")).unwrap();
            let filter = FilterConfig {
                external_projects_root: Some(ExternalProjectsRoot {
                    target,
                    trusted_root,
                    volume_uuid: VOLUME.into(),
                }),
                ..FilterConfig::default()
            };
            fs::write(
                config.join("config.toml"),
                toml::to_string(&filter).unwrap(),
            )
            .unwrap();
            Self {
                _env: EnvGuard::set(&[
                    ("HOME", &base.join("home")),
                    ("CLAUDE_CODE_SYNC_CONFIG_DIR", &config),
                ]),
                volume: VolumeIdentity {
                    mount_point: mount.clone(),
                    volume_uuid: VOLUME.into(),
                    device_id: fs::metadata(&mount).unwrap().dev(),
                },
                _temp: temp,
                config,
                project,
            }
        }

        fn script_session(&self, id: &str) -> PathBuf {
            let path = self.project.join(format!("{id}.jsonl"));
            let line = |kind: &str, uuid: &str| {
                serde_json::json!({
                    "type": kind, "uuid": uuid, "sessionId": id, "cwd": "/work/demo",
                    "entrypoint": "sdk-cli", "timestamp": "2026-01-01T00:00:00Z",
                    "message": {"role": kind, "content": "ping"},
                })
                .to_string()
            };
            fs::write(
                &path,
                format!("{}\n{}\n", line("user", "u"), line("assistant", "a")),
            )
            .unwrap();
            age(&path);
            path
        }

        fn store(&self) -> StateStore {
            StateStore::from_config_dir(&self.config)
        }

        fn entry(&self, id: &str) -> Option<MaintenanceEntry> {
            let key = format!("claude:{id}");
            self.store().load().unwrap().entries.remove(&key)
        }
    }

    fn age(path: &Path) {
        let old = SystemTime::now() - Duration::from_secs(30 * 24 * 3600);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }

    fn clean_yes() -> Result<()> {
        handle_session_clean(
            SessionSourceFilter::Claude,
            CleanOptions {
                yes: true,
                ..CleanOptions::default()
            },
        )
    }

    #[test]
    #[serial]
    fn external_projects_can_be_cleaned_and_restored_with_their_directories() {
        let fixture = ExternalFixture::new();
        let session = fixture.script_session("script");
        let content = fs::read(&session).unwrap();
        let agent = fixture.project.join("script/subagents/agent-1.jsonl");
        fs::create_dir_all(agent.parent().unwrap()).unwrap();
        fs::write(&agent, AGENT).unwrap();
        age(&agent);

        with_test_volume(fixture.volume.clone(), || {
            clean_yes().unwrap();
            assert!(!session.exists());
            assert!(!fixture.project.join("script").exists());
            let entry = fixture.entry("script").unwrap();
            assert_eq!(entry.lifecycle, LifecycleState::Recycled);
            assert_eq!(
                entry.original_relative_path,
                Path::new("-work-demo/script.jsonl")
            );

            // Searchable although `~/.claude/projects` is a link, and also while the
            // volume it points to is offline.
            let roots = SessionRoots::discover().unwrap();
            let maintenance_roots = maintenance_roots_for_handler(&fixture.config, &roots);
            let state = fixture.store().load().unwrap();
            let recycled = || {
                load_recycled_summaries(&maintenance_roots, &state, SessionSourceFilter::Claude)
                    .unwrap()
            };
            assert!(maintenance_roots.claude.is_symlink());
            assert_eq!(recycled().len(), 1);
            let target = fs::read_link(&maintenance_roots.claude).unwrap();
            let offline = target.with_extension("offline");
            fs::rename(&target, &offline).unwrap();
            assert_eq!(recycled().len(), 1);
            fs::rename(&offline, &target).unwrap();

            handle_session_restore_with_source(Some("script"), SessionSourceFilter::Claude)
                .unwrap();
            assert_eq!(fs::read(&session).unwrap(), content);
            assert_eq!(fs::read(&agent).unwrap(), AGENT);
            assert!(fixture.entry("script").unwrap().keep);
        });
    }

    #[test]
    #[serial]
    fn restore_settles_an_interrupted_clean_of_an_external_project() {
        let fixture = ExternalFixture::new();
        let session = fixture.script_session("script");
        with_test_volume(fixture.volume.clone(), || {
            clean_yes().unwrap();
            // As if the process died after moving the file, before saving the result.
            let recycle_relative = crate::session_maintenance::recycle::recycle_relative_path(
                &fixture.entry("script").unwrap(),
            );
            fixture
                .store()
                .update(|state| {
                    let entry = state.entries.get_mut("claude:script").unwrap();
                    entry.lifecycle = LifecycleState::Hidden;
                    state.pending = Some(crate::session_maintenance::state::PendingOperation {
                        identity: entry.identity.clone(),
                        operation: crate::session_maintenance::state::PendingOperationKind::Recycle,
                        source_relative_path: entry.original_relative_path.clone(),
                        staging_relative_path: Path::new("staging").join(&recycle_relative),
                        recycle_relative_path: recycle_relative.clone(),
                        expected_fingerprint: entry.fingerprint.clone(),
                        sidecar: true,
                    });
                    Ok(())
                })
                .unwrap();
            handle_session_restore_with_source(Some("script"), SessionSourceFilter::Claude)
                .unwrap();
        });
        assert!(session.exists());
    }

    /// Opening clean and restore up must not let background maintenance in: it would
    /// recycle, and later purge, a long backlog without being asked.
    #[test]
    #[serial]
    fn automatic_maintenance_still_leaves_external_projects_alone() {
        let fixture = ExternalFixture::new();
        let session = fixture.script_session("cc-task7");
        with_test_volume(fixture.volume.clone(), || {
            let scan = scan_all_session_summaries_with_report_mode(
                None,
                SessionSourceFilter::Claude,
                MaintenanceScanMode::ObserveOnly,
            )
            .unwrap();
            assert_eq!(scan.summaries.len(), 1);
            let roots = SessionRoots::discover().unwrap();
            let sessions =
                local_sessions(SessionSourceFilter::Claude, &roots, &fixture.config).unwrap();
            let days = chrono::Duration::days;
            let mut entry = clean_entry(&sessions[0]).unwrap();
            entry.lifecycle = LifecycleState::Hidden;
            entry.explicit_test = true;
            entry.hidden_since = Some(Utc::now() - days(8));
            let save = |entry: &MaintenanceEntry| {
                fixture
                    .store()
                    .update(|state| {
                        state
                            .entries
                            .insert("claude:cc-task7".to_string(), entry.clone());
                        Ok(())
                    })
                    .unwrap();
            };
            save(&entry);

            let run = || {
                let settings = SessionMaintenanceSettings::default();
                assert!(settings.enabled);
                run_maintenance(
                    MaintenanceInput {
                        summaries: &scan.summaries,
                        completed_sources: &scan.completed_sources,
                        roots: &maintenance_roots_for_handler(&fixture.config, &roots),
                        config_dir: &fixture.config,
                        settings: &settings,
                        clock: &SystemMaintenanceClock,
                        scan_fingerprints: &HashMap::new(),
                    },
                    MaintenanceMode::Apply,
                )
                .unwrap()
            };
            let report = run();
            assert_eq!((report.file_actions, report.warnings), (0, 0));
            assert!(session.exists());

            let store = fixture.store();
            let maintenance_roots = maintenance_roots_for_handler(&fixture.config, &roots);
            assert!(recycle_session(&store, &maintenance_roots, &entry, Utc::now()).is_err());
            assert!(session.exists());

            // The same for a backlog that is due for purging.
            clean_yes().unwrap();
            assert!(!session.exists());
            let mut entry = fixture.entry("cc-task7").unwrap();
            entry.hidden_since = Some(Utc::now() - days(60));
            save(&entry);
            let recycled = maintenance_roots.recycle.join(
                crate::session_maintenance::recycle::recycle_relative_path(&entry),
            );
            assert!(recycled.exists());
            let report = run();
            assert_eq!((report.file_actions, report.warnings), (0, 0));
            assert!(purge_session(&store, &maintenance_roots, &entry, Utc::now()).is_err());
            assert!(restore_session(
                &store,
                &maintenance_roots,
                &entry,
                MutationAccess::Automatic
            )
            .is_err());
            assert!(recycled.exists());
        });
    }

    #[test]
    fn paths_on_an_unmounted_volume_are_not_missing() {
        assert!(!cwd_is_missing("/Volumes/ccs-test-not-mounted/project"));
        assert!(cwd_is_missing("/ccs-test-gone/project"));
        assert!(!cwd_is_missing("/"));
        assert!(!cwd_is_missing("relative/project"));
    }

    #[test]
    fn counting_stops_once_a_script_is_clearly_long() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        use std::io::Write;
        writeln!(file, r#"{{"type":"queue-operation","sessionId":"s"}}"#).unwrap();
        for _ in 0..SHORT_SCRIPT_RECORDS + 1 {
            writeln!(
                file,
                r#"{{"type":"user","sessionId":"s","entrypoint":"sdk-cli","message":{{"role":"user","content":"x"}}}}"#
            )
            .unwrap();
        }
        // Unreadable from here on, which only matters if reading goes further.
        file.write_all(&[0xFF, 0xFE, b'\n']).unwrap();
        assert_eq!(
            launch_facts(file.path()).unwrap(),
            (Some("sdk-cli".to_string()), SHORT_SCRIPT_RECORDS + 1)
        );
    }
}
