//! `hermes approvals test` — dry-run the approval verdict for a command.
//!
//! Ports upstream `hermes_cli/approvals_test.py::evaluate_command`: the container-skip gate,
//! hardline blocklist, sudo-stdin guard, `approvals.deny` rules (with the executable
//! projections), the yolo / `approvals.mode: off` bypass (including a profile `.env`
//! `HERMES_YOLO_MODE`), the permanent `command_allowlist` and dangerous-pattern detection,
//! with upstream's verdicts, exit codes and text/JSON layout. Gaps: the parser-budget
//! "scan incomplete" verdict, the full sudo command-position walk and upstream's heredoc / eval
//! handling in the deny projections.

use std::path::Path;

use anyhow::{Context, Result};
use hermes_config::approval::{ApprovalMode, ApprovalPolicy, parse_command_allowlist};
use hermes_tools::profile_config::read_config;
use hermes_tools::terminal::{allowlist, guard};
use serde_json::json;

pub enum Verdict {
    Allow,
    Ask,
    Deny,
}

/// Isolated backends skip every command guard (upstream `_should_skip_container_guards`).
fn skips_container_guards(env_type: &str) -> bool {
    matches!(env_type, "docker" | "modal" | "daytona" | "vercel_sandbox")
}

/// Python `repr(str)`.
fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Executable projections for `approvals.deny` (upstream `_deny_projection_variants`), over
/// each simple command: the executable basename folded, quote removal as the shell performs
/// it, unquoted whitespace collapsed (`/usr/bin/git "status"` meets a `git status` rule).
/// Upstream's heredoc masking, nested `eval` payloads and work cap are not reproduced.
fn deny_projection_variants(command: &str) -> Vec<String> {
    let mut variants = Vec::new();
    for segment in command.split([';', '&', '|', '\n']) {
        let Some(words) = allowlist::shlex_split(segment) else {
            continue;
        };
        let Some((first, rest)) = words.split_first() else {
            continue;
        };
        let base = first.rsplit(['/', '\\']).next().unwrap_or(first);
        let mut projected = vec![base.to_owned()];
        projected.extend(rest.iter().cloned());
        let variant = projected.join(" ");
        if !variants.contains(&variant) {
            variants.push(variant);
        }
    }
    variants
}

