//! Shared time/filter parsing for `hermes sessions prune` / `archive` / `export`.
//!
//! Ports upstream `hermes_cli/session_filters.py` (`parse_duration_seconds`,
//! `parse_point_in_time`, `format_epoch`, `build_prune_filters`, `describe_filters`).

use anyhow::{Result, anyhow};
use chrono::{Local, LocalResult, NaiveDate, NaiveDateTime, TimeZone as _};
use clap::Args;
use hermes_sqlite::SessionFilters;

/// Every filter flag upstream's `_add_session_filter_args` adds to `export`, `prune` and `archive`.
#[derive(Args, Clone, Debug, Default)]
pub struct FilterArgs {
    /// Only match sessions last active before AGE (duration like '5h'/'2d', bare number of days, or an
    /// ISO timestamp).
    #[arg(long, value_name = "AGE")]
    pub older_than: Option<String>,
    /// Only match sessions active within the last AGE (e.g. '5h', '2d') or after an ISO timestamp.
    #[arg(long, value_name = "AGE")]
    pub newer_than: Option<String>,
    /// Only match sessions started before TIME (duration ago like '5h', or ISO timestamp like
    /// '2026-07-05 14:30').
    #[arg(long, value_name = "TIME")]
    pub before: Option<String>,
    /// Only match sessions started at/after TIME (duration ago like '5h', or ISO timestamp).
    #[arg(long, value_name = "TIME")]
    pub after: Option<String>,
    /// Only match sessions from this source.
    #[arg(long)]
    pub source: Option<String>,
    /// Only match sessions whose title contains this substring.
    #[arg(long)]
    pub title: Option<String>,
    /// Only match sessions with this end reason.
    #[arg(long)]
    pub end_reason: Option<String>,
    /// Only match sessions whose working directory is under this path.
    #[arg(long)]
    pub cwd: Option<String>,
    /// Only match sessions with >= N messages.
    #[arg(long)]
    pub min_messages: Option<i64>,
    /// Only match sessions with <= N messages.
    #[arg(long)]
    pub max_messages: Option<i64>,
    /// Only match sessions whose model name contains this substring (e.g. 'sonnet', 'gpt-5').
    #[arg(long)]
    pub model: Option<String>,
    /// Only match sessions billed through this provider (e.g. openrouter, anthropic, nous).
    #[arg(long)]
    pub provider: Option<String>,
    /// Only match sessions from this user ID.
    #[arg(long)]
    pub user: Option<String>,
    /// Only match sessions from this chat/channel ID.
    #[arg(long)]
    pub chat_id: Option<String>,
    /// Only match sessions with this chat type (e.g. dm, group).
    #[arg(long)]
    pub chat_type: Option<String>,
    /// Only match sessions whose git branch contains this substring.
    #[arg(long)]
    pub branch: Option<String>,
    /// Only match sessions with >= N total tokens (input+output).
    #[arg(long)]
    pub min_tokens: Option<i64>,
    /// Only match sessions with <= N total tokens (input+output).
    #[arg(long)]
    pub max_tokens: Option<i64>,
    /// Only match sessions costing >= N USD (actual or estimated).
    #[arg(long)]
    pub min_cost: Option<f64>,
    /// Only match sessions costing <= N USD (actual or estimated).
    #[arg(long)]
    pub max_cost: Option<f64>,
    /// Only match sessions with >= N tool calls.
    #[arg(long)]
    pub min_tool_calls: Option<i64>,
    /// Only match sessions with <= N tool calls.
    #[arg(long)]
    pub max_tool_calls: Option<i64>,
    /// List matching sessions without changing anything.
    #[arg(long)]
    pub dry_run: bool,
    /// Skip confirmation.
    #[arg(short = 'y', long)]
    pub yes: bool,
}

/// The parsed filter set: the store query, the `--older-than` bound (the store query has no
/// "last active before"), and the upstream description used in prompts.
pub struct Built {
    pub filters: SessionFilters,
    /// Sessions must have been last active before this epoch.
    pub older_than: Option<f64>,
    pub description: String,
}

impl FilterArgs {
    fn any(&self) -> bool {
        self.older_than.is_some()
            || self.newer_than.is_some()
            || self.before.is_some()
            || self.after.is_some()
            || self.source.is_some()
            || self.title.is_some()
            || self.end_reason.is_some()
            || self.cwd.is_some()
            || self.min_messages.is_some()
            || self.max_messages.is_some()
            || self.model.is_some()
            || self.provider.is_some()
            || self.user.is_some()
            || self.chat_id.is_some()
            || self.chat_type.is_some()
            || self.branch.is_some()
            || self.min_tokens.is_some()
            || self.max_tokens.is_some()
            || self.min_cost.is_some()
            || self.max_cost.is_some()
            || self.min_tool_calls.is_some()
            || self.max_tool_calls.is_some()
    }

