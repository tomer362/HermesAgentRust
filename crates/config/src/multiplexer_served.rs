//! Which profiles the live default multiplexer serves (bounded port of upstream
//! `hermes_cli/gateway_multiplex_served.py`).
//!
//! The gateway writes `served_profiles` into the default root's `gateway_state.json` when it
//! starts. That record is only authoritative while the default root's gateway pid record points
//! at a verified live process; a missing/stopped gateway, or a record from before the multiplexer
//! wrote `served_profiles`, answers `None`. An empty list on disk is an authoritative "serves
//! nobody else" and answers `Some(vec![])`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::gateway_pid;

/// PID of the default profile's live gateway, proven by the pid record's liveness/start-time guard.
pub fn live_default_gateway_pid(default_root: &Path) -> Option<u32> {
    let record = gateway_pid::read(default_root)?;
    gateway_pid::alive(&record).then_some(record.pid)
}

/// `served_profiles` the live default gateway recorded, or `None` when no live gateway answered
/// or the record predates the key.
pub fn recorded_served_profiles(default_root: &Path) -> Option<Vec<String>> {
    live_default_gateway_pid(default_root)?;
    let text = fs::read_to_string(default_root.join("gateway_state.json")).ok()?;
    let runtime: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let served = runtime.get("served_profiles")?.as_array()?;
    Some(
        served
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
    )
}

/// Whether the live multiplexer already recorded `profile` in its served set. `None` when no
/// live multiplexer recorded a served set (so callers cannot tell yet).
pub fn profile_served_now(default_root: &Path, profile: &str) -> Option<bool> {
    let served = recorded_served_profiles(default_root)?;
    let wanted = normalize(profile);
    Some(served.iter().any(|name| normalize(name) == wanted))
}

fn normalize(name: &str) -> String {
    crate::profiles::normalize_name(name).unwrap_or_else(|_| name.trim().to_ascii_lowercase())
}

/// `{platform: reason}` for a served profile's platforms the multiplexer deliberately does not
/// run (`multiplex_shared_ingress` / `whatsapp_unpaired`).
pub fn served_profile_unserved_platforms(
    default_root: &Path,
    profile: &str,
) -> BTreeMap<String, String> {
    let mut unserved = BTreeMap::new();
    if profile.is_empty() || live_default_gateway_pid(default_root).is_none() {
        return unserved;
    }
    let Some(runtime) = read_runtime(default_root) else {
        return unserved;
    };
    let Some(platforms) = runtime.get("platforms").and_then(Value::as_object) else {
        return unserved;
    };
    let prefix = format!("{profile}:");
    for (key, entry) in platforms {
        let Some(platform) = key.strip_prefix(&prefix) else {
            continue;
        };
        let Some(entry) = entry.as_object() else {
            continue;
        };
        let code = entry.get("error_code").and_then(Value::as_str);
        if !matches!(code, Some("multiplex_shared_ingress" | "whatsapp_unpaired")) {
            continue;
        }
        let reason = entry
            .get("error_message")
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
            .unwrap_or("not served under multiplex");
        unserved.insert(platform.to_owned(), reason.to_owned());
    }
    unserved
}

/// `{profile: {platform: url}}` for secondary inbound-port platforms the live multiplexer serves
/// on its shared listener (`<profile>:<platform>` entries carrying `ingress_url`).
pub fn served_profile_ingress_urls(
    default_root: &Path,
    profile: Option<&str>,
) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut urls: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    if live_default_gateway_pid(default_root).is_none() {
        return urls;
    }
    let Some(runtime) = read_runtime(default_root) else {
        return urls;
    };
    if let Some(platforms) = runtime.get("platforms").and_then(Value::as_object) {
        for (key, entry) in platforms {
            let Some((name, platform)) = key.split_once(':') else {
                continue;
            };
            let Some(entry) = entry.as_object() else {
                continue;
            };
            if profile.is_some_and(|wanted| wanted != name) {
                continue;
            }
            let Some(url) = entry
                .get("ingress_url")
                .and_then(Value::as_str)
                .filter(|url| !url.is_empty())
            else {
                continue;
            };
            if entry
                .get("state")
                .and_then(Value::as_str)
                .is_some_and(|state| matches!(state, "fatal" | "disconnected" | "stopped"))
            {
                continue;
            }
            urls.entry(name.to_owned())
                .or_default()
                .insert(platform.to_owned(), url.to_owned());
        }
    }
    urls
}

