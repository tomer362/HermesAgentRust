use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rusqlite::{Connection, params};
use serde_json::json;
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

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(profile.join("cron")).unwrap();
    std::fs::create_dir_all(profile.join("skills/demo")).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: safe-model\n  provider: openrouter\nterminal:\n  timeout: 42\n",
    )
    .unwrap();
    std::fs::write(
        profile.join(".env"),
        "OPENROUTER_API_KEY=sk-or-v1-abcdefghijklmnop\nTELEGRAM_BOT_TOKEN=123:abc\n",
    )
    .unwrap();
    std::fs::write(
        profile.join("cron/jobs.json"),
        r#"{"jobs":[{"enabled":true},{"enabled":false}]}"#,
    )
    .unwrap();
    std::fs::write(profile.join("skills/demo/SKILL.md"), "# Demo\n").unwrap();
    let connection = Connection::open(profile.join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
                content TEXT, sequence INTEGER NOT NULL
             );
             CREATE TABLE session_metadata (
                session_id TEXT PRIMARY KEY, source TEXT, archived INTEGER NOT NULL DEFAULT 0,
                auto_archived INTEGER NOT NULL DEFAULT 0
             );",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO session_metadata(session_id, source) VALUES(?1, 'cli')",
            params!["one"],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO messages(session_id, role, content, sequence) VALUES('one', 'user', 'PRIVATE', 1)",
            [],
        )
        .unwrap();
    profile
}

#[test]
fn summary_reports_model_providers_platforms_and_jobs() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let output = cli(&state, &["status"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("Hermes Agent Status"), "{text}");
    assert!(text.contains("Model:        safe-model"), "{text}");
    assert!(text.contains("Provider:     openrouter"), "{text}");
    assert!(text.contains("Providers:    openrouter"), "{text}");
    assert!(text.contains("Platforms:    telegram"), "{text}");
    assert!(text.contains("Jobs:         1 active / 2 total"), "{text}");
    assert!(text.contains("Run 'hermes status --full'"), "{text}");
    assert!(!text.contains("PRIVATE"), "{text}");
}

#[test]
fn full_report_adds_environment_terminal_keys_and_sessions() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let output = cli(&state, &["status", "--full"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("◆ Environment"), "{text}");
    assert!(text.contains("config.yaml:  exists"), "{text}");
    assert!(text.contains(".env:         exists"), "{text}");
    assert!(text.contains("Skills:       1"), "{text}");
    assert!(text.contains("◆ Terminal"), "{text}");
    assert!(text.contains("Backend:      local"), "{text}");
    assert!(text.contains("Timeout:      42s"), "{text}");
    assert!(text.contains("◆ API Keys"), "{text}");
    assert!(text.contains("openrouter:   configured"), "{text}");
    assert!(text.contains("anthropic:    not configured"), "{text}");
    assert!(text.contains("◆ Sessions"), "{text}");
    assert!(text.contains("Sessions:     1"), "{text}");
    assert!(text.contains("Messages:     1"), "{text}");
    assert!(text.contains("Database:"), "{text}");
    assert!(!text.contains("Run 'hermes status --full'"), "{text}");
}

#[test]
fn deep_reports_store_and_network_probes() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    std::fs::write(profile.join(".env"), "").unwrap();
    let output = cli(&state, &["status", "--deep"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("◆ Deep checks"), "{text}");
    assert!(text.contains("Session store:opens cleanly"), "{text}");
    assert!(text.contains("Cron store:   parses 2 job(s)"), "{text}");
    assert!(text.contains("OpenRouter:   no key configured"), "{text}");
    assert!(text.contains("Port 18789:   "), "{text}");
}

#[test]
fn full_status_reports_auth_providers_without_secrets() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    std::fs::write(
        profile.join("auth.json"),
        r#"{
            "providers": {
                "anthropic": {"logged_in": true, "account": "a@example.com"},
                "openrouter": {"type": "api-key"}
            },
            "credential_pool": {
                "openrouter": [
                    {"label": "one", "access_token": "SECRET-ONE"},
                    {"label": "two", "access_token": "SECRET-TWO"}
                ],
                "deepseek": [{"label": "three", "access_token": "SECRET-THREE"}]
            }
        }"#,
    )
    .unwrap();

    let output = cli(&state, &["status", "--full"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("◆ Auth Providers"), "{text}");
    assert!(
        text.contains("anthropic (logged in, a@example.com)"),
        "{text}"
    );
    assert!(text.contains("openrouter (stored, pool=2)"), "{text}");
    assert!(text.contains("deepseek (stored, pool=1)"), "{text}");
    assert!(!text.contains("SECRET"), "{text}");

    std::fs::remove_file(profile.join("auth.json")).unwrap();
    let text = stdout(&cli(&state, &["status", "--full"]));
    assert!(text.contains("Providers:    none stored"), "{text}");
}

