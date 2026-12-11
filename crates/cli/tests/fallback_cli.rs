use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;

/// Drop every provider credential variable the host happens to export.
fn clean_env(command: &mut Command) -> &mut Command {
    for (name, _) in std::env::vars_os() {
        let upper = name.to_string_lossy().to_uppercase();
        if upper.ends_with("_API_KEY")
            || upper.ends_with("_TOKEN")
            || upper.ends_with("_KEY")
            || upper.contains("API_KEY")
        {
            command.env_remove(&name);
        }
    }
    command
}

fn cli(state: &Path, arguments: &[&str]) -> Output {
    clean_env(&mut Command::new(env!("CARGO_BIN_EXE_hermes")))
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

fn cli_with_input(state: &Path, arguments: &[&str], input: &str) -> Output {
    let mut child = clean_env(&mut Command::new(env!("CARGO_BIN_EXE_hermes")))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn config(profile: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    hermes_config::document::parse_document(&text).unwrap()
}

fn seed(state: &Path, config: &str, env: &str) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    std::fs::write(profile.join(".env"), env).unwrap();
    profile
}

#[test]
fn lists_the_configured_chain_and_checks_credentials() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        "fallback_providers:\n  - provider: deepseek\n    model: deepseek-chat\n  - provider: bogus\n    model: mystery\n",
        "DEEPSEEK_API_KEY=sk-deepseek-test\n",
    );

    let listed = cli(&state, &["fallback"]);
    assert!(listed.status.success());
    let text = stdout(&listed);
    assert!(text.contains("Fallback chain (2 entries):"), "{text}");
    assert!(text.contains("deepseek-chat  (via deepseek)"), "{text}");
    assert!(text.contains("mystery  (via bogus)"), "{text}");

    let checked = cli(&state, &["fallback", "check"]);
    assert!(!checked.status.success());
    let text = stdout(&checked);
    assert!(text.contains("Provider / model"), "{text}");
    let deepseek = text
        .lines()
        .find(|line| line.contains("deepseek / deepseek-chat"))
        .unwrap();
    assert!(
        deepseek.contains("ok") && deepseek.ends_with("ready (static)"),
        "{text}"
    );
    let bogus = text
        .lines()
        .find(|line| line.contains("bogus / mystery"))
        .unwrap();
    assert!(
        bogus.contains("FAIL") && bogus.ends_with("config"),
        "{text}"
    );
    assert!(text.contains("Unknown provider 'bogus'."), "{text}");
    assert!(text.contains("Static check only"), "{text}");

    let profile = state.join("profiles/coder");
    std::fs::write(
        profile.join("config.yaml"),
        "fallback_providers:\n  - provider: deepseek\n    model: deepseek-chat\n  - provider: openrouter\n    model: openai/gpt-5\n",
    )
    .unwrap();
    std::fs::write(
        profile.join(".env"),
        "DEEPSEEK_API_KEY=sk-deepseek-test\nOPENROUTER_API_KEY=sk-or-test\n",
    )
    .unwrap();
    let healthy = cli(&state, &["fallback", "check"]);
    assert!(healthy.status.success());
    assert!(stdout(&healthy).contains("ready (static)"));
}

#[test]
fn legacy_fallback_model_and_empty_chain_are_handled() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        "fallback_model:\n  provider: deepseek\n  model: deepseek-chat\n",
        "DEEPSEEK_API_KEY=sk-deepseek-test\n",
    );
    let listed = cli(&state, &["fallback", "list"]);
    assert!(listed.status.success());
    assert!(stdout(&listed).contains("deepseek-chat  (via deepseek)"));

    let profile = state.join("profiles/coder");
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    let empty = cli(&state, &["fallback"]);
    assert!(empty.status.success());
    assert!(stdout(&empty).contains("No fallback providers configured."));
}

#[test]
fn clear_removes_the_chain_and_preserves_other_blocks() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        "model:\n  default: safe-model\nfallback_providers:\n  - provider: deepseek\n    model: deepseek-chat\n  - provider: openrouter\n    model: openai/gpt-5\nfallback_model:\n  provider: nous\n  model: hermes-4\n",
        "DEEPSEEK_API_KEY=sk-deepseek-test\n",
    );

    let cleared = cli_with_input(&state, &["fallback", "clear"], "y\n");
    assert!(
        cleared.status.success(),
        "{}",
        String::from_utf8_lossy(&cleared.stderr)
    );
    assert!(stdout(&cleared).contains("Fallback chain cleared."));
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("model:\n  default: safe-model"), "{config}");
    // Upstream writes an empty `fallback_providers` and drops the legacy key.
    assert!(config.contains("fallback_providers: []"), "{config}");
    assert!(!config.contains("fallback_model"), "{config}");
    let listed = stdout(&cli(&state, &["fallback"]));
    assert!(
        listed.contains("No fallback providers configured."),
        "{listed}"
    );

    let empty = cli(&state, &["fallback", "clear"]);
    assert!(empty.status.success());
    assert!(stdout(&empty).contains("nothing to clear"));
}

