//! `hermes dump` — a compact, copy-pasteable setup summary for support.
//!
//! Mirrors the pinned upstream `hermes_cli/dump.py::run_dump` fields the port can back:
//! version/OS/profile/home, model and provider, effective terminal backend, API-key presence
//! (shell-only warnings and credential-pool keys), toolsets, MCP servers, memory provider,
//! gateway process status, platforms, cron jobs, skills, plugin versions/sources and user
//! config overrides.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::Result;
use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use serde_json::Value;

use crate::profiles::read_config;

pub(crate) const API_KEYS: [(&str, &str); 28] = [
    ("OPENROUTER_API_KEY", "openrouter"),
    ("OPENAI_API_KEY", "openai"),
    ("ANTHROPIC_API_KEY", "anthropic"),
    ("ANTHROPIC_TOKEN", "anthropic_token"),
    ("NOUS_API_KEY", "nous"),
    ("GOOGLE_API_KEY", "google/gemini"),
    ("GEMINI_API_KEY", "gemini"),
    ("GLM_API_KEY", "glm/zai"),
    ("ZAI_API_KEY", "zai"),
    ("KIMI_API_KEY", "kimi"),
    ("MINIMAX_API_KEY", "minimax"),
    ("DEEPSEEK_API_KEY", "deepseek"),
    ("DASHSCOPE_API_KEY", "dashscope"),
    ("HF_TOKEN", "huggingface"),
    ("NVIDIA_API_KEY", "nvidia"),
    ("AI_GATEWAY_API_KEY", "ai_gateway"),
    ("OPENCODE_ZEN_API_KEY", "opencode_zen"),
    ("OPENCODE_GO_API_KEY", "opencode_go"),
    ("COMMANDCODE_API_KEY", "commandcode"),
    ("KILOCODE_API_KEY", "kilocode"),
    ("FIRECRAWL_API_KEY", "firecrawl"),
    ("TAVILY_API_KEY", "tavily"),
    ("PERPLEXITY_API_KEY", "perplexity"),
    ("KEENABLE_API_KEY", "keenable"),
    ("BROWSERBASE_API_KEY", "browserbase"),
    ("FAL_KEY", "fal"),
    ("ELEVENLABS_API_KEY", "elevenlabs"),
    ("GITHUB_TOKEN", "github"),
];

pub(crate) const PLATFORM_ENV: [(&str, &str); 23] = [
    ("telegram", "TELEGRAM_BOT_TOKEN"),
    ("discord", "DISCORD_BOT_TOKEN"),
    ("slack", "SLACK_BOT_TOKEN"),
    ("whatsapp", "WHATSAPP_ENABLED"),
    ("whatsapp_cloud", "WHATSAPP_CLOUD_ACCESS_TOKEN"),
    ("signal", "SIGNAL_HTTP_URL"),
    ("email", "EMAIL_ADDRESS"),
    ("sms", "TWILIO_ACCOUNT_SID"),
    ("matrix", "MATRIX_HOMESERVER"),
    ("mattermost", "MATTERMOST_URL"),
    ("teams", "TEAMS_CLIENT_ID"),
    ("irc", "IRC_SERVER"),
    ("google_chat", "GOOGLE_CHAT_SERVICE_ACCOUNT_JSON"),
    ("ntfy", "NTFY_TOPIC"),
    ("api_server", "API_SERVER_KEY"),
    ("line", "LINE_CHANNEL_ACCESS_TOKEN"),
    ("simplex", "SIMPLEX_WS_URL"),
    ("bluebubbles", "BLUEBUBBLES_SERVER_URL"),
    ("buzz", "BUZZ_RELAY_URL"),
    ("photon", "PHOTON_PROJECT_ID"),
    ("raft", "RAFT_PROFILE"),
    ("a2a", "A2A_PORT"),
    ("msgraph_webhook", "MSGRAPH_WEBHOOK_CLIENT_STATE"),
];

