//! Local-models dashboard routes (`/api/local-models/*`).
//!
//! Bounded port of `hermes_cli/web_routers/local_models.py`: the managed llama.cpp runtime
//! view (status, hardware budget, curated catalog), staged GGUF listing (including split parts),
//! resumable download jobs with byte progress, runtime install, quickstart/activate server+config
//! flow, eject/unload, delete/sideload and job polling. External work (hardware probe, runtime
//! install, network download, model unload/server lifecycle, HF browser search) goes through the
//! injectable [`LocalModelsRuntime`] seam; tests inject deterministic fakes and tempdirs. New
//! job work runs on `spawn_blocking`, progress is bounded to the in-memory job table, and every
//! filesystem path stays inside the machine-scoped `models/` + `models/assets/` directories.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hermes_config::document;
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{json_error, scope, state_write_lock};

const CATALOG_JSON: &str = include_str!("assets/local_models_catalog.json");
const DEFAULT_ENGINE_TAG: &str = "b11370";
const SERVER_START_FAILED: &str =
    "The local server could not start — check the runtime is installed";
const MAX_JOB_RECORDS: usize = 64;
const DOWNLOAD_PHASES: [&str; 4] = [
    "starting",
    "installing-runtime",
    "downloading-runtime",
    "downloading",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AssetFile {
    pub(super) path: String,
    pub(super) size_bytes: u64,
    pub(super) local: Option<String>,
    pub(super) repo: Option<String>,
    pub(super) revision: String,
}

impl AssetFile {
    fn local_name(&self) -> String {
        self.local.clone().unwrap_or_else(|| {
            self.path
                .rsplit('/')
                .next()
                .unwrap_or(&self.path)
                .to_owned()
        })
    }
}

#[derive(Clone, Debug)]
pub(super) struct DownloadFile {
    pub(super) url: String,
    pub(super) destination: PathBuf,
    pub(super) size_bytes: u64,
}

#[derive(Clone, Debug, Default)]
pub(super) struct HardwareFacts {
    pub(super) uma: bool,
    pub(super) vram_total_bytes: u64,
    pub(super) vram_usable_bytes: u64,
    pub(super) ram_total_bytes: u64,
    pub(super) ram_available_bytes: u64,
    pub(super) vram_label: String,
    pub(super) gpu_name: Option<String>,
    pub(super) gpu_util_percent: Option<u64>,
    pub(super) vram_used_bytes: Option<u64>,
}

impl HardwareFacts {
    pub(super) fn to_json(&self) -> Value {
        json!({
            "uma": self.uma,
            "vram_total_bytes": self.vram_total_bytes,
            "vram_usable_bytes": self.vram_usable_bytes,
            "ram_total_bytes": self.ram_total_bytes,
            "ram_available_bytes": self.ram_available_bytes,
            "vram_label": self.vram_label,
            "gpu_name": self.gpu_name,
            "gpu_util_percent": self.gpu_util_percent,
            "vram_used_bytes": self.vram_used_bytes,
        })
    }

    fn planning_budget(&self) -> u64 {
        self.vram_usable_bytes
            .saturating_add(self.ram_available_bytes)
            .max(self.vram_usable_bytes)
    }
}

#[derive(Clone, Debug)]
pub(super) struct RuntimeSnapshot {
    pub(super) tag: String,
    pub(super) configured_tag: String,
    pub(super) update_available: bool,
    pub(super) runtime_installed: bool,
    pub(super) runtime_backend: Option<String>,
    pub(super) server_running: bool,
    pub(super) server_base_url: Option<String>,
    pub(super) loaded_models: Map<String, Value>,
    pub(super) placement: Map<String, Value>,
    pub(super) loading: Map<String, Value>,
}

impl Default for RuntimeSnapshot {
    fn default() -> Self {
        Self {
            tag: DEFAULT_ENGINE_TAG.to_owned(),
            configured_tag: DEFAULT_ENGINE_TAG.to_owned(),
            update_available: false,
            runtime_installed: false,
            runtime_backend: None,
            server_running: false,
            server_base_url: None,
            loaded_models: Map::new(),
            placement: Map::new(),
            loading: Map::new(),
        }
    }
}

#[derive(Debug)]
pub(super) enum DownloadError {
    Paused,
    Failed(String),
}

#[derive(Debug)]
pub(super) enum ServerError {
    Conflict(String),
    Upstream(String),
}

/// Injectable seam for all local-runtime side effects.
pub(in crate::api_server::dashboard) trait LocalModelsRuntime:
    Send + Sync
{
    fn snapshot(&self, _profile_root: &Path, config: &Value) -> RuntimeSnapshot {
        let section = config.get("local_runtime").and_then(Value::as_object);
        let enabled = section
            .and_then(|section| section.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let backend = section
            .and_then(|section| section.get("backend"))
            .and_then(Value::as_str)
            .unwrap_or("auto");
        RuntimeSnapshot {
            tag: DEFAULT_ENGINE_TAG.to_owned(),
            configured_tag: DEFAULT_ENGINE_TAG.to_owned(),
            runtime_backend: (enabled && backend != "auto").then(|| backend.to_owned()),
            ..RuntimeSnapshot::default()
        }
    }

    fn hardware(&self, _profile_root: &Path) -> HardwareFacts {
        probe_host_hardware()
    }

    fn install_runtime(
        &self,
        _profile_root: &Path,
        backend: &str,
        _progress: &mut dyn FnMut(&str, u64, Option<u64>),
    ) -> Result<String, String> {
        Err(format!(
            "local runtime install is unavailable in this build (backend {backend})"
        ))
    }

    fn download(
        &self,
        _profile_root: &Path,
        files: &[DownloadFile],
        progress: &mut dyn FnMut(u64, Option<u64>),
        pause: &AtomicBool,
    ) -> Result<(), DownloadError> {
        download_files_http(files, progress, pause).map(|_| ())
    }

    fn unload_model(&self, profile_root: &Path, model_id: &str) -> Result<(), ServerError> {
        let config = read_config_value(profile_root);
        let snapshot = self.snapshot(profile_root, &config);
        if !snapshot.server_running {
            return Err(ServerError::Conflict(
                "local server is not running".to_owned(),
            ));
        }
        if model_id.trim().is_empty() {
            return Err(ServerError::Conflict("model_id required".to_owned()));
        }
        Ok(())
    }

    fn start_server(&self, profile_root: &Path) -> Result<(), ServerError> {
        let config = read_config_value(profile_root);
        let snapshot = self.snapshot(profile_root, &config);
        if !snapshot.runtime_installed {
            return Err(ServerError::Upstream(SERVER_START_FAILED.to_owned()));
        }
        Ok(())
    }

    fn stop_server(&self, profile_root: &Path) -> Result<(), ServerError> {
        let config = read_config_value(profile_root);
        let snapshot = self.snapshot(profile_root, &config);
        if !snapshot.server_running {
            return Err(ServerError::Conflict(
                "local server is not running".to_owned(),
            ));
        }
        Ok(())
    }

    fn assign_default(&self, profile_root: &Path, model_id: &str) -> Result<(), String> {
        write_config_changes(profile_root, |mut updated| {
            for (key, value) in [
                ("model.provider", json!("llamacpp")),
                ("model.default", json!(model_id)),
            ] {
                updated = document::set_text(&updated, key, &value, false)
                    .map_err(|error| format!("{error:#}"))?;
            }
            for key in ["model.base_url", "model.api_key"] {
                if let Some(next) =
                    document::unset_text(&updated, key).map_err(|error| format!("{error:#}"))?
                {
                    updated = next;
                }
            }
            Ok(updated)
        })
    }

    fn refresh(&self, _profile_root: &Path) {}

    fn search_models(
        &self,
        _profile_root: &Path,
        _query: &str,
        _limit: usize,
    ) -> Result<Vec<Value>, String> {
        Err("Hugging Face search is unavailable in this build".to_owned())
    }

    fn repo_files(
        &self,
        _profile_root: &Path,
        _repo: &str,
        _budget: &HardwareFacts,
    ) -> Result<Vec<Value>, String> {
        Err("Hugging Face repository browsing is unavailable in this build".to_owned())
    }
}

pub(in crate::api_server::dashboard) fn default_local_models_runtime() -> Arc<dyn LocalModelsRuntime>
{
    Arc::new(DefaultLocalModelsRuntime)
}

pub(super) struct DefaultLocalModelsRuntime;

impl LocalModelsRuntime for DefaultLocalModelsRuntime {}

fn read_config_value(root: &Path) -> Value {
    let raw = hermes_config::profile_config::read_config(root).unwrap_or_default();
    document::parse_document(&raw).unwrap_or_else(|_| json!({}))
}

fn write_config_changes(
    root: &Path,
    update: impl FnOnce(String) -> Result<String, String>,
) -> Result<(), String> {
    let _guard = state_write_lock();
    let raw =
        hermes_config::profile_config::read_config(root).map_err(|error| format!("{error:#}"))?;
    let trimmed = raw.trim_start_matches('\u{feff}').to_owned();
    let base = if trimmed.trim().is_empty() {
        "{}".to_owned()
    } else {
        trimmed
    };
    let updated = update(base)?;
    hermes_tools::profile_store::write_config(root, &updated).map_err(|error| format!("{error:#}"))
}

fn set_runtime_enabled(root: &Path, enabled: bool) -> Result<(), String> {
    write_config_changes(root, |updated| {
        document::set_text(&updated, "local_runtime.enabled", &json!(enabled), false)
            .map_err(|error| format!("{error:#}"))
    })
}

fn models_dir(profile_root: &Path) -> PathBuf {
    scope::state_root(profile_root).join("models")
}

fn assets_dir(profile_root: &Path) -> PathBuf {
    models_dir(profile_root).join("assets")
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn human_gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / (1u64 << 30) as f64)
}

fn k_label(tokens: u64) -> String {
    format!("{}K", tokens / 1024)
}

fn split_part_regex() -> &'static regex::Regex {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| {
        regex::Regex::new(r"(?i)-(\d{5})-of-(\d{5})(?:\.gguf)?$").expect("split regex")
    })
}

