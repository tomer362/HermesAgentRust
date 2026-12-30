//! Interactive numbered configuration UI for bare `hermes tools`.
//!
//! Mirrors the bounded terminal workflow of upstream `hermes_cli/tools_config.py`: a platform
//! menu, a numbered checklist with save/back, provider/API-key configuration for newly enabled
//! toolsets, provider post-setup hooks and a reconfigure menu. The IO seam is an injectable
//! `BufRead` + `Write` pair so deterministic scripted-terminal tests run without a real TTY;
//! the production path uses stdin/stdout and flushes prompts on the TTY path. See
//! `docs/parity/TOOLS_CONFIG_UI_PARITY.md`.

use std::collections::{BTreeSet, HashSet};
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;

use anyhow::{Context, Result};
use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use hermes_config::toolsets::{
    filter_allowed_toolsets, is_platform_meta_toolset, platform_toolsets_raw,
    toolset_allowed_for_platform,
};
use hermes_tools::mcp::config::matches_filter;
use hermes_tools::mcp::manage as mcp_manage;
use hermes_tools::post_setup::{self, PostSetupContext, ProviderRow};
use hermes_tools::registry::{self, Toolset};
use serde_json::Value;

use crate::profiles::read_config;
use crate::tools_cmd;

/// Production entry point: stdin/stdout with TTY detection.
pub fn run(root: &Path) -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let tty = stdin.is_terminal();
    let mut input = stdin.lock();
    let mut output = stdout.lock();
    run_with_io(root, &mut input, &mut output, tty)
}

/// Run the numbered UI on an existing [`crate::prompt::Console`] (used by `hermes setup tools`
/// so configured stdout/stdin capture and scripted prompts stay on one stream).
pub(crate) fn run_with_console(
    root: &Path,
    console: &mut crate::prompt::Console<'_>,
) -> Result<()> {
    let tty = console.is_tty();
    let (input, output) = console.split();
    run_with_io(root, input, output, tty)
}

/// One configured MCP server's live tool-discovery result.
#[derive(Clone, Debug)]
pub(crate) struct McpServerOutcome {
    pub name: String,
    pub result: Result<Vec<(String, String)>, String>,
}

/// Injectable MCP tool-discovery seam for the interactive tools UI.
pub(crate) trait McpToolProbe {
    fn probe(
        &self,
        root: &Path,
        servers: &[(String, Value)],
    ) -> Result<Vec<McpServerOutcome>, String>;
}

/// Production probe: one bounded connect/list/disconnect per enabled server on a worker thread
/// with its own current-thread Tokio runtime (the UI stays synchronous and deterministic tests
/// never touch the network).
struct LiveMcpToolProbe;

impl McpToolProbe for LiveMcpToolProbe {
    fn probe(
        &self,
        root: &Path,
        servers: &[(String, Value)],
    ) -> Result<Vec<McpServerOutcome>, String> {
        let root = root.to_path_buf();
        let servers = servers.to_vec();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            Ok(runtime.block_on(async move {
                let mut outcomes = Vec::new();
                for (name, entry) in servers {
                    let result = mcp_manage::probe_configured_server(&root, &name, &entry, None)
                        .await
                        .map(|report| {
                            report
                                .tools
                                .into_iter()
                                .map(|tool| (tool.name, tool.description))
                                .collect()
                        });
                    outcomes.push(McpServerOutcome { name, result });
                }
                outcomes
            }))
        })
        .join()
        .map_err(|_| "MCP probe worker panicked".to_owned())?
    }
}

/// Injectable entry point used by tests and hosts with their own terminal streams.
pub(crate) fn run_with_io(
    root: &Path,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
    tty: bool,
) -> Result<()> {
    run_with_io_and_probe(root, input, output, tty, &LiveMcpToolProbe)
}

/// Same as [`run_with_io`] with an injected MCP discovery probe (deterministic unit tests).
pub(crate) fn run_with_io_and_probe(
    root: &Path,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
    tty: bool,
    mcp_probe: &dyn McpToolProbe,
) -> Result<()> {
    let mut ui = ToolsUi::new(input, output, tty, mcp_probe);
    ui.run(root)
}

struct ToolsUi<'a> {
    input: &'a mut dyn BufRead,
    output: &'a mut dyn Write,
    tty: bool,
    mcp_probe: &'a dyn McpToolProbe,
}

enum ChecklistOutcome {
    Saved(BTreeSet<String>),
    Back,
    Quit,
}

impl<'a> ToolsUi<'a> {
    fn new(
        input: &'a mut dyn BufRead,
        output: &'a mut dyn Write,
        tty: bool,
        mcp_probe: &'a dyn McpToolProbe,
    ) -> Self {
        Self {
            input,
            output,
            tty,
            mcp_probe,
        }
    }

    fn say(&mut self, text: &str) -> Result<()> {
        writeln!(self.output, "{text}")?;
        self.output.flush()?;
        Ok(())
    }

    fn prompt(&mut self, prompt: &str) -> Result<Option<String>> {
        write!(self.output, "{prompt}")?;
        self.output.flush()?;
        let mut line = String::new();
        let read = self.input.read_line(&mut line)?;
        if read == 0 {
            if self.tty {
                let _ = writeln!(self.output);
                let _ = self.output.flush();
            }
            return Ok(None);
        }
        Ok(Some(line.trim_end_matches(['\r', '\n']).trim().to_owned()))
    }

