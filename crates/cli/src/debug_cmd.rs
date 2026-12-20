//! `hermes debug` — support report, public-summary upload and paste deletion.
//!
//! Ports upstream `hermes_cli/debug.py` and `debug_summary.py`: `share --local` prints the
//! redacted report and full logs; `share` uploads the allowlisted public summary to paste.rs
//! (dpaste.com fallback) after confirmation and schedules paste.rs deletion in
//! `pastes/pending.json`; `share --nous` uploads a gzipped redacted bundle to Nous diagnostics
//! storage; `delete` removes paste.rs pastes. Endpoints are overridable through
//! `HERMES_DEBUG_PASTE_RS_URL`, `HERMES_DEBUG_DPASTE_URL` and (upstream's own)
//! `HERMES_DIAGNOSTICS_BASE_URL` so tests never touch the real services.
//!
//! Differences: the Python-module checks in the public summary's logger/exception labels are
//! replaced by a fixed root/builtin allowlist, and the cross-process lock around
//! `pending.json` is replaced by an atomic rewrite.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Result, anyhow};
use hermes_config::document as doc;
use regex::Regex;
use serde_json::{Value, json};

pub(crate) const REPORT_LOGS: [(&str, &str); 7] = [
    ("agent", "agent.log"),
    ("errors", "errors.log"),
    ("gateway", "gateway.log"),
    ("gui", "gui.log"),
    ("desktop", "desktop.log"),
    ("update", "update.log"),
    ("handoff", "desktop-update-handoff.log"),
];
const FULL_LOGS: [&str; 6] = ["agent", "gateway", "gui", "desktop", "update", "handoff"];
const MAX_LOG_BYTES: usize = 512_000;
const AUTO_DELETE_SECONDS: u64 = 21_600;
const USER_AGENT: &str = "hermes-agent/debug-share";
const PASTE_RS_URL: &str = "https://paste.rs/";
const DPASTE_URL: &str = "https://dpaste.com/api/";
const REDACTION_BANNER: &str = "[hermes debug share: secrets redacted before upload]\n";
const PUBLIC_SUMMARY_BANNER: &str = "[hermes debug share: PUBLIC SUMMARY. Allowlisted fields only (versions, config key shape, error counts); no log lines or message text. Full redacted logs go only to private storage: hermes debug share --nous]\n";

const PRIVACY_NOTICE: &str = "\
\u{26a0}\u{fe0f}  This uploads a debug SUMMARY to a PUBLIC paste service (anyone with the
    link can read it). The summary is built from an allowlist and contains:
  \u{2022} Hermes, Python and OS versions, and the install kind
  \u{2022} Names of connected platforms and configured built-in toolsets
  \u{2022} Which config.yaml keys are set (key names only, never values)
  \u{2022} Counts of warnings/errors by logger, exception class and HTTP status

It contains NO log lines, message text, user names/IDs, paths or config
values. Full (secret-redacted) logs are never sent to the public paste: use
`hermes debug share --nous` to send them to private Nous storage instead.

Pastes auto-delete after 6 hours. If paste.rs is unreachable the upload
falls back to dpaste.com, which keeps it for the --expire window
(default: 1 day) and CANNOT be deleted with `hermes debug delete`.

Use --local to view everything on this machine without uploading.
";

const NOUS_PRIVACY_NOTICE: &str = "\
\u{26a0}\u{fe0f}  --nous: This uploads your debug bundle to Nous-INTERNAL storage (AWS S3),
    NOT a public paste service. The following is included:
  \u{2022} System info (OS, Python/Hermes version, provider, which API keys are
    configured \u{2014} NOT the actual keys)
  \u{2022} Full agent.log, gateway.log, and desktop.log (up to 512 KB each \u{2014} likely
    contains conversation content, tool outputs, and file paths), plus
    update.log and desktop-update-handoff.log when present (update/hand-off
    output \u{2014} the root cause of update failures)

  \u{2022} The bundle is viewable only by Nous staff (and allowlisted Discord mods)
    via a Google-login-gated viewer.
  \u{2022} It is NOT a public paste \u{2014} there is no public URL to the contents.
  \u{2022} It auto-deletes after 14 days.
";

