//! Auto-installation of LSP server binaries (`agent/lsp/install.py`).
//!
//! Installs go to a Hermes-owned staging dir, `<HERMES_HOME>/lsp/bin/`, so the user's global
//! toolchain stays untouched. Strategies: `auto` (install with the best available package
//! manager), `manual` / `off` (probe only; a missing binary skips the server). Every failure
//! path returns `None` so the tool layer falls back to its in-process syntax checker.
//!
//! The module is split into an injectable [`CommandRunner`] and [`InstallEnv`] (search dirs,
//! process environment, home, platform) so tests and embedders can drive every strategy,
//! package-manager selection and Windows resolution tier deterministically without network.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::managed_node;

pub const TYPESCRIPT_SDK_PKG: &str = "typescript@6.0.3";
pub const NPM_INSTALL_TIMEOUT: Duration = Duration::from_secs(300);
pub const GO_INSTALL_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InstallRecipe {
    pub key: &'static str,
    pub strategy: &'static str,
    pub pkg: &'static str,
    pub bin: &'static str,
    pub extra_pkgs: &'static [&'static str],
}

const TS_SDK: &[&str] = &[TYPESCRIPT_SDK_PKG];
const NO_EXTRA: &[&str] = &[];

/// Every installer spec pins an exact version (upstream `INSTALL_RECIPES`).
pub const INSTALL_RECIPES: &[InstallRecipe] = &[
    InstallRecipe {
        key: "pyright",
        strategy: "npm",
        pkg: "pyright@1.1.414",
        bin: "pyright-langserver",
        extra_pkgs: NO_EXTRA,
    },
    InstallRecipe {
        key: "typescript-language-server",
        strategy: "npm",
        pkg: "typescript-language-server@6.0.2",
        bin: "typescript-language-server",
        extra_pkgs: TS_SDK,
    },
    InstallRecipe {
        key: "@vue/language-server",
        strategy: "npm",
        pkg: "@vue/language-server@2.2.12",
        bin: "vue-language-server",
        extra_pkgs: TS_SDK,
    },
    InstallRecipe {
        key: "svelte-language-server",
        strategy: "npm",
        pkg: "svelte-language-server@0.18.5",
        bin: "svelteserver",
        extra_pkgs: NO_EXTRA,
    },
    InstallRecipe {
        key: "@astrojs/language-server",
        strategy: "npm",
        pkg: "@astrojs/language-server@2.17.3",
        bin: "astro-ls",
        extra_pkgs: NO_EXTRA,
    },
    InstallRecipe {
        key: "yaml-language-server",
        strategy: "npm",
        pkg: "yaml-language-server@2.0.0",
        bin: "yaml-language-server",
        extra_pkgs: NO_EXTRA,
    },
    InstallRecipe {
        key: "bash-language-server",
        strategy: "npm",
        pkg: "bash-language-server@5.8.1",
        bin: "bash-language-server",
        extra_pkgs: NO_EXTRA,
    },
    InstallRecipe {
        key: "intelephense",
        strategy: "npm",
        pkg: "intelephense@1.18.5",
        bin: "intelephense",
        extra_pkgs: NO_EXTRA,
    },
    InstallRecipe {
        key: "dockerfile-language-server-nodejs",
        strategy: "npm",
        pkg: "dockerfile-language-server-nodejs@0.15.0",
        bin: "docker-langserver",
        extra_pkgs: NO_EXTRA,
    },
    InstallRecipe {
        key: "gopls",
        strategy: "go",
        pkg: "golang.org/x/tools/gopls@v0.24.0",
        bin: "gopls",
        extra_pkgs: NO_EXTRA,
    },
    InstallRecipe {
        key: "rust-analyzer",
        strategy: "manual",
        pkg: "",
        bin: "rust-analyzer",
        extra_pkgs: NO_EXTRA,
    },
    InstallRecipe {
        key: "clangd",
        strategy: "manual",
        pkg: "",
        bin: "clangd",
        extra_pkgs: NO_EXTRA,
    },
    InstallRecipe {
        key: "lua-language-server",
        strategy: "manual",
        pkg: "",
        bin: "lua-language-server",
        extra_pkgs: NO_EXTRA,
    },
    InstallRecipe {
        key: "laravel-lsp",
        strategy: "manual",
        pkg: "",
        bin: "laravel-lsp",
        extra_pkgs: NO_EXTRA,
    },
    InstallRecipe {
        key: "powershell",
        strategy: "manual",
        pkg: "",
        bin: "pwsh",
        extra_pkgs: NO_EXTRA,
    },
];

