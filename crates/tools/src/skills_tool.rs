//! Model-facing `skills_list` and `skill_view` tools plus the system-prompt skills index.
//!
//! Mirrors upstream `tools/skills_tool.py` (progressive disclosure: metadata list, then the
//! SKILL.md body, then linked files) and `agent.prompt_builder.build_skills_system_prompt`.
//! The profile-local catalog comes from `skills_list`; every file open is no-follow and
//! sandboxed to the skill directory. `skill_manage` lives in `skill_manage.rs`.
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use saphyr::{Scalar, Yaml, YamlLoader};
use saphyr_parser::Parser;
use serde_json::{Map, Value, json};

use crate::skill_view_dedup;
use crate::skills_list::{
    MAX_SKILL_BYTES, SkillMetadata, disabled_skill_names, read_profile_skills_with_cwd,
    read_skill_bytes, selected_platform,
};
use crate::skills_preprocessing::{InlineShellRunner, PreprocessConfig};
use crate::skills_readiness::SecretCapture;

pub const LIST_TOOL: &str = "skills_list";
pub const VIEW_TOOL: &str = "skill_view";

const LOOKUP_HINT: &str = "Use a skill name or relative path within the skills directory.";
const SUPPORT_DIRS: [&str; 4] = ["references", "templates", "assets", "scripts"];
const SOURCE_EXTS: [&str; 7] = ["md", "py", "yaml", "yml", "json", "tex", "sh"];
const DEFAULT_INDEX_DESC_LIMIT: usize = 60;
const MAX_INDEX_DESC_LIMIT: usize = 1024;
const MAX_LINKED_FILES: usize = 512;
const MAX_LINKED_DEPTH: usize = 8;

pub fn list_definition() -> Value {
    json!({
        "name": LIST_TOOL,
        "description": "List available skills (name + description). Use skill_view(name) to load full content.",
        "parameters": {
            "type": "object",
            "properties": {
                "category": {"type": "string", "description": "Optional category filter to narrow results"}
            },
            "required": []
        }
    })
}

pub fn view_definition() -> Value {
    json!({
        "name": VIEW_TOOL,
        "description": "Load a skill's SKILL.md, or one of its linked references, templates or scripts. The first call returns SKILL.md plus a 'linked_files' dict; call again with file_path to read one.",
        "parameters": {
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "The skill name (use skills_list to see available skills). For plugin-provided skills, use the qualified form 'plugin:skill'."},
                "file_path": {"type": "string", "description": "OPTIONAL: Path to a linked file within the skill (e.g., 'references/api.md', 'templates/config.yaml', 'scripts/validate.py'). Omit to get the main SKILL.md content."}
            },
            "required": ["name"]
        }
    })
}

/// Ordered JSON rendered like Python's `json.dumps(..., ensure_ascii=False)`.
pub(crate) enum J {
    Null,
    S(String),
    B(bool),
    N(String),
    A(Vec<J>),
    O(Vec<(&'static str, J)>),
    M(Vec<(String, J)>),
}

impl J {
    pub(crate) fn from_value(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(flag) => Self::B(*flag),
            Value::Number(number) => Self::N(number.to_string()),
            Value::String(text) => Self::S(text.clone()),
            Value::Array(items) => Self::A(items.iter().map(Self::from_value).collect()),
            Value::Object(map) => Self::M(
                map.iter()
                    .map(|(key, value)| (key.clone(), Self::from_value(value)))
                    .collect(),
            ),
        }
    }

    pub(crate) fn strings(items: &[String]) -> Self {
        Self::A(items.iter().cloned().map(Self::S).collect())
    }

    fn render(&self, out: &mut String) {
        let quote = |text: &str| serde_json::to_string(text).unwrap_or_default();
        match self {
            Self::Null => out.push_str("null"),
            Self::S(text) => out.push_str(&quote(text)),
            Self::B(flag) => out.push_str(if *flag { "true" } else { "false" }),
            Self::N(number) => out.push_str(number),
            Self::A(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    item.render(out);
                }
                out.push(']');
            }
            Self::O(pairs) => {
                render_pairs(pairs.iter().map(|(key, value)| (*key, value)), out);
            }
            Self::M(pairs) => {
                render_pairs(pairs.iter().map(|(key, value)| (key.as_str(), value)), out);
            }
        }
    }
}

fn render_pairs<'a>(pairs: impl Iterator<Item = (&'a str, &'a J)>, out: &mut String) {
    out.push('{');
    for (index, (key, value)) in pairs.enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        out.push_str(&serde_json::to_string(key).unwrap_or_default());
        out.push_str(": ");
        value.render(out);
    }
    out.push('}');
}

pub(crate) fn render(value: J) -> String {
    let mut out = String::new();
    value.render(&mut out);
    out
}

fn fail(error: impl Into<String>, extra: Vec<(&'static str, J)>) -> String {
    let mut pairs = vec![("success", J::B(false)), ("error", J::S(error.into()))];
    pairs.extend(extra);
    render(J::O(pairs))
}

fn hint(text: &str) -> Vec<(&'static str, J)> {
    vec![("hint", J::S(text.to_owned()))]
}

fn opt(value: Option<&str>) -> J {
    value.map_or(J::Null, |text| J::S(text.to_owned()))
}

/// A read-only skill registered by a hosted plugin (`ctx.register_skill`). `path` points at the
/// plugin's `SKILL.md` and was validated by the plugin host to live inside the plugin directory.
#[derive(Clone, Debug)]
pub struct PluginSkill {
    pub qualified_name: String,
    pub namespace: String,
    pub name: String,
    pub path: PathBuf,
    pub description: String,
    pub frontmatter: Map<String, Value>,
}

impl PluginSkill {
    fn directory(&self) -> Option<&Path> {
        self.path.parent()
    }
}

/// The profile's skills, as offered to the model.
#[derive(Clone)]
pub struct SkillsTool {
    profile: PathBuf,
    plugin_skills: Arc<Vec<PluginSkill>>,
    /// Optional project working directory override (tests / session-scoped surfaces).
    project_cwd: Option<PathBuf>,
    /// Per-task dedup registry key. `None` (background review, unscoped tools) never dedups.
    dedup_task_id: Option<String>,
    /// Optional secret-prompt callback for skill readiness.
    secret_capture: Option<SecretCapture>,
    /// Optional inline-shell runner seam for preprocessing tests / hosts.
    inline_shell_runner: Option<Arc<InlineShellRunner>>,
    /// Catalog cache TTL (`skills._SKILLS_CACHE_TTL_SECONDS` = 30s). Zero disables reuse.
    catalog_cache_ttl: Duration,
}

#[derive(Clone)]
struct Entry {
    meta: SkillMetadata,
    /// What `skill_view` accepts: the declared name, or the exact path when names collide.
    load_name: String,
    frontmatter: Map<String, Value>,
    /// Present for plugin-registered read-only skills; points at the validated skill directory.
    plugin_dir: Option<PathBuf>,
    /// Original validated SKILL.md path for plugin skills (stale-entry checks).
    plugin_path: Option<PathBuf>,
    /// Plugin namespace/bare name for bundle-context banners.
    plugin_namespace: Option<String>,
    plugin_bare_name: Option<String>,
}

const CATALOG_SIGNATURE_MAX_DEPTH: usize = 6;
const CATALOG_EXCLUDED_DIRS: [&str; 13] = [
    ".git",
    ".github",
    ".hub",
    ".archive",
    ".curator_backups",
    ".locks",
    ".venv",
    "venv",
    "node_modules",
    "site-packages",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
];
const CATALOG_SUPPORT_DIRS: [&str; 4] = ["references", "templates", "assets", "scripts"];

struct CatalogCacheEntry {
    signature: Vec<String>,
    fetched_at: Instant,
    entries: Vec<Entry>,
}

type CatalogCache = Mutex<HashMap<(String, String, String), CatalogCacheEntry>>;

fn catalog_cache() -> &'static CatalogCache {
    static CACHE: OnceLock<CatalogCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Drop every cached per-session skill catalog so an explicit reload re-scans immediately.
pub fn clear_skills_cache() {
    let cache = catalog_cache();
    cache
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();
}

fn push_catalog_tree_signature(root: &Path, depth: usize, out: &mut Vec<String>) {
    let metadata = match std::fs::symlink_metadata(root) {
        Ok(metadata) if metadata.is_dir() && !metadata.is_symlink() => metadata,
        Ok(metadata) if metadata.is_symlink() => {
            out.push(format!("{}:symlink", root.display()));
            return;
        }
        _ => {
            out.push(format!("{}:missing", root.display()));
            return;
        }
    };
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let Ok(entries) = std::fs::read_dir(root) else {
        out.push(format!("{}:unreadable", root.display()));
        return;
    };
    let mut dirs: Vec<String> = Vec::new();
    let mut has_skill_md = false;
    let mut skill_md_signature = String::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "SKILL.md" {
            if let Ok(file_meta) = std::fs::symlink_metadata(entry.path())
                && file_meta.is_file()
                && !file_meta.is_symlink()
            {
                has_skill_md = true;
                let file_mtime = file_meta
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|duration| duration.as_nanos())
                    .unwrap_or(0);
                skill_md_signature = format!("{file_mtime}:{}", file_meta.len());
            }
            continue;
        }
        if let Ok(file_type) = entry.file_type()
            && file_type.is_dir()
            && !file_type.is_symlink()
        {
            dirs.push(name);
        }
    }
    dirs.sort();
    out.push(format!(
        "{}|{mtime}|{skill_md_signature}|{dirs:?}",
        root.display()
    ));
    if depth == 0 {
        return;
    }
    for name in dirs {
        if CATALOG_EXCLUDED_DIRS.contains(&name.as_str())
            || (has_skill_md && CATALOG_SUPPORT_DIRS.contains(&name.as_str()))
        {
            continue;
        }
        push_catalog_tree_signature(&root.join(&name), depth - 1, out);
    }
}

