//! Append-only, tail-able live transcripts for background subagents.
//!
//! Mirrors the bounded slice of upstream `agent/subagents/live_log.py`: one log per child under
//! `<profile>/cache/delegation/live/<delegation_id>/task-<n>.log`, created with a header at
//! dispatch, every line credential-redacted, and bounded tail reads for RPC/CLI surfaces.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::Value;

use crate::monitoring::redaction::redact_for_export;

const ASSISTANT_MAX: usize = 600;
const ARGS_MAX: usize = 220;
const RESULT_MAX: usize = 400;
const KICKOFF_MAX: usize = 500;
const STREAM_FLUSH_CHARS: usize = 4000;

/// Root for live transcripts pinned to one profile home (never an ambient home).
pub fn live_transcript_root(profile_root: &Path) -> PathBuf {
    profile_root
        .join("cache")
        .join("delegation")
        .join("live")
}

fn redact(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    redact_for_export(Some(text)).unwrap_or_else(|| "[line withheld: redaction unavailable]".to_owned())
}

fn one_line(text: &str, limit: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = collapsed.chars().count();
    if count <= limit {
        collapsed
    } else {
        let head: String = collapsed.chars().take(limit).collect();
        format!("{head} …(+{} chars)", count - limit)
    }
}

fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

struct WriterState {
    ok: bool,
    stream: String,
}

/// A single child's live transcript writer. Cloning shares the file/state; every write is
/// best-effort and redacted before touching disk.
#[derive(Clone)]
pub struct LiveTranscriptWriter {
    path: PathBuf,
    state: Arc<Mutex<WriterState>>,
}

impl std::fmt::Debug for LiveTranscriptWriter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LiveTranscriptWriter")
            .field("path", &self.path)
            .finish()
    }
}

impl LiveTranscriptWriter {
    /// Create a pre-headered transcript for one child task.
    pub fn create(
        profile_root: &Path,
        delegation_id: &str,
        task_index: usize,
        goal: &str,
        context: Option<&str>,
        started_at: f64,
    ) -> std::io::Result<Self> {
        let directory = live_transcript_root(profile_root).join(delegation_id);
        fs::create_dir_all(&directory)?;
        let path = directory.join(format!("task-{task_index}.log"));
        let goal_line = one_line(goal, KICKOFF_MAX);
        let header = format!(
            "=== Hermes subagent live transcript ===\ndelegation: {delegation_id}   task: {task_index}\ngoal: {}\nstarted: {started_at:.3}\n(append-only; tail me while the subagent runs)\n{}\n",
            redact(&goal_line),
            "=".repeat(40)
        );
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)?;
        file.write_all(header.as_bytes())?;
        let writer = Self {
            path,
            state: Arc::new(Mutex::new(WriterState {
                ok: true,
                stream: String::new(),
            })),
        };
        let kickoff = match context.map(str::trim).filter(|text| !text.is_empty()) {
            Some(context) => format!(
                "kickoff: {goal_line} | context: {}",
                one_line(context, KICKOFF_MAX)
            ),
            None => format!("kickoff: {goal_line}"),
        };
        writer.event("user", &kickoff);
        Ok(writer)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn path_string(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    /// Append one redacted line (`role | text`) bounded to `limit` chars.
    pub fn event(&self, role: &str, text: &str) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.ok {
            return;
        }
        let line = format!("{role:<9}| {}\n", redact(text));
        if append_line(&self.path, line.trim_end_matches('\n')).is_err() {
            state.ok = false;
        }
    }

    fn line(&self, role: &str, text: &str, limit: usize) {
        let text = one_line(text, limit);
        if !text.is_empty() {
            self.event(role, &text);
        }
    }

    pub fn assistant_text(&self, text: &str) {
        self.line("assistant", text, ASSISTANT_MAX);
    }

    pub fn tool_start(&self, name: &str, args_preview: Option<&str>) {
        self.flush_stream();
        let preview = args_preview.map_or_else(String::new, |text| {
            if text.chars().count() > ARGS_MAX {
                let short: String = text.chars().take(ARGS_MAX).collect();
                format!("{short}…")
            } else {
                text.to_owned()
            }
        });
        self.event("tool", &format!("-> {name}({preview})"));
    }

    pub fn tool_result(&self, name: &str, result: &str, is_error: bool) {
        let status = if is_error { "ERROR" } else { "ok" };
        self.line(
            "result",
            &format!("{name} {status}: {result}"),
            RESULT_MAX,
        );
    }

    pub fn add_stream_delta(&self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.ok {
            return;
        }
        state.stream.push_str(delta);
        if state.stream.chars().count() >= STREAM_FLUSH_CHARS {
            let buffered = std::mem::take(&mut state.stream);
            drop(state);
            self.assistant_text(&buffered);
        }
    }

    pub fn flush_stream(&self) {
        let buffered = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut state.stream)
        };
        if !buffered.is_empty() {
            self.assistant_text(&buffered);
        }
    }

    pub fn marker(&self, text: &str) {
        self.flush_stream();
        self.line("final", &one_line(text, ASSISTANT_MAX), ASSISTANT_MAX);
    }

    pub fn finalize(&self, entry: &Value) {
        let status = entry
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let mut parts = vec![format!("end status={status}")];
        if let Some(exit_reason) = entry.get("exit_reason").and_then(Value::as_str) {
            parts.push(format!("exit_reason={exit_reason}"));
        }
        if let Some(error) = entry.get("error").and_then(Value::as_str) {
            parts.push(format!("error: {}", one_line(error, RESULT_MAX)));
        }
        let text = parts.join(" ");
        self.marker(&text);
    }

    /// Bounded UTF-8-safe tail read of this transcript.
    pub fn read_tail(&self, max_bytes: usize) -> Option<(String, bool)> {
        read_tail_path(&self.path, max_bytes)
    }
}

/// Read at most `max_bytes` from the end of a transcript path. Returns `(text, truncated)`.
pub fn read_tail_path(path: &Path, max_bytes: usize) -> Option<(String, bool)> {
    let bytes = fs::read(path).ok()?;
    let truncated = bytes.len() > max_bytes;
    let start = bytes.len().saturating_sub(max_bytes);
    Some((
        String::from_utf8_lossy(&bytes[start..]).into_owned(),
        truncated,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_redacts_and_tails() {
        let dir = tempfile::tempdir().unwrap();
        let writer = LiveTranscriptWriter::create(
            dir.path(),
            "deleg_1",
            0,
            "inspect key=sk-proj-secretvalue1234567890",
            None,
            12.5,
        )
        .unwrap();
        writer.tool_start("read_file", Some("{\"path\":\"a\"}"));
        writer.assistant_text("done with Bearer abcdefghijklmnop");
        writer.finalize(&serde_json::json!({"status": "completed"}));
        let text = fs::read_to_string(writer.path()).unwrap();
        assert!(text.contains("kickoff: inspect"));
        assert!(!text.contains("secretvalue1234567890"));
        assert!(!text.contains("abcdefghijklmnop"));
        assert!(text.contains("end status=completed"));
        let (tail, truncated) = writer.read_tail(64).unwrap();
        assert!(truncated);
        assert!(tail.len() <= 64);
        assert!(live_transcript_root(dir.path()).ends_with("live"));
    }
}
