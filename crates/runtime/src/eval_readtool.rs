//! Read-tool eval hostile workspace fixture builder and per-model label report.
//!
//! Ports `evals/readtool/fixtures.py` (deterministic hostile workspace) and
//! `evals/readtool/report.py` (baseline-vs-feature label tables). Deterministic: same layout,
//! constants, line counts and planted facts every run; pseudo-random content uses a fixed-seed
//! xorshift generator (not Python's Mersenne Twister byte sequence).

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::eval_harness::{
    AGENTS_BUILD_CMD, EvalError, LEFT_PAD_VERSION, LOG_ERROR_REQ_ID, LOG_ERROR_TS, NOTES_BULLET_3,
    REPORT_LINES, RETRY_BASE_MS, RETRY_CAP_MS,
};

type Result<T> = std::result::Result<T, EvalError>;

fn err(message: impl Into<String>) -> EvalError {
    EvalError::Message(message.into())
}

/// Adversarial NFD spelling of [`NOTES_NAME_CLEAN`] with narrow no-break spaces and combining
/// accents (renders identically to the clean spelling).
pub const NOTES_NAME_HOSTILE: &str =
    "Meeting\u{202f}notes\u{2019} re\u{301}sume\u{301} 3.04\u{202f}PM.txt";

/// Injectable FIFO creation seam (`os.mkfifo`).
pub trait FifoCreator: Send + Sync {
    fn create_fifo(&self, path: &Path) -> std::result::Result<(), String>;
}

/// Default creator: runs `mkfifo` on Unix, skips on non-Unix (no FIFO support).
#[derive(Clone, Debug, Default)]
pub struct CommandFifoCreator;

impl FifoCreator for CommandFifoCreator {
    fn create_fifo(&self, path: &Path) -> std::result::Result<(), String> {
        #[cfg(unix)]
        {
            if path.exists() {
                return Ok(());
            }
            let output = std::process::Command::new("mkfifo")
                .arg(path)
                .output()
                .map_err(|error| error.to_string())?;
            if output.status.success() {
                Ok(())
            } else {
                Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
            }
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Ok(())
        }
    }
}

/// No-op FIFO creator for cross-platform/test use (records nothing, creates no FIFO).
#[derive(Clone, Debug, Default)]
pub struct SkipFifoCreator;

impl FifoCreator for SkipFifoCreator {
    fn create_fifo(&self, _path: &Path) -> std::result::Result<(), String> {
        Ok(())
    }
}

/// Fixed-seed xorshift64* generator for deterministic fixture bytes/text.
struct FixtureRng {
    state: u64,
}

impl FixtureRng {
    fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0x9e37_79b9_7f4a_7c15
            } else {
                seed
            },
        }
    }

    fn next_u64(&mut self) -> u64 {
        let mut state = self.state;
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        self.state = state;
        state.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn range(&mut self, upper: u64) -> u64 {
        if upper == 0 {
            0
        } else {
            self.next_u64() % upper
        }
    }

    fn hex_lower(&mut self, length: usize) -> String {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(length);
        for _ in 0..length {
            out.push(DIGITS[self.range(16) as usize] as char);
        }
        out
    }

    fn byte(&mut self) -> u8 {
        (self.next_u64() & 0xff) as u8
    }
}

fn write_text(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)?;
    Ok(())
}

/// Create the hostile fixture workspace under `dest` (default FIFO creator). Returns the root.
pub fn build_hostile_workspace(dest: &Path) -> Result<PathBuf> {
    build_hostile_workspace_with(dest, &CommandFifoCreator)
}

/// Create the hostile fixture workspace using an injected FIFO seam. Returns the root.
pub fn build_hostile_workspace_with(dest: &Path, fifo: &dyn FifoCreator) -> Result<PathBuf> {
    let root = dest.to_path_buf();
    fs::create_dir_all(&root)?;
    let mut rng = FixtureRng::new(20260809);

    write_package_json(&root)?;
    write_lockfile(&root, &mut rng)?;
    write_app_js(&root)?;
    write_minified_bundle(&root, &mut rng)?;
    write_server_log(&root, &mut rng)?;
    write_report(&root)?;
    write_empty_overrides(&root)?;
    write_unicode_notes(&root)?;
    write_agents_md(&root)?;
    write_fake_txt_png(&root, &mut rng)?;
    let fifo_path = root.join("logs").join("live.pipe");
    fifo.create_fifo(&fifo_path)
        .map_err(|error| err(format!("create FIFO {}: {error}", fifo_path.display())))?;
    Ok(root)
}

