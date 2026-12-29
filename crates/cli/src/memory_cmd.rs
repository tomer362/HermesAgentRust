//! `hermes memory` — built-in memory status, external-provider selection/setup, off, and reset.
//!
//! Ports the bounded slice of upstream `hermes_cli/main_agent_cmds.py::cmd_memory`,
//! `hermes_cli/memory_setup.py` and `hermes_cli/memory_provider_migration.py`:
//! `status` for MEMORY.md/USER.md settings plus installed external-provider state,
//! `setup [provider]` for provider selection + declared `config_schema.json` prompts,
//! `off` for clearing `memory.provider`, and `reset` for erasing the built-in stores with a
//! confirmation gate. Provider code loading (Python plugins / catalog installs) remains a gap,
//! while metadata discovery, parked/dependency notices, declared dependency check hints,
//! status, migration output and schema/secret persistence are native.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use hermes_config::memory::MemoryConfig;
use hermes_config::memory_provider::{
    InstalledProvider, KIND_BOOL, KIND_JSON, KIND_NUMBER, KIND_SELECT, MemoryProviderConfig,
    ProviderConfigSchema, ProviderField, catalog_install_command, declared_dependency_notice,
    find_installed_provider, installed_providers, is_core_memory_provider, is_provider_parked,
    migration_notice, parked_provider_notice, provider_status, write_env_value,
};
use hermes_config::memory_setup::{
    DefaultMemorySetupRunner, MemorySetupRunner, SetupCommandRequest,
};
use hermes_tools::profile_config::{read_config, set_config_value};
use hermes_tools::profile_store::write_config;
use hermes_tools::{Toolset, cli_default_toolsets};
use serde_json::{Value, json};

const MEMORY_FILE: &str = "MEMORY.md";
const USER_FILE: &str = "USER.md";

fn mark(enabled: bool) -> &'static str {
    if enabled {
        "enabled ✓"
    } else {
        "disabled ✗"
    }
}

fn comma(number: u64) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(character);
    }
    out
}

fn env_is_set(env: &ProfileEnv, key: &str) -> bool {
    env.resolve(key, |name| std::env::var(name).ok())
        .is_some_and(|value| !value.trim().is_empty())
}

/// Show the built-in memory settings and the configured external provider.
pub fn status(root: &Path) -> Result<()> {
    let source = read_config(root)?;
    let config = MemoryConfig::parse(&source).context("parse memory settings")?;
    let provider_config = MemoryProviderConfig::parse(&source);
    let provider_display = provider_config
        .provider
        .clone()
        .unwrap_or_else(|| "(none — built-in only)".to_owned());
    let toolset_enabled = cli_default_toolsets(&source)
        .context("read CLI toolsets")?
        .contains(&Toolset::MEMORY);
    let tool_enabled = toolset_enabled && (config.memory_enabled || config.user_profile_enabled);

    println!("\nMemory status\n{}", "─".repeat(40));
    println!("  Built-in (MEMORY.md / USER.md):");
    println!("    Memory injection:   {}", mark(config.memory_enabled));
    println!(
        "    User profile:       {}",
        mark(config.user_profile_enabled)
    );
    println!("    Memory tool:        {}", mark(tool_enabled));
    println!("  Provider:  {provider_display}");

    if let Some(name) = provider_config.provider.as_deref() {
        let provider_config_values = provider_config.provider_values(name);
        if !provider_config_values.is_empty() {
            println!("\n  {name} config:");
            for (key, value) in provider_config_values {
                let shown = match value {
                    Value::String(text) => text,
                    other => other.to_string(),
                };
                println!("    {key}: {shown}");
            }
        }
        let installed = find_installed_provider(root, name);
        if is_provider_parked(root, name) {
            println!("\n  Plugin:    turned off ✗");
            if let Some(notice) = parked_provider_notice(root, name) {
                println!("  {notice}");
            }
        } else if let Some(installed) = &installed {
            let row = provider_status(root, &provider_config, name);
            println!("\n  Plugin:    installed ✓");
            if let Some(error) = &installed.schema_error {
                println!("  Status:    not available ✗");
                println!("  Config schema error: {error}");
            } else if row.as_ref().is_some_and(|row| row.status == "ready") {
                println!("  Status:    available ✓");
            } else {
                println!("  Status:    not available ✗");
                print_missing_env(root, installed);
                if let Some(notice) = row
                    .as_ref()
                    .and_then(|row| row.notice.clone())
                    .or_else(|| declared_dependency_notice(root, name))
                {
                    println!("  {notice}");
                }
                println!("  Note: systemd/gateway services do not inherit ~/.hermes/.env —");
                println!("        set any variables above in the service environment.");
            }
        } else {
            println!("\n  Plugin:    NOT installed ✗");
            if let Some(notice) = migration_notice(name, false) {
                println!("  {notice}");
            } else if let Some(command) = catalog_install_command(name) {
                println!("  Install it with: {command}");
            } else {
                println!("  Install the '{name}' memory plugin to ~/.hermes/plugins/");
            }
        }
    }

    let providers = installed_providers(root);
    if !providers.is_empty() {
        println!("\n  Installed plugins:");
        for installed in &providers {
            let active = if provider_config.provider.as_deref() == Some(installed.name.as_str()) {
                " ← active"
            } else {
                ""
            };
            let description = if installed.description.is_empty() {
                "local"
            } else {
                installed.description.as_str()
            };
            println!("    • {}  ({description}){active}", installed.name);
        }
    }
    println!();
    Ok(())
}

