//! `hermes eval ...` CLI surfaces for deterministic eval/batch/trajectory tooling.
//!
//! Rust extension command group wrapping the parity modules in `hermes-runtime`
//! (`trajectory_compressor`, `batch_runner`, `eval_harness`) and `hermes-tools`
//! (`toolset_distributions`). Live model execution/summarization is represented by explicit
//! fixture seams so every surface runs deterministically without credentials.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use hermes_runtime::batch_runner::{
    BatchConfig, BatchRunner, ClosureRedactor, PromptExecution, PromptExecutor, PromptRequest,
    ToolsetSampler,
};
use hermes_runtime::clock::SystemClock;
use hermes_runtime::eval_ab::{AbRunner, FixtureArmClient, render_ab_report};
use hermes_runtime::eval_harness::{
    CompactionReport, grade_readtool_task, grade_session_search_task, render_compaction_report,
    summarize_session_search, verify_shared_gateway_receipt,
};
use hermes_runtime::eval_readtool::{
    CommandFifoCreator, FifoCreator, SkipFifoCreator, build_hostile_workspace_with,
    render_readtool_label_report,
};
use hermes_runtime::trajectory_compressor::{
    AggregateMetrics, ApproxTokenizer, CompressionConfig, Sleeper, Summarizer, SummaryOutput,
    SummaryRequest, TrajectoryCompressor, TrajectoryError, load_jsonl, sample_entries, write_jsonl,
};
use hermes_tools::toolset_distributions;

#[derive(Subcommand)]
pub enum EvalAction {
    /// Compress ShareGPT trajectories into a token budget (upstream trajectory_compressor.py).
    TrajectoryCompress {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long, default_value = "configs/trajectory_compression.yaml")]
        config: PathBuf,
        #[arg(long, alias = "target_max_tokens")]
        target_max_tokens: Option<usize>,
        #[arg(long)]
        tokenizer: Option<String>,
        #[arg(long, alias = "sample_percent")]
        sample_percent: Option<f64>,
        #[arg(long, default_value_t = 42)]
        seed: u64,
        #[arg(long, alias = "dry_run")]
        dry_run: bool,
        /// Deterministic offline summarizer fixture (file contents become every summary reply).
        #[arg(long)]
        summary_fixture: Option<PathBuf>,
    },
    /// Run the batch runner over a JSONL dataset using an offline results fixture.
    BatchRun {
        #[arg(long, alias = "dataset_file")]
        dataset_file: PathBuf,
        #[arg(long, alias = "batch_size")]
        batch_size: Option<usize>,
        #[arg(long, alias = "run_name")]
        run_name: Option<String>,
        #[arg(long, default_value = "default")]
        distribution: String,
        #[arg(long, default_value = "anthropic/claude-sonnet-4.6")]
        model: String,
        #[arg(long, alias = "max_turns", default_value_t = 10)]
        max_turns: usize,
        #[arg(long, alias = "num_workers", default_value_t = 4)]
        num_workers: usize,
        #[arg(long)]
        resume: bool,
        #[arg(long)]
        verbose: bool,
        #[arg(long, alias = "max_samples")]
        max_samples: Option<usize>,
        /// Output directory override (default: data/<run_name> under the current directory).
        #[arg(long)]
        output_dir: Option<PathBuf>,
        /// JSON object/array mapping prompt_index to a PromptExecution result.
        #[arg(long, alias = "results_fixture")]
        results_fixture: PathBuf,
        /// Deterministic toolset-sampling RNG seed (defaults to the process RNG).
        #[arg(long)]
        seed: Option<u64>,
    },
    /// Summarize session_search schema A/B JSONL results.
    SessionSearchReport { files: Vec<PathBuf> },
    /// Render a compaction-eval scorecard (table + scorecard.md).
    CompactionReport { results_dir: PathBuf },
    /// Grade one answer with a deterministic read-tool or session-search oracle.
    Grade {
        #[arg(long, value_parser = ["readtool", "session-search"])]
        suite: String,
        #[arg(long)]
        task: String,
        #[arg(long)]
        answer: Option<String>,
        #[arg(long)]
        answer_file: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Verify shared-gateway receipt coverage and evidence files.
    VerifyGatewayReceipt {
        receipt: PathBuf,
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        expected_sha: String,
        #[arg(long, value_parser = ["linux", "macos", "windows"])]
        expected_os: String,
    },
    /// Render per-model read-tool eval label comparison tables (evals/readtool/report.py).
    ReadtoolReport {
        #[arg(long)]
        results_dir: PathBuf,
        #[arg(long, required = true, num_args = 1..)]
        labels: Vec<String>,
        #[arg(long)]
        model: Option<String>,
    },
    /// Build the deterministic hostile read-tool workspace fixture.
    ReadtoolWorkspace {
        dest: PathBuf,
        /// Skip FIFO creation (cross-platform deterministic fixture output).
        #[arg(long)]
        skip_fifo: bool,
    },
    /// Run one toolperf A/B arm through an offline fixture client.
    AbRun {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        arm: String,
        #[arg(long)]
        model: String,
        #[arg(long, default_value_t = 1)]
        reps: usize,
        /// Comma-separated task ids (default: all nine tasks).
        #[arg(long)]
        only: Option<String>,
        /// JSON object mapping task_id/run_id to {stdout, exit_code, wall_s, atof, files}.
        #[arg(long)]
        fixture: PathBuf,
    },
    /// Render the toolperf A/B report table from a results root.
    AbReport {
        #[arg(long)]
        root: PathBuf,
        #[arg(long, required = true, num_args = 1..)]
        models: Vec<String>,
    },
}

