//! End-to-end coverage for on-demand sync (`ccs scope`): the real binary, two
//! isolated devices and one local bare remote. Nothing here touches the network
//! or the user's real Claude/ccs directories.
#![cfg(unix)]

use serde_json::json;
use std::collections::BTreeSet;
use std::fs;
use std::time::Duration;

mod two_devices;
use two_devices::*;

const ENTER: &str = "\r";
const DOWN: &str = "\x1b[B";

// ---------------------------------------------------------------------------
// Defects fixed together with on-demand sync
// ---------------------------------------------------------------------------

#[test]
fn projects_absent_on_this_device_do_not_block_sync() {
    let world = World::new();
    world.main_device(&["alpha"]);
    let laptop = world.device("laptop");
    laptop.clone_repo(&[]);
    laptop.session("beta", "beta-1", &["hello"]);

    laptop.ok(&["sync"]);

    assert!(world.remote_files().contains("projects/beta/beta-1.jsonl"));
    assert!(world
        .remote_files()
        .contains("projects/alpha/alpha-1.jsonl"));
    assert!(!laptop.config.join("pull-guard.json").exists());
}

#[test]
fn stale_no_local_project_guards_are_cleared_but_other_reasons_stay() {
    let world = World::new();
    world.main_device(&["alpha"]);
    let laptop = world.device("laptop");
    laptop.clone_repo(&[]);
    let entry = |id: &str, reason: &str| {
        json!({
            "session_id": id,
            "remote_relative_path": format!("alpha/{id}.jsonl"),
            "remote_fingerprint": "older-revision",
            "reason": reason,
        })
    };
    fs::write(
        laptop.config.join("pull-guard.json"),
        json!({"entries": {
            "alpha-1": entry("alpha-1", "no matching local project"),
            "alpha-2": entry("alpha-2", "Added write failed: disk full"),
        }})
        .to_string(),
    )
    .unwrap();

    laptop.ok(&["pull"]);

    let guard = fs::read_to_string(laptop.config.join("pull-guard.json")).unwrap();
    assert!(!guard.contains("no matching local project"), "{guard}");
    assert!(guard.contains("disk full"), "{guard}");
}

#[test]
fn setup_applies_the_chosen_filters_to_the_first_sync() {
    let world = World::new();
    world.main_device(&["alpha"]);
    let laptop = world.device("laptop");
    laptop.session("beta", "beta-new", &["new"]);
    let old = laptop.session("beta", "beta-old", &["old"]);
    let ninety_days = Duration::from_secs(90 * 24 * 3600);
    fs::File::options()
        .write(true)
        .open(old)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - ninety_days)
        .unwrap();

    let (success, text) = laptop.interactive(
        &["setup"],
        &[
            ("选择同步模式", ENTER),
            ("仓库来源", ENTER),
            ("远程仓库地址", &format!("{FAKE_URL}\r")),
            ("本地备份目录", ENTER),
            ("同步范围:", ENTER),
            ("确认以上配置", ENTER),
            ("是否排除文件附件", ENTER),
            ("是否排除旧对话", "y\r"),
            ("排除多少天前的对话", ENTER),
            ("是否同步配置文件", "n\r"),
            ("是否立即同步", "y\r"),
            ("同步方式:", "手动\r"),
        ],
    );
    assert!(success, "{text}");
    let files = world.remote_files();
    assert!(files.contains("projects/beta/beta-new.jsonl"), "{text}");
    assert!(!files.contains("projects/beta/beta-old.jsonl"), "{text}");
    assert!(!laptop.has_hooks(), "{text}");
}

// ---------------------------------------------------------------------------
// On-demand sync
// ---------------------------------------------------------------------------

fn names(list: &[&str]) -> BTreeSet<String> {
    list.iter().map(|name| name.to_string()).collect()
}