fn model_id_for_stem(stem: &str) -> String {
    split_part_regex().replace(stem, "").into_owned()
}

fn staged_in(dir: &Path, require_complete: bool) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"))
        })
        .collect();
    files.sort();
    let names: std::collections::HashSet<String> = files
        .iter()
        .filter_map(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        })
        .collect();
    let mut out = Vec::new();
    for path in files {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(captures) = split_part_regex().captures(name) else {
            out.push(path);
            continue;
        };
        if &captures[1] != "00001" {
            continue;
        }
        let stem = &name[..captures.get(0).unwrap().start()];
        let total: u32 = captures[2].parse().unwrap_or(0);
        let complete = (2..=total)
            .all(|index| names.contains(&format!("{stem}-{index:05}-of-{:05}.gguf", total)));
        if !require_complete || complete {
            out.push(path);
        }
    }
    out
}

fn staged_models(profile_root: &Path) -> Vec<PathBuf> {
    staged_in(&models_dir(profile_root), true)
}

fn staged_model_ids(profile_root: &Path) -> Vec<String> {
    staged_models(profile_root)
        .iter()
        .filter_map(|path| path.file_stem().and_then(|stem| stem.to_str()))
        .map(model_id_for_stem)
        .collect()
}

// ---------------------------------------------------------------------------
// Catalog
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct CatalogVariant {
    quant: String,
    validated: bool,
    files: Vec<AssetFile>,
}

fn parse_asset(value: &Value) -> Option<AssetFile> {
    let path = value.get("path").and_then(Value::as_str)?.to_owned();
    Some(AssetFile {
        path,
        size_bytes: value.get("size_bytes").and_then(Value::as_u64).unwrap_or(0),
        local: value
            .get("local")
            .and_then(Value::as_str)
            .map(str::to_owned),
        repo: value.get("repo").and_then(Value::as_str).map(str::to_owned),
        revision: value
            .get("revision")
            .and_then(Value::as_str)
            .unwrap_or("main")
            .to_owned(),
    })
}

#[derive(Clone, Debug)]
struct CatalogEntry {
    id: String,
    display_name: String,
    description: String,
    repo: String,
    n_ctx_train: u64,
    variants: Vec<CatalogVariant>,
    mmproj: Option<AssetFile>,
    draft: Option<AssetFile>,
    mtp_head: Option<AssetFile>,
    min_engine: String,
    mtp_capable: bool,
    recommend: bool,
    quality: i64,
}

impl CatalogEntry {
    fn from_value(value: &Value) -> Option<Self> {
        let id = value.get("id").and_then(Value::as_str)?.to_owned();
        let variants: Vec<CatalogVariant> = value
            .get("variants")
            .and_then(Value::as_array)?
            .iter()
            .filter_map(|variant| {
                let files: Vec<AssetFile> = variant
                    .get("files")
                    .and_then(Value::as_array)?
                    .iter()
                    .filter_map(parse_asset)
                    .collect();
                if files.is_empty() {
                    return None;
                }
                Some(CatalogVariant {
                    quant: variant
                        .get("quant")
                        .and_then(Value::as_str)
                        .unwrap_or("Q4")
                        .to_owned(),
                    validated: variant
                        .get("validated")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    files,
                })
            })
            .collect();
        if variants.is_empty() {
            return None;
        }
        let mmproj = value.get("mmproj").and_then(parse_asset);
        let draft = value.get("draft").and_then(parse_asset);
        let mtp_head = value.get("mtp_head").and_then(parse_asset);
        let mtp = value.get("mtp").and_then(Value::as_bool).unwrap_or(false);
        let mtp_capable = mtp || mtp_head.is_some();
        Some(Self {
            id,
            display_name: value
                .get("display_name")
                .and_then(Value::as_str)
                .unwrap_or("Model")
                .to_owned(),
            description: value
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            repo: value
                .get("repo")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            n_ctx_train: value
                .get("n_ctx_train")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            variants,
            mmproj,
            draft,
            mtp_head,
            min_engine: value
                .get("min_engine")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            mtp_capable,
            recommend: value
                .get("recommend")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            quality: value.get("quality").and_then(Value::as_i64).unwrap_or(0),
        })
    }
}

fn catalog_entries() -> Vec<CatalogEntry> {
    let parsed: Value =
        serde_json::from_str(CATALOG_JSON).unwrap_or_else(|_| json!({"models": []}));
    parsed
        .get("models")
        .and_then(Value::as_array)
        .map(|models| models.iter().filter_map(CatalogEntry::from_value).collect())
        .unwrap_or_default()
}

fn hf_url(repo: &str, path: &str, revision: &str) -> String {
    format!("https://huggingface.co/{repo}/resolve/{revision}/{path}")
}

fn variant_model_id(variant: &CatalogVariant) -> String {
    let raw = variant
        .files
        .first()
        .map(|file| file.local_name())
        .unwrap_or_default();
    model_id_for_stem(raw.trim_end_matches(".gguf"))
}

impl CatalogEntry {
    fn install_files(&self, variant: &CatalogVariant) -> Vec<AssetFile> {
        let mut files = variant.files.clone();
        if let Some(mmproj) = &self.mmproj {
            files.push(mmproj.clone());
        }
        if let Some(mtp_head) = &self.mtp_head {
            files.push(mtp_head.clone());
        }
        files
    }

    fn download_files(&self, variant: &CatalogVariant) -> Vec<AssetFile> {
        let mut files = self.install_files(variant);
        if let Some(draft) = &self.draft {
            files.push(draft.clone());
        }
        files
    }

    fn download_bytes(&self, variant: &CatalogVariant) -> u64 {
        self.download_files(variant)
            .iter()
            .map(|file| file.size_bytes)
            .sum()
    }

    fn plan(&self, profile_root: &Path, variant: &CatalogVariant) -> Vec<DownloadFile> {
        let mut plan = Vec::new();
        for file in &variant.files {
            plan.push(DownloadFile {
                url: hf_url(&self.repo, &file.path, &file.revision),
                destination: models_dir(profile_root).join(file.local_name()),
                size_bytes: file.size_bytes,
            });
        }
        for asset in [
            self.mmproj.as_ref(),
            self.draft.as_ref(),
            self.mtp_head.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            plan.push(DownloadFile {
                url: hf_url(
                    asset.repo.as_deref().unwrap_or(&self.repo),
                    &asset.path,
                    &asset.revision,
                ),
                destination: assets_dir(profile_root).join(asset.local_name()),
                size_bytes: asset.size_bytes,
            });
        }
        plan
    }