struct FixtureSummarizer {
    content: String,
}

impl Summarizer for FixtureSummarizer {
    fn summarize(&self, _request: &SummaryRequest) -> Result<SummaryOutput, TrajectoryError> {
        Ok(SummaryOutput {
            content: self.content.clone(),
            finish_reason: Some("stop".to_owned()),
        })
    }
}

struct NoSleep;

impl Sleeper for NoSleep {
    fn sleep(&self, _seconds: f64) {}
}

struct FixtureExecutor {
    results: BTreeMap<usize, PromptExecution>,
}

impl PromptExecutor for FixtureExecutor {
    fn execute(&self, request: &PromptRequest<'_>) -> PromptExecution {
        self.results
            .get(&request.prompt_index)
            .cloned()
            .unwrap_or_else(|| {
                PromptExecution::failure(format!(
                    "no results fixture entry for prompt_index {}",
                    request.prompt_index
                ))
            })
    }
}

struct DistributionsSampler {
    rng: Option<std::sync::Mutex<toolset_distributions::SystemRng>>,
}

impl DistributionsSampler {
    fn new(seed: Option<u64>) -> Self {
        Self {
            rng: seed.map(|seed| {
                std::sync::Mutex::new(toolset_distributions::SystemRng::from_seed(seed))
            }),
        }
    }
}

impl ToolsetSampler for DistributionsSampler {
    fn validate_distribution(&self, name: &str) -> bool {
        toolset_distributions::validate_distribution(name)
    }
    fn available_distributions(&self) -> Vec<String> {
        toolset_distributions::list_distributions()
            .iter()
            .map(|distribution| distribution.name.to_owned())
            .collect()
    }
    fn sample(&self, name: &str) -> std::result::Result<Vec<String>, String> {
        match &self.rng {
            Some(rng) => {
                let mut rng = rng
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                toolset_distributions::sample_toolsets_from_distribution_with(name, &mut *rng)
            }
            None => toolset_distributions::sample_toolsets_from_distribution(name),
        }
    }
}

