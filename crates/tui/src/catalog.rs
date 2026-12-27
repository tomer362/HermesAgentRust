//! Dynamic slash catalog and composer completion helpers.
//!
//! Parses the gateway's `commands.catalog` / `complete.slash` / `complete.path`
//! payloads and mirrors upstream `ui-tui/src/hooks/useCompletion.ts` and
//! `apps/shared/src/slash-input.ts` at a bounded scale: slash/path/inline-skill
//! request routing, replacement application and catalog metadata.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::app::SlashCommandDef;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaletteAliases(Vec<String>);

impl PaletteAliases {
    pub fn new(aliases: impl IntoIterator<Item = String>) -> Self {
        Self(aliases.into_iter().collect())
    }

    /// Matches the slice-shaped call sites (`aliases.contains(&"find")`) while
    /// keeping owned dynamic aliases from the gateway catalog.
    pub fn contains(&self, alias: &&str) -> bool {
        self.0.iter().any(|candidate| candidate == *alias)
    }

    pub fn iter(&self) -> impl Iterator<Item = &String> {
        self.0.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteSource {
    Local,
    Catalog,
    Skill,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteEntry {
    pub name: String,
    pub aliases: PaletteAliases,
    pub args_hint: String,
    pub description: String,
    pub source: PaletteSource,
}

impl PaletteEntry {
    pub fn from_def(def: &SlashCommandDef) -> Self {
        Self {
            name: def.name.to_owned(),
            aliases: PaletteAliases::new(def.aliases.iter().map(|alias| (*alias).to_owned())),
            args_hint: def.args_hint.to_owned(),
            description: def.description.to_owned(),
            source: PaletteSource::Local,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionItem {
    pub text: String,
    pub display: String,
    pub meta: String,
    pub kind: Option<String>,
}

impl CompletionItem {
    pub fn label(&self) -> String {
        if self.display.trim().is_empty() {
            self.text.clone()
        } else {
            self.display.clone()
        }
    }

    pub fn is_skill(&self) -> bool {
        self.kind.as_deref() == Some("skill")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompletionResult {
    pub items: Vec<CompletionItem>,
    pub replace_from: Option<usize>,
}

pub fn parse_completion_result(value: &Value) -> CompletionResult {
    let items = value
        .get("items")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let text = row.get("text").and_then(Value::as_str)?.to_owned();
                    let display = row
                        .get("display")
                        .and_then(Value::as_str)
                        .filter(|display| !display.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| text.clone());
                    Some(CompletionItem {
                        text,
                        display,
                        meta: row
                            .get("meta")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        kind: row.get("kind").and_then(Value::as_str).map(str::to_owned),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    CompletionResult {
        items,
        replace_from: value
            .get("replace_from")
            .and_then(Value::as_u64)
            .map(|value| value as usize),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogCommand {
    pub slash_exec: bool,
    pub argument_mode: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillInfo {
    pub usage: u64,
    pub origin: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlashCatalog {
    pub pairs: Vec<(String, String)>,
    pub canon: BTreeMap<String, String>,
    pub commands: BTreeMap<String, CatalogCommand>,
    pub categories: Vec<(String, Vec<(String, String)>)>,
    pub skills: BTreeMap<String, SkillInfo>,
    pub retired: BTreeMap<String, String>,
    pub skill_count: usize,
    pub warning: String,
}

impl SlashCatalog {
    pub fn from_value(value: &Value) -> Self {
        let pairs = parse_pairs(value.get("pairs"));
        let mut canon = BTreeMap::new();
        if let Some(object) = value.get("canon").and_then(Value::as_object) {
            for (key, target) in object {
                if let Some(target) = target.as_str() {
                    canon.insert(key.clone(), target.to_owned());
                }
            }
        }
        let mut commands = BTreeMap::new();
        if let Some(object) = value.get("commands").and_then(Value::as_object) {
            for (key, row) in object {
                let slash_exec = row
                    .get("slash_exec")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let argument_mode = row
                    .get("argument_mode")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                commands.insert(
                    key.clone(),
                    CatalogCommand {
                        slash_exec,
                        argument_mode,
                    },
                );
            }
        }
        let categories = value
            .get("categories")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        let name = row.get("name").and_then(Value::as_str)?.to_owned();
                        Some((name, parse_pairs(row.get("pairs"))))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut skills = BTreeMap::new();
        if let Some(object) = value.get("skills").and_then(Value::as_object) {
            for (key, row) in object {
                skills.insert(
                    key.clone(),
                    SkillInfo {
                        usage: row.get("usage").and_then(Value::as_u64).unwrap_or(0),
                        origin: row
                            .get("origin")
                            .and_then(Value::as_str)
                            .unwrap_or("local")
                            .to_owned(),
                    },
                );
            }
        }
        let mut retired = BTreeMap::new();
        if let Some(object) = value.get("retired").and_then(Value::as_object) {
            for (key, notice) in object {
                if let Some(notice) = notice.as_str() {
                    retired.insert(key.clone(), notice.to_owned());
                }
            }
        }
        Self {
            pairs,
            canon,
            commands,
            categories,
            skills,
            retired,
            skill_count: value
                .get("skill_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            warning: value
                .get("warning")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty() && self.skills.is_empty() && self.commands.is_empty()
    }

    pub fn bare_key(key: &str) -> String {
        key.trim().trim_start_matches('/').to_ascii_lowercase()
    }

    pub fn command_for(&self, bare: &str) -> Option<&CatalogCommand> {
        self.commands
            .get(&format!("/{}", bare.to_ascii_lowercase()))
            .or_else(|| {
                self.commands
                    .iter()
                    .find(|(key, _)| Self::bare_key(key) == bare.to_ascii_lowercase())
                    .map(|(_, command)| command)
            })
    }

    pub fn is_retired(&self, bare: &str) -> bool {
        let wanted = format!("/{}", bare.to_ascii_lowercase());
        self.retired
            .keys()
            .any(|key| key.to_ascii_lowercase() == wanted)
    }

    pub fn is_skill(&self, key: &str, bare: &str) -> bool {
        let key_lower = format!("/{}", bare.to_ascii_lowercase());
        self.skills.keys().any(|candidate| {
            candidate.eq_ignore_ascii_case(key) || candidate.to_ascii_lowercase() == key_lower
        })
    }

    /// Aliases for a canonical pair derived from the catalog's `canon` map.
    pub fn aliases_for(&self, canonical_key: &str) -> Vec<String> {
        let canonical = format!("/{}", Self::bare_key(canonical_key));
        let mut aliases = Vec::new();
        for (alias, target) in &self.canon {
            let target_bare = format!("/{}", Self::bare_key(target));
            if target_bare != canonical {
                continue;
            }
            let alias_bare = Self::bare_key(alias);
            if alias_bare.is_empty() || alias_bare == Self::bare_key(canonical_key) {
                continue;
            }
            if !aliases.contains(&alias_bare) {
                aliases.push(alias_bare);
            }
        }
        aliases
    }
}

fn parse_pairs(value: Option<&Value>) -> Vec<(String, String)> {
    value
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let row = row.as_array()?;
                    let key = row.first()?.as_str()?;
                    let description = row.get(1).and_then(Value::as_str).unwrap_or_default();
                    Some((key.to_owned(), description.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompletionRequest {
    Slash {
        text: String,
        replace_from: usize,
        skills_only: bool,
    },
    Path {
        word: String,
        replace_from: usize,
    },
}

impl CompletionRequest {
    pub fn method(&self) -> &'static str {
        match self {
            Self::Slash { .. } => "complete.slash",
            Self::Path { .. } => "complete.path",
        }
    }

    pub fn replace_from(&self) -> usize {
        match self {
            Self::Slash { replace_from, .. } | Self::Path { replace_from, .. } => *replace_from,
        }
    }

    pub fn params(&self, session_id: Option<&str>, cwd: Option<&str>) -> Value {
        let mut params = Map::new();
        match self {
            Self::Slash { text, .. } => {
                params.insert("text".to_owned(), json!(text));
            }
            Self::Path { word, .. } => {
                params.insert("word".to_owned(), json!(word));
                if let Some(cwd) = cwd.map(str::trim).filter(|cwd| !cwd.is_empty()) {
                    params.insert("cwd".to_owned(), json!(cwd));
                }
            }
        }
        if let Some(session_id) = session_id.map(str::trim).filter(|id| !id.is_empty()) {
            params.insert("session_id".to_owned(), json!(session_id));
        }
        Value::Object(params)
    }
}

fn last_token(input: &str) -> Option<(usize, &str)> {
    if input.is_empty() {
        return None;
    }
    let start = match input.rfind(char::is_whitespace) {
        Some(index) => {
            let ch = input[index..].chars().next()?;
            index + ch.len_utf8()
        }
        None => 0,
    };
    let token = &input[start..];
    (!token.is_empty()).then_some((start, token))
}

fn inline_slash_trigger(input: &str) -> Option<(usize, String)> {
    let (start, token) = last_token(input)?;
    if start == 0 {
        return None;
    }
    let rest = token.strip_prefix('/')?;
    if rest.is_empty() {
        return Some((start, String::new()));
    }
    let mut chars = rest.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
        return None;
    }
    Some((start, rest.to_owned()))
}

fn slash_command_head(input: &str) -> Option<(&str, &str)> {
    let rest = input.strip_prefix('/')?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let token = &rest[..end];
    if token.contains('/') || token.contains('\\') {
        return None;
    }
    Some((token, &rest[end..]))
}

fn looks_like_path_word(token: &str) -> bool {
    if token.starts_with('@')
        || token.starts_with('/')
        || token.starts_with("./")
        || token.starts_with("../")
        || token.starts_with("~/")
        || token.starts_with("~\\")
    {
        return true;
    }
    if token.contains('/') || token.contains('\\') {
        return true;
    }
    let bytes = token.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
}

/// Route the current composer text to `complete.slash` / `complete.path` using
/// upstream's precedence: inline `/skill` references, real slash commands, and
/// trailing path-like tokens (position-0 `/usr/...` paths are not commands).
pub fn completion_request_for_input(input: &str) -> Option<CompletionRequest> {
    if input.is_empty() {
        return None;
    }
    if let Some((start, query)) = inline_slash_trigger(input) {
        return Some(CompletionRequest::Slash {
            text: format!("/{query}"),
            replace_from: start + 1,
            skills_only: true,
        });
    }
    if let Some((head, _rest)) = slash_command_head(input) {
        if head.eq_ignore_ascii_case("model") {
            return None;
        }
        return Some(CompletionRequest::Slash {
            text: input.to_owned(),
            replace_from: 1,
            skills_only: false,
        });
    }
    let (start, token) = last_token(input)?;
    if !looks_like_path_word(token) {
        return None;
    }
    Some(CompletionRequest::Path {
        word: token.to_owned(),
        replace_from: start,
    })
}

/// Apply a completion row at `replace_from` (byte offset), dropping a leading
/// slash from the row when the input already has one at the replace point.
pub fn apply_completion(input: &str, replace_from: usize, row_text: &str) -> String {
    let mut replace_from = replace_from.min(input.len());
    while replace_from > 0 && !input.is_char_boundary(replace_from) {
        replace_from -= 1;
    }
    let prefix = &input[..replace_from];
    let text = if prefix.ends_with('/') && row_text.starts_with('/') {
        &row_text[1..]
    } else {
        row_text
    };
    format!("{prefix}{text}")
}

pub fn byte_offset_for_char_index(input: &str, char_index: usize) -> usize {
    input
        .char_indices()
        .nth(char_index)
        .map(|(index, _)| index)
        .unwrap_or(input.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_catalog_pairs_canon_commands_skills_and_retired() {
        let catalog = SlashCatalog::from_value(&json!({
            "pairs": [["/status", "Show status"], ["/deploy", "Deploy app"]],
            "canon": {"/st": "/status", "/status": "/status", "/dep": "/deploy"},
            "commands": {"/status": {"slash_exec": true}, "/deploy": {"slash_exec": false, "argument_mode": "text"}},
            "categories": [{"name": "Info", "pairs": [["/status", "Show status"]]}],
            "skills": {"/demo-skill": {"usage": 2, "origin": "local"}},
            "retired": {"/old": "use /new"},
            "skill_count": 1,
            "warning": "warn"
        }));
        assert_eq!(catalog.pairs.len(), 2);
        assert_eq!(catalog.aliases_for("/deploy"), vec!["dep"]);
        assert_eq!(
            catalog.command_for("deploy").map(|cmd| cmd.slash_exec),
            Some(false)
        );
        assert!(catalog.is_skill("demo-skill", "demo-skill"));
        assert!(catalog.is_retired("old"));
        assert_eq!(catalog.skill_count, 1);
        assert_eq!(catalog.warning, "warn");
    }

    #[test]
    fn routes_slash_path_and_inline_skill_completions() {
        assert_eq!(
            completion_request_for_input("/help"),
            Some(CompletionRequest::Slash {
                text: "/help".to_owned(),
                replace_from: 1,
                skills_only: false
            })
        );
        assert!(matches!(
            completion_request_for_input("/cron ad"),
            Some(CompletionRequest::Slash { ref text, skills_only: false, .. }) if text == "/cron ad"
        ));
        assert!(matches!(
            completion_request_for_input("please run /cle"),
            Some(CompletionRequest::Slash { ref text, replace_from: 12, skills_only: true }) if text == "/cle"
        ));
        assert!(matches!(
            completion_request_for_input("/help /cle"),
            Some(CompletionRequest::Slash { ref text, replace_from: 7, skills_only: true }) if text == "/cle"
        ));
        assert!(matches!(
            completion_request_for_input("/home/user/file.md"),
            Some(CompletionRequest::Path { ref word, replace_from: 0 }) if word == "/home/user/file.md"
        ));
        assert!(matches!(
            completion_request_for_input("read src/foo/ba"),
            Some(CompletionRequest::Path { ref word, replace_from: 5 }) if word == "src/foo/ba"
        ));
        assert!(matches!(
            completion_request_for_input("read @file:sr"),
            Some(CompletionRequest::Path { ref word, replace_from: 5 }) if word == "@file:sr"
        ));
        assert_eq!(completion_request_for_input("hello there"), None);
        assert_eq!(completion_request_for_input("/model gpt"), None);
        assert_eq!(completion_request_for_input(""), None);
    }

    #[test]
    fn parses_completion_results_and_applies_replacements() {
        let parsed = parse_completion_result(&json!({
            "items": [
                {"text": "/demo", "display": "/demo", "meta": "demo", "kind": "skill"},
                {"text": "add", "meta": "add task"}
            ],
            "replace_from": 6
        }));
        assert_eq!(parsed.items.len(), 2);
        assert!(parsed.items[0].is_skill());
        assert_eq!(parsed.items[1].label(), "add");
        assert_eq!(parsed.replace_from, Some(6));

        assert_eq!(apply_completion("/ex", 1, "exit"), "/exit");
        assert_eq!(apply_completion("/ex", 1, "/exit"), "/exit");
        assert_eq!(apply_completion("ex", 0, "/exit"), "/exit");
        assert_eq!(apply_completion("/cron ad", 6, "add"), "/cron add");
        assert_eq!(
            apply_completion("please run /cle", 12, "clean"),
            "please run /clean"
        );
        assert_eq!(
            apply_completion("please run /cle", 12, "/clean"),
            "please run /clean"
        );
        let request = CompletionRequest::Path {
            word: "src/fi".to_owned(),
            replace_from: 5,
        };
        assert_eq!(request.method(), "complete.path");
        assert_eq!(
            request.params(Some("sid"), Some("/work")),
            json!({"word": "src/fi", "cwd": "/work", "session_id": "sid"})
        );
    }
}