const FULL_LOGS_HINT: &str = "If support needs the full logs, run `hermes debug share --nous` (private Nous storage, not a public paste).";

pub const USAGE: &str = "\
Usage: hermes debug <command>

Commands:
  share    Upload an allowlisted debug summary to a public paste (full logs: --nous)
  delete   Delete a previously uploaded paste

Options (share):
  --lines N    Log lines per file in the --nous / --local report (default: 200)
  --expire N   dpaste.com fallback retention in days (default: 1)
  --local      Print report locally instead of uploading
  --nous       Upload to Nous-internal storage (private, staff-only,
               auto-deletes in 14 days) instead of a public paste
  --no-redact  Disable secret redaction of --nous / --local logs (default: redact)

Options (delete):
  <url> ...    One or more paste URLs to delete";

pub struct ShareOptions {
    pub lines: usize,
    pub expire: u32,
    pub local: bool,
    pub yes: bool,
    pub nous: bool,
    pub redact: bool,
}

fn redact_text(text: &str) -> String {
    text.split('\n')
        .map(|line| hermes_tools::redact::file_line(line).into_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

fn tail_budget(name: &str, lines: usize) -> usize {
    if name == "agent" {
        lines
    } else {
        lines.min(100)
    }
}

struct Snapshot {
    tail: String,
    full: Option<String>,
}

fn snapshot(root: &Path, name: &str, tail_lines: usize, redact: bool) -> Snapshot {
    let primary = crate::logs_cmd::log_path(root, name);
    let candidate = primary.as_ref().and_then(|primary| {
        let rotated = primary.with_file_name(format!(
            "{}.1",
            primary.file_name().and_then(|n| n.to_str()).unwrap_or("")
        ));
        [primary.clone(), rotated]
            .into_iter()
            .find(|path| std::fs::metadata(path).is_ok_and(|meta| meta.len() > 0))
    });
    let Some(path) = candidate else {
        let empty = primary.as_ref().is_some_and(|path| path.exists());
        let tail = if empty {
            "(file empty)".to_owned()
        } else if name == "desktop" {
            "(not on this host: written by Hermes Desktop on the machine running the app, not by this backend. If the desktop connects to a remote/docker/SSH backend, collect it on that client machine)".to_owned()
        } else {
            "(file not found)".to_owned()
        };
        return Snapshot { tail, full: None };
    };
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return Snapshot {
                tail: format!("(error reading: {error})"),
                full: None,
            };
        }
    };
    let truncated = bytes.len() > MAX_LOG_BYTES;
    let slice = if truncated {
        &bytes[bytes.len() - MAX_LOG_BYTES..]
    } else {
        &bytes[..]
    };
    let mut text = String::from_utf8_lossy(slice).into_owned();
    if truncated && let Some((_, rest)) = text.split_once('\n') {
        text = rest.to_owned();
    }
    if redact {
        text = redact_text(&text);
    }
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(tail_lines);
    let tail = lines[start..].join("\n");
    let full = if truncated {
        format!(
            "[... truncated \u{2014} showing last ~{}KB ...]\n{text}",
            MAX_LOG_BYTES / 1024
        )
    } else {
        text
    };
    Snapshot {
        tail,
        full: Some(full),
    }
}

fn dump_text(root: &Path, redact: bool) -> String {
    let text = crate::dump_cmd::report(root, false).unwrap_or_default();
    if redact { redact_text(&text) } else { text }
}

/// The summary report (dump + log tails) and the per-log full text.
fn collect_bundle(root: &Path, lines: usize, redact: bool) -> BTreeMap<String, String> {
    let dump = dump_text(root, redact);
    let snaps: Vec<(&str, &str, Snapshot)> = REPORT_LOGS
        .iter()
        .map(|(name, file)| {
            (
                *name,
                *file,
                snapshot(root, name, tail_budget(name, lines), redact),
            )
        })
        .collect();
    let mut report = String::new();
    report.push_str(&dump);
    report.push('\n');
    for (name, file, snap) in &snaps {
        let _ = write!(
            report,
            "\n--- {file} (last {} lines) ---\n{}\n",
            tail_budget(name, lines),
            snap.tail
        );
    }
    let banner = if redact { REDACTION_BANNER } else { "" };
    let mut bundle = BTreeMap::new();
    bundle.insert("report".to_owned(), format!("{banner}{report}"));
    for (name, file, snap) in &snaps {
        if FULL_LOGS.contains(name)
            && let Some(full) = snap.full.as_ref().filter(|full| !full.is_empty())
        {
            bundle.insert(
                (*file).to_owned(),
                format!("{banner}{dump}\n\n--- full {file} ---\n{full}"),
            );
        }
    }
    bundle
}

