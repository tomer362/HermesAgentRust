//! Request-side thinking controls, mirroring upstream's `agent/anthropic_adapter.py`
//! (`_thinking_kwargs` and the model classification around it) at the pinned commit.

use hermes_config::model::ReasoningConfig;
use serde_json::{Value, json};

use crate::model::reasoning_replay::{claude_family_version, kimi_model};

/// Claude families on the legacy manual (`budget_tokens`) contract; `claude-3` covers
/// 3/3.5/3.7 and the dated `-2025` ids are 4.0.
const LEGACY_MANUAL: &[&str] = &[
    "claude-3",
    "claude-opus-4-0",
    "claude-opus-4.0",
    "claude-opus-4-1",
    "claude-opus-4.1",
    "claude-sonnet-4-0",
    "claude-sonnet-4.0",
    "claude-opus-4-2025",
    "claude-sonnet-4-2025",
    "claude-opus-4-5",
    "claude-opus-4.5",
    "claude-sonnet-4-5",
    "claude-sonnet-4.5",
    "claude-haiku-4-5",
    "claude-haiku-4.5",
];
/// Adaptive families that reject `xhigh`.
const NO_XHIGH: &[&str] = &[
    "claude-opus-4-6",
    "claude-opus-4.6",
    "claude-sonnet-4-6",
    "claude-sonnet-4.6",
];
/// Adaptive families where thinking is mandatory: `disabled` answers HTTP 400.
const MANDATORY: &[&str] = &[
    "claude-fable",
    "claude-mythos",
    "claude-opus-5-5",
    "claude-opus-5.5",
];
/// Families whose documented "off" is `between_tools`.
const BETWEEN_TOOLS_OFF: &[&str] = &["claude-sonnet-5-5", "claude-sonnet-5.5"];

/// Extra output room a manual budget needs on top of `budget_tokens`.
const BUDGET_HEADROOM: u32 = 4096;

fn matches_any(model: &str, names: &[&str]) -> bool {
    let model = model.to_lowercase();
    names.iter().any(|name| model.contains(name))
}

fn is_claude(model: &str) -> bool {
    model.to_lowercase().contains("claude")
}

fn supports_adaptive(model: &str) -> bool {
    kimi_model(model) || (is_claude(model) && !matches_any(model, LEGACY_MANUAL))
}

fn supports_xhigh(model: &str) -> bool {
    supports_adaptive(model) && !matches_any(model, NO_XHIGH)
}

fn accepts_disable(model: &str) -> bool {
    is_claude(model)
        && supports_adaptive(model)
        && !matches_any(model, MANDATORY)
        && !matches_any(model, BETWEEN_TOOLS_OFF)
}

/// Haiku generations that never get a thinking request (through 4.5).
fn is_pre_thinking_haiku(model: &str) -> bool {
    model.to_lowercase().contains("haiku")
        && claude_family_version(model)
            .is_none_or(|(family, version)| family != "haiku" || version < (5, 5))
}

/// `ADAPTIVE_EFFORT_MAP`; an unknown level is `medium`.
fn adaptive_effort(effort: &str) -> &'static str {
    match effort {
        "ultra" | "max" => "max",
        "xhigh" => "xhigh",
        "high" => "high",
        "low" | "minimal" => "low",
        _ => "medium",
    }
}

/// `THINKING_BUDGET`; an unknown level is 8000.
fn budget(effort: &str) -> u32 {
    match effort {
        "xhigh" => 32_000,
        "high" => 16_000,
        "low" => 4_000,
        _ => 8_000,
    }
}

/// The thinking fields of one request body.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Thinking {
    pub(super) thinking: Option<Value>,
    pub(super) effort: Option<&'static str>,
    pub(super) manual: bool,
    pub(super) floor: u32,
}

impl Thinking {
    /// `_thinking_kwargs`: no config sends nothing, as upstream's `if reasoning_config`.
    pub(super) fn resolve(config: Option<&ReasoningConfig>, model: &str) -> Self {
        let level = match config {
            None => return Self::default(),
            Some(ReasoningConfig::Disabled) => {
                let thinking = if matches_any(model, BETWEEN_TOOLS_OFF) {
                    Some(json!({"type": "between_tools"}))
                } else {
                    accepts_disable(model).then(|| json!({"type": "disabled"}))
                };
                return Self {
                    thinking,
                    ..Self::default()
                };
            }
            Some(ReasoningConfig::Effort(level)) => level.to_lowercase(),
        };
        if is_pre_thinking_haiku(model) {
            return Self::default();
        }
        if supports_adaptive(model) {
            let mut effort = adaptive_effort(&level);
            if effort == "xhigh" && !supports_xhigh(model) {
                effort = "max";
            }
            return Self {
                thinking: Some(json!({"type": "adaptive", "display": "summarized"})),
                effort: Some(effort),
                ..Self::default()
            };
        }
        let budget = budget(&level);
        Self {
            thinking: Some(json!({"type": "enabled", "budget_tokens": budget})),
            manual: true,
            floor: budget + BUDGET_HEADROOM,
            effort: None,
        }
    }

