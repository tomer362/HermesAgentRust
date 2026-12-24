//! Dynamic webhook subscription store (`<profile>/webhook_subscriptions.json`) shared by the
//! dashboard API (`/api/webhooks`) and the `hermes webhook` CLI. File order is preserved,
//! writes are atomic with owner-only permissions (0600 on Unix), and mutations run under the
//! upstream `.webhook_subscriptions.lock` advisory lock.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use hermes_config::document as doc;
use hermes_config::file_lock::FileLock;
use regex::Regex;
use serde_json::{Map, Value, json};

pub const SUBSCRIPTIONS_FILE: &str = "webhook_subscriptions.json";
pub const LOCK_FILE: &str = ".webhook_subscriptions.lock";

fn name_pattern() -> &'static Regex {
    static NAME: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    NAME.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9_-]*$").expect("webhook name pattern"))
}

pub fn normalize_route_name(raw: &str) -> String {
    raw.trim().to_lowercase().replace(' ', "-")
}

pub fn valid_route_name(name: &str) -> bool {
    name_pattern().is_match(name)
}

pub fn subscriptions_path(root: &Path) -> PathBuf {
    root.join(SUBSCRIPTIONS_FILE)
}

/// Insertion-ordered subscriptions map (Python dicts keep file order for `webhook list` and
/// dashboard summaries).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Subscriptions(pub Vec<(String, Value)>);

impl Subscriptions {
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.0
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    }

    pub fn get_mut(&mut self, name: &str) -> Option<&mut Value> {
        self.0
            .iter_mut()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    }

    /// Python `d[name] = route`: an existing key keeps its position.
    pub fn insert(&mut self, name: String, route: Value) {
        match self.0.iter_mut().find(|(key, _)| *key == name) {
            Some(slot) => slot.1 = route,
            None => self.0.push((name, route)),
        }
    }

    pub fn remove(&mut self, name: &str) -> Option<Value> {
        let index = self.0.iter().position(|(key, _)| key == name)?;
        Some(self.0.remove(index).1)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, (String, Value)> {
        self.0.iter()
    }
}

impl IntoIterator for Subscriptions {
    type Item = (String, Value);
    type IntoIter = std::vec::IntoIter<(String, Value)>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl serde::Serialize for Subscriptions {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, route) in &self.0 {
            map.serialize_entry(name, route)?;
        }
        map.end()
    }
}

