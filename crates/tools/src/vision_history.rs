//! History-reuse budgets for native vision embeds (`tools/vision_tools_history_budget.py`).
//!
//! A native `vision_analyze` result bakes the image into conversation history, where it is
//! re-sent on every later API call. `vision.embed_target_bytes` bounds one embed's size and
//! `vision.max_calls_per_image` bounds how often the same image may be embedded per session.
//! Region crops share the same image identity; data URLs hash, URLs drop fragments, and local
//! paths resolve symlinks/`~`.

use std::collections::{HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde_json::json;
use sha2::{Digest, Sha256};

pub const DEFAULT_EMBED_TARGET_BYTES: usize = 256 * 1024;
pub const MIN_EMBED_TARGET_BYTES: usize = 64 * 1024;
pub const MAX_EMBED_TARGET_BYTES: usize = 4 * 1024 * 1024;
pub const SUBAGENT_REPEAT_CAP: i64 = 3;
pub const REPEAT_COUNTS_MAX_KEYS: usize = 4096;
/// Long-edge cap for a native history embed (`_EMBED_MAX_DIMENSION`).
pub const EMBED_MAX_DIMENSION: u32 = 8000;

/// Clamp `vision.embed_target_bytes` to 64 KiB..4 MiB, defaulting to 256 KiB.
pub fn resolve_embed_target_bytes(configured: Option<usize>) -> usize {
    configured
        .unwrap_or(DEFAULT_EMBED_TARGET_BYTES)
        .clamp(MIN_EMBED_TARGET_BYTES, MAX_EMBED_TARGET_BYTES)
}

/// Per-image embed cap: explicit `vision.max_calls_per_image` applies everywhere; unset gives
/// 3 inside a delegated subagent and unlimited on the main agent (`0` = unlimited).
pub fn resolve_repeat_cap(configured: Option<i64>, delegated_child: bool) -> i64 {
    match configured {
        Some(value) => value.max(0),
        None if delegated_child => SUBAGENT_REPEAT_CAP,
        None => 0,
    }
}

fn expand_home(raw: &str) -> String {
    if (raw == "~" || raw.starts_with("~/") || raw.starts_with("~\\"))
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        let home = PathBuf::from(home);
        if raw == "~" {
            return home.to_string_lossy().into_owned();
        }
        return home.join(&raw[2..]).to_string_lossy().into_owned();
    }
    raw.to_owned()
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_local_path(raw: &str) -> PathBuf {
    let expanded = expand_home(raw);
    let candidate = PathBuf::from(expanded);
    let absolute = if candidate.is_absolute() {
        candidate
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&candidate))
            .unwrap_or(candidate)
    };
    std::fs::canonicalize(&absolute).unwrap_or_else(|_| normalize_lexical(&absolute))
}

/// Stable identity for an image source (`_image_key`): local paths resolve, URLs drop their
/// fragment, data URLs hash. Region crops are not part of the key.
pub fn image_key(image_url: &str) -> String {
    if image_url.starts_with("data:") {
        let digest = Sha256::digest(image_url.as_bytes());
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        return format!("data:{}", &hex[..32]);
    }
    let stripped = image_url.split('#').next().unwrap_or("");
    let stripped = stripped.strip_prefix("file://").unwrap_or(stripped);
    if stripped.contains("://") {
        return format!("url:{stripped}");
    }
    format!("file:{}", resolve_local_path(stripped).display())
}

fn repeat_refusal_message(count: i64, cap: i64) -> String {
    format!(
        "vision_analyze refused: this image has already been loaded into context {count} time(s) in this session (region crops of the same file count too), and every native load re-sends the full image on each later API call. Answer from what you can already see, or ask the user. (vision.max_calls_per_image = {cap}; 0 = unlimited)"
    )
}

/// JSON refusal returned when the per-session per-image embed cap is already spent.
pub fn repeat_refusal_json(count: i64, cap: i64) -> String {
    crate::media::tool_error(&repeat_refusal_message(count, cap), Some(false))
}