#[test]
fn config_enabled_platforms_are_reported() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let mut config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    config.push_str("platforms:\n  matrix:\n    enabled: true\n  discord:\n    enabled: false\n");
    std::fs::write(profile.join("config.yaml"), config).unwrap();

    let text = stdout(&cli(&state, &["status"]));
    assert!(text.contains("Platforms:    telegram, matrix"), "{text}");
    assert!(!text.contains("discord"), "{text}");
}

#[test]
fn status_shows_estop_and_terminal_env_override() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    std::fs::write(profile.join(".env"), "TERMINAL_ENV=docker\n").unwrap();
    std::fs::write(profile.join("ESTOP"), "maintenance\n").unwrap();
    let output = cli(&state, &["status", "--full"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("Hermes is paused"), "{text}");
    assert!(
        text.contains("Backend:") && text.contains("docker"),
        "{text}"
    );
}

#[test]
fn irc_google_chat_and_ntfy_env_platforms_are_reported() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let mut env = std::fs::read_to_string(profile.join(".env")).unwrap();
    env.push_str(
        "IRC_SERVER=irc.example\nIRC_CHANNEL=#hermes\nNTFY_TOPIC=alerts\nGOOGLE_CHAT_SERVICE_ACCOUNT_JSON=sa.json\n",
    );
    std::fs::write(profile.join(".env"), env).unwrap();
    let text = stdout(&cli(&state, &["status"]));
    assert!(
        text.contains("Platforms:    telegram, irc, google_chat, ntfy"),
        "{text}"
    );
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let value = chunk.iter().enumerate().fold(0u32, |acc, (index, byte)| {
            acc | (u32::from(*byte) << (16 - 8 * index))
        });
        for index in 0..chunk.len() + 1 {
            if index == 4 {
                break;
            }
            out.push(ALPHABET[((value >> (18 - 6 * index)) & 63) as usize] as char);
        }
    }
    out
}

