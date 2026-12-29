//! Authenticated dashboard log viewer (`GET /api/logs`, `GET /api/logs/files`).
//!
//! Bounded port of the dashboard `/api/logs` route and `hermes_cli/logs.py` tail/filter logic:
//! known profile log names only, root-home `update`/`handoff` fallback, bounded tail reads for
//! large files, level/component/since filters with continuation-line carry, case-insensitive
//! search, and forced secret/URL redaction on every returned line. `?profile=<sibling>` scopes
//! reads to a local sibling profile's logs. `follow`/live streaming and the CLI pretty-print
//! remain CLI-only.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::SystemTime;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{Local, NaiveDateTime};
use regex::Regex;
use serde_json::{Value, json};

use super::super::GatewayState;
use super::json_error;
use super::redact::redact_bounded_line;

const MAX_REQUEST_LINES: usize = 500;
const MAX_LINE_CHARS: usize = 4000;
const MAX_SEARCH_CHARS: usize = 256;
const INLINE_LIMIT: u64 = 1_048_576;

pub(super) const LOG_FILES: [(&str, &str); 8] = [
    ("agent", "agent.log"),
    ("errors", "errors.log"),
    ("gateway", "gateway.log"),
    ("gui", "gui.log"),
    ("desktop", "desktop.log"),
    ("update", "update.log"),
    ("handoff", "desktop-update-handoff.log"),
    ("mcp", "mcp-stderr.log"),
];

const ROOT_HOME_LOGS: [&str; 2] = ["update", "handoff"];

const LEVEL_ORDER: [(&str, usize); 5] = [
    ("DEBUG", 0),
    ("INFO", 1),
    ("WARNING", 2),
    ("ERROR", 3),
    ("CRITICAL", 4),
];

const COMPONENT_PREFIXES: [(&str, &[&str]); 6] = [
    (
        "gateway",
        &[
            "gateway",
            "hermes_plugins",
            "plugins.platforms",
            "agent.memory_caller_scope",
        ],
    ),
    (
        "agent",
        &["agent", "run_agent", "model_tools", "batch_runner"],
    ),
    (
        "tools",
        &[
            "tools",
            "browser",
            "speech",
            "utils.url_safety",
            "approval",
            "bots",
            "terminal_backends",
        ],
    ),
    ("cli", &["hermes_cli", "cli"]),
    ("cron", &["cron"]),
    (
        "gui",
        &[
            "hermes_cli.web_server",
            "hermes_cli.pty_bridge",
            "hermes_cli.desktop",
            "tui_gateway",
            "uvicorn",
        ],
    ),
];

static TIMESTAMP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2})").expect("timestamp pattern")
});
static LEVEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\s(DEBUG|INFO|WARNING|ERROR|CRITICAL)\s").expect("level pattern")
});
static LOGGER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\s(?:DEBUG|INFO|WARNING|ERROR|CRITICAL)(?:\s+\[.*?\])?\s+(\S+):")
        .expect("logger pattern")
});
static SINCE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d+)\s*([smhd])$").expect("since pattern"));

fn log_dir(root: &Path, name: &str) -> PathBuf {
    if ROOT_HOME_LOGS.contains(&name)
        && root
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|parent| parent == "profiles")
        && let Some(home) = root.parent().and_then(Path::parent)
    {
        return home.join("logs");
    }
    root.join("logs")
}

fn log_path(root: &Path, name: &str) -> Option<PathBuf> {
    let filename = LOG_FILES
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, filename)| *filename)?;
    Some(log_dir(root, name).join(filename))
}

fn parse_since(value: &str) -> Option<NaiveDateTime> {
    let lowered = value.trim().to_ascii_lowercase();
    let captures = SINCE_RE.captures(&lowered)?;
    let amount: i64 = captures.get(1)?.as_str().parse().ok()?;
    let duration = match captures.get(2)?.as_str() {
        "s" => chrono::Duration::seconds(amount),
        "m" => chrono::Duration::minutes(amount),
        "h" => chrono::Duration::hours(amount),
        "d" => chrono::Duration::days(amount),
        _ => return None,
    };
    Some(Local::now().naive_local() - duration)
}