    fn installed(&self, profile_root: &Path, variant: &CatalogVariant) -> bool {
        self.install_files(variant).iter().all(|file| {
            let base = if variant.files.iter().any(|part| part == file) {
                models_dir(profile_root)
            } else {
                assets_dir(profile_root)
            };
            base.join(file.local_name()).is_file()
        })
    }
}

fn installed_engine_too_old(min_engine: &str, snapshot: &RuntimeSnapshot) -> bool {
    if min_engine.is_empty() {
        return false;
    }
    let tag = snapshot
        .runtime_backend
        .as_deref()
        .map(|_| snapshot.tag.as_str())
        .unwrap_or(snapshot.configured_tag.as_str());
    let parse = |value: &str| value.trim_start_matches('b').parse::<u64>().ok();
    match (parse(tag), parse(min_engine)) {
        (Some(installed), Some(required)) => installed < required,
        _ => false,
    }
}

fn select_variant<'a>(
    entry: &'a CatalogEntry,
    budget: &HardwareFacts,
) -> Option<&'a CatalogVariant> {
    let variant = entry.variants.last()?;
    let total = entry.download_bytes(variant);
    (total <= budget.planning_budget()).then_some(variant)
}

fn recommended_entry<'a>(
    entries: &'a [CatalogEntry],
    budget: &HardwareFacts,
    snapshot: &RuntimeSnapshot,
) -> Option<&'a CatalogEntry> {
    entries
        .iter()
        .filter(|entry| entry.recommend)
        .filter(|entry| !installed_engine_too_old(&entry.min_engine, snapshot))
        .filter(|entry| select_variant(entry, budget).is_some())
        .max_by_key(|entry| entry.quality)
}

fn catalog_row(
    entry: &CatalogEntry,
    profile_root: &Path,
    budget: &HardwareFacts,
    snapshot: &RuntimeSnapshot,
    recommended_id: Option<&str>,
    staged_ids: &[String],
) -> Value {
    let choice = select_variant(entry, budget);
    let downloaded = entry.variants.iter().find(|variant| {
        staged_ids.contains(&variant_model_id(variant)) && entry.installed(profile_root, variant)
    });
    let mut row = Map::new();
    row.insert("id".to_owned(), json!(entry.id));
    row.insert("display_name".to_owned(), json!(entry.display_name));
    row.insert("description".to_owned(), json!(entry.description));
    row.insert("native_context".to_owned(), json!(entry.n_ctx_train));
    row.insert(
        "native_context_label".to_owned(),
        json!(k_label(entry.n_ctx_train)),
    );
    row.insert(
        "recommended".to_owned(),
        json!(recommended_id == Some(entry.id.as_str())),
    );
    row.insert(
        "recommended_reason".to_owned(),
        if recommended_id == Some(entry.id.as_str()) {
            json!("best-quality-resident")
        } else {
            Value::Null
        },
    );
    row.insert("downloaded".to_owned(), json!(downloaded.is_some()));
    row.insert(
        "downloaded_model_id".to_owned(),
        downloaded
            .map(|variant| json!(variant_model_id(variant)))
            .unwrap_or(Value::Null),
    );
    row.insert(
        "downloaded_quant".to_owned(),
        downloaded
            .map(|variant| json!(variant.quant))
            .unwrap_or(Value::Null),
    );
    row.insert("mtp".to_owned(), json!(entry.mtp_capable));
    row.insert("vision".to_owned(), json!(entry.mmproj.is_some()));
    let too_old = installed_engine_too_old(&entry.min_engine, snapshot);
    row.insert("needs_engine".to_owned(), json!(too_old));
    row.insert(
        "min_engine".to_owned(),
        if entry.min_engine.is_empty() {
            Value::Null
        } else {
            json!(entry.min_engine)
        },
    );
    let Some(variant) = choice else {
        let smallest = entry
            .variants
            .iter()
            .min_by_key(|variant| entry.download_bytes(variant))
            .expect("catalog entries have variants");
        let smallest_total = entry.download_bytes(smallest);
        row.insert("fits".to_owned(), json!(false));
        row.insert("size_bytes".to_owned(), json!(smallest_total));
        row.insert("size_label".to_owned(), json!(human_gb(smallest_total)));
        row.insert(
            "fit_summary".to_owned(),
            json!("Needs more memory than this machine has"),
        );
        row.insert(
            "fit_detail".to_owned(),
            json!(format!(
                "even the most compact build ({}, {}) exceeds GPU + system memory",
                smallest.quant,
                human_gb(smallest_total)
            )),
        );
        return Value::Object(row);
    };
    let total = entry.download_bytes(variant);
    let start_window = entry.n_ctx_train.clamp(1, 65536);
    let spilled = total > budget.vram_usable_bytes;
    row.insert("fits".to_owned(), json!(true));
    row.insert("model_id".to_owned(), json!(variant_model_id(variant)));
    row.insert("quant".to_owned(), json!(variant.quant));
    row.insert("quant_validated".to_owned(), json!(variant.validated));
    row.insert("size_bytes".to_owned(), json!(total));
    row.insert("size_label".to_owned(), json!(human_gb(total)));
    row.insert("variant_count".to_owned(), json!(entry.variants.len()));
    row.insert(
        "quant_reason".to_owned(),
        json!(format!(
            "Recommended build ({}) — the quant class this engine is optimized for; runs fully on your GPU with a large context window",
            variant.quant
        )),
    );
    row.insert("start_window".to_owned(), json!(start_window));
    row.insert(
        "start_window_label".to_owned(),
        json!(k_label(start_window)),
    );
    row.insert("spilled".to_owned(), json!(spilled));
    let shape = if start_window >= entry.n_ctx_train {
        format!("runs at its full {} context", k_label(entry.n_ctx_train))
    } else {
        format!(
            "starts at {} and grows toward {} as you use it",
            k_label(start_window),
            k_label(entry.n_ctx_train)
        )
    };
    row.insert(
        "fit_summary".to_owned(),
        json!(format!(
            "{shape}{}",
            if spilled {
                " (larger than your GPU memory — runs slower)"
            } else {
                ""
            }
        )),
    );
    Value::Object(row)
}

// ---------------------------------------------------------------------------
// Hardware probe (default)
// ---------------------------------------------------------------------------

fn ram_bytes() -> (u64, u64) {
    #[cfg(target_os = "linux")]
    {
        if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
            let mut total = None;
            let mut available = None;
            for line in text.lines() {
                let Some((name, value)) = line.split_once(':') else {
                    continue;
                };
                let mut parts = value.split_whitespace();
                let Some(number) = parts.next().and_then(|value| value.parse::<u64>().ok()) else {
                    continue;
                };
                if parts.next() != Some("kB") {
                    continue;
                }
                let bytes = number.saturating_mul(1024);
                match name {
                    "MemTotal" => total = Some(bytes),
                    "MemAvailable" => available = Some(bytes),
                    "MemFree" if available.is_none() => available = Some(bytes),
                    _ => {}
                }
            }
            if let (Some(total), Some(available)) = (total, available) {
                return (total, available.min(total));
            }
        }
        return (0, 0);
    }
    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "hw.memsize"])
            .output();
        let total = output
            .ok()
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .and_then(|text| text.trim().parse::<u64>().ok())
            .unwrap_or(0);
        (total, total / 2)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        (0, 0)
    }
}

fn probe_host_hardware() -> HardwareFacts {
    let (ram_total_bytes, ram_available_bytes) = ram_bytes();
    HardwareFacts {
        uma: true,
        vram_total_bytes: ram_total_bytes,
        vram_usable_bytes: ram_available_bytes,
        ram_total_bytes,
        ram_available_bytes,
        vram_label: human_gb(ram_total_bytes),
        gpu_name: None,
        gpu_util_percent: None,
        vram_used_bytes: None,
    }
}

// ---------------------------------------------------------------------------
// Default download transport
// ---------------------------------------------------------------------------

