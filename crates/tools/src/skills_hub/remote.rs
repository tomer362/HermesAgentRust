//! Remote Skills Hub composition: settings, source router, unified search, identifier
//! resolution, bundle download and update checks.
//!
//! Remote adapters are injectable and loopback-testable. The CLI enables them when an endpoint
//! override is configured or `HERMES_SKILLS_HUB_REMOTE` is truthy, so offline/CI runs never make
//! uncontrolled network calls; library callers construct a router directly with any
//! [`super::http::HttpClient`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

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

type SourceDoneCallback<'a> = &'a (dyn Fn(&str, usize) + Sync);
type SourceResults = Vec<(usize, String, Vec<SkillMeta>)>;

#[derive(Clone, Debug)]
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

/// Upstream `parallel_search_sources` default overall wall-clock budget.
pub const DEFAULT_OVERALL_TIMEOUT_SECS: u64 = 30;
/// Upstream `_INDEX_MISS_FALLBACK_BUDGET`: cap on the fallback pass after an index miss.
pub const INDEX_MISS_FALLBACK_BUDGET_SECS: f64 = 8.0;
/// External API adapters the centralized index stands in for when available.
const API_SOURCE_IDS: [&str; 5] = ["github", "skills-sh", "clawhub", "lobehub", "well-known"];
/// Registries consulted after an index miss; GitHub stays out to protect its unauthenticated quota.
const INDEX_MISS_FALLBACK_IDS: [&str; 4] = ["skills-sh", "clawhub", "lobehub", "well-known"];

pub struct HubRouter {
    sources: Vec<Arc<dyn SkillSource>>,
    overall_timeout: Duration,
    index_miss_fallback_budget: Duration,
}

/// One paginated browse result across selected adapters (`browse_skills` / `do_browse`).
#[derive(Clone, Debug)]
pub struct BrowsePage {
    pub items: Vec<SkillMeta>,
    pub page: usize,
    pub total_pages: usize,
    pub total: usize,
    pub source_counts: BTreeMap<String, usize>,
    pub timed_out: Vec<String>,
}

impl HubRouter {
    pub fn new(sources: Vec<Box<dyn SkillSource>>) -> Self {
        Self {
            sources: sources.into_iter().map(Arc::from).collect(),
            overall_timeout: Duration::from_secs(DEFAULT_OVERALL_TIMEOUT_SECS),
            index_miss_fallback_budget: Duration::from_secs_f64(INDEX_MISS_FALLBACK_BUDGET_SECS),
        }
    }

    pub fn from_settings(settings: &HubSettings, custom_taps: Vec<GitHubTap>) -> Self {
        let client = settings.client();
        let mut taps = default_github_taps();
        taps.extend(custom_taps);
        let cache = settings
            .index_cache_dir
            .as_ref()
            .map(|dir| IndexCache::with_default_ttl(dir.clone()));
        let github = GitHubSource::new(client.clone())
            .with_bases(&settings.api_base, &settings.raw_base)
            .with_token(settings.github_token.clone())
            .with_taps(taps)
            .with_cache(cache.clone());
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
        Self::new(sources)
    }

    /// Override the overall fan-out wall-clock budget (tests/tooling; production 30s).
    #[must_use]
    pub fn with_overall_timeout(mut self, timeout: Duration) -> Self {
        self.overall_timeout = timeout;
        self
    }

    /// Override the index-miss fallback budget (tests/tooling; production 8s).
    #[must_use]
    pub fn with_index_miss_fallback_budget(mut self, budget: Duration) -> Self {
        self.index_miss_fallback_budget = budget;
        self
    }

    pub fn source_ids(&self) -> Vec<String> {
        self.sources
            .iter()
            .map(|source| source.source_id().to_owned())
            .collect()
    }

    /// Whether the adapter with `source_id` reports a usable catalog right now.
    pub fn source_is_available(&self, source_id: &str) -> bool {
        self.sources
            .iter()
            .find(|source| source.source_id() == source_id)
            .is_some_and(|source| self.is_source_available(source))
    }