fn line_timestamp(line: &str) -> Option<NaiveDateTime> {
    let captures = TIMESTAMP_RE.captures(line)?;
    let raw = captures.get(1)?.as_str().replace('T', " ");
    NaiveDateTime::parse_from_str(&raw, "%Y-%m-%d %H:%M:%S").ok()
}

fn line_level(line: &str) -> Option<&'static str> {
    let captures = LEVEL_RE.captures(line)?;
    let level = captures.get(1)?.as_str();
    LEVEL_ORDER
        .iter()
        .find(|(name, _)| *name == level)
        .map(|(name, _)| *name)
}

fn level_rank(level: &str) -> Option<usize> {
    LEVEL_ORDER
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(level))
        .map(|(_, rank)| *rank)
}

fn logger_name(line: &str) -> Option<&str> {
    LOGGER_RE
        .captures(line)?
        .get(1)
        .map(|capture| capture.as_str())
}

fn component_prefixes(component: &str) -> Option<&'static [&'static str]> {
    COMPONENT_PREFIXES
        .iter()
        .find(|(name, _)| *name == component)
        .map(|(_, prefixes)| *prefixes)
}

fn matches_component(line: &str, prefixes: &[&str]) -> bool {
    let Some(name) = logger_name(line) else {
        return false;
    };
    prefixes.iter().any(|prefix| name.starts_with(prefix))
}

struct Filters {
    min_level: Option<usize>,
    component: Option<&'static [&'static str]>,
    since: Option<NaiveDateTime>,
}

impl Filters {
    fn active(&self) -> bool {
        self.min_level.is_some() || self.component.is_some() || self.since.is_some()
    }

    fn matches(&self, line: &str) -> bool {
        if let Some(since) = self.since
            && let Some(timestamp) = line_timestamp(line)
            && timestamp < since
        {
            return false;
        }
        if let Some(rank) = self.min_level
            && let Some(level) = line_level(line)
            && level_rank(level).is_some_and(|value| value < rank)
        {
            return false;
        }
        match self.component {
            Some(prefixes) => matches_component(line, prefixes),
            None => true,
        }
    }
}

/// Stateful filter carrying a record's verdict onto unstamped continuation lines.
struct LineFilter<'a> {
    filters: &'a Filters,
    carry: Option<bool>,
}

impl<'a> LineFilter<'a> {
    fn new(filters: &'a Filters) -> Self {
        Self {
            filters,
            carry: None,
        }
    }

    fn keep(&mut self, line: &str) -> bool {
        if line_timestamp(line).is_some() {
            self.carry = Some(self.filters.matches(line));
        } else if self.carry.is_none() {
            let timed = self.filters.since.is_some() || self.filters.min_level.is_some();
            return !timed && self.filters.matches(line);
        }
        self.carry.unwrap_or(false)
    }
}