/// Upstream `_match_user_deny_rule`: the first `approvals.deny` glob matching any detection
/// variant (case-insensitive).
fn user_deny_rule(source: &str, variants: &[String]) -> Option<String> {
    let config = hermes_config::document::merged_config(source).ok()?;
    let globs = hermes_config::document::get_path(&config, "approvals.deny")
        .ok()
        .flatten()
        .and_then(|value| value.as_array())?
        .iter()
        .filter_map(|value| value.as_str())
        .map(str::trim)
        .filter(|pattern| !pattern.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let projections = deny_projection_variants(variants.first().map_or("", String::as_str));
    for variant in variants.iter().chain(projections.iter()) {
        let candidate = variant.to_lowercase();
        let candidate = candidate.trim();
        for pattern in &globs {
            if allowlist::fnmatch(&pattern.to_lowercase(), candidate) {
                return Some(pattern.clone());
            }
        }
    }
    None
}

const SUDO_STDIN_DESCRIPTION: &str = "sudo password guessing via stdin (sudo -S/--stdin)";

/// Short sudo options that take an operand (`-uS` is `-u S`, not `-u -S`).
const SUDO_OPERAND_OPTIONS: &str = "CDghpRrTtUu";

/// Upstream `sudo_stdin._sudo_requests_stdin` on one simple command, over plain word
/// splitting: getopt bundles, operand-taking options, `--st` prefixes of `--stdin`, interspersed
/// `VAR=value` words. The wrapper/eval/subshell peeling of upstream's command-position
/// machinery is covered only through the detection variants the caller feeds in.
fn sudo_requests_stdin(segment: &str) -> bool {
    let words = segment
        .split_whitespace()
        .map(|word| word.trim_matches(['\'', '"']))
        .collect::<Vec<_>>();
    let mut index = 0;
    while index < words.len() {
        let word = words[index];
        index += 1;
        if word == "sudo" || word == "sudoedit" {
            break;
        }
    }
    while index < words.len() {
        let token = words[index];
        index += 1;
        if token == "--" || token == "-" {
            return false;
        }
        if !token.starts_with('-') {
            if token.contains('=') && !token.starts_with('=') {
                continue;
            }
            return false;
        }
        if let Some(long) = token.strip_prefix("--") {
            let name = long.split('=').next().unwrap_or_default();
            if !name.is_empty() && "stdin".starts_with(name) && name.len() >= 2 {
                return true;
            }
            if !token.contains('=')
                && matches!(
                    name,
                    "chdir"
                        | "group"
                        | "host"
                        | "prompt"
                        | "chroot"
                        | "role"
                        | "type"
                        | "other-user"
                        | "command-timeout"
                        | "user"
                        | "close-from"
                )
            {
                index += 1;
            }
            continue;
        }
        let bundle = &token[1..];
        for (position, option) in bundle.char_indices() {
            if option == 'S' {
                return true;
            }
            if SUDO_OPERAND_OPTIONS.contains(option) {
                if position + option.len_utf8() >= bundle.len() {
                    index += 1;
                }
                break;
            }
        }
    }
    false
}

fn sudo_stdin_guard(command: &str, variants: &[String], sudo_password_configured: bool) -> bool {
    if sudo_password_configured {
        return false;
    }
    variants
        .iter()
        .chain(std::iter::once(&command.to_owned()))
        .any(|variant| {
            variant
                .split([';', '&', '|', '\n', '(', ')', '`'])
                .filter(|segment| {
                    segment
                        .split_whitespace()
                        .any(|word| matches!(word.trim_matches(['\'', '"']), "sudo" | "sudoedit"))
                })
                .any(sudo_requests_stdin)
        })
}

/// Evaluate a command without executing, prompting or persisting anything. Mirrors the order of
/// upstream `evaluate_command`: container skip, hardline, bypass (yolo / mode off), permanent
/// allowlist, dangerous-pattern detection, plus upstream's sudo-stdin guard and `approvals.deny`
/// rules. The parser-budget "scan incomplete" verdict is not derivable without upstream's shell
/// scan budget.
pub fn test(root: &Path, command: &str, env_type: &str, json_output: bool) -> Result<Verdict> {
    let source = read_config(root)?;
    let policy = ApprovalPolicy::parse(&source).context("parse approval policy")?;
    let rules = parse_command_allowlist(&source).context("parse command allowlist")?;
    let variants = guard::detection_variants(command);
    // (verdict label, rule, detail)
    let deny = user_deny_rule(&source, &variants);
    let sudo_password = hermes_config::credentials::ProfileEnv::load(root)
        .resolve("SUDO_PASSWORD", |name| std::env::var(name).ok())
        .is_some_and(|value| !value.is_empty());
    let (label, rule, detail) = if skips_container_guards(env_type) {
        match deny {
            Some(pattern) => (
                "user-deny",
                Some(pattern),
                "matches a user-defined approvals.deny rule in config.yaml (blocked even in an isolated container, under --yolo / mode=off)".to_owned(),
            ),
            None => (
                "allow",
                None,
                format!(
                    "env_type '{env_type}' is an isolated container backend; the runtime skips all command guards for it except approvals.deny"
                ),
            ),
        }
    } else if let Some(reason) = guard::hardline(command) {
        (
            "hardline-deny",
            Some(reason),
            "matches the hardline blocklist (never bypassable, blocked even under --yolo / approvals.mode=off)".to_owned(),
        )
    } else if sudo_stdin_guard(command, &variants, sudo_password) {
        (
            "hardline-deny",
            Some(SUDO_STDIN_DESCRIPTION.to_owned()),
            "sudo stdin guard (unconditional block)".to_owned(),
        )
    } else if let Some(pattern) = deny {
        (
            "user-deny",
            Some(pattern),
            "matches a user-defined approvals.deny rule in config.yaml (blocked even under --yolo / mode=off)".to_owned(),
        )
    } else if policy.mode == ApprovalMode::Off || yolo_enabled(root) {
        (
            "allow",
            None,
            "approval bypass active (--yolo or approvals.mode: off); only hardline/deny rules would block".to_owned(),
        )
    } else if allowlist::allowlist_entry(command, &rules).is_some() {
        (
            "allow",
            None,
            "matches command_allowlist in config.yaml (permanently approved)".to_owned(),
        )
    } else {
        let flagged = guard::dangerous(command);
        match flagged.first() {
            Some(description) => (
                "ask-approval",
                Some(description.clone()),
                format!(
                    "matches a dangerous-command pattern; the runtime would raise an interactive approval prompt (pattern key: {})",
                    py_repr(description)
                ),
            ),
            None => (
                "allow",
                None,
                "no guard matched; would run without a prompt".to_owned(),
            ),
        }
    };
    let (code, verdict) = match label {
        "allow" => (0, Verdict::Allow),
        "ask-approval" => (2, Verdict::Ask),
        _ => (3, Verdict::Deny),
    };
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "command": command,
                "env_type": env_type,
                "verdict": label,
                "exit_code": code,
                "rule": rule,
                "detail": detail,
                "normalized_variants": variants,
            }))?
        );
    } else {
        println!("command : {command}");
        println!("env-type: {env_type}");
        println!("verdict : {label}  (exit {code})");
        if let Some(rule) = &rule {
            println!("rule    : {rule}");
        }
        if !detail.is_empty() {
            println!("detail  : {detail}");
        }
        println!("normalized trace (variants the detectors evaluated):");
        for variant in &variants {
            println!("  - {variant}");
        }
    }
    Ok(verdict)
}

fn yolo_enabled(root: &Path) -> bool {
    hermes_config::credentials::ProfileEnv::load(root)
        .resolve("HERMES_YOLO_MODE", |name| std::env::var(name).ok())
        .is_some_and(|value| {
            matches!(
                value.trim().to_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
}