// ---- public summary (debug_summary.py) ----

static LOG_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d{4}-\d{2}-\d{2}[ T][\d:,.]+\s+(WARNING|ERROR|CRITICAL)(?: \[[^\]]*\])?\s+([A-Za-z_][\w.]{0,80}):")
        .expect("log line pattern")
});
static EXC_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b((?:[a-z_][a-z0-9_]*\.){0,4}[A-Z][A-Za-z0-9]{0,60}(?:Error|Exception|Timeout))\b",
    )
    .expect("exception pattern")
});
static HTTP_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:HTTP|status(?:_code)?|error code)[\s:=]+([1-5]\d\d)\b")
        .expect("status pattern")
});
static TRACEBACK_TAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[a-z_][a-z0-9_]*\.){0,4}[A-Z]\w*(?:Error|Exception|Timeout)\b")
        .expect("traceback pattern")
});
const KNOWN_LOGGER_ROOTS: [&str; 36] = [
    "acp_adapter",
    "agent",
    "approval",
    "bots",
    "browser",
    "cli",
    "cron",
    "gateway",
    "hermes",
    "hermes_cli",
    "hermes_constants",
    "hermes_logging",
    "hermes_platform",
    "hermes_state",
    "model_tools",
    "pm",
    "plugins",
    "providers",
    "run_agent",
    "speech",
    "terminal_backends",
    "toolsets",
    "tools",
    "tui_gateway",
    "utils",
    "asyncio",
    "httpx",
    "httpcore",
    "openai",
    "anthropic",
    "urllib3",
    "websockets",
    "aiohttp",
    "uvicorn",
    "fastapi",
    "mcp",
];
const BUILTIN_EXCEPTIONS: [&str; 14] = [
    "ValueError",
    "TypeError",
    "KeyError",
    "RuntimeError",
    "OSError",
    "IOError",
    "TimeoutError",
    "ConnectionError",
    "FileNotFoundError",
    "PermissionError",
    "AttributeError",
    "IndexError",
    "AssertionError",
    "UnicodeDecodeError",
];

fn logger_label(name: &str) -> String {
    let mut parts = name.split('.');
    let root = parts.next().unwrap_or("");
    if !KNOWN_LOGGER_ROOTS.contains(&root) {
        return "(other)".to_owned();
    }
    if parts.next().is_some() {
        format!("{root}.*")
    } else {
        root.to_owned()
    }
}

fn exception_label(token: &str) -> String {
    let class = token.rsplit('.').next().unwrap_or(token);
    if BUILTIN_EXCEPTIONS.contains(&class) {
        class.to_owned()
    } else {
        "(other)".to_owned()
    }
}

fn config_shape(raw: &Value, schema: &Value, depth: usize) -> Vec<String> {
    let indent = "  ".repeat(depth + 1);
    let (Some(raw), Some(schema)) = (raw.as_object(), schema.as_object()) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    let mut unknown = 0;
    let mut keys: Vec<&String> = raw.keys().collect();
    keys.sort();
    for key in keys {
        let Some(default) = schema.get(key) else {
            unknown += 1;
            continue;
        };
        let value = &raw[key];
        if value.is_object() && default.as_object().is_some_and(|d| !d.is_empty()) && depth < 2 {
            lines.push(format!("{indent}{key}:"));
            lines.extend(config_shape(value, default, depth + 1));
        } else if let Some(map) = value.as_object() {
            lines.push(format!("{indent}{key}: {{{} entries}}", map.len()));
        } else if let Some(list) = value.as_array() {
            lines.push(format!("{indent}{key}: [{} items]", list.len()));
        } else {
            lines.push(format!("{indent}{key}"));
        }
    }
    if unknown > 0 {
        lines.push(format!("{indent}(+{unknown} other keys)"));
    }
    lines
}