fn percent_encode_path_segment(path: &str) -> String {
    let mut out = String::new();
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn download_files_http(
    files: &[DownloadFile],
    progress: &mut dyn FnMut(u64, Option<u64>),
    pause: &AtomicBool,
) -> Result<(), DownloadError> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .map_err(|error| DownloadError::Failed(error.to_string()))?;
    let total: u64 = files.iter().map(|file| file.size_bytes).sum();
    let total_opt = (total > 0).then_some(total);
    let mut done_before = 0u64;
    for file in files {
        if pause.load(Ordering::SeqCst) {
            return Err(DownloadError::Paused);
        }
        if let Some(parent) = file.destination.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| DownloadError::Failed(error.to_string()))?;
        }
        let part = file.destination.with_extension("part");
        let existing = std::fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0);
        let mut request = client.get(&file.url);
        if existing > 0 {
            request = request.header(reqwest::header::RANGE, format!("bytes={existing}-"));
        }
        let mut response = request
            .send()
            .map_err(|error| DownloadError::Failed(error.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(DownloadError::Failed(format!(
                "download failed with HTTP {}",
                status.as_u16()
            )));
        }
        let mut written = if existing > 0 && status.as_u16() == 206 {
            existing
        } else {
            0
        };
        use std::io::{Read, Write};
        let mut file_handle = std::fs::OpenOptions::new()
            .create(true)
            .append(written > 0)
            .write(true)
            .truncate(written == 0)
            .open(&part)
            .map_err(|error| DownloadError::Failed(error.to_string()))?;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            if pause.load(Ordering::SeqCst) {
                let _ = file_handle.flush();
                return Err(DownloadError::Paused);
            }
            let read = response
                .read(&mut buffer)
                .map_err(|error| DownloadError::Failed(error.to_string()))?;
            if read == 0 {
                break;
            }
            file_handle
                .write_all(&buffer[..read])
                .map_err(|error| DownloadError::Failed(error.to_string()))?;
            written = written.saturating_add(read as u64);
            progress(done_before.saturating_add(written), total_opt);
        }
        file_handle
            .flush()
            .map_err(|error| DownloadError::Failed(error.to_string()))?;
        if file.size_bytes > 0 && written < file.size_bytes {
            let _ = std::fs::remove_file(&part);
            return Err(DownloadError::Failed(format!(
                "IncompleteRead: expected {} bytes, got {written}",
                file.size_bytes
            )));
        }
        std::fs::rename(&part, &file.destination)
            .map_err(|error| DownloadError::Failed(error.to_string()))?;
        done_before = done_before.saturating_add(written.max(file.size_bytes));
        progress(done_before, total_opt);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Job registry
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct JobRecord {
    id: String,
    kind: String,
    target: String,
    model_id: Option<String>,
    status: String,
    phase: String,
    detail: String,
    total_bytes: Option<u64>,
    done_bytes: u64,
    started_at: f64,
    error: Option<String>,
}

#[derive(Clone, Debug)]
struct ResumePlan {
    profile_root: PathBuf,
    files: Vec<DownloadFile>,
    phase: String,
    detail: String,
    done_detail: String,
    refresh: bool,
}

struct JobEntry {
    record: JobRecord,
    pause: Arc<AtomicBool>,
    resume: Option<ResumePlan>,
    can_resume: bool,
}

#[derive(Default)]
struct JobsInner {
    entries: HashMap<String, JobEntry>,
}

pub(in crate::api_server::dashboard) struct LocalModelsState {
    runtime: Mutex<Arc<dyn LocalModelsRuntime>>,
    jobs: Mutex<JobsInner>,
    quickstart_active: AtomicBool,
}

impl LocalModelsState {
    pub(in crate::api_server::dashboard) fn new(runtime: Arc<dyn LocalModelsRuntime>) -> Self {
        Self {
            runtime: Mutex::new(runtime),
            jobs: Mutex::default(),
            quickstart_active: AtomicBool::new(false),
        }
    }

    #[allow(dead_code)]
    pub(in crate::api_server::dashboard) fn set_runtime(
        &self,
        runtime: Arc<dyn LocalModelsRuntime>,
    ) {
        *self
            .runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = runtime;
    }

    fn runtime(&self) -> Arc<dyn LocalModelsRuntime> {
        self.runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[allow(clippy::too_many_arguments)]
    fn create_job(
        &self,
        kind: &str,
        target: String,
        model_id: Option<String>,
        phase: &str,
        detail: &str,
        started_at: f64,
        resume: Option<ResumePlan>,
    ) -> String {
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_owned();
        let entry = JobEntry {
            record: JobRecord {
                id: id.clone(),
                kind: kind.to_owned(),
                target,
                model_id,
                status: "running".to_owned(),
                phase: phase.to_owned(),
                detail: detail.to_owned(),
                total_bytes: None,
                done_bytes: 0,
                started_at,
                error: None,
            },
            pause: Arc::new(AtomicBool::new(false)),
            resume,
            can_resume: false,
        };
        let mut inner = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.entries.len() >= MAX_JOB_RECORDS
            && let Some(oldest) = inner
                .entries
                .values()
                .filter(|entry| entry.record.status != "running" && entry.record.status != "paused")
                .min_by(|left, right| left.record.started_at.total_cmp(&right.record.started_at))
                .map(|entry| entry.record.id.clone())
        {
            inner.entries.remove(&oldest);
        }
        inner.entries.insert(id.clone(), entry);
        id
    }

    fn update_job(&self, id: &str, update: impl FnOnce(&mut JobEntry)) {
        let mut inner = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = inner.entries.get_mut(id) {
            update(entry);
        }
    }

    fn job_view(entry: &JobEntry) -> Value {
        let record = &entry.record;
        let pause_requested = record.status == "running"
            && entry.pause.load(Ordering::SeqCst)
            && DOWNLOAD_PHASES.contains(&record.phase.as_str());
        let can_pause = record.status == "running"
            && DOWNLOAD_PHASES.contains(&record.phase.as_str())
            && !pause_requested;
        let can_resume = record.status == "paused" && entry.can_resume;
        let mut object = Map::new();
        object.insert("job_id".to_owned(), json!(record.id));
        object.insert("kind".to_owned(), json!(record.kind));
        object.insert("target".to_owned(), json!(record.target));
        object.insert("model_id".to_owned(), json!(record.model_id));
        object.insert("status".to_owned(), json!(record.status));
        object.insert("phase".to_owned(), json!(record.phase));
        object.insert("detail".to_owned(), json!(record.detail));
        object.insert("total_bytes".to_owned(), json!(record.total_bytes));
        object.insert("done_bytes".to_owned(), json!(record.done_bytes));
        object.insert("started_at".to_owned(), json!(record.started_at));
        object.insert("error".to_owned(), json!(record.error));
        object.insert("pause_requested".to_owned(), json!(pause_requested));
        object.insert("can_pause".to_owned(), json!(can_pause));
        object.insert("can_resume".to_owned(), json!(can_resume));
        if let Some(total) = record.total_bytes
            && total > 0
        {
            object.insert(
                "percent".to_owned(),
                json!((record.done_bytes.saturating_mul(100) / total).min(100)),
            );
        }
        Value::Object(object)
    }

    fn job(&self, id: &str) -> Option<Value> {
        let inner = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.entries.get(id).map(Self::job_view)
    }

    fn jobs(&self) -> Vec<Value> {
        let inner = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut jobs: Vec<&JobEntry> = inner.entries.values().collect();
        jobs.sort_by(|left, right| right.record.started_at.total_cmp(&left.record.started_at));
        let mut rows = Vec::new();
        for entry in &jobs {
            if matches!(entry.record.status.as_str(), "running" | "paused") {
                rows.push(Self::job_view(entry));
            }
        }
        let mut recent = 0usize;
        for entry in &jobs {
            if matches!(entry.record.status.as_str(), "done" | "error") && recent < 20 {
                rows.push(Self::job_view(entry));
                recent += 1;
            }
        }
        rows
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_download_job(
        self: &Arc<Self>,
        dashboard: Arc<super::DashboardState>,
        job_id: String,
        profile_root: PathBuf,
        files: Vec<DownloadFile>,
        phase: String,
        detail: String,
        done_detail: String,
        refresh: bool,
    ) {
        let runtime = self.runtime();
        let pause = {
            let inner = self
                .jobs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner
                .entries
                .get(&job_id)
                .map(|entry| Arc::clone(&entry.pause))
                .unwrap_or_else(|| Arc::new(AtomicBool::new(false)))
        };
        let state = Arc::clone(self);
        let total: u64 = files.iter().map(|file| file.size_bytes).sum();
        let total_opt = (total > 0).then_some(total);
        state.update_job(&job_id, |entry| {
            entry.record.phase = phase.clone();
            entry.record.detail = detail.clone();
            entry.record.status = "running".to_owned();
            entry.record.error = None;
            entry.record.total_bytes = total_opt;
            entry.can_resume = false;
        });
        let dashboard_for_task = Arc::clone(&dashboard);
        let job_id_for_task = job_id.clone();
        let state_for_task = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let root_for_download = profile_root.clone();
            let root_for_refresh = profile_root.clone();
            let runtime_for_refresh = Arc::clone(&runtime);
            let result = runtime.download(
                &root_for_download,
                &files,
                &mut |done, total| {
                    dashboard_for_task
                        .local_models
                        .update_job(&job_id_for_task, |entry| {
                            entry.record.done_bytes = done;
                            if total.is_some() {
                                entry.record.total_bytes = total;
                            }
                        });
                },
                &pause,
            );
            match result {
                Ok(()) => {
                    if refresh {
                        runtime_for_refresh.refresh(&root_for_refresh);
                    }
                    state_for_task.update_job(&job_id, |entry| {
                        entry.record.status = "done".to_owned();
                        entry.record.phase = "done".to_owned();
                        entry.record.detail = done_detail;
                        entry.record.error = None;
                        entry.can_resume = false;
                        entry.resume = None;
                    });
                }
                Err(DownloadError::Paused) => {
                    state_for_task.update_job(&job_id, |entry| {
                        entry.record.status = "paused".to_owned();
                        entry.record.error = None;
                        entry.can_resume = true;
                        let resume = ResumePlan {
                            profile_root: root_for_refresh.clone(),
                            files: files.clone(),
                            phase: phase.clone(),
                            detail: detail.clone(),
                            done_detail: done_detail.clone(),
                            refresh,
                        };
                        entry.resume = Some(resume);
                    });
                }
                Err(DownloadError::Failed(error)) => {
                    state_for_task.update_job(&job_id, |entry| {
                        entry.record.status = "error".to_owned();
                        entry.record.error = Some(error);
                        entry.can_resume = false;
                        entry.resume = None;
                    });
                }
            }
        });
    }

