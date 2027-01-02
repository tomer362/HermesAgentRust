//! Live DeepInfra model catalog shared by the media/speech providers.
//!
//! Mirrors the bounded subset of `hermes_cli/models.py`
//! (`_fetch_deepinfra_catalog`, `_fetch_deepinfra_models_by_tag`, `deepinfra_model_ids`)
//! that the bundled DeepInfra image, video, TTS and STT backends rely on: one cached
//! `GET {base}/models?filter=true&sort_by=hermes` round-trip, filtered by the model's
//! `metadata.tags` surface tag (`image-gen`, `video-gen`, `tts`, `stt`, `chat`). Cache keys
//! carry a fingerprint of the API key because the catalog is user-scoped (private fine-tunes);
//! a failed fetch is negatively cached for 60s so an unreachable catalog does not stall every
//! surface in turn.

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest, Sha256};

pub const DEFAULT_BASE_URL: &str = "https://api.deepinfra.com/v1/openai";
pub const MODELS_QUERY: &str = "filter=true&sort_by=hermes";
const CATALOG_TTL_SECS: f64 = 300.0;
const NEGATIVE_TTL_SECS: f64 = 60.0;
const MAX_CATALOG_BYTES: usize = 8 * 1024 * 1024;
const SURFACE_TAGS: [&str; 6] = ["chat", "embed", "image-gen", "tts", "stt", "video-gen"];
const NON_CHAT_HINTS: [&str; 13] = [
    "embed",
    "rerank",
    "whisper",
    "stable-diffusion",
    "flux",
    "sdxl",
    "tts",
    "bark",
    "speech",
    "image-gen",
    "clip",
    "vit-",
    "dpt-",
];

#[derive(Clone, Debug, PartialEq)]
pub struct DeepInfraModel {
    pub id: String,
    pub metadata: Value,
}

struct CacheEntry {
    fetched_at: f64,
    items: Vec<Value>,
}

