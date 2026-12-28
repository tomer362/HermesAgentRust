//! Telegram Bot API network helpers, modelled on upstream
//! `plugins/platforms/telegram/telegram_network.py`.
//!
//! Hostname-preserving IPv4 fallback: requests can be routed through known Telegram API IPv4
//! literals while the URL host, `Host` header and TLS SNI stay `api.telegram.org`. Proxied
//! transports disable the fallback walk, matching upstream.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use serde_json::Value;

pub const TELEGRAM_API_HOST: &str = "api.telegram.org";
pub const MAX_FALLBACK_IPS: usize = 4;
/// Last-resort IPv4 Bot API endpoints (149.154.160.0/20), used when DoH discovery is unavailable.
pub const SEED_FALLBACK_IPS: [&str; 2] = ["149.154.166.110", "149.154.167.220"];

/// Normalize fallback IPv4 literals. Invalid, non-IPv4, and (unless `allow_private`) private,
/// loopback, link-local and unspecified addresses are dropped with all other invalid entries.
/// Duplicates are preserved, matching upstream `_normalize_fallback_ips` / `parse_fallback_ip_env`.
pub fn normalize_fallback_ips(
    values: impl IntoIterator<Item = String>,
    allow_private: bool,
) -> Vec<String> {
    let mut normalized = Vec::new();
    for raw in values {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let Ok(addr) = raw.parse::<IpAddr>() else {
            continue;
        };
        let ip = match addr {
            IpAddr::V4(ip) => ip,
            IpAddr::V6(_) => continue,
        };
        if !allow_private
            && (ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified())
        {
            continue;
        }
        normalized.push(ip.to_string());
    }
    normalized
}

/// Parse a comma-separated `TELEGRAM_FALLBACK_IPS` value.
pub fn parse_fallback_ip_env(value: Option<&str>, allow_private: bool) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    normalize_fallback_ips(
        value.split(',').map(|part| part.trim().to_owned()),
        allow_private,
    )
}

/// Normalized, deduped values with at most [`MAX_FALLBACK_IPS`] non-seed IPs. Seed IPs never
/// count toward the cap and keep their place.
pub fn cap_fallback_ips(values: &[String]) -> Vec<String> {
    let mut ips: Vec<String> = Vec::new();
    for value in values {
        if !ips.iter().any(|seen| seen == value) {
            ips.push(value.clone());
        }
    }
    let mut non_seed_seen = 0usize;
    let mut kept = Vec::new();
    for ip in ips {
        if SEED_FALLBACK_IPS.contains(&ip.as_str()) {
            kept.push(ip);
            continue;
        }
        if non_seed_seen < MAX_FALLBACK_IPS {
            non_seed_seen += 1;
            kept.push(ip);
        }
    }
    kept
}

/// Resolve configured fallback IPs from `extra.fallback_ips` (array or CSV) or
/// `TELEGRAM_FALLBACK_IPS`. The configured list is normalized and capped.
pub fn fallback_ips_from_config(
    extra: &BTreeMap<String, Value>,
    env: &dyn Fn(&str) -> Option<String>,
    allow_private: bool,
) -> Vec<String> {
    let raw_values: Vec<String> = match extra.get("fallback_ips") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(Value::String(text)) => text.split(',').map(str::to_owned).collect(),
        _ => cap_fallback_ips(&parse_fallback_ip_env(
            env("TELEGRAM_FALLBACK_IPS").as_deref(),
            allow_private,
        )),
    };
    cap_fallback_ips(&normalize_fallback_ips(raw_values, allow_private))
}

/// Hosts a Bot API request may reach, for a `NO_PROXY` check: a configured base URL's
/// `host:port`, or `api.telegram.org` plus fallback IPs.
pub fn proxy_target_hosts(base_url: Option<&str>, fallback_ips: &[String]) -> Vec<String> {
    if let Some(base_url) = base_url.map(str::trim).filter(|url| !url.is_empty()) {
        let candidate = if base_url.contains("://") {
            base_url.to_owned()
        } else {
            format!("https://{base_url}")
        };
        if let Ok(url) = reqwest::Url::parse(&candidate)
            && let Some(host) = url.host_str().filter(|host| !host.is_empty())
        {
            let host = if host.contains(':') {
                format!("[{host}]")
            } else {
                host.to_owned()
            };
            let port = url.port_or_known_default();
            return vec![port.map_or(host.clone(), |port| format!("{host}:{port}"))];
        }
    }
    let mut hosts = vec![TELEGRAM_API_HOST.to_owned()];
    hosts.extend(fallback_ips.iter().cloned());
    hosts
}

/// Request attempt order: sticky path first, then configured IPv4 literals, then the hostname
/// (`None`). Mirrors upstream `TelegramFallbackTransport._attempt_order`.
pub fn fallback_attempt_order(
    sticky: Option<&str>,
    fallback_ips: &[String],
) -> Vec<Option<String>> {
    let mut order: Vec<Option<String>> = Vec::new();
    if let Some(sticky) = sticky {
        order.push(Some(sticky.to_owned()));
    }
    for ip in fallback_ips {
        if !order
            .iter()
            .any(|entry| entry.as_deref() == Some(ip.as_str()))
        {
            order.push(Some(ip.clone()));
        }
    }
    if !order.iter().any(Option::is_none) {
        order.push(None);
    }
    order
}

