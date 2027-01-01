//! `hermes curator <subcommand>` — local curator state, provenance, locks, archive/restore,
//! prune, audit ledger and ledger rollback.
//!
//! Mirrors upstream `hermes_cli/curator.py`: status, usage, pin/unpin, lock/unlock,
//! list-unmanaged, adopt, archive/restore, list-archived, prune, purge, pause/resume, ledger
//! list/compact/rollback, whole-tree backup snapshots/rollback and the review pass (`run`).

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::Value;

use hermes_tools::{skill_ledger, skill_usage};

fn confirm(prompt: &str, cancel: &str, eof_prefix: &str) -> bool {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    if io::stdin().read_line(&mut line).is_err() {
        print!("{eof_prefix}");
        println!("{cancel}");
        return false;
    }
    if matches!(line.trim().to_lowercase().as_str(), "y" | "yes") {
        true
    } else {
        println!("{cancel}");
        false
    }
}

fn parse_ts(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let raw = value?.as_str()?;
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|parsed| parsed.with_timezone(&Utc))
}

fn fmt_ts(value: Option<&Value>) -> String {
    let Some(value) = value else {
        return "never".to_owned();
    };
    if value.is_null() {
        return "never".to_owned();
    }
    let Some(raw) = value.as_str() else {
        return value.to_string();
    };
    if raw.is_empty() {
        return "never".to_owned();
    }
    let Some(parsed) = parse_ts(Some(value)) else {
        return raw.to_owned();
    };
    let secs = (Utc::now() - parsed).num_seconds().max(0);
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    }
}

fn config(profile: &Path) -> Value {
    hermes_config::skills::read_skills_config(profile)
}

fn curator_config(profile: &Path) -> Value {
    config(profile)
        .get("curator")
        .cloned()
        .unwrap_or(Value::Null)
}

fn cfg_i64(value: &Value, key: &str, default: i64) -> i64 {
    cfg_i64_unclamped(value, key)
        .filter(|number| *number >= 1)
        .unwrap_or(default)
}

fn cfg_i64_unclamped(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(|item| match item {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    })
}

fn cfg_bool(value: &Value, key: &str, default: bool) -> bool {
    match value.get(key) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => default,
        },
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        _ => default,
    }
}

fn state_path(profile: &Path) -> std::path::PathBuf {
    profile.join("skills").join(".curator_state")
}

fn load_state(profile: &Path) -> Value {
    let base = serde_json::json!({
        "last_run_at": null,
        "last_run_duration_seconds": null,
        "last_run_summary": null,
        "last_run_report_path": null,
        "last_report_path": null,
        "paused": false,
        "run_count": 0,
    });
    let Ok(text) = std::fs::read_to_string(state_path(profile)) else {
        return base;
    };
    let parsed: Value =
        serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or(Value::Null);
    match parsed {
        Value::Object(mut map) => {
            let mut merged = base.as_object().cloned().unwrap_or_default();
            for key in merged.keys().cloned().collect::<Vec<_>>() {
                if let Some(value) = map.remove(&key) {
                    merged.insert(key, value);
                }
            }
            Value::Object(merged)
        }
        _ => base,
    }
}

fn save_state(profile: &Path, state: &Value) -> bool {
    let path = state_path(profile);
    let Some(parent) = path.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let Ok(text) = serde_json::to_string_pretty(state) else {
        return false;
    };
    let Ok(mut temp) = tempfile::NamedTempFile::new_in(parent) else {
        return false;
    };
    temp.write_all(text.as_bytes())
        .and_then(|()| temp.write_all(b"\n"))
        .is_ok()
        && temp.persist(&path).is_ok()
}

fn print_skill_rows(title: &str, rows: &[serde_json::Map<String, Value>]) {
    println!("\n{title}:");
    for row in rows {
        let name = row.get("name").and_then(Value::as_str).unwrap_or("?");
        println!(
            "  {:<40}  activity={:>3}  use={:>3}  view={:>3}  patches={:>3}  last_activity={}",
            name,
            row.get("activity_count")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            row.get("use_count").and_then(Value::as_i64).unwrap_or(0),
            row.get("view_count").and_then(Value::as_i64).unwrap_or(0),
            row.get("patch_count").and_then(Value::as_i64).unwrap_or(0),
            fmt_ts(row.get("last_activity_at"))
        );
    }
}

fn print_unmanaged_summary(profile: &Path) {
    let rows = skill_usage::unmanaged_report(profile);
    if rows.is_empty() {
        return;
    }
    let legacy = rows
        .iter()
        .filter(|row| row.get("has_provenance_key") != Some(&Value::Bool(true)))
        .count();
    let foreground = rows.len() - legacy;
    println!("\nunmanaged (no provenance marker): {} total", rows.len());
    println!("  pre-dates marker    {legacy}");
    println!("  foreground-created  {foreground}");
    println!("  never auto-staled or archived — `hermes curator adopt <name>` hands one over");
}

