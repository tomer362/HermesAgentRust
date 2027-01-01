#![forbid(unsafe_code)]

//! `hermes send` CLI end-to-end against a loopback Telegram Bot API.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use axum::Json;
use axum::extract::{Path as UrlPath, State};
use axum::routing::post;
use serde_json::{Value, json};
use tempfile::TempDir;

#[derive(Default)]
struct Telegram {
    sent: std::sync::Mutex<Vec<Value>>,
}

async fn bot_api(
    State(telegram): State<std::sync::Arc<Telegram>>,
    UrlPath((bot, method)): UrlPath<(String, String)>,
    Json(body): Json<Value>,
) -> Json<Value> {
    assert_eq!(bot, "bot123:SECRET");
    let result = match method.as_str() {
        "sendMessage" => {
            telegram.sent.lock().unwrap().push(body);
            json!({"message_id": 5000})
        }
        _ => json!(true),
    };
    Json(json!({"ok": true, "result": result}))
}

async fn serve() -> (String, std::sync::Arc<Telegram>) {
    let telegram = std::sync::Arc::new(Telegram::default());
    let app = axum::Router::new()
        .route("/{bot}/{method}", post(bot_api))
        .with_state(telegram.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{address}"), telegram)
}

fn seed(state: &Path, base_url: &str) -> std::path::PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        format!(
            "platforms:\n  telegram:\n    enabled: true\n    token: \"123:SECRET\"\n    \
             base_url: \"{base_url}\"\n    home_channel:\n      chat_id: \"42\"\n      \
             thread_id: \"7\"\n"
        ),
    )
    .unwrap();
    profile
}