/// A second device that keeps only what it uses. `local` projects exist on it.
fn used_laptop<'a>(world: &'a World, local: &[&str]) -> Device<'a> {
    let laptop = world.device("laptop");
    laptop.clone_repo(&["--filter=blob:none", "--sparse"]);
    for project in local {
        laptop.session(project, &format!("{project}-laptop"), &["laptop"]);
    }
    laptop.ok(&["scope", "used"]);
    laptop
}

#[test]
fn setup_clones_only_the_chosen_projects() {
    let world = World::new();
    world.main_device(&["alpha", "beta", "gamma", "中文项目"]);
    let mut laptop = world.device("laptop");
    laptop.repo = laptop.config.join("repo");
    laptop.session("beta", "beta-laptop", &["laptop"]);

    let (success, text) = laptop.interactive(
        &["setup"],
        &[
            ("选择同步模式", ENTER),
            ("仓库来源", ENTER),
            ("远程仓库地址", &format!("{FAKE_URL}\r")),
            ("本地备份目录", ENTER),
            ("同步范围:", &format!("{DOWN}\r")),
            ("确认以上配置", ENTER),
            // Sorted by name, so the cursor starts on alpha.
            ("还要同步哪些项目", " \r"),
            ("是否排除文件附件", ENTER),
            ("是否排除旧对话", "n\r"),
            ("是否同步配置文件", "n\r"),
            ("是否立即同步", "y\r"),
            ("同步方式:", ENTER),
        ],
    );
    assert!(success, "{text}");
    assert!(text.contains("本机已有，始终包含"), "{text}");
    assert!(laptop.has_hooks(), "{text}");
    assert_eq!(laptop.checked_out(), names(&["alpha", "beta"]));
    assert_eq!(laptop.missing_blobs(), 4, "gamma and 中文项目 stay remote");
    let config = laptop.config_text();
    assert!(config.contains("mode = \"used\""), "{config}");
    assert!(config.contains("alpha"), "{config}");
    let files = world.remote_files();
    assert!(files.contains("projects/beta/beta-laptop.jsonl"));
    assert_eq!(files.len(), 9);
}

#[test]
fn pushing_a_project_created_outside_the_scope_keeps_its_remote_history() {
    let world = World::new();
    let main = world.main_device(&["alpha", "beta"]);
    fs::create_dir_all(main.local_dir("alpha").join("memory")).unwrap();
    fs::write(main.local_dir("alpha").join("memory/MEMORY.md"), "main").unwrap();
    main.ok(&["push"]);
    let laptop = used_laptop(&world, &["beta"]);
    assert_eq!(laptop.checked_out(), names(&["beta"]));
    let before = world.remote_files();
    let alpha = world.remote_file("projects/alpha/alpha-1.jsonl");

    laptop.session("alpha", "alpha-laptop", &["new here"]);
    laptop.ok(&["push"]);

    let after = world.remote_files();
    assert!(before.is_subset(&after), "{before:?} -> {after:?}");
    assert!(after.contains("projects/alpha/alpha-laptop.jsonl"));
    assert_eq!(world.remote_file("projects/alpha/alpha-1.jsonl"), alpha);
    assert_eq!(world.remote_file("projects/alpha/memory/MEMORY.md"), "main");
}

#[test]
fn sync_merges_a_session_whose_remote_copy_was_outside_the_scope() {
    let world = World::new();
    let main = world.main_device(&["alpha", "beta"]);
    main.session("alpha", "alpha-1", &["one", "two"]);
    main.ok(&["push"]);
    let laptop = used_laptop(&world, &["beta"]);

    // An older copy of the same session: overwriting would drop "two".
    laptop.session("alpha", "alpha-1", &["one"]);
    laptop.ok(&["sync"]);

    let remote = world.remote_file("projects/alpha/alpha-1.jsonl");
    assert!(remote.contains("two"), "{remote}");
}

