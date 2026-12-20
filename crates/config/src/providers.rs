//! `providers:` / `custom_providers:` entries (`hermes_cli/config_providers.py`
//! `get_compatible_custom_providers`, `runtime_provider_custom._get_named_custom_provider`).
//!
//! Only the endpoint fields a model route needs are read: address, credential declaration
//! (`api_key`, `key_env`), wire `api_mode`, default model and `extra_headers`. Resolution of the
//! credential values themselves belongs to the caller, so this module never touches the
//! environment.

use std::collections::BTreeMap;

use saphyr::{Scalar, Yaml};
use serde_json::{Map, Number, Value};

use crate::yaml::{field, scalar};

/// A custom provider's `ssl_verify` setting: a boolean or its string spelling.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SslVerify {
    Bool(bool),
    Text(String),
}

impl SslVerify {
    /// `_coerce_insecure`: `false` or its false words disable certificate verification.
    pub fn is_insecure(&self) -> bool {
        match self {
            Self::Bool(value) => !*value,
            Self::Text(value) => matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "false" | "0" | "no" | "off"
            ),
        }
    }
}

/// Per-model settings on a custom provider (`providers.<name>.models.<model>`,
/// `custom_providers[].models.<model>`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModelCapabilities {
    /// Explicit `prompt_caching` opt-in/out; non-boolean values are ignored as upstream does.
    pub prompt_caching: Option<bool>,
    /// `context_length` override, when a positive integer.
    pub context_length: Option<u64>,
}

/// A normalized custom provider entry, in the legacy `custom_providers` shape.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CustomProvider {
    /// Display name (`name:`, else the `providers:` key).
    pub name: String,
    /// The `providers:` mapping key; `None` for a legacy list entry.
    pub provider_key: Option<String>,
    pub base_url: String,
    pub api_key: Option<String>,
    /// Environment variable that holds the key (`key_env` / `api_key_env`).
    pub key_env: Option<String>,
    /// `api_mode` / `transport`, as written.
    pub api_mode: Option<String>,
    /// `model` / `default_model`.
    pub model: Option<String>,
    /// `models.<model>` capabilities, keyed by exact runtime model id.
    pub models: BTreeMap<String, ModelCapabilities>,
    /// `extra_headers`; values may carry credentials and must never be logged.
    pub extra_headers: Vec<(String, String)>,
    /// Command that prints a short-lived API key (`key_cmd`).
    pub key_cmd: Option<String>,
    /// Per-request JSON body fields merged into every request to this endpoint.
    pub extra_body: Option<Value>,
    /// Header name that carries the conversation affinity key (`session_affinity_header`).
    pub session_affinity_header: Option<String>,
    /// PEM bundle replacing the trust store for this endpoint (`ssl_ca_cert`).
    pub ssl_ca_cert: Option<String>,
    /// Certificate verification override (`ssl_verify`).
    pub ssl_verify: Option<SslVerify>,
}

impl CustomProvider {
    /// Explicit boolean capability declared for exactly `model`, or `None`.
    pub fn model_capability(&self, model: &str, capability: &str) -> Option<bool> {
        let model_cfg = self.models.get(model)?;
        match capability {
            "prompt_caching" => model_cfg.prompt_caching,
            _ => None,
        }
    }
}

/// What `custom_providers:` / `providers:` contributed to a profile.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CustomProviders {
    /// `providers:` entries first, then the legacy list, deduplicated as upstream does.
    pub entries: Vec<CustomProvider>,
    /// `custom_providers` is a mapping: upstream warns and resolves no legacy entry.
    pub legacy_is_mapping: bool,
}

const CAMEL: [(&str, &str); 7] = [
    ("apiKey", "api_key"),
    ("baseUrl", "base_url"),
    ("apiMode", "api_mode"),
    ("keyEnv", "key_env"),
    ("apiKeyEnv", "key_env"),
    ("defaultModel", "default_model"),
    ("sessionAffinityHeader", "session_affinity_header"),
];

