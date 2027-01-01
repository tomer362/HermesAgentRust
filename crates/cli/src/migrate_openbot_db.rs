//! Read-only OpenBot desktop database reader (`openbot.db`, nightly-labs/openbot).
//!
//! OpenBot is an Electron app; its agent workspaces live beside the database under `Agents/` and
//! its agents, memories and scheduled routines live in `openbot.db`. The importer opens the
//! database read-only (so OpenBot can stay open) and falls back to a scratch copy when a live
//! WAL/lock prevents a read-only connection; chats and provider accounts stay in OpenBot.
//!
//! The schema is discovered from `sqlite_master` / `PRAGMA table_info` with column-name aliases,
//! so older and newer OpenBot databases both map cleanly. Tests inject [`OpenBotStore`] to
//! exercise the importer without a SQLite file and also build real temporary databases.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};

/// Bound on rows read from any single OpenBot table so an oversized/corrupt database cannot
/// exhaust memory during planning.
pub(crate) const MAX_ROWS_PER_TABLE: usize = 10_000;

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct OpenBotAgent {
    pub id: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub instructions: Option<String>,
    pub memories: Vec<String>,
    pub user_facts: Vec<String>,
    pub mcp_servers: Map<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct OpenBotRoutine {
    pub name: String,
    pub prompt: String,
    pub schedule_value: Option<Value>,
    pub timezone: Option<String>,
    pub agent_id: Option<String>,
    pub agent_name: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct OpenBotDbState {
    pub agents: Vec<OpenBotAgent>,
    pub routines: Vec<OpenBotRoutine>,
    pub chat_count: usize,
    pub message_count: usize,
}

/// Injectable database seam: production reads SQLite, unit tests can supply a state directly.
pub(crate) trait OpenBotStore {
    fn load(&self, path: &Path) -> Result<OpenBotDbState>;
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SqliteOpenBotStore;

impl OpenBotStore for SqliteOpenBotStore {
    fn load(&self, path: &Path) -> Result<OpenBotDbState> {
        load_openbot_db(path)
    }
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn open_connection(path: &Path) -> Result<(Connection, Option<tempfile::TempDir>)> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if let Ok(connection) = Connection::open_with_flags(path, flags) {
        let _ = connection.busy_timeout(Duration::from_millis(0));
        if connection
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |row| {
                row.get::<_, i64>(0)
            })
            .is_ok()
        {
            return Ok((connection, None));
        }
    }
    // A locked/WAL database (or one opened with unusual permissions): copy the main file and
    // sidecars to a private scratch directory and read that, deleting it when the caller drops it.
    let scratch = tempfile::tempdir().context("create OpenBot scratch directory")?;
    let copy = scratch.path().join("openbot.db");
    fs::copy(path, &copy).with_context(|| format!("copy OpenBot database {}", path.display()))?;
    for suffix in ["-wal", "-shm"] {
        let source = sidecar(path, suffix);
        if source.is_file() {
            let _ = fs::copy(&source, sidecar(&copy, suffix));
        }
    }
    let connection = Connection::open(&copy)
        .with_context(|| format!("open scratch copy of {}", path.display()))?;
    let _ = connection.busy_timeout(Duration::from_millis(0));
    Ok((connection, Some(scratch)))
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn table_names(connection: &Connection) -> Result<Vec<String>> {
    let mut statement = connection.prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut names = Vec::new();
    for row in rows {
        names.push(row?);
    }
    Ok(names)
}

fn count_rows(connection: &Connection, table: &str) -> Result<usize> {
    let sql = format!("SELECT COUNT(*) FROM {}", quote_ident(table));
    let count: i64 = connection.query_row(&sql, [], |row| row.get(0))?;
    Ok(usize::try_from(count).unwrap_or(0))
}

fn read_rows(connection: &Connection, table: &str) -> Result<Vec<BTreeMap<String, Value>>> {
    let sql = format!(
        "SELECT * FROM {} LIMIT {}",
        quote_ident(table),
        MAX_ROWS_PER_TABLE
    );
    let mut statement = connection.prepare(&sql)?;
    let columns: Vec<String> = statement
        .column_names()
        .into_iter()
        .map(|name| name.to_ascii_lowercase())
        .collect();
    let mapped = statement.query_map([], |row| {
        let mut values = BTreeMap::new();
        for (index, column) in columns.iter().enumerate() {
            let value = match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(number) => Value::from(number),
                ValueRef::Real(number) => {
                    serde_json::Number::from_f64(number).map_or(Value::Null, Value::Number)
                }
                ValueRef::Text(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
                ValueRef::Blob(_) => Value::Null,
            };
            values.insert(column.clone(), value);
        }
        Ok(values)
    })?;
    let mut rows = Vec::new();
    for row in mapped {
        rows.push(row?);
    }
    Ok(rows)
}

fn row_value<'a>(row: &'a BTreeMap<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| {
        row.get(*key)
            .filter(|value| !value.is_null() && *value != &Value::String(String::new()))
    })
}

fn row_text(row: &BTreeMap<String, Value>, keys: &[&str]) -> Option<String> {
    row_value(row, keys).and_then(|value| match value {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    })
}

fn row_i64(row: &BTreeMap<String, Value>, keys: &[&str]) -> Option<i64> {
    row_value(row, keys).and_then(|value| match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    })
}

