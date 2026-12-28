//! Well-known Agent Skills endpoint, LobeHub and browse.sh adapters.
//!
//! Ports the remaining registry adapters from upstream `tools/skills_hub_sources.py`
//! (`WellKnownSkillSource`, `LobeHubSource`, `BrowseShSource`). Every network call goes through
//! [`HubClient`]; tests inject a fake or loopback client and never touch the real network.

use std::collections::BTreeMap;
use std::sync::Mutex;

use reqwest::Url;
use serde_json::{Map, Value, json};

use super::cache::IndexCache;
use super::http::{HubClient, encode_path};
use super::sources::{SkillBundle, SkillMeta, SkillSource, frontmatter_string, parse_frontmatter};
use super::{validate_bundle_rel_path, validate_skill_name};

fn object_field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.as_object()?.get(key)
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    object_field(value, key)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn tags_from_value(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .collect(),
        Some(Value::String(text)) => text
            .split(',')
            .map(|tag| tag.trim().trim_matches(['[', ']', '\'', '"']).to_owned())
            .filter(|tag| !tag.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn first_matching(
    query_lower: &str,
    items: &[Value],
    fields_of: impl Fn(&Value) -> Vec<String>,
    to_meta: impl Fn(&Value) -> Option<SkillMeta>,
    limit: usize,
) -> Vec<SkillMeta> {
    let mut results = Vec::new();
    for item in items {
        let haystack = fields_of(item).join(" ").to_lowercase();
        if !query_lower.is_empty() && !haystack.contains(query_lower) {
            continue;
        }
        if let Some(meta) = to_meta(item) {
            results.push(meta);
        }
        if results.len() >= limit {
            break;
        }
    }
    results
}

// ── Well-known Agent Skills endpoint ─────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct ParsedWellKnown {
    index_url: String,
    base_url: String,
    skill_name: String,
    skill_url: String,
}

struct WellKnownIndex {
    index_url: String,
    base_url: String,
    skills: Vec<Value>,
}

pub struct WellKnownSource {
    client: HubClient,
}

impl WellKnownSource {
    const SOURCE_ID: &'static str = "well-known";
    const BASE_PATH: &'static str = "/.well-known/skills";

    pub fn new(client: HubClient) -> Self {
        Self { client }
    }

    fn query_to_index_url(query: &str) -> Option<String> {
        let query = query.trim();
        if !query.starts_with("http://") && !query.starts_with("https://") {
            return None;
        }
        if query.ends_with("/index.json") {
            return Some(query.to_owned());
        }
        if let Some(index) = query.find(&format!("{}/", Self::BASE_PATH)) {
            return Some(format!("{}{}/index.json", &query[..index], Self::BASE_PATH));
        }
        Some(format!(
            "{}{}/index.json",
            query.trim_end_matches('/'),
            Self::BASE_PATH
        ))
    }

    fn parse_identifier(identifier: &str) -> Option<ParsedWellKnown> {
        let (explicit, raw) = match identifier.strip_prefix("well-known:") {
            Some(rest) => (true, rest),
            None => (false, identifier),
        };
        if !raw.starts_with("http://") && !raw.starts_with("https://") {
            return None;
        }
        let (clean_url, fragment) = match raw.split_once('#') {
            Some((before, fragment)) => (before.to_owned(), Some(fragment.to_owned())),
            None => (raw.to_owned(), None),
        };
        let (base_url, skill_name, skill_url) = if clean_url.ends_with("/index.json") {
            let fragment = fragment.filter(|value| !value.is_empty())?;
            let base = clean_url.strip_suffix("/index.json")?.to_owned();
            let skill_url = format!("{base}/{fragment}");
            (base, fragment, skill_url)
        } else {
            let skill_url = if let Some(stripped) = clean_url.strip_suffix("/SKILL.md") {
                stripped.to_owned()
            } else {
                clean_url.trim_end_matches('/').to_owned()
            };
            if !explicit && !skill_url.contains(&format!("{}/", Self::BASE_PATH)) {
                return None;
            }
            let (base, name) = skill_url.rsplit_once('/')?;
            if name.is_empty() {
                return None;
            }
            (base.to_owned(), name.to_owned(), skill_url)
        };
        Some(ParsedWellKnown {
            index_url: format!("{base_url}/index.json"),
            base_url,
            skill_name,
            skill_url,
        })
    }

    fn parse_index(&self, index_url: &str) -> Option<WellKnownIndex> {
        let data = self.client.get_json(index_url, &BTreeMap::new())?;
        let skills = data.get("skills")?.as_array()?.clone();
        Some(WellKnownIndex {
            index_url: index_url.to_owned(),
            base_url: index_url.strip_suffix("/index.json")?.to_owned(),
            skills,
        })
    }

    fn index_entry<'a>(index: &'a WellKnownIndex, skill_name: &str) -> Option<&'a Value> {
        index
            .skills
            .iter()
            .find(|entry| string_field(entry, "name").as_deref() == Some(skill_name))
    }

    fn files_for_entry(entry: &Value) -> Vec<Value> {
        match entry.get("files").and_then(Value::as_array) {
            Some(files) if !files.is_empty() => files.clone(),
            _ => vec![Value::String("SKILL.md".to_owned())],
        }
    }

    fn wrap_identifier(base_url: &str, skill_name: &str) -> String {
        format!("well-known:{}/{skill_name}", base_url.trim_end_matches('/'))
    }

    fn meta_for(
        parsed: &ParsedWellKnown,
        skill_name: &str,
        description: &str,
        files: Vec<Value>,
        endpoint: Option<&str>,
    ) -> SkillMeta {
        let mut extra = Map::new();
        extra.insert("index_url".into(), json!(parsed.index_url));
        extra.insert("base_url".into(), json!(parsed.base_url));
        extra.insert("files".into(), Value::Array(files));
        if let Some(endpoint) = endpoint {
            extra.insert("endpoint".into(), json!(endpoint));
        }
        SkillMeta {
            name: skill_name.to_owned(),
            description: description.to_owned(),
            source: Self::SOURCE_ID.into(),
            identifier: Self::wrap_identifier(&parsed.base_url, skill_name),
            trust_level: "community".into(),
            repo: None,
            path: Some(skill_name.to_owned()),
            tags: Vec::new(),
            extra,
        }
    }
}

