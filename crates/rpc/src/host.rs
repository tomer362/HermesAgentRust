//! Host facts and provider-readiness probes: `machine.facts`, `setup.status`,
//! `setup.runtime_check`.
//!
//! Bounded port of `hermes_platform/host/summary.py` and the readiness subset of
//! `tui_gateway/methods_config.py` / `hermes_cli/main.py::_has_any_provider_configured`.
//! All probes are read-only (profile config/.env/auth.json and local OS files); no
//! network calls and no credential values ever leave this module.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use hermes_config::credentials::ProfileEnv;
use hermes_config::document::{get_path, merged_config};
use hermes_config::model::ModelConfig;
use hermes_config::profile_config::read_config;
use hermes_config::profiles::Profiles;
use hermes_providers::catalog::normalize_provider;
use hermes_providers::pool::custom_pool_key;
use hermes_providers::registry;
use serde_json::{Map, Value, json};

fn read_text(path: &str, limit: usize) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(limit)]).into_owned();
    Some(text)
}

fn command_stdout(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn os_family() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

fn os_release() -> Option<String> {
    match std::env::consts::OS {
        "linux" => read_text("/proc/sys/kernel/osrelease", 512)
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty()),
        "macos" => read_text(
            "/System/Library/CoreServices/SystemVersion.plist",
            16 * 1024,
        )
        .and_then(|text| {
            let key = text.find("<key>ProductVersion</key>")?;
            let rest = &text[key..];
            let start = rest.find("<string>")? + "<string>".len();
            let end = rest[start..].find("</string>")?;
            Some(rest[start..start + end].trim().to_owned())
        })
        .filter(|text| !text.is_empty()),
        "windows" => std::env::var("OS").ok().filter(|text| !text.is_empty()),
        _ => None,
    }
}

fn native_arch() -> String {
    match std::env::consts::ARCH {
        "x86_64" => "amd64".to_owned(),
        "aarch64" => "arm64".to_owned(),
        "x86" => "x86".to_owned(),
        other => other.to_owned(),
    }
}

fn cpu_info_linux(keys: &[&str]) -> Option<String> {
    let text = read_text("/proc/cpuinfo", 256 * 1024)?;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if keys.iter().any(|wanted| wanted.eq_ignore_ascii_case(key)) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

fn cpu_model() -> Option<String> {
    match std::env::consts::OS {
        "linux" => cpu_info_linux(&["model name", "Hardware"]),
        "macos" => command_stdout("sysctl", &["-n", "machdep.cpu.brand_string"]),
        "windows" => std::env::var("PROCESSOR_IDENTIFIER")
            .ok()
            .filter(|text| !text.trim().is_empty()),
        _ => None,
    }
}

fn cpu_vendor() -> Option<String> {
    match std::env::consts::OS {
        "linux" => cpu_info_linux(&["vendor_id"]),
        "macos" => command_stdout("sysctl", &["-n", "machdep.cpu.vendor"]),
        _ => None,
    }
}

fn ram_bytes() -> Option<u64> {
    match std::env::consts::OS {
        "linux" => {
            let text = read_text("/proc/meminfo", 64 * 1024)?;
            let line = text.lines().find(|line| line.starts_with("MemTotal:"))?;
            let value = line
                .split_whitespace()
                .nth(1)
                .and_then(|token| token.parse::<u64>().ok())?;
            Some(value.saturating_mul(1024))
        }
        "macos" => command_stdout("sysctl", &["-n", "hw.memsize"])?
            .parse::<u64>()
            .ok(),
        _ => None,
    }
}

fn is_wsl() -> bool {
    read_text("/proc/version", 4096)
        .is_some_and(|text| text.to_ascii_lowercase().contains("microsoft"))
}

fn is_container() -> bool {
    if Path::new("/.dockerenv").exists()
        || Path::new("/run/.containerenv").exists()
        || std::env::var("KUBERNETES_SERVICE_HOST")
            .ok()
            .is_some_and(|value| !value.trim().is_empty())
    {
        return true;
    }
    let cgroup = read_text("/proc/1/cgroup", 64 * 1024).unwrap_or_default();
    if [
        "docker",
        "podman",
        "/lxc/",
        "kubepods",
        "containerd",
        "crio",
    ]
    .iter()
    .any(|marker| cgroup.contains(marker))
    {
        return true;
    }
    let mountinfo = read_text("/proc/self/mountinfo", 256 * 1024).unwrap_or_default();
    mountinfo.lines().any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        fields.len() >= 5
            && fields[4] == "/"
            && ["kubepods", "containerd", "crio"]
                .iter()
                .any(|marker| line.contains(marker))
    })
}

