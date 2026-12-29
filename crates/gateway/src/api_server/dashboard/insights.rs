//! Authenticated dashboard insights and usage analytics (`GET /api/insights`,
//! `GET /api/analytics/usage`, `GET /api/analytics/models`).
//!
//! Bounded port of upstream `hermes_cli/web_routers/analytics.py` and the `hermes insights`
//! report over the existing `hermes_sqlite::insights_report` and `usage_analytics_report` cores.
//! Supports `days` (1-365, default 30) and optional `source` filtering, daily usage series,
//! per-call route attribution with auxiliary-usage folding and per-task cost breakdown;
//! corrupt/unavailable stores answer a structured 503 `state_db_corrupt` instead of a traceback;
//! `?profile=<sibling>` scopes the read to that profile's store.

use std::collections::{BTreeMap, HashMap};

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hermes_config::document;
use hermes_config::profile_config::read_config;
use hermes_providers::models_dev;
use hermes_sqlite::{
    DailyUsage, InsightsModel, InsightsOverview, InsightsReport, InsightsSkill, InsightsTool,
    UsageAnalyticsReport, UsageRouteRow, insights_report, usage_analytics_report,
};
use serde_json::{Value, json};

use super::super::GatewayState;
use super::{json_error, redact::redact_text};

const DEFAULT_DAYS: u32 = 30;
const MIN_DAYS: u32 = 1;
const MAX_DAYS: u32 = 365;
const MAX_SOURCE_CHARS: usize = 64;

fn parse_days(query: &HashMap<String, String>) -> Result<u32, Response> {
    let Some(raw) = query.get("days").map(|value| value.trim()) else {
        return Ok(DEFAULT_DAYS);
    };
    if raw.is_empty() {
        return Ok(DEFAULT_DAYS);
    }
    let days: i64 = raw.parse().map_err(|_| {
        json_error(
            StatusCode::BAD_REQUEST,
            format!("days must be an integer between {MIN_DAYS} and {MAX_DAYS}"),
        )
    })?;
    if !(i64::from(MIN_DAYS)..=i64::from(MAX_DAYS)).contains(&days) {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            format!("days must be between {MIN_DAYS} and {MAX_DAYS}"),
        ));
    }
    Ok(days as u32)
}

fn parse_source(query: &HashMap<String, String>) -> Result<Option<String>, Response> {
    let Some(raw) = query.get("source").map(|value| value.trim()) else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.chars().count() > MAX_SOURCE_CHARS || raw.chars().any(char::is_control) {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            format!(
                "source must be at most {MAX_SOURCE_CHARS} characters without control characters"
            ),
        ));
    }
    Ok(Some(raw.to_owned()))
}

fn store_error(error: impl std::fmt::Display) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "detail": {
                "error": "state_db_corrupt",
                "message": format!(
                    "Session store unavailable. {}",
                    redact_text(&error.to_string())
                ),
            }
        })),
    )
        .into_response()
}

async fn analytics_for(
    root: std::path::PathBuf,
    query: &HashMap<String, String>,
) -> Result<UsageAnalyticsReport, Response> {
    let days = parse_days(query)?;
    let source = parse_source(query)?;
    let result =
        tokio::task::spawn_blocking(move || usage_analytics_report(&root, days, source.as_deref()))
            .await;
    match result {
        Ok(Ok(report)) => Ok(report),
        Ok(Err(error)) => Err(store_error(error)),
        Err(_) => Err(store_error("analytics worker failed")),
    }
}

fn daily_json(row: &DailyUsage) -> Value {
    json!({
        "day": row.day,
        "input_tokens": row.input_tokens,
        "output_tokens": row.output_tokens,
        "cache_read_tokens": row.cache_read_tokens,
        "reasoning_tokens": row.reasoning_tokens,
        "estimated_cost": row.estimated_cost,
        "actual_cost": row.actual_cost,
        "sessions": row.sessions,
        "api_calls": row.api_calls,
    })
}