/// Text tool result when `image_url` already rides the active user turn natively. A region crop
/// still embeds because it returns new detail.
pub fn native_turn_duplicate(
    image_url: &str,
    region: Option<&[i64; 4]>,
    native_turn_images: &[String],
) -> Option<String> {
    if region.is_some() || native_turn_images.is_empty() {
        return None;
    }
    let key = image_key(image_url);
    if !native_turn_images
        .iter()
        .any(|candidate| image_key(candidate) == key)
    {
        return None;
    }
    Some(
        json!({
            "success": true,
            "already_in_context": true,
            "message": "This image is already attached natively to the current user message — you can see it now. Answer with your built-in vision; pass a `region` to zoom into part of it."
        })
        .to_string(),
    )
}

/// Injectable per-session/per-image embed counter seam.
pub trait VisionHistoryBudget: Send + Sync {
    /// Atomically reserve one embed slot: `Ok(())` when under `cap` (or `cap <= 0`),
    /// `Err(current_count)` when the cap is spent.
    fn reserve(&self, session: &str, image_url: &str, cap: i64) -> Result<(), i64>;
    /// Count one successful uncapped embed.
    fn record(&self, session: &str, image_url: &str);
    /// Give back a slot reserved by [`Self::reserve`] when the embed did not happen.
    fn release(&self, session: &str, image_url: &str);
}

/// In-memory bounded counter map (evicts the oldest `(session, image)` entries).
#[derive(Debug)]
pub struct MemoryVisionHistory {
    max_keys: usize,
    state: Mutex<HistoryState>,
}

#[derive(Debug, Default)]
struct HistoryState {
    counts: HashMap<(String, String), i64>,
    order: VecDeque<(String, String)>,
}

impl Default for MemoryVisionHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryVisionHistory {
    pub fn new() -> Self {
        Self::with_max_keys(REPEAT_COUNTS_MAX_KEYS)
    }

    pub fn with_max_keys(max_keys: usize) -> Self {
        Self {
            max_keys: max_keys.max(1),
            state: Mutex::new(HistoryState::default()),
        }
    }

    fn increment_locked(state: &mut HistoryState, max_keys: usize, key: (String, String)) {
        if let Some(count) = state.counts.get_mut(&key) {
            *count += 1;
            return;
        }
        while state.counts.len() >= max_keys {
            let Some(oldest) = state.order.pop_front() else {
                break;
            };
            state.counts.remove(&oldest);
        }
        state.order.push_back(key.clone());
        state.counts.insert(key, 1);
    }

    fn key(session: &str, image_url: &str) -> (String, String) {
        (session.to_owned(), image_key(image_url))
    }
}

impl VisionHistoryBudget for MemoryVisionHistory {
    fn reserve(&self, session: &str, image_url: &str, cap: i64) -> Result<(), i64> {
        if cap <= 0 {
            return Ok(());
        }
        let key = Self::key(session, image_url);
        let mut guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let count = guard.counts.get(&key).copied().unwrap_or(0);
        if count < cap {
            Self::increment_locked(&mut guard, self.max_keys, key);
            Ok(())
        } else {
            Err(count)
        }
    }

    fn record(&self, session: &str, image_url: &str) {
        let key = Self::key(session, image_url);
        let mut guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
        Self::increment_locked(&mut guard, self.max_keys, key);
    }

    fn release(&self, session: &str, image_url: &str) {
        let key = Self::key(session, image_url);
        let mut guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
        match guard.counts.get_mut(&key) {
            Some(count) if *count > 1 => *count -= 1,
            Some(_) => {
                guard.counts.remove(&key);
            }
            None => {}
        }
    }
}

static GLOBAL_HISTORY: LazyLock<MemoryVisionHistory> = LazyLock::new(MemoryVisionHistory::new);

