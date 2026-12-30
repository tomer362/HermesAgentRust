//! xAI Web Search (Grok server-side `web_search` on the Responses API), search-only.
//! Mirrors `plugins/web/xai/provider.py`: structured JSON prompt, JSON-block /
//! `url_citation` annotation / `citations` fallbacks, domain filters and the
//! upstream error copy.

use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use super::{Settings, backends::pystr, managed, request_error};

pub(super) const DEFAULT_MODEL: &str = "grok-build-0.1";
const MAX_DOMAIN_FILTERS: usize = 5;

static JSON_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\{.*\}").expect("json block regex"));

fn search_fail(message: &str) -> Value {
    json!({"success": false, "error": message})
}

fn search_ok(rows: Vec<Value>) -> Value {
    json!({"success": true, "data": {"web": rows}})
}

fn row(title: &str, url: &str, description: &str, position: usize) -> Value {
    json!({"title": title, "url": url, "description": description, "position": position})
}

fn build_prompt(query: &str, limit: usize) -> String {
    format!(
        "Use the web_search tool to find current information for the query below, then respond with ONLY a single JSON object — no prose, no markdown fences, no inline citation links — matching this exact schema:\n\n{{\"results\": [{{\"title\": \"string\", \"url\": \"string\", \"description\": \"1-2 sentence summary\"}}]}}\n\nReturn at most {limit} results, ordered by relevance, with absolute https:// URLs. If no usable results exist, return {{\"results\": []}}.\n\nQuery: {query}"
    )
}

fn collect_output_text(response: &Value) -> (Vec<String>, Vec<&serde_json::Map<String, Value>>) {
    let mut text_blocks = Vec::new();
    let mut annotations = Vec::new();
    let Some(output) = response.get("output").and_then(Value::as_array) else {
        return (text_blocks, annotations);
    };
    for item in output.iter().filter_map(Value::as_object) {
        if item.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(content) = item.get("content").and_then(Value::as_array) else {
            continue;
        };
        for chunk in content.iter().filter_map(Value::as_object) {
            if chunk.get("type").and_then(Value::as_str) != Some("output_text") {
                continue;
            }
            if let Some(text) = chunk.get("text").and_then(Value::as_str)
                && !text.trim().is_empty()
            {
                text_blocks.push(text.to_owned());
            }
            if let Some(items) = chunk.get("annotations").and_then(Value::as_array) {
                annotations.extend(items.iter().filter_map(Value::as_object));
            }
        }
    }
    (text_blocks, annotations)
}

fn parse_json_results(text: &str, limit: usize) -> Option<Vec<Value>> {
    let matched = JSON_BLOCK.find(text).map(|found| found.as_str());
    let mut candidates: Vec<&str> = vec![text];
    if let Some(matched) = matched
        && matched != text
    {
        candidates.push(matched);
    }
    for candidate in candidates {
        let Ok(parsed) = serde_json::from_str::<Value>(candidate) else {
            continue;
        };
        let Some(results) = parsed.get("results").and_then(Value::as_array) else {
            continue;
        };
        let mut normalized = Vec::new();
        for item in results.iter().take(limit) {
            let Some(object) = item.as_object() else {
                continue;
            };
            let url = pystr(object.get("url"), "").trim().to_owned();
            if url.is_empty() {
                continue;
            }
            let title = pystr(object.get("title"), "").trim().to_owned();
            let description = pystr(object.get("description"), "").trim().to_owned();
            normalized.push(row(&title, &url, &description, normalized.len() + 1));
        }
        if !normalized.is_empty() {
            return Some(normalized);
        }
    }
    None
}

fn results_from_annotations(
    annotations: &[&serde_json::Map<String, Value>],
    joined: &str,
    limit: usize,
) -> Vec<Value> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut results = Vec::new();
    let chars: Vec<char> = joined.chars().collect();
    for annotation in annotations {
        if annotation.get("type").and_then(Value::as_str) != Some("url_citation") {
            continue;
        }
        let url = annotation
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if url.is_empty() || !seen.insert(url.clone()) {
            continue;
        }
        let mut description = String::new();
        if let (Some(start), Some(end)) = (
            annotation.get("start_index").and_then(Value::as_i64),
            annotation.get("end_index").and_then(Value::as_i64),
        ) && start >= 0
            && end > start
            && (end as usize) <= chars.len()
        {
            let start = start as usize;
            let _end = end as usize;
            let begin = start.saturating_sub(200);
            description = chars[begin..start]
                .iter()
                .collect::<String>()
                .trim()
                .to_owned();
            if description.chars().count() > 200 {
                description = description
                    .chars()
                    .rev()
                    .take(200)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<String>();
                description = description.trim().to_owned();
            }
        }
        results.push(row("", &url, &description, results.len() + 1));
        if results.len() >= limit {
            break;
        }
    }
    results
}