fn locale() -> Option<String> {
    for path in ["/etc/locale.conf", "/etc/default/locale"] {
        let Some(text) = read_text(path, 4096) else {
            continue;
        };
        for line in text.lines() {
            let Some((key, value)) = line.trim().split_once('=') else {
                continue;
            };
            if key.trim() == "LANG" && !value.trim().is_empty() {
                let value = value.trim().trim_matches(['"', '\'']);
                let value = value.split('.').next().unwrap_or(value).replace('_', "-");
                if !value.is_empty() {
                    return Some(value);
                }
            }
        }
    }
    None
}

pub(crate) fn machine_facts() -> Value {
    let family = os_family();
    let mut machine = Map::new();
    machine.insert("os_family".to_owned(), json!(family));
    if let Some(release) = os_release() {
        machine.insert("os_release".to_owned(), json!(release));
    }
    machine.insert("native_arch".to_owned(), json!(native_arch()));
    if let Some(model) = cpu_model() {
        machine.insert("cpu_model".to_owned(), json!(model));
    }
    if let Some(bytes) = ram_bytes().filter(|bytes| *bytes > 0) {
        machine.insert(
            "ram_gb".to_owned(),
            json!(((bytes as f64) / (1024_f64 * 1024_f64 * 1024_f64)).round() as u64),
        );
    }
    if let Some(vendor) = cpu_vendor() {
        machine.insert("vendor".to_owned(), json!(vendor));
    }
    machine.insert("wsl".to_owned(), json!(is_wsl()));
    machine.insert("container".to_owned(), json!(is_container()));
    let kind = match family {
        "darwin" => "Mac",
        "win32" => "PC",
        _ => "computer",
    };
    json!({
        "machine": Value::Object(machine),
        "machine_kind": kind,
        "has_nvidia_gpu": false,
        "nvidia_platform": null,
        "locale": locale(),
    })
}

fn env_lookup(env: &ProfileEnv, name: &str) -> Option<String> {
    env.resolve(name, |var| std::env::var(var).ok())
        .filter(|value| !value.trim().is_empty())
}

fn pool_has_entries(root: &Path, key: &str) -> bool {
    hermes_providers::pool::Pool::load(
        root,
        key,
        hermes_providers::pool::Strategy::for_profile(root, key),
    )
    .is_ok_and(|pool| !pool.is_empty())
}

fn provider_has_credential(root: &Path, env: &ProfileEnv, slug: &str) -> (bool, &'static str) {
    let normalized = normalize_provider(slug);
    let Some(profile) =
        registry::profile(&normalized).or_else(|| registry::route_profile(&normalized))
    else {
        return (false, "");
    };
    if !registry::requires_credential(profile) {
        return (true, "keyless");
    }
    let mut variables: Vec<&str> = vec![profile.key_env];
    variables.extend(registry::credential_envs(profile));
    if let Some(data) = hermes_providers::provider_data::resolve_provider_data(&normalized) {
        for name in data.env_vars {
            if !variables.contains(name) {
                variables.push(name);
            }
        }
    }
    if variables.iter().any(|name| env_lookup(env, name).is_some()) {
        return (true, "env");
    }
    if pool_has_entries(root, profile.name) {
        return (true, "pool");
    }
    if let Some(canonical) = hermes_providers::custom::oauth_provider_id(&normalized)
        && (hermes_providers::oauth::stored_credential(root, canonical).is_some()
            || pool_has_entries(root, canonical))
    {
        return (true, "oauth");
    }
    if let Some(state) = hermes_providers::oauth::store::load_provider_state(root, &normalized) {
        let has_token = |value: &Value, key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
        };
        if has_token(&state["tokens"], "access_token")
            || has_token(&state, "access_token")
            || has_token(&state, "agent_key")
        {
            return (true, "oauth");
        }
    }
    (false, "")
}