pub fn status(profile: &Path) -> i32 {
    let curator = curator_config(profile);
    let state = load_state(profile);
    let paused = cfg_bool(&state, "paused", false);
    let enabled = cfg_bool(&curator, "enabled", true);
    let status_line = if paused {
        "PAUSED"
    } else if enabled {
        "ENABLED"
    } else {
        "DISABLED"
    };
    println!("curator: {status_line}");
    println!(
        "  runs:           {}",
        state.get("run_count").and_then(Value::as_i64).unwrap_or(0)
    );
    println!("  last run:       {}", fmt_ts(state.get("last_run_at")));
    let summary = state
        .get("last_run_summary")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .unwrap_or("(none)");
    let mut lines = summary.lines();
    if let Some(first) = lines.next() {
        println!("  last summary:   {first}");
        for line in lines {
            println!("                  {line}");
        }
    }
    if let Some(report) = state
        .get("last_report_path")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        let missing = if Path::new(report).exists() {
            ""
        } else {
            " (missing)"
        };
        println!("  last report:    {report}{missing}");
    }
    let hours = cfg_i64(&curator, "interval_hours", 168);
    let interval = if hours % 24 == 0 && hours >= 24 {
        format!("{}d", hours / 24)
    } else {
        format!("{hours}h")
    };
    println!("  interval:       every {interval}");
    println!(
        "  stale after:    {}d unused",
        cfg_i64(&curator, "stale_after_days", 14)
    );
    println!(
        "  archive after:  {}d unused",
        cfg_i64(&curator, "archive_after_days", 30)
    );
    let consolidate = cfg_bool(&curator, "consolidate", false);
    println!(
        "  consolidate:    {}{}",
        if consolidate { "on" } else { "off" },
        if consolidate {
            ""
        } else {
            " (prune-only; LLM merge pass opt-in)"
        }
    );
    if let Ok(locked) = skill_usage::locked_skill_names(profile, false)
        && !locked.is_empty()
    {
        println!(
            "\nlocked ({}): {}  (the agent cannot change these; `hermes curator unlock <skill>` lifts it)",
            locked.len(),
            locked.join(", ")
        );
    }
    let rows = skill_usage::curated_report(profile);
    if rows.is_empty() {
        println!("\nno curator-managed skills");
        print_unmanaged_summary(profile);
        return 0;
    }
    let mut by_state: std::collections::BTreeMap<String, Vec<&serde_json::Map<String, Value>>> =
        std::collections::BTreeMap::new();
    let mut pinned = Vec::new();
    let mut provenance = Vec::new();
    for row in &rows {
        let state_name = row
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("active")
            .to_owned();
        by_state.entry(state_name).or_default().push(row);
        if row.get("pinned").and_then(Value::as_bool) == Some(true)
            && let Some(name) = row.get("name").and_then(Value::as_str)
        {
            pinned.push(name.to_owned());
        }
        if let Some(origin) = row.get("provenance").and_then(Value::as_str) {
            provenance.push(origin.to_owned());
        }
    }
    let agent = provenance.iter().filter(|p| *p == "agent").count();
    let bundled = provenance.iter().filter(|p| *p == "bundled").count();
    println!(
        "\ncurator-managed skills: {} total  (agent-created={agent}  bundled={bundled})",
        rows.len()
    );
    for name in ["active", "stale", "archived"] {
        println!("  {:<10} {}", name, by_state.get(name).map_or(0, Vec::len));
    }
    if !pinned.is_empty() {
        println!("\npinned ({}): {}", pinned.len(), pinned.join(", "));
    }
    print_unmanaged_summary(profile);
    let Some(active) = by_state.get("active") else {
        return 0;
    };
    let mut recency: Vec<&serde_json::Map<String, Value>> = active.clone();
    recency.sort_by_key(|row| {
        row.get("last_activity_at")
            .and_then(Value::as_str)
            .or_else(|| row.get("created_at").and_then(Value::as_str))
            .unwrap_or("")
            .to_owned()
    });
    let owned: Vec<serde_json::Map<String, Value>> =
        recency.iter().take(5).map(|row| (*row).clone()).collect();
    print_skill_rows("least recently active (top 5)", &owned);
    let freq = |row: &&serde_json::Map<String, Value>| {
        (
            row.get("activity_count")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            row.get("last_activity_at")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        )
    };
    let mut most: Vec<&serde_json::Map<String, Value>> = active.clone();
    most.sort_by_key(freq);
    most.reverse();
    most.truncate(5);
    if most
        .first()
        .and_then(|row| row.get("activity_count"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
        > 0
    {
        print_skill_rows(
            "most active (top 5)",
            &most.iter().map(|row| (*row).clone()).collect::<Vec<_>>(),
        );
    }
    let mut least: Vec<&serde_json::Map<String, Value>> = active.clone();
    least.sort_by_key(freq);
    least.truncate(5);
    print_skill_rows(
        "least active (top 5)",
        &least.iter().map(|row| (*row).clone()).collect::<Vec<_>>(),
    );
    0
}

pub async fn usage(profile: &Path, sort: &str, provenance: Option<&str>, json: bool) -> i32 {
    let plugin_host = match hermes_tools::plugins::PluginHost::load_profile(profile).await {
        Ok(host) => Some(std::sync::Arc::new(host)),
        Err(_) => None,
    };
    let plugin_skills: Vec<String> = match &plugin_host {
        Some(host) => host
            .skill_registrations()
            .await
            .into_iter()
            .map(|skill| skill.qualified_name)
            .collect(),
        None => Vec::new(),
    };
    let mut rows = skill_usage::usage_report_with_plugin_skills(profile, &plugin_skills);
    if let Some(host) = plugin_host {
        host.shutdown().await;
    }
    if let Some(filter) = provenance {
        rows.retain(|row| row.get("provenance").and_then(Value::as_str) == Some(filter));
    }
    match sort {
        "name" => rows.sort_by_key(|row| {
            row.get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        }),
        "recent" => {
            rows.sort_by_key(|row| {
                row.get("last_activity_at")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            });
            rows.reverse();
        }
        _ => {
            rows.sort_by_key(|row| {
                (
                    row.get("activity_count")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    row.get("last_activity_at")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                )
            });
            rows.reverse();
        }
    }
    if json {
        let values: Vec<Value> = rows.into_iter().map(Value::Object).collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&values).unwrap_or_else(|_| "[]".to_owned())
        );
        return 0;
    }
    if rows.is_empty() {
        println!("curator: no skills found");
        return 0;
    }
    let prov: Vec<&str> = rows
        .iter()
        .filter_map(|row| row.get("provenance").and_then(Value::as_str))
        .collect();
    let count = |origin: &str| prov.iter().filter(|item| **item == origin).count();
    println!(
        "skills: {} total  (agent={}  bundled={}  hub={}  external={}  plugin={})",
        rows.len(),
        count("agent"),
        count("bundled"),
        count("hub"),
        count("external"),
        count("plugin")
    );
    println!(
        "  {:<40}  {:<8}  {:>4}  {:>4}  {:>5}  {:>4}  last_activity",
        "skill", "origin", "use", "view", "patch", "act"
    );
    for row in rows {
        let name = row.get("name").and_then(Value::as_str).unwrap_or("");
        println!(
            "  {:<40}  {:<8}  {:>4}  {:>4}  {:>5}  {:>4}  {}",
            name.chars().take(40).collect::<String>(),
            row.get("provenance")
                .and_then(Value::as_str)
                .unwrap_or("agent"),
            row.get("use_count").and_then(Value::as_i64).unwrap_or(0),
            row.get("view_count").and_then(Value::as_i64).unwrap_or(0),
            row.get("patch_count").and_then(Value::as_i64).unwrap_or(0),
            row.get("activity_count")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            fmt_ts(row.get("last_activity_at"))
        );
    }
    0
}

