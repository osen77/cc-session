//! Stable domain types shared by session scanning, cache, and maintenance.

use crate::agy::{AgyDbSummary, AgySession};
use crate::codex::CodexSession;
use crate::omp::OmpSession;
use crate::parser::ConversationSession;
use crate::tr;
use anyhow::Result;
use std::fs;
use std::path::{Path, PathBuf};

/// Identifies the system that produced a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionSource {
    /// Claude Code session.
    Claude,
    /// Codex session.
    Codex,
    /// Oh My Pi session.
    Omp,
    /// Google Antigravity CLI (`agy`) session.
    Agy,
}

/// Operations supported by a session source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceCapabilities {
    /// Whether the session can be opened in its source application.
    pub can_open: bool,
    /// Whether the session can be renamed.
    pub can_rename: bool,
    /// Whether the session can be deleted.
    pub can_delete: bool,
    /// Whether the session participates in synchronization.
    pub participates_in_sync: bool,
}

impl SessionSource {
    /// Returns the stable lowercase source identifier.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Omp => "omp",
            Self::Agy => "agy",
        }
    }

    /// Returns the short display label used by session listings.
    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "CC",
            Self::Codex => "CX",
            Self::Omp => "OM",
            Self::Agy => "AG",
        }
    }

    /// Returns the operations supported by this source.
    pub fn capabilities(self) -> SourceCapabilities {
        match self {
            Self::Claude => SourceCapabilities {
                can_open: true,
                can_rename: true,
                can_delete: true,
                participates_in_sync: true,
            },
            Self::Codex => SourceCapabilities {
                can_open: false,
                can_rename: false,
                can_delete: false,
                participates_in_sync: false,
            },
            Self::Omp => SourceCapabilities {
                can_open: true,
                can_rename: false,
                can_delete: false,
                participates_in_sync: false,
            },
            Self::Agy => SourceCapabilities {
                can_open: true,
                can_rename: false,
                can_delete: false,
                participates_in_sync: false,
            },
        }
    }
}

impl TryFrom<&str> for SessionSource {
    type Error = anyhow::Error;

    fn try_from(value: &str) -> Result<Self> {
        match value {
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "omp" => Ok(Self::Omp),
            "agy" => Ok(Self::Agy),
            other => anyhow::bail!("Unknown session source: {other}"),
        }
    }
}

/// Stable identity for a session, including its producing source.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct SessionIdentity {
    /// Source that produced the session.
    pub source: SessionSource,
    /// Source-local session identifier.
    pub session_id: String,
}

/// Filter selecting one or all session sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionSourceFilter {
    /// Include sessions from every supported source.
    All,
    /// Include only Claude Code sessions.
    Claude,
    /// Include only Codex sessions.
    Codex,
    /// Include only Oh My Pi sessions.
    Omp,
    /// Include only Google Antigravity CLI (`agy`) sessions.
    Agy,
}

impl SessionSourceFilter {
    pub(crate) fn includes(self, source: SessionSource) -> bool {
        matches!(
            (self, source),
            (Self::All, _)
                | (Self::Claude, SessionSource::Claude)
                | (Self::Codex, SessionSource::Codex)
                | (Self::Omp, SessionSource::Omp)
                | (Self::Agy, SessionSource::Agy)
        )
    }

    pub(crate) fn includes_claude(self) -> bool {
        matches!(self, Self::All | Self::Claude)
    }

    pub(crate) fn includes_codex(self) -> bool {
        matches!(self, Self::All | Self::Codex)
    }

    pub(crate) fn includes_omp(self) -> bool {
        matches!(self, Self::All | Self::Omp)
    }

    pub(crate) fn includes_agy(self) -> bool {
        matches!(self, Self::All | Self::Agy)
    }

    /// Whether this filter selects any source backed by `session_index.json`.
    pub(crate) fn uses_index_cache(self) -> bool {
        self.includes_claude() || self.includes_codex() || self.includes_omp()
    }
}

/// Project summary for listing.
#[derive(Debug, Clone)]
pub struct ProjectSummary {
    /// Display name of the project.
    pub name: String,
    /// Filesystem directory containing the project's sessions.
    pub dir_path: PathBuf,
    /// Number of sessions found for the project.
    pub session_count: usize,
    /// Timestamp of the most recent session activity, if available.
    pub last_activity: Option<String>,
}