fn catalog_signature(
    roots: &[hermes_config::skills::SkillRoot],
    disabled: &std::collections::HashSet<String>,
    platform: Option<&str>,
) -> Vec<String> {
    let mut signature = Vec::new();
    for root in roots {
        signature.push(format!("{}:{}", root.kind.label(), root.path.display()));
        push_catalog_tree_signature(&root.path, CATALOG_SIGNATURE_MAX_DEPTH, &mut signature);
    }
    let mut disabled: Vec<&str> = disabled.iter().map(String::as_str).collect();
    disabled.sort_unstable();
    signature.push(format!("disabled={disabled:?}"));
    signature.push(format!("platform={}", platform.unwrap_or("")));
    signature
}

impl Entry {
    fn plugin_skill_path(&self) -> PathBuf {
        self.plugin_path
            .clone()
            .or_else(|| self.plugin_dir.as_ref().map(|dir| dir.join("SKILL.md")))
            .unwrap_or_default()
    }

    fn path_is_valid(&self) -> bool {
        self.plugin_skill_path().is_file()
    }
}

impl SkillsTool {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
            plugin_skills: Arc::new(Vec::new()),
            project_cwd: None,
            dedup_task_id: None,
            secret_capture: None,
            inline_shell_runner: None,
            catalog_cache_ttl: Duration::from_secs(30),
        }
    }

    /// Override the working directory used for trusted project-local skill discovery.
    #[must_use]
    pub fn with_project_cwd(mut self, cwd: Option<PathBuf>) -> Self {
        self.project_cwd = cwd;
        self
    }

    /// Scope `skill_view` repeat-view dedup to a task/session id (upstream `task_id`).
    #[must_use]
    pub fn with_task_id(mut self, task_id: Option<String>) -> Self {
        self.dedup_task_id = task_id;
        self
    }

    /// Attach a secret-prompt callback used by `skill_view` readiness for missing env vars.
    #[must_use]
    pub fn with_secret_capture(mut self, capture: SecretCapture) -> Self {
        self.secret_capture = Some(capture);
        self
    }

    /// Inject the inline-shell runner used by SKILL.md preprocessing (tests / hosts).
    #[must_use]
    pub fn with_inline_shell_runner(mut self, runner: Arc<InlineShellRunner>) -> Self {
        self.inline_shell_runner = Some(runner);
        self
    }

    /// Override the per-session catalog cache TTL (`Duration::ZERO` re-scans every call).
    #[must_use]
    pub fn with_catalog_cache_ttl(mut self, ttl: Duration) -> Self {
        self.catalog_cache_ttl = ttl;
        self
    }

    pub(crate) fn project_cwd(&self) -> Option<&Path> {
        self.project_cwd.as_deref()
    }

    /// Attach read-only skills registered by the plugin host.
    pub fn with_plugin_skills(mut self, skills: Vec<PluginSkill>) -> Self {
        let mut combined = self.plugin_skills.as_ref().clone();
        for skill in skills {
            if !combined
                .iter()
                .any(|existing| existing.qualified_name == skill.qualified_name)
            {
                combined.push(skill);
            }
        }
        self.plugin_skills = Arc::new(combined);
        self
    }

    /// Read-only plugin skills attached to this tool, for delegation/prompt rebuilds.
    pub fn plugin_skills(&self) -> &[PluginSkill] {
        &self.plugin_skills
    }

    pub(crate) fn config(&self) -> Value {
        crate::profile_config::read_config(&self.profile)
            .ok()
            .and_then(|source| yaml_to_json(&source))
            .unwrap_or(Value::Null)
    }

    fn disabled(&self) -> std::collections::HashSet<String> {
        let source = crate::profile_config::read_config(&self.profile).unwrap_or_default();
        disabled_skill_names(&source, selected_platform().as_deref())
    }

    /// Every skill under the profile, disabled and incompatible ones included. Disk scans are
    /// cached per session identity + directory-tree signature for the configured TTL.
    fn catalog(&self) -> Result<Vec<Entry>, String> {
        let mut entries = self.catalog_disk()?;
        for skill in self.plugin_skills.iter() {
            let Some(directory) = skill.directory() else {
                continue;
            };
            entries.push(Entry {
                meta: SkillMetadata {
                    enabled: true,
                    name: skill.qualified_name.clone(),
                    description: skill.description.clone(),
                    category: Some("plugin".to_owned()),
                    path: format!("{}/{}", skill.namespace, skill.name),
                    root: self.profile.join("skills"),
                    declared_name: None,
                },
                load_name: skill.qualified_name.clone(),
                frontmatter: skill.frontmatter.clone(),
                plugin_dir: Some(directory.to_path_buf()),
                plugin_path: Some(skill.path.clone()),
                plugin_namespace: Some(skill.namespace.clone()),
                plugin_bare_name: Some(skill.name.clone()),
            });
        }
        let names: Vec<String> = entries.iter().map(|e| e.meta.name.clone()).collect();
        for entry in &mut entries {
            if names
                .iter()
                .filter(|name| **name == entry.meta.name)
                .count()
                > 1
            {
                entry.load_name.clone_from(&entry.meta.path);
            }
        }
        Ok(entries)
    }

    fn catalog_disk(&self) -> Result<Vec<Entry>, String> {
        let config = self.config();
        let disabled = self.disabled();
        let platform = selected_platform();
        let roots = hermes_config::skills::skill_roots_for(
            &self.profile,
            &config,
            self.project_cwd.as_deref(),
        );
        let signature = catalog_signature(&roots, &disabled, platform.as_deref());
        let key = (
            self.profile.display().to_string(),
            self.project_cwd
                .as_deref()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            self.dedup_task_id.clone().unwrap_or_default(),
        );
        let now = Instant::now();
        if !self.catalog_cache_ttl.is_zero() {
            let cache = catalog_cache();
            let guard = cache.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(entry) = guard.get(&key)
                && entry.signature == signature
                && now.duration_since(entry.fetched_at) < self.catalog_cache_ttl
            {
                return Ok(entry.entries.clone());
            }
        }
        let skills = read_profile_skills_with_cwd(
            &self.profile,
            "all",
            false,
            &disabled,
            self.project_cwd.as_deref(),
        )
        .map_err(|error| format!("{error:#}"))?;
        let entries: Vec<Entry> = skills
            .into_iter()
            .map(|meta| {
                let frontmatter = self
                    .read_skill_text(&meta.root, &meta.path)
                    .map(|text| split_frontmatter(&text).0)
                    .unwrap_or_default();
                Entry {
                    load_name: meta.name.clone(),
                    meta,
                    frontmatter,
                    plugin_dir: None,
                    plugin_path: None,
                    plugin_namespace: None,
                    plugin_bare_name: None,
                }
            })
            .collect();
        if !self.catalog_cache_ttl.is_zero() {
            let cache = catalog_cache();
            let mut guard = cache.lock().unwrap_or_else(|error| error.into_inner());
            if guard.len() > 512 {
                guard.clear();
            }
            guard.insert(
                key,
                CatalogCacheEntry {
                    signature,
                    fetched_at: now,
                    entries: entries.clone(),
                },
            );
        }
        Ok(entries)
    }

    fn open_skill_dir_at(&self, root: &Path, relative: &str) -> std::io::Result<Dir> {
        let mut directory = if root == self.profile.join("skills") {
            let profile = Dir::open_ambient_dir(&self.profile, ambient_authority())?;
            profile.open_dir_nofollow(OsStr::new("skills"))?
        } else {
            Dir::open_ambient_dir(root, ambient_authority())?
        };
        for component in Path::new(relative).components() {
            let Component::Normal(name) = component else {
                return Err(std::io::Error::other("invalid skill path"));
            };
            directory = directory.open_dir_nofollow(name)?;
        }
        Ok(directory)
    }

    fn read_skill_text(&self, root: &Path, relative: &str) -> Result<String, String> {
        let directory = self
            .open_skill_dir_at(root, relative)
            .map_err(|error| error.to_string())?;
        let bytes = read_skill_bytes(&directory).map_err(|error| format!("{error:#}"))?;
        Ok(String::from_utf8_lossy(&bytes)
            .trim_start_matches('\u{feff}')
            .to_owned())
    }

    fn open_plugin_skill_dir(&self, directory: &Path) -> std::io::Result<Dir> {
        Dir::open_ambient_dir(directory, ambient_authority())
    }

    fn read_plugin_skill_text(&self, directory: &Path) -> Result<String, String> {
        let directory = self
            .open_plugin_skill_dir(directory)
            .map_err(|error| error.to_string())?;
        let bytes = read_skill_bytes(&directory).map_err(|error| format!("{error:#}"))?;
        Ok(String::from_utf8_lossy(&bytes)
            .trim_start_matches('\u{feff}')
            .to_owned())
    }

    /// A resolved skill location: the root it lives under plus its relative path in that root.
    pub(crate) fn find_location(&self, name: &str) -> Option<crate::skill_manage::SkillLocation> {
        let entries = self.catalog().ok()?;
        let make = |entry: &Entry| crate::skill_manage::SkillLocation {
            root: entry.meta.root.clone(),
            rel: entry.meta.path.clone(),
            dir_name: dir_name(&entry.meta.path),
        };
        if let Some(entry) = entries
            .iter()
            .find(|e| dir_name(&e.meta.path) == name || e.meta.path == name)
        {
            return Some(make(entry));
        }
        let mut named = entries.iter().filter(|e| {
            e.frontmatter
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.chars().take(64).collect::<String>() == name)
        });
        let first = named.next()?;
        named.next().is_none().then(|| make(first))
    }

    /// Upstream `_find_skill`: a directory name, then a path under the skills root, then a
    /// frontmatter name held by exactly one skill. Returns the skill's relative path.
    pub(crate) fn find(&self, name: &str) -> Option<String> {
        self.find_location(name).map(|location| location.rel)
    }

    /// `skills_list(category=None)`: name, description and category only.
    pub fn list(&self, arguments: &Value) -> String {
        let category = arguments
            .get("category")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty());
        let entries = match self.catalog() {
            Ok(entries) => entries,
            Err(error) => return fail(error, Vec::new()),
        };
        let disabled = self.disabled();
        let mut visible: Vec<&Entry> = entries
            .iter()
            .filter(|e| is_enabled(e, &disabled) && platform_ok(&e.frontmatter))
            .collect();
        if visible.is_empty() {
            return render(J::O(vec![
                ("success", J::B(true)),
                ("skills", J::A(Vec::new())),
                ("categories", J::A(Vec::new())),
                (
                    "message",
                    J::S("No skills found in skills/ directory.".to_owned()),
                ),
            ]));
        }
        if let Some(category) = category {
            visible.retain(|e| e.meta.category.as_deref() == Some(category));
        }
        visible.sort_by(|a, b| {
            let key = |e: &Entry| {
                (
                    e.meta.category.clone().unwrap_or_default(),
                    e.load_name.clone(),
                )
            };
            key(a).cmp(&key(b))
        });
        let categories: BTreeSet<&str> = visible
            .iter()
            .filter_map(|e| e.meta.category.as_deref())
            .filter(|c| !c.is_empty())
            .collect();
        let skills = visible
            .iter()
            .map(|e| {
                J::O(vec![
                    ("name", J::S(e.load_name.clone())),
                    ("description", J::S(e.meta.description.clone())),
                    ("category", opt(e.meta.category.as_deref())),
                ])
            })
            .collect();
        render(J::O(vec![
            ("success", J::B(true)),
            ("skills", J::A(skills)),
            (
                "categories",
                J::A(categories.iter().map(|c| J::S((*c).to_owned())).collect()),
            ),
            ("count", J::N(visible.len().to_string())),
            (
                "hint",
                J::S("Use skill_view(name) to see full content, tags, and linked files".to_owned()),
            ),
        ]))
    }

    /// `skill_view(name, file_path=None)`, with per-task repeat-view dedup when scoped to a task.
    pub fn view(&self, arguments: &Value) -> String {
        let result = self.view_uncached(arguments);
        let Some(task_id) = self.dedup_task_id.as_deref() else {
            return result;
        };
        let Ok(payload) = serde_json::from_str::<Value>(&result) else {
            return result;
        };
        if payload.get("success").and_then(Value::as_bool) != Some(true) {
            return result;
        }
        let name = arguments
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let file_path = arguments
            .get("file_path")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty());
        skill_view_dedup::dedup_skill_view(Some(task_id), name, file_path, &payload, &result)
            .unwrap_or(result)
    }

    fn view_uncached(&self, arguments: &Value) -> String {
        let Some(raw_name) = arguments.get("name").and_then(Value::as_str) else {
            return fail("Missing required parameter 'name'.", Vec::new());
        };
        // Models sometimes write the skills-index "plugin" heading as a prefix
        // (`plugin:namespace:skill`); strip it so the qualified lookup matches.
        let normalized_name = raw_name
            .strip_prefix("plugin:")
            .filter(|rest| rest.contains(':'))
            .unwrap_or(raw_name);
        let name = normalized_name;
        let file_path = arguments
            .get("file_path")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty());
        if let Some((namespace, _)) = name.split_once(':') {
            let valid_namespace = !namespace.is_empty()
                && namespace.len() <= 64
                && namespace
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'));
            if !valid_namespace {
                return fail(
                    format!(
                        "Invalid namespace '{namespace}' in '{name}'. Namespaces must match [a-zA-Z0-9_-]+."
                    ),
                    Vec::new(),
                );
            }
        }
        if let Some(error) = lookup_path_error(name) {
            return fail(error, hint(LOOKUP_HINT));
        }
        // Without plugins, `plugin:skill` falls through to the `plugin/skill` path form.
        let fallthrough = name
            .split_once(':')
            .map(|(namespace, bare)| format!("{namespace}/{bare}"));
        if let Some(error) = fallthrough.as_deref().and_then(lookup_path_error) {
            return fail(error, hint(LOOKUP_HINT));
        }
        let entries = match self.catalog() {
            Ok(entries) => entries,
            Err(error) => return fail(error, Vec::new()),
        };
        let disabled = self.disabled();
        let skills_dir = self.profile.join("skills");
        let entry = match locate(
            &entries,
            name,
            fallthrough.as_deref(),
            &skills_dir,
            &disabled,
        ) {
            Ok(entry) => entry,
            Err(response) => {
                if let Some((namespace, bare)) = name.split_once(':') {
                    let siblings: Vec<String> = self
                        .plugin_skills
                        .iter()
                        .filter(|skill| skill.namespace == namespace)
                        .map(|skill| skill.qualified_name.clone())
                        .collect();
                    if !siblings.is_empty()
                        && !self
                            .plugin_skills
                            .iter()
                            .any(|skill| skill.qualified_name == name)
                    {
                        return fail(
                            format!("Skill '{bare}' not found in plugin '{namespace}'."),
                            vec![
                                ("available_skills", J::strings(&siblings)),
                                (
                                    "hint",
                                    J::S(format!(
                                        "The '{namespace}' plugin provides {} skill(s).",
                                        siblings.len()
                                    )),
                                ),
                            ],
                        );
                    }
                }
                return response;
            }
        };
        if entry.plugin_dir.is_some() && !entry.path_is_valid() {
            return fail(
                format!(
                    "Skill '{}' file no longer exists at {}. The registry entry has been cleaned up — try again after the plugin is reloaded.",
                    entry.load_name,
                    entry.plugin_skill_path().display()
                ),
                Vec::new(),
            );
        }
        let content = match &entry.plugin_dir {
            Some(directory) => match self.read_plugin_skill_text(directory) {
                Ok(content) => content,
                Err(error) => {
                    return fail(
                        format!("Failed to read skill '{name}': {error}"),
                        Vec::new(),
                    );
                }
            },
            None => match self.read_skill_text(&entry.meta.root, &entry.meta.path) {
                Ok(content) => content,
                Err(error) => {
                    return fail(
                        format!("Failed to read skill '{name}': {error}"),
                        Vec::new(),
                    );
                }
            },
        };
        let (frontmatter, _) = split_frontmatter(&content);
        if !platform_ok(&frontmatter) {
            return fail(
                format!("Skill '{name}' is not supported on this platform."),
                vec![("readiness_status", J::S("unsupported".to_owned()))],
            );
        }
        let resolved = if entry.plugin_dir.is_some() {
            entry.load_name.clone()
        } else {
            frontmatter
                .get("name")
                .map_or_else(|| dir_name(&entry.meta.path), value_text)
        };
        if disabled.contains(&resolved) || disabled.contains(&entry.meta.path) {
            return fail(
                format!(
                    "Skill '{resolved}' is disabled. Enable it with `hermes skills` or inspect the files directly on disk."
                ),
                Vec::new(),
            );
        }
        let directory_result = match &entry.plugin_dir {
            Some(path) => self.open_plugin_skill_dir(path),
            None => self.open_skill_dir_at(&entry.meta.root, &entry.meta.path),
        };
        let Ok(directory) = directory_result else {
            return fail(format!("Failed to read skill '{name}'."), Vec::new());
        };
        if let Some(file_path) = file_path {
            return serve_file(&directory, file_path, name);
        }
        let metadata = frontmatter.get("metadata");
        let hermes_meta = metadata
            .and_then(|m| m.get("hermes"))
            .filter(|h| h.is_object());
        let tag_list = |key: &str| {
            let raw = hermes_meta
                .and_then(|h| h.get(key))
                .filter(|v| truthy(v))
                .or_else(|| frontmatter.get(key));
            parse_tags(raw)
        };
        let linked = linked_files(&directory);
        let usage_hint = (!linked.is_empty()).then(|| {
            "To view linked files, call skill_view(name, file_path) where file_path is e.g. 'references/api.md' or 'assets/config.yaml'".to_owned()
        });
        let linked_json = if linked.is_empty() {
            J::Null
        } else {
            J::M(
                linked
                    .into_iter()
                    .map(|(group, files)| (group.to_owned(), J::strings(&files)))
                    .collect(),
            )
        };
        let local_root = self.profile.join("skills");
        let is_local = entry.plugin_dir.is_none() && entry.meta.root == local_root;
        let skill_dir_path = match &entry.plugin_dir {
            Some(directory) => directory.clone(),
            None if is_local => skills_dir.join(&entry.meta.path),
            None => entry.meta.root.join(&entry.meta.path),
        };
        let display_skill_name = match frontmatter.get("name") {
            Some(value) => value_text(value),
            None => dir_name(&entry.meta.path),
        };
        let readiness = crate::skills_readiness::resolve_readiness(
            &self.profile,
            &display_skill_name,
            &frontmatter,
            self.secret_capture.as_ref(),
        );
        let preprocess_config = PreprocessConfig::from_value(&self.config());
        let rendered_content = crate::skills_preprocessing::preprocess_skill_content(
            &content,
            &self.profile,
            Some(&skill_dir_path),
            self.dedup_task_id.as_deref(),
            &preprocess_config,
            self.inline_shell_runner.clone(),
        );
        let plugin_banner = match (&entry.plugin_namespace, &entry.plugin_bare_name) {
            (Some(namespace), Some(bare)) => {
                let mut siblings: Vec<String> = self
                    .plugin_skills
                    .iter()
                    .filter(|skill| &skill.namespace == namespace && &skill.name != bare)
                    .map(|skill| skill.name.clone())
                    .collect();
                siblings.sort();
                let mut banner =
                    format!("[Bundle context: This skill is part of the '{namespace}' plugin.");
                if !siblings.is_empty() {
                    banner.push_str(&format!(
                        "\nSibling skills: {}.\nUse qualified form to invoke siblings (e.g. {namespace}:{}).",
                        siblings.join(", "),
                        siblings[0]
                    ));
                }
                banner.push_str("]\n\n");
                banner
            }
            _ => String::new(),
        };
        let rendered_content = format!("{plugin_banner}{rendered_content}");
        let mut result = vec![
            ("success", J::B(true)),
            ("name", J::S(resolved.clone())),
            (
                "description",
                J::S(
                    frontmatter
                        .get("description")
                        .map(value_text)
                        .unwrap_or_default(),
                ),
            ),
            ("tags", J::strings(&tag_list("tags"))),
            ("related_skills", J::strings(&tag_list("related_skills"))),
            ("content", J::S(rendered_content)),
            (
                "path",
                J::S(match &entry.plugin_dir {
                    Some(directory) => directory.join("SKILL.md").display().to_string(),
                    None if is_local => format!("{}/SKILL.md", entry.meta.path),
                    None => entry
                        .meta
                        .root
                        .join(&entry.meta.path)
                        .join("SKILL.md")
                        .display()
                        .to_string(),
                }),
            ),
            ("skill_dir", J::S(skill_dir_path.display().to_string())),
            ("linked_files", linked_json),
            ("usage_hint", opt(usage_hint.as_deref())),
        ];
        result.extend(readiness.pairs());
        if let Some(compat) = frontmatter.get("compatibility").filter(|v| truthy(v)) {
            result.push(("compatibility", J::from_value(compat)));
        }
        if let Some(metadata) = metadata.filter(|m| m.is_object()) {
            result.push(("metadata", J::from_value(metadata)));
        }
        crate::skill_usage::bump_view(&self.profile, &resolved);
        crate::skill_usage::bump_use_with_context(
            &self.profile,
            &resolved,
            self.dedup_task_id.as_deref(),
            None,
        );
        render(J::O(result))
    }

    /// `build_skills_system_prompt`: the compact `## Skills` index, or `None` when empty.
    /// `tools` are the tool names this session offers, for conditional activation.
    pub fn index_prompt(&self, tools: &[&str], oneshot: bool) -> Option<String> {
        let entries = self.catalog().ok()?;
        let disabled = self.disabled();
        let limit = self.index_desc_limit();
        let toolsets: BTreeSet<&str> = tools.iter().filter_map(|t| toolset_of(t)).collect();
        let mut by_category: std::collections::BTreeMap<String, Vec<(String, String)>> =
            std::collections::BTreeMap::new();
        for entry in &entries {
            if !is_enabled(entry, &disabled)
                || !platform_ok(&entry.frontmatter)
                || !conditions_allow(&entry.frontmatter, tools, &toolsets)
            {
                continue;
            }
            let description = entry
                .frontmatter
                .get("description")
                .filter(|v| truthy(v))
                .map(|v| value_text(v).trim().trim_matches(['\'', '"']).to_owned())
                .map(|text| clip_description(&text, limit))
                .unwrap_or_default();
            let category = if entry.plugin_dir.is_some() {
                "plugins".to_owned()
            } else {
                index_category(&entry.meta.path)
            };
            by_category
                .entry(category)
                .or_default()
                .push((entry.load_name.clone(), description));
        }
        if by_category.is_empty() {
            return None;
        }
        let basic = if tools.contains(&"web_search") {
            "web_search or terminal"
        } else {
            "terminal"
        };
        let mut lines = Vec::new();
        for (category, mut rows) in by_category {
            rows.sort_by(|a, b| a.0.cmp(&b.0));
            rows.dedup_by(|later, first| later.0 == first.0);
            let indent = if rows.len() == 1 { "  " } else { "    " };
            if rows.len() > 1 {
                lines.push(format!("  {category}:"));
            }
            for (name, description) in rows {
                lines.push(if description.is_empty() {
                    format!("{indent}- {name}")
                } else {
                    format!("{indent}- {name}: {description}")
                });
            }
        }
        let listing = lines.join("\n");
        if oneshot {
            return Some(format!(
                "## Skills\nScan the skills below and load one with skill_view(name) only when it carries domain knowledge you lack for THIS task (an API, a tool's commands, a project's conventions). Do not load general process skills (testing, debugging, review methodology) for work you already know how to do.\n\n<available_skills>\n{listing}\n</available_skills>"
            ));
        }
        Some(format!(
            "## Skills\nBefore replying, scan the skills below. If a skill matches or is even partially relevant to your task, you MUST load it with skill_view(name) and follow its instructions. Err on the side of loading — it is always better to have context you don't need than to miss critical steps, pitfalls, or established workflows. Skills contain specialized knowledge — API endpoints, tool-specific commands, and proven workflows that outperform general-purpose approaches. Load the skill even if you think you could handle the task with basic tools like {basic}. Skills also encode the user's preferred approach, conventions, and quality standards for tasks like code review, planning, and testing — load them even for tasks you already know how to do, because the skill defines how it should be done here.\nIf a skill has issues, fix it with skill_manage(action='patch').\nAfter difficult/iterative tasks, offer to save as a skill. If a skill you loaded was missing steps, had wrong commands, or needed pitfalls you discovered, update it before finishing.\n\n<available_skills>\n{listing}\n</available_skills>\n\nOnly proceed without loading a skill if genuinely none are relevant to the task."
        ))
    }

    /// `skills.index_desc_limit`, clamped to 60..=1024; 60 when unset or not an integer.
    pub(crate) fn index_desc_limit(&self) -> usize {
        let config = self.config();
        let raw = config.get("skills").and_then(|s| s.get("index_desc_limit"));
        let parsed = match raw {
            Some(Value::Number(number)) => number.as_i64(),
            Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
            _ => None,
        };
        parsed.map_or(DEFAULT_INDEX_DESC_LIMIT, |value| {
            usize::try_from(value)
                .unwrap_or(0)
                .clamp(DEFAULT_INDEX_DESC_LIMIT, MAX_INDEX_DESC_LIMIT)
        })
    }
}

