//! The user-managed website blocklist, as `tools/website_policy.py` reads it:
//! `security.website_blocklist` in the profile's `config.yaml` plus optional shared list files.
//! A malformed config fails open (no policy), so a typo cannot disable every web tool. The parsed
//! policy is cached per profile for 30 seconds (`Policy::load_cached`, used by the web tools);
//! `Policy::load` stays uncached for direct callers/tests.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use hermes_config::web::WebsiteBlocklist;
use serde_json::{Value, json};

/// How long a parsed policy stays cached (`_CACHE_TTL_SECONDS`).
pub const CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Clone)]
enum CachedPolicy {
    Disabled,
    Enabled(Policy),
}

static POLICY_CACHE: LazyLock<Mutex<HashMap<PathBuf, (Instant, CachedPolicy)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Drop every cached policy (tests/config changes).
#[cfg(test)]
pub(crate) fn clear_cache() {
    POLICY_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

/// One normalized blocklist rule and where it came from (`config` or a shared file path).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub pattern: String,
    pub source: String,
}

/// An enabled policy; a disabled or unreadable one is represented by no policy at all.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    pub rules: Vec<Rule>,
}

/// Why a URL was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub host: String,
    pub rule: String,
    pub source: String,
    pub message: String,
}

impl Block {
    /// The `blocked_by_policy` object attached to refused extract entries.
    pub fn json(&self) -> Value {
        json!({"host": self.host, "rule": self.rule, "source": self.source})
    }
}

/// Reduce a rule (bare host, URL or `host/path`) to a lowercase host; blanks and comments are
/// dropped.
fn normalize_rule(rule: &str) -> Option<String> {
    let value = rule.trim().to_lowercase();
    if value.is_empty() || value.starts_with('#') {
        return None;
    }
    let value = match value.split_once("://") {
        Some((_, rest)) => {
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            if end > 0 {
                rest[..end].to_owned()
            } else {
                // No netloc: urlparse leaves the remainder as the path.
                let path = rest.split(['?', '#']).next().unwrap_or_default();
                path.to_owned()
            }
        }
        None => value,
    };
    let host = value.split('/').next().unwrap_or_default().trim();
    let host = host.trim_end_matches('.');
    let host = host.strip_prefix("www.").unwrap_or(host);
    (!host.is_empty()).then(|| host.to_owned())
}

fn expand_home(text: &str) -> PathBuf {
    if let Some(rest) = text.strip_prefix('~')
        && (rest.is_empty() || rest.starts_with(['/', '\\']))
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return PathBuf::from(home).join(rest.trim_start_matches(['/', '\\']));
    }
    PathBuf::from(text)
}

/// Rules from a shared list file; a missing or unreadable file yields nothing.
fn file_rules(path: &Path) -> Vec<String> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return Vec::new();
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    text.lines().filter_map(normalize_rule).collect()
}

impl Policy {
    /// Build from a parsed section. `profile` anchors relative shared-file paths.
    pub fn from_blocklist(list: &WebsiteBlocklist, profile: &Path) -> Option<Self> {
        if !list.enabled {
            return None;
        }
        let mut pairs: Vec<(String, String)> = list
            .domains
            .iter()
            .filter_map(|rule| normalize_rule(rule))
            .map(|rule| (rule, "config".to_owned()))
            .collect();
        for shared in &list.shared_files {
            if shared.trim().is_empty() {
                continue;
            }
            let expanded = expand_home(shared);
            let path = if expanded.is_absolute() {
                expanded
            } else {
                let joined = profile.join(expanded);
                std::fs::canonicalize(&joined).unwrap_or(joined)
            };
            let source = path.display().to_string();
            pairs.extend(
                file_rules(&path)
                    .into_iter()
                    .map(|rule| (rule, source.clone())),
            );
        }
        let mut seen = HashSet::new();
        pairs.retain(|pair| seen.insert(pair.clone()));
        Some(Self {
            rules: pairs
                .into_iter()
                .map(|(pattern, source)| Rule { pattern, source })
                .collect(),
        })
    }

    /// Load the profile's policy without caching; any config error fails open.
    pub fn load(profile: &Path) -> Option<Self> {
        Self::load_uncached(profile).ok().flatten()
    }

    fn load_uncached(profile: &Path) -> Result<Option<Self>, ()> {
        let source = crate::profile_config::read_config(profile).map_err(|_| ())?;
        let list = WebsiteBlocklist::parse(&source).map_err(|_| ())?;
        Ok(Self::from_blocklist(&list, profile))
    }

    /// Load the profile's policy through the shared 30-second cache. Malformed configs are
    /// never cached, so a fixed config takes effect immediately.
    pub fn load_cached(profile: &Path) -> Option<Self> {
        Self::load_cached_at(profile, Instant::now())
    }

