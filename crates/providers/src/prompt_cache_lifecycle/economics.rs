//! What a keep-alive costs against the rewrite it prevents (`agent/prompt_cache_lifecycle/economics.py`).

/// Smallest documented cacheable prefix (Anthropic/OpenAI/Qwen all 1,024 tokens).
pub const MIN_CACHEABLE_PREFIX_TOKENS: u64 = 1024;

/// Rates in USD per million tokens, plus an optional per-request fee.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PricingRates {
    pub input_cost_per_million: Option<f64>,
    pub output_cost_per_million: Option<f64>,
    pub cache_read_cost_per_million: Option<f64>,
    pub cache_write_cost_per_million: Option<f64>,
    pub request_cost: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CacheWarmingDecision {
    pub warm_cost: f64,
    pub miss_cost: f64,
    pub expected_savings: f64,
    pub economics_available: bool,
    pub action: &'static str,
    pub within_miss: bool,
}

impl CacheWarmingDecision {
    pub fn stop_reason(&self) -> &'static str {
        if !self.economics_available {
            "cache economics unavailable"
        } else if !self.within_miss {
            "refreshes would cost more than the cache write they prevent"
        } else {
            "a refresh would cost more than the cache write it prevents"
        }
    }
}

fn per_token(rate: Option<f64>) -> f64 {
    rate.unwrap_or(0.0) / 1_000_000.0
}

/// Price one refresh against the miss it prevents.
pub fn evaluate_economics(
    pricing: &PricingRates,
    cached_tokens: u64,
    uncached_tokens: u64,
    spent_usd: f64,
    observed_warm_usd: f64,
    output_tokens: u64,
) -> CacheWarmingDecision {
    let read = per_token(pricing.cache_read_cost_per_million);
    let write = per_token(pricing.cache_write_cost_per_million);
    let input = per_token(pricing.input_cost_per_million);
    let output = per_token(pricing.output_cost_per_million);
    let fee = pricing.request_cost.unwrap_or(0.0);
    let cached = cached_tokens as f64;
    let uncached = uncached_tokens as f64;
    let tail_cost = uncached * input;
    let hit_cost = cached * read;
    let miss_full = cached * if write > 0.0 { write } else { input };
    let warm_cost =
        (hit_cost + tail_cost + output_tokens as f64 * output + fee).max(observed_warm_usd);
    let miss_cost = (miss_full - hit_cost).max(0.0);
    let mut economics_available = cached_tokens > 0 && (hit_cost > 0.0 || miss_full > 0.0);
    let expected = miss_cost - warm_cost;
    let within_miss = spent_usd + warm_cost <= miss_cost;
    economics_available = economics_available && cached_tokens >= MIN_CACHEABLE_PREFIX_TOKENS;
    let action = if economics_available && within_miss && expected > 0.0 {
        "warm"
    } else {
        "stop"
    };
    CacheWarmingDecision {
        warm_cost,
        miss_cost,
        expected_savings: expected,
        economics_available,
        action,
        within_miss,
    }
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn cheap_read_against_rewrite_is_warmed() {
        let decision = evaluate_economics(&opus(), 100_000, 0, 0.0, 0.0, 1);
        assert!((decision.warm_cost - 0.050_025).abs() < 1e-9);
        assert!((decision.miss_cost - 0.575).abs() < 1e-9);
        assert_eq!(decision.action, "warm");
    }

    #[test]
    fn uncached_tail_priced_at_input_rate_stops() {
        let decision = evaluate_economics(&opus(), 10_000, 110_000, 0.0, 0.0, 1);
        assert!((decision.warm_cost - (10_000.0 * 0.5e-6 + 110_000.0 * 5e-6 + 25e-6)).abs() < 1e-9);
        assert_eq!(decision.action, "stop");
    }

    #[test]
    fn prefix_below_minimum_and_request_fee_stop() {
        assert!(!evaluate_economics(&opus(), 900, 0, 0.0, 0.0, 1).economics_available);
        let mut with_fee = opus();
        with_fee.request_cost = Some(5.0);
        let decision = evaluate_economics(&with_fee, 120_000, 3, 0.0, 0.0, 1);
        assert_eq!(decision.action, "stop");
        assert!(!decision.within_miss);
        assert_eq!(
            decision.stop_reason(),
            "refreshes would cost more than the cache write they prevent"
        );
    }
}