    fn run(&mut self, root: &Path) -> Result<()> {
        self.say("")?;
        self.say("\u{2634} Hermes Tool Configuration")?;
        self.say("  Enable or disable tools per platform.")?;
        self.say("  Tools that need API keys will be configured when enabled.")?;
        self.say("  Guide: https://hermes-agent.nousresearch.com/docs/user-guide/features/tools")?;
        self.say("")?;

        loop {
            let raw = read_config(root)?;
            let merged = doc::merged_config_for_profile(root, &raw).unwrap_or(Value::Null);
            let platforms = tools_cmd::known_platforms(&raw)?;
            let has_mcp = has_mcp_servers(&raw);
            let mut choices: Vec<MenuChoice> = platforms
                .iter()
                .cloned()
                .map(MenuChoice::Platform)
                .collect();
            if platforms.len() > 1 {
                choices.push(MenuChoice::Global);
            }
            choices.push(MenuChoice::Reconfigure);
            choices.push(MenuChoice::SharedMetrics);
            if has_mcp {
                choices.push(MenuChoice::McpTools);
            }
            choices.push(MenuChoice::Done);

            let mut rows = Vec::new();
            for platform in &platforms {
                let enabled = tools_cmd::enabled_toolsets(&raw, platform)?;
                let total = checklist_toolsets(platform).len();
                rows.push(format!(
                    "Configure {}  ({}/{total} enabled)",
                    tools_cmd::platform_label(platform),
                    enabled.len()
                ));
            }
            if platforms.len() > 1 {
                rows.push("Configure all platforms (global)".to_owned());
            }
            rows.push("Reconfigure an existing tool's provider or API key".to_owned());
            rows.push(crate::setup_cmd::shared_metrics_label(&merged));
            if has_mcp {
                rows.push("Configure MCP server tools".to_owned());
            }
            rows.push("Done".to_owned());

            self.say("Select an option:")?;
            for (index, row) in rows.iter().enumerate() {
                self.say(&format!("  {}. {row}", index + 1))?;
            }
            let Some(answer) = self.prompt("Selection: ")? else {
                break;
            };
            if answer.is_empty() {
                continue;
            }
            if matches!(answer.to_ascii_lowercase().as_str(), "q" | "quit" | "done") {
                break;
            }
            let Ok(number) = answer.parse::<usize>() else {
                self.say(&format!(
                    "Invalid selection '{answer}'. Enter a number or 'q' to quit."
                ))?;
                continue;
            };
            let Some(choice) = number
                .checked_sub(1)
                .and_then(|index| choices.get(index))
                .cloned()
            else {
                self.say(&format!(
                    "Invalid selection '{number}'. Enter 1-{} or 'q' to quit.",
                    choices.len()
                ))?;
                continue;
            };
            match choice {
                MenuChoice::Platform(platform) => {
                    self.configure_platforms(root, std::slice::from_ref(&platform), false)?;
                }
                MenuChoice::Global => {
                    self.configure_platforms(root, &platforms, true)?;
                }
                MenuChoice::Reconfigure => self.reconfigure_tool(root)?,
                MenuChoice::SharedMetrics => self.configure_shared_metrics(root)?,
                MenuChoice::McpTools => self.configure_mcp_tools(root)?,
                MenuChoice::Done => break,
            }
            self.say("")?;
        }
        self.say("")?;
        self.say(&format!(
            "  Tool configuration saved to {}/config.yaml",
            root.display()
        ))?;
        self.say("  Changes take effect on next 'hermes' or gateway restart.")?;
        self.say("")?;
        Ok(())
    }

    fn configure_platforms(
        &mut self,
        root: &Path,
        platforms: &[String],
        all_platforms: bool,
    ) -> Result<()> {
        let raw = read_config(root)?;
        let mut current: Vec<(String, Vec<String>)> = Vec::new();
        for platform in platforms {
            current.push((
                platform.clone(),
                tools_cmd::enabled_toolsets(&raw, platform)?,
            ));
        }
        let label = if all_platforms {
            "All platforms".to_owned()
        } else {
            tools_cmd::platform_label(&platforms[0])
        };
        let universe = checklist_universe(platforms);
        let mut selected = BTreeSet::new();
        for (_, enabled) in &current {
            for name in enabled {
                if universe.iter().any(|toolset| toolset.name() == name) {
                    selected.insert(name.clone());
                }
            }
        }
        let selected = match self.checklist(&label, &universe, &mut selected)? {
            ChecklistOutcome::Saved(selected) => selected,
            // `q` in the checklist discards this edit and returns to the main menu.
            ChecklistOutcome::Back | ChecklistOutcome::Quit => return Ok(()),
        };

        let mut all_added: BTreeSet<String> = BTreeSet::new();
        let mut any_diff = false;
        let mut per_platform: Vec<(String, Vec<String>, Vec<String>)> = Vec::new();
        for (platform, previous) in &current {
            let selected_for_platform = filter_selected_for_platform(&selected, platform);
            let universe_names: HashSet<&str> = universe
                .iter()
                .filter(|toolset| toolset_allowed_for_platform(toolset.name(), platform))
                .map(|toolset| toolset.name())
                .collect();
            let previous_set: BTreeSet<String> = previous
                .iter()
                .filter(|name| universe_names.contains(name.as_str()))
                .cloned()
                .collect();
            let selected_set: BTreeSet<String> = selected_for_platform
                .iter()
                .filter(|name| universe_names.contains(name.as_str()))
                .cloned()
                .collect();
            let added: Vec<String> = selected_set.difference(&previous_set).cloned().collect();
            let removed: Vec<String> = previous_set.difference(&selected_set).cloned().collect();
            if !added.is_empty() || !removed.is_empty() {
                any_diff = true;
            }
            all_added.extend(added.iter().cloned());
            per_platform.push((platform.clone(), added, removed));
        }
        if !any_diff {
            if all_platforms {
                self.say("  No changes")?;
            } else {
                self.say(&format!("  No changes to {label}"))?;
            }
            return Ok(());
        }

        // Configure newly enabled toolsets once (provider selection, env keys, post-setup hook).
        for name in &all_added {
            self.configure_toolset(root, name)?;
        }

        if all_platforms {
            for (platform, added, removed) in &per_platform {
                if !added.is_empty() || !removed.is_empty() {
                    self.say(&format!("  {}:", tools_cmd::platform_label(platform)))?;
                }
                self.print_diff(added, removed, "    ")?;
                self.save_platform(root, platform, &selected, added)?;
            }
            self.say("  \u{2713} Saved configuration for all platforms")?;
        } else {
            let (platform, added, removed) = &per_platform[0];
            self.print_diff(added, removed, "  ")?;
            self.save_platform(root, platform, &selected, added)?;
            self.say(&format!("  \u{2713} Saved {label} configuration"))?;
        }
        Ok(())
    }

    fn print_diff(&mut self, added: &[String], removed: &[String], indent: &str) -> Result<()> {
        for name in added {
            let label = label_for(name);
            self.say(&format!("{indent}+ {name}{label}"))?;
        }
        for name in removed {
            let label = label_for(name);
            self.say(&format!("{indent}- {name}{label}"))?;
        }
        Ok(())
    }

    fn save_platform(
        &mut self,
        root: &Path,
        platform: &str,
        selected: &BTreeSet<String>,
        added: &[String],
    ) -> Result<()> {
        let raw = read_config(root)?;
        let allowed_universe: HashSet<&str> = registry::TOOLSETS
            .iter()
            .filter(|toolset| toolset_allowed_for_platform(toolset.name(), platform))
            .map(|toolset| toolset.name())
            .collect();
        let preserved: Vec<String> = platform_toolsets_raw(&raw, platform)
            .context("read platform_toolsets")?
            .unwrap_or_default()
            .into_iter()
            .filter(|name| {
                !is_platform_meta_toolset(platform, name)
                    && name != "no_mcp"
                    && !allowed_universe.contains(name.as_str())
                    && toolset_allowed_for_platform(name, platform)
            })
            .collect();
        let selected: Vec<String> = filter_selected_for_platform(selected, platform);
        let mut names: BTreeSet<String> = selected.into_iter().chain(preserved).collect();
        names.retain(|name| toolset_allowed_for_platform(name, platform));
        let list = Value::Array(names.into_iter().map(Value::String).collect());
        let mut updated =
            doc::set_text(&raw, &format!("platform_toolsets.{platform}"), &list, false)
                .context("write platform_toolsets")?;
        updated = tools_cmd::reconcile_disabled_toolsets(&updated, added)?;
        updated = tools_cmd::record_known_builtin_toolsets(&updated, platform)?;
        crate::config_cmd::write_config(root, &updated)?;
        Ok(())
    }

