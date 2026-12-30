#![forbid(unsafe_code)]
//! Deterministic tests for Skills Hub depth: parallel source fan-out + progress seam, paginated
//! browse ranking, and skills.sh adapter disk caches (search/detail/sitemap) without real
//! network access.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};

use hermes_tools::skills_hub::cache::IndexCache;
use hermes_tools::skills_hub::github_auth::GitHubAuth;
use hermes_tools::skills_hub::http::{HttpClient, HttpRequest, HttpResponse, HubClient};
use hermes_tools::skills_hub::remote::HubRouter;
use hermes_tools::skills_hub::sources::{GitHubSource, SkillMeta, SkillSource, SkillsShSource};
use serde_json::{Value, json};

fn meta(name: &str, source: &str, identifier: &str, trust: &str) -> SkillMeta {
    SkillMeta {
        name: name.to_owned(),
        description: format!("{name} description"),
        source: source.to_owned(),
        identifier: identifier.to_owned(),
        trust_level: trust.to_owned(),
        repo: None,
        path: Some(name.to_owned()),
        tags: Vec::new(),
        extra: Default::default(),
    }
}

struct FakeSource {
    id: &'static str,
    results: Vec<SkillMeta>,
    barrier: Option<Arc<Barrier>>,
}

impl SkillSource for FakeSource {
    fn source_id(&self) -> &str {
        self.id
    }

    fn search(&self, _query: &str, _limit: usize) -> Vec<SkillMeta> {
        if let Some(barrier) = &self.barrier {
            barrier.wait();
        }
        self.results.clone()
    }

    fn inspect(&self, _identifier: &str) -> Option<SkillMeta> {
        None
    }

    fn fetch(&self, _identifier: &str) -> Option<hermes_tools::skills_hub::SkillBundle> {
        None
    }
}

#[test]
fn router_searches_sources_concurrently_and_reports_progress() {
    let barrier = Arc::new(Barrier::new(2));
    let router = HubRouter::new(vec![
        Box::new(FakeSource {
            id: "alpha",
            results: vec![meta("weather", "alpha", "alpha/weather", "community")],
            barrier: Some(Arc::clone(&barrier)),
        }),
        Box::new(FakeSource {
            id: "beta",
            results: vec![meta("forecast", "beta", "beta/forecast", "trusted")],
            barrier: Some(barrier),
        }),
    ]);
    let progress = Arc::new(Mutex::new(Vec::<(String, usize)>::new()));
    let sink = Arc::clone(&progress);
    let callback = move |id: &str, count: usize| {
        sink.lock().unwrap().push((id.to_owned(), count));
    };
    let (results, counts) = router.search_with_progress("weather", "all", 10, Some(&callback));
    assert_eq!(results.len(), 2);
    assert_eq!(counts.get("alpha"), Some(&1));
    assert_eq!(counts.get("beta"), Some(&1));
    let mut reported = progress.lock().unwrap().clone();
    reported.sort();
    assert_eq!(
        reported,
        vec![("alpha".to_owned(), 1usize), ("beta".to_owned(), 1usize)]
    );
    // Search dedupes by identifier and orders higher trust first.
    let ordered = router.search("weather", "all", 10);
    let sources: Vec<&str> = ordered.iter().map(|item| item.source.as_str()).collect();
    assert_eq!(sources, ["beta", "alpha"]);
}

#[test]
fn router_browse_dedupes_prefers_trusted_ranks_official_first_and_paginates() {
    let mut official = meta("zebra", "official", "official/zebra", "builtin");
    official.description = "Official zebra".into();
    let mut community = meta("alpha", "github", "acme/alpha", "community");
    community.extra.insert("provider".into(), json!("openai"));
    let duplicate_community = meta("alpha", "github", "acme/alpha", "community");
    let duplicate_trusted = meta("alpha-trusted", "github", "acme/alpha", "trusted");
    let provider_other = meta("other", "github", "acme/other", "community");
    let router = HubRouter::new(vec![
        Box::new(FakeSource {
            id: "official",
            results: vec![official],
            barrier: None,
        }),
        Box::new(FakeSource {
            id: "github",
            results: vec![
                duplicate_community,
                duplicate_trusted,
                community,
                provider_other,
            ],
            barrier: None,
        }),
    ]);
    let first = router.browse("all", 1, 2);
    assert_eq!(first.total, 3);
    assert_eq!(first.total_pages, 2);
    assert_eq!(first.page, 1);
    assert_eq!(
        first
            .items
            .iter()
            .map(|item| (item.name.as_str(), item.trust_level.as_str()))
            .collect::<Vec<_>>(),
        vec![("zebra", "builtin"), ("alpha-trusted", "trusted")]
    );
    let second = router.browse("all", 2, 2);
    assert_eq!(second.page, 2);
    assert_eq!(
        second
            .items
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        vec!["other"]
    );
    // Out-of-range pages clamp; page size clamps to 1..=100.
    assert_eq!(router.browse("all", 99, 500).page, 1);
    assert!(router.browse("all", 99, 500).items.len() <= 100);
    // Provider filter narrows cross-source labels.
    let provider = router.browse("openai", 1, 20);
    assert_eq!(provider.total, 1);
    assert_eq!(provider.items[0].name, "alpha");
    assert_eq!(provider.source_counts.get("official"), Some(&0));
}

struct FakeHttp {
    routes: Mutex<Vec<(String, u16, Vec<u8>)>>,
    requests: Arc<Mutex<Vec<String>>>,
}

impl FakeHttp {
    fn new(routes: Vec<(&str, u16, Value)>, requests: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            routes: Mutex::new(
                routes
                    .into_iter()
                    .map(|(needle, status, body)| {
                        (needle.to_owned(), status, body.to_string().into_bytes())
                    })
                    .collect(),
            ),
            requests,
        }
    }
}