fn top_n(counts: &BTreeMap<String, usize>) -> Vec<(&String, &usize)> {
    let mut entries: Vec<_> = counts.iter().collect();
    entries.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    entries.truncate(20);
    entries
}

pub(crate) fn public_summary(root: &Path, lines: usize) -> String {
    let raw = std::fs::read_to_string(root.join("config.yaml")).unwrap_or_default();
    let config = doc::parse_document(&raw).unwrap_or_else(|_| json!({}));
    let merged = doc::merged_config(&raw).unwrap_or_else(|_| json!({}));
    let platforms = {
        let names = crate::dump_cmd::config_platforms(&merged);
        if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        }
    };
    let toolsets = match config.get("toolsets").and_then(Value::as_array) {
        None => "(default)".to_owned(),
        Some(list) => {
            let mut names: Vec<&str> = list.iter().filter_map(Value::as_str).collect();
            names.sort();
            if names.is_empty() {
                "none".to_owned()
            } else {
                names.join(", ")
            }
        }
    };
    let mut out = vec![
        "--- hermes debug summary ---".to_owned(),
        format!("hermes:        {}", env!("CARGO_PKG_VERSION")),
        format!("runtime:       rust {}", std::env::consts::ARCH),
        format!(
            "os:            {} {}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
        "install_kind:  binary".to_owned(),
        format!("platforms:     {platforms}"),
        format!("toolsets:      {toolsets}"),
        String::new(),
        "config.yaml keys (no values):".to_owned(),
    ];
    let shape = config_shape(&config, doc::defaults(), 0);
    if shape.is_empty() {
        out.push("  (empty or missing)".to_owned());
    } else {
        out.extend(shape);
    }
    out.push(String::new());
    out.push("logs (counts from the recent tail; no line text):".to_owned());
    let mut by_logger: BTreeMap<String, usize> = BTreeMap::new();
    let mut exceptions: BTreeMap<String, usize> = BTreeMap::new();
    let mut statuses: BTreeMap<String, usize> = BTreeMap::new();
    for (name, file) in REPORT_LOGS {
        let snap = snapshot(root, name, tail_budget(name, lines), true);
        if snap.full.is_none() {
            out.push(format!("  {file:<28} absent or empty"));
            continue;
        }
        let mut levels: BTreeMap<&str, usize> = BTreeMap::new();
        let mut scanned = 0;
        for line in snap.tail.lines() {
            scanned += 1;
            if let Some(caps) = LOG_LINE.captures(line) {
                let level = caps.get(1).map_or("", |m| m.as_str());
                *levels.entry(level_key(level)).or_default() += 1;
                *by_logger
                    .entry(format!("{level}\t{}", logger_label(&caps[2])))
                    .or_default() += 1;
            } else if !TRACEBACK_TAIL.is_match(line) {
                continue;
            }
            let mut seen = std::collections::BTreeSet::new();
            for token in EXC_NAME.captures_iter(line) {
                seen.insert(exception_label(&token[1]));
            }
            for label in seen {
                *exceptions.entry(label).or_default() += 1;
            }
            let codes: std::collections::BTreeSet<String> = HTTP_STATUS
                .captures_iter(line)
                .map(|caps| caps[1].to_owned())
                .collect();
            for code in codes {
                *statuses.entry(code).or_default() += 1;
            }
        }
        let summary = ["WARNING", "ERROR", "CRITICAL"]
            .iter()
            .filter_map(|level| levels.get(level).map(|n| format!("{level} {n}")))
            .collect::<Vec<_>>()
            .join(", ");
        let summary = if summary.is_empty() {
            "no warnings/errors".to_owned()
        } else {
            summary
        };
        out.push(format!("  {file:<28} {scanned} lines scanned; {summary}"));
    }
    out.push(String::new());
    out.push("warnings/errors by logger:".to_owned());
    if by_logger.is_empty() {
        out.push("  none".to_owned());
    }
    for (key, n) in top_n(&by_logger) {
        let (level, logger) = key.split_once('\t').unwrap_or(("", key));
        out.push(format!("  {level:<8} {logger:<48} x{n}"));
    }
    out.push(String::new());
    out.push("exception classes (lines mentioning):".to_owned());
    if exceptions.is_empty() {
        out.push("  none".to_owned());
    }
    for (name, n) in top_n(&exceptions) {
        out.push(format!("  {name:<56} x{n}"));
    }
    out.push(String::new());
    out.push("http status codes (lines mentioning):".to_owned());
    if statuses.is_empty() {
        out.push("  none".to_owned());
    }
    for (code, n) in &statuses {
        out.push(format!("  {code}  x{n}"));
    }
    out.push("--- end summary ---".to_owned());
    format!("{PUBLIC_SUMMARY_BANNER}{}\n", out.join("\n"))
}