    fn spawn_activate_job(
        self: &Arc<Self>,
        job_id: String,
        profile_root: PathBuf,
        model_id: String,
    ) {
        let runtime = self.runtime();
        let state = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let result = (|| -> Result<(), String> {
                runtime
                    .start_server(&profile_root)
                    .map_err(server_error_text)?;
                set_runtime_enabled(&profile_root, true)?;
                runtime.assign_default(&profile_root, &model_id)?;
                Ok(())
            })();
            match result {
                Ok(()) => state.update_job(&job_id, |entry| {
                    entry.record.status = "done".to_owned();
                    entry.record.phase = "done".to_owned();
                    entry.record.detail = format!("{model_id} is the default for new chats");
                }),
                Err(error) => state.update_job(&job_id, |entry| {
                    entry.record.status = "error".to_owned();
                    entry.record.error = Some(error);
                }),
            }
        });
    }
}

fn server_error_text(error: ServerError) -> String {
    match error {
        ServerError::Conflict(message) | ServerError::Upstream(message) => message,
    }
}

fn server_error_response(error: ServerError) -> Response {
    match error {
        ServerError::Conflict(message) => json_error(StatusCode::CONFLICT, message),
        ServerError::Upstream(message) => json_error(StatusCode::BAD_GATEWAY, message),
    }
}

fn parse_object(body: &[u8]) -> Option<Map<String, Value>> {
    if body.is_empty() {
        return Some(Map::new());
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Some(object),
        _ => None,
    }
}

fn resolve_profile_query(
    state: &GatewayState,
    query: &HashMap<String, String>,
) -> Result<scope::ProfileScope, Response> {
    scope::resolve_query(state, query, true)
}

fn models_dir_for(state: &GatewayState) -> PathBuf {
    models_dir(&state.profile_root)
}

fn valid_model_id(model_id: &str) -> bool {
    !model_id.is_empty()
        && model_id.len() <= 200
        && model_id != "."
        && model_id != ".."
        && model_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '+'))
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

/// `GET /api/local-models/status`.
pub(super) async fn status(State(state): State<GatewayState>) -> Response {
    let root = state.profile_root.clone();
    let dashboard = Arc::clone(&state.dashboard);
    let result = tokio::task::spawn_blocking(move || {
        let config = read_config_value(&root);
        let section = config.get("local_runtime").and_then(Value::as_object);
        let enabled = section
            .and_then(|section| section.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let snapshot = dashboard.local_models.runtime().snapshot(&root, &config);
        let active_model_id = config
            .get("model")
            .and_then(Value::as_object)
            .and_then(|model| {
                let provider = model
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if matches!(provider.as_str(), "llamacpp" | "llama.cpp" | "llama-cpp") {
                    model
                        .get("default")
                        .or_else(|| model.get("name"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                } else {
                    None
                }
            });
        let dir = models_dir(&root);
        let models: Vec<Value> = if dir.is_dir() {
            staged_models(&root)
                .iter()
                .filter_map(|path| {
                    let stem = path.file_stem()?.to_str()?;
                    let model_id = model_id_for_stem(stem);
                    let name = path.file_name()?.to_str()?;
                    let split = split_part_regex().captures(name);
                    let files: Vec<PathBuf> = if let Some(captures) = split {
                        let stem = &name[..captures.get(0)?.start()];
                        let total: u32 = captures[2].parse().ok()?;
                        (1..=total)
                            .map(|index| {
                                dir.join(format!("{stem}-{index:05}-of-{:05}.gguf", total))
                            })
                            .collect()
                    } else {
                        vec![path.clone()]
                    };
                    let size: u64 = files
                        .iter()
                        .map(|file| std::fs::metadata(file).map(|meta| meta.len()).unwrap_or(0))
                        .sum();
                    Some(json!({
                        "id": model_id,
                        "size_bytes": size,
                        "size_label": human_gb(size),
                    }))
                })
                .collect()
        } else {
            Vec::new()
        };
        json!({
            "enabled": enabled,
            "tag": snapshot.tag,
            "configured_tag": snapshot.configured_tag,
            "update_available": snapshot.update_available,
            "runtime_installed": snapshot.runtime_installed,
            "runtime_backend": snapshot.runtime_backend,
            "server_running": snapshot.server_running,
            "server_base_url": snapshot.server_base_url,
            "active_model_id": active_model_id,
            "loaded_models": snapshot.loaded_models,
            "loading": snapshot.loading,
            "placement": snapshot.placement,
            "models": models,
            "models_dir": dir.display().to_string(),
        })
    })
    .await;
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read local models status",
        ),
    }
}

/// `GET /api/local-models/hardware`.
pub(super) async fn hardware(State(state): State<GatewayState>) -> Response {
    let root = state.profile_root.clone();
    let dashboard = Arc::clone(&state.dashboard);
    let result = tokio::task::spawn_blocking(move || {
        dashboard.local_models.runtime().hardware(&root).to_json()
    })
    .await;
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read hardware facts",
        ),
    }
}

/// `GET /api/local-models/catalog`.
pub(super) async fn catalog(State(state): State<GatewayState>) -> Response {
    let root = state.profile_root.clone();
    let dashboard = Arc::clone(&state.dashboard);
    let result = tokio::task::spawn_blocking(move || {
        let config = read_config_value(&root);
        let runtime = dashboard.local_models.runtime();
        let snapshot = runtime.snapshot(&root, &config);
        let hardware = runtime.hardware(&root);
        let entries = catalog_entries();
        let recommended =
            recommended_entry(&entries, &hardware, &snapshot).map(|entry| entry.id.clone());
        let staged_ids = staged_model_ids(&root);
        let rows: Vec<Value> = entries
            .iter()
            .map(|entry| {
                catalog_row(
                    entry,
                    &root,
                    &hardware,
                    &snapshot,
                    recommended.as_deref(),
                    &staged_ids,
                )
            })
            .collect();
        json!({"models": rows})
    })
    .await;
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read local models catalog",
        ),
    }
}

