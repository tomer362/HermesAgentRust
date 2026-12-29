//! Context-window category breakdown and budget reporting (`agent/context_breakdown.py`).
//!
//! Category figures are rough local estimates; overall occupancy prefers a provider-reported
//! prompt reading when supplied and clamps to the model window. The same computation feeds the
//! CLI `/context [all]` view, RPC `session.stats`, and runtime compaction-budget decisions.

use hermes_contracts::Message;
use serde_json::{Value, json};

use crate::compaction::{self, CompactionPolicy};

pub const CATEGORY_ORDER: [(&str, &str, &str); 8] = [
    ("system_prompt", "System prompt", "\u{25a0}"),
    ("tool_definitions", "Tool definitions", "\u{25a3}"),
    ("rules", "Rules", "\u{25a9}"),
    ("skills", "Skills", "\u{25a4}"),
    ("mcp", "MCP", "\u{25a5}"),
    ("subagent_definitions", "Subagent definitions", "\u{25a6}"),
    ("memory", "Memory", "\u{25a7}"),
    ("conversation", "Conversation", "\u{25a8}"),
];

const FREE_GLYPH: &str = "\u{00b7}";
const GRID_COLUMNS: usize = 20;
const GRID_ROWS: usize = 5;

/// Where the overall context occupancy figure came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextSource {
    /// Rough character estimate over prompt, tools and transcript.
    LocalEstimate,
    /// Provider-reported prompt tokens.
    ProviderUsage,
    /// Provider anchor plus a rough estimate for rows appended since.
    ProviderUsagePlusEstimate,
}

impl ContextSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalEstimate => "local_estimate",
            Self::ProviderUsage => "provider_usage",
            Self::ProviderUsagePlusEstimate => "provider_usage_plus_estimate",
        }
    }
}

/// One category row in display order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextCategory {
    pub id: &'static str,
    pub label: &'static str,
    pub glyph: &'static str,
    pub tokens: u64,
}

/// Bounded context-window budget derived from the compaction policy and current pressure.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContextBudget {
    pub context_max: u64,
    pub output_reserved: u64,
    pub compaction_threshold: u64,
    pub used: u64,
    pub free: u64,
    pub until_compaction: u64,
    pub should_compact: bool,
    pub continuation_headroom: u64,
}

impl ContextBudget {
    pub fn to_json(&self) -> Value {
        json!({
            "context_max": self.context_max,
            "output_reserved": self.output_reserved,
            "compaction_threshold": self.compaction_threshold,
            "used": self.used,
            "free": self.free,
            "until_compaction": self.until_compaction,
            "should_compact": self.should_compact,
            "continuation_headroom": self.continuation_headroom,
        })
    }
}

/// Inputs for a context breakdown.
#[derive(Default)]
pub struct ContextInputs<'a> {
    pub model: Option<&'a str>,
    pub system_prompt: &'a str,
    pub rules: &'a str,
    pub memory: &'a str,
    pub tools: &'a [Value],
    pub messages: &'a [Message],
    pub context_length: u64,
    pub max_tokens: Option<u64>,
    pub provider_prompt_tokens: Option<u64>,
    /// Rows appended after the provider prompt reading, for an anchored estimate.
    pub appended_after_provider: Option<u64>,
}

/// Complete context breakdown and budget payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextBreakdown {
    pub model: String,
    pub categories: Vec<ContextCategory>,
    pub estimated_total: u64,
    pub context_max: u64,
    pub context_used: u64,
    pub context_percent: u32,
    pub context_source: ContextSource,
    pub context_estimated: bool,
    pub budget: ContextBudget,
}