const RECIPE_ALIASES: &[(&str, &str)] = &[
    ("vue-language-server", "@vue/language-server"),
    ("astro-language-server", "@astrojs/language-server"),
    ("dockerfile-ls", "dockerfile-language-server-nodejs"),
    ("typescript", "typescript-language-server"),
];

/// Registry server id -> install-recipe package key.
pub fn recipe_key_for_server(server_id: &str) -> String {
    RECIPE_ALIASES
        .iter()
        .find_map(|(alias, key)| (*alias == server_id).then_some(*key))
        .unwrap_or(server_id)
        .to_owned()
}

pub fn recipe_for(key: &str) -> Option<&'static InstallRecipe> {
    INSTALL_RECIPES.iter().find(|recipe| recipe.key == key)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallStrategy {
    Auto,
    Manual,
    Off,
}

impl InstallStrategy {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            "manual" => Self::Manual,
            _ => Self::Off,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodePackageManager {
    Npm,
    Pnpm,
    Yarn,
}

impl NodePackageManager {
    /// Fail closed on unknown values: a typo must not silently bypass a pnpm/yarn policy by
    /// running npm.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "npm" => Some(Self::Npm),
            "pnpm" => Some(Self::Pnpm),
            "yarn" => Some(Self::Yarn),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Npm => "npm",
            Self::Pnpm => "pnpm",
            Self::Yarn => "yarn",
        }
    }

    fn install_args(self, staging: &Path) -> Vec<String> {
        match self {
            Self::Npm => vec![
                "install".into(),
                "--prefix".into(),
                staging.display().to_string(),
                "--silent".into(),
                "--no-fund".into(),
                "--no-audit".into(),
            ],
            Self::Pnpm => vec!["add".into(), "--dir".into(), staging.display().to_string()],
            Self::Yarn => vec!["--cwd".into(), staging.display().to_string(), "add".into()],
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub error: Option<String>,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        self.error.is_none() && !self.timed_out && self.code == Some(0)
    }

    pub fn detail(&self) -> String {
        let text = if self.stderr.trim().is_empty() {
            self.stdout.trim()
        } else {
            self.stderr.trim()
        };
        text.chars().take(500).collect()
    }
}

/// Injectable install subprocess runner.
pub trait CommandRunner: Send + Sync {
    fn run(
        &self,
        program: &str,
        args: &[String],
        env: &[(String, String)],
        timeout: Duration,
    ) -> CommandOutput;
}

#[derive(Default)]
pub struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        env_overrides: &[(String, String)],
        timeout: Duration,
    ) -> CommandOutput {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(path) = env_overrides
            .iter()
            .rev()
            .find(|(key, _)| key == "PATH")
            .map(|(_, value)| value)
        {
            command.env("PATH", path);
        }
        for (key, value) in env_overrides {
            if key != "PATH" {
                command.env(key, value);
            }
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return CommandOutput {
                    error: Some(error.to_string()),
                    ..CommandOutput::default()
                };
            }
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let read_pipe = |pipe: Option<Box<dyn std::io::Read + Send>>| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                if let Some(mut pipe) = pipe {
                    let _ = std::io::Read::read_to_end(&mut pipe, &mut buf);
                }
                String::from_utf8_lossy(&buf).into_owned()
            })
        };
        let stdout_reader =
            read_pipe(stdout.map(|pipe| Box::new(pipe) as Box<dyn std::io::Read + Send>));
        let stderr_reader =
            read_pipe(stderr.map(|pipe| Box::new(pipe) as Box<dyn std::io::Read + Send>));
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => {
                    let _ = child.kill();
                    break None;
                }
            }
        };
        let stdout = stdout_reader.join().unwrap_or_default();
        let stderr = stderr_reader.join().unwrap_or_default();
        CommandOutput {
            code: status.and_then(|status| status.code()),
            stdout,
            stderr,
            timed_out: status.is_none(),
            error: None,
        }
    }
}

