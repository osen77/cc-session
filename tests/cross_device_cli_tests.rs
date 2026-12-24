//! What two devices must never lose to each other: memory edits, deletions, sessions
//! left out by a device's own filters.
#![cfg(unix)]

mod two_devices;

use std::fs;
use std::path::PathBuf;
use two_devices::*;

fn memory(device: &Device<'_>, file: &str) -> PathBuf {
    device.local_dir("alpha").join("memory").join(file)
}

fn write_memory(device: &Device<'_>, file: &str, text: &str) {
    fs::create_dir_all(device.local_dir("alpha").join("memory")).unwrap();
    fs::write(memory(device, file), text).unwrap();
}

fn read_memory(device: &Device<'_>, file: &str) -> String {
    fs::read_to_string(memory(device, file)).unwrap()
}

/// Two devices that both have project alpha and the same `note.md`.
fn two(world: &World) -> (Device<'_>, Device<'_>) {
    let main = world.device("main");
    main.clone_repo(&[]);
    main.session("alpha", "alpha-1", &["one"]);
    write_memory(&main, "note.md", "v1");
    main.ok(&["sync"]);
    let laptop = world.device("laptop");
    laptop.clone_repo(&[]);
    laptop.session("alpha", "alpha-laptop", &["hi"]);
    laptop.ok(&["sync"]);
    assert_eq!(read_memory(&laptop, "note.md"), "v1");
    (main, laptop)
}

#[test]
fn a_local_memory_edit_survives_sync_and_reaches_the_other_device() {
    let world = World::new();
    let (main, laptop) = two(&world);

    write_memory(&main, "note.md", "v2 from main");
    main.ok(&["sync"]);
    assert_eq!(read_memory(&main, "note.md"), "v2 from main");
    laptop.ok(&["sync"]);
    assert_eq!(read_memory(&laptop, "note.md"), "v2 from main");
}

#[test]
fn a_local_memory_edit_survives_without_any_sync_record() {
    let world = World::new();
    let (main, laptop) = two(&world);
    write_memory(&laptop, "note.md", "v2 from laptop");
    laptop.ok(&["sync"]);

    // Devices upgrading from a version without the record: main is outdated, laptop edited.
    write_memory(&laptop, "note.md", "v3 from laptop");
    for device in [&main, &laptop] {
        fs::remove_file(device.config.join("memory-sync.json")).unwrap();
        device.ok(&["sync"]);
    }
    assert_eq!(read_memory(&main, "note.md"), "v2 from laptop");
    assert_eq!(read_memory(&laptop, "note.md"), "v3 from laptop");
    assert_eq!(
        world.remote_file("projects/alpha/memory/note.md"),
        "v3 from laptop"
    );
}

#[test]
fn an_outdated_device_does_not_push_its_memory_over_newer_files() {
    let world = World::new();
    let (main, laptop) = two(&world);
    write_memory(&laptop, "note.md", "v2 from laptop");
    write_memory(&laptop, "new.md", "new from laptop");
    laptop.ok(&["sync"]);

    // Pushing alone catches up with the remote without touching the local files.
    for round in ["r1", "r2"] {
        main.session("alpha", round, &["more"]);
        main.ok(&["push"]);
    }
    assert_eq!(
        world.remote_file("projects/alpha/memory/note.md"),
        "v2 from laptop"
    );
    assert_eq!(
        world.remote_file("projects/alpha/memory/new.md"),
        "new from laptop"
    );
    main.ok(&["sync"]);
    assert_eq!(read_memory(&main, "note.md"), "v2 from laptop");
    assert_eq!(read_memory(&main, "new.md"), "new from laptop");
}

#[test]
fn a_deleted_memory_file_stays_deleted() {
    let world = World::new();
    let (main, _laptop) = two(&world);
    fs::remove_file(memory(&main, "note.md")).unwrap();
    main.ok(&["sync"]);
    assert!(!memory(&main, "note.md").exists());
    assert!(!world
        .remote_files()
        .contains("projects/alpha/memory/note.md"));
}

