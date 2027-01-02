//! `hermes migrate` setup offer and the shared interactive seams behind it
//! (`hermes_cli/setup_agent_import.py`).
//!
//! Detection is shared with `migrate_agent`; this module owns the interactive offer, the
//! catalog-plugin install/enable step and the per-source import run. The terminal prompts, plugin
//! installer and import runner are traits so tests exercise the exact dialogue and side effects
//! without a real TTY, network install or child process.

use std::fs;
use std::path::Path;

use anyhow::Result;

use crate::migrate_agent::{
    AgentImportArgs, IMPORT_SOURCES, ImportSource, detect_import_sources, display_home_path,
    is_noninteractive, run_named,
};
use crate::prompt::Console;

/// The official catalog plugin that provides `hermes import-agent` upstream.
pub(crate) const AGENT_IMPORTERS_PLUGIN: &str = "agent-importers";

/// Terminal surface used by the setup offer. Tests inject a recording implementation.
pub(crate) trait SetupTerminal {
    fn header(&mut self, title: &str);
    fn line(&mut self, text: &str);
    fn warning(&mut self, text: &str);
    fn confirm(&mut self, question: &str, default: bool, description: &str) -> bool;
    fn checklist(&mut self, title: &str, items: &[String], preselected: &[usize]) -> Vec<usize>;
}

/// Catalog plugin installer/enabler seam (`plugin_present`, `cmd_install`, `cmd_enable`,
/// `cmd_update` upstream).
pub(crate) trait PluginInstaller {
    fn present(&self, root: &Path, name: &str) -> bool;
    fn enable(&mut self, root: &Path, name: &str) -> Result<()>;
    fn install(&mut self, root: &Path, name: &str) -> Result<()>;
    fn update(&mut self, root: &Path, name: &str) -> Result<()>;
}

/// Per-source import runner seam (upstream spawns `hermes import-agent <source>` as a child
/// process so the freshly installed plugin command is wired).
pub(crate) trait ImportRunner {
    fn import(
        &mut self,
        root: &Path,
        source: &'static ImportSource,
        from_setup: bool,
    ) -> Result<i32>;
}

pub(crate) struct SetupContext<'a> {
    pub terminal: &'a mut dyn SetupTerminal,
    pub installer: &'a mut dyn PluginInstaller,
    pub runner: &'a mut dyn ImportRunner,
}

struct ConsoleTerminal<'a, 'b> {
    console: &'a mut Console<'b>,
}

impl SetupTerminal for ConsoleTerminal<'_, '_> {
    fn header(&mut self, title: &str) {
        self.console.blank();
        self.console.line(format!("\u{25c6} {title}"));
        self.console.blank();
    }

    fn line(&mut self, text: &str) {
        self.console.line(text);
    }

    fn warning(&mut self, text: &str) {
        self.console.line(format!("  \u{26a0} {text}"));
    }

    fn confirm(&mut self, question: &str, default: bool, description: &str) -> bool {
        if !description.trim().is_empty() {
            for line in description.lines() {
                self.console.line(line);
            }
        }
        let hint = if default { "Y/n" } else { "y/N" };
        self.console
            .confirm(&format!("{question} [{hint}]: "), default)
    }

    fn checklist(&mut self, title: &str, items: &[String], preselected: &[usize]) -> Vec<usize> {
        if items.is_empty() {
            return Vec::new();
        }
        self.console.line(title);
        for (index, item) in items.iter().enumerate() {
            let marker = if preselected.contains(&index) {
                "x"
            } else {
                " "
            };
            self.console
                .line(format!("  [{marker}] {}. {item}", index + 1));
        }
        loop {
            let answer = match self
                .console
                .ask("Select by number (comma-separated, blank keeps the selection): ")
            {
                Some(answer) => answer,
                None => return preselected.to_vec(),
            };
            if answer.trim().is_empty() {
                return preselected.to_vec();
            }
            let mut picked = Vec::new();
            let mut valid = true;
            for token in answer
                .split(|ch: char| ch == ',' || ch.is_whitespace())
                .filter(|token| !token.trim().is_empty())
            {
                match token.trim().parse::<usize>() {
                    Ok(number) if (1..=items.len()).contains(&number) => {
                        let index = number - 1;
                        if !picked.contains(&index) {
                            picked.push(index);
                        }
                    }
                    _ => {
                        valid = false;
                        break;
                    }
                }
            }
            if valid {
                picked.sort_unstable();
                return picked;
            }
            self.console.line(format!(
                "Please enter numbers between 1 and {}",
                items.len()
            ));
        }
    }
}