#[test]
fn projects_outside_the_scope_are_never_treated_as_deleted() {
    let world = World::new();
    world.main_device(&["alpha", "beta", "gamma"]);
    let laptop = used_laptop(&world, &["beta"]);
    fs::write(
        laptop.local_dir("beta").join("beta-1.jsonl"),
        world.remote_file("projects/beta/beta-1.jsonl") + "\n",
    )
    .unwrap();

    laptop.ok(&["push", "--prune"]);

    let files = world.remote_files();
    // beta-2 is in scope and really missing here, so --prune removes just that.
    assert!(!files.contains("projects/beta/beta-2.jsonl"));
    for kept in [
        "alpha/alpha-1",
        "alpha/alpha-2",
        "gamma/gamma-1",
        "gamma/gamma-2",
    ] {
        assert!(files.contains(&format!("projects/{kept}.jsonl")), "{kept}");
    }
}

#[test]
fn a_brand_new_project_can_be_pushed() {
    let world = World::new();
    world.main_device(&["alpha"]);
    let laptop = used_laptop(&world, &[]);
    laptop.session("fresh", "fresh-1", &["hi"]);
    laptop.session("新项目", "cn-1", &["你好"]);

    laptop.ok(&["push"]);

    let files = world.remote_files();
    assert!(files.contains("projects/fresh/fresh-1.jsonl"));
    assert!(files.contains("projects/新项目/cn-1.jsonl"), "{files:?}");
    assert_eq!(laptop.checked_out(), names(&["fresh", "新项目"]));
}

#[test]
fn names_differing_only_in_case_share_one_directory_safely() {
    let world = World::new();
    world.main_device(&["Alpha", "beta"]);
    let laptop = used_laptop(&world, &["beta"]);
    let before = world.remote_file("projects/Alpha/Alpha-1.jsonl");
    laptop.session("alpha", "alpha-laptop", &["hi"]);

    laptop.ok(&["push"]);

    // Only where both names mean one directory must the existing sessions be checked out.
    let one_directory = laptop.repo.join("PROJECTS").exists();
    assert_eq!(
        laptop.repo.join("projects/Alpha/Alpha-1.jsonl").exists(),
        one_directory
    );
    assert_eq!(world.remote_file("projects/Alpha/Alpha-1.jsonl"), before);
}

#[test]
fn pull_picks_up_a_local_project_that_just_appeared_on_the_remote() {
    let world = World::new();
    let main = world.main_device(&["alpha", "beta"]);
    let laptop = used_laptop(&world, &["beta", "later"]);
    main.session("later", "later-1", &["from main"]);
    main.session("alpha", "alpha-1", &["one", "changed"]);
    main.ok(&["push"]);

    laptop.ok(&["pull"]);

    assert!(laptop.local_dir("later").join("later-1.jsonl").exists());
    assert_eq!(laptop.checked_out(), names(&["beta", "later"]));
    // Pulling must not download content of projects nobody asked for.
    // Both alpha sessions, plus the older revision of alpha-1.
    assert_eq!(laptop.missing_blobs(), 3);
}

#[test]
fn switching_between_all_and_used() {
    let world = World::new();
    let main = world.main_device(&["alpha", "beta"]);
    let head = main.git(&["rev-parse", "HEAD"]);
    fs::remove_dir_all(main.local_dir("alpha")).unwrap();

    let text = main.ok(&["scope", "used"]);
    assert!(text.contains("重新克隆"), "{text}");
    assert_eq!(main.checked_out(), names(&["beta"]));
    assert_eq!(main.git(&["status", "--porcelain"]), "");

    main.ok(&["scope", "used", "--add", "alpha"]);
    assert_eq!(main.checked_out(), names(&["alpha", "beta"]));
    main.ok(&["scope", "used", "--remove", "alpha"]);
    assert_eq!(main.checked_out(), names(&["beta"]));
    let text = main.fails(&["scope", "used", "--add", "typo"]);
    assert!(text.contains("typo"), "{text}");

    main.ok(&["scope", "all"]);
    assert_eq!(main.checked_out(), names(&["alpha", "beta"]));
    assert_eq!(main.git(&["status", "--porcelain"]), "");
    assert_eq!(main.git(&["rev-parse", "HEAD"]), head);
    assert!(main.ok(&["scope"]).contains("全部项目"));
}