fn load_compression_config(
    path: &Path,
    target_max_tokens: Option<usize>,
    tokenizer: Option<String>,
) -> Result<CompressionConfig> {
    let mut config = if path.exists() {
        println!("📋 Loading config from {}", path.display());
        let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let trimmed = text.trim_start_matches('\u{feff}');
        let document = hermes_config::document::parse_document(trimmed)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        CompressionConfig::from_value(&document).map_err(|error| anyhow::anyhow!("{error}"))?
    } else {
        println!("⚠️  Config not found at {}, using defaults", path.display());
        CompressionConfig::default()
    };
    if let Some(target) = target_max_tokens {
        config.target_max_tokens = target;
    }
    if let Some(tokenizer) = tokenizer {
        config.tokenizer_name = tokenizer;
    }
    Ok(config)
}

fn build_trajectory_compressor(
    config: CompressionConfig,
    summary_fixture: Option<&Path>,
) -> Result<TrajectoryCompressor> {
    let Some(path) = summary_fixture else {
        bail!(
            "trajectory summarization requires a configured provider (live provider clients are not ported); pass --summary-fixture for deterministic offline compression"
        );
    };
    let content = fs::read_to_string(path)
        .with_context(|| format!("read summary fixture {}", path.display()))?;
    Ok(TrajectoryCompressor::new(
        config,
        Arc::new(ApproxTokenizer),
        Arc::new(FixtureSummarizer { content }),
    )
    .with_sleeper(Arc::new(NoSleep)))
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

fn print_compression_summary(aggregate: &AggregateMetrics) {
    let value = aggregate.to_value();
    let summary = &value["summary"];
    let tokens = &value["tokens"];
    let turns = &value["turns"];
    let averages = &value["averages"];
    let summarization = &value["summarization"];
    let processing = &value["processing"];
    let total = summary["total_trajectories"].as_u64().unwrap_or(0);
    let compressed = summary["trajectories_compressed"].as_u64().unwrap_or(0);
    let skipped = summary["trajectories_skipped_under_target"]
        .as_u64()
        .unwrap_or(0);
    let over = summary["trajectories_still_over_limit"]
        .as_u64()
        .unwrap_or(0);
    let failed = summary["trajectories_failed"].as_u64().unwrap_or(0);
    let pct = |n: u64| n as f64 / total.max(1) as f64 * 100.0;
    let duration = processing["duration_seconds"].as_f64().unwrap_or(0.0);
    let time_str = if duration > 60.0 {
        format!("{:.1} minutes", duration / 60.0)
    } else {
        format!("{duration:.1} seconds")
    };
    println!("\n\n╔{}╗", "═".repeat(70));
    println!("║{:^70}║", "TRAJECTORY COMPRESSION REPORT");
    println!("╠{}╣", "═".repeat(70));
    println!("║  {:<64}║", "📁 TRAJECTORIES");
    println!("║{}║", "─".repeat(70));
    println!("║    Total Processed:        {total:>10}  {:<29}║", "");
    println!(
        "║    ├─ Compressed:          {compressed:>10}  ({:>5.1}%)  {:<18}║",
        pct(compressed),
        ""
    );
    println!(
        "║    ├─ Skipped (under limit):{skipped:>9}  ({:>5.1}%)  {:<18}║",
        pct(skipped),
        ""
    );
    println!(
        "║    ├─ Still over limit:    {over:>10}  ({:>5.1}%)  {:<18}║",
        pct(over),
        ""
    );
    println!("║    └─ Failed:              {failed:>10}  {:<32}║", "");
    println!("╠{}╣", "═".repeat(70));
    println!("║  {:<64}║", "🔢 TOKENS");
    println!("║{}║", "─".repeat(70));
    println!(
        "║    Before Compression:     {:>15} tokens {:<21}║",
        format_thousands(tokens["total_before"].as_u64().unwrap_or(0)),
        ""
    );
    println!(
        "║    After Compression:      {:>15} tokens {:<21}║",
        format_thousands(tokens["total_after"].as_u64().unwrap_or(0)),
        ""
    );
    println!(
        "║    Total Saved:            {:>15} tokens {:<21}║",
        format_thousands(tokens["total_saved"].as_u64().unwrap_or(0)),
        ""
    );
    println!(
        "║    Overall Compression:    {:>14.1}%{:<28}║",
        tokens["overall_compression_ratio"].as_f64().unwrap_or(1.0) * 100.0,
        ""
    );
    println!("╠{}╣", "═".repeat(70));
    println!("║  {:<64}║", "💬 CONVERSATION TURNS");
    println!("║{}║", "─".repeat(70));
    println!(
        "║    Before Compression:     {:>15} turns {:<22}║",
        format_thousands(turns["total_before"].as_u64().unwrap_or(0)),
        ""
    );
    println!(
        "║    After Compression:      {:>15} turns {:<22}║",
        format_thousands(turns["total_after"].as_u64().unwrap_or(0)),
        ""
    );
    println!(
        "║    Total Removed:          {:>15} turns {:<22}║",
        format_thousands(turns["total_removed"].as_u64().unwrap_or(0)),
        ""
    );
    println!("╠{}╣", "═".repeat(70));
    println!("║  {:<64}║", "📈 AVERAGES (Compressed Trajectories Only)");
    println!("║{}║", "─".repeat(70));
    if compressed > 0 {
        println!(
            "║    Avg Compression Ratio:  {:>14.1}%{:<28}║",
            averages["avg_compression_ratio"].as_f64().unwrap_or(1.0) * 100.0,
            ""
        );
        println!(
            "║    Avg Tokens Saved:       {:>14}{:<28}║",
            format!(
                "{:.0}",
                averages["avg_tokens_saved_per_compressed"]
                    .as_f64()
                    .unwrap_or(0.0)
            ),
            ""
        );
        println!(
            "║    Avg Turns Removed:      {:>14.1}{:<28}║",
            averages["avg_turns_removed_per_compressed"]
                .as_f64()
                .unwrap_or(0.0),
            ""
        );
    } else {
        println!("║    No trajectories were compressed{:<38}║", "");
    }
    println!("╠{}╣", "═".repeat(70));
    println!("║  {:<64}║", "🤖 SUMMARIZATION API");
    println!("║{}║", "─".repeat(70));
    println!(
        "║    API Calls Made:         {:>15}{:<27}║",
        summarization["total_api_calls"].as_u64().unwrap_or(0),
        ""
    );
    println!(
        "║    Errors:                 {:>15}{:<27}║",
        summarization["total_errors"].as_u64().unwrap_or(0),
        ""
    );
    println!(
        "║    Success Rate:           {:>14.1}%{:<28}║",
        summarization["success_rate"].as_f64().unwrap_or(1.0) * 100.0,
        ""
    );
    println!("╠{}╣", "═".repeat(70));
    println!("║  {:<64}║", "⏱️  PROCESSING TIME");
    println!("║{}║", "─".repeat(70));
    println!("║    Duration:               {time_str:>20}  {:<22}║", "");
    println!(
        "║    Throughput:             {:>15.1} traj/sec{:<18}║",
        total as f64 / duration.max(0.001),
        ""
    );
    let started = processing["start_time"].as_str().unwrap_or("");
    let ended = processing["end_time"].as_str().unwrap_or("");
    println!(
        "║    Started:                {:>20}  {:<22}║",
        started.chars().take(19).collect::<String>(),
        ""
    );
    println!(
        "║    Finished:               {:>20}  {:<22}║",
        ended.chars().take(19).collect::<String>(),
        ""
    );
    println!("╚{}╝", "═".repeat(70));
}

#[allow(clippy::too_many_arguments)]
pub fn trajectory_compress(
    input: PathBuf,
    output: Option<PathBuf>,
    config_path: PathBuf,
    target_max_tokens: Option<usize>,
    tokenizer: Option<String>,
    sample_percent: Option<f64>,
    seed: u64,
    dry_run: bool,
    summary_fixture: Option<PathBuf>,
) -> Result<i32> {
    println!("🗜️  Trajectory Compressor");
    println!("{}", "=".repeat(60));
    let config = load_compression_config(&config_path, target_max_tokens, tokenizer)?;
    if let Some(percent) = sample_percent {
        if !(percent > 0.0 && percent <= 100.0) {
            println!("❌ sample_percent must be between 1 and 100, got {percent}");
            return Ok(0);
        }
        println!("🎲 Will sample {percent}% of trajectories (seed={seed})");
    }
    if !input.exists() {
        println!("❌ Input not found: {}", input.display());
        return Ok(0);
    }
    if input.is_file() {
        println!("📄 Input mode: Single JSONL file");
        let output_path = output.unwrap_or_else(|| {
            input
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(format!(
                    "{}{}.jsonl",
                    input
                        .file_stem()
                        .and_then(|stem| stem.to_str())
                        .unwrap_or("trajectories"),
                    config.output_suffix
                ))
        });
        let mut entries = load_jsonl(&input).map_err(|error| anyhow::anyhow!("{error}"))?;
        let total_entries = entries.len();
        println!(
            "   Loaded {} trajectories from {}",
            format_thousands(total_entries as u64),
            input
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("")
        );
        if let Some(percent) = sample_percent {
            entries = sample_entries(&entries, percent, seed)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            println!(
                "   Sampled {} trajectories ({percent}% of {})",
                format_thousands(entries.len() as u64),
                format_thousands(total_entries as u64)
            );
        }
        if dry_run {
            println!("\n🔍 DRY RUN MODE - analyzing without writing");
            println!(
                "📄 Would process: {} trajectories",
                format_thousands(entries.len() as u64)
            );
            println!("📄 Would output to: {}", output_path.display());
            return Ok(0);
        }
        let temporary = tempfile::tempdir().context("create temp directory")?;
        let temp_input = temporary.path().join("input");
        let temp_output = temporary.path().join("output");
        fs::create_dir_all(&temp_input)?;
        write_jsonl(&temp_input.join("trajectories.jsonl"), &entries)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let mut compressor =
            build_trajectory_compressor(config.clone(), summary_fixture.as_deref())?;
        let aggregate = compressor
            .process_directory(&temp_input, &temp_output)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        if let Some(parent) = output_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        let mut copied = false;
        for entry in fs::read_dir(&temp_output)? {
            let path = entry?.path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") {
                let target = output_path
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(output_path.file_name().unwrap_or_default());
                fs::copy(&path, &target)?;
                copied = true;
            }
        }
        if !copied {
            fs::write(&output_path, "")?;
        }
        let metrics_file = temp_output.join(&config.metrics_output_file);
        if metrics_file.exists() {
            let metrics_output =
                output_path
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(format!(
                        "{}_metrics.json",
                        output_path
                            .file_stem()
                            .and_then(|stem| stem.to_str())
                            .unwrap_or("trajectories")
                    ));
            fs::copy(&metrics_file, &metrics_output)?;
            println!("💾 Metrics saved to {}", metrics_output.display());
        }
        print_compression_summary(&aggregate);
        println!("\n✅ Compression complete!");
        println!("📄 Output: {}", output_path.display());
        return Ok(0);
    }
    println!("📁 Input mode: Directory of JSONL files");
    let output_path = output.unwrap_or_else(|| {
        input
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!(
                "{}{}",
                input
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("trajectories"),
                config.output_suffix
            ))
    });
    let mut jsonl_files: Vec<PathBuf> = fs::read_dir(&input)?
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("jsonl")
        })
        .collect();
    jsonl_files.sort();
    let sampled_aggregate = match sample_percent {
        None => {
            if dry_run {
                println!("\n🔍 DRY RUN MODE - analyzing without writing");
                println!("📁 Would process: {}", input.display());
                println!("📁 Would output to: {}", output_path.display());
                return Ok(0);
            }
            let mut compressor =
                build_trajectory_compressor(config.clone(), summary_fixture.as_deref())?;
            let aggregate = compressor
                .process_directory(&input, &output_path)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            print_compression_summary(&aggregate);
            println!("\n✅ Compression complete!");
            return Ok(0);
        }
        Some(percent) => {
            println!("\n⚠️  Sampling from directory: will sample {percent}% from each file");
            let temporary = tempfile::tempdir().context("create temp directory")?;
            let temp_input = temporary.path().join("input");
            fs::create_dir_all(&temp_input)?;
            let mut total_original = 0usize;
            let mut total_sampled = 0usize;
            for file in &jsonl_files {
                let entries = load_jsonl(file).map_err(|error| anyhow::anyhow!("{error}"))?;
                let sampled = sample_entries(&entries, percent, seed)
                    .map_err(|error| anyhow::anyhow!("{error}"))?;
                total_original += entries.len();
                total_sampled += sampled.len();
                if let Some(name) = file.file_name() {
                    write_jsonl(&temp_input.join(name), &sampled)
                        .map_err(|error| anyhow::anyhow!("{error}"))?;
                }
            }
            println!(
                "   Sampled {} from {} total trajectories",
                format_thousands(total_sampled as u64),
                format_thousands(total_original as u64)
            );
            if dry_run {
                println!("\n🔍 DRY RUN MODE - analyzing without writing");
                println!("📁 Would process: {}", temp_input.display());
                println!("📁 Would output to: {}", output_path.display());
                return Ok(0);
            }
            let mut compressor =
                build_trajectory_compressor(config.clone(), summary_fixture.as_deref())?;
            let aggregate = compressor
                .process_directory(&temp_input, &output_path)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            Some(aggregate)
        }
    };
    if let Some(aggregate) = sampled_aggregate {
        print_compression_summary(&aggregate);
    }
    println!("\n✅ Compression complete!");
    Ok(0)
}

