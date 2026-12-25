#![forbid(unsafe_code)]

use hermes_contracts::{SessionId, TokenUsage};
use hermes_runtime::Session;
use hermes_runtime::pricing::UsageRecord;
use hermes_sqlite::SqliteSession;
use rusqlite::params;

fn id(text: &str) -> SessionId {
    SessionId::try_from(text.to_owned()).unwrap()
}

#[tokio::test]
async fn one_time_seed_backfills_legacy_sessions_without_overwriting_breakdown() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_path_buf();
    // Initialize the Rust schema, then simulate an older import store with aggregate counters
    // and no per-model rows.
    let session = SqliteSession::open(root.clone(), id("anchor"), false)
        .await
        .unwrap();
    drop(session);
    {
        let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
        connection
            .execute(
                "DELETE FROM state_meta WHERE key = 'migration.session_model_usage_seed_v1'",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO session_metadata (session_id, model, billing_provider, billing_base_url, \
                 billing_mode, api_call_count, input_tokens, output_tokens, cache_read_tokens, \
                 cache_write_tokens, reasoning_tokens, estimated_cost_usd, actual_cost_usd, \
                 cost_status, cost_source, started_at, ended_at) \
                 VALUES ('legacy', 'legacy-model', 'anthropic', 'https://api.anthropic.com', \
                 '', 2, 700, 300, 40, 60, 7, 0.5, 0.25, 'estimated', 'official_docs_snapshot', \
                 1000.0, 1600.0)",
                [],
            )
            .unwrap();
        // Zero-usage sessions are not seeded.
        connection
            .execute(
                "INSERT INTO session_metadata (session_id, model, input_tokens, output_tokens) \
                 VALUES ('empty-legacy', 'legacy-model', 0, 0)",
                [],
            )
            .unwrap();
        // An existing per-model row wins via INSERT OR IGNORE.
        connection
            .execute(
                "INSERT INTO session_metadata (session_id, model, billing_provider, api_call_count, \
                 input_tokens, output_tokens, estimated_cost_usd, started_at) \
                 VALUES ('with-row', 'legacy-model', 'anthropic', 1, 999, 0, 1.0, 900.0)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO session_model_usage (session_id, model, billing_provider, \
                 api_call_count, input_tokens, output_tokens, estimated_cost_usd, cost_status, \
                 cost_source) VALUES ('with-row', 'legacy-model', 'anthropic', 1, 99, 0, 1.0, \
                 'estimated', 'official_docs_snapshot')",
                [],
            )
            .unwrap();
    }
    // Opening an existing session runs the one-time migration seed.
    let session = SqliteSession::open(root.clone(), id("legacy"), true)
        .await
        .unwrap();
    let rows = session.model_usage().await.unwrap();
    let seeded = rows
        .iter()
        .find(|row| row.model == "legacy-model" && row.api_call_count == 2)
        .unwrap_or_else(|| panic!("seeded row missing: {rows:?}"));
    assert_eq!(seeded.model, "legacy-model");
    assert_eq!(seeded.billing_provider, "anthropic");
    assert_eq!(seeded.billing_base_url, "https://api.anthropic.com");
    assert_eq!(seeded.task, "");
    assert_eq!(seeded.api_call_count, 2);
    assert_eq!(
        (
            seeded.input_tokens,
            seeded.output_tokens,
            seeded.cache_read_tokens,
            seeded.cache_write_tokens,
            seeded.reasoning_tokens
        ),
        (700, 300, 40, 60, 7)
    );
    assert!((seeded.estimated_cost_usd - 0.5).abs() < 1e-12);
    assert!((seeded.actual_cost_usd - 0.25).abs() < 1e-12);
    assert_eq!(seeded.cost_status.as_deref(), Some("estimated"));
    assert_eq!(
        seeded.cost_source.as_deref(),
        Some("official_docs_snapshot")
    );
    {
        let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
        let (first, last): (Option<f64>, Option<f64>) = connection
            .query_row(
                "SELECT first_seen, last_seen FROM session_model_usage WHERE session_id = 'legacy'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((first, last), (Some(1000.0), Some(1600.0)));
        let empty: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM session_model_usage WHERE session_id = 'empty-legacy'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(empty, 0);
        let existing: i64 = connection
            .query_row(
                "SELECT input_tokens FROM session_model_usage WHERE session_id = 'with-row'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(existing, 99);

        // The seed marker makes the backfill one-time: a session that acquires counters after
        // the migration is not re-seeded by a later open.
        connection
            .execute(
                "INSERT INTO session_metadata (session_id, model, input_tokens, output_tokens, \
                 started_at) VALUES ('after-marker', 'late-model', 12, 3, 2000.0)",
                [],
            )
            .unwrap();
    }
    drop(session);
    let session = SqliteSession::open(root, id("legacy"), true).await.unwrap();
    let after: i64 = {
        let rows = session.model_usage().await.unwrap();
        rows.iter().filter(|row| row.model == "late-model").count() as i64
    };
    assert_eq!(after, 0);
}

#[tokio::test]
async fn actual_cost_accumulates_and_absolute_updates_replace_it() {
    let directory = tempfile::tempdir().unwrap();
    let mut session = SqliteSession::open(directory.path().to_path_buf(), id("costs"), false)
        .await
        .unwrap();
    session
        .record_usage(&UsageRecord {
            usage: TokenUsage {
                input_tokens: 100,
                output_tokens: 10,
                ..TokenUsage::default()
            },
            model: Some("m".into()),
            billing_provider: Some("openrouter".into()),
            billing_base_url: Some("https://openrouter.ai/api/v1".into()),
            estimated_cost_usd: Some(0.5),
            actual_cost_usd: Some(0.25),
            cost_status: Some("actual".into()),
            cost_source: Some("provider_generation_api".into()),
            ..UsageRecord::default()
        })
        .await
        .unwrap();
    let totals = session.usage_totals().await.unwrap();
    assert!((totals.estimated_cost_usd - 0.5).abs() < 1e-12);
    assert!((totals.actual_cost_usd - 0.25).abs() < 1e-12);
    assert_eq!(totals.cost_status.as_deref(), Some("actual"));
    let rows = session.model_usage().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!((rows[0].estimated_cost_usd - 0.5).abs() < 1e-12);
    assert!((rows[0].actual_cost_usd - 0.25).abs() < 1e-12);

    // A later record without an actual cost leaves the accumulated billed figure untouched.
    session
        .record_usage(&UsageRecord {
            usage: TokenUsage {
                input_tokens: 5,
                ..TokenUsage::default()
            },
            model: Some("m".into()),
            billing_provider: Some("openrouter".into()),
            billing_base_url: Some("https://openrouter.ai/api/v1".into()),
            estimated_cost_usd: Some(0.02),
            cost_status: Some("estimated".into()),
            cost_source: Some("official_docs_snapshot".into()),
            ..UsageRecord::default()
        })
        .await
        .unwrap();
    let totals = session.usage_totals().await.unwrap();
    assert!((totals.estimated_cost_usd - 0.52).abs() < 1e-12);
    assert!((totals.actual_cost_usd - 0.25).abs() < 1e-12);
    assert_eq!(totals.api_call_count, 2);

    // A second actual cost adds to both the session totals and the per-route row.
    session
        .record_usage(&UsageRecord {
            usage: TokenUsage {
                input_tokens: 1,
                ..TokenUsage::default()
            },
            model: Some("m".into()),
            billing_provider: Some("openrouter".into()),
            billing_base_url: Some("https://openrouter.ai/api/v1".into()),
            estimated_cost_usd: None,
            actual_cost_usd: Some(0.05),
            cost_status: Some("actual".into()),
            cost_source: Some("provider_generation_api".into()),
            ..UsageRecord::default()
        })
        .await
        .unwrap();
    let totals = session.usage_totals().await.unwrap();
    assert!((totals.actual_cost_usd - 0.30).abs() < 1e-12);
    let rows = session.model_usage().await.unwrap();
    assert!((rows[0].actual_cost_usd - 0.30).abs() < 1e-12);

    // Absolute cumulative updates replace actual cost (and skip the per-route breakdown).
    session
        .set_usage_absolute(
            &UsageRecord {
                usage: TokenUsage {
                    input_tokens: 50,
                    ..TokenUsage::default()
                },
                model: Some("m".into()),
                billing_provider: Some("openrouter".into()),
                billing_base_url: Some("https://openrouter.ai/api/v1".into()),
                estimated_cost_usd: Some(0.9),
                actual_cost_usd: Some(1.25),
                cost_status: Some("actual".into()),
                cost_source: Some("provider_generation_api".into()),
                ..UsageRecord::default()
            },
            3,
        )
        .await
        .unwrap();
    let totals = session.usage_totals().await.unwrap();
    assert_eq!(totals.api_call_count, 3);
    assert!((totals.actual_cost_usd - 1.25).abs() < 1e-12);
    // Applying an absolute update with no actual cost keeps the stored billed figure.
    session
        .set_usage_absolute(
            &UsageRecord {
                usage: TokenUsage {
                    input_tokens: 51,
                    ..TokenUsage::default()
                },
                model: Some("m".into()),
                billing_provider: Some("openrouter".into()),
                billing_base_url: Some("https://openrouter.ai/api/v1".into()),
                estimated_cost_usd: Some(0.95),
                ..UsageRecord::default()
            },
            3,
        )
        .await
        .unwrap();
    let totals = session.usage_totals().await.unwrap();
    assert!((totals.actual_cost_usd - 1.25).abs() < 1e-12);
    assert_eq!(totals.input_tokens, 51);

    // Direct fixture rows inserted by older code round-trip through the same columns.
    drop(session);
    let connection = rusqlite::Connection::open(directory.path().join("sessions.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE session_metadata SET actual_cost_usd = 1.5 WHERE session_id = ?1",
            params!["costs"],
        )
        .unwrap();
    drop(connection);
    let session = SqliteSession::open(directory.path().to_path_buf(), id("costs"), true)
        .await
        .unwrap();
    assert!((session.usage_totals().await.unwrap().actual_cost_usd - 1.5).abs() < 1e-12);
}
