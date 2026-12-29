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

fn session_of(response: &reqwest::Response) -> String {
    response.headers()["X-Hermes-Session-Id"]
        .to_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn header_less_requests_derive_the_pinned_session_id_and_resume_it() {
    let (address, task) = provider(5).await;
    let state = tempdir().unwrap();
    let (_child, base) = start_gateway(state.path(), address);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let url = format!("{base}/v1/chat/completions");
    let post = |body: Value| client.post(&url).bearer_auth(KEY).json(&body).send();

    let first = post(json!({"messages":[{"role":"user","content":"Hello"}]}))
        .await
        .unwrap();
    assert_eq!(session_of(&first), "api-7c129c8425088ece");

    // The client resends its history: the same opening resumes the stored session, and
    // the model sees the client history only, not the stored rows.
    let again = post(json!({"messages":[
        {"role":"user","content":"Hello"},
        {"role":"assistant","content":"client reply"},
        {"role":"user","content":"Again"},
    ]}))
    .await
    .unwrap();
    assert_eq!(session_of(&again), "api-7c129c8425088ece");
    assert_eq!(
        stored(state.path()),
        vec![
            pair("user", "Hello"),
            pair("assistant", "Answer"),
            pair("user", "Again"),
            pair("assistant", "Answer"),
        ]
    );

    // The system prompt joins the seed; the profile persona does not.
    let system = post(json!({"messages":[
        {"role":"system","content":"Rule A"},{"role":"user","content":"Hello"}]}))
    .await
    .unwrap();
    assert_eq!(session_of(&system), "api-c1e45868761d500e");

    // A different first user message is another conversation.
    let other = post(json!({"messages":[{"role":"user","content":"Other"}]}))
        .await
        .unwrap();
    assert_eq!(session_of(&other), "api-368d79c4a7f13af1");

    // X-Hermes-Session-Id wins over the fingerprint and still needs a stored session.
    let explicit = client
        .post(&url)
        .bearer_auth(KEY)
        .header("X-Hermes-Session-Id", "api-7c129c8425088ece")
        .json(&json!({"messages":[{"role":"user","content":"Third"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(session_of(&explicit), "api-7c129c8425088ece");
    let missing = client
        .post(&url)
        .bearer_auth(KEY)
        .header("X-Hermes-Session-Id", "api-0000000000000000")
        .json(&json!({"messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);

    let requests = task.await.unwrap();
    assert_eq!(
        requests[1]["messages"],
        json!([
            {"role":"system","content": format!("Persona\n\n{}\n\nWhen you work out a non-trivial workflow, record it with skill_manage for future reuse.\n\nModel: profile-model\nPlatform: api_server", hermes_tools::HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS)},
            {"role":"user","content":"Hello"},
            {"role":"assistant","content":"client reply"},
            {"role":"user","content":"Again"},
        ])
    );
    assert_eq!(
        requests[4]["messages"],
        json!([
            {"role":"system","content": format!("Persona\n\n{}\n\nWhen you work out a non-trivial workflow, record it with skill_manage for future reuse.\n\nModel: profile-model\nPlatform: api_server", hermes_tools::HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS)},
            {"role":"user","content":"Hello"},
            {"role":"assistant","content":"Answer"},
            {"role":"user","content":"Again"},
            {"role":"assistant","content":"Answer"},
            {"role":"user","content":"Third"},
        ])
    );
}
