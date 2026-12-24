//! `ccs session clean` through the real binary, in isolated homes only.

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

const OLD: &str = "2026-01-01T00:00:00Z";

struct Fixture {
    root: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            root: tempfile::tempdir().unwrap(),
        };
        fs::create_dir_all(fixture.config()).unwrap();
        fs::write(
            fixture.config().join("config.toml"),
            "use_project_name_only = true\n[session_maintenance]\nenabled = false\n",
        )
        .unwrap();
        fs::write(
            fixture.root.path().join(".gitconfig"),
            "[user]\nname = test\nemail = test@example.com\n",
        )
        .unwrap();
        fixture
    }

    /// One session of every kind that matters, plus filler that keeps `demo` large.
    fn populated() -> Self {
        let fixture = Self::new();
        fixture.session("empty", None, 0);
        fixture.session("script", Some("sdk-cli"), 2);
        fixture.session("long-script", Some("sdk-ts"), 8);
        fixture.session("kept", Some("sdk-cli"), 2);
        fixture.session("running", Some("sdk-cli"), 2);
        fixture.session("recent", Some("sdk-cli"), 2);
        let recent = fixture.path("recent");
        fs::File::options()
            .write(true)
            .open(recent)
            .unwrap()
            .set_modified(SystemTime::now())
            .unwrap();
        fixture.session("titled", Some("sdk-cli"), 2);
        let titled = fixture.path("titled");
        let mut content = fs::read_to_string(&titled).unwrap();
        content.push_str(&line(
            json!({"type": "custom-title", "customTitle": "mine", "sessionId": "titled"}),
        ));
        write_old(&titled, &content);
        for index in 0..3 {
            fixture.session(&format!("work-{index}"), Some("cli"), 8);
        }
        let sidecar = fixture.project().join("script");
        fs::create_dir_all(sidecar.join("subagents")).unwrap();
        fs::create_dir_all(sidecar.join("tool-results")).unwrap();
        write_old(
            &sidecar.join("subagents/agent-x.jsonl"),
            &message("script", Some("sdk-cli"), 0),
        );
        write_old(&sidecar.join("tool-results/out.txt"), "output");
        fixture.ok(&["session", "keep", "kept"]);
        fixture
    }

    fn config(&self) -> PathBuf {
        self.root.path().join("config")
    }

    fn project(&self) -> PathBuf {
        self.root.path().join(".claude/projects/-work-demo")
    }

    fn path(&self, id: &str) -> PathBuf {
        self.project().join(format!("{id}.jsonl"))
    }

    fn session(&self, id: &str, entrypoint: Option<&str>, messages: usize) {
        fs::create_dir_all(self.project()).unwrap();
        let content = if messages == 0 {
            line(json!({"type": "mode", "sessionId": id, "cwd": "/work/demo", "timestamp": OLD}))
        } else {
            (0..messages)
                .map(|index| message(id, entrypoint, index))
                .collect()
        };
        write_old(&self.path(id), &content);
    }

    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ccs"))
            .args(args)
            .env("HOME", self.root.path())
            .env("USERPROFILE", self.root.path())
            .env("CLAUDE_CODE_SYNC_CONFIG_DIR", self.config())
            .env("CLAUDE_CODE_SESSION_ID", "running")
            .env_remove("CODEX_HOME")
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args, &[]);
        assert!(
            output.status.success(),
            "{args:?}\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.ok(args)).unwrap()
    }

    /// Every file below the projects directory with its content.
    fn snapshot(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files: Vec<_> = walkdir::WalkDir::new(self.root.path().join(".claude"))
            .into_iter()
            .map(Result::unwrap)
            .filter(|entry| entry.file_type().is_file())
            .map(|entry| (entry.path().to_path_buf(), fs::read(entry.path()).unwrap()))
            .collect();
        files.sort();
        files
    }

    fn recycled_files(&self) -> usize {
        walkdir::WalkDir::new(self.config().join("session-recycle"))
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file())
            .count()
    }

    fn repo(&self) -> PathBuf {
        self.root.path().join("repo")
    }

    /// Set up a local sync repository and push the sessions into it.
    fn synced(&self) {
        fs::create_dir_all(self.repo()).unwrap();
        self.git(&["init", "-q", "-b", "main"]);
        fs::write(self.repo().join("README.md"), "sync").unwrap();
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", "init"]);
        fs::write(
            self.config().join("state.json"),
            json!({"sync_repo_path": self.repo(), "has_remote": false}).to_string(),
        )
        .unwrap();
        self.ok(&["push"]);
        assert!(self.repo_copy("script").exists());
    }

    fn repo_copy(&self, id: &str) -> PathBuf {
        self.repo().join(format!("projects/demo/{id}.jsonl"))
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(self.repo())
            .env("HOME", self.root.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn commits(&self) -> usize {
        self.git(&["rev-list", "--count", "HEAD"])
            .trim()
            .parse()
            .unwrap()
    }

    fn tombstones(&self) -> Vec<String> {
        let Ok(content) = fs::read(self.repo().join(".ccs/deletions.json")) else {
            return Vec::new();
        };
        let registry: Value = serde_json::from_slice(&content).unwrap();
        registry["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|record| record["session_id"].as_str().unwrap().to_string())
            .collect()
    }
}

fn line(value: Value) -> String {
    format!("{value}\n")
}

fn message(id: &str, entrypoint: Option<&str>, index: usize) -> String {
    let role = if index.is_multiple_of(2) {
        "user"
    } else {
        "assistant"
    };
    line(json!({
        "type": role, "uuid": format!("{id}-{index}"), "sessionId": id, "cwd": "/work/demo",
        "entrypoint": entrypoint, "timestamp": OLD,
        "message": {"role": role, "content": format!("message {index}")},
    }))
}

fn write_old(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(30 * 24 * 3600))
        .unwrap();
}

#[test]
fn without_a_terminal_nothing_changes_unless_yes_is_given() {
    let fixture = Fixture::populated();
    let before = fixture.snapshot();
    let state = fs::read(fixture.config().join("session-maintenance.json")).unwrap();

    for args in [
        &["session", "clean"][..],
        &["session", "clean", "--dry-run"],
        &["session", "clean", "--dry-run", "--yes"],
        &["session", "clean", "--json"],
        &["session", "clean", "--remote"],
    ] {
        fixture.ok(args);
        assert_eq!(fixture.snapshot(), before, "{args:?}");
        assert_eq!(
            fs::read(fixture.config().join("session-maintenance.json")).unwrap(),
            state
        );
        assert_eq!(fixture.recycled_files(), 0);
    }

    let preview = fixture.json(&["session", "clean", "--json"]);
    assert_eq!(preview["executed"], false);
    assert_eq!(preview["selected"]["sessions"], 2);
    let offered: Vec<_> = preview["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| {
            (
                group["category"].as_str().unwrap(),
                group["session_ids"].clone(),
            )
        })
        .collect();
    assert_eq!(
        offered,
        [
            ("empty", json!(["empty"])),
            ("script_short", json!(["script"])),
            ("script_long", json!(["long-script"])),
        ]
    );
    let protected = preview["protected"].as_array().unwrap();
    for reason in ["current", "keep", "custom_title", "recent"] {
        assert!(
            protected.contains(&json!({"reason": reason, "sessions": 1})),
            "{reason}: {protected:?}"
        );
    }
}