fn set_pin(profile: &Path, skill: &str, pinned: bool) -> i32 {
    let not_agent = if pinned {
        "cannot pin (only agent-created skills participate in curation)"
    } else {
        "there's nothing to unpin (curator only tracks agent-created skills)"
    };
    let not_eligible = if pinned {
        format!(
            "could not pin '{skill}' — the skill is not curation-eligible (protected built-in or external), or skills/.usage.json is damaged or not writable. `hermes curator list-unmanaged` shows which skills the curator tracks."
        )
    } else {
        format!(
            "could not unpin '{skill}' — the skill is not curation-eligible (protected built-in or external), or skills/.usage.json is damaged or not writable."
        )
    };
    let unmanaged = if pinned {
        format!(
            "pinned '{skill}' (recorded; this skill is unmanaged — auto-transitions never consider it. Run `hermes curator adopt {skill}` to put it under curator management)"
        )
    } else {
        format!(
            "unpinned '{skill}' (recorded; this skill is unmanaged — it was never under auto-transitions to begin with)"
        )
    };
    let done = if pinned {
        format!("pinned '{skill}' (will bypass auto-transitions)")
    } else {
        format!("unpinned '{skill}'")
    };
    if !skill_usage::is_agent_created(profile, skill) {
        println!("curator: '{skill}' is bundled or hub-installed — {not_agent}");
        return 1;
    }
    if !skill_usage::set_pinned(profile, skill, pinned) {
        println!("curator: {not_eligible}");
        return 1;
    }
    if !skill_usage::is_curator_managed(profile, skill) {
        println!("curator: {unmanaged}");
        return 0;
    }
    println!("curator: {done}");
    0
}