#[test]
fn json_check_reports_static_readiness() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        "fallback_providers:\n  - provider: deepseek\n    model: deepseek-chat\n  - provider: openai\n    model: gpt-5\n  - provider: bogus\n    model: mystery\n",
        "DEEPSEEK_API_KEY=sk-deepseek-test\n",
    );

    let output = cli(&state, &["fallback", "check", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let data: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(data["profile"], "coder");
    assert_eq!(data["live"], false);
    assert_eq!(data["ready"], false);
    assert_eq!(data["results"].as_array().unwrap().len(), 3);
    assert_eq!(data["results"][0]["provider"], "deepseek");
    assert_eq!(data["results"][0]["status"], "ready (static)");
    assert_eq!(data["results"][0]["ready"], true);
    assert_eq!(
        data["results"][0]["inference_ready"],
        serde_json::Value::Null
    );
    assert_eq!(data["results"][1]["status"], "auth");
    assert_eq!(data["results"][1]["auth_ready"], false);
    assert_eq!(data["results"][2]["status"], "config");
    assert_eq!(data["results"][2]["configured"], false);
}

#[test]
fn json_check_handles_an_empty_chain() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n", "");
    let output = cli(&state, &["fallback", "check", "--json"]);
    assert!(output.status.success());
    let data: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(data["ready"], true);
    assert_eq!(data["results"].as_array().unwrap().len(), 0);
    let plain = cli(&state, &["fallback", "check"]);
    assert!(plain.status.success());
    assert!(
        stdout(&plain)
            .contains("No fallback providers configured. Add one with: hermes fallback add")
    );
}

#[test]
fn remove_picks_an_entry_and_folds_the_legacy_chain() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        "model:\n  default: safe-model\nfallback_providers:\n  - provider: deepseek\n    model: deepseek-chat\n  - provider: openai\n    model: gpt-5\nfallback_model:\n  provider: nous\n  model: hermes-4\n",
        "DEEPSEEK_API_KEY=sk-deepseek-test\n",
    );

    let output = cli_with_input(&state, &["fallback", "remove"], "2\n");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("Select a fallback to remove:"), "{text}");
    assert!(
        text.contains("Removed fallback: gpt-5  (via openai)"),
        "{text}"
    );
    assert!(text.contains("Chain is now 2 entries long."), "{text}");

    let stored = config(&profile);
    let chain = stored["fallback_providers"].as_array().unwrap();
    assert_eq!(chain.len(), 2, "{stored}");
    assert_eq!(chain[0]["provider"], "deepseek");
    assert_eq!(chain[1]["provider"], "nous");
    assert!(stored.get("fallback_model").is_none(), "{stored}");
    assert_eq!(stored["model"]["default"], "safe-model");
}

#[test]
fn remove_defaults_to_the_first_entry_and_reports_an_empty_chain() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        "fallback_providers:\n  - provider: deepseek\n    model: deepseek-chat\n",
        "",
    );

    let defaulted = cli_with_input(&state, &["fallback", "remove"], "\n");
    assert!(defaulted.status.success());
    assert!(
        stdout(&defaulted).contains("Removed fallback: deepseek-chat  (via deepseek)"),
        "{}",
        stdout(&defaulted)
    );
    assert!(
        stdout(&defaulted).contains("Fallback chain is now empty."),
        "{}",
        stdout(&defaulted)
    );
    let stored = config(&profile);
    assert_eq!(stored["fallback_providers"], serde_json::json!([]));

    let empty = cli(&state, &["fallback", "remove"]);
    assert!(empty.status.success());
    assert!(
        stdout(&empty).contains("No fallback providers configured"),
        "{}",
        stdout(&empty)
    );
}