fn read_runtime(default_root: &Path) -> Option<Value> {
    let text = fs::read_to_string(default_root.join("gateway_state.json")).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

/// One `<indent><platform>: <url>` line per platform, sorted (`format_ingress_url_lines`).
pub fn format_ingress_url_lines(urls: &BTreeMap<String, String>, indent: &str) -> Vec<String> {
    urls.iter()
        .map(|(platform, url)| format!("{indent}{platform}: {url}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn fake_live_gateway(root: &Path) {
        // The current test process is alive; omitting `start_time` skips the reuse guard.
        fs::write(
            gateway_pid::path(root),
            format!(
                r#"{{"pid": {}, "kind": "{}"}}"#,
                std::process::id(),
                gateway_pid::GATEWAY_KIND
            ),
        )
        .unwrap();
    }

    #[test]
    fn served_profiles_require_a_live_gateway_record() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("gateway_state.json"),
            r#"{"served_profiles": ["default", "coder"]}"#,
        )
        .unwrap();
        assert_eq!(recorded_served_profiles(root), None);
        assert_eq!(profile_served_now(root, "coder"), None);

        fake_live_gateway(root);
        assert_eq!(
            recorded_served_profiles(root),
            Some(vec!["default".to_owned(), "coder".to_owned()])
        );
        assert_eq!(profile_served_now(root, "Coder"), Some(true));
        assert_eq!(profile_served_now(root, "other"), Some(false));

        // An empty list is an authoritative empty set, not a missing key.
        fs::write(
            root.join("gateway_state.json"),
            r#"{"served_profiles": []}"#,
        )
        .unwrap();
        assert_eq!(recorded_served_profiles(root), Some(Vec::new()));
        assert_eq!(profile_served_now(root, "coder"), Some(false));

        // Missing key or malformed JSON answers None (callers fall back to config derivation).
        fs::write(root.join("gateway_state.json"), "{}").unwrap();
        assert_eq!(recorded_served_profiles(root), None);
        fs::write(root.join("gateway_state.json"), "{not json").unwrap();
        assert_eq!(recorded_served_profiles(root), None);
    }

    #[test]
    fn unserved_platforms_and_ingress_urls_follow_runtime_entries() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("gateway_state.json"),
            r#"{
                "platforms": {
                    "coder:whatsapp": {"error_code": "whatsapp_unpaired", "error_message": "pair first"},
                    "coder:relay": {"error_code": "multiplex_shared_ingress"},
                    "coder:telegram": {"error_code": "other", "ingress_url": "https://ingress.test/t"},
                    "coder:slack": {"ingress_url": "https://ingress.test/s", "state": "connected"},
                    "coder:line": {"ingress_url": "https://ingress.test/l", "state": "stopped"},
                    "ops:teams": {"ingress_url": "https://ingress.test/teams"}
                }
            }"#,
        )
        .unwrap();
        assert!(served_profile_unserved_platforms(root, "coder").is_empty());
        fake_live_gateway(root);
        let unserved = served_profile_unserved_platforms(root, "coder");
        assert_eq!(
            unserved.get("whatsapp").map(String::as_str),
            Some("pair first")
        );
        assert_eq!(
            unserved.get("relay").map(String::as_str),
            Some("not served under multiplex")
        );
        assert!(!unserved.contains_key("telegram"));

        let urls = served_profile_ingress_urls(root, None);
        assert_eq!(urls["coder"]["slack"], "https://ingress.test/s", "{urls:?}");
        assert!(!urls["coder"].contains_key("line"));
        assert_eq!(
            urls["ops"]["teams"], "https://ingress.test/teams",
            "{urls:?}"
        );
        let filtered = served_profile_ingress_urls(root, Some("coder"));
        assert!(!filtered.contains_key("ops"));
        let lines = format_ingress_url_lines(&filtered["coder"], "  ");
        assert_eq!(
            lines,
            vec![
                "  slack: https://ingress.test/s",
                "  telegram: https://ingress.test/t"
            ]
        );
    }
}
