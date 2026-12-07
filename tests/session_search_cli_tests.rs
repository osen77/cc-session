//! End-to-end checks for `ccs session search` through the real CLI: tool-input matching,
//! session-level `-n`, the no-match fallback, the deep tool-output pass and the text
//! index staying under the isolated config dir.

use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

struct Fixture {
    home: TempDir,
    config: TempDir,
    cwd: TempDir,
}

fn line(session: &str, cwd: &str, ts: &str, kind: &str, content: &str) -> String {
    format!(
        r#"{{"type":"{kind}","sessionId":"{session}","cwd":"{cwd}","timestamp":"{ts}","message":{{"role":"{kind}","content":{content}}}}}"#
    )
}

fn write_session(home: &Path, project: &str, cwd: &str, session: &str, lines: &[String]) {
    let dir = home.join(".claude/projects").join(project);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(format!("{session}.jsonl")),
        lines.join("\n") + "\n",
    )
    .unwrap();
}

fn fixture() -> Fixture {
    let home = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    // Not a maintenance test: keep fixtures visible.
    fs::write(
        config.path().join("config.toml"),
        "[session_maintenance]\nenabled = false\n",
    )
    .unwrap();
    let alpha_cwd = cwd.path().join("alpha");
    fs::create_dir_all(&alpha_cwd).unwrap();
    let alpha_cwd = alpha_cwd.to_string_lossy().to_string();

    // Session whose only trace of the release script is the Bash command it ran, plus
    // an error that only shows up in the tool output.
    write_session(
        home.path(),
        "-alpha",
        &alpha_cwd,
        "aaaa1111-cmd",
        &[
            line(
                "aaaa1111-cmd",
                &alpha_cwd,
                "2026-08-02T00:00:00Z",
                "user",
                r#""ship the build please, fix any mismatch""#,
            ),
            line(
                "aaaa1111-cmd",
                &alpha_cwd,
                "2026-08-02T00:00:01Z",
                "assistant",
                r#"[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"python3 release.py push --all"}}]"#,
            ),
            line(
                "aaaa1111-cmd",
                &alpha_cwd,
                "2026-08-02T00:00:02Z",
                "user",
                r#"[{"type":"tool_result","tool_use_id":"t1","content":"upload zebra-token-77 mismatch\nfatal: zebra-checksum mismatch"}]"#,
            ),
        ],
    );
    // Twelve sessions mentioning a common word, to exercise session-level `-n`.
    for i in 0..12 {
        let id = format!("bbbb{i:04}-common");
        write_session(
            home.path(),
            "-beta",
            "/tmp/beta",
            &id,
            &[
                line(
                    &id,
                    "/tmp/beta",
                    &format!("2026-08-03T00:00:{i:02}Z"),
                    "user",
                    r#""common topic, first""#,
                ),
                line(
                    &id,
                    "/tmp/beta",
                    &format!("2026-08-03T00:01:{i:02}Z"),
                    "user",
                    r#""common topic, second""#,
                ),
                line(
                    &id,
                    "/tmp/beta",
                    &format!("2026-08-03T00:02:{i:02}Z"),
                    "user",
                    r#""common topic, third""#,
                ),
                line(
                    &id,
                    "/tmp/beta",
                    &format!("2026-08-03T00:03:{i:02}Z"),
                    "user",
                    r#""common topic, fourth""#,
                ),
            ],
        );
    }
    Fixture { home, config, cwd }
}

