use std::collections::BTreeMap;

use hermes_contracts::TokenUsage;
use serde_json::{Value, json};

use super::clock::{
    CacheEvent, RecordInput, attempt_facts, cache_certainly_cold, cache_certainly_warm,
    cache_window, record_cache_response,
};
use super::economics::PricingRates;
use super::routes;
use super::warmer::{PromptCacheWarmer, WarmConfig, WarmResponse, cache_warming_delay_s};
use super::*;

fn opus() -> PricingRates {
    PricingRates {
        input_cost_per_million: Some(5.0),
        output_cost_per_million: Some(25.0),
        cache_read_cost_per_million: Some(0.5),
        cache_write_cost_per_million: Some(6.25),
        request_cost: None,
    }
}

fn request(ttl: Option<&str>) -> Value {
    let marker = match ttl {
        Some(ttl) => json!({"type": "ephemeral", "ttl": ttl}),
        None => json!({"type": "ephemeral"}),
    };
    json!({
        "model": "claude-opus-4-7",
        "max_tokens": 8192,
        "stream": true,
        "system": [{"type": "text", "text": "sys", "cache_control": marker}],
        "tools": [{"name": "terminal", "input_schema": {"type": "object"}}],
        "messages": [{"role": "user", "content": [{"type": "text", "text": "hi", "cache_control": marker}]}],
    })
}

fn usage(input: u64, output: u64, read: u64, write: u64) -> TokenUsage {
    TokenUsage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: read,
        cache_write_tokens: write,
        ..TokenUsage::default()
    }
}

fn warm_config() -> WarmConfig {
    WarmConfig {
        provider: "anthropic".into(),
        base_url: "https://api.anthropic.com".into(),
        model: "claude-opus-4-7".into(),
        api_mode: "anthropic_messages".into(),
        session_id: "s".into(),
        source: Some("cli".into()),
        use_prompt_caching: true,
        compression_enabled: true,
        context_tokens: 150_000,
        threshold_tokens: 200_000,
        summary_target_ratio: 0.2,
        pricing: Some(opus()),
        ceilings: Default::default(),
        ..WarmConfig::default()
    }
}

fn record(
    warmer: &mut PromptCacheWarmer,
    payload: &Value,
    usage: &TokenUsage,
    sent_at: f64,
    now: f64,
    upstream: Option<&str>,
) -> Option<CacheEvent> {
    let attempt = attempt_facts(payload, sent_at);
    let config = warmer.config.clone();
    let event = record_cache_response(
        warmer.clock.event.as_ref(),
        RecordInput {
            provider: &config.provider,
            base_url: &config.base_url,
            model: &config.model,
            usage,
            attempt,
            session_id: &config.session_id,
            generation: config.generation,
            upstream,
            now,
        },
        Some(&config.ceilings),
        config.store_path.as_deref(),
    );
    warmer.clock.event = event.clone();
    warmer.clock.restored = true;
    event
}

fn write_response() -> WarmResponse {
    WarmResponse {
        usage: Some(TokenUsage {
            input_tokens: 50,
            output_tokens: 30,
            cache_read_tokens: 0,
            cache_write_tokens: 119_950,
            cache_write_1h_tokens: 0,
            reasoning_tokens: 0,
            ..TokenUsage::default()
        }),
        upstream: None,
    }
}

fn hit_response() -> WarmResponse {
    WarmResponse {
        usage: Some(usage(3, 1, 119_997, 0)),
        upstream: None,
    }
}

fn send_hit(_payload: &Value) -> Result<WarmResponse, String> {
    Ok(hit_response())
}

fn arm(warmer: &mut PromptCacheWarmer, payload: &Value, now: f64) -> Result<(), String> {
    record(warmer, payload, &usage(50, 30, 0, 119_950), now, now, None);
    warmer.start(payload, &write_response(), now)
}