fn is_enabled(entry: &Entry, disabled: &std::collections::HashSet<String>) -> bool {
    entry.meta.enabled && !disabled.contains(&entry.meta.name)
}

fn dir_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_owned()
}

/// Category the index groups a skill under (`_build_snapshot_entry`).
fn index_category(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.len() {
        0 | 1 => parts.first().map_or("general", |p| p).to_owned(),
        2 => parts[0].to_owned(),
        n => parts[..n - 1].join("/"),
    }
}

fn lookup_path_error(name: &str) -> Option<&'static str> {
    let candidate = name.trim();
    let windows_drive = candidate.as_bytes().get(1) == Some(&b':')
        && candidate
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic);
    if candidate.starts_with('/') || candidate.starts_with('\\') || windows_drive {
        return Some("Skill name must be a relative path within the skills directory.");
    }
    if candidate.split(['/', '\\']).any(|part| part == "..") {
        return Some("Skill name cannot contain '..' path traversal components.");
    }
    None
}

fn locate<'a>(
    entries: &'a [Entry],
    name: &str,
    fallthrough: Option<&str>,
    _skills_dir: &Path,
    disabled: &std::collections::HashSet<String>,
) -> Result<&'a Entry, String> {
    let matches_candidate = |e: &Entry, candidate: &str| {
        e.meta.path == candidate
            || e.load_name == candidate
            || e.meta.name == candidate
            || e.meta.declared_name.as_deref() == Some(candidate)
            || dir_name(&e.meta.path) == candidate
            || e.meta.path.replace(':', "/") == candidate
    };
    let matches: Vec<&Entry> = entries
        .iter()
        .filter(|e| {
            matches_candidate(e, name) || fallthrough.is_some_and(|f| matches_candidate(e, f))
        })
        .collect();
    if matches.len() > 1 {
        // An exact relative path or load name disambiguates same-tier duplicates.
        let exact: Vec<&Entry> = matches
            .iter()
            .copied()
            .filter(|e| {
                e.meta.path == name
                    || e.load_name == name
                    || fallthrough.is_some_and(|f| e.meta.path == f || e.load_name == f)
            })
            .collect();
        if exact.len() == 1 {
            return Ok(exact[0]);
        }
    }
    match matches.as_slice() {
        [one] => Ok(one),
        [] => {
            let mut available: Vec<&Entry> = entries
                .iter()
                .filter(|e| is_enabled(e, disabled) && platform_ok(&e.frontmatter))
                .collect();
            available.sort_by(|a, b| {
                (a.meta.category.clone().unwrap_or_default(), &a.load_name)
                    .cmp(&(b.meta.category.clone().unwrap_or_default(), &b.load_name))
            });
            let names: Vec<String> = available
                .iter()
                .take(20)
                .map(|e| e.load_name.clone())
                .collect();
            Err(fail(
                format!("Skill '{name}' not found."),
                vec![
                    ("available_skills", J::strings(&names)),
                    (
                        "hint",
                        J::S("Use skills_list to see all available skills".to_owned()),
                    ),
                ],
            ))
        }
        many => {
            let paths: Vec<String> = many
                .iter()
                .map(|e| {
                    e.meta
                        .root
                        .join(&e.meta.path)
                        .join("SKILL.md")
                        .display()
                        .to_string()
                })
                .collect();
            let mut load_names: Vec<String> = many
                .iter()
                .map(|e| e.meta.path.clone())
                .filter(|p| p != name)
                .collect();
            load_names.sort();
            load_names.dedup();
            let choose = if load_names.is_empty() {
                String::new()
            } else {
                format!("use one of {}. ", load_names.join(", "))
            };
            Err(fail(
                format!(
                    "Ambiguous skill name '{name}': {choose}{} different skills share this name in the same skills directory tier; refusing to guess.",
                    many.len()
                ),
                vec![
                    ("matches", J::strings(&paths)),
                    ("load_names", J::strings(&load_names)),
                    (
                        "hint",
                        J::S("Pass the exact relative path instead of the bare name, or rename one of the colliding skills so each name is unique.".to_owned()),
                    ),
                ],
            ))
        }
    }
}

