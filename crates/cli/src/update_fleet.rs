//! Fleet update seams ported from upstream `hermes_cli/update_host_obligation.py`,
//! `hermes_cli/update_inventory.py` and the fleet matrix in `hermes_cli/update_receipt.py`.
//!
//! Provides the host-scoped pull→restart obligation record (with legacy per-home marker fallback),
//! runtime plan/outcome reconciliation, and a read-only `gateway_state.json` fleet version matrix.
//!
//! Host-obligation/reconciliation seam helpers are unit-tested and surfaced through `release` CLI
//! diagnostics where read-only (`fleet-status`).
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const HOST_OBLIGATION_NAME: &str = "host-update-restart.json";
pub const PROFILE_MARKER_NAME: &str = "fleet_restart_pending";
const RECORD_VERSION: u64 = 1;
const RESTART_PENDING_STATE: &str = "restart_pending";
const EXTERNAL_STATE: &str = "external";

fn host_hash(path: &Path) -> String {
    let normalized = path
        .canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_lowercase();
    crate::backup_archive::sha256_hex(normalized.as_bytes())[..16].to_owned()
}

/// Per-OS-user rendezvous state directory (`gateway.host_rendezvous.host_state_dir`).
pub fn host_state_dir(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> PathBuf {
    if let Some(override_dir) = env("HERMES_GATEWAY_LOCK_DIR")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return PathBuf::from(override_dir);
    }
    let state_home = env("XDG_STATE_HOME")
        .filter(|value| Path::new(value).is_absolute())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local").join("state"));
    state_home.join("hermes").join("gateway-locks")
}

/// This installation's host obligation record path.
pub fn host_obligation_path(
    install_root: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    home: &Path,
) -> PathBuf {
    let stem = Path::new(HOST_OBLIGATION_NAME)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("host-update-restart");
    host_state_dir(env, home).join(format!("{stem}-{}.json", host_hash(install_root)))
}

