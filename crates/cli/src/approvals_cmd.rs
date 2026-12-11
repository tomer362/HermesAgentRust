//! `hermes approvals test` — dry-run the approval verdict for a command.
//!
//! Ports the guard slice of upstream `hermes_cli/approvals_cmd.py`: hardline blocklist,
//! dangerous-pattern detection, the profile `command_allowlist`, and `approvals.mode: off` /
//! `HERMES_YOLO_MODE` bypass. User deny rules, the normalized-command trace and env-type
//! isolation remain gaps.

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

/// Evaluate a command without executing, prompting or persisting anything. Mirrors the order of
/// upstream `evaluate_command`: container skip, hardline, bypass (yolo / mode off), permanent
/// allowlist, dangerous-pattern detection. Upstream's sudo-stdin guard and `approvals.deny` rules
/// have no runtime counterpart in this port yet.
pub fn test(root: &Path, command: &str, env_type: &str, json_output: bool) -> Result<Verdict> {
    let source = read_config(root)?;
    let policy = ApprovalPolicy::parse(&source).context("parse approval policy")?;
    let rules = parse_command_allowlist(&source).context("parse command allowlist")?;
    let variants = guard::detection_variants(command);
    // (verdict label, rule, detail)
    let (label, rule, detail) = if skips_container_guards(env_type) {
        (
            "allow",
            None,
            format!(
                "env_type '{env_type}' is an isolated container backend; the runtime skips all command guards for it except approvals.deny"
            ),
        )
    } else if let Some(reason) = guard::hardline(command) {
        (
            "hardline-deny",
            Some(reason),
            "matches the hardline blocklist (never bypassable, blocked even under --yolo / approvals.mode=off)".to_owned(),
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
                    "matches a dangerous-command pattern; the runtime would raise an interactive approval prompt (pattern key: {description:?})"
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
