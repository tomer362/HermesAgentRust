//! Interactive `hermes moa configure [name]` slot picker (`hermes_cli/moa_cmd.py:_cmd_configure`).
//!
//! Offers only configured providers with selectable models (excluding the virtual `moa` provider),
//! loops reference slots until "Done" (the default), then picks the aggregator, preserves extra
//! preset fields, writes through config.yaml and prints the updated preset list.

use std::path::Path;

use anyhow::{Context, Result, bail};
use hermes_config::document as doc;
use hermes_config::model::ModelConfig;
use hermes_providers::picker::{self, ProviderOptionRow};
use serde_json::{Map, Value, json};

use super::{Slot, load, provider_mismatch};
use crate::prompt::Console;

pub(crate) async fn run_with_console(
    root: &Path,
    name: Option<&str>,
    console: &mut Console<'_>,
) -> Result<()> {
    let config = load(root)?;
    let preset_name = name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            let default = config.default_preset.trim();
            (!default.is_empty()).then(|| default.to_owned())
        })
        .unwrap_or_else(|| "default".to_owned());
    let source = crate::profiles::read_config(root)?;
    let raw = doc::parse_document(&source).unwrap_or_else(|_| json!({}));
    let merged = doc::merged_config_for_profile(root, &source).context("parse profile config")?;
    let parsed_config = ModelConfig::parse_for_profile(root, &source).unwrap_or_default();
    let rows = crate::model_cmd::collect_rows(root, &parsed_config, &merged, "", "", false).await?;
    let providers: Vec<ProviderOptionRow> = picker::finalize_rows(rows)
        .into_iter()
        .filter(|row| {
            row.slug != "moa"
                && !row.models.is_empty()
                && (row.authenticated || row.is_user_defined)
        })
        .collect();
    if providers.is_empty() {
        bail!("No configured model providers found. Run `hermes model` first.");
    }

    console.line(format!("Configure MoA preset: {preset_name}"));
    console.line("Pick at least one reference model; choose Done when finished.");
    let existing_refs = raw_preset_object(&raw, &preset_name, &config.default_preset)
        .get("reference_models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let base_preset = config
        .presets
        .get(&preset_name)
        .or_else(|| config.presets.get(&config.default_preset));
    let mut reference_models: Vec<Value> = Vec::new();
    loop {
        let base_slot =
            base_preset.and_then(|preset| preset.reference_models.get(reference_models.len()));
        let Some((provider, model)) = pick_slot(console, &providers, base_slot, "Select provider")?
        else {
            console.line("Cancelled.");
            return Ok(());
        };
        let enabled = existing_refs
            .get(reference_models.len())
            .and_then(|slot| slot.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        reference_models.push(json!({
            "provider": provider,
            "model": model,
            "enabled": enabled,
        }));
        let Some(choice) = choose_moa(
            console,
            "Add another reference model?",
            &["Add another".to_owned(), "Done".to_owned()],
            1,
        )?
        else {
            console.line("Cancelled.");
            return Ok(());
        };
        if choice == 1 {
            break;
        }
    }
    console.line("Configure aggregator model.");
    console.line(
        "The aggregator is the acting model: it runs every tool-loop step, and almost all of the run's cost lands on its provider.",
    );
    let aggregator_base = base_preset.map(|preset| &preset.aggregator);
    let Some((aggregator_provider, aggregator_model)) =
        pick_slot(console, &providers, aggregator_base, "Select provider")?
    else {
        console.line("Cancelled.");
        return Ok(());
    };
    let aggregator = json!({
        "provider": aggregator_provider,
        "model": aggregator_model,
    });

    let mut updated = source.clone();
    let existing_preset = doc::get_path(&raw, "moa.presets")
        .ok()
        .flatten()
        .and_then(Value::as_object)
        .and_then(|presets| presets.get(&preset_name))
        .is_some();
    let escaped_name = preset_name.replace('.', "\\.");
    if existing_preset {
        updated = doc::set_text(
            &updated,
            &format!("moa.presets.{escaped_name}.reference_models"),
            &Value::Array(reference_models),
            false,
        )
        .context("write moa reference_models")?;
        updated = doc::set_text(
            &updated,
            &format!("moa.presets.{escaped_name}.aggregator"),
            &aggregator,
            false,
        )
        .context("write moa aggregator")?;
    } else {
        let mut preset = raw_preset_object(&raw, &preset_name, &config.default_preset);
        preset.insert(
            "reference_models".to_owned(),
            Value::Array(reference_models),
        );
        preset.insert("aggregator".to_owned(), aggregator);
        let preset_value = Value::Object(preset);
        let path = format!("moa.presets.{escaped_name}");
        updated = match doc::set_text(&updated, &path, &preset_value, false) {
            Ok(updated) => updated,
            Err(_) => {
                // `moa.presets` may be an inline flow mapping; rewrite the moa block.
                let mut moa = raw
                    .get("moa")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let mut presets = moa
                    .get("presets")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                presets.insert(preset_name.clone(), preset_value);
                moa.insert("presets".to_owned(), Value::Object(presets));
                doc::set_text(&updated, "moa", &Value::Object(moa), false)
                    .context("write moa preset")?
            }
        };
    }
    let default_preset = if config.default_preset.trim().is_empty() {
        preset_name.clone()
    } else {
        config.default_preset.clone()
    };
    updated = doc::set_text(
        &updated,
        "moa.default_preset",
        &Value::String(default_preset),
        false,
    )
    .context("write moa.default_preset")?;
    crate::config_cmd::write_config(root, &updated).context("write moa config")?;

    let refreshed = load(root)?;
    let aggregator_slot = refreshed
        .presets
        .get(&preset_name)
        .map(|preset| preset.aggregator.clone())
        .unwrap_or_default();
    if let Some(notice) = provider_mismatch(root, &aggregator_slot) {
        console.line(notice);
    }
    console.line(format!("Saved MoA preset: {preset_name}"));
    super::list(root)?;
    Ok(())
}

fn pick_slot(
    console: &mut Console<'_>,
    providers: &[ProviderOptionRow],
    current: Option<&Slot>,
    title: &str,
) -> Result<Option<(String, String)>> {
    let current_provider = current.map(|slot| slot.provider.as_str()).unwrap_or("");
    let provider_default = providers
        .iter()
        .position(|row| row.slug == current_provider)
        .unwrap_or(0);
    let provider_rows: Vec<String> = providers
        .iter()
        .map(|row| {
            let label = if row.label.trim().is_empty() {
                row.slug.as_str()
            } else {
                row.label.as_str()
            };
            format!("{label}  ({})", row.slug)
        })
        .collect();
    let Some(provider_index) = choose_moa(console, title, &provider_rows, provider_default)? else {
        return Ok(None);
    };
    let provider = &providers[provider_index];
    if provider.models.is_empty() {
        bail!("Provider {} has no selectable models", provider.slug);
    }
    let current_model = current.map(|slot| slot.model.as_str()).unwrap_or("");
    let model_default = provider
        .models
        .iter()
        .position(|model| model == current_model)
        .unwrap_or(0);
    let title = format!("Select model for {}", provider.slug);
    let Some(model_index) = choose_moa(console, &title, &provider.models, model_default)? else {
        return Ok(None);
    };
    Ok(Some((
        provider.slug.clone(),
        provider.models[model_index].clone(),
    )))
}

/// Upstream `moa_cmd._prompt_choice` numbered fallback: `N. row` lines, `{title} [default+1]: `
/// prompt, blank/invalid answer returns the default, out-of-range values clamp to the menu.
fn choose_moa(
    console: &mut Console<'_>,
    title: &str,
    rows: &[String],
    default: usize,
) -> Result<Option<usize>> {
    if rows.is_empty() {
        return Ok(None);
    }
    let default = default.min(rows.len() - 1);
    for (index, row) in rows.iter().enumerate() {
        console.line(format!("{}. {row}", index + 1));
    }
    let Some(answer) = console.ask(&format!("{title} [{}]: ", default + 1)) else {
        return Ok(None);
    };
    if answer.is_empty() {
        return Ok(Some(default));
    }
    let Ok(number) = answer.parse::<isize>() else {
        return Ok(Some(default));
    };
    let index = (number - 1).clamp(0, rows.len() as isize - 1) as usize;
    Ok(Some(index))
}

fn raw_preset_object(raw: &Value, preset_name: &str, default_preset: &str) -> Map<String, Value> {
    let moa = raw.get("moa").and_then(Value::as_object);
    if let Some(map) = moa
        .and_then(|moa| moa.get("presets"))
        .and_then(Value::as_object)
    {
        if let Some(obj) = map.get(preset_name).and_then(Value::as_object) {
            return obj.clone();
        }
        if let Some(obj) = map.get(default_preset).and_then(Value::as_object) {
            return obj.clone();
        }
    }
    if let Some(obj) = moa
        && !obj.contains_key("presets")
        && (preset_name == default_preset || preset_name == "default")
        && (obj.contains_key("reference_models") || obj.contains_key("aggregator"))
    {
        let mut clone = obj.clone();
        for key in [
            "default_preset",
            "active_preset",
            "presets",
            "privacy_filter",
            "save_traces",
            "trace_dir",
        ] {
            clone.remove(key);
        }
        return clone;
    }
    doc::get_path(doc::defaults(), "moa.presets.default")
        .ok()
        .flatten()
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}
