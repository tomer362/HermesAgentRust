//! Per-call cost estimation: the bundled subset of upstream `agent.usage_pricing`.
//!
//! Rates are USD per million tokens stored as integer thousandths of a dollar so the
//! arithmetic is exact (upstream uses `Decimal`). The bundled official-docs snapshot covers the
//! Anthropic, OpenAI, Google, DeepSeek, Bedrock, Fireworks and MiniMax routes, plus Anthropic
//! fast-mode and OpenAI served-tier rate cards. Every other route prices as `unknown`.

use hermes_contracts::{ServiceTier, TokenUsage};

/// GPT-6.2 launch Ultrafast discount expiry (2027-03-01 08:00 UTC).
const GPT62_ULTRAFAST_DISCOUNT_END: f64 = 1_803_888_000.0;

/// What the model adapter bills against. `provider` may be empty when only a URL is known.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BillingRoute {
    pub provider: String,
    pub model: String,
    pub base_url: String,
}

/// One session-level usage delta: the counters, the route and the priced cost.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageRecord {
    pub usage: TokenUsage,
    pub model: Option<String>,
    pub billing_provider: Option<String>,
    pub billing_base_url: Option<String>,
    pub billing_mode: Option<String>,
    pub estimated_cost_usd: Option<f64>,
    pub actual_cost_usd: Option<f64>,
    pub cost_status: Option<String>,
    pub cost_source: Option<String>,
    pub pricing_version: Option<String>,
}

#[derive(Clone, Copy, Debug)]
struct Tier {
    threshold: u64,
    input: u64,
    output: u64,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    input: u64,
    output: u64,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
    /// Whole-request rates once the prompt exceeds the threshold (Google semantics).
    above: Option<Tier>,
    version: &'static str,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CostResult {
    pub amount_usd: Option<f64>,
    pub status: &'static str,
    pub source: &'static str,
    pub pricing_version: Option<&'static str>,
}

impl CostResult {
    fn unknown() -> Self {
        Self::unknown_with_source("none")
    }

    fn unknown_with_source(source: &'static str) -> Self {
        Self {
            amount_usd: None,
            status: "unknown",
            source,
            pricing_version: None,
        }
    }
}

/// `"3.125"` to 3125 thousandths. The bundled tables only use up to three decimals.
const fn milli(text: &str) -> u64 {
    let bytes = text.as_bytes();
    let mut whole = 0;
    let mut fraction = 0;
    let mut digits = 0;
    let mut seen_dot = false;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'.' {
            seen_dot = true;
        } else if seen_dot {
            if digits < 3 {
                fraction = fraction * 10 + (byte - b'0') as u64;
                digits += 1;
            }
        } else {
            whole = whole * 10 + (byte - b'0') as u64;
        }
        index += 1;
    }
    while digits < 3 {
        fraction *= 10;
        digits += 1;
    }
    whole * 1000 + fraction
}

const fn four(rates: (&str, &str, &str, &str), version: &'static str) -> Entry {
    Entry {
        input: milli(rates.0),
        output: milli(rates.1),
        cache_read: Some(milli(rates.2)),
        cache_write: Some(milli(rates.3)),
        above: None,
        version,
    }
}

const fn three(input: &str, output: &str, read: &str, version: &'static str) -> Entry {
    Entry {
        input: milli(input),
        output: milli(output),
        cache_read: Some(milli(read)),
        cache_write: None,
        above: None,
        version,
    }
}

const fn basic(input: &str, output: &str, version: &'static str) -> Entry {
    Entry {
        input: milli(input),
        output: milli(output),
        cache_read: None,
        cache_write: None,
        above: None,
        version,
    }
}

const fn tiered(
    rates: (&str, &str, &str, &str),
    threshold: u64,
    above_rates: (&str, &str, &str, &str),
    version: &'static str,
) -> Entry {
    Entry {
        above: Some(Tier {
            threshold,
            input: milli(above_rates.0),
            output: milli(above_rates.1),
            cache_read: Some(milli(above_rates.2)),
            cache_write: Some(milli(above_rates.3)),
        }),
        ..four(rates, version)
    }
}

const OPUS: (&str, &str, &str, &str) = ("5.00", "25.00", "0.50", "6.25");
const SONNET: (&str, &str, &str, &str) = ("3.00", "15.00", "0.30", "3.75");
const OPUS_5_5: (&str, &str, &str, &str) = ("4.00", "20.00", "0.20", "5.00");
const FABLE_5_2: (&str, &str, &str, &str) = ("8.00", "40.00", "0.20", "10.00");

const ANTHROPIC_2026_05: &str = "anthropic-pricing-2026-05";
const ANTHROPIC_FAST_2026_09: &str = "anthropic-fast-mode-2026-09";
const GOOGLE_2026_07: &str = "google-pricing-2026-07-07";
const OPENAI_2026_03: &str = "openai-pricing-2026-03-16";
const OPENAI_GPT56_2026_07: &str = "openai-gpt-5.6-2026-07";
const OPENAI_GPT6_TIERS_2026_09: &str = "openai-gpt-6-tiers-2026-09";
const OPENAI_GPT6_ASTRA_2026_09: &str = "openai-gpt-6-astra-2026-09";
const OPENAI_GPT62_2026_11: &str = "openai-gpt-6.2-2026-11";
const BEDROCK_2026_04: &str = "bedrock-pricing-2026-04";
const BEDROCK_2026_06: &str = "bedrock-pricing-2026-06";
const BEDROCK_ANTHROPIC_2026_07: &str = "anthropic-list-2026-07";
const BEDROCK_ANTHROPIC_2026_09: &str = "anthropic-list-2026-09";
const BEDROCK_ANTHROPIC_2026_11: &str = "anthropic-list-2026-11";
const MINIMAX_2026_04: &str = "minimax-pricing-2026-04";
const FIREWORKS_2026_07: &str = "fireworks-pricing-2026-07";