    fn checklist(
        &mut self,
        label: &str,
        universe: &[Toolset],
        selected: &mut BTreeSet<String>,
    ) -> Result<ChecklistOutcome> {
        loop {
            self.say(&format!("Tools for {label}:"))?;
            if universe.is_empty() {
                self.say("  (no configurable toolsets for this platform)")?;
            }
            for (index, toolset) in universe.iter().enumerate() {
                let name = toolset.name();
                let mark = if selected.contains(name) { "x" } else { " " };
                let description = tools_cmd::label(*toolset);
                self.say(&format!(
                    "  {}. [{mark}] {name} \u{2014} {description}",
                    index + 1
                ))?;
            }
            self.say("  s. Save and back")?;
            self.say("  b. Back without saving")?;
            self.say("  q. Quit without saving")?;
            let Some(answer) = self.prompt("Choice (numbers toggle): ")? else {
                return Ok(ChecklistOutcome::Back);
            };
            let lower = answer.to_ascii_lowercase();
            match lower.as_str() {
                "s" | "save" => return Ok(ChecklistOutcome::Saved(selected.clone())),
                "b" | "back" => return Ok(ChecklistOutcome::Back),
                "q" | "quit" => return Ok(ChecklistOutcome::Quit),
                _ => {}
            }
            let Some(indices) = parse_toggle_indices(&answer, universe.len()) else {
                self.say(&format!(
                    "Invalid selection '{answer}'. Enter number(s) 1-{}, 's' to save, or 'b' to go back.",
                    universe.len()
                ))?;
                continue;
            };
            for index in indices {
                let name = universe[index].name().to_owned();
                if selected.contains(&name) {
                    selected.remove(&name);
                    self.say(&format!("  disabled {name}"))?;
                } else {
                    selected.insert(name.clone());
                    self.say(&format!("  enabled {name}"))?;
                }
            }
        }
    }

    fn configure_shared_metrics(&mut self, root: &Path) -> Result<()> {
        let raw = read_config(root)?;
        let merged = doc::merged_config_for_profile(root, &raw).unwrap_or(Value::Null);
        let (enabled, send) = crate::setup_cmd::shared_metrics_state(&merged);
        let sharing = enabled && send;
        for line in crate::setup_cmd::shared_metrics_intro() {
            self.say(line)?;
        }
        self.say("")?;
        let default_str = if sharing { "Y/n" } else { "y/N" };
        let Some(answer) =
            self.prompt(&format!("Send shared metrics to Nous? [{default_str}]: "))?
        else {
            return Ok(());
        };
        let share = match answer.to_lowercase().as_str() {
            "" => sharing,
            "y" | "yes" => true,
            "n" | "no" => false,
            _ => sharing,
        };
        crate::setup_cmd::apply_shared_metrics(root, share)?;
        if share {
            self.say("  \u{2713} Shared metrics sent to Nous once a day.")?;
        } else {
            self.say("  Shared metrics off.")?;
        }
        Ok(())
    }