pub fn pin(profile: &Path, skill: &str) -> i32 {
    set_pin(profile, skill, true)
}

pub fn unpin(profile: &Path, skill: &str) -> i32 {
    set_pin(profile, skill, false)
}

pub fn lock(profile: &Path, skill: &str, locked: bool) -> i32 {
    let verb = if locked { "lock" } else { "unlock" };
    let Some(existing) = skill_usage::find_local_skill_dir(profile, skill)
        .or_else(|| skill_usage::find_external_skill_dir(profile, skill))
    else {
        println!(
            "curator: no skill named '{skill}' in the active profile — nothing to {verb}. `hermes skills list` shows the names."
        );
        return 1;
    };
    let key = existing
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(skill)
        .to_owned();
    if !skill_usage::set_locked(profile, &key, locked) {
        println!(
            "curator: could not record the {verb} for '{key}': skills/.usage.json is damaged or not writable. Repair it or move it aside."
        );
        return 1;
    }
    if locked {
        println!(
            "curator: locked '{key}'. The agent can no longer change it: skill_manage, write_file, patch and terminal refuse, in normal turns and the background passes alike, and the curator won't archive it. It stays readable and auto-loadable, and you can still edit it yourself. Unlock with `hermes curator unlock {key}`."
        );
    } else {
        println!("curator: unlocked '{key}'. The agent may edit it again.");
    }
    0
}

pub fn list_unmanaged(profile: &Path) -> i32 {
    let rows = skill_usage::unmanaged_report(profile);
    if rows.is_empty() {
        println!("curator: no unmanaged skills — every eligible skill is managed");
        return 0;
    }
    println!("unmanaged skills ({}):", rows.len());
    let mut rows = rows;
    rows.sort_by_key(|row| {
        row.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    });
    for row in rows {
        let name = row.get("name").and_then(Value::as_str).unwrap_or("?");
        let why = if row.get("has_provenance_key") == Some(&Value::Bool(true)) {
            format!(
                "created_by:{}",
                row.get("created_by")
                    .map(render_why)
                    .unwrap_or_else(|| "null".to_owned())
            )
        } else {
            "no marker".to_owned()
        };
        println!(
            "  {:<44} activity={:>4}  last_activity={:<14}  ({why})",
            name,
            row.get("activity_count")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            fmt_ts(row.get("last_activity_at"))
        );
    }
    println!(
        "\nadopt one with `hermes curator adopt <name>`, or all with `hermes curator adopt --all-unmanaged`"
    );
    0
}

fn render_why(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".to_owned(),
        other => other.to_string(),
    }
}

pub fn adopt(
    profile: &Path,
    names: &[String],
    all_unmanaged: bool,
    dry_run: bool,
    yes: bool,
) -> i32 {
    if all_unmanaged && !names.is_empty() {
        println!("curator: pass either skill names or --all-unmanaged, not both");
        return 1;
    }
    let names: Vec<String> = if all_unmanaged {
        let list = skill_usage::list_unmanaged_skill_names(profile);
        if list.is_empty() {
            println!("curator: no unmanaged skills to adopt");
            return 0;
        }
        list
    } else {
        names.to_vec()
    };
    if names.is_empty() {
        println!("curator: name a skill to adopt, or pass --all-unmanaged");
        return 1;
    }
    if dry_run {
        println!("curator: would adopt {} skill(s) (dry run):", names.len());
        for name in &names {
            println!("  + {name}");
        }
        return 0;
    }
    if all_unmanaged
        && !yes
        && !confirm(
            &format!(
                "curator: adopt {} unmanaged skill(s) into curator management?\n  they become eligible for automatic staleness + archival\n  proceed? [y/N] ",
                names.len()
            ),
            "curator: aborted",
            "",
        )
    {
        return 1;
    }
    let mut failed = 0;
    for name in &names {
        let (ok, message) = skill_usage::adopt_skill(profile, name);
        println!("curator: {message}");
        if !ok {
            failed += 1;
        }
    }
    if names.len() > 1 {
        println!("curator: adopted {}/{}", names.len() - failed, names.len());
    }
    if failed > 0 { 1 } else { 0 }
}

