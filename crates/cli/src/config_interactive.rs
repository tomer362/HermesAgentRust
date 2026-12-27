//! Interactive configuration prompts shared by `hermes config migrate` and `hermes setup`.
//!
//! Mirrors upstream `hermes_cli.config.migrate_config` (`required` env vars,
//! `_offer_new_optional_env_vars`, `_offer_skill_config_vars`) with an injectable [`Console`] so
//! scripted-stdin tests exercise the exact numbered/yes-no prompt loops deterministically.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use serde_json::Value;

use crate::prompt::Console;

/// One required environment variable prompt. Upstream `REQUIRED_ENV_VARS` is intentionally empty
/// (the main LLM provider is handled by `hermes model` / setup), but the prompt path is kept for
/// parity and future entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RequiredEnvVar {
    pub name: &'static str,
    pub description: &'static str,
    pub prompt: &'static str,
    pub password: bool,
    pub url: Option<&'static str>,
}

/// Upstream `hermes_cli/config.py:REQUIRED_ENV_VARS` (empty at the pinned revision).
pub(crate) const REQUIRED_ENV_VARS: &[RequiredEnvVar] = &[];

/// Env vars introduced per config version (upstream `ENV_VARS_BY_VERSION`, config.py:618).
pub(crate) const ENV_VARS_BY_VERSION: [(i64, &[&str]); 5] = [
    (
        3,
        &[
            "FIRECRAWL_API_KEY",
            "BROWSERBASE_API_KEY",
            "BROWSERBASE_PROJECT_ID",
            "FAL_KEY",
        ],
    ),
    (4, &["VOICE_TOOLS_OPENAI_KEY", "ELEVENLABS_API_KEY"]),
    (
        5,
        &[
            "WHATSAPP_ENABLED",
            "WHATSAPP_MODE",
            "WHATSAPP_ALLOWED_USERS",
            "SLACK_BOT_TOKEN",
            "SLACK_APP_TOKEN",
            "SLACK_ALLOWED_USERS",
        ],
    ),
    (10, &["TAVILY_API_KEY"]),
    (11, &["TERMINAL_MODAL_MODE"]),
];

