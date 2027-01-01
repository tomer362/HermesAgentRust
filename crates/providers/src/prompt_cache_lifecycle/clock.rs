//! Prompt-cache clock (`agent/prompt_cache_clock.py`): until when this session's cached prefix
//! stays warm, per route and API spec (Anthropic `cache_control` markers vs OpenAI automatic cache).

use std::collections::BTreeMap;
use std::path::Path;

use hermes_config::model::CacheTtlCeilings;
use hermes_config::providers::normalize_route_base_url;
use hermes_contracts::TokenUsage;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::prompt_cache::{
    TTL_SECONDS_1H, TTL_SECONDS_5M, TTL_SECONDS_12H, TTL_SECONDS_30M, route_ttl_ceiling,
    ttl_seconds,
};
use crate::prompt_cache_lifecycle::routes;

pub const PROVEN: &str = "proven";
pub const DECLARED: &str = "declared";
pub const ASSUMED: &str = "assumed";
pub const UNKNOWN: &str = "unknown";
const CONFIDENCE_ORDER: [&str; 4] = [UNKNOWN, ASSUMED, DECLARED, PROVEN];
const OPENAI_READ_FLOOR: &str = "30m";

fn confidence_rank(confidence: &str) -> usize {
    CONFIDENCE_ORDER
        .iter()
        .position(|value| *value == confidence)
        .unwrap_or(0)
}

/// What one request payload asks of the cache, stamped with its send time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AttemptFacts {
    pub sent_at: f64,
    pub marker_ttl: Option<String>,
    pub openai_ttl: Option<String>,
    pub retention: Option<String>,
    /// True for a keep-alive replay.
    #[serde(default)]
    pub replay: bool,
}

fn wire_field<'a>(payload: &'a Value, key: &str) -> Option<&'a Value> {
    payload
        .get(key)
        .or_else(|| payload.get("extra_body").and_then(|extra| extra.get(key)))
}

fn block_marker_ttls(block: &Value, out: &mut Vec<String>) {
    let Some(object) = block.as_object() else {
        return;
    };
    let mut inspect = |part: &Value| {
        if let Some(marker) = part.get("cache_control").and_then(Value::as_object) {
            let ttl = marker
                .get("ttl")
                .and_then(Value::as_str)
                .unwrap_or("5m")
                .to_owned();
            out.push(ttl);
        }
    };
    inspect(block);
    if let Some(content) = object.get("content").and_then(Value::as_array) {
        for part in content {
            inspect(part);
        }
    }
}