/// Upstream `PROVIDER_REGISTRY` env-var ownership, in registry priority order. Each provider id
/// is the `auth.json` credential-pool key upstream writes (not always the port's route name).
const POOL_ENV_PROVIDERS: &[(&str, &[&str])] = &[
    ("openrouter", &["OPENROUTER_API_KEY"]),
    ("nous", &["NOUS_API_KEY"]),
    ("openai-api", &["OPENAI_API_KEY"]),
    ("lmstudio", &["LM_API_KEY"]),
    ("zai", &["GLM_API_KEY", "ZAI_API_KEY", "Z_AI_API_KEY"]),
    ("kimi-coding", &["KIMI_API_KEY", "KIMI_CODING_API_KEY"]),
    ("kimi-coding-cn", &["KIMI_CN_API_KEY"]),
    ("stepfun", &["STEPFUN_API_KEY"]),
    ("arcee", &["ARCEEAI_API_KEY"]),
    ("gmi", &["GMI_API_KEY"]),
    ("actual", &["ACTUAL_API_KEY"]),
    ("minimax", &["MINIMAX_API_KEY"]),
    (
        "anthropic",
        &[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
        ],
    ),
    ("alibaba", &["DASHSCOPE_API_KEY"]),
    ("alibaba-coding-plan", &["ALIBABA_CODING_PLAN_API_KEY"]),
    ("minimax-cn", &["MINIMAX_CN_API_KEY"]),
    ("deepseek", &["DEEPSEEK_API_KEY"]),
    ("xai", &["XAI_API_KEY"]),
    ("nvidia", &["NVIDIA_API_KEY"]),
    ("ai-gateway", &["AI_GATEWAY_API_KEY"]),
    ("opencode-zen", &["OPENCODE_ZEN_API_KEY"]),
    ("opencode-go", &["OPENCODE_GO_API_KEY"]),
    ("kilocode", &["KILOCODE_API_KEY"]),
    ("huggingface", &["HF_TOKEN"]),
    ("xiaomi", &["XIAOMI_API_KEY"]),
    ("tencent-tokenhub", &["TOKENHUB_API_KEY"]),
    ("tencent-tokenplan", &["TOKENPLAN_API_KEY"]),
    ("ollama-cloud", &["OLLAMA_API_KEY"]),
    ("azure-foundry", &["AZURE_FOUNDRY_API_KEY"]),
];

const SKIP_AT_ROOT: [&str; 5] = [
    "memory",
    "context_engine",
    "computer_use",
    "model-providers",
    "config_backends",
];

const FOREIGN_HARNESS_MANIFEST_DIRS: [&str; 5] = [
    ".claude-plugin",
    ".codex-plugin",
    ".cursor-plugin",
    ".devin-plugin",
    ".kimi-plugin",
];

const MANIFESTS: [&str; 2] = ["plugin.yaml", "plugin.yml"];

#[derive(Clone, Debug)]
struct DiscoveredPlugin {
    key: String,
    name: String,
    version: String,
    source: String,
    dir: PathBuf,
}

enum ManifestLookup {
    Found { manifest: Value },
    Malformed,
    Missing,
}

fn is_skipped_plugin_dir(name: &str) -> bool {
    (name.starts_with("__") && name.ends_with("__"))
        || FOREIGN_HARNESS_MANIFEST_DIRS.contains(&name)
        || name.starts_with(".install-")
        || name.starts_with(".update-")
}

fn manifest_value(path: &Path) -> ManifestLookup {
    let Ok(text) = fs::read_to_string(path) else {
        return ManifestLookup::Malformed;
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let portable = path
        .extension()
        .is_some_and(|extension| extension == "json");
    let manifest = if portable {
        serde_json::from_str::<Value>(text).ok()
    } else {
        doc::parse_document(text).ok()
    };
    match manifest {
        Some(manifest) if manifest.is_object() => ManifestLookup::Found { manifest },
        _ => ManifestLookup::Malformed,
    }
}

fn lookup_plugin_manifest(dir: &Path) -> ManifestLookup {
    for name in MANIFESTS {
        let path = dir.join(name);
        if path.is_file() {
            return manifest_value(&path);
        }
    }
    let portable = dir.join("plugin.json");
    if portable.is_file() || portable.is_symlink() {
        return manifest_value(&portable);
    }
    ManifestLookup::Missing
}

fn manifest_text(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(text)) => text.trim().to_owned(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        _ => String::new(),
    }
}

fn scan_plugin_dir(
    base: &Path,
    source: &str,
    skip: &[&str],
    prefix: &str,
    depth: usize,
    out: &mut Vec<DiscoveredPlugin>,
) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    let mut children = entries
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    children.sort();
    for child in children {
        let Some(dir_name) = child.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if is_skipped_plugin_dir(dir_name) || (depth == 0 && skip.contains(&dir_name)) {
            continue;
        }
        if !child.is_dir() {
            continue;
        }
        match lookup_plugin_manifest(&child) {
            ManifestLookup::Found { manifest } => {
                let name = manifest_text(&manifest, "name");
                let name = if name.is_empty() {
                    dir_name.to_owned()
                } else {
                    name
                };
                let version = manifest_text(&manifest, "version");
                let key = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}/{dir_name}")
                };
                let source = if source == "user" && child.join(".git").exists() {
                    "git".to_owned()
                } else {
                    source.to_owned()
                };
                out.push(DiscoveredPlugin {
                    key,
                    name,
                    version,
                    source,
                    dir: child,
                });
            }
            ManifestLookup::Malformed => {}
            ManifestLookup::Missing => {
                if depth == 0 {
                    let next_prefix = if prefix.is_empty() {
                        dir_name.to_owned()
                    } else {
                        format!("{prefix}/{dir_name}")
                    };
                    scan_plugin_dir(&child, source, &[], &next_prefix, depth + 1, out);
                }
            }
        }
    }
}

