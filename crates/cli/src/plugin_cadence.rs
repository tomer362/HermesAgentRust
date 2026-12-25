//! Plugin updater locks, update-check cadence, receipts and the unattended update-all seam.
//!
//! Mirrors the bounded surfaces of upstream `hermes_cli/plugins_cadence.py`,
//! `hermes_cli/plugins_auto_update.py` and `hermes_cli/plugins_cmd_update_all.py`:
//!
//! * one-updater-per-plugin lock files under `<profile>/cache/plugin-update-locks/<name>.lock`
//!   (a busy lock refuses the second updater without touching the tree);
//! * `plugins.auto_update_check_hours` clock gate + `plugin-update-checks/last-run` marker;
//! * persisted per-plugin check results (`results.json`, with the install fingerprint each row
//!   was checked against) and a `plugin-check` update receipt under `logs/update_receipts/`;
//! * opt-in unattended apply (`plugins.auto_apply`) and `/plugins update` / `/plugins auto-update`
//!   slash actions (including the bounded update-all plan/outcome summary).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use hermes_config::document as doc;
use serde_json::{Map, Value};

use crate::plugin_updates::CheckResult;

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

pub(crate) const HELD_WITH_REF: &str =
    "held with --ref (installed off the catalog pin); `hermes plugins update {name}` moves it";

const MARKERS_DIR: &str = "plugin-update-checks";
const DEFAULT_INTERVAL_HOURS: f64 = 24.0;
const DEFAULT_LOCK_STALE_SECONDS: f64 = 1800.0;
const RECEIPT_KEEP: usize = 20;

pub(crate) fn held_with_ref_message(name: &str) -> String {
    HELD_WITH_REF.replace("{name}", name)
}

/// A catalog install the user put on a commit of their choosing (`install <name> --ref <sha>`:
/// `pinned` with an empty `catalog.pin`). Only an explicit `hermes plugins update <name>` moves it.
pub(crate) fn held_with_ref(record: Option<&Value>) -> bool {
    let Some(record) = record.and_then(Value::as_object) else {
        return false;
    };
    if record.get("pinned").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let Some(block) = record.get("catalog").and_then(Value::as_object) else {
        return false;
    };
    block
        .get("pin")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .is_empty()
}

fn sanitized_lock_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('.').to_owned();
    if cleaned.is_empty() {
        "plugin".to_owned()
    } else {
        cleaned
    }
}

fn lock_stale_seconds() -> f64 {
    std::env::var("HERMES_PLUGIN_UPDATE_LOCK_STALE_SECONDS")
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(DEFAULT_LOCK_STALE_SECONDS)
}

/// One-updater-per-plugin lock file. Held from acquisition until drop; a second updater refuses
/// immediately with the same message upstream raises after its bounded wait.
pub(crate) struct PluginUpdateLock {
    path: PathBuf,
}

impl PluginUpdateLock {
    pub(crate) fn acquire(root: &Path, name: &str) -> Result<Self> {
        let dir = root.join("cache").join("plugin-update-locks");
        fs::create_dir_all(&dir).context("create plugin update lock directory")?;
        let safe = sanitized_lock_name(name);
        let path = dir.join(format!("{safe}.lock"));
        let now = now_epoch();
        for attempt in 0..2 {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    use std::io::Write;
                    let _ = writeln!(file, "{} {now}", std::process::id());
                    return Ok(Self { path });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let age = fs::metadata(&path)
                        .and_then(|metadata| metadata.modified())
                        .ok()
                        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                        .map_or(0.0, |elapsed| now - elapsed.as_secs_f64());
                    if attempt == 0 && age > lock_stale_seconds() {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    bail!(
                        "Plugin '{name}' is already being updated by another Hermes process; nothing was changed. Try again when that update finishes."
                    );
                }
                Err(error) => {
                    return Err(error).context("create plugin update lock");
                }
            }
        }
        bail!(
            "Plugin '{name}' is already being updated by another Hermes process; nothing was changed. Try again when that update finishes."
        )
    }
}

impl Drop for PluginUpdateLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub(crate) fn snapshot_installs(root: &Path) -> Map<String, Value> {
    crate::plugin_store::read_install_metadata(root).unwrap_or_default()
}