/// `POST /api/local-models/runtime/install`.
pub(super) async fn runtime_install(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let backend = object
        .get("backend")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("auto")
        .to_ascii_lowercase();
    if !matches!(
        backend.as_str(),
        "auto" | "cuda" | "vulkan" | "metal" | "hip"
    ) {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("backend {backend:?} is not pinned for this build"),
        );
    }
    let resolved = match resolve_profile_query(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let config = read_config_value(&resolved.root);
    let snapshot = state
        .dashboard
        .local_models
        .runtime()
        .snapshot(&resolved.root, &config);
    let tag = snapshot.configured_tag;
    let job_id = state.dashboard.local_models.create_job(
        "runtime-install",
        format!("llama.cpp {tag} ({backend})"),
        None,
        "installing-runtime",
        "Preparing the pinned local engine",
        now_epoch(),
        None,
    );
    let runtime = state.dashboard.local_models.runtime();
    let dashboard = Arc::clone(&state.dashboard);
    let job_id_task = job_id.clone();
    let root = resolved.root.clone();
    let backend_task = backend.clone();
    let tag_task = tag.clone();
    tokio::task::spawn_blocking(move || {
        dashboard.local_models.update_job(&job_id_task, |entry| {
            entry.record.phase = "installing-runtime".to_owned();
            entry.record.detail = "Preparing the pinned local engine".to_owned();
        });
        let result = runtime.install_runtime(&root, &backend_task, &mut |stage, done, total| {
            let (phase, detail) = match stage {
                "download" => ("downloading-runtime", "Downloading the local engine"),
                "unpack" => ("unpacking-runtime", "Unpacking the local engine"),
                "verify" => ("verifying-runtime", "Verifying the local engine"),
                _ => ("installing-runtime", "Installing the local engine"),
            };
            dashboard.local_models.update_job(&job_id_task, |entry| {
                entry.record.phase = phase.to_owned();
                entry.record.detail = detail.to_owned();
                entry.record.done_bytes = done;
                if let Some(total) = total.filter(|total| *total > 0) {
                    entry.record.total_bytes = Some(total);
                }
            });
        });
        match result {
            Ok(actual_tag) => {
                runtime.refresh(&root);
                dashboard.local_models.update_job(&job_id_task, |entry| {
                    entry.record.status = "done".to_owned();
                    entry.record.phase = "done".to_owned();
                    entry.record.detail = format!("llama.cpp {actual_tag} ready ({backend_task})");
                });
            }
            Err(error) => dashboard.local_models.update_job(&job_id_task, |entry| {
                entry.record.status = "error".to_owned();
                entry.record.error = Some(error);
            }),
        }
    });
    Json(json!({
        "job_id": job_id,
        "backend": backend,
        "tag": tag_task,
    }))
    .into_response()
}

struct DownloadTarget {
    entry: CatalogEntry,
    variant: CatalogVariant,
}

fn find_download_target(
    model_id: &str,
    profile_root: &Path,
    hardware: &HardwareFacts,
    snapshot: &RuntimeSnapshot,
) -> Result<DownloadTarget, Response> {
    let entries = catalog_entries();
    if let Some(entry) = entries.into_iter().find(|entry| entry.id == model_id) {
        if installed_engine_too_old(&entry.min_engine, snapshot) {
            return Err(json_error(
                StatusCode::CONFLICT,
                format!(
                    "{} needs llama.cpp {} or newer — update the engine first",
                    entry.display_name, entry.min_engine
                ),
            ));
        }
        let Some(variant) = select_variant(&entry, hardware).cloned() else {
            return Err(json_error(
                StatusCode::CONFLICT,
                format!("no variant of {} fits this machine", entry.id),
            ));
        };
        let _ = profile_root;
        return Ok(DownloadTarget { entry, variant });
    }
    for entry in catalog_entries() {
        if let Some(variant) = entry
            .variants
            .iter()
            .find(|variant| variant_model_id(variant) == model_id)
        {
            if installed_engine_too_old(&entry.min_engine, snapshot) {
                return Err(json_error(
                    StatusCode::CONFLICT,
                    format!(
                        "{} needs llama.cpp {} or newer — update the engine first",
                        entry.display_name, entry.min_engine
                    ),
                ));
            }
            let variant = variant.clone();
            return Ok(DownloadTarget { entry, variant });
        }
    }
    Err(json_error(
        StatusCode::NOT_FOUND,
        format!("unknown model {model_id}"),
    ))
}

/// `POST /api/local-models/download`.
pub(super) async fn download(State(state): State<GatewayState>, body: Bytes) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(model_id) = object
        .get("model_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
    else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "model_id is required");
    };
    if !valid_model_id(&model_id) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "model_id contains unsupported characters",
        );
    }
    let root = state.profile_root.clone();
    let dashboard = Arc::clone(&state.dashboard);
    let runtime = dashboard.local_models.runtime();
    let config = read_config_value(&root);
    let snapshot = runtime.snapshot(&root, &config);
    let hardware = runtime.hardware(&root);
    let target = match find_download_target(&model_id, &root, &hardware, &snapshot) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let variant_id = variant_model_id(&target.variant);
    let plan = target.entry.plan(&root, &target.variant);
    if !plan.is_empty() && plan.iter().all(|file| file.destination.is_file()) {
        return Json(json!({
            "job_id": null,
            "already_downloaded": true,
            "model_id": variant_id,
        }))
        .into_response();
    }
    let job_id = dashboard.local_models.create_job(
        "model-download",
        format!("{} ({})", target.entry.display_name, target.variant.quant),
        Some(target.entry.id.clone()),
        "starting",
        "",
        now_epoch(),
        None,
    );
    let display = target.entry.display_name.clone();
    dashboard.local_models.spawn_download_job(
        Arc::clone(&dashboard),
        job_id.clone(),
        root,
        plan,
        "downloading".to_owned(),
        format!("Downloading {display}"),
        format!("{display} ready"),
        true,
    );
    Json(json!({
        "job_id": job_id,
        "model_id": variant_id,
    }))
    .into_response()
}

/// `POST /api/local-models/download/pause`.
pub(super) async fn download_pause(State(state): State<GatewayState>, body: Bytes) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(job_id) = object
        .get("job_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "job_id is required");
    };
    let paused = {
        let mut inner = state
            .dashboard
            .local_models
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = inner.entries.get_mut(job_id) else {
            return json_error(StatusCode::NOT_FOUND, "unknown download job");
        };
        let view = LocalModelsState::job_view(entry);
        if view["can_pause"].as_bool() == Some(true) {
            entry.pause.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    };
    Json(json!({"ok": true, "paused": paused})).into_response()
}

/// `POST /api/local-models/download/resume`.
pub(super) async fn download_resume(State(state): State<GatewayState>, body: Bytes) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(job_id) = object
        .get("job_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
    else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "job_id is required");
    };
    let resume = {
        let mut inner = state
            .dashboard
            .local_models
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = inner.entries.get_mut(&job_id) else {
            return json_error(StatusCode::NOT_FOUND, "unknown download job");
        };
        if entry.record.status != "paused" || !entry.can_resume {
            None
        } else {
            entry.pause.store(false, Ordering::SeqCst);
            entry.record.status = "running".to_owned();
            entry.record.error = None;
            entry.can_resume = false;
            entry.resume.take()
        }
    };
    let Some(resume) = resume else {
        return Json(json!({"ok": true, "resumed": false})).into_response();
    };
    state.dashboard.local_models.spawn_download_job(
        Arc::clone(&state.dashboard),
        job_id,
        resume.profile_root,
        resume.files,
        resume.phase,
        resume.detail,
        resume.done_detail,
        resume.refresh,
    );
    Json(json!({"ok": true, "resumed": true})).into_response()
}

