use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use saphyr::Scalar;

use crate::yaml::{document_for, field, scalar};

/// The backend selections of the `web` section: `backend` serves both tools unless
/// `search_backend` or `extract_backend` pins one capability. Values are trimmed and
/// lower-cased; an empty string means unset, as upstream's `_configured_backend` reads them.
#[derive(Clone, Debug, PartialEq)]
pub struct WebConfig {
    pub backend: String,
    pub search_backend: String,
    pub extract_backend: String,
    /// `web.extract_char_limit` clamped to `[2000, 500000]` (default 15000).
    pub extract_char_limit: usize,
    /// `web.extract_timeout` seconds for one extract dispatch (default 120; <= 0 disables the cap).
    pub extract_timeout_secs: f64,
    /// `web.cache_enabled` (default on): both the search memo and the extract disk cache.
    pub cache_enabled: bool,
    /// `web.cache_ttl_minutes` in seconds (default 20 minutes, clamped 1 to 1440 minutes).
    pub cache_ttl_secs: u64,
    /// `web.cache_exempt_hosts`: hosts that always fetch live (exact, `*.` or parent domain).
    pub cache_exempt_hosts: Vec<String>,
    /// `web.keyless_fallback` (default on): the anonymous keyless web tier.
    pub keyless_fallback: bool,
    /// `web.keyless_rescue` (default on): one-shot keyless-ring rescue for a failed backend.
    pub keyless_rescue: bool,
    /// `web.provider_tier.<name>`: `free`, `paid` or anything else (treated as auto).
    pub provider_tiers: BTreeMap<String, String>,
    /// Legacy managed selection flag (`web.use_gateway: true` means `nous`).
    pub use_gateway: bool,
    /// `web.xai`: model, domain filters (max 5, mutually exclusive) and timeout.
    pub xai_model: String,
    pub xai_allowed_domains: Vec<String>,
    pub xai_excluded_domains: Vec<String>,
    pub xai_timeout_secs: f64,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            backend: String::new(),
            search_backend: String::new(),
            extract_backend: String::new(),
            extract_char_limit: 15_000,
            extract_timeout_secs: 120.0,
            cache_enabled: true,
            cache_ttl_secs: 20 * 60,
            cache_exempt_hosts: Vec::new(),
            keyless_fallback: true,
            keyless_rescue: true,
            provider_tiers: BTreeMap::new(),
            use_gateway: false,
            xai_model: String::new(),
            xai_allowed_domains: Vec::new(),
            xai_excluded_domains: Vec::new(),
            xai_timeout_secs: 90.0,
        }
    }
}