impl ContextBreakdown {
    pub fn to_json(&self) -> Value {
        json!({
            "model": self.model,
            "categories": self.categories.iter().map(|category| json!({
                "id": category.id,
                "label": category.label,
                "glyph": category.glyph,
                "tokens": category.tokens,
            })).collect::<Vec<_>>(),
            "estimated_total": self.estimated_total,
            "context_max": self.context_max,
            "context_used": self.context_used,
            "context_percent": self.context_percent,
            "context_source": self.context_source.as_str(),
            "context_estimated": self.context_estimated,
            "budget": self.budget.to_json(),
        })
    }
}

fn json_tokens(value: &Value) -> u64 {
    compaction::estimate_tokens_rough(&serde_json::to_string(value).unwrap_or_default())
}

fn tool_name(definition: &Value) -> &str {
    definition
        .get("function")
        .and_then(|function| function.get("name"))
        .and_then(Value::as_str)
        .or_else(|| definition.get("name").and_then(Value::as_str))
        .unwrap_or("")
}

/// The `<available_skills>...</available_skills>` block inside the system prompt, or `""`.
pub fn skills_block(prompt: &str) -> &str {
    let Some(start) = prompt.find("<available_skills>") else {
        return "";
    };
    let rest = &prompt[start..];
    let Some(end) = rest.find("</available_skills>") else {
        return "";
    };
    &rest[..end + "</available_skills>".len()]
}

fn split_tools(definitions: &[Value]) -> (Vec<&Value>, Vec<&Value>, Vec<&Value>) {
    let mut builtin = Vec::new();
    let mut mcp = Vec::new();
    let mut subagent = Vec::new();
    for definition in definitions {
        let name = tool_name(definition);
        if name.starts_with("mcp_") {
            mcp.push(definition);
        } else if name == "delegate_task" {
            subagent.push(definition);
        } else {
            builtin.push(definition);
        }
    }
    (builtin, mcp, subagent)
}

/// Compute the category breakdown and budget for a live session view.
pub fn compute_context_breakdown(inputs: &ContextInputs<'_>) -> ContextBreakdown {
    let skills = skills_block(inputs.system_prompt);
    let mut system_text = inputs.system_prompt.to_owned();
    if !skills.is_empty() {
        system_text = system_text.replace(skills, "");
    }
    if !inputs.memory.is_empty() {
        system_text = system_text.replace(inputs.memory, "");
    }
    let (builtin, mcp, subagent) = split_tools(inputs.tools);
    let token_values = [
        compaction::estimate_tokens_rough(system_text.trim()),
        builtin.iter().map(|item| json_tokens(item)).sum(),
        compaction::estimate_tokens_rough(inputs.rules.trim()),
        compaction::estimate_tokens_rough(skills),
        mcp.iter().map(|item| json_tokens(item)).sum(),
        subagent.iter().map(|item| json_tokens(item)).sum(),
        compaction::estimate_tokens_rough(inputs.memory.trim()),
        compaction::estimate_messages_tokens(inputs.messages),
    ];
    let mut categories = Vec::new();
    let mut estimated_total = 0u64;
    for ((id, label, glyph), tokens) in CATEGORY_ORDER.iter().zip(token_values) {
        estimated_total += tokens;
        if tokens > 0 || *id == "conversation" {
            categories.push(ContextCategory {
                id,
                label,
                glyph,
                tokens,
            });
        }
    }
    let context_max = inputs.context_length;
    let (context_used, context_source) =
        match inputs.provider_prompt_tokens.filter(|used| *used > 0) {
            Some(provider) => {
                let appended = inputs.appended_after_provider.unwrap_or(0);
                let used = provider.saturating_add(appended);
                let source = if appended > 0 {
                    ContextSource::ProviderUsagePlusEstimate
                } else {
                    ContextSource::ProviderUsage
                };
                (used, source)
            }
            None => (estimated_total, ContextSource::LocalEstimate),
        };
    let context_used = if context_max > 0 {
        context_used.min(context_max)
    } else {
        context_used
    };
    let context_percent = if context_max > 0 {
        ((u128::from(context_used) * 100 + u128::from(context_max) / 2) / u128::from(context_max))
            .min(100) as u32
    } else {
        0
    };
    let budget = context_budget_for(
        context_max,
        inputs.max_tokens.unwrap_or(0),
        None,
        context_used,
    );
    ContextBreakdown {
        model: inputs.model.unwrap_or("").to_owned(),
        categories,
        estimated_total,
        context_max,
        context_used,
        context_percent,
        context_source,
        context_estimated: context_source != ContextSource::ProviderUsage,
        budget,
    }
}