#[test]
fn routes_learn_no_cache_write_on_hit_and_lifetimes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache").join("prompt_cache_routes.json");
    let nous = "https://inference-api.nousresearch.com/v1";
    let t0 = 1_000_000.0;
    let obs = |model: &str,
               explicit: bool,
               read: u64,
               write: u64,
               gap: f64,
               tier: f64,
               replay: bool,
               session: &str| {
        routes::observe_at(
            &path,
            "nous",
            nous,
            model,
            explicit,
            read,
            write,
            Some(gap),
            Some(tier),
            t0,
            replay,
            session,
        );
    };
    // No-cache: two write-only samples from two sessions.
    obs(
        "openai/gpt-5.6-luna",
        true,
        0,
        6013,
        10.0,
        3600.0,
        false,
        "s1",
    );
    assert_eq!(
        routes::rule_for_at(
            &path,
            "nous",
            nous,
            "openai/gpt-5.6-luna",
            true,
            Some(3600.0),
            t0
        ),
        None
    );
    obs(
        "openai/gpt-5.6-luna",
        true,
        0,
        6013,
        10.0,
        3600.0,
        false,
        "s2",
    );
    assert_eq!(
        routes::rule_for_at(
            &path,
            "nous",
            nous,
            "openai/gpt-5.6-luna",
            true,
            Some(3600.0),
            t0
        )
        .as_deref(),
        Some("no-cache")
    );
    assert!(path.is_file());

    // Write-on-hit: unchanged replays that write as much as they read, from two sessions.
    for session in ["a", "b"] {
        obs(
            "google/gemini-3.5-flash",
            true,
            8582,
            8582,
            10.0,
            3600.0,
            true,
            session,
        );
    }
    assert_eq!(
        routes::rule_for_at(
            &path,
            "nous",
            nous,
            "google/gemini-3.5-flash",
            true,
            Some(3600.0),
            t0
        )
        .as_deref(),
        Some("write-on-hit")
    );
    // Ordinary tool rounds that read and wrote the same prove nothing without replay.
    obs("openai/gpt-6", true, 8582, 8582, 10.0, 3600.0, false, "a");
    obs("openai/gpt-6", true, 8582, 8582, 10.0, 3600.0, false, "b");
    assert_eq!(
        routes::rule_for_at(&path, "nous", nous, "openai/gpt-6", true, Some(3600.0), t0),
        None
    );

    // Two early misses after a hit learn the lifetime (never past the tier).
    obs(
        "qwen/qwen3.7-max",
        false,
        28_800,
        0,
        2.0,
        1800.0,
        false,
        "a",
    );
    obs("qwen/qwen3.7-max", false, 0, 0, 240.0, 1800.0, false, "b");
    assert_eq!(
        routes::rule_for_at(
            &path,
            "nous",
            nous,
            "qwen/qwen3.7-max",
            false,
            Some(1800.0),
            t0
        ),
        None
    );
    obs("qwen/qwen3.7-max", false, 0, 0, 300.0, 1800.0, false, "c");
    assert_eq!(
        routes::rule_for_at(
            &path,
            "nous",
            nous,
            "qwen/qwen3.7-max",
            false,
            Some(1800.0),
            t0
        )
        .as_deref(),
        Some("lifetime:240")
    );

    // Too-short learned lifetime is "short-lived".
    obs("qwen/qwen3.5", false, 20_000, 0, 2.0, 1800.0, false, "a");
    obs("qwen/qwen3.5", false, 0, 0, 40.0, 1800.0, false, "b");
    obs("qwen/qwen3.5", false, 0, 0, 45.0, 1800.0, false, "c");
    assert_eq!(
        routes::rule_for_at(&path, "nous", nous, "qwen/qwen3.5", false, Some(1800.0), t0)
            .as_deref(),
        Some("short-lived")
    );

    // Facts expire after seven days.
    assert!(
        routes::rule_for_at(
            &path,
            "nous",
            nous,
            "openai/gpt-5.6-luna",
            true,
            Some(3600.0),
            t0 + routes::EXPIRY_SECONDS + 1.0
        )
        .is_none()
    );
}

