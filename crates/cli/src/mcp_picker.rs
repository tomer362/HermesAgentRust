//! Interactive MCP catalog picker (`hermes mcp` / `hermes mcp picker`), mirroring
//! `hermes_cli/mcp_picker.py`: catalog entries plus configured custom servers, their
//! installed/enabled status, and a numbered action menu (install/enable/disable/configure
//! tools/remove/uninstall). Non-interactive runs degrade to the plain catalog table.

use std::io::IsTerminal;
use std::path::Path;

use anyhow::{Context, Result};
use hermes_config::document as doc;
use hermes_tools::mcp::catalog::{catalog_root, list_catalog_in};
use hermes_tools::mcp::manage::entry_enabled;
use hermes_tools::mcp::redact_url;
use serde_json::Value;

use crate::mcp_cmd;
use crate::prompt::Console;

const STATUS_AVAILABLE: &str = "available";
const STATUS_DISABLED: &str = "installed (disabled)";
const STATUS_ENABLED: &str = "enabled";
const STATUS_CUSTOM_ENABLED: &str = "custom \u{2014} enabled";
const STATUS_CUSTOM_DISABLED: &str = "custom \u{2014} disabled";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PickerRow {
    pub name: String,
    pub description: String,
    pub status: &'static str,
    pub catalog: bool,
    pub installed: bool,
    pub enabled: bool,
}

fn configured_servers(root: &Path) -> Result<serde_json::Map<String, Value>> {
    let text = crate::profiles::read_config(root)?;
    let config = doc::parse_document(&text).unwrap_or(Value::Null);
    Ok(doc::get_path(&config, "mcp_servers")?
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default())
}