fn load_results_fixture(path: &Path) -> Result<BTreeMap<usize, PromptExecution>> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("read results fixture {}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .with_context(|| format!("parse results fixture {}", path.display()))?;
    let mut results = BTreeMap::new();
    match value {
        serde_json::Value::Object(map) => {
            for (key, item) in map {
                let index: usize = key
                    .parse()
                    .with_context(|| format!("invalid prompt index in fixture: {key}"))?;
                let execution: PromptExecution = serde_json::from_value(item)
                    .with_context(|| format!("invalid fixture result for prompt_index {index}"))?;
                results.insert(index, execution);
            }
        }
        serde_json::Value::Array(rows) => {
            for row in rows {
                let index = row
                    .get("prompt_index")
                    .and_then(serde_json::Value::as_u64)
                    .context("fixture array row is missing prompt_index")?
                    as usize;
                let result = row.get("result").cloned().unwrap_or_else(|| row.clone());
                let execution: PromptExecution = serde_json::from_value(result)
                    .with_context(|| format!("invalid fixture result for prompt_index {index}"))?;
                results.insert(index, execution);
            }
        }
        _ => bail!("results fixture must be a JSON object or array"),
    }
    Ok(results)
}

#[allow(clippy::too_many_arguments)]
pub fn batch_run(
    dataset_file: PathBuf,
    batch_size: Option<usize>,
    run_name: Option<String>,
    distribution: String,
    model: String,
    max_turns: usize,
    num_workers: usize,
    resume: bool,
    verbose: bool,
    max_samples: Option<usize>,
    output_dir: Option<PathBuf>,
    results_fixture: PathBuf,
    seed: Option<u64>,
) -> Result<i32> {
    let Some(batch_size) = batch_size.filter(|size| *size >= 1) else {
        println!("❌ Error: --batch_size must be a positive integer");
        return Ok(1);
    };
    let Some(run_name) = run_name.filter(|name| !name.is_empty()) else {
        println!("❌ Error: --run_name is required");
        return Ok(1);
    };
    if !dataset_file.exists() {
        println!("❌ Error: --dataset_file is required");
        return Ok(1);
    }
    let fixture = match load_results_fixture(&results_fixture) {
        Ok(fixture) => fixture,
        Err(error) => {
            println!("❌ Error loading results fixture: {error:#}");
            return Ok(1);
        }
    };
    let executor: Arc<dyn PromptExecutor> = Arc::new(FixtureExecutor { results: fixture });
    let sampler: Arc<dyn ToolsetSampler> = Arc::new(DistributionsSampler::new(seed));
    let redactor = Arc::new(ClosureRedactor(|value: &serde_json::Value| {
        let mut value = value.clone();
        hermes_tools::session_export::redact_value(&mut value);
        value
    }));
    let all_tools: BTreeSet<String> = hermes_tools::registry::ALL
        .iter()
        .map(|entry| entry.name.to_owned())
        .collect();
    let output_dir = match output_dir {
        Some(dir) => dir,
        None => std::env::current_dir()
            .context("resolve current directory")?
            .join("data")
            .join(&run_name),
    };
    let config = BatchConfig {
        batch_size,
        run_name: run_name.clone(),
        distribution,
        model,
        max_iterations: max_turns,
        num_workers,
        verbose,
        max_samples,
        base_url: None,
        api_key: hermes_runtime::batch_runner::BatchApiKey::None,
        platform: "batch".to_owned(),
        terminal_env: "local".to_owned(),
    };
    let mut runner = match BatchRunner::new(
        &dataset_file,
        output_dir,
        config,
        all_tools,
        executor,
        sampler,
        redactor,
        Arc::new(SystemClock),
    ) {
        Ok(runner) => runner,
        Err(error) => {
            println!("\n❌ Fatal error: {error}");
            return Ok(1);
        }
    };
    match runner.run(resume) {
        Ok(_) => Ok(0),
        Err(error) => {
            println!("\n❌ Fatal error: {error}");
            Ok(1)
        }
    }
}

