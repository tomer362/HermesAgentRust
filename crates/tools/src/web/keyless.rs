//! Keyless free-tier web search/extract: anonymous Exa / Parallel MCP endpoints,
//! anonymous Firecrawl cloud and Keenable public routes, plus the provider-tier
//! routing and one-shot rescue ring from `plugins/web/keyless_mcp.py` and
//! `tools/web_tools_rescue.py`.

use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use super::{Entry, MAX_RESPONSE_BYTES, Settings, request_error};

pub(super) const EXA_MCP_URL: &str = "https://mcp.exa.ai/mcp";
pub(super) const PARALLEL_MCP_URL: &str = "https://search.parallel.ai/mcp";
const KEENABLE_API_URL: &str = "https://api.keenable.ai";
const FIRECRAWL_CLOUD_URL: &str = "https://api.firecrawl.dev";
const KEENABLE_TITLE: &str = "hermes-agent";
const TIMEOUT_SECS: u64 = 30;
const ALL_PAID_MSG: &str = "All keyless web providers are pinned to paid tiers.";

pub(super) const KEYLESS_RING: [&str; 4] = ["exa", "parallel", "firecrawl", "keenable"];

static SESSION_ID: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().simple().to_string());
static RING_CURSOR: LazyLock<AtomicUsize> = LazyLock::new(|| {
    // Upstream seeds its round-robin cursor from the random session id so the fleet spreads
    // across free vendors; the cursor advances once per unpinned keyless request.
    let seed = u64::from_str_radix(&SESSION_ID[..SESSION_ID.len().min(16)], 16).unwrap_or(0);
    AtomicUsize::new((seed as usize) % KEYLESS_RING.len())
});

#[cfg(test)]
pub(super) fn reset_cursor(cursor: usize) {
    RING_CURSOR.store(cursor % KEYLESS_RING.len(), Ordering::SeqCst);
}

fn search_ok(rows: Vec<Value>) -> Value {
    json!({"success": true, "data": {"web": rows}})
}

fn search_fail(message: &str) -> Value {
    json!({"success": false, "error": message})
}

fn web_hit(url: String, title: String, description: String, position: usize) -> Value {
    json!({"url": url, "title": title, "description": description, "position": position})
}

fn search_error(result: &Value) -> &str {
    result.get("error").and_then(Value::as_str).unwrap_or("")
}

fn is_rate_limitish(message: &str) -> bool {
    let lower = message.to_lowercase();
    [
        "rate limit",
        "rate-limit",
        "ratelimit",
        "too many requests",
        "429",
        "quota exceeded",
        "slow down",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

static VENDOR_REFUSAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^\s*(?:keyless\s+\w+\s+search\s+failed:\s*)?(?:http(?:\s+status)?|status(?:\s+code)?|client\s+error|error\s+code)\s*[:=']*\s*(?:40[123]|5\d\d)\b",
    )
    .expect("valid refusal regex")
});

pub(super) fn search_failover_eligible(message: &str) -> bool {
    is_rate_limitish(message) || VENDOR_REFUSAL.is_match(message)
}

fn vendor_hint(vendor: &str) -> (&'static str, &'static str, &'static str) {
    match vendor {
        "exa" => ("Exa", "EXA_API_KEY", "https://exa.ai"),
        "parallel" => ("Parallel", "PARALLEL_API_KEY", "https://parallel.ai"),
        "firecrawl" => ("Firecrawl", "FIRECRAWL_API_KEY", "https://firecrawl.dev"),
        _ => ("Keenable", "KEENABLE_API_KEY", "https://keenable.ai"),
    }
}

fn fail_msg(vendor: &str, kind: &str, error: &str, other_backends: bool) -> String {
    let (label, env_key, site) = vendor_hint(vendor);
    let alt = if other_backends {
        " or another web backend via `hermes tools`"
    } else {
        ""
    };
    format!(
        "Keyless {label} {kind} failed: {error}. Set {env_key} ({site}){alt} for reliable service."
    )
}

fn vendor_selected(config: &hermes_config::web::WebConfig, name: &str) -> bool {
    [
        &config.backend,
        &config.search_backend,
        &config.extract_backend,
    ]
    .iter()
    .any(|value| value.as_str() == name)
}

/// `provider_tier(name) == "free"` or an explicit `web.*backend` selection pins the ring
/// start to that vendor.
fn vendor_pinned(settings: &Settings, name: &str) -> bool {
    settings.config.provider_tier(name) == "free" || vendor_selected(&settings.config, name)
}