/// Budget from the configured compaction policy plus provider pressure (real prompt size floors
/// the rough transcript estimate, matching upstream's `_pressure_with_real_floor`).
pub fn context_budget(
    policy: &CompactionPolicy,
    messages: &[Message],
    provider_prompt_tokens: Option<u64>,
) -> ContextBudget {
    context_budget_with_request(policy, messages, provider_prompt_tokens, "", &[])
}

/// Budget over the full request estimate (system prompt + transcript + tool schemas), with the
/// provider's real prompt size still flooring the rough figure.
pub fn context_budget_with_request(
    policy: &CompactionPolicy,
    messages: &[Message],
    provider_prompt_tokens: Option<u64>,
    system_prompt: &str,
    tools: &[serde_json::Value],
) -> ContextBudget {
    let rough = compaction::estimate_request_tokens(messages, system_prompt, tools);
    let pressure = pressure_with_real_floor(rough, provider_prompt_tokens);
    let threshold = policy.threshold_tokens();
    let should_compact = policy.enabled && pressure >= threshold;
    let mut budget = context_budget_for(
        policy.context_length,
        policy.max_tokens.unwrap_or(0),
        Some(threshold),
        pressure,
    );
    budget.should_compact = should_compact;
    budget
}

fn context_budget_for(
    context_max: u64,
    output_reserved: u64,
    threshold: Option<u64>,
    used: u64,
) -> ContextBudget {
    let threshold = threshold.unwrap_or(0);
    let free = context_max.saturating_sub(used);
    let until_compaction = threshold.saturating_sub(used);
    ContextBudget {
        context_max,
        output_reserved,
        compaction_threshold: threshold,
        used,
        free,
        until_compaction,
        should_compact: threshold > 0 && used >= threshold,
        continuation_headroom: free,
    }
}

/// Provider-reported prompt size floors the rough estimate, unless the reading is zero/absent.
pub fn pressure_with_real_floor(rough_tokens: u64, provider_prompt_tokens: Option<u64>) -> u64 {
    provider_prompt_tokens
        .filter(|tokens| *tokens > rough_tokens)
        .unwrap_or(rough_tokens)
}

/// 5x20 glyph grid, one cell per percent of the context window; categories fill in display
/// order and the remainder stays free.
pub fn render_grid(payload: &ContextBreakdown) -> Vec<String> {
    let total_cells = GRID_COLUMNS * GRID_ROWS;
    let mut cells: Vec<&str> = Vec::new();
    if payload.context_max > 0 {
        for category in &payload.categories {
            let scaled = (category.tokens as f64 / payload.context_max as f64 * total_cells as f64)
                .round_ties_even() as usize;
            let count = scaled.max(usize::from(category.tokens > 0));
            let room = total_cells.saturating_sub(cells.len());
            cells.extend(std::iter::repeat_n(category.glyph, count.min(room)));
        }
    }
    cells.resize(total_cells, FREE_GLYPH);
    cells
        .chunks(GRID_COLUMNS)
        .map(|row| row.join(" "))
        .collect()
}

