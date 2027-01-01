#![forbid(unsafe_code)]
//! Deterministic tests for Skills Hub depth: parallel source fan-out + progress seam, paginated
//! browse ranking, and skills.sh adapter disk caches (search/detail/sitemap) without real
//! network access.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Barrier, Mutex};

use hermes_tools::skills_hub::cache::IndexCache;
use hermes_tools::skills_hub::github_auth::GitHubAuth;
use hermes_tools::skills_hub::http::{HttpClient, HttpRequest, HttpResponse, HubClient};
use hermes_tools::skills_hub::remote::HubRouter;
use hermes_tools::skills_hub::sources::{
    ClawHubSource, GitHubSource, SkillMeta, SkillSource, SkillsShSource,
};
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

// ── Depth slice 3: index-aware orchestration, timeouts, retries/stale caches ─────────────────

use std::sync::Condvar;
use std::time::{Duration, SystemTime};

struct TrackedSource {
    id: &'static str,
    available: bool,
    results: Vec<SkillMeta>,
    calls: Arc<AtomicUsize>,
}

impl SkillSource for TrackedSource {
    fn source_id(&self) -> &str {
        self.id
    }

    fn is_available(&self) -> bool {
        self.available
    }

    fn search(&self, _query: &str, _limit: usize) -> Vec<SkillMeta> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.results.clone()
    }

    fn inspect(&self, _identifier: &str) -> Option<SkillMeta> {
        None
    }

    fn fetch(&self, _identifier: &str) -> Option<hermes_tools::skills_hub::SkillBundle> {
        None
    }
}

struct BlockingSource {
    id: &'static str,
    release: Arc<(Mutex<bool>, Condvar)>,
}

impl SkillSource for BlockingSource {
    fn source_id(&self) -> &str {
        self.id
    }