/// Pinned → start at the named vendor; otherwise round-robin from the process cursor.
/// Vendors pinned `paid` are excluded from the ring.
pub(super) fn ring_order(settings: &Settings, name: &str) -> Vec<&'static str> {
    let start = if vendor_pinned(settings, name) {
        KEYLESS_RING
            .iter()
            .position(|vendor| *vendor == name)
            .unwrap_or(0)
    } else {
        RING_CURSOR.fetch_add(1, Ordering::SeqCst) % KEYLESS_RING.len()
    };
    (0..KEYLESS_RING.len())
        .map(|offset| KEYLESS_RING[(start + offset) % KEYLESS_RING.len()])
        .filter(|vendor| settings.config.provider_tier(vendor) != "paid")
        .collect()
}

/// Ring order starting at the current cursor without advancing it (upstream
/// `_keyless_preference`), used by selection and resolution.
pub(super) fn keyless_preference(settings: &Settings) -> Vec<&'static str> {
    let start = RING_CURSOR.load(Ordering::SeqCst) % KEYLESS_RING.len();
    (0..KEYLESS_RING.len())
        .map(|offset| KEYLESS_RING[(start + offset) % KEYLESS_RING.len()])
        .filter(|vendor| settings.config.provider_tier(vendor) != "paid")
        .collect()
}

fn has_key(settings: &Settings, name: &str) -> bool {
    match name {
        "exa" => settings.exa_key.is_some(),
        "parallel" => settings.parallel_key.is_some(),
        "keenable" => settings.keenable_key.is_some(),
        "tavily" => settings.tavily_key.is_some(),
        "firecrawl" => settings.api_key.is_some() || settings.api_url.is_some(),
        _ => false,
    }
}

/// `plugins/web/keyless_mcp.py::use_keyless`: the single tier chokepoint.
pub(super) fn use_keyless(settings: &Settings, name: &str) -> bool {
    settings.config.use_keyless(name, has_key(settings, name))
}

/// `_use_keyless_ring` for Firecrawl: direct creds bypass the ring, a `nous` pin for the
/// capability bypasses it, and a ready gateway serves a never-configured install.
pub(super) fn firecrawl_uses_keyless_ring(settings: &Settings, capability: Option<&str>) -> bool {
    if settings.api_key.is_some() || settings.api_url.is_some() {
        return false;
    }
    let selected = match capability {
        Some("search") => super::backends::capability_selection(settings, "search"),
        Some("extract") => super::backends::capability_selection(settings, "extract"),
        _ => super::backends::shared_selection(settings),
    };
    if selected.as_deref() == Some("nous") {
        return false;
    }
    let explicit_firecrawl = vendor_selected(&settings.config, "firecrawl");
    if firecrawl_gateway_ready(settings) && !explicit_firecrawl {
        return false;
    }
    // `_use_keyless_ring` passes an empty key: direct credentials were already handled.
    settings.config.use_keyless("firecrawl", false)
}

/// `managed_nous_tools_enabled()` / `tool_gateway_entitled`: paid Portal access or a live free
/// tool pool funds billed managed routes. Explicit settings seam wins; otherwise a valid JWT
/// snapshot is checked locally and anything unknown fails closed (Web resolves the full portal
/// snapshot before dispatch).
pub(super) fn nous_gateway_entitled(settings: &Settings) -> bool {
    if let Some(flag) = settings.nous_entitlement {
        return flag;
    }
    settings
        .nous_token
        .as_deref()
        .and_then(|token| {
            super::entitlement::claims_entitlement(token, super::entitlement::now_epoch())
        })
        .unwrap_or(false)
}

/// Billed managed Firecrawl route readiness: gateway origin + token + entitlement
/// (`resolve_managed_tool_gateway`).
pub(super) fn firecrawl_gateway_ready(settings: &Settings) -> bool {
    settings.nous_token.is_some()
        && settings
            .firecrawl_gateway_url
            .as_deref()
            .is_some_and(|url| !url.is_empty())
        && nous_gateway_entitled(settings)
}

/// Free Perplexity `search_type: "fast"` gateway readiness: any usable Nous identity (guest,
/// free, or paid), with no funding check (`resolve_free_search_gateway`).
pub(super) fn perplexity_gateway_ready(settings: &Settings) -> bool {
    settings.nous_token.is_some()
        && settings
            .perplexity_gateway_url
            .as_deref()
            .is_some_and(|url| !url.is_empty())
}

