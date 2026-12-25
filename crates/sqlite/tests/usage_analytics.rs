#![forbid(unsafe_code)]

use hermes_sqlite::usage_analytics_report;
use rusqlite::params;

fn seed(root: &std::path::Path) {
    let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE session_metadata (
                session_id TEXT PRIMARY KEY, source TEXT, model TEXT, billing_provider TEXT,
                started_at REAL, ended_at REAL, input_tokens INTEGER, output_tokens INTEGER,
                cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER,
                estimated_cost_usd REAL, actual_cost_usd REAL, api_call_count INTEGER,
                tool_call_count INTEGER, message_count INTEGER, cost_status TEXT, cost_source TEXT
            );
            CREATE TABLE session_model_usage (
                session_id TEXT NOT NULL, model TEXT NOT NULL,
                billing_provider TEXT NOT NULL DEFAULT '',
                billing_base_url TEXT NOT NULL DEFAULT '',
                billing_mode TEXT NOT NULL DEFAULT '', task TEXT NOT NULL DEFAULT '',
                api_call_count INTEGER NOT NULL DEFAULT 0,
                input_tokens INTEGER NOT NULL DEFAULT 0,
                output_tokens INTEGER NOT NULL DEFAULT 0,
                cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                cache_write_tokens INTEGER NOT NULL DEFAULT 0,
                reasoning_tokens INTEGER NOT NULL DEFAULT 0,
                estimated_cost_usd REAL NOT NULL DEFAULT 0,
                actual_cost_usd REAL NOT NULL DEFAULT 0,
                cost_status TEXT, cost_source TEXT, first_seen REAL, last_seen REAL
            );",
        )
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    connection
        .execute(
            "INSERT INTO session_metadata (session_id, source, model, billing_provider, started_at, \
             ended_at, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, \
             reasoning_tokens, estimated_cost_usd, actual_cost_usd, api_call_count, \
             cost_status, cost_source) \
             VALUES ('s1', 'cli', 'main-model', 'anthropic', ?1, ?1 + 60, 1000, 200, 300, 40, 5, \
             0.9, 0.8, 3, 'actual', 'provider_generation_api'),
             ('s2', 'telegram', 'other-model', 'openai', ?1 - 10, ?1 + 30, 50, 10, 0, 0, 0, \
             0.05, 0, 1, 'estimated', 'official_docs_snapshot')",
            params![now - 100.0],
        )
        .unwrap();
    connection
        .execute_batch(
            "INSERT INTO session_model_usage (session_id, model, billing_provider, task, \
                api_call_count, input_tokens, output_tokens, cache_read_tokens, \
                cache_write_tokens, reasoning_tokens, estimated_cost_usd, actual_cost_usd, \
                cost_status, cost_source, last_seen) \
             VALUES
             ('s1', 'main-model', 'anthropic', '', 2, 700, 150, 300, 40, 5, 0.7, 0.6,
              'actual', 'provider_generation_api', ?1),
             ('s1', 'other-model', 'openai', '', 1, 50, 10, 0, 0, 0, 0.05, 0, 'estimated',
              'official_docs_snapshot', ?1),
             ('s1', 'aux-vision', 'gemini', 'vision', 1, 120, 20, 30, 0, 4, 0.02, 0.02,
              'actual', 'provider_generation_api', ?1),
             ('s1', 'main-model', 'anthropic', 'compression', 1, 200, 30, 0, 0, 0, 0.05, 0.03,
              'actual', 'provider_generation_api', ?1),
             ('s1', 'aux-vision', 'gemini', 'vision', 1, 80, 10, 10, 0, 1, 0.01, 0.01,
              'actual', 'provider_generation_api', ?1),
             ('s2', 'other-model', 'openai', 'compression', 1, 40, 5, 0, 0, 0, 0.01, 0,
              'estimated', 'official_docs_snapshot', ?1);",
        )
        .unwrap();
}