impl HttpClient for FakeHttp {
    fn get(&self, request: &HttpRequest) -> Result<HttpResponse, String> {
        self.requests.lock().unwrap().push(request.url.clone());
        let mut routes = self.routes.lock().unwrap();
        let index = routes
            .iter()
            .position(|(needle, _, _)| request.url.contains(needle))
            .ok_or_else(|| format!("no fixture for {}", request.url))?;
        let (_, status, body) = routes.remove(index);
        Ok(HttpResponse {
            status,
            headers: BTreeMap::new(),
            body,
        })
    }
}

#[test]
fn skills_sh_search_detail_and_sitemap_use_shared_disk_cache() {
    let temp = tempfile::tempdir().unwrap();
    let cache = Some(IndexCache::with_default_ttl(
        temp.path().join("skills/.hub/index-cache"),
    ));
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let http = Arc::new(FakeHttp::new(
        vec![
            (
                "/api/search",
                200,
                json!({"skills": [{
                    "id": "acme/tools/weather",
                    "source": "acme/tools",
                    "skillId": "weather",
                    "name": "weather",
                    "installs": 12
                }]}),
            ),
            (
                "/skills-sh/acme/tools/weather",
                200,
                Value::String("<html><h1>Weather</h1></html>".to_owned()),
            ),
            (
                "/sitemap.xml",
                200,
                Value::String(
                    "<sitemap><url><loc>http://127.0.0.1:9/sitemap-skills-1.xml</loc></url></sitemap>"
                        .to_owned(),
                ),
            ),
            (
                "sitemap-skills-1.xml",
                200,
                Value::String(
                    "<urlset><url><loc>https://skills.sh/acme/tools/sitemap-skill</loc></url></urlset>"
                        .to_owned(),
                ),
            ),
        ],
        Arc::clone(&requests),
    ));
    let client = HubClient::new(http).with_allow_private(true);
    let github = GitHubSource::new(client.clone())
        .with_bases("http://127.0.0.1:9/github", "http://127.0.0.1:9/raw")
        .with_auth(GitHubAuth::anonymous(client.clone()));
    let source =
        SkillsShSource::new(client, "http://127.0.0.1:9/skills-sh", github).with_cache(cache);

    // Search result cache: second call served from disk without a second request.
    let first = source.search("weather", 5);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].name, "weather");
    assert_eq!(source.search("weather", 5).len(), 1);
    let search_calls = requests
        .lock()
        .unwrap()
        .iter()
        .filter(|url| url.contains("/api/search"))
        .count();
    assert_eq!(search_calls, 1);

    // Detail page cache: fetch resolves metadata through the same cached detail page (GitHub
    // misses in the fixture, but the page request itself must happen once).
    let _ = source.fetch("skills-sh/acme/tools/weather");
    let _ = source.fetch("skills-sh/acme/tools/weather");
    let detail_calls = requests
        .lock()
        .unwrap()
        .iter()
        .filter(|url| url.ends_with("/skills-sh/acme/tools/weather"))
        .count();
    assert_eq!(detail_calls, 1);

    // Sitemap catalog cache: index + shard fetched once, cached full catalog reused.
    let catalog = source.search("", 10);
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].name, "sitemap-skill");
    assert_eq!(source.search("", 10).len(), 1);
    let sitemap_calls = requests
        .lock()
        .unwrap()
        .iter()
        .filter(|url| url.ends_with("/sitemap.xml"))
        .count();
    assert_eq!(sitemap_calls, 1);
    assert!(temp.path().join("skills/.hub/index-cache").is_dir());
}

#[derive(Clone)]
struct CountingSource {
    id: &'static str,
    count: Arc<AtomicUsize>,
}

impl SkillSource for CountingSource {
    fn source_id(&self) -> &str {
        self.id
    }

    fn search(&self, _query: &str, _limit: usize) -> Vec<SkillMeta> {
        self.count.fetch_add(1, Ordering::SeqCst);
        Vec::new()
    }

    fn inspect(&self, _identifier: &str) -> Option<SkillMeta> {
        None
    }

    fn fetch(&self, _identifier: &str) -> Option<hermes_tools::skills_hub::SkillBundle> {
        None
    }
}

#[test]
fn provider_filtered_search_passes_provider_and_filters_non_matching_sources() {
    struct ProviderSource;
    impl SkillSource for ProviderSource {
        fn source_id(&self) -> &str {
            "custom"
        }
        fn search(&self, _query: &str, _limit: usize) -> Vec<SkillMeta> {
            let mut other = meta("other", "custom", "custom/other", "community");
            other.extra.insert("provider".into(), json!("anthropic"));
            let mut nvidia = meta("nvidia-skill", "custom", "custom/nvidia", "community");
            nvidia.extra.insert("provider".into(), json!("nvidia"));
            vec![other, nvidia]
        }
        fn inspect(&self, _identifier: &str) -> Option<SkillMeta> {
            None
        }
        fn fetch(&self, _identifier: &str) -> Option<hermes_tools::skills_hub::SkillBundle> {
            None
        }
    }
    let router = HubRouter::new(vec![Box::new(ProviderSource)]);
    let (results, counts) = router.search_with_progress("", "nvidia", 10, None);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].name, "nvidia-skill");
    assert_eq!(counts.get("custom"), Some(&1));
    let counter = Arc::new(AtomicUsize::new(0));
    let router = HubRouter::new(vec![Box::new(CountingSource {
        id: "counted",
        count: Arc::clone(&counter),
    })]);
    let _ = router.search("q", "counted", 1);
    assert_eq!(counter.load(Ordering::SeqCst), 1);
}
