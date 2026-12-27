//! Shared outbound proxy resolution, modelled on upstream `gateway/platforms/base.py`
//! (`resolve_proxy_url`, `is_host_excluded_by_no_proxy`, `safe_proxy_url_for_log`).
//!
//! Precedence per adapter: its dedicated env var (e.g. `DISCORD_PROXY`), its configured
//! `proxy_url`, then generic `HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY` (any case). Loopback
//! hosts are always bypassed so local test/fake APIs and loopback webhook servers never route
//! through a proxy even when `NO_PROXY` is unset. Credentials are redacted before logging.

use reqwest::ClientBuilder;

/// Normalize one proxy URL; only HTTP(S) and SOCKS5 schemes are accepted.
pub fn normalize_proxy_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    let url = reqwest::Url::parse(&candidate).ok()?;
    let scheme = url.scheme().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "socks5" | "socks5h") {
        return None;
    }
    if url.host_str().is_none_or(|host| host.trim().is_empty()) {
        return None;
    }
    Some(url.to_string())
}

/// Resolve the proxy URL from explicit/configured env candidates.
pub fn resolve_proxy_url(
    platform_env: &str,
    configured: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    let mut candidates: Vec<String> = Vec::new();
    if !platform_env.trim().is_empty()
        && let Some(value) = env(platform_env).filter(|value| !value.trim().is_empty())
    {
        candidates.push(value);
    }
    if let Some(value) = configured.map(str::trim).filter(|value| !value.is_empty()) {
        candidates.push(value.to_owned());
    }
    for name in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Some(value) = env(name).filter(|value| !value.trim().is_empty()) {
            candidates.push(value);
        }
    }
    candidates
        .iter()
        .find_map(|candidate| normalize_proxy_url(candidate))
}

/// Whether `host` matches any `NO_PROXY` entry (`*`, exact, leading-dot / wildcard suffix,
/// host:port). Case-insensitive.
pub fn should_bypass_proxy(host: &str, no_proxy: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() {
        return true;
    }
    let host_no_port = host
        .rsplit_once(':')
        .filter(|(_, port)| port.chars().all(|ch| ch.is_ascii_digit()))
        .map_or(host.as_str(), |(name, _)| name);
    for entry in no_proxy.split(',') {
        let entry = entry.trim().to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        let entry = entry
            .strip_prefix("http://")
            .or_else(|| entry.strip_prefix("https://"))
            .unwrap_or(&entry);
        let entry = entry.trim_end_matches('/');
        if entry == host || entry == host_no_port {
            return true;
        }
        if host_no_port.ends_with(&format!(".{entry}")) {
            return true;
        }
        let suffix = entry.strip_prefix("*.").or_else(|| entry.strip_prefix('.'));
        if let Some(suffix) = suffix
            && !suffix.is_empty()
            && (host_no_port == suffix || host_no_port.ends_with(&format!(".{suffix}")))
        {
            return true;
        }
    }
    false
}

fn host_matches_no_proxy(host: &str, env: &dyn Fn(&str) -> Option<String>) -> bool {
    let mut combined = String::from("127.0.0.1,localhost,::1,::1");
    for name in ["NO_PROXY", "no_proxy"] {
        if let Some(value) = env(name).filter(|value| !value.trim().is_empty()) {
            combined.push(',');
            combined.push_str(&value);
        }
    }
    should_bypass_proxy(host, &combined)
}

/// Resolve a proxy for a specific target host, honoring `NO_PROXY` and loopback bypass.
pub fn resolve_proxy_for_host(
    platform_env: &str,
    configured: Option<&str>,
    target_host: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    if host_matches_no_proxy(target_host, env) {
        return None;
    }
    resolve_proxy_url(platform_env, configured, env)
}

/// Redact userinfo credentials from a proxy URL before logging or returning an error.
pub fn safe_proxy_url_for_log(raw: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(raw) else {
        return "<invalid proxy URL>".to_owned();
    };
    if !url.username().is_empty() {
        let _ = url.set_username("redacted");
    }
    if url.password().is_some() {
        let _ = url.set_password(Some("redacted"));
    }
    url.to_string()
}

