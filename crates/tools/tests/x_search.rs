#![forbid(unsafe_code)]
//! Loopback request/response tests for `x_search` and its registry/credential gates.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use hermes_contracts::ToolCall;
use hermes_runtime::{ToolDispatcher, ToolEffect, ToolPreparation};
use hermes_tools::Tools;
use hermes_tools::registry::{self, EffectClass, Toolset};
use hermes_tools::x_search::XSearch;
use serde_json::{Value, json};
use tempfile::TempDir;

struct Fixture {
    _temp: TempDir,
    profile: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        Self {
            _temp: temp,
            profile,
        }
    }

    fn env(&self, name: &str, value: &str) {
        let path = self.profile.join(".env");
        let mut existing = std::fs::read_to_string(&path).unwrap_or_default();
        existing.push_str(&format!("{name}={value}\n"));
        std::fs::write(path, existing).unwrap();
    }

    fn config(&self, text: &str) {
        std::fs::write(self.profile.join("config.yaml"), text).unwrap();
    }
}

#[derive(Clone, Debug)]
struct Call {
    method: String,
    path: String,
    headers: HeaderMap,
    body: Value,
}

type Calls = Arc<Mutex<Vec<Call>>>;
type Responses = Arc<Mutex<VecDeque<(u16, String)>>>;

async fn serve() -> (String, Calls, Responses) {
    #[derive(Clone)]
    struct Shared {
        calls: Calls,
        responses: Responses,
    }
    async fn handle(
        State(shared): State<Shared>,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        bytes: Bytes,
    ) -> (StatusCode, [(&'static str, &'static str); 1], String) {
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        shared.calls.lock().unwrap().push(Call {
            method: method.to_string(),
            path: uri.path().to_owned(),
            headers,
            body,
        });
        let (status, body) = shared
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| (200, json!({"output_text": "default answer"}).to_string()));
        (
            StatusCode::from_u16(status).unwrap(),
            [("content-type", "application/json")],
            body,
        )
    }
    let calls: Calls = Arc::default();
    let responses: Responses = Arc::default();
    let app = Router::new().fallback(handle).with_state(Shared {
        calls: Arc::clone(&calls),
        responses: Arc::clone(&responses),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), calls, responses)
}

fn header(call: &Call, name: &str) -> String {
    call.headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned()
}

fn parse(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|error| panic!("bad JSON: {raw}: {error}"))
}

fn tool(profile: &Path, url: &str) -> XSearch {
    XSearch::new(profile)
        .with_endpoint(url)
        .with_retry_delay(Duration::ZERO)
}

#[test]
fn registry_hides_x_search_without_credentials_and_exposes_it_with_them() {
    let fixture = Fixture::new();
    let tools = Tools::new(false, &[Toolset::X_SEARCH], None, &fixture.profile);
    assert!(!tools.has_tool("x_search"));
    assert_eq!(registry::toolset_of("x_search"), Some("x_search"));
    let metadata = registry::metadata("x_search").unwrap();
    assert_eq!(metadata.effect, EffectClass::ReadOnly);
    assert!(metadata.read_only);

    fixture.env("XAI_API_KEY", "xai-test-key");
    let tools = Tools::new(false, &[Toolset::X_SEARCH], None, &fixture.profile);
    assert!(tools.has_tool("x_search"));
    let definitions = tools.definitions().unwrap();
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0]["function"]["name"], "x_search");
    let properties = definitions[0]["function"]["parameters"]["properties"]
        .as_object()
        .unwrap();
    for key in [
        "query",
        "allowed_x_handles",
        "excluded_x_handles",
        "from_date",
        "to_date",
        "enable_image_understanding",
        "enable_video_understanding",
    ] {
        assert!(properties.contains_key(key), "missing {key}");
    }
    assert_eq!(
        definitions[0]["function"]["parameters"]["required"],
        json!(["query"])
    );
}

#[test]
fn x_search_prepares_as_replay_safe_read() {
    let fixture = Fixture::new();
    fixture.env("XAI_API_KEY", "xai-test-key");
    let tools = Tools::new(false, &[Toolset::X_SEARCH], None, &fixture.profile);
    let call = ToolCall {
        id: "c".to_owned(),
        name: "x_search".to_owned(),
        arguments: json!({"query": "xai"}),
    };
    match tools.prepare(&call).unwrap() {
        ToolPreparation::Ready(effect) => assert!(matches!(effect, ToolEffect::ReplaySafe)),
        ToolPreparation::Blocked(reason) => panic!("blocked: {reason}"),
    }
}

