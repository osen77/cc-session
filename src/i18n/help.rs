//! Chinese command help and argument errors.
//!
//! The English text lives in the doc comments of the clap definitions; [`HELP_ZH`] maps it
//! to Chinese. A test in main.rs fails when a command or option has no entry here.

use clap::Command;

/// Replace the about/help texts of a command tree with their Chinese versions.
pub fn localize(command: Command) -> Command {
    let mut command = command.mut_args(|arg| {
        let short = arg.get_help().and_then(|text| lookup(&text.to_string()));
        let long = arg.get_long_help().map(|text| text.to_string());
        let arg = match short {
            Some(text) => arg.help(text),
            None => arg,
        };
        match long {
            // One Chinese text serves both `-h` and `--help`.
            Some(_) => arg.long_help(None::<&str>),
            None => arg,
        }
    });
    if let Some(text) = command
        .get_about()
        .and_then(|text| lookup(&text.to_string()))
    {
        command = command.about(text).long_about(None::<&str>);
    }
    command.mut_subcommands(localize)
}

/// English texts in this command tree that have no Chinese version, and commands or
/// options without any description.
pub fn untranslated(command: &Command) -> Vec<String> {
    fn visit(command: &Command, path: &str, missing: &mut Vec<String>) {
        let path = format!("{path} {}", command.get_name());
        let mut check = |place: String, text: Option<String>| match text {
            Some(text) if lookup(&text).is_some() => {}
            Some(text) => missing.push(format!("{place}: {text}")),
            None => missing.push(format!("{place}: no description")),
        };
        check(
            path.clone(),
            command.get_about().map(|text| text.to_string()),
        );
        for arg in command.get_arguments() {
            check(
                format!("{path} <{}>", arg.get_id()),
                arg.get_help().map(|text| text.to_string()),
            );
        }
        for sub in command.get_subcommands() {
            visit(sub, &path, missing);
        }
    }
    let mut missing = Vec::new();
    visit(command, "", &mut missing);
    missing
}

fn lookup(english: &str) -> Option<&'static str> {
    HELP_ZH
        .iter()
        .find(|(source, _)| *source == english)
        .map(|(_, chinese)| *chinese)
}

/// Translate the wording clap itself adds to a rendered help page or argument error.
/// `text` may contain ANSI styling.
pub fn localize_rendered(text: &str, is_error: bool) -> String {
    let mut text = replace_all(text, LABELS);
    if is_error {
        text = replace_all(&text, ERRORS);
    }
    text
}

fn replace_all(text: &str, table: &[(&str, &str)]) -> String {
    table
        .iter()
        .fold(text.to_string(), |text, (from, to)| text.replace(from, to))
}

/// Longer texts first where one contains another.
const LABELS: &[(&str, &str)] = &[
    ("Usage:", "用法:"),
    ("Commands:", "命令:"),
    ("Arguments:", "参数:"),
    ("Options:", "选项:"),
    ("[default: ", "[默认: "),
    ("[possible values: ", "[可选值: "),
    ("Possible values:", "可选值:"),
    (
        "Print this message or the help of the given subcommand(s)",
        "显示本帮助，或指定子命令的帮助",
    ),
    (
        "Print help (see more with '--help')",
        "显示帮助（--help 更详细）",
    ),
    (
        "Print help (see a summary with '-h')",
        "显示帮助（-h 为摘要）",
    ),
    ("Print help for the subcommand(s)", "要查看帮助的子命令"),
    ("Print help", "显示帮助"),
    ("Print version", "显示版本"),
];

