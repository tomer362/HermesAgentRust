//! `hermes logs` — view and filter profile log files.
//!
//! Ports upstream `hermes_cli/logs.py`: the known log names, last-N tailing (chunked for files
//! over 1 MiB), level/session/since/component filters with unstamped continuation lines, a live
//! follow loop, and the directory listing. CLI chat, cron and tick turns append to `agent.log`
//! with size-based rotation; the gateway appends structured lifecycle lines to `gateway.log`
//! (`crates/gateway/src/logging.rs`); update and handoff logs are read from the Hermes home.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, NaiveDateTime};
use hermes_config::document as doc;
use regex::Regex;

const LOG_FILES: [(&str, &str); 8] = [
    ("agent", "agent.log"),
    ("errors", "errors.log"),
    ("gateway", "gateway.log"),
    ("gui", "gui.log"),
    ("desktop", "desktop.log"),
    ("update", "update.log"),
    ("handoff", "desktop-update-handoff.log"),
    ("mcp", "mcp-stderr.log"),
];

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

/// What one `hermes logs` invocation reads.
pub struct Options<'a> {
    pub log_name: &'a str,
    pub lines: usize,
    pub follow: bool,
    pub level: Option<&'a str>,
    pub session: Option<&'a str>,
    pub since: Option<&'a str>,
    pub component: Option<&'a str>,
}

fn log_dir(root: &Path, log_name: &str) -> PathBuf {
    // Update/handoff logs live at the Hermes home, not under a named profile.
    if matches!(log_name, "update" | "handoff")
        && root
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "profiles")
        && let Some(home) = root.parent().and_then(Path::parent)
    {
        return home.join("logs");
    }
    root.join("logs")
}

fn home_log_dir(root: &Path) -> PathBuf {
    if root
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "profiles")
        && let Some(home) = root.parent().and_then(Path::parent)
    {
        return home.join("logs");
    }
    root.join("logs")
}

pub(crate) fn log_path(root: &Path, log_name: &str) -> Option<PathBuf> {
    let filename = LOG_FILES
        .iter()
        .find(|(name, _)| *name == log_name)
        .map(|(_, filename)| *filename)?;
    Some(log_dir(root, log_name).join(filename))
}

/// Rotation limits from `logging.max_size_mb` and `logging.backup_count`.
fn rotation_limits(root: &Path) -> (u64, usize) {
    let defaults = (5.0_f64, 3_i64);
    let (megabytes, backups) = fs::read_to_string(root.join("config.yaml"))
        .ok()
        .and_then(|text| doc::parse_document(&text).ok())
        .map_or(defaults, |config| {
            let megabytes = doc::get_path(&config, "logging.max_size_mb")
                .ok()
                .flatten()
                .and_then(|value| value.as_f64())
                .unwrap_or(defaults.0);
            let backups = doc::get_path(&config, "logging.backup_count")
                .ok()
                .flatten()
                .and_then(|value| value.as_i64())
                .unwrap_or(defaults.1);
            (megabytes, backups)
        });
    let bytes = if megabytes > 0.0 {
        (megabytes * 1_048_576.0) as u64
    } else {
        0
    };
    (bytes, backups.max(0) as usize)
}

fn rotated(path: &Path, generation: usize) -> PathBuf {
    PathBuf::from(format!("{}.{generation}", path.display()))
}

/// Rotate `path` to `.1`, shifting older generations up to `backups`; zero backups truncates.
fn rotate(path: &Path, backups: usize) -> Result<()> {
    if backups == 0 {
        fs::write(path, b"").with_context(|| format!("truncate {}", path.display()))?;
        return Ok(());
    }
    for generation in (1..backups).rev() {
        let from = rotated(path, generation);
        if from.exists() {
            fs::rename(&from, rotated(path, generation + 1))
                .with_context(|| format!("rotate {}", from.display()))?;
        }
    }
    fs::rename(path, rotated(path, 1)).with_context(|| format!("rotate {}", path.display()))?;
    Ok(())
}