fn value_items(value: &Value) -> Vec<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Vec::new()
            } else if trimmed.starts_with('[') || trimmed.starts_with('{') {
                serde_json::from_str::<Value>(trimmed)
                    .map(|parsed| value_items(&parsed))
                    .unwrap_or_else(|_| vec![trimmed.to_owned()])
            } else {
                vec![trimmed.to_owned()]
            }
        }
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
                Value::Object(map) => map
                    .get("content")
                    .or_else(|| map.get("text"))
                    .or_else(|| map.get("memory"))
                    .or_else(|| map.get("value"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned),
                _ => None,
            })
            .collect(),
        Value::Object(map) => value_items(
            map.get("memories")
                .or_else(|| map.get("items"))
                .or_else(|| map.get("entries"))
                .unwrap_or(&Value::Null),
        ),
        _ => Vec::new(),
    }
}

fn row_string_list(row: &BTreeMap<String, Value>, keys: &[&str]) -> Vec<String> {
    row_value(row, keys).map(value_items).unwrap_or_default()
}

fn nested_mcp_servers(map: &Map<String, Value>) -> Option<Map<String, Value>> {
    for (key, value) in map {
        if matches!(
            key.to_ascii_lowercase().as_str(),
            "mcpservers" | "mcp_servers"
        ) && let Value::Object(servers) = value
        {
            return Some(servers.clone());
        }
    }
    None
}

fn mcp_map_from_value(value: &Value) -> Map<String, Value> {
    match value {
        Value::String(text) => serde_json::from_str::<Value>(text.trim())
            .map(|parsed| mcp_map_from_value(&parsed))
            .unwrap_or_default(),
        Value::Object(map) => nested_mcp_servers(map).unwrap_or_else(|| map.clone()),
        _ => Map::new(),
    }
}

fn row_mcp_servers(row: &BTreeMap<String, Value>) -> Map<String, Value> {
    for key in ["mcp_servers", "mcpservers", "mcp"] {
        if let Some(value) = row_value(row, &[key]) {
            let map = mcp_map_from_value(value);
            if !map.is_empty() {
                return map;
            }
        }
    }
    for key in ["config", "settings", "metadata"] {
        if let Some(value) = row_value(row, &[key])
            && let Some(parsed) = value
                .as_str()
                .and_then(|text| serde_json::from_str::<Value>(text.trim()).ok())
            && let Value::Object(outer) = parsed
            && let Some(servers) = nested_mcp_servers(&outer)
        {
            return servers;
        }
    }
    Map::new()
}

