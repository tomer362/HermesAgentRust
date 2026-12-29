//! Remote Skills Hub composition: settings, source router, unified search, identifier
//! resolution, bundle download and update checks.
//!
//! Remote adapters are injectable and loopback-testable. The CLI enables them when an endpoint
//! override is configured or `HERMES_SKILLS_HUB_REMOTE` is truthy, so offline/CI runs never make
//! uncontrolled network calls; library callers construct a router directly with any
//! [`super::http::HttpClient`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

use serde_json::{Value, json};

use super::cache::IndexCache;
use super::hermes_index::{DEFAULT_HERMES_INDEX_URL, HermesIndexSource};
use super::http::HubClient;
use super::registries::{BrowseShSource, LobeHubSource, WellKnownSource};
use super::sources::{
    ClawHubSource, GitHubSource, GitHubTap, OfficialSource, SkillBundle, SkillMeta, SkillSource,
    SkillsShSource, UrlSource, dedupe_by_trust, default_github_taps,
};

pub const GITHUB_API_ENV: &str = "HERMES_SKILLS_HUB_GITHUB_API_URL";
pub const GITHUB_RAW_ENV: &str = "HERMES_SKILLS_HUB_GITHUB_RAW_URL";
pub const CLAWHUB_ENV: &str = "HERMES_SKILLS_HUB_CLAWHUB_URL";
pub const SKILLS_SH_ENV: &str = "HERMES_SKILLS_HUB_SKILLS_SH_URL";
pub const HERMES_INDEX_ENV: &str = "HERMES_SKILLS_HUB_HERMES_INDEX_URL";
pub const LOBEHUB_ENV: &str = "HERMES_SKILLS_HUB_LOBEHUB_URL";
pub const BROWSE_SH_ENV: &str = "HERMES_SKILLS_HUB_BROWSE_SH_URL";
pub const OPTIONAL_ENV: &str = "HERMES_SKILLS_HUB_OPTIONAL_SKILLS";
pub const REMOTE_ENV: &str = "HERMES_SKILLS_HUB_REMOTE";

fn truthy(value: Option<String>) -> bool {
    value.is_some_and(|text| {
        !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no" | "off"
        )
    })
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            hermes_config::credentials::get(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
}

#[derive(Clone, Debug)]
type SourceDoneCallback<'a> = &'a (dyn Fn(&str, usize) + Sync);

pub struct HubSettings {
    pub api_base: String,
    pub raw_base: String,
    pub clawhub_base: String,
    pub skills_sh_base: String,
    pub hermes_index_url: String,
    pub lobehub_base: String,
    pub browse_sh_base: String,
    pub index_cache_dir: Option<PathBuf>,
    pub optional_dir: Option<PathBuf>,
    pub github_token: Option<String>,
    pub allow_private: bool,
    pub remote_enabled: bool,
}

impl Default for HubSettings {
    fn default() -> Self {
        Self {
            api_base: "https://api.github.com".into(),
            raw_base: "https://raw.githubusercontent.com".into(),
            clawhub_base: "https://clawhub.ai/api/v1".into(),
            skills_sh_base: "https://skills.sh".into(),
            hermes_index_url: DEFAULT_HERMES_INDEX_URL.into(),
            lobehub_base: LobeHubSource::DEFAULT_BASE_URL.into(),
            browse_sh_base: BrowseShSource::DEFAULT_BASE_URL.into(),
            index_cache_dir: None,
            optional_dir: None,
            github_token: None,
            allow_private: false,
            remote_enabled: false,
        }
    }
}

