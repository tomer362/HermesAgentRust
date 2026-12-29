#![forbid(unsafe_code)]

use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply, SessionId, TokenUsage, ToolCall};
use hermes_runtime::Session;
use hermes_runtime::pricing::{BillingRoute, UsageRecord};
use hermes_runtime::{
    AdapterError, ApprovalDecision, Model, TextOutput, ToolDispatcher, ToolEffect, ToolPreparation,
    TurnInput, TurnLimits, run_turn,
};
use hermes_sqlite::SqliteSession;
use rusqlite::Connection;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Replays scripted replies, reporting one usage delta per model call.
struct Scripted {
    replies: Vec<(ModelReply, Option<TokenUsage>)>,
    route: Option<BillingRoute>,
}

#[async_trait]
impl Model for Scripted {
    async fn reply(
        &mut self,
        _: &[Message],
        output: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        let (reply, usage) = self.replies.remove(0);
        if let Some(usage) = usage {
            output.report_usage(usage).await?;
        }
        Ok(reply)
    }

    fn billing_route(&self) -> Option<BillingRoute> {
        self.route.clone()
    }
}

struct Tools;

#[async_trait]
impl ToolDispatcher for Tools {
    fn prepare(&self, _: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        Ok(ToolPreparation::Ready(ToolEffect::ReplaySafe))
    }

    async fn approve_external(&self, _: &SessionId, _: &ToolCall) -> ApprovalDecision {
        ApprovalDecision::Approved
    }

    async fn invoke(&self, _: &ToolCall, _: &[Message]) -> Result<String, AdapterError> {
        Ok("ok".into())
    }
}

fn text(body: &str) -> ModelReply {
    ModelReply::Text {
        chunks: vec![body.into()],
        reasoning: Vec::new(),
    }
}

fn sonnet() -> Option<BillingRoute> {
    Some(BillingRoute {
        provider: "anthropic".into(),
        model: "claude-sonnet-4-5".into(),
        base_url: "https://api.anthropic.com/v1/messages".into(),
    })
}

async fn turn(session: &mut SqliteSession, model: &mut Scripted, input: TurnInput) {
    let (events, mut receiver) = mpsc::channel(32);
    let drain = tokio::spawn(async move { while receiver.recv().await.is_some() {} });
    run_turn(
        session,
        model,
        &Tools,
        input,
        events,
        CancellationToken::new(),
        TurnLimits {
            max_model_calls: 4,
            timeout: Duration::from_secs(5),
            compaction: None,
            max_input_tokens: None,
        },
    )
    .await
    .unwrap();
    drain.await.unwrap();
}

fn usage(input: u64, output: u64, read: u64, write: u64, reasoning: u64) -> TokenUsage {
    TokenUsage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: read,
        cache_write_tokens: write,
        reasoning_tokens: reasoning,
        cache_write_1h_tokens: 0,
        ..TokenUsage::default()
    }
}

fn close(actual: f64, expected: f64) {
    assert!((actual - expected).abs() < 1e-9, "{actual} != {expected}");
}

#[tokio::test]
async fn counters_and_cost_accumulate_across_model_calls_turns_and_resume() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_path_buf();
    let id = SessionId::new_interactive();
    let mut session = SqliteSession::open(root.clone(), id.clone(), false)
        .await
        .unwrap();
    assert_eq!(session.usage_totals().await.unwrap().api_call_count, 0);

    // One turn with a tool round trip is two model calls, so two deltas.
    let mut model = Scripted {
        replies: vec![
            (
                ModelReply::ToolCalls {
                    calls: vec![ToolCall {
                        id: "c1".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({}),
                    }],
                    content: None,
                    reasoning: Vec::new(),
                },
                Some(usage(1_000_000, 0, 0, 1_000_000, 0)),
            ),
            (text("done"), Some(usage(100, 200, 1_000_000, 0, 50))),
        ],
        route: sonnet(),
    };
    turn(&mut session, &mut model, TurnInput::New("go".into())).await;
    let totals = session.usage_totals().await.unwrap();
    assert_eq!(totals.input_tokens, 1_000_100);
    assert_eq!(totals.output_tokens, 200);
    assert_eq!(totals.cache_read_tokens, 1_000_000);
    assert_eq!(totals.cache_write_tokens, 1_000_000);
    assert_eq!(totals.reasoning_tokens, 50);
    assert_eq!(totals.api_call_count, 2);
    // call 1: 3.00 + 3.75; call 2: 100 * 3/1M + 200 * 15/1M + 0.30
    close(totals.estimated_cost_usd, 6.75 + 0.0003 + 0.003 + 0.30);
    assert_eq!(totals.cost_status.as_deref(), Some("estimated"));
    assert_eq!(
        totals.cost_source.as_deref(),
        Some("official_docs_snapshot")
    );
    assert_eq!(
        totals.pricing_version.as_deref(),
        Some("anthropic-pricing-2026-05")
    );
    assert_eq!(totals.billing_provider.as_deref(), Some("anthropic"));
    assert_eq!(totals.model.as_deref(), Some("claude-sonnet-4-5"));
    drop(session);

    // Resuming keeps adding to the same row; a model switch does not rewrite the route.
    let mut session = SqliteSession::open(root.clone(), id.clone(), true)
        .await
        .unwrap();
    let mut model = Scripted {
        replies: vec![(text("again"), Some(usage(1_000_000, 0, 0, 0, 0)))],
        route: Some(BillingRoute {
            provider: String::new(),
            model: "gpt-4o".into(),
            base_url: "https://api.openai.com/v1/chat/completions".into(),
        }),
    };
    turn(&mut session, &mut model, TurnInput::New("more".into())).await;
    let resumed = session.usage_totals().await.unwrap();
    assert_eq!(resumed.input_tokens, 2_000_100);
    assert_eq!(resumed.api_call_count, 3);
    close(resumed.estimated_cost_usd, totals.estimated_cost_usd + 2.50);
    assert_eq!(
        resumed.pricing_version.as_deref(),
        Some("openai-pricing-2026-03-16")
    );
    assert_eq!(resumed.model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(resumed.billing_provider.as_deref(), Some("anthropic"));
}

