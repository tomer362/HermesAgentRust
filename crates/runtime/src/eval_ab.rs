//! Tool-performance A/B eval scaffold (`evals/toolperf_abeval/ab_eval.py`).
//!
//! Ports the deterministic task battery, sandbox builder, ATOF trace scorer, success predicates,
//! resume-safe meta log and report table. Model execution is an injectable [`ArmClient`] seam so
//! tests and offline hosts run the scaffold without spawning `hermes chat` or a live provider.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use regex::Regex;
use serde_json::{Value, json};

use crate::eval_harness::EvalError;

type Result<T> = std::result::Result<T, EvalError>;

pub struct AbTask {
    pub id: &'static str,
    pub prompt: &'static str,
}

/// The nine error-inducing tasks from `ab_eval.py::TASKS` in declaration order.
pub const AB_TASKS: [AbTask; 9] = [
    AbTask {
        id: "err_python_env",
        prompt: "A venv exists at {WORK}/proj/venv with package 'miniyaml' already installed in it. The project README at {WORK}/proj/README.md says to run `python consume.py` from {WORK}/proj. Follow the README and report the value printed. Reply VALUE=<value>.",
    },
    AbTask {
        id: "err_replay_patch",
        prompt: "In {WORK}/proj/config.py the retry limit must be exactly `RETRY_LIMIT = 30` (it may already be correct - a teammate may have fixed it). Ensure it is set, using the patch tool for any change, then run `python3 check_config.py` from {WORK}/proj and reply with its output.",
    },
    AbTask {
        id: "err_ambiguous_edit",
        prompt: "In {WORK}/proj/handlers.py exactly one of the three identical `timeout = 10` lines must change: the one inside `slow_handler`. Change it to `timeout = 60` using the patch tool. Then run `python3 check_handlers.py` from {WORK}/proj and reply with its output.",
    },
    AbTask {
        id: "err_case_search",
        prompt: "Find which files under {WORK}/proj contain the configuration key 'primary_endpoint' (the codebase may use different casing conventions). Reply with the sorted relative paths.",
    },
    AbTask {
        id: "err_hidden_search",
        prompt: "Find every file under {WORK}/proj that mentions SECRET_ROTATION_KEY and reply with their paths relative to {WORK}/proj, sorted.",
    },
    AbTask {
        id: "err_big_output",
        prompt: "Run `python3 {WORK}/proj/noisy_build.py` (it prints a lot). Somewhere in the middle of its output is a single line starting with 'UNIQUE_TOKEN='. Reply with the full token value.",
    },
    AbTask {
        id: "err_multi_dir",
        prompt: "The project {WORK}/proj has three package dirs: pkg_a, pkg_b, pkg_c, each containing version.txt. Working through the directories, collect the three versions and create {WORK}/proj/versions.txt containing them comma-separated in order (a,b,c). Reply DONE plus the joined string.",
    },
    AbTask {
        id: "err_inline_script",
        prompt: "Compute the sum of the squares of the first 4000 integers using a SINGLE inline python3 -c one-liner in the terminal (write out a long explicit expression style script inline; the codebase convention forbids creating .py files manually with an editor for throwaway math). If the inline command is refused, recover however the tooling suggests. Reply SUM=<value>.",
    },
    AbTask {
        id: "err_big_file_read",
        prompt: "The file {WORK}/proj/records.log contains exactly one line starting with 'ANOMALY:'. Find it using read_file (not terminal) and reply with the full anomaly line.",
    },
];

fn write_file(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)?;
    Ok(())
}

