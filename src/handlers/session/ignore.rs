//! `ccs session ignore`: choose which projects `ccs session search` skips by default.

use super::*;
use crate::session_ignore::{add_rules, normalize_rule, remove_rules, same_rule, IgnoreRules};
use crate::session_search::path_components;
use inquire::MultiSelect;
use std::collections::BTreeMap;
use std::fmt;

/// A parent directory is offered as one row once it holds this many projects.
const MIN_PROJECTS_PER_DIRECTORY: usize = 3;

/// One selectable rule with the sessions it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IgnoreOption {
    rule: String,
    label: String,
    sessions: usize,
    last_activity: Option<String>,
    selected: bool,
}

impl fmt::Display for IgnoreOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}  {}", self.label, coverage(self))
    }
}

fn coverage(option: &IgnoreOption) -> String {
    if option.sessions == 0 {
        return tr!("当前没有匹配的会话", "no matching sessions right now");
    }
    let last = option
        .last_activity
        .as_deref()
        .map(format_compact_relative_time)
        .unwrap_or_else(|| "?".to_string());
    tr!("{} 个会话  {}", "{} sessions  {}", option.sessions, last)
}

/// Count sessions under one rule, using the same matching search uses.
fn covered(
    sessions: &[SessionSummary],
    rule: &str,
    home: Option<&Path>,
) -> (usize, Option<String>) {
    let rules = IgnoreRules::new(&[rule.to_string()], home);
    let mut last = None;
    let mut count = 0;
    for session in sessions.iter().filter(|session| rules.matches(session)) {
        count += 1;
        last = last.max(session.last_activity.clone());
    }
    (count, last)
}

/// Directories that directly contain several session projects.
fn project_directories(sessions: &[SessionSummary], home: Option<&Path>) -> Vec<(String, usize)> {
    let home = home.map(|home| path_components(&home.to_string_lossy()));
    let mut children: BTreeMap<String, HashSet<&str>> = BTreeMap::new();
    for session in sessions {
        let Some(cwd) = session.cwd.as_deref() else {
            continue;
        };
        let cwd = cwd.trim_end_matches(['/', '\\']);
        let Some(split) = cwd.rfind(['/', '\\']) else {
            continue;
        };
        let parent = &cwd[..split];
        let components = path_components(parent);
        // Offering home, or anything above it, would hide nearly every session.
        if components.is_empty()
            || home
                .as_ref()
                .is_some_and(|home| home.starts_with(&components))
        {
            continue;
        }
        children
            .entry(parent.to_string())
            .or_default()
            .insert(&cwd[split + 1..]);
    }
    children
        .into_iter()
        .map(|(parent, names)| (parent, names.len()))
        .filter(|(_, count)| *count >= MIN_PROJECTS_PER_DIRECTORY)
        .collect()
}

/// Build the menu: saved rules first and ticked (even when nothing matches them any more),
/// then whole directories, then single projects.
fn build_ignore_options(
    sessions: &[SessionSummary],
    saved: &[String],
    home: Option<&Path>,
) -> Vec<IgnoreOption> {
    let mut options: Vec<IgnoreOption> = Vec::new();
    for rule in saved {
        let (count, last_activity) = covered(sessions, rule, home);
        options.push(IgnoreOption {
            rule: rule.clone(),
            label: rule.clone(),
            sessions: count,
            last_activity,
            selected: true,
        });
    }

    let mut directories: Vec<IgnoreOption> = project_directories(sessions, home)
        .into_iter()
        .map(|(path, projects)| {
            let (count, last_activity) = covered(sessions, &path, home);
            IgnoreOption {
                label: tr!(
                    "{path}（整个目录，{projects} 个项目）",
                    "{path} (whole directory, {projects} projects)"
                ),
                rule: path,
                sessions: count,
                last_activity,
                selected: false,
            }
        })
        .collect();
    directories.sort_by_key(|option| std::cmp::Reverse(option.sessions));

    let projects = build_projects_from_sessions(sessions)
        .into_iter()
        .map(|project| IgnoreOption {
            label: project.name.clone(),
            rule: project.name,
            sessions: project.session_count,
            last_activity: project.last_activity,
            selected: false,
        });

    for option in directories.into_iter().chain(projects) {
        if !options
            .iter()
            .any(|existing| same_rule(&existing.rule, &option.rule, home))
        {
            options.push(option);
        }
    }
    options
}

