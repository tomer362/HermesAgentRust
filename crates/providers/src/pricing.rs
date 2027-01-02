//! Model pricing helpers (`hermes_cli/models_pricing.py`, `hermes_cli/model_cost_guard.py`,
//! `hermes_cli/model_data_policy_guard.py`).
//!
//! Per-token pricing entries, display formatting (`$3.00`/Mtok, `free`, `?`), sale-discount
//! chrome, an injectable/in-memory pricing catalog cache keyed by endpoint + credential
//! fingerprint (with a bounded failure TTL), models.dev cost conversion, and the selection-time
//! expensive-model / data-training guards. Network fetching is kept behind a source callback so
//! tests never touch the network.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::models_dev::{self, ModelInfo};

/// Max display length for portal-sent catalog names and usage-basis text
/// (`_USAGE_BASIS_TEXT_MAX`).
pub const DISPLAY_TEXT_MAX: usize = 64;

/// One `usage_basis` top-level catalog field (`{"model_id", "name"}`): the base model the
/// gateway priced its `usage_multiplier` rows against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageBasis {
    pub model_id: String,
    pub name: String,
}

impl UsageBasis {
    pub fn to_json(&self) -> Value {
        json!({"model_id": self.model_id, "name": self.name})
    }
}

/// Strip ECMA-48 ANSI escape sequences (CSI, OSC, DCS/SOS/PM/APC, nF, single-byte and C1).
fn strip_ansi_sequences(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\u{1b}' {
            index += 1;
            let Some(&next) = chars.get(index) else {
                break;
            };
            match next {
                '[' => {
                    index += 1;
                    while index < chars.len() && ('\u{30}'..='\u{3f}').contains(&chars[index]) {
                        index += 1;
                    }
                    while index < chars.len() && ('\u{20}'..='\u{2f}').contains(&chars[index]) {
                        index += 1;
                    }
                    if index < chars.len() && ('\u{40}'..='\u{7e}').contains(&chars[index]) {
                        index += 1;
                    }
                }
                ']' => {
                    index += 1;
                    while index < chars.len() {
                        if chars[index] == '\u{07}' {
                            index += 1;
                            break;
                        }
                        if chars[index] == '\u{1b}' && chars.get(index + 1) == Some(&'\\') {
                            index += 2;
                            break;
                        }
                        index += 1;
                    }
                }
                'P' | 'X' | '^' | '_' => {
                    index += 1;
                    while index < chars.len() {
                        if chars[index] == '\u{1b}' && chars.get(index + 1) == Some(&'\\') {
                            index += 2;
                            break;
                        }
                        index += 1;
                    }
                }
                '\u{20}'..='\u{2f}' => {
                    index += 1;
                    while index < chars.len() && ('\u{20}'..='\u{2f}').contains(&chars[index]) {
                        index += 1;
                    }
                    if index < chars.len() && ('\u{30}'..='\u{7e}').contains(&chars[index]) {
                        index += 1;
                    }
                }
                '\u{30}'..='\u{7e}' => index += 1,
                // Unknown escape: drop only the ESC; the next character is normal text.
                _ => {}
            }
            continue;
        }
        if ch == '\u{9b}' {
            index += 1;
            while index < chars.len() && ('\u{30}'..='\u{3f}').contains(&chars[index]) {
                index += 1;
            }
            while index < chars.len() && ('\u{20}'..='\u{2f}').contains(&chars[index]) {
                index += 1;
            }
            if index < chars.len() && ('\u{40}'..='\u{7e}').contains(&chars[index]) {
                index += 1;
            }
            continue;
        }
        if ch == '\u{9d}' {
            index += 1;
            while index < chars.len() {
                if chars[index] == '\u{07}' || chars[index] == '\u{9c}' {
                    index += 1;
                    break;
                }
                index += 1;
            }
            continue;
        }
        if ('\u{80}'..='\u{9f}').contains(&ch) {
            index += 1;
            continue;
        }
        out.push(ch);
        index += 1;
    }
    out
}

/// Remove invisible Unicode TAG characters (U+E0000–U+E007F), keeping valid TR51 emoji tag
/// sequences (black flag base + tag spec + cancel tag).
fn strip_unicode_tags(text: &str) -> String {
    if !text
        .chars()
        .any(|ch| matches!(ch, '\u{e0000}'..='\u{e007f}'))
    {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\u{1F3F4}' {
            let mut cursor = index + 1;
            while cursor < chars.len() && matches!(chars[cursor], '\u{e0020}'..='\u{e007e}') {
                cursor += 1;
            }
            if cursor > index + 1 && chars.get(cursor) == Some(&'\u{e007f}') {
                for item in &chars[index..=cursor] {
                    out.push(*item);
                }
                index = cursor + 1;
                continue;
            }
        }
        if matches!(ch, '\u{e0000}'..='\u{e007f}') {
            index += 1;
            continue;
        }
        out.push(ch);
        index += 1;
    }
    out
}

