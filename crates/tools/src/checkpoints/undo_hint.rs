//! `/undo`'s read-only line naming the files the undone turns changed, so the user knows
//! `/rollback` can bring them back (`agent/checkpoints/undo_hint.py`).
//!
//! `/undo` only rewinds the conversation; it never touches files. With checkpoints on, it names
//! the files that differ from the snapshot taken at or before the undone span, and says to run
//! `/rollback`. The line is printed only when a snapshot was taken in the span. Every lookup is
//! read-only over the store: `git log` plus a name-only diff through a throwaway index.

use std::collections::BTreeSet;
use std::path::Path;

use serde::Serialize;
use serde_json::{Value, json};

use super::manager::{
    CheckpointManager, TAKEN_AT_TRAILER, hex_prefix, normalize_path, project_hash, ref_name,
};
use sha2::{Digest, Sha256};

const MAX_NAMED_FILES: usize = 8;

/// One message's timestamp and compaction-summary marker for undo-span calculations.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UndoMessageStamp {
    pub timestamp: Option<f64>,
    pub compaction_summary: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct UndoRollbackHint {
    pub files: Vec<String>,
    pub text: String,
}

impl UndoRollbackHint {
    pub fn to_json(&self) -> Value {
        json!({"files": self.files, "text": self.text})
    }
}

fn epoch(value: f64) -> Option<f64> {
    (value.is_finite() && value > 0.0).then_some(value)
}

/// When the undone span began: the undone user message's stamp, or the newest kept message's
/// when that is later.
pub fn undo_span_start(
    target_timestamp: Option<f64>,
    kept_timestamps: impl IntoIterator<Item = Option<f64>>,
) -> Option<f64> {
    let mut start = target_timestamp.and_then(epoch);
    for kept in kept_timestamps {
        if let Some(when) = kept.and_then(epoch) {
            start = Some(match start {
                Some(current) => current.max(when),
                None => when,
            });
        }
    }
    start
}

fn span_base_tree(mgr: &CheckpointManager, abs_dir: &Path, since: f64) -> Option<String> {
    let store = mgr.store();
    if !store.join("HEAD").exists() {
        return None;
    }
    let reference = ref_name(&project_hash(abs_dir));
    let count = mgr.settings().max_snapshots.max(1).to_string();
    let output = mgr.git(
        &["log", &reference, "--format=%T|%at", "-n", &count],
        Some(abs_dir),
        None,
        &[],
    );
    let mut rows: Vec<(String, i64)> = Vec::new();
    if output.success {
        for line in output.text().lines() {
            let Some((tree, epoch)) = line.rsplit_once('|') else {
                continue;
            };
            if tree.is_empty() || !epoch.chars().all(|ch| ch.is_ascii_digit()) {
                continue;
            }
            let Ok(epoch) = epoch.parse::<i64>() else {
                continue;
            };
            rows.push((tree.to_owned(), epoch));
        }
    }
    if !rows.iter().any(|(_, epoch)| *epoch as f64 >= since.floor()) {
        return None;
    }
    rows.iter()
        .find(|(_, epoch)| *epoch as f64 <= since)
        .or_else(|| rows.last())
        .map(|(tree, _)| tree.clone())
}

fn changed_files(mgr: &CheckpointManager, abs_dir: &Path, tree: &str) -> Option<Vec<String>> {
    let store = mgr.store();
    let scratch = tempfile::Builder::new()
        .prefix("undo-hint-")
        .tempdir_in(&store)
        .ok()?;
    let index = scratch.path().join("index");
    let read = mgr.git(&["read-tree", tree], Some(abs_dir), Some(&index), &[]);
    if !read.success {
        return None;
    }
    let excludes = mgr.exclude_store_args(abs_dir);
    let mut diff_args: Vec<String> = vec!["diff".into(), "--name-only".into(), "-z".into()];
    diff_args.extend(excludes.clone());
    let diff_refs: Vec<&str> = diff_args.iter().map(String::as_str).collect();
    let diff = mgr.git(&diff_refs, Some(abs_dir), Some(&index), &[]);
    let mut new_args: Vec<String> = vec![
        "ls-files".into(),
        "--others".into(),
        "--exclude-standard".into(),
        "-z".into(),
    ];
    new_args.extend(excludes);
    let new_refs: Vec<&str> = new_args.iter().map(String::as_str).collect();
    let new = mgr.git(&new_refs, Some(abs_dir), Some(&index), &[]);
    if !diff.success || !new.success {
        return None;
    }
    let mut paths = BTreeSet::new();
    for bytes in [diff.stdout_bytes(), new.stdout_bytes()] {
        for path in String::from_utf8_lossy(bytes).split('\0') {
            if !path.is_empty() {
                paths.insert(path.to_owned());
            }
        }
    }
    drop(scratch);
    Some(paths.into_iter().collect())
}