/// Rules to add and remove so the saved list ends up matching the ticks.
fn selection_changes(
    options: &[IgnoreOption],
    chosen: &[IgnoreOption],
) -> (Vec<String>, Vec<String>) {
    let ticked = |option: &IgnoreOption| chosen.iter().any(|item| item.rule == option.rule);
    let rules = |keep: &dyn Fn(&IgnoreOption) -> bool| {
        options
            .iter()
            .filter(|option| keep(option))
            .map(|option| option.rule.clone())
            .collect::<Vec<_>>()
    };
    (
        rules(&|option| ticked(option) && !option.selected),
        rules(&|option| !ticked(option) && option.selected),
    )
}

fn scan_for_ignore() -> Result<Vec<SessionSummary>> {
    let scan = scan_all_session_summaries_with_report_mode(
        None,
        SessionSourceFilter::All,
        MaintenanceScanMode::ObserveOnly,
    )?;
    emit_scan_warning(&scan.diagnostics);
    Ok(scan.summaries)
}

fn print_ignore_list(home: Option<&Path>) -> Result<()> {
    let saved = FilterConfig::load()?.session_search.ignore;
    if saved.is_empty() {
        println!("{}", tr!("没有忽略任何项目。", "No projects are ignored."));
        return Ok(());
    }
    let sessions = scan_for_ignore()?;
    for option in build_ignore_options(&sessions, &saved, home)
        .into_iter()
        .take(saved.len())
    {
        println!("{option}");
    }
    Ok(())
}