/// `_display_text`: portal-sent free text made safe to print in a terminal — ANSI/C1 sequences
/// and invisible Unicode tags stripped, control characters removed (CR becomes newline),
/// whitespace collapsed to single spaces, and capped at `limit` characters with `…`.
pub fn sanitize_display_text(value: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    let ansi_stripped = strip_ansi_sequences(value);
    let mut cleaned = String::with_capacity(ansi_stripped.len());
    for ch in ansi_stripped.chars() {
        match ch {
            '\r' => cleaned.push('\n'),
            '\n' | '\t' => cleaned.push(ch),
            '\u{00}'..='\u{08}' | '\u{0b}' | '\u{0c}' | '\u{0e}'..='\u{1f}' | '\u{7f}' => {}
            _ => cleaned.push(ch),
        }
    }
    let tagged = strip_unicode_tags(&cleaned);
    let text = tagged.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= limit {
        return text;
    }
    let mut cut: String = text.chars().take(limit - 1).collect();
    let trimmed = cut.trim_end().to_owned();
    cut = trimmed;
    cut.push('…');
    cut
}

/// `_remember_usage_basis` value parsing: `{"model_id", "name"}` sanitized for display; absent
/// or malformed ids drop the basis (never a stale one), and a blank name falls back to the id.
pub fn sanitize_usage_basis(value: &Value) -> Option<UsageBasis> {
    let object = value.as_object()?;
    let model_id = sanitize_display_text(
        object.get("model_id").and_then(Value::as_str).unwrap_or(""),
        DISPLAY_TEXT_MAX,
    );
    if model_id.is_empty() {
        return None;
    }
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .map(|name| sanitize_display_text(name, DISPLAY_TEXT_MAX))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| model_id.clone());
    Some(UsageBasis { model_id, name })
}

/// TTL for a failed (empty) catalog fetch (`_FAILED_CATALOG_TTL_SECONDS`).
pub const FAILED_CATALOG_TTL_SECONDS: f64 = 120.0;
/// Max accepted `usage_multiplier` (`MAX_USAGE_MULTIPLIER`).
pub const MAX_USAGE_MULTIPLIER: f64 = 100_000.0;
const AUTH_KEY_PREFIX: &str = "\0auth:";
pub const INPUT_COST_WARNING_THRESHOLD: f64 = 20.0;
pub const OUTPUT_COST_WARNING_THRESHOLD: f64 = 100.0;
pub const GPT55_PRO_OPENROUTER_ID: &str = "openai/gpt-5.5-pro";

/// One pricing row (`_pricing_entry` shape).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PricingEntry {
    pub prompt: String,
    pub completion: String,
    pub input_cache_read: Option<String>,
    pub input_cache_write: Option<String>,
    pub original: Option<Map<String, Value>>,
    pub billing_mode: Option<String>,
    pub usage_multiplier: Option<f64>,
    pub name: Option<String>,
    pub tools: Option<bool>,
    pub generation: Option<bool>,
    pub is_free: Option<bool>,
}

impl PricingEntry {
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("prompt".to_owned(), Value::String(self.prompt.clone()));
        object.insert(
            "completion".to_owned(),
            Value::String(self.completion.clone()),
        );
        if let Some(value) = &self.input_cache_read {
            object.insert("input_cache_read".to_owned(), Value::String(value.clone()));
        }
        if let Some(value) = &self.input_cache_write {
            object.insert("input_cache_write".to_owned(), Value::String(value.clone()));
        }
        if let Some(original) = &self.original {
            object.insert("original".to_owned(), Value::Object(original.clone()));
        }
        if let Some(value) = &self.billing_mode {
            object.insert("billing_mode".to_owned(), Value::String(value.clone()));
        }
        if let Some(value) = self.usage_multiplier {
            object.insert("usage_multiplier".to_owned(), json!(value));
        }
        if let Some(value) = &self.name {
            object.insert("name".to_owned(), Value::String(value.clone()));
        }
        if let Some(value) = self.tools {
            object.insert("tools".to_owned(), Value::Bool(value));
        }
        if let Some(value) = self.generation {
            object.insert("generation".to_owned(), Value::Bool(value));
        }
        if let Some(value) = self.is_free {
            object.insert("isFree".to_owned(), Value::Bool(value));
        }
        Value::Object(object)
    }

    pub fn from_json(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let string = |key: &str| {
            object
                .get(key)
                .filter(|value| !value.is_null())
                .map(|value| match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                })
        };
        let usage_multiplier = object
            .get("usage_multiplier")
            .and_then(usage_multiplier_value);
        Some(Self {
            prompt: string("prompt").unwrap_or_default(),
            completion: string("completion").unwrap_or_default(),
            input_cache_read: string("input_cache_read"),
            input_cache_write: string("input_cache_write"),
            original: object.get("original").and_then(Value::as_object).cloned(),
            billing_mode: object
                .get("billing_mode")
                .and_then(Value::as_str)
                .map(str::to_owned),
            usage_multiplier,
            name: object
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned),
            tools: object.get("tools").and_then(Value::as_bool),
            generation: object.get("generation").and_then(Value::as_bool),
            is_free: object
                .get("isFree")
                .or_else(|| object.get("is_free"))
                .and_then(Value::as_bool),
        })
    }
}