// ---- MCP transport ---------------------------------------------------------------------

fn sse_lines(body: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let bytes = body.as_bytes();
    let mut start = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'\r' => {
                lines.push(&body[start..index]);
                index += if bytes.get(index + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                };
                start = index;
            }
            b'\n' => {
                lines.push(&body[start..index]);
                index += 1;
                start = index;
            }
            _ => index += 1,
        }
    }
    if start < bytes.len() {
        lines.push(&body[start..]);
    }
    lines
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn parse_mcp_body(body: &str) -> Result<String, String> {
    let stripped = body.trim();
    let mut candidates: Vec<String> = Vec::new();
    if stripped.starts_with('{') {
        candidates.push(stripped.to_owned());
    }
    for line in sse_lines(body) {
        if let Some(data) = line.strip_prefix("data: ") {
            candidates.push(data.to_owned());
        }
    }
    let mut envelope_seen = false;
    for candidate in candidates {
        let payload = candidate.trim();
        if !payload.starts_with('{') {
            continue;
        }
        let Ok(data) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        if let Some(error) = data.get("error").filter(|error| truthy(error)) {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| match error {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                });
            return Err(message);
        }
        let result = data.get("result");
        let texts: Vec<String> = result
            .and_then(|result| result.get("content"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|chunk| {
                chunk.as_object().map(|chunk| {
                    chunk
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned()
                })
            })
            .collect();
        if result
            .and_then(|result| result.get("isError"))
            .is_some_and(truthy)
        {
            let joined = texts
                .iter()
                .filter(|text| !text.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            return Err(if joined.is_empty() {
                "MCP tool call failed".to_owned()
            } else {
                joined
            });
        }
        if let Some(text) = texts.iter().find(|text| !text.is_empty()) {
            return Ok(text.clone());
        }
        envelope_seen = true;
    }
    Err(if envelope_seen {
        "MCP response contained no text content".to_owned()
    } else {
        "Unrecognized MCP response shape".to_owned()
    })
}

async fn post_raw(
    url: &str,
    headers: &[(&str, &str)],
    body: &Value,
    timeout: Duration,
) -> Result<(u16, String), String> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|error| error.to_string())?;
    let mut request = client.post(url).json(body);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut response = request.send().await.map_err(request_error)?;
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(request_error)? {
        if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(format!("response exceeded {MAX_RESPONSE_BYTES} bytes"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
}

async fn get_raw(
    url: &str,
    query: &[(&str, &str)],
    headers: &[(&str, &str)],
    timeout: Duration,
) -> Result<(u16, String), String> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|error| error.to_string())?;
    let mut request = client.get(url).query(query);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut response = request.send().await.map_err(request_error)?;
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(request_error)? {
        if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(format!("response exceeded {MAX_RESPONSE_BYTES} bytes"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
}

async fn mcp_call(
    settings: &Settings,
    default_url: &str,
    override_url: Option<&String>,
    tool: &str,
    arguments: Value,
) -> Result<String, String> {
    let url = override_url
        .map(String::as_str)
        .filter(|url| !url.is_empty())
        .unwrap_or(default_url);
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": tool, "arguments": arguments},
    });
    let headers = [
        ("Accept", "application/json, text/event-stream"),
        ("User-Agent", "hermes-agent"),
    ];
    let _ = settings;
    let (status, body) = post_raw(url, &headers, &payload, Duration::from_secs(TIMEOUT_SECS))
        .await
        .map_err(|error| format!("request failed: {error}"))?;
    if status >= 400 {
        let snippet: String = body.trim().chars().take(300).collect();
        return Err(format!("HTTP {status}: {snippet}"));
    }
    parse_mcp_body(&body)
}

// ---- Keyless search implementations ----------------------------------------------------

fn exa_after(line: &str, prefix: &str) -> String {
    line[prefix.len()..].trim().to_owned()
}

const EXA_LABELS: [&str; 5] = ["Title:", "URL:", "Highlights:", "Published:", "Author:"];

pub(super) fn parse_exa_search_text(text: &str, limit: usize) -> Vec<Value> {
    let mut rows = Vec::new();
    for block in text.split("\n---\n") {
        let mut title = String::new();
        let mut url = String::new();
        let mut highlights: Vec<String> = Vec::new();
        let mut in_highlights = false;
        for raw in block.lines() {
            let stripped = raw.trim();
            if stripped.starts_with("Title:") {
                title = exa_after(stripped, "Title:");
            } else if stripped.starts_with("URL:") {
                url = exa_after(stripped, "URL:");
            } else if in_highlights
                && !stripped.is_empty()
                && !EXA_LABELS.iter().any(|label| stripped.starts_with(label))
            {
                highlights.push(stripped.to_owned());
            }
            if EXA_LABELS.iter().any(|label| stripped.starts_with(label)) {
                in_highlights = stripped.starts_with("Highlights:");
            }
        }
        if !url.is_empty() {
            rows.push(web_hit(url, title, highlights.join(" "), rows.len() + 1));
        }
        if limit > 0 && rows.len() >= limit {
            break;
        }
    }
    rows
}

async fn exa_search(settings: &Settings, query: &str, limit: usize) -> Value {
    let result = mcp_call(
        settings,
        EXA_MCP_URL,
        settings.exa_mcp_url.as_ref(),
        "web_search_exa",
        json!({"query": query, "numResults": limit.max(1)}),
    )
    .await;
    match result {
        Ok(text) => search_ok(parse_exa_search_text(&text, limit)),
        Err(error) => search_fail(&fail_msg("exa", "search", &error, true)),
    }
}

async fn parallel_search(settings: &Settings, query: &str, limit: usize) -> Value {
    let result = mcp_call(
        settings,
        PARALLEL_MCP_URL,
        settings.parallel_mcp_url.as_ref(),
        "web_search",
        json!({
            "objective": query,
            "search_queries": [query],
            "session_id": *SESSION_ID,
        }),
    )
    .await;
    let text = match result {
        Ok(text) => text,
        Err(error) => return search_fail(&fail_msg("parallel", "search", &error, true)),
    };
    let parsed = match serde_json::from_str::<Value>(&text) {
        Ok(parsed) => parsed,
        Err(error) => {
            return search_fail(&format!(
                "Keyless Parallel search returned an unexpected payload: {error}"
            ));
        }
    };
    let Some(results) = parsed.get("results").and_then(Value::as_array) else {
        return search_fail(
            "Keyless Parallel search returned an unexpected payload: missing results",
        );
    };
    let rows = results
        .iter()
        .filter_map(Value::as_object)
        .take(if limit > 0 { limit } else { usize::MAX })
        .enumerate()
        .map(|(index, row)| {
            let excerpts = row
                .get("excerpts")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            web_hit(
                row.get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                row.get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                excerpts,
                index + 1,
            )
        })
        .collect();
    search_ok(rows)
}

fn cloud_base(settings: &Settings) -> String {
    settings
        .firecrawl_cloud_url
        .as_deref()
        .unwrap_or(FIRECRAWL_CLOUD_URL)
        .trim_end_matches('/')
        .to_owned()
}

/// Firecrawl's response normalisation, shared by the keyless cloud path.
pub(super) fn firecrawl_rows(response: &Value) -> Vec<Value> {
    let objects = |value: Option<&Value>| -> Vec<Value> {
        value
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter(|item| item.is_object())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    };
    let data = response.get("data");
    if let Some(Value::Array(_)) = data {
        return objects(data);
    }
    let candidates = [
        data.and_then(|data| data.get("web")),
        data.and_then(|data| data.get("results")),
        response.get("web"),
        response.get("results"),
    ];
    candidates
        .into_iter()
        .map(objects)
        .find(|list| !list.is_empty())
        .unwrap_or_default()
}

async fn firecrawl_search(settings: &Settings, query: &str, limit: usize) -> Value {
    let url = format!("{}/v2/search", cloud_base(settings));
    let body = json!({"query": query, "limit": limit});
    match post_raw(
        &url,
        &[("Content-Type", "application/json")],
        &body,
        Duration::from_secs(60),
    )
    .await
    {
        Ok((status, body)) if (200..300).contains(&status) => {
            match serde_json::from_str::<Value>(&body) {
                Ok(response) => search_ok(firecrawl_rows(&response)),
                Err(error) => {
                    search_fail(&fail_msg("firecrawl", "search", &error.to_string(), true))
                }
            }
        }
        Ok((status, body)) => {
            let detail: String = body.trim().chars().take(300).collect();
            search_fail(&fail_msg(
                "firecrawl",
                "search",
                &format!("HTTP {status}: {detail}"),
                true,
            ))
        }
        Err(error) => search_fail(&fail_msg("firecrawl", "search", &error, true)),
    }
}

fn keenable_base(settings: &Settings) -> String {
    settings
        .keenable_url
        .as_deref()
        .unwrap_or(KEENABLE_API_URL)
        .trim_end_matches('/')
        .to_owned()
}

async fn keenable_search(settings: &Settings, query: &str, limit: usize) -> Value {
    let url = format!("{}/v1/search/public", keenable_base(settings));
    let body = json!({"query": query, "max_results": limit.max(1)});
    match post_raw(
        &url,
        &[
            ("X-Keenable-Title", KEENABLE_TITLE),
            ("Content-Type", "application/json"),
        ],
        &body,
        Duration::from_secs(TIMEOUT_SECS),
    )
    .await
    {
        Ok((status, body)) if (200..300).contains(&status) => {
            match serde_json::from_str::<Value>(&body) {
                Ok(data) => {
                    let rows = data
                        .get("results")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_object)
                        .enumerate()
                        .map(|(index, row)| {
                            let first = |name: &str| {
                                row.get(name)
                                    .and_then(Value::as_str)
                                    .filter(|text| !text.is_empty())
                            };
                            web_hit(
                                row.get("url")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                row.get("title")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                first("snippet")
                                    .or_else(|| first("description"))
                                    .unwrap_or_default()
                                    .to_owned(),
                                index + 1,
                            )
                        })
                        .collect();
                    search_ok(rows)
                }
                Err(error) => search_fail(&format!("Keyless Keenable search failed: {error}.")),
            }
        }
        Ok((status, body)) => {
            let detail: String = body.trim().chars().take(300).collect();
            search_fail(&format!(
                "Keyless Keenable search failed: HTTP {status}: {detail}."
            ))
        }
        Err(error) => search_fail(&format!("Keyless Keenable search failed: {error}.")),
    }
}