impl SkillSource for WellKnownSource {
    fn source_id(&self) -> &str {
        Self::SOURCE_ID
    }

    fn search(&self, query: &str, limit: usize) -> Vec<SkillMeta> {
        let Some(index_url) = Self::query_to_index_url(query) else {
            return Vec::new();
        };
        let Some(index) = self.parse_index(&index_url) else {
            return Vec::new();
        };
        let parsed = ParsedWellKnown {
            index_url: index.index_url.clone(),
            base_url: index.base_url.clone(),
            skill_name: String::new(),
            skill_url: String::new(),
        };
        let mut results = Vec::new();
        for entry in index.skills.iter().take(limit.max(1)) {
            let Some(name) = string_field(entry, "name").filter(|name| !name.is_empty()) else {
                continue;
            };
            let description = string_field(entry, "description").unwrap_or_default();
            results.push(Self::meta_for(
                &parsed,
                &name,
                &description,
                Self::files_for_entry(entry),
                None,
            ));
        }
        results
    }

    fn inspect(&self, identifier: &str) -> Option<SkillMeta> {
        let parsed = Self::parse_identifier(identifier)?;
        let index = self.parse_index(&parsed.index_url)?;
        let entry = Self::index_entry(&index, &parsed.skill_name)?;
        let skill_md = self.client.get_text(
            &format!("{}/SKILL.md", parsed.skill_url.trim_end_matches('/')),
            &BTreeMap::new(),
        )?;
        let frontmatter = parse_frontmatter(&skill_md);
        let name =
            frontmatter_string(&frontmatter, "name").unwrap_or_else(|| parsed.skill_name.clone());
        let description = frontmatter_string(&frontmatter, "description")
            .or_else(|| string_field(entry, "description"))
            .unwrap_or_default();
        let files = match entry.get("files").and_then(Value::as_array) {
            Some(files) if !files.is_empty() => files.clone(),
            _ => vec![Value::String("SKILL.md".to_owned())],
        };
        Some(Self::meta_for(
            &parsed,
            &name,
            &description,
            files,
            Some(&parsed.skill_url),
        ))
    }