/// `usage_multiplier`: finite number in `(0, MAX]`, never a bool.
pub fn usage_multiplier_value(value: &Value) -> Option<f64> {
    if value.is_boolean() {
        return None;
    }
    let number = value.as_f64()?;
    (number.is_finite() && number > 0.0 && number <= MAX_USAGE_MULTIPLIER).then_some(number)
}

/// `_per_token`: $/MTok → per-token price string. Mirrors Python float formatting closely
/// enough for display/round-trips: trim a `.0` tail.
pub fn per_token(per_mtok: f64) -> String {
    if !per_mtok.is_finite() {
        return String::new();
    }
    let value = per_mtok / 1_000_000.0;
    // Fixed 15-place rendering avoids binary-float tails (`0.2 / 1e6`), then trims zeros.
    let mut text = format!("{value:.15}");
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    if text == "-0" {
        return "0".to_owned();
    }
    text
}

/// Parse an OpenRouter-style `{id, pricing}` catalog payload into entries.
/// `prompt_key`/`completion_key` map AI Gateway `input`/`output` names.
pub fn parse_pricing_payload(
    payload: &Value,
    prompt_key: &str,
    completion_key: &str,
    include_sale_original: bool,
) -> BTreeMap<String, PricingEntry> {
    let mut result = BTreeMap::new();
    let items = payload
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        let Some(mid) = object
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let Some(pricing) = object.get("pricing").and_then(Value::as_object) else {
            continue;
        };
        let pricing_text = |key: &str| -> String {
            pricing
                .get(key)
                .filter(|value| !value.is_null())
                .map(|value| match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default()
        };
        let mut entry = PricingEntry {
            prompt: pricing_text(prompt_key),
            completion: pricing_text(completion_key),
            ..PricingEntry::default()
        };
        for key in ["input_cache_read", "input_cache_write"] {
            let text = pricing_text(key);
            if !text.is_empty() {
                if key == "input_cache_read" {
                    entry.input_cache_read = Some(text);
                } else {
                    entry.input_cache_write = Some(text);
                }
            }
        }
        if include_sale_original
            && let Some(original) = pricing.get("original").and_then(Value::as_object)
        {
            let mut orig = Map::new();
            for key in [
                "prompt",
                "completion",
                "input_cache_read",
                "input_cache_write",
            ] {
                if let Some(value) = original.get(key).filter(|value| !value.is_null()) {
                    let text = match value {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    };
                    if !text.is_empty() {
                        orig.insert(key.to_owned(), Value::String(text));
                    }
                }
            }
            if orig.contains_key("prompt") || orig.contains_key("completion") {
                entry.original = Some(orig);
            }
        }
        if include_sale_original
            && object.get("billing_mode").and_then(Value::as_str) == Some("subscription")
        {
            entry.billing_mode = Some("subscription".to_owned());
        }
        if include_sale_original
            && let Some(multiplier) = object
                .get("usage_multiplier")
                .and_then(usage_multiplier_value)
        {
            entry.usage_multiplier = Some(multiplier);
        }
        if include_sale_original {
            let name = sanitize_display_text(
                object.get("name").and_then(Value::as_str).unwrap_or(""),
                DISPLAY_TEXT_MAX,
            );
            if !name.is_empty() && name != mid {
                entry.name = Some(name);
            }
            if let Some(supported) = object.get("supported_parameters").and_then(Value::as_array)
                && !supported
                    .iter()
                    .any(|param| param.as_str() == Some("tools"))
            {
                entry.tools = Some(false);
            }
            if crate::catalog::catalog_item_is_generation(&item) {
                entry.generation = Some(true);
            }
        }
        if object.get("isFree").and_then(Value::as_bool) == Some(true) {
            entry.is_free = Some(true);
        }
        result.insert(mid.to_owned(), entry);
    }
    result
}

/// Pricing for one provider from the models.dev registry (costs are $/MTok there).
pub fn models_dev_pricing(
    registry: &Value,
    provider: &str,
    config: Option<&Value>,
) -> BTreeMap<String, PricingEntry> {
    let Some(models) = models_dev::registry_models(registry, provider, config) else {
        return BTreeMap::new();
    };
    let mut result = BTreeMap::new();
    for (mid, raw) in models {
        let Some(cost) = raw.get("cost").and_then(Value::as_object) else {
            continue;
        };
        let input = cost.get("input").and_then(Value::as_f64);
        let output = cost.get("output").and_then(Value::as_f64);
        if input.is_none() && output.is_none() {
            continue;
        }
        let mut entry = PricingEntry {
            prompt: per_token(input.unwrap_or(0.0)),
            completion: per_token(output.unwrap_or(0.0)),
            ..PricingEntry::default()
        };
        if let Some(cache_read) = cost.get("cache_read").and_then(Value::as_f64)
            && cache_read > 0.0
        {
            entry.input_cache_read = Some(per_token(cache_read));
        }
        if let Some(cache_write) = cost.get("cache_write").and_then(Value::as_f64)
            && cache_write > 0.0
        {
            entry.input_cache_write = Some(per_token(cache_write));
        }
        result.insert(mid.clone(), entry);
    }
    result
}

