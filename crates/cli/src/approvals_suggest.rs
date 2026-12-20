//! `hermes approvals suggest` — mine past approval decisions into allowlist proposals.
//!
//! Ports upstream `hermes_cli/approvals_suggest.py`: a terminal command that matched a
//! dangerous-command class and whose result is not a block/denial marker implies the user
//! approved it before it ran. Recurring patterns are ranked, destructive classes are excluded,
//! and nothing is written unless `--apply N[,M]` is given. `command_allowlist` entries are merged
//! into config.yaml.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use hermes_config::approval::parse_command_allowlist;
use hermes_config::document as doc;
use hermes_contracts::Message;
use hermes_tools::profile_config::read_config;
use hermes_tools::terminal::{allowlist, guard};
use regex::Regex;
use serde_json::{Value, json};

const BLOCK_MARKERS: [&str; 11] = [
    "BLOCKED (hardline)",
    "BLOCKED: User denied",
    "BLOCKED: Action ",
    "BLOCKED: Command flagged as dangerous",
    "BLOCKED: approval required",
    "BLOCKED: Failed to send approval request",
    "The user has NOT consented",
    "Asking the user for approval",
    "approval_required",
    "BLOCKED by user deny rule",
    "approval required",
];

const UNSAFE_ROOT_BINARIES: [&str; 27] = [
    "rm", "rmdir", "unlink", "shred", "dd", "fdisk", "parted", "wipefs", "sudo", "doas", "su",
    "chmod", "chown", "chgrp", "kill", "killall", "pkill", "halt", "shutdown", "reboot",
    "poweroff", "init", "del", "format", "truncate", "mkswap", "mkfs",
];

fn unsafe_class() -> &'static Regex {
    static UNSAFE: OnceLock<Regex> = OnceLock::new();
    UNSAFE.get_or_init(|| {
        Regex::new(
            r"(?i)(delete|\brm\b|destro|wipe|format|\bdisk\b|block device|\bdd\b|fork bomb|kill (?:all )?process|kill all|self-termination|shutdown|reboot|\bsudo\b|privilege|credential|\bssh\b|shell\.rc|system config|system file|\bsql\b|\bchown\b|\bchmod\b|writable|overwrite|in-place edit|registry|pipe|obfuscation|remote content|remote script|heredoc|encoded|command substitution|process substitution|hardline|too complex to scan)",
        )
        .expect("unsafe-class pattern is valid")
    })
}

fn unsafe_root(token: &str) -> bool {
    let token = token
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(token)
        .to_lowercase();
    UNSAFE_ROOT_BINARIES.contains(&token.as_str()) || token.starts_with("mkfs")
}

/// Fold one resolved directory spelling to `replacement` where it starts a path word
/// (upstream `home_fold._fold_home_prefixes` for the native absolute spelling).
fn fold_prefix(command: &str, path: &str, replacement: &str) -> String {
    let path = path.trim_end_matches('/');
    if path.split('/').filter(|part| !part.is_empty()).count() < 1 || path.is_empty() {
        return command.to_owned();
    }
    let pattern = format!(
        r#"(^|[\s'"`=;|&<>(])({})(/|$|[\s'"`;|&<>)])"#,
        regex::escape(path)
    );
    let Ok(regex) = Regex::new(&pattern) else {
        return command.to_owned();
    };
    regex
        .replace_all(command, |c: &regex::Captures<'_>| {
            format!("{}{replacement}{}", &c[1], &c[3])
        })
        .into_owned()
}

