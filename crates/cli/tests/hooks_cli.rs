use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

fn cli(state: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

/// Forward-slash form of a fixture path, valid in YAML/JSON and as a command argument on both
/// Unix and Windows.
fn path_text(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn seed(state: &Path, config: &str, allowlist: &str) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    std::fs::write(profile.join("shell-hooks-allowlist.json"), allowlist).unwrap();
    profile
}

#[test]
fn list_groups_hooks_and_shows_consent() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        "hooks:\n  pre_tool_call:\n    - command: /opt/guard.sh\n      matcher: terminal\n      timeout: 30\n    - command: /opt/other.sh\n      ignored: true\n  post_llm_call:\n    - command: /opt/after.sh\n      timeout: 10\n",
        r#"{"approvals":[{"event":"pre_tool_call","command":"/opt/guard.sh","approved_at":"2026-12-07T10:00:00Z"}]}"#,
    );
    let output = cli(&state, &["hooks", "list"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("Configured shell hooks (3 total):"), "{text}");
    assert!(text.contains("[post_llm_call]"), "{text}");
    assert!(text.contains("[pre_tool_call]"), "{text}");
    assert!(
        text.contains("- /opt/guard.sh matcher='terminal' (timeout=30s, ✓ allowed)"),
        "{text}"
    );
    assert!(text.contains("approved_at: 2026-12-07T10:00:00Z"), "{text}");
    assert!(
        text.contains("- /opt/other.sh (timeout=60s, ✗ not allowlisted)"),
        "{text}"
    );
    assert!(
        text.contains("- /opt/after.sh (timeout=10s, ✗ not allowlisted)"),
        "{text}"
    );
}

#[test]
fn revoke_removes_approvals_and_empty_config_is_reported() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        "hooks:\n  pre_tool_call:\n    - command: /opt/guard.sh\n",
        r#"{"approvals":[{"event":"pre_tool_call","command":"/opt/guard.sh"},{"event":"post_llm_call","command":"/opt/guard.sh"}]}"#,
    );
    let revoked = cli(&state, &["hooks", "revoke", "/opt/guard.sh"]);
    assert!(
        revoked.status.success(),
        "{}",
        String::from_utf8_lossy(&revoked.stderr)
    );
    assert!(stdout(&revoked).contains("Removed 2 allowlist entry/entries for: /opt/guard.sh"));
    let allowlist = std::fs::read_to_string(profile.join("shell-hooks-allowlist.json")).unwrap();
    let store: serde_json::Value = serde_json::from_str(&allowlist).unwrap();
    assert!(store["approvals"].as_array().unwrap().is_empty());
    let listed = stdout(&cli(&state, &["hooks", "list"]));
    assert!(listed.contains("✗ not allowlisted"), "{listed}");

    let missing = cli(&state, &["hooks", "revoke", "/opt/nope.sh"]);
    assert!(missing.status.success());
    assert!(stdout(&missing).contains("No allowlist entry found for command: /opt/nope.sh"));

    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    let empty = cli(&state, &["hooks", "list"]);
    assert!(empty.status.success());
    assert!(stdout(&empty).contains("No shell hooks or outbound webhooks configured"));
}

#[test]
fn doctor_checks_scripts_and_allowlist() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let script = hook_script_named(&temporary, "guard", HookBehavior::Quiet);
    let missing = temporary.path().join("missing.sh");
    let profile = seed(
        &state,
        &format!(
            "hooks:\n  pre_tool_call:\n    - command: {}\n    - command: {}\n    - command: echo hello\n",
            path_text(&script),
            path_text(&missing)
        ),
        &format!(
            r#"{{"approvals":[{{"event":"pre_tool_call","command":"{}"}},{{"event":"pre_tool_call","command":"{}"}},{{"event":"pre_tool_call","command":"echo hello"}}]}}"#,
            path_text(&script),
            path_text(&missing)
        ),
    );
    let output = cli(&state, &["hooks", "doctor"]);
    assert!(!output.status.success());
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "[pre_tool_call] {}\n      ✓ script exists and is executable\n      ✓ allowlisted",
            path_text(&script)
        )),
        "{text}"
    );
    assert!(
        text.contains("✗ script missing or not executable"),
        "{text}"
    );
    assert!(
        text.contains("issue(s) found.  Fix before relying on these hooks."),
        "{text}"
    );

    let allowlisted = std::fs::read_to_string(profile.join("shell-hooks-allowlist.json")).unwrap();
    let mut store: serde_json::Value = serde_json::from_str(&allowlisted).unwrap();
    store["approvals"].as_array_mut().unwrap().clear();
    std::fs::write(
        profile.join("shell-hooks-allowlist.json"),
        serde_json::to_string(&store).unwrap(),
    )
    .unwrap();
    let output = cli(&state, &["hooks", "doctor"]);
    assert!(!output.status.success());
    assert!(stdout(&output).contains("not allowlisted"));
}