fn print_missing_env(root: &Path, installed: &InstalledProvider) {
    let env = ProfileEnv::load(root);
    let mut keys = installed.all_env_vars();
    if keys.is_empty() {
        return;
    }
    keys.sort();
    println!("  Missing:");
    for key in keys {
        let is_set = env_is_set(&env, &key);
        let url = installed
            .schema
            .as_ref()
            .and_then(|schema| {
                schema
                    .fields
                    .iter()
                    .find(|field| field.env_key.as_deref() == Some(key.as_str()))
            })
            .map(|field| field.url.as_str())
            .unwrap_or("");
        let mut line = format!("    {} {key}", if is_set { "✓" } else { "✗" });
        if !url.is_empty() && !is_set {
            line.push_str(&format!("  → {url}"));
        }
        println!("{line}");
    }
}

/// Disable the external memory provider; built-in memory stays active.
pub fn off(root: &Path) -> Result<()> {
    set_config_value(root, "memory", "provider", "\"\"")?;
    println!("\n  ✓ Memory provider: built-in only");
    println!("  Saved to config.yaml\n");
    Ok(())
}

/// Erase built-in memory files, after listing them and confirming.
pub fn reset(root: &Path, assume_yes: bool, target: &str) -> Result<()> {
    let memories = root.join("memories");
    let mut wanted: Vec<(&str, &str)> = Vec::new();
    if target == "all" || target == "memory" {
        wanted.push((MEMORY_FILE, "agent notes"));
    }
    if target == "all" || target == "user" {
        wanted.push((USER_FILE, "user profile"));
    }
    let mut existing: Vec<(&str, &str, u64)> = Vec::new();
    for (file, description) in wanted {
        let path = memories.join(file);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_file() => {
                existing.push((file, description, metadata.len()));
            }
            Ok(_) => bail!("memory file {file} is not a regular file"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("inspect memory file"),
        }
    }
    if existing.is_empty() {
        println!(
            "\n  Nothing to reset — no memory files found in {}/memories/\n",
            root.display()
        );
        return Ok(());
    }

    println!("\n  This will permanently erase the following memory files:");
    for (file, description, size) in &existing {
        println!("    ◆ {file} ({description}) — {} bytes", comma(*size));
    }
    if !assume_yes {
        print!("\n  Type 'yes' to confirm: ");
        io::stdout().flush()?;
        let mut answer = String::new();
        if io::stdin().read_line(&mut answer).is_err() {
            println!("\n  Cancelled.\n");
            return Ok(());
        }
        if answer.trim().to_lowercase() != "yes" {
            println!("  Cancelled.\n");
            return Ok(());
        }
    }
    for (file, description, _) in &existing {
        fs::remove_file(memories.join(file)).with_context(|| format!("delete {file}"))?;
        println!("  ✓ Deleted {file} ({description})");
    }
    println!("\n  Memory reset complete. New sessions will start with a blank slate.");
    println!("  Files were in: {}/memories/\n", root.display());
    Ok(())
}

fn save_selection(root: &Path, provider: &str, values: &[(String, Value)]) -> Result<()> {
    let raw = read_config(root)?;
    let mut updated = if provider.is_empty() {
        doc::set_text(
            &raw,
            "memory.provider",
            &Value::String(String::new()),
            false,
        )?
    } else {
        doc::set_text(
            &raw,
            "memory.provider",
            &Value::String(provider.to_owned()),
            false,
        )?
    };
    for (key, value) in values {
        let path = format!("memory.{provider}.{key}");
        if value.is_null() {
            if let Some(next) = doc::unset_text(&updated, &path)? {
                updated = next;
            }
        } else {
            updated = doc::set_text(&updated, &path, value, false)?;
        }
    }
    write_config(root, &updated)
}