#[tokio::test]
async fn unpriced_and_routeless_models_count_tokens_without_inventing_cost() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_path_buf();
    let id = SessionId::new_interactive();
    let mut session = SqliteSession::open(root.clone(), id.clone(), false)
        .await
        .unwrap();
    let mut model = Scripted {
        replies: vec![(text("a"), Some(usage(10, 20, 0, 0, 0)))],
        route: Some(BillingRoute {
            provider: String::new(),
            model: "local".into(),
            base_url: "http://127.0.0.1:8080/v1/chat/completions".into(),
        }),
    };
    turn(&mut session, &mut model, TurnInput::New("x".into())).await;
    let mut model = Scripted {
        replies: vec![
            (text("b"), Some(usage(1, 2, 3, 4, 0))),
            (text("never used"), None),
        ],
        route: None,
    };
    turn(&mut session, &mut model, TurnInput::New("y".into())).await;
    let totals = session.usage_totals().await.unwrap();
    assert_eq!(totals.input_tokens, 11);
    assert_eq!(totals.output_tokens, 22);
    assert_eq!(totals.cache_read_tokens, 3);
    assert_eq!(totals.cache_write_tokens, 4);
    assert_eq!(totals.api_call_count, 2);
    assert_eq!(totals.estimated_cost_usd, 0.0);
    assert_eq!(totals.cost_status.as_deref(), Some("unknown"));
    assert_eq!(totals.billing_provider, None);

    // A call that reports no usage records nothing.
    let mut quiet = Scripted {
        replies: vec![(text("c"), None)],
        route: sonnet(),
    };
    turn(&mut session, &mut quiet, TurnInput::New("z".into())).await;
    assert_eq!(session.usage_totals().await.unwrap().api_call_count, 2);
}

#[tokio::test]
async fn adds_to_columns_imported_sessions_already_carry() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_path_buf();
    let id = SessionId::new_interactive();
    let session = SqliteSession::open(root.clone(), id.clone(), false)
        .await
        .unwrap();
    drop(session);
    let database = Connection::open(root.join("sessions.sqlite3")).unwrap();
    database
        .execute(
            "INSERT INTO session_metadata(session_id, input_tokens, output_tokens, model) \
             VALUES (?1, 7, NULL, 'imported-model')",
            [id.as_str()],
        )
        .unwrap();
    database
        .execute(
            "INSERT INTO messages(session_id, payload) VALUES (?1, ?2)",
            rusqlite::params![
                id.as_str(),
                serde_json::to_string(&Message::User {
                    content: "old".into()
                })
                .unwrap()
            ],
        )
        .unwrap();
    let mut session = SqliteSession::open(root, id, true).await.unwrap();
    let mut model = Scripted {
        replies: vec![(text("hi"), Some(usage(5, 6, 0, 0, 0)))],
        route: sonnet(),
    };
    turn(&mut session, &mut model, TurnInput::New("new".into())).await;
    let totals = session.usage_totals().await.unwrap();
    assert_eq!(totals.input_tokens, 12);
    assert_eq!(totals.output_tokens, 6);
    assert_eq!(totals.api_call_count, 1);
    // The first accounted call replaces the imported session's requested route, like upstream.
    assert_eq!(totals.model.as_deref(), Some("claude-sonnet-4-5"));
}