fn install_fingerprint(record: Option<&Value>) -> Value {
    let Some(record) = record.and_then(Value::as_object) else {
        return Value::Null;
    };
    serde_json::json!({
        "source": record.get("source").cloned().unwrap_or(Value::Null),
        "revision": record.get("revision").cloned().unwrap_or(Value::Null),
        "pinned": record.get("pinned").and_then(Value::as_bool) == Some(true),
    })
}

fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let temporary = path.with_file_name(format!(
        ".{}.{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("tmp"),
        std::process::id(),
        stamp
    ));
    fs::write(&temporary, bytes)?;
    if fs::rename(&temporary, path).is_err() {
        let _ = fs::remove_file(path);
        fs::rename(&temporary, path)?;
    }
    Ok(())
}

fn markers_dir(root: &Path) -> PathBuf {
    root.join(MARKERS_DIR)
}

fn results_path(root: &Path) -> PathBuf {
    markers_dir(root).join("results.json")
}

/// Persist a completed check so listing surfaces can show updates without a network call. Each
/// row carries the install fingerprint it was checked against. Never raises.
pub(crate) fn record_check_results(
    root: &Path,
    results: &[CheckResult],
    checked_installs: &Map<String, Value>,
) {
    let mut rows = Vec::new();
    for row in results {
        let mut value = row.to_json();
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "checked_install".to_owned(),
                install_fingerprint(checked_installs.get(&row.name)),
            );
        }
        rows.push(value);
    }
    let Ok(text) = serde_json::to_string_pretty(&rows) else {
        return;
    };
    let _ = atomic_write(&results_path(root), format!("{text}\n").as_bytes());
}

fn read_config_value(root: &Path) -> Value {
    let Ok(text) = crate::profiles::read_config(root) else {
        return Value::Object(Map::new());
    };
    if text.trim().is_empty() {
        return Value::Object(Map::new());
    }
    doc::parse_document(&text).unwrap_or_else(|_| Value::Object(Map::new()))
}

/// `plugins.auto_update_check_hours`; 0 disables; default 24.
pub(crate) fn check_interval_hours(root: &Path) -> f64 {
    let config = read_config_value(root);
    let Some(value) = doc::get_path(&config, "plugins.auto_update_check_hours")
        .ok()
        .flatten()
    else {
        return DEFAULT_INTERVAL_HOURS;
    };
    let parsed = value.as_f64().or_else(|| {
        value
            .as_str()
            .and_then(|text| text.trim().parse::<f64>().ok())
    });
    match parsed {
        Some(hours) if hours.is_finite() => hours.max(0.0),
        _ => DEFAULT_INTERVAL_HOURS,
    }
}

pub(crate) fn auto_apply_enabled(root: &Path) -> bool {
    let config = read_config_value(root);
    doc::get_path(&config, "plugins.auto_apply")
        .ok()
        .flatten()
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The clock gate: last-run marker mtime vs the interval.
pub(crate) fn check_due(root: &Path, now: f64, interval_hours: f64) -> bool {
    if interval_hours <= 0.0 {
        return false;
    }
    let marker = markers_dir(root).join("last-run");
    let last = fs::metadata(&marker)
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map_or_else(
            || {
                fs::read_to_string(&marker)
                    .ok()
                    .and_then(|text| text.trim().parse::<f64>().ok())
            },
            |elapsed| Some(elapsed.as_secs_f64()),
        );
    match last {
        None => true,
        Some(last) => (now - last) >= interval_hours * 3600.0,
    }
}

fn utc_now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[allow(clippy::too_many_arguments)]
fn write_plugin_check_receipt(
    root: &Path,
    results: &[CheckResult],
    outcome: &str,
    exit_code: i32,
    warnings: &[String],
    started_at: &str,
) {
    let finished_at = utc_now_iso();
    let checks: Vec<Value> = results.iter().map(CheckResult::to_json).collect();
    let warning_rows: Vec<Value> = warnings
        .iter()
        .map(|message| serde_json::json!({"message": message, "at": finished_at}))
        .collect();
    let receipt = serde_json::json!({
        "schema": 1,
        "kind": "plugin-check",
        "update_id": null,
        "started_at": started_at,
        "finished_at": finished_at,
        "steps": [],
        "venv_rebuild": null,
        "feature_list": null,
        "platform": null,
        "outcome": outcome,
        "exit_code": exit_code,
        "warnings": warning_rows,
        "refusal": null,
        "plugin_checks": checks,
    });
    let dir = root.join("logs").join("update_receipts");
    let Ok(bytes) = serde_json::to_vec_pretty(&receipt) else {
        return;
    };
    let _ = atomic_write(&dir.join("latest.json"), &bytes);
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let name = format!(
        "pm_{}-plugin-check-{}-{}.json",
        stamp,
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    let _ = atomic_write(&dir.join(name), &bytes);
    if let Ok(entries) = fs::read_dir(&dir) {
        let mut receipts: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("pm_") && name.ends_with(".json"))
            })
            .collect();
        receipts.sort();
        if receipts.len() > RECEIPT_KEEP {
            for stale in receipts.iter().take(receipts.len() - RECEIPT_KEEP) {
                let _ = fs::remove_file(stale);
            }
        }
    }
}

