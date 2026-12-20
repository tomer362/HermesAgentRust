//! DuckDuckGo (ddgs) search-only backend. Upstream shells out to the optional
//! Python `ddgs` package's HTML scrape; the Rust port speaks DuckDuckGo's HTML
//! endpoint directly with the same result normalisation, timeout text and
//! error envelope (`plugins/web/ddgs/provider.py`).

use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use super::{Settings, request_error};

const DEFAULT_DDGS_URL: &str = "https://html.duckduckgo.com/html/";
const TIMEOUT_SECS: u64 = 30;

static ANCHOR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<a\b[^>]*result__a[^>]*>.*?</a\s*>"#).expect("anchor regex")
});
static HREF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)\bhref\s*=\s*["']([^"']*)["']"#).expect("href regex"));
static TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]+>").expect("tag regex"));
static SNIPPET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?is)class\s*=\s*["'][^"']*result__snippet[^"']*["'][^>]*>(.*?)</(?:a|div|span)\s*>"#,
    )
    .expect("snippet regex")
});

fn search_fail(message: &str) -> Value {
    json!({"success": false, "error": message})
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        let after = &rest[index..];
        let Some(end) = after.find(';').filter(|end| *end <= 12) else {
            out.push('&');
            rest = &after[1..];
            continue;
        };
        let entity = &after[1..end];
        let replacement = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            _ if entity.starts_with('#') => {
                entity[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        if let Some(ch) = replacement {
            out.push(ch);
        } else {
            out.push_str(&after[..=end]);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn clean_text(html: &str) -> String {
    let text = TAG_RE.replace_all(html, " ");
    decode_entities(&text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn resolve_href(href: &str) -> String {
    let href = decode_entities(href.trim());
    let absolute = if href.starts_with("//") {
        format!("https:{href}")
    } else {
        href
    };
    let Ok(url) = reqwest::Url::parse(&absolute) else {
        return absolute;
    };
    if url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("duckduckgo.com") || host.ends_with(".duckduckgo.com")
    }) && url.path().starts_with("/l/")
        && let Some((_, target)) = url.query_pairs().find(|(key, _)| key == "uddg")
    {
        return target.into_owned();
    }
    absolute
}

pub(super) fn parse_results(html: &str, limit: usize) -> Vec<Value> {
    let mut rows = Vec::new();
    let matches: Vec<_> = ANCHOR_RE.find_iter(html).collect();
    for (index, anchor) in matches.iter().enumerate() {
        if index >= limit {
            break;
        }
        let tag = anchor.as_str();
        let Some(href) = HREF_RE.captures(tag).and_then(|captures| captures.get(1)) else {
            continue;
        };
        let url = resolve_href(href.as_str());
        if url.is_empty() {
            continue;
        }
        let inner = TAG_RE.replace_all(tag, " ");
        let title = decode_entities(&inner)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let block_end = matches
            .get(index + 1)
            .map_or(html.len(), |next| next.start());
        let block = &html[anchor.end()..block_end];
        let description = SNIPPET_RE
            .captures(block)
            .and_then(|captures| captures.get(1))
            .map(|snippet| clean_text(snippet.as_str()))
            .unwrap_or_default();
        rows.push(json!({
            "title": title,
            "url": url,
            "description": description,
            "position": rows.len() + 1,
        }));
    }
    rows
}

pub(super) async fn search(settings: &Settings, query: &str, limit: usize) -> Value {
    if !settings.ddgs_available {
        return search_fail("ddgs package is not installed — run `pip install ddgs`");
    }
    let url = settings.ddgs_url.as_deref().unwrap_or(DEFAULT_DDGS_URL);
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(TIMEOUT_SECS))
        .build()
    {
        Ok(client) => client,
        Err(error) => return search_fail(&format!("DuckDuckGo search failed: {error}")),
    };
    let request = client
        .post(url)
        .header("User-Agent", "Mozilla/5.0 (compatible; Hermes-Agent)")
        .header("Accept", "text/html,application/xhtml+xml")
        .form(&[("q", query)]);
    let mut response = match request.send().await {
        Ok(response) => response,
        Err(error) if error.is_timeout() => {
            return search_fail(&format!(
                "DuckDuckGo search timed out after {TIMEOUT_SECS}s — DuckDuckGo may be rate-limiting or slow. Try again later or switch to a different search provider."
            ));
        }
        Err(error) => {
            return search_fail(
                &format_args!("DuckDuckGo search failed: {}", request_error(error)).to_string(),
            );
        }
    };
    let status = response.status();
    if !status.is_success() {
        return search_fail(&format!(
            "DuckDuckGo search failed: HTTP {}",
            status.as_u16()
        ));
    }
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if bytes.len() + chunk.len() > super::MAX_RESPONSE_BYTES {
                    return search_fail(&format!(
                        "DuckDuckGo search failed: response exceeded {} bytes",
                        super::MAX_RESPONSE_BYTES
                    ));
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(error) => {
                return search_fail(&format!(
                    "DuckDuckGo search failed: {}",
                    request_error(error)
                ));
            }
        }
    }
    let html = String::from_utf8_lossy(&bytes);
    let rows = parse_results(&html, limit.max(1));
    json!({"success": true, "data": {"web": rows}})
}
