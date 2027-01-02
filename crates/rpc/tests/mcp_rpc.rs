use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use hermes_rpc::RpcServer;
use serde_json::{Value, json};

#[derive(Default)]
struct FakeAuth {
    token_calls: AtomicUsize,
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Option<(String, String)> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let count = stream.read(&mut chunk).ok()?;
        if count == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..count]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        if buffer.len() > 1024 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0usize);
    while buffer.len() < header_end + content_length {
        let count = stream.read(&mut chunk).ok()?;
        if count == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..count]);
    }
    let body =
        String::from_utf8_lossy(&buffer[header_end..buffer.len().min(header_end + content_length)])
            .into_owned();
    let path = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("")
        .to_owned();
    Some((path, body))
}

fn write_http_json(stream: &mut std::net::TcpStream, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn spawn_auth() -> String {
    let state = Arc::new(FakeAuth::default());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let Some((path, body)) = read_http_request(&mut stream) else {
                continue;
            };
            let body_json: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let response = if path == "/register" {
                json!({
                    "client_id": "rpc-client",
                    "redirect_uris": body_json["redirect_uris"],
                    "grant_types": body_json["grant_types"],
                    "response_types": body_json["response_types"],
                    "token_endpoint_auth_method": "none"
                })
            } else if path == "/token" {
                let form: HashMap<&str, &str> = body
                    .split('&')
                    .filter_map(|pair| pair.split_once('='))
                    .collect();
                if form.get("grant_type").copied() != Some("authorization_code") {
                    json!({"error": "unsupported_grant_type"})
                } else if let Some(code) = form.get("code").copied().filter(|code| !code.is_empty())
                {
                    state.token_calls.fetch_add(1, Ordering::SeqCst);
                    json!({
                        "access_token": format!("access-{code}"),
                        "token_type": "Bearer",
                        "refresh_token": format!("refresh-{code}"),
                        "expires_in": 3600
                    })
                } else {
                    json!({"error": "invalid_grant"})
                }
            } else {
                json!({"error": "not_found"})
            };
            write_http_json(&mut stream, &response.to_string());
        }
    });
    base
}

async fn request(server: &RpcServer, id: u64, method: &str, params: Value) -> Value {
    server
        .dispatch(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await
        .expect("rpc response")
}

async fn result(server: &RpcServer, id: u64, method: &str, params: Value) -> Value {
    let response = request(server, id, method, params).await;
    assert!(
        response.get("error").is_none(),
        "{method} failed: {response}"
    );
    response["result"].clone()
}

async fn error(server: &RpcServer, id: u64, method: &str, params: Value) -> Value {
    let response = request(server, id, method, params).await;
    response
        .get("error")
        .cloned()
        .unwrap_or_else(|| panic!("{method} unexpectedly succeeded: {response}"))
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte);
                    index += 3;
                    continue;
                }
                out.push(bytes[index]);
                index += 1;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_value(url: &str, key: &str) -> String {
    let query = url.split_once('?').map(|(_, query)| query).unwrap_or("");
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find_map(|(name, value)| (name == key).then(|| percent_decode(value)))
        .unwrap_or_else(|| panic!("missing {key} in {url}"))
}