    pub(super) fn load_cached_at(profile: &Path, now: Instant) -> Option<Self> {
        let key = std::fs::canonicalize(profile).unwrap_or_else(|_| profile.to_path_buf());
        {
            let cache = POLICY_CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((stored_at, entry)) = cache.get(&key)
                && now.saturating_duration_since(*stored_at) < CACHE_TTL
            {
                return match entry {
                    CachedPolicy::Disabled => None,
                    CachedPolicy::Enabled(policy) => Some(policy.clone()),
                };
            }
        }
        let loaded = Self::load_uncached(profile).ok()?;
        let entry = match &loaded {
            Some(policy) => CachedPolicy::Enabled(policy.clone()),
            None => CachedPolicy::Disabled,
        };
        POLICY_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, (now, entry));
        loaded
    }

    /// `None` when the URL is allowed, else the matching rule.
    pub fn check(&self, url: &str) -> Option<Block> {
        let host = host_of(url);
        if host.is_empty() {
            return None;
        }
        self.rules.iter().find_map(|rule| {
            matches_rule(&host, &rule.pattern).then(|| Block {
                message: format!(
                    "Blocked by website policy: '{host}' matched rule '{}' from {}",
                    rule.pattern, rule.source
                ),
                host: host.clone(),
                rule: rule.pattern.clone(),
                source: rule.source.clone(),
            })
        })
    }
}

/// `*.example.com` rules glob-match; bare hosts match exactly or as a parent domain.
fn matches_rule(host: &str, pattern: &str) -> bool {
    if host.is_empty() || pattern.is_empty() {
        return false;
    }
    if pattern.starts_with("*.") {
        return glob(pattern.as_bytes(), host.as_bytes());
    }
    host == pattern || host.ends_with(&format!(".{pattern}"))
}

/// `fnmatch` subset: `*`, `?`, `[seq]`/`[!seq]` classes (with ranges), everything else literal.
fn glob(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if let Some((true, next)) = match_class(pattern, p, text[t]) {
            p = next;
            t += 1;
            continue;
        }
        if p < pattern.len() && pattern[p] != b'*' && (pattern[p] == b'?' || pattern[p] == text[t])
        {
            p += 1;
            t += 1;
            continue;
        }
        if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((star_p, star_t)) = star {
            p = star_p + 1;
            t = star_t + 1;
            star = Some((star_p, star_t + 1));
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

/// Match a `[...]` class at `pattern[p]`; `None` when `[` is unmatched (literal bracket).
fn match_class(pattern: &[u8], p: usize, ch: u8) -> Option<(bool, usize)> {
    if p >= pattern.len() || pattern[p] != b'[' {
        return None;
    }
    let mut index = p + 1;
    let negated = pattern.get(index) == Some(&b'!');
    if negated {
        index += 1;
    }
    let close = pattern[index..].iter().position(|byte| *byte == b']')? + index;
    if close == index {
        return None;
    }
    let mut matched = false;
    let mut i = index;
    while i < close {
        if i + 2 < close && pattern[i + 1] == b'-' {
            if pattern[i] <= ch && ch <= pattern[i + 2] {
                matched = true;
            }
            i += 3;
        } else {
            if pattern[i] == ch {
                matched = true;
            }
            i += 1;
        }
    }
    Some((matched ^ negated, close + 1))
}

fn netloc_of(url: &str) -> &str {
    let after_scheme = match url.split_once(':') {
        Some((scheme, rest))
            if scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c)) =>
        {
            rest
        }
        _ => url,
    };
    let Some(rest) = after_scheme.strip_prefix("//") else {
        return "";
    };
    &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())]
}

fn hostname_of(netloc: &str) -> String {
    let hostport = netloc.rsplit_once('@').map_or(netloc, |(_, rest)| rest);
    let host = match hostport.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or_default(),
        None => hostport.split(':').next().unwrap_or_default(),
    };
    let host = if host.is_empty() { netloc } else { host };
    host.trim().to_lowercase().trim_end_matches('.').to_owned()
}