/// Session summary for listing and operations.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SessionSummary {
    /// Stable source identifier retained for cache and JSON compatibility.
    pub source: String,
    /// Source-local session identifier.
    pub session_id: String,
    /// User-visible session title.
    pub title: String,
    /// Name of the project associated with the session.
    pub project_name: String,
    /// Filesystem directory associated with the project.
    ///
    /// For Claude this is the encoded `~/.claude/projects/<encoded>` storage
    /// directory, not the directory the session ran in. Use [`SessionSummary::cwd`]
    /// when the real working directory matters.
    pub project_dir: PathBuf,
    /// Real working directory the session ran in, when the source records one.
    pub cwd: Option<String>,
    /// Filesystem path of the source session file.
    pub file_path: PathBuf,
    /// Total number of user and assistant turns.
    pub message_count: usize,
    /// Number of user turns in the session.
    pub user_message_count: usize,
    /// Number of assistant turns in the session.
    pub assistant_message_count: usize,
    /// Timestamp of the first recorded message, if available.
    pub first_timestamp: Option<String>,
    /// Timestamp of the most recent activity, if available.
    pub last_activity: Option<String>,
    /// Size of the source session file in bytes.
    pub file_size: u64,
    /// Whether a user-created custom title protects this session from title replacement.
    pub has_custom_title: bool,
    /// First real user prompt, set only when `title` came from Claude Code's AI-generated
    /// title. Classification and validity checks keep using the prompt so maintenance
    /// heuristics (probe words, repeated-prompt bursts) are unaffected by display titles.
    pub first_prompt_title: Option<String>,
}

impl SessionSummary {
    /// Create a SessionSummary from a ConversationSession.
    /// Message counts use "turn" granularity: consecutive assistant entries
    /// between two user messages count as one assistant turn.
    pub fn from_session(
        session: &ConversationSession,
        project_name: &str,
        project_dir: &Path,
    ) -> Self {
        let file_size = fs::metadata(&session.file_path)
            .map(|m| m.len())
            .unwrap_or(0);

        let mut user_count = 0;
        let mut assistant_count = 0;
        let mut in_assistant_turn = false;

        for entry in &session.entries {
            match entry.entry_type.as_str() {
                "user" => {
                    if ConversationSession::is_tool_result_entry(entry) {
                        continue;
                    }
                    user_count += 1;
                    in_assistant_turn = false;
                }
                "assistant" => {
                    if !in_assistant_turn {
                        assistant_count += 1;
                        in_assistant_turn = true;
                    }
                }
                _ => {}
            }
        }

        // Display title follows Claude Code (custom > ai-title > first prompt); when the
        // ai-title wins, keep the prompt so maintenance keeps its pre-ai-title inputs.
        let prompt_title = || {
            session
                .prompt_title()
                .unwrap_or_else(|| "(No title)".to_string())
        };
        let (title, first_prompt_title) = match (session.custom_title(), session.ai_title()) {
            (Some(custom), _) => (custom, None),
            (None, Some(ai)) => (ai, Some(prompt_title())),
            (None, None) => (prompt_title(), None),
        };

        SessionSummary {
            source: SessionSource::Claude.as_str().to_string(),
            session_id: session.session_id.clone(),
            title,
            project_name: project_name.to_string(),
            project_dir: project_dir.to_path_buf(),
            cwd: session.cwd().map(str::to_string),
            file_path: PathBuf::from(&session.file_path),
            message_count: user_count + assistant_count,
            user_message_count: user_count,
            assistant_message_count: assistant_count,
            first_timestamp: session.first_timestamp(),
            last_activity: session.latest_timestamp(),
            file_size,
            has_custom_title: session.has_custom_title(),
            first_prompt_title,
        }
    }

    /// Return whether this summary contains a usable conversation and title.
    ///
    /// This semantic check is shared by active filesystem scans and recycled-file
    /// queries so parseable metadata-only or title-less sessions are never exposed.
    pub(crate) fn is_valid(&self) -> bool {
        let title = self.classification_title();
        self.message_count > 0 && !title.trim().is_empty() && title != "(No title)"
    }