#[test]
fn route_learned_lifetime_shortens_the_warmer_window() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routes.json");
    let nous = "https://inference-api.nousresearch.com/v1";
    let t0 = 1_000_000.0;
    routes::observe_at(
        &path,
        "nous",
        nous,
        "qwen",
        false,
        28_800,
        0,
        Some(2.0),
        Some(1800.0),
        t0,
        false,
        "a",
    );
    for (gap, session) in [(240.0, "b"), (300.0, "c")] {
        routes::observe_at(
            &path,
            "nous",
            nous,
            "qwen",
            false,
            0,
            0,
            Some(gap),
            Some(1800.0),
            t0,
            false,
            session,
        );
    }
    let mut config = warm_config();
    config.session_id = "route-learn".into();
    config.provider = "nous".into();
    config.base_url = nous.into();
    config.model = "qwen".into();
    config.api_mode = "chat_completions".into();
    config.use_prompt_caching = false;
    config.store_path = Some(path.clone());
    let mut warmer = PromptCacheWarmer::new(config);
    let payload = json!({
        "model": "qwen",
        "max_tokens": 8192,
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}],
    });
    let response = WarmResponse {
        usage: Some(usage(50, 30, 28_800, 0)),
        upstream: None,
    };
    assert_eq!(
        routes::warming_rule_at(&path, "nous", nous, "qwen", false, Some(1800.0), Some(t0))
            .as_deref(),
        Some("lifetime:240")
    );
    record(
        &mut warmer,
        &payload,
        &usage(50, 30, 28_800, 0),
        t0,
        t0,
        None,
    );
    warmer.start(&payload, &response, t0).unwrap();
    let run = warmer.run.as_ref().unwrap();
    // The learned 240 s lifetime shortens the 30m automatic window's refresh deadline.
    assert_eq!(run.ttl_s, 240.0);
    let _ = BTreeMap::<String, f64>::new();
}

#[test]
fn clock_proves_tiers_and_renews_on_reads() {
    let config = warm_config();
    let mut clock = clock::CacheClock::default();
    let payload = request(Some("1h"));
    let sent = 1000.0;
    let one_hour = TokenUsage {
        input_tokens: 5,
        output_tokens: 1,
        cache_read_tokens: 0,
        cache_write_tokens: 4096,
        cache_write_1h_tokens: 4096,
        reasoning_tokens: 0,
        ..TokenUsage::default()
    };
    let event = record_cache_response(
        None,
        RecordInput {
            provider: "anthropic",
            base_url: "https://api.anthropic.com",
            model: "claude-sonnet-4-6",
            usage: &one_hour,
            attempt: attempt_facts(&payload, sent),
            session_id: "s",
            generation: None,
            upstream: None,
            now: sent,
        },
        Some(&config.ceilings),
        None,
    )
    .unwrap();
    clock.event = Some(event);
    let route = clock::route_key(
        "anthropic",
        "https://api.anthropic.com",
        "claude-sonnet-4-6",
    );
    let window = cache_window(clock.event.as_ref(), Some(&route), "s", None).unwrap();
    assert_eq!(
        (
            window.tier.as_deref(),
            window.confidence.as_str(),
            window.guaranteed_until,
            window.estimated_until
        ),
        (Some("1h"), "proven", Some(4600.0), Some(4600.0))
    );
    // A read restarts the 1h tier.
    let read = usage(5, 1, 4096, 0);
    let event = record_cache_response(
        clock.event.as_ref(),
        RecordInput {
            provider: "anthropic",
            base_url: "https://api.anthropic.com",
            model: "claude-sonnet-4-6",
            usage: &read,
            attempt: attempt_facts(&payload, 2000.0),
            session_id: "s",
            generation: None,
            upstream: None,
            now: 2000.0,
        },
        Some(&config.ceilings),
        None,
    )
    .unwrap();
    clock.event = Some(event);
    let window = cache_window(clock.event.as_ref(), Some(&route), "s", None).unwrap();
    assert_eq!(window.guaranteed_until, Some(5600.0));
    // A route switch, session rotation or compaction makes it unknown.
    let other = clock::route_key("anthropic", "https://proxy.example", "claude-sonnet-4-6");
    assert_eq!(
        cache_window(clock.event.as_ref(), Some(&other), "s", None)
            .unwrap()
            .reason,
        "route_changed"
    );
    assert_eq!(
        cache_window(clock.event.as_ref(), Some(&route), "other", None)
            .unwrap()
            .reason,
        "session_rotated"
    );
    assert_eq!(
        cache_window(clock.event.as_ref(), Some(&route), "s", Some(1))
            .unwrap()
            .reason,
        "compacted"
    );
    // Trailing slash is the same endpoint.
    let same = clock::route_key(
        "anthropic",
        "https://api.anthropic.com/",
        "claude-sonnet-4-6",
    );
    assert_eq!(
        cache_window(clock.event.as_ref(), Some(&same), "s", None)
            .unwrap()
            .confidence,
        "proven"
    );
}

