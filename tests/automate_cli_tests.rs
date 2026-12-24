//! `ccs automate` without a terminal. The scheduled method is not exercised here: launchd
//! jobs are global to the user, so a test could replace the real one.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};

struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Self {
        let home = Self(tempfile::tempdir().unwrap());
        fs::create_dir_all(home.config()).unwrap();
        fs::create_dir_all(home.0.path().join(".claude")).unwrap();
        fs::write(
            home.settings_path(),
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"my-own-hook"}]}]}}"#,
        )
        .unwrap();
        // Any repository will do; without a state file every command starts the wizard.
        fs::write(
            home.config().join("state.json"),
            serde_json::json!({"sync_repo_path": home.0.path(), "has_remote": false}).to_string(),
        )
        .unwrap();
        home
    }

    fn config(&self) -> PathBuf {
        self.0.path().join("config")
    }

    fn settings_path(&self) -> PathBuf {
        self.0.path().join(".claude/settings.json")
    }

    fn settings(&self) -> String {
        fs::read_to_string(self.settings_path()).unwrap()
    }

    fn ccs(&self, args: &[&str]) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_ccs"))
            .args(args)
            .env("HOME", self.0.path())
            .env("USERPROFILE", self.0.path())
            .env("CLAUDE_CODE_SYNC_CONFIG_DIR", self.config())
            .env("RUST_LOG", "error")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {text}");
        text
    }
}

#[test]
fn hooks_alone_keep_a_device_in_sync() {
    let home = Home::new();
    home.ccs(&["hooks", "disable"]);

    let text = home.ccs(&["automate"]);
    assert!(!text.contains("claude-sync"), "{text}");
    let wrapper = PathBuf::from(env!("CARGO_BIN_EXE_ccs")).with_file_name("claude-sync");
    assert!(!wrapper.exists());
    let settings = home.settings();
    for hook in ["hook-session-start", "hook-stop", "my-own-hook"] {
        assert!(settings.contains(hook), "{hook}: {settings}");
    }
    // An earlier pause would leave the installed hooks without effect.
    assert!(!home.config().join("hooks-disabled").exists());
    assert!(home.ccs(&["automate", "--status"]).contains("已启用"));

    home.ccs(&["automate", "--uninstall"]);
    let settings = home.settings();
    assert!(!settings.contains("hook-stop"), "{settings}");
    assert!(settings.contains("my-own-hook"), "{settings}");
}