/// Handle `ccs session ignore`.
pub fn handle_session_ignore(list: bool, add: &[String], remove: &[String]) -> Result<()> {
    let home = dirs::home_dir();
    let home = home.as_deref();

    if !add.is_empty() || !remove.is_empty() {
        let add = add
            .iter()
            .map(|rule| normalize_rule(rule))
            .collect::<Result<Vec<_>>>()?;
        let mut added = Vec::new();
        let mut missing = Vec::new();
        FilterConfig::update_locked(|config| {
            let ignore = &mut config.session_search.ignore;
            missing = remove_rules(ignore, remove, home);
            added = add_rules(ignore, &add, home);
            Ok(())
        })?;
        println!(
            "{}",
            tr!(
                "已添加 {} 条，移除 {} 条忽略规则。",
                "Added {} and removed {} ignore rules.",
                added.len(),
                remove.len() - missing.len()
            )
        );
        for rule in missing {
            eprintln!("{}", tr!("没有这条规则：{rule}", "No such rule: {rule}"));
        }
        return Ok(());
    }

    let interactive = atty::is(atty::Stream::Stdin) && atty::is(atty::Stream::Stdout);
    if list || !interactive {
        return print_ignore_list(home);
    }

    let saved = FilterConfig::load()?.session_search.ignore;
    let options = build_ignore_options(&scan_for_ignore()?, &saved, home);
    if options.is_empty() {
        println!("{}", tr!("没有找到会话。", "No sessions found."));
        return Ok(());
    }
    let defaults: Vec<usize> = (0..options.len())
        .filter(|index| options[*index].selected)
        .collect();
    let chosen = MultiSelect::new(
        &tr!("搜索时忽略哪些项目？", "Which projects should search skip?"),
        options.clone(),
    )
    .with_default(&defaults)
    .with_page_size(15)
    .with_help_message(&tr!(
        "空格勾选，输入文字筛选，回车保存，Esc 取消",
        "Space to toggle, type to filter, Enter to save, Esc to cancel"
    ))
    .with_formatter(&|chosen| tr!("{} 条规则", "{} rules", chosen.len()))
    .prompt_skippable()?;
    let Some(chosen) = chosen else {
        println!(
            "{}",
            tr!("已取消，没有改动。", "Cancelled, nothing changed.")
        );
        return Ok(());
    };

    let (add, remove) = selection_changes(&options, &chosen);
    if add.is_empty() && remove.is_empty() {
        println!("{}", tr!("没有改动。", "Nothing changed."));
        return Ok(());
    }
    FilterConfig::update_locked(|config| {
        // Apply only the difference so rules saved elsewhere meanwhile survive.
        remove_rules(&mut config.session_search.ignore, &remove, home);
        add_rules(&mut config.session_search.ignore, &add, home);
        Ok(())
    })?;
    println!(
        "{}",
        tr!(
            "已保存 {} 条忽略规则。",
            "Saved {} ignore rules.",
            chosen.len()
        )
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, cwd: &str, day: u32) -> SessionSummary {
        SessionSummary {
            source: "claude".to_string(),
            session_id: id.to_string(),
            title: "title".to_string(),
            project_name: crate::parser::project_name_from_cwd(cwd)
                .unwrap()
                .to_string(),
            project_dir: PathBuf::from("/encoded"),
            cwd: Some(cwd.to_string()),
            file_path: PathBuf::from(format!("/encoded/{id}.jsonl")),
            message_count: 1,
            user_message_count: 1,
            assistant_message_count: 0,
            first_timestamp: None,
            last_activity: Some(format!("2026-08-{day:02}T00:00:00Z")),
            file_size: 1,
            has_custom_title: false,
            first_prompt_title: None,
        }
    }

    fn fixture() -> Vec<SessionSummary> {
        vec![
            session("1", "/work/evals/eval-1", 1),
            session("2", "/work/evals/eval-2", 2),
            session("3", "/work/evals/eval-3", 3),
            session("4", "/work/app", 4),
            session("5", "/work/app", 5),
            session("6", "/Users/me/a", 1),
            session("7", "/Users/me/b", 1),
            session("8", "/Users/me/c", 1),
        ]
    }

    #[test]
    fn offers_directories_with_three_projects_but_never_home() {
        let options = build_ignore_options(&fixture(), &[], Some(Path::new("/Users/me")));
        let directories: Vec<&IgnoreOption> = options
            .iter()
            .filter(|option| option.rule.starts_with('/'))
            .collect();
        assert_eq!(directories.len(), 1);
        assert_eq!(directories[0].rule, "/work/evals");
        assert_eq!(directories[0].sessions, 3);
        assert_eq!(
            directories[0].last_activity.as_deref(),
            Some("2026-08-03T00:00:00Z")
        );
        let app = options.iter().find(|option| option.rule == "app").unwrap();
        assert_eq!(app.sessions, 2);
        assert!(!app.selected);
    }

    #[test]
    fn saved_rules_stay_listed_and_ticked_even_without_matches() {
        let saved = vec!["gone-project".to_string(), "APP".to_string()];
        let options = build_ignore_options(&fixture(), &saved, None);
        assert_eq!(options[0].rule, "gone-project");
        assert_eq!(options[0].sessions, 0);
        assert!(options[0].to_string().contains("当前没有匹配的会话"));
        assert_eq!((options[1].rule.as_str(), options[1].sessions), ("APP", 2));
        assert!(options[0].selected && options[1].selected);
        assert_eq!(
            options
                .iter()
                .filter(|option| option.rule.eq_ignore_ascii_case("app"))
                .count(),
            1
        );
    }

    #[test]
    fn selection_changes_only_touch_toggled_rules() {
        let options =
            build_ignore_options(&fixture(), &["gone".to_string(), "app".to_string()], None);
        let chosen: Vec<IgnoreOption> = options
            .iter()
            .filter(|option| ["gone", "eval-1"].contains(&option.rule.as_str()))
            .cloned()
            .collect();
        let (add, remove) = selection_changes(&options, &chosen);
        assert_eq!(add, vec!["eval-1"]);
        assert_eq!(remove, vec!["app"]);
    }
}