fn nous_jwt(paid: bool) -> String {
    let header = base64url(br#"{"alg":"none"}"#);
    let payload = base64url(
        json!({
            "sub": "user-1",
            "org_id": "org-1",
            "paid_access": paid,
            "exp": chrono::Utc::now().timestamp() + 3600
        })
        .to_string()
        .as_bytes(),
    );
    format!("{header}.{payload}.sig")
}

#[test]
fn full_status_shows_nous_entitlement_copy_from_local_jwt_without_network() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let mut config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    config.push_str("web:\n  backend: nous\n");
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    let unpaid = nous_jwt(false);
    std::fs::write(
        profile.join("auth.json"),
        json!({
            "providers": {"nous": {
                "access_token": unpaid,
                "portal_base_url": "https://portal.example.test"
            }}
        })
        .to_string(),
    )
    .unwrap();
    let output = cli(&state, &["status", "--full"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("◆ Nous Tool Gateway"), "{text}");
    assert!(
        text.contains("Your Nous Portal account has no usable paid credits"),
        "{text}"
    );
    assert!(
        text.contains("managed web, image, TTS, STT, browser, and Modal tools is unavailable"),
        "{text}"
    );
    assert!(
        text.contains("https://portal.example.test/billing"),
        "{text}"
    );
    assert!(!text.contains(&unpaid), "{text}");

    let paid = nous_jwt(true);
    std::fs::write(
        profile.join("auth.json"),
        json!({
            "providers": {"nous": {
                "access_token": paid,
                "portal_base_url": "https://portal.example.test"
            }}
        })
        .to_string(),
    )
    .unwrap();
    let text = stdout(&cli(&state, &["status", "--full"]));
    assert!(!text.contains("no usable paid credits"), "{text}");
    assert!(!text.contains(&paid), "{text}");
}

#[test]
fn full_status_reports_local_nous_tool_gateway_state_without_secrets() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let mut config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    config.push_str("web:\n  backend: nous\n");
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    std::fs::write(
        profile.join("auth.json"),
        r#"{"providers":{"nous":{"access_token":"nous-secret-token"}}}"#,
    )
    .unwrap();

    let output = cli(&state, &["status", "--full"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("◆ Nous Tool Gateway"), "{text}");
    assert!(text.contains("logged in"), "{text}");
    assert!(
        text.lines()
            .any(|line| line.contains("Managed tools:") && line.ends_with("web")),
        "{text}"
    );
    assert!(
        text.contains("not probed (run `hermes status --deep`)"),
        "{text}"
    );
    assert!(!text.contains("nous-secret-token"), "{text}");
}

fn spawn_status_loopback(
    replies: Vec<(u16, &'static str)>,
) -> (String, std::thread::JoinHandle<Vec<String>>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let handle = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for (status, body) in replies {
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return requests;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept loopback request: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            let mut raw = Vec::new();
            let mut buffer = [0u8; 2048];
            loop {
                let read = stream.read(&mut buffer).unwrap_or(0);
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&buffer[..read]);
                if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            requests.push(String::from_utf8_lossy(&raw).into_owned());
            let response = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
        requests
    });
    (format!("http://{address}"), handle)
}

#[test]
fn deep_status_uses_bounded_loopback_probes_for_nous_openrouter_and_platforms() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let (base, handle) = spawn_status_loopback(vec![
        (200, r#"{"data":[]}"#),
        (200, r#"{"paid_service_access":true}"#),
        (200, r#"{"ok":true,"result":{"username":"deep_bot"}}"#),
    ]);
    let mut config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    config.push_str("web:\n  backend: nous\n");
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    std::fs::write(
        profile.join(".env"),
        format!(
            "OPENROUTER_API_KEY=sk-or-v1-deep-secret\n\
             HERMES_STATUS_OPENROUTER_URL={base}/openrouter/models\n\
             TOOL_GATEWAY_USER_TOKEN=gateway-secret-token\n\
             HERMES_PORTAL_BASE_URL={base}/portal\n\
             TELEGRAM_BOT_TOKEN=123:telegram-deep-secret\n\
             TELEGRAM_BASE_URL={base}/bot\n"
        ),
    )
    .unwrap();

    let output = cli(&state, &["status", "--deep"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("◆ Deep checks"), "{text}");
    assert!(
        text.contains("OpenRouter:") && text.contains("reachable"),
        "{text}"
    );
    assert!(text.contains("◆ Platform Connections"), "{text}");
    assert!(
        text.contains("telegram:") && text.contains("connected (@deep_bot)"),
        "{text}"
    );
    assert!(text.contains("◆ Nous Tool Gateway"), "{text}");
    assert!(text.contains("gateway token configured"), "{text}");
    assert!(
        text.contains("available (Nous Portal entitlement verified)"),
        "{text}"
    );
    for secret in [
        "sk-or-v1-deep-secret",
        "gateway-secret-token",
        "telegram-deep-secret",
    ] {
        assert!(!text.contains(secret), "{text}");
    }

    let requests = handle.join().unwrap();
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert!(
        requests[0].starts_with("GET /openrouter/models HTTP/1.1"),
        "{}",
        requests[0]
    );
    assert!(
        requests[0]
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-or-v1-deep-secret"),
        "{}",
        requests[0]
    );
    assert!(
        requests[1].starts_with("GET /portal/api/oauth/account HTTP/1.1"),
        "{}",
        requests[1]
    );
    assert!(
        requests[2].starts_with("GET /bot123:telegram-deep-secret/getMe HTTP/1.1"),
        "{}",
        requests[2]
    );
}

#[test]
fn full_status_reports_apikey_providers_messaging_verdicts_oauth_details_and_footer() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let mut config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    config.push_str(
        "platforms:\n  matrix:\n    enabled: true\n    home_channel:\n      chat_id: \"!room:test\"\n  discord:\n    enabled: false\n",
    );
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    let mut env = std::fs::read_to_string(profile.join(".env")).unwrap();
    env.push_str("GLM_API_KEY=glm-secret-value\nLM_API_KEY=lm-secret-value\n");
    std::fs::write(profile.join(".env"), env).unwrap();
    std::fs::write(
        profile.join("auth.json"),
        r#"{
            "providers": {
                "openai-codex": {"logged_in": true, "last_refresh": "2026-01-01T00:00:00Z"},
                "minimax-oauth": {"access_token": "minimax-secret-token", "region": "global", "access_expires_at": "2026-02-01T00:00:00Z"},
                "xai-oauth": {"error": "token expired"},
                "nous": {"access_token": "nous-secret-token", "portal_base_url": "https://portal.example", "has_refresh_token": true}
            }
        }"#,
    )
    .unwrap();

    let output = cli(&state, &["status", "--full"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    for needle in [
        "◆ API-Key Providers",
        "Z.AI / GLM",
        "✓ configured",
        "DeepInfra",
        "✗ not configured (run: hermes model)",
        "◆ Messaging Platforms",
        "Telegram",
        "Discord",
        "Matrix",
        "✓ configured (home: !room:test)",
        "OpenAI Codex:",
        "✓ logged in",
        "Auth file:",
        "2026-01-01T00:00:00Z",
        "MiniMax OAuth:",
        "global",
        "2026-02-01T00:00:00Z",
        "xAI OAuth:",
        "not logged in (run: hermes auth add xai-oauth)",
        "token expired",
        "Nous Portal:",
        "https://portal.example",
        "Refresh:    yes",
        "Run 'hermes doctor' for detailed diagnostics",
        "Run 'hermes setup' to configure",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
    }
    for secret in [
        "glm-secret-value",
        "lm-secret-value",
        "minimax-secret-token",
        "nous-secret-token",
    ] {
        assert!(
            !text.contains(secret),
            "leaked secret {secret:?} in:\n{text}"
        );
    }
}

#[test]
fn full_status_includes_gateway_service_and_deep_apikey_probes() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let (base, handle) = spawn_status_loopback(vec![(200, r#"{"data":[]}"#)]);
    std::fs::write(
        profile.join(".env"),
        format!(
            "GLM_API_KEY=glm-deep-secret\n\
             GLM_BASE_URL={base}/glm\n"
        ),
    )
    .unwrap();
    let full = stdout(&cli(&state, &["status", "--full"]));
    assert!(full.contains("◆ Gateway Service"), "{full}");
    assert!(full.contains("Status:"), "{full}");
    assert!(full.contains("Manager:"), "{full}");
    assert!(full.contains("◆ API-Key Providers"), "{full}");
    assert!(!full.contains("glm-deep-secret"), "{full}");

    let deep = stdout(&cli(&state, &["status", "--deep"]));
    assert!(deep.contains("◆ Gateway Service"), "{deep}");
    assert!(deep.contains("◆ OAuth Refresh Probes"), "{deep}");
    assert!(
        deep.lines()
            .any(|line| line.contains("Z.AI / GLM") && line.contains("reachable")),
        "{deep}"
    );
    assert!(!deep.contains("glm-deep-secret"), "{deep}");
    handle.join().unwrap();
}

#[test]
fn full_status_probes_lmstudio_via_bounded_loopback_request_when_active() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let (base, handle) = spawn_status_loopback(vec![(
        200,
        r#"{"models":[{"key":"qwen3-coder"},{"key":"embed","type":"embedding"}]}"#,
    )]);
    let base_url = format!("{base}/v1");
    std::fs::write(
        profile.join("config.yaml"),
        format!(
            "model:\n  default: qwen3-coder\n  provider: lmstudio\n  base_url: {base_url}\nterminal:\n  timeout: 42\n"
        ),
    )
    .unwrap();
    std::fs::write(
        profile.join(".env"),
        "LM_API_KEY=lm-loop-secret\nTELEGRAM_BOT_TOKEN=123:abc\n",
    )
    .unwrap();

    let output = cli(&state, &["status", "--full"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("◆ API-Key Providers"), "{text}");
    assert!(
        text.contains(&format!(
            "LM Studio        ✓ reachable (1 model(s)) at {base_url}"
        )),
        "{text}"
    );
    assert!(!text.contains("lm-loop-secret"), "{text}");

    let requests = handle.join().unwrap();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(
        requests[0].starts_with("GET /api/v1/models HTTP/1.1"),
        "{}",
        requests[0]
    );
    assert!(
        requests[0]
            .to_ascii_lowercase()
            .contains("authorization: bearer lm-loop-secret"),
        "{}",
        requests[0]
    );
}