impl HubSettings {
    pub fn from_env(profile: &Path) -> Self {
        let mut settings = Self::default();
        let mut overridden = false;
        for (env_name, target) in [
            (GITHUB_API_ENV, &mut settings.api_base),
            (GITHUB_RAW_ENV, &mut settings.raw_base),
            (CLAWHUB_ENV, &mut settings.clawhub_base),
            (SKILLS_SH_ENV, &mut settings.skills_sh_base),
            (HERMES_INDEX_ENV, &mut settings.hermes_index_url),
            (LOBEHUB_ENV, &mut settings.lobehub_base),
            (BROWSE_SH_ENV, &mut settings.browse_sh_base),
        ] {
            if let Some(value) = env_value(env_name) {
                *target = value.trim_end_matches('/').to_owned();
                overridden = true;
            }
        }
        settings.index_cache_dir = Some(profile.join("skills").join(".hub").join("index-cache"));
        if let Some(dir) = env_value(OPTIONAL_ENV).or_else(|| env_value("HERMES_OPTIONAL_SKILLS")) {
            let path = PathBuf::from(dir);
            if path.is_dir() {
                settings.optional_dir = Some(path);
            }
        } else {
            let path = crate::skills_sync::optional::optional_dir();
            if let Some(path) = path {
                settings.optional_dir = Some(path);
            }
        }
        settings.github_token = env_value("GITHUB_TOKEN").or_else(|| env_value("GH_TOKEN"));
        settings.allow_private = truthy(env_value("HERMES_ALLOW_PRIVATE_URLS"))
            || truthy(env_value("HERMES_SKILLS_HUB_ALLOW_PRIVATE_URLS"));
        if !settings.allow_private {
            let config = hermes_config::skills::read_skills_config(profile);
            settings.allow_private = config
                .get("security")
                .and_then(|section| section.get("allow_private_urls"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        }
        settings.remote_enabled = overridden || truthy(env_value(REMOTE_ENV));
        settings
    }

    pub fn client(&self) -> HubClient {
        HubClient::default_network().with_allow_private(self.allow_private)
    }
}

pub struct HubRouter {
    sources: Vec<Box<dyn SkillSource>>,
}

/// One paginated browse result across selected adapters (`browse_skills` / `do_browse`).
#[derive(Clone, Debug)]
pub struct BrowsePage {
    pub items: Vec<SkillMeta>,
    pub page: usize,
    pub total_pages: usize,
    pub total: usize,
    pub source_counts: BTreeMap<String, usize>,
}

impl HubRouter {
    pub fn new(sources: Vec<Box<dyn SkillSource>>) -> Self {
        Self { sources }
    }

    pub fn from_settings(settings: &HubSettings, custom_taps: Vec<GitHubTap>) -> Self {
        let client = settings.client();
        let mut taps = default_github_taps();
        taps.extend(custom_taps);
        let github = GitHubSource::new(client.clone())
            .with_bases(&settings.api_base, &settings.raw_base)
            .with_token(settings.github_token.clone())
            .with_taps(taps);
        let cache = settings
            .index_cache_dir
            .as_ref()
            .map(|dir| IndexCache::with_default_ttl(dir.clone()));
        let mut sources: Vec<Box<dyn SkillSource>> = Vec::new();
        if let Some(optional_dir) = settings.optional_dir.clone() {
            sources.push(Box::new(OfficialSource::new(
                optional_dir,
                Some(github.clone()),
            )));
        }
        if settings.remote_enabled {
            let index =
                HermesIndexSource::new(client.clone(), github.clone(), &settings.hermes_index_url)
                    .with_cache_file(
                        settings
                            .index_cache_dir
                            .as_ref()
                            .map(|dir| dir.join("hermes-index.json")),
                    );
            sources.push(Box::new(index));
            sources.push(Box::new(
                SkillsShSource::new(client.clone(), &settings.skills_sh_base, github.clone())
                    .with_cache(cache.clone()),
            ));
            sources.push(Box::new(WellKnownSource::new(client.clone())));
            sources.push(Box::new(UrlSource::new(client.clone())));
            sources.push(Box::new(github));
            sources.push(Box::new(
                ClawHubSource::new(client.clone(), &settings.clawhub_base)
                    .with_cache(cache.clone()),
            ));
            sources.push(Box::new(
                LobeHubSource::new(client.clone(), &settings.lobehub_base)
                    .with_cache(cache.clone()),
            ));
            sources.push(Box::new(
                BrowseShSource::new(client, &settings.browse_sh_base).with_cache(cache),
            ));
        }
        Self { sources }
    }

    pub fn source_ids(&self) -> Vec<String> {
        self.sources
            .iter()
            .map(|source| source.source_id().to_owned())
            .collect()
    }

    fn source_matches_filter(filter: &str, source_id: &str) -> bool {
        filter == "all"
            || filter == source_id
            || (filter == "skills.sh" && source_id == "skills-sh")
            || (filter == "browse.sh" && source_id == "browse-sh")
            || (filter == "official" && source_id == "official")
            || (filter != "all" && source_id == "official")
            || (filter == "hub"
                && matches!(
                    source_id,
                    "github"
                        | "clawhub"
                        | "skills-sh"
                        | "url"
                        | "hermes-index"
                        | "well-known"
                        | "lobehub"
                        | "browse-sh"
                ))
    }

    /// Provider filters accepted like upstream `--source nvidia` / `openai` / `anthropic` ...
    pub fn provider_filter_of(filter: &str) -> Option<String> {
        let value = filter.trim().to_ascii_lowercase();
        let known = [
            "nvidia",
            "openai",
            "anthropic",
            "huggingface",
            "voltagent",
            "gstack",
            "minimax",
            "wandb",
            "qdrant",
            "pinecone",
            "notion",
            "airtable",
            "shopify",
        ];
        known.contains(&value.as_str()).then_some(value)
    }

    /// Search every selected source in parallel (bounded worker pool), dedupe by identifier
    /// keeping higher trust, and sort with higher-trust entries first (stable within rank).
    pub fn search(&self, query: &str, source_filter: &str, limit: usize) -> Vec<SkillMeta> {
        let (all, _) = self.search_with_progress(query, source_filter, limit, None);
        let mut deduped = dedupe_by_trust(all.iter());
        deduped.sort_by_key(|meta| match meta.trust_level.as_str() {
            "builtin" => 0,
            "trusted" => 1,
            _ => 2,
        });
        deduped.truncate(limit.max(1));
        deduped
    }

    fn provider_matches(meta: &SkillMeta, want: &str) -> bool {
        meta.extra
            .get("provider")
            .and_then(Value::as_str)
            .is_some_and(|value| value.trim().eq_ignore_ascii_case(want))
    }

    fn run_selected_sources(
        &self,
        selected: &[(usize, usize)],
        query_lower: &str,
        provider: Option<&str>,
    ) -> Vec<(usize, String, Vec<SkillMeta>)> {
        if selected.is_empty() {
            return Vec::new();
        }
        let next = AtomicUsize::new(0);
        let (sender, receiver) = mpsc::channel();
        let workers = selected.len().min(8);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let sender = sender.clone();
                let next = &next;
                scope.spawn(move || {
                    loop {
                        let slot = next.fetch_add(1, Ordering::Relaxed);
                        if slot >= selected.len() {
                            break;
                        }
                        let (source_index, limit) = selected[slot];
                        let source = &self.sources[source_index];
                        let results =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                source.search_with_provider(
                                    query_lower,
                                    limit,
                                    provider.unwrap_or(""),
                                )
                            }))
                            .unwrap_or_default();
                        let _ = sender.send((slot, source.source_id().to_owned(), results));
                    }
                });
            }
            drop(sender);
        });
        let mut slots: Vec<Option<(String, Vec<SkillMeta>)>> = vec![None; selected.len()];
        while let Ok((slot, id, results)) = receiver.recv() {
            if slot < slots.len() {
                slots[slot] = Some((id, results));
            }
        }
        slots
            .into_iter()
            .enumerate()
            .filter_map(|(slot, value)| value.map(|(id, results)| (slot, id, results)))
            .collect()
    }

    /// Search selected sources concurrently and report per-source completion counts through
    /// `on_source_done` (the deterministic seam used by CLI progress surfaces/tests).
    pub fn search_with_progress(
        &self,
        query: &str,
        source_filter: &str,
        limit: usize,
        on_source_done: Option<SourceDoneCallback<'_>>,
    ) -> (Vec<SkillMeta>, BTreeMap<String, usize>) {
        let query_lower = query.trim().to_lowercase();
        let provider = Self::provider_filter_of(source_filter);
        let effective = provider.as_deref().unwrap_or(source_filter);
        let selected: Vec<(usize, usize)> = self
            .sources
            .iter()
            .enumerate()
            .filter_map(|(index, source)| {
                let selected = if provider.is_some() {
                    true
                } else {
                    Self::source_matches_filter(effective, source.source_id())
                };
                selected.then_some((index, limit.max(1)))
            })
            .collect();
        let completed = self.run_selected_sources(&selected, &query_lower, provider.as_deref());
        let mut all = Vec::new();
        let mut counts = BTreeMap::new();
        for (_slot, id, results) in completed {
            let results: Vec<SkillMeta> = if let Some(want) = provider.as_deref() {
                results
                    .into_iter()
                    .filter(|meta| Self::provider_matches(meta, want))
                    .collect()
            } else {
                results
            };
            if let Some(callback) = on_source_done {
                callback(&id, results.len());
            }
            counts.insert(id, results.len());
            all.extend(results);
        }
        (all, counts)
    }

    fn browse_source_limit(source_id: &str) -> usize {
        match source_id {
            "hermes-index" => 1_000_000,
            "official" | "skills-sh" | "github" => 200,
            "well-known" => 50,
            "clawhub" | "lobehub" | "browse-sh" => 500,
            _ => 200,
        }
    }

    /// Paginated browse over all selected adapters, official entries first (`browse_skills`).
    pub fn browse(&self, source_filter: &str, page: usize, page_size: usize) -> BrowsePage {
        let page_size = page_size.clamp(1, 100);
        let provider = Self::provider_filter_of(source_filter);
        let effective = provider.as_deref().unwrap_or(source_filter);
        let selected: Vec<(usize, usize)> = self
            .sources
            .iter()
            .enumerate()
            .filter_map(|(index, source)| {
                let selected = if provider.is_some() {
                    true
                } else {
                    Self::source_matches_filter(effective, source.source_id())
                };
                selected.then_some((index, Self::browse_source_limit(source.source_id())))
            })
            .collect();
        let completed = self.run_selected_sources(&selected, "", provider.as_deref());
        let mut all = Vec::new();
        let mut source_counts = BTreeMap::new();
        for (_slot, id, results) in completed {
            let results: Vec<SkillMeta> = if let Some(want) = provider.as_deref() {
                results
                    .into_iter()
                    .filter(|meta| Self::provider_matches(meta, want))
                    .collect()
            } else {
                results
            };
            source_counts.insert(id, results.len());
            all.extend(results);
        }
        let mut deduped = dedupe_by_trust(all.iter());
        deduped.sort_by(|a, b| {
            let rank = |meta: &SkillMeta| match meta.trust_level.as_str() {
                "builtin" => 2,
                "trusted" => 1,
                _ => 0,
            };
            rank(b)
                .cmp(&rank(a))
                .then_with(|| (a.source != "official").cmp(&(b.source != "official")))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.identifier.cmp(&b.identifier))
        });
        let total = deduped.len();
        let total_pages = total.max(1).div_ceil(page_size);
        let page = page.clamp(1, total_pages);
        let start = (page - 1) * page_size;
        let items = deduped.into_iter().skip(start).take(page_size).collect();
        BrowsePage {
            items,
            page,
            total_pages,
            total,
            source_counts,
        }
    }

    /// Batch owner enrichment across adapters that support it (ClawHub detail API).
    pub fn enrich_owners(
        &self,
        skills: &mut [SkillMeta],
        budget: Option<std::time::Duration>,
    ) -> usize {
        let mut enriched = 0;
        for source in &self.sources {
            let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                source.enrich_owners(skills, budget)
            }))
            .unwrap_or(0);
            enriched += handled;
        }
        enriched
    }

    fn candidate_sources<'a>(&'a self, source_id: Option<&str>) -> Vec<&'a dyn SkillSource> {
        match source_id.filter(|value| !value.is_empty()) {
            Some(pin) => self
                .sources
                .iter()
                .map(|source| source.as_ref())
                .filter(|source| {
                    let id = source.source_id();
                    id == pin
                        || (pin == "skills.sh" && id == "skills-sh")
                        || (pin == "local" && id == "local")
                })
                .collect(),
            None => self.sources.iter().map(|source| source.as_ref()).collect(),
        }
    }

    /// Find metadata for a full identifier from the first source that claims it.
    pub fn inspect(&self, identifier: &str, source_id: Option<&str>) -> Option<SkillMeta> {
        for source in self.candidate_sources(source_id) {
            if let Some(meta) = source.inspect(identifier.trim()) {
                return Some(meta);
            }
        }
        None
    }

    /// Fetch a skill bundle from the first source that claims the identifier.
    pub fn fetch(&self, identifier: &str, source_id: Option<&str>) -> Option<SkillBundle> {
        for source in self.candidate_sources(source_id) {
            if let Some(bundle) = source.fetch(identifier.trim()) {
                return Some(bundle);
            }
        }
        None
    }

    /// `(meta, bundle, source_id)` from one adapter so metadata and bytes never mix registries.
    pub fn resolve(
        &self,
        identifier: &str,
        source_id: Option<&str>,
    ) -> Option<(Option<SkillMeta>, SkillBundle, String)> {
        for source in self.candidate_sources(source_id) {
            let meta = source.inspect(identifier.trim());
            if let Some(bundle) = source.fetch(identifier.trim()) {
                let meta = meta.or_else(|| source.inspect(identifier.trim()));
                return Some((meta, bundle, source.source_id().to_owned()));
            }
        }
        None
    }

    fn exact_name_hits<'a>(results: &'a [SkillMeta], query: &str) -> Vec<&'a SkillMeta> {
        let lowered = query.trim().to_lowercase();
        let hits: Vec<&SkillMeta> = results
            .iter()
            .filter(|meta| meta.name.trim().to_lowercase() == lowered)
            .collect();
        if !hits.is_empty() {
            return hits;
        }
        let key: String = lowered
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric())
            .collect();
        if key.is_empty() {
            return Vec::new();
        }
        let slug_key = |value: &str| -> String {
            value
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect()
        };
        results
            .iter()
            .filter(|meta| {
                slug_key(&meta.name) == key
                    || meta
                        .identifier
                        .rsplit('/')
                        .next()
                        .is_some_and(|slug| slug_key(slug) == key)
            })
            .collect()
    }

    /// Resolve a short name or identifier to its full identifier. Short names search all sources
    /// and accept a single exact match (or a unique official match); ambiguous results are
    /// reported as an error with candidates.
    pub fn resolve_identifier(&self, input: &str, source_filter: &str) -> Result<String, String> {
        let raw = input.trim();
        if raw.is_empty() {
            return Err("skill identifier is required".to_owned());
        }
        let is_url = raw.starts_with("http://") || raw.starts_with("https://");
        if is_url || raw.contains('/') {
            return Ok(raw.to_owned());
        }
        let results = self.search(raw, source_filter, 20);
        let exact = Self::exact_name_hits(&results, raw);
        match exact.as_slice() {
            [one] => return Ok(one.identifier.clone()),
            many if many.len() > 1 => {
                let official: Vec<_> = many
                    .iter()
                    .filter(|meta| meta.source == "official")
                    .collect();
                if official.len() == 1 {
                    return Ok(official[0].identifier.clone());
                }
                let lines: Vec<String> = many
                    .iter()
                    .map(|meta| {
                        format!(
                            "  {} ({}, {})",
                            meta.identifier, meta.source, meta.trust_level
                        )
                    })
                    .collect();
                return Err(format!(
                    "Multiple skills named '{raw}' found - use the full identifier:\n{}",
                    lines.join("\n")
                ));
            }
            _ => {}
        }
        if results.is_empty() {
            return Err(format!("No skill named '{raw}' found in any source."));
        }
        let suggestions: Vec<String> = results
            .iter()
            .take(5)
            .map(|meta| format!("  {} - {}", meta.name, meta.identifier))
            .collect();
        Err(format!(
            "No exact match for '{raw}'. Did you mean one of these?\n{}",
            suggestions.join("\n")
        ))
    }

    /// Update-check rows for installed hub skills using this router's sources. Entries whose
    /// install directory is invalid/missing are reported without a network fetch; entries with a
    /// matching recorded `source_revision` skip the bundle download entirely.
    pub fn check_for_updates(&self, profile: &Path, name: Option<&str>) -> Vec<Value> {
        let installed = super::list_installed(profile);
        let mut results = Vec::new();
        for entry in installed {
            let skill_name = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if let Some(name) = name
                && name != skill_name
            {
                continue;
            }
            let identifier = entry
                .get("identifier")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let source_name = entry
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let install_path = entry
                .get("install_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            let row = |status: &str| {
                json!({
                    "name": skill_name,
                    "identifier": identifier,
                    "source": source_name,
                    "status": status,
                })
            };
            let path = match super::resolve_lock_path_for_check(profile, install_path, &skill_name)
            {
                Ok(path) => path,
                Err(_) => {
                    results.push(row("invalid_install"));
                    continue;
                }
            };
            if !path.is_dir() {
                results.push(row("orphaned"));
                continue;
            }
            let matching: Vec<&Box<dyn SkillSource>> = self
                .sources
                .iter()
                .filter(|source| {
                    let id = source.source_id();
                    id == source_name || (source_name == "skills.sh" && id == "skills-sh")
                })
                .collect();
            if matching.is_empty() {
                results.push(row("unavailable"));
                continue;
            }
            let recorded = entry
                .get("metadata")
                .and_then(|metadata| metadata.get("source_revision"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !recorded.is_empty()
                && matching.iter().any(|source| {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        source.current_revision(&identifier) == recorded
                    }))
                    .unwrap_or(false)
                })
            {
                let content_hash = entry
                    .get("content_hash")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                results.push(json!({
                    "name": skill_name,
                    "identifier": identifier,
                    "source": source_name,
                    "status": "up_to_date",
                    "current_hash": content_hash,
                    "latest_hash": content_hash,
                }));
                continue;
            }
            let mut bundle = None;
            for source in matching {
                bundle = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    source.fetch(&identifier)
                }))
                .unwrap_or(None);
                if bundle.is_some() {
                    break;
                }
            }
            let Some(bundle) = bundle else {
                results.push(row("unavailable"));
                continue;
            };
            let current_hash = entry
                .get("content_hash")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let latest_hash = bundle.content_hash();
            let status = if current_hash == latest_hash {
                "up_to_date"
            } else {
                "update_available"
            };
            results.push(json!({
                "name": skill_name,
                "identifier": identifier,
                "source": source_name,
                "status": status,
                "current_hash": current_hash,
                "latest_hash": latest_hash,
                "bundle": status == "update_available",
            }));
        }
        results
    }
}