/// `_format_price_per_mtok`: per-token string → aligned `$3.00`/`free`/`?`.
pub fn format_price_per_mtok(per_token_text: &str) -> String {
    let Ok(value) = per_token_text.trim().parse::<f64>() else {
        return "?".to_owned();
    };
    if !value.is_finite() {
        return "?".to_owned();
    }
    if value == 0.0 {
        return "free".to_owned();
    }
    let per_m = value * 1_000_000.0;
    let mut text = format!("{per_m:.2}");
    if per_m < 0.01 {
        let mut prec = 3i32;
        while prec < 12 && round_to(per_m, prec) == 0.0 {
            prec += 1;
        }
        let shown_prec = ((prec + 1).min(12)) as usize;
        let mut rendered = format!("{per_m:.shown_prec$}");
        while rendered.ends_with('0') {
            rendered.pop();
        }
        if rendered.ends_with('.') {
            rendered.pop();
        }
        text = rendered;
    }
    format!("${text}")
}

fn round_to(value: f64, digits: i32) -> f64 {
    let factor = 10_f64.powi(digits);
    (value * factor).round() / factor
}

/// `_price_float`: finite float > 0 (or >= 0 when `positive == false`).
pub fn price_float(raw: &Value, positive: bool) -> Option<f64> {
    let value = match raw {
        Value::Null => return None,
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed.parse::<f64>().ok()?
        }
        _ => return None,
    };
    if !value.is_finite() || (positive && value <= 0.0) || (!positive && value < 0.0) {
        return None;
    }
    Some(value)
}

/// `_sale_pct`: integer percent discount when current < original.
pub fn sale_pct(current: &str, original: &str) -> Option<i64> {
    let cur = price_float(&Value::String(current.to_owned()), true)?;
    let orig = price_float(&Value::String(original.to_owned()), true)?;
    if cur >= orig {
        return None;
    }
    Some(((1.0 - cur / orig) * 100.0).round() as i64)
}

/// `compute_sale_discount`: `(percent, was_prompt_raw, was_completion_raw)`.
pub fn compute_sale_discount(
    prompt: &str,
    completion: &str,
    original: Option<&Value>,
) -> Option<(i64, String, String)> {
    let original_object = original.and_then(Value::as_object);
    let original_string = |key: &str| {
        original_object
            .and_then(|object| object.get(key))
            .filter(|value| !value.is_null())
            .map(|value| match value {
                Value::String(text) if !text.is_empty() => text.clone(),
                Value::String(_) => String::new(),
                other => other.to_string(),
            })
            .unwrap_or_default()
    };
    let was_prompt = original_string("prompt");
    let was_completion = original_string("completion");
    let prompt_zero = price_float(&Value::String(prompt.to_owned()), false) == Some(0.0);
    let completion_zero = matches!(
        price_float(&Value::String(completion.to_owned()), false),
        Some(0.0) | None
    );
    if prompt_zero && completion_zero {
        return Some((100, was_prompt, was_completion));
    }
    let original_object = original_object?;
    if was_prompt.is_empty() && was_completion.is_empty() {
        return None;
    }
    let _ = original_object;
    if let Some(pct) = sale_pct(prompt, &was_prompt)
        && pct >= 1
    {
        return Some((pct, was_prompt, was_completion));
    }
    if let Some(pct) = sale_pct(completion, &was_completion)
        && pct >= 1
    {
        return Some((pct, was_prompt, was_completion));
    }
    None
}

/// Format one pricing entry into the dashboard `pricing[model]` row shape.
pub fn pricing_row(entry: &PricingEntry, provider: &str) -> Value {
    let inp = if entry.prompt.is_empty() {
        String::new()
    } else {
        format_price_per_mtok(&entry.prompt)
    };
    let out = if entry.completion.is_empty() {
        String::new()
    } else {
        format_price_per_mtok(&entry.completion)
    };
    let cache = entry
        .input_cache_read
        .as_deref()
        .filter(|text| !text.is_empty())
        .map(format_price_per_mtok);
    let mut row = Map::new();
    row.insert("input".to_owned(), Value::String(inp.clone()));
    row.insert("output".to_owned(), Value::String(out.clone()));
    row.insert("cache".to_owned(), cache.map_or(Value::Null, Value::String));
    row.insert(
        "free".to_owned(),
        Value::Bool(inp == "free" && matches!(out.as_str(), "free" | "")),
    );
    if crate::catalog::normalize_provider(provider) == "nous" {
        let original = entry.original.clone().map(Value::Object);
        if let Some((discount, was_prompt, was_output)) =
            compute_sale_discount(&entry.prompt, &entry.completion, original.as_ref())
        {
            row.insert("discount_percent".to_owned(), json!(discount));
            if !was_prompt.is_empty() {
                row.insert(
                    "was_input".to_owned(),
                    Value::String(format_price_per_mtok(&was_prompt)),
                );
            }
            if !was_output.is_empty() {
                row.insert(
                    "was_output".to_owned(),
                    Value::String(format_price_per_mtok(&was_output)),
                );
            }
        }
    }
    Value::Object(row)
}