/// `(provider, model ids sharing the row, entry)` from the pinned `_SNAPSHOTS`.
const SNAPSHOT: &[(&str, &[&str], Entry)] = &[
    (
        "openai",
        &["gpt-6-astra"],
        tiered(
            ("10.00", "50.00", "1.00", "12.50"),
            272_000,
            ("20.00", "75.00", "2.00", "25.00"),
            OPENAI_GPT6_ASTRA_2026_09,
        ),
    ),
    (
        "openai",
        &["gpt-6-sol"],
        tiered(
            ("2.00", "10.00", "0.20", "2.50"),
            272_000,
            ("4.00", "15.00", "0.40", "5.00"),
            OPENAI_GPT6_TIERS_2026_09,
        ),
    ),
    (
        "openai",
        &["gpt-6.1-sol"],
        tiered(
            ("2.00", "10.00", "0.10", "2.50"),
            272_000,
            ("4.00", "15.00", "0.20", "5.00"),
            OPENAI_GPT6_TIERS_2026_09,
        ),
    ),
    (
        "openai",
        &["gpt-6-luna"],
        tiered(
            ("0.10", "0.50", "0.01", "0.125"),
            272_000,
            ("0.20", "0.75", "0.02", "0.25"),
            OPENAI_GPT6_TIERS_2026_09,
        ),
    ),
    (
        "openai",
        &["gpt-6.2-astra"],
        tiered(
            ("8.00", "40.00", "0.40", "10.00"),
            272_000,
            ("16.00", "60.00", "0.80", "20.00"),
            OPENAI_GPT62_2026_11,
        ),
    ),
    (
        "openai",
        &["gpt-6.2-sol"],
        tiered(
            ("2.00", "10.00", "0.10", "2.50"),
            272_000,
            ("4.00", "15.00", "0.20", "5.00"),
            OPENAI_GPT62_2026_11,
        ),
    ),
    (
        "openai",
        &["gpt-5.6-sol"],
        four(("5.00", "30.00", "0.50", "6.25"), OPENAI_GPT56_2026_07),
    ),
    (
        "openai",
        &["gpt-5.6-terra"],
        four(("2.50", "15.00", "0.25", "3.125"), OPENAI_GPT56_2026_07),
    ),
    (
        "openai",
        &["gpt-5.6-luna"],
        four(("1.00", "6.00", "0.10", "1.25"), OPENAI_GPT56_2026_07),
    ),
    (
        "anthropic",
        &[
            "claude-opus-4-8",
            "claude-opus-4-7",
            "claude-opus-4-7-20250507",
            "claude-opus-4-6",
            "claude-opus-4-6-20250414",
            "claude-opus-4-5",
        ],
        four(OPUS, ANTHROPIC_2026_05),
    ),
    (
        "anthropic",
        &["claude-opus-4-8-fast"],
        four(("10.00", "50.00", "1.00", "12.50"), ANTHROPIC_2026_05),
    ),
    (
        "anthropic",
        &[
            "claude-sonnet-4-6",
            "claude-sonnet-4-6-20250414",
            "claude-sonnet-4-5",
            "claude-sonnet-4-20250514",
            "claude-3-5-sonnet-20241022",
        ],
        four(SONNET, ANTHROPIC_2026_05),
    ),
    (
        "anthropic",
        &["claude-haiku-4-5"],
        four(("1.00", "5.00", "0.10", "1.25"), ANTHROPIC_2026_05),
    ),
    (
        "anthropic",
        &["claude-opus-4-20250514", "claude-3-opus-20240229"],
        four(("15.00", "75.00", "1.50", "18.75"), ANTHROPIC_2026_05),
    ),
    (
        "anthropic",
        &["claude-3-5-haiku-20241022"],
        four(("0.80", "4.00", "0.08", "1.00"), ANTHROPIC_2026_05),
    ),
    (
        "anthropic",
        &["claude-3-haiku-20240307"],
        four(("0.25", "1.25", "0.03", "0.30"), ANTHROPIC_2026_05),
    ),
    (
        "anthropic",
        &["claude-sonnet-5"],
        four(
            ("2.00", "10.00", "0.20", "2.50"),
            "anthropic-pricing-2026-06-intro",
        ),
    ),
    (
        "anthropic",
        &["claude-opus-5"],
        four(OPUS, "anthropic-pricing-2026-09"),
    ),
    (
        "anthropic",
        &["claude-opus-5-5"],
        four(OPUS_5_5, "anthropic-pricing-2026-09"),
    ),
    (
        "anthropic",
        &["claude-fable-5-2", "claude-mythos-5-2"],
        four(FABLE_5_2, "anthropic-pricing-2026-11"),
    ),
    (
        "openai",
        &["gpt-4o"],
        three("2.50", "10.00", "1.25", OPENAI_2026_03),
    ),
    (
        "openai",
        &["gpt-4o-mini"],
        three("0.15", "0.60", "0.075", OPENAI_2026_03),
    ),
    (
        "openai",
        &["gpt-4.1"],
        three("2.00", "8.00", "0.50", OPENAI_2026_03),
    ),
    (
        "openai",
        &["gpt-4.1-mini"],
        three("0.40", "1.60", "0.10", OPENAI_2026_03),
    ),
    (
        "openai",
        &["gpt-4.1-nano"],
        three("0.10", "0.40", "0.025", OPENAI_2026_03),
    ),
    (
        "openai",
        &["o3"],
        three("10.00", "40.00", "2.50", OPENAI_2026_03),
    ),
    (
        "openai",
        &["o3-mini"],
        three("1.10", "4.40", "0.55", OPENAI_2026_03),
    ),
    (
        "deepseek",
        &[
            "deepseek-flash",
            "deepseek-v4-flash",
            "deepseek-chat",
            "deepseek-reasoner",
        ],
        three("0.15", "0.60", "0.003", "deepseek-pricing-2026-09-10"),
    ),
    (
        "deepseek",
        &["deepseek-v4-pro"],
        three("0.66", "1.98", "0.022", "deepseek-pricing-2026-09-10"),
    ),
    (
        "google",
        &["gemini-4-neon"],
        three("3.00", "15.00", "0.15", "google-pricing-2026-11-18"),
    ),
    (
        "google",
        &["gemini-4-hydrogen"],
        three("1.50", "7.50", "0.075", "google-pricing-2026-11-12"),
    ),
    (
        "google",
        &["gemini-4-carbon"],
        three("2.00", "10.00", "0.10", "google-pricing-2026-11-10"),
    ),
    (
        "google",
        &["gemini-4-argon"],
        three("2.00", "10.00", "0.10", "google-pricing-2026-10-13"),
    ),
    (
        "google",
        &["gemini-3.8-flash", "gemini-3.7-flash"],
        three("0.75", "3.75", "0.075", "google-pricing-2026-09-02"),
    ),
    (
        "google",
        &["gemini-3.6-flash"],
        three("1.50", "7.50", "0.15", "google-pricing-2026-07-28"),
    ),
    (
        "google",
        &["gemini-3.5-flash-lite"],
        three("0.30", "2.50", "0.03", "google-pricing-2026-07-28"),
    ),
    (
        "google",
        &["gemini-3.5-flash"],
        three("1.50", "9.00", "0.15", GOOGLE_2026_07),
    ),
    (
        "google",
        &["gemini-3.1-flash-lite", "gemini-3.1-flash-lite-preview"],
        three("0.25", "1.50", "0.025", GOOGLE_2026_07),
    ),
    (
        "google",
        &["gemini-3-pro-preview"],
        three("2.00", "12.00", "0.20", GOOGLE_2026_07),
    ),
    (
        "google",
        &["gemini-3-flash-preview"],
        three("0.50", "3.00", "0.05", GOOGLE_2026_07),
    ),
    (
        "google",
        &["gemini-2.5-flash"],
        three("0.15", "0.60", "0.015", GOOGLE_2026_07),
    ),
    (
        "google",
        &["gemini-2.0-flash"],
        three("0.10", "0.40", "0.01", GOOGLE_2026_07),
    ),
    (
        "google",
        &["gemini-3.1-pro", "gemini-3.1-pro-preview"],
        Entry {
            above: Some(Tier {
                threshold: 200_000,
                input: milli("4.00"),
                output: milli("18.00"),
                cache_read: Some(milli("0.40")),
                cache_write: None,
            }),
            ..three("2.00", "12.00", "0.20", GOOGLE_2026_07)
        },
    ),
    (
        "google",
        &["gemini-2.5-pro"],
        Entry {
            above: Some(Tier {
                threshold: 200_000,
                input: milli("2.50"),
                output: milli("15.00"),
                cache_read: None,
                cache_write: None,
            }),
            ..three("1.25", "10.00", "0.125", GOOGLE_2026_07)
        },
    ),
    // AWS Bedrock on-demand (per-token rates track the model provider, billed through AWS).
    (
        "bedrock",
        &[
            "anthropic.claude-opus-4-8",
            "anthropic.claude-opus-4-7",
            "anthropic.claude-opus-4-6",
        ],
        four(OPUS, BEDROCK_ANTHROPIC_2026_07),
    ),
    (
        "bedrock",
        &["anthropic.claude-opus-5"],
        four(OPUS, BEDROCK_ANTHROPIC_2026_09),
    ),
    (
        "bedrock",
        &["anthropic.claude-opus-5-5"],
        four(OPUS_5_5, BEDROCK_ANTHROPIC_2026_09),
    ),
    (
        "bedrock",
        &["anthropic.claude-fable-5-2"],
        four(FABLE_5_2, BEDROCK_ANTHROPIC_2026_11),
    ),
    (
        "bedrock",
        &["anthropic.claude-sonnet-5"],
        four(SONNET, BEDROCK_2026_06),
    ),
    (
        "bedrock",
        &["anthropic.claude-sonnet-4-6", "anthropic.claude-sonnet-4-5"],
        four(SONNET, BEDROCK_2026_04),
    ),
    (
        "bedrock",
        &["anthropic.claude-haiku-4-5"],
        four(("0.80", "4.00", "0.08", "1.00"), BEDROCK_2026_04),
    ),
    (
        "bedrock",
        &["amazon.nova-pro"],
        basic("0.80", "3.20", BEDROCK_2026_04),
    ),
    (
        "bedrock",
        &["amazon.nova-lite"],
        basic("0.06", "0.24", BEDROCK_2026_04),
    ),
    (
        "bedrock",
        &["amazon.nova-micro"],
        basic("0.035", "0.14", BEDROCK_2026_04),
    ),
    (
        "minimax",
        &["minimax-m2.7"],
        basic("0.30", "1.20", MINIMAX_2026_04),
    ),
    (
        "minimax-cn",
        &["minimax-m2.7"],
        basic("0.30", "1.20", MINIMAX_2026_04),
    ),
    // Fireworks AI serverless (Standard tier) plus distinct fast/turbo router ids.
    (
        "fireworks",
        &["kimi-k2p6"],
        three("0.95", "4.00", "0.16", FIREWORKS_2026_07),
    ),
    (
        "fireworks",
        &["kimi-k2p7-code"],
        three("0.95", "4.00", "0.19", FIREWORKS_2026_07),
    ),
    (
        "fireworks",
        &["glm-5p2"],
        three("1.40", "4.40", "0.14", FIREWORKS_2026_07),
    ),
    (
        "fireworks",
        &["deepseek-v4-pro"],
        three("1.74", "3.48", "0.145", FIREWORKS_2026_07),
    ),
    (
        "fireworks",
        &["deepseek-v4-flash"],
        three("0.14", "0.28", "0.028", FIREWORKS_2026_07),
    ),
    (
        "fireworks",
        &["qwen3p7-plus"],
        three("0.40", "1.60", "0.08", FIREWORKS_2026_07),
    ),
    (
        "fireworks",
        &["minimax-m3"],
        three("0.30", "1.20", "0.06", FIREWORKS_2026_07),
    ),
    (
        "fireworks",
        &["gpt-oss-120b"],
        three("0.15", "0.60", "0.015", FIREWORKS_2026_07),
    ),
    (
        "fireworks",
        &["gpt-oss-20b"],
        three("0.07", "0.30", "0.035", FIREWORKS_2026_07),
    ),
    (
        "fireworks",
        &["glm-5p1"],
        three("1.40", "4.40", "0.26", FIREWORKS_2026_07),
    ),
    (
        "fireworks",
        &["minimax-m2p7"],
        three("0.30", "1.20", "0.06", FIREWORKS_2026_07),
    ),
    (
        "fireworks",
        &["kimi-k2p6-fast", "kimi-k2p6-turbo"],
        three("2.00", "8.00", "0.30", FIREWORKS_2026_07),
    ),
    (
        "fireworks",
        &["kimi-k2p7-code-fast"],
        three("1.90", "8.00", "0.38", FIREWORKS_2026_07),
    ),
    (
        "fireworks",
        &["glm-5p2-fast"],
        three("2.10", "6.60", "0.21", FIREWORKS_2026_07),
    ),
    (
        "fireworks",
        &["glm-5p1-fast"],
        three("2.80", "8.80", "0.52", FIREWORKS_2026_07),
    ),
];