fn env_value(root: &Path, name: &str) -> Option<String> {
    let env = ProfileEnv::load(root);
    env.resolve(name, |name| std::env::var(name).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Upstream `get_missing_env_vars(required_only=True)`: required variables that are unset.
pub(crate) fn missing_required_env(
    root: &Path,
    required: &[RequiredEnvVar],
) -> Vec<RequiredEnvVar> {
    required
        .iter()
        .copied()
        .filter(|var| env_value(root, var.name).is_none())
        .collect()
}

/// Prompt for missing required env variables (`_prompt_and_save_env` loop). Returns the saved
/// variable names and the number of skipped prompts via `warnings`.
pub(crate) fn prompt_required_env(
    root: &Path,
    required: &[RequiredEnvVar],
    console: &mut Console<'_>,
) -> Result<(Vec<String>, Vec<String>)> {
    let missing = missing_required_env(root, required);
    if missing.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    console.line("\n\u{26a0}\u{fe0f}  Missing required environment variables:");
    for var in &missing {
        console.line(format!("   \u{2022} {}: {}", var.name, var.description));
    }
    console.line("\nLet's configure them now:\n");
    let mut saved = Vec::new();
    let mut warnings = Vec::new();
    for var in missing {
        if let Some(url) = var.url {
            console.line(format!("  Get your key at: {url}"));
        }
        let prompt = format!("  {}: ", var.prompt);
        let answer = if var.password {
            console.ask_secret(&prompt)
        } else {
            console.ask(&prompt)
        };
        if let Some(value) = answer.filter(|value| !value.is_empty()) {
            crate::config_cmd::set_env_value(root, var.name, &value)?;
            console.line(format!("  \u{2713} Saved {}", var.name));
            saved.push(var.name.to_owned());
        } else {
            warnings.push(format!("Skipped {} - some features may not work", var.name));
        }
        console.blank();
    }
    Ok((saved, warnings))
}

/// Upstream `_offer_new_optional_env_vars` (config.py:1286): offer env vars new since the stamp.
pub(crate) fn offer_new_optional_env_vars(
    root: &Path,
    current: i64,
    latest: i64,
    console: &mut Console<'_>,
) -> Result<()> {
    let optional = doc::optional_env()
        .as_object()
        .context("generated optional env catalog must be a mapping")?;
    let env = ProfileEnv::load(root);
    let mut names = BTreeSet::new();
    for (version, vars) in ENV_VARS_BY_VERSION {
        if version > current && version <= latest {
            names.extend(vars.iter().copied());
        }
    }
    let new_and_unset: Vec<(&str, &Value)> = names
        .into_iter()
        .filter(|name| {
            env.resolve(name, |name| std::env::var(name).ok())
                .is_none_or(|value| value.trim().is_empty())
        })
        .filter_map(|name| optional.get(name).map(|info| (name, info)))
        .collect();
    if new_and_unset.is_empty() {
        return Ok(());
    }
    let text = |info: &Value, key: &str| {
        info.get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    console.line(format!(
        "\n  {} new optional key(s) in this update:",
        new_and_unset.len()
    ));
    for (name, info) in &new_and_unset {
        console.line(format!(
            "    \u{2022} {name} \u{2014} {}",
            text(info, "description")
        ));
    }
    console.blank();
    let answer = console
        .ask("  Configure new keys? [y/N]: ")
        .unwrap_or_default();
    if !matches!(answer.to_lowercase().as_str(), "y" | "yes") {
        console.line("  Set later with: hermes config set <key> <value>");
        return Ok(());
    }
    console.blank();
    for (name, info) in &new_and_unset {
        let description = text(info, "description");
        console.line(format!(
            "  {}",
            if description.is_empty() {
                *name
            } else {
                description.as_str()
            }
        ));
        let url = text(info, "url");
        if !url.is_empty() {
            console.line(format!("  Get your key at: {url}"));
        }
        let prompt = text(info, "prompt");
        let prompt = if prompt.is_empty() {
            (*name).to_owned()
        } else {
            prompt
        };
        let secret = info
            .get("password")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ask = format!("  {prompt} (Enter to skip): ");
        let answer = if secret {
            console.ask_secret(&ask)
        } else {
            console.ask(&ask)
        };
        if let Some(value) = answer
            && !value.is_empty()
        {
            crate::config_cmd::set_env_value(root, name, &value)?;
            console.line(format!("  \u{2713} Saved {name}"));
        }
        console.blank();
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SkillConfigDeclaration {
    key: String,
    description: String,
    prompt: String,
    default: Option<String>,
    skill: String,
}

fn display_default(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "on".to_owned(),
        Value::Bool(false) => "off".to_owned(),
        other => other.to_string(),
    }
}

fn collect_skill_declarations(
    directory: &Path,
    depth: usize,
    disabled: &BTreeSet<String>,
    out: &mut Vec<SkillConfigDeclaration>,
    seen: &mut BTreeSet<String>,
) {
    if depth > 4 {
        return;
    }
    let Ok(metadata) = fs::symlink_metadata(directory) else {
        return;
    };
    if !metadata.is_dir() || metadata.is_symlink() {
        return;
    }
    let skill_file = directory.join("SKILL.md");
    if let Ok(metadata) = fs::symlink_metadata(&skill_file)
        && metadata.is_file()
        && !metadata.is_symlink()
        && let Ok(text) = fs::read_to_string(&skill_file)
        && let Some(frontmatter) = skill_frontmatter(&text)
    {
        let fallback = directory
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let skill = frontmatter
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(fallback);
        if !disabled.contains(skill)
            && let Some(raw) = doc::get_path(&frontmatter, "metadata.hermes.config")
                .ok()
                .flatten()
        {
            let entries = match raw {
                Value::Object(_) => vec![raw],
                Value::Array(items) => items.iter().collect(),
                _ => Vec::new(),
            };
            for entry in entries {
                let Some(key) = entry
                    .get("key")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|key| !key.is_empty())
                else {
                    continue;
                };
                let description = entry
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default();
                if description.is_empty() || !seen.insert(key.to_owned()) {
                    continue;
                }
                let prompt = entry
                    .get("prompt")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|prompt| !prompt.is_empty())
                    .unwrap_or(description);
                let default = entry
                    .get("default")
                    .filter(|value| !value.is_null())
                    .map(display_default);
                out.push(SkillConfigDeclaration {
                    key: key.to_owned(),
                    description: description.to_owned(),
                    prompt: prompt.to_owned(),
                    default,
                    skill: skill.to_owned(),
                });
            }
        }
        return;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_dir() && !metadata.is_symlink() {
            collect_skill_declarations(&path, depth + 1, disabled, out, seen);
        }
    }
}

fn skill_frontmatter(text: &str) -> Option<Value> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut body = Vec::new();
    for line in lines {
        if line.trim() == "---" {
            return doc::parse_document(&body.join("\n")).ok();
        }
        body.push(line.to_owned());
    }
    None
}

fn missing_skill_config(root: &Path) -> Result<Vec<SkillConfigDeclaration>> {
    let source = crate::profiles::read_config(root)?;
    let merged = doc::merged_config_for_profile(root, &source)?;
    let disabled = doc::get_path(&merged, "skills.disabled")
        .ok()
        .flatten()
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect::<BTreeSet<_>>()
        })
        .unwrap_or_default();
    let mut declarations = Vec::new();
    let mut seen = BTreeSet::new();
    collect_skill_declarations(
        &root.join("skills"),
        0,
        &disabled,
        &mut declarations,
        &mut seen,
    );
    Ok(declarations
        .into_iter()
        .filter(|declaration| {
            let path = format!("skills.config.{}", declaration.key);
            match doc::get_path(&merged, &path).ok().flatten() {
                None | Some(Value::Null) => true,
                Some(Value::String(text)) => text.trim().is_empty(),
                Some(_) => false,
            }
        })
        .collect())
}

