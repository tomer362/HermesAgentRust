//! Journey learning graph, node mutations and terminal timeline rendering.
//!
//! Shared by the dashboard `/api/learning/*` routes and the RPC `learning.*` methods. Mirrors
//! upstream `agent/learning_graph.py`, `agent/learning_mutations.py` and
//! `agent/learning_graph_render.py` at pinned `403e2102` in a bounded, stdlib-only form: profile
//! skills carry learning signal from skill usage, memory cards come from `MEMORY.md` / `USER.md`
//! through the memory store's own parser, and node edits/deletes go through the same locked
//! memory store and skill archive/edit paths.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{Map, Value, json};

use crate::memory_tool::{ENTRY_DELIMITER, MemoryStore};
use crate::skill_manage::SkillManage;
use crate::skill_usage;

const EXCLUDED_SKILL_DIRS: [&str; 10] = [
    ".git",
    ".hub",
    ".archive",
    ".locks",
    ".curator_backups",
    ".venv",
    "venv",
    "node_modules",
    "__pycache__",
    "site-packages",
];

const LEAD_IN: f64 = 0.06;
const AGE_OLD_INK: f64 = 0.42;
const AGE_MID_INK: f64 = 0.74;
const AGE_NEW_INK: f64 = 0.95;
const AGE_MID: f64 = 0.52;
const STYLE_BG: &str = "bg";
const STYLE_SKILL: &str = "skill";
const STYLE_MEMORY: &str = "memory";
const STYLE_LABEL: &str = "label";
const STYLE_DIM: &str = "dim";
const SKILL_GLYPH: &str = "●";
const MEMORY_GLYPH: &str = "◆";
const LABEL_KEYS: [&str; 12] = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "a", "b", "c"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LearningNodeError {
    NotFound(String),
    BadRequest(String),
}

impl std::fmt::Display for LearningNodeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(message) | Self::BadRequest(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for LearningNodeError {}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        text.chars().take(max).collect()
    }
}

fn memory_entries(path: &Path) -> Vec<String> {
    let Ok(raw) = std::fs::read(path) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&raw);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    text.split(ENTRY_DELIMITER)
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