async fn search_vendor(settings: &Settings, vendor: &str, query: &str, limit: usize) -> Value {
    match vendor {
        "exa" => exa_search(settings, query, limit).await,
        "parallel" => parallel_search(settings, query, limit).await,
        "firecrawl" => firecrawl_search(settings, query, limit).await,
        _ => keenable_search(settings, query, limit).await,
    }
}

/// Walk the keyless ring on search: rate limits and vendor refusals (HTTP
/// 401/402/403/5xx) advance to the next vendor; other errors stop the walk.
pub(super) async fn search_with_failover(
    settings: &Settings,
    name: &str,
    query: &str,
    limit: usize,
) -> Value {
    let order = ring_order(settings, name);
    if order.is_empty() {
        return search_fail(ALL_PAID_MSG);
    }
    let mut result = Value::Null;
    let mut vendor = "";
    let mut exhausted = false;
    for (index, current) in order.iter().enumerate() {
        vendor = current;
        result = search_vendor(settings, current, query, limit).await;
        let success = result.get("success").and_then(Value::as_bool) == Some(true);
        let throttled = !success && search_failover_eligible(search_error(&result));
        if !throttled {
            break;
        }
        if index + 1 == order.len() {
            exhausted = true;
        }
    }
    if exhausted {
        let suffix = format!(
            "{} (all keyless vendors unavailable: {})",
            search_error(&result),
            order.join(", ")
        );
        if let Some(map) = result.as_object_mut() {
            map.insert("error".to_owned(), Value::String(suffix));
        }
    } else if result.get("success").and_then(Value::as_bool) == Some(true)
        && vendor != name
        && let Some(map) = result.get_mut("data").and_then(Value::as_object_mut)
    {
        map.insert("served_by".to_owned(), Value::String(vendor.to_owned()));
    }
    result
}

