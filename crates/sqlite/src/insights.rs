//! Local session insights: token/cost aggregates, model and platform breakdowns and top sessions.
//!
//! Ports the SQLite-backed slice of `agent/insights.py::InsightsEngine`: the port reads the
//! `session_model_usage` ledger, message timestamps and session metadata instead of the Python
//! usage-analytics reader. Tool/skill pattern analysis remains a gap.

use std::path::Path;

use hermes_runtime::AdapterError;
use rusqlite::{Connection, params};

#[derive(Clone, Debug, PartialEq)]
pub struct InsightsModel {
    pub model: String,
    pub api_calls: u64,
    pub tokens: u64,
    pub cost: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InsightsSession {
    pub session_id: String,
    pub tokens: u64,
    pub cost: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InsightsReport {
    pub days: u32,
    pub source: Option<String>,
    pub sessions: u64,
    pub messages: u64,
    pub tokens: u64,
    pub cost: f64,
    pub estimated_cost_sessions: u64,
    pub included_cost_sessions: u64,
    pub unknown_cost_sessions: u64,
    pub models: Vec<InsightsModel>,
    pub platforms: Vec<(String, u64)>,
    pub tools: Vec<(String, u64)>,
    pub skills: Vec<(String, u64)>,
    pub activity: Vec<(String, u64)>,
    pub hours: Vec<(u32, u64)>,
    pub weekdays: Vec<(String, u64)>,
    pub active_days: u64,
    pub max_streak: u64,
    pub top_sessions: Vec<InsightsSession>,
}

fn empty_report(days: u32, source: Option<&str>) -> InsightsReport {
    InsightsReport {
        days,
        source: source.map(str::to_owned),
        sessions: 0,
        messages: 0,
        tokens: 0,
        cost: 0.0,
        estimated_cost_sessions: 0,
        included_cost_sessions: 0,
        unknown_cost_sessions: 0,
        models: Vec::new(),
        platforms: Vec::new(),
        tools: Vec::new(),
        skills: Vec::new(),
        activity: Vec::new(),
        hours: (0..24).map(|hour| (hour, 0)).collect(),
        weekdays: [
            ("Mon", 0),
            ("Tue", 0),
            ("Wed", 0),
            ("Thu", 0),
            ("Fri", 0),
            ("Sat", 0),
            ("Sun", 0),
        ]
        .into_iter()
        .map(|(day, count)| (day.to_owned(), count))
        .collect(),
        active_days: 0,
        max_streak: 0,
        top_sessions: Vec::new(),
    }
}

/// Generate an insights report for the last `days` days, optionally filtered by source.
pub fn insights_report(
    root: &Path,
    days: u32,
    source: Option<&str>,
) -> Result<InsightsReport, AdapterError> {
    let db_path = root.join("sessions.sqlite3");
    if !db_path.is_file() {
        return Ok(empty_report(days, source));
    }
    let connection: Connection = crate::connect_existing(&db_path)?;
    let has_table = |name: &str| -> rusqlite::Result<bool> {
        connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [name],
            |row| row.get(0),
        )
    };
    let has_usage = has_table("session_model_usage")?;
    let has_metadata = has_table("session_metadata")?;
    let has_messages = has_table("messages")?;
    let cutoff = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
        - f64::from(days) * 86_400.0;
    let source = source.map(str::trim).filter(|source| !source.is_empty());
    let mut report = empty_report(days, source);

    if has_metadata {
        let sql = "SELECT COUNT(*) FROM session_metadata \
             WHERE COALESCE(started_at, 0) >= ?1 \
             AND (?2 IS NULL OR COALESCE(source, 'cli') = ?2)";
        report.sessions =
            connection.query_row(sql, params![cutoff, source], |row| row.get::<_, i64>(0))? as u64;

        if has_metadata {
            let mut costs = connection.prepare(
                "SELECT COALESCE(cost_status, 'unknown'), COUNT(*) FROM session_metadata \
                 WHERE COALESCE(started_at, 0) >= ?1 AND (?2 IS NULL OR COALESCE(source, 'cli') = ?2) \
                 GROUP BY COALESCE(cost_status, 'unknown')",
            )?;
            for row in costs.query_map(params![cutoff, source], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
            })? {
                let (status, count) = row?;
                match status.as_str() {
                    "estimated" => report.estimated_cost_sessions += count,
                    "included" => report.included_cost_sessions += count,
                    _ => report.unknown_cost_sessions += count,
                }
            }
        }
        let mut statement = connection.prepare(
            "SELECT COALESCE(source, 'cli'), COUNT(*) FROM session_metadata \
             WHERE COALESCE(started_at, 0) >= ?1 AND (?2 IS NULL OR COALESCE(source, 'cli') = ?2) \
             GROUP BY COALESCE(source, 'cli') ORDER BY COUNT(*) DESC",
        )?;
        let rows = statement.query_map(params![cutoff, source], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
        })?;
        for row in rows {
            report.platforms.push(row?);
        }
    }

    if has_metadata {
        let mut statement = connection.prepare(
            "SELECT COALESCE(started_at, ended_at, 0) FROM session_metadata \
             WHERE COALESCE(started_at, 0) >= ?1 AND (?2 IS NULL OR COALESCE(source, 'cli') = ?2)",
        )?;
        let rows = statement.query_map(params![cutoff, source], |row| row.get::<_, f64>(0))?;
        use chrono::{Datelike, Timelike};
        let mut by_day: std::collections::HashMap<chrono::NaiveDate, u64> =
            std::collections::HashMap::new();
        let mut by_hour = [0u64; 24];
        let mut by_weekday = [0u64; 7];
        for row in rows {
            let stamp = row?;
            let Some(instant) = chrono::DateTime::from_timestamp(stamp as i64, 0) else {
                continue;
            };
            *by_day.entry(instant.date_naive()).or_insert(0) += 1;
            by_hour[instant.hour() as usize] += 1;
            by_weekday[instant.weekday().num_days_from_monday() as usize] += 1;
        }
        report.weekdays = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
            .iter()
            .enumerate()
            .map(|(index, day)| ((*day).to_owned(), by_weekday[index]))
            .collect();
        report.hours = by_hour
            .iter()
            .enumerate()
            .map(|(hour, count)| (hour as u32, *count))
            .collect();
        report.active_days = by_day.len() as u64;
        let mut dates = by_day.keys().copied().collect::<Vec<_>>();
        dates.sort();
        let mut streak = 0u64;
        let mut best = 0u64;
        let mut previous: Option<chrono::NaiveDate> = None;
        for date in dates {
            streak = match previous {
                Some(previous) if date.signed_duration_since(previous).num_days() == 1 => {
                    streak + 1
                }
                _ => 1,
            };
            best = best.max(streak);
            previous = Some(date);
        }
        report.max_streak = best;
        let mut days = by_day.into_iter().collect::<Vec<_>>();
        days.sort_by_key(|(date, _)| *date);
        report.activity = days
            .into_iter()
            .map(|(date, count)| (date.format("%b %d").to_string(), count))
            .collect();
    }

    if has_messages {
        let sql = if has_metadata {
            if source.is_some() {
                "SELECT COUNT(*) FROM messages m \
                 JOIN session_metadata sm ON sm.session_id = m.session_id \
                 WHERE COALESCE(sm.started_at, 0) >= ?1 AND COALESCE(sm.source, 'cli') = ?2"
            } else {
                "SELECT COUNT(*) FROM messages m \
                 JOIN session_metadata sm ON sm.session_id = m.session_id \
                 WHERE COALESCE(sm.started_at, 0) >= ?1 AND ?2 IS NULL"
            }
        } else {
            "SELECT COUNT(*) FROM messages WHERE ?2 IS NULL"
        };
        report.messages =
            connection.query_row(sql, params![cutoff, source], |row| row.get::<_, i64>(0))? as u64;
    }

    if has_messages {
        let sql = if has_metadata {
            if source.is_some() {
                "SELECT m.payload FROM messages m \
                 JOIN session_metadata sm ON sm.session_id = m.session_id \
                 WHERE COALESCE(sm.started_at, 0) >= ?1 AND COALESCE(sm.source, 'cli') = ?2"
            } else {
                "SELECT m.payload FROM messages m \
                 JOIN session_metadata sm ON sm.session_id = m.session_id \
                 WHERE COALESCE(sm.started_at, 0) >= ?1 AND ?2 IS NULL"
            }
        } else {
            "SELECT payload FROM messages WHERE ?2 IS NULL"
        };
        let mut statement = connection.prepare(sql)?;
        let rows = statement.query_map(params![cutoff, source], |row| row.get::<_, String>(0))?;
        let mut counts: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        let mut skill_counts: std::collections::HashMap<String, u64> =
            std::collections::HashMap::new();
        for row in rows {
            let Ok(payload) = serde_json::from_str::<serde_json::Value>(&row?) else {
                continue;
            };
            if payload.get("role").and_then(serde_json::Value::as_str)
                != Some("assistant_tool_calls")
            {
                continue;
            }
            if let Some(calls) = payload.get("calls").and_then(serde_json::Value::as_array) {
                for call in calls {
                    if let Some(name) = call.get("name").and_then(serde_json::Value::as_str) {
                        *counts.entry(name.to_owned()).or_insert(0) += 1;
                        if matches!(name, "skill_view" | "skill_manage") {
                            let arguments = call.get("arguments");
                            let skill = arguments
                                .and_then(|arguments| arguments.get("name"))
                                .or_else(|| arguments.and_then(|arguments| arguments.get("skill")))
                                .and_then(serde_json::Value::as_str)
                                .map(str::trim)
                                .filter(|skill| !skill.is_empty());
                            if let Some(skill) = skill {
                                *skill_counts.entry(skill.to_owned()).or_insert(0) += 1;
                            }
                        }
                    }
                }
            }
        }
        report.tools = counts.into_iter().collect();
        report
            .tools
            .sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
        report.skills = skill_counts.into_iter().collect();
        report
            .skills
            .sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
    }

    if !has_usage {
        return Ok(report);
    }
    let usage_join = if has_metadata {
        "LEFT JOIN session_metadata sm ON sm.session_id = smu.session_id"
    } else {
        ""
    };
    let usage_source = if has_metadata {
        "AND (?2 IS NULL OR COALESCE(sm.source, 'cli') = ?2)"
    } else {
        "AND ?2 IS NULL"
    };
    let tokens =
        "(smu.input_tokens + smu.output_tokens + smu.cache_read_tokens + smu.cache_write_tokens)";
    let cost = "CASE WHEN smu.actual_cost_usd > 0 THEN smu.actual_cost_usd ELSE smu.estimated_cost_usd END";
    let usage_sql = format!(
        "SELECT smu.session_id, smu.model, smu.api_call_count, {tokens}, {cost} \
         FROM session_model_usage smu {usage_join} \
         WHERE COALESCE(smu.last_seen, smu.first_seen, 0) >= ?1 {usage_source}"
    );
    let mut statement = connection.prepare(&usage_sql)?;
    let rows = statement.query_map(params![cutoff, source], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)? as u64,
            row.get::<_, i64>(3)? as u64,
            row.get::<_, f64>(4)?,
        ))
    })?;
    let mut by_model: std::collections::HashMap<String, InsightsModel> =
        std::collections::HashMap::new();
    let mut by_session: std::collections::HashMap<String, InsightsSession> =
        std::collections::HashMap::new();
    for row in rows {
        let (session_id, model, api_calls, tokens, cost) = row?;
        report.tokens += tokens;
        report.cost += cost;
        let entry = by_model.entry(model.clone()).or_insert(InsightsModel {
            model,
            api_calls: 0,
            tokens: 0,
            cost: 0.0,
        });
        entry.api_calls += api_calls;
        entry.tokens += tokens;
        entry.cost += cost;
        let entry = by_session
            .entry(session_id.clone())
            .or_insert(InsightsSession {
                session_id,
                tokens: 0,
                cost: 0.0,
            });
        entry.tokens += tokens;
        entry.cost += cost;
    }
    report.models = by_model.into_values().collect();
    report.models.sort_by(|left, right| {
        right
            .tokens
            .cmp(&left.tokens)
            .then(left.model.cmp(&right.model))
    });
    report.top_sessions = by_session.into_values().collect();
    report.top_sessions.sort_by(|left, right| {
        right
            .tokens
            .cmp(&left.tokens)
            .then(left.session_id.cmp(&right.session_id))
    });
    report.top_sessions.truncate(5);
    Ok(report)
}
