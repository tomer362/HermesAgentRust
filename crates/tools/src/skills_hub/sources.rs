//! Remote Skills Hub adapters: official optional skills, GitHub, skills.sh, ClawHub and direct
//! URLs (`tools/skills_hub_{official,github,skillssh,clawhub,sources}.py`).
//!
//! Every network call goes through [`GuardedClient`] (SSRF/policy checks on each hop, credential
//! containment); no real network is used by tests, which inject a fake or loopback client.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::cache::IndexCache;
use super::github_auth::GitHubAuth;
use super::http::{HubClient, encode_path, parse_retry_after_seconds};
use super::{read_bundle_dir, validate_bundle_rel_path, validate_skill_name};

type LoadedSkill = (String, String, Map<String, Value>, Option<String>);

#[derive(Clone, Debug, PartialEq)]
pub struct SkillMeta {
    pub name: String,
    pub description: String,
    pub source: String,
    pub identifier: String,
    pub trust_level: String,
    pub repo: Option<String>,
    pub path: Option<String>,
    pub tags: Vec<String>,
    pub extra: Map<String, Value>,
}

impl SkillMeta {
    pub fn to_row(&self) -> Value {
        let mut row = Map::new();
        row.insert("name".into(), json!(self.name));
        row.insert("description".into(), json!(self.description));
        row.insert("source".into(), json!(self.source));
        row.insert("identifier".into(), json!(self.identifier));
        row.insert("trust_level".into(), json!(self.trust_level));
        if !self.tags.is_empty() {
            row.insert("tags".into(), json!(self.tags));
        }
        if !self.extra.is_empty() {
            row.insert("extra".into(), Value::Object(self.extra.clone()));
        }
        Value::Object(row)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SkillBundle {
    pub name: String,
    pub files: BTreeMap<String, Vec<u8>>,
    pub source: String,
    pub identifier: String,
    pub trust_level: String,
    pub metadata: Value,
}

impl SkillBundle {
    pub fn metadata_object(&self) -> Map<String, Value> {
        self.metadata.as_object().cloned().unwrap_or_default()
    }

    pub fn content_hash(&self) -> String {
        super::bundle_content_hash(&self.files)
    }
}

pub trait SkillSource: Send + Sync {
    fn source_id(&self) -> &str;

    fn search(&self, query: &str, limit: usize) -> Vec<SkillMeta>;

    /// Search narrowed to a provider label (e.g. `nvidia`); sources mixing providers override
    /// this to filter before their top-N cut.
    fn search_with_provider(
        &self,
        query: &str,
        limit: usize,
        provider_filter: &str,
    ) -> Vec<SkillMeta> {
        let _ = provider_filter;
        self.search(query, limit)
    }

    fn inspect(&self, identifier: &str) -> Option<SkillMeta>;

    fn fetch(&self, identifier: &str) -> Option<SkillBundle>;

    /// Best-effort batch owner enrichment for adapters whose listing API omits it (ClawHub).
    fn enrich_owners(&self, _skills: &mut [SkillMeta], _budget: Option<Duration>) -> usize {
        0
    }

    fn current_revision(&self, _identifier: &str) -> String {
        String::new()
    }

    fn trust_level_for(&self, identifier: &str) -> String {
        let _ = identifier;
        "community".to_owned()
    }

    /// Whether the source has a usable catalog/index right now (centralized Hermes index).
    fn is_available(&self) -> bool {
        true
    }

    /// Whether the adapter hit a terminal upstream rate limit during this instance's work.
    fn is_rate_limited(&self) -> bool {
        false
    }

    /// Human labels for credentials the adapter's auth chain rejected with 401.
    fn rejected_credentials(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Best available human-facing immutable-source provenance URL for a bundle
/// (`tools/skills_hub_models.py::source_url_for_bundle`).
pub fn source_url_for_bundle(bundle: &SkillBundle) -> String {
    if let Some(explicit) = bundle.metadata_object().iter().find_map(|(key, value)| {
        matches!(key.as_str(), "source_url" | "url")
            .then(|| value.as_str())
            .flatten()
            .filter(|text| !text.is_empty())
    }) {
        return explicit.to_owned();
    }
    if bundle.source == "github" {
        let parts: Vec<&str> = bundle.identifier.splitn(3, '/').collect();
        if parts.len() >= 2 {
            let suffix = if parts.len() == 3 {
                format!("/tree/main/{}", parts[2])
            } else {
                String::new()
            };
            return format!("https://github.com/{}/{}{suffix}", parts[0], parts[1]);
        }
    }
    bundle.identifier.clone()
}

pub fn matches_query(query_lower: &str, meta: &SkillMeta) -> bool {
    if query_lower.is_empty() {
        return true;
    }
    let haystack = format!(
        "{} {} {} {}",
        meta.name,
        meta.description,
        meta.tags.join(" "),
        meta.identifier
    )
    .to_lowercase();
    haystack.contains(query_lower)
}

pub fn dedupe_by_trust<'a>(items: impl IntoIterator<Item = &'a SkillMeta>) -> Vec<SkillMeta> {
    let rank = |trust: &str| match trust {
        "builtin" => 2,
        "trusted" => 1,
        _ => 0,
    };
    let mut order: Vec<String> = Vec::new();
    let mut seen: BTreeMap<String, SkillMeta> = BTreeMap::new();
    for meta in items {
        match seen.get(&meta.identifier) {
            Some(existing) => {
                if rank(&meta.trust_level) > rank(&existing.trust_level) {
                    seen.insert(meta.identifier.clone(), meta.clone());
                }
            }
            None => {
                order.push(meta.identifier.clone());
                seen.insert(meta.identifier.clone(), meta.clone());
            }
        }
    }
    order
        .into_iter()
        .filter_map(|id| seen.remove(&id))
        .collect()
}

pub fn parse_frontmatter(content: &str) -> Map<String, Value> {
    let content = content.trim_start_matches('\u{feff}');
    let Some(rest) = content.strip_prefix("---") else {
        return Map::new();
    };
    let Some(fence) = rest.find("\n---") else {
        return Map::new();
    };
    let yaml = &rest[..fence];
    match crate::skills_tool::yaml_to_json(yaml) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

pub fn frontmatter_tags(frontmatter: &Map<String, Value>) -> Vec<String> {
    let hermes = frontmatter
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|metadata| metadata.get("hermes"))
        .and_then(Value::as_object);
    let raw = hermes
        .and_then(|hermes| hermes.get("tags"))
        .or_else(|| frontmatter.get("tags"));
    match raw {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .collect(),
        Some(Value::String(text)) => text
            .trim_matches(['[', ']'])
            .split(',')
            .map(|tag| tag.trim().trim_matches(['\'', '"']).to_owned())
            .filter(|tag| !tag.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

pub fn frontmatter_string(frontmatter: &Map<String, Value>, key: &str) -> Option<String> {
    match frontmatter.get(key) {
        Some(Value::String(text)) if !text.trim().is_empty() => Some(text.trim().to_owned()),
        Some(Value::Number(number)) => Some(number.to_string()),
        _ => None,
    }
}

fn skip_bundle_file(rel_path: &str) -> bool {
    let base = rel_path.rsplit('/').next().unwrap_or(rel_path);
    base.starts_with('.')
        || base.ends_with(".pyc")
        || rel_path.split('/').any(|part| part == "__pycache__")
}

fn split_repo_id(identifier: &str) -> Option<(String, String)> {
    let mut parts = identifier.splitn(3, '/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    let path = parts.next().unwrap_or("").trim_matches('/').to_owned();
    Some((format!("{owner}/{repo}"), path))
}

// ── Official optional skills ─────────────────────────────────────────────────────────────────

pub struct OfficialSource {
    optional_dir: PathBuf,
    github: Option<GitHubSource>,
}

impl OfficialSource {
    pub fn new(optional_dir: PathBuf, github: Option<GitHubSource>) -> Self {
        Self {
            optional_dir,
            github,
        }
    }

    fn rel(identifier: &str) -> String {
        identifier
            .strip_prefix("official/")
            .unwrap_or(identifier)
            .trim_matches('/')
            .to_owned()
    }

    fn scan_all(&self) -> Vec<(String, PathBuf)> {
        let mut found = Vec::new();
        if !self.optional_dir.is_dir() {
            return found;
        }
        let mut stack = vec![(self.optional_dir.clone(), 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            if depth > 8 {
                continue;
            }
            if dir.join("SKILL.md").is_file() {
                if let Ok(relative) = dir.strip_prefix(&self.optional_dir) {
                    let rel = relative.to_string_lossy().replace('\\', "/");
                    if !rel.is_empty() {
                        found.push((rel, dir));
                    }
                }
                continue;
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            let mut items: Vec<_> = entries.flatten().collect();
            items.sort_by_key(|entry| entry.file_name());
            for entry in items {
                let name = entry.file_name().to_string_lossy().into_owned();
                if super::super::skills_sync::TRANSIENT_DIRS.contains(&name.as_str())
                    || name.starts_with('.')
                {
                    continue;
                }
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() && !kind.is_symlink() {
                    stack.push((entry.path(), depth + 1));
                }
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found
    }

    fn upstream_pointer(frontmatter: &Map<String, Value>) -> Option<(String, String)> {
        let hermes = frontmatter
            .get("metadata")?
            .as_object()?
            .get("hermes")?
            .as_object()?;
        let upstream = hermes.get("upstream")?.as_object()?;
        let repo = upstream
            .get("repo")?
            .as_str()?
            .trim()
            .trim_matches('/')
            .to_owned();
        let path = upstream
            .get("path")?
            .as_str()?
            .trim()
            .trim_matches('/')
            .to_owned();
        if repo.is_empty()
            || repo.matches('/').count() != 1
            || path.is_empty()
            || path.contains("..")
        {
            return None;
        }
        Some((repo, path))
    }

    fn meta_for(&self, rel_dir: &str, dir: &Path) -> Option<SkillMeta> {
        let text = fs::read_to_string(dir.join("SKILL.md"))
            .ok()
            .unwrap_or_default();
        let frontmatter = parse_frontmatter(&text);
        let fallback = dir.file_name()?.to_string_lossy().into_owned();
        let name = frontmatter_string(&frontmatter, "name").unwrap_or(fallback);
        let description = frontmatter_string(&frontmatter, "description")
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect();
        let upstream = Self::upstream_pointer(&frontmatter);
        let mut extra = Map::new();
        if let Some((repo, path)) = &upstream {
            extra.insert("upstream_repo".into(), json!(repo));
            extra.insert("upstream_path".into(), json!(path));
        }
        Some(SkillMeta {
            name,
            description,
            source: "official".into(),
            identifier: format!("official/{rel_dir}"),
            trust_level: if upstream.is_some() {
                "trusted"
            } else {
                "builtin"
            }
            .into(),
            repo: Some(
                upstream
                    .as_ref()
                    .map(|(repo, _)| repo.clone())
                    .unwrap_or_else(|| "NousResearch/hermes-agent".to_owned()),
            ),
            path: Some(if let Some((_, path)) = &upstream {
                path.clone()
            } else {
                format!("optional-skills/{rel_dir}")
            }),
            tags: frontmatter_tags(&frontmatter),
            extra,
        })
    }

    fn find_by_name(&self, name: &str) -> Option<(String, PathBuf)> {
        self.scan_all()
            .into_iter()
            .find(|(_, dir)| dir.file_name().and_then(|value| value.to_str()) == Some(name))
    }
}

impl SkillSource for OfficialSource {
    fn source_id(&self) -> &str {
        "official"
    }

    fn search(&self, query: &str, limit: usize) -> Vec<SkillMeta> {
        let query = query.to_lowercase();
        let mut results = Vec::new();
        for (rel, dir) in self.scan_all() {
            let Some(meta) = self.meta_for(&rel, &dir) else {
                continue;
            };
            if matches_query(&query, &meta) {
                results.push(meta);
            }
            if results.len() >= limit {
                break;
            }
        }
        results
    }

    fn inspect(&self, identifier: &str) -> Option<SkillMeta> {
        let rel = Self::rel(identifier);
        let name = rel.rsplit('/').next().unwrap_or(&rel);
        let (rel_dir, dir) = if !rel.is_empty() && !rel.contains("..") {
            let candidate = self.optional_dir.join(&rel);
            if candidate.join("SKILL.md").is_file() {
                (rel.clone(), candidate)
            } else {
                self.find_by_name(name)?
            }
        } else {
            return None;
        };
        self.meta_for(&rel_dir, &dir)
    }

    fn fetch(&self, identifier: &str) -> Option<SkillBundle> {
        let rel = Self::rel(identifier);
        if rel.contains("..") || rel.starts_with('/') {
            return None;
        }
        let root = fs::canonicalize(&self.optional_dir).ok()?;
        let candidate = self.optional_dir.join(&rel);
        let resolved = fs::canonicalize(&candidate).ok();
        let (rel_dir, skill_dir) = if let Some(resolved) = resolved.filter(|path| {
            path.is_dir() && path.starts_with(&root) && path.join("SKILL.md").is_file()
        }) {
            let rel_dir = resolved
                .strip_prefix(&root)
                .ok()?
                .to_string_lossy()
                .replace('\\', "/");
            (rel_dir, resolved)
        } else {
            self.find_by_name(rel.rsplit('/').next().unwrap_or(&rel))?
        };
        let skill_md = fs::read_to_string(skill_dir.join("SKILL.md")).unwrap_or_default();
        let frontmatter = parse_frontmatter(&skill_md);
        if let Some((repo, path)) = Self::upstream_pointer(&frontmatter) {
            let github = self.github.as_ref()?;
            let bundle = github.fetch(&format!("{repo}/{path}"))?;
            let mut metadata = bundle.metadata_object();
            metadata.insert("upstream_repo".into(), json!(repo));
            metadata.insert("upstream_path".into(), json!(path));
            return Some(SkillBundle {
                name: bundle.name,
                files: bundle.files,
                source: "official".into(),
                identifier: format!("official/{rel_dir}"),
                trust_level: "trusted".into(),
                metadata: Value::Object(metadata),
            });
        }
        let files = read_bundle_dir(&skill_dir).ok()?;
        if !files.contains_key("SKILL.md") {
            return None;
        }
        let raw_name = frontmatter_string(&frontmatter, "name").unwrap_or_else(|| {
            skill_dir
                .file_name()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_else(|| "skill".to_owned())
        });
        let name = validate_skill_name(&raw_name).ok()?;
        Some(SkillBundle {
            name,
            files,
            source: "official".into(),
            identifier: format!("official/{rel_dir}"),
            trust_level: "builtin".into(),
            metadata: json!({"source_url": format!("https://github.com/NousResearch/hermes-agent/tree/main/optional-skills/{rel_dir}")}),
        })
    }

    fn trust_level_for(&self, identifier: &str) -> String {
        self.inspect(identifier)
            .map(|meta| meta.trust_level)
            .unwrap_or_else(|| "builtin".to_owned())
    }
}

// ── GitHub ───────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitHubTap {
    pub repo: String,
    pub path: String,
    pub bucket: Option<String>,
}

pub fn github_provider_for(repo: &str) -> Option<&'static str> {
    match repo.trim().to_ascii_lowercase().as_str() {
        "openai/skills" => Some("OpenAI"),
        "anthropics/skills" => Some("Anthropic"),
        "huggingface/skills" => Some("HuggingFace"),
        "nvidia/skills" => Some("NVIDIA"),
        "voltagent/awesome-agent-skills" => Some("VoltAgent"),
        "garrytan/gstack" => Some("gstack"),
        "minimax-ai/cli" => Some("MiniMax"),
        "wandb/skills" => Some("Weights & Biases"),
        "qdrant/skills" => Some("Qdrant"),
        "pinecone-io/skills" => Some("Pinecone"),
        "makenotion/skills" => Some("Notion"),
        "airtable/skills" => Some("Airtable"),
        "shopify/shopify-ai-toolkit" => Some("Shopify"),
        _ => None,
    }
}

pub fn default_github_taps() -> Vec<GitHubTap> {
    let taps = [
        ("openai/skills", "skills/.curated/"),
        ("openai/skills", "skills/.system/"),
        ("anthropics/skills", "skills/"),
        ("huggingface/skills", "skills/"),
        ("NVIDIA/skills", "skills/"),
        ("wandb/skills", "skills/"),
        ("qdrant/skills", "skills/"),
        ("pinecone-io/skills", "skills/"),
        ("makenotion/skills", "skills/"),
        ("Airtable/skills", "plugins/airtable/skills/"),
        ("Shopify/Shopify-AI-Toolkit", "skills/"),
        ("garrytan/gstack", ""),
    ];
    let mut taps: Vec<GitHubTap> = taps
        .iter()
        .map(|(repo, path)| GitHubTap {
            repo: (*repo).to_owned(),
            path: (*path).to_owned(),
            bucket: None,
        })
        .collect();
    taps.push(GitHubTap {
        repo: "K-Dense-AI/scientific-agent-skills".into(),
        path: "skills/".into(),
        bucket: Some("science".into()),
    });
    for category in [
        "biology",
        "chemistry",
        "cloud-compute",
        "coding",
        "data-engineering",
        "databases",
        "document-parsing",
        "llm-tools",
        "ml-inference",
        "ml-training",
        "other",
        "physics",
        "quantum",
        "research",
        "scholar-evaluation",
        "visualization",
        "writing",
    ] {
        taps.push(GitHubTap {
            repo: "synthetic-sciences/openscience".into(),
            path: format!("backend/cli/skills/{category}/"),
            bucket: Some("science".into()),
        });
    }
    taps
}

/// Disk-cache key for one tap's skill listing (`tools/skills_hub_github.py::_tap_cache_key`).
pub fn tap_cache_key(repo: &str, path: &str, bucket: Option<&str>) -> String {
    format!("{repo}_{path}_{}", bucket.unwrap_or(""))
        .replace('/', "_")
        .replace(' ', "_")
}

type GroupingMap = BTreeMap<String, String>;
type GroupingCache = Arc<Mutex<BTreeMap<String, Option<GroupingMap>>>>;

#[derive(Clone)]
pub struct GitHubSource {
    client: HubClient,
    auth: GitHubAuth,
    api_base: String,
    raw_base: String,
    taps: Vec<GitHubTap>,
    cache: Option<IndexCache>,
    skillsh_groupings: GroupingCache,
    rate_limited: Arc<AtomicBool>,
    raw_unusable: Arc<AtomicBool>,
    sleep: Arc<dyn Fn(Duration) + Send + Sync>,
    now: Arc<dyn Fn() -> f64 + Send + Sync>,
}

impl GitHubSource {
    pub fn new(client: HubClient) -> Self {
        let auth = GitHubAuth::new(client.clone());
        Self {
            client,
            auth,
            api_base: "https://api.github.com".into(),
            raw_base: "https://raw.githubusercontent.com".into(),
            taps: default_github_taps(),
            cache: None,
            skillsh_groupings: Arc::new(Mutex::new(BTreeMap::new())),
            rate_limited: Arc::new(AtomicBool::new(false)),
            raw_unusable: Arc::new(AtomicBool::new(false)),
            sleep: Arc::new(|duration: Duration| std::thread::sleep(duration)),
            now: Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_secs_f64())
                    .unwrap_or(0.0)
            }),
        }
    }

    #[must_use]
    pub fn with_bases(mut self, api_base: &str, raw_base: &str) -> Self {
        self.api_base = api_base.trim_end_matches('/').to_owned();
        self.raw_base = raw_base.trim_end_matches('/').to_owned();
        self.auth = self.auth.with_app_api_base(&self.api_base);
        self
    }

    #[must_use]
    pub fn with_token(mut self, token: Option<String>) -> Self {
        if let Some(token) = token.filter(|value| !value.trim().is_empty()) {
            self.auth = self.auth.with_pat_token(Some(token));
        }
        self
    }

    /// Replace the credential chain resolver (tests/tooling).
    #[must_use]
    pub fn with_auth(mut self, auth: GitHubAuth) -> Self {
        self.auth = auth;
        self
    }

    /// The active credential resolver (`rejected()` exposes 401 credential labels for CLI callers).
    pub fn auth(&self) -> GitHubAuth {
        self.auth.clone()
    }

    #[must_use]
    pub fn with_taps(mut self, taps: Vec<GitHubTap>) -> Self {
        self.taps = taps;
        self
    }

    /// Shared index cache for tap listings (`_cached_metas` / `_cache_metas`).
    #[must_use]
    pub fn with_cache(mut self, cache: Option<IndexCache>) -> Self {
        self.cache = cache;
        self
    }

    /// Replace the retry sleeper (tests inject a recording/no-op closure; production sleeps).
    #[must_use]
    pub fn with_sleep(mut self, sleep: impl Fn(Duration) + Send + Sync + 'static) -> Self {
        self.sleep = Arc::new(sleep);
        self
    }

    /// Replace the wall clock used for `X-RateLimit-Reset` arithmetic (tests inject a fixed clock).
    #[must_use]
    pub fn with_now(mut self, now: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        self.now = Arc::new(now);
        self
    }

    fn sleep_for(&self, delay: Duration) {
        (self.sleep)(delay);
    }

    /// Whether the GitHub API rate limit was exhausted terminally during operations.
    pub fn is_rate_limited(&self) -> bool {
        self.rate_limited.load(Ordering::SeqCst)
    }

    fn api_url(&self, path: &str) -> String {
        format!("{}/{}", self.api_base, path.trim_start_matches('/'))
    }

    fn cached_metas(&self, key: &str) -> Option<Vec<SkillMeta>> {
        let cache = self.cache.as_ref()?;
        let data = cache.read_json(key)?;
        let items = data.as_array()?;
        Some(items.iter().filter_map(meta_from_cache_json).collect())
    }

    fn cache_metas(&self, key: &str, metas: &[SkillMeta]) {
        let Some(cache) = self.cache.as_ref() else {
            return;
        };
        let rows: Vec<Value> = metas.iter().map(meta_to_cache_json).collect();
        cache.write_json(key, &Value::Array(rows));
    }

    fn is_rate_limit_response(response: &super::http::HttpResponse) -> bool {
        response.status == 429
            || (response.status == 403
                && response
                    .header("x-ratelimit-remaining")
                    .is_some_and(|value| value.trim() == "0"))
    }

    /// One credential's API GET with bounded retry/backoff on rate limits, 5xx and transport
    /// errors (`GitHubSource._github_get`): 3 attempts, `Retry-After` /
    /// `X-RateLimit-Reset` capped at 60s, exponential backoff capped at 30s. Terminal rate-limit
    /// exhaustion sets `rate_limited` so callers can surface a hint.
    fn get_api_with_retry(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
    ) -> Option<super::http::HttpResponse> {
        const MAX_ATTEMPTS: usize = 3;
        let mut backoff = 1.0_f64;
        let mut last_response = None;
        for attempt in 0..MAX_ATTEMPTS {
            let last_attempt = attempt + 1 >= MAX_ATTEMPTS;
            let mut wait = backoff;
            let response = self.client.get(url, headers)?;
            last_response = Some(response.clone());
            if response.status == 200 || response.status == 401 {
                return Some(response);
            }
            if response.status == 403 || response.status == 429 {
                let limited = Self::is_rate_limit_response(&response);
                if !limited || last_attempt {
                    if limited {
                        self.rate_limited.store(true, Ordering::SeqCst);
                    }
                    return Some(response);
                }
                let retry_after = parse_retry_after_seconds(&response.headers);
                if let Some(seconds) = retry_after {
                    wait = seconds.min(60.0);
                } else if let Some(reset) = response
                    .header("x-ratelimit-reset")
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .and_then(|value| value.parse::<f64>().ok())
                {
                    let delta = reset - (self.now)();
                    if delta > 0.0 && delta <= 60.0 {
                        wait = delta;
                    }
                }
            } else if !(500..600).contains(&response.status) || last_attempt {
                return Some(response);
            }
            self.sleep_for(Duration::from_secs_f64(wait.max(0.0)));
            backoff = (backoff * 2.0).min(30.0);
        }
        last_response
    }

    /// GitHub API GET with 401 credential rejection/retry and rate-limit/transient backoff.
    fn get_api_response(
        &self,
        path: &str,
        query: &[(&str, &str)],
        accept: &str,
    ) -> Option<super::http::HttpResponse> {
        let base = self.api_url(path);
        let url = super::http::with_query(&base, query)?;
        for _ in 0..4 {
            let headers = self.auth.headers(accept);
            let response = self.get_api_with_retry(&url, &headers)?;
            if response.status == 401
                && let Some(sent) = headers.get("Authorization")
            {
                let token = sent.split_once(' ').map(|(_, token)| token).unwrap_or(sent);
                self.auth.reject(token);
                continue;
            }
            return Some(response);
        }
        None
    }

    fn get_json(&self, path: &str, query: &[(&str, &str)]) -> Option<Value> {
        let response = self.get_api_response(path, query, "application/vnd.github.v3+json")?;
        (response.status == 200).then(|| response.json()).flatten()
    }

    fn fetch_file_bytes(&self, repo: &str, path: &str, ref_value: Option<&str>) -> Option<Vec<u8>> {
        if let Some(reference) = ref_value.filter(|value| !value.is_empty())
            && !self.raw_unusable.load(Ordering::SeqCst)
        {
            let raw_url = format!(
                "{}/{}/{}/{}",
                self.raw_base,
                repo,
                reference,
                encode_path(path)
            );
            match self.client.get(&raw_url, &BTreeMap::new()) {
                Some(response) if response.status == 200 => return Some(response.body),
                None => self.raw_unusable.store(true, Ordering::SeqCst),
                Some(_) => {}
            }
        }
        let query: Vec<(&str, &str)> = ref_value
            .map(|value| vec![("ref", value)])
            .unwrap_or_default();
        let path = format!("repos/{repo}/contents/{}", encode_path(path));
        let response = self.get_api_response(&path, &query, "application/vnd.github.v3.raw")?;
        (response.status == 200).then_some(response.body)
    }

    fn repo_tree(&self, repo: &str) -> Option<(String, Vec<Value>, String)> {
        let info = self.get_json(&format!("repos/{repo}"), &[])?;
        let branch = info
            .get("default_branch")
            .and_then(Value::as_str)
            .unwrap_or("main")
            .to_owned();
        let tree = self.get_json(
            &format!("repos/{repo}/git/trees/{branch}"),
            &[("recursive", "1")],
        )?;
        if tree.get("truncated").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let entries = tree
            .get("tree")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let sha = tree
            .get("sha")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        Some((branch, entries, sha))
    }

    /// Parse a repo-root `skills.sh.json` grouping sidecar into `{skill_name: title}`;
    /// `None` when absent/unusable. First grouping wins.
    pub fn parse_skillsh_groupings(content: &str) -> Option<GroupingMap> {
        let data: Value = serde_json::from_str(content).ok()?;
        let groupings = data.as_object()?.get("groupings")?.as_array()?;
        let mut mapping = BTreeMap::new();
        for group in groupings {
            let Some(group) = group.as_object() else {
                continue;
            };
            let Some(title) = group.get("title").and_then(Value::as_str) else {
                continue;
            };
            let Some(members) = group.get("skills").and_then(Value::as_array) else {
                continue;
            };
            for member in members {
                if let Some(member) = member.as_str().filter(|member| !member.is_empty()) {
                    mapping
                        .entry(member.to_owned())
                        .or_insert_with(|| title.to_owned());
                }
            }
        }
        Some(mapping)
    }

    fn get_skillsh_groupings(&self, repo: &str) -> Option<GroupingMap> {
        if let Ok(cache) = self.skillsh_groupings.lock()
            && let Some(cached) = cache.get(repo)
        {
            return cached.clone();
        }
        let value = self
            .fetch_file_bytes(repo, "skills.sh.json", None)
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|text| Self::parse_skillsh_groupings(&text));
        if let Ok(mut cache) = self.skillsh_groupings.lock() {
            cache.insert(repo.to_owned(), value.clone());
        }
        value
    }

    fn skill_file_path(skill_path: &str, filename: &str) -> String {
        if skill_path.is_empty() {
            filename.to_owned()
        } else {
            format!("{skill_path}/{filename}")
        }
    }

    /// List every skill directory under a tap path, served from the shared disk cache when
    /// present. Stamps `skills.sh.json` groupings (preferred) or the tap-level `bucket` onto
    /// `extra.category`.
    pub fn list_skills_in_repo(
        &self,
        repo: &str,
        path: &str,
        bucket: Option<&str>,
    ) -> Vec<SkillMeta> {
        let cache_key = tap_cache_key(repo, path, bucket);
        if let Some(cached) = self.cached_metas(&cache_key) {
            return cached;
        }
        let prefix = path.trim_matches('/');
        let contents_path = if prefix.is_empty() {
            format!("repos/{repo}/contents/")
        } else {
            format!("repos/{repo}/contents/{prefix}")
        };
        let Some(entries) = self.get_json(&contents_path, &[]) else {
            return Vec::new();
        };
        let Some(entries) = entries.as_array() else {
            return Vec::new();
        };
        let groupings = self.get_skillsh_groupings(repo);
        let mut skills = Vec::new();
        for entry in entries {
            if entry.get("type").and_then(Value::as_str) != Some("dir") {
                continue;
            }
            let Some(name) = entry.get("name").and_then(Value::as_str) else {
                continue;
            };
            if name.starts_with('.') || name.starts_with('_') {
                continue;
            }
            let identifier = if prefix.is_empty() {
                format!("{repo}/{name}")
            } else {
                format!("{repo}/{prefix}/{name}")
            };
            let Some(mut meta) = self.inspect(&identifier) else {
                continue;
            };
            let category = groupings
                .as_ref()
                .and_then(|mapping| {
                    mapping
                        .get(&meta.name)
                        .or_else(|| mapping.get(name))
                        .cloned()
                })
                .or_else(|| bucket.map(str::to_owned));
            if let Some(category) = category {
                meta.extra.insert("category".into(), json!(category));
            }
            skills.push(meta);
        }
        self.cache_metas(&cache_key, &skills);
        skills
    }

    pub(crate) fn find_skill_in_repo_tree(&self, repo: &str, skill_name: &str) -> Option<String> {
        let (_, entries, _) = self.repo_tree(repo)?;
        let suffix = format!("/{skill_name}/SKILL.md");
        let mut skill_dirs = Vec::new();
        for entry in entries {
            if entry.get("type").and_then(Value::as_str) != Some("blob")
                || entry.get("mode").and_then(Value::as_str) == Some("120000")
            {
                continue;
            }
            let Some(path) = entry.get("path").and_then(Value::as_str) else {
                continue;
            };
            if !(path == "SKILL.md" || path.ends_with("/SKILL.md")) {
                continue;
            }
            if path.ends_with(&suffix) {
                return Some(format!(
                    "{repo}/{}",
                    &path[..path.len() - "/SKILL.md".len()]
                ));
            }
            if let Some(dir) = path.strip_suffix("/SKILL.md") {
                skill_dirs.push(dir.to_owned());
            }
        }
        if skill_dirs.len() == 1
            && matches!(
                skill_dirs[0].as_str(),
                "skills" | ".agents/skills" | ".claude/skills"
            )
        {
            return Some(format!("{repo}/{}", skill_dirs[0]));
        }
        None
    }

    pub(crate) fn find_repo_root_skill(&self, repo: &str) -> Option<String> {
        let (_, entries, _) = self.repo_tree(repo)?;
        let skill_mds: Vec<String> = entries
            .iter()
            .filter(|entry| {
                entry.get("type").and_then(Value::as_str) == Some("blob")
                    && entry.get("mode").and_then(Value::as_str) != Some("120000")
            })
            .filter_map(|entry| entry.get("path").and_then(Value::as_str))
            .filter(|path| *path == "SKILL.md" || path.ends_with("/SKILL.md"))
            .map(str::to_owned)
            .collect();
        (skill_mds == ["SKILL.md"]).then(|| format!("{repo}/"))
    }

    pub fn read_skill_md(&self, identifier: &str) -> Option<String> {
        let (repo, path) = split_repo_id(identifier)?;
        let bytes =
            self.fetch_file_bytes(&repo, &Self::skill_file_path(&path, "SKILL.md"), None)?;
        String::from_utf8(bytes).ok()
    }
}

impl SkillSource for GitHubSource {
    fn source_id(&self) -> &str {
        "github"
    }

    fn trust_level_for(&self, identifier: &str) -> String {
        crate::skills_guard::resolve_trust_level(identifier).to_owned()
    }

    fn is_rate_limited(&self) -> bool {
        GitHubSource::is_rate_limited(self)
    }

    fn rejected_credentials(&self) -> Vec<String> {
        self.auth.rejected()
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
        let query = query.to_lowercase();
        let want = provider_filter.trim().to_lowercase();
        let mut results = Vec::new();
        for tap in &self.taps {
            if !want.is_empty()
                && github_provider_for(&tap.repo)
                    .map(str::to_lowercase)
                    .as_deref()
                    != Some(want.as_str())
            {
                continue;
            }
            for meta in self.list_skills_in_repo(&tap.repo, &tap.path, tap.bucket.as_deref()) {
                if matches_query(&query, &meta) {
                    results.push(meta);
                }
            }
        }
        dedupe_by_trust(results.iter())
            .into_iter()
            .take(limit)
            .collect()
    }

    fn inspect(&self, identifier: &str) -> Option<SkillMeta> {
        let (repo, path) = split_repo_id(identifier)?;
        let content = self.read_skill_md(identifier)?;
        let frontmatter = parse_frontmatter(&content);
        let slug = path
            .rsplit('/')
            .next()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| repo.rsplit('/').next().unwrap_or("skill"));
        let name = frontmatter_string(&frontmatter, "name").unwrap_or_else(|| slug.to_owned());
        let description = frontmatter_string(&frontmatter, "description").unwrap_or_default();
        let mut extra = Map::new();
        if let Some(provider) = github_provider_for(&repo) {
            extra.insert("provider".into(), json!(provider));
        }
        Some(SkillMeta {
            name,
            description,
            source: "github".into(),
            trust_level: self.trust_level_for(identifier),
            identifier: identifier.to_owned(),
            repo: Some(repo),
            path: Some(path),
            tags: frontmatter_tags(&frontmatter),
            extra,
        })
    }

    fn fetch(&self, identifier: &str) -> Option<SkillBundle> {
        let (repo, skill_path) = split_repo_id(identifier)?;
        let tree = self.repo_tree(&repo);
        let mut files = BTreeMap::new();
        let mut complete = true;
        let mut revision = String::new();
        if let Some((branch, entries, sha)) = tree {
            let pin = if sha.is_empty() { branch } else { sha.clone() };
            let prefix = if skill_path.is_empty() {
                String::new()
            } else {
                format!("{skill_path}/")
            };
            for entry in &entries {
                let Some(item_path) = entry.get("path").and_then(Value::as_str) else {
                    continue;
                };
                if !item_path.starts_with(&prefix) {
                    continue;
                }
                let rel = &item_path[prefix.len()..];
                if rel.is_empty() {
                    continue;
                }
                let regular = entry.get("type").and_then(Value::as_str) == Some("blob")
                    && entry.get("mode").and_then(Value::as_str) != Some("120000");
                if !regular {
                    if rel == "SKILL.md" {
                        return None;
                    }
                    continue;
                }
                if skip_bundle_file(rel) && rel != "SKILL.md" {
                    continue;
                }
                let safe = match validate_bundle_rel_path(rel, true) {
                    Ok(path) => path,
                    Err(_) => return None,
                };
                match self.fetch_file_bytes(&repo, item_path, Some(&pin)) {
                    Some(bytes) => {
                        files.insert(safe, bytes);
                    }
                    None => complete = false,
                }
            }
            if !files.contains_key("SKILL.md") {
                return None;
            }
            if complete {
                revision = sha;
            }
        } else {
            let skill_md = self.fetch_file_bytes(
                &repo,
                &Self::skill_file_path(&skill_path, "SKILL.md"),
                None,
            )?;
            let text = String::from_utf8(skill_md.clone()).ok()?;
            files.insert("SKILL.md".into(), skill_md);
            let referenced = referenced_support_paths(&text)?;
            for rel in referenced {
                let item_path = Self::skill_file_path(&skill_path, &rel);
                if let Some(bytes) = self.fetch_file_bytes(&repo, &item_path, None) {
                    files.insert(rel, bytes);
                }
            }
        }
        let name = skill_path
            .rsplit('/')
            .next()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| repo.rsplit('/').next().unwrap_or("skill"))
            .to_owned();
        let source_url = if revision.is_empty() {
            format!("https://github.com/{repo}/{skill_path}")
        } else {
            format!(
                "https://github.com/{repo}/tree/{revision}{}",
                if skill_path.is_empty() {
                    String::new()
                } else {
                    format!("/{skill_path}")
                }
            )
        };
        Some(SkillBundle {
            name,
            files,
            source: "github".into(),
            identifier: identifier.to_owned(),
            trust_level: self.trust_level_for(identifier),
            metadata: json!({"source_url": source_url, "source_revision": revision}),
        })
    }

    fn current_revision(&self, identifier: &str) -> String {
        let Some((repo, _)) = split_repo_id(identifier) else {
            return String::new();
        };
        self.repo_tree(&repo)
            .map(|(_, _, sha)| sha)
            .unwrap_or_default()
    }
}

// ── skills.sh ────────────────────────────────────────────────────────────────────────────────

pub struct SkillsShSource {
    client: HubClient,
    base_url: String,
    github: GitHubSource,
    cache: Option<IndexCache>,
    sleep: Arc<dyn Fn(Duration) + Send + Sync>,
}

impl SkillsShSource {
    pub fn new(client: HubClient, base_url: &str, github: GitHubSource) -> Self {
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_owned(),
            github,
            cache: None,
            sleep: Arc::new(|duration: Duration| std::thread::sleep(duration)),
        }
    }

    #[must_use]
    pub fn with_cache(mut self, cache: Option<IndexCache>) -> Self {
        self.cache = cache;
        self
    }

    /// Replace the sitemap retry sleeper (tests inject a recording/no-op closure).
    #[must_use]
    pub fn with_sleep(mut self, sleep: impl Fn(Duration) + Send + Sync + 'static) -> Self {
        self.sleep = Arc::new(sleep);
        self
    }

    fn sleep_for(&self, delay: Duration) {
        (self.sleep)(delay);
    }

    fn cache_metas(&self, key: &str, metas: &[SkillMeta]) {
        if let Some(cache) = &self.cache {
            let rows: Vec<Value> = metas.iter().map(meta_to_cache_json).collect();
            cache.write_json(key, &Value::Array(rows));
        }
    }

    fn cached_metas(&self, key: &str) -> Option<Vec<SkillMeta>> {
        let cache = self.cache.as_ref()?;
        let rows = cache.read_json(key)?;
        let items = rows.as_array()?;
        Some(
            items
                .iter()
                .filter_map(meta_from_cache_json)
                .collect::<Vec<_>>(),
        )
    }

    fn stale_metas(&self, key: &str) -> Option<Vec<SkillMeta>> {
        let cache = self.cache.as_ref()?;
        let rows = cache.read_json_stale(key)?;
        let items = rows.as_array()?;
        Some(
            items
                .iter()
                .filter_map(meta_from_cache_json)
                .collect::<Vec<_>>(),
        )
    }

    fn normalize_identifier(identifier: &str) -> String {
        for prefix in ["skills-sh/", "skills.sh/", "skils-sh/", "skils.sh/"] {
            if let Some(rest) = identifier.strip_prefix(prefix) {
                return rest.to_owned();
            }
        }
        identifier.to_owned()
    }

    fn wrap_identifier(identifier: &str) -> String {
        format!("skills-sh/{identifier}")
    }

    fn meta_from_search_item(&self, item: &Value) -> Option<SkillMeta> {
        let object = item.as_object()?;
        let id = object.get("id").and_then(Value::as_str);
        let source = object.get("source").and_then(Value::as_str);
        let skill_id = object.get("skillId").and_then(Value::as_str);
        let canonical = match id.filter(|value| value.matches('/').count() >= 2) {
            Some(id) => id.to_owned(),
            None => {
                let source = source?;
                let skill_id = skill_id?;
                format!("{source}/{skill_id}")
            }
        };
        let (repo, skill_path) = split_repo_id(&canonical)?;
        let installs = object.get("installs").and_then(Value::as_i64);
        let installs_label = installs
            .map(|count| format!(" · {count} installs"))
            .unwrap_or_default();
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_else(|| skill_path.rsplit('/').next().unwrap_or("skill"))
            .to_owned();
        let mut extra = Map::new();
        if let Some(count) = installs {
            extra.insert("installs".into(), json!(count));
        }
        extra.insert(
            "detail_url".into(),
            json!(format!("{}/{canonical}", self.base_url)),
        );
        extra.insert(
            "repo_url".into(),
            json!(format!("https://github.com/{repo}")),
        );
        Some(SkillMeta {
            name,
            description: format!("Indexed by skills.sh from {repo}{installs_label}"),
            source: "skills.sh".into(),
            trust_level: self.github.trust_level_for(&canonical),
            identifier: Self::wrap_identifier(&canonical),
            repo: Some(repo),
            path: Some(skill_path),
            tags: Vec::new(),
            extra,
        })
    }

    fn candidate_identifiers(canonical: &str) -> Vec<String> {
        let Some((repo, path)) = split_repo_id(canonical) else {
            return vec![canonical.to_owned()];
        };
        let mut candidates = vec![format!("{repo}/{path}")];
        for base in ["skills/", ".agents/skills/", ".claude/skills/"] {
            candidates.push(format!("{repo}/{base}{path}"));
        }
        candidates
    }

    fn discover_identifier(&self, canonical: &str) -> Option<String> {
        let (repo, skill_path) = split_repo_id(canonical)?;
        let slug = skill_path.rsplit('/').next().unwrap_or(&skill_path);
        self.github
            .find_skill_in_repo_tree(&repo, slug)
            .or_else(|| self.github.find_repo_root_skill(&repo))
    }

    fn strip_html(value: &str) -> String {
        static TAGS: OnceLock<Regex> = OnceLock::new();
        let tags = TAGS.get_or_init(|| Regex::new(r"<[^>]+>").unwrap());
        tags.replace_all(value, "").into_owned()
    }

    fn extract_first_match(pattern: &Regex, text: &str) -> Option<String> {
        let caps = pattern.captures(text)?;
        let value = caps.iter().skip(1).flatten().map(|m| m.as_str()).next()?;
        let cleaned = Self::strip_html(value).trim().to_owned();
        (!cleaned.is_empty()).then_some(cleaned)
    }

    fn extract_repo_slug(repo_value: &str) -> Option<String> {
        let stripped = repo_value
            .trim()
            .strip_prefix("https://github.com/")
            .unwrap_or(repo_value.trim())
            .trim_matches('/');
        let parts: Vec<&str> = stripped.split('/').collect();
        (parts.len() >= 2 && !parts[0].is_empty() && !parts[1].is_empty())
            .then(|| format!("{}/{}", parts[0], parts[1]))
    }

    fn extract_weekly_installs(html: &str) -> Option<String> {
        static WEEKLY: OnceLock<Regex> = OnceLock::new();
        let pattern = WEEKLY.get_or_init(|| {
            Regex::new(r#"Weekly Installs.*?children\\":\\"(?P<count>[0-9.,Kk]+)\\""#).unwrap()
        });
        pattern
            .captures(html)
            .and_then(|caps| caps.name("count"))
            .map(|m| m.as_str().to_owned())
    }

    fn extract_security_audits(html: &str) -> Map<String, Value> {
        static STATUS: OnceLock<Regex> = OnceLock::new();
        let status = STATUS.get_or_init(|| Regex::new(r"(?i)(Pass|Warn|Fail)").unwrap());
        let mut audits = Map::new();
        for audit in ["agent-trust-hub", "socket", "snyk"] {
            let needle = format!("/security/{audit}");
            let Some(index) = html.find(&needle) else {
                continue;
            };
            let slice = &html[index..html.len().min(index + 500)];
            if let Some(caps) = status.captures(slice) {
                let raw = caps[1].to_ascii_lowercase();
                let title = match raw.as_str() {
                    "pass" => "Pass",
                    "warn" => "Warn",
                    _ => "Fail",
                };
                audits.insert(audit.to_owned(), json!(title));
            }
        }
        audits
    }

    fn parse_detail_page(&self, canonical: &str, html: &str) -> Option<Map<String, Value>> {
        static INSTALL: OnceLock<Regex> = OnceLock::new();
        static PAGE_H1: OnceLock<Regex> = OnceLock::new();
        static PROSE_H1: OnceLock<Regex> = OnceLock::new();
        static PROSE_P: OnceLock<Regex> = OnceLock::new();
        let (repo_default, skill_default) = split_repo_id(canonical)?;
        let install_re = INSTALL.get_or_init(|| {
            Regex::new(r"(?i)npx\s+skills\s+add\s+(?P<repo>https?://github\.com/[^\s<]+|[^\s<]+)(?:\s+--skill\s+(?P<skill>[^\s<]+))?").unwrap()
        });
        let page_h1 =
            PAGE_H1.get_or_init(|| Regex::new(r"(?is)<h1[^>]*>(?P<title>.*?)</h1>").unwrap());
        let prose_h1 = PROSE_H1.get_or_init(|| {
            Regex::new(r#"(?is)<div[^>]*class=["'][^"']*prose[^"']*["'][^>]*>.*?<h1[^>]*>(?P<title>.*?)</h1>"#).unwrap()
        });
        let prose_p = PROSE_P.get_or_init(|| {
            Regex::new(r#"(?is)<div[^>]*class=["'][^"']*prose[^"']*["'][^>]*>.*?<p[^>]*>(?P<body>.*?)</p>"#).unwrap()
        });
        let mut repo = repo_default;
        let mut install_skill = skill_default;
        let mut install_command = None;
        if let Some(caps) = install_re.captures(html) {
            let matched = caps.get(0).map(|m| m.as_str().trim().to_owned());
            if let Some(cmd) = matched {
                install_command = Some(cmd);
            }
            if let Some(skill) = caps.name("skill").map(|m| m.as_str().trim().to_owned())
                && !skill.is_empty()
            {
                install_skill = skill;
            }
            if let Some(found) = caps
                .name("repo")
                .and_then(|m| Self::extract_repo_slug(m.as_str()))
            {
                repo = found;
            }
        }
        let mut detail = Map::new();
        detail.insert("repo".into(), json!(repo));
        detail.insert("install_skill".into(), json!(install_skill));
        detail.insert(
            "page_title".into(),
            Self::extract_first_match(page_h1, html).map_or(Value::Null, Value::String),
        );
        detail.insert(
            "body_title".into(),
            Self::extract_first_match(prose_h1, html).map_or(Value::Null, Value::String),
        );
        detail.insert(
            "body_summary".into(),
            Self::extract_first_match(prose_p, html).map_or(Value::Null, Value::String),
        );
        detail.insert(
            "weekly_installs".into(),
            Self::extract_weekly_installs(html).map_or(Value::Null, Value::String),
        );
        detail.insert(
            "install_command".into(),
            install_command.map_or(Value::Null, Value::String),
        );
        detail.insert(
            "detail_url".into(),
            json!(format!("{}/{canonical}", self.base_url)),
        );
        detail.insert(
            "repo_url".into(),
            json!(format!("https://github.com/{repo}")),
        );
        let audits = Self::extract_security_audits(html);
        if !audits.is_empty() {
            detail.insert("security_audits".into(), Value::Object(audits));
        }
        Some(detail)
    }

    fn fetch_detail_page(&self, canonical: &str) -> Option<Map<String, Value>> {
        let key = format!("skills_sh_detail_{canonical}");
        if let Some(cache) = &self.cache
            && let Some(cached) = cache.read_json(&key)
            && let Some(object) = cached.as_object()
            && !object.is_empty()
        {
            return Some(object.clone());
        }
        let stale = self.cache.as_ref().and_then(|cache| {
            cache
                .read_json_stale(&key)
                .and_then(|value| value.as_object().cloned())
                .filter(|object| !object.is_empty())
        });
        let url = format!("{}/{canonical}", self.base_url);
        let Some(html) = self.client.get_text(&url, &BTreeMap::new()) else {
            return stale;
        };
        let Some(detail) = self.parse_detail_page(canonical, &html) else {
            return stale;
        };
        if let Some(cache) = &self.cache {
            cache.write_json(&key, &Value::Object(detail.clone()));
        }
        Some(detail)
    }

    fn detail_to_metadata(
        &self,
        canonical: &str,
        detail: Option<&Map<String, Value>>,
    ) -> Map<String, Value> {
        let mut metadata = Map::new();
        metadata.insert(
            "detail_url".into(),
            json!(format!("{}/{canonical}", self.base_url)),
        );
        let parts: Vec<&str> = canonical.splitn(3, '/').collect();
        if parts.len() >= 2 {
            metadata.insert(
                "repo_url".into(),
                json!(format!("https://github.com/{}/{}", parts[0], parts[1])),
            );
        }
        if let Some(detail) = detail {
            for key in [
                "weekly_installs",
                "install_command",
                "repo_url",
                "detail_url",
                "security_audits",
            ] {
                let Some(value) = detail.get(key) else {
                    continue;
                };
                let truthy = match value {
                    Value::Null => false,
                    Value::String(text) => !text.is_empty(),
                    Value::Array(items) => !items.is_empty(),
                    Value::Object(map) => !map.is_empty(),
                    _ => true,
                };
                if truthy {
                    metadata.insert(key.to_owned(), value.clone());
                }
            }
        }
        metadata
    }
}

impl SkillSource for SkillsShSource {
    fn source_id(&self) -> &str {
        "skills-sh"
    }

    fn trust_level_for(&self, identifier: &str) -> String {
        let canonical = Self::normalize_identifier(identifier);
        self.github.trust_level_for(&canonical)
    }

    fn is_rate_limited(&self) -> bool {
        self.github.is_rate_limited()
    }

    fn rejected_credentials(&self) -> Vec<String> {
        SkillSource::rejected_credentials(&self.github)
    }

    fn search(&self, query: &str, limit: usize) -> Vec<SkillMeta> {
        if query.trim().is_empty() {
            return self.sitemap_catalog(limit);
        }
        let cache_key = format!("skills_sh_search_{}|{}", query.trim(), limit.max(1));
        if let Some(mut cached) = self.cached_metas(&cache_key) {
            cached.truncate(limit.max(1));
            return cached;
        }
        let url = format!("{}/api/search", self.base_url);
        let limit_text = limit.max(1).to_string();
        let Some(data) = self.client.json(
            &url,
            &BTreeMap::new(),
            &[("q", query), ("limit", &limit_text)],
        ) else {
            if let Some(mut stale) = self.stale_metas(&cache_key) {
                stale.truncate(limit.max(1));
                return stale;
            }
            return Vec::new();
        };
        let Some(items) = data.get("skills").and_then(Value::as_array) else {
            return Vec::new();
        };
        let results: Vec<SkillMeta> = items
            .iter()
            .take(limit.max(1))
            .filter_map(|item| self.meta_from_search_item(item))
            .collect();
        if !results.is_empty() {
            self.cache_metas(&cache_key, &results);
        }
        results
    }

    fn inspect(&self, identifier: &str) -> Option<SkillMeta> {
        let canonical = Self::normalize_identifier(identifier);
        if canonical == identifier {
            // Bare `owner/repo/path` identifiers belong to the GitHub adapter; skills.sh rows
            // are wrapped with the `skills-sh/` prefix.
            return None;
        }
        let detail = self.fetch_detail_page(&canonical);
        let mut resolved = None;
        for candidate in Self::candidate_identifiers(&canonical) {
            if let Some(meta) = self.github.inspect(&candidate) {
                resolved = Some(meta);
                break;
            }
        }
        let mut meta = resolved.or_else(|| {
            let discovered = self.discover_identifier(&canonical)?;
            self.github.inspect(&discovered)
        })?;
        let (repo, _) = split_repo_id(&canonical)?;
        meta.source = "skills.sh".into();
        meta.identifier = Self::wrap_identifier(&canonical);
        meta.trust_level = self.trust_level_for(&canonical);
        for (key, value) in self.detail_to_metadata(&canonical, detail.as_ref()) {
            meta.extra.insert(key, value);
        }
        meta.extra
            .entry("detail_url".to_owned())
            .or_insert_with(|| json!(format!("{}/{canonical}", self.base_url)));
        meta.extra.insert(
            "repo_url".into(),
            json!(format!("https://github.com/{repo}")),
        );
        if let Some(detail) = detail.as_ref() {
            let body_summary = detail
                .get("body_summary")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty());
            let weekly = detail
                .get("weekly_installs")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty());
            if let Some(summary) = body_summary {
                meta.description = summary.to_owned();
            } else if !meta.description.is_empty()
                && let Some(weekly) = weekly
            {
                meta.description = format!(
                    "{} · {weekly} weekly installs on skills.sh",
                    meta.description
                );
            }
        }
        Some(meta)
    }

    fn fetch(&self, identifier: &str) -> Option<SkillBundle> {
        let canonical = Self::normalize_identifier(identifier);
        if canonical == identifier {
            return None;
        }
        let detail = self.fetch_detail_page(&canonical);
        let slug = canonical.rsplit('/').next().unwrap_or("skill").to_owned();
        let mut bundle = None;
        for candidate in Self::candidate_identifiers(&canonical) {
            if let Some(found) = self.github.fetch(&candidate) {
                bundle = Some(found);
                break;
            }
        }
        if bundle.is_none() {
            let discovered = self.discover_identifier(&canonical)?;
            bundle = self.github.fetch(&discovered);
        }
        let mut bundle = bundle?;
        let (repo, _) = split_repo_id(&canonical)?;
        bundle.source = "skills.sh".into();
        bundle.identifier = Self::wrap_identifier(&canonical);
        bundle.trust_level = self.trust_level_for(&canonical);
        if bundle.name == "skills" {
            bundle.name = slug;
        }
        let mut metadata = bundle.metadata_object();
        for (key, value) in self.detail_to_metadata(&canonical, detail.as_ref()) {
            metadata.insert(key, value);
        }
        metadata.insert(
            "detail_url".into(),
            json!(format!("{}/{canonical}", self.base_url)),
        );
        metadata.insert(
            "source_url".into(),
            json!(format!("{}/{canonical}", self.base_url)),
        );
        metadata.insert(
            "repo_url".into(),
            json!(format!("https://github.com/{repo}")),
        );
        bundle.metadata = Value::Object(metadata);
        Some(bundle)
    }
}

impl SkillsShSource {
    fn featured_skills(&self, limit: usize) -> Vec<SkillMeta> {
        const CACHE_KEY: &str = "skills_sh_featured";
        if let Some(mut cached) = self.cached_metas(CACHE_KEY) {
            if limit > 0 {
                cached.truncate(limit);
            }
            return cached;
        }
        let Some(html) = self.client.get_text(&self.base_url, &BTreeMap::new()) else {
            if let Some(mut stale) = self.stale_metas(CACHE_KEY) {
                if limit > 0 {
                    stale.truncate(limit);
                }
                return stale;
            }
            return Vec::new();
        };
        static LINK: OnceLock<Regex> = OnceLock::new();
        let link = LINK.get_or_init(|| {
            Regex::new(r#"href=["']/([^"'/]+/[^"'/]+/[^"'/]+)["']"#).expect("featured link regex")
        });
        let mut seen = BTreeSet::new();
        let mut results = Vec::new();
        for caps in link.captures_iter(&html) {
            let canonical = caps[1].trim().to_owned();
            if canonical.starts_with("agents/")
                || canonical.starts_with("_next/")
                || canonical.starts_with("api/")
                || !seen.insert(canonical.clone())
            {
                continue;
            }
            let Some((repo, skill_path)) = split_repo_id(&canonical) else {
                continue;
            };
            let name = skill_path.rsplit('/').next().unwrap_or("skill").to_owned();
            let mut extra = Map::new();
            extra.insert(
                "detail_url".into(),
                json!(format!("{}/{canonical}", self.base_url)),
            );
            extra.insert(
                "repo_url".into(),
                json!(format!("https://github.com/{repo}")),
            );
            results.push(SkillMeta {
                name,
                description: format!("Featured on skills.sh from {repo}"),
                source: "skills.sh".into(),
                identifier: Self::wrap_identifier(&canonical),
                trust_level: self.github.trust_level_for(&canonical),
                repo: Some(repo),
                path: Some(skill_path),
                tags: Vec::new(),
                extra,
            });
            if limit > 0 && results.len() >= limit {
                break;
            }
        }
        if !results.is_empty() {
            self.cache_metas(CACHE_KEY, &results);
        }
        results
    }

    fn sitemap_catalog(&self, limit: usize) -> Vec<SkillMeta> {
        const CACHE_KEY: &str = "skills_sh_sitemap_v1";
        if let Some(cached) = self.cached_metas(CACHE_KEY) {
            if limit > 0 {
                return cached.into_iter().take(limit).collect();
            }
            return cached;
        }
        // skills.sh serves per-skill sitemaps brotli-compressed; pin gzip/identity like upstream.
        let headers = BTreeMap::from([("Accept-Encoding".to_owned(), "gzip".to_owned())]);
        let index_url = "https://www.skills.sh/sitemap.xml".to_owned();
        let index_url = if self.base_url.starts_with("http://127.0.0.1") {
            format!("{}/sitemap.xml", self.base_url)
        } else {
            index_url
        };
        let Some(index_xml) = self.client.get_text(&index_url, &headers) else {
            if let Some(mut stale) = self.stale_metas(CACHE_KEY) {
                if limit > 0 {
                    stale.truncate(limit);
                }
                return stale;
            }
            return self.featured_skills(limit);
        };
        let loc_re = Regex::new(r"<loc>([^<]+)</loc>").unwrap();
        let skill_re = Regex::new(
            r"^https?://(?:www\.)?skills\.sh/(?P<owner>[^/]+)/(?P<repo>[^/]+)/(?P<skill>[^/]+)/?$",
        )
        .unwrap();
        let mut seen = BTreeSet::new();
        let mut results = Vec::new();
        let shard_urls: Vec<String> = loc_re
            .captures_iter(&index_xml)
            .map(|caps| caps[1].trim().to_owned())
            .filter(|url| url.contains("sitemap-skills"))
            .collect();
        if shard_urls.is_empty() {
            if let Some(mut stale) = self.stale_metas(CACHE_KEY) {
                if limit > 0 {
                    stale.truncate(limit);
                }
                return stale;
            }
            return self.featured_skills(limit);
        }
        let mut partial = false;
        for shard_url in shard_urls {
            let mut fetched = None;
            for attempt in 0..5 {
                if let Some(xml) = self.client.get_text(&shard_url, &headers) {
                    fetched = Some(xml);
                    break;
                }
                if attempt < 4 {
                    self.sleep_for(Duration::from_secs((2u64 << attempt).min(8)));
                }
            }
            let Some(xml) = fetched else {
                partial = true;
                continue;
            };
            for caps in loc_re.captures_iter(&xml) {
                let loc = caps[1].trim();
                let Some(parsed) = skill_re.captures(loc) else {
                    continue;
                };
                let repo = format!("{}/{}", &parsed["owner"], &parsed["repo"]);
                let skill = parsed["skill"].to_owned();
                let canonical = format!("{repo}/{skill}");
                if !seen.insert(canonical.clone()) {
                    continue;
                }
                let mut extra = Map::new();
                extra.insert(
                    "detail_url".into(),
                    json!(format!("{}/{}", self.base_url, canonical)),
                );
                extra.insert(
                    "repo_url".into(),
                    json!(format!("https://github.com/{repo}")),
                );
                results.push(SkillMeta {
                    name: skill,
                    description: format!("Indexed by skills.sh from {repo}"),
                    source: "skills.sh".into(),
                    identifier: Self::wrap_identifier(&canonical),
                    trust_level: self.github.trust_level_for(&canonical),
                    repo: Some(repo),
                    path: Some(canonical.rsplit('/').next().unwrap_or("").to_owned()),
                    tags: Vec::new(),
                    extra,
                });
                if limit > 0 && results.len() >= limit {
                    // A bounded walk is partial: never publish a truncated catalog to disk.
                    partial = true;
                    break;
                }
            }
            if limit > 0 && results.len() >= limit {
                break;
            }
        }
        if results.is_empty() {
            if let Some(mut stale) = self.stale_metas(CACHE_KEY) {
                if limit > 0 {
                    stale.truncate(limit);
                }
                return stale;
            }
            return self.featured_skills(limit);
        }
        if !partial {
            self.cache_metas(CACHE_KEY, &results);
        }
        results
    }
}

// ── ClawHub ──────────────────────────────────────────────────────────────────────────────────

/// Default wall-clock budget for an interactive ClawHub full-catalog walk (`max_items > 0`).
/// The offline index builder (`max_items == 0`) walks unbounded so the catalog cache stays complete.
pub const CLAWHUB_CATALOG_WALK_BUDGET: Duration = Duration::from_secs(12);
/// Default worker cap for ClawHub owner enrichment (`ClawHubSource::enrich_owners`).
pub const CLAWHUB_OWNER_ENRICH_WORKERS: usize = 30;

pub struct ClawHubSource {
    client: HubClient,
    base_url: String,
    cache: Option<IndexCache>,
    sleep: Arc<dyn Fn(Duration) + Send + Sync>,
    now: Arc<dyn Fn() -> f64 + Send + Sync>,
    catalog_budget: Duration,
    owner_workers: usize,
}

fn stable_cache_hash(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(text.as_bytes());
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn meta_to_cache_json(meta: &SkillMeta) -> Value {
    json!({
        "name": meta.name,
        "description": meta.description,
        "source": meta.source,
        "identifier": meta.identifier,
        "trust_level": meta.trust_level,
        "repo": meta.repo,
        "path": meta.path,
        "tags": meta.tags,
        "extra": Value::Object(meta.extra.clone()),
    })
}

fn meta_from_cache_json(value: &Value) -> Option<SkillMeta> {
    let object = value.as_object()?;
    let string = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_default()
    };
    Some(SkillMeta {
        name: string("name"),
        description: string("description"),
        source: if string("source").is_empty() {
            "clawhub".to_owned()
        } else {
            string("source")
        },
        identifier: string("identifier"),
        trust_level: if string("trust_level").is_empty() {
            "community".to_owned()
        } else {
            string("trust_level")
        },
        repo: object
            .get("repo")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        path: object
            .get("path")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        tags: object
            .get("tags")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        extra: object
            .get("extra")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
    })
}

impl ClawHubSource {
    pub fn new(client: HubClient, base_url: &str) -> Self {
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_owned(),
            cache: None,
            sleep: Arc::new(|duration: Duration| std::thread::sleep(duration)),
            now: Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_secs_f64())
                    .unwrap_or(0.0)
            }),
            catalog_budget: CLAWHUB_CATALOG_WALK_BUDGET,
            owner_workers: CLAWHUB_OWNER_ENRICH_WORKERS,
        }
    }