pub fn archive(profile: &Path, skill: &str) -> i32 {
    if skill_usage::get_record(profile, skill)
        .get("pinned")
        .is_some_and(|value| value.as_bool() == Some(true))
    {
        println!("curator: '{skill}' is pinned — unpin first with `hermes curator unpin {skill}`");
        return 1;
    }
    let (ok, message) =
        skill_ledger::with_actor("user", || skill_usage::archive_skill(profile, skill));
    println!("curator: {message}");
    if ok { 0 } else { 1 }
}

pub fn restore(profile: &Path, skill: &str) -> i32 {
    let (ok, message) =
        skill_ledger::with_actor("user", || skill_usage::restore_skill(profile, skill));
    println!("curator: {message}");
    if ok { 0 } else { 1 }
}

pub fn list_archived(profile: &Path) -> i32 {
    let names = skill_usage::list_archived_skill_names(profile);
    if names.is_empty() {
        println!("curator: no archived skills");
    } else {
        for name in names {
            println!("{name}");
        }
    }
    0
}

fn idle_days(row: &serde_json::Map<String, Value>) -> Option<i64> {
    let when = [row.get("last_activity_at"), row.get("created_at")]
        .into_iter()
        .flatten()
        .find_map(|value| parse_ts(Some(value)))?;
    Some((Utc::now() - when).num_days().max(0))
}

pub fn prune(profile: &Path, days: Option<i64>, dry_run: bool, yes: bool) -> i32 {
    let days = days.unwrap_or_else(|| cfg_i64(&curator_config(profile), "archive_after_days", 30));
    if days < 1 {
        eprintln!("curator: --days must be >= 1 (got {days})");
        return 2;
    }
    let mut candidates: Vec<(String, i64)> = skill_usage::curated_report(profile)
        .into_iter()
        .filter(|row| {
            row.get("pinned").and_then(Value::as_bool) != Some(true)
                && row.get("state").and_then(Value::as_str) != Some(skill_usage::STATE_ARCHIVED)
        })
        .filter_map(|row| {
            let idle = idle_days(&row)?;
            let name = row.get("name").and_then(Value::as_str)?.to_owned();
            (idle >= days).then_some((name, idle))
        })
        .collect();
    if candidates.is_empty() {
        println!("curator: nothing to prune (no unpinned skills idle >= {days}d)");
        return 0;
    }
    candidates.sort_by_key(|(_, idle)| -*idle);
    println!("curator: {} skill(s) idle >= {days}d:", candidates.len());
    for (name, idle) in &candidates {
        println!("  {:<40} idle {idle}d", name);
    }
    if dry_run {
        println!("\n(dry run — no changes made)");
        return 0;
    }
    if !yes
        && !confirm(
            &format!("\nArchive {} skill(s)? [y/N] ", candidates.len()),
            "curator: aborted",
            "",
        )
    {
        return 1;
    }
    let results: Vec<(String, bool, String)> = candidates
        .iter()
        .map(|(name, _)| {
            let (ok, message) =
                skill_ledger::with_actor("user", || skill_usage::archive_skill(profile, name));
            (name.clone(), ok, message)
        })
        .collect();
    let failures: Vec<&(String, bool, String)> = results.iter().filter(|(_, ok, _)| !ok).collect();
    println!(
        "\ncurator: archived {}/{}",
        results.len() - failures.len(),
        candidates.len()
    );
    if !failures.is_empty() {
        println!("failures:");
        for (name, _, message) in &failures {
            println!("  {name}: {message}");
        }
        return 1;
    }
    0
}

