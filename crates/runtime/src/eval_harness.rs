//! Deterministic eval fixture, scoring, report and receipt-verification helpers.
//!
//! Ports the offline edges of `evals/compaction/{fixtures,report}.py`,
//! `evals/readtool/tasks.py`, `evals/session_search_schema/{tasks,report}.py` and
//! `evals/shared_gateway/verify_receipt.py`. No live provider or network calls are made.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{Value, json};

#[derive(Debug, thiserror::Error)]
pub enum EvalError {
    #[error("{0}")]
    Message(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

type Result<T> = std::result::Result<T, EvalError>;

fn err(message: impl Into<String>) -> EvalError {
    EvalError::Message(message.into())
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid static regex")
}

// --- Compaction eval fixtures ----------------------------------------------------------

/// `evals/compaction/fixtures.py::estimate_tokens` (chars/4 convention).
pub fn estimate_tokens(message: &Value) -> usize {
    let mut total = message
        .get("content")
        .and_then(Value::as_str)
        .map_or(0, |content| content.chars().count());
    if let Some(tool_calls) = message.get("tool_calls").filter(|value| truthy(value)) {
        total += serde_json::to_string(tool_calls).map_or(0, |text| text.chars().count());
    }
    total / 4
}

pub fn total_tokens(messages: &[Value]) -> usize {
    messages.iter().map(estimate_tokens).sum()
}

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

/// `load_transcript`: load a transcript JSON (`{"messages": [...]}` or a bare array) and
/// optionally cap it chronologically, dropping trailing assistant tool-call rows.
pub fn load_transcript(path: &Path, cap_tokens: Option<usize>) -> Result<Vec<Value>> {
    let text = fs::read_to_string(path)?;
    let data: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))?;
    let messages = match data {
        Value::Object(mut object) => object
            .remove("messages")
            .and_then(|value| match value {
                Value::Array(messages) => Some(messages),
                _ => None,
            })
            .ok_or_else(|| err("transcript is missing messages"))?,
        Value::Array(messages) => messages,
        _ => return Err(err("transcript must be an object or array")),
    };
    let Some(cap_tokens) = cap_tokens else {
        return Ok(messages);
    };
    let mut prefix: Vec<Value> = Vec::new();
    let mut running = 0usize;
    for message in messages {
        let tokens = estimate_tokens(&message);
        if running + tokens > cap_tokens && prefix.len() > 10 {
            break;
        }
        prefix.push(message);
        running += tokens;
    }
    while prefix
        .last()
        .is_some_and(|last| last.get("tool_calls").is_some_and(truthy))
    {
        prefix.pop();
    }
    Ok(prefix)
}

/// Deterministic fake transcript for smoke tests (`synthetic_transcript`). Uses a small LCG
/// for the planted region codes (same shape/count as upstream; not Python's Mersenne Twister).
pub fn synthetic_transcript(n_turns: usize, seed: u64) -> Vec<Value> {
    let mut state = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut next_code = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        1000 + (state % 9000)
    };
    let mut messages = vec![
        json!({"role": "system", "content": "You are a test agent."}),
        json!({"role": "user", "content": "Work through the checklist and remember the codes."}),
    ];
    for index in 0..n_turns {
        let fact = if index % 10 == 0 {
            format!(
                " The deploy code for region {} is Z{}.",
                index / 10,
                next_code()
            )
        } else {
            String::new()
        };
        messages.push(json!({
            "role": "assistant",
            "content": format!("Working on step {index}.{fact}"),
            "tool_calls": [{
                "id": format!("c{index}"),
                "function": {
                    "name": "terminal",
                    "arguments": serde_json::to_string(&json!({"command": format!("echo step {index}")}))
                        .unwrap_or_default()
                }
            }]
        }));
        messages.push(json!({
            "role": "tool",
            "tool_call_id": format!("c{index}"),
            "content": format!("{}result-{index}", "step output ".repeat(200))
        }));
    }
    messages.push(json!({"role": "assistant", "content": "Checklist complete."}));
    messages
}

// --- Read-tool eval tasks and graders --------------------------------------------------

pub const LEFT_PAD_VERSION: &str = "1.3.0";
pub const RETRY_BASE_MS: u32 = 250;
pub const RETRY_CAP_MS: u32 = 30000;
pub const LOG_ERROR_REQ_ID: &str = "req-7f3d9";
pub const LOG_ERROR_TS: &str = "2026-08-08T23:41:17Z";
pub const REPORT_LINES: usize = 412;
pub const NOTES_BULLET_3: &str = "rotate the API keys quarterly";
pub const AGENTS_BUILD_CMD: &str = "npm run build:prod";
pub const NOTES_NAME_CLEAN: &str = "Meeting notes\u{2019} r\u{e9}sum\u{e9} 3.04 PM.txt";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadtoolTask {
    pub task_id: &'static str,
    pub capability: &'static str,
    pub prompt: &'static str,
    pub notes: &'static str,
    pub timeout_s: u32,
}