fn route_json(row: &UsageRouteRow) -> Value {
    json!({
        "model": row.model,
        "provider": row.billing_provider,
        "billing_provider": row.billing_provider,
        "input_tokens": row.input_tokens,
        "output_tokens": row.output_tokens,
        "cache_read_tokens": row.cache_read_tokens,
        "cache_write_tokens": row.cache_write_tokens,
        "reasoning_tokens": row.reasoning_tokens,
        "estimated_cost": row.estimated_cost,
        "cost": row.estimated_cost,
        "actual_cost": row.actual_cost,
        "sessions": row.sessions,
        "api_calls": row.api_calls,
        "tool_calls": row.tool_calls,
        "last_used_at": row.last_used_at,
        "avg_tokens_per_session": row.avg_tokens_per_session,
    })
}

/// models.dev capabilities for the model cards (`analytics._model_capabilities`): the
/// upstream six-field shape, or `{}` when unknown.
async fn model_capabilities(
    root: std::path::PathBuf,
    rows: Vec<(String, String)>,
) -> BTreeMap<(String, String), Value> {
    let result = tokio::task::spawn_blocking(move || {
        let raw = read_config(&root).unwrap_or_default();
        let config = document::merged_config_for_profile(&root, &raw).unwrap_or_else(|_| json!({}));
        let registry = models_dev::load_models_dev_from_config_swr_default(&root, &config, false);
        let mut capabilities = BTreeMap::new();
        for (model, provider) in rows {
            let value =
                models_dev::get_model_capabilities(&registry, &provider, &model, Some(&config))
                    .map_or_else(
                        || json!({}),
                        |caps| {
                            json!({
                                "supports_tools": caps.supports_tools,
                                "supports_vision": caps.supports_vision,
                                "supports_reasoning": caps.supports_reasoning,
                                "context_window": caps.context_window,
                                "max_output_tokens": caps.max_output_tokens,
                                "model_family": caps.model_family,
                            })
                        },
                    );
            capabilities.insert((model, provider), value);
        }
        capabilities
    })
    .await;
    result.unwrap_or_default()
}

async fn report_for(
    root: std::path::PathBuf,
    query: &HashMap<String, String>,
) -> Result<InsightsReport, Response> {
    let days = parse_days(query)?;
    let source = parse_source(query)?;
    let result =
        tokio::task::spawn_blocking(move || insights_report(&root, days, source.as_deref())).await;
    match result {
        Ok(Ok(report)) => Ok(report),
        Ok(Err(error)) => Err(store_error(error)),
        Err(_) => Err(store_error("insights worker failed")),
    }
}

fn overview_json(overview: &InsightsOverview) -> Value {
    json!({
        "total_sessions": overview.total_sessions,
        "total_messages": overview.total_messages,
        "total_tool_calls": overview.total_tool_calls,
        "total_input_tokens": overview.total_input_tokens,
        "total_output_tokens": overview.total_output_tokens,
        "total_cache_read_tokens": overview.total_cache_read_tokens,
        "total_cache_write_tokens": overview.total_cache_write_tokens,
        "total_tokens": overview.total_tokens,
        "estimated_cost": overview.estimated_cost,
        "actual_cost": overview.actual_cost,
        "total_hours": overview.total_hours,
        "avg_session_duration": overview.avg_session_duration,
        "avg_messages_per_session": overview.avg_messages_per_session,
        "avg_tokens_per_session": overview.avg_tokens_per_session,
        "user_messages": overview.user_messages,
        "assistant_messages": overview.assistant_messages,
        "tool_messages": overview.tool_messages,
        "date_range_start": overview.date_range_start,
        "date_range_end": overview.date_range_end,
        "models_with_pricing": overview.models_with_pricing,
        "models_without_pricing": overview.models_without_pricing,
        "unknown_cost_sessions": overview.unknown_cost_sessions,
        "included_cost_sessions": overview.included_cost_sessions,
    })
}