    /// Title used by maintenance heuristics and validity checks.
    ///
    /// This is the pre-AI-title semantics (custom title, else first real prompt), so
    /// switching the display title to Claude Code's `ai-title` never changes which
    /// sessions are hidden or classified as throwaway.
    pub(crate) fn classification_title(&self) -> &str {
        self.first_prompt_title.as_deref().unwrap_or(&self.title)
    }

    /// Get a truncated title for display (Unicode-safe).
    pub fn display_title(&self, max_chars: usize) -> String {
        let title = self.title.replace('\n', " ");
        let chars: Vec<char> = title.chars().collect();

        if chars.len() > max_chars {
            let truncated: String = chars[..max_chars - 3].iter().collect();
            format!("{}...", truncated)
        } else {
            title
        }
    }

    /// Format relative time for display.
    pub fn relative_time(&self) -> String {
        self.last_activity
            .as_ref()
            .map(|ts| format_relative_time(ts))
            .unwrap_or_else(|| tr!("未知", "Unknown"))
    }

    pub(crate) fn source_kind(&self) -> Result<SessionSource> {
        SessionSource::try_from(self.source.as_str())
    }

    pub(crate) fn identity(&self) -> Result<SessionIdentity> {
        Ok(SessionIdentity {
            source: self.source_kind()?,
            session_id: self.session_id.clone(),
        })
    }

    /// Create a SessionSummary from a Codex session.
    pub fn from_codex_session(session: &CodexSession, project_name: &str, title: String) -> Self {
        let file_size = fs::metadata(&session.file_path)
            .map(|m| m.len())
            .unwrap_or(0);
        let messages = session.display_messages(false);
        let user_count = messages.iter().filter(|m| m.role == "user").count();
        let assistant_count = messages.iter().filter(|m| m.role == "assistant").count();

        SessionSummary {
            source: SessionSource::Codex.as_str().to_string(),
            session_id: session.session_id.clone(),
            title,
            project_name: project_name.to_string(),
            project_dir: session
                .cwd
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    session
                        .file_path
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_default()
                }),
            cwd: session.cwd.clone(),
            file_path: session.file_path.clone(),
            message_count: user_count + assistant_count,
            user_message_count: user_count,
            assistant_message_count: assistant_count,
            first_timestamp: session.first_timestamp(),
            last_activity: session.latest_timestamp(),
            file_size,
            has_custom_title: false,
            first_prompt_title: None,
        }
    }

    /// Create a SessionSummary from an OMP session.
    pub fn from_omp_session(session: &OmpSession, project_name: &str) -> Self {
        let file_size = fs::metadata(&session.file_path)
            .map(|m| m.len())
            .unwrap_or(0);
        let messages = session.display_messages();
        let user_count = messages.iter().filter(|m| m.role == "user").count();
        let assistant_count = messages.iter().filter(|m| m.role == "assistant").count();
        let title = session.title_from_messages(&messages);

        SessionSummary {
            source: SessionSource::Omp.as_str().to_string(),
            session_id: session.session_id.clone(),
            title,
            project_name: project_name.to_string(),
            project_dir: session
                .cwd
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    session
                        .file_path
                        .parent()
                        .and_then(|p| p.parent())
                        .map(Path::to_path_buf)
                        .unwrap_or_default()
                }),
            cwd: session.cwd.clone(),
            file_path: session.file_path.clone(),
            message_count: user_count + assistant_count,
            user_message_count: user_count,
            assistant_message_count: assistant_count,
            first_timestamp: session.first_timestamp(),
            last_activity: session.latest_timestamp(),
            file_size,
            has_custom_title: false,
            first_prompt_title: None,
        }
    }

    /// Create a SessionSummary from an `agy` transcript, optionally enriched with SQLite metadata.
    pub fn from_agy_session(
        session: &AgySession,
        show_path: PathBuf,
        db: Option<&AgyDbSummary>,
    ) -> Self {
        let file_size = fs::metadata(&show_path).map(|m| m.len()).unwrap_or(0);
        let messages = session.display_messages();
        let user_count = messages.iter().filter(|m| m.role == "user").count();
        let assistant_count = messages.iter().filter(|m| m.role == "assistant").count();
        let title = session.title_from_messages(
            &messages,
            db.map(|d| d.title.as_str()),
            db.map(|d| d.preview.as_str()),
        );
        let cwd = db
            .and_then(|d| d.cwd.clone())
            .or_else(|| session.cwd.clone());
        let project_name = db
            .map(|d| d.project_name.clone())
            .or_else(|| session.project_name().map(str::to_string))
            .unwrap_or_else(|| "agy".to_string());
        let project_dir = cwd.as_deref().map(PathBuf::from).unwrap_or_default();
        let last_activity = match (
            db.and_then(|d| d.last_modified_time.clone()),
            session.latest_timestamp(),
        ) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, b) => b,
        };
        let first_timestamp = session
            .first_timestamp()
            .or_else(|| db.and_then(|d| d.last_user_input_time.clone()))
            .or_else(|| last_activity.clone());

        SessionSummary {
            source: SessionSource::Agy.as_str().to_string(),
            session_id: session.session_id.clone(),
            title,
            project_name,
            project_dir,
            cwd,
            file_path: show_path,
            message_count: user_count + assistant_count,
            user_message_count: user_count,
            assistant_message_count: assistant_count,
            first_timestamp,
            last_activity,
            file_size,
            has_custom_title: false,
            first_prompt_title: None,
        }
    }

    /// Create a SessionSummary from an `agy` SQLite metadata row when no transcript file exists.
    pub fn from_agy_db_only(db: &AgyDbSummary, db_path: &Path) -> Self {
        let title = if !db.title.is_empty() {
            db.title.clone()
        } else if !db.preview.is_empty() {
            db.preview.clone()
        } else {
            "(No title)".to_string()
        };
        let has_content = !db.preview.is_empty() || !db.title.is_empty();
        let (user_count, message_count) = if has_content && db.parent_conversation_id.is_empty() {
            (1, db.step_count.max(1))
        } else {
            (0, 0)
        };
        let assistant_count = message_count.saturating_sub(user_count);
        let project_dir = db.cwd.as_deref().map(PathBuf::from).unwrap_or_default();
        let first_timestamp = db
            .last_user_input_time
            .clone()
            .or_else(|| db.last_modified_time.clone());

        SessionSummary {
            source: SessionSource::Agy.as_str().to_string(),
            session_id: db.conversation_id.clone(),
            title,
            project_name: db.project_name.clone(),
            project_dir,
            cwd: db.cwd.clone(),
            file_path: db_path.to_path_buf(),
            message_count,
            user_message_count: user_count,
            assistant_message_count: assistant_count,
            first_timestamp,
            last_activity: db.last_modified_time.clone(),
            file_size: 0,
            has_custom_title: false,
            first_prompt_title: None,
        }
    }
}