fn hermes(state: &Path, arguments: &[&str]) -> Output {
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
        .args(["--profile", "coder"])
        .args(arguments)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sends_text_to_home_channel_and_explicit_targets() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let (base_url, telegram) = serve().await;
    seed(&state, &base_url);

    let output = hermes(
        &state,
        &["send", "--to", "telegram", "hello from cli", "--json"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let payload: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(payload["success"], json!(true));
    assert_eq!(payload["platform"], json!("telegram"));
    assert_eq!(payload["chat_id"], json!("42"));
    assert_eq!(payload["message_id"], json!("5000"));
    assert!(
        payload["note"]
            .as_str()
            .unwrap()
            .contains("telegram home channel")
    );
    {
        let sent = telegram.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["chat_id"], json!("42"));
        assert_eq!(sent[0]["message_thread_id"], json!(7));
        assert_eq!(sent[0]["text"], json!("hello from cli"));
    }

    let file = temporary.path().join("body.md");
    std::fs::write(&file, "file body\n").unwrap();
    let output = hermes(
        &state,
        &[
            "send",
            "--to",
            "telegram:99:5",
            "--file",
            file.to_str().unwrap(),
            "--subject",
            "Alert",
            "--json",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let payload: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(payload["chat_id"], json!("99"));
    let sent = telegram.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1]["chat_id"], json!("99"));
    assert_eq!(sent[1]["message_thread_id"], json!(5));
    assert_eq!(sent[1]["text"], json!("Alert\n\nfile body"));
    drop(sent);

    // Human-readable success output prints "sent".
    let output = hermes(&state, &["send", "--to", "telegram:77", "plain"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output).trim(), "sent");
    // Quiet suppresses stdout.
    let output = hermes(&state, &["send", "--to", "telegram:77", "quiet", "--quiet"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reads_stdin_and_lists_configured_targets() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let (base_url, telegram) = serve().await;
    seed(&state, &base_url);

    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .args([
            "--profile",
            "coder",
            "send",
            "--to",
            "telegram:55",
            "--json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"piped body")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let sent = telegram.sent.lock().unwrap();
    assert_eq!(sent[0]["text"], json!("piped body"));
    drop(sent);

    let listed = hermes(&state, &["send", "--list", "--json"]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let payload: Value = serde_json::from_str(&stdout(&listed)).unwrap();
    assert_eq!(payload["platforms"]["telegram"][0]["id"], json!("42"));
    let filtered = hermes(&state, &["send", "--list", "telegram"]);
    assert!(filtered.status.success(), "{}", stderr(&filtered));
    assert!(stdout(&filtered).contains("telegram:home  [42]"));
    let missing = hermes(&state, &["send", "--list", "discord"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(stderr(&missing).contains("no targets found for platform 'discord'"));

    // Channel directory entries and aliases merge into --list and resolve friendly targets.
    let profile = state.join("profiles").join("coder");
    std::fs::write(
        profile.join("channel_directory.json"),
        json!({
            "updated_at": "2026-01-01T00:00:00",
            "platforms": {
                "telegram": [
                    {"id": "88:5", "name": "ops", "type": "group", "thread_id": "5"}
                ]
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        profile.join("channel_aliases.json"),
        json!({"telegram": {"88:5": "alerts"}}).to_string(),
    )
    .unwrap();
    let listed = hermes(&state, &["send", "--list", "--json"]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let payload: Value = serde_json::from_str(&stdout(&listed)).unwrap();
    let entries = payload["platforms"]["telegram"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["id"], json!("42"));
    assert_eq!(entries[1]["id"], json!("88:5"));
    assert_eq!(entries[1]["name"], json!("alerts"));
    let sent = hermes(
        &state,
        &[
            "send",
            "--to",
            "telegram:#alerts",
            "directory hello",
            "--json",
        ],
    );
    assert!(sent.status.success(), "{}", stderr(&sent));
    let payload: Value = serde_json::from_str(&stdout(&sent)).unwrap();
    assert_eq!(payload["chat_id"], json!("88"));
    assert_eq!(payload["mirrored"], Value::Null);
    let sent = telegram.sent.lock().unwrap();
    assert_eq!(sent.last().unwrap()["chat_id"], json!("88"));
    assert_eq!(sent.last().unwrap()["message_thread_id"], json!(5));
    assert_eq!(sent.last().unwrap()["text"], json!("directory hello"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mirrors_sent_text_into_target_session_and_reports_flag() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let (base_url, _) = serve().await;
    let profile = seed(&state, &base_url);
    let seed = hermes_sqlite::NewSession {
        id: Some("dm-42".into()),
        source: "telegram".into(),
        ..Default::default()
    };
    hermes_sqlite::create_session_api(&profile, seed).unwrap();
    hermes_sqlite::record_gateway_session_identity(
        &profile,
        "dm-42",
        &hermes_sqlite::GatewaySessionIdentity {
            session_key: "agent:main:telegram:dm:42".into(),
            platform: "telegram".into(),
            chat_id: "42".into(),
            chat_type: "dm".into(),
            thread_id: None,
            user_id: Some("42".into()),
            profile: None,
        },
    )
    .unwrap();
    let output = hermes(
        &state,
        &["send", "--to", "telegram:42", "mirror me", "--json"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let payload: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(payload["success"], json!(true));
    assert_eq!(payload["mirrored"], json!(true));
    let rows = hermes_sqlite::session_mirror_messages(&profile, "dm-42");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["role"], json!("assistant"));
    assert_eq!(rows[0]["content"], json!("mirror me"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_usage_unknown_unconfigured_and_mention_errors() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let (base_url, _) = serve().await;
    seed(&state, &base_url);

    let missing_target = hermes(&state, &["send", "hello"]);
    assert_eq!(missing_target.status.code(), Some(2));
    assert!(stderr(&missing_target).contains("--to PLATFORM"));

    let no_body = hermes(&state, &["send", "--to", "telegram:1"]);
    assert_eq!(no_body.status.code(), Some(2));
    assert!(stderr(&no_body).contains("no message provided"));

    let mention = hermes(
        &state,
        &[
            "send",
            "--to",
            "telegram:1",
            "--mention",
            "15550000001",
            "hi",
        ],
    );
    assert_eq!(mention.status.code(), Some(2));
    assert!(stderr(&mention).contains("only supported for WhatsApp"));

    let invalid_mention = hermes(
        &state,
        &[
            "send",
            "--to",
            "whatsapp:1",
            "--mention",
            "not-a-phone",
            "hi",
        ],
    );
    assert_eq!(invalid_mention.status.code(), Some(2));
    assert!(stderr(&invalid_mention).contains("invalid --mention"));

    let unknown = hermes(&state, &["send", "--to", "nope:1", "hi", "--json"]);
    assert_eq!(unknown.status.code(), Some(1));
    let payload: Value = serde_json::from_str(&stdout(&unknown)).unwrap();
    assert!(
        payload["error"]
            .as_str()
            .unwrap()
            .contains("Unknown platform")
    );

    let unconfigured = hermes(&state, &["send", "--to", "discord:1", "hi", "--json"]);
    assert_eq!(unconfigured.status.code(), Some(1));
    let payload: Value = serde_json::from_str(&stdout(&unconfigured)).unwrap();
    assert!(
        payload["error"]
            .as_str()
            .unwrap()
            .contains("not configured or enabled")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_home_channel_names_the_env_setting() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    let (base_url, _) = serve().await;
    std::fs::write(
        profile.join("config.yaml"),
        format!(
            "platforms:\n  telegram:\n    enabled: true\n    token: \"123:SECRET\"\n    \
             base_url: \"{base_url}\"\n"
        ),
    )
    .unwrap();
    let output = hermes(&state, &["send", "--to", "telegram", "hi", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let payload: Value = serde_json::from_str(&stdout(&output)).unwrap();
    let error = payload["error"].as_str().unwrap();
    assert!(
        error.contains("No home channel set for telegram"),
        "{error}"
    );
    assert!(error.contains("TELEGRAM_HOME_CHANNEL"), "{error}");
}