/// Attach the resolved proxy (if any) with `NO_PROXY` plus loopback bypass to an existing
/// builder. Invalid proxy configuration is logged redacted and ignored so a bad proxy string
/// cannot crash adapter startup.
pub fn apply_proxy(
    builder: ClientBuilder,
    platform_env: &str,
    configured: Option<&str>,
) -> ClientBuilder {
    let env = |name: &str| hermes_config::credentials::get(name);
    let Some(proxy_url) = resolve_proxy_url(platform_env, configured, &env) else {
        return builder;
    };
    match reqwest::Proxy::all(&proxy_url) {
        Ok(proxy) => {
            let mut no_proxy = String::from("127.0.0.1,localhost,::1");
            for name in ["NO_PROXY", "no_proxy"] {
                if let Some(value) = env(name).filter(|value| !value.trim().is_empty()) {
                    no_proxy.push(',');
                    no_proxy.push_str(&value);
                }
            }
            builder.proxy(proxy.no_proxy(reqwest::NoProxy::from_string(&no_proxy)))
        }
        Err(error) => {
            eprintln!(
                "[gateway] ignoring invalid proxy {}: {error}",
                safe_proxy_url_for_log(&proxy_url)
            );
            builder
        }
    }
}

/// Build a `reqwest::ClientBuilder` carrying the resolved proxy (if any) with `NO_PROXY` plus
/// loopback bypass. Invalid proxy configuration is logged redacted and ignored so a bad proxy
/// string cannot crash adapter startup.
pub fn client_builder(platform_env: &str, configured: Option<&str>) -> ClientBuilder {
    apply_proxy(reqwest::Client::builder(), platform_env, configured)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    #[test]
    fn normalizes_and_redacts_proxy_urls() {
        assert_eq!(
            normalize_proxy_url(" proxy.example:8080 ").as_deref(),
            Some("http://proxy.example:8080/")
        );
        assert_eq!(
            normalize_proxy_url("socks5://127.0.0.1:1080").as_deref(),
            Some("socks5://127.0.0.1:1080")
        );
        assert!(normalize_proxy_url("ftp://proxy.example").is_none());
        assert!(normalize_proxy_url("").is_none());
        let safe = safe_proxy_url_for_log("http://user:secret@proxy.example:8080");
        assert!(safe.contains("redacted"));
        assert!(!safe.contains("secret"));
    }

    #[test]
    fn precedence_platform_then_configured_then_generic_env() {
        let env = env_of(&[
            ("DISCORD_PROXY", "http://platform.example:1"),
            ("HTTPS_PROXY", "http://https.example:2"),
            ("ALL_PROXY", "http://all.example:3"),
        ]);
        assert_eq!(
            resolve_proxy_url("DISCORD_PROXY", Some("http://configured.example:4"), &env)
                .as_deref(),
            Some("http://platform.example:1/")
        );
        let env = env_of(&[("HTTPS_PROXY", "http://https.example:2")]);
        assert_eq!(
            resolve_proxy_url("DISCORD_PROXY", Some("http://configured.example:4"), &env)
                .as_deref(),
            Some("http://configured.example:4/")
        );
        assert_eq!(
            resolve_proxy_url("DISCORD_PROXY", None, &env).as_deref(),
            Some("http://https.example:2/")
        );
        // Invalid platform scheme is skipped for the next valid candidate.
        let env = env_of(&[
            ("DISCORD_PROXY", "ftp://bad"),
            ("HTTPS_PROXY", "http://ok:8"),
        ]);
        assert_eq!(
            resolve_proxy_url("DISCORD_PROXY", None, &env).as_deref(),
            Some("http://ok:8/")
        );
    }

    #[test]
    fn no_proxy_and_loopback_bypass() {
        assert!(should_bypass_proxy("localhost", "localhost"));
        assert!(should_bypass_proxy(
            "api.internal.example",
            ".internal.example"
        ));
        assert!(should_bypass_proxy(
            "api.internal.example",
            "*.internal.example"
        ));
        assert!(should_bypass_proxy("anything", "*"));
        assert!(!should_bypass_proxy(
            "api.example.com",
            "localhost,.internal"
        ));
        let env = env_of(&[
            ("DISCORD_PROXY", "http://proxy:1"),
            ("NO_PROXY", "example.com"),
        ]);
        assert_eq!(
            resolve_proxy_for_host("DISCORD_PROXY", None, "api.example.com", &env),
            None
        );
        assert!(resolve_proxy_for_host("DISCORD_PROXY", None, "127.0.0.1", &env).is_none());
        assert_eq!(
            resolve_proxy_for_host("DISCORD_PROXY", None, "discord.com", &env).as_deref(),
            Some("http://proxy:1/")
        );
    }
}