/// Upstream `_offer_skill_config_vars` (config.py:1308): offer skill-declared settings missing or
/// empty under `skills.config.<key>`, persist answers into config.yaml, and return warnings for
/// skipped declarations.
pub(crate) fn offer_skill_config_vars(
    root: &Path,
    console: &mut Console<'_>,
) -> Result<Vec<String>> {
    let missing = missing_skill_config(root)?;
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    console.line(format!(
        "\n  {} skill setting(s) not configured:",
        missing.len()
    ));
    for var in &missing {
        console.line(format!(
            "    \u{2022} {} \u{2014} {} (from skill: {})",
            var.key, var.description, var.skill
        ));
    }
    console.blank();
    if !console.confirm("  Configure skill settings? [y/N]: ", false) {
        console.line("  Set later with: hermes config set <key> <value>");
        return Ok(Vec::new());
    }
    console.blank();
    let mut warnings = Vec::new();
    for var in missing {
        let default = var.default.unwrap_or_default();
        let default_hint = if default.is_empty() {
            String::new()
        } else {
            format!(" (default: {default})")
        };
        let value = console
            .ask(&format!("  {}{default_hint}: ", var.prompt))
            .unwrap_or_default();
        let value = if value.is_empty() { default } else { value };
        if value.is_empty() {
            warnings.push(format!(
                "Skipped {} \u{2014} skill '{}' may ask for it later",
                var.key, var.skill
            ));
        } else {
            let source = crate::profiles::read_config(root)?;
            let updated = doc::set_text(
                &source,
                &format!("skills.config.{}", var.key),
                &Value::String(value.clone()),
                false,
            )
            .with_context(|| format!("save skill setting {}", var.key))?;
            crate::config_cmd::write_config(root, &updated)?;
            console.line(format!("  \u{2713} Saved {} = {value}", var.key));
        }
        console.blank();
    }
    Ok(warnings)
}