#[tokio::test]
async fn posts_responses_request_with_filters_and_extracts_text_and_citations() {
    let fixture = Fixture::new();
    fixture.env("XAI_API_KEY", "xai-test-key");
    let (base, calls, responses) = serve().await;
    responses.lock().unwrap().push_back((
        200,
        json!({
            "output_text": "People on X are discussing xAI's latest launch.",
            "citations": [{"url": "https://x.com/example/status/1", "title": "Example post"}]
        })
        .to_string(),
    ));
    let result = parse(
        &tool(&fixture.profile, &base)
            .invoke(&json!({
                "query": "What are people saying about xAI on X?",
                "allowed_x_handles": ["xai", "@grok"],
                "from_date": "2024-04-01",
                "to_date": "2024-04-10",
                "enable_image_understanding": true
            }))
            .await,
    );
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    assert_eq!(call.method, "POST");
    assert_eq!(call.path, "/responses");
    assert_eq!(header(call, "authorization"), "Bearer xai-test-key");
    assert!(header(call, "user-agent").starts_with("Hermes-Agent/"));
    assert_eq!(call.body["store"], false);
    assert_eq!(call.body["model"], "grok-4.5");
    assert_eq!(call.body["input"][0]["role"], "user");
    assert_eq!(
        call.body["input"][0]["content"],
        "What are people saying about xAI on X?"
    );
    let tool_def = &call.body["tools"][0];
    assert_eq!(tool_def["type"], "x_search");
    assert_eq!(tool_def["allowed_x_handles"], json!(["xai", "grok"]));
    assert_eq!(tool_def["from_date"], "2024-04-01");
    assert_eq!(tool_def["to_date"], "2024-04-10");
    assert_eq!(tool_def["enable_image_understanding"], true);
    assert!(call.body.get("reasoning").is_none());
    assert_eq!(result["success"], true);
    assert_eq!(result["provider"], "xai");
    assert_eq!(result["credential_source"], "xai");
    assert_eq!(result["tool"], "x_search");
    assert_eq!(result["model"], "grok-4.5");
    assert_eq!(
        result["answer"],
        "People on X are discussing xAI's latest launch."
    );
    assert_eq!(
        result["citations"][0]["url"],
        "https://x.com/example/status/1"
    );
    assert_eq!(result["inline_citations"], json!([]));
    assert_eq!(result["degraded"], false);
    assert_eq!(result["degraded_reason"], Value::Null);
}

#[tokio::test]
async fn extracts_inline_url_citations_and_marks_degraded_filtered_answers() {
    let fixture = Fixture::new();
    fixture.env("XAI_API_KEY", "xai-test-key");
    let (base, _calls, responses) = serve().await;
    responses.lock().unwrap().push_back((
        200,
        json!({
            "output": [{"type": "message", "content": [{
                "type": "output_text",
                "text": "xAI posted an update on X.",
                "annotations": [{
                    "type": "url_citation",
                    "url": "https://x.com/xai/status/123",
                    "title": "xAI update",
                    "start_index": 0,
                    "end_index": 3
                }]
            }]}]
        })
        .to_string(),
    ));
    let result = parse(
        &tool(&fixture.profile, &base)
            .invoke(&json!({"query": "latest post from xai"}))
            .await,
    );
    assert_eq!(result["success"], true);
    assert_eq!(result["answer"], "xAI posted an update on X.");
    assert_eq!(
        result["inline_citations"],
        json!([{
            "url": "https://x.com/xai/status/123",
            "title": "xAI update",
            "start_index": 0,
            "end_index": 3
        }])
    );
    assert_eq!(result["degraded"], false);

    responses.lock().unwrap().push_back((
        200,
        json!({"output_text": "unsourced answer", "citations": []}).to_string(),
    ));
    let degraded = parse(
        &tool(&fixture.profile, &base)
            .invoke(&json!({"query": "filtered", "allowed_x_handles": ["xai"]}))
            .await,
    );
    assert_eq!(degraded["success"], true);
    assert_eq!(degraded["degraded"], true);
    assert!(
        degraded["degraded_reason"]
            .as_str()
            .unwrap()
            .contains("allowed_x_handles")
    );
}

#[tokio::test]
async fn returns_structured_http_errors_and_retries_server_failures_and_timeouts() {
    let fixture = Fixture::new();
    fixture.env("XAI_API_KEY", "xai-test-key");
    let (base, calls, responses) = serve().await;
    responses.lock().unwrap().push_back((
        403,
        json!({"code": "forbidden", "error": "x_search is not enabled for this model"}).to_string(),
    ));
    let result = parse(
        &tool(&fixture.profile, &base)
            .invoke(&json!({"query": "latest xai discussion"}))
            .await,
    );
    assert_eq!(result["success"], false);
    assert_eq!(result["provider"], "xai");
    assert_eq!(result["tool"], "x_search");
    assert_eq!(result["error_type"], "HTTPError");
    assert_eq!(
        result["error"],
        "forbidden: x_search is not enabled for this model"
    );
    assert_eq!(calls.lock().unwrap().len(), 1);

    // 500 then 200: retried (config retries defaults to 2) and the second answer is returned.
    responses
        .lock()
        .unwrap()
        .push_back((500, "upstream exploded".to_owned()));
    responses
        .lock()
        .unwrap()
        .push_back((200, json!({"output_text": "recovered"}).to_string()));
    let retried = parse(
        &tool(&fixture.profile, &base)
            .invoke(&json!({"query": "retry me"}))
            .await,
    );
    assert_eq!(retried["success"], true);
    assert_eq!(retried["answer"], "recovered");
    assert_eq!(calls.lock().unwrap().len(), 3);

    // Four 500s exceed the two retries (three attempts total).
    for _ in 0..3 {
        responses
            .lock()
            .unwrap()
            .push_back((502, "bad gateway".to_owned()));
    }
    let exhausted = parse(
        &tool(&fixture.profile, &base)
            .invoke(&json!({"query": "always failing"}))
            .await,
    );
    assert_eq!(exhausted["success"], false);
    assert_eq!(exhausted["error_type"], "HTTPError");
    assert_eq!(exhausted["error"], "bad gateway");
}