static IN_FLIGHT: Mutex<Option<BTreeSet<PathBuf>>> = Mutex::new(None);

struct InFlightGuard {
    root: PathBuf,
}

impl InFlightGuard {
    fn acquire(root: &Path) -> Option<Self> {
        let key = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let mut guard = IN_FLIGHT
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let set = guard.get_or_insert_with(BTreeSet::new);
        if !set.insert(key.clone()) {
            return None;
        }
        Some(Self { root: key })
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut guard = IN_FLIGHT
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(set) = guard.as_mut() {
            set.remove(&self.root);
        }
    }
}

/// One cadence tick: gate -> snapshot -> check -> results/receipt -> opt-in unattended apply ->
/// stamp the last-run marker after a completed run. Never panics; returns `None` when not due,
/// disabled or another tick is already in flight.
pub(crate) fn run_scheduled_check(
    root: &Path,
    run_checks_fn: &dyn Fn(&Path) -> Result<Vec<CheckResult>>,
    apply_updates_fn: Option<&dyn Fn(&Path, &str) -> Result<()>>,
    now: Option<f64>,
) -> Option<Vec<CheckResult>> {
    let now = now.unwrap_or_else(now_epoch);
    if !check_due(root, now, check_interval_hours(root)) {
        return None;
    }
    let _in_flight = InFlightGuard::acquire(root)?;
    let started_at = utc_now_iso();
    let checked_installs = snapshot_installs(root);
    let mut warnings = Vec::new();
    let mut check_ok = true;
    let results = match run_checks_fn(root) {
        Ok(results) => results,
        Err(error) => {
            check_ok = false;
            let warning = "plugin update check failed".to_owned();
            eprintln!("warning: {warning}: {error:#}");
            warnings.push(warning);
            Vec::new()
        }
    };
    if check_ok {
        record_check_results(root, &results, &checked_installs);
    }
    let updates: Vec<&CheckResult> = results
        .iter()
        .filter(|row| row.update_available == Some(true))
        .collect();
    let needs_fixing: Vec<&CheckResult> = results
        .iter()
        .filter(|row| row.needs_fixing.is_some())
        .collect();
    let outcome = if !check_ok {
        "failed"
    } else if !updates.is_empty() {
        "updates-available"
    } else {
        "ok"
    };
    write_plugin_check_receipt(
        root,
        &results,
        outcome,
        if check_ok { 0 } else { 1 },
        &warnings,
        &started_at,
    );
    if !updates.is_empty() {
        let names = updates
            .iter()
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!(
            "plugin updates available: {names} \u{2014} run `hermes plugins check-updates` and `hermes plugins update <name>`"
        );
    }
    if !needs_fixing.is_empty() {
        let names = needs_fixing
            .iter()
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!(
            "plugin update_url mismatches need attention: {names} \u{2014} run `hermes plugins trust-update-url <name>` after review"
        );
    }
    if let Some(apply) = apply_updates_fn
        && !updates.is_empty()
        && auto_apply_enabled(root)
    {
        for row in &updates {
            if !matches!(row.class.as_str(), "git" | "catalog") {
                continue;
            }
            if held_with_ref(checked_installs.get(&row.name)) {
                eprintln!(
                    "plugin {} not auto-updated: {}",
                    row.name,
                    held_with_ref_message(&row.name)
                );
                continue;
            }
            if let Err(error) = apply(root, &row.name) {
                let detail = format!("{error:#}");
                if detail.contains("adds ") || detail.contains("Confirm to continue") {
                    eprintln!(
                        "plugin {} has an update that needs your review: run `hermes plugins update {}`",
                        row.name, row.name
                    );
                } else if detail.contains("Requires confirmation") {
                    eprintln!(
                        "plugin {} has an update that needs your review: run `hermes plugins update {}`",
                        row.name, row.name
                    );
                } else {
                    eprintln!("plugin {} auto-apply failed: {detail}", row.name);
                }
            }
        }
    }
    let marker = markers_dir(root).join("last-run");
    if let Some(parent) = marker.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(&marker, format!("{}\n", now as i64));
    Some(results)
}