/// Build `{model: formatted pricing row}` for the models offered by a provider, merging live
/// catalog rows over models.dev rows (live wins when both know a model).
pub fn formatted_pricing_map_with_live(
    registry: &Value,
    provider: &str,
    models: &[String],
    config: Option<&Value>,
    live: Option<&BTreeMap<String, PricingEntry>>,
) -> Value {
    let mut raw = models_dev_pricing(registry, provider, config);
    if let Some(live) = live {
        for (model, entry) in live {
            raw.insert(model.clone(), entry.clone());
        }
    }
    let mut out = Map::new();
    for model in models {
        if let Some(entry) = raw.get(model) {
            out.insert(model.clone(), pricing_row(entry, provider));
        }
    }
    Value::Object(out)
}

/// Build `{model: formatted pricing row}` for the models offered by a provider.
pub fn formatted_pricing_map(
    registry: &Value,
    provider: &str,
    models: &[String],
    config: Option<&Value>,
) -> Value {
    formatted_pricing_map_with_live(registry, provider, models, config, None)
}

fn strip_v1(url: &str) -> &str {
    let trimmed = url.trim().trim_end_matches('/');
    trimmed.strip_suffix("/v1").unwrap_or(trimmed)
}

/// `_pricing_auth_fingerprint`: non-secret credential fingerprint cache-key suffix.
pub fn pricing_auth_fingerprint(api_key: &str) -> String {
    if api_key.trim().is_empty() {
        return String::new();
    }
    let digest = Sha256::digest(api_key.as_bytes());
    let hex: String = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{AUTH_KEY_PREFIX}{hex}")
}

/// `_pricing_entry` for tests/API consumers.
pub fn pricing_entry(payload: &Value, prompt_key: &str, completion_key: &str) -> PricingEntry {
    let object = payload.as_object();
    let text = |key: &str| {
        object
            .and_then(|object| object.get(key))
            .filter(|value| !value.is_null())
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default()
    };
    PricingEntry {
        prompt: text(prompt_key),
        completion: text(completion_key),
        input_cache_read: object
            .and_then(|object| object.get("input_cache_read"))
            .filter(|value| !value.is_null())
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            }),
        input_cache_write: object
            .and_then(|object| object.get("input_cache_write"))
            .filter(|value| !value.is_null())
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            }),
        ..PricingEntry::default()
    }
}

/// Shared cache identity for an endpoint scope + credential fingerprint (never the raw key).
pub(crate) fn pricing_cache_key(base_url: &str, api_key: &str) -> String {
    format!(
        "{}{}",
        strip_v1(base_url),
        pricing_auth_fingerprint(api_key)
    )
}

/// In-memory pricing catalog cache keyed by endpoint + credential fingerprint.
#[derive(Default)]
pub struct PricingCache {
    entries: Mutex<BTreeMap<String, PricingCacheEntry>>,
}

struct PricingCacheEntry {
    rows: BTreeMap<String, PricingEntry>,
    retry_after: Option<f64>,
    usage_basis: Option<UsageBasis>,
}

impl PricingCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn key(base_url: &str, api_key: &str) -> String {
        pricing_cache_key(base_url, api_key)
    }

    pub fn get(
        &self,
        base_url: &str,
        api_key: &str,
        now: f64,
    ) -> Option<BTreeMap<String, PricingEntry>> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = Self::key(base_url, api_key);
        let entry = entries.get(&key)?;
        if entry.retry_after.is_some_and(|deadline| now >= deadline) {
            entries.remove(&key);
            return None;
        }
        Some(entry.rows.clone())
    }

    /// Top-level catalog `usage_basis` kept with the entry; same freshness semantics as [`Self::get`].
    pub fn get_usage_basis(&self, base_url: &str, api_key: &str, now: f64) -> Option<UsageBasis> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = Self::key(base_url, api_key);
        let entry = entries.get(&key)?;
        if entry.retry_after.is_some_and(|deadline| now >= deadline) {
            entries.remove(&key);
            return None;
        }
        entry.usage_basis.clone()
    }

    pub fn store(
        &self,
        base_url: &str,
        api_key: &str,
        rows: BTreeMap<String, PricingEntry>,
        now: f64,
        ttl_seconds: Option<f64>,
    ) -> BTreeMap<String, PricingEntry> {
        self.store_with_usage_basis(base_url, api_key, rows, None, now, ttl_seconds)
    }

    /// Store rows together with the catalog's top-level `usage_basis` (Nous only). Replacing a
    /// catalog always replaces its basis too, so a malformed/absent field clears any stale one.
    pub fn store_with_usage_basis(
        &self,
        base_url: &str,
        api_key: &str,
        rows: BTreeMap<String, PricingEntry>,
        usage_basis: Option<UsageBasis>,
        now: f64,
        ttl_seconds: Option<f64>,
    ) -> BTreeMap<String, PricingEntry> {
        let key = Self::key(base_url, api_key);
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.retain(|_, entry| entry.retry_after.is_none_or(|deadline| now < deadline));
        let retry_after = if rows.is_empty() {
            Some(now + FAILED_CATALOG_TTL_SECONDS)
        } else {
            ttl_seconds.map(|ttl| now + ttl)
        };
        let retry = retry_after.filter(|deadline| deadline.is_finite());
        entries.insert(
            key,
            PricingCacheEntry {
                rows: rows.clone(),
                retry_after: retry,
                usage_basis,
            },
        );
        rows
    }

    /// `peek_cached_pricing`: cached rows for an endpoint, never fetches; authenticated entries
    /// take precedence over anonymous ones (newest first).
    pub fn peek(&self, base_url: &str, now: f64) -> BTreeMap<String, PricingEntry> {
        let root = strip_v1(base_url);
        let authed_prefix = format!("{root}{AUTH_KEY_PREFIX}");
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.retain(|_, entry| entry.retry_after.is_none_or(|deadline| now < deadline));
        for (key, entry) in entries.iter().rev() {
            if key.starts_with(&authed_prefix) && !entry.rows.is_empty() {
                return entry.rows.clone();
            }
        }
        entries
            .get(root)
            .map(|entry| entry.rows.clone())
            .unwrap_or_default()
    }

    /// Fetch-or-cache with an injected fetch callback (no network in this module).
    #[allow(clippy::too_many_arguments)]
    pub fn fetch_with(
        &self,
        base_url: &str,
        api_key: &str,
        now: f64,
        force_refresh: bool,
        ttl_seconds: Option<f64>,
        fetch: impl FnOnce() -> Option<Value>,
        prompt_key: &str,
        completion_key: &str,
        include_sale_original: bool,
    ) -> BTreeMap<String, PricingEntry> {
        if !force_refresh && let Some(cached) = self.get(base_url, api_key, now) {
            return cached;
        }
        let rows = fetch()
            .map(|payload| {
                parse_pricing_payload(&payload, prompt_key, completion_key, include_sale_original)
            })
            .unwrap_or_default();
        self.store(base_url, api_key, rows, now, ttl_seconds)
    }

    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