/// OpenAI Ultrafast (`service_tier: "ultrafast"`) rows: 6x Standard on every bucket.
const OPENAI_ULTRAFAST: &[(&str, Entry)] = &[
    (
        "gpt-6-astra",
        tiered(
            ("60.00", "300.00", "6.00", "75.00"),
            272_000,
            ("120.00", "450.00", "12.00", "150.00"),
            "openai-ultrafast-2026-09",
        ),
    ),
    (
        "gpt-6.1-sol",
        tiered(
            ("12.00", "60.00", "0.60", "15.00"),
            272_000,
            ("24.00", "90.00", "1.20", "30.00"),
            "openai-ultrafast-2026-10-08",
        ),
    ),
];

/// Anthropic fast mode (`speed: "fast"`): a premium on the whole context window.
const ANTHROPIC_FAST_MODE: &[(&str, Entry)] = &[
    (
        "claude-opus-4-8",
        four(("10.00", "50.00", "1.00", "12.50"), ANTHROPIC_FAST_2026_09),
    ),
    (
        "claude-opus-5",
        four(("10.00", "50.00", "1.00", "12.50"), ANTHROPIC_FAST_2026_09),
    ),
    (
        "claude-opus-5-5",
        four(("8.00", "40.00", "0.40", "10.00"), ANTHROPIC_FAST_2026_09),
    ),
    (
        "claude-fable-5-2",
        four(("16.00", "80.00", "0.40", "20.00"), ANTHROPIC_FAST_2026_09),
    ),
    (
        "claude-mythos-5-2",
        four(("16.00", "80.00", "0.40", "20.00"), ANTHROPIC_FAST_2026_09),
    ),
];