fn search(f: &Fixture, cwd: &Path, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_ccs"))
        .args(["session", "search", "--json"])
        .args(args)
        .current_dir(cwd)
        .env("HOME", f.home.path())
        .env("USERPROFILE", f.home.path())
        .env("CLAUDE_CODE_SYNC_CONFIG_DIR", f.config.path())
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("RUST_LOG")
        .output()
        .expect("run ccs");
    assert!(
        output.status.success(),
        "ccs failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("search JSON")
}

fn ids(v: &Value) -> Vec<String> {
    v["session_results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["session_id"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn search_finds_bash_commands_and_builds_index_in_config_dir() {
    let f = fixture();
    let v = search(&f, f.cwd.path(), &["release.py", "push"]);
    assert_eq!(ids(&v), vec!["aaaa1111-cmd"]);
    let hit = &v["session_results"][0];
    assert_eq!(hit["match_in"], "messages");
    assert!(hit["matches"][0]["snippet"]
        .as_str()
        .unwrap()
        .contains("release.py push --all"));
    assert!(
        f.config.path().join("search-index").is_dir(),
        "index must live under the isolated config dir"
    );
}

#[test]
fn search_limits_sessions_and_matches_per_session() {
    let f = fixture();
    let v = search(&f, f.cwd.path(), &["common", "topic", "-n", "5"]);
    assert_eq!(v["total_sessions"], 12);
    let results = v["session_results"].as_array().unwrap();
    assert_eq!(results.len(), 5);
    for r in results {
        assert_eq!(r["match_count"], 4);
        assert_eq!(r["matches"].as_array().unwrap().len(), 3);
    }
}

#[test]
fn search_without_match_falls_back_to_recent_sessions_of_cwd_project() {
    let f = fixture();
    let alpha = f.cwd.path().join("alpha");
    let v = search(&f, &alpha, &["nonexistent-term-xyz"]);
    assert!(v["session_results"].as_array().unwrap().is_empty());
    assert_eq!(v["current_project"], "alpha");
    assert_eq!(v["fallback"]["reason"], "no_session_match");
    let recent = v["fallback"]["recent_sessions"].as_array().unwrap();
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0]["session_id"], "aaaa1111-cmd");
    assert_eq!(
        recent[0]["recent_messages"][0],
        "ship the build please, fix any mismatch"
    );
}

#[test]
fn tool_output_is_searched_for_current_project_on_zero_hits_and_with_deep() {
    let f = fixture();

    // Error lines of tool output are indexed: found by default, ranked as tool output.
    let v = search(&f, f.cwd.path(), &["zebra-checksum"]);
    assert_eq!(ids(&v), vec!["aaaa1111-cmd"]);
    assert_eq!(v["tool_output_searched"], "none");
    assert_eq!(v["session_results"][0]["match_in"], "tool_output");

    // Other output lines are not indexed: outside any project nothing matches...
    let v = search(&f, f.cwd.path(), &["zebra-token-77"]);
    assert!(ids(&v).is_empty());
    assert_eq!(v["tool_output_searched"], "none");

    // ...from the project's directory, a zero-hit search retries over its tool output.
    let v = search(&f, &f.cwd.path().join("alpha"), &["zebra-token-77"]);
    assert_eq!(ids(&v), vec!["aaaa1111-cmd"]);
    assert_eq!(v["tool_output_searched"], "project");
    assert_eq!(v["session_results"][0]["match_in"], "tool_output");
    assert!(v.get("fallback").is_none());

    // --deep searches every session's tool output.
    let v = search(&f, f.cwd.path(), &["zebra-token-77", "--deep"]);
    assert_eq!(ids(&v), vec!["aaaa1111-cmd"]);
    assert_eq!(v["tool_output_searched"], "all");
}

#[test]
fn search_project_filter_is_case_insensitive() {
    let f = fixture();
    let v = search(&f, f.cwd.path(), &["common", "-p", "BETA", "-n", "1"]);
    assert_eq!(v["total_sessions"], 12);
}

#[test]
fn deep_pass_scans_sessions_that_only_partially_match_in_messages() {
    let f = fixture();
    // "mismatch" is in a user message (partial); both words share an unindexed (non-error)
    // tool output line, so only the deep pass sees them together.
    let v = search(&f, f.cwd.path(), &["zebra-token-77", "mismatch", "--deep"]);
    let first = &v["session_results"][0];
    assert_eq!(first["session_id"], "aaaa1111-cmd");
    assert_eq!(first["match_mode"], "and");
    assert_eq!(first["match_in"], "tool_output");
    assert!(
        v.get("fallback").is_none(),
        "a full match needs no fallback"
    );

    // Without --deep and outside the project, only the partial match remains, so the
    // fallback is offered next to it.
    let v = search(&f, f.cwd.path(), &["zebra-token-77", "mismatch"]);
    assert_eq!(v["session_results"][0]["match_mode"], "or");
    assert_eq!(v["fallback"]["reason"], "no_full_match");
}