fn read_last_n_lines(path: &Path, count: usize) -> Vec<String> {
    let Ok(metadata) = fs::metadata(path) else {
        return Vec::new();
    };
    let size = metadata.len();
    if size == 0 || count == 0 {
        return Vec::new();
    }
    let raw_lines: Vec<String> = if size <= INLINE_LIMIT {
        match fs::read(path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes)
                .lines()
                .map(str::to_owned)
                .collect(),
            Err(_) => return Vec::new(),
        }
    } else {
        let Ok(mut file) = File::open(path) else {
            return Vec::new();
        };
        let mut chunk_size: u64 = 8192;
        let mut lines: Vec<Vec<u8>> = Vec::new();
        let mut position = size;
        while position > 0 && lines.len() <= count + 1 {
            let read_size = chunk_size.min(position);
            position -= read_size;
            if file.seek(SeekFrom::Start(position)).is_err() {
                return Vec::new();
            }
            let mut buffer = vec![0_u8; read_size as usize];
            if file.read_exact(&mut buffer).is_err() {
                return Vec::new();
            }
            let chunk_lines: Vec<Vec<u8>> = buffer
                .split(|byte| *byte == b'\n')
                .map(|line| line.to_vec())
                .collect();
            if lines.is_empty() {
                lines = chunk_lines;
            } else {
                let trailing = chunk_lines.last().cloned().unwrap_or_default();
                lines[0] = [trailing, lines[0].clone()].concat();
                lines = [
                    &chunk_lines[..chunk_lines.len().saturating_sub(1)],
                    &lines[..],
                ]
                .concat();
            }
            chunk_size = (chunk_size * 2).min(65_536);
        }
        lines
            .into_iter()
            .filter(|raw| raw.iter().any(|byte| !byte.is_ascii_whitespace()))
            .map(|raw| String::from_utf8_lossy(&raw).into_owned())
            .collect()
    };
    raw_lines
        .into_iter()
        .rev()
        .take(count)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

fn read_tail(path: &Path, lines: usize, filters: &Filters, search: Option<&str>) -> Vec<String> {
    let has_filters = filters.active() || search.is_some();
    let raw = if has_filters {
        let overread = lines.saturating_mul(20).clamp(2000, 8000);
        read_last_n_lines(path, overread)
    } else {
        read_last_n_lines(path, lines)
    };
    let mut filter = LineFilter::new(filters);
    let mut selected: Vec<String> = raw.into_iter().filter(|line| filter.keep(line)).collect();
    if let Some(search) = search {
        let needle = search.to_ascii_lowercase();
        selected.retain(|line| line.to_ascii_lowercase().contains(&needle));
    }
    selected
        .into_iter()
        .rev()
        .take(lines)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

fn modified_epoch(path: &Path) -> Option<f64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs_f64())
}

/// Inventory of the known log files (plus rotated generations and root-home update logs).
pub(super) fn inventory(root: &Path) -> Vec<Value> {
    LOG_FILES
        .iter()
        .map(|(name, filename)| {
            let path = log_path(root, name).unwrap_or_else(|| root.join("logs").join(filename));
            let metadata = fs::symlink_metadata(&path)
                .ok()
                .filter(|metadata| metadata.file_type().is_file());
            let rotated: Vec<Value> = (1..=5)
                .filter_map(|generation| {
                    let rotated_path = path.with_file_name(format!("{filename}.{generation}"));
                    let metadata = fs::symlink_metadata(&rotated_path).ok()?;
                    metadata.file_type().is_file().then(|| {
                        json!({
                            "suffix": format!(".{generation}"),
                            "size": metadata.len(),
                        })
                    })
                })
                .collect();
            json!({
                "name": name,
                "filename": filename,
                "path": path.display().to_string(),
                "root_home": ROOT_HOME_LOGS.contains(name),
                "available": metadata.is_some(),
                "size": metadata.as_ref().map_or(0, fs::Metadata::len),
                "modified_at": metadata.as_ref().and_then(|_| modified_epoch(&path)),
                "rotated": rotated,
            })
        })
        .collect()
}