fn env_enabled(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn discover_plugins(root: &Path) -> Vec<DiscoveredPlugin> {
    let mut discovered = Vec::new();
    scan_plugin_dir(
        &root.join("plugins"),
        "user",
        &SKIP_AT_ROOT,
        "",
        0,
        &mut discovered,
    );
    if env_enabled("HERMES_ENABLE_PROJECT_PLUGINS")
        && let Ok(cwd) = std::env::current_dir()
    {
        let project = cwd.join(".hermes").join("plugins");
        if project != root.join("plugins") {
            scan_plugin_dir(&project, "project", &[], "", 0, &mut discovered);
        }
    }
    // Later sources (project) win on key collision, as in upstream resolve_manifest_winners.
    let mut winners: BTreeMap<String, DiscoveredPlugin> = BTreeMap::new();
    for plugin in discovered {
        winners.insert(plugin.key.clone(), plugin);
    }
    winners.into_values().collect()
}

fn config_string_list(config: &Value, key: &str) -> Vec<String> {
    match doc::get_path(config, key).ok().flatten() {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect(),
        Some(Value::String(text)) => text
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn read_install_metadata(root: &Path) -> Value {
    let path = root.join("plugins").join(".install-metadata.json");
    let Ok(text) = fs::read_to_string(path) else {
        return Value::Null;
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(text).unwrap_or(Value::Null)
}

fn metadata_record<'a>(metadata: &'a Value, plugin: &DiscoveredPlugin) -> Option<&'a Value> {
    let map = metadata.as_object()?;
    let dir_name = plugin
        .dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    [plugin.name.as_str(), plugin.key.as_str(), dir_name]
        .into_iter()
        .find_map(|key| map.get(key))
        .filter(|record| record.is_object())
}

fn plugin_source_label(plugin: &DiscoveredPlugin, metadata: &Value) -> String {
    let mut label = plugin.source.clone();
    let Some(record) = metadata_record(metadata, plugin) else {
        return label;
    };
    if record.get("pinned").and_then(Value::as_bool) == Some(true)
        && let Some(revision) = record
            .get("revision")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|revision| !revision.is_empty())
    {
        let short: String = revision.chars().take(8).collect();
        label = format!("{label} pinned@{short}");
    }
    if let Some(source) = record
        .get("source")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|source| !source.is_empty())
    {
        label = format!("{label}, source {source}");
    }
    label
}

fn format_plugin(plugin: &DiscoveredPlugin, source: &str) -> String {
    if plugin.version.is_empty() {
        format!("{} ({source})", plugin.name)
    } else {
        format!("{} v{} ({source})", plugin.name, plugin.version)
    }
}

fn plugin_matches(plugin: &DiscoveredPlugin, name: &str) -> bool {
    plugin.key == name
        || plugin.name == name
        || plugin.key.rsplit('/').next() == Some(name)
        || plugin
            .dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|dir_name| dir_name == name)
}

/// Enabled config plugins plus installed plugin manifests, annotated with versions and sources.
pub(crate) fn config_plugins(config: &Value, root: &Path) -> Vec<String> {
    let discovered = discover_plugins(root);
    let metadata = read_install_metadata(root);
    let enabled = config_string_list(config, "plugins.enabled");
    let mut used = vec![false; discovered.len()];
    let mut rows: Vec<(String, String)> = Vec::new();
    for name in enabled {
        if let Some((index, plugin)) = discovered
            .iter()
            .enumerate()
            .find(|(index, plugin)| !used[*index] && plugin_matches(plugin, &name))
        {
            used[index] = true;
            let source = plugin_source_label(plugin, &metadata);
            rows.push((plugin.name.clone(), format_plugin(plugin, &source)));
        } else {
            rows.push((name.clone(), name));
        }
    }
    for (index, plugin) in discovered.iter().enumerate() {
        if !used[index] {
            let source = plugin_source_label(plugin, &metadata);
            rows.push((plugin.name.clone(), format_plugin(plugin, &source)));
        }
    }
    rows.sort();
    let mut seen = HashSet::new();
    rows.into_iter()
        .map(|(_, display)| display)
        .filter(|display| seen.insert(display.clone()))
        .collect()
}

