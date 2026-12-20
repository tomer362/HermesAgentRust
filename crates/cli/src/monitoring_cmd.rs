//! `hermes monitoring status` — gateway health/diagnostics export posture.
//!
//! Ports the config-only slice of `hermes_cli/main_agent_cmds.py::cmd_monitoring`: reads the
//! `monitoring.*` block and prints the export switches, OTLP endpoint and content-safety scope.
//! A live OTel exporter is not ported, so SDK availability is reported as absent.

use std::path::Path;

use anyhow::{Context, Result};
use hermes_config::document as doc;
use serde_json::Value;

use crate::profiles::read_config;

fn value<'a>(config: &'a Value, path: &str) -> Option<&'a Value> {
    doc::get_path(config, path).ok().flatten()
}

fn text(config: &Value, path: &str) -> Option<String> {
    value(config, path)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn flag(config: &Value, path: &str, default: bool) -> bool {
    value(config, path)
        .and_then(Value::as_bool)
        .unwrap_or(default)
}

fn number(config: &Value, path: &str, default: i64) -> i64 {
    value(config, path)
        .and_then(Value::as_i64)
        .unwrap_or(default)
}

pub fn status(root: &Path) -> Result<()> {
    let source = read_config(root)?;
    let config = doc::merged_config(&source).context("parse profile config")?;
    println!("Gateway monitoring");
    let enabled = flag(&config, "monitoring.gateway_health_export.enabled", false);
    println!(
        "  Health export:  {} (monitoring.gateway_health_export.enabled)",
        if enabled { "enabled" } else { "disabled" }
    );
    if enabled {
        println!(
            "    Metrics:            {} (interval {}s)",
            if flag(
                &config,
                "monitoring.gateway_health_export.metrics_enabled",
                true
            ) {
                "on"
            } else {
                "off"
            },
            number(
                &config,
                "monitoring.gateway_health_export.export_interval_seconds",
                60
            )
        );
        println!(
            "    Diagnostic events:  {}",
            if flag(
                &config,
                "monitoring.gateway_health_export.diagnostic_events_enabled",
                true
            ) {
                "on"
            } else {
                "off"
            }
        );
        println!(
            "    Warning/error logs: {} (interval {}s)",
            if flag(
                &config,
                "monitoring.gateway_health_export.warning_error_events_enabled",
                true
            ) {
                "on"
            } else {
                "off"
            },
            number(
                &config,
                "monitoring.gateway_health_export.logs_export_interval_seconds",
                5
            )
        );
        println!(
            "    Content safety:     always on (rendered messages are never exported; not configurable)"
        );
    }
    let otlp_enabled = flag(&config, "monitoring.export.otlp.enabled", false);
    let endpoint = text(&config, "monitoring.export.otlp.endpoint");
    if otlp_enabled {
        if let Some(endpoint) = endpoint {
            println!("  OTLP endpoint:  {endpoint}");
        } else {
            println!(
                "  OTLP endpoint:  enabled but no endpoint configured (monitoring.export.otlp.endpoint)"
            );
        }
    } else {
        println!("  OTLP endpoint:  not configured (monitoring.export.otlp)");
    }
    println!("  OTel SDK:       not installed (the OTLP exporter is not ported)");
    println!();
    println!("  Scope: gateway service health + redacted diagnostics only.");
    println!("  No prompts, messages, tool args/results, usage analytics, or traces.");
    Ok(())
}
