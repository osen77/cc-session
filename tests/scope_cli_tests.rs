//! End-to-end coverage for on-demand sync (`ccs scope`): the real binary, two
//! isolated devices and one local bare remote. Nothing here touches the network
//! or the user's real Claude/ccs directories.
#![cfg(unix)]

use serde_json::json;
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Looks like a real remote for the wizard, but git rewrites it to the bare repo.
const FAKE_URL: &str = "https://ccs.invalid/history.git";

struct World {
    temp: TempDir,
}

impl World {
    fn new() -> Self {
        let world = Self {
            temp: tempfile::tempdir().expect("temp dir"),
        };
        let root = world.root();
        fs::write(
            world.git_config(),
            format!(
                "[user]\n\tname = test\n\temail = test@example.invalid\n\
                 [init]\n\tdefaultBranch = main\n\
                 [uploadpack]\n\tallowFilter = true\n\
                 [url \"{}\"]\n\tinsteadOf = {FAKE_URL}\n",
                world.remote_url()
            ),
        )
        .expect("git config");
        // The update check prefers `gh`; a stub keeps every command offline.
        let bin = root.join("bin");
        fs::create_dir_all(&bin).expect("stub bin");
        let gh = bin.join("gh");
        fs::write(&gh, "#!/bin/sh\necho '{\"tag_name\":\"v0.0.1\"}'\n").expect("gh stub");
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).expect("gh mode");
        world.git(&root, &["init", "-q", "--bare", "remote.git"]);
        world
    }

    fn root(&self) -> PathBuf {
        self.temp.path().canonicalize().expect("canonical root")
    }

    fn remote(&self) -> PathBuf {
        self.root().join("remote.git")
    }

    fn remote_url(&self) -> String {
        format!("file://{}", self.remote().display())
    }

    fn git_config(&self) -> PathBuf {
        self.root().join("gitconfig")
    }

    fn isolate(&self, command: &mut Command) {
        let path = std::env::var("PATH").unwrap_or_default();
        command
            .env("GIT_CONFIG_GLOBAL", self.git_config())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env(
                "PATH",
                format!("{}:{path}", self.root().join("bin").display()),
            );
    }

    fn git_output(&self, dir: &Path, args: &[&str]) -> Output {
        let mut command = Command::new("git");
        self.isolate(&mut command);
        command
            .args(["-c", "core.quotePath=false"])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git")
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let output = self.git_output(dir, args);
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// Files under `projects/` at the tip of the remote.
    fn remote_files(&self) -> BTreeSet<String> {
        self.git(
            &self.remote(),
            &["ls-tree", "-r", "--name-only", "main", "--", "projects/"],
        )
        .lines()
        .map(str::to_string)
        .collect()
    }

    fn remote_file(&self, path: &str) -> String {
        self.git(&self.remote(), &["show", &format!("main:{path}")])
    }

    /// Simulate losing the network, then getting it back.
    fn set_online(&self, online: bool) {
        let parked = self.root().join("parked.git");
        let (from, to) = if online {
            (parked, self.remote())
        } else {
            (self.remote(), parked)
        };
        fs::rename(from, to).expect("toggle remote");
    }

    fn device(&self, name: &str) -> Device<'_> {
        let base = self.root().join(name);
        let device = Device {
            world: self,
            name: name.to_string(),
            home: base.join("home"),
            config: base.join("config"),
            repo: base.join("repo"),
        };
        fs::create_dir_all(device.home.join(".claude/projects")).expect("claude dir");
        fs::create_dir_all(&device.config).expect("config dir");
        device
    }

    /// A device holding every listed project, already pushed to the remote.
    fn main_device(&self, projects: &[&str]) -> Device<'_> {
        let device = self.device("main");
        device.clone_repo(&[]);
        for project in projects {
            device.session(project, &format!("{project}-1"), &["one"]);
            device.session(project, &format!("{project}-2"), &["two"]);
        }
        device.ok(&["push"]);
        device
    }
}

struct Device<'a> {
    world: &'a World,
    name: String,
    home: PathBuf,
    config: PathBuf,
    repo: PathBuf,
}