/// Selection-time warning payload (`SelectionWarning`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionWarning {
    pub kind: String,
    pub title: String,
    pub model: String,
    pub provider: String,
    pub message: String,
}

impl SelectionWarning {
    pub fn to_json(&self) -> Value {
        json!({
            "kind": self.kind,
            "title": self.title,
            "model": self.model,
            "provider": self.provider,
            "message": self.message,
        })
    }
}

fn format_money(value: Option<f64>) -> String {
    value.map_or_else(|| "unknown".to_owned(), |value| format!("${value:.2}/M"))
}

/// `expensive_model_warning`: known pricing above the input/output safety thresholds.
pub fn expensive_model_warning(
    model: &str,
    provider: &str,
    model_info: Option<&ModelInfo>,
) -> Option<SelectionWarning> {
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    let mut input_cost = None;
    let mut output_cost = None;
    let mut source = "";
    if let Some(info) = model_info
        && info.has_cost_data()
        && (info.provider_id.is_empty()
            || crate::capabilities::models_dev_id_for(provider)
                .is_none_or(|expected| info.provider_id.eq_ignore_ascii_case(expected)))
    {
        input_cost = Some(info.cost_input);
        output_cost = Some(info.cost_output);
        source = "models.dev";
    }
    let confusion = model.eq_ignore_ascii_case(GPT55_PRO_OPENROUTER_ID);
    let over_input = input_cost.is_some_and(|cost| cost > INPUT_COST_WARNING_THRESHOLD);
    let over_output = output_cost.is_some_and(|cost| cost > OUTPUT_COST_WARNING_THRESHOLD);
    if !over_input && !over_output && !confusion {
        return None;
    }
    let mut lines = vec![
        "!!! EXPENSIVE MODEL WARNING !!!".to_owned(),
        String::new(),
        format!("{model} has known pricing above Hermes' safety threshold."),
        format!("Input tokens: {}", format_money(input_cost)),
        format!("Output tokens: {}", format_money(output_cost)),
        "Threshold: more than $20/M input tokens or more than $100/M output tokens.".to_owned(),
    ];
    if !source.is_empty() {
        lines.push(format!("Pricing source: {source}."));
    }
    if confusion {
        lines.push("did you mean to select openai/gpt-5.5?".to_owned());
    }
    lines.push("Confirm only if you intend to use this model.".to_owned());
    Some(SelectionWarning {
        kind: "cost".to_owned(),
        title: "Expensive Model Warning".to_owned(),
        model: model.to_owned(),
        provider: provider.trim().to_owned(),
        message: lines.join("\n"),
    })
}

/// `data_training_warning`: Meta contributor tier trains on prompts.
pub fn data_training_warning(model: &str, provider: &str) -> Option<SelectionWarning> {
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    let lower = model.to_ascii_lowercase();
    let tokens: Vec<&str> = lower.split('-').collect();
    if !(lower.ends_with("-contributor") || tokens.contains(&"contributor")) {
        return None;
    }
    let message = [
        "!!! CONTRIBUTOR TIER — TRAINS ON YOUR DATA !!!",
        "",
        "This is Meta's contributor tier. Selecting it permits Meta to use your",
        "prompts and completions to train future Meta models.",
        "",
        "See current pricing and rate limits for the Meta Model API here:",
        "  https://dev.meta.ai/docs/pricing-rate-limits/",
        "",
        "It lowers the barrier to entry for prototyping, testing integrations, and",
        "scaling experiments where training on your data is acceptable. Do NOT use it",
        "for confidential, proprietary, personal, or otherwise sensitive data. For the",
        "same model with no training on your data, select the standard variant",
        "(without the -contributor suffix).",
        "",
        "Confirm only if training on your prompts and completions is acceptable.",
    ]
    .join("\n");
    Some(SelectionWarning {
        kind: "data_policy".to_owned(),
        title: "Data-Training Tier Warning".to_owned(),
        model: model.to_owned(),
        provider: provider.trim().to_owned(),
        message,
    })
}