/// Fold the profile home to `~/.hermes` and the user home to `~`, then collapse whitespace
/// (upstream `normalize_command`).
fn normalize_command(root: &Path, command: &str) -> String {
    let mut folded = fold_prefix(command, &root.to_string_lossy(), "~/.hermes");
    if let Ok(canonical) = std::fs::canonicalize(root) {
        folded = fold_prefix(&folded, &canonical.to_string_lossy(), "~/.hermes");
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        folded = fold_prefix(&folded, &home.to_string_lossy(), "~");
        if let Ok(canonical) = std::fs::canonicalize(&home) {
            folded = fold_prefix(&folded, &canonical.to_string_lossy(), "~");
        }
    }
    folded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Derive a narrow command glob (`git push *`), or `None` for compound/unsafe commands.
fn derive_glob(normalized: &str) -> Option<String> {
    let tokens = normalized.split_whitespace().collect::<Vec<_>>();
    if allowlist::has_shell_operator(normalized) || tokens.is_empty() || unsafe_root(tokens[0]) {
        return None;
    }
    if tokens.len() == 1 {
        return Some(tokens[0].to_owned());
    }
    let second = tokens[1];
    if second.starts_with('-') || second.chars().any(|ch| matches!(ch, '*' | '?' | '[' | '$')) {
        return Some(format!("{} *", tokens[0]));
    }
    Some(format!("{} {} *", tokens[0], second))
}

fn glob_matches_source(glob: &str, command: &str) -> bool {
    allowlist::allowlist_entry(command.trim(), &[glob.to_owned()]).is_some()
}

fn redact_example(raw: &str) -> String {
    hermes_tools::redact::redact_sensitive_text(raw.trim(), true)
}

fn openai_payload(value: &Value, calls: &mut Vec<(String, String)>, blocked: &mut HashSet<String>) {
    let role = value
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if role == "assistant"
        && let Some(tool_calls) = value.get("tool_calls").and_then(Value::as_array)
    {
        for call in tool_calls {
            let Some(name) = call
                .get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            if name != "terminal" {
                continue;
            }
            let Some(id) = call.get("id").and_then(Value::as_str) else {
                continue;
            };
            let arguments = call
                .get("function")
                .and_then(|function| function.get("arguments"))
                .and_then(Value::as_str)
                .and_then(|arguments| serde_json::from_str::<Value>(arguments).ok());
            if let Some(command) = arguments
                .as_ref()
                .and_then(|arguments| arguments.get("command"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|command| !command.is_empty())
            {
                calls.push((id.to_owned(), command.to_owned()));
            }
        }
    } else if role == "tool"
        && let Some(tool_call_id) = value.get("tool_call_id").and_then(Value::as_str)
        && let Some(content) = value.get("content").and_then(Value::as_str)
        && BLOCK_MARKERS.iter().any(|marker| content.contains(marker))
    {
        blocked.insert(tool_call_id.to_owned());
    }
}

fn terminal_calls(payloads: &[String]) -> (Vec<(String, String)>, HashSet<String>) {
    let mut calls = Vec::new();
    let mut blocked = HashSet::new();
    for payload in payloads {
        let Ok(message) = serde_json::from_str::<Message>(payload) else {
            if let Ok(value) = serde_json::from_str::<Value>(payload) {
                openai_payload(&value, &mut calls, &mut blocked);
            }
            continue;
        };
        match message {
            Message::AssistantToolCalls { calls: batch, .. } => {
                for call in batch {
                    if call.name != "terminal" {
                        continue;
                    }
                    if let Some(command) = call
                        .arguments
                        .get("command")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|command| !command.is_empty())
                    {
                        calls.push((call.id, command.to_owned()));
                    }
                }
            }
            Message::Tool {
                tool_call_id,
                content,
                ..
            } => {
                if BLOCK_MARKERS.iter().any(|marker| content.contains(marker)) {
                    blocked.insert(tool_call_id);
                }
            }
            Message::User { .. } | Message::Assistant { .. } => {}
        }
    }
    (calls, blocked)
}

/// `(command, dangerous-class description)` for dangerous terminal commands that actually ran.
fn scan(root: &Path, db: Option<&Path>, days: i64) -> Result<Vec<(String, String)>> {
    let payloads = match db {
        Some(path) => {
            if !path.is_file() {
                bail!("Session database not found: {}", path.display());
            }
            hermes_sqlite::message_payloads_from_db(path, days.max(0) as u32)
        }
        None => {
            let store = root.join("sessions.sqlite3");
            if !store.is_file() {
                bail!("Session database not found: {}", store.display());
            }
            hermes_sqlite::message_payloads_since(root, days.max(0) as u32)
        }
    }
    .map_err(anyhow::Error::from_boxed)
    .context("read session messages")?;

    let (calls, blocked) = terminal_calls(&payloads);
    let mut records = Vec::new();
    for (tool_call_id, command) in calls {
        if blocked.contains(&tool_call_id) {
            continue;
        }
        if guard::hardline(&command).is_some() {
            continue;
        }
        let mut keys = guard::dangerous(&command);
        if keys.is_empty() {
            continue;
        }
        records.push((command, keys.remove(0)));
    }
    Ok(records)
}

#[derive(Clone, Debug)]
struct Proposal {
    pattern: String,
    kind: &'static str,
    count: u64,
    classes: std::collections::BTreeSet<String>,
    examples: Vec<String>,
}

fn build_proposals(
    root: &Path,
    records: Vec<(String, String)>,
    existing: &HashSet<String>,
    min_count: i64,
    limit: usize,
) -> Vec<Proposal> {
    let mut by_pattern: BTreeMap<(String, &'static str), Proposal> = BTreeMap::new();
    for (command, description) in records {
        if unsafe_class().is_match(&description) {
            continue;
        }
        // Upstream redacts the example with force=True but derives the glob from the raw command;
        // when redaction touches the tokens the glob embeds, the class key is proposed instead.
        let raw = normalize_command(root, &command);
        let redacted = redact_example(&raw);
        let mut glob = derive_glob(&raw);
        if let Some(candidate) = &glob {
            if !glob_matches_source(candidate, &command) {
                continue;
            }
            if derive_glob(&redacted).as_deref() != Some(candidate.as_str()) {
                glob = None;
            }
        }
        let (pattern, kind) = match glob {
            Some(glob) => (glob, "glob"),
            None => (description.clone(), "class"),
        };
        if existing.contains(&pattern) {
            continue;
        }
        let proposal = by_pattern
            .entry((pattern.clone(), kind))
            .or_insert_with(|| Proposal {
                pattern,
                kind,
                count: 0,
                classes: std::collections::BTreeSet::new(),
                examples: Vec::new(),
            });
        proposal.count += 1;
        proposal.classes.insert(description);
        let example = redacted;
        let example = if example.chars().count() > 100 {
            format!("{}...", example.chars().take(97).collect::<String>())
        } else {
            example
        };
        if !proposal.examples.contains(&example) && proposal.examples.len() < 3 {
            proposal.examples.push(example);
        }
    }
    let mut ranked = by_pattern
        .into_values()
        .filter(|proposal| proposal.count >= min_count.max(1) as u64)
        .collect::<Vec<_>>();
    ranked.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then(left.pattern.cmp(&right.pattern))
    });
    ranked.truncate(limit.max(1));
    ranked
}

