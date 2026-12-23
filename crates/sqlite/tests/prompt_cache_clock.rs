#![forbid(unsafe_code)]

use hermes_contracts::SessionId;
use hermes_runtime::Session;
use hermes_runtime::compaction::Compaction;
use hermes_sqlite::SqliteSession;

#[tokio::test]
async fn prompt_cache_clock_roundtrips_and_generation_tracks_compactions() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_path_buf();
    let id = SessionId::new_interactive();
    let mut session = SqliteSession::open(root.clone(), id.clone(), false)
        .await
        .unwrap();
    assert_eq!(session.prompt_cache_clock().await.unwrap(), None);
    assert_eq!(session.prompt_cache_generation().await.unwrap(), 0);

    let event = r#"{"tier":"1h","confidence":"proven"}"#;
    session.set_prompt_cache_clock(Some(event)).await.unwrap();
    assert_eq!(
        session.prompt_cache_clock().await.unwrap().as_deref(),
        Some(event)
    );

    session
        .save_compaction(&Compaction {
            covered: 0,
            messages: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(session.prompt_cache_generation().await.unwrap(), 1);

    drop(session);
    let reopened = SqliteSession::open(root.clone(), id.clone(), true)
        .await
        .unwrap();
    assert_eq!(
        reopened.prompt_cache_clock().await.unwrap().as_deref(),
        Some(event)
    );
    assert_eq!(reopened.prompt_cache_generation().await.unwrap(), 1);

    reopened.set_prompt_cache_clock(None).await.unwrap();
    assert_eq!(reopened.prompt_cache_clock().await.unwrap(), None);

    let other = SqliteSession::open(root, SessionId::new_interactive(), false)
        .await
        .unwrap();
    assert_eq!(other.prompt_cache_clock().await.unwrap(), None);
    assert_eq!(other.prompt_cache_generation().await.unwrap(), 0);
}
