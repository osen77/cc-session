//! Which sessions `ccs session search` skips by default.
//!
//! Rules live in the local-only `[session_search] ignore` list and come in two shapes:
//! an absolute path (or `~`) matches every session whose cwd is that directory or below
//! it, and anything else is a case-insensitive exact project name.

use crate::session_model::SessionSummary;
use crate::session_search::path_components;
use crate::tr;
use anyhow::{bail, Result};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Matcher {
    PathPrefix(Vec<String>),
    Project(String),
}

/// Compiled ignore rules.
#[derive(Debug, Clone, Default)]
pub(crate) struct IgnoreRules {
    matchers: Vec<Matcher>,
}

fn is_home_relative(rule: &str) -> bool {
    rule == "~" || rule.starts_with("~/") || rule.starts_with("~\\")
}

/// Whether a rule is an absolute path (Unix, `~`, or Windows drive/UNC) rather than a name.
pub(crate) fn is_path_rule(rule: &str) -> bool {
    let rule = rule.trim();
    let bytes = rule.as_bytes();
    is_home_relative(rule)
        || rule.starts_with(['/', '\\'])
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'))
}

fn compile(rule: &str, home: Option<&Path>) -> Option<Matcher> {
    let rule = rule.trim();
    if !is_path_rule(rule) {
        return (!rule.is_empty()).then(|| Matcher::Project(rule.to_lowercase()));
    }
    let components = if is_home_relative(rule) {
        let mut parts = path_components(&home?.to_string_lossy());
        parts.extend(path_components(&rule[1..]));
        parts
    } else {
        path_components(rule)
    };
    // A bare root would silently ignore everything.
    (!components.is_empty()).then_some(Matcher::PathPrefix(components))
}

impl IgnoreRules {
    pub(crate) fn new(rules: &[String], home: Option<&Path>) -> Self {
        Self {
            matchers: rules
                .iter()
                .filter_map(|rule| compile(rule, home))
                .collect(),
        }
    }

    pub(crate) fn matches(&self, session: &SessionSummary) -> bool {
        let project = session.project_name.to_lowercase();
        let cwd = session.cwd.as_deref().map(path_components);
        self.matchers.iter().any(|matcher| match matcher {
            Matcher::Project(name) => *name == project,
            Matcher::PathPrefix(root) => cwd.as_ref().is_some_and(|cwd| cwd.starts_with(root)),
        })
    }
}

/// Whether two rule spellings select the same sessions (`~/x/` and `/Users/me/x`, `Foo` and `foo`).
pub(crate) fn same_rule(left: &str, right: &str, home: Option<&Path>) -> bool {
    match (compile(left, home), compile(right, home)) {
        (Some(left), Some(right)) => left == right,
        _ => left.trim() == right.trim(),
    }
}

/// Validate a rule typed by the user and return the form to store.
pub(crate) fn normalize_rule(rule: &str) -> Result<String> {
    let rule = rule.trim();
    if rule.is_empty() {
        bail!(tr!("忽略规则不能为空", "An ignore rule cannot be empty"));
    }
    if is_path_rule(rule) {
        if !is_home_relative(rule) && path_components(rule).is_empty() {
            bail!(tr!(
                "不能忽略根目录：{rule}",
                "The root directory cannot be ignored: {rule}"
            ));
        }
        let trimmed = rule.trim_end_matches(['/', '\\']);
        return Ok(trimmed.to_string());
    }
    if rule.contains(['/', '\\']) {
        bail!(tr!(
            "路径规则要写绝对路径（可用 ~ 开头）：{rule}",
            "A path rule must be an absolute path (it may start with ~): {rule}"
        ));
    }
    Ok(rule.to_string())
}

/// Add rules, skipping ones already covered by an equivalent spelling. Returns what was added.
pub(crate) fn add_rules(
    ignore: &mut Vec<String>,
    rules: &[String],
    home: Option<&Path>,
) -> Vec<String> {
    let mut added = Vec::new();
    for rule in rules {
        if !ignore.iter().any(|saved| same_rule(saved, rule, home)) {
            ignore.push(rule.clone());
            added.push(rule.clone());
        }
    }
    added
}

/// Remove rules by meaning rather than spelling. Returns the rules that were not found.
pub(crate) fn remove_rules(
    ignore: &mut Vec<String>,
    rules: &[String],
    home: Option<&Path>,
) -> Vec<String> {
    let mut missing = Vec::new();
    for rule in rules {
        let before = ignore.len();
        ignore.retain(|saved| !same_rule(saved, rule, home));
        if ignore.len() == before {
            missing.push(rule.clone());
        }
    }
    missing
}