fn auth_store_has_login(root: &Path) -> bool {
    let Ok(document) = hermes_providers::oauth::store::read_document(root) else {
        return false;
    };
    if document
        .get("providers")
        .and_then(Value::as_object)
        .is_some_and(|providers| !providers.is_empty())
    {
        return true;
    }
    if document
        .get("credential_pool")
        .and_then(Value::as_object)
        .is_some_and(|pools| {
            pools.values().any(|entries| {
                entries
                    .as_array()
                    .is_some_and(|entries| !entries.is_empty())
            })
        })
    {
        return true;
    }
    document
        .get("active_provider")
        .and_then(Value::as_str)
        .is_some_and(|provider| !provider.trim().is_empty())
}

fn custom_entry_has_credential(
    root: &Path,
    env: &ProfileEnv,
    entry: &hermes_config::providers::CustomProvider,
) -> (bool, &'static str) {
    if entry
        .api_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty())
    {
        return (true, "config");
    }
    if entry
        .key_env
        .as_deref()
        .is_some_and(|name| env_lookup(env, name).is_some())
    {
        return (true, "env");
    }
    let pool_key = custom_pool_key(&entry.name, entry.provider_key.as_deref());
    if pool_has_entries(root, &pool_key) {
        return (true, "pool");
    }
    if entry.base_url.contains("127.0.0.1") || entry.base_url.contains("localhost") {
        return (true, "loopback");
    }
    (false, "")
}

pub(crate) fn any_provider_configured(root: &Path) -> bool {
    let raw = read_config(root).unwrap_or_default();
    let merged = merged_config(&raw).unwrap_or(Value::Null);
    let env = ProfileEnv::load(root);
    let model_config = ModelConfig::parse_for_profile(root, &raw).unwrap_or_default();
    if model_config
        .provider
        .as_deref()
        .is_some_and(|provider| !provider.trim().is_empty())
        || model_config
            .base_url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty())
    {
        return true;
    }
    if get_path(&merged, "model")
        .ok()
        .flatten()
        .and_then(Value::as_object)
        .is_some_and(|model| {
            ["provider", "base_url", "api_key"].iter().any(|key| {
                model
                    .get(*key)
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty())
            })
        })
    {
        return true;
    }
    let mut variables: Vec<&str> = vec![
        "OPENROUTER_API_KEY",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_TOKEN",
        "OPENAI_BASE_URL",
    ];
    for profile in hermes_providers::profiles::ALL {
        if !profile.key_env.is_empty() {
            variables.push(profile.key_env);
        }
        variables.extend(registry::credential_envs(profile));
    }
    for entry in hermes_providers::catalog::canonical_providers() {
        if let Some(data) = hermes_providers::provider_data::provider_data(entry.slug) {
            variables.extend(data.env_vars);
        }
    }
    if variables
        .iter()
        .any(|name| env_lookup(&env, name).is_some())
    {
        return true;
    }
    if auth_store_has_login(root) {
        return true;
    }
    for entry in &model_config.custom_providers.entries {
        if custom_entry_has_credential(root, &env, entry).0 {
            return true;
        }
    }
    for entry in hermes_providers::catalog::canonical_providers() {
        let normalized = normalize_provider(entry.slug);
        let Some(profile) =
            registry::profile(&normalized).or_else(|| registry::route_profile(&normalized))
        else {
            continue;
        };
        if !registry::requires_credential(profile) {
            continue;
        }
        if provider_has_credential(root, &env, entry.slug).0 {
            return true;
        }
    }
    false
}