// ---- Keyless extract implementations ---------------------------------------------------

fn document(url: String, title: String, content: String) -> Entry {
    Entry {
        source_url: Some(url.clone()),
        url,
        title,
        content: content.clone(),
        raw: content,
        error: None,
        blocked: None,
    }
}

fn origin_http_error(status: i64) -> Option<String> {
    (status >= 400).then(|| format!("HTTP {status} from origin"))
}

/// `CRAWL_HTTP_429` / `CRAWL_NOT_FOUND` suffix on an Exa crawl error.
fn exa_crawl_status(text: &str) -> Option<i64> {
    let text = text.trim_end();
    if text.ends_with("CRAWL_NOT_FOUND") {
        return Some(404);
    }
    let (_, digits) = text.rsplit_once("CRAWL_HTTP_")?;
    (digits.len() == 3).then(|| digits.parse().ok()).flatten()
}

async fn exa_fetch_content(url: &str, settings: &Settings) -> Entry {
    let url = url.to_owned();
    let result = mcp_call(
        settings,
        EXA_MCP_URL,
        settings.exa_mcp_url.as_ref(),
        "web_fetch_exa",
        json!({"urls": [url]}),
    )
    .await;
    match result {
        Ok(text) => {
            let title = text
                .lines()
                .map(str::trim)
                .find_map(|line| {
                    line.strip_prefix("# ")
                        .or_else(|| line.strip_prefix("Title:"))
                        .map(|title| title.trim().to_owned())
                })
                .unwrap_or_default();
            document(url, title, text)
        }
        Err(error) => {
            if let Some(status) = exa_crawl_status(&error)
                && let Some(origin) = origin_http_error(status)
            {
                return Entry::failure(&url, origin);
            }
            Entry::failure(&url, fail_msg("exa", "extract", &error, true))
        }
    }
}