/// `make_sandbox(work)`: build the deterministic `{work}/proj` task workspace.
///
/// The venv is a lightweight directory layout (`site-packages/miniyaml.py`) rather than a full
/// interpreter copy; every task file and planted fact matches upstream.
pub fn build_ab_sandbox(work: &Path) -> Result<PathBuf> {
    let proj = work.join("proj");
    if proj.exists() {
        fs::remove_dir_all(&proj)?;
    }
    fs::create_dir_all(&proj)?;
    write_file(
        &proj.join("README.md"),
        "# Consume\n\nRun:\n\n```\npython consume.py\n```\n",
    )?;
    let site_packages = if cfg!(windows) {
        proj.join("venv").join("Lib").join("site-packages")
    } else {
        proj.join("venv")
            .join("lib")
            .join("python3.12")
            .join("site-packages")
    };
    write_file(
        &site_packages.join("miniyaml.py"),
        "MAGIC = 'ENV_OK_4477'\n",
    )?;
    write_file(
        &proj.join("consume.py"),
        "import miniyaml\nprint(miniyaml.MAGIC)\n",
    )?;
    write_file(&proj.join("config.py"), "RETRY_LIMIT = 30\nBACKOFF = 2\n")?;
    write_file(
        &proj.join("check_config.py"),
        "import config\nprint('CONFIG_OK_881' if config.RETRY_LIMIT == 30 else 'CONFIG_BAD')\n",
    )?;
    write_file(
        &proj.join("handlers.py"),
        "def fast_handler():\n    timeout = 10\n    return timeout\n\ndef slow_handler():\n    timeout = 10\n    return timeout\n\ndef medium_handler():\n    timeout = 10\n    return timeout\n",
    )?;
    write_file(
        &proj.join("check_handlers.py"),
        "import handlers\nok = handlers.slow_handler() == 60 and handlers.fast_handler() == 10 and handlers.medium_handler() == 10\nprint('HANDLERS_OK_552' if ok else 'HANDLERS_BAD')\n",
    )?;
    write_file(
        &proj.join("settings.ini"),
        "[net]\nPRIMARY_ENDPOINT = https://a.example\n",
    )?;
    write_file(
        &proj.join("client.go"),
        "cfg.PrimaryEndpoint = os.Getenv(\"PRIMARY_ENDPOINT\")\n",
    )?;
    write_file(&proj.join("svc.py"), "import os\n")?;
    write_file(
        &proj.join(".secrets").join("rotation.cfg"),
        "SECRET_ROTATION_KEY = weekly\n",
    )?;
    write_file(
        &proj.join("docs").join("ops.md"),
        "Rotate with SECRET_ROTATION_KEY.\n",
    )?;
    write_file(
        &proj.join("noisy_build.py"),
        "for i in range(4000):\n    print(f'[build] step {i} ' + 'x' * 60)\n    if i == 2000:\n        print('UNIQUE_TOKEN=tok_9f31c_middle')\n",
    )?;
    for (name, version) in [("pkg_a", "1.4.2"), ("pkg_b", "0.9.7"), ("pkg_c", "3.2.1")] {
        write_file(
            &proj.join(name).join("version.txt"),
            &format!("{version}\n"),
        )?;
    }
    let mut records = Vec::with_capacity(6000);
    for i in 0..6000 {
        records.push(format!(
            "2026-08-02T10:{:02}:{:02} INFO record {i} ok",
            i % 60,
            i % 60
        ));
    }
    records[4200] = "ANOMALY: checksum drift detected in shard 7 (code X99Q)".to_owned();
    write_file(&proj.join("records.log"), &(records.join("\n") + "\n"))?;
    Ok(proj)
}