fn parse_apply_indices(spec: &str, total: usize) -> Result<Vec<usize>> {
    let mut indices = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Ok(number) = part.parse::<usize>() else {
            bail!("invalid selection {part:?} \u{2014} expected numbers like 1,3");
        };
        if number == 0 || number > total {
            bail!("selection {number} out of range (1..{total})");
        }
        if !indices.contains(&(number - 1)) {
            indices.push(number - 1);
        }
    }
    if indices.is_empty() {
        bail!("no valid selections in --apply");
    }
    Ok(indices)
}

fn write_allowlist(root: &Path, patterns: &[String]) -> Result<usize> {
    let source = read_config(root)?;
    let mut existing = parse_command_allowlist(&source).context("parse command_allowlist")?;
    for pattern in patterns {
        if !existing.contains(pattern) {
            existing.push(pattern.clone());
        }
    }
    let value = Value::Array(
        existing
            .iter()
            .map(|entry| Value::String(entry.clone()))
            .collect(),
    );
    let updated = doc::set_text(&source, "command_allowlist", &value, false)
        .context("write command_allowlist")?;
    let mut temporary = tempfile::NamedTempFile::new_in(root)?;
    std::io::Write::write_all(&mut temporary, updated.as_bytes())?;
    temporary
        .persist(root.join("config.yaml"))
        .context("write config.yaml")?;
    Ok(existing.len())
}