/// Platforms enabled in `platforms.<name>.enabled`, sorted.
pub(crate) fn config_platforms(config: &Value) -> Vec<String> {
    let mut names = doc::get_path(config, "platforms")
        .ok()
        .flatten()
        .and_then(Value::as_object)
        .map(|platforms| {
            platforms
                .iter()
                .filter(|(_, value)| {
                    value.get("enabled").and_then(Value::as_bool) == Some(true)
                        || value.as_bool() == Some(true)
                })
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    names.sort();
    names
}

const INTERESTING: [(&str, &str); 21] = [
    ("agent", "max_turns"),
    ("agent", "gateway_timeout"),
    ("agent", "session_stall_timeout"),
    ("agent", "sanitizer_heal_escalation_threshold"),
    ("agent", "tool_use_enforcement"),
    ("agent", "execution_guidance"),
    ("terminal", "backend"),
    ("terminal", "docker_image"),
    ("terminal", "persistent_shell"),
    ("browser", "allow_private_urls"),
    ("compression", "enabled"),
    ("compression", "threshold"),
    ("compression", "in_place"),
    ("display", "streaming"),
    ("display", "skin"),
    ("display", "show_reasoning"),
    ("privacy", "redact_pii"),
    ("tts", "provider"),
    ("security", "redact_secrets"),
    ("approvals", "mode"),
    ("memory", "provider"),
];

pub fn run(root: &Path, show_keys: bool) -> Result<()> {
    hermes_config::secret_sources::hydrate_profile_secret_sources(root);
    println!("{}", report(root, show_keys)?);
    Ok(())
}

/// Render the dump report as text without printing it.
pub(crate) fn report(root: &Path, show_keys: bool) -> Result<String> {
    let raw = read_config(root)?;
    let user = doc::parse_document(&raw)?;
    let merged = doc::merged_config_for_profile(root, &raw)?;
    let env = ProfileEnv::load(root);
    let profile = profile_name(root);
    let model = doc::get_path(&merged, "model.default")?
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .or_else(|| {
            doc::get_path(&merged, "model")
                .ok()
                .flatten()
                .and_then(Value::as_str)
                .filter(|model| !model.is_empty())
        })
        .unwrap_or("(not set)");
    let provider = doc::get_path(&merged, "model.provider")?
        .and_then(Value::as_str)
        .filter(|provider| !provider.is_empty())
        .unwrap_or("(auto)");
    let config_backend = doc::get_path(&merged, "terminal.backend")?
        .and_then(Value::as_str)
        .unwrap_or("local");
    let env_backend = env
        .resolve("TERMINAL_ENV", |name| std::env::var(name).ok())
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());
    let terminal = match env_backend {
        Some(backend) if backend != config_backend.to_ascii_lowercase() => format!(
            "{backend}  (TERMINAL_ENV overrides config.yaml terminal.backend={config_backend})"
        ),
        _ => config_backend.to_owned(),
    };
    let (commit, date) = running_git_provenance(root);
    let version_suffix = if date.is_empty() {
        format!("[{commit}]")
    } else {
        format!("[{commit}] ({date})")
    };

    let mut lines = vec![
        "--- hermes dump ---".to_owned(),
        format!(
            "version:          Hermes Agent v{} {version_suffix} (Rust {}/{})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
        format!(
            "os:               {} {} {}",
            std::env::consts::OS,
            std::env::consts::ARCH,
            std::env::consts::FAMILY
        ),
        format!("profile:          {profile}"),
        format!("hermes_home:      {}", root.display()),
        format!("model:            {model}"),
        format!("provider:         {provider}"),
        format!("terminal:         {terminal}"),
        String::new(),
        "api_keys:".to_owned(),
    ];
    lines.extend(api_key_lines(root, &env, show_keys));

    let toolsets = doc::get_path(&merged, "platform_toolsets.cli")?
        .and_then(Value::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|names| !names.is_empty())
        .or_else(|| {
            doc::get_path(&merged, "toolsets")
                .ok()
                .flatten()
                .and_then(Value::as_array)
                .map(|names| {
                    names
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
        })
        .unwrap_or_else(|| "(default)".to_owned());
    let mcp = mcp_server_count(&merged)?;
    let memory = doc::get_path(&merged, "memory.provider")?
        .and_then(Value::as_str)
        .filter(|provider| !provider.is_empty())
        .unwrap_or("built-in");
    let mut platforms = PLATFORM_ENV
        .iter()
        .filter(|(_, variable)| {
            env.resolve(variable, |name| std::env::var(name).ok())
                .is_some_and(|value| !value.trim().is_empty())
        })
        .map(|(platform, _)| (*platform).to_owned())
        .collect::<Vec<_>>();
    for platform in config_platforms(&merged) {
        if !platforms.contains(&platform) {
            platforms.push(platform);
        }
    }
    let plugins = config_plugins(&merged, root);
    lines.extend([
        String::new(),
        "features:".to_owned(),
        format!("  toolsets:           {toolsets}"),
        format!("  mcp_servers:        {mcp}"),
        format!("  memory_provider:    {memory}"),
        format!(
            "  gateway:            {}",
            crate::gateway_status::probe_blocking(root)
        ),
        format!(
            "  platforms:          {}",
            if platforms.is_empty() {
                "none".to_owned()
            } else {
                platforms.join(", ")
            }
        ),
        format!(
            "  plugins:            {}",
            if plugins.is_empty() {
                "none".to_owned()
            } else {
                plugins.join(", ")
            }
        ),
        format!("  cron_jobs:          {}", cron_summary(root)),
        format!("  skills:             {}", skill_count(root)),
    ]);

    let overrides = config_overrides(&user);
    if !overrides.is_empty() {
        lines.push(String::new());
        lines.push("config_overrides:".to_owned());
        for (key, value) in overrides {
            lines.push(format!("  {key}: {value}"));
        }
    }
    lines.push("--- end dump ---".to_owned());
    Ok(hermes_config::vault::redact_registered_values(
        &lines.join("\n"),
    ))
}

fn mcp_server_count(config: &Value) -> Result<usize> {
    if let Some(servers) = doc::get_path(config, "mcp_servers")?.and_then(Value::as_object) {
        return Ok(servers.len());
    }
    Ok(doc::get_path(config, "mcp.servers")?
        .and_then(Value::as_object)
        .map_or(0, serde_json::Map::len))
}

pub(crate) fn profile_name(root: &Path) -> String {
    if root
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "profiles")
    {
        root.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("(unknown)")
            .to_owned()
    } else {
        "(default)".to_owned()
    }
}

fn entry_has_secret(entry: &Value) -> bool {
    ["access_token", "agent_key"].iter().any(|field| {
        entry
            .get(*field)
            .and_then(Value::as_str)
            .is_some_and(|token| !token.trim().is_empty())
    })
}

/// Upstream `pool_provider_for_env`: the credential-pool id behind `variable`, or `None` for a
/// non-provider key.
fn pool_provider_for_env(variable: &str) -> Option<&'static str> {
    if let Some((provider, _)) = POOL_ENV_PROVIDERS
        .iter()
        .find(|(_, variables)| variables.contains(&variable))
    {
        return Some(provider);
    }
    if let Some(profile) = hermes_providers::profiles::ALL.iter().find(|profile| {
        profile.key_env == variable
            || hermes_providers::registry::credential_envs(profile).contains(&variable)
    }) {
        return Some(profile.name);
    }
    None
}

fn provider_for_env(variable: &str) -> Option<&'static str> {
    pool_provider_for_env(variable)
}

fn auth_store(root: &Path) -> Option<Value> {
    let text = fs::read_to_string(root.join("auth.json")).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str::<Value>(text).ok()
}

fn global_auth_store(root: &Path) -> Option<Value> {
    if root
        .parent()
        .and_then(Path::file_name)
        .is_none_or(|name| name != "profiles")
    {
        return None;
    }
    let global = root.parent()?.parent()?.join("auth.json");
    let text = fs::read_to_string(global).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str::<Value>(text).ok()
}

fn pool_entries(store: &Value, provider: &str) -> Vec<Value> {
    let Some(pool) = store.get("credential_pool").and_then(Value::as_object) else {
        return Vec::new();
    };
    pool.get(provider)
        .or_else(|| {
            pool.iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(provider))
                .map(|(_, value)| value)
        })
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// Whether the profile's `auth.json` credential pool (or upstream's global-root fallback)
/// holds a usable secret for the provider behind `variable`. A missing or unreadable store
/// reports false rather than crashing a report.
pub(crate) fn pool_holds_credential(root: &Path, variable: &str) -> bool {
    let Some(provider) = provider_for_env(variable) else {
        return false;
    };
    if auth_store(root)
        .is_some_and(|store| pool_entries(&store, provider).iter().any(entry_has_secret))
    {
        return true;
    }
    global_auth_store(root)
        .map(|store| pool_entries(&store, provider).iter().any(entry_has_secret))
        .unwrap_or(false)
}

fn env_file_keys(root: &Path) -> HashSet<String> {
    let bytes = fs::read(root.join(".env")).unwrap_or_default();
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    let text = String::from_utf8_lossy(bytes);
    text.lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || !trimmed.contains('=') {
                return None;
            }
            let body = if trimmed
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("export "))
            {
                trimmed[7..].trim_start()
            } else {
                trimmed
            };
            let (name, value) = body.split_once('=')?;
            let name = name.trim();
            let value = value.trim().trim_matches(['\'', '"']);
            (!name.is_empty() && !value.is_empty()).then(|| name.to_owned())
        })
        .collect()
}