    /// Whether the request carries an enabled thinking mode (adaptive or manual).
    pub(super) fn is_on(&self) -> bool {
        self.thinking
            .as_ref()
            .is_some_and(|value| matches!(value["type"].as_str(), Some("adaptive" | "enabled")))
    }

    /// The `max_tokens` a request needs: thinking tokens count toward the cap, so a manual
    /// budget raises it to `budget + 4096`.
    pub(super) fn max_tokens(&self, requested: u32) -> u32 {
        requested.max(self.floor)
    }

    /// Add `thinking`, `output_config` and (manual) `temperature` to a request body.
    pub(super) fn decorate(&self, body: &mut Value) {
        let Some(thinking) = &self.thinking else {
            return;
        };
        body["thinking"] = thinking.clone();
        if let Some(effort) = self.effort {
            body["output_config"] = json!({"effort": effort});
        }
        if self.manual {
            // Required when thinking is enabled on older models.
            body["temperature"] = json!(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn effort(level: &str) -> Option<ReasoningConfig> {
        Some(ReasoningConfig::Effort(level.to_owned()))
    }

    fn wire(config: Option<ReasoningConfig>, model: &str) -> Value {
        let mut body = json!({"max_tokens": 1000});
        Thinking::resolve(config.as_ref(), model).decorate(&mut body);
        body
    }

    #[test]
    fn adaptive_models_get_effort_and_summarized_display() {
        let body = wire(effort("high"), "claude-opus-4-7");
        assert_eq!(
            body["thinking"],
            json!({"type": "adaptive", "display": "summarized"})
        );
        assert_eq!(body["output_config"], json!({"effort": "high"}));
        assert!(body.get("temperature").is_none());
        // Unknown models default to the modern contract; minimal is low; ultra is max.
        assert_eq!(
            wire(effort("minimal"), "claude-future-9")["output_config"]["effort"],
            "low"
        );
        assert_eq!(
            wire(effort("ultra"), "claude-opus-4-8")["output_config"]["effort"],
            "max"
        );
    }

    #[test]
    fn xhigh_downgrades_to_max_on_the_4_6_family() {
        assert_eq!(
            wire(effort("xhigh"), "claude-sonnet-4-6")["output_config"]["effort"],
            "max"
        );
        assert_eq!(
            wire(effort("xhigh"), "claude-opus-4-7")["output_config"]["effort"],
            "xhigh"
        );
    }

    #[test]
    fn legacy_models_get_a_budget_temperature_and_a_raised_cap() {
        let config = Thinking::resolve(effort("high").as_ref(), "claude-sonnet-4-5");
        let mut body = json!({});
        config.decorate(&mut body);
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 16_000})
        );
        assert_eq!(body["temperature"], 1);
        assert!(body.get("output_config").is_none());
        assert_eq!(config.max_tokens(8_192), 20_096);
        assert_eq!(config.max_tokens(64_000), 64_000);
        // Non-Claude, non-Kimi models are manual too (MiniMax); unknown levels use 8000.
        assert_eq!(body_budget(effort("minimal"), "MiniMax-M2.5"), Some(8_000));
    }

    fn body_budget(config: Option<ReasoningConfig>, model: &str) -> Option<u64> {
        wire(config, model)["thinking"]["budget_tokens"].as_u64()
    }

    #[test]
    fn kimi_models_use_the_adaptive_contract() {
        assert_eq!(
            wire(effort("low"), "kimi-k2.5")["thinking"]["type"],
            "adaptive"
        );
    }

    #[test]
    fn haiku_through_4_5_gets_no_thinking_request() {
        assert_eq!(
            wire(effort("high"), "claude-haiku-4-5"),
            json!({"max_tokens": 1000})
        );
        assert_eq!(
            wire(effort("high"), "claude-haiku-5-5")["thinking"]["type"],
            "adaptive"
        );
    }

    #[test]
    fn disabled_is_sent_only_where_accepted() {
        let off = Some(ReasoningConfig::Disabled);
        assert_eq!(
            wire(off.clone(), "claude-opus-4-7")["thinking"],
            json!({"type": "disabled"})
        );
        assert_eq!(
            wire(off.clone(), "claude-sonnet-5-5")["thinking"],
            json!({"type": "between_tools"})
        );
        for model in ["claude-fable-5", "claude-sonnet-4-5", "kimi-k2.5"] {
            assert_eq!(
                wire(off.clone(), model),
                json!({"max_tokens": 1000}),
                "{model}"
            );
        }
        assert!(!Thinking::resolve(off.as_ref(), "claude-opus-4-7").is_on());
    }

    #[test]
    fn no_config_sends_nothing() {
        assert_eq!(wire(None, "claude-opus-4-7"), json!({"max_tokens": 1000}));
        assert!(!Thinking::resolve(None, "claude-opus-4-7").is_on());
    }
}