fn level_key(level: &str) -> &'static str {
    match level {
        "WARNING" => "WARNING",
        "ERROR" => "ERROR",
        _ => "CRITICAL",
    }
}

// ---- paste services ----

fn paste_rs_base() -> String {
    std::env::var("HERMES_DEBUG_PASTE_RS_URL").unwrap_or_else(|_| PASTE_RS_URL.to_owned())
}

fn dpaste_base() -> String {
    std::env::var("HERMES_DEBUG_DPASTE_URL").unwrap_or_else(|_| DPASTE_URL.to_owned())
}

fn extract_paste_id(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    let override_base = paste_rs_base();
    for prefix in [
        "https://paste.rs/",
        "http://paste.rs/",
        override_base.as_str(),
    ] {
        if let Some(id) = url.strip_prefix(prefix) {
            return Some(id.to_owned());
        }
    }
    None
}

fn is_dpaste_url(url: &str) -> bool {
    let url = url.trim();
    if url.starts_with("https://dpaste.com/") || url.starts_with("http://dpaste.com/") {
        return true;
    }
    let base = dpaste_base();
    let origin = base.trim_end_matches('/').trim_end_matches("/api");
    extract_paste_id(url).is_none() && !origin.is_empty() && url.starts_with(origin)
}

fn client(timeout: u64) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(std::time::Duration::from_secs(timeout))
        .build()?)
}

async fn delete_paste(url: &str) -> Result<bool> {
    let Some(id) = extract_paste_id(url) else {
        if is_dpaste_url(url) {
            return Err(anyhow!(
                "Cannot delete: dpaste.com pastes cannot be deleted (anonymous uploads have no owner token); they expire on their own.  Got: {url}"
            ));
        }
        return Err(anyhow!(
            "Cannot delete: only paste.rs URLs are supported.  Got: {url}"
        ));
    };
    let response = client(30)?
        .delete(format!("{}{id}", paste_rs_base()))
        .send()
        .await?
        .error_for_status()?;
    Ok(response.status().is_success())
}

async fn post_paste(
    service: &str,
    endpoint: &str,
    body: Vec<u8>,
    content_type: &str,
) -> Result<String> {
    let response = client(30)?
        .post(endpoint)
        .header("Content-Type", content_type)
        .body(body)
        .send()
        .await?
        .error_for_status()?;
    let url = response.text().await?.trim().to_owned();
    if !url.starts_with("http") {
        let safe: String = redact_text(&url).chars().take(200).collect();
        return Err(anyhow!("Unexpected response from {service}: {safe}"));
    }
    Ok(url)
}

async fn upload_to_pastebin(content: &str, expiry_days: u32) -> Result<String> {
    let mut errors = Vec::new();
    match post_paste(
        "paste.rs",
        &paste_rs_base(),
        content.as_bytes().to_vec(),
        "text/plain; charset=utf-8",
    )
    .await
    {
        Ok(url) => return Ok(url),
        Err(error) => errors.push(format!("paste.rs: {error}")),
    }
    let boundary = "----HermesDebugBoundary9f3c";
    let mut body = String::new();
    for (name, value) in [
        ("content", content.to_owned()),
        ("syntax", "text".to_owned()),
        ("expiry_days", expiry_days.to_string()),
    ] {
        let _ = write!(
            body,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        );
    }
    let _ = write!(body, "--{boundary}--\r\n");
    match post_paste(
        "dpaste.com",
        &dpaste_base(),
        body.into_bytes(),
        &format!("multipart/form-data; boundary={boundary}"),
    )
    .await
    {
        Ok(url) => return Ok(url),
        Err(error) => errors.push(format!("dpaste.com: {error}")),
    }
    Err(anyhow!(
        "Failed to upload to any paste service:\n  {}",
        errors.join("\n  ")
    ))
}