struct BuiltInPluginInstaller;

impl BuiltInPluginInstaller {
    fn plugin_present(root: &Path, name: &str) -> bool {
        crate::plugins_cmd::installed_plugin_for_command(root, name).is_some()
            || root.join("plugins").join(name).is_dir()
    }
}

impl PluginInstaller for BuiltInPluginInstaller {
    fn present(&self, root: &Path, name: &str) -> bool {
        Self::plugin_present(root, name)
    }

    fn enable(&mut self, root: &Path, name: &str) -> Result<()> {
        crate::plugins_cmd::enable(root, name)
    }

    fn install(&mut self, root: &Path, name: &str) -> Result<()> {
        crate::plugins_cmd::install(
            root,
            name,
            false,
            None,
            false,
            Some(true),
            false,
            false,
            false,
        )?;
        Ok(())
    }

    fn update(&mut self, root: &Path, name: &str) -> Result<()> {
        crate::plugins_cmd::update(root, Some(name), false, false, false, false)?;
        Ok(())
    }
}

struct BuiltInImportRunner;

impl ImportRunner for BuiltInImportRunner {
    fn import(
        &mut self,
        root: &Path,
        source: &'static ImportSource,
        from_setup: bool,
    ) -> Result<i32> {
        let args = AgentImportArgs {
            source: None,
            dry_run: false,
            overwrite: false,
            yes: false,
            // Setup's old OpenClaw step migrated allowlisted secrets; `hermes migrate` passes only
            // what the user typed (handled by the caller's flags).
            migrate_secrets: from_setup && source.name == "openclaw",
            activate_routines: false,
            bots: Vec::new(),
            no_backup: false,
        };
        run_named(root, source.name, args)
    }
}

/// Interactive fallback for words on upstream's 76-column description.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        if current.is_empty() {
            current.push_str(word);
        } else if current.chars().count() + 1 + word.chars().count() <= width {
            current.push(' ');
            current.push_str(word);
        } else {
            lines.push(std::mem::take(&mut current));
            current.push_str(word);
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn file_snapshot(root: &Path) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let read = |path: &Path| fs::read(path).ok();
    (read(&root.join("config.yaml")), read(&root.join(".env")))
}

fn ensure_plugin(root: &Path, ctx: &mut SetupContext<'_>) -> bool {
    let present = ctx.installer.present(root, AGENT_IMPORTERS_PLUGIN);
    if !present {
        ctx.terminal.line(&format!(
            "Importing is done by the '{AGENT_IMPORTERS_PLUGIN}' plugin from the Hermes plugin catalog. Installing it now..."
        ));
    }
    let result = if present {
        ctx.installer.enable(root, AGENT_IMPORTERS_PLUGIN)
    } else {
        ctx.installer.install(root, AGENT_IMPORTERS_PLUGIN)
    };
    if result.is_ok() && ctx.installer.present(root, AGENT_IMPORTERS_PLUGIN) {
        return true;
    }
    let (verb, command) = if present {
        ("enabled", "enable")
    } else {
        ("installed", "install")
    };
    ctx.terminal.warning(&format!(
        "The '{AGENT_IMPORTERS_PLUGIN}' plugin could not be {verb}, so nothing was imported. Try again later with: hermes plugins {command} {AGENT_IMPORTERS_PLUGIN}"
    ));
    false
}

