//! Loopback HTTP + SSE tests for dashboard chat runtime depth: model lock/route/options,
//! idempotency, approval/clarify cards with answer endpoints, and durable run state.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::post;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::tests::{
    ScriptedRunner, TOKEN, dashboard, no_redirect_client, spawn_gateway, test_root, test_state,
};

fn client() -> reqwest::Client {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        axum::http::HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap(),
    );
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap()
}

async fn body(response: reqwest::Response) -> (StatusCode, Value) {
    let status = response.status();
    let value = response.json::<Value>().await.unwrap_or_else(|_| json!({}));
    (status, value)
}

#[derive(Clone)]
enum ScriptedReply {
    Text(String),
    Reasoning {
        reasoning: String,
        text: String,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
}

fn stream_chunks(reply: &ScriptedReply) -> String {
    let chunks = match reply {
        ScriptedReply::Text(text) => vec![
            json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                   "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}),
        ],
        ScriptedReply::Reasoning { reasoning, text } => vec![
            json!({"choices":[{"index":0,"delta":{"reasoning_content":reasoning},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                   "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}),
        ],
        ScriptedReply::ToolCall {
            id,
            name,
            arguments,
        } => vec![
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":id,
                "type":"function","function":{"name":name,
                "arguments":arguments.to_string()}}]},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ],
    };
    let mut body = String::new();
    for chunk in chunks {
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    body
}

fn json_reply(reply: &ScriptedReply) -> Value {
    match reply {
        ScriptedReply::Text(text) => json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion",
            "created": 1,
            "model": "mock",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5},
        }),
        ScriptedReply::Reasoning { reasoning, text } => json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion",
            "created": 1,
            "model": "mock",
            "choices": [{"index": 0, "message": {
                "role": "assistant", "content": text, "reasoning_content": reasoning
            }, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5},
        }),
        ScriptedReply::ToolCall {
            id,
            name,
            arguments,
        } => json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion",
            "created": 1,
            "model": "mock",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{"id": id, "type": "function", "function": {"name": name, "arguments": arguments.to_string()}}],
                },
                "finish_reason": "tool_calls",
            }],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5},
        }),
    }
}

async fn scripted_provider(replies: Vec<ScriptedReply>) -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let queue_for_handler = Arc::clone(&queue);
    let requests_for_handler = Arc::clone(&requests);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |body: Bytes| {
            let queue = Arc::clone(&queue_for_handler);
            let requests = Arc::clone(&requests_for_handler);
            async move {
                let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                requests.lock().unwrap().push(request.clone());
                let reply = queue
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| ScriptedReply::Text("fallback".to_owned()));
                let streaming = request
                    .get("stream")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if streaming {
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        stream_chunks(&reply),
                    )
                        .into_response()
                } else {
                    (StatusCode::OK, axum::Json(json_reply(&reply))).into_response()
                }
            }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{address}/v1"), requests)
}

fn parse_sse(seen: &str) -> Vec<(String, Value)> {
    let mut events = Vec::new();
    for block in seen.split("\n\n") {
        let mut name = "message".to_owned();
        let mut data = Vec::new();
        for line in block.lines() {
            if let Some(value) = line.strip_prefix("event:") {
                name = value.trim().to_owned();
            } else if let Some(value) = line.strip_prefix("data:") {
                data.push(value.trim().to_owned());
            }
        }
        if data.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(&data.join("\n")) {
            events.push((name, value));
        }
    }
    events
}

async fn read_until(
    response: &mut reqwest::Response,
    seen: &mut String,
    predicate: impl Fn(&str) -> bool,
) {
    while !predicate(seen) {
        let chunk = tokio::time::timeout(Duration::from_secs(10), response.chunk())
            .await
            .expect("timed out waiting for SSE frame")
            .unwrap();
        let Some(chunk) = chunk else { break };
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }
}

async fn read_to_end(response: &mut reqwest::Response, seen: &mut String) {
    loop {
        let chunk = tokio::time::timeout(Duration::from_secs(10), response.chunk())
            .await
            .expect("timed out reading SSE stream")
            .unwrap();
        let Some(chunk) = chunk else { break };
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }
}