impl WebConfig {
    /// A missing or non-mapping `web` section leaves every selection unset.
    pub fn parse(document: &str) -> io::Result<Self> {
        let root = document_for(document)?;
        let Some(section) = root.as_ref().and_then(|root| field(root, "web")) else {
            return Ok(Self::default());
        };
        if !section.is_mapping() {
            return Ok(Self::default());
        }
        let read = |name: &str| {
            field(section, name)
                .and_then(|node| match scalar(node) {
                    Some(Scalar::String(text)) => Some(text.trim().to_lowercase()),
                    _ => None,
                })
                .unwrap_or_default()
        };
        // Python truthiness: `bool(value)` of whatever YAML produced, unset meaning on.
        let flag_or = |name: &str, default: bool| match field(section, name).and_then(scalar) {
            None | Some(Scalar::Null) => default,
            Some(Scalar::Boolean(flag)) => flag,
            Some(Scalar::Integer(number)) => number != 0,
            Some(Scalar::FloatingPoint(number)) => f64::from(number) != 0.0,
            Some(Scalar::String(text)) => !text.is_empty(),
        };
        let cache_enabled = flag_or("cache_enabled", true);
        let keyless_fallback = flag_or("keyless_fallback", true);
        let keyless_rescue = flag_or("keyless_rescue", true);
        let use_gateway = field(section, "use_gateway").is_some_and(truthy);
        let mut provider_tiers = BTreeMap::new();
        if let Some(mapping) = field(section, "provider_tier").and_then(|node| node.as_mapping()) {
            for (key, value) in mapping {
                let (Some(Scalar::String(name)), Some(value)) = (scalar(key), scalar(value)) else {
                    continue;
                };
                let name = name.trim().to_lowercase();
                if name.is_empty() {
                    continue;
                }
                let value = match value {
                    Scalar::String(text) => text.trim().to_lowercase(),
                    Scalar::Boolean(flag) => flag.to_string(),
                    Scalar::Integer(number) => number.to_string(),
                    Scalar::FloatingPoint(number) => f64::from(number).to_string(),
                    _ => continue,
                };
                provider_tiers.insert(name, value);
            }
        }
        let (xai_model, xai_allowed_domains, xai_excluded_domains, xai_timeout_secs) =
            match field(section, "xai") {
                Some(node) if node.is_mapping() => {
                    let model = field(node, "model")
                        .and_then(scalar)
                        .and_then(|value| match value {
                            Scalar::String(text) => Some(text.trim().to_owned()),
                            _ => None,
                        })
                        .unwrap_or_default();
                    let domains = |name: &str| {
                        field(node, name)
                            .and_then(|value| value.as_sequence())
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(|item| match scalar(item) {
                                        Some(Scalar::String(text)) => {
                                            let text = text.trim();
                                            (!text.is_empty()).then(|| text.to_owned())
                                        }
                                        _ => None,
                                    })
                                    .take(5)
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default()
                    };
                    let timeout = match field(node, "timeout").and_then(scalar) {
                        Some(Scalar::Integer(number)) => number as f64,
                        Some(Scalar::FloatingPoint(number)) => f64::from(number),
                        Some(Scalar::String(text)) => text.trim().parse::<f64>().unwrap_or(90.0),
                        Some(Scalar::Boolean(flag)) => f64::from(u8::from(flag)),
                        _ => 90.0,
                    };
                    let timeout = if timeout.is_nan() { 90.0 } else { timeout };
                    (
                        model,
                        domains("allowed_domains"),
                        domains("excluded_domains"),
                        timeout,
                    )
                }
                _ => (String::new(), Vec::new(), Vec::new(), 90.0),
            };
        let extract_char_limit = match field(section, "extract_char_limit").and_then(scalar) {
            Some(Scalar::Integer(number)) => number,
            Some(Scalar::FloatingPoint(number)) if f64::from(number).is_finite() => {
                f64::from(number) as i64
            }
            Some(Scalar::String(text)) => text.trim().parse::<i64>().unwrap_or(15_000),
            Some(Scalar::Boolean(flag)) => i64::from(flag),
            _ => 15_000,
        }
        .clamp(2_000, 500_000) as usize;
        let extract_timeout = match field(section, "extract_timeout").and_then(scalar) {
            Some(Scalar::Integer(number)) => Some(number as f64),
            Some(Scalar::FloatingPoint(number)) if f64::from(number).is_finite() => {
                Some(f64::from(number))
            }
            Some(Scalar::String(text)) => text
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite()),
            Some(Scalar::Boolean(flag)) => Some(f64::from(u8::from(flag))),
            _ => None,
        }
        .unwrap_or(120.0);
        let minutes = match field(section, "cache_ttl_minutes").and_then(scalar) {
            Some(Scalar::Integer(number)) => number as f64,
            Some(Scalar::FloatingPoint(number)) => f64::from(number),
            Some(Scalar::String(text)) => text.trim().parse::<f64>().unwrap_or(20.0),
            Some(Scalar::Boolean(flag)) => f64::from(u8::from(flag)),
            _ => 20.0,
        };
        let minutes = if minutes.is_nan() { 20.0 } else { minutes };
        let cache_exempt_hosts = field(section, "cache_exempt_hosts")
            .and_then(|node| node.as_sequence())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| match scalar(item) {
                        Some(Scalar::String(text)) => Some(text.to_string()),
                        Some(Scalar::Integer(number)) => Some(number.to_string()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            backend: read("backend"),
            search_backend: read("search_backend"),
            extract_backend: read("extract_backend"),
            extract_char_limit,
            extract_timeout_secs: extract_timeout,
            cache_enabled,
            cache_ttl_secs: (minutes.clamp(1.0, 1440.0) * 60.0) as u64,
            cache_exempt_hosts,
            keyless_fallback,
            keyless_rescue,
            provider_tiers,
            use_gateway,
            xai_model,
            xai_allowed_domains,
            xai_excluded_domains,
            xai_timeout_secs,
        })
    }

    /// `web.provider_tier.<name>`: `free`, `paid`, else `auto` (anything else or unset).
    pub fn provider_tier(&self, name: &str) -> &str {
        match self
            .provider_tiers
            .get(&name.trim().to_lowercase())
            .map(String::as_str)
        {
            Some("free") => "free",
            Some("paid") => "paid",
            _ => "auto",
        }
    }

    /// `plugins/web/keyless_mcp.py::use_keyless`: `free` forces keyless, `paid` forces the
    /// keyed path, `auto` is keyless only without a key while the keyless tier is enabled.
    pub fn use_keyless(&self, name: &str, has_key: bool) -> bool {
        match self.provider_tier(name) {
            "free" => true,
            "paid" => false,
            _ => !has_key && self.keyless_fallback,
        }
    }
}

