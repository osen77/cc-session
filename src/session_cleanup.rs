//! Which sessions `ccs session clean` offers, and why.
//!
//! Pure rules only: the handler gathers the facts and carries out the choice.

use crate::tr;
use chrono::{DateTime, Duration, Utc};
use std::collections::BTreeMap;

/// Sessions touched within this window may still be running.
const RECENT_HOURS: i64 = 24;
/// Longest script run that still counts as short, in conversation records. Records
/// include tool calls: one prompt can stand for hours of agent work.
pub(crate) const SHORT_SCRIPT_RECORDS: usize = 6;
/// A project with at most this many sessions counts as small.
const SMALL_PROJECT_SESSIONS: usize = 2;
/// Up to this many user messages a conversation counts as a quick try.
const QUICK_TRY_USER_MESSAGES: usize = 2;

/// Everything the rules look at for one session.
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionFacts {
    pub user_messages: usize,
    pub assistant_messages: usize,
    /// User and assistant records of the file, counted at least up to
    /// [`SHORT_SCRIPT_RECORDS`] + 1.
    pub records: usize,
    /// How the session was started, as Claude Code recorded it (`cli`, `sdk-cli`, …).
    pub entrypoint: Option<String>,
    pub temporary_cwd: bool,
    /// The working directory is known to be gone, not merely unmounted.
    pub cwd_missing: bool,
    /// Sessions in the same project, this one included.
    pub project_sessions: usize,
    /// Latest sign of life: last message or file change.
    pub last_active: Option<DateTime<Utc>>,
    pub custom_title: bool,
    pub keep: bool,
    /// The session this command runs in.
    pub current: bool,
    /// The recycle store already holds a session with this ID.
    pub recycled: bool,
    /// Several files claim this session ID.
    pub duplicate: bool,
}

/// Why a session is never offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Protection {
    Current,
    Keep,
    CustomTitle,
    Recent,
    Recycled,
    Duplicate,
}

impl Protection {
    pub(crate) fn text(self) -> String {
        match self {
            Self::Current => tr!("当前会话", "current session"),
            Self::Keep => tr!("已标记保留", "marked as kept"),
            Self::CustomTitle => tr!("有自定义标题", "custom title"),
            Self::Recent => tr!("24 小时内有活动", "active in the last 24 hours"),
            Self::Recycled => tr!(
                "回收区已有同 ID 会话",
                "same ID already in the recycle store"
            ),
            Self::Duplicate => tr!("多个文件使用同一 ID", "several files share the ID"),
        }
    }
}

/// Reason a session is offered. Declaration order is priority and display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CleanupCategory {
    /// The user named the session, whatever the rules say about it.
    Named,
    Empty,
    TemporaryCwd,
    ScriptShort,
    ScriptLong,
    TemporaryLong,
    MissingProject,
    SmallProject,
}

impl CleanupCategory {
    /// Shown to the user, in the interface language.
    pub(crate) fn text(self) -> String {
        match self {
            Self::Named => tr!("指定的会话", "Named sessions"),
            Self::Empty => tr!("空会话", "Empty sessions"),
            Self::TemporaryCwd => tr!("临时目录", "Temporary directories"),
            Self::ScriptShort => tr!("脚本调用", "Script runs"),
            Self::ScriptLong => tr!("较长的脚本调用", "Longer script runs"),
            Self::TemporaryLong => tr!(
                "临时目录里的较长对话",
                "Longer conversations in temporary directories"
            ),
            Self::MissingProject => tr!("项目目录已不存在", "Project directory is gone"),
            Self::SmallProject => tr!("零散小项目", "Small scattered projects"),
        }
    }

    /// `label` in the JSON output, the same in every language.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Named => "指定的会话",
            Self::Empty => "空会话",
            Self::TemporaryCwd => "临时目录",
            Self::ScriptShort => "脚本调用",
            Self::ScriptLong => "较长的脚本调用",
            Self::TemporaryLong => "临时目录里的较长对话",
            Self::MissingProject => "项目目录已不存在",
            Self::SmallProject => "零散小项目",
        }
    }

    /// Whether the category is ticked, and cleaned by `--yes`, without a further choice.
    pub(crate) fn selected_by_default(self) -> bool {
        matches!(
            self,
            Self::Named | Self::Empty | Self::TemporaryCwd | Self::ScriptShort
        )
    }
}