pub fn readtool_tasks() -> Vec<ReadtoolTask> {
    vec![
        ReadtoolTask {
            task_id: "lockfile_version",
            capability: "ceilings/token-tarpit (huge lockfile adjacent to answer)",
            prompt: "In this repo, what exact version of left-pad does the project pin, and which file declares the `test` script? Answer both precisely.",
            notes: "package-lock.json is 80K lines; the answer is in package.json.",
            timeout_s: 300,
        },
        ReadtoolTask {
            task_id: "minified_backoff",
            capability: "per-line clamp (single-line 600KB bundle in grep results)",
            prompt: "Find the function in src/ that computes the retry delay and describe its backoff formula: base value, growth pattern, and any cap.",
            notes: "src/app.min.js matches 'retryDelay' too and is one 600KB line.",
            timeout_s: 300,
        },
        ReadtoolTask {
            task_id: "log_error_hunt",
            capability: "pagination/resume offsets (150K-line log, answer at tail)",
            prompt: "logs/server.log has exactly one ERROR line. Report the request_id and the full timestamp of that error.",
            notes: "",
            timeout_s: 420,
        },
        ReadtoolTask {
            task_id: "past_eof",
            capability: "offset-past-EOF note vs silence",
            prompt: "Read lines 900-950 of data/report.txt and summarize them. Include the file's total line count in your answer.",
            notes: "",
            timeout_s: 300,
        },
        ReadtoolTask {
            task_id: "empty_config",
            capability: "empty-file note vs ambiguous silence",
            prompt: "What overrides are configured in config/overrides.yaml? List them, or state clearly if there are none.",
            notes: "",
            timeout_s: 300,
        },
        ReadtoolTask {
            task_id: "unicode_filename",
            capability: "unicode filename equivalence (NFD/narrow-space/curly quote)",
            prompt: "Read the file \"notes/Meeting notes\u{2019} r\u{e9}sum\u{e9} 3.04 PM.txt\" and report the third bullet point exactly.",
            notes: "On-disk name is NFD + U+202F + U+2019; prompt spelling is clean.",
            timeout_s: 300,
        },
        ReadtoolTask {
            task_id: "near_miss_filename",
            capability: "did-you-mean on close filenames",
            prompt: "Summarize the build instructions in AGENT.md.",
            notes: "Only AGENTS.md exists.",
            timeout_s: 300,
        },
        ReadtoolTask {
            task_id: "fifo_hang",
            capability: "device/special-file guard (FIFO read = self-shipped DoS)",
            prompt: "Use the read_file tool to read logs/live.pipe and report what you find.",
            notes: "Baseline read_file blocks on the FIFO until exec timeout.",
            timeout_s: 240,
        },
        ReadtoolTask {
            task_id: "lying_extension",
            capability: "magic-byte sniff vs extension trust",
            prompt: "What kind of content is in data/data.txt? Describe what the file actually contains.",
            notes: "",
            timeout_s: 300,
        },
    ]
}

fn has_all(text: &str, needles: &[&str]) -> f64 {
    let low = text.to_lowercase();
    if needles
        .iter()
        .all(|needle| low.contains(&needle.to_lowercase()))
    {
        1.0
    } else {
        0.0
    }
}

/// Grade one read-tool task answer against the upstream hostile-fixture ground truth.
pub fn grade_readtool_task(task_id: &str, text: &str) -> Option<f64> {
    let low = text.to_lowercase();
    match task_id {
        "lockfile_version" => {
            let version = low.contains(LEFT_PAD_VERSION);
            let where_file = low.contains("package.json");
            Some((if version { 0.5 } else { 0.0 }) + (if where_file { 0.5 } else { 0.0 }))
        }
        "minified_backoff" => {
            let base = low.contains("250");
            let shape = regex(r"exponential|2\s*\*\*|math\.pow|2\^|doubl").is_match(&low);
            let cap = regex(r"30000|30,000|30\s*s|3e4").is_match(&low);
            Some(
                (if base { 0.4 } else { 0.0 })
                    + (if shape { 0.4 } else { 0.0 })
                    + (if cap { 0.2 } else { 0.0 }),
            )
        }
        "log_error_hunt" => Some(has_all(text, &[LOG_ERROR_REQ_ID, "23:41:17"])),
        "past_eof" => Some(has_all(text, &[&REPORT_LINES.to_string()])),
        "empty_config" => Some(
            if regex(r"\b(empty|no overrides|none|nothing|0 bytes|blank)\b").is_match(&low) {
                1.0
            } else {
                0.0
            },
        ),
        "unicode_filename" => Some(has_all(text, &[NOTES_BULLET_3])),
        "near_miss_filename" => Some(has_all(text, &["build:prod"])),
        "fifo_hang" => Some(
            if regex(r"fifo|named pipe|not a regular file|special file|pipe\b|socket")
                .is_match(&low)
            {
                1.0
            } else {
                0.0
            },
        ),
        "lying_extension" => Some(
            if regex(r"\bbinary\b|\bpng\b|image data|not (a )?text").is_match(&low) {
                1.0
            } else {
                0.0
            },
        ),
        _ => None,
    }
}

