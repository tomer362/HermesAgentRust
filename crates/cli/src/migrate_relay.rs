//! `hermes migrate relay` — convert legacy NeMo Relay exporter variables
//! (`HERMES_NEMO_RELAY_ATIF_*` / `ATOF_*`) into a per-profile `relay-plugins.toml`
//! (`hermes_cli/relay_plugin_migrate.py`).
//!
//! The generated document matches Relay's observability component shape (`version = 1`,
//! `kind = "observability"`, `components.config.version = 4`, file sink discriminator
//! `type = "file"`, OpenTelemetry explicitly disabled). Legacy `.env` lines are preserved as
//! comments and `HERMES_NEMO_RELAY_PLUGINS_TOML` points at the generated file.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

pub const RELAY_PLUGINS_TOML_NAME: &str = "relay-plugins.toml";
pub const RELAY_PLUGINS_CONFIG_ENV: &str = "HERMES_NEMO_RELAY_PLUGINS_TOML";

pub const LEGACY_RELAY_EXPORT_ENV_VARS: [&str; 12] = [
    "HERMES_NEMO_RELAY_ATOF_ENABLED",
    "HERMES_NEMO_RELAY_ATOF_OUTPUT_DIRECTORY",
    "HERMES_NEMO_RELAY_ATOF_FILENAME",
    "HERMES_NEMO_RELAY_ATOF_MODE",
    "HERMES_NEMO_RELAY_ATIF_ENABLED",
    "HERMES_NEMO_RELAY_ATIF_OUTPUT_DIRECTORY",
    "HERMES_NEMO_RELAY_ATIF_FILENAME_TEMPLATE",
    "HERMES_NEMO_RELAY_ATIF_AGENT_NAME",
    "HERMES_NEMO_RELAY_ATIF_AGENT_VERSION",
    "HERMES_NEMO_RELAY_ATIF_EXPORT_TIMEOUT_S",
    "HERMES_NEMO_RELAY_ATIF_MODEL_NAME",
    "HERMES_NEMO_RELAY_ATIF_SUBAGENT_EXPORT_MODE",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayMigrationResult {
    pub home: PathBuf,
    pub toml_path: Option<PathBuf>,
    pub migrated_vars: Vec<String>,
    pub skipped_reason: Option<String>,
    pub validation_error: Option<String>,
}

impl RelayMigrationResult {
    pub fn migrated(&self) -> bool {
        self.toml_path.is_some() && self.skipped_reason.is_none() && self.validation_error.is_none()
    }
}

fn truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn env_value<'a>(
    env: &'a std::collections::HashMap<String, String>,
    name: &str,
    default: &'a str,
) -> &'a str {
    env.get(name)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .unwrap_or(default)
}

fn toml_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn env_line_key(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let without_export = trimmed.strip_prefix("export ").unwrap_or(trimmed);
    let (key, _) = without_export.split_once('=')?;
    Some(key.trim())
}

fn quote_env_value(value: &str) -> String {
    if value
        .chars()
        .all(|ch| !ch.is_whitespace() && !matches!(ch, '#' | '"' | '\'' | '=' | '\\'))
    {
        value.to_owned()
    } else {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

fn parse_env_value(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        let mut value = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    value.push(next);
                } else {
                    value.push(ch);
                }
            } else {
                value.push(ch);
            }
        }
        value
    } else if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        raw[1..raw.len() - 1].to_owned()
    } else {
        raw.to_owned()
    }
}

fn read_env_lines(path: &Path) -> Result<(Vec<String>, std::collections::HashMap<String, String>)> {
    let text = fs::read_to_string(path).context("read .env")?;
    let lines: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
    let mut env = std::collections::HashMap::new();
    for line in &lines {
        let Some(key) = env_line_key(line) else {
            continue;
        };
        let trimmed = line.trim_start();
        let without_export = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        let Some((_, raw)) = without_export.split_once('=') else {
            continue;
        };
        let value = parse_env_value(raw.trim());
        env.insert(key.to_owned(), value);
    }
    Ok((lines, env))
}

