#![forbid(unsafe_code)]

//! Public request-policy seam tests: profile resolution, LM Studio option parsing and cache,
//! Router catalog-declared effort vocabularies, default headers and request trace events.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use hermes_providers::probes::{PROBE_TTL, ProbeCache, parse_lmstudio_reasoning_options};
use hermes_providers::request_policy::{
    ProviderRequestContext, ReasoningRequest, build_request_plan, clear_router_efforts,
    declared_efforts, default_headers, parse_router_efforts, router_supported_efforts,
    seed_router_efforts, set_router_efforts,
};
use hermes_providers::request_trace::RequestTrace;
use serde_json::json;

#[test]
fn profile_resolution_and_deepseek_plan_are_public() {
    let reasoning = ReasoningRequest::from_parts(Some(true), Some("xhigh"));
    let ctx = ProviderRequestContext {
        provider: Some("deepseek-chat"),
        base_url: "https://api.deepseek.com/v1",
        model: "deepseek-v4-pro",
        reasoning: Some(&reasoning),
        ..Default::default()
    };
    let plan = build_request_plan(&ctx);
    assert_eq!(plan.profile.as_deref(), Some("deepseek"));
    assert_eq!(plan.extra_body["thinking"], json!({"type": "enabled"}));
    assert_eq!(plan.top_level["reasoning_effort"], "max");
}

#[test]
fn lmstudio_probe_cache_keeps_definitive_answers_and_expires_unknown() {
    let cache: ProbeCache<Vec<String>> =
        ProbeCache::new(PROBE_TTL, |options: &Vec<String>| !options.is_empty());
    let payload = json!({"models": [{"id": "m", "capabilities": {"reasoning": {"allowed_options": ["off", "on"]}}}]});
    let parsed = parse_lmstudio_reasoning_options(&payload, "m");
    assert_eq!(parsed, vec!["off".to_owned(), "on".to_owned()]);
    let now = Instant::now();
    cache.store("m", "http://h/v1", parsed.clone(), now);
    assert_eq!(
        cache.get("m", "http://h/v1", now + Duration::from_secs(1)),
        Some(parsed)
    );
}

#[test]
fn router_catalog_seeds_and_clamps_via_public_api() {
    clear_router_efforts();
    let parsed = parse_router_efforts(&[
        json!({"id": "grok-4.6", "router": {"capabilities": {"reasoning": {
            "supported": true, "efforts": [{"value": "low"}, {"value": "high"}]
        }}}}),
        json!({"id": "mini", "router": {"capabilities": {"reasoning": {"supported": false, "efforts": []}}}}),
    ])
    .unwrap();
    assert_eq!(parsed["mini"], Vec::<String>::new());
    set_router_efforts(BTreeMap::from([(
        "m".to_owned(),
        vec!["low".to_owned(), "high".to_owned()],
    )]));
    assert_eq!(router_supported_efforts("m").unwrap(), vec!["low", "high"]);
    let _ = seed_router_efforts(&json!({"data": [
        {"id": "r", "router": {"capabilities": {"reasoning": {"supported": true, "efforts": [{"value": "medium"}]}}}}
    ]}))
    .unwrap();
    assert_eq!(
        declared_efforts(Some("router"), "https://api.router.com/v1", "r", None).unwrap(),
        vec!["medium"]
    );
    clear_router_efforts();
}

#[test]
fn default_headers_and_trace_events_are_public() {
    let headers = default_headers(Some("fireworks"), "https://api.fireworks.ai/inference/v1");
    assert!(
        headers
            .iter()
            .any(|(name, value)| name == "HTTP-Referer" && value.contains("hermes-agent"))
    );
    let trace = RequestTrace::new();
    trace.record(
        "chat_completions",
        Some("deepseek".into()),
        "deepseek-v4-pro",
        "https://api.deepseek.com/v1",
        &json!({"model": "deepseek-v4-pro", "thinking": {"type": "enabled"}}),
    );
    assert_eq!(trace.events()[0].profile.as_deref(), Some("deepseek"));
    assert_eq!(trace.bodies()[0]["thinking"]["type"], "enabled");
}