#[test]
fn yes_cleans_only_default_groups_and_restore_brings_everything_back() {
    // Second round: the copy path used between volumes.
    for env in [&[][..], &[("CCS_TEST_MAINTENANCE_FORCE_COPY", "1")]] {
        let fixture = Fixture::populated();
        let before = fixture.snapshot();

        let output = fixture.run(&["session", "clean", "--yes", "--json"], env);
        assert!(output.status.success(), "{output:?}");
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["result"]["recycled"], 2);
        assert_eq!(result["result"]["failed"], json!([]));

        assert!(!fixture.path("empty").exists());
        assert!(!fixture.path("script").exists());
        assert!(!fixture.project().join("script").exists());
        for id in ["long-script", "kept", "running", "recent", "titled"] {
            assert!(fixture.path(id).exists(), "{id}");
        }
        assert_eq!(fixture.recycled_files(), 4);

        for id in ["empty", "script"] {
            let output = fixture.run(&["session", "restore", id], env);
            assert!(output.status.success(), "{output:?}");
        }
        assert_eq!(fixture.snapshot(), before);
        assert_eq!(fixture.recycled_files(), 0);

        // Restoring marks the session as wanted.
        let again = fixture.json(&["session", "clean", "--json"]);
        assert_eq!(again["selected"]["sessions"], 0);
    }
}