/// Process-wide default counter matching upstream module-level `_repeat_counts`.
#[derive(Clone, Copy, Debug, Default)]
pub struct GlobalVisionHistory;

impl VisionHistoryBudget for GlobalVisionHistory {
    fn reserve(&self, session: &str, image_url: &str, cap: i64) -> Result<(), i64> {
        GLOBAL_HISTORY.reserve(session, image_url, cap)
    }

    fn record(&self, session: &str, image_url: &str) {
        GLOBAL_HISTORY.record(session, image_url);
    }

    fn release(&self, session: &str, image_url: &str) {
        GLOBAL_HISTORY.release(session, image_url);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embed_target_and_repeat_cap_clamp_like_upstream() {
        assert_eq!(resolve_embed_target_bytes(None), DEFAULT_EMBED_TARGET_BYTES);
        assert_eq!(resolve_embed_target_bytes(Some(1)), MIN_EMBED_TARGET_BYTES);
        assert_eq!(
            resolve_embed_target_bytes(Some(64 * 1024 * 1024)),
            MAX_EMBED_TARGET_BYTES
        );
        assert_eq!(resolve_repeat_cap(None, false), 0);
        assert_eq!(resolve_repeat_cap(None, true), SUBAGENT_REPEAT_CAP);
        assert_eq!(resolve_repeat_cap(Some(1), true), 1);
        assert_eq!(resolve_repeat_cap(Some(0), true), 0);
        assert_eq!(resolve_repeat_cap(Some(-2), false), 0);
    }

    #[test]
    fn image_keys_normalize_data_urls_fragments_and_local_paths() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("shot.png");
        std::fs::write(&file, b"x").unwrap();
        let key = image_key(&file.display().to_string());
        assert!(key.starts_with("file:"), "{key}");
        assert_eq!(key, image_key(&format!("file://{}#frag", file.display())));
        assert_eq!(key, image_key(&format!("{}#top", file.display())));
        assert_eq!(
            image_key("https://example.com/a.png#frag"),
            "url:https://example.com/a.png"
        );
        let data = "data:image/png;base64,AAAA";
        let key = image_key(data);
        assert!(key.starts_with("data:"));
        assert_eq!(key.len(), "data:".len() + 32);
        assert_eq!(key, image_key(data));
        assert_ne!(key, image_key("data:image/png;base64,AAAB"));
    }

    #[test]
    fn memory_history_reserves_atomically_caps_and_releases() {
        let history = MemoryVisionHistory::with_max_keys(2);
        assert!(history.reserve("s", "https://x/a.png", 2).is_ok());
        assert!(history.reserve("s", "https://x/a.png#crop", 2).is_ok());
        assert_eq!(history.reserve("s", "https://x/a.png", 2), Err(2));
        // Different session/image unaffected.
        assert!(history.reserve("other", "https://x/a.png", 2).is_ok());
        history.release("s", "https://x/a.png");
        assert!(history.reserve("s", "https://x/a.png", 2).is_ok());
        // Uncapped recording still counts and bounds the key map.
        history.record("uncapped", "https://x/b.png");
        history.record("uncapped", "https://x/c.png");
        let guard = history.state.lock().unwrap();
        assert!(guard.counts.len() <= 2);
    }

    #[test]
    fn native_turn_duplicate_skips_regions_and_reports_attached() {
        let duplicate = native_turn_duplicate(
            "https://example.com/a.png#x",
            None,
            &["https://example.com/a.png".to_owned()],
        )
        .expect("duplicate");
        assert!(
            duplicate.contains("\"already_in_context\":true"),
            "{duplicate}"
        );
        assert!(
            native_turn_duplicate(
                "https://example.com/a.png",
                Some(&[0, 0, 1, 1]),
                &["https://example.com/a.png".to_owned()],
            )
            .is_none()
        );
        assert!(
            native_turn_duplicate(
                "https://example.com/b.png",
                None,
                &["https://example.com/a.png".to_owned()]
            )
            .is_none()
        );
    }
}