/// `DELETE /api/local-models/models/{model_id}`.
pub(super) async fn delete_model(
    State(state): State<GatewayState>,
    AxumPath(model_id): AxumPath<String>,
) -> Response {
    if !valid_model_id(&model_id) {
        return json_error(StatusCode::NOT_FOUND, "model not found");
    }
    let root = state.profile_root.clone();
    let dashboard = Arc::clone(&state.dashboard);
    let result = tokio::task::spawn_blocking(move || {
        let mut files: Vec<PathBuf> = std::fs::read_dir(models_dir(&root))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.is_file()
                            && path
                                .extension()
                                .and_then(|extension| extension.to_str())
                                .is_some_and(|extension| extension.eq_ignore_ascii_case("gguf"))
                            && path
                                .file_stem()
                                .and_then(|stem| stem.to_str())
                                .is_some_and(|stem| model_id_for_stem(stem) == model_id)
                    })
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        if let Some(entry) = catalog_entries().into_iter().find(|entry| {
            entry
                .variants
                .iter()
                .any(|variant| variant_model_id(variant) == model_id || entry.id == model_id)
        }) {
            for asset in [
                entry.mmproj.as_ref(),
                entry.draft.as_ref(),
                entry.mtp_head.as_ref(),
            ]
            .into_iter()
            .flatten()
            {
                let path = assets_dir(&root).join(asset.local_name());
                if path.is_file() {
                    files.push(path);
                }
            }
        }
        if files.is_empty() {
            return Err(StatusCode::NOT_FOUND);
        }
        for path in files {
            let _ = std::fs::remove_file(path);
        }
        dashboard.local_models.runtime().refresh(&root);
        Ok::<(), StatusCode>(())
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true})).into_response(),
        Ok(Err(status)) => json_error(status, "model not found"),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to delete local model",
        ),
    }
}

/// `POST /api/local-models/quickstart`.
pub(super) async fn quickstart(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let requested = object
        .get("model_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if let Some(model_id) = requested.as_deref()
        && !valid_model_id(model_id)
    {
        return json_error(StatusCode::NOT_FOUND, format!("unknown model {model_id}"));
    }
    let resolved = match resolve_profile_query(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    if state
        .dashboard
        .local_models
        .quickstart_active
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return json_error(StatusCode::CONFLICT, "Setup is already running");
    }
    let guard = QuickstartGuard(Arc::clone(&state.dashboard));
    let root = resolved.root.clone();
    let dashboard = Arc::clone(&state.dashboard);
    let runtime = dashboard.local_models.runtime();
    let config = read_config_value(&root);
    let snapshot = runtime.snapshot(&root, &config);
    let hardware = runtime.hardware(&root);
    let entries = catalog_entries();
    let picked: Option<(CatalogEntry, CatalogVariant)> = if let Some(model_id) = requested {
        let Some(entry) = entries.iter().find(|entry| entry.id == model_id).cloned() else {
            drop(guard);
            return json_error(StatusCode::NOT_FOUND, format!("unknown model {model_id}"));
        };
        if installed_engine_too_old(&entry.min_engine, &snapshot) {
            drop(guard);
            return json_error(
                StatusCode::CONFLICT,
                format!(
                    "{} needs llama.cpp {} or newer — update the engine first",
                    entry.display_name, entry.min_engine
                ),
            );
        }
        select_variant(&entry, &hardware)
            .cloned()
            .map(|variant| (entry, variant))
    } else {
        let mut candidates: Vec<CatalogEntry> = Vec::new();
        if let Some(picked) = recommended_entry(&entries, &hardware, &snapshot) {
            candidates.push(picked.clone());
            for entry in &entries {
                if entry.id != picked.id && entry.recommend {
                    candidates.push(entry.clone());
                }
            }
        }
        if candidates.is_empty() {
            drop(guard);
            return json_error(
                StatusCode::CONFLICT,
                "No automatic recommendation for this machine — open Local Models to browse or choose a model explicitly",
            );
        }
        candidates.into_iter().find_map(|entry| {
            if installed_engine_too_old(&entry.min_engine, &snapshot) {
                return None;
            }
            select_variant(&entry, &hardware)
                .cloned()
                .map(|variant| (entry, variant))
        })
    };
    let Some((entry, variant)) = picked else {
        drop(guard);
        return json_error(
            StatusCode::CONFLICT,
            "no catalog model fits this machine — open Local Models to browse for a smaller build",
        );
    };
    let plan = entry.plan(&root, &variant);
    let missing: Vec<DownloadFile> = plan
        .into_iter()
        .filter(|file| !file.destination.is_file())
        .collect();
    let download_bytes: u64 = missing.iter().map(|file| file.size_bytes).sum();
    let need_download = !missing.is_empty();
    let need_runtime = !snapshot.runtime_installed;
    let job_id = dashboard.local_models.create_job(
        "quickstart",
        entry.display_name.clone(),
        Some(entry.id.clone()),
        "starting",
        "",
        now_epoch(),
        None,
    );
    let dashboard_task = Arc::clone(&dashboard);
    let job_id_task = job_id.clone();
    let root_task = root.clone();
    let entry_task = entry.clone();
    let variant_task = variant.clone();
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let result = (|| -> Result<(), String> {
            if need_runtime {
                runtime.install_runtime(&root_task, "auto", &mut |_, _, _| {})?;
            }
            if need_download {
                let plan = entry_task.plan(&root_task, &variant_task);
                let total = plan.iter().map(|file| file.size_bytes).sum::<u64>();
                dashboard_task
                    .local_models
                    .update_job(&job_id_task, |entry| {
                        entry.record.phase = "downloading".to_owned();
                        entry.record.detail = format!("Downloading {}", entry_task.display_name);
                        entry.record.total_bytes = (total > 0).then_some(total);
                    });
                runtime
                    .download(
                        &root_task,
                        &plan,
                        &mut |done, total| {
                            dashboard_task
                                .local_models
                                .update_job(&job_id_task, |entry| {
                                    entry.record.done_bytes = done;
                                    if total.is_some() {
                                        entry.record.total_bytes = total;
                                    }
                                });
                        },
                        &AtomicBool::new(false),
                    )
                    .map_err(|error| match error {
                        DownloadError::Paused => "download paused".to_owned(),
                        DownloadError::Failed(error) => error,
                    })?;
            }
            dashboard_task
                .local_models
                .update_job(&job_id_task, |entry| {
                    entry.record.phase = "starting-server".to_owned();
                    entry.record.detail = "Starting the local server".to_owned();
                });
            runtime
                .start_server(&root_task)
                .map_err(server_error_text)?;
            set_runtime_enabled(&root_task, true)?;
            runtime.assign_default(&root_task, &variant_model_id(&variant_task))?;
            runtime.refresh(&root_task);
            Ok(())
        })();
        match result {
            Ok(()) => dashboard_task
                .local_models
                .update_job(&job_id_task, |entry| {
                    entry.record.status = "done".to_owned();
                    entry.record.phase = "done".to_owned();
                    entry.record.detail =
                        format!("{} is ready — new chats use it", entry_task.display_name);
                }),
            Err(error) => dashboard_task
                .local_models
                .update_job(&job_id_task, |entry| {
                    entry.record.status = "error".to_owned();
                    entry.record.error = Some(error);
                }),
        }
    });
    Json(json!({
        "job_id": job_id,
        "model_id": entry.id,
        "display_name": entry.display_name,
        "needs_runtime": need_runtime,
        "needs_download": need_download,
        "download_bytes": download_bytes,
    }))
    .into_response()
}

struct QuickstartGuard(Arc<super::DashboardState>);

impl Drop for QuickstartGuard {
    fn drop(&mut self) {
        self.0
            .local_models
            .quickstart_active
            .store(false, Ordering::SeqCst);
    }
}

/// `POST /api/local-models/server`.
pub(super) async fn server_action(State(state): State<GatewayState>, body: Bytes) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let action = object
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(action.as_str(), "start" | "stop") {
        return json_error(StatusCode::BAD_REQUEST, "action must be 'stop' or 'start'");
    }
    let root = state.profile_root.clone();
    let runtime = state.dashboard.local_models.runtime();
    let action_for_task = action.clone();
    let result = tokio::task::spawn_blocking(move || {
        if action_for_task == "start" {
            runtime.start_server(&root)?;
            set_runtime_enabled(&root, true).map_err(ServerError::Upstream)?;
        } else {
            runtime.stop_server(&root)?;
            set_runtime_enabled(&root, false).map_err(ServerError::Upstream)?;
        }
        Ok::<(), ServerError>(())
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true, "action": action})).into_response(),
        Ok(Err(error)) => server_error_response(error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update local server state",
        ),
    }
}

/// `POST /api/local-models/eject`.
pub(super) async fn eject(State(state): State<GatewayState>, body: Bytes) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(model_id) = object
        .get("model_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
    else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "model_id is required");
    };
    let root = state.profile_root.clone();
    let runtime = state.dashboard.local_models.runtime();
    let result = tokio::task::spawn_blocking(move || runtime.unload_model(&root, &model_id)).await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true})).into_response(),
        Ok(Err(error)) => server_error_response(error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to unload local model",
        ),
    }
}