fn row_schedule_value(row: &BTreeMap<String, Value>) -> Option<Value> {
    for key in [
        "schedule",
        "schedule_json",
        "schedule_expression",
        "cron_schedule",
        "when",
    ] {
        if let Some(value) = row_value(row, &[key]) {
            match value {
                Value::String(text) => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if (trimmed.starts_with('{') || trimmed.starts_with('['))
                        && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
                    {
                        return Some(parsed);
                    }
                    return Some(Value::String(trimmed.to_owned()));
                }
                Value::Number(number) => return Some(Value::String(number.to_string())),
                _ => {}
            }
        }
    }
    let mut map = Map::new();
    for key in [
        "cron",
        "expr",
        "expression",
        "cron_expression",
        "rrule",
        "recurrence",
    ] {
        if let Some(text) = row_text(row, &[key]) {
            let target = if matches!(key, "rrule" | "recurrence") {
                "cron"
            } else {
                key
            };
            map.entry(target.to_owned()).or_insert(Value::String(text));
        }
    }
    if let Some(text) = row_text(row, &["interval"]) {
        map.entry("interval".to_owned())
            .or_insert(Value::String(text));
    }
    if let Some(minutes) = row_i64(row, &["interval_minutes"])
        && minutes > 0
    {
        map.entry("interval_minutes".to_owned())
            .or_insert_with(|| json!(minutes));
    }
    if let Some(text) = row_text(row, &["every"]) {
        map.entry("every".to_owned()).or_insert(Value::String(text));
    }
    (!map.is_empty()).then_some(Value::Object(map))
}

fn find_table<'a>(tables: &'a [String], candidates: &[&str]) -> Option<&'a String> {
    for candidate in candidates {
        if let Some(table) = tables
            .iter()
            .find(|table| table.to_ascii_lowercase() == *candidate)
        {
            return Some(table);
        }
    }
    None
}

fn read_agents(connection: &Connection, tables: &[String]) -> Result<Vec<OpenBotAgent>> {
    let Some(table) = find_table(tables, &["agents", "agent", "bot_agents", "openbot_agents"])
    else {
        return Ok(Vec::new());
    };
    let mut agents = Vec::new();
    for row in read_rows(connection, table)? {
        let id = row_text(&row, &["id", "agent_id", "uuid"]);
        let name = row_text(&row, &["name", "title", "display_name"]);
        let description = row_text(&row, &["description", "role", "summary", "persona"]);
        let instructions = row_text(&row, &["instructions", "system_prompt", "prompt"]);
        let memories = row_string_list(&row, &["memories", "memory"]);
        let user_facts = row_string_list(&row, &["user_facts", "user_profile", "facts", "user"]);
        let mcp_servers = row_mcp_servers(&row);
        if id.is_none()
            && name.is_none()
            && description.is_none()
            && instructions.is_none()
            && memories.is_empty()
            && user_facts.is_empty()
            && mcp_servers.is_empty()
        {
            continue;
        }
        agents.push(OpenBotAgent {
            id,
            name,
            description,
            instructions,
            memories,
            user_facts,
            mcp_servers,
        });
    }
    Ok(agents)
}

fn attach_agent_items(
    agents: &mut Vec<OpenBotAgent>,
    agent_id: Option<&str>,
    agent_name: Option<&str>,
    items: Vec<String>,
    user_items: bool,
) {
    if items.is_empty() {
        return;
    }
    let matching = agents.iter().position(|agent| {
        agent_id
            .zip(agent.id.as_deref())
            .is_some_and(|(wanted, actual)| wanted.eq_ignore_ascii_case(actual))
            || agent_name
                .zip(agent.name.as_deref())
                .is_some_and(|(wanted, actual)| wanted.eq_ignore_ascii_case(actual))
    });
    let single = agents.len() == 1;
    let target = match matching {
        Some(index) => &mut agents[index],
        None if single => &mut agents[0],
        None => {
            let id = agent_id.map(str::to_owned);
            let name = agent_name
                .map(str::to_owned)
                .or_else(|| id.clone())
                .unwrap_or_else(|| "openbot".to_owned());
            agents.push(OpenBotAgent {
                id,
                name: Some(name),
                ..OpenBotAgent::default()
            });
            agents.last_mut().expect("just pushed agent")
        }
    };
    if user_items {
        target.user_facts.extend(items);
    } else {
        target.memories.extend(items);
    }
}