/// Return why a session must be left alone, if anything protects it.
pub(crate) fn protection(facts: &SessionFacts, now: DateTime<Utc>) -> Option<Protection> {
    // An unknown time is no proof of inactivity.
    let recent = facts
        .last_active
        .is_none_or(|time| now.signed_duration_since(time) < Duration::hours(RECENT_HOURS));
    [
        (facts.current, Protection::Current),
        (facts.keep, Protection::Keep),
        (facts.custom_title, Protection::CustomTitle),
        (recent, Protection::Recent),
        (facts.recycled, Protection::Recycled),
        (facts.duplicate, Protection::Duplicate),
    ]
    .into_iter()
    .find_map(|(applies, protection)| applies.then_some(protection))
}

/// Return the single category a session falls into, ignoring protection.
pub(crate) fn categorize(facts: &SessionFacts) -> Option<CleanupCategory> {
    let script = facts
        .entrypoint
        .as_deref()
        .is_some_and(|entrypoint| entrypoint.starts_with("sdk"));
    let small_project = facts.project_sessions <= SMALL_PROJECT_SESSIONS;
    if facts.user_messages == 0 && facts.assistant_messages == 0 {
        Some(CleanupCategory::Empty)
    } else if facts.temporary_cwd && facts.user_messages <= QUICK_TRY_USER_MESSAGES {
        Some(CleanupCategory::TemporaryCwd)
    } else if script && facts.records <= SHORT_SCRIPT_RECORDS {
        Some(CleanupCategory::ScriptShort)
    } else if script {
        Some(CleanupCategory::ScriptLong)
    } else if facts.temporary_cwd {
        Some(CleanupCategory::TemporaryLong)
    } else if facts.cwd_missing && small_project {
        Some(CleanupCategory::MissingProject)
    } else if small_project && facts.user_messages <= QUICK_TRY_USER_MESSAGES {
        Some(CleanupCategory::SmallProject)
    } else {
        None
    }
}

/// What grouping needs to know about one offered session.
#[derive(Debug, Clone)]
pub(crate) struct Offered {
    pub category: CleanupCategory,
    pub project: String,
    pub bytes: u64,
    pub last_active: Option<DateTime<Utc>>,
    pub first_prompt: Option<String>,
}

/// Sessions of one project offered for the same reason.
#[derive(Debug, Clone)]
pub(crate) struct CleanupGroup {
    pub category: CleanupCategory,
    pub project: String,
    pub bytes: u64,
    pub last_active: Option<DateTime<Utc>>,
    /// First prompt of the most recent session that has one.
    pub sample: Option<String>,
    /// Positions of the sessions in the grouped slice.
    pub members: Vec<usize>,
}

/// Group sessions by category, then project; larger groups first within a category.
pub(crate) fn group(offered: &[Offered]) -> Vec<CleanupGroup> {
    let mut by_key: BTreeMap<(CleanupCategory, &str), Vec<usize>> = BTreeMap::new();
    for (index, session) in offered.iter().enumerate() {
        by_key
            .entry((session.category, &session.project))
            .or_default()
            .push(index);
    }
    let mut groups: Vec<CleanupGroup> = by_key
        .into_iter()
        .map(|((category, project), mut members)| {
            members.sort_by_key(|index| std::cmp::Reverse(offered[*index].last_active));
            CleanupGroup {
                category,
                project: project.to_string(),
                bytes: members.iter().map(|index| offered[*index].bytes).sum(),
                last_active: members
                    .first()
                    .and_then(|index| offered[*index].last_active),
                sample: members
                    .iter()
                    .find_map(|index| offered[*index].first_prompt.clone()),
                members,
            }
        })
        .collect();
    groups.sort_by_key(|group| (group.category, std::cmp::Reverse(group.members.len())));
    groups
}