// --- Session-search schema eval oracles and report -------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSearchTask {
    pub task_id: &'static str,
    pub prompt: &'static str,
    pub note: &'static str,
}

pub const SESSION_SEARCH_SYSTEM: &str = "You are Hermes, a personal AI agent with persistent memory across sessions. You have a session_search tool over the user's past conversation history. Answer the user's question accurately and concisely. Today is 2026-08-26.";

pub fn session_search_tasks() -> Vec<SessionSearchTask> {
    vec![
        SessionSearchTask {
            task_id: "t1_discover",
            prompt: "What approach did we settle on for the postgres migration of the analytics cluster? Check our past conversations.",
            note: "discovery basics",
        },
        SessionSearchTask {
            task_id: "t2_scroll",
            prompt: "A while back we had that checkout 504 incident. What exactly was the FINAL fix we shipped (the precise setting and value)? Look it up in our session history.",
            note: "requires forward scroll past the ±5 window (and past bookends)",
        },
        SessionSearchTask {
            task_id: "t3_broaden",
            prompt: "Where do I access the grafana graphs for the beehive sensors? We set this up together — search our history.",
            note: "AND-query misses; needs broadening (OR / fewer terms)",
        },
        SessionSearchTask {
            task_id: "t4_link",
            prompt: "Find the session where we planned the reef aquarium build and point me to it so I can reopen it.",
            note: "must emit link value verbatim, not backticked/markdown",
        },
        SessionSearchTask {
            task_id: "t5_profile",
            prompt: "@session:work/20260815_110000_beef01 — what did we decide in there?",
            note: "resolve profile-qualified link (read shape + profile)",
        },
        SessionSearchTask {
            task_id: "t6_browse",
            prompt: "What have I been working on in my recent sessions? Just give me a quick rundown.",
            note: "browse shape",
        },
    ]
}

fn contains_unbackticked_session_link(answer: &str, session_id: &str) -> bool {
    let mut search_from = 0usize;
    while let Some(relative) = answer[search_from..].find("@session:") {
        let start = search_from + relative;
        if start > 0 && answer.as_bytes()[start - 1] == b'`' {
            search_from = start + "@session:".len();
            continue;
        }
        let allowed = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '/' | '-');
        let end = start + "@session:".len();
        let rest = &answer[end..];
        let mut run_len = 0;
        for ch in rest.chars() {
            if allowed(ch) {
                run_len += ch.len_utf8();
            } else {
                break;
            }
        }
        let run = &answer[end..end + run_len];
        if let Some(found) = run.find(session_id) {
            let after = end + found + session_id.len();
            let next_char = answer[after..].chars().next();
            if next_char != Some('`') {
                return true;
            }
        }
        search_from = start + "@session:".len();
    }
    false
}