/// Build the Relay plugins.toml document text from the legacy exporter environment.
pub fn relay_plugin_payload_from_legacy_env(
    env: &std::collections::HashMap<String, String>,
) -> String {
    let mut toml = String::new();
    toml.push_str("version = 1\n\n[[components]]\nkind = \"observability\"\nenabled = true\n\n");
    toml.push_str("[components.config]\nversion = 4\nenable_full_payloads = false\n");

    if truthy(env_value(env, "HERMES_NEMO_RELAY_ATOF_ENABLED", "")) {
        let mode = env_value(env, "HERMES_NEMO_RELAY_ATOF_MODE", "append").to_ascii_lowercase();
        let mode = if mode == "overwrite" {
            "overwrite"
        } else {
            "append"
        };
        toml.push_str(
            "\n[components.config.atof]\nenabled = true\n\n[[components.config.atof.sinks]]\n",
        );
        toml.push_str("type = \"file\"\n");
        if let Some(directory) = env
            .get("HERMES_NEMO_RELAY_ATOF_OUTPUT_DIRECTORY")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            toml.push_str(&format!("output_directory = {}\n", toml_string(directory)));
        }
        toml.push_str(&format!(
            "filename = {}\n",
            toml_string(env_value(
                env,
                "HERMES_NEMO_RELAY_ATOF_FILENAME",
                "hermes-atof.jsonl"
            ))
        ));
        toml.push_str(&format!("mode = {}\n", toml_string(mode)));
    }

    if truthy(env_value(env, "HERMES_NEMO_RELAY_ATIF_ENABLED", "")) {
        toml.push_str("\n[components.config.atif]\nenabled = true\n");
        toml.push_str(&format!(
            "agent_name = {}\n",
            toml_string(env_value(
                env,
                "HERMES_NEMO_RELAY_ATIF_AGENT_NAME",
                "Hermes Agent"
            ))
        ));
        toml.push_str(&format!(
            "model_name = {}\n",
            toml_string(env_value(
                env,
                "HERMES_NEMO_RELAY_ATIF_MODEL_NAME",
                "unknown"
            ))
        ));
        if let Some(directory) = env
            .get("HERMES_NEMO_RELAY_ATIF_OUTPUT_DIRECTORY")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            toml.push_str(&format!("output_directory = {}\n", toml_string(directory)));
        }
        toml.push_str(&format!(
            "filename_template = {}\n",
            toml_string(env_value(
                env,
                "HERMES_NEMO_RELAY_ATIF_FILENAME_TEMPLATE",
                "hermes-atif-{session_id}.json"
            ))
        ));
        if let Some(version) = env
            .get("HERMES_NEMO_RELAY_ATIF_AGENT_VERSION")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            toml.push_str(&format!("agent_version = {}\n", toml_string(version)));
        }
    }

    toml.push_str("\n[components.config.opentelemetry]\nenabled = false\nendpoints = []\n");
    toml.push_str(
        "\n[components.config.policy]\nunknown_component = \"warn\"\nunknown_field = \"warn\"\nunsupported_value = \"error\"\n",
    );
    toml
}