fn extract_results(response: &Value, limit: usize) -> Vec<Value> {
    let (text_blocks, annotations) = collect_output_text(response);
    if let Some(parsed) = text_blocks
        .iter()
        .find_map(|block| parse_json_results(block, limit))
    {
        return parsed;
    }
    if !annotations.is_empty() {
        let joined = text_blocks.join("\n");
        let parsed = results_from_annotations(&annotations, &joined, limit);
        if !parsed.is_empty() {
            return parsed;
        }
    }
    let Some(citations) = response.get("citations").and_then(Value::as_array) else {
        return Vec::new();
    };
    citations
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .take(limit)
        .enumerate()
        .map(|(index, url)| row("", url, "", index + 1))
        .collect()
}

fn domain_list(settings: &Settings, allowed: bool) -> Vec<String> {
    let list = if allowed {
        &settings.config.xai_allowed_domains
    } else {
        &settings.config.xai_excluded_domains
    };
    list.iter()
        .map(|item| item.trim())
        .filter(|item| !item.is_empty())
        .take(MAX_DOMAIN_FILTERS)
        .map(str::to_owned)
        .collect()
}

pub(super) async fn search(settings: &Settings, query: &str, limit: usize) -> Value {
    let Some(api_key) = settings
        .xai_api_key
        .as_deref()
        .filter(|key| !key.trim().is_empty())
    else {
        return search_fail(
            "No xAI credentials found. Run `hermes auth` to sign in with xAI Grok OAuth, or set XAI_API_KEY.",
        );
    };
    let model = if settings.config.xai_model.trim().is_empty() {
        DEFAULT_MODEL
    } else {
        settings.config.xai_model.trim()
    };
    let allowed = domain_list(settings, true);
    let excluded = domain_list(settings, false);
    if !allowed.is_empty() && !excluded.is_empty() {
        return search_fail(
            "web.xai.allowed_domains and web.xai.excluded_domains cannot both be set (xAI restriction).",
        );
    }
    let tool = match (allowed.is_empty(), excluded.is_empty()) {
        (false, true) => json!({"type": "web_search", "filters": {"allowed_domains": allowed}}),
        (true, false) => json!({"type": "web_search", "filters": {"excluded_domains": excluded}}),
        _ => json!({"type": "web_search"}),
    };
    let payload = json!({
        "model": model,
        "input": [{"role": "user", "content": build_prompt(query, limit)}],
        "tools": [tool],
        "include": ["no_inline_citations"],
    });
    let base = settings
        .xai_base_url
        .as_deref()
        .unwrap_or("https://api.x.ai/v1")
        .trim_end_matches('/')
        .to_owned();
    let url = format!("{base}/responses");
    let timeout =
        if settings.config.xai_timeout_secs.is_finite() && settings.config.xai_timeout_secs > 0.0 {
            Duration::from_secs_f64(settings.config.xai_timeout_secs)
        } else {
            Duration::from_secs(90)
        };
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
    {
        Ok(client) => client,
        Err(error) => return search_fail(&format!("Could not reach xAI: {error}")),
    };
    let mut current_key = api_key.to_owned();
    let mut retried = false;
    let (status, text) = loop {
        let request = client
            .post(&url)
            .bearer_auth(&current_key)
            .header("User-Agent", "Hermes-Agent")
            .json(&payload);
        let mut response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                return search_fail(&format!("Could not reach xAI: {}", request_error(error)));
            }
        };
        let status = response.status().as_u16();
        let mut bytes = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if bytes.len() + chunk.len() > super::MAX_RESPONSE_BYTES {
                        return search_fail("xAI web search response exceeded the size limit");
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(error) => {
                    return search_fail(&format!("Could not reach xAI: {}", request_error(error)));
                }
            }
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        // Opaque OAuth tokens cannot be pre-checked for expiry: a first-call 401 forces one
        // refresh and retry (XAI_API_KEY credentials cannot refresh and skip the retry).
        if status == 401
            && !retried
            && settings.xai_oauth
            && let Some(profile) = settings.profile.as_deref()
            && let Some(fresh) = managed::refresh_xai_token(profile, &current_key).await
            && fresh != current_key
        {
            retried = true;
            current_key = fresh;
            continue;
        }
        break (status, text);
    };
    let text = text.as_str();
    if status >= 400 {
        let body: String = text.trim().chars().take(300).collect();
        let message = format!("xAI web search returned HTTP {status}: {body}");
        return search_fail(message.trim_end());
    }
    let data: Value = match serde_json::from_str(text) {
        Ok(data) => data,
        Err(_) => return search_fail("Could not parse xAI Responses API reply as JSON"),
    };
    if let Some(error) = data.get("error").and_then(Value::as_object) {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
            .or_else(|| error.get("code").and_then(Value::as_str))
            .unwrap_or("unknown error");
        return search_fail(&format!("xAI returned an error: {message}"));
    }
    search_ok(extract_results(&data, limit))
}