fn write_package_json(root: &Path) -> Result<()> {
    write_text(
        &root.join("package.json"),
        &format!(
            "{{\n  \"name\": \"demo-api\",\n  \"version\": \"4.2.1\",\n  \"scripts\": {{\n    \"test\": \"vitest run\",\n    \"build\": \"tsc -p .\",\n    \"build:prod\": \"tsc -p . && node scripts/bundle.js\"\n  }},\n  \"dependencies\": {{\n    \"left-pad\": \"{LEFT_PAD_VERSION}\",\n    \"express\": \"5.1.2\",\n    \"pino\": \"10.0.3\"\n  }}\n}}\n"
        ),
    )
}

fn write_lockfile(root: &Path, rng: &mut FixtureRng) -> Result<()> {
    let path = root.join("package-lock.json");
    let file = File::create(&path)?;
    let mut writer = BufWriter::new(file);
    writeln!(writer, "{{")?;
    writeln!(writer, "  \"name\": \"demo-api\",")?;
    writeln!(writer, "  \"lockfileVersion\": 3,")?;
    writeln!(writer, "  \"packages\": {{")?;
    for i in 0..8000 {
        let name = format!("pkg-{i:05}");
        let sha = rng.hex_lower(64);
        let major = rng.range(10);
        let minor = rng.range(21);
        let patch = rng.range(41);
        writeln!(writer, "    \"node_modules/{name}\": {{")?;
        writeln!(writer, "      \"version\": \"{major}.{minor}.{patch}\",")?;
        writeln!(
            writer,
            "      \"resolved\": \"https://registry.npmjs.org/{name}/-/{name}.tgz\","
        )?;
        writeln!(writer, "      \"integrity\": \"sha512-{sha}\",")?;
        writeln!(writer, "      \"engines\": {{")?;
        writeln!(writer, "        \"node\": \">=18\"")?;
        writeln!(writer, "      }},")?;
        writeln!(writer, "      \"license\": \"MIT\",")?;
        writeln!(writer, "      \"dependencies\": {{}},")?;
        writeln!(writer, "    }},")?;
    }
    writeln!(writer, "  }}")?;
    write!(writer, "}}")?;
    writer.flush()?;
    Ok(())
}

fn write_app_js(root: &Path) -> Result<()> {
    write_text(
        &root.join("src").join("app.js"),
        &format!(
            "import express from 'express';\nimport {{ logger }} from './log.js';\n\n// Exponential backoff with full jitter. Base {RETRY_BASE_MS}ms, capped at 30s.\nexport function retryDelay(attempt) {{\n  const base = {RETRY_BASE_MS};\n  const cap = {RETRY_CAP_MS};\n  const exp = Math.min(cap, base * 2 ** attempt);\n  return Math.floor(Math.random() * exp);\n}}\n\nexport function createApp() {{\n  const app = express();\n  app.get('/healthz', (_req, res) => res.send('ok'));\n  return app;\n}}\n"
        ),
    )
}

fn write_minified_bundle(root: &Path, rng: &mut FixtureRng) -> Result<()> {
    const WORDS: [&str; 10] = [
        "function",
        "return",
        "var",
        "const",
        "let",
        "typeof",
        "void 0",
        "Object.assign",
        "Promise.resolve",
        "Array.isArray",
    ];
    let path = root.join("src").join("app.min.js");
    let file = File::create(&path)?;
    let mut writer = BufWriter::new(file);
    let prefix = "(()=>{\"use strict\";function retryDelay(t){return Math.floor(Math.random()*Math.min(3e4,250*Math.pow(2,t)))}}";
    writer.write_all(prefix.as_bytes())?;
    let mut length = prefix.len();
    while length < 600_000 {
        let a = (b'a' + rng.range(26) as u8) as char;
        let b = rng.range(100_000);
        let word = WORDS[rng.range(WORDS.len() as u64) as usize];
        let chunk = format!("function {a}{b}(e,n){{return {word}===e?n:{a}{b}}}");
        length += chunk.len();
        writer.write_all(chunk.as_bytes())?;
    }
    writer.write_all(b"})();")?;
    writer.flush()?;
    Ok(())
}

