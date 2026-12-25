#![forbid(unsafe_code)]

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod reasoning;

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(try_from = "String")]
pub struct SessionId(String);

#[derive(Debug, thiserror::Error)]
#[error("a session ID must be nonempty and contain no NUL bytes")]
pub struct InvalidSessionId;

impl SessionId {
    /// Match the pinned upstream CLI's local timestamp and six hex digits.
    pub fn new_interactive() -> Self {
        let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
        let entropy = uuid::Uuid::new_v4().simple().to_string();
        Self(format!("{stamp}_{}", &entropy[..6]))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SessionId {
    type Error = InvalidSessionId;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty() || value.contains('\0') {
            return Err(InvalidSessionId);
        }
        Ok(Self(value))
    }
}

impl FromStr for SessionId {
    type Err = InvalidSessionId;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::try_from(value.to_owned())
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectDisposition {
    None,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    User {
        content: String,
    },
    Assistant {
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        reasoning: Vec<Value>,
    },
    AssistantToolCalls {
        calls: Vec<ToolCall>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        reasoning: Vec<Value>,
    },
    Tool {
        tool_call_id: String,
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effect_disposition: Option<EffectDisposition>,
    },
}

/// Served service tier reported by a provider on a response. Only the tier the provider says it
/// actually served is priced; a requested tier that was downgraded stays `Standard`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceTier {
    #[default]
    Standard,
    Priority,
    Ultrafast,
    Flex,
}

impl ServiceTier {
    /// Parse a provider wire word (`default`/`standard`/empty → `Standard`).
    pub fn from_wire(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "priority" | "fast" => Self::Priority,
            "ultrafast" | "ultra" => Self::Ultrafast,
            "flex" => Self::Flex,
            _ => Self::Standard,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Priority => "priority",
            Self::Ultrafast => "ultrafast",
            Self::Flex => "flex",
        }
    }

    pub fn is_standard(self) -> bool {
        self == Self::Standard
    }
}

fn service_tier_is_standard(value: &ServiceTier) -> bool {
    value.is_standard()
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Hidden reasoning tokens already included in `output_tokens`; never added to cost twice.
    #[serde(skip_serializing_if = "is_zero")]
    pub reasoning_tokens: u64,
    /// Part of `cache_write_tokens` the provider says was written at the 1-hour tier.
    #[serde(skip_serializing_if = "is_zero")]
    pub cache_write_1h_tokens: u64,
    /// Service tier the provider reports it actually served (OpenAI `service_tier`).
    #[serde(skip_serializing_if = "service_tier_is_standard")]
    pub service_tier: ServiceTier,
    /// Anthropic Messages fast mode (`usage.speed == "fast"`).
    #[serde(skip_serializing_if = "is_false")]
    pub fast_mode: bool,
    /// Provider-reported actual cost in USD (OpenRouter `usage.cost`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_cost_usd: Option<f64>,
}

impl TokenUsage {
    /// Sum two usage buckets (continuation attempts in one model call). Per-response metadata is
    /// folded: a non-standard served tier is kept, fast mode is sticky, actual costs add.
    pub fn merge(self, other: Self) -> Self {
        let actual_cost_usd = match (self.actual_cost_usd, other.actual_cost_usd) {
            (Some(left), Some(right)) => Some(left + right),
            (left, right) => left.or(right),
        };
        Self {
            input_tokens: self.input_tokens.saturating_add(other.input_tokens),
            output_tokens: self.output_tokens.saturating_add(other.output_tokens),
            cache_read_tokens: self
                .cache_read_tokens
                .saturating_add(other.cache_read_tokens),
            cache_write_tokens: self
                .cache_write_tokens
                .saturating_add(other.cache_write_tokens),
            reasoning_tokens: self.reasoning_tokens.saturating_add(other.reasoning_tokens),
            cache_write_1h_tokens: self
                .cache_write_1h_tokens
                .saturating_add(other.cache_write_1h_tokens),
            service_tier: if other.service_tier.is_standard() {
                self.service_tier
            } else {
                other.service_tier
            },
            fast_mode: self.fast_mode || other.fast_mode,
            actual_cost_usd,
        }
    }
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ModelReply {
    Text {
        chunks: Vec<String>,
        #[serde(default)]
        reasoning: Vec<Value>,
    },
    ToolCalls {
        calls: Vec<ToolCall>,
        #[serde(default)]
        content: Option<String>,
        #[serde(default)]
        reasoning: Vec<Value>,
    },
    /// Explicit output-cap truncation (`finish_reason == "length"` / Anthropic
    /// `max_tokens` / Responses `incomplete`) surfaced to the runtime so the shared
    /// continuation ladder can decide whether to continue, retry a truncated tool call,
    /// or end the turn without executing incomplete arguments.
    Truncated {
        #[serde(default)]
        text: String,
        #[serde(default)]
        tool_calls: Vec<ToolCall>,
        #[serde(default)]
        reasoning: Vec<Value>,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnEvent {
    Text {
        delta: String,
    },
    /// Display-only reasoning/thinking delta from a provider stream. Never
    /// added to the committed response or durable transcript.
    Reasoning {
        delta: String,
    },
    Usage {
        #[serde(flatten)]
        counts: TokenUsage,
    },
    ToolStarted {
        id: String,
        name: String,
    },
    ToolFinished {
        id: String,
    },
    ToolBlocked {
        id: String,
    },
    Committed {
        session_id: SessionId,
        response: String,
    },
}
