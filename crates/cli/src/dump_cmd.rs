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
        format!(
            "version:          Hermes Agent v{} (Rust {}/{})",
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
    lines.extend(api_key_lines(&env, show_keys));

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
    let platforms: Vec<&str> = PLATFORM_ENV
        .iter()
        .filter(|(_, variable)| {
            env.resolve(variable, |name| std::env::var(name).ok())
                .is_some_and(|value| !value.trim().is_empty())
        })
        .map(|(platform, _)| *platform)
        .collect();
    lines.extend([
        String::new(),
        "features:".to_owned(),
        format!("  toolsets:           {toolsets}"),
        format!("  mcp_servers:        {mcp}"),
        format!("  memory_provider:    {memory}"),
        "  gateway:            unknown (process status is not probed by this port)".to_owned(),
        format!(
            "  platforms:          {}",
            if platforms.is_empty() {
                "none".to_owned()
            } else {
                platforms.join(", ")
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
    println!("{}", lines.join("\n"));
    Ok(())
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

fn api_key_lines(env: &ProfileEnv, show_keys: bool) -> Vec<String> {
    API_KEYS
        .iter()
        .map(|(variable, label)| {
            let value = env.resolve(variable, |name| std::env::var(name).ok());
            let display = match value.as_deref().filter(|value| !value.trim().is_empty()) {
                Some(value) if show_keys => doc::mask_secret(value),
                Some(_) => "set".to_owned(),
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