impl Device<'_> {
    fn clone_repo(&self, clone_args: &[&str]) {
        let url = self.world.remote_url();
        let repo = self.repo.to_str().unwrap().to_string();
        let mut args = vec!["clone", "-q"];
        args.extend(clone_args);
        args.extend([url.as_str(), repo.as_str()]);
        self.world.git(&self.world.root(), &args);
        self.write_config("");
        fs::write(
            self.config.join("state.json"),
            serde_json::to_vec_pretty(&json!({
                "sync_repo_path": self.repo,
                "has_remote": true,
                "is_cloned_repo": true,
            }))
            .unwrap(),
        )
        .expect("state");
    }

    fn write_config(&self, extra: &str) {
        fs::write(
            self.config.join("config.toml"),
            format!(
                "{extra}\n[config_sync]\ndevice_name = \"{}\"\n\
                 [session_maintenance]\nenabled = false\n",
                self.name
            ),
        )
        .expect("config.toml");
    }

    fn config_text(&self) -> String {
        fs::read_to_string(self.config.join("config.toml")).expect("read config")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ccs"));
        self.world.isolate(&mut command);
        command
            .args(args)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("CLAUDE_CODE_SYNC_CONFIG_DIR", &self.config)
            .env_remove("CCS_AUTOMATIC_HOOK")
            .env("RUST_LOG", "error")
            .env("NO_COLOR", "1")
            .current_dir(&self.home);
        command
    }

    fn run(&self, args: &[&str]) -> (bool, String) {
        let output = self
            .command(args)
            .stdin(Stdio::null())
            .output()
            .expect("run ccs");
        (
            output.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        )
    }

    fn ok(&self, args: &[&str]) -> String {
        let (success, text) = self.run(args);
        assert!(success, "ccs {args:?} failed on {}:\n{text}", self.name);
        text
    }

    fn fails(&self, args: &[&str]) -> String {
        let (success, text) = self.run(args);
        assert!(!success, "ccs {args:?} must fail on {}:\n{text}", self.name);
        text
    }

    fn cwd(&self, project: &str) -> String {
        format!("/Users/{}/{project}", self.name)
    }

    fn local_dir(&self, project: &str) -> PathBuf {
        let encoded: String = self
            .cwd(project)
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        self.home.join(".claude/projects").join(encoded)
    }

    fn session(&self, project: &str, id: &str, messages: &[&str]) -> PathBuf {
        let dir = self.local_dir(project);
        fs::create_dir_all(&dir).expect("project dir");
        let file = dir.join(format!("{id}.jsonl"));
        let mut parent: Option<String> = None;
        let mut text = String::new();
        for (index, message) in messages.iter().enumerate() {
            let uuid = format!("{id}-{index}");
            text.push_str(
                &json!({
                    "type": "user",
                    "uuid": uuid,
                    "parentUuid": parent,
                    "sessionId": id,
                    "cwd": self.cwd(project),
                    "timestamp": format!("2026-12-01T00:00:{index:02}Z"),
                    "message": {"role": "user", "content": message},
                })
                .to_string(),
            );
            text.push('\n');
            parent = Some(uuid);
        }
        fs::write(&file, text).expect("session");
        file
    }

    fn git(&self, args: &[&str]) -> String {
        self.world.git(&self.repo, args)
    }

    /// Project directories that actually hold files in the working tree.
    fn checked_out(&self) -> BTreeSet<String> {
        let Ok(entries) = fs::read_dir(self.repo.join("projects")) else {
            return BTreeSet::new();
        };
        entries
            .map(|entry| entry.unwrap())
            .filter(|entry| {
                entry.path().is_dir() && fs::read_dir(entry.path()).unwrap().next().is_some()
            })
            .map(|entry| entry.file_name().into_string().unwrap())
            .collect()
    }

    fn missing_blobs(&self) -> usize {
        self.git(&["rev-list", "--objects", "--missing=print", "HEAD"])
            .lines()
            .filter(|line| line.starts_with('?'))
            .count()
    }

    /// Drive an interactive command: each prompt is answered once, whenever it shows up.
    fn interactive(&self, args: &[&str], answers: &[(&str, &str)]) -> (bool, String) {
        let (mut master, mut slave) = (0, 0);
        let mut size = libc::winsize {
            ws_row: 50,
            ws_col: 160,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        assert_eq!(rc, 0, "openpty");
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        let mut command = self.command(args);
        command
            .env("TERM", "xterm")
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().expect("spawn interactive ccs");
        drop(command); // release the parent's copies of the slave side
        let raw = master.as_raw_fd();
        unsafe {
            let flags = libc::fcntl(raw, libc::F_GETFL);
            libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        let mut tty = fs::File::from(master);
        let (mut bytes, mut asked, mut answered) = (Vec::new(), 0, vec![false; answers.len()]);
        let deadline = Instant::now() + Duration::from_secs(90);
        let mut status = None;
        loop {
            let mut chunk = [0u8; 4096];
            let read = tty.read(&mut chunk).unwrap_or(0);
            bytes.extend_from_slice(&chunk[..read]);
            if read > 0 {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes).into_owned();
            if let Some(status) = status {
                let status: std::process::ExitStatus = status;
                assert!(
                    answered.iter().all(|done| *done),
                    "unanswered prompts {answered:?}:\n{text}"
                );
                let _ = child.wait(); // already reaped; keeps clippy satisfied
                return (status.success(), text);
            }
            if let Some(index) =
                (0..answers.len()).find(|&i| !answered[i] && text[asked..].contains(answers[i].0))
            {
                answered[index] = true;
                asked = text.len();
                std::thread::sleep(Duration::from_millis(50));
                tty.write_all(answers[index].1.as_bytes()).expect("answer");
            }
            status = child.try_wait().expect("wait");
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("interactive ccs {args:?} timed out ({answered:?}):\n{text}");
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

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
            ("是否配置自动同步", "n\r"),
        ],
    );
    assert!(success, "{text}");
    let files = world.remote_files();
    assert!(files.contains("projects/beta/beta-new.jsonl"), "{text}");
    assert!(!files.contains("projects/beta/beta-old.jsonl"), "{text}");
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
            ("是否配置自动同步", "n\r"),
        ],
    );
    assert!(success, "{text}");
    assert!(text.contains("本机已有，始终包含"), "{text}");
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

    assert!(laptop.repo.join("projects/Alpha/Alpha-1.jsonl").exists());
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
        assert!(text.contains("扩大同步范围失败"), "{args:?}: {text}");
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

    let restored = laptop.home.join(".claude/projects/alpha/alpha-2.jsonl");
    assert!(fs::read_to_string(restored).unwrap().contains("two"));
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
