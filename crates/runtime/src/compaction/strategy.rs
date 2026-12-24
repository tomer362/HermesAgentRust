//! Compaction strategy selection: lean/legacy tail modes, model-specific thresholds and the
//! micro/native strategy gates.
//!
//! Mirrors the strategy surface of the pinned upstream `ContextCompressor`
//! (`tail_mode`, `summary_target_ratio`, `model_thresholds`,
//! `compression.micro_compact*`, `compression.codex_responses_native*`) and
//! `agent/native_compaction.py`.

use super::native::{self, NativeSettings};

/// Default `compression.target_ratio` (`summary_target_ratio`).
pub const DEFAULT_SUMMARY_TARGET_RATIO: f64 = 0.20;
pub const MIN_SUMMARY_TARGET_RATIO: f64 = 0.10;
pub const MAX_SUMMARY_TARGET_RATIO: f64 = 0.80;

/// `compression.tail_mode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TailMode {
    /// Small clamped recency window + lean summary sections (default).
    #[default]
    Lean,
    /// Legacy `target_ratio * threshold` tail with no lean summary sections.
    Legacy,
}

impl TailMode {
    /// Upstream: `tail_mode if tail_mode in ("legacy", "lean") else "lean"`.
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "legacy" => Self::Legacy,
            _ => Self::Lean,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lean => "lean",
            Self::Legacy => "legacy",
        }
    }

    pub fn is_lean(self) -> bool {
        self == Self::Lean
    }
}

/// Upstream `max(0.10, min(summary_target_ratio, 0.80))`.
pub fn clamp_summary_target_ratio(ratio: f64) -> f64 {
    if ratio.is_finite() {
        ratio.clamp(MIN_SUMMARY_TARGET_RATIO, MAX_SUMMARY_TARGET_RATIO)
    } else {
        DEFAULT_SUMMARY_TARGET_RATIO
    }
}

/// Legacy tail budget: `int(threshold_tokens * summary_target_ratio)`, capped by
/// `TAIL_MAX_CONTEXT_FRACTION` (0.20) of the context window, at least 1.
pub fn legacy_tail_token_budget(
    context_length: u64,
    threshold_tokens: u64,
    summary_target_ratio: f64,
) -> u64 {
    let ratio = clamp_summary_target_ratio(summary_target_ratio);
    let mut budget = (threshold_tokens as f64 * ratio) as u64;
    if context_length > 0 {
        budget = budget.min((context_length as f64 * super::TAIL_MAX_CONTEXT_FRACTION) as u64);
    }
    budget.max(1)
}

/// Match rank for one `model_thresholds` key (`_model_threshold_key_rank`):
/// `(substring length, provider-scoped)`; longest match wins and scope breaks ties.
pub fn model_threshold_key_rank(key: &str, model: &str, provider: &str) -> Option<(usize, bool)> {
    let Some((scope, substring)) = key.split_once(':') else {
        return key_in_model(key, model).then_some((key.chars().count(), false));
    };
    let provider = provider.trim().to_ascii_lowercase();
    (scope.trim().to_ascii_lowercase() == provider && key_in_model(substring, model))
        .then_some((substring.chars().count(), true))
}

fn key_in_model(key: &str, model: &str) -> bool {
    !key.is_empty() && model.contains(key)
}

/// Per-model threshold (`resolve_model_threshold`): longest matching key wins, else `default`.
pub fn resolve_model_threshold(
    model: &str,
    model_thresholds: &[(String, f64)],
    default: f64,
    provider: &str,
) -> f64 {
    if model_thresholds.is_empty() || model.is_empty() {
        return default;
    }
    let mut best: Option<((usize, bool), &str, f64)> = None;
    for (key, threshold) in model_thresholds {
        let Some(rank) = model_threshold_key_rank(key, model, provider) else {
            continue;
        };
        let better = best.as_ref().is_none_or(|(current_rank, current_key, _)| {
            rank > *current_rank || (rank == *current_rank && key.as_str() > *current_key)
        });
        if better {
            best = Some((rank, key.as_str(), *threshold));
        }
    }
    best.map_or(default, |(_, _, threshold)| threshold)
}

/// Strategy configuration assembled by a host from profile settings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StrategyConfig {
    pub compression_enabled: bool,
    pub tail_mode: String,
    pub summary_target_ratio: f64,
    pub micro_compact: bool,
    pub micro_compact_every_n_turns: usize,
    pub micro_compact_defrag_threshold_tokens: u64,
    pub codex_responses_native: bool,
    pub codex_responses_compact_threshold: Option<u64>,
    pub checkpoint_required: bool,
}

/// Route context needed to decide whether native Responses compaction applies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StrategyRoute {
    pub model: String,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub is_codex_backend: bool,
    pub is_xai_responses: bool,
    pub endpoint_native_compaction: bool,
    pub trusted_openai_native_proxy: bool,
    pub local_trigger_tokens: Option<u64>,
}

/// Which compaction strategies are active for this session/route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StrategySelection {
    pub tail_mode: TailMode,
    pub summary_target_ratio_bits: u64,
    pub micro_compact: bool,
    pub micro_every_n_turns: usize,
    pub micro_defrag_threshold_tokens: u64,
    pub native_compaction: bool,
    pub native_compact_threshold: Option<u64>,
}

impl StrategySelection {
    pub fn summary_target_ratio(&self) -> f64 {
        f64::from_bits(self.summary_target_ratio_bits)
    }
}