#[test]
fn memory_edited_on_both_devices_keeps_the_local_edit_and_says_so() {
    let world = World::new();
    let (main, laptop) = two(&world);
    write_memory(&laptop, "note.md", "laptop edit");
    laptop.ok(&["sync"]);
    write_memory(&main, "note.md", "main edit");
    let output = main.ok(&["sync"]);
    assert!(output.contains("alpha/memory/note.md"), "{output}");
    assert_eq!(read_memory(&main, "note.md"), "main edit");
    // The user was told, so the kept edit now counts as the newer one.
    assert_eq!(
        world.remote_file("projects/alpha/memory/note.md"),
        "main edit"
    );
}

#[test]
fn memory_lines_added_on_both_devices_are_all_kept() {
    let world = World::new();
    let (main, laptop) = two(&world);
    write_memory(&laptop, "note.md", "v1\nfrom laptop\n");
    laptop.ok(&["sync"]);
    write_memory(&main, "note.md", "v1\nfrom main\n");
    let output = main.ok(&["sync"]);
    assert!(output.contains("已合并"), "{output}");
    laptop.ok(&["sync"]);
    for device in [&main, &laptop] {
        assert_eq!(
            read_memory(device, "note.md"),
            "v1\nfrom main\nfrom laptop\n"
        );
    }
}

#[test]
fn leftover_subagent_transcripts_are_removed_only_from_the_repository() {
    let world = World::new();
    let (main, laptop) = two(&world);
    let local = main.local_dir("alpha").join("agent-old.jsonl");
    fs::write(&local, "{}\n").unwrap();
    let project = main.repo.join("projects/alpha");
    fs::create_dir_all(project.join("alpha-1/subagents")).unwrap();
    fs::write(project.join("agent-old.jsonl"), "{}\n").unwrap();
    fs::write(project.join("alpha-1/subagents/agent-new.jsonl"), "{}\n").unwrap();
    let clean = ["session", "clean", "--repo-subagents"];

    // Uncommitted changes must not end up in the cleanup commit.
    let output = main.fails(&[&clean[..], &["--yes"]].concat());
    assert!(output.contains("未提交"), "{output}");
    world.git(&main.repo, &["add", "-A"]);
    world.git(&main.repo, &["commit", "-qm", "old version"]);

    assert!(main.ok(&clean).contains("2 个"));
    assert!(project.join("agent-old.jsonl").exists());
    main.ok(&[&clean[..], &["--yes"]].concat());
    main.ok(&["sync"]);
    let files = world.remote_files();
    assert!(!files.iter().any(|file| file.contains("agent-")), "{files:?}");
    assert!(files.contains("projects/alpha/alpha-1.jsonl"));
    assert!(local.exists());
    laptop.ok(&["sync"]);
    assert!(laptop.local_dir("alpha").join("alpha-1.jsonl").exists());
}

fn delete_in_registry(world: &World, device: &Device<'_>, id: &str, deleted_at: &str) {
    let registry = device.repo.join(".ccs");
    fs::create_dir_all(&registry).unwrap();
    fs::write(
        registry.join("deletions.json"),
        serde_json::json!({"version": 1, "records": [{
            "session_id": id,
            "repo_relative_path": format!("projects/alpha/{id}.jsonl"),
            "project_name": "alpha",
            "source": "claude",
            "deleted_at": deleted_at,
            "device": "elsewhere",
            "reason": "explicit",
        }]})
        .to_string(),
    )
    .unwrap();
    world.git(&device.repo, &["add", "-A"]);
    world.git(&device.repo, &["commit", "-qm", "delete"]);
}

#[test]
fn a_deleted_session_left_in_the_repository_does_not_come_back() {
    let world = World::new();
    let (main, _laptop) = two(&world);
    delete_in_registry(&world, &main, "alpha-1", "2026-12-20T00:00:00Z");
    let local = main.local_dir("alpha").join("alpha-1.jsonl");
    for _ in 0..2 {
        let output = main.ok(&["pull"]);
        assert!(!local.exists());
        assert!(!output.contains("alpha-1.jsonl"), "{output}");
    }
}

#[test]
fn a_session_continued_after_its_deletion_is_kept() {
    let world = World::new();
    let (main, _laptop) = two(&world);
    // The fixture's messages are from 2026-12-01.
    delete_in_registry(&world, &main, "alpha-1", "2026-11-01T00:00:00Z");
    main.ok(&["pull"]);
    assert!(main.local_dir("alpha").join("alpha-1.jsonl").exists());
}