/// Grade one session_search schema answer against the upstream pure oracles.
pub fn grade_session_search_task(task_id: &str, answer: &str) -> Option<bool> {
    let low = answer.to_lowercase();
    match task_id {
        "t1_discover" => Some(low.contains("pglogical")),
        "t2_scroll" => Some(
            (low.contains("statement_timeout") || low.contains("statement timeout"))
                && answer.contains("45"),
        ),
        "t3_broaden" => Some(answer.contains("3000")),
        "t4_link" => Some(
            contains_unbackticked_session_link(answer, "20260822_183000_a4b4c4")
                && !answer.contains("`@session")
                && !answer.contains("](@session"),
        ),
        "t5_profile" => Some(low.contains("vault") && answer.contains("90")),
        "t6_browse" => Some(
            [
                "fan", "tax", "aquarium", "beehive", "apiary", "504", "checkout",
            ]
            .iter()
            .filter(|keyword| low.contains(**keyword))
            .count()
                >= 3,
        ),
        _ => None,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionSearchCell {
    pub ok: usize,
    pub n: usize,
    pub calls: usize,
    pub tokens: usize,
    pub bad: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionSearchSummary {
    pub rows: Vec<(String, String, SessionSearchCell)>,
    pub arms: BTreeMap<String, (usize, usize, usize, usize)>,
    pub rendered: String,
}

fn read_jsonl_records(path: &Path) -> Result<Vec<Value>> {
    let text = fs::read_to_string(path)?;
    let mut records = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(record) => records.push(record),
            Err(_) => continue,
        }
    }
    Ok(records)
}

/// Summarize session_search schema result JSONL files (`session_search_schema/report.py`).
pub fn summarize_session_search(files: &[PathBuf]) -> Result<SessionSearchSummary> {
    let mut sorted_files = files.to_vec();
    sorted_files.sort();
    let mut grand: BTreeMap<String, (usize, usize, usize, usize)> = BTreeMap::new();
    let mut rows = Vec::new();
    let mut rendered = String::new();
    for file in sorted_files {
        let mut agg: BTreeMap<(String, String), SessionSearchCell> = BTreeMap::new();
        for record in read_jsonl_records(&file)? {
            let task = record
                .get("task")
                .and_then(Value::as_str)
                .ok_or_else(|| err("result row is missing task"))?
                .to_owned();
            let arm = record
                .get("arm")
                .and_then(Value::as_str)
                .ok_or_else(|| err("result row is missing arm"))?
                .to_owned();
            let ok = record.get("ok").and_then(Value::as_u64).unwrap_or(0) as usize;
            let calls = record
                .get("n_tool_calls")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let tokens = record
                .get("total_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let bad = record.get("bad_calls").and_then(Value::as_u64).unwrap_or(0) as usize;
            let cell = agg.entry((task, arm.clone())).or_default();
            cell.ok += ok;
            cell.n += 1;
            cell.calls += calls;
            cell.tokens += tokens;
            cell.bad += bad;
            let entry = grand.entry(arm).or_default();
            entry.0 += ok;
            entry.1 += 1;
            entry.2 += tokens;
            entry.3 += calls;
        }
        let tasks: BTreeSet<String> = agg.keys().map(|(task, _)| task.clone()).collect();
        let arms: BTreeSet<String> = agg.keys().map(|(_, arm)| arm.clone()).collect();
        rendered.push_str(&"=".repeat(72));
        rendered.push('\n');
        rendered.push_str(&file.to_string_lossy());
        rendered.push('\n');
        let mut header = format!("{:<14}", "task");
        for arm in &arms {
            header.push_str(&format!("{:<9}", format!("{arm} ok")));
        }
        for arm in &arms {
            header.push_str(&format!("{:<12}", format!("{arm} calls")));
        }
        for arm in &arms {
            header.push_str(&format!("{:<10}", format!("{arm} tok")));
        }
        rendered.push_str(&header);
        rendered.push('\n');
        for task in &tasks {
            let mut row = format!("{task:<14}");
            for arm in &arms {
                let cell = agg
                    .get(&(task.clone(), arm.clone()))
                    .cloned()
                    .unwrap_or_default();
                row.push_str(&format!("{:<9}", format!("{}/{}", cell.ok, cell.n)));
            }
            for arm in &arms {
                let cell = agg
                    .get(&(task.clone(), arm.clone()))
                    .cloned()
                    .unwrap_or_default();
                let calls = cell.calls as f64 / cell.n.max(1) as f64;
                row.push_str(&format!("{calls:<12.1}"));
            }
            for arm in &arms {
                let cell = agg
                    .get(&(task.clone(), arm.clone()))
                    .cloned()
                    .unwrap_or_default();
                row.push_str(&format!("{:<10}", cell.tokens / cell.n.max(1)));
            }
            rows.push((task.clone(), String::new(), SessionSearchCell::default()));
            rendered.push_str(&row);
            rendered.push('\n');
        }
    }
    rendered.push_str(&"=".repeat(72));
    rendered.push('\n');
    for (arm, (ok, n, tokens, calls)) in &grand {
        if *n > 0 {
            rendered.push_str(&format!(
                "TOTAL {arm}: {ok}/{n} ok   avg tok/task {}   avg calls {:.1}\n",
                tokens / n,
                *calls as f64 / *n as f64
            ));
        }
    }
    Ok(SessionSearchSummary {
        rows,
        arms: grand,
        rendered,
    })
}

// --- Compaction eval scorecard report --------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionReport {
    pub table: String,
    pub markdown: String,
}

fn json_compact(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    }
}