/// A profile skill file read by the background review fork's `read_file` path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewSkillFile {
    /// Skill directory name (`base_name` form used by `skill_manage`'s read-before-write key).
    pub skill: String,
    /// Path relative to the skill directory (`SKILL.md`, `references/topic.md`, ...).
    pub file_path: String,
    pub bytes: Vec<u8>,
}

impl SkillsTool {
    /// Canonical `(skill directory, skill name)` pairs for every cataloged skill.
    fn review_skill_dirs(&self) -> Result<Vec<(PathBuf, String)>, String> {
        let mut dirs = Vec::new();
        for entry in self.catalog()? {
            let dir = match &entry.plugin_dir {
                Some(directory) => directory.clone(),
                None => entry.meta.root.join(&entry.meta.path),
            };
            let Ok(canonical) = std::fs::canonicalize(&dir) else {
                continue;
            };
            if !canonical.is_dir() {
                continue;
            }
            let skill = dir
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
                .unwrap_or_else(|| dir_name(&entry.meta.path));
            if !dirs.iter().any(|(existing, _)| existing == &canonical) {
                dirs.push((canonical, skill));
            }
        }
        dirs.sort_by_key(|(path, _)| std::cmp::Reverse(path.as_os_str().len()));
        Ok(dirs)
    }

