//! Two isolated devices syncing through one local bare remote, driven by the real binary.
#![allow(dead_code)] // each test binary uses its own part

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
pub const FAKE_URL: &str = "https://ccs.invalid/history.git";

pub struct World {
    pub temp: TempDir,
}

impl World {
    pub fn new() -> Self {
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

    pub fn root(&self) -> PathBuf {
        self.temp.path().canonicalize().expect("canonical root")
    }

    pub fn remote(&self) -> PathBuf {
        self.root().join("remote.git")
    }

    pub fn remote_url(&self) -> String {
        format!("file://{}", self.remote().display())
    }

    pub fn git_config(&self) -> PathBuf {
        self.root().join("gitconfig")
    }

    pub fn isolate(&self, command: &mut Command) {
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

    pub fn git_output(&self, dir: &Path, args: &[&str]) -> Output {
        let mut command = Command::new("git");
        self.isolate(&mut command);
        command
            .args(["-c", "core.quotePath=false"])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git")
    }

    pub fn git(&self, dir: &Path, args: &[&str]) -> String {
        let output = self.git_output(dir, args);
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// Files under `projects/` at the tip of the remote.
    pub fn remote_files(&self) -> BTreeSet<String> {
        self.git(
            &self.remote(),
            &["ls-tree", "-r", "--name-only", "main", "--", "projects/"],
        )
        .lines()
        .map(str::to_string)
        .collect()
    }

    pub fn remote_file(&self, path: &str) -> String {
        self.git(&self.remote(), &["show", &format!("main:{path}")])
    }

    /// Simulate losing the network, then getting it back.
    pub fn set_online(&self, online: bool) {
        let parked = self.root().join("parked.git");
        let (from, to) = if online {
            (parked, self.remote())
        } else {
            (self.remote(), parked)
        };
        fs::rename(from, to).expect("toggle remote");
    }

    pub fn device(&self, name: &str) -> Device<'_> {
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
    pub fn main_device(&self, projects: &[&str]) -> Device<'_> {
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

pub struct Device<'a> {
    pub world: &'a World,
    pub name: String,
    pub home: PathBuf,
    pub config: PathBuf,
    pub repo: PathBuf,
}

impl Device<'_> {
    pub fn clone_repo(&self, clone_args: &[&str]) {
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

    pub fn write_config(&self, extra: &str) {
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

    pub fn config_text(&self) -> String {
        fs::read_to_string(self.config.join("config.toml")).expect("read config")
    }

    pub fn command(&self, args: &[&str]) -> Command {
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

    pub fn run(&self, args: &[&str]) -> (bool, String) {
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

    pub fn ok(&self, args: &[&str]) -> String {
        let (success, text) = self.run(args);
        assert!(success, "ccs {args:?} failed on {}:\n{text}", self.name);
        text
    }

    pub fn fails(&self, args: &[&str]) -> String {
        let (success, text) = self.run(args);
        assert!(!success, "ccs {args:?} must fail on {}:\n{text}", self.name);
        text
    }

    pub fn has_hooks(&self) -> bool {
        fs::read_to_string(self.home.join(".claude/settings.json"))
            .is_ok_and(|settings| settings.contains("hook-stop"))
    }

    pub fn cwd(&self, project: &str) -> String {
        format!("/Users/{}/{project}", self.name)
    }

    pub fn local_dir(&self, project: &str) -> PathBuf {
        let encoded: String = self
            .cwd(project)
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        self.home.join(".claude/projects").join(encoded)
    }

    pub fn session(&self, project: &str, id: &str, messages: &[&str]) -> PathBuf {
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

    pub fn git(&self, args: &[&str]) -> String {
        self.world.git(&self.repo, args)
    }

    /// Project directories that actually hold files in the working tree.
    pub fn checked_out(&self) -> BTreeSet<String> {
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

    pub fn missing_blobs(&self) -> usize {
        self.git(&["rev-list", "--objects", "--missing=print", "HEAD"])
            .lines()
            .filter(|line| line.starts_with('?'))
            .count()
    }

    /// Drive an interactive command: each prompt is answered once, whenever it shows up.
    pub fn interactive(&self, args: &[&str], answers: &[(&str, &str)]) -> (bool, String) {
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
