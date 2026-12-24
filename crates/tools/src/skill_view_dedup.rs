//! `skill_view` repeat-view dedup registry (`tools/skills_tool_dedup.py`).
//!
//! A per-task cache of `(resolved skill name, file_path)` -> digest of the `skill_view` result
//! served. A repeat view whose result is byte-identical returns a short unchanged stub, because
//! the earlier tool result already carries the content verbatim. Digests are over content, not
//! timestamps, so a same-size rewrite within one mtime tick is never mistaken for unchanged.
//! Entries are capped (FIFO) and can be released when a batch replaces a view with a spill
//! preview or reference stub, and cleared on context compression.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock, PoisonError};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const SKILL_VIEW_DEDUP_CAP: usize = 200;
pub const SKILL_VIEW_DEDUP_MESSAGE: &str = "Skill content unchanged since it was loaded earlier in this conversation — refer to the earlier skill_view result; it is still current and complete. (Re-issued after context compression, this returns the full content again.)";

#[derive(Clone, Debug)]
struct Entry {
    digest: String,
    call_id: Option<String>,
    length: usize,
}

type Cache = BTreeMap<(String, String), Entry>;

fn registry() -> &'static Mutex<BTreeMap<String, Cache>> {
    static REGISTRY: OnceLock<Mutex<BTreeMap<String, Cache>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn digest(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The unchanged stub when this task was already served exactly `result` for this skill file;
/// otherwise records `result`'s digest and returns `None` (serve the full result). Never dedups
/// setup-needed views, and no task id never dedups.
pub fn dedup_skill_view(
    task_id: Option<&str>,
    name: &str,
    file_path: Option<&str>,
    payload: &Value,
    result: &str,
) -> Option<String> {
    dedup_skill_view_with_call(task_id, name, file_path, payload, result, None)
}

/// Same as [`dedup_skill_view`], recording the tool call that delivered the result so
/// [`release_replaced_skill_view`] can forget it if the transcript copy was replaced.
pub fn dedup_skill_view_with_call(
    task_id: Option<&str>,
    name: &str,
    file_path: Option<&str>,
    payload: &Value,
    result: &str,
    tool_call_id: Option<&str>,
) -> Option<String> {
    let task_id = task_id.filter(|task| !task.is_empty())?;
    if payload.get("setup_needed").and_then(Value::as_bool) == Some(true)
        || payload.get("readiness_status").and_then(Value::as_str) == Some("setup_needed")
    {
        return None;
    }
    let resolved = payload
        .get("name")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(name)
        .to_owned();
    let key = (resolved.clone(), file_path.unwrap_or("").to_owned());
    let digest = digest(result);
    let mut guard = registry().lock().unwrap_or_else(PoisonError::into_inner);
    let cache = guard.entry(task_id.to_owned()).or_default();
    if let Some(entry) = cache.get(&key)
        && entry.digest == digest
    {
        return Some(
            json!({
                "success": true,
                "status": "unchanged",
                "name": resolved,
                "file": if file_path.unwrap_or("").is_empty() { "SKILL.md" } else { file_path.unwrap_or("") },
                "dedup": true,
                "content_returned": false,
                "message": SKILL_VIEW_DEDUP_MESSAGE,
            })
            .to_string(),
        );
    }
    cache.remove(&key);
    cache.insert(
        key,
        Entry {
            digest,
            call_id: tool_call_id.map(str::to_owned),
            length: result.len(),
        },
    );
    while cache.len() > SKILL_VIEW_DEDUP_CAP {
        if let Some(first) = cache.keys().next().cloned() {
            cache.remove(&first);
        } else {
            break;
        }
    }
    None
}

/// Forget the view recorded by `tool_call_id` unless `delivered` starts with that whole result: a
/// spill preview or reference stub leaves the model without the content a later stub would point
/// at, while a notice appended after the whole result keeps it.
pub fn release_replaced_skill_view(task_id: Option<&str>, tool_call_id: &str, delivered: &str) {
    let Some(task_id) = task_id.filter(|task| !task.is_empty()) else {
        return;
    };
    if tool_call_id.is_empty() {
        return;
    }
    let mut guard = registry().lock().unwrap_or_else(PoisonError::into_inner);
    let Some(cache) = guard.get_mut(task_id) else {
        return;
    };
    let key = cache
        .iter()
        .find(|(_, entry)| entry.call_id.as_deref() == Some(tool_call_id))
        .map(|(key, _)| key.clone());
    let Some(key) = key else {
        return;
    };
    let Some(entry) = cache.get(&key) else {
        return;
    };
    let intact = delivered
        .get(..entry.length)
        .is_some_and(|prefix| digest(prefix) == entry.digest);
    if !intact {
        cache.remove(&key);
    }
}

/// `release_replaced_skill_view` for each row of a batch whose content the turn budget replaced
/// (`(tool_call_id, content)` pairs).
pub fn release_replaced_skill_views(
    task_id: Option<&str>,
    rows: &[(Option<String>, Option<String>)],
    contents_before: &[Option<String>],
) {
    for (row, before) in rows.iter().zip(contents_before.iter()) {
        let (call_id, content) = row;
        if content != before
            && let (Some(call_id), Some(content)) = (call_id.as_deref(), content.as_deref())
        {
            release_replaced_skill_view(task_id, call_id, content);
        }
    }
}

/// Clear the dedup cache (all tasks when `task_id` is `None`); called on context compression.
pub fn reset_skill_view_dedup(task_id: Option<&str>) {
    let mut guard = registry().lock().unwrap_or_else(PoisonError::into_inner);
    match task_id {
        Some(task_id) => {
            guard.remove(task_id);
        }
        None => guard.clear(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[test]
    fn dedup_is_per_task_file_and_content_digest() {
        let _guard = serial();
        reset_skill_view_dedup(None);
        let payload = json!({"name": "demo", "success": true});
        let full = r#"{"success": true, "name": "demo", "content": "body"}"#;
        assert!(dedup_skill_view(Some("t1"), "demo", None, &payload, full).is_none());
        let stub: Value = serde_json::from_str(
            &dedup_skill_view(Some("t1"), "demo", None, &payload, full).unwrap(),
        )
        .unwrap();
        assert_eq!(stub["success"], true);
        assert_eq!(stub["status"], "unchanged");
        assert_eq!(stub["name"], "demo");
        assert_eq!(stub["file"], "SKILL.md");
        assert_eq!(stub["dedup"], true);
        assert_eq!(stub["content_returned"], false);
        // Other task / no task / other file never dedup.
        assert!(dedup_skill_view(Some("t2"), "demo", None, &payload, full).is_none());
        assert!(dedup_skill_view(None, "demo", None, &payload, full).is_none());
        let linked =
            r#"{"success": true, "name": "demo", "file": "references/a.md", "content": "ref"}"#;
        assert!(
            dedup_skill_view(
                Some("t1"),
                "demo",
                Some("references/a.md"),
                &payload,
                linked
            )
            .is_none()
        );
        assert!(
            dedup_skill_view(
                Some("t1"),
                "demo",
                Some("references/a.md"),
                &payload,
                linked
            )
            .is_some()
        );
        // Changed content serves full again and updates the digest.
        let changed = r#"{"success": true, "name": "demo", "content": "body2"}"#;
        assert!(dedup_skill_view(Some("t1"), "demo", None, &payload, changed).is_none());
        // Reset clears.
        reset_skill_view_dedup(Some("t1"));
        assert!(dedup_skill_view(Some("t1"), "demo", None, &payload, changed).is_none());
    }

    #[test]
    fn setup_needed_views_are_never_deduped() {
        let _guard = serial();
        reset_skill_view_dedup(None);
        let setup = json!({"name": "demo", "setup_needed": true});
        let result = r#"{"success": true, "name": "demo", "setup_needed": true}"#;
        assert!(dedup_skill_view(Some("t"), "demo", None, &setup, result).is_none());
        assert!(dedup_skill_view(Some("t"), "demo", None, &setup, result).is_none());
        let readiness = json!({"name": "demo", "readiness_status": "setup_needed"});
        assert!(dedup_skill_view(Some("t"), "demo", None, &readiness, result).is_none());
    }

    #[test]
    fn cap_fifo_and_release_replaced_view() {
        let _guard = serial();
        reset_skill_view_dedup(None);
        let payload = json!({"name": "demo"});
        for index in 0..(SKILL_VIEW_DEDUP_CAP + 5) {
            let result = format!("result-{index}");
            let file = format!("references/{index}.md");
            assert!(dedup_skill_view(Some("t"), "demo", Some(&file), &payload, &result).is_none());
        }
        // Oldest evicted, newest retained.
        assert!(
            dedup_skill_view(
                Some("t"),
                "demo",
                Some("references/0.md"),
                &payload,
                "result-0"
            )
            .is_none()
        );
        let latest_index = SKILL_VIEW_DEDUP_CAP + 4;
        let latest_file = format!("references/{latest_index}.md");
        let latest = format!("result-{latest_index}");
        assert!(
            dedup_skill_view(Some("t"), "demo", Some(&latest_file), &payload, &latest).is_some()
        );

        reset_skill_view_dedup(None);
        let result = "full content here";
        assert!(
            dedup_skill_view_with_call(Some("t"), "demo", None, &payload, result, Some("call-1"))
                .is_none()
        );
        // Appended notice keeps the prefix intact.
        release_replaced_skill_view(Some("t"), "call-1", "full content here\nnotice");
        assert!(dedup_skill_view(Some("t"), "demo", None, &payload, result).is_some());
        // Replaced by a spill preview releases it.
        reset_skill_view_dedup(Some("t"));
        assert!(
            dedup_skill_view_with_call(Some("t"), "demo", None, &payload, result, Some("call-2"))
                .is_none()
        );
        release_replaced_skill_view(Some("t"), "call-2", "preview...");
        assert!(dedup_skill_view(Some("t"), "demo", None, &payload, result).is_none());

        // Batch release helper handles changed contents.
        reset_skill_view_dedup(None);
        assert!(
            dedup_skill_view_with_call(Some("t"), "demo", None, &payload, result, Some("call-3"))
                .is_none()
        );
        release_replaced_skill_views(
            Some("t"),
            &[(Some("call-3".to_owned()), Some("stub".to_owned()))],
            &[Some(result.to_owned())],
        );
        assert!(dedup_skill_view(Some("t"), "demo", None, &payload, result).is_none());
    }
}
