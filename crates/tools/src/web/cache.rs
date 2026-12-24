//! Result caches for `web_search` and `web_extract`, after `tools/web_result_cache.py`.
//!
//! * The search memo is in memory, per process and single-flighted: concurrent identical
//!   queries share one paid request, and result limits round up to 10/20/50/100 so
//!   near-identical requests share an entry.
//! * The extract cache is on disk under the profile's `cache/web` with a JSON sidecar index
//!   `extract-index.json`: URL digest to file, fetch time, title, content digest and the
//!   post-redirect URL. A hit skips only the vendor call; the caller re-runs every gate.
//!
//! Both caches honor `web.cache_enabled` and `web.cache_ttl_minutes`; only successful
//! responses are cached.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hermes_config::web::WebConfig;
use reqwest::Url;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const LIMIT_BUCKETS: [usize; 4] = [10, 20, 50, 100];
const INDEX_FILENAME: &str = "extract-index.json";
const INDEX_MAX_ENTRIES: usize = 500;
/// Pages over upstream's truncate-store ceiling are not cached.
const MAX_STORED_TEXT_CHARS: usize = 2_000_000;
const MAX_FLIGHT_LOCKS: usize = 256;

/// Round a requested result count up to the nearest bucket.
pub fn bucket_limit(limit: usize) -> usize {
    LIMIT_BUCKETS
        .into_iter()
        .find(|bucket| limit <= *bucket)
        .unwrap_or(100)
}

/// Case-fold and collapse whitespace so trivial variants share an entry.
fn normalize_query(query: &str) -> String {
    query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

type Key = (String, String, usize);

fn key(provider: &str, query: &str, limit: usize) -> Key {
    (
        provider.to_owned(),
        normalize_query(query),
        bucket_limit(limit),
    )
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Default)]
struct SearchMemo {
    store: Mutex<HashMap<Key, (Instant, Value)>>,
    flights: Mutex<HashMap<Key, Arc<tokio::sync::Mutex<()>>>>,
}

static SEARCH_MEMO: LazyLock<SearchMemo> = LazyLock::new(SearchMemo::default);

impl SearchMemo {
    fn lookup(&self, config: &WebConfig, key: &Key) -> Option<Value> {
        if !config.cache_enabled {
            return None;
        }
        let mut store = locked(&self.store);
        match store.get(key) {
            Some((expires, response)) if Instant::now() < *expires => Some(response.clone()),
            Some(_) => {
                store.remove(key);
                None
            }
            None => None,
        }
    }

    fn put(&self, config: &WebConfig, key: Key, response: &Value) {
        if !config.cache_enabled || response.get("success").and_then(Value::as_bool) != Some(true) {
            return;
        }
        let now = Instant::now();
        let mut store = locked(&self.store);
        store.retain(|_, (expires, _)| now < *expires);
        let expires = now + Duration::from_secs(config.cache_ttl_secs);
        store.insert(key, (expires, response.clone()));
    }

    fn flight(&self, key: &Key) -> Arc<tokio::sync::Mutex<()>> {
        let mut flights = locked(&self.flights);
        if let Some(lock) = flights.get(key) {
            return Arc::clone(lock);
        }
        if flights.len() > MAX_FLIGHT_LOCKS {
            // Never evict a lock somebody holds or awaits: that would let an identical
            // request mint a fresh one and issue a duplicate paid call.
            flights.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        flights.insert(key.clone(), Arc::clone(&lock));
        lock
    }
}

/// TTL memo plus single-flight around the paid vendor call. `paid` receives the bucketed
/// limit; an `Err` is a pre-formatted tool error that is returned unchanged and not cached.
/// The caller's own count is sliced out of the (bucketed) response.
pub async fn memoized_search<F, Fut>(
    config: &WebConfig,
    provider: &str,
    query: &str,
    limit: usize,
    paid: F,
) -> Result<Value, String>
where
    F: FnOnce(usize) -> Fut,
    Fut: Future<Output = Result<(Value, bool), String>>,
{
    let key = key(provider, query, limit);
    let response = match SEARCH_MEMO.lookup(config, &key) {
        Some(hit) => hit,
        None => {
            let flight = SEARCH_MEMO.flight(&key);
            let _guard = flight.lock().await;
            // Re-check inside the lock: a concurrent identical call may have stored.
            match SEARCH_MEMO.lookup(config, &key) {
                Some(hit) => hit,
                None => {
                    let (response, rescued) = paid(bucket_limit(limit)).await?;
                    if !rescued {
                        SEARCH_MEMO.put(config, key, &response);
                    }
                    response
                }
            }
        }
    };
    Ok(slice_search_response(response, limit))
}

/// Trim a bucketed response's result list down to the caller's limit.
fn slice_search_response(mut response: Value, limit: usize) -> Value {
    if let Some(Value::Array(rows)) = response.pointer_mut("/data/web") {
        rows.truncate(limit);
    }
    response
}

// ---- extract cache -------------------------------------------------------------------

/// A fresh cached page.
pub struct Hit {
    pub title: String,
    pub content: String,
    pub final_url: String,
}

static INDEX_LOCK: Mutex<()> = Mutex::new(());

fn locked_index() -> MutexGuard<'static, ()> {
    locked(&INDEX_LOCK)
}