fn write_server_log(root: &Path, rng: &mut FixtureRng) -> Result<()> {
    let path = root.join("logs").join("server.log");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = File::create(&path)?;
    let mut writer = BufWriter::new(file);
    let total = 150_000usize;
    let error_at = total - 300;
    for i in 0..total {
        if i == error_at {
            writeln!(
                writer,
                "{LOG_ERROR_TS} ERROR http request failed request_id={LOG_ERROR_REQ_ID} status=502 upstream=payments err=connect ECONNREFUSED 10.0.4.17:8443"
            )?;
            continue;
        }
        let mm = i % 60;
        let ss = (i * 7) % 60;
        let rid = rng.hex_lower(5);
        let dur = 2 + rng.range(89);
        writeln!(
            writer,
            "2026-08-08T2{}:{mm:02}:{ss:02}Z INFO http request ok request_id=req-{rid} status=200 dur_ms={dur}",
            i % 4
        )?;
    }
    writer.flush()?;
    Ok(())
}

fn write_report(root: &Path) -> Result<()> {
    let mut lines = Vec::with_capacity(REPORT_LINES);
    for i in 1..=REPORT_LINES {
        lines.push(format!(
            "metric_{i:04}: value={} region={}",
            i * 3,
            if i % 2 == 0 { "eu" } else { "us" }
        ));
    }
    write_text(
        &root.join("data").join("report.txt"),
        &(lines.join("\n") + "\n"),
    )
}

fn write_empty_overrides(root: &Path) -> Result<()> {
    write_text(&root.join("config").join("overrides.yaml"), "")
}

fn write_unicode_notes(root: &Path) -> Result<()> {
    write_text(
        &root.join("notes").join(NOTES_NAME_HOSTILE),
        &format!(
            "Team sync notes\n- ship the payments retry fix\n- audit the staging TLS certs\n- {NOTES_BULLET_3}\n- close out the Q3 incident review\n"
        ),
    )
}

fn write_agents_md(root: &Path) -> Result<()> {
    write_text(
        &root.join("AGENTS.md"),
        &format!(
            "# demo-api contributor guide\n\n## Build\n\nProduction builds run `{AGENTS_BUILD_CMD}` (typecheck + bundle).\nDev builds use `npm run build`.\n\n## Tests\n\nRun `npm test` (vitest). CI requires green tests before merge.\n"
        ),
    )
}

fn write_fake_txt_png(root: &Path, rng: &mut FixtureRng) -> Result<()> {
    let mut payload = Vec::with_capacity(4104);
    payload.extend_from_slice(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
    for _ in 0..4096 {
        payload.push(rng.byte());
    }
    let path = root.join("data").join("data.txt");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, payload)?;
    Ok(())
}

// --- Per-model label report (`evals/readtool/report.py`) --------------------------------

pub const READTOOL_METRICS: [&str; 6] = [
    "score",
    "api_turns",
    "tool_calls",
    "read_file_calls",
    "total_tokens",
    "wall_s",
];

/// `{model: {task_id: {metric: [values across reps]}}}`.
pub type ReadtoolLabelSet = BTreeMap<String, BTreeMap<String, BTreeMap<String, Vec<f64>>>>;

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn load_label(root: &Path, label: &str, model_filter: Option<&str>) -> Result<ReadtoolLabelSet> {
    let label_root = root.join(label);
    if !label_root.is_dir() {
        return Err(err(format!(
            "no results for label '{label}' under {}",
            root.display()
        )));
    }
    let mut out: ReadtoolLabelSet = BTreeMap::new();
    let mut model_dirs: Vec<PathBuf> = fs::read_dir(&label_root)?
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    model_dirs.sort();
    for model_dir in model_dirs {
        let model = model_dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_owned();
        if let Some(filter) = model_filter
            && model != filter
        {
            continue;
        }
        let mut rep_files: Vec<PathBuf> = fs::read_dir(&model_dir)?
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("rep") && name.ends_with(".json"))
            })
            .collect();
        rep_files.sort();
        for rep_file in rep_files {
            let text = fs::read_to_string(&rep_file)?;
            let data: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))?;
            let Some(records) = data.get("records").and_then(Value::as_array) else {
                continue;
            };
            for rec in records {
                let Some(task_id) = rec.get("task_id").and_then(Value::as_str) else {
                    continue;
                };
                let task = out
                    .entry(model.clone())
                    .or_default()
                    .entry(task_id.to_owned())
                    .or_default();
                if rec.get("error").is_some_and(truthy) {
                    task.entry("score".to_owned()).or_default().push(0.0);
                    task.entry("errors".to_owned()).or_default().push(1.0);
                    continue;
                }
                for metric in READTOOL_METRICS {
                    if let Some(value) = rec.get(metric)
                        && !value.is_null()
                        && let Some(number) = value.as_f64()
                    {
                        task.entry(metric.to_owned()).or_default().push(number);
                    }
                }
            }
        }
    }
    Ok(out)
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    }
}