    fn configure_toolset(&mut self, root: &Path, toolset: &str) -> Result<bool> {
        let Some(category) = post_setup::category(toolset) else {
            return Ok(false);
        };
        self.say("")?;
        self.say(&format!(
            "  --- {} {} ---",
            category.title,
            if category.providers.len() == 1 {
                format!("({})", category.providers[0].name)
            } else {
                "- Choose a provider".to_owned()
            }
        ))?;
        if !category.note.is_empty() {
            self.say(&format!("  {}", category.note))?;
        }
        if category.providers.len() == 1 {
            let provider = &category.providers[0];
            if !provider.tag.is_empty() {
                self.say(&format!("  {}", provider.tag))?;
            }
            self.apply_provider(root, provider)?;
            return Ok(true);
        }
        let env_lookup = |name: &str| std::env::var(name).ok();
        loop {
            self.say("")?;
            for (index, provider) in category.providers.iter().enumerate() {
                let badge = if provider.badge.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", provider.badge)
                };
                let tag = if provider.tag.is_empty() {
                    String::new()
                } else {
                    format!(" \u{2014} {}", provider.tag)
                };
                let configured = if post_setup::provider_active(root, provider) {
                    " [active]"
                } else if !provider.env.is_empty()
                    && post_setup::provider_env_ready(root, provider, &env_lookup)
                {
                    " [configured]"
                } else {
                    ""
                };
                self.say(&format!(
                    "  {}. {}{badge}{tag}{configured}",
                    index + 1,
                    provider.name
                ))?;
            }
            self.say(&format!(
                "  {}. Skip \u{2014} keep defaults / configure later",
                category.providers.len() + 1
            ))?;
            let Some(answer) = self.prompt("  Select provider: ")? else {
                self.say(&format!("  Skipped {}", category.title))?;
                return Ok(false);
            };
            if answer.is_empty()
                || matches!(answer.to_ascii_lowercase().as_str(), "skip" | "s" | "q")
            {
                self.say(&format!("  Skipped {}", category.title))?;
                return Ok(false);
            }
            let Ok(number) = answer.parse::<usize>() else {
                self.say(&format!(
                    "  Invalid selection '{answer}'. Enter 1-{} or Enter to skip.",
                    category.providers.len() + 1
                ))?;
                continue;
            };
            if number == category.providers.len() + 1 {
                self.say(&format!("  Skipped {}", category.title))?;
                return Ok(false);
            }
            let Some(provider) = number
                .checked_sub(1)
                .and_then(|index| category.providers.get(index))
            else {
                self.say(&format!(
                    "  Invalid selection '{number}'. Enter 1-{} or Enter to skip.",
                    category.providers.len() + 1
                ))?;
                continue;
            };
            self.apply_provider(root, provider)?;
            return Ok(true);
        }
    }

    fn apply_provider(&mut self, root: &Path, provider: &ProviderRow) -> Result<bool> {
        let mut raw = read_config(root)?;
        for (path, value) in provider.config {
            raw = doc::set_text(&raw, path, &Value::String((*value).to_owned()), false)
                .with_context(|| format!("write {path}"))?;
        }
        if !provider.config.is_empty() {
            crate::config_cmd::write_config(root, &raw)?;
            for (path, value) in provider.config {
                self.say(&format!("  \u{2713} {path} set to: {value}"))?;
            }
        }
        let mut all_configured = true;
        for prompt in provider.env {
            if post_setup_configured_env(root, prompt.key) {
                self.say(&format!("  {}: already configured", prompt.key))?;
                continue;
            }
            if !prompt.url.is_empty() {
                self.say(&format!("  Get yours at: {}", prompt.url))?;
            }
            let answer = self.prompt(&format!("  {} (Enter to skip): ", prompt.label))?;
            match answer.filter(|value| !value.is_empty()) {
                Some(value) => {
                    crate::config_cmd::set_env_value(root, prompt.key, &value)?;
                    self.say(&format!("  \u{2713} Saved {}", prompt.key))?;
                }
                None => {
                    all_configured = false;
                    self.say("  \u{26a0} Skipped")?;
                }
            }
        }
        let ready = provider
            .env
            .iter()
            .all(|prompt| post_setup_configured_env(root, prompt.key));
        let all_configured = all_configured && ready;
        if let Some(hook) = provider.post_setup
            && all_configured
        {
            let lookup = |name: &str| std::env::var(name).ok();
            let mut ctx = PostSetupContext {
                profile: root,
                env: &lookup,
                out: self.output,
            };
            post_setup::run_post_setup(&mut ctx, hook).map_err(anyhow::Error::msg)?;
        }
        if all_configured {
            self.say(&format!("  \u{2713} {} configured!", provider.name))?;
        }
        Ok(true)
    }

    fn configure_mcp_tools(&mut self, root: &Path) -> Result<()> {
        let mut current_text = read_config(root)?;
        let parsed = doc::parse_document(&current_text)?;
        let Some(servers) = parsed
            .get("mcp_servers")
            .and_then(Value::as_object)
            .filter(|servers| !servers.is_empty())
            .cloned()
        else {
            self.say("  No MCP servers configured.")?;
            return Ok(());
        };
        let enabled: Vec<(String, Value)> = servers
            .iter()
            .filter(|(_, entry)| {
                entry.is_object() && hermes_tools::mcp::manage::entry_enabled(entry)
            })
            .map(|(name, entry)| (name.clone(), entry.clone()))
            .collect();
        if enabled.is_empty() {
            self.say("  All MCP servers are disabled.")?;
            return Ok(());
        }
        self.say("")?;
        self.say("  Discovering tools from MCP servers...")?;
        let names: Vec<&str> = enabled.iter().map(|(name, _)| name.as_str()).collect();
        self.say(&format!(
            "  Connecting to {} server(s): {}",
            enabled.len(),
            names.join(", ")
        ))?;
        let outcomes = match self.mcp_probe.probe(root, &enabled) {
            Ok(outcomes) => outcomes,
            Err(error) => {
                let error = hermes_tools::redact::redact_sensitive_text(&error, true);
                self.say(&format!("  Failed to probe MCP servers: {error}"))?;
                return Ok(());
            }
        };
        let connected = outcomes
            .iter()
            .filter(|outcome| outcome.result.is_ok())
            .count();
        for outcome in &outcomes {
            if let Err(error) = &outcome.result {
                self.say(&format!(
                    "  \u{26a0} Could not connect to '{}'",
                    outcome.name
                ))?;
                if !error.trim().is_empty() {
                    let error = hermes_tools::redact::redact_sensitive_text(error, true);
                    self.say(&format!("    \u{2192} {error}"))?;
                }
            }
        }
        if connected == 0 {
            self.say("  \u{26a0} Could not discover tools from any MCP server.")?;
            self.say("    \u{2192} Check that server commands/URLs are correct and dependencies are installed.")?;
            return Ok(());
        }
        let total_tools: usize = outcomes
            .iter()
            .filter_map(|outcome| outcome.result.as_ref().ok())
            .map(Vec::len)
            .sum();
        self.say(&format!(
            "  Found {total_tools} tool(s) across {connected} server(s)"
        ))?;
        self.say("")?;

        let mut any_changes = false;
        let mut quit = false;
        for outcome in &outcomes {
            let Ok(tools) = &outcome.result else {
                continue;
            };
            if tools.is_empty() {
                self.say(&format!("  {}: no tools found", outcome.name))?;
                continue;
            }
            let entry = servers.get(&outcome.name).cloned().unwrap_or(Value::Null);
            let (include, exclude) = mcp_tool_filter(entry.get("tools"));
            let tool_names: Vec<String> = tools.iter().map(|(name, _)| name.clone()).collect();
            let pre_selected = preselected_mcp_tools(&tool_names, include.as_deref(), &exclude);
            let labels: Vec<String> = tools
                .iter()
                .map(|(name, description)| {
                    let short: String = description.trim().chars().take(70).collect();
                    let short = if description.trim().chars().count() > 70 {
                        format!("{short}...")
                    } else {
                        short
                    };
                    if short.is_empty() {
                        name.clone()
                    } else {
                        format!("{name}  ({short})")
                    }
                })
                .collect();
            let mut chosen = pre_selected.clone();
            let mut save = false;
            loop {
                self.say(&format!(
                    "MCP Server: {}  ({} tools)",
                    outcome.name,
                    tools.len()
                ))?;
                for (index, label) in labels.iter().enumerate() {
                    let mark = if chosen.contains(&index) { "x" } else { " " };
                    self.say(&format!("  {}. [{mark}] {label}", index + 1))?;
                }
                self.say("  s. Save")?;
                self.say("  b. Keep current (no changes)")?;
                let Some(answer) = self.prompt("Choice (numbers toggle, 's' to save): ")? else {
                    break;
                };
                match answer.to_ascii_lowercase().as_str() {
                    "" | "b" | "back" => break,
                    "s" | "save" => {
                        save = true;
                        break;
                    }
                    "q" | "quit" => {
                        quit = true;
                        break;
                    }
                    _ => {}
                }
                let Some(indices) = parse_toggle_indices(&answer, tool_names.len()) else {
                    self.say(&format!(
                        "Invalid selection '{answer}'. Enter number(s) 1-{}, 's' to save, or Enter to keep current.",
                        tool_names.len()
                    ))?;
                    continue;
                };
                for index in indices {
                    if chosen.contains(&index) {
                        chosen.remove(&index);
                        self.say(&format!("  disabled {}", tool_names[index]))?;
                    } else {
                        chosen.insert(index);
                        self.say(&format!("  enabled {}", tool_names[index]))?;
                    }
                }
            }
            if quit {
                break;
            }
            if !save || chosen == pre_selected {
                self.say(&format!("  {}: no changes", outcome.name))?;
                continue;
            }
            let (updated, warning) = apply_mcp_checklist_text(
                &current_text,
                &outcome.name,
                &tool_names,
                &chosen,
                include.as_deref(),
                &exclude,
            )?;
            if let Some(warning) = warning {
                self.say(&warning)?;
            }
            current_text = updated;
            any_changes = true;
            self.say(&format!(
                "  {}: {} enabled, {} disabled",
                outcome.name,
                chosen.len(),
                tools.len() - chosen.len()
            ))?;
        }
        if any_changes {
            crate::config_cmd::write_config(root, &current_text)?;
            self.say("")?;
            self.say("  \u{2713} MCP tool configuration saved")?;
        } else {
            self.say("  No changes to MCP tools")?;
        }
        Ok(())
    }

    fn reconfigure_tool(&mut self, root: &Path) -> Result<()> {
        let raw = read_config(root)?;
        let platforms = tools_cmd::known_platforms(&raw)?;
        let mut enabled_anywhere: HashSet<String> = HashSet::new();
        for platform in &platforms {
            for name in tools_cmd::enabled_toolsets(&raw, platform)? {
                enabled_anywhere.insert(name);
            }
        }
        let candidates: Vec<Toolset> = registry::TOOLSETS
            .iter()
            .copied()
            .filter(|toolset| {
                post_setup::category(toolset.name()).is_some()
                    && enabled_anywhere.contains(toolset.name())
            })
            .collect();
        if candidates.is_empty() {
            self.say("  No configured tools to reconfigure.")?;
            return Ok(());
        }
        self.say("  Which tool would you like to reconfigure?")?;
        for (index, toolset) in candidates.iter().enumerate() {
            self.say(&format!(
                "    {}. {} \u{2014} {}",
                index + 1,
                toolset.name(),
                tools_cmd::label(*toolset)
            ))?;
        }
        self.say(&format!("    {}. Cancel", candidates.len() + 1))?;
        let Some(answer) = self.prompt("  Selection: ")? else {
            return Ok(());
        };
        let Ok(number) = answer.parse::<usize>() else {
            if !answer.is_empty() {
                self.say(&format!("Invalid selection '{answer}'."))?;
            }
            return Ok(());
        };
        let Some(toolset) = number
            .checked_sub(1)
            .and_then(|index| candidates.get(index))
        else {
            return Ok(());
        };
        self.configure_toolset(root, toolset.name())?;
        Ok(())
    }
}