#[test]
fn project_and_source_filters_limit_the_selection() {
    let fixture = Fixture::populated();
    let count = |args: &[&str]| {
        fixture.json(&[&["session"], args].concat())["selected"]["sessions"].clone()
    };
    assert_eq!(count(&["clean", "--json", "-p", "demo"]), 2);
    assert_eq!(count(&["clean", "--json", "-p", "other"]), 0);
    assert_eq!(count(&["-s", "codex", "clean", "--json"]), 0);
    let agy = fixture.run(&["session", "-s", "agy", "clean", "--yes"], &[]);
    assert!(!agy.status.success());
}

#[test]
fn named_sessions_are_cleaned_despite_a_title_but_not_other_protection() {
    let fixture = Fixture::populated();
    let before = fixture.snapshot();
    let typo = fixture.run(&["session", "clean", "titled", "no-such", "--yes"], &[]);
    assert!(!typo.status.success());
    assert!(String::from_utf8_lossy(&typo.stderr).contains("no-such"));
    fixture.ok(&["session", "clean", "titled"]);
    assert_eq!(fixture.snapshot(), before);

    let args = [
        "session", "clean", "titled", "work-0", "kept", "recent", "running", "--yes",
    ];
    let output = fixture.run(&args, &[("CLAUDE_CODE_SESSION_ID", "running")]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(stdout.contains("已标记保留 1"), "{stdout}");
    for gone in ["titled", "work-0"] {
        assert!(!fixture.path(gone).exists(), "{gone}");
    }
    for stays in ["kept", "recent", "running", "script", "empty", "work-1"] {
        assert!(fixture.path(stays).exists(), "{stays}");
    }
    fixture.ok(&["session", "restore", "titled"]);
    assert!(fixture.path("titled").exists());
}

#[test]
fn too_little_space_stops_before_anything_moves() {
    let fixture = Fixture::populated();
    let before = fixture.snapshot();
    let output = fixture.run(
        &["session", "clean", "--yes"],
        &[
            ("CCS_TEST_MAINTENANCE_FORCE_COPY", "1"),
            ("CCS_TEST_MAINTENANCE_FREE_BYTES", "1000"),
        ],
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("空间不足"));
    assert_eq!(fixture.snapshot(), before);
    assert_eq!(fixture.recycled_files(), 0);
}

#[test]
fn a_local_clean_is_not_undone_by_the_next_pull() {
    let fixture = Fixture::populated();
    // Same messages, different bytes: what pushing from another version leaves behind.
    fixture.synced();
    let copy = fixture.repo_copy("script");
    let mut content = fs::read_to_string(&copy).unwrap();
    content.push_str(&line(json!({"type": "summary", "sessionId": "script"})));
    fs::write(&copy, content).unwrap();
    fixture.git(&["commit", "-qam", "normalize"]);
    let commits = fixture.commits();

    fixture.ok(&["session", "clean", "--yes"]);
    assert_eq!(fixture.commits(), commits);
    assert!(copy.exists());
    fixture.ok(&["pull"]);
    assert!(!fixture.path("script").exists());

    // A copy that was continued elsewhere is new content and must come back.
    let mut content = fs::read_to_string(&copy).unwrap();
    content.push_str(&message("script", Some("sdk-cli"), 9));
    fs::write(&copy, content).unwrap();
    fixture.git(&["commit", "-qam", "continued"]);
    fixture.ok(&["pull"]);
    assert!(fixture.path("script").exists());
}

#[test]
fn remote_clean_is_one_commit_and_restore_survives_the_next_pull() {
    let fixture = Fixture::populated();
    fixture.synced();
    write_old(
        &fixture.repo().join("projects/demo/agent-1.jsonl"),
        &message("script", Some("sdk-cli"), 0),
    );
    fixture.git(&["add", "-A"]);
    fixture.git(&["commit", "-qm", "agent"]);
    let commits = fixture.commits();

    fixture.ok(&["session", "clean", "--yes", "--remote"]);
    assert_eq!(fixture.commits(), commits + 1);
    assert_eq!(fixture.git(&["status", "--porcelain"]), "");
    assert!(!fixture.repo_copy("script").exists());
    assert!(!fixture.repo().join("projects/demo/agent-1.jsonl").exists());
    assert!(fixture.repo_copy("long-script").exists());
    let mut tombstones = fixture.tombstones();
    tombstones.sort();
    assert_eq!(tombstones, ["empty", "script"]);

    fixture.ok(&["session", "restore", "script"]);
    assert_eq!(fixture.tombstones(), ["empty"]);
    assert_eq!(fixture.git(&["status", "--porcelain"]), "");
    fixture.ok(&["pull"]);
    assert!(fixture.path("script").exists());
    assert!(fixture
        .project()
        .join("script/tool-results/out.txt")
        .exists());
}