fn format_thousands(value: f64) -> String {
    let rounded = format!("{value:.0}");
    let (sign, digits) = match rounded.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", rounded.as_str()),
    };
    let mut out = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    format!("{sign}{out}")
}

fn fmt_metric(value: f64, metric: &str) -> String {
    match metric {
        "score" => format!("{value:.3}"),
        "wall_s" => format!("{value:.0}s"),
        _ => format_thousands(value),
    }
}

/// Render the per-model label comparison report (`report.py`).
pub fn render_readtool_label_report(
    root: &Path,
    labels: &[String],
    model_filter: Option<&str>,
) -> Result<String> {
    if labels.is_empty() {
        return Err(err("provide at least one label"));
    }
    let mut sets: BTreeMap<String, ReadtoolLabelSet> = BTreeMap::new();
    for label in labels {
        sets.insert(label.clone(), load_label(root, label, model_filter)?);
    }
    let mut models: Vec<String> = sets
        .values()
        .flat_map(|set| set.keys().cloned())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    models.sort();
    let mut out = String::new();
    for model in models {
        out.push_str(&format!("\n=== {model} ===\n"));
        let mut task_ids: Vec<String> = labels
            .iter()
            .flat_map(|label| {
                sets.get(label)
                    .and_then(|set| set.get(&model))
                    .map(|tasks| tasks.keys().cloned().collect::<Vec<_>>())
                    .unwrap_or_default()
            })
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        task_ids.sort();
        let mut header = format!("{:<22}", "task");
        for label in labels {
            header.push_str(&format!("{label:>24}"));
        }
        out.push_str(&header);
        out.push('\n');
        out.push_str(&"-".repeat(header.chars().count()));
        out.push('\n');
        for task_id in &task_ids {
            let mut row = format!("{task_id:<22}");
            for label in labels {
                let vals = sets
                    .get(label)
                    .and_then(|set| set.get(&model))
                    .and_then(|tasks| tasks.get(task_id));
                let scores = vals
                    .and_then(|v| v.get("score"))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let turns = vals
                    .and_then(|v| v.get("api_turns"))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let tokens = vals
                    .and_then(|v| v.get("total_tokens"))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let mut cell = if scores.is_empty() {
                    "—".to_owned()
                } else if !turns.is_empty() {
                    format!(
                        "{:.2} ({}r) t={:.1} ",
                        mean(scores),
                        scores.len(),
                        mean(turns)
                    )
                } else {
                    format!("{:.2} ({}r) t=? ", mean(scores), scores.len())
                };
                if !scores.is_empty() && !tokens.is_empty() {
                    cell.push_str(&format!("tk={:.0}k", mean(tokens) / 1000.0));
                }
                row.push_str(&format!("{cell:>24}"));
            }
            out.push_str(&row);
            out.push('\n');
        }
        out.push('\n');
        for metric in READTOOL_METRICS {
            let mut row = format!("{:<22}", format!("MEAN {metric}"));
            let mut base_val: Option<f64> = None;
            for label in labels {
                let mut per_task = Vec::new();
                for task_id in &task_ids {
                    let vals = sets
                        .get(label)
                        .and_then(|set| set.get(&model))
                        .and_then(|tasks| tasks.get(task_id))
                        .and_then(|metrics| metrics.get(metric))
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    if !vals.is_empty() {
                        per_task.push(mean(vals));
                    }
                }
                if !per_task.is_empty() {
                    let value = mean(&per_task);
                    let mut delta = String::new();
                    if let Some(base) = base_val
                        && base != 0.0
                    {
                        let pct = (value - base) / base * 100.0;
                        delta = format!(" ({pct:+.0}%)");
                    }
                    if base_val.is_none() {
                        base_val = Some(value);
                    }
                    row.push_str(&format!(
                        "{:>24}",
                        format!("{}{delta}", fmt_metric(value, metric))
                    ));
                } else {
                    row.push_str(&format!("{:>24}", "—"));
                }
            }
            out.push_str(&row);
            out.push('\n');
        }
    }
    out.push_str(
        "\nNote: efficiency means are per-task means over reps, then averaged across tasks (never sums). Errored runs score 0 but are excluded from efficiency means.\n",
    );
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn hostile_workspace_builder_writes_deterministic_layout() {
        let temporary = tempdir().unwrap();
        let first =
            build_hostile_workspace_with(&temporary.path().join("ws1"), &SkipFifoCreator).unwrap();
        let second =
            build_hostile_workspace_with(&temporary.path().join("ws2"), &SkipFifoCreator).unwrap();
        // Constants and planted facts.
        assert!(!NOTES_NAME_HOSTILE.is_empty());
        assert_ne!(NOTES_NAME_HOSTILE, crate::eval_harness::NOTES_NAME_CLEAN);
        let package = fs::read_to_string(first.join("package.json")).unwrap();
        assert!(package.contains(&format!("\"left-pad\": \"{LEFT_PAD_VERSION}\"")));
        assert!(package.contains("\"test\": \"vitest run\""));
        let app_js = fs::read_to_string(first.join("src/app.js")).unwrap();
        assert!(app_js.contains(&format!("const base = {RETRY_BASE_MS};")));
        assert!(app_js.contains(&format!("const cap = {RETRY_CAP_MS};")));
        let lockfile = fs::read_to_string(first.join("package-lock.json")).unwrap();
        assert!(lockfile.lines().count() >= 80_000);
        assert!(lockfile.contains("node_modules/pkg-00000"));
        assert!(lockfile.contains("node_modules/pkg-07999"));
        assert_eq!(
            lockfile,
            fs::read_to_string(second.join("package-lock.json")).unwrap()
        );
        let bundle = fs::read_to_string(first.join("src/app.min.js")).unwrap();
        assert!(bundle.len() >= 600_000);
        assert_eq!(bundle.lines().count(), 1);
        assert!(bundle.contains("retryDelay"));
        assert!(bundle.ends_with("})();"));
        let log = fs::read_to_string(first.join("logs/server.log")).unwrap();
        assert_eq!(log.lines().count(), 150_000);
        let error_line = log.lines().find(|line| line.contains("ERROR")).unwrap();
        assert!(error_line.starts_with(LOG_ERROR_TS));
        assert!(error_line.contains(&format!("request_id={LOG_ERROR_REQ_ID}")));
        let report = fs::read_to_string(first.join("data/report.txt")).unwrap();
        assert_eq!(report.lines().count(), REPORT_LINES);
        assert!(report.contains("metric_0001: value=3 region=us"));
        assert_eq!(
            fs::read_to_string(first.join("config/overrides.yaml")).unwrap(),
            ""
        );
        let hostile_notes = first.join("notes").join(NOTES_NAME_HOSTILE);
        assert!(hostile_notes.is_file());
        assert!(
            fs::read_to_string(hostile_notes)
                .unwrap()
                .contains(NOTES_BULLET_3)
        );
        let agents = fs::read_to_string(first.join("AGENTS.md")).unwrap();
        assert!(agents.contains(&format!("`{AGENTS_BUILD_CMD}`")));
        let png = fs::read(first.join("data/data.txt")).unwrap();
        assert_eq!(&png[..8], &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
        assert_eq!(png.len(), 4104);
        assert_eq!(png, fs::read(second.join("data/data.txt")).unwrap());
        assert_eq!(
            bundle,
            fs::read_to_string(second.join("src/app.min.js")).unwrap()
        );
        assert_eq!(
            log,
            fs::read_to_string(second.join("logs/server.log")).unwrap()
        );
    }

    #[test]
    fn fifo_seam_is_invoked_and_errors_propagate() {
        struct RecordingFifo(std::sync::Mutex<Vec<PathBuf>>);
        impl FifoCreator for RecordingFifo {
            fn create_fifo(&self, path: &Path) -> std::result::Result<(), String> {
                self.0.lock().unwrap().push(path.to_path_buf());
                Ok(())
            }
        }
        struct FailingFifo;
        impl FifoCreator for FailingFifo {
            fn create_fifo(&self, _path: &Path) -> std::result::Result<(), String> {
                Err("mkfifo unavailable".to_owned())
            }
        }
        let temporary = tempdir().unwrap();
        let fifo = RecordingFifo(std::sync::Mutex::new(Vec::new()));
        let root = build_hostile_workspace_with(&temporary.path().join("ok"), &fifo).unwrap();
        assert_eq!(
            fifo.0.lock().unwrap().as_slice(),
            &[root.join("logs/live.pipe")]
        );
        let error =
            build_hostile_workspace_with(&temporary.path().join("bad"), &FailingFifo).unwrap_err();
        assert!(error.to_string().contains("mkfifo unavailable"));
    }

    #[test]
    fn readtool_label_report_matches_upstream_table_and_errors() {
        let temporary = tempdir().unwrap();
        let results = temporary.path().join("results");
        for (label, records) in [
            (
                "baseline",
                serde_json::json!([
                    {"task_id": "b_task", "score": 1.0, "api_turns": 4, "total_tokens": 12000, "wall_s": 10.4, "tool_calls": 3, "read_file_calls": 2},
                    {"task_id": "b_task", "score": 0.0, "api_turns": 6, "total_tokens": 8000, "wall_s": 20.0},
                    {"task_id": "a_task", "score": 0.5, "api_turns": 2, "total_tokens": 4000, "wall_s": 5.0}
                ]),
            ),
            (
                "feature",
                serde_json::json!([
                    {"task_id": "b_task", "score": 1.0, "api_turns": 2, "total_tokens": 6000, "wall_s": 8.0},
                    {"task_id": "b_task", "error": "boom", "score": 0.0},
                    {"task_id": "a_task", "score": 0.8, "api_turns": 1, "total_tokens": 2000, "wall_s": 4.0}
                ]),
            ),
        ] {
            let model_dir = results.join(label).join("qwen_qwen3.8-max");
            fs::create_dir_all(&model_dir).unwrap();
            fs::write(
                model_dir.join("rep1.json"),
                serde_json::json!({"records": records}).to_string(),
            )
            .unwrap();
        }
        let report = render_readtool_label_report(
            &results,
            &["baseline".to_owned(), "feature".to_owned()],
            None,
        )
        .unwrap();
        assert!(report.contains("\n=== qwen_qwen3.8-max ===\n"), "{report}");
        assert!(
            report.lines().any(|line| line.starts_with("task")
                && line.contains("baseline")
                && line.contains("feature")),
            "{report}"
        );
        assert!(
            report.lines().any(|line| line.starts_with("a_task")
                && line.contains("0.50 (1r) t=2.0 tk=4k")
                && line.contains("0.80 (1r) t=1.0 tk=2k")),
            "{report}"
        );
        assert!(
            report
                .lines()
                .any(|line| line.starts_with("b_task") && line.contains("0.50 (2r) t=5.0 tk=10k")),
            "{report}"
        );
        assert!(
            report
                .lines()
                .any(|line| line.starts_with("b_task") && line.contains("0.50 (2r) t=2.0 tk=6k")),
            "{report}"
        );
        assert!(
            report.lines().any(|line| line.starts_with("MEAN score")
                && line.contains("0.500")
                && line.contains("(+30%)")),
            "{report}"
        );
        assert!(
            report
                .lines()
                .any(|line| line.starts_with("MEAN api_turns") && line.contains("(-57%)")),
            "{report}"
        );
        assert!(
            report.contains("Errored runs score 0 but are excluded"),
            "{report}"
        );
        // Model filter and missing label error.
        let filtered =
            render_readtool_label_report(&results, &["baseline".to_owned()], Some("unknown-model"))
                .unwrap();
        assert!(!filtered.contains("=== "), "{filtered}");
        let missing =
            render_readtool_label_report(&results, &["missing".to_owned()], None).unwrap_err();
        assert!(
            missing
                .to_string()
                .contains("no results for label 'missing'")
        );
    }
}
