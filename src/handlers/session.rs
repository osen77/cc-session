//! Session management handlers
//!
//! Provides interactive session management for Claude Code conversations.
//! Supports listing, viewing, renaming, and deleting sessions with a
//! hierarchical navigation interface.

use anyhow::{bail, Context, Result};
use colored::Colorize;
use inquire::{Confirm, Text};

use crate::nav_select::{pad_to_width, NavOutcome, NavSelect};
use crate::tr;
use serde_json::json;
#[cfg(test)]
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
#[cfg(debug_assertions)]
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(debug_assertions)]
use std::time::Duration;
use std::time::Instant;

use crate::agy::{
    agy_brain_dir, agy_db_path, agy_home_dir, fts_prefilter_candidates, is_agy_db_path,
    load_db_summaries, load_display_messages_from_db, resolve_transcript_paths, AgySession,
};
use crate::codex::{
    codex_history_path, codex_sessions_dir, load_codex_history_titles, CodexSession,
};
use crate::config::ConfigManager;
use crate::filter::{ConfigSyncSettings, FilterConfig};
use crate::omp::{omp_sessions_dir, OmpSession};
use crate::parser::{ConversationSession, ParseOutcome};
use crate::path_security::{
    canonical_utf8_key, safe_join_within_root, safe_join_within_sync_projects_root,
    safe_project_relative_path, safe_relative_path_within_root, validate_directory_candidate,
    validate_directory_root, validate_regular_candidate, validate_sync_projects_root,
};
use crate::scm;
use crate::session_cache::{
    fingerprint_file, fingerprint_trust_cutoff_secs, merge_scan_with_report, CacheDelta,
    CacheFileState, CacheRemoval, CacheRetention, CacheUpsert, CachedEntry, FileFingerprint,
    SessionIndexCache,
};
use crate::unchanged_files::UnchangedFiles;
use crate::session_diagnostics::{
    error_kind_from_error, legacy_io_warning, legacy_io_warning_from_error, ScanDiagnostics,
    ScanWarningCategory, ScanWarningErrorKind,
};
use crate::session_maintenance::classifier::CLASSIFIER_VERSION;
use crate::session_maintenance::recycle::{
    reconcile_pending, restore_session, MaintenanceRoots, MutationAccess,
};
use crate::session_maintenance::state::{
    identity_key, LifecycleState, MaintenanceEntry, StateStore,
};
use crate::session_maintenance::{
    candidate_from_summary, load_recycled_summaries, maintenance_state_for, run_maintenance,
    MaintenanceInput, MaintenanceMode, SystemMaintenanceClock, VisibilityIndex,
};
pub(crate) use crate::session_model::format_relative_time;
#[allow(unused_imports)]
pub use crate::session_model::{
    ProjectSummary, SessionIdentity, SessionSource, SessionSourceFilter, SessionSummary,
    SourceCapabilities,
};
use crate::sync::discovery::{
    claude_projects_dir, discover_sessions, encode_project_dir, extract_project_name, pick_local_project,
};
use crate::sync::tombstone::{DeleteReason, DeletionRecord, TombstoneRegistry};
use crate::sync::SyncState;

mod clean;
mod ignore;
mod search;
pub use clean::{handle_repo_subagents_clean, handle_session_clean, CleanOptions};
pub use ignore::handle_session_ignore;
pub use search::handle_session_search;
use search::*;

fn cleanup_available(source: SessionSourceFilter) -> bool {
    source.includes(SessionSource::Claude)
}

fn ensure_restore_source_supported(source: SessionSourceFilter) -> Result<()> {
    if source.includes_claude() {
        Ok(())
    } else {
        anyhow::bail!(tr!(
            "只能恢复 Claude 会话",
            "Restore is only supported for Claude sessions"
        ))
    }
}

fn source_label(source: &str) -> &'static str {
    SessionSource::try_from(source)
        .map(SessionSource::label)
        .unwrap_or("??")
}

fn memory_dir_name_for_source(source: &str) -> &'static str {
    match source {
        "codex" | "omp" | "agy" => ".memory",
        _ => "memory",
    }
}

fn memory_dir_for_source(project_dir: &Path, source: &str) -> PathBuf {
    project_dir.join(memory_dir_name_for_source(source))
}

/// User data configuration for saving custom open commands
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
struct UserData {
    /// Global command template for all projects
    /// Uses {path} and {session_id} placeholders
    #[serde(default)]
    command_template: Option<String>,
}

/// Menu choice for project selection
enum ProjectMenuChoice {
    Select(ProjectSummary),
    Exit,
}

/// Menu choice for session selection
#[allow(clippy::large_enum_variant)]
enum SessionMenuChoice {
    Select(SessionSummary),
    Search,
    Cleanup,
    SwitchProject,
    Exit,
}

/// Menu choice for session actions
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActionChoice {
    OpenInEditor,
    ViewDetails,
    Rename,
    Delete,
    Back,
}

fn action_choices_for_source(source: SessionSource) -> Vec<ActionChoice> {
    let capabilities = source.capabilities();
    let mut actions = Vec::new();
    if capabilities.can_open {
        actions.push(ActionChoice::OpenInEditor);
    }
    actions.push(ActionChoice::ViewDetails);
    if capabilities.can_rename {
        actions.push(ActionChoice::Rename);
    }
    if capabilities.can_delete {
        actions.push(ActionChoice::Delete);
    }
    actions.push(ActionChoice::Back);
    actions
}

fn ensure_can_rename(session: &SessionSummary) -> Result<()> {
    let source = session.source_kind()?;
    if source.capabilities().can_rename {
        Ok(())
    } else {
        anyhow::bail!(tr!(
            "{} 会话是只读的，不能改标题",
            "{} sessions are read-only and cannot be renamed",
            source.label()
        ))
    }
}

fn ensure_can_delete(session: &SessionSummary) -> Result<()> {
    let source = session.source_kind()?;
    if source.capabilities().can_delete {
        Ok(())
    } else {
        anyhow::bail!(tr!(
            "{} 会话是只读的，不能删除",
            "{} sessions are read-only and cannot be deleted",
            source.label()
        ))
    }
}

// ============================================================================
// Core Functions
// ============================================================================

/// Filesystem roots used by the supported session sources.
#[derive(Debug, Clone)]
pub(crate) struct SessionRoots {
    pub claude_projects: PathBuf,
    pub codex_sessions: PathBuf,
    pub codex_history: PathBuf,
    pub omp_sessions: PathBuf,
    pub agy_root: PathBuf,
}

impl SessionRoots {
    fn discover() -> Result<Self> {
        Ok(Self {
            claude_projects: claude_projects_dir()?,
            codex_sessions: codex_sessions_dir()?,
            codex_history: codex_history_path()?,
            omp_sessions: omp_sessions_dir()?,
            agy_root: agy_home_dir()?,
        })
    }
}

/// Scan all projects and return summaries
pub fn scan_all_projects() -> Result<Vec<ProjectSummary>> {
    let claude_dir = claude_projects_dir()?;

    match fs::symlink_metadata(&claude_dir) {
        Ok(metadata) if metadata.is_dir() || metadata.file_type().is_symlink() => {}
        Ok(_) => {
            legacy_io_warning("claude", "metadata");
            return Ok(Vec::new());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Vec::new());
        }
        Err(error) => {
            let error = anyhow::Error::new(error);
            legacy_io_warning_from_error("claude", "metadata", &error);
            return Ok(Vec::new());
        }
    }
    if let Err(error) = validate_directory_root(&claude_dir) {
        let external_root = FilterConfig::load()
            .ok()
            .is_some_and(|config| config.external_projects_root.is_some());
        if !external_root {
            legacy_io_warning_from_error("claude", "root", &error);
            return Ok(Vec::new());
        }
    }

    let mut projects = Vec::new();
    // Use a filter with no file size limit for session listing
    let filter = FilterConfig::no_size_limit();

    let mapping_config = FilterConfig::load()?;
    let root_mappings = mapping_config.root_mappings()?;
    let entries = crate::project_roots::enumerate(&claude_dir, &root_mappings)?;
    for entry in entries {
        let path = entry.physical_root;
        let dir_name = entry.project_dir.as_str();

        // Skip hidden directories
        if dir_name.starts_with('.') {
            continue;
        }

        // Scan sessions in this project; one unreadable project must not abort the list.
        let sessions = match discover_sessions(&path, &filter) {
            Ok(sessions) => sessions,
            Err(error) => {
                legacy_io_warning_from_error("claude", "discover", &error);
                continue;
            }
        };

        if sessions.is_empty() {
            continue;
        }

        // Get project name from session's cwd field (more accurate than directory name)
        // Fall back to extract_project_name if no cwd is available, unless it's a
        // non-ASCII encoded dir ending in '-'
        let project_name = sessions
            .iter()
            .find_map(|s| s.project_name().map(|n| n.to_string()))
            .unwrap_or_else(|| {
                if dir_name.ends_with('-') {
                    dir_name.to_string()
                } else {
                    extract_project_name(dir_name).to_string()
                }
            });

        // Count only valid sessions (with messages and real titles)
        let valid_session_count = sessions.iter().filter(|s| is_valid_session(s)).count();

        // Skip projects with no valid sessions
        if valid_session_count == 0 {
            continue;
        }

        // Find latest activity from valid sessions only
        let last_activity = sessions
            .iter()
            .filter(|s| s.message_count() > 0)
            .filter_map(|s| s.latest_timestamp())
            .max();

        projects.push(ProjectSummary {
            name: project_name,
            dir_path: path,
            session_count: valid_session_count,
            last_activity,
        });
    }

    // Sort by last activity (most recent first)
    projects.sort_by(|a, b| {
        (&b.last_activity, &a.name).cmp(&(&a.last_activity, &b.name))
    });

    Ok(projects)
}

/// Check if a ConversationSession is valid (has messages and a real title)
fn is_valid_session(session: &ConversationSession) -> bool {
    session.message_count() > 0 && session.title().is_some()
}

/// Compatibility wrapper for the shared SessionSummary semantic validation.
fn is_valid_session_summary(summary: &SessionSummary) -> bool {
    summary.is_valid()
}

#[cfg(test)]
fn visible_summaries(
    summaries: Vec<SessionSummary>,
    visibility: &VisibilityIndex,
    include_hidden: bool,
) -> Vec<SessionSummary> {
    if include_hidden {
        return summaries;
    }
    summaries
        .into_iter()
        .filter(|summary| {
            summary
                .identity()
                .ok()
                .and_then(|identity| visibility.states.get(&identity).copied())
                .map(|state| state == LifecycleState::Visible)
                .unwrap_or(true)
        })
        .collect()
}

fn lifecycle_for_summary(summary: &SessionSummary, visibility: &VisibilityIndex) -> LifecycleState {
    summary
        .identity()
        .ok()
        .and_then(|identity| visibility.states.get(&identity).copied())
        .unwrap_or(LifecycleState::Visible)
}

fn visibility_prefix(summary: &SessionSummary, visibility: &VisibilityIndex) -> String {
    match lifecycle_for_summary(summary, visibility) {
        LifecycleState::Hidden => tr!("[已隐藏]", "[hidden]"),
        LifecycleState::Recycled => tr!("[回收区]", "[recycled]"),
        LifecycleState::PurgedLocal => tr!("[本机已清除]", "[purged_local]"),
        LifecycleState::Visible => String::new(),
    }
}

fn visibility_label(summary: &SessionSummary, visibility: &VisibilityIndex) -> &'static str {
    maintenance_lifecycle_label(lifecycle_for_summary(summary, visibility))
}

#[allow(clippy::too_many_arguments)]
/// Case-insensitive project-name comparison for `-p/--project` filters, so
/// `-p cliproxyapi` finds `CLIProxyAPI`.
fn project_name_matches(project_name: &str, filter: &str) -> bool {
    project_name.eq_ignore_ascii_case(filter.trim())
}

#[allow(clippy::too_many_arguments)]
fn assemble_query_summaries_with_roots(
    active: Vec<SessionSummary>,
    visibility: &VisibilityIndex,
    roots: &SessionRoots,
    config_dir: &Path,
    source: SessionSourceFilter,
    project_filter: Option<&str>,
    include_hidden: bool,
    append_recycled: bool,
    active_only: bool,
) -> Result<Vec<SessionSummary>> {
    let mut summaries = Vec::new();
    let mut identities = HashSet::new();

    for summary in active {
        let identity = summary.identity()?;
        let lifecycle = visibility
            .states
            .get(&identity)
            .copied()
            .unwrap_or(LifecycleState::Visible);
        if matches!(
            lifecycle,
            LifecycleState::Recycled | LifecycleState::PurgedLocal
        ) {
            continue;
        }
        if active_only && lifecycle != LifecycleState::Visible {
            continue;
        }
        if !active_only && !include_hidden && lifecycle == LifecycleState::Hidden {
            continue;
        }
        if project_filter.is_some_and(|name| !project_name_matches(&summary.project_name, name)) {
            continue;
        }
        identities.insert(identity);
        summaries.push(summary);
    }

    if append_recycled && !active_only && source.uses_index_cache() {
        let state = StateStore::from_config_dir(config_dir)
            .load()
            .context("load session maintenance state for recycled query")?;
        let maintenance_roots = maintenance_roots_for_handler(config_dir, roots);
        for summary in load_recycled_summaries(&maintenance_roots, &state, source)? {
            if project_filter.is_some_and(|name| !project_name_matches(&summary.project_name, name))
            {
                continue;
            }
            let identity = summary.identity()?;
            if identities.insert(identity) {
                summaries.push(summary);
            }
        }
    }

    Ok(summaries)
}

fn assemble_query_summaries(
    active: Vec<SessionSummary>,
    visibility: &VisibilityIndex,
    source: SessionSourceFilter,
    project_filter: Option<&str>,
    include_hidden: bool,
    append_recycled: bool,
    active_only: bool,
) -> Result<Vec<SessionSummary>> {
    let roots = SessionRoots::discover()?;
    let config_dir = ConfigManager::config_dir()?;
    assemble_query_summaries_with_roots(
        active,
        visibility,
        &roots,
        &config_dir,
        source,
        project_filter,
        include_hidden,
        append_recycled,
        active_only,
    )
}

/// Scan sessions for a specific project, returns (valid_sessions, filtered_count).
///
/// This legacy public helper is retained for downstream callers. The active multi-source
/// listing path uses `scan_all_session_summaries` instead.
#[allow(dead_code)] // Public pre-diagnostics compatibility API; covered by scan wrapper tests.
pub fn scan_project_sessions_with_filtered(
    project: &ProjectSummary,
) -> Result<(Vec<SessionSummary>, usize)> {
    // Use a filter with no file size limit for session listing
    let filter = FilterConfig::no_size_limit();
    let sessions = discover_sessions(&project.dir_path, &filter)?;

    let all_summaries: Vec<SessionSummary> = sessions
        .iter()
        .map(|s| SessionSummary::from_session(s, &project.name, &project.dir_path))
        .collect();

    let total_count = all_summaries.len();

    let mut valid_summaries: Vec<SessionSummary> = all_summaries
        .into_iter()
        .filter(is_valid_session_summary)
        .collect();

    // Sort by last activity (most recent first)
    valid_summaries.sort_by(|a, b| {
        (&b.last_activity, &a.session_id).cmp(&(&a.last_activity, &b.session_id))
    });

    let filtered_count = total_count - valid_summaries.len();
    Ok((valid_summaries, filtered_count))
}

/// Scan sessions for a specific project.
///
/// This legacy public helper is retained for downstream callers. The active multi-source
/// listing path uses `scan_all_session_summaries` instead.
#[allow(dead_code)] // Public pre-diagnostics compatibility API; delegates to filtered wrapper.
pub fn scan_project_sessions(project: &ProjectSummary) -> Result<Vec<SessionSummary>> {
    let (sessions, _) = scan_project_sessions_with_filtered(project)?;
    Ok(sessions)
}

/// Result of scanning the configured session sources.
#[derive(Debug)]
pub struct SessionScanResult {
    /// Sessions that survived parsing, source filtering, project filtering, and validity checks.
    pub summaries: Vec<SessionSummary>,
    /// Counters and bounded warnings collected during the scan.
    pub diagnostics: ScanDiagnostics,
    /// Sources that were selected and scanned without an incomplete-source marker.
    #[allow(dead_code)]
    pub completed_sources: HashSet<SessionSource>,
    pub(crate) visibility: VisibilityIndex,
    pub(crate) maintenance_report: crate::session_maintenance::MaintenanceReport,
}

fn maintenance_settings_from_config_dir(config_dir: &Path) -> FilterConfig {
    let path = config_dir.join("config.toml");
    fs::read_to_string(path)
        .ok()
        .and_then(|content| toml::from_str(&content).ok())
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MaintenanceScanMode {
    ApplyFileActions,
    ForceApply,
    DryRun,
    ObserveOnly,
}

fn maintenance_visibility_for_scan(
    summaries: &[SessionSummary],
    completed_sources: &HashSet<SessionSource>,
    roots: &SessionRoots,
    config_dir: &Path,
    scan_mode: MaintenanceScanMode,
    scan_fingerprints: &HashMap<PathBuf, String>,
) -> Result<crate::session_maintenance::MaintenanceReport> {
    let config = maintenance_settings_from_config_dir(config_dir);
    let maintenance_roots = MaintenanceRoots {
        claude: roots.claude_projects.clone(),
        codex: roots.codex_sessions.clone(),
        omp: roots.omp_sessions.clone(),
        recycle: config_dir.join("session-recycle"),
    };
    let clock = SystemMaintenanceClock;
    let mode = match scan_mode {
        MaintenanceScanMode::ObserveOnly => MaintenanceMode::Disabled,
        MaintenanceScanMode::DryRun => MaintenanceMode::DryRun,
        MaintenanceScanMode::ForceApply => MaintenanceMode::Apply,
        MaintenanceScanMode::ApplyFileActions if config.session_maintenance.enabled => {
            MaintenanceMode::Apply
        }
        MaintenanceScanMode::ApplyFileActions => MaintenanceMode::Disabled,
    };
    run_maintenance(
        MaintenanceInput {
            summaries,
            completed_sources,
            roots: &maintenance_roots,
            config_dir,
            settings: &config.session_maintenance,
            clock: &clock,
            scan_fingerprints,
        },
        mode,
    )
}

#[derive(Debug, Default)]
struct SourceScanTracker {
    seen_by_source: HashMap<String, HashSet<String>>,
    started_sources: HashSet<String>,
    incomplete_sources: HashSet<String>,
}

impl SourceScanTracker {
    fn begin(&mut self, source: &str) {
        self.started_sources.insert(source.to_string());
        self.seen_by_source.entry(source.to_string()).or_default();
    }

    fn seen(&mut self, source: &str, key: String) {
        self.seen_by_source
            .entry(source.to_string())
            .or_default()
            .insert(key);
    }

    fn mark_incomplete(&mut self, source: &str) {
        self.incomplete_sources.insert(source.to_string());
    }

    fn completed_sources(&self) -> HashSet<SessionSource> {
        self.started_sources
            .difference(&self.incomplete_sources)
            .filter_map(|source| SessionSource::try_from(source.as_str()).ok())
            .collect()
    }

    fn retention(&self) -> CacheRetention {
        let completed_sources = self
            .started_sources
            .difference(&self.incomplete_sources)
            .cloned()
            .collect();
        CacheRetention {
            seen_by_source: self.seen_by_source.clone(),
            completed_sources,
        }
    }
}

fn elapsed_millis(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn scan_warning_message(diagnostics: &ScanDiagnostics) -> Option<String> {
    diagnostics.degraded().then(|| diagnostics.summary_line())
}

fn emit_scan_warning_to<F>(diagnostics: &ScanDiagnostics, mut writer: F)
where
    F: FnMut(&str),
{
    if let Some(message) = scan_warning_message(diagnostics) {
        writer(&tr!(
            "警告: {message}。加 --debug 运行，再查看 ccs 日志。",
            "WARNING: {message}. Run with --debug and inspect the ccs log for details."
        ));
    }
}

fn emit_scan_warning(diagnostics: &ScanDiagnostics) {
    emit_scan_warning_to(diagnostics, |message| eprintln!("{message}"));
}

fn scan_summaries_for_interactive(
    result: SessionScanResult,
    source: SessionSourceFilter,
    include_hidden: bool,
) -> Result<Vec<SessionSummary>> {
    emit_scan_warning(&result.diagnostics);
    assemble_query_summaries(
        result.summaries,
        &result.visibility,
        source,
        None,
        include_hidden,
        include_hidden,
        false,
    )
}

fn scan_summaries_for_mutation(result: SessionScanResult) -> Result<Vec<SessionSummary>> {
    emit_scan_warning(&result.diagnostics);
    if result.diagnostics.degraded() {
        anyhow::bail!(tr!(
            "会话没有扫描完整，未做任何改动：{}",
            "session mutation aborted because the source scan was incomplete: {}",
            result.diagnostics.summary_line()
        ));
    }
    Ok(result.summaries)
}

fn attach_scan_diagnostics(
    mut payload: serde_json::Value,
    diagnostics: &ScanDiagnostics,
) -> serde_json::Value {
    if let serde_json::Value::Object(object) = &mut payload {
        object.insert("schema_version".to_string(), json!(1));
        object.insert(
            "diagnostics".to_string(),
            serde_json::to_value(diagnostics).expect("scan diagnostics should serialize"),
        );
    }
    payload
}

#[cfg(debug_assertions)]
fn wait_for_test_cache_merge_gate() -> Result<()> {
    let Some(ready) = env::var_os("CCS_TEST_SESSION_CACHE_MERGE_READY") else {
        return Ok(());
    };
    let Some(release) = env::var_os("CCS_TEST_SESSION_CACHE_MERGE_RELEASE") else {
        anyhow::bail!(
            "CCS_TEST_SESSION_CACHE_MERGE_READY requires CCS_TEST_SESSION_CACHE_MERGE_RELEASE"
        );
    };
    let ready = PathBuf::from(ready);
    let release = PathBuf::from(release);
    fs::write(&ready, b"ready")
        .with_context(|| format!("write test cache merge ready marker {}", ready.display()))?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !release.exists() {
        if Instant::now() >= deadline {
            anyhow::bail!(
                "timed out waiting for test cache merge release marker {}",
                release.display()
            );
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    if env::var_os("CCS_TEST_SESSION_CACHE_MERGE_FAIL").is_some() {
        anyhow::bail!("forced test cache merge failure");
    }
    if env::var_os("CCS_TEST_SESSION_CACHE_HOLD_AFTER_RELEASE").is_some() {
        let Some(hold_release) = env::var_os("CCS_TEST_SESSION_CACHE_HOLD_RELEASE") else {
            anyhow::bail!(
                "CCS_TEST_SESSION_CACHE_HOLD_AFTER_RELEASE requires CCS_TEST_SESSION_CACHE_HOLD_RELEASE"
            );
        };
        let hold_release = PathBuf::from(hold_release);
        let hold_deadline = Instant::now() + Duration::from_secs(30);
        while !hold_release.exists() {
            if Instant::now() >= hold_deadline {
                anyhow::bail!(
                    "timed out waiting for test cache hold release marker {}",
                    hold_release.display()
                );
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    Ok(())
}

/// Scan all sources and retain the legacy summary-only return type.
#[allow(dead_code)]
fn scan_all_session_summaries(
    project_filter: Option<&str>,
    source: SessionSourceFilter,
) -> Result<Vec<SessionSummary>> {
    Ok(scan_all_session_summaries_with_report(project_filter, source)?.summaries)
}

/// Scan all session sources using discovered filesystem roots.
fn scan_all_session_summaries_with_report(
    project_filter: Option<&str>,
    source: SessionSourceFilter,
) -> Result<SessionScanResult> {
    scan_all_session_summaries_with_report_mode(
        project_filter,
        source,
        MaintenanceScanMode::ApplyFileActions,
    )
}

fn scan_all_session_summaries_with_report_mode(
    project_filter: Option<&str>,
    source: SessionSourceFilter,
    maintenance_mode: MaintenanceScanMode,
) -> Result<SessionScanResult> {
    let discovery_started = Instant::now();
    let roots = SessionRoots::discover()?;
    let discovery_ms = elapsed_millis(discovery_started);
    let config_dir = ConfigManager::config_dir()?;
    let mut result = scan_all_session_summaries_with_roots_mode(
        project_filter,
        source,
        &roots,
        &config_dir,
        maintenance_mode,
    )?;
    result.diagnostics.source_discovery_ms = discovery_ms;
    Ok(result)
}

/// Scan all session sources with injected roots and cache configuration.
///
/// This is crate-visible so tests can exercise cold, warm, corrupt-cache, and
/// filesystem-error paths without touching a user's real session directories.
#[allow(dead_code)]
pub(crate) fn scan_all_session_summaries_with_roots(
    project_filter: Option<&str>,
    source: SessionSourceFilter,
    roots: &SessionRoots,
    config_dir: &Path,
) -> Result<SessionScanResult> {
    scan_all_session_summaries_with_roots_mode(
        project_filter,
        source,
        roots,
        config_dir,
        MaintenanceScanMode::ApplyFileActions,
    )
}

fn scan_all_session_summaries_with_roots_mode(
    project_filter: Option<&str>,
    source: SessionSourceFilter,
    roots: &SessionRoots,
    config_dir: &Path,
    maintenance_mode: MaintenanceScanMode,
) -> Result<SessionScanResult> {
    let started = Instant::now();
    let mut diagnostics = ScanDiagnostics::new();
    let (cache, cache_warning) = if source.uses_index_cache() {
        let cache_started = Instant::now();
        let cache_status = SessionIndexCache::load_with_status(config_dir);
        diagnostics.cache_load_ms = elapsed_millis(cache_started);
        let cache_warning = cache_status.warning;
        if let Some(warning) = cache_warning.as_deref() {
            if cache_status.routine_rebuild {
                // An upgrade that changed the cache format rebuilds the index in full and
                // loses nothing, so it stays out of the diagnostics: counting it as an
                // error tells the user to investigate a scan that was never incomplete.
                // The scan-diagnostics target keeps this in the log file without printing
                // to the terminal, so the rebuild stays traceable but invisible. The
                // message is a fixed string and carries no path or user data.
                log::info!(
                    target: crate::logger::SCAN_DIAGNOSTICS_TARGET,
                    "session index cache format changed; rebuilding the index"
                );
            } else {
                diagnostics.record_warning(
                    None,
                    "load",
                    ScanWarningCategory::Cache,
                    Some(config_dir),
                    warning,
                );
            }
        }
        (cache_status.cache, cache_warning)
    } else {
        (SessionIndexCache::empty(), None)
    };

    let mut delta = CacheDelta::default();
    let mut tracker = SourceScanTracker::default();
    let mut summaries = Vec::new();
    // Content fingerprints measured (or cache-trusted) during this scan, so the
    // maintenance pass can classify candidates without re-reading every file.
    let mut scan_fingerprints: HashMap<PathBuf, String> = HashMap::new();

    if source.includes_claude() {
        tracker.begin("claude");
        let scan_started = Instant::now();
        scan_claude_summaries_cached(
            &roots.claude_projects,
            &cache,
            &mut delta,
            &mut tracker,
            &mut summaries,
            &mut diagnostics,
            &mut scan_fingerprints,
            project_filter,
            config_dir,
        )?;
        diagnostics.claude_scan_ms = elapsed_millis(scan_started);
    }
    if source.includes_codex() {
        tracker.begin("codex");
        let scan_started = Instant::now();
        scan_codex_summaries_cached(
            &roots.codex_sessions,
            &roots.codex_history,
            &cache,
            &mut delta,
            &mut tracker,
            &mut summaries,
            &mut diagnostics,
            &mut scan_fingerprints,
            project_filter,
        )?;
        diagnostics.codex_scan_ms = elapsed_millis(scan_started);
    }
    if source.includes_omp() {
        tracker.begin("omp");
        let scan_started = Instant::now();
        scan_omp_summaries_cached(
            &roots.omp_sessions,
            &cache,
            &mut delta,
            &mut tracker,
            &mut summaries,
            &mut diagnostics,
            &mut scan_fingerprints,
            project_filter,
        )?;
        diagnostics.omp_scan_ms = elapsed_millis(scan_started);
    }
    if source.includes_agy() {
        let scan_started = Instant::now();
        scan_agy_summaries(
            &roots.agy_root,
            &mut summaries,
            &mut diagnostics,
            project_filter,
        )?;
        diagnostics.agy_scan_ms = elapsed_millis(scan_started);
    }

    let completed_sources = tracker.completed_sources();
    let retention = tracker.retention();

    #[cfg(debug_assertions)]
    wait_for_test_cache_merge_gate()?;

    let cache_save_started = Instant::now();
    let cache_save_result =
        if completed_sources.is_empty() && delta.upserts.is_empty() && delta.removals.is_empty() {
            Ok(crate::session_cache::CacheMergeReport::default())
        } else {
            merge_scan_with_report(config_dir, &delta, &retention)
        };
    diagnostics.cache_save_ms = elapsed_millis(cache_save_started);
    match cache_save_result {
        Ok(report) => {
            for issue in report.revalidation_issues {
                diagnostics.record_warning_with_kind(
                    None,
                    "merge",
                    ScanWarningCategory::Cache,
                    issue.error_kind,
                    Some(Path::new(&issue.key)),
                    &issue.detail,
                );
            }
        }
        Err(error) => {
            let error_text = format!("{error:#}");
            let duplicate_recovery_warning = match cache_warning.as_deref() {
                Some("cache data invalid") => {
                    error_text.contains("invalid cache requires complete source scans")
                }
                Some("cache version mismatch") => {
                    error_text.contains("version mismatch requires complete source scans")
                }
                _ => false,
            };
            if !duplicate_recovery_warning {
                diagnostics.record_warning_from_error(
                    None,
                    "merge",
                    ScanWarningCategory::Cache,
                    Some(config_dir),
                    &error,
                );
            }
        }
    }

    summaries.sort_by(|a, b| {
        (&b.last_activity, &a.session_id).cmp(&(&a.last_activity, &b.session_id))
    });
    let maintenance_report = if source.uses_index_cache() {
        maintenance_visibility_for_scan(
            &summaries,
            &completed_sources,
            roots,
            config_dir,
            maintenance_mode,
            &scan_fingerprints,
        )?
    } else {
        crate::session_maintenance::MaintenanceReport::default()
    };
    let visibility = maintenance_report.visibility.clone();
    diagnostics.elapsed_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

    Ok(SessionScanResult {
        summaries,
        diagnostics,
        completed_sources,
        visibility,
        maintenance_report,
    })
}

struct CandidateFile {
    path_key: Option<String>,
    file_size: u64,
    mtime_secs: i64,
    content_fingerprint: String,
}

impl CandidateFile {
    fn file_state(&self) -> CacheFileState {
        CacheFileState {
            file_size: self.file_size,
            mtime_secs: self.mtime_secs,
            content_fingerprint: self.content_fingerprint.clone(),
        }
    }
}

fn cache_entry_from_candidate(candidate: &CandidateFile, summary: &SessionSummary) -> CachedEntry {
    CachedEntry {
        file_size: candidate.file_size,
        mtime_secs: candidate.mtime_secs,
        content_fingerprint: candidate.content_fingerprint.clone(),
        source: summary.source.clone(),
        session_id: summary.session_id.clone(),
        title: summary.title.clone(),
        project_name: summary.project_name.clone(),
        project_dir: summary.project_dir.to_string_lossy().to_string(),
        cwd: summary.cwd.clone(),
        message_count: summary.message_count,
        user_message_count: summary.user_message_count,
        assistant_message_count: summary.assistant_message_count,
        first_timestamp: summary.first_timestamp.clone(),
        last_activity: summary.last_activity.clone(),
        has_custom_title: summary.has_custom_title,
        first_prompt_title: summary.first_prompt_title.clone(),
    }
}

fn cache_mtime_from_modified(modified: std::io::Result<std::time::SystemTime>) -> Option<i64> {
    let modified = modified.ok()?;
    let duration = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(duration.as_secs()).ok()
}

/// Fingerprint measured ahead of the serial scan, with the file state it belongs to.
struct PrefetchedFingerprint {
    len: u64,
    modified: std::time::SystemTime,
    fingerprint: FileFingerprint,
}

/// Per-file work done in parallel ahead of the serial scan.
#[derive(Default)]
struct FingerprintPrefetch {
    fingerprints: HashMap<PathBuf, PrefetchedFingerprint>,
    /// Cache keys of the files that passed path validation. The scan validates any other
    /// file itself, so failures are still reported there.
    validated: HashMap<PathBuf, Option<String>>,
}

/// Validate every candidate and hash the recently modified ones.
///
/// Resolving paths takes several system calls per file; one file at a time that was most
/// of what a listing cost.
fn prefetch_candidates(source: &str, files: &[(&Path, &Path)]) -> FingerprintPrefetch {
    use rayon::prelude::*;
    let validated = files
        .par_iter()
        .filter(|(_, path)| path.extension().is_some_and(|extension| extension == "jsonl"))
        .filter(|(root, path)| validate_regular_candidate(root, path).is_ok())
        .map(|(_, path)| (path.to_path_buf(), canonical_utf8_key(path)))
        .collect();
    FingerprintPrefetch {
        fingerprints: prefetch_recent_fingerprints(source, files.iter().map(|(_, path)| *path)),
        validated,
    }
}

/// Hash recently modified session files in parallel.
///
/// Files inside the trust window are re-read unless [`UnchangedFiles`] proves them
/// unchanged; doing that one at a time dominated scan latency. State is captured before hashing; the scan only uses
/// a result whose size and mtime still match, and re-reads the file otherwise. Errors
/// are dropped here so the serial scan hits and reports them itself.
fn prefetch_recent_fingerprints<'a>(
    source: &str,
    paths: impl Iterator<Item = &'a Path>,
) -> HashMap<PathBuf, PrefetchedFingerprint> {
    use rayon::prelude::*;
    let cutoff = fingerprint_trust_cutoff_secs();
    let store = ConfigManager::config_dir()
        .ok()
        .map(|config_dir| config_dir.join(format!("recent-fingerprints-{source}.json")));
    let known: UnchangedFiles<String> = store
        .as_deref()
        .map(UnchangedFiles::load)
        .unwrap_or_default();
    let recent: Vec<(&Path, fs::Metadata, std::time::SystemTime)> = paths
        .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .filter_map(|path| {
            let metadata = fs::symlink_metadata(path).ok()?;
            let modified = metadata.modified().ok()?;
            let mtime_secs = cache_mtime_from_modified(Ok(modified))?;
            (metadata.file_type().is_file() && mtime_secs >= cutoff)
                .then_some((path, metadata, modified))
        })
        .collect();
    let measured: Vec<_> = recent
        .into_par_iter()
        .filter_map(|(path, metadata, modified)| {
            let fingerprint = match known.get(path, &metadata) {
                Some(digest) => FileFingerprint {
                    digest: digest.to_string(),
                    bytes: 0, // nothing was read
                },
                None => fingerprint_file(path).ok()?,
            };
            let after = fs::symlink_metadata(path).ok()?;
            Some((path, metadata, after, modified, fingerprint))
        })
        .collect();

    // Rebuilt from this scan, so files that left the window drop out.
    let mut kept = UnchangedFiles::default();
    for (path, before, after, _, fingerprint) in &measured {
        kept.insert(path, before, after, fingerprint.digest.clone());
    }
    if let Some(store) = store.filter(|_| kept != known) {
        kept.save(&store);
    }
    measured
        .into_iter()
        .map(|(path, before, _, modified, fingerprint)| {
            (
                path.to_path_buf(),
                PrefetchedFingerprint {
                    len: before.len(),
                    modified,
                    fingerprint,
                },
            )
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn inspect_candidate_file(
    root: &Path,
    file_path: &Path,
    filter: &FilterConfig,
    source: &str,
    cache: &SessionIndexCache,
    prefetched: &FingerprintPrefetch,
    tracker: &mut SourceScanTracker,
    diagnostics: &mut ScanDiagnostics,
) -> Option<CandidateFile> {
    if file_path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
        return None;
    }
    diagnostics.files_seen += 1;
    if !filter.should_include(file_path) {
        diagnostics.files_skipped += 1;
        return None;
    }

    let metadata_started = Instant::now();
    let metadata = match fs::symlink_metadata(file_path) {
        Ok(metadata) => metadata,
        Err(error) => {
            tracker.mark_incomplete(source);
            diagnostics.metadata_ms = diagnostics
                .metadata_ms
                .saturating_add(elapsed_millis(metadata_started));
            let error = anyhow::Error::new(error);
            diagnostics.record_warning_from_error(
                Some(source),
                "metadata",
                ScanWarningCategory::Io,
                Some(file_path),
                &error,
            );
            return None;
        }
    };
    if metadata.file_type().is_symlink() {
        diagnostics.files_skipped += 1;
        return None;
    }
    if !metadata.file_type().is_file() {
        tracker.mark_incomplete(source);
        diagnostics.metadata_ms = diagnostics
            .metadata_ms
            .saturating_add(elapsed_millis(metadata_started));
        diagnostics.record_warning_with_kind(
            Some(source),
            "metadata",
            ScanWarningCategory::Io,
            ScanWarningErrorKind::Unknown,
            Some(file_path),
            "candidate is not a regular file",
        );
        return None;
    }
    let validated = prefetched.validated.get(file_path);
    let validation = match validated {
        Some(_) => Ok(()),
        None => validate_regular_candidate(root, file_path),
    };
    if let Err(error) = validation {
        tracker.mark_incomplete(source);
        diagnostics.files_skipped += 1;
        diagnostics.record_warning_from_error(
            Some(source),
            "metadata",
            ScanWarningCategory::Io,
            Some(file_path),
            &error,
        );
        return None;
    }
    diagnostics.bytes_considered = diagnostics.bytes_considered.saturating_add(metadata.len());

    let modified = match metadata.modified() {
        Ok(modified) => modified,
        Err(error) => {
            tracker.mark_incomplete(source);
            diagnostics.metadata_ms = diagnostics
                .metadata_ms
                .saturating_add(elapsed_millis(metadata_started));
            let error = anyhow::Error::new(error);
            diagnostics.record_warning_from_error(
                Some(source),
                "metadata",
                ScanWarningCategory::Io,
                Some(file_path),
                &error,
            );
            return None;
        }
    };
    let mtime_secs = match cache_mtime_from_modified(Ok(modified)) {
        Some(mtime_secs) => mtime_secs,
        None => {
            tracker.mark_incomplete(source);
            diagnostics.metadata_ms = diagnostics
                .metadata_ms
                .saturating_add(elapsed_millis(metadata_started));
            diagnostics.record_warning_with_kind(
                Some(source),
                "metadata",
                ScanWarningCategory::Io,
                ScanWarningErrorKind::Unknown,
                Some(file_path),
                "modified timestamp unavailable; candidate is not cacheable",
            );
            return None;
        }
    };
    diagnostics.metadata_ms = diagnostics
        .metadata_ms
        .saturating_add(elapsed_millis(metadata_started));

    let path_key = validated
        .cloned()
        .unwrap_or_else(|| canonical_utf8_key(file_path));

    // Old files whose size+mtime still match the cache reuse the stored fingerprint
    // without re-reading the file; see FINGERPRINT_TRUST_WINDOW_SECS for the rationale.
    if mtime_secs < fingerprint_trust_cutoff_secs() {
        if let Some(fingerprint) = path_key
            .as_deref()
            .and_then(|key| cache.trusted_fingerprint(key, metadata.len(), mtime_secs))
        {
            return Some(CandidateFile {
                content_fingerprint: fingerprint.to_string(),
                path_key,
                file_size: metadata.len(),
                mtime_secs,
            });
        }
    }

    let fingerprint_started = Instant::now();
    let ready = prefetched
        .fingerprints
        .get(file_path)
        .filter(|ready| ready.len == metadata.len() && ready.modified == modified)
        .map(|ready| ready.fingerprint.clone());
    let fingerprint = match ready.map_or_else(|| fingerprint_file(file_path), Ok) {
        Ok(fingerprint) => fingerprint,
        Err(error) => {
            tracker.mark_incomplete(source);
            diagnostics.fingerprint_ms = diagnostics
                .fingerprint_ms
                .saturating_add(elapsed_millis(fingerprint_started));
            diagnostics.record_warning_from_error(
                Some(source),
                "fingerprint",
                ScanWarningCategory::Io,
                Some(file_path),
                &error,
            );
            return None;
        }
    };
    diagnostics.fingerprint_ms = diagnostics
        .fingerprint_ms
        .saturating_add(elapsed_millis(fingerprint_started));
    diagnostics.fingerprinted_bytes = diagnostics
        .fingerprinted_bytes
        .saturating_add(fingerprint.bytes);

    Some(CandidateFile {
        path_key,
        file_size: metadata.len(),
        mtime_secs,
        content_fingerprint: fingerprint.digest,
    })
}

fn handle_walk_entry(
    result: Result<walkdir::DirEntry, walkdir::Error>,
    source: &str,
    diagnostics: &mut ScanDiagnostics,
) -> Option<walkdir::DirEntry> {
    match result {
        Ok(entry) => Some(entry),
        Err(error) => {
            let path = error.path().map(Path::to_path_buf);
            let error = anyhow::Error::new(error);
            diagnostics.record_warning_from_error(
                Some(source),
                "read_dir",
                ScanWarningCategory::Io,
                path.as_deref(),
                &error,
            );
            None
        }
    }
}

fn root_is_available(root: &Path, source: &str, diagnostics: &mut ScanDiagnostics) -> bool {
    match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            if let Err(error) = validate_directory_root(root) {
                diagnostics.record_warning_from_error(
                    Some(source),
                    "root_boundary",
                    ScanWarningCategory::Io,
                    Some(root),
                    &error,
                );
                false
            } else {
                true
            }
        }
        Ok(metadata) if source == "claude" && metadata.file_type().is_symlink() => true,
        Ok(_) => {
            diagnostics.record_warning_with_kind(
                Some(source),
                "metadata",
                ScanWarningCategory::Io,
                ScanWarningErrorKind::Unknown,
                Some(root),
                "session source root must be a non-symlink directory",
            );
            false
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            let error = anyhow::Error::new(error);
            diagnostics.record_warning_from_error(
                Some(source),
                "metadata",
                ScanWarningCategory::Io,
                Some(root),
                &error,
            );
            false
        }
    }
}

#[cfg(test)]
thread_local! {
    static TEST_REMOVE_BEFORE_PARSE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

#[cfg(test)]
fn set_test_remove_before_parse(path: Option<PathBuf>) {
    TEST_REMOVE_BEFORE_PARSE.with(|value| *value.borrow_mut() = path);
}

#[cfg(test)]
fn run_parser_test_hook(path: &Path) {
    TEST_REMOVE_BEFORE_PARSE.with(|value| {
        if value.borrow().as_deref() == Some(path) {
            let _ = fs::remove_file(path);
            *value.borrow_mut() = None;
        }
    });
}

#[cfg(not(test))]
fn run_parser_test_hook(_path: &Path) {}

fn handle_parser_error(
    source: &str,
    file_path: &Path,
    candidate: &CandidateFile,
    error: &anyhow::Error,
    tracker: &mut SourceScanTracker,
    delta: &mut CacheDelta,
    diagnostics: &mut ScanDiagnostics,
) {
    let error_kind = error_kind_from_error(error);
    let is_io_error = matches!(
        error_kind,
        ScanWarningErrorKind::PermissionDenied
            | ScanWarningErrorKind::NotFound
            | ScanWarningErrorKind::ReadFailed
            | ScanWarningErrorKind::ChangedDuringRead
    );
    if is_io_error {
        tracker.mark_incomplete(source);
        diagnostics.record_warning_from_error(
            Some(source),
            "parse",
            ScanWarningCategory::Io,
            Some(file_path),
            error,
        );
        return;
    }

    if let Some(key) = candidate.path_key.clone() {
        delta.removals.push(CacheRemoval {
            key,
            expected: candidate.file_state(),
        });
    }
    diagnostics.record_warning_with_kind(
        Some(source),
        "parse",
        ScanWarningCategory::Data,
        ScanWarningErrorKind::InvalidData,
        Some(file_path),
        &format!("{error:#}"),
    );
}

/// Scan Claude Code sessions with index cache and diagnostics.
#[allow(clippy::too_many_arguments)]
fn scan_claude_summaries_cached(
    root: &Path,
    cache: &SessionIndexCache,
    delta: &mut CacheDelta,
    tracker: &mut SourceScanTracker,
    summaries: &mut Vec<SessionSummary>,
    diagnostics: &mut ScanDiagnostics,
    scan_fingerprints: &mut HashMap<PathBuf, String>,
    project_filter: Option<&str>,
    config_dir: &Path,
) -> Result<()> {
    use walkdir::WalkDir;

    if !root_is_available(root, "claude", diagnostics) {
        tracker.mark_incomplete("claude");
        return Ok(());
    }
    let filter = FilterConfig::no_size_limit();
    let mut session_map: HashMap<String, SessionSummary> = HashMap::new();

    // A Claude root that cannot be opened is one degraded source, not a fatal
    // scan failure: preserve results from Codex/OMP and any earlier source.
    let mapping_config = match fs::read_to_string(config_dir.join("config.toml")) {
        Ok(text) => toml::from_str::<FilterConfig>(&text).map_err(anyhow::Error::from),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(FilterConfig::default()),
        Err(error) => Err(error.into()),
    };
    let project_entries = mapping_config.and_then(|config| {
        let root_mappings = config.root_mappings()?;
        crate::project_roots::enumerate(root, &root_mappings)
    });
    let project_entries = match project_entries {
        Ok(entries) => entries,
        Err(error) => {
            tracker.mark_incomplete("claude");
            diagnostics.record_warning_from_error(
                Some("claude"),
                "project_mapping",
                ScanWarningCategory::Io,
                Some(root),
                &error,
            );
            return Ok(());
        }
    };
    use rayon::prelude::*;
    let walked: Vec<_> = project_entries
        .into_par_iter()
        .filter(|project| !project.project_dir.starts_with('.'))
        .map(|project| {
            let entries: Vec<_> = WalkDir::new(&project.physical_root)
                .follow_links(false)
                .into_iter()
                .collect();
            (project, entries)
        })
        .collect();
    let prefetch_started = Instant::now();
    let files: Vec<(&Path, &Path)> = walked
        .iter()
        .flat_map(|(project, entries)| {
            entries
                .iter()
                .flatten()
                .map(|entry| (project.physical_root.as_path(), entry.path()))
        })
        .collect();
    let prefetched = prefetch_candidates("claude", &files);
    diagnostics.fingerprint_ms = diagnostics
        .fingerprint_ms
        .saturating_add(elapsed_millis(prefetch_started));

    for (project, entries) in walked {
        let project_path = project.physical_root;
        let dir_name = project.project_dir.as_str();

        let mut dir_project_name: Option<String> = None;
        for entry in entries {
            if entry.is_err() {
                tracker.mark_incomplete("claude");
            }
            let Some(entry) = handle_walk_entry(entry, "claude", diagnostics) else {
                continue;
            };
            let file_path = entry.path();
            let Some(candidate) = inspect_candidate_file(
                &project_path,
                file_path,
                &filter,
                "claude",
                cache,
                &prefetched,
                tracker,
                diagnostics,
            ) else {
                continue;
            };
            scan_fingerprints.insert(
                file_path.to_path_buf(),
                candidate.content_fingerprint.clone(),
            );
            if let Some(path_key) = candidate.path_key.as_ref() {
                tracker.seen("claude", path_key.clone());
                if let Some(summary) = cache.lookup_with_fingerprint(
                    path_key,
                    file_path,
                    candidate.file_size,
                    candidate.mtime_secs,
                    &candidate.content_fingerprint,
                ) {
                    diagnostics.cache_hits += 1;
                    if dir_project_name.is_none() {
                        dir_project_name = Some(summary.project_name.clone());
                    }
                    if project_filter
                        .is_some_and(|name| !project_name_matches(&summary.project_name, name))
                        || !is_valid_session_summary(&summary)
                    {
                        diagnostics.files_skipped += 1;
                        continue;
                    }
                    session_map
                        .entry(summary.session_id.clone())
                        .and_modify(|existing| {
                            if summary.message_count > existing.message_count {
                                *existing = summary.clone();
                            }
                        })
                        .or_insert(summary);
                    continue;
                }
                diagnostics.cache_misses += 1;
            }

            let parse_started = Instant::now();
            diagnostics.parsed_bytes = diagnostics.parsed_bytes.saturating_add(candidate.file_size);
            run_parser_test_hook(file_path);
            match ConversationSession::from_file_with_report(file_path) {
                Ok(outcome) => {
                    diagnostics.parse_ms = diagnostics
                        .parse_ms
                        .saturating_add(elapsed_millis(parse_started));
                    diagnostics.files_parsed += 1;
                    let malformed_lines = outcome.malformed_lines;
                    let session = outcome.value;
                    if malformed_lines > 0 {
                        tracker.mark_incomplete("claude");
                        if let Some(key) = candidate.path_key.clone() {
                            delta.removals.push(CacheRemoval {
                                key,
                                expected: candidate.file_state(),
                            });
                        }
                        diagnostics.record_warning(
                            Some("claude"),
                            "parse",
                            ScanWarningCategory::Data,
                            Some(file_path),
                            &format!("partial parse malformed_lines={malformed_lines}"),
                        );
                    }
                    if dir_project_name.is_none() {
                        dir_project_name = session.project_name().map(str::to_string);
                    }
                    let project_name = dir_project_name.clone().unwrap_or_else(|| {
                        if dir_name.ends_with('-') {
                            dir_name.to_string()
                        } else {
                            extract_project_name(dir_name).to_string()
                        }
                    });
                    let mut summary =
                        SessionSummary::from_session(&session, &project_name, &project_path);
                    summary.file_size = candidate.file_size;
                    if malformed_lines == 0 {
                        if let Some(key) = candidate.path_key.clone() {
                            delta.upserts.push(CacheUpsert {
                                key,
                                expected: candidate.file_state(),
                                entry: cache_entry_from_candidate(&candidate, &summary),
                            });
                        }
                    }
                    if project_filter
                        .is_some_and(|name| !project_name_matches(&summary.project_name, name))
                        || !is_valid_session_summary(&summary)
                    {
                        diagnostics.files_skipped += 1;
                        continue;
                    }
                    session_map
                        .entry(summary.session_id.clone())
                        .and_modify(|existing| {
                            if summary.message_count > existing.message_count {
                                *existing = summary.clone();
                            }
                        })
                        .or_insert(summary);
                }
                Err(error) => {
                    diagnostics.parse_ms = diagnostics
                        .parse_ms
                        .saturating_add(elapsed_millis(parse_started));
                    handle_parser_error(
                        "claude",
                        file_path,
                        &candidate,
                        &error,
                        tracker,
                        delta,
                        diagnostics,
                    );
                }
            }
        }
    }

    summaries.extend(session_map.into_values());
    Ok(())
}

/// Scan Codex sessions with index cache and diagnostics.
#[allow(clippy::too_many_arguments)]
fn scan_codex_summaries_cached(
    sessions_root: &Path,
    history_path: &Path,
    cache: &SessionIndexCache,
    delta: &mut CacheDelta,
    tracker: &mut SourceScanTracker,
    summaries: &mut Vec<SessionSummary>,
    diagnostics: &mut ScanDiagnostics,
    scan_fingerprints: &mut HashMap<PathBuf, String>,
    project_filter: Option<&str>,
) -> Result<()> {
    use walkdir::WalkDir;

    if !root_is_available(sessions_root, "codex", diagnostics) {
        tracker.mark_incomplete("codex");
        return Ok(());
    }
    let filter = FilterConfig::no_size_limit();
    let titles = match load_codex_history_titles(history_path) {
        Ok(titles) => titles,
        Err(error) => {
            diagnostics.record_warning_from_error(
                Some("codex"),
                "read",
                ScanWarningCategory::Io,
                Some(history_path),
                &error,
            );
            HashMap::new()
        }
    };

    let entries: Vec<_> = WalkDir::new(sessions_root).follow_links(false).into_iter().collect();
    let files: Vec<(&Path, &Path)> = entries
        .iter()
        .flatten()
        .map(|entry| (sessions_root, entry.path()))
        .collect();
    let prefetch_started = Instant::now();
    let prefetched = prefetch_candidates("codex", &files);
    diagnostics.fingerprint_ms = diagnostics
        .fingerprint_ms
        .saturating_add(elapsed_millis(prefetch_started));

    for entry in entries {
        if entry.is_err() {
            tracker.mark_incomplete("codex");
        }
        let Some(entry) = handle_walk_entry(entry, "codex", diagnostics) else {
            continue;
        };
        let file_path = entry.path();
        let Some(candidate) = inspect_candidate_file(
            sessions_root,
            file_path,
            &filter,
            "codex",
            cache,
            &prefetched,
            tracker,
            diagnostics,
        ) else {
            continue;
        };
        scan_fingerprints.insert(
            file_path.to_path_buf(),
            candidate.content_fingerprint.clone(),
        );
        if let Some(path_key) = candidate.path_key.as_ref() {
            tracker.seen("codex", path_key.clone());
            if let Some(summary) = cache.lookup_with_fingerprint(
                path_key,
                file_path,
                candidate.file_size,
                candidate.mtime_secs,
                &candidate.content_fingerprint,
            ) {
                diagnostics.cache_hits += 1;
                if project_filter
                    .is_some_and(|name| !project_name_matches(&summary.project_name, name))
                {
                    diagnostics.files_skipped += 1;
                } else if is_valid_session_summary(&summary) {
                    summaries.push(summary);
                } else {
                    diagnostics.files_skipped += 1;
                }
                continue;
            }
            diagnostics.cache_misses += 1;
        }

        let parse_started = Instant::now();
        diagnostics.parsed_bytes = diagnostics.parsed_bytes.saturating_add(candidate.file_size);
        run_parser_test_hook(file_path);
        match CodexSession::from_file_with_report(file_path) {
            Ok(outcome) => {
                diagnostics.parse_ms = diagnostics
                    .parse_ms
                    .saturating_add(elapsed_millis(parse_started));
                diagnostics.files_parsed += 1;
                let malformed_lines = outcome.malformed_lines;
                let session = outcome.value;
                let project_name = session.project_name().unwrap_or("codex");
                let title = session.title(titles.get(&session.session_id).map(String::as_str));
                let mut summary = SessionSummary::from_codex_session(&session, project_name, title);
                summary.file_size = candidate.file_size;
                if malformed_lines > 0 {
                    tracker.mark_incomplete("codex");
                    if let Some(key) = candidate.path_key.clone() {
                        delta.removals.push(CacheRemoval {
                            key,
                            expected: candidate.file_state(),
                        });
                    }
                    diagnostics.record_warning(
                        Some("codex"),
                        "parse",
                        ScanWarningCategory::Data,
                        Some(file_path),
                        &format!("partial parse malformed_lines={malformed_lines}"),
                    );
                } else if let Some(key) = candidate.path_key.clone() {
                    delta.upserts.push(CacheUpsert {
                        key,
                        expected: candidate.file_state(),
                        entry: cache_entry_from_candidate(&candidate, &summary),
                    });
                }
                if project_filter
                    .is_some_and(|name| !project_name_matches(&summary.project_name, name))
                {
                    diagnostics.files_skipped += 1;
                } else if is_valid_session_summary(&summary) {
                    summaries.push(summary);
                } else {
                    diagnostics.files_skipped += 1;
                }
            }
            Err(error) => {
                diagnostics.parse_ms = diagnostics
                    .parse_ms
                    .saturating_add(elapsed_millis(parse_started));
                handle_parser_error(
                    "codex",
                    file_path,
                    &candidate,
                    &error,
                    tracker,
                    delta,
                    diagnostics,
                );
            }
        }
    }
    Ok(())
}

/// Scan OMP sessions with index cache and diagnostics.
#[allow(clippy::too_many_arguments)]
fn scan_omp_summaries_cached(
    root: &Path,
    cache: &SessionIndexCache,
    delta: &mut CacheDelta,
    tracker: &mut SourceScanTracker,
    summaries: &mut Vec<SessionSummary>,
    diagnostics: &mut ScanDiagnostics,
    scan_fingerprints: &mut HashMap<PathBuf, String>,
    project_filter: Option<&str>,
) -> Result<()> {
    use walkdir::WalkDir;

    if !root_is_available(root, "omp", diagnostics) {
        tracker.mark_incomplete("omp");
        return Ok(());
    }
    let filter = FilterConfig::no_size_limit();

    let entries: Vec<_> = WalkDir::new(root).follow_links(false).into_iter().collect();
    let files: Vec<(&Path, &Path)> = entries
        .iter()
        .flatten()
        .map(|entry| (root, entry.path()))
        .collect();
    let prefetch_started = Instant::now();
    let prefetched = prefetch_candidates("omp", &files);
    diagnostics.fingerprint_ms = diagnostics
        .fingerprint_ms
        .saturating_add(elapsed_millis(prefetch_started));

    for entry in entries {
        if entry.is_err() {
            tracker.mark_incomplete("omp");
        }
        let Some(entry) = handle_walk_entry(entry, "omp", diagnostics) else {
            continue;
        };
        let file_path = entry.path();
        let Some(candidate) =
            inspect_candidate_file(
                root,
                file_path,
                &filter,
                "omp",
                cache,
                &prefetched,
                tracker,
                diagnostics,
            )
        else {
            continue;
        };
        scan_fingerprints.insert(
            file_path.to_path_buf(),
            candidate.content_fingerprint.clone(),
        );
        let cached_summary = candidate.path_key.as_ref().and_then(|path_key| {
            tracker.seen("omp", path_key.clone());
            let summary = cache.lookup_with_fingerprint(
                path_key,
                file_path,
                candidate.file_size,
                candidate.mtime_secs,
                &candidate.content_fingerprint,
            );
            if summary.is_some() {
                diagnostics.cache_hits += 1;
            } else {
                diagnostics.cache_misses += 1;
            }
            summary
        });

        let summary = if let Some(summary) = cached_summary {
            summary
        } else {
            let parse_started = Instant::now();
            diagnostics.parsed_bytes = diagnostics.parsed_bytes.saturating_add(candidate.file_size);
            run_parser_test_hook(file_path);
            match OmpSession::from_file_with_report(file_path) {
                Ok(outcome) => {
                    diagnostics.parse_ms = diagnostics
                        .parse_ms
                        .saturating_add(elapsed_millis(parse_started));
                    diagnostics.files_parsed += 1;
                    let malformed_lines = outcome.malformed_lines;
                    let session = outcome.value;
                    let project_name = session.project_name().unwrap_or_else(|| {
                        file_path
                            .parent()
                            .and_then(|path| path.file_name())
                            .and_then(|name| name.to_str())
                            .unwrap_or("omp")
                            .to_string()
                    });
                    let mut summary = SessionSummary::from_omp_session(&session, &project_name);
                    summary.file_size = candidate.file_size;
                    if malformed_lines > 0 {
                        tracker.mark_incomplete("omp");
                        if let Some(key) = candidate.path_key.clone() {
                            delta.removals.push(CacheRemoval {
                                key,
                                expected: candidate.file_state(),
                            });
                        }
                        diagnostics.record_warning(
                            Some("omp"),
                            "parse",
                            ScanWarningCategory::Data,
                            Some(file_path),
                            &format!("partial parse malformed_lines={malformed_lines}"),
                        );
                    } else if let Some(key) = candidate.path_key.clone() {
                        delta.upserts.push(CacheUpsert {
                            key,
                            expected: candidate.file_state(),
                            entry: cache_entry_from_candidate(&candidate, &summary),
                        });
                    }
                    summary
                }
                Err(error) => {
                    diagnostics.parse_ms = diagnostics
                        .parse_ms
                        .saturating_add(elapsed_millis(parse_started));
                    handle_parser_error(
                        "omp",
                        file_path,
                        &candidate,
                        &error,
                        tracker,
                        delta,
                        diagnostics,
                    );
                    continue;
                }
            }
        };

        if project_filter.is_some_and(|name| !project_name_matches(&summary.project_name, name)) {
            diagnostics.files_skipped += 1;
        } else if is_valid_session_summary(&summary) {
            summaries.push(summary);
        } else {
            diagnostics.files_skipped += 1;
        }
    }
    Ok(())
}

/// Parse the transcripts a scan is about to need in parallel; there is no index for them,
/// so every command reads them all. The scan parses what is missing here itself.
fn prefetch_agy_transcripts(
    agy_root: &Path,
    db_rows: &[crate::agy::AgyDbSummary],
    project_filter: Option<&str>,
) -> HashMap<PathBuf, Result<ParseOutcome<AgySession>>> {
    use rayon::prelude::*;
    let known: HashSet<&str> = db_rows
        .iter()
        .map(|db| db.conversation_id.as_str())
        .collect();
    let mut ids: Vec<String> = db_rows
        .iter()
        .filter(|db| project_filter.is_none_or(|name| project_name_matches(&db.project_name, name)))
        .map(|db| db.conversation_id.clone())
        .collect();
    let brain_dir = agy_brain_dir(agy_root);
    if fs::symlink_metadata(&brain_dir).is_ok_and(|metadata| metadata.is_dir()) {
        ids.extend(
            fs::read_dir(&brain_dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|id| !id.starts_with('.') && !known.contains(id.as_str())),
        );
    }
    ids.into_par_iter()
        .filter_map(|id| {
            let (_, path) = resolve_transcript_paths(agy_root, &id)?;
            let outcome = AgySession::from_file_with_report(&path);
            Some((path, outcome))
        })
        .collect()
}

/// Scan Google Antigravity CLI (`agy`) sessions from `conversation_summaries.db` and
/// `brain/<id>/.system_generated/logs/transcript*.jsonl`.
///
/// Missing `~/.gemini/antigravity-cli` or missing database files are silently skipped so
/// environments without `agy` installed see no errors or warnings.
fn scan_agy_summaries(
    agy_root: &Path,
    summaries: &mut Vec<SessionSummary>,
    diagnostics: &mut ScanDiagnostics,
    project_filter: Option<&str>,
) -> Result<()> {
    match fs::symlink_metadata(agy_root) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
        Ok(_) => {
            diagnostics.record_warning_with_kind(
                Some("agy"),
                "metadata",
                ScanWarningCategory::Io,
                ScanWarningErrorKind::Unknown,
                Some(agy_root),
                "agy root must be a non-symlink directory",
            );
            return Ok(());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            let error = anyhow::Error::new(error);
            diagnostics.record_warning_from_error(
                Some("agy"),
                "metadata",
                ScanWarningCategory::Io,
                Some(agy_root),
                &error,
            );
            return Ok(());
        }
    }

    let db_path = agy_db_path(agy_root);
    let db_rows = match load_db_summaries(&db_path) {
        Ok(rows) => rows,
        Err(error) => {
            diagnostics.record_warning_from_error(
                Some("agy"),
                "read",
                ScanWarningCategory::Io,
                Some(&db_path),
                &error,
            );
            Vec::new()
        }
    };

    let mut parsed = prefetch_agy_transcripts(agy_root, &db_rows, project_filter);
    let mut parse = |path: &Path| {
        parsed
            .remove(path)
            .unwrap_or_else(|| AgySession::from_file_with_report(path))
    };
    let mut seen_ids: HashSet<String> = HashSet::new();

    for db in db_rows {
        seen_ids.insert(db.conversation_id.clone());
        if project_filter.is_some_and(|name| !project_name_matches(&db.project_name, name)) {
            diagnostics.files_skipped += 1;
            continue;
        }

        if let Some((show_path, summary_path)) =
            resolve_transcript_paths(agy_root, &db.conversation_id)
        {
            diagnostics.files_seen += 1;
            let parse_started = Instant::now();
            if let Ok(meta) = fs::metadata(&summary_path) {
                diagnostics.bytes_considered =
                    diagnostics.bytes_considered.saturating_add(meta.len());
                diagnostics.parsed_bytes = diagnostics.parsed_bytes.saturating_add(meta.len());
            }
            match parse(&summary_path) {
                Ok(outcome) => {
                    diagnostics.parse_ms = diagnostics
                        .parse_ms
                        .saturating_add(elapsed_millis(parse_started));
                    diagnostics.files_parsed += 1;
                    if outcome.malformed_lines > 0 {
                        diagnostics.record_warning(
                            Some("agy"),
                            "parse",
                            ScanWarningCategory::Data,
                            Some(&summary_path),
                            &format!("partial parse malformed_lines={}", outcome.malformed_lines),
                        );
                    }
                    let summary =
                        SessionSummary::from_agy_session(&outcome.value, show_path, Some(&db));
                    if is_valid_session_summary(&summary) {
                        summaries.push(summary);
                    } else {
                        diagnostics.files_skipped += 1;
                    }
                }
                Err(error) => {
                    diagnostics.parse_ms = diagnostics
                        .parse_ms
                        .saturating_add(elapsed_millis(parse_started));
                    diagnostics.record_warning_from_error(
                        Some("agy"),
                        "parse",
                        ScanWarningCategory::Data,
                        Some(&summary_path),
                        &error,
                    );
                    let fallback = SessionSummary::from_agy_db_only(&db, &db_path);
                    if is_valid_session_summary(&fallback) {
                        summaries.push(fallback);
                    } else {
                        diagnostics.files_skipped += 1;
                    }
                }
            }
        } else {
            let summary = SessionSummary::from_agy_db_only(&db, &db_path);
            if is_valid_session_summary(&summary) {
                diagnostics.files_seen += 1;
                summaries.push(summary);
            } else {
                diagnostics.files_skipped += 1;
            }
        }
    }

    // Fallback scan for brain transcripts that are not present in conversation_summaries.db
    // (for example, when the DB is absent or a session has not flushed to SQLite yet).
    let brain_dir = agy_brain_dir(agy_root);
    if matches!(
        fs::symlink_metadata(&brain_dir),
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink()
    ) {
        if let Ok(entries) = fs::read_dir(&brain_dir) {
            for entry in entries.flatten() {
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if !file_type.is_dir() || file_type.is_symlink() {
                    continue;
                }
                let Some(conv_id) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                if conv_id.starts_with('.') || !seen_ids.insert(conv_id.clone()) {
                    continue;
                }
                let Some((show_path, summary_path)) = resolve_transcript_paths(agy_root, &conv_id)
                else {
                    continue;
                };
                diagnostics.files_seen += 1;
                let parse_started = Instant::now();
                match parse(&summary_path) {
                    Ok(outcome) => {
                        diagnostics.parse_ms = diagnostics
                            .parse_ms
                            .saturating_add(elapsed_millis(parse_started));
                        diagnostics.files_parsed += 1;
                        if outcome.malformed_lines > 0 {
                            diagnostics.record_warning(
                                Some("agy"),
                                "parse",
                                ScanWarningCategory::Data,
                                Some(&summary_path),
                                &format!(
                                    "partial parse malformed_lines={}",
                                    outcome.malformed_lines
                                ),
                            );
                        }
                        let summary =
                            SessionSummary::from_agy_session(&outcome.value, show_path, None);
                        if project_filter
                            .is_some_and(|name| !project_name_matches(&summary.project_name, name))
                            || !is_valid_session_summary(&summary)
                        {
                            diagnostics.files_skipped += 1;
                        } else {
                            summaries.push(summary);
                        }
                    }
                    Err(error) => {
                        diagnostics.parse_ms = diagnostics
                            .parse_ms
                            .saturating_add(elapsed_millis(parse_started));
                        diagnostics.record_warning_from_error(
                            Some("agy"),
                            "parse",
                            ScanWarningCategory::Data,
                            Some(&summary_path),
                            &error,
                        );
                    }
                }
            }
        }
    }

    Ok(())
}

/// Get filtered (invalid) sessions for cleanup
pub fn get_filtered_sessions(project: &ProjectSummary) -> Result<Vec<SessionSummary>> {
    let filter = FilterConfig::no_size_limit();
    let sessions = discover_sessions(&project.dir_path, &filter)?;

    let filtered: Vec<SessionSummary> = sessions
        .iter()
        .map(|s| SessionSummary::from_session(s, &project.name, &project.dir_path))
        .filter(|s| !is_valid_session_summary(s))
        .collect();

    Ok(filtered)
}

/// Build project summaries by grouping sessions by project_name
fn build_projects_from_sessions(sessions: &[SessionSummary]) -> Vec<ProjectSummary> {
    let mut map: std::collections::HashMap<String, (PathBuf, usize, Option<String>)> =
        std::collections::HashMap::new();

    for s in sessions {
        let entry = map
            .entry(s.project_name.clone())
            .or_insert_with(|| (s.project_dir.clone(), 0, None));
        entry.1 += 1;
        if s.last_activity > entry.2 {
            entry.2 = s.last_activity.clone();
        }
    }

    let mut projects: Vec<ProjectSummary> = map
        .into_iter()
        .map(|(name, (dir_path, count, last))| ProjectSummary {
            name,
            dir_path,
            session_count: count,
            last_activity: last,
        })
        .collect();

    projects.sort_by(|a, b| {
        (&b.last_activity, &a.name).cmp(&(&a.last_activity, &b.name))
    });
    projects
}

/// Match the current directory's basename against an in-memory project list.
///
/// Interactive mode already holds the projects from the cached scan; resolving the
/// current project here avoids `detect_current_project`'s full legacy re-scan.
fn find_project_by_dir_name(projects: &[ProjectSummary], cwd: &Path) -> Option<ProjectSummary> {
    let name = cwd.file_name().and_then(|n| n.to_str())?;
    if name.is_empty() {
        return None;
    }
    projects.iter().find(|p| p.name == name).cloned()
}

/// Count cleanup-eligible (invalid) sessions for one Claude project directory.
///
/// Returns 0 without touching the filesystem when `dir_path` is outside the Claude
/// root: codex/omp-backed projects must not be fed to the Claude parser.
fn claude_filtered_session_count_in(project: &ProjectSummary, claude_root: &Path) -> usize {
    if !project.dir_path.starts_with(claude_root) {
        return 0;
    }
    get_filtered_sessions(project)
        .map(|filtered| filtered.len())
        .unwrap_or(0)
}

/// Append a custom-title entry to a session file.
///
/// This is a private low-level file operation. Callers with a session summary
/// must use [`rename_session_with_guard`] so source capabilities are enforced.
fn append_custom_title_entry(file_path: &Path, session_id: &str, new_title: &str) -> Result<()> {
    use std::io::Write;

    let entry = json!({
        "type": "custom-title",
        "customTitle": new_title,
        "sessionId": session_id,
    });

    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(file_path)
        .with_context(|| {
            tr!(
                "打不开文件：{}",
                "Failed to open file: {}",
                file_path.display()
            )
        })?;

    writeln!(file, "{}", serde_json::to_string(&entry)?).with_context(|| {
        tr!(
            "写入文件失败：{}",
            "Failed to write to file: {}",
            file_path.display()
        )
    })?;

    Ok(())
}

/// Rename a session after checking the source capability.
fn rename_session_with_guard(session: &SessionSummary, new_title: &str) -> Result<()> {
    ensure_can_rename(session)?;
    ensure_path_within_claude_projects(&session.file_path)?;
    append_custom_title_entry(&session.file_path, &session.session_id, new_title)
}

/// Delete a session file after checking the source capability.
fn delete_local_session(session: &SessionSummary) -> Result<()> {
    ensure_can_delete(session)?;
    ensure_path_within_claude_projects(&session.file_path)?;
    delete_session_file(&session.file_path)
}

/// Delete a session file from the local filesystem only.
///
/// This is a private low-level file operation: it removes the `.jsonl` file
/// and does not touch the sync repo, write a tombstone, or commit.
fn delete_session_file(file_path: &Path) -> Result<()> {
    fs::remove_file(file_path).with_context(|| {
        tr!(
            "删除文件失败：{}",
            "Failed to delete file: {}",
            file_path.display()
        )
    })?;
    Ok(())
}

fn ensure_path_within_root(file_path: &Path, root: &Path) -> Result<()> {
    // A root that cannot be resolved contains nothing, so deny instead of surfacing a
    // resolution error. This is a security guard: its failure mode must be refusal.
    let Ok(canonical_root) = fs::canonicalize(root) else {
        anyhow::bail!(
            "Raw session mutation is only allowed inside Claude projects: {}",
            file_path.display()
        );
    };
    let canonical_file = fs::canonicalize(file_path)
        .with_context(|| format!("Failed to resolve session path: {}", file_path.display()))?;

    if !canonical_file.starts_with(&canonical_root) {
        anyhow::bail!(
            "Raw session mutation is only allowed inside Claude projects: {}",
            file_path.display()
        );
    }

    Ok(())
}

fn ensure_path_within_claude_projects(file_path: &Path) -> Result<()> {
    let root = claude_projects_dir()?;
    ensure_path_within_root(file_path, &root)
}

/// Rename a raw Claude session file after validating its project-root containment.
#[allow(dead_code)] // Deprecated public raw-path API retained for downstream compatibility; guarded by tests.
#[deprecated(note = "use source-aware session handlers")]
pub fn rename_session(file_path: &Path, session_id: &str, new_title: &str) -> Result<()> {
    ensure_path_within_claude_projects(file_path)?;
    append_custom_title_entry(file_path, session_id, new_title)
}

/// Delete a raw Claude session file after validating its project-root containment.
#[allow(dead_code)] // Deprecated public raw-path API retained for downstream compatibility; guarded by tests.
#[deprecated(note = "use source-aware session handlers")]
pub fn delete_session(file_path: &Path) -> Result<()> {
    ensure_path_within_claude_projects(file_path)?;
    delete_session_file(file_path)
}

/// Compute the path of a session file relative to the sync repo's `projects/`
/// directory, mirroring [`crate::sync::push`]'s `compute_relative_path` logic
/// but operating on a [`SessionSummary`] instead of a [`ConversationSession`].
///
/// Returns `None` when the session is not under `~/.claude/projects/`
/// (e.g. Codex sessions, which are not synced and have no repo representation).
fn repo_relative_path(session: &SessionSummary, filter: &FilterConfig) -> Result<Option<PathBuf>> {
    let claude_dir = claude_projects_dir()?;
    repo_relative_path_from_root(session, filter, &claude_dir)
}

fn repo_relative_path_from_root(
    session: &SessionSummary,
    filter: &FilterConfig,
    claude_dir: &Path,
) -> Result<Option<PathBuf>> {
    // Codex, OMP, and Agy sessions live outside ~/.claude/projects/ and are not synced.
    if session.source == "codex" || session.source == "omp" || session.source == "agy" {
        return Ok(None);
    }

    let filename = session
        .file_path
        .file_name()
        .context("session path has no filename")?;
    let relative = if filter.use_project_name_only {
        safe_project_relative_path(&session.project_name, filename)?
    } else {
        safe_relative_path_within_root(claude_dir, &session.file_path)?
    };
    Ok(Some(relative))
}

/// Build a [`DeletionRecord`] for a session, without persisting it.
fn build_deletion_record(
    session: &SessionSummary,
    repo_rel: &Path,
    reason: DeleteReason,
) -> DeletionRecord {
    DeletionRecord {
        session_id: session.session_id.clone(),
        repo_relative_path: repo_rel.to_string_lossy().to_string(),
        project_name: session.project_name.clone(),
        source: session.source.clone(),
        deleted_at: chrono::Utc::now().to_rfc3339(),
        device: ConfigSyncSettings::default().get_device_name(),
        reason,
    }
}

fn sync_repo_file_exists_safely(
    sync_repo_path: &Path,
    projects_dir: &Path,
    relative: &Path,
) -> Result<bool> {
    match fs::symlink_metadata(projects_dir) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to inspect sync projects root: {}",
                    projects_dir.display()
                )
            })
        }
    }

    let canonical_root = validate_sync_projects_root(sync_repo_path, projects_dir)?;
    let candidate = safe_join_within_sync_projects_root(sync_repo_path, projects_dir, relative)?;
    if !candidate.exists() {
        return Ok(false);
    }
    validate_regular_candidate(&canonical_root, &candidate)?;
    Ok(true)
}

fn remove_sync_repo_file(
    sync_repo_path: &Path,
    projects_dir: &Path,
    relative: &Path,
) -> Result<bool> {
    if !sync_repo_file_exists_safely(sync_repo_path, projects_dir, relative)? {
        return Ok(false);
    }

    // Rebuild and revalidate the root-relative candidate immediately before
    // unlinking it. Same-UID replacement between checks and unlink remains the
    // documented TOCTOU residual.
    let canonical_root = validate_sync_projects_root(sync_repo_path, projects_dir)?;
    let candidate = safe_join_within_sync_projects_root(sync_repo_path, projects_dir, relative)?;
    validate_regular_candidate(&canonical_root, &candidate)?;
    fs::remove_file(&candidate)
        .with_context(|| format!("failed to remove sync-repo file: {}", relative.display()))?;
    Ok(true)
}

/// Delete a single session: remove the local file, and for synced sessions
/// also remove the sync-repo copy, register a tombstone, and commit.
///
/// This is the unified entry point for intentional deletions. It makes the
/// deletion atomic across the local tree and the sync repo, and records the
/// intent so other devices can distinguish it from accidental loss.
///
/// Only sources with delete capability may use this entry point.
///
/// `reason` drives both the tombstone entry and the commit message prefix.
pub fn delete_session_with_commit(session: &SessionSummary, reason: DeleteReason) -> Result<()> {
    ensure_can_delete(session)?;
    ensure_path_within_claude_projects(&session.file_path)?;

    let filter = FilterConfig::load()?;
    // Compute the repository-relative path before deleting the local file;
    // full-layout validation needs the source file to still exist.
    let repo_rel = repo_relative_path(session, &filter)?;

    // 1. Sources without a sync-repo representation need no further work.
    let Some(repo_rel) = repo_rel else {
        delete_local_session(session)?;
        log::debug!(
            "Session {} is not synced (source={}); local file only removed",
            session.session_id,
            session.source
        );
        return Ok(());
    };

    let state = SyncState::load()?;

    // Deletion touches the local file, the repo copy and the tombstone registry
    // as one unit, so the lock is taken before the first mutation. Unlike a
    // push, a busy repository must NOT be treated as success here: the user
    // explicitly asked for this session to go away, and silently skipping would
    // report a deletion that never happened.
    let _repo_lock = match crate::sync::repo_lock::RepoLock::acquire(&state.sync_repo_path)? {
        crate::sync::repo_lock::RepoLockOutcome::Acquired(lock) => lock,
        crate::sync::repo_lock::RepoLockOutcome::Busy => {
            bail!(tr!(
                "另一个同步正在进行，未删除会话；请稍后重试",
                "Another sync is running; the session was not deleted. Try again later"
            ))
        }
    };
    crate::sync::scope::ensure_files(&state, &filter, [repo_rel.clone()])
        .with_context(|| tr!("未删除会话", "The session was not deleted"))?;

    let projects_dir = state.sync_repo_path.join(&filter.sync_subdirectory);
    // Validate the untrusted sync root before changing the local file. This
    // prevents a malformed checkout from causing a partial delete.
    let repo_file_present =
        sync_repo_file_exists_safely(&state.sync_repo_path, &projects_dir, &repo_rel)?;

    // 2. Always remove the local file after the sync-repo boundary preflight.
    delete_local_session(session)?;

    // 3. Remove the sync-repo copy if present. Missing is fine (e.g. never
    //    pushed yet) — the tombstone still records the intent.
    if repo_file_present {
        if let Err(e) = remove_sync_repo_file(&state.sync_repo_path, &projects_dir, &repo_rel) {
            log::warn!(
                "Failed to remove sync-repo copy {}: {}",
                repo_rel.display(),
                e
            );
        }
    }

    // 4. Register the tombstone.
    let record = build_deletion_record(session, &repo_rel, reason.clone());
    let mut registry = TombstoneRegistry::load(&state.sync_repo_path)?;
    registry.add(record);
    registry.save(&state.sync_repo_path)?;

    // 5. Commit the deletion + tombstone together.
    let repo = scm::open(&state.sync_repo_path)?;
    repo.stage_all()?;
    if repo.has_changes()? {
        let message = format!(
            "delete(session): {} {}",
            reason.as_str(),
            session.session_id
        );
        repo.commit(&message)?;
        log::info!("Committed session deletion: {}", message);
    }

    Ok(())
}

/// Remove a session's local file and sync-repo copy, returning a tombstone
/// record for the caller to batch-persist.
///
/// Unlike [`delete_session_with_commit`], this does NOT save the tombstone
/// registry or commit — the caller is expected to accumulate records and
/// perform a single save + commit at the end (used by batch cleanup so the
/// history gets one commit instead of N).
///
/// Returns `None` when the local file could not be removed (the session is
/// left untouched and the caller can continue with the rest).
fn remove_session_for_batch(
    session: &SessionSummary,
    reason: DeleteReason,
    filter: &FilterConfig,
    state: &SyncState,
) -> Result<Option<DeletionRecord>> {
    ensure_can_delete(session)?;

    // Compute this before deleting the local file because full-layout
    // validation checks the existing source path.
    let repo_rel = repo_relative_path(session, filter)?;

    // 1. Codex sessions have no repo representation.
    let Some(repo_rel) = repo_rel else {
        delete_local_session(session)?;
        return Ok(None);
    };

    let projects_dir = state.sync_repo_path.join(&filter.sync_subdirectory);
    // Preflight the untrusted sync root before deleting the local source.
    let repo_file_present =
        sync_repo_file_exists_safely(&state.sync_repo_path, &projects_dir, &repo_rel)?;

    // 2. Remove the local file after the sync-repo boundary preflight.
    delete_local_session(session)?;

    // 3. Rebuild and revalidate the candidate before unlinking it.
    if repo_file_present {
        if let Err(e) = remove_sync_repo_file(&state.sync_repo_path, &projects_dir, &repo_rel) {
            log::warn!(
                "Failed to remove sync-repo copy {}: {}",
                repo_rel.display(),
                e
            );
        }
    }

    Ok(Some(build_deletion_record(session, &repo_rel, reason)))
}

/// Persist accumulated tombstone records and commit the batch deletion in a
/// single commit. Shared by batch cleanup.
fn commit_batch_deletion(
    state: &SyncState,
    records: Vec<DeletionRecord>,
    commit_message: &str,
) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }

    let mut registry = TombstoneRegistry::load(&state.sync_repo_path)?;
    registry.add_many(records);
    registry.save(&state.sync_repo_path)?;

    let repo = scm::open(&state.sync_repo_path)?;
    repo.stage_all()?;
    if repo.has_changes()? {
        repo.commit(commit_message)?;
        log::info!("Committed batch deletion: {}", commit_message);
    }
    Ok(())
}

// ============================================================================
// Interactive Menu Functions
// ============================================================================

/// Rows of the project menu. Projects with a single session are folded into one row
/// so that one-off runs do not bury the projects in use.
struct ProjectMenuRows {
    /// Projects in display order: the regular ones, then the folded ones.
    projects: Vec<ProjectSummary>,
    /// How many of `projects` are listed directly.
    listed: usize,
}

impl ProjectMenuRows {
    fn new(projects: &[ProjectSummary]) -> Self {
        let (single, regular): (Vec<_>, Vec<_>) = projects
            .iter()
            .cloned()
            .partition(|project| project.session_count <= 1);
        // One row in place of one row, or a menu of nothing but that row, helps nobody.
        if single.len() < 2 || regular.is_empty() {
            return Self {
                projects: projects.to_vec(),
                listed: projects.len(),
            };
        }
        let listed = regular.len();
        Self {
            projects: regular.into_iter().chain(single).collect(),
            listed,
        }
    }

    fn folded(&self) -> &[ProjectSummary] {
        &self.projects[self.listed..]
    }
}

fn project_menu_label(project: &ProjectSummary) -> String {
    let time = project
        .last_activity
        .as_ref()
        .map(|t| format_relative_time(t))
        .unwrap_or_else(|| tr!("未知", "Unknown"));
    tr!(
        "{} {:>3} 个会话  {}",
        "{} {:>3} sessions  {}",
        pad_to_width(&project.name, 30),
        project.session_count,
        time
    )
}

/// Show project selection menu
fn show_project_menu(projects: &[ProjectSummary]) -> Result<ProjectMenuChoice> {
    if projects.is_empty() {
        println!("{}", tr!("没有找到项目。", "No projects found.").yellow());
        return Ok(ProjectMenuChoice::Exit);
    }

    let rows = ProjectMenuRows::new(projects);
    let labels: Vec<String> = rows.projects.iter().map(project_menu_label).collect();
    let folded = rows.folded().len();
    // Listed projects, the folded ones (found by typing), the row that opens them, Exit.
    let mut options = labels.clone();
    if folded > 0 {
        options.push(tr!(
            "只有一个会话的项目 ({folded})",
            "Single-session projects ({folded})"
        ));
    }
    options.push(tr!("退出", "Exit"));

    loop {
        let menu = NavSelect::new(tr!("选择项目:", "Select a project:"), options.clone())
            .with_folded(rows.listed..rows.projects.len());
        match menu.prompt()? {
            NavOutcome::Selected(idx) if idx < rows.projects.len() => {
                return Ok(ProjectMenuChoice::Select(rows.projects[idx].clone()));
            }
            NavOutcome::Selected(idx) if folded > 0 && idx == rows.projects.len() => {
                let menu = NavSelect::new(
                    tr!(
                        "选择只有一个会话的项目:",
                        "Select a single-session project:"
                    ),
                    labels[rows.listed..].to_vec(),
                );
                match menu.prompt()? {
                    NavOutcome::Selected(idx) => {
                        return Ok(ProjectMenuChoice::Select(rows.folded()[idx].clone()));
                    }
                    NavOutcome::Back | NavOutcome::Cancel => continue,
                }
            }
            NavOutcome::Selected(_) => return Ok(ProjectMenuChoice::Exit), // "Exit" row
            // Top level has no parent: re-render instead of exiting.
            NavOutcome::Back => continue,
            NavOutcome::Cancel => return Ok(ProjectMenuChoice::Exit),
        }
    }
}

fn build_session_menu_options(
    sessions: &[SessionSummary],
    filtered_count: usize,
    cleanup_enabled: bool,
) -> Vec<String> {
    let search_option = tr!("搜索会话...", "Search sessions...");
    let switch_option = tr!("切换项目", "Switch project");
    let exit_option = tr!("退出", "Exit");

    let mut options: Vec<String> = Vec::with_capacity(sessions.len() + 4);
    options.push(search_option);

    let has_mixed_sources = sessions
        .first()
        .map(|first| sessions.iter().any(|s| s.source != first.source))
        .unwrap_or(false);
    for (i, s) in sessions.iter().enumerate() {
        if has_mixed_sources {
            options.push(tr!(
                "[{:>2}] {} {} {:>3} 条  {}",
                "[{:>2}] {} {} {:>3} msgs  {}",
                i + 1,
                source_label(&s.source),
                pad_to_width(&s.display_title(37), 37),
                s.message_count,
                s.relative_time()
            ));
        } else {
            options.push(tr!(
                "[{:>2}] {} {:>3} 条  {}",
                "[{:>2}] {} {:>3} msgs  {}",
                i + 1,
                pad_to_width(&s.display_title(40), 40),
                s.message_count,
                s.relative_time()
            ));
        }
    }

    if cleanup_enabled {
        let cleanup_option = if filtered_count > 0 {
            tr!("清理 [{}]", "Cleanup [{}]", filtered_count)
        } else {
            tr!("清理 [0]", "Cleanup [0]")
        };
        options.push(cleanup_option);
    }
    options.push(switch_option);
    options.push(exit_option);
    options
}

/// Semantic slots of the session menu, in `build_session_menu_options` order:
/// `[Search, Session(0..n), Cleanup?, SwitchProject, Exit]`.
enum SessionMenuSlot {
    Search,
    Session(usize),
    Cleanup,
    SwitchProject,
    Exit,
}

/// Translate a menu index into its semantic slot. Must stay in lockstep with
/// `build_session_menu_options`; out-of-range indices resolve to `Exit`.
fn session_menu_slot(idx: usize, session_count: usize, cleanup_enabled: bool) -> SessionMenuSlot {
    if idx == 0 {
        return SessionMenuSlot::Search;
    }
    let idx = idx - 1;
    if idx < session_count {
        return SessionMenuSlot::Session(idx);
    }
    let mut tail = idx - session_count;
    if cleanup_enabled {
        if tail == 0 {
            return SessionMenuSlot::Cleanup;
        }
        tail -= 1;
    }
    if tail == 0 {
        SessionMenuSlot::SwitchProject
    } else {
        SessionMenuSlot::Exit
    }
}

/// Show session selection menu for a project
fn show_session_menu(
    project: &ProjectSummary,
    sessions: &[SessionSummary],
    filtered_count: usize,
    cleanup_enabled: bool,
) -> Result<SessionMenuChoice> {
    println!();
    println!(
        "{}",
        tr!(
            "{} {} - {} 个会话",
            "{} {} - {} sessions",
            tr!("项目:", "Project:").cyan().bold(),
            project.name.bold(),
            sessions.len()
        )
    );
    println!();

    if sessions.is_empty() {
        println!(
            "{}",
            tr!("这个项目没有会话。", "No sessions found in this project.").yellow()
        );
        return Ok(SessionMenuChoice::SwitchProject);
    }

    let options = build_session_menu_options(sessions, filtered_count, cleanup_enabled);

    match NavSelect::new(tr!("选择会话:", "Select a session:"), options).prompt()? {
        NavOutcome::Selected(idx) => Ok(
            match session_menu_slot(idx, sessions.len(), cleanup_enabled) {
                SessionMenuSlot::Search => SessionMenuChoice::Search,
                SessionMenuSlot::Session(i) => SessionMenuChoice::Select(sessions[i].clone()),
                SessionMenuSlot::Cleanup => SessionMenuChoice::Cleanup,
                SessionMenuSlot::SwitchProject => SessionMenuChoice::SwitchProject,
                SessionMenuSlot::Exit => SessionMenuChoice::Exit,
            },
        ),
        // ← goes back to the project menu.
        NavOutcome::Back => Ok(SessionMenuChoice::SwitchProject),
        NavOutcome::Cancel => Ok(SessionMenuChoice::Exit),
    }
}

/// Search sessions by keyword in user messages (delegates to search_sessions_full)
fn search_sessions(
    sessions: &[SessionSummary],
    keyword: &str,
) -> Vec<(SessionSummary, Vec<String>)> {
    // Split input into multiple keywords for AND matching
    let keywords: Vec<&str> = keyword.split_whitespace().collect();
    search_sessions_full(sessions, &keywords, 60, true)
        .into_iter()
        .map(|r| {
            let snippets = r.matches.into_iter().map(|m| m.snippet).collect();
            (r.summary, snippets)
        })
        .collect()
}

/// Find the first char-index occurrence of `needle` inside `haystack`.
/// Returns `None` for an empty or oversized needle (`windows(0)` would panic).
fn find_char_pos(haystack: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Extract a snippet around the first keyword match
fn extract_match_snippet(text: &str, keyword_lower: &str, max_len: usize) -> String {
    let text_lower = text.to_lowercase();
    let lower_chars: Vec<char> = text_lower.chars().collect();
    let keyword_chars: Vec<char> = keyword_lower.chars().collect();
    let match_pos = find_char_pos(&lower_chars, &keyword_chars).unwrap_or(0);
    extract_snippet_at(text, match_pos, max_len)
}

/// Extract a snippet centered on a char position within `text`.
fn extract_snippet_at(text: &str, match_pos: usize, max_len: usize) -> String {
    let text_chars: Vec<char> = text.chars().collect();

    let total = text_chars.len();
    if total <= max_len {
        return text.replace('\n', " ");
    }

    // Center the snippet around the match
    let half = max_len / 2;
    let start = match_pos.saturating_sub(half);
    let end = (start + max_len).min(total);
    let start = if end == total {
        end.saturating_sub(max_len)
    } else {
        start
    };

    let snippet: String = text_chars[start..end].iter().collect();
    let snippet = snippet.replace('\n', " ");

    let prefix = if start > 0 { "..." } else { "" };
    let suffix = if end < total { "..." } else { "" };
    format!("{}{}{}", prefix, snippet, suffix)
}

/// Show search results and let user select
fn show_search_results(
    results: &[(SessionSummary, Vec<String>)],
    keyword: &str,
    current_project: &str,
) -> Result<SessionMenuChoice> {
    println!();
    println!(
        "{}",
        tr!(
            "{} {} 个会话包含 \"{}\"",
            "{} Found {} sessions matching \"{}\"",
            tr!("搜索:", "Search:").cyan().bold(),
            results.len(),
            keyword
        )
    );
    println!();

    if results.is_empty() {
        println!(
            "{}",
            tr!("没有匹配的会话。", "No matching sessions found.").yellow()
        );
        // Wait for user input
        let _ = Text::new(&tr!("按回车继续...", "Press Enter to continue..."))
            .with_help_message("")
            .prompt();
        return Ok(SessionMenuChoice::SwitchProject);
    }

    // Display results with snippets
    for (i, (session, snippets)) in results.iter().enumerate() {
        // Name the project only for sessions pulled in from a subdirectory.
        let project = if session.project_name == current_project {
            String::new()
        } else {
            format!("{}, ", session.project_name)
        };
        println!(
            "{}",
            tr!(
                "{} {} ({}{} 条，{})",
                "{} {} ({}{} msgs, {})",
                format!("[{:>2}]", i + 1).cyan(),
                session.display_title(50).bold(),
                project,
                session.message_count,
                session.relative_time()
            )
        );
        // Show first 2 matched snippets
        for snippet in snippets.iter().take(2) {
            println!("     {}", snippet.dimmed());
        }
        if snippets.len() > 2 {
            println!(
                "     {}",
                tr!(
                    "... 另有 {} 处命中",
                    "... and {} more matches",
                    snippets.len() - 2
                )
                .dimmed()
            );
        }
    }
    println!();

    let mut options: Vec<String> = results
        .iter()
        .enumerate()
        .map(|(i, (s, _))| format!("[{:>2}] {}", i + 1, s.display_title(50),))
        .collect();
    options.push(tr!("返回会话列表", "Back to session list"));

    // SwitchProject is reused as "back to the session list" here: the search
    // branch of the interactive loop falls through and re-renders it.
    match NavSelect::new(tr!("选择会话:", "Select a session:"), options).prompt()? {
        NavOutcome::Selected(idx) if idx < results.len() => {
            Ok(SessionMenuChoice::Select(results[idx].0.clone()))
        }
        NavOutcome::Selected(_) | NavOutcome::Back | NavOutcome::Cancel => {
            Ok(SessionMenuChoice::SwitchProject)
        }
    }
}

/// Show action menu for a selected session
fn show_action_menu(session: &SessionSummary) -> Result<ActionChoice> {
    println!();
    println!(
        "{} {}",
        tr!("已选会话:", "Selected:").cyan().bold(),
        session.display_title(60).bold()
    );
    println!();

    let source = session.source_kind()?;
    let actions = action_choices_for_source(source);
    let open_label = match source {
        SessionSource::Omp => tr!("在 OMP 中打开", "Open in OMP"),
        SessionSource::Agy => tr!("在 Agy 中打开", "Open in Agy"),
        _ => tr!("在 Claude 中打开", "Open in Claude"),
    };
    let labels: Vec<String> = actions
        .iter()
        .map(|action| match action {
            ActionChoice::OpenInEditor => open_label.clone(),
            ActionChoice::ViewDetails => tr!("查看详情", "View details"),
            ActionChoice::Rename => tr!("修改标题", "Rename session"),
            ActionChoice::Delete => tr!("删除会话", "Delete session"),
            ActionChoice::Back => tr!("返回会话列表", "Back to session list"),
        })
        .collect();

    match NavSelect::new(tr!("选择操作:", "Choose an action:"), labels).prompt()? {
        NavOutcome::Selected(idx) => Ok(actions[idx]),
        NavOutcome::Back | NavOutcome::Cancel => Ok(ActionChoice::Back),
    }
}

/// Show session details with all user messages
fn show_session_details(session: &SessionSummary) -> Result<()> {
    println!();
    println!("{}", "=".repeat(60).cyan());
    println!("{}", tr!("会话详情", "Session Details").cyan().bold());
    println!("{}", "=".repeat(60).cyan());
    println!();

    let label = |text: String| pad_to_width(&text, 15).bold();
    println!("{} {}", label(tr!("标题:", "Title:")), session.title);
    println!(
        "{} {}",
        label(tr!("项目:", "Project:")),
        session.project_name
    );
    println!(
        "{} {}",
        label(tr!("会话 ID:", "Session ID:")),
        session.session_id
    );
    println!(
        "{}",
        tr!(
            "{} {}（用户 {}，助手 {}）",
            "{} {} (User: {}, Assistant: {})",
            label(tr!("消息:", "Messages:")),
            session.message_count,
            session.user_message_count,
            session.assistant_message_count
        )
    );
    println!(
        "{} {}",
        label(tr!("创建时间:", "Created:")),
        session
            .first_timestamp
            .as_ref()
            .map(|t| format_relative_time(t))
            .unwrap_or_else(|| tr!("未知", "Unknown"))
    );
    println!(
        "{} {}",
        label(tr!("最近活动:", "Last Activity:")),
        session.relative_time()
    );
    println!(
        "{} {:.2} KB",
        label(tr!("文件大小:", "File Size:")),
        session.file_size as f64 / 1024.0
    );
    println!(
        "{} {}",
        label(tr!("文件路径:", "File Path:")),
        session.file_path.display()
    );

    // Show conversation (both user and assistant messages)
    println!();
    println!("{}", "-".repeat(60).cyan());
    println!("{}", tr!("对话内容", "Conversation").cyan().bold());
    println!("{}", "-".repeat(60).cyan());

    let messages = collect_display_messages_for_summary(session, true);

    if messages.is_empty() {
        println!();
        println!("{}", tr!("（没有消息）", "(No messages found)").dimmed());
    } else {
        for m in &messages {
            println!();

            let time_str = m
                .timestamp
                .as_ref()
                .map(|t| format_relative_time(t))
                .unwrap_or_default();

            let role_label = match m.role.as_str() {
                "user" => tr!("[用户]", "[User]").green().bold(),
                "assistant" => tr!("[助手]", "[Assistant]").blue().bold(),
                _ => format!("[{}]", m.role).normal(),
            };

            println!(
                "{} {} {}",
                format!("[{}]", m.index).cyan(),
                role_label,
                time_str.dimmed()
            );

            for line in m.content.lines() {
                println!("  {}", line);
            }
        }
    }

    println!();
    println!("{}", "=".repeat(60).cyan());
    println!();

    // Wait for user input
    let _ = Text::new(&tr!("按回车继续...", "Press Enter to continue..."))
        .with_help_message("")
        .prompt();

    Ok(())
}

/// Load session commands configuration from file
fn load_user_data() -> Result<UserData> {
    let path = ConfigManager::user_data_path()?;
    if !path.exists() {
        return Ok(UserData::default());
    }
    let content = fs::read_to_string(&path)?;
    let data: UserData = serde_json::from_str(&content).with_context(|| {
        tr!(
            "用户数据文件解析失败：{}",
            "Failed to parse user data: {}",
            path.display()
        )
    })?;
    Ok(data)
}

/// Save user data configuration to file
fn save_user_data(data: &UserData) -> Result<()> {
    let path = ConfigManager::user_data_path()?;
    let content =
        serde_json::to_string_pretty(data).with_context(|| "Failed to serialize user data")?;
    fs::write(&path, content).with_context(|| {
        tr!(
            "写入用户数据失败：{}",
            "Failed to write user data: {}",
            path.display()
        )
    })?;
    Ok(())
}

/// Open session in editor by executing `claude --resume {session_id}` or `omp --resume {session_id}`
/// based on the session source. Returns: Ok(true) = executed command, Ok(false) = cancelled
fn open_in_editor(session: &SessionSummary) -> Result<bool> {
    // Get project path from session's cwd field
    let project_path = session.cwd.clone().or_else(|| {
        if let Ok(conv) = ConversationSession::from_file(&session.file_path) {
            conv.cwd().map(|s| s.to_string())
        } else {
            None
        }
    });

    // Build default command based on session source
    let default_cmd = match session.source.as_str() {
        "omp" => format!("omp --resume {}", session.session_id),
        "agy" => format!("agy --resume {}", session.session_id),
        _ => format!("claude --resume {}", session.session_id),
    };

    // Try to load saved command template
    let mut initial_cmd = default_cmd.clone();
    if let Ok(data) = load_user_data() {
        if let Some(template) = &data.command_template {
            // Replace placeholders with actual values
            let mut saved_cmd = template.replace("{session_id}", &session.session_id);
            if let Some(ref path) = project_path {
                saved_cmd = saved_cmd.replace("{path}", path);
            }
            initial_cmd = saved_cmd;
        }
    }

    println!();
    let cmd = Text::new(&tr!("要执行的命令:", "Command to execute:"))
        .with_initial_value(&initial_cmd)
        .with_help_message(&tr!(
            "可以修改命令，{{session_id}} 和 {{path}} 是占位符；回车执行",
            "Edit the command if needed. Use {{session_id}} and {{path}} as placeholders. Press Enter to execute"
        ))
        .prompt();

    match cmd {
        Ok(cmd) => {
            let cmd = cmd.trim().to_string();
            if cmd.is_empty() {
                // Clear saved custom command to restore default
                if let Ok(mut data) = load_user_data() {
                    if data.command_template.is_some() {
                        data.command_template = None;
                        if let Err(e) = save_user_data(&data) {
                            println!(
                                "{}",
                                tr!(
                                    "{} 清除已保存的命令失败：{}",
                                    "{} Failed to clear saved command: {}",
                                    tr!("警告:", "WARNING:").yellow(),
                                    e
                                )
                            );
                        } else {
                            println!(
                                "{}",
                                tr!(
                                    "{} 已清除保存的命令，下次使用默认命令",
                                    "{} Saved command cleared, using default next time",
                                    tr!("提示:", "INFO:").cyan()
                                )
                            );
                        }
                    }
                }
                println!(
                    "{}",
                    tr!("命令为空，已取消。", "Command is empty, cancelled.").yellow()
                );
                return Ok(false);
            }

            // Save custom command if it's different from default
            // Convert actual values back to placeholders
            let mut template = cmd.clone();
            template = template.replace(&session.session_id, "{session_id}");
            if let Some(ref path) = project_path {
                template = template.replace(path, "{path}");
            }

            if template != default_cmd {
                // User modified the command, save it
                let mut data = match load_user_data() {
                    Ok(d) => d,
                    Err(e) => {
                        log::warn!("Failed to load user data: {}, using default", e);
                        UserData::default()
                    }
                };
                data.command_template = Some(template);
                if let Err(e) = save_user_data(&data) {
                    println!(
                        "{}",
                        tr!(
                            "{} 保存命令失败：{}",
                            "{} Failed to save command: {}",
                            tr!("警告:", "WARNING:").yellow(),
                            e
                        )
                    );
                } else {
                    println!(
                        "{}",
                        tr!(
                            "{} 已保存命令，下次继续使用",
                            "{} Command saved for future use",
                            tr!("提示:", "INFO:").cyan()
                        )
                    );
                }
            }

            println!();
            println!("{} {}", tr!("执行:", "Executing:").cyan().bold(), cmd);
            println!();

            // Execute the command using the user's preferred shell in interactive mode
            // This ensures that aliases, functions (like claude-auto), and customized PATH
            // environments are properly loaded before execution.
            let status = if cfg!(target_os = "windows") {
                // PowerShell profile scripts define user aliases/functions (e.g. a custom
                // `cc-auto` wrapper), so we invoke `powershell -Command` instead of `cmd /C` —
                // cmd.exe has no knowledge of the user's PowerShell profile and fails with
                // "not recognized" for anything defined only as a PowerShell alias/function.
                // We use raw_arg() so std::process::Command doesn't add its own quotes around
                // the command string, which would otherwise break paths/`&&` chains.
                #[cfg(target_os = "windows")]
                use std::os::windows::process::CommandExt;

                #[cfg(target_os = "windows")]
                let mut command = std::process::Command::new("powershell");

                #[cfg(target_os = "windows")]
                {
                    command
                        .arg("-NoLogo")
                        .arg("-NonInteractive")
                        .arg("-Command")
                        .raw_arg(&cmd);
                    if let Some(path) = &project_path {
                        command.current_dir(path);
                    }
                    command.status().with_context(|| {
                        tr!("执行命令失败：{}", "Failed to execute command: {}", cmd)
                    })?
                }

                #[cfg(not(target_os = "windows"))]
                {
                    // This branch should be unreachable when cfg!(target_os = "windows") is true,
                    // but we need it to compile on non-Windows platforms.
                    let mut command = std::process::Command::new("powershell");
                    command
                        .arg("-NoLogo")
                        .arg("-NonInteractive")
                        .arg("-Command")
                        .arg(&cmd);
                    if let Some(path) = &project_path {
                        command.current_dir(path);
                    }
                    command.status().with_context(|| {
                        tr!("执行命令失败：{}", "Failed to execute command: {}", cmd)
                    })?
                }
            } else {
                let shell = std::env::var("SHELL").unwrap_or_else(|_| "sh".to_string());
                let mut command = std::process::Command::new(shell);
                command.arg("-ic").arg(&cmd);
                if let Some(ref path) = project_path {
                    command.current_dir(path);
                }
                command.status().with_context(|| {
                    tr!("执行命令失败：{}", "Failed to execute command: {}", cmd)
                })?
            };

            if !status.success() {
                println!(
                    "{}",
                    tr!(
                        "{} 命令退出码：{}",
                        "{} Command exited with code: {}",
                        tr!("警告:", "WARNING:").yellow().bold(),
                        status.code().unwrap_or(-1)
                    )
                );
            }

            Ok(true)
        }
        Err(_) => {
            println!("{}", tr!("已取消。", "Cancelled.").yellow());
            Ok(false)
        }
    }
}

/// Interactive rename session
fn rename_session_interactive(session: &mut SessionSummary) -> Result<bool> {
    ensure_can_rename(session)?;

    println!();
    println!(
        "{} {}",
        tr!("当前标题:", "Current title:").dimmed(),
        session.title
    );
    println!();

    // Use first 20 chars of current title as default value
    let default_title: String = session.title.chars().take(20).collect();
    let new_title = Text::new(&tr!("输入新标题:", "Enter new title:"))
        .with_initial_value(&default_title)
        .prompt();

    match new_title {
        Ok(title) => {
            if title.trim().is_empty() {
                println!("{}", tr!("标题不能为空。", "Title cannot be empty.").red());
                return Ok(false);
            }

            if title == session.title {
                println!("{}", tr!("标题没有变化。", "Title unchanged.").yellow());
                return Ok(false);
            }

            rename_session_with_guard(session, &title)?;
            session.title = title.clone();

            println!();
            println!(
                "{}",
                tr!(
                    "{} 标题已修改",
                    "{} Title updated successfully!",
                    tr!("成功:", "SUCCESS:").green().bold()
                )
            );
            println!();
            Ok(true)
        }
        Err(_) => {
            println!("{}", tr!("已取消修改标题。", "Rename cancelled.").yellow());
            Ok(false)
        }
    }
}

/// Interactive delete session
fn delete_session_interactive(session: &SessionSummary) -> Result<bool> {
    ensure_can_delete(session)?;

    println!();
    println!(
        "{} {}",
        tr!("警告:", "WARNING:").red().bold(),
        tr!("即将删除这个会话:", "You are about to delete this session:").red()
    );
    println!();
    println!(
        "{}",
        tr!("  标题: {}", "  Title: {}", session.display_title(50))
    );
    println!(
        "{}",
        tr!("  消息: {} 条", "  Messages: {}", session.message_count)
    );
    println!(
        "{}",
        tr!("  文件: {}", "  File: {}", session.file_path.display())
    );
    println!();
    println!(
        "{}",
        tr!("删除后无法恢复！", "This action cannot be undone!")
            .red()
            .bold()
    );
    println!();

    let confirm = Confirm::new(&tr!(
        "确定删除这个会话？",
        "Are you sure you want to delete this session?"
    ))
    .with_default(false)
    .prompt();

    match confirm {
        Ok(true) => {
            delete_session_with_commit(session, DeleteReason::Explicit)?;
            println!();
            println!(
                "{}",
                tr!(
                    "{} 会话已删除",
                    "{} Session deleted successfully!",
                    tr!("成功:", "SUCCESS:").green().bold()
                )
            );
            println!();
            Ok(true)
        }
        Ok(false) => {
            println!("{}", tr!("已取消删除。", "Delete cancelled.").yellow());
            Ok(false)
        }
        Err(_) => {
            println!("{}", tr!("已取消删除。", "Delete cancelled.").yellow());
            Ok(false)
        }
    }
}

/// Interactive cleanup filtered sessions
fn cleanup_sessions_interactive(project: &ProjectSummary) -> Result<usize> {
    let filtered_sessions = get_filtered_sessions(project)?;

    if filtered_sessions.is_empty() {
        println!();
        println!(
            "{}",
            tr!("没有可清理的会话。", "No filtered sessions to clean up.").yellow()
        );
        println!();
        return Ok(0);
    }

    for session in &filtered_sessions {
        ensure_can_delete(session)?;
    }

    println!();
    println!(
        "{}",
        tr!(
            "{} 找到 {} 个可清理的会话（空会话或没有标题）:",
            "{} Found {} filtered sessions (empty or no title):",
            tr!("清理:", "Cleanup:").cyan().bold(),
            filtered_sessions.len()
        )
    );
    println!();

    for (i, session) in filtered_sessions.iter().enumerate() {
        let size_kb = session.file_size as f64 / 1024.0;
        println!(
            "{}",
            tr!(
                "  [{:>2}] {} | {} 条 | {:.1} KB",
                "  [{:>2}] {} | {} msgs | {:.1} KB",
                i + 1,
                session.display_title(40).dimmed(),
                session.message_count,
                size_kb
            )
        );
    }

    let total_size: u64 = filtered_sessions.iter().map(|s| s.file_size).sum();
    println!();
    println!(
        "{}",
        tr!(
            "  共 {} 个文件，{:.2} KB",
            "  Total: {} files, {:.2} KB",
            filtered_sessions.len(),
            total_size as f64 / 1024.0
        )
    );
    println!();
    println!(
        "{}",
        tr!("删除后无法恢复！", "This action cannot be undone!")
            .red()
            .bold()
    );
    println!();

    let confirm = Confirm::new(&tr!(
        "删除这 {} 个会话？",
        "Delete all {} filtered sessions?",
        filtered_sessions.len()
    ))
    .with_default(false)
    .prompt();

    match confirm {
        Ok(true) => {
            let filter = FilterConfig::load()?;
            let state = SyncState::load().ok();

            // One guard for the whole batch: the per-session repo removals and
            // the single trailing commit form one unit, and re-acquiring per
            // session would let another process interleave between them.
            // Abort rather than half-apply if the repository is busy.
            let _repo_lock = match state.as_ref() {
                Some(st) => match crate::sync::repo_lock::RepoLock::acquire(&st.sync_repo_path)? {
                    crate::sync::repo_lock::RepoLockOutcome::Acquired(lock) => Some(lock),
                    crate::sync::repo_lock::RepoLockOutcome::Busy => {
                        println!();
                        println!(
                            "{} {}",
                            "!".yellow().bold(),
                            tr!(
                                "另一个同步正在进行，已取消本次清理；请稍后重试",
                                "Another sync is running; cleanup was cancelled. Try again later"
                            )
                        );
                        return Ok(0);
                    }
                },
                None => None,
            };

            // Before the first local deletion: a repo copy hidden by on-demand
            // sync would otherwise look like it was never pushed.
            if let Some(ref st) = state {
                let files = filtered_sessions
                    .iter()
                    .filter_map(|session| repo_relative_path(session, &filter).ok().flatten());
                crate::sync::scope::ensure_files(st, &filter, files)
                    .with_context(|| tr!("已取消本次清理", "Cleanup was cancelled"))?;
            }

            let mut deleted_count = 0;
            let mut records: Vec<DeletionRecord> = Vec::new();

            for session in &filtered_sessions {
                match state {
                    Some(ref st) => {
                        match remove_session_for_batch(session, DeleteReason::Cleanup, &filter, st)
                        {
                            Ok(Some(record)) => {
                                records.push(record);
                                deleted_count += 1;
                            }
                            Ok(None) => {
                                // Local file removed but no repo representation
                                // (e.g. Codex). Still counts as deleted.
                                deleted_count += 1;
                            }
                            Err(e) => {
                                println!(
                                    "{}",
                                    tr!(
                                        "{} 删除失败 {}：{}",
                                        "{} Failed to delete {}: {}",
                                        tr!("错误:", "ERROR:").red().bold(),
                                        session.file_path.display(),
                                        e
                                    )
                                );
                            }
                        }
                    }
                    None => {
                        // No sync repo configured: fall back to guarded local-only delete.
                        if let Err(e) = delete_local_session(session) {
                            println!(
                                "{}",
                                tr!(
                                    "{} 删除失败 {}：{}",
                                    "{} Failed to delete {}: {}",
                                    tr!("错误:", "ERROR:").red().bold(),
                                    session.file_path.display(),
                                    e
                                )
                            );
                        } else {
                            deleted_count += 1;
                        }
                    }
                }
            }

            // Persist tombstones and commit once for the whole batch.
            if let Some(ref st) = state {
                if !records.is_empty() {
                    let message = format!("cleanup(session): {} garbage sessions", records.len());
                    if let Err(e) = commit_batch_deletion(st, records, &message) {
                        println!(
                            "{}",
                            tr!(
                                "{} 提交清理结果失败：{}",
                                "{} Failed to commit cleanup: {}",
                                tr!("错误:", "ERROR:").red().bold(),
                                e
                            )
                        );
                    }
                }
            }

            println!();
            println!(
                "{}",
                tr!(
                    "{} 已删除 {} 个会话",
                    "{} Deleted {} sessions!",
                    tr!("成功:", "SUCCESS:").green().bold(),
                    deleted_count
                )
            );
            println!();
            Ok(deleted_count)
        }
        Ok(false) => {
            println!("{}", tr!("已取消清理。", "Cleanup cancelled.").yellow());
            Ok(0)
        }
        Err(_) => {
            println!("{}", tr!("已取消清理。", "Cleanup cancelled.").yellow());
            Ok(0)
        }
    }
}

// ============================================================================
// Main Entry Point
// ============================================================================

/// Run the action menu for one session until the user leaves it.
///
/// Returns `(exit_app, list_needs_refresh)`. Shared by the primary session-menu
/// path and the search-results path, which previously carried diverging copies
/// of this loop.
fn run_action_menu_loop(session: &mut SessionSummary) -> Result<(bool, bool)> {
    let mut refresh = false;
    loop {
        match show_action_menu(session)? {
            ActionChoice::OpenInEditor => {
                if open_in_editor(session)? {
                    return Ok((true, refresh));
                }
                // Cancelled/empty command: stay in the action menu.
            }
            ActionChoice::ViewDetails => {
                show_session_details(session)?;
            }
            ActionChoice::Rename => {
                if rename_session_interactive(session)? {
                    refresh = true;
                }
            }
            ActionChoice::Delete => {
                if delete_session_interactive(session)? {
                    refresh = true;
                    break;
                }
            }
            ActionChoice::Back => break,
        }
    }
    Ok((false, refresh))
}

/// Main interactive session management handler
pub fn handle_session_interactive(
    project_filter: Option<&str>,
    source: SessionSourceFilter,
    include_hidden: bool,
) -> Result<()> {
    // Check if running in interactive terminal
    if !atty::is(atty::Stream::Stdout) {
        anyhow::bail!(tr!(
            "交互菜单需要在终端中运行；非交互环境请用子命令。",
            "Interactive mode requires a terminal. Use subcommands for non-interactive use."
        ));
    }

    println!();
    println!("{}", tr!("会话管理", "Session Manager").cyan().bold());
    println!("{}", "=".repeat(40).cyan());

    // Load all sessions (Claude + Codex) and group into projects
    let initial_scan = scan_all_session_summaries_with_report(None, source)?;
    emit_scan_warning(&initial_scan.diagnostics);
    let mut all_sessions = assemble_query_summaries(
        initial_scan.summaries,
        &initial_scan.visibility,
        source,
        None,
        include_hidden,
        include_hidden,
        false,
    )?;
    let mut projects = build_projects_from_sessions(&all_sessions);

    if projects.is_empty() {
        println!("{}", tr!("没有找到会话。", "No sessions found.").yellow());
        println!(
            "{}",
            tr!(
                "请先在项目目录里运行 Claude Code 或 Codex。",
                "Run Claude Code or Codex in a project directory first."
            )
            .dimmed()
        );
        return Ok(());
    }

    // Try to detect current project or use filter. The projects list from the
    // cached scan is already in hand, so no legacy re-scan is needed here.
    let initial_project = if let Some(name) = project_filter {
        projects.iter().find(|p| p.name == name).cloned()
    } else {
        std::env::current_dir()
            .ok()
            .and_then(|cwd| find_project_by_dir_name(&projects, &cwd))
    };

    // Start with detected project or project list
    let mut current_project = initial_project.clone();

    if let Some(ref proj) = current_project {
        println!();
        println!(
            "{}",
            tr!(
                "{} 当前项目: {}",
                "{} Detected current project: {}",
                tr!("提示:", "INFO:").cyan(),
                proj.name.bold()
            )
        );
    }

    // Memoized per-project cleanup counts: computing one requires re-parsing the
    // project's JSONL files, so don't repeat it on every menu render.
    let mut filtered_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();

    loop {
        if let Some(ref project) = current_project {
            // Filter sessions for this project from the pre-loaded list
            let sessions: Vec<SessionSummary> = all_sessions
                .iter()
                .filter(|s| s.project_name == project.name)
                .cloned()
                .collect();

            // Cleanup count is only meaningful for Claude projects
            let filtered_count = if source.includes_claude() {
                match claude_projects_dir() {
                    Ok(claude_root) => *filtered_counts
                        .entry(project.name.clone())
                        .or_insert_with(|| claude_filtered_session_count_in(project, &claude_root)),
                    Err(_) => 0,
                }
            } else {
                0
            };

            match show_session_menu(
                project,
                &sessions,
                filtered_count,
                cleanup_available(source),
            )? {
                SessionMenuChoice::Select(session) => {
                    let mut session = session;
                    let (exit_app, list_needs_refresh) = run_action_menu_loop(&mut session)?;
                    if exit_app {
                        return Ok(());
                    }
                    if list_needs_refresh {
                        all_sessions = scan_summaries_for_interactive(
                            scan_all_session_summaries_with_report(None, source)?,
                            source,
                            include_hidden,
                        )?;
                        filtered_counts.remove(&project.name);
                    }
                }
                SessionMenuChoice::Search => {
                    let keyword = Text::new(&tr!("搜索关键词:", "Search keyword:"))
                        .with_help_message(&tr!(
                            "在这个项目的用户消息中搜索",
                            "Search in user messages across all sessions"
                        ))
                        .prompt();

                    if let Ok(keyword) = keyword {
                        let keyword = keyword.trim().to_string();
                        if !keyword.is_empty() {
                            // Search also covers sessions run in subdirectories of
                            // this project, which ccs files under the deeper folder.
                            // Choosing the project here is as explicit as `search -p`,
                            // so the ignore list does not apply either.
                            let scope = crate::session_search::ProjectSearchScope::new(
                                &all_sessions,
                                &project.name,
                                dirs::home_dir().as_deref(),
                            );
                            let scoped: Vec<SessionSummary> = all_sessions
                                .iter()
                                .filter(|s| scope.contains(s))
                                .cloned()
                                .collect();
                            let results = search_sessions(&scoped, &keyword);
                            if let SessionMenuChoice::Select(session) =
                                show_search_results(&results, &keyword, &project.name)?
                            {
                                let mut session = session;
                                let (exit_app, list_needs_refresh) =
                                    run_action_menu_loop(&mut session)?;
                                if exit_app {
                                    return Ok(());
                                }
                                if list_needs_refresh {
                                    all_sessions = scan_summaries_for_interactive(
                                        scan_all_session_summaries_with_report(None, source)?,
                                        source,
                                        include_hidden,
                                    )?;
                                    filtered_counts.remove(&project.name);
                                }
                            }
                        }
                    }
                }
                SessionMenuChoice::Cleanup => {
                    if !cleanup_available(source) {
                        anyhow::bail!(tr!(
                            "只能清理 Claude 会话。",
                            "Cleanup is only available for Claude sessions."
                        ));
                    }
                    if let Some(claude_project) =
                        scan_all_projects()?.iter().find(|p| p.name == project.name)
                    {
                        cleanup_sessions_interactive(claude_project)?;
                    } else {
                        println!(
                            "{}",
                            tr!(
                                "只能清理 Claude 会话。",
                                "Cleanup is only available for Claude sessions."
                            )
                            .yellow()
                        );
                    }
                    all_sessions = scan_summaries_for_interactive(
                        scan_all_session_summaries_with_report(None, source)?,
                        source,
                        include_hidden,
                    )?;
                    filtered_counts.remove(&project.name);
                }
                SessionMenuChoice::SwitchProject => {
                    current_project = None;
                }
                SessionMenuChoice::Exit => {
                    break;
                }
            }
        } else {
            // Refresh sessions and projects
            all_sessions = scan_summaries_for_interactive(
                scan_all_session_summaries_with_report(None, source)?,
                source,
                include_hidden,
            )?;
            projects = build_projects_from_sessions(&all_sessions);

            match show_project_menu(&projects)? {
                ProjectMenuChoice::Select(project) => {
                    current_project = Some(project);
                }
                ProjectMenuChoice::Exit => {
                    break;
                }
            }
        }
    }

    println!();
    println!("{}", tr!("再见！", "Goodbye!").dimmed());
    Ok(())
}

// ============================================================================
// Non-Interactive Handlers
// ============================================================================

/// List sessions (non-interactive)
pub fn handle_session_list(
    project_filter: Option<&str>,
    show_ids: bool,
    source: SessionSourceFilter,
    include_hidden: bool,
) -> Result<()> {
    let SessionScanResult {
        summaries,
        diagnostics,
        visibility,
        ..
    } = scan_all_session_summaries_with_report(project_filter, source)?;
    emit_scan_warning(&diagnostics);
    let sessions = assemble_query_summaries(
        summaries,
        &visibility,
        source,
        project_filter,
        include_hidden,
        include_hidden,
        false,
    )?;

    if sessions.is_empty() {
        if project_filter.is_some() {
            println!(
                "{}",
                tr!("没有匹配的项目。", "No matching project found.").yellow()
            );
        } else {
            println!("{}", tr!("没有找到会话。", "No sessions found.").yellow());
        }
        return Ok(());
    }

    let mut groups: Vec<(String, Vec<SessionSummary>)> = Vec::new();
    for session in sessions {
        if let Some((_, existing)) = groups
            .iter_mut()
            .find(|(name, _)| name == &session.project_name)
        {
            existing.push(session);
        } else {
            groups.push((session.project_name.clone(), vec![session]));
        }
    }

    for (project_name, sessions) in &groups {
        println!();
        println!(
            "{}",
            tr!(
                "{} {}（{} 个会话）",
                "{} {} ({} sessions)",
                tr!("项目:", "Project:").cyan().bold(),
                project_name.bold(),
                sessions.len()
            )
        );
        println!("{}", "-".repeat(60));

        for (i, session) in sessions.iter().enumerate() {
            let marker = visibility_prefix(session, &visibility);
            if show_ids {
                println!(
                    "{}",
                    tr!(
                        "{} [{:>2}] [{}] {} | {} | {} 条 | {}",
                        "{} [{:>2}] [{}] {} | {} | {} msgs | {}",
                        marker,
                        i + 1,
                        source_label(&session.source),
                        session.session_id.dimmed(),
                        session.display_title(40),
                        session.message_count,
                        session.relative_time()
                    )
                );
            } else {
                println!(
                    "{}",
                    tr!(
                        "{} [{:>2}] [{}] {} | {} 条 | {}",
                        "{} [{:>2}] [{}] {} | {} msgs | {}",
                        marker,
                        i + 1,
                        source_label(&session.source),
                        session.display_title(50),
                        session.message_count,
                        session.relative_time()
                    )
                );
            }
        }
    }

    Ok(())
}

/// List all projects (non-interactive)
pub fn handle_session_projects(source: SessionSourceFilter, include_hidden: bool) -> Result<()> {
    let SessionScanResult {
        summaries,
        diagnostics,
        visibility,
        ..
    } = scan_all_session_summaries_with_report(None, source)?;
    emit_scan_warning(&diagnostics);
    let sessions = assemble_query_summaries(
        summaries,
        &visibility,
        source,
        None,
        include_hidden,
        include_hidden,
        false,
    )?;

    if sessions.is_empty() {
        println!("{}", tr!("没有找到项目。", "No projects found.").yellow());
        return Ok(());
    }

    let mut projects: Vec<ProjectSummary> = Vec::new();
    for session in sessions {
        if let Some(project) = projects.iter_mut().find(|p| p.name == session.project_name) {
            project.session_count += 1;
            if session.last_activity > project.last_activity {
                project.last_activity = session.last_activity;
            }
        } else {
            projects.push(ProjectSummary {
                name: session.project_name.clone(),
                dir_path: session.project_dir.clone(),
                session_count: 1,
                last_activity: session.last_activity.clone(),
            });
        }
    }

    projects.sort_by(|a, b| {
        (&b.last_activity, &a.name).cmp(&(&a.last_activity, &b.name))
    });

    println!(
        "{}",
        tr!(
            "{}（{} 个）",
            "{} ({} projects)",
            tr!("项目", "Projects").cyan().bold(),
            projects.len()
        )
    );
    println!("{}", "-".repeat(60));

    for (i, project) in projects.iter().enumerate() {
        let time_str = project
            .last_activity
            .as_ref()
            .map(|t| format_relative_time(t))
            .unwrap_or_else(|| tr!("未知", "Unknown"));

        println!(
            "{}",
            tr!(
                "[{:>2}] {} | {} 个会话 | {}",
                "[{:>2}] {} | {} sessions | {}",
                i + 1,
                project.name.bold(),
                project.session_count,
                time_str.dimmed()
            )
        );
    }

    Ok(())
}

// ============================================================================
// Overview
// ============================================================================

#[derive(serde::Serialize)]
struct ProjectOverview {
    name: String,
    path: Option<String>,
    description: Option<String>,
    session_count: usize,
    last_activity: Option<String>,
    recent_sessions: Vec<SessionOverview>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    memory: Vec<String>,
}

#[derive(serde::Serialize)]
struct SessionOverview {
    source: String,
    session_id: String,
    title: String,
    visibility: String,
    message_count: usize,
    last_activity: Option<String>,
    recent_messages: Vec<String>,
}

/// Truncate text at a word/line boundary, Unicode-safe
fn truncate_chars(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    let truncated: String = chars[..max_chars].iter().collect();
    if let Some(pos) = truncated.rfind(['\n', ' ']) {
        format!("{}...", &truncated[..pos])
    } else {
        format!("{}...", truncated)
    }
}

/// Check if a timestamp is at or after the given cutoff
fn is_after_cutoff(timestamp: Option<&str>, cutoff: &chrono::DateTime<chrono::Utc>) -> bool {
    timestamp.is_some_and(|ts| {
        chrono::DateTime::parse_from_rfc3339(ts)
            .map(|dt| dt.with_timezone(&chrono::Utc) >= *cutoff)
            .unwrap_or(false)
    })
}

/// Read memory entries from the project's memory index file.
///
/// Supports multiple MEMORY.md formats:
/// - List items: `- [Title](file) — description` or `- plain text`
/// - Section headers: `## Section Title` (with optional body lines like `详见 [file]`)
///
/// For list items, extracts title + description. For section headers,
/// combines the heading with the first non-empty body line as context.
fn read_memory_entries(project_dir: &Path, source: &str, max_entries: usize) -> Vec<String> {
    let memory_file = memory_dir_for_source(project_dir, source).join("MEMORY.md");
    let content = match fs::read_to_string(&memory_file) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };

    let lines: Vec<&str> = content.lines().collect();
    let mut entries = Vec::new();
    let mut i = 0;

    while i < lines.len() && entries.len() < max_entries {
        let line = lines[i];

        if line.starts_with("- ") {
            let entry = line.trim_start_matches("- ");
            entries.push(strip_md_link(entry));
        } else if line.starts_with("## ") {
            let heading = line.trim_start_matches('#').trim();
            // Look ahead for the first non-empty prose line as context
            let mut body = None;
            for line in &lines[i + 1..] {
                let next = line.trim();
                if next.is_empty() {
                    continue;
                }
                // Stop at next heading or list item (they'll be processed separately)
                if next.starts_with('#') || next.starts_with("- ") {
                    break;
                }
                // Skip code blocks, tables, and block quotes
                if next.starts_with("```") || next.starts_with('|') || next.starts_with('>') {
                    continue;
                }
                body = Some(strip_md_link(next));
                break;
            }
            // Only emit heading if it has a meaningful body line
            if let Some(desc) = body {
                entries.push(format!("{} — {}", heading, desc));
            }
        }

        i += 1;
    }

    entries
}

/// Strip markdown link syntax: `[Title](url) rest` → `Title rest`,
/// `详见 [file](url) — desc` → `详见 file — desc`
fn strip_md_link(text: &str) -> String {
    let mut result = text.to_string();
    while let Some(open) = result.find('[') {
        if let Some(close) = result[open..].find("](") {
            let close_abs = open + close;
            if let Some(paren_end) = result[close_abs + 2..].find(')') {
                let paren_end_abs = close_abs + 2 + paren_end;
                let link_text = result[open + 1..close_abs].to_string();
                result = format!(
                    "{}{}{}",
                    &result[..open],
                    link_text,
                    &result[paren_end_abs + 1..]
                );
                continue;
            }
        }
        break;
    }
    result
}

/// Read project description from CLAUDE.md (priority) or README.md
fn get_project_description(project_path: &Path, max_chars: usize) -> Option<String> {
    let desc_file = ["CLAUDE.md", "README.md"]
        .iter()
        .map(|f| project_path.join(f))
        .find(|p| p.exists())?;

    let content = fs::read_to_string(&desc_file).ok()?;

    // Skip YAML frontmatter (--- ... ---)
    let content = if let Some(after_prefix) = content.strip_prefix("---") {
        if let Some(end_idx) = after_prefix.find("\n---") {
            let skip = end_idx + 4; // skip past "\n---"
            if skip < after_prefix.len() {
                &after_prefix[skip..]
            } else {
                ""
            }
        } else {
            content.as_str()
        }
    } else {
        content.as_str()
    };

    // Skip markdown headings, blank lines, and Claude Code boilerplate
    let content = content
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty()
                && !trimmed.starts_with('#')
                && !trimmed.starts_with("This file provides guidance to Claude")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let content = content.trim();
    if content.is_empty() {
        return None;
    }

    Some(truncate_chars(content, max_chars))
}

/// Extract recent meaningful user messages from a session
/// Claude Code's post-compaction recap is injected as a user message. It is kept for
/// search, but as a "recent message" it hides what the user actually asked.
fn is_compaction_recap(text: &str) -> bool {
    text.starts_with("This session is being continued from a previous conversation")
}

/// Overview of all projects with recent session context
pub fn handle_session_overview(
    recent_count: usize,
    since: Option<&str>,
    json_output: bool,
    source: SessionSourceFilter,
    include_hidden: bool,
) -> Result<()> {
    let since_cutoff = since.map(parse_duration_filter).transpose()?;

    let SessionScanResult {
        summaries,
        diagnostics,
        visibility,
        ..
    } = scan_all_session_summaries_with_report(None, source)?;
    let mut sessions = assemble_query_summaries(
        summaries,
        &visibility,
        source,
        None,
        include_hidden,
        include_hidden,
        false,
    )?;

    if let Some(ref cutoff) = since_cutoff {
        sessions.retain(|s| is_after_cutoff(s.last_activity.as_deref(), cutoff));
    }

    if sessions.is_empty() {
        if json_output {
            let payload = attach_scan_diagnostics(
                json!({
                    "total_projects": 0,
                    "projects": []
                }),
                &diagnostics,
            );
            println!("{}", serde_json::to_string_pretty(&payload)?);
        } else {
            emit_scan_warning(&diagnostics);
            println!("{}", tr!("没有找到项目。", "No projects found.").yellow());
        }
        return Ok(());
    }

    let total_sessions = sessions.len();

    let mut groups: Vec<(String, Vec<SessionSummary>)> = Vec::new();
    for session in sessions {
        if let Some((_, existing)) = groups
            .iter_mut()
            .find(|(name, _)| name == &session.project_name)
        {
            existing.push(session);
        } else {
            groups.push((session.project_name.clone(), vec![session]));
        }
    }

    // Projects are independent and dominated by file reads; collect keeps their order.
    use rayon::prelude::*;
    let recent_messages_of = RecentMessages::load();
    let build_overview = |(project_name, mut project_sessions): (String, Vec<SessionSummary>)| {
        project_sessions.sort_by(|a, b| {
        (&b.last_activity, &a.session_id).cmp(&(&a.last_activity, &b.session_id))
    });
        let project_path = project_sessions
            .iter()
            .find(|s| s.source == "claude")
            .and_then(|s| {
                crate::parser::first_entry_value(&s.file_path, |entry| entry.cwd.clone())
                    .ok()
                    .flatten()
            })
            .or_else(|| {
                project_sessions
                    .iter()
                    .find(|s| s.source == "codex" && !s.project_dir.as_os_str().is_empty())
                    .map(|s| s.project_dir.display().to_string())
            })
            .or_else(|| {
                project_sessions
                    .iter()
                    .find(|s| s.source == "omp" && !s.project_dir.as_os_str().is_empty())
                    .map(|s| s.project_dir.display().to_string())
            })
            .or_else(|| {
                project_sessions
                    .iter()
                    .find(|s| s.source == "agy" && !s.project_dir.as_os_str().is_empty())
                    .map(|s| s.project_dir.display().to_string())
            });

        let description = project_path
            .as_deref()
            .and_then(|p| get_project_description(Path::new(p), 300));

        let recent_sessions: Vec<SessionOverview> = project_sessions
            .iter()
            .take(recent_count)
            .map(|s| {
                let title = s.display_title(50);
                let recent_messages = recent_messages_of.of(s);
                SessionOverview {
                    source: s.source.clone(),
                    session_id: s.session_id.clone(),
                    title,
                    visibility: visibility_label(s, &visibility).to_string(),
                    message_count: s.message_count,
                    last_activity: s.last_activity.clone(),
                    recent_messages,
                }
            })
            .collect();

        let memory = project_sessions
            .iter()
            .find_map(|s| {
                if s.project_dir.as_os_str().is_empty() {
                    return None;
                }
                let entries = read_memory_entries(&s.project_dir, &s.source, 10);
                (!entries.is_empty()).then_some(entries)
            })
            .unwrap_or_default();

        ProjectOverview {
            name: project_name,
            path: project_path,
            description,
            session_count: project_sessions.len(),
            last_activity: project_sessions
                .first()
                .and_then(|s| s.last_activity.clone()),
            recent_sessions,
            memory,
        }
    };
    let overviews: Vec<ProjectOverview> = groups.into_par_iter().map(build_overview).collect();
    recent_messages_of.save();

    if json_output {
        let payload = attach_scan_diagnostics(
            json!({
                "total_projects": overviews.len(),
                "projects": overviews,
            }),
            &diagnostics,
        );
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        emit_scan_warning(&diagnostics);
        println!(
            "{}",
            tr!(
                "{} 个项目，{} 个会话\n",
                "{} projects, {} sessions\n",
                overviews.len().to_string().cyan().bold(),
                total_sessions.to_string().cyan()
            )
        );

        for (pi, proj) in overviews.iter().enumerate() {
            let time_str = proj
                .last_activity
                .as_ref()
                .map(|t| format_relative_time(t))
                .unwrap_or_else(|| tr!("未知", "Unknown"));

            if let Some(desc) = &proj.description {
                let brief: &str = desc.lines().next().unwrap_or(desc);
                let brief = brief.trim_start_matches('#').trim();
                println!(
                    "{} — {}",
                    proj.name.bold(),
                    truncate_chars(brief, 80).dimmed(),
                );
            } else {
                println!("{}", proj.name.bold());
            }
            println!(
                "{}",
                tr!(
                    "  {} 个会话，最近活动: {}",
                    "  {} sessions, last: {}",
                    proj.session_count,
                    time_str.dimmed()
                )
            );

            let session_count = proj.recent_sessions.len();
            for (si, sess) in proj.recent_sessions.iter().enumerate() {
                let is_last = si == session_count - 1;
                let branch = if is_last { "└─" } else { "├─" };
                let sess_time = sess
                    .last_activity
                    .as_ref()
                    .map(|t| format_relative_time(t))
                    .unwrap_or_else(|| "?".to_string());

                let marker = match sess.visibility.as_str() {
                    "hidden" => tr!("[已隐藏] ", "[hidden] "),
                    "recycled" => tr!("[回收区] ", "[recycled] "),
                    _ => String::new(),
                };
                println!(
                    "{}",
                    tr!(
                        "  {} {}[{}] {}（{} 条，{}）",
                        "  {} {}[{}] {} ({} msgs, {})",
                        branch,
                        marker,
                        source_label(&sess.source),
                        sess.title,
                        sess.message_count,
                        sess_time.dimmed()
                    )
                );

                let prefix = if is_last { "  " } else { "│ " };
                for msg in &sess.recent_messages {
                    println!("  {}  • {}", prefix, msg.dimmed());
                }
            }

            if !proj.memory.is_empty() {
                println!("  {} {}", "📝".dimmed(), tr!("记忆:", "Memory:").dimmed());
                for entry in &proj.memory {
                    println!("     • {}", truncate_chars(entry, 70).dimmed());
                }
            }

            if pi < overviews.len() - 1 {
                println!();
            }
        }
    }

    Ok(())
}

/// Shortest prefix accepted for a session ID lookup. `list`/`search` print 8-char
/// short IDs, so anything shorter than this would mostly resolve to a candidate list.
const MIN_SESSION_ID_PREFIX: usize = 4;

/// How a user-supplied ID lines up with a candidate session ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdMatchKind {
    Exact,
    Prefix,
    None,
}

/// Match a candidate against a user-supplied ID, allowing short-ID prefixes.
fn session_id_match_kind(candidate_id: &str, query: &str) -> IdMatchKind {
    if candidate_id == query {
        IdMatchKind::Exact
    } else if query.chars().count() >= MIN_SESSION_ID_PREFIX && candidate_id.starts_with(query) {
        IdMatchKind::Prefix
    } else {
        IdMatchKind::None
    }
}

/// Not-found error, with a nudge when the query was too short to prefix-match.
fn session_id_not_found(session_id: &str) -> anyhow::Error {
    if session_id.chars().count() < MIN_SESSION_ID_PREFIX {
        anyhow::anyhow!(tr!(
            "找不到会话：{session_id}（ID 前缀至少要 {MIN_SESSION_ID_PREFIX} 个字符）",
            "Session not found: {session_id} (an ID prefix needs at least {MIN_SESSION_ID_PREFIX} characters)"
        ))
    } else {
        anyhow::anyhow!(tr!(
            "找不到会话：{session_id}",
            "Session not found: {session_id}"
        ))
    }
}

fn resolve_session_by_id<'a>(
    sessions: &'a [SessionSummary],
    session_id: &str,
    source_filter: SessionSourceFilter,
) -> Result<&'a SessionSummary> {
    let mut exact = Vec::new();
    let mut prefix = Vec::new();

    for session in sessions {
        let identity = session.identity()?;
        if !source_filter.includes(identity.source) {
            continue;
        }
        match session_id_match_kind(&identity.session_id, session_id) {
            IdMatchKind::Exact => exact.push(session),
            IdMatchKind::Prefix => prefix.push(session),
            IdMatchKind::None => {}
        }
    }

    // Exact wins outright, so a full ID that happens to prefix another never reads
    // as ambiguous.
    let candidates = if exact.is_empty() { prefix } else { exact };

    match candidates.as_slice() {
        [] => Err(session_id_not_found(session_id)),
        [session] => Ok(*session),
        _ => {
            let details = candidates
                .iter()
                .map(|session| {
                    tr!(
                        "  {}  项目={}  id={}",
                        "  {}  project={}  id={}",
                        session.source,
                        session.project_name,
                        session.session_id
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            anyhow::bail!(tr!(
                "会话 ID '{session_id}' 对应多个会话，请用 --source 指定来源：\n{details}",
                "Ambiguous session ID '{session_id}'. Specify --source:\n{details}"
            ))
        }
    }
}

/// Show session details (non-interactive), with optional drill-down flags
#[allow(clippy::too_many_arguments)]
pub fn handle_session_show(
    session_id: &str,
    tail: Option<usize>,
    head: Option<usize>,
    around: Option<&str>,
    num: usize,
    json: bool,
    full: bool,
    source: SessionSourceFilter,
) -> Result<()> {
    let SessionScanResult {
        summaries,
        diagnostics,
        visibility,
        ..
    } = scan_all_session_summaries_with_report_mode(
        None,
        source,
        MaintenanceScanMode::ObserveOnly,
    )?;
    if !json {
        emit_scan_warning(&diagnostics);
    }
    let sessions =
        assemble_query_summaries(summaries, &visibility, source, None, true, true, false)?;
    let session = resolve_session_by_id(&sessions, session_id, source)?;

    // If no drill-down flags and not json, use interactive view
    if (session.source == "claude" || session.source == "omp")
        && tail.is_none()
        && head.is_none()
        && around.is_none()
        && !json
    {
        show_session_details(session)?;
        return Ok(());
    }

    // Drill-down mode: parse and filter messages
    // JSON or --full uses full content (no truncation); terminal uses simplified.
    // --around always uses full content so its keyword matching stays consistent with
    // `search` (which indexes full content); otherwise simplification (code-block removal
    // + 500-char truncation) would drop keywords that search matched, misplacing the anchor.
    let mode = if around.is_some() {
        ContentMode::Search
    } else {
        ContentMode::from_full(json || full)
    };
    let mut messages = collect_display_messages_for_summary_mode(session, mode);

    if messages.is_empty() {
        if json {
            let payload = attach_scan_diagnostics(
                serde_json::json!({
                    "source": session.source,
                    "session_id": session.session_id,
                    "project": session.project_name,
                    "title": session.display_title(JSON_TITLE_CHARS),
                    "visibility": visibility_label(session, &visibility),
                    "message_count": 0,
                    "messages": []
                }),
                &diagnostics,
            );
            println!("{}", serde_json::to_string(&payload)?);
        } else {
            println!("{}", tr!("（没有消息）", "(No messages found)"));
        }
        return Ok(());
    }

    // Determine slice range
    let total = messages.len();

    // --around: locate the keyword up-front. If it is not present anywhere, tell the user
    // explicitly instead of silently falling back to the start of the session.
    let around_range = if let Some(keyword) = around {
        match find_around_range(&messages, keyword, num) {
            Some(range) => Some(range),
            None => {
                if json {
                    let payload = attach_scan_diagnostics(
                        serde_json::json!({
                            "source": session.source,
                            "session_id": session.session_id,
                            "project": session.project_name,
                            "title": session.display_title(JSON_TITLE_CHARS),
                            "visibility": visibility_label(session, &visibility),
                            "message_count": session.message_count,
                            "showing": format!("around:\"{}\":{}:not-found", keyword, num),
                            "messages": [],
                        }),
                        &diagnostics,
                    );
                    println!("{}", serde_json::to_string(&payload)?);
                } else {
                    println!(
                        "{}",
                        tr!(
                            "未在会话中找到关键词: {}",
                            "Keyword not found in this session: {}",
                            keyword
                        )
                    );
                }
                return Ok(());
            }
        }
    } else {
        None
    };

    if let Some(keyword) = around {
        if let Some((pos, true)) = locate_around_anchor(&messages, keyword) {
            annotate_tool_output_anchor(&mut messages[pos], keyword);
        }
    }

    let (start, end, showing) = if let (Some(keyword), Some((s, e))) = (around, around_range) {
        (s, e, format!("around:\"{}\":{}", keyword, num))
    } else if let Some(n) = tail {
        let s = total.saturating_sub(n);
        (s, total, format!("tail:{}", n))
    } else if let Some(n) = head {
        (0, n.min(total), format!("head:{}", n))
    } else {
        (0, total, "all".to_string())
    };

    let slice = &messages[start..end];

    if json {
        let json_msgs: Vec<serde_json::Value> = slice
            .iter()
            .map(|m| {
                serde_json::json!({
                "index": m.index,
                "role": m.role,
                "timestamp": m.timestamp,
                    "content": m.content,
                })
            })
            .collect();

        let payload = attach_scan_diagnostics(
            serde_json::json!({
                "source": session.source,
                "session_id": session.session_id,
                "project": session.project_name,
                "title": session.display_title(JSON_TITLE_CHARS),
                "visibility": visibility_label(session, &visibility),
                "message_count": session.message_count,
                "showing": showing,
                "messages": json_msgs,
            }),
            &diagnostics,
        );
        println!("{}", serde_json::to_string(&payload)?);
    } else {
        let is_tty = atty::is(atty::Stream::Stdout);
        let marker = visibility_prefix(session, &visibility);
        let marker_prefix = if marker.is_empty() {
            String::new()
        } else {
            format!("{} ", marker)
        };
        let range = if slice.len() == total {
            tr!("显示全部", "showing {showing}")
        } else {
            tr!("显示 {showing}", "showing {showing}")
        };
        println!(
            "{}",
            tr!(
                "--- {}[{}] {} | {} | {} | {} 条 | {} ---",
                "--- {}[{}] {} | {} | {} | {} msgs | {} ---",
                marker_prefix,
                source_label(&session.source),
                session.session_id,
                session.project_name,
                session.display_title(40),
                session.message_count,
                range
            )
        );
        println!();
        for m in slice {
            let role_tag = if m.role == "user" { "U" } else { "A" };
            let time_str = m
                .timestamp
                .as_ref()
                .map(|t| format_compact_relative_time(t))
                .unwrap_or_default();
            if is_tty {
                println!(
                    "[{}] [{}] {}",
                    format!("{}", m.index).cyan(),
                    if m.role == "user" {
                        role_tag.green().bold().to_string()
                    } else {
                        role_tag.blue().bold().to_string()
                    },
                    time_str.dimmed()
                );
            } else {
                println!("[{}] [{}] {}", m.index, role_tag, time_str);
            }
            for line in m.content.lines() {
                println!("  {}", line);
            }
            println!();
        }
    }

    Ok(())
}

/// A processed message ready for display
struct DisplayMessage {
    index: usize,
    role: String,
    timestamp: Option<String>,
    content: String,
    /// Raw text of the tool results produced during this (assistant) turn. Only filled in
    /// [`ContentMode::Search`]; never printed, only matched against.
    tool_output: Option<String>,
}

/// How much of each message to materialize.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContentMode {
    /// Simplified text for terminal reading (code blocks folded, long text truncated).
    Compact,
    /// Full text plus tool inputs (commands, paths), for JSON and drill-down.
    Full,
    /// `Full` plus hidden tool outputs, for keyword search and `--around` anchoring.
    Search,
}

impl ContentMode {
    fn from_full(full_content: bool) -> Self {
        if full_content {
            Self::Full
        } else {
            Self::Compact
        }
    }
}

/// Compute the display range for `--around`: `num` messages before/after the first message
/// whose content contains `keyword` (case-insensitive). Returns `None` when the keyword is
/// absent — the caller reports "not found" rather than silently anchoring at the start.
fn find_around_range(
    messages: &[DisplayMessage],
    keyword: &str,
    num: usize,
) -> Option<(usize, usize)> {
    let pos = locate_around_anchor(messages, keyword)?.0;
    let total = messages.len();
    Some((pos.saturating_sub(num), (pos + num + 1).min(total)))
}

/// First message containing `keyword` (case-insensitive). Message text wins; when the
/// keyword only appears in a turn's tool output (search can match there too), the turn
/// is returned with `true` so the caller can surface the output snippet.
fn locate_around_anchor(messages: &[DisplayMessage], keyword: &str) -> Option<(usize, bool)> {
    let keyword_lower = keyword.to_lowercase();
    if let Some(pos) = messages
        .iter()
        .position(|m| m.content.to_lowercase().contains(&keyword_lower))
    {
        return Some((pos, false));
    }
    messages
        .iter()
        .position(|m| {
            m.tool_output
                .as_deref()
                .is_some_and(|o| o.to_lowercase().contains(&keyword_lower))
        })
        .map(|pos| (pos, true))
}

/// Append the tool-output excerpt around `keyword` to the anchor message so a drill-down
/// that was anchored on tool output shows why.
fn annotate_tool_output_anchor(message: &mut DisplayMessage, keyword: &str) {
    let Some(output) = message.tool_output.as_deref() else {
        return;
    };
    let snippet = extract_match_snippet(output, &keyword.to_lowercase(), 300);
    message
        .content
        .push_str(&format!("\n[Tool output] {}", snippet));
}

/// Collect displayable messages from a conversation.
/// Merges all assistant entries between two user messages into a single reply,
/// with tool calls summarized in one line.
/// When `full_content` is true, uses full text extraction (no truncation/code simplification).
fn collect_display_messages(conv: &ConversationSession, mode: ContentMode) -> Vec<DisplayMessage> {
    let full_content = mode != ContentMode::Compact;
    let mut messages = Vec::new();
    let mut index = 0;

    // Accumulator for current assistant turn
    let mut turn = AssistantTurn::default();

    for entry in &conv.entries {
        match entry.entry_type.as_str() {
            "user" | "assistant" => {}
            _ => continue,
        }

        if ConversationSession::is_tool_result_entry(entry) {
            if mode == ContentMode::Search {
                if let Some(output) = entry
                    .message
                    .as_ref()
                    .and_then(ConversationSession::tool_result_search_text)
                {
                    turn.outputs.push(output);
                }
            }
            continue;
        }

        let is_user = entry.entry_type == "user";

        if is_user {
            // Flush accumulated assistant turn
            flush_assistant_turn(&mut messages, &mut index, &mut turn);

            // Emit user message
            if let Some(msg) = entry.message.as_ref() {
                let text = if full_content {
                    ConversationSession::extract_display_content_full(msg, true)
                } else {
                    ConversationSession::extract_display_content(msg, true)
                };
                if let Some(text) = text {
                    index += 1;
                    messages.push(DisplayMessage {
                        index,
                        role: "user".to_string(),
                        timestamp: entry.timestamp.clone(),
                        content: text,
                        tool_output: None,
                    });
                }
            }
        } else {
            // Assistant entry: accumulate
            if turn.timestamp.is_none() {
                turn.timestamp = entry.timestamp.clone();
            }

            if let Some(msg) = entry.message.as_ref() {
                // Single-pass: try_extract_tool_info returns Some for tool-only messages
                if let Some(tools) = ConversationSession::try_extract_tool_info(msg) {
                    if full_content {
                        // Keep the commands/paths themselves so search and drill-down
                        // can find "how did we run X last time".
                        if let Some(blocks) = msg.get("content").and_then(|c| c.as_array()) {
                            turn.texts.extend(
                                blocks
                                    .iter()
                                    .filter_map(ConversationSession::tool_use_search_text),
                            );
                        }
                    } else {
                        turn.tools.extend(tools);
                    }
                } else {
                    let text = if full_content {
                        ConversationSession::extract_display_content_full(msg, false)
                    } else {
                        ConversationSession::extract_display_content(msg, false)
                    };
                    if let Some(text) = text {
                        turn.texts.push(text);
                    }
                }
            }
        }
    }

    // Flush remaining assistant turn
    flush_assistant_turn(&mut messages, &mut index, &mut turn);

    messages
}

/// Assistant output accumulated between two user messages.
#[derive(Default)]
struct AssistantTurn {
    texts: Vec<String>,
    tools: Vec<(String, Option<String>)>,
    outputs: Vec<String>,
    timestamp: Option<String>,
}

fn collect_display_messages_for_summary(
    session: &SessionSummary,
    full_content: bool,
) -> Vec<DisplayMessage> {
    collect_display_messages_for_summary_mode(session, ContentMode::from_full(full_content))
}

fn collect_display_messages_for_summary_mode(
    session: &SessionSummary,
    mode: ContentMode,
) -> Vec<DisplayMessage> {
    let full_content = mode != ContentMode::Compact;
    if session.source == "codex" {
        let Ok(conv) = CodexSession::from_file(&session.file_path) else {
            return Vec::new();
        };
        return conv
            .display_messages(full_content)
            .into_iter()
            .enumerate()
            .map(|(idx, message)| DisplayMessage {
                index: idx + 1,
                role: message.role,
                timestamp: message.timestamp,
                content: message.content,
                tool_output: None,
            })
            .collect();
    }

    if session.source == "omp" {
        let Ok(conv) = OmpSession::from_file(&session.file_path) else {
            return Vec::new();
        };
        return conv
            .display_messages()
            .into_iter()
            .enumerate()
            .map(|(idx, message)| DisplayMessage {
                index: idx + 1,
                role: message.role,
                timestamp: message.timestamp,
                content: message.content,
                tool_output: None,
            })
            .collect();
    }

    if session.source == "agy" {
        let agy_messages = if is_agy_db_path(&session.file_path) {
            load_display_messages_from_db(&session.file_path, &session.session_id)
                .unwrap_or_default()
        } else {
            AgySession::from_file(&session.file_path)
                .map(|conv| conv.display_messages())
                .unwrap_or_default()
        };
        return agy_messages
            .into_iter()
            .enumerate()
            .map(|(idx, message)| DisplayMessage {
                index: idx + 1,
                role: message.role,
                timestamp: message.timestamp,
                content: message.content,
                tool_output: None,
            })
            .collect();
    }

    ConversationSession::from_file(&session.file_path)
        .map(|conv| collect_display_messages(&conv, mode))
        .unwrap_or_default()
}

/// Latest prompts per session, read again only for files that changed.
///
/// Finding them can mean reading far back into a long transcript, which is slow whenever
/// the file is not in the system's cache.
struct RecentMessages {
    store: Option<PathBuf>,
    known: UnchangedFiles<Vec<String>>,
    fresh: std::sync::Mutex<UnchangedFiles<Vec<String>>>,
}

impl RecentMessages {
    fn load() -> Self {
        let store = ConfigManager::config_dir()
            .ok()
            .map(|config_dir| config_dir.join("recent-messages.json"));
        Self {
            known: store
                .as_deref()
                .map(UnchangedFiles::load)
                .unwrap_or_default(),
            store,
            fresh: Default::default(),
        }
    }

    fn of(&self, session: &SessionSummary) -> Vec<String> {
        let extract = || extract_recent_messages_for_summary(session, 3, 10);
        let path = &session.file_path;
        // Agy keeps recent writes in a separate journal, so its file proves nothing.
        if session.source == "agy" {
            return extract();
        }
        let Ok(before) = fs::symlink_metadata(path) else {
            return extract();
        };
        if let Some(messages) = self.known.get(path, &before) {
            return messages.clone();
        }
        let messages = extract();
        // An empty result may be a failed read; look again next time.
        if let (false, Ok(after)) = (messages.is_empty(), fs::symlink_metadata(path)) {
            self.fresh
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(path, &before, &after, messages.clone());
        }
        messages
    }

    fn save(self) {
        let mut known = self.known;
        let fresh = self
            .fresh
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(store) = self.store.filter(|_| known.absorb(fresh)) {
            known.save(&store);
        }
    }
}

fn extract_recent_messages_for_summary(
    session: &SessionSummary,
    count: usize,
    min_chars: usize,
) -> Vec<String> {
    if session.source == "codex" {
        let Ok(conv) = CodexSession::from_file(&session.file_path) else {
            return Vec::new();
        };
        let mut messages: Vec<String> = conv
            .display_messages(false)
            .into_iter()
            .rev()
            .filter(|m| m.role == "user")
            .filter_map(|m| {
                let text = m.content.replace('\n', " ");
                let text = text.trim().to_string();
                (text.chars().count() >= min_chars).then(|| truncate_chars(&text, 100))
            })
            .take(count)
            .collect();
        messages.reverse();
        return messages;
    }

    if session.source == "omp" {
        let Ok(conv) = OmpSession::from_file(&session.file_path) else {
            return Vec::new();
        };
        let mut messages: Vec<String> = conv
            .display_messages()
            .into_iter()
            .rev()
            .filter(|m| m.role == "user")
            .filter_map(|m| {
                let text = m.content.replace('\n', " ");
                let text = text.trim().to_string();
                (text.chars().count() >= min_chars).then(|| truncate_chars(&text, 100))
            })
            .take(count)
            .collect();
        messages.reverse();
        return messages;
    }

    if session.source == "agy" {
        let agy_messages = if is_agy_db_path(&session.file_path) {
            load_display_messages_from_db(&session.file_path, &session.session_id)
                .unwrap_or_default()
        } else {
            AgySession::from_file(&session.file_path)
                .map(|conv| conv.display_messages())
                .unwrap_or_default()
        };
        let mut messages: Vec<String> = agy_messages
            .into_iter()
            .rev()
            .filter(|m| m.role == "user")
            .filter_map(|m| {
                let text = m.content.replace('\n', " ");
                let text = text.trim().to_string();
                (text.chars().count() >= min_chars).then(|| truncate_chars(&text, 100))
            })
            .take(count)
            .collect();
        messages.reverse();
        return messages;
    }

    crate::parser::recent_user_texts(&session.file_path, count, |text| {
        let text = text.replace('\n', " ");
        let text = text.trim();
        (text.chars().count() >= min_chars && !is_compaction_recap(text))
            .then(|| truncate_chars(text, 100))
    })
    .unwrap_or_default()
}

/// Flush accumulated assistant texts and tools into a single DisplayMessage.
fn flush_assistant_turn(
    messages: &mut Vec<DisplayMessage>,
    index: &mut usize,
    turn: &mut AssistantTurn,
) {
    if turn.texts.is_empty() && turn.tools.is_empty() && turn.outputs.is_empty() {
        return;
    }
    let mut parts = std::mem::take(&mut turn.texts);
    if !turn.tools.is_empty() {
        parts.push(format_tool_summary(&turn.tools));
        turn.tools.clear();
    }
    let outputs = std::mem::take(&mut turn.outputs);
    *index += 1;
    messages.push(DisplayMessage {
        index: *index,
        role: "assistant".to_string(),
        timestamp: turn.timestamp.take(),
        content: parts.join("\n"),
        tool_output: (!outputs.is_empty()).then(|| outputs.join("\n")),
    });
}

/// Format accumulated tool calls into a compact summary.
/// Groups by tool name, shows files per tool.
/// Output: "[Tools: Read -> file1.rs|file2.rs, Edit -> main.rs, Bash]"
fn format_tool_summary(tools: &[(String, Option<String>)]) -> String {
    use std::collections::BTreeMap;

    // Group files by tool name, preserving order via BTreeMap
    let mut grouped: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (name, file) in tools {
        let entry = grouped.entry(name.as_str()).or_default();
        if let Some(f) = file {
            if !entry.contains(&f.as_str()) {
                entry.push(f.as_str());
            }
        }
    }

    let parts: Vec<String> = grouped
        .into_iter()
        .map(|(name, files)| {
            if files.is_empty() {
                name.to_string()
            } else {
                format!("{} -> {}", name, files.join("|"))
            }
        })
        .collect();

    format!("[Tools: {}]", parts.join(", "))
}

/// Parse a duration string (e.g., "1d", "3h", "1w") into a cutoff DateTime
fn parse_duration_filter(since: &str) -> Result<chrono::DateTime<chrono::Utc>> {
    use chrono::Utc;

    let since = since.trim().to_lowercase();
    if since.len() < 2 {
        anyhow::bail!(tr!(
            "无效的时长：'{}'。写法如 '1d'、'3h'、'1w'",
            "Invalid duration: '{}'. Use format like '1d', '3h', '1w'",
            since
        ));
    }
    let (num_str, unit) = since.split_at(since.len() - 1);
    let num: i64 = num_str.parse().with_context(|| {
        tr!(
            "无效的时长数字：'{}'",
            "Invalid duration number: '{}'",
            num_str
        )
    })?;

    let duration = match unit {
        "m" => chrono::Duration::minutes(num),
        "h" => chrono::Duration::hours(num),
        "d" => chrono::Duration::days(num),
        "w" => chrono::Duration::weeks(num),
        _ => anyhow::bail!(tr!(
            "不支持的时长单位 '{}'。可用 m/h/d/w（如 '1d'、'3h'、'1w'）",
            "Unknown duration unit '{}'. Use m/h/d/w (e.g., '1d', '3h', '1w')",
            unit
        )),
    };

    Ok(Utc::now() - duration)
}

/// Calculate a 0.0-1.0 recency score (half-life: 7 days)
fn calculate_recency_score(last_activity: Option<&str>) -> f64 {
    use chrono::{DateTime, Utc};

    let Some(ts) = last_activity else {
        return 0.0;
    };
    let Ok(dt) = DateTime::parse_from_rfc3339(ts) else {
        return 0.0;
    };

    let hours_ago = Utc::now()
        .signed_duration_since(dt.with_timezone(&Utc))
        .num_hours() as f64;

    // Half-life of 168 hours (7 days): score = e^(-t * ln2 / 168)
    (-hours_ago / 168.0 * 0.693).exp()
}

/// Compact relative time for search output
fn format_compact_relative_time(timestamp: &str) -> String {
    use chrono::{DateTime, Utc};

    if let Ok(dt) = DateTime::parse_from_rfc3339(timestamp) {
        let duration = Utc::now().signed_duration_since(dt.with_timezone(&Utc));
        let minutes = duration.num_minutes();
        let hours = duration.num_hours();
        let days = duration.num_days();

        if minutes < 1 {
            tr!("刚刚", "now")
        } else if minutes < 60 {
            tr!("{} 分钟前", "{}m ago", minutes)
        } else if hours < 24 {
            tr!("{} 小时前", "{}h ago", hours)
        } else if days < 7 {
            tr!("{} 天前", "{}d ago", days)
        } else if days < 30 {
            tr!("{} 周前", "{}w ago", days / 7)
        } else {
            tr!("{} 个月前", "{}mo ago", days / 30)
        }
    } else {
        "?".to_string()
    }
}

/// Titles fall back to the first user message, which can be tens of KB; JSON output
/// caps them so one session cannot flood an agent's context.
const JSON_TITLE_CHARS: usize = 120;

#[derive(Debug, Clone)]
struct ResolvedMaintenanceSession {
    identity: crate::session_model::SessionIdentity,
    summary: Option<SessionSummary>,
    entry: Option<MaintenanceEntry>,
}

fn resolve_maintenance_session(
    summaries: &[SessionSummary],
    state: &crate::session_maintenance::state::MaintenanceState,
    session_id: &str,
    source_filter: SessionSourceFilter,
) -> Result<Option<ResolvedMaintenanceSession>> {
    let mut exact: HashMap<String, ResolvedMaintenanceSession> = HashMap::new();
    let mut prefix: HashMap<String, ResolvedMaintenanceSession> = HashMap::new();

    for summary in summaries {
        let identity = summary.identity()?;
        if !source_filter.includes(identity.source) {
            continue;
        }
        let bucket = match session_id_match_kind(&identity.session_id, session_id) {
            IdMatchKind::Exact => &mut exact,
            IdMatchKind::Prefix => &mut prefix,
            IdMatchKind::None => continue,
        };
        let key = identity_key(&identity);
        bucket
            .entry(key.clone())
            .and_modify(|candidate| candidate.summary = Some(summary.clone()))
            .or_insert_with(|| ResolvedMaintenanceSession {
                identity: identity.clone(),
                summary: Some(summary.clone()),
                entry: maintenance_state_for(state, &identity).cloned(),
            });
    }

    for (key, entry) in &state.entries {
        let identity = &entry.identity;
        if !source_filter.includes(identity.source) {
            continue;
        }
        let bucket = match session_id_match_kind(&identity.session_id, session_id) {
            IdMatchKind::Exact => &mut exact,
            IdMatchKind::Prefix => &mut prefix,
            IdMatchKind::None => continue,
        };
        bucket
            .entry(key.clone())
            .and_modify(|candidate| candidate.entry = Some(entry.clone()))
            .or_insert_with(|| ResolvedMaintenanceSession {
                identity: identity.clone(),
                summary: None,
                entry: Some(entry.clone()),
            });
    }

    // Exact wins outright, mirroring resolve_session_by_id.
    let candidates = if exact.is_empty() { prefix } else { exact };

    match candidates.into_values().collect::<Vec<_>>().as_slice() {
        [] => Ok(None),
        [candidate] => Ok(Some(candidate.clone())),
        candidates => {
            let details = candidates
                .iter()
                .map(|candidate| {
                    format!(
                        "  {}  id={}",
                        candidate.identity.source.as_str(),
                        candidate.identity.session_id
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            anyhow::bail!(tr!(
                "会话 ID '{session_id}' 对应多个会话，请用 --source 指定来源：\n{details}",
                "Ambiguous session ID '{session_id}'. Specify --source:\n{details}"
            ))
        }
    }
}

fn require_resolved_maintenance_session(
    summaries: &[SessionSummary],
    state: &crate::session_maintenance::state::MaintenanceState,
    session_id: &str,
    source_filter: SessionSourceFilter,
) -> Result<ResolvedMaintenanceSession> {
    resolve_maintenance_session(summaries, state, session_id, source_filter)?
        .ok_or_else(|| session_id_not_found(session_id))
}

fn maintenance_roots_for_handler(config_dir: &Path, roots: &SessionRoots) -> MaintenanceRoots {
    MaintenanceRoots {
        claude: roots.claude_projects.clone(),
        codex: roots.codex_sessions.clone(),
        omp: roots.omp_sessions.clone(),
        recycle: config_dir.join("session-recycle"),
    }
}

fn entry_from_summary(
    summary: &SessionSummary,
    roots: &MaintenanceRoots,
    keep: bool,
    explicit_test: bool,
) -> Result<MaintenanceEntry> {
    let candidate = candidate_from_summary(summary, roots, None, None)?;
    Ok(MaintenanceEntry {
        identity: candidate.identity,
        original_relative_path: candidate.original_relative_path,
        project_name: candidate.project_name,
        fingerprint: candidate.fingerprint.digest,
        lifecycle: LifecycleState::Visible,
        classifier_version: CLASSIFIER_VERSION,
        score: 0,
        reason_codes: Vec::new(),
        hidden_since: None,
        recycled_at: None,
        purged_at: None,
        keep,
        explicit_test,
    })
}

fn update_keep_marker(session_id: &str, keep: bool, source: SessionSourceFilter) -> Result<()> {
    let roots = SessionRoots::discover()?;
    let config_dir = ConfigManager::config_dir()?;
    let scan = scan_all_session_summaries_with_report_mode(
        None,
        source,
        MaintenanceScanMode::ObserveOnly,
    )?;
    let sessions = scan_summaries_for_mutation(scan)?;
    let store = StateStore::from_config_dir(&config_dir);
    let state = store.load().context("load session maintenance state")?;
    let resolved = require_resolved_maintenance_session(&sessions, &state, session_id, source)?;

    if keep
        && resolved
            .entry
            .as_ref()
            .is_some_and(|entry| entry.lifecycle == LifecycleState::PurgedLocal)
    {
        anyhow::bail!(tr!(
            "{} 会话 {} 的本机副本已清除，不能保留；暂不支持从远端恢复",
            "cannot keep {} session {}: local copy was purged; remote restore is not available yet",
            resolved.identity.source.as_str(),
            session_id
        ));
    }
    if keep
        && resolved.summary.is_none()
        && resolved
            .entry
            .as_ref()
            .is_some_and(|entry| entry.lifecycle == LifecycleState::Hidden)
    {
        anyhow::bail!(tr!(
            "{} 会话 {} 的本机副本已不存在，不能保留",
            "cannot keep {} session {}: hidden local copy is unavailable",
            resolved.identity.source.as_str(),
            session_id
        ));
    }

    let maintenance_roots = maintenance_roots_for_handler(&config_dir, &roots);
    if keep
        && resolved
            .entry
            .as_ref()
            .is_some_and(|entry| entry.lifecycle == LifecycleState::Recycled)
    {
        let entry = resolved.entry.as_ref().expect("recycled entry must exist");
        store.reject_mapped_mutation(entry.identity.source, &entry.original_relative_path)?;
        clean::clear_tombstone(&entry.identity.session_id)?;
        restore_session(&store, &maintenance_roots, entry, MutationAccess::Automatic)
            .with_context(|| {
                tr!(
                    "未能从回收区恢复会话，未标记保留",
                    "restore recycled session before keeping it"
                )
            })?;
    }

    store.update(|saved| {
        let key = identity_key(&resolved.identity);
        if !saved.entries.contains_key(&key) {
            let summary = resolved.summary.as_ref().with_context(|| {
                tr!(
                    "本机没有这个会话的文件，不能标记",
                    "session has no local copy to create maintenance marker"
                )
            })?;
            let entry = entry_from_summary(summary, &maintenance_roots, keep, false)?;
            saved.entries.insert(key.clone(), entry);
        }
        let entry = saved
            .entries
            .get_mut(&key)
            .context("maintenance entry disappeared while updating marker")?;
        entry.keep = keep;
        if keep
            && matches!(
                entry.lifecycle,
                LifecycleState::Hidden | LifecycleState::Visible
            )
        {
            entry.lifecycle = LifecycleState::Visible;
            entry.hidden_since = None;
            entry.recycled_at = None;
            entry.purged_at = None;
        }
        Ok(())
    })
}

fn render_maintenance_report(
    run: bool,
    report: &crate::session_maintenance::MaintenanceReport,
) -> String {
    tr!(
        "维护{}：候选 {}，隐藏 {}，回收 {}，清除 {}，恢复显示 {}，文件操作 {}，待处理 {}，警告 {}",
        "Maintenance {}: candidates={}, hidden={}, recycled={}, purged={}, restored_visible={}, file_actions={}, remaining_actions={}, warnings={}",
        if run { tr!("已执行", "applied") } else { tr!("预览", "dry-run") },
        report.candidates,
        report.hidden,
        report.recycled,
        report.purged,
        report.restored_visible,
        report.file_actions,
        report.remaining_actions,
        report.warnings
    )
}

fn ensure_maintenance_report_is_safe(
    report: &crate::session_maintenance::MaintenanceReport,
) -> Result<()> {
    if report.warnings > 0 {
        anyhow::bail!(tr!(
            "维护过程中有 {} 条警告，已进入保护模式；详情见 ccs 日志",
            "maintenance completed with {} warnings; fail-safe is active; check ccs log for details",
            report.warnings
        ));
    }
    Ok(())
}

/// Run or inspect session maintenance without implicit mutation.
pub fn handle_session_maintain(
    enable: bool,
    disable: bool,
    status: bool,
    dry_run: bool,
    run: bool,
    source: SessionSourceFilter,
) -> Result<()> {
    if enable || disable {
        FilterConfig::update_locked(|config| {
            config.session_maintenance.enabled = enable;
            Ok(())
        })?;
        println!(
            "{}",
            tr!(
                "会话自动维护{}。",
                "Session maintenance {}.",
                if enable {
                    tr!("已启用", "enabled")
                } else {
                    tr!("已停用", "disabled")
                }
            )
        );
        return Ok(());
    }

    let config = FilterConfig::load()?;
    if status || (!dry_run && !run) {
        let state = StateStore::from_config_dir(&ConfigManager::config_dir()?).load()?;
        let counts = state.entries.values().fold(
            HashMap::<LifecycleState, usize>::new(),
            |mut counts, entry| {
                *counts.entry(entry.lifecycle).or_default() += 1;
                counts
            },
        );
        println!(
            "{}",
            tr!(
                "会话自动维护: {}",
                "Session maintenance: {}",
                if config.session_maintenance.enabled {
                    tr!("已启用", "enabled")
                } else {
                    tr!("已停用", "disabled")
                }
            )
        );
        println!(
            "{}",
            tr!(
                "会话: 可见 {}，隐藏 {}，回收区 {}，本机已清除 {}",
                "Entries: visible={}, hidden={}, recycled={}, purged_local={}",
                counts.get(&LifecycleState::Visible).copied().unwrap_or(0),
                counts.get(&LifecycleState::Hidden).copied().unwrap_or(0),
                counts.get(&LifecycleState::Recycled).copied().unwrap_or(0),
                counts
                    .get(&LifecycleState::PurgedLocal)
                    .copied()
                    .unwrap_or(0)
            )
        );
        return Ok(());
    }

    let mode = if run {
        MaintenanceScanMode::ForceApply
    } else {
        MaintenanceScanMode::DryRun
    };
    let result = scan_all_session_summaries_with_report_mode(None, source, mode)?;
    emit_scan_warning(&result.diagnostics);
    let report = &result.maintenance_report;
    println!("{}", render_maintenance_report(run, report));
    ensure_maintenance_report_is_safe(report)
}

fn maintenance_lifecycle_label(lifecycle: LifecycleState) -> &'static str {
    match lifecycle {
        LifecycleState::Visible => "visible",
        LifecycleState::Hidden => "hidden",
        LifecycleState::Recycled => "recycled",
        LifecycleState::PurgedLocal => "purged_local",
    }
}

/// Explain the maintenance state of a session.
pub fn handle_session_explain(
    session_id: &str,
    json_output: bool,
    source: SessionSourceFilter,
) -> Result<()> {
    let scan = scan_all_session_summaries_with_report_mode(
        None,
        source,
        MaintenanceScanMode::ObserveOnly,
    )?;
    let diagnostics = scan.diagnostics;
    if !json_output {
        emit_scan_warning(&diagnostics);
    }
    let config_dir = ConfigManager::config_dir()?;
    let state = StateStore::from_config_dir(&config_dir).load()?;
    let resolved =
        require_resolved_maintenance_session(&scan.summaries, &state, session_id, source)?;
    let entry = resolved.entry.clone();
    let lifecycle = entry
        .as_ref()
        .map(|entry| entry.lifecycle)
        .unwrap_or(LifecycleState::Visible);
    let project = resolved
        .summary
        .as_ref()
        .map(|summary| summary.project_name.clone())
        .or_else(|| entry.as_ref().map(|entry| entry.project_name.clone()));
    let title = resolved
        .summary
        .as_ref()
        .map(|summary| summary.title.clone());
    let next_transition = match lifecycle {
        LifecycleState::Visible => "hide_if_classified_as_test_candidate",
        LifecycleState::Hidden => "recycle_after_threshold",
        LifecycleState::Recycled => "purge_after_threshold",
        LifecycleState::PurgedLocal => "none_without_remote_restore",
    };
    let payload = json!({
        "source": resolved.identity.source.as_str(),
        "session_id": resolved.identity.session_id,
        "project": project,
        "title": title,
        "lifecycle": lifecycle,
        "score": entry.as_ref().map(|entry| entry.score).unwrap_or(0),
        "reason_codes": entry.as_ref().map(|entry| entry.reason_codes.clone()).unwrap_or_default(),
        "hidden_since": entry.as_ref().and_then(|entry| entry.hidden_since),
        "recycled_at": entry.as_ref().and_then(|entry| entry.recycled_at),
        "purged_at": entry.as_ref().and_then(|entry| entry.purged_at),
        "keep": entry.as_ref().map(|entry| entry.keep).unwrap_or(false),
        "explicit_test": entry.as_ref().map(|entry| entry.explicit_test).unwrap_or(false),
        "next_transition": next_transition,
    });
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&attach_scan_diagnostics(payload, &diagnostics))?
        );
    } else {
        let (state, next) = match lifecycle {
            LifecycleState::Visible => (
                tr!("可见", "visible"),
                tr!("识别为测试会话后隐藏", "{next_transition}"),
            ),
            LifecycleState::Hidden => (
                tr!("已隐藏", "hidden"),
                tr!("到期后移入回收区", "{next_transition}"),
            ),
            LifecycleState::Recycled => (
                tr!("在回收区", "recycled"),
                tr!("到期后从本机清除", "{next_transition}"),
            ),
            LifecycleState::PurgedLocal => (
                tr!("本机已清除", "purged_local"),
                tr!("无", "{next_transition}"),
            ),
        };
        let flag = |set: bool| {
            if set {
                tr!("是", "true")
            } else {
                tr!("否", "false")
            }
        };
        println!(
            "{}",
            tr!(
                "{}:{} 状态={} 得分={} 保留={} 测试标记={} 下一步={}",
                "{}:{} lifecycle={} score={} keep={} explicit_test={} next={}",
                resolved.identity.source.as_str(),
                resolved.identity.session_id,
                state,
                entry.as_ref().map(|entry| entry.score).unwrap_or(0),
                flag(entry.as_ref().is_some_and(|entry| entry.keep)),
                flag(entry.as_ref().is_some_and(|entry| entry.explicit_test)),
                next
            )
        );
        if let Some(entry) = entry {
            println!(
                "{}",
                tr!(
                    "原因: {}",
                    "Reasons: {}",
                    serde_json::to_string(&entry.reason_codes)?
                )
            );
        }
    }
    Ok(())
}

/// Update the keep marker, restoring hidden/recycled sessions when requested.
pub fn handle_session_keep(
    session_id: &str,
    keep: bool,
    source: SessionSourceFilter,
) -> Result<()> {
    update_keep_marker(session_id, keep, source)?;
    println!(
        "{}",
        tr!(
            "会话 {} {}。",
            "Session {} {}.",
            session_id,
            if keep {
                tr!("已标记保留", "kept")
            } else {
                tr!("已取消保留", "unkept")
            }
        )
    );
    Ok(())
}

/// Update the explicit test marker without immediately changing lifecycle.
pub fn handle_session_mark_test(
    session_id: &str,
    marked: bool,
    source: SessionSourceFilter,
) -> Result<()> {
    let roots = SessionRoots::discover()?;
    let config_dir = ConfigManager::config_dir()?;
    let scan = scan_all_session_summaries_with_report_mode(
        None,
        source,
        MaintenanceScanMode::ObserveOnly,
    )?;
    let sessions = scan_summaries_for_mutation(scan)?;
    let store = StateStore::from_config_dir(&config_dir);
    let state = store.load().context("load session maintenance state")?;
    let resolved = require_resolved_maintenance_session(&sessions, &state, session_id, source)?;
    let maintenance_roots = maintenance_roots_for_handler(&config_dir, &roots);
    store.update(|saved| {
        let key = identity_key(&resolved.identity);
        if !saved.entries.contains_key(&key) {
            if !marked {
                return Ok(());
            }
            let summary = resolved.summary.as_ref().with_context(|| {
                tr!(
                    "本机没有这个会话的文件，不能标记",
                    "session has no local copy to create maintenance marker"
                )
            })?;
            saved.entries.insert(
                key.clone(),
                entry_from_summary(summary, &maintenance_roots, false, marked)?,
            );
        } else if let Some(entry) = saved.entries.get_mut(&key) {
            entry.explicit_test = marked;
        }
        Ok(())
    })?;
    println!(
        "{}",
        tr!(
            "会话 {} {}。",
            "Session {} {}.",
            session_id,
            if marked {
                tr!("已标记为测试", "marked as test")
            } else {
                tr!("已取消测试标记", "unmarked as test")
            }
        )
    );
    Ok(())
}

/// Rename session (non-interactive) using an explicit source filter.
pub fn handle_session_rename_with_source(
    session_id: &str,
    new_title: &str,
    source: SessionSourceFilter,
) -> Result<()> {
    let sessions =
        scan_summaries_for_mutation(scan_all_session_summaries_with_report(None, source)?)?;
    let session = resolve_session_by_id(&sessions, session_id, source)?;
    ensure_can_rename(session)?;
    rename_session_with_guard(session, new_title)?;
    println!(
        "{}",
        tr!(
            "{} 标题已修改",
            "{} Session renamed successfully!",
            tr!("成功:", "SUCCESS:").green().bold()
        )
    );
    Ok(())
}

/// Rename session using the legacy all-sources behavior.
#[allow(dead_code)] // Re-exported deprecated handler retained for downstream CLI/library compatibility.
#[deprecated(note = "use handle_session_rename_with_source")]
pub fn handle_session_rename(session_id: &str, new_title: &str) -> Result<()> {
    handle_session_rename_with_source(session_id, new_title, SessionSourceFilter::All)
}

/// Delete session (non-interactive) using an explicit source filter.
pub fn handle_session_delete_with_source(
    session_id: &str,
    force: bool,
    source: SessionSourceFilter,
) -> Result<()> {
    let sessions =
        scan_summaries_for_mutation(scan_all_session_summaries_with_report(None, source)?)?;
    let session = resolve_session_by_id(&sessions, session_id, source)?;
    ensure_can_delete(session)?;

    if !force {
        println!(
            "{} {}",
            tr!("警告:", "WARNING:").red().bold(),
            tr!("即将删除会话:", "About to delete session:").red()
        );
        println!(
            "{}",
            tr!("  标题: {}", "  Title: {}", session.display_title(50))
        );
        println!(
            "{}",
            tr!("  文件: {}", "  File: {}", session.file_path.display())
        );
        println!();

        let confirm = Confirm::new(&tr!("确定删除？", "Proceed with deletion?"))
            .with_default(false)
            .prompt();

        if !matches!(confirm, Ok(true)) {
            println!("{}", tr!("已取消删除。", "Delete cancelled.").yellow());
            return Ok(());
        }
    }

    delete_session_with_commit(session, DeleteReason::Explicit)?;
    println!(
        "{}",
        tr!(
            "{} 会话已删除",
            "{} Session deleted successfully!",
            tr!("成功:", "SUCCESS:").green().bold()
        )
    );
    Ok(())
}

/// Delete session using the legacy all-sources behavior.
#[allow(dead_code)] // Re-exported deprecated handler retained for downstream CLI/library compatibility.
#[deprecated(note = "use handle_session_delete_with_source")]
pub fn handle_session_delete(session_id: &str, force: bool) -> Result<()> {
    handle_session_delete_with_source(session_id, force, SessionSourceFilter::All)
}

fn validate_hidden_restore_candidate(
    entry: &MaintenanceEntry,
    summary: Option<&SessionSummary>,
    roots: &MaintenanceRoots,
) -> Result<()> {
    let summary = summary.with_context(|| {
        tr!(
            "无法恢复隐藏的会话：本机没有扫描到它",
            "cannot restore hidden session: no scanned local summary"
        )
    })?;
    if !summary.is_valid() {
        anyhow::bail!(tr!(
            "无法恢复隐藏的会话：本机文件内容无效",
            "cannot restore hidden session: local summary is not valid"
        ))
    }
    let source_root = roots.source_root(entry.identity.source);
    validate_directory_root(source_root)?;
    let expected_path = safe_join_within_root(source_root, &entry.original_relative_path)?;
    if summary.file_path != expected_path {
        anyhow::bail!(tr!(
            "无法恢复隐藏的会话：本机文件的位置与记录不一致",
            "cannot restore hidden session: scanned local path does not match state"
        ))
    }
    validate_regular_candidate(source_root, &summary.file_path).with_context(|| {
        tr!(
            "无法恢复隐藏的会话：本机文件不可用",
            "cannot restore hidden session: local copy is unavailable"
        )
    })
}

/// Check Claude's deterministic recycled copy before allowing sync-repository fallback.
///
/// `Ok(false)` is reserved for a missing recycle root or final file. Every other
/// failure is a real local-copy error and must be returned to the caller.
fn claude_recycled_copy_is_available(
    entry: &MaintenanceEntry,
    roots: &MaintenanceRoots,
    allow_empty: bool,
) -> Result<bool> {
    match fs::symlink_metadata(&roots.recycle) {
        Ok(_) => validate_directory_root(&roots.recycle)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };

    let final_path = safe_join_within_root(
        &roots.recycle,
        &crate::session_maintenance::recycle::recycle_relative_path(entry),
    )?;
    match fs::symlink_metadata(&final_path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            anyhow::bail!(
                "Claude recycled copy is a symlink: {}",
                final_path.display()
            )
        }
        Ok(metadata) if !metadata.is_file() => {
            anyhow::bail!(
                "Claude recycled copy is not a regular file: {}",
                final_path.display()
            )
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    }

    validate_regular_candidate(&roots.recycle, &final_path)?;
    let actual = fingerprint_file(&final_path)?.digest;
    if actual != entry.fingerprint {
        anyhow::bail!("Claude recycled copy fingerprint mismatch")
    }
    if allow_empty {
        return Ok(true);
    }

    let session = ConversationSession::from_file(&final_path)
        .context("parse Claude recycled copy before restore")?;
    let summary = SessionSummary::from_session(&session, &entry.project_name, &roots.claude);
    if !summary.is_valid() {
        anyhow::bail!("Claude recycled copy is not semantically valid")
    }
    Ok(true)
}

fn validate_claude_local_recovery_copy(
    entry: &MaintenanceEntry,
    roots: &MaintenanceRoots,
) -> Result<Option<String>> {
    let source_root = &roots.claude;
    validate_directory_root(source_root)?;
    let expected_path = safe_join_within_root(source_root, &entry.original_relative_path)?;
    match fs::symlink_metadata(&expected_path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            anyhow::bail!(
                "Claude local recovery copy is a symlink: {}",
                expected_path.display()
            )
        }
        Ok(metadata) if !metadata.is_file() => {
            anyhow::bail!(
                "Claude local recovery copy is not a regular file: {}",
                expected_path.display()
            )
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }

    validate_regular_candidate(source_root, &expected_path)?;
    let session = ConversationSession::from_file(&expected_path)
        .context("parse Claude local recovery copy")?;
    if session.session_id != entry.identity.session_id {
        anyhow::bail!("Claude local recovery copy session identity does not match state")
    }
    let summary = SessionSummary::from_session(&session, &entry.project_name, source_root);
    if !summary.is_valid() {
        anyhow::bail!("Claude local recovery copy is not semantically valid")
    }
    Ok(Some(fingerprint_file(&expected_path)?.digest))
}

fn finalize_claude_local_recovery(
    store: &StateStore,
    roots: &MaintenanceRoots,
    requested: &MaintenanceEntry,
) -> Result<bool> {
    store.transaction(|locked| {
        if locked.state.pending.is_some() {
            anyhow::bail!("cannot finalize Claude restore while maintenance is pending")
        }
        let key = identity_key(&requested.identity);
        let current = locked
            .state
            .entries
            .get(&key)
            .cloned()
            .with_context(|| format!("maintenance entry not found: {key}"))?;
        if current.identity != requested.identity
            || current.identity.source != SessionSource::Claude
            || current.fingerprint != requested.fingerprint
            || current.original_relative_path != requested.original_relative_path
            || !matches!(
                current.lifecycle,
                LifecycleState::Recycled | LifecycleState::PurgedLocal
            )
        {
            anyhow::bail!("stale Claude maintenance entry for {key}")
        }
        let Some(fingerprint) = validate_claude_local_recovery_copy(&current, roots)? else {
            return Ok(false);
        };
        let entry = locked
            .state
            .entries
            .get_mut(&key)
            .context("maintenance entry disappeared while finalizing restore")?;
        entry.lifecycle = LifecycleState::Visible;
        entry.keep = true;
        entry.hidden_since = None;
        entry.recycled_at = None;
        entry.purged_at = None;
        entry.fingerprint = fingerprint;
        locked.persist()?;
        Ok(true)
    })
}

/// Restore a session that exists in the sync repo but is missing locally.
pub fn handle_session_restore_with_source(
    session_id: Option<&str>,
    source: SessionSourceFilter,
) -> Result<()> {
    let mut stale_claude_entry = None;
    if let Some(target_id) = session_id {
        let roots = SessionRoots::discover()?;
        let config_dir = ConfigManager::config_dir()?;
        let maintenance_roots = maintenance_roots_for_handler(&config_dir, &roots);
        let store = StateStore::from_config_dir(&config_dir);
        let mut maintenance_state = store.load().context("load session maintenance state")?;
        if maintenance_state.pending.is_some() {
            // Where automatic maintenance may not touch files, nothing else settles this.
            reconcile_pending(
                &store,
                &maintenance_roots,
                chrono::Utc::now(),
                MutationAccess::UserRequested,
            )
            .with_context(|| {
                tr!(
                    "上次中断的回收操作未能完成",
                    "An interrupted recycle operation could not be finished"
                )
            })?;
            maintenance_state = store.load().context("load session maintenance state")?;
        }
        let scan = scan_all_session_summaries_with_report_mode(
            None,
            source,
            MaintenanceScanMode::ObserveOnly,
        )?;
        emit_scan_warning(&scan.diagnostics);
        let resolved =
            resolve_maintenance_session(&scan.summaries, &maintenance_state, target_id, source);

        match resolved {
            Ok(Some(resolved)) => {
                if scan.diagnostics.degraded() {
                    anyhow::bail!(tr!(
                        "会话没有扫描完整，未做任何改动：{}",
                        "session mutation aborted because the source scan was incomplete: {}",
                        scan.diagnostics.summary_line()
                    ));
                }
                let identity = resolved.identity.clone();
                if let Some(entry) = resolved.entry {
                    match entry.lifecycle {
                        LifecycleState::Hidden => {
                            validate_hidden_restore_candidate(
                                &entry,
                                resolved.summary.as_ref(),
                                &maintenance_roots,
                            )?;
                            store.update(|state| {
                                if state.pending.is_some() {
                                    anyhow::bail!(tr!(
                                        "有维护操作尚未完成，暂时不能恢复隐藏的会话",
                                        "cannot restore hidden session while a maintenance operation is pending"
                                    ))
                                }
                                let key = identity_key(&entry.identity);
                                let current = state
                                    .entries
                                    .get_mut(&key)
                                    .context("maintenance entry disappeared while restoring")?;
                                if current.identity != entry.identity
                                    || current.fingerprint != entry.fingerprint
                                    || current.original_relative_path != entry.original_relative_path
                                    || current.lifecycle != LifecycleState::Hidden
                                {
                                    anyhow::bail!(
                                        "maintenance entry changed while restoring hidden session"
                                    )
                                }
                                validate_hidden_restore_candidate(
                                    current,
                                    resolved.summary.as_ref(),
                                    &maintenance_roots,
                                )?;
                                current.lifecycle = LifecycleState::Visible;
                                current.keep = true;
                                current.hidden_since = None;
                                Ok(())
                            })?;
                            println!(
                                "{}",
                                tr!(
                                    "{} 会话已恢复显示：{}",
                                    "{} Restored session visibility: {}",
                                    tr!("成功:", "SUCCESS:").green().bold(),
                                    target_id
                                )
                            );
                            return Ok(());
                        }
                        LifecycleState::Recycled => {
                            // A cleaned session may be empty on purpose; its fingerprint is
                            // still verified by the restore itself.
                            let cleaned = maintenance_state.cleaned_record(&entry).is_some();
                            let available = if identity.source == SessionSource::Claude {
                                claude_recycled_copy_is_available(
                                    &entry,
                                    &maintenance_roots,
                                    cleaned,
                                )?
                            } else if cleaned {
                                true
                            } else {
                                let available = load_recycled_summaries(
                                    &maintenance_roots,
                                    &maintenance_state,
                                    source,
                                )?
                                .iter()
                                .any(|summary| {
                                    summary.source == identity.source.as_str()
                                        && summary.session_id == identity.session_id
                                });
                                if !available {
                                    anyhow::bail!(tr!(
                                        "本机没有 {} 会话 {} 的回收副本",
                                        "No local recycled copy is available for {} session {}",
                                        identity.source.label(),
                                        target_id
                                    ));
                                }
                                true
                            };
                            if available {
                                clean::clear_tombstone(&identity.session_id)?;
                                restore_session(
                                    &store,
                                    &maintenance_roots,
                                    &entry,
                                    MutationAccess::UserRequested,
                                )?;
                                store.update(|state| {
                                    let key = identity_key(&entry.identity);
                                    if let Some(current) = state.entries.get_mut(&key) {
                                        current.keep = true;
                                    }
                                    Ok(())
                                })?;
                                println!(
                                    "{}",
                                    tr!(
                                        "{} 会话已恢复：{}",
                                        "{} Restored session: {}",
                                        tr!("成功:", "SUCCESS:").green().bold(),
                                        target_id
                                    )
                                );
                                return Ok(());
                            }
                            if identity.source == SessionSource::Claude {
                                stale_claude_entry = Some(entry.clone());
                            }
                        }
                        LifecycleState::Visible => {
                            if let Some(summary) = resolved.summary.as_ref() {
                                if !summary.is_valid() {
                                    anyhow::bail!(tr!(
                                        "本机的会话文件内容无效",
                                        "local session summary is not valid"
                                    ))
                                }
                                store.update(|state| {
                                    let key = identity_key(&entry.identity);
                                    if let Some(current) = state.entries.get_mut(&key) {
                                        current.keep = true;
                                    }
                                    Ok(())
                                })?;
                                println!(
                                    "{}",
                                    tr!(
                                        "{} 会话就在本机：{}",
                                        "{} Session already local: {}",
                                        tr!("成功:", "SUCCESS:").green().bold(),
                                        target_id
                                    )
                                );
                                return Ok(());
                            }
                        }
                        LifecycleState::PurgedLocal => {
                            if identity.source == SessionSource::Claude {
                                stale_claude_entry = Some(entry.clone());
                            }
                        }
                    }
                }
                if identity.source != SessionSource::Claude {
                    anyhow::bail!(tr!(
                        "本机没有 {} 会话 {} 的回收副本",
                        "No local recycled copy is available for {} session {}",
                        identity.source.label(),
                        target_id
                    ));
                }
            }
            Ok(None) if !source.includes_claude() => {
                anyhow::bail!(tr!(
                    "本机没有 {} 会话 {} 的回收副本",
                    "No local recycled copy is available for {} session {}",
                    match source {
                        SessionSourceFilter::Codex => "CX",
                        SessionSourceFilter::Omp => "OM",
                        _ => "CC",
                    },
                    target_id
                ));
            }
            Ok(None) => {}
            Err(error) => return Err(error),
        }

        if let Some(entry) = stale_claude_entry.as_ref() {
            if finalize_claude_local_recovery(&store, &maintenance_roots, entry)? {
                println!(
                    "{}",
                    tr!(
                        "{} 会话已恢复：{}",
                        "{} Restored session: {}",
                        tr!("成功:", "SUCCESS:").green().bold(),
                        target_id
                    )
                );
                return Ok(());
            }
        }

        if !source.includes_claude() {
            anyhow::bail!(tr!(
                "本机没有 {} 会话 {} 的回收副本",
                "No local recycled copy is available for {} session {}",
                match source {
                    SessionSourceFilter::Codex => "CX",
                    SessionSourceFilter::Omp => "OM",
                    _ => "CC",
                },
                target_id
            ));
        }
    }

    ensure_restore_source_supported(source)?;
    let state = SyncState::load().with_context(|| {
        tr!(
            "读取同步状态失败（是否已设置同步？）",
            "Failed to load sync state (is sync configured?)"
        )
    })?;
    let filter = FilterConfig::load()?;
    let claude_dir = claude_projects_dir()?;
    let mappings = filter.root_mappings()?;
    let local_roots = crate::project_roots::enumerate(&claude_dir, &mappings)?;
    let partial_checkout = crate::sync::scope::prepare_restore(&state, &filter, session_id)?;
    let scope_hint = tr!(
        "只查找了同步范围内的项目；其他项目用 `ccs session restore <会话ID>` 恢复，或用 `ccs scope` 加入范围",
        "Only projects in the sync scope were searched; restore others with `ccs session restore <session ID>`, or add them with `ccs scope`"
    );
    let remote_projects_path = state.sync_repo_path.join(&filter.sync_subdirectory);

    if !remote_projects_path.exists() {
        println!(
            "{}",
            tr!(
                "同步仓库是空的，或尚未初始化。",
                "Sync repository is empty or not initialized."
            )
            .yellow()
        );
        return Ok(());
    }
    let remote_projects_dir =
        validate_sync_projects_root(&state.sync_repo_path, &remote_projects_path)?;

    println!(
        "{}",
        tr!(
            "{}同步仓库中本机缺失的会话...",
            "{} missing sessions from sync repo...",
            tr!("正在查找", "Scanning").cyan()
        )
    );

    // Judged by the files on disk, not by the sync filters: a session that is only
    // excluded from syncing is not missing.
    let mut local_ids = HashSet::new();
    for root in &local_roots {
        for file in fs::read_dir(&root.physical_root)? {
            let path = file?.path();
            if path.extension().is_some_and(|extension| extension == "jsonl") {
                local_ids.extend(path.file_stem().map(|stem| stem.to_string_lossy().into_owned()));
            }
        }
    }
    let missing = missing_sessions(&remote_projects_dir, &filter, &local_ids, session_id);

    if missing.is_empty() {
        if stale_claude_entry.is_some() {
            anyhow::bail!(tr!(
                "回收区和同步仓库里都没有可用的副本，无法恢复这个会话",
                "Claude maintenance entry has no valid local recovery copy and no sync-repo copy"
            ));
        }
        println!();
        println!(
            "{}",
            tr!(
                "同步仓库中没有本机缺失的会话。",
                "No missing sessions found in sync repo."
            )
            .green()
        );
        println!(
            "{}",
            tr!(
                "本机会话是完整的。",
                "Your local directory is fully up to date."
            )
            .dimmed()
        );
        if partial_checkout {
            println!("{}", scope_hint.as_str().dimmed());
        }
        return Ok(());
    }

    let projects_by_name = if filter.use_project_name_only {
        crate::sync::discovery::local_projects_by_name(&local_roots)
    } else {
        HashMap::new()
    };
    let mut missing: Vec<MissingSession> = missing
        .into_iter()
        .map(|session| {
            MissingSession::new(&session, &remote_projects_dir, &claude_dir, &filter, &projects_by_name)
        })
        .collect::<Result<_>>()?;
    missing.sort_by(|a, b| b.summary.last_activity.cmp(&a.summary.last_activity));

    // 5. If specific session_id is provided, restore it directly
    if let Some(target_id) = session_id {
        let Some(target) = missing
            .iter_mut()
            .find(|session| session.summary.session_id == target_id)
        else {
            anyhow::bail!(tr!(
                "本机缺失的会话中没有这个 ID：{}",
                "Session ID {} not found among missing sessions",
                target_id
            ));
        };

        if let Some(entry) = stale_claude_entry.as_ref() {
            // Back to where it was recycled from.
            target.destination = entry.original_relative_path.clone();
        }
        do_restore(
            target,
            &remote_projects_dir,
            &claude_dir,
            &mappings,
            &state.sync_repo_path,
        )?;
        if let Some(entry) = stale_claude_entry.as_ref() {
            let fallback_config_dir = ConfigManager::config_dir()?;
            let fallback_roots = SessionRoots::discover()?;
            let fallback_store = StateStore::from_config_dir(&fallback_config_dir);
            let fallback_maintenance_roots =
                maintenance_roots_for_handler(&fallback_config_dir, &fallback_roots);
            if !finalize_claude_local_recovery(&fallback_store, &fallback_maintenance_roots, entry)?
            {
                anyhow::bail!(
                    "sync restore did not create the expected Claude local recovery copy"
                );
            }
        }
        println!(
            "{}",
            tr!(
                "{} 会话已恢复：{}",
                "{} Restored session: {}",
                tr!("成功:", "SUCCESS:").green().bold(),
                target.summary.display_title(50)
            )
        );
        return Ok(());
    }

    // 6. Otherwise, interactive selection
    println!();
    println!(
        "{}",
        tr!(
            "{} 同步仓库中有 {} 个会话本机没有:",
            "{} Found {} session(s) in sync repo that are missing locally:",
            tr!("恢复:", "Restore:").cyan().bold(),
            missing.len()
        )
    );
    if partial_checkout {
        println!("{}", scope_hint.as_str().dimmed());
    }
    println!();

    let mut options = Vec::new();
    for MissingSession { summary, .. } in &missing {
        let time = summary
            .last_activity
            .as_ref()
            .map(|t| format_relative_time(t))
            .unwrap_or_else(|| tr!("未知", "unknown"));

        options.push(tr!(
            "{} [{}] {} 条  {}",
            "{} [{}] {} msgs  {}",
            pad_to_width(&summary.display_title(40), 40).dimmed(),
            summary.project_name.cyan(),
            summary.message_count,
            time
        ));
    }
    options.push(tr!("取消", "Cancel"));

    let selection = inquire::Select::new(
        &tr!("选择要恢复的会话:", "Select a session to restore:"),
        options,
    )
    .with_page_size(15)
    .with_help_message(&tr!(
        "↑↓ 移动，回车选择，输入文字筛选",
        "↑↓ to move, enter to select, type to filter"
    ))
    .raw_prompt();

    match selection {
        // The row after the sessions is "Cancel".
        Ok(selected) if selected.index < missing.len() => {
            let target = &missing[selected.index];
            do_restore(
                target,
                &remote_projects_dir,
                &claude_dir,
                &mappings,
                &state.sync_repo_path,
            )?;
            println!();
            println!(
                "{}",
                tr!(
                    "{} 会话已恢复：{}",
                    "{} Restored session: {}",
                    tr!("成功:", "SUCCESS:").green().bold(),
                    target.summary.display_title(50)
                )
            );
        }
        _ => {
            println!("{}", tr!("已取消恢复。", "Restore cancelled.").yellow());
        }
    }

    Ok(())
}

/// Restore a session using the legacy all-sources behavior.
#[allow(dead_code)] // Re-exported deprecated handler retained for downstream CLI/library compatibility.
#[deprecated(note = "use handle_session_restore_with_source")]
pub fn handle_session_restore(session_id: Option<&str>) -> Result<()> {
    handle_session_restore_with_source(session_id, SessionSourceFilter::All)
}

/// A session of the sync repository that this device does not have.
struct MissingSession {
    summary: SessionSummary,
    /// Below the repository's projects directory.
    source: PathBuf,
    /// Below the local projects directory.
    destination: PathBuf,
}

impl MissingSession {
    fn new(
        session: &ConversationSession,
        remote_projects_dir: &Path,
        claude_dir: &Path,
        filter: &FilterConfig,
        projects_by_name: &HashMap<String, Vec<PathBuf>>,
    ) -> Result<Self> {
        let source = Path::new(&session.file_path)
            .strip_prefix(remote_projects_dir)
            .context("session path is outside the sync projects root")?
            .to_path_buf();
        let project = source.parent().context("session has no project")?;
        let name = session.project_name().unwrap_or("unknown");
        let local_project = if filter.use_project_name_only {
            let known = project.to_str().and_then(|project| {
                pick_local_project(projects_by_name.get(project)?, project, session.cwd())
            });
            match (known, session.cwd()) {
                (Some(known), _) => known.strip_prefix(claude_dir)?.to_path_buf(),
                // Where Claude Code looks for it once the project is opened here.
                (None, Some(cwd)) => encode_project_dir(cwd).into(),
                (None, None) => project.to_path_buf(),
            }
        } else {
            project.to_path_buf()
        };
        let file = source.file_name().context("session path has no filename")?;
        Ok(Self {
            summary: SessionSummary::from_session(session, name, &claude_dir.join(&local_project)),
            destination: local_project.join(file),
            source,
        })
    }
}

/// Sessions of the repository whose ID is not in `local_ids`, or only `wanted`.
///
/// Reads each file just far enough to know its ID and parses only those returned.
fn missing_sessions(
    remote_projects_dir: &Path,
    filter: &FilterConfig,
    local_ids: &HashSet<String>,
    wanted: Option<&str>,
) -> Vec<ConversationSession> {
    use rayon::prelude::*;
    let sessions: Vec<ConversationSession> =
        crate::sync::discovery::collect_session_candidates(remote_projects_dir, filter)
            .into_par_iter()
            .filter(|path| {
                let id = crate::parser::first_entry_value(path, |entry| entry.session_id.clone())
                    .ok()
                    .flatten()
                    .or_else(|| path.file_stem()?.to_str().map(str::to_string));
                id.is_some_and(|id| {
                    !local_ids.contains(&id) && wanted.is_none_or(|wanted| wanted == id)
                })
            })
            .filter_map(|path| ConversationSession::from_file(&path).ok())
            .collect();
    crate::sync::discovery::dedup_sessions(sessions)
}

fn do_restore(
    target: &MissingSession,
    remote_projects_dir: &Path,
    local_projects_dir: &Path,
    mappings: &[crate::project_roots::ProjectRootMapping],
    sync_repo_path: &Path,
) -> Result<()> {
    let remote_projects_dir = validate_sync_projects_root(sync_repo_path, remote_projects_dir)?;
    // Validate the remote source immediately before opening it. This rejects
    // file symlinks and symlinked parent components rather than following them.
    let source = safe_join_within_root(&remote_projects_dir, &target.source)?;
    validate_regular_candidate(&remote_projects_dir, &source)?;

    let (root, relative) =
        crate::project_roots::file_boundary(local_projects_dir, mappings, &target.destination)?;
    let destination = crate::path_security::prepare_regular_file_destination(&root, &relative)?;
    // An existing session may be open in Claude Code; never touch it.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&destination)
        .with_context(|| {
            tr!(
                "本机已有这个文件，未覆盖：{}",
                "This file already exists locally and was not overwritten: {}",
                destination.display()
            )
        })?;
    // Otherwise the next pull would apply the old deletion to the restored session.
    let restored = clean::clear_tombstone(&target.summary.session_id)
        .and_then(|()| Ok(std::io::copy(&mut fs::File::open(&source)?, &mut file)?))
        .and_then(|_| Ok(file.sync_all()?));
    if let Err(error) = restored {
        let _ = fs::remove_file(&destination);
        return Err(error.context(tr!("恢复失败：{}", "Restore failed: {}", source.display())));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    fn make_msg(index: usize, content: &str) -> DisplayMessage {
        DisplayMessage {
            index,
            role: "assistant".to_string(),
            timestamp: None,
            content: content.to_string(),
            tool_output: None,
        }
    }

    fn make_test_summary(
        session_id: &str,
        project_name: &str,
        source: SessionSource,
    ) -> SessionSummary {
        SessionSummary {
            source: source.as_str().to_string(),
            session_id: session_id.to_string(),
            title: "Test session".to_string(),
            project_name: project_name.to_string(),
            project_dir: PathBuf::from("/tmp/project"),
            cwd: Some("/tmp/project".to_string()),
            file_path: PathBuf::from(format!("/tmp/{session_id}.jsonl")),
            message_count: 2,
            user_message_count: 1,
            assistant_message_count: 1,
            first_timestamp: Some("2026-08-02T00:00:00Z".to_string()),
            last_activity: Some("2026-08-02T00:01:00Z".to_string()),
            file_size: 100,
            has_custom_title: false,
            first_prompt_title: None,
        }
    }

    #[test]
    fn visible_summaries_hides_maintenance_states_by_default() {
        let visible = make_test_summary("visible", "project", SessionSource::Claude);
        let hidden = make_test_summary("hidden", "project", SessionSource::Claude);
        let unknown = make_test_summary("unknown", "project", SessionSource::Claude);
        let mut states = HashMap::new();
        states.insert(visible.identity().unwrap(), LifecycleState::Visible);
        states.insert(hidden.identity().unwrap(), LifecycleState::Hidden);
        states.insert(
            make_test_summary("recycled", "project", SessionSource::Claude)
                .identity()
                .unwrap(),
            LifecycleState::Recycled,
        );
        let visibility = VisibilityIndex { states };
        let filtered = visible_summaries(
            vec![visible.clone(), hidden.clone(), unknown.clone()],
            &visibility,
            false,
        );
        assert_eq!(
            filtered
                .iter()
                .map(|summary| summary.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["visible", "unknown"]
        );
        assert_eq!(visible_summaries(vec![hidden], &visibility, true).len(), 1);
    }

    #[test]
    fn maintenance_settings_are_loaded_from_config_toml() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join("config.toml"),
            "[session_maintenance]\nenabled = true\n",
        )
        .unwrap();
        assert!(
            maintenance_settings_from_config_dir(temp.path())
                .session_maintenance
                .enabled
        );
    }

    #[test]
    fn disabled_maintenance_keeps_existing_hidden_and_recycled_out_of_default_summaries() {
        let (_temp, roots, config) = make_scan_fixture();
        fs::write(
            roots.claude_projects.join("project-valid/recycled.jsonl"),
            r#"{"type":"user","sessionId":"cc-recycled","cwd":"/tmp/demo","timestamp":"2026-08-02T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
        )
        .unwrap();
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("config.toml"),
            "[session_maintenance]\nenabled = false\n",
        )
        .unwrap();

        let initial = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
        )
        .unwrap();
        let store = crate::session_maintenance::state::StateStore::from_config_dir(&config);
        store
            .update(|saved| {
                for (session_id, lifecycle) in [
                    ("cc-1", LifecycleState::Hidden),
                    ("cc-recycled", LifecycleState::Recycled),
                ] {
                    let summary = initial
                        .summaries
                        .iter()
                        .find(|summary| summary.session_id == session_id)
                        .unwrap();
                    let identity = summary.identity().unwrap();
                    saved.entries.insert(
                        crate::session_maintenance::state::identity_key(&identity),
                        crate::session_maintenance::state::MaintenanceEntry {
                            identity,
                            original_relative_path: summary
                                .file_path
                                .strip_prefix(&roots.claude_projects)
                                .unwrap()
                                .to_path_buf(),
                            project_name: summary.project_name.clone(),
                            fingerprint: crate::session_cache::fingerprint_file(&summary.file_path)
                                .unwrap()
                                .digest,
                            lifecycle,
                            classifier_version:
                                crate::session_maintenance::classifier::CLASSIFIER_VERSION,
                            score: 100,
                            reason_codes: vec![
                                crate::session_maintenance::classifier::ReasonCode::ExplicitTestMarker,
                            ],
                            hidden_since: Some(chrono::Utc::now()),
                            recycled_at: (lifecycle == LifecycleState::Recycled)
                                .then_some(chrono::Utc::now()),
                            purged_at: None,
                            keep: false,
                            explicit_test: true,
                        },
                    );
                }
                Ok(())
            })
            .unwrap();

        let result = scan_all_session_summaries_with_roots_mode(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
            MaintenanceScanMode::ApplyFileActions,
        )
        .unwrap();
        let visible = visible_summaries(result.summaries, &result.visibility, false);

        assert!(visible.is_empty());
    }

    #[test]
    fn observe_only_search_scan_does_not_recycle_source_file() {
        let (_temp, roots, config) = make_scan_fixture();
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("config.toml"),
            "[session_maintenance]\nenabled = true\n",
        )
        .unwrap();
        let initial = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
        )
        .unwrap();
        let summary = initial
            .summaries
            .iter()
            .find(|summary| summary.session_id == "cc-1")
            .unwrap();
        let identity = summary.identity().unwrap();
        let fingerprint = crate::session_cache::fingerprint_file(&summary.file_path)
            .unwrap()
            .digest;
        crate::session_maintenance::state::StateStore::from_config_dir(&config)
            .update(|saved| {
                saved.entries.insert(
                    crate::session_maintenance::state::identity_key(&identity),
                    crate::session_maintenance::state::MaintenanceEntry {
                        identity,
                        original_relative_path: summary
                            .file_path
                            .strip_prefix(&roots.claude_projects)
                            .unwrap()
                            .to_path_buf(),
                        project_name: summary.project_name.clone(),
                        fingerprint,
                        lifecycle: LifecycleState::Hidden,
                        classifier_version:
                            crate::session_maintenance::classifier::CLASSIFIER_VERSION,
                        score: 100,
                        reason_codes: vec![
                            crate::session_maintenance::classifier::ReasonCode::ExplicitTestMarker,
                        ],
                        hidden_since: Some(chrono::Utc::now() - chrono::Duration::days(8)),
                        recycled_at: None,
                        purged_at: None,
                        keep: false,
                        explicit_test: true,
                    },
                );
                Ok(())
            })
            .unwrap();

        let observed = scan_all_session_summaries_with_roots_mode(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
            MaintenanceScanMode::ObserveOnly,
        )
        .unwrap();
        assert_eq!(observed.summaries.len(), initial.summaries.len());
        assert!(summary.file_path.exists());

        scan_all_session_summaries_with_roots_mode(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
            MaintenanceScanMode::ApplyFileActions,
        )
        .unwrap();
        assert!(!summary.file_path.exists());
    }

    #[test]
    #[serial]
    fn legacy_project_scans_treat_regular_file_root_as_empty() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(home.join(".claude/projects"), b"not a directory").unwrap();
        struct EnvGuard {
            home: Option<std::ffi::OsString>,
            userprofile: Option<std::ffi::OsString>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.home.take() {
                    Some(value) => std::env::set_var("HOME", value),
                    None => std::env::remove_var("HOME"),
                }
                match self.userprofile.take() {
                    Some(value) => std::env::set_var("USERPROFILE", value),
                    None => std::env::remove_var("USERPROFILE"),
                }
            }
        }
        let _guard = EnvGuard {
            home: std::env::var_os("HOME"),
            userprofile: std::env::var_os("USERPROFILE"),
        };
        std::env::set_var("HOME", &home);
        std::env::set_var("USERPROFILE", &home);

        let projects = scan_all_projects().unwrap();

        assert!(projects.is_empty());
        assert!(find_project_by_dir_name(&projects, Path::new("/Users/mini/home")).is_none());
    }

    #[test]
    fn regular_file_roots_are_unavailable_for_all_sources() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::write(&root, "not a directory").unwrap();

        for source in ["claude", "codex", "omp"] {
            let mut diagnostics = ScanDiagnostics::with_id(format!("I-ROOT-{source}"));
            assert!(!root_is_available(&root, source, &mut diagnostics));
            assert_eq!(diagnostics.io_errors, 1);
            assert_eq!(diagnostics.warnings.len(), 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn all_source_scanners_reject_file_symlinks() {
        use std::os::unix::fs::symlink;

        let (temp, roots, config) = make_scan_fixture();
        let external = temp.path().join("external.jsonl");
        fs::write(
            &external,
            r#"{"type":"user","sessionId":"external","cwd":"/tmp/external","timestamp":"2026-08-02T00:00:00Z","message":{"role":"user","content":"external"}}"#,
        )
        .unwrap();
        symlink(
            &external,
            roots.claude_projects.join("project-valid/alias.jsonl"),
        )
        .unwrap();
        symlink(&external, roots.codex_sessions.join("2026/alias.jsonl")).unwrap();
        symlink(&external, roots.omp_sessions.join("alias.jsonl")).unwrap();

        let report =
            scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
                .unwrap();
        assert_eq!(report.summaries.len(), 3);
        let cache = SessionIndexCache::load(&config);
        assert!(!cache.entries.keys().any(|key| key.contains("alias.jsonl")));
    }

    #[test]
    fn scan_codex_regular_file_root_preserves_other_sources() {
        let (_temp, roots, config) = make_scan_fixture();
        fs::remove_dir_all(&roots.codex_sessions).unwrap();
        fs::write(&roots.codex_sessions, "not a directory").unwrap();

        let report =
            scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
                .unwrap();

        assert_eq!(report.summaries.len(), 2);
        assert_eq!(report.diagnostics.io_errors, 1);
        assert_eq!(report.diagnostics.warnings.len(), 3);
        assert!(report
            .diagnostics
            .warnings
            .iter()
            .any(|warning| warning.source.as_deref() == Some("codex")));
    }

    #[test]
    fn scan_omp_regular_file_root_preserves_other_sources() {
        let (_temp, roots, config) = make_scan_fixture();
        fs::remove_dir_all(&roots.omp_sessions).unwrap();
        fs::write(&roots.omp_sessions, "not a directory").unwrap();

        let report =
            scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
                .unwrap();

        assert_eq!(report.summaries.len(), 2);
        assert_eq!(report.diagnostics.io_errors, 1);
        assert_eq!(report.diagnostics.warnings.len(), 3);
        assert!(report
            .diagnostics
            .warnings
            .iter()
            .any(|warning| warning.source.as_deref() == Some("omp")));
    }

    #[test]
    fn walk_entry_helper_records_error_and_accepts_valid_entry() {
        let missing = tempfile::tempdir().unwrap().path().join("missing");
        let error = walkdir::WalkDir::new(&missing).into_iter().next().unwrap();
        let mut diagnostics = ScanDiagnostics::with_id("I-WALK0001");
        assert!(handle_walk_entry(error, "claude", &mut diagnostics).is_none());
        assert_eq!(diagnostics.io_errors, 1);
        assert_eq!(diagnostics.warnings.len(), 1);
        assert!(diagnostics.warnings[0].path_hash.is_some());

        let valid = tempfile::tempdir().unwrap();
        let entry = walkdir::WalkDir::new(valid.path())
            .into_iter()
            .next()
            .unwrap();
        assert!(handle_walk_entry(entry, "claude", &mut diagnostics).is_some());
    }

    #[test]
    fn candidate_metadata_error_marks_source_incomplete() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing.jsonl");
        let mut tracker = SourceScanTracker::default();
        tracker.begin("claude");
        let mut diagnostics = ScanDiagnostics::with_id("I-CANDIDATE-META");

        assert!(inspect_candidate_file(
            temp.path(),
            &missing,
            &FilterConfig::no_size_limit(),
            "claude",
            &SessionIndexCache::empty(),
            &FingerprintPrefetch::default(),
            &mut tracker,
            &mut diagnostics,
        )
        .is_none());
        assert!(!tracker.retention().completed_sources.contains("claude"));
        assert_eq!(diagnostics.io_errors, 1);
    }

    #[test]
    fn candidate_fingerprint_io_error_preserves_error_kind() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("fingerprint.jsonl");
        fs::write(&path, b"regular file").unwrap();
        let mut tracker = SourceScanTracker::default();
        tracker.begin("claude");
        let mut diagnostics = ScanDiagnostics::with_id("I-CANDIDATE-FP-IO");

        crate::session_cache::set_test_fingerprint_error_path(Some(path.clone()));
        let result = inspect_candidate_file(
            temp.path(),
            &path,
            &FilterConfig::no_size_limit(),
            "claude",
            &SessionIndexCache::empty(),
            &FingerprintPrefetch::default(),
            &mut tracker,
            &mut diagnostics,
        );
        crate::session_cache::set_test_fingerprint_error_path(None);

        assert!(result.is_none());
        assert_eq!(diagnostics.warnings.len(), 1);
        assert_eq!(diagnostics.warnings[0].operation, "fingerprint");
        assert_eq!(
            diagnostics.warnings[0].error_kind,
            ScanWarningErrorKind::PermissionDenied
        );
    }

    #[test]
    fn prefetched_fingerprint_is_ignored_once_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        fs::write(&path, "{}\n").unwrap();
        let prefetched = FingerprintPrefetch {
            fingerprints: prefetch_recent_fingerprints("claude", [path.as_path()].into_iter()),
            ..Default::default()
        };
        assert_eq!(prefetched.fingerprints.len(), 1);
        let inspect = |prefetched: &FingerprintPrefetch| {
            inspect_candidate_file(
                dir.path(),
                &path,
                &FilterConfig::no_size_limit(),
                "claude",
                &SessionIndexCache::empty(),
                prefetched,
                &mut SourceScanTracker::default(),
                &mut ScanDiagnostics::new(),
            )
            .unwrap()
            .content_fingerprint
        };
        assert_eq!(inspect(&prefetched), fingerprint_file(&path).unwrap().digest);

        fs::write(&path, "{\"type\":\"user\"}\n").unwrap();
        assert_eq!(inspect(&prefetched), fingerprint_file(&path).unwrap().digest);
    }

    #[test]
    fn candidate_fingerprint_error_marks_source_incomplete() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("fingerprint.jsonl");
        fs::create_dir(&directory).unwrap();
        let mut tracker = SourceScanTracker::default();
        tracker.begin("claude");
        let mut diagnostics = ScanDiagnostics::with_id("I-CANDIDATE-FP");

        assert!(inspect_candidate_file(
            temp.path(),
            &directory,
            &FilterConfig::no_size_limit(),
            "claude",
            &SessionIndexCache::empty(),
            &FingerprintPrefetch::default(),
            &mut tracker,
            &mut diagnostics,
        )
        .is_none());
        assert!(!tracker.retention().completed_sources.contains("claude"));
        assert_eq!(diagnostics.io_errors, 1);
        assert_eq!(diagnostics.warnings[0].operation, "metadata");
    }

    #[test]
    fn session_roots_can_be_injected() {
        let temp = tempfile::tempdir().unwrap();
        let roots = SessionRoots {
            claude_projects: temp.path().join("claude"),
            codex_sessions: temp.path().join("codex/sessions"),
            codex_history: temp.path().join("codex/history.jsonl"),
            omp_sessions: temp.path().join("omp/sessions"),
            agy_root: temp.path().join("agy"),
        };
        assert!(roots.claude_projects.ends_with("claude"));
    }

    #[test]
    fn test_resolve_session_by_id_returns_unique_candidate() {
        let sessions = vec![make_test_summary("id", "project", SessionSource::Claude)];
        let found = resolve_session_by_id(&sessions, "id", SessionSourceFilter::All).unwrap();
        assert_eq!(found.source, "claude");
    }

    #[test]
    fn test_resolve_session_by_id_honors_source_filter() {
        let sessions = vec![
            make_test_summary("id", "claude-project", SessionSource::Claude),
            make_test_summary("id", "codex-project", SessionSource::Codex),
        ];
        let found = resolve_session_by_id(&sessions, "id", SessionSourceFilter::Codex).unwrap();
        assert_eq!(found.source, "codex");
    }

    #[test]
    fn test_resolve_session_by_id_rejects_ambiguous_all_source() {
        let sessions = vec![
            make_test_summary("id", "claude-project", SessionSource::Claude),
            make_test_summary("id", "codex-project", SessionSource::Codex),
        ];
        let error = resolve_session_by_id(&sessions, "id", SessionSourceFilter::All)
            .unwrap_err()
            .to_string();
        assert!(error.contains("对应多个会话"));
        assert!(error.contains("claude"));
        assert!(error.contains("codex"));
        assert!(error.contains("--source"));
    }

    #[test]
    fn test_resolve_session_by_id_reports_not_found() {
        let sessions = vec![make_test_summary("other", "project", SessionSource::Claude)];
        let error = resolve_session_by_id(&sessions, "missing", SessionSourceFilter::All)
            .unwrap_err()
            .to_string();
        assert_eq!(error, "找不到会话：missing");
    }

    #[test]
    fn test_resolve_session_by_id_accepts_unique_prefix() {
        let sessions = vec![make_test_summary(
            "ec41747d-3c10-4a08-add1-1d0de2dea442",
            "ux-workspace",
            SessionSource::Claude,
        )];
        let found = resolve_session_by_id(&sessions, "ec41747d", SessionSourceFilter::All).unwrap();
        assert_eq!(found.project_name, "ux-workspace");
    }

    #[test]
    fn test_resolve_session_by_id_prefers_exact_over_prefix() {
        // "abcd" is both a complete ID and a prefix of the other one.
        let sessions = vec![
            make_test_summary("abcd", "exact-project", SessionSource::Claude),
            make_test_summary("abcdef01", "prefix-project", SessionSource::Claude),
        ];
        let found = resolve_session_by_id(&sessions, "abcd", SessionSourceFilter::All).unwrap();
        assert_eq!(found.project_name, "exact-project");
    }

    #[test]
    fn test_resolve_session_by_id_rejects_ambiguous_prefix() {
        let sessions = vec![
            make_test_summary("abcd1111", "first", SessionSource::Claude),
            make_test_summary("abcd2222", "second", SessionSource::Claude),
        ];
        let error = resolve_session_by_id(&sessions, "abcd", SessionSourceFilter::All)
            .unwrap_err()
            .to_string();
        assert!(error.contains("对应多个会话"), "got: {error}");
    }

    #[test]
    fn test_resolve_session_by_id_rejects_too_short_prefix() {
        let sessions = vec![make_test_summary(
            "abcd1111",
            "project",
            SessionSource::Claude,
        )];
        let error = resolve_session_by_id(&sessions, "abc", SessionSourceFilter::All)
            .unwrap_err()
            .to_string();
        assert!(error.contains("至少要 4 个字符"), "got: {error}");
    }

    #[test]
    fn test_resolve_session_by_id_prefix_honors_source_filter() {
        let sessions = vec![
            make_test_summary("abcd1111", "claude-project", SessionSource::Claude),
            make_test_summary("abcd1111", "codex-project", SessionSource::Codex),
        ];
        let found = resolve_session_by_id(&sessions, "abcd11", SessionSourceFilter::Codex).unwrap();
        assert_eq!(found.source, "codex");
    }

    fn chars_of(text: &str) -> Vec<char> {
        text.chars().collect()
    }

    #[test]
    fn test_normalize_keywords_splits_quoted_query() {
        let normalized = normalize_keywords(&["验证脚本 打包脚本"], false);
        assert_eq!(normalized, vec!["验证脚本", "打包脚本"]);
    }

    #[test]
    fn test_normalize_keywords_collapses_extra_whitespace() {
        let normalized = normalize_keywords(&["  a \t b ", "", " c"], false);
        assert_eq!(normalized, vec!["a", "b", "c"]);
    }

    #[test]
    fn test_normalize_keywords_phrase_keeps_whole_query() {
        assert_eq!(
            normalize_keywords(&["验证脚本 打包脚本"], true),
            vec!["验证脚本 打包脚本"]
        );
        assert_eq!(normalize_keywords(&["a", "b"], true), vec!["a b"]);
        assert!(normalize_keywords(&["   "], true).is_empty());
        assert!(normalize_keywords(&[], false).is_empty());
    }

    #[test]
    fn test_min_cover_gap_detects_adjacent_keywords() {
        let haystack = chars_of("验证脚本打包脚本");
        let keywords = vec![chars_of("验证脚本"), chars_of("打包脚本")];
        assert_eq!(min_cover_gap(&haystack, &keywords), Some((0, 0)));
    }

    #[test]
    fn test_min_cover_gap_counts_connector_chars() {
        let haystack = chars_of("验证脚本和打包脚本");
        let keywords = vec![chars_of("验证脚本"), chars_of("打包脚本")];
        assert_eq!(min_cover_gap(&haystack, &keywords), Some((1, 0)));
    }

    #[test]
    fn test_min_cover_gap_ignores_keyword_order() {
        let haystack = chars_of("打包脚本和验证脚本");
        let keywords = vec![chars_of("验证脚本"), chars_of("打包脚本")];
        assert_eq!(min_cover_gap(&haystack, &keywords), Some((1, 0)));
    }

    #[test]
    fn test_min_cover_gap_picks_tightest_occurrence() {
        // Far-apart pair first (gap 10), adjacent pairs later — the tighter window
        // wins, and ties keep the earliest one (char 14, "打包脚本验证脚本").
        let haystack = chars_of("验证脚本XXXXXXXXXX打包脚本验证脚本打包脚本");
        let keywords = vec![chars_of("验证脚本"), chars_of("打包脚本")];
        assert_eq!(min_cover_gap(&haystack, &keywords), Some((0, 14)));
    }

    #[test]
    fn test_min_cover_gap_requires_every_keyword() {
        let haystack = chars_of("只提到了验证脚本");
        let keywords = vec![chars_of("验证脚本"), chars_of("打包脚本")];
        assert_eq!(min_cover_gap(&haystack, &keywords), None);
    }

    #[test]
    fn test_min_cover_gap_single_keyword_is_adjacent_by_definition() {
        let haystack = chars_of("abcdef");
        let keywords = vec![chars_of("cd")];
        assert_eq!(min_cover_gap(&haystack, &keywords), Some((0, 2)));
        assert!(min_cover_gap(&haystack, &[]).is_none());
    }

    #[test]
    fn test_find_char_pos_tolerates_degenerate_needles() {
        let haystack = chars_of("abc");
        assert_eq!(find_char_pos(&haystack, &[]), None);
        assert_eq!(find_char_pos(&haystack, &chars_of("abcd")), None);
        assert_eq!(find_char_pos(&haystack, &chars_of("bc")), Some(1));
    }

    #[test]
    fn test_proximity_score_decays_with_distance() {
        assert_eq!(proximity_score(Some(0)), 1.0);
        assert_eq!(proximity_score(Some(1)), 0.5);
        assert_eq!(proximity_score(None), 0.0);
        assert!(proximity_score(Some(50)) < proximity_score(Some(8)));
    }

    #[test]
    fn test_relevance_score_prefers_adjacency_at_equal_recency() {
        let adjacent = relevance_score(0.5, 2, Some(0));
        let scattered = relevance_score(0.5, 2, Some(50));
        assert!(
            adjacent > scattered,
            "adjacent {adjacent} should beat scattered {scattered}"
        );
    }

    #[test]
    fn test_relevance_score_keeps_recency_competitive() {
        // Weighted, not a hard override: a fresh scattered hit still outranks a
        // stale adjacent one.
        let stale_adjacent = relevance_score(0.05, 2, Some(0));
        let fresh_scattered = relevance_score(1.0, 2, Some(40));
        assert!(
            fresh_scattered > stale_adjacent,
            "fresh {fresh_scattered} should beat stale {stale_adjacent}"
        );
    }

    fn write_claude_session(dir: &Path, session_id: &str, lines: &[&str]) -> SessionSummary {
        let path = dir.join(format!("{session_id}.jsonl"));
        fs::write(&path, lines.join("\n") + "\n").unwrap();
        let mut summary = make_test_summary(session_id, "proj", SessionSource::Claude);
        summary.file_path = path;
        summary
    }

    const BASH_TURN: [&str; 3] = [
        r#"{"type":"user","timestamp":"2026-08-02T00:00:00Z","message":{"role":"user","content":"deploy it to production"}}"#,
        r#"{"type":"assistant","timestamp":"2026-08-02T00:00:01Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"python3 release.py push --all"}}]}}"#,
        r#"{"type":"user","timestamp":"2026-08-02T00:00:02Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"fatal: bak-855 checksum mismatch"}]}}"#,
    ];

    #[test]
    fn search_mode_keeps_tool_inputs_visible_and_outputs_hidden() {
        let temp = tempfile::tempdir().unwrap();
        let summary = write_claude_session(temp.path(), "s1", &BASH_TURN);

        let full = collect_display_messages_for_summary_mode(&summary, ContentMode::Full);
        assert_eq!(full.len(), 2);
        assert!(full[1]
            .content
            .contains("[Bash] python3 release.py push --all"));
        assert!(full[1].tool_output.is_none());

        let search = collect_display_messages_for_summary_mode(&summary, ContentMode::Search);
        assert_eq!(search[1].content, full[1].content);
        assert!(search[1]
            .tool_output
            .as_deref()
            .is_some_and(|o| o.contains("bak-855")));

        // Compact (terminal) view still folds tools into one summary line.
        let compact = collect_display_messages_for_summary_mode(&summary, ContentMode::Compact);
        assert_eq!(compact[1].content, "[Tools: Bash]");
    }

    #[test]
    fn message_search_matches_commands_and_tool_output_pass_matches_outputs() {
        let temp = tempfile::tempdir().unwrap();
        let summary = write_claude_session(temp.path(), "s1", &BASH_TURN);
        let index_root = tempfile::tempdir().unwrap();
        let index = crate::session_search::SearchTextIndex::open(index_root.path()).unwrap();

        let query = SearchQuery::new(&["release.py", "push"], 100, false);
        let hits = search_session_messages(&summary, &query, Some(&index));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].match_mode, MatchMode::And);
        assert_eq!(hits[0].match_source, MatchSource::Content);
        assert!(hits[0].matches[0].snippet.contains("release.py push"));

        // Error lines of tool output are indexed, ranked as tool-output evidence...
        let query = SearchQuery::new(&["bak-855"], 100, false);
        let indexed = search_session_messages(&summary, &query, Some(&index));
        assert_eq!(indexed.len(), 1);
        assert_eq!(indexed[0].match_source, MatchSource::ToolOutput);
        // ...and the deep pass finds the same output from the raw file.
        let deep = search_session_tool_output(&summary, &query);
        assert_eq!(deep.len(), 1);
        assert_eq!(deep[0].match_source, MatchSource::ToolOutput);
        assert_eq!(deep[0].matches[0].role, "tool");
    }

    #[test]
    fn partial_matches_of_common_words_do_not_hide_a_later_full_match() {
        let temp = tempfile::tempdir().unwrap();
        let mut lines: Vec<String> = (0..25)
            .map(|i| {
                format!(
                    r#"{{"type":"user","timestamp":"2026-08-02T00:00:{i:02}Z","message":{{"role":"user","content":"note {i}: remember to check"}}}}"#
                )
            })
            .collect();
        lines.push(
            r#"{"type":"user","timestamp":"2026-08-02T00:01:00Z","message":{"role":"user","content":"expected null to be truthy"}}"#
                .to_string(),
        );
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let summary = write_claude_session(temp.path(), "s1", &refs);
        let index_root = tempfile::tempdir().unwrap();
        let index = crate::session_search::SearchTextIndex::open(index_root.path()).unwrap();

        let query = SearchQuery::new(&["to", "truthy"], 100, false);
        let results = search_session_messages(&summary, &query, Some(&index));
        let and = results
            .iter()
            .find(|r| r.match_mode == MatchMode::And)
            .expect("full match after 25 partial matches");
        assert!(and.matches[0].snippet.contains("truthy"));
        let or = results
            .iter()
            .find(|r| r.match_mode == MatchMode::Or)
            .unwrap();
        assert_eq!(or.matches.len(), MAX_MATCHES_PER_SESSION);
    }

    #[test]
    fn keywords_split_where_cjk_meets_latin_but_never_into_single_characters() {
        let split = |raw: &str| normalize_keywords(&[raw], false);
        assert_eq!(split("Figma导出"), vec!["Figma", "导出"]);
        assert_eq!(split("ovis搜索v2功能"), vec!["ovis", "搜索", "v2", "功能"]);
        assert_eq!(
            split("gpt-5版本"),
            vec!["gpt-5版本".replace("版本", ""), "版本".into()]
        );
        assert_eq!(split("第3章"), vec!["第3章"]);
        assert_eq!(normalize_keywords(&["Figma导出"], true), vec!["Figma导出"]);
    }

    #[test]
    fn a_title_with_every_keyword_is_a_full_match_and_ranks_first() {
        let temp = tempfile::tempdir().unwrap();
        let line = |text: &str| {
            format!(
                r#"{{"type":"user","timestamp":"2026-08-02T00:00:00Z","message":{{"role":"user","content":"{text}"}}}}"#
            )
        };
        let mut named = write_claude_session(temp.path(), "named", &[&line("看看这个")]);
        named.title = "ph-cli 集成 Figma 导出功能".to_string();
        let told = write_claude_session(temp.path(), "told", &[&line("Figma 导出")]);
        let spread =
            write_claude_session(temp.path(), "spread", &[&line("Figma 稿"), &line("导出")]);
        let partial = write_claude_session(temp.path(), "partial", &[&line("Figma 稿")]);

        let results = search_sessions_full(
            &[partial, spread, told, named],
            &["figma", "导出"],
            50,
            false,
        );
        let order: Vec<(&str, usize)> = results
            .iter()
            .map(|r| (r.summary.session_id.as_str(), r.keywords_matched))
            .collect();
        // A session holding both words apart comes before one holding a single word.
        assert_eq!(
            order,
            vec![("named", 2), ("told", 2), ("spread", 2), ("partial", 1)]
        );
        assert_eq!(results[0].matches[0].role, "title");
    }

    #[test]
    fn around_anchor_falls_back_to_tool_output_and_annotates_it() {
        let temp = tempfile::tempdir().unwrap();
        let summary = write_claude_session(temp.path(), "s1", &BASH_TURN);
        let mut messages = collect_display_messages_for_summary_mode(&summary, ContentMode::Search);

        assert_eq!(
            locate_around_anchor(&messages, "release.py"),
            Some((1, false))
        );
        assert_eq!(locate_around_anchor(&messages, "BAK-855"), Some((1, true)));
        assert_eq!(locate_around_anchor(&messages, "absent"), None);
        assert_eq!(find_around_range(&messages, "bak-855", 0), Some((1, 2)));

        annotate_tool_output_anchor(&mut messages[1], "bak-855");
        assert!(messages[1]
            .content
            .contains("[Tool output] fatal: bak-855 checksum mismatch"));
    }

    #[test]
    fn search_context_demotes_current_session_and_boosts_current_project() {
        let result = |id: &str, project: &str, score: f64| SessionSearchResult {
            summary: make_test_summary(id, project, SessionSource::Claude),
            matches: vec![],
            score,
            match_mode: MatchMode::And,
            match_source: MatchSource::Content,
            current: false,
            best_gap: None,
            keywords_matched: 1,
        };
        let mut results = vec![
            result("me", "here", 0.9),
            result("other-project", "elsewhere", 0.5),
            result("same-project", "here", 0.4),
        ];
        apply_search_context(&mut results, Some("me"), Some("here"));
        let order: Vec<&str> = results
            .iter()
            .map(|r| r.summary.session_id.as_str())
            .collect();
        // 0.4 + bonus beats 0.5; the running session goes last despite its top score.
        assert_eq!(order, vec!["same-project", "other-project", "me"]);
        assert!(results[2].current);

        // Tool-output-only evidence ranks below message evidence regardless of score.
        let mut mixed = vec![result("a", "x", 0.1), result("b", "x", 0.9)];
        mixed[1].match_source = MatchSource::ToolOutput;
        sort_search_results(&mut mixed);
        assert_eq!(mixed[0].summary.session_id, "a");
    }

    #[test]
    fn search_fallback_lists_recent_project_sessions_without_current() {
        let temp = tempfile::tempdir().unwrap();
        let mut old = write_claude_session(temp.path(), "old", &BASH_TURN);
        old.last_activity = Some("2026-08-01T00:00:00Z".to_string());
        let mut new = write_claude_session(temp.path(), "new", &BASH_TURN);
        new.last_activity = Some("2026-08-03T00:00:00Z".to_string());
        let mut me = write_claude_session(temp.path(), "me", &BASH_TURN);
        me.last_activity = Some("2026-08-04T00:00:00Z".to_string());
        let mut other = make_test_summary("other", "elsewhere", SessionSource::Claude);
        other.last_activity = Some("2026-08-05T00:00:00Z".to_string());
        let sessions = vec![old, new, me, other];

        let fallback = build_search_fallback(&sessions, Some("proj"), Some("me"));
        let ids: Vec<&str> = fallback.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(ids, vec!["new", "old"]);
        assert_eq!(
            fallback[0].recent_messages,
            vec!["deploy it to production".to_string()]
        );

        // Unknown project: newest sessions of any project.
        let any = build_search_fallback(&sessions, None, None);
        assert_eq!(any[0].session_id, "other");
    }

    #[test]
    fn compaction_recap_is_detected() {
        assert!(is_compaction_recap(
            "This session is being continued from a previous conversation that ran out of context."
        ));
        assert!(!is_compaction_recap("继续上次的会话"));
    }

    #[test]
    fn search_zero_hint_suggests_splitting_long_chinese_terms() {
        assert!(search_zero_hint(&["检索准确率"], false, false)
            .unwrap()
            .contains("拆成"));
        assert!(search_zero_hint(&["foo", "bar"], false, false).is_some());
        assert!(search_zero_hint(&["foo"], false, false).is_none());
    }

    #[test]
    fn project_filter_matches_case_insensitively() {
        assert!(project_name_matches("CLIProxyAPI", "cliproxyapi"));
        assert!(project_name_matches("demo", " demo "));
        assert!(!project_name_matches("demo", "demo2"));
    }

    #[test]
    fn test_relevance_score_normalizes_match_volume() {
        // Every term stays within [0,1], so the weights keep their meaning.
        let saturated = relevance_score(0.0, MAX_MATCHES_PER_SESSION, None);
        assert!(
            (saturated - 0.25).abs() < 1e-9,
            "match term should saturate at its 0.25 weight, got {saturated}"
        );
        assert!(relevance_score(1.0, MAX_MATCHES_PER_SESSION, Some(0)) <= 1.0);
    }

    #[test]
    fn maintenance_resolution_returns_none_for_not_found() {
        let state = crate::session_maintenance::state::MaintenanceState::default();
        let resolved =
            resolve_maintenance_session(&[], &state, "missing-id", SessionSourceFilter::All);
        assert!(
            resolved.is_ok(),
            "not found should not be an error: {resolved:?}"
        );
        assert!(resolved.unwrap().is_none());
    }

    #[test]
    fn maintenance_resolution_includes_recycled_registry_entries() {
        let identity = crate::session_model::SessionIdentity {
            source: SessionSource::Codex,
            session_id: "recycled-id".to_string(),
        };
        let entry = MaintenanceEntry {
            identity: identity.clone(),
            original_relative_path: PathBuf::from("2026/recycled.jsonl"),
            project_name: "demo".to_string(),
            fingerprint: "fp".to_string(),
            lifecycle: LifecycleState::Recycled,
            classifier_version: CLASSIFIER_VERSION,
            score: 88,
            reason_codes: Vec::new(),
            hidden_since: None,
            recycled_at: Some(chrono::Utc::now()),
            purged_at: None,
            keep: false,
            explicit_test: true,
        };
        let mut state = crate::session_maintenance::state::MaintenanceState::default();
        state.entries.insert(identity_key(&identity), entry);

        let resolved =
            resolve_maintenance_session(&[], &state, "recycled-id", SessionSourceFilter::Codex)
                .expect("registry entry should resolve without an active summary")
                .expect("registry entry should be present");
        assert!(resolved.summary.is_none());
        assert_eq!(
            resolved.entry.as_ref().map(|entry| entry.lifecycle),
            Some(LifecycleState::Recycled)
        );
    }

    #[test]
    fn maintenance_resolution_requires_source_for_registry_ambiguity() {
        let mut state = crate::session_maintenance::state::MaintenanceState::default();
        for source in [SessionSource::Claude, SessionSource::Omp] {
            let identity = crate::session_model::SessionIdentity {
                source,
                session_id: "same-id".to_string(),
            };
            state.entries.insert(
                identity_key(&identity),
                MaintenanceEntry {
                    identity,
                    original_relative_path: PathBuf::from("session.jsonl"),
                    project_name: "demo".to_string(),
                    fingerprint: "fp".to_string(),
                    lifecycle: LifecycleState::PurgedLocal,
                    classifier_version: 0,
                    score: 0,
                    reason_codes: Vec::new(),
                    hidden_since: None,
                    recycled_at: None,
                    purged_at: Some(chrono::Utc::now()),
                    keep: false,
                    explicit_test: false,
                },
            );
        }
        let error = resolve_maintenance_session(&[], &state, "same-id", SessionSourceFilter::All)
            .unwrap_err()
            .to_string();
        assert!(error.contains("请用 --source 指定来源"));
    }

    #[test]
    fn maintenance_lifecycle_text_uses_stable_snake_case() {
        assert_eq!(
            maintenance_lifecycle_label(LifecycleState::Visible),
            "visible"
        );
        assert_eq!(
            maintenance_lifecycle_label(LifecycleState::Hidden),
            "hidden"
        );
        assert_eq!(
            maintenance_lifecycle_label(LifecycleState::Recycled),
            "recycled"
        );
        assert_eq!(
            maintenance_lifecycle_label(LifecycleState::PurgedLocal),
            "purged_local"
        );
    }

    #[test]
    fn maintenance_run_warning_returns_fail_safe_error_after_counts() {
        let report = crate::session_maintenance::MaintenanceReport {
            candidates: 3,
            file_actions: 2,
            remaining_actions: 1,
            warnings: 2,
            ..Default::default()
        };

        let output = render_maintenance_report(true, &report);
        assert!(output.contains("候选 3"));
        assert!(output.contains("文件操作 2"));
        assert!(output.contains("待处理 1"));
        assert!(output.contains("警告 2"));
        let error = ensure_maintenance_report_is_safe(&report)
            .expect_err("warnings must make an explicit run fail");
        assert!(error.to_string().contains("维护过程中有 2 条警告"));
        assert!(error.to_string().contains("保护模式"));
        assert!(error.to_string().contains("ccs 日志"));
    }

    #[test]
    fn maintenance_dry_run_warning_returns_fail_safe_error_after_counts() {
        let report = crate::session_maintenance::MaintenanceReport {
            candidates: 4,
            remaining_actions: 2,
            warnings: 1,
            ..Default::default()
        };

        let output = render_maintenance_report(false, &report);
        assert!(output.contains("维护预览"));
        assert!(output.contains("候选 4"));
        assert!(output.contains("待处理 2"));
        assert!(output.contains("警告 1"));
        let error = ensure_maintenance_report_is_safe(&report)
            .expect_err("warnings must make an explicit dry-run fail");
        assert!(error.to_string().contains("维护过程中有 1 条警告"));
    }

    #[test]
    fn maintenance_clean_report_is_ok_and_remaining_actions_are_not_errors() {
        let report = crate::session_maintenance::MaintenanceReport {
            remaining_actions: 5,
            ..Default::default()
        };

        let output = render_maintenance_report(true, &report);
        assert!(output.contains("待处理 5"));
        ensure_maintenance_report_is_safe(&report).expect("clean report should be successful");
    }

    #[test]
    fn test_session_source_capabilities() {
        assert_eq!(
            SessionSource::Claude.capabilities(),
            SourceCapabilities {
                can_open: true,
                can_rename: true,
                can_delete: true,
                participates_in_sync: true,
            }
        );
        assert_eq!(
            SessionSource::Codex.capabilities(),
            SourceCapabilities {
                can_open: false,
                can_rename: false,
                can_delete: false,
                participates_in_sync: false,
            }
        );
        assert_eq!(
            SessionSource::Omp.capabilities(),
            SourceCapabilities {
                can_open: true,
                can_rename: false,
                can_delete: false,
                participates_in_sync: false,
            }
        );
    }

    #[test]
    fn test_action_choices_follow_source_capabilities() {
        assert_eq!(
            action_choices_for_source(SessionSource::Claude),
            vec![
                ActionChoice::OpenInEditor,
                ActionChoice::ViewDetails,
                ActionChoice::Rename,
                ActionChoice::Delete,
                ActionChoice::Back,
            ]
        );
        assert_eq!(
            action_choices_for_source(SessionSource::Codex),
            vec![ActionChoice::ViewDetails, ActionChoice::Back]
        );
        assert_eq!(
            action_choices_for_source(SessionSource::Omp),
            vec![
                ActionChoice::OpenInEditor,
                ActionChoice::ViewDetails,
                ActionChoice::Back,
            ]
        );
    }

    #[test]
    fn test_non_claude_sources_are_read_only_for_mutations() {
        let claude = make_test_summary("id", "project", SessionSource::Claude);
        let codex = make_test_summary("id", "project", SessionSource::Codex);
        let omp = make_test_summary("id", "project", SessionSource::Omp);

        assert!(ensure_can_rename(&claude).is_ok());
        assert!(ensure_can_delete(&claude).is_ok());
        assert!(ensure_can_rename(&codex)
            .unwrap_err()
            .to_string()
            .contains("只读"));
        assert!(ensure_can_delete(&codex)
            .unwrap_err()
            .to_string()
            .contains("只读"));
        assert!(ensure_can_rename(&omp)
            .unwrap_err()
            .to_string()
            .contains("只读"));
        assert!(ensure_can_delete(&omp)
            .unwrap_err()
            .to_string()
            .contains("只读"));
    }

    #[test]
    fn test_guarded_rename_does_not_append_for_read_only_sources() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("session.jsonl");
        fs::write(&file_path, "original\n").unwrap();

        for source in [SessionSource::Codex, SessionSource::Omp] {
            let mut session = make_test_summary("id", "project", source);
            session.file_path = file_path.clone();

            let error = rename_session_with_guard(&session, "new title").unwrap_err();
            assert!(error.to_string().contains("只读"));
            assert_eq!(fs::read_to_string(&file_path).unwrap(), "original\n");
        }
    }

    #[test]
    fn test_guarded_local_delete_preserves_read_only_session_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("session.jsonl");
        fs::write(&file_path, "original\n").unwrap();

        for source in [SessionSource::Codex, SessionSource::Omp] {
            let mut session = make_test_summary("id", "project", source);
            session.file_path = file_path.clone();

            let error = delete_local_session(&session).unwrap_err();
            assert!(error.to_string().contains("只读"));
            assert!(file_path.exists());
        }
    }

    #[test]
    fn test_claude_low_level_file_operations_succeed() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("session.jsonl");
        fs::write(&file_path, "original\n").unwrap();
        let mut session = make_test_summary("id", "project", SessionSource::Claude);
        session.file_path = file_path.clone();

        append_custom_title_entry(&session.file_path, &session.session_id, "new title").unwrap();
        assert!(fs::read_to_string(&file_path)
            .unwrap()
            .contains("custom-title"));

        delete_session_file(&file_path).unwrap();
        assert!(!file_path.exists());
    }

    #[test]
    fn test_session_source_strings_and_labels() {
        assert_eq!(SessionSource::Claude.as_str(), "claude");
        assert_eq!(SessionSource::Codex.as_str(), "codex");
        assert_eq!(SessionSource::Omp.as_str(), "omp");
        assert_eq!(SessionSource::Claude.label(), "CC");
        assert_eq!(SessionSource::Codex.label(), "CX");
        assert_eq!(SessionSource::Omp.label(), "OM");
    }

    #[test]
    fn test_session_source_filter_includes_source() {
        assert!(SessionSourceFilter::All.includes(SessionSource::Claude));
        assert!(SessionSourceFilter::All.includes(SessionSource::Codex));
        assert!(SessionSourceFilter::All.includes(SessionSource::Omp));
        assert!(SessionSourceFilter::Claude.includes(SessionSource::Claude));
        assert!(!SessionSourceFilter::Claude.includes(SessionSource::Codex));
        assert!(SessionSourceFilter::Codex.includes(SessionSource::Codex));
        assert!(SessionSourceFilter::Omp.includes(SessionSource::Omp));
    }

    #[test]
    fn test_session_identity_includes_source() {
        let claude = SessionIdentity {
            source: SessionSource::Claude,
            session_id: "same-id".to_string(),
        };
        let codex = SessionIdentity {
            source: SessionSource::Codex,
            session_id: "same-id".to_string(),
        };
        assert_ne!(claude, codex);
    }

    #[test]
    fn test_summary_rejects_unknown_source() {
        let mut summary = make_test_summary("unknown-id", "project", SessionSource::Claude);
        summary.source = "future-source".to_string();
        let error = summary.source_kind().unwrap_err().to_string();
        assert!(error.contains("Unknown session source"));
    }

    #[test]
    fn test_summary_identity() {
        let summary = make_test_summary("codex-id", "project", SessionSource::Codex);
        let identity = summary.identity().unwrap();
        assert_eq!(identity.source, SessionSource::Codex);
        assert_eq!(identity.session_id, "codex-id");

        let mut unknown = make_test_summary("unknown-id", "project", SessionSource::Claude);
        unknown.source = "future-source".to_string();
        let error = unknown.identity().unwrap_err().to_string();
        assert!(error.contains("Unknown session source"));
    }

    #[test]
    fn test_find_around_range_middle_hit() {
        // 关键词命中中后段 -> 返回 pos 前后 num 条的区间
        let msgs = vec![
            make_msg(1, "开头"),
            make_msg(2, "无关"),
            make_msg(3, "这里有 NonFastForward 符号"),
            make_msg(4, "无关"),
            make_msg(5, "结尾"),
        ];
        // pos = 2 (0-based), num = 1 -> (1, 4)
        assert_eq!(find_around_range(&msgs, "NonFastForward", 1), Some((1, 4)));
    }

    #[test]
    fn test_find_around_range_case_insensitive() {
        let msgs = vec![make_msg(1, "包含 KEYWORD 大写")];
        assert_eq!(find_around_range(&msgs, "keyword", 3), Some((0, 1)));
    }

    #[test]
    fn test_find_around_range_not_found_returns_none() {
        // 关键失败：不再回退到 0，而是返回 None（由调用方提示"未找到"）
        let msgs = vec![make_msg(1, "a"), make_msg(2, "b")];
        assert_eq!(find_around_range(&msgs, "缺失的词", 5), None);
    }

    #[test]
    fn test_find_around_range_boundary_saturating() {
        let msgs = vec![
            make_msg(1, "hit-here"),
            make_msg(2, "x"),
            make_msg(3, "tail-hit"),
        ];
        // 首条命中：start 不下溢
        assert_eq!(find_around_range(&msgs, "hit-here", 2), Some((0, 3)));
        // 末条命中：end 不越界（min total）
        assert_eq!(find_around_range(&msgs, "tail-hit", 5), Some((0, 3)));
    }

    #[test]
    fn test_format_relative_time() {
        // Test with a known timestamp
        let now = chrono::Utc::now();
        let timestamp = now.to_rfc3339();
        let result = format_relative_time(&timestamp);
        assert!(result.contains("前") || result == "刚刚");
    }

    #[test]
    fn test_display_title_truncation() {
        let session = SessionSummary {
            source: "claude".to_string(),
            session_id: "test".to_string(),
            title: "This is a very long title that should be truncated".to_string(),
            project_name: "test".to_string(),
            project_dir: PathBuf::new(),
            cwd: None,
            file_path: PathBuf::new(),
            message_count: 0,
            user_message_count: 0,
            assistant_message_count: 0,
            first_timestamp: None,
            last_activity: None,
            file_size: 0,
            has_custom_title: false,
            first_prompt_title: None,
        };

        let short = session.display_title(20);
        assert!(short.chars().count() <= 20);
        assert!(short.ends_with("..."));
    }

    #[test]
    fn test_display_title_unicode() {
        let session = SessionSummary {
            source: "claude".to_string(),
            session_id: "test".to_string(),
            title: "这是一个很长的中文标题需要截断".to_string(),
            project_name: "test".to_string(),
            project_dir: PathBuf::new(),
            cwd: None,
            file_path: PathBuf::new(),
            message_count: 0,
            user_message_count: 0,
            assistant_message_count: 0,
            first_timestamp: None,
            last_activity: None,
            file_size: 0,
            has_custom_title: false,
            first_prompt_title: None,
        };

        let short = session.display_title(10);
        assert!(short.chars().count() <= 10);
        assert!(short.ends_with("..."));
    }

    #[test]
    fn test_codex_session_uses_cwd_as_project_dir() {
        let session = CodexSession {
            session_id: "test".to_string(),
            entries: Vec::new(),
            file_path: PathBuf::from("/tmp/codex/sessions/session.jsonl"),
            cwd: Some("/tmp/demo-project".to_string()),
        };

        let summary = SessionSummary::from_codex_session(&session, "demo-project", "Demo".into());
        assert_eq!(summary.project_dir, PathBuf::from("/tmp/demo-project"));
    }

    #[test]
    fn test_memory_dir_name_by_source() {
        assert_eq!(memory_dir_name_for_source("claude"), "memory");
        assert_eq!(memory_dir_name_for_source("codex"), ".memory");
    }

    #[test]
    fn test_parse_duration_filter_days() {
        let cutoff = parse_duration_filter("7d").unwrap();
        let expected = chrono::Utc::now() - chrono::Duration::days(7);
        assert!((cutoff - expected).num_seconds().abs() < 2);
    }

    #[test]
    fn test_parse_duration_filter_hours() {
        let cutoff = parse_duration_filter("3h").unwrap();
        let expected = chrono::Utc::now() - chrono::Duration::hours(3);
        assert!((cutoff - expected).num_seconds().abs() < 2);
    }

    #[test]
    fn test_parse_duration_filter_weeks() {
        let cutoff = parse_duration_filter("2w").unwrap();
        let expected = chrono::Utc::now() - chrono::Duration::weeks(2);
        assert!((cutoff - expected).num_seconds().abs() < 2);
    }

    #[test]
    fn test_parse_duration_filter_minutes() {
        let cutoff = parse_duration_filter("30m").unwrap();
        let expected = chrono::Utc::now() - chrono::Duration::minutes(30);
        assert!((cutoff - expected).num_seconds().abs() < 2);
    }

    #[test]
    fn test_parse_duration_filter_invalid() {
        assert!(parse_duration_filter("abc").is_err());
        assert!(parse_duration_filter("3x").is_err());
        assert!(parse_duration_filter("d").is_err());
    }

    #[test]
    fn test_calculate_recency_score_now() {
        let now = chrono::Utc::now().to_rfc3339();
        let score = calculate_recency_score(Some(&now));
        assert!(score > 0.95);
    }

    #[test]
    fn test_calculate_recency_score_week_ago() {
        let week_ago = (chrono::Utc::now() - chrono::Duration::days(7)).to_rfc3339();
        let score = calculate_recency_score(Some(&week_ago));
        assert!(score > 0.4 && score < 0.6, "score was {}", score);
    }

    #[test]
    fn test_calculate_recency_score_none() {
        assert_eq!(calculate_recency_score(None), 0.0);
    }

    #[test]
    fn test_format_compact_relative_time_now() {
        let now = chrono::Utc::now().to_rfc3339();
        assert_eq!(format_compact_relative_time(&now), "刚刚");
    }

    #[test]
    fn test_format_compact_relative_time_hours() {
        let ts = (chrono::Utc::now() - chrono::Duration::hours(3)).to_rfc3339();
        assert_eq!(format_compact_relative_time(&ts), "3 小时前");
    }

    #[test]
    fn test_format_compact_relative_time_days() {
        let ts = (chrono::Utc::now() - chrono::Duration::days(5)).to_rfc3339();
        assert_eq!(format_compact_relative_time(&ts), "5 天前");
    }

    #[test]
    fn test_cleanup_source_policy_and_menu_options() {
        assert!(cleanup_available(SessionSourceFilter::All));
        assert!(cleanup_available(SessionSourceFilter::Claude));
        assert!(!cleanup_available(SessionSourceFilter::Codex));
        assert!(!cleanup_available(SessionSourceFilter::Omp));

        let sessions = vec![make_test_summary("id", "project", SessionSource::Codex)];
        let options = build_session_menu_options(&sessions, 2, false);
        assert!(!options.iter().any(|option| option.starts_with("清理")));

        let options = build_session_menu_options(&sessions, 2, true);
        assert!(options.iter().any(|option| option.starts_with("清理")));
    }

    #[test]
    fn project_name_only_relative_path_rejects_dotdot_project_name() {
        let relative = crate::path_security::safe_project_relative_path(
            "..",
            std::ffi::OsStr::new("session.jsonl"),
        );
        assert!(relative.is_err());
    }

    fn make_missing(source: &str, destination: &str) -> MissingSession {
        MissingSession {
            summary: make_test_summary("restore-id", "demo", SessionSource::Claude),
            source: source.into(),
            destination: destination.into(),
        }
    }

    #[test]
    fn restore_copies_remote_session_into_local_projects_root() {
        let temp = tempfile::tempdir().unwrap();
        let sync_repo = temp.path().join("remote");
        let remote_projects = sync_repo.join("projects");
        let local_projects = temp.path().join("home/.claude/projects");
        let remote_project = remote_projects.join("demo");
        let local_project = local_projects.join("demo");
        fs::create_dir_all(&remote_project).unwrap();
        fs::create_dir_all(&local_project).unwrap();
        let remote_file = remote_project.join("session.jsonl");
        fs::write(&remote_file, b"remote-session\n").unwrap();

        let target = make_missing("demo/session.jsonl", "demo/session.jsonl");
        
        do_restore(
            &target,
            &remote_projects,
            &local_projects,
            &[],
            &sync_repo,
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(local_project.join("session.jsonl")).unwrap(),
            "remote-session\n"
        );
    }

    #[test]
    fn hidden_restore_requires_a_scanned_valid_local_summary() {
        let temp = tempfile::tempdir().unwrap();
        let roots = MaintenanceRoots {
            claude: temp.path().join("claude"),
            codex: temp.path().join("codex"),
            omp: temp.path().join("omp"),
            recycle: temp.path().join("recycle"),
        };
        fs::create_dir_all(&roots.claude).unwrap();
        let entry = MaintenanceEntry {
            identity: SessionIdentity {
                source: SessionSource::Claude,
                session_id: "hidden-id".to_string(),
            },
            original_relative_path: PathBuf::from("project/hidden-id.jsonl"),
            project_name: "project".to_string(),
            fingerprint: "unused".to_string(),
            lifecycle: LifecycleState::Hidden,
            classifier_version: CLASSIFIER_VERSION,
            score: 100,
            reason_codes: vec![],
            hidden_since: None,
            recycled_at: None,
            purged_at: None,
            keep: false,
            explicit_test: true,
        };

        let error = validate_hidden_restore_candidate(&entry, None, &roots)
            .unwrap_err()
            .to_string();
        assert!(error.contains("无法恢复隐藏的会话"));
        assert!(!roots.claude.join("project/hidden-id.jsonl").exists());
    }

    #[test]
    fn restore_rejects_remote_project_traversal() {
        let temp = tempfile::tempdir().unwrap();
        let sync_repo = temp.path().join("remote");
        let remote_projects = sync_repo.join("projects");
        let local_projects = temp.path().join("home/.claude/projects");
        fs::create_dir_all(&remote_projects).unwrap();
        fs::create_dir_all(&local_projects).unwrap();
        let target = make_missing("../session.jsonl", "safe/session.jsonl");
        
        let error = do_restore(
            &target,
            &remote_projects,
            &local_projects,
            &[],
            &sync_repo,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("project") || error.contains("path"));
    }

    #[cfg(unix)]
    #[test]
    fn restore_rejects_remote_and_destination_symlink_escape() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let sync_repo = temp.path().join("remote");
        let remote_projects = sync_repo.join("projects");
        let local_projects = temp.path().join("home/.claude/projects");
        let outside_source = temp.path().join("outside-source.jsonl");
        let outside_destination = temp.path().join("outside-destination.jsonl");
        fs::create_dir_all(remote_projects.join("demo")).unwrap();
        fs::create_dir_all(local_projects.join("demo")).unwrap();
        fs::write(&outside_source, b"secret\n").unwrap();
        fs::write(&outside_destination, b"keep\n").unwrap();

        let target = make_missing("demo/session.jsonl", "demo/session.jsonl");
        
        symlink(&outside_source, remote_projects.join("demo/session.jsonl")).unwrap();
        assert!(do_restore(
            &target,
            &remote_projects,
            &local_projects,
            &[],
            &sync_repo,
        )
        .is_err());

        fs::remove_file(remote_projects.join("demo/session.jsonl")).unwrap();
        fs::write(remote_projects.join("demo/session.jsonl"), b"safe\n").unwrap();
        symlink(&outside_destination, local_projects.join("demo/session.jsonl")).unwrap();
        assert!(do_restore(
            &target,
            &remote_projects,
            &local_projects,
            &[],
            &sync_repo,
        )
        .is_err());
        assert_eq!(fs::read_to_string(outside_destination).unwrap(), "keep\n");
    }

    #[cfg(unix)]
    #[test]
    fn restore_rejects_projects_root_symlink_without_reading_external_file() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let sync_repo = temp.path().join("remote");
        let remote_projects = sync_repo.join("projects");
        let outside = temp.path().join("outside");
        let local_projects = temp.path().join("home/.claude/projects");
        fs::create_dir_all(&sync_repo).unwrap();
        fs::create_dir_all(outside.join("demo")).unwrap();
        fs::create_dir_all(&local_projects).unwrap();
        fs::write(outside.join("demo/session.jsonl"), b"secret\n").unwrap();
        symlink(&outside, &remote_projects).unwrap();

        let target = make_missing("demo/session.jsonl", "demo/session.jsonl");
                assert!(do_restore(
            &target,
            &remote_projects,
            &local_projects,
            &[],
            &sync_repo,
        )
        .is_err());
        assert!(!local_projects.join("demo/session.jsonl").exists());
    }

    #[test]
    fn test_restore_source_without_local_copy_reports_source_specific_error() {
        for (source, label) in [
            (SessionSourceFilter::Codex, "CX"),
            (SessionSourceFilter::Omp, "OM"),
        ] {
            let error = handle_session_restore_with_source(Some("does-not-matter"), source)
                .unwrap_err()
                .to_string();
            assert!(error.contains(&format!("本机没有 {label} 会话 does-not-matter 的回收副本")));
        }

        assert!(ensure_restore_source_supported(SessionSourceFilter::All).is_ok());
        assert!(ensure_restore_source_supported(SessionSourceFilter::Claude).is_ok());
    }

    #[test]
    fn test_raw_session_paths_are_contained_by_injected_root() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path().join("projects");
        let project = root.join("project");
        fs::create_dir_all(&project).unwrap();
        let inside = project.join("session.jsonl");
        fs::write(&inside, "session\n").unwrap();
        assert!(ensure_path_within_root(&inside, &root).is_ok());

        let outside = temp_dir.path().join("outside.jsonl");
        fs::write(&outside, "outside\n").unwrap();
        let error = ensure_path_within_root(&outside, &root)
            .unwrap_err()
            .to_string();
        assert!(error.contains("Raw session mutation is only allowed inside Claude projects"));

        let traversal = project.join("..").join("project").join("session.jsonl");
        assert!(ensure_path_within_root(&traversal, &root).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn test_raw_session_paths_reject_symlink_escape() {
        use std::os::unix::fs::symlink;

        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path().join("projects");
        fs::create_dir_all(&root).unwrap();
        let outside = temp_dir.path().join("outside.jsonl");
        fs::write(&outside, "outside\n").unwrap();
        let link = root.join("escaped.jsonl");
        symlink(&outside, &link).unwrap();

        let error = ensure_path_within_root(&link, &root)
            .unwrap_err()
            .to_string();
        assert!(error.contains("Raw session mutation is only allowed inside Claude projects"));
    }

    #[test]
    fn test_raw_session_paths_reject_parent_escape_after_canonicalize() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path().join("projects");
        fs::create_dir_all(root.join("project")).unwrap();
        let outside = temp_dir.path().join("outside.jsonl");
        fs::write(&outside, "outside\n").unwrap();
        let escaped = root
            .join("project")
            .join("..")
            .join("..")
            .join("outside.jsonl");

        let error = ensure_path_within_root(&escaped, &root)
            .unwrap_err()
            .to_string();
        assert!(error.contains("Raw session mutation is only allowed inside Claude projects"));
    }

    #[test]
    fn test_raw_session_paths_reject_when_root_cannot_be_resolved() {
        let temp_dir = tempfile::tempdir().unwrap();
        let missing_root = temp_dir.path().join("no-such-projects");
        let file = temp_dir.path().join("session.jsonl");
        fs::write(&file, "session\n").unwrap();

        let error = ensure_path_within_root(&file, &missing_root)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Raw session mutation is only allowed inside Claude projects"),
            "guard must deny, not report a resolution failure: {error}"
        );
    }

    #[test]
    fn test_public_delete_session_with_commit_rejects_external_claude_file_before_io() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("external-session.jsonl");
        fs::write(&file_path, "original\n").unwrap();
        let mut session = make_test_summary("external-id", "project", SessionSource::Claude);
        session.file_path = file_path.clone();

        let error = delete_session_with_commit(&session, DeleteReason::Explicit)
            .unwrap_err()
            .to_string();
        assert!(error.contains("Raw session mutation is only allowed inside Claude projects"));
        assert_eq!(fs::read_to_string(&file_path).unwrap(), "original\n");
    }

    #[test]
    fn test_public_raw_mutation_wrappers_reject_external_paths() {
        let temp_dir = tempfile::tempdir().unwrap();
        let rename_path = temp_dir.path().join("rename-session.jsonl");
        fs::write(&rename_path, "original\n").unwrap();
        let delete_path = temp_dir.path().join("delete-session.jsonl");
        fs::write(&delete_path, "original\n").unwrap();

        #[allow(deprecated)]
        {
            let rename_error = rename_session(&rename_path, "id", "new title")
                .unwrap_err()
                .to_string();
            assert!(rename_error
                .contains("Raw session mutation is only allowed inside Claude projects"));

            let delete_error = delete_session(&delete_path).unwrap_err().to_string();
            assert!(delete_error
                .contains("Raw session mutation is only allowed inside Claude projects"));
        }

        assert_eq!(fs::read_to_string(&rename_path).unwrap(), "original\n");
        assert_eq!(fs::read_to_string(&delete_path).unwrap(), "original\n");
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn delete_session_rejects_sync_projects_root_symlink_before_local_delete() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let local_file = home.join(".claude/projects/project/session.jsonl");
        fs::create_dir_all(local_file.parent().unwrap()).unwrap();
        fs::write(&local_file, b"local").unwrap();
        let config = temp.path().join("config");
        fs::create_dir_all(&config).unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let state = SyncState {
            sync_repo_path: repo.clone(),
            has_remote: false,
            is_cloned_repo: false,
            last_synced_commit: None,
        };
        fs::write(
            config.join("state.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
        let outside = temp.path().join("outside");
        let outside_file = outside.join("project/session.jsonl");
        fs::create_dir_all(outside_file.parent().unwrap()).unwrap();
        fs::write(&outside_file, b"external").unwrap();
        symlink(&outside, repo.join("projects")).unwrap();

        let old_home = std::env::var_os("HOME");
        let old_userprofile = std::env::var_os("USERPROFILE");
        let old_config = std::env::var_os(crate::config::CONFIG_DIR_ENV);
        std::env::set_var("HOME", &home);
        std::env::set_var("USERPROFILE", &home);
        std::env::set_var(crate::config::CONFIG_DIR_ENV, &config);
        struct EnvGuard {
            home: Option<std::ffi::OsString>,
            userprofile: Option<std::ffi::OsString>,
            config: Option<std::ffi::OsString>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.home.take() {
                    Some(value) => std::env::set_var("HOME", value),
                    None => std::env::remove_var("HOME"),
                }
                match self.userprofile.take() {
                    Some(value) => std::env::set_var("USERPROFILE", value),
                    None => std::env::remove_var("USERPROFILE"),
                }
                match self.config.take() {
                    Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
                    None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
                }
            }
        }
        let _guard = EnvGuard {
            home: old_home,
            userprofile: old_userprofile,
            config: old_config,
        };

        let mut session = make_test_summary("delete-root-link", "project", SessionSource::Claude);
        session.file_path = local_file.clone();
        let error = delete_session_with_commit(&session, DeleteReason::Explicit).unwrap_err();

        assert!(error.to_string().contains("sync projects root"));
        assert_eq!(fs::read(&local_file).unwrap(), b"local");
        assert_eq!(fs::read(&outside_file).unwrap(), b"external");
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn batch_cleanup_rejects_sync_projects_root_symlink_before_local_delete() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let local_file = home.join(".claude/projects/project/session.jsonl");
        fs::create_dir_all(local_file.parent().unwrap()).unwrap();
        fs::write(&local_file, b"local").unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let outside = temp.path().join("outside");
        let outside_file = outside.join("project/session.jsonl");
        fs::create_dir_all(outside_file.parent().unwrap()).unwrap();
        fs::write(&outside_file, b"external").unwrap();
        symlink(&outside, repo.join("projects")).unwrap();

        let old_home = std::env::var_os("HOME");
        let old_userprofile = std::env::var_os("USERPROFILE");
        std::env::set_var("HOME", &home);
        std::env::set_var("USERPROFILE", &home);
        struct EnvGuard {
            home: Option<std::ffi::OsString>,
            userprofile: Option<std::ffi::OsString>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.home.take() {
                    Some(value) => std::env::set_var("HOME", value),
                    None => std::env::remove_var("HOME"),
                }
                match self.userprofile.take() {
                    Some(value) => std::env::set_var("USERPROFILE", value),
                    None => std::env::remove_var("USERPROFILE"),
                }
            }
        }
        let _guard = EnvGuard {
            home: old_home,
            userprofile: old_userprofile,
        };

        let state = SyncState {
            sync_repo_path: repo,
            has_remote: false,
            is_cloned_repo: false,
            last_synced_commit: None,
        };
        let mut session = make_test_summary("batch-root-link", "project", SessionSource::Claude);
        session.file_path = local_file.clone();
        let error = remove_session_for_batch(
            &session,
            DeleteReason::Cleanup,
            &FilterConfig::default(),
            &state,
        )
        .unwrap_err();

        assert!(error.to_string().contains("sync projects root"));
        assert_eq!(fs::read(&local_file).unwrap(), b"local");
        assert_eq!(fs::read(&outside_file).unwrap(), b"external");
    }

    #[test]
    fn test_summary_rename_guard_rejects_external_claude_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("external-session.jsonl");
        fs::write(&file_path, "original\n").unwrap();
        let mut session = make_test_summary("external-id", "project", SessionSource::Claude);
        session.file_path = file_path.clone();

        let error = rename_session_with_guard(&session, "new title")
            .unwrap_err()
            .to_string();
        assert!(error.contains("Raw session mutation is only allowed inside Claude projects"));
        assert_eq!(fs::read_to_string(&file_path).unwrap(), "original\n");
    }

    #[test]
    fn test_source_aware_and_legacy_public_api_signatures() {
        let _: fn(&str, &str, SessionSourceFilter) -> Result<()> =
            handle_session_rename_with_source;
        let _: fn(&str, bool, SessionSourceFilter) -> Result<()> =
            handle_session_delete_with_source;
        let _: fn(Option<&str>, SessionSourceFilter) -> Result<()> =
            handle_session_restore_with_source;
        #[allow(deprecated)]
        {
            let _: fn(&Path, &str, &str) -> Result<()> = rename_session;
            let _: fn(&Path) -> Result<()> = delete_session;
            let _: fn(&str, &str) -> Result<()> = handle_session_rename;
            let _: fn(&str, bool) -> Result<()> = handle_session_delete;
            let _: fn(Option<&str>) -> Result<()> = handle_session_restore;
        }
    }

    fn make_scan_fixture() -> (tempfile::TempDir, SessionRoots, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let claude_project = temp.path().join("claude/project-valid");
        let codex_sessions = temp.path().join("codex/sessions/2026");
        let omp_sessions = temp.path().join("omp/sessions");
        fs::create_dir_all(&claude_project).unwrap();
        fs::create_dir_all(&codex_sessions).unwrap();
        fs::create_dir_all(&omp_sessions).unwrap();

        fs::write(
            claude_project.join("valid.jsonl"),
            r#"{"type":"user","sessionId":"cc-1","cwd":"/tmp/demo","timestamp":"2026-08-02T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
        )
        .unwrap();
        fs::write(claude_project.join("broken.jsonl"), [0xff, 0xfe, 0xfd]).unwrap();

        fs::write(
            codex_sessions.join("valid.jsonl"),
            concat!(
                r#"{"timestamp":"2026-08-02T00:00:00Z","type":"session_meta","payload":{"id":"cx-1","cwd":"/tmp/demo"}}"#, "\n",
                r#"{"timestamp":"2026-08-02T00:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}"#,
            ),
        )
        .unwrap();
        fs::write(codex_sessions.join("broken.jsonl"), [0xff, 0xfe, 0xfd]).unwrap();
        fs::write(
            temp.path().join("codex/history.jsonl"),
            r#"{"session_id":"cx-1","ts":1,"text":"history title"}"#,
        )
        .unwrap();

        fs::write(
            omp_sessions.join("2026-08-02T00-00-00Z_om-1.jsonl"),
            concat!(
                r#"{"type":"session","version":3,"id":"om-1","timestamp":"2026-08-02T00:00:00Z","cwd":"/tmp/demo","title":"OMP"}"#, "\n",
                r#"{"type":"message","timestamp":"2026-08-02T00:00:01Z","message":{"role":"user","content":[{"type":"text","text":"hello"}]}}"#,
            ),
        )
        .unwrap();
        fs::write(omp_sessions.join("broken.jsonl"), [0xff, 0xfe, 0xfd]).unwrap();

        let roots = SessionRoots {
            claude_projects: temp.path().join("claude"),
            codex_sessions: temp.path().join("codex/sessions"),
            codex_history: temp.path().join("codex/history.jsonl"),
            omp_sessions,
            agy_root: temp.path().join("agy"),
        };
        let config = temp.path().join("config");
        (temp, roots, config)
    }

    #[test]
    fn missing_candidate_metadata_warning_preserves_not_found_kind() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing.jsonl");
        let mut tracker = SourceScanTracker::default();
        let mut diagnostics = ScanDiagnostics::with_id("I-META-NOTFOUND");

        assert!(inspect_candidate_file(
            temp.path(),
            &missing,
            &FilterConfig::no_size_limit(),
            "claude",
            &SessionIndexCache::empty(),
            &FingerprintPrefetch::default(),
            &mut tracker,
            &mut diagnostics,
        )
        .is_none());
        assert_eq!(diagnostics.warnings.len(), 1);
        assert_eq!(
            diagnostics.warnings[0].error_kind,
            ScanWarningErrorKind::NotFound
        );
    }

    #[test]
    fn walk_entry_error_preserves_not_found_kind() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing");
        let error = walkdir::WalkDir::new(&missing)
            .into_iter()
            .next()
            .expect("missing root should yield an error");
        let mut diagnostics = ScanDiagnostics::with_id("I-WALK-NOTFOUND");

        assert!(handle_walk_entry(error, "claude", &mut diagnostics).is_none());
        assert_eq!(diagnostics.warnings.len(), 1);
        assert_eq!(
            diagnostics.warnings[0].error_kind,
            ScanWarningErrorKind::NotFound
        );
    }

    #[test]
    fn codex_history_read_error_preserves_error_chain_kind() {
        let (temp, roots, config) = make_scan_fixture();
        let history_dir = temp.path().join("codex/history-dir");
        fs::create_dir(&history_dir).unwrap();
        let roots = SessionRoots {
            codex_history: history_dir,
            ..roots
        };

        let report = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Codex,
            &roots,
            &config,
        )
        .unwrap();
        assert!(report.diagnostics.warnings.iter().any(|warning| {
            warning.operation == "read" && warning.error_kind == ScanWarningErrorKind::ReadFailed
        }));
    }

    #[test]
    fn scanner_surfaces_cache_revalidation_error_without_losing_summary() {
        let (temp, roots, config) = make_scan_fixture();
        scan_all_session_summaries_with_roots(None, SessionSourceFilter::Claude, &roots, &config)
            .unwrap();
        let path = temp.path().join("claude/project-valid/valid.jsonl");
        let key = canonical_utf8_key(&path).unwrap();
        fs::write(
            &path,
            r#"{"type":"user","sessionId":"cc-1","cwd":"/tmp/demo","timestamp":"2026-08-02T00:02:00Z","message":{"role":"user","content":"changed"}}"#,
        )
        .unwrap();

        crate::session_cache::set_test_revalidation_error_path(Some(PathBuf::from(&key)));
        let report = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
        )
        .unwrap();
        crate::session_cache::set_test_revalidation_error_path(None);

        assert!(!report.summaries.is_empty());
        assert!(report.diagnostics.cache_errors >= 1);
        assert!(report.diagnostics.warnings.iter().any(|warning| {
            warning.category == ScanWarningCategory::Cache
                && warning.error_kind == ScanWarningErrorKind::PermissionDenied
        }));
        assert!(SessionIndexCache::load(&config).entries.contains_key(&key));
    }

    #[test]
    fn scan_warning_message_is_none_for_clean_diagnostics() {
        let diagnostics = ScanDiagnostics::with_id("I-CLEAN001");
        assert_eq!(scan_warning_message(&diagnostics), None);
    }

    #[test]
    fn interactive_scan_warning_writer_only_emits_for_degraded_reports() {
        let clean = ScanDiagnostics::with_id("I-CLEAN001");
        let mut clean_messages = Vec::new();
        emit_scan_warning_to(&clean, |message| clean_messages.push(message.to_string()));
        assert!(clean_messages.is_empty());

        let mut degraded = ScanDiagnostics::with_id("I-DEGRADED1");
        degraded.record_warning(
            Some("claude"),
            "parse",
            ScanWarningCategory::Data,
            Some(Path::new("/private/fixture/broken.jsonl")),
            "invalid JSON",
        );
        let mut degraded_messages = Vec::new();
        emit_scan_warning_to(&degraded, |message| {
            degraded_messages.push(message.to_string())
        });
        assert_eq!(degraded_messages.len(), 1);
        assert!(degraded_messages[0].contains("I-DEGRADED1"));
        assert!(!degraded_messages[0].contains("/private/fixture"));
    }

    #[test]
    fn mutation_scan_aborts_when_diagnostics_are_degraded() {
        let clean = SessionScanResult {
            summaries: Vec::new(),
            diagnostics: ScanDiagnostics::with_id("I-CLEAN001"),
            completed_sources: HashSet::new(),
            visibility: VisibilityIndex::default(),
            maintenance_report: Default::default(),
        };
        assert!(scan_summaries_for_mutation(clean).is_ok());

        let mut diagnostics = ScanDiagnostics::with_id("I-MUTATE01");
        diagnostics.record_warning(
            Some("claude"),
            "read",
            ScanWarningCategory::Io,
            None,
            "fixture failure",
        );
        let degraded = SessionScanResult {
            summaries: Vec::new(),
            diagnostics,
            completed_sources: HashSet::new(),
            visibility: VisibilityIndex::default(),
            maintenance_report: Default::default(),
        };
        let error = scan_summaries_for_mutation(degraded).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("未做任何改动"));
        assert!(message.contains("I-MUTATE01"));
    }

    #[test]
    fn parser_io_errors_after_fingerprint_preserve_old_cache_for_all_sources() {
        let cases = [
            (
                "claude",
                SessionSourceFilter::Claude,
                PathBuf::from("claude/project-valid/valid.jsonl"),
            ),
            (
                "codex",
                SessionSourceFilter::Codex,
                PathBuf::from("codex/sessions/2026/valid.jsonl"),
            ),
            (
                "omp",
                SessionSourceFilter::Omp,
                PathBuf::from("omp/sessions/2026-08-02T00-00-00Z_om-1.jsonl"),
            ),
        ];

        for (source, filter, relative_path) in cases {
            let (temp, roots, config) = make_scan_fixture();
            scan_all_session_summaries_with_roots(None, filter, &roots, &config).unwrap();
            let path = temp.path().join(relative_path);
            let key = canonical_utf8_key(&path).unwrap();
            assert!(SessionIndexCache::load(&config).entries.contains_key(&key));

            fs::write(&path, b"changed after initial cache").unwrap();
            set_test_remove_before_parse(Some(path));
            let report =
                scan_all_session_summaries_with_roots(None, filter, &roots, &config).unwrap();

            assert!(report.summaries.is_empty(), "source={source}");
            assert_eq!(report.diagnostics.io_errors, 1, "source={source}");
            assert!(report
                .diagnostics
                .warnings
                .iter()
                .any(|warning| warning.error_kind == ScanWarningErrorKind::NotFound));
            assert!(SessionIndexCache::load(&config).entries.contains_key(&key));
        }
    }

    #[test]
    fn parser_io_errors_are_incomplete_and_do_not_schedule_cache_removal() {
        for source in ["claude", "codex", "omp"] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join(format!("{source}.jsonl"));
            let candidate = CandidateFile {
                path_key: Some(path.to_string_lossy().to_string()),
                file_size: 1,
                mtime_secs: 1,
                content_fingerprint: "fingerprint".to_string(),
            };
            let mut tracker = SourceScanTracker::default();
            tracker.begin(source);
            let mut delta = CacheDelta::default();
            let mut diagnostics = ScanDiagnostics::with_id(format!("I-PARSER-{source}"));
            let error = anyhow::Error::new(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "read failed with private path",
            ));

            handle_parser_error(
                source,
                &path,
                &candidate,
                &error,
                &mut tracker,
                &mut delta,
                &mut diagnostics,
            );

            assert!(delta.removals.is_empty(), "source={source}");
            assert!(!tracker.retention().completed_sources.contains(source));
            assert_eq!(diagnostics.warnings[0].category, ScanWarningCategory::Io);
            assert_eq!(
                diagnostics.warnings[0].error_kind,
                ScanWarningErrorKind::ReadFailed
            );
        }
    }

    #[test]
    fn scan_warning_message_is_aggregated_and_path_free_when_degraded() {
        let mut diagnostics = ScanDiagnostics::with_id("I-DEGRADED1");
        diagnostics.record_warning(
            Some("claude"),
            "parse",
            ScanWarningCategory::Data,
            Some(Path::new("/private/fixture/broken.jsonl")),
            "invalid JSON",
        );

        let message = scan_warning_message(&diagnostics).expect("degraded scan should warn");
        assert_eq!(
            message,
            "会话扫描不完整：1 个文件损坏，0 处读写错误，0 处缓存错误。诊断 ID：I-DEGRADED1"
        );
        assert!(!message.contains("/private/fixture"));
    }

    #[test]
    fn attach_scan_diagnostics_preserves_business_fields_and_adds_contract() {
        let mut diagnostics = ScanDiagnostics::with_id("I-JSON0001");
        diagnostics.files_seen = 4;
        diagnostics.record_warning(
            Some("claude"),
            "parse",
            ScanWarningCategory::Data,
            None,
            "invalid JSON",
        );
        let payload = json!({
            "query": "needle",
            "session_results": [{"session_id": "session-1"}]
        });

        let attached = attach_scan_diagnostics(payload, &diagnostics);
        assert_eq!(attached["query"], "needle");
        assert_eq!(attached["session_results"][0]["session_id"], "session-1");
        assert_eq!(attached["schema_version"], 1);
        assert_eq!(attached["diagnostics"]["diagnostic_id"], "I-JSON0001");
        assert_eq!(attached["diagnostics"]["files_seen"], 4);
        assert_eq!(attached["diagnostics"]["malformed_files"], 1);
        assert_eq!(attached["diagnostics"]["warnings"][0]["category"], "data");
    }

    #[test]
    fn scan_report_counts_three_sources_and_malformed_files() {
        let (_temp, roots, config) = make_scan_fixture();
        let report =
            scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
                .unwrap();

        assert_eq!(report.summaries.len(), 3);
        assert_eq!(report.completed_sources.len(), 3);
        assert!(report.completed_sources.contains(&SessionSource::Claude));
        assert!(report.completed_sources.contains(&SessionSource::Codex));
        assert!(report.completed_sources.contains(&SessionSource::Omp));
        assert_eq!(report.diagnostics.files_seen, 6);
        assert_eq!(report.diagnostics.files_parsed, 3);
        assert_eq!(report.diagnostics.cache_misses, 6);
        assert_eq!(report.diagnostics.malformed_files, 3);
        assert!(report.diagnostics.bytes_considered > 0);
        assert!(report.diagnostics.elapsed_ms <= 60_000);
        assert!(report.diagnostics.degraded());
    }

    #[test]
    fn scan_report_uses_cache_only_for_successfully_parsed_files() {
        let (_temp, roots, config) = make_scan_fixture();
        let first =
            scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
                .unwrap();
        assert_eq!(first.summaries.len(), 3);
        assert!(first.diagnostics.parsed_bytes >= 9);

        let second =
            scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
                .unwrap();
        assert_eq!(second.summaries.len(), 3);
        assert_eq!(second.diagnostics.cache_hits, 3);
        assert_eq!(second.diagnostics.cache_misses, 3);
        assert_eq!(second.diagnostics.malformed_files, 3);
        assert_eq!(second.diagnostics.parsed_bytes, 9);
    }

    #[test]
    fn scan_report_reparses_partial_sessions_and_evicts_all_sources() {
        let temp = tempfile::tempdir().unwrap();
        let claude_project = temp.path().join("claude/project");
        let codex_root = temp.path().join("codex/sessions");
        let omp_root = temp.path().join("omp/sessions");
        fs::create_dir_all(&claude_project).unwrap();
        fs::create_dir_all(&codex_root).unwrap();
        fs::create_dir_all(&omp_root).unwrap();

        fs::write(
            claude_project.join("partial.jsonl"),
            concat!(
                "{malformed claude line\n",
                r#"{"type":"user","sessionId":"cc-partial","cwd":"/tmp/demo","timestamp":"2026-08-02T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
                "\n"
            ),
        )
        .unwrap();
        fs::write(
            codex_root.join("partial.jsonl"),
            concat!(
                "{malformed codex line\n",
                r#"{"type":"session_meta","payload":{"id":"cx-partial","cwd":"/tmp/demo"}}"#,
                "\n",
                r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}"#,
                "\n"
            ),
        )
        .unwrap();
        fs::write(
            omp_root.join("partial_om-partial.jsonl"),
            concat!(
                "{malformed omp line\n",
                r#"{"type":"session","id":"om-partial","cwd":"/tmp/demo","title":"OMP"}"#,
                "\n",
                r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"hello"}]}}"#,
                "\n"
            ),
        )
        .unwrap();
        fs::write(
            temp.path().join("codex/history.jsonl"),
            r#"{"session_id":"cx-partial","ts":1,"text":"Codex"}"#,
        )
        .unwrap();

        let roots = SessionRoots {
            claude_projects: temp.path().join("claude"),
            codex_sessions: codex_root,
            codex_history: temp.path().join("codex/history.jsonl"),
            omp_sessions: omp_root,
            agy_root: temp.path().join("missing-agy"),
        };
        let config = temp.path().join("config");

        let first =
            scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
                .unwrap();
        assert_eq!(first.summaries.len(), 3);
        assert_eq!(first.diagnostics.files_parsed, 3);
        assert_eq!(first.diagnostics.malformed_files, 3);
        assert_eq!(first.diagnostics.cache_hits, 0);
        assert_eq!(first.diagnostics.cache_misses, 3);
        assert!(first.diagnostics.degraded());
        assert!(
            first.completed_sources.is_empty(),
            "partial parses must block maintenance for every affected source"
        );
        let cache = SessionIndexCache::load(&config);
        assert!(cache.entries.is_empty());

        let second =
            scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
                .unwrap();
        assert_eq!(second.summaries.len(), 3);
        assert_eq!(second.diagnostics.files_parsed, 3);
        assert_eq!(second.diagnostics.malformed_files, 3);
        assert_eq!(second.diagnostics.cache_hits, 0);
        assert_eq!(second.diagnostics.cache_misses, 3);
        assert!(second.completed_sources.is_empty());
        assert!(SessionIndexCache::load(&config).entries.is_empty());
    }

    #[test]
    fn scan_report_evicts_existing_clean_entries_when_files_become_partial() {
        let (_temp, roots, config) = make_scan_fixture();
        let claude_file = roots.claude_projects.join("project-valid/valid.jsonl");
        let codex_file = roots.codex_sessions.join("2026/valid.jsonl");
        let omp_file = roots.omp_sessions.join("2026-08-02T00-00-00Z_om-1.jsonl");
        fs::remove_file(roots.claude_projects.join("project-valid/broken.jsonl")).unwrap();
        fs::remove_file(roots.codex_sessions.join("2026/broken.jsonl")).unwrap();
        fs::remove_file(roots.omp_sessions.join("broken.jsonl")).unwrap();

        let first =
            scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
                .unwrap();
        assert_eq!(first.summaries.len(), 3);
        assert_eq!(first.diagnostics.cache_hits, 0);
        assert_eq!(first.diagnostics.cache_misses, 3);
        assert_eq!(SessionIndexCache::load(&config).entries.len(), 3);

        fs::write(
            &claude_file,
            concat!(
                "{malformed claude line\n",
                r#"{"type":"user","sessionId":"cc-1","cwd":"/tmp/demo","timestamp":"2026-08-02T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
                "\n"
            ),
        )
        .unwrap();
        fs::write(
            &codex_file,
            concat!(
                "{malformed codex line\n",
                r#"{"type":"session_meta","payload":{"id":"cx-1","cwd":"/tmp/demo"}}"#,
                "\n",
                r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}"#,
                "\n"
            ),
        )
        .unwrap();
        fs::write(
            &omp_file,
            concat!(
                "{malformed omp line\n",
                r#"{"type":"session","version":3,"id":"om-1","timestamp":"2026-08-02T00:00:00Z","cwd":"/tmp/demo","title":"OMP"}"#,
                "\n",
                r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"hello"}]}}"#,
                "\n"
            ),
        )
        .unwrap();

        let second =
            scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
                .unwrap();
        assert_eq!(second.summaries.len(), 3);
        assert_eq!(second.diagnostics.cache_hits, 0);
        assert_eq!(second.diagnostics.cache_misses, 3);
        assert_eq!(second.diagnostics.files_parsed, 3);
        assert_eq!(second.diagnostics.malformed_files, 3);
        assert!(SessionIndexCache::load(&config).entries.is_empty());
    }

    #[test]
    fn scanner_rejects_same_size_and_mtime_content_changes() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("claude/project");
        fs::create_dir_all(&project).unwrap();
        let session_file = project.join("session.jsonl");
        let valid = br#"{"type":"user","sessionId":"cc-fingerprint","cwd":"/tmp/demo","timestamp":"2026-08-02T00:00:00Z","message":{"role":"user","content":"hello"}}"#;
        fs::write(&session_file, valid).unwrap();

        let roots = SessionRoots {
            claude_projects: temp.path().join("claude"),
            codex_sessions: temp.path().join("missing-codex"),
            codex_history: temp.path().join("missing-history.jsonl"),
            omp_sessions: temp.path().join("missing-omp"),
            agy_root: temp.path().join("missing-agy"),
        };
        let config = temp.path().join("config");
        let first = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
        )
        .unwrap();
        assert_eq!(first.summaries.len(), 1);
        assert_eq!(first.diagnostics.cache_hits, 0);
        assert_eq!(first.diagnostics.cache_misses, 1);

        let original_modified = fs::metadata(&session_file).unwrap().modified().unwrap();
        let malformed = vec![b'{'; valid.len()];
        assert_eq!(malformed.len(), valid.len());
        fs::write(&session_file, malformed).unwrap();
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&session_file)
            .unwrap();
        file.set_times(fs::FileTimes::new().set_modified(original_modified))
            .unwrap();

        let second = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
        )
        .unwrap();

        assert!(second.summaries.is_empty());
        assert_eq!(second.diagnostics.cache_hits, 0);
        assert_eq!(second.diagnostics.cache_misses, 1);
        assert!(second.diagnostics.degraded());
        assert!(SessionIndexCache::load(&config).entries.is_empty());
    }

    fn project_summary_named(name: &str, dir_path: &Path) -> ProjectSummary {
        ProjectSummary {
            name: name.to_string(),
            dir_path: dir_path.to_path_buf(),
            session_count: 1,
            last_activity: None,
        }
    }

    #[test]
    fn project_menu_folds_single_session_projects() {
        let project = |name: &str, session_count| ProjectSummary {
            session_count,
            ..project_summary_named(name, Path::new("/p"))
        };
        let names = |projects: &[ProjectSummary]| -> Vec<String> {
            projects.iter().map(|p| p.name.clone()).collect()
        };
        let mixed = [
            project("one", 1),
            project("big", 9),
            project("two", 1),
            project("small", 2),
        ];
        let rows = ProjectMenuRows::new(&mixed);
        assert_eq!(names(&rows.projects), ["big", "small", "one", "two"]);
        assert_eq!(names(rows.folded()), ["one", "two"]);

        // Folding one project, or all of them, would only add a step.
        for few in [&mixed[..2], &[project("a", 1), project("b", 1)][..]] {
            let rows = ProjectMenuRows::new(few);
            assert!(rows.folded().is_empty());
            assert_eq!(names(&rows.projects), names(few));
        }
    }

    #[test]
    fn session_menu_slot_maps_indices_to_semantic_slots() {
        use SessionMenuSlot::*;
        // 3 sessions, cleanup enabled: [Search, S0, S1, S2, Cleanup, Switch, Exit]
        assert!(matches!(session_menu_slot(0, 3, true), Search));
        assert!(matches!(session_menu_slot(1, 3, true), Session(0)));
        assert!(matches!(session_menu_slot(3, 3, true), Session(2)));
        assert!(matches!(session_menu_slot(4, 3, true), Cleanup));
        assert!(matches!(session_menu_slot(5, 3, true), SwitchProject));
        assert!(matches!(session_menu_slot(6, 3, true), Exit));
        // cleanup disabled: [Search, S0, S1, S2, Switch, Exit]
        assert!(matches!(session_menu_slot(4, 3, false), SwitchProject));
        assert!(matches!(session_menu_slot(5, 3, false), Exit));
        // Slot layout must stay in lockstep with build_session_menu_options.
        let sessions = vec![make_test_summary("s1", "proj", SessionSource::Claude)];
        let options = build_session_menu_options(&sessions, 0, true);
        assert!(matches!(
            session_menu_slot(options.len() - 1, sessions.len(), true),
            Exit
        ));
        assert!(matches!(
            session_menu_slot(options.len() - 2, sessions.len(), true),
            SwitchProject
        ));
    }

    #[test]
    fn find_project_by_dir_name_matches_cwd_basename_in_memory() {
        let projects = vec![
            project_summary_named("mini", Path::new("/enc/mini")),
            project_summary_named("demo", Path::new("/enc/demo")),
        ];

        let hit = find_project_by_dir_name(&projects, Path::new("/Users/mini/work/demo"));
        assert_eq!(hit.map(|p| p.name), Some("demo".to_string()));
        assert!(find_project_by_dir_name(&projects, Path::new("/Users/mini/other")).is_none());
        assert!(find_project_by_dir_name(&projects, Path::new("/")).is_none());
    }

    #[test]
    fn claude_filtered_count_only_scans_dirs_under_claude_root() {
        let temp = tempfile::tempdir().unwrap();
        let claude_root = temp.path().join("claude");
        let project_dir = claude_root.join("proj");
        fs::create_dir_all(&project_dir).unwrap();
        // One valid session and one with an empty title (cleanup-eligible).
        fs::write(
            project_dir.join("valid.jsonl"),
            concat!(
                r#"{"type":"user","sessionId":"cc-ok","cwd":"/tmp/demo","timestamp":"2026-08-02T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
                "\n"
            ),
        )
        .unwrap();
        fs::write(
            project_dir.join("empty-title.jsonl"),
            concat!(
                r#"{"type":"user","sessionId":"cc-bad","cwd":"/tmp/demo","timestamp":"2026-08-02T00:00:00Z","message":{"role":"user","content":""}}"#,
                "\n"
            ),
        )
        .unwrap();

        let inside = project_summary_named("proj", &project_dir);
        assert_eq!(claude_filtered_session_count_in(&inside, &claude_root), 1);

        // A codex/omp-backed project dir outside the Claude root must short-circuit
        // to zero instead of being parsed with the Claude parser.
        let outside = project_summary_named("proj", &temp.path().join("omp/proj"));
        assert_eq!(claude_filtered_session_count_in(&outside, &claude_root), 0);
    }

    /// Age a file's mtime past the fingerprint trust window while keeping content.
    fn set_mtime_days_ago(path: &Path, days: u64) {
        let old =
            std::time::SystemTime::now() - std::time::Duration::from_secs(days * 24 * 60 * 60);
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(old))
            .unwrap();
    }

    #[test]
    fn scanner_trusts_metadata_for_old_files_without_reading_content() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("claude/project");
        fs::create_dir_all(&project).unwrap();
        let session_file = project.join("session.jsonl");
        fs::write(
            &session_file,
            concat!(
                r#"{"type":"user","sessionId":"cc-trusted","cwd":"/tmp/demo","timestamp":"2026-08-02T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
                "\n"
            ),
        )
        .unwrap();
        set_mtime_days_ago(&session_file, 20);

        let roots = SessionRoots {
            claude_projects: temp.path().join("claude"),
            codex_sessions: temp.path().join("missing-codex"),
            codex_history: temp.path().join("missing-history.jsonl"),
            omp_sessions: temp.path().join("missing-omp"),
            agy_root: temp.path().join("missing-agy"),
        };
        let config = temp.path().join("config");
        let first = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
        )
        .unwrap();
        assert_eq!(first.summaries.len(), 1);
        assert_eq!(first.diagnostics.cache_misses, 1);

        // Any attempt to read the file for fingerprinting now fails loudly.
        crate::session_cache::set_test_fingerprint_error_path(Some(session_file.clone()));
        let second = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
        );
        crate::session_cache::set_test_fingerprint_error_path(None);
        let second = second.unwrap();

        assert_eq!(second.summaries.len(), 1);
        assert_eq!(second.diagnostics.cache_hits, 1);
        assert_eq!(second.diagnostics.fingerprinted_bytes, 0);
        assert!(!second.diagnostics.degraded());
        // Maintenance runs in Apply mode here and must reuse the scan's fingerprints
        // instead of re-reading the file (the armed error hook would trip it).
        assert_eq!(second.maintenance_report.warnings, 0);
        assert_eq!(second.maintenance_report.candidates, 1);
    }

    #[test]
    fn scanner_still_detects_changes_to_old_files_when_metadata_differs() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("claude/project");
        fs::create_dir_all(&project).unwrap();
        let session_file = project.join("session.jsonl");
        fs::write(
            &session_file,
            concat!(
                r#"{"type":"user","sessionId":"cc-old-edit","cwd":"/tmp/demo","timestamp":"2026-08-02T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
                "\n"
            ),
        )
        .unwrap();
        set_mtime_days_ago(&session_file, 20);

        let roots = SessionRoots {
            claude_projects: temp.path().join("claude"),
            codex_sessions: temp.path().join("missing-codex"),
            codex_history: temp.path().join("missing-history.jsonl"),
            omp_sessions: temp.path().join("missing-omp"),
            agy_root: temp.path().join("missing-agy"),
        };
        let config = temp.path().join("config");
        scan_all_session_summaries_with_roots(None, SessionSourceFilter::Claude, &roots, &config)
            .unwrap();

        // Grow the file (size changes) but keep the mtime outside the trust window.
        fs::write(
            &session_file,
            concat!(
                r#"{"type":"user","sessionId":"cc-old-edit","cwd":"/tmp/demo","timestamp":"2026-08-02T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
                "\n",
                r#"{"type":"user","sessionId":"cc-old-edit","cwd":"/tmp/demo","timestamp":"2026-08-03T00:00:00Z","message":{"role":"user","content":"more"}}"#,
                "\n"
            ),
        )
        .unwrap();
        set_mtime_days_ago(&session_file, 20);

        let second = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
        )
        .unwrap();
        assert_eq!(second.diagnostics.cache_hits, 0);
        assert_eq!(second.diagnostics.cache_misses, 1);
        assert_eq!(second.diagnostics.files_parsed, 1);
        assert_eq!(second.summaries.len(), 1);
        assert_eq!(second.summaries[0].message_count, 2);
    }

    #[test]
    fn scanner_keeps_fingerprinting_recently_modified_files() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("claude/project");
        fs::create_dir_all(&project).unwrap();
        let session_file = project.join("session.jsonl");
        fs::write(
            &session_file,
            concat!(
                r#"{"type":"user","sessionId":"cc-recent","cwd":"/tmp/demo","timestamp":"2026-08-02T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
                "\n"
            ),
        )
        .unwrap();

        let roots = SessionRoots {
            claude_projects: temp.path().join("claude"),
            codex_sessions: temp.path().join("missing-codex"),
            codex_history: temp.path().join("missing-history.jsonl"),
            omp_sessions: temp.path().join("missing-omp"),
            agy_root: temp.path().join("missing-agy"),
        };
        let config = temp.path().join("config");
        scan_all_session_summaries_with_roots(None, SessionSourceFilter::Claude, &roots, &config)
            .unwrap();

        let second = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
        )
        .unwrap();
        assert_eq!(second.diagnostics.cache_hits, 1);
        assert!(second.diagnostics.fingerprinted_bytes > 0);
    }

    #[cfg(unix)]
    #[test]
    fn memory_search_rejects_root_directory_and_file_symlinks() {
        use std::os::unix::fs::symlink;

        for mode in ["root", "memory", "file"] {
            let temp = tempfile::tempdir().unwrap();
            let project = temp.path().join("project");
            let outside = temp.path().join("outside");
            let outside_memory = outside.join("memory");
            let outside_file = outside_memory.join("secret.md");
            fs::create_dir_all(&outside_memory).unwrap();
            fs::write(&outside_file, "needle must not be read").unwrap();

            match mode {
                "root" => symlink(&outside, &project).unwrap(),
                "memory" => {
                    fs::create_dir_all(&project).unwrap();
                    symlink(&outside_memory, project.join("memory")).unwrap();
                }
                "file" => {
                    fs::create_dir_all(project.join("memory")).unwrap();
                    symlink(&outside_file, project.join("memory/secret.md")).unwrap();
                }
                _ => unreachable!(),
            }

            let roots = vec![MemorySearchRoot {
                project: "project".to_string(),
                dir_path: project,
                source: "claude".to_string(),
            }];
            assert!(search_memory_files(&roots, &["needle"], 80).is_empty());
            assert_eq!(
                fs::read_to_string(&outside_file).unwrap(),
                "needle must not be read"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn scanner_rejects_session_source_root_symlinks() {
        use std::os::unix::fs::symlink;

        let (temp, roots, config) = make_scan_fixture();
        let aliased_root = temp.path().join("claude-alias");
        symlink(&roots.claude_projects, &aliased_root).unwrap();
        let first = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
        )
        .unwrap();
        assert_eq!(first.diagnostics.cache_misses, 2);

        let aliased_roots = SessionRoots {
            claude_projects: aliased_root,
            codex_sessions: roots.codex_sessions.clone(),
            codex_history: roots.codex_history.clone(),
            omp_sessions: roots.omp_sessions.clone(),
            agy_root: roots.agy_root.clone(),
        };
        let second = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Claude,
            &aliased_roots,
            &config,
        )
        .unwrap();
        assert!(second.summaries.is_empty());
        assert_eq!(second.diagnostics.cache_hits, 0);
        assert!(second.diagnostics.degraded());
        assert_eq!(second.diagnostics.io_errors, 1);
        // An incomplete source scan preserves the previously valid cache entry.
        assert_eq!(SessionIndexCache::load(&config).entries.len(), 1);
    }

    #[test]
    fn missing_mapped_project_preserves_cache_and_marks_claude_incomplete() {
        let (temp, roots, config) = make_scan_fixture();
        scan_all_session_summaries_with_roots(None, SessionSourceFilter::Claude, &roots, &config)
            .unwrap();
        let before = fs::read(config.join("session_index.json")).unwrap();
        let mut filter = FilterConfig::default();
        filter.session_maintenance.enabled = false;
        filter
            .project_roots
            .push(crate::project_roots::ProjectRootMapping {
                project_dir: "missing-project".into(),
                target: temp.path().join("missing-volume/projects/missing-project"),
                trusted_root: temp.path().join("missing-volume/projects"),
                volume_uuid: "AF9C9871-18AE-40C9-8D18-624E415520C6".into(),
            });
        fs::write(
            config.join("config.toml"),
            toml::to_string(&filter).unwrap(),
        )
        .unwrap();
        let report = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
        )
        .unwrap();
        assert!(report.diagnostics.degraded());
        assert!(!report.completed_sources.contains(&SessionSource::Claude));
        assert_eq!(fs::read(config.join("session_index.json")).unwrap(), before);
    }

    #[cfg(unix)]
    #[test]
    fn mapped_query_uses_hot_cache_and_invalidates_changed_target() {
        use std::os::unix::fs::{symlink, MetadataExt};
        let (temp, roots, config) = make_scan_fixture();
        let base = temp.path().canonicalize().unwrap();
        let local = roots.claude_projects.canonicalize().unwrap();
        let mount = base.join("volume");
        let trusted = mount.join("projects");
        let target = trusted.join("project-valid");
        fs::create_dir_all(&trusted).unwrap();
        fs::rename(local.join("project-valid"), &target).unwrap();
        symlink(&target, local.join("project-valid")).unwrap();
        let mapped_roots = SessionRoots {
            claude_projects: local.clone(),
            codex_sessions: roots.codex_sessions,
            codex_history: roots.codex_history,
            omp_sessions: roots.omp_sessions,
            agy_root: roots.agy_root,
        };
        let mut filter = FilterConfig::default();
        filter.session_maintenance.enabled = false;
        filter
            .project_roots
            .push(crate::project_roots::ProjectRootMapping {
                project_dir: "project-valid".into(),
                target: target.clone(),
                trusted_root: trusted,
                volume_uuid: "AF9C9871-18AE-40C9-8D18-624E415520C6".into(),
            });
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("config.toml"),
            toml::to_string(&filter).unwrap(),
        )
        .unwrap();
        let volume = crate::project_roots::VolumeIdentity {
            mount_point: mount.clone(),
            volume_uuid: filter.project_roots[0].volume_uuid.clone(),
            device_id: fs::metadata(&mount).unwrap().dev(),
        };
        crate::project_roots::with_test_volume(volume, || {
            let cold = scan_all_session_summaries_with_roots(
                None,
                SessionSourceFilter::Claude,
                &mapped_roots,
                &config,
            )
            .unwrap();
            assert!(cold
                .summaries
                .iter()
                .any(|s| s.file_path.starts_with(&target)));
            let hot = scan_all_session_summaries_with_roots(
                None,
                SessionSourceFilter::Claude,
                &mapped_roots,
                &config,
            )
            .unwrap();
            assert_eq!(hot.diagnostics.cache_hits, 1);
            let new_trusted = mount.join("changed");
            fs::create_dir(&new_trusted).unwrap();
            let new_target = new_trusted.join("project-valid");
            fs::rename(&target, &new_target).unwrap();
            fs::remove_file(local.join("project-valid")).unwrap();
            symlink(&new_target, local.join("project-valid")).unwrap();
            filter.project_roots[0].target = new_target.clone();
            filter.project_roots[0].trusted_root = new_trusted;
            fs::write(
                config.join("config.toml"),
                toml::to_string(&filter).unwrap(),
            )
            .unwrap();
            let changed = scan_all_session_summaries_with_roots(
                None,
                SessionSourceFilter::Claude,
                &mapped_roots,
                &config,
            )
            .unwrap();
            assert_eq!(changed.diagnostics.cache_hits, 0);
            assert!(changed
                .summaries
                .iter()
                .any(|s| s.file_path.starts_with(new_target.clone())));
            let before = fs::read(config.join("session_index.json")).unwrap();
            let child = new_target.join("-nested");
            fs::create_dir(&child).unwrap();
            symlink(&child, local.join("-nested")).unwrap();
            filter
                .project_roots
                .push(crate::project_roots::ProjectRootMapping {
                    project_dir: "-nested".into(),
                    target: child,
                    trusted_root: new_target,
                    volume_uuid: filter.project_roots[0].volume_uuid.clone(),
                });
            fs::write(
                config.join("config.toml"),
                toml::to_string(&filter).unwrap(),
            )
            .unwrap();
            let rejected = scan_all_session_summaries_with_roots(
                None,
                SessionSourceFilter::Claude,
                &mapped_roots,
                &config,
            )
            .unwrap();
            assert!(rejected.diagnostics.degraded());
            assert!(!rejected.completed_sources.contains(&SessionSource::Claude));
            assert_eq!(fs::read(config.join("session_index.json")).unwrap(), before);
        });
    }

    #[test]
    fn scan_report_does_not_warn_for_missing_unused_source_root() {
        let temp = tempfile::tempdir().unwrap();
        let roots = SessionRoots {
            claude_projects: temp.path().join("missing-claude"),
            codex_sessions: temp.path().join("missing-codex"),
            codex_history: temp.path().join("missing-history.jsonl"),
            omp_sessions: temp.path().join("missing-omp"),
            agy_root: temp.path().join("missing-agy"),
        };
        let config = temp.path().join("config");
        let report = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
        )
        .unwrap();
        assert!(report.summaries.is_empty());
        assert_eq!(report.diagnostics.io_errors, 0);
        assert!(!report.diagnostics.degraded());
    }

    #[cfg(unix)]
    #[test]
    fn scanner_parses_non_utf8_filename_without_caching_or_reopening_lossy_path() {
        use std::os::unix::ffi::OsStringExt;

        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("claude/project");
        fs::create_dir_all(&project).unwrap();
        let filename = std::ffi::OsString::from_vec(b"bad-\xff.jsonl".to_vec());
        let file = project.join(&filename);
        let write_result = fs::write(
            &file,
            r#"{"type":"user","sessionId":"cc-nonutf8","cwd":"/tmp/demo","timestamp":"2026-08-02T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
        );
        if let Err(error) = write_result {
            // Darwin rejects malformed UTF-8 directory entries at the VFS
            // boundary; Linux/other Unix platforms exercise the full case.
            if error.raw_os_error() == Some(92) {
                return;
            }
            panic!("failed to create non-UTF-8 fixture: {error}");
        }
        let roots = SessionRoots {
            claude_projects: temp.path().join("claude"),
            codex_sessions: temp.path().join("missing-codex"),
            codex_history: temp.path().join("missing-history.jsonl"),
            omp_sessions: temp.path().join("missing-omp"),
            agy_root: temp.path().join("missing-agy"),
        };
        let config = temp.path().join("config");

        let report = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
        )
        .unwrap();
        assert_eq!(report.summaries.len(), 1);
        assert!(SessionIndexCache::load(&config).entries.is_empty());
    }

    #[test]
    fn source_filtered_scan_preserves_unselected_source_cache_entries() {
        let (_temp, roots, config) = make_scan_fixture();
        scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
            .unwrap();

        scan_all_session_summaries_with_roots(None, SessionSourceFilter::Claude, &roots, &config)
            .unwrap();

        let cache = SessionIndexCache::load(&config);
        assert!(cache.entries.values().any(|entry| entry.source == "codex"));
        assert!(cache.entries.values().any(|entry| entry.source == "omp"));
    }

    #[test]
    fn complete_claude_scan_prunes_only_missing_claude_entries() {
        let (_temp, roots, config) = make_scan_fixture();
        scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
            .unwrap();
        let removed = roots.claude_projects.join("project-valid/valid.jsonl");
        let removed_key = canonical_utf8_key(&removed).unwrap();
        fs::remove_file(&removed).unwrap();

        scan_all_session_summaries_with_roots(None, SessionSourceFilter::Claude, &roots, &config)
            .unwrap();

        let cache = SessionIndexCache::load(&config);
        assert!(!cache.entries.contains_key(&removed_key));
        assert!(cache.entries.values().any(|entry| entry.source == "codex"));
        assert!(cache.entries.values().any(|entry| entry.source == "omp"));
    }

    #[test]
    fn incomplete_selected_root_preserves_existing_source_entries() {
        let (temp, mut roots, config) = make_scan_fixture();
        scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
            .unwrap();
        let existing_claude = roots.claude_projects.join("project-valid/valid.jsonl");
        let existing_key = canonical_utf8_key(&existing_claude).unwrap();
        let missing_root = temp.path().join("missing-claude");
        roots.claude_projects = missing_root;

        let report = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
        )
        .unwrap();

        assert!(report.summaries.is_empty());
        let cache = SessionIndexCache::load(&config);
        assert!(cache.entries.contains_key(&existing_key));
    }

    #[test]
    fn regular_file_selected_root_preserves_existing_source_entries() {
        let (temp, mut roots, config) = make_scan_fixture();
        scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
            .unwrap();
        let existing_claude = roots.claude_projects.join("project-valid/valid.jsonl");
        let existing_key = canonical_utf8_key(&existing_claude).unwrap();
        let root_file = temp.path().join("claude-root-file");
        fs::write(&root_file, b"not a directory").unwrap();
        roots.claude_projects = root_file;

        scan_all_session_summaries_with_roots(None, SessionSourceFilter::Claude, &roots, &config)
            .unwrap();

        let cache = SessionIndexCache::load(&config);
        assert!(cache.entries.contains_key(&existing_key));
    }

    #[test]
    fn source_scan_tracker_retention_contains_only_complete_started_sources() {
        let mut tracker = SourceScanTracker::default();
        tracker.begin("claude");
        tracker.seen("claude", "claude-seen".to_string());
        tracker.begin("codex");
        tracker.seen("codex", "codex-seen".to_string());
        tracker.mark_incomplete("codex");

        let retention = tracker.retention();
        assert_eq!(
            retention.completed_sources,
            HashSet::from(["claude".to_string()])
        );
        assert_eq!(
            retention.seen_by_source.get("claude"),
            Some(&HashSet::from(["claude-seen".to_string()]))
        );
        assert_eq!(
            retention.seen_by_source.get("codex"),
            Some(&HashSet::from(["codex-seen".to_string()]))
        );
        assert!(!retention.seen_by_source.contains_key("omp"));
    }

    #[test]
    fn partial_claude_parse_removes_only_claude_entry_and_preserves_other_sources() {
        let (_temp, roots, config) = make_scan_fixture();
        scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
            .unwrap();
        let changed = roots.claude_projects.join("project-valid/valid.jsonl");
        fs::write(
            &changed,
            concat!(
                "{malformed claude line\\n",
                r#"{"type":"user","sessionId":"cc-1","cwd":"/tmp/demo","timestamp":"2026-08-02T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
                "\\n"
            ),
        )
        .unwrap();

        let partial = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
        )
        .unwrap();
        assert!(!partial.completed_sources.contains(&SessionSource::Claude));

        let cache = SessionIndexCache::load(&config);
        assert!(!cache
            .entries
            .contains_key(&changed.to_string_lossy().to_string()));
        assert!(cache.entries.values().any(|entry| entry.source == "codex"));
        assert!(cache.entries.values().any(|entry| entry.source == "omp"));
    }

    #[test]
    fn source_filtered_merge_preserves_unrelated_latest_cache_entry() {
        let (_temp, roots, config) = make_scan_fixture();
        scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
            .unwrap();
        let unrelated_key = "/tmp/unrelated-latest-cache-entry.jsonl".to_string();
        let mut cache = SessionIndexCache::load(&config);
        cache.entries.insert(
            unrelated_key.clone(),
            crate::session_cache::CachedEntry {
                file_size: 1,
                mtime_secs: 1,
                content_fingerprint: "latest".to_string(),
                source: "future".to_string(),
                session_id: "future-session".to_string(),
                title: "latest writer entry".to_string(),
                project_name: "future-project".to_string(),
                project_dir: "/tmp/future-project".to_string(),
                cwd: Some("/tmp/future-project".to_string()),
                message_count: 1,
                user_message_count: 1,
                assistant_message_count: 0,
                first_timestamp: None,
                last_activity: None,
                has_custom_title: false,
                first_prompt_title: None,
            },
        );
        cache.save_with_result(&config).unwrap();

        scan_all_session_summaries_with_roots(None, SessionSourceFilter::Claude, &roots, &config)
            .unwrap();

        assert!(SessionIndexCache::load(&config)
            .entries
            .contains_key(&unrelated_key));
    }

    #[test]
    fn scan_report_keeps_other_sources_when_claude_root_is_not_directory() {
        let (temp, mut roots, config) = make_scan_fixture();
        let claude_root_file = temp.path().join("claude-root-file");
        fs::write(&claude_root_file, b"not a directory").unwrap();
        roots.claude_projects = claude_root_file;

        let report =
            scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
                .unwrap();

        assert_eq!(report.summaries.len(), 2);
        assert_eq!(report.diagnostics.io_errors, 1);
        assert!(report.diagnostics.degraded());
        assert!(report
            .diagnostics
            .warnings
            .iter()
            .any(|warning| warning.source.as_deref() == Some("claude")
                && warning.operation == "metadata"));
    }

    #[test]
    fn legacy_scan_wrapper_keeps_summary_only_signature() {
        let _: fn(Option<&str>, SessionSourceFilter) -> Result<Vec<SessionSummary>> =
            scan_all_session_summaries;
    }

    #[test]
    fn scan_report_surfaces_corrupt_cache_but_keeps_sessions() {
        let (_temp, roots, config) = make_scan_fixture();
        fs::create_dir_all(&config).unwrap();
        fs::write(config.join("session_index.json"), b"not-json").unwrap();

        let report =
            scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
                .unwrap();
        assert_eq!(report.summaries.len(), 3);
        assert_eq!(report.diagnostics.cache_errors, 1);
        assert!(report.diagnostics.degraded());
    }

    #[test]
    fn scan_report_surfaces_cache_save_failure_without_losing_sessions() {
        let (_temp, roots, config) = make_scan_fixture();
        fs::create_dir_all(&config).unwrap();
        fs::create_dir(config.join("session_index.json")).unwrap();

        let report =
            scan_all_session_summaries_with_roots(None, SessionSourceFilter::All, &roots, &config)
                .unwrap();
        assert_eq!(report.summaries.len(), 3);
        assert!(report.diagnostics.cache_errors >= 1);
        assert!(report
            .diagnostics
            .warnings
            .iter()
            .any(|warning| warning.operation == "merge"));
    }

    #[test]
    fn claude_duplicate_session_files_count_filter_and_invalid_per_file() {
        let temp = tempfile::tempdir().unwrap();
        let filtered_dir = temp.path().join("claude/project-filtered");
        let invalid_dir = temp.path().join("claude/project-invalid");
        fs::create_dir_all(&filtered_dir).unwrap();
        fs::create_dir_all(&invalid_dir).unwrap();
        fs::write(
            filtered_dir.join("same.jsonl"),
            r#"{"type":"user","sessionId":"same","cwd":"/tmp/other","timestamp":"2026-08-02T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
        )
        .unwrap();
        fs::write(
            invalid_dir.join("same.jsonl"),
            r#"{"type":"user","sessionId":"same","cwd":"/tmp/wanted","timestamp":"2026-08-02T00:00:01Z","message":{"role":"user","content":""}}"#,
        )
        .unwrap();

        let roots = SessionRoots {
            claude_projects: temp.path().join("claude"),
            codex_sessions: temp.path().join("missing-codex"),
            codex_history: temp.path().join("missing-history.jsonl"),
            omp_sessions: temp.path().join("missing-omp"),
            agy_root: temp.path().join("missing-agy"),
        };
        let report = scan_all_session_summaries_with_roots(
            Some("wanted"),
            SessionSourceFilter::Claude,
            &roots,
            &temp.path().join("config"),
        )
        .unwrap();

        assert!(report.summaries.is_empty());
        assert_eq!(report.diagnostics.files_seen, 2);
        assert_eq!(report.diagnostics.files_parsed, 2);
        assert_eq!(report.diagnostics.files_skipped, 2);
    }

    #[test]
    fn stale_claude_recovery_request_does_not_finalize_current_state() {
        let temp = tempfile::tempdir().unwrap();
        let claude_root = temp.path().join("claude");
        let session_path = claude_root.join("project/session-stale.jsonl");
        fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        fs::write(
            &session_path,
            "{\"type\":\"user\",\"sessionId\":\"session-stale\",\"cwd\":\"/workspace/project\",\"timestamp\":\"2026-08-08T12:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"restore\"}}\n{\"type\":\"assistant\",\"sessionId\":\"session-stale\",\"timestamp\":\"2026-08-08T12:00:01Z\",\"message\":{\"role\":\"assistant\",\"content\":\"ok\"}}\n",
        )
        .unwrap();

        let config_dir = temp.path().join("config");
        let store = StateStore::from_config_dir(&config_dir);
        let identity = SessionIdentity {
            source: SessionSource::Claude,
            session_id: "session-stale".to_string(),
        };
        let current_fingerprint = fingerprint_file(&session_path).unwrap().digest;
        let current = MaintenanceEntry {
            identity: identity.clone(),
            original_relative_path: PathBuf::from("project/session-stale.jsonl"),
            project_name: "project".to_string(),
            fingerprint: current_fingerprint.clone(),
            lifecycle: LifecycleState::Recycled,
            classifier_version: CLASSIFIER_VERSION,
            score: 100,
            reason_codes: Vec::new(),
            hidden_since: None,
            recycled_at: None,
            purged_at: None,
            keep: false,
            explicit_test: false,
        };
        store
            .update(|state| {
                state
                    .entries
                    .insert(identity_key(&identity), current.clone());
                Ok(())
            })
            .unwrap();

        let roots = MaintenanceRoots {
            claude: claude_root,
            codex: temp.path().join("codex"),
            omp: temp.path().join("omp"),
            recycle: temp.path().join("recycle"),
        };
        let mut stale_request = current.clone();
        stale_request.fingerprint = "stale-request-fingerprint".to_string();

        assert!(finalize_claude_local_recovery(&store, &roots, &stale_request).is_err());
        let after = store.load().unwrap();
        let saved = after
            .entries
            .get(&identity_key(&identity))
            .expect("current entry must remain");
        assert_eq!(saved.lifecycle, LifecycleState::Recycled);
        assert_eq!(saved.fingerprint, current_fingerprint);
    }

    #[test]
    fn cache_mtime_failure_is_not_replaced_with_zero() {
        use std::time::{Duration, SystemTime};

        assert!(cache_mtime_from_modified(Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "metadata unavailable",
        )))
        .is_none());
        assert!(
            cache_mtime_from_modified(Ok(SystemTime::UNIX_EPOCH - Duration::from_secs(1)))
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn scan_report_records_unreadable_nested_directory_and_continues() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("claude");
        let visible = root.join("visible");
        let protected = root.join("protected");
        fs::create_dir_all(&visible).unwrap();
        fs::create_dir_all(&protected).unwrap();
        fs::write(
            visible.join("valid.jsonl"),
            r#"{"type":"user","sessionId":"cc-visible","cwd":"/tmp/demo","timestamp":"2026-08-02T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
        )
        .unwrap();
        let original_mode = fs::metadata(&protected).unwrap().permissions().mode();
        fs::set_permissions(&protected, fs::Permissions::from_mode(0o000)).unwrap();

        // Root-owned test processes can still read mode-000 directories. In that
        // environment this fixture cannot produce a stable permission failure.
        let permission_is_effective = fs::read_dir(&protected).is_err();
        if !permission_is_effective {
            fs::set_permissions(&protected, fs::Permissions::from_mode(original_mode)).unwrap();
            return;
        }

        let roots = SessionRoots {
            claude_projects: root,
            codex_sessions: temp.path().join("codex"),
            codex_history: temp.path().join("history.jsonl"),
            omp_sessions: temp.path().join("omp"),
            agy_root: temp.path().join("agy"),
        };
        let config = temp.path().join("config");
        let report = scan_all_session_summaries_with_roots(
            None,
            SessionSourceFilter::Claude,
            &roots,
            &config,
        )
        .unwrap();
        fs::set_permissions(&protected, fs::Permissions::from_mode(original_mode)).unwrap();

        assert_eq!(report.summaries.len(), 1);
        assert!(report.diagnostics.io_errors >= 1);
    }
}