    fn fetch(&self, identifier: &str) -> Option<SkillBundle> {
        let parsed = Self::parse_identifier(identifier)?;
        let skill_name = validate_skill_name(&parsed.skill_name).ok()?;
        let index = self.parse_index(&parsed.index_url)?;
        let entry = Self::index_entry(&index, &parsed.skill_name)?;
        let files = Self::files_for_entry(entry);
        let mut downloaded = BTreeMap::new();
        for rel_path in &files {
            let Some(rel_path) = rel_path.as_str().filter(|path| !path.is_empty()) else {
                continue;
            };
            let safe = validate_bundle_rel_path(rel_path, true).ok()?;
            let url = format!(
                "{}/{}",
                parsed.skill_url.trim_end_matches('/'),
                encode_path(&safe)
            );
            let text = self.client.get_text(&url, &BTreeMap::new())?;
            downloaded.insert(safe, text.into_bytes());
        }
        if !downloaded.contains_key("SKILL.md") {
            return None;
        }
        Some(SkillBundle {
            name: skill_name,
            files: downloaded,
            source: Self::SOURCE_ID.into(),
            identifier: Self::wrap_identifier(&parsed.base_url, &parsed.skill_name),
            trust_level: "community".into(),
            metadata: json!({
                "index_url": parsed.index_url,
                "base_url": parsed.base_url,
                "endpoint": parsed.skill_url,
                "source_url": parsed.skill_url,
                "files": files,
            }),
        })
    }

    fn trust_level_for(&self, _identifier: &str) -> String {
        "community".into()
    }
}

// ── LobeHub ──────────────────────────────────────────────────────────────────────────────────

pub struct LobeHubSource {
    client: HubClient,
    base_url: String,
    agents: Mutex<Option<Vec<Value>>>,
    cache: Option<IndexCache>,
}

impl LobeHubSource {
    const SOURCE_ID: &'static str = "lobehub";
    pub const DEFAULT_BASE_URL: &'static str = "https://chat-agents.lobehub.com";