    #[must_use]
    pub fn with_cache(mut self, cache: Option<IndexCache>) -> Self {
        self.cache = cache;
        self
    }

    /// Replace the retry sleeper (tests inject a recording/no-op closure; production sleeps).
    #[must_use]
    pub fn with_sleep(mut self, sleep: impl Fn(Duration) + Send + Sync + 'static) -> Self {
        self.sleep = Arc::new(sleep);
        self
    }

    /// Replace the wall-clock source (epoch seconds) used by catalog-budget and owner-enrichment
    /// deadlines (tests inject a deterministic fake clock).
    #[must_use]
    pub fn with_now(mut self, now: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        self.now = Arc::new(now);
        self
    }

    /// Override the interactive full-catalog walk budget (default 12s).
    #[must_use]
    pub fn with_catalog_budget(mut self, budget: Duration) -> Self {
        self.catalog_budget = budget;
        self
    }

    /// Override the owner-enrichment worker cap (default 30; clamped to at least 1).
    #[must_use]
    pub fn with_owner_workers(mut self, workers: usize) -> Self {
        self.owner_workers = workers.max(1);
        self
    }

    fn now_secs(&self) -> f64 {
        (self.now)()
    }

    fn budget_expired(&self, deadline: Option<f64>) -> bool {
        deadline.is_some_and(|deadline| self.now_secs() >= deadline)
    }

