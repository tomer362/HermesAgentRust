//! Per-language LSP server registry and config parsing, ported from
//! `agent/lsp/servers.py`.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use hermes_config::schema::{Config, Value as SchemaValue};
use serde_json::{Map as JsonMap, Value, json};

use super::workspace::{expand_tilde, nearest_root};

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub command: Option<Vec<String>>,
    pub env: HashMap<String, String>,
    pub init_options: Option<Value>,
    pub disabled: bool,
    pub extensions: Option<Vec<String>>,
    pub root_markers: Option<Vec<String>>,
    pub language_id: Option<String>,
    pub description: Option<String>,
}

#[derive(Clone, Debug)]
pub struct LspConfig {
    pub enabled: bool,
    pub wait_mode: String,
    pub wait_timeout: f64,
    pub warmup_timeout: f64,
    pub broken_retry_seconds: f64,
    pub idle_timeout: f64,
    pub install_strategy: String,
    pub package_manager: String,
    pub exclude_roots: Vec<String>,
    pub trusted_workspaces: Vec<String>,
    pub servers: HashMap<String, ServerConfig>,
}

impl Default for LspConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            wait_mode: "document".to_owned(),
            wait_timeout: 5.0,
            warmup_timeout: 0.0,
            broken_retry_seconds: 0.0,
            idle_timeout: 600.0,
            install_strategy: "auto".to_owned(),
            package_manager: "npm".to_owned(),
            exclude_roots: Vec::new(),
            trusted_workspaces: Vec::new(),
            servers: HashMap::new(),
        }
    }
}

pub fn hermes_home() -> PathBuf {
    if let Some(home) = env::var_os("HERMES_HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(home);
    }
    let base = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    base.join(".hermes")
}

pub fn load_lsp_config(profile: Option<&Path>) -> LspConfig {
    let source = match profile {
        Some(profile) => hermes_config::profile_config::read_config(profile).unwrap_or_default(),
        None => hermes_config::profile_config::read_config(&hermes_home()).unwrap_or_default(),
    };
    config_from_source(&source)
}

pub fn config_from_source(source: &str) -> LspConfig {
    let Ok(config) = Config::parse(source) else {
        return LspConfig::default();
    };
    let lsp = config.lsp;
    LspConfig {
        enabled: lsp.enabled,
        wait_mode: lsp.wait_mode,
        wait_timeout: lsp.wait_timeout,
        warmup_timeout: lsp.warmup_timeout,
        broken_retry_seconds: lsp.broken_retry_seconds,
        idle_timeout: lsp.idle_timeout,
        install_strategy: lsp.install_strategy,
        package_manager: lsp.package_manager,
        exclude_roots: lsp.exclude_roots,
        trusted_workspaces: lsp.trusted_workspaces,
        servers: parse_servers(&lsp.servers),
    }
}

fn schema_to_json(value: &SchemaValue) -> Value {
    match value {
        SchemaValue::Null => Value::Null,
        SchemaValue::Bool(flag) => Value::Bool(*flag),
        SchemaValue::Int(number) => json!(number),
        SchemaValue::Float(number) => json!(number),
        SchemaValue::Str(text) => Value::String(text.clone()),
        SchemaValue::Seq(items) => Value::Array(items.iter().map(schema_to_json).collect()),
        SchemaValue::Map(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), schema_to_json(value)))
                .collect(),
        ),
    }
}

fn string_list(value: Option<&SchemaValue>) -> Option<Vec<String>> {
    let SchemaValue::Seq(items) = value? else {
        return None;
    };
    let list: Vec<String> = items
        .iter()
        .filter_map(|item| match item {
            SchemaValue::Str(text) if !text.is_empty() => Some(text.clone()),
            _ => None,
        })
        .collect();
    (!list.is_empty()).then_some(list)
}

