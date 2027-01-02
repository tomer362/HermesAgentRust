//! The non-Firecrawl backends against a loopback stand-in. Page targets are public literal
//! addresses, so nothing leaves the machine and no real credential is involved.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use serde_json::{Value, json};

use super::*;

#[derive(Clone, Debug)]
struct Call {
    method: String,
    target: String,
    headers: HeaderMap,
    body: Value,
}

type Calls = Arc<Mutex<Vec<Call>>>;

/// Records every request and answers from `reply(path, body)`.
async fn serve(reply: fn(&str, &Value) -> (u16, Value)) -> (String, Calls) {
    #[derive(Clone)]
    struct Shared {
        calls: Calls,
        reply: fn(&str, &Value) -> (u16, Value),
    }
    async fn handle(
        State(shared): State<Shared>,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        bytes: Bytes,
    ) -> (StatusCode, String) {
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let (status, answer) = (shared.reply)(uri.path(), &body);
        shared.calls.lock().unwrap().push(Call {
            method: method.to_string(),
            target: uri.to_string(),
            headers,
            body,
        });
        (StatusCode::from_u16(status).unwrap(), answer.to_string())
    }
    let calls = Calls::default();
    let app = Router::new().fallback(handle).with_state(Shared {
        calls: Arc::clone(&calls),
        reply,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), calls)
}

/// Like `serve`, but returns a raw HTML/plain string body (DDGS scrape tests).
async fn serve_html(reply: fn(&str, &str) -> (u16, String)) -> (String, Calls) {
    #[derive(Clone)]
    struct Shared {
        calls: Calls,
        reply: fn(&str, &str) -> (u16, String),
    }
    async fn handle(
        State(shared): State<Shared>,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        bytes: Bytes,
    ) -> (StatusCode, String) {
        let raw = String::from_utf8_lossy(&bytes).into_owned();
        let (status, answer) = (shared.reply)(uri.path(), &raw);
        shared.calls.lock().unwrap().push(Call {
            method: method.to_string(),
            target: uri.to_string(),
            headers,
            body: Value::Null,
        });
        (StatusCode::from_u16(status).unwrap(), answer)
    }
    let calls = Calls::default();
    let app = Router::new().fallback(handle).with_state(Shared {
        calls: Arc::clone(&calls),
        reply,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), calls)
}

fn header(call: &Call, name: &str) -> Option<String> {
    call.headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn parse(output: &str) -> Value {
    serde_json::from_str(output).unwrap()
}

fn tool(mut settings: Settings) -> Web {
    // Backend tests assert exact vendor requests, so the process-wide memo stays out of them.
    settings.config.cache_enabled = false;
    Web::with_settings(settings)
}

fn pinned(backend: &str) -> WebConfig {
    WebConfig {
        backend: backend.to_owned(),
        keyless_fallback: false,
        keyless_rescue: false,
        ..WebConfig::default()
    }
}

const PAGE: &str = "https://93.184.216.34/page-one";

#[tokio::test]
async fn tavily_search_sends_the_upstream_request_and_normalises_hits() {
    let (url, calls) = serve(|_, _| {
        (
            200,
            json!({"results": [
                {"title": "A", "url": "https://a.test", "content": "alpha", "score": 0.9},
                {"title": "B", "url": "https://b.test", "content": "beta"},
            ]}),
        )
    })
    .await;
    let web = tool(Settings {
        config: pinned("tavily"),
        tavily_key: Some("tvly-test".into()),
        tavily_url: Some(url),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "rust", "limit": 2})).await);
    assert_eq!(value["success"], true);
    assert_eq!(
        value["data"]["web"][0],
        json!({"title": "A", "url": "https://a.test", "description": "alpha", "position": 1})
    );
    assert_eq!(value["data"]["web"][1]["position"], 2);
    let calls = calls.lock().unwrap();
    assert_eq!(calls[0].target, "/search");
    assert_eq!(
        header(&calls[0], "authorization").unwrap(),
        "Bearer tvly-test"
    );
    assert_eq!(header(&calls[0], "x-client-name").unwrap(), "hermes-agent");
    assert_eq!(
        calls[0].body,
        json!({"query": "rust", "max_results": 10, "include_raw_content": false, "include_images": false})
    );
}