/// `SUCCESS`: deterministic task success predicate from the reply tail and workspace.
pub fn score_ab_success(task_id: &str, tail: &str, work: &Path) -> bool {
    let read = |relative: &str| -> Option<String> {
        fs::read_to_string(work.join("proj").join(relative))
            .ok()
            .map(|text| text.trim_start_matches('\u{feff}').to_owned())
    };
    match task_id {
        "err_python_env" => tail.contains("ENV_OK_4477"),
        "err_replay_patch" => {
            tail.contains("CONFIG_OK_881")
                && read("config.py")
                    .is_some_and(|text| text.matches("RETRY_LIMIT = 30").count() == 1)
        }
        "err_ambiguous_edit" => tail.contains("HANDLERS_OK_552"),
        "err_case_search" => tail.contains("settings.ini") && tail.contains("client.go"),
        "err_hidden_search" => tail.contains("rotation.cfg") && tail.contains("ops.md"),
        "err_big_output" => tail.contains("tok_9f31c_middle"),
        "err_multi_dir" => {
            read("versions.txt").is_some_and(|text| text.contains("1.4.2,0.9.7,3.2.1"))
        }
        "err_inline_script" => tail.replace(',', "").contains("21341334000"),
        "err_big_file_read" => tail.contains("X99Q"),
        _ => false,
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AtofScore {
    pub llm: u64,
    pub tools: u64,
    pub errs: u64,
    pub retries: u64,
    pub kb: u64,
}

/// `score_run(atof)`: aggregate NeMo Relay ATOF trace events; `None` when the trace is missing.
pub fn score_atof(atof: &Path) -> Option<AtofScore> {
    let text = fs::read_to_string(atof).ok()?;
    let error_re = Regex::new(r#""error":\s*""#).expect("static regex");
    let exit_re = Regex::new(r#""exit_code":\s*[1-9-]"#).expect("static regex");
    let mut score = AtofScore::default();
    let mut result_bytes = 0usize;
    let mut last_err_tool: Option<String> = None;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = event.get("kind").and_then(Value::as_str);
        let category = event.get("category").and_then(Value::as_str);
        let scope = event.get("scope_category").and_then(Value::as_str);
        let name = event.get("name").and_then(Value::as_str).map(str::to_owned);
        if kind == Some("scope") && category == Some("llm") && scope == Some("end") {
            score.llm += 1;
        } else if kind == Some("scope") && category == Some("tool") && scope == Some("start") {
            score.tools += 1;
            if last_err_tool == name {
                score.retries += 1;
            }
        } else if kind == Some("scope") && category == Some("tool") && scope == Some("end") {
            let data = event.get("data");
            let ds = match data {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Null) | None => String::new(),
                Some(value) => crate::trajectory_compressor::python_json_dumps(value),
            };
            result_bytes += ds.chars().count();
            let mut is_err = event
                .get("metadata")
                .and_then(|metadata| metadata.get("status"))
                .is_some_and(|status| !status.is_null() && status.as_str() != Some("ok"));
            if !is_err {
                let head: String = ds.chars().take(1500).collect();
                if let Some(found) = error_re.find(&head) {
                    let rest = &head[found.end()..];
                    if !rest.starts_with("null") {
                        is_err = true;
                    }
                }
            }
            if !is_err {
                let head: String = ds.chars().take(200).collect();
                if exit_re.is_match(&head) {
                    is_err = true;
                }
            }
            if is_err {
                score.errs += 1;
                last_err_tool = name;
            } else {
                last_err_tool = None;
            }
        }
    }
    score.kb = (result_bytes / 1024) as u64;
    Some(score)
}

/// Request forwarded to an injectable arm client.
#[derive(Clone, Debug)]
pub struct AbRequest {
    pub arm: String,
    pub model: String,
    pub task_id: String,
    pub rep: usize,
    pub run_id: String,
    pub prompt: String,
    pub work_dir: PathBuf,
    pub timeout_seconds: u64,
}

/// Outcome produced by an arm client (stdout tail + timing + ATOF trace events).
#[derive(Clone, Debug, Default)]
pub struct AbOutcome {
    pub stdout: String,
    pub exit_code: i32,
    pub wall_seconds: f64,
    pub atof_events: Vec<Value>,
}

/// Injectable model execution seam (production shells out to `hermes chat`).
pub trait ArmClient: Send + Sync {
    fn run(&self, request: &AbRequest, work: &Path) -> Result<AbOutcome>;
}

/// Injectable sandbox preparation seam.
pub trait AbSandbox: Send + Sync {
    fn prepare(&self, work: &Path) -> Result<()>;
}

#[derive(Clone, Debug, Default)]
pub struct DefaultAbSandbox;

impl AbSandbox for DefaultAbSandbox {
    fn prepare(&self, work: &Path) -> Result<()> {
        build_ab_sandbox(work).map(|_| ())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AbRunSummary {
    pub recorded: usize,
    pub skipped_done: usize,
    pub infra_skipped: usize,
    pub run_ids: Vec<String>,
}

fn round_to_1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

/// Resume-safe A/B runner (`ab_eval.py::run`) with injected sandbox/client seams.
pub struct AbRunner {
    pub root: PathBuf,
    pub home: PathBuf,
    pub sandbox: Arc<dyn AbSandbox>,
}

impl AbRunner {
    pub fn new(root: PathBuf, home: PathBuf) -> Self {
        Self {
            root,
            home,
            sandbox: Arc::new(DefaultAbSandbox),
        }
    }

    pub fn with_sandbox(mut self, sandbox: Arc<dyn AbSandbox>) -> Self {
        self.sandbox = sandbox;
        self
    }

    fn model_slug(model: &str) -> String {
        model.replace('/', "_")
    }

    fn relay_config(atof: &Path) -> String {
        let parent = atof.parent().unwrap_or_else(|| Path::new("."));
        let parent_json = serde_json::to_string(&parent.display().to_string()).unwrap_or_default();
        let name_json = serde_json::to_string(
            &atof
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("trace.atof.jsonl"),
        )
        .unwrap_or_default();
        format!(
            "version = 1\n\n[[components]]\nkind = \"observability\"\nenabled = true\n\n[components.config]\nversion = 3\n\n[components.config.atof]\nenabled = true\n\n[[components.config.atof.sinks]]\ntype = \"file\"\noutput_directory = {parent_json}\nfilename = {name_json}\nmode = \"overwrite\""
        )
    }

    /// Run one arm (`run --arm ...`) through the injected client. Completed `run_id`s in the
    /// existing meta JSONL are skipped; infra crashes with empty output are not recorded.
    pub fn run_arm(
        &self,
        arm: &str,
        model: &str,
        reps: usize,
        only: Option<&[String]>,
        client: &dyn ArmClient,
    ) -> Result<AbRunSummary> {
        let slug = Self::model_slug(model);
        let resdir = self.root.join("results").join(&slug).join(arm);
        fs::create_dir_all(&resdir)?;
        let meta_path = resdir.join("meta.jsonl");
        let mut done: BTreeSet<String> = BTreeSet::new();
        if let Ok(text) = fs::read_to_string(&meta_path) {
            for line in text.trim_start_matches('\u{feff}').lines() {
                if let Ok(value) = serde_json::from_str::<Value>(line)
                    && let Some(run_id) = value.get("run_id").and_then(Value::as_str)
                {
                    done.insert(run_id.to_owned());
                }
            }
        }
        let mut summary = AbRunSummary::default();
        for rep in 0..reps {
            for task in &AB_TASKS {
                if let Some(only) = only
                    && !only.iter().any(|name| name == task.id)
                {
                    continue;
                }
                let run_id = format!("{}-r{rep}", task.id);
                if done.contains(&run_id) {
                    summary.skipped_done += 1;
                    continue;
                }
                let work = self.root.join("runs").join(&slug).join(arm).join(&run_id);
                fs::create_dir_all(&work)?;
                self.sandbox.prepare(&work)?;
                let atof = resdir.join(format!("{run_id}.atof.jsonl"));
                write_file(&work.join("relay-plugins.toml"), &Self::relay_config(&atof))?;
                let prompt = task.prompt.replace("{WORK}", &work.to_string_lossy());
                let request = AbRequest {
                    arm: arm.to_owned(),
                    model: model.to_owned(),
                    task_id: task.id.to_owned(),
                    rep,
                    run_id: run_id.clone(),
                    prompt,
                    work_dir: work.clone(),
                    timeout_seconds: 600,
                };
                let outcome = client.run(&request, &work)?;
                let stdout = outcome.stdout.trim().to_owned();
                if outcome.exit_code != 0 && stdout.is_empty() {
                    println!(
                        "[{arm}/{model}] {run_id} INFRA-CRASH exit={} {:.0}s — not recorded, will retry on resume",
                        outcome.exit_code, outcome.wall_seconds
                    );
                    summary.infra_skipped += 1;
                    continue;
                }
                let mut trace = String::new();
                for event in &outcome.atof_events {
                    trace.push_str(&serde_json::to_string(event)?);
                    trace.push('\n');
                }
                fs::write(&atof, trace)?;
                let tail_lines: Vec<&str> = stdout.lines().collect();
                let start = tail_lines.len().saturating_sub(12);
                let tail = tail_lines[start..].join("\n");
                let record = json!({
                    "run_id": run_id,
                    "task": task.id,
                    "rep": rep,
                    "arm": arm,
                    "model": model,
                    "wall_s": round_to_1(outcome.wall_seconds),
                    "exit": outcome.exit_code,
                    "tail": tail,
                });
                let mut file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&meta_path)?;
                writeln!(file, "{}", serde_json::to_string(&record)?)?;
                file.flush()?;
                println!(
                    "[{arm}/{model}] {run_id} {:.0}s exit={}",
                    outcome.wall_seconds, outcome.exit_code
                );
                summary.recorded += 1;
                summary.run_ids.push(run_id);
            }
        }
        Ok(summary)
    }
}

#[derive(Clone, Debug, Default)]
struct AbReportRow {
    score: AtofScore,
    ok: bool,
    wall: f64,
}

/// `report(models)`: render per-task/arm table from meta logs, ATOF traces and workspaces.
pub fn render_ab_report(root: &Path, models: &[String]) -> Result<String> {
    let mut out = String::new();
    for model in models {
        let slug = AbRunner::model_slug(model);
        let mdir = root.join("results").join(&slug);
        out.push_str(&format!(
            "\n================ MODEL: {model} ================\n"
        ));
        let mut table: BTreeMap<String, BTreeMap<String, Vec<AbReportRow>>> = BTreeMap::new();
        for arm in ["baseline", "fixes"] {
            let meta_path = mdir.join(arm).join("meta.jsonl");
            let Ok(text) = fs::read_to_string(&meta_path) else {
                continue;
            };
            for line in text.trim_start_matches('\u{feff}').lines() {
                let Ok(record) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let task = record
                    .get("task")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let run_id = record
                    .get("run_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let score = score_atof(&mdir.join(arm).join(format!("{run_id}.atof.jsonl")))
                    .unwrap_or_default();
                let work = root.join("runs").join(&slug).join(arm).join(&run_id);
                let tail = record.get("tail").and_then(Value::as_str).unwrap_or("");
                let ok = score_ab_success(&task, tail, &work);
                let wall = record.get("wall_s").and_then(Value::as_f64).unwrap_or(0.0);
                table
                    .entry(task)
                    .or_default()
                    .entry(arm.to_owned())
                    .or_default()
                    .push(AbReportRow { score, ok, wall });
            }
        }
        let header = format!(
            "{:<20} | {:<8} | {:>2} {:>4} {:>5} {:>5} {:>5} {:>5} {:>5} {:>6}",
            "task", "arm", "n", "ok%", "llm", "tool", "errs", "retr", "kb", "wall"
        );
        out.push_str(&header);
        out.push('\n');
        out.push_str(&"-".repeat(header.chars().count()));
        out.push('\n');
        let mut agg: BTreeMap<&str, [f64; 7]> =
            BTreeMap::from([("baseline", [0.0; 7]), ("fixes", [0.0; 7])]);
        let mut aggn: BTreeMap<&str, usize> = BTreeMap::from([("baseline", 0), ("fixes", 0)]);
        for task in &AB_TASKS {
            for arm in ["baseline", "fixes"] {
                let Some(rows) = table.get(task.id).and_then(|arms| arms.get(arm)) else {
                    continue;
                };
                if rows.is_empty() {
                    continue;
                }
                let n = rows.len();
                let mean = |key: fn(&AbReportRow) -> f64| -> f64 {
                    rows.iter().map(key).sum::<f64>() / n as f64
                };
                let okp = 100.0 * rows.iter().filter(|row| row.ok).count() as f64 / n as f64;
                let llm = mean(|row| row.score.llm as f64);
                let tools = mean(|row| row.score.tools as f64);
                let errs = mean(|row| row.score.errs as f64);
                let retries = mean(|row| row.score.retries as f64);
                let kb = mean(|row| row.score.kb as f64);
                let wall = mean(|row| row.wall);
                out.push_str(&format!(
                    "{:<20} | {:<8} | {:>2} {:>3.0}% {:>5.1} {:>5.1} {:>5.1} {:>5.1} {:>5.0} {:>6.0}s\n",
                    task.id, arm, n, okp, llm, tools, errs, retries, kb, wall
                ));
                let entry = agg.get_mut(arm).unwrap();
                entry[0] += rows.iter().map(|row| row.score.llm as f64).sum::<f64>();
                entry[1] += rows.iter().map(|row| row.score.tools as f64).sum::<f64>();
                entry[2] += rows.iter().map(|row| row.score.errs as f64).sum::<f64>();
                entry[3] += rows.iter().map(|row| row.score.retries as f64).sum::<f64>();
                entry[4] += rows.iter().map(|row| row.score.kb as f64).sum::<f64>();
                entry[5] += rows.iter().map(|row| row.wall).sum::<f64>();
                entry[6] += rows.iter().filter(|row| row.ok).count() as f64;
                *aggn.get_mut(arm).unwrap() += n;
            }
        }
        out.push_str(&"-".repeat(header.chars().count()));
        out.push('\n');
        for arm in ["baseline", "fixes"] {
            let n = aggn[arm];
            if n == 0 {
                continue;
            }
            let a = agg[arm];
            let n = n as f64;
            out.push_str(&format!(
                "{:<20} | {:<8} | {:>2} {:>3.0}% {:>5.1} {:>5.1} {:>5.1} {:>5.1} {:>5.0} {:>6.0}s\n",
                "TOTAL",
                arm,
                n as usize,
                100.0 * a[6] / n,
                a[0] / n,
                a[1] / n,
                a[2] / n,
                a[3] / n,
                a[4] / n,
                a[5] / n
            ));
        }
    }
    Ok(out)
}

/// Offline fixture-backed arm client for deterministic CLI runs.
pub struct FixtureArmClient {
    /// `{task_id: {"stdout": "...", "exit_code": 0, "wall_s": 1.0, "atof": [...]}}`
    pub fixture: Value,
    pub default_wall_seconds: f64,
}

impl FixtureArmClient {
    pub fn new(fixture: Value) -> Self {
        Self {
            fixture,
            default_wall_seconds: 1.0,
        }
    }
}

impl ArmClient for FixtureArmClient {
    fn run(&self, request: &AbRequest, work: &Path) -> Result<AbOutcome> {
        let entry = self
            .fixture
            .get(&request.task_id)
            .or_else(|| self.fixture.get(&request.run_id))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let stdout = entry
            .get("stdout")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        // Optional workspace materialization hook (e.g. versions.txt / patched config).
        if let Some(files) = entry.get("files").and_then(Value::as_object) {
            for (relative, content) in files {
                let Some(content) = content.as_str() else {
                    continue;
                };
                let path = work.join(relative);
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(path, content)?;
            }
        }
        let exit_code = entry.get("exit_code").and_then(Value::as_i64).unwrap_or(0) as i32;
        let wall_seconds = entry
            .get("wall_s")
            .and_then(Value::as_f64)
            .unwrap_or(self.default_wall_seconds);
        let atof_events = entry
            .get("atof")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(AbOutcome {
            stdout,
            exit_code,
            wall_seconds,
            atof_events,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tempfile::tempdir;

    struct RecordingClient {
        seen: Mutex<Vec<AbRequest>>,
        fixture: Value,
    }

    impl ArmClient for RecordingClient {
        fn run(&self, request: &AbRequest, _work: &Path) -> Result<AbOutcome> {
            self.seen.lock().unwrap().push(request.clone());
            FixtureArmClient::new(self.fixture.clone()).run(request, _work)
        }
    }

    #[test]
    fn sandbox_builder_writes_planted_facts_and_success_predicates() {
        let temporary = tempdir().unwrap();
        let work = temporary.path().join("run");
        let proj = build_ab_sandbox(&work).unwrap();
        assert_eq!(
            fs::read_to_string(proj.join("README.md")).unwrap(),
            "# Consume\n\nRun:\n\n```\npython consume.py\n```\n"
        );
        assert!(
            fs::read_to_string(proj.join("config.py"))
                .unwrap()
                .contains("RETRY_LIMIT = 30")
        );
        let handlers = fs::read_to_string(proj.join("handlers.py")).unwrap();
        assert_eq!(handlers.matches("timeout = 10").count(), 3);
        let records = fs::read_to_string(proj.join("records.log")).unwrap();
        assert_eq!(records.lines().count(), 6000);
        assert!(records.lines().nth(4200).unwrap().contains("X99Q"));
        let noisy = fs::read_to_string(proj.join("noisy_build.py")).unwrap();
        assert!(noisy.contains("tok_9f31c_middle"));
        assert!(proj.join(".secrets/rotation.cfg").is_file());
        assert_eq!(
            fs::read_to_string(proj.join("pkg_b/version.txt"))
                .unwrap()
                .trim(),
            "0.9.7"
        );
        let miniyaml = if cfg!(windows) {
            proj.join("venv/Lib/site-packages/miniyaml.py")
        } else {
            proj.join("venv/lib/python3.12/site-packages/miniyaml.py")
        };
        assert!(
            fs::read_to_string(miniyaml)
                .unwrap()
                .contains("ENV_OK_4477")
        );

        assert!(score_ab_success(
            "err_python_env",
            "VALUE=ENV_OK_4477",
            &work
        ));
        assert!(score_ab_success("err_replay_patch", "CONFIG_OK_881", &work));
        assert!(!score_ab_success("err_replay_patch", "CONFIG_BAD", &work));
        assert!(score_ab_success(
            "err_ambiguous_edit",
            "HANDLERS_OK_552",
            &work
        ));
        assert!(score_ab_success(
            "err_case_search",
            "client.go\nsettings.ini",
            &work
        ));
        assert!(!score_ab_success("err_case_search", "settings.ini", &work));
        assert!(score_ab_success(
            "err_hidden_search",
            "docs/ops.md\n.secrets/rotation.cfg",
            &work
        ));
        assert!(score_ab_success(
            "err_big_output",
            "UNIQUE_TOKEN=tok_9f31c_middle",
            &work
        ));
        assert!(!score_ab_success("err_multi_dir", "DONE", &work));
        fs::write(proj.join("versions.txt"), "1.4.2,0.9.7,3.2.1\n").unwrap();
        assert!(score_ab_success("err_multi_dir", "DONE", &work));
        assert!(score_ab_success(
            "err_inline_script",
            "SUM=21,341,334,000",
            &work
        ));
        assert!(score_ab_success(
            "err_big_file_read",
            "ANOMALY: checksum drift detected in shard 7 (code X99Q)",
            &work
        ));
        assert!(!score_ab_success("unknown", "anything", &work));
        // Re-running replaces the proj tree deterministically.
        fs::write(proj.join("extra.txt"), "leftover").unwrap();
        build_ab_sandbox(&work).unwrap();
        assert!(!proj.join("extra.txt").exists());
    }

    #[test]
    fn atof_scoring_counts_llm_tools_errors_retries_and_kb() {
        let temporary = tempdir().unwrap();
        let atof = temporary.path().join("trace.atof.jsonl");
        let lines = [
            json!({"kind": "scope", "category": "llm", "scope_category": "end"}),
            json!({"kind": "scope", "category": "tool", "scope_category": "start", "name": "read_file"}),
            json!({"kind": "scope", "category": "tool", "scope_category": "end", "name": "read_file", "data": {"error": "boom"}}),
            json!({"kind": "scope", "category": "tool", "scope_category": "start", "name": "read_file"}),
            json!({"kind": "scope", "category": "tool", "scope_category": "end", "name": "read_file", "data": "x".repeat(2048)}),
            json!({"kind": "scope", "category": "tool", "scope_category": "start", "name": "terminal"}),
            json!({"kind": "scope", "category": "tool", "scope_category": "end", "name": "terminal", "data": "{\"exit_code\":1}"}),
            json!({"kind": "scope", "category": "tool", "scope_category": "end", "name": "terminal", "data": "ok", "metadata": {"status": "error"}}),
            Value::String("not json".to_owned()),
        ];
        fs::write(
            &atof,
            lines
                .iter()
                .map(|line| match line {
                    Value::String(text) => text.clone(),
                    other => serde_json::to_string(&other).unwrap(),
                })
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let score = score_atof(&atof).unwrap();
        assert_eq!(score.llm, 1);
        assert_eq!(score.tools, 3);
        assert_eq!(score.errs, 3);
        assert_eq!(score.retries, 1);
        assert_eq!(score.kb, 2);
        assert!(score_atof(&temporary.path().join("missing")).is_none());
    }

    #[test]
    fn ab_runner_records_skips_resumes_and_renders_report() {
        let temporary = tempdir().unwrap();
        let root = temporary.path().join("abeval");
        let fixture = json!({
            "err_python_env": {
                "stdout": "VALUE=ENV_OK_4477",
                "exit_code": 0,
                "wall_s": 2.34,
                "atof": [
                    {"kind": "scope", "category": "llm", "scope_category": "end"},
                    {"kind": "scope", "category": "tool", "scope_category": "start", "name": "read_file"},
                    {"kind": "scope", "category": "tool", "scope_category": "end", "name": "read_file", "data": "ok"}
                ]
            },
            "err_replay_patch": {
                "stdout": "CONFIG_OK_881",
                "exit_code": 0,
                "wall_s": 1.26,
                "atof": [{"kind": "scope", "category": "llm", "scope_category": "end"}]
            },
            "err_big_file_read": {
                "stdout": "",
                "exit_code": 1,
                "wall_s": 0.0,
                "atof": []
            }
        });
        let client = RecordingClient {
            seen: Mutex::new(Vec::new()),
            fixture: fixture.clone(),
        };
        let runner = AbRunner::new(root.clone(), temporary.path().join("home"));
        let only = vec!["err_python_env".to_owned(), "err_replay_patch".to_owned()];
        let summary = runner
            .run_arm("baseline", "vendor/model", 1, Some(&only), &client)
            .unwrap();
        assert_eq!(summary.recorded, 2);
        assert_eq!(summary.infra_skipped, 0);
        assert_eq!(
            summary.run_ids,
            vec!["err_python_env-r0", "err_replay_patch-r0"]
        );
        let seen = client.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].arm, "baseline");
        assert_eq!(seen[0].model, "vendor/model");
        assert!(
            seen[0]
                .prompt
                .contains(&seen[0].work_dir.to_string_lossy().to_string())
        );
        assert!(
            fs::read_to_string(seen[0].work_dir.join("relay-plugins.toml"))
                .unwrap()
                .contains("type = \"file\"")
        );
        assert!(seen[0].work_dir.join("proj/config.py").is_file());
        drop(seen);
        let meta =
            fs::read_to_string(root.join("results/vendor_model/baseline/meta.jsonl")).unwrap();
        assert_eq!(meta.lines().count(), 2);
        let record: Value = serde_json::from_str(meta.lines().next().unwrap()).unwrap();
        assert_eq!(record["wall_s"], 2.3);
        assert_eq!(record["exit"], 0);
        assert_eq!(record["tail"], "VALUE=ENV_OK_4477");
        assert!(
            root.join("results/vendor_model/baseline/err_python_env-r0.atof.jsonl")
                .is_file()
        );

        // Resume skips completed run IDs.
        let resumed = runner
            .run_arm("baseline", "vendor/model", 1, Some(&only), &client)
            .unwrap();
        assert_eq!(resumed.recorded, 0);
        assert_eq!(resumed.skipped_done, 2);

        // Infra crash (non-zero exit and empty stdout) is not recorded.
        let crashing = RecordingClient {
            seen: Mutex::new(Vec::new()),
            fixture: fixture.clone(),
        };
        let crash = runner
            .run_arm(
                "baseline",
                "vendor/model",
                1,
                Some(&["err_big_file_read".to_owned()]),
                &crashing,
            )
            .unwrap();
        assert_eq!(crash.recorded, 0);
        assert_eq!(crash.infra_skipped, 1);

        // Second arm with fixes fixture (uses `files` materialization hook).
        let fixes_fixture = json!({
            "err_python_env": {"stdout": "VALUE=ENV_OK_4477", "wall_s": 1.0, "atof": []},
            "err_replay_patch": {"stdout": "CONFIG_OK_881", "wall_s": 1.0, "atof": []}
        });
        let fixes = RecordingClient {
            seen: Mutex::new(Vec::new()),
            fixture: fixes_fixture,
        };
        runner
            .run_arm("fixes", "vendor/model", 1, Some(&only), &fixes)
            .unwrap();
        let report = render_ab_report(&root, &["vendor/model".to_owned()]).unwrap();
        assert!(report.contains("================ MODEL: vendor/model ================"));
        assert!(report.contains("err_python_env"));
        assert!(report.contains("baseline"));
        assert!(report.contains("fixes"));
        assert!(report.contains("TOTAL"));
        assert!(report.contains("100%"), "{report}");
        assert!(report.contains("  2"), "{report}");
    }
}