/// Fragments of clap's error messages. Quoted values sit between them, so each fragment
/// has to read correctly on its own side of the value.
const ERRORS: &[(&str, &str)] = &[
    ("error:", "错误:"),
    ("tip:", "提示:"),
    ("unexpected argument '", "不支持的参数 '"),
    ("' found", "'"),
    ("unrecognized subcommand '", "没有这个命令 '"),
    ("invalid value '", "无效的值 '"),
    ("' for '", "'，参数 '"),
    ("invalid digit found in string", "需要填数字"),
    (
        "cannot parse integer from empty string",
        "需要填数字，不能为空",
    ),
    ("number too large to fit in target type", "数字太大"),
    (
        "the following required arguments were not provided:",
        "缺少必填参数：",
    ),
    (
        "one or more required arguments were not provided",
        "缺少必填参数",
    ),
    ("the argument '", "参数 '"),
    (
        "' cannot be used with one or more of the other specified arguments",
        "' 不能和其他已填参数一起用",
    ),
    ("' cannot be used with:", "' 不能和下列参数一起用："),
    ("' cannot be used with '", "' 不能搭配 '"),
    ("' cannot be used multiple times", "' 只能填一次"),
    ("a value is required for '", "缺少参数值 '"),
    ("' but none was supplied", "'"),
    (
        "' requires a subcommand but one was not provided",
        "' 后面要跟一个子命令",
    ),
    ("[subcommands: ", "[子命令: "),
    ("a similar argument exists: ", "是不是想用 "),
    ("some similar arguments exist: ", "是不是想用 "),
    ("a similar subcommand exists: ", "是不是想用 "),
    ("some similar subcommands exist: ", "是不是想用 "),
    ("a similar value exists: ", "是不是想用 "),
    ("some similar values exist: ", "是不是想用 "),
    ("' as a value, use '", "' 当作值传入，请写 '"),
    ("to pass '", "要把 '"),
    ("For more information, try '", "查看用法：'"),
    ("'.\n", "'\n"),
];