/// Resolve the active strategies. Native compaction is gated exactly like upstream's
/// `native_compaction_context_management`: opt-in, compression enabled, no checkpoint gate,
/// eligible model + direct OpenAI/Codex route (or trusted proxy), and threshold clamped below
/// the local trigger.
pub fn select_strategy(config: &StrategyConfig, route: &StrategyRoute) -> StrategySelection {
    let tail_mode = TailMode::parse(&config.tail_mode);
    let ratio = clamp_summary_target_ratio(config.summary_target_ratio);
    let native_threshold = native::native_compaction_context_management(&NativeSettings {
        enabled: config.codex_responses_native,
        compression_enabled: config.compression_enabled,
        checkpoint_required: config.checkpoint_required,
        configured_threshold: config.codex_responses_compact_threshold,
        local_trigger_tokens: route.local_trigger_tokens,
        model: route.model.clone(),
        provider: route.provider.clone(),
        base_url: route.base_url.clone(),
        is_codex_backend: route.is_codex_backend,
        is_xai_responses: route.is_xai_responses,
        endpoint_native_compaction: route.endpoint_native_compaction,
        trusted_openai_native_proxy: route.trusted_openai_native_proxy,
    })
    .map(|payload| {
        payload[0]["compact_threshold"]
            .as_u64()
            .unwrap_or(native::DEFAULT_COMPACT_THRESHOLD)
    });
    StrategySelection {
        tail_mode,
        summary_target_ratio_bits: ratio.to_bits(),
        micro_compact: config.micro_compact,
        micro_every_n_turns: config.micro_compact_every_n_turns.max(1),
        micro_defrag_threshold_tokens: config.micro_compact_defrag_threshold_tokens.max(1),
        native_compaction: native_threshold.is_some(),
        native_compact_threshold: native_threshold,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_mode_parse_matches_upstream_fallback() {
        assert_eq!(TailMode::parse("legacy"), TailMode::Legacy);
        assert_eq!(TailMode::parse("lean"), TailMode::Lean);
        assert_eq!(TailMode::parse("bogus"), TailMode::Lean);
        assert_eq!(TailMode::default(), TailMode::Lean);
        assert_eq!(TailMode::Legacy.as_str(), "legacy");
    }

    #[test]
    fn legacy_budget_is_ratio_of_threshold_capped_by_window() {
        assert_eq!(legacy_tail_token_budget(1_000_000, 500_000, 0.20), 100_000);
        assert_eq!(legacy_tail_token_budget(100_000, 50_000, 0.20), 10_000);
        assert_eq!(legacy_tail_token_budget(10_000, 5_000, 0.50), 2_000);
        assert_eq!(legacy_tail_token_budget(10_000, 1, 0.20), 1);
        assert_eq!(clamp_summary_target_ratio(0.01), 0.10);
        assert_eq!(clamp_summary_target_ratio(2.0), 0.80);
        assert_eq!(clamp_summary_target_ratio(f64::NAN), 0.20);
    }

    #[test]
    fn model_thresholds_rank_longest_then_provider_scoped() {
        let thresholds = vec![
            ("astra".to_owned(), 0.40),
            ("openai-codex:astra".to_owned(), 0.85),
            ("gpt-5.6".to_owned(), 0.50),
        ];
        assert_eq!(
            resolve_model_threshold("gpt-6-astra", &thresholds, 0.50, "openrouter"),
            0.40
        );
        assert_eq!(
            resolve_model_threshold("gpt-6-astra", &thresholds, 0.50, "openai-codex"),
            0.85
        );
        assert_eq!(
            resolve_model_threshold("gpt-5.6-mini", &thresholds, 0.50, ""),
            0.50
        );
        assert_eq!(
            resolve_model_threshold("other", &thresholds, 0.50, ""),
            0.50
        );
        // Same substring, scoped key outranks bare.
        let scoped = vec![("x".to_owned(), 0.3), ("p:x".to_owned(), 0.7)];
        assert_eq!(resolve_model_threshold("x-model", &scoped, 0.5, "p"), 0.7);
    }

    #[test]
    fn strategy_selection_gates_micro_and_native() {
        let config = StrategyConfig {
            compression_enabled: true,
            tail_mode: "legacy".into(),
            summary_target_ratio: 0.30,
            micro_compact: true,
            micro_compact_every_n_turns: 0,
            micro_compact_defrag_threshold_tokens: 0,
            codex_responses_native: true,
            codex_responses_compact_threshold: None,
            checkpoint_required: false,
        };
        let route = StrategyRoute {
            model: "gpt-5.6".into(),
            provider: Some("openai".into()),
            base_url: None,
            endpoint_native_compaction: true,
            local_trigger_tokens: Some(250_000),
            ..StrategyRoute::default()
        };
        let selected = select_strategy(&config, &route);
        assert_eq!(selected.tail_mode, TailMode::Legacy);
        assert!((selected.summary_target_ratio() - 0.30).abs() < f64::EPSILON);
        assert!(selected.micro_compact);
        assert_eq!(selected.micro_every_n_turns, 1);
        assert_eq!(selected.micro_defrag_threshold_tokens, 1);
        assert!(selected.native_compaction);
        assert_eq!(selected.native_compact_threshold, Some(241_808));

        let blocked = StrategyConfig {
            checkpoint_required: true,
            ..config.clone()
        };
        assert!(!select_strategy(&blocked, &route).native_compaction);
        let wrong_model = StrategyRoute {
            model: "gpt-5.1".into(),
            ..route.clone()
        };
        assert!(!select_strategy(&config, &wrong_model).native_compaction);
        let proxy = StrategyRoute {
            model: "gpt-5.6".into(),
            base_url: Some("https://proxy.example/v1".into()),
            provider: Some("openai".into()),
            trusted_openai_native_proxy: true,
            endpoint_native_compaction: true,
            ..StrategyRoute::default()
        };
        assert!(select_strategy(&config, &proxy).native_compaction);
    }
}