    fn search(&self, _query: &str, _limit: usize) -> Vec<SkillMeta> {
        let (lock, condvar) = &*self.release;
        let mut released = lock.lock().unwrap();
        while !*released {
            released = condvar.wait(released).unwrap();
        }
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
fn router_index_skip_index_miss_fallback_and_provider_miss_behave_like_upstream() {
    let index_calls = Arc::new(AtomicUsize::new(0));
    let sh_calls = Arc::new(AtomicUsize::new(0));
    let gh_calls = Arc::new(AtomicUsize::new(0));
    let empty_index = || {
        Box::new(TrackedSource {
            id: "hermes-index",
            available: true,
            results: Vec::new(),
            calls: Arc::clone(&index_calls),
        }) as Box<dyn SkillSource>
    };
    let sh_with = |results: Vec<SkillMeta>| {
        Box::new(TrackedSource {
            id: "skills-sh",
            available: true,
            results,
            calls: Arc::clone(&sh_calls),
        }) as Box<dyn SkillSource>
    };
    let gh = || {
        Box::new(TrackedSource {
            id: "github",
            available: true,
            results: vec![meta("humanizar", "github", "github/humanizar", "community")],
            calls: Arc::clone(&gh_calls),
        }) as Box<dyn SkillSource>
    };
    let sh_meta = meta("humanizar", "skills-sh", "skills-sh/humanizar", "community");

    // Index miss for a non-empty query consults displaced registries but never GitHub.
    let router = HubRouter::new(vec![empty_index(), sh_with(vec![sh_meta.clone()]), gh()]);
    let (results, counts, timed_out) =
        router.search_with_progress_timed("humanizar", "all", 10, None);
    assert_eq!(
        results
            .iter()
            .map(|m| m.identifier.as_str())
            .collect::<Vec<_>>(),
        ["skills-sh/humanizar"]
    );
    assert_eq!(counts.get("hermes-index"), Some(&0));
    assert_eq!(counts.get("skills-sh"), Some(&1));
    assert!(timed_out.is_empty());
    assert_eq!(gh_calls.load(Ordering::SeqCst), 0);

    // A browse (empty query) with an empty index is not a miss: no fan-out.
    sh_calls.store(0, Ordering::SeqCst);
    gh_calls.store(0, Ordering::SeqCst);
    let router = HubRouter::new(vec![empty_index(), sh_with(vec![sh_meta.clone()]), gh()]);
    let (results, _, _) = router.search_with_progress_timed("", "all", 10, None);
    assert!(results.is_empty());
    assert_eq!(sh_calls.load(Ordering::SeqCst), 0);
    assert_eq!(gh_calls.load(Ordering::SeqCst), 0);

    // A provider-filter miss skips fallback registries (they carry no provider metadata).
    sh_calls.store(0, Ordering::SeqCst);
    gh_calls.store(0, Ordering::SeqCst);
    let router = HubRouter::new(vec![empty_index(), sh_with(vec![sh_meta.clone()]), gh()]);
    let (results, counts, timed_out) = router.search_with_progress_timed("foo", "nvidia", 10, None);
    assert!(results.is_empty());
    assert!(timed_out.is_empty());
    assert_eq!(counts.get("hermes-index"), Some(&0));
    assert_eq!(sh_calls.load(Ordering::SeqCst), 0);
    assert_eq!(gh_calls.load(Ordering::SeqCst), 0);

    // Index hit leaves displaced registries untouched.
    sh_calls.store(0, Ordering::SeqCst);
    gh_calls.store(0, Ordering::SeqCst);
    let index_hit = Box::new(TrackedSource {
        id: "hermes-index",
        available: true,
        results: vec![meta("hit", "hermes-index", "index/hit", "trusted")],
        calls: Arc::clone(&index_calls),
    });
    let router = HubRouter::new(vec![index_hit, sh_with(vec![sh_meta]), gh()]);
    let results = router.search("hit", "all", 10);
    assert_eq!(
        results
            .iter()
            .map(|m| m.identifier.as_str())
            .collect::<Vec<_>>(),
        ["index/hit"]
    );
    assert_eq!(sh_calls.load(Ordering::SeqCst), 0);
    assert_eq!(gh_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn router_timeout_and_fallback_budget_are_bounded_and_report_timed_out_sources() {
    // Zero overall timeout returns immediately even with a blocked adapter; the blocked worker is
    // detached (released after the call so the test leaks no waiting thread).
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let router = HubRouter::new(vec![
        Box::new(BlockingSource {
            id: "slow",
            release: Arc::clone(&release),
        }),
        Box::new(FakeSource {
            id: "fast",
            results: Vec::new(),
            barrier: None,
        }),
    ])
    .with_overall_timeout(Duration::ZERO);
    let (_results, _counts, timed_out) = router.search_with_progress_timed("q", "all", 10, None);
    assert!(timed_out.contains(&"slow".to_owned()), "{timed_out:?}");
    {
        let (lock, condvar) = &*release;
        *lock.lock().unwrap() = true;
        condvar.notify_all();
    }

    // A zero index-miss fallback budget caps the fallback pass even with fast registries.
    let sh_calls = Arc::new(AtomicUsize::new(0));
    let claw_calls = Arc::new(AtomicUsize::new(0));
    let gh_calls = Arc::new(AtomicUsize::new(0));
    let router = HubRouter::new(vec![
        Box::new(TrackedSource {
            id: "hermes-index",
            available: true,
            results: Vec::new(),
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        Box::new(TrackedSource {
            id: "skills-sh",
            available: true,
            results: vec![meta(
                "humanizar",
                "skills-sh",
                "skills-sh/humanizar",
                "community",
            )],
            calls: Arc::clone(&sh_calls),
        }),
        Box::new(TrackedSource {
            id: "clawhub",
            available: true,
            results: vec![meta(
                "humanizar",
                "clawhub",
                "clawhub/humanizar",
                "community",
            )],
            calls: Arc::clone(&claw_calls),
        }),
        Box::new(TrackedSource {
            id: "github",
            available: true,
            results: vec![meta("humanizar", "github", "github/humanizar", "community")],
            calls: Arc::clone(&gh_calls),
        }),
    ])
    .with_overall_timeout(Duration::from_secs(5))
    .with_index_miss_fallback_budget(Duration::ZERO);
    let (results, counts, timed_out) =
        router.search_with_progress_timed("humanizar", "all", 10, None);
    assert!(results.is_empty());
    assert_eq!(counts.len(), 1);
    assert_eq!(counts.get("hermes-index"), Some(&0));
    assert_eq!(
        timed_out,
        vec!["clawhub".to_owned(), "skills-sh".to_owned()]
    );
    assert_eq!(gh_calls.load(Ordering::SeqCst), 0);
    // The zero fallback budget returns without waiting, but its detached workers still start
    // and consult the fallback sources; wait briefly for that scheduling to happen.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while (sh_calls.load(Ordering::SeqCst) < 1 || claw_calls.load(Ordering::SeqCst) < 1)
        && std::time::Instant::now() < deadline
    {
        std::thread::yield_now();
    }
    assert!(sh_calls.load(Ordering::SeqCst) >= 1);
    assert!(claw_calls.load(Ordering::SeqCst) >= 1);
}

#[test]
fn router_aggregates_availability_rate_limit_and_rejected_credentials() {
    struct SignalsSource {
        id: &'static str,
        available: bool,
        limited: bool,
        rejected: Vec<String>,
    }
    impl SkillSource for SignalsSource {
        fn source_id(&self) -> &str {
            self.id
        }
        fn is_available(&self) -> bool {
            self.available
        }
        fn is_rate_limited(&self) -> bool {
            self.limited
        }
        fn rejected_credentials(&self) -> Vec<String> {
            self.rejected.clone()
        }
        fn search(&self, _query: &str, _limit: usize) -> Vec<SkillMeta> {
            Vec::new()
        }
        fn inspect(&self, _identifier: &str) -> Option<SkillMeta> {
            None
        }
        fn fetch(&self, _identifier: &str) -> Option<hermes_tools::skills_hub::SkillBundle> {
            None
        }
    }
    let router = HubRouter::new(vec![
        Box::new(SignalsSource {
            id: "hermes-index",
            available: false,
            limited: false,
            rejected: vec!["GITHUB_TOKEN/GH_TOKEN".into()],
        }),
        Box::new(SignalsSource {
            id: "github",
            available: true,
            limited: true,
            rejected: vec!["GITHUB_TOKEN/GH_TOKEN".into(), "`gh auth token`".into()],
        }),
    ]);
    assert!(!router.source_is_available("hermes-index"));
    assert!(router.source_is_available("github"));
    assert!(!router.source_is_rate_limited("hermes-index"));
    assert!(router.source_is_rate_limited("github"));
    assert!(router.is_rate_limited());
    assert_eq!(
        router.rejected_credentials(),
        vec![
            "GITHUB_TOKEN/GH_TOKEN".to_owned(),
            "`gh auth token`".to_owned()
        ]
    );
}

type RecordedRoute = (String, u16, BTreeMap<String, String>, Vec<u8>);
type RouteSpec<'a> = (&'a str, u16, Vec<(&'a str, &'a str)>, Vec<u8>);

struct RecordingHttp {
    routes: Mutex<Vec<RecordedRoute>>,
    requests: Arc<Mutex<Vec<HttpRequest>>>,
}

impl RecordingHttp {
    fn new(routes: Vec<RouteSpec<'_>>, requests: Arc<Mutex<Vec<HttpRequest>>>) -> Self {
        Self {
            routes: Mutex::new(
                routes
                    .into_iter()
                    .map(|(needle, status, headers, body)| {
                        (
                            needle.to_owned(),
                            status,
                            headers
                                .into_iter()
                                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                                .collect(),
                            body,
                        )
                    })
                    .collect(),
            ),
            requests,
        }
    }
}

impl HttpClient for RecordingHttp {
    fn get(&self, request: &HttpRequest) -> Result<HttpResponse, String> {
        self.requests.lock().unwrap().push(request.clone());
        let mut routes = self.routes.lock().unwrap();
        let index = routes
            .iter()
            .position(|(needle, _, _, _)| request.url.contains(needle))
            .ok_or_else(|| format!("no fixture for {}", request.url))?;
        let (_, status, headers, body) = routes.remove(index);
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

#[test]
fn skills_sh_sitemap_retries_failed_shards_and_pins_gzip_headers_without_caching_partial() {
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("skills/.hub/index-cache");
    let cache = Some(IndexCache::with_default_ttl(&cache_dir));
    let requests = Arc::new(Mutex::new(Vec::<HttpRequest>::new()));
    let index = "<sitemapindex><sitemap><loc>http://127.0.0.1:9/sitemap-skills-0.xml</loc></sitemap><sitemap><loc>http://127.0.0.1:9/sitemap-skills-1.xml</loc></sitemap></sitemapindex>";
    let shard0 = "<urlset><url><loc>https://www.skills.sh/acme/repo/skill-a</loc></url></urlset>";
    let mut routes: Vec<RouteSpec<'_>> = vec![
        ("/sitemap.xml", 200, vec![], index.as_bytes().to_vec()),
        (
            "sitemap-skills-0.xml",
            200,
            vec![],
            shard0.as_bytes().to_vec(),
        ),
    ];
    for _ in 0..5 {
        routes.push(("sitemap-skills-1.xml", 503, vec![], Vec::new()));
    }
    let http = Arc::new(RecordingHttp::new(routes, Arc::clone(&requests)));
    let client = HubClient::new(http).with_allow_private(true);
    let github = GitHubSource::new(client.clone())
        .with_bases("http://127.0.0.1:9/github", "http://127.0.0.1:9/raw")
        .with_auth(GitHubAuth::anonymous(client.clone()));
    let sleeps = Arc::new(Mutex::new(Vec::<Duration>::new()));
    let recorder = Arc::clone(&sleeps);
    let source = SkillsShSource::new(client, "http://127.0.0.1:9/skills-sh", github)
        .with_cache(cache)
        .with_sleep(move |delay| recorder.lock().unwrap().push(delay));
    let results = source.search("", 0);
    assert_eq!(
        results
            .iter()
            .map(|m| m.identifier.as_str())
            .collect::<Vec<_>>(),
        ["skills-sh/acme/repo/skill-a"]
    );
    let requests = requests.lock().unwrap();
    let failed_shard_hits = requests
        .iter()
        .filter(|request| request.url.contains("sitemap-skills-1.xml"))
        .count();
    assert_eq!(failed_shard_hits, 5);
    assert!(requests.iter().all(|request| {
        request
            .headers
            .get("Accept-Encoding")
            .is_some_and(|value| value == "gzip")
    }));
    assert_eq!(
        *sleeps.lock().unwrap(),
        vec![
            Duration::from_secs(2),
            Duration::from_secs(4),
            Duration::from_secs(8),
            Duration::from_secs(8),
        ]
    );
    // Partial shard holes are never published to the shared cache.
    let cached_json = std::fs::read_dir(&cache_dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
                .count()
        })
        .unwrap_or(0);
    assert_eq!(cached_json, 0);
}

#[test]
fn skills_sh_serves_stale_search_and_detail_cache_when_fetch_fails() {
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("skills/.hub/index-cache");
    let cache = IndexCache::with_default_ttl(&cache_dir);
    let requests = Arc::new(Mutex::new(Vec::<HttpRequest>::new()));
    let http = Arc::new(RecordingHttp::new(
        vec![
            (
                "/api/search",
                200,
                vec![],
                json!({"skills": [{
                    "id": "acme/tools/weather",
                    "source": "acme/tools",
                    "skillId": "weather",
                    "name": "weather",
                    "installs": 12
                }]})
                .to_string()
                .into_bytes(),
            ),
            (
                "/skills-sh/acme/tools/weather",
                200,
                vec![],
                b"<html><h1>Weather</h1></html>".to_vec(),
            ),
        ],
        Arc::clone(&requests),
    ));
    let client = HubClient::new(http).with_allow_private(true);
    let github = GitHubSource::new(client.clone())
        .with_bases("http://127.0.0.1:9/github", "http://127.0.0.1:9/raw")
        .with_auth(GitHubAuth::anonymous(client.clone()));
    let source = SkillsShSource::new(client.clone(), "http://127.0.0.1:9/skills-sh", github)
        .with_cache(Some(cache.clone()));
    assert_eq!(source.search("weather", 5).len(), 1);
    // Seed the detail cache as if a previous fetch had parsed it.
    cache.write_json(
        "skills_sh_detail_acme/tools/weather",
        &json!({
            "repo": "acme/tools",
            "body_summary": "Cached summary",
            "install_command": "npx skills add acme/tools --skill weather"
        }),
    );
    for entry in std::fs::read_dir(&cache_dir).unwrap().flatten() {
        if entry.path().extension().is_some_and(|ext| ext == "json") {
            std::fs::OpenOptions::new()
                .write(true)
                .open(entry.path())
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH)
                .unwrap();
        }
    }
    let requests = Arc::new(Mutex::new(Vec::<HttpRequest>::new()));
    let http = Arc::new(RecordingHttp::new(
        vec![(
            "/contents/",
            200,
            vec![],
            b"---\nname: weather\ndescription: Fresh desc\n---\nBody\n".to_vec(),
        )],
        Arc::clone(&requests),
    ));
    let client = HubClient::new(http).with_allow_private(true);
    let github = GitHubSource::new(client.clone())
        .with_bases("http://127.0.0.1:9/github", "http://127.0.0.1:9/raw")
        .with_auth(GitHubAuth::anonymous(client.clone()));
    let expired =
        SkillsShSource::new(client, "http://127.0.0.1:9/skills-sh", github).with_cache(Some(cache));
    let stale_search = expired.search("weather", 5);
    assert_eq!(stale_search.len(), 1);
    assert_eq!(stale_search[0].name, "weather");
    let meta = expired
        .inspect("skills-sh/acme/tools/weather")
        .expect("stale detail cache should keep inspect metadata");
    assert_eq!(meta.description, "Cached summary");
    assert!(
        meta.extra["install_command"]
            .as_str()
            .unwrap()
            .contains("npx skills add")
    );
    // The failed search/detail fetches fell back to cache; only the GitHub inspect call answered.
    let requests = requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.url.contains("/contents/"))
            .count(),
        1,
        "{:?}",
        requests.iter().map(|r| &r.url).collect::<Vec<_>>()
    );
}

#[test]
fn github_grouping_sidecar_parser_flattens_first_grouping_wins() {
    let content = json!({
        "$schema": "https://skills.sh/schemas/skills.sh.schema.json",
        "groupings": [
            {"title": "Inference AI", "skills": ["dynamo-router", "dynamo-recipe"]},
            {"title": "Decision Optimization", "skills": ["cuopt-developer", "dynamo-router"]},
        ]
    })
    .to_string();
    let mapping = GitHubSource::parse_skillsh_groupings(&content).unwrap();
    assert_eq!(
        mapping.get("dynamo-router").map(String::as_str),
        Some("Inference AI")
    );
    assert_eq!(
        mapping.get("dynamo-recipe").map(String::as_str),
        Some("Inference AI")
    );
    assert_eq!(
        mapping.get("cuopt-developer").map(String::as_str),
        Some("Decision Optimization")
    );
    assert!(GitHubSource::parse_skillsh_groupings("not json").is_none());
}

// ── ClawHub full-catalog budget and bounded owner-enrichment concurrency ──────────────────────

const CLAWHUB_TEST_BASE: &str = "https://93.184.216.34/api/v1";

struct CatalogBudgetHttp {
    requests: AtomicUsize,
    clock_ms: Arc<AtomicU64>,
    step_ms: u64,
    complete: bool,
    stop_after: usize,
}

impl HttpClient for CatalogBudgetHttp {
    fn get(&self, _request: &HttpRequest) -> Result<HttpResponse, String> {
        let page = self.requests.fetch_add(1, Ordering::SeqCst) + 1;
        self.clock_ms.fetch_add(self.step_ms, Ordering::SeqCst);
        let body = if self.complete {
            json!({"items": [{"slug": "complete", "displayName": "Complete"}]})
        } else {
            let slug = format!("skill-{page}");
            let mut payload = json!({
                "items": [{"slug": slug, "displayName": slug}],
            });
            if page < self.stop_after {
                payload["nextCursor"] = json!(format!("cursor-{page}"));
            }
            payload
        };
        Ok(HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: body.to_string().into_bytes(),
        })
    }
}

fn clawhub_source(http: Arc<dyn HttpClient>) -> ClawHubSource {
    ClawHubSource::new(
        HubClient::new(http).with_allow_private(true),
        CLAWHUB_TEST_BASE,
    )
}

#[test]
fn clawhub_full_catalog_walk_honors_injected_wall_clock_budget_and_skips_partial_cache() {
    let temp = tempfile::tempdir().unwrap();
    let cache = IndexCache::with_default_ttl(temp.path().join("skills/.hub/index-cache"));
    let clock_ms = Arc::new(AtomicU64::new(0));
    let clock = Arc::clone(&clock_ms);
    let partial_http = Arc::new(CatalogBudgetHttp {
        requests: AtomicUsize::new(0),
        clock_ms: Arc::clone(&clock_ms),
        step_ms: 5_000,
        complete: false,
        stop_after: 10,
    });
    let partial_source = clawhub_source(Arc::clone(&partial_http) as Arc<dyn HttpClient>)
        .with_cache(Some(cache.clone()))
        .with_catalog_budget(Duration::from_secs(12))
        .with_now(move || clock.load(Ordering::SeqCst) as f64 / 1000.0);
    let partial = partial_source.search("", 10);
    let ids: Vec<&str> = partial
        .iter()
        .map(|meta| meta.identifier.as_str())
        .collect();
    assert_eq!(ids, vec!["skill-1", "skill-2", "skill-3"]);
    assert_eq!(
        partial_http.requests.load(Ordering::SeqCst),
        3,
        "a 12s budget with 5s pages stops before a fourth request"
    );

    // The budget-cut walk must not poison the shared cache: a fresh source walks again and the
    // complete one-page catalog is cached for the next instance.
    let complete_http = Arc::new(CatalogBudgetHttp {
        requests: AtomicUsize::new(0),
        clock_ms: Arc::new(AtomicU64::new(0)),
        step_ms: 5_000,
        complete: true,
        stop_after: 1,
    });
    let complete_source = clawhub_source(Arc::clone(&complete_http) as Arc<dyn HttpClient>)
        .with_cache(Some(cache.clone()));
    let complete = complete_source.search("", 10);
    assert_eq!(complete.len(), 1);
    assert_eq!(complete[0].identifier, "complete");
    assert_eq!(complete_http.requests.load(Ordering::SeqCst), 1);

    let cached_http = Arc::new(CatalogBudgetHttp {
        requests: AtomicUsize::new(0),
        clock_ms: Arc::new(AtomicU64::new(0)),
        step_ms: 5_000,
        complete: true,
        stop_after: 1,
    });
    let cached = clawhub_source(Arc::clone(&cached_http) as Arc<dyn HttpClient>)
        .with_cache(Some(cache))
        .search("", 10);
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].identifier, "complete");
    assert_eq!(
        cached_http.requests.load(Ordering::SeqCst),
        0,
        "a complete walk is served from the shared catalog cache"
    );

    // Offline index-builder mode (max_items == 0) ignores the interactive budget and walks on.
    let clock_ms = Arc::new(AtomicU64::new(0));
    let clock = Arc::clone(&clock_ms);
    let unbounded_http = Arc::new(CatalogBudgetHttp {
        requests: AtomicUsize::new(0),
        clock_ms: Arc::clone(&clock_ms),
        step_ms: 20_000,
        complete: false,
        stop_after: 3,
    });
    let unbounded_source = clawhub_source(Arc::clone(&unbounded_http) as Arc<dyn HttpClient>)
        .with_catalog_budget(Duration::from_secs(1))
        .with_now(move || clock.load(Ordering::SeqCst) as f64 / 1000.0);
    assert!(unbounded_source.search("", 0).is_empty());
    assert_eq!(
        unbounded_http.requests.load(Ordering::SeqCst),
        3,
        "index-builder catalog walks ignore the interactive wall-clock budget"
    );
}

