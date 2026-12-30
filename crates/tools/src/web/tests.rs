use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

use super::*;

type Seen = Arc<Mutex<Vec<(String, Option<String>, Value)>>>;

/// A local stand-in for the Firecrawl API. Scrape answers are keyed on the requested URL, which
/// is always a public literal address, so nothing is ever fetched from the network.
async fn mock() -> (String, Seen) {
    let seen = Seen::default();
    async fn record(seen: &Seen, path: &str, headers: &HeaderMap, body: &Value) {
        let auth = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        seen.lock()
            .unwrap()
            .push((path.to_owned(), auth, body.clone()));
    }
    async fn search(
        State(seen): State<Seen>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        record(&seen, "/v2/search", &headers, &body).await;
        if body["query"] == "boom" {
            return (
                StatusCode::PAYMENT_REQUIRED,
                Json(json!({"error": "out of credits"})),
            );
        }
        let web: Vec<Value> = (1..=8)
            .map(|n| json!({"url": format!("https://example.test/{n}"), "title": format!("T{n}"), "description": format!("D{n}")}))
            .collect();
        (
            StatusCode::OK,
            Json(json!({"success": true, "data": {"web": web}})),
        )
    }
    async fn scrape(
        State(seen): State<Seen>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        record(&seen, "/v2/scrape", &headers, &body).await;
        let url = body["url"].as_str().unwrap_or_default().to_owned();
        let payload = |markdown: String, meta: Value| {
            (
                StatusCode::OK,
                Json(json!({"success": true, "data": {"markdown": markdown, "metadata": meta}})),
            )
        };
        match url
            .split('?')
            .next()
            .unwrap_or_default()
            .rsplit('/')
            .next()
            .unwrap_or_default()
        {
            "ok" => payload(
                "# Hello\n\nbody text".to_owned(),
                json!({"title": "Hello page", "url": url, "statusCode": 200}),
            ),
            "long" => {
                let lines: Vec<String> = (0..2_000)
                    .map(|n| format!("line {n:04} of the page"))
                    .collect();
                payload(lines.join("\n"), json!({"title": "Long", "url": url}))
            }
            "missing" => payload(
                "not here".to_owned(),
                json!({"title": "404", "url": url, "statusCode": 404, "error": "Not Found"}),
            ),
            "image" => payload(
                "see ![logo](data:image/png;base64,AAAABBBB==) and ![real](https://e.test/a.png)"
                    .to_owned(),
                json!({"url": url}),
            ),
            "binary" => payload("PK\u{3}\u{4}garbage".to_owned(), json!({"url": url})),
            "secret" => payload(
                format!("token ghp_{} here", "Ab1c".repeat(5)),
                json!({"url": url}),
            ),
            "hop" => payload(
                "moved".to_owned(),
                json!({"title": "Hop", "url": "https://93.184.216.35/final"}),
            ),
            "redirect" => payload("moved".to_owned(), json!({"url": "http://127.0.0.1/admin"})),
            _ => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "scrape failed upstream"})),
            ),
        }
    }
    let app = Router::new()
        .route("/v2/search", post(search))
        .route("/v2/scrape", post(scrape))
        .with_state(Arc::clone(&seen));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}/"), seen)
}

/// A loopback API endpoint that records the request and never responds (timeout/cancel tests).
pub(super) async fn hang() -> (String, tokio::sync::oneshot::Receiver<()>) {
    #[derive(Clone)]
    struct Shared {
        hit: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    }
    async fn block(State(shared): State<Shared>) -> &'static str {
        if let Some(tx) = shared.hit.lock().unwrap().take() {
            let _ = tx.send(());
        }
        std::future::pending::<()>().await;
        ""
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    let app = Router::new()
        .route("/v2/search", post(block))
        .route("/v2/scrape", post(block))
        .with_state(Shared {
            hit: Arc::new(Mutex::new(Some(tx))),
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}/"), rx)
}

/// Tests asserting exact vendor requests keep the process-wide search memo out of the way.
fn uncached() -> WebConfig {
    WebConfig {
        cache_enabled: false,
        keyless_fallback: false,
        keyless_rescue: false,
        ..WebConfig::default()
    }
}

fn web(api_url: Option<String>, key: Option<&str>) -> Web {
    Web::with_settings(Settings {
        api_key: key.map(str::to_owned),
        api_url,
        allow_private: false,
        config: uncached(),
        ..Settings::default()
    })
}

fn parse(output: &str) -> Value {
    serde_json::from_str(output).unwrap()
}

#[test]
fn allow_private_resolution_matches_upstream() {
    use super::resolve_allow_private as resolve;
    assert!(!resolve(None, false));
    assert!(!resolve(Some(""), false));
    assert!(!resolve(Some("maybe"), false));
    assert!(resolve(Some(" YES "), false));
    assert!(resolve(Some("1"), false));
    assert!(resolve(None, true));
    assert!(resolve(Some("junk"), true));
    // An explicit false env value does not fall through to the config.
    assert!(!resolve(Some("false"), true));
    assert!(!resolve(Some("0"), true));
}

#[test]
fn schemas_match_upstream() {
    let search = search_definition();
    assert_eq!(search["name"], "web_search");
    assert_eq!(search["parameters"]["required"], json!(["query"]));
    assert_eq!(search["parameters"]["properties"]["limit"]["maximum"], 100);
    let extract = extract_definition();
    assert_eq!(extract["name"], "web_extract");
    assert_eq!(extract["parameters"]["properties"]["urls"]["maxItems"], 5);
    assert_eq!(
        extract["parameters"]["properties"]["char_limit"]["minimum"],
        2000
    );
}

#[tokio::test]
async fn search_returns_the_result_shape_and_honors_the_limit() {
    let (url, seen) = mock().await;
    let tool = web(Some(url), Some("fc-test-key"));
    let output = tool.search(&json!({"query": "rust", "limit": 3})).await;
    let value = parse(&output);
    assert_eq!(value["success"], true);
    let hits = value["data"]["web"].as_array().unwrap();
    assert_eq!(hits.len(), 3);
    assert_eq!(
        hits[0],
        json!({"url": "https://example.test/1", "title": "T1", "description": "D1"})
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].0, "/v2/search");
    assert_eq!(seen[0].1.as_deref(), Some("Bearer fc-test-key"));
    assert_eq!(seen[0].2, json!({"query": "rust", "limit": 10}));
}

