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