/// Shortest `cache_control` TTL on the wire, or `None` when the request has no marker.
pub fn marker_ttl(payload: &Value) -> Option<String> {
    let list_field = |key: &str| {
        payload
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let messages = list_field("messages");
    let tools = list_field("tools");
    let system = list_field("system");
    let mut found = Vec::new();
    let mut blocks: Vec<&Value> = Vec::new();
    blocks.extend(system.iter());
    blocks.extend(messages.iter().take(2));
    let skip = messages.len().saturating_sub(4);
    blocks.extend(messages.iter().skip(skip));
    if let Some(last) = tools.last() {
        blocks.push(last);
    }
    for block in blocks {
        block_marker_ttls(block, &mut found);
    }
    found.into_iter().min_by(|a, b| {
        ttl_seconds(a)
            .unwrap_or(0.0)
            .partial_cmp(&ttl_seconds(b).unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    })
}

/// `attempt_facts`: what one request payload asks of the cache.
pub fn attempt_facts(payload: &Value, now: f64) -> AttemptFacts {
    let options = wire_field(payload, "prompt_cache_options");
    AttemptFacts {
        sent_at: now,
        marker_ttl: marker_ttl(payload),
        openai_ttl: options
            .and_then(|value| value.get("ttl"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        retention: wire_field(payload, "prompt_cache_retention")
            .and_then(Value::as_str)
            .map(str::to_owned),
        replay: false,
    }
}

/// `(provider, normalized base_url, model)` route identity.
pub type Route = (String, String, String);

/// What identifies the prompt and route the session's next request uses: session id, durable
/// context generation, this process's rewrite count and the display route.
pub type ContextWitness = (String, Option<u64>, u64, Route);

pub fn route_key(provider: &str, base_url: &str, model: &str) -> Route {
    (
        provider.to_owned(),
        normalize_route_base_url(base_url),
        model.to_owned(),
    )
}

/// The cache state after the latest successful attempt that touched it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CacheEvent {
    pub route: Route,
    pub destination: Route,
    pub route_class: String,
    pub requested_ttl: Option<String>,
    pub sent_at: f64,
    pub read_tokens: u64,
    pub write_tokens: u64,
    pub tier: Option<String>,
    pub confidence: String,
    pub reason: String,
    #[serde(default)]
    pub coverage: BTreeMap<String, f64>,
    pub guaranteed_until: Option<f64>,
    pub estimated_until: Option<f64>,
    #[serde(default)]
    pub session_id: String,
    pub generation: Option<u64>,
    pub upstream: Option<String>,
}

/// The live answer consumers read.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CacheWindow {
    pub guaranteed_until: Option<f64>,
    pub estimated_until: Option<f64>,
    pub tier: Option<String>,
    pub confidence: String,
    pub reason: String,
    pub refreshed_at: Option<f64>,
    #[serde(default)]
    pub coverage: BTreeMap<String, f64>,
}

impl CacheWindow {
    fn unknown(reason: &str, event: Option<&CacheEvent>) -> Self {
        Self {
            guaranteed_until: None,
            estimated_until: None,
            tier: None,
            confidence: UNKNOWN.into(),
            reason: reason.to_owned(),
            refreshed_at: event.map(|event| event.sent_at),
            coverage: BTreeMap::new(),
        }
    }
}

pub fn event_to_json(event: &CacheEvent) -> String {
    serde_json::to_string(event).unwrap_or_default()
}

pub fn event_from_json(raw: &str) -> Option<CacheEvent> {
    let mut event: CacheEvent = serde_json::from_str(raw).ok()?;
    // Legacy per-vendor route classes are the API spec they were sent on.
    if matches!(
        event.route_class.as_str(),
        "openai_ttl" | "openai_retention" | "implicit"
    ) {
        event.route_class = "openai_spec".into();
    } else if matches!(
        event.route_class.as_str(),
        "route_ceiling" | "anthropic_native" | "openrouter_claude" | "anthropic_gateway"
    ) {
        event.route_class = "anthropic_spec".into();
    }
    Some(event)
}

struct Verdict {
    tiers: Vec<String>,
    confidence: String,
    reason: String,
}

fn written_tiers(usage: &TokenUsage) -> Vec<String> {
    let mut tiers = Vec::new();
    let one_hour = usage.cache_write_1h_tokens.min(usage.cache_write_tokens);
    let five_minute = usage.cache_write_tokens.saturating_sub(one_hour);
    if five_minute > 0 {
        tiers.push("5m".to_owned());
    }
    if one_hour > 0 {
        tiers.push("1h".to_owned());
    }
    tiers.sort_by(|a, b| {
        ttl_seconds(a)
            .unwrap_or(0.0)
            .partial_cmp(&ttl_seconds(b).unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    tiers
}

fn anthropic_verdict(
    requested: Option<&str>,
    usage: &TokenUsage,
    ceiling: Option<&str>,
) -> Verdict {
    let proven = written_tiers(usage);
    let (tiers, confidence, reason) = if !proven.is_empty() {
        (proven, PROVEN, "anthropic_usage_split")
    } else {
        (
            vec![requested.unwrap_or("5m").to_owned()],
            DECLARED,
            "anthropic_requested",
        )
    };
    let Some(ceiling) = ceiling.filter(|ceiling| ttl_seconds(ceiling).is_some()) else {
        return Verdict {
            tiers,
            confidence: confidence.into(),
            reason: reason.into(),
        };
    };
    let ceiling_seconds = ttl_seconds(ceiling).unwrap_or(TTL_SECONDS_5M);
    if tiers
        .iter()
        .all(|tier| ttl_seconds(tier).unwrap_or(0.0) <= ceiling_seconds)
    {
        let reason = if confidence == PROVEN {
            reason.to_owned()
        } else {
            format!("route_ceiling_{ceiling}")
        };
        return Verdict {
            tiers,
            confidence: confidence.into(),
            reason,
        };
    }
    let mut clamped: Vec<String> = tiers
        .into_iter()
        .map(|tier| {
            if ttl_seconds(&tier).unwrap_or(f64::INFINITY) <= ceiling_seconds {
                tier
            } else {
                ceiling.to_owned()
            }
        })
        .collect();
    clamped.sort_by(|a, b| {
        ttl_seconds(a)
            .unwrap_or(0.0)
            .partial_cmp(&ttl_seconds(b).unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    clamped.dedup();
    Verdict {
        tiers: clamped,
        confidence: DECLARED.into(),
        reason: format!("route_ceiling_{ceiling}"),
    }
}

fn openai_verdict(usage: &TokenUsage) -> Verdict {
    let proven = written_tiers(usage);
    if !proven.is_empty() {
        Verdict {
            tiers: proven,
            confidence: PROVEN.into(),
            reason: "openai_write_tier".into(),
        }
    } else {
        Verdict {
            tiers: vec![OPENAI_READ_FLOOR.into()],
            confidence: DECLARED.into(),
            reason: "openai_spec_30m".into(),
        }
    }
}

fn classify_route(has_markers: bool) -> &'static str {
    if has_markers {
        "anthropic_spec"
    } else {
        "openai_spec"
    }
}

fn fold_coverage(
    previous: Option<&CacheEvent>,
    verdict: &Verdict,
    route_class: &str,
    at: f64,
    read: u64,
    write: u64,
) -> (BTreeMap<String, f64>, bool) {
    let mut coverage = BTreeMap::new();
    if read > 0
        && let Some(previous) = previous
    {
        for (tier, deadline) in &previous.coverage {
            let Some(seconds) = ttl_seconds(tier) else {
                continue;
            };
            if *deadline <= at {
                continue;
            }
            let refreshed = if route_class == "anthropic_spec" {
                at + seconds
            } else {
                deadline.max(at + TTL_SECONDS_30M)
            };
            coverage.insert(tier.clone(), refreshed);
        }
    }
    let carried = !coverage.is_empty();
    if write > 0 || !carried {
        for tier in &verdict.tiers {
            let Some(seconds) = ttl_seconds(tier) else {
                continue;
            };
            let deadline = at + seconds;
            coverage
                .entry(tier.clone())
                .and_modify(|existing| *existing = existing.min(deadline))
                .or_insert(deadline);
        }
    }
    (coverage, carried)
}

fn is_local_endpoint(base_url: &str) -> bool {
    let Some(host) = crate::registry::base_url_hostname(base_url) else {
        return false;
    };
    if host == "localhost" || host == "::1" || host == "0.0.0.0" {
        return true;
    }
    if host.starts_with("127.") || host.ends_with(".local") {
        return true;
    }
    let octets: Vec<u8> = host
        .split('.')
        .filter_map(|part| part.parse::<u8>().ok())
        .collect();
    if octets.len() == 4 {
        let (a, b) = (octets[0], octets[1]);
        return a == 10 || (a == 192 && b == 168) || (a == 172 && (16..=31).contains(&b));
    }
    false
}

fn estimate_end(
    coverage: &BTreeMap<String, f64>,
    base_url: &str,
    retention: Option<&str>,
    at: f64,
    previous: Option<&CacheEvent>,
    carried: bool,
) -> Option<f64> {
    if coverage.is_empty() {
        return None;
    }
    if is_local_endpoint(base_url) {
        return None;
    }
    let mut estimated = coverage.values().copied().fold(f64::NEG_INFINITY, f64::max);
    if retention == Some("24h") {
        estimated = estimated.max(at + 86_400.0);
    }
    if carried
        && let Some(previous) = previous
        && let Some(previous_end) = previous.estimated_until
    {
        estimated = estimated.max(previous_end);
    }
    Some(estimated)
}

/// Inputs to fold one response into the clock.
pub struct RecordInput<'a> {
    pub provider: &'a str,
    pub base_url: &'a str,
    pub model: &'a str,
    pub usage: &'a TokenUsage,
    pub attempt: AttemptFacts,
    pub session_id: &'a str,
    pub generation: Option<u64>,
    pub upstream: Option<&'a str>,
    pub now: f64,
}

/// Fold one response into the cache clock. Returns `None` when the response touched no cache.
pub fn record_cache_response(
    previous: Option<&CacheEvent>,
    input: RecordInput<'_>,
    ceiling_config: Option<&CacheTtlCeilings>,
    route_store: Option<&Path>,
) -> Option<CacheEvent> {
    let read = input.usage.cache_read_tokens;
    let write = input.usage.cache_write_tokens;
    if read + write == 0 {
        return None;
    }
    let has_markers = input.attempt.marker_ttl.is_some();
    let route_class = classify_route(has_markers);
    let requested = input
        .attempt
        .marker_ttl
        .clone()
        .or_else(|| input.attempt.openai_ttl.clone());
    let ceilings = ceaseless_default();
    let ceilings = ceiling_config.unwrap_or(&ceilings);
    let ceiling = route_ttl_ceiling(Some(input.provider), input.base_url, ceilings);
    let ceiling_text = match ceiling {
        Some(hermes_config::model::CacheTtl::FiveMinutes) => Some("5m"),
        Some(hermes_config::model::CacheTtl::OneHour) => Some("1h"),
        _ => None,
    };
    let verdict = if route_class == "anthropic_spec" {
        anthropic_verdict(requested.as_deref(), input.usage, ceiling_text)
    } else {
        openai_verdict(input.usage)
    };
    let destination = route_key(input.provider, input.base_url, input.model);
    let mut previous = previous.cloned();
    if let Some(prev) = &previous
        && (prev.destination != destination || prev.route_class != route_class)
    {
        previous = None;
    }
    let previous = previous.as_ref();
    let at = input.attempt.sent_at;
    if let Some(store) = route_store {
        let gap = previous.map(|prev| at - prev.sent_at);
        let tier_s = previous.and_then(|prev| prev.tier.as_deref().and_then(ttl_seconds));
        let upstream_switched = previous.is_some_and(|prev| {
            prev.upstream
                .as_deref()
                .zip(input.upstream)
                .is_some_and(|(a, b)| a != b)
        });
        if !upstream_switched {
            routes::observe_at(
                store,
                input.provider,
                input.base_url,
                input.model,
                has_markers,
                read,
                write,
                gap,
                tier_s,
                input.now,
                input.attempt.replay,
                input.session_id,
            );
        }
    }
    let (coverage, carried) = fold_coverage(previous, &verdict, route_class, at, read, write);
    let mut guaranteed = coverage.values().copied().reduce(f64::min);
    let estimated = estimate_end(
        &coverage,
        input.base_url,
        input.attempt.retention.as_deref(),
        at,
        previous,
        carried,
    );
    if let (Some(guaranteed_value), Some(estimated_value)) = (guaranteed, estimated) {
        guaranteed = Some(guaranteed_value.min(estimated_value));
    }
    let (confidence, reason) = match (carried, previous) {
        (true, Some(previous)) if write == 0 => {
            (previous.confidence.clone(), previous.reason.clone())
        }
        (true, Some(previous)) => {
            let confidence =
                if confidence_rank(&verdict.confidence) <= confidence_rank(&previous.confidence) {
                    verdict.confidence.clone()
                } else {
                    previous.confidence.clone()
                };
            (confidence, verdict.reason.clone())
        }
        _ => (verdict.confidence.clone(), verdict.reason.clone()),
    };
    let tier = coverage
        .iter()
        .min_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(tier, _)| tier.clone());
    Some(CacheEvent {
        route: destination.clone(),
        destination,
        route_class: route_class.into(),
        requested_ttl: requested,
        sent_at: at,
        read_tokens: read,
        write_tokens: write,
        tier,
        confidence: if coverage.is_empty() {
            UNKNOWN.into()
        } else {
            confidence
        },
        reason,
        coverage,
        guaranteed_until: guaranteed,
        estimated_until: estimated,
        session_id: input.session_id.to_owned(),
        generation: input.generation,
        upstream: input.upstream.map(str::to_owned),
    })
}

fn ceaseless_default() -> CacheTtlCeilings {
    CacheTtlCeilings::new()
}

/// The tier a request's writes go to once sent, from its payload under the route rule and ceiling.
pub fn requested_cache_tier(
    payload: &Value,
    provider: &str,
    base_url: &str,
    ceilings: Option<&CacheTtlCeilings>,
) -> Option<String> {
    let facts = attempt_facts(payload, 0.0);
    let empty = ceaseless_default();
    let ceiling = route_ttl_ceiling(Some(provider), base_url, ceilings.unwrap_or(&empty));
    let ceiling_text = match ceiling {
        Some(hermes_config::model::CacheTtl::FiveMinutes) => Some("5m"),
        Some(hermes_config::model::CacheTtl::OneHour) => Some("1h"),
        _ => None,
    };
    if facts.marker_ttl.is_some() {
        let verdict = anthropic_verdict(
            facts.marker_ttl.as_deref(),
            &TokenUsage::default(),
            ceiling_text,
        );
        if verdict.confidence == DECLARED {
            verdict.tiers.last().cloned()
        } else {
            None
        }
    } else {
        let verdict = openai_verdict(&TokenUsage {
            cache_write_tokens: 1,
            ..TokenUsage::default()
        });
        verdict.tiers.last().cloned()
    }
}

/// Current cache window for a route/session, or `None` when the session never touched a cache.
/// A route/session/generation change invalidates it (`route_changed`, `session_rotated`, `compacted`).
pub fn cache_window(
    event: Option<&CacheEvent>,
    route: Option<&Route>,
    session_id: &str,
    generation: Option<u64>,
) -> Option<CacheWindow> {
    let event = event?;
    let invalid = if !event.session_id.is_empty() && event.session_id != session_id {
        Some("session_rotated")
    } else if generation.is_some() && event.generation != generation {
        Some("compacted")
    } else if route.is_some_and(|route| *route != event.route) {
        Some("route_changed")
    } else {
        None
    };
    if let Some(reason) = invalid {
        return Some(CacheWindow::unknown(reason, Some(event)));
    }
    if event.confidence == UNKNOWN
        || (event.estimated_until.is_none() && event.guaranteed_until.is_none())
    {
        return Some(CacheWindow::unknown(&event.reason, Some(event)));
    }
    Some(CacheWindow {
        guaranteed_until: event.guaranteed_until,
        estimated_until: event.estimated_until,
        tier: event.tier.clone(),
        confidence: event.confidence.clone(),
        reason: event.reason.clone(),
        refreshed_at: Some(event.sent_at),
        coverage: event.coverage.clone(),
    })
}

pub fn cache_certainly_warm(window: Option<&CacheWindow>, now: f64) -> bool {
    window
        .and_then(|window| window.guaranteed_until)
        .is_some_and(|end| now < end)
}

pub fn cache_certainly_cold(window: Option<&CacheWindow>, now: f64) -> bool {
    let Some(window) = window else {
        return false;
    };
    if window.confidence == UNKNOWN {
        return false;
    }
    window.estimated_until.is_some_and(|end| now >= end)
}

/// `response_upstream`: a gateway-named upstream or the family prefix of the response id.
pub fn response_upstream(response: &Value) -> Option<String> {
    if let Some(value) = response.get("provider").and_then(Value::as_str)
        && !value.is_empty()
    {
        return Some(value.to_owned());
    }
    let id = response.get("id").and_then(Value::as_str)?;
    let family: String = id.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    (!family.is_empty()).then_some(family)
}

pub fn upstream_switched(before: Option<&str>, after: Option<&str>) -> bool {
    before.zip(after).is_some_and(|(a, b)| a != b)
}

/// `cache_window_payload`: the JSON shape surfaces carry (`PromptCacheWindow` contract).
pub fn cache_window_payload(
    window: Option<&CacheWindow>,
    learned: Option<&str>,
    tier_pending: bool,
    warming_off: bool,
) -> Option<Value> {
    let window = window?;
    let mut value = serde_json::to_value(window).ok()?;
    value["warming_off"] = serde_json::json!(warming_off);
    value["learned"] = serde_json::json!(learned);
    value["tier_pending"] = serde_json::json!(tier_pending);
    Some(value)
}

/// Optional agentless display context for [`stored_cache_window_payload_with`].
#[derive(Clone, Debug, Default)]
pub struct StoredWindowOptions<'a> {
    pub learned: Option<&'a str>,
    /// `cache_ttl: auto` on a human-paced source (adaptive tier state).
    pub adaptive_auto: bool,
    /// Keep-alive warming is disabled for this session's route (`warming_off` suffix).
    pub warming_off: bool,
    pub now: Option<f64>,
    pub route_store: Option<&'a Path>,
}

/// `stored_cache_window` / `cache_window_payload` for a session with no live agent, from its
/// saved column, checked against the session's persisted `(provider, base_url, model)` route.
pub fn stored_cache_window_payload(
    raw_clock: Option<&str>,
    session_id: &str,
    generation: Option<u64>,
    saved_route: Option<&Route>,
    learned: Option<&str>,
    now: Option<f64>,
) -> Option<Value> {
    stored_cache_window_payload_with(
        raw_clock,
        session_id,
        generation,
        saved_route,
        StoredWindowOptions {
            learned,
            now,
            ..StoredWindowOptions::default()
        },
    )
}

/// Agentless projection with `learned`/`tier_pending`/`warming_off` flags reconstructed from the
/// session route store, profile cache tier policy and current warming state.
pub fn stored_cache_window_payload_with(
    raw_clock: Option<&str>,
    session_id: &str,
    generation: Option<u64>,
    saved_route: Option<&Route>,
    options: StoredWindowOptions<'_>,
) -> Option<Value> {
    let raw_clock = raw_clock?;
    let event = event_from_json(raw_clock)?;
    let window = cache_window(Some(&event), saved_route, session_id, generation)?;
    let tier_s = window.tier.as_deref().and_then(ttl_seconds);
    let learned = options.learned.map(str::to_owned).or_else(|| {
        let route = &event.route;
        let store = options
            .route_store
            .map(Path::to_path_buf)
            .or_else(routes::default_path)?;
        let rule = routes::rule_for_at(
            &store,
            &route.0,
            &route.1,
            &route.2,
            event.route_class == "anthropic_spec",
            tier_s,
            options.now.unwrap_or_else(routes::now_seconds),
        );
        routes::display_rule(rule.as_deref())
    });
    let tier_pending = options.adaptive_auto
        && event.requested_ttl.as_deref() == Some("5m")
        && !super::tier::session_upgraded(Some(session_id), Some(&event));
    cache_window_payload(
        Some(&window),
        learned.as_deref(),
        tier_pending,
        options.warming_off,
    )
}

fn poetry_duration(seconds: f64) -> String {
    let seconds = seconds.max(0.0) as u64;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    let secs = seconds % 60;
    if minutes < 60 {
        return if secs == 0 {
            format!("{minutes}m")
        } else {
            format!("{minutes}m {secs}s")
        };
    }
    let hours = minutes / 60;
    let rem_minutes = minutes % 60;
    if rem_minutes == 0 {
        format!("{hours}h")
    } else {
        format!("{hours}h {rem_minutes}m")
    }
}

fn local_clock_hhmm(timestamp: f64) -> String {
    chrono::DateTime::from_timestamp(timestamp as i64, 0)
        .map(|stamp| {
            stamp
                .with_timezone(&chrono::Local)
                .format("%H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "?".to_owned())
}

/// `render_prompt_cache_line`: one `/context` line — warm until the guaranteed end, maybe warm
/// until the estimated end, expired (only past the estimated end) and how long ago, or unknown.
pub fn render_prompt_cache_line(window: Option<&Value>, now: f64) -> Option<String> {
    let window = window.filter(|value| value.is_object())?;
    let confidence = window
        .get("confidence")
        .and_then(Value::as_str)
        .unwrap_or(UNKNOWN);
    let reason = window.get("reason").and_then(Value::as_str).unwrap_or("");
    let tier = window.get("tier").and_then(Value::as_str).unwrap_or("");
    let confidence_label = match confidence {
        PROVEN => "proven",
        DECLARED => "declared",
        ASSUMED => "assumed",
        _ => "unknown",
    };
    let estimated = window.get("estimated_until").and_then(Value::as_f64);
    let guaranteed = window.get("guaranteed_until").and_then(Value::as_f64);
    let definitely_warm = guaranteed.is_some_and(|end| now < end);
    let mut line = if confidence == UNKNOWN || (estimated.is_none() && !definitely_warm) {
        let unknown_line = match reason {
            "session_rotated" | "compacted" | "route_changed" => {
                "Prompt cache: unknown (the route, session or context changed since the last cached request)."
            }
            "codex_app_server" => {
                "Prompt cache: unknown (this runtime sets its own cache options, which Hermes cannot observe)."
            }
            "storage_unavailable" => "Prompt cache: unknown (the session store could not be read).",
            _ => "Prompt cache: unknown (this provider does not publish its cache retention).",
        };
        unknown_line.to_owned()
    } else if let Some(end) = guaranteed.filter(|end| now < *end) {
        format!(
            "Prompt cache: warm until {} ({} left; {tier}, {confidence_label}).",
            local_clock_hhmm(end),
            poetry_duration(end - now)
        )
    } else if let Some(end) = estimated.filter(|end| now < *end) {
        format!(
            "Prompt cache: may still be warm until {} (at most {} more; {tier}, {confidence_label}).",
            local_clock_hhmm(end),
            poetry_duration(end - now)
        )
    } else {
        let end = estimated.unwrap_or(0.0);
        format!(
            "Prompt cache: expired {} ago ({tier}, {confidence_label}); the next message re-processes the full prompt.",
            poetry_duration(now - end)
        )
    };
    if window.get("tier_pending").and_then(Value::as_bool) == Some(true) {
        line.push_str(" Tier: 5m until the 5-minute cache first expires, then 1h.");
    }
    if let Some(learned) = window.get("learned").and_then(Value::as_str) {
        line.push_str(&format!(" Learned: {learned}."));
    }
    if window.get("warming_off").and_then(Value::as_bool) == Some(true) {
        line.push_str(" Keep-alives: off (missed twice).");
    }
    Some(line)
}

/// Prompt-cache state carried on a session.
#[derive(Clone, Debug, Default)]
pub struct CacheClock {
    pub event: Option<CacheEvent>,
    pub compression_mark: u64,
    pub restored: bool,
}

impl CacheClock {
    pub fn window(
        &self,
        route: Option<&Route>,
        session_id: &str,
        generation: Option<u64>,
        compression_count: u64,
    ) -> Option<CacheWindow> {
        if self.event.is_some()
            && generation.is_none()
            && self.compression_mark != compression_count
        {
            return Some(CacheWindow::unknown("compacted", self.event.as_ref()));
        }
        cache_window(self.event.as_ref(), route, session_id, generation)
    }

    pub fn record(
        &mut self,
        input: RecordInput<'_>,
        ceilings: Option<&CacheTtlCeilings>,
        route_store: Option<&Path>,
    ) -> Option<&CacheEvent> {
        let event = record_cache_response(self.event.as_ref(), input, ceilings, route_store)?;
        self.compression_mark = 0;
        self.restored = true;
        self.event = Some(event);
        self.event.as_ref()
    }

    pub fn invalidate_unknown(&mut self, reason: &str, sent_at: f64) {
        let route = self
            .event
            .as_ref()
            .map(|event| event.route.clone())
            .unwrap_or_default();
        self.event = Some(CacheEvent {
            route: route.clone(),
            destination: route,
            route_class: "unobserved".into(),
            requested_ttl: None,
            sent_at,
            read_tokens: 0,
            write_tokens: 0,
            tier: None,
            confidence: UNKNOWN.into(),
            reason: reason.into(),
            coverage: BTreeMap::new(),
            guaranteed_until: None,
            estimated_until: None,
            session_id: self
                .event
                .as_ref()
                .map(|event| event.session_id.clone())
                .unwrap_or_default(),
            generation: self.event.as_ref().and_then(|event| event.generation),
            upstream: None,
        });
        self.restored = true;
    }
}

/// Constants mirrored for tests and callers.
pub const _TTL_5M: f64 = TTL_SECONDS_5M;
pub const _TTL_1H: f64 = TTL_SECONDS_1H;
pub const _TTL_12H: f64 = TTL_SECONDS_12H;
pub const _TTL_30M: f64 = TTL_SECONDS_30M;