/// `GET /api/logs`.
pub(super) async fn get_logs(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let file = query
        .get("file")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "agent".to_owned());
    if !LOG_FILES.iter().any(|(name, _)| *name == file) {
        return json_error(StatusCode::BAD_REQUEST, format!("Unknown log file: {file}"));
    }
    let lines = match query.get("lines") {
        None => 100usize,
        Some(raw) => match raw.trim().parse::<usize>() {
            Ok(value) => value.clamp(1, MAX_REQUEST_LINES),
            Err(_) => return json_error(StatusCode::BAD_REQUEST, "lines must be an integer"),
        },
    };
    let level = query
        .get("level")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("all"));
    let min_level = match level {
        None => None,
        Some(level) => match level_rank(&level) {
            Some(rank) => Some(rank),
            None => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "Invalid level: {level}. Use DEBUG, INFO, WARNING, ERROR, or CRITICAL."
                    ),
                );
            }
        },
    };
    let component = query
        .get("component")
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty() && value != "all");
    let component = match component {
        None => None,
        Some(component) => match component_prefixes(&component) {
            Some(prefixes) => Some(prefixes),
            None => {
                let available = COMPONENT_PREFIXES
                    .iter()
                    .map(|(name, _)| *name)
                    .collect::<Vec<_>>()
                    .join(", ");
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("Unknown component: {component}. Available: {available}"),
                );
            }
        },
    };
    let since = match query.get("since").map(|value| value.trim()) {
        None | Some("") => None,
        Some(raw) => match parse_since(raw) {
            Some(since) => Some(since),
            None => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "Invalid since value. Use a relative duration like 1h, 30m, or 2d.",
                );
            }
        },
    };
    let search = match query.get("search").map(|value| value.trim()) {
        None | Some("") => None,
        Some(raw) => {
            if raw.chars().count() > MAX_SEARCH_CHARS {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("search must be at most {MAX_SEARCH_CHARS} characters"),
                );
            }
            Some(raw.to_owned())
        }
    };
    let scope = match super::scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root.clone();
    let file_for_read = file.clone();
    let result = tokio::task::spawn_blocking(move || {
        let Some(path) = log_path(&root, &file_for_read) else {
            return Vec::new();
        };
        if !path.is_file() {
            return Vec::new();
        }
        let filters = Filters {
            min_level,
            component,
            since,
        };
        read_tail(&path, lines, &filters, search.as_deref())
            .into_iter()
            .map(|line| redact_bounded_line(&line, MAX_LINE_CHARS))
            .collect::<Vec<_>>()
    })
    .await;
    match result {
        Ok(lines) => Json(json!({
            "file": file,
            "lines": lines,
            "redacted": true,
        }))
        .into_response(),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read logs"),
    }
}

/// `GET /api/logs/files`.
pub(super) async fn list_log_files(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match super::scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    match tokio::task::spawn_blocking(move || inventory(&root)).await {
        Ok(files) => Json(json!({"files": files, "redacted": true})).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list log files",
        ),
    }
}

/// Dashboard router fragment for the log viewer.
pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::get;
    axum::Router::new()
        .route("/api/logs", get(get_logs))
        .route("/api/logs/files", get(list_log_files))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_tail_and_continuation_lines() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("tester");
        fs::create_dir_all(root.join("logs")).unwrap();
        let path = root.join("logs/agent.log");
        fs::write(
            &path,
            "2026-01-01 10:00:00,000 INFO agent: started\n\
             2026-01-01 10:00:01,000 ERROR tools: failed\n\
             continuation sk-De2fDe2fDe2fDe2fDe2fDe2f\n\
             2026-01-01 10:00:02,000 INFO cron: quiet\n",
        )
        .unwrap();
        let filters = Filters {
            min_level: Some(level_rank("ERROR").unwrap()),
            component: None,
            since: None,
        };
        let lines = read_tail(&path, 10, &filters, None);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].contains("continuation"));
        let component = Filters {
            min_level: None,
            component: Some(component_prefixes("tools").unwrap()),
            since: None,
        };
        let lines = read_tail(&path, 10, &component, None);
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn root_home_logs_resolve_outside_profile() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("tester");
        fs::create_dir_all(&root).unwrap();
        let path = log_path(&root, "update").unwrap();
        assert_eq!(path, dir.path().join("logs/update.log"));
        assert_eq!(
            log_path(&root, "agent").unwrap(),
            root.join("logs/agent.log")
        );
    }
}