#[tokio::test]
async fn validates_arguments_before_spending_a_call() {
    let fixture = Fixture::new();
    fixture.env("XAI_API_KEY", "xai-test-key");
    let (base, calls, _responses) = serve().await;
    let search = tool(&fixture.profile, &base);
    for (arguments, needle) in [
        (json!({"query": "  "}), "query is required"),
        (
            json!({"query": "x", "allowed_x_handles": ["a"], "excluded_x_handles": ["b"]}),
            "cannot be used together",
        ),
        (json!({"query": "x", "from_date": "2024-3-1"}), "YYYY-MM-DD"),
        (
            json!({"query": "x", "from_date": "2024-03-02", "to_date": "2024-03-01"}),
            "must be on or before",
        ),
        (
            json!({"query": "x", "allowed_x_handles": (0..11).map(|n| format!("h{n}")).collect::<Vec<_>>()}),
            "at most 10 handles",
        ),
    ] {
        let result = parse(&search.invoke(&arguments).await);
        assert!(
            result["error"]
                .as_str()
                .is_some_and(|error| error.contains(needle)),
            "{arguments}: {result}"
        );
    }
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn prefers_api_key_over_oauth_and_falls_back_to_oauth_store() {
    let fixture = Fixture::new();
    let (base, calls, responses) = serve().await;
    fixture.config(&format!(
        "x_search:\n  base_url: {base}\n  model: custom-model\n  reasoning_effort: high\n"
    ));
    std::fs::write(
        fixture.profile.join("auth.json"),
        json!({
            "providers": {"xai-oauth": {"tokens": {"access_token": "oauth-bearer"}}}
        })
        .to_string(),
    )
    .unwrap();
    responses
        .lock()
        .unwrap()
        .push_back((200, json!({"output_text": "via oauth"}).to_string()));
    let via_oauth = parse(
        &tool(&fixture.profile, &base)
            .invoke(&json!({"query": "oauth only"}))
            .await,
    );
    assert_eq!(via_oauth["success"], true);
    assert_eq!(via_oauth["credential_source"], "xai-oauth");
    assert_eq!(via_oauth["model"], "custom-model");
    {
        let calls = calls.lock().unwrap();
        assert_eq!(header(&calls[0], "authorization"), "Bearer oauth-bearer");
        assert_eq!(calls[0].body["reasoning"], json!({"effort": "high"}));
    }

    fixture.env("XAI_API_KEY", "paid-key");
    responses
        .lock()
        .unwrap()
        .push_back((200, json!({"output_text": "via api key"}).to_string()));
    let via_key = parse(
        &tool(&fixture.profile, &base)
            .invoke(&json!({"query": "both configured"}))
            .await,
    );
    assert_eq!(via_key["success"], true);
    assert_eq!(via_key["credential_source"], "xai");
    {
        let calls = calls.lock().unwrap();
        assert_eq!(header(&calls[1], "authorization"), "Bearer paid-key");
    }
}

#[tokio::test]
async fn missing_credentials_and_bad_reasoning_effort_return_clean_errors() {
    let fixture = Fixture::new();
    let (base, calls, _responses) = serve().await;
    let result = parse(
        &tool(&fixture.profile, &base)
            .invoke(&json!({"query": "anything"}))
            .await,
    );
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("No xAI credentials available")
    );
    assert!(result.get("success").is_none());
    assert!(calls.lock().unwrap().is_empty());

    fixture.env("XAI_API_KEY", "xai-test-key");
    fixture.config("x_search:\n  reasoning_effort: extreme\n");
    let result = parse(
        &tool(&fixture.profile, &base)
            .invoke(&json!({"query": "anything"}))
            .await,
    );
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("x_search.reasoning_effort must be one of")
    );
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn dispatches_through_tools_and_config_base_url() {
    let fixture = Fixture::new();
    fixture.env("XAI_API_KEY", "xai-test-key");
    let (base, calls, responses) = serve().await;
    responses
        .lock()
        .unwrap()
        .push_back((200, json!({"output_text": "through tools"}).to_string()));
    fixture.config(&format!("x_search:\n  base_url: {base}\n"));
    let tools = Tools::new(false, &[Toolset::X_SEARCH], None, &fixture.profile);
    let raw = tools
        .invoke(
            &ToolCall {
                id: "c".to_owned(),
                name: "x_search".to_owned(),
                arguments: json!({"query": "hello"}),
            },
            &[],
        )
        .await
        .unwrap();
    let result = parse(&raw);
    assert_eq!(result["success"], true);
    assert_eq!(result["answer"], "through tools");
    assert_eq!(calls.lock().unwrap().len(), 1);
}
