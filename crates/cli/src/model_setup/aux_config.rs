//! Interactive auxiliary-model routing menu for `hermes model` (upstream
//! `hermes_cli/main_provider_setup.py::_aux_config_menu`, `_aux_select_for_task`,
//! `_save_aux_choice` and `_reset_aux_to_auto`).
//!
//! Every prompt goes through the injected [`Console`] so scripted-stdin tests run without
//! global stdio. Writes are comment-preserving edits of `auxiliary.<task>` (or the top-level
//! `delegation` block for the delegation entry); routing a task never touches the primary
//! `model:` section.

use std::path::Path;

use anyhow::{Context, Result};
use hermes_config::document as doc;
use hermes_config::secret_refs;
use hermes_providers::picker::{self, PickerChoice, ProviderOptionRow};
use serde_json::Value;

use super::pricing_for_models;
use crate::config_cmd;
use crate::prompt::Console;

const AUX_TASKS: [(&str, &str, &str); 14] = [
    ("vision", "Vision", "image/screenshot analysis"),
    ("compression", "Compression", "context summarization"),
    ("approval", "Approval", "smart command approval"),
    ("mcp", "MCP", "MCP tool reasoning"),
    ("title_generation", "Title generation", "session titles"),
    ("review", "Review", "/review reviewer subagent"),
    (
        "memory_query_rewrite",
        "Memory query rewrite",
        "memory retrieval queries",
    ),
    (
        "tts_audio_tags",
        "TTS audio tags",
        "Gemini TTS tag insertion",
    ),
    ("voice_chat", "Voice chat", "spoken voice-mode replies"),
    (
        "triage_specifier",
        "Triage specifier",
        "kanban spec fleshing",
    ),
    (
        "kanban_decomposer",
        "Kanban decomposer",
        "task decomposition",
    ),
    (
        "profile_describer",
        "Profile describer",
        "auto profile descriptions",
    ),
    ("curator", "Curator", "skill-usage review pass"),
    (
        "group_router",
        "Group router",
        "who answers in auto-routed Group Chats",
    ),
];

const DELEGATION_KEY: &str = "delegation";
const DELEGATION_NAME: &str = "Delegation";
const DELEGATION_DESC: &str = "subagent model (delegate_task)";

/// The built-in auxiliary tasks plus the delegation entry, in upstream menu order.
fn menu_tasks() -> Vec<(&'static str, &'static str, &'static str)> {
    let mut tasks = AUX_TASKS.to_vec();
    tasks.push((DELEGATION_KEY, DELEGATION_NAME, DELEGATION_DESC));
    tasks
}

fn task_display_name(task: &str) -> &str {
    if task == DELEGATION_KEY {
        return DELEGATION_NAME;
    }
    AUX_TASKS
        .iter()
        .find(|(key, _, _)| *key == task)
        .map(|(_, name, _)| *name)
        .unwrap_or(task)
}

fn short_url(url: &str) -> String {
    let trimmed = url.trim();
    let trimmed = trimmed.strip_prefix("https://").unwrap_or(trimmed);
    let trimmed = trimmed.strip_prefix("http://").unwrap_or(trimmed);
    trimmed.trim_end_matches('/').to_owned()
}

fn effort_word(task_cfg: &Value) -> String {
    match task_cfg.get("reasoning_effort") {
        Some(Value::Bool(false)) => "none".to_owned(),
        Some(Value::String(text)) => text.trim().to_lowercase(),
        _ => String::new(),
    }
}

/// Render one task's stored route for the task menu (`_format_aux_current`).
fn format_aux_current(task_cfg: &Value) -> String {
    let text = |key: &str| {
        task_cfg
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned()
    };
    let base_url = text("base_url");
    let provider = {
        let provider = text("provider");
        if provider.is_empty() {
            "auto".to_owned()
        } else {
            provider
        }
    };
    let model = text("model");
    let effort = effort_word(task_cfg);
    let suffix = format!(
        "{}{}",
        if model.is_empty() {
            String::new()
        } else {
            format!(" \u{b7} {model}")
        },
        if effort.is_empty() {
            String::new()
        } else {
            format!(" \u{b7} {effort}")
        }
    );
    if !base_url.is_empty() {
        return format!("custom ({}){suffix}", short_url(&base_url));
    }
    if provider == "auto" {
        return format!("auto{suffix}");
    }
    format!("{provider}{suffix}")
}