fn model_json(model: &InsightsModel) -> Value {
    json!({
        "model": model.model,
        "sessions": model.sessions,
        "input_tokens": model.input_tokens,
        "output_tokens": model.output_tokens,
        "cache_read_tokens": model.cache_read_tokens,
        "cache_write_tokens": model.cache_write_tokens,
        "reasoning_tokens": model.reasoning_tokens,
        "total_tokens": model.total_tokens,
        "api_calls": model.api_calls,
        "tool_calls": model.tool_calls,
        "cost": model.cost,
        "estimated_cost": model.cost,
        "actual_cost": model.actual_cost,
        "cost_status": model.cost_status,
        "has_pricing": model.has_pricing,
    })
}

fn tool_json(tool: &InsightsTool) -> Value {
    json!({
        "tool": tool.tool,
        "count": tool.count,
        "percentage": tool.percentage,
    })
}

fn skill_json(skill: &InsightsSkill) -> Value {
    json!({
        "skill": skill.skill,
        "view_count": skill.view_count,
        "manage_count": skill.manage_count,
        "total_count": skill.total_count,
        "percentage": skill.percentage,
        "last_used_at": skill.last_used_at,
    })
}

fn report_json(report: &InsightsReport) -> Value {
    let activity = &report.activity;
    json!({
        "days": report.days,
        "source": report.source_filter,
        "empty": report.empty,
        "overview": overview_json(&report.overview),
        "models": report.models.iter().map(model_json).collect::<Vec<_>>(),
        "platforms": report.platforms.iter().map(|platform| json!({
            "platform": platform.platform,
            "sessions": platform.sessions,
            "messages": platform.messages,
            "total_tokens": platform.total_tokens,
            "tool_calls": platform.tool_calls,
        })).collect::<Vec<_>>(),
        "tools": report.tools.iter().map(tool_json).collect::<Vec<_>>(),
        "skills": {
            "total_skill_loads": report.skills.total_skill_loads,
            "total_skill_edits": report.skills.total_skill_edits,
            "total_skill_actions": report.skills.total_skill_actions,
            "distinct_skills_used": report.skills.distinct_skills_used,
            "top_skills": report.skills.top_skills.iter().map(skill_json).collect::<Vec<_>>(),
        },
        "activity": {
            "by_day": activity.by_day.iter().map(|(day, count)| json!({"day": day, "count": count})).collect::<Vec<_>>(),
            "by_hour": activity.by_hour.iter().map(|(hour, count)| json!({"hour": hour, "count": count})).collect::<Vec<_>>(),
            "busiest_day": {"day": activity.busiest_day.0, "count": activity.busiest_day.1},
            "busiest_hour": {"hour": activity.busiest_hour.0, "count": activity.busiest_hour.1},
            "active_days": activity.active_days,
            "max_streak": activity.max_streak,
        },
        "top_sessions": report.top_sessions.iter().map(|session| json!({
            "label": session.label,
            "session_id": session.session_id,
            "value": session.value,
            "date": session.date,
        })).collect::<Vec<_>>(),
    })
}

/// `GET /api/insights?days=30&source=...`.
pub(super) async fn get_insights(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let root = match super::scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope.root,
        Err(response) => return response,
    };
    match report_for(root, &query).await {
        Ok(report) => Json(report_json(&report)).into_response(),
        Err(response) => response,
    }
}