/// Test seam mirroring `hermes config migrate` required/optional/skill prompt ordering.
#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn profile() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.yaml"), "{}\n").unwrap();
        dir
    }

    #[test]
    fn optional_env_offer_saves_secret_without_echoing_it() {
        let profile = profile();
        std::fs::write(
            profile.path().join(".env"),
            "BROWSERBASE_API_KEY=x\nBROWSERBASE_PROJECT_ID=x\nFAL_KEY=x\n",
        )
        .unwrap();
        let mut output = Vec::new();
        {
            let mut console = Console::from_parts(
                Box::new(Cursor::new(b"y\nsk-firecrawl-secret\n".as_slice())),
                Box::new(&mut output),
            );
            offer_new_optional_env_vars(profile.path(), 2, 3, &mut console).unwrap();
        }
        let text = String::from_utf8(output).unwrap();
        assert!(
            text.contains("1 new optional key(s) in this update:"),
            "{text}"
        );
        assert!(text.contains("FIRECRAWL_API_KEY"), "{text}");
        assert!(
            text.contains("Firecrawl API key (Enter to skip): "),
            "{text}"
        );
        assert!(text.contains("Saved FIRECRAWL_API_KEY"), "{text}");
        assert!(!text.contains("sk-firecrawl-secret"), "{text}");
        let env_text = std::fs::read_to_string(profile.path().join(".env")).unwrap();
        assert!(
            env_text.contains("FIRECRAWL_API_KEY=sk-firecrawl-secret"),
            "{env_text}"
        );
    }

    #[test]
    fn required_env_prompt_saves_answers_and_records_skips() {
        let profile = profile();
        let required = [
            RequiredEnvVar {
                name: "TEST_API_KEY",
                description: "Test key",
                prompt: "Test API key",
                password: true,
                url: Some("https://example.test/keys"),
            },
            RequiredEnvVar {
                name: "OTHER_KEY",
                description: "Other key",
                prompt: "Other key",
                password: false,
                url: None,
            },
        ];
        assert_eq!(missing_required_env(profile.path(), &required).len(), 2);
        let mut output = Vec::new();
        {
            let mut console = Console::from_parts(
                Box::new(Cursor::new(b"secret\n\n".as_slice())),
                Box::new(&mut output),
            );
            let (saved, warnings) =
                prompt_required_env(profile.path(), &required, &mut console).unwrap();
            assert_eq!(saved, ["TEST_API_KEY"]);
            assert_eq!(warnings, ["Skipped OTHER_KEY - some features may not work"]);
        }
        assert_eq!(missing_required_env(profile.path(), &required).len(), 1);
        let text = String::from_utf8(output).unwrap();
        assert!(
            text.contains("Get your key at: https://example.test/keys"),
            "{text}"
        );
        assert!(text.contains("  Test API key: "), "{text}");
        assert!(text.contains("Saved TEST_API_KEY"), "{text}");
        let env_text = std::fs::read_to_string(profile.path().join(".env")).unwrap();
        assert!(env_text.contains("TEST_API_KEY=secret"), "{env_text}");
        assert!(!env_text.contains("OTHER_KEY"), "{env_text}");
    }

    #[test]
    fn skill_config_offer_persists_answers_and_defaults() {
        let profile = profile();
        std::fs::create_dir_all(profile.path().join("skills/demo")).unwrap();
        std::fs::write(
            profile.path().join("skills/demo/SKILL.md"),
            "---\nname: demo-skill\nmetadata:\n  hermes:\n    config:\n      - key: workspace_root\n        description: Workspace root\n        prompt: Workspace\n        default: ~/ws\n      - key: api_mode\n        description: API mode\n---\nBody.\n",
        )
        .unwrap();
        let mut output = Vec::new();
        {
            let mut console = Console::from_parts(
                Box::new(Cursor::new(b"y\n\nchat\n".as_slice())),
                Box::new(&mut output),
            );
            let warnings = offer_skill_config_vars(profile.path(), &mut console).unwrap();
            assert!(warnings.is_empty());
        }
        let stored = doc::parse_document(
            &std::fs::read_to_string(profile.path().join("config.yaml")).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["skills"]["config"]["workspace_root"], "~/ws");
        assert_eq!(stored["skills"]["config"]["api_mode"], "chat");
        let text = String::from_utf8(output).unwrap();
        assert!(
            text.contains("2 skill setting(s) not configured:"),
            "{text}"
        );
        assert!(text.contains("Workspace (default: ~/ws): "), "{text}");
        assert!(text.contains("Saved workspace_root = ~/ws"), "{text}");
    }

    #[test]
    fn skill_config_offer_declined_and_empty_warn() {
        let profile = profile();
        std::fs::create_dir_all(profile.path().join("skills/demo")).unwrap();
        std::fs::write(
            profile.path().join("skills/demo/SKILL.md"),
            "---\nname: demo-skill\nmetadata:\n  hermes:\n    config:\n      - key: workspace_root\n        description: Workspace root\n---\nBody.\n",
        )
        .unwrap();
        let mut output = Vec::new();
        {
            let mut console = Console::from_parts(
                Box::new(Cursor::new(b"n\n".as_slice())),
                Box::new(&mut output),
            );
            assert!(
                offer_skill_config_vars(profile.path(), &mut console)
                    .unwrap()
                    .is_empty()
            );
        }
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("Configure skill settings? [y/N]: "), "{text}");
        assert!(
            text.contains("Set later with: hermes config set <key> <value>"),
            "{text}"
        );
        let mut output = Vec::new();
        {
            let mut console = Console::from_parts(
                Box::new(Cursor::new(b"y\n\n".as_slice())),
                Box::new(&mut output),
            );
            let warnings = offer_skill_config_vars(profile.path(), &mut console).unwrap();
            assert_eq!(
                warnings,
                ["Skipped workspace_root \u{2014} skill 'demo-skill' may ask for it later"]
            );
        }
    }
}
