//! Cron run-document archive writer and `context_from` reader (`cron/scheduler_prompt.py`
//! `_inject_context_from` / `_archive_answer`, `cron/jobs.py:save_job_output`).
//!
//! Every run writes `cron/output/<job_id>/<timestamp>.md`. The document carries length frames
//! around the prompt and response so a quoted heading inside a prompt or answer can never be
//! mistaken for the writer-owned boundary. `context_from` reads the newest usable archive for
//! each referenced job (or `"self"` for continuity), skipping silent/empty answers and injecting
//! a bounded context block ahead of the prompt.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};

use crate::cron_log;

pub const MAX_CONTEXT_CHARS: usize = 8000;
pub const DEFAULT_OUTPUT_RETENTION: usize = 50;
const PROMPT_FRAME: &str = "**Prompt Characters:** ";
const RESPONSE_FRAME: &str = "**Response Characters:** ";
const PROMPT_HEADING: &str = "## Prompt\n\n";
const RESPONSE_HEADING: &str = "## Response\n\n";
const SELF_CONTEXT_INTRO: &str = "The following is this job's most recent non-silent output from a previous run. Use it for continuity: avoid repeating what was already reported, and continue where the last run left off.";
const UPSTREAM_CONTEXT_INTRO: &str = "The following is the most recent output from a preceding cron job. Use it as context for your analysis.";