#[test]
fn doctor_reports_script_mtime_drift() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let script = hook_script_named(&temporary, "guard", HookBehavior::Quiet);
    let profile = seed(
        &state,
        &format!(
            "hooks:\n  pre_tool_call:\n    - command: {}\n",
            path_text(&script)
        ),
        &format!(
            r#"{{"approvals":[{{"event":"pre_tool_call","command":"{}","approved_at":"2026-12-07T10:00:00Z","script_mtime_at_approval":"2000-01-01T00:00:00Z"}}]}}"#,
            path_text(&script)
        ),
    );

    let drifted = cli(&state, &["hooks", "doctor"]);
    assert!(!drifted.status.success());
    let text = stdout(&drifted);
    assert!(text.contains("script modified since approval"), "{text}");
    assert!(text.contains("was 2000-01-01T00:00:00Z"), "{text}");

    std::fs::write(
        profile.join("shell-hooks-allowlist.json"),
        format!(
            r#"{{"approvals":[{{"event":"pre_tool_call","command":"{}","approved_at":"2026-12-07T10:00:00Z","script_mtime_at_approval":"2999-01-01T00:00:00Z"}}]}}"#,
            path_text(&script)
        ),
    )
    .unwrap();
    let unchanged = cli(&state, &["hooks", "doctor"]);
    assert!(unchanged.status.success());
    assert!(!stdout(&unchanged).contains("modified since approval"));

    std::fs::write(
        profile.join("shell-hooks-allowlist.json"),
        format!(
            r#"{{"approvals":[{{"event":"pre_tool_call","command":"{}"}}]}}"#,
            path_text(&script)
        ),
    )
    .unwrap();
    let no_stamp = cli(&state, &["hooks", "doctor"]);
    assert!(no_stamp.status.success());
}

#[derive(Clone, Copy)]
enum HookBehavior {
    Passthrough,
    NotJson,
    Quiet,
    BlockDirective,
    ExitTwoWithStderr,
    Sleep(u64),
}

fn hook_script_named(temporary: &TempDir, name: &str, behavior: HookBehavior) -> PathBuf {
    #[cfg(windows)]
    {
        let script = temporary.path().join(format!("{name}.py"));
        let body = match behavior {
            HookBehavior::Passthrough => {
                "import sys\nsys.stdout.buffer.write(sys.stdin.buffer.read())\n".to_owned()
            }
            HookBehavior::NotJson => {
                "import sys\nsys.stdin.buffer.read()\nsys.stdout.write('not-json')\n".to_owned()
            }
            HookBehavior::Quiet => "import sys\nsys.stdin.buffer.read()\n".to_owned(),
            HookBehavior::BlockDirective => {
                "import sys\nsys.stdin.buffer.read()\nsys.stdout.write('{\"decision\":\"block\",\"reason\":\"nope\"}')\n"
                    .to_owned()
            }
            HookBehavior::ExitTwoWithStderr => {
                "import sys\nsys.stdin.buffer.read()\nsys.stderr.write('denied\\n')\nsys.exit(2)\n"
                    .to_owned()
            }
            HookBehavior::Sleep(seconds) => format!("import time\ntime.sleep({seconds})\n"),
        };
        std::fs::write(&script, body).unwrap();
        script
    }
    #[cfg(not(windows))]
    {
        let script = temporary.path().join(format!("{name}.sh"));
        let body = match behavior {
            HookBehavior::Passthrough => "cat".to_owned(),
            HookBehavior::NotJson => "echo not-json".to_owned(),
            HookBehavior::Quiet => "exit 0".to_owned(),
            HookBehavior::BlockDirective => {
                r#"cat >/dev/null; echo '{"decision":"block","reason":"nope"}'"#.to_owned()
            }
            HookBehavior::ExitTwoWithStderr => "echo denied >&2; exit 2".to_owned(),
            HookBehavior::Sleep(seconds) => format!("sleep {seconds}"),
        };
        std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        script
    }
}