    fn review_skill_target(
        dirs: &[(PathBuf, String)],
        candidate: &Path,
    ) -> Option<(PathBuf, String, String)> {
        let canonical = std::fs::canonicalize(candidate).ok()?;
        if !canonical.is_file() {
            return None;
        }
        for (dir, skill) in dirs {
            let Ok(relative) = canonical.strip_prefix(dir) else {
                continue;
            };
            let parts: Vec<String> = relative
                .components()
                .filter_map(|component| match component {
                    Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect();
            if parts.is_empty() {
                continue;
            }
            return Some((dir.clone(), skill.clone(), parts.join("/")));
        }
        None
    }

    /// Map an existing workspace path to `(skill dir name, skill-relative file path)` when it
    /// points at a profile/configured/external/project skill file.
    pub fn skill_file_target(&self, path: &Path) -> Option<(String, String)> {
        let dirs = self.review_skill_dirs().ok()?;
        Self::review_skill_target(&dirs, path).map(|(_, skill, file_path)| (skill, file_path))
    }

    /// Read a skill file named by an absolute path or a path relative to the profile root or a
    /// configured skill root. Returns `Ok(None)` when the path is not a skill file; symlinks and
    /// traversal are refused, matching `read_file`/`skill_view` safety rules.
    pub fn read_review_skill_file(
        &self,
        raw_path: &str,
    ) -> Result<Option<ReviewSkillFile>, String> {
        let raw_path = raw_path.trim();
        if raw_path.is_empty()
            || raw_path.contains('\0')
            || Path::new(raw_path)
                .components()
                .any(|component| matches!(component, Component::ParentDir))
        {
            return Ok(None);
        }
        let raw = Path::new(raw_path);
        let mut candidates = Vec::new();
        if raw.is_absolute() {
            candidates.push(raw.to_path_buf());
        } else {
            candidates.push(self.profile.join(raw));
            let config = self.config();
            for root in hermes_config::skills::skill_roots_for(
                &self.profile,
                &config,
                self.project_cwd.as_deref(),
            ) {
                candidates.push(root.path.join(raw));
            }
            for skill in self.plugin_skills.iter() {
                if let Some(directory) = skill.directory() {
                    candidates.push(directory.join(raw));
                }
            }
        }
        let dirs = self.review_skill_dirs()?;
        for candidate in candidates {
            let Some((skill_dir, skill, file_path)) = Self::review_skill_target(&dirs, &candidate)
            else {
                continue;
            };
            let bytes = read_skill_file_no_follow(&skill_dir, &file_path)?;
            return Ok(Some(ReviewSkillFile {
                skill,
                file_path,
                bytes,
            }));
        }
        Ok(None)
    }
}

/// Read one file inside a skill directory without following symlinks, bounded to the
/// read_file byte limit.
fn read_skill_file_no_follow(directory: &Path, file_path: &str) -> Result<Vec<u8>, String> {
    let parts: Vec<&OsStr> = Path::new(file_path)
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect();
    let Some((last, parents)) = parts.split_last() else {
        return Err(format!("invalid skill file path '{file_path}'"));
    };
    let mut current = Dir::open_ambient_dir(directory, ambient_authority())
        .map_err(|error| format!("open skill directory: {error}"))?;
    for part in parents {
        let meta = current
            .symlink_metadata(part)
            .map_err(|error| format!("inspect skill file path: {error}"))?;
        if meta.is_symlink() {
            return Err(
                "Path escapes allowed directory: symbolic links are not followed".to_owned(),
            );
        }
        if !meta.is_dir() {
            return Err(format!("skill file '{file_path}' not found"));
        }
        current = current
            .open_dir_nofollow(part)
            .map_err(|error| format!("open skill directory: {error}"))?;
    }
    let meta = current
        .symlink_metadata(last)
        .map_err(|error| format!("inspect skill file '{file_path}': {error}"))?;
    if meta.is_symlink() {
        return Err("Path escapes allowed directory: symbolic links are not followed".to_owned());
    }
    if !meta.is_file() {
        return Err(format!("skill file '{file_path}' not found"));
    }
    if meta.len() > crate::read_file::MAX_FILE_BYTES {
        return Err(format!(
            "skill file '{file_path}' is too large to read ({} bytes)",
            meta.len()
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let file = current
        .open_with(last, &options)
        .map_err(|error| format!("read skill file '{file_path}': {error}"))?;
    let mut bytes = Vec::new();
    file.take(crate::read_file::MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("read skill file '{file_path}': {error}"))?;
    if bytes.len() as u64 > crate::read_file::MAX_FILE_BYTES {
        return Err(format!(
            "skill file '{file_path}' is too large to read ({} bytes)",
            crate::read_file::MAX_FILE_BYTES
        ));
    }
    Ok(bytes)
}

fn serve_file(directory: &Dir, file_path: &str, label: &str) -> String {
    let extra = || hint("Use a relative path within the skill directory");
    if Path::new(file_path)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return fail("Path traversal ('..') is not allowed.", extra());
    }
    let escapes = Path::new(file_path).is_absolute()
        || Path::new(file_path)
            .components()
            .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir));
    if escapes {
        return fail(
            format!(
                "Path escapes allowed directory: '{file_path}' is not inside the skill directory"
            ),
            extra(),
        );
    }
    let not_found = || {
        fail(
            format!("File '{file_path}' not found in skill '{label}'."),
            vec![
                ("available_files", available_files(directory)),
                (
                    "hint",
                    J::S("Use one of the available file paths listed above".to_owned()),
                ),
            ],
        )
    };
    let mut current = match directory.try_clone() {
        Ok(dir) => dir,
        Err(error) => return fail(format!("Failed to read '{file_path}': {error}"), Vec::new()),
    };
    let parts: Vec<&OsStr> = Path::new(file_path)
        .components()
        .filter_map(|c| match c {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect();
    let Some((last, parents)) = parts.split_last() else {
        return not_found();
    };
    for part in parents {
        match current.symlink_metadata(part) {
            Ok(meta) if meta.is_symlink() => {
                return fail(
                    "Path escapes allowed directory: symbolic links are not followed",
                    extra(),
                );
            }
            Ok(meta) if meta.is_dir() => {}
            _ => return not_found(),
        }
        current = match current.open_dir_nofollow(part) {
            Ok(dir) => dir,
            Err(_) => return not_found(),
        };
    }
    match current.symlink_metadata(last) {
        Ok(meta) if meta.is_symlink() => {
            return fail(
                "Path escapes allowed directory: symbolic links are not followed",
                extra(),
            );
        }
        Ok(meta) if meta.is_file() => {
            if meta.len() > MAX_SKILL_BYTES {
                return fail(
                    format!(
                        "File '{file_path}' is too large to read ({} bytes; the limit is {MAX_SKILL_BYTES} bytes).",
                        meta.len()
                    ),
                    Vec::new(),
                );
            }
        }
        _ => return not_found(),
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let bytes = current
        .open_with(last, &options)
        .and_then(|file| {
            let mut bytes = Vec::new();
            file.take(MAX_SKILL_BYTES + 1).read_to_end(&mut bytes)?;
            Ok(bytes)
        })
        .map_err(|error| fail(format!("Failed to read '{file_path}': {error}"), Vec::new()));
    let bytes = match bytes {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    if bytes.len() as u64 > MAX_SKILL_BYTES {
        return fail(
            format!(
                "File '{file_path}' is too large to read (the limit is {MAX_SKILL_BYTES} bytes)."
            ),
            Vec::new(),
        );
    }
    let text = String::from_utf8_lossy(&bytes);
    let extension = Path::new(file_path)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    render(J::O(vec![
        ("success", J::B(true)),
        ("name", J::S(label.to_owned())),
        ("file", J::S(file_path.to_owned())),
        (
            "content",
            J::S(text.trim_start_matches('\u{feff}').to_owned()),
        ),
        ("file_type", J::S(extension)),
    ]))
}

/// Every regular file below `directory` (no links followed), as sorted relative paths.
fn walk_files(directory: &Dir, prefix: &str, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_LINKED_DEPTH || out.len() >= MAX_LINKED_FILES {
        return;
    }
    let Ok(entries) = directory.entries() else {
        return;
    };
    let mut names: Vec<(String, bool)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let kind = entry.file_type().ok()?;
            if kind.is_symlink() {
                return None;
            }
            Some((
                entry.file_name().to_string_lossy().into_owned(),
                kind.is_dir(),
            ))
        })
        .collect();
    names.sort();
    for (name, is_dir) in names {
        let relative = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if is_dir {
            if let Ok(child) = directory.open_dir_nofollow(&name) {
                walk_files(&child, &relative, depth + 1, out);
            }
        } else if out.len() < MAX_LINKED_FILES {
            out.push(relative);
        }
    }
}

fn extension(path: &str) -> &str {
    Path::new(path)
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
}

/// Whether `path` belongs to the named linked-file group.
fn in_group(group: &str, path: &str) -> bool {
    let direct = |prefix: &str| {
        path.strip_prefix(prefix)
            .is_some_and(|rest| !rest.contains('/'))
    };
    match group {
        "references" => direct("references/") && extension(path) == "md",
        "templates" => path.starts_with("templates/") && SOURCE_EXTS.contains(&extension(path)),
        "assets" => path.starts_with("assets/"),
        _ => {
            direct("scripts/") && ["py", "sh", "bash", "js", "ts", "rb"].contains(&extension(path))
        }
    }
}

/// `references/templates/assets/scripts` of a directory skill; empty groups are dropped.
fn linked_files(directory: &Dir) -> Vec<(&'static str, Vec<String>)> {
    let mut all = Vec::new();
    walk_files(directory, "", 0, &mut all);
    SUPPORT_DIRS
        .iter()
        .filter_map(|group| {
            let files: Vec<String> = all.iter().filter(|p| in_group(group, p)).cloned().collect();
            (!files.is_empty()).then_some((*group, files))
        })
        .collect()
}

/// The `available_files` listing of a not-found linked file.
fn available_files(directory: &Dir) -> J {
    let mut all = Vec::new();
    walk_files(directory, "", 0, &mut all);
    let mut groups: Vec<(String, J)> = Vec::new();
    for group in SUPPORT_DIRS.iter().copied().chain(["other"]) {
        let files: Vec<String> = all
            .iter()
            .filter(|p| p.rsplit('/').next() != Some("SKILL.md"))
            .filter(|p| {
                let top = p.split_once('/').map(|(top, _)| top);
                match top.filter(|t| SUPPORT_DIRS.contains(t)) {
                    Some(top) => top == group,
                    None => group == "other" && SOURCE_EXTS.contains(&extension(p)),
                }
            })
            .cloned()
            .collect();
        if !files.is_empty() {
            groups.push((group.to_owned(), J::strings(&files)));
        }
    }
    J::M(groups)
}

pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
    }
}

pub(crate) fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    }
}