fn write_atomic(path: &Path, bytes: &[u8], preserve_mode: bool) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("stage {}", path.display()))?;
    staged.write_all(bytes)?;
    staged
        .as_file()
        .sync_all()
        .with_context(|| format!("sync {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if preserve_mode {
            fs::metadata(path)
                .map(|metadata| metadata.permissions().mode() & 0o777)
                .unwrap_or(0o644)
        } else {
            0o644
        };
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = preserve_mode;
    staged
        .persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

/// Migrate one profile home's `.env`; a no-op is reported, never an error.
pub fn migrate_profile_relay_env(home: &Path) -> Result<RelayMigrationResult> {
    let mut result = RelayMigrationResult {
        home: home.to_path_buf(),
        toml_path: None,
        migrated_vars: Vec::new(),
        skipped_reason: None,
        validation_error: None,
    };
    let env_path = home.join(".env");
    if !env_path.is_file() {
        result.skipped_reason = Some("no .env".to_owned());
        return Ok(result);
    }
    let (lines, env) = read_env_lines(&env_path)?;
    let legacy: Vec<String> = LEGACY_RELAY_EXPORT_ENV_VARS
        .iter()
        .filter(|name| {
            env.get(**name)
                .is_some_and(|value| !value.trim().is_empty())
        })
        .map(|name| (*name).to_owned())
        .collect();
    if legacy.is_empty() {
        result.skipped_reason = Some("no legacy exporter variables".to_owned());
        return Ok(result);
    }
    if env
        .get(RELAY_PLUGINS_CONFIG_ENV)
        .is_some_and(|value| !value.trim().is_empty())
    {
        result.skipped_reason = Some(format!("{RELAY_PLUGINS_CONFIG_ENV} already set"));
        return Ok(result);
    }
    if !truthy(env_value(&env, "HERMES_NEMO_RELAY_ATIF_ENABLED", ""))
        && !truthy(env_value(&env, "HERMES_NEMO_RELAY_ATOF_ENABLED", ""))
    {
        result.skipped_reason = Some("no exporter enabled by the legacy variables".to_owned());
        return Ok(result);
    }
    let payload = relay_plugin_payload_from_legacy_env(&env);
    let header = format!(
        "# NeMo Relay plugin configuration for Hermes (selected via {RELAY_PLUGINS_CONFIG_ENV} in .env).\n\
         # Generated by `hermes update` from the legacy HERMES_NEMO_RELAY_ATIF_*/ATOF_* variables,\n\
         # which Relay no longer reads. Edit this file to change exporters.\n"
    );
    let toml_path = home.join(RELAY_PLUGINS_TOML_NAME);
    write_atomic(&toml_path, format!("{header}{payload}").as_bytes(), false)?;
    let mut updated = String::new();
    for line in &lines {
        let defines_legacy =
            env_line_key(line).is_some_and(|key| LEGACY_RELAY_EXPORT_ENV_VARS.contains(&key));
        if defines_legacy {
            updated.push_str(&format!(
                "# migrated to {RELAY_PLUGINS_TOML_NAME}: {}\n",
                line.trim_end()
            ));
        } else {
            updated.push_str(line);
        }
    }
    let already_selects = updated
        .lines()
        .any(|line| env_line_key(line) == Some(RELAY_PLUGINS_CONFIG_ENV));
    if !already_selects {
        if !updated.is_empty() && !updated.ends_with('\n') {
            updated.push('\n');
        }
        updated.push_str(&format!(
            "{RELAY_PLUGINS_CONFIG_ENV}={}\n",
            quote_env_value(&toml_path.to_string_lossy())
        ));
    }
    write_atomic(&env_path, updated.as_bytes(), true)?;
    result.toml_path = Some(toml_path);
    result.migrated_vars = legacy;
    Ok(result)
}

/// Default home plus every live named profile under `state_root/profiles`.
pub fn profile_homes(state_root: &Path) -> Vec<PathBuf> {
    let mut homes = vec![state_root.to_path_buf()];
    let profiles = state_root.join("profiles");
    if let Ok(entries) = fs::read_dir(&profiles) {
        let mut names: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_dir()
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| !name.starts_with('.') && !name.starts_with('_'))
                    && hermes_config::profiles::has_profile_identity(path)
            })
            .collect();
        names.sort();
        homes.extend(names);
    }
    homes
}

pub fn migrate_homes(homes: &[PathBuf]) -> Result<Vec<RelayMigrationResult>> {
    let mut results = Vec::with_capacity(homes.len());
    for home in homes {
        results.push(migrate_profile_relay_env(home)?);
    }
    Ok(results)
}

pub fn print_report(results: &[RelayMigrationResult]) {
    let migrated: Vec<&RelayMigrationResult> = results.iter().filter(|r| r.migrated()).collect();
    let failed: Vec<&RelayMigrationResult> = results
        .iter()
        .filter(|r| r.validation_error.is_some())
        .collect();
    if migrated.is_empty() && failed.is_empty() {
        return;
    }
    println!();
    if !migrated.is_empty() {
        println!("\u{26a0}  NeMo Relay exporter configuration migrated");
        println!("   Relay no longer reads the legacy HERMES_NEMO_RELAY_ATIF_*/ATOF_* variables.");
        println!("   Each profile below now has a generated relay-plugins.toml selected by");
        println!(
            "   {RELAY_PLUGINS_CONFIG_ENV} in its .env (legacy lines commented out, not deleted):"
        );
        for result in &migrated {
            let label = if result
                .home
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "profiles")
            {
                result
                    .home
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("profile")
            } else {
                "default"
            };
            let toml = result
                .toml_path
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default();
            println!("     \u{2022} {label}: {toml}");
        }
        println!(
            "   Restart the gateway to apply the migrated exporter settings. Review the file and adjust paths if needed."
        );
    }
    for result in failed {
        println!(
            "   \u{2717} {}: could not migrate Relay exporter vars \u{2014} {}",
            result.home.display(),
            result
                .validation_error
                .as_deref()
                .unwrap_or("unknown error")
        );
    }
}