struct GateState {
    active: usize,
    max_active: usize,
    permits: usize,
}

struct GateHttp {
    state: Mutex<GateState>,
    cv: Condvar,
    started: mpsc::Sender<String>,
    requests: AtomicUsize,
}

impl GateHttp {
    fn new(started: mpsc::Sender<String>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(GateState {
                active: 0,
                max_active: 0,
                permits: 0,
            }),
            cv: Condvar::new(),
            started,
            requests: AtomicUsize::new(0),
        })
    }

    fn release(&self, permits: usize) {
        let mut state = self.state.lock().unwrap();
        state.permits += permits;
        self.cv.notify_all();
    }

    fn max_active(&self) -> usize {
        self.state.lock().unwrap().max_active
    }
}

impl HttpClient for GateHttp {
    fn get(&self, request: &HttpRequest) -> Result<HttpResponse, String> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let slug = request
            .url
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_owned();
        {
            let mut state = self.state.lock().unwrap();
            state.active += 1;
            state.max_active = state.max_active.max(state.active);
            let _ = self.started.send(slug.clone());
            while state.permits == 0 {
                state = self.cv.wait(state).unwrap();
            }
            state.permits -= 1;
            state.active -= 1;
        }
        let body = json!({
            "skill": {"slug": slug},
            "owner": {"handle": format!("owner-{slug}")},
        });
        Ok(HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: body.to_string().into_bytes(),
        })
    }
}