/// Plain-text category table rows (without outer indentation).
pub fn render_category_lines(payload: &ContextBreakdown) -> Vec<String> {
    let mut lines = vec!["Estimated usage by category".to_owned()];
    let denominator = if payload.context_max > 0 {
        payload.context_max
    } else {
        payload.estimated_total
    };
    let width = payload
        .categories
        .iter()
        .map(|category| category.label.chars().count())
        .max()
        .unwrap_or(0)
        .max("Free space".len());
    for category in &payload.categories {
        let percent = if denominator == 0 {
            0.0
        } else {
            category.tokens as f64 * 100.0 / denominator as f64
        };
        lines.push(format!(
            "{} {:<width$} ~{:>9} tokens ~{percent:>5.1}%",
            category.glyph,
            category.label,
            commas(category.tokens),
            width = width + 1,
        ));
    }
    if payload.context_max > 0 {
        let free = payload.context_max.saturating_sub(payload.estimated_total);
        let percent = free as f64 * 100.0 / payload.context_max as f64;
        lines.push(format!(
            "{} {:<width$} ~{:>9} tokens ~{percent:>5.1}%",
            FREE_GLYPH,
            "Free space",
            commas(free),
            width = width + 1,
        ));
    }
    lines
}

/// One-line context usage summary matching the `/context` footer.
pub fn render_summary_line(payload: &ContextBreakdown) -> String {
    if payload.context_max > 0 {
        let used = payload.estimated_total.min(payload.context_max);
        let percent = u128::from(used) * 100 / u128::from(payload.context_max);
        format!(
            "Estimated context: {} / {} (~{}%)",
            commas(used),
            commas(payload.context_max),
            percent
        )
    } else {
        format!(
            "Estimated total: {} tokens (context limit unavailable)",
            commas(payload.estimated_total)
        )
    }
}