fn hook_script(temporary: &TempDir, behavior: HookBehavior) -> PathBuf {
    hook_script_named(temporary, "hook", behavior)
}

#[test]
fn test_fires_the_hook_with_the_synthetic_payload() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let script = hook_script(&temporary, HookBehavior::Passthrough);
    seed(
        &state,
        &format!(
            "hooks:\n  pre_tool_call:\n    - command: {}\n      timeout: 10\n",
            path_text(&script)
        ),
        r#"{"approvals":[]}"#,
    );

    let output = cli(&state, &["hooks", "test", "pre_tool_call"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(
        text.contains("Firing 1 hook(s) for event 'pre_tool_call'"),
        "{text}"
    );
    assert!(text.contains("exit=0"), "{text}");
    assert!(
        text.contains("\"hook_event_name\":\"pre_tool_call\""),
        "{text}"
    );
    assert!(text.contains("\"tool_name\":\"terminal\""), "{text}");
    assert!(
        text.contains("\"tool_input\":{\"command\":\"echo hello\"}"),
        "{text}"
    );
    assert!(
        text.contains("parsed: <none \u{2014} hook contributed nothing to the dispatcher>"),
        "{text}"
    );
}

#[test]
fn test_shows_the_parsed_wire_shape_directive() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let script = hook_script(&temporary, HookBehavior::BlockDirective);
    seed(
        &state,
        &format!(
            "hooks:\n  pre_tool_call:\n    - command: {}\n",
            path_text(&script)
        ),
        r#"{"approvals":[]}"#,
    );
    let text = stdout(&cli(&state, &["hooks", "test", "pre_tool_call"]));
    assert!(
        text.contains(r#"parsed (Hermes wire shape): {"action":"block","message":"nope"}"#),
        "{text}"
    );

    // exit code 2 blocks pre_tool_call even without JSON, with the stderr as the message
    let script = hook_script(&temporary, HookBehavior::ExitTwoWithStderr);
    seed(
        &state,
        &format!(
            "hooks:\n  pre_tool_call:\n    - command: {}\n",
            path_text(&script)
        ),
        r#"{"approvals":[]}"#,
    );
    let text = stdout(&cli(&state, &["hooks", "test", "pre_tool_call"]));
    assert!(text.contains("exit=2"), "{text}");
    assert!(
        text.contains(r#"parsed (Hermes wire shape): {"action":"block","message":"denied"}"#),
        "{text}"
    );
}

#[test]
fn bare_hooks_prints_usage() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n", r#"{"approvals":[]}"#);
    let output = cli(&state, &["hooks"]);
    assert!(output.status.success());
    assert!(stdout(&output).starts_with("Usage: hermes hooks {list|test|revoke|doctor}"));
}

#[test]
fn test_applies_tool_matchers_and_payload_files() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let script = hook_script(&temporary, HookBehavior::Passthrough);
    seed(
        &state,
        &format!(
            "hooks:\n  pre_tool_call:\n    - command: {}\n      matcher: terminal\n  pre_llm_call:\n    - command: {}\n",
            path_text(&script),
            path_text(&script)
        ),
        r#"{"approvals":[]}"#,
    );

    let filtered = cli(
        &state,
        &["hooks", "test", "pre_tool_call", "--for-tool", "write_file"],
    );
    assert!(filtered.status.success());
    let text = stdout(&filtered);
    assert!(
        text.contains("No shell hooks configured for event: pre_tool_call"),
        "{text}"
    );
    assert!(text.contains("--for-tool=write_file"), "{text}");

    let matched = cli(
        &state,
        &["hooks", "test", "pre_tool_call", "--for-tool", "terminal"],
    );
    assert!(matched.status.success());
    assert!(stdout(&matched).contains("\"tool_name\":\"terminal\""));

    let payload = temporary.path().join("payload.json");
    std::fs::write(
        &payload,
        r#"{"session_id":"custom-session","user_message":"hi"}"#,
    )
    .unwrap();
    let output = cli(
        &state,
        &[
            "hooks",
            "test",
            "pre_llm_call",
            "--payload-file",
            payload.to_str().unwrap(),
        ],
    );
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("\"session_id\":\"custom-session\""), "{text}");
    assert!(text.contains("\"user_message\":\"hi\""), "{text}");
}