pub fn session_search_report(files: &[PathBuf]) -> Result<i32> {
    if files.is_empty() {
        bail!("no result files found");
    }
    let summary = summarize_session_search(files).map_err(|error| anyhow::anyhow!("{error}"))?;
    print!("{}", summary.rendered);
    Ok(0)
}

pub fn compaction_report(results_dir: &Path) -> Result<i32> {
    let scorecard_path = results_dir.join("scorecard.json");
    let text = fs::read_to_string(&scorecard_path)
        .with_context(|| format!("read {}", scorecard_path.display()))?;
    let card: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))?;
    let report: CompactionReport =
        render_compaction_report(&card).map_err(|error| anyhow::anyhow!("{error}"))?;
    print!("{}", report.table);
    let markdown_path = results_dir.join("scorecard.md");
    fs::write(&markdown_path, report.markdown)?;
    println!("\nmarkdown -> {}", markdown_path.display());
    Ok(0)
}

pub fn grade(
    suite: &str,
    task: &str,
    answer: Option<String>,
    answer_file: Option<PathBuf>,
    json_output: bool,
) -> Result<i32> {
    let text = match (answer, answer_file) {
        (Some(answer), None) => answer,
        (None, Some(path)) => {
            fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?
        }
        _ => bail!("provide exactly one of --answer or --answer-file"),
    };
    match suite {
        "readtool" => {
            let Some(score) = grade_readtool_task(task, &text) else {
                bail!("unknown readtool task: {task}");
            };
            if json_output {
                println!(
                    "{}",
                    serde_json::json!({"suite": "readtool", "task": task, "score": score})
                );
            } else {
                println!("{score}");
            }
        }
        "session-search" => {
            let Some(passed) = grade_session_search_task(task, &text) else {
                bail!("unknown session-search task: {task}");
            };
            if json_output {
                println!(
                    "{}",
                    serde_json::json!({"suite": "session-search", "task": task, "passed": passed})
                );
            } else {
                println!("{passed}");
            }
        }
        other => bail!("unknown eval suite: {other}"),
    }
    Ok(0)
}

