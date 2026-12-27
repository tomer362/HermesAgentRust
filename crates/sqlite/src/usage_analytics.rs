//! Dashboard usage analytics over `session_metadata` / `session_model_usage`
//! (`persistence/sqlite/conversation/usage_analytics.py` and the usage/model analytics routes).
//!
//! Reads are read-only: daily series, per-model route attribution (main-loop rows plus auxiliary
//! task usage folded in) and the per-task auxiliary summary.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use hermes_runtime::AdapterError;
use rusqlite::types::Value as Cell;
use rusqlite::{Connection, params};

const EPOCH_MAX: f64 = 4_200_000_000.0;
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DailyUsage {
    pub day: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub reasoning_tokens: u64,
    pub estimated_cost: f64,
    pub actual_cost: f64,
    pub sessions: u64,
    pub api_calls: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageRouteRow {
    pub model: String,
    pub billing_provider: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub estimated_cost: f64,
    pub actual_cost: f64,
    pub sessions: u64,
    pub api_calls: u64,
    pub tool_calls: u64,
    pub last_used_at: Option<f64>,
    pub avg_tokens_per_session: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AuxTaskUsage {
    pub task: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub estimated_cost: f64,
    pub actual_cost: f64,
    pub api_calls: u64,
    pub models: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageAnalyticsReport {
    pub daily: Vec<DailyUsage>,
    pub by_model: Vec<UsageRouteRow>,
    pub by_task: Vec<AuxTaskUsage>,
}

fn has_table(connection: &Connection, name: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )
}

fn columns(connection: &Connection, table: &str) -> rusqlite::Result<HashSet<String>> {
    let mut statement = connection.prepare("SELECT name FROM pragma_table_info(?1)")?;
    statement
        .query_map([table], |row| row.get::<_, String>(0))?
        .collect()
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

fn coerce_epoch(cell: &Cell) -> Option<f64> {
    let value = match cell {
        Cell::Integer(value) => *value as f64,
        Cell::Real(value) => *value,
        Cell::Text(text) if !text.trim().is_empty() => text.trim().parse().ok()?,
        _ => return None,
    };
    (0.0..=EPOCH_MAX).contains(&value).then_some(value)
}

fn source_expr(metadata_columns: &HashSet<String>, alias: &str) -> String {
    if metadata_columns.contains("source") {
        format!("COALESCE({alias}.source, 'cli')")
    } else {
        "'cli'".to_owned()
    }
}

fn cutoff(days: u32) -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
        - f64::from(days).max(0.0) * 86_400.0
}

fn has_usage(row: &UsageRouteRow) -> bool {
    row.input_tokens != 0
        || row.output_tokens != 0
        || row.cache_read_tokens != 0
        || row.cache_write_tokens != 0
        || row.reasoning_tokens != 0
        || row.estimated_cost != 0.0
        || row.actual_cost != 0.0
        || row.api_calls != 0
        || row.tool_calls != 0
}

/// Fold model rows that carry no billing_provider and no usage into the single accounted
/// provider row for that model (`analytics._fold_session_only_rows`).
fn fold_session_only_rows(raw_rows: Vec<UsageRouteRow>) -> Vec<UsageRouteRow> {
    let mut order: Vec<String> = Vec::new();
    let mut grouped: BTreeMap<String, Vec<UsageRouteRow>> = BTreeMap::new();
    for row in raw_rows {
        let model = row.model.clone();
        if !grouped.contains_key(&model) {
            order.push(model.clone());
        }
        grouped.entry(model).or_default().push(row);
    }
    let mut rows = Vec::new();
    for model in order {
        let Some(model_rows) = grouped.remove(&model) else {
            continue;
        };
        let provider_indexes: Vec<usize> = model_rows
            .iter()
            .enumerate()
            .filter(|(_, row)| !row.billing_provider.is_empty())
            .map(|(index, _)| index)
            .collect();
        if provider_indexes.len() != 1 {
            rows.extend(model_rows);
            continue;
        }
        let target_index = provider_indexes[0];
        let mut target = model_rows[target_index].clone();
        let mut kept = Vec::new();
        for (index, row) in model_rows.into_iter().enumerate() {
            if index == target_index {
                continue;
            }
            if row.billing_provider.is_empty() && !has_usage(&row) {
                target.sessions += row.sessions;
                target.last_used_at = match (target.last_used_at, row.last_used_at) {
                    (Some(left), Some(right)) => Some(left.max(right)),
                    (left, right) => left.or(right),
                };
                let total_tokens = target.input_tokens + target.output_tokens;
                target.avg_tokens_per_session = if target.sessions == 0 {
                    0.0
                } else {
                    total_tokens as f64 / target.sessions as f64
                };
            } else {
                kept.push(row);
            }
        }
        rows.push(target);
        rows.extend(kept);
    }
    rows
}

fn load_tool_calls_by_route(
    connection: &Connection,
    metadata_columns: &HashSet<String>,
    cutoff: f64,
    source: Option<&str>,
) -> Result<Vec<(String, String, u64)>, AdapterError> {
    if !metadata_columns.contains("tool_call_count") || !metadata_columns.contains("model") {
        return Ok(Vec::new());
    }
    let provider = if metadata_columns.contains("billing_provider") {
        "sm.billing_provider"
    } else {
        "''"
    };
    let src = source_expr(metadata_columns, "sm");
    let sql = format!(
        "SELECT COALESCE(sm.model, ''), COALESCE({provider}, ''), \
         COALESCE(SUM(COALESCE(sm.tool_call_count, 0)), 0) \
         FROM session_metadata sm \
         WHERE sm.started_at > ?1 AND (?2 IS NULL OR {src} = ?2) \
           AND sm.model IS NOT NULL AND sm.model != '' \
         GROUP BY sm.model, {provider}"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(params![cutoff, source], |row| {
        let model: String = row.get(0)?;
        let provider: String = row.get(1)?;
        let calls: Cell = row.get(2)?;
        Ok((model, provider, cell_u64(&calls)))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn attach_tool_calls(rows: &mut [UsageRouteRow], tool_calls: &[(String, String, u64)]) {
    if rows.is_empty() || tool_calls.is_empty() {
        return;
    }
    let mut index: std::collections::HashMap<(String, String), usize> =
        std::collections::HashMap::new();
    let mut by_model: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (position, row) in rows.iter().enumerate() {
        index
            .entry((row.model.clone(), row.billing_provider.clone()))
            .or_insert(position);
        by_model.entry(row.model.clone()).or_insert(position);
    }
    for (model, provider, calls) in tool_calls {
        let target = index
            .get(&(model.clone(), provider.clone()))
            .copied()
            .or_else(|| by_model.get(model).copied());
        if let Some(position) = target {
            rows[position].tool_calls = rows[position].tool_calls.saturating_add(*calls);
        }
    }
}

pub fn usage_analytics_report(
    root: &Path,
    days: u32,
    source: Option<&str>,
) -> Result<UsageAnalyticsReport, AdapterError> {
    let source = source.map(str::trim).filter(|value| !value.is_empty());
    let db_path = root.join("sessions.sqlite3");
    if !db_path.is_file() {
        return Ok(UsageAnalyticsReport::default());
    }
    let connection = crate::connect_existing(&db_path)?;
    if !has_table(&connection, "session_metadata")? {
        return Ok(UsageAnalyticsReport::default());
    }
    let metadata_columns = columns(&connection, "session_metadata")?;
    if !metadata_columns.contains("started_at") {
        return Ok(UsageAnalyticsReport::default());
    }
    let cutoff = cutoff(days);
    let daily = load_daily(&connection, &metadata_columns, cutoff, source)?;
    let aux_rows = load_aux_rows(&connection, &metadata_columns, cutoff, source)?;
    let (mut by_model, by_task) = if has_table(&connection, "session_model_usage")? {
        let rows = load_route_rows(&connection, &metadata_columns, cutoff, source)?;
        let mut by_model = rows;
        let mut by_task_map: BTreeMap<String, AuxTaskUsage> = BTreeMap::new();
        for aux in &aux_rows {
            let model_name = if aux.model.is_empty() {
                "unknown".to_owned()
            } else {
                aux.model.clone()
            };
            let position = by_model.iter().position(|row| {
                row.model == model_name && row.billing_provider == aux.billing_provider
            });
            let target = match position {
                Some(index) => &mut by_model[index],
                None => {
                    by_model.push(UsageRouteRow {
                        model: model_name.clone(),
                        billing_provider: aux.billing_provider.clone(),
                        sessions: aux.sessions,
                        last_used_at: aux.last_used_at,
                        ..UsageRouteRow::default()
                    });
                    by_model.last_mut().expect("just pushed")
                }
            };
            target.input_tokens += aux.input_tokens;
            target.output_tokens += aux.output_tokens;
            target.cache_read_tokens += aux.cache_read_tokens;
            target.cache_write_tokens += aux.cache_write_tokens;
            target.reasoning_tokens += aux.reasoning_tokens;
            target.estimated_cost += aux.estimated_cost;
            target.actual_cost += aux.actual_cost;
            target.api_calls += aux.api_calls;
            if let Some(last) = aux.last_used_at {
                target.last_used_at = Some(target.last_used_at.map_or(last, |old| old.max(last)));
            }
            let entry = by_task_map
                .entry(aux.task.clone())
                .or_insert_with(|| AuxTaskUsage {
                    task: aux.task.clone(),
                    ..AuxTaskUsage::default()
                });
            entry.input_tokens += aux.input_tokens;
            entry.output_tokens += aux.output_tokens;
            entry.cache_read_tokens += aux.cache_read_tokens;
            entry.cache_write_tokens += aux.cache_write_tokens;
            entry.reasoning_tokens += aux.reasoning_tokens;
            entry.estimated_cost += aux.estimated_cost;
            entry.actual_cost += aux.actual_cost;
            entry.api_calls += aux.api_calls;
            if !entry.models.contains(&model_name) {
                entry.models.push(model_name);
            }
        }
        let tool_calls = load_tool_calls_by_route(&connection, &metadata_columns, cutoff, source)?;
        attach_tool_calls(&mut by_model, &tool_calls);
        by_model = fold_session_only_rows(by_model);
        for row in &mut by_model {
            let tokens = row.input_tokens + row.output_tokens;
            row.avg_tokens_per_session = if row.sessions == 0 {
                0.0
            } else {
                tokens as f64 / row.sessions as f64
            };
        }
        by_model.sort_by(|left, right| {
            (right.input_tokens + right.output_tokens)
                .cmp(&(left.input_tokens + left.output_tokens))
                .then_with(|| left.model.cmp(&right.model))
                .then_with(|| left.billing_provider.cmp(&right.billing_provider))
        });
        let mut by_task: Vec<AuxTaskUsage> = by_task_map.into_values().collect();
        by_task.sort_by(|left, right| {
            (right.input_tokens + right.output_tokens)
                .cmp(&(left.input_tokens + left.output_tokens))
                .then_with(|| left.task.cmp(&right.task))
        });
        (by_model, by_task)
    } else {
        (Vec::new(), Vec::new())
    };
    // The sessions aggregate is the legacy fallback when no per-call rows exist in the window.
    if by_model.is_empty() {
        by_model = load_session_route_rows(&connection, &metadata_columns, cutoff, source)?;
        let tool_calls = load_tool_calls_by_route(&connection, &metadata_columns, cutoff, source)?;
        attach_tool_calls(&mut by_model, &tool_calls);
        by_model = fold_session_only_rows(by_model);
    }
    Ok(UsageAnalyticsReport {
        daily,
        by_model,
        by_task,
    })
}

fn load_daily(
    connection: &Connection,
    metadata_columns: &HashSet<String>,
    cutoff: f64,
    source: Option<&str>,
) -> Result<Vec<DailyUsage>, AdapterError> {
    let pick = |name: &str| {
        if metadata_columns.contains(name) {
            format!("sm.{name}")
        } else {
            "NULL".to_owned()
        }
    };
    let src = source_expr(metadata_columns, "sm");
    let tokens_sql = [
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "reasoning_tokens",
    ]
    .iter()
    .map(|name| format!("COALESCE(SUM({}), 0)", pick(name)))
    .collect::<Vec<_>>();
    let sql = format!(
        "SELECT date(sm.started_at, 'unixepoch', 'localtime') AS day, \
         {}, {}, {}, {}, COALESCE(SUM({}), 0), COALESCE(SUM({}), 0), \
         COUNT(*), COALESCE(SUM({}), 0) \
         FROM session_metadata sm \
         WHERE sm.started_at > ?1 AND (?2 IS NULL OR {src} = ?2) \
         GROUP BY day ORDER BY day",
        tokens_sql[0],
        tokens_sql[1],
        tokens_sql[2],
        tokens_sql[3],
        pick("estimated_cost_usd"),
        pick("actual_cost_usd"),
        pick("api_call_count"),
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(params![cutoff, source], |row| {
        let cell = |index: usize| row.get::<_, Cell>(index);
        Ok(DailyUsage {
            day: cell_text(&cell(0)?),
            input_tokens: cell_u64(&cell(1)?),
            output_tokens: cell_u64(&cell(2)?),
            cache_read_tokens: cell_u64(&cell(3)?),
            reasoning_tokens: cell_u64(&cell(4)?),
            estimated_cost: cell_f64(&cell(5)?),
            actual_cost: cell_f64(&cell(6)?),
            sessions: cell_u64(&cell(7)?),
            api_calls: cell_u64(&cell(8)?),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

#[derive(Clone, Debug, Default)]
struct AuxRow {
    model: String,
    task: String,
    billing_provider: String,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    reasoning_tokens: u64,
    estimated_cost: f64,
    actual_cost: f64,
    sessions: u64,
    api_calls: u64,
    last_used_at: Option<f64>,
}

fn load_aux_rows(
    connection: &Connection,
    metadata_columns: &HashSet<String>,
    cutoff: f64,
    source: Option<&str>,
) -> Result<Vec<AuxRow>, AdapterError> {
    if !has_table(connection, "session_model_usage")? {
        return Ok(Vec::new());
    }
    let usage_columns = columns(connection, "session_model_usage")?;
    if !usage_columns.contains("task") {
        return Ok(Vec::new());
    }
    let pick = |name: &str| {
        if usage_columns.contains(name) {
            format!("u.{name}")
        } else {
            "NULL".to_owned()
        }
    };
    let src = source_expr(metadata_columns, "sm");
    let actual = if usage_columns.contains("actual_cost_usd") {
        "u.actual_cost_usd"
    } else {
        "0"
    };
    let sql = format!(
        "SELECT u.model, u.task, u.billing_provider, \
         COALESCE(SUM({}), 0), COALESCE(SUM({}), 0), COALESCE(SUM({}), 0), \
         COALESCE(SUM({}), 0), COALESCE(SUM({}), 0), \
         COALESCE(SUM({estimated}), 0), COALESCE(SUM({actual}), 0), \
         COUNT(DISTINCT u.session_id), COALESCE(SUM({api_calls}), 0), MAX({last_seen}) \
         FROM session_model_usage u JOIN session_metadata sm ON sm.session_id = u.session_id \
         WHERE sm.started_at > ?1 AND (?2 IS NULL OR {src} = ?2) AND u.task != '' \
         GROUP BY u.model, u.task, u.billing_provider",
        pick("input_tokens"),
        pick("output_tokens"),
        pick("cache_read_tokens"),
        pick("cache_write_tokens"),
        pick("reasoning_tokens"),
        estimated = pick("estimated_cost_usd"),
        api_calls = pick("api_call_count"),
        last_seen = if usage_columns.contains("last_seen") {
            "u.last_seen"
        } else {
            "NULL"
        },
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(params![cutoff, source], |row| {
        let cell = |index: usize| row.get::<_, Cell>(index);
        Ok(AuxRow {
            model: cell_text(&cell(0)?),
            task: cell_text(&cell(1)?),
            billing_provider: cell_text(&cell(2)?),
            input_tokens: cell_u64(&cell(3)?),
            output_tokens: cell_u64(&cell(4)?),
            cache_read_tokens: cell_u64(&cell(5)?),
            cache_write_tokens: cell_u64(&cell(6)?),
            reasoning_tokens: cell_u64(&cell(7)?),
            estimated_cost: cell_f64(&cell(8)?),
            actual_cost: cell_f64(&cell(9)?),
            sessions: cell_u64(&cell(10)?),
            api_calls: cell_u64(&cell(11)?),
            last_used_at: coerce_epoch(&cell(12)?),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn load_route_rows(
    connection: &Connection,
    metadata_columns: &HashSet<String>,
    cutoff: f64,
    source: Option<&str>,
) -> Result<Vec<UsageRouteRow>, AdapterError> {
    let usage_columns = columns(connection, "session_model_usage")?;
    let pick = |name: &str| {
        if usage_columns.contains(name) {
            format!("u.{name}")
        } else {
            "NULL".to_owned()
        }
    };
    let src = source_expr(metadata_columns, "sm");
    let actual = if usage_columns.contains("actual_cost_usd") {
        "u.actual_cost_usd"
    } else {
        "0"
    };
    let task_filter = if usage_columns.contains("task") {
        " AND u.task = ''"
    } else {
        ""
    };
    let sql = format!(
        "SELECT u.model, u.billing_provider, \
         COALESCE(SUM({}), 0), COALESCE(SUM({}), 0), COALESCE(SUM({}), 0), \
         COALESCE(SUM({}), 0), COALESCE(SUM({}), 0), \
         COALESCE(SUM({estimated}), 0), COALESCE(SUM({actual}), 0), \
         COUNT(DISTINCT u.session_id), COALESCE(SUM({api_calls}), 0), MAX({last_seen}) \
         FROM session_model_usage u JOIN session_metadata sm ON sm.session_id = u.session_id \
         WHERE sm.started_at > ?1 AND (?2 IS NULL OR {src} = ?2){task_filter} \
         GROUP BY u.model, u.billing_provider",
        pick("input_tokens"),
        pick("output_tokens"),
        pick("cache_read_tokens"),
        pick("cache_write_tokens"),
        pick("reasoning_tokens"),
        estimated = pick("estimated_cost_usd"),
        api_calls = pick("api_call_count"),
        last_seen = if usage_columns.contains("last_seen") {
            "u.last_seen"
        } else {
            "NULL"
        },
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(params![cutoff, source], |row| {
        let cell = |index: usize| row.get::<_, Cell>(index);
        Ok(UsageRouteRow {
            model: cell_text(&cell(0)?),
            billing_provider: cell_text(&cell(1)?),
            input_tokens: cell_u64(&cell(2)?),
            output_tokens: cell_u64(&cell(3)?),
            cache_read_tokens: cell_u64(&cell(4)?),
            cache_write_tokens: cell_u64(&cell(5)?),
            reasoning_tokens: cell_u64(&cell(6)?),
            estimated_cost: cell_f64(&cell(7)?),
            actual_cost: cell_f64(&cell(8)?),
            sessions: cell_u64(&cell(9)?),
            api_calls: cell_u64(&cell(10)?),
            tool_calls: 0,
            last_used_at: coerce_epoch(&cell(11)?),
            avg_tokens_per_session: 0.0,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn load_session_route_rows(
    connection: &Connection,
    metadata_columns: &HashSet<String>,
    cutoff: f64,
    source: Option<&str>,
) -> Result<Vec<UsageRouteRow>, AdapterError> {
    let pick = |name: &str| {
        if metadata_columns.contains(name) {
            format!("sm.{name}")
        } else {
            "NULL".to_owned()
        }
    };
    let src = source_expr(metadata_columns, "sm");
    let actual = pick("actual_cost_usd");
    let sql = format!(
        "SELECT {model}, {provider}, COALESCE(SUM({input}), 0), COALESCE(SUM({output}), 0), \
         COALESCE(SUM({cache_read}), 0), COALESCE(SUM({cache_write}), 0), \
         COALESCE(SUM({reasoning}), 0), COALESCE(SUM({estimated}), 0), COALESCE(SUM({actual}), 0), \
         COUNT(*), COALESCE(SUM({api_calls}), 0), MAX({started}) \
         FROM session_metadata sm \
         WHERE sm.started_at > ?1 AND (?2 IS NULL OR {src} = ?2) \
         GROUP BY {group_model}, {group_provider}",
        model = pick("model"),
        provider = pick("billing_provider"),
        input = pick("input_tokens"),
        output = pick("output_tokens"),
        cache_read = pick("cache_read_tokens"),
        cache_write = pick("cache_write_tokens"),
        reasoning = pick("reasoning_tokens"),
        estimated = pick("estimated_cost_usd"),
        api_calls = pick("api_call_count"),
        started = pick("started_at"),
        group_model = pick("model"),
        group_provider = pick("billing_provider"),
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(params![cutoff, source], |row| {
        let cell = |index: usize| row.get::<_, Cell>(index);
        let input_tokens = cell_u64(&cell(2)?);
        let output_tokens = cell_u64(&cell(3)?);
        let sessions = cell_u64(&cell(9)?);
        Ok(UsageRouteRow {
            model: cell_text(&cell(0)?),
            billing_provider: cell_text(&cell(1)?),
            input_tokens,
            output_tokens,
            cache_read_tokens: cell_u64(&cell(4)?),
            cache_write_tokens: cell_u64(&cell(5)?),
            reasoning_tokens: cell_u64(&cell(6)?),
            estimated_cost: cell_f64(&cell(7)?),
            actual_cost: cell_f64(&cell(8)?),
            sessions,
            api_calls: cell_u64(&cell(10)?),
            tool_calls: 0,
            last_used_at: coerce_epoch(&cell(11)?),
            avg_tokens_per_session: if sessions == 0 {
                0.0
            } else {
                (input_tokens + output_tokens) as f64 / sessions as f64
            },
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}