fn read_agent_memories(
    connection: &Connection,
    tables: &[String],
    agents: &mut Vec<OpenBotAgent>,
) -> Result<()> {
    let Some(table) = find_table(
        tables,
        &["memories", "agent_memories", "agent_memory", "memory"],
    ) else {
        return Ok(());
    };
    for row in read_rows(connection, table)? {
        let items = row_string_list(
            &row,
            &["content", "text", "memory", "value", "description", "body"],
        );
        if items.is_empty() {
            continue;
        }
        let agent_id = row_text(&row, &["agent_id", "agent", "bot_id"]);
        let agent_name = row_text(&row, &["agent_name", "bot_name"]);
        let kind = row_text(&row, &["kind", "category", "type", "scope"])
            .unwrap_or_default()
            .to_ascii_lowercase();
        let user_items = kind.contains("user") && kind.contains("fact")
            || matches!(kind.as_str(), "user" | "user_profile" | "profile");
        attach_agent_items(
            agents,
            agent_id.as_deref(),
            agent_name.as_deref(),
            items,
            user_items,
        );
    }
    Ok(())
}

fn read_routines(connection: &Connection, tables: &[String]) -> Result<Vec<OpenBotRoutine>> {
    let Some(table) = find_table(
        tables,
        &[
            "routines",
            "routine",
            "scheduled_routines",
            "schedules",
            "schedule",
            "cron_jobs",
            "automations",
        ],
    ) else {
        return Ok(Vec::new());
    };
    let mut routines = Vec::new();
    for (index, row) in read_rows(connection, table)?.into_iter().enumerate() {
        let name = row_text(&row, &["name", "title", "id"])
            .unwrap_or_else(|| format!("OpenBot routine {}", index + 1));
        let prompt = row_text(
            &row,
            &[
                "prompt",
                "instruction",
                "instructions",
                "task",
                "message",
                "description",
                "content",
                "body",
            ],
        )
        .unwrap_or_else(|| name.clone());
        let timezone = row_text(&row, &["timezone", "time_zone", "tz"]);
        let agent_id = row_text(&row, &["agent_id", "agent", "bot_id"]);
        let agent_name = row_text(&row, &["agent_name", "bot_name"]);
        let schedule_value = row_schedule_value(&row);
        routines.push(OpenBotRoutine {
            name,
            prompt,
            schedule_value,
            timezone,
            agent_id,
            agent_name,
        });
    }
    Ok(routines)
}