// ---- pending.json ----

fn pending_path(root: &Path) -> PathBuf {
    root.join("pastes").join("pending.json")
}

fn load_pending(root: &Path) -> Vec<(String, f64)> {
    let Ok(text) = std::fs::read_to_string(pending_path(root)) else {
        return Vec::new();
    };
    let Ok(Value::Array(entries)) =
        serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
    else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            Some((
                entry.get("url")?.as_str()?.to_owned(),
                entry.get("expire_at")?.as_f64()?,
            ))
        })
        .collect()
}

fn save_pending(root: &Path, entries: &[(String, f64)]) {
    let path = pending_path(root);
    let Some(parent) = path.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let value: Vec<Value> = entries
        .iter()
        .map(|(url, expire_at)| json!({"url": url, "expire_at": expire_at}))
        .collect();
    let Ok(mut file) = tempfile::NamedTempFile::new_in(parent) else {
        return;
    };
    if std::io::Write::write_all(&mut file, value_to_string(&value).as_bytes()).is_ok() {
        let _ = file.persist(&path);
    }
}

fn value_to_string(value: &[Value]) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "[]".to_owned())
}

fn now_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

fn schedule_auto_delete(root: &Path, urls: &[String]) {
    let paste_urls: Vec<&String> = urls
        .iter()
        .filter(|u| extract_paste_id(u).is_some())
        .collect();
    if paste_urls.is_empty() {
        return;
    }
    let mut by_url: BTreeMap<String, f64> = load_pending(root).into_iter().collect();
    let expire_at = now_seconds() + AUTO_DELETE_SECONDS as f64;
    for url in paste_urls {
        let current = by_url.get(url).copied().unwrap_or(0.0);
        by_url.insert(url.clone(), expire_at.max(current));
    }
    let entries: Vec<_> = by_url.into_iter().collect();
    save_pending(root, &entries);
}

/// Delete pending pastes whose expiry passed; returns (deleted, remaining).
pub(crate) async fn sweep_expired_pastes(root: &Path) -> (usize, usize) {
    let entries = load_pending(root);
    if entries.is_empty() {
        return (0, 0);
    }
    let current = now_seconds();
    let mut reaped = std::collections::BTreeSet::new();
    for (url, expire_at) in &entries {
        if *expire_at > current {
            continue;
        }
        let gone = delete_paste(url).await.unwrap_or(false);
        if gone || expire_at + 86_400.0 <= current {
            reaped.insert(url.clone());
        }
    }
    let latest = load_pending(root);
    let remaining: Vec<_> = latest
        .iter()
        .filter(|(url, expire_at)| !(reaped.contains(url) && *expire_at <= current))
        .cloned()
        .collect();
    if remaining.len() != latest.len() {
        save_pending(root, &remaining);
    }
    (reaped.len(), remaining.len())
}

// ---- gzip (stored deflate blocks) ----

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

pub(crate) fn gzip(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    let mut chunks = data.chunks(65_535).peekable();
    if data.is_empty() {
        out.extend([1, 0, 0, 0xff, 0xff]);
    }
    while let Some(chunk) = chunks.next() {
        out.push(u8::from(chunks.peek().is_none()));
        let len = chunk.len() as u16;
        out.extend(len.to_le_bytes());
        out.extend((!len).to_le_bytes());
        out.extend(chunk);
    }
    out.extend(crc32(data).to_le_bytes());
    out.extend((data.len() as u32).to_le_bytes());
    out
}

fn nous_bundle(bundle: &BTreeMap<String, String>, redact: bool) -> Vec<u8> {
    let envelope = json!({
        "format": "hermes-debug-share/1",
        "redacted": redact,
        "created": chrono::Utc::now().to_rfc3339(),
        "files": bundle,
    });
    gzip(envelope.to_string().as_bytes())
}