#[derive(Clone)]
enum MenuChoice {
    Platform(String),
    Global,
    Reconfigure,
    SharedMetrics,
    McpTools,
    Done,
}

fn has_mcp_servers(raw: &str) -> bool {
    doc::parse_document(raw)
        .ok()
        .and_then(|config| {
            config
                .get("mcp_servers")
                .and_then(Value::as_object)
                .cloned()
        })
        .is_some_and(|servers| !servers.is_empty())
}

fn checklist_toolsets(platform: &str) -> Vec<Toolset> {
    tools_cmd::checklist_toolsets(platform)
}

fn checklist_universe(platforms: &[String]) -> Vec<Toolset> {
    registry::TOOLSETS
        .iter()
        .copied()
        .filter(|toolset| {
            platforms
                .iter()
                .any(|platform| toolset_allowed_for_platform(toolset.name(), platform))
        })
        .collect()
}

fn filter_selected_for_platform(selected: &BTreeSet<String>, platform: &str) -> Vec<String> {
    let allowed: HashSet<&str> = registry::TOOLSETS
        .iter()
        .filter(|toolset| toolset_allowed_for_platform(toolset.name(), platform))
        .map(|toolset| toolset.name())
        .collect();
    let names: Vec<String> = selected
        .iter()
        .filter(|name| allowed.contains(name.as_str()))
        .cloned()
        .collect();
    filter_allowed_toolsets(names, platform)
}

fn label_for(name: &str) -> String {
    match Toolset::from_name(name) {
        Some(toolset) => {
            let description = tools_cmd::label(toolset);
            if description.is_empty() {
                String::new()
            } else {
                format!(" \u{2014} {description}")
            }
        }
        None => String::new(),
    }
}

fn mcp_tool_filter(tools: Option<&Value>) -> (Option<Vec<String>>, Vec<String>) {
    let Some(tools) = tools.and_then(Value::as_object) else {
        return (None, Vec::new());
    };
    let include = tools.get("include").and_then(Value::as_array).map(|items| {
        items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    });
    let exclude = tools
        .get("exclude")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    (include, exclude)
}

fn preselected_mcp_tools(
    tool_names: &[String],
    include: Option<&[String]>,
    exclude: &[String],
) -> BTreeSet<usize> {
    if let Some(include) = include {
        return tool_names
            .iter()
            .enumerate()
            .filter(|(_, name)| matches_filter(name, include))
            .map(|(index, _)| index)
            .collect();
    }
    if !exclude.is_empty() {
        return tool_names
            .iter()
            .enumerate()
            .filter(|(_, name)| !matches_filter(name, exclude))
            .map(|(index, _)| index)
            .collect();
    }
    (0..tool_names.len()).collect()
}

fn mcp_config_path(server: &str, leaf: Option<&str>) -> String {
    let segment = server.replace('\\', "\\\\").replace('.', "\\.");
    match leaf {
        Some(leaf) => format!("mcp_servers.{segment}.tools.{leaf}"),
        None => format!("mcp_servers.{segment}.tools"),
    }
}