#[test]
fn test_reports_unknown_events_and_missing_hooks() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "hooks: {}\n", r#"{"approvals":[]}"#);

    let unknown = cli(&state, &["hooks", "test", "not_an_event"]);
    assert!(unknown.status.success());
    let text = stdout(&unknown);
    assert!(text.contains("Unknown event: 'not_an_event'"), "{text}");
    assert!(text.contains("Valid events: agent_loop_stopped"), "{text}");

    let missing = cli(&state, &["hooks", "test", "pre_tool_call"]);
    assert!(missing.status.success());
    assert!(stdout(&missing).contains("No shell hooks configured for event: pre_tool_call"));
}

#[test]
fn test_enforces_the_hook_timeout() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let script = hook_script(&temporary, HookBehavior::Sleep(5));
    seed(
        &state,
        &format!(
            "hooks:\n  on_session_start:\n    - command: {}\n      timeout: 1\n",
            path_text(&script)
        ),
        r#"{"approvals":[]}"#,
    );

    let output = cli(&state, &["hooks", "test", "on_session_start"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("timed out after"), "{text}");
}

#[test]
fn doctor_smoke_tests_allowlisted_runnable_hooks() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let cat_script = hook_script_named(&temporary, "cat", HookBehavior::Passthrough);
    let bad_script = hook_script_named(&temporary, "bad", HookBehavior::NotJson);
    let quiet_script = hook_script_named(&temporary, "quiet", HookBehavior::Quiet);
    seed(
        &state,
        &format!(
            "hooks:\n  pre_tool_call:\n    - command: {}\n  on_session_start:\n    - command: {}\n  post_llm_call:\n    - command: {}\n",
            path_text(&cat_script),
            path_text(&bad_script),
            path_text(&quiet_script)
        ),
        &format!(
            r#"{{"approvals":[{{"event":"pre_tool_call","command":"{}"}},{{"event":"on_session_start","command":"{}"}},{{"event":"post_llm_call","command":"{}"}}]}}"#,
            path_text(&cat_script),
            path_text(&bad_script),
            path_text(&quiet_script)
        ),
    );

    let output = cli(&state, &["hooks", "doctor"]);
    assert!(!output.status.success());
    let text = stdout(&output);
    assert!(
        text.contains("✓ produced valid JSON on synthetic payload"),
        "{text}"
    );
    assert!(text.contains("hook is observer-only"), "{text}");
    assert!(text.contains("✗ stdout was not valid JSON"), "{text}");
    assert!(text.contains(": not-json"), "{text}");
    assert!(!text.contains("skipped JSON smoke test"), "{text}");
}

#[test]
fn doctor_skips_smoke_tests_for_unapproved_hooks() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let script = hook_script(&temporary, HookBehavior::Passthrough);
    seed(
        &state,
        &format!(
            "hooks:\n  pre_tool_call:\n    - command: {}\n",
            path_text(&script)
        ),
        r#"{"approvals":[]}"#,
    );

    let output = cli(&state, &["hooks", "doctor"]);
    assert!(!output.status.success());
    let text = stdout(&output);
    assert!(text.contains("not allowlisted"), "{text}");
    assert!(
        text.contains("skipped JSON smoke test — not allowlisted yet."),
        "{text}"
    );
}

#[test]
fn list_reports_mtime_drift_for_approved_scripts() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let script = hook_script(&temporary, HookBehavior::Passthrough);
    seed(
        &state,
        &format!(
            "hooks:\n  pre_tool_call:\n    - command: {}\n",
            path_text(&script)
        ),
        &format!(
            r#"{{"approvals":[{{"event":"pre_tool_call","command":"{}","approved_at":"2026-12-07T10:00:00Z","script_mtime_at_approval":"2000-01-01T00:00:00Z"}}]}}"#,
            path_text(&script)
        ),
    );

    let output = cli(&state, &["hooks", "list"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("script modified since approval"), "{text}");
    assert!(text.contains("hermes hooks doctor"), "{text}");
}