#[tokio::test]
async fn tavily_errors_show_the_vendor_body_and_missing_key_text() {
    let (url, _) = serve(|_, _| (432, json!({"detail": "plan limit"}))).await;
    let web = tool(Settings {
        config: pinned("tavily"),
        tavily_key: Some("k".into()),
        tavily_url: Some(url),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q"})).await);
    assert_eq!(value["success"], false);
    assert_eq!(value["error"], "{\"detail\":\"plan limit\"}");

    let keyless = tool(Settings {
        config: pinned("tavily"),
        ..Settings::default()
    });
    let value = parse(&keyless.search(&json!({"query": "q"})).await);
    assert_eq!(
        value["error"],
        "TAVILY_API_KEY is not set. Get a key at https://app.tavily.com/home or select Tavily in `hermes tools` for opt-in keyless search."
    );
}

#[tokio::test]
async fn tavily_extract_maps_documents_and_failures_and_regates_redirects() {
    let (url, calls) = serve(|_, _| {
        (
            200,
            json!({
                "results": [
                    {"url": PAGE, "title": "One", "raw_content": "full text", "content": "short"},
                    {"url": "http://127.0.0.1/admin", "title": "Moved", "raw_content": "secret"},
                ],
                "failed_results": [{"url": "https://93.184.216.34/gone", "error": "not found"}],
                "failed_urls": ["https://93.184.216.34/other"],
            }),
        )
    })
    .await;
    let web = tool(Settings {
        config: pinned("tavily"),
        tavily_key: Some("k".into()),
        tavily_url: Some(url),
        ..Settings::default()
    });
    let value = parse(
        &web.extract(
            &json!({"urls": [PAGE, "https://93.184.216.34/redir", "https://93.184.216.34/gone"]}),
        )
        .await,
    );
    let results = value["results"].as_array().unwrap();
    assert_eq!(
        results[0],
        json!({"url": PAGE, "title": "One", "content": "full text", "error": null})
    );
    assert_eq!(results[1]["url"], "http://127.0.0.1/admin");
    assert_eq!(
        results[1]["error"],
        "Blocked: URL targets a private or internal network address"
    );
    assert_eq!(results[1]["content"], "");
    assert_eq!(results[2]["error"], "not found");
    let calls = calls.lock().unwrap();
    assert_eq!(calls[0].target, "/extract");
    assert_eq!(calls[0].body["include_images"], false);
    assert_eq!(calls[0].body["urls"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn short_vendor_lists_leave_the_no_result_error() {
    let (url, _) = serve(|_, _| (200, json!({"results": []}))).await;
    let web = tool(Settings {
        config: pinned("tavily"),
        tavily_key: Some("k".into()),
        tavily_url: Some(url),
        ..Settings::default()
    });
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert_eq!(
        value["results"][0]["error"],
        "Extract backend returned no result for this URL"
    );
}

#[tokio::test]
async fn perplexity_search_and_snippet_extract() {
    let (url, calls) = serve(|path, _| match path {
        "/search" => (
            200,
            json!({"results": [{"title": "T", "url": "https://t.test", "snippet": "S"}]}),
        ),
        _ => (
            200,
            json!({"results": [
                {"url": PAGE, "text": "excerpt"},
                {"url": "https://93.184.216.34/b", "error": "blocked by site"},
            ]}),
        ),
    })
    .await;
    let web = tool(Settings {
        config: pinned("perplexity"),
        perplexity_key: Some("pplx-test".into()),
        perplexity_url: Some(url),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q", "limit": 50})).await);
    assert_eq!(
        value["data"]["web"][0],
        json!({"title": "T", "url": "https://t.test", "description": "S", "position": 1})
    );
    let value = parse(
        &web.extract(&json!({"urls": [PAGE, "https://93.184.216.34/b"]}))
            .await,
    );
    assert_eq!(value["results"][0]["content"], "excerpt");
    assert_eq!(value["results"][1]["error"], "blocked by site");
    let calls = calls.lock().unwrap();
    assert_eq!(calls[0].body["max_results"], 20);
    assert_eq!(calls[0].body["search_context_size"], "low");
    assert_eq!(
        header(&calls[0], "x-pplx-integration").unwrap(),
        "hermes-agent"
    );
    assert_eq!(calls[1].target, "/sdk/content/snippets");
    assert_eq!(calls[1].body["query"], "page one b");
    assert_eq!(calls[1].body["max_tokens"], 16384);
    assert_eq!(calls[1].body["max_tokens_per_page"], 4096);
}

#[test]
fn perplexity_query_uses_path_words_then_host() {
    assert_eq!(
        backends::query_for_urls(&["https://x.test/bloom-filter/2024/bloom_filter".to_owned()]),
        "bloom filter"
    );
    assert_eq!(
        backends::query_for_urls(&["https://example.test/".to_owned()]),
        "example.test"
    );
}

#[tokio::test]
async fn exa_search_and_extract_use_the_sdk_wire_shape() {
    let (url, calls) = serve(|path, _| match path {
        "/search" => (
            200,
            json!({"results": [{"url": "https://e.test", "title": "E", "highlights": ["a", "b"]}]}),
        ),
        _ => (
            200,
            json!({
                "results": [{"url": PAGE, "title": "P", "text": "body"}],
                "statuses": [
                    {"id": "https://93.184.216.34/x", "status": "success"},
                    {"id": "https://93.184.216.34/lost", "status": "error",
                     "error": {"tag": "CRAWL_NOT_FOUND"}},
                ],
            }),
        ),
    })
    .await;
    let web = tool(Settings {
        config: pinned("exa"),
        exa_key: Some("exa-test".into()),
        exa_url: Some(url),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q", "limit": 3})).await);
    assert_eq!(
        value["data"]["web"][0],
        json!({"url": "https://e.test", "title": "E", "description": "a b", "position": 1})
    );
    let value = parse(
        &web.extract(&json!({"urls": [PAGE, "https://93.184.216.34/lost"]}))
            .await,
    );
    assert_eq!(value["results"][0]["content"], "body");
    assert_eq!(value["results"][1]["error"], "HTTP 404 from origin");
    let calls = calls.lock().unwrap();
    assert_eq!(header(&calls[0], "x-api-key").unwrap(), "exa-test");
    assert_eq!(
        calls[0].body,
        json!({"query": "q", "numResults": 10, "contents": {"highlights": true}})
    );
    assert_eq!(calls[1].target, "/contents");
    assert_eq!(calls[1].body["text"], true);
}

#[tokio::test]
async fn exa_and_parallel_report_missing_keys_and_http_failures() {
    let missing = tool(Settings {
        config: pinned("exa"),
        ..Settings::default()
    });
    assert_eq!(
        parse(&missing.search(&json!({"query": "q"})).await)["error"],
        "EXA_API_KEY environment variable not set. Get your API key at https://exa.ai"
    );
    let (url, _) = serve(|_, _| (401, json!({"error": "bad key"}))).await;
    let web = tool(Settings {
        config: pinned("parallel"),
        parallel_key: Some("k".into()),
        parallel_url: Some(url),
        ..Settings::default()
    });
    assert_eq!(
        parse(&web.search(&json!({"query": "q"})).await)["error"],
        "Parallel search failed: HTTP 401: {\"error\":\"bad key\"}"
    );
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert_eq!(
        value["results"][0]["error"],
        "Parallel extract failed: HTTP 401: {\"error\":\"bad key\"}"
    );
}

#[tokio::test]
async fn parallel_search_and_extract() {
    let (url, calls) = serve(|path, _| match path {
        "/v1beta/search" => (
            200,
            json!({"results": [{"url": "https://p.test", "title": "P", "excerpts": ["x", "y"]}]}),
        ),
        _ => (
            200,
            json!({
                "results": [
                    {"url": PAGE, "title": "One", "full_content": "", "excerpts": ["e1", "e2"]},
                ],
                "errors": [{"url": "https://93.184.216.34/bad", "error_type": "http_error",
                            "http_status_code": 403, "content": "denied"}],
            }),
        ),
    })
    .await;
    let web = tool(Settings {
        config: pinned("parallel"),
        parallel_key: Some("par-test".into()),
        parallel_mode: Some(" FAST ".into()),
        parallel_url: Some(url),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q"})).await);
    assert_eq!(value["data"]["web"][0]["description"], "x y");
    let value = parse(
        &web.extract(&json!({"urls": [PAGE, "https://93.184.216.34/bad"]}))
            .await,
    );
    assert_eq!(value["results"][0]["content"], "e1\n\ne2");
    assert_eq!(value["results"][1]["error"], "HTTP 403 from origin");
    assert_eq!(value["results"][1]["content"], "denied");
    let calls = calls.lock().unwrap();
    assert_eq!(header(&calls[0], "x-api-key").unwrap(), "par-test");
    assert_eq!(calls[0].body["mode"], "fast");
    assert_eq!(calls[0].body["objective"], "q");
    assert_eq!(calls[0].body["search_queries"], json!(["q"]));
    assert_eq!(calls[1].body["full_content"], true);
}

#[tokio::test]
async fn keenable_search_and_per_url_fetch() {
    let (url, calls) = serve(|path, _| match path {
        "/v1/search" => (
            200,
            json!({"results": [
                {"url": "https://k.test", "title": "K", "snippet": "", "description": "desc"},
            ]}),
        ),
        _ => (200, json!({"title": "Fetched", "content": "kbody"})),
    })
    .await;
    let web = tool(Settings {
        config: pinned("keenable"),
        keenable_key: Some("kn-test".into()),
        keenable_url: Some(url),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q"})).await);
    assert_eq!(
        value["data"]["web"][0],
        json!({"url": "https://k.test", "title": "K", "description": "desc", "position": 1})
    );
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert_eq!(
        value["results"][0],
        json!({"url": PAGE, "title": "Fetched", "content": "kbody", "error": null})
    );
    let calls = calls.lock().unwrap();
    assert_eq!(
        header(&calls[0], "authorization").unwrap(),
        "Bearer kn-test"
    );
    assert_eq!(
        header(&calls[0], "x-keenable-title").unwrap(),
        "hermes-agent"
    );
    assert_eq!(calls[0].body, json!({"query": "q", "max_results": 10}));
    assert_eq!(calls[1].method, "GET");
    assert!(calls[1].target.starts_with("/v1/fetch?url="));
}

#[tokio::test]
async fn keenable_distinguishes_origin_errors_from_its_own() {
    let (url, _) = serve(|_, body| {
        let _ = body;
        (404, json!({"message": "The page does not exist"}))
    })
    .await;
    let web = tool(Settings {
        config: pinned("keenable"),
        keenable_key: Some("k".into()),
        keenable_url: Some(url),
        ..Settings::default()
    });
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert_eq!(
        value["results"][0]["error"],
        "HTTP 404 from origin: The page does not exist"
    );
    let (url, _) = serve(|_, _| (429, json!({"message": "slow down"}))).await;
    let web = tool(Settings {
        config: pinned("keenable"),
        keenable_key: Some("k".into()),
        keenable_url: Some(url),
        ..Settings::default()
    });
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert_eq!(
        value["results"][0]["error"],
        "Keenable extract failed: {\"message\":\"slow down\"}"
    );
    let value = parse(&web.search(&json!({"query": "q"})).await);
    assert_eq!(
        value["error"],
        "Keenable search failed: {\"message\":\"slow down\"}"
    );
}

#[tokio::test]
async fn searxng_sorts_by_score_and_caps_to_the_limit() {
    let (url, calls) = serve(|_, _| {
        (
            200,
            json!({"results": [
                {"title": "low", "url": "https://l.test", "content": "c1", "score": 0.1},
                {"title": "high", "url": "https://h.test", "content": "c2", "score": 2},
                {"title": "mid", "url": "https://m.test", "content": null, "score": "1.5"},
            ]}),
        )
    })
    .await;
    let web = tool(Settings {
        config: pinned("searxng"),
        searxng_url: Some(format!("{url}/")),
        ..Settings::default()
    });
    let value = parse(
        &web.search(&json!({"query": "hello world", "limit": 2}))
            .await,
    );
    let hits = value["data"]["web"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["title"], "high");
    assert_eq!(hits[1]["title"], "mid");
    assert_eq!(hits[1]["description"], "None");
    assert_eq!(hits[1]["position"], 2);
    let calls = calls.lock().unwrap();
    assert!(calls[0].target.starts_with("/search?"));
    assert!(calls[0].target.contains("format=json"));
    assert!(calls[0].target.contains("pageno=1"));
    assert!(calls[0].target.contains("q=hello"));
}

#[tokio::test]
async fn searxng_reports_http_and_parse_failures() {
    let (url, _) = serve(|_, _| (503, json!({}))).await;
    let web = tool(Settings {
        config: pinned("searxng"),
        searxng_url: Some(url),
        ..Settings::default()
    });
    assert_eq!(
        parse(&web.search(&json!({"query": "q"})).await)["error"],
        "SearXNG returned HTTP 503"
    );
    let missing = tool(Settings {
        config: pinned("searxng"),
        ..Settings::default()
    });
    assert_eq!(
        parse(&missing.search(&json!({"query": "q"})).await)["error"],
        "SEARXNG_URL is not set"
    );
}

#[tokio::test]
async fn brave_free_sends_the_subscription_token_and_caps_count() {
    let (url, calls) = serve(|_, _| {
        (
            200,
            json!({"web": {"results": [
                {"title": "R1", "url": "https://r1.test", "description": "d1"},
                {"title": "R2", "url": "https://r2.test", "description": "d2"},
            ]}}),
        )
    })
    .await;
    let web = tool(Settings {
        config: WebConfig {
            search_backend: "brave-free".to_owned(),
            ..WebConfig::default()
        },
        brave_key: Some("brave-test".into()),
        brave_url: Some(format!("{url}/res/v1/web/search")),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q", "limit": 1})).await);
    assert_eq!(value["data"]["web"].as_array().unwrap().len(), 1);
    assert_eq!(
        value["data"]["web"][0],
        json!({"title": "R1", "url": "https://r1.test", "description": "d1", "position": 1})
    );
    web.search(&json!({"query": "q", "limit": 80})).await;
    let calls = calls.lock().unwrap();
    assert_eq!(
        header(&calls[0], "x-subscription-token").unwrap(),
        "brave-test"
    );
    assert!(calls[0].target.contains("count=1"));
    assert!(calls[1].target.contains("count=20"));
}

#[tokio::test]
async fn search_only_backends_refuse_extract_with_upstream_text() {
    let web = tool(Settings {
        config: WebConfig {
            backend: "searxng".to_owned(),
            ..WebConfig::default()
        },
        searxng_url: Some("http://127.0.0.1:1".into()),
        ..Settings::default()
    });
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert_eq!(
        value,
        json!({"success": false, "error": "SearXNG is a search-only backend and cannot extract URL content. Set web.extract_backend to firecrawl, tavily, keenable, exa, or parallel."})
    );
}

#[test]
fn backend_selection_follows_upstream_precedence() {
    super::keyless::reset_cursor(0);
    let keyed = |config: WebConfig| Settings {
        config,
        tavily_key: Some("t".into()),
        exa_key: Some("e".into()),
        ..Settings::default()
    };
    // Autodetect: Tavily before Exa, then Firecrawl as the default.
    assert_eq!(
        backends::search_backend_name(&keyed(WebConfig::default())),
        "tavily"
    );
    // With no credentials, the default-on keyless ring is the last autodetect rung.
    assert_eq!(backends::search_backend_name(&Settings::default()), "exa");
    let keyless_off = Settings {
        config: WebConfig {
            keyless_fallback: false,
            ..WebConfig::default()
        },
        ..Settings::default()
    };
    assert_eq!(backends::search_backend_name(&keyless_off), "firecrawl");
    let ddgs = Settings {
        ddgs_available: true,
        ..Settings::default()
    };
    assert_eq!(backends::search_backend_name(&ddgs), "ddgs");
    // A stored shared selection is never probed; per-capability pins win for their capability only.
    let config = WebConfig {
        backend: "exa".into(),
        search_backend: "brave-free".into(),
        extract_backend: String::new(),
        ..WebConfig::default()
    };
    let settings = keyed(config);
    assert_eq!(backends::search_backend_name(&settings), "brave-free");
    assert_eq!(backends::extract_backend_name(&settings), "exa");
    // A per-capability pin alone does not reroute the other capability.
    let only_search = keyed(WebConfig {
        search_backend: "exa".into(),
        ..WebConfig::default()
    });
    assert_eq!(backends::extract_backend_name(&only_search), "tavily");
    // `nous` is managed Firecrawl.
    let nous = keyed(WebConfig {
        backend: "nous".into(),
        ..WebConfig::default()
    });
    assert_eq!(backends::extract_backend_name(&nous), "firecrawl");
    // Autodetect order of the free and self-hosted tiers.
    let free = Settings {
        searxng_url: Some("http://s".into()),
        brave_key: Some("b".into()),
        ..Settings::default()
    };
    assert_eq!(backends::autodetect(&free), Some("searxng"));
    assert_eq!(
        backends::autodetect(&Settings {
            brave_key: Some("b".into()),
            ..Settings::default()
        }),
        Some("brave-free")
    );
}

#[tokio::test]
async fn unknown_selections_fail_strictly_instead_of_rerouting() {
    let web = tool(Settings {
        config: pinned("nonexistent"),
        tavily_key: Some("t".into()),
        ..Settings::default()
    });
    let expected = "web is configured to use 'nonexistent' (set via hermes tools), but no registered web search provider has that name. Run 'hermes tools' to change it.";
    assert_eq!(
        parse(&web.search(&json!({"query": "q"})).await),
        json!({"success": false, "error": expected})
    );
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .contains("no registered web extract provider has that name")
    );
}

#[tokio::test]
async fn ddgs_search_posts_the_form_and_normalizes_results() {
    let (url, calls) = serve_html(|path, raw| {
        if path == "/html" && raw.contains("q=rust") {
            (
                200,
                "<div class=\"result\"><a rel=\"nofollow\" class=\"result__a\" href=\"//duckduckgo.com/l/?uddg=https%3A%2F%2Fa.test%2Fpage&amp;rut=x\">A &amp; B</a><a class=\"result__snippet\">snippet <b>one</b></a></div><a class=\"result__a\" href=\"https://b.test\">B</a><div class=\"result__snippet\">two</div>".to_owned(),
            )
        } else {
            (404, "missing".to_owned())
        }
    })
    .await;
    let web = tool(Settings {
        config: pinned("ddgs"),
        ddgs_available: true,
        ddgs_url: Some(format!("{url}/html")),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "rust", "limit": 5})).await);
    assert_eq!(value["success"], true);
    assert_eq!(
        value["data"]["web"][0],
        json!({"title": "A & B", "url": "https://a.test/page", "description": "snippet one", "position": 1})
    );
    assert_eq!(value["data"]["web"][1]["url"], "https://b.test");
    assert_eq!(value["data"]["web"][1]["position"], 2);
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls[0].method, "POST");
        assert_eq!(calls[0].target, "/html");
        assert!(header(&calls[0], "user-agent").is_some());
    }

    let unavailable = tool(Settings {
        config: pinned("ddgs"),
        ..Settings::default()
    });
    assert_eq!(
        parse(&unavailable.search(&json!({"query": "q"})).await)["error"],
        "ddgs package is not installed — run `pip install ddgs`"
    );
}

#[tokio::test]
async fn ddgs_is_search_only() {
    let web = tool(Settings {
        config: pinned("ddgs"),
        ddgs_available: true,
        ..Settings::default()
    });
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert_eq!(
        value["error"],
        "DuckDuckGo (ddgs) is a search-only backend and cannot extract URL content. Set web.extract_backend to firecrawl, tavily, keenable, exa, or parallel."
    );
}

#[tokio::test]
async fn xai_search_posts_the_responses_payload_and_parses_json() {
    let (url, calls) = serve(|path, _| {
        if path != "/v1/responses" {
            return (404, json!({}));
        }
        let text = "Here are the results:\n{\"results\":[{\"title\":\"xAI\",\"url\":\"https://x.ai\",\"description\":\"co\"},{\"title\":\"drop\"},{\"title\":\"Docs\",\"url\":\"https://docs.x.ai\",\"description\":\"api\"}]}";
        (
            200,
            json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": text}]}]}),
        )
    })
    .await;
    let web = tool(Settings {
        config: WebConfig {
            backend: "xai".to_owned(),
            xai_model: "grok-test".to_owned(),
            xai_allowed_domains: vec!["a.com".to_owned(), "b.com".to_owned()],
            xai_timeout_secs: 10.0,
            ..pinned("xai")
        },
        xai_api_key: Some("xai-key".into()),
        xai_base_url: Some(format!("{url}/v1")),
        ..Settings::default()
    });
    let value = parse(
        &web.search(&json!({"query": "what is xai", "limit": 5}))
            .await,
    );
    assert_eq!(value["success"], true);
    assert_eq!(
        value["data"]["web"][0],
        json!({"title": "xAI", "url": "https://x.ai", "description": "co", "position": 1})
    );
    assert_eq!(value["data"]["web"][1]["url"], "https://docs.x.ai");
    assert_eq!(value["data"]["web"][1]["position"], 2);
    let calls = calls.lock().unwrap();
    assert_eq!(calls[0].target, "/v1/responses");
    assert_eq!(
        header(&calls[0], "authorization").unwrap(),
        "Bearer xai-key"
    );
    assert_eq!(calls[0].body["model"], "grok-test");
    assert_eq!(
        calls[0].body["tools"],
        json!([{"type": "web_search", "filters": {"allowed_domains": ["a.com", "b.com"]}}])
    );
    assert_eq!(calls[0].body["include"], json!(["no_inline_citations"]));
    assert!(
        calls[0].body["input"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Query: what is xai")
    );
}

#[tokio::test]
async fn xai_annotations_mutually_exclusive_filters_and_errors() {
    let (url, _) = serve(|_, _| {
        (
            200,
            json!({"output": [{"type": "message", "content": [{
                "type": "output_text",
                "text": "xAI is a company founded in 2023. They make Grok.",
                "annotations": [
                    {"type": "url_citation", "url": "https://x.ai/about", "start_index": 4, "end_index": 9},
                    {"type": "url_citation", "url": "https://x.ai/about", "start_index": 0, "end_index": 3},
                    {"type": "url_citation", "url": "https://docs.x.ai", "start_index": 47, "end_index": 52}
                ]
            }]}]}),
        )
    })
    .await;
    let settings = |config: WebConfig| Settings {
        config,
        xai_api_key: Some("k".into()),
        xai_base_url: Some(format!("{url}/v1")),
        ..Settings::default()
    };
    let web = tool(settings(pinned("xai")));
    let value = parse(&web.search(&json!({"query": "xai"})).await);
    assert_eq!(value["data"]["web"][0]["url"], "https://x.ai/about");
    assert_eq!(value["data"]["web"][0]["description"], "xAI");
    assert_eq!(value["data"]["web"][1]["url"], "https://docs.x.ai");

    let mut both = pinned("xai");
    both.xai_allowed_domains = vec!["a.com".into()];
    both.xai_excluded_domains = vec!["b.com".into()];
    let value = parse(&tool(settings(both)).search(&json!({"query": "q"})).await);
    assert_eq!(value["success"], false);
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .contains("cannot both be set")
    );

    let missing = tool(Settings {
        config: pinned("xai"),
        ..Settings::default()
    });
    assert_eq!(
        parse(&missing.search(&json!({"query": "q"})).await)["error"],
        "No xAI credentials found. Run `hermes auth` to sign in with xAI Grok OAuth, or set XAI_API_KEY."
    );
}

#[tokio::test]
async fn openai_native_is_a_marker_provider() {
    let web = tool(Settings {
        config: pinned("openai-native"),
        codex_available: true,
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q"})).await);
    assert_eq!(value["success"], false);
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .starts_with("openai-native declares OpenAI's server-side web_search tool")
    );
    let extract = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert!(
        extract["error"]
            .as_str()
            .unwrap()
            .contains("OpenAI Native Web Search (Codex Responses) is a search-only backend")
    );
}

#[tokio::test]
async fn provider_tier_routes_exa_free_to_the_keyless_mcp_and_paid_requires_a_key() {
    let (url, calls) = serve(|path, _| {
        if path != "/mcp" {
            return (404, json!({}));
        }
        (
            200,
            json!({"jsonrpc": "2.0", "id": 1, "result": {"content": [{"type": "text", "text": "Title: First\nURL: https://a.example\nHighlights:\nhello\nworld\n\n---\nTitle: Second\nURL: https://b.example"}]}}),
        )
    })
    .await;
    let mut config = pinned("exa");
    config.keyless_fallback = true;
    config.provider_tiers.insert("exa".into(), "free".into());
    let web = tool(Settings {
        config,
        exa_key: Some("keyed-should-not-be-sent".into()),
        exa_url: Some(format!("{url}/keyed")),
        exa_mcp_url: Some(format!("{url}/mcp")),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q", "limit": 5})).await);
    assert_eq!(value["success"], true);
    assert_eq!(
        value["data"]["web"][0],
        json!({"url": "https://a.example", "title": "First", "description": "hello world", "position": 1})
    );
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].target, "/mcp");
        assert_eq!(calls[0].body["params"]["name"], "web_search_exa");
        assert_eq!(calls[0].body["params"]["arguments"]["numResults"], 10);
    }

    let mut paid = pinned("exa");
    paid.keyless_fallback = true;
    paid.provider_tiers.insert("exa".into(), "paid".into());
    let paid_web = tool(Settings {
        config: paid,
        exa_url: Some(format!("{url}/keyed")),
        exa_mcp_url: Some(format!("{url}/mcp")),
        ..Settings::default()
    });
    let value = parse(&paid_web.search(&json!({"query": "q"})).await);
    assert_eq!(
        value["error"],
        "EXA_API_KEY environment variable not set. Get your API key at https://exa.ai"
    );
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "paid tier never calls the keyless endpoint"
    );
}

#[tokio::test]
async fn tavily_keyless_mode_omits_authorization_and_sends_the_access_mode_header() {
    let (url, calls) = serve(|_, _| {
        (
            200,
            json!({"results": [{"title": "T", "url": "https://t.test", "content": "C"}]}),
        )
    })
    .await;
    let mut config = pinned("tavily");
    config.keyless_fallback = true;
    let web = tool(Settings {
        config,
        tavily_url: Some(url),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q"})).await);
    assert_eq!(value["success"], true);
    let calls = calls.lock().unwrap();
    assert_eq!(header(&calls[0], "authorization"), None);
    assert_eq!(
        header(&calls[0], "x-tavily-access-mode").unwrap(),
        "keyless"
    );
}

#[tokio::test]
async fn keyless_ring_fails_over_on_rate_limits_and_annotates_served_by() {
    let (url, calls) = serve(|path, _| match path {
        "/parallel" => (429, json!({"error": "rate limit"})),
        "/v2/search" => (
            200,
            json!({"success": true, "data": {"web": [{"url": "https://fc.test", "title": "FC", "description": "d"}]}}),
        ),
        _ => (500, json!({})),
    })
    .await;
    let mut config = pinned("parallel");
    config.keyless_fallback = true;
    config.keyless_rescue = true;
    let web = tool(Settings {
        config,
        parallel_mcp_url: Some(format!("{url}/parallel")),
        firecrawl_cloud_url: Some(url.clone()),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q"})).await);
    assert_eq!(value["success"], true);
    assert_eq!(value["data"]["served_by"], "firecrawl");
    assert_eq!(value["data"]["web"][0]["url"], "https://fc.test");
    let calls = calls.lock().unwrap();
    assert_eq!(calls[0].target, "/parallel");
    assert_eq!(calls[1].target, "/v2/search");
}

#[tokio::test]
async fn parallel_keyless_extract_returns_documents_and_vendor_errors() {
    let (url, calls) = serve(|path, _| {
        if path != "/parallel" {
            return (404, json!({}));
        }
        let text = json!({
            "results": [{"url": PAGE, "title": "One", "excerpts": ["e1", "e2"]}],
            "errors": [{"url": "https://93.184.216.34/bad", "error_type": "http_error",
                        "http_status_code": 403, "content": "denied"}],
        })
        .to_string();
        (
            200,
            json!({"jsonrpc": "2.0", "id": 1, "result": {"content": [{"type": "text", "text": text}]}}),
        )
    })
    .await;
    let mut config = pinned("parallel");
    config.keyless_fallback = true;
    config.keyless_rescue = true;
    let web = tool(Settings {
        config,
        parallel_mcp_url: Some(format!("{url}/parallel")),
        ..Settings::default()
    });
    let value = parse(
        &web.extract(&json!({"urls": [PAGE, "https://93.184.216.34/bad"]}))
            .await,
    );
    assert_eq!(value["results"][0]["content"], "e1\n\ne2");
    assert_eq!(value["results"][1]["error"], "HTTP 403 from origin");
    assert_eq!(value["results"][1]["content"], "denied");
    let calls = calls.lock().unwrap();
    assert_eq!(calls[0].target, "/parallel");
    assert_eq!(calls[0].body["params"]["name"], "web_fetch");
    assert_eq!(
        calls[0].body["params"]["arguments"]["urls"],
        json!([PAGE, "https://93.184.216.34/bad"])
    );
}

#[tokio::test]
async fn keyed_backend_failure_gets_a_one_shot_keyless_rescue() {
    let (url, calls) = serve(|path, _| match path {
        "/v1/search" => (500, json!({"message": "upstream exploded"})),
        "/v1/search/public" => (429, json!({"message": "slow down"})),
        "/v2/search" => (
            200,
            json!({"success": true, "data": {"web": [{"url": "https://ring.test", "title": "R", "description": "d"}]}}),
        ),
        _ => (500, json!({})),
    })
    .await;
    let mut config = pinned("keenable");
    config.keyless_fallback = true;
    config.keyless_rescue = true;
    config.provider_tiers.insert("exa".into(), "paid".into());
    config
        .provider_tiers
        .insert("parallel".into(), "paid".into());
    let web = tool(Settings {
        config,
        keenable_key: Some("kn-real".into()),
        keenable_url: Some(url.clone()),
        firecrawl_cloud_url: Some(url),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q"})).await);
    assert_eq!(value["success"], true);
    assert_eq!(value["data"]["rescued_from"], "keenable");
    assert!(
        value["data"]["backend_error"]
            .as_str()
            .unwrap()
            .contains("upstream exploded")
    );
    assert_eq!(value["data"]["web"][0]["url"], "https://ring.test");
    let second = parse(&web.search(&json!({"query": "q2"})).await);
    assert_eq!(second["success"], true);
    let calls = calls.lock().unwrap();
    let paths: Vec<&str> = calls.iter().map(|call| call.target.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/v1/search",
            "/v1/search/public",
            "/v2/search",
            "/v1/search",
            "/v1/search/public",
            "/v2/search"
        ]
    );
    assert_eq!(
        header(&calls[0], "authorization").unwrap(),
        "Bearer kn-real"
    );
}

#[tokio::test]
async fn managed_nous_routes_perplexity_search_and_firecrawl_extract() {
    let (url, calls) = serve(|path, _| match path {
        "/perplexity/search" => (
            200,
            json!({"results": [{"title": "T", "url": "https://p.test", "snippet": "S"}]}),
        ),
        "/v2/scrape" => (
            200,
            json!({"success": true, "data": {"markdown": "page body", "metadata": {"title": "Page", "url": PAGE, "statusCode": 200}}}),
        ),
        _ => (404, json!({})),
    })
    .await;
    let web = tool(Settings {
        config: WebConfig {
            backend: "nous".into(),
            keyless_fallback: false,
            keyless_rescue: false,
            ..WebConfig::default()
        },
        nous_token: Some("nous-test-token".into()),
        perplexity_gateway_url: Some(format!("{url}/perplexity")),
        firecrawl_gateway_url: Some(url),
        nous_entitlement: Some(true),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q"})).await);
    assert_eq!(value["success"], true);
    assert_eq!(value["data"]["web"][0]["url"], "https://p.test");
    let extracted = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert_eq!(extracted["results"][0]["content"], "page body");
    let calls = calls.lock().unwrap();
    assert_eq!(calls[0].target, "/perplexity/search");
    assert_eq!(calls[0].body["search_type"], "fast");
    assert_eq!(
        header(&calls[0], "authorization").unwrap(),
        "Bearer nous-test-token"
    );
    assert_eq!(header(&calls[0], "x-pplx-integration"), None);
    assert_eq!(calls[1].target, "/v2/scrape");
    assert_eq!(
        header(&calls[1], "authorization").unwrap(),
        "Bearer nous-test-token"
    );
}

#[tokio::test]
async fn managed_perplexity_failure_falls_back_to_managed_firecrawl_without_caching() {
    let (url, calls) = serve(|path, _| match path {
        "/perplexity/search" => (503, json!({"error": "down"})),
        "/v2/search" => (
            200,
            json!({"success": true, "data": {"web": [{"url": "https://fallback.test", "title": "F", "description": "d"}]}}),
        ),
        _ => (404, json!({})),
    })
    .await;
    let web = Web::with_settings(Settings {
        config: WebConfig {
            backend: "nous".into(),
            keyless_fallback: false,
            keyless_rescue: false,
            cache_enabled: true,
            ..WebConfig::default()
        },
        nous_token: Some("tok".into()),
        perplexity_gateway_url: Some(format!("{url}/perplexity")),
        firecrawl_gateway_url: Some(url),
        nous_entitlement: Some(true),
        ..Settings::default()
    });
    for attempt in 1..=2 {
        let value = parse(
            &web.search(&json!({"query": "local fixture", "limit": 3}))
                .await,
        );
        assert_eq!(value["success"], true);
        assert_eq!(value["data"]["fallback_from"], "managed_primary");
        assert!(
            value["data"]["backend_error"]
                .as_str()
                .unwrap()
                .contains("Primary managed search failed")
        );
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            attempt * 2,
            "fallback responses are never cached"
        );
        assert_eq!(calls[attempt * 2 - 2].target, "/perplexity/search");
        assert_eq!(calls[attempt * 2 - 1].target, "/v2/search");
    }
}

#[tokio::test]
async fn managed_nous_without_identity_names_the_gateway_error() {
    let mut config = WebConfig {
        backend: "nous".into(),
        keyless_fallback: false,
        keyless_rescue: false,
        ..WebConfig::default()
    };
    config.keyless_rescue = false;
    let web = tool(Settings {
        config,
        firecrawl_gateway_url: Some("http://127.0.0.1:1".into()),
        perplexity_gateway_url: Some("http://127.0.0.1:1".into()),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q"})).await);
    assert_eq!(value["success"], false);
    let error = value["error"].as_str().unwrap();
    assert!(error.contains("no usable Nous identity"), "{error}");
    assert!(error.contains("hermes tools"), "{error}");
}

#[tokio::test]
async fn keyless_search_failover_eligibility_matches_structured_status() {
    for (message, expected) in [
        ("free MCP rate limit", true),
        ("Client error '403 Forbidden'", true),
        ("HTTP status 401: unauthorized", true),
        ("status code=403", true),
        ("HTTP 2403", false),
        ("error 4031", false),
        ("FORBIDDEN", false),
        (
            "extract failed for 'forbidden kingdom trailer': connection timeout",
            false,
        ),
        ("HTTP 400: malformed request", false),
        ("HTTP 402: free credits exhausted", true),
        ("HTTP 503: upstream unavailable", true),
        ("HTTP 404: not found", false),
        (
            "Keyless Firecrawl search failed: HTTP 403: your IP address looks suspicious",
            true,
        ),
        ("HTTP 400: invalid query 'http 503'", false),
        ("HTTP 422: query contains 'status=500'", false),
        ("search failed for 'HTTP 503 error codes': timeout", false),
        ("error: 500 results max exceeded", false),
        (
            "Keyless Exa search failed: HTTP 400: invalid query 'http 403'",
            false,
        ),
        ("", false),
    ] {
        assert_eq!(
            keyless::search_failover_eligible(message),
            expected,
            "{message}"
        );
    }
}

#[tokio::test]
async fn keyless_keenable_relays_the_targets_origin_reason() {
    let (url, _) = serve(|path, _| {
        assert_eq!(path, "/v1/fetch/public");
        (404, json!({"message": "The page does not exist"}))
    })
    .await;
    let mut config = pinned("keenable");
    config.keyless_fallback = true;
    let web = tool(Settings {
        config,
        keenable_url: Some(url),
        ..Settings::default()
    });
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert_eq!(
        value["results"][0]["error"],
        "HTTP 404 from origin: The page does not exist"
    );
}

#[tokio::test]
async fn xai_annotation_ranges_are_character_based_and_citations_are_the_last_fallback() {
    let (url, _) = serve(|_, body| {
        let prompt = body["input"][0]["content"].as_str().unwrap_or("");
        if prompt.contains("citations") {
            return (
                200,
                json!({
                    "output": [{"type": "message", "content": [{
                        "type": "output_text",
                        "text": "no JSON here",
                        "annotations": [{"type": "other", "url": "https://ignored.test"}],
                    }]}],
                    "citations": [" https://a.test ", "", "https://b.test", "https://c.test"]
                }),
            );
        }
        let text = format!("{}START{}", "α".repeat(210), "TAIL");
        (
            200,
            json!({"output": [{"type": "message", "content": [{
                "type": "output_text",
                "text": text,
                "annotations": [
                    {"type": "url_citation", "url": "https://x.ai/about", "start_index": 210, "end_index": 215},
                    {"type": "url_citation", "url": "https://x.ai/about", "start_index": 0, "end_index": 3},
                    {"type": "url_citation", "url": "https://docs.x.ai", "start_index": 0, "end_index": 9999}
                ]
            }]}]}),
        )
    })
    .await;
    let settings = || Settings {
        config: pinned("xai"),
        xai_api_key: Some("k".into()),
        xai_base_url: Some(format!("{url}/v1")),
        ..Settings::default()
    };
    let value = parse(
        &tool(settings())
            .search(&json!({"query": "annotations"}))
            .await,
    );
    let rows = value["data"]["web"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["url"], "https://x.ai/about");
    assert_eq!(rows[0]["description"], "α".repeat(200));
    assert_eq!(rows[1]["url"], "https://docs.x.ai");
    assert_eq!(rows[1]["description"], "");
    assert_eq!(rows[1]["position"], 2);

    let value = parse(
        &tool(settings())
            .search(&json!({"query": "citations"}))
            .await,
    );
    let rows = value["data"]["web"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["url"], "https://a.test");
    assert_eq!(rows[1]["url"], "https://b.test");
    assert_eq!(rows[2]["url"], "https://c.test");
    assert_eq!(rows[0]["position"], 1);
}

static XAI_REFRESH_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

fn xai_401_then_success(path: &str, _: &Value) -> (u16, Value) {
    if path != "/v1/responses" {
        return (404, json!({}));
    }
    let attempt = XAI_REFRESH_ATTEMPTS.fetch_add(1, Ordering::SeqCst);
    if attempt == 0 {
        return (401, json!({"error": "unauthorized"}));
    }
    let text = "{\"results\":[{\"title\":\"Fresh\",\"url\":\"https://x.ai/fresh\",\"description\":\"ok\"}]}";
    (
        200,
        json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": text}]}]}),
    )
}

static XAI_NO_REFRESH_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

fn xai_always_401(path: &str, _: &Value) -> (u16, Value) {
    let _ = path;
    XAI_NO_REFRESH_ATTEMPTS.fetch_add(1, Ordering::SeqCst);
    (401, json!({"error": "unauthorized"}))
}

#[tokio::test]
async fn xai_oauth_401_forces_refresh_and_retries_once() {
    let (api, api_calls) = serve(xai_401_then_success).await;
    let (token, token_calls) = serve(|path, _| {
        if path == "/oauth/token" {
            (
                200,
                json!({
                    "access_token": "fresh-token",
                    "refresh_token": "rotated-refresh",
                    "expires_in": 3600,
                    "token_type": "Bearer"
                }),
            )
        } else {
            (404, json!({}))
        }
    })
    .await;
    let profile = tempfile::tempdir().unwrap();
    let endpoint = format!("{token}/oauth/token");
    std::fs::write(
        profile.path().join("auth.json"),
        json!({
            "providers": {
                "xai-oauth": {
                    "tokens": {
                        "access_token": "stale-token",
                        "refresh_token": "first-refresh"
                    },
                    "base_url": "https://api.x.ai/v1",
                    "token_endpoint": endpoint,
                    "discovery": {"token_endpoint": endpoint}
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let web = tool(Settings {
        config: pinned("xai"),
        profile: Some(profile.path().to_path_buf()),
        xai_api_key: Some("stale-token".into()),
        xai_base_url: Some(format!("{api}/v1")),
        xai_oauth: true,
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "after refresh"})).await);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["data"]["web"][0]["url"], "https://x.ai/fresh");
    {
        let calls = api_calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            header(&calls[0], "authorization").as_deref(),
            Some("Bearer stale-token")
        );
        assert_eq!(
            header(&calls[1], "authorization").as_deref(),
            Some("Bearer fresh-token")
        );
    }
    let tokens = token_calls.lock().unwrap();
    assert_eq!(tokens.len(), 1);
    assert_eq!(tokens[0].target, "/oauth/token");
    let stored: Value =
        serde_json::from_str(&std::fs::read_to_string(profile.path().join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(
        stored["providers"]["xai-oauth"]["tokens"]["access_token"],
        "fresh-token"
    );
    assert_eq!(
        stored["providers"]["xai-oauth"]["tokens"]["refresh_token"],
        "rotated-refresh"
    );
}

#[tokio::test]
async fn xai_env_key_401_does_not_refresh_or_retry() {
    let (api, api_calls) = serve(xai_always_401).await;
    let web = tool(Settings {
        config: pinned("xai"),
        xai_api_key: Some("paid-key".into()),
        xai_base_url: Some(format!("{api}/v1")),
        xai_oauth: false,
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q"})).await);
    assert_eq!(value["success"], false);
    assert!(value["error"].as_str().unwrap().contains("HTTP 401"));
    assert_eq!(api_calls.lock().unwrap().len(), 1);
    assert_eq!(XAI_NO_REFRESH_ATTEMPTS.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn xai_json_fields_use_python_string_conversion() {
    let (url, _) = serve(|_, _| {
        let text = json!({"results": [
            {"title": null, "url": "https://ok.test", "description": true},
            {"title": 42, "url": "https://second.test", "description": null}
        ]})
        .to_string();
        (
            200,
            json!({"output": [{"type": "message", "content": [{
                "type": "output_text",
                "text": text
            }]}]}),
        )
    })
    .await;
    let web = tool(Settings {
        config: pinned("xai"),
        xai_api_key: Some("k".into()),
        xai_base_url: Some(format!("{url}/v1")),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q"})).await);
    let rows = value["data"]["web"].as_array().unwrap();
    assert_eq!(rows[0]["title"], "None");
    assert_eq!(rows[0]["description"], "True");
    assert_eq!(rows[1]["title"], "42");
    assert_eq!(rows[1]["description"], "None");
}

#[tokio::test]
async fn extract_cache_keys_results_by_their_reported_source_url_not_position() {
    const SECOND: &str = "https://93.184.216.34/second";
    let (url, calls) = serve(|_, _| {
        (
            200,
            json!({"results": [{"url": SECOND, "title": "Second", "raw_content": "second page"}]}),
        )
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache").join("web");
    let settings = Settings {
        config: WebConfig {
            backend: "tavily".to_owned(),
            cache_enabled: true,
            keyless_fallback: false,
            keyless_rescue: false,
            ..WebConfig::default()
        },
        tavily_key: Some("k".into()),
        tavily_url: Some(url),
        cache_dir: Some(cache_dir.clone()),
        ..Settings::default()
    };
    let web = Web::with_settings(settings.clone());
    let _ = web
        .extract(&json!({"urls": ["https://93.184.216.34/first", SECOND]}))
        .await;
    assert_eq!(calls.lock().unwrap().len(), 1);
    let index: Value = serde_json::from_str(
        &std::fs::read_to_string(cache_dir.join("extract-index.json")).unwrap(),
    )
    .unwrap();
    let entries = index.as_object().unwrap();
    assert_eq!(entries.len(), 1);
    let entry = entries.values().next().unwrap();
    assert_eq!(entry["url"], SECOND);
    assert!(cache::get(&settings.config, &cache_dir, SECOND, "tavily").is_some());
}

#[tokio::test]
async fn keyless_firecrawl_redirect_caches_under_the_requested_url_and_records_final_url() {
    const MOVED: &str = "https://93.184.216.35/final";
    let (url, calls) = serve(|path, _| {
        assert_eq!(path, "/v2/scrape");
        (
            200,
            json!({"success": true, "data": {
                "markdown": "moved page",
                "metadata": {"title": "Moved", "url": MOVED, "statusCode": 200}
            }}),
        )
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache").join("web");
    let mut config = pinned("firecrawl");
    config.keyless_fallback = true;
    config.keyless_rescue = true;
    config.cache_enabled = true;
    let settings = Settings {
        config,
        firecrawl_cloud_url: Some(url),
        cache_dir: Some(cache_dir.clone()),
        ..Settings::default()
    };
    let web = Web::with_settings(settings);
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert_eq!(value["results"][0]["url"], MOVED);
    assert_eq!(value["results"][0]["content"], "moved page");
    let index: Value = serde_json::from_str(
        &std::fs::read_to_string(cache_dir.join("extract-index.json")).unwrap(),
    )
    .unwrap();
    let entry = index.as_object().unwrap().values().next().unwrap();
    assert_eq!(entry["url"], PAGE);
    assert_eq!(entry["final_url"], MOVED);
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn managed_firecrawl_selection_outranks_direct_firecrawl_credentials() {
    let (direct, direct_calls) = serve(|_, _| {
        (
            200,
            json!({"success": true, "data": {"markdown": "direct", "metadata": {"url": PAGE}}}),
        )
    })
    .await;
    let (gateway, gateway_calls) = serve(|path, _| {
        assert_eq!(path, "/v2/scrape");
        (
            200,
            json!({"success": true, "data": {"markdown": "managed", "metadata": {"url": PAGE}}}),
        )
    })
    .await;
    let web = tool(Settings {
        config: pinned("nous"),
        api_key: Some("direct-key".into()),
        api_url: Some(direct),
        nous_token: Some("nous-token".into()),
        firecrawl_gateway_url: Some(gateway),
        nous_entitlement: Some(true),
        ..Settings::default()
    });
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert_eq!(value["results"][0]["content"], "managed");
    assert_eq!(direct_calls.lock().unwrap().len(), 0);
    let calls = gateway_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        header(&calls[0], "authorization").unwrap(),
        "Bearer nous-token"
    );
}

#[tokio::test]
async fn extract_timeout_triggers_the_one_shot_keyless_rescue() {
    let (hanging, _) = super::tests::hang().await;
    let (ring, ring_calls) = serve(|path, _| {
        assert_eq!(path, "/v2/scrape");
        (
            200,
            json!({"success": true, "data": {
                "markdown": "rescued page",
                "metadata": {"title": "Rescued", "url": PAGE, "statusCode": 200}
            }}),
        )
    })
    .await;
    let mut config = pinned("firecrawl");
    config.keyless_fallback = true;
    config.keyless_rescue = true;
    config.extract_timeout_secs = 0.1;
    let web = Web::with_settings(Settings {
        api_key: Some("direct".into()),
        api_url: Some(hanging),
        firecrawl_cloud_url: Some(ring),
        config,
        ..Settings::default()
    });
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert_eq!(value["results"][0]["content"], "rescued page");
    assert_eq!(ring_calls.lock().unwrap().len(), 1);
}

#[test]
fn web_config_is_read_from_the_profile_config_file() {
    let profile = tempfile::tempdir().unwrap();
    std::fs::write(
        profile.path().join("config.yaml"),
        "web:\n  backend: tavily\n  extract_backend: exa\n",
    )
    .unwrap();
    let settings = Settings::from_env(Some(profile.path()));
    assert_eq!(settings.config.backend, "tavily");
    assert_eq!(settings.config.extract_backend, "exa");
    assert_eq!(settings.config.search_backend, "");
}

fn test_jwt(claims: Value) -> String {
    use base64::Engine as _;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let header = engine.encode(r#"{"alg":"none"}"#);
    let payload = engine.encode(claims.to_string());
    format!("{header}.{payload}.sig")
}

#[tokio::test]
async fn unentitled_nous_identity_gets_free_fast_search_but_billed_firecrawl_stays_closed() {
    let (url, calls) = serve(|path, _| match path {
        "/perplexity/search" => (503, json!({"error": "down"})),
        "/v2/search" => (
            200,
            json!({"success": true, "data": {"web": [
                {"title": "fallback", "url": "https://fallback.test", "description": "d"}
            ]}}),
        ),
        "/v2/scrape" => (
            200,
            json!({"success": true, "data": {"markdown": "page", "metadata": {"url": PAGE}}}),
        ),
        _ => (404, json!({})),
    })
    .await;
    let web = tool(Settings {
        config: WebConfig {
            backend: "nous".into(),
            keyless_fallback: false,
            keyless_rescue: false,
            cache_enabled: true,
            ..WebConfig::default()
        },
        nous_token: Some("guest-opaque-token".into()),
        perplexity_gateway_url: Some(format!("{url}/perplexity")),
        firecrawl_gateway_url: Some(url.clone()),
        nous_entitlement: Some(false),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q"})).await);
    assert_eq!(value["success"], false);
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert!(
        value["results"][0]["error"]
            .as_str()
            .unwrap()
            .contains("Nous Tool Gateway is not available"),
        "{value}"
    );
    let calls = calls.lock().unwrap();
    assert_eq!(
        calls.len(),
        1,
        "billed Firecrawl must not be called: {calls:?}"
    );
    assert_eq!(calls[0].target, "/perplexity/search");
    assert_eq!(calls[0].body["search_type"], "fast");
}

#[tokio::test]
async fn profile_jwt_and_portal_probe_entitlement_gate_billed_firecrawl() {
    let token = test_jwt(json!({
        "sub": "user-1",
        "paid_access": true,
        "exp": (chrono::Utc::now().timestamp() + 3600)
    }));
    let (url, _) = serve(|path, _| match path {
        "/v2/scrape" => (
            200,
            json!({"success": true, "data": {"markdown": "paid page", "metadata": {"url": PAGE}}}),
        ),
        _ => (404, json!({})),
    })
    .await;
    let profile = tempfile::tempdir().unwrap();
    let config = || WebConfig {
        backend: "nous".into(),
        keyless_fallback: false,
        keyless_rescue: false,
        cache_enabled: false,
        ..WebConfig::default()
    };
    std::fs::write(
        profile.path().join("auth.json"),
        json!({
            "providers": {"nous": {"access_token": token, "portal_base_url": "https://portal.test"}}
        })
        .to_string(),
    )
    .unwrap();
    let web = Web::with_settings(Settings {
        config: config(),
        profile: Some(profile.path().to_path_buf()),
        nous_token: Some(token.clone()),
        firecrawl_gateway_url: Some(url.clone()),
        ..Settings::default()
    });
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert_eq!(value["results"][0]["content"], "paid page");

    // An opaque account token falls back to the local Portal account probe before billing.
    let (portal_url, portal_calls) = serve(|path, _| match path {
        "/api/oauth/account" => (200, json!({"paid_service_access": {"allowed": true}})),
        "/v2/scrape" => (
            200,
            json!({"success": true, "data": {"markdown": "probed page", "metadata": {"url": PAGE}}}),
        ),
        _ => (404, json!({})),
    })
    .await;
    let profile = tempfile::tempdir().unwrap();
    let opaque = format!("opaque-account-token-{}", url.rsplit(':').next().unwrap());
    std::fs::write(
        profile.path().join("auth.json"),
        json!({
            "providers": {"nous": {"access_token": opaque, "portal_base_url": portal_url}}
        })
        .to_string(),
    )
    .unwrap();
    let web = Web::with_settings(Settings {
        config: config(),
        profile: Some(profile.path().to_path_buf()),
        nous_token: Some(opaque),
        firecrawl_gateway_url: Some(portal_url),
        ..Settings::default()
    });
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert_eq!(value["results"][0]["content"], "probed page");
    {
        let portal_calls = portal_calls.lock().unwrap();
        assert_eq!(portal_calls.len(), 2);
        assert_eq!(portal_calls[0].target, "/api/oauth/account");
        assert_eq!(portal_calls[1].target, "/v2/scrape");
    }

    // A negative portal probe fails closed: no billed Firecrawl request is made.
    let (denied_url, denied_calls) = serve(|path, _| match path {
        "/api/oauth/account" => (200, json!({"paid_service_access": {"allowed": false}})),
        "/v2/scrape" => (
            200,
            json!({"success": true, "data": {"markdown": "should not be fetched", "metadata": {"url": PAGE}}}),
        ),
        _ => (404, json!({})),
    })
    .await;
    let profile = tempfile::tempdir().unwrap();
    let opaque = format!(
        "opaque-denied-token-{}",
        denied_url.rsplit(':').next().unwrap()
    );
    std::fs::write(
        profile.path().join("auth.json"),
        json!({
            "providers": {"nous": {"access_token": opaque, "portal_base_url": denied_url}}
        })
        .to_string(),
    )
    .unwrap();
    let web = Web::with_settings(Settings {
        config: config(),
        profile: Some(profile.path().to_path_buf()),
        nous_token: Some(opaque),
        firecrawl_gateway_url: Some(denied_url),
        ..Settings::default()
    });
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert!(
        value["results"][0]["error"]
            .as_str()
            .unwrap()
            .contains("Nous Tool Gateway is not available"),
        "{value}"
    );
    let denied_calls = denied_calls.lock().unwrap();
    assert_eq!(denied_calls.len(), 1);
    assert_eq!(denied_calls[0].target, "/api/oauth/account");
}

#[test]
fn guest_disabled_hides_anonymous_nous_identity_from_web_routes() {
    let profile = tempfile::tempdir().unwrap();
    std::fs::write(
        profile.path().join("config.yaml"),
        "nous:\n  guest: false\n",
    )
    .unwrap();
    std::fs::write(
        profile.path().join("auth.json"),
        json!({
            "providers": {"nous": {
                "auth_method": "anonymous",
                "access_token": "guest-access-token",
                "connectors_token": {"access_token": "guest-connectors-token"}
            }}
        })
        .to_string(),
    )
    .unwrap();
    let state = managed::nous_state(Some(profile.path()));
    assert!(state.token.is_none());
    assert!(state.account_token.is_none());
    std::fs::write(profile.path().join("config.yaml"), "nous:\n  guest: true\n").unwrap();
    let state = managed::nous_state(Some(profile.path()));
    assert_eq!(state.token.as_deref(), Some("guest-access-token"));
    assert_eq!(state.account_token.as_deref(), Some("guest-access-token"));
}

#[tokio::test]
async fn perplexity_direct_and_managed_user_agent_uses_injected_version() {
    let (url, calls) = serve(|path, _| match path {
        "/search" | "/perplexity/search" => (
            200,
            json!({"results": [{"title": "T", "url": "https://t.test", "snippet": "S"}]}),
        ),
        _ => (404, json!({})),
    })
    .await;
    let direct = tool(Settings {
        config: pinned("perplexity"),
        perplexity_key: Some("pplx-test".into()),
        perplexity_url: Some(url.clone()),
        user_agent_version: Some("0.19.0".into()),
        ..Settings::default()
    });
    let value = parse(&direct.search(&json!({"query": "q"})).await);
    assert_eq!(value["success"], true);
    let managed = tool(Settings {
        config: WebConfig {
            backend: "nous".into(),
            keyless_fallback: false,
            keyless_rescue: false,
            ..WebConfig::default()
        },
        nous_token: Some("tok".into()),
        perplexity_gateway_url: Some(format!("{url}/perplexity")),
        firecrawl_gateway_url: Some(url),
        nous_entitlement: Some(false),
        user_agent_version: Some("0.19.0".into()),
        ..Settings::default()
    });
    let value = parse(&managed.search(&json!({"query": "q"})).await);
    assert_eq!(value["success"], true);
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        header(&calls[0], "user-agent").as_deref(),
        Some("HermesAgent/0.19.0")
    );
    assert_eq!(
        header(&calls[1], "user-agent").as_deref(),
        Some("HermesAgent/0.19.0")
    );
    assert_eq!(header(&calls[1], "x-pplx-integration"), None);
}

#[tokio::test]
async fn exa_and_parallel_sdk_missing_errors_match_upstream_wording() {
    let web = tool(Settings {
        config: pinned("exa"),
        exa_key: Some("exa-key".into()),
        exa_sdk_missing: Some("exa-py is not installed".into()),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q"})).await);
    assert_eq!(
        value,
        json!({"success": false, "error": "Exa SDK not installed: exa-py is not installed"})
    );
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert_eq!(
        value["results"][0]["error"],
        "Exa SDK not installed: exa-py is not installed"
    );
    let web = tool(Settings {
        config: pinned("parallel"),
        parallel_key: Some("par-key".into()),
        parallel_sdk_missing: Some("parallel-web is not installed".into()),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q"})).await);
    assert_eq!(
        value,
        json!({"success": false, "error": "Parallel SDK not installed: parallel-web is not installed"})
    );
    let value = parse(&web.extract(&json!({"urls": [PAGE]})).await);
    assert_eq!(
        value["results"][0]["error"],
        "Parallel SDK not installed: parallel-web is not installed"
    );
}

static EXA_TRANSIENT_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

fn exa_transient_then_ok(path: &str, _: &Value) -> (u16, Value) {
    if path != "/search" {
        return (404, json!({}));
    }
    if EXA_TRANSIENT_ATTEMPTS.fetch_add(1, Ordering::SeqCst) == 0 {
        return (503, json!({"error": "temporary"}));
    }
    (
        200,
        json!({"results": [{"url": "https://e.test", "title": "E", "highlights": ["ok"]}]}),
    )
}

#[tokio::test]
async fn exa_retries_transient_5xx_once_with_bounded_backoff_and_never_401() {
    let (url, calls) = serve(exa_transient_then_ok).await;
    let web = tool(Settings {
        config: pinned("exa"),
        exa_key: Some("exa-test".into()),
        exa_url: Some(url),
        sdk_retry_delay_ms: Some(0),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q"})).await);
    assert_eq!(value["success"], true);
    assert_eq!(value["data"]["web"][0]["description"], "ok");
    assert_eq!(calls.lock().unwrap().len(), 2);

    let (url, calls) = serve(|_, _| (401, json!({"error": "bad key"}))).await;
    let web = tool(Settings {
        config: pinned("exa"),
        exa_key: Some("exa-test".into()),
        exa_url: Some(url),
        sdk_retry_delay_ms: Some(0),
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "q"})).await);
    assert_eq!(
        value["error"],
        "Exa search failed: HTTP 401: {\"error\":\"bad key\"}"
    );
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[test]
fn xai_pool_round_robin_selection_rotates_rows() {
    let profile = tempfile::tempdir().unwrap();
    std::fs::write(
        profile.path().join("config.yaml"),
        "credential_pool_strategies:\n  xai-oauth: round_robin\n",
    )
    .unwrap();
    std::fs::write(
        profile.path().join("auth.json"),
        json!({
            "version": 1,
            "providers": {},
            "credential_pool": {"xai-oauth": [
                {"id": "row-a", "label": "a", "auth_type": "oauth", "priority": 0,
                 "source": "manual:device_code", "access_token": "token-a",
                 "refresh_token": "rt-a", "base_url": "https://api.x.ai/v1"},
                {"id": "row-b", "label": "b", "auth_type": "oauth", "priority": 1,
                 "source": "manual:device_code", "access_token": "token-b",
                 "refresh_token": "rt-b", "base_url": "https://api.x.ai/v1"}
            ]}
        })
        .to_string(),
    )
    .unwrap();
    let (first, _, oauth) = managed::xai_credentials(Some(profile.path()));
    let (second, _, _) = managed::xai_credentials(Some(profile.path()));
    let (third, _, _) = managed::xai_credentials(Some(profile.path()));
    assert!(oauth);
    assert_eq!(first.as_deref(), Some("token-a"));
    assert_eq!(second.as_deref(), Some("token-b"));
    assert_eq!(third.as_deref(), Some("token-a"));
}

static XAI_POOL_API_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

fn xai_pool_401_then_second_account(path: &str, _: &Value) -> (u16, Value) {
    if path != "/v1/responses" {
        return (404, json!({}));
    }
    let attempt = XAI_POOL_API_ATTEMPTS.fetch_add(1, Ordering::SeqCst);
    if attempt == 0 {
        return (401, json!({"error": "unauthorized"}));
    }
    let text = "{\"results\":[{\"title\":\"Recovered\",\"url\":\"https://x.ai/recovered\",\"description\":\"ok\"}]}";
    (
        200,
        json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": text}]}]}),
    )
}

#[derive(Clone)]
struct XaiPeerState {
    profile: std::path::PathBuf,
    calls: Calls,
    attempts: Arc<AtomicUsize>,
}

async fn xai_peer_handler(
    State(state): State<XaiPeerState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> (StatusCode, String) {
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    state.calls.lock().unwrap().push(Call {
        method: method.to_string(),
        target: uri.to_string(),
        headers,
        body,
    });
    if uri.path() == "/oauth/token" {
        // A sibling process wins the single-use refresh rotation and persists the rotated row
        // before our POST returns its consumed-token error.
        let path = state.profile.join("auth.json");
        let mut stored: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        if let Some(rows) = stored["credential_pool"]["xai-oauth"].as_array_mut() {
            for row in rows {
                if row["id"] == "row-a" {
                    row["access_token"] = json!("fresh-peer");
                    row["refresh_token"] = json!("rt-peer");
                }
            }
        }
        std::fs::write(&path, stored.to_string()).unwrap();
        return (
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid_grant"}).to_string(),
        );
    }
    if uri.path() == "/v1/responses" {
        if state.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            return (
                StatusCode::UNAUTHORIZED,
                json!({"error": "unauthorized"}).to_string(),
            );
        }
        let text = "{\"results\":[{\"title\":\"Peer rotated\",\"url\":\"https://x.ai/peer\",\"description\":\"ok\"}]}";
        return (
            StatusCode::OK,
            json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": text}]}]})
                .to_string(),
        );
    }
    (StatusCode::NOT_FOUND, "{}".to_owned())
}

#[tokio::test]
async fn xai_oauth_401_adopts_peer_rotated_pool_row_without_marking_dead() {
    let profile = tempfile::tempdir().unwrap();
    let calls = Calls::default();
    let attempts = Arc::new(AtomicUsize::new(0));
    let state = XaiPeerState {
        profile: profile.path().to_path_buf(),
        calls: Arc::clone(&calls),
        attempts,
    };
    let app = Router::new().fallback(xai_peer_handler).with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let api = format!("http://{address}");
    let endpoint = format!("{api}/oauth/token");
    std::fs::write(
        profile.path().join("auth.json"),
        json!({
            "version": 1,
            "providers": {},
            "credential_pool": {"xai-oauth": [
                {"id": "row-a", "label": "a", "auth_type": "oauth", "priority": 0,
                 "source": "manual:device_code", "access_token": "stale-a",
                 "refresh_token": "rt-a", "base_url": "https://api.x.ai/v1",
                 "token_endpoint": endpoint}
            ]}
        })
        .to_string(),
    )
    .unwrap();
    let web = tool(Settings {
        config: pinned("xai"),
        profile: Some(profile.path().to_path_buf()),
        xai_api_key: Some("stale-a".into()),
        xai_base_url: Some(format!("{api}/v1")),
        xai_oauth: true,
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "peer rotation"})).await);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["data"]["web"][0]["url"], "https://x.ai/peer");
    let calls = calls.lock().unwrap();
    assert_eq!(
        calls.len(),
        3,
        "{:?}",
        calls.iter().map(|c| &c.target).collect::<Vec<_>>()
    );
    assert_eq!(calls[0].target, "/v1/responses");
    assert_eq!(
        header(&calls[0], "authorization").as_deref(),
        Some("Bearer stale-a")
    );
    assert_eq!(calls[1].target, "/oauth/token");
    assert_eq!(calls[2].target, "/v1/responses");
    assert_eq!(
        header(&calls[2], "authorization").as_deref(),
        Some("Bearer fresh-peer")
    );
    let stored: Value =
        serde_json::from_str(&std::fs::read_to_string(profile.path().join("auth.json")).unwrap())
            .unwrap();
    let row = &stored["credential_pool"]["xai-oauth"][0];
    assert_eq!(row["access_token"], "fresh-peer");
    assert_eq!(row["refresh_token"], "rt-peer");
    assert_ne!(row["last_status"], "dead");
    assert_ne!(row["last_status"], "exhausted");
}

#[derive(Clone)]
struct XaiSingletonPeerState {
    profile: std::path::PathBuf,
    calls: Calls,
    attempts: Arc<AtomicUsize>,
}

async fn xai_singleton_peer_handler(
    State(state): State<XaiSingletonPeerState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> (StatusCode, String) {
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    state.calls.lock().unwrap().push(Call {
        method: method.to_string(),
        target: uri.to_string(),
        headers,
        body,
    });
    if uri.path() == "/oauth/token" {
        // A sibling process wins the singleton rotation and persists the refreshed tokens under
        // `providers.xai-oauth.tokens`, while the `manual:device_code` pool row stays stale.
        let path = state.profile.join("auth.json");
        let mut stored: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        stored["providers"]["xai-oauth"]["tokens"]["access_token"] = json!("fresh-singleton");
        stored["providers"]["xai-oauth"]["tokens"]["refresh_token"] = json!("rt-singleton");
        std::fs::write(&path, stored.to_string()).unwrap();
        return (
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid_grant"}).to_string(),
        );
    }
    if uri.path() == "/v1/responses" {
        if state.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            return (
                StatusCode::UNAUTHORIZED,
                json!({"error": "unauthorized"}).to_string(),
            );
        }
        let text = "{\"results\":[{\"title\":\"Singleton rotated\",\"url\":\"https://x.ai/singleton\",\"description\":\"ok\"}]}";
        return (
            StatusCode::OK,
            json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": text}]}]})
                .to_string(),
        );
    }
    (StatusCode::NOT_FOUND, "{}".to_owned())
}

#[tokio::test]
async fn xai_oauth_401_adopts_manual_device_code_singleton_rotation_without_marking_dead() {
    let profile = tempfile::tempdir().unwrap();
    let calls = Calls::default();
    let attempts = Arc::new(AtomicUsize::new(0));
    let state = XaiSingletonPeerState {
        profile: profile.path().to_path_buf(),
        calls: Arc::clone(&calls),
        attempts,
    };
    let app = Router::new()
        .fallback(xai_singleton_peer_handler)
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let api = format!("http://{address}");
    let endpoint = format!("{api}/oauth/token");
    std::fs::write(
        profile.path().join("auth.json"),
        json!({
            "version": 1,
            "providers": {
                "xai-oauth": {
                    "tokens": {
                        "access_token": "stale-singleton",
                        "refresh_token": "rt-singleton",
                        "token_type": "Bearer"
                    },
                    "token_endpoint": endpoint,
                    "base_url": "https://api.x.ai/v1"
                }
            },
            "credential_pool": {"xai-oauth": [
                {"id": "row-a", "label": "device_code", "auth_type": "oauth", "priority": 0,
                 "source": "manual:device_code", "access_token": "stale-singleton",
                 "refresh_token": "rt-singleton", "base_url": "https://api.x.ai/v1"}
            ]}
        })
        .to_string(),
    )
    .unwrap();
    let web = tool(Settings {
        config: pinned("xai"),
        profile: Some(profile.path().to_path_buf()),
        xai_api_key: Some("stale-singleton".into()),
        xai_base_url: Some(format!("{api}/v1")),
        xai_oauth: true,
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "singleton rotation"})).await);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["data"]["web"][0]["url"], "https://x.ai/singleton");
    let calls = calls.lock().unwrap();
    assert_eq!(
        calls.len(),
        3,
        "{:?}",
        calls.iter().map(|c| &c.target).collect::<Vec<_>>()
    );
    assert_eq!(calls[0].target, "/v1/responses");
    assert_eq!(
        header(&calls[0], "authorization").as_deref(),
        Some("Bearer stale-singleton")
    );
    assert_eq!(calls[1].target, "/oauth/token");
    assert_eq!(calls[2].target, "/v1/responses");
    assert_eq!(
        header(&calls[2], "authorization").as_deref(),
        Some("Bearer fresh-singleton")
    );
    let stored: Value =
        serde_json::from_str(&std::fs::read_to_string(profile.path().join("auth.json")).unwrap())
            .unwrap();
    let row = &stored["credential_pool"]["xai-oauth"][0];
    assert_ne!(row["last_status"], "dead");
    assert_ne!(row["last_status"], "exhausted");
    assert_eq!(
        stored["providers"]["xai-oauth"]["tokens"]["access_token"],
        "fresh-singleton"
    );
}

#[tokio::test]
async fn xai_oauth_401_failed_refresh_rotates_to_next_healthy_pool_row() {
    let (api, api_calls) = serve(xai_pool_401_then_second_account).await;
    let (token, token_calls) = serve(|path, _| {
        if path == "/oauth/token" {
            (400, json!({"error": "invalid_grant"}))
        } else {
            (404, json!({}))
        }
    })
    .await;
    let profile = tempfile::tempdir().unwrap();
    let endpoint = format!("{token}/oauth/token");
    std::fs::write(
        profile.path().join("auth.json"),
        json!({
            "version": 1,
            "providers": {},
            "credential_pool": {"xai-oauth": [
                {"id": "row-a", "label": "a", "auth_type": "oauth", "priority": 0,
                 "source": "manual:device_code", "access_token": "stale-a",
                 "refresh_token": "rt-a", "base_url": "https://api.x.ai/v1",
                 "token_endpoint": endpoint},
                {"id": "row-b", "label": "b", "auth_type": "oauth", "priority": 1,
                 "source": "manual:device_code", "access_token": "alive-b",
                 "refresh_token": "rt-b", "base_url": "https://api.x.ai/v1"}
            ]}
        })
        .to_string(),
    )
    .unwrap();
    let web = tool(Settings {
        config: pinned("xai"),
        profile: Some(profile.path().to_path_buf()),
        xai_api_key: Some("stale-a".into()),
        xai_base_url: Some(format!("{api}/v1")),
        xai_oauth: true,
        ..Settings::default()
    });
    let value = parse(&web.search(&json!({"query": "after failed refresh"})).await);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["data"]["web"][0]["url"], "https://x.ai/recovered");
    let calls = api_calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        header(&calls[0], "authorization").as_deref(),
        Some("Bearer stale-a")
    );
    assert_eq!(
        header(&calls[1], "authorization").as_deref(),
        Some("Bearer alive-b")
    );
    assert_eq!(token_calls.lock().unwrap().len(), 1);
    let stored: Value =
        serde_json::from_str(&std::fs::read_to_string(profile.path().join("auth.json")).unwrap())
            .unwrap();
    let rows = stored["credential_pool"]["xai-oauth"].as_array().unwrap();
    let a = rows.iter().find(|row| row["id"] == "row-a").unwrap();
    let b = rows.iter().find(|row| row["id"] == "row-b").unwrap();
    assert_eq!(a["last_status"], "dead");
    assert_eq!(b["access_token"], "alive-b");
}