/// The `security.website_blocklist` section as upstream's `tools/website_policy.py` reads it.
/// `enabled` defaults to off; list fields keep only their string items.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebsiteBlocklist {
    pub enabled: bool,
    pub domains: Vec<String>,
    pub shared_files: Vec<String>,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// An empty or null section counts as an empty mapping; other non-mappings are errors.
fn mapping_section<'doc, 'input>(
    parent: &'doc saphyr::Yaml<'input>,
    name: &str,
    label: &str,
) -> io::Result<Option<&'doc saphyr::Yaml<'input>>> {
    match field(parent, name) {
        None => Ok(None),
        Some(node) if node.is_mapping() => Ok(Some(node)),
        Some(node) if matches!(scalar(node), Some(Scalar::Null)) => Ok(None),
        Some(_) => Err(invalid(format!("{label} must be a mapping"))),
    }
}

fn list_field(section: &saphyr::Yaml<'_>, name: &str) -> io::Result<Vec<String>> {
    let Some(node) = field(section, name) else {
        return Ok(Vec::new());
    };
    if let Some(items) = node.as_sequence() {
        return Ok(items
            .iter()
            .filter_map(|item| match scalar(item) {
                Some(Scalar::String(text)) => Some(text.to_string()),
                _ => None,
            })
            .collect());
    }
    // Python coerces falsy values to an empty list before the type check.
    let falsy = match scalar(node) {
        Some(Scalar::Null | Scalar::Boolean(false) | Scalar::Integer(0)) => true,
        Some(Scalar::String(text)) => text.is_empty(),
        Some(Scalar::FloatingPoint(value)) => f64::from(value) == 0.0,
        _ => node.as_mapping().is_some_and(|map| map.is_empty()),
    };
    if falsy {
        Ok(Vec::new())
    } else {
        Err(invalid(format!(
            "security.website_blocklist.{name} must be a list"
        )))
    }
}

impl WebsiteBlocklist {
    /// Errors carry upstream's `WebsitePolicyError` wording; callers fail open on them.
    pub fn parse(document: &str) -> io::Result<Self> {
        let root = document_for(document).map_err(|_| invalid("Invalid config YAML"))?;
        let Some(root) = root else {
            return Ok(Self::default());
        };
        if !root.is_mapping() {
            return Err(invalid("config root must be a mapping"));
        }
        let Some(security) = mapping_section(&root, "security", "security")? else {
            return Ok(Self::default());
        };
        let Some(section) =
            mapping_section(security, "website_blocklist", "security.website_blocklist")?
        else {
            return Ok(Self::default());
        };
        let enabled = match field(section, "enabled") {
            None => false,
            Some(node) => match scalar(node) {
                Some(Scalar::Boolean(value)) => value,
                _ => {
                    return Err(invalid(
                        "security.website_blocklist.enabled must be a boolean",
                    ));
                }
            },
        };
        Ok(Self {
            enabled,
            domains: list_field(section, "domains")?,
            shared_files: list_field(section, "shared_files")?,
        })
    }
}

/// A CIDR block from `security.fake_ip_ranges`; host bits are masked off as Python's
/// `ip_network(..., strict=False)` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cidr {
    network: IpAddr,
    prefix: u8,
}

fn masked(ip: IpAddr, prefix: u8) -> u128 {
    let (bits, width) = match ip {
        IpAddr::V4(v4) => (u128::from(u32::from(v4)), 32u8),
        IpAddr::V6(v6) => (u128::from(v6), 128u8),
    };
    let host = u32::from(width - prefix);
    if host >= 128 {
        0
    } else {
        (bits >> host) << host
    }
}

fn contiguous_prefix(bits: u128, width: u8) -> Option<u8> {
    let offset = 128u32 - u32::from(width);
    let aligned = bits << offset;
    let ones = aligned.leading_ones() as u8;
    let expected = if ones == 0 {
        0
    } else {
        (u128::MAX << (128 - u32::from(ones))) >> offset
    };
    (bits == expected).then_some(ones)
}