#[test]
fn openai_spec_holds_thirty_minutes_renewed_by_a_read() {
    let config = warm_config();
    let mut event = None;
    let payload = json!({"messages": [{"role": "user", "content": "hi"}]});
    let read = usage(4000, 2, 3000, 0);
    for sent in [1000.0, 2000.0] {
        event = record_cache_response(
            event.as_ref(),
            RecordInput {
                provider: "deepseek",
                base_url: "https://api.deepseek.com/v1",
                model: "deepseek-v4",
                usage: &read,
                attempt: attempt_facts(&payload, sent),
                session_id: "s",
                generation: None,
                upstream: None,
                now: sent,
            },
            Some(&config.ceilings),
            None,
        );
    }
    let route = clock::route_key("deepseek", "https://api.deepseek.com/v1", "deepseek-v4");
    let window = cache_window(event.as_ref(), Some(&route), "s", None).unwrap();
    assert_eq!(window.tier.as_deref(), Some("30m"));
    assert_eq!(window.confidence, "declared");
    assert_eq!(window.guaranteed_until, Some(3800.0));
    assert!(cache_certainly_warm(Some(&window), 3799.0));
    assert!(cache_certainly_cold(Some(&window), 3800.0));
}

#[test]
fn warmer_replays_the_original_request_capped_at_one_token_and_accounts_it() {
    let mut config = warm_config();
    config.session_id = "replay-test".into();
    let mut warmer = PromptCacheWarmer::new(config);
    let payload = request(None);
    arm(&mut warmer, &payload, 1000.0).unwrap();
    let run = warmer.run.as_ref().unwrap();
    assert_eq!(run.ttl_s, 300.0);
    assert_eq!(run.deadline_at - run.next_warm_at, 50.0);
    let armed_at = warmer.run.as_ref().unwrap().next_warm_at;
    // The loop mutates message dicts in place before the next request; the replay keeps the copy.
    let mut mutated = payload.clone();
    mutated["messages"][0]["content"][0]
        .as_object_mut()
        .unwrap()
        .remove("cache_control");
    let mut sent = None;
    warmer
        .fire(armed_at, |replay| {
            sent = Some(replay.clone());
            Ok(hit_response())
        })
        .unwrap();
    let sent = sent.unwrap();
    assert_eq!(sent["max_tokens"], 1);
    assert!(sent.get("stream").is_none());
    assert_eq!(sent["system"], payload["system"]);
    assert_eq!(sent["tools"], payload["tools"]);
    assert_eq!(sent["messages"], payload["messages"]);
    assert_eq!(warmer.budget.as_ref().unwrap().used, 1);
    assert!(warmer.budget.as_ref().unwrap().spent_usd > 0.0);
    // A read restarted the clock at the refresh time and scheduled the next refresh.
    let run = warmer.run.as_ref().unwrap();
    assert_eq!(run.deadline_at, armed_at + 300.0);
    assert_eq!(warmer.run.as_ref().unwrap().next_warm_at, armed_at + 250.0);
}

