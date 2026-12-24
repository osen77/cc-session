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