/// Host of `url`; schemeless inputs (`example.com/x`) are retried as `//url`.
fn host_of(url: &str) -> String {
    let host = hostname_of(netloc_of(url));
    if host.is_empty() && !url.contains("://") {
        return hostname_of(netloc_of(&format!("//{url}")));
    }
    host
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(rules: &[&str]) -> Policy {
        Policy {
            rules: rules
                .iter()
                .map(|rule| Rule {
                    pattern: (*rule).to_owned(),
                    source: "config".to_owned(),
                })
                .collect(),
        }
    }

    #[test]
    fn rules_normalize_to_hosts() {
        assert_eq!(
            normalize_rule(" WWW.Example.COM. "),
            Some("example.com".into())
        );
        assert_eq!(
            normalize_rule("https://www.a.com/path?q"),
            Some("a.com".into())
        );
        assert_eq!(normalize_rule("b.org/some/path"), Some("b.org".into()));
        assert_eq!(normalize_rule("# note"), None);
        assert_eq!(normalize_rule("   "), None);
        assert_eq!(normalize_rule("*.Ads.net"), Some("*.ads.net".into()));
    }

    #[test]
    fn bare_hosts_match_parent_domains_and_wildcards_glob() {
        let policy = policy(&["example.com", "*.tracker.net"]);
        for blocked in [
            "https://example.com/x",
            "http://Sub.Example.com:8080/a?b#c",
            "https://user:pw@example.com./",
            "example.com/page",
            "https://a.tracker.net/",
        ] {
            assert!(policy.check(blocked).is_some(), "{blocked}");
        }
        for allowed in [
            "https://notexample.com/",
            "https://tracker.net/",
            "https://example.org/",
            "",
        ] {
            assert!(policy.check(allowed).is_none(), "{allowed}");
        }
        let block = policy.check("https://www.example.com/").unwrap();
        assert_eq!(
            block.message,
            "Blocked by website policy: 'www.example.com' matched rule 'example.com' from config"
        );
        assert_eq!(
            block.json(),
            json!({"host": "www.example.com", "rule": "example.com", "source": "config"})
        );
    }

    #[test]
    fn wildcard_globs_support_character_classes_and_ranges() {
        let policy = policy(&["*.tracker.net", "*.cache[0-9].example.com", "*.ads[!a].net"]);
        for blocked in [
            "https://a.tracker.net/",
            "https://x.cache3.example.com/",
            "https://x.adsz.net/",
        ] {
            assert!(policy.check(blocked).is_some(), "{blocked}");
        }
        for allowed in [
            "https://x.cachex.example.com/",
            "https://x.adsa.net/",
            "https://tracker.net/",
            "https://cache3.example.com/",
        ] {
            assert!(policy.check(allowed).is_none(), "{allowed}");
        }
    }

    #[test]
    fn shared_files_resolve_against_the_profile_and_skip_comments() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("list.txt"),
            "\u{feff}# header\nbad.example\n\nhttps://worse.example/x\nbad.example\n",
        )
        .unwrap();
        let list = WebsiteBlocklist {
            enabled: true,
            domains: vec!["bad.example".into(), "Zed.org".into()],
            shared_files: vec!["list.txt".into(), "missing.txt".into(), " ".into()],
        };
        let policy = Policy::from_blocklist(&list, dir.path()).unwrap();
        let shared = std::fs::canonicalize(dir.path().join("list.txt"))
            .unwrap()
            .display()
            .to_string();
        let pairs: Vec<(&str, &str)> = policy
            .rules
            .iter()
            .map(|rule| (rule.pattern.as_str(), rule.source.as_str()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("bad.example", "config"),
                ("zed.org", "config"),
                ("bad.example", shared.as_str()),
                ("worse.example", shared.as_str()),
            ]
        );
        let disabled = WebsiteBlocklist {
            enabled: false,
            ..list
        };
        assert!(Policy::from_blocklist(&disabled, dir.path()).is_none());
    }

    #[test]
    fn a_malformed_config_fails_open() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "security:\n  website_blocklist:\n    enabled: true\n    domains: oops\n",
        )
        .unwrap();
        assert!(Policy::load(dir.path()).is_none());
        std::fs::write(
            dir.path().join("config.yaml"),
            "security:\n  website_blocklist:\n    enabled: true\n    domains: [a.com]\n",
        )
        .unwrap();
        assert_eq!(Policy::load(dir.path()).unwrap(), policy(&["a.com"]));
    }

    #[test]
    fn cached_policy_is_profile_scoped_and_refreshes_after_ttl() {
        clear_cache();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let disabled = "security:\n  website_blocklist:\n    enabled: false\n";
        let second_yaml =
            "security:\n  website_blocklist:\n    enabled: true\n    domains: [blocked.test]\n";
        std::fs::write(first.path().join("config.yaml"), disabled).unwrap();
        std::fs::write(second.path().join("config.yaml"), second_yaml).unwrap();
        let t0 = Instant::now();
        assert!(Policy::load_cached_at(first.path(), t0).is_none());
        assert_eq!(
            Policy::load_cached_at(second.path(), t0).unwrap(),
            policy(&["blocked.test"])
        );
        let edited =
            "security:\n  website_blocklist:\n    enabled: true\n    domains: [bad.test]\n";
        std::fs::write(first.path().join("config.yaml"), edited).unwrap();
        let before_ttl = t0 + Duration::from_secs(29);
        assert!(
            Policy::load_cached_at(first.path(), before_ttl).is_none(),
            "a fresh cached disabled policy must not re-read within the TTL"
        );
        assert!(
            Policy::load_cached_at(second.path(), before_ttl)
                .unwrap()
                .check("https://blocked.test")
                .is_some()
        );
        let after_ttl = t0 + CACHE_TTL + Duration::from_secs(1);
        assert_eq!(
            Policy::load_cached_at(first.path(), after_ttl).unwrap(),
            policy(&["bad.test"])
        );

        let broken = tempfile::tempdir().unwrap();
        std::fs::write(
            broken.path().join("config.yaml"),
            "security:\n  website_blocklist:\n    enabled: true\n    domains: oops\n",
        )
        .unwrap();
        assert!(Policy::load_cached_at(broken.path(), t0).is_none());
        std::fs::write(
            broken.path().join("config.yaml"),
            "security:\n  website_blocklist:\n    enabled: true\n    domains: [fixed.test]\n",
        )
        .unwrap();
        assert_eq!(
            Policy::load_cached_at(broken.path(), t0).unwrap(),
            policy(&["fixed.test"]),
            "malformed configs must not populate the cache"
        );
        clear_cache();
    }
}