fn clawhub_meta(identifier: &str) -> SkillMeta {
    SkillMeta {
        name: identifier.to_owned(),
        description: String::new(),
        source: "clawhub".into(),
        identifier: identifier.to_owned(),
        trust_level: "community".into(),
        repo: None,
        path: None,
        tags: Vec::new(),
        extra: Default::default(),
    }
}

#[test]
fn clawhub_owner_enrichment_uses_bounded_concurrent_workers() {
    let (started_tx, started_rx) = mpsc::channel();
    let gate = GateHttp::new(started_tx);
    let source = clawhub_source(Arc::clone(&gate) as Arc<dyn HttpClient>).with_owner_workers(2);
    let mut metas = vec![
        clawhub_meta("s1"),
        clawhub_meta("s2"),
        clawhub_meta("s3"),
        clawhub_meta("s4"),
    ];
    let handle = std::thread::spawn(move || {
        let enriched = source.enrich_owners(&mut metas, None);
        (metas, enriched)
    });
    let first = started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("first owner lookup starts");
    let second = started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("second worker runs concurrently");
    assert!(
        started_rx.try_recv().is_err(),
        "worker cap of 2 must keep the third lookup queued"
    );
    gate.release(2);
    let third = started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("third owner lookup starts after a slot frees");
    let fourth = started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("fourth owner lookup starts after a slot frees");
    assert_ne!(first, second);
    assert_ne!(third, fourth);
    gate.release(2);
    let (metas, enriched) = handle.join().unwrap();
    assert_eq!(enriched, 4);
    assert_eq!(gate.max_active(), 2);
    assert_eq!(gate.requests.load(Ordering::SeqCst), 4);
    let mut seen: Vec<String> = metas.iter().map(|meta| meta.identifier.clone()).collect();
    seen.sort();
    assert_eq!(seen, vec!["s1", "s2", "s3", "s4"]);
    for meta in &metas {
        assert_eq!(
            meta.extra
                .get("owner")
                .and_then(Value::as_str)
                .map(str::to_owned),
            Some(format!("owner-{}", meta.identifier))
        );
    }
}