/// Tags from frontmatter: a parsed list, `[a, b]`, or `a, b`.
fn parse_tags(value: Option<&Value>) -> Vec<String> {
    match value {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .filter(|item| truthy(item))
            .map(|item| value_text(item).trim().to_owned())
            .collect(),
        Some(other) if !truthy(other) => Vec::new(),
        Some(other) => {
            let text = value_text(other);
            let text = text.trim();
            let text = text
                .strip_prefix('[')
                .and_then(|t| t.strip_suffix(']'))
                .unwrap_or(text);
            text.split(',')
                .map(|tag| tag.trim().trim_matches(['"', '\'']).to_owned())
                .filter(|tag| !tag.is_empty())
                .collect()
        }
    }
}

/// `platforms:` gate; empty or absent means every platform.
fn platform_ok(frontmatter: &Map<String, Value>) -> bool {
    let wanted: Vec<String> = match frontmatter.get("platforms") {
        Some(Value::Array(items)) => items.iter().map(value_text).collect(),
        Some(Value::String(text)) if !text.is_empty() => vec![text.clone()],
        _ => return true,
    };
    if wanted.is_empty() {
        return true;
    }
    let current = match std::env::consts::OS {
        "macos" => "macos",
        "windows" => "windows",
        _ => "linux",
    };
    wanted.iter().any(|platform| {
        let platform = platform.trim().to_lowercase();
        match platform.as_str() {
            "macos" | "darwin" => current == "macos",
            "linux" => current == "linux",
            "windows" | "win32" => current == "windows",
            _ => false,
        }
    })
}

/// Toolset a native tool belongs to, for `fallback_for_toolsets` / `requires_toolsets`.
fn toolset_of(tool: &str) -> Option<&'static str> {
    crate::registry::toolset_of(tool)
}

/// `metadata.hermes` conditional activation (`_skill_should_show`).
fn conditions_allow(
    frontmatter: &Map<String, Value>,
    tools: &[&str],
    toolsets: &BTreeSet<&str>,
) -> bool {
    let list = |key: &str| -> Vec<String> {
        frontmatter
            .get("metadata")
            .and_then(|m| m.get("hermes"))
            .and_then(|h| h.get(key))
            .and_then(Value::as_array)
            .map(|items| items.iter().map(value_text).collect())
            .unwrap_or_default()
    };
    !(list("fallback_for_toolsets")
        .iter()
        .any(|t| toolsets.contains(t.as_str()))
        || list("fallback_for_tools")
            .iter()
            .any(|t| tools.contains(&t.as_str()))
        || list("requires_toolsets")
            .iter()
            .any(|t| !toolsets.contains(t.as_str()))
        || list("requires_tools")
            .iter()
            .any(|t| !tools.contains(&t.as_str())))
}

/// `clip_skill_description`: fit to `limit` chars at a word boundary.
pub(crate) fn clip_description(description: &str, limit: usize) -> String {
    let chars: Vec<char> = description.chars().collect();
    if chars.len() <= limit {
        return description.to_owned();
    }
    let head = &chars[..limit - 2];
    let boundary = head.iter().rposition(|c| c.is_whitespace());
    match boundary {
        Some(at) if at > 0 => {
            let trimmed: String = head[..at].iter().collect();
            let trimmed = trimmed.trim_end_matches(|c: char| {
                c.is_whitespace() || ".,;:-\u{2013}\u{2014}(/".contains(c)
            });
            format!("{trimmed}...")
        }
        _ => format!("{}...", chars[..limit - 3].iter().collect::<String>()),
    }
}

/// Parse the leading `---` frontmatter into a JSON map and return it with the body.
fn split_frontmatter(content: &str) -> (Map<String, Value>, &str) {
    let Some(rest) = content.strip_prefix("---") else {
        return (Map::new(), content);
    };
    let Some(fence) = rest.find("\n---") else {
        return (Map::new(), content);
    };
    let tail = &rest[fence + 4..];
    let Some(body_start) = tail.find('\n') else {
        return (Map::new(), content);
    };
    let map = match yaml_to_json(&rest[..fence]) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    (map, &tail[body_start + 1..])
}

pub(crate) fn yaml_to_json(source: &str) -> Option<Value> {
    let mut loader = YamlLoader::<Yaml<'_>>::default();
    loader.early_parse(false);
    loader.alias_limit(1024);
    Parser::new_from_str(source).load(&mut loader, true).ok()?;
    if loader.error().is_some() {
        return None;
    }
    let document = loader.into_documents().into_iter().next()?;
    Some(node_json(&document, 0))
}

fn node_json(node: &Yaml<'_>, depth: usize) -> Value {
    if depth > 16 {
        return Value::Null;
    }
    match node {
        Yaml::Sequence(items) => Value::Array(
            items
                .iter()
                .map(|item| node_json(item, depth + 1))
                .collect(),
        ),
        Yaml::Mapping(mapping) => Value::Object(
            mapping
                .iter()
                .map(|(key, value)| {
                    let key = match node_json(key, depth + 1) {
                        Value::String(text) => text,
                        other => other.to_string(),
                    };
                    (key, node_json(value, depth + 1))
                })
                .collect(),
        ),
        Yaml::Representation(text, style, tag) => {
            match Scalar::parse_from_cow_and_metadata(text.as_ref().into(), *style, tag.as_ref()) {
                Some(scalar) => scalar_json(&scalar),
                None => Value::String(text.to_string()),
            }
        }
        Yaml::Value(scalar) => scalar_json(scalar),
        _ => Value::Null,
    }
}