#[test]
fn warmer_budget_is_three_idle_keep_alives_then_compaction_edge() {
    let mut config = warm_config();
    config.session_id = "budget-test".into();
    let mut warmer = PromptCacheWarmer::new(config);
    let payload = request(Some("1h"));
    let t0 = 1000.0;
    let one_hour = TokenUsage {
        input_tokens: 50,
        output_tokens: 30,
        cache_write_tokens: 119_950,
        cache_write_1h_tokens: 119_950,
        ..TokenUsage::default()
    };
    record(&mut warmer, &payload, &one_hour, t0, t0, None);
    warmer
        .start(
            &payload,
            &WarmResponse {
                usage: Some(one_hour),
                upstream: None,
            },
            t0,
        )
        .unwrap();
    assert_eq!(warmer.run.as_ref().unwrap().ttl_s, 3600.0);
    for _ in 0..WARM_BUDGET {
        let now = warmer.run.as_ref().unwrap().next_warm_at;
        warmer.fire(now, send_hit).unwrap();
    }
    assert!(warmer.run.is_none());
    assert_eq!(warmer.inactive_reason, "warm budget spent");
    let due_at = warmer.spent.as_ref().unwrap().due_at;
    assert_eq!(warmer.edge_decision(false, due_at - 1.0).compact, "not_yet");
    assert_eq!(warmer.edge_decision(false, due_at).compact, "due");
    assert_eq!(warmer.claim_edge(false, due_at), Some("compact"));
    assert_eq!(
        warmer.edge_decision(false, due_at + 60.0).compact,
        "compacted_this_stretch"
    );
    // No further keep-alive after the compaction claim.
    assert!(warmer.claim_edge(false, due_at + 60.0).is_none());
}

#[test]
fn two_real_misses_end_warming_and_a_new_turn_does_not_rearm() {
    let mut config = warm_config();
    config.session_id = "miss-test".into();
    let mut warmer = PromptCacheWarmer::new(config);
    let payload = request(Some("1h"));
    let t0 = 1000.0;
    record(
        &mut warmer,
        &payload,
        &usage(50, 30, 0, 119_950),
        t0,
        t0,
        None,
    );
    warmer.start(&payload, &write_response(), t0).unwrap();
    let miss = |_payload: &Value| {
        Ok(WarmResponse {
            usage: Some(usage(3, 1, 0, 119_950)),
            upstream: None,
        })
    };
    let now = warmer.run.as_ref().unwrap().next_warm_at;
    warmer.fire(now, miss).unwrap(); // first real miss is retried
    assert!(warmer.run.is_some());
    let now = warmer.run.as_ref().unwrap().next_warm_at;
    let err = warmer.fire(now, miss).unwrap_err();
    assert!(err.starts_with("cache refresh missed"));
    assert!(warmer.warming_disabled());
    // A new user message does not re-arm warming on the missed route.
    warmer.user_turn += 1;
    record(
        &mut warmer,
        &payload,
        &usage(50, 30, 0, 119_950),
        now + 10.0,
        now + 10.0,
        None,
    );
    let err = warmer
        .start(&payload, &write_response(), now + 10.0)
        .unwrap_err();
    assert_eq!(err, WARMING_DISABLED);
    // A model switch is a different cache and warms afresh.
    warmer.config.model = "claude-sonnet-4-6".into();
    warmer.user_turn += 1;
    let payload2 = {
        let mut copy = payload.clone();
        copy["model"] = json!("claude-sonnet-4-6");
        copy
    };
    // The old clock is invalid on the new model route.
    assert_eq!(
        warmer.window(now + 20.0).map(|w| w.reason).as_deref(),
        Some("route_changed")
    );
    assert!(!warmer.warming_disabled());
    let _ = payload2;
}

#[test]
fn warming_disabled_for_session_matches_only_the_missed_route() {
    let mut config = warm_config();
    config.session_id = "miss-query-test".into();
    let mut warmer = PromptCacheWarmer::new(config);
    let payload = request(Some("1h"));
    let t0 = 1000.0;
    record(
        &mut warmer,
        &payload,
        &usage(50, 30, 0, 119_950),
        t0,
        t0,
        None,
    );
    warmer.start(&payload, &write_response(), t0).unwrap();
    let miss = |_payload: &Value| {
        Ok(WarmResponse {
            usage: Some(usage(3, 1, 0, 119_950)),
            upstream: None,
        })
    };
    let now = warmer.run.as_ref().unwrap().next_warm_at;
    warmer.fire(now, miss).unwrap();
    let now = warmer.run.as_ref().unwrap().next_warm_at;
    assert!(warmer.fire(now, miss).is_err());
    assert!(warmer.warming_disabled());
    assert!(warming_disabled_for_session(
        "miss-query-test",
        "anthropic",
        "https://api.anthropic.com",
        "claude-opus-4-7",
    ));
    assert!(!warming_disabled_for_session(
        "miss-query-test",
        "anthropic",
        "https://api.anthropic.com",
        "claude-sonnet-4-6",
    ));
    assert!(!warming_disabled_for_session(
        "other-session",
        "anthropic",
        "https://api.anthropic.com",
        "claude-opus-4-7",
    ));
}