pub(crate) fn resolve_profile_root(current: &Path, requested: &str) -> Option<PathBuf> {
    let requested = requested.trim();
    if requested.is_empty() {
        return Some(current.to_path_buf());
    }
    if current
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == requested)
        && current
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            == Some("profiles")
    {
        return Some(current.to_path_buf());
    }
    let profiles = Profiles::at(current.to_path_buf()).ok()?;
    let details = profiles.show_details(requested).ok()?;
    Some(details.path)
}

/// Whether `requested` names the profile home `current` (empty matches the focused profile).
pub(crate) fn profile_matches(current: &Path, requested: &str) -> bool {
    let requested = requested.trim();
    if requested.is_empty() {
        return true;
    }
    let Some(root) = resolve_profile_root(current, requested) else {
        return false;
    };
    match (fs::canonicalize(current), fs::canonicalize(&root)) {
        (Ok(current), Ok(root)) => current == root,
        _ => root == current,
    }
}

fn requested_profile(params: &Map<String, Value>) -> String {
    params
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

pub(crate) fn setup_status(profile_root: &Path, params: &Map<String, Value>) -> Value {
    let profile = requested_profile(params);
    let Some(root) = resolve_profile_root(profile_root, &profile) else {
        return json!({
            "ok": false,
            "profile": profile,
            "error": format!("Profile '{profile}' does not exist on this backend."),
        });
    };
    let configured = any_provider_configured(&root);
    let mut result = Map::new();
    result.insert("provider_configured".to_owned(), json!(configured));
    if !profile.is_empty() {
        result.insert("profile".to_owned(), json!(profile));
    }
    Value::Object(result)
}

pub(crate) fn setup_runtime_check(profile_root: &Path, params: &Map<String, Value>) -> Value {
    let profile = requested_profile(params);
    let scoped = |mut value: Map<String, Value>| {
        if !profile.is_empty() {
            value.insert("profile".to_owned(), json!(profile));
        }
        Value::Object(value)
    };
    let Some(root) = resolve_profile_root(profile_root, &profile) else {
        let mut fail = Map::new();
        fail.insert("ok".to_owned(), json!(false));
        fail.insert(
            "error".to_owned(),
            json!(format!(
                "Profile '{profile}' does not exist on this backend."
            )),
        );
        return scoped(fail);
    };
    let raw = read_config(&root).unwrap_or_default();
    let merged = merged_config(&raw).unwrap_or(Value::Null);
    let env = ProfileEnv::load(&root);
    let config = ModelConfig::parse_for_profile(&root, &raw).unwrap_or_default();
    let requested = params
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let model = config
        .model
        .clone()
        .or_else(|| {
            get_path(&merged, "model.default")
                .ok()
                .flatten()
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let fail = |blamed: &str, source: &str, error: String| {
        let mut value = Map::new();
        value.insert("ok".to_owned(), json!(false));
        value.insert("provider".to_owned(), json!(blamed));
        value.insert("model".to_owned(), json!(model));
        value.insert("source".to_owned(), json!(source));
        value.insert("error".to_owned(), json!(error));
        scoped(value)
    };
    if let Some(requested_provider) = requested.as_deref() {
        if let Some(entry) = config.custom_providers.entries.iter().find(|entry| {
            entry.name.eq_ignore_ascii_case(requested_provider)
                || entry
                    .provider_key
                    .as_deref()
                    .is_some_and(|key| key.eq_ignore_ascii_case(requested_provider))
        }) {
            let (ok, source) = custom_entry_has_credential(&root, &env, entry);
            let label = entry
                .provider_key
                .clone()
                .unwrap_or_else(|| entry.name.clone());
            if ok {
                let mut value = Map::new();
                value.insert("ok".to_owned(), json!(true));
                value.insert("provider".to_owned(), json!(label));
                value.insert("model".to_owned(), json!(model));
                value.insert("source".to_owned(), json!(source));
                value.insert("free_tier_route".to_owned(), json!(false));
                return scoped(value);
            }
            return fail(
                &label,
                source,
                format!("No usable credentials found for {label}."),
            );
        }
        let normalized = normalize_provider(requested_provider);
        let known = registry::profile(&normalized).is_some()
            || registry::route_profile(&normalized).is_some();
        if !known {
            return fail(
                requested_provider,
                "",
                format!("Unknown provider: {requested_provider}"),
            );
        }
        let (ok, source) = provider_has_credential(&root, &env, requested_provider);
        if ok {
            let profile = registry::profile(&normalized)
                .or_else(|| registry::route_profile(&normalized))
                .expect("known provider");
            let mut value = Map::new();
            value.insert("ok".to_owned(), json!(true));
            value.insert("provider".to_owned(), json!(profile.name));
            value.insert("model".to_owned(), json!(model));
            value.insert("source".to_owned(), json!(source));
            value.insert("free_tier_route".to_owned(), json!(false));
            return scoped(value);
        }
        return fail(
            requested_provider,
            source,
            format!("No usable credentials found for {requested_provider}."),
        );
    }
    let configured_provider = config
        .provider
        .clone()
        .map(|provider| provider.trim().to_owned())
        .filter(|provider| !provider.is_empty() && !provider.eq_ignore_ascii_case("auto"));
    let route = hermes_providers::custom::main_route_for_profile(Some(&root), &config, None, None);
    if let Some(custom) = config.custom_providers.entries.iter().find(|entry| {
        configured_provider.as_deref().is_some_and(|provider| {
            entry.name.eq_ignore_ascii_case(provider)
                || entry
                    .provider_key
                    .as_deref()
                    .is_some_and(|key| key.eq_ignore_ascii_case(provider))
        })
    }) {
        let (ok, source) = custom_entry_has_credential(&root, &env, custom);
        let label = custom
            .provider_key
            .clone()
            .unwrap_or_else(|| custom.name.clone());
        if ok {
            let mut value = Map::new();
            value.insert("ok".to_owned(), json!(true));
            value.insert("provider".to_owned(), json!(label));
            value.insert("model".to_owned(), json!(model));
            value.insert("source".to_owned(), json!(source));
            value.insert("free_tier_route".to_owned(), json!(false));
            return scoped(value);
        }
        return fail(
            &label,
            source,
            format!("No usable credentials found for {label}."),
        );
    }
    if let Some(provider) = configured_provider {
        let (ok, source) = provider_has_credential(&root, &env, &provider);
        if ok {
            let normalized = normalize_provider(&provider);
            let label = registry::profile(&normalized)
                .or_else(|| registry::route_profile(&normalized))
                .map(|profile| profile.name.to_owned())
                .unwrap_or_else(|| provider.clone());
            let mut value = Map::new();
            value.insert("ok".to_owned(), json!(true));
            value.insert("provider".to_owned(), json!(label));
            value.insert("model".to_owned(), json!(model));
            value.insert("source".to_owned(), json!(source));
            value.insert("free_tier_route".to_owned(), json!(false));
            return scoped(value);
        }
        return fail(
            &provider,
            source,
            format!("No usable credentials found for {provider}."),
        );
    }
    if let Some(route) = route {
        let source = "config";
        let mut value = Map::new();
        value.insert("ok".to_owned(), json!(true));
        value.insert("provider".to_owned(), json!(route.provider));
        value.insert(
            "model".to_owned(),
            json!(if model.is_empty() {
                route.model.unwrap_or_default()
            } else {
                model
            }),
        );
        value.insert("source".to_owned(), json!(source));
        value.insert("free_tier_route".to_owned(), json!(false));
        return scoped(value);
    }
    for entry in hermes_providers::catalog::canonical_providers() {
        let normalized = normalize_provider(entry.slug);
        let Some(profile) =
            registry::profile(&normalized).or_else(|| registry::route_profile(&normalized))
        else {
            continue;
        };
        if !registry::requires_credential(profile) {
            continue;
        }
        let (ok, source) = provider_has_credential(&root, &env, entry.slug);
        if ok {
            let mut value = Map::new();
            value.insert("ok".to_owned(), json!(true));
            value.insert("provider".to_owned(), json!(profile.name));
            value.insert("model".to_owned(), json!(model));
            value.insert("source".to_owned(), json!(source));
            value.insert("free_tier_route".to_owned(), json!(false));
            return scoped(value);
        }
    }
    fail(
        "provider",
        "",
        "No Hermes provider is configured.".to_owned(),
    )
}

// ── system.battery ────────────────────────────────────────────────────────────────────────────

/// One host battery reading (`agent/battery.py::BatteryStatus`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatteryReading {
    pub available: bool,
    pub percent: Option<u8>,
    pub plugged: Option<bool>,
}

impl BatteryReading {
    pub const UNAVAILABLE: Self = Self {
        available: false,
        percent: None,
        plugged: None,
    };

    pub fn category(&self) -> &'static str {
        if !self.available || self.percent.is_none() {
            return "dim";
        }
        if self.plugged == Some(true) {
            return "good";
        }
        match self.percent.unwrap_or(100) {
            0..=10 => "critical",
            11..=20 => "bad",
            21..=50 => "warn",
            _ => "good",
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "available": self.available,
            "percent": self.percent,
            "plugged": self.plugged,
            "category": self.category(),
        })
    }
}