    /// Whether any selection flag is present (`--dry-run`/`--yes` are not selectors).
    pub fn has_filter(&self) -> bool {
        self.any()
    }

    /// Upstream `build_prune_filters` + `describe_filters`. `limit`/`show_all` select every
    /// session the store lists so no command truncates its candidate set.
    pub fn build(&self, limit: u32) -> Result<Built> {
        let older = self
            .older_than
            .as_deref()
            .map(|value| parse_point_in_time(value, "--older-than"))
            .transpose()?;
        let newer = self
            .newer_than
            .as_deref()
            .map(|value| parse_point_in_time(value, "--newer-than"))
            .transpose()?;
        let before = self
            .before
            .as_deref()
            .map(|value| parse_point_in_time(value, "--before"))
            .transpose()?;
        let after = self
            .after
            .as_deref()
            .map(|value| parse_point_in_time(value, "--after"))
            .transpose()?;
        for (low, high, label, low_flag, high_flag) in [
            (after, before, "start-time", "--after", "--before"),
            (newer, older, "activity", "--newer-than", "--older-than"),
        ] {
            if let (Some(low), Some(high)) = (low, high)
                && low >= high
            {
                return Err(anyhow!(
                    "Empty {label} window: the {low_flag} bound ({}) is not earlier than the {high_flag} bound ({}).",
                    format_epoch(Some(low)),
                    format_epoch(Some(high))
                ));
            }
        }
        let mut parts = Vec::new();
        for (value, template) in [
            (older, "last active before"),
            (newer, "last active after"),
            (before, "started before"),
            (after, "started after"),
        ] {
            if let Some(value) = value {
                parts.push(format!("{template} {}", format_epoch(Some(value))));
            }
        }
        let text = |value: &Option<String>, template: &str, parts: &mut Vec<String>| {
            if let Some(value) = value.as_deref().filter(|value| !value.is_empty()) {
                parts.push(template.replace("{v}", value));
            }
        };
        let number = |value: Option<String>, template: &str, parts: &mut Vec<String>| {
            if let Some(value) = value {
                parts.push(template.replace("{v}", &value));
            }
        };
        text(&self.source, "source '{v}'", &mut parts);
        text(&self.title, "title contains '{v}'", &mut parts);
        text(&self.end_reason, "end reason '{v}'", &mut parts);
        text(&self.cwd, "cwd under '{v}'", &mut parts);
        number(
            self.min_messages.map(|v| v.to_string()),
            ">= {v} messages",
            &mut parts,
        );
        number(
            self.max_messages.map(|v| v.to_string()),
            "<= {v} messages",
            &mut parts,
        );
        text(&self.model, "model contains '{v}'", &mut parts);
        text(&self.provider, "provider '{v}'", &mut parts);
        text(&self.user, "user '{v}'", &mut parts);
        text(&self.chat_id, "chat '{v}'", &mut parts);
        text(&self.chat_type, "chat type '{v}'", &mut parts);
        text(&self.branch, "git branch contains '{v}'", &mut parts);
        number(
            self.min_tokens.map(|v| v.to_string()),
            ">= {v} tokens",
            &mut parts,
        );
        number(
            self.max_tokens.map(|v| v.to_string()),
            "<= {v} tokens",
            &mut parts,
        );
        number(self.min_cost.map(python_float), ">= ${v}", &mut parts);
        number(self.max_cost.map(python_float), "<= ${v}", &mut parts);
        number(
            self.min_tool_calls.map(|v| v.to_string()),
            ">= {v} tool calls",
            &mut parts,
        );
        number(
            self.max_tool_calls.map(|v| v.to_string()),
            "<= {v} tool calls",
            &mut parts,
        );
        let description = if parts.is_empty() {
            "no filters (all ended sessions)".to_owned()
        } else {
            parts.join(", ")
        };
        let filters = SessionFilters {
            limit,
            show_all: true,
            source: self.source.clone(),
            title: self.title.clone(),
            min_messages: self.min_messages,
            max_messages: self.max_messages,
            min_tokens: self.min_tokens,
            max_tokens: self.max_tokens,
            min_cost: self.min_cost,
            max_cost: self.max_cost,
            min_tool_calls: self.min_tool_calls,
            max_tool_calls: self.max_tool_calls,
            newer_than: newer,
            before,
            after,
            end_reason: self.end_reason.clone(),
            cwd: self.cwd.clone(),
            model: self.model.clone(),
            provider: self.provider.clone(),
            user: self.user.clone(),
            chat_id: self.chat_id.clone(),
            chat_type: self.chat_type.clone(),
            branch: self.branch.clone(),
            ..SessionFilters::default()
        };
        Ok(Built {
            filters,
            older_than: older,
            description,
        })
    }
}

/// Python `str(float)`: `1.0` -> `1.0`, `0.5` -> `0.5`.
fn python_float(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e16 {
        format!("{value:.1}")
    } else {
        value.to_string()
    }
}