#[test]
fn restoring_a_deleted_session_is_permanent_and_never_overwrites() {
    let world = World::new();
    let (main, _laptop) = two(&world);
    delete_in_registry(&world, &main, "alpha-1", "2026-12-20T00:00:00Z");
    let local = main.local_dir("alpha").join("alpha-1.jsonl");
    main.ok(&["pull"]);
    assert!(!local.exists());

    main.ok(&["session", "restore", "alpha-1"]);
    assert!(fs::read_to_string(&local).unwrap().contains("one"));
    main.ok(&["pull"]);
    assert!(local.exists());
}

#[test]
fn sessions_excluded_by_local_filters_do_not_stop_sync() {
    let world = World::new();
    let (main, laptop) = two(&world);
    main.ok(&["sync"]);
    let file = main.local_dir("alpha").join("alpha-1.jsonl");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(90 * 24 * 60 * 60);
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(old)
        .unwrap();
    main.write_config("exclude_older_than_days = 30\n");
    main.session("alpha", "alpha-new", &["new"]);

    let output = main.ok(&["sync"]);
    assert!(output.contains("excluded by local filters"), "{output}");
    let files = world.remote_files();
    assert!(files.contains("projects/alpha/alpha-new.jsonl"));
    assert!(files.contains("projects/alpha/alpha-1.jsonl"));
    // Hidden is not missing: restore must not offer to write over it.
    let output = main.ok(&["session", "restore"]);
    assert!(!output.contains("alpha-1"), "{output}");
    laptop.ok(&["sync"]);
}

#[test]
fn namesake_projects_do_not_stop_sync() {
    let world = World::new();
    let (main, laptop) = two(&world);
    // A second project called alpha on this device only.
    let twin = main.home.join(".claude/projects/-elsewhere-alpha");
    fs::create_dir_all(&twin).unwrap();
    fs::write(
        twin.join("twin.jsonl"),
        "{\"type\":\"user\",\"uuid\":\"t\",\"sessionId\":\"twin\",\"cwd\":\"/elsewhere/alpha\",\"timestamp\":\"2026-12-01T00:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"t\"}}\n",
    )
    .unwrap();
    laptop.session("alpha", "from-laptop", &["new"]);
    laptop.ok(&["sync"]);

    // Two candidates and a cwd of another device: skipped and reported, not guessed.
    let output = main.ok(&["sync"]);
    assert!(output.contains("share the name): alpha"), "{output}");
    assert!(!twin.join("from-laptop.jsonl").exists());
    let files = world.remote_files();
    assert!(files.contains("projects/alpha/twin.jsonl"), "{files:?}");
    assert!(files.contains("projects/alpha/from-laptop.jsonl"));

    // Not here, yet not deleted here either: even a forced prune keeps it.
    main.ok(&["push", "--prune"]);
    assert!(world
        .remote_files()
        .contains("projects/alpha/from-laptop.jsonl"));
}

#[test]
fn sessions_active_at_the_same_moment_are_listed_in_a_fixed_order() {
    let world = World::new();
    let device = world.device("main");
    device.write_config("");
    let ids: Vec<String> = (0..12).map(|i| format!("same-{i:02}")).collect();
    for id in ids.iter().rev() {
        device.session("alpha", id, &[id]);
    }
    let output = device.ok(&["session", "list"]);
    let positions: Vec<_> = ids.iter().map(|id| output.find(id).expect(id)).collect();
    assert!(positions.is_sorted(), "{output}");
}

#[cfg(unix)]
#[test]
fn overview_shows_new_prompts_after_reusing_old_ones() {
    let world = World::new();
    let (main, _) = two(&world);
    main.session("alpha", "alpha-1", &["the very first prompt"]);
    // Files that changed a moment ago are not remembered.
    std::thread::sleep(std::time::Duration::from_millis(4100));

    let first = main.ok(&["session", "overview", "--json"]);
    assert!(first.contains("the very first prompt"), "{first}");
    let kept = fs::read_to_string(main.config.join("recent-messages.json")).unwrap();
    assert!(kept.contains("the very first prompt"), "{kept}");
    let again = main.ok(&["session", "overview", "--json"]);
    assert!(again.contains("the very first prompt"), "{again}");

    main.session("alpha", "alpha-1", &["the very first prompt", "a brand new prompt"]);
    let changed = main.ok(&["session", "overview", "--json"]);
    assert!(changed.contains("a brand new prompt"), "{changed}");
}
