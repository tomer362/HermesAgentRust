#![forbid(unsafe_code)]

//! Loopback platform+gateway continuity tests: Telegram inbound through the real gateway router
//! with a loopback Bot API and Chat Completions provider, plus an API-server loopback test for
//! hosted-room authority-epoch fencing and relay transport denial.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

const API_KEY: &str = "synthetic-gateway-key-32-characters";
const INSTALL_ID: &str = "0123456789abcdef0123456789abcdef";

struct ChildGuard(Child);

impl ChildGuard {
    fn kill_now(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct FakeTelegram {
    updates: Mutex<Vec<Value>>,
    sent: Mutex<Vec<Value>>,
    next_update: Mutex<i64>,
}

impl FakeTelegram {
    fn push(&self, user: i64, text: &str) {
        let mut next = self.next_update.lock().unwrap();
        *next += 1;
        self.updates.lock().unwrap().push(json!({
            "update_id": *next,
            "message": {
                "message_id": *next * 10,
                "date": 1_700_000_000,
                "text": text,
                "chat": {"id": user, "type": "private"},
                "from": {"id": user, "is_bot": false, "first_name": format!("User{user}")},
            },
        }));
    }

    fn sent(&self) -> Vec<Value> {
        self.sent.lock().unwrap().clone()
    }

    fn texts(&self) -> Vec<String> {
        self.sent()
            .iter()
            .filter_map(|body| body["text"].as_str().map(str::to_owned))
            .collect()
    }
}

async fn telegram_api(
    State(telegram): State<Arc<FakeTelegram>>,
    axum::extract::Path((bot, method)): axum::extract::Path<(String, String)>,
    Json(body): Json<Value>,
) -> Json<Value> {
    assert_eq!(bot, "bot123:SECRET");
    let result = match method.as_str() {
        "getMe" => json!({"id": 1, "is_bot": true, "username": "hermes_test_bot"}),
        "getUpdates" => {
            let offset = body.get("offset").and_then(Value::as_i64).unwrap_or(0);
            let mut ready = Vec::new();
            {
                let mut updates = telegram.updates.lock().unwrap();
                let mut rest = Vec::new();
                for update in updates.drain(..) {
                    let id = update["update_id"].as_i64().unwrap_or(0);
                    if id >= offset {
                        ready.push(update);
                    } else {
                        rest.push(update);
                    }
                }
                *updates = rest;
            }
            if ready.is_empty() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Value::Array(ready)
        }
        "sendMessage" => {
            let id = {
                let mut sent = telegram.sent.lock().unwrap();
                sent.push(body);
                5000 + sent.len() as i64
            };
            json!({"message_id": id})
        }
        _ => json!(true),
    };
    Json(json!({"ok": true, "result": result}))
}

#[derive(Default)]
struct FakeProvider {
    requests: Mutex<Vec<Value>>,
    hold_match: Mutex<Option<String>>,
    received: tokio::sync::Notify,
    gate: tokio::sync::Notify,
}

impl FakeProvider {
    fn set_hold(&self, needle: Option<&str>) {
        *self.hold_match.lock().unwrap() = needle.map(str::to_owned);
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

async fn completions(
    State(provider): State<Arc<FakeProvider>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let index = {
        let mut requests = provider.requests.lock().unwrap();
        requests.push(body.clone());
        requests.len()
    };
    let should_hold = provider
        .hold_match
        .lock()
        .unwrap()
        .clone()
        .is_some_and(|needle| body["messages"].to_string().contains(&needle));
    if should_hold {
        provider.received.notify_one();
        provider.gate.notified().await;
    }
    Json(json!({
        "choices": [{"message": {"role": "assistant", "content": format!("Answer {index}")},
                     "finish_reason": "stop"}],
    }))
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

fn hermes_command(state: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command.env_clear();
    #[cfg(windows)]
    for name in ["SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .arg("--state-dir")
        .arg(state)
        .args(["--profile", "coder"]);
    command
}

fn write_profile_config(
    state: &Path,
    provider_base: &str,
    telegram_base: Option<&str>,
    tail: &str,
) {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    let mut config = format!(
        "model:\n  default: profile-model\n  base_url: {provider_base}/v1/\nmemory:\n  memory_enabled: false\n  user_profile_enabled: false\n{tail}\n"
    );
    if let Some(telegram_base) = telegram_base {
        config.push_str(&format!(
            "platforms:\n  telegram:\n    base_url: {telegram_base}/bot\n"
        ));
    }
    std::fs::write(profile.join("config.yaml"), config).unwrap();
}

async fn spawn_gateway(state: &Path, envs: &[(&str, &str)], expect: &str) -> ChildGuard {
    let mut command = hermes_command(state);
    command
        .args(["gateway"])
        .envs(envs.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = ChildGuard(command.spawn().unwrap());
    let stdout = child.0.stdout.take().unwrap();
    let needle = expect.to_owned();
    let line = tokio::task::spawn_blocking(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return String::new();
            }
            if line.contains(&needle) {
                return line;
            }
        }
    })
    .await
    .unwrap();
    assert!(line.contains(expect), "unexpected gateway output: {line:?}");
    child
}

fn gateway_envs<'a>(telegram: bool, envs: &'a [(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut all = envs.to_vec();
    if telegram {
        all.push(("TELEGRAM_BOT_TOKEN", "123:SECRET"));
        all.push(("HERMES_CHAT_COMPLETIONS_API_KEY", "provider-secret"));
    }
    all
}

async fn wait_sent(telegram: &FakeTelegram, min: usize) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let sent = telegram.sent();
        if sent.len() >= min {
            return sent;
        }
        assert!(
            Instant::now() < deadline,
            "only {} replies: {:?}",
            sent.len(),
            telegram.texts()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_text(telegram: &FakeTelegram, needle: &str) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let sent = telegram.sent();
        if sent.iter().any(|body| {
            body["text"]
                .as_str()
                .is_some_and(|text| text.contains(needle))
        }) {
            return sent;
        }
        assert!(
            Instant::now() < deadline,
            "no reply containing {needle:?}: {:?}",
            telegram.texts()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_requests(provider: &FakeProvider, min: usize) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let requests = provider.requests();
        if requests.len() >= min {
            return requests;
        }
        assert!(
            Instant::now() < deadline,
            "only {} provider requests",
            requests.len()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn user_texts(request: &Value) -> Vec<String> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .map(|message| message["content"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[tokio::test]
async fn loopback_telegram_queue_steer_new_and_drain_gating() {
    let telegram = Arc::new(FakeTelegram::default());
    let provider = Arc::new(FakeProvider::default());
    let bot_base = serve(
        Router::new()
            .route("/{bot}/{method}", post(telegram_api))
            .with_state(telegram.clone()),
    )
    .await;
    let model_base = serve(
        Router::new()
            .route("/v1/chat/completions", post(completions))
            .with_state(provider.clone()),
    )
    .await;
    let state = tempdir().unwrap();
    write_profile_config(
        state.path(),
        &model_base,
        Some(&bot_base),
        "display:\n  busy_input_mode: queue",
    );
    let _child = spawn_gateway(
        state.path(),
        &gateway_envs(true, &[("TELEGRAM_ALLOWED_USERS", "42")]),
        "Gateway platform connected: telegram",
    )
    .await;
    provider.set_hold(Some("slow-first"));
    telegram.push(42, "slow-first");
    provider.received.notified().await;
    telegram.push(42, "queued-second");
    let sent = wait_text(&telegram, "Queued for the next turn").await;
    assert_eq!(
        sent.last().unwrap()["text"],
        "⏳ Queued for the next turn. I'll respond once the current task finishes."
    );
    provider.set_hold(None);
    provider.gate.notify_one();
    wait_text(&telegram, "Answer 2").await;
    let requests = wait_requests(&provider, 2).await;
    assert_eq!(
        user_texts(&requests[1]),
        vec!["slow-first", "queued-second"]
    );

    // /steer while busy: accepted now; a turn without a tool boundary falls back to the queue.
    provider.set_hold(Some("slow-steer"));
    telegram.push(42, "slow-steer");
    provider.received.notified().await;
    let before = telegram.sent().len();
    telegram.push(42, "/steer follow up");
    let sent = wait_text(&telegram, "Steering the current turn").await;
    assert!(
        sent.len() > before,
        "expected a steer acknowledgement: {:?}",
        telegram.texts()
    );
    provider.set_hold(None);
    provider.gate.notify_one();
    let requests = wait_requests(&provider, 4).await;
    assert!(
        requests
            .iter()
            .any(|request| user_texts(request).contains(&"follow up".to_owned())),
        "{:?}",
        requests.iter().map(user_texts).collect::<Vec<_>>()
    );

    // /new starts a fresh session; the next turn no longer contains earlier user text.
    telegram.push(42, "/new");
    wait_text(&telegram, "Session reset! Starting fresh.").await;
    telegram.push(42, "fresh-start");
    wait_text(&telegram, "Answer 5").await;
    let requests = wait_requests(&provider, 5).await;
    assert_eq!(user_texts(&requests[4]), vec!["fresh-start"]);

    // Drain marker refuses new turns without reaching the provider.
    let profile_root = state.path().join("profiles").join("coder");
    std::fs::write(
        profile_root.join(".drain_request.json"),
        json!({"action": "drain", "principal": "test"}).to_string(),
    )
    .unwrap();
    let before = provider.requests().len();
    telegram.push(42, "blocked-while-draining");
    wait_text(&telegram, "not accepting new work").await;
    assert_eq!(provider.requests().len(), before);
    std::fs::remove_file(profile_root.join(".drain_request.json")).unwrap();
    telegram.push(42, "after-drain");
    wait_text(&telegram, "Answer 6").await;
    let requests = wait_requests(&provider, before + 1).await;
    assert_eq!(
        user_texts(requests.last().unwrap())
            .last()
            .map(String::as_str),
        Some("after-drain")
    );
}

fn routes_file(state: &Path) -> Value {
    let raw = std::fs::read(state.join("profiles/coder/sessions/gateway_routes.json")).unwrap();
    serde_json::from_slice(&raw).unwrap()
}

#[tokio::test]
async fn loopback_telegram_resumes_queued_turns_after_restart() {
    let telegram = Arc::new(FakeTelegram::default());
    let provider = Arc::new(FakeProvider::default());
    let bot_base = serve(
        Router::new()
            .route("/{bot}/{method}", post(telegram_api))
            .with_state(telegram.clone()),
    )
    .await;
    let model_base = serve(
        Router::new()
            .route("/v1/chat/completions", post(completions))
            .with_state(provider.clone()),
    )
    .await;
    let state = tempdir().unwrap();
    write_profile_config(
        state.path(),
        &model_base,
        Some(&bot_base),
        "display:\n  busy_input_mode: queue",
    );
    let envs = gateway_envs(true, &[("TELEGRAM_ALLOWED_USERS", "42")]);
    let mut first =
        spawn_gateway(state.path(), &envs, "Gateway platform connected: telegram").await;
    provider.set_hold(Some("resume-first"));
    telegram.push(42, "resume-first");
    provider.received.notified().await;
    telegram.push(42, "resume-second");
    wait_text(&telegram, "Queued for the next turn").await;
    let route_before = routes_file(state.path());
    let key = "agent:coder:telegram:dm:42";
    let session_before = route_before[key]["session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        route_before[key]["pending"].as_array().unwrap().len(),
        2,
        "{route_before}"
    );

    // Abrupt restart: pending events are already durable, so the next gateway resumes them.
    first.kill_now();
    drop(first);
    provider.set_hold(None);
    provider.gate.notify_one();
    let _second = spawn_gateway(state.path(), &envs, "Gateway platform connected: telegram").await;
    let requests = wait_requests(&provider, 3).await;
    assert!(
        requests
            .iter()
            .any(|request| user_texts(request).contains(&"resume-second".to_owned())),
        "{:?}",
        requests.iter().map(user_texts).collect::<Vec<_>>()
    );
    let last_second = requests
        .iter()
        .rposition(|request| user_texts(request).contains(&"resume-second".to_owned()))
        .unwrap();
    assert!(
        user_texts(&requests[last_second])
            .iter()
            .any(|text| text == "resume-first")
    );
    wait_sent(&telegram, 3).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    let route_after = loop {
        let routes = routes_file(state.path());
        if routes[key]["pending"].as_array().is_none_or(Vec::is_empty) {
            break routes;
        }
        assert!(
            Instant::now() < deadline,
            "pending did not settle: {routes}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(route_after[key]["session_id"], json!(session_before));
}

fn hex_sha256(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[tokio::test]
async fn loopback_api_room_authority_epoch_and_relay_denial() {
    let state = tempdir().unwrap();
    let profile = state.path().join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(state.path().join("install_id"), format!("{INSTALL_ID}\n")).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "gateway:\n  room_link_url: relay://relay.example.test/room\n",
    )
    .unwrap();
    let authority = format!("install:{INSTALL_ID}");
    hermes_sqlite::create_hosted_room(
        &profile,
        "room-1",
        "Room One",
        r#"[{"member_id":"member-1"}]"#,
        &authority,
        100.0,
    )
    .unwrap();
    let (base, _child) = spawn_api_gateway(state.path()).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let invitation = json!({
        "room_id": "room-1",
        "home_install_id": "home-install",
        "authority_gateway_id": authority,
        "authority_epoch": 1,
        "member_id": "member-1",
    });
    let response = client
        .post(format!("{base}/v1/room-members/invitations"))
        .bearer_auth(API_KEY)
        .json(&invitation)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::CREATED, "{body}");
    let grant = body["grant"].as_str().unwrap().to_owned();
    let catalog = body["catalog"].clone();
    let auth = format!("HermesRoom {grant}");

    let response = client
        .get(format!("{base}/v1/room-members/capabilities"))
        .header("authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let capabilities: Value = response.json().await.unwrap();
    assert_eq!(capabilities["catalog"]["link_modes"], json!(["direct"]));
    assert_eq!(
        capabilities["catalog"]["endpoint"],
        json!({"available": false, "reason": "invalid_configuration"})
    );

    let prompt = "room task";
    let dispatch = json!({
        "protocol_version": 2,
        "room_id": "room-1",
        "home_install_id": "home-install",
        "authority_gateway_id": authority,
        "authority_epoch": 1,
        "member_id": "member-1",
        "target_install_id": catalog["installation_id"],
        "target_profile": "coder",
        "task_id": "task-1",
        "execution_generation": 1,
        "source_event_seq": 1,
        "cancellation_scope_id": "cancel-1",
        "prompt": prompt,
        "prompt_digest": hex_sha256(prompt.as_bytes()),
        "capability_digest": catalog["catalog_digest"],
        "execution_policy_digest": catalog["execution_policy"]["policy_digest"],
        "trace_id": "trace-1",
    });
    let mut relay_dispatch = dispatch.clone();
    relay_dispatch["link_mode"] = json!("relay");
    let response = client
        .post(format!("{base}/v1/runs"))
        .header("authorization", &auth)
        .header("Idempotency-Key", "room:task-1:1")
        .json(&json!({"input": prompt, "hosted_room_dispatch": relay_dispatch}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "invalid_room_dispatch");

    // A claimed authority epoch fences grants minted for the old epoch.
    let claimed = hermes_sqlite::claim_hosted_room_authority(
        &profile,
        "room-1",
        &authority,
        1,
        "gateway-new",
        "claim-1",
        200.0,
    )
    .unwrap();
    assert_eq!(claimed.authority_epoch, 2);
    let response = client
        .get(format!("{base}/v1/room-members/capabilities"))
        .header("authorization", &auth)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "room_reauthorization_required");
    let response = client
        .post(format!("{base}/v1/runs"))
        .header("authorization", &auth)
        .header("Idempotency-Key", "room:task-1:1")
        .json(&json!({"input": prompt, "hosted_room_dispatch": dispatch}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "room_reauthorization_required");

    // A fresh invitation for the new epoch works again.
    let fresh = json!({
        "room_id": "room-1",
        "home_install_id": "home-install",
        "authority_gateway_id": "gateway-new",
        "authority_epoch": 2,
        "member_id": "member-1",
    });
    let response = client
        .post(format!("{base}/v1/room-members/invitations"))
        .bearer_auth(API_KEY)
        .json(&fresh)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::CREATED, "{body}");
    let auth = format!("HermesRoom {}", body["grant"].as_str().unwrap());
    let response = client
        .get(format!("{base}/v1/room-members/capabilities"))
        .header("authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
}

async fn spawn_api_gateway(state: &Path) -> (String, ChildGuard) {
    let mut command = hermes_command(state);
    command
        .args(["gateway"])
        .env("API_SERVER_HOST", "127.0.0.1")
        .env("API_SERVER_PORT", "0")
        .env("API_SERVER_KEY", API_KEY)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = ChildGuard(command.spawn().unwrap());
    let stdout = child.0.stdout.take().unwrap();
    let line = tokio::task::spawn_blocking(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        line
    })
    .await
    .unwrap();
    let base = line
        .trim()
        .strip_prefix("Gateway API listening at ")
        .unwrap_or_else(|| panic!("unexpected gateway output {line:?}"))
        .to_owned();
    (base, child)
}
