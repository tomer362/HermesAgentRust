//! Local session insights: a port of `agent/insights.py::InsightsEngine.generate` over the
//! port's `session_metadata` / `session_model_usage` / `messages` tables.
//!
//! Every read is scoped by the *session's* `started_at` (upstream's `_GET_*` statements all use
//! `WHERE s.started_at >= ?`, never `COALESCE(ended_at, started_at)`), a NULL `source` counts as
//! `cli` (the store-wide convention), and reasoning tokens are carried per model but never added
//! to the token totals (`_TOKEN_KEYS` omits them).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use chrono::{Datelike, Local, TimeZone, Timelike};
use hermes_contracts::TokenUsage;
use hermes_runtime::AdapterError;
use hermes_runtime::pricing::{BillingRoute, estimate_usage_cost};
use rusqlite::types::Value as Cell;
use rusqlite::{Connection, params};
use serde_json::Value;

/// `hermes_cli.timefmt.EPOCH_MAX`.
const EPOCH_MAX: f64 = 4_200_000_000.0;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct InsightsOverview {
    pub total_sessions: u64,
    pub total_messages: u64,
    pub total_tool_calls: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cache_read_tokens: u64,
    pub total_cache_write_tokens: u64,
    pub total_tokens: u64,
    pub estimated_cost: f64,
    pub actual_cost: f64,
    pub total_hours: f64,
    pub avg_session_duration: f64,
    pub avg_messages_per_session: f64,
    pub avg_tokens_per_session: f64,
    pub user_messages: u64,
    pub assistant_messages: u64,
    pub tool_messages: u64,
    pub date_range_start: Option<f64>,
    pub date_range_end: Option<f64>,
    pub models_with_pricing: Vec<String>,
    pub models_without_pricing: Vec<String>,
    pub unknown_cost_sessions: u64,
    pub included_cost_sessions: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct InsightsModel {
    pub model: String,
    pub sessions: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub api_calls: u64,
    pub tool_calls: u64,
    pub cost: f64,
    pub actual_cost: f64,
    pub cost_status: String,
    pub has_pricing: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct InsightsPlatform {
    pub platform: String,
    pub sessions: u64,
    pub messages: u64,
    pub total_tokens: u64,
    pub tool_calls: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InsightsTool {
    pub tool: String,
    pub count: u64,
    pub percentage: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InsightsSkill {
    pub skill: String,
    pub view_count: u64,
    pub manage_count: u64,
    pub total_count: u64,
    pub percentage: f64,
    pub last_used_at: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct InsightsSkills {
    pub total_skill_loads: u64,
    pub total_skill_edits: u64,
    pub total_skill_actions: u64,
    pub distinct_skills_used: u64,
    pub top_skills: Vec<InsightsSkill>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct InsightsActivity {
    /// `(Mon..Sun, count)`.
    pub by_day: Vec<(String, u64)>,
    /// `(0..24, count)`.
    pub by_hour: Vec<(u32, u64)>,
    pub busiest_day: (String, u64),
    pub busiest_hour: (u32, u64),
    pub active_days: u64,
    pub max_streak: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InsightsTopSession {
    pub label: String,
    pub session_id: String,
    pub value: String,
    pub date: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct InsightsReport {
    pub days: u32,
    pub source_filter: Option<String>,
    pub empty: bool,
    pub overview: InsightsOverview,
    pub models: Vec<InsightsModel>,
    pub platforms: Vec<InsightsPlatform>,
    pub tools: Vec<InsightsTool>,
    pub skills: InsightsSkills,
    pub activity: InsightsActivity,
    pub top_sessions: Vec<InsightsTopSession>,
}

#[derive(Clone, Debug, Default)]
struct Session {
    id: String,
    source: String,
    model: String,
    started_at: Option<f64>,
    ended_at: Option<f64>,
    message_count: Option<u64>,
    tool_call_count: Option<u64>,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    billing_provider: String,
    billing_base_url: String,
    estimated_cost_usd: f64,
    actual_cost_usd: f64,
    cost_status: String,
    api_call_count: u64,
}

fn empty_report(days: u32, source: Option<&str>) -> InsightsReport {
    InsightsReport {
        days,
        source_filter: source.map(str::to_owned),
        empty: true,
        ..InsightsReport::default()
    }
}

/// `coerce_epoch`: numbers and numeric strings inside `0..=EPOCH_MAX`, else `None`.
fn coerce_epoch(cell: &Cell) -> Option<f64> {
    let value = match cell {
        Cell::Integer(value) => *value as f64,
        Cell::Real(value) => *value,
        Cell::Text(text) if !text.trim().is_empty() => text.trim().parse().ok()?,
        _ => return None,
    };
    (0.0..=EPOCH_MAX).contains(&value).then_some(value)
}

fn cell_u64(cell: &Cell) -> u64 {
    match cell {
        Cell::Integer(value) => (*value).max(0) as u64,
        Cell::Real(value) => value.max(0.0) as u64,
        Cell::Text(text) => text.trim().parse::<f64>().map_or(0, |v| v.max(0.0) as u64),
        _ => 0,
    }
}

fn cell_f64(cell: &Cell) -> f64 {
    match cell {
        Cell::Integer(value) => *value as f64,
        Cell::Real(value) => *value,
        Cell::Text(text) => text.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn cell_text(cell: &Cell) -> String {
    match cell {
        Cell::Text(text) => text.clone(),
        _ => String::new(),
    }
}

fn short_model(model: &str) -> String {
    let name = model.rsplit('/').next().unwrap_or("");
    if model.is_empty() {
        "unknown".to_owned()
    } else {
        name.to_owned()
    }
}

fn route(model: &str, provider: &str, base_url: &str) -> BillingRoute {
    BillingRoute {
        provider: provider.to_owned(),
        model: model.to_owned(),
        base_url: base_url.to_owned(),
    }
}

fn usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> TokenUsage {
    TokenUsage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        ..TokenUsage::default()
    }
}

/// `has_known_pricing`: the route prices as estimated or subscription-included.
fn has_known_pricing(model: &str, provider: &str, base_url: &str) -> bool {
    estimate_usage_cost(&route(model, provider, base_url), &TokenUsage::default()).status
        != "unknown"
}

fn column_set(connection: &Connection, table: &str) -> rusqlite::Result<HashSet<String>> {
    let mut statement = connection.prepare("SELECT name FROM pragma_table_info(?1)")?;
    statement
        .query_map([table], |row| row.get::<_, String>(0))?
        .collect()
}

fn has_table(connection: &Connection, name: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )
}

const SOURCE_SQL: &str = "COALESCE(sm.source, 'cli')";

/// Arguments of a call as an object, whether stored as an object or a JSON string.
fn call_arguments(call: &Value) -> Option<serde_json::Map<String, Value>> {
    match call.get("arguments")? {
        Value::Object(map) => Some(map.clone()),
        Value::String(text) => match serde_json::from_str::<Value>(text).ok()? {
            Value::Object(map) => Some(map),
            _ => None,
        },
        _ => None,
    }
}

#[derive(Default)]
struct MessageScan {
    user: u64,
    assistant: u64,
    tool: u64,
    rows_by_session: HashMap<String, u64>,
    calls_by_session: HashMap<String, u64>,
    /// per `(session, tool)` call counts.
    tool_calls: HashMap<(String, String), u64>,
    skills: HashMap<String, (u64, u64, Option<f64>)>,
}

/// Generate an insights report for the last `days` days, optionally filtered by source.
pub fn insights_report(
    root: &Path,
    days: u32,
    source: Option<&str>,
) -> Result<InsightsReport, AdapterError> {
    let source = source.map(str::trim).filter(|source| !source.is_empty());
    let db_path = root.join("sessions.sqlite3");
    if !db_path.is_file() {
        return Ok(empty_report(days, source));
    }
    let connection: Connection = crate::connect_existing(&db_path)?;
    if !has_table(&connection, "session_metadata")? {
        return Ok(empty_report(days, source));
    }
    let cutoff = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
        - f64::from(days) * 86_400.0;

    let sessions = load_sessions(&connection, cutoff, source)?;
    if sessions.is_empty() {
        return Ok(empty_report(days, source));
    }
    let scan = scan_messages(&connection, cutoff, source)?;
    let model_rows = load_model_usage(&connection, cutoff, source)?;

    let sessions: Vec<Session> = sessions
        .into_iter()
        .map(|mut session| {
            // Stores whose counters were never maintained: count the transcript instead.
            session.message_count = session
                .message_count
                .or_else(|| scan.rows_by_session.get(&session.id).copied());
            session.tool_call_count = session
                .tool_call_count
                .or_else(|| scan.calls_by_session.get(&session.id).copied());
            session
        })
        .collect();

    let models = compute_model_breakdown(&sessions, &model_rows);
    let tools = compute_tool_breakdown(&scan);
    let skills = compute_skill_breakdown(&scan);
    Ok(InsightsReport {
        days,
        source_filter: source.map(str::to_owned),
        empty: false,
        overview: compute_overview(&sessions, &scan, &models),
        platforms: compute_platform_breakdown(&sessions),
        activity: compute_activity(&sessions),
        top_sessions: compute_top_sessions(&sessions),
        models,
        tools,
        skills,
    })
}

fn load_sessions(
    connection: &Connection,
    cutoff: f64,
    source: Option<&str>,
) -> Result<Vec<Session>, AdapterError> {
    let columns = column_set(connection, "session_metadata")?;
    let pick = |name: &str| {
        if columns.contains(name) {
            format!("sm.{name}")
        } else {
            "NULL".to_owned()
        }
    };
    let source_expr = if columns.contains("source") {
        SOURCE_SQL.to_owned()
    } else {
        "'cli'".to_owned()
    };
    let names = [
        "model",
        "started_at",
        "ended_at",
        "message_count",
        "tool_call_count",
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
        "billing_provider",
        "billing_base_url",
        "estimated_cost_usd",
        "actual_cost_usd",
        "cost_status",
        "api_call_count",
    ];
    let selected = names.iter().map(|name| pick(name)).collect::<Vec<_>>();
    let sql = format!(
        "SELECT sm.session_id, {source_expr}, {} FROM session_metadata sm \
         WHERE sm.started_at >= ?1 AND (?2 IS NULL OR {source_expr} = ?2) \
         ORDER BY sm.started_at DESC",
        selected.join(", ")
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(params![cutoff, source], |row| {
        let cell = |index: usize| row.get::<_, Cell>(index);
        let counter = |index: usize| -> rusqlite::Result<Option<u64>> {
            Ok(match cell(index)? {
                Cell::Null => None,
                other => Some(cell_u64(&other)),
            })
        };
        Ok(Session {
            id: row.get(0)?,
            source: row.get(1)?,
            model: cell_text(&cell(2)?),
            started_at: coerce_epoch(&cell(3)?),
            ended_at: coerce_epoch(&cell(4)?),
            message_count: counter(5)?,
            tool_call_count: counter(6)?,
            input_tokens: cell_u64(&cell(7)?),
            output_tokens: cell_u64(&cell(8)?),
            cache_read_tokens: cell_u64(&cell(9)?),
            cache_write_tokens: cell_u64(&cell(10)?),
            billing_provider: cell_text(&cell(11)?),
            billing_base_url: cell_text(&cell(12)?),
            estimated_cost_usd: cell_f64(&cell(13)?),
            actual_cost_usd: cell_f64(&cell(14)?),
            cost_status: cell_text(&cell(15)?),
            api_call_count: cell_u64(&cell(16)?),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn scan_messages(
    connection: &Connection,
    cutoff: f64,
    source: Option<&str>,
) -> Result<MessageScan, AdapterError> {
    let mut scan = MessageScan::default();
    if !has_table(connection, "messages")? {
        return Ok(scan);
    }
    let message_columns = column_set(connection, "messages")?;
    let metadata_columns = column_set(connection, "session_metadata")?;
    let timestamp = if message_columns.contains("timestamp") {
        "m.timestamp"
    } else {
        "NULL"
    };
    let source_expr = if metadata_columns.contains("source") {
        SOURCE_SQL
    } else {
        "'cli'"
    };
    let sql = format!(
        "SELECT m.session_id, m.payload, {timestamp} FROM messages m \
         JOIN session_metadata sm ON sm.session_id = m.session_id \
         WHERE sm.started_at >= ?1 AND (?2 IS NULL OR {source_expr} = ?2) \
         ORDER BY m.sequence"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(params![cutoff, source], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Cell>(1)?,
            row.get::<_, Cell>(2)?,
        ))
    })?;
    for row in rows {
        let (session_id, payload, stamp) = row?;
        *scan.rows_by_session.entry(session_id.clone()).or_insert(0) += 1;
        let Cell::Text(payload) = payload else {
            continue;
        };
        let Ok(payload) = serde_json::from_str::<Value>(&payload) else {
            continue;
        };
        match payload.get("role").and_then(Value::as_str) {
            Some("user") => scan.user += 1,
            Some("assistant") => scan.assistant += 1,
            Some("tool") => scan.tool += 1,
            Some("assistant_tool_calls") => {
                scan.assistant += 1;
                let stamp = coerce_epoch(&stamp);
                for call in payload
                    .get("calls")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let Some(name) = call.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    if name.is_empty() {
                        continue;
                    }
                    *scan.calls_by_session.entry(session_id.clone()).or_insert(0) += 1;
                    *scan
                        .tool_calls
                        .entry((session_id.clone(), name.to_owned()))
                        .or_insert(0) += 1;
                    if matches!(name, "skill_view" | "skill_manage") {
                        let skill = call_arguments(call)
                            .and_then(|arguments| arguments.get("name").cloned())
                            .and_then(|name| name.as_str().map(str::to_owned))
                            .filter(|name| !name.trim().is_empty());
                        if let Some(skill) = skill {
                            let entry = scan.skills.entry(skill).or_insert((0, 0, None));
                            if name == "skill_view" {
                                entry.0 += 1;
                            } else {
                                entry.1 += 1;
                            }
                            if let Some(stamp) = stamp
                                && entry.2.is_none_or(|last| stamp > last)
                            {
                                entry.2 = Some(stamp);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(scan)
}

#[derive(Clone, Debug, Default)]
struct ModelUsageRow {
    session_id: String,
    model: String,
    billing_provider: String,
    billing_base_url: String,
    api_call_count: u64,
    counts: [u64; 4],
    reasoning_tokens: u64,
    estimated_cost_usd: f64,
    actual_cost_usd: f64,
    cost_status: String,
    cost_source: String,
}

fn load_model_usage(
    connection: &Connection,
    cutoff: f64,
    source: Option<&str>,
) -> Result<Vec<ModelUsageRow>, AdapterError> {
    if !has_table(connection, "session_model_usage")? {
        return Ok(Vec::new());
    }
    let metadata_columns = column_set(connection, "session_metadata")?;
    let source_expr = if metadata_columns.contains("source") {
        SOURCE_SQL
    } else {
        "'cli'"
    };
    let sql = format!(
        "SELECT u.session_id, u.model, u.billing_provider, u.billing_base_url, u.api_call_count, \
         u.input_tokens, u.output_tokens, u.cache_read_tokens, u.cache_write_tokens, \
         u.reasoning_tokens, u.estimated_cost_usd, u.actual_cost_usd, u.cost_status, u.cost_source \
         FROM session_model_usage u JOIN session_metadata sm ON sm.session_id = u.session_id \
         WHERE sm.started_at >= ?1 AND (?2 IS NULL OR {source_expr} = ?2) ORDER BY u.rowid"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(params![cutoff, source], |row| {
        let cell = |index: usize| row.get::<_, Cell>(index);
        Ok(ModelUsageRow {
            session_id: row.get(0)?,
            model: cell_text(&cell(1)?),
            billing_provider: cell_text(&cell(2)?),
            billing_base_url: cell_text(&cell(3)?),
            api_call_count: cell_u64(&cell(4)?),
            counts: [
                cell_u64(&cell(5)?),
                cell_u64(&cell(6)?),
                cell_u64(&cell(7)?),
                cell_u64(&cell(8)?),
            ],
            reasoning_tokens: cell_u64(&cell(9)?),
            estimated_cost_usd: cell_f64(&cell(10)?),
            actual_cost_usd: cell_f64(&cell(11)?),
            cost_status: cell_text(&cell(12)?),
            cost_source: cell_text(&cell(13)?),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

#[derive(Default)]
struct ModelAccumulator {
    model: String,
    sessions: HashSet<String>,
    counts: [u64; 4],
    reasoning_tokens: u64,
    api_calls: u64,
    tool_calls: u64,
    cost: f64,
    actual_cost: f64,
    cost_status: Option<String>,
    has_pricing: bool,
}

struct Counts {
    tokens: [u64; 4],
    reasoning_tokens: u64,
    api_calls: u64,
}

fn compute_model_breakdown(sessions: &[Session], rows: &[ModelUsageRow]) -> Vec<InsightsModel> {
    let mut order: Vec<ModelAccumulator> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();

    #[allow(clippy::too_many_arguments)]
    fn accumulate(
        order: &mut Vec<ModelAccumulator>,
        index: &mut HashMap<String, usize>,
        model: &str,
        provider: &str,
        base_url: &str,
        session_id: &str,
        counts: &Counts,
        stored: Option<(f64, String)>,
        actual_cost: f64,
    ) {
        let model = if model.is_empty() { "unknown" } else { model };
        let key = short_model(model);
        let position = *index.entry(key.clone()).or_insert_with(|| {
            order.push(ModelAccumulator {
                model: key.clone(),
                ..ModelAccumulator::default()
            });
            order.len() - 1
        });
        let data = &mut order[position];
        data.sessions.insert(session_id.to_owned());
        for (slot, value) in data.counts.iter_mut().zip(counts.tokens) {
            *slot += value;
        }
        data.reasoning_tokens += counts.reasoning_tokens;
        data.api_calls += counts.api_calls;
        let (estimate, status) = match stored {
            Some(stored) => stored,
            None => {
                let result = estimate_usage_cost(
                    &route(model, provider, base_url),
                    &usage(
                        counts.tokens[0],
                        counts.tokens[1],
                        counts.tokens[2],
                        counts.tokens[3],
                    ),
                );
                (result.amount_usd.unwrap_or(0.0), result.status.to_owned())
            }
        };
        data.cost += estimate;
        data.actual_cost += actual_cost;
        data.cost_status = Some(status);
        data.has_pricing = has_known_pricing(model, provider, base_url) || data.has_pricing;
    }

    #[derive(Default, Clone)]
    struct Totals {
        tokens: [u64; 4],
        api_calls: u64,
        estimated: f64,
        actual: f64,
    }
    let mut totals: HashMap<String, Totals> = HashMap::new();
    for row in rows {
        let entry = totals.entry(row.session_id.clone()).or_default();
        for (slot, value) in entry.tokens.iter_mut().zip(row.counts) {
            *slot += value;
        }
        entry.api_calls += row.api_call_count;
        entry.estimated += row.estimated_cost_usd;
        entry.actual += row.actual_cost_usd;
        let stored = (!row.cost_status.is_empty() || !row.cost_source.is_empty())
            .then(|| (row.estimated_cost_usd, nonempty_status(&row.cost_status)));
        accumulate(
            &mut order,
            &mut index,
            &row.model,
            &row.billing_provider,
            &row.billing_base_url,
            &row.session_id,
            &Counts {
                tokens: row.counts,
                reasoning_tokens: row.reasoning_tokens,
                api_calls: row.api_call_count,
            },
            stored,
            row.actual_cost_usd,
        );
    }

    // Reconcile against the session aggregate: legacy sessions, interrupted migrations and
    // absolute cumulative updates, without double-counting attributed route deltas.
    for session in sessions {
        let seen = totals.get(&session.id).cloned().unwrap_or_default();
        let aggregate = [
            session.input_tokens,
            session.output_tokens,
            session.cache_read_tokens,
            session.cache_write_tokens,
        ];
        let mut residual = [0u64; 4];
        for (slot, (total, seen)) in residual.iter_mut().zip(aggregate.iter().zip(seen.tokens)) {
            *slot = total.saturating_sub(seen);
        }
        let residual_calls = session.api_call_count.saturating_sub(seen.api_calls);
        let residual_cost = (session.estimated_cost_usd - seen.estimated).max(0.0);
        let residual_actual = (session.actual_cost_usd - seen.actual).max(0.0);
        if residual.iter().any(|value| *value > 0)
            || residual_calls > 0
            || residual_cost > 0.0
            || residual_actual > 0.0
        {
            accumulate(
                &mut order,
                &mut index,
                &session.model,
                &session.billing_provider,
                &session.billing_base_url,
                &session.id,
                &Counts {
                    tokens: residual,
                    reasoning_tokens: 0,
                    api_calls: residual_calls,
                },
                Some((residual_cost, nonempty_status(&session.cost_status))),
                residual_actual,
            );
        }
    }
    for session in sessions {
        if let Some(calls) = session.tool_call_count.filter(|calls| *calls > 0) {
            let key = short_model(&session.model);
            let position = *index.entry(key.clone()).or_insert_with(|| {
                order.push(ModelAccumulator {
                    model: key.clone(),
                    ..ModelAccumulator::default()
                });
                order.len() - 1
            });
            order[position].tool_calls += calls;
        }
    }
    let mut result = order
        .into_iter()
        .map(|data| InsightsModel {
            model: data.model,
            sessions: data.sessions.len() as u64,
            input_tokens: data.counts[0],
            output_tokens: data.counts[1],
            cache_read_tokens: data.counts[2],
            cache_write_tokens: data.counts[3],
            reasoning_tokens: data.reasoning_tokens,
            total_tokens: data.counts.iter().sum(),
            api_calls: data.api_calls,
            tool_calls: data.tool_calls,
            cost: data.cost,
            actual_cost: data.actual_cost,
            cost_status: data.cost_status.unwrap_or_else(|| "unknown".to_owned()),
            has_pricing: data.has_pricing,
        })
        .collect::<Vec<_>>();
    // `sorted(..., reverse=True)` is stable: ties keep first-seen order.
    result.sort_by(|left, right| {
        (right.total_tokens, right.sessions).cmp(&(left.total_tokens, left.sessions))
    });
    result
}

fn nonempty_status(status: &str) -> String {
    if status.is_empty() {
        "unknown".to_owned()
    } else {
        status.to_owned()
    }
}

fn compute_overview(
    sessions: &[Session],
    scan: &MessageScan,
    models: &[InsightsModel],
) -> InsightsOverview {
    let mut totals = [0u64; 4];
    if models.is_empty() {
        for session in sessions {
            totals[0] += session.input_tokens;
            totals[1] += session.output_tokens;
            totals[2] += session.cache_read_tokens;
            totals[3] += session.cache_write_tokens;
        }
    } else {
        for model in models {
            totals[0] += model.input_tokens;
            totals[1] += model.output_tokens;
            totals[2] += model.cache_read_tokens;
            totals[3] += model.cache_write_tokens;
        }
    }
    let total_tokens: u64 = totals.iter().sum();
    let total_tool_calls = sessions
        .iter()
        .map(|session| session.tool_call_count.unwrap_or(0))
        .sum();
    let total_messages: u64 = sessions
        .iter()
        .map(|session| session.message_count.unwrap_or(0))
        .sum();
    let mut total_cost = 0.0;
    let mut actual_cost = 0.0;
    let mut with_pricing = std::collections::BTreeSet::new();
    let mut without_pricing = std::collections::BTreeSet::new();
    let (mut unknown, mut included) = (0u64, 0u64);
    for session in sessions {
        let result = estimate_usage_cost(
            &route(
                &session.model,
                &session.billing_provider,
                &session.billing_base_url,
            ),
            &usage(
                session.input_tokens,
                session.output_tokens,
                session.cache_read_tokens,
                session.cache_write_tokens,
            ),
        );
        total_cost += result.amount_usd.unwrap_or(0.0);
        actual_cost += session.actual_cost_usd;
        match result.status {
            "unknown" => unknown += 1,
            "included" => included += 1,
            _ => {}
        }
        let known = has_known_pricing(
            &session.model,
            &session.billing_provider,
            &session.billing_base_url,
        );
        let name = short_model(&session.model);
        if known {
            with_pricing.insert(name);
        } else {
            without_pricing.insert(name);
        }
    }
    if !models.is_empty() {
        total_cost = models.iter().map(|model| model.cost).sum();
    }
    // Negative durations from clock drift are ignored.
    let durations: Vec<f64> = sessions
        .iter()
        .filter_map(|session| match (session.started_at, session.ended_at) {
            (Some(start), Some(end)) if start != 0.0 && end != 0.0 && end > start => {
                Some(end - start)
            }
            _ => None,
        })
        .collect();
    let started: Vec<f64> = sessions
        .iter()
        .filter_map(|session| session.started_at.filter(|stamp| *stamp != 0.0))
        .collect();
    let count = sessions.len() as f64;
    let duration_sum: f64 = durations.iter().sum();
    InsightsOverview {
        total_sessions: sessions.len() as u64,
        total_messages,
        total_tool_calls,
        total_input_tokens: totals[0],
        total_output_tokens: totals[1],
        total_cache_read_tokens: totals[2],
        total_cache_write_tokens: totals[3],
        total_tokens,
        estimated_cost: total_cost,
        actual_cost,
        total_hours: duration_sum / 3600.0,
        avg_session_duration: if durations.is_empty() {
            0.0
        } else {
            duration_sum / durations.len() as f64
        },
        avg_messages_per_session: total_messages as f64 / count,
        avg_tokens_per_session: total_tokens as f64 / count,
        user_messages: scan.user,
        assistant_messages: scan.assistant,
        tool_messages: scan.tool,
        date_range_start: started.iter().copied().reduce(f64::min),
        date_range_end: started.iter().copied().reduce(f64::max),
        models_with_pricing: with_pricing.into_iter().collect(),
        models_without_pricing: without_pricing.into_iter().collect(),
        unknown_cost_sessions: unknown,
        included_cost_sessions: included,
    }
}

fn compute_platform_breakdown(sessions: &[Session]) -> Vec<InsightsPlatform> {
    let mut order: Vec<InsightsPlatform> = Vec::new();
    for session in sessions {
        let name = if session.source.is_empty() {
            "unknown"
        } else {
            session.source.as_str()
        };
        let position = order
            .iter()
            .position(|entry| entry.platform == name)
            .unwrap_or_else(|| {
                order.push(InsightsPlatform {
                    platform: name.to_owned(),
                    ..InsightsPlatform::default()
                });
                order.len() - 1
            });
        let entry = &mut order[position];
        entry.sessions += 1;
        entry.messages += session.message_count.unwrap_or(0);
        entry.total_tokens += session.input_tokens
            + session.output_tokens
            + session.cache_read_tokens
            + session.cache_write_tokens;
        entry.tool_calls += session.tool_call_count.unwrap_or(0);
    }
    order.sort_by_key(|entry| std::cmp::Reverse(entry.sessions));
    order
}

fn compute_tool_breakdown(scan: &MessageScan) -> Vec<InsightsTool> {
    // Port transcripts carry the calls on assistant rows only (no `tool_name` column), so the
    // per-session reconciliation `max(results, calls)` reduces to the call counts.
    let mut counts: BTreeMap<&str, u64> = BTreeMap::new();
    for ((_, name), count) in &scan.tool_calls {
        *counts.entry(name.as_str()).or_insert(0) += count;
    }
    let mut ranked: Vec<(&str, u64)> = counts.into_iter().collect();
    ranked.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(right.0)));
    let total: u64 = ranked.iter().map(|(_, count)| count).sum();
    ranked
        .into_iter()
        .map(|(tool, count)| InsightsTool {
            tool: tool.to_owned(),
            count,
            percentage: if total > 0 {
                count as f64 / total as f64 * 100.0
            } else {
                0.0
            },
        })
        .collect()
}

fn compute_skill_breakdown(scan: &MessageScan) -> InsightsSkills {
    let loads: u64 = scan.skills.values().map(|entry| entry.0).sum();
    let edits: u64 = scan.skills.values().map(|entry| entry.1).sum();
    let actions = loads + edits;
    let mut top: Vec<InsightsSkill> = scan
        .skills
        .iter()
        .map(|(skill, (view, manage, last))| InsightsSkill {
            skill: skill.clone(),
            view_count: *view,
            manage_count: *manage,
            total_count: view + manage,
            percentage: if actions > 0 {
                (view + manage) as f64 / actions as f64 * 100.0
            } else {
                0.0
            },
            last_used_at: *last,
        })
        .collect();
    top.sort_by(|left, right| {
        let key = |skill: &InsightsSkill| {
            (
                skill.total_count,
                skill.view_count,
                skill.manage_count,
                skill.last_used_at.unwrap_or(0.0).to_bits(),
            )
        };
        key(right)
            .cmp(&key(left))
            .then_with(|| right.skill.cmp(&left.skill))
    });
    InsightsSkills {
        total_skill_loads: loads,
        total_skill_edits: edits,
        total_skill_actions: actions,
        distinct_skills_used: scan.skills.len() as u64,
        top_skills: top,
    }
}

fn local(stamp: f64) -> Option<chrono::DateTime<Local>> {
    Local.timestamp_opt(stamp as i64, 0).single()
}

fn compute_activity(sessions: &[Session]) -> InsightsActivity {
    let mut by_weekday = [0u64; 7];
    let mut by_hour = [0u64; 24];
    let mut daily: BTreeMap<chrono::NaiveDate, u64> = BTreeMap::new();
    for session in sessions {
        let Some(instant) = session
            .started_at
            .filter(|stamp| *stamp != 0.0)
            .and_then(local)
        else {
            continue;
        };
        by_weekday[instant.weekday().num_days_from_monday() as usize] += 1;
        by_hour[instant.hour() as usize] += 1;
        *daily.entry(instant.date_naive()).or_insert(0) += 1;
    }
    let names = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    let by_day: Vec<(String, u64)> = names
        .iter()
        .zip(by_weekday)
        .map(|(name, count)| ((*name).to_owned(), count))
        .collect();
    let by_hour: Vec<(u32, u64)> = (0..24u32).zip(by_hour).collect();
    let mut max_streak = 0;
    let mut current = 0;
    let mut previous: Option<chrono::NaiveDate> = None;
    for date in daily.keys() {
        current = match previous {
            Some(previous) if (*date - previous).num_days() == 1 => current + 1,
            _ => 1,
        };
        max_streak = max_streak.max(current);
        previous = Some(*date);
    }
    // Python's `max` keeps the first maximal element.
    let busiest_day = by_day
        .iter()
        .fold(None::<&(String, u64)>, |best, item| match best {
            Some(best) if best.1 >= item.1 => Some(best),
            _ => Some(item),
        })
        .cloned()
        .unwrap_or_default();
    let busiest_hour = by_hour
        .iter()
        .fold(None::<&(u32, u64)>, |best, item| match best {
            Some(best) if best.1 >= item.1 => Some(best),
            _ => Some(item),
        })
        .copied()
        .unwrap_or_default();
    InsightsActivity {
        by_day,
        by_hour,
        busiest_day,
        busiest_hour,
        active_days: daily.len() as u64,
        max_streak,
    }
}

pub fn format_duration_compact(seconds: f64) -> String {
    if seconds < 60.0 {
        return format!("{:.0}s", round_half_even(seconds));
    }
    let minutes = seconds / 60.0;
    if minutes < 60.0 {
        return format!("{:.0}m", round_half_even(minutes));
    }
    let hours = minutes / 60.0;
    if hours < 24.0 {
        let remaining = (minutes % 60.0) as u64;
        return if remaining > 0 {
            format!("{}h {remaining}m", hours as u64)
        } else {
            format!("{}h", hours as u64)
        };
    }
    format!("{:.1}d", hours / 24.0)
}

/// Python's `round()`/`%.0f` use banker's rounding on exact halves.
fn round_half_even(value: f64) -> f64 {
    let floor = value.floor();
    let diff = value - floor;
    if (diff - 0.5).abs() < f64::EPSILON {
        if floor % 2.0 == 0.0 {
            floor
        } else {
            floor + 1.0
        }
    } else {
        value.round()
    }
}

pub fn thousands(value: u64) -> String {
    let text = value.to_string();
    let mut out = String::new();
    for (index, ch) in text.chars().enumerate() {
        if index > 0 && (text.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn day_label(stamp: Option<f64>) -> String {
    stamp
        .filter(|stamp| *stamp != 0.0)
        .and_then(local)
        .map_or_else(|| "?".to_owned(), |at| at.format("%b %d").to_string())
}

fn compute_top_sessions(sessions: &[Session]) -> Vec<InsightsTopSession> {
    fn first_max<'a>(
        sessions: impl Iterator<Item = &'a Session>,
        key: impl Fn(&Session) -> f64,
    ) -> Option<&'a Session> {
        sessions.fold(None, |best: Option<&Session>, item| match best {
            Some(best) if key(best) >= key(item) => Some(best),
            _ => Some(item),
        })
    }
    let mut top = Vec::new();
    let timed = sessions.iter().filter(|session| {
        session.started_at.is_some_and(|stamp| stamp != 0.0)
            && session.ended_at.is_some_and(|stamp| stamp != 0.0)
    });
    if let Some(longest) = first_max(timed, |session| {
        session.ended_at.unwrap_or(0.0) - session.started_at.unwrap_or(0.0)
    }) {
        top.push(InsightsTopSession {
            label: "Longest session".to_owned(),
            session_id: longest.id.chars().take(16).collect(),
            value: format_duration_compact(
                longest.ended_at.unwrap_or(0.0) - longest.started_at.unwrap_or(0.0),
            ),
            date: day_label(longest.started_at),
        });
    }
    type Metric = (&'static str, fn(&Session) -> u64, &'static str);
    let metrics: [Metric; 3] = [
        (
            "Most messages",
            |session| session.message_count.unwrap_or(0),
            "msgs",
        ),
        (
            "Most tokens",
            |session| session.input_tokens + session.output_tokens,
            "tokens",
        ),
        (
            "Most tool calls",
            |session| session.tool_call_count.unwrap_or(0),
            "calls",
        ),
    ];
    for (label, metric, unit) in metrics {
        let Some(best) = first_max(sessions.iter(), |session| metric(session) as f64) else {
            continue;
        };
        let value = metric(best);
        if value > 0 {
            let shown = if unit == "tokens" {
                thousands(value)
            } else {
                value.to_string()
            };
            top.push(InsightsTopSession {
                label: label.to_owned(),
                session_id: best.id.chars().take(16).collect(),
                value: format!("{shown} {unit}"),
                date: day_label(best.started_at),
            });
        }
    }
    top
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_format_like_upstream() {
        assert_eq!(format_duration_compact(30.0), "30s");
        assert_eq!(format_duration_compact(300.0), "5m");
        assert_eq!(format_duration_compact(3_900.0), "1h 5m");
        assert_eq!(format_duration_compact(7_200.0), "2h");
        assert_eq!(format_duration_compact(172_800.0), "2.0d");
        assert_eq!(thousands(1_234_567), "1,234,567");
        assert_eq!(thousands(12), "12");
    }

    #[test]
    fn short_model_strips_provider_prefix() {
        assert_eq!(short_model("openrouter/gpt-5"), "gpt-5");
        assert_eq!(short_model(""), "unknown");
    }
}