/// A string-valued field by canonical name, falling back to its camelCase spelling.
fn setting(entry: &Yaml<'_>, name: &str) -> Option<String> {
    let text = |key: &str| match field(entry, key).and_then(scalar)? {
        Scalar::String(value) => Some(value.trim().to_owned()),
        _ => None,
    };
    let canonical = text(name).filter(|value| !value.is_empty());
    if canonical.is_some() {
        return canonical;
    }
    CAMEL
        .iter()
        .filter(|(_, snake)| *snake == name)
        .find_map(|(camel, _)| text(camel).filter(|value| !value.is_empty()))
}

fn plausible_url(candidate: &str) -> bool {
    if candidate.contains('{') && candidate.contains('}') {
        return true;
    }
    candidate.split_once("://").is_some_and(|(scheme, rest)| {
        !scheme.is_empty() && !rest.is_empty() && !rest.starts_with('/')
    })
}

/// First usable URL among `base_url` / `url` / `api`.
fn pick_base_url(entry: &Yaml<'_>) -> Option<String> {
    ["base_url", "url", "api"]
        .iter()
        .filter_map(|key| setting(entry, key))
        .find(|candidate| plausible_url(candidate))
}

fn models(entry: &Yaml<'_>) -> BTreeMap<String, ModelCapabilities> {
    let Some(mapping) = field(entry, "models").and_then(Yaml::as_mapping) else {
        return BTreeMap::new();
    };
    mapping
        .iter()
        .filter_map(|(key, value)| {
            // Keep raw model ids: YAML 1.1 would otherwise turn ids like `off` into booleans.
            let key = match key {
                Yaml::Representation(text, _, _) => text.as_ref().to_owned(),
                _ => return None,
            };
            let prompt_caching = match field(value, "prompt_caching").and_then(scalar) {
                Some(Scalar::Boolean(value)) => Some(value),
                _ => None,
            };
            let context_length = match field(value, "context_length").and_then(scalar) {
                Some(Scalar::Integer(value)) if value > 0 => u64::try_from(value).ok(),
                _ => None,
            };
            Some((
                key,
                ModelCapabilities {
                    prompt_caching,
                    context_length,
                },
            ))
        })
        .collect()
}

fn headers(entry: &Yaml<'_>) -> Vec<(String, String)> {
    let Some(mapping) = field(entry, "extra_headers").and_then(Yaml::as_mapping) else {
        return Vec::new();
    };
    mapping
        .iter()
        .filter_map(|(key, value)| {
            let Some(Scalar::String(key)) = scalar(key) else {
                return None;
            };
            let value = match scalar(value)? {
                Scalar::String(value) => value.into_owned(),
                Scalar::Integer(value) => value.to_string(),
                Scalar::FloatingPoint(value) => value.into_inner().to_string(),
                Scalar::Boolean(true) => "True".to_owned(),
                Scalar::Boolean(false) => "False".to_owned(),
                Scalar::Null => return None,
            };
            Some((key.into_owned(), value))
        })
        .collect()
}

fn to_json(node: &Yaml<'_>) -> Option<Value> {
    match node {
        Yaml::Value(value) => match value {
            Scalar::Null => Some(Value::Null),
            Scalar::Boolean(value) => Some(Value::Bool(*value)),
            Scalar::Integer(value) => Some(Value::Number(Number::from(*value))),
            Scalar::FloatingPoint(value) => Number::from_f64(value.into_inner()).map(Value::Number),
            Scalar::String(value) => Some(Value::String(value.to_string())),
        },
        Yaml::Representation(_, _, _) => match scalar(node)? {
            Scalar::Null => Some(Value::Null),
            Scalar::Boolean(value) => Some(Value::Bool(value)),
            Scalar::Integer(value) => Some(Value::Number(Number::from(value))),
            Scalar::FloatingPoint(value) => Number::from_f64(value.into_inner()).map(Value::Number),
            Scalar::String(value) => Some(Value::String(value.into_owned())),
        },
        Yaml::Sequence(items) => items
            .iter()
            .map(to_json)
            .collect::<Option<Vec<_>>>()
            .map(Value::Array),
        Yaml::Mapping(mapping) => {
            let mut object = Map::new();
            for (key, value) in mapping.iter() {
                let key = match scalar(key)? {
                    Scalar::String(key) => key.into_owned(),
                    Scalar::Integer(key) => key.to_string(),
                    _ => return None,
                };
                object.insert(key, to_json(value)?);
            }
            Some(Value::Object(object))
        }
        Yaml::Tagged(_, inner) => to_json(inner),
        Yaml::Alias(_) | Yaml::BadValue => None,
    }
}