fn commas(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> Value {
        json!({"type": "function", "function": {"name": name, "description": "run"}})
    }

    #[test]
    fn breakdown_includes_major_categories_and_always_conversation() {
        let prompt =
            "base guidance\n<available_skills>\n  demo:\n    - hello: hi\n</available_skills>";
        let tools = vec![
            tool("terminal"),
            tool("mcp_demo_tool"),
            tool("delegate_task"),
        ];
        let messages = [Message::User {
            content: "hello there".into(),
        }];
        let data = compute_context_breakdown(&ContextInputs {
            model: Some("openai/gpt-5.4"),
            system_prompt: prompt,
            rules: "# Project Context\nFollow AGENTS.md",
            tools: &tools,
            messages: &messages,
            context_length: 200_000,
            ..ContextInputs::default()
        });
        let ids: Vec<_> = data.categories.iter().map(|category| category.id).collect();
        for expected in [
            "system_prompt",
            "tool_definitions",
            "rules",
            "skills",
            "mcp",
            "subagent_definitions",
            "conversation",
        ] {
            assert!(ids.contains(&expected), "{ids:?}");
        }
        assert_eq!(data.context_max, 200_000);
        assert!(data.estimated_total > 0);
    }

    #[test]
    fn empty_transcript_still_reports_conversation_and_drops_absent_optional_categories() {
        let data = compute_context_breakdown(&ContextInputs {
            tools: &[tool("terminal")],
            ..ContextInputs::default()
        });
        let conversation = data
            .categories
            .iter()
            .find(|category| category.id == "conversation")
            .expect("conversation row");
        assert_eq!(conversation.tokens, 0);
        for absent in ["mcp", "skills", "memory", "rules"] {
            assert!(!data.categories.iter().any(|category| category.id == absent));
        }
    }

    #[test]
    fn provider_usage_prefers_window_and_clamps_to_max() {
        let messages = [Message::User {
            content: "start".into(),
        }];
        let data = compute_context_breakdown(&ContextInputs {
            messages: &messages,
            context_length: 262_144,
            provider_prompt_tokens: Some(250_000),
            appended_after_provider: Some(800_000),
            ..ContextInputs::default()
        });
        assert_eq!(
            data.context_source,
            ContextSource::ProviderUsagePlusEstimate
        );
        assert_eq!(data.context_used, 262_144);
        assert_eq!(data.context_percent, 100);
        assert!(data.context_estimated);
    }

    #[test]
    fn grid_is_5x20_and_mostly_free() {
        let categories = vec![
            ContextCategory {
                id: "system_prompt",
                label: "System prompt",
                glyph: "\u{25a0}",
                tokens: 10_000,
            },
            ContextCategory {
                id: "tool_definitions",
                label: "Tool definitions",
                glyph: "\u{25a3}",
                tokens: 20_000,
            },
            ContextCategory {
                id: "skills",
                label: "Skills",
                glyph: "\u{25a4}",
                tokens: 5_000,
            },
            ContextCategory {
                id: "conversation",
                label: "Conversation",
                glyph: "\u{25a8}",
                tokens: 15_000,
            },
        ];
        let payload = ContextBreakdown {
            model: "openai/gpt-test".into(),
            categories,
            estimated_total: 50_000,
            context_max: 200_000,
            context_used: 50_000,
            context_percent: 25,
            context_source: ContextSource::LocalEstimate,
            context_estimated: true,
            budget: ContextBudget::default(),
        };
        let rows = render_grid(&payload);
        assert_eq!(rows.len(), 5);
        let cells: Vec<&str> = rows.iter().flat_map(|row| row.split(' ')).collect();
        assert_eq!(cells.len(), 100);
        assert_eq!(cells.iter().filter(|cell| **cell == FREE_GLYPH).count(), 75);
        assert_eq!(cells.iter().filter(|cell| **cell == "\u{25a0}").count(), 5);
        assert_eq!(cells.iter().filter(|cell| **cell == "\u{25a3}").count(), 10);
    }

    #[test]
    fn budget_reports_threshold_reserved_output_and_provider_pressure() {
        let policy = CompactionPolicy {
            context_length: 4_000,
            max_tokens: Some(1_000),
            ..CompactionPolicy::default()
        };
        let messages = [Message::User {
            content: "short".into(),
        }];
        let rough = compaction::estimate_messages_tokens(&messages);
        let budget = context_budget(&policy, &messages, Some(5_000));
        assert_eq!(budget.used, 5_000);
        assert!(budget.should_compact);
        assert_eq!(budget.until_compaction, 0);
        assert_eq!(budget.output_reserved, 1_000);
        assert_eq!(budget.compaction_threshold, policy.threshold_tokens());
        assert!(rough < 5_000);

        let low = context_budget(&policy, &messages, Some(1));
        assert_eq!(low.used, rough);
        assert!(!low.should_compact);
        let floored = context_budget(&policy, &messages, Some(100));
        assert_eq!(floored.used, 100);
        assert!(!floored.should_compact);
    }

    #[test]
    fn pressure_floor_only_lifts_underestimated_rough_figures() {
        assert_eq!(pressure_with_real_floor(100, Some(500)), 500);
        assert_eq!(pressure_with_real_floor(100, Some(50)), 100);
        assert_eq!(pressure_with_real_floor(100, None), 100);
        assert_eq!(pressure_with_real_floor(100, Some(0)), 100);
    }

    #[test]
    fn request_budget_counts_system_prompt_and_tool_schemas() {
        let policy = CompactionPolicy {
            context_length: 10_000,
            ..CompactionPolicy::default()
        };
        let messages = [Message::User {
            content: "short".into(),
        }];
        let tools = vec![json!({
            "type":"function",
            "function":{"name":"terminal","description":"run","parameters":{"type":"object"}}
        })];
        let plain = context_budget(&policy, &messages, None);
        let request = context_budget_with_request(&policy, &messages, None, "rules", &tools);
        assert!(request.used > plain.used);
        assert_eq!(
            request.used,
            compaction::estimate_request_tokens(&messages, "rules", &tools)
        );
        let real = context_budget_with_request(&policy, &messages, Some(60_000), "rules", &tools);
        assert_eq!(real.used, 60_000);
        assert!(real.should_compact);
    }
}