/// Catalog rows in catalog order followed by configured custom (non-catalog) servers sorted by
/// name. Descriptions for custom servers redact URL credentials.
pub(crate) fn rows(root: &Path) -> Result<Vec<PickerRow>> {
    let entries = catalog_root()
        .map(|catalog| list_catalog_in(&catalog).0)
        .unwrap_or_default();
    let servers = configured_servers(root)?;
    let catalog_names: std::collections::HashSet<&str> =
        entries.iter().map(|entry| entry.name.as_str()).collect();
    let mut rows = Vec::new();
    for entry in &entries {
        let (installed, enabled) = match servers.get(&entry.name) {
            None => (false, false),
            Some(config) => (true, entry_enabled(config)),
        };
        let status = if !installed {
            STATUS_AVAILABLE
        } else if enabled {
            STATUS_ENABLED
        } else {
            STATUS_DISABLED
        };
        rows.push(PickerRow {
            name: entry.name.clone(),
            description: entry.description.clone(),
            status,
            catalog: true,
            installed,
            enabled,
        });
    }
    let mut custom_rows: Vec<(String, Value)> = servers
        .into_iter()
        .filter(|(name, _)| !catalog_names.contains(name.as_str()))
        .collect();
    custom_rows.sort_by(|left, right| left.0.cmp(&right.0));
    for (name, config) in custom_rows {
        let enabled = entry_enabled(&config);
        let raw = config
            .get("url")
            .and_then(Value::as_str)
            .map(redact_url)
            .or_else(|| {
                config
                    .get("command")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "(no transport)".to_owned());
        rows.push(PickerRow {
            name,
            description: raw,
            status: if enabled {
                STATUS_CUSTOM_ENABLED
            } else {
                STATUS_CUSTOM_DISABLED
            },
            catalog: false,
            installed: true,
            enabled,
        });
    }
    Ok(rows)
}

pub(crate) fn render_table(rows: &[PickerRow]) -> String {
    let mut out = String::new();
    out.push('\n');
    if rows.is_empty() {
        out.push_str("  No MCPs in the catalog or configured.\n\n");
        return out;
    }
    out.push_str("  MCP Catalog + configured servers:\n\n");
    out.push_str(&format!("  {:<18} {:<24} Description\n", "Name", "Status"));
    out.push_str(&format!(
        "  {:<18} {:<24} {}\n",
        "-".repeat(18),
        "-".repeat(24),
        "-".repeat(11)
    ));
    for row in rows {
        let description = row.description.replace(['\n', '\r'], " ");
        out.push_str(&format!(
            "  {:<18} {:<24} {}\n",
            row.name, row.status, description
        ));
    }
    out.push('\n');
    out.push_str("  Install: hermes mcp install <name>    Picker: hermes mcp\n\n");
    out
}

fn path_for(name: &str, suffix: Option<&str>) -> String {
    let segment = name.replace('\\', "\\\\").replace('.', "\\.");
    match suffix {
        Some(suffix) => format!("mcp_servers.{segment}.{suffix}"),
        None => format!("mcp_servers.{segment}"),
    }
}

/// Persist `enabled` on one configured server (clearing a legacy `disabled: true` when enabling).
pub(crate) fn set_server_enabled(root: &Path, name: &str, enable: bool) -> Result<()> {
    let text = crate::profiles::read_config(root)?;
    let mut updated = doc::set_text(
        &text,
        &path_for(name, Some("enabled")),
        &Value::Bool(enable),
        false,
    )
    .with_context(|| format!("write enabled for MCP server {name}"))?;
    if enable && let Some(stripped) = doc::unset_text(&updated, &path_for(name, Some("disabled")))?
    {
        updated = stripped;
    }
    crate::config_cmd::write_config(root, &updated)
}

pub(crate) fn remove_server(root: &Path, name: &str) -> Result<bool> {
    let text = crate::profiles::read_config(root)?;
    let Some(updated) = doc::unset_text(&text, &path_for(name, None))? else {
        return Ok(false);
    };
    crate::config_cmd::write_config(root, &updated)?;
    Ok(true)
}

fn toggle(root: &Path, row: &PickerRow, enable: bool) -> Result<()> {
    set_server_enabled(root, &row.name, enable)?;
    println!(
        "  \u{2713} '{}' {}.",
        row.name,
        if enable { "enabled" } else { "disabled" }
    );
    Ok(())
}

fn configure_tools(root: &Path, name: &str) -> Result<()> {
    mcp_cmd::configure(root, name)
}

fn install(root: &Path, name: &str) -> Result<()> {
    let _ = mcp_cmd::install(root, name, &[])?;
    Ok(())
}

fn remove(root: &Path, name: &str) -> Result<()> {
    if remove_server(root, name)? {
        println!("  \u{2713} Removed '{name}'");
    }
    Ok(())
}

fn action_menu(console: &mut Console<'_>, title: &str, actions: &[&str]) -> Option<usize> {
    let rows: Vec<String> = actions.iter().map(|action| (*action).to_owned()).collect();
    let index = console.choose(title, &rows, rows.len().saturating_sub(1))?;
    Some(index)
}

fn handle_row(root: &Path, row: &PickerRow, console: &mut Console<'_>) -> Result<()> {
    if row.catalog && !row.installed {
        return install(root, &row.name);
    }
    if row.catalog && !row.enabled {
        return toggle(root, row, true);
    }
    if !row.catalog {
        let actions = [
            "Configure tools (probe server + re-pick)",
            if row.enabled { "Disable" } else { "Enable" },
            "Remove from config",
            "Cancel",
        ];
        let Some(choice) = action_menu(
            console,
            &format!("Action for '{}' (custom)", row.name),
            &actions,
        ) else {
            return Ok(());
        };
        return match choice {
            0 => configure_tools(root, &row.name),
            1 => toggle(root, row, !row.enabled),
            2 => {
                if console.confirm(
                    &format!("Remove '{}' from mcp_servers? [y/N]: ", row.name),
                    false,
                ) {
                    remove(root, &row.name)
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        };
    }
    let actions = [
        "Configure tools (probe server + re-pick)",
        "Disable (keep config, stop loading on next session)",
        "Uninstall (remove config)",
        "Reinstall (re-prompt for credentials)",
        "Cancel",
    ];
    let Some(choice) = action_menu(console, &format!("Action for '{}'", row.name), &actions) else {
        return Ok(());
    };
    match choice {
        0 => configure_tools(root, &row.name),
        1 => toggle(root, row, false),
        2 => {
            if console.confirm(&format!("Uninstall '{}'? [y/N]: ", row.name), false) {
                remove(root, &row.name)
            } else {
                Ok(())
            }
        }
        3 => install(root, &row.name),
        _ => Ok(()),
    }
}

fn run_with_console(root: &Path, console: &mut Console<'_>) -> Result<()> {
    loop {
        let rows = rows(root)?;
        if rows.is_empty() {
            console.print(format_args!("{}", render_table(&rows)));
            return Ok(());
        }
        console.blank();
        console.line("  MCP Catalog  \u{2014}  select an entry to act on it");
        console.blank();
        let labels: Vec<String> = rows
            .iter()
            .map(|row| {
                let description = row.description.replace(['\n', '\r'], " ");
                format!("{:<18} {:<24} {description}", row.name, row.status)
            })
            .collect();
        let Some(index) = console.choose("MCP Catalog + configured servers:", &labels, 0) else {
            return Ok(());
        };
        let Some(row) = rows.get(index) else {
            return Ok(());
        };
        handle_row(root, row, console)?;
    }
}

/// Production entry point: interactive numbered picker on a terminal, text table otherwise.
pub fn run(root: &Path) -> Result<()> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        print!("{}", render_table(&rows(root)?));
        return Ok(());
    }
    let mut console = Console::stdio();
    run_with_console(root, &mut console)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tempfile::TempDir;

    fn seed(root: &Path, config: &str) {
        std::fs::write(root.join("config.yaml"), config).unwrap();
    }

    #[test]
    fn rows_mark_enabled_disabled_and_custom_and_redact_urls() {
        let temp = TempDir::new().unwrap();
        seed(
            temp.path(),
            "mcp_servers:\n  custom:\n    url: https://user:secret@example.test/mcp?token=hidden\n    enabled: false\n  other:\n    command: demo-server\n",
        );
        let rows = rows(temp.path()).unwrap();
        let custom = rows.iter().find(|row| row.name == "custom").unwrap();
        assert_eq!(custom.status, STATUS_CUSTOM_DISABLED);
        assert!(!custom.catalog && custom.installed && !custom.enabled);
        assert!(!custom.description.contains("secret"), "{custom:?}");
        assert!(!custom.description.contains("hidden"), "{custom:?}");
        let other = rows.iter().find(|row| row.name == "other").unwrap();
        assert_eq!(other.status, STATUS_CUSTOM_ENABLED);
        let table = render_table(&rows);
        assert!(
            table.contains("MCP Catalog + configured servers:"),
            "{table}"
        );
        assert!(table.contains("custom"), "{table}");
        assert!(!table.contains("secret"), "{table}");
    }

    #[test]
    fn set_enabled_and_remove_preserve_comments() {
        let temp = TempDir::new().unwrap();
        seed(
            temp.path(),
            "# keep comment\nmodel:\n  default: x\nmcp_servers:\n  demo:\n    command: demo\n    disabled: true\n",
        );
        set_server_enabled(temp.path(), "demo", true).unwrap();
        let parsed =
            doc::parse_document(&std::fs::read_to_string(temp.path().join("config.yaml")).unwrap())
                .unwrap();
        assert_eq!(
            doc::get_path(&parsed, "mcp_servers.demo.enabled").unwrap(),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            doc::get_path(&parsed, "mcp_servers.demo.disabled").unwrap(),
            None
        );
        let text = std::fs::read_to_string(temp.path().join("config.yaml")).unwrap();
        assert!(text.contains("# keep comment"), "{text}");
        assert!(remove_server(temp.path(), "demo").unwrap());
        let parsed =
            doc::parse_document(&std::fs::read_to_string(temp.path().join("config.yaml")).unwrap())
                .unwrap();
        assert_eq!(doc::get_path(&parsed, "mcp_servers.demo").unwrap(), None);
    }

    #[test]
    fn interactive_picker_enables_selected_custom_server_and_quits() {
        let temp = TempDir::new().unwrap();
        seed(
            temp.path(),
            "mcp_servers:\n  demo:\n    command: demo\n    enabled: false\n",
        );
        let mut output = Vec::new();
        {
            let mut console = Console::from_parts(
                Box::new(Cursor::new(b"1\n2\n".as_slice())),
                Box::new(&mut output),
            );
            // Menu row 1 = demo; row action 2 = Enable; EOF closes the picker.
            run_with_console(temp.path(), &mut console).unwrap();
        }
        let parsed =
            doc::parse_document(&std::fs::read_to_string(temp.path().join("config.yaml")).unwrap())
                .unwrap();
        assert_eq!(
            doc::get_path(&parsed, "mcp_servers.demo.enabled").unwrap(),
            Some(&Value::Bool(true))
        );
    }
}