impl<'de> serde::Deserialize<'de> for Subscriptions {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Subscriptions;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Subscriptions, A::Error> {
                let mut subs = Subscriptions::default();
                while let Some((key, value)) = map.next_entry::<String, Value>()? {
                    subs.insert(key, value);
                }
                Ok(subs)
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

/// Load subscriptions (unreadable/malformed files read as empty; non-object entries dropped).
pub fn load_subscriptions(root: &Path) -> Subscriptions {
    let Ok(bytes) = fs::read(subscriptions_path(root)) else {
        return Subscriptions::default();
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_start_matches('\u{feff}');
    let mut subs: Subscriptions = serde_json::from_str(text).unwrap_or_default();
    subs.0.retain(|(_, route)| route.is_object());
    subs
}

/// Atomically replace `webhook_subscriptions.json` (0600 on Unix). Callers hold the lock.
pub fn save_subscriptions(root: &Path, subscriptions: &Subscriptions) -> Result<()> {
    fs::create_dir_all(root).context("create webhook subscription home")?;
    let text = serde_json::to_string_pretty(subscriptions)? + "\n";
    let mut temporary = tempfile::NamedTempFile::new_in(root)?;
    std::io::Write::write_all(&mut temporary, text.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    temporary
        .persist(subscriptions_path(root))
        .context("write webhook subscriptions")?;
    Ok(())
}

pub fn acquire_lock(root: &Path) -> Result<FileLock> {
    fs::create_dir_all(root).context("create webhook subscription home")?;
    FileLock::acquire(&root.join(LOCK_FILE))
}

/// Lock, re-read, mutate and atomically publish one snapshot.
pub fn mutate_subscriptions<T>(
    root: &Path,
    mutate: impl FnOnce(&mut Subscriptions) -> std::result::Result<T, String>,
) -> std::result::Result<T, String> {
    let _lock = acquire_lock(root).map_err(|error| format!("{error:#}"))?;
    let mut subscriptions = load_subscriptions(root);
    let result = mutate(&mut subscriptions)?;
    save_subscriptions(root, &subscriptions).map_err(|error| format!("{error:#}"))?;
    Ok(result)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplaceError {
    Conflict(String),
    Io(String),
}

/// CAS one route so a stale update cannot recreate a removed or disabled record. A general
/// update is not an enable operation: an explicit `enabled: false` survives replacement.
pub fn replace_subscription(
    root: &Path,
    name: &str,
    route: Value,
    expected: Option<Value>,
) -> std::result::Result<Value, ReplaceError> {
    let _lock = acquire_lock(root).map_err(|error| ReplaceError::Io(format!("{error:#}")))?;
    let mut subscriptions = load_subscriptions(root);
    let current = subscriptions.get(name).cloned();
    if current != expected {
        return Err(ReplaceError::Conflict(format!(
            "Webhook subscription '{name}' changed concurrently; retry the operation."
        )));
    }
    let mut published = route;
    if current.as_ref().and_then(|value| value.get("enabled")) == Some(&Value::Bool(false))
        && let Some(object) = published.as_object_mut()
    {
        object.insert("enabled".to_owned(), Value::Bool(false));
    }
    subscriptions.insert(name.to_owned(), published.clone());
    save_subscriptions(root, &subscriptions)
        .map_err(|error| ReplaceError::Io(format!("{error:#}")))?;
    Ok(published)
}

pub fn webhook_config(root: &Path) -> Option<Value> {
    let source = hermes_config::profile_config::read_config(root).ok()?;
    let config = doc::parse_document(&source).ok()?;
    doc::get_path(&config, "platforms.webhook")
        .ok()
        .flatten()
        .cloned()
}

pub fn is_enabled(root: &Path) -> bool {
    webhook_config(root)
        .and_then(|webhook| webhook.get("enabled").and_then(Value::as_bool))
        .unwrap_or(false)
}

pub fn base_url(root: &Path) -> String {
    let extra = webhook_config(root)
        .and_then(|webhook| webhook.get("extra").cloned())
        .unwrap_or(Value::Null);
    let host = extra
        .get("host")
        .and_then(Value::as_str)
        .filter(|host| !host.is_empty() && *host != "0.0.0.0" && *host != "::")
        .unwrap_or("localhost");
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let port = extra
        .get("port")
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        })
        .unwrap_or(8644);
    format!("http://{host}:{port}")
}

pub fn route_url(root: &Path, name: &str, route: &Value) -> String {
    let profile = route
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or("default");
    let prefix = if profile == "default" {
        String::new()
    } else {
        format!("/p/{profile}")
    };
    format!("{}{prefix}/webhooks/{name}", base_url(root))
}

/// Redacted route summary shipped by `GET /api/webhooks` (never includes the HMAC secret).
pub fn route_summary(name: &str, route: &Value, base: &str) -> Value {
    let strings = |key: &str| -> Vec<Value> {
        route
            .get(key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|item| Value::String(item.to_owned()))
                    .collect()
            })
            .unwrap_or_default()
    };
    json!({
        "name": name,
        "description": route.get("description").and_then(Value::as_str).unwrap_or(""),
        "events": strings("events"),
        "deliver": route.get("deliver").cloned().unwrap_or_else(|| json!("log")),
        "deliver_only": route.get("deliver_only").and_then(Value::as_bool).unwrap_or(false),
        "prompt": route.get("prompt").and_then(Value::as_str).unwrap_or(""),
        "script": route.get("script").and_then(Value::as_str).unwrap_or(""),
        "skills": strings("skills"),
        "created_at": route.get("created_at").cloned().unwrap_or(Value::Null),
        "url": format!("{base}/webhooks/{name}"),
        "signature": route.get("signature").cloned().unwrap_or(Value::Null),
        "secret_set": route.get("secret").and_then(Value::as_str).is_some_and(|secret| !secret.is_empty()),
        "enabled": route.get("enabled") != Some(&Value::Bool(false)),
    })
}

/// Python `secrets.token_urlsafe(32)`: 32 random bytes, unpadded base64url.
pub fn generate_secret() -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut bytes = Vec::with_capacity(32);
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |acc, (i, byte)| {
            acc | (u32::from(*byte) << (16 - 8 * i))
        });
        let symbols = chunk.len() + 1;
        for i in 0..symbols {
            out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

/// Enable the webhook platform in `config.yaml` (`POST /api/webhooks/enable`).
pub fn enable_platform(root: &Path) -> Result<()> {
    let raw = hermes_config::profile_config::read_config(root)?;
    let updated = doc::set_text(&raw, "platforms.webhook.enabled", &Value::Bool(true), true)
        .context("enable webhook platform")?;
    hermes_tools::profile_store::write_config(root, &updated)
}

pub fn route_object(route: &Value) -> Option<&Map<String, Value>> {
    route.as_object()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_preserves_order_round_trips_and_cas_conflict() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let mut subs = Subscriptions::default();
        subs.insert("zeta".into(), json!({"secret": "s", "deliver": "log"}));
        subs.insert("alpha".into(), json!({"secret": "a", "deliver": "log"}));
        save_subscriptions(root, &subs).unwrap();
        let loaded = load_subscriptions(root);
        assert_eq!(
            loaded
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["zeta", "alpha"]
        );
        let published = replace_subscription(
            root,
            "zeta",
            json!({"secret": "s", "prompt": "new", "deliver": "log"}),
            loaded.get("zeta").cloned(),
        )
        .unwrap();
        assert_eq!(published["prompt"], "new");
        let conflict = replace_subscription(
            root,
            "zeta",
            json!({"secret": "s", "deliver": "log"}),
            Some(json!({"stale": true})),
        )
        .unwrap_err();
        assert!(matches!(conflict, ReplaceError::Conflict(_)));
        let summary = route_summary("zeta", &published, "http://localhost:8644");
        assert_eq!(summary["secret_set"], true);
        assert!(summary.get("secret").is_none());
        assert!(!summary.to_string().contains("\"s\""));
    }

    #[test]
    fn base_url_maps_wildcards_and_ipv6() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("config.yaml"),
            "platforms:\n  webhook:\n    enabled: true\n    extra:\n      host: 0.0.0.0\n      port: 9123\n",
        )
        .unwrap();
        assert!(is_enabled(directory.path()));
        assert_eq!(base_url(directory.path()), "http://localhost:9123");
        let route = json!({"profile": "work"});
        assert_eq!(
            route_url(directory.path(), "hook", &route),
            "http://localhost:9123/p/work/webhooks/hook"
        );
    }
}