pub fn verify_gateway_receipt(
    receipt_path: &Path,
    manifest_path: &Path,
    expected_sha: &str,
    expected_os: &str,
) -> Result<i32> {
    let read = |path: &Path| -> Result<serde_json::Value> {
        let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        Ok(serde_json::from_str(text.trim_start_matches('\u{feff}'))?)
    };
    let receipt = read(receipt_path)?;
    let manifest = read(manifest_path)?;
    let evidence_root = receipt_path.parent().unwrap_or_else(|| Path::new("."));
    match verify_shared_gateway_receipt(
        &receipt,
        &manifest,
        evidence_root,
        expected_sha,
        expected_os,
    ) {
        Ok(()) => {
            println!(
                "PASS: shared gateway receipt coverage (native topology/trace review still required)"
            );
            Ok(0)
        }
        Err(error) => {
            eprintln!("FAIL: {error}");
            Ok(1)
        }
    }
}

pub fn readtool_report(results_dir: &Path, labels: &[String], model: Option<&str>) -> Result<i32> {
    match render_readtool_label_report(results_dir, labels, model) {
        Ok(text) => {
            print!("{text}");
            Ok(0)
        }
        Err(error) => {
            eprintln!("error: {error}");
            Ok(1)
        }
    }
}

pub fn readtool_workspace(dest: &Path, skip_fifo: bool) -> Result<i32> {
    let fifo: &dyn FifoCreator = if skip_fifo {
        &SkipFifoCreator
    } else {
        &CommandFifoCreator
    };
    match build_hostile_workspace_with(dest, fifo) {
        Ok(root) => {
            println!("{}", root.display());
            Ok(0)
        }
        Err(error) => {
            eprintln!("error: {error}");
            Ok(1)
        }
    }
}

