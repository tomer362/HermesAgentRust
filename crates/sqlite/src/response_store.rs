//! SQLite-backed Responses API state store.
//!
//! Mirrors the core of the pinned `gateway/platforms/api_server_response_store.py`:
//! a bounded LRU of response bodies (`responses`), named conversation pointers
//! (`conversations`), and compact idempotency identity tables (`response_keys`,
//! `response_admissions`, `response_output_order`). Response bodies and
//! conversation pointers are profile-scoped through the database path
//! (`<profile>/response_store.db`). Canonical admission settlement and the
//! state-database lookups upstream performs while settling are not ported here.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use hermes_runtime::AdapterError;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;

use crate::connect;

/// Upstream `MAX_STORED_RESPONSES`.
pub const MAX_STORED_RESPONSES: usize = 100;
/// Upstream `IDENTITY_RETENTION_FACTOR`.
pub const IDENTITY_RETENTION_FACTOR: usize = 10;

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn invalid(error: impl std::error::Error + Send + Sync + 'static) -> AdapterError {
    AdapterError::from(io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Profile-scoped Responses state store beside the session database.
#[derive(Clone, Debug)]
pub struct SqliteResponseStore {
    db_path: PathBuf,
    max_size: usize,
    max_identities: usize,
}

/// The schema has to match upstream's table names so a response store database can be
/// shared with (or migrated from) the Python gateway.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS responses (
    response_id TEXT PRIMARY KEY,
    data TEXT NOT NULL,
    accessed_at REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS conversations (
    name TEXT PRIMARY KEY,
    response_id TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS response_keys (
    request_key TEXT PRIMARY KEY,
    fingerprint TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    model_json TEXT,
    settled_at REAL,
    response_id TEXT
);
CREATE TABLE IF NOT EXISTS response_admissions (
    request_key TEXT PRIMARY KEY,
    admission_id TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS response_output_order (
    request_key TEXT NOT NULL,
    item_id TEXT NOT NULL,
    output_index INTEGER NOT NULL,
    PRIMARY KEY (request_key, item_id),
    UNIQUE (request_key, output_index)
);
CREATE INDEX IF NOT EXISTS response_keys_settled ON response_keys(settled_at);
CREATE INDEX IF NOT EXISTS response_keys_response ON response_keys(response_id);
";

fn ensure_columns(connection: &Connection) -> Result<(), AdapterError> {
    let mut statement = connection.prepare("PRAGMA table_info(response_keys)")?;
    let columns: HashSet<String> = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<_, _>>()?;
    for (column, ddl) in [
        ("model_json", "model_json TEXT"),
        ("settled_at", "settled_at REAL"),
        ("response_id", "response_id TEXT"),
    ] {
        if !columns.contains(column) {
            connection.execute(&format!("ALTER TABLE response_keys ADD COLUMN {ddl}"), [])?;
        }
    }
    Ok(())
}

impl SqliteResponseStore {
    /// Bind the store under `root` with upstream's default body and identity bounds.
    /// Nothing is created until the first write, matching the lazy profile stores.
    pub fn open(root: PathBuf) -> Result<Self, AdapterError> {
        Self::open_with_limits(root, MAX_STORED_RESPONSES, None)
    }

    /// Bind the store under `root` with explicit bounds (`max_identities` defaults to
    /// `IDENTITY_RETENTION_FACTOR * max_size`). An existing store is pruned to the
    /// supplied bounds immediately, as upstream's constructor does.
    pub fn open_with_limits(
        root: PathBuf,
        max_size: usize,
        max_identities: Option<usize>,
    ) -> Result<Self, AdapterError> {
        let root = root.canonicalize().unwrap_or(root);
        let store = Self {
            db_path: root.join("response_store.db"),
            max_size,
            max_identities: max_identities.unwrap_or(IDENTITY_RETENTION_FACTOR * max_size),
        };
        if store.db_path.exists() {
            let mut connection = store.open_connection()?;
            store.maintain(&mut connection)?;
        }
        Ok(store)
    }

    /// Path of the profile's `response_store.db`.
    pub fn db_path(&self) -> &std::path::Path {
        &self.db_path
    }

    fn open_connection(&self) -> Result<Connection, AdapterError> {
        if let Some(parent) = self.db_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let connection = connect(&self.db_path)?;
        connection.execute_batch(SCHEMA)?;
        ensure_columns(&connection)?;
        Ok(connection)
    }

    /// Open the store for a read without creating the database.
    fn existing_connection(&self) -> Result<Option<Connection>, AdapterError> {
        if !self.db_path.exists() {
            return Ok(None);
        }
        Ok(Some(self.open_connection()?))
    }

    /// Retrieve a stored response and refresh its LRU timestamp. Corrupt JSON is
    /// evicted and reported as absent, as upstream's `get` does.
    pub fn get(&self, response_id: &str) -> Result<Option<Value>, AdapterError> {
        let Some(connection) = self.existing_connection()? else {
            return Ok(None);
        };
        let row: Option<String> = connection
            .query_row(
                "SELECT data FROM responses WHERE response_id = ?1",
                [response_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(data) = row else {
            return Ok(None);
        };
        connection.execute(
            "UPDATE responses SET accessed_at = ?2 WHERE response_id = ?1",
            params![response_id, now()],
        )?;
        match serde_json::from_str::<Value>(&data) {
            Ok(value) => Ok(Some(value)),
            Err(_) => {
                connection.execute(
                    "DELETE FROM responses WHERE response_id = ?1",
                    [response_id],
                )?;
                Ok(None)
            }
        }
    }

    /// Store a response body, evicting the least recently accessed bodies past the
    /// bound and settling an `idem:` replay record's identity.
    pub fn put(&self, response_id: &str, data: &Value) -> Result<(), AdapterError> {
        let mut connection = self.open_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let json = serde_json::to_string(data).map_err(invalid)?;
        let accessed = now();
        if response_id.starts_with("idem:") {
            transaction.execute(
                "INSERT OR IGNORE INTO responses(response_id, data, accessed_at) VALUES (?1, ?2, ?3)",
                params![response_id, json, accessed],
            )?;
            if data.get("response").is_some_and(|value| !value.is_null()) {
                let public_id = data
                    .get("response")
                    .and_then(|response| response.get("id"))
                    .and_then(Value::as_str);
                transaction.execute(
                    "UPDATE response_keys SET settled_at = ?2,
                        response_id = COALESCE(?3, response_id)
                     WHERE request_key = ?1 AND settled_at IS NULL",
                    params![response_id, accessed, public_id],
                )?;
            }
        } else {
            transaction.execute(
                "INSERT OR REPLACE INTO responses(response_id, data, accessed_at) VALUES (?1, ?2, ?3)",
                params![response_id, json, accessed],
            )?;
        }
        self.evict_and_commit(&transaction)?;
        transaction.commit()?;
        Ok(())
    }

    fn maintain(&self, connection: &mut Connection) -> Result<(), AdapterError> {
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.evict_and_commit(&transaction)?;
        transaction.commit()?;
        Ok(())
    }

    fn forget_identities(
        &self,
        connection: &Connection,
        keys: &[String],
    ) -> Result<usize, AdapterError> {
        let mut forgotten = 0;
        for key in keys {
            connection.execute(
                "DELETE FROM response_output_order WHERE request_key = ?1",
                [key],
            )?;
            connection.execute(
                "DELETE FROM response_admissions WHERE request_key = ?1",
                [key],
            )?;
            // The replay record is keyed by its request key (`idem:...`).
            connection.execute("DELETE FROM responses WHERE response_id = ?1", [key])?;
            forgotten +=
                connection.execute("DELETE FROM response_keys WHERE request_key = ?1", [key])?;
        }
        Ok(forgotten)
    }

    fn evict_and_commit(&self, connection: &Connection) -> Result<(), AdapterError> {
        let count: i64 =
            connection.query_row("SELECT COUNT(*) FROM responses", [], |row| row.get(0))?;
        let max = i64::try_from(self.max_size).unwrap_or(i64::MAX);
        if count > max {
            let excess = count - max;
            let evict_ids: Vec<String> = {
                let mut statement = connection.prepare(
                    "SELECT response_id FROM responses ORDER BY accessed_at ASC, rowid ASC LIMIT ?1",
                )?;
                let rows = statement.query_map([excess], |row| row.get(0))?;
                rows.collect::<Result<_, _>>()?
            };
            for id in &evict_ids {
                connection.execute("DELETE FROM conversations WHERE response_id = ?1", [id])?;
                connection.execute("DELETE FROM responses WHERE response_id = ?1", [id])?;
            }
        }
        let settled: i64 = connection.query_row(
            "SELECT COUNT(*) FROM response_keys WHERE settled_at IS NOT NULL",
            [],
            |row| row.get(0),
        )?;
        let max_identities = i64::try_from(self.max_identities).unwrap_or(i64::MAX);
        let excess = settled - max_identities;
        if excess > 0 {
            let keys: Vec<String> = {
                let mut statement = connection.prepare(
                    "SELECT request_key FROM response_keys WHERE settled_at IS NOT NULL
                     ORDER BY settled_at ASC, rowid ASC LIMIT ?1",
                )?;
                let rows = statement.query_map([excess], |row| row.get(0))?;
                rows.collect::<Result<_, _>>()?
            };
            self.forget_identities(connection, &keys)?;
            // A late observer may have allocated derivative rows for an already-retired key.
            connection.execute(
                "DELETE FROM response_output_order WHERE request_key NOT IN (SELECT request_key FROM response_keys)",
                [],
            )?;
            connection.execute(
                "DELETE FROM response_admissions WHERE request_key NOT IN (SELECT request_key FROM response_keys)",
                [],
            )?;
        }
        Ok(())
    }

    /// Remove a response, conversation mappings to it and its settled idempotency
    /// identity. Returns whether anything was found and deleted.
    pub fn delete(&self, response_id: &str) -> Result<bool, AdapterError> {
        let Some(mut connection) = self.existing_connection()? else {
            return Ok(false);
        };
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "DELETE FROM conversations WHERE response_id = ?1",
            [response_id],
        )?;
        let body_deleted = transaction.execute(
            "DELETE FROM responses WHERE response_id = ?1",
            [response_id],
        )?;
        let keys: Vec<String> = {
            let mut statement = transaction.prepare(
                "SELECT request_key FROM response_keys
                 WHERE settled_at IS NOT NULL AND response_id = ?1",
            )?;
            let rows = statement.query_map([response_id], |row| row.get(0))?;
            rows.collect::<Result<_, _>>()?
        };
        let forgotten = self.forget_identities(&transaction, &keys)?;
        transaction.commit()?;
        Ok(body_deleted > 0 || forgotten > 0)
    }

    /// Latest response id mapped to a conversation name.
    pub fn get_conversation(&self, name: &str) -> Result<Option<String>, AdapterError> {
        let Some(connection) = self.existing_connection()? else {
            return Ok(None);
        };
        Ok(connection
            .query_row(
                "SELECT response_id FROM conversations WHERE name = ?1",
                [name],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Point a conversation name at the latest response id.
    pub fn set_conversation(&self, name: &str, response_id: &str) -> Result<(), AdapterError> {
        let connection = self.open_connection()?;
        connection.execute(
            "INSERT OR REPLACE INTO conversations(name, response_id) VALUES (?1, ?2)",
            params![name, response_id],
        )?;
        Ok(())
    }

    /// Reserve an immutable request fingerprint before an admission runs.
    /// Returns false when the key already names a different fingerprint.
    pub fn bind_request_key(
        &self,
        key: &str,
        fingerprint: &str,
        model: Option<&Value>,
    ) -> Result<bool, AdapterError> {
        let connection = self.open_connection()?;
        let model_json = model.map(Value::to_string);
        connection.execute(
            "INSERT OR IGNORE INTO response_keys
                (request_key, fingerprint, created_at, model_json)
             VALUES (?1, ?2, ?3, ?4)",
            params![key, fingerprint, now_secs(), model_json],
        )?;
        let stored: String = connection.query_row(
            "SELECT fingerprint FROM response_keys WHERE request_key = ?1",
            [key],
            |row| row.get(0),
        )?;
        Ok(stored == fingerprint)
    }

    /// The accepted wire model label for a key, upgrading legacy rows on first use.
    pub fn request_model(&self, key: &str, fallback: Value) -> Result<Value, AdapterError> {
        let connection = self.open_connection()?;
        connection.execute(
            "UPDATE response_keys SET model_json = ?2
             WHERE request_key = ?1 AND model_json IS NULL",
            params![key, fallback.to_string()],
        )?;
        let stored: Option<String> = connection
            .query_row(
                "SELECT model_json FROM response_keys WHERE request_key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()?;
        match stored {
            Some(json) => serde_json::from_str(&json).map_err(invalid),
            None => Ok(fallback),
        }
    }

    /// Creation timestamp recorded for a request key.
    pub fn request_created_at(&self, key: &str) -> Result<Option<i64>, AdapterError> {
        let Some(connection) = self.existing_connection()? else {
            return Ok(None);
        };
        Ok(connection
            .query_row(
                "SELECT created_at FROM response_keys WHERE request_key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Whether a request key row exists and has settled (`Some(true)`), is still
    /// unsettled (`Some(false)`), or is absent (`None`).
    pub fn request_settled(&self, key: &str) -> Result<Option<bool>, AdapterError> {
        let Some(connection) = self.existing_connection()? else {
            return Ok(None);
        };
        Ok(connection
            .query_row(
                "SELECT CASE WHEN settled_at IS NULL THEN 0 ELSE 1 END
                 FROM response_keys WHERE request_key = ?1",
                [key],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .map(|value| value != 0))
    }

    /// True when the key is unbound or matches `fingerprint`.
    pub fn request_key_matches(&self, key: &str, fingerprint: &str) -> Result<bool, AdapterError> {
        let Some(connection) = self.existing_connection()? else {
            return Ok(true);
        };
        let stored: Option<String> = connection
            .query_row(
                "SELECT fingerprint FROM response_keys WHERE request_key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(stored.as_deref().is_none_or(|stored| stored == fingerprint))
    }

    /// Allocate (or read back) the stable output index of one item in a keyed stream.
    pub fn output_index(&self, key: &str, item_id: &str) -> Result<i64, AdapterError> {
        let mut connection = self.open_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT OR IGNORE INTO response_output_order(request_key, item_id, output_index)
             SELECT ?1, ?2, COALESCE(MAX(output_index) + 1, 0)
             FROM response_output_order WHERE request_key = ?1",
            params![key, item_id],
        )?;
        let index: i64 = transaction.query_row(
            "SELECT output_index FROM response_output_order WHERE request_key = ?1 AND item_id = ?2",
            params![key, item_id],
            |row| row.get(0),
        )?;
        transaction.commit()?;
        Ok(index)
    }

    /// Sort output items by their stable keyed output positions.
    pub fn order_output(&self, key: &str, items: Vec<Value>) -> Result<Vec<Value>, AdapterError> {
        let mut indexed = Vec::with_capacity(items.len());
        for item in items {
            let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
            indexed.push((self.output_index(key, item_id)?, item));
        }
        indexed.sort_by_key(|(index, _)| *index);
        Ok(indexed.into_iter().map(|(_, item)| item).collect())
    }

    /// The admission id bound to a request key.
    pub fn request_admission(&self, key: &str) -> Result<Option<String>, AdapterError> {
        let Some(connection) = self.existing_connection()? else {
            return Ok(None);
        };
        Ok(connection
            .query_row(
                "SELECT admission_id FROM response_admissions WHERE request_key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Bind a request key to one admission id. Returns false when a different
    /// admission is already bound.
    pub fn bind_request_admission(
        &self,
        key: &str,
        admission_id: &str,
    ) -> Result<bool, AdapterError> {
        let connection = self.open_connection()?;
        connection.execute(
            "INSERT OR IGNORE INTO response_admissions(request_key, admission_id) VALUES (?1, ?2)",
            params![key, admission_id],
        )?;
        Ok(self.request_admission(key)?.as_deref() == Some(admission_id))
    }

    /// Drop a request key that never reached an admission.
    pub fn forget_unadmitted_request(&self, key: &str) -> Result<(), AdapterError> {
        let connection = self.open_connection()?;
        connection.execute(
            "DELETE FROM response_keys WHERE request_key = ?1
             AND NOT EXISTS (SELECT 1 FROM response_admissions WHERE request_key = ?1)",
            [key],
        )?;
        Ok(())
    }

    /// Number of stored response bodies.
    pub fn len(&self) -> Result<usize, AdapterError> {
        let Some(connection) = self.existing_connection()? else {
            return Ok(0);
        };
        let count: i64 =
            connection.query_row("SELECT COUNT(*) FROM responses", [], |row| row.get(0))?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    /// Whether no response body is stored.
    pub fn is_empty(&self) -> Result<bool, AdapterError> {
        Ok(self.len()? == 0)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn store(root: &std::path::Path) -> SqliteResponseStore {
        SqliteResponseStore::open(root.to_path_buf()).unwrap()
    }

    #[test]
    fn bodies_evict_lru_and_drop_conversation_pointers() {
        let directory = tempfile::tempdir().unwrap();
        let store =
            SqliteResponseStore::open_with_limits(directory.path().to_path_buf(), 2, None).unwrap();
        store
            .put("resp_a", &json!({"response": {"id": "resp_a"}, "n": 1}))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        store
            .put("resp_b", &json!({"response": {"id": "resp_b"}, "n": 2}))
            .unwrap();
        store.set_conversation("chat", "resp_a").unwrap();
        // Touch resp_a so resp_b becomes the least recently used.
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert!(store.get("resp_a").unwrap().is_some());
        store
            .put("resp_c", &json!({"response": {"id": "resp_c"}, "n": 3}))
            .unwrap();
        assert!(store.get("resp_a").unwrap().is_some());
        assert!(store.get("resp_b").unwrap().is_none());
        assert!(store.get("resp_c").unwrap().is_some());
        assert_eq!(store.len().unwrap(), 2);

        store.set_conversation("kept", "resp_c").unwrap();
        store
            .put("resp_d", &json!({"response": {"id": "resp_d"}}))
            .unwrap();
        assert_eq!(
            store.get_conversation("kept").unwrap().as_deref(),
            Some("resp_c")
        );
        assert!(store.get("resp_a").unwrap().is_none());
        assert_eq!(store.get_conversation("chat").unwrap(), None);
    }

    #[test]
    fn corrupt_body_is_evicted_on_read() {
        let directory = tempfile::tempdir().unwrap();
        let store = store(directory.path());
        store
            .put("resp_bad", &json!({"response": {"id": "resp_bad"}}))
            .unwrap();
        let connection = Connection::open(store.db_path()).unwrap();
        connection
            .execute(
                "UPDATE responses SET data = '{bad' WHERE response_id = 'resp_bad'",
                [],
            )
            .unwrap();
        assert!(store.get("resp_bad").unwrap().is_none());
        assert!(store.get("resp_bad").unwrap().is_none());
        assert_eq!(store.len().unwrap(), 0);
    }

    #[test]
    fn delete_removes_body_conversations_and_settled_identity() {
        let directory = tempfile::tempdir().unwrap();
        let store = store(directory.path());
        let key = "idem:scope:key";
        assert!(
            store
                .bind_request_key(key, "fp", Some(&json!("m")))
                .unwrap()
        );
        store
            .put(
                key,
                &json!({"fingerprint": "fp", "response": {"id": "resp_one"}}),
            )
            .unwrap();
        store
            .put("resp_one", &json!({"response": {"id": "resp_one"}}))
            .unwrap();
        store.set_conversation("main", "resp_one").unwrap();
        assert!(!store.delete("missing").unwrap());
        assert!(store.delete("resp_one").unwrap());
        assert!(store.get("resp_one").unwrap().is_none());
        assert_eq!(store.get_conversation("main").unwrap(), None);
        assert!(store.get(key).unwrap().is_none());
        assert_eq!(store.request_created_at(key).unwrap(), None);
        assert!(!store.delete("resp_one").unwrap());
    }

    #[test]
    fn identity_bound_prunes_oldest_settled_and_holds_on_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let store =
            SqliteResponseStore::open_with_limits(directory.path().to_path_buf(), 10, Some(2))
                .unwrap();
        for index in 0..4 {
            let key = format!("idem:scope:k{index}");
            assert!(store.bind_request_key(&key, "fp", None).unwrap());
            store
                .put(
                    &key,
                    &json!({"fingerprint": "fp", "response": {"id": format!("resp_{index}")}}),
                )
                .unwrap();
        }
        assert!(store.get("idem:scope:k0").unwrap().is_none());
        assert!(store.get("idem:scope:k1").unwrap().is_none());
        assert!(store.get("idem:scope:k2").unwrap().is_some());
        assert!(store.get("idem:scope:k3").unwrap().is_some());

        let reopened =
            SqliteResponseStore::open_with_limits(directory.path().to_path_buf(), 10, Some(1))
                .unwrap();
        assert!(reopened.get("idem:scope:k2").unwrap().is_none());
        assert!(reopened.get("idem:scope:k3").unwrap().is_some());
    }

    #[test]
    fn request_keys_bind_match_model_order_and_admissions() {
        let directory = tempfile::tempdir().unwrap();
        let store = store(directory.path());
        let key = "idem:scope:request";
        assert!(store.request_key_matches(key, "a").unwrap());
        assert!(
            store
                .bind_request_key(key, "fp", Some(&json!("model-a")))
                .unwrap()
        );
        assert!(store.bind_request_key(key, "fp", None).unwrap());
        assert!(!store.bind_request_key(key, "other", None).unwrap());
        assert!(!store.request_key_matches(key, "other").unwrap());
        assert_eq!(
            store.request_model(key, json!("fallback")).unwrap(),
            json!("model-a")
        );
        assert!(store.request_created_at(key).unwrap().is_some());

        assert_eq!(store.output_index(key, "item_b").unwrap(), 0);
        assert_eq!(store.output_index(key, "item_a").unwrap(), 1);
        assert_eq!(store.output_index(key, "item_b").unwrap(), 0);
        let ordered = store
            .order_output(
                key,
                vec![
                    json!({"id": "item_a", "value": 2}),
                    json!({"id": "item_b", "value": 1}),
                ],
            )
            .unwrap();
        assert_eq!(ordered[0]["id"], "item_b");
        assert_eq!(ordered[1]["id"], "item_a");

        assert!(store.bind_request_admission(key, "adm_1").unwrap());
        assert!(store.bind_request_admission(key, "adm_1").unwrap());
        assert!(!store.bind_request_admission(key, "adm_2").unwrap());
        assert_eq!(
            store.request_admission(key).unwrap().as_deref(),
            Some("adm_1")
        );

        let unadmitted = "idem:scope:unadmitted";
        assert!(store.bind_request_key(unadmitted, "fp", None).unwrap());
        store.forget_unadmitted_request(unadmitted).unwrap();
        assert_eq!(store.request_created_at(unadmitted).unwrap(), None);
        store.forget_unadmitted_request(key).unwrap();
        assert!(store.request_created_at(key).unwrap().is_some());
    }
}
