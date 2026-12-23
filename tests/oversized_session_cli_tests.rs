//! Sessions above the size limit must be visible to the user without flooding the log.
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

fn ccs(temp: &TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ccs"))
        .args(["--log-file", temp.path().join("ccs.log").to_str().unwrap()])
        .args(args)
        .env("HOME", temp.path().join("home"))
        .env("USERPROFILE", temp.path().join("home"))
        .env("CLAUDE_CODE_SYNC_CONFIG_DIR", temp.path().join("config"))
        .env("GIT_CONFIG_GLOBAL", temp.path().join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("RUST_LOG")
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn write_session(path: &Path, id: &str, padding: usize) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let entry = serde_json::json!({
        "type": "user", "sessionId": id, "uuid": id, "cwd": "/work/project",
        "timestamp": "2026-08-02T00:00:00Z",
        "message": {"role": "user", "content": "x".repeat(padding)}
    });
    fs::write(path, format!("{entry}\n")).unwrap();
}

/// Isolated HOME, config and a local sync repository without a remote.
fn fixture() -> TempDir {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    let repo = temp.path().join("repo");
    fs::create_dir_all(temp.path().join("home/.claude/projects")).unwrap();
    fs::create_dir_all(&config).unwrap();
    fs::write(
        temp.path().join("gitconfig"),
        "[user]\nname = Test\nemail = test@example.com\n",
    )
    .unwrap();
    assert!(Command::new("git")
        .args(["init", "-q"])
        .arg(&repo)
        .status()
        .unwrap()
        .success());
    fs::write(
        config.join("config.toml"),
        "[session_maintenance]\nenabled = false\n[config_sync]\nenabled = false\n",
    )
    .unwrap();
    fs::write(
        config.join("state.json"),
        serde_json::json!({
            "sync_repo_path": repo, "has_remote": false,
            "is_cloned_repo": false, "last_synced_commit": null
        })
        .to_string(),
    )
    .unwrap();
    temp
}

#[test]
fn oversized_sessions_are_summarized_once_and_shown_in_push_and_status() {
    let temp = fixture();
    let project = temp.path().join("home/.claude/projects/-work-project");
    write_session(&project.join("small.jsonl"), "small", 10);
    write_session(&project.join("big-1.jsonl"), "big-1", 1 << 20);
    write_session(&project.join("big-2.jsonl"), "big-2", 1 << 20);
    write_session(
        &project.join("big-1/subagents/agent-1.jsonl"),
        "big-1",
        1 << 20,
    );

    // Within the default limit nothing is reported.
    assert!(!stdout(&ccs(&temp, &["status"])).contains("未同步"));

    stdout(&ccs(&temp, &["config", "--max-file-size-mb", "1"]));
    fs::remove_file(temp.path().join("ccs.log")).unwrap();
    let push = ccs(&temp, &["push", "--no-config"]);
    let text = stdout(&push);
    assert!(text.contains("Skipped (>1 MB): 2"), "{text}");
    assert!(text.contains("Added: 1"), "{text}");
    let log = fs::read_to_string(temp.path().join("ccs.log")).unwrap();
    assert_eq!(log.matches("跳过 2 个超过 1 MB 的文件").count(), 1, "{log}");
    assert!(!log.contains("Skipping file larger"), "{log}");
    let stderr = String::from_utf8_lossy(&push.stderr).into_owned();
    assert_eq!(stderr.matches("的文件，共").count(), 1, "{stderr}");

    let status = stdout(&ccs(&temp, &["status"]));
    assert!(status.contains("未同步: 2 个会话超过 1 MB"), "{status}");

    fs::remove_file(temp.path().join("ccs.log")).unwrap();
    stdout(&ccs(&temp, &["--debug", "status"]));
    let log = fs::read_to_string(temp.path().join("ccs.log")).unwrap();
    assert_eq!(log.matches("Skipping file larger").count(), 2, "{log}");
}

#[test]
fn max_file_size_flag_is_range_checked_and_shown() {
    let temp = fixture();
    let config = temp.path().join("config/config.toml");
    let before = fs::read(&config).unwrap();
    for invalid in ["0", "101"] {
        let output = ccs(&temp, &["config", "--max-file-size-mb", invalid]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("1–100"));
        assert_eq!(fs::read(&config).unwrap(), before);
    }
    for valid in ["1", "100", "50"] {
        stdout(&ccs(&temp, &["config", "--max-file-size-mb", valid]));
    }
    let shown = stdout(&ccs(&temp, &["config", "--show"]));
    assert!(shown.contains("52428800 bytes (50.00 MB)"), "{shown}");
    let saved = fs::read_to_string(&config).unwrap();
    assert!(saved.contains("max_file_size_bytes = 52428800"), "{saved}");
}

#[test]
fn subagent_transcripts_never_stand_in_for_their_parent_session() {
    let temp = fixture();
    let project = temp.path().join("home/.claude/projects/-work-project");
    let repo = temp.path().join("repo/projects/project");
    stdout(&ccs(&temp, &["config", "--max-file-size-mb", "1"]));
    // The parent is too large to sync; its subagents repeat its session ID.
    write_session(&project.join("parent.jsonl"), "parent", 1 << 20);
    write_session(&project.join("parent/subagents/agent-1.jsonl"), "parent", 10);
    write_session(&project.join("agent-2.jsonl"), "parent", 20);
    write_session(&project.join("other.jsonl"), "other", 10);

    let first = stdout(&ccs(&temp, &["push", "--no-config"]));
    assert!(first.contains("Added: 1"), "{first}");
    let mut names: Vec<_> = fs::read_dir(&repo)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["other.jsonl"]);

    let second = stdout(&ccs(&temp, &["push", "--no-config"]));
    assert!(second.contains("Modified: 0"), "{second}");
    assert!(second.contains("Unchanged: 1"), "{second}");
}

#[test]
fn prune_keeps_remote_copies_of_sessions_that_only_the_filter_hides() {
    let temp = fixture();
    let project = temp.path().join("home/.claude/projects/-work-project");
    let repo = temp.path().join("repo/projects/project");
    for id in ["small", "grown", "deleted"] {
        write_session(&project.join(format!("{id}.jsonl")), id, 10);
    }
    stdout(&ccs(&temp, &["push", "--no-config"]));

    // `grown` passes the limit but still exists; only `deleted` is really gone.
    stdout(&ccs(&temp, &["config", "--max-file-size-mb", "1"]));
    write_session(&project.join("grown.jsonl"), "grown", 1 << 20);
    fs::remove_file(project.join("deleted.jsonl")).unwrap();
    stdout(&ccs(&temp, &["push", "--no-config", "--prune"]));

    assert!(repo.join("small.jsonl").exists());
    assert!(repo.join("grown.jsonl").exists());
    assert!(!repo.join("deleted.jsonl").exists());
}