fn parse_servers(value: &SchemaValue) -> HashMap<String, ServerConfig> {
    let Some(map) = value.as_map() else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for (server_id, entry) in map {
        let Some(entry) = entry.as_map() else {
            continue;
        };
        let command = string_list(entry.get("command"));
        let env = entry
            .get("env")
            .and_then(SchemaValue::as_map)
            .map(|env| {
                env.iter()
                    .filter_map(|(key, value)| match value {
                        SchemaValue::Str(text) => Some((key.clone(), text.clone())),
                        SchemaValue::Int(number) => Some((key.clone(), number.to_string())),
                        SchemaValue::Bool(flag) => Some((key.clone(), flag.to_string())),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.insert(
            server_id.clone(),
            ServerConfig {
                command,
                env,
                init_options: entry.get("initialization_options").map(schema_to_json),
                disabled: matches!(entry.get("disabled"), Some(SchemaValue::Bool(true))),
                extensions: string_list(entry.get("extensions")),
                root_markers: string_list(entry.get("root_markers")),
                language_id: entry
                    .get("language_id")
                    .and_then(SchemaValue::as_str)
                    .map(str::to_owned),
                description: entry
                    .get("description")
                    .and_then(SchemaValue::as_str)
                    .map(str::to_owned),
            },
        );
    }
    out
}

#[derive(Clone, Debug)]
pub struct ServerDef {
    pub server_id: String,
    pub extensions: Vec<String>,
    /// `None` means always the workspace root.
    pub markers: Option<Vec<String>>,
    pub excludes: Vec<String>,
    pub binaries: Vec<String>,
    pub args: Vec<String>,
    pub description: String,
    pub untrusted_safe: bool,
    pub seed_first_push: bool,
    pub multi_root: bool,
    pub language_id: String,
    pub base_init: Value,
    pub untrusted_init: Option<Value>,
    /// A config-declared server carries its full command line.
    pub custom_command: Option<Vec<String>>,
}

impl ServerDef {
    pub fn matches(&self, file_path: &Path) -> bool {
        let ext = file_ext_or_basename(file_path);
        self.extensions.contains(&ext)
    }

    pub fn resolve_root(&self, file_path: &Path, workspace_root: &Path) -> Option<PathBuf> {
        let Some(markers) = &self.markers else {
            return Some(workspace_root.to_path_buf());
        };
        let ceiling = workspace_root.parent();
        let found = nearest_root(file_path, markers, &self.excludes, ceiling);
        if found.is_none()
            && !self.excludes.is_empty()
            && nearest_root(file_path, markers, &[], ceiling).is_some()
        {
            return None;
        }
        Some(found.unwrap_or_else(|| workspace_root.to_path_buf()))
    }
}

const COMPOUND_EXTS: &[&str] = &[".blade.php"];

pub fn file_ext_or_basename(path: &Path) -> String {
    let base = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let lower = base.to_lowercase();
    if let Some(compound) = COMPOUND_EXTS
        .iter()
        .find(|compound| lower.ends_with(*compound))
    {
        return (*compound).to_owned();
    }
    Path::new(&lower)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{ext}"))
        .unwrap_or(lower)
}

const EXTENSIONS_BY_LANGUAGE: &[(&str, &[&str])] = &[
    ("python", &[".py", ".pyi"]),
    ("typescript", &[".ts", ".mts", ".cts"]),
    ("typescriptreact", &[".tsx"]),
    ("javascript", &[".js", ".mjs", ".cjs"]),
    ("javascriptreact", &[".jsx"]),
    ("vue", &[".vue"]),
    ("svelte", &[".svelte"]),
    ("astro", &[".astro"]),
    ("go", &[".go"]),
    ("rust", &[".rs"]),
    ("ruby", &[".rb", ".rake", ".gemspec", ".ru"]),
    ("c", &[".c", ".h"]),
    ("cpp", &[".cc", ".cpp", ".cxx", ".hh", ".hpp", ".hxx"]),
    ("csharp", &[".cs", ".csx"]),
    ("fsharp", &[".fs", ".fsi", ".fsx"]),
    ("swift", &[".swift"]),
    ("java", &[".java"]),
    ("kotlin", &[".kt", ".kts"]),
    ("yaml", &[".yaml", ".yml"]),
    ("json", &[".json"]),
    ("jsonc", &[".jsonc"]),
    ("lua", &[".lua"]),
    ("php", &[".php"]),
    ("blade", &[".blade.php"]),
    ("prisma", &[".prisma"]),
    ("dart", &[".dart"]),
    ("ocaml", &[".ml", ".mli"]),
    ("shellscript", &[".sh", ".bash", ".zsh"]),
    ("terraform", &[".tf", ".tfvars"]),
    ("latex", &[".tex"]),
    ("bibtex", &[".bib"]),
    ("gleam", &[".gleam"]),
    ("clojure", &[".clj", ".cljc", ".edn"]),
    ("clojurescript", &[".cljs"]),
    ("nix", &[".nix"]),
    ("typst", &[".typ", ".typc"]),
    ("haskell", &[".hs", ".lhs"]),
    ("julia", &[".jl"]),
    ("elixir", &[".ex", ".exs"]),
    ("zig", &[".zig", ".zon"]),
    ("dockerfile", &[".dockerfile"]),
    ("powershell", &[".ps1", ".psm1", ".psd1"]),
];

pub fn language_id_for(path: &Path, server: Option<&ServerDef>) -> String {
    if let Some(server) = server
        && !server.language_id.is_empty()
    {
        return server.language_id.clone();
    }
    let ext = file_ext_or_basename(path);
    EXTENSIONS_BY_LANGUAGE
        .iter()
        .find_map(|(language, exts)| exts.contains(&ext.as_str()).then_some(*language))
        .unwrap_or("plaintext")
        .to_owned()
}

fn marker_server(
    id: &str,
    extensions: &[&str],
    description: &str,
    markers: Option<&[&str]>,
    binaries: &[&str],
    args: &[&str],
) -> ServerDef {
    ServerDef {
        server_id: id.to_owned(),
        extensions: extensions.iter().map(|ext| (*ext).to_owned()).collect(),
        markers: markers.map(|names| names.iter().map(|name| (*name).to_owned()).collect()),
        excludes: Vec::new(),
        binaries: binaries.iter().map(|name| (*name).to_owned()).collect(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        description: description.to_owned(),
        untrusted_safe: false,
        seed_first_push: false,
        multi_root: false,
        language_id: String::new(),
        base_init: Value::Null,
        untrusted_init: None,
        custom_command: None,
    }
}

const JS_MARKERS: &[&str] = &[
    "package-lock.json",
    "bun.lockb",
    "bun.lock",
    "pnpm-lock.yaml",
    "yarn.lock",
    "package.json",
    "tsconfig.json",
];
const DENO_EXCLUDES: &[&str] = &["deno.json", "deno.jsonc"];

fn typescript_root_server(mut server: ServerDef) -> ServerDef {
    server.markers = Some(JS_MARKERS.iter().map(|name| (*name).to_owned()).collect());
    server.excludes = DENO_EXCLUDES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    server
}

pub fn builtin_servers() -> Vec<ServerDef> {
    const UNTRUSTED_SAFE: &[&str] = &[
        "pyright",
        "typescript",
        "svelte-language-server",
        "bash-language-server",
        "yaml-language-server",
        "dockerfile-ls",
        "intelephense",
        "clangd",
    ];
    let mut servers = vec![
        marker_server(
            "pyright",
            &[".py", ".pyi"],
            "Python — Microsoft pyright",
            Some(&[
                "pyproject.toml",
                "setup.py",
                "setup.cfg",
                "requirements.txt",
                "Pipfile",
                "pyrightconfig.json",
            ]),
            &["pyright-langserver", "pyright"],
            &["--stdio"],
        ),
        typescript_root_server(marker_server(
            "typescript",
            &[".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".mts", ".cts"],
            "JavaScript/TypeScript — typescript-language-server",
            None,
            &["typescript-language-server"],
            &["--stdio"],
        )),
        typescript_root_server(marker_server(
            "vue-language-server",
            &[".vue"],
            "Vue.js — @vue/language-server",
            None,
            &["vue-language-server"],
            &["--stdio"],
        )),
        typescript_root_server(marker_server(
            "svelte-language-server",
            &[".svelte"],
            "Svelte — svelte-language-server",
            None,
            &["svelteserver", "svelte-language-server"],
            &["--stdio"],
        )),
        typescript_root_server(marker_server(
            "astro-language-server",
            &[".astro"],
            "Astro — @astrojs/language-server",
            None,
            &["astro-ls", "astro-language-server"],
            &["--stdio"],
        )),
        marker_server(
            "gopls",
            &[".go"],
            "Go — gopls",
            Some(&["go.work", "go.mod", "go.sum"]),
            &["gopls"],
            &[],
        ),
        marker_server(
            "rust-analyzer",
            &[".rs"],
            "Rust — rust-analyzer",
            Some(&["Cargo.toml", "Cargo.lock"]),
            &["rust-analyzer"],
            &[],
        ),
        marker_server(
            "clangd",
            &[".c", ".cpp", ".cc", ".cxx", ".h", ".hh", ".hpp", ".hxx"],
            "C/C++ — clangd",
            Some(&["compile_commands.json", "compile_flags.txt", ".clangd"]),
            &["clangd"],
            &["--background-index", "--clang-tidy"],
        ),
        marker_server(
            "bash-language-server",
            &[".sh", ".bash", ".zsh", ".ksh"],
            "Bash — bash-language-server",
            None,
            &["bash-language-server"],
            &["start"],
        ),
        marker_server(
            "yaml-language-server",
            &[".yaml", ".yml"],
            "YAML — yaml-language-server",
            None,
            &["yaml-language-server"],
            &["--stdio"],
        ),
        marker_server(
            "lua-language-server",
            &[".lua"],
            "Lua — lua-language-server",
            Some(&[
                ".luarc.json",
                ".luarc.jsonc",
                ".luacheckrc",
                ".stylua.toml",
                "stylua.toml",
                "selene.toml",
                "selene.yml",
            ]),
            &["lua-language-server"],
            &[],
        ),
        marker_server(
            "laravel-lsp",
            &[".blade.php"],
            "Laravel Blade — laravel-lsp",
            Some(&["artisan", "composer.json", "composer.lock"]),
            &["laravel-lsp"],
            &["lsp"],
        ),
        marker_server(
            "intelephense",
            &[".php"],
            "PHP — intelephense",
            Some(&["composer.json", "composer.lock", ".php-version"]),
            &["intelephense"],
            &["--stdio"],
        ),
        marker_server(
            "ocaml-lsp",
            &[".ml", ".mli"],
            "OCaml — ocaml-lsp",
            Some(&["dune-project", "dune-workspace", ".merlin", "opam"]),
            &["ocamllsp"],
            &[],
        ),
        marker_server(
            "dockerfile-ls",
            &[".dockerfile", "Dockerfile"],
            "Dockerfile — dockerfile-language-server-nodejs",
            None,
            &["docker-langserver"],
            &["--stdio"],
        ),
        marker_server(
            "terraform-ls",
            &[".tf", ".tfvars"],
            "Terraform — terraform-ls",
            Some(&[".terraform.lock.hcl", "terraform.tfstate"]),
            &["terraform-ls"],
            &["serve"],
        ),
        marker_server(
            "dart",
            &[".dart"],
            "Dart — built-in language server",
            Some(&["pubspec.yaml", "analysis_options.yaml"]),
            &["dart"],
            &["language-server", "--lsp"],
        ),
        marker_server(
            "haskell-language-server",
            &[".hs", ".lhs"],
            "Haskell — haskell-language-server",
            Some(&["stack.yaml", "cabal.project", "hie.yaml"]),
            &["haskell-language-server-wrapper", "haskell-language-server"],
            &["--lsp"],
        ),
        marker_server(
            "julia",
            &[".jl"],
            "Julia — LanguageServer.jl",
            Some(&["Project.toml", "Manifest.toml"]),
            &["julia"],
            &[
                "--startup-file=no",
                "--history-file=no",
                "-e",
                "using LanguageServer; runserver()",
            ],
        ),
        marker_server(
            "clojure-lsp",
            &[".clj", ".cljs", ".cljc", ".edn"],
            "Clojure — clojure-lsp",
            Some(&[
                "deps.edn",
                "project.clj",
                "shadow-cljs.edn",
                "bb.edn",
                "build.boot",
            ]),
            &["clojure-lsp"],
            &["listen"],
        ),
        marker_server(
            "nixd",
            &[".nix"],
            "Nix — nixd",
            Some(&["flake.nix"]),
            &["nixd"],
            &[],
        ),
        marker_server(
            "zls",
            &[".zig", ".zon"],
            "Zig — zls",
            Some(&["build.zig"]),
            &["zls"],
            &[],
        ),
        marker_server(
            "gleam",
            &[".gleam"],
            "Gleam — built-in language server",
            Some(&["gleam.toml"]),
            &["gleam"],
            &["lsp"],
        ),
        marker_server(
            "elixir-ls",
            &[".ex", ".exs"],
            "Elixir — elixir-ls",
            Some(&["mix.exs", "mix.lock"]),
            &["elixir-ls", "language_server.sh"],
            &[],
        ),
        marker_server(
            "prisma",
            &[".prisma"],
            "Prisma — built-in language server",
            Some(&["schema.prisma", "prisma/schema.prisma"]),
            &["prisma"],
            &["language-server"],
        ),
        marker_server(
            "kotlin-language-server",
            &[".kt", ".kts"],
            "Kotlin — kotlin-language-server",
            Some(&[
                "settings.gradle",
                "settings.gradle.kts",
                "build.gradle",
                "build.gradle.kts",
                "pom.xml",
            ]),
            &["kotlin-language-server"],
            &[],
        ),
        marker_server(
            "jdtls",
            &[".java"],
            "Java — Eclipse JDT Language Server",
            Some(&[
                "pom.xml",
                "build.gradle",
                "build.gradle.kts",
                ".project",
                ".classpath",
                "settings.gradle",
            ]),
            &["jdtls"],
            &[],
        ),
        marker_server(
            "powershell",
            &[".ps1", ".psm1", ".psd1"],
            "PowerShell — PowerShellEditorServices (manual bundle)",
            Some(&["PSScriptAnalyzerSettings.psd1"]),
            &["pwsh", "powershell"],
            &[],
        ),
    ];
    for server in &mut servers {
        if UNTRUSTED_SAFE.contains(&server.server_id.as_str()) {
            server.untrusted_safe = true;
        }
        if server.server_id == "typescript" {
            server.seed_first_push = true;
            server.multi_root = false;
        }
        if server.server_id == "pyright" {
            server.multi_root = true;
        }
        if server.server_id == "svelte-language-server" {
            server.untrusted_init = Some(json!({"isTrusted": false}));
        }
        if server.server_id == "intelephense" {
            server.base_init = json!({"telemetry": {"enabled": false}});
        }
        if server.server_id == "terraform-ls" {
            server.base_init = json!({"experimentalFeatures": {"prefillRequiredFields": true, "validateOnSave": true}});
        }
    }
    servers
}

/// Config-declared servers (`lsp.servers.<id>` with `command` + `extensions`
/// naming no built-in server) go ahead of built-ins.
pub fn custom_servers(
    configs: &HashMap<String, ServerConfig>,
    builtins: &[ServerDef],
) -> Vec<ServerDef> {
    let builtin_ids: Vec<&str> = builtins
        .iter()
        .map(|server| server.server_id.as_str())
        .collect();
    let mut out = Vec::new();
    for (server_id, cfg) in configs {
        if builtin_ids.contains(&server_id.as_str()) {
            continue;
        }
        let (Some(command), Some(extensions)) = (&cfg.command, &cfg.extensions) else {
            continue;
        };
        if command.is_empty() || extensions.is_empty() {
            continue;
        }
        let normalized: Vec<String> = extensions.iter().map(|ext| ext.to_lowercase()).collect();
        out.push(ServerDef {
            server_id: server_id.clone(),
            extensions: normalized,
            markers: cfg
                .root_markers
                .clone()
                .map(|markers| markers.iter().map(|marker| marker.to_owned()).collect()),
            excludes: Vec::new(),
            binaries: Vec::new(),
            args: Vec::new(),
            description: cfg
                .description
                .clone()
                .unwrap_or_else(|| format!("{server_id} — custom (lsp.servers)")),
            untrusted_safe: false,
            seed_first_push: false,
            multi_root: false,
            language_id: cfg.language_id.clone().unwrap_or_default(),
            base_init: Value::Null,
            untrusted_init: None,
            custom_command: Some(command.clone()),
        });
    }
    out.sort_by(|a, b| a.server_id.cmp(&b.server_id));
    out
}

pub fn find_server_for_file(
    file_path: &Path,
    custom: &[ServerDef],
    builtins: &[ServerDef],
) -> Option<ServerDef> {
    custom
        .iter()
        .chain(builtins.iter())
        .find(|server| server.matches(file_path))
        .cloned()
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    metadata.is_file() && mode_is_executable(&metadata)
}

#[cfg(unix)]
fn mode_is_executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn mode_is_executable(_metadata: &std::fs::Metadata) -> bool {
    true
}

pub(crate) fn candidate_names_for(name: &str, windows: bool) -> Vec<String> {
    if windows {
        if name.contains('.') {
            return vec![name.to_owned()];
        }
        let lower = name.to_ascii_lowercase();
        let shims: &[&str] = match lower.as_str() {
            "npm" => &["npm.cmd", "npm.exe", "npm"],
            "npx" => &["npx.cmd", "npx.exe", "npx"],
            "node" => &["node.exe", "node"],
            _ => &[],
        };
        if !shims.is_empty() {
            return shims.iter().map(|item| (*item).to_owned()).collect();
        }
        return vec![
            format!("{name}.cmd"),
            format!("{name}.exe"),
            name.to_owned(),
        ];
    }
    vec![name.to_owned()]
}

fn candidate_names(name: &str) -> Vec<String> {
    if cfg!(windows) {
        if name.contains('.') {
            return vec![name.to_owned()];
        }
        let lower = name.to_ascii_lowercase();
        let shims: &[&str] = match lower.as_str() {
            "npm" => &["npm.cmd", "npm.exe", "npm"],
            "npx" => &["npx.cmd", "npx.exe", "npx"],
            "node" => &["node.exe", "node"],
            _ => &[],
        };
        if !shims.is_empty() {
            return shims.iter().map(|item| (*item).to_owned()).collect();
        }
        return vec![
            format!("{name}.cmd"),
            format!("{name}.exe"),
            name.to_owned(),
        ];
    }
    vec![name.to_owned()]
}

pub fn find_executable_in(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    for candidate in candidate_names(name) {
        for dir in dirs {
            let path = dir.join(&candidate);
            if is_executable_file(&path) {
                return Some(path);
            }
        }
    }
    None
}

pub fn which(name: &str) -> Option<PathBuf> {
    let expanded = expand_tilde(name);
    if name.contains('/') || name.contains('\\') || expanded.is_absolute() {
        return is_executable_file(&expanded).then_some(expanded);
    }
    let mut dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|path| env::split_paths(&path).collect())
        .unwrap_or_default();
    let home = hermes_home();
    dirs.push(home.join("lsp").join("bin"));
    dirs.push(home.join("lsp").join("node_modules").join(".bin"));
    find_executable_in(name, &dirs)
}

/// Resolve the spawn command for a server, applying `lsp.servers.<id>.command`
/// overrides and built-in binary fallbacks.
pub fn spawn_command(server: &ServerDef, config: &ServerConfig) -> Option<Vec<String>> {
    if let Some(command) = &server.custom_command {
        let program = which(command.first()?);
        let program = program?;
        let mut out = vec![program.display().to_string()];
        out.extend(command.iter().skip(1).cloned());
        return Some(out);
    }
    let override_command = config
        .command
        .as_ref()
        .filter(|command| !command.is_empty());
    if let Some(override_command) = override_command {
        let first = &override_command[0];
        let expanded = expand_tilde(first);
        let path = if expanded.exists() {
            Some(expanded)
        } else {
            which(first)
        };
        if let Some(path) = path
            && is_executable_file(&path)
        {
            let mut out = vec![path.display().to_string()];
            if override_command.len() > 1 {
                out.extend(override_command.iter().skip(1).cloned());
                return Some(out);
            }
            if server.server_id == "pyright" {
                let stem = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .unwrap_or_default();
                if stem == "pyright"
                    && let Some(sibling) = sibling_langserver(&path)
                {
                    out[0] = sibling.display().to_string();
                }
            }
            out.extend(server.args.iter().cloned());
            return Some(out);
        }
    }
    for binary in &server.binaries {
        if let Some(path) = which(binary) {
            let path = if server.server_id == "pyright"
                && path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(|stem| stem == "pyright")
            {
                sibling_langserver(&path).unwrap_or(path)
            } else {
                path
            };
            let mut out = vec![path.display().to_string()];
            out.extend(server.args.iter().cloned());
            return Some(out);
        }
    }
    None
}

/// Resolve the spawn command for a server, using an injectable installer for the final
/// auto-install tier (config override -> PATH -> installer).
pub fn spawn_command_with_installer(
    server: &ServerDef,
    config: &ServerConfig,
    installer: &super::install::LspInstaller,
) -> Option<Vec<String>> {
    if let Some(command) = spawn_command(server, config) {
        return Some(command);
    }
    let key = super::install::recipe_key_for_server(&server.server_id);
    let bin = installer.try_install(&key)?;
    let mut path = PathBuf::from(&bin);
    if server.server_id == "pyright"
        && path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem == "pyright")
    {
        path = sibling_langserver(&path).unwrap_or(path);
    }
    let mut out = vec![path.display().to_string()];
    out.extend(server.args.iter().cloned());
    Some(out)
}

fn sibling_langserver(path: &Path) -> Option<PathBuf> {
    let stem = path.file_stem().and_then(|stem| stem.to_str())?;
    if stem != "pyright" {
        return None;
    }
    let suffix = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{ext}"))
        .unwrap_or_default();
    let sibling = path.with_file_name(format!("pyright-langserver{suffix}"));
    sibling.exists().then_some(sibling)
}

pub fn init_options_map(server: &ServerDef, config: &ServerConfig) -> JsonMap<String, Value> {
    let mut merged = match &server.base_init {
        Value::Object(map) => map.clone(),
        _ => JsonMap::new(),
    };
    if let Some(override_init) = &config.init_options
        && let Value::Object(map) = override_init
    {
        for (key, value) in map {
            merged.insert(key.clone(), value.clone());
        }
    }
    merged
}

pub fn default_deny_init(server: &ServerDef, trusted: bool) -> Option<(Value, Option<Value>)> {
    // Returns (base_init_for_trust, untrusted_init_override). The caller adds
    // the config override on top.
    if !trusted && let Some(untrusted) = &server.untrusted_init {
        return Some((untrusted.clone(), None));
    }
    Some((server.base_init.clone(), None))
}

pub fn read_server_config_source(path: &Path) -> Option<String> {
    if path.is_file() {
        fs::read_to_string(path).ok()
    } else {
        None
    }
}