/// Run the scan and print or apply proposals; returns an exit code.
pub fn run(
    root: &Path,
    db: Option<PathBuf>,
    apply: Option<String>,
    json_output: bool,
    days: i64,
    min_count: i64,
    limit: usize,
) -> Result<i32> {
    let store = db.clone().unwrap_or_else(|| root.join("sessions.sqlite3"));
    let records = match scan(root, db.as_deref(), days) {
        Ok(records) => records,
        Err(error) => {
            println!("{error}");
            return Ok(1);
        }
    };
    let source = read_config(root)?;
    let existing = parse_command_allowlist(&source)
        .context("parse command_allowlist")?
        .into_iter()
        .collect::<HashSet<_>>();
    let proposals = build_proposals(root, records, &existing, min_count, limit);

    if let Some(spec) = apply {
        let indices = match parse_apply_indices(&spec, proposals.len()) {
            Ok(indices) => indices,
            Err(error) => {
                println!("--apply error: {error}");
                return Ok(1);
            }
        };
        let patterns = indices
            .iter()
            .map(|index| proposals[*index].pattern.clone())
            .collect::<Vec<_>>();
        let size = write_allowlist(root, &patterns)?;
        if json_output {
            println!("{}", json!({"applied": patterns, "allowlist_size": size}));
        } else {
            println!("Added to command_allowlist:");
            for pattern in &patterns {
                println!("  + {pattern}");
            }
            println!("\ncommand_allowlist now has {size} entries (config.yaml).");
        }
        return Ok(0);
    }

    if json_output {
        let payload = json!({
            "db": store.display().to_string(),
            "days": days,
            "proposals": proposals.iter().enumerate().map(|(index, proposal)| json!({
                "n": index + 1,
                "pattern": proposal.pattern,
                "kind": proposal.kind,
                "count": proposal.count,
                "classes": proposal.classes,
                "examples": proposal.examples,
            })).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(0);
    }

    let window = if days <= 0 {
        "all history".to_owned()
    } else {
        format!("last {days} days")
    };
    if proposals.is_empty() {
        println!(
            "No allowlist candidates found in approval history ({window}).\nEither nothing dangerous was approved often enough (see --min-count/--days), or the approved classes are excluded for safety."
        );
        return Ok(0);
    }
    println!("Proposed command_allowlist additions (from approval history, {window}):\n");
    for (index, proposal) in proposals.iter().enumerate() {
        let kind = if proposal.kind == "class" {
            " (class key)"
        } else {
            ""
        };
        println!(
            "  {}. {}    \u{2014} approved {}x{kind}",
            index + 1,
            proposal.pattern,
            proposal.count
        );
        for class in &proposal.classes {
            println!("       class: {class}");
        }
        for example in &proposal.examples {
            println!("       e.g. {example}");
        }
    }
    println!(
        "\nNothing has been changed. Apply selected entries with:\n  hermes approvals suggest --apply 1,3\nEntries are merged into command_allowlist in config.yaml."
    );
    Ok(0)
}

#[cfg(test)]
mod openai_tests {
    use super::*;

    #[test]
    fn parses_openai_tool_calls() {
        let payload = serde_json::json!({
            "role": "assistant",
            "tool_calls": [{
                "id": "call-1",
                "function": {"name": "terminal", "arguments": "{\"command\":\"git push --force origin main\"}"}
            }]
        })
        .to_string();
        let (calls, blocked) = terminal_calls(&[payload]);
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(blocked.is_empty());
    }

    #[test]
    fn redacts_url_credentials_and_query_secrets() {
        let example =
            redact_example("git push --force https://user:hunter2pw@example.com/repo?token=abc");
        assert!(!example.contains("hunter2pw"), "{example}");
        assert!(example.contains("git push"), "{example}");
    }
}