/// Production gateway/boot seam: the same read-only `run_checks` as `check-updates`, with the
/// manual single-plugin update path as the opt-in apply.
pub(crate) fn maybe_run_gateway_check(root: &Path) -> Option<Vec<CheckResult>> {
    let run = |root: &Path| Ok(crate::plugin_updates::run_checks(root));
    let apply = |root: &Path, name: &str| {
        crate::plugin_install::update_named_unattended(root, name).map(|_| ())
    };
    run_scheduled_check(root, &run, Some(&apply), None)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnattendedResult {
    pub name: String,
    pub status: String,
    pub detail: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct UpdateAllOutcome {
    pub results: Vec<UnattendedResult>,
    pub skipped: Vec<(String, String)>,
    pub current: usize,
}

fn short_reason(reason: &str) -> String {
    let first = reason
        .trim()
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if first.len() > 200 {
        format!("{}...", &first[..197])
    } else {
        first
    }
}

/// Check every installed plugin, then update each one `hermes plugins update` would move (same
/// plan: catalog re-pins, tracked git pulls and archive reinstalls; pinned/held/pip rows skip).
pub(crate) fn update_all_unattended(root: &Path) -> UpdateAllOutcome {
    let checked = snapshot_installs(root);
    let results = crate::plugin_updates::run_checks(root);
    record_check_results(root, &results, &checked);
    let plan = crate::plugin_updates::plan_update_all(results, &checked);
    let mut outcome = UpdateAllOutcome {
        current: plan.current,
        ..UpdateAllOutcome::default()
    };
    for (row, reason) in &plan.skipped {
        outcome.skipped.push((row.name.clone(), reason.clone()));
    }
    for row in &plan.movable {
        // Re-check a hold recorded between the check and this apply.
        let current_metadata = snapshot_installs(root);
        if held_with_ref(current_metadata.get(&row.name)) {
            outcome
                .skipped
                .push((row.name.clone(), held_with_ref_message(&row.name)));
            continue;
        }
        match crate::plugin_install::update_named_unattended(root, &row.name) {
            Ok(true) => {
                let current = row.current.as_deref().unwrap_or("");
                let latest = row.latest.as_deref().unwrap_or("");
                outcome.results.push(UnattendedResult {
                    name: row.name.clone(),
                    status: "updated".to_owned(),
                    detail: format!(
                        "{}..{}",
                        &current[..current.len().min(8)],
                        &latest[..latest.len().min(8)]
                    ),
                });
            }
            Ok(false) => outcome.results.push(UnattendedResult {
                name: row.name.clone(),
                status: "current".to_owned(),
                detail: String::new(),
            }),
            Err(error) => {
                let detail = short_reason(&format!("{error:#}"));
                if detail.contains("held with --ref") {
                    outcome.skipped.push((row.name.clone(), detail));
                    continue;
                }
                let needs_review = detail.contains("adds ")
                    || detail.contains("Confirm to continue")
                    || detail.contains("Requires confirmation (caution verdict");
                outcome.results.push(UnattendedResult {
                    name: row.name.clone(),
                    status: if needs_review {
                        "needs_review".to_owned()
                    } else {
                        "failed".to_owned()
                    },
                    detail,
                });
            }
        }
    }
    outcome
}

/// Plain-text lines for an `update_all_unattended` result (`/plugins update`).
pub(crate) fn summary_lines(outcome: &UpdateAllOutcome) -> Vec<String> {
    let marks = [
        ("updated", "\u{2713} updated"),
        ("current", "= already current"),
        ("failed", "\u{2717} failed"),
        ("needs_review", "! needs review"),
    ];
    let mut lines: Vec<String> = outcome
        .results
        .iter()
        .map(|row| {
            let mark = marks
                .iter()
                .find(|(status, _)| *status == row.status)
                .map(|(_, mark)| *mark)
                .unwrap_or("?");
            if row.detail.is_empty() {
                format!("  {mark}  {}", row.name)
            } else {
                format!("  {mark}  {}  ({})", row.name, row.detail)
            }
        })
        .collect();
    lines.extend(
        outcome
            .skipped
            .iter()
            .map(|(name, reason)| format!("  - skipped {name}: {reason}")),
    );
    if outcome.results.is_empty() {
        lines.push("  No plugin updates to apply.".to_owned());
    }
    if outcome
        .results
        .iter()
        .any(|row| row.status == "needs_review")
    {
        lines.push("  Review those with `hermes plugins update <name>` in a terminal.".to_owned());
    }
    if outcome.results.iter().any(|row| row.status == "updated") {
        lines.push(
            "  Updated plugins were reloaded: MCP servers and skills are live now, Python tools load in new sessions."
                .to_owned(),
        );
    }
    lines
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AutoUpdateState {
    pub auto_apply: bool,
    pub check_hours: f64,
}

pub(crate) fn auto_update_state(root: &Path) -> AutoUpdateState {
    AutoUpdateState {
        auto_apply: auto_apply_enabled(root),
        check_hours: check_interval_hours(root),
    }
}

/// Write `plugins.auto_apply` for the active profile; turning it on also clears the check marker
/// so the next gateway tick checks and applies instead of waiting out the interval.
pub(crate) fn set_auto_update(root: &Path, enabled: bool) -> Result<AutoUpdateState> {
    let text = crate::profiles::read_config(root)?;
    let mut text = if text.trim().is_empty() {
        "{}\n".to_owned()
    } else {
        text
    };
    if text.trim() == "{}" {
        text = String::new();
    }
    text = doc::set_text(&text, "plugins.auto_apply", &Value::Bool(enabled), false)
        .context("write plugins.auto_apply")?;
    fs::write(root.join("config.yaml"), text).context("write config.yaml")?;
    if enabled {
        let marker = markers_dir(root).join("last-run");
        if marker.is_file() {
            fs::remove_file(&marker).context("clear the plugin update marker")?;
        }
    }
    Ok(AutoUpdateState {
        auto_apply: enabled,
        check_hours: check_interval_hours(root),
    })
}

fn format_hours(hours: f64) -> String {
    if hours.fract() == 0.0 {
        format!("{}", hours as i64)
    } else {
        let mut text = format!("{hours}");
        while text.contains('.') && text.ends_with('0') {
            text.pop();
        }
        text
    }
}

/// `/plugins update` (updates every plugin with an update, unattended) and
/// `/plugins auto-update [on|off]`.
pub(crate) fn plugins_slash_action(root: &Path, parts: &[&str]) -> Vec<String> {
    if parts.first().copied() == Some("update") {
        if parts.len() > 1 {
            return vec![
                "Usage: /plugins update (updates every plugin that has an update; update one with `hermes plugins update <name>` in a terminal)".to_owned(),
            ];
        }
        let outcome = update_all_unattended(root);
        let mut lines = vec!["Plugin updates:".to_owned()];
        lines.extend(summary_lines(&outcome));
        return lines;
    }
    let arg = parts
        .get(1)
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(arg.as_str(), "" | "on" | "off") {
        return vec!["Usage: /plugins auto-update [on|off]".to_owned()];
    }
    let state = if arg.is_empty() {
        auto_update_state(root)
    } else {
        match set_auto_update(root, arg == "on") {
            Ok(state) => state,
            Err(error) => return vec![format!("  {error:#}")],
        }
    };
    vec![format!(
        "Plugin auto-update: {} (gateway check every {}h; updates load in new sessions)",
        if state.auto_apply { "on" } else { "off" },
        format_hours(state.check_hours)
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_updates::CheckResult;
    use tempfile::TempDir;

    fn row(name: &str, class: &str, update_available: Option<bool>) -> CheckResult {
        CheckResult {
            name: name.to_owned(),
            class: class.to_owned(),
            current: Some("a".repeat(40)),
            latest: Some("b".repeat(40)),
            update_available,
            needs_fixing: None,
            min_hermes: None,
            reason: String::new(),
        }
    }

    #[test]
    fn clock_gate_and_results_fingerprint_round_trip() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        assert!(check_due(root, 1000.0, 24.0));
        assert!(!check_due(root, 1000.0, 0.0));
        let marker = root.join(MARKERS_DIR).join("last-run");
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&marker, "x").unwrap();
        assert!(!check_due(root, now_epoch(), 24.0));

        let metadata = serde_json::json!({
            "gitplug": {"source": "https://example.invalid/r", "revision": "a".repeat(40), "pinned": false}
        });
        let records = metadata.as_object().unwrap().clone();
        record_check_results(root, &[row("gitplug", "git", Some(true))], &records);
        let results: Value = serde_json::from_str(
            &fs::read_to_string(root.join(MARKERS_DIR).join("results.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(results[0]["name"], "gitplug");
        assert_eq!(
            results[0]["checked_install"]["source"],
            "https://example.invalid/r"
        );
    }

    #[test]
    fn scheduled_check_writes_receipt_marker_and_auto_applies_opt_in() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let applied = std::cell::RefCell::new(Vec::new());
        let rows = vec![
            row("gitplug", "git", Some(true)),
            row("pipplug", "pip", Some(true)),
            row("broken", "git", None),
        ];
        let run = |_root: &Path| Ok(rows.clone());
        let apply = |_root: &Path, name: &str| {
            applied.borrow_mut().push(name.to_owned());
            Ok(())
        };
        let result = run_scheduled_check(root, &run, Some(&apply), Some(1_000_000.0)).unwrap();
        assert_eq!(result.len(), 3);
        assert!(applied.borrow().is_empty()); // auto_apply defaults false
        let receipt: Value = serde_json::from_str(
            &fs::read_to_string(root.join("logs/update_receipts/latest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(receipt["outcome"], "updates-available");
        assert_eq!(receipt["kind"], "plugin-check");
        assert!(root.join(MARKERS_DIR).join("last-run").is_file());
        assert!(root.join(MARKERS_DIR).join("results.json").is_file());
        // Second tick inside the interval is skipped.
        let calls = std::cell::Cell::new(0);
        let run_count = |r: &Path| {
            calls.set(calls.get() + 1);
            run(r)
        };
        assert!(run_scheduled_check(root, &run_count, Some(&apply), Some(1_000_100.0)).is_none());
        assert_eq!(calls.get(), 0);
        // Enabling auto_apply clears the marker; the tick applies only git/catalog rows.
        set_auto_update(root, true).unwrap();
        assert!(!root.join(MARKERS_DIR).join("last-run").exists());
        run_scheduled_check(root, &run, Some(&apply), Some(1_000_200.0)).unwrap();
        assert_eq!(&*applied.borrow(), &["gitplug".to_owned()]);
    }

    #[test]
    fn updater_lock_is_exclusive_and_drops_cleanly() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let guard = PluginUpdateLock::acquire(root, "busy-plug").unwrap();
        let error = PluginUpdateLock::acquire(root, "busy-plug").err().unwrap();
        assert!(format!("{error:#}").contains("already being updated"));
        drop(guard);
        assert!(PluginUpdateLock::acquire(root, "busy-plug").is_ok());
    }

    #[test]
    fn slash_action_update_usage_and_auto_update_toggle() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let usage = plugins_slash_action(root, &["update", "named"]);
        assert!(usage[0].starts_with("Usage: /plugins update"));
        let on = plugins_slash_action(root, &["auto-update", "on"]);
        assert!(on[0].contains("Plugin auto-update: on"));
        assert!(auto_apply_enabled(root));
        let bad = plugins_slash_action(root, &["auto-update", "maybe"]);
        assert!(bad[0].starts_with("Usage: /plugins auto-update"));
    }
}
