//! Archive-before-stub for compacted tool results, after the pinned upstream
//! `tools/results.py` (`write_pruned_original`, `archive_pruned_originals`,
//! `archive_compaction_drops`, `has_archive_pointer`, `archive_list_for_summary`)
//! and `agent/context_compressor_window.py` (`_offload_window_results`).
//!
//! Every tool result a prune or compaction shortens can be written byte-exact under
//! `<profile>/cache/pruned/` before its stub names the file. A failed write puts the original row
//! back, so no committed stub ever loses its body. Only local host files are ported here.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use chrono::Utc;
use hermes_contracts::Message;
use regex::Regex;
use serde_json::Value;

pub const PRUNED_SUBDIR: &str = "cache/pruned";
pub const ARCHIVE_POINTER_SEP: &str = " — full result: ";
pub const ARCHIVE_LIST_HEADING: &str =
    "Archived tool output (exact originals; read_file a path to recover one):";

/// What `archive_pruned_originals` changed: the rows, host files written, and rows reverted
/// because their archive write failed.
pub(super) struct ArchivedRows {
    pub rows: Vec<Message>,
    pub written: Vec<PathBuf>,
    pub reverted: usize,
}

/// The files a compaction commit wrote, for cleanup if the compaction is rejected.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WrittenArchives {
    pub paths: Vec<PathBuf>,
}

/// Remove archives written for a compaction that never committed.
pub fn discard_archives(paths: &[PathBuf]) {
    for path in paths {
        let _ = fs::remove_file(path);
    }
}

fn archive_pointer_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r" — full result: \S*cache/pruned/[A-Za-z0-9_.-]+")
            .expect("archive pointer pattern")
    })
}

fn archive_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"cache/pruned/([A-Za-z0-9_.-]+)").expect("archive ref pattern"))
}

fn unsafe_filename_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9_.-]+").expect("unsafe filename pattern"))
}

/// `has_archive_pointer`: already a prune stub naming its archived original.
pub(super) fn has_archive_pointer(content: &str) -> bool {
    content.chars().count() < 2_000
        && content.contains(ARCHIVE_POINTER_SEP)
        && archive_pointer_re().is_match(content)
}

/// `_with_pointer`: append the archive pointer to a stub.
fn with_pointer(content: &str, display_path: &str) -> String {
    format!("{content}{ARCHIVE_POINTER_SEP}{display_path}")
}

fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// `display_hermes_home`: `~/...` when the profile root sits under the user's home, else its path.
fn display_home(root: &Path) -> String {
    if let Some(home) = user_home()
        && let Ok(relative) = root.strip_prefix(&home)
    {
        let relative = relative.to_string_lossy().replace('\\', "/");
        return if relative.is_empty() {
            "~".to_owned()
        } else {
            format!("~/{relative}")
        };
    }
    let text = root.to_string_lossy().replace('\\', "/");
    let trimmed = text.trim_end_matches('/');
    if trimmed.is_empty() && text.starts_with('/') {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// `_archive_stub_path`: the `/`-separated path named in stubs and archive lists.
pub(super) fn archive_stub_path(root: &Path, host_path: &Path) -> String {
    let relative = host_path
        .strip_prefix(root)
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| {
            host_path
                .file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
        });
    format!("{}/{relative}", display_home(root))
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

fn take_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = sha256(data);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn md5_hex(data: &[u8]) -> String {
    let digest = md5(data);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Upstream `_dedupe_tool_results` identity: the first 12 lowercase hex chars of the MD5 of the
/// UTF-8 body (Python passes `errors="replace"`, which is unreachable for Rust `str`).
pub(super) fn dedupe_hash(content: &str) -> String {
    md5_hex(content.as_bytes())[..12].to_owned()
}

fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in message.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (index, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[index] = u32::from_be_bytes(*word);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }
    let mut out = [0u8; 32];
    for (index, word) in state.iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    let mut state: [u32; 4] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_le_bytes());
    for chunk in message.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (index, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            m[index] = u32::from_le_bytes(*word);
        }
        let (mut a, mut b, mut c, mut d) = (state[0], state[1], state[2], state[3]);
        for index in 0..64 {
            let (f, g) = match index {
                0..=15 => ((b & c) | (!b & d), index),
                16..=31 => ((d & b) | (!d & c), (5 * index + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * index + 5) % 16),
                _ => (c ^ (b | !d), (7 * index) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[index]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[index]));
            a = temp;
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
    }
    let mut out = [0u8; 16];
    for (index, word) in state.iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    out
}

/// `_safe_result_filename`.
fn safe_result_filename(raw_id: &str, ext: &str) -> String {
    let raw_id = if raw_id.is_empty() {
        "tool_result"
    } else {
        raw_id
    };
    let replaced = unsafe_filename_re().replace_all(raw_id, "_");
    let mut safe_stem = replaced.trim_matches(['.', '_', '-']).to_owned();
    let changed = safe_stem != raw_id;
    if safe_stem.is_empty() {
        safe_stem = "tool_result".to_owned();
    }
    if changed || char_len(&safe_stem) > 120 {
        let digest = sha256_hex(raw_id.as_bytes());
        let digest = &digest[..12];
        let truncated = take_chars(&safe_stem, 120);
        let truncated = truncated.trim_end_matches(['.', '_', '-']);
        let truncated = if truncated.is_empty() {
            "tool_result"
        } else {
            truncated
        };
        safe_stem = format!("{truncated}_{digest}");
    }
    format!("{safe_stem}.{ext}")
}

fn write_exclusive_verified(path: &Path, content: &str) -> bool {
    let Ok(mut file) = OpenOptions::new().write(true).create_new(true).open(path) else {
        return false;
    };
    let data = content.as_bytes();
    let wrote = file.write_all(data).and_then(|()| file.flush());
    if wrote.is_err() {
        drop(file);
        let _ = fs::remove_file(path);
        return false;
    }
    drop(file);
    match fs::read(path) {
        Ok(persisted) if persisted == data => true,
        _ => {
            let _ = fs::remove_file(path);
            false
        }
    }
}

/// `write_pruned_original`: archive one tool result's full original under `cache/pruned/`.
/// Returns `(host_path, stub_path)` or `None` when the write cannot be verified.
pub fn write_pruned_original(
    root: &Path,
    content: &str,
    session_id: &str,
    tool_name: &str,
    tool_call_id: &str,
) -> Option<(PathBuf, String)> {
    let ext = if serde_json::from_str::<Value>(content).is_ok() {
        "json"
    } else {
        "txt"
    };
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let short_id = sha256_hex(tool_call_id.as_bytes())[..8].to_owned();
    let archive_dir = root.join(PRUNED_SUBDIR);
    fs::create_dir_all(&archive_dir).ok()?;
    for attempt in 0..1_000usize {
        let suffix = if attempt == 0 {
            String::new()
        } else {
            format!("_{attempt}")
        };
        let raw = format!("{session_id}_{stamp}_{tool_name}_{short_id}{suffix}");
        let filename = safe_result_filename(&raw, ext);
        let host_path = archive_dir.join(filename);
        if host_path.exists() {
            continue;
        }
        if !write_exclusive_verified(&host_path, content) {
            if host_path.exists() {
                continue;
            }
            return None;
        }
        let stub_path = archive_stub_path(root, &host_path);
        return Some((host_path, stub_path));
    }
    None
}

fn expand_tilde(path: &str) -> Option<PathBuf> {
    if path == "~" {
        return user_home();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return user_home().map(|home| home.join(rest));
    }
    Some(PathBuf::from(path))
}

fn archive_name_valid(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// `_readback_archive_path`: a `read_file` of an existing file inside this home's `cache/pruned`
/// reuses that archive's display path instead of writing a second copy.
fn readback_archive_path(
    root: &Path,
    tool_name: &str,
    arguments: Option<&Value>,
) -> Option<String> {
    if tool_name != "read_file" {
        return None;
    }
    let path = arguments?
        .as_object()?
        .get("path")?
        .as_str()
        .filter(|path| !path.is_empty())?;
    let candidate = expand_tilde(path)?;
    if !candidate.is_absolute() {
        return None;
    }
    let candidate = fs::canonicalize(candidate).ok()?;
    if !candidate.is_file() {
        return None;
    }
    let archive_dir = fs::canonicalize(root.join(PRUNED_SUBDIR)).ok()?;
    if candidate.parent() != Some(archive_dir.as_path()) {
        return None;
    }
    let name = candidate.file_name()?.to_str()?;
    if !archive_name_valid(name) {
        return None;
    }
    Some(format!("{}/{PRUNED_SUBDIR}/{name}", display_home(root)))
}

/// `_calls_for_rows`: the nearest *preceding* assistant call for each row (a resumed history may
/// repeat a tool_call_id; a whole-transcript map would hand an older result a later call's args).
fn calls_for_rows(messages: &[Message]) -> Vec<(String, Option<Value>)> {
    let mut seen: HashMap<String, (String, Option<Value>)> = HashMap::new();
    let mut out = Vec::with_capacity(messages.len());
    for message in messages {
        let tool_call_id = match message {
            Message::Tool { tool_call_id, .. } => tool_call_id.as_str(),
            _ => "",
        };
        out.push(
            seen.get(tool_call_id)
                .cloned()
                .unwrap_or_else(|| ("unknown".to_owned(), None)),
        );
        if let Message::AssistantToolCalls { calls, .. } = message {
            for call in calls {
                seen.insert(
                    call.id.clone(),
                    (call.name.clone(), Some(call.arguments.clone())),
                );
            }
        }
    }
    out
}

fn tool_call_text(message: &Message) -> Option<(&str, &str)> {
    match message {
        Message::Tool {
            tool_call_id,
            content,
            ..
        } => Some((tool_call_id.as_str(), content.as_str())),
        _ => None,
    }
}

/// `archive_pruned_originals`: write every original of a tool row `pruned` changed and append its
/// archive pointer to the stub. A failed write reverts that row to its original body.
pub(super) fn archive_pruned_originals(
    root: &Path,
    messages: &[Message],
    pruned: &[Message],
    session_id: &str,
) -> ArchivedRows {
    let call_at = calls_for_rows(messages);
    let mut rows = pruned.to_vec();
    let mut written = Vec::new();
    let mut reverted = 0usize;
    let session_id = if session_id.is_empty() {
        "session"
    } else {
        session_id
    };
    for index in 0..messages.len().min(rows.len()) {
        let Some((_, original_content)) = tool_call_text(&messages[index]) else {
            continue;
        };
        let Some((_, replacement_content)) = tool_call_text(&rows[index]) else {
            continue;
        };
        if replacement_content == original_content || has_archive_pointer(original_content) {
            continue;
        }
        let (call_id, original_body) = tool_call_text(&messages[index]).expect("tool row");
        let (tool_name, arguments) = call_at
            .get(index)
            .cloned()
            .unwrap_or_else(|| ("unknown".to_owned(), None));
        if let Some(pointer) = readback_archive_path(root, &tool_name, arguments.as_ref()) {
            let replacement = with_pointer(replacement_content, &pointer);
            if let Message::Tool { content, .. } = &mut rows[index] {
                *content = replacement;
            }
            continue;
        }
        match write_pruned_original(root, original_body, session_id, &tool_name, call_id) {
            Some((host_path, stub_path)) => {
                let replacement = with_pointer(replacement_content, &stub_path);
                if let Message::Tool { content, .. } = &mut rows[index] {
                    *content = replacement;
                }
                written.push(host_path);
            }
            None => {
                if let Message::Tool { content, .. } = &mut rows[index] {
                    *content = original_body.to_owned();
                }
                reverted += 1;
            }
        }
    }
    ArchivedRows {
        rows,
        written,
        reverted,
    }
}

/// `strip_archive_list`: drop the generated archive-list blocks a compaction appended, leaving a
/// quoted heading in model-written summary text alone.
pub fn strip_archive_list(summary: &str) -> String {
    if !summary.contains(ARCHIVE_LIST_HEADING) {
        return summary.to_owned();
    }
    let pattern = format!(
        r"\n*{}(?:\n- [^\n]*cache/pruned/[A-Za-z0-9_.-]+)+",
        regex::escape(ARCHIVE_LIST_HEADING)
    );
    let regex = Regex::new(&pattern).expect("archive list block pattern");
    let bytes = summary.as_bytes();
    let mut out = String::with_capacity(summary.len());
    let mut cursor = 0usize;
    for found in regex.find_iter(summary) {
        let valid_end = found.end() == summary.len() || bytes[found.end()] == b'\n';
        if !valid_end || found.start() < cursor {
            continue;
        }
        out.push_str(&summary[cursor..found.start()]);
        cursor = found.end();
    }
    if cursor == 0 {
        return summary.to_owned();
    }
    out.push_str(&summary[cursor..]);
    out.trim_end().to_owned()
}

/// `pruned_archive_refs`: `cache/pruned/<name>` refs named by message rows.
pub(super) fn pruned_archive_refs(messages: &[Message]) -> BTreeSet<String> {
    let mut refs = BTreeSet::new();
    for message in messages {
        let text = match message {
            Message::User { content }
            | Message::Assistant { content, .. }
            | Message::Tool { content, .. } => content.as_str(),
            Message::AssistantToolCalls { content, .. } => content.as_deref().unwrap_or(""),
        };
        for captures in archive_ref_re().captures_iter(text) {
            if let Some(name) = captures.get(1) {
                refs.insert(format!("{PRUNED_SUBDIR}/{}", name.as_str()));
            }
        }
    }
    refs
}

/// `archive_list_for_summary`: deterministic list of archived originals that no kept row names.
pub(super) fn archive_list_for_summary(
    root: &Path,
    named: &BTreeSet<String>,
    kept: &[Message],
) -> String {
    let kept_refs = pruned_archive_refs(kept);
    let missing: Vec<&String> = named.difference(&kept_refs).collect();
    if missing.is_empty() {
        return String::new();
    }
    let mut out = format!("\n\n{ARCHIVE_LIST_HEADING}");
    for reference in missing {
        let host_path = root.join(reference);
        out.push_str(&format!("\n- {}", archive_stub_path(root, &host_path)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "hermes-archive-{label}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn hashes_match_reference_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(dedupe_hash("abc").len(), 12);
    }

    #[test]
    fn signed_out_pointer_and_filename_rules_match_upstream() {
        let pointer =
            "[read_file] read a.txt from line 1 (500 chars) — full result: ~/cache/pruned/a.txt";
        assert!(has_archive_pointer(pointer));
        assert!(!has_archive_pointer("plain"));
        assert_eq!(
            safe_result_filename("s1_20260101T000000Z_terminal_abcd", "txt"),
            "s1_20260101T000000Z_terminal_abcd.txt"
        );
        let unsafe_name = safe_result_filename("a/b c", "json");
        assert!(unsafe_name.starts_with("a_b_c_"));
        assert!(unsafe_name.ends_with(".json"));
    }

    #[test]
    fn write_archives_byte_exact_exclusive_and_reuses_readback() {
        let root = scratch("write");
        let first = write_pruned_original(&root, "first body", "s1", "terminal", "dup").unwrap();
        let second = write_pruned_original(&root, "second body", "s1", "terminal", "dup").unwrap();
        assert_ne!(first.0, second.0);
        assert_eq!(fs::read_to_string(&first.0).unwrap(), "first body");
        assert_eq!(fs::read_to_string(&second.0).unwrap(), "second body");
        assert!(first.1.contains("/cache/pruned/"));

        // A read_file of the archive reuses its pointer instead of copying again.
        let args = serde_json::json!({"path": first.0.to_string_lossy()});
        let pointer = readback_archive_path(&root, "read_file", Some(&args)).unwrap();
        assert_eq!(pointer, first.1);
        let original = vec![
            Message::AssistantToolCalls {
                calls: vec![hermes_contracts::ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: args,
                }],
                content: None,
                reasoning: Vec::new(),
            },
            Message::Tool {
                tool_call_id: "c1".into(),
                content: "1|original output\n".repeat(100),
                effect_disposition: None,
            },
        ];
        let pruned = vec![
            original[0].clone(),
            Message::Tool {
                tool_call_id: "c1".into(),
                content: "[read_file] read x from line 1 (1,800 chars)".into(),
                effect_disposition: None,
            },
        ];
        let archived = archive_pruned_originals(&root, &original, &pruned, "s1");
        assert_eq!(archived.reverted, 0);
        assert!(archived.written.is_empty());
        let Message::Tool { content, .. } = &archived.rows[1] else {
            panic!("tool row");
        };
        assert!(content.ends_with(&pointer));
        let entries: Vec<_> = fs::read_dir(root.join(PRUNED_SUBDIR))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_failed_write_reverts_the_stub_and_existing_pointer_is_not_archived_again() {
        let root = scratch("revert");
        // Make cache/pruned a file so create_dir_all fails.
        fs::create_dir_all(root.join("cache")).unwrap();
        fs::write(root.join(PRUNED_SUBDIR), "not a dir").unwrap();
        let original = vec![Message::Tool {
            tool_call_id: "c1".into(),
            content: "original".repeat(100),
            effect_disposition: None,
        }];
        let pruned = vec![Message::Tool {
            tool_call_id: "c1".into(),
            content: "stub".into(),
            effect_disposition: None,
        }];
        let archived = archive_pruned_originals(&root, &original, &pruned, "s1");
        assert_eq!(archived.reverted, 1);
        assert_eq!(archived.rows, original);

        let root2 = scratch("pointer");
        let pointer = "[old result] — full result: ~/cache/pruned/old.txt".to_owned();
        let original = vec![Message::Tool {
            tool_call_id: "c1".into(),
            content: pointer.clone(),
            effect_disposition: None,
        }];
        let pruned = vec![Message::Tool {
            tool_call_id: "c1".into(),
            content: "shorter".into(),
            effect_disposition: None,
        }];
        let archived = archive_pruned_originals(&root2, &original, &pruned, "s1");
        assert_eq!(archived.rows, pruned);
        assert!(archived.written.is_empty());
        assert!(!root2.join(PRUNED_SUBDIR).exists());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&root2);
    }

    #[test]
    fn stripping_removes_only_generated_list_blocks_not_a_quoted_heading() {
        let block = format!(
            "\n\n{ARCHIVE_LIST_HEADING}\n- ~/.hermes/cache/pruned/a.txt\n- ~/.hermes/cache/pruned/b.json"
        );
        let quoted = format!(
            "## User said\n\"why does {ARCHIVE_LIST_HEADING} keep growing?\"\n## Recovery\nread_file the paths"
        );
        assert_eq!(
            strip_archive_list(&format!("{quoted}{block}{block}")),
            quoted
        );
        assert_eq!(strip_archive_list("plain summary"), "plain summary");
    }

    #[test]
    fn discard_archives_removes_written_files_and_ignores_missing_paths() {
        let root = scratch("discard");
        let first = write_pruned_original(&root, "first body", "s1", "terminal", "c1").unwrap();
        let second = write_pruned_original(&root, "second body", "s1", "terminal", "c2").unwrap();
        assert!(first.0.exists() && second.0.exists());
        let missing = root.join(PRUNED_SUBDIR).join("already-gone.txt");
        discard_archives(&[first.0.clone(), missing, second.0.clone()]);
        assert!(!first.0.exists());
        assert!(!second.0.exists());
        // Idempotent cleanup: discarding again is a no-op.
        discard_archives(&[first.0, second.0]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn archive_list_names_only_archives_the_kept_rows_omit() {
        let root = scratch("list");
        let named: BTreeSet<String> = [
            "cache/pruned/a.txt".to_owned(),
            "cache/pruned/b.json".to_owned(),
        ]
        .into();
        let kept = vec![Message::User {
            content: "read ~/cache/pruned/a.txt".into(),
        }];
        let list = archive_list_for_summary(&root, &named, &kept);
        assert!(list.starts_with(&format!("\n\n{ARCHIVE_LIST_HEADING}")));
        assert!(list.contains("- ~/cache/pruned/b.json") || list.contains("/cache/pruned/b.json"));
        assert!(!list.contains("cache/pruned/a.txt"));
        let _ = fs::remove_dir_all(&root);
    }
}