fn append_line(
    root: &Path,
    file_name: &str,
    line: &str,
    max_bytes: u64,
    backups: usize,
) -> Result<()> {
    let path = root.join("logs").join(file_name);
    let current = fs::metadata(&path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    if max_bytes > 0 && current > 0 && current + line.len() as u64 > max_bytes {
        rotate(&path, backups)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    file.write_all(line.as_bytes())
        .with_context(|| format!("append {}", path.display()))?;
    Ok(())
}

/// Append one structured line to the profile's agent log (and WARNING+ lines to the fixed
/// `errors.log` sink, matching upstream `hermes_logging.py`: 2 MiB, 2 backups).
pub(crate) fn append(
    root: &Path,
    level: &str,
    component: &str,
    session: &str,
    message: &str,
) -> Result<()> {
    append_at(
        root,
        level,
        component,
        session,
        message,
        chrono::Local::now(),
    )
}

/// [`append`] with an injected clock so fake `--now` scheduler runs stamp deterministic records.
pub(crate) fn append_at(
    root: &Path,
    level: &str,
    component: &str,
    session: &str,
    message: &str,
    now: DateTime<Local>,
) -> Result<()> {
    let dir = root.join("logs");
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    // hermes_logging.py:107 `_LOG_FORMAT`: "%(asctime)s %(levelname)s%(session_tag)s %(name)s:
    // %(message)s", asctime carrying milliseconds after a comma, the tag " [<session>]" only
    // when a session is bound. `component` is the logger name.
    let timestamp = format!(
        "{},{:03}",
        now.format("%Y-%m-%d %H:%M:%S"),
        now.timestamp_subsec_millis()
    );
    let tag = if session.is_empty() {
        String::new()
    } else {
        format!(" [{session}]")
    };
    let policy = hermes_config::redaction::RedactionPolicy::for_profile_cached(root);
    let message =
        hermes_tools::redact::redact_log_urls(&hermes_tools::redact::redact_sensitive_text_full(
            message,
            hermes_tools::redact::RedactOptions {
                force: false,
                redact_enabled: policy.redact_secrets,
                keep_phone_numbers: !policy.redact_phone_numbers,
                ..hermes_tools::redact::RedactOptions::default()
            },
        ));
    let line = format!("{timestamp} {level}{tag} {component}: {message}\n");
    let (max_bytes, backups) = rotation_limits(root);
    append_line(root, "agent.log", &line, max_bytes, backups)?;
    if matches!(
        level.trim().to_ascii_uppercase().as_str(),
        "WARNING" | "ERROR" | "CRITICAL"
    ) {
        // Upstream errors.log handler: WARNING+, fixed 2 MiB / 2 backups, same formatter and
        // redaction. Best-effort so a failing errors sink never loses the agent.log record.
        let _ = append_line(root, "errors.log", &line, 2 * 1024 * 1024, 2);
    }
    Ok(())
}

fn parse_since(value: &str) -> Option<NaiveDateTime> {
    let lowered = value.trim().to_lowercase();
    let captures = SINCE_RE.captures(lowered.as_str())?;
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
    let stamp = captures.get(1)?.as_str().replace('T', " ");
    NaiveDateTime::parse_from_str(&stamp, "%Y-%m-%d %H:%M:%S").ok()
}

fn line_level(line: &str) -> Option<&str> {
    LEVEL_RE
        .captures(line)
        .and_then(|captures| captures.get(1).map(|level| level.as_str()))
}

fn logger_name(line: &str) -> Option<&str> {
    LOGGER_RE
        .captures(line)
        .and_then(|captures| captures.get(1).map(|name| name.as_str()))
}

fn matches_component(line: &str, prefixes: &[&str]) -> bool {
    logger_name(line).is_some_and(|name| prefixes.iter().any(|prefix| name.starts_with(prefix)))
}

fn matches_filters(
    line: &str,
    min_level: Option<&str>,
    session: Option<&str>,
    since: Option<NaiveDateTime>,
    component: Option<&[&str]>,
) -> bool {
    if let Some(cutoff) = since
        && let Some(timestamp) = line_timestamp(line)
        && timestamp < cutoff
    {
        return false;
    }
    if let Some(minimum) = min_level
        && let Some(level) = line_level(line)
    {
        let rank = |value: &str| {
            LEVEL_ORDER
                .iter()
                .find(|(name, _)| *name == value)
                .map(|(_, rank)| *rank)
                .unwrap_or(0)
        };
        if rank(level) < rank(minimum) {
            return false;
        }
    }
    if let Some(needle) = session
        && !line.contains(needle)
    {
        return false;
    }
    component.is_none_or(|prefixes| matches_component(line, prefixes))
}

/// Stateful filters over consecutive lines: an unstamped line continues the record above it.
struct LineFilter {
    min_level: Option<String>,
    session: Option<String>,
    since: Option<NaiveDateTime>,
    component: Option<Vec<&'static str>>,
    carry: Option<bool>,
}

impl LineFilter {
    fn new(
        level: Option<&str>,
        session: Option<&str>,
        since: Option<NaiveDateTime>,
        component: Option<&str>,
    ) -> Result<Self> {
        let component = component
            .map(|name| {
                COMPONENT_PREFIXES
                    .iter()
                    .find(|(component, _)| *component == name)
                    .map(|(_, prefixes)| prefixes.to_vec())
                    .with_context(|| {
                        format!(
                            "unknown component: {name}. Available: {}",
                            COMPONENT_PREFIXES
                                .iter()
                                .map(|(component, _)| *component)
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    })
            })
            .transpose()?;
        Ok(Self {
            min_level: level.map(str::to_owned),
            session: session.map(str::to_owned),
            since,
            component,
            carry: None,
        })
    }

    fn keep(&mut self, line: &str) -> bool {
        let component = self.component.as_deref();
        if line_timestamp(line).is_some() {
            self.carry = Some(matches_filters(
                line,
                self.min_level.as_deref(),
                self.session.as_deref(),
                self.since,
                component,
            ));
        } else if self.carry.is_none() {
            let timed = self.since.is_some() || self.min_level.is_some();
            return !timed
                && matches_filters(
                    line,
                    self.min_level.as_deref(),
                    self.session.as_deref(),
                    self.since,
                    component,
                );
        }
        self.carry.unwrap_or(false)
    }
}

/// Print the profile's log files with sizes and ages.
pub fn list(root: &Path) -> Result<()> {
    let log_dir = root.join("logs");
    if !log_dir.exists() {
        println!("No logs directory at {}/logs/", root.display());
        return Ok(());
    }
    println!("Log files in {}/logs/:\n", root.display());
    let mut entries: Vec<PathBuf> = fs::read_dir(&log_dir)
        .with_context(|| format!("read {}", log_dir.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|extension| extension == "log"))
        .collect();
    entries.sort();
    if entries.is_empty() {
        println!("  (no log files yet — run 'hermes chat' to generate logs)");
        return Ok(());
    }
    for path in entries {
        let metadata = fs::metadata(&path)?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("log");
        println!(
            "  {:<25} {:>8}   {}",
            name,
            size_label(metadata.len()),
            age_label(metadata.modified()?)
        );
    }
    let home = home_log_dir(root);
    if home != log_dir && home.is_dir() {
        println!();
        println!(
            "Home logs in {}/logs/:\n",
            home.parent().unwrap_or(&home).display()
        );
        let mut home_entries = fs::read_dir(&home)
            .with_context(|| format!("read {}", home.display()))?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|extension| extension == "log"))
            .collect::<Vec<_>>();
        home_entries.sort();
        for path in home_entries {
            let metadata = fs::metadata(&path)?;
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("log");
            println!(
                "  {:<25} {:>8}   {}",
                name,
                size_label(metadata.len()),
                age_label(metadata.modified()?)
            );
        }
    }
    Ok(())
}

/// Tail (and optionally follow) one log with the active filters.
pub fn run(root: &Path, options: &Options<'_>) -> Result<()> {
    if options.log_name == "list" {
        return list(root);
    }
    let path = log_path(root, options.log_name).with_context(|| {
        format!(
            "unknown log: '{}'. Available: {}",
            options.log_name,
            LOG_FILES
                .iter()
                .map(|(name, _)| *name)
                .collect::<Vec<_>>()
                .join(", ")
        )
    })?;
    if !path.exists() {
        bail!(
            "log file not found: {}\n(logs are created when Hermes runs — try 'hermes chat' first)",
            path.display()
        );
    }
    let since = options
        .since
        .map(|value| {
            parse_since(value).with_context(|| {
                format!("invalid --since value: '{value}'. Use a format like '1h', '30m', '2d'.")
            })
        })
        .transpose()?;
    let level = options.level.map(|value| value.to_ascii_uppercase());
    if let Some(level) = &level
        && !LEVEL_ORDER.iter().any(|(name, _)| name == level)
    {
        bail!(
            "invalid --level: '{}'. Use DEBUG, INFO, WARNING, ERROR, or CRITICAL.",
            options.level.unwrap_or_default()
        );
    }
    let component = options.component.map(str::to_lowercase);
    let mut filter = LineFilter::new(
        level.as_deref(),
        options.session,
        since,
        component.as_deref(),
    )?;
    let has_filters =
        level.is_some() || options.session.is_some() || since.is_some() || component.is_some();
    let mut lines = read_last_n_lines(
        &path,
        if has_filters {
            std::cmp::max(options.lines * 20, 2000)
        } else {
            options.lines
        },
    )?;
    if has_filters {
        lines = lines
            .into_iter()
            .filter(|line| filter.keep(line))
            .collect::<Vec<_>>();
    }
    let lines = lines
        .into_iter()
        .rev()
        .take(options.lines)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>();

    let mut parts = Vec::new();
    if let Some(level) = &level {
        parts.push(format!("level>{level}"));
    }
    if let Some(session) = options.session {
        parts.push(format!("session={session}"));
    }
    if let Some(component) = options.component {
        parts.push(format!("component={component}"));
    }
    if let Some(since) = options.since {
        parts.push(format!("since={since}"));
    }
    let filters = if parts.is_empty() {
        String::new()
    } else {
        format!(" [{}]", parts.join(", "))
    };
    let mode = if options.follow {
        "Ctrl+C to stop".to_owned()
    } else {
        format!("last {}", options.lines)
    };
    println!(
        "--- {}/logs/{}{filters} ({mode}) ---",
        root.display(),
        LOG_FILES
            .iter()
            .find(|(name, _)| *name == options.log_name)
            .map(|(_, filename)| *filename)
            .unwrap_or_default()
    );
    for line in lines {
        print!("{line}");
    }
    if options.follow {
        follow(&path, &mut filter)?;
    }
    Ok(())
}

fn read_last_n_lines(path: &Path, count: usize) -> Result<Vec<String>> {
    const INLINE_LIMIT: u64 = 1_048_576;
    let size = fs::metadata(path)?.len();
    if size == 0 {
        return Ok(Vec::new());
    }
    if size <= INLINE_LIMIT {
        // Logs can hold invalid UTF-8 (a cut multi-byte write, binary output); decode lossily
        // as the large-file path does instead of dropping the whole tail.
        let bytes = fs::read(path)?;
        let text = String::from_utf8_lossy(&bytes);
        let lines = text
            .lines()
            .map(|line| format!("{line}\n"))
            .collect::<Vec<_>>();
        return Ok(lines
            .into_iter()
            .rev()
            .take(count)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect());
    }
    let mut file = File::open(path)?;
    let mut chunk_size: u64 = 8192;
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let mut position = size;
    while position > 0 && lines.len() <= count + 1 {
        let read_size = chunk_size.min(position);
        position -= read_size;
        file.seek(SeekFrom::Start(position))?;
        let mut buffer = vec![0_u8; usize::try_from(read_size)?];
        file.read_exact(&mut buffer)?;
        let chunk_lines = buffer
            .split(|byte| *byte == b'\n')
            .map(|line| line.to_vec())
            .collect::<Vec<_>>();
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
        chunk_size = (chunk_size * 2).min(65536);
    }
    let decoded = lines
        .into_iter()
        .filter(|raw| raw.iter().any(|byte| !byte.is_ascii_whitespace()))
        .map(|raw| format!("{}\n", String::from_utf8_lossy(&raw)))
        .collect::<Vec<_>>();
    Ok(decoded
        .into_iter()
        .rev()
        .take(count)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect())
}

fn follow(path: &Path, filter: &mut LineFilter) -> Result<()> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    reader.seek(SeekFrom::End(0))?;
    let mut pending: Vec<u8> = Vec::new();
    loop {
        if reader.read_until(b'\n', &mut pending)? == 0 {
            std::thread::sleep(Duration::from_millis(300));
            continue;
        }
        // Wait for the writer to finish a partial line so filters see whole records.
        if pending.last() != Some(&b'\n') {
            continue;
        }
        let line = String::from_utf8_lossy(&pending).into_owned();
        pending.clear();
        if filter.keep(&line) {
            print!("{line}");
            std::io::stdout().flush()?;
        }
    }
}