#[test]
fn switching_is_refused_with_uncommitted_changes() {
    let world = World::new();
    let main = world.main_device(&["alpha"]);
    fs::write(main.repo.join("projects/alpha/alpha-1.jsonl"), "edited\n").unwrap();

    let text = main.fails(&["scope", "used"]);

    assert!(text.contains("未提交"), "{text}");
    assert!(!main.config_text().contains("sync_scope"));
    assert_eq!(main.checked_out(), names(&["alpha"]));
}

#[test]
fn nothing_is_written_when_the_missing_history_cannot_be_fetched() {
    let world = World::new();
    world.main_device(&["alpha", "beta"]);
    let laptop = used_laptop(&world, &["beta"]);
    laptop.ok(&["push"]);
    let head = laptop.git(&["rev-parse", "HEAD"]);
    let session = laptop.session("alpha", "alpha-1", &["mine"]);
    world.set_online(false);

    for args in [
        &["push"][..],
        &["pull"][..],
        &["sync"][..],
        &["session", "delete", "alpha-1", "--force"][..],
        &["session", "restore", "alpha-2"][..],
    ] {
        let text = laptop.fails(args);
        let reason = match args[0] {
            "pull" | "sync" => "无法从远端获取更新",
            _ => "扩大同步范围失败",
        };
        assert!(text.contains(reason), "{args:?}: {text}");
        assert_eq!(laptop.git(&["rev-parse", "HEAD"]), head, "{args:?}");
        assert_eq!(laptop.git(&["status", "--porcelain"]), "", "{args:?}");
        assert_eq!(laptop.checked_out(), names(&["beta"]), "{args:?}");
        assert!(session.exists(), "{args:?} must keep the local session");
    }

    world.set_online(true);
    laptop.session("alpha", "alpha-1", &["one", "more"]);
    laptop.ok(&["sync"]);
    assert!(world
        .remote_files()
        .contains("projects/alpha/alpha-2.jsonl"));
}

#[test]
fn deleting_a_session_outside_the_scope_removes_the_repository_copy() {
    let world = World::new();
    world.main_device(&["alpha", "beta"]);
    let laptop = used_laptop(&world, &["beta"]);
    laptop.session("alpha", "alpha-1", &["one"]);

    laptop.ok(&["session", "delete", "alpha-1", "--force"]);

    let tracked = laptop.git(&["ls-tree", "-r", "--name-only", "HEAD", "--", "projects/"]);
    assert!(!tracked.contains("alpha-1.jsonl"), "{tracked}");
    assert!(tracked.contains("alpha-2.jsonl"), "{tracked}");
    assert!(laptop
        .git(&["show", "HEAD:.ccs/deletions.json"])
        .contains("alpha-1"));
}

#[test]
fn deletions_from_other_devices_reach_an_on_demand_device() {
    let world = World::new();
    let main = world.main_device(&["alpha", "beta"]);
    let laptop = used_laptop(&world, &["beta"]);
    laptop.ok(&["pull"]);
    let copy = laptop.local_dir("beta").join("beta-1.jsonl");
    assert!(copy.exists());

    main.ok(&["session", "delete", "beta-1", "--force"]);
    main.git(&["push", "-q", "origin", "main"]);
    laptop.ok(&["pull"]);

    assert!(!copy.exists());
}