/// Build the CLI router from environment/profile settings; returns `None` when remote adapters
/// are disabled and no local official optional-skills directory is configured.
pub fn router_from_env(profile: &Path) -> Option<HubRouter> {
    let settings = HubSettings::from_env(profile);
    if !settings.remote_enabled && settings.optional_dir.is_none() {
        return None;
    }
    let custom_taps = crate::skills_admin::list_taps(profile)
        .unwrap_or_default()
        .into_iter()
        .map(|tap| GitHubTap {
            repo: tap.repo,
            path: tap.path,
            bucket: None,
        })
        .collect();
    Some(HubRouter::from_settings(&settings, custom_taps))
}

/// Direct search helper merging source results without constructing a CLI router.
pub fn unified_search(
    router: &HubRouter,
    query: &str,
    source_filter: &str,
    limit: usize,
) -> Vec<SkillMeta> {
    router.search(query, source_filter, limit)
}

/// Update-check row shape for tests/helpers: status lookup.
pub fn update_status(rows: &[Value], name: &str) -> Option<String> {
    rows.iter()
        .find(|row| row.get("name").and_then(Value::as_str) == Some(name))
        .and_then(|row| row.get("status").and_then(Value::as_str))
        .map(str::to_owned)
}

/// Debug/tooling helper: settings with all bases overridden for a loopback fixture server.
pub fn loopback_settings(base_url: &str, optional_dir: Option<PathBuf>) -> HubSettings {
    let base = base_url.trim_end_matches('/');
    HubSettings {
        api_base: format!("{base}/github"),
        raw_base: format!("{base}/raw"),
        clawhub_base: format!("{base}/clawhub"),
        skills_sh_base: format!("{base}/skills-sh"),
        hermes_index_url: format!("{base}/hermes-index/skills-index.json"),
        lobehub_base: format!("{base}/lobehub"),
        browse_sh_base: format!("{base}/browse-sh"),
        index_cache_dir: None,
        optional_dir,
        github_token: None,
        allow_private: true,
        remote_enabled: true,
    }
}