#[test]
fn list_reports_outbound_webhook_targets() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        "hooks:\n  outbound:\n    - url: https://example.com/hook\n      name: audit\n      events: [pre_tool_call, post_llm_call]\n      secret_env: HOOK_SECRET\n      matcher: terminal\n      timeout: 99\n    - url: https://other.example/hook\n      events: [on_session_start]\n      timeout: 0\n",
        r#"{"approvals":[]}"#,
    );

    let output = cli(&state, &["hooks", "list"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(
        text.contains("Configured outbound webhooks (2 total)"),
        "{text}"
    );
    assert!(text.contains("  - audit"), "{text}");
    assert!(text.contains("url:     https://example.com/hook"), "{text}");
    assert!(
        text.contains(
            "events:  pre_tool_call, post_llm_call matcher='terminal' (timeout=60s, UNSIGNED)"
        ),
        "{text}"
    );
    assert!(
        text.contains("events:  on_session_start (timeout=1s, UNSIGNED)"),
        "{text}"
    );
}

#[test]
fn doctor_checks_shell_wrapped_and_home_scripts() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        "hooks:\n  pre_tool_call:\n    - command: bash /missing/hook.sh\n    - command: ~/missing-hook.sh\n",
        "{\"approvals\":[]}",
    );
    let output = cli(&state, &["hooks", "doctor"]);
    assert!(!output.status.success());
    let text = stdout(&output);
    assert!(
        text.contains(
            "[pre_tool_call] bash /missing/hook.sh\n      ✗ script missing or not executable"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "[pre_tool_call] ~/missing-hook.sh\n      ✗ script missing or not executable"
        ),
        "{text}"
    );
}

#[test]
fn doctor_walks_events_in_config_order() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        "hooks:\n  subagent_stop:\n    - command: /missing/b.sh\n  on_session_start:\n    - command: /missing/a.sh\n",
        r#"{"approvals":[]}"#,
    );
    let text = stdout(&cli(&state, &["hooks", "doctor"]));
    assert!(
        text.find("[subagent_stop]").unwrap() < text.find("[on_session_start]").unwrap(),
        "{text}"
    );
    let listed = stdout(&cli(&state, &["hooks", "list"]));
    assert!(
        listed.find("[on_session_start]").unwrap() < listed.find("[subagent_stop]").unwrap(),
        "{listed}"
    );
}

#[test]
fn test_fires_configured_outbound_webhooks() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, receiver) = mpsc::channel::<(String, String)>();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let read = stream.read(&mut chunk).unwrap_or(0);
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&buffer).into_owned();
                if let Some(index) = text.find("\r\n\r\n") {
                    let head = &text[..index];
                    let content_length = head
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if buffer.len() >= index + 4 + content_length {
                        let body = text[index + 4..index + 4 + content_length].to_owned();
                        let _ = sender.send((head.to_owned(), body));
                        break;
                    }
                }
            }
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });

    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let config = format!(
        "hooks:\n  outbound:\n    - url: http://{address}/hook\n      name: audit\n      events: [on_session_end]\n      secret: s3cret\n"
    );
    seed(&state, &config, r#"{"approvals":[]}"#);
    let output = cli(&state, &["hooks", "test", "on_session_end"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(
        text.contains("Firing outbound webhook(s) for event 'on_session_end'"),
        "{text}"
    );
    assert!(
        text.contains("audit (on_session_end) HTTP Some(200)"),
        "{text}"
    );
    let (head, body) = receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("webhook request");
    assert!(
        head.to_ascii_lowercase()
            .contains("x-hermes-event: on_session_end"),
        "{head}"
    );
    assert!(
        head.to_ascii_lowercase()
            .contains("x-hermes-signature-256: sha256="),
        "{head}"
    );
    let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(payload["hook_event_name"], "on_session_end");
    assert_eq!(payload["profile"], "coder");
    assert_eq!(payload["session_id"], "test-session");
}
