#![forbid(unsafe_code)]

use std::io::{BufRead, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn hermes_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command.env_clear();
    #[cfg(windows)]
    for name in ["SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

fn stderr_tail(path: &Path) -> String {
    const MAX_DIAGNOSTIC_BYTES: u64 = 8 * 1024;
    let Ok(mut file) = std::fs::File::open(path) else {
        return "<stderr unavailable>".to_owned();
    };
    let Ok(length) = file.seek(SeekFrom::End(0)) else {
        return "<stderr unavailable>".to_owned();
    };
    let start = length.saturating_sub(MAX_DIAGNOSTIC_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return "<stderr unavailable>".to_owned();
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_DIAGNOSTIC_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return "<stderr unavailable>".to_owned();
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn wait_for_gateway_address(child: &mut Child, stderr_path: &Path) -> String {
    const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
    let stdout = child.stdout.take().expect("gateway stdout is piped");
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut line = String::new();
        let result = std::io::BufReader::new(stdout).read_line(&mut line);
        let _ = sender.send((result, line));
    });
    let (result, line) = match receiver.recv_timeout(STARTUP_TIMEOUT) {
        Ok(output) => output,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "gateway did not bind within {STARTUP_TIMEOUT:?} ({error}); stderr: {}",
                stderr_tail(stderr_path)
            );
        }
    };
    if let Err(error) = result {
        panic!(
            "failed reading gateway startup output: {error}; stderr: {}",
            stderr_tail(stderr_path)
        );
    }
    let Some(address) = line.trim().strip_prefix("Gateway API listening at ") else {
        panic!(
            "gateway emitted unexpected startup output ({line:?}); stderr: {}",
            stderr_tail(stderr_path)
        );
    };
    address.to_owned()
}

fn seed_profile(state: &Path, provider_addr: Option<std::net::SocketAddr>) -> std::path::PathBuf {
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(&profile).unwrap();
    let base_url = provider_addr
        .map(|addr| format!("http://{addr}/v1/"))
        .unwrap_or_else(|| "http://127.0.0.1:9/v1/".to_owned());
    std::fs::write(
        profile.join("config.yaml"),
        format!(
            "model:\n  default: profile-model\n  base_url: {base_url}\n  api_key: sk-super-secret-value-123456\n  context_length: 8192\nproviders:\n  custom:\n    base_url: http://custom.example/v1\n    api_key: sk-custom-secret-value-9999\n    model: custom-model\ntelegram:\n  bot_token: \"123456:super-secret-bot-token\"\n"
        ),
    )
    .unwrap();
    std::fs::write(
        profile.join(".env"),
        "OPENROUTER_API_KEY=sk-env-secret-value-abcdef\n",
    )
    .unwrap();
    let skill_dir = profile.join("skills/demo");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: demo\ndescription: Demo skill from dashboard test\ncategory: tests\n---\n# Demo\n\nBody text for dashboard.\n",
    )
    .unwrap();
    profile
}

fn spawn_gateway(
    state: &Path,
    host: &str,
    token: &str,
    extra_env: &[(&str, &str)],
) -> (ChildGuard, String, std::path::PathBuf) {
    let stderr_path = state.join("gateway.stderr");
    let stderr_file = std::fs::File::create(&stderr_path).unwrap();
    let mut command = hermes_command();
    command
        .env("API_SERVER_HOST", host)
        .env("API_SERVER_PORT", "0")
        .env("API_SERVER_KEY", "synthetic-gateway-key-32-characters")
        .env("HERMES_DASHBOARD_SESSION_TOKEN", token);
    for (name, value) in extra_env {
        command.env(name, value);
    }
    command
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .arg("gateway")
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr_file));
    let mut child = ChildGuard(command.spawn().unwrap());
    let base = wait_for_gateway_address(&mut child.0, &stderr_path);
    (child, base, stderr_path)
}

fn session_cookie(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| {
            value.starts_with("hermes_session_at=")
                || value.starts_with("__Host-hermes_session_at=")
        })
        .map(|value| value.split(';').next().unwrap_or(value).to_owned())
}