#[test]
fn batch_cleanup_outside_the_scope_removes_the_repository_copies() {
    let world = World::new();
    let main = world.main_device(&["alpha", "beta"]);
    let untitled = |device: &Device| {
        let line = json!({"type": "system", "uuid": "u", "sessionId": "junk",
                          "cwd": device.cwd("alpha"), "timestamp": "2026-12-01T00:00:00Z"});
        let file = device.local_dir("alpha").join("junk.jsonl");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, format!("{line}\n")).unwrap();
        file
    };
    untitled(&main);
    main.ok(&["push"]);
    let laptop = used_laptop(&world, &["beta"]);
    laptop.session("alpha", "alpha-laptop", &["hi"]);
    let junk = untitled(&laptop);
    let menu: &[(&str, &str)] = &[
        ("Select a project", "alpha\r"),
        ("Cleanup [1]", "cleanup\r"),
        ("Delete all 1 filtered", "y\r"),
        ("Cleanup [0]", "exit\r"),
    ];

    world.set_online(false);
    let (success, text) = laptop.interactive(&["session", "--source", "claude"], &menu[..3]);
    assert!(!success, "{text}");
    assert!(
        junk.exists(),
        "nothing may be deleted when the scope cannot widen"
    );
    world.set_online(true);

    let (success, text) = laptop.interactive(&["session", "--source", "claude"], menu);
    assert!(success, "{text}");
    assert!(!junk.exists());
    let tracked = laptop.git(&["ls-tree", "-r", "--name-only", "HEAD", "--", "projects/"]);
    assert!(!tracked.contains("junk"), "{tracked}");
    assert!(tracked.contains("alpha-1.jsonl"), "{tracked}");
}

#[test]
fn push_rebases_over_a_project_this_device_had_never_seen() {
    let world = World::new();
    let main = world.main_device(&["alpha"]);
    let laptop = used_laptop(&world, &["shared"]);
    main.session("shared", "shared-main", &["from main"]);
    main.session("alpha", "alpha-1", &["one", "two"]);
    main.ok(&["push"]);

    laptop.ok(&["push"]);

    let files = world.remote_files();
    assert!(files.contains("projects/shared/shared-main.jsonl"));
    assert!(files.contains("projects/shared/shared-laptop.jsonl"));
    assert!(world
        .remote_file("projects/alpha/alpha-1.jsonl")
        .contains("two"));
}

#[test]
fn servers_without_partial_clone_still_get_a_small_checkout() {
    let world = World::new();
    world.main_device(&["alpha", "beta"]);
    world.git(
        &world.remote(),
        &["config", "uploadpack.allowFilter", "false"],
    );
    let laptop = used_laptop(&world, &["beta"]);
    assert_eq!(laptop.checked_out(), names(&["beta"]));
    assert_eq!(laptop.missing_blobs(), 0);

    laptop.session("alpha", "alpha-laptop", &["hi"]);
    laptop.ok(&["push"]);
    assert!(world
        .remote_files()
        .contains("projects/alpha/alpha-1.jsonl"));
}

#[test]
fn restore_finds_sessions_outside_the_scope_by_id() {
    let world = World::new();
    world.main_device(&["alpha", "beta"]);
    let laptop = used_laptop(&world, &["beta"]);

    laptop.ok(&["session", "restore", "alpha-2"]);

    // Below the directory Claude Code itself uses for the session's cwd. Another device
    // recorded that cwd, so look the directory up instead of deriving it here.
    let restored: Vec<_> = fs::read_dir(laptop.home.join(".claude/projects"))
        .unwrap()
        .map(|project| project.unwrap().path())
        .filter(|project| project.join("alpha-2.jsonl").is_file())
        .collect();
    assert_eq!(restored.len(), 1);
    let name = restored[0].file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with('-') && name.ends_with("-alpha"), "{name}");
    assert!(fs::read_to_string(restored[0].join("alpha-2.jsonl"))
        .unwrap()
        .contains("two"));
}

#[test]
fn a_partial_checkout_is_protected_even_if_the_config_says_all() {
    let world = World::new();
    world.main_device(&["alpha", "beta"]);
    let laptop = used_laptop(&world, &["beta"]);
    laptop.write_config("");
    laptop.session("alpha", "alpha-laptop", &["hi"]);

    laptop.ok(&["push"]);

    assert!(world
        .remote_files()
        .contains("projects/alpha/alpha-1.jsonl"));
    assert!(world
        .remote_files()
        .contains("projects/alpha/alpha-laptop.jsonl"));
    assert!(laptop.ok(&["scope", "--show"]).contains("scope all"));
}