fn safe_job_id(job_id: &str) -> bool {
    !job_id.is_empty()
        && job_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

fn output_dir(root: &Path, job_id: &str) -> Option<PathBuf> {
    safe_job_id(job_id).then(|| root.join("cron").join("output").join(job_id))
}

fn job_name(job: &Map<String, Value>, job_id: &str) -> String {
    job.get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(job_id)
        .to_owned()
}

fn normalize_newlines(text: &str) -> String {
    // Upstream `_normalize_newlines`: CRLF/CR -> LF, matching what text-mode reads return.
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn is_silence_response(text: &str) -> bool {
    let is_token = |line: &str| {
        matches!(
            line.trim().to_ascii_lowercase().as_str(),
            "[silent]" | "silent" | "no_reply" | "no reply"
        )
    };
    if is_token(text) {
        return true;
    }
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    lines.first().is_some_and(|line| is_token(line))
        || lines.last().is_some_and(|line| is_token(line))
}

/// Build the persisted run document (`cron/scheduler.py:_run_doc_header` + response frame).
pub fn render_run_document(
    job: &Map<String, Value>,
    job_id: &str,
    prompt: &str,
    response: &str,
    now_iso: &str,
    status: Option<&str>,
) -> String {
    let name = job_name(job, job_id);
    let prompt = normalize_newlines(prompt);
    let response = normalize_newlines(response);
    let schedule = job
        .get("schedule_display")
        .or_else(|| job.get("schedule").and_then(|value| value.get("display")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("N/A");
    let mut header = format!(
        "# Cron Job: {name}\n\n**Job ID:** {job_id}\n**Run Time:** {now_iso}\n**Schedule:** {schedule}\n"
    );
    if let Some(status) = status {
        header.push_str(&format!("**Status:** {status}\n"));
    }
    format!(
        "{header}\n{PROMPT_FRAME}{}\n{PROMPT_HEADING}{prompt}\n\n{RESPONSE_FRAME}{}\n{RESPONSE_HEADING}{response}\n",
        prompt.chars().count(),
        response.chars().count()
    )
}

/// Write one run document and prune the per-job archive to the default retention count.
#[allow(dead_code)]
pub fn save_run_document(
    root: &Path,
    job: &Map<String, Value>,
    job_id: &str,
    prompt: &str,
    response: &str,
    now_iso: &str,
    status: Option<&str>,
) -> Option<PathBuf> {
    save_run_document_with_retention(
        root,
        job,
        job_id,
        prompt,
        response,
        now_iso,
        status,
        DEFAULT_OUTPUT_RETENTION as i64,
    )
}

/// Write one run document honoring `cron.output_retention` (upstream `_cron_output_keep`):
/// non-positive retention disables pruning, otherwise only that many `*.md` run documents are
/// kept per job. The monitor snapshot (`monitor_last_output.txt`) and other non-markdown files
/// are never pruned so monitor diff state always survives archive rotation.
#[allow(clippy::too_many_arguments)]
pub fn save_run_document_with_retention(
    root: &Path,
    job: &Map<String, Value>,
    job_id: &str,
    prompt: &str,
    response: &str,
    now_iso: &str,
    status: Option<&str>,
    retention: i64,
) -> Option<PathBuf> {
    let dir = output_dir(root, job_id)?;
    std::fs::create_dir_all(&dir).ok()?;
    let document = render_run_document(job, job_id, prompt, response, now_iso, status);
    let stamp = chrono::DateTime::parse_from_rfc3339(now_iso)
        .map(|value| value.format("%Y-%m-%d_%H-%M-%S").to_string())
        .unwrap_or_else(|_| now_iso.replace([':', ' ', 'T', '+', 'Z'], "-"));
    let mut name = format!("{stamp}.md");
    let mut suffix = 1;
    while dir.join(&name).exists() {
        name = format!("{stamp}_{suffix}.md");
        suffix += 1;
    }
    let path = dir.join(&name);
    let mut temporary = tempfile::NamedTempFile::new_in(&dir).ok()?;
    std::io::Write::write_all(&mut temporary, document.as_bytes()).ok()?;
    temporary.persist(&path).ok()?;
    prune_archives(&dir, retention);
    Some(path)
}

fn prune_archives(dir: &Path, retention: i64) {
    if retention <= 0 {
        return;
    }
    let keep = usize::try_from(retention).unwrap_or(DEFAULT_OUTPUT_RETENTION);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|value| value.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        })
        .collect();
    files.sort_by(|left, right| right.file_name().cmp(&left.file_name()));
    for stale in files.into_iter().skip(keep) {
        let _ = std::fs::remove_file(stale);
    }
}

fn byte_index_after_chars(text: &str, start_byte: usize, count: usize) -> Option<usize> {
    let rest = text.get(start_byte..)?;
    if count == 0 {
        return Some(start_byte);
    }
    let mut seen = 0;
    for (offset, _) in rest.char_indices() {
        if seen == count {
            return Some(start_byte + offset);
        }
        seen += 1;
    }
    (seen == count).then_some(text.len())
}

fn parse_frame_info(
    document: &str,
    frame: &str,
    heading: &str,
    at: usize,
) -> Option<(usize, usize)> {
    let rest = document.get(at..)?;
    if at > 0 && document.as_bytes().get(at - 1) != Some(&b'\n') {
        return None;
    }
    let count_text = rest.strip_prefix(frame)?;
    let newline = count_text.find('\n')?;
    let count: usize = count_text[..newline].trim().parse().ok()?;
    let heading_start = at + frame.len() + newline + 1;
    if !document.get(heading_start..)?.starts_with(heading) {
        return None;
    }
    Some((count, heading_start + heading.len()))
}

fn find_frame(document: &str, frame: &str, heading: &str, from: usize) -> Option<(usize, usize)> {
    let mut search = from;
    while let Some(offset) = document.get(search..)?.find(frame) {
        let at = search + offset;
        if let Some(found) = parse_frame_info(document, frame, heading, at) {
            return Some(found);
        }
        search = at + frame.len();
    }
    None
}

/// Extract the reusable answer of a stored run document. `None` marks a silent/blank/truncated
/// document so the reader falls through to an older archive.
pub fn archive_answer(document: &str) -> Option<String> {
    let document = normalize_newlines(document);
    let document = document.as_str();
    let answer = if let Some((prompt_chars, prompt_start)) =
        find_frame(document, PROMPT_FRAME, PROMPT_HEADING, 0)
    {
        let prompt_end = byte_index_after_chars(document, prompt_start, prompt_chars)?;
        // Writer separator between prompt body and the response frame.
        let after_separator = prompt_end.checked_add(2)?;
        if document.get(prompt_end..after_separator) != Some("\n\n") {
            return None;
        }
        let (response_chars, response_start) =
            find_frame(document, RESPONSE_FRAME, RESPONSE_HEADING, after_separator)?;
        let tail = &document[response_start..];
        if tail.chars().count() != response_chars + 1 || !tail.ends_with('\n') {
            return None;
        }
        tail[..tail.len() - 1].trim().to_owned()
    } else if let Some(index) = document.rfind("## Response") {
        document[index + "## Response".len()..]
            .trim_start_matches('\n')
            .trim()
            .to_owned()
    } else {
        document.trim().to_owned()
    };
    if answer.is_empty() || is_silence_response(&answer) {
        return None;
    }
    Some(answer)
}

fn silent_audit_header(document: &str) -> bool {
    let document = normalize_newlines(document);
    let document = document.as_str();
    if !document.starts_with("# Cron Job:") {
        return false;
    }
    let boundary = ["\n---\n", "\n## Prompt", "\n**Prompt Characters:**"]
        .iter()
        .filter_map(|marker| document.find(marker))
        .min()
        .unwrap_or(document.len());
    let header = &document[..boundary];
    header.lines().any(|line| {
        line.starts_with("**Status:** no_change")
            || line.starts_with("**Status:** silent")
            || line.contains("Script gate returned `wakeAgent=false`")
    })
}

fn clip_to_context_budget(text: &str) -> String {
    if text.chars().count() <= MAX_CONTEXT_CHARS {
        return text.to_owned();
    }
    let keep = MAX_CONTEXT_CHARS / 2;
    let total = text.chars().count();
    let omitted = total - 2 * keep;
    let head: String = text.chars().take(keep).collect();
    let tail: String = text.chars().skip(total - keep).collect();
    format!("{head}\n\n[... {omitted} chars omitted ...]\n\n{tail}")
}

fn prepend_context_block(prompt: &str, heading: &str, intro: &str, body: &str) -> String {
    format!("## {heading}\n{intro}\n\n```\n{body}\n```\n\n{prompt}")
}

fn output_files_newest_first(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(PathBuf, std::time::SystemTime, std::ffi::OsString)> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|value| value.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        })
        .map(|path| {
            let modified = std::fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            let name = path
                .file_name()
                .map(|name| name.to_os_string())
                .unwrap_or_default();
            (path, modified, name)
        })
        .collect();
    // Upstream sorts by mtime descending; tie-break by filename so deterministic on coarse clocks.
    files.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| right.2.cmp(&left.2)));
    files.into_iter().map(|(path, _, _)| path).collect()
}