#[tokio::test]
async fn search_limit_defaults_to_five_and_is_clamped() {
    let (url, seen) = mock().await;
    let tool = web(Some(url), None);
    assert_eq!(
        parse(&tool.search(&json!({"query": "q"})).await)["data"]["web"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    tool.search(&json!({"query": "q", "limit": 500})).await;
    tool.search(&json!({"query": "q", "limit": 0})).await;
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen[0].1, None,
        "keyless self-hosted calls send no credential"
    );
    assert_eq!(seen[1].2["limit"], 100);
    assert_eq!(seen[2].2["limit"], 10);
}

#[tokio::test]
async fn search_rejects_empty_queries_and_missing_credentials() {
    let tool = web(None, None);
    let empty = parse(&tool.search(&json!({"query": "  "})).await);
    assert_eq!(
        empty["error"],
        "web_search needs a non-empty 'query' string."
    );
    assert_eq!(empty["success"], false);
    let missing = parse(&tool.search(&json!({"query": "rust"})).await);
    let error = missing["error"].as_str().unwrap();
    assert!(
        error.starts_with(
            "Error searching web: Web tools are not configured. Set FIRECRAWL_API_KEY"
        )
    );
    assert!(error.contains("FIRECRAWL_API_URL"));
}

#[tokio::test]
async fn search_reports_backend_failures() {
    let (url, _) = mock().await;
    let output = web(Some(url), Some("k"))
        .search(&json!({"query": "boom"}))
        .await;
    let value = parse(&output);
    assert_eq!(value["success"], false);
    assert_eq!(
        value["error"],
        "Firecrawl search failed: HTTP 402: {\"error\":\"out of credits\"}"
    );
}

#[tokio::test]
async fn extract_returns_clean_content() {
    let (url, seen) = mock().await;
    let output = web(Some(url), Some("k"))
        .extract(&json!({"urls": ["https://93.184.216.34/ok"]}))
        .await;
    let value = parse(&output);
    assert_eq!(
        value["results"][0],
        json!({"url": "https://93.184.216.34/ok", "title": "Hello page", "content": "# Hello\n\nbody text", "error": null})
    );
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen[0].2,
        json!({"url": "https://93.184.216.34/ok", "formats": ["markdown"], "timeout": 60000})
    );
}

#[tokio::test]
async fn extract_blocks_private_addresses_without_fetching_them() {
    let (url, seen) = mock().await;
    let output = web(Some(url), Some("k"))
        .extract(&json!({"urls": [
            "http://127.0.0.1:8080/admin",
            "http://169.254.169.254/latest/meta-data",
            "http://localhost/",
            "https://93.184.216.34/ok",
        ]}))
        .await;
    let results = parse(&output)["results"].as_array().unwrap().clone();
    assert_eq!(results.len(), 4);
    for blocked in &results[..3] {
        assert_eq!(
            blocked["error"],
            "Blocked: URL targets a private or internal network address"
        );
        assert_eq!(blocked["content"], "");
    }
    assert_eq!(results[3]["error"], Value::Null);
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "only the public URL reached the backend"
    );
}

#[tokio::test]
async fn extract_blocks_redirects_into_private_space() {
    let (url, _) = mock().await;
    let output = web(Some(url), Some("k"))
        .extract(&json!({"urls": ["https://93.184.216.34/redirect"]}))
        .await;
    let entry = &parse(&output)["results"][0];
    assert_eq!(entry["url"], "http://127.0.0.1/admin");
    assert_eq!(
        entry["error"],
        "Blocked: URL targets a private or internal network address"
    );
    assert_eq!(entry["content"], "");
}