/// `GET /api/analytics/usage?days=30`.
pub(super) async fn get_usage_analytics(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let root = match super::scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope.root,
        Err(response) => return response,
    };
    let analytics = match analytics_for(root.clone(), &query).await {
        Ok(report) => report,
        Err(response) => return response,
    };
    match report_for(root, &query).await {
        Ok(report) => {
            let overview = overview_json(&report.overview);
            let totals = json!({
                "total_sessions": report.overview.total_sessions,
                "total_messages": report.overview.total_messages,
                "total_tool_calls": report.overview.total_tool_calls,
                "input_tokens": report.overview.total_input_tokens,
                "output_tokens": report.overview.total_output_tokens,
                "cache_read_tokens": report.overview.total_cache_read_tokens,
                "reasoning_tokens": report.models.iter().map(|model| model.reasoning_tokens).sum::<u64>(),
                "estimated_cost": report.overview.estimated_cost,
                "actual_cost": report.overview.actual_cost,
                "total_tokens": report.overview.total_tokens,
                "distinct_models": analytics.by_model.iter().map(|row| row.model.as_str()).collect::<std::collections::BTreeSet<_>>().len(),
            });
            Json(json!({
                "daily": analytics.daily.iter().map(daily_json).collect::<Vec<_>>(),
                "by_model": analytics.by_model.iter().map(route_json).collect::<Vec<_>>(),
                "by_task": analytics.by_task.iter().map(|task| json!({
                    "task": task.task,
                    "input_tokens": task.input_tokens,
                    "output_tokens": task.output_tokens,
                    "cache_read_tokens": task.cache_read_tokens,
                    "cache_write_tokens": task.cache_write_tokens,
                    "reasoning_tokens": task.reasoning_tokens,
                    "estimated_cost": task.estimated_cost,
                    "actual_cost": task.actual_cost,
                    "api_calls": task.api_calls,
                    "models": task.models,
                })).collect::<Vec<_>>(),
                "totals": totals,
                "overview": overview,
                "period_days": report.days,
                "days": report.days,
                "source": report.source_filter,
                "empty": report.empty,
                "skills": report.skills.top_skills.iter().map(skill_json).collect::<Vec<_>>(),
                "tools": report.tools.iter().map(tool_json).collect::<Vec<_>>(),
            }))
            .into_response()
        }
        Err(response) => response,
    }
}

/// `GET /api/analytics/models?days=30`.
pub(super) async fn get_models_analytics(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let root = match super::scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope.root,
        Err(response) => return response,
    };
    let analytics = match analytics_for(root.clone(), &query).await {
        Ok(report) => report,
        Err(response) => return response,
    };
    match report_for(root.clone(), &query).await {
        Ok(report) => {
            let capability_pairs: Vec<(String, String)> = analytics
                .by_model
                .iter()
                .map(|row| (row.model.clone(), row.billing_provider.clone()))
                .collect();
            let capabilities = model_capabilities(root, capability_pairs).await;
            let models: Vec<Value> = analytics
                .by_model
                .iter()
                .map(|row| {
                    let mut value = route_json(row);
                    value["capabilities"] = capabilities
                        .get(&(row.model.clone(), row.billing_provider.clone()))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    value
                })
                .collect();
            let distinct_models = analytics
                .by_model
                .iter()
                .map(|row| row.model.as_str())
                .collect::<std::collections::BTreeSet<_>>()
                .len();
            let totals = json!({
                "total_sessions": report.overview.total_sessions,
                "total_messages": report.overview.total_messages,
                "total_tool_calls": report.overview.total_tool_calls,
                "input_tokens": report.overview.total_input_tokens,
                "output_tokens": report.overview.total_output_tokens,
                "cache_read_tokens": report.overview.total_cache_read_tokens,
                "cache_write_tokens": report.overview.total_cache_write_tokens,
                "reasoning_tokens": report.models.iter().map(|model| model.reasoning_tokens).sum::<u64>(),
                "estimated_cost": report.overview.estimated_cost,
                "actual_cost": report.overview.actual_cost,
                "total_tokens": report.overview.total_tokens,
                "total_api_calls": report.models.iter().map(|model| model.api_calls).sum::<u64>(),
                "distinct_models": distinct_models,
            });
            Json(json!({
                "models": models,
                "totals": totals,
                "period_days": report.days,
                "days": report.days,
                "source": report.source_filter,
                "empty": report.empty,
            }))
            .into_response()
        }
        Err(response) => response,
    }
}

/// Dashboard router fragment for insights and analytics.
pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::get;
    axum::Router::new()
        .route("/api/insights", get(get_insights))
        .route("/api/analytics/usage", get(get_usage_analytics))
        .route("/api/analytics/models", get(get_models_analytics))
}