fn netmask_prefix(ip: IpAddr, text: &str) -> Option<u8> {
    match ip {
        IpAddr::V4(_) => {
            let mask: Ipv4Addr = text.parse().ok()?;
            contiguous_prefix(u128::from(u32::from(mask)), 32)
        }
        IpAddr::V6(_) => {
            let mask: Ipv6Addr = text.parse().ok()?;
            contiguous_prefix(u128::from(mask), 128)
        }
    }
}

impl Cidr {
    /// `a.b.c.d/len`, `x::/len`, a netmask (`a.b.c.d/255.255.0.0`) or a bare address.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (addr, raw_prefix) = match text.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix)),
            None => (text, None),
        };
        let ip: IpAddr = addr.parse().ok()?;
        let width = if ip.is_ipv4() { 32 } else { 128 };
        let prefix = match raw_prefix {
            None => width,
            Some(prefix) => match prefix.trim().parse::<u8>() {
                Ok(prefix) => prefix,
                Err(_) => netmask_prefix(ip, prefix.trim())?,
            },
        };
        if prefix > width {
            return None;
        }
        let bits = masked(ip, prefix);
        let network = match ip {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::from(u32::try_from(bits).ok()?)),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::from(bits)),
        };
        Some(Self { network, prefix })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        ip.is_ipv4() == self.network.is_ipv4()
            && masked(ip, self.prefix) == masked(self.network, self.prefix)
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.contains(other.network) || other.contains(self.network)
    }
}

/// Address classes a `fake_ip_ranges` declaration can never excuse (upstream's
/// `_FAKE_IP_UNDECLARABLE_NETWORKS`); overlapping entries are dropped.
const UNDECLARABLE: &[&str] = &[
    "0.0.0.0/32",
    "127.0.0.0/8",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "169.254.0.0/16",
    "100.64.0.0/10",
    "::/128",
    "::1/128",
    "fc00::/7",
    "fe80::/10",
];

/// The SSRF-gate keys of the config: `security.allow_private_urls` (or the legacy
/// `browser.allow_private_urls`) and `security.fake_ip_ranges`. Both default to the
/// restrictive value; an unreadable config yields the defaults.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrivateUrlPolicy {
    pub allow_private: bool,
    pub fake_ip_ranges: Vec<Cidr>,
}