fn extra_body(entry: &Yaml<'_>) -> Option<Value> {
    let value = to_json(field(entry, "extra_body")?)?;
    value.is_object().then_some(value)
}

fn ssl_verify(entry: &Yaml<'_>) -> Option<SslVerify> {
    match field(entry, "ssl_verify").and_then(scalar)? {
        Scalar::Boolean(value) => Some(SslVerify::Bool(value)),
        Scalar::String(value) if !value.trim().is_empty() => {
            Some(SslVerify::Text(value.trim().to_owned()))
        }
        _ => None,
    }
}

fn normalize(entry: &Yaml<'_>, provider_key: Option<&str>) -> Option<CustomProvider> {
    entry.as_mapping()?;
    let base_url = pick_base_url(entry)?;
    let name = setting(entry, "name")
        .or_else(|| provider_key.map(str::to_owned))
        .filter(|name| !name.is_empty())?;
    Some(CustomProvider {
        name,
        provider_key: provider_key.map(str::to_owned),
        base_url,
        api_key: setting(entry, "api_key"),
        key_env: setting(entry, "key_env").or_else(|| setting(entry, "api_key_env")),
        api_mode: setting(entry, "api_mode").or_else(|| setting(entry, "transport")),
        model: setting(entry, "model").or_else(|| setting(entry, "default_model")),
        models: models(entry),
        extra_headers: headers(entry),
        key_cmd: setting(entry, "key_cmd"),
        extra_body: extra_body(entry),
        session_affinity_header: setting(entry, "session_affinity_header"),
        ssl_ca_cert: setting(entry, "ssl_ca_cert"),
        ssl_verify: ssl_verify(entry),
    })
}

/// `providers.<name>.enabled: false` hides an entry.
fn enabled(entry: &Yaml<'_>) -> bool {
    match field(entry, "enabled").and_then(scalar) {
        Some(Scalar::Boolean(value)) => value,
        Some(Scalar::String(value)) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "false" | "no" | "off" | "0"
        ),
        _ => true,
    }
}

fn lower(text: &str) -> String {
    text.trim().to_lowercase()
}

fn url_identity(url: &str) -> String {
    lower(url.trim().trim_end_matches('/'))
}

pub(crate) fn parse(root: &Yaml<'_>) -> CustomProviders {
    let mut candidates = Vec::new();
    let mut legacy_is_mapping = false;
    // Runtime lookup scans `providers:` ahead of the legacy list.
    if let Some(mapping) = field(root, "providers").and_then(Yaml::as_mapping) {
        for (key, value) in mapping {
            let key = match scalar(key) {
                Some(Scalar::String(key)) => key.trim().to_owned(),
                Some(Scalar::Integer(key)) => key.to_string(),
                _ => continue,
            };
            if key.is_empty() || !enabled(value) {
                continue;
            }
            candidates.extend(normalize(value, Some(&key)));
        }
    }
    match field(root, "custom_providers") {
        Some(node) if node.as_mapping().is_some() => legacy_is_mapping = true,
        Some(node) => {
            if let Some(sequence) = node.as_sequence() {
                candidates.extend(sequence.iter().filter_map(|entry| normalize(entry, None)));
            }
        }
        None => {}
    }
    let mut entries: Vec<CustomProvider> = Vec::new();
    for entry in candidates {
        let key = entry.provider_key.as_deref().map(lower).unwrap_or_default();
        let url = url_identity(&entry.base_url);
        let name = lower(&entry.name);
        let model = entry.model.as_deref().map(lower).unwrap_or_default();
        let duplicate = entries.iter().any(|seen| {
            let seen_key = seen.provider_key.as_deref().map(lower).unwrap_or_default();
            (!key.is_empty() && seen_key == key)
                || (!name.is_empty()
                    && !url.is_empty()
                    && lower(&seen.name) == name
                    && url_identity(&seen.base_url) == url
                    && seen.model.as_deref().map(lower).unwrap_or_default() == model)
        });
        if !duplicate {
            entries.push(entry);
        }
    }
    CustomProviders {
        entries,
        legacy_is_mapping,
    }
}