#[test]
fn a_hidden_file_that_was_already_overwritten_stops_the_push() {
    let world = World::new();
    world.main_device(&["alpha", "beta"]);
    let laptop = used_laptop(&world, &["beta"]);
    fs::create_dir_all(laptop.repo.join("projects/alpha")).unwrap();
    fs::write(laptop.repo.join("projects/alpha/alpha-1.jsonl"), "lost\n").unwrap();
    laptop.session("alpha", "alpha-laptop", &["hi"]);
    let before = world.remote_files();

    // Repeating must not turn the refusal into acceptance.
    for _ in 0..2 {
        let text = laptop.fails(&["push"]);
        assert!(text.contains("alpha-1.jsonl"), "{text}");
    }
    assert_eq!(world.remote_files(), before);
}

#[test]
fn full_path_layout_uses_directory_names() {
    let world = World::new();
    let main = world.device("main");
    main.clone_repo(&[]);
    main.write_config("use_project_name_only = false\n");
    main.session("alpha", "alpha-1", &["one"]);
    main.session("beta", "beta-1", &["one"]);
    main.ok(&["push"]);
    fs::remove_dir_all(main.local_dir("alpha")).unwrap();

    main.ok(&["scope", "used"]);
    assert_eq!(main.checked_out(), names(&["-Users-main-beta"]));

    main.session("alpha", "alpha-2", &["two"]);
    main.ok(&["push"]);
    let files = world.remote_files();
    assert!(files.contains("projects/-Users-main-alpha/alpha-1.jsonl"));
    assert!(files.contains("projects/-Users-main-alpha/alpha-2.jsonl"));
}

#[test]
fn show_and_status_say_what_is_left_out() {
    let world = World::new();
    world.main_device(&["alpha", "beta", "gamma"]);
    let laptop = used_laptop(&world, &["beta"]);
    laptop.ok(&["scope", "used", "--add", "alpha"]);

    let text = laptop.ok(&["scope"]);
    assert_eq!(text, laptop.ok(&["scope", "--show"]));
    assert!(text.contains("alpha  2 个会话  已加入"), "{text}");
    assert!(text.contains("beta  2 个会话  本机已有"), "{text}");
    assert!(text.contains("未同步：gamma (2)"), "{text}");

    let text = laptop.ok(&["status"]);
    assert!(
        text.contains("4 个会话（仅同步范围内；仓库共 3 个项目"),
        "{text}"
    );
}

#[test]
fn interactive_scope_selects_projects_on_a_terminal() {
    let world = World::new();
    world.main_device(&["alpha", "beta", "gamma"]);
    let laptop = used_laptop(&world, &["beta"]);

    let (success, text) = laptop.interactive(
        &["scope"],
        &[
            ("同步范围:", ENTER),
            ("还要同步哪些项目", &format!("{DOWN}{DOWN} \r")),
        ],
    );

    assert!(success, "{text}");
    assert_eq!(laptop.checked_out(), names(&["beta", "gamma"]));
}

#[test]
fn all_mode_never_touches_sparse_checkout() {
    let world = World::new();
    let main = world.main_device(&["alpha"]);
    main.ok(&["pull"]);
    main.ok(&["session", "delete", "alpha-2", "--force"]);
    main.ok(&["sync"]);

    let git_config = fs::read_to_string(main.repo.join(".git/config")).unwrap();
    assert!(
        !git_config.to_lowercase().contains("sparse"),
        "{git_config}"
    );
    assert!(!main.repo.join(".git/info/sparse-checkout").exists());
    assert!(!main.config_text().contains("sync_scope"));
    assert!(!world
        .remote_files()
        .contains("projects/alpha/alpha-2.jsonl"));
}