/// Injectable environment for binary lookup and install commands.
#[derive(Clone, Debug)]
pub struct InstallEnv {
    pub home: PathBuf,
    pub path_dirs: Vec<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub is_windows: bool,
    pub install_strategy: InstallStrategy,
    pub package_manager: String,
}

impl InstallEnv {
    pub fn for_home(home: impl Into<PathBuf>) -> Self {
        let env: BTreeMap<String, String> = std::env::vars().collect();
        let path = env
            .get("PATH")
            .map(|value| std::env::split_paths(value).collect())
            .unwrap_or_default();
        Self {
            home: home.into(),
            path_dirs: path,
            env,
            is_windows: cfg!(windows),
            install_strategy: InstallStrategy::Auto,
            package_manager: "npm".to_owned(),
        }
    }

    pub fn from_lsp_config(
        home: impl Into<PathBuf>,
        install_strategy: &str,
        package_manager: &str,
    ) -> Self {
        let mut env = Self::for_home(home);
        env.install_strategy = InstallStrategy::parse(install_strategy);
        env.package_manager = package_manager.to_owned();
        env
    }

    pub fn with_path_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.path_dirs = dirs;
        self
    }

    pub fn with_windows(mut self, is_windows: bool) -> Self {
        self.is_windows = is_windows;
        self
    }

    pub fn with_env(mut self, key: &str, value: &str) -> Self {
        self.env.insert(key.to_owned(), value.to_owned());
        self
    }

    pub fn with_strategy(mut self, strategy: InstallStrategy) -> Self {
        self.install_strategy = strategy;
        self
    }

    pub fn with_package_manager(mut self, manager: &str) -> Self {
        self.package_manager = manager.to_owned();
        self
    }

    fn managed_store(&self) -> PathBuf {
        if let Some(runtime) = self
            .env
            .get("HERMES_RUNTIME_DIR")
            .filter(|value| !value.is_empty())
        {
            return PathBuf::from(runtime);
        }
        self.home.join("tools")
    }

    fn managed_node_dirs(&self) -> Vec<PathBuf> {
        managed_node::managed_node_dirs_in(&self.managed_store())
    }
}

/// Platform-native executable candidates for a staged binary, most runnable first.
pub fn native_binary_candidates(base: &Path, is_windows: bool) -> Vec<PathBuf> {
    if !is_windows {
        return vec![base.to_path_buf()];
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for suffix in [".cmd", ".exe", ".bat", ""] {
        let candidate = PathBuf::from(format!("{}{suffix}", base.display()));
        if seen.insert(candidate.to_string_lossy().to_ascii_lowercase()) {
            out.push(candidate);
        }
    }
    out
}

fn executable_file(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        true
    }
}