fn lookup(provider: &str, model: &str) -> Option<Entry> {
    SNAPSHOT
        .iter()
        .find(|(owner, models, _)| *owner == provider && models.contains(&model))
        .map(|(_, _, entry)| *entry)
}

/// Replace `digits.digits` with `digits-digits`, left to right without overlap (the
/// pinned `re.sub(r"(\d+)\.(\d+)", r"\1-\2")`).
fn dash_versions(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len());
    let mut index = 0;
    while index < chars.len() {
        if chars[index].is_ascii_digit() {
            let start = index;
            while index < chars.len() && chars[index].is_ascii_digit() {
                index += 1;
            }
            out.extend(&chars[start..index]);
            if chars.get(index) == Some(&'.')
                && chars.get(index + 1).is_some_and(char::is_ascii_digit)
            {
                out.push('-');
                index += 1;
                let start = index;
                while index < chars.len() && chars[index].is_ascii_digit() {
                    index += 1;
                }
                out.extend(&chars[start..index]);
            }
        } else {
            out.push(chars[index]);
            index += 1;
        }
    }
    out
}

fn normalize_anthropic(model: &str) -> String {
    let lowered = model.trim().to_lowercase();
    dash_versions(lowered.strip_prefix("anthropic/").unwrap_or(&lowered))
}

const BEDROCK_REGION_PREFIXES: &[&str] = &[
    "global.", "us.", "eu.", "apac.", "ap.", "au.", "jp.", "ca.", "sa.", "me.", "af.",
];

fn normalize_bedrock(model: &str) -> String {
    let lowered = model.trim().to_lowercase();
    let stripped = BEDROCK_REGION_PREFIXES
        .iter()
        .find_map(|prefix| lowered.strip_prefix(prefix))
        .unwrap_or(&lowered);
    let mut name = dash_versions(stripped);
    // Trailer patterns in upstream order: `:\d+$`, `-v\d+$`, `-\d{8}$`.
    if let Some((head, _)) = name.rsplit_once(':')
        && name
            .rsplit_once(':')
            .is_some_and(|(_, tail)| !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()))
    {
        name = head.to_owned();
    }
    let trim_trailer = |name: String, marker: &str| -> String {
        let Some((head, tail)) = name.rsplit_once(marker) else {
            return name;
        };
        if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
            head.to_owned()
        } else {
            name
        }
    };
    name = trim_trailer(name, "-v");
    if name.len() > 9 {
        let split = name.len() - 9;
        if name.as_bytes()[split] == b'-'
            && name.as_bytes()[split + 1..].iter().all(u8::is_ascii_digit)
        {
            name.truncate(split);
        }
    }
    name
}

fn host_matches(url: &str, domain: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or("");
    let host = authority
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_lowercase();
    host == domain || host.ends_with(&format!(".{domain}"))
}

fn host_is_loopback(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or("");
    let host = authority.split(':').next().unwrap_or("").to_lowercase();
    host == "localhost" || host == "127.0.0.1" || host == "::1" || host == "[::1]"
}

fn normalize_openai_alias(model: &str) -> Option<String> {
    for suffix in ["-pro", "-900k"] {
        if let Some(base) = model.strip_suffix(suffix)
            && lookup("openai", base).is_some()
        {
            return Some(base.to_owned());
        }
    }
    None
}

fn entry_for(provider: &str, model: &str) -> Option<Entry> {
    let lowered = model.to_lowercase();
    let normalized = match provider {
        "anthropic" => normalize_anthropic(&lowered),
        "bedrock" => normalize_bedrock(&lowered),
        _ => lowered.clone(),
    };
    if let Some(entry) = lookup(provider, &normalized) {
        return Some(entry);
    }
    if normalized != lowered
        && let Some(entry) = lookup(provider, &lowered)
    {
        return Some(entry);
    }
    if provider == "openai"
        && let Some(alias) = normalize_openai_alias(&normalized)
        && let Some(entry) = lookup(provider, &alias)
    {
        return Some(entry);
    }
    None
}

/// A resolved billing route: snapshot provider key, bare model id and billing mode.
struct Resolved {
    provider: String,
    model: String,
    mode: &'static str,
}

