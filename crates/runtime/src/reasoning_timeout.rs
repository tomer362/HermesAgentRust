//! Per-model reasoning stale-timeout floor and thinking-timeout guidance,
//! mirroring upstream `agent/reasoning_timeouts.py` and
//! `agent/thinking_timeout_guidance.py` at the pinned commit.

use std::sync::OnceLock;

use crate::TurnError;
use crate::compaction::{FailureKind, ModelFailure};

/// `_REASONING_STALE_TIMEOUT_FLOORS` (floor seconds, model slug prefixes).
const FLOORS: &[(u64, &[&str])] = &[
    (
        600,
        &[
            "nemotron-3-ultra",
            "nemotron-3-super",
            "nemotron-3.5-super-vl",
            "deepseek-r1",
            "deepseek-reasoner",
            "deepseek-flash",
            "deepseek-v4-flash",
            "deepseek-v4.1-flash",
            "deepseek-v4-pro",
            "o1",
            "o1-mini",
            "o1-pro",
            "o1-preview",
            "o3",
            "o3-pro",
            "gpt-5.6",
            "gpt-6",
            "claude-fable",
            "claude-mythos",
            "gemini-4",
        ],
    ),
    (
        300,
        &[
            "nemotron-3-nano",
            "nemotron-3.5-lightning",
            "qwq-32b",
            "o3-mini",
            "o4-mini",
            "grok-4-fast-reasoning",
            "grok-4.20-reasoning",
            "grok-4.5",
            "grok-4.6",
            "ox-alpha",
            "x-preview-f-free",
            "inkling",
            "minimax-m2",
        ],
    ),
    (240, &["claude-opus-4", "claude-opus-5"]),
    (
        180,
        &[
            "qwen3",
            "claude-sonnet-5",
            "claude-sonnet-4.5",
            "claude-sonnet-4.6",
            "grok-4-fast-non-reasoning",
        ],
    ),
];

/// Transport-layer failure signatures (`_THINKING_TIMEOUT_SUBSTRINGS`).
const THINKING_TIMEOUT_SUBSTRINGS: &[&str] = &[
    "broken pipe",
    "errno 32",
    "remote protocol",
    "connection reset",
    "connection lost",
    "peer closed",
    "server disconnected",
    // reqwest/hyper transport wording for the same idle-kill failure modes.
    "connection closed",
    "incomplete message",
    "unexpected eof",
    "timed out",
];

/// Longest slug first so `o3-mini` wins over `o3` and `deepseek-r1` over
/// shorter overlaps.
fn sorted_slugs() -> &'static [(String, f64)] {
    static SLUGS: OnceLock<Vec<(String, f64)>> = OnceLock::new();
    SLUGS.get_or_init(|| {
        let mut entries: Vec<(String, f64)> = FLOORS
            .iter()
            .flat_map(|(floor, slugs)| {
                slugs
                    .iter()
                    .map(move |slug| ((*slug).to_owned(), *floor as f64))
            })
            .collect();
        entries.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        entries
    })
}

/// `get_reasoning_stale_timeout_floor`: the stale-timeout floor in seconds for
/// a known reasoning model, else `None`.
///
/// The vendor prefix up to the last `/` is stripped and the slug is matched
/// start-anchored with an end-or-separator right anchor (`-`, `.`, `_`, `:`).
pub fn get_reasoning_stale_timeout_floor(model: &str) -> Option<f64> {
    let name = model.trim().to_lowercase();
    let name = name.rsplit('/').next().unwrap_or_default();
    if name.is_empty() {
        return None;
    }
    for (slug, floor) in sorted_slugs() {
        if let Some(rest) = name.strip_prefix(slug.as_str())
            && (rest.is_empty() || rest.starts_with(['-', '.', '_', ':']))
        {
            return Some(*floor);
        }
    }
    None
}

/// `is_thinking_timeout`: a transport-layer failure during a known reasoning
/// model's thinking phase (`classified_reason` is the classifier's reason
/// string, e.g. `"timeout"`).
pub fn is_thinking_timeout(classified_reason: Option<&str>, model: &str, error_msg: &str) -> bool {
    if classified_reason != Some("timeout") {
        return false;
    }
    if get_reasoning_stale_timeout_floor(model).is_none() {
        return false;
    }
    let message = error_msg.to_ascii_lowercase();
    THINKING_TIMEOUT_SUBSTRINGS
        .iter()
        .any(|needle| message.contains(needle))
}

/// `build_thinking_timeout_guidance`: user-facing fix hints, easiest fix
/// first (`/reasoning low`, then config `stale_timeout_seconds`).
pub fn build_thinking_timeout_guidance(
    provider: &str,
    model: &str,
    model_label: Option<&str>,
    hermes_home: &str,
) -> String {
    let label = model_label
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .unwrap_or(model);
    format!(
        "{label} was thinking for so long that the connection timed out before it wrote anything \
         (common for reasoning models behind cloud gateways such as NVIDIA NIM, OpenAI, Anthropic, \
         DeepSeek). Easiest fixes: `/reasoning low`, or switch to a faster model with /model. \
         Advanced: set `providers.{provider}.models.{model}.stale_timeout_seconds: 900` in \
         `{hermes_home}/config.yaml` to allow a longer wait."
    )
}

