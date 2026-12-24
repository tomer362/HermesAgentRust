use std::process::Command;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tempfile::TempDir;

#[derive(Default)]
struct PeerState {
    chats: Mutex<Vec<Value>>,
}

async fn list_sessions() -> impl IntoResponse {
    Json(json!({
        "object": "list",
        "data": [{"id": "bot-chat-1", "title": "Bot Chat", "source": "cli"}],
    }))
}

async fn chat(State(state): State<Arc<PeerState>>, Json(body): Json<Value>) -> impl IntoResponse {
    state.chats.lock().unwrap().push(body);
    Json(json!({
        "object": "hermes.session.chat.completion",
        "status": "completed",
        "session_id": "bot-chat-1",
        "message": {"role": "assistant", "content": "pong from peer"}
    }))
}

#[test]
fn peer_dm_uses_stock_api_server_and_forwards_author() {
    let state = Arc::new(PeerState::default());
    let app = Router::new()
        .route("/api/sessions", get(list_sessions))
        .route("/api/sessions/{id}/chat", post(chat))
        .with_state(state.clone());
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let addr = std_listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
            let _ = axum::serve(listener, app).await;
        });
    });

    let temporary = TempDir::new().unwrap();
    let home = temporary.path().join("home");
    let profile = home.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();

    let binary = env!("CARGO_BIN_EXE_hermes");
    let add = Command::new(binary)
        .arg("--state-dir")
        .arg(&home)
        .arg("--profile")
        .arg("coder")
        .args([
            "peer",
            "add",
            "spark",
            "--url",
            &format!("http://{addr}"),
            "--key",
            "peer-secret",
        ])
        .output()
        .unwrap();
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );

    let dm = Command::new(binary)
        .env(
            "HERMES_TURN_AUTHOR",
            r#"{"id":"bot:coder","name":"coder","is_bot":true}"#,
        )
        .arg("--state-dir")
        .arg(&home)
        .arg("--profile")
        .arg("coder")
        .args(["peer", "dm", "spark", "hello there"])
        .output()
        .unwrap();
    assert!(
        dm.status.success(),
        "{}",
        String::from_utf8_lossy(&dm.stderr)
    );
    let stdout = String::from_utf8_lossy(&dm.stdout);
    assert!(stdout.contains("pong from peer"), "{stdout}");
    let chats = state.chats.lock().unwrap().clone();
    assert_eq!(chats.len(), 1);
    assert_eq!(chats[0]["message"], "hello there");
    assert_eq!(chats[0]["author"]["id"], "bot:coder");
    assert_eq!(chats[0]["author"]["is_bot"], true);

    let json_dm = Command::new(binary)
        .arg("--state-dir")
        .arg(&home)
        .arg("--profile")
        .arg("coder")
        .args(["peer", "dm", "spark", "again", "--json"])
        .output()
        .unwrap();
    assert!(
        json_dm.status.success(),
        "{}",
        String::from_utf8_lossy(&json_dm.stderr)
    );
    let payload: Value = serde_json::from_slice(&json_dm.stdout).unwrap();
    assert_eq!(payload["peer"], "spark");
    assert_eq!(payload["session_id"], "bot-chat-1");
    assert_eq!(payload["reply"], "pong from peer");

    let unknown = Command::new(binary)
        .arg("--state-dir")
        .arg(&home)
        .arg("--profile")
        .arg("coder")
        .args(["peer", "dm", "ghost", "hello"])
        .output()
        .unwrap();
    assert!(!unknown.status.success());
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("No peer named 'ghost'"));

    // Best-effort stop: the test process exits and the thread is daemon-like.
    drop(server);
}