fn memory_fingerprint(entry: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(entry.trim().as_bytes());
    digest
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn memory_node_id(card: &Map<String, Value>, index: usize) -> String {
    let source = card
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("memory");
    let fingerprint = card
        .get("fingerprint")
        .and_then(Value::as_str)
        .unwrap_or_default();
    format!("memory:{source}:{index}:{fingerprint}")
}

struct MemoryCard {
    source: &'static str,
    timestamp: Option<i64>,
    title: String,
    body: String,
    fingerprint: String,
    node_id: String,
}

fn memory_cards(root: &Path) -> Vec<MemoryCard> {
    let base = root.join("memories");
    let mut cards = Vec::new();
    for (file, source) in [("MEMORY.md", "memory"), ("USER.md", "profile")] {
        let path = base.join(file);
        let file_ts = std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map(|elapsed| elapsed.as_secs() as i64);
        for chunk in memory_entries(&path) {
            let first = chunk
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .trim_start_matches(['#', ' '])
                .trim()
                .to_owned();
            let title = if first.chars().count() > 80 {
                format!("{}…", truncate_chars(&first, 80))
            } else {
                first
            };
            let fingerprint = memory_fingerprint(&chunk);
            let index = cards.len();
            let node_id = format!("memory:{source}:{index}:{fingerprint}");
            cards.push(MemoryCard {
                source,
                timestamp: file_ts.map(|ts| ts + index as i64),
                title,
                body: truncate_chars(&chunk, 1200),
                fingerprint,
                node_id,
            });
        }
    }
    cards
}

fn frontmatter_field(fm: &Map<String, Value>, key: &str) -> Option<Value> {
    if let Some(value) = fm.get(key).filter(|value| !value.is_null()) {
        return Some(value.clone());
    }
    fm.get("metadata")
        .and_then(Value::as_object)
        .and_then(|metadata| metadata.get("hermes"))
        .and_then(Value::as_object)
        .and_then(|hermes| hermes.get(key))
        .cloned()
}

fn related_skills(fm: &Map<String, Value>) -> Vec<String> {
    match frontmatter_field(fm, "related_skills") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect(),
        Some(Value::String(raw)) => raw
            .trim_matches(['[', ']'])
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_timestamp(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    if let Some(number) = value.as_i64() {
        return Some(number);
    }
    if let Some(number) = value.as_f64() {
        return Some(number as i64);
    }
    let text = value.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(number) = text.parse::<i64>() {
        return Some(number);
    }
    if let Ok(number) = text.parse::<f64>() {
        return Some(number as i64);
    }
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|parsed| parsed.timestamp())
}

fn usage_timestamp(record: &Map<String, Value>) -> Option<i64> {
    for key in [
        "last_activity_at",
        "last_used_at",
        "last_viewed_at",
        "last_patched_at",
        "created_at",
    ] {
        if let Some(ts) = parse_timestamp(record.get(key)) {
            return Some(ts);
        }
    }
    None
}

struct LearnedSkill {
    name: String,
    category: String,
    timestamp: Option<i64>,
    use_count: i64,
    state: String,
    created_by: Option<String>,
    pinned: bool,
    related: Vec<String>,
}

fn collect_profiled_skills(root: &Path) -> BTreeMap<String, LearnedSkill> {
    let skills_root = root.join("skills");
    let usage = skill_usage::load_usage(root);
    let mut nodes: BTreeMap<String, LearnedSkill> = BTreeMap::new();
    let mut stack = vec![(skills_root.clone(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 8 {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut items: Vec<_> = entries.flatten().collect();
        items.sort_by_key(|entry| entry.file_name());
        for entry in items {
            let name = entry.file_name().to_string_lossy().into_owned();
            if EXCLUDED_SKILL_DIRS.contains(&name.as_str()) || name.starts_with('.') {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if !kind.is_dir() || kind.is_symlink() {
                continue;
            }
            let path = entry.path();
            if path.join("SKILL.md").is_file() {
                let Ok(text) = std::fs::read_to_string(path.join("SKILL.md")) else {
                    continue;
                };
                let text = text.trim_start_matches('\u{feff}');
                let excerpt: String = text.chars().take(4000).collect();
                let fm = crate::skills_hub::sources::parse_frontmatter(&excerpt);
                let skill_name = fm
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        path.file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| name.clone())
                    });
                if skill_name.is_empty() || nodes.contains_key(&skill_name) {
                    continue;
                }
                let record = usage
                    .get(&skill_name)
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let created_by = record
                    .get("created_by")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let use_count = record
                    .get("use_count")
                    .and_then(Value::as_i64)
                    .or_else(|| {
                        record
                            .get("use_count")
                            .and_then(Value::as_str)
                            .and_then(|value| value.trim().parse::<i64>().ok())
                    })
                    .unwrap_or(0);
                let learning_signal =
                    matches!(created_by.as_deref(), Some("agent" | "learn")) || use_count > 0;
                if !learning_signal {
                    continue;
                }
                let relative = path.strip_prefix(&skills_root).ok();
                let category = frontmatter_field(&fm, "category")
                    .and_then(|value| {
                        value
                            .as_str()
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                            .map(str::to_owned)
                    })
                    .or_else(|| {
                        relative.and_then(|relative| {
                            let parts: Vec<String> = relative
                                .components()
                                .filter_map(|component| match component {
                                    std::path::Component::Normal(part) => {
                                        Some(part.to_string_lossy().into_owned())
                                    }
                                    _ => None,
                                })
                                .collect();
                            (parts.len() >= 2).then(|| parts[0].clone())
                        })
                    })
                    .unwrap_or_else(|| "general".to_owned());
                let file_ts = entry
                    .metadata()
                    .ok()
                    .and_then(|metadata| metadata.modified().ok())
                    .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                    .map(|elapsed| elapsed.as_secs() as i64);
                let state = record
                    .get("state")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("active")
                    .to_owned();
                let pinned = record
                    .get("pinned")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                nodes.insert(
                    skill_name.clone(),
                    LearnedSkill {
                        name: skill_name,
                        category,
                        timestamp: usage_timestamp(&record).or(file_ts),
                        use_count,
                        state,
                        created_by,
                        pinned,
                        related: related_skills(&fm),
                    },
                );
                continue;
            }
            if depth < 8 {
                stack.push((path, depth + 1));
            }
        }
    }
    nodes
}

fn tokenize(text: &str) -> BTreeSet<String> {
    text.split(|ch: char| !(ch.is_ascii_alphanumeric()))
        .filter(|token| token.len() >= 3)
        .map(|token| token.to_ascii_lowercase())
        .collect()
}

/// Build the journey learning graph payload from one profile root.
pub fn build_graph(root: &Path) -> Value {
    let learned = collect_profiled_skills(root);
    let cards = memory_cards(root);
    let mut edge_set: BTreeSet<(String, String)> = BTreeSet::new();
    let linked_names: BTreeSet<String> = learned.keys().cloned().collect();
    let mut edges: Vec<(String, String)> = Vec::new();
    for skill in learned.values() {
        for target in &skill.related {
            if target != &skill.name && linked_names.contains(target) {
                let pair = if skill.name <= *target {
                    (skill.name.clone(), target.clone())
                } else {
                    (target.clone(), skill.name.clone())
                };
                if edge_set.insert(pair.clone()) {
                    edges.push(pair);
                }
            }
        }
    }
    let mut graph_edges: Vec<Value> = edges
        .iter()
        .map(|(source, target)| json!({"source": source, "target": target}))
        .collect();
    let mut memory_skill_edges = 0usize;
    let skill_meta: Vec<(String, BTreeSet<String>, String)> = learned
        .values()
        .map(|skill| {
            (
                skill.name.clone(),
                tokenize(&skill.name),
                skill.name.to_ascii_lowercase(),
            )
        })
        .collect();
    for card in &cards {
        let text = format!("{}\n{}", card.title, card.body).to_ascii_lowercase();
        let text_tokens = tokenize(&text);
        let mut scored: Vec<(usize, String)> = skill_meta
            .iter()
            .filter_map(|(name, tokens, lower)| {
                let score = usize::from(text.contains(lower.as_str())) * 6
                    + tokens.intersection(&text_tokens).count();
                (score > 0).then(|| (score, name.clone()))
            })
            .collect();
        scored.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
        for (_, name) in scored.into_iter().take(4) {
            graph_edges.push(json!({"source": card.node_id, "target": name}));
            memory_skill_edges += 1;
        }
    }
    let mut graph_nodes: Vec<Value> = learned
        .values()
        .map(|skill| {
            json!({
                "id": skill.name,
                "label": skill.name,
                "kind": "skill",
                "timestamp": skill.timestamp,
                "category": skill.category,
                "useCount": skill.use_count,
                "state": skill.state,
                "createdBy": skill.created_by,
                "pinned": skill.pinned,
            })
        })
        .collect();
    for card in &cards {
        graph_nodes.push(json!({
            "id": card.node_id,
            "label": card.title,
            "kind": "memory",
            "memorySource": card.source,
            "timestamp": card.timestamp,
            "category": "memory",
            "useCount": 0,
            "state": "active",
            "createdBy": "memory",
            "pinned": false,
        }));
    }
    let mut clusters: BTreeMap<String, usize> = BTreeMap::new();
    for skill in learned.values() {
        *clusters.entry(skill.category.clone()).or_default() += 1;
    }
    if !cards.is_empty() {
        clusters.insert("memory".to_owned(), cards.len());
    }
    let mut cluster_rows: Vec<Value> = clusters
        .into_iter()
        .map(|(category, count)| json!({"category": category, "count": count}))
        .collect();
    cluster_rows.sort_by(|left, right| {
        right["count"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&left["count"].as_u64().unwrap_or(0))
    });
    let node_count = learned.len().max(1);
    let linked_nodes: BTreeSet<&str> = edges
        .iter()
        .flat_map(|(left, right)| [left.as_str(), right.as_str()])
        .collect();
    let category_count = learned
        .values()
        .map(|skill| skill.category.as_str())
        .collect::<BTreeSet<_>>()
        .len();
    let related_edges = edges.len();
    let isolated_pct = ((node_count - linked_nodes.len().min(node_count)) as f64 * 1000.0
        / node_count as f64)
        .round()
        / 10.0;
    let mut top_categories: Vec<(String, usize)> = learned
        .values()
        .fold(BTreeMap::new(), |mut counts, skill| {
            *counts.entry(skill.category.clone()).or_default() += 1;
            counts
        })
        .into_iter()
        .collect();
    top_categories.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    let memory_rows: Vec<Value> = cards
        .iter()
        .map(|card| {
            json!({
                "source": card.source,
                "timestamp": card.timestamp,
                "title": card.title,
                "body": card.body,
                "fingerprint": card.fingerprint,
            })
        })
        .collect();
    json!({
        "nodes": graph_nodes,
        "edges": graph_edges,
        "clusters": cluster_rows,
        "memory": memory_rows,
        "stats": {
            "nodes": learned.len(),
            "related_edges": related_edges,
            "edges_per_node": ((related_edges as f64 / node_count as f64) * 1000.0).round() / 1000.0,
            "linked_nodes": linked_nodes.len(),
            "isolated_pct": isolated_pct,
            "categories": category_count,
            "agent_created": learned.values().filter(|skill| skill.created_by.as_deref() == Some("agent")).count(),
            "used": learned.values().filter(|skill| skill.use_count > 0).count(),
            "top_categories": top_categories.into_iter().take(8).map(|(category, count)| json!([category, count])).collect::<Vec<_>>(),
            "memory_nodes": cards.len(),
            "memory_skill_edges": memory_skill_edges,
            "learned_skills": learned.len(),
        },
    })
}

fn parse_memory_node(node_id: &str) -> Result<(&'static str, &'static str, usize, String), String> {
    let parts: Vec<&str> = node_id.split(':').collect();
    if !matches!(parts.len(), 3 | 4) || parts[0] != "memory" {
        return Err(format!("bad memory node id: {node_id:?}"));
    }
    let (source, filename) = match parts[1] {
        "memory" => ("memory", "MEMORY.md"),
        "profile" => ("profile", "USER.md"),
        _ => return Err(format!("bad memory node id: {node_id:?}")),
    };
    let index: usize = parts[2]
        .parse()
        .map_err(|_| format!("bad memory node id: {node_id:?}"))?;
    let fingerprint = parts.get(3).copied().unwrap_or("").to_owned();
    if fingerprint.len() > 64 {
        return Err(format!("bad memory node id: {node_id:?}"));
    }
    Ok((source, filename, index, fingerprint))
}

fn locate_memory_node(
    root: &Path,
    node_id: &str,
) -> Result<(PathBuf, String, String, Vec<String>, usize), String> {
    let (source, filename, gidx, fingerprint) = parse_memory_node(node_id)?;
    let path = root.join("memories").join(filename);
    if !path.exists() {
        return Err(format!("{filename} not found"));
    }
    let chunks = memory_entries(&path);
    let local = if !fingerprint.is_empty() {
        chunks
            .iter()
            .position(|chunk| memory_fingerprint(chunk) == fingerprint)
            .ok_or_else(|| "memory node id is stale — refresh the graph".to_owned())?
    } else {
        let cards = memory_cards(root);
        let Some(card) = cards.get(gidx) else {
            return Err(format!("memory index {gidx} out of range"));
        };
        if card.source != source {
            return Err("memory node id is stale — refresh the graph".to_owned());
        }
        let memory_count = cards.iter().filter(|card| card.source == "memory").count();
        let local = if source == "memory" {
            gidx
        } else {
            gidx.saturating_sub(memory_count)
        };
        if local >= chunks.len() {
            return Err("memory node id is stale — refresh the graph".to_owned());
        }
        local
    };
    let text = chunks[local].trim().to_owned();
    Ok((path, source.to_owned(), text, chunks, local))
}

fn memory_target(source: &str) -> &'static str {
    if source == "profile" {
        "user"
    } else {
        "memory"
    }
}

/// Current content for an edit prefill (`learning.detail`).
pub fn node_detail(root: &Path, node_id: &str) -> Result<Value, LearningNodeError> {
    if node_id.starts_with("memory:") {
        let (_path, _source, text, _chunks, _local) =
            locate_memory_node(root, node_id).map_err(LearningNodeError::NotFound)?;
        let label = text
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .chars()
            .take(80)
            .collect::<String>();
        return Ok(json!({
            "ok": true,
            "kind": "memory",
            "id": node_id,
            "label": label,
            "content": text,
        }));
    }
    match crate::skills_list::dashboard_skill_content(root, node_id)
        .map_err(|error| LearningNodeError::NotFound(format!("{error:#}")))?
    {
        Some(content) => Ok(json!({
            "ok": true,
            "kind": "skill",
            "id": node_id,
            "label": node_id,
            "content": content.content,
        })),
        None => Err(LearningNodeError::NotFound(format!(
            "skill '{node_id}' not found"
        ))),
    }
}

/// Archive a skill or remove a memory chunk (`learning.delete`).
pub fn delete_node(root: &Path, node_id: &str) -> Result<Value, LearningNodeError> {
    if node_id.starts_with("memory:") {
        let (_path, source, text, _chunks, _local) =
            locate_memory_node(root, node_id).map_err(LearningNodeError::BadRequest)?;
        let mut store = MemoryStore::load(root.join("memories"), Default::default());
        let payload = json!({
            "target": memory_target(&source),
            "action": "remove",
            "old_text": text,
        });
        let filename = if source == "profile" {
            "USER.md"
        } else {
            "MEMORY.md"
        };
        let message = format!("deleted memory from {filename}");
        match store.apply_pending(&payload) {
            Ok(()) => Ok(json!({"ok": true, "message": message})),
            Err(error) => Ok(json!({"ok": false, "message": error})),
        }
    } else {
        let record = skill_usage::get_record(root, node_id);
        if record.get("pinned").and_then(Value::as_bool) == Some(true) {
            return Ok(json!({
                "ok": false,
                "message": format!("'{node_id}' is pinned — unpin it first (hermes curator unpin {node_id})"),
            }));
        }
        let (ok, message) = skill_usage::archive_skill(root, node_id);
        Ok(json!({
            "ok": ok,
            "message": if ok {
                format!("archived '{node_id}' — restore with: hermes curator restore {node_id}")
            } else {
                message
            },
        }))
    }
}

/// Rewrite a node's content (`learning.edit`).
pub fn edit_node(root: &Path, node_id: &str, content: &str) -> Result<Value, LearningNodeError> {
    if node_id.starts_with("memory:") {
        parse_memory_node(node_id).map_err(LearningNodeError::BadRequest)?;
        let body = content.trim();
        if body.is_empty() {
            return Ok(json!({"ok": false, "message": "empty memory — use delete to remove it"}));
        }
        let (_path, source, text, _chunks, _local) =
            locate_memory_node(root, node_id).map_err(LearningNodeError::BadRequest)?;
        let mut store = MemoryStore::load(root.join("memories"), Default::default());
        let payload = json!({
            "target": memory_target(&source),
            "action": "patch",
            "old_text": text,
            "content": body,
        });
        let filename = if source == "profile" {
            "USER.md"
        } else {
            "MEMORY.md"
        };
        let message = format!("updated memory in {filename}");
        match store.apply_pending(&payload) {
            Ok(()) => Ok(json!({"ok": true, "message": message})),
            Err(error) => Ok(json!({"ok": false, "message": error})),
        }
    } else {
        let payload = json!({"action": "edit", "name": node_id, "content": content});
        let raw = SkillManage::apply_user(root, &payload);
        let parsed: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
        if parsed.get("success").and_then(Value::as_bool) == Some(true) {
            Ok(json!({"ok": true, "message": format!("updated '{node_id}'")}))
        } else {
            Ok(json!({
                "ok": false,
                "message": parsed
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("edit failed"),
            }))
        }
    }
}

// ── Timeline renderer (`agent/learning_graph_render.py`) ─────────────────────

fn clamp(value: f64, low: f64, high: f64) -> f64 {
    if value < low { low } else { value.min(high) }
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn smoothstep(p: f64) -> f64 {
    let p = clamp(p, 0.0, 1.0);
    p * p * (3.0 - 2.0 * p)
}

fn recency_ink(rec: f64) -> f64 {
    let t = clamp(rec, 0.0, 1.0);
    if t <= AGE_MID {
        lerp(AGE_OLD_INK, AGE_MID_INK, smoothstep(t / AGE_MID))
    } else {
        lerp(
            AGE_MID_INK,
            AGE_NEW_INK,
            smoothstep((t - AGE_MID) / (1.0 - AGE_MID)),
        )
    }
}

fn is_memory(node: &Value) -> bool {
    node.get("kind").and_then(Value::as_str) == Some("memory")
}

fn node_id_of(node: &Value) -> String {
    node.get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn node_raw_label(node: &Value) -> String {
    node.get("label")
        .or_else(|| node.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .unwrap_or("unknown")
        .to_owned()
}

fn node_ts(node: &Value) -> Option<f64> {
    match node.get("timestamp")? {
        Value::Null => None,
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn format_date(ts: Option<f64>) -> String {
    let Some(seconds) = ts.filter(|value| value.is_finite() && *value != 0.0) else {
        return "unknown".to_owned();
    };
    let Some(dt) = chrono::DateTime::<chrono::Utc>::from_timestamp(seconds.trunc() as i64, 0)
    else {
        return "unknown".to_owned();
    };
    format!("{} {}", dt.format("%-d"), dt.format("%b %Y"))
}

struct Recency {
    rec: BTreeMap<String, f64>,
    timed: bool,
    min_ts: Option<f64>,
    max_ts: Option<f64>,
}

fn compute_recency(nodes: &[Value]) -> Recency {
    let known: Vec<f64> = nodes.iter().filter_map(node_ts).collect();
    let min_ts = known.iter().copied().reduce(f64::min);
    let max_ts = known.iter().copied().reduce(f64::max);
    let timed = !known.is_empty() && max_ts.zip(min_ts).is_some_and(|(max, min)| max > min);
    let mut ordered: Vec<(f64, String)> = nodes
        .iter()
        .map(|node| (node_ts(node).unwrap_or(f64::INFINITY), node_id_of(node)))
        .collect();
    ordered.sort_by(|left, right| {
        left.0
            .total_cmp(&right.0)
            .then_with(|| left.1.cmp(&right.1))
    });
    let last = (ordered.len().saturating_sub(1)).max(1) as f64;
    let ord_ratio: BTreeMap<String, f64> = ordered
        .iter()
        .enumerate()
        .map(|(index, (_, id))| {
            (
                id.clone(),
                if ordered.len() > 1 {
                    index as f64 / last
                } else {
                    0.0
                },
            )
        })
        .collect();
    let rec = nodes
        .iter()
        .map(|node| {
            let id = node_id_of(node);
            let ts = node_ts(node);
            let ratio = if timed {
                match (ts, min_ts, max_ts) {
                    (Some(ts), Some(min), Some(max)) if max > min => (ts - min) / (max - min),
                    _ => ord_ratio.get(&id).copied().unwrap_or(0.0),
                }
            } else {
                ord_ratio.get(&id).copied().unwrap_or(0.0)
            };
            let value = LEAD_IN + (1.0 - LEAD_IN) * clamp(ratio, 0.0, 1.0);
            (id, value)
        })
        .collect();
    Recency {
        rec,
        timed,
        min_ts,
        max_ts,
    }
}

fn date_at(rec: &Recency, reveal: f64) -> Option<f64> {
    if !rec.timed {
        return None;
    }
    let lo = rec.min_ts?;
    let hi = rec.max_ts?;
    Some((lo + clamp(reveal, 0.0, 1.0) * (hi - lo)).round())
}

fn rgb_to_hex(rgb: (f64, f64, f64)) -> String {
    format!(
        "#{:02X}{:02X}{:02X}",
        clamp(rgb.0, 0.0, 255.0) as i64,
        clamp(rgb.1, 0.0, 255.0) as i64,
        clamp(rgb.2, 0.0, 255.0) as i64
    )
}

fn digits(value: f64) -> f64 {
    if value >= 0.0 {
        value.floor()
    } else {
        value.ceil()
    }
}

fn hsl_to_rgb(h: f64, s: f64, light: f64) -> (i64, i64, i64) {
    let hue = ((h % 360.0) + 360.0) % 360.0;
    let c = (1.0 - (2.0 * light - 1.0).abs()) * s;
    let x = c * (1.0 - ((hue / 60.0) % 2.0 - 1.0).abs());
    let m = light - c / 2.0;
    let sextant = (hue / 60.0).floor().clamp(0.0, 5.0) as usize;
    let (r, g, b) = match sextant {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (
        digits((r + m) * 255.0) as i64,
        digits((g + m) * 255.0) as i64,
        digits((b + m) * 255.0) as i64,
    )
}

fn node_score(node: &Value, rec: f64) -> f64 {
    if is_memory(node) {
        3.5 + rec
    } else {
        let uses = node.get("useCount").and_then(Value::as_f64).unwrap_or(0.0);
        rec * 2.0
            + uses.max(0.0).sqrt()
            + if node.get("pinned").and_then(Value::as_bool) == Some(true) {
                2.0
            } else {
                0.0
            }
    }
}

struct NodeCard {
    glyph: &'static str,
    label: String,
    meta: String,
    style: &'static str,
}

fn node_card(node: &Value) -> NodeCard {
    let memory = is_memory(node);
    let text = node_raw_label(node);
    let date = format_date(node_ts(node));
    let (glyph, meta, style) = if memory {
        let source = if node.get("memorySource").and_then(Value::as_str) == Some("profile") {
            "profile memory"
        } else {
            "memory"
        };
        (MEMORY_GLYPH, format!("{source} · {date}"), STYLE_MEMORY)
    } else {
        let category = node
            .get("category")
            .and_then(Value::as_str)
            .filter(|category| !category.is_empty())
            .unwrap_or("skill");
        let count = node.get("useCount").and_then(Value::as_i64).unwrap_or(0);
        let mut parts = vec![category.to_owned(), date];
        if count != 0 {
            parts.push(format!("x{count}"));
        }
        if node.get("pinned").and_then(Value::as_bool) == Some(true) {
            parts.push("pinned".to_owned());
        }
        (SKILL_GLYPH, parts.join(" · "), STYLE_SKILL)
    };
    let label = if text.chars().count() <= 26 {
        text
    } else {
        let mut truncated: String = text.chars().take(23).collect();
        truncated = truncated.trim_end().to_owned();
        truncated.push('…');
        truncated
    };
    NodeCard {
        glyph,
        label,
        meta,
        style,
    }
}

fn skill_category_counts<'a>(nodes: impl Iterator<Item = &'a Value>) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for node in nodes {
        if !is_memory(node) {
            let category = node
                .get("category")
                .and_then(Value::as_str)
                .filter(|category| !category.is_empty())
                .unwrap_or("skill")
                .to_owned();
            *counts.entry(category).or_insert(0) += 1;
        }
    }
    counts
}

fn category_counts(payload: &Value) -> Vec<(String, usize)> {
    let from_clusters: Vec<(String, usize)> = payload
        .get("clusters")
        .and_then(Value::as_array)
        .map(|clusters| {
            clusters
                .iter()
                .filter_map(|cluster| {
                    let category = cluster.get("category")?.as_str()?;
                    if category == "memory" {
                        return None;
                    }
                    let count = cluster.get("count")?.as_u64()? as usize;
                    Some((category.to_owned(), count))
                })
                .collect()
        })
        .unwrap_or_default();
    if !from_clusters.is_empty() {
        return from_clusters;
    }
    let nodes = payload
        .get("nodes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut counts: Vec<(String, usize)> =
        skill_category_counts(nodes.iter()).into_iter().collect();
    counts.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    counts
}

fn category_color_map(payload: &Value) -> BTreeMap<String, String> {
    category_counts(payload)
        .into_iter()
        .enumerate()
        .map(|(index, (category, _))| {
            let hue = (index as f64 * 137.508) % 360.0;
            (
                category,
                rgb_to_hex((
                    hsl_to_rgb(hue, 0.55, 0.62).0 as f64,
                    hsl_to_rgb(hue, 0.55, 0.62).1 as f64,
                    hsl_to_rgb(hue, 0.55, 0.62).2 as f64,
                )),
            )
        })
        .collect()
}

fn visible_count(reveal: f64, count: usize) -> usize {
    let value = clamp((reveal * count as f64).ceil(), 0.0, count as f64);
    value as usize
}

#[derive(Clone)]
struct ChartBucket {
    label: String,
    ts: f64,
    rec: f64,
    nodes: Vec<Value>,
}

impl ChartBucket {
    fn new(label: String, ts: f64) -> Self {
        Self {
            label,
            ts,
            rec: 1.0,
            nodes: Vec::new(),
        }
    }

    fn memories(&self) -> usize {
        self.nodes.iter().filter(|node| is_memory(node)).count()
    }

    fn skills(&self) -> usize {
        self.nodes.len() - self.memories()
    }

    fn total(&self) -> usize {
        self.nodes.len()
    }

    fn category(&self) -> Option<String> {
        let counts = skill_category_counts(self.nodes.iter());
        counts
            .into_iter()
            .max_by(|left, right| left.1.cmp(&right.1).then_with(|| right.0.cmp(&left.0)))
            .map(|(category, _)| category)
    }
}

fn period(ts: f64, granularity: &str) -> ((i64, i64, i64), String) {
    let Some(dt) = chrono::DateTime::<chrono::Utc>::from_timestamp(ts.trunc() as i64, 0) else {
        return ((0, 0, 0), "unknown".to_owned());
    };
    match granularity {
        "day" => (
            (
                dt.format("%Y").to_string().parse().unwrap_or(0),
                dt.format("%m").to_string().parse().unwrap_or(0),
                dt.format("%d").to_string().parse().unwrap_or(0),
            ),
            format!("{} {}", dt.format("%-d"), dt.format("%b")),
        ),
        "month" => (
            (
                dt.format("%Y").to_string().parse().unwrap_or(0),
                dt.format("%m").to_string().parse().unwrap_or(0),
                0,
            ),
            dt.format("%b %Y").to_string(),
        ),
        _ => (
            (dt.format("%Y").to_string().parse().unwrap_or(0), 0, 0),
            dt.format("%Y").to_string(),
        ),
    }
}

fn fill_even_bins(buckets: &mut [ChartBucket], nodes: &[Value], rec: &Recency) {
    let count = buckets.len();
    if count == 0 {
        return;
    }
    let mut ordered: Vec<Value> = nodes.to_vec();
    ordered.sort_by(|left, right| {
        rec.rec
            .get(&node_id_of(left))
            .copied()
            .unwrap_or(0.0)
            .total_cmp(&rec.rec.get(&node_id_of(right)).copied().unwrap_or(0.0))
    });
    for node in ordered {
        let ratio = rec.rec.get(&node_id_of(&node)).copied().unwrap_or(0.0);
        let index = clamp((ratio * count as f64).floor(), 0.0, (count - 1) as f64) as usize;
        buckets[index].nodes.push(node);
    }
}

fn build_chart_buckets(nodes: &[Value], rec: &Recency, max_rows: usize) -> Vec<ChartBucket> {
    if nodes.is_empty() {
        return Vec::new();
    }
    if !rec.timed {
        let mut buckets: Vec<ChartBucket> = (0..max_rows.min(nodes.len()))
            .map(|index| ChartBucket::new(format!("#{}", index + 1), index as f64))
            .collect();
        fill_even_bins(&mut buckets, nodes, rec);
        return buckets;
    }
    let mut chosen: Option<Vec<ChartBucket>> = None;
    for granularity in ["day", "month", "year"] {
        let mut groups: BTreeMap<(i64, i64, i64), ChartBucket> = BTreeMap::new();
        for node in nodes {
            if let Some(ts) = node_ts(node) {
                let (key, label) = period(ts, granularity);
                groups
                    .entry(key)
                    .or_insert_with(|| ChartBucket::new(label, ts))
                    .nodes
                    .push(node.clone());
            }
        }
        if groups.len() <= max_rows || (granularity == "day" && groups.len() <= 32) {
            chosen = Some(groups.into_values().collect());
            break;
        }
    }
    let min_ts = rec.min_ts;
    let max_ts = rec.max_ts;
    let mut chosen = match chosen {
        Some(buckets) => buckets,
        None => {
            let bins = max_rows.max(1);
            let mut buckets: Vec<ChartBucket> = (0..bins)
                .map(|index| {
                    let ts = match (min_ts, max_ts) {
                        (Some(min), Some(max)) if bins > 1 => {
                            min + (index as f64 / (bins - 1) as f64) * (max - min)
                        }
                        _ => index as f64,
                    };
                    ChartBucket::new(format_date(Some(ts)), ts)
                })
                .collect();
            fill_even_bins(&mut buckets, nodes, rec);
            buckets
        }
    };
    let span = match (min_ts, max_ts) {
        (Some(min), Some(max)) if max > min => max - min,
        _ => 0.0,
    };
    for bucket in &mut chosen {
        bucket.rec = if span > 0.0 {
            let min = min_ts.unwrap_or(0.0);
            LEAD_IN + (1.0 - LEAD_IN) * ((bucket.ts - min) / span)
        } else {
            1.0
        };
    }
    chosen
}

fn run(text: impl Into<String>, style: &str, alpha: f64) -> Value {
    json!([text.into(), style, alpha])
}

fn run_with_hex(text: impl Into<String>, style: &str, alpha: f64, hex: Option<&str>) -> Value {
    json!([text.into(), style, alpha, hex])
}

fn bucket_rows(buckets: &[ChartBucket], payload: &Value) -> Vec<Value> {
    let cmap = category_color_map(payload);
    let mut memory_lookup: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    if let Some(memory) = payload.get("memory").and_then(Value::as_array) {
        for (index, card) in memory.iter().filter_map(Value::as_object).enumerate() {
            memory_lookup.insert(memory_node_id(card, index), card.clone());
        }
    }
    let node_row = |node: &Value| -> Value {
        let card = node_card(node);
        let id = node_id_of(node);
        let body = memory_lookup
            .get(&id)
            .and_then(|card| card.get("body"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        json!({
            "id": id,
            "glyph": card.glyph,
            "label": card.label,
            "fullLabel": node_raw_label(node),
            "meta": card.meta,
            "body": body,
            "style": card.style,
        })
    };
    buckets
        .iter()
        .enumerate()
        .map(|(index, bucket)| {
            let category = bucket.category();
            let mut nodes: Vec<&Value> = bucket.nodes.iter().collect();
            nodes.sort_by(|left, right| {
                let left_ts = node_ts(left).filter(|ts| *ts != 0.0).unwrap_or(bucket.ts);
                let right_ts = node_ts(right).filter(|ts| *ts != 0.0).unwrap_or(bucket.ts);
                left_ts.total_cmp(&right_ts)
            });
            json!({
                "index": index,
                "label": bucket.label,
                "date": format_date(Some(bucket.ts)),
                "skills": bucket.skills(),
                "memories": bucket.memories(),
                "total": bucket.total(),
                "category": category,
                "color": category.as_ref().and_then(|category| cmap.get(category)),
                "nodes": nodes.into_iter().map(node_row).collect::<Vec<_>>(),
            })
        })
        .collect()
}

fn trajectory_row(buckets: &[ChartBucket], width: usize, reveal: f64) -> Vec<Value> {
    if buckets.is_empty() {
        return Vec::new();
    }
    let width = width.max(1);
    let total = buckets.iter().map(ChartBucket::total).sum::<usize>().max(1);
    let mut cells = vec![" "; width];
    let mut acc = 0usize;
    let mut last = 0usize;
    for bucket in &buckets[..visible_count(reveal, buckets.len())] {
        acc += bucket.total();
        let p = ((acc as f64 / total as f64) * (width - 1) as f64).round() as usize;
        let p = p.min(width - 1);
        for cell in cells
            .iter_mut()
            .take(last.max(p).min(width - 1) + 1)
            .skip(last.min(p))
        {
            if *cell == " " {
                *cell = "·";
            }
        }
        cells[p] = "✦";
        last = p;
    }
    vec![
        run("trajectory ", STYLE_LABEL, 0.55),
        run(cells.concat(), STYLE_SKILL, 0.48),
    ]
}

fn bar_lengths(bucket: &ChartBucket, max_total: usize, bar_w: usize) -> (usize, usize, usize) {
    let total = bucket.total();
    if total == 0 || max_total == 0 {
        return (0, 0, 0);
    }
    let bar_len = ((total as f64 / max_total as f64) * bar_w as f64)
        .round()
        .max(1.0) as usize;
    let mut skill_len = if bucket.skills() > 0 {
        ((bucket.skills() as f64 / total as f64) * bar_len as f64)
            .round()
            .max(1.0) as usize
    } else {
        0
    };
    if bucket.memories() > 0 && skill_len == bar_len && bar_len > 1 {
        skill_len = bar_len - 1;
    }
    (bar_len, skill_len, bar_len.saturating_sub(skill_len))
}

fn render_graph(payload: &Value, cols: usize, rows: usize, reveal: f64) -> Value {
    let reveal = clamp(reveal, 0.0, 1.0);
    let cols = cols.max(44);
    let rows = rows.max(14);
    let nodes: Vec<Value> = payload
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if nodes.is_empty() {
        return json!({
            "grid": [[["no learning yet — keep using Hermes and it maps out here", STYLE_DIM, 0.7]]],
            "date": "",
            "reveal": reveal,
            "visible": 0,
        });
    }
    let rec = compute_recency(&nodes);
    let cmap = category_color_map(payload);
    let buckets = build_chart_buckets(&nodes, &rec, (rows.saturating_sub(3)).max(4));
    let visible_bucket_count = visible_count(reveal, buckets.len());
    let max_total = buckets
        .iter()
        .map(ChartBucket::total)
        .max()
        .unwrap_or(1)
        .max(1);
    let label_w = buckets
        .iter()
        .map(|bucket| bucket.label.chars().count())
        .max()
        .unwrap_or(0)
        .min(9);
    let bar_w = cols.saturating_sub(label_w + 16).max(14);
    let mut grid: Vec<Value> = Vec::new();
    let mut labels: Vec<Value> = Vec::new();
    let mut visible = 0usize;
    for (index, bucket) in buckets.iter().take(visible_bucket_count).enumerate() {
        visible += bucket.total();
        let ink = recency_ink(bucket.rec);
        let category = bucket.category();
        let (bar_len, skill_len, memory_len) = bar_lengths(bucket, max_total, bar_w);
        let cat_hex = category.as_ref().and_then(|category| cmap.get(category));
        let mut row: Vec<Value> = Vec::new();
        row.push(run(
            format!("{:>width$} ", bucket.label, width = label_w),
            STYLE_LABEL,
            ink,
        ));
        row.push(run("│ ", STYLE_DIM, 0.55));
        if !bucket.nodes.is_empty() && labels.len() < 6 {
            let node = bucket
                .nodes
                .iter()
                .max_by(|left, right| {
                    let left_ts = node_ts(left).filter(|ts| *ts != 0.0).unwrap_or(bucket.ts);
                    let right_ts = node_ts(right).filter(|ts| *ts != 0.0).unwrap_or(bucket.ts);
                    node_score(left, left_ts).total_cmp(&node_score(right, right_ts))
                })
                .expect("bucket has nodes");
            let marker = LABEL_KEYS[labels.len()];
            let card = node_card(node);
            labels.push(json!({
                "key": marker,
                "glyph": card.glyph,
                "label": card.label,
                "meta": card.meta,
                "style": card.style,
                "alpha": (ink * 1000.0).round() / 1000.0,
            }));
            row.push(run(marker, STYLE_LABEL, 0.95));
        } else if bucket.total() > 0 {
            if bucket.skills() > 0 {
                row.push(run_with_hex(
                    "✦",
                    STYLE_SKILL,
                    ink,
                    cat_hex.map(String::as_str),
                ));
            } else {
                row.push(run_with_hex("◆", STYLE_MEMORY, ink, None));
            }
        }
        if skill_len > 0 {
            row.push(run_with_hex(
                "━".repeat(skill_len),
                STYLE_SKILL,
                ink,
                cat_hex.map(String::as_str),
            ));
        }
        if memory_len > 0 {
            let bar = if memory_len == 1 {
                "◆".to_owned()
            } else {
                format!("◆{}◆", "━".repeat(memory_len - 2))
            };
            row.push(run(bar, STYLE_MEMORY, ink.max(0.65)));
        }
        if bar_len < bar_w {
            row.push(run(" ".repeat(bar_w - bar_len), STYLE_BG, 1.0));
        }
        row.push(run("  ", STYLE_BG, 1.0));
        row.push(run(bucket.skills().to_string(), STYLE_SKILL, ink.max(0.72)));
        if bucket.memories() > 0 {
            row.push(run("+", STYLE_DIM, 0.6));
            row.push(run(
                bucket.memories().to_string(),
                STYLE_MEMORY,
                ink.max(0.72),
            ));
        }
        if index + 1 == visible_bucket_count {
            row.push(run("  ◀ now", STYLE_LABEL, 0.9));
        } else if bucket.total() == max_total && max_total > 1 {
            row.push(run("  ☄ peak", STYLE_LABEL, 0.75));
        }
        grid.push(Value::Array(row));
    }
    for _ in visible_bucket_count..buckets.len() {
        grid.push(Value::Array(Vec::new()));
    }
    let mut trajectory: Vec<Value> = Vec::new();
    trajectory.push(run(" ".repeat(label_w + 2), STYLE_BG, 1.0));
    trajectory.extend(trajectory_row(
        &buckets,
        cols.saturating_sub(label_w + 13).max(12),
        reveal,
    ));
    grid.push(Value::Array(trajectory));
    json!({
        "grid": grid,
        "date": format_date(date_at(&rec, reveal)),
        "reveal": reveal,
        "visible": visible,
        "labels": labels,
    })
}

fn build_legend(payload: &Value) -> Vec<Value> {
    let nodes = payload
        .get("nodes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let memories = nodes.iter().filter(|node| is_memory(node)).count();
    vec![
        json!({"glyph": SKILL_GLYPH, "style": STYLE_SKILL, "label": format!("skills ({})", nodes.len() - memories)}),
        json!({"glyph": MEMORY_GLYPH, "style": STYLE_MEMORY, "label": format!("memories ({memories})")}),
    ]
}

fn category_legend(payload: &Value, limit: usize) -> Vec<Value> {
    let cmap = category_color_map(payload);
    let cats = category_counts(payload);
    let mut out: Vec<Value> = cats
        .iter()
        .take(limit)
        .map(|(category, count)| {
            json!({
                "glyph": "●",
                "color": cmap.get(category).cloned().unwrap_or_default(),
                "label": format!("{category} ({count})"),
            })
        })
        .collect();
    if cats.len() > limit {
        out.push(json!({"glyph": "·", "color": "", "label": format!("+{}", cats.len() - limit)}));
    }
    out
}

fn axis_labels(payload: &Value) -> Value {
    let nodes: Vec<Value> = payload
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let rec = compute_recency(&nodes);
    if rec.timed {
        json!({"start": format_date(rec.min_ts), "end": format_date(rec.max_ts)})
    } else {
        json!({"start": "oldest", "end": "now"})
    }
}

fn peak_day(payload: &Value) -> Option<String> {
    let nodes = payload.get("nodes").and_then(Value::as_array)?;
    let mut counts: BTreeMap<(i64, i64, i64), usize> = BTreeMap::new();
    let mut labels: BTreeMap<(i64, i64, i64), String> = BTreeMap::new();
    let mut order: Vec<((i64, i64, i64), String)> = Vec::new();
    for ts in nodes.iter().filter_map(node_ts) {
        let (key, label) = period(ts, "day");
        *counts.entry(key).or_insert(0) += 1;
        if let std::collections::btree_map::Entry::Vacant(entry) = labels.entry(key) {
            entry.insert(label.clone());
            order.push((key, label));
        }
    }
    if counts.is_empty() {
        return None;
    }
    let mut best_key = order[0].0;
    let mut best_count = counts[&best_key];
    for (key, _) in &order[1..] {
        let count = counts[key];
        if count > best_count {
            best_key = *key;
            best_count = count;
        }
    }
    let label = labels.get(&best_key)?.clone();
    Some(format!("busiest day {label} · {best_count} learned"))
}

fn build_summary(payload: &Value) -> Vec<String> {
    let stats = payload
        .get("stats")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let stat = |key: &str| stats.get(key).and_then(Value::as_i64).unwrap_or(0);
    let learned = stats
        .get("learned_skills")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| stat("nodes"));
    let line = format!(
        "{learned} learned skills · {} memories · {} skill links",
        stat("memory_nodes"),
        stat("related_edges")
    );
    let mut extra: Vec<String> = Vec::new();
    if stat("memory_skill_edges") > 0 {
        extra.push(format!("{} memory↔skill links", stat("memory_skill_edges")));
    }
    if let Some(peak) = peak_day(payload) {
        extra.push(peak);
    }
    if extra.is_empty() {
        vec![line]
    } else {
        vec![line, extra.join(" · ")]
    }
}

/// Pre-render the `/journey` timeline play-through (`learning.frames`).
pub fn render_frames(payload: &Value, cols: usize, rows: usize, frames: usize) -> Value {
    let frames = frames.clamp(2, 240);
    let nodes: Vec<Value> = payload
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let buckets = if nodes.is_empty() {
        Vec::new()
    } else {
        let rec = compute_recency(&nodes);
        build_chart_buckets(&nodes, &rec, (rows.saturating_sub(3)).max(4))
    };
    let out_frames: Vec<Value> = (0..frames)
        .map(|index| {
            let reveal = index as f64 / (frames - 1) as f64;
            let frame = render_graph(payload, cols, rows, reveal);
            json!({
                "reveal": frame["reveal"],
                "date": frame["date"],
                "visible": frame["visible"],
                "grid": frame["grid"],
                "labels": frame["labels"],
            })
        })
        .collect();
    json!({
        "frames": out_frames,
        "legend": build_legend(payload),
        "categories": category_legend(payload, 4),
        "buckets": bucket_rows(&buckets, payload),
        "summary": build_summary(payload),
        "axis": axis_labels(payload),
        "count": nodes.len(),
        "cols": cols,
        "rows": rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_graph_renders_a_placeholder_frame() {
        let graph = json!({"nodes": [], "edges": [], "clusters": [], "memory": [], "stats": {}});
        let frames = render_frames(&graph, 80, 24, 4);
        assert_eq!(frames["frames"].as_array().unwrap().len(), 4);
        assert_eq!(frames["count"], 0);
        assert_eq!(
            frames["frames"][0]["grid"][0][0][0],
            "no learning yet — keep using Hermes and it maps out here"
        );
        assert_eq!(frames["axis"], json!({"start": "oldest", "end": "now"}));
    }

    #[test]
    fn graph_lists_learned_skill_and_memory_node_ids() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let skill_dir = root.join("skills/learned");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: learned\ncategory: demo\n---\n# Learned\n",
        )
        .unwrap();
        let skill_usage = root.join("skills/.usage.json");
        std::fs::write(
            &skill_usage,
            json!({"learned": {"created_by": "agent", "use_count": 2, "state": "active"}})
                .to_string(),
        )
        .unwrap();
        std::fs::create_dir_all(root.join("memories")).unwrap();
        std::fs::write(
            root.join("memories/MEMORY.md"),
            "Remember the learned trick\n",
        )
        .unwrap();
        let graph = build_graph(root);
        assert_eq!(graph["stats"]["learned_skills"], 1);
        let nodes = graph["nodes"].as_array().unwrap();
        assert_eq!(nodes[0]["id"], "learned");
        assert!(
            nodes[1]["id"]
                .as_str()
                .unwrap()
                .starts_with("memory:memory:1:")
        );
        let detail = node_detail(root, "learned").unwrap();
        assert_eq!(detail["kind"], "skill");
    }
}