static CATALOG_CACHE: LazyLock<Mutex<BTreeMap<String, CacheEntry>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));
static NEGATIVE_CACHE: LazyLock<Mutex<BTreeMap<String, f64>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn cache_key(base: &str, api_key: Option<&str>) -> String {
    let digest = Sha256::digest(api_key.map(str::trim).unwrap_or("").as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{}#{hex}", base.trim().trim_end_matches('/'))
}

/// Drop all cached DeepInfra catalog state (deterministic tests / explicit refresh).
pub fn clear_cache() {
    if let Ok(mut cache) = CATALOG_CACHE.lock() {
        cache.clear();
    }
    if let Ok(mut negative) = NEGATIVE_CACHE.lock() {
        negative.clear();
    }
}

fn catalog_item(item: &Value) -> Option<(&str, &Value)> {
    let id = item.get("id").and_then(Value::as_str)?.trim();
    if id.is_empty() {
        return None;
    }
    let metadata = item.get("metadata")?;
    if metadata.is_null() {
        // `metadata: null` marks a listed-but-not-served stub.
        return None;
    }
    Some((id, metadata))
}

/// Filter raw catalog items by surface tag (`metadata.tags` contains *tag*). Items with no
/// surface tag fall through to the legacy id-regex exclusion for the `chat` surface only.
pub fn filter_models_by_tag(items: &[Value], tag: &str) -> Vec<DeepInfraModel> {
    let tag = tag.trim().to_ascii_lowercase();
    let mut matched = Vec::new();
    for item in items {
        let Some((id, metadata)) = catalog_item(item) else {
            continue;
        };
        let tags: Vec<&str> = metadata
            .get("tags")
            .and_then(Value::as_array)
            .map(|values| values.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let hit = if tags.iter().any(|value| SURFACE_TAGS.contains(value)) {
            tags.iter().any(|value| *value == tag)
        } else if tag == "chat" {
            let lower = id.to_ascii_lowercase();
            !NON_CHAT_HINTS.iter().any(|hint| lower.contains(*hint))
        } else {
            false
        };
        if hit {
            matched.push(DeepInfraModel {
                id: id.to_owned(),
                metadata: if metadata.is_object() {
                    metadata.clone()
                } else {
                    Value::Object(serde_json::Map::new())
                },
            });
        }
    }
    matched
}

async fn fetch_catalog(base: &str, api_key: Option<&str>, timeout: Duration) -> Option<Vec<Value>> {
    let base = base.trim().trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    let key = cache_key(base, api_key);
    let now = now_secs();
    if let Ok(mut cache) = CATALOG_CACHE.lock() {
        cache.retain(|_, entry| now - entry.fetched_at < CATALOG_TTL_SECS);
        if let Some(entry) = cache.get(&key) {
            return Some(entry.items.clone());
        }
    }
    if let Ok(negative) = NEGATIVE_CACHE.lock()
        && negative
            .get(&key)
            .is_some_and(|at| now - *at < NEGATIVE_TTL_SECS)
    {
        return None;
    }
    let client = reqwest::Client::builder().timeout(timeout).build().ok()?;
    let mut request = client
        .get(format!("{base}/models?{MODELS_QUERY}"))
        .header("User-Agent", "Hermes-Agent");
    if let Some(api_key) = api_key.map(str::trim).filter(|key| !key.is_empty()) {
        request = request.bearer_auth(api_key);
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(_) => {
            if let Ok(mut negative) = NEGATIVE_CACHE.lock() {
                negative.insert(key, now);
            }
            return None;
        }
    };
    if !response.status().is_success() {
        if let Ok(mut negative) = NEGATIVE_CACHE.lock() {
            negative.insert(key, now);
        }
        return None;
    }
    let bytes = match crate::media::read_body_bounded(response, MAX_CATALOG_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            if let Ok(mut negative) = NEGATIVE_CACHE.lock() {
                negative.insert(key, now);
            }
            return None;
        }
    };
    let payload: Value = match serde_json::from_slice(&bytes) {
        Ok(payload) => payload,
        Err(_) => {
            if let Ok(mut negative) = NEGATIVE_CACHE.lock() {
                negative.insert(key, now);
            }
            return None;
        }
    };
    let Some(items) = payload.get("data").and_then(Value::as_array).cloned() else {
        if let Ok(mut negative) = NEGATIVE_CACHE.lock() {
            negative.insert(key, now);
        }
        return None;
    };
    if let Ok(mut cache) = CATALOG_CACHE.lock() {
        cache.insert(
            key.clone(),
            CacheEntry {
                fetched_at: now_secs(),
                items: items.clone(),
            },
        );
    }
    if let Ok(mut negative) = NEGATIVE_CACHE.lock() {
        negative.remove(&key);
    }
    Some(items)
}

/// `{"id", "metadata"}` rows whose `metadata.tags` includes *tag*; `None` on network failure.
pub async fn models_by_tag(
    base: &str,
    api_key: Option<&str>,
    tag: &str,
    timeout: Duration,
) -> Option<Vec<DeepInfraModel>> {
    let items = fetch_catalog(base, api_key, timeout).await?;
    Some(filter_models_by_tag(&items, tag))
}

/// Model ids carrying surface *tag*; empty when the catalog is unreachable or carries none.
pub async fn model_ids(
    base: &str,
    api_key: Option<&str>,
    tag: &str,
    timeout: Duration,
) -> Vec<String> {
    models_by_tag(base, api_key, tag, timeout)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|model| model.id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tag_filtering_requires_literal_surface_tags_and_skips_null_metadata() {
        let items = vec![
            json!({"id": "vendor/stt", "metadata": {"tags": ["stt"], "description": "Speech"}}),
            json!({"id": "vendor/tts", "metadata": {"tags": ["tts"]}}),
            json!({"id": "vendor/video", "metadata": {"tags": ["video-gen"]}}),
            json!({"id": "vendor/stub", "metadata": null}),
            json!({"id": "vendor/untagged-chat", "metadata": {"tags": ["reasoning"]}}),
            json!({"id": "vendor/untagged-embed", "metadata": {"tags": []}}),
            json!({"id": "vendor/embed-model", "metadata": {"tags": []}}),
        ];
        let stt = filter_models_by_tag(&items, "stt");
        assert_eq!(stt.len(), 1);
        assert_eq!(stt[0].id, "vendor/stt");
        assert_eq!(stt[0].metadata["description"], "Speech");
        assert_eq!(filter_models_by_tag(&items, "tts")[0].id, "vendor/tts");
        assert_eq!(
            filter_models_by_tag(&items, "video-gen")[0].id,
            "vendor/video"
        );
        // Legacy chat fallback only applies when the item carries no surface tag.
        let chat: Vec<String> = filter_models_by_tag(&items, "chat")
            .into_iter()
            .map(|model| model.id)
            .collect();
        assert!(chat.contains(&"vendor/untagged-chat".to_owned()));
        assert!(!chat.contains(&"vendor/embed-model".to_owned()));
        assert!(!chat.contains(&"vendor/stt".to_owned()));
    }
}