fn resolve(route: &BillingRoute) -> Resolved {
    let mut provider = route.provider.trim().to_lowercase();
    let mut model = route.model.trim().to_owned();
    let url = route.base_url.as_str();
    if provider.is_empty()
        && let Some((prefix, bare)) = model.split_once('/')
        && matches!(prefix, "anthropic" | "openai" | "google")
    {
        provider = prefix.to_owned();
        model = bare.to_owned();
    }
    let bare = model.rsplit('/').next().unwrap_or("").to_owned();
    if provider.is_empty() {
        provider = [
            ("api.anthropic.com", "anthropic"),
            ("api.openai.com", "openai"),
            ("api.deepseek.com", "deepseek"),
            ("api.fireworks.ai", "fireworks"),
            ("api.minimax.io", "minimax"),
            ("api.minimaxi.com", "minimax-cn"),
        ]
        .iter()
        .find(|(host, _)| host_matches(url, host))
        .map_or("", |(_, name)| name)
        .to_owned();
    }
    if provider == "openai-codex" {
        return Resolved {
            provider: "openai-codex".into(),
            model,
            mode: "subscription_included",
        };
    }
    if provider == "openrouter" || host_matches(url, "openrouter.ai") {
        return Resolved {
            provider: "openrouter".into(),
            model,
            mode: "official_models_api",
        };
    }
    if provider == "nous" || host_matches(url, "inference-api.nousresearch.com") {
        return Resolved {
            provider: "nous".into(),
            model,
            mode: "official_models_api",
        };
    }
    let snapshot_provider = match provider.as_str() {
        "anthropic" => Some("anthropic"),
        "openai" | "openai-api" => Some("openai"),
        "bedrock" => Some("bedrock"),
        "minimax" => Some("minimax"),
        "minimax-cn" => Some("minimax-cn"),
        _ => None,
    }
    .or_else(|| {
        if matches!(
            provider.as_str(),
            "google"
                | "gemini"
                | "vertex"
                | "google-gemini"
                | "google-ai-studio"
                | "google-vertex"
                | "vertex-ai"
        ) || host_matches(url, "aiplatform.googleapis.com")
            || host_matches(url, "generativelanguage.googleapis.com")
        {
            Some("google")
        } else if provider == "fireworks" || host_matches(url, "api.fireworks.ai") {
            Some("fireworks")
        } else {
            None
        }
    });
    if let Some(provider_key) = snapshot_provider {
        let mut model = bare;
        if provider_key == "openai"
            && (url.is_empty() || host_matches(url, "api.openai.com"))
            && let Some(base) = model.strip_suffix("-900k")
        {
            model = base.to_owned();
        }
        return Resolved {
            provider: provider_key.into(),
            model,
            mode: "official_docs_snapshot",
        };
    }
    if matches!(provider.as_str(), "custom" | "local")
        || (!url.is_empty() && host_is_loopback(url) && !provider.is_empty())
    {
        return Resolved {
            provider: if provider.is_empty() {
                "custom".into()
            } else {
                provider
            },
            model,
            mode: "unknown",
        };
    }
    Resolved {
        provider: if provider.is_empty() {
            "unknown".into()
        } else {
            provider
        },
        model: if model.is_empty() {
            String::new()
        } else {
            bare
        },
        mode: "unknown",
    }
}

fn scale_rate(rate: u64, multiplier: u64) -> u64 {
    rate.saturating_mul(multiplier)
}

fn scale_entry(entry: Entry, multiplier: u64) -> Entry {
    Entry {
        input: scale_rate(entry.input, multiplier),
        output: scale_rate(entry.output, multiplier),
        cache_read: entry.cache_read.map(|rate| scale_rate(rate, multiplier)),
        cache_write: entry.cache_write.map(|rate| scale_rate(rate, multiplier)),
        above: entry.above.map(|tier| Tier {
            threshold: tier.threshold,
            input: scale_rate(tier.input, multiplier),
            output: scale_rate(tier.output, multiplier),
            cache_read: tier.cache_read.map(|rate| scale_rate(rate, multiplier)),
            cache_write: tier.cache_write.map(|rate| scale_rate(rate, multiplier)),
        }),
        version: entry.version,
    }
}

fn openai_served_tier_entry(
    model: &str,
    tier: ServiceTier,
    now: f64,
) -> Option<Result<Entry, &'static str>> {
    if matches!(model, "gpt-6.2-astra" | "gpt-6.2-sol") {
        let base = lookup("openai", model)?;
        let (multiplier, suffix) = match tier {
            ServiceTier::Priority => (2, "priority-2x"),
            ServiceTier::Ultrafast => {
                if now < GPT62_ULTRAFAST_DISCOUNT_END {
                    (3, "ultrafast-3x")
                } else {
                    (6, "ultrafast-6x")
                }
            }
            _ => return None,
        };
        let version: &'static str = match suffix {
            "priority-2x" => "openai-gpt-6.2-2026-11-priority-2x",
            "ultrafast-3x" => "openai-gpt-6.2-2026-11-ultrafast-3x",
            _ => "openai-gpt-6.2-2026-11-ultrafast-6x",
        };
        let mut scaled = scale_entry(base, multiplier);
        scaled.version = version;
        return Some(Ok(scaled));
    }
    if tier == ServiceTier::Ultrafast {
        return Some(
            OPENAI_ULTRAFAST
                .iter()
                .find(|(slug, _)| *slug == model)
                .map(|(_, entry)| *entry)
                .ok_or("ultrafast pricing unavailable for model"),
        );
    }
    None
}