fn python_string_list(items: &[String]) -> String {
    format!(
        "[{}]",
        items
            .iter()
            .map(|item| format!("'{item}'"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Write one MCP server checklist result back as `tools.include` / `tools.exclude`
/// (`_apply_mcp_checklist`): all-enabled clears filters, exclude-mode keeps globs and updates
/// literals, include-mode stores the checked tool names in tool order. Returns the updated
/// config text and an optional glob-shadow warning.
fn apply_mcp_checklist_text(
    text: &str,
    server: &str,
    tool_names: &[String],
    chosen: &BTreeSet<usize>,
    include: Option<&[String]>,
    exclude: &[String],
) -> Result<(String, Option<String>)> {
    let mut updated = text.to_owned();
    let unset = |text: &str, leaf: &str| -> Result<String> {
        Ok(doc::unset_text(text, &mcp_config_path(server, Some(leaf)))?
            .unwrap_or_else(|| text.to_owned()))
    };
    let exclude_mode = !exclude.is_empty() && include.is_none();
    if chosen.len() == tool_names.len() && !exclude_mode {
        updated = unset(&updated, "exclude")?;
        updated = unset(&updated, "include")?;
        return Ok((updated, None));
    }
    if exclude_mode {
        let globs: Vec<String> = exclude
            .iter()
            .filter(|pattern| pattern.contains(['*', '?', '[']))
            .cloned()
            .collect();
        let old_literals: BTreeSet<String> = exclude
            .iter()
            .filter(|pattern| !pattern.contains(['*', '?', '[']))
            .cloned()
            .collect();
        let checked: BTreeSet<String> = chosen
            .iter()
            .filter_map(|index| tool_names.get(*index).cloned())
            .collect();
        let unchecked: Vec<String> = (0..tool_names.len())
            .filter(|index| !chosen.contains(index))
            .filter_map(|index| tool_names.get(index).cloned())
            .collect();
        let mut new_literals: BTreeSet<String> =
            old_literals.difference(&checked).cloned().collect();
        for name in &unchecked {
            if !matches_filter(name, exclude) {
                new_literals.insert(name.clone());
            }
        }
        let glob_shadowed: Vec<String> = checked
            .iter()
            .filter(|name| !globs.is_empty() && matches_filter(name, &globs))
            .cloned()
            .collect();
        let warning = (!glob_shadowed.is_empty()).then(|| {
            format!(
                "  {server}: {} re-enabled tool(s) still match glob exclude pattern(s) {} and stay excluded \u{2014} edit mcp_servers.{server}.tools.exclude in config.yaml to enable them.",
                glob_shadowed.len(),
                python_string_list(&globs)
            )
        });
        let mut new_exclude = globs;
        new_exclude.extend(new_literals);
        updated = unset(&updated, "include")?;
        if new_exclude.is_empty() {
            updated = unset(&updated, "exclude")?;
        } else {
            updated = doc::set_text(
                &updated,
                &mcp_config_path(server, Some("exclude")),
                &Value::Array(new_exclude.into_iter().map(Value::String).collect()),
                false,
            )?;
        }
        return Ok((updated, warning));
    }
    let chosen_names: Vec<String> = chosen
        .iter()
        .filter_map(|index| tool_names.get(*index).cloned())
        .collect();
    updated = doc::set_text(
        &updated,
        &mcp_config_path(server, Some("include")),
        &Value::Array(chosen_names.into_iter().map(Value::String).collect()),
        false,
    )?;
    updated = unset(&updated, "exclude")?;
    Ok((updated, None))
}

fn parse_toggle_indices(input: &str, len: usize) -> Option<Vec<usize>> {
    let tokens: Vec<&str> = input
        .split(|character: char| character == ',' || character.is_whitespace())
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.is_empty() {
        return None;
    }
    let mut indices = Vec::new();
    for token in tokens {
        let number = token.parse::<usize>().ok()?;
        if number == 0 || number > len {
            return None;
        }
        indices.push(number - 1);
    }
    Some(indices)
}

fn post_setup_configured_env(root: &Path, key: &str) -> bool {
    ProfileEnv::load(root)
        .resolve(key, |name| std::env::var(name).ok())
        .is_some_and(|value| !value.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    use tempfile::TempDir;

    /// A deterministic in-memory pseudo-terminal: scripted input lines, captured output and a
    /// TTY flag, driving the same `run_with_io` seam the process entry point uses.
    struct ScriptedTerminal {
        input: Cursor<Vec<u8>>,
        output: Vec<u8>,
        tty: bool,
    }

    impl ScriptedTerminal {
        fn new(lines: &str, tty: bool) -> Self {
            Self {
                input: Cursor::new(lines.as_bytes().to_vec()),
                output: Vec::new(),
                tty,
            }
        }

        fn output(&self) -> String {
            String::from_utf8(self.output.clone()).unwrap()
        }
    }

    fn run_ui(root: &Path, lines: &str, tty: bool) -> String {
        let mut terminal = ScriptedTerminal::new(lines, tty);
        run_with_io(
            root,
            &mut terminal.input,
            &mut terminal.output,
            terminal.tty,
        )
        .unwrap();
        terminal.output()
    }

    fn fixture(text: &str) -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("config.yaml"), text).unwrap();
        (dir, root)
    }

    #[test]
    fn numbered_toggle_save_updates_platform_config_and_keeps_comments() {
        let (_dir, root) = fixture("# keep comment\nmodel:\n  default: x\n");
        // 1 = Configure CLI, toggle file (registry item 3), save, 5 = Done.
        let output = run_ui(&root, "1\n3\ns\n5\n", true);
        assert!(output.contains("Tools for CLI"), "{output}");
        assert!(output.contains("[x] file"), "{output}");
        assert!(output.contains("+ file"), "{output}");
        assert!(output.contains("Saved CLI configuration"), "{output}");
        let text = std::fs::read_to_string(root.join("config.yaml")).unwrap();
        assert!(text.contains("# keep comment"), "{text}");
        assert!(text.contains("platform_toolsets:"), "{text}");
        assert!(text.contains("file"), "{text}");
        assert!(text.contains("todo"), "{text}");
    }

    #[test]
    fn back_and_eof_leave_the_config_untouched() {
        let (_dir, root) = fixture("# original\nmodel:\n  default: x\n");
        let before = std::fs::read_to_string(root.join("config.yaml")).unwrap();
        // Toggle file, then back without saving, then quit at the menu.
        let output = run_ui(&root, "1\n3\nb\nq\n", false);
        assert!(output.contains("enabled file"), "{output}");
        assert_eq!(
            std::fs::read_to_string(root.join("config.yaml")).unwrap(),
            before
        );
        // Immediate EOF is a clean no-op (non-TTY and TTY paths).
        let _ = run_ui(&root, "", false);
        let _ = run_ui(&root, "", true);
        assert_eq!(
            std::fs::read_to_string(root.join("config.yaml")).unwrap(),
            before
        );
    }

    #[test]
    fn saving_no_changes_reports_no_changes() {
        let (_dir, root) = fixture("model:\n  default: x\n");
        let output = run_ui(&root, "1\ns\nq\n", false);
        assert!(output.contains("No changes to CLI"), "{output}");
        let text = std::fs::read_to_string(root.join("config.yaml")).unwrap();
        assert!(!text.contains("platform_toolsets"), "{text}");
    }

    #[test]
    fn enabling_a_configurable_toolset_prompts_for_provider_env_and_runs_post_setup() {
        let (_dir, root) = fixture("# keep\nmodel:\n  default: x\n");
        // Configure CLI -> toggle x_search (registry item 25) -> save ->
        // provider 1 (xAI Grok OAuth, runs xai_grok hook) -> Done (5).
        let output = run_ui(&root, "1\n25\ns\n1\n5\n", false);
        assert!(output.contains("X (Twitter) Search"), "{output}");
        assert!(output.contains("xAI Grok OAuth"), "{output}");
        assert!(output.contains("hermes auth add xai-oauth"), "{output}");
        let text = std::fs::read_to_string(root.join("config.yaml")).unwrap();
        assert!(text.contains("# keep"), "{text}");
        assert!(text.contains("x_search"), "{text}");

        // Firecrawl row writes web.backend + FIRECRAWL_API_KEY into .env.
        let (_dir, root) = fixture("model:\n  default: x\n");
        // CLI -> toggle web (item 7) -> save -> provider 2 (Firecrawl) -> key -> Done.
        let output = run_ui(&root, "1\n7\ns\n2\nfirecrawl-secret\n5\n", false);
        assert!(output.contains("Saved FIRECRAWL_API_KEY"), "{output}");
        assert!(output.contains("Firecrawl configured!"), "{output}");
        let config = std::fs::read_to_string(root.join("config.yaml")).unwrap();
        assert!(config.contains("web:"), "{config}");
        assert!(config.contains("backend: firecrawl"), "{config}");
        let env = std::fs::read_to_string(root.join(".env")).unwrap();
        assert!(env.contains("FIRECRAWL_API_KEY=firecrawl-secret"), "{env}");
    }

    #[test]
    fn skipped_provider_prompt_still_saves_the_toolset_selection() {
        let (_dir, root) = fixture("model:\n  default: x\n");
        // Toggle web, save, skip provider (Enter), then Done.
        let output = run_ui(&root, "1\n7\ns\n\n5\n", false);
        assert!(output.contains("Skipped Web Search & Extract"), "{output}");
        let config = std::fs::read_to_string(root.join("config.yaml")).unwrap();
        assert!(config.contains("web"), "{config}");
        assert!(!config.contains("backend: firecrawl"), "{config}");
    }

    #[test]
    fn enabling_a_disabled_toolset_clears_the_global_suppression_entry() {
        let (_dir, root) = fixture(
            "model:\n  default: x\nagent:\n  disabled_toolsets:\n    - file\n    - memory\n",
        );
        // Toggle file (item 3) and save; memory remains disabled.
        let output = run_ui(&root, "1\n3\ns\n5\n", false);
        assert!(output.contains("+ file"), "{output}");
        let config = std::fs::read_to_string(root.join("config.yaml")).unwrap();
        assert!(config.contains("file"), "{config}");
        let parsed = doc::parse_document(&config).unwrap();
        let disabled = doc::get_path(&parsed, "agent.disabled_toolsets").unwrap();
        let expected = Value::Array(vec![Value::String("memory".to_owned())]);
        assert_eq!(disabled, Some(&expected));
    }

    #[test]
    fn global_checklist_applies_to_all_platforms() {
        let (_dir, root) = fixture("model:\n  default: x\n");
        // Menu: 1 CLI, 2 API Server, 3 Global, 4 Reconfigure, 5 Done.
        // Global -> toggle memory (item 6) off? Defaults include memory on both; toggle item 9
        // (vision) on -> save -> provider prompt skip (vision has 2 providers) -> Done.
        let output = run_ui(&root, "3\n9\ns\n\n5\n", false);
        assert!(output.contains("Tools for All platforms"), "{output}");
        assert!(
            output.contains("Saved configuration for all platforms"),
            "{output}"
        );
        let config = std::fs::read_to_string(root.join("config.yaml")).unwrap();
        let parsed = doc::parse_document(&config).unwrap();
        for platform in ["cli", "api_server"] {
            let list = doc::get_path(&parsed, &format!("platform_toolsets.{platform}"))
                .unwrap()
                .unwrap();
            assert!(
                list.as_array()
                    .unwrap()
                    .iter()
                    .any(|name| name.as_str() == Some("vision")),
                "{platform}: {list}"
            );
        }
    }

    #[test]
    fn reconfigure_menu_updates_provider_and_key() {
        let (_dir, root) =
            fixture("model:\n  default: x\nplatform_toolsets:\n  cli: [todo, web]\n");
        // Main: 4 Reconfigure -> first candidate (web) -> provider 2 Firecrawl -> key -> Done (5).
        let output = run_ui(&root, "4\n1\n2\ntavily-secret\n5\n", false);
        assert!(
            output.contains("Which tool would you like to reconfigure?"),
            "{output}"
        );
        let config = std::fs::read_to_string(root.join("config.yaml")).unwrap();
        assert!(config.contains("backend: firecrawl"), "{config}");
        let env = std::fs::read_to_string(root.join(".env")).unwrap();
        assert!(env.contains("FIRECRAWL_API_KEY=tavily-secret"), "{env}");
    }

    #[test]
    fn single_provider_toolset_runs_hook_without_a_provider_prompt() {
        let (_dir, root) = fixture("model:\n  default: x\n");
        // Toggle computer_use (registry item 22), save; single cua-driver row runs hook.
        let output = run_ui(&root, "1\n22\ns\n5\n", true);
        assert!(output.contains("Computer Use"), "{output}");
        assert!(output.contains("post-setup"), "{output}");
        assert!(
            output.contains("cua-driver") || output.contains("cua_driver"),
            "{output}"
        );
    }

    #[test]
    fn speech_picker_offers_mistral_and_writes_provider_and_env() {
        let (_dir, root) = fixture("model:\n  default: x\n");
        // Configure CLI -> toggle tts (registry item 13) -> save -> provider 7 (Mistral)
        // -> MISTRAL_API_KEY -> Done (5).
        let output = run_ui(&root, "1\n13\ns\n7\nmistral-secret\n5\n", false);
        assert!(output.contains("Mistral (Voxtral TTS)"), "{output}");
        let config = std::fs::read_to_string(root.join("config.yaml")).unwrap();
        assert!(config.contains("provider: mistral"), "{config}");
        let env = std::fs::read_to_string(root.join(".env")).unwrap();
        assert!(env.contains("MISTRAL_API_KEY=mistral-secret"), "{env}");
    }

    #[test]
    fn shared_metrics_menu_row_toggles_consent_and_updates_its_label() {
        let (_dir, root) = fixture("# keep\nmodel:\n  default: x\n");
        // Menu: 1 CLI, 2 API Server, 3 Global, 4 Reconfigure, 5 shared metrics, 6 Done.
        let output = run_ui(&root, "5\ny\n6\n", false);
        assert!(
            output.contains("Configure shared metrics  (off)"),
            "{output}"
        );
        assert!(
            output.contains("Configure shared metrics  (sending to Nous)"),
            "{output}"
        );
        assert!(output.contains("Shared metrics sent to Nous"), "{output}");
        let text = std::fs::read_to_string(root.join("config.yaml")).unwrap();
        assert!(text.contains("# keep"), "{text}");
        let parsed = doc::parse_document(&text).unwrap();
        assert_eq!(
            doc::get_path(&parsed, "telemetry.shared_metrics.enabled").unwrap(),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            doc::get_path(&parsed, "telemetry.shared_metrics.send").unwrap(),
            Some(&Value::Bool(true))
        );
    }

    struct FakeMcpProbe {
        outcomes: Vec<McpServerOutcome>,
        fail: Option<String>,
    }

    impl FakeMcpProbe {
        fn tools(name: &str, tools: &[(&str, &str)]) -> Self {
            Self {
                outcomes: vec![McpServerOutcome {
                    name: name.to_owned(),
                    result: Ok(tools
                        .iter()
                        .map(|(name, description)| ((*name).to_owned(), (*description).to_owned()))
                        .collect()),
                }],
                fail: None,
            }
        }
    }

    impl McpToolProbe for FakeMcpProbe {
        fn probe(
            &self,
            _root: &Path,
            _servers: &[(String, Value)],
        ) -> Result<Vec<McpServerOutcome>, String> {
            if let Some(fail) = &self.fail {
                return Err(fail.clone());
            }
            Ok(self.outcomes.clone())
        }
    }

    fn run_ui_with_probe(root: &Path, lines: &str, probe: &FakeMcpProbe) -> String {
        let mut terminal = ScriptedTerminal::new(lines, false);
        run_with_io_and_probe(
            root,
            &mut terminal.input,
            &mut terminal.output,
            false,
            probe,
        )
        .unwrap();
        terminal.output()
    }

    #[test]
    fn mcp_checklist_exclude_mode_preserves_globs_and_updates_literals() {
        let (_dir, root) = fixture(
            "# keep\nmodel:\n  default: x\nmcp_servers:\n  github:\n    command: npx\n    tools:\n      exclude: [\"*_secret*\", \"remove_me\"]\n",
        );
        let probe = FakeMcpProbe::tools(
            "github",
            &[
                ("create_issue", "Create an issue"),
                ("remove_me", "Remove me"),
                ("team_secret", "Secret tool"),
            ],
        );
        // Menu: 6 = Configure MCP server tools, 7 = Done. Toggle create_issue off, save, Done.
        let output = run_ui_with_probe(&root, "6\n1\ns\n7\n", &probe);
        assert!(
            output.contains("Found 3 tool(s) across 1 server(s)"),
            "{output}"
        );
        assert!(output.contains("MCP Server: github  (3 tools)"), "{output}");
        assert!(output.contains("github: 0 enabled, 3 disabled"), "{output}");
        assert!(
            output.contains("\u{2713} MCP tool configuration saved"),
            "{output}"
        );
        let text = std::fs::read_to_string(root.join("config.yaml")).unwrap();
        assert!(text.contains("# keep"), "{text}");
        let parsed = doc::parse_document(&text).unwrap();
        assert_eq!(
            doc::get_path(&parsed, "mcp_servers.github.tools.exclude").unwrap(),
            Some(&serde_json::json!([
                "*_secret*",
                "create_issue",
                "remove_me"
            ]))
        );
        assert_eq!(
            doc::get_path(&parsed, "mcp_servers.github.tools.include").unwrap(),
            None
        );
    }

    #[test]
    fn mcp_checklist_include_mode_writes_include_then_all_enabled_clears_filters() {
        let (_dir, root) =
            fixture("model:\n  default: x\nmcp_servers:\n  github:\n    command: npx\n");
        let probe = FakeMcpProbe::tools("github", &[("a", "Tool A"), ("b", "Tool B")]);
        // Toggle b off -> chosen [a] -> include list.
        let output = run_ui_with_probe(&root, "6\n2\ns\n7\n", &probe);
        assert!(output.contains("github: 1 enabled, 1 disabled"), "{output}");
        let parsed =
            doc::parse_document(&std::fs::read_to_string(root.join("config.yaml")).unwrap())
                .unwrap();
        assert_eq!(
            doc::get_path(&parsed, "mcp_servers.github.tools.include").unwrap(),
            Some(&serde_json::json!(["a"]))
        );
        assert_eq!(
            doc::get_path(&parsed, "mcp_servers.github.tools.exclude").unwrap(),
            None
        );

        // Re-open: pre-selected [a]; toggle b back on -> all enabled clears the filters.
        let output = run_ui_with_probe(&root, "6\n2\ns\n7\n", &probe);
        assert!(output.contains("github: 2 enabled, 0 disabled"), "{output}");
        let parsed =
            doc::parse_document(&std::fs::read_to_string(root.join("config.yaml")).unwrap())
                .unwrap();
        assert_eq!(
            doc::get_path(&parsed, "mcp_servers.github.tools.include").unwrap(),
            None
        );
        assert_eq!(
            doc::get_path(&parsed, "mcp_servers.github.tools.exclude").unwrap(),
            None
        );
    }

    #[test]
    fn mcp_checklist_warns_when_glob_keeps_re_enabled_tool_excluded() {
        let (_dir, root) = fixture(
            "model:\n  default: x\nmcp_servers:\n  github:\n    command: npx\n    tools:\n      exclude: [\"*_secret*\"]\n",
        );
        let probe = FakeMcpProbe::tools(
            "github",
            &[("create_issue", "Create"), ("team_secret", "Secret")],
        );
        let output = run_ui_with_probe(&root, "6\n2\ns\n7\n", &probe);
        assert!(
            output.contains(
                "github: 1 re-enabled tool(s) still match glob exclude pattern(s) ['*_secret*'] and stay excluded \u{2014} edit mcp_servers.github.tools.exclude in config.yaml to enable them."
            ),
            "{output}"
        );
        let parsed =
            doc::parse_document(&std::fs::read_to_string(root.join("config.yaml")).unwrap())
                .unwrap();
        assert_eq!(
            doc::get_path(&parsed, "mcp_servers.github.tools.exclude").unwrap(),
            Some(&serde_json::json!(["*_secret*"]))
        );
    }

    #[test]
    fn mcp_checklist_skip_and_probe_failure_leave_config_untouched() {
        let (_dir, root) =
            fixture("model:\n  default: x\nmcp_servers:\n  github:\n    command: npx\n");
        let before = std::fs::read_to_string(root.join("config.yaml")).unwrap();
        let probe = FakeMcpProbe::tools("github", &[("a", "Tool A")]);
        let output = run_ui_with_probe(&root, "6\n1\nb\n7\n", &probe);
        assert!(output.contains("github: no changes"), "{output}");
        assert!(output.contains("No changes to MCP tools"), "{output}");
        assert_eq!(
            std::fs::read_to_string(root.join("config.yaml")).unwrap(),
            before
        );

        let failing = FakeMcpProbe {
            outcomes: Vec::new(),
            fail: Some("boom with sk-secret-token".to_owned()),
        };
        let output = run_ui_with_probe(&root, "6\n7\n", &failing);
        assert!(output.contains("Failed to probe MCP servers:"), "{output}");
        assert!(!output.contains("sk-secret-token"), "{output}");
        assert_eq!(
            std::fs::read_to_string(root.join("config.yaml")).unwrap(),
            before
        );
    }

    #[test]
    fn console_adapter_shares_scripted_input_and_captured_output() {
        let (_dir, root) = fixture("# keep\nmodel:\n  default: x\n");
        let mut output = Vec::new();
        {
            let mut console = crate::prompt::Console::from_parts(
                Box::new(Cursor::new(b"1\n3\ns\n5\n".as_slice())),
                Box::new(&mut output),
            );
            run_with_console(&root, &mut console).unwrap();
        }
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("Hermes Tool Configuration"), "{text}");
        assert!(text.contains("+ file"), "{text}");
        let config = std::fs::read_to_string(root.join("config.yaml")).unwrap();
        assert!(config.contains("# keep"), "{config}");
        assert!(config.contains("file"), "{config}");
    }
}
