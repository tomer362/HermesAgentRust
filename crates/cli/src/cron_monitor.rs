//! Monitor-mode cron support (`cron/monitor.py`): hash-suppressed change detection.
//!
//! A monitor job attaches a cheap source (`monitor_script` or `monitor_url`) to an LLM cron
//! job. Each tick runs the source FIRST and hashes its exact output bytes against the hash from
//! the last agent-triggering tick: unchanged suppresses the agent (silent `no_change` success),
//! changed/first run injects a "MONITOR CHANGE DETECTED" block (capped unified diff + new
//! output) into the prompt, and source failure is an error (never a change) that leaves the
//! stored hash untouched. The snapshot stays in `cron/output/<job_id>/monitor_last_output.txt`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::cron_log;
use crate::cron_script;

pub const MAX_DIFF_CHARS: usize = 4000;
pub const MAX_OUTPUT_CHARS: usize = 8000;
pub const URL_TIMEOUT_SECONDS: u64 = 30;
pub const MAX_URL_BYTES: usize = 262_144;
pub const MAX_URL_REDIRECTS: usize = 5;
const SNAPSHOT_FILENAME: &str = "monitor_last_output.txt";

#[derive(Clone, Debug, PartialEq)]
pub struct MonitorOutcome {
    pub ok: bool,
    pub changed: bool,
    pub first_run: bool,
    pub context_block: Option<String>,
    pub error: Option<String>,
    /// New `monitor_state` to persist when `ok && changed`.
    pub new_state: Option<Value>,
}