fn record(model: &str, provider: &str, usage: TokenUsage) -> UsageRecord {
    UsageRecord {
        usage,
        model: Some(model.into()),
        billing_provider: Some(provider.into()),
        billing_base_url: Some(format!("https://{provider}.example/v1")),
        estimated_cost_usd: Some(0.5),
        cost_status: Some("estimated".into()),
        ..UsageRecord::default()
    }
}

#[tokio::test]
async fn mid_session_model_switch_is_split_in_the_per_model_breakdown() {
    let directory = tempfile::tempdir().unwrap();
    let id = SessionId::new_interactive();
    let mut session = SqliteSession::open(directory.path().to_path_buf(), id, false)
        .await
        .unwrap();
    session
        .record_usage(&record("model-a", "alpha", usage(10, 1, 0, 0, 0)))
        .await
        .unwrap();
    session
        .record_usage(&record("model-b", "beta", usage(20, 2, 3, 0, 0)))
        .await
        .unwrap();
    session
        .record_usage(&record("model-a", "alpha", usage(5, 1, 0, 0, 2)))
        .await
        .unwrap();
    // A record without a route lands on the session's recorded route.
    session
        .record_usage(&UsageRecord {
            usage: usage(1, 1, 0, 0, 0),
            ..UsageRecord::default()
        })
        .await
        .unwrap();

    let totals = session.usage_totals().await.unwrap();
    assert_eq!(totals.input_tokens, 36);
    assert_eq!(totals.api_call_count, 4);
    assert_eq!(totals.model.as_deref(), Some("model-a"));
    let rows = session.model_usage().await.unwrap();
    assert_eq!(rows.len(), 2);
    let a = &rows[0];
    assert_eq!((a.model.as_str(), a.task.as_str()), ("model-a", ""));
    assert_eq!(a.billing_provider, "alpha");
    assert_eq!(a.api_call_count, 3);
    assert_eq!(a.input_tokens, 16);
    assert_eq!(a.output_tokens, 3);
    assert_eq!(a.reasoning_tokens, 2);
    close(a.estimated_cost_usd, 1.0);
    let b = &rows[1];
    assert_eq!(b.model, "model-b");
    assert_eq!(b.api_call_count, 1);
    assert_eq!(b.input_tokens, 20);
    assert_eq!(b.cache_read_tokens, 3);
    // The breakdown sums to the session counters.
    assert_eq!(a.input_tokens + b.input_tokens, totals.input_tokens);
}

#[tokio::test]
async fn auxiliary_usage_never_touches_session_counters_or_inherits_the_route() {
    let directory = tempfile::tempdir().unwrap();
    let id = SessionId::new_interactive();
    let mut session = SqliteSession::open(directory.path().to_path_buf(), id, false)
        .await
        .unwrap();
    session
        .record_usage(&record("main", "alpha", usage(10, 1, 0, 0, 0)))
        .await
        .unwrap();
    session
        .record_auxiliary_usage(
            "compression",
            &UsageRecord {
                usage: usage(300, 40, 0, 0, 0),
                ..UsageRecord::default()
            },
        )
        .await
        .unwrap();
    session
        .record_auxiliary_usage(
            "compression",
            &record("summarizer", "beta", usage(1, 1, 0, 0, 0)),
        )
        .await
        .unwrap();
    let totals = session.usage_totals().await.unwrap();
    assert_eq!(totals.input_tokens, 10);
    assert_eq!(totals.api_call_count, 1);
    let rows = session.model_usage().await.unwrap();
    let aux: Vec<_> = rows
        .iter()
        .filter(|row| row.task == "compression")
        .collect();
    assert_eq!(aux.len(), 2);
    let unrouted = aux.iter().find(|row| row.model == "unknown").unwrap();
    assert_eq!(unrouted.billing_provider, "");
    assert_eq!(unrouted.input_tokens, 300);
    assert_eq!(rows.iter().filter(|row| row.task.is_empty()).count(), 1);
}

#[tokio::test]
async fn absolute_update_sets_totals_and_skips_the_breakdown() {
    let directory = tempfile::tempdir().unwrap();
    let id = SessionId::new_interactive();
    let mut session = SqliteSession::open(directory.path().to_path_buf(), id, false)
        .await
        .unwrap();
    session
        .record_usage(&record("main", "alpha", usage(10, 1, 0, 0, 0)))
        .await
        .unwrap();
    session
        .set_usage_absolute(&record("main", "alpha", usage(100, 50, 7, 0, 3)), 6)
        .await
        .unwrap();
    let totals = session.usage_totals().await.unwrap();
    assert_eq!(totals.input_tokens, 100);
    assert_eq!(totals.output_tokens, 50);
    assert_eq!(totals.cache_read_tokens, 7);
    assert_eq!(totals.reasoning_tokens, 3);
    assert_eq!(totals.api_call_count, 6);
    close(totals.estimated_cost_usd, 0.5);
    let rows = session.model_usage().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].input_tokens, 10);
    assert_eq!(rows[0].api_call_count, 1);
}