/// Combined selection warning (cost, data policy). `None` in the common case.
pub fn combined_selection_warning(
    model: &str,
    provider: &str,
    model_info: Option<&ModelInfo>,
) -> Option<SelectionWarning> {
    let warnings: Vec<SelectionWarning> = [
        expensive_model_warning(model, provider, model_info),
        data_training_warning(model, provider),
    ]
    .into_iter()
    .flatten()
    .collect();
    match warnings.len() {
        0 => None,
        1 => warnings.into_iter().next(),
        _ => {
            let first = &warnings[0];
            Some(SelectionWarning {
                kind: "multiple".to_owned(),
                title: "Model Selection Warning".to_owned(),
                model: first.model.clone(),
                provider: first.provider.clone(),
                message: warnings
                    .iter()
                    .map(|warning| warning.message.clone())
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_matches_upstream_cases() {
        for (input, expected) in [
            ("0.000003", "$3.00"),
            ("0.00003", "$30.00"),
            ("0.00000015", "$0.15"),
            ("0.00018", "$180.00"),
            ("0", "free"),
            ("0.0", "free"),
            ("garbage", "?"),
            ("0.0000000018", "$0.0018"),
            ("0.000000001", "$0.001"),
            ("0.0000000049", "$0.0049"),
            ("0.000000005", "$0.005"),
            ("0.00000000001", "$0.00001"),
            ("0.00000001", "$0.01"),
        ] {
            assert_eq!(format_price_per_mtok(input), expected, "{input}");
        }
        assert_eq!(format_price_per_mtok(""), "?");
    }

    #[test]
    fn sale_discount_and_rows_match_upstream() {
        assert_eq!(
            compute_sale_discount("0", "0", None),
            Some((100, String::new(), String::new()))
        );
        assert_eq!(
            compute_sale_discount(
                "0",
                "0",
                Some(&json!({"prompt": "0.000002", "completion": "0.00001"}))
            ),
            Some((100, "0.000002".to_owned(), "0.00001".to_owned()))
        );
        assert_eq!(compute_sale_discount("0.000002", "0.00001", None), None);
        let entry = PricingEntry {
            prompt: "0.0000016".to_owned(),
            completion: "0.000008".to_owned(),
            input_cache_read: Some("0.00000016".to_owned()),
            original: Some(
                [
                    ("prompt".to_owned(), json!("0.000002")),
                    ("completion".to_owned(), json!("0.00001")),
                ]
                .into_iter()
                .collect(),
            ),
            ..PricingEntry::default()
        };
        let row = pricing_row(&entry, "nous");
        assert_eq!(row["input"], "$1.60");
        assert_eq!(row["output"], "$8.00");
        assert_eq!(row["cache"], "$0.16");
        assert_eq!(row["free"], false);
        assert_eq!(row["discount_percent"], 20);
        assert_eq!(row["was_input"], "$2.00");
        assert_eq!(row["was_output"], "$10.00");
        let free = pricing_row(
            &PricingEntry {
                prompt: "0".to_owned(),
                completion: "0".to_owned(),
                ..PricingEntry::default()
            },
            "nous",
        );
        assert_eq!(free["free"], true);
        assert_eq!(free["input"], "free");
        assert_eq!(free["discount_percent"], 100);
    }

    #[test]
    fn cache_keys_credentials_and_expires_failures() {
        let cache = PricingCache::new();
        let payload = json!({"data": [{"id": "a/b", "pricing": {"prompt": "0.000002", "completion": "0.00001"}}]});
        let first = cache.fetch_with(
            "https://example.test/v1",
            "tok-a",
            100.0,
            false,
            None,
            || Some(payload.clone()),
            "prompt",
            "completion",
            false,
        );
        assert!(first.contains_key("a/b"));
        let blocked = cache.fetch_with(
            "https://example.test/v1",
            "tok-b",
            100.0,
            false,
            None,
            || None,
            "prompt",
            "completion",
            false,
        );
        assert!(blocked.is_empty());
        // Failed fetch is cached until the failure TTL passes.
        assert!(
            cache
                .get("https://example.test/v1", "tok-b", 150.0)
                .is_some()
        );
        assert!(
            cache
                .get("https://example.test/v1", "tok-b", 221.0)
                .is_none()
        );
        // Peek prefers authenticated entry, accepts /v1 suffix, never fetches.
        let peek = cache.peek("https://example.test", 150.0);
        assert!(peek.contains_key("a/b"));
        assert!(!format!("{:?}", pricing_auth_fingerprint("tok-a")).contains("tok-a"));
    }

    #[test]
    fn usage_basis_sanitizes_display_text_and_tracks_cache_entry_freshness() {
        assert_eq!(
            sanitize_display_text("base/m\x1b]0;pwned\x07", DISPLAY_TEXT_MAX),
            "base/m"
        );
        assert_eq!(
            sanitize_display_text("\x1b[31mBase\r\nModel\u{e0041}", DISPLAY_TEXT_MAX),
            "Base Model"
        );
        assert_eq!(
            sanitize_display_text("Model\x1b[2J A\x07", DISPLAY_TEXT_MAX),
            "Model A"
        );
        assert_eq!(sanitize_display_text("\x1b[0m\x07", DISPLAY_TEXT_MAX), "");
        let capped = sanitize_display_text(&"N".repeat(500), DISPLAY_TEXT_MAX);
        assert_eq!(capped.chars().count(), 64);
        assert!(capped.ends_with('…'));

        // Flag sequence tags stay; other invisible tags are stripped.
        assert_eq!(
            sanitize_display_text(
                "flag \u{1F3F4}\u{e0067}\u{e0062}\u{e007f}",
                DISPLAY_TEXT_MAX
            ),
            "flag \u{1F3F4}\u{e0067}\u{e0062}\u{e007f}"
        );
        assert!(sanitize_display_text("x\u{e0041}y", DISPLAY_TEXT_MAX) == "xy");

        assert_eq!(
            sanitize_usage_basis(&json!({"model_id": " base/m ", "name": "Base Model"})),
            Some(UsageBasis {
                model_id: "base/m".to_owned(),
                name: "Base Model".to_owned(),
            })
        );
        assert_eq!(
            sanitize_usage_basis(&json!({"model_id": "base/m"})),
            Some(UsageBasis {
                model_id: "base/m".to_owned(),
                name: "base/m".to_owned(),
            })
        );
        assert_eq!(
            sanitize_usage_basis(&json!({
                "model_id": "base/m\x1b]0;pwned\x07",
                "name": "\x1b[31mBase\r\nModel\u{e0041}"
            })),
            Some(UsageBasis {
                model_id: "base/m".to_owned(),
                name: "Base Model".to_owned(),
            })
        );
        for bad in [
            json!(null),
            json!("base/m"),
            json!({"model_id": ""}),
            json!({"model_id": "\x1b[0m \x07"}),
            json!({"model_id": 7}),
        ] {
            assert!(sanitize_usage_basis(&bad).is_none(), "{bad}");
        }

        let cache = PricingCache::new();
        let rows = parse_pricing_payload(
            &json!({"data": [{"id": "a/m", "pricing": {"prompt": "0.000001"}}]}),
            "prompt",
            "completion",
            true,
        );
        let basis = UsageBasis {
            model_id: "base/m".to_owned(),
            name: "Base Model".to_owned(),
        };
        cache.store_with_usage_basis(
            "https://nous.test/v1",
            "tok",
            rows,
            Some(basis.clone()),
            100.0,
            Some(300.0),
        );
        assert_eq!(
            cache.get_usage_basis("https://nous.test", "tok", 101.0),
            Some(basis)
        );
        assert!(
            cache
                .get_usage_basis("https://nous.test", "other", 101.0)
                .is_none()
        );
        assert!(
            cache
                .get_usage_basis("https://nous.test", "tok", 401.0)
                .is_none()
        );
        // Replacing the catalog without a basis clears the old one.
        cache.store(
            "https://nous.test/v1",
            "tok",
            BTreeMap::new(),
            500.0,
            Some(300.0),
        );
        assert!(
            cache
                .get_usage_basis("https://nous.test", "tok", 501.0)
                .is_none()
        );
    }

    #[test]
    fn guards_fire_only_on_known_dangerous_models() {
        let expensive = ModelInfo {
            id: "m".to_owned(),
            name: "m".to_owned(),
            family: String::new(),
            provider_id: "openai".to_owned(),
            reasoning: false,
            tool_call: true,
            attachment: false,
            temperature: false,
            structured_output: false,
            open_weights: false,
            input_modalities: vec![],
            output_modalities: vec![],
            context_window: 0,
            max_output: 0,
            max_input: None,
            cost_input: 25.0,
            cost_output: 10.0,
            cost_cache_read: None,
            cost_cache_write: None,
            knowledge_cutoff: String::new(),
            release_date: String::new(),
            status: String::new(),
            interleaved: Value::Bool(false),
        };
        let warning = expensive_model_warning("m", "openai", Some(&expensive)).unwrap();
        assert_eq!(warning.kind, "cost");
        assert!(warning.message.contains("$25.00/M"));
        assert!(expensive_model_warning("m", "anthropic", Some(&expensive)).is_none());
        assert!(expensive_model_warning(GPT55_PRO_OPENROUTER_ID, "openrouter", None).is_some());
        assert_eq!(
            data_training_warning("muse-contributor", "meta-ai")
                .unwrap()
                .kind,
            "data_policy"
        );
        assert!(data_training_warning("muse-spark", "meta-ai").is_none());
        let combined = combined_selection_warning("muse-contributor", "openai", Some(&expensive));
        assert_eq!(combined.unwrap().kind, "multiple");
    }
}
