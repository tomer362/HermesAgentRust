use std::str::FromStr;

use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_sqlite::{
    SessionFilters, SqliteSession, list_sessions, set_session_archived, set_session_hidden,
    set_session_title,
};
use tempfile::TempDir;

#[tokio::test]
async fn hidden_and_archived_flags_filter_the_inventory_and_title_checks_holders() {
    let temp = TempDir::new().unwrap();
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let mut session = SqliteSession::open(temp.path().to_path_buf(), id.clone(), false)
        .await
        .unwrap();
    session
        .append(&[Message::User {
            content: "hello".into(),
        }])
        .await
        .unwrap();
    assert_eq!(
        set_session_title(temp.path().to_path_buf(), id.clone(), "Titled")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        list_sessions(temp.path(), &SessionFilters::default())
            .unwrap()
            .len(),
        1
    );

    set_session_hidden(temp.path().to_path_buf(), id.clone(), true)
        .await
        .unwrap();
    assert!(
        list_sessions(temp.path(), &SessionFilters::default())
            .unwrap()
            .is_empty()
    );
    let hidden = list_sessions(
        temp.path(),
        &SessionFilters {
            include_hidden: true,
            ..SessionFilters::default()
        },
    )
    .unwrap();
    assert_eq!(hidden.len(), 1);
    assert!(hidden[0].hidden);
    assert_eq!(hidden[0].title.as_deref(), Some("Titled"));

    set_session_hidden(temp.path().to_path_buf(), id.clone(), false)
        .await
        .unwrap();
    set_session_archived(temp.path().to_path_buf(), id.clone(), true)
        .await
        .unwrap();
    assert!(
        list_sessions(temp.path(), &SessionFilters::default())
            .unwrap()
            .is_empty()
    );
    let archived = list_sessions(
        temp.path(),
        &SessionFilters {
            include_archived: true,
            ..SessionFilters::default()
        },
    )
    .unwrap();
    assert_eq!(archived.len(), 1);
    assert!(archived[0].archived);
}
