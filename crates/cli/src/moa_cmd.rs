//! `hermes moa` — list and delete Mixture-of-Agents presets.
//!
//! Ports the local config slice of upstream `hermes_cli/moa_cmd.py`: named presets with
//! reference models and an aggregator, the default/active preset, and deletion rules. The
//! interactive `configure` picker and `/moa` runtime remain gaps.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use hermes_config::document as doc;
use hermes_tools::profile_config::read_config;
use serde_json::{Value, json};

#[derive(Clone, Debug, Default)]
struct Slot {
    provider: String,
    model: String,
    reasoning_effort: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct Preset {
    reference_models: Vec<Slot>,
    aggregator: Slot,
}

#[derive(Clone, Debug, Default)]
struct MoaConfig {
    default_preset: String,
    active_preset: String,
    presets: BTreeMap<String, Preset>,
}

fn slot(value: &Value) -> Option<Slot> {
    let provider = value.get("provider")?.as_str()?.trim();
    let model = value.get("model")?.as_str()?.trim();
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    Some(Slot {
        provider: provider.to_owned(),
        model: model.to_owned(),
        reasoning_effort: value
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|effort| !effort.is_empty())
            .map(str::to_owned),
    })
}

fn preset(value: &Value) -> Preset {
    let reference_models = value
        .get("reference_models")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(slot).collect::<Vec<_>>())
        .unwrap_or_default();
    let aggregator = value.get("aggregator").and_then(slot).unwrap_or_default();
    Preset {
        reference_models,
        aggregator,
    }
}

fn defaults_preset() -> Preset {
    doc::get_path(doc::defaults(), "moa.presets.default")
        .ok()
        .flatten()
        .map(preset)
        .unwrap_or_default()
}

fn load(root: &Path) -> Result<MoaConfig> {
    let source = read_config(root)?;
    let config = doc::parse_document(&source).unwrap_or_else(|_| json!({}));
    let moa = config.get("moa").cloned().unwrap_or(Value::Null);
    let mut presets = BTreeMap::new();
    if let Some(mapping) = moa.get("presets").and_then(Value::as_object) {
        for (name, value) in mapping {
            let name = name.trim();
            if !name.is_empty() {
                presets.insert(name.to_owned(), preset(value));
            }
        }
    }
    if presets.is_empty() {
        // Legacy flat config becomes the default preset; a missing section gets built-in defaults.
        let fallback = if moa.is_object() && !moa.as_object().unwrap().is_empty() {
            preset(&moa)
        } else {
            defaults_preset()
        };
        presets.insert("default".to_owned(), fallback);
    }
    let default_preset = moa
        .get("default_preset")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| presets.contains_key(*name))
        .map(str::to_owned)
        .unwrap_or_else(|| presets.keys().next().cloned().unwrap_or_default());
    let active_preset = moa
        .get("active_preset")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| presets.contains_key(*name))
        .unwrap_or_default()
        .to_owned();
    Ok(MoaConfig {
        default_preset,
        active_preset,
        presets,
    })
}

fn describe(slot: &Slot) -> String {
    let label = format!("{}:{}", slot.provider, slot.model);
    match &slot.reasoning_effort {
        Some(effort) => format!("{label} [reasoning={effort}]"),
        None => label,
    }
}

fn provider_mismatch(root: &Path, aggregator: &Slot) -> Option<String> {
    let source = read_config(root).ok()?;
    let config = doc::parse_document(&source).ok()?;
    let main_provider = config
        .get("model")
        .and_then(Value::as_object)
        .and_then(|model| model.get("provider"))
        .and_then(Value::as_str)
        .map(|provider| provider.trim().to_lowercase())
        .unwrap_or_default();
    let aggregator_provider = aggregator.provider.trim().to_lowercase();
    if main_provider.is_empty()
        || aggregator_provider.is_empty()
        || matches!(main_provider.as_str(), "moa" | "auto")
        || main_provider == aggregator_provider
    {
        return None;
    }
    Some(format!(
        "Aggregator is on {aggregator_provider}; the whole tool loop will be billed there, not to {main_provider}."
    ))
}

pub fn list(root: &Path) -> Result<()> {
    let config = load(root)?;
    println!("Mixture of Agents presets");
    println!("Default: {}", config.default_preset);
    println!(
        "Active in config: {}",
        if config.active_preset.is_empty() {
            "(off)"
        } else {
            &config.active_preset
        }
    );
    for (name, preset) in &config.presets {
        println!(
            "\n{} {name}",
            if *name == config.default_preset {
                "*"
            } else {
                " "
            }
        );
        println!("  Reference models (advise once per user turn by default):");
        for (index, slot) in preset.reference_models.iter().enumerate() {
            println!("    {}. {}", index + 1, describe(slot));
        }
        println!(
            "  Aggregator: {} (acting model \u{2014} runs every step and carries almost all of the cost)",
            describe(&preset.aggregator)
        );
        if let Some(note) = provider_mismatch(root, &preset.aggregator) {
            println!("    note: {note}");
        }
    }
    Ok(())
}

pub fn delete(root: &Path, name: &str) -> Result<()> {
    let name = name.trim();
    if name.is_empty() {
        bail!("Usage: hermes moa delete <name>");
    }
    let source = read_config(root)?;
    let raw = doc::parse_document(&source)?;
    let moa = doc::get_path(&raw, "moa")
        .ok()
        .flatten()
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // An explicit user preset map is authoritative (upstream `apply_user_moa_presets`); an omitted
    // or empty one is seeded from the built-in defaults, as `normalize_moa_config` does.
    let mut presets = moa
        .get("presets")
        .and_then(Value::as_object)
        .filter(|presets| !presets.is_empty())
        .cloned()
        .or_else(|| {
            doc::get_path(doc::defaults(), "moa.presets")
                .ok()
                .flatten()
                .and_then(Value::as_object)
                .cloned()
        })
        .unwrap_or_default();
    if !presets.contains_key(name) {
        bail!("Unknown MoA preset: {name}");
    }
    if presets.len() <= 1 {
        bail!("Cannot delete the only MoA preset");
    }
    presets.remove(name);
    let mut updated = doc::set_text(
        &source,
        "moa.presets",
        &Value::Object(presets.clone()),
        false,
    )
    .context("write moa.presets")?;
    let default = moa
        .get("default_preset")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| presets.contains_key(*name))
        .map(str::to_owned)
        .unwrap_or_else(|| presets.keys().next().cloned().unwrap_or_default());
    updated = doc::set_text(
        &updated,
        "moa.default_preset",
        &Value::String(default),
        false,
    )
    .context("write moa.default_preset")?;
    let active = moa
        .get("active_preset")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| presets.contains_key(*name))
        .map(str::to_owned)
        .unwrap_or_default();
    updated = doc::set_text(&updated, "moa.active_preset", &Value::String(active), false)
        .context("write moa.active_preset")?;
    let mut temporary = tempfile::NamedTempFile::new_in(root)?;
    std::io::Write::write_all(&mut temporary, updated.as_bytes())?;
    temporary
        .persist(root.join("config.yaml"))
        .context("write config.yaml")?;
    println!("Deleted MoA preset: {name}");
    Ok(())
}