struct FailHttp {
    requests: AtomicUsize,
}

impl HttpClient for FailHttp {
    fn get(&self, _request: &HttpRequest) -> Result<HttpResponse, String> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        Ok(HttpResponse {
            status: 404,
            headers: BTreeMap::new(),
            body: Vec::new(),
        })
    }
}

#[test]
fn clawhub_owner_enrichment_aborts_after_fifty_consecutive_failures() {
    let http = Arc::new(FailHttp {
        requests: AtomicUsize::new(0),
    });
    let source = clawhub_source(Arc::clone(&http) as Arc<dyn HttpClient>).with_owner_workers(1);
    let mut metas: Vec<SkillMeta> = (0..60)
        .map(|index| clawhub_meta(&format!("s{index}")))
        .collect();
    assert_eq!(source.enrich_owners(&mut metas, None), 0);
    assert_eq!(
        http.requests.load(Ordering::SeqCst),
        50,
        "dispatching stops at 50 consecutive failures"
    );
    assert!(metas.iter().all(|meta| !meta.extra.contains_key("owner")));
}

struct ClockedOwnerHttp {
    clock_ms: Arc<AtomicU64>,
    requests: AtomicUsize,
}

impl HttpClient for ClockedOwnerHttp {
    fn get(&self, request: &HttpRequest) -> Result<HttpResponse, String> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.clock_ms.fetch_add(1_000, Ordering::SeqCst);
        let slug = request
            .url
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_owned();
        let body = json!({
            "skill": {"slug": slug},
            "owner": {"handle": format!("owner-{slug}")},
        });
        Ok(HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: body.to_string().into_bytes(),
        })
    }
}