/// `cache/web` under the profile (upstream's `get_hermes_dir("cache/web", "web_cache")`: a
/// legacy `web_cache` directory is kept when the new one does not exist yet).
pub fn cache_dir(profile: &Path) -> PathBuf {
    let new = profile.join("cache").join("web");
    let legacy = profile.join("web_cache");
    if !new.exists() && legacy.exists() {
        legacy
    } else {
        new
    }
}

fn digest(url: &str, provider: &str) -> String {
    // The format argument is always unset here, which upstream keys as "markdown".
    let raw = format!("{url}\nmarkdown\n{provider}");
    let hash = Sha256::digest(raw.as_bytes());
    hash.iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn content_sha(content: &str) -> String {
    // Hash the text as it is read back: line endings normalized, a leading BOM dropped.
    let normalized = content
        .strip_prefix('\u{feff}')
        .unwrap_or(content)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let hash = Sha256::digest(normalized.as_bytes());
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(super) fn host_slug(url: &str) -> String {
    let host = Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(|host| host.replace(':', "_")))
        .unwrap_or_else(|| "page".to_owned());
    let slug: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(60)
        .collect();
    let slug = slug.trim_matches('-');
    if slug.is_empty() { "page" } else { slug }.to_owned()
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn load_index(dir: &Path) -> Map<String, Value> {
    std::fs::read_to_string(dir.join(INDEX_FILENAME))
        .ok()
        .map(|text| text.trim_start_matches('\u{feff}').to_owned())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default()
}

fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;
    temp.persist(dir.join(name)).map_err(|error| error.error)?;
    Ok(())
}

fn save_index(dir: &Path, mut index: Map<String, Value>) {
    if index.len() > INDEX_MAX_ENTRIES {
        let mut entries: Vec<(String, Value)> = index.into_iter().collect();
        let fetched = |entry: &Value| {
            entry
                .get("fetched_at")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
        };
        entries.sort_by(|a, b| fetched(&b.1).total_cmp(&fetched(&a.1)));
        entries.truncate(INDEX_MAX_ENTRIES);
        index = entries.into_iter().collect();
    }
    if let Ok(bytes) = serde_json::to_vec(&Value::Object(index)) {
        // Best effort: a lost write only costs a re-fetch.
        let _ = write_atomic(dir, INDEX_FILENAME, &bytes);
    }
}

/// Exact, `*.wildcard`, or bare-domain suffix match, case-insensitive.
fn host_matches_pattern(host: &str, pattern: &str) -> bool {
    let host = host.to_lowercase();
    let host = host.trim_matches('.');
    let pattern = pattern.to_lowercase();
    let pattern = pattern.trim().trim_matches('.');
    let pattern = pattern.strip_prefix("*.").unwrap_or(pattern);
    !pattern.is_empty() && (host == pattern || host.ends_with(&format!(".{pattern}")))
}

/// Loopback, private and LAN URLs are the user's own fast-changing dev servers: never cached.
/// Hostname heuristics only, no DNS (a freshness decision, not a security boundary).
fn is_local_dev_url(url: &str) -> bool {
    let Some(host) = Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_lowercase))
    else {
        return true;
    };
    let host = host.trim_matches(['[', ']']);
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || (!host.contains('.') && !host.contains(':'))
    {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => {
            let [a, b, c, _] = ip.octets();
            ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || ip.is_documentation()
                || a == 0
                || a >= 240
                || (a == 198 && (b == 18 || b == 19))
                || (a == 192 && b == 0 && c == 0)
        }
        Ok(std::net::IpAddr::V6(ip)) => {
            let segments = ip.segments();
            let first = segments[0];
            ip.is_loopback()
                || ip.is_unspecified()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
                || ip.to_ipv4_mapped().is_some()
                || (first == 0x2001 && segments[1] == 0xdb8)
        }
        Err(_) => false,
    }
}

fn cacheable(config: &WebConfig, url: &str) -> bool {
    if !config.cache_enabled || is_local_dev_url(url) {
        return false;
    }
    let host = Url::parse(url)
        .ok()
        .and_then(|parsed| {
            parsed
                .host_str()
                .map(|host| host.trim_matches(['[', ']']).to_owned())
        })
        .unwrap_or_default();
    !config
        .cache_exempt_hosts
        .iter()
        .any(|pattern| host_matches_pattern(&host, pattern))
}