/// Python truthiness as `is_truthy_value(value, default=False)` reads it.
fn truthy(node: &saphyr::Yaml<'_>) -> bool {
    match scalar(node) {
        Some(Scalar::Boolean(value)) => value,
        Some(Scalar::String(text)) => {
            matches!(
                text.trim().to_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        }
        Some(Scalar::Integer(value)) => value != 0,
        Some(Scalar::FloatingPoint(value)) => f64::from(value) != 0.0,
        Some(Scalar::Null) => false,
        None => {
            node.as_sequence().is_some_and(|items| !items.is_empty())
                || node.as_mapping().is_some_and(|map| !map.is_empty())
        }
    }
}

/// Text of a scalar entry (Python stringifies list items); non-scalars give nothing.
fn entry_text(node: &saphyr::Yaml<'_>) -> Option<String> {
    match scalar(node)? {
        Scalar::String(text) => Some(text.to_string()),
        Scalar::Integer(value) => Some(value.to_string()),
        _ => None,
    }
}

impl PrivateUrlPolicy {
    pub fn parse(document: &str) -> Self {
        let Ok(Some(root)) = document_for(document) else {
            return Self::default();
        };
        let section = |name: &str| field(&root, name).filter(|node| node.is_mapping());
        let allow_private = ["security", "browser"].iter().any(|name| {
            section(name)
                .and_then(|block| field(block, "allow_private_urls"))
                .is_some_and(truthy)
        });
        let entries: Vec<String> = section("security")
            .and_then(|block| field(block, "fake_ip_ranges"))
            .map(|node| match node.as_sequence() {
                Some(items) => items.iter().filter_map(entry_text).collect(),
                None => entry_text(node).into_iter().collect(),
            })
            .unwrap_or_default();
        let undeclarable: Vec<Cidr> = UNDECLARABLE.iter().filter_map(|n| Cidr::parse(n)).collect();
        let fake_ip_ranges = entries
            .iter()
            .filter_map(|entry| Cidr::parse(entry))
            .filter(|net| {
                undeclarable
                    .iter()
                    .all(|bad| net.network.is_ipv4() != bad.network.is_ipv4() || !net.overlaps(bad))
            })
            .collect();
        Self {
            allow_private,
            fake_ip_ranges,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_url_policy_defaults_restrictive_and_validates_fake_ranges() {
        assert_eq!(PrivateUrlPolicy::parse(""), PrivateUrlPolicy::default());
        assert_eq!(
            PrivateUrlPolicy::parse("- x\n"),
            PrivateUrlPolicy::default()
        );
        assert!(!PrivateUrlPolicy::parse("security:\n  allow_private_urls: false\n").allow_private);
        assert!(!PrivateUrlPolicy::parse("security:\n  allow_private_urls: 'no'\n").allow_private);
        assert!(PrivateUrlPolicy::parse("security:\n  allow_private_urls: true\n").allow_private);
        assert!(PrivateUrlPolicy::parse("security:\n  allow_private_urls: 'Yes'\n").allow_private);
        assert!(PrivateUrlPolicy::parse("browser:\n  allow_private_urls: true\n").allow_private);
        let policy = PrivateUrlPolicy::parse(
            "security:\n  fake_ip_ranges: [198.18.0.0/15, 0.0.0.0/0, 10.1.0.0/16, ::/0, junk, 100.64.0.0/10, 203.0.113.9]\n",
        );
        let fake = |ip: &str| {
            policy
                .fake_ip_ranges
                .iter()
                .any(|net| net.contains(ip.parse().unwrap()))
        };
        assert!(fake("198.19.255.1") && fake("203.0.113.9"));
        assert!(
            !fake("198.20.0.1") && !fake("10.1.2.3") && !fake("127.0.0.1") && !fake("100.64.0.1")
        );
        assert_eq!(policy.fake_ip_ranges.len(), 2);
        let single = PrivateUrlPolicy::parse("security:\n  fake_ip_ranges: 198.18.0.0/15\n");
        assert_eq!(single.fake_ip_ranges.len(), 1);
        let netmask = PrivateUrlPolicy::parse(
            "security:\n  fake_ip_ranges: [198.18.0.0/255.255.0.0, 198.19.0.0/255.0.255.0]\n",
        );
        assert_eq!(netmask.fake_ip_ranges.len(), 1);
        assert!(netmask.fake_ip_ranges[0].contains("198.18.255.1".parse().unwrap()));
        assert!(!netmask.fake_ip_ranges[0].contains("198.19.0.1".parse().unwrap()));
        let v6 = Cidr::parse("ffff::/ffff:ffff::").unwrap();
        assert!(v6.contains("ffff::1".parse().unwrap()));
        assert!(!v6.contains("ffff:1::".parse().unwrap()));
    }

    #[test]
    fn reads_the_website_blocklist() {
        let list = WebsiteBlocklist::parse(
            "security:\n  website_blocklist:\n    enabled: true\n    domains: [a.com, 5, '*.b.org']\n    shared_files:\n",
        )
        .unwrap();
        assert!(list.enabled);
        assert_eq!(list.domains, ["a.com", "*.b.org"]);
        assert!(list.shared_files.is_empty());
        assert_eq!(
            WebsiteBlocklist::parse("").unwrap(),
            WebsiteBlocklist::default()
        );
        assert!(!WebsiteBlocklist::parse("security:\n").unwrap().enabled);
    }

    #[test]
    fn website_blocklist_type_errors_match_upstream_wording() {
        let message = |doc: &str| WebsiteBlocklist::parse(doc).unwrap_err().to_string();
        assert_eq!(message("- a\n"), "config root must be a mapping");
        assert_eq!(message("security: x\n"), "security must be a mapping");
        assert_eq!(
            message("security:\n  website_blocklist: x\n"),
            "security.website_blocklist must be a mapping"
        );
        assert_eq!(
            message("security:\n  website_blocklist:\n    enabled: 'yes'\n"),
            "security.website_blocklist.enabled must be a boolean"
        );
        assert_eq!(
            message("security:\n  website_blocklist:\n    domains: a.com\n"),
            "security.website_blocklist.domains must be a list"
        );
    }

    #[test]
    fn reads_the_three_selections() {
        let config = WebConfig::parse(
            "web:\n  backend: ' Tavily '\n  search_backend: brave-free\n  extract_backend: null\n",
        )
        .unwrap();
        assert_eq!(config.backend, "tavily");
        assert_eq!(config.search_backend, "brave-free");
        assert_eq!(config.extract_backend, "");
    }

    #[test]
    fn reads_the_cache_settings_with_upstream_defaults_and_clamps() {
        let defaults = WebConfig::parse("web:\n  backend: exa\n").unwrap();
        assert!(defaults.cache_enabled);
        assert_eq!(defaults.cache_ttl_secs, 20 * 60);
        assert!(defaults.cache_exempt_hosts.is_empty());
        let config = WebConfig::parse(
            "web:\n  cache_enabled: false\n  cache_ttl_minutes: 5000\n  cache_exempt_hosts: [a.dev, '*.b.dev', 7, null]\n",
        )
        .unwrap();
        assert!(!config.cache_enabled);
        assert_eq!(config.cache_ttl_secs, 1440 * 60);
        assert_eq!(config.cache_exempt_hosts, ["a.dev", "*.b.dev", "7"]);
        let low = WebConfig::parse("web:\n  cache_ttl_minutes: 0.2\n").unwrap();
        assert_eq!(low.cache_ttl_secs, 60);
        let junk = WebConfig::parse("web:\n  cache_ttl_minutes: soon\n").unwrap();
        assert_eq!(junk.cache_ttl_secs, 20 * 60);
    }

    #[test]
    fn reads_keyless_tiers_gateway_and_xai_settings() {
        let config = WebConfig::parse(
            "web:\n  keyless_fallback: false\n  keyless_rescue: false\n  use_gateway: true\n  provider_tier:\n    Exa: FREE\n    parallel: paid\n    keenable: bogus\n  xai:\n    model: grok-test\n    allowed_domains: [' a.com ', '', 7, b.com, c.com, d.com, e.com, f.com]\n    timeout: 12.5\n",
        )
        .unwrap();
        assert!(!config.keyless_fallback);
        assert!(!config.keyless_rescue);
        assert!(config.use_gateway);
        assert_eq!(config.provider_tier("exa"), "free");
        assert_eq!(config.provider_tier("PARALLEL"), "paid");
        assert_eq!(config.provider_tier("keenable"), "auto");
        assert_eq!(config.provider_tier("unset"), "auto");
        assert!(config.use_keyless("exa", true));
        assert!(!config.use_keyless("parallel", false));
        assert!(!config.use_keyless("keenable", false));
        assert_eq!(config.xai_model, "grok-test");
        assert_eq!(
            config.xai_allowed_domains,
            ["a.com", "b.com", "c.com", "d.com", "e.com"]
        );
        assert_eq!(config.xai_timeout_secs, 12.5);
        let defaults = WebConfig::parse("web: {}\n").unwrap();
        assert!(defaults.keyless_fallback && defaults.keyless_rescue);
        assert!(!defaults.use_gateway);
        assert_eq!(defaults.xai_timeout_secs, 90.0);
        // auto + no key follows keyless_fallback; with a key it prefers the keyed path.
        assert!(defaults.use_keyless("exa", false));
        assert!(!defaults.use_keyless("exa", true));
    }

    #[test]
    fn reads_extract_char_limit_and_timeout_with_clamping_and_defaults() {
        let defaults = WebConfig::parse("web: {}\n").unwrap();
        assert_eq!(defaults.extract_char_limit, 15_000);
        assert_eq!(defaults.extract_timeout_secs, 120.0);
        let configured =
            WebConfig::parse("web:\n  extract_char_limit: 2500\n  extract_timeout: 12.5\n")
                .unwrap();
        assert_eq!(configured.extract_char_limit, 2_500);
        assert_eq!(configured.extract_timeout_secs, 12.5);
        let clamped =
            WebConfig::parse("web:\n  extract_char_limit: 10\n  extract_timeout: '0'\n").unwrap();
        assert_eq!(clamped.extract_char_limit, 2_000);
        assert_eq!(clamped.extract_timeout_secs, 0.0);
        let high = WebConfig::parse("web:\n  extract_char_limit: 9999999\n").unwrap();
        assert_eq!(high.extract_char_limit, 500_000);
        let bad = WebConfig::parse("web:\n  extract_char_limit: nope\n  extract_timeout: nope\n")
            .unwrap();
        assert_eq!(bad.extract_char_limit, 15_000);
        assert_eq!(bad.extract_timeout_secs, 120.0);
        assert_eq!(
            WebConfig::parse("web:\n  extract_char_limit: 5000.9\n")
                .unwrap()
                .extract_char_limit,
            5_000
        );
    }

    #[test]
    fn missing_or_malformed_sections_are_unset() {
        assert_eq!(WebConfig::parse("").unwrap(), WebConfig::default());
        assert_eq!(
            WebConfig::parse("web: nope\n").unwrap(),
            WebConfig::default()
        );
    }
}