/// Format a timestamp as relative time (e.g., "Today", "Yesterday", "3 days ago").
pub(crate) fn format_relative_time(timestamp: &str) -> String {
    use chrono::{DateTime, Utc};

    if let Ok(dt) = DateTime::parse_from_rfc3339(timestamp) {
        let now = Utc::now();
        let dt_utc = dt.with_timezone(&Utc);
        let duration = now.signed_duration_since(dt_utc);

        let days = duration.num_days();
        let hours = duration.num_hours();
        let minutes = duration.num_minutes();

        if days == 0 {
            if hours == 0 {
                if minutes <= 1 {
                    tr!("刚刚", "Just now")
                } else {
                    tr!("{} 分钟前", "{} min ago", minutes)
                }
            } else if hours == 1 {
                tr!("1 小时前", "1 hour ago")
            } else {
                tr!("{} 小时前", "{} hours ago", hours)
            }
        } else if days == 1 {
            tr!("昨天", "Yesterday")
        } else if days < 7 {
            tr!("{} 天前", "{} days ago", days)
        } else if days < 30 {
            let weeks = days / 7;
            if weeks == 1 {
                tr!("1 周前", "1 week ago")
            } else {
                tr!("{} 周前", "{} weeks ago", weeks)
            }
        } else {
            let months = days / 30;
            if months == 1 {
                tr!("1 个月前", "1 month ago")
            } else {
                tr!("{} 个月前", "{} months ago", months)
            }
        }
    } else {
        tr!("未知", "Unknown")
    }
}