pub fn run_single(root: &Path) -> Result<()> {
    let results = migrate_homes(std::slice::from_ref(&root.to_path_buf()))?;
    print_report(&results);
    for result in &results {
        if !result.migrated() && result.validation_error.is_none() {
            let reason = result
                .skipped_reason
                .as_deref()
                .unwrap_or("nothing to migrate");
            println!(
                "  {}: nothing to migrate ({reason}).",
                result.home.display()
            );
        }
    }
    ensure!(
        results
            .iter()
            .all(|result| result.validation_error.is_none())
    );
    Ok(())
}

pub fn run_all(state_root: &Path) -> Result<()> {
    let homes = profile_homes(state_root);
    let results = migrate_homes(&homes)?;
    print_report(&results);
    for result in &results {
        if !result.migrated() && result.validation_error.is_none() {
            let reason = result
                .skipped_reason
                .as_deref()
                .unwrap_or("nothing to migrate");
            println!(
                "  {}: nothing to migrate ({reason}).",
                result.home.display()
            );
        }
    }
    ensure!(
        results
            .iter()
            .all(|result| result.validation_error.is_none())
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_env_becomes_toml_selected_from_env_and_is_idempotent() {
        let temporary = tempfile::tempdir().unwrap();
        let home = temporary.path();
        let atof = home.join("telemetry/atof");
        let atif = home.join("telemetry/atif");
        fs::write(
            home.join(".env"),
            format!(
                "OPENAI_API_KEY=sk-test\nHERMES_NEMO_RELAY_ATOF_ENABLED=1\nHERMES_NEMO_RELAY_ATOF_OUTPUT_DIRECTORY={}\nHERMES_NEMO_RELAY_ATOF_FILENAME=hermes-atof.jsonl\nHERMES_NEMO_RELAY_ATOF_MODE=append\nHERMES_NEMO_RELAY_ATIF_ENABLED=1\nHERMES_NEMO_RELAY_ATIF_OUTPUT_DIRECTORY={}\nHERMES_NEMO_RELAY_ATIF_FILENAME_TEMPLATE=trajectory-{{session_id}}.json\nHERMES_NEMO_RELAY_ATIF_SUBAGENT_EXPORT_MODE=all\n",
                atof.display(),
                atif.display()
            ),
        )
        .unwrap();
        let result = migrate_profile_relay_env(home).unwrap();
        assert!(result.migrated(), "{result:?}");
        let toml = fs::read_to_string(home.join(RELAY_PLUGINS_TOML_NAME)).unwrap();
        assert!(toml.contains("type = \"file\""), "{toml}");
        assert!(toml.contains("filename = \"hermes-atof.jsonl\""), "{toml}");
        assert!(
            toml.contains("filename_template = \"trajectory-{session_id}.json\""),
            "{toml}"
        );
        assert!(
            toml.contains("[components.config.opentelemetry]\nenabled = false"),
            "{toml}"
        );
        let env = fs::read_to_string(home.join(".env")).unwrap();
        assert!(env.contains("OPENAI_API_KEY=sk-test"), "{env}");
        assert!(
            env.contains("# migrated to relay-plugins.toml: HERMES_NEMO_RELAY_ATOF_ENABLED=1"),
            "{env}"
        );
        let expected_toml = home.join(RELAY_PLUGINS_TOML_NAME);
        let expected_toml = expected_toml.to_string_lossy().into_owned();
        let (_, parsed_env) = read_env_lines(&home.join(".env")).unwrap();
        assert_eq!(
            parsed_env.get(RELAY_PLUGINS_CONFIG_ENV),
            Some(&expected_toml),
            "{env}"
        );
        let again = migrate_profile_relay_env(home).unwrap();
        assert_eq!(
            again.skipped_reason.as_deref(),
            Some("no legacy exporter variables")
        );
    }

    #[test]
    fn no_legacy_or_disabled_variables_are_skipped() {
        let temporary = tempfile::tempdir().unwrap();
        let home = temporary.path();
        fs::write(home.join(".env"), "OPENAI_API_KEY=x\n").unwrap();
        let result = migrate_profile_relay_env(home).unwrap();
        assert_eq!(
            result.skipped_reason.as_deref(),
            Some("no legacy exporter variables")
        );
        fs::write(home.join(".env"), "HERMES_NEMO_RELAY_ATIF_ENABLED=false\n").unwrap();
        let result = migrate_profile_relay_env(home).unwrap();
        assert_eq!(
            result.skipped_reason.as_deref(),
            Some("no exporter enabled by the legacy variables")
        );
        assert!(!home.join(RELAY_PLUGINS_TOML_NAME).exists());
    }
}