/// Files the turns from `since` onward changed under `cwd`, best effort. Empty when checkpoints
/// are off, there is no snapshot of the span, or nothing changed.
pub fn undo_changed_files(mgr: &CheckpointManager, cwd: &str, since: f64) -> Vec<String> {
    if !mgr.enabled() {
        return Vec::new();
    }
    let Some(since) = epoch(since) else {
        return Vec::new();
    };
    let abs_dir = normalize_path(Path::new(cwd));
    let Some(tree) = span_base_tree(mgr, &abs_dir, since) else {
        return Vec::new();
    };
    changed_files(mgr, &abs_dir, &tree).unwrap_or_default()
}

/// The one localized line every surface prints after its own `/undo` output; empty for no files.
pub fn format_undo_rollback_hint(files: &[String]) -> String {
    if files.is_empty() {
        return String::new();
    }
    let mut named = files
        .iter()
        .take(MAX_NAMED_FILES)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if files.len() > MAX_NAMED_FILES {
        named.push_str(&format!(" +{} more", files.len() - MAX_NAMED_FILES));
    }
    format!(
        "\u{21b6} Files changed in the undone turns: {named}. Run /rollback to see checkpoints and restore them."
    )
}

/// Wire shape (changed files plus rendered text); `None` when there is no line.
pub fn undo_hint_payload(
    mgr: Option<&CheckpointManager>,
    cwd: &str,
    since: Option<f64>,
) -> Option<UndoRollbackHint> {
    let mgr = mgr?;
    let since = since?;
    let files = undo_changed_files(mgr, cwd, since);
    if files.is_empty() {
        return None;
    }
    let text = format_undo_rollback_hint(&files);
    Some(UndoRollbackHint { files, text })
}

/// `(when, exact)`: the exact time its body records, else its git author second.
pub fn checkpoint_taken_at(
    mgr: &CheckpointManager,
    cwd: &str,
    commit: &str,
) -> Option<(f64, bool)> {
    let store = mgr.store();
    if commit.is_empty() || !store.join("HEAD").exists() {
        return None;
    }
    let abs_dir = normalize_path(Path::new(cwd));
    let output = mgr.git(
        &["log", "-1", "--format=%at%x00%B", commit],
        Some(&abs_dir),
        None,
        &[],
    );
    if !output.success {
        return None;
    }
    let text = output.raw_text();
    let (second, body) = text.split_once('\0').unwrap_or((&text, ""));
    for line in body.lines() {
        let (key, value) = line.split_once(':').unwrap_or((line, ""));
        if key.trim() == TAKEN_AT_TRAILER
            && let Ok(when) = value.trim().parse::<f64>()
            && let Some(when) = epoch(when)
        {
            return Some((when, true));
        }
    }
    let second = second.trim();
    if second.chars().all(|ch| ch.is_ascii_digit())
        && let Ok(epoch) = second.parse::<i64>()
    {
        return Some((epoch as f64, false));
    }
    None
}

/// Whether a whole-tree `/rollback` to a checkpoint taken at `taken` also undoes the newest kept
/// user turn. An ambiguous turn (older build's whole-second stamp, or unknown times) is kept.
pub fn rollback_rewinds_newest_turn(
    messages: &[UndoMessageStamp],
    user_indices: &[usize],
    taken: Option<(f64, bool)>,
) -> bool {
    let Some(&last_user) = user_indices.last() else {
        return false;
    };
    let Some((when, exact)) = taken else {
        return true;
    };
    let stamps: Vec<Option<f64>> = messages
        .iter()
        .skip(last_user)
        .filter(|message| !message.compaction_summary)
        .map(|message| message.timestamp)
        .collect();
    let known: Vec<f64> = stamps.iter().copied().flatten().filter_map(epoch).collect();
    let total = stamps.len();
    if total == 0 || known.len() != total {
        return true;
    }
    let threshold = if exact { when } else { when.floor() + 1.0 };
    known.into_iter().fold(f64::NEG_INFINITY, f64::max) >= threshold
}

/// Session metadata ref namespace helper (tests and maintenance).
pub fn session_metadata_ref(project_hash: &str, session_id: &str, turn: u64) -> String {
    let session_hash = hex_prefix(&Sha256::digest(session_id.as_bytes()), 16);
    format!("refs/hermes-meta/{project_hash}/{session_hash}/{turn}")
}
