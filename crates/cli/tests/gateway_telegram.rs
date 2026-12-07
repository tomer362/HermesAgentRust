#![forbid(unsafe_code)]

//! `hermes gateway` end to end with Telegram: a loopback Bot API and a loopback Chat
//! Completions provider.

use std::io::BufRead;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path as UrlPath, State};
use axum::routing::post;
use serde_json::{Value, json};
use tempfile::tempdir;

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct Telegram {
    updates: Mutex<Vec<Value>>,
    sent: Mutex<Vec<Value>>,
    next_update: Mutex<i64>,
}

impl Telegram {
    fn push(&self, user: i64, text: &str) {
        let mut next = self.next_update.lock().unwrap();
        *next += 1;
        self.updates.lock().unwrap().push(json!({
            "update_id": *next,
            "message": {
                "message_id": *next * 10, "date": 1_700_000_000, "text": text,
                "chat": {"id": user, "type": "private"},
                "from": {"id": user, "is_bot": false, "first_name": format!("User{user}")},
            },
        }));
    }

    fn sent(&self) -> Vec<Value> {
        self.sent.lock().unwrap().clone()
    }
}

async fn bot_api(
    State(telegram): State<Arc<Telegram>>,
    UrlPath((bot, method)): UrlPath<(String, String)>,
    Json(body): Json<Value>,
) -> Json<Value> {
    assert_eq!(bot, "bot123:SECRET");
    let result = match method.as_str() {
        "getMe" => json!({"id": 1, "is_bot": true, "username": "hermes_test_bot"}),
        "getUpdates" => {
            let offset = body.get("offset").and_then(Value::as_i64).unwrap_or(0);
            let ready: Vec<Value> = telegram
                .updates
                .lock()
                .unwrap()
                .iter()
                .filter(|update| update["update_id"].as_i64().unwrap() >= offset)
                .cloned()
                .collect();
            if ready.is_empty() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Value::Array(ready)
        }
        "sendMessage" => {
            telegram.sent.lock().unwrap().push(body);
            json!({"message_id": 5000})
        }
        _ => json!(true),
    };
    Json(json!({"ok": true, "result": result}))
}

#[derive(Default)]
struct Provider {
    requests: Mutex<Vec<Value>>,
}

async fn completions(
    State(provider): State<Arc<Provider>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let count = {
        let mut requests = provider.requests.lock().unwrap();
        requests.push(body);
        requests.len()
    };
    Json(json!({
        "choices": [{"message": {"role": "assistant", "content": format!("Answer {count}")},
                     "finish_reason": "stop"}],
    }))
}

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

struct Setup {
    _state: tempfile::TempDir,
    state: std::path::PathBuf,
    telegram: Arc<Telegram>,
    provider: Arc<Provider>,
    _child: ChildGuard,
}

fn hermes(state: &Path) -> Command {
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

async fn start(env: &[(&str, &str)]) -> Setup {
    let telegram = Arc::new(Telegram::default());
    let provider = Arc::new(Provider::default());
    let bot_base = serve(
        axum::Router::new()
            .route("/{bot}/{method}", post(bot_api))
            .with_state(telegram.clone()),
    )
    .await;
    let model_base = serve(
        axum::Router::new()
            .route("/v1/chat/completions", post(completions))
            .with_state(provider.clone()),
    )
    .await;
    let temp = tempdir().unwrap();
    let state = temp.path().join("home");
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        format!(
            "model:\n  default: profile-model\n  base_url: {model_base}/v1/\nmemory:\n  memory_enabled: false\n  user_profile_enabled: false\nplatforms:\n  telegram:\n    base_url: {bot_base}/bot\n"
        ),
    )
    .unwrap();
    let mut command = hermes(&state);
    command
        .env("TELEGRAM_BOT_TOKEN", "123:SECRET")
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "provider-secret")
        .envs(env.iter().copied())
        .arg("gateway")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = ChildGuard(command.spawn().unwrap());
    let stdout = child.0.stdout.take().unwrap();
    let line = tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        std::io::BufReader::new(stdout)
            .read_line(&mut line)
            .unwrap();
        line
    })
    .await
    .unwrap();
    assert_eq!(line.trim(), "Gateway platform connected: telegram");
    Setup {
        _state: temp,
        state,
        telegram,
        provider,
        _child: child,
    }
}

async fn wait_for_sent(telegram: &Telegram, count: usize) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let sent = telegram.sent();
        if sent.len() >= count {
            return sent;
        }
        assert!(
            Instant::now() < deadline,
            "only {} replies: {sent:?}",
            sent.len()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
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
async fn allowed_users_chat_through_telegram_and_new_starts_over() {
    let setup = start(&[("TELEGRAM_ALLOWED_USERS", "42")]).await;
    setup.telegram.push(99, "let me in");
    setup.telegram.push(42, "hello");
    let sent = wait_for_sent(&setup.telegram, 1).await;
    assert_eq!(sent[0]["chat_id"], "42");
    assert_eq!(sent[0]["text"], "Answer 1");
    assert_eq!(sent[0]["reply_parameters"]["message_id"], 20);

    setup.telegram.push(42, "and then?");
    let sent = wait_for_sent(&setup.telegram, 2).await;
    assert_eq!(sent[1]["text"], "Answer 2");
    let requests = setup.provider.requests.lock().unwrap().clone();
    assert_eq!(user_texts(&requests[1]), vec!["hello", "and then?"]);

    setup.telegram.push(42, "/new");
    let sent = wait_for_sent(&setup.telegram, 3).await;
    assert_eq!(sent[2]["text"], "✨ Session reset! Starting fresh.");
    setup.telegram.push(42, "fresh start");
    let sent = wait_for_sent(&setup.telegram, 4).await;
    assert_eq!(sent[3]["text"], "Answer 3");
    let requests = setup.provider.requests.lock().unwrap().clone();
    assert_eq!(user_texts(&requests[2]), vec!["fresh start"]);
    // The stranger behind an allowlist got no reply.
    assert!(sent.iter().all(|message| message["chat_id"] == "42"));

    let routes: Value = serde_json::from_slice(
        &std::fs::read(
            setup
                .state
                .join("profiles/coder/sessions/gateway_routes.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(
        routes.get("agent:coder:telegram:dm:42").is_some(),
        "{routes}"
    );
}

#[tokio::test]
async fn strangers_pair_with_a_code_the_operator_approves() {
    let setup = start(&[]).await;
    setup.telegram.push(77, "hi bot");
    let sent = wait_for_sent(&setup.telegram, 1).await;
    let text = sent[0]["text"].as_str().unwrap();
    assert!(
        text.contains("hermes -p coder pairing approve telegram "),
        "{text}"
    );
    let code = text
        .split("Your pairing code: `")
        .nth(1)
        .and_then(|rest| rest.split('`').next())
        .unwrap()
        .to_owned();
    assert!(setup.provider.requests.lock().unwrap().is_empty());

    let approve = hermes(&setup.state)
        .args(["pairing", "approve", "telegram", &code])
        .output()
        .unwrap();
    assert!(approve.status.success());
    assert!(String::from_utf8_lossy(&approve.stdout).contains("Approved! User User77 (77)"));

    setup.telegram.push(77, "hi again");
    let sent = wait_for_sent(&setup.telegram, 2).await;
    assert_eq!(sent[1]["text"], "Answer 1");
}