/// Whether `auxiliary.<task>` carries `reasoning_effort` (review and
/// memory_query_rewrite omit it by design; delegation reads its own block).
fn takes_reasoning(task: &str) -> bool {
    if task == DELEGATION_KEY {
        return true;
    }
    let defaults = doc::defaults();
    defaults
        .get("auxiliary")
        .and_then(|auxiliary| auxiliary.get(task))
        .and_then(Value::as_object)
        .map(|block| block.contains_key("reasoning_effort"))
        .unwrap_or(true)
}

fn task_config(merged: &Value, task: &str) -> serde_json::Map<String, Value> {
    if task == DELEGATION_KEY {
        let delegation = merged
            .get("delegation")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut out = serde_json::Map::new();
        for field in [
            "provider",
            "model",
            "base_url",
            "api_key",
            "reasoning_effort",
        ] {
            out.insert(
                field.to_owned(),
                Value::String(
                    delegation
                        .get(field)
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                ),
            );
        }
        if let Some(effort) = delegation.get("reasoning_effort")
            && !effort.is_string()
        {
            out.insert("reasoning_effort".to_owned(), effort.clone());
        }
        return out;
    }
    merged
        .get("auxiliary")
        .and_then(Value::as_object)
        .and_then(|auxiliary| auxiliary.get(task))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn configured_rows(rows: &[ProviderOptionRow]) -> Vec<&ProviderOptionRow> {
    rows.iter()
        .filter(|row| {
            row.slug != "moa"
                && !row.models.is_empty()
                && (row.authenticated || row.is_user_defined)
        })
        .collect()
}

enum EffortChoice {
    Keep,
    Set(String),
}

enum TaskChoice<'a> {
    Auto,
    Provider(&'a ProviderOptionRow),
    Custom,
    Back,
}

/// Top-level auxiliary picker; loops until "Back" or EOF.
pub(super) fn run(
    root: &Path,
    rows: &[ProviderOptionRow],
    console: &mut Console<'_>,
) -> Result<()> {
    loop {
        let raw = crate::profiles::read_config(root)?;
        let merged = doc::merged_config_for_profile(root, &raw).unwrap_or(Value::Null);
        console.line("  Auxiliary models \u{2014} side-task routing");
        console.line("  Side tasks (vision, compression, title generation, etc.) default");
        console.line("  to your main chat model.  \"auto\" means \"use my main model\" \u{2014}");
        console.line("  Hermes only falls back to a lightweight backend (OpenRouter,");
        console.line("  Nous Portal) if the main model is unavailable.  Override a");
        console.line("  task below if you want it pinned to a specific provider/model.");
        console.blank();

        let tasks = menu_tasks();
        let name_width = tasks
            .iter()
            .map(|(_, name, _)| name.chars().count())
            .max()
            .unwrap_or(0)
            + 2;
        let desc_width = tasks
            .iter()
            .map(|(_, _, desc)| desc.chars().count() + 2)
            .max()
            .unwrap_or(0)
            + 4;
        let mut entries: Vec<(&str, String)> = Vec::new();
        for (key, name, desc) in &tasks {
            let current = format_aux_current(&Value::Object(task_config(&merged, key)));
            let description = format!("({desc})");
            entries.push((
                *key,
                format!("{name:<name_width$}{description:<desc_width$}{current}"),
            ));
        }
        entries.push(("__reset__", "Reset all to auto".to_owned()));
        entries.push(("__back__", "Back".to_owned()));
        let labels: Vec<String> = entries.iter().map(|(_, label)| label.clone()).collect();
        let Some(index) = console.choose("Select provider:", &labels, 0) else {
            return Ok(());
        };
        match entries[index].0 {
            "__back__" => return Ok(()),
            "__reset__" => {
                let count = reset_all_to_auto(root)?;
                if count == 0 {
                    console.line("All auxiliary tasks were already set to auto.");
                } else {
                    console.line(format!("Reset {count} auxiliary task(s) to auto."));
                }
                console.blank();
            }
            task => select_for_task(root, task, rows, console)?,
        }
    }
}

fn select_for_task(
    root: &Path,
    task: &str,
    rows: &[ProviderOptionRow],
    console: &mut Console<'_>,
) -> Result<()> {
    let raw = crate::profiles::read_config(root)?;
    let merged = doc::merged_config_for_profile(root, &raw).unwrap_or(Value::Null);
    let task_cfg = task_config(&merged, task);
    let display_name = task_display_name(task);
    let text = |key: &str| {
        task_cfg
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned()
    };
    let current_base_url = text("base_url");
    let current_provider = {
        let provider = text("provider");
        if provider.is_empty() {
            "auto".to_owned()
        } else {
            provider
        }
    };
    let current_model = text("model");
    let configured = configured_rows(rows);

    console.blank();
    console.line(format!(
        "  Configure {display_name} \u{2014} current: {}",
        format_aux_current(&Value::Object(task_cfg.clone()))
    ));
    console.blank();

    let mut entries: Vec<(TaskChoice<'_>, String)> = Vec::new();
    let auto_marker = if current_provider == "auto" && current_base_url.is_empty() {
        "  \u{2190} current"
    } else {
        ""
    };
    let auto_label = if task == DELEGATION_KEY {
        format!("auto (inherit main agent){auto_marker}")
    } else {
        format!("auto (recommended){auto_marker}")
    };
    entries.push((TaskChoice::Auto, auto_label));
    for row in configured {
        let label = if row.label.trim().is_empty() {
            row.slug.as_str()
        } else {
            row.label.as_str()
        };
        let model_hint = format!(" \u{2014} {} models", row.models.len());
        let marker = if current_base_url.is_empty()
            && current_provider != "auto"
            && row.slug.eq_ignore_ascii_case(&current_provider)
        {
            "  \u{2190} current"
        } else {
            ""
        };
        entries.push((
            TaskChoice::Provider(row),
            format!("{label}{model_hint}{marker}"),
        ));
    }
    let custom_marker = if !current_base_url.is_empty() {
        "  \u{2190} current"
    } else {
        ""
    };
    entries.push((
        TaskChoice::Custom,
        format!("Custom endpoint (direct URL){custom_marker}"),
    ));
    entries.push((TaskChoice::Back, "Back".to_owned()));
    let labels: Vec<String> = entries.iter().map(|(_, label)| label.clone()).collect();
    let Some(index) = console.choose("Select provider:", &labels, 0) else {
        return Ok(());
    };
    match &entries[index].0 {
        TaskChoice::Back => Ok(()),
        TaskChoice::Auto => {
            save_aux_choice(root, task, "auto", "", "", "", Some(""))?;
            console.line(format!("{display_name}: reset to auto."));
            Ok(())
        }
        TaskChoice::Custom => custom_flow(
            root,
            task,
            display_name,
            &task_cfg,
            &current_base_url,
            &current_model,
            console,
        ),
        TaskChoice::Provider(row) => provider_flow(
            root,
            task,
            display_name,
            &merged,
            &task_cfg,
            row,
            &current_model,
            console,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn provider_flow(
    root: &Path,
    task: &str,
    display_name: &str,
    merged: &Value,
    task_cfg: &serde_json::Map<String, Value>,
    row: &ProviderOptionRow,
    current_model: &str,
    console: &mut Console<'_>,
) -> Result<()> {
    let Some(selected) = choose_aux_model(root, merged, row, current_model, console) else {
        console.line("No change.");
        return Ok(());
    };
    let current_effort = effort_word(&Value::Object(task_cfg.clone()));
    let effort = if takes_reasoning(task) {
        prompt_aux_reasoning_effort(console, task, &current_effort)
    } else {
        EffortChoice::Keep
    };
    let reasoning = match &effort {
        EffortChoice::Keep => None,
        EffortChoice::Set(value) => Some(value.as_str()),
    };
    save_aux_choice(root, task, &row.slug, &selected, "", "", reasoning)?;
    let effort_note = match &effort {
        EffortChoice::Set(value) if !value.is_empty() => format!(" \u{b7} reasoning {value}"),
        _ => String::new(),
    };
    if selected.is_empty() {
        console.line(format!(
            "{display_name}: {} (provider default model){effort_note}",
            row.slug
        ));
    } else {
        console.line(format!(
            "{display_name}: {} \u{b7} {selected}{effort_note}",
            row.slug
        ));
    }
    Ok(())
}

fn choose_aux_model(
    root: &Path,
    merged: &Value,
    row: &ProviderOptionRow,
    current_model: &str,
    console: &mut Console<'_>,
) -> Option<String> {
    if row.models.is_empty() {
        console.line(format!("No curated model list for {}.", row.slug));
        console.line("Enter a model slug manually (blank = use provider default):");
        let selected = console.ask("Model: ")?;
        return Some(selected);
    }
    let ordered = picker::picker_order(&row.models, current_model);
    let pricing = pricing_for_models(root, merged, &row.slug, &ordered);
    let menu = picker::render_numbered_menu_with_pricing(
        &ordered,
        current_model,
        "Select default model:",
        Some(&pricing),
    );
    console.print(format_args!("{menu}"));
    loop {
        let prompt = format!("Choice [1-{}] (default: skip): ", ordered.len() + 2);
        let answer = console.ask(&prompt)?;
        match picker::parse_choice(&answer, ordered.len()) {
            PickerChoice::Model(index) => return ordered.get(index).cloned(),
            PickerChoice::Custom => {
                let model = console.ask("Enter model name: ")?;
                if model.is_empty() {
                    return None;
                }
                return Some(model);
            }
            PickerChoice::Skip => return None,
            PickerChoice::Invalid => {
                if answer.trim().parse::<usize>().is_ok() {
                    console.line(format!("Please enter 1-{}", ordered.len() + 2));
                } else {
                    console.line("Please enter a number");
                }
            }
        }
    }
}

fn custom_flow(
    root: &Path,
    task: &str,
    display_name: &str,
    task_cfg: &serde_json::Map<String, Value>,
    current_base_url: &str,
    current_model: &str,
    console: &mut Console<'_>,
) -> Result<()> {
    console.blank();
    console.line(format!("  Custom endpoint for {display_name}"));
    console.line("  Provide an OpenAI-compatible base URL (e.g. http://localhost:11434/v1)");
    console.blank();
    let url_prompt = if current_base_url.is_empty() {
        "Base URL: ".to_owned()
    } else {
        format!("Base URL [{current_base_url}]: ")
    };
    let Some(url_answer) = console.ask(&url_prompt) else {
        return Ok(());
    };
    let url = if url_answer.is_empty() {
        current_base_url.to_owned()
    } else {
        url_answer.trim().to_owned()
    };
    if url.is_empty() {
        console.line("No URL provided. No change.");
        return Ok(());
    }
    let model_prompt = if current_model.is_empty() {
        "Model slug (optional): ".to_owned()
    } else {
        format!("Model slug (optional) [{current_model}]: ")
    };
    let Some(model_answer) = console.ask(&model_prompt) else {
        return Ok(());
    };
    let model = if model_answer.is_empty() {
        current_model.to_owned()
    } else {
        model_answer.trim().to_owned()
    };
    let Some(api_key) = console.ask_secret("API key (optional, blank = use OPENAI_API_KEY): ")
    else {
        return Ok(());
    };
    let current_effort = effort_word(&Value::Object(task_cfg.clone()));
    let effort = if takes_reasoning(task) {
        prompt_aux_reasoning_effort(console, task, &current_effort)
    } else {
        EffortChoice::Keep
    };
    let reasoning = match &effort {
        EffortChoice::Keep => None,
        EffortChoice::Set(value) => Some(value.as_str()),
    };
    save_aux_choice(
        root,
        task,
        "custom",
        &model,
        &url,
        api_key.trim(),
        reasoning,
    )?;
    let effort_note = match &effort {
        EffortChoice::Set(value) if !value.is_empty() => format!(" \u{b7} reasoning {value}"),
        _ => String::new(),
    };
    console.line(format!(
        "{display_name}: custom ({}){}{effort_note}",
        short_url(&url),
        if model.is_empty() {
            String::new()
        } else {
            format!(" \u{b7} {model}")
        }
    ));
    Ok(())
}

fn prompt_aux_reasoning_effort(
    console: &mut Console<'_>,
    task: &str,
    current_effort: &str,
) -> EffortChoice {
    let mut rows: Vec<String> = super::REASONING_LEVELS
        .iter()
        .map(|level| {
            let marker = if *level == current_effort {
                "  \u{2190} currently in use"
            } else {
                ""
            };
            format!("{level}{marker}")
        })
        .collect();
    rows.push("Disable reasoning".to_owned());
    let default_label = if task == DELEGATION_KEY {
        "Inherit parent"
    } else {
        "Provider default"
    };
    rows.push(format!(
        "{default_label}{}",
        if current_effort.is_empty() {
            "  \u{2190} currently in use"
        } else {
            ""
        }
    ));
    rows.push("Skip (keep current)".to_owned());
    console.line("Select reasoning effort:");
    for (index, row) in rows.iter().enumerate() {
        console.line(format!("  {}. {row}", index + 1));
    }
    console.blank();
    let level_count = super::REASONING_LEVELS.len();
    loop {
        let prompt = format!("Choice [1-{}] (default: keep current): ", rows.len());
        let Some(answer) = console.ask(&prompt) else {
            return EffortChoice::Keep;
        };
        if answer.is_empty() {
            return EffortChoice::Keep;
        }
        let index = match answer.parse::<usize>() {
            Ok(number) if (1..=rows.len()).contains(&number) => number - 1,
            Ok(_) => {
                console.line(format!("Please enter 1-{}", rows.len()));
                continue;
            }
            Err(_) => {
                console.line("Please enter a number");
                continue;
            }
        };
        if index < level_count {
            return EffortChoice::Set(super::REASONING_LEVELS[index].to_owned());
        }
        if index == level_count {
            return EffortChoice::Set("none".to_owned());
        }
        if index == level_count + 1 {
            return EffortChoice::Set(String::new());
        }
        return EffortChoice::Keep;
    }
}

fn normalized_provider(provider: &str) -> String {
    let provider = provider.trim().to_ascii_lowercase();
    if provider == "auto" {
        String::new()
    } else {
        provider
    }
}

fn same_base_url_origin(left: &str, right: &str) -> bool {
    fn origin(url: &str) -> Option<(String, String, Option<u16>)> {
        let (scheme, rest) = url.trim().split_once("://")?;
        let (authority, _) = rest.split_once('/').unwrap_or((rest, ""));
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port))
                if port.chars().all(|ch| ch.is_ascii_digit()) && !port.is_empty() =>
            {
                (host, port.parse::<u16>().ok())
            }
            _ => (authority, None),
        };
        Some((scheme.to_ascii_lowercase(), host.to_ascii_lowercase(), port))
    }
    origin(left).is_some_and(|left| origin(right) == Some(left))
}

/// Persist one task's routing fields without touching the primary `model:` section or the
/// block's timeout/other settings. `reasoning_effort`: `Some("")` writes the provider-default
/// empty value, `Some(level)`/`Some("none")` pins it, `None` leaves the key alone.
#[allow(clippy::too_many_arguments)]
pub(super) fn save_aux_choice(
    root: &Path,
    task: &str,
    provider: &str,
    model: &str,
    base_url: &str,
    api_key: &str,
    reasoning_effort: Option<&str>,
) -> Result<()> {
    let source = crate::profiles::read_config(root)?;
    let parsed = doc::parse_document(&source)?;
    let escaped = task.replace('.', "\\.");
    let (prefix, old_provider, old_base_url) = if task == DELEGATION_KEY {
        let block = parsed.get("delegation").and_then(Value::as_object);
        (
            "delegation".to_owned(),
            block
                .and_then(|block| block.get("provider"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            block
                .and_then(|block| block.get("base_url"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        )
    } else {
        let block = parsed
            .get("auxiliary")
            .and_then(Value::as_object)
            .and_then(|auxiliary| auxiliary.get(task))
            .and_then(Value::as_object);
        (
            format!("auxiliary.{escaped}"),
            block
                .and_then(|block| block.get("provider"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            block
                .and_then(|block| block.get("base_url"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        )
    };
    let stored_provider = if task == DELEGATION_KEY && provider == "auto" {
        ""
    } else {
        provider
    };
    let old_route = (
        normalized_provider(&old_provider),
        old_base_url
            .trim()
            .trim_end_matches('/')
            .to_ascii_lowercase(),
    );
    let new_route = (
        normalized_provider(stored_provider),
        base_url.trim().trim_end_matches('/').to_ascii_lowercase(),
    );
    let route_changed = old_route != new_route
        && !(new_route.0 == "custom"
            && same_base_url_origin(&old_route.1, &new_route.1)
            && !new_route.1.is_empty());
    let persisted_api_key = if api_key.trim().is_empty() {
        String::new()
    } else {
        let reference = Value::String(api_key.trim().to_owned());
        if secret_refs::is_env_reference(&reference) {
            api_key.trim().to_owned()
        } else {
            let env_name = secret_refs::aux_api_key_env(task);
            config_cmd::set_env_value(root, &env_name, api_key.trim())?;
            format!("${{{env_name}}}")
        }
    };
    let mut updated = source;
    if route_changed {
        for field in ["key_env", "api_key_env", "api_mode", "api"] {
            let path = format!("{prefix}.{field}");
            if let Some(next) = doc::unset_text(&updated, &path)? {
                updated = next;
            }
        }
    }
    for (field, value) in [
        ("provider", stored_provider),
        ("model", model.trim()),
        ("base_url", base_url.trim()),
        ("api_key", persisted_api_key.as_str()),
    ] {
        let path = format!("{prefix}.{field}");
        updated = doc::set_text(&updated, &path, &Value::String(value.to_owned()), false)
            .with_context(|| format!("write {path}"))?;
    }
    if takes_reasoning(task)
        && let Some(effort) = reasoning_effort
    {
        let path = format!("{prefix}.reasoning_effort");
        updated = doc::set_text(&updated, &path, &Value::String(effort.to_owned()), false)
            .with_context(|| format!("write {path}"))?;
    }
    config_cmd::write_config(root, &updated).context("write auxiliary model config")?;
    Ok(())
}

/// Reset every built-in auxiliary task (plus delegation) to auto/router defaults, preserving
/// timeout, max_concurrent_children and other user-tuned settings (`_reset_aux_to_auto`).
fn reset_all_to_auto(root: &Path) -> Result<usize> {
    let source = crate::profiles::read_config(root)?;
    let parsed = doc::parse_document(&source)?;
    let defaults = doc::defaults();
    let mut updated = source;
    let mut count = 0usize;
    for (task, _, _) in menu_tasks() {
        let (prefix, block, auto_value) = if task == DELEGATION_KEY {
            let Some(block) = parsed.get("delegation").and_then(Value::as_object) else {
                continue;
            };
            ("delegation".to_owned(), block.clone(), "")
        } else {
            let Some(block) = parsed
                .get("auxiliary")
                .and_then(Value::as_object)
                .and_then(|auxiliary| auxiliary.get(task))
                .and_then(Value::as_object)
            else {
                continue;
            };
            (format!("auxiliary.{task}"), block.clone(), "auto")
        };
        let default_for = |field: &str| -> String {
            defaults
                .get("auxiliary")
                .and_then(Value::as_object)
                .and_then(|auxiliary| auxiliary.get(task))
                .and_then(Value::as_object)
                .and_then(|block| block.get(field))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let mut changed = false;
        let provider = block
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if !provider.is_empty() && provider != auto_value {
            let path = format!("{prefix}.provider");
            updated = doc::set_text(
                &updated,
                &path,
                &Value::String(auto_value.to_owned()),
                false,
            )
            .with_context(|| format!("write {path}"))?;
            changed = true;
        }
        for field in ["key_env", "api_key_env", "api_mode"] {
            if block.contains_key(field) {
                let path = format!("{prefix}.{field}");
                if let Some(next) = doc::unset_text(&updated, &path)? {
                    updated = next;
                    changed = true;
                }
            }
        }
        for field in ["model", "base_url", "api_key", "reasoning_effort"] {
            let default = default_for(field);
            let current = block.get(field);
            let needs_reset = match current {
                None => !default.is_empty(),
                Some(value) => value.as_str() != Some(default.as_str()),
            };
            if needs_reset {
                let path = format!("{prefix}.{field}");
                updated = doc::set_text(&updated, &path, &Value::String(default), false)
                    .with_context(|| format!("write {path}"))?;
                changed = true;
            }
        }
        if changed {
            count += 1;
        }
    }
    if count > 0 {
        config_cmd::write_config(root, &updated).context("write auxiliary reset")?;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn current_route_display_matches_upstream_shapes() {
        assert_eq!(format_aux_current(&json!({})), "auto");
        assert_eq!(
            format_aux_current(&json!({"provider": "nous", "model": "Hermes-4.5"})),
            "nous \u{b7} Hermes-4.5"
        );
        assert_eq!(
            format_aux_current(&json!({
                "provider": "custom",
                "base_url": "https://llm.example.com/v1/",
                "model": "m",
                "reasoning_effort": "none"
            })),
            "custom (llm.example.com/v1) \u{b7} m \u{b7} none"
        );
        assert_eq!(
            format_aux_current(&json!({
                "provider": "openai-api",
                "model": "gpt",
                "reasoning_effort": false
            })),
            "openai-api \u{b7} gpt \u{b7} none"
        );
    }

    #[test]
    fn reasoning_prompt_only_for_tasks_that_read_it() {
        assert!(takes_reasoning("delegation"));
        assert!(takes_reasoning("vision"));
        assert!(takes_reasoning("voice_chat"));
        assert!(!takes_reasoning("memory_query_rewrite"));
        assert!(!takes_reasoning("review"));
    }

    #[test]
    fn origin_comparison_ignores_path_and_trailing_slash() {
        assert!(same_base_url_origin(
            "https://llm.example.com/v1",
            "https://llm.example.com/v2"
        ));
        assert!(!same_base_url_origin(
            "https://llm.example.com/v1",
            "http://llm.example.com/v1"
        ));
    }
}
