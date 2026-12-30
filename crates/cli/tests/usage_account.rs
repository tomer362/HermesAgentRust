#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Command, Output};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

/// Answer one connection per scripted body and return each request path.
fn server(replies: Vec<Value>) -> (SocketAddr, JoinHandle<Vec<String>>) {
    server_with(replies.into_iter().map(|body| (200, body)).collect())
}

/// Like [`server`] but each reply carries its HTTP status.
fn server_with(replies: Vec<(u16, Value)>) -> (SocketAddr, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let task = thread::spawn(move || {
        let mut seen = Vec::new();
        for (status, reply) in replies {
            let started = Instant::now();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && started.elapsed() < Duration::from_secs(30) =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("expected request {}: {error}", seen.len() + 1),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 8192];
            let header_end = loop {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
                if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let head = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
            let path = head
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap()
                .to_owned();
            seen.push(path);
            let body = reply.to_string();
            write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        seen
    });
    (address, task)
}

fn cli(state: &Path, address: SocketAddr, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .env_remove("HERMES_INFERENCE_PROVIDER")
        .env("OPENROUTER_API_KEY", "test-key")
        .env("OPENROUTER_BASE_URL", format!("http://{address}/v1"))
        .output()
        .unwrap()
}

fn seed(state: &Path) {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
}

fn credits() -> Value {
    json!({"data": {"total_credits": 100.0, "total_usage": 37.5}})
}

fn key() -> Value {
    json!({"data": {
        "limit": 50.0, "limit_remaining": 12.5, "usage": 20.0,
        "usage_daily": 3.0, "usage_weekly": 10.0, "usage_monthly": 20.0,
        "limit_reset": "2026-01-01"
    }})
}

#[test]
fn account_usage_json_reports_openrouter_credits_and_quota() {
    let (address, task) = server(vec![credits(), key()]);
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = cli(
        &state,
        address,
        &["usage", "--provider", "openrouter", "--json"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data: Value = serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).unwrap();
    assert_eq!(data["provider"], "openrouter");
    assert_eq!(data["source"], "credits_api");
    assert_eq!(data["windows"][0]["label"], "API key quota");
    assert_eq!(data["windows"][0]["used_percent"], 75.0);
    assert!(
        data["details"][0]
            .as_str()
            .unwrap()
            .contains("Credits balance: $62.50"),
        "{data}"
    );
    assert!(
        data["details"][1]
            .as_str()
            .unwrap()
            .contains("API key usage: $20.00"),
        "{data}"
    );
    assert_eq!(task.join().unwrap(), ["/v1/credits", "/v1/key"]);

    // A successful usage fetch lands in the picker cache so /model/options sees it without I/O.
    let cached = hermes_providers::usage_windows::load_usage_cache(&state.join("profiles/coder"));
    let snapshot = cached.provider("openrouter").unwrap();
    assert_eq!(snapshot.windows[0].used_percent, Some(75.0));
    assert_eq!(snapshot.windows[0].scope, "account");
    assert!(!snapshot.to_json().to_string().contains("test-key"));
}

fn run(state: &Path, address: SocketAddr, arguments: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .env_remove("HERMES_INFERENCE_PROVIDER")
        .env_remove("OPENROUTER_API_KEY")
        .env(
            "HERMES_CODEX_BASE_URL",
            format!("http://{address}/backend-api/codex"),
        );
    for (name, value) in envs {
        command.env(name, value);
    }
    command.output().unwrap()
}

#[test]
fn codex_windows_are_labelled_by_duration_and_show_plan_and_banked_resets() {
    let reset = chrono::Utc::now() + chrono::Duration::hours(3);
    let (address, task) = server(vec![json!({
        "plan_type": "pro_lite",
        "rate_limit": {
            "primary_window": {"used_percent": 12.5, "limit_window_seconds": 604800, "reset_at": reset.to_rfc3339()},
            "secondary_window": {"used_percent": 80}
        },
        "rate_limit_reset_credits": {"available_count": 2},
        "credits": {"has_credits": true, "balance": 4.5}
    })]);
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let auth = state.join("profiles/coder/auth.json");
    std::fs::write(
        &auth,
        r#"{"providers":{"openai-codex":{"tokens":{"access_token":"tok","account_id":"acct-1"}}}}"#,
    )
    .unwrap();
    let output = run(
        &state,
        address,
        &["usage", "--provider", "openai-codex"],
        &[],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("Provider: openai-codex (Pro Lite)"), "{text}");
    // primary carries the 7-day duration, so it is Weekly (not positional Session); 12.5 rounds to 12.
    assert!(
        text.contains("Weekly: 88% remaining (12% used) \u{2022} resets in 2h"),
        "{text}"
    );
    assert!(text.contains("Weekly: 20% remaining (80% used)"), "{text}");
    assert!(
        text.contains("You have 2 resets banked - use /usage reset to activate"),
        "{text}"
    );
    assert!(text.contains("Credits balance: $4.50"), "{text}");
    assert_eq!(task.join().unwrap(), ["/backend-api/wham/usage"]);
}

#[test]
fn a_provider_from_the_environment_is_used_when_no_flag_or_config() {
    let (address, task) = server(vec![json!({"rate_limit": {}})]);
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    std::fs::write(
        state.join("profiles/coder/auth.json"),
        r#"{"providers":{"openai-codex":{"tokens":{"access_token":"tok"}}}}"#,
    )
    .unwrap();
    let output = run(
        &state,
        address,
        &["usage"],
        &[("HERMES_INFERENCE_PROVIDER", "OpenAI-Codex")],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Provider: openai-codex"));
    task.join().unwrap();
}

#[test]
fn an_http_failure_exits_one_with_the_status_and_empty_stdout() {
    let (address, task) = server_with(vec![(401, json!({"error": "no"}))]);
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = run(
        &state,
        address,
        &["usage", "--provider", "openrouter", "--json"],
        &[
            ("OPENROUTER_API_KEY", "k"),
            ("OPENROUTER_BASE_URL", &format!("http://{address}/v1")),
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("No account usage available for provider 'openrouter': the fetch failed: HTTPStatusError: HTTP 401 Unauthorized."),
        "{stderr}"
    );
    task.join().unwrap();
}

#[test]
fn an_unreachable_endpoint_names_only_the_error_class() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = run(
        &state,
        "127.0.0.1:1".parse().unwrap(),
        &["usage", "--provider", "openrouter"],
        &[
            ("OPENROUTER_API_KEY", "k"),
            ("OPENROUTER_BASE_URL", "http://127.0.0.1:1/v1"),
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("the fetch failed: ConnectError."),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn an_exhausted_pool_is_reported_as_cooling_down_not_missing() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let until = chrono::Utc::now().timestamp() + 3600;
    std::fs::write(
        state.join("profiles/coder/auth.json"),
        format!(
            r#"{{"credential_pool":{{"openai-codex":[{{"id":"a1","label":"x","auth_type":"oauth","priority":0,"source":"manual","access_token":"t","last_status":"exhausted","last_status_at":{},"last_error_code":429,"last_error_reset_at":{until}}}]}}}}"#,
            until - 60
        ),
    )
    .unwrap();
    let output = run(
        &state,
        "127.0.0.1:1".parse().unwrap(),
        &["usage", "--provider", "openai-codex"],
        &[],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("every configured credential is cooling down or disabled"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn provider_aliases_are_not_resolved_like_upstream() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = run(
        &state,
        "127.0.0.1:1".parse().unwrap(),
        &["usage", "--provider", "or"],
        &[("OPENROUTER_API_KEY", "k")],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("the provider has no usage endpoint"));
}

#[test]
fn an_anthropic_api_key_gets_an_unavailable_block_with_exit_zero() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = run(
        &state,
        "127.0.0.1:1".parse().unwrap(),
        &["usage", "--provider", "anthropic"],
        &[("ANTHROPIC_API_KEY", "sk-ant-api03-x")],
    );
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("Provider: anthropic"), "{text}");
    assert!(text.contains("Unavailable: Anthropic account limits are only available for OAuth-backed Claude accounts."), "{text}");
}

#[test]
fn usage_has_no_local_flag() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = run(
        &state,
        "127.0.0.1:1".parse().unwrap(),
        &["usage", "--local"],
        &[],
    );
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn account_usage_human_block_shows_remaining_percent_and_reset() {
    let (address, task) = server(vec![credits(), key()]);
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = cli(&state, address, &["usage", "--provider", "openrouter"]);
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("Provider: openrouter"), "{text}");
    assert!(
        text.contains("API key quota: 25% remaining (75% used)"),
        "{text}"
    );
    assert!(text.contains("Credits balance: $62.50"), "{text}");
    assert!(text.contains("API key usage: $20.00 total"), "{text}");
    task.join().unwrap();
}

#[test]
fn account_usage_exits_one_without_a_credential() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .args(["usage", "--provider", "openrouter"])
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("OPENROUTER_BASE_URL")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no credential is configured"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn account_usage_names_an_unsupported_provider() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = cli(
        &state,
        "127.0.0.1:1".parse().unwrap(),
        &["usage", "--provider", "zai"],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("the provider has no usage endpoint"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn nous_usage_reads_portal_account_gauges_and_caches_snapshot() {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let (address, task) = server(vec![json!({
        "logged_in": true,
        "subscription": {"plan": "Pro", "current_period_end": "2027-01-01"},
        "paid_service_access": true,
        "paid_service_access_info": {"purchased_credits_remaining": 5.0},
        "usage_window": {
            "gauges": [
                {"id": "day", "scope": "all", "label": "Today", "used_bp": 7600, "resets_at_ms": now_ms + 3_600_000},
                {"id": "week", "scope": "all", "label": "This week", "used_bp": 4000, "resets_at_ms": now_ms + 86_400_000},
                {"id": "top_tier", "scope": "top_tier", "label": "Large models (monthly)", "used_bp": 10000, "resets_at_ms": now_ms + 86_400_000}
            ],
            "keep_going_on_credits": false
        }
    })]);
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    std::fs::write(
        state.join("profiles/coder/auth.json"),
        json!({
            "version": 1,
            "providers": {
                "nous": {
                    "access_token": "portal-token-secret",
                    "portal_base_url": format!("http://{address}")
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let output = run(
        &state,
        address,
        &["usage", "--provider", "nous", "--json"],
        &[],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data: Value = serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).unwrap();
    assert_eq!(data["provider"], "nous");
    assert_eq!(data["source"], "portal-account");
    assert_eq!(data["title"], "Nous credits");
    assert_eq!(data["plan"], "Pro");
    assert_eq!(data["windows"][0]["label"], "Today");
    assert_eq!(data["windows"][0]["used_percent"], 76.0);
    assert_eq!(data["windows"][1]["label"], "This week");
    assert_eq!(data["windows"][2]["label"], "Large models (monthly)");
    assert!(
        data["details"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line == "Top-up credits: $5.00")
    );
    assert!(data["details"].as_array().unwrap().iter().any(|line| {
        line.as_str()
            .unwrap()
            .starts_with("Monthly large-model usage is used up.")
    }));
    assert!(!data.to_string().contains("portal-token-secret"));
    assert_eq!(task.join().unwrap(), ["/api/oauth/account"]);
    let cached = hermes_providers::usage_windows::load_usage_cache(&state.join("profiles/coder"));
    let snapshot = cached.provider("nous").unwrap();
    assert_eq!(snapshot.windows[0].label, "Today");
    assert!(
        !snapshot
            .to_json()
            .to_string()
            .contains("portal-token-secret")
    );

    // Human output uses the stacked usage-window layout.
    let (address, task) = server(vec![json!({
        "logged_in": true,
        "usage_window": {"gauges": [
            {"id": "day", "scope": "all", "label": "Today", "used_bp": 7600, "resets_at_ms": now_ms + 3_600_000}
        ]}
    })]);
    std::fs::write(
        state.join("profiles/coder/auth.json"),
        json!({
            "version": 1,
            "providers": {
                "nous": {
                    "access_token": "portal-token-secret",
                    "portal_base_url": format!("http://{address}")
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let output = run(&state, address, &["usage", "--provider", "nous"], &[]);
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("Today"), "{text}");
    assert!(text.contains("76% used"), "{text}");
    assert!(text.contains("Top up via /billing topup"), "{text}");
    assert_eq!(task.join().unwrap(), ["/api/oauth/account"]);
}

#[test]
fn opencode_go_usage_reads_percent_windows_from_configured_base() {
    let (address, task) = server(vec![json!({"usage": {
        "rolling": {"percent": 12.5, "resetsAt": "2027-01-01T00:00:00Z"},
        "weekly": {"percent": 40},
        "monthly": {"percent": 75}
    }})]);
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    std::fs::write(
        state.join("profiles/coder/config.yaml"),
        format!("model:\n  provider: opencode-go\n  base_url: http://{address}/zen/go/v1\n"),
    )
    .unwrap();
    let output = run(
        &state,
        address,
        &["usage", "--provider", "opencode-go", "--json"],
        &[("OPENCODE_GO_API_KEY", "go-key-secret")],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data: Value = serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).unwrap();
    assert_eq!(data["provider"], "opencode-go");
    assert_eq!(data["source"], "go_usage_api");
    assert_eq!(data["windows"][0]["label"], "Rolling window");
    assert_eq!(data["windows"][0]["used_percent"], 12.5);
    assert_eq!(data["windows"][2]["label"], "Monthly");
    assert!(!data.to_string().contains("go-key-secret"));
    assert_eq!(task.join().unwrap(), ["/zen/go/v1/usage"]);
}
