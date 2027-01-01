//! PM sync receipts (`<profile>/logs/update_receipts/`).
//!
//! Mirrors the bounded receipt surface of upstream `pm/receipt.py`: every executed PM plan
//! (install/update/remove/verify, including gate refusals) writes a schema-1 receipt shared with
//! the updater/plugin-check receipts (`latest.json` plus a rotated `pm_*.json` history capped at
//! 20 entries). `hermes pm status` prints the newest receipt and `hermes pm doctor` inspects the
//! state/lock/requirements integrity alongside it.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Keep the newest N PM receipts in `logs/update_receipts/`.
pub const PM_RECEIPT_KEEP: usize = 20;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PmReceiptStep {
    pub name: String,
    pub ok: bool,
    #[serde(default)]
    pub detail: String,
    pub at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PmReceiptWarning {
    pub message: String,
    pub at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PmReceipt {
    pub schema: u32,
    pub kind: String,
    pub update_id: Option<String>,
    pub started_at: String,
    pub finished_at: String,
    #[serde(default)]
    pub steps: Vec<PmReceiptStep>,
    pub venv_rebuild: Option<Value>,
    pub feature_list: Option<Value>,
    pub platform: Option<String>,
    pub outcome: String,
    pub exit_code: i32,
    #[serde(default)]
    pub warnings: Vec<PmReceiptWarning>,
    #[serde(default)]
    pub refusal: Option<Value>,
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub plugin: Option<String>,
    #[serde(default)]
    pub requirements: Vec<String>,
}

impl PmReceipt {
    /// Start a receipt for one PM operation (`action`: `install`, `update`, `remove`, `verify`).
    pub fn begin(action: &str, plugin: Option<&str>, requirements: &[String]) -> Self {
        Self {
            schema: 1,
            kind: "sync".to_owned(),
            update_id: None,
            started_at: utc_now_iso(),
            finished_at: String::new(),
            steps: Vec::new(),
            venv_rebuild: None,
            feature_list: None,
            platform: None,
            outcome: "running".to_owned(),
            exit_code: 0,
            warnings: Vec::new(),
            refusal: None,
            action: Some(action.to_owned()),
            plugin: plugin.map(str::to_owned),
            requirements: requirements.to_vec(),
        }
    }

    /// Record one completed/failed step.
    pub fn record_step(&mut self, name: &str, ok: bool, detail: &str) {
        self.steps.push(PmReceiptStep {
            name: name.to_owned(),
            ok,
            detail: detail.to_owned(),
            at: utc_now_iso(),
        });
    }

    /// Record a refusal class/detail (e.g. confirmation or offline gate).
    pub fn record_refusal(&mut self, code: &str, detail: &str) {
        self.refusal = Some(serde_json::json!({
            "code": code,
            "detail": detail,
            "at": utc_now_iso(),
        }));
    }

    /// Finish and persist the receipt; returns the rotated file path when written.
    pub fn finalize(
        mut self,
        profile: &Path,
        outcome: &str,
        exit_code: i32,
        warnings: &[String],
    ) -> Option<PathBuf> {
        let finished_at = utc_now_iso();
        self.finished_at = finished_at.clone();
        self.outcome = outcome.to_owned();
        self.exit_code = exit_code;
        self.warnings = warnings
            .iter()
            .map(|message| PmReceiptWarning {
                message: message.clone(),
                at: finished_at.clone(),
            })
            .collect();
        write_pm_receipt(profile, &self)
    }
}

/// Wall-clock timestamp string used by receipts (UTC, second precision).
pub fn utc_now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Directory holding PM/update receipts for one profile.
pub fn pm_receipts_dir(profile: &Path) -> PathBuf {
    profile.join("logs").join("update_receipts")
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

fn rotate_receipts(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut receipts: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("pm_") && name.ends_with(".json"))
        })
        .collect();
    receipts.sort();
    if receipts.len() > PM_RECEIPT_KEEP {
        for stale in receipts.iter().take(receipts.len() - PM_RECEIPT_KEEP) {
            let _ = fs::remove_file(stale);
        }
    }
}

/// Atomically write a receipt as both `latest.json` and a unique rotated `pm_*.json` entry.
pub fn write_pm_receipt(profile: &Path, receipt: &PmReceipt) -> Option<PathBuf> {
    let encoded = serde_json::to_vec_pretty(receipt).ok()?;
    let dir = pm_receipts_dir(profile);
    let _ = atomic_write(&dir.join("latest.json"), &encoded);
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ");
    let path = dir.join(format!(
        "pm_{stamp}-{}-{}-{}.json",
        receipt.kind,
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    atomic_write(&path, &encoded).ok()?;
    rotate_receipts(&dir);
    Some(path)
}

/// Read the newest PM sync receipt (`latest.json`) without creating any directory.
pub fn latest_pm_receipt(profile: &Path) -> Option<Value> {
    let text = fs::read_to_string(pm_receipts_dir(profile).join("latest.json")).ok()?;
    serde_json::from_str(&text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn receipt_round_trip_and_rotation_keep_twenty() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        let mut receipt = PmReceipt::begin("install", Some("demo"), &["demo-pkg>=1".to_owned()]);
        receipt.record_step("install_requirements", true, "ok");
        receipt.record_refusal("offline", "network disabled");
        let path = receipt
            .finalize(profile, "ok", 0, &["warned".to_owned()])
            .unwrap();
        assert!(path.is_file());
        let latest = latest_pm_receipt(profile).unwrap();
        assert_eq!(latest["schema"], 1);
        assert_eq!(latest["kind"], "sync");
        assert_eq!(latest["action"], "install");
        assert_eq!(latest["plugin"], "demo");
        assert_eq!(latest["steps"][0]["name"], "install_requirements");
        assert_eq!(latest["warnings"][0]["message"], "warned");
        assert_eq!(latest["refusal"]["code"], "offline");
        assert_eq!(latest["requirements"], json!(["demo-pkg>=1"]));

        let dir = pm_receipts_dir(profile);
        for index in 0..25 {
            fs::write(
                dir.join(format!("pm_20260101T0000{index:02}Z-sync-1-x.json")),
                b"{}",
            )
            .unwrap();
        }
        rotate_receipts(&dir);
        let remaining = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("pm_"))
            .count();
        assert_eq!(remaining, PM_RECEIPT_KEEP);
    }
}