    pub fn new(client: HubClient, base_url: &str) -> Self {
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_owned(),
            agents: Mutex::new(None),
            cache: None,
        }
    }

    #[must_use]
    pub fn with_cache(mut self, cache: Option<IndexCache>) -> Self {
        self.cache = cache;
        self
    }

    fn agent_id(identifier: &str) -> String {
        identifier
            .strip_prefix("lobehub/")
            .unwrap_or(identifier)
            .to_owned()
    }

    fn safe_agent_id(agent_id: &str) -> bool {
        !agent_id.is_empty()
            && !agent_id.contains(['/', '\\', '?', '#', ':'])
            && !agent_id.contains("..")
            && agent_id.len() <= 128
    }

    fn load_agents(&self) -> Vec<Value> {
        if let Ok(guard) = self.agents.lock()
            && let Some(cached) = guard.as_ref()
        {
            return cached.clone();
        }
        let index_url = format!("{}/index.json", self.base_url);
        let data = self
            .cache
            .as_ref()
            .and_then(|cache| cache.read_json("lobehub_index"))
            .or_else(|| {
                let data = self.client.get_json(&index_url, &BTreeMap::new())?;
                if let Some(cache) = self.cache.as_ref() {
                    cache.write_json("lobehub_index", &data);
                }
                Some(data)
            });
        let Some(data) = data else {
            return Vec::new();
        };
        let agents_value = match &data {
            Value::Object(map) => map.get("agents").cloned().unwrap_or(Value::Null),
            other => other.clone(),
        };
        let agents = agents_value
            .as_array()
            .filter(|items| items.iter().all(Value::is_object))
            .cloned()
            .unwrap_or_default();
        if let Ok(mut guard) = self.agents.lock() {
            *guard = Some(agents.clone());
        }
        agents
    }

    fn agent_meta(agent: &Value, name: String, description: &str, truncate: bool) -> SkillMeta {
        let meta = agent
            .get("meta")
            .filter(|value| value.is_object())
            .unwrap_or(agent);
        let tags = tags_from_value(meta.get("tags"));
        let description = if truncate {
            description.chars().take(200).collect()
        } else {
            description.to_owned()
        };
        SkillMeta {
            name,
            description,
            source: Self::SOURCE_ID.into(),
            identifier: format!(
                "lobehub/{}",
                string_field(agent, "identifier")
                    .filter(|value| !value.is_empty())
                    .or_else(|| string_field(meta, "title").filter(|value| !value.is_empty()))
                    .unwrap_or_else(|| "lobehub-agent".to_owned())
            ),
            trust_level: "community".into(),
            repo: None,
            path: None,
            tags,
            extra: Map::new(),
        }
    }

    fn meta_from_search(agent: &Value) -> Option<SkillMeta> {
        let meta = agent
            .get("meta")
            .filter(|value| value.is_object())
            .unwrap_or(agent);
        let identifier = string_field(agent, "identifier")
            .filter(|value| !value.is_empty())
            .or_else(|| {
                string_field(meta, "title")
                    .filter(|value| !value.is_empty())
                    .map(|title| title.to_lowercase().replace(' ', "-"))
            })?;
        let description = string_field(meta, "description").unwrap_or_default();
        Some(Self::agent_meta(agent, identifier, &description, true))
    }

    pub fn convert_to_skill_md(agent_data: &Value) -> String {
        let meta = agent_data
            .get("meta")
            .filter(|value| value.is_object())
            .unwrap_or(agent_data);
        let identifier =
            string_field(agent_data, "identifier").unwrap_or_else(|| "lobehub-agent".to_owned());
        let title = string_field(meta, "title").unwrap_or_else(|| identifier.clone());
        let description = string_field(meta, "description").unwrap_or_default();
        let tags = tags_from_value(meta.get("tags"))
            .into_iter()
            .map(|tag| tag.replace(',', " "))
            .collect::<Vec<_>>()
            .join(", ");
        let system_role = agent_data
            .get("config")
            .and_then(|config| config.get("systemRole"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let description_short: String = description.chars().take(500).collect();
        let instructions = if system_role.is_empty() {
            "(No system role defined)".to_owned()
        } else {
            system_role
        };
        format!(
            "---\nname: {identifier}\ndescription: {description_short}\nmetadata:\n  hermes:\n    tags: [{tags}]\n  lobehub:\n    source: lobehub\n---\n\n# {title}\n\n{description}\n\n## Instructions\n\n{instructions}\n"
        )
    }
}

impl SkillSource for LobeHubSource {
    fn source_id(&self) -> &str {
        Self::SOURCE_ID
    }

    fn search(&self, query: &str, limit: usize) -> Vec<SkillMeta> {
        let agents = self.load_agents();
        let query_lower = query.trim().to_lowercase();
        first_matching(
            &query_lower,
            &agents,
            |agent| {
                let meta = agent
                    .get("meta")
                    .filter(|value| value.is_object())
                    .unwrap_or(agent);
                vec![
                    string_field(meta, "title")
                        .or_else(|| string_field(agent, "identifier"))
                        .unwrap_or_default(),
                    string_field(meta, "description").unwrap_or_default(),
                    tags_from_value(meta.get("tags")).join(" "),
                ]
            },
            Self::meta_from_search,
            limit.max(1),
        )
    }

    fn inspect(&self, identifier: &str) -> Option<SkillMeta> {
        let agent_id = Self::agent_id(identifier);
        let agents = self.load_agents();
        let agent = agents.iter().find(|agent| {
            string_field(agent, "identifier").as_deref() == Some(agent_id.as_str())
        })?;
        let meta = agent
            .get("meta")
            .filter(|value| value.is_object())
            .unwrap_or(agent);
        let description = string_field(meta, "description").unwrap_or_default();
        Some(Self::agent_meta(agent, agent_id, &description, false))
    }

    fn fetch(&self, identifier: &str) -> Option<SkillBundle> {
        let agent_id = Self::agent_id(identifier);
        if !Self::safe_agent_id(&agent_id) {
            return None;
        }
        let url = format!("{}/{}.json", self.base_url, encode_path(&agent_id));
        let cache_key = format!("lobehub_agent_v1_{agent_id}");
        let agent_data = self
            .cache
            .as_ref()
            .and_then(|cache| cache.read_json(&cache_key))
            .or_else(|| {
                let data = self.client.get_json(&url, &BTreeMap::new())?;
                if let Some(cache) = self.cache.as_ref() {
                    cache.write_json(&cache_key, &data);
                }
                Some(data)
            })?;
        if !agent_data.is_object() {
            return None;
        }
        let content = Self::convert_to_skill_md(&agent_data);
        let files = BTreeMap::from([("SKILL.md".to_owned(), content.into_bytes())]);
        Some(SkillBundle {
            name: agent_id.clone(),
            files,
            source: Self::SOURCE_ID.into(),
            identifier: format!("lobehub/{agent_id}"),
            trust_level: "community".into(),
            metadata: json!({"source_url": url}),
        })
    }

    fn trust_level_for(&self, _identifier: &str) -> String {
        "community".into()
    }
}

// ── browse.sh ────────────────────────────────────────────────────────────────────────────────

pub struct BrowseShSource {
    client: HubClient,
    base_url: String,
    catalog: Mutex<Option<Vec<Value>>>,
    cache: Option<IndexCache>,
}

impl BrowseShSource {
    const SOURCE_ID: &'static str = "browse-sh";
    pub const DEFAULT_BASE_URL: &'static str = "https://browse.sh";

    pub fn new(client: HubClient, base_url: &str) -> Self {
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_owned(),
            catalog: Mutex::new(None),
            cache: None,
        }
    }

    #[must_use]
    pub fn with_cache(mut self, cache: Option<IndexCache>) -> Self {
        self.cache = cache;
        self
    }

    fn slug_from_identifier(identifier: &str) -> String {
        identifier
            .strip_prefix("browse-sh/")
            .unwrap_or(identifier)
            .trim()
            .to_owned()
    }

    fn fetch_catalog(&self) -> Vec<Value> {
        if let Ok(guard) = self.catalog.lock()
            && let Some(cached) = guard.as_ref()
        {
            return cached.clone();
        }
        let url = format!("{}/api/skills", self.base_url);
        let data = self
            .cache
            .as_ref()
            .and_then(|cache| cache.read_json("browse_sh_catalog_v1"))
            .or_else(|| {
                let data = self.client.get_json(&url, &BTreeMap::new())?;
                if let Some(cache) = self.cache.as_ref() {
                    cache.write_json("browse_sh_catalog_v1", &data);
                }
                Some(data)
            });
        let Some(data) = data else {
            return Vec::new();
        };
        let skills = data
            .get("skills")
            .and_then(Value::as_array)
            .filter(|items| items.iter().all(Value::is_object))
            .cloned()
            .unwrap_or_default();
        if let Ok(mut guard) = self.catalog.lock() {
            *guard = Some(skills.clone());
        }
        skills
    }

    fn item_to_meta(item: &Value) -> Option<SkillMeta> {
        let slug = string_field(item, "slug").filter(|value| !value.is_empty())?;
        let name = string_field(item, "name").filter(|value| !value.is_empty())?;
        let mut description = string_field(item, "description")
            .filter(|value| !value.is_empty())
            .or_else(|| string_field(item, "title"))
            .unwrap_or_else(|| name.clone());
        if description.chars().count() > 1024 {
            description = format!("{}...", description.chars().take(1021).collect::<String>());
        }
        let mut extra = Map::new();
        extra.insert("slug".into(), json!(slug));
        extra.insert(
            "hostname".into(),
            json!(string_field(item, "hostname").unwrap_or_default()),
        );
        extra.insert(
            "category".into(),
            json!(string_field(item, "category").unwrap_or_default()),
        );
        extra.insert(
            "source_url".into(),
            json!(string_field(item, "sourceUrl").unwrap_or_default()),
        );
        extra.insert(
            "recommended_method".into(),
            json!(string_field(item, "recommendedMethod").unwrap_or_default()),
        );
        extra.insert(
            "proxies".into(),
            item.get("proxies").cloned().unwrap_or(json!(false)),
        );
        extra.insert(
            "install_count".into(),
            item.get("installCount").cloned().unwrap_or(json!(0)),
        );
        Some(SkillMeta {
            name,
            description,
            source: Self::SOURCE_ID.into(),
            identifier: format!("browse-sh/{slug}"),
            trust_level: "community".into(),
            repo: None,
            path: None,
            tags: tags_from_value(item.get("tags")),
            extra,
        })
    }

    fn catalog_item(&self, identifier: &str) -> Option<Value> {
        let slug = Self::slug_from_identifier(identifier);
        if slug.is_empty() {
            return None;
        }
        self.fetch_catalog()
            .into_iter()
            .find(|item| string_field(item, "slug").as_deref() == Some(slug.as_str()))
    }

    fn resolve_skill_md_url(&self, slug: &str, item: &Value) -> Option<String> {
        let detail_url = format!("{}/api/skills/{}", self.base_url, encode_path(slug));
        let cache_key = format!(
            "browse_sh_detail_v1_{}",
            slug.chars()
                .map(
                    |ch| if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
                        ch
                    } else {
                        '_'
                    }
                )
                .collect::<String>()
        );
        let detail = self
            .cache
            .as_ref()
            .and_then(|cache| cache.read_json(&cache_key))
            .or_else(|| {
                let data = self.client.get_json(&detail_url, &BTreeMap::new())?;
                if let Some(cache) = self.cache.as_ref() {
                    cache.write_json(&cache_key, &data);
                }
                Some(data)
            });
        if let Some(data) = detail
            && let Some(md_url) = string_field(&data, "skillMdUrl")
            && md_url.starts_with("http")
        {
            return Some(md_url);
        }
        let source_url = string_field(item, "sourceUrl").unwrap_or_default();
        let host_ok = Url::parse(&source_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .is_some_and(|host| {
                host.eq_ignore_ascii_case("raw.githubusercontent.com")
                    || host
                        .to_ascii_lowercase()
                        .ends_with(".raw.githubusercontent.com")
            });
        (host_ok && !source_url.is_empty()).then_some(source_url)
    }
}