fn estimate_with_entry(entry: Entry, usage: &TokenUsage) -> CostResult {
    let prompt = usage
        .input_tokens
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.cache_write_tokens);
    let tier = entry.above.filter(|tier| prompt > tier.threshold);
    let input = tier.map_or(entry.input, |tier| tier.input);
    let output = tier.map_or(entry.output, |tier| tier.output);
    let cache_read = tier.and_then(|tier| tier.cache_read).or(entry.cache_read);
    let cache_write = tier.and_then(|tier| tier.cache_write).or(entry.cache_write);
    // The table's write rate is the 5-minute tier (1.25x input); 1-hour writes bill at 2x input.
    let one_hour = usage.cache_write_1h_tokens.min(usage.cache_write_tokens);
    let mut buckets = vec![
        (usage.input_tokens, Some(input)),
        (usage.output_tokens, Some(output)),
        (usage.cache_read_tokens, cache_read),
    ];
    if one_hour > 0 {
        buckets.push((usage.cache_write_tokens - one_hour, cache_write));
        buckets.push((one_hour, Some(input.saturating_mul(2))));
    } else {
        buckets.push((usage.cache_write_tokens, cache_write));
    }
    let mut thousandths: u128 = 0;
    for (tokens, rate) in buckets {
        match rate {
            Some(rate) => thousandths += u128::from(tokens) * u128::from(rate),
            None if tokens > 0 => return CostResult::unknown_with_source("official_docs_snapshot"),
            None => {}
        }
    }
    CostResult {
        amount_usd: Some(thousandths as f64 / 1_000_000_000.0),
        status: "estimated",
        source: "official_docs_snapshot",
        pricing_version: Some(entry.version),
    }
}

/// Port of `estimate_usage_cost` for the bundled snapshot, served tiers and fast mode.
/// `now_unix` (seconds) selects the GPT-6.2 Ultrafast discount window.
pub fn estimate_usage_cost_at(
    route: &BillingRoute,
    usage: &TokenUsage,
    now_unix: f64,
) -> CostResult {
    let resolved = resolve(route);
    if resolved.mode == "subscription_included" {
        return CostResult {
            amount_usd: Some(0.0),
            status: "included",
            source: "none",
            pricing_version: Some("included-route"),
        };
    }
    let mut entry = entry_for(&resolved.provider, &resolved.model);
    if resolved.provider == "anthropic" && usage.fast_mode {
        let normalized = normalize_anthropic(&resolved.model.to_lowercase());
        entry = ANTHROPIC_FAST_MODE
            .iter()
            .find(|(model, _)| *model == normalized || *model == resolved.model.to_lowercase())
            .map(|(_, entry)| *entry);
        if entry.is_none() {
            return CostResult::unknown_with_source("official_docs_snapshot");
        }
    }
    let served_tier = usage.service_tier;
    if resolved.provider == "openai" && !served_tier.is_standard() {
        match openai_served_tier_entry(&resolved.model.to_lowercase(), served_tier, now_unix) {
            Some(Ok(served)) => entry = Some(served),
            Some(Err(_)) | None if served_tier == ServiceTier::Ultrafast => {
                return CostResult::unknown_with_source("official_docs_snapshot");
            }
            _ => {}
        }
    }
    let Some(entry) = entry else {
        return CostResult::unknown();
    };
    estimate_with_entry(entry, usage)
}

/// Current-time [`estimate_usage_cost_at`].
pub fn estimate_usage_cost(route: &BillingRoute, usage: &TokenUsage) -> CostResult {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64());
    estimate_usage_cost_at(route, usage, now)
}

/// Build the durable usage delta for one completed model call at an explicit clock.
pub fn usage_record_at(
    route: Option<&BillingRoute>,
    usage: TokenUsage,
    now_unix: f64,
) -> UsageRecord {
    let Some(route) = route else {
        return UsageRecord {
            actual_cost_usd: usage.actual_cost_usd,
            usage,
            ..UsageRecord::default()
        };
    };
    let cost = estimate_usage_cost_at(route, &usage, now_unix);
    let provider = resolve(route).provider;
    let actual_cost_usd = usage
        .actual_cost_usd
        .filter(|value| value.is_finite() && *value >= 0.0);
    let (cost_status, cost_source) = if actual_cost_usd.is_some() {
        ("actual".to_owned(), "provider_generation_api".to_owned())
    } else {
        (cost.status.to_owned(), cost.source.to_owned())
    };
    UsageRecord {
        usage,
        model: (!route.model.is_empty()).then(|| route.model.clone()),
        billing_provider: (provider != "unknown").then_some(provider),
        billing_base_url: (!route.base_url.is_empty()).then(|| route.base_url.clone()),
        billing_mode: (cost.status == "included").then(|| "subscription_included".to_owned()),
        estimated_cost_usd: cost.amount_usd,
        actual_cost_usd,
        cost_status: Some(cost_status),
        cost_source: Some(cost_source),
        pricing_version: cost.pricing_version.map(str::to_owned),
    }
}