#[test]
fn remove_cancel_and_eof_leave_the_chain_untouched() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        "fallback_providers:\n  - provider: deepseek\n    model: deepseek-chat\n  - provider: openai\n    model: gpt-5\n",
        "",
    );

    let cancelled = cli_with_input(&state, &["fallback", "remove"], "3\n");
    assert!(cancelled.status.success());
    assert!(
        stdout(&cancelled).contains("Cancelled \u{2014} no change."),
        "{}",
        stdout(&cancelled)
    );
    assert_eq!(
        config(&profile)["fallback_providers"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let eof = cli(&state, &["fallback", "remove"]);
    assert!(eof.status.success());
    assert!(
        stdout(&eof).contains("Cancelled \u{2014} no change."),
        "{}",
        stdout(&eof)
    );
    assert_eq!(
        config(&profile)["fallback_providers"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn clear_requires_confirmation_and_rm_is_an_alias() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "fallback_providers:\n  - provider: deepseek\n    model: deepseek-chat\n",
        "DEEPSEEK_API_KEY=sk-deepseek-test\n",
    );

    let cancelled = cli_with_input(&state, &["fallback", "clear"], "n\n");
    assert!(
        cancelled.status.success(),
        "{}",
        String::from_utf8_lossy(&cancelled.stderr)
    );
    assert!(
        stdout(&cancelled).contains("Cancelled"),
        "{}",
        stdout(&cancelled)
    );
    assert!(
        std::fs::read_to_string(profile.join("config.yaml"))
            .unwrap()
            .contains("fallback_providers")
    );

    let rm = cli_with_input(&state, &["fallback", "rm"], "");
    assert!(
        rm.status.success(),
        "{}",
        String::from_utf8_lossy(&rm.stderr)
    );
    assert!(
        stdout(&rm).contains("Select a fallback to remove:"),
        "{}",
        stdout(&rm)
    );
    assert!(stdout(&rm).contains("Cancelled"), "{}", stdout(&rm));
}

#[test]
fn check_honors_inline_api_keys_and_key_env() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(
        &state,
        "fallback_providers:\n  - provider: openai\n    model: gpt-5\n    api_key: sk-inline-secret\n  - provider: deepseek\n    model: deepseek-chat\n    key_env: CUSTOM_DEEPSEEK_KEY\n",
        "CUSTOM_DEEPSEEK_KEY=sk-custom\n",
    );

    let checked = cli(&state, &["fallback", "check"]);
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    let text = stdout(&checked);
    assert_eq!(text.matches("ready (static)").count(), 2, "{text}");
    assert!(!text.contains("FAIL"), "{text}");

    let json = cli(&state, &["fallback", "check", "--json"]);
    assert!(
        json.status.success(),
        "{}",
        String::from_utf8_lossy(&json.stderr)
    );
    let data: serde_json::Value = serde_json::from_str(stdout(&json).trim()).unwrap();
    assert_eq!(data["ready"], true);
    assert_eq!(data["results"][0]["auth_ready"], true);
    assert_eq!(data["results"][1]["auth_ready"], true);
}

/// Serve `count` canned HTTP responses on loopback; returns the base URL.
fn serve(responses: Vec<(u16, String)>) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for (status, body) in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buffer = [0u8; 8192];
            let _ = stream.read(&mut buffer);
            let reply = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    format!("http://{address}")
}

#[test]
fn live_check_probes_each_entry_over_loopback() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let good = serve(vec![(
        200,
        r#"{"model":"deepseek-chat-2025-01-01","choices":[{"message":{"content":"OK"}}]}"#
            .to_owned(),
    )]);
    let wrong = serve(vec![(
        200,
        r#"{"model":"other-model","choices":[{"message":{"content":"OK"}}]}"#.to_owned(),
    )]);
    let denied = serve(vec![(401, r#"{"error":{"message":"bad key"}}"#.to_owned())]);
    seed(
        &state,
        &format!(
            "fallback_providers:\n  - provider: deepseek\n    model: deepseek-chat\n    base_url: {good}\n    api_key: sk-test-good\n  - provider: deepseek\n    model: deepseek-chat\n    base_url: {wrong}\n    api_key: sk-test-wrong\n  - provider: deepseek\n    model: deepseek-chat\n    base_url: {denied}\n    api_key: sk-test-denied\n"
        ),
        "",
    );
    let output = cli(&state, &["fallback", "check", "--live", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let data: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(data["live"], true);
    assert_eq!(data["results"][0]["status"], "ready");
    assert_eq!(data["results"][0]["inference_ready"], true);
    assert_eq!(data["results"][1]["status"], "model_mismatch");
    assert_eq!(data["results"][2]["status"], "live_auth");
    assert_eq!(data["results"][2]["inference_ready"], false);
}