fn unit_seconds(unit: &str) -> Option<f64> {
    match unit {
        "s" | "sec" | "secs" | "second" | "seconds" => Some(1.0),
        "m" | "min" | "mins" | "minute" | "minutes" => Some(60.0),
        "h" | "hr" | "hrs" | "hour" | "hours" => Some(3600.0),
        "d" | "day" | "days" => Some(86_400.0),
        "w" | "wk" | "wks" | "week" | "weeks" => Some(604_800.0),
        _ => None,
    }
}

/// `5h` / `30m` / `2d` / `1w` / `90` (bare = days) as seconds; `None` when it is not a duration.
pub fn parse_duration_seconds(value: &str) -> Option<f64> {
    let lowered = value.trim().to_lowercase();
    let split = lowered
        .find(|character: char| !(character.is_ascii_digit() || character == '.'))
        .unwrap_or(lowered.len());
    let (number, unit) = lowered.split_at(split);
    // `\d+(\.\d+)?`
    let valid = !number.is_empty()
        && !number.starts_with('.')
        && !number.ends_with('.')
        && number.matches('.').count() <= 1;
    if !valid {
        return None;
    }
    let amount: f64 = number.parse().ok()?;
    let unit = unit.trim_start();
    if unit.is_empty() {
        return Some(amount * 86_400.0);
    }
    Some(amount * unit_seconds(unit)?)
}

fn now_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn local_epoch(naive: NaiveDateTime) -> Option<f64> {
    match Local.from_local_datetime(&naive) {
        LocalResult::Single(value) => Some(value.timestamp() as f64),
        LocalResult::Ambiguous(first, _) => Some(first.timestamp() as f64),
        LocalResult::None => None,
    }
}

/// A duration means "that long ago"; an ISO timestamp is taken as-is (naive = local time).
pub fn parse_point_in_time(value: &str, flag: &str) -> Result<f64> {
    let trimmed = value.trim();
    if let Some(seconds) = parse_duration_seconds(trimmed) {
        return Ok(now_epoch() - seconds);
    }
    let invalid = || {
        anyhow!(
            "Invalid value for {flag}: '{value}'. Use a duration like '5h', '30m', '2d', '1w', a bare number of days, or an ISO timestamp like '2026-07-05' or '2026-07-05 14:30'."
        )
    };
    let normalized = trimmed
        .strip_suffix(['Z', 'z'])
        .map_or_else(|| trimmed.to_owned(), |rest| format!("{rest}+00:00"));
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(&normalized.replacen(' ', "T", 1)) {
        return Ok(parsed.timestamp() as f64);
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M%:z",
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M%:z",
    ] {
        if let Ok(parsed) = chrono::DateTime::parse_from_str(&normalized, format) {
            return Ok(parsed.timestamp() as f64);
        }
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, format) {
            return local_epoch(naive).ok_or_else(invalid);
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return date
            .and_hms_opt(0, 0, 0)
            .and_then(local_epoch)
            .ok_or_else(invalid);
    }
    Err(invalid())
}

/// A short local-time string; `-` when unset or corrupt.
pub fn format_epoch(timestamp: Option<f64>) -> String {
    timestamp
        .filter(|value| value.is_finite() && *value > 0.0)
        .and_then(|value| Local.timestamp_opt(value as i64, 0).single())
        .map_or_else(
            || "-".to_owned(),
            |value| value.format("%Y-%m-%d %H:%M").to_string(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_follow_upstream_units() {
        assert_eq!(parse_duration_seconds("90"), Some(90.0 * 86_400.0));
        assert_eq!(parse_duration_seconds("5h"), Some(18_000.0));
        assert_eq!(parse_duration_seconds("2 days"), Some(172_800.0));
        assert_eq!(parse_duration_seconds("1.5w"), Some(907_200.0));
        assert_eq!(parse_duration_seconds("30MIN"), Some(1_800.0));
        assert_eq!(parse_duration_seconds("2026-07-05"), None);
        assert_eq!(parse_duration_seconds("-1d"), None);
        assert_eq!(parse_duration_seconds("5x"), None);
    }

    #[test]
    fn points_in_time_accept_iso_forms_and_reject_garbage() {
        for value in [
            "2026-07-05",
            "2026-07-05 14:30",
            "2026-07-05T14:30:00",
            "2026-07-05T14:30:00Z",
            "2026-07-05 14:30:00+02:00",
        ] {
            assert!(parse_point_in_time(value, "--after").is_ok(), "{value}");
        }
        let error = parse_point_in_time("yesterday", "--before").unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("Invalid value for --before: 'yesterday'.")
        );
    }

    #[test]
    fn empty_windows_are_refused() {
        let args = FilterArgs {
            after: Some("2026-07-05".to_owned()),
            before: Some("2026-07-01".to_owned()),
            ..FilterArgs::default()
        };
        let error = args.build(10).err().expect("empty window");
        assert!(error.to_string().starts_with("Empty start-time window"));
    }
}
