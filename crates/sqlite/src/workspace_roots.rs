//! Session-derived workspace roots for the dashboard chat workspace picker.
//!
//! Reads distinct non-empty `session_metadata.cwd` values (excluding archived rows when the
//! column exists) with per-cwd session counts and last activity, mirroring upstream
//! `distinct_session_cwds` without initializing or writing a store that was never created.

use std::collections::HashSet;
use std::path::Path;

use crate::{AdapterError, connect_existing};

#[derive(Clone, Debug, PartialEq)]
pub struct SessionCwdUsage {
    pub cwd: String,
    pub sessions: u64,
    pub last_active: f64,
}

pub fn distinct_session_cwds(root: &Path) -> Result<Vec<SessionCwdUsage>, AdapterError> {
    let root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let db_path = root.join("sessions.sqlite3");
    if !db_path.is_file() {
        return Ok(Vec::new());
    }
    let connection = connect_existing(&db_path)?;
    let has_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_metadata')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(Vec::new());
    }
    let columns: HashSet<String> = connection
        .prepare("SELECT name FROM pragma_table_info('session_metadata')")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    if !columns.contains("cwd") {
        return Ok(Vec::new());
    }
    let last_expr = if columns.contains("last_activity_at") {
        "MAX(COALESCE(last_activity_at, ended_at, started_at, 0))"
    } else if columns.contains("ended_at") && columns.contains("started_at") {
        "MAX(COALESCE(ended_at, started_at, 0))"
    } else if columns.contains("started_at") {
        "MAX(COALESCE(started_at, 0))"
    } else {
        "0"
    };
    let archived_filter = if columns.contains("archived") {
        " AND COALESCE(archived, 0) = 0"
    } else {
        ""
    };
    let sql = format!(
        "SELECT TRIM(cwd) AS cwd, COUNT(*) AS sessions, {last_expr} AS last_active \
         FROM session_metadata \
         WHERE cwd IS NOT NULL AND TRIM(cwd) <> ''{archived_filter} \
         GROUP BY TRIM(cwd) ORDER BY last_active DESC, cwd ASC"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map([], |row| {
        Ok(SessionCwdUsage {
            cwd: row.get::<_, String>(0)?,
            sessions: row.get::<_, i64>(1)?.max(0) as u64,
            last_active: row.get::<_, f64>(2)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// One stored session row projected for `projects.tree` / `projects.project_sessions`.
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectTreeSession {
    pub id: String,
    pub title: Option<String>,
    pub preview: Option<String>,
    pub source: Option<String>,
    pub model: Option<String>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub git_repo_root: Option<String>,
    pub parent_session_id: Option<String>,
    pub started_at: f64,
    pub ended_at: Option<f64>,
    pub last_active: f64,
    pub message_count: u64,
    pub tool_call_count: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub actual_cost_usd: Option<f64>,
    pub estimated_cost_usd: Option<f64>,
    pub archived: bool,
}

/// Read user-facing stored session rows for the project tree. Never creates the store; a missing
/// database yields an empty list. `excluded_sources` are dropped exactly like upstream's
/// `_PROJECT_TREE_EXCLUDED_SOURCES`.
pub fn project_tree_sessions(
    root: &Path,
    limit: u32,
    excluded_sources: &[&str],
) -> Result<Vec<ProjectTreeSession>, AdapterError> {
    let root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let db_path = root.join("sessions.sqlite3");
    if !db_path.is_file() {
        return Ok(Vec::new());
    }
    let connection = connect_existing(&db_path)?;
    let has_table = |name: &str| -> rusqlite::Result<bool> {
        connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [name],
            |row| row.get(0),
        )
    };
    if !has_table("session_metadata")? {
        return Ok(Vec::new());
    }
    let has_messages = has_table("messages")?;
    let preview_expr = if has_messages {
        "(SELECT json_extract(m.payload, '$.content') FROM messages m \
          WHERE m.session_id = sm.session_id AND json_valid(m.payload) \
          AND json_extract(m.payload, '$.role') = 'user' ORDER BY m.rowid LIMIT 1)"
    } else {
        "NULL"
    };
    let source_filter = if excluded_sources.is_empty() {
        String::new()
    } else {
        let list = excluded_sources
            .iter()
            .map(|source| format!("'{}'", source.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(", ");
        format!(" AND COALESCE(sm.source, '') NOT IN ({list}, 'subagent')")
    };
    let message_floor = if has_messages {
        "(COALESCE(sm.message_count, 0) >= 1 OR EXISTS(SELECT 1 FROM messages m2 WHERE m2.session_id = sm.session_id))"
    } else {
        "COALESCE(sm.message_count, 0) >= 1"
    };
    let sql = format!(
        "SELECT sm.session_id, sm.title, {preview_expr}, sm.source, sm.model, sm.cwd, \
         sm.git_branch, sm.git_repo_root, sm.parent_session_id, \
         COALESCE(sm.started_at, 0), sm.ended_at, \
         COALESCE(sm.last_activity_at, sm.ended_at, sm.started_at, 0), \
         COALESCE(sm.message_count, 0), COALESCE(sm.tool_call_count, 0), \
         COALESCE(sm.input_tokens, 0), COALESCE(sm.output_tokens, 0), \
         sm.actual_cost_usd, sm.estimated_cost_usd, COALESCE(sm.archived, 0) \
         FROM session_metadata sm \
         WHERE {message_floor} AND COALESCE(sm.archived, 0) = 0 \
         AND COALESCE(sm.hidden, 0) = 0{source_filter} \
         ORDER BY COALESCE(sm.last_activity_at, sm.ended_at, sm.started_at, 0) DESC, sm.session_id ASC \
         LIMIT ?1"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map([i64::from(limit)], |row| {
        Ok(ProjectTreeSession {
            id: row.get(0)?,
            title: row.get(1)?,
            preview: row.get(2)?,
            source: row.get(3)?,
            model: row.get(4)?,
            cwd: row.get(5)?,
            git_branch: row.get(6)?,
            git_repo_root: row.get(7)?,
            parent_session_id: row.get(8)?,
            started_at: row.get(9)?,
            ended_at: row.get(10)?,
            last_active: row.get(11)?,
            message_count: row.get::<_, i64>(12)?.max(0) as u64,
            tool_call_count: row.get::<_, i64>(13)?.max(0) as u64,
            input_tokens: row.get::<_, i64>(14)?.max(0) as u64,
            output_tokens: row.get::<_, i64>(15)?.max(0) as u64,
            actual_cost_usd: row.get(16)?,
            estimated_cost_usd: row.get(17)?,
            archived: row.get::<_, i64>(18)? != 0,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::initialize_session_store;
    use rusqlite::Connection;
    use std::collections::HashMap;

    #[test]
    fn distinct_cwds_aggregate_and_skip_archived_without_creating_a_store() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        assert!(distinct_session_cwds(&missing).unwrap().is_empty());

        let root = dir.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        initialize_session_store(&root.join("sessions.sqlite3")).unwrap();
        let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
        connection
            .execute_batch(
                "INSERT INTO session_metadata(session_id, cwd, started_at, last_activity_at, archived)
                 VALUES ('a', '/work/one', 1, 10, 0), ('b', '/work/one', 2, 30, 0),
                        ('c', '/work/two', 3, 20, 1), ('d', '  ', 4, 40, 0);",
            )
            .unwrap();
        let rows = distinct_session_cwds(&root).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cwd, "/work/one");
        assert_eq!(rows[0].sessions, 2);
        assert_eq!(rows[0].last_active, 30.0);

        let mut seen = HashMap::new();
        seen.insert(rows[0].cwd.clone(), rows[0].sessions);
        assert_eq!(seen.get("/work/one"), Some(&2));
    }
}