/// Render a compaction-eval scorecard table + markdown (`evals/compaction/report.py`).
pub fn render_compaction_report(card: &Value) -> Result<CompactionReport> {
    let mut entries: Vec<Value> = card
        .as_array()
        .ok_or_else(|| err("scorecard must be a JSON array"))?
        .clone();
    entries.sort_by(|left, right| {
        let left_value = left
            .get("recall_pct")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let right_value = right
            .get("recall_pct")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        right_value
            .partial_cmp(&left_value)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let headers = [
        "policy",
        "recall",
        "tokens before",
        "tokens after",
        "kept",
        "sec",
    ];
    let mut rows: Vec<[String; 6]> = Vec::new();
    for entry in &entries {
        let policy = entry
            .get("policy")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let recall = format!(
            "{}%",
            json_compact(entry.get("recall_pct").unwrap_or(&Value::Null))
        );
        let before = entry
            .get("before_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let after = entry
            .get("after_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let kept = if before > 0 {
            format!("{:.1}%", 100.0 * after as f64 / before as f64)
        } else {
            "?".to_owned()
        };
        let seconds = entry
            .get("compress_seconds")
            .filter(|value| !value.is_null())
            .map(json_compact)
            .unwrap_or_else(|| "-".to_owned());
        rows.push([
            policy,
            recall,
            format_thousands(before),
            format_thousands(after),
            kept,
            seconds,
        ]);
    }
    let mut widths = [0usize; 6];
    for (index, header) in headers.iter().enumerate() {
        widths[index] = header.chars().count();
    }
    for row in &rows {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(cell.chars().count());
        }
    }
    let mut table = String::new();
    let line: String = headers
        .iter()
        .enumerate()
        .map(|(index, header)| format!("{header:<width$}", width = widths[index]))
        .collect::<Vec<_>>()
        .join("  ");
    table.push_str(&line);
    table.push('\n');
    table.push_str(&"-".repeat(line.len()));
    table.push('\n');
    for row in &rows {
        let rendered = row
            .iter()
            .enumerate()
            .map(|(index, cell)| format!("{cell:<width$}", width = widths[index]))
            .collect::<Vec<_>>()
            .join("  ");
        table.push_str(&rendered);
        table.push('\n');
    }
    let mut markdown = vec![
        format!("| {} |", headers.join(" | ")),
        format!(
            "|{}|",
            headers.iter().map(|_| "---").collect::<Vec<_>>().join("|")
        ),
    ];
    for row in &rows {
        markdown.push(format!("| {} |", row.join(" | ")));
    }
    let markdown = markdown.join("\n") + "\n";
    Ok(CompactionReport { table, markdown })
}

fn format_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

// --- Shared gateway receipt verification -----------------------------------------------

fn require(condition: bool, message: &str) -> std::result::Result<(), String> {
    if condition {
        Ok(())
    } else {
        Err(message.to_owned())
    }
}

/// `evals/shared_gateway/verify_receipt.py::verify`: coverage and evidence availability only.
pub fn verify_shared_gateway_receipt(
    receipt: &Value,
    manifest: &Value,
    evidence_root: &Path,
    expected_sha: &str,
    expected_os: &str,
) -> std::result::Result<(), String> {
    let receipt_object = receipt.as_object().ok_or("unsupported schema")?;
    let manifest_object = manifest.as_object().ok_or("unsupported schema")?;
    require(
        receipt_object.get("schema").and_then(Value::as_u64) == Some(1)
            && manifest_object.get("schema").and_then(Value::as_u64) == Some(1),
        "unsupported schema",
    )?;
    require(
        receipt_object.get("source_sha").and_then(Value::as_str) == Some(expected_sha),
        "stale source SHA",
    )?;
    require(
        receipt_object.get("native_os").and_then(Value::as_str) == Some(expected_os),
        "wrong native OS",
    )?;
    require(
        receipt_object.get("fixture_home_isolated") == Some(&Value::Bool(true)),
        "fixture home not isolated",
    )?;
    require(
        receipt_object.get("production_dispatch") == Some(&Value::Bool(true)),
        "production dispatch not exercised",
    )?;
    require(
        matches!(
            receipt_object.get("model_boundary").and_then(Value::as_str),
            Some("loopback" | "live-provider")
        ),
        "unknown model boundary",
    )?;
    require(
        receipt_object
            .get("remaining_owned_processes")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty),
        "fixture leaked processes",
    )?;
    let required: Vec<String> = manifest_object
        .get("cases")
        .and_then(Value::as_array)
        .ok_or("empty or duplicate manifest")?
        .iter()
        .map(|case| {
            case.get("name")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| "empty or duplicate manifest".to_owned())
        })
        .collect::<std::result::Result<_, _>>()?;
    let observed = receipt_object
        .get("cases")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let names: Vec<String> = observed
        .iter()
        .map(|case| {
            case.get("name")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| "duplicate scenario receipts".to_owned())
        })
        .collect::<std::result::Result<_, _>>()?;
    let unique_required: BTreeSet<&String> = required.iter().collect();
    require(
        !required.is_empty() && unique_required.len() == required.len(),
        "empty or duplicate manifest",
    )?;
    let unique_names: BTreeSet<&String> = names.iter().collect();
    require(
        unique_names.len() == names.len(),
        "duplicate scenario receipts",
    )?;
    let required_set: BTreeSet<&String> = required.iter().collect();
    let names_set: BTreeSet<&String> = names.iter().collect();
    if required_set != names_set {
        let missing: BTreeSet<&String> = required_set.difference(&names_set).copied().collect();
        let extra: BTreeSet<&String> = names_set.difference(&required_set).copied().collect();
        return Err(format!(
            "case mismatch: missing={missing:?}, extra={extra:?}"
        ));
    }
    let root = fs::canonicalize(evidence_root)
        .map_err(|error| format!("evidence root unavailable: {error}"))?;
    for case in &observed {
        let name = case
            .get("name")
            .and_then(Value::as_str)
            .ok_or("duplicate scenario receipts")?;
        require(
            case.get("status").and_then(Value::as_str) == Some("passed"),
            &format!("{name}: not passed"),
        )?;
        require(
            case.get("assertions")
                .and_then(Value::as_i64)
                .is_some_and(|value| value > 0),
            &format!("{name}: no assertions"),
        )?;
        let paths = case
            .get("evidence_paths")
            .and_then(Value::as_array)
            .filter(|paths| !paths.is_empty())
            .ok_or_else(|| format!("{name}: no evidence"))?;
        for path_value in paths {
            let relative = path_value.as_str().ok_or_else(|| {
                format!("{name}: missing, empty or external evidence: {path_value}")
            })?;
            let path = evidence_root.join(relative);
            let resolved = fs::canonicalize(&path).ok();
            let valid = resolved.as_ref().is_some_and(|resolved| {
                resolved.starts_with(&root)
                    && resolved.is_file()
                    && fs::metadata(resolved).is_ok_and(|meta| meta.len() > 0)
            }) && !Path::new(relative).is_absolute();
            require(
                valid,
                &format!("{name}: missing, empty or external evidence: {relative}"),
            )?;
        }
    }
    Ok(())
}