    fn sleep_for(&self, delay: Duration) {
        (self.sleep)(delay);
    }

    fn cached_metas(&self, key: &str) -> Option<Vec<SkillMeta>> {
        let cache = self.cache.as_ref()?;
        let data = cache.read_json(key)?;
        let items = data.as_array()?;
        let metas: Vec<SkillMeta> = items.iter().filter_map(meta_from_cache_json).collect();
        Some(metas)
    }

    fn cache_metas(&self, key: &str, metas: &[SkillMeta]) {
        let Some(cache) = self.cache.as_ref() else {
            return;
        };
        let payload = Value::Array(metas.iter().map(meta_to_cache_json).collect());
        cache.write_json(key, &payload);
    }

    fn get_with_backoff(
        &self,
        url: &str,
        query: &[(&str, &str)],
        max_attempts: usize,
        max_delay: Duration,
        initial_delay: Duration,
    ) -> Option<super::http::HttpResponse> {
        let url = super::http::with_query(url, query)?;
        let attempts = max_attempts.max(1);
        let mut backoff = initial_delay;
        for attempt in 0..attempts {
            let last = attempt + 1 >= attempts;
            let response = match self.client.get(&url, &BTreeMap::new()) {
                Some(response) => response,
                None => {
                    if last {
                        return None;
                    }
                    self.sleep_for(backoff.min(max_delay));
                    backoff = (backoff * 2).min(max_delay);
                    continue;
                }
            };
            if response.status == 200 {
                return Some(response);
            }
            let retryable = response.status == 429 || (500..600).contains(&response.status);
            if !retryable || last {
                return Some(response);
            }
            let delay = if response.status == 429 {
                parse_retry_after_seconds(&response.headers)
                    .map(Duration::from_secs_f64)
                    .unwrap_or(backoff)
                    .min(max_delay)
            } else {
                backoff.min(max_delay)
            };
            self.sleep_for(delay);
            backoff = (backoff * 2).min(max_delay);
        }
        None
    }