async fn mock_provider() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut bytes = Vec::new();
                let mut chunk = [0_u8; 4096];
                let header_end;
                loop {
                    let Ok(count) = stream.read(&mut chunk).await else {
                        return;
                    };
                    if count == 0 {
                        return;
                    }
                    bytes.extend_from_slice(&chunk[..count]);
                    if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                        header_end = index + 4;
                        break;
                    }
                }
                let headers = String::from_utf8_lossy(&bytes[..header_end]).to_ascii_lowercase();
                let length = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                while bytes.len() < header_end + length {
                    let Ok(count) = stream.read(&mut chunk).await else {
                        return;
                    };
                    if count == 0 {
                        return;
                    }
                    bytes.extend_from_slice(&chunk[..count]);
                }
                let request: Value =
                    serde_json::from_slice(&bytes[header_end..header_end + length])
                        .unwrap_or(Value::Null);
                let streaming = request["stream"].as_bool().unwrap_or(false);
                let body = if streaming {
                    [
                        json!({"choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}),
                        json!({"choices":[{"index":0,"delta":{"content":"Hello "},"finish_reason":null}]}),
                        json!({"choices":[{"index":0,"delta":{"content":"stream"},"finish_reason":null}]}),
                        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                    ]
                    .iter()
                    .map(|frame| format!("data: {frame}\n\n"))
                    .chain(std::iter::once("data: [DONE]\n\n".to_owned()))
                    .collect::<String>()
                } else {
                    json!({"choices":[{"message":{"role":"assistant","content":"Hello sync"},"finish_reason":"stop"}]})
                        .to_string()
                };
                let content_type = if streaming {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    (addr, task)
}

#[tokio::test]
async fn dashboard_auth_denials_public_paths_assets_and_status() {
    const TOKEN: &str = "dashboard-session-token-32-characters";
    let state = tempdir().unwrap();
    seed_profile(state.path(), None);
    let (_child, base, _stderr) = spawn_gateway(state.path(), "127.0.0.1", TOKEN, &[]);
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();

    // Embedded assets require no Node build and are served from the binary.
    let response = client.get(format!("{base}/")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let csp = response
        .headers()
        .get("content-security-policy")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(csp.contains("default-src 'self'"));
    let html = response.text().await.unwrap();
    assert!(html.contains("Hermes Agent Dashboard"));
    assert!(html.contains("/assets/dashboard.js"));
    assert!(html.contains("/assets/dashboard.css"));

    let response = client
        .get(format!("{base}/assets/dashboard.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let js = response.text().await.unwrap();
    assert!(js.contains("/api/sessions"));
    assert!(js.contains("/chat/stream"));
    assert!(js.contains("/api/auth/me"));

    let response = client
        .get(format!("{base}/assets/dashboard.css"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.text().await.unwrap().contains("--accent"));

    let response = client.get(format!("{base}/login")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let login_html = response.text().await.unwrap();
    assert!(login_html.contains("Session token"));
    assert!(login_html.contains("/assets/login.js"));

    // Loopback public status/health metadata.
    let status: Value = client
        .get(format!("{base}/api/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["gateway_state"], "running");
    assert_eq!(status["auth_required"], false);
    assert_eq!(status["auth_providers"][0], "session-token");
    assert!(status["active_sessions"].is_number());
    assert!(status["hermes_home"].is_string());
    let health: Value = client
        .get(format!("{base}/api/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["auth_required"], false);
    let defaults: Value = client
        .get(format!("{base}/api/config/defaults"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(defaults.is_object());
    let schema: Value = client
        .get(format!("{base}/api/config/schema"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(schema["fields"].is_object());
    assert!(schema["category_order"].is_array());
    let providers: Value = client
        .get(format!("{base}/api/auth/providers"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(providers["providers"][0]["name"], "session-token");
    let themes: Value = client
        .get(format!("{base}/api/dashboard/themes"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(themes["active"], "default");
    assert!(themes["themes"].as_array().unwrap().len() >= 8);
    let plugins: Value = client
        .get(format!("{base}/api/dashboard/plugins"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(plugins, json!([]));

    // Protected JSON endpoints fail closed with the upstream 401 envelope.
    for path in [
        "/api/sessions",
        "/api/config",
        "/api/env",
        "/api/model/options",
        "/api/providers",
        "/api/tools/toolsets",
        "/api/skills",
        "/api/auth/me",
    ] {
        let response = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(response.status(), 401, "{path}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"], "unauthenticated", "{path}");
        assert_eq!(body["detail"], "Unauthorized", "{path}");
        assert_eq!(body["reason"], "no_cookie", "{path}");
        assert_eq!(body["login_url"], "/login", "{path}");
    }
    let response = client
        .post(format!("{base}/api/auth/ws-ticket"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);

    // Wrong bearer fails closed and does not fall through to other credentials.
    let response = client
        .get(format!("{base}/api/auth/me"))
        .bearer_auth("wrong-token")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(
        response.json::<Value>().await.unwrap()["reason"],
        "invalid_or_expired_session"
    );

    // Wrong session header alone leaves reason no_cookie.
    let response = client
        .get(format!("{base}/api/auth/me"))
        .header("X-Hermes-Session-Token", "wrong-token")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(
        response.json::<Value>().await.unwrap()["reason"],
        "no_cookie"
    );

    // Deployment bearer and X-Hermes-Session-Token both authorize.
    let response = client
        .get(format!("{base}/api/auth/me"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let me: Value = response.json().await.unwrap();
    assert_eq!(me["provider"], "session-token");
    assert_eq!(me["user_id"], "local");

    let response = client
        .get(format!("{base}/api/auth/me"))
        .header("X-Hermes-Session-Token", TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    let response = client
        .get(format!("{base}/api/sessions"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert!(body["sessions"].is_array());
    assert!(body["total"].is_number());

    // DNS-rebinding Host guard rejects a non-loopback host on a loopback bind.
    let response = client
        .get(format!("{base}/api/status"))
        .header("host", "evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("Invalid Host header")
    );
}

#[tokio::test]
async fn dashboard_cookie_login_csrf_origin_and_logout() {
    const TOKEN: &str = "dashboard-session-token-32-characters";
    let state = tempdir().unwrap();
    seed_profile(state.path(), None);
    let (_child, base, _stderr) = spawn_gateway(state.path(), "127.0.0.1", TOKEN, &[]);
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();

    // Wrong token does not set a cookie.
    let response = client
        .post(format!("{base}/auth/password-login"))
        .json(&json!({"provider": "session-token", "password": "wrong"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    assert!(session_cookie(&response).is_none());

    // Login sets an HttpOnly SameSite=Lax session cookie.
    let response = client
        .post(format!("{base}/auth/password-login"))
        .json(&json!({"provider": "session-token", "password": TOKEN, "next": "/"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let raw_cookie = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with("hermes_session_at="))
        .expect("login sets hermes_session_at")
        .to_owned();
    assert!(raw_cookie.contains("HttpOnly"));
    assert!(raw_cookie.contains("SameSite=Lax"));
    assert!(raw_cookie.contains("Path=/"));
    let cookie = session_cookie(&response).unwrap();

    let me: Value = client
        .get(format!("{base}/api/auth/me"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(me["provider"], "session-token");

    // Cookie writes without an Origin (native/curl shape) are allowed.
    let ticket: Value = client
        .post(format!("{base}/api/auth/ws-ticket"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ticket["ttl_seconds"], 30);
    assert!(ticket["ticket"].as_str().unwrap().len() >= 32);

    // Same-origin browser write passes.
    let response = client
        .post(format!("{base}/api/auth/ws-ticket"))
        .header("cookie", &cookie)
        .header("origin", &base)
        .header("sec-fetch-site", "same-origin")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    // Cross-origin Origin is refused for cookie-authenticated writes.
    for origin in ["http://evil.example", "https://127.0.0.1:1"] {
        let response = client
            .post(format!("{base}/api/auth/ws-ticket"))
            .header("cookie", &cookie)
            .header("origin", origin)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403, "{origin}");
    }

    // Sec-Fetch-Site naming another page is refused even without Origin.
    for site in ["cross-site", "same-site"] {
        let response = client
            .post(format!("{base}/api/auth/ws-ticket"))
            .header("cookie", &cookie)
            .header("sec-fetch-site", site)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403, "{site}");
    }

    // Bearer/header credentials carry their own secret and bypass cookie write checks.
    let response = client
        .post(format!("{base}/api/auth/ws-ticket"))
        .bearer_auth(TOKEN)
        .header("origin", "http://evil.example")
        .header("sec-fetch-site", "cross-site")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    // Cross-origin logout with cookies is refused; same-origin logout clears and revokes.
    let response = client
        .post(format!("{base}/auth/logout"))
        .header("cookie", &cookie)
        .header("origin", "http://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    let response = client
        .post(format!("{base}/auth/logout"))
        .header("cookie", &cookie)
        .header("origin", &base)
        .header("sec-fetch-site", "same-origin")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 302);
    assert!(
        response
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|value| value.contains("Max-Age=0"))
    );
    let response = client
        .get(format!("{base}/api/auth/me"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(
        response.json::<Value>().await.unwrap()["reason"],
        "invalid_or_expired_session"
    );

    // HTTPS shape uses the __Host- prefix with Secure.
    let response = client
        .post(format!("{base}/auth/login"))
        .header("x-forwarded-proto", "https")
        .json(&json!({"token": TOKEN}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let raw = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with("__Host-hermes_session_at="))
        .unwrap();
    assert!(raw.contains("Secure"));
    assert!(raw.contains("HttpOnly"));
}

#[tokio::test]
async fn dashboard_endpoints_shapes_redaction_sessions_and_chat_streaming() {
    const TOKEN: &str = "dashboard-session-token-32-characters";
    let (provider_addr, provider_task) = mock_provider().await;
    let state = tempdir().unwrap();
    seed_profile(state.path(), Some(provider_addr));
    let (_child, base, _stderr) = spawn_gateway(
        state.path(),
        "127.0.0.1",
        TOKEN,
        &[("OPENROUTER_API_KEY", "sk-openrouter-secret-value")],
    );
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();

    // Config redacts credential-shaped values and strips internal keys.
    let config: Value = client
        .get(format!("{base}/api/config?include_defaults=0"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(config["model"], "profile-model");
    assert_eq!(config["providers"]["custom"]["api_key"], "***");
    assert_eq!(config["telegram"]["bot_token"], "***");
    let serialized = config.to_string();
    assert!(!serialized.contains("sk-super-secret"));
    assert!(!serialized.contains("sk-custom-secret"));
    assert!(!serialized.contains("super-secret-bot-token"));
    assert!(!serialized.contains("_config_version"));

    // Env catalog redacts values while reporting presence.
    let env: Value = client
        .get(format!("{base}/api/env"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(env["OPENROUTER_API_KEY"]["is_set"], true);
    assert!(
        env["OPENROUTER_API_KEY"]["redacted_value"]
            .as_str()
            .unwrap()
            .starts_with("«redacted")
    );
    assert!(!env.to_string().contains("sk-env-secret"));
    assert!(!env.to_string().contains("sk-openrouter-secret"));

    // Model info (public) and model options (protected).
    let info: Value = client
        .get(format!("{base}/api/model/info"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(info["model"], "profile-model");
    assert_eq!(info["config_context_length"], 8192);
    assert_eq!(info["effective_context_length"], 8192);
    let options: Value = client
        .get(format!("{base}/api/model/options?include_unconfigured=1"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(options["model"], "profile-model");
    let providers = options["providers"].as_array().unwrap();
    assert!(
        providers
            .iter()
            .any(|row| row["slug"] == "openrouter" && row["authenticated"] == true)
    );
    assert!(
        providers
            .iter()
            .any(|row| row["slug"] == "custom" && row["is_user_defined"] == true)
    );

    // Toolsets and skills.
    let toolsets: Value = client
        .get(format!("{base}/api/tools/toolsets"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let toolsets = toolsets.as_array().unwrap();
    assert!(
        toolsets
            .iter()
            .any(|row| row["name"] == "todo" && row["enabled"] == true)
    );
    assert!(
        toolsets
            .iter()
            .any(|row| row["name"] == "skills" && row["tools"].as_array().unwrap().len() >= 2)
    );
    let skills: Value = client
        .get(format!("{base}/api/skills"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let skills = skills.as_array().unwrap();
    let demo = skills.iter().find(|row| row["name"] == "demo").unwrap();
    assert_eq!(demo["description"], "Demo skill from dashboard test");
    assert_eq!(demo["enabled"], true);
    assert_eq!(demo["provenance"], "agent");
    let content: Value = client
        .get(format!("{base}/api/skills/content?name=demo"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        content["content"]
            .as_str()
            .unwrap()
            .contains("Body text for dashboard")
    );
    let missing = client
        .get(format!("{base}/api/skills/content?name=missing"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);

    // Chat requires an existing session; dashboard creates it first, then streams named SSE events.
    let created = client
        .post(format!("{base}/api/sessions"))
        .bearer_auth(TOKEN)
        .json(&json!({"id": "dash-chat-1", "title": "Dashboard chat", "source": "dashboard"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let response = client
        .post(format!("{base}/api/sessions/dash-chat-1/chat/stream"))
        .bearer_auth(TOKEN)
        .json(&json!({"message": "Say stream"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("x-hermes-session-id")
            .unwrap()
            .to_str()
            .unwrap(),
        "dash-chat-1"
    );
    let content_type = response
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        content_type.starts_with("text/event-stream"),
        "{content_type}"
    );
    let stream = response.text().await.unwrap();
    for event in [
        "event: run.started",
        "event: message.started",
        "event: assistant.delta",
        "event: assistant.completed",
        "event: run.completed",
        "event: done",
    ] {
        assert!(stream.contains(event), "{event} missing from {stream}");
    }
    assert!(stream.contains("Hello "));
    assert!(stream.contains("stream"));
    let completed_line = stream
        .lines()
        .skip_while(|line| !line.starts_with("event: assistant.completed"))
        .nth(1)
        .unwrap();
    let payload: Value =
        serde_json::from_str(completed_line.strip_prefix("data: ").unwrap()).unwrap();
    assert_eq!(payload["content"], "Hello stream");
    assert_eq!(payload["session_id"], "dash-chat-1");
    assert!(payload["seq"].as_u64().unwrap() > 0);

    // Session listing/detail/messages reflect the streamed turn.
    let sessions: Value = client
        .get(format!("{base}/api/sessions?limit=10&order=recent"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sessions = sessions["sessions"].as_array().unwrap();
    let row = sessions
        .iter()
        .find(|row| row["id"] == "dash-chat-1")
        .expect("streamed session listed");
    assert_eq!(row["source"], "api_server");
    assert!(row["message_count"].as_u64().unwrap() >= 2);

    let detail: Value = client
        .get(format!("{base}/api/sessions/dash-chat-1"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["object"], "hermes.session");
    assert_eq!(detail["id"], "dash-chat-1");
    assert_eq!(detail["session"]["id"], "dash-chat-1");

    let messages: Value = client
        .get(format!(
            "{base}/api/sessions/dash-chat-1/messages?order=oldest"
        ))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let messages = messages["messages"].as_array().unwrap();
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"], "Say stream");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"], "Hello stream");
    let missing = client
        .get(format!("{base}/api/sessions/no-such-session"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    assert_eq!(
        missing.json::<Value>().await.unwrap()["detail"],
        "Session not found"
    );
    let bad_order = client
        .get(format!(
            "{base}/api/sessions/dash-chat-1/messages?order=sideways"
        ))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_order.status(), 400);

    // Non-streaming chat endpoint returns the completion object.
    let chat: Value = client
        .post(format!("{base}/api/sessions/dash-chat-1/chat"))
        .bearer_auth(TOKEN)
        .json(&json!({"message": "Say sync"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(chat["object"], "hermes.session.chat.completion");
    assert_eq!(chat["status"], "completed");
    assert_eq!(chat["session_id"], "dash-chat-1");
    assert_eq!(chat["message"]["role"], "assistant");
    assert_eq!(chat["message"]["content"], "Hello sync");
    assert!(chat["usage"]["total_tokens"].as_u64().is_some());

    provider_task.abort();
}

#[tokio::test]
async fn dashboard_public_bind_reports_auth_required_and_withholds_host_detail() {
    const TOKEN: &str = "dashboard-session-token-32-characters";
    let state = tempdir().unwrap();
    seed_profile(state.path(), None);
    let (_child, base, _stderr) = spawn_gateway(state.path(), "0.0.0.0", TOKEN, &[]);
    let connect_base = if let Some(rest) = base.strip_prefix("http://0.0.0.0:") {
        format!("http://127.0.0.1:{rest}")
    } else {
        base.clone()
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let status: Value = client
        .get(format!("{connect_base}/api/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["auth_required"], true);
    assert_eq!(status["auth_flows"][0], "cookie");
    for withheld in [
        "hermes_home",
        "config_path",
        "env_path",
        "gateway_pid",
        "gateway_health_url",
    ] {
        assert!(
            status.get(withheld).is_none(),
            "{withheld} leaked in gated mode"
        );
    }
    let response = client
        .get(format!("{connect_base}/api/sessions"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    let response = client
        .get(format!("{connect_base}/api/sessions"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn dashboard_browser_connect_route_publishes_and_clears_live_override() {
    const TOKEN: &str = "dashboard-session-token-32-characters";
    let state = tempdir().unwrap();
    seed_profile(state.path(), None);
    let (_child, base, _stderr) = spawn_gateway(state.path(), "127.0.0.1", TOKEN, &[]);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cdp_addr = listener.local_addr().unwrap();
    let cdp_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let Ok(count) = stream.read(&mut chunk).await else {
                    return;
                };
                if count == 0 {
                    return;
                }
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let body = json!({
                "webSocketDebuggerUrl": format!("ws://{cdp_addr}/devtools/browser/fake-id")
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let status: Value = client
        .get(format!("{base}/api/tools/browser/status"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["connected"], false);
    assert_eq!(status["source"], "none");
    assert!(status["cloud_providers"].is_array());

    let response = client
        .post(format!("{base}/api/tools/browser/connect"))
        .bearer_auth(TOKEN)
        .json(&json!({"url": format!("http://{cdp_addr}")}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let connected: Value = response.json().await.unwrap();
    assert_eq!(connected["connected"], true);
    assert_eq!(
        connected["url"],
        format!("ws://{cdp_addr}/devtools/browser/fake-id")
    );
    assert_eq!(connected["status"]["source"], "live_connect");

    let connected_status: Value = client
        .get(format!("{base}/api/tools/browser/status"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(connected_status["connected"], true);
    assert_eq!(connected_status["live"], connected["url"]);

    let response = client
        .post(format!("{base}/api/tools/browser/connect"))
        .bearer_auth(TOKEN)
        .json(&json!({"url": "ftp://invalid.example"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let rejected: Value = response.json().await.unwrap();
    assert_eq!(rejected["connected"], false);

    let disconnected: Value = client
        .post(format!("{base}/api/tools/browser/disconnect"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(disconnected["connected"], false);
    assert_eq!(disconnected["status"]["source"], "none");

    let computer_use: Value = client
        .get(format!("{base}/api/tools/computer-use/status"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(computer_use["status"]["platform_supported"].is_boolean());
    assert_eq!(
        computer_use["permission_capabilities"]["permission_mode"],
        "standard"
    );

    let unauthenticated = client
        .get(format!("{base}/api/tools/browser/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), 401);
    cdp_task.abort();
}