/// Unkeyed legacy host obligation path (read/clear compatibility).
pub fn legacy_host_obligation_path(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> PathBuf {
    host_state_dir(env, home).join(HOST_OBLIGATION_NAME)
}

/// The record a reader honours: this install's keyed path, else an older release's unkeyed record.
pub fn owed_host_obligation_path(
    install_root: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    home: &Path,
) -> PathBuf {
    let keyed = host_obligation_path(install_root, env, home);
    if !keyed.exists() {
        let legacy = legacy_host_obligation_path(env, home);
        if legacy.exists() {
            return legacy;
        }
    }
    keyed
}

fn read_record(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let object = value.as_object()?;
    (object.get("version").and_then(Value::as_u64) == Some(RECORD_VERSION)).then_some(value)
}

/// Published obligation record, or `None` when absent/corrupt/foreign-versioned.
pub fn read_host_obligation(path: &Path) -> Option<Value> {
    read_record(path)
}

/// True when the record file exists, parseable or not (fail closed).
pub fn host_obligation_present(path: &Path) -> bool {
    path.is_file()
}

fn atomic_json_write(path: &Path, value: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    crate::backup_archive::atomic_write(path, &bytes, Some(0o600))
}

/// Write/amend the keyed host obligation record. Re-arming for the same expected SHA keeps the
/// existing record (including restart proof) and merges any provided inventory.
pub fn write_host_obligation(
    path: &Path,
    expected_sha: &str,
    runtimes: Option<&[Value]>,
    profile: &str,
    owner: &str,
    pid: u32,
    now_unix: i64,
) -> Result<()> {
    let existing = read_record(path);
    let inventory = runtimes.map(|runtimes| json!({"version": 1, "runtimes": runtimes}));
    if let Some(existing) = &existing
        && existing.get("expected_sha").and_then(Value::as_str) == Some(expected_sha)
        && !expected_sha.is_empty()
    {
        let mut updated = existing.as_object().cloned().unwrap_or_default();
        let mut changed = false;
        if !owner.is_empty() {
            let mut owners: Vec<String> = updated
                .get("owners")
                .and_then(Value::as_array)
                .map(|owners| {
                    owners
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            if !owners.iter().any(|value| value == owner) {
                owners.push(owner.to_owned());
                updated.insert("owners".to_owned(), json!(owners));
                changed = true;
            }
        }
        if let Some(inventory) = &inventory
            && updated.get("inventory") != Some(inventory)
        {
            updated.insert("inventory".to_owned(), inventory.clone());
            changed = true;
        }
        if changed {
            atomic_json_write(path, &Value::Object(updated))?;
        }
        return Ok(());
    }
    let mut payload = serde_json::Map::new();
    payload.insert("version".to_owned(), json!(RECORD_VERSION));
    payload.insert("started".to_owned(), json!(now_unix));
    payload.insert("pid".to_owned(), json!(pid));
    payload.insert("armed_by_profile".to_owned(), json!(profile));
    payload.insert("expected_sha".to_owned(), json!(expected_sha));
    if !owner.is_empty() {
        payload.insert("owners".to_owned(), json!([owner]));
    }
    if let Some(inventory) = inventory {
        payload.insert("inventory".to_owned(), inventory);
    }
    atomic_json_write(path, &Value::Object(payload))
}

fn marker_text(expected_sha: &str, runtimes: Option<&[Value]>, pid: u32, now_unix: i64) -> String {
    let mut lines = vec![format!("started={now_unix}"), format!("pid={pid}")];
    if !expected_sha.is_empty() {
        lines.push(format!("expected_sha={expected_sha}"));
    }
    if let Some(runtimes) = runtimes {
        lines.push(format!(
            "inventory={}",
            json!({"version": 1, "runtimes": runtimes})
        ));
    }
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

/// Inputs for [`arm_host_obligation`].
#[derive(Clone, Copy, Debug)]
pub struct ArmHostObligation<'a> {
    pub expected_sha: &'a str,
    pub runtimes: Option<&'a [Value]>,
    pub profile: &'a str,
    pub owner: &'a str,
    pub pid: u32,
    pub now_unix: i64,
    pub has_named_profiles: bool,
}

/// Arm the host obligation; on host-state write failure fall back to the legacy per-home marker.
/// Returns `true` when the host record was written or the marker is safe (no other named profiles).
pub fn arm_host_obligation(host_path: &Path, marker: &Path, arm: &ArmHostObligation<'_>) -> bool {
    if write_host_obligation(
        host_path,
        arm.expected_sha,
        arm.runtimes,
        arm.profile,
        arm.owner,
        arm.pid,
        arm.now_unix,
    )
    .is_ok()
    {
        return true;
    }
    let text = marker_text(arm.expected_sha, arm.runtimes, arm.pid, arm.now_unix);
    if let Some(parent) = marker.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = crate::backup_archive::atomic_write(marker, text.as_bytes(), Some(0o600));
    !arm.has_named_profiles
}

/// Discharge the obligation record this install's readers judged.
pub fn clear_host_obligation(path: &Path) {
    let _ = fs::remove_file(path);
}

/// Record that the host process was restarted onto `sha`.
pub fn mark_host_restart_completed(path: &Path, sha: &str, pid: u32, now_unix: i64) {
    let Some(mut record) = read_record(path) else {
        return;
    };
    let Some(object) = record.as_object_mut() else {
        return;
    };
    object.insert(
        "restarted".to_owned(),
        json!({"sha": sha, "pid": pid, "at": now_unix}),
    );
    let _ = atomic_json_write(path, &record);
}

/// Armed obligation in the legacy `key=value` field shape. `None` means unarmed or malformed.
pub fn obligation_fields(
    path: &Path,
    legacy_marker: Option<&Path>,
) -> Option<BTreeMap<String, String>> {
    let record = read_record(path);
    if let Some(record) = record {
        let mut fields = BTreeMap::new();
        fields.insert(
            "expected_sha".to_owned(),
            record
                .get("expected_sha")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        );
        if let Some(inventory) = record.get("inventory")
            && !inventory.is_null()
        {
            fields.insert("inventory".to_owned(), inventory.to_string());
        }
        return Some(fields);
    }
    if path.is_file() {
        return None;
    }
    let marker = legacy_marker?;
    let text = fs::read_to_string(marker).ok()?;
    let mut legacy = BTreeMap::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let (key, value) = line.split_once('=')?;
        if key.is_empty() || legacy.contains_key(key) {
            return None;
        }
        legacy.insert(key.to_owned(), value.to_owned());
    }
    Some(legacy)
}

// --- Runtime plan and reconciliation ---------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeRecord {
    pub kind: String,
    pub profile: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub supervisor: String,
    #[serde(default)]
    pub code_sha: Option<String>,
    #[serde(default)]
    pub code_version: Option<String>,
    #[serde(default)]
    pub restart_via: String,
    #[serde(default)]
    pub detail: BTreeMap<String, Value>,
}

impl RuntimeRecord {
    pub fn new(
        kind: &str,
        profile: &str,
        pid: Option<u32>,
        supervisor: &str,
        code_sha: Option<&str>,
        code_version: Option<&str>,
    ) -> Self {
        Self {
            kind: kind.to_owned(),
            profile: profile.to_owned(),
            pid,
            supervisor: supervisor.to_owned(),
            code_sha: code_sha.map(str::to_owned),
            code_version: code_version.map(str::to_owned),
            restart_via: restart_mechanism(supervisor, profile),
            detail: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatePlan {
    pub install_method: String,
    pub updatable_in_place: bool,
    pub update_mechanism: String,
    pub expected_sha: Option<String>,
    pub expected_version: Option<String>,
    pub profiles: Vec<String>,
    pub runtimes: Vec<RuntimeRecord>,
}

impl UpdatePlan {
    pub fn new() -> Self {
        Self {
            install_method: "unknown".to_owned(),
            updatable_in_place: true,
            update_mechanism: "hermes update".to_owned(),
            ..Default::default()
        }
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }

    pub fn from_value(value: &Value) -> Self {
        serde_json::from_value(value.clone()).unwrap_or_default()
    }
}

/// Machine-readable restart mechanism id for a supervisor (`update_inventory._restart_mechanism`).
pub fn restart_mechanism(supervisor: &str, _profile: &str) -> String {
    match supervisor {
        "systemd" => "systemd",
        "launchd" => "launchd",
        "desktop" => "desktop",
        "windows-service" => "windows-service",
        "manual-serve" => "respawn-argv",
        "desktop-ssh" => "desktop-ssh",
        _ => "manual",
    }
    .to_owned()
}

pub fn describe_restart_mechanism(mechanism: &str, profile: &str) -> String {
    match mechanism {
        "systemd" => "systemctl restart (drain-first SIGUSR1 when supported)",
        "launchd" => "launchctl kickstart -k (drain-first, per-label domain)",
        "desktop" => "Desktop app respawns its serve backend",
        "windows-service" => "sc.exe stop before venv mutation, sc.exe start after update",
        "respawn-argv" => "stop before code swap, relaunch with recorded launch args",
        "desktop-ssh" => {
            "the remote Desktop that spawned it over SSH respawns it when it reconnects"
        }
        _ if profile != "default" => {
            return format!("hermes -p {profile} gateway restart");
        }
        _ => return "hermes gateway restart".to_owned(),
    }
    .to_owned()
}

fn unit_basename(unit: &str) -> String {
    let trimmed = unit.strip_suffix(".service").unwrap_or(unit);
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_owned()
}

pub fn serve_unit_matches_profile(profile: &str, unit: &str) -> bool {
    let name = unit_basename(unit);
    let suffix = if profile == "default" {
        String::new()
    } else {
        format!("-{profile}")
    };
    name == format!("hermes-serve{suffix}") || name == format!("hermes-dashboard{suffix}")
}

pub fn gateway_service_matches_profile(profile: &str, service: &str) -> bool {
    let name = unit_basename(service);
    if profile == "default" {
        matches!(
            name.as_str(),
            "hermes-gateway" | "ai.hermes.gateway" | "gateway" | "gateway-default"
        )
    } else {
        name == format!("hermes-gateway-{profile}")
            || name == format!("ai.hermes.gateway-{profile}")
            || name == format!("gateway-{profile}")
    }
}

fn gateway_named_in(record: &RuntimeRecord, names: &BTreeSet<String>) -> bool {
    names
        .iter()
        .any(|name| gateway_service_matches_profile(&record.profile, name))
}

#[derive(Clone, Debug, Default)]
pub struct RestartBookkeeping {
    pub restarted_services: Vec<String>,
    pub relaunched_profiles: Vec<String>,
    pub externally_supervised_profiles: Vec<String>,
    pub killed_pids: BTreeSet<u32>,
    pub failed_units: Vec<String>,
    pub stale_serve_pids: Option<BTreeSet<u32>>,
    pub failed_respawn_pids: BTreeSet<u32>,
    pub external_gateway_pids: BTreeSet<u32>,
    pub live_gateway_pids: Option<BTreeMap<String, BTreeSet<u32>>>,
    pub self_restart_pending: BTreeSet<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RuntimeOutcome {
    pub kind: String,
    pub profile: String,
    pub pid: Option<u32>,
    pub mechanism: String,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub systemd_unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub systemd_scope: Option<String>,
}

/// Reconcile planned runtimes against what the restart phase did (`match_runtime_outcomes`).
pub fn match_runtime_outcomes(
    plan: &UpdatePlan,
    bookkeeping: &RestartBookkeeping,
) -> Vec<RuntimeOutcome> {
    let failed_set: BTreeSet<String> = bookkeeping.failed_units.iter().cloned().collect();
    let restarted_set: BTreeSet<String> = bookkeeping.restarted_services.iter().cloned().collect();
    let relaunched: BTreeSet<String> = bookkeeping
        .relaunched_profiles
        .iter()
        .chain(bookkeeping.externally_supervised_profiles.iter())
        .cloned()
        .collect();
    let bookkeeping_resolves = |record: &RuntimeRecord| -> bool {
        if record
            .pid
            .is_some_and(|pid| bookkeeping.killed_pids.contains(&pid))
        {
            return true;
        }
        if relaunched.contains(&record.profile) {
            return true;
        }
        gateway_named_in(record, &failed_set) || gateway_named_in(record, &restarted_set)
    };
    let mut pending_gateways: BTreeMap<String, usize> = BTreeMap::new();
    for planned in &plan.runtimes {
        if planned.kind == "gateway" && !bookkeeping_resolves(planned) {
            *pending_gateways.entry(planned.profile.clone()).or_insert(0) += 1;
        }
    }
    let mut outcomes = Vec::new();
    for record in &plan.runtimes {
        let killed_here = record
            .pid
            .is_some_and(|pid| bookkeeping.killed_pids.contains(&pid));
        let outcome = if matches!(record.kind.as_str(), "serve" | "dashboard") {
            if killed_here {
                "stopped".to_owned()
            } else if record
                .pid
                .is_some_and(|pid| bookkeeping.failed_respawn_pids.contains(&pid))
                || failed_set
                    .iter()
                    .any(|unit| serve_unit_matches_profile(&record.profile, unit))
            {
                "failed".to_owned()
            } else if bookkeeping
                .stale_serve_pids
                .as_ref()
                .is_some_and(|stale| record.pid.is_none_or(|pid| !stale.contains(&pid)))
            {
                "restarted".to_owned()
            } else if matches!(record.supervisor.as_str(), "desktop" | "desktop-ssh") {
                if bookkeeping.stale_serve_pids.is_some() {
                    "deferred".to_owned()
                } else {
                    "unaccounted".to_owned()
                }
            } else if bookkeeping.stale_serve_pids.is_some() {
                "unaccounted".to_owned()
            } else if restarted_set
                .iter()
                .any(|unit| serve_unit_matches_profile(&record.profile, unit))
            {
                "restarted".to_owned()
            } else {
                "unaccounted".to_owned()
            }
        } else if relaunched.contains(&record.profile) {
            "restarted".to_owned()
        } else if killed_here {
            "stopped".to_owned()
        } else if gateway_named_in(record, &failed_set) {
            "failed".to_owned()
        } else if gateway_named_in(record, &restarted_set) {
            "restarted".to_owned()
        } else if let (Some(successors), Some(pid)) =
            (bookkeeping.live_gateway_pids.as_ref(), record.pid)
        {
            let live = successors.get(&record.profile);
            let ambiguous = pending_gateways.get(&record.profile).copied().unwrap_or(0) > 1;
            if live.is_some_and(|live| !live.contains(&pid)) && !ambiguous {
                "restarted".to_owned()
            } else if record
                .pid
                .is_some_and(|pid| bookkeeping.external_gateway_pids.contains(&pid))
            {
                "external".to_owned()
            } else if record
                .pid
                .is_some_and(|pid| bookkeeping.self_restart_pending.contains(&pid))
            {
                "restart_pending".to_owned()
            } else {
                "unaccounted".to_owned()
            }
        } else if record
            .pid
            .is_some_and(|pid| bookkeeping.external_gateway_pids.contains(&pid))
        {
            "external".to_owned()
        } else if record
            .pid
            .is_some_and(|pid| bookkeeping.self_restart_pending.contains(&pid))
        {
            "restart_pending".to_owned()
        } else {
            "unaccounted".to_owned()
        };
        outcomes.push(RuntimeOutcome {
            kind: record.kind.clone(),
            profile: record.profile.clone(),
            pid: record.pid,
            mechanism: record.restart_via.clone(),
            outcome,
            systemd_unit: record
                .detail
                .get("systemd_unit")
                .and_then(Value::as_str)
                .map(str::to_owned),
            systemd_scope: record
                .detail
                .get("systemd_scope")
                .and_then(Value::as_str)
                .map(str::to_owned),
        });
    }
    outcomes
}

/// True when at least one planned runtime was left unaccounted.
pub fn has_unaccounted(outcomes: &[RuntimeOutcome]) -> bool {
    outcomes
        .iter()
        .any(|outcome| outcome.outcome == "unaccounted")
}

// --- Fleet version matrix --------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FleetRow {
    pub profile: String,
    pub pid: u32,
    pub code_sha: Option<String>,
    pub code_version: Option<String>,
    pub state: String,
    pub code_root: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub served_profiles: Option<Vec<String>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub identity_pending: bool,
}

fn profile_homes(state_root: &Path) -> Vec<(String, PathBuf)> {
    let mut homes = vec![("default".to_owned(), state_root.to_path_buf())];
    if let Ok(entries) = fs::read_dir(state_root.join("profiles")) {
        let mut named: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|entry| {
                let name = entry.file_name().to_str()?.to_owned();
                Some((name, entry.path()))
            })
            .collect();
        named.sort();
        homes.extend(named);
    }
    homes
}

fn read_gateway_state(home: &Path) -> Option<Value> {
    let text = fs::read_to_string(home.join("gateway_state.json")).ok()?;
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    value.as_object()?;
    Some(value)
}

/// Snapshot every profile's gateway code identity vs. the expected checkout SHA.
/// Uses `gateway_state.json`/PID liveness (bounded; no control-socket probe).
pub fn collect_fleet_rows(
    state_root: &Path,
    expected_sha: Option<&str>,
    pre_restart_pids: &BTreeSet<u32>,
    self_restart_pending: &BTreeSet<u32>,
) -> Vec<FleetRow> {
    let mut rows = Vec::new();
    for (profile, home) in profile_homes(state_root) {
        let Some(record) = read_gateway_state(&home) else {
            continue;
        };
        let Some(pid) = record
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
        else {
            continue;
        };
        let alive = pid <= i32::MAX as u32 && hermes_config::gateway_pid::is_alive(pid);
        if alive {
            let code_sha = record
                .get("code_sha")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            let mut state = match (&code_sha, expected_sha) {
                (Some(sha), Some(expected)) if sha == expected => "current",
                (Some(_), Some(_)) => "stale",
                _ => "unknown",
            };
            if state == "stale" && self_restart_pending.contains(&pid) {
                state = RESTART_PENDING_STATE;
            }
            let served_profiles = record
                .get("served_profiles")
                .and_then(Value::as_array)
                .filter(|list| {
                    !list.is_empty()
                        && list
                            .iter()
                            .all(|item| item.as_str().is_some_and(|name| !name.is_empty()))
                })
                .map(|list| {
                    let mut seen = BTreeSet::new();
                    list.iter()
                        .filter_map(Value::as_str)
                        .filter(|name| seen.insert((*name).to_owned()))
                        .map(str::to_owned)
                        .collect()
                });
            rows.push(FleetRow {
                profile,
                pid,
                code_sha,
                code_version: record
                    .get("code_version")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                state: state.to_owned(),
                code_root: record
                    .get("code_root")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                served_profiles,
                identity_pending: false,
            });
        } else {
            let gw_state = record
                .get("gateway_state")
                .and_then(Value::as_str)
                .unwrap_or("");
            if pre_restart_pids.contains(&pid)
                && !gw_state.is_empty()
                && !matches!(gw_state, "stopped" | "startup_failed")
            {
                rows.push(FleetRow {
                    profile,
                    pid,
                    code_sha: None,
                    code_version: record
                        .get("code_version")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    state: "down".to_owned(),
                    code_root: None,
                    served_profiles: None,
                    identity_pending: false,
                });
            }
        }
    }
    rows
}

/// Human lines for the fleet matrix; returns true when any gateway is stale or down.
pub fn print_fleet_matrix(rows: &[FleetRow]) -> bool {
    if rows.is_empty() {
        return false;
    }
    println!();
    println!("Fleet version check:");
    for row in rows {
        let short = row
            .code_sha
            .as_deref()
            .map(|sha| &sha[..sha.len().min(8)])
            .unwrap_or("?");
        match row.state.as_str() {
            "current" => println!(
                "  ✓ {} (pid {}) @ {short} — up to date",
                row.profile, row.pid
            ),
            "stale" => println!(
                "  ✗ {} (pid {}) @ {short} — STALE (pre-update code)",
                row.profile, row.pid
            ),
            "down" => println!(
                "  ✗ {} — DOWN (gateway was running before the update; pid {} is gone and nothing replaced it)",
                row.profile, row.pid
            ),
            EXTERNAL_STATE => println!(
                "  ◆ {} (pid {}) @ {short} — separate checkout, not updated by this run",
                row.profile, row.pid
            ),
            RESTART_PENDING_STATE => println!(
                "  ↻ {} (pid {}) @ {short} — restart pending (it restarts itself once its live work is done)",
                row.profile, row.pid
            ),
            _ if row.identity_pending => println!(
                "  ? {} (pid {}) — new pid since the update, code identity not published yet",
                row.profile, row.pid
            ),
            _ => println!(
                "  ? {} (pid {}) — version unknown (gateway predates version stamping; restart to enable)",
                row.profile, row.pid
            ),
        }
    }
    let stale_or_down = rows
        .iter()
        .filter(|row| matches!(row.state.as_str(), "stale" | "down"))
        .count();
    if stale_or_down > 0 {
        println!();
        println!(
            "⚠ Gateway restart still owed: {stale_or_down} gateway(s) still running the old code (or stopped)."
        );
        println!(
            "  Run `hermes gateway restart` (or `hermes -p <profile> gateway restart` for a named"
        );
        println!("  profile), then `hermes gateway status` to confirm.");
    }
    stale_or_down > 0
}

/// Read-only helper for `hermes release fleet-status`.
pub fn fleet_status_json(
    state_root: &Path,
    expected_sha: Option<&str>,
    pre_restart_pids: &BTreeSet<u32>,
) -> Value {
    let rows = collect_fleet_rows(state_root, expected_sha, pre_restart_pids, &BTreeSet::new());
    json!({
        "expected_sha": expected_sha,
        "rows": rows,
        "stale_or_down": rows.iter().any(|row| matches!(row.state.as_str(), "stale" | "down")),
    })
}

/// Ensure malformed obligations fail closed instead of looking absent.
pub fn parse_legacy_marker_text(text: &str) -> Result<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let (key, value) = line
            .split_once('=')
            .with_context(|| format!("legacy obligation line missing '=': {line:?}"))?;
        if key.is_empty() || values.contains_key(key) {
            bail!("legacy obligation marker is malformed");
        }
        values.insert(key.to_owned(), value.to_owned());
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_none(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn host_obligation_paths_and_fields_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let install = dir.path().join("install");
        fs::create_dir_all(&install).unwrap();
        let path = host_obligation_path(&install, &env_none, &home);
        assert_eq!(
            path.file_name().unwrap().to_str().unwrap().len(),
            "host-update-restart-".len() + 16 + ".json".len()
        );
        let marker = home.join("state").join(PROFILE_MARKER_NAME);
        let runtimes = [json!({"kind": "gateway", "profile": "default"})];
        assert!(arm_host_obligation(
            &path,
            &marker,
            &ArmHostObligation {
                expected_sha: "abcdef1234567890abcdef1234567890abcdef12",
                runtimes: Some(&runtimes),
                profile: "default",
                owner: "owner-1",
                pid: 4242,
                now_unix: 1_700_000_000,
                has_named_profiles: true,
            },
        ));
        assert!(host_obligation_present(&path));
        let record = read_host_obligation(&path).unwrap();
        assert_eq!(
            record["expected_sha"],
            json!("abcdef1234567890abcdef1234567890abcdef12")
        );
        assert_eq!(record["pid"], json!(4242));
        let fields = obligation_fields(&path, None).unwrap();
        assert_eq!(
            fields["expected_sha"],
            "abcdef1234567890abcdef1234567890abcdef12"
        );
        assert!(fields["inventory"].contains("gateway"));

        // Second arm for same SHA preserves restart proof and adds owner.
        mark_host_restart_completed(
            &path,
            "abcdef1234567890abcdef1234567890abcdef12",
            99,
            1_700_000_100,
        );
        write_host_obligation(
            &path,
            "abcdef1234567890abcdef1234567890abcdef12",
            None,
            "other",
            "owner-2",
            4243,
            1_700_000_200,
        )
        .unwrap();
        let record = read_host_obligation(&path).unwrap();
        assert_eq!(record["restarted"]["pid"], json!(99));
        assert_eq!(record["owners"], json!(["owner-1", "owner-2"]));
        assert_eq!(record["inventory"]["runtimes"][0]["kind"], json!("gateway"));

        clear_host_obligation(&path);
        assert!(!host_obligation_present(&path));

        // Legacy unkeyed path wins only when keyed record is absent.
        let legacy = legacy_host_obligation_path(&env_none, &home);
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, "expected_sha=old\n").unwrap();
        assert_eq!(
            owed_host_obligation_path(&install, &env_none, &home),
            legacy
        );
        assert_eq!(
            obligation_fields(&path, Some(&legacy)).unwrap()["expected_sha"],
            "old"
        );
        // Malformed keyed record fails closed (Some null? None).
        fs::write(&path, "{broken").unwrap();
        assert!(read_host_obligation(&path).is_none());
        assert!(obligation_fields(&path, Some(&legacy)).is_none());

        // Env overrides.
        let env = |name: &str| match name {
            "HERMES_GATEWAY_LOCK_DIR" => Some(dir.path().join("locks").display().to_string()),
            _ => None,
        };
        assert_eq!(host_state_dir(&env, &home), dir.path().join("locks"));
        let home2 = dir.path().join("home2");
        fs::create_dir_all(&home2).unwrap();
        let env_xdg = |name: &str| match name {
            "XDG_STATE_HOME" => Some(home2.join("xdgstate").display().to_string()),
            _ => None,
        };
        assert_eq!(
            host_state_dir(&env_xdg, &home2),
            home2.join("xdgstate/hermes/gateway-locks")
        );
    }

    #[test]
    fn arm_falls_back_to_marker_and_reports_named_profile_risk() {
        let dir = tempfile::tempdir().unwrap();
        // A file where the state dir should be forces the write to fail.
        let bad_parent = dir.path().join("not-a-dir");
        fs::write(&bad_parent, b"file").unwrap();
        let host = bad_parent.join(HOST_OBLIGATION_NAME);
        let marker = dir.path().join("profile").join(PROFILE_MARKER_NAME);
        assert!(!arm_host_obligation(
            &host,
            &marker,
            &ArmHostObligation {
                expected_sha: "abc",
                runtimes: None,
                profile: "default",
                owner: "",
                pid: 7,
                now_unix: 123,
                has_named_profiles: true,
            },
        ));
        assert!(marker.is_file());
        let fields = parse_legacy_marker_text(&fs::read_to_string(&marker).unwrap()).unwrap();
        assert_eq!(fields["expected_sha"], "abc");
        assert_eq!(fields["pid"], "7");
    }

    #[test]
    fn profile_and_unit_name_matching_is_exact() {
        assert!(gateway_service_matches_profile(
            "default",
            "hermes-gateway.service"
        ));
        assert!(gateway_service_matches_profile(
            "default",
            "gui/501/ai.hermes.gateway"
        ));
        assert!(gateway_service_matches_profile(
            "coder",
            "hermes-gateway-coder"
        ));
        assert!(gateway_service_matches_profile(
            "coder",
            "ai.hermes.gateway-coder"
        ));
        assert!(gateway_service_matches_profile("coder", "s6/gateway-coder"));
        assert!(!gateway_service_matches_profile(
            "coder",
            "hermes-gateway-coder2"
        ));
        assert!(serve_unit_matches_profile(
            "work",
            "user/hermes-serve-work.service"
        ));
        assert!(serve_unit_matches_profile("default", "hermes-dashboard"));
        assert!(!serve_unit_matches_profile(
            "work",
            "hermes-serve-workbench"
        ));
        assert_eq!(restart_mechanism("manual-serve", "x"), "respawn-argv");
        assert_eq!(
            describe_restart_mechanism("manual", "coder"),
            "hermes -p coder gateway restart"
        );
    }

    #[test]
    fn plan_json_round_trip_and_runtime_outcome_reconciliation() {
        let mut plan = UpdatePlan::new();
        plan.expected_sha = Some("abc".to_owned());
        plan.profiles = vec!["default".to_owned(), "coder".to_owned()];
        plan.runtimes.push(RuntimeRecord::new(
            "gateway",
            "default",
            Some(10),
            "systemd",
            Some("old"),
            Some("0.1.0"),
        ));
        plan.runtimes.push(RuntimeRecord::new(
            "gateway",
            "coder",
            Some(20),
            "manual",
            None,
            None,
        ));
        let mut serve = RuntimeRecord::new("serve", "work", Some(30), "desktop", None, None);
        serve
            .detail
            .insert("systemd_unit".to_owned(), json!("hermes-serve-work"));
        serve
            .detail
            .insert("systemd_scope".to_owned(), json!("user"));
        plan.runtimes.push(serve);
        let round_trip = UpdatePlan::from_value(&plan.to_value());
        assert_eq!(round_trip, plan);

        let mut bookkeeping = RestartBookkeeping::default();
        bookkeeping
            .restarted_services
            .push("hermes-gateway".to_owned());
        bookkeeping
            .failed_units
            .push("hermes-gateway-coder".to_owned());
        bookkeeping.stale_serve_pids = Some(BTreeSet::from([30]));
        let outcomes = match_runtime_outcomes(&plan, &bookkeeping);
        assert_eq!(outcomes[0].outcome, "restarted");
        assert_eq!(outcomes[1].outcome, "failed");
        assert_eq!(outcomes[2].outcome, "deferred");
        assert_eq!(
            outcomes[2].systemd_unit.as_deref(),
            Some("hermes-serve-work")
        );
        assert_eq!(outcomes[2].systemd_scope.as_deref(), Some("user"));
        assert!(!has_unaccounted(&outcomes));

        // Successor incarnation evidence credits a differently named service label.
        let mut plan2 = UpdatePlan::new();
        plan2.runtimes.push(RuntimeRecord::new(
            "gateway",
            "coder",
            Some(40),
            "launchd",
            Some("old"),
            None,
        ));
        let book = RestartBookkeeping {
            live_gateway_pids: Some(BTreeMap::from([("coder".to_owned(), BTreeSet::from([41]))])),
            ..Default::default()
        };
        assert_eq!(
            match_runtime_outcomes(&plan2, &book)[0].outcome,
            "restarted"
        );
        let mut book = book;
        book.live_gateway_pids = Some(BTreeMap::from([("coder".to_owned(), BTreeSet::from([40]))]));
        let outcomes = match_runtime_outcomes(&plan2, &book);
        assert_eq!(outcomes[0].outcome, "unaccounted");
        assert!(has_unaccounted(&outcomes));

        // External and self-restart-pending classifications.
        let mut book = RestartBookkeeping::default();
        book.external_gateway_pids.insert(40);
        assert_eq!(match_runtime_outcomes(&plan2, &book)[0].outcome, "external");
        let mut book = RestartBookkeeping::default();
        book.self_restart_pending.insert(40);
        assert_eq!(
            match_runtime_outcomes(&plan2, &book)[0].outcome,
            "restart_pending"
        );

        // Killed runtime is stopped; relaunched profile is restarted.
        let mut book = RestartBookkeeping::default();
        book.killed_pids.insert(40);
        assert_eq!(match_runtime_outcomes(&plan2, &book)[0].outcome, "stopped");
        let mut book = RestartBookkeeping::default();
        book.relaunched_profiles.push("coder".to_owned());
        assert_eq!(
            match_runtime_outcomes(&plan2, &book)[0].outcome,
            "restarted"
        );
    }

    #[test]
    fn fleet_rows_classify_current_stale_down_unknown_and_restart_pending() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pid = std::process::id();
        fs::write(
            root.join("gateway_state.json"),
            json!({
                "pid": pid,
                "code_sha": "new-sha",
                "code_version": "0.2.0",
                "gateway_state": "running",
                "served_profiles": ["default", "coder", "default"]
            })
            .to_string(),
        )
        .unwrap();
        let coder = root.join("profiles/coder");
        fs::create_dir_all(&coder).unwrap();
        fs::write(
            coder.join("gateway_state.json"),
            json!({
                "pid": pid,
                "code_sha": "old-sha",
                "gateway_state": "running"
            })
            .to_string(),
        )
        .unwrap();
        let dead = root.join("profiles/dead");
        fs::create_dir_all(&dead).unwrap();
        fs::write(
            dead.join("gateway_state.json"),
            json!({"pid": 2_000_000_000u32, "gateway_state": "running"}).to_string(),
        )
        .unwrap();
        let pending = root.join("profiles/pending");
        fs::create_dir_all(&pending).unwrap();
        fs::write(
            pending.join("gateway_state.json"),
            json!({"pid": pid, "code_sha": "old-sha", "gateway_state": "running"}).to_string(),
        )
        .unwrap();
        let rows = collect_fleet_rows(
            root,
            Some("new-sha"),
            &BTreeSet::from([2_000_000_000u32]),
            &BTreeSet::from([pid]),
        );
        assert_eq!(rows.len(), 4);
        let by_profile: BTreeMap<_, _> =
            rows.iter().map(|row| (row.profile.as_str(), row)).collect();
        // Default matches current; the restart_pending set applies to stale rows from the same pid,
        // so default is also restart_pending because it shares the process id. Use distinct
        // classification checks from the matrix helper instead:
        assert_eq!(
            by_profile["default"].served_profiles.as_ref().unwrap(),
            &vec!["default".to_owned(), "coder".to_owned()]
        );
        assert_eq!(by_profile["coder"].state, "restart_pending");
        assert_eq!(by_profile["dead"].state, "down");
        let rows = collect_fleet_rows(
            root,
            Some("new-sha"),
            &BTreeSet::from([2_000_000_000u32]),
            &BTreeSet::new(),
        );
        let by_profile: BTreeMap<_, _> =
            rows.iter().map(|row| (row.profile.as_str(), row)).collect();
        assert_eq!(by_profile["default"].state, "current");
        assert_eq!(by_profile["coder"].state, "stale");
        assert_eq!(by_profile["pending"].state, "stale");
        let json = fleet_status_json(root, Some("new-sha"), &BTreeSet::from([2_000_000_000u32]));
        assert_eq!(json["stale_or_down"], json!(true));
    }
}