fn size_label(size: u64) -> String {
    if size < 1024 {
        format!("{size}B")
    } else if size < 1024 * 1024 {
        format!("{:.1}KB", size as f64 / 1024.0)
    } else {
        format!("{:.1}MB", size as f64 / (1024.0 * 1024.0))
    }
}

fn age_label(modified: std::time::SystemTime) -> String {
    let age = std::time::SystemTime::now()
        .duration_since(modified)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    if age < 60 {
        "just now".to_owned()
    } else if age < 3600 {
        format!("{}m ago", age / 60)
    } else if age < 86400 {
        format!("{}h ago", age / 3600)
    } else {
        chrono::DateTime::<Local>::from(modified)
            .format("%Y-%m-%d")
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use tempfile::TempDir;

    #[test]
    fn fake_clock_timestamps_flow_to_agent_and_errors_logs() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path();
        let now = Local
            .with_ymd_and_hms(2030, 1, 1, 10, 0, 0)
            .single()
            .unwrap();
        append_at(root, "INFO", "cron.scheduler", "", "quiet", now).unwrap();
        append_at(root, "ERROR", "cron.scheduler", "", "loud", now).unwrap();
        let agent = fs::read_to_string(root.join("logs/agent.log")).unwrap();
        let errors = fs::read_to_string(root.join("logs/errors.log")).unwrap();
        assert!(agent.starts_with("2030-01-01 10:00:00,000 INFO cron.scheduler: quiet\n"));
        assert!(agent.contains("2030-01-01 10:00:00,000 ERROR cron.scheduler: loud\n"));
        assert_eq!(
            errors,
            "2030-01-01 10:00:00,000 ERROR cron.scheduler: loud\n"
        );
    }

    #[test]
    fn errors_log_rotates_at_fixed_two_mib_with_two_backups() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path();
        let now = Local
            .with_ymd_and_hms(2030, 1, 1, 10, 0, 0)
            .single()
            .unwrap();
        let body = "w".repeat(1_100_000);
        for _ in 0..3 {
            append_at(root, "WARNING", "cron.scheduler", "", &body, now).unwrap();
        }
        assert!(root.join("logs/errors.log").is_file());
        assert!(root.join("logs/errors.log.1").is_file());
        assert!(root.join("logs/errors.log.2").is_file());
        assert!(!root.join("logs/errors.log.3").exists());
        for name in ["errors.log", "errors.log.1", "errors.log.2"] {
            let size = fs::metadata(root.join("logs").join(name)).unwrap().len();
            assert!(size <= 2 * 1024 * 1024, "{name}: {size}");
        }
        // agent.log follows logging.max_size_mb (5 MiB default) and did not rotate.
        assert!(!root.join("logs/agent.log.1").exists());
    }

    #[test]
    fn warnings_also_append_to_the_errors_log_sink() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path();
        append(root, "INFO", "agent", "", "quiet info").unwrap();
        append(root, "WARNING", "cron.scheduler", "s1", "job failed").unwrap();
        append(root, "ERROR", "cron.scheduler", "", "job crashed").unwrap();
        let agent = fs::read_to_string(root.join("logs/agent.log")).unwrap();
        assert!(agent.contains("quiet info"), "{agent}");
        let errors = fs::read_to_string(root.join("logs/errors.log")).unwrap();
        assert!(!errors.contains("quiet info"), "{errors}");
        assert!(
            errors.contains("WARNING [s1] cron.scheduler: job failed"),
            "{errors}"
        );
        assert!(
            errors.contains("ERROR cron.scheduler: job crashed"),
            "{errors}"
        );
    }

    #[test]
    fn appends_rotate_when_the_size_limit_is_crossed() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path();
        fs::write(
            root.join("config.yaml"),
            "logging:\n  max_size_mb: 0.0005\n  backup_count: 2\n",
        )
        .unwrap();
        let long = "x".repeat(300);
        append(root, "INFO", "agent", "one", &long).unwrap();
        append(root, "INFO", "agent", "two", &long).unwrap();
        append(root, "INFO", "agent", "three", &long).unwrap();
        assert!(root.join("logs/agent.log").is_file());
        assert!(root.join("logs/agent.log.1").is_file());
        assert!(root.join("logs/agent.log.2").is_file());
    }

    #[test]
    fn zero_backups_truncate_the_current_log() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path();
        fs::write(
            root.join("config.yaml"),
            "logging:\n  max_size_mb: 0.0005\n  backup_count: 0\n",
        )
        .unwrap();
        let long = "y".repeat(300);
        append(root, "INFO", "agent", "one", &long).unwrap();
        append(root, "INFO", "agent", "two", &long).unwrap();
        assert!(!root.join("logs/agent.log.1").exists());
        let text = fs::read_to_string(root.join("logs/agent.log")).unwrap();
        assert!(text.contains("[two] agent: "), "{text}");
        assert!(!text.contains("[one] agent: "), "{text}");
    }

    #[test]
    fn small_logs_with_invalid_utf8_still_tail() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("agent.log");
        fs::write(&path, b"first\nbad \xff byte\nlast\n").unwrap();
        let lines = read_last_n_lines(&path, 2).unwrap();
        assert_eq!(lines, ["bad \u{fffd} byte\n", "last\n"]);
    }

    #[test]
    fn per_profile_redaction_policy_gates_log_shapes_while_urls_stay_strict() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path();
        fs::write(
            root.join("config.yaml"),
            "security:\n  redact_secrets: false\n",
        )
        .unwrap();
        append(
            root,
            "INFO",
            "agent",
            "off",
            "token sk-De2fDe2fDe2fDe2fDe2fDe2f here",
        )
        .unwrap();
        let opted_out = fs::read_to_string(root.join("logs/agent.log")).unwrap();
        assert!(opted_out.contains("sk-De2f"), "{opted_out}");
        assert!(opted_out.contains("token sk-De2f"), "{opted_out}");

        // Profile `.env` overrides config, re-enabling shape redaction.
        fs::write(root.join(".env"), "HERMES_REDACT_SECRETS=true\n").unwrap();
        append(
            root,
            "INFO",
            "agent",
            "on",
            "token sk-Ef3aEf3aEf3aEf3aEf3aEf3a here",
        )
        .unwrap();
        let enabled = fs::read_to_string(root.join("logs/agent.log")).unwrap();
        assert!(!enabled.contains("sk-Ef3a"), "{enabled}");
        // Log URLs remain strict even when shape passes are opted out.
        let other = temporary.path().join("other");
        fs::create_dir_all(&other).unwrap();
        fs::write(
            other.join("config.yaml"),
            "security:\n  redact_secrets: false\n",
        )
        .unwrap();
        append(
            &other,
            "INFO",
            "agent",
            "url",
            "GET https://example.test/path?token=REL_RESUME_SECRET&view=public",
        )
        .unwrap();
        let url_log = fs::read_to_string(other.join("logs/agent.log")).unwrap();
        assert!(!url_log.contains("REL_RESUME_SECRET"), "{url_log}");
        assert!(url_log.contains("token=***"), "{url_log}");
        assert!(url_log.contains("view=public"), "{url_log}");
    }

    #[test]
    fn appended_lines_use_the_upstream_format_and_are_redacted() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path();
        append(
            root,
            "WARNING",
            "agent",
            "sess-1",
            "token sk-De2fDe2fDe2fDe2fDe2fDe2f here",
        )
        .unwrap();
        append(root, "INFO", "agent", "", "no session").unwrap();
        let text = fs::read_to_string(root.join("logs/agent.log")).unwrap();
        let mut lines = text.lines();
        let first = lines.next().unwrap();
        let shape = Regex::new(
            r"^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2},\d{3} WARNING \[sess-1\] agent: token ",
        )
        .unwrap();
        assert!(shape.is_match(first), "{first}");
        assert!(!first.contains("sk-De2f"), "{first}");
        let second = lines.next().unwrap();
        assert!(second.contains(" INFO agent: no session"), "{second}");
        // The filters `hermes logs` applies see these lines.
        assert_eq!(line_level(first), Some("WARNING"));
        assert_eq!(logger_name(first), Some("agent"));
        assert!(matches_component(first, &["agent"]));
        assert!(line_timestamp(first).is_some());
    }
}