const HELP_ZH: &[(&str, &str)] = &[
    // Commands
    ("Sync Claude Code conversation history with git repositories", "用 git 仓库同步 Claude Code 会话，并检索本机各类 AI 会话"),
    ("Initialize a new sync repository", "初始化同步仓库"),
    ("Push local Claude Code history to the sync repository", "把本机会话推送到同步仓库"),
    ("Pull and merge history from the sync repository", "从同步仓库拉取会话并合并"),
    ("Sync bidirectionally (pull then push)", "双向同步（先拉取再推送）"),
    ("Show sync status and conflicts", "查看同步状态和冲突"),
    ("Configure sync settings", "修改设置（同步规则、界面语言等）"),
    ("View conflict reports", "查看冲突报告"),
    ("Manage git remote configuration", "管理远端仓库地址"),
    ("Undo the last sync operation", "撤销上一次同步"),
    ("View and manage operation history", "查看和管理操作记录"),
    ("Choose which projects this device keeps in sync", "选择本机同步哪些项目"),
    ("Interactive setup wizard for first-time configuration", "首次使用的设置向导"),
    ("Check for updates and update to the latest version", "检查并更新到最新版本"),
    ("Uninstall ccs and clean up all artifacts", "卸载 ccs 并清理相关文件"),
    ("Clean up old snapshot files", "清理旧快照"),
    ("Configure local scheduled safe pushes", "设置本机定时推送"),
    ("Manage Claude Code hooks for automatic sync", "管理自动同步用的 Claude Code hooks"),
    ("Manage wrapper script for automatic pull on startup", "管理启动时自动拉取的包装脚本"),
    ("Choose how this device syncs: with Claude Code, on a schedule, or by hand", "选择本机的同步方式：随 Claude Code、定时或手动"),
    ("Sync Claude Code configuration files across devices", "跨设备同步 Claude Code 配置文件"),
    ("Internal command for UserPromptSubmit hook (new project detection)", "内部命令：UserPromptSubmit hook（检测新项目）"),
    ("Internal command for SessionStart hook (pull on startup)", "内部命令：SessionStart hook（启动时拉取）"),
    ("Internal command for Stop hook (push after each response)", "内部命令：Stop hook（每次回复后推送）"),
    ("Run the detached push worker", "运行后台推送进程"),
    ("Manage Claude Code conversation sessions", "浏览、检索和管理会话"),
    ("Temporarily allow push to sync session deletions to the cloud", "临时允许推送时把删除同步到云端"),
    ("Keep every project", "同步全部项目"),
    ("Keep only projects used on this device, plus the ones you add", "只同步本机用到的项目，以及手动添加的项目"),
    ("Show current remote URL", "显示当前远端地址"),
    ("Set or update remote URL", "设置或修改远端地址"),
    ("Remove remote", "移除远端"),
    ("Undo the last pull operation", "撤销上一次拉取"),
    ("Undo the last push operation", "撤销上一次推送"),
    ("List recent sync operations", "列出最近的同步操作"),
    ("Show details of the last operation", "显示最近一次操作的详情"),
    ("Interactively review and select operations to view details", "交互式选择操作并查看详情"),
    ("Clear all operation history", "清空操作记录"),
    ("Set when to push", "设置推送时间"),
    ("Show the schedule and whether it is active", "显示定时设置和启用状态"),
    ("Turn the scheduled push on", "启用定时推送"),
    ("Turn the scheduled push off", "停用定时推送"),
    ("Pause automatic hooks without changing other Claude hooks", "暂停自动同步，不影响其他 Claude hooks"),
    ("Resume automatic hooks", "恢复自动同步"),
    ("Show the runtime automatic-hook switch", "显示自动同步是否暂停"),
    ("Install hooks that pull when Claude Code starts and push after each turn", "安装 hooks：Claude Code 启动时拉取，每轮对话后推送"),
    ("Remove installed hooks", "移除已安装的 hooks"),
    ("Show current hooks configuration status", "显示 hooks 配置状态"),
    ("Check whether installed hooks match this ccs version", "检查已安装的 hooks 是否与当前版本一致"),
    ("Create wrapper script (claude-sync)", "创建包装脚本（claude-sync）"),
    ("Remove wrapper script", "移除包装脚本"),
    ("Show wrapper script path and status", "显示包装脚本的路径和状态"),
    ("Push local configuration to sync repository", "把本机配置推送到同步仓库"),
    ("List available device configurations", "列出各设备的配置"),
    ("Apply configuration from another device", "应用另一台设备的配置"),
    ("Show configuration sync status", "显示配置同步状态"),
    ("Run or inspect automatic session maintenance", "运行或查看会话自动维护"),
    ("Explain maintenance lifecycle state for one session", "说明某个会话的维护状态和原因"),
    ("Keep a session visible and protected from maintenance", "保留会话，不被隐藏或清理"),
    ("Remove the keep protection from a session", "取消会话的保留标记"),
    ("Mark a session as an explicit test candidate", "把会话标记为测试会话"),
    ("Remove the explicit test marker from a session", "取消会话的测试标记"),
    ("List all sessions (non-interactive output)", "列出全部会话（非交互）"),
    ("Search sessions and memory files by keyword (multiple words = AND match)", "按关键词检索会话和记忆文件（多个词需同时命中）"),
    ("Find throwaway sessions (empty, temporary, script runs) and move them to the recycle store", "找出空会话、临时会话和脚本会话，移入回收区"),
    ("Choose projects that `session search` skips by default", "选择检索时默认跳过的项目"),
    ("Show session details (supports drill-down with --tail/--head/--around)", "查看会话内容（可用 --tail/--head/--around 定位）"),
    ("Rename session (change title)", "修改会话标题"),
    ("Delete session", "删除会话"),
    ("Restore sessions deleted by accident (present in sync repo, missing locally)", "恢复会话（从回收区，或从同步仓库找回本机缺失的）"),
    ("List all projects (non-interactive)", "列出全部项目（非交互）"),
    ("Overview of all projects with recent session context (for agent consumption)", "各项目近期会话概览（供 AI Agent 读取）"),
    // Options
    ("Enable debug logging for console and file output", "在终端和日志文件中输出调试日志"),
    ("Override the platform log file path", "指定日志文件路径"),
    ("Local filesystem path where the sync repository will be stored", "同步仓库在本机的存放路径"),
    ("Remote git URL for cloning or pushing (e.g., git@github.com:user/repo.git)", "远端 git 地址（如 git@github.com:user/repo.git）"),
    ("Clone from the remote URL instead of initializing a new local repo", "从远端克隆，不新建本地仓库"),
    ("Path to a TOML configuration file for non-interactive setup", "用 TOML 配置文件完成设置，不进入交互"),
    ("Commit message (optional)", "提交说明（可选）"),
    ("Commit message for push (optional)", "推送时的提交说明（可选）"),
    ("Push to remote after committing", "提交后推送到远端"),
    ("Branch to push to (default: current branch)", "推送到哪个分支（默认当前分支）"),
    ("Branch to pull from (default: current branch)", "从哪个分支拉取（默认当前分支）"),
    ("Branch to sync with (default: current branch)", "同步哪个分支（默认当前分支）"),
    ("Exclude file attachments (images, etc.) from sync", "不同步图片等附件"),
    ("Do not sync device configuration (settings.json, CLAUDE.md, etc.)", "不同步设备配置（settings.json、CLAUDE.md 等）"),
    ("Force-delete sync-repo sessions that are missing locally (escape hatch for accidental-deletion protection). By default missing sessions are protected and kept in the repo", "强制删除同步仓库中本机已没有的会话；默认会保留，防止误删"),
    ("Force-delete sync-repo sessions that are missing locally during the push phase (escape hatch for accidental-deletion protection)", "推送时强制删除同步仓库中本机已没有的会话；默认会保留，防止误删"),
    ("Safe automatic push: no deletion propagation or device configuration", "自动推送用的安全模式：不同步删除，也不同步设备配置"),
    ("Interactive mode - preview changes and confirm before pushing", "交互模式：先预览，确认后再推送"),
    ("Interactive mode - preview changes and confirm before pulling", "交互模式：先预览，确认后再拉取"),
    ("Interactive mode - preview changes and confirm before syncing", "交互模式：先预览，确认后再同步"),
    ("Interactive mode with detailed confirmation", "交互模式：逐项确认"),
    ("Show detailed verbose output", "显示详细输出"),
    ("Show minimal quiet output", "只显示必要输出"),
    ("Pull from remote before merging", "合并前先从远端拉取"),
    ("Show detailed conflict information", "显示冲突详情"),
    ("Show which files would be synced", "显示将要同步的文件"),
    ("Exclude projects older than N days", "不同步超过 N 天的项目"),
    ("Include only specific project paths (comma-separated patterns)", "只同步匹配的项目路径（逗号分隔）"),
    ("Exclude specific project paths (comma-separated patterns)", "不同步匹配的项目路径（逗号分隔）"),
    ("Enable Git LFS for large files", "用 Git LFS 存大文件"),
    ("File patterns to track with LFS (comma-separated, e.g., \"*.jsonl,*.png\")", "用 LFS 存哪些文件（逗号分隔，如 \"*.jsonl,*.png\"）"),
    ("SCM backend: git or mercurial (default: git)", "版本管理后端：git 或 mercurial（默认 git）"),
    ("Subdirectory within sync repo for storing projects (default: \"projects\")", "同步仓库中存放项目的子目录（默认 \"projects\"）"),
    ("Use only project name instead of full path (enables multi-device sync)", "只按项目名匹配，不看完整路径（多设备同步需要）"),
    ("Skip session files larger than N MB (1-100, default: 10)", "跳过超过 N MB 的会话文件（1-100，默认 10）"),
    ("Interface language: zh or en (default: zh)", "界面语言：zh 中文，en 英文（默认 zh）"),
    ("Show current configuration", "显示当前设置"),
    ("Interactive configuration menu (select settings to modify)", "交互菜单，选择要改的设置"),
    ("Step-by-step configuration wizard", "分步设置向导"),
    ("Output format: json or markdown", "输出格式：json 或 markdown"),
    ("Output file (default: print to stdout)", "输出文件（默认打印到终端）"),
    ("Show the current scope without changing it", "只显示当前范围，不修改"),
    ("Skip the initial sync after setup", "设置完成后不立即同步"),
    ("Check for updates without installing", "只检查更新，不安装"),
    ("Skip confirmation prompts", "跳过确认"),
    ("Skip confirmation", "跳过确认"),
    ("Show what would be deleted without actually deleting", "只显示会删除什么，不实际删除"),
    ("Maximum number of snapshots to keep per operation type", "每类操作最多保留几个快照"),
    ("Maximum age of snapshots to keep (in days)", "快照最多保留几天"),
    ("Show automation configuration status", "显示自动同步状态"),
    ("Remove all automation configuration", "移除全部自动同步设置"),
    ("Filter by project name (skip project selection)", "只看指定项目（跳过项目选择）"),
    ("Filter by session source (all, claude, codex, omp, agy)", "只看指定来源的会话"),
    ("Include hidden and recycled maintenance entries", "包含已隐藏和回收区的会话"),
    ("Window duration in minutes (default: 15)", "允许多少分钟"),
    ("Close the window now", "立即关闭"),
    ("Show remaining time / whether the window is active", "显示是否开启和剩余时间"),
    ("Also keep these projects (comma-separated)", "额外同步这些项目（逗号分隔）"),
    ("Stop keeping these added projects (comma-separated)", "不再额外同步这些项目（逗号分隔）"),
    ("Remote name (default: origin)", "远端名称"),
    ("Remote URL (e.g., https://github.com/user/repo.git)", "远端地址（如 https://github.com/user/repo.git）"),
    ("Preview the undo without executing it", "只预览，不实际撤销"),
    ("Number of operations to show (default: 10)", "显示几条操作"),
    ("Filter by operation type (pull or push)", "只看某类操作（pull 或 push）"),
    ("Number of operations to show for selection (default: 10)", "列出几条操作供选择"),
    ("Push once a day at this local time (HH:MM)", "每天在这个本地时间推送（HH:MM）"),
    ("Push every N hours", "每 N 小时推送一次"),
    ("Print only a one-line mismatch message", "不一致时只输出一行提示"),
    ("Overwrite existing wrapper script", "覆盖已有的包装脚本"),
    ("Device name to apply configuration from", "要应用哪台设备的配置"),
    ("Also apply hooks configuration (check paths!)", "同时应用 hooks 配置（注意检查路径）"),
    ("Enable automatic maintenance", "启用自动维护"),
    ("Disable automatic maintenance", "停用自动维护"),
    ("Show maintenance status without changing anything", "只显示维护状态，不做改动"),
    ("Preview maintenance without changing state or files", "预览维护结果，不做改动"),
    ("Apply maintenance lifecycle and file actions now", "立即执行一次维护"),
    ("Session ID", "会话 ID"),
    ("Output JSON", "输出 JSON"),
    ("Output as JSON", "输出 JSON"),
    ("Filter by project name", "只看指定项目"),
    ("Show session IDs", "显示会话 ID"),
    ("Search keywords (multiple words are AND-matched)", "关键词（多个词需同时命中）"),
    ("Only search sessions active within this duration (e.g., \"1d\", \"3h\", \"1w\")", "只搜这段时间内活动过的会话（如 \"1d\"、\"3h\"、\"1w\"）"),
    ("Context chars around each match (default: 100)", "命中位置前后各显示多少字符"),
    ("Maximum number of sessions (and memory files) to show, 3 matches each (default: 10)", "最多显示多少个会话和记忆文件，每个最多 3 处命中"),
    ("Search only user messages (default: both user and assistant)", "只搜用户消息（默认也搜助手回复）"),
    ("Search only sessions currently visible to maintenance", "只搜未隐藏、未回收的会话"),
    ("Treat the whole query as one phrase instead of whitespace-separated keywords", "把整句当作一个短语，不按空格拆词"),
    ("Also search tool outputs (command output, file reads) of every session; slow. Without it, tool outputs are only searched in the current project when nothing else matched", "同时搜所有会话的工具输出（命令输出、读取的文件），较慢；默认只在没有命中时搜当前项目的"),
    ("Also search projects hidden by `ccs session ignore`", "同时搜 `ccs session ignore` 忽略的项目"),
    ("Clean exactly these sessions (full IDs), also when they have a custom title", "只清理这些会话（完整 ID），有自定义标题的也清理"),
    ("Only this project", "只处理这个项目"),
    ("Show what would be cleaned and stop", "只预览，不清理"),
    ("Clean the groups selected by default without asking", "直接清理默认勾选的分组，不再询问"),
    ("Also delete the sessions from the sync repository, so other devices drop them", "同时从同步仓库删除，其他设备也会移除"),
    ("Remove subagent transcripts that older versions copied into the sync repository; local files are not touched", "移除旧版本误传到同步仓库的子代理记录，不动本机文件"),
    ("Output JSON; only a preview unless --yes is given", "输出 JSON；不加 --yes 只预览"),
    ("Print the saved rules (default when not in a terminal)", "显示已保存的规则（非终端环境下的默认行为）"),
    ("Add rules: a project name, or an absolute path covering everything below it", "添加规则：项目名，或绝对路径（包含其下所有内容）"),
    ("Remove rules", "移除规则"),
    ("Show last N messages", "显示最后 N 条消息"),
    ("Show first N messages", "显示最前 N 条消息"),
    ("Show N messages around keyword match", "显示关键词命中位置附近的消息"),
    ("Number of messages before/after for --around (default: 5)", "配合 --around，前后各显示几条"),
    ("Show full content without truncation (default for interactive detail view)", "显示完整内容，不截断"),
    ("New title", "新标题"),
    ("Specific session ID to restore (restores all if omitted)", "要恢复的会话 ID（不填则恢复全部）"),
    ("Number of recent sessions per project (default: 3)", "每个项目显示几个近期会话"),
    ("Only show projects active within this duration (e.g., \"7d\", \"1w\")", "只看这段时间内活动过的项目（如 \"7d\"、\"1w\"）"),
];