fn api_key_lines(root: &Path, env: &ProfileEnv, show_keys: bool) -> Vec<String> {
    let dotenv = env_file_keys(root);
    API_KEYS
        .iter()
        .map(|(variable, label)| {
            let value = env.resolve(variable, |name| std::env::var(name).ok());
            let shell_only = !dotenv.contains(*variable);
            let display = match value.as_deref().filter(|value| !value.trim().is_empty()) {
                Some(value) if show_keys => {
                    let masked = doc::mask_secret(value);
                    if shell_only {
                        format!("{masked} (shell only — not in .env; managed/desktop backend may not see it)")
                    } else {
                        masked
                    }
                }
                Some(_) => {
                    if shell_only {
                        "set (shell only — not in .env; managed/desktop backend may not see it)"
                            .to_owned()
                    } else {
                        "set".to_owned()
                    }
                }
                None if pool_holds_credential(root, variable) => "set (auth pool)".to_owned(),
                None => "not set".to_owned(),
            };
            format!("  {label:<20} {display}")
        })
        .collect()
}

fn config_overrides(user: &Value) -> Vec<(String, String)> {
    INTERESTING
        .iter()
        .filter_map(|(section, key)| {
            let path = format!("{section}.{key}");
            let user_value = doc::get_path(user, &path).ok().flatten()?;
            let default_value = doc::get_path(doc::defaults(), &path).ok().flatten();
            (Some(user_value) != default_value)
                .then(|| (path, doc::render_value(user_value, false)))
        })
        .collect()
}