fn failure_kind(error: &TurnError) -> Option<FailureKind> {
    let TurnError::Adapter { source, .. } = error else {
        return None;
    };
    if let Some(failure) = source.downcast_ref::<ModelFailure>() {
        return Some(failure.kind);
    }
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(&**source);
    while let Some(error) = current {
        if let Some(failure) = error.downcast_ref::<ModelFailure>() {
            return Some(failure.kind);
        }
        current = error.source();
    }
    None
}

fn error_chain_text(error: &TurnError) -> String {
    let mut text = error.to_string();
    if let TurnError::Adapter { source, .. } = error {
        let mut current: Option<&(dyn std::error::Error + 'static)> = Some(&**source);
        while let Some(cause) = current {
            text.push_str(": ");
            text.push_str(&cause.to_string());
            current = cause.source();
        }
    }
    text
}

/// Guidance for a failed turn when the failure is a transport kill on a known
/// reasoning model. Returns `None` for unrelated errors.
pub fn thinking_timeout_guidance_for_error(
    error: &TurnError,
    provider: &str,
    model: &str,
    hermes_home: &str,
) -> Option<String> {
    let kind = failure_kind(error);
    match kind {
        Some(FailureKind::Timeout | FailureKind::Connection) | None => {}
        Some(_) => return None,
    }
    let message = error_chain_text(error);
    if !is_thinking_timeout(Some("timeout"), model, &message) {
        return None;
    }
    Some(build_thinking_timeout_guidance(
        provider,
        model,
        None,
        hermes_home,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_matches_families_with_separator_anchors() {
        let floor = get_reasoning_stale_timeout_floor;
        assert_eq!(floor("openai/o3-mini"), Some(300.0));
        assert_eq!(floor("o3-mini"), Some(300.0));
        assert_eq!(floor("gpt-5.6-sol-900k"), Some(600.0));
        assert_eq!(floor("thinkingmachines/inkling:free"), Some(300.0));
        assert_eq!(floor("minimax/minimax-m2.7"), Some(300.0));
        assert_eq!(floor("claude-mythos-5-2"), Some(600.0));
        assert_eq!(floor("anthropic/claude-opus-4-7"), Some(240.0));
        assert_eq!(floor("nvidia/nemotron-3.5-super-vl-120b-a12b"), Some(600.0));
        assert_eq!(floor("qwen3-235b"), Some(180.0));
        for slug in [
            "openai/gpt-4o",
            "minimax/minimax-vl",
            "some-minimax-m2-fork",
            "vendor/my-gpt-5.6-sol",
            "gpt-5.60-sol",
            "llama-4-70b-o1-preview",
            "gpt-5.5",
            "gpt-4.1",
            "gpt-5.1-chat-latest",
            "",
        ] {
            assert_eq!(floor(slug), None, "{slug}");
        }
    }

    #[test]
    fn thinking_timeout_requires_reason_and_transport_kill() {
        for (model, message) in [
            (
                "nvidia/nemotron-3-ultra-550b-a55b",
                "connection reset by peer",
            ),
            ("openai/o3-mini", "remote protocol error"),
            ("anthropic/claude-opus-4-6", "peer closed connection"),
            ("deepseek/deepseek-r1", "connection lost"),
            ("x-ai/grok-4-fast-reasoning", "server disconnected"),
            ("openai/o3", "broken pipe"),
            ("openai/o3", "connection closed before message completed"),
            ("openai/o3", "operation timed out"),
        ] {
            assert!(is_thinking_timeout(Some("timeout"), model, message));
        }
        assert!(!is_thinking_timeout(
            Some("timeout"),
            "gpt-4o",
            "connection reset"
        ));
        assert!(!is_thinking_timeout(
            Some("other"),
            "o3-mini",
            "connection reset"
        ));
        assert!(!is_thinking_timeout(Some("timeout"), "o3-mini", ""));
        assert!(!is_thinking_timeout(
            Some("timeout"),
            "o3-mini",
            "context length exceeded"
        ));
    }

    #[test]
    fn guidance_names_the_provider_model_config_path() {
        let text = build_thinking_timeout_guidance(
            "nvidia",
            "nvidia/nemotron-3-ultra-550b-a55b",
            None,
            "/home/u/.hermes",
        );
        assert!(text.contains(
            "providers.nvidia.models.nvidia/nemotron-3-ultra-550b-a55b.stale_timeout_seconds: 900"
        ));
        assert!(text.contains("`/reasoning low`"));
        assert!(text.contains("`/home/u/.hermes/config.yaml`"));
    }

    #[test]
    fn error_guidance_only_fires_for_transport_timeouts() {
        let timeout = TurnError::Adapter {
            operation: "model",
            source: ModelFailure::new(FailureKind::Timeout, "connection reset by peer").into(),
        };
        let guidance =
            thinking_timeout_guidance_for_error(&timeout, "nvidia", "nvidia/o3-mini", "/home/u")
                .expect("guidance");
        assert!(guidance.contains("providers.nvidia"));
        let other = TurnError::Adapter {
            operation: "model",
            source: ModelFailure::new(FailureKind::Http, "model HTTP status 400").into(),
        };
        assert!(
            thinking_timeout_guidance_for_error(&other, "nvidia", "o3-mini", "/home/u").is_none()
        );
    }
}