async fn share_to_nous(bytes: Vec<u8>) -> Result<Value> {
    let base = std::env::var("HERMES_DIAGNOSTICS_BASE_URL")
        .unwrap_or_else(|_| "https://portal.nousresearch.com".to_owned());
    let response = client(30)?
        .post(format!("{base}/api/diagnostics/upload-url"))
        .header("Accept", "application/json")
        .json(&json!({"contentType": "application/gzip", "sizeBytes": bytes.len()}))
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        return Err(anyhow!(
            "diagnostics upload-url request failed: HTTP {}",
            status.as_u16()
        ));
    }
    let body = response.text().await?;
    let info: Value = serde_json::from_str(&body).map_err(|_| {
        let safe: String = redact_text(&body).chars().take(200).collect();
        anyhow!("diagnostics upload-url returned non-JSON response: {safe}")
    })?;
    let Some(upload_url) = info
        .get("uploadUrl")
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
    else {
        let safe: String = redact_text(&body).chars().take(200).collect();
        return Err(anyhow!(
            "diagnostics upload-url response missing 'uploadUrl': {safe}"
        ));
    };
    let put = client(120)?
        .put(upload_url)
        .header("Content-Type", "application/gzip")
        .body(bytes)
        .send()
        .await?;
    if !put.status().is_success() {
        return Err(anyhow!(
            "diagnostics bundle PUT failed: HTTP {}",
            put.status().as_u16()
        ));
    }
    Ok(info)
}

// ---- commands ----

fn confirm_upload(yes: bool) -> bool {
    if yes {
        return true;
    }
    if !std::io::stdin().is_terminal() {
        eprintln!(
            "ERROR: Non-interactive mode requires --yes to confirm upload.\n       This prevents accidental exposure of personal data.\n       Use --local to view the report without uploading."
        );
        std::process::exit(1);
    }
    print!("Upload debug report? [y/N] ");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let mut answer = String::new();
    let _ = std::io::stdin().lock().read_line(&mut answer);
    if matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
        return true;
    }
    println!("Aborted.");
    false
}

pub async fn share(root: &Path, options: ShareOptions) -> Result<()> {
    let ShareOptions {
        lines,
        expire,
        local,
        yes,
        nous,
        redact,
    } = options;
    if local {
        sweep_expired_pastes(root).await;
        println!("Collecting debug report...");
        let bundle = collect_bundle(root, lines, redact);
        println!("{}", bundle["report"]);
        for (title, label) in [
            ("FULL agent.log", "agent.log"),
            ("FULL gateway.log", "gateway.log"),
            ("FULL gui.log", "gui.log"),
            ("FULL desktop.log", "desktop.log"),
            ("FULL update.log", "update.log"),
            (
                "FULL desktop-update-handoff.log",
                "desktop-update-handoff.log",
            ),
        ] {
            if let Some(body) = bundle.get(label).filter(|body| !body.is_empty()) {
                println!("\n\n{}", "=".repeat(60));
                println!("{title}");
                println!("{}\n", "=".repeat(60));
                println!("{body}");
            }
        }
        return Ok(());
    }
    if nous {
        return share_nous(root, lines, redact, yes).await;
    }
    println!("{PRIVACY_NOTICE}");
    if !redact {
        println!(
            "Note: --no-redact only affects --nous; the public summary never carries log text.\n"
        );
    }
    if !confirm_upload(yes) {
        return Ok(());
    }
    println!("Collecting debug summary...\nUploading...");
    sweep_expired_pastes(root).await;
    let report = public_summary(root, lines);
    let url = match upload_to_pastebin(&report, expire).await {
        Ok(url) => url,
        Err(error) => {
            eprintln!("\nUpload failed: {}", redact_text(&error.to_string()));
            println!("\nRun `hermes debug share --local` to print the report instead.\n");
            std::process::exit(1);
        }
    };
    schedule_auto_delete(root, std::slice::from_ref(&url));
    println!("\nDebug summary uploaded:");
    println!("  Report  {url}");
    if is_dpaste_url(&url) {
        println!(
            "\n\u{23f1}  paste.rs pastes will auto-delete in {} hours.",
            AUTO_DELETE_SECONDS / 3600
        );
        println!(
            "\u{26a0}\u{fe0f}  1 of 1 upload(s) fell back to dpaste.com: those pastes stay public for {expire} day(s) and CANNOT be deleted with `hermes debug delete`.\n\nShare these links with the Hermes team for support."
        );
    } else {
        println!(
            "\n\u{23f1}  Pastes will auto-delete in {} hours.\nTo delete now:  hermes debug delete <url>\n\nShare these links with the Hermes team for support.",
            AUTO_DELETE_SECONDS / 3600
        );
    }
    println!("{FULL_LOGS_HINT}");
    Ok(())
}