fn default_json(kind: &str, raw: &str) -> Result<Value, String> {
    match kind {
        KIND_BOOL => match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(Value::Bool(true)),
            "false" | "0" | "no" | "off" | "" => Ok(Value::Bool(false)),
            _ => Err(format!("invalid boolean value {raw:?}")),
        },
        KIND_NUMBER => {
            if raw.trim().is_empty() {
                return Ok(Value::Null);
            }
            raw.trim()
                .parse::<f64>()
                .map(|value| {
                    if value.fract() == 0.0 {
                        json!(value as i64)
                    } else {
                        json!(value)
                    }
                })
                .map_err(|_| format!("invalid number {raw:?}"))
        }
        KIND_JSON => {
            if raw.trim().is_empty() {
                return Ok(Value::Null);
            }
            serde_json::from_str(raw).map_err(|error| format!("invalid JSON: {error}"))
        }
        _ => Ok(Value::String(raw.to_owned())),
    }
}

fn prompt(label: &str, default: &str) -> Result<String> {
    let suffix = if default.is_empty() {
        String::new()
    } else {
        format!(" [{default}]")
    };
    print!("  {label}{suffix}: ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line).unwrap_or(0);
    let value = line.trim().to_owned();
    Ok(if value.is_empty() {
        default.to_owned()
    } else {
        value
    })
}

type SchemaValues = (Vec<(String, Value)>, Vec<(String, String)>);

fn prompt_schema_fields(
    root: &Path,
    name: &str,
    schema: &ProviderConfigSchema,
    existing: &serde_json::Map<String, Value>,
) -> Result<SchemaValues> {
    println!("\n  Configuring {name}:\n");
    let profile_env = ProfileEnv::load(root);
    let mut values = Vec::new();
    let mut env_writes = Vec::new();
    for field in &schema.fields {
        if field.key.trim().is_empty() {
            continue;
        }
        let current = existing
            .get(&field.key)
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        let label = if field.label.trim().is_empty() {
            field.key.replace('_', " ")
        } else {
            field.label.clone()
        };
        if field.kind == KIND_SELECT && !field.options.is_empty() {
            let choices: Vec<String> = field.options.iter().map(|o| o.value.clone()).collect();
            println!("  {label} options: {}", choices.join(", "));
            let current_choice = if choices.contains(&current) {
                current.clone()
            } else if choices.contains(&field.default) {
                field.default.clone()
            } else {
                choices[0].clone()
            };
            let value = prompt(&label, &current_choice)?;
            let chosen = if choices.contains(&value) {
                value
            } else {
                current_choice
            };
            values.push((field.key.clone(), Value::String(chosen)));
            continue;
        }
        if field.is_secret() {
            let env_key = field
                .env_key
                .clone()
                .filter(|key| !key.is_empty())
                .unwrap_or_else(|| {
                    format!("{}_API_KEY", name.replace('-', "_").to_ascii_uppercase())
                });
            let current_env = env_is_set(&profile_env, &env_key);
            let prompt_label = if current_env {
                format!("{label} (current set, blank to keep)")
            } else {
                if !field.url.is_empty() {
                    println!("  Get yours at {}", field.url);
                }
                label.clone()
            };
            let value = prompt(&prompt_label, "")?;
            if !value.is_empty() {
                env_writes.push((env_key, value));
            }
            continue;
        }
        let default = if current.is_empty() {
            field.default.clone()
        } else {
            current
        };
        let value = prompt(&label, &default)?;
        if value.is_empty() && field.kind != KIND_BOOL {
            continue;
        }
        match default_json(&field.kind, &value) {
            Ok(parsed) if !parsed.is_null() => {
                if let Some(env_key) = field.env_key.as_deref().filter(|key| !key.is_empty()) {
                    env_writes.push((env_key.to_owned(), value.clone()));
                }
                values.push((field.key.clone(), parsed));
            }
            Ok(_) => {}
            Err(error) => {
                println!("  Invalid value for '{}': {error}", field.key);
            }
        }
    }
    Ok((values, env_writes))
}

/// Render declared pip/external dependency guidance for setup (upstream `_install_dependencies`):
/// Python dependency preparation is not executed natively, while declared sidecar checks run
/// through the bounded runner and print their install hint when missing.
fn report_setup_dependencies(installed: &InstalledProvider) {
    let pip_dependencies = installed.pip_dependencies();
    if !pip_dependencies.is_empty() {
        println!(
            "\n  Dependencies declared for {}: {}",
            installed.name,
            pip_dependencies.join(", ")
        );
        println!(
            "  Python dependency preparation is not available in this build; run `hermes pm repair` or install them in the runtime that loads the provider."
        );
    }
    let runner = DefaultMemorySetupRunner;
    for dependency in installed.external_dependencies().into_iter().take(8) {
        let check = dependency.check.trim();
        if check.is_empty() {
            continue;
        }
        let request = SetupCommandRequest {
            command: check.to_owned(),
            shell: false,
            timeout_secs: 5,
        };
        let ok = runner
            .run(&request)
            .map(|output| output.returncode == 0)
            .unwrap_or(false);
        if !ok && !dependency.install.trim().is_empty() {
            let name = if dependency.name.trim().is_empty() {
                "dependency"
            } else {
                dependency.name.trim()
            };
            println!("\n  \u{26a0} '{name}' not found. Install with:");
            println!("    {}", dependency.install.trim());
        }
    }
}

fn activate_provider(root: &Path, installed: &InstalledProvider) -> Result<()> {
    let name = installed.name.as_str();
    report_setup_dependencies(installed);
    let source = read_config(root)?;
    let config = MemoryProviderConfig::parse(&source);
    let existing = config.provider_values(name);
    let (values, env_writes) = if let Some(schema) = &installed.schema {
        prompt_schema_fields(root, name, schema, &existing)?
    } else {
        (Vec::new(), Vec::new())
    };
    save_selection(root, name, &values)?;
    let mut saved_env = 0usize;
    for (key, value) in &env_writes {
        match write_env_value(root, key, value) {
            Ok(()) => saved_env += 1,
            Err(error) => println!("  Skipping {key}: {error:#}"),
        }
    }
    println!("\n  Memory provider: {name}");
    println!("  Activation saved to config.yaml");
    if !values.is_empty() {
        println!("  Provider config saved");
    }
    if saved_env > 0 {
        println!("  API keys saved to .env");
    }
    println!("\n  Start a new session to activate.\n");
    Ok(())
}

fn describe_setup_hint(installed: &InstalledProvider) -> &'static str {
    let Some(schema) = &installed.schema else {
        return "no setup needed";
    };
    let has_secrets = schema.fields.iter().any(ProviderField::is_secret);
    let has_other = schema.fields.iter().any(|field| !field.is_secret());
    match (has_secrets, has_other) {
        (true, true) => "API key / local",
        (true, false) => "requires API key",
        (false, true) => "local",
        (false, false) => "no setup needed",
    }
}

