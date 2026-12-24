//! `goals.*` and `loops.*` settings (`hermes_cli/goals.py`, `hermes_cli/loops.py`).
//!
//! Values mirror upstream's tolerant readers: a missing, garbage or non-positive value falls back
//! to the shipped default, and each knob has its established floor.

use serde_json::Value;

pub const DEFAULT_GOALS_MAX_TURNS: usize = 20;
pub const DEFAULT_LOOP_MIN_INTERVAL_SECONDS: i64 = 30;
pub const DEFAULT_LOOP_MAX_TICKS: usize = 100;
pub const DEFAULT_LOOP_SELF_PACED_FLOOR_SECONDS: i64 = 60;
pub const DEFAULT_LOOP_SELF_PACED_CEILING_SECONDS: i64 = 900;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoopsConfig {
    pub min_interval_seconds: i64,
    pub max_ticks: usize,
    pub self_paced_floor_seconds: i64,
    pub self_paced_ceiling_seconds: i64,
}

impl Default for LoopsConfig {
    fn default() -> Self {
        Self {
            min_interval_seconds: DEFAULT_LOOP_MIN_INTERVAL_SECONDS,
            max_ticks: DEFAULT_LOOP_MAX_TICKS,
            self_paced_floor_seconds: DEFAULT_LOOP_SELF_PACED_FLOOR_SECONDS,
            self_paced_ceiling_seconds: DEFAULT_LOOP_SELF_PACED_CEILING_SECONDS,
        }
    }
}

fn integer(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .filter(|value| value.is_finite())
                .map(|v| v as i64)
        }),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn configured_int(document: &Value, section: &str, key: &str, default: i64, floor: i64) -> i64 {
    let Some(section) = document.get(section).and_then(Value::as_object) else {
        return default;
    };
    let Some(value) = section.get(key).and_then(integer) else {
        return default;
    };
    value.max(floor)
}

/// `goals.max_turns`, defaulting to 20 when absent or non-positive.
pub fn goals_max_turns_from_document(document: &Value) -> usize {
    let turns = document
        .get("goals")
        .and_then(Value::as_object)
        .and_then(|goals| goals.get("max_turns"))
        .and_then(integer)
        .filter(|turns| *turns > 0)
        .and_then(|turns| usize::try_from(turns).ok());
    turns.unwrap_or(DEFAULT_GOALS_MAX_TURNS)
}

pub fn parse_goals_max_turns(source: &str) -> usize {
    crate::document::parse_document(source)
        .map(|document| goals_max_turns_from_document(&document))
        .unwrap_or(DEFAULT_GOALS_MAX_TURNS)
}

/// `loops.{min_interval_seconds,max_ticks,self_paced_floor_seconds,self_paced_ceiling_seconds}`.
pub fn loops_config_from_document(document: &Value) -> LoopsConfig {
    let min_interval_seconds = configured_int(
        document,
        "loops",
        "min_interval_seconds",
        DEFAULT_LOOP_MIN_INTERVAL_SECONDS,
        5,
    );
    let max_ticks = configured_int(
        document,
        "loops",
        "max_ticks",
        DEFAULT_LOOP_MAX_TICKS as i64,
        0,
    );
    let self_paced_floor_seconds = configured_int(
        document,
        "loops",
        "self_paced_floor_seconds",
        DEFAULT_LOOP_SELF_PACED_FLOOR_SECONDS,
        10,
    );
    let default_ceiling = self_paced_floor_seconds.max(DEFAULT_LOOP_SELF_PACED_CEILING_SECONDS);
    let self_paced_ceiling_seconds = configured_int(
        document,
        "loops",
        "self_paced_ceiling_seconds",
        default_ceiling,
        self_paced_floor_seconds,
    );
    LoopsConfig {
        min_interval_seconds,
        max_ticks: usize::try_from(max_ticks).unwrap_or(DEFAULT_LOOP_MAX_TICKS),
        self_paced_floor_seconds,
        self_paced_ceiling_seconds,
    }
}

pub fn parse_loops_config(source: &str) -> LoopsConfig {
    crate::document::parse_document(source)
        .map(|document| loops_config_from_document(&document))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goals_and_loops_defaults_match_upstream() {
        assert_eq!(parse_goals_max_turns(""), 20);
        assert_eq!(parse_goals_max_turns("goals: {max_turns: 0}"), 20);
        assert_eq!(parse_goals_max_turns("goals: {max_turns: '7'}"), 7);
        assert_eq!(parse_loops_config(""), LoopsConfig::default());
    }

    #[test]
    fn loops_clamps_floors_and_keeps_defaults_on_garbage() {
        let config = parse_loops_config(
            "loops:\n  min_interval_seconds: 1\n  max_ticks: 0\n  self_paced_floor_seconds: 2\n  self_paced_ceiling_seconds: 25\n",
        );
        assert_eq!(config.min_interval_seconds, 5);
        assert_eq!(config.max_ticks, 0);
        assert_eq!(config.self_paced_floor_seconds, 10);
        assert_eq!(config.self_paced_ceiling_seconds, 25);
        let config = parse_loops_config(
            "loops:\n  min_interval_seconds: fast\n  max_ticks: nope\n  self_paced_floor_seconds: 999\n",
        );
        assert_eq!(
            config.min_interval_seconds,
            DEFAULT_LOOP_MIN_INTERVAL_SECONDS
        );
        assert_eq!(config.max_ticks, DEFAULT_LOOP_MAX_TICKS);
        assert_eq!(config.self_paced_floor_seconds, 999);
        assert_eq!(config.self_paced_ceiling_seconds, 999);
    }
}