struct RemoveFile(std::path::PathBuf);

impl Drop for RemoveFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_config(root: &std::path::Path, base_url: &str, tail: &str) {
    let toolsets = if tail.contains("platform_toolsets:") {
        ""
    } else {
        "platform_toolsets:\n  api_server: []\n"
    };
    std::fs::write(
        root.join("config.yaml"),
        format!(
            "model:\n  default: default-model\n  provider: fixture\n  base_url: {base_url}\nproviders:\n  fixture:\n    base_url: {base_url}\n    api_key: test-key\n    model: default-model\n{toolsets}{tail}"
        ),
    )
    .unwrap();
}

#[tokio::test]
async fn dashboard_chat_applies_route_model_options_lock_and_idempotency() {
    let (_dir, root) = test_root();
    let (base_url, requests) = scripted_provider(vec![
        ScriptedReply::Text("first".to_owned()),
        ScriptedReply::Text("second".to_owned()),
        ScriptedReply::Text("third".to_owned()),
        ScriptedReply::Text("fourth".to_owned()),
    ])
    .await;
    write_config(
        &root,
        &base_url,
        "platforms:\n  api_server:\n    model_routes:\n      alias-route:\n        model: routed-model\n        provider: fixture\n",
    );
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = client();
    let (status, created) = body(
        client
            .post(format!("{base}/api/sessions"))
            .json(&json!({"id": "chat-opt", "source": "dashboard"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");

    let locked_body = json!({
        "message": "hello",
        "provider": "fixture",
        "model": "override-model",
        "model_options": {"reasoning_effort": "high", "service_tier": "priority"},
        "require_model_lock": true
    });
    let (status, response) = body(
        client
            .post(format!("{base}/api/sessions/chat-opt/chat"))
            .header("Idempotency-Key", "dash-idem-1")
            .json(&locked_body)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["status"], "completed");
    assert_eq!(response["message"]["content"], "first");
    assert_eq!(response["runtime"]["provider"], "fixture");
    assert_eq!(response["runtime"]["model"], "override-model");
    assert_eq!(response["runtime"]["route_source"], "raw_request");
    assert_eq!(response["runtime"]["model_lock"], "confirmed");
    assert_eq!(
        response["runtime"]["reasoning"],
        json!({"enabled": true, "effort": "high"})
    );
    assert_eq!(response["runtime"]["service_tier"], "priority");
    {
        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0]["model"], "override-model");
        assert_eq!(recorded[0]["reasoning_effort"], "high");
        assert_eq!(recorded[0]["service_tier"], "priority");
    }

    // Exact replay uses the cache and never reaches the provider again.
    let (status, replayed) = body(
        client
            .post(format!("{base}/api/sessions/chat-opt/chat"))
            .header("Idempotency-Key", "dash-idem-1")
            .json(&locked_body)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{replayed}");
    assert_eq!(replayed["message"]["content"], "first");
    assert_eq!(requests.lock().unwrap().len(), 1);

    // A later chat with no route fields reuses the persisted model lock and options.
    let (status, body_value) = body(
        client
            .post(format!("{base}/api/sessions/chat-opt/chat"))
            .json(&json!({"message": "next"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body_value}");
    assert_eq!(body_value["message"]["content"], "second");
    assert_eq!(body_value["runtime"]["model"], "override-model");
    assert_eq!(body_value["runtime"]["route_source"], "session_model_lock");
    assert_eq!(body_value["runtime"]["model_lock"], "confirmed");
    assert_eq!(
        body_value["runtime"]["reasoning"],
        json!({"enabled": true, "effort": "high"})
    );
    assert_eq!(body_value["runtime"]["service_tier"], "priority");
    {
        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[1]["model"], "override-model");
        assert_eq!(recorded[1]["reasoning_effort"], "high");
        assert_eq!(recorded[1]["service_tier"], "priority");
    }

    // Explicit route alias overrides the stored lock for one turn.
    let (status, route_value) = body(
        client
            .post(format!("{base}/api/sessions/chat-opt/chat"))
            .json(&json!({"message": "routed", "route": "alias-route"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{route_value}");
    assert_eq!(route_value["runtime"]["model"], "routed-model");
    assert_eq!(route_value["runtime"]["provider"], "fixture");
    assert_eq!(route_value["runtime"]["route_source"], "model_routes");
    {
        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded[2]["model"], "routed-model");
    }

    // Session model lock endpoint persists reasoning/service-tier options and rejects missing model.
    let (status, lock) = body(
        client
            .post(format!("{base}/api/sessions/chat-opt/model"))
            .json(&json!({
                "provider": "fixture",
                "model": "locked-model",
                "model_options": {"reasoning": {"enabled": false}, "fast": true}
            }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{lock}");
    assert_eq!(lock["object"], "hermes.session.model_lock");
    assert_eq!(lock["runtime"]["model"], "locked-model");
    assert_eq!(lock["runtime"]["model_lock"], "accepted");
    assert_eq!(lock["runtime"]["reasoning"], json!({"enabled": false}));
    assert_eq!(lock["runtime"]["service_tier"], "priority");
    let (status, missing) = body(
        client
            .post(format!("{base}/api/sessions/chat-opt/model"))
            .json(&json!({"require_model_lock": true}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(missing["error"]["code"], "missing_model");

    let (status, final_body) = body(
        client
            .post(format!("{base}/api/sessions/chat-opt/chat"))
            .json(&json!({"message": "with lock"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{final_body}");
    assert_eq!(final_body["message"]["content"], "fourth");
    assert_eq!(final_body["runtime"]["model"], "locked-model");
    assert_eq!(
        final_body["runtime"]["reasoning"],
        json!({"enabled": false})
    );
    assert_eq!(final_body["runtime"]["service_tier"], "priority");
    {
        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 4);
        assert_eq!(recorded[3]["model"], "locked-model");
        assert_eq!(recorded[3]["reasoning_effort"], "none");
        assert_eq!(recorded[3]["service_tier"], "priority");
    }
}

#[tokio::test]
async fn dashboard_stream_approval_answer_cards_durable_run_and_restart() {
    let (_dir, root) = test_root();
    let filename = format!(
        "hermes-dashboard-approval-{}.txt",
        uuid::Uuid::new_v4().simple()
    );
    let workspace_file = std::env::current_dir().unwrap().join(&filename);
    let _cleanup = RemoveFile(workspace_file.clone());
    let (base_url, requests) = scripted_provider(vec![
        ScriptedReply::ToolCall {
            id: "call_1".to_owned(),
            name: "write_file".to_owned(),
            arguments: json!({"path": filename, "content": "approved"}),
        },
        ScriptedReply::Text("Done".to_owned()),
    ])
    .await;
    write_config(
        &root,
        &base_url,
        "platform_toolsets:\n  api_server: [file]\n",
    );
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, server) = spawn_gateway(state).await;
    let client = client();
    let (status, created) = body(
        client
            .post(format!("{base}/api/sessions"))
            .json(&json!({"id": "stream-approval", "source": "dashboard"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");

    let mut response = client
        .post(format!("{base}/api/sessions/stream-approval/chat/stream"))
        .header("Idempotency-Key", "dash-stream-approval")
        .json(&json!({"message": "write the file"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["x-hermes-session-id"].to_str().unwrap(),
        "stream-approval"
    );
    let mut seen = String::new();
    read_until(&mut response, &mut seen, |body| {
        parse_sse(body)
            .iter()
            .any(|(name, _)| name == "approval.request")
    })
    .await;
    let approval = parse_sse(&seen)
        .into_iter()
        .find(|(name, _)| name == "approval.request")
        .map(|(_, data)| data)
        .unwrap_or_else(|| panic!("approval.request frame missing: {seen}"));
    let run_id = approval["run_id"].as_str().unwrap().to_owned();
    assert!(run_id.starts_with("run_"));
    assert_eq!(approval["event"], "approval.request");
    assert_eq!(
        approval["choices"],
        json!(["once", "session", "always", "deny"])
    );
    assert!(
        approval["command"].as_str().unwrap().contains(&filename),
        "{approval}"
    );
    assert!(!workspace_file.exists());

    let (status, run) = body(
        client
            .get(format!("{base}/v1/runs/{run_id}"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(run["status"], "waiting_for_approval");
    assert_eq!(run["last_event"], "approval.request");
    assert_eq!(run["approval"]["request_id"], approval["request_id"]);

    // Unauthenticated and cross-origin cookie answers fail closed.
    let anonymous = no_redirect_client();
    let unauthorized = anonymous
        .post(format!("{base}/v1/runs/{run_id}/approval"))
        .json(&json!({"choice": "once", "request_id": approval["request_id"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    let login = anonymous
        .post(format!("{base}/auth/password-login"))
        .json(&json!({"provider": "session-token", "password": TOKEN}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = login
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with("hermes_session_at="))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let csrf = anonymous
        .post(format!("{base}/v1/runs/{run_id}/approval"))
        .header("Cookie", cookie)
        .header("Origin", "https://evil.example")
        .json(&json!({"choice": "once", "request_id": approval["request_id"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(csrf.status(), StatusCode::FORBIDDEN);

    // Dashboard token answers the same upstream-shaped run endpoint.
    let (status, answered) = body(
        client
            .post(format!("{base}/v1/runs/{run_id}/approval"))
            .json(&json!({"choice": "once", "request_id": approval["request_id"]}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answered}");
    assert_eq!(answered["object"], "hermes.run.approval_response");
    assert_eq!(answered["choice"], "once");
    assert_eq!(answered["resolved"], 1);

    read_to_end(&mut response, &mut seen).await;
    let stream_events = parse_sse(&seen);
    let names: Vec<&str> = stream_events
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    for expected in [
        "run.started",
        "message.started",
        "approval.request",
        "tool.started",
        "tool.completed",
        "assistant.completed",
        "run.completed",
        "done",
    ] {
        assert!(
            names.contains(&expected),
            "{expected} missing from {names:?}"
        );
    }
    let run_completed = stream_events
        .iter()
        .find(|(name, _)| name == "run.completed")
        .map(|(_, data)| data)
        .unwrap();
    let messages = run_completed["messages"].as_array().unwrap();
    assert!(!messages.is_empty(), "{run_completed}");
    assert!(
        messages
            .iter()
            .all(|message| { matches!(message["role"].as_str(), Some("assistant" | "tool")) })
    );
    assert!(
        messages.iter().any(|message| message["role"] == "tool"
            && message["content"].to_string().contains("bytes_written")),
        "{messages:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&workspace_file).unwrap(),
        "approved"
    );
    assert_eq!(requests.lock().unwrap().len(), 2);

    let (status, status_body) = body(
        client
            .get(format!("{base}/v1/runs/{run_id}"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{status_body}");
    assert_eq!(status_body["status"], "completed");
    assert_eq!(status_body["output"], "Done");
    assert_eq!(status_body["messages"], run_completed["messages"]);
    assert_eq!(status_body["runtime"]["model"], "default-model");

    let mut events_response = client
        .get(format!("{base}/v1/runs/{run_id}/events"))
        .send()
        .await
        .unwrap();
    assert_eq!(events_response.status(), StatusCode::OK);
    let mut events_seen = String::new();
    read_to_end(&mut events_response, &mut events_seen).await;
    let durable_events: Vec<Value> = events_seen
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect();
    let durable_names: Vec<&str> = durable_events
        .iter()
        .filter_map(|event| event["event"].as_str())
        .collect();
    assert!(
        durable_names.contains(&"approval.request"),
        "{durable_names:?}"
    );
    assert!(
        durable_names.contains(&"approval.responded"),
        "{durable_names:?}"
    );
    assert!(
        durable_names.contains(&"run.completed"),
        "{durable_names:?}"
    );
    let durable_completed = durable_events
        .iter()
        .find(|event| event["event"] == "run.completed")
        .unwrap();
    assert_eq!(durable_completed["messages"], run_completed["messages"]);

    // Replay of the same stream Idempotency-Key uses cached frames, not another turn.
    let mut replay = client
        .post(format!("{base}/api/sessions/stream-approval/chat/stream"))
        .header("Idempotency-Key", "dash-stream-approval")
        .json(&json!({"message": "write the file"}))
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(replay.headers()["idempotency-replayed"], "true");
    let mut replay_seen = String::new();
    read_to_end(&mut replay, &mut replay_seen).await;
    assert!(replay_seen.contains("event: run.completed"));
    assert_eq!(requests.lock().unwrap().len(), 2);

    // Persisted status/events hydrate through a fresh gateway process state.
    server.abort();
    let restarted = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base2, _server2) = spawn_gateway(restarted).await;
    let (status, hydrated) = body(
        client
            .get(format!("{base2}/v1/runs/{run_id}"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{hydrated}");
    assert_eq!(hydrated["status"], "completed");
    assert_eq!(hydrated["output"], "Done");
    assert_eq!(hydrated["messages"], run_completed["messages"]);
    let mut hydrated_events = client
        .get(format!("{base2}/v1/runs/{run_id}/events"))
        .send()
        .await
        .unwrap();
    let mut hydrated_seen = String::new();
    read_to_end(&mut hydrated_events, &mut hydrated_seen).await;
    assert!(
        hydrated_seen.contains("\"event\":\"run.completed\""),
        "{hydrated_seen}"
    );
    assert!(hydrated_seen.contains("\"messages\""), "{hydrated_seen}");
}

#[tokio::test]
async fn dashboard_stream_clarify_card_answer_and_asset_controls() {
    let (_dir, root) = test_root();
    let (base_url, requests) = scripted_provider(vec![
        ScriptedReply::ToolCall {
            id: "call_clarify".to_owned(),
            name: "clarify".to_owned(),
            arguments: json!({
                "questions": [{"question": "Pick one", "choices": ["alpha", "beta"]}]
            }),
        },
        ScriptedReply::Text("Answered".to_owned()),
    ])
    .await;
    write_config(
        &root,
        &base_url,
        "platform_toolsets:\n  api_server: [clarify]\n",
    );
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = client();
    let (status, created) = body(
        client
            .post(format!("{base}/api/sessions"))
            .json(&json!({"id": "stream-clarify", "source": "dashboard"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");

    let mut response = client
        .post(format!("{base}/api/sessions/stream-clarify/chat/stream"))
        .json(&json!({"message": "ask me"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut seen = String::new();
    read_until(&mut response, &mut seen, |body| {
        parse_sse(body)
            .iter()
            .any(|(name, _)| name == "clarify.request")
    })
    .await;
    let clarify = parse_sse(&seen)
        .into_iter()
        .find(|(name, _)| name == "clarify.request")
        .map(|(_, data)| data)
        .unwrap_or_else(|| panic!("clarify.request frame missing: {seen}"));
    let run_id = clarify["run_id"].as_str().unwrap().to_owned();
    let request_id = clarify["request_id"].as_str().unwrap().to_owned();
    assert_eq!(clarify["question"], "Pick one");
    assert_eq!(clarify["choices"], json!(["alpha (Recommended)", "beta"]));
    assert_eq!(clarify["multi_select"], false);

    let (status, answered) = body(
        client
            .post(format!("{base}/v1/runs/{run_id}/clarify"))
            .json(&json!({"request_id": request_id, "answer": "beta"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answered}");
    assert_eq!(answered["status"], "resolved");
    assert_eq!(answered["prompt_id"], request_id);

    read_to_end(&mut response, &mut seen).await;
    let events = parse_sse(&seen);
    assert!(
        events
            .iter()
            .any(|(name, data)| { name == "assistant.completed" && data["content"] == "Answered" })
    );
    assert!(events.iter().any(|(name, data)| {
        name == "run.completed"
            && data["messages"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty())
    }));
    {
        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert!(
            recorded[1].to_string().contains("beta"),
            "clarify answer must reach the tool result: {}",
            recorded[1]
        );
    }

    let mut events_response = client
        .get(format!("{base}/v1/runs/{run_id}/events"))
        .send()
        .await
        .unwrap();
    let mut events_seen = String::new();
    read_to_end(&mut events_response, &mut events_seen).await;
    assert!(
        events_seen.contains("\"event\":\"clarify.request\""),
        "{events_seen}"
    );
    assert!(
        events_seen.contains("\"event\":\"run.completed\""),
        "{events_seen}"
    );

    let js = client
        .get(format!("{base}/assets/dashboard.js"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    for needle in [
        "approval.request",
        "clarify.request",
        "/v1/runs/",
        "chat-reasoning",
        "chat-service-tier",
        "chat-lock",
        "reasoning.delta",
    ] {
        assert!(js.contains(needle), "dashboard.js missing {needle}");
    }
    let html = client
        .get(format!("{base}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    for id in [
        "chat-route",
        "chat-provider",
        "chat-model",
        "chat-reasoning",
        "chat-service-tier",
        "chat-lock",
        "chat-stop",
    ] {
        assert!(
            html.contains(&format!("id=\"{id}\"")),
            "index.html missing {id}"
        );
    }
}

#[tokio::test]
async fn dashboard_session_model_lock_persists_top_level_reasoning_and_service_tier() {
    let (_dir, root) = test_root();
    let (base_url, requests) = scripted_provider(vec![
        ScriptedReply::Text("first".to_owned()),
        ScriptedReply::Text("second".to_owned()),
    ])
    .await;
    write_config(&root, &base_url, "");
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = client();
    let (status, created) = body(
        client
            .post(format!("{base}/api/sessions"))
            .json(&json!({"id": "chat-top-opt", "source": "dashboard"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");

    // Top-level fallbacks on the model-lock route become part of the persisted lock options.
    let (status, lock) = body(
        client
            .post(format!("{base}/api/sessions/chat-top-opt/model"))
            .json(&json!({
                "provider": "fixture",
                "model": "locked-top",
                "reasoning_effort": "high",
                "service_tier": "priority"
            }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{lock}");
    assert_eq!(
        lock["runtime"]["reasoning"],
        json!({"enabled": true, "effort": "high"})
    );
    assert_eq!(lock["runtime"]["service_tier"], "priority");

    let (status, response) = body(
        client
            .post(format!("{base}/api/sessions/chat-top-opt/chat"))
            .json(&json!({"message": "uses lock"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["message"]["content"], "first");
    assert_eq!(response["runtime"]["model"], "locked-top");
    assert_eq!(
        response["runtime"]["reasoning"],
        json!({"enabled": true, "effort": "high"})
    );
    assert_eq!(response["runtime"]["service_tier"], "priority");
    {
        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0]["model"], "locked-top");
        assert_eq!(recorded[0]["reasoning_effort"], "high");
        assert_eq!(recorded[0]["service_tier"], "priority");
    }

    // `fast: true` and `reasoning_effort: none` normalize into the persisted lock too.
    let (status, lock) = body(
        client
            .post(format!("{base}/api/sessions/chat-top-opt/model"))
            .json(&json!({
                "provider": "fixture",
                "model": "locked-fast",
                "reasoning_effort": "none",
                "fast": true
            }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{lock}");
    assert_eq!(lock["runtime"]["reasoning"], json!({"enabled": false}));
    assert_eq!(lock["runtime"]["service_tier"], "priority");
    let (status, response) = body(
        client
            .post(format!("{base}/api/sessions/chat-top-opt/chat"))
            .json(&json!({"message": "uses updated lock"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["runtime"]["model"], "locked-fast");
    {
        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[1]["model"], "locked-fast");
        assert_eq!(recorded[1]["reasoning_effort"], "none");
        assert_eq!(recorded[1]["service_tier"], "priority");
    }
}

#[tokio::test]
async fn dashboard_chat_stream_and_runs_emit_reasoning_delta_events() {
    let (_dir, root) = test_root();
    let (base_url, _requests) = scripted_provider(vec![
        ScriptedReply::Reasoning {
            reasoning: "plan".to_owned(),
            text: "Answer.".to_owned(),
        },
        ScriptedReply::Reasoning {
            reasoning: "plan".to_owned(),
            text: "Answer.".to_owned(),
        },
        ScriptedReply::Reasoning {
            reasoning: "plan".to_owned(),
            text: "Answer.".to_owned(),
        },
        ScriptedReply::Reasoning {
            reasoning: "plan".to_owned(),
            text: "Answer.".to_owned(),
        },
    ])
    .await;
    write_config(&root, &base_url, "platform_toolsets:\n  api_server: []\n");
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = client();

    let (status, created) = body(
        client
            .post(format!("{base}/api/sessions"))
            .json(&json!({"id": "chat-reasoning-stream", "source": "dashboard"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let mut response = client
        .post(format!(
            "{base}/api/sessions/chat-reasoning-stream/chat/stream"
        ))
        .header("Idempotency-Key", "dash-reasoning-stream")
        .json(&json!({"message": "Hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut seen = String::new();
    read_to_end(&mut response, &mut seen).await;
    let events = parse_sse(&seen);
    let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
    assert!(names.contains(&"reasoning.delta"), "{names:?}\n{seen}");
    let reasoning = events
        .iter()
        .find(|(name, _)| name == "reasoning.delta")
        .map(|(_, data)| data.clone())
        .unwrap();
    assert_eq!(reasoning["text"], "plan", "{reasoning}");
    let assistant_delta = events
        .iter()
        .find(|(name, _)| name == "assistant.delta")
        .map(|(_, data)| data.clone())
        .unwrap();
    assert_eq!(assistant_delta["delta"], "Answer.");

    let response = client
        .post(format!("{base}/v1/runs"))
        .bearer_auth("synthetic-gateway-key-32-characters")
        .json(&json!({"input": "Hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let accepted: Value = response.json().await.unwrap();
    let run_id = accepted["run_id"].as_str().unwrap().to_owned();
    let mut events_response = client
        .get(format!("{base}/v1/runs/{run_id}/events"))
        .bearer_auth("synthetic-gateway-key-32-characters")
        .send()
        .await
        .unwrap();
    assert_eq!(events_response.status(), StatusCode::OK);
    let mut events_seen = String::new();
    read_to_end(&mut events_response, &mut events_seen).await;
    let run_events: Vec<Value> = events_seen
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect();
    let reasoning_event = run_events
        .iter()
        .find(|event| event["event"] == "reasoning.delta")
        .unwrap_or_else(|| panic!("reasoning.delta missing from {events_seen}"));
    assert_eq!(reasoning_event["event"], "reasoning.delta");
    assert_eq!(reasoning_event["text"], "plan");
    assert!(
        run_events
            .iter()
            .any(|event| event["event"] == "run.completed"),
        "{events_seen}"
    );

    // Display off hides the reasoning channel on both surfaces.
    write_config(
        &root,
        &base_url,
        "platform_toolsets:\n  api_server: []\ndisplay:\n  show_reasoning: false\n",
    );
    let (status, created) = body(
        client
            .post(format!("{base}/api/sessions"))
            .json(&json!({"id": "chat-reasoning-off", "source": "dashboard"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let mut response = client
        .post(format!(
            "{base}/api/sessions/chat-reasoning-off/chat/stream"
        ))
        .header("Idempotency-Key", "dash-reasoning-off")
        .json(&json!({"message": "Hi"}))
        .send()
        .await
        .unwrap();
    let mut seen = String::new();
    read_to_end(&mut response, &mut seen).await;
    assert!(
        parse_sse(&seen)
            .iter()
            .all(|(name, _)| name != "reasoning.delta"),
        "{seen}"
    );
    let response = client
        .post(format!("{base}/v1/runs"))
        .bearer_auth("synthetic-gateway-key-32-characters")
        .json(&json!({"input": "Hi"}))
        .send()
        .await
        .unwrap();
    let accepted: Value = response.json().await.unwrap();
    let run_id = accepted["run_id"].as_str().unwrap().to_owned();
    let mut events_response = client
        .get(format!("{base}/v1/runs/{run_id}/events"))
        .bearer_auth("synthetic-gateway-key-32-characters")
        .send()
        .await
        .unwrap();
    let mut events_seen = String::new();
    read_to_end(&mut events_response, &mut events_seen).await;
    assert!(
        !events_seen.contains("\"reasoning.delta\""),
        "{events_seen}"
    );
}