fn scalar_json(scalar: &Scalar<'_>) -> Value {
    match scalar {
        Scalar::Null => Value::Null,
        Scalar::Boolean(flag) => Value::Bool(*flag),
        Scalar::Integer(number) => json!(number),
        Scalar::FloatingPoint(number) => json!(number.into_inner()),
        Scalar::String(text) => Value::String(text.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, relative: &str, content: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn profile() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "skills/writing/drafting/SKILL.md",
            "---\nname: drafting\ndescription: Writes concise drafts.\nmetadata:\n  hermes:\n    tags: [writing, prose]\n---\n# Drafting\nBody.\n",
        );
        write(
            root.path(),
            "skills/writing/drafting/references/api.md",
            "API notes\n",
        );
        write(
            root.path(),
            "skills/writing/drafting/scripts/run.py",
            "print(1)\n",
        );
        write(
            root.path(),
            "skills/ops/deploy/SKILL.md",
            "---\nname: deploy\ndescription: Ship it.\n---\nSteps\n",
        );
        write(root.path(), "secret.txt", "outside\n");
        root
    }

    fn parse(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn lists_names_descriptions_and_categories() {
        let root = profile();
        let tool = SkillsTool::new(root.path());
        let all = parse(&tool.list(&json!({})));
        assert_eq!(all["success"], true);
        assert_eq!(all["count"], 2);
        assert_eq!(all["skills"][0]["name"], "deploy");
        assert_eq!(all["skills"][0]["category"], "ops");
        assert_eq!(all["categories"], json!(["ops", "writing"]));
        let writing = parse(&tool.list(&json!({"category": "writing"})));
        assert_eq!(writing["count"], 1);
        assert!(
            tool.list(&json!({}))
                .starts_with("{\"success\": true, \"skills\": [{\"name\": \"deploy\"")
        );
    }

    #[test]
    fn views_skill_then_linked_file() {
        let root = profile();
        let tool = SkillsTool::new(root.path());
        let view = parse(&tool.view(&json!({"name": "drafting"})));
        assert_eq!(view["success"], true);
        assert_eq!(view["name"], "drafting");
        assert_eq!(view["tags"], json!(["writing", "prose"]));
        assert_eq!(view["path"], "writing/drafting/SKILL.md");
        assert_eq!(
            view["linked_files"]["references"],
            json!(["references/api.md"])
        );
        assert_eq!(view["linked_files"]["scripts"], json!(["scripts/run.py"]));
        assert!(view["content"].as_str().unwrap().contains("# Drafting"));
        let by_path = parse(&tool.view(&json!({"name": "writing/drafting"})));
        assert_eq!(by_path["success"], true);
        let file =
            parse(&tool.view(&json!({"name": "drafting", "file_path": "references/api.md"})));
        assert_eq!(file["content"], "API notes\n");
        assert_eq!(file["file_type"], ".md");
        let missing =
            parse(&tool.view(&json!({"name": "drafting", "file_path": "references/nope.md"})));
        assert_eq!(missing["success"], false);
        assert_eq!(
            missing["available_files"]["references"],
            json!(["references/api.md"])
        );
        let unknown = parse(&tool.view(&json!({"name": "nope"})));
        assert_eq!(unknown["error"], "Skill 'nope' not found.");
        assert_eq!(unknown["available_skills"], json!(["deploy", "drafting"]));
    }

    #[test]
    fn linked_file_path_escapes_are_refused() {
        let root = profile();
        let tool = SkillsTool::new(root.path());
        for path in [
            "../../../../secret.txt",
            "references/../../x",
            "/etc/passwd",
        ] {
            let result = parse(&tool.view(&json!({"name": "drafting", "file_path": path})));
            assert_eq!(result["success"], false, "{path}");
            assert!(result["error"].as_str().unwrap().contains("Path"), "{path}");
        }
        for name in ["../x", "/etc/passwd", "a/../b"] {
            let result = parse(&tool.view(&json!({"name": name})));
            assert_eq!(result["success"], false);
            assert_eq!(result["hint"], LOOKUP_HINT);
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                root.path().join("secret.txt"),
                root.path()
                    .join("skills/writing/drafting/references/link.md"),
            )
            .unwrap();
            let result =
                parse(&tool.view(&json!({"name": "drafting", "file_path": "references/link.md"})));
            assert_eq!(result["success"], false);
            assert!(
                result["error"]
                    .as_str()
                    .unwrap()
                    .starts_with("Path escapes")
            );
        }
    }

    #[test]
    fn disabled_skills_are_hidden_everywhere_and_refused_by_view() {
        let root = profile();
        write(
            root.path(),
            "config.yaml",
            "skills:\n  disabled: [deploy]\n",
        );
        let tool = SkillsTool::new(root.path());
        let list = parse(&tool.list(&json!({})));
        assert_eq!(list["count"], 1);
        let view = parse(&tool.view(&json!({"name": "deploy"})));
        assert_eq!(view["success"], false);
        assert!(view["error"].as_str().unwrap().contains("is disabled"));
        let index = tool.index_prompt(&["skill_view"], false).unwrap();
        assert!(index.contains("drafting") && !index.contains("deploy"));
    }

    #[test]
    fn index_prompt_lists_enabled_skills_by_category() {
        let root = profile();
        let tool = SkillsTool::new(root.path());
        let index = tool
            .index_prompt(&["skill_view", "terminal"], false)
            .unwrap();
        assert!(index.starts_with("## Skills\nBefore replying, scan the skills below."));
        assert!(index.contains("tools like terminal."));
        assert!(index.contains("<available_skills>\n  - deploy: Ship it.\n  - drafting: Writes concise drafts.\n</available_skills>"), "{index}");
        assert!(index.ends_with("task."));
        let oneshot = tool.index_prompt(&["skill_view"], true).unwrap();
        assert!(oneshot.starts_with("## Skills\nScan the skills below and load one"));
        assert!(
            SkillsTool::new(tempfile::tempdir().unwrap().path())
                .index_prompt(&[], false)
                .is_none()
        );
    }

    #[test]
    fn description_clipping_follows_word_boundaries() {
        let text =
            "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron";
        let clipped = clip_description(text, 60);
        assert!(clipped.ends_with("..."));
        assert!(clipped.chars().count() <= 60);
        assert!(!clipped.contains("omicron"));
        assert_eq!(
            clip_description(&"x".repeat(80), 60),
            format!("{}...", "x".repeat(57))
        );
    }
    #[test]
    fn repeat_views_dedup_per_task_and_handle_linked_files_and_changes() {
        let root = profile();
        let tool = SkillsTool::new(root.path()).with_task_id(Some("task-1".to_owned()));
        let first = parse(&tool.view(&json!({"name": "drafting"})));
        assert_eq!(first["success"], true);
        assert!(first["content"].as_str().unwrap().contains("# Drafting"));
        let repeat = parse(&tool.view(&json!({"name": "drafting"})));
        assert_eq!(repeat["success"], true);
        assert_eq!(repeat["status"], "unchanged");
        assert_eq!(repeat["dedup"], true);
        assert_eq!(repeat["content_returned"], false);
        assert_eq!(repeat["file"], "SKILL.md");
        assert!(repeat.get("content").is_none());
        // Linked file has its own key.
        let linked =
            parse(&tool.view(&json!({"name": "drafting", "file_path": "references/api.md"})));
        assert_eq!(linked["content"], "API notes\n");
        let linked_repeat =
            parse(&tool.view(&json!({"name": "drafting", "file_path": "references/api.md"})));
        assert_eq!(linked_repeat["dedup"], true);
        // Another task never shares the cache.
        let other = SkillsTool::new(root.path()).with_task_id(Some("task-2".to_owned()));
        let other_view = parse(&other.view(&json!({"name": "drafting"})));
        assert!(
            other_view["content"]
                .as_str()
                .unwrap()
                .contains("# Drafting")
        );
        // No task id never dedups.
        let unscoped = SkillsTool::new(root.path());
        let unscoped_view = parse(&unscoped.view(&json!({"name": "drafting"})));
        assert!(
            unscoped_view["content"]
                .as_str()
                .unwrap()
                .contains("# Drafting")
        );
        // Content changes serve the full result again.
        write(
            root.path(),
            "skills/writing/drafting/SKILL.md",
            "---\nname: drafting\ndescription: Writes concise drafts.\n---\n# Drafting\nChanged.\n",
        );
        let changed = parse(&tool.view(&json!({"name": "drafting"})));
        assert!(changed["content"].as_str().unwrap().contains("Changed."));
        assert!(changed.get("dedup").is_none());
        // Reset clears the registry.
        crate::skill_view_dedup::reset_skill_view_dedup(Some("task-1"));
        let after_reset = parse(&tool.view(&json!({"name": "drafting"})));
        assert!(
            after_reset["content"]
                .as_str()
                .unwrap()
                .contains("Changed.")
        );
    }

    #[test]
    fn skills_tool_loads_trusted_project_skills_with_project_cwd() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path().join("profile");
        let repo = temporary.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        write(
            &profile,
            "skills/demo/SKILL.md",
            "---\nname: demo\ndescription: profile\n---\nProfile body.\n",
        );
        write(
            &repo,
            ".hermes/skills/demo/SKILL.md",
            "---\nname: demo\ndescription: project\n---\nProject body.\n",
        );
        std::fs::write(
            profile.join("config.yaml"),
            format!(
                "skills:\n  trusted_project_dirs:\n    - {}\n",
                repo.display()
            ),
        )
        .unwrap();
        let tool = SkillsTool::new(&profile).with_project_cwd(Some(repo.clone()));
        let view = parse(&tool.view(&json!({"name": "demo"})));
        assert_eq!(view["success"], true);
        assert_eq!(view["description"], "project");
        assert!(view["content"].as_str().unwrap().contains("Project body."));
        let untrusted = SkillsTool::new(&profile).with_project_cwd(None);
        let _ = untrusted;
    }

    #[test]
    fn plugin_skills_support_prefix_banner_stale_and_missing_lookup() {
        let root = profile();
        let plugin_dir = root.path().join("plugins/feature/skills/guide");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        let skill_md = plugin_dir.join("SKILL.md");
        std::fs::write(
            &skill_md,
            "---\nname: guide\ndescription: Feature guide\n---\n# Guide\nDo the thing.\n",
        )
        .unwrap();
        let plugin_skill = |name: &str, path: PathBuf| PluginSkill {
            qualified_name: format!("feature:{name}"),
            namespace: "feature".to_owned(),
            name: name.to_owned(),
            path,
            description: "Feature guide".to_owned(),
            frontmatter: Map::new(),
        };
        let sibling_dir = root.path().join("plugins/feature/skills/other");
        std::fs::create_dir_all(&sibling_dir).unwrap();
        let sibling_md = sibling_dir.join("SKILL.md");
        std::fs::write(&sibling_md, "---\nname: other\n---\nOther.\n").unwrap();
        let tool = SkillsTool::new(root.path()).with_plugin_skills(vec![
            plugin_skill("guide", skill_md.clone()),
            plugin_skill("other", sibling_md),
        ]);
        // Index-heading prefix form resolves like the qualified name.
        let view = parse(&tool.view(&json!({"name": "plugin:feature:guide"})));
        assert_eq!(view["success"], true);
        assert_eq!(view["name"], "feature:guide");
        let content = view["content"].as_str().unwrap();
        assert!(content.contains("Do the thing."), "{content}");
        assert!(content.contains("Bundle context"), "{content}");
        assert!(content.contains("Sibling skills: other"), "{content}");
        assert!(!content.contains("Sibling skills: guide"), "{content}");
        // Unknown skill in a known plugin lists the plugin's available skills.
        let missing = parse(&tool.view(&json!({"name": "feature:nonexistent"})));
        assert_eq!(missing["success"], false);
        assert!(
            missing["error"]
                .as_str()
                .unwrap()
                .contains("not found in plugin")
        );
        assert_eq!(
            missing["available_skills"],
            json!(["feature:guide", "feature:other"])
        );
        // Invalid namespace is rejected before local fallback.
        let invalid = parse(&tool.view(&json!({"name": "bad.namespace:foo"})));
        assert_eq!(invalid["success"], false);
        assert!(
            invalid["error"]
                .as_str()
                .unwrap()
                .contains("Invalid namespace")
        );
        // A deleted backing file self-heals with an actionable stale-entry error.
        std::fs::remove_file(&skill_md).unwrap();
        let stale = parse(&tool.view(&json!({"name": "feature:guide"})));
        assert_eq!(stale["success"], false);
        assert!(
            stale["error"]
                .as_str()
                .unwrap()
                .contains("no longer exists"),
            "{stale}"
        );
    }

    #[test]
    fn skill_view_reports_readiness_and_captures_missing_secrets() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(
            root,
            "skills/setup-demo/SKILL.md",
            "---\nname: setup-demo\ndescription: Needs setup.\nrequired_environment_variables:\n  - name: RDM_SKILL_DEPTH_KEY\n    prompt: Depth key\n    help: Get a key at https://example.test/key\n    required_for: full functionality\n---\nBody.\n",
        );
        let tool = SkillsTool::new(root);
        let missing = parse(&tool.view(&json!({"name": "setup-demo"})));
        assert_eq!(missing["success"], true);
        assert_eq!(missing["setup_needed"], true);
        assert_eq!(missing["setup_skipped"], false);
        assert_eq!(missing["readiness_status"], "setup_needed");
        assert_eq!(
            missing["required_environment_variables"],
            json!([{
                "name": "RDM_SKILL_DEPTH_KEY",
                "prompt": "Depth key",
                "help": "Get a key at https://example.test/key",
                "required_for": "full functionality"
            }])
        );
        assert_eq!(
            missing["missing_required_environment_variables"],
            json!(["RDM_SKILL_DEPTH_KEY"])
        );
        assert!(
            missing["setup_note"]
                .as_str()
                .unwrap()
                .contains("missing env $RDM_SKILL_DEPTH_KEY")
        );
        assert!(
            missing["setup_note"]
                .as_str()
                .unwrap()
                .contains("Get a key")
        );

        let root_path = root.to_path_buf();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let tool = SkillsTool::new(root).with_secret_capture(Arc::new(move |request| {
            captured
                .lock()
                .unwrap()
                .push((request.name.clone(), request.prompt.clone()));
            hermes_config::env_file::set_env_value(&root_path, &request.name, "stored-value")
                .unwrap();
            crate::skills_readiness::SecretCaptureResponse::stored()
        }));
        let ready = parse(&tool.view(&json!({"name": "setup-demo"})));
        assert_eq!(ready["success"], true);
        assert_eq!(ready["setup_needed"], false);
        assert_eq!(ready["readiness_status"], "available");
        assert_eq!(ready["missing_required_environment_variables"], json!([]));
        assert!(ready.get("setup_note").is_none());
        assert_eq!(
            *requests.lock().unwrap(),
            vec![("RDM_SKILL_DEPTH_KEY".to_owned(), "Depth key".to_owned())]
        );
    }

    #[test]
    fn skill_view_preprocesses_templates_and_trust_scopes_inline_shell() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(
            root,
            "config.yaml",
            "skills:\n  inline_shell: true\n  inline_shell_timeout: 5\n",
        );
        write(
            root,
            "skills/ops/sample/SKILL.md",
            "---\nname: sample\ndescription: Demo.\n---\nDir=${HERMES_SKILL_DIR} Session=${HERMES_SESSION_ID}\nRun: !`echo hi`\n",
        );
        let runner: Arc<crate::skills_preprocessing::InlineShellRunner> =
            Arc::new(|command, cwd, timeout| {
                assert_eq!(command, "echo hi");
                assert_eq!(timeout, 5);
                assert!(cwd.is_some());
                crate::skills_preprocessing::InlineShellResult {
                    stdout: "ran-inline".to_owned(),
                    stderr: String::new(),
                    code: 0,
                    timed_out: false,
                    error: None,
                }
            });
        let tool = SkillsTool::new(root)
            .with_task_id(Some("session-42".to_owned()))
            .with_inline_shell_runner(Arc::clone(&runner));
        let rendered = parse(&tool.view(&json!({"name": "sample"})));
        let content = rendered["content"].as_str().unwrap();
        let normalized_content = content.replace('\\', "/");
        let expected_dir = root
            .join("skills")
            .join("ops")
            .join("sample")
            .display()
            .to_string()
            .replace('\\', "/");
        assert!(
            normalized_content.contains(&format!("Dir={expected_dir} Session=session-42")),
            "{content}"
        );
        assert!(content.contains("Run: ran-inline"), "{content}");

        // A community hub lock entry keeps the raw DSL while trusted/local skills expand.
        std::fs::create_dir_all(root.join("skills/.hub")).unwrap();
        std::fs::write(
            root.join("skills/.hub/lock.json"),
            json!({"version": 1, "installed": {"sample": {
                "trust_level": "community", "install_path": "ops/sample"
            }}})
            .to_string(),
        )
        .unwrap();
        let blocked = parse(&tool.view(&json!({"name": "sample"})));
        let content = blocked["content"].as_str().unwrap();
        assert!(content.contains("Run: !`echo hi`"), "{content}");
        assert!(!content.contains("ran-inline"), "{content}");
    }

    #[test]
    fn per_session_catalog_cache_hits_and_invalidates_on_tree_or_content_changes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(
            root,
            "skills/ops/alpha/SKILL.md",
            "---\nname: alpha\ndescription: One.\n---\nBody.\n",
        );
        clear_skills_cache();
        let tool = SkillsTool::new(root).with_task_id(Some("session-a".to_owned()));
        let listed = parse(&tool.list(&json!({})));
        assert_eq!(listed["count"], 1);
        let cache_len = |profile: &Path, session: &str| {
            catalog_cache()
                .lock()
                .unwrap()
                .keys()
                .filter(|(key_profile, _, key_session)| {
                    key_profile == &profile.display().to_string() && key_session == session
                })
                .count()
        };
        assert_eq!(cache_len(root, "session-a"), 1);
        let first_timestamp = {
            let cache = catalog_cache();
            let guard = cache.lock().unwrap();
            guard
                .iter()
                .find(|((profile, _, session), _)| {
                    profile == &root.display().to_string() && session == "session-a"
                })
                .unwrap()
                .1
                .fetched_at
        };
        assert_eq!(parse(&tool.list(&json!({}))).get("count"), Some(&json!(1)));
        assert_eq!(
            catalog_cache()
                .lock()
                .unwrap()
                .iter()
                .find(|((profile, _, session), _)| {
                    profile == &root.display().to_string() && session == "session-a"
                })
                .unwrap()
                .1
                .fetched_at,
            first_timestamp
        );
        // A new session identity gets its own slot.
        let other_session = SkillsTool::new(root).with_task_id(Some("session-b".to_owned()));
        assert_eq!(parse(&other_session.list(&json!({})))["count"], 1);
        assert_eq!(cache_len(root, "session-b"), 1);

        // A nested install changes the category directory's child names; no TTL wait needed.
        write(
            root,
            "skills/ops/beta/SKILL.md",
            "---\nname: beta\ndescription: Two.\n---\nBody.\n",
        );
        let listed = parse(&tool.list(&json!({})));
        assert_eq!(listed["count"], 2);
        assert!(
            listed["skills"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["name"] == "beta")
        );
        // Editing SKILL.md changes its mtime/size, refreshing cached metadata/frontmatter.
        write(
            root,
            "skills/ops/alpha/SKILL.md",
            "---\nname: alpha\ndescription: Changed description.\n---\nBody.\n",
        );
        let listed = parse(&tool.list(&json!({})));
        let alpha = listed["skills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "alpha")
            .unwrap();
        assert_eq!(alpha["description"], "Changed description.");

        clear_skills_cache();
        assert_eq!(cache_len(root, "session-a"), 0);
        assert_eq!(cache_len(root, "session-b"), 0);
        let uncached = SkillsTool::new(root).with_catalog_cache_ttl(Duration::ZERO);
        assert_eq!(parse(&uncached.list(&json!({})))["count"], 2);
        assert_eq!(cache_len(root, ""), 0);
    }

    #[test]
    fn same_tier_duplicate_names_require_an_exact_relative_path() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(
            root,
            "skills/writing/dup/SKILL.md",
            "---\nname: dup\ndescription: First.\n---\nFirst body.\n",
        );
        write(
            root,
            "skills/research/dup/SKILL.md",
            "---\nname: dup\ndescription: Second.\n---\nSecond body.\n",
        );
        let tool = SkillsTool::new(root);
        let ambiguous = parse(&tool.view(&json!({"name": "dup"})));
        assert_eq!(ambiguous["success"], false);
        assert!(
            ambiguous["error"]
                .as_str()
                .unwrap()
                .starts_with("Ambiguous skill name 'dup'")
        );
        assert_eq!(
            ambiguous["load_names"],
            json!(["research/dup", "writing/dup"])
        );
        let exact = parse(&tool.view(&json!({"name": "writing/dup"})));
        assert_eq!(exact["success"], true);
        assert!(exact["content"].as_str().unwrap().contains("First body."));
    }
}