#[tokio::test]
async fn extract_refuses_the_whole_call_when_a_url_carries_a_secret() {
    let (url, seen) = mock().await;
    let key = format!("ghp_{}", "Ab1c".repeat(5));
    let output = web(Some(url), Some("k"))
        .extract(&json!({"urls": ["https://93.184.216.34/ok", format!("https://93.184.216.34/?t={key}")]}))
        .await;
    assert_eq!(
        parse(&output),
        json!({"success": false, "error": "Blocked: URL contains what appears to be an API key or token. Secrets must not be sent in URLs."})
    );
    let encoded = format!("https://93.184.216.34/?t=%67hp_{}", "Ab1c".repeat(5));
    let output = web(Some("http://unused.test/".to_owned()), None)
        .extract(&json!({"urls": [encoded]}))
        .await;
    assert_eq!(parse(&output)["success"], false);
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn extract_truncates_long_pages_with_a_footer() {
    let (url, _) = mock().await;
    let output = web(Some(url), Some("k"))
        .extract(&json!({"urls": ["https://93.184.216.34/long"], "char_limit": 3000}))
        .await;
    let content = parse(&output)["results"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(content.starts_with("line 0000 of the page\n"));
    assert!(content.contains("[... middle omitted — see footer ...]"));
    assert!(content.contains("[TRUNCATED]"));
    assert!(content.contains("total clean characters."));
    assert!(content.ends_with(&"─".repeat(29)));
    assert!(content.contains("line 1999 of the page"));
    assert!(content.chars().count() < 3_600);
}

#[tokio::test]
async fn extract_clamps_the_char_limit_and_keeps_whole_pages_whole() {
    let (url, _) = mock().await;
    let tool = web(Some(url), Some("k"));
    // 2,000 lines of 22 chars is ~46k chars, so the default 15k budget truncates...
    let defaulted = parse(
        &tool
            .extract(&json!({"urls": ["https://93.184.216.34/long"]}))
            .await,
    );
    let default_len = defaulted["results"][0]["content"]
        .as_str()
        .unwrap()
        .chars()
        .count();
    assert!((15_000..16_000).contains(&default_len), "{default_len}");
    // ...a budget below the 2k floor is raised to it, and a huge one returns the page whole.
    let floored = parse(
        &tool
            .extract(&json!({"urls": ["https://93.184.216.34/long"], "char_limit": 10}))
            .await,
    );
    let floored_len = floored["results"][0]["content"]
        .as_str()
        .unwrap()
        .chars()
        .count();
    assert!((2_000..2_700).contains(&floored_len), "{floored_len}");
    let whole = parse(
        &tool
            .extract(&json!({"urls": ["https://93.184.216.34/long"], "char_limit": 400_000}))
            .await,
    );
    assert!(
        !whole["results"][0]["content"]
            .as_str()
            .unwrap()
            .contains("[TRUNCATED]")
    );
}

#[tokio::test]
async fn extract_reports_origin_errors_binary_pages_and_images() {
    let (url, _) = mock().await;
    let tool = web(Some(url), Some("k"));
    let output = tool
        .extract(&json!({"urls": [
            "https://93.184.216.34/missing",
            "https://93.184.216.34/binary",
            "https://93.184.216.34/image",
            "https://93.184.216.34/other",
        ]}))
        .await;
    let results = parse(&output)["results"].as_array().unwrap().clone();
    assert_eq!(results[0]["error"], "HTTP 404 from origin: Not Found");
    assert_eq!(results[0]["content"], "not here");
    assert!(
        results[1]["error"]
            .as_str()
            .unwrap()
            .starts_with("URL returned binary content (ZIP archive), not a page.")
    );
    assert_eq!(results[1]["content"], "");
    assert_eq!(
        results[2]["content"],
        "see [IMAGE: logo] and ![real](https://e.test/a.png)"
    );
    assert_eq!(
        results[3]["error"],
        "HTTP 500: {\"error\":\"scrape failed upstream\"}"
    );
}

#[tokio::test]
async fn extract_masks_credentials_in_page_text() {
    let (url, _) = mock().await;
    let output = web(Some(url), Some("k"))
        .extract(&json!({"urls": ["https://93.184.216.34/secret"]}))
        .await;
    let content = parse(&output)["results"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!content.contains("Ab1cAb1c"));
    assert!(content.contains("«redacted:ghp_…»"));
}

#[tokio::test]
async fn extract_handles_invalid_items_and_missing_credentials() {
    let tool = web(None, None);
    let output = tool
        .extract(&json!({"urls": [42, {"href": "https://93.184.216.34/ok"}, ""]}))
        .await;
    let results = parse(&output)["results"].as_array().unwrap().clone();
    assert_eq!(
        results[0]["error"],
        "Invalid URL item at index 0: expected a URL string or an object with a string 'url' or 'href' field"
    );
    assert!(
        results[1]["error"]
            .as_str()
            .unwrap()
            .starts_with("Web tools are not configured.")
    );
    assert_eq!(results[1]["url"], "https://93.184.216.34/ok");
    assert!(
        results[2]["error"]
            .as_str()
            .unwrap()
            .starts_with("Invalid URL item at index 2")
    );

    assert_eq!(
        parse(&tool.extract(&json!({"urls": []})).await)["error"],
        "Content was inaccessible or not found"
    );
    assert_eq!(
        parse(
            &tool
                .extract(&json!({"urls": "https://93.184.216.34/ok"}))
                .await
        )["error"],
        "Content was inaccessible or not found"
    );
}

#[tokio::test]
async fn extract_reads_at_most_five_urls() {
    let (url, seen) = mock().await;
    let urls: Vec<String> = (0..8)
        .map(|n| format!("https://93.184.216.34/ok?n={n}"))
        .collect();
    let output = web(Some(url), Some("k"))
        .extract(&json!({"urls": urls}))
        .await;
    assert_eq!(parse(&output)["results"].as_array().unwrap().len(), 5);
    assert_eq!(seen.lock().unwrap().len(), 5);
}

#[test]
fn truncation_snaps_to_lines_and_counts_characters() {
    let page: String = (0..600).map(|n| format!("row {n}\n")).collect();
    let (text, truncated) = text::truncate(&page, 2_000);
    assert!(truncated);
    assert!(text.contains("\n\n[... middle omitted — see footer ...]\n\n"));
    assert!(text.contains("Showing "));
    let (whole, truncated) = text::truncate("short", 2_000);
    assert_eq!((whole.as_str(), truncated), ("short", false));
    assert_eq!(text::char_limit(Some(&json!(10))), 2_000);
    assert_eq!(text::char_limit(Some(&json!(9_999_999))), 500_000);
    assert_eq!(text::char_limit(Some(&json!("x"))), 15_000);
    assert_eq!(text::char_limit(None), 15_000);
}

#[test]
fn base64_images_become_placeholders() {
    assert_eq!(
        text::strip_base64_images(
            "a ![](data:image/png;base64,QUJD) b (data:image/gif;base64,QUJD) c data:image/jpeg;base64,QUJD"
        ),
        "a [IMAGE] b [IMAGE] c [IMAGE]"
    );
}

#[test]
fn long_errors_are_bounded() {
    let long = "x".repeat(3_000);
    let bounded = bounded(&long);
    assert_eq!(
        bounded.chars().count(),
        2_048 + "… [truncated]".chars().count()
    );
}

#[tokio::test]
async fn the_web_toolset_offers_both_tools_as_replay_safe_reads() {
    use hermes_contracts::ToolCall;
    use hermes_runtime::{ToolDispatcher, ToolEffect, ToolPreparation};

    let profile = tempfile::tempdir().unwrap();
    let tools = crate::Tools::new(false, &[crate::Toolset::WEB], None, profile.path());
    let names: Vec<String> = tools
        .definitions()
        .unwrap()
        .iter()
        .map(|definition| definition["function"]["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["web_search", "web_extract"]);
    let call = ToolCall {
        id: "c1".into(),
        name: "web_search".into(),
        arguments: json!({"query": "x"}),
    };
    assert!(matches!(
        tools.prepare(&call).unwrap(),
        ToolPreparation::Ready(ToolEffect::ReplaySafe)
    ));
}

#[test]
fn settings_come_from_the_environment_names_upstream_uses() {
    let none = Settings::default();
    assert!(!none.firecrawl_configured());
    assert_eq!(none.base().unwrap_err(), NOT_CONFIGURED);
    let cloud = Settings {
        api_key: Some("k".to_owned()),
        ..Settings::default()
    };
    assert_eq!(cloud.base().unwrap(), "https://api.firecrawl.dev");
    let hosted = Settings {
        api_url: Some("http://fc.internal:3002/".to_owned()),
        ..Settings::default()
    };
    assert_eq!(hosted.base().unwrap(), "http://fc.internal:3002");
}

fn with_policy(api_url: String, rules: &[&str]) -> Web {
    Web::with_settings(Settings {
        api_key: Some("k".to_owned()),
        api_url: Some(api_url),
        config: uncached(),
        policy: Some(policy::Policy {
            rules: rules
                .iter()
                .map(|rule| policy::Rule {
                    pattern: (*rule).to_owned(),
                    source: "config".to_owned(),
                })
                .collect(),
        }),
        ..Settings::default()
    })
}

#[tokio::test]
async fn extract_refuses_blocklisted_hosts_before_the_backend_is_called() {
    let (url, seen) = mock().await;
    let output = with_policy(url, &["93.184.216.34"])
        .extract(&json!({"urls": ["https://93.184.216.34/ok", "https://93.184.216.40/ok"]}))
        .await;
    let results = &parse(&output)["results"];
    assert_eq!(results[0]["content"], "");
    assert_eq!(
        results[0]["error"],
        "Blocked by website policy: '93.184.216.34' matched rule '93.184.216.34' from config"
    );
    assert_eq!(
        results[0]["blocked_by_policy"],
        json!({"host": "93.184.216.34", "rule": "93.184.216.34", "source": "config"})
    );
    assert!(results[1].get("blocked_by_policy").is_none());
    assert!(results[1]["content"].as_str().unwrap().contains("Hello"));
    let scraped: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(_, _, body)| body["url"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(scraped, ["https://93.184.216.40/ok"]);
}

#[tokio::test]
async fn extract_refuses_a_redirect_target_on_the_blocklist() {
    let (url, _) = mock().await;
    let output = with_policy(url, &["93.184.216.35"])
        .extract(&json!({"urls": ["https://93.184.216.34/hop"]}))
        .await;
    let entry = &parse(&output)["results"][0];
    assert_eq!(entry["url"], "https://93.184.216.35/final");
    assert_eq!(entry["title"], "Hop");
    assert_eq!(entry["content"], "");
    assert_eq!(entry["blocked_by_policy"]["rule"], "93.184.216.35");
}

fn cached(api_url: String, dir: &std::path::Path, policy: Option<policy::Policy>) -> Web {
    Web::with_settings(Settings {
        api_key: Some("k".to_owned()),
        api_url: Some(api_url),
        cache_dir: Some(dir.to_path_buf()),
        policy,
        ..Settings::default()
    })
}

fn calls(seen: &Seen, path: &str) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(seen_path, _, _)| seen_path == path)
        .count()
}

fn blocking(rule: &str) -> policy::Policy {
    policy::Policy {
        rules: vec![policy::Rule {
            pattern: rule.to_owned(),
            source: "config".to_owned(),
        }],
    }
}

fn index_of(dir: &std::path::Path) -> Value {
    let text = std::fs::read_to_string(dir.join("extract-index.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn body_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|item| item.unwrap().path())
        .filter(|path| path.to_string_lossy().ends_with(".cache.md"))
        .collect()
}

#[test]
fn limits_bucket_up_to_ten_twenty_fifty_and_a_hundred() {
    let buckets: Vec<usize> = [1, 10, 11, 20, 21, 50, 51, 100]
        .into_iter()
        .map(cache::bucket_limit)
        .collect();
    assert_eq!(buckets, [10, 10, 20, 20, 50, 50, 100, 100]);
}

#[tokio::test]
async fn search_memo_shares_bucketed_limits_and_normalized_queries() {
    let (url, seen) = mock().await;
    let tool = Web::with_settings(Settings {
        api_url: Some(url),
        ..Settings::default()
    });
    let first = parse(
        &tool
            .search(&json!({"query": "Memo  Share", "limit": 3}))
            .await,
    );
    assert_eq!(first["data"]["web"].as_array().unwrap().len(), 3);
    let second = parse(
        &tool
            .search(&json!({"query": " memo share ", "limit": 6}))
            .await,
    );
    assert_eq!(second["data"]["web"].as_array().unwrap().len(), 6);
    assert_eq!(calls(&seen, "/v2/search"), 1, "one paid call per bucket");
    assert_eq!(seen.lock().unwrap()[0].2["limit"], 10);
    tool.search(&json!({"query": "memo share", "limit": 30}))
        .await;
    assert_eq!(
        calls(&seen, "/v2/search"),
        2,
        "a larger bucket is a new key"
    );
}

#[tokio::test]
async fn search_memo_skips_failures_disabled_caches_and_expired_entries() {
    let (url, seen) = mock().await;
    let tool = Web::with_settings(Settings {
        api_url: Some(url.clone()),
        ..Settings::default()
    });
    tool.search(&json!({"query": "boom"})).await;
    tool.search(&json!({"query": "boom"})).await;
    assert_eq!(calls(&seen, "/v2/search"), 2, "failures are not memoized");

    let off = Web::with_settings(Settings {
        api_url: Some(url.clone()),
        config: uncached(),
        ..Settings::default()
    });
    off.search(&json!({"query": "memo off"})).await;
    off.search(&json!({"query": "memo off"})).await;
    assert_eq!(calls(&seen, "/v2/search"), 4);

    let expiring = Web::with_settings(Settings {
        api_url: Some(url),
        config: WebConfig {
            cache_ttl_secs: 0,
            ..WebConfig::default()
        },
        ..Settings::default()
    });
    expiring.search(&json!({"query": "memo ttl"})).await;
    expiring.search(&json!({"query": "memo ttl"})).await;
    assert_eq!(calls(&seen, "/v2/search"), 6);
}

#[tokio::test]
async fn extract_cache_serves_the_second_call_and_lays_out_the_profile_cache() {
    let (url, seen) = mock().await;
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache").join("web");
    let tool = cached(url, &cache_dir, None);
    let args = json!({"urls": ["https://93.184.216.34/ok"]});
    let first = parse(&tool.extract(&args).await);
    let second = parse(&tool.extract(&args).await);
    assert_eq!(first, second);
    assert_eq!(second["results"][0]["title"], "Hello page");
    assert_eq!(second["results"][0]["content"], "# Hello\n\nbody text");
    assert_eq!(calls(&seen, "/v2/scrape"), 1);

    let index = index_of(&cache_dir);
    let entries = index.as_object().unwrap();
    assert_eq!(entries.len(), 1);
    let (digest, entry) = entries.iter().next().unwrap();
    assert_eq!(digest.len(), 16);
    let file = entry["file"].as_str().unwrap();
    assert!(file.ends_with(&format!("93.184.216.34-{digest}.cache.md")));
    assert_eq!(
        std::fs::read_to_string(file).unwrap(),
        "# Hello\n\nbody text"
    );
    assert_eq!(entry["url"], "https://93.184.216.34/ok");
    assert_eq!(entry["content_sha256"].as_str().unwrap().len(), 64);
    assert!(entry.get("final_url").is_none());
    assert_eq!(cache::cache_dir(dir.path()), cache_dir);
}

#[tokio::test]
async fn extract_cache_ignores_errors_local_hosts_exempt_hosts_and_expiry() {
    let (url, seen) = mock().await;
    let dir = tempfile::tempdir().unwrap();
    let tool = cached(url.clone(), dir.path(), None);
    for _ in 0..2 {
        tool.extract(&json!({"urls": ["https://93.184.216.34/missing"]}))
            .await;
    }
    assert_eq!(
        calls(&seen, "/v2/scrape"),
        2,
        "origin errors are not cached"
    );

    let private = Web::with_settings(Settings {
        api_key: Some("k".to_owned()),
        api_url: Some(url.clone()),
        allow_private: true,
        cache_dir: Some(dir.path().to_path_buf()),
        ..Settings::default()
    });
    for _ in 0..2 {
        private
            .extract(&json!({"urls": ["http://127.0.0.1:9/ok"]}))
            .await;
    }
    assert_eq!(
        calls(&seen, "/v2/scrape"),
        4,
        "loopback pages are not cached"
    );

    let exempt = Web::with_settings(Settings {
        api_key: Some("k".to_owned()),
        api_url: Some(url.clone()),
        cache_dir: Some(dir.path().to_path_buf()),
        config: WebConfig {
            cache_exempt_hosts: vec!["*.184.216.34".to_owned()],
            ..WebConfig::default()
        },
        ..Settings::default()
    });
    for _ in 0..2 {
        exempt
            .extract(&json!({"urls": ["https://93.184.216.34/ok"]}))
            .await;
    }
    assert_eq!(calls(&seen, "/v2/scrape"), 6, "exempt hosts fetch live");

    let expiring = Web::with_settings(Settings {
        api_key: Some("k".to_owned()),
        api_url: Some(url),
        cache_dir: Some(dir.path().to_path_buf()),
        config: WebConfig {
            cache_ttl_secs: 0,
            ..WebConfig::default()
        },
        ..Settings::default()
    });
    for _ in 0..2 {
        expiring
            .extract(&json!({"urls": ["https://93.184.216.34/ok"]}))
            .await;
    }
    assert_eq!(calls(&seen, "/v2/scrape"), 8);
}

#[tokio::test]
async fn extract_cache_reruns_the_blocklist_on_hits_and_their_final_urls() {
    let (url, seen) = mock().await;
    let dir = tempfile::tempdir().unwrap();
    let args = json!({"urls": ["https://93.184.216.34/ok", "https://93.184.216.34/hop"]});
    let warm = parse(&cached(url.clone(), dir.path(), None).extract(&args).await);
    assert_eq!(warm["results"][1]["url"], "https://93.184.216.35/final");
    assert_eq!(calls(&seen, "/v2/scrape"), 2);
    let index = index_of(dir.path());
    let finals: Vec<&str> = index
        .as_object()
        .unwrap()
        .values()
        .filter_map(|entry| entry["final_url"].as_str())
        .collect();
    assert_eq!(finals, ["https://93.184.216.35/final"]);

    // Unchanged policy: both come from disk, the redirector under its requested URL.
    let hit = parse(&cached(url.clone(), dir.path(), None).extract(&args).await);
    assert_eq!(calls(&seen, "/v2/scrape"), 2);
    assert_eq!(hit["results"][1]["url"], "https://93.184.216.34/hop");
    assert_eq!(hit["results"][1]["content"], "moved");

    // A blocklist added after caching still bites: a hit whose recorded final URL is now
    // blocked becomes a miss, and the live fetch refuses the redirect.
    let blocked = parse(
        &cached(url.clone(), dir.path(), Some(blocking("93.184.216.35")))
            .extract(&args)
            .await,
    );
    assert_eq!(calls(&seen, "/v2/scrape"), 3);
    assert_eq!(blocked["results"][0]["content"], "# Hello\n\nbody text");
    assert_eq!(
        blocked["results"][1]["blocked_by_policy"]["host"],
        "93.184.216.35"
    );
    assert_eq!(blocked["results"][1]["content"], "");

    // The requested host itself is refused before any lookup.
    let refused = parse(
        &cached(url, dir.path(), Some(blocking("93.184.216.34")))
            .extract(&args)
            .await,
    );
    assert_eq!(calls(&seen, "/v2/scrape"), 3);
    assert_eq!(
        refused["results"][0]["blocked_by_policy"]["host"],
        "93.184.216.34"
    );
}

#[tokio::test]
async fn search_cancellation_and_timeouts_stop_pending_http_requests() {
    let (url, hit) = hang().await;
    let tool = web(Some(url.clone()), Some("k"));
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let task = tokio::spawn(async move {
        tool.search_cancelled(&json!({"query": "q"}), Some(&token))
            .await
    });
    hit.await.unwrap();
    cancel.cancel();
    let output = tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await
        .expect("cancelled search must return promptly")
        .unwrap();
    assert_eq!(
        parse(&output),
        json!({"error": "Interrupted", "success": false})
    );

    let pre_cancelled = CancellationToken::new();
    pre_cancelled.cancel();
    let output = web(None, None)
        .search_cancelled(&json!({"query": "q"}), Some(&pre_cancelled))
        .await;
    assert_eq!(
        parse(&output),
        json!({"error": "Interrupted", "success": false})
    );

    // web_extract interruption returns per-URL Interrupted entries without caching.
    let (url, hit) = hang().await;
    let dir = tempfile::tempdir().unwrap();
    let tool = cached(url, dir.path(), None);
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let task = tokio::spawn(async move {
        tool.extract_cancelled(&json!({"urls": ["https://93.184.216.34/ok"]}), Some(&token))
            .await
    });
    hit.await.unwrap();
    cancel.cancel();
    let output = tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await
        .expect("cancelled extract must return promptly")
        .unwrap();
    let results = &parse(&output)["results"];
    assert_eq!(results[0]["error"], "Interrupted");
    assert_eq!(results[0]["content"], "");
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());

    // A configured extract_timeout bounds a hanging backend with per-URL timeout errors.
    let (url, _) = hang().await;
    let mut config = uncached();
    config.extract_timeout_secs = 0.1;
    let tool = Web::with_settings(Settings {
        api_key: Some("k".to_owned()),
        api_url: Some(url),
        config,
        ..Settings::default()
    });
    let started = std::time::Instant::now();
    let output = tool
        .extract(&json!({"urls": [
            "https://93.184.216.34/one",
            "https://93.184.216.34/two",
        ]}))
        .await;
    let results = parse(&output)["results"].as_array().unwrap().clone();
    assert_eq!(results.len(), 2);
    for result in results {
        let error = result["error"].as_str().unwrap();
        assert!(error.contains("Extract timed out after"), "{error}");
        assert!(error.contains("via firecrawl"), "{error}");
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(2));

    // timeout 0 disables the cap (fast backend still succeeds).
    let (url, _) = mock().await;
    let mut config = uncached();
    config.extract_timeout_secs = 0.0;
    let tool = Web::with_settings(Settings {
        api_key: Some("k".to_owned()),
        api_url: Some(url),
        config,
        ..Settings::default()
    });
    let output = parse(
        &tool
            .extract(&json!({"urls": ["https://93.184.216.34/ok"]}))
            .await,
    );
    assert_eq!(output["results"][0]["content"], "# Hello\n\nbody text");
}

#[tokio::test]
async fn extract_uses_configured_char_limit_and_stores_the_full_text() {
    let (url, _) = mock().await;
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache").join("web");
    let tool = Web::with_settings(Settings {
        api_key: Some("k".to_owned()),
        api_url: Some(url),
        cache_dir: Some(cache_dir.clone()),
        config: WebConfig {
            extract_char_limit: 2_500,
            keyless_fallback: false,
            keyless_rescue: false,
            ..WebConfig::default()
        },
        ..Settings::default()
    });
    let output = parse(
        &tool
            .extract(&json!({"urls": ["https://93.184.216.34/long"]}))
            .await,
    );
    let content = output["results"][0]["content"].as_str().unwrap();
    assert!(content.contains("[TRUNCATED]"));
    assert!(content.chars().count() < 3_600);
    let path_line = content
        .lines()
        .find(|line| line.starts_with("Full text saved to: "))
        .expect("footer carries the stored path");
    let stored_path = path_line
        .strip_prefix("Full text saved to: ")
        .unwrap()
        .trim();
    assert!(stored_path.ends_with(".md") && !stored_path.ends_with(".cache.md"));
    let stored = std::fs::read_to_string(stored_path).unwrap();
    assert!(stored.contains("line 0000 of the page"));
    assert!(stored.contains("line 1999 of the page"));
    assert!(content.contains(&format!(
        "To read the omitted middle: read_file path=\"{stored_path}\" offset="
    )));

    // An explicit caller budget wins over the configured default.
    let output = parse(
        &tool
            .extract(&json!({
                "urls": ["https://93.184.216.34/long"],
                "char_limit": 400_000,
            }))
            .await,
    );
    assert!(
        !output["results"][0]["content"]
            .as_str()
            .unwrap()
            .contains("[TRUNCATED]")
    );

    // Stored full text is bounded to MAX_STORED_TEXT_CHARS with a marker.
    let huge = "x".repeat(2_000_010);
    let path = cache::store_full_text(&cache_dir, "https://93.184.216.34/huge", &huge).unwrap();
    let stored = std::fs::read_to_string(path).unwrap();
    assert!(stored.chars().count() <= 2_000_000 + 200);
    assert!(stored.contains("stored copy truncated"));
}

#[tokio::test]
async fn extract_without_a_cache_dir_keeps_the_could_not_store_footer() {
    let (url, _) = mock().await;
    let output = web(Some(url), Some("k"))
        .extract(&json!({"urls": ["https://93.184.216.34/long"], "char_limit": 3000}))
        .await;
    let content = parse(&output)["results"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(content.contains("Full text could not be stored;"));
}

#[tokio::test]
async fn extract_refuses_a_policy_blocked_redirect_without_keyless_rescue() {
    let (direct, _) = mock().await;
    let (ring, ring_seen) = mock().await;
    let mut config = uncached();
    config.keyless_fallback = true;
    config.keyless_rescue = true;
    let tool = Web::with_settings(Settings {
        api_key: Some("k".to_owned()),
        api_url: Some(direct),
        firecrawl_cloud_url: Some(ring),
        policy: Some(blocking("93.184.216.35")),
        config,
        ..Settings::default()
    });
    let output = parse(
        &tool
            .extract(&json!({"urls": ["https://93.184.216.34/hop"]}))
            .await,
    );
    let entry = &output["results"][0];
    assert_eq!(entry["blocked_by_policy"]["host"], "93.184.216.35");
    assert_eq!(entry["content"], "");
    assert_eq!(
        ring_seen.lock().unwrap().len(),
        0,
        "intentional policy blocks are never rescued"
    );
}

#[tokio::test]
async fn search_subset_toolset_offers_only_web_search() {
    let profile = tempfile::tempdir().unwrap();
    let tools = crate::Tools::new(false, &[crate::Toolset::SEARCH], None, profile.path());
    let names: Vec<String> = tools
        .definitions()
        .unwrap()
        .iter()
        .map(|definition| definition["function"]["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["web_search"]);
    let web = crate::Tools::new(false, &[crate::Toolset::WEB], None, profile.path());
    let names: Vec<String> = web
        .definitions()
        .unwrap()
        .iter()
        .map(|definition| definition["function"]["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["web_search", "web_extract"]);
    assert!(crate::registry::toolset_names().any(|name| name == "search"));
}

#[tokio::test]
async fn extract_cache_serves_only_the_body_its_entry_was_recorded_for() {
    let (url, seen) = mock().await;
    let dir = tempfile::tempdir().unwrap();
    let tool = cached(url, dir.path(), None);
    let hop = json!({"urls": ["https://93.184.216.34/hop"]});
    tool.extract(&hop).await;
    let files = body_files(dir.path());
    assert_eq!(files.len(), 1);
    std::fs::write(&files[0], "tampered").unwrap();
    // The entry carries a final URL, so its body digest must match: a mismatch is a miss.
    let output = parse(&tool.extract(&hop).await);
    assert_eq!(output["results"][0]["content"], "moved");
    assert_eq!(calls(&seen, "/v2/scrape"), 2);
}

#[tokio::test]
async fn web_tools_debug_records_search_and_extract_call_payloads() {
    let (url, _) = mock().await;
    let logs = tempfile::tempdir().unwrap();
    let tool = Web::with_settings(Settings {
        api_key: Some("k".to_owned()),
        api_url: Some(url),
        config: uncached(),
        ..Settings::default()
    })
    .with_debug_log_dir(logs.path());
    let search = parse(
        &tool
            .search(&json!({"query": "rust ownership", "limit": 2}))
            .await,
    );
    assert_eq!(search["success"], true);
    assert_eq!(search["data"]["web"].as_array().unwrap().len(), 2);
    let extract = parse(
        &tool
            .extract(&json!({
                "urls": ["https://93.184.216.34/ok"],
                "char_limit": 10000
            }))
            .await,
    );
    assert_eq!(extract["results"][0]["title"], "Hello page");

    let files: Vec<std::path::PathBuf> = std::fs::read_dir(logs.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("web_tools_debug_") && name.ends_with(".json"))
        })
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(&files[0]).unwrap()).unwrap();
    assert_eq!(stored["debug_enabled"], true);
    assert_eq!(stored["total_calls"], 2);
    let search_call = &stored["tool_calls"][0];
    assert_eq!(search_call["tool_name"], "web_search_tool");
    assert_eq!(search_call["parameters"]["query"], "rust ownership");
    assert_eq!(search_call["parameters"]["limit"], 2);
    assert_eq!(search_call["results_count"], 2);
    assert_eq!(search_call["error"], Value::Null);
    assert!(search_call["final_response_size"].as_u64().unwrap() > 0);
    let extract_call = &stored["tool_calls"][1];
    assert_eq!(extract_call["tool_name"], "web_extract_tool");
    assert_eq!(
        extract_call["parameters"]["urls"][0],
        "https://93.184.216.34/ok"
    );
    assert_eq!(extract_call["parameters"]["format"], "markdown");
    assert_eq!(extract_call["parameters"]["char_limit"], 10000);
    assert_eq!(extract_call["pages_extracted"], 1);
    assert_eq!(extract_call["pages_truncated"], 0);
    assert_eq!(extract_call["error"], Value::Null);
    assert_eq!(
        extract_call["processing_applied"],
        json!(["truncate_and_store", "base64_image_conversion"])
    );
    assert!(extract_call["original_response_size"].as_u64().unwrap() > 0);
    assert!(extract_call["final_response_size"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn web_tools_debug_records_a_strict_selection_error_without_diagnostics() {
    let logs = tempfile::tempdir().unwrap();
    let tool = Web::with_settings(Settings {
        config: WebConfig {
            backend: "nonexistent".to_owned(),
            keyless_fallback: false,
            cache_enabled: false,
            ..WebConfig::default()
        },
        ..Settings::default()
    })
    .with_debug_log_dir(logs.path());
    let output = parse(&tool.search(&json!({"query": "q"})).await);
    assert_eq!(output["success"], false);
    let file = std::fs::read_dir(logs.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .next()
        .unwrap();
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    let call = &stored["tool_calls"][0];
    assert!(
        call["error"]
            .as_str()
            .unwrap()
            .contains("no registered web search provider")
    );
    assert_eq!(call["results_count"], 0);
    assert!(call["error"].as_str().unwrap().find("traceback").is_none());
}