#[test]
fn daily_route_and_aux_task_analytics_fold_and_filter() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let report = usage_analytics_report(dir.path(), 30, None).unwrap();
    assert_eq!(report.daily.len(), 1);
    let day = &report.daily[0];
    // Daily series reads the sessions aggregate: both sessions fall on today's local date.
    assert_eq!(day.input_tokens, 1050);
    assert_eq!(day.output_tokens, 210);
    assert_eq!(day.cache_read_tokens, 300);
    assert_eq!(day.reasoning_tokens, 5);
    assert_eq!(day.sessions, 2);
    assert_eq!(day.api_calls, 4);
    assert!((day.estimated_cost - 0.95).abs() < 1e-12);
    assert!((day.actual_cost - 0.8).abs() < 1e-12);

    // Main-loop rows by route plus aux folded into matching (model, provider) pairs, with
    // aux-only models getting their own row.
    let main = report
        .by_model
        .iter()
        .find(|row| row.model == "main-model" && row.billing_provider == "anthropic")
        .unwrap();
    assert_eq!(main.input_tokens, 700 + 200);
    assert_eq!(main.output_tokens, 150 + 30);
    assert_eq!(main.api_calls, 2 + 1);
    assert!((main.estimated_cost - (0.7 + 0.05)).abs() < 1e-12);
    assert!((main.actual_cost - (0.6 + 0.03)).abs() < 1e-12);
    let other = report
        .by_model
        .iter()
        .find(|row| row.model == "other-model" && row.billing_provider == "openai")
        .unwrap();
    assert_eq!(other.input_tokens, 50 + 40);
    // Aux calls live inside sessions the main rows already counted; only aux-only pairs mint
    // a new sessions figure (upstream `_merge_aux_into_rows`).
    assert_eq!(other.sessions, 1);
    let vision = report
        .by_model
        .iter()
        .find(|row| row.model == "aux-vision")
        .unwrap();
    assert_eq!(vision.sessions, 1);
    assert_eq!(vision.input_tokens, 200);
    assert_eq!(vision.cache_read_tokens, 40);
    assert_eq!(vision.reasoning_tokens, 5);
    assert!((vision.estimated_cost - 0.03).abs() < 1e-12);
    assert!((vision.actual_cost - 0.03).abs() < 1e-12);

    // Per-task summary sums across models.
    let compression = report
        .by_task
        .iter()
        .find(|task| task.task == "compression")
        .unwrap();
    assert_eq!(compression.input_tokens, 240);
    assert_eq!(compression.output_tokens, 35);
    assert_eq!(compression.api_calls, 2);
    assert!((compression.estimated_cost - 0.06).abs() < 1e-12);
    let vision_task = report
        .by_task
        .iter()
        .find(|task| task.task == "vision")
        .unwrap();
    assert_eq!(vision_task.input_tokens, 200);
    assert_eq!(vision_task.models, vec!["aux-vision".to_owned()]);

    // Source filter narrows both rows and tasks.
    let telegram = usage_analytics_report(dir.path(), 30, Some("telegram")).unwrap();
    assert_eq!(telegram.by_model.len(), 1);
    assert_eq!(telegram.by_model[0].model, "other-model");
    assert_eq!(telegram.by_task.len(), 1);
    assert_eq!(telegram.by_task[0].task, "compression");
    assert_eq!(telegram.by_task[0].input_tokens, 40);
    assert_eq!(telegram.daily[0].input_tokens, 50);

    // Empty window returns empty series.
    let empty = usage_analytics_report(dir.path(), 0, Some("no-such-source")).unwrap();
    assert!(empty.by_model.is_empty() && empty.by_task.is_empty() && empty.daily.is_empty());
}

#[test]
fn session_aggregate_fallback_when_no_per_call_rows_exist() {
    let dir = tempfile::tempdir().unwrap();
    let connection = rusqlite::Connection::open(dir.path().join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE session_metadata (
                session_id TEXT PRIMARY KEY, source TEXT, model TEXT, billing_provider TEXT,
                started_at REAL, input_tokens INTEGER, output_tokens INTEGER,
                cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER,
                estimated_cost_usd REAL, actual_cost_usd REAL, api_call_count INTEGER
            );
            CREATE TABLE session_model_usage (
                session_id TEXT, model TEXT, billing_provider TEXT, api_call_count INTEGER,
                input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER,
                cache_write_tokens INTEGER, reasoning_tokens INTEGER,
                estimated_cost_usd REAL, actual_cost_usd REAL, task TEXT, last_seen REAL
            );",
        )
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    connection
        .execute(
            "INSERT INTO session_metadata VALUES ('old', 'cli', 'old-model', 'deepseek', ?1, \
             100, 20, 5, 0, 1, 0.25, 0.2, 2)",
            params![now - 10.0],
        )
        .unwrap();
    let report = usage_analytics_report(dir.path(), 30, None).unwrap();
    assert_eq!(report.by_model.len(), 1);
    let row = &report.by_model[0];
    assert_eq!(row.model, "old-model");
    assert_eq!(row.billing_provider, "deepseek");
    assert_eq!(row.input_tokens, 100);
    assert_eq!(row.api_calls, 2);
    assert!((row.estimated_cost - 0.25).abs() < 1e-12);
    assert!((row.actual_cost - 0.2).abs() < 1e-12);
    assert!(report.by_task.is_empty());
}