    fn get_json_retry(
        &self,
        url: &str,
        query: &[(&str, &str)],
        max_attempts: usize,
        max_delay: Duration,
        initial_delay: Duration,
    ) -> Option<Value> {
        let response = self.get_with_backoff(url, query, max_attempts, max_delay, initial_delay)?;
        (response.status == 200).then(|| response.json()).flatten()
    }

    fn get_bytes_retry(
        &self,
        url: &str,
        max_attempts: usize,
        max_delay: Duration,
        initial_delay: Duration,
    ) -> Option<Vec<u8>> {
        let response = self.get_with_backoff(url, &[], max_attempts, max_delay, initial_delay)?;
        (response.status == 200).then_some(response.body)
    }

    fn valid_slug(value: &str) -> bool {
        !value.is_empty()
            && value
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    }

    pub fn parse_identifier(identifier: &str) -> Option<(String, Option<String>)> {
        let raw = identifier.trim();
        if raw.is_empty() {
            return None;
        }
        let mut had_at = raw.starts_with('@');
        let mut stripped = raw.strip_prefix('@').unwrap_or(raw);
        stripped = stripped.strip_prefix("clawhub/").unwrap_or(stripped);
        if let Some(rest) = stripped.strip_prefix('@') {
            had_at = true;
            stripped = rest;
        }
        let parts: Vec<&str> = stripped
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
        let (owner, slug) = match parts.as_slice() {
            [slug] => (None, *slug),
            [owner, slug] if had_at => (Some(*owner), *slug),
            [owner, middle, slug] if middle.eq_ignore_ascii_case("skills") => (Some(*owner), *slug),
            _ => return None,
        };
        if !Self::valid_slug(slug) || owner.is_some_and(|value| !Self::valid_slug(value)) {
            return None;
        }
        Some((slug.to_owned(), owner.map(str::to_owned)))
    }