/// `POST /api/local-models/activate`.
pub(super) async fn activate(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(model_id) = object
        .get("model_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
    else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "model_id is required");
    };
    let resolved = match resolve_profile_query(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    if !staged_model_ids(&resolved.root)
        .iter()
        .any(|staged| staged == &model_id)
    {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("{model_id} is not downloaded"),
        );
    }
    let job_id = state.dashboard.local_models.create_job(
        "model-activate",
        model_id.clone(),
        Some(model_id.clone()),
        "starting-server",
        "Starting the local server",
        now_epoch(),
        None,
    );
    state
        .dashboard
        .local_models
        .spawn_activate_job(job_id.clone(), resolved.root, model_id);
    Json(json!({"job_id": job_id})).into_response()
}

/// `GET /api/local-models/jobs`.
pub(super) async fn list_jobs(State(state): State<GatewayState>) -> Response {
    Json(json!({"jobs": state.dashboard.local_models.jobs()})).into_response()
}

/// `GET /api/local-models/jobs/{job_id}`.
pub(super) async fn get_job(
    State(state): State<GatewayState>,
    AxumPath(job_id): AxumPath<String>,
) -> Response {
    match state.dashboard.local_models.job(&job_id) {
        Some(job) => Json(job).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "job not found"),
    }
}

/// `GET /api/local-models/search`.
pub(super) async fn search_models(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(q) = query.get("q").map(|value| value.trim().to_owned()) else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "q is required");
    };
    if q.is_empty() {
        return Json(json!({"hits": []})).into_response();
    }
    let limit = query
        .get("limit")
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 100);
    let root = state.profile_root.clone();
    let runtime = state.dashboard.local_models.runtime();
    let result = tokio::task::spawn_blocking(move || runtime.search_models(&root, &q, limit)).await;
    match result {
        Ok(Ok(hits)) => Json(json!({"hits": hits})).into_response(),
        Ok(Err(error)) => json_error(
            StatusCode::BAD_GATEWAY,
            format!("Hugging Face search unavailable: {error}"),
        ),
        Err(_) => json_error(
            StatusCode::BAD_GATEWAY,
            "Hugging Face search unavailable: search task failed",
        ),
    }
}

/// `GET /api/local-models/search/files`.
pub(super) async fn search_files(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(repo) = query
        .get("repo")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "repo is required");
    };
    let root = state.profile_root.clone();
    let runtime = state.dashboard.local_models.runtime();
    let repo_for_task = repo.clone();
    let result = tokio::task::spawn_blocking(move || {
        let hardware = runtime.hardware(&root);
        runtime
            .repo_files(&root, &repo_for_task, &hardware)
            .map(|files| json!({"files": files}))
    })
    .await;
    match result {
        Ok(Ok(payload)) => Json(payload).into_response(),
        Ok(Err(error)) => json_error(
            StatusCode::BAD_GATEWAY,
            format!("Could not list {repo}: {error}"),
        ),
        Err(_) => json_error(
            StatusCode::BAD_GATEWAY,
            format!("Could not list {repo}: browse task failed"),
        ),
    }
}

fn safe_repo_path(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && !value.starts_with('/')
        && !value.contains('\\')
        && !value.contains("://")
        && !value.chars().any(|ch| ch.is_control() || ch == '\0')
        && value
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// `POST /api/local-models/download-browsed`.
pub(super) async fn download_browsed(State(state): State<GatewayState>, body: Bytes) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let repo = object
        .get("repo")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let paths: Vec<String> = object
        .get("paths")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|path| path.to_ascii_lowercase().ends_with(".gguf"))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let Some(repo) = repo else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "repo is required");
    };
    if !safe_repo_path(&repo) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid repo");
    }
    if paths.is_empty() {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "no .gguf files given");
    }
    if !paths.iter().all(|path| safe_repo_path(path)) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid GGUF path");
    }
    let first_name = paths[0].rsplit('/').next().unwrap_or(&paths[0]);
    let model_id = model_id_for_stem(
        first_name
            .strip_suffix(".gguf")
            .or_else(|| first_name.strip_suffix(".GGUF"))
            .unwrap_or(first_name),
    );
    if !valid_model_id(&model_id) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid GGUF file name");
    }
    if staged_model_ids(&state.profile_root).contains(&model_id) {
        return Json(json!({
            "job_id": null,
            "already_downloaded": true,
            "model_id": model_id,
        }))
        .into_response();
    }
    let root = state.profile_root.clone();
    let plan: Vec<DownloadFile> = paths
        .iter()
        .map(|path| {
            let name = path.rsplit('/').next().unwrap_or(path);
            DownloadFile {
                url: format!(
                    "https://huggingface.co/{repo}/resolve/main/{}",
                    percent_encode_path_segment(path)
                ),
                destination: models_dir(&root).join(name),
                size_bytes: 0,
            }
        })
        .collect();
    let dashboard = Arc::clone(&state.dashboard);
    let job_id = dashboard.local_models.create_job(
        "model-download",
        format!("{model_id} (from {repo})"),
        Some(model_id.clone()),
        "starting",
        "",
        now_epoch(),
        None,
    );
    dashboard.local_models.spawn_download_job(
        Arc::clone(&dashboard),
        job_id.clone(),
        root,
        plan,
        "downloading".to_owned(),
        format!("Downloading {model_id}"),
        format!("{model_id} ready"),
        true,
    );
    Json(json!({"job_id": job_id, "model_id": model_id})).into_response()
}

/// `POST /api/local-models/sideload`.
pub(super) async fn sideload(State(state): State<GatewayState>, body: Bytes) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(path) = object
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
    else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "path is required");
    };
    let src = PathBuf::from(&path);
    if !src.is_file()
        || !src
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("gguf"))
    {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "Pick a .gguf model file");
    }
    let Some(file_name) = src
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
    else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "Pick a .gguf model file");
    };
    if file_name.len() > 255 || file_name.contains(['/', '\\', '\0']) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "Pick a .gguf model file");
    }
    let root = state.profile_root.clone();
    let dashboard = Arc::clone(&state.dashboard);
    let result = tokio::task::spawn_blocking(move || {
        let dest = models_dir(&root).join(&file_name);
        let model_id = dest
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("")
            .to_owned();
        if dest.exists() {
            return Ok::<(String, bool), String>((model_id, true));
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        if std::fs::hard_link(&src, &dest).is_err() {
            std::fs::copy(&src, &dest).map_err(|error| error.to_string())?;
        }
        dashboard.local_models.runtime().refresh(&root);
        Ok((model_id, false))
    })
    .await;
    match result {
        Ok(Ok((model_id, already_present))) => {
            let mut payload = json!({"ok": true, "model_id": model_id});
            if already_present {
                payload["already_present"] = json!(true);
            }
            Json(payload).into_response()
        }
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not sideload model: {error}"),
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not sideload model",
        ),
    }
}

/// Active `models/` directory listing helper for tests and diagnostics.
#[allow(dead_code)]
pub(super) fn local_models_dir(state: &GatewayState) -> PathBuf {
    models_dir_for(state)
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{delete, get, post};
    axum::Router::new()
        .route("/api/local-models/status", get(status))
        .route("/api/local-models/hardware", get(hardware))
        .route("/api/local-models/catalog", get(catalog))
        .route("/api/local-models/runtime/install", post(runtime_install))
        .route("/api/local-models/download", post(download))
        .route("/api/local-models/download/pause", post(download_pause))
        .route("/api/local-models/download/resume", post(download_resume))
        .route("/api/local-models/models/{model_id}", delete(delete_model))
        .route("/api/local-models/quickstart", post(quickstart))
        .route("/api/local-models/server", post(server_action))
        .route("/api/local-models/eject", post(eject))
        .route("/api/local-models/activate", post(activate))
        .route("/api/local-models/jobs", get(list_jobs))
        .route("/api/local-models/jobs/{job_id}", get(get_job))
        .route("/api/local-models/search", get(search_models))
        .route("/api/local-models/search/files", get(search_files))
        .route("/api/local-models/download-browsed", post(download_browsed))
        .route("/api/local-models/sideload", post(sideload))
}
