use std::io::{BufRead, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::json;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const KEY: &str = "synthetic-gateway-key-32-characters";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Reply {
    status: u16,
    content_type: &'static str,
    body: String,
}

/// Serve one scripted reply per connection, discarding each request body.
async fn provider(replies: Vec<Reply>) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        for reply in replies {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 4096];
            let header_end = loop {
                let count = stream.read(&mut chunk).await.unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
                if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8_lossy(&bytes[..header_end]).to_ascii_lowercase();
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap()
                .trim()
                .parse::<usize>()
                .unwrap();
            while bytes.len() < header_end + length {
                let count = stream.read(&mut chunk).await.unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
            }
            let response = format!(
                "HTTP/1.1 {} X\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                reply.status,
                reply.content_type,
                reply.body.len(),
                reply.body
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    (address, task)
}

fn start_gateway(
    state: &Path,
    mode: &str,
    provider: std::net::SocketAddr,
    credential: (&str, &str),
) -> (ChildGuard, String) {
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        format!(
            "model:\n  default: profile-model\n  api_mode: {mode}\n  base_url: http://{provider}/v1/\n"
        ),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command.env_clear();
    #[cfg(windows)]
    for name in ["SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .env("API_SERVER_HOST", "127.0.0.1")
        .env("API_SERVER_PORT", "0")
        .env("API_SERVER_KEY", KEY)
        .env(credential.0, credential.1)
        .arg("--state-dir")
        .arg(state)
        .args(["--profile", "coder", "gateway"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = ChildGuard(command.spawn().unwrap());
    let stdout = child.0.stdout.take().unwrap();
    let mut line = String::new();
    std::io::BufReader::new(stdout.take(512))
        .read_line(&mut line)
        .unwrap();
    let base = line
        .trim()
        .strip_prefix("Gateway API listening at ")
        .unwrap_or_else(|| panic!("unexpected gateway output {line:?}"))
        .to_owned();
    (child, base)
}

#[tokio::test]
async fn buffered_gateway_turn_persists_durable_usage_and_model_breakdown() {
    let body = json!({
        "choices": [{"message": {"role": "assistant", "content": "Answer"}, "finish_reason": "stop"}],
        "service_tier": "ultrafast",
        "usage": {"prompt_tokens": 100, "completion_tokens": 9,
                  "prompt_tokens_details": {"cached_tokens": 20},
                  "completion_tokens_details": {"reasoning_tokens": 4},
                  "cost": 0.0123}
    })
    .to_string();
    let (address, task) = provider(vec![
        Reply {
            status: 200,
            content_type: "application/json",
            body: body.clone(),
        },
        Reply {
            status: 200,
            content_type: "application/json",
            body,
        },
    ])
    .await;
    let state = tempdir().unwrap();
    let (_child, base) = start_gateway(
        state.path(),
        "chat_completions",
        address,
        ("HERMES_CHAT_COMPLETIONS_API_KEY", "provider-secret"),
    );
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let url = format!("{base}/v1/chat/completions");
    let first = client
        .post(&url)
        .bearer_auth(KEY)
        .json(&json!({"messages": [{"role": "user", "content": "Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), reqwest::StatusCode::OK);
    let session = first
        .headers()
        .get("x-hermes-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    first.bytes().await.unwrap();
    let second = client
        .post(&url)
        .bearer_auth(KEY)
        .header("x-hermes-session-id", &session)
        .json(&json!({"messages": [{"role": "user", "content": "Again"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), reqwest::StatusCode::OK);
    second.bytes().await.unwrap();
    task.await.unwrap();

    let database =
        rusqlite::Connection::open(state.path().join("profiles/coder/sessions.sqlite3")).unwrap();
    let totals: (i64, i64, i64, i64, i64, i64, String, String, f64, String) = database
        .query_row(
            "SELECT input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, \
             reasoning_tokens, api_call_count, cost_status, model, actual_cost_usd, \
             cost_source FROM session_metadata WHERE session_id = ?1",
            [&session],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        totals,
        (
            160,
            18,
            40,
            0,
            8,
            2,
            "actual".into(),
            "profile-model".into(),
            0.0246,
            "provider_generation_api".into()
        )
    );
    let breakdown: (String, String, i64, i64, i64, i64, f64, String) = database
        .query_row(
            "SELECT model, task, api_call_count, input_tokens, output_tokens, cache_read_tokens, \
             actual_cost_usd, cost_source FROM session_model_usage WHERE session_id = ?1",
            [&session],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        breakdown,
        (
            "profile-model".into(),
            String::new(),
            2,
            160,
            18,
            40,
            0.0246,
            "provider_generation_api".into()
        )
    );
}