    fn normalize_tags(tags: Option<&Value>) -> Vec<String> {
        match tags {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|item| match item {
                    Value::String(text) => Some(text.clone()),
                    _ => None,
                })
                .collect(),
            Some(Value::Object(map)) => map
                .keys()
                .filter(|key| key.as_str() != "latest")
                .cloned()
                .collect(),
            _ => Vec::new(),
        }
    }

    fn coerce_skill_payload(data: Value) -> Option<Map<String, Value>> {
        let mut object = data.as_object()?.clone();
        if let Some(Value::Object(nested)) = object.get("skill").cloned() {
            let mut merged = nested;
            for key in ["latestVersion", "owner"] {
                if let Some(value) = object.get(key).cloned()
                    && !merged.contains_key(key)
                {
                    merged.insert(key.to_owned(), value);
                }
            }
            object = merged;
        }
        Some(object)
    }

    fn owner_from_payload(data: &Map<String, Value>) -> Option<String> {
        match data.get("owner") {
            Some(Value::Object(owner)) => owner
                .get("handle")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            Some(Value::String(owner)) => {
                let value = owner.trim();
                (!value.is_empty()).then(|| value.to_owned())
            }
            _ => None,
        }
    }

    fn owner_matches(expected: Option<&str>, data: &Map<String, Value>) -> bool {
        let Some(expected) = expected else {
            return true;
        };
        Self::owner_from_payload(data)
            .map(|actual| actual.eq_ignore_ascii_case(expected))
            .unwrap_or(true)
    }

    fn item_to_meta(item: &Map<String, Value>) -> Option<SkillMeta> {
        let slug = item
            .get("slug")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())?;
        let owner = Self::owner_from_payload(item);
        let name = item
            .get("displayName")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .unwrap_or(slug)
            .to_owned();
        let description = item
            .get("summary")
            .or_else(|| item.get("description"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut extra = Map::new();
        if let Some(owner) = &owner {
            extra.insert("owner".into(), json!(owner));
        }
        Some(SkillMeta {
            name,
            description,
            source: "clawhub".into(),
            identifier: slug.to_owned(),
            trust_level: "community".into(),
            repo: None,
            path: None,
            tags: Self::normalize_tags(item.get("tags")),
            extra,
        })
    }

    fn skill_detail(
        &self,
        identifier: &str,
    ) -> Option<(String, Option<String>, Map<String, Value>)> {
        let (slug, expected_owner) = Self::parse_identifier(identifier)?;
        let url = format!("{}/skills/{}", self.base_url, slug);
        let query: Vec<(&str, &str)> = expected_owner
            .as_deref()
            .map(|owner| vec![("owner", owner)])
            .unwrap_or_default();
        let data = self.get_json_retry(
            &url,
            &query,
            3,
            Duration::from_secs(30),
            Duration::from_secs(1),
        )?;
        let object = Self::coerce_skill_payload(data)?;
        if !Self::owner_matches(expected_owner.as_deref(), &object) {
            return None;
        }
        Some((slug, expected_owner, object))
    }

    fn resolve_latest_version(
        &self,
        slug: &str,
        skill_data: &Map<String, Value>,
        owner: Option<&str>,
    ) -> Option<String> {
        if let Some(Value::Object(latest)) = skill_data.get("latestVersion")
            && let Some(version) = latest.get("version").and_then(Value::as_str)
        {
            return Some(version.to_owned());
        }
        if let Some(Value::Object(tags)) = skill_data.get("tags")
            && let Some(version) = tags.get("latest").and_then(Value::as_str)
        {
            return Some(version.to_owned());
        }
        let url = format!("{}/skills/{slug}/versions", self.base_url);
        let query: Vec<(&str, &str)> = owner
            .map(|value| vec![("owner", value)])
            .unwrap_or_default();
        let data = self.get_json_retry(
            &url,
            &query,
            3,
            Duration::from_secs(30),
            Duration::from_secs(1),
        )?;
        let items = match &data {
            Value::Array(items) => items.clone(),
            Value::Object(map) => map.get("items")?.as_array()?.clone(),
            _ => return None,
        };
        items
            .first()?
            .get("version")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    fn extract_files(&self, data: &Map<String, Value>) -> BTreeMap<String, Vec<u8>> {
        let mut files = BTreeMap::new();
        match data.get("files") {
            Some(Value::Object(map)) => {
                for (name, value) in map {
                    if let Some(text) = value.as_str() {
                        files.insert(name.clone(), text.as_bytes().to_vec());
                    }
                }
            }
            Some(Value::Array(items)) => {
                for item in items {
                    let Some(object) = item.as_object() else {
                        continue;
                    };
                    let Some(name) = object
                        .get("path")
                        .or_else(|| object.get("name"))
                        .and_then(Value::as_str)
                    else {
                        continue;
                    };
                    if let Some(inline) = object.get("content").and_then(Value::as_str) {
                        files.insert(name.to_owned(), inline.as_bytes().to_vec());
                        continue;
                    }
                    let raw_url = object
                        .get("rawUrl")
                        .or_else(|| object.get("downloadUrl"))
                        .or_else(|| object.get("url"))
                        .and_then(Value::as_str);
                    if let Some(url) = raw_url.filter(|url| url.starts_with("http"))
                        && let Some(bytes) = self.get_bytes_retry(
                            url,
                            3,
                            Duration::from_secs(15),
                            Duration::from_secs(1),
                        )
                    {
                        files.insert(name.to_owned(), bytes);
                    }
                }
            }
            _ => {}
        }
        files
    }

    fn download_zip(
        &self,
        slug: &str,
        version: &str,
        owner: Option<&str>,
    ) -> BTreeMap<String, Vec<u8>> {
        let mut files = BTreeMap::new();
        let url = format!("{}/download", self.base_url);
        let mut query = vec![("slug", slug), ("version", version)];
        if let Some(owner) = owner {
            query.push(("owner", owner));
        }
        let Some(url) = super::http::with_query(&url, &query) else {
            return files;
        };
        for attempt in 0..3 {
            let Some(response) = self.client.get(&url, &BTreeMap::new()) else {
                return files;
            };
            if response.status == 429 {
                let retry_after = parse_retry_after_seconds(&response.headers)
                    .map(|seconds| seconds.min(15.0))
                    .unwrap_or(5.0);
                if attempt + 1 < 3 {
                    self.sleep_for(Duration::from_secs_f64(retry_after));
                    continue;
                }
                return files;
            }
            if response.status != 200 {
                return files;
            }
            const MAX_BYTES: usize = 25 * 1024 * 1024;
            if response
                .header("content-length")
                .and_then(|value| value.parse::<usize>().ok())
                .is_some_and(|size| size > MAX_BYTES)
                || response.body.len() > MAX_BYTES
            {
                return files;
            }
            let Ok(entries) = super::zip::extract_entries(&response.body, 500_000) else {
                return files;
            };
            for (name, bytes) in entries {
                let Ok(safe) = validate_bundle_rel_path(&name, true) else {
                    continue;
                };
                let Ok(text) = String::from_utf8(bytes) else {
                    continue;
                };
                files.insert(safe, text.into_bytes());
            }
            return files;
        }
        files
    }

    fn search_catalog(&self, query: &str, limit: usize) -> Vec<SkillMeta> {
        let cache_key = format!(
            "clawhub_search_catalog_v1_{}",
            stable_cache_hash(&format!("{query}|{limit}"))
        );
        if let Some(cached) = self.cached_metas(&cache_key) {
            return cached.into_iter().take(limit).collect();
        }
        let catalog = self.load_catalog_index(0);
        if catalog.is_empty() {
            return Vec::new();
        }
        let query_lower = query.trim().to_lowercase();
        let results: Vec<SkillMeta> = catalog
            .into_iter()
            .filter(|meta| matches_query(&query_lower, meta))
            .take(limit)
            .collect();
        self.cache_metas(&cache_key, &results);
        results
    }

    fn listing_search(&self, query: &str, limit: usize) -> Vec<SkillMeta> {
        let cache_key = format!(
            "clawhub_search_listing_v1_{}_{limit}",
            stable_cache_hash(query)
        );
        if let Some(cached) = self.cached_metas(&cache_key) {
            return cached.into_iter().take(limit).collect();
        }
        let url = format!("{}/skills", self.base_url);
        let limit_text = limit.max(1).to_string();
        let Some(data) = self.get_json_retry(
            &url,
            &[("search", query), ("limit", &limit_text)],
            3,
            Duration::from_secs(15),
            Duration::from_secs(1),
        ) else {
            return Vec::new();
        };
        let items = match &data {
            Value::Object(map) => map.get("items").cloned().unwrap_or(data),
            other => other.clone(),
        };
        let Some(items) = items.as_array() else {
            return Vec::new();
        };
        let mut seen = BTreeSet::new();
        let results: Vec<SkillMeta> = items
            .iter()
            .filter_map(Value::as_object)
            .filter_map(Self::item_to_meta)
            .filter(|meta| seen.insert(meta.identifier.to_lowercase()))
            .take(limit)
            .collect();
        if !results.is_empty() {
            self.cache_metas(&cache_key, &results);
        }
        results
    }

    /// Owner handle from the detail API (the listing API lacks it), or `None`.
    ///
    /// Bounded retry: 3 attempts total. 429 honours `Retry-After` else exponential backoff
    /// (2s -> 4s); 5xx and transport errors back off; other 4xx means the resource doesn't exist.
    fn fetch_owner_handle(&self, slug: &str) -> Option<String> {
        let url = format!("{}/skills/{}", self.base_url, encode_path(slug));
        for attempt in 0..3 {
            let mut delay = Duration::from_secs_f64(2.0 * (2f64).powi(attempt));
            let retry = match self.client.get(&url, &BTreeMap::new()) {
                Some(response) if response.status == 200 => {
                    let raw = response.json()?;
                    let data = Self::coerce_skill_payload(raw)?;
                    return Self::owner_from_payload(&data);
                }
                Some(response) if response.status == 429 => {
                    if let Some(seconds) = parse_retry_after_seconds(&response.headers) {
                        delay = Duration::from_secs_f64(seconds.min(60.0));
                    }
                    true
                }
                Some(response) if (500..600).contains(&response.status) => true,
                Some(_) => false,
                None => true,
            };
            if !retry || attempt >= 2 {
                return None;
            }
            self.sleep_for(delay);
        }
        None
    }

    /// Best-effort owner enrichment for listing rows missing `extra.owner`. Bounded worker pool
    /// (`owner_workers`, default 30) with at most `workers` lookups in flight; aborts dispatching
    /// after 50 consecutive failed lookups (systemic outage) and honors an optional wall-clock
    /// budget (no new lookup starts after the deadline, an in-flight result that arrives past it
    /// is dropped). Partial results are kept in place. Returns the number of rows enriched.
    pub fn enrich_owners(&self, skills: &mut [SkillMeta], budget: Option<Duration>) -> usize {
        let mut queue: VecDeque<(usize, String)> = VecDeque::new();
        for (index, meta) in skills.iter().enumerate() {
            if meta.source != "clawhub"
                || meta
                    .extra
                    .get("owner")
                    .and_then(Value::as_str)
                    .is_some_and(|owner| !owner.is_empty())
            {
                continue;
            }
            if let Some((slug, _)) = Self::parse_identifier(&meta.identifier) {
                queue.push_back((index, slug));
            }
        }
        if queue.is_empty() {
            return 0;
        }
        let deadline = budget.map(|limit| self.now_secs() + limit.as_secs_f64());
        if self.budget_expired(deadline) {
            return 0;
        }
        let workers = self.owner_workers.clamp(1, queue.len());
        let (result_tx, result_rx) = std::sync::mpsc::channel::<(usize, usize, Option<String>)>();
        let mut enriched = 0usize;
        let mut consecutive_failures = 0usize;
        std::thread::scope(|scope| {
            let mut task_senders = Vec::with_capacity(workers);
            for slot in 0..workers {
                let (task_tx, task_rx) = std::sync::mpsc::channel::<(usize, String)>();
                task_senders.push(task_tx);
                let result_tx = result_tx.clone();
                scope.spawn(move || {
                    while let Ok((index, slug)) = task_rx.recv() {
                        let handle = self.fetch_owner_handle(&slug);
                        if result_tx.send((slot, index, handle)).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(result_tx);
            let mut busy = vec![false; workers];
            let mut in_flight = 0usize;
            let mut fill = |busy: &mut [bool], in_flight: &mut usize| {
                while *in_flight < workers {
                    if self.budget_expired(deadline) {
                        break;
                    }
                    let Some(slot) = busy.iter().position(|occupied| !occupied) else {
                        break;
                    };
                    let Some(task) = queue.pop_front() else {
                        break;
                    };
                    if task_senders[slot].send(task).is_ok() {
                        busy[slot] = true;
                        *in_flight += 1;
                    } else {
                        break;
                    }
                }
            };
            fill(&mut busy, &mut in_flight);
            drop(fill);
            while in_flight > 0 {
                let Ok((slot, index, handle)) = result_rx.recv() else {
                    break;
                };
                busy[slot] = false;
                in_flight -= 1;
                if self.budget_expired(deadline) {
                    break;
                }
                match handle {
                    Some(handle) => {
                        consecutive_failures = 0;
                        skills[index].extra.insert("owner".into(), json!(handle));
                        enriched += 1;
                    }
                    None => {
                        consecutive_failures += 1;
                        if consecutive_failures >= 50 {
                            break;
                        }
                    }
                }
                if queue.is_empty() {
                    continue;
                }
                if let Some(slot) = busy.iter().position(|occupied| !occupied)
                    && !self.budget_expired(deadline)
                    && let Some(task) = queue.pop_front()
                    && task_senders[slot].send(task).is_ok()
                {
                    busy[slot] = true;
                    in_flight += 1;
                }
            }
            drop(task_senders);
        });
        enriched
    }

    fn load_catalog_index(&self, max_items: usize) -> Vec<SkillMeta> {
        const CATALOG_CACHE_KEY: &str = "clawhub_catalog_v1";
        if let Some(cached) = self.cached_metas(CATALOG_CACHE_KEY) {
            return cached;
        }
        let url = format!("{}/skills", self.base_url);
        let mut cursor: Option<String> = None;
        let mut seen = BTreeSet::new();
        let mut results = Vec::new();
        let mut partial = false;
        let initial = if max_items > 0 {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(2)
        };
        // Interactive browse keeps a wall-clock budget so a cold catalog walk cannot block for
        // minutes; the offline index builder (max_items == 0) walks to exhaustion instead.
        let deadline = (max_items > 0).then(|| self.now_secs() + self.catalog_budget.as_secs_f64());
        for _ in 0..750 {
            if self.budget_expired(deadline) {
                partial = true;
                break;
            }
            let limit_text = "200".to_owned();
            let mut query: Vec<(&str, &str)> = vec![("limit", &limit_text)];
            if let Some(cursor) = cursor.as_deref() {
                query.push(("cursor", cursor));
            }
            let Some(data) = self.get_json_retry(&url, &query, 5, Duration::from_secs(8), initial)
            else {
                partial = true;
                break;
            };
            let Some(items) = data.get("items").and_then(Value::as_array) else {
                break;
            };
            if items.is_empty() {
                break;
            }
            for item in items {
                let Some(object) = item.as_object() else {
                    continue;
                };
                let Some(meta) = Self::item_to_meta(object) else {
                    continue;
                };
                if seen.insert(meta.identifier.clone()) {
                    results.push(meta);
                }
            }
            cursor = data
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            if cursor.is_none() {
                break;
            }
            if max_items > 0 && results.len() >= max_items {
                partial = true;
                break;
            }
        }
        if !partial {
            self.cache_metas(CATALOG_CACHE_KEY, &results);
        }
        results
    }
}

impl SkillSource for ClawHubSource {
    fn source_id(&self) -> &str {
        "clawhub"
    }

    fn enrich_owners(&self, skills: &mut [SkillMeta], budget: Option<Duration>) -> usize {
        ClawHubSource::enrich_owners(self, skills, budget)
    }

    fn search(&self, query: &str, limit: usize) -> Vec<SkillMeta> {
        let query = query.trim();
        if query.is_empty() {
            let catalog = self.load_catalog_index(limit);
            return catalog.into_iter().take(limit).collect();
        }
        let catalog_hits = self.search_catalog(query, limit);
        if !catalog_hits.is_empty() {
            return catalog_hits;
        }
        let results = self.listing_search(query, limit);
        if !results.is_empty() {
            return results;
        }
        // Exact slug lookup fallback for identifiers like `@owner/slug`.
        self.inspect(query).into_iter().collect()
    }

    fn inspect(&self, identifier: &str) -> Option<SkillMeta> {
        let (slug, expected_owner, data) = self.skill_detail(identifier)?;
        let owner = expected_owner.or_else(|| Self::owner_from_payload(&data));
        let mut object = data;
        object
            .entry("slug".to_owned())
            .or_insert_with(|| json!(slug));
        let mut meta = Self::item_to_meta(&object)?;
        if let Some(owner) = owner {
            meta.identifier = format!("@{owner}/{slug}");
            meta.extra.insert("owner".into(), json!(owner));
        }
        Some(meta)
    }

    fn fetch(&self, identifier: &str) -> Option<SkillBundle> {
        let (slug, requested_owner, skill_data) = self.skill_detail(identifier)?;
        let owner = requested_owner.or_else(|| Self::owner_from_payload(&skill_data));
        let version = self.resolve_latest_version(&slug, &skill_data, owner.as_deref())?;
        let mut files = self.download_zip(&slug, &version, owner.as_deref());
        if !files.contains_key("SKILL.md") {
            let url = format!("{}/skills/{slug}/versions/{version}", self.base_url);
            let query: Vec<(&str, &str)> = owner
                .as_deref()
                .map(|value| vec![("owner", value)])
                .unwrap_or_default();
            if let Some(version_data) = self.client.json(&url, &BTreeMap::new(), &query)
                && let Some(object) = Self::coerce_skill_payload(version_data)
                && Self::owner_matches(owner.as_deref(), &object)
            {
                files = self.extract_files(&object);
                if !files.contains_key("SKILL.md")
                    && let Some(Value::Object(nested)) = object.get("version")
                {
                    files = self.extract_files(nested);
                }
            }
        }
        if !files.contains_key("SKILL.md") {
            return None;
        }
        let identifier = owner
            .as_deref()
            .map(|owner| format!("@{owner}/{slug}"))
            .unwrap_or_else(|| slug.clone());
        let source_url = format!("{}/skills/{slug}", self.base_url);
        Some(SkillBundle {
            name: slug,
            files,
            source: "clawhub".into(),
            identifier,
            trust_level: "community".into(),
            metadata: json!({"source_url": source_url}),
        })
    }

    fn trust_level_for(&self, _identifier: &str) -> String {
        "community".into()
    }
}

// ── Direct URL ───────────────────────────────────────────────────────────────────────────────

pub struct UrlSource {
    client: HubClient,
}

impl UrlSource {
    pub fn new(client: HubClient) -> Self {
        Self { client }
    }

    fn matches(identifier: &str) -> bool {
        let ident = identifier.trim();
        let lowered = ident.to_ascii_lowercase();
        if !(lowered.starts_with("http://") || lowered.starts_with("https://"))
            || ident.contains("/.well-known/skills/")
            || ident.trim_end_matches('/').ends_with("/index.json")
        {
            return false;
        }
        reqwest::Url::parse(ident)
            .map(|url| url.path().to_ascii_lowercase().ends_with(".md"))
            .unwrap_or(false)
    }

    pub fn valid_skill_name(name: &str) -> bool {
        let candidate = name.trim().to_ascii_lowercase();
        if candidate.is_empty()
            || matches!(
                candidate.as_str(),
                "skill" | "readme" | "index" | "unnamed-skill"
            )
        {
            return false;
        }
        let mut chars = candidate.chars();
        chars.next().is_some_and(|ch| ch.is_ascii_lowercase())
            && chars
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '_' | '-'))
    }

    fn resolve_skill_name(frontmatter: &Map<String, Value>, url: &str) -> Option<String> {
        if let Some(name) = frontmatter_string(frontmatter, "name")
            && Self::valid_skill_name(&name)
        {
            return Some(name.trim().to_owned());
        }
        let parsed = reqwest::Url::parse(url).ok()?;
        let parts: Vec<&str> = parsed
            .path()
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
        if parts.len() >= 2
            && parts
                .last()
                .is_some_and(|part| part.eq_ignore_ascii_case("skill.md"))
            && Self::valid_skill_name(parts[parts.len() - 2])
        {
            return Some(parts[parts.len() - 2].to_owned());
        }
        let candidate = parts
            .last()
            .map(|part| {
                part.strip_suffix(".md")
                    .or_else(|| part.strip_suffix(".MD"))
                    .unwrap_or(part)
            })
            .unwrap_or("");
        Self::valid_skill_name(candidate).then(|| candidate.to_owned())
    }

    fn load(&self, identifier: &str) -> Option<LoadedSkill> {
        if !Self::matches(identifier) {
            return None;
        }
        let url = identifier.trim().to_owned();
        let text = self.client.get_text(&url, &BTreeMap::new())?;
        let frontmatter = parse_frontmatter(&text);
        let name = Self::resolve_skill_name(&frontmatter, &url);
        Some((url, text, frontmatter, name))
    }
}

fn query_is_concrete(query: &str) -> bool {
    query.split('&').all(|part| {
        if let Some((key, _)) = part.split_once('=') {
            !key.is_empty()
        } else {
            !part.is_empty()
                && part.chars().all(|ch| {
                    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '~' | '%' | '.')
                })
                && !part.contains('.')
                && !part.contains('?')
                && !part.contains('[')
        }
    })
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(value) = bytes
                .get(index + 1..index + 3)
                .and_then(|pair| std::str::from_utf8(pair).ok())
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
        {
            out.push(value);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Safe local support-file references (`references/`, `templates/`, `scripts/`, `assets/`,
/// `examples/` and same-directory links) from SKILL.md; `None` on traversal (fail closed).
pub fn referenced_support_paths(skill_md: &str) -> Option<BTreeSet<String>> {
    static SUSPICIOUS: OnceLock<Regex> = OnceLock::new();
    static LOCAL: OnceLock<Regex> = OnceLock::new();
    static SAME: OnceLock<Regex> = OnceLock::new();
    let suspicious = SUSPICIOUS.get_or_init(|| {
        Regex::new(r#"(?i)(?:references|templates|scripts|assets|examples)/(?:[^\s)`\"'<>]*/)?\.\.(?:/|$)"#)
            .unwrap()
    });
    let local = LOCAL.get_or_init(|| {
        Regex::new(r#"(?:\]\(|`|(?:^|[\s"']))((?:references|templates|scripts|assets|examples)/[^\s)`"'<>]+)"#)
            .unwrap()
    });
    let same = SAME.get_or_init(|| Regex::new(r#"\]\(([^)\s"'<>]+)"#).unwrap());
    let normalized = skill_md.replace('\\', "/");
    if suspicious.is_match(&normalized) {
        return None;
    }
    let mut paths = BTreeSet::new();
    for caps in local.captures_iter(&normalized) {
        let candidate = caps[1].trim_end_matches(['.', ',', ';', ':']);
        let parsed = reqwest::Url::parse(&format!("https://example.invalid/{candidate}")).ok()?;
        let raw = percent_decode(parsed.path().trim_start_matches('/'));
        if candidate.ends_with('?')
            || raw.contains(['*', '?', '[', ']'])
            || (parsed
                .query()
                .is_some_and(|query| !query_is_concrete(query)))
        {
            continue;
        }
        let safe = validate_bundle_rel_path(&raw, true).ok()?;
        let top = safe.split('/').next().unwrap_or("");
        if ["references", "templates", "scripts", "assets", "examples"].contains(&top) {
            let base = safe.rsplit('/').next().unwrap_or("");
            if safe.contains(['*', '?', '<', '>'])
                || !base
                    .chars()
                    .last()
                    .is_some_and(|ch| ch.is_ascii_alphanumeric())
            {
                continue;
            }
            paths.insert(safe);
        }
    }
    for caps in same.captures_iter(&normalized) {
        let raw_link = caps[1].trim_end_matches(['.', ',', ';', ':']);
        if raw_link.is_empty()
            || raw_link.contains("://")
            || raw_link.starts_with(['#', '/'])
            || raw_link.starts_with("mailto:")
        {
            continue;
        }
        let parsed = reqwest::Url::parse(&format!("https://example.invalid/{raw_link}")).ok()?;
        let name = percent_decode(parsed.path().trim_start_matches('/'));
        if name.starts_with("..") {
            continue;
        }
        if name.contains('/')
            || name.eq_ignore_ascii_case("skill.md")
            || !name.contains('.')
            || name.trim_start_matches('.').is_empty()
            || !name
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '.')
        {
            continue;
        }
        let safe = validate_bundle_rel_path(&name, true).ok()?;
        paths.insert(safe);
    }
    Some(paths)
}

impl SkillSource for UrlSource {
    fn source_id(&self) -> &str {
        "url"
    }

    fn search(&self, _query: &str, _limit: usize) -> Vec<SkillMeta> {
        Vec::new()
    }

    fn inspect(&self, identifier: &str) -> Option<SkillMeta> {
        let (url, _text, frontmatter, name) = self.load(identifier)?;
        Some(SkillMeta {
            name: name.clone().unwrap_or_default(),
            description: frontmatter_string(&frontmatter, "description").unwrap_or_default(),
            source: "url".into(),
            identifier: url.clone(),
            trust_level: "community".into(),
            repo: None,
            path: name.clone(),
            tags: frontmatter_tags(&frontmatter),
            extra: {
                let mut extra = Map::new();
                extra.insert("url".into(), json!(url));
                extra.insert("awaiting_name".into(), json!(name.is_none()));
                extra
            },
        })
    }

    fn fetch(&self, identifier: &str) -> Option<SkillBundle> {
        let (url, text, _frontmatter, name) = self.load(identifier)?;
        let referenced = referenced_support_paths(&text)?;
        let mut files = BTreeMap::new();
        files.insert("SKILL.md".into(), text.clone().into_bytes());
        let parsed = reqwest::Url::parse(&url).ok()?;
        let base = format!(
            "{}/",
            url.rsplit_once('/').map(|(base, _)| base).unwrap_or(&url)
        );
        let origin = (
            parsed.scheme().to_owned(),
            parsed.host_str()?.to_owned(),
            parsed.port_or_known_default(),
        );
        for rel_path in referenced {
            let Ok(relative) = reqwest::Url::parse(&format!("{base}{}", encode_path(&rel_path)))
            else {
                continue;
            };
            let relative_origin = (
                relative.scheme().to_owned(),
                relative.host_str().unwrap_or("").to_owned(),
                relative.port_or_known_default(),
            );
            if relative_origin != origin {
                return None;
            }
            if let Some(bytes) = self.client.get_bytes(relative.as_str(), &BTreeMap::new()) {
                files.insert(rel_path, bytes);
            }
        }
        let skill_name = if let Some(name) = name {
            validate_skill_name(&name).ok()?
        } else {
            String::new()
        };
        Some(SkillBundle {
            name: skill_name.clone(),
            files,
            source: "url".into(),
            identifier: url.clone(),
            trust_level: "community".into(),
            metadata: json!({"url": url, "source_url": url, "awaiting_name": skill_name.is_empty()}),
        })
    }
}
