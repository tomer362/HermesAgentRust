use std::io::{self, Write};
use std::path::PathBuf;

use anyhow::{Context, Result};
use hermes_contracts::Message;
use hermes_runtime::compaction::{self, CompactionPolicy, TailMode};
use serde_json::json;

pub use hermes_gateway::compaction::policy;

/// Settings accepted by `hermes compaction plan`, mirroring the upstream compressor arguments.
pub struct PlanArgs {
    pub messages: PathBuf,
    pub context_length: u64,
    pub threshold: f64,
    pub threshold_tokens: Option<u64>,
    pub max_tokens: Option<u64>,
    pub protect_first_n: usize,
    pub protect_last_n: usize,
    pub today: String,
    pub wire_api: Option<String>,
    pub wire_model: String,
    pub tail_mode: String,
    pub target_ratio: f64,
    pub min_tail_user_messages: usize,
}

/// Print the trigger decision, kept window and summary request for a stored transcript.
pub fn plan(args: PlanArgs) -> Result<()> {
    let messages: Vec<Message> = serde_json::from_reader(io::BufReader::new(
        std::fs::File::open(&args.messages).context("open messages")?,
    ))
    .context("parse messages")?;
    let policy = CompactionPolicy {
        threshold_percent: args.threshold,
        threshold_tokens_cap: args.threshold_tokens,
        protect_first_n: args.protect_first_n,
        protect_last_n: args.protect_last_n,
        context_length: args.context_length,
        max_tokens: args.max_tokens,
        today: args.today,
        tail_mode: TailMode::parse(&args.tail_mode),
        summary_target_ratio: args.target_ratio,
        min_tail_user_messages: args.min_tail_user_messages,
        ..CompactionPolicy::default()
    };
    let window = compaction::plan_window(&messages, &policy);
    let request = window
        .as_ref()
        .map(|window| compaction::build_summary_request(window, &policy))
        .transpose()
        .map_err(|error| anyhow::anyhow!("summary request: {error:?}"))?;
    let wire_body = match (&args.wire_api, &request) {
        (Some(mode), Some(request)) => Some(hermes_providers::summary_wire_body(
            mode,
            &args.wire_model,
            request,
        )?),
        _ => None,
    };
    let compacted = window.as_ref().map(|window| {
        let summary = compaction::ground_summary_task_snapshot(
            "## Historical Task Snapshot\nNone. This session contains no user-authored turns.\n\n## Goal\nAgent-authored content retained by task snapshot grounding.",
            &window.turns,
            policy.redact,
        );
        let summary =
            compaction::augment_summary(&summary, &window.turns, "", &policy);
        compaction::assemble(&messages, window, &summary)
    });
    let report = json!({
        "wire_body": wire_body,
        "tail_mode": policy.tail_mode.as_str(),
        "threshold_tokens": policy.threshold_tokens(),
        "tail_token_budget": policy.tail_token_budget(),
        "estimated_tokens": compaction::estimate_messages_tokens(&messages),
        "should_compact": policy.should_compact(&messages),
        "window": window.as_ref().map(|window| json!({
            "start": window.start,
            "end": window.end,
            "tail_start": window.tail_start,
            "previous_summary": window.previous_summary,
        })),
        "request": request,
        "compacted": compacted,
    });
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &report)?;
    writeln!(stdout)?;
    Ok(())
}