    /// Whether the adapter with `source_id` hit a terminal upstream rate limit.
    pub fn source_is_rate_limited(&self, source_id: &str) -> bool {
        self.sources
            .iter()
            .find(|source| source.source_id() == source_id)
            .is_some_and(|source| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| source.is_rate_limited()))
                    .unwrap_or(false)
            })
    }

    /// Whether any adapter hit a terminal upstream rate limit during this router's work.
    pub fn is_rate_limited(&self) -> bool {
        self.sources.iter().any(|source| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| source.is_rate_limited()))
                .unwrap_or(false)
        })
    }

    /// Distinct 401-rejected credential labels across adapters, in source order.
    pub fn rejected_credentials(&self) -> Vec<String> {
        let mut labels = Vec::new();
        for source in &self.sources {
            let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                source.rejected_credentials()
            }))
            .unwrap_or_default();
            for label in rejected {
                if !labels.contains(&label) {
                    labels.push(label);
                }
            }
        }
        labels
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

    fn is_source_available(&self, source: &Arc<dyn SkillSource>) -> bool {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| source.is_available()))
            .unwrap_or(false)
    }

    /// Active adapters for a source filter: an available centralized index stands in for the
    /// external API registries when the filter is `all` (or a provider filter, which selects
    /// like `all`), avoiding duplicate questions/calls. `"official"` is always queried alongside
    /// an explicit source filter.
    fn select_sources(&self, source_filter: &str) -> (Vec<(usize, String)>, Option<String>) {
        let provider = Self::provider_filter_of(source_filter);
        let effective = if provider.is_some() {
            "all"
        } else {
            source_filter
        };
        let index_available = effective == "all"
            && self.sources.iter().any(|source| {
                source.source_id() == "hermes-index" && self.is_source_available(source)
            });
        let selected = self
            .sources
            .iter()
            .enumerate()
            .filter_map(|(index, source)| {
                let id = source.source_id();
                let allowed = provider.is_some() || Self::source_matches_filter(effective, id);
                if !allowed {
                    return None;
                }
                if index_available && API_SOURCE_IDS.contains(&id) {
                    return None;
                }
                Some((index, id.to_owned()))
            })
            .collect();
        (selected, provider)
    }

    /// Fan out selected `(source_index, per_source_limit)` pairs through a bounded worker pool
    /// until `deadline`. Workers are detached so a hung adapter cannot block the caller.
    fn fan_out(
        &self,
        selected: &[(usize, usize)],
        query: String,
        provider: Option<String>,
        deadline: Instant,
    ) -> (SourceResults, Vec<String>) {
        if selected.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let next = Arc::new(AtomicUsize::new(0));
        let selected_shared = Arc::new(selected.to_vec());
        let sources = self.sources.clone();
        let (sender, receiver) = mpsc::channel::<(usize, String, Vec<SkillMeta>)>();
        let workers = selected.len().min(8);
        for _ in 0..workers {
            let sender = sender.clone();
            let next = Arc::clone(&next);
            let selected = Arc::clone(&selected_shared);
            let sources = sources.clone();
            let query = query.clone();
            let provider = provider.clone();
            std::thread::spawn(move || {
                loop {
                    let slot = next.fetch_add(1, Ordering::Relaxed);
                    if slot >= selected.len() {
                        break;
                    }
                    let (source_index, limit) = selected[slot];
                    let source = &sources[source_index];
                    let results = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        source.search_with_provider(
                            &query,
                            limit,
                            provider.as_deref().unwrap_or(""),
                        )
                    }))
                    .unwrap_or_default();
                    let _ = sender.send((slot, source.source_id().to_owned(), results));
                }
            });
        }
        drop(sender);
        let mut slots: Vec<Option<(String, Vec<SkillMeta>)>> =
            (0..selected.len()).map(|_| None).collect();
        let mut completed = 0usize;
        while completed < selected.len() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            match receiver.recv_timeout(deadline.saturating_duration_since(now)) {
                Ok((slot, id, results)) => {
                    if slot < slots.len() && slots[slot].is_none() {
                        slots[slot] = Some((id, results));
                        completed += 1;
                    }
                }
                Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        let mut finished = Vec::new();
        let mut timed_out = Vec::new();
        for (slot, value) in slots.into_iter().enumerate() {
            match value {
                Some((id, results)) => finished.push((slot, id, results)),
                None => {
                    let (source_index, _) = selected[slot];
                    timed_out.push(self.sources[source_index].source_id().to_owned());
                }
            }
        }
        (finished, timed_out)
    }

    fn search_raw(
        &self,
        query: &str,
        source_filter: &str,
        limit_for: impl Fn(&str) -> usize,
        on_source_done: Option<SourceDoneCallback<'_>>,
    ) -> (Vec<SkillMeta>, BTreeMap<String, usize>, Vec<String>) {
        let query_lower = query.trim().to_lowercase();
        let (selected, provider) = self.select_sources(source_filter);
        let requested: Vec<(usize, usize)> = selected
            .iter()
            .map(|(index, id)| (*index, limit_for(id).max(1)))
            .collect();
        let deadline = Instant::now() + self.overall_timeout;
        let (finished, mut timed_out) =
            self.fan_out(&requested, query_lower.clone(), provider.clone(), deadline);
        let mut all = Vec::new();
        let mut counts = BTreeMap::new();
        for (_slot, id, results) in finished {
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
        // An available index displaced the API registries; if it returned no match for a
        // non-empty query, consult the displaced registries within a short fallback budget.
        let index_was_active = requested
            .iter()
            .any(|(index, _)| self.sources[*index].source_id() == "hermes-index");
        let index_missed = counts.get("hermes-index") == Some(&0)
            && !timed_out.iter().any(|id| id == "hermes-index");
        if !query.trim().is_empty() && provider.is_none() && index_was_active && index_missed {
            let active_ids: BTreeSet<String> = requested
                .iter()
                .map(|(index, _)| self.sources[*index].source_id().to_owned())
                .collect();
            let fallback: Vec<(usize, usize)> = self
                .sources
                .iter()
                .enumerate()
                .filter_map(|(index, source)| {
                    let id = source.source_id();
                    (INDEX_MISS_FALLBACK_IDS.contains(&id) && !active_ids.contains(id))
                        .then_some((index, limit_for(id).max(1)))
                })
                .collect();
            if !fallback.is_empty() {
                let fallback_deadline =
                    deadline.min(Instant::now() + self.index_miss_fallback_budget);
                let (finished, fallback_timed_out) =
                    self.fan_out(&fallback, query_lower, provider, fallback_deadline);
                for (_slot, id, results) in finished {
                    if let Some(callback) = on_source_done {
                        callback(&id, results.len());
                    }
                    counts.insert(id, results.len());
                    all.extend(results);
                }
                timed_out.extend(fallback_timed_out);
            }
        }
        timed_out.sort();
        (all, counts, timed_out)
    }

    /// Search every selected source in parallel (bounded worker pool, overall timeout), dedupe by
    /// identifier keeping higher trust, and sort with higher-trust entries first (stable within
    /// rank).
    pub fn search(&self, query: &str, source_filter: &str, limit: usize) -> Vec<SkillMeta> {
        let (all, _, _) = self.search_raw(query, source_filter, |_| limit.max(1), None);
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

    /// Search selected sources concurrently and report per-source completion counts through
    /// `on_source_done` (the deterministic seam used by CLI progress surfaces/tests).
    pub fn search_with_progress(
        &self,
        query: &str,
        source_filter: &str,
        limit: usize,
        on_source_done: Option<SourceDoneCallback<'_>>,
    ) -> (Vec<SkillMeta>, BTreeMap<String, usize>) {
        let (all, counts, _) =
            self.search_raw(query, source_filter, |_| limit.max(1), on_source_done);
        (all, counts)
    }

    /// Like [`Self::search_with_progress`] but also returns source ids that exceeded the overall
    /// timeout (or index-miss fallback budget), sorted deterministically.
    pub fn search_with_progress_timed(
        &self,
        query: &str,
        source_filter: &str,
        limit: usize,
        on_source_done: Option<SourceDoneCallback<'_>>,
    ) -> (Vec<SkillMeta>, BTreeMap<String, usize>, Vec<String>) {
        self.search_raw(query, source_filter, |_| limit.max(1), on_source_done)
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
        let (all, source_counts, timed_out) =
            self.search_raw("", source_filter, Self::browse_source_limit, None);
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
            timed_out,
        }
    }

    /// Batch owner enrichment across adapters that support it (ClawHub detail API).
    pub fn enrich_owners(&self, skills: &mut [SkillMeta], budget: Option<Duration>) -> usize {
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

    /// Find metadata and the id of the source that claims the identifier.
    pub fn inspect_with_source(
        &self,
        identifier: &str,
        source_id: Option<&str>,
    ) -> Option<(SkillMeta, String)> {
        for source in self.candidate_sources(source_id) {
            if let Some(meta) = source.inspect(identifier.trim()) {
                return Some((meta, source.source_id().to_owned()));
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
            let matching: Vec<&Arc<dyn SkillSource>> = self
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