#[test]
fn running_tool_keeps_warming_past_the_idle_budget_bounded_by_one_rewrite() {
    let mut config = warm_config();
    config.session_id = "tool-test".into();
    config.executing_tools = true;
    let mut warmer = PromptCacheWarmer::new(config);
    let payload = request(Some("1h"));
    let t0 = 1000.0;
    let one_hour = TokenUsage {
        input_tokens: 50,
        output_tokens: 30,
        cache_write_tokens: 119_950,
        cache_write_1h_tokens: 119_950,
        ..TokenUsage::default()
    };
    record(&mut warmer, &payload, &one_hour, t0, t0, None);
    warmer
        .start(
            &payload,
            &WarmResponse {
                usage: Some(one_hour),
                upstream: None,
            },
            t0,
        )
        .unwrap();
    let mut sent = 0;
    while warmer.run.is_some() && sent < 100 {
        let now = warmer.run.as_ref().unwrap().next_warm_at;
        if warmer.fire(now, send_hit).is_err() {
            break;
        }
        sent += 1;
    }
    assert!(sent > WARM_BUDGET as usize);
    assert_eq!(warmer.budget.as_ref().map_or(0, |budget| budget.used), 0);
    let decision = warmer.last_decision.as_ref().unwrap();
    assert!(
        sent as f64 * decision.warm_cost <= decision.miss_cost + 1e-9
            && (sent as f64 + 1.0) * decision.warm_cost > decision.miss_cost - 1e-9
    );
}

#[test]
fn refusal_cases_and_output_caps() {
    let payload = request(None);
    for (mutate, expected) in [
        (
            Box::new(|config: &mut WarmConfig| config.skip_warming = true)
                as Box<dyn FnOnce(&mut WarmConfig)>,
            "the parent agent keeps this prefix warm",
        ),
        (
            Box::new(|config: &mut WarmConfig| config.api_mode = "codex_responses".into()),
            "only Anthropic Messages and Chat Completions requests are warmed",
        ),
        (
            Box::new(|config: &mut WarmConfig| config.cache_disabled = true),
            "prompt caching disabled",
        ),
    ] {
        let mut config = warm_config();
        mutate(&mut config);
        let mut warmer = PromptCacheWarmer::new(config);
        record(
            &mut warmer,
            &payload,
            &usage(50, 30, 0, 119_950),
            1000.0,
            1000.0,
            None,
        );
        let err = warmer
            .start(&payload, &write_response(), 1000.0)
            .unwrap_err();
        assert_eq!(err, expected);
    }
    let mut budget_thinking = request(None);
    budget_thinking["thinking"] = json!({"type": "enabled", "budget_tokens": 2048});
    let mut refusal_config = warm_config();
    refusal_config.session_id = "refusal-test".into();
    let mut warmer = PromptCacheWarmer::new(refusal_config);
    record(
        &mut warmer,
        &budget_thinking,
        &usage(50, 30, 0, 119_950),
        1000.0,
        1000.0,
        None,
    );
    assert_eq!(
        warmer
            .start(&budget_thinking, &write_response(), 1000.0)
            .unwrap_err(),
        "request cannot be replayed safely (budget thinking)"
    );
    assert_eq!(cache_warming_delay_s(300.0), Some(250.0));
    assert_eq!(cache_warming_delay_s(3600.0), Some(3000.0));
    assert_eq!(cache_warming_delay_s(12.0), Some(2.0));
    assert_eq!(cache_warming_delay_s(10.0), None);
}

fn _b_tree_check() {
    let _: BTreeMap<String, f64> = BTreeMap::new();
}
