//! The interface language: Chinese by default, switchable in the configuration or per run.

use std::process::{Command, Output};
use tempfile::TempDir;

fn ccs(config: &TempDir, lang: Option<&str>, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ccs"));
    command
        .args(args)
        .env("CLAUDE_CODE_SYNC_CONFIG_DIR", config.path())
        .env("HOME", config.path())
        .env_remove("CCS_LANG");
    if let Some(lang) = lang {
        command.env("CCS_LANG", lang);
    }
    command.output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn help_is_chinese_until_switched_to_english() {
    let config = TempDir::new().unwrap();
    let help = text(&ccs(&config, None, &["--help"]).stdout);
    assert!(help.contains("用法: ccs"), "{help}");
    assert!(help.contains("把本机会话推送到同步仓库"), "{help}");
    for english in ["Usage", "Commands:", "Options:", "Print"] {
        assert!(!help.contains(english), "{english} left in: {help}");
    }

    let switched = ccs(&config, None, &["config", "--language", "en"]);
    assert!(switched.status.success());
    let help = text(&ccs(&config, None, &["session", "--help"]).stdout);
    assert!(help.contains("Usage: ccs session"), "{help}");

    // The variable wins for one run and leaves the setting alone.
    let help = text(&ccs(&config, Some("zh"), &["--help"]).stdout);
    assert!(help.contains("用法: ccs"), "{help}");
    let help = text(&ccs(&config, None, &["--help"]).stdout);
    assert!(help.contains("Usage: ccs"), "{help}");
}

#[test]
fn argument_errors_are_chinese_and_keep_stream_and_exit_code() {
    let config = TempDir::new().unwrap();
    let output = ccs(&config, None, &["push", "--foo"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let error = text(&output.stderr);
    assert!(error.contains("错误: 不支持的参数 '--foo'"), "{error}");
}

#[test]
fn unreadable_configuration_does_not_break_help() {
    let config = TempDir::new().unwrap();
    std::fs::write(config.path().join("config.toml"), "language = [broken").unwrap();
    let output = ccs(&config, None, &["--help"]);
    assert!(output.status.success());
    assert!(text(&output.stdout).contains("用法: ccs"));
}

/// Command output follows the language, JSON does not.
#[test]
fn output_follows_the_language_but_json_stays_the_same() {
    let config = TempDir::new().unwrap();
    let run = |lang, args: &[&str]| {
        let output = ccs(&config, Some(lang), args);
        text(&output.stdout) + &text(&output.stderr)
    };
    let chinese = |text: &str| text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
    for args in [
        &["config", "--show"][..],
        &["session", "projects"],
        &["session", "clean", "--dry-run"],
        &["session", "maintain", "--status"],
        &["session", "ignore", "--list"],
        &["session", "show", "missing"],
        &["schedule", "show"],
        &["hooks", "show"],
        &["hooks", "status"],
        &["automate", "--status"],
        &["status"],
        &["history", "list"],
        &["unlock-delete", "--status"],
    ] {
        let (zh, en) = (run("zh", args), run("en", args));
        assert!(chinese(&zh), "{args:?} in Chinese: {zh}");
        assert!(!chinese(&en), "{args:?} in English: {en}");
    }
    let json = &["session", "clean", "--dry-run", "--json"];
    assert_eq!(
        text(&ccs(&config, Some("zh"), json).stdout),
        text(&ccs(&config, Some("en"), json).stdout)
    );
}

/// Routine log lines belong in the log file; the terminal gets them only on request.
#[test]
fn routine_log_lines_stay_out_of_the_terminal() {
    let config = TempDir::new().unwrap();
    let log = config.path().join("ccs.log");
    let log = log.to_str().unwrap();
    let args = ["--log-file", log, "session", "projects"];
    let output = ccs(&config, None, &args);
    assert!(output.status.success());
    assert_eq!(text(&output.stderr), "");
    assert!(std::fs::read_to_string(log)
        .unwrap()
        .contains("logger initialized"));

    let debug = ccs(&config, None, &["--debug", "session", "projects"]);
    assert!(text(&debug.stderr).contains("logger initialized"));
}