#[test]
fn clawhub_owner_enrichment_stops_at_injected_wall_clock_budget() {
    let clock_ms = Arc::new(AtomicU64::new(0));
    let clock = Arc::clone(&clock_ms);
    let http = Arc::new(ClockedOwnerHttp {
        clock_ms: Arc::clone(&clock_ms),
        requests: AtomicUsize::new(0),
    });
    let source = clawhub_source(Arc::clone(&http) as Arc<dyn HttpClient>)
        .with_owner_workers(1)
        .with_now(move || clock.load(Ordering::SeqCst) as f64 / 1000.0);
    let mut metas: Vec<SkillMeta> = (0..4)
        .map(|index| clawhub_meta(&format!("s{index}")))
        .collect();
    assert_eq!(
        source.enrich_owners(&mut metas, Some(Duration::from_millis(1_500))),
        1
    );
    assert_eq!(http.requests.load(Ordering::SeqCst), 2);
    assert_eq!(
        metas[0].extra.get("owner").and_then(Value::as_str),
        Some("owner-s0")
    );
    assert!(metas[1].extra.get("owner").is_none());
    assert!(metas[2].extra.get("owner").is_none());
    assert!(metas[3].extra.get("owner").is_none());

    let zero_http = Arc::new(FailHttp {
        requests: AtomicUsize::new(0),
    });
    let zero_source =
        clawhub_source(Arc::clone(&zero_http) as Arc<dyn HttpClient>).with_owner_workers(1);
    let mut metas = vec![clawhub_meta("a"), clawhub_meta("b")];
    assert_eq!(
        zero_source.enrich_owners(&mut metas, Some(Duration::ZERO)),
        0
    );
    assert_eq!(zero_http.requests.load(Ordering::SeqCst), 0);
}