impl SkillSource for BrowseShSource {
    fn source_id(&self) -> &str {
        Self::SOURCE_ID
    }

    fn search(&self, query: &str, limit: usize) -> Vec<SkillMeta> {
        let catalog = self.fetch_catalog();
        let query_lower = query.trim().to_lowercase();
        first_matching(
            &query_lower,
            &catalog,
            |item| {
                vec![
                    string_field(item, "name").unwrap_or_default(),
                    string_field(item, "title").unwrap_or_default(),
                    string_field(item, "description").unwrap_or_default(),
                    string_field(item, "hostname").unwrap_or_default(),
                    string_field(item, "category").unwrap_or_default(),
                    tags_from_value(item.get("tags")).join(" "),
                ]
            },
            Self::item_to_meta,
            limit.max(1),
        )
    }

    fn inspect(&self, identifier: &str) -> Option<SkillMeta> {
        let item = self.catalog_item(identifier)?;
        Self::item_to_meta(&item)
    }

    fn fetch(&self, identifier: &str) -> Option<SkillBundle> {
        let item = self.catalog_item(identifier)?;
        let slug = string_field(&item, "slug")?;
        let md_url = self.resolve_skill_md_url(&slug, &item)?;
        let content = self.client.get_text(&md_url, &BTreeMap::new())?;
        let meta = Self::item_to_meta(&item);
        let name = meta
            .map(|meta| meta.name)
            .unwrap_or_else(|| slug.rsplit('/').next().unwrap_or(&slug).to_owned());
        let files = BTreeMap::from([("SKILL.md".to_owned(), content.into_bytes())]);
        let source_url = {
            let source = string_field(&item, "sourceUrl").unwrap_or_default();
            if source.is_empty() {
                md_url.clone()
            } else {
                source
            }
        };
        Some(SkillBundle {
            name,
            files,
            source: Self::SOURCE_ID.into(),
            identifier: identifier.to_owned(),
            trust_level: "community".into(),
            metadata: json!({
                "slug": slug,
                "hostname": string_field(&item, "hostname").unwrap_or_default(),
                "source_url": source_url,
                "skill_md_url": md_url,
            }),
        })
    }

    fn trust_level_for(&self, _identifier: &str) -> String {
        "community".into()
    }
}