#[tokio::test]
async fn mcp_rpc_catalog_list_and_session_oauth_flow() {
    let base = spawn_auth();
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    let config = format!(
        "model:\n  default: safe-model\nmcp_servers:\n  remote:\n    url: https://user:pass@mcp.example.test/mcp?token=SECRET\n    auth: oauth\n    connect_timeout: 1\n    oauth:\n      authorization_endpoint: {base}/authorize\n      token_endpoint: {base}/token\n      registration_endpoint: {base}/register\n      timeout: 5\n  header:\n    url: https://mcp.example.test/header\n    headers:\n      Authorization: Bearer ${{MCP_HEADER_API_KEY}}\n  disabled:\n    command: npx\n    enabled: false\n"
    );
    std::fs::write(root.join("config.yaml"), config).unwrap();
    let server = RpcServer::with_profile_backend(root.clone());

    let catalog = result(&server, 1, "mcp.catalog", json!({})).await;
    assert!(catalog["servers"].is_array());
    assert!(catalog["diagnostics"].is_array());

    let listed = result(&server, 2, "mcp.servers.list", json!({})).await;
    let rows = listed["servers"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    let names: Vec<&str> = rows
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["disabled", "header", "remote"]);
    let remote = &rows[2];
    assert_eq!(remote["transport"], "http");
    assert_eq!(remote["auth"], "oauth");
    assert_eq!(remote["oauth_tokens_present"], false);
    assert_eq!(remote["quarantined"], false);
    let remote_text = remote.to_string();
    assert!(!remote_text.contains("SECRET"), "{remote_text}");
    assert!(!remote_text.contains("pass"), "{remote_text}");
    let remote_url = remote["url"].as_str().unwrap();
    assert!(
        remote_url.contains("***") || remote_url.contains("mcp.example.test"),
        "{remote_url}"
    );
    let disabled = &rows[0];
    assert_eq!(disabled["transport"], "stdio");
    assert_eq!(disabled["command"], "npx");
    assert_eq!(disabled["enabled"], false);
    assert_eq!(rows[1]["auth"], "none");

    let extra = error(&server, 3, "mcp.servers.list", json!({"bogus": true})).await;
    assert_eq!(extra["code"], 4000);

    // Validation errors before a flow is registered.
    let missing = error(
        &server,
        4,
        "mcp.servers.oauth.start",
        json!({"name": "ghost"}),
    )
    .await;
    assert_eq!(missing["code"], 4064);
    let stdio = error(
        &server,
        5,
        "mcp.servers.oauth.start",
        json!({"name": "disabled"}),
    )
    .await;
    assert_eq!(stdio["code"], 4001);
    assert!(
        stdio["message"].as_str().unwrap().contains("stdio"),
        "{stdio}"
    );
    let header = error(
        &server,
        6,
        "mcp.servers.oauth.start",
        json!({"name": "header"}),
    )
    .await;
    assert_eq!(header["code"], 4001);
    assert!(
        header["message"]
            .as_str()
            .unwrap()
            .contains("header/API-key"),
        "{header}"
    );
    let bad_redirect = error(
        &server,
        7,
        "mcp.servers.oauth.start",
        json!({"name": "remote", "client_redirect_uri": "http://evil.example.com:4000/callback"}),
    )
    .await;
    assert_eq!(bad_redirect["code"], 4001);
    let missing_param = error(
        &server,
        8,
        "mcp.servers.oauth.poll",
        json!({"name": "remote"}),
    )
    .await;
    assert_eq!(missing_param["code"], 4001);

    // Start → pending → relay callback → approved tokens persisted.
    let started = result(
        &server,
        9,
        "mcp.servers.oauth.start",
        json!({"name": "remote", "client_redirect_uri": "http://127.0.0.1:45123/callback"}),
    )
    .await;
    assert_eq!(started["ok"], true);
    assert_eq!(started["flow"], "pkce");
    let session_id = started["session_id"].as_str().unwrap().to_owned();
    let auth_url = started["auth_url"].as_str().unwrap().to_owned();
    let state = query_value(&auth_url, "state");
    assert_eq!(
        query_value(&auth_url, "redirect_uri"),
        "http://127.0.0.1:45123/callback"
    );

    let pending = result(
        &server,
        10,
        "mcp.servers.oauth.poll",
        json!({"name": "remote", "session_id": session_id}),
    )
    .await;
    assert_eq!(pending["ok"], true);
    assert_eq!(pending["status"], "pending");

    let wrong_server = result(
        &server,
        11,
        "mcp.servers.oauth.callback",
        json!({"name": "header", "session_id": session_id, "code": "c", "state": state}),
    )
    .await;
    assert_eq!(wrong_server["ok"], false);
    let empty_callback = result(
        &server,
        12,
        "mcp.servers.oauth.callback",
        json!({"name": "remote", "session_id": session_id}),
    )
    .await;
    assert_eq!(empty_callback["ok"], false);

    let delivered = result(
        &server,
        13,
        "mcp.servers.oauth.callback",
        json!({"name": "remote", "session_id": session_id, "code": "rpc-code", "state": state}),
    )
    .await;
    assert_eq!(delivered["ok"], true);
    assert_eq!(delivered["session_id"], session_id);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let approved = loop {
        let poll = result(
            &server,
            14,
            "mcp.servers.oauth.poll",
            json!({"name": "remote", "session_id": session_id}),
        )
        .await;
        match poll["status"].as_str() {
            Some("approved") => break poll,
            Some("error") => panic!("flow failed: {poll}"),
            _ => {}
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for approval: {poll}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert_eq!(approved["tokens_present"], true);
    assert_eq!(approved["tools"], json!([]));
    let tokens_path: PathBuf = root.join("mcp-tokens").join("remote.json");
    let tokens: Value =
        serde_json::from_str(&std::fs::read_to_string(&tokens_path).unwrap()).unwrap();
    assert_eq!(tokens["access_token"], json!("access-rpc-code"));

    let listed = result(&server, 15, "mcp.servers.list", json!({})).await;
    let remote_row = listed["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "remote")
        .unwrap();
    assert_eq!(remote_row["oauth_tokens_present"], true);

    let replay = result(
        &server,
        16,
        "mcp.servers.oauth.callback",
        json!({"name": "remote", "session_id": session_id, "code": "rpc-code", "state": state}),
    )
    .await;
    assert_eq!(replay["ok"], false);
    let cancelled_approved = result(
        &server,
        17,
        "mcp.servers.oauth.cancel",
        json!({"name": "remote", "session_id": session_id}),
    )
    .await;
    assert_eq!(cancelled_approved["ok"], true);
    assert_eq!(cancelled_approved["status"], "approved");

    // A fresh flow can be cancelled and reports error status.
    let second = result(
        &server,
        18,
        "mcp.servers.oauth.start",
        json!({"name": "remote", "client_redirect_uri": "http://127.0.0.1:45124/callback"}),
    )
    .await;
    let second_id = second["session_id"].as_str().unwrap().to_owned();
    let cancelled = result(
        &server,
        19,
        "mcp.servers.oauth.cancel",
        json!({"name": "remote", "session_id": second_id}),
    )
    .await;
    assert_eq!(cancelled["ok"], true);
    assert_eq!(cancelled["status"], "error");
    let after_cancel = result(
        &server,
        20,
        "mcp.servers.oauth.poll",
        json!({"name": "remote", "session_id": second_id}),
    )
    .await;
    assert_eq!(after_cancel["status"], "error");
    assert!(
        after_cancel["error_message"]
            .as_str()
            .unwrap()
            .contains("cancelled"),
        "{after_cancel}"
    );
}