/// Human-readable size.
pub(crate) fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        "2026-08-20T12:00:00Z".parse().unwrap()
    }

    /// An ordinary, unprotected conversation in a busy project.
    fn facts() -> SessionFacts {
        SessionFacts {
            user_messages: 5,
            assistant_messages: 5,
            records: 40,
            entrypoint: Some("cli".to_string()),
            project_sessions: 10,
            last_active: Some(now() - Duration::days(3)),
            ..SessionFacts::default()
        }
    }

    #[test]
    fn every_protection_applies_on_its_own() {
        assert_eq!(protection(&facts(), now()), None);
        type Change = fn(&mut SessionFacts);
        let cases: [(Change, Protection); 6] = [
            (|f| f.current = true, Protection::Current),
            (|f| f.keep = true, Protection::Keep),
            (|f| f.custom_title = true, Protection::CustomTitle),
            (
                |f| f.last_active = Some(now() - Duration::hours(23)),
                Protection::Recent,
            ),
            (|f| f.recycled = true, Protection::Recycled),
            (|f| f.duplicate = true, Protection::Duplicate),
        ];
        for (change, expected) in cases {
            let mut facts = facts();
            change(&mut facts);
            assert_eq!(protection(&facts, now()), Some(expected));
        }
    }

    #[test]
    fn unknown_or_future_activity_is_protected_and_a_full_day_is_not() {
        let mut facts = facts();
        facts.last_active = None;
        assert_eq!(protection(&facts, now()), Some(Protection::Recent));
        facts.last_active = Some(now() + Duration::hours(1));
        assert_eq!(protection(&facts, now()), Some(Protection::Recent));
        facts.last_active = Some(now() - Duration::hours(24));
        assert_eq!(protection(&facts, now()), None);
    }

    #[test]
    fn categories_follow_priority() {
        assert_eq!(categorize(&facts()), None);

        // Matches every rule; each step removes the strongest one.
        let mut facts = SessionFacts {
            records: 0,
            entrypoint: Some("sdk-ts".to_string()),
            temporary_cwd: true,
            cwd_missing: true,
            project_sessions: 1,
            ..SessionFacts::default()
        };
        assert_eq!(categorize(&facts), Some(CleanupCategory::Empty));
        facts.user_messages = 1;
        assert_eq!(categorize(&facts), Some(CleanupCategory::TemporaryCwd));
        facts.temporary_cwd = false;
        facts.records = SHORT_SCRIPT_RECORDS;
        assert_eq!(categorize(&facts), Some(CleanupCategory::ScriptShort));
        facts.records += 1;
        assert_eq!(categorize(&facts), Some(CleanupCategory::ScriptLong));
        facts.entrypoint = None;
        assert_eq!(categorize(&facts), Some(CleanupCategory::MissingProject));
        facts.cwd_missing = false;
        assert_eq!(categorize(&facts), Some(CleanupCategory::SmallProject));
        facts.user_messages = 3;
        assert_eq!(categorize(&facts), None);
    }

    #[test]
    fn a_real_conversation_in_a_temporary_directory_is_offered_but_not_ticked() {
        let mut facts = facts();
        facts.temporary_cwd = true;
        assert_eq!(categorize(&facts), Some(CleanupCategory::TemporaryLong));
        assert!(!CleanupCategory::TemporaryLong.selected_by_default());
        facts.user_messages = 2;
        assert_eq!(categorize(&facts), Some(CleanupCategory::TemporaryCwd));
    }

    #[test]
    fn missing_directory_of_a_larger_project_is_not_offered() {
        let mut facts = facts();
        facts.cwd_missing = true;
        facts.project_sessions = 3;
        assert_eq!(categorize(&facts), None);
    }

    #[test]
    fn a_reply_without_a_prompt_is_not_empty() {
        let mut facts = facts();
        facts.user_messages = 0;
        assert_eq!(categorize(&facts), None);
    }

    #[test]
    fn only_the_first_three_categories_are_ticked() {
        use CleanupCategory::*;
        for category in [Empty, TemporaryCwd, ScriptShort] {
            assert!(category.selected_by_default());
        }
        for category in [ScriptLong, MissingProject, SmallProject] {
            assert!(!category.selected_by_default());
        }
    }

    #[test]
    fn groups_split_by_category_and_project_and_add_up() {
        let offered = |category, project: &str, days, prompt: Option<&str>| Offered {
            category,
            project: project.to_string(),
            bytes: 100,
            last_active: Some(now() - Duration::days(days)),
            first_prompt: prompt.map(str::to_string),
        };
        let sessions = [
            offered(CleanupCategory::ScriptShort, "a", 5, Some("old")),
            offered(CleanupCategory::Empty, "a", 1, None),
            offered(CleanupCategory::ScriptShort, "b", 2, Some("only")),
            offered(CleanupCategory::ScriptShort, "a", 3, None),
        ];
        let groups = group(&sessions);
        let shape: Vec<_> = groups
            .iter()
            .map(|g| (g.category, g.project.as_str(), g.members.clone()))
            .collect();
        assert_eq!(
            shape,
            [
                (CleanupCategory::Empty, "a", vec![1]),
                (CleanupCategory::ScriptShort, "a", vec![3, 0]),
                (CleanupCategory::ScriptShort, "b", vec![2]),
            ]
        );
        assert_eq!(groups[1].bytes, 200);
        assert_eq!(groups[1].last_active, Some(now() - Duration::days(3)));
        assert_eq!(groups[1].sample.as_deref(), Some("old"));
    }

    #[test]
    fn sizes_are_readable() {
        assert_eq!(format_bytes(512), "0.5 KB");
        assert_eq!(format_bytes(3 * 1024 * 1024 / 2), "1.5 MB");
        assert_eq!(format_bytes(12 * 1024 * 1024 * 1024), "12.0 GB");
    }
}