pub fn ab_run(
    root: &Path,
    arm: &str,
    model: &str,
    reps: usize,
    only: Option<&str>,
    fixture_path: &Path,
) -> Result<i32> {
    let text = fs::read_to_string(fixture_path)
        .with_context(|| format!("read fixture {}", fixture_path.display()))?;
    let fixture: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))?;
    let only_names: Option<Vec<String>> = only.map(|names| {
        names
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect()
    });
    let runner = AbRunner::new(root.to_path_buf(), root.join("home"));
    let client = FixtureArmClient::new(fixture);
    match runner.run_arm(arm, model, reps, only_names.as_deref(), &client) {
        Ok(summary) => {
            println!(
                "recorded {} run(s), skipped {} completed, {} infra-crash(es)",
                summary.recorded, summary.skipped_done, summary.infra_skipped
            );
            Ok(0)
        }
        Err(error) => {
            eprintln!("error: {error}");
            Ok(1)
        }
    }
}

pub fn ab_report(root: &Path, models: &[String]) -> Result<i32> {
    match render_ab_report(root, models) {
        Ok(text) => {
            print!("{text}");
            Ok(0)
        }
        Err(error) => {
            eprintln!("error: {error}");
            Ok(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeded_toolset_sampler_is_reproducible_across_instances() {
        let first = DistributionsSampler::new(Some(42));
        let second = DistributionsSampler::new(Some(42));
        assert!(first.validate_distribution("balanced"));
        assert!(!first.validate_distribution("definitely-not-a-distribution"));
        for _ in 0..20 {
            assert_eq!(
                first.sample("terminal_tasks").unwrap(),
                second.sample("terminal_tasks").unwrap()
            );
        }
        // Seeded and unseeded samplers both return valid toolset lists within the distribution.
        let unseeded = DistributionsSampler::new(None);
        let sampled = unseeded.sample("default").unwrap();
        assert!(sampled.contains(&"terminal".to_owned()));
        assert!(sampled.contains(&"web".to_owned()));
    }
}