/// Build the durable usage delta for one completed model call.
pub fn usage_record(route: Option<&BillingRoute>, usage: TokenUsage) -> UsageRecord {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64());
    usage_record_at(route, usage, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(provider: &str, model: &str, url: &str) -> BillingRoute {
        BillingRoute {
            provider: provider.into(),
            model: model.into(),
            base_url: url.into(),
        }
    }

    fn assert_close(actual: Option<f64>, expected: f64) {
        let actual = actual.expect("priced");
        assert!((actual - expected).abs() < 1e-9, "{actual} != {expected}");
    }

    #[test]
    fn prices_each_bucket_at_its_own_rate() {
        let usage = TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            cache_read_tokens: 2_000_000,
            cache_write_tokens: 400_000,
            ..TokenUsage::default()
        };
        let cost = estimate_usage_cost(&route("anthropic", "claude-sonnet-4-5", ""), &usage);
        // 3.00 + 1.50 + 0.60 + 1.50
        assert_close(cost.amount_usd, 6.6);
        assert_eq!(cost.status, "estimated");
        assert_eq!(cost.pricing_version, Some("anthropic-pricing-2026-05"));
    }

    #[test]
    fn one_hour_cache_writes_bill_at_double_input() {
        let usage = TokenUsage {
            cache_write_tokens: 1_000_000,
            cache_write_1h_tokens: 400_000,
            ..TokenUsage::default()
        };
        let cost = estimate_usage_cost(&route("anthropic", "claude-sonnet-4-5", ""), &usage);
        // 600k at 3.75 plus 400k at 6.00
        assert_close(cost.amount_usd, 4.65);
    }

    #[test]
    fn dotted_anthropic_ids_and_prefixes_normalize() {
        let usage = TokenUsage {
            input_tokens: 1_000_000,
            ..TokenUsage::default()
        };
        for model in ["claude-opus-4.7", "anthropic/claude-opus-4.7"] {
            let cost = estimate_usage_cost(&route("anthropic", model, ""), &usage);
            assert_close(cost.amount_usd, 5.0);
        }
    }

    #[test]
    fn provider_is_inferred_from_the_endpoint_host() {
        let usage = TokenUsage {
            output_tokens: 1_000_000,
            ..TokenUsage::default()
        };
        let cost = estimate_usage_cost(
            &route("", "gpt-4o", "https://api.openai.com/v1/chat/completions"),
            &usage,
        );
        assert_close(cost.amount_usd, 10.0);
        let spoof = estimate_usage_cost(
            &route("", "gpt-4o", "https://api.openai.com.evil.test/v1"),
            &usage,
        );
        assert_eq!(spoof.status, "unknown");
        assert_eq!(spoof.amount_usd, None);
    }

    #[test]
    fn google_pro_switches_to_whole_request_above_rates() {
        let small = TokenUsage {
            input_tokens: 100_000,
            output_tokens: 1_000_000,
            ..TokenUsage::default()
        };
        let large = TokenUsage {
            input_tokens: 300_000,
            output_tokens: 1_000_000,
            ..TokenUsage::default()
        };
        let route = route("google", "gemini-2.5-pro", "");
        assert_close(estimate_usage_cost(&route, &small).amount_usd, 10.125);
        assert_close(estimate_usage_cost(&route, &large).amount_usd, 15.75);
    }

    #[test]
    fn missing_rate_with_tokens_is_unknown_and_codex_is_included() {
        let usage = TokenUsage {
            cache_write_tokens: 10,
            ..TokenUsage::default()
        };
        // gpt-4o has no cache-write rate.
        let cost = estimate_usage_cost(&route("openai", "gpt-4o", ""), &usage);
        assert_eq!(cost.status, "unknown");
        let included = estimate_usage_cost(&route("openai-codex", "gpt-5", ""), &usage);
        assert_eq!(included.status, "included");
        assert_eq!(included.amount_usd, Some(0.0));
        let unpriced =
            estimate_usage_cost(&route("", "local-model", "http://127.0.0.1:1/v1"), &usage);
        assert_eq!(unpriced.status, "unknown");
    }

    #[test]
    fn dash_versions_matches_the_regex_semantics() {
        assert_eq!(dash_versions("claude-opus-4.7"), "claude-opus-4-7");
        assert_eq!(dash_versions("a1.2.3"), "a1-2.3");
        assert_eq!(dash_versions("v1."), "v1.");
    }

    #[test]
    fn gpt6_context_tiers_price_the_whole_request() {
        let below = TokenUsage {
            input_tokens: 100_000,
            output_tokens: 10_000,
            cache_read_tokens: 10_000,
            cache_write_tokens: 10_000,
            ..TokenUsage::default()
        };
        let above = TokenUsage {
            input_tokens: 100_000,
            output_tokens: 10_000,
            cache_read_tokens: 100_000,
            cache_write_tokens: 100_001,
            ..TokenUsage::default()
        };
        let route = route("openai", "gpt-6-astra", "");
        // below: 100k*10 + 10k*50 + 10k*1 + 10k*12.50 = 1.635
        assert_close(estimate_usage_cost(&route, &below).amount_usd, 1.635);
        // above (>272k): 100k*20 + 10k*75 + 100k*2 + 100001*25 = 4.65
        assert_close(
            estimate_usage_cost_at(&route, &above, 0.0).amount_usd,
            5.450025,
        );
    }

    #[test]
    fn openai_aliases_and_context_suffixes_price_like_the_base_model() {
        let usage = TokenUsage {
            input_tokens: 100_000,
            ..TokenUsage::default()
        };
        for model in [
            "gpt-6-sol",
            "gpt-6-sol-pro",
            "gpt-6-sol-900k",
            "openai/gpt-6-sol-pro",
        ] {
            let cost = estimate_usage_cost(&route("openai", model, ""), &usage);
            assert_eq!(cost.status, "estimated", "{model}");
            assert_close(cost.amount_usd, 0.2);
        }
    }

    #[test]
    fn bedrock_rows_normalize_region_versions_and_trailers() {
        let usage = TokenUsage {
            input_tokens: 55,
            output_tokens: 7_113,
            cache_read_tokens: 1_369_379,
            cache_write_tokens: 42_135,
            ..TokenUsage::default()
        };
        let direct =
            estimate_usage_cost(&route("bedrock", "anthropic.claude-sonnet-4-6", ""), &usage);
        assert_eq!(direct.status, "estimated");
        for model in [
            "us.anthropic.claude-sonnet-4-6-20250514-v1:0",
            "global.anthropic.claude-sonnet-4-6-20250514-v1:0",
        ] {
            let scoped = estimate_usage_cost(&route("bedrock", model, ""), &usage);
            assert_eq!(scoped.amount_usd, direct.amount_usd, "{model}");
        }
        let opus = estimate_usage_cost(&route("bedrock", "anthropic.claude-opus-5.5", ""), &usage);
        let anthropic = estimate_usage_cost(&route("anthropic", "claude-opus-5.5", ""), &usage);
        assert_eq!(opus.amount_usd, anthropic.amount_usd);
        // Static Bedrock catalogue Claude ids all price from the snapshot.
        for model in [
            "anthropic.claude-opus-4-8",
            "anthropic.claude-opus-4-7",
            "anthropic.claude-opus-4-6",
            "anthropic.claude-opus-5",
            "anthropic.claude-opus-5-5",
            "anthropic.claude-fable-5-2",
            "anthropic.claude-sonnet-5",
            "anthropic.claude-sonnet-4-6",
            "anthropic.claude-sonnet-4-5",
            "anthropic.claude-haiku-4-5",
        ] {
            let entry = estimate_usage_cost(
                &route("bedrock", model, ""),
                &TokenUsage {
                    cache_read_tokens: 1,
                    ..TokenUsage::default()
                },
            );
            assert_eq!(entry.status, "estimated", "{model}");
        }
    }

    #[test]
    fn fireworks_fast_router_and_minimax_rows_price_distinctly() {
        let usage = TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..TokenUsage::default()
        };
        let standard = estimate_usage_cost(
            &route(
                "fireworks",
                "accounts/fireworks/models/kimi-k2p6",
                "https://api.fireworks.ai/inference/v1",
            ),
            &usage,
        );
        let fast = estimate_usage_cost(
            &route(
                "fireworks",
                "accounts/fireworks/routers/kimi-k2p6-fast",
                "https://api.fireworks.ai/inference/v1",
            ),
            &usage,
        );
        assert_eq!(standard.status, "estimated");
        assert_eq!(fast.status, "estimated");
        assert!(fast.amount_usd > standard.amount_usd);
        let minimax = estimate_usage_cost(&route("minimax", "MiniMax-M2.7", ""), &usage);
        assert_close(minimax.amount_usd, 1.5);
        let cn = estimate_usage_cost(&route("minimax-cn", "minimax-m2.7", ""), &usage);
        assert_eq!(cn.amount_usd, minimax.amount_usd);
        let hosted = estimate_usage_cost(
            &route("", "kimi-k2p6", "https://api.fireworks.ai/inference/v1"),
            &usage,
        );
        assert_eq!(hosted.amount_usd, standard.amount_usd);
    }

    fn with_tier(mut usage: TokenUsage, tier: ServiceTier) -> TokenUsage {
        usage.service_tier = tier;
        usage
    }

    #[test]
    fn served_service_tiers_use_the_served_row() {
        let base = TokenUsage {
            input_tokens: 100_000,
            output_tokens: 10_000,
            cache_read_tokens: 20_000,
            cache_write_tokens: 5_000,
            ..TokenUsage::default()
        };
        for model in ["gpt-6-astra", "gpt-6-astra-900k", "openai/gpt-6.1-sol"] {
            let standard = estimate_usage_cost(&route("openai-api", model, ""), &base);
            let served_default = estimate_usage_cost(
                &route("openai-api", model, ""),
                &with_tier(base, ServiceTier::Standard),
            );
            let ultra = estimate_usage_cost(
                &route("openai-api", model, ""),
                &with_tier(base, ServiceTier::Ultrafast),
            );
            assert_eq!(served_default.amount_usd, standard.amount_usd);
            assert_eq!(ultra.status, "estimated");
            assert_close(ultra.amount_usd, standard.amount_usd.unwrap() * 6.0);
        }
        let unpriced = estimate_usage_cost(
            &route("openai-api", "gpt-6-sol", ""),
            &with_tier(
                TokenUsage {
                    input_tokens: 1_000,
                    ..TokenUsage::default()
                },
                ServiceTier::Ultrafast,
            ),
        );
        assert_eq!(unpriced.status, "unknown");
        assert_eq!(unpriced.source, "official_docs_snapshot");

        // GPT-6.2: priority 2x; ultrafast 3x before 2027-03-01 and 6x after.
        let gpt62 = route("openai-api", "gpt-6.2-sol", "");
        let standard = estimate_usage_cost_at(&gpt62, &base, 0.0)
            .amount_usd
            .unwrap();
        let priority = estimate_usage_cost_at(&gpt62, &with_tier(base, ServiceTier::Priority), 0.0);
        assert_close(priority.amount_usd, standard * 2.0);
        assert_eq!(
            priority.pricing_version,
            Some("openai-gpt-6.2-2026-11-priority-2x")
        );
        let ultra_early = estimate_usage_cost_at(
            &gpt62,
            &with_tier(base, ServiceTier::Ultrafast),
            GPT62_ULTRAFAST_DISCOUNT_END - 1.0,
        );
        assert_close(ultra_early.amount_usd, standard * 3.0);
        let ultra_late = estimate_usage_cost_at(
            &gpt62,
            &with_tier(base, ServiceTier::Ultrafast),
            GPT62_ULTRAFAST_DISCOUNT_END + 1.0,
        );
        assert_close(ultra_late.amount_usd, standard * 6.0);
        assert_eq!(
            ultra_late.pricing_version,
            Some("openai-gpt-6.2-2026-11-ultrafast-6x")
        );
    }

    #[test]
    fn anthropic_fast_mode_uses_fast_rows_or_unknown() {
        let base = TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            ..TokenUsage::default()
        };
        let fast_usage = TokenUsage {
            fast_mode: true,
            ..base
        };
        let opus = estimate_usage_cost(&route("anthropic", "claude-opus-5", ""), &fast_usage);
        assert_eq!(opus.status, "estimated");
        assert_close(opus.amount_usd, 15.0);
        assert_eq!(opus.pricing_version, Some("anthropic-fast-mode-2026-09"));
        let opus_55 = estimate_usage_cost(&route("anthropic", "claude-opus-5.5", ""), &fast_usage);
        assert_close(opus_55.amount_usd, 12.0);
        let unknown = estimate_usage_cost(&route("anthropic", "claude-haiku-4-5", ""), &fast_usage);
        assert_eq!(unknown.status, "unknown");
        assert_eq!(unknown.source, "official_docs_snapshot");
        // Dedicated fast snapshot id and standard row both stay priced.
        let fast_id = estimate_usage_cost(&route("anthropic", "claude-opus-4-8-fast", ""), &base);
        assert_close(fast_id.amount_usd, 15.0);
        let standard = estimate_usage_cost(&route("anthropic", "claude-opus-5", ""), &base);
        assert_close(standard.amount_usd, 7.5);
    }

    #[test]
    fn usage_record_preserves_provider_actual_cost() {
        let usage = TokenUsage {
            input_tokens: 1_000_000,
            actual_cost_usd: Some(0.42),
            ..TokenUsage::default()
        };
        let record = usage_record_at(
            Some(&route(
                "openrouter",
                "vendor/model",
                "https://openrouter.ai/api/v1",
            )),
            usage,
            0.0,
        );
        assert_eq!(record.actual_cost_usd, Some(0.42));
        assert_eq!(record.cost_status.as_deref(), Some("actual"));
        assert_eq!(
            record.cost_source.as_deref(),
            Some("provider_generation_api")
        );
        assert_eq!(record.estimated_cost_usd, None);
        let snapshot = usage_record_at(
            Some(&route("openai", "gpt-4o", "")),
            TokenUsage {
                input_tokens: 1_000_000,
                ..TokenUsage::default()
            },
            0.0,
        );
        assert_eq!(snapshot.actual_cost_usd, None);
        assert_eq!(snapshot.cost_status.as_deref(), Some("estimated"));
    }
}