/// Extract a Claude session ID from a JSONL filename without depending on project layout.
pub(crate) fn claude_session_id_from_path(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    Some(name.strip_suffix(".jsonl")?.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_session_preserves_custom_title_protection_signal() {
        let user_entry: crate::parser::ConversationEntry = serde_json::from_str(
            r#"{"type":"user","message":{"role":"user","content":"hello"},"sessionId":"s1"}"#,
        )
        .unwrap();
        let custom_title_entry: crate::parser::ConversationEntry = serde_json::from_str(
            r#"{"type":"custom-title","customTitle":"renamed","sessionId":"s1"}"#,
        )
        .unwrap();

        let plain = ConversationSession {
            session_id: "s1".to_string(),
            entries: vec![user_entry.clone()],
            file_path: "s1.jsonl".to_string(),
        };
        let renamed = ConversationSession {
            session_id: "s1".to_string(),
            entries: vec![user_entry, custom_title_entry],
            file_path: "s1.jsonl".to_string(),
        };

        assert!(!SessionSummary::from_session(&plain, "project", Path::new(".")).has_custom_title);
        assert!(SessionSummary::from_session(&renamed, "project", Path::new(".")).has_custom_title);
    }

    #[test]
    fn from_session_displays_ai_title_but_classifies_on_first_prompt() {
        let parse = |line: &str| -> crate::parser::ConversationEntry {
            serde_json::from_str(line).unwrap()
        };
        let user =
            parse(r#"{"type":"user","message":{"role":"user","content":"ok"},"sessionId":"s1"}"#);
        let ai = parse(r#"{"type":"ai-title","aiTitle":"Quick check-in","sessionId":"s1"}"#);
        let custom = parse(r#"{"type":"custom-title","customTitle":"renamed","sessionId":"s1"}"#);
        let summary = |entries: Vec<crate::parser::ConversationEntry>| {
            SessionSummary::from_session(
                &ConversationSession {
                    session_id: "s1".to_string(),
                    entries,
                    file_path: "s1.jsonl".to_string(),
                },
                "project",
                Path::new("."),
            )
        };

        let ai_titled = summary(vec![user.clone(), ai.clone()]);
        assert_eq!(ai_titled.title, "Quick check-in");
        assert_eq!(ai_titled.classification_title(), "ok");

        let renamed = summary(vec![user.clone(), ai.clone(), custom]);
        assert_eq!(renamed.title, "renamed");
        assert_eq!(renamed.first_prompt_title, None);
        assert_eq!(renamed.classification_title(), "renamed");

        let plain = summary(vec![user]);
        assert_eq!(plain.title, "ok");
        assert_eq!(plain.first_prompt_title, None);

        // An ai-title alone must not make a prompt-less session visible.
        let ai_only = summary(vec![ai]);
        assert_eq!(ai_only.title, "Quick check-in");
        assert_eq!(ai_only.classification_title(), "(No title)");
    }

    #[test]
    fn claude_session_id_from_path_preserves_file_stem_exactly() {
        assert_eq!(
            claude_session_id_from_path(Path::new("encoded/project/session-abc.jsonl")),
            Some("session-abc".to_string())
        );
        assert_eq!(
            claude_session_id_from_path(Path::new(
                "project/550e8400-e29b-41d4-a716-446655440000.jsonl"
            )),
            Some("550e8400-e29b-41d4-a716-446655440000".to_string())
        );
        assert_eq!(
            claude_session_id_from_path(Path::new("project/abc.txt")),
            None
        );
    }

    #[test]
    fn is_valid_requires_messages_and_a_real_title() {
        let mut summary = SessionSummary {
            source: "claude".to_string(),
            session_id: "s1".to_string(),
            title: "A real title".to_string(),
            project_name: "project".to_string(),
            project_dir: PathBuf::from("."),
            cwd: None,
            file_path: PathBuf::from("s1.jsonl"),
            message_count: 1,
            user_message_count: 1,
            assistant_message_count: 0,
            first_timestamp: None,
            last_activity: None,
            file_size: 1,
            has_custom_title: false,
            first_prompt_title: None,
        };
        assert!(summary.is_valid());

        summary.message_count = 0;
        assert!(!summary.is_valid());
        summary.message_count = 1;
        summary.title = "(No title)".to_string();
        assert!(!summary.is_valid());
        summary.title.clear();
        assert!(!summary.is_valid());
    }
}
