//! `hermes dump` — a compact, copy-pasteable setup summary for support.
//!
//! Mirrors the pinned upstream `hermes_cli/dump.py::run_dump` fields the port can back:
//! version, OS, profile, home, model/provider, terminal backend, API-key presence,
//! toolsets, MCP servers, memory provider, platforms, cron jobs, skills and user config
//! overrides. Gateway process status, git provenance and credential-pool keys remain gaps.

use std::fs;
use std::path::Path;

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

pub(crate) const PLATFORM_ENV: [(&str, &str); 9] = [
    ("telegram", "TELEGRAM_BOT_TOKEN"),
    ("discord", "DISCORD_BOT_TOKEN"),
    ("slack", "SLACK_BOT_TOKEN"),
    ("whatsapp", "WHATSAPP_ENABLED"),
    ("signal", "SIGNAL_HTTP_URL"),
    ("email", "EMAIL_ADDRESS"),
    ("sms", "TWILIO_ACCOUNT_SID"),
    ("matrix", "MATRIX_HOMESERVER_URL"),
    ("mattermost", "MATTERMOST_URL"),
];

/// Plugin names enabled in `plugins.enabled` plus installed `plugins/*/plugin.yaml` manifests.
pub(crate) fn config_plugins(config: &Value, root: &Path) -> Vec<String> {
    let mut names = doc::get_path(config, "plugins.enabled")
        .ok()
        .flatten()
        .and_then(Value::as_array)
        .map(|plugins| {
            plugins
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if let Ok(entries) = fs::read_dir(root.join("plugins")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let manifest = ["plugin.yaml", "plugin.yml"]
                .iter()
                .map(|name| path.join(name))
                .find(|manifest| manifest.is_file());
            let Some(manifest) = manifest else {
                continue;
            };
            let name = fs::read_to_string(&manifest)
                .ok()
                .and_then(|text| doc::parse_document(&text).ok())
                .and_then(|manifest| {
                    doc::get_path(&manifest, "name")
                        .ok()
                        .flatten()
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned)
                })
                .or_else(|| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_owned)
                });
            if let Some(name) = name {
                names.push(name);
            }
        }
    }
    names.sort();
    names.dedup();
    names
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
                .filter(|(_, value)| value.get("enabled").and_then(Value::as_bool) == Some(true))
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    names.sort();
    names
}

const INTERESTING: [(&str, &str); 17] = [
    ("agent", "max_turns"),
    ("agent", "gateway_timeout"),
    ("agent", "tool_use_enforcement"),
    ("agent", "execution_guidance"),
    ("terminal", "backend"),
    ("terminal", "docker_image"),
    ("terminal", "persistent_shell"),
    ("browser", "allow_private_urls"),
    ("compression", "enabled"),
    ("compression", "threshold"),
    ("display", "streaming"),
    ("display", "show_reasoning"),
    ("privacy", "redact_pii"),
    ("tts", "provider"),
    ("security", "redact_secrets"),
    ("approvals", "mode"),
    ("memory", "provider"),
];

pub fn run(root: &Path, show_keys: bool) -> Result<()> {
    println!("{}", report(root, show_keys)?);
    Ok(())
}

/// Render the dump report as text without printing it.
pub(crate) fn report(root: &Path, show_keys: bool) -> Result<String> {
    let raw = read_config(root)?;
    let user = doc::parse_document(&raw)?;
    let merged = doc::merged_config(&raw)?;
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

    let mut lines = vec![
        "--- hermes dump ---".to_owned(),
        {
            let commit = option_env!("HERMES_GIT_COMMIT").unwrap_or("unknown");
            let date = option_env!("HERMES_GIT_COMMIT_DATE").unwrap_or("");
            let suffix = if date.is_empty() {
                format!("[{commit}]")
            } else {
                format!("[{commit}] ({date})")
            };
            format!(
                "version:          Hermes Agent v{} {suffix} (Rust {}/{})",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH
            )
        },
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
    let mcp = doc::get_path(&merged, "mcp_servers")?
        .and_then(Value::as_object)
        .map_or(0, serde_json::Map::len);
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
    Ok(lines.join("\n"))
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

fn provider_for_env(variable: &str) -> Option<&'static str> {
    match variable {
        "OPENROUTER_API_KEY" => Some("openrouter"),
        "NOUS_API_KEY" => Some("nous"),
        _ => hermes_providers::profiles::ALL
            .iter()
            .find(|profile| profile.key_env == variable)
            .map(|profile| profile.name),
    }
}

/// Whether the profile's `auth.json` credential pool holds a usable secret for the provider
/// behind `variable`. A missing or unreadable store reports false rather than crashing a report.
pub(crate) fn pool_holds_credential(root: &Path, variable: &str) -> bool {
    let Some(provider) = provider_for_env(variable) else {
        return false;
    };
    let Ok(text) = fs::read_to_string(root.join("auth.json")) else {
        return false;
    };
    let Ok(store) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    store
        .get("credential_pool")
        .and_then(Value::as_object)
        .and_then(|pool| pool.get(provider))
        .and_then(Value::as_array)
        .is_some_and(|entries| entries.iter().any(entry_has_secret))
}

fn env_file_keys(root: &Path) -> std::collections::HashSet<String> {
    fs::read_to_string(root.join(".env"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            let body = trimmed.strip_prefix("export ").unwrap_or(trimmed);
            let (name, _) = body.split_once('=')?;
            Some(name.trim().to_owned())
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
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