/// `hermes curator purge`: explicitly delete archived skills older than `curator.archive_ttl_days`
/// (or `--days N`). Each purged skill is captured in the audit ledger as a `purge` row with
/// before-blobs so even a purge is rollback-able; never runs automatically.
pub fn purge(profile: &Path, days: Option<i64>, dry_run: bool, yes: bool) -> i32 {
    let ttl_days = days.unwrap_or_else(|| {
        cfg_i64_unclamped(&curator_config(profile), "archive_ttl_days").unwrap_or(0)
    });
    if ttl_days <= 0 {
        println!(
            "curator: purge disabled (curator.archive_ttl_days is 0). Set the config key or pass --days N to purge archives older than N days."
        );
        return 1;
    }
    let archive_root = skill_usage::archive_dir(profile);
    if !archive_root.exists() {
        println!("curator: no archive directory \u{2014} nothing to purge.");
        return 0;
    }
    let cutoff = Utc::now() - chrono::Duration::days(ttl_days);
    let usage = skill_usage::load_usage(profile);
    let Ok(entries) = std::fs::read_dir(&archive_root) else {
        println!("curator: no archive directory \u{2014} nothing to purge.");
        return 0;
    };
    let mut candidates: Vec<(PathBuf, String)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_symlink() || !metadata.is_dir() {
            continue;
        }
        let dir_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_owned();
        if dir_name.is_empty() {
            continue;
        }
        // Usage records are keyed by the SKILL.md frontmatter name; older archives were
        // flattened under the directory name, so look up by the parsed name.
        let skill_name = skill_usage::read_skill_name(&path.join("SKILL.md"), &dir_name);
        let record = usage
            .get(&skill_name)
            .and_then(Value::as_object)
            .filter(|record| {
                record.get("state").and_then(Value::as_str) == Some(skill_usage::STATE_ARCHIVED)
            });
        let archived_at = record
            .and_then(|record| record.get("archived_at"))
            .and_then(|value| parse_ts(Some(value)));
        let dir_mtime = metadata.modified().ok().map(chrono::DateTime::<Utc>::from);
        // Never purge before either the usage record or the directory mtime says it is old.
        let timestamp = match (archived_at, dir_mtime) {
            (Some(archived), Some(modified)) => Some(archived.max(modified)),
            (Some(archived), None) => Some(archived),
            (None, Some(modified)) => Some(modified),
            (None, None) => None,
        };
        if timestamp.is_some_and(|timestamp| timestamp < cutoff) {
            candidates.push((path, dir_name));
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    if candidates.is_empty() {
        println!("curator: no archived skills older than {ttl_days}d.");
        return 0;
    }
    println!("Archived skills older than {ttl_days}d:");
    for (_, name) in &candidates {
        println!("  {name}");
    }
    if dry_run {
        println!("(dry run \u{2014} nothing deleted)");
        return 0;
    }
    if !yes
        && !confirm(
            &format!(
                "Permanently delete {} archived skill(s)? [y/N] ",
                candidates.len()
            ),
            "curator: cancelled",
            "",
        )
    {
        return 1;
    }
    let mut purged = 0usize;
    for (path, name) in &candidates {
        let before = skill_ledger::capture_before(profile, Some(path), true, Some(name));
        if let Err(error) = std::fs::remove_dir_all(path) {
            println!("curator: failed to purge {name}: {error}");
            continue;
        }
        skill_ledger::append_entry_with_actor(
            profile,
            "purge",
            name,
            before.unwrap_or_default(),
            Vec::new(),
            Some(serde_json::json!({"ttl_days": ttl_days})),
            Some("user"),
        );
        purged += 1;
    }
    println!("curator: purged {purged} archived skill(s). Ledger entries recorded.");
    0
}

pub fn ledger(profile: &Path, skill: Option<&str>, limit: usize, compact: bool) -> i32 {
    if compact {
        let (entries, before, after) = skill_ledger::compact_ledger(profile);
        let (blobs, freed) = skill_ledger::gc_blobs(profile);
        println!(
            "curator: ledger compacted — {entries} entries, {:.1} MB → {:.1} MB; {blobs} unreferenced blob(s) removed ({:.1} MB)",
            before as f64 / 1_048_576.0,
            after as f64 / 1_048_576.0,
            freed as f64 / 1_048_576.0
        );
        return 0;
    }
    let rows = skill_ledger::list_entries(profile, skill, Some(limit.max(1)));
    if rows.is_empty() {
        println!("curator: ledger is empty (or skills.ledger is disabled).");
        return 0;
    }
    println!(
        "{:<14} {:<12} {:<8} {:<12} skill",
        "id", "when", "actor", "action"
    );
    for row in rows {
        let evidence = row.get("evidence").cloned().unwrap_or(Value::Null);
        let extra = if let Some(absorbed) = evidence.get("absorbed_into").and_then(Value::as_str)
            && !absorbed.is_empty()
        {
            format!("  → absorbed into '{absorbed}'")
        } else if let Some(target) = evidence.get("rollback_target").and_then(Value::as_str) {
            format!("  → rollback of {target}")
        } else {
            String::new()
        };
        println!(
            "{:<14} {:<12} {:<8} {:<12} {}{}",
            row.get("id").and_then(Value::as_str).unwrap_or("?"),
            fmt_ts(row.get("ts")),
            row.get("actor").and_then(Value::as_str).unwrap_or("?"),
            row.get("action").and_then(Value::as_str).unwrap_or("?"),
            row.get("skill").and_then(Value::as_str).unwrap_or("?"),
            extra
        );
    }
    println!(
        "\nRoll back a single mutation with `hermes curator rollback <id>`; whole-tree snapshots remain available via `hermes curator rollback --list`."
    );
    0
}

pub fn rollback_entry(profile: &Path, entry_id: &str, yes: bool) -> i32 {
    let Some(entry) = skill_ledger::get_entry(profile, entry_id) else {
        println!(
            "curator: no ledger entry '{entry_id}'. See `hermes curator ledger` for entry ids, or use `--id <snapshot>` for whole-tree snapshot rollback."
        );
        return 1;
    };
    println!("Rollback target: ledger entry {entry_id}");
    println!(
        "  action: {}",
        entry.get("action").and_then(Value::as_str).unwrap_or("?")
    );
    println!(
        "  skill:  {}",
        entry.get("skill").and_then(Value::as_str).unwrap_or("?")
    );
    println!(
        "  actor:  {}",
        entry.get("actor").and_then(Value::as_str).unwrap_or("?")
    );
    println!(
        "  when:   {}",
        entry.get("ts").and_then(Value::as_str).unwrap_or("?")
    );
    let touched: std::collections::BTreeSet<String> = ["before", "after"]
        .into_iter()
        .flat_map(|section| {
            entry
                .get(section)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| item.get("path").and_then(Value::as_str))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect();
    println!("  files:  {}", touched.len());
    if !yes
        && !confirm(
            "Restore this mutation's before-state? [y/N] ",
            "curator: cancelled",
            "",
        )
    {
        return 1;
    }
    let (ok, message) = skill_ledger::rollback_entry(profile, entry_id);
    if ok {
        println!("curator: {message}");
        0
    } else {
        println!("curator: rollback failed — {message}");
        1
    }
}

pub fn set_paused(profile: &Path, paused: bool) -> i32 {
    let mut state = load_state(profile);
    if let Some(object) = state.as_object_mut() {
        object.insert("paused".into(), Value::Bool(paused));
    } else {
        state = serde_json::json!({"paused": paused});
    }
    if !save_state(profile, &state) {
        println!("curator: could not write curator state");
        return 1;
    }
    println!("curator: {}", if paused { "paused" } else { "resumed" });
    0
}

pub async fn run(
    profile: &Path,
    dry_run: bool,
    synchronous: bool,
    background: bool,
    consolidate: bool,
) -> i32 {
    if !hermes_tools::curator::is_enabled(profile) {
        println!("curator: disabled via config; enable with `curator.enabled: true`");
        return 1;
    }
    let plugin_host = match hermes_tools::plugins::PluginHost::load_profile(profile).await {
        Ok(host) => Some(std::sync::Arc::new(host)),
        Err(error) => {
            eprintln!("warning: plugin host discovery failed: {error}");
            None
        }
    };
    let _subscription = plugin_host.as_ref().map(|host| {
        crate::plugin_lifecycle::subscribe_skill_lifecycle(std::sync::Arc::clone(host))
    });
    println!(
        "{}",
        if dry_run {
            "curator: running DRY-RUN (report only, no mutations)..."
        } else {
            "curator: running review pass..."
        }
    );
    let config_consolidate = hermes_tools::curator::get_consolidate(profile);
    if !consolidate && !config_consolidate {
        println!(
            "curator: consolidation is off — running prune-only (deterministic stale/archive). Pass --consolidate or set `curator.consolidate: true` to enable the LLM merge pass."
        );
    }
    let options = hermes_tools::curator::CuratorRunOptions {
        dry_run,
        consolidate: if consolidate { Some(true) } else { None },
    };
    let use_background = background && !synchronous;
    let result = if use_background {
        let runner: Arc<dyn hermes_tools::curator::CuratorReviewRunner> = Arc::new(
            hermes_tools::curator_runner::AuxiliaryCuratorRunner::new(profile),
        );
        hermes_tools::curator::run_curator_review_background(
            profile,
            &options,
            Some(runner),
            &hermes_tools::curator::ThreadCuratorSpawner,
        )
    } else {
        let runner = hermes_tools::curator_runner::AuxiliaryCuratorRunner::new(profile);
        hermes_tools::curator::run_curator_review(profile, &options, Some(&runner))
    };
    if let Some(snapshot) = &result.snapshot {
        println!("curator: snapshot created at {}", snapshot.display());
    }
    let auto = &result.auto_transitions;
    if dry_run {
        println!(
            "auto (preview): {} candidate skill(s) — no transitions applied in dry-run",
            auto.get("checked").and_then(Value::as_i64).unwrap_or(0)
        );
    } else {
        println!(
            "auto: checked={} stale={} archived={} reactivated={}",
            auto.get("checked").and_then(Value::as_i64).unwrap_or(0),
            auto.get("marked_stale")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            auto.get("archived").and_then(Value::as_i64).unwrap_or(0),
            auto.get("reactivated").and_then(Value::as_i64).unwrap_or(0)
        );
    }
    if result.background {
        println!("curator: llm pass running in background — check `hermes curator status` later");
        if dry_run {
            println!(
                "dry-run: no changes applied. When the report lands, read it with `hermes curator status` and run `hermes curator run` (no flag) to apply."
            );
        }
    } else {
        for line in result.final_summary.lines() {
            println!("curator: {line}");
        }
        if let Some(report_dir) = &result.report_dir {
            println!("curator: report written to {}", report_dir.display());
        }
    }
    if let Some(host) = &plugin_host
        && !result.background
    {
        crate::plugin_lifecycle::notify_post_curator_run(
            host,
            result.report_dir.as_deref(),
            dry_run,
        )
        .await;
    }
    if let Some(host) = plugin_host {
        host.shutdown().await;
    }
    0
}

pub fn backup(profile: &Path, reason: Option<&str>) -> i32 {
    if !hermes_tools::curator_backup::is_enabled(profile) {
        println!(
            "curator: backups are disabled via config (`curator.backup.enabled: false`); re-enable to snapshot"
        );
        return 1;
    }
    let Some(snapshot) =
        hermes_tools::curator_backup::snapshot_skills(profile, reason.unwrap_or("manual"))
    else {
        println!("curator: snapshot failed — check logs (backup disabled or IO error)");
        return 1;
    };
    println!("curator: snapshot created at {}", snapshot.display());
    0
}

pub fn list_backups(profile: &Path) -> i32 {
    println!(
        "{}",
        hermes_tools::curator_backup::summarize_backups(profile)
    );
    0
}

pub fn rollback_snapshot(profile: &Path, backup_id: Option<&str>, yes: bool) -> i32 {
    let Some(target) = hermes_tools::curator_backup::resolve_backup(profile, backup_id) else {
        if hermes_tools::curator_backup::list_backups(profile).is_empty() {
            println!(
                "curator: no snapshots exist yet. Take one with `hermes curator backup` or wait for the next curator run."
            );
        } else {
            println!(
                "curator: no snapshot matching {}.",
                backup_id
                    .map(|id| format!("id {id:?}"))
                    .unwrap_or_else(|| "your query".to_owned())
            );
            println!("Available:");
            println!(
                "{}",
                hermes_tools::curator_backup::summarize_backups(profile)
            );
        }
        return 1;
    };
    let id = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("?")
        .to_owned();
    let manifest = hermes_tools::curator_backup::read_backup_manifest(&target);
    println!("Rollback target: {id}");
    if !manifest.is_null() {
        println!(
            "  reason:      {}",
            manifest
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("?")
        );
        println!(
            "  created_at:  {}",
            manifest
                .get("created_at")
                .and_then(Value::as_str)
                .unwrap_or("?")
        );
        println!(
            "  skill files: {}",
            manifest
                .get("skill_files")
                .and_then(Value::as_i64)
                .unwrap_or(0)
        );
        if let Some(cron) = manifest.get("cron_jobs").and_then(Value::as_object) {
            if cron.get("backed_up").and_then(Value::as_bool) == Some(true) {
                println!(
                    "  cron jobs:   {} (will be restored for skill-link fields only)",
                    cron.get("jobs_count").and_then(Value::as_i64).unwrap_or(0)
                );
            } else {
                println!(
                    "  cron jobs:   not in snapshot ({})",
                    cron.get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("not captured")
                );
            }
        }
    }
    println!(
        "\nThis will replace the current skills tree (a safety snapshot of the current state is taken first so this is undoable). Cron jobs that still exist will have their skills/skill fields restored from the snapshot; all other cron fields are left alone."
    );
    if !yes && !confirm("Proceed? [y/N] ", "curator: cancelled", "") {
        return 1;
    }
    let (ok, message, _) = hermes_tools::curator_backup::rollback(profile, Some(&id));
    if ok {
        println!("curator: {message}");
        0
    } else {
        println!("curator: rollback failed — {message}");
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_ts_handles_none_and_recent_iso() {
        assert_eq!(fmt_ts(None), "never");
        assert_eq!(fmt_ts(Some(&Value::Null)), "never");
        let now = Utc::now().to_rfc3339();
        assert!(fmt_ts(Some(&Value::String(now))).ends_with("ago"));
    }

    #[test]
    fn state_round_trip_pauses_and_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        assert_eq!(set_paused(profile, true), 0);
        assert_eq!(load_state(profile)["paused"], true);
        assert_eq!(set_paused(profile, false), 0);
        assert_eq!(load_state(profile)["paused"], false);
    }
}