/// `hermes memory setup [provider]` — select and configure an installed provider.
pub fn setup(root: &Path, provider: Option<&str>) -> Result<()> {
    if let Some(requested) = provider {
        if is_core_memory_provider(Some(requested)) {
            save_selection(root, "", &[])?;
            println!("\n  ✓ Memory provider: built-in only");
            println!("  Saved to config.yaml\n");
            return Ok(());
        }
        let name = requested.trim();
        let installed = find_installed_provider(root, name);
        let Some(installed) = installed else {
            println!("\n  Memory provider '{name}' not found.");
            if let Some(command) = catalog_install_command(name) {
                println!(
                    "  It is a catalog plugin that is not installed. Install it with: {command}\n"
                );
            } else {
                println!("  Run 'hermes memory setup' to see available providers.\n");
            }
            return Ok(());
        };
        if let Some(error) = &installed.schema_error {
            println!("\n  Memory provider '{name}' has an invalid config schema: {error}\n");
            return Ok(());
        }
        return activate_provider(root, &installed);
    }

    let providers = installed_providers(root);
    if providers.is_empty() {
        println!("\n  No memory provider plugins detected.");
        println!(
            "  Install one from the plugin catalog (e.g. `hermes plugins install honcho`; \
             `hermes plugins browse` lists them) and try again.\n"
        );
        return Ok(());
    }
    let source = read_config(root)?;
    let config = MemoryProviderConfig::parse(&source);
    let current = config.provider.as_deref().unwrap_or("");
    let mut items: Vec<(String, String)> = providers
        .iter()
        .map(|installed| {
            (
                installed.name.clone(),
                describe_setup_hint(installed).to_owned(),
            )
        })
        .collect();
    items.push((
        "Built-in only".to_owned(),
        "MEMORY.md / USER.md (default)".to_owned(),
    ));
    let default_idx = providers
        .iter()
        .position(|installed| installed.name == current)
        .unwrap_or(items.len() - 1);
    println!("\n  Memory provider setup");
    for (index, (name, hint)) in items.iter().enumerate() {
        let marker = if index == default_idx { "◆" } else { " " };
        println!("    {marker} {}. {name} — {hint}", index + 1);
    }
    print!("  Select provider [{}]: ", default_idx + 1);
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer).unwrap_or(0);
    let chosen = answer
        .trim()
        .parse::<usize>()
        .ok()
        .and_then(|number| number.checked_sub(1))
        .filter(|index| *index < items.len())
        .unwrap_or(default_idx);
    if chosen >= providers.len() {
        save_selection(root, "", &[])?;
        println!("\n  ✓ Memory provider: built-in only");
        println!("  Saved to config.yaml\n");
        return Ok(());
    }
    let installed = &providers[chosen];
    if let Some(error) = &installed.schema_error {
        println!(
            "\n  Memory provider '{}' has an invalid config schema: {error}\n",
            installed.name
        );
        return Ok(());
    }
    activate_provider(root, installed)
}