/// Every spelling accepted for one endpoint (`custom_provider_aliases`).
fn aliases(display_name: &str, provider_key: &str) -> Vec<String> {
    let mut out = Vec::new();
    for value in [display_name, provider_key] {
        let raw = lower(value);
        if raw.is_empty() {
            continue;
        }
        let normalized = raw.replace(' ', "-");
        out.push(raw);
        out.push(normalized.clone());
        out.push(slug(&normalized));
        if let Some(suffix) = normalized.strip_prefix("custom:")
            && !suffix.is_empty()
        {
            out.push(suffix.to_owned());
            out.push(format!("custom:{normalized}"));
        }
    }
    out
}

fn slug(normalized: &str) -> String {
    if normalized.starts_with("custom:") {
        normalized.to_owned()
    } else {
        format!("custom:{normalized}")
    }
}

/// A provider name as the runtime compares it.
pub fn normalize_name(value: &str) -> String {
    lower(value).replace(' ', "-")
}

/// Canonicalize only proven-equivalent route URL components: lowercase scheme and host, drop
/// default ports, drop trailing slash. Mirrors `hermes_cli.route_identity.normalize_route_base_url`
/// for the shapes custom-provider routes use.
pub fn normalize_route_base_url(base_url: &str) -> String {
    let raw = base_url;
    if raw.is_empty() || raw.chars().any(|c| c <= ' ') {
        return raw.to_owned();
    }
    let Some((scheme, rest)) = raw.split_once("://") else {
        return raw.to_owned();
    };
    let (authority, tail) = rest
        .split_once('/')
        .map_or((rest, ""), |(authority, path)| (authority, path));
    let host = authority.to_ascii_lowercase();
    let host = if scheme.eq_ignore_ascii_case("http") {
        host.strip_suffix(":80").unwrap_or(&host).to_owned()
    } else if scheme.eq_ignore_ascii_case("https") {
        host.strip_suffix(":443").unwrap_or(&host).to_owned()
    } else {
        host
    };
    let mut path = if tail.is_empty() {
        String::new()
    } else {
        format!("/{tail}")
    };
    if path.ends_with('/') {
        path.pop();
    }
    format!("{}://{}{}", scheme.to_ascii_lowercase(), host, path)
}

impl CustomProviders {
    /// Explicit boolean capability for `model` on any entry serving `base_url`, matching the
    /// normalized route identity. Mirrors `get_custom_provider_model_capability`.
    pub fn model_capability(&self, model: &str, base_url: &str, capability: &str) -> Option<bool> {
        if model.is_empty() || base_url.is_empty() || capability.is_empty() {
            return None;
        }
        let target = normalize_route_base_url(base_url);
        if target.is_empty() {
            return None;
        }
        for entry in &self.entries {
            if normalize_route_base_url(&entry.base_url) != target {
                continue;
            }
            if let Some(value) = entry.model_capability(model, capability) {
                return Some(value);
            }
        }
        None
    }

    /// `get_custom_provider_model_capability(..., capability="prompt_caching")`.
    pub fn prompt_caching(&self, model: &str, base_url: &str) -> Option<bool> {
        self.model_capability(model, base_url, "prompt_caching")
    }
}

impl CustomProviders {
    /// The entry whose `base_url` matches `base_url` exactly (trailing slash and case folded),
    /// as upstream's route-matching helper identifies an endpoint's owning entry.
    pub fn find_by_base_url(&self, base_url: &str) -> Option<&CustomProvider> {
        let wanted = url_identity(base_url);
        (!wanted.is_empty()).then(|| {
            self.entries
                .iter()
                .find(|entry| url_identity(&entry.base_url) == wanted)
        })?
    }