/// Build a reqwest client whose resolver maps `host:port` to `ip`, preserving the URL host for
/// the `Host` header and TLS SNI. Used for the fallback walk.
pub fn fallback_client_builder(
    platform_env: &str,
    configured_proxy: Option<&str>,
    host: &str,
    ip: &str,
    port: u16,
) -> Option<reqwest::Client> {
    let ip: Ipv4Addr = ip.parse().ok()?;
    let client = crate::proxy::client_builder(platform_env, configured_proxy)
        .connect_timeout(std::time::Duration::from_secs(10))
        .resolve(host, SocketAddr::new(IpAddr::V4(ip), port))
        .build()
        .ok()?;
    Some(client)
}

/// Normalize Bot API `base_url` / `base_file_url` like upstream `bot_api_urls`: only a bare
/// server URL (no path) gets the Bot API `/bot` / `/file/bot` path; configured paths are used
/// as written.
pub fn bot_api_urls(extra: &BTreeMap<String, Value>) -> (Option<String>, Option<String>) {
    let normalize = |url: Option<&str>, suffix: &str| -> Option<String> {
        let url = url?.trim();
        if url.is_empty() {
            return None;
        }
        let parsed = reqwest::Url::parse(url).ok();
        let bare = parsed
            .as_ref()
            .is_none_or(|parsed| parsed.path().is_empty() || parsed.path() == "/");
        Some(if bare {
            format!("{}{suffix}", url.trim_end_matches('/'))
        } else {
            url.to_owned()
        })
    };
    let base = extra.get("base_url").and_then(Value::as_str);
    let file = extra.get("base_file_url").and_then(Value::as_str).or(base);
    (normalize(base, "/bot"), normalize(file, "/file/bot"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_caps_fallback_ip_env() {
        let ips = parse_fallback_ip_env(
            Some("149.154.167.220, bad, 2001:67c:4e8:f004::9,149.154.167.220,10.0.0.1"),
            false,
        );
        assert_eq!(ips, vec!["149.154.167.220", "149.154.167.220"]);
        assert!(parse_fallback_ip_env(None, false).is_empty());
        assert_eq!(
            parse_fallback_ip_env(Some("127.0.0.1,10.0.0.1"), true),
            vec!["127.0.0.1", "10.0.0.1"]
        );
        let mut configured: Vec<String> = (1..=8).map(|n| format!("149.154.160.{n}")).collect();
        configured.extend(SEED_FALLBACK_IPS.iter().map(|ip| (*ip).to_owned()));
        configured.insert(0, "149.154.160.1".to_owned());
        let capped = cap_fallback_ips(&configured);
        assert_eq!(
            capped,
            vec![
                "149.154.160.1",
                "149.154.160.2",
                "149.154.160.3",
                "149.154.160.4",
                "149.154.166.110",
                "149.154.167.220",
            ]
        );
    }

    #[test]
    fn selects_from_config_and_computes_proxy_targets() {
        let mut extra = BTreeMap::new();
        extra.insert(
            "fallback_ips".to_owned(),
            serde_json::json!(["149.154.167.220", "999.1.1.1"]),
        );
        let none = |_: &str| None;
        assert_eq!(
            fallback_ips_from_config(&extra, &none, false),
            vec!["149.154.167.220"]
        );
        let env = |name: &str| {
            (name == "TELEGRAM_FALLBACK_IPS").then(|| "149.154.167.221,10.0.0.1".to_owned())
        };
        assert_eq!(
            fallback_ips_from_config(&BTreeMap::new(), &env, false),
            vec!["149.154.167.221"]
        );
        assert_eq!(
            proxy_target_hosts(None, &["149.154.167.220".to_owned()]),
            vec!["api.telegram.org", "149.154.167.220"]
        );
        assert_eq!(
            proxy_target_hosts(Some("http://127.0.0.1:8081/bot"), &[]),
            vec!["127.0.0.1:8081"]
        );
    }

    #[test]
    fn attempt_order_is_sticky_then_ips_then_hostname() {
        let ips = vec!["149.154.167.220".to_owned(), "149.154.167.221".to_owned()];
        assert_eq!(
            fallback_attempt_order(None, &ips),
            vec![
                Some("149.154.167.220".to_owned()),
                Some("149.154.167.221".to_owned()),
                None,
            ]
        );
        assert_eq!(
            fallback_attempt_order(Some("149.154.167.221"), &ips),
            vec![
                Some("149.154.167.221".to_owned()),
                Some("149.154.167.220".to_owned()),
                None,
            ]
        );
    }

    #[test]
    fn normalizes_bot_api_urls_only_when_bare() {
        let mut extra = BTreeMap::new();
        extra.insert(
            "base_url".to_owned(),
            serde_json::json!("http://127.0.0.1:8081"),
        );
        assert_eq!(
            bot_api_urls(&extra),
            (
                Some("http://127.0.0.1:8081/bot".to_owned()),
                Some("http://127.0.0.1:8081/file/bot".to_owned()),
            )
        );
        extra.insert(
            "base_url".to_owned(),
            serde_json::json!("https://x.test/tg/"),
        );
        assert_eq!(
            bot_api_urls(&extra),
            (
                Some("https://x.test/tg/".to_owned()),
                Some("https://x.test/tg/".to_owned()),
            )
        );
        let mut custom = BTreeMap::new();
        custom.insert(
            "base_url".to_owned(),
            serde_json::json!("https://x.test/tg/"),
        );
        custom.insert(
            "base_file_url".to_owned(),
            serde_json::json!("https://files.test/f"),
        );
        assert_eq!(
            bot_api_urls(&custom),
            (
                Some("https://x.test/tg/".to_owned()),
                Some("https://files.test/f".to_owned()),
            )
        );
    }
}
