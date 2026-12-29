use std::io::{BufRead, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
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

/// Answer `count` chat requests with "Answer" and return each request body.
async fn provider(count: usize) -> (std::net::SocketAddr, tokio::task::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let mut requests = Vec::new();
        for _ in 0..count {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 4096];
            let header_end = loop {
                let read = stream.read(&mut chunk).await.unwrap();
                assert!(read > 0);
                bytes.extend_from_slice(&chunk[..read]);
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
                let read = stream.read(&mut chunk).await.unwrap();
                assert!(read > 0);
                bytes.extend_from_slice(&chunk[..read]);
            }
            requests.push(serde_json::from_slice(&bytes[header_end..]).unwrap());
            let body = json!({"choices":[{"message":{"role":"assistant","content":"Answer"},"finish_reason":"stop"}]})
                .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
        requests
    });
    (address, task)
}

fn start_gateway(state: &Path, provider: std::net::SocketAddr) -> (ChildGuard, String) {
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        format!("model:\n  default: profile-model\n  base_url: http://{provider}/v1/\nmemory:\n  memory_enabled: false\n  user_profile_enabled: false\n"),
    )
    .unwrap();
    std::fs::write(profile.join("SOUL.md"), "Persona").unwrap();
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
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "provider-secret")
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

fn stored(state: &Path) -> Vec<(String, String)> {
    let database =
        rusqlite::Connection::open(state.join("profiles/coder/sessions.sqlite3")).unwrap();
    let mut statement = database
        .prepare("SELECT payload FROM messages ORDER BY sequence")
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|payload| {
            let payload: Value = serde_json::from_str(&payload.unwrap()).unwrap();
            (
                payload["role"].as_str().unwrap().to_owned(),
                payload["content"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn pair(role: &str, content: &str) -> (String, String) {
    (role.to_owned(), content.to_owned())
}

#[tokio::test]
async fn multi_message_request_layers_system_and_stores_only_the_current_turn() {
    let (address, task) = provider(3).await;
    let state = tempdir().unwrap();
    let (_child, base) = start_gateway(state.path(), address);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let url = format!("{base}/v1/chat/completions");

    let fresh = client
        .post(&url)
        .bearer_auth(KEY)
        .json(&json!({"messages":[
            {"role":"system","content":"Rule A"},
            {"role":"developer","content":"ignored"},
            {"role":"user","content":[{"type":"text","text":"first"},"more"]},
            {"role":"assistant","content":"earlier"},
            {"role":"system","content":"Rule B"},
            {"role":"user","content":"second"},
        ]}))
        .send()
        .await
        .unwrap();
    assert_eq!(fresh.status(), reqwest::StatusCode::OK);
    let session = fresh.headers()["X-Hermes-Session-Id"]
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        stored(state.path()),
        vec![pair("user", "second"), pair("assistant", "Answer")]
    );

    let continued = client
        .post(&url)
        .bearer_auth(KEY)
        .header("X-Hermes-Session-Id", &session)
        .json(&json!({"messages":[
            {"role":"system","content":"Rule C"},
            {"role":"user","content":"client copy"},
            {"role":"assistant","content":"client reply"},
            {"role":"user","content":"third"},
        ]}))
        .send()
        .await
        .unwrap();
    assert_eq!(continued.status(), reqwest::StatusCode::OK);
    assert_eq!(
        stored(state.path()),
        vec![
            pair("user", "second"),
            pair("assistant", "Answer"),
            pair("user", "third"),
            pair("assistant", "Answer"),
        ]
    );

    let last_assistant = client
        .post(&url)
        .bearer_auth(KEY)
        .json(&json!({"messages":[
            {"role":"user","content":"q"},{"role":"assistant","content":"tail"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(last_assistant.status(), reqwest::StatusCode::OK);

    let requests = task.await.unwrap();
    assert_eq!(
        requests[0]["messages"],
        json!([
            {"role":"system","content": format!("Persona\n\n{}\n\nWhen you work out a non-trivial workflow, record it with skill_manage for future reuse.\n\nModel: profile-model\nPlatform: api_server\n\nRule A\nRule B", hermes_tools::HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS)},
            {"role":"user","content":"first\nmore"},
            {"role":"assistant","content":"earlier"},
            {"role":"user","content":"second"},
        ])
    );
    assert_eq!(
        requests[1]["messages"],
        json!([
            {"role":"system","content": format!("Persona\n\n{}\n\nWhen you work out a non-trivial workflow, record it with skill_manage for future reuse.\n\nModel: profile-model\nPlatform: api_server\n\nRule C", hermes_tools::HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS)},
            {"role":"user","content":"second"},
            {"role":"assistant","content":"Answer"},
            {"role":"user","content":"third"},
        ])
    );
    assert_eq!(
        requests[2]["messages"],
        json!([
            {"role":"system","content": format!("Persona\n\n{}\n\nWhen you work out a non-trivial workflow, record it with skill_manage for future reuse.\n\nModel: profile-model\nPlatform: api_server", hermes_tools::HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS)},
            {"role":"user","content":"q"},
            {"role":"user","content":"tail"},
        ])
    );
    assert_eq!(
        stored(state.path())[4..],
        [pair("user", "tail"), pair("assistant", "Answer")]
    );
}

#[tokio::test]
async fn malformed_message_arrays_get_upstream_validation_errors() {
    let (address, task) = provider(0).await;
    let state = tempdir().unwrap();
    let (_child, base) = start_gateway(state.path(), address);
    let client = reqwest::Client::new();
    let url = format!("{base}/v1/chat/completions");
    let bare = |message: &str| json!({"error":{"message":message,"type":"invalid_request_error"}});
    let part_error = |message: &str, param: &str, code: &str| json!({"error":{"message":message,"type":"invalid_request_error","param":param,"code":code}});
    let cases = [
        (json!({}), bare("Missing or invalid 'messages' field")),
        (
            json!({"messages":[]}),
            bare("Missing or invalid 'messages' field"),
        ),
        (
            json!({"messages":"hi"}),
            bare("Missing or invalid 'messages' field"),
        ),
        (
            json!({"messages":[{"role":"system","content":"only"}]}),
            bare("No user message found in messages"),
        ),
        (
            json!({"messages":[{"role":"user","content":"  "}]}),
            bare("No user message found in messages"),
        ),
        (
            json!({"messages":[{"role":"user"}]}),
            bare("No user message found in messages"),
        ),
        (
            json!({"messages":[{"role":"user","content":"q"},{"role":"tool","content":"x"},
                {"role":"assistant","content":[{"type":"file"}]},{"role":"user","content":"u"}]}),
            part_error(
                "Inline image inputs are supported, but uploaded files and document inputs are not supported on this endpoint.",
                "messages[2].content",
                "unsupported_content_type",
            ),
        ),
        (
            json!({"messages":[{"role":"user","content":[{"type":"audio"}]}]}),
            part_error(
                "Unsupported content part type 'audio'. Only text and image_url/input_image parts are supported.",
                "messages[0].content",
                "unsupported_content_type",
            ),
        ),
        (
            json!({"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"ftp://x"}}]}]}),
            part_error(
                "Image inputs must use http(s) URLs or data:image/... URLs.",
                "messages[0].content",
                "invalid_image_url",
            ),
        ),
    ];
    for (body, expected) in cases {
        let response = client
            .post(&url)
            .bearer_auth(KEY)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "{body}"
        );
        assert_eq!(response.json::<Value>().await.unwrap(), expected, "{body}");
    }
    let invalid_json = client
        .post(&url)
        .bearer_auth(KEY)
        .body("{")
        .send()
        .await
        .unwrap();
    assert_eq!(invalid_json.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        invalid_json.json::<Value>().await.unwrap(),
        json!({"error":{"message":"Invalid JSON in request body","type":"invalid_request_error","param":null,"code":null}})
    );
    assert!(stored_is_empty(state.path()));
    task.await.unwrap();
}

fn stored_is_empty(state: &Path) -> bool {
    !state.join("profiles/coder/sessions.sqlite3").exists() || stored(state).is_empty()
}