    /// The entry a named provider routes through, or `None`.
    ///
    /// `builtin` is true when `requested` is a canonical built-in provider name: only a
    /// `providers:` entry under that exact key may claim it, and legacy entries never do. A bare
    /// `custom` or `custom:<name>` is never shadowed.
    pub fn find(&self, requested: &str, builtin: bool) -> Option<&CustomProvider> {
        let wanted = normalize_name(requested);
        if wanted.is_empty() || wanted == "auto" {
            return None;
        }
        let shadowed = builtin && wanted != "custom" && !wanted.starts_with("custom:");
        let matches = |entry: &&CustomProvider| {
            let key = entry.provider_key.as_deref().unwrap_or("");
            if shadowed {
                return normalize_name(key) == wanted;
            }
            aliases(&entry.name, key).contains(&wanted)
        };
        if let Some(found) = self
            .entries
            .iter()
            .filter(|entry| entry.provider_key.is_some())
            .find(matches)
        {
            return Some(found);
        }
        if shadowed {
            return None;
        }
        self.entries
            .iter()
            .filter(|entry| entry.provider_key.is_none())
            .find(matches)
    }
}

#[cfg(test)]
mod tests {
    use crate::model::ModelConfig;

    fn parse(yaml: &str) -> super::CustomProviders {
        ModelConfig::parse(yaml).unwrap().custom_providers
    }