fn load_openbot_db(path: &Path) -> Result<OpenBotDbState> {
    let (connection, _scratch) = open_connection(path)
        .with_context(|| format!("open OpenBot database {}", path.display()))?;
    let tables = table_names(&connection)
        .with_context(|| format!("inspect OpenBot database {}", path.display()))?;
    let mut agents = read_agents(&connection, &tables)?;
    read_agent_memories(&connection, &tables, &mut agents)?;
    let routines = read_routines(&connection, &tables)?;
    let chat_count = match find_table(
        &tables,
        &["chats", "chat", "conversations", "chat_threads", "threads"],
    ) {
        Some(table) => count_rows(&connection, table).unwrap_or(0),
        None => 0,
    };
    let message_count = match find_table(
        &tables,
        &["messages", "chat_messages", "message", "chat_events"],
    ) {
        Some(table) => count_rows(&connection, table).unwrap_or(0),
        None => 0,
    };
    Ok(OpenBotDbState {
        agents,
        routines,
        chat_count,
        message_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_db(path: &Path) -> Connection {
        let connection = Connection::open(path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE agents (
                    id TEXT PRIMARY KEY,
                    name TEXT,
                    description TEXT,
                    instructions TEXT,
                    memories TEXT,
                    mcp_servers TEXT
                );
                CREATE TABLE routines (
                    id TEXT,
                    name TEXT,
                    prompt TEXT,
                    schedule TEXT,
                    timezone TEXT,
                    agent_id TEXT
                );
                CREATE TABLE memories (
                    agent_id TEXT,
                    kind TEXT,
                    content TEXT
                );
                CREATE TABLE chats (id TEXT PRIMARY KEY, title TEXT);
                CREATE TABLE messages (id TEXT PRIMARY KEY, chat_id TEXT, body TEXT);
                INSERT INTO agents VALUES (
                    'a1', 'Scout', 'Scout description', 'Scout instructions',
                    '[\"remembers one\", \"remembers two\"]',
                    '{\"mcpServers\": {\"demo\": {\"command\": \"npx\"}}}'
                );
                INSERT INTO agents VALUES ('a2', 'Runner', NULL, NULL, NULL, NULL);
                INSERT INTO routines VALUES (
                    'r1', 'Daily digest', 'Summarize inbox',
                    '{\"cron\": \"0 9 * * *\"}', 'UTC', 'a1'
                );
                INSERT INTO memories VALUES ('a1', 'memory', 'from memory table');
                INSERT INTO memories VALUES ('a1', 'user_fact', 'likes tests');
                INSERT INTO chats VALUES ('c1', 'First chat');
                INSERT INTO messages VALUES ('m1', 'c1', 'hello');
                INSERT INTO messages VALUES ('m2', 'c1', 'world');",
            )
            .unwrap();
        connection
    }

    #[test]
    fn reads_agents_memories_routines_and_chat_counts() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("openbot.db");
        create_db(&path);
        let state = load_openbot_db(&path).unwrap();
        assert_eq!(state.agents.len(), 2);
        let scout = &state.agents[0];
        assert_eq!(scout.name.as_deref(), Some("Scout"));
        assert_eq!(scout.description.as_deref(), Some("Scout description"));
        assert_eq!(scout.instructions.as_deref(), Some("Scout instructions"));
        assert_eq!(
            scout.memories,
            vec!["remembers one", "remembers two", "from memory table"]
        );
        assert_eq!(scout.user_facts, vec!["likes tests"]);
        assert_eq!(scout.mcp_servers["demo"]["command"], json!("npx"));
        assert_eq!(state.routines.len(), 1);
        let routine = &state.routines[0];
        assert_eq!(routine.name, "Daily digest");
        assert_eq!(routine.prompt, "Summarize inbox");
        assert_eq!(routine.timezone.as_deref(), Some("UTC"));
        assert_eq!(routine.agent_id.as_deref(), Some("a1"));
        assert_eq!(routine.schedule_value, Some(json!({"cron": "0 9 * * *"})));
        assert_eq!(state.chat_count, 1);
        assert_eq!(state.message_count, 2);
    }

    #[test]
    fn opens_read_only_and_leaves_the_database_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("openbot.db");
        create_db(&path);
        drop(create_db_get_connection_guard(&path));
        let before = fs::read(&path).unwrap();
        let state = load_openbot_db(&path).unwrap();
        assert_eq!(state.agents.len(), 2);
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(!fs::metadata(&path).unwrap().permissions().readonly());
    }

    fn create_db_get_connection_guard(path: &Path) -> Connection {
        Connection::open(path).unwrap()
    }

    #[test]
    fn flat_schedule_columns_and_json_string_schedules_map() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("openbot.db");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE routines (
                    name TEXT, prompt TEXT, cron TEXT, timezone TEXT
                );
                CREATE TABLE schedules (
                    name TEXT, schedule_json TEXT
                );
                INSERT INTO routines VALUES ('Flat', 'Do it', '30 7 * * 1-5', 'America/New_York');",
            )
            .unwrap();
        drop(connection);
        let state = load_openbot_db(&path).unwrap();
        assert_eq!(state.routines.len(), 1);
        assert_eq!(
            state.routines[0].schedule_value,
            Some(json!({"cron": "30 7 * * 1-5"}))
        );
        assert_eq!(
            state.routines[0].timezone.as_deref(),
            Some("America/New_York")
        );
    }

    #[test]
    fn malformed_database_returns_an_error() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("openbot.db");
        fs::write(&path, b"not a sqlite database").unwrap();
        assert!(load_openbot_db(&path).is_err());
    }
}