fn latest_usable_archive(root: &Path, source_job_id: &str, now: DateTime<Utc>) -> Option<String> {
    let dir = output_dir(root, source_job_id)?;
    for file in output_files_newest_first(&dir) {
        let document = std::fs::read_to_string(&file).map_err(|error| {
            cron_log::log_at(
                root,
                "WARNING",
                "cron.scheduler",
                &format!("context_from: failed to read output for job {source_job_id:?}: {error}"),
                now,
            );
            error
        });
        let document = match document {
            Ok(document) => document,
            Err(_) => continue,
        };
        let document = normalize_newlines(document.trim_start_matches('\u{feff}'));
        let document = document.as_str();
        if document.trim().is_empty() || silent_audit_header(document) {
            continue;
        }
        if let Some(answer) = archive_answer(document) {
            return Some(answer);
        }
    }
    None
}

fn context_from_ids(job: &Map<String, Value>, job_id: &str) -> (Vec<String>, Vec<String>) {
    let raw = job.get("context_from");
    let list: Vec<String> = match raw {
        Some(Value::String(value)) => vec![value.trim().to_owned()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(|value| value.trim().to_owned())
            .collect(),
        _ => Vec::new(),
    };
    let mut valid = Vec::new();
    let mut invalid = Vec::new();
    for value in list {
        let resolved = if value.eq_ignore_ascii_case("self") {
            job_id.to_owned()
        } else {
            value
        };
        if safe_job_id(&resolved) {
            valid.push(resolved);
        } else {
            invalid.push(resolved);
        }
    }
    (valid, invalid)
}

/// Prepend the latest usable output of each `context_from` job (or `"self"` continuity).
#[allow(dead_code)]
pub fn inject_context_from(
    root: &Path,
    job_id: &str,
    job: &Map<String, Value>,
    prompt: String,
) -> (String, bool) {
    inject_context_from_at(root, job_id, job, prompt, Utc::now())
}

/// [`inject_context_from`] with the scheduler's injected clock for deterministic log records.
pub fn inject_context_from_at(
    root: &Path,
    job_id: &str,
    job: &Map<String, Value>,
    prompt: String,
    now: DateTime<Utc>,
) -> (String, bool) {
    let mut prompt = prompt;
    let mut injected = false;
    let (source_ids, invalid) = context_from_ids(job, job_id);
    for bad in invalid {
        cron_log::log_at(
            root,
            "WARNING",
            "cron.scheduler",
            &format!("context_from: skipping invalid job_id {bad:?} for job_id={job_id:?}"),
            now,
        );
    }
    for source_id in source_ids {
        let Some(answer) = latest_usable_archive(root, &source_id, now) else {
            continue;
        };
        let clipped = clip_to_context_budget(&answer);
        if source_id == job_id {
            prompt = prepend_context_block(
                &prompt,
                "Your previous run's output",
                SELF_CONTEXT_INTRO,
                &clipped,
            );
        } else {
            prompt = prepend_context_block(
                &prompt,
                &format!("Output from job '{source_id}'"),
                UPSTREAM_CONTEXT_INTRO,
                &clipped,
            );
        }
        injected = true;
    }
    (prompt, injected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn job(extra: Value) -> Map<String, Value> {
        let mut base = json!({"id": "job-a", "name": "probe"});
        if let Some(extra) = extra.as_object() {
            for (key, value) in extra {
                base[key.as_str()] = value.clone();
            }
        }
        base.as_object().unwrap().clone()
    }

    #[test]
    fn archived_runs_round_trip_and_long_prompts_keep_the_response() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let long_prompt = "SKILL LINE\n".repeat(900);
        let answer = "CONCLUSION-MARKER-42";
        let job = job(json!({}));
        let path = save_run_document(
            root,
            &job,
            "job-a",
            &long_prompt,
            answer,
            "2030-01-01T10:00:00Z",
            None,
        )
        .unwrap();
        let document = std::fs::read_to_string(path).unwrap();
        assert_eq!(archive_answer(&document).as_deref(), Some(answer));
        assert!(!document.is_empty());
    }

    #[test]
    fn silent_responses_and_silent_audits_fall_through_to_older_archives() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let job = job(json!({"context_from": ["self"]}));
        save_run_document(
            root,
            &job,
            "job-a",
            "prompt",
            "OLDER-REAL-ANSWER",
            "2030-01-01T09:00:00Z",
            None,
        );
        save_run_document(
            root,
            &job,
            "job-a",
            "prompt",
            "[SILENT]",
            "2030-01-01T10:00:00Z",
            None,
        );
        save_run_document(
            root,
            &job,
            "job-a",
            "prompt",
            "SHOULD-SKIP",
            "2030-01-01T11:00:00Z",
            Some("no_change (agent run suppressed)"),
        );
        let (prompt, injected) = inject_context_from(root, "job-a", &job, "Next task".to_owned());
        assert!(injected, "{prompt}");
        assert!(prompt.contains("OLDER-REAL-ANSWER"), "{prompt}");
        assert!(!prompt.contains("[SILENT]"), "{prompt}");
        assert!(!prompt.contains("SHOULD-SKIP"), "{prompt}");
        assert!(prompt.contains("Your previous run's output"), "{prompt}");
        assert!(prompt.ends_with("Next task"), "{prompt}");
    }

    #[test]
    fn upstream_context_is_bounded_and_invalid_ids_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let source_dir = root.join("cron/output/job-b");
        std::fs::create_dir_all(&source_dir).unwrap();
        let big = format!("HEAD{}TAIL", "x".repeat(9000));
        std::fs::write(source_dir.join("2030-01-01_10-00-00.md"), big).unwrap();
        let job = job(json!({"context_from": ["job-b", "../../../etc/passwd"]}));
        let (prompt, injected) =
            inject_context_from(root, "job-a", &job, "Process the data above".to_owned());
        assert!(injected);
        assert!(prompt.contains("Output from job 'job-b'"));
        assert!(prompt.contains("HEAD") && prompt.contains("TAIL"));
        assert!(prompt.contains("chars omitted"));
        assert!(!prompt.contains(&"x".repeat(9000)));
        assert!(!prompt.contains("etc/passwd"));
        let log = std::fs::read_to_string(root.join("logs").join("agent.log")).unwrap();
        assert!(
            log.contains("WARNING cron.scheduler: context_from: skipping invalid job_id"),
            "{log}"
        );
    }

    #[test]
    fn truncated_writer_frame_is_unusable() {
        let document = "# Cron Job: x\n\n**Prompt Characters:** 4\n## Prompt\n\nhi\n\n**Response Characters:** 4\n## Response\n\nbody";
        assert_eq!(archive_answer(document), None);
    }

    #[test]
    fn crlf_archives_are_read_as_text_mode_newlines_and_written_normalized() {
        let job = job(json!({}));
        let document = "# Cron Job: x\r\n\r\n**Prompt Characters:** 2\r\n## Prompt\r\n\r\nhi\r\n\r\n**Response Characters:** 4\r\n## Response\r\n\r\nbody\r\n";
        assert_eq!(archive_answer(document).as_deref(), Some("body"));
        let rendered = render_run_document(
            &job,
            "job-a",
            "line1\r\nline2",
            "answer\rline",
            "2030-01-01T10:00:00Z",
            None,
        );
        assert!(!rendered.contains('\r'), "{rendered}");
        assert_eq!(archive_answer(&rendered).as_deref(), Some("answer\nline"));
        assert_eq!(rendered.matches("**Prompt Characters:** 11").count(), 1);
    }

    #[test]
    fn crlf_silent_audit_header_is_detected_as_suppressed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let output = root.join("cron/output/job-a");
        std::fs::create_dir_all(&output).unwrap();
        std::fs::write(
            output.join("2030-01-01_10-00-00.md"),
            "# Cron Job: a\r\n\r\n**Status:** no_change (agent run suppressed)\r\n\r\n## Prompt\r\n\r\nhi\r\n\r\n## Response\r\n\r\nSKIP\r\n",
        )
        .unwrap();
        let job = job(json!({"context_from": ["job-a"]}));
        let (_, injected) = inject_context_from(root, "job-a", &job, "next".to_owned());
        assert!(!injected);
    }

    #[test]
    fn retention_keeps_newest_documents_and_preserves_monitor_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let job = job(json!({"monitor_script": "mon.sh"}));
        let output = root.join("cron/output/job-a");
        std::fs::create_dir_all(&output).unwrap();
        std::fs::write(output.join("monitor_last_output.txt"), "snapshot").unwrap();
        for hour in 9..12 {
            save_run_document_with_retention(
                root,
                &job,
                "job-a",
                "prompt",
                &format!("answer {hour}"),
                &format!("2030-01-01T{hour:02}:00:00Z"),
                None,
                2,
            )
            .unwrap();
        }
        let mut names: Vec<String> = std::fs::read_dir(&output)
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "2030-01-01_10-00-00.md".to_owned(),
                "2030-01-01_11-00-00.md".to_owned(),
                "monitor_last_output.txt".to_owned(),
            ]
        );
        assert_eq!(
            std::fs::read_to_string(output.join("monitor_last_output.txt")).unwrap(),
            "snapshot"
        );
        // Non-positive retention disables pruning.
        for hour in 12..14 {
            save_run_document_with_retention(
                root,
                &job,
                "job-a",
                "prompt",
                "answer",
                &format!("2030-01-01T{hour:02}:00:00Z"),
                None,
                0,
            )
            .unwrap();
        }
        let docs = std::fs::read_dir(&output)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            })
            .count();
        assert_eq!(docs, 4);
    }
}
