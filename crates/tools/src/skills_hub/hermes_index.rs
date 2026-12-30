//! Centralized Hermes Skills Index adapter (`tools/skills_hub_official.py::HermesIndexSource`,
//! `tools/skills_hub_search.py::_load_hermes_index`).
//!
//! A JSON catalog on the docs site with metadata and resolved GitHub paths for every skill:
//! search and path discovery cost zero GitHub API calls. The index is cached in memory and
//! optionally on disk (`skills/.hub/index-cache/hermes-index.json`, 6h TTL with stale fallback);
//! when unavailable every method returns empty/None so downstream adapters take over.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use super::http::HubClient;
use super::sources::{GitHubSource, SkillBundle, SkillMeta, SkillSource};

pub const DEFAULT_HERMES_INDEX_URL: &str =
    "https://hermes-agent.nousresearch.com/docs/api/skills-index.json";
pub const HERMES_INDEX_TTL_SECS: u64 = 6 * 3600;
const INDEX_ID_PREFIXES: [&str; 7] = [
    "skills-sh/",
    "skills.sh/",
    "official/",
    "github/",
    "clawhub/",
    "well-known:",
    "lobehub/",
];

pub struct HermesIndexSource {
    client: HubClient,
    github: GitHubSource,
    index_url: String,
    cache_file: Option<PathBuf>,
    ttl: Duration,
    loaded: Mutex<Option<Value>>,
}