/// Sessions split into what a search may look at and what the ignore list hides.
#[derive(Debug)]
pub(crate) struct ScopedSessions {
    pub(crate) searchable: Vec<SessionSummary>,
    /// Hidden sessions still exist: index garbage collection must treat them as live.
    pub(crate) ignored: Vec<SessionSummary>,
}

/// Apply the ignore list. Naming a project explicitly (or `include_ignored`) bypasses it.
pub(crate) fn split_ignored(
    sessions: Vec<SessionSummary>,
    rules: &IgnoreRules,
    explicit_project: bool,
    include_ignored: bool,
) -> ScopedSessions {
    let (ignored, searchable) = if explicit_project || include_ignored {
        (Vec::new(), sessions)
    } else {
        sessions
            .into_iter()
            .partition(|session| rules.matches(session))
    };
    ScopedSessions {
        searchable,
        ignored,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn session(project: &str, cwd: Option<&str>) -> SessionSummary {
        SessionSummary {
            source: "claude".to_string(),
            session_id: format!("{project}-id"),
            title: "title".to_string(),
            project_name: project.to_string(),
            project_dir: PathBuf::from("/encoded"),
            cwd: cwd.map(str::to_string),
            file_path: PathBuf::from("/encoded/x.jsonl"),
            message_count: 1,
            user_message_count: 1,
            assistant_message_count: 0,
            first_timestamp: None,
            last_activity: None,
            file_size: 1,
            has_custom_title: false,
            first_prompt_title: None,
        }
    }

    fn rules(list: &[&str]) -> IgnoreRules {
        let list: Vec<String> = list.iter().map(|rule| rule.to_string()).collect();
        IgnoreRules::new(&list, Some(Path::new("/Users/me")))
    }

    #[test]
    fn absolute_path_matches_whole_components_only() {
        let rules = rules(&["/work/evals"]);
        assert!(rules.matches(&session("evals", Some("/work/evals"))));
        assert!(rules.matches(&session("run-1", Some("/work/evals/run-1"))));
        assert!(!rules.matches(&session("evals-2", Some("/work/evals-2"))));
        assert!(!rules.matches(&session("evals", None)));
    }

    #[test]
    fn home_and_windows_paths_expand_and_split() {
        assert!(rules(&["~/tmp/"]).matches(&session("a", Some("/Users/me/tmp/a"))));
        assert!(!rules(&["~/tmp"]).matches(&session("a", Some("/Users/other/tmp/a"))));
        assert!(rules(&[r"C:\evals"]).matches(&session("a", Some(r"C:\evals\a"))));
    }

    #[test]
    fn other_rules_are_exact_case_insensitive_project_names() {
        let rules = rules(&["MyEval"]);
        assert!(rules.matches(&session("myeval", Some("/anywhere/myeval"))));
        assert!(!rules.matches(&session("myeval-2", Some("/anywhere/myeval-2"))));
    }

    #[test]
    fn empty_and_root_rules_match_nothing() {
        assert!(!rules(&["", "  ", "/"]).matches(&session("a", Some("/a"))));
    }

    #[test]
    fn normalize_rejects_root_and_relative_paths() {
        assert!(normalize_rule("/").is_err());
        assert!(normalize_rule("  ").is_err());
        assert!(normalize_rule("./evals").is_err());
        assert!(normalize_rule("a/b").is_err());
        assert_eq!(normalize_rule(" /work/evals/ ").unwrap(), "/work/evals");
        assert_eq!(normalize_rule("Foo").unwrap(), "Foo");
    }

    #[test]
    fn add_and_remove_compare_by_meaning() {
        let home = Some(Path::new("/Users/me"));
        let mut ignore = vec!["~/evals".to_string()];
        let added = add_rules(
            &mut ignore,
            &["/Users/me/evals".to_string(), "Foo".to_string()],
            home,
        );
        assert_eq!(added, vec!["Foo"]);
        let missing = remove_rules(
            &mut ignore,
            &[
                "foo".to_string(),
                "/Users/me/evals/".to_string(),
                "nope".to_string(),
            ],
            home,
        );
        assert_eq!(missing, vec!["nope"]);
        assert!(ignore.is_empty());
    }

    #[test]
    fn explicit_project_and_include_flag_bypass_the_list() {
        let sessions = vec![session("a", Some("/a")), session("b", Some("/b"))];
        let rules = rules(&["a"]);
        let scoped = split_ignored(sessions.clone(), &rules, false, false);
        assert_eq!((scoped.searchable.len(), scoped.ignored.len()), (1, 1));
        for (explicit, include) in [(true, false), (false, true)] {
            let scoped = split_ignored(sessions.clone(), &rules, explicit, include);
            assert_eq!((scoped.searchable.len(), scoped.ignored.len()), (2, 0));
        }
    }
}