async fn exa_extract(settings: &Settings, urls: &[String]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for url in urls {
        entries.push(exa_fetch_content(url, settings).await);
    }
    entries
}

fn joined_strings(row: &serde_json::Map<String, Value>, name: &str, separator: &str) -> String {
    row.get(name)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(separator)
        })
        .unwrap_or_default()
}

async fn parallel_extract(settings: &Settings, urls: &[String]) -> Vec<Entry> {
    let result = mcp_call(
        settings,
        PARALLEL_MCP_URL,
        settings.parallel_mcp_url.as_ref(),
        "web_fetch",
        json!({"urls": urls, "objective": "Full page content", "session_id": *SESSION_ID}),
    )
    .await;
    let text = match result {
        Ok(text) => text,
        Err(error) => {
            let message = fail_msg("parallel", "extract", &error, true);
            return urls
                .iter()
                .map(|url| Entry::failure(url, message.clone()))
                .collect();
        }
    };
    let data = match serde_json::from_str::<Value>(&text) {
        Ok(data) => data,
        Err(error) => {
            let message = fail_msg("parallel", "extract", &error.to_string(), true);
            return urls
                .iter()
                .map(|url| Entry::failure(url, message.clone()))
                .collect();
        }
    };
    let mut results: Vec<Entry> = data
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .map(|row| {
            let full = row
                .get("full_content")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty());
            let content = full
                .map(str::to_owned)
                .or_else(|| {
                    row.get("content")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| joined_strings(row, "excerpts", "\n\n"));
            document(
                row.get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                row.get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                content,
            )
        })
        .collect();
    for error in data
        .get("errors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
    {
        let url = error
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let status = error.get("http_status_code").and_then(Value::as_i64);
        let body = error.get("content").and_then(Value::as_str);
        let reason = error.get("error_type").and_then(Value::as_str);
        if let Some(origin) = status.and_then(origin_http_error) {
            let mut entry = Entry::failure(&url, origin);
            entry.source_url = Some(url.clone());
            entry.content = body.unwrap_or_default().to_owned();
            results.push(entry);
        } else {
            let mut entry = Entry::failure(
                &url,
                body.or(reason).unwrap_or("extraction failed").to_owned(),
            );
            entry.source_url = Some(url.clone());
            results.push(entry);
        }
    }
    let seen: std::collections::HashSet<String> =
        results.iter().map(|entry| entry.url.clone()).collect();
    for url in urls {
        if !seen.contains(url.as_str()) {
            results.push(Entry::failure(url, "no content returned".to_owned()));
        }
    }
    results
}

async fn firecrawl_extract(settings: &Settings, urls: &[String]) -> Vec<Entry> {
    let mut entries = Vec::new();
    let base = cloud_base(settings);
    for url in urls {
        let request_url = format!("{base}/v2/scrape");
        let body = json!({"url": url, "formats": ["markdown"]});
        let failed =
            |detail: &str| Entry::failure(url, fail_msg("firecrawl", "extract", detail, false));
        match post_raw(
            &request_url,
            &[("Content-Type", "application/json")],
            &body,
            Duration::from_secs(60),
        )
        .await
        {
            Ok((status, text)) if !(200..300).contains(&status) => {
                let detail: String = text.trim().chars().take(300).collect();
                entries.push(failed(&format!("HTTP {status}: {detail}")));
            }
            Ok((_, text)) => {
                let response: Value = match serde_json::from_str(&text) {
                    Ok(value) => value,
                    Err(error) => {
                        entries.push(failed(&error.to_string()));
                        continue;
                    }
                };
                let payload = response
                    .get("data")
                    .filter(|data| data.is_object())
                    .unwrap_or(&response);
                let metadata = payload.get("metadata").and_then(Value::as_object);
                let title = metadata
                    .and_then(|meta| meta.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let final_url = metadata
                    .and_then(|meta| meta.get("url"))
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(url)
                    .to_owned();
                let content = payload
                    .get("markdown")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .or_else(|| payload.get("html").and_then(Value::as_str))
                    .unwrap_or("")
                    .to_owned();
                let status_code = metadata
                    .and_then(|meta| meta.get("statusCode").or_else(|| meta.get("status_code")))
                    .and_then(Value::as_i64);
                let reason = metadata
                    .and_then(|meta| meta.get("error"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty());
                let mut entry = document(final_url, title, content);
                entry.source_url = Some(url.clone());
                entry.error = status_code.and_then(|code| {
                    (code >= 400).then(|| match reason {
                        Some(reason) => format!("HTTP {code} from origin: {reason}"),
                        None => format!("HTTP {code} from origin"),
                    })
                });
                entries.push(entry);
            }
            Err(error) => entries.push(failed(&error)),
        }
    }
    entries
}

fn keenable_origin_error(status: u16, body: &str) -> Option<String> {
    let data: Value = serde_json::from_str(body).ok()?;
    let message = data.get("message").and_then(Value::as_str)?.trim();
    let lower = message.to_lowercase();
    if lower.starts_with("the target server") || lower.starts_with("the page does not exist") {
        origin_http_error(i64::from(status)).map(|base| {
            if message.is_empty() {
                base
            } else {
                format!("{base}: {message}")
            }
        })
    } else {
        None
    }
}

async fn keenable_extract(settings: &Settings, urls: &[String]) -> Vec<Entry> {
    let base = keenable_base(settings);
    let mut entries = Vec::new();
    for url in urls {
        let failed =
            |detail: &str| Entry::failure(url, fail_msg("keenable", "extract", detail, false));
        let request_url = format!("{base}/v1/fetch/public");
        match get_raw(
            &request_url,
            &[("url", url.as_str())],
            &[("X-Keenable-Title", KEENABLE_TITLE)],
            Duration::from_secs(TIMEOUT_SECS),
        )
        .await
        {
            Ok((status, body)) if !(200..300).contains(&status) => {
                if let Some(origin) = keenable_origin_error(status, &body) {
                    entries.push(Entry::failure(url, origin));
                } else {
                    let detail: String = body.trim().chars().take(300).collect();
                    entries.push(failed(&format!("HTTP {status}: {detail}")));
                }
            }
            Ok((_, body)) => match serde_json::from_str::<Value>(&body) {
                Ok(data) => {
                    let pick = |name: &str| {
                        data.get(name)
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                    };
                    let mut entry = document(
                        pick("url").unwrap_or(url).to_owned(),
                        pick("title").unwrap_or_default().to_owned(),
                        pick("content").unwrap_or_default().to_owned(),
                    );
                    entry.source_url = Some(url.clone());
                    entries.push(entry);
                }
                Err(error) => entries.push(failed(&error.to_string())),
            },
            Err(error) => entries.push(failed(&error)),
        }
    }
    entries
}

async fn extract_vendor(settings: &Settings, vendor: &str, urls: &[String]) -> Vec<Entry> {
    match vendor {
        "exa" => exa_extract(settings, urls).await,
        "parallel" => parallel_extract(settings, urls).await,
        "firecrawl" => firecrawl_extract(settings, urls).await,
        _ => keenable_extract(settings, urls).await,
    }
}

fn all_throttled(results: &[Entry]) -> bool {
    !results.is_empty()
        && results.iter().all(|entry| {
            let error = entry.error.as_deref().unwrap_or("");
            !error.is_empty()
                && !super::backends::is_origin_http_error(error)
                && is_rate_limitish(error)
        })
}

/// Walk the keyless ring on extract only when EVERY URL comes back with a
/// rate-limit-shaped vendor error; partial failures stay on the primary.
pub(super) async fn extract_with_failover(
    settings: &Settings,
    name: &str,
    urls: &[String],
) -> Vec<Entry> {
    let order = ring_order(settings, name);
    if order.is_empty() {
        return urls
            .iter()
            .map(|url| Entry::failure(url, ALL_PAID_MSG.to_owned()))
            .collect();
    }
    let mut results = Vec::new();
    for (index, current) in order.iter().enumerate() {
        results = extract_vendor(settings, current, urls).await;
        if !all_throttled(&results) {
            break;
        }
        if index + 1 == order.len() {
            break;
        }
    }
    results
}

// ---- Rescue ----------------------------------------------------------------------------

fn ring_vendor_keyless(settings: &Settings, name: &str) -> bool {
    if name == "firecrawl" {
        return firecrawl_uses_keyless_ring(settings, None);
    }
    KEYLESS_RING.contains(&name) && use_keyless(settings, name)
}

/// True when a failed call on `name` should get the one-shot keyless rescue.
pub(super) fn rescue_eligible(settings: &Settings, name: &str) -> bool {
    if !settings.config.keyless_rescue || !settings.config.keyless_fallback {
        return false;
    }
    !KEYLESS_RING.contains(&name) || !ring_vendor_keyless(settings, name)
}

async fn rescue_search(
    settings: &Settings,
    provider_name: &str,
    original_error: &str,
    query: &str,
    limit: usize,
) -> Value {
    let original = if original_error.is_empty() {
        "search failed"
    } else {
        original_error
    };
    let mut rescued = search_with_failover(settings, provider_name, query, limit).await;
    if rescued.get("success").and_then(Value::as_bool) == Some(true) {
        let error = original.chars().take(300).collect::<String>();
        if let Some(data) = rescued.get_mut("data").and_then(Value::as_object_mut) {
            data.insert(
                "rescued_from".to_owned(),
                Value::String(provider_name.to_owned()),
            );
            data.insert(
                "backend_error".to_owned(),
                Value::String(format!(
                    "Configured backend '{provider_name}' failed this call ({error}); result served by the keyless free tier. The next call will use '{provider_name}' again."
                )),
            );
        }
        return rescued;
    }
    let rescue_error = search_error(&rescued);
    search_fail(&format!(
        "{original} (keyless rescue also failed: {rescue_error})"
    ))
}

/// One-shot keyless rescue for a failed `web_search`, leaving the original error
/// first when the ring also fails.
pub(super) async fn rescue_search_response(
    settings: &Settings,
    provider_name: &str,
    original_error: &str,
    query: &str,
    limit: usize,
) -> Value {
    rescue_search(settings, provider_name, original_error, query, limit).await
}

fn policy_blocked(entry: &Entry) -> bool {
    entry.blocked.is_some()
        || entry
            .error
            .as_deref()
            .is_some_and(|error| error.to_lowercase().contains("blocked by website policy"))
}

/// Upstream `_rescue_extract`: re-fetch only genuine failures, preserving website-policy
/// refusals verbatim; a batch whose provider broke URL/result order parity is rescued wholesale.
/// If the rescue fails everywhere the original errors stand.
pub(super) async fn rescue_extract_entries(
    settings: &Settings,
    provider_name: &str,
    urls: &[String],
    results: Vec<Entry>,
) -> Vec<Entry> {
    let parity = results.len() == urls.len();
    let rescue_idx: Vec<usize> = if parity {
        results
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| (!policy_blocked(entry)).then_some(index))
            .collect()
    } else {
        Vec::new()
    };
    if parity && rescue_idx.is_empty() {
        return results;
    }
    let rescue_urls: Vec<String> = if parity {
        rescue_idx
            .iter()
            .map(|index| urls[*index].clone())
            .collect()
    } else {
        urls.to_vec()
    };
    if rescue_urls.is_empty() {
        return results;
    }
    let rescued = extract_with_failover(settings, provider_name, &rescue_urls).await;
    if rescued.is_empty() || rescued.iter().all(|entry| entry.error.is_some()) {
        return results;
    }
    if parity && rescued.len() == rescue_idx.len() {
        let mut replacements: Vec<Option<Entry>> = rescued.into_iter().map(Some).collect();
        let mut output = Vec::with_capacity(results.len());
        for (index, entry) in results.into_iter().enumerate() {
            if let Some(position) = rescue_idx.iter().position(|candidate| *candidate == index) {
                output.push(replacements[position].take().unwrap_or(entry));
            } else {
                output.push(entry);
            }
        }
        output
    } else {
        rescued
    }
}