/// Injectable host battery source for `system.battery`.
pub trait BatteryBackend: Send + Sync {
    fn read(&self) -> BatteryReading {
        BatteryReading::UNAVAILABLE
    }
}

pub(crate) struct LocalBatteryBackend;

impl BatteryBackend for LocalBatteryBackend {
    fn read(&self) -> BatteryReading {
        read_local_battery().unwrap_or(BatteryReading::UNAVAILABLE)
    }
}

fn parse_percent(raw: &str) -> Option<u8> {
    let value = raw
        .trim()
        .trim_end_matches('%')
        .trim()
        .parse::<f64>()
        .ok()?;
    value
        .is_finite()
        .then(|| value.round().clamp(0.0, 100.0) as u8)
}

fn read_local_battery() -> Option<BatteryReading> {
    match std::env::consts::OS {
        "macos" => {
            let output = Command::new("pmset")
                .args(["-g", "batt"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let text = String::from_utf8_lossy(&output.stdout);
            let mut percent = None;
            let mut status = String::new();
            for line in text.lines() {
                if let Some(index) = line.find('%') {
                    let start = line[..index]
                        .rfind(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
                        .map_or(0, |at| at + 1);
                    percent = parse_percent(&line[start..=index]);
                    let mut fields = line[index + 1..].split(';');
                    status = fields.next().unwrap_or("").trim().to_ascii_lowercase();
                    break;
                }
            }
            let percent = percent?;
            let from_ac = text.to_ascii_lowercase().contains("'ac power'");
            let plugged = if status.contains("discharg") {
                Some(false)
            } else if status.contains("charg")
                || status.contains("finishing")
                || status.contains("ac attached")
                || from_ac
            {
                Some(true)
            } else {
                None
            };
            Some(BatteryReading {
                available: true,
                percent: Some(percent),
                plugged,
            })
        }
        "linux" => {
            let entries = fs::read_dir("/sys/class/power_supply").ok()?;
            for entry in entries.flatten() {
                let path = entry.path();
                let kind = fs::read_to_string(path.join("type")).unwrap_or_default();
                if kind.trim() != "Battery" {
                    continue;
                }
                let Some(percent) = fs::read_to_string(path.join("capacity"))
                    .ok()
                    .and_then(|raw| parse_percent(raw.trim()))
                else {
                    continue;
                };
                let status = fs::read_to_string(path.join("status"))
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                let plugged = if status.contains("discharg") {
                    Some(false)
                } else if status.contains("charg") || status == "full" {
                    Some(true)
                } else {
                    None
                };
                return Some(BatteryReading {
                    available: true,
                    percent: Some(percent),
                    plugged,
                });
            }
            None
        }
        _ => None,
    }
}

pub(crate) fn system_battery(backend: &dyn BatteryBackend) -> Value {
    let reading = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| backend.read()))
        .unwrap_or(BatteryReading::UNAVAILABLE);
    reading.to_json()
}