impl HermesIndexSource {
    pub fn new(client: HubClient, github: GitHubSource, index_url: &str) -> Self {
        Self {
            client,
            github,
            index_url: index_url.trim().to_owned(),
            cache_file: None,
            ttl: Duration::from_secs(HERMES_INDEX_TTL_SECS),
            loaded: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn with_cache_file(mut self, path: Option<PathBuf>) -> Self {
        self.cache_file = path;
        self
    }

    #[must_use]
    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    pub fn index_url(&self) -> &str {
        &self.index_url
    }

    fn read_cache(path: &Path, max_age: Option<Duration>) -> Option<Value> {
        let metadata = fs::metadata(path).ok()?;
        if let Some(max_age) = max_age {
            let modified = metadata.modified().ok()?;
            let age = SystemTime::now().duration_since(modified).ok()?;
            if age > max_age {
                return None;
            }
        }
        let text = fs::read_to_string(path).ok()?;
        let parsed: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
        (parsed.is_object() && parsed.get("skills").is_some_and(Value::is_array)).then_some(parsed)
    }

    fn write_cache(&self, data: &Value) {
        let Some(path) = &self.cache_file else {
            return;
        };
        let Some(parent) = path.parent() else {
            return;
        };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        // Community text lives in the cache: keep ripgrep/.ignore-aware tools out of `.hub/`.
        if let Some(hub) = parent.parent() {
            let ignore = hub.join(".ignore");
            if !ignore.exists() {
                let _ = fs::write(ignore, "# Exclude hub internals from search tools\n*\n");
            }
        }
        let Ok(rendered) = serde_json::to_string(data) else {
            return;
        };
        let Ok(mut temp) = tempfile::NamedTempFile::new_in(parent) else {
            return;
        };
        use std::io::Write;
        if temp
            .write_all(rendered.as_bytes())
            .and_then(|()| temp.write_all(b"\n"))
            .is_ok()
        {
            let _ = temp.persist(path);
        }
    }

    fn load_index(&self) -> Option<Value> {
        if let Ok(guard) = self.loaded.lock()
            && let Some(cached) = guard.as_ref()
        {
            return Some(cached.clone());
        }
        if let Some(path) = &self.cache_file
            && let Some(cached) = Self::read_cache(path, Some(self.ttl))
        {
            if let Ok(mut guard) = self.loaded.lock() {
                *guard = Some(cached.clone());
            }
            return Some(cached);
        }
        let fetched = self
            .client
            .get_json(&self.index_url, &BTreeMap::new())
            .filter(|data| data.is_object() && data.get("skills").is_some_and(Value::is_array));
        if let Some(data) = fetched {
            self.write_cache(&data);
            if let Ok(mut guard) = self.loaded.lock() {
                *guard = Some(data.clone());
            }
            return Some(data);
        }
        let stale = self
            .cache_file
            .as_ref()
            .and_then(|path| Self::read_cache(path, None));
        if let Some(stale) = stale {
            if let Ok(mut guard) = self.loaded.lock() {
                *guard = Some(stale.clone());
            }
            return Some(stale);
        }
        None
    }

    fn skills(&self) -> Vec<Value> {
        self.load_index()
            .and_then(|index| index.get("skills").and_then(Value::as_array).cloned())
            .unwrap_or_default()
    }

    fn entry_provider(entry: &Value) -> String {
        entry
            .get("extra")
            .and_then(Value::as_object)
            .and_then(|extra| extra.get("provider"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase()
    }

    fn string(entry: &Value, key: &str) -> String {
        entry
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    }

    fn to_meta(entry: &Value) -> SkillMeta {
        let tags = entry
            .get("tags")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| match item {
                        Value::String(text) => Some(text.clone()),
                        Value::Number(number) => Some(number.to_string()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let extra = entry
            .get("extra")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let repo = entry
            .get("repo")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let path = entry
            .get("path")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let source = entry
            .get("source")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("hermes-index")
            .to_owned();
        SkillMeta {
            name: Self::string(entry, "name"),
            description: Self::string(entry, "description"),
            source,
            identifier: Self::string(entry, "identifier"),
            trust_level: entry
                .get("trust_level")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or("community")
                .to_owned(),
            repo,
            path,
            tags,
            extra,
        }
    }

    fn find_entry(&self, identifier: &str) -> Option<Value> {
        let skills = self.skills();
        if let Some(exact) = skills
            .iter()
            .find(|entry| entry.get("identifier").and_then(Value::as_str) == Some(identifier))
        {
            return Some(exact.clone());
        }
        let stripped = |value: &str| -> String {
            INDEX_ID_PREFIXES
                .iter()
                .find_map(|prefix| value.strip_prefix(prefix))
                .unwrap_or(value)
                .to_owned()
        };
        let normalized = stripped(identifier);
        skills
            .iter()
            .find(|entry| {
                entry
                    .get("identifier")
                    .and_then(Value::as_str)
                    .is_some_and(|value| stripped(value) == normalized)
            })
            .cloned()
    }
}

impl SkillSource for HermesIndexSource {
    fn source_id(&self) -> &str {
        "hermes-index"
    }

    fn is_available(&self) -> bool {
        !self.skills().is_empty()
    }

    fn is_rate_limited(&self) -> bool {
        SkillSource::is_rate_limited(&self.github)
    }

    fn rejected_credentials(&self) -> Vec<String> {
        SkillSource::rejected_credentials(&self.github)
    }

    fn search(&self, query: &str, limit: usize) -> Vec<SkillMeta> {
        self.search_with_provider(query, limit, "")
    }

    fn search_with_provider(
        &self,
        query: &str,
        limit: usize,
        provider_filter: &str,
    ) -> Vec<SkillMeta> {
        let skills = self.skills();
        let want = provider_filter.trim().to_lowercase();
        let entries: Vec<(usize, &Value)> = skills
            .iter()
            .enumerate()
            .filter(|(_, entry)| want.is_empty() || Self::entry_provider(entry) == want)
            .collect();
        if entries.is_empty() {
            return Vec::new();
        }
        let limit = limit.max(1);
        if query.trim().is_empty() {
            return entries
                .iter()
                .take(limit)
                .map(|(_, entry)| Self::to_meta(entry))
                .collect();
        }
        let query_lower = query.trim().to_lowercase();
        let mut scored: Vec<(usize, usize, SkillMeta)> = Vec::new();
        for (index, entry) in entries {
            let name = Self::string(entry, "name").to_lowercase();
            let provider = Self::entry_provider(entry);
            let tags = entry
                .get("tags")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_lowercase)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            let identifier = Self::string(entry, "identifier").to_lowercase();
            let description = Self::string(entry, "description").to_lowercase();
            let haystack = format!("{name} {description} {tags} {identifier} {provider}");
            if !haystack.contains(&query_lower) {
                continue;
            }
            let rank = if name == query_lower {
                0
            } else if name.starts_with(&query_lower) {
                1
            } else if provider == query_lower {
                2
            } else if name.split_whitespace().any(|word| word == query_lower)
                || provider.split_whitespace().any(|word| word == query_lower)
            {
                3
            } else if name.contains(&query_lower) {
                4
            } else {
                5
            };
            scored.push((rank, index, Self::to_meta(entry)));
        }
        scored.sort_by_key(|(rank, index, _)| (*rank, *index));
        scored
            .into_iter()
            .take(limit)
            .map(|(_, _, meta)| meta)
            .collect()
    }

    fn inspect(&self, identifier: &str) -> Option<SkillMeta> {
        self.find_entry(identifier)
            .map(|entry| Self::to_meta(&entry))
    }

    fn fetch(&self, identifier: &str) -> Option<SkillBundle> {
        let entry = self.find_entry(identifier)?;
        let repo = Self::string(&entry, "repo");
        let path = Self::string(&entry, "path");
        let slug = path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or("")
            .to_owned();
        let source = entry
            .get("source")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("hermes-index")
            .to_owned();
        let skills_sh = matches!(source.as_str(), "skills.sh" | "skills-sh");
        let mut candidates = Vec::new();
        if let Some(resolved) = entry
            .get("resolved_github_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            candidates.push(resolved.to_owned());
        }
        if !repo.is_empty() && !path.is_empty() {
            candidates.push(format!("{repo}/{path}"));
        }
        let mut bundle = None;
        for candidate in candidates {
            if let Some(found) = self.github.fetch(&candidate) {
                bundle = Some(found);
                break;
            }
        }
        if bundle.is_none() && skills_sh && !repo.is_empty() && !slug.is_empty() {
            let found = self
                .github
                .find_skill_in_repo_tree(&repo, &slug)
                .or_else(|| self.github.find_repo_root_skill(&repo));
            if let Some(found) = found {
                bundle = self.github.fetch(&found);
            }
        }
        let mut bundle = bundle?;
        if skills_sh && bundle.name == "skills" {
            bundle.name = slug;
        }
        bundle.source = source.clone();
        bundle.identifier = identifier.to_owned();
        if source == "official" && !repo.is_empty() && repo != "NousResearch/hermes-agent" {
            let mut metadata = bundle.metadata_object();
            metadata.insert("upstream_repo".into(), json!(repo));
            metadata.insert("upstream_path".into(), json!(path));
            bundle.metadata = Value::Object(metadata);
        }
        Some(bundle)
    }

    fn trust_level_for(&self, identifier: &str) -> String {
        self.find_entry(identifier)
            .and_then(|entry| {
                entry
                    .get("trust_level")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "community".to_owned())
    }
}