pub struct LspInstaller {
    env: InstallEnv,
    runner: Arc<dyn CommandRunner>,
    results: Mutex<HashMap<String, Option<String>>>,
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl LspInstaller {
    pub fn new(env: InstallEnv) -> Self {
        Self::with_runner(env, Arc::new(SystemCommandRunner))
    }

    pub fn with_runner(env: InstallEnv, runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            env,
            runner,
            results: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn env(&self) -> &InstallEnv {
        &self.env
    }

    pub fn bin_dir(&self) -> PathBuf {
        self.env.home.join("lsp").join("bin")
    }

    fn ensure_bin_dir(&self) -> Option<PathBuf> {
        let dir = self.bin_dir();
        fs::create_dir_all(&dir).ok()?;
        Some(dir)
    }

    fn npm_bin_dir(&self) -> PathBuf {
        self.env.home.join("lsp").join("node_modules").join(".bin")
    }

    fn which(&self, name: &str) -> Option<PathBuf> {
        let expanded = super::workspace::expand_tilde(name);
        if name.contains('/') || name.contains('\\') || expanded.is_absolute() {
            return executable_file(&expanded).then_some(expanded);
        }
        let suffixes: &[&str] = if self.env.is_windows {
            &[".cmd", ".exe", ".bat", ""]
        } else {
            &[""]
        };
        for dir in &self.env.path_dirs {
            for suffix in suffixes {
                let candidate = dir.join(format!("{name}{suffix}"));
                if executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
        None
    }

    /// Probe the staging dir (+ npm's bin dir on Windows) then PATH for `name`.
    pub fn existing_binary(&self, name: &str) -> Option<String> {
        let mut bases = vec![self.bin_dir().join(name)];
        if self.env.is_windows {
            bases.push(self.npm_bin_dir().join(name));
        }
        for base in &bases {
            for candidate in native_binary_candidates(base, self.env.is_windows) {
                if executable_file(&candidate) {
                    return Some(candidate.display().to_string());
                }
            }
        }
        self.which(name).map(|path| path.display().to_string())
    }

    pub fn existing_binary_for_server(&self, server_id: &str) -> Option<String> {
        let key = recipe_key_for_server(server_id);
        let bin = recipe_for(&key).map_or(server_id, |recipe| recipe.bin);
        self.existing_binary(bin)
    }

    /// `detect_status`: `installed`, `missing`, or `manual-only` (spawns nothing).
    pub fn detect_status(&self, pkg: &str) -> &'static str {
        let key = if RECIPE_ALIASES.iter().any(|(_, recipe)| *recipe == pkg) {
            pkg.to_owned()
        } else {
            recipe_key_for_server(pkg)
        };
        let recipe = recipe_for(&key);
        let bin = recipe.map_or(pkg, |recipe| recipe.bin);
        if self.existing_binary(bin).is_some() {
            return "installed";
        }
        if recipe.is_some_and(|recipe| recipe.strategy == "manual") {
            "manual-only"
        } else {
            "missing"
        }
    }

    fn find_node_executable(&self, manager: NodePackageManager) -> Option<PathBuf> {
        let name = manager.name();
        if manager == NodePackageManager::Npm {
            // npm is Hermes's own PM-managed copy, never the user's PATH copy.
            let dirs = self.env.managed_node_dirs();
            if let Some(path) = super::servers::find_executable_in(name, &dirs) {
                return Some(path);
            }
        }
        self.which(name)
    }

    /// Try to install `pkg`; returns the binary path or `None`. Only `auto` installs;
    /// `manual`/`off` just probe for an existing binary. Results are cached per package.
    pub fn try_install(&self, pkg: &str) -> Option<String> {
        let key = if recipe_for(pkg).is_some() {
            pkg.to_owned()
        } else {
            recipe_key_for_server(pkg)
        };
        if self.env.install_strategy != InstallStrategy::Auto {
            let recipe = recipe_for(&key);
            return self.existing_binary(recipe.map_or(pkg, |recipe| recipe.bin));
        }
        if let Some(cached) = self
            .results
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned()
        {
            return cached;
        }
        let lock = Arc::clone(
            self.locks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        );
        let _guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = self
            .results
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned()
        {
            return cached;
        }
        let result = self.do_install(&key);
        self.results
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, result.clone());
        result
    }

    fn do_install(&self, key: &str) -> Option<String> {
        let Some(recipe) = recipe_for(key) else {
            return self.which(key).map(|path| path.display().to_string());
        };
        if let Some(existing) = self.existing_binary(recipe.bin) {
            return Some(existing);
        }
        match recipe.strategy {
            "manual" => None,
            "npm" => self.install_npm(recipe),
            "go" => self.install_go(recipe),
            _ => None,
        }
    }

    fn install_npm(&self, recipe: &InstallRecipe) -> Option<String> {
        let manager = NodePackageManager::parse(&self.env.package_manager)?;
        let program = self.find_node_executable(manager)?;
        let staging = self.env.home.join("lsp");
        fs::create_dir_all(&staging).ok()?;
        let mut args = manager.install_args(&staging);
        args.push(recipe.pkg.to_owned());
        args.extend(recipe.extra_pkgs.iter().map(|pkg| (*pkg).to_owned()));
        let env = self.install_env(program.parent());
        let output = self.runner.run(
            &program.display().to_string(),
            &args,
            &env,
            NPM_INSTALL_TIMEOUT,
        );
        if !output.success() {
            return None;
        }
        let bin_base = staging.join("node_modules").join(".bin").join(recipe.bin);
        let found = native_binary_candidates(&bin_base, self.env.is_windows)
            .into_iter()
            .find(|candidate| executable_file(candidate))?;
        if self.env.is_windows
            && matches!(
                found
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("cmd" | "bat")
            )
        {
            // npm's Windows wrappers resolve their payload via %~dp0\..\<pkg>, so a copy or
            // symlink in lsp/bin/ points at nothing; use them where npm put them.
            return Some(found.display().to_string());
        }
        Some(self.link_into_bin(&found))
    }

    fn install_go(&self, recipe: &InstallRecipe) -> Option<String> {
        let program = self.which("go")?;
        let staging = self.ensure_bin_dir()?;
        let mut env = self.install_env(program.parent());
        env.push(("GOBIN".to_owned(), staging.display().to_string()));
        let args = vec!["install".to_owned(), recipe.pkg.to_owned()];
        let output = self.runner.run(
            &program.display().to_string(),
            &args,
            &env,
            GO_INSTALL_TIMEOUT,
        );
        if !output.success() {
            return None;
        }
        let base = staging.join(recipe.bin);
        let found = native_binary_candidates(&base, self.env.is_windows)
            .into_iter()
            .find(|candidate| executable_file(candidate))?;
        Some(found.display().to_string())
    }

    fn install_env(&self, program_dir: Option<&Path>) -> Vec<(String, String)> {
        let mut env: Vec<(String, String)> = self
            .env
            .env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let mut path_dirs: Vec<String> = self
            .env
            .managed_node_dirs()
            .iter()
            .map(|dir| dir.display().to_string())
            .collect();
        if let Some(dir) = program_dir {
            let text = dir.display().to_string();
            if !path_dirs.contains(&text) {
                path_dirs.push(text);
            }
        }
        if !path_dirs.is_empty() {
            let sep = if self.env.is_windows { ';' } else { ':' };
            let existing = self.env.env.get("PATH").cloned().unwrap_or_default();
            if !existing.is_empty() {
                path_dirs.push(existing);
            }
            env.retain(|(key, _)| key != "PATH");
            env.push(("PATH".to_owned(), path_dirs.join(&sep.to_string())));
        }
        env.push(("NO_COLOR".to_owned(), "1".to_owned()));
        env
    }

    fn link_into_bin(&self, target: &Path) -> String {
        let Some(bin_dir) = self.ensure_bin_dir() else {
            return target.display().to_string();
        };
        let Some(name) = target.file_name() else {
            return target.display().to_string();
        };
        let link = bin_dir.join(name);
        if link.exists() {
            return link.display().to_string();
        }
        #[cfg(unix)]
        {
            if std::os::unix::fs::symlink(target, &link).is_ok() {
                return link.display().to_string();
            }
        }
        if fs::copy(target, &link).is_ok() {
            return link.display().to_string();
        }
        target.display().to_string()
    }

    /// Node executable selection tiers: managed PM Node dirs, configured PATH dirs, then
    /// `program_dir` when provided. Returns `None` when no executable exists.
    pub fn node_executable(&self, name: &str, program_dir: Option<&Path>) -> Option<PathBuf> {
        let dirs = self.env.managed_node_dirs();
        if let Some(found) = super::servers::find_executable_in(name, &dirs) {
            return Some(found);
        }
        if let Some(found) = self.which(name) {
            return Some(found);
        }
        let dir = program_dir?;
        for candidate in super::servers::candidate_names_for(name, self.env.is_windows) {
            let path = dir.join(candidate);
            if executable_file(&path) {
                return Some(path);
            }
        }
        None
    }
}

impl LspInstaller {
    /// Build a child environment map for a managed Node tool subprocess (PATH prefixed with
    /// managed Node/npm dirs, existing PATH preserved).
    pub fn node_env(&self) -> HashMap<String, String> {
        let dirs = self.env.managed_node_dirs();
        let mut env_map: HashMap<String, String> = if self.env.env.is_empty() {
            std::env::vars().collect()
        } else {
            self.env
                .env
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        };
        if !dirs.is_empty() {
            let sep = if self.env.is_windows { ';' } else { ':' };
            let mut path_dirs: Vec<String> =
                dirs.iter().map(|dir| dir.display().to_string()).collect();
            if let Some(existing) = env_map.get("PATH").filter(|value| !value.is_empty()) {
                path_dirs.push(existing.clone());
            }
            env_map.insert("PATH".to_owned(), path_dirs.join(&sep.to_string()));
        }
        env_map
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type RunCall = (String, Vec<String>, Vec<(String, String)>);

    struct RecordingRunner {
        output: Mutex<CommandOutput>,
        calls: Mutex<Vec<RunCall>>,
        calls_count: AtomicUsize,
    }

    impl RecordingRunner {
        fn new(output: CommandOutput) -> Arc<Self> {
            Arc::new(Self {
                output: Mutex::new(output),
                calls: Mutex::new(Vec::new()),
                calls_count: AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> Vec<RunCall> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CommandRunner for RecordingRunner {
        fn run(
            &self,
            program: &str,
            args: &[String],
            env: &[(String, String)],
            _timeout: Duration,
        ) -> CommandOutput {
            self.calls_count.fetch_add(1, Ordering::SeqCst);
            self.calls
                .lock()
                .unwrap()
                .push((program.to_owned(), args.to_vec(), env.to_vec()));
            self.output.lock().unwrap().clone()
        }
    }

    fn ok() -> CommandOutput {
        CommandOutput {
            code: Some(0),
            ..CommandOutput::default()
        }
    }

    fn write_exe(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn recipe_registry_pins_versions_and_aliases() {
        assert_eq!(
            recipe_key_for_server("typescript"),
            "typescript-language-server"
        );
        assert_eq!(
            recipe_key_for_server("vue-language-server"),
            "@vue/language-server"
        );
        let ts = recipe_for("typescript-language-server").unwrap();
        assert_eq!(ts.pkg, "typescript-language-server@6.0.2");
        assert_eq!(ts.extra_pkgs, &[TYPESCRIPT_SDK_PKG]);
        let manual = detect_strategy("rust-analyzer");
        assert_eq!(manual, "manual");
        assert_eq!(
            NodePackageManager::parse("PNPM "),
            Some(NodePackageManager::Pnpm)
        );
        assert_eq!(NodePackageManager::parse("bun"), None);
    }

    fn detect_strategy(key: &str) -> &'static str {
        recipe_for(key).unwrap().strategy
    }

    #[test]
    fn manual_and_off_strategies_only_probe() {
        let dir = tempfile::tempdir().unwrap();
        let runner = RecordingRunner::new(ok());
        let bin_dir = dir.path().join("lsp/bin");
        write_exe(&bin_dir.join("pyright-langserver"));
        let env = InstallEnv::for_home(dir.path())
            .with_strategy(InstallStrategy::Manual)
            .with_path_dirs(vec![bin_dir.clone()]);
        let installer = LspInstaller::with_runner(env, runner.clone());
        assert_eq!(installer.detect_status("pyright"), "installed");
        assert!(installer.try_install("pyright").is_some());
        assert!(runner.calls().is_empty());

        let empty_home = tempfile::tempdir().unwrap();
        let env = InstallEnv::for_home(empty_home.path())
            .with_strategy(InstallStrategy::Off)
            .with_path_dirs(vec![])
            .with_windows(false);
        let installer = LspInstaller::with_runner(env, runner.clone());
        assert_eq!(installer.detect_status("pyright"), "missing");
        assert!(installer.try_install("pyright").is_none());
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn npm_install_uses_managed_npm_and_links_staged_binary() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let npm = home.join("tools/npm/bin/npm");
        write_exe(&npm);
        let facts = serde_json::json!({
            "packages": {"npm": {"env": {"PATH": "{{store}}/npm/bin"}}}
        });
        fs::create_dir_all(home.join("tools")).unwrap();
        fs::write(home.join("tools/facts.json"), facts.to_string()).unwrap();

        let runner = RecordingRunner::new(ok());
        let env = InstallEnv::for_home(home)
            .with_path_dirs(Vec::new())
            .with_windows(false)
            .with_strategy(InstallStrategy::Auto)
            .with_package_manager("npm");
        let installer = LspInstaller::with_runner(env, runner.clone());
        // The install callback creates the staged binary like npm would.
        struct StagingRunner {
            home: PathBuf,
        }
        impl CommandRunner for StagingRunner {
            fn run(
                &self,
                _program: &str,
                args: &[String],
                _env: &[(String, String)],
                _timeout: Duration,
            ) -> CommandOutput {
                assert!(args.contains(&"pyright@1.1.414".to_owned()));
                write_exe(&self.home.join("lsp/node_modules/.bin/pyright-langserver"));
                ok()
            }
        }
        let installer = LspInstaller::with_runner(
            installer.env().clone(),
            Arc::new(StagingRunner {
                home: home.to_path_buf(),
            }),
        );
        let linked = installer.try_install("pyright").unwrap();
        assert!(
            linked
                .replace('\\', "/")
                .ends_with("lsp/bin/pyright-langserver"),
            "{linked}"
        );
        assert!(Path::new(&linked).exists());
        // Cached result: a second call does not spawn again.
        assert_eq!(
            installer.try_install("pyright").as_deref(),
            Some(linked.as_str())
        );
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn pnpm_is_never_silently_replaced_by_npm() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let npm = home.join("tools/npm/bin/npm");
        write_exe(&npm);
        fs::create_dir_all(home.join("tools")).unwrap();
        fs::write(
            home.join("tools/facts.json"),
            serde_json::json!({"packages": {"npm": {"env": {"PATH": "{{store}}/npm/bin"}}}})
                .to_string(),
        )
        .unwrap();
        let runner = RecordingRunner::new(ok());
        let env = InstallEnv::for_home(home)
            .with_path_dirs(Vec::new())
            .with_strategy(InstallStrategy::Auto)
            .with_package_manager("pnpm");
        let installer = LspInstaller::with_runner(env, runner.clone());
        assert!(installer.try_install("pyright").is_none());
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn windows_staging_prefers_wrapper_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("lsp/bin");
        write_exe(&bin_dir.join("pyright-langserver.cmd"));
        write_exe(&bin_dir.join("pyright-langserver"));
        let env = InstallEnv::for_home(dir.path())
            .with_windows(true)
            .with_strategy(InstallStrategy::Manual)
            .with_path_dirs(Vec::new());
        let installer = LspInstaller::with_runner(env, Arc::new(SystemCommandRunner));
        let found = installer.existing_binary("pyright-langserver").unwrap();
        assert!(found.ends_with("pyright-langserver.cmd"), "{found}");
    }

    #[test]
    fn go_install_uses_staging_gobin_and_finds_binary() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let go = home.join("bin/go");
        write_exe(&go);
        struct GoRunner;
        impl CommandRunner for GoRunner {
            fn run(
                &self,
                program: &str,
                args: &[String],
                env: &[(String, String)],
                _timeout: Duration,
            ) -> CommandOutput {
                assert!(program.replace('\\', "/").ends_with("/bin/go"), "{program}");
                assert_eq!(
                    args,
                    &[
                        "install".to_owned(),
                        "golang.org/x/tools/gopls@v0.24.0".to_owned()
                    ]
                );
                let gobin = env
                    .iter()
                    .find(|(key, _)| key == "GOBIN")
                    .map(|(_, value)| value.clone())
                    .unwrap();
                write_exe(&Path::new(&gobin).join("gopls"));
                ok()
            }
        }
        let env = InstallEnv::for_home(home)
            .with_path_dirs(vec![home.join("bin")])
            .with_windows(false)
            .with_strategy(InstallStrategy::Auto);
        let installer = LspInstaller::with_runner(env, Arc::new(GoRunner));
        let path = installer.try_install("gopls").unwrap();
        assert!(path.replace('\\', "/").ends_with("lsp/bin/gopls"), "{path}");
    }

    #[test]
    fn node_selection_prefers_managed_node_over_path() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let managed = home.join("tools/node/bin/node");
        write_exe(&managed);
        let user = home.join("userbin/node");
        write_exe(&user);
        fs::create_dir_all(home.join("tools")).unwrap();
        fs::write(
            home.join("tools/facts.json"),
            serde_json::json!({"packages": {"node": {"entry": "node", "env": {"PATH": "{{store}}/node/bin"}}}})
                .to_string(),
        )
        .unwrap();
        let env = InstallEnv::for_home(home)
            .with_path_dirs(vec![home.join("userbin")])
            .with_windows(false)
            .with_strategy(InstallStrategy::Manual);
        let installer = LspInstaller::with_runner(env, Arc::new(SystemCommandRunner));
        let chosen = installer.node_executable("node", None).unwrap();
        assert_eq!(chosen, managed);
        let env_map = installer.node_env();
        let path_value = env_map.get("PATH").unwrap();
        assert!(path_value.contains("node/bin"), "{path_value}");
    }
}