pub(crate) fn cron_summary(root: &Path) -> String {
    let path = root.join("cron").join("jobs.json");
    let Ok(text) = fs::read_to_string(path) else {
        return "0".to_owned();
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return "(error reading)".to_owned();
    };
    let Some(jobs) = value.get("jobs").and_then(Value::as_array) else {
        return "0".to_owned();
    };
    let active = jobs
        .iter()
        .filter(|job| job.get("enabled").and_then(Value::as_bool).unwrap_or(true))
        .count();
    format!("{active} active / {} total", jobs.len())
}

pub(crate) fn skill_count(root: &Path) -> usize {
    count_skill_files(&root.join("skills"))
}

fn count_skill_files(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut count = 0;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() {
            count += count_skill_files(&path);
        } else if file_type.is_file() && path.file_name().is_some_and(|name| name == "SKILL.md") {
            count += 1;
        }
    }
    count
}

// ---------------------------------------------------------------------------
// Git provenance (`hermes_cli/dump.py::_get_git_commit`, `_get_git_commit_date`)
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

fn git_executable(cwd: &Path) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    #[cfg(windows)]
    let names: &[&str] = &["git.exe", "git.cmd", "git.bat"];
    #[cfg(not(windows))]
    let names: &[&str] = &["git"];
    for directory in std::env::split_paths(&path_var) {
        let base = if directory.is_absolute() {
            directory
        } else {
            cwd.join(directory)
        };
        for name in names {
            let candidate = base.join(name);
            if executable_file(&candidate) && git_usable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Upstream `hermes_platform.resolver.git.inspect_git`: refuse macOS's uninstalled
/// `/usr/bin/git` CLT stub so spawning it never raises Apple's install dialog.
fn git_usable(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let is_stub = fs::canonicalize(path).ok() == fs::canonicalize("/usr/bin/git").ok();
        if is_stub {
            if let Ok(developer_dir) = std::env::var("DEVELOPER_DIR")
                && !developer_dir.trim().is_empty()
            {
                let root = Path::new(developer_dir.trim());
                return executable_file(&root.join("usr/bin/git"))
                    || executable_file(&root.join("Contents/Developer/usr/bin/git"));
            }
            return Command::new("/usr/bin/xcode-select")
                .arg("-p")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
        }
    }
    let _ = path;
    true
}

/// Stripped stdout of `git <args>` run in `root`, or `None` on failure/timeout (5 s upstream).
fn git_run(root: &Path, args: &[&str]) -> Option<String> {
    if !root.is_dir() {
        return None;
    }
    let git = git_executable(root)?;
    let mut child = Command::new(git)
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait().ok()? {
            Some(status) => break status,
            None if started.elapsed() >= Duration::from_secs(5) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    if !status.success() {
        return None;
    }
    let mut output = String::new();
    child.stdout.take()?.read_to_string(&mut output).ok()?;
    let output = output.trim().to_owned();
    (!output.is_empty()).then_some(output)
}

/// Short commit hash for `root` (`git rev-parse --short=8 HEAD`), or `(unknown)`.
pub(crate) fn git_commit(root: &Path) -> String {
    git_run(root, &["rev-parse", "--short=8", "HEAD"]).unwrap_or_else(|| "(unknown)".to_owned())
}

/// HEAD commit date `YYYY-MM-DD`, or `""` when unavailable.
pub(crate) fn git_commit_date(root: &Path) -> String {
    git_run(root, &["log", "-1", "--format=%cd", "--date=short", "HEAD"]).unwrap_or_default()
}

fn ancestor_with_git(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|candidate| candidate.join(".git").exists())
        .map(Path::to_path_buf)
}

/// Running-install project root candidates: explicit install root, the profile root (tests often
/// point a scratch install there), the working checkout, the executable's ancestors and finally
/// the compile-time workspace root.
fn project_root(root: &Path) -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("HERMES_INSTALL_ROOT")
        && let Some(found) = ancestor_with_git(Path::new(&explicit))
    {
        return Some(found);
    }
    if let Some(found) = ancestor_with_git(root) {
        return Some(found);
    }
    if let Ok(cwd) = std::env::current_dir()
        && let Some(found) = ancestor_with_git(&cwd)
    {
        return Some(found);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(found) = exe.parent().and_then(ancestor_with_git)
    {
        return Some(found);
    }
    let compile_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    ancestor_with_git(&compile_root)
}

fn install_stamp_provenance(root: &Path) -> Option<(String, String)> {
    let text = fs::read_to_string(root.join("install-stamp.json")).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let value: Value = serde_json::from_str(text).ok()?;
    let commit = value.get("commit").and_then(Value::as_str)?.trim();
    if commit.is_empty() || commit.chars().all(|ch| ch == '0') {
        return None;
    }
    let short: String = commit.chars().take(8).collect();
    let date = value
        .get("commitDate")
        .and_then(Value::as_i64)
        .and_then(|timestamp| chrono::DateTime::from_timestamp(timestamp, 0))
        .map(|timestamp| timestamp.format("%Y-%m-%d").to_string())
        .unwrap_or_default();
    Some((short, date))
}

fn running_git_provenance(root: &Path) -> (String, String) {
    if let Some(project) = project_root(root) {
        let commit = git_commit(&project);
        if commit != "(unknown)" {
            return (commit, git_commit_date(&project));
        }
        if let Some((commit, date)) = install_stamp_provenance(&project) {
            return (commit, date);
        }
    }
    (
        option_env!("HERMES_GIT_COMMIT")
            .unwrap_or("(unknown)")
            .to_owned(),
        option_env!("HERMES_GIT_COMMIT_DATE")
            .unwrap_or("")
            .to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    #[test]
    fn overrides_only_report_non_defaults() {
        let user =
            doc::parse_document("agent:\n  max_turns: 7\nmodel:\n  provider: auto\n").unwrap();
        let overrides = config_overrides(&user);
        assert_eq!(overrides.len(), 1);
        assert_eq!(overrides[0].0, "agent.max_turns");
        assert_eq!(overrides[0].1, "7");
    }

    #[test]
    fn profile_name_reads_a_named_profile_directory() {
        assert_eq!(
            profile_name(Path::new("/home/hermes/profiles/coder")),
            "coder"
        );
        assert_eq!(profile_name(Path::new("/home/hermes")), "(default)");
    }

    #[test]
    fn skill_count_recurses_and_counts_skill_md() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("skills/a/b")).unwrap();
        fs::write(dir.path().join("skills/a/SKILL.md"), "x").unwrap();
        fs::write(dir.path().join("skills/a/b/SKILL.md"), "x").unwrap();
        fs::write(dir.path().join("skills/a/b/README.md"), "x").unwrap();
        assert_eq!(skill_count(dir.path()), 2);
    }

    #[test]
    fn cron_summary_reads_enabled_jobs() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("cron")).unwrap();
        fs::write(
            dir.path().join("cron/jobs.json"),
            r#"{"jobs":[{"enabled":true},{"enabled":false}]}"#,
        )
        .unwrap();
        assert_eq!(cron_summary(dir.path()), "1 active / 2 total");
        assert_eq!(cron_summary(&dir.path().join("missing")), "0");
    }

    #[test]
    fn git_provenance_is_authoritative_for_the_requested_root() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain");
        fs::create_dir(&plain).unwrap();
        assert_eq!(git_commit(&plain), "(unknown)");
        assert_eq!(git_commit_date(&plain), "");

        let repo = dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join("file.txt"), "x").unwrap();
        git(&repo, &["init", "-b", "main"]);
        git(
            &repo,
            &[
                "-c",
                "user.email=t@example.com",
                "-c",
                "user.name=t",
                "add",
                ".",
            ],
        );
        git(
            &repo,
            &[
                "-c",
                "user.email=t@example.com",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "scratch",
                "--no-gpg-sign",
            ],
        );
        let expected = git(&repo, &["rev-parse", "--short=8", "HEAD"]);
        let expected_date = git(
            &repo,
            &["log", "-1", "--format=%cd", "--date=short", "HEAD"],
        );
        assert_eq!(git_commit(&repo), expected);
        assert_eq!(git_commit_date(&repo), expected_date);
        assert_eq!(expected.chars().count(), 8);
    }

    #[test]
    fn dotenv_key_names_ignore_comments_empty_values_and_bom() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = b"\xef\xbb\xbf".to_vec();
        bytes.extend_from_slice(
            b"# COMMENTED=1\nOPENROUTER_API_KEY=sk-or-xxxx\nexport FIRECRAWL_API_KEY='fc'\n\
              EMPTY_KEY=\nQUOTED_EMPTY=\"\"\n  EXPORT SPACED_KEY = value \nNOT_A_PAIR\n",
        );
        fs::write(dir.path().join(".env"), bytes).unwrap();
        let keys = env_file_keys(dir.path());
        assert!(keys.contains("OPENROUTER_API_KEY"));
        assert!(keys.contains("FIRECRAWL_API_KEY"));
        assert!(keys.contains("SPACED_KEY"));
        assert!(!keys.contains("EMPTY_KEY"));
        assert!(!keys.contains("QUOTED_EMPTY"));
        assert!(!keys.contains("COMMENTED"));
    }

    #[test]
    fn pool_provider_mapping_matches_upstream_registry_ids() {
        assert_eq!(provider_for_env("ZAI_API_KEY"), Some("zai"));
        assert_eq!(provider_for_env("ANTHROPIC_TOKEN"), Some("anthropic"));
        assert_eq!(provider_for_env("OPENAI_API_KEY"), Some("openai-api"));
        assert_eq!(provider_for_env("KIMI_API_KEY"), Some("kimi-coding"));
        assert_eq!(provider_for_env("DASHSCOPE_API_KEY"), Some("alibaba"));
        assert_eq!(provider_for_env("GITHUB_TOKEN"), None);
    }

    #[test]
    fn plugin_discovery_reports_nested_portable_versions_and_sources() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("plugins/web/exa")).unwrap();
        fs::write(
            root.join("plugins/web/exa/plugin.yaml"),
            "name: exa\nversion: 2.0.0\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("plugins/portable")).unwrap();
        fs::write(
            root.join("plugins/portable/plugin.json"),
            r#"{"name":"portable","version":"0.1"}"#,
        )
        .unwrap();
        fs::create_dir_all(root.join("plugins/cloned/.git")).unwrap();
        fs::write(
            root.join("plugins/cloned/plugin.yaml"),
            "name: cloned\nversion: 3.0.0\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("plugins/__pycache__")).unwrap();
        fs::write(
            root.join("plugins/__pycache__/plugin.yaml"),
            "name: hidden\n",
        )
        .unwrap();

        let config = doc::parse_document("plugins:\n  enabled:\n    - web/exa\n").unwrap();
        let plugins = config_plugins(&config, root);
        assert!(
            plugins.iter().any(|p| p == "exa v2.0.0 (user)"),
            "{plugins:?}"
        );
        assert!(
            plugins.iter().any(|p| p == "portable v0.1 (user)"),
            "{plugins:?}"
        );
        assert!(
            plugins.iter().any(|p| p == "cloned v3.0.0 (git)"),
            "{plugins:?}"
        );
        assert!(!plugins.iter().any(|p| p.contains("hidden")), "{plugins:?}");
    }

    #[test]
    fn plugin_source_uses_pin_and_install_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("plugins/plug/.git")).unwrap();
        fs::write(
            root.join("plugins/plug/plugin.yaml"),
            "name: plug\nversion: 1.0.0\n",
        )
        .unwrap();
        fs::write(
            root.join("plugins/.install-metadata.json"),
            r#"{"plug":{"pinned":true,"revision":"abcdef0123456789","source":"https://example/o/r"}}"#,
        )
        .unwrap();
        let plugins = config_plugins(&Value::Object(Default::default()), root);
        assert_eq!(
            plugins,
            vec!["plug v1.0.0 (git pinned@abcdef01, source https://example/o/r)".to_owned()]
        );
    }
}