/// The setup offer against an injected found-source list and seams. Returns the comma-joined
/// labels whose import changed `config.yaml` or `.env` (`""` when none did).
pub(crate) fn offer_agent_import_with(
    root: &Path,
    found: &[(&'static ImportSource, std::path::PathBuf)],
    from_setup: bool,
    ctx: &mut SetupContext<'_>,
) -> Result<String> {
    if found.is_empty() {
        return Ok(String::new());
    }
    ctx.terminal.header("Coming from another agent?");
    let found_text = found
        .iter()
        .map(|(source, path)| format!("{} ({})", source.label, display_home_path(path)))
        .collect::<Vec<_>>()
        .join(", ");
    let context = [
        format!("Found on this computer: {found_text}."),
        "Hermes can bring over its settings, memories, skills and MCP servers.".to_owned(),
        "You'll see a preview and confirm before anything changes.".to_owned(),
    ];
    for line in &context {
        ctx.terminal.line(line);
    }
    let description = context
        .iter()
        .map(|line| {
            wrap_words(line, 76)
                .into_iter()
                .map(|wrapped| format!("  {wrapped}"))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let labels: Vec<&str> = found.iter().map(|(source, _)| source.label).collect();
    let names = if labels.len() <= 2 {
        labels.join(" or ")
    } else {
        "any of them".to_owned()
    };
    if !ctx.terminal.confirm(
        &format!("Import your setup from {names}?"),
        true,
        &description,
    ) {
        ctx.terminal.line(&format!(
            "Skipped. Import later with: hermes plugins install {AGENT_IMPORTERS_PLUGIN}, then hermes import-agent"
        ));
        return Ok(String::new());
    }
    let picked: Vec<&'static ImportSource> = if found.len() == 1 {
        vec![found[0].0]
    } else {
        let items: Vec<String> = found
            .iter()
            .map(|(source, _)| source.label.to_owned())
            .collect();
        let all: Vec<usize> = (0..items.len()).collect();
        let selection =
            ctx.terminal
                .checklist("Which agents should Hermes import from?", &items, &all);
        if selection.is_empty() {
            ctx.terminal
                .line("Nothing selected, so nothing was imported.");
            return Ok(String::new());
        }
        selection
            .into_iter()
            .filter_map(|index| found.get(index).map(|(source, _)| *source))
            .collect()
    };
    if picked.is_empty() {
        return Ok(String::new());
    }
    if !ensure_plugin(root, ctx) {
        return Ok(String::new());
    }
    let mut changed = Vec::new();
    for source in picked {
        let before = file_snapshot(root);
        ctx.terminal
            .header(&format!("Importing from {}", source.label));
        let mut attempted_update = false;
        loop {
            let code = match ctx.runner.import(root, source, from_setup) {
                Ok(code) => code,
                Err(_error) => {
                    ctx.terminal.warning(&format!(
                        "The {} import stopped with errors; see the report above.",
                        source.label
                    ));
                    break;
                }
            };
            if code == 2 && !attempted_update {
                attempted_update = true;
                ctx.terminal.line(&format!(
                    "Your '{AGENT_IMPORTERS_PLUGIN}' plugin predates the {} importer. Updating it...",
                    source.label
                ));
                if ctx.installer.update(root, AGENT_IMPORTERS_PLUGIN).is_ok() {
                    continue;
                }
            }
            if code == 2 {
                ctx.terminal.warning(&format!(
                    "The {} import did not run. If the error names an invalid choice or unrecognized arguments, update the plugin first: hermes plugins update {AGENT_IMPORTERS_PLUGIN}",
                    source.label
                ));
            } else if code != 0 {
                ctx.terminal.warning(&format!(
                    "The {} import stopped with errors; see the report above.",
                    source.label
                ));
            }
            break;
        }
        if file_snapshot(root) != before {
            changed.push(source.label);
        }
    }
    Ok(changed.join(", "))
}

/// Offer to import agent setups found on this computer through the real terminal, plugin
/// installer and built-in importers. Leaves the home untouched when the caller is
/// non-interactive, the terminal is not a TTY, or nothing was found.
pub(crate) fn offer_agent_import_with_console(
    root: &Path,
    console: &mut Console<'_>,
    from_setup: bool,
) -> Result<String> {
    if is_noninteractive() || !console.is_tty() {
        return Ok(String::new());
    }
    let found = detect_import_sources();
    if found.is_empty() {
        return Ok(String::new());
    }
    let mut terminal = ConsoleTerminal { console };
    let mut installer = BuiltInPluginInstaller;
    let mut runner = BuiltInImportRunner;
    let mut ctx = SetupContext {
        terminal: &mut terminal,
        installer: &mut installer,
        runner: &mut runner,
    };
    offer_agent_import_with(root, &found, from_setup, &mut ctx)
}

/// Public entry used by `hermes setup`: offers the detected sources with the real seams.
pub(crate) fn offer_agent_import(
    root: &Path,
    console: &mut Console<'_>,
    from_setup: bool,
) -> Result<String> {
    offer_agent_import_with_console(root, console, from_setup)
}

/// Message printed when `hermes import-agent` is called without an explicit agent.
pub(crate) fn detected_or_empty_message_for(
    found: &[(&'static ImportSource, std::path::PathBuf)],
) -> String {
    if found.is_empty() {
        format!(
            "No other agent setup found on this computer. Import one with: {}",
            IMPORT_SOURCES
                .iter()
                .map(|source| format!("hermes import-agent {}", source.name))
                .collect::<Vec<_>>()
                .join(", ")
        )
    } else {
        format!(
            "Found: {}. Import one with: hermes import-agent <agent>",
            found
                .iter()
                .map(|(source, _)| source.label)
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

pub(crate) fn detected_or_empty_message() -> String {
    detected_or_empty_message_for(&detect_import_sources())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use tempfile::TempDir;

    #[derive(Default)]
    struct FakeTerminal {
        events: Vec<String>,
        answer_yes: bool,
        pick: Option<Vec<usize>>,
    }

    impl SetupTerminal for FakeTerminal {
        fn header(&mut self, title: &str) {
            self.events.push(format!("header:{title}"));
        }

        fn line(&mut self, text: &str) {
            self.events.push(format!("line:{text}"));
        }

        fn warning(&mut self, text: &str) {
            self.events.push(format!("warning:{text}"));
        }

        fn confirm(&mut self, question: &str, default: bool, description: &str) -> bool {
            self.events
                .push(format!("ask:{question}:{default}:{description}"));
            self.answer_yes
        }

        fn checklist(
            &mut self,
            title: &str,
            items: &[String],
            preselected: &[usize],
        ) -> Vec<usize> {
            self.events
                .push(format!("pick:{title}:{}:{preselected:?}", items.join("|")));
            self.pick.clone().unwrap_or_else(|| preselected.to_vec())
        }
    }

    #[derive(Default)]
    struct FakeInstaller {
        events: Vec<String>,
        present: bool,
        fail_enable: bool,
        enable_makes_present: bool,
        update_ok: bool,
        update_calls: usize,
    }

    impl PluginInstaller for FakeInstaller {
        fn present(&self, _root: &Path, _name: &str) -> bool {
            self.present
        }

        fn enable(&mut self, _root: &Path, name: &str) -> Result<()> {
            self.events.push(format!("enable:{name}"));
            if self.fail_enable {
                anyhow::bail!("dependency conflict");
            }
            Ok(())
        }

        fn install(&mut self, _root: &Path, name: &str) -> Result<()> {
            self.events.push(format!("install:{name}"));
            if self.enable_makes_present {
                self.present = true;
            }
            Ok(())
        }

        fn update(&mut self, _root: &Path, name: &str) -> Result<()> {
            self.update_calls += 1;
            self.events.push(format!("update:{name}"));
            if self.update_ok {
                Ok(())
            } else {
                anyhow::bail!("update failed")
            }
        }
    }

    struct FakeRunner {
        events: Vec<String>,
        codes: Vec<i32>,
        write_config: bool,
    }

    impl Default for FakeRunner {
        fn default() -> Self {
            Self {
                events: Vec::new(),
                codes: Vec::new(),
                write_config: true,
            }
        }
    }

    impl ImportRunner for FakeRunner {
        fn import(
            &mut self,
            root: &Path,
            source: &'static ImportSource,
            from_setup: bool,
        ) -> Result<i32> {
            self.events
                .push(format!("import:{}:{from_setup}", source.name));
            if self.write_config {
                fs::write(
                    root.join("config.yaml"),
                    format!("imported: {}\n", source.name),
                )?;
            }
            Ok(self.codes.first().copied().unwrap_or(0))
        }
    }

    fn source(name: &str) -> &'static ImportSource {
        IMPORT_SOURCES
            .iter()
            .find(|source| source.name == name)
            .unwrap()
    }

    fn found(entries: &[(&str, &str)]) -> Vec<(&'static ImportSource, PathBuf)> {
        entries
            .iter()
            .map(|(name, path)| (source(name), PathBuf::from(path)))
            .collect()
    }

    #[test]
    fn single_found_agent_is_offered_then_installed_and_imported() {
        let temp = TempDir::new().unwrap();
        let entries = found(&[("openclaw", "/home/user/.openclaw")]);
        let mut terminal = FakeTerminal {
            answer_yes: true,
            ..FakeTerminal::default()
        };
        let mut installer = FakeInstaller {
            enable_makes_present: true,
            ..FakeInstaller::default()
        };
        let mut runner = FakeRunner::default();
        let mut ctx = SetupContext {
            terminal: &mut terminal,
            installer: &mut installer,
            runner: &mut runner,
        };
        let changed = offer_agent_import_with(temp.path(), &entries, true, &mut ctx).unwrap();
        assert_eq!(changed, "OpenClaw");
        assert_eq!(terminal.events[0], "header:Coming from another agent?");
        assert!(
            terminal
                .events
                .iter()
                .any(|event| event.contains("Import your setup from OpenClaw?:true:")),
            "{:?}",
            terminal.events
        );
        assert!(
            terminal
                .events
                .iter()
                .any(|event| event.contains("Found on this computer: OpenClaw")),
            "{:?}",
            terminal.events
        );
        assert_eq!(installer.events, vec!["install:agent-importers".to_owned()]);
        assert_eq!(runner.events, vec!["import:openclaw:true".to_owned()]);
        assert!(
            terminal
                .events
                .iter()
                .any(|event| event == "header:Importing from OpenClaw"),
            "{:?}",
            terminal.events
        );
    }

    #[test]
    fn several_found_agents_use_a_checklist_and_only_picked_imports() {
        let temp = TempDir::new().unwrap();
        let entries = found(&[
            ("claude-code", "/home/user/.claude"),
            ("cursor", "/home/user/.cursor"),
        ]);
        let mut terminal = FakeTerminal {
            answer_yes: true,
            pick: Some(vec![0]),
            ..FakeTerminal::default()
        };
        let mut installer = FakeInstaller {
            enable_makes_present: true,
            ..FakeInstaller::default()
        };
        let mut runner = FakeRunner::default();
        let mut ctx = SetupContext {
            terminal: &mut terminal,
            installer: &mut installer,
            runner: &mut runner,
        };
        let changed = offer_agent_import_with(temp.path(), &entries, false, &mut ctx).unwrap();
        assert_eq!(changed, "Claude Code");
        assert!(
            terminal.events.iter().any(|event| event
                == "pick:Which agents should Hermes import from?:Claude Code|Cursor:[0, 1]"),
            "{:?}",
            terminal.events
        );
        assert_eq!(runner.events, vec!["import:claude-code:false".to_owned()]);
    }

    #[test]
    fn declining_installs_nothing_and_prints_the_later_command() {
        let temp = TempDir::new().unwrap();
        let entries = found(&[("codex", "/home/user/.codex")]);
        let mut terminal = FakeTerminal::default();
        let mut installer = FakeInstaller::default();
        let mut runner = FakeRunner::default();
        let mut ctx = SetupContext {
            terminal: &mut terminal,
            installer: &mut installer,
            runner: &mut runner,
        };
        let changed = offer_agent_import_with(temp.path(), &entries, true, &mut ctx).unwrap();
        assert_eq!(changed, "");
        assert!(installer.events.is_empty());
        assert!(runner.events.is_empty());
        assert!(
            terminal.events.iter().any(|event| event
                == "line:Skipped. Import later with: hermes plugins install agent-importers, then hermes import-agent"),
            "{:?}",
            terminal.events
        );
        assert!(!temp.path().join("config.yaml").exists());
    }

    #[test]
    fn refused_enable_skips_import_with_upstream_warning() {
        let temp = TempDir::new().unwrap();
        let entries = found(&[("cursor", "/home/user/.cursor")]);
        let mut terminal = FakeTerminal {
            answer_yes: true,
            ..FakeTerminal::default()
        };
        let mut installer = FakeInstaller {
            present: true,
            fail_enable: true,
            ..FakeInstaller::default()
        };
        let mut runner = FakeRunner::default();
        let mut ctx = SetupContext {
            terminal: &mut terminal,
            installer: &mut installer,
            runner: &mut runner,
        };
        let changed = offer_agent_import_with(temp.path(), &entries, false, &mut ctx).unwrap();
        assert_eq!(changed, "");
        assert_eq!(installer.events, vec!["enable:agent-importers".to_owned()]);
        assert!(runner.events.is_empty());
        assert!(
            terminal.events.iter().any(|event| event
                == "warning:The 'agent-importers' plugin could not be enabled, so nothing was imported. Try again later with: hermes plugins enable agent-importers"),
            "{:?}",
            terminal.events
        );
    }

    #[test]
    fn exit_two_updates_the_plugin_and_retries_once() {
        let temp = TempDir::new().unwrap();
        let entries = found(&[("grok-bot", "/home/user/Downloads/grok-bot-export.json")]);
        let mut terminal = FakeTerminal {
            answer_yes: true,
            ..FakeTerminal::default()
        };
        let mut installer = FakeInstaller {
            update_ok: true,
            enable_makes_present: true,
            ..FakeInstaller::default()
        };
        let mut runner = FakeRunner {
            codes: vec![2, 0],
            ..FakeRunner::default()
        };
        let mut ctx = SetupContext {
            terminal: &mut terminal,
            installer: &mut installer,
            runner: &mut runner,
        };
        let changed = offer_agent_import_with(temp.path(), &entries, false, &mut ctx).unwrap();
        assert_eq!(changed, "Grok Bot");
        assert_eq!(installer.update_calls, 1);
        assert_eq!(
            runner.events,
            vec![
                "import:grok-bot:false".to_owned(),
                "import:grok-bot:false".to_owned()
            ]
        );
        assert!(
            terminal.events.iter().any(|event| event
                .starts_with("line:Your 'agent-importers' plugin predates the Grok Bot importer")),
            "{:?}",
            terminal.events
        );
    }

    #[test]
    fn only_imports_that_change_config_or_env_report_labels() {
        let temp = TempDir::new().unwrap();
        let entries = found(&[("codex", "/home/user/.codex")]);
        let mut terminal = FakeTerminal {
            answer_yes: true,
            ..FakeTerminal::default()
        };
        let mut installer = FakeInstaller {
            enable_makes_present: true,
            ..FakeInstaller::default()
        };
        let mut runner = FakeRunner {
            write_config: false,
            ..FakeRunner::default()
        };
        let mut ctx = SetupContext {
            terminal: &mut terminal,
            installer: &mut installer,
            runner: &mut runner,
        };
        assert_eq!(
            offer_agent_import_with(temp.path(), &entries, false, &mut ctx).unwrap(),
            ""
        );
    }

    #[test]
    fn wrap_words_wraps_at_width_and_keeps_every_word() {
        let lines = wrap_words("one two three four five", 9);
        assert_eq!(lines, vec!["one two", "three", "four five"]);
        assert_eq!(wrap_words("", 10), vec![""]);
    }
}