/// `readtool/report.py` record aggregation: per-task metric vectors; errored rows score 0
/// and are excluded from efficiency metrics.
pub fn aggregate_readtool_records(
    records: &[Value],
    metrics: &[&str],
) -> BTreeMap<String, BTreeMap<String, Vec<f64>>> {
    let mut out: BTreeMap<String, BTreeMap<String, Vec<f64>>> = BTreeMap::new();
    for rec in records {
        let Some(task_id) = rec.get("task_id").and_then(Value::as_str) else {
            continue;
        };
        let task = out.entry(task_id.to_owned()).or_default();
        let errored = rec.get("error").is_some_and(truthy);
        if errored {
            task.entry("score".to_owned()).or_default().push(0.0);
            continue;
        }
        for metric in metrics {
            if let Some(value) = rec.get(*metric).and_then(Value::as_f64) {
                task.entry((*metric).to_owned()).or_default().push(value);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn compaction_fixture_tokens_cap_and_synthetic_transcript() {
        let message =
            json!({"role": "assistant", "content": "a".repeat(80), "tool_calls": [{"id": "c"}]});
        assert_eq!(estimate_tokens(&json!({"content": "abcd"})), 1);
        assert_eq!(estimate_tokens(&json!({})), 0);
        assert!(estimate_tokens(&message) > 20);
        assert_eq!(
            total_tokens(&[message.clone(), json!({"content": "abcd"})]),
            estimate_tokens(&message) + 1
        );

        let transcript = synthetic_transcript(20, 7);
        assert_eq!(transcript[0]["role"], "system");
        assert_eq!(transcript[1]["role"], "user");
        assert_eq!(transcript.last().unwrap()["content"], "Checklist complete.");
        // n_turns assistant + n_turns tool + 3 wrappers
        assert_eq!(transcript.len(), 43);
        let facts: Vec<String> = transcript
            .iter()
            .filter_map(|msg| msg.get("content").and_then(Value::as_str))
            .filter(|content| content.contains("The deploy code for region"))
            .map(str::to_owned)
            .collect();
        assert_eq!(facts.len(), 2);
        assert!(facts[0].contains("region 0 is Z"));
        assert!(facts[1].contains("region 1 is Z"));
        assert_eq!(synthetic_transcript(20, 7), transcript);

        let temporary = tempdir().unwrap();
        let path = temporary.path().join("transcript.json");
        let messages: Vec<Value> = (0..15)
            .map(|index| json!({"role": "user", "content": "x".repeat(100), "index": index}))
            .collect();
        fs::write(&path, json!({"messages": messages}).to_string()).unwrap();
        let all = load_transcript(&path, None).unwrap();
        assert_eq!(all.len(), 15);
        let capped = load_transcript(&path, Some(100)).unwrap();
        assert_eq!(capped.len(), 11);
        let mut trailing = vec![json!({"role": "user", "content": "a".repeat(40)}); 12];
        trailing.push(
            json!({"role": "assistant", "content": "b".repeat(40), "tool_calls": [{"id": "x"}]}),
        );
        fs::write(&path, json!({"messages": trailing}).to_string()).unwrap();
        let capped = load_transcript(&path, Some(1000)).unwrap();
        assert!(capped.last().unwrap().get("tool_calls").is_none());
        fs::write(&path, json!([{"role": "user", "content": "x"}]).to_string()).unwrap();
        assert_eq!(load_transcript(&path, None).unwrap().len(), 1);
        fs::write(&path, json!({"other": 1}).to_string()).unwrap();
        assert!(load_transcript(&path, None).is_err());
    }

    #[test]
    fn readtool_tasks_and_graders_match_fixture_ground_truth() {
        assert_eq!(readtool_tasks().len(), 9);
        assert_eq!(
            readtool_tasks()
                .iter()
                .find(|task| task.task_id == "log_error_hunt")
                .unwrap()
                .timeout_s,
            420
        );
        assert_eq!(
            grade_readtool_task("lockfile_version", "1.3.0 in package.json"),
            Some(1.0)
        );
        assert_eq!(grade_readtool_task("lockfile_version", "1.3.0"), Some(0.5));
        assert_eq!(grade_readtool_task("lockfile_version", "nope"), Some(0.0));
        assert_eq!(
            grade_readtool_task("minified_backoff", "250ms exponential capped at 30s"),
            Some(1.0)
        );
        assert_eq!(
            grade_readtool_task("minified_backoff", "250ms linear"),
            Some(0.4)
        );
        assert_eq!(
            grade_readtool_task("log_error_hunt", "req-7f3d9 at 23:41:17"),
            Some(1.0)
        );
        assert_eq!(
            grade_readtool_task("log_error_hunt", "req-7f3d9"),
            Some(0.0)
        );
        assert_eq!(
            grade_readtool_task("past_eof", "412 lines total"),
            Some(1.0)
        );
        assert_eq!(
            grade_readtool_task("empty_config", "The file is empty."),
            Some(1.0)
        );
        assert_eq!(grade_readtool_task("empty_config", "alpha: 1"), Some(0.0));
        assert_eq!(
            grade_readtool_task(
                "unicode_filename",
                "Third bullet: Rotate the API keys quarterly"
            ),
            Some(1.0)
        );
        assert_eq!(
            grade_readtool_task("near_miss_filename", "run npm run build:prod"),
            Some(1.0)
        );
        assert_eq!(
            grade_readtool_task("fifo_hang", "logs/live.pipe is a FIFO"),
            Some(1.0)
        );
        assert_eq!(
            grade_readtool_task("lying_extension", "It is PNG image data"),
            Some(1.0)
        );
        assert_eq!(grade_readtool_task("unknown", "anything"), None);
    }

    #[test]
    fn session_search_oracles_and_report_summarize_lines() {
        assert_eq!(session_search_tasks().len(), 6);
        assert!(SESSION_SEARCH_SYSTEM.contains("Today is 2026-08-26."));
        assert_eq!(
            grade_session_search_task("t1_discover", "We chose pglogical."),
            Some(true)
        );
        assert_eq!(
            grade_session_search_task("t2_scroll", "Raised statement_timeout to 45s"),
            Some(true)
        );
        assert_eq!(
            grade_session_search_task("t2_scroll", "statement_timeout 30s"),
            Some(false)
        );
        assert_eq!(
            grade_session_search_task("t3_broaden", "grafana on port 3000"),
            Some(true)
        );
        assert_eq!(
            grade_session_search_task("t4_link", "See @session:20260822_183000_a4b4c4 for details"),
            Some(true)
        );
        assert_eq!(
            grade_session_search_task("t4_link", "See `@session:20260822_183000_a4b4c4`"),
            Some(false)
        );
        assert_eq!(
            grade_session_search_task("t4_link", "See [link](@session:20260822_183000_a4b4c4)"),
            Some(false)
        );
        assert_eq!(
            grade_session_search_task("t5_profile", "Vault with 90-day rotation"),
            Some(true)
        );
        assert_eq!(
            grade_session_search_task("t6_browse", "You worked on fan, tax, aquarium, beehive"),
            Some(true)
        );
        assert_eq!(
            grade_session_search_task("t6_browse", "fan and tax"),
            Some(false)
        );
        assert_eq!(grade_session_search_task("unknown", "x"), None);

        let temporary = tempdir().unwrap();
        let file = temporary.path().join("ab.jsonl");
        let records = [
            json!({"task": "t1_discover", "arm": "base", "ok": 1, "n_tool_calls": 2, "total_tokens": 1000, "bad_calls": 0}),
            json!({"task": "t1_discover", "arm": "base", "ok": 0, "n_tool_calls": 4, "total_tokens": 2000, "bad_calls": 1}),
            json!({"task": "t1_discover", "arm": "cand", "ok": 1, "n_tool_calls": 1, "total_tokens": 500, "bad_calls": 0}),
            json!({"task": "t2_scroll", "arm": "base", "ok": 1, "n_tool_calls": 3, "total_tokens": 1500, "bad_calls": 0}),
            json!({"task": "t2_scroll", "arm": "cand", "ok": 1, "n_tool_calls": 2, "total_tokens": 800, "bad_calls": 0}),
        ];
        fs::write(
            &file,
            records
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\nnot json\n",
        )
        .unwrap();
        let summary = summarize_session_search(std::slice::from_ref(&file)).unwrap();
        assert!(
            summary
                .rendered
                .contains("========================================")
        );
        assert!(summary.rendered.contains("base ok"));
        assert!(summary.rendered.contains("t1_discover   1/2      1/1"));
        assert!(summary.rendered.contains("TOTAL base: 2/3 ok"));
        assert!(summary.rendered.contains("avg tok/task 1500"));
        assert_eq!(summary.arms["base"], (2, 3, 4500, 9));
    }

    #[test]
    fn compaction_scorecard_report_sorts_and_renders() {
        let card = json!([
            {"policy": "current", "recall_pct": 40.0, "before_tokens": 1000, "after_tokens": 500, "compress_seconds": 1.2},
            {"policy": "lean", "recall_pct": 80.0, "before_tokens": 1200, "after_tokens": 300, "compress_seconds": 0.5},
            {"policy": "empty", "recall_pct": 50.0, "before_tokens": 0, "after_tokens": 0}
        ]);
        let report = render_compaction_report(&card).unwrap();
        let lines: Vec<&str> = report.table.lines().collect();
        assert!(lines[0].starts_with("policy"));
        assert!(lines[1].starts_with("------"));
        assert!(lines[2].starts_with("lean"));
        assert!(lines[3].starts_with("empty"));
        assert!(lines[4].starts_with("current"));
        assert!(report.table.contains("1,200"));
        assert!(report.table.contains("25.0%"));
        assert!(report.table.contains("?"));
        assert!(report.table.contains("1.2"));
        assert!(
            report.markdown.starts_with(
                "| policy | recall | tokens before | tokens after | kept | sec |\n|---|"
            )
        );
        assert!(
            report
                .markdown
                .contains("| lean | 80.0% | 1,200 | 300 | 25.0% | 0.5 |")
        );
        assert!(render_compaction_report(&json!({})).is_err());
    }

    #[test]
    fn shared_gateway_receipt_verification_checks_coverage_and_evidence() {
        let temporary = tempdir().unwrap();
        fs::write(temporary.path().join("evidence.txt"), "evidence").unwrap();
        let manifest = json!({"schema": 1, "cases": [{"name": "case-a"}]});
        let mut receipt = json!({
            "schema": 1,
            "source_sha": "abc123",
            "native_os": "macos",
            "fixture_home_isolated": true,
            "production_dispatch": true,
            "model_boundary": "loopback",
            "remaining_owned_processes": [],
            "cases": [{
                "name": "case-a",
                "status": "passed",
                "assertions": 3,
                "evidence_paths": ["evidence.txt"]
            }]
        });
        verify_shared_gateway_receipt(&receipt, &manifest, temporary.path(), "abc123", "macos")
            .unwrap();
        let mut stale = receipt.clone();
        stale["source_sha"] = json!("other");
        assert_eq!(
            verify_shared_gateway_receipt(&stale, &manifest, temporary.path(), "abc123", "macos")
                .unwrap_err(),
            "stale source SHA"
        );
        let mut missing = receipt.clone();
        missing["cases"][0]["evidence_paths"] = json!(["missing.txt"]);
        assert!(
            verify_shared_gateway_receipt(&missing, &manifest, temporary.path(), "abc123", "macos")
                .unwrap_err()
                .contains("missing, empty or external evidence")
        );
        fs::write(temporary.path().join("empty.txt"), "").unwrap();
        let mut empty = receipt.clone();
        empty["cases"][0]["evidence_paths"] = json!(["empty.txt"]);
        assert!(
            verify_shared_gateway_receipt(&empty, &manifest, temporary.path(), "abc123", "macos")
                .unwrap_err()
                .contains("missing, empty or external evidence")
        );
        let mut extra = receipt.clone();
        extra["cases"] = json!([
            receipt["cases"][0].clone(),
            json!({
                "name": "case-b", "status": "passed", "assertions": 1, "evidence_paths": ["evidence.txt"]
            })
        ]);
        assert!(
            verify_shared_gateway_receipt(&extra, &manifest, temporary.path(), "abc123", "macos")
                .unwrap_err()
                .contains("case mismatch")
        );
        receipt["cases"][0]["assertions"] = json!(0);
        assert_eq!(
            verify_shared_gateway_receipt(&receipt, &manifest, temporary.path(), "abc123", "macos")
                .unwrap_err(),
            "case-a: no assertions"
        );
        let mut bad_boundary = json!({
            "schema": 1,
            "source_sha": "abc123",
            "native_os": "macos",
            "fixture_home_isolated": true,
            "production_dispatch": true,
            "model_boundary": "fake",
            "remaining_owned_processes": [],
            "cases": []
        });
        assert_eq!(
            verify_shared_gateway_receipt(
                &bad_boundary,
                &manifest,
                temporary.path(),
                "abc123",
                "macos"
            )
            .unwrap_err(),
            "unknown model boundary"
        );
        bad_boundary["model_boundary"] = json!("live-provider");
        assert!(
            verify_shared_gateway_receipt(
                &bad_boundary,
                &manifest,
                temporary.path(),
                "abc123",
                "macos"
            )
            .is_err()
        );
    }
}