async fn share_nous(root: &Path, lines: usize, redact: bool, yes: bool) -> Result<()> {
    println!("{NOUS_PRIVACY_NOTICE}");
    if !confirm_upload(yes) {
        return Ok(());
    }
    if !redact {
        println!(
            "\u{26a0}\u{fe0f}  --no-redact is set: secrets in your logs will NOT be redacted before upload.\n"
        );
    }
    println!("Collecting debug report...");
    sweep_expired_pastes(root).await;
    let bundle = collect_bundle(root, lines, redact);
    println!("Uploading to Nous diagnostics storage...");
    match share_to_nous(nous_bundle(&bundle, redact)).await {
        Ok(info) => {
            let view = info
                .get("viewUrl")
                .or_else(|| info.get("view_url"))
                .and_then(Value::as_str);
            let expires = info
                .get("expiresAt")
                .or_else(|| info.get("expires_at"))
                .and_then(Value::as_str);
            println!("\nDebug bundle uploaded to Nous (private):");
            match view {
                Some(view) => println!("  View URL  {view}"),
                None => println!(
                    "  (no view URL returned; upload id: {})",
                    info.get("id").and_then(Value::as_str).unwrap_or("?")
                ),
            }
            match expires {
                Some(at) => println!("\n\u{23f1}  Auto-deletes at {at} (14-day retention)."),
                None => println!("\n\u{23f1}  Auto-deletes after 14 days."),
            }
            println!(
                "\nShare this private link with the Nous team \u{2014} only Nous staff (via Google login) can open it.\n\nPick up the discussion in:\n  GitHub Issues        https://github.com/NousResearch/hermes-agent/issues\n  Nous Portal Support  https://portal.nousresearch.com/help\n  Discord              https://discord.gg/NousResearch"
            );
            Ok(())
        }
        Err(error) => {
            eprintln!(
                "\nNous upload failed: {}\n\nThe Nous diagnostics service may be unavailable or not yet provisioned.\nRun `hermes debug share --local` to print the report instead, or `hermes debug share` to upload to a public paste service.\n",
                redact_text(&error.to_string())
            );
            std::process::exit(1);
        }
    }
}

pub async fn delete(urls: &[String]) -> Result<()> {
    if urls.is_empty() {
        println!(
            "Usage: hermes debug delete <url> [<url> ...]\n  Deletes paste.rs pastes uploaded by 'hermes debug share'."
        );
        return Ok(());
    }
    for url in urls {
        match delete_paste(url).await {
            Ok(true) => println!("  \u{2713} Deleted: {url}"),
            Ok(false) => println!(
                "  \u{2717} Failed to delete: {} (unexpected response)",
                redact_text(url)
            ),
            Err(error) if error.to_string().starts_with("Cannot delete") => {
                println!("  \u{2717} {}", redact_text(&error.to_string()));
            }
            Err(error) => println!(
                "  \u{2717} Could not delete {}: {}",
                redact_text(url),
                redact_text(&error.to_string())
            ),
        }
    }
    Ok(())
}

/// `hermes debug` entry: opportunistic sweep, then dispatch (usage when no subcommand).
pub async fn sweep_on_entry(root: &Path) {
    sweep_expired_pastes(root).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_public_summary_counts_appended_agent_log_lines() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        crate::logs_cmd::append(root, "WARNING", "agent", "s1", "slow HTTP 429 RuntimeError")
            .unwrap();
        let summary = public_summary(root, 50);
        assert!(summary.contains("agent.log"), "{summary}");
        assert!(summary.contains("1 lines scanned; WARNING 1"), "{summary}");
        assert!(summary.contains("WARNING  agent"), "{summary}");
        assert!(summary.contains("RuntimeError"), "{summary}");
        assert!(summary.contains("429"), "{summary}");
        assert!(!summary.contains("slow"), "{summary}");
    }
}
