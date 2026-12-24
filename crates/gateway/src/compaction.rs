use hermes_config::model::ModelConfig;
use hermes_runtime::compaction::{CompactionPolicy, TailMode};

/// Build the runtime policy from `compression.*` and `model.context_length`.
pub fn policy(config: &ModelConfig) -> CompactionPolicy {
    let defaults = CompactionPolicy::default();
    let compression = &config.compression;
    CompactionPolicy {
        enabled: compression.enabled.unwrap_or(true),
        threshold_percent: compression.threshold.unwrap_or(defaults.threshold_percent),
        threshold_tokens_cap: compression.threshold_tokens,
        protect_first_n: compression
            .protect_first_n
            .unwrap_or(defaults.protect_first_n),
        protect_last_n: compression
            .protect_last_n
            .unwrap_or(defaults.protect_last_n),
        abort_on_summary_failure: compression.abort_on_summary_failure.unwrap_or(false),
        context_length: config.context_length.unwrap_or(defaults.context_length),
        max_tokens: config.max_tokens,
        tail_mode: TailMode::parse(compression.tail_mode.as_deref().unwrap_or("lean")),
        summary_target_ratio: compression
            .target_ratio
            .unwrap_or(defaults.summary_target_ratio),
        min_tail_user_messages: compression
            .min_tail_user_messages
            .unwrap_or(defaults.min_tail_user_messages),
        model_thresholds: compression.model_thresholds.clone(),
        model: config.model.clone(),
        provider: config.provider.clone(),
        micro_compact: compression.micro_compact.unwrap_or(false),
        micro_compact_every_n_turns: compression.micro_compact_every_n_turns.unwrap_or(1),
        micro_compact_defrag_threshold_tokens: compression
            .micro_compact_defrag_threshold_tokens
            .unwrap_or(defaults.micro_compact_defrag_threshold_tokens),
        codex_responses_native: compression.codex_responses_native.unwrap_or(false),
        codex_responses_compact_threshold: compression.codex_responses_compact_threshold,
        checkpoint_required: compression.checkpoint_required.unwrap_or(false),
        today: chrono::Local::now().format("%Y-%m-%d").to_string(),
        ..defaults
    }
}