/// Exact UTF-8 byte hash (no whitespace/timestamp normalization).
pub fn hash_monitor_output(output: &str) -> String {
    let digest = Sha256::digest(output.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Bounded unified diff of previous vs current output, matching Python `difflib.unified_diff`
/// (`fromfile="previous"`, `tofile="current"`, `lineterm=""`): unchanged lines are context and
/// changes are grouped with `@@` hunk headers, then capped with the truncation marker.
pub fn build_monitor_diff(old: &str, new: &str) -> String {
    const MAX_LCS_LINES: usize = 1200;
    let old_lines: Vec<&str> = old.lines().take(MAX_LCS_LINES).collect();
    let new_lines: Vec<&str> = new.lines().take(MAX_LCS_LINES).collect();
    // LCS lengths; rows are old_lines.len()+1, cols new_lines.len()+1.
    let rows = old_lines.len() + 1;
    let cols = new_lines.len() + 1;
    let mut lcs = vec![0_u32; rows * cols];
    let index = |row: usize, col: usize| row * cols + col;
    for row in (0..old_lines.len()).rev() {
        for col in (0..new_lines.len()).rev() {
            lcs[index(row, col)] = if old_lines[row] == new_lines[col] {
                lcs[index(row + 1, col + 1)] + 1
            } else {
                lcs[index(row + 1, col)].max(lcs[index(row, col + 1)])
            };
        }
    }
    #[derive(Clone, Copy)]
    enum Op<'a> {
        Equal(&'a str),
        Delete(&'a str),
        Insert(&'a str),
    }
    let mut ops: Vec<Op<'_>> = Vec::with_capacity(old_lines.len() + new_lines.len());
    let (mut row, mut col) = (0, 0);
    while row < old_lines.len() || col < new_lines.len() {
        if row < old_lines.len() && col < new_lines.len() && old_lines[row] == new_lines[col] {
            ops.push(Op::Equal(old_lines[row]));
            row += 1;
            col += 1;
        } else if col < new_lines.len()
            && (row == old_lines.len() || lcs[index(row, col + 1)] > lcs[index(row + 1, col)])
        {
            ops.push(Op::Insert(new_lines[col]));
            col += 1;
        } else {
            ops.push(Op::Delete(old_lines[row]));
            row += 1;
        }
    }
    let changed: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(position, op)| (!matches!(op, Op::Equal(_))).then_some(position))
        .collect();
    if changed.is_empty() {
        return String::new();
    }
    // Group changed positions with 3 lines of context (difflib default n=3).
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for position in changed {
        let start = position.saturating_sub(3);
        let end = (position + 4).min(ops.len());
        match groups.last_mut() {
            Some((_, last_end)) if start <= *last_end => *last_end = (*last_end).max(end),
            _ => groups.push((start, end)),
        }
    }
    let format_range = |start: usize, length: usize| -> String {
        if length == 0 {
            format!("{},0", start.saturating_sub(1))
        } else if length == 1 {
            format!("{start}")
        } else {
            format!("{start},{length}")
        }
    };
    let mut out = String::from("--- previous\n+++ current\n");
    for (start, end) in groups {
        let mut old_before = 0;
        let mut new_before = 0;
        for op in &ops[..start] {
            match op {
                Op::Equal(_) => {
                    old_before += 1;
                    new_before += 1;
                }
                Op::Delete(_) => old_before += 1,
                Op::Insert(_) => new_before += 1,
            }
        }
        let mut old_len = 0;
        let mut new_len = 0;
        for op in &ops[start..end] {
            match op {
                Op::Equal(_) => {
                    old_len += 1;
                    new_len += 1;
                }
                Op::Delete(_) => old_len += 1,
                Op::Insert(_) => new_len += 1,
            }
        }
        let old_start = if old_len == 0 {
            old_before
        } else {
            old_before + 1
        };
        let new_start = if new_len == 0 {
            new_before
        } else {
            new_before + 1
        };
        out.push_str(&format!(
            "@@ -{} +{} @@\n",
            format_range(old_start, old_len),
            format_range(new_start, new_len)
        ));
        for op in &ops[start..end] {
            match op {
                Op::Equal(line) => {
                    out.push(' ');
                    out.push_str(line);
                }
                Op::Delete(line) => {
                    out.push('-');
                    out.push_str(line);
                }
                Op::Insert(line) => {
                    out.push('+');
                    out.push_str(line);
                }
            }
            out.push('\n');
        }
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    let trimmed = out.trim_end_matches('\n').to_owned();
    if trimmed.chars().count() > MAX_DIFF_CHARS {
        let mut capped: String = trimmed.chars().take(MAX_DIFF_CHARS).collect();
        capped.push_str("\n... [diff truncated]");
        capped
    } else {
        trimmed
    }
}

fn field<'a>(job: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    job.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub fn job_has_monitor(job: &Map<String, Value>) -> bool {
    field(job, "monitor_script").is_some() || field(job, "monitor_url").is_some()
}

fn safe_job_component(job_id: &str) -> Result<(), String> {
    if job_id.is_empty()
        || job_id
            .chars()
            .any(|ch| !(ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'))
    {
        return Err(format!("invalid job id for monitor snapshot: {job_id:?}"));
    }
    Ok(())
}

fn snapshot_path(root: &Path, job_id: &str) -> PathBuf {
    root.join("cron")
        .join("output")
        .join(job_id)
        .join(SNAPSHOT_FILENAME)
}

fn read_last_output(root: &Path, job_id: &str, now_iso: &str) -> String {
    let Ok(path) = safe_job_component(job_id).map(|()| snapshot_path(root, job_id)) else {
        return String::new();
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => text
            .trim_start_matches('\u{feff}')
            .replace("\r\n", "\n")
            .replace('\r', "\n"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            cron_log::log_at_iso(
                root,
                "WARNING",
                "cron.monitor",
                &format!("Monitor: failed to read last output for {job_id:?}: {error}"),
                now_iso,
            );
            String::new()
        }
    }
}

fn write_last_output(root: &Path, job_id: &str, output: &str) -> Result<(), String> {
    safe_job_component(job_id)?;
    let path = snapshot_path(root, job_id);
    let parent = path.parent().ok_or("monitor snapshot path has no parent")?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("create monitor snapshot dir: {error}"))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .map_err(|error| format!("create monitor snapshot temp file: {error}"))?;
    std::io::Write::write_all(&mut temporary, output.as_bytes())
        .map_err(|error| format!("write monitor snapshot: {error}"))?;
    temporary
        .persist(&path)
        .map_err(|error| format!("persist monitor snapshot: {}", error.error))?;
    Ok(())
}

async fn fetch_monitor_url(root: &Path, url: &str) -> (bool, String) {
    let mut current = url.trim().to_owned();
    if !current.to_ascii_lowercase().starts_with("http://")
        && !current.to_ascii_lowercase().starts_with("https://")
    {
        return (false, format!("monitor_url must be http(s): {url:?}"));
    }
    let allow_private = hermes_tools::media::allow_private(root);
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(URL_TIMEOUT_SECONDS))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("hermes-cron-monitor")
        .default_headers({
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(
                reqwest::header::ACCEPT_ENCODING,
                reqwest::header::HeaderValue::from_static("identity"),
            );
            headers
        })
        .build()
    {
        Ok(client) => client,
        Err(error) => return (false, format!("monitor_url client failed: {error}")),
    };
    for _ in 0..=MAX_URL_REDIRECTS {
        if !hermes_tools::web::safety::is_safe_url(&current, allow_private, &[]).await {
            return (
                false,
                "monitor_url blocked: private/internal or unsafe destination (intranet monitors need security.allow_private_urls: true)".to_owned(),
            );
        }
        let response = match client.get(&current).send().await {
            Ok(response) => response,
            Err(error) => return (false, format!("monitor_url fetch failed: {error}")),
        };
        if response.status().is_redirection() {
            let Some(location) = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return (
                    false,
                    "monitor_url redirect without a Location header".to_owned(),
                );
            };
            let base = match reqwest::Url::parse(&current) {
                Ok(url) => url,
                Err(error) => return (false, format!("monitor_url fetch failed: {error}")),
            };
            current = match base.join(location) {
                Ok(url) => url.to_string(),
                Err(error) => return (false, format!("monitor_url redirect failed: {error}")),
            };
            continue;
        }
        if !response.status().is_success() {
            return (
                false,
                format!("monitor_url fetch failed: HTTP {}", response.status()),
            );
        }
        let mut body = Vec::new();
        let mut response = response;
        while let Some(bytes) = match response.chunk().await {
            Ok(chunk) => chunk,
            Err(error) => return (false, format!("monitor_url fetch failed: {error}")),
        } {
            let remaining = MAX_URL_BYTES.saturating_sub(body.len());
            body.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
            if body.len() >= MAX_URL_BYTES {
                break;
            }
        }
        return (
            true,
            String::from_utf8_lossy(&body[..body.len().min(MAX_URL_BYTES)]).into_owned(),
        );
    }
    (
        false,
        format!("monitor_url exceeded {MAX_URL_REDIRECTS} redirects"),
    )
}

async fn run_monitor_source(
    root: &Path,
    job: &Map<String, Value>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> (bool, String) {
    if let Some(script) = field(job, "monitor_script") {
        return cron_script::run_script(
            root,
            script,
            field(job, "workdir"),
            field(job, "interpreter"),
            timeout,
            cancel,
        )
        .await;
    }
    if let Some(url) = field(job, "monitor_url") {
        return fetch_monitor_url(root, url).await;
    }
    (
        false,
        "monitor job has neither monitor_script nor monitor_url".to_owned(),
    )
}

/// Run the monitor source and decide whether the agent should run. On change/first run the new
/// snapshot is written before the agent runs (detection is the state boundary); `new_state` is
/// returned for the caller to persist on the job record. On failure nothing is persisted.
pub async fn check_monitor(
    root: &Path,
    job_id: &str,
    job: &Map<String, Value>,
    now_iso: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> MonitorOutcome {
    let (ok, output) = run_monitor_source(root, job, timeout, cancel).await;
    if !ok {
        cron_log::log_at_iso(
            root,
            "ERROR",
            "cron.monitor",
            &format!("Job '{job_id}': monitor source failed: {output}"),
            now_iso,
        );
        return MonitorOutcome {
            ok: false,
            changed: false,
            first_run: false,
            context_block: None,
            error: Some(output),
            new_state: None,
        };
    }
    let new_hash = hash_monitor_output(&output);
    let last_hash = job
        .get("monitor_state")
        .and_then(Value::as_object)
        .and_then(|state| state.get("last_output_hash"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    if last_hash.as_deref() == Some(new_hash.as_str()) {
        cron_log::log_at_iso(
            root,
            "INFO",
            "cron.monitor",
            &format!("Job '{job_id}': monitor output unchanged — suppressing agent run"),
            now_iso,
        );
        return MonitorOutcome {
            ok: true,
            changed: false,
            first_run: false,
            context_block: None,
            error: None,
            new_state: None,
        };
    }
    let first_run = last_hash.is_none();
    let old_output = if first_run {
        String::new()
    } else {
        read_last_output(root, job_id, now_iso)
    };
    let mut shown = output.clone();
    if shown.chars().count() > MAX_OUTPUT_CHARS {
        shown = shown.chars().take(MAX_OUTPUT_CHARS).collect();
        shown.push_str("\n... [output truncated]");
    }
    let current = format!("### Current output\n\n```\n{shown}\n```");
    let context_block = if first_run {
        format!(
            "## Monitor Baseline (first run)\n\nThis is the first observation of the monitored source — there is no previous output to diff against.\n\n{current}"
        )
    } else {
        let diff = build_monitor_diff(&old_output, &output);
        format!(
            "## MONITOR CHANGE DETECTED\n\nThe monitored source's output changed since the last run.\n\n### Diff (previous → current)\n\n```diff\n{diff}\n```\n\n{current}"
        )
    };
    if let Err(error) = write_last_output(root, job_id, &output) {
        cron_log::log_at_iso(
            root,
            "WARNING",
            "cron.monitor",
            &format!("Monitor: failed to persist last output for {job_id:?}: {error}"),
            now_iso,
        );
        return MonitorOutcome {
            ok: false,
            changed: false,
            first_run,
            context_block: None,
            error: Some(error),
            new_state: None,
        };
    }
    MonitorOutcome {
        ok: true,
        changed: true,
        first_run,
        context_block: Some(context_block),
        error: None,
        new_state: Some(json!({
            "last_output_hash": new_hash,
            "last_changed_at": now_iso,
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn monitor_script_suppresses_unchanged_and_emits_diff_on_change() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::write(root.join("scripts/mon.sh"), "echo stable\n").unwrap();
        let job = json!({"id": "mon", "monitor_script": "mon.sh"})
            .as_object()
            .unwrap()
            .clone();
        let cancel = CancellationToken::new();
        let first = check_monitor(
            root,
            "mon",
            &job,
            "2030-01-01T10:00:00Z",
            Duration::from_secs(30),
            &cancel,
        )
        .await;
        assert!(first.ok && first.changed && first.first_run, "{first:?}");
        assert!(
            first
                .context_block
                .as_deref()
                .unwrap()
                .contains("Monitor Baseline")
        );
        let hash = first.new_state.as_ref().unwrap()["last_output_hash"]
            .as_str()
            .unwrap()
            .to_owned();

        let mut updated = job.clone();
        updated.insert(
            "monitor_state".into(),
            json!({"last_output_hash": hash, "last_changed_at": "2030-01-01T10:00:00Z"}),
        );
        let unchanged = check_monitor(
            root,
            "mon",
            &updated,
            "2030-01-01T10:01:00Z",
            Duration::from_secs(30),
            &cancel,
        )
        .await;
        assert!(unchanged.ok && !unchanged.changed, "{unchanged:?}");
        assert!(unchanged.new_state.is_none());
        let log = std::fs::read_to_string(root.join("logs").join("agent.log")).unwrap();
        assert!(
            log.contains("INFO cron.monitor: Job 'mon': monitor output unchanged"),
            "{log}"
        );

        std::fs::write(root.join("scripts/mon.sh"), "echo stable; echo changed\n").unwrap();
        let changed = check_monitor(
            root,
            "mon",
            &updated,
            "2030-01-01T10:02:00Z",
            Duration::from_secs(30),
            &cancel,
        )
        .await;
        assert!(
            changed.ok && changed.changed && !changed.first_run,
            "{changed:?}"
        );
        let block = changed.context_block.unwrap();
        assert!(block.contains("MONITOR CHANGE DETECTED"), "{block}");
        assert!(block.contains(" stable"), "{block}");
        assert!(block.contains("+changed"), "{block}");
        assert!(!block.contains("-stable"), "{block}");
        assert_eq!(
            changed.new_state.unwrap()["last_changed_at"],
            "2030-01-01T10:02:00Z"
        );
    }

    #[test]
    fn unified_diff_matches_difflib_shape_for_replacements_and_context() {
        let diff = build_monitor_diff("a\nb\nc", "a\nx\nc");
        assert_eq!(
            diff,
            "--- previous\n+++ current\n@@ -1,3 +1,3 @@\n a\n-b\n+x\n c"
        );
        let appended = build_monitor_diff("stable", "stable\nchanged");
        assert_eq!(
            appended,
            "--- previous\n+++ current\n@@ -1 +1,2 @@\n stable\n+changed"
        );
        assert_eq!(build_monitor_diff("same", "same"), "");
    }

    #[tokio::test]
    async fn monitor_failure_never_updates_state_and_rejects_unsafe_urls() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::write(root.join("scripts/bad.sh"), "exit 4\n").unwrap();
        let job = json!({"id": "mon", "monitor_script": "bad.sh"})
            .as_object()
            .unwrap()
            .clone();
        let outcome = check_monitor(
            root,
            "mon",
            &job,
            "2030-01-01T10:00:00Z",
            Duration::from_secs(30),
            &CancellationToken::new(),
        )
        .await;
        assert!(!outcome.ok && !outcome.changed);
        assert!(outcome.new_state.is_none());
        assert!(outcome.error.unwrap().contains("code 4"));
        let log = std::fs::read_to_string(root.join("logs").join("agent.log")).unwrap();
        assert!(
            log.contains("ERROR cron.monitor: Job 'mon': monitor source failed"),
            "{log}"
        );
        let (ok, error) = fetch_monitor_url(root, "file:///etc/passwd").await;
        assert!(!ok && error.contains("http(s)"), "{error}");
    }

    #[tokio::test]
    async fn loopback_monitor_url_fetches_and_hashes_body_when_private_urls_allowed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("config.yaml"),
            "security:\n  allow_private_urls: true\n",
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0_u8; 1024];
            let _ = socket.read(&mut buffer).await;
            let body = "loopback monitor body";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        });
        let job = json!({"id": "mon", "monitor_url": format!("http://{address}/")})
            .as_object()
            .unwrap()
            .clone();
        let outcome = check_monitor(
            root,
            "mon",
            &job,
            "2030-01-01T10:00:00Z",
            Duration::from_secs(30),
            &CancellationToken::new(),
        )
        .await;
        server.await.unwrap();
        assert!(
            outcome.ok && outcome.changed && outcome.first_run,
            "{outcome:?}"
        );
        assert!(
            outcome
                .context_block
                .as_deref()
                .unwrap()
                .contains("loopback monitor body")
        );
    }
}
