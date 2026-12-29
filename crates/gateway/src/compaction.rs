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
        hygiene_hard_message_limit: compression
            .hygiene_hard_message_limit
            .unwrap_or(defaults.hygiene_hard_message_limit),
        hygiene_timeout_seconds: compression
            .hygiene_timeout_seconds
            .unwrap_or(defaults.hygiene_timeout_seconds),
        hygiene_total_ceiling_seconds: compression
            .hygiene_total_ceiling_seconds
            .unwrap_or(defaults.hygiene_total_ceiling_seconds),
        hygiene_failure_cooldown_seconds: compression
            .hygiene_failure_cooldown_seconds
            .unwrap_or(defaults.hygiene_failure_cooldown_seconds),
        hygiene_max_turn_hold_seconds: compression
            .hygiene_max_turn_hold_seconds
            .unwrap_or(defaults.hygiene_max_turn_hold_seconds),
        context_timeout_seconds: compression
            .context_timeout_seconds
            .unwrap_or(defaults.context_timeout_seconds),
        context_total_ceiling_seconds: compression
            .context_total_ceiling_seconds
            .unwrap_or(defaults.context_total_ceiling_seconds),
        today: chrono::Local::now().format("%Y-%m-%d").to_string(),
        ..defaults
    }
}

/// Gateway session-hygiene settings from the selected profile.
pub fn hygiene_settings(
    config: &ModelConfig,
) -> hermes_runtime::compaction::hygiene::HygieneSettings {
    policy(config).hygiene_settings()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_and_hygiene_settings_follow_profile_compression_keys() {
        let config = ModelConfig::parse(
            "model: {context_length: 100000, max_tokens: 2000}\ncompression:\n  tail_mode: legacy\n  target_ratio: 0.3\n  min_tail_user_messages: 2\n  model_thresholds: {gpt-5.6: 0.4}\n  micro_compact: true\n  micro_compact_every_n_turns: 3\n  micro_compact_defrag_threshold_tokens: 900\n  codex_responses_native: true\n  codex_responses_compact_threshold: 50000\n  checkpoint_required: true\n  hygiene_hard_message_limit: 40\n  hygiene_timeout_seconds: 7\n  hygiene_total_ceiling_seconds: 20\n  hygiene_failure_cooldown_seconds: 0\n  hygiene_max_turn_hold_seconds: 3\n  context_timeout_seconds: 0\n  context_total_ceiling_seconds: 90\n",
        )
        .unwrap();
        let policy = policy(&config);
        assert_eq!(policy.tail_mode, TailMode::Legacy);
        assert!((policy.summary_target_ratio - 0.3).abs() < f64::EPSILON);
        assert_eq!(policy.min_tail_user_messages, 2);
        assert_eq!(policy.model_thresholds, vec![("gpt-5.6".to_owned(), 0.4)]);
        assert!(policy.micro_compact);
        assert_eq!(policy.micro_compact_every_n_turns, 3);
        assert_eq!(policy.micro_compact_defrag_threshold_tokens, 900);
        assert!(
            !policy.micro_config().enabled,
            "checkpoint_required disables micro"
        );
        assert!(policy.codex_responses_native);
        assert_eq!(policy.codex_responses_compact_threshold, Some(50_000));
        assert!(policy.checkpoint_required);
        assert_eq!(policy.hygiene_hard_message_limit, 40);
        assert_eq!(policy.hygiene_timeout_seconds, 7.0);
        assert_eq!(policy.hygiene_failure_cooldown_seconds, 0.0);
        assert_eq!(policy.hygiene_max_turn_hold_seconds, 3.0);
        assert_eq!(policy.context_timeout_seconds, 0.0);
        assert_eq!(policy.context_total_ceiling_seconds, 90.0);
        let hygiene = hygiene_settings(&config);
        assert_eq!(hygiene.total_ceiling_seconds, 20.0);
        assert_eq!(hygiene.hard_message_limit, 40);
        assert_eq!(hygiene.failure_cooldown_seconds, 0.0);
    }
}