    #[test]
    fn reads_legacy_list_and_providers_dict_in_lookup_order() {
        let found = parse(
            "custom_providers:\n  - name: My Box\n    base_url: http://127.0.0.1:1/v1\n    api_key_env: BOX_KEY\n    transport: responses\n    model: m1\n    extra_headers: {X-A: b, X-N: 3}\nproviders:\n  fast:\n    api: http://127.0.0.1:2/v1\n    default_model: m2\n    key_cmd: echo hi\n  off:\n    api: http://127.0.0.1:3/v1\n    enabled: false\n",
        );
        let names: Vec<_> = found.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["fast", "My Box"]);
        let legacy = &found.entries[1];
        assert_eq!(legacy.key_env.as_deref(), Some("BOX_KEY"));
        assert_eq!(legacy.api_mode.as_deref(), Some("responses"));
        assert_eq!(
            legacy.extra_headers,
            [("X-A".into(), "b".into()), ("X-N".into(), "3".into())]
        );
        assert_eq!(found.entries[0].key_cmd.as_deref(), Some("echo hi"));
        assert_eq!(found.entries[0].model.as_deref(), Some("m2"));
    }

    #[test]
    fn drops_entries_without_a_usable_name_or_url_and_flags_a_mapping() {
        let found = parse(
            "custom_providers:\n  - name: a\n  - base_url: http://x/v1\n  - name: b\n    base_url: nonsense\n  - name: c\n    baseUrl: https://c.test/v1\n    apiKey: k\n",
        );
        assert_eq!(found.entries.len(), 1);
        assert_eq!(found.entries[0].api_key.as_deref(), Some("k"));
        assert!(parse("custom_providers: {a: 1}").legacy_is_mapping);
        assert!(parse("custom_providers: {a: 1}").entries.is_empty());
    }

    #[test]
    fn deduplicates_by_key_and_by_name_url_model() {
        let found = parse(
            "custom_providers:\n  - {name: A, base_url: 'http://h/v1/', model: m}\n  - {name: a, base_url: 'http://H/v1', model: M}\n  - {name: a, base_url: 'http://h/v1', model: other}\nproviders:\n  k: {base_url: 'http://k/v1'}\n  K: {base_url: 'http://k2/v1'}\n",
        );
        assert_eq!(found.entries.len(), 3);
    }

    #[test]
    fn reads_extra_body_tls_and_session_affinity_header() {
        let found = parse(
            "providers:\n  proxy:\n    api: https://proxy.test/v1\n    extra_body:\n      user: proxy-user\n      metadata: {tier: entry}\n    sessionAffinityHeader: x-litellm-session-id\n    ssl_ca_cert: /etc/ssl/private-ca.pem\n    ssl_verify: false\n  strict:\n    api: https://strict.test/v1\n    ssl_verify: 'false'\n",
        );
        let proxy = &found.entries[0];
        assert_eq!(
            proxy.extra_body,
            Some(serde_json::json!({"user": "proxy-user", "metadata": {"tier": "entry"}}))
        );
        assert_eq!(
            proxy.session_affinity_header.as_deref(),
            Some("x-litellm-session-id")
        );
        assert_eq!(
            proxy.ssl_ca_cert.as_deref(),
            Some("/etc/ssl/private-ca.pem")
        );
        assert_eq!(proxy.ssl_verify, Some(super::SslVerify::Bool(false)));
        assert!(proxy.ssl_verify.as_ref().unwrap().is_insecure());
        assert_eq!(
            found.entries[1].ssl_verify,
            Some(super::SslVerify::Text("false".into()))
        );
        assert!(found.entries[1].ssl_verify.as_ref().unwrap().is_insecure());
        assert!(!super::SslVerify::Bool(true).is_insecure());
        assert_eq!(
            found
                .find_by_base_url("https://PROXY.test/v1/")
                .unwrap()
                .name,
            "proxy"
        );
        assert!(
            found
                .find_by_base_url("https://proxy.test/v1/extra")
                .is_none()
        );
    }

    #[test]
    fn reads_per_model_prompt_caching_capabilities_and_context_length() {
        let found = parse(
            "providers:\n  proxy:\n    api: 'https://Gateway.Example/v1/'\n    models:\n      fable: {prompt_caching: true, context_length: 1000000}\n      off: {prompt_caching: false}\n      invalid: {prompt_caching: 'true'}\n",
        );
        let entry = &found.entries[0];
        assert_eq!(entry.models["fable"].prompt_caching, Some(true));
        assert_eq!(entry.models["fable"].context_length, Some(1_000_000));
        assert_eq!(entry.models["off"].prompt_caching, Some(false));
        assert_eq!(entry.models["invalid"].prompt_caching, None);
        assert_eq!(
            found.prompt_caching("fable", "https://gateway.example/v1"),
            Some(true)
        );
        assert_eq!(
            found.prompt_caching("off", "https://gateway.example/v1/"),
            Some(false)
        );
        assert_eq!(
            found.prompt_caching("invalid", "https://gateway.example/v1"),
            None
        );
        assert_eq!(
            found.prompt_caching("fable", "https://other.example/v1"),
            None
        );
        assert_eq!(found.prompt_caching("", "https://gateway.example/v1"), None);
    }

    #[test]
    fn normalizes_route_urls_without_changing_path_case() {
        use super::normalize_route_base_url;
        assert_eq!(
            normalize_route_base_url("HTTPS://Gateway.Example.COM:443/Anthropic/"),
            "https://gateway.example.com/Anthropic"
        );
        assert_eq!(
            normalize_route_base_url("http://localhost:80/v1/"),
            "http://localhost/v1"
        );
        assert_eq!(
            normalize_route_base_url("http://localhost:8080/v1/"),
            "http://localhost:8080/v1"
        );
        assert_eq!(normalize_route_base_url(""), "");
    }

    #[test]
    fn finds_by_alias_and_lets_only_keyed_entries_claim_builtins() {
        let found = parse(
            "custom_providers:\n  - {name: My Box, base_url: 'http://l/v1'}\n  - {name: openai, base_url: 'http://legacy/v1'}\nproviders:\n  Work: {base_url: 'http://w/v1'}\n",
        );
        for name in ["my box", "my-box", "custom:my-box", "CUSTOM:My Box"] {
            assert_eq!(found.find(name, false).unwrap().name, "My Box", "{name}");
        }
        assert_eq!(found.find("custom:work", false).unwrap().name, "Work");
        assert!(found.find("auto", false).is_none());
        assert!(found.find("", false).is_none());
        // A legacy entry never claims a canonical built-in; a keyed one does.
        assert!(found.find("openai", true).is_none());
        assert_eq!(
            found.find("openai", false).unwrap().base_url,
            "http://legacy/v1"
        );
        assert_eq!(found.find("work", true).unwrap().name, "Work");
    }
}
