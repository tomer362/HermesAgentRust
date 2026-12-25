//! `hermes approvals test` — dry-run the approval verdict for a command.
//!
//! Ports upstream `hermes_cli/approvals_test.py::evaluate_command`: the container-skip gate,
//! hardline blocklist, full sudo-stdin command-position guard, `approvals.deny` rules (with the
//! executable projections, heredoc/carrier handling and work bound), the yolo / `approvals.mode:
//! off` bypass (including a profile `.env` `HERMES_YOLO_MODE` and the parser-budget
//! scan-incomplete refusal), the permanent `command_allowlist` and dangerous-pattern detection,
//! with upstream's verdicts, exit codes and text/JSON layout.

use std::path::Path;

use anyhow::{Context, Result};
use hermes_config::approval::{ApprovalMode, ApprovalPolicy, parse_command_allowlist};
use hermes_tools::profile_config::read_config;
use hermes_tools::terminal::{allowlist, guard, shell};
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

/// Upstream `_match_user_deny_rule`: the first `approvals.deny` glob matching any detection
/// variant or executable projection (case-insensitive). A command whose parser walk cannot read
/// through refuses with the parser-limit description rather than reporting "no rule matched".
fn user_deny_rule(source: &str, command: &str, variants: &[String]) -> Option<String> {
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
    if globs.is_empty() {
        return None;
    }
    if shell::command_parser_limit_exceeded(command) {
        return Some(shell::PARSER_LIMIT_DESCRIPTION.to_owned());
    }
    let (projections, capped) = guard::deny_projections(command);
    if !capped.is_empty() {
        return Some(shell::PARSER_LIMIT_DESCRIPTION.to_owned());
    }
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

/// Evaluate a command without executing, prompting or persisting anything. Mirrors the order of
/// upstream `evaluate_command`: container skip, hardline, sudo-stdin, user deny rules, bypass
/// (with scan-incomplete refusal), permanent allowlist, dangerous-pattern detection.
pub fn test(root: &Path, command: &str, env_type: &str, json_output: bool) -> Result<Verdict> {
    let source = read_config(root)?;
    let policy = ApprovalPolicy::parse(&source).context("parse approval policy")?;
    let rules = parse_command_allowlist(&source).context("parse command allowlist")?;
    let stored_rules: Vec<String> = hermes_sqlite::read_permanent_approvals(root)
        .unwrap_or_default()
        .into_iter()
        .filter(|(tool, _)| tool == "command_allowlist" || tool == "terminal")
        .map(|(_, rule)| rule)
        .collect();
    let variants = guard::detection_variants(command);
    // (verdict label, rule, detail)
    let deny = user_deny_rule(&source, command, &variants);
    let sudo_password = hermes_config::credentials::ProfileEnv::load(root)
        .resolve("SUDO_PASSWORD", |name| std::env::var(name).ok())
        .is_some_and(|value| !value.is_empty());
    let unread = guard::scan_incomplete(command);
    let bypass = policy.mode == ApprovalMode::Off || yolo_enabled(root);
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
    } else if let Some(reason) = match guard::sudo_stdin(command, sudo_password) {
        Ok(Some(description)) | Err(description) => Some(description),
        Ok(None) => None,
    } {
        (
            "hardline-deny",
            Some(reason),
            "sudo stdin guard (unconditional block)".to_owned(),
        )
    } else if let Some(pattern) = deny {
        (
            "user-deny",
            Some(pattern),
            "matches a user-defined approvals.deny rule in config.yaml (blocked even under --yolo / mode=off)".to_owned(),
        )
    } else if unread && bypass {
        (
            "scan-incomplete-deny",
            Some(guard::SCAN_INCOMPLETE.to_owned()),
            "the hardline scan could not read the whole command, so only a human may approve it; --yolo / approvals.mode: off (like cron/-q/unattended contexts) refuse it".to_owned(),
        )
    } else if bypass {
        (
            "allow",
            None,
            "approval bypass active (--yolo or approvals.mode: off); only hardline/deny rules would block".to_owned(),
        )
    } else if !unread && allowlist::allowlist_entry(command, &rules).is_some() {
        (
            "allow",
            None,
            "matches command_allowlist in config.yaml (permanently approved)".to_owned(),
        )
    } else if !unread && allowlist::allowlist_entry(command, &stored_rules).is_some() {
        (
            "allow",
            None,
            "matches command_allowlist or a saved approval grant in the profile approval store (permanently approved)".to_owned(),
        )
    } else {
        let flagged = guard::dangerous(command);
        let pattern = flagged.first().cloned();
        match pattern {
            Some(description) if unread => (
                "ask-approval",
                Some(description),
                "the hardline scan could not read the whole command: the runtime asks a human once (no session/always scope; smart approval does not decide it) and refuses it where no human can answer (cron, -q, unattended platforms)".to_owned(),
            ),
            Some(description) => (
                "ask-approval",
                Some(description.clone()),
                format!(
                    "matches a dangerous-command pattern; the runtime would raise an interactive approval prompt (pattern key: {})",
                    py_repr(&description)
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