/// A fresh cached page for `url` fetched through `provider`, else `None`.
pub fn get(config: &WebConfig, dir: &Path, url: &str, provider: &str) -> Option<Hit> {
    if !cacheable(config, url) {
        return None;
    }
    let entry = {
        let _guard = locked_index();
        load_index(dir).remove(&digest(url, provider))?
    };
    let fetched_at = entry
        .get("fetched_at")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if now_secs() - fetched_at >= config.cache_ttl_secs as f64 {
        return None;
    }
    let file = PathBuf::from(entry.get("file")?.as_str()?);
    // The index is plain JSON on disk: never read outside cache/web.
    let root = dir.canonicalize().ok()?;
    if !file.canonicalize().ok()?.starts_with(&root) {
        return None;
    }
    let raw = std::fs::read_to_string(&file).ok()?;
    let content = raw.strip_prefix('\u{feff}').unwrap_or(&raw).to_owned();
    // Serve only the body the entry (and its `final_url`) was recorded for.
    if (entry.get("content_sha256").is_some() || entry.get("final_url").is_some())
        && entry.get("content_sha256").and_then(Value::as_str) != Some(&content_sha(&content))
    {
        return None;
    }
    Some(Hit {
        title: entry
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        content,
        final_url: entry
            .get("final_url")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .unwrap_or(url)
            .to_owned(),
    })
}

/// Store one successful extraction's full text. Pages over the truncate-store ceiling are
/// not cached. True only when this call wrote the entry.
pub fn put(
    config: &WebConfig,
    dir: &Path,
    url: &str,
    content: &str,
    title: &str,
    provider: &str,
) -> bool {
    if content.is_empty()
        || !cacheable(config, url)
        || content.chars().count() > MAX_STORED_TEXT_CHARS
        || std::fs::create_dir_all(dir).is_err()
    {
        return false;
    }
    let key = digest(url, provider);
    let name = format!("{}-{key}.cache.md", host_slug(url));
    if write_atomic(dir, &name, content.as_bytes()).is_err() {
        return false;
    }
    let _guard = locked_index();
    let mut index = load_index(dir);
    index.insert(
        key,
        json!({
            "url": url,
            "file": dir.join(&name).to_string_lossy(),
            "title": title,
            "fetched_at": now_secs(),
            "content_sha256": content_sha(content),
        }),
    );
    save_index(dir, index);
    true
}

fn commas(value: usize) -> String {
    let digits = value.to_string();
    let mut grouped = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// Upstream `_store_full_text`: write a truncated page's complete text to `cache/web` under
/// `{host-slug}-{sha256(url)[:10]}.md`, capped at `MAX_STORED_TEXT_CHARS` with a marker. Returns
/// the path string, or `None` on any write failure (the truncated content is still returned).
pub fn store_full_text(dir: &Path, url: &str, content: &str) -> Option<String> {
    std::fs::create_dir_all(dir).ok()?;
    let digest = Sha256::digest(url.as_bytes());
    let digest: String = digest
        .iter()
        .take(5)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let name = format!("{}-{digest}.md", host_slug(url));
    let original_chars = content.chars().count();
    let bounded = if original_chars > MAX_STORED_TEXT_CHARS {
        let mut capped: String = content.chars().take(MAX_STORED_TEXT_CHARS).collect();
        capped.push_str(&format!(
            "\n\n[... stored copy truncated at {} chars of {}; re-extract a more specific URL for the rest ...]",
            commas(MAX_STORED_TEXT_CHARS),
            commas(original_chars)
        ));
        capped
    } else {
        content.to_owned()
    };
    write_atomic(dir, &name, bounded.as_bytes()).ok()?;
    Some(dir.join(name).to_string_lossy().into_owned())
}

/// Remember the post-redirect URL behind a cached page so a hit re-runs the website policy
/// and SSRF gates against the page it serves. Compare-and-set on `content`: when another
/// fetch of the same key wrote its body meanwhile, the entry is left alone.
pub fn record_final_url(dir: &Path, url: &str, final_url: &str, content: &str, provider: &str) {
    let _guard = locked_index();
    let mut index = load_index(dir);
    let key = digest(url, provider);
    let Some(Value::Object(entry)) = index.get_mut(&key) else {
        return;
    };
    if entry.get("content_sha256").and_then(Value::as_str) != Some(&content_sha(content)) {
        return;
    }
    entry.insert("final_url".to_owned(), json!(final_url));
    save_index(dir, index);
}
