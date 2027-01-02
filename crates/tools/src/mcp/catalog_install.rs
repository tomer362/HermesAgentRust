//! Git-bootstrap installation for optional-MCP catalog entries.
//!
//! Bounded port of upstream `hermes_cli/mcp_catalog.py` (`_install_root`, `_do_git_install`,
//! `_run_bootstrap`): clone the manifest repository into `<profile>/mcp-installs/<entry>`, pin
//! the manifest ref (fast `--branch` clone for branches/tags, full clone + checkout for
//! SHA-shaped refs or when the fast path fails), and run the declared bootstrap commands in the
//! checkout. Every subprocess/filesystem effect sits behind the injectable
//! [`CatalogInstallSeam`] so tests run offline without spawning git or a shell.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::catalog::{CatalogEntry, CatalogError};
use super::content::sanitize_error;
use super::oauth::redact_url;

pub const MCP_INSTALLS_DIR: &str = "mcp-installs";
/// Bounded diagnostic capture per stream; a noisy git/bootstrap child cannot bloat errors.
const MAX_OUTPUT_CHARS: usize = 4096;

/// Result of one git/bootstrap subprocess invocation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandOutcome {
    pub success: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Injectable git/bootstrap/fs seam for catalog installs.
///
/// The default method implementations cover local filesystem setup/cleanup against temporary
/// profiles; tests/embedders override [`Self::resolve_git`], [`Self::run_git`] and
/// [`Self::run_bootstrap`] to stay fully deterministic and offline.
pub trait CatalogInstallSeam: Send + Sync {
    /// Resolve the `git` executable, or `None` when it is not on PATH.
    fn resolve_git(&self) -> Option<PathBuf>;
    /// Run `git` with *args* (no executable prefix) in the non-interactive environment.
    fn run_git(&self, git: &Path, args: &[String]) -> Result<CommandOutcome, String>;
    /// Run one manifest bootstrap command through the platform shell with *cwd* as the working
    /// directory.
    fn run_bootstrap(&self, cwd: &Path, command: &str) -> Result<CommandOutcome, String>;

    fn ensure_dir(&self, path: &Path) -> Result<(), String> {
        std::fs::create_dir_all(path).map_err(|error| error.to_string())
    }

    fn path_exists(&self, path: &Path) -> bool {
        path.exists()
    }

    /// Remove an existing checkout (fresh checkout on every install); read-only git object files
    /// are made writable before retrying.
    fn remove_dir_all(&self, path: &Path) -> Result<(), String> {
        remove_dir_all_force(path).map_err(|error| error.to_string())
    }
}

/// Production seam: resolves `git` on PATH, runs subprocesses with stdin closed and git's
/// non-interactive configuration isolated, and shells bootstrap steps.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemCatalogInstallSeam;

impl SystemCatalogInstallSeam {
    pub fn new() -> Self {
        Self
    }
}

fn executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
    }
}

/// Find an executable on PATH (cross-platform; Windows also tries PATHEXT-style suffixes).
pub fn find_executable(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        if directory.as_os_str().is_empty() {
            continue;
        }
        let candidate = directory.join(name);
        if executable(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let extensions =
                std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
            for extension in extensions
                .split(';')
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                let candidate = directory.join(format!("{name}{extension}"));
                if executable(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Neutralize interactive prompts, hooks, pagers and inherited repository pointers so a
/// hostile/broken remote fails fast instead of hanging on a credential prompt.
fn apply_noninteractive_git_env(command: &mut Command) {
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_ASKPASS",
        "SSH_ASKPASS",
    ] {
        command.env_remove(key);
    }
    let devnull = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let overrides = [
        ("credential.helper", ""),
        ("core.askPass", ""),
        ("core.fsmonitor", "false"),
        ("core.untrackedCache", "false"),
        ("core.hooksPath", devnull),
        ("core.pager", "cat"),
        ("core.editor", "true"),
        ("sequence.editor", "true"),
        ("diff.external", ""),
        ("core.sshCommand", "ssh -o BatchMode=yes"),
    ];
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "Never")
        .env("GIT_CONFIG_GLOBAL", devnull)
        .env("GIT_CONFIG_SYSTEM", devnull)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .env("GIT_EDITOR", "true")
        .env("GIT_CONFIG_COUNT", overrides.len().to_string());
    for (index, (key, value)) in overrides.iter().enumerate() {
        command.env(format!("GIT_CONFIG_KEY_{index}"), key);
        command.env(format!("GIT_CONFIG_VALUE_{index}"), value);
    }
}

fn bounded_output(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .take(MAX_OUTPUT_CHARS)
        .collect()
}

fn run_command(mut command: Command) -> Result<CommandOutcome, String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = command
        .output()
        .map_err(|error| format!("failed to launch subprocess: {error}"))?;
    Ok(CommandOutcome {
        success: output.status.success(),
        exit_code: output.status.code(),
        stdout: bounded_output(&output.stdout),
        stderr: bounded_output(&output.stderr),
    })
}

#[cfg(unix)]
fn shell_command(command: &str) -> Command {
    let mut child = Command::new("sh");
    child.arg("-c").arg(command);
    child
}

#[cfg(windows)]
fn shell_command(command: &str) -> Command {
    let mut child = Command::new("cmd");
    child.arg("/C").arg(command);
    child
}

impl CatalogInstallSeam for SystemCatalogInstallSeam {
    fn resolve_git(&self) -> Option<PathBuf> {
        find_executable("git")
    }

    fn run_git(&self, git: &Path, args: &[String]) -> Result<CommandOutcome, String> {
        let mut command = Command::new(git);
        command.args(args);
        apply_noninteractive_git_env(&mut command);
        run_command(command)
    }

    fn run_bootstrap(&self, cwd: &Path, command: &str) -> Result<CommandOutcome, String> {
        let mut child = shell_command(command);
        child.current_dir(cwd);
        run_command(child)
    }
}

fn remove_dir_all_force(path: &Path) -> std::io::Result<()> {
    if std::fs::remove_dir_all(path).is_ok() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        fn make_writable(path: &Path) {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(metadata) = std::fs::symlink_metadata(path) {
                let mut permissions = metadata.permissions();
                permissions.set_mode(permissions.mode() | 0o700);
                let _ = std::fs::set_permissions(path, permissions);
                if metadata.is_dir()
                    && let Ok(entries) = std::fs::read_dir(path)
                {
                    for entry in entries.flatten() {
                        make_writable(&entry.path());
                    }
                }
            }
        }
        make_writable(path);
    }
    #[cfg(windows)]
    {
        fn clear(path: &Path) {
            if let Ok(metadata) = std::fs::symlink_metadata(path) {
                let mut permissions = metadata.permissions();
                #[allow(
                    clippy::permissions_set_readonly_false,
                    reason = "Windows-only; clearing the read-only attribute is intentional"
                )]
                permissions.set_readonly(false);
                let _ = std::fs::set_permissions(path, permissions);
                if metadata.is_dir()
                    && let Ok(entries) = std::fs::read_dir(path)
                {
                    for entry in entries.flatten() {
                        clear(&entry.path());
                    }
                }
            }
        }
        clear(path);
    }
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Root directory holding git-bootstrapped catalog installs for one profile.
pub fn install_root(profile_root: &Path) -> PathBuf {
    profile_root.join(MCP_INSTALLS_DIR)
}

/// Checkout directory for one catalog entry.
pub fn install_dir(profile_root: &Path, entry_name: &str) -> PathBuf {
    install_root(profile_root).join(entry_name)
}

/// Upstream's SHA-shaped ref test (`[0-9a-f]{7,40}`): commit SHAs cannot be passed to
/// `git clone --branch`, so they take the full-clone + checkout path directly.
pub fn is_sha_ref(ref_name: &str) -> bool {
    let bytes = ref_name.as_bytes();
    (7..=40).contains(&bytes.len())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}

fn valid_entry_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn git_error(message: String, failure_class: &str, outcome: &CommandOutcome) -> CatalogError {
    let stderr = sanitize_error(outcome.stderr.trim());
    if stderr.is_empty() {
        CatalogError::with_failure_class(message, failure_class)
    } else {
        let detail: String = stderr.chars().take(512).collect();
        CatalogError::with_failure_class(format!("{message}: {detail}"), failure_class)
    }
}

/// Clone the entry's manifest repository into `<profile>/mcp-installs/<name>`, pin its ref and
/// run declared bootstrap commands. A fresh checkout replaces any previous install directory.
pub fn git_install_entry(
    profile_root: &Path,
    entry: &CatalogEntry,
    seam: &dyn CatalogInstallSeam,
) -> Result<PathBuf, CatalogError> {
    let Some(install) = entry.install.as_ref() else {
        return Err(CatalogError::with_failure_class(
            format!("catalog entry '{}' has no git install block", entry.name),
            "config_invalid",
        ));
    };
    if !valid_entry_name(&entry.name) {
        return Err(CatalogError::with_failure_class(
            format!("invalid catalog entry name '{}'", entry.name),
            "config_invalid",
        ));
    }
    let url = install.url.trim();
    let ref_name = install.ref_name.trim();
    if url.is_empty()
        || ref_name.is_empty()
        || url.chars().any(char::is_control)
        || ref_name.chars().any(char::is_control)
    {
        return Err(CatalogError::with_failure_class(
            format!(
                "{}: install.url and install.ref are required",
                entry.manifest_path.display()
            ),
            "config_invalid",
        ));
    }
    let display_url = redact_url(url);
    let git = seam.resolve_git().ok_or_else(|| {
        CatalogError::with_failure_class(
            "git is required to install this MCP but was not found on PATH",
            "git_missing",
        )
    })?;
    let root = install_root(profile_root);
    seam.ensure_dir(&root).map_err(|error| {
        CatalogError::with_failure_class(
            format!(
                "could not create MCP install directory {}: {error}",
                root.display()
            ),
            "clone_failed",
        )
    })?;
    let dest = root.join(&entry.name);
    if seam.path_exists(&dest) {
        // Fresh checkout each install — the manifest ref is the source of truth.
        seam.remove_dir_all(&dest).map_err(|error| {
            CatalogError::with_failure_class(
                format!(
                    "could not remove existing install at {}: {error}",
                    dest.display()
                ),
                "clone_failed",
            )
        })?;
    }
    let dest_arg = dest.to_string_lossy().into_owned();
    let mut full_clone = is_sha_ref(ref_name);
    if !full_clone {
        let outcome = seam
            .run_git(
                &git,
                &[
                    "clone".to_owned(),
                    "--depth".to_owned(),
                    "1".to_owned(),
                    "--branch".to_owned(),
                    ref_name.to_owned(),
                    url.to_owned(),
                    dest_arg.clone(),
                ],
            )
            .map_err(|error| {
                CatalogError::with_failure_class(
                    format!("git clone failed for {display_url}: {error}"),
                    "clone_failed",
                )
            })?;
        if !outcome.success {
            // Branch/tag form failed (e.g. ref deleted upstream): fall through to full clone.
            if seam.path_exists(&dest) {
                let _ = seam.remove_dir_all(&dest);
            }
            full_clone = true;
        }
    }
    if full_clone {
        let outcome = seam
            .run_git(
                &git,
                &["clone".to_owned(), url.to_owned(), dest_arg.clone()],
            )
            .map_err(|error| {
                CatalogError::with_failure_class(
                    format!("git clone failed for {display_url}: {error}"),
                    "clone_failed",
                )
            })?;
        if !outcome.success {
            return Err(git_error(
                format!("git clone failed for {display_url}"),
                "clone_failed",
                &outcome,
            ));
        }
        let outcome = seam
            .run_git(
                &git,
                &[
                    "-C".to_owned(),
                    dest_arg,
                    "checkout".to_owned(),
                    ref_name.to_owned(),
                ],
            )
            .map_err(|error| {
                CatalogError::with_failure_class(
                    format!("git checkout {ref_name} failed: {error}"),
                    "clone_failed",
                )
            })?;
        if !outcome.success {
            return Err(git_error(
                format!("git checkout {ref_name} failed"),
                "clone_failed",
                &outcome,
            ));
        }
    }
    for command in &install.bootstrap {
        let outcome = seam.run_bootstrap(&dest, command).map_err(|error| {
            CatalogError::with_failure_class(
                format!("bootstrap step failed: {command}: {error}"),
                "bootstrap_failed",
            )
        })?;
        if !outcome.success {
            let code = outcome
                .exit_code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "unknown".to_owned());
            return Err(CatalogError::with_failure_class(
                format!("bootstrap step failed (exit {code}): {command}"),
                "bootstrap_failed",
            ));
        }
    }
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::catalog::{AuthSpec, InstallSpec, ToolsSpec, TransportKind, TransportSpec};
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeSeam {
        git: Option<PathBuf>,
        git_calls: Mutex<Vec<Vec<String>>>,
        bootstrap_calls: Mutex<Vec<(PathBuf, String)>>,
        branch_clone_fails: bool,
        full_clone_fails: bool,
        checkout_fails: bool,
        bootstrap_fails: bool,
        removed: Mutex<Vec<PathBuf>>,
        created_marker: Mutex<Option<String>>,
    }

    impl FakeSeam {
        fn with_git() -> Self {
            Self {
                git: Some(PathBuf::from("/usr/bin/git")),
                ..Self::default()
            }
        }

        fn clone_creates(&self, args: &[String]) -> bool {
            args.first().is_some_and(|arg| arg == "clone")
        }
    }

    impl CatalogInstallSeam for FakeSeam {
        fn resolve_git(&self) -> Option<PathBuf> {
            self.git.clone()
        }

        fn run_git(&self, git: &Path, args: &[String]) -> Result<CommandOutcome, String> {
            assert_eq!(git, Path::new("/usr/bin/git"));
            self.git_calls.lock().unwrap().push(args.to_vec());
            if self.clone_creates(args) {
                let has_branch = args.iter().any(|arg| arg == "--branch");
                if (has_branch && self.branch_clone_fails) || (!has_branch && self.full_clone_fails)
                {
                    return Ok(CommandOutcome {
                        success: false,
                        exit_code: Some(128),
                        stdout: String::new(),
                        stderr: "fatal: remote ref missing".to_owned(),
                    });
                }
                let dest = PathBuf::from(args.last().unwrap());
                std::fs::create_dir_all(&dest).unwrap();
                let marker = self
                    .created_marker
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| "cloned".to_owned());
                std::fs::write(dest.join("checkout-marker"), &marker).unwrap();
            }
            if args.iter().any(|arg| arg == "checkout") && self.checkout_fails {
                return Ok(CommandOutcome {
                    success: false,
                    exit_code: Some(1),
                    stdout: String::new(),
                    stderr: "error: pathspec did not match".to_owned(),
                });
            }
            Ok(CommandOutcome {
                success: true,
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }

        fn run_bootstrap(&self, cwd: &Path, command: &str) -> Result<CommandOutcome, String> {
            self.bootstrap_calls
                .lock()
                .unwrap()
                .push((cwd.to_path_buf(), command.to_owned()));
            if self.bootstrap_fails {
                return Ok(CommandOutcome {
                    success: false,
                    exit_code: Some(7),
                    stdout: String::new(),
                    stderr: "boom".to_owned(),
                });
            }
            std::fs::write(cwd.join("bootstrapped"), command).unwrap();
            Ok(CommandOutcome {
                success: true,
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }

        fn remove_dir_all(&self, path: &Path) -> Result<(), String> {
            self.removed.lock().unwrap().push(path.to_path_buf());
            remove_dir_all_force(path).map_err(|error| error.to_string())
        }
    }

    fn entry(install: Option<InstallSpec>, command: &str) -> CatalogEntry {
        CatalogEntry {
            name: "demo".to_owned(),
            description: "Demo".to_owned(),
            source: String::new(),
            transport: TransportSpec {
                kind: TransportKind::Stdio,
                command: Some(command.to_owned()),
                args: Vec::new(),
                url: None,
                version: None,
                env: BTreeMap::new(),
            },
            auth: AuthSpec {
                kind: "none".to_owned(),
                env: Vec::new(),
                provider: None,
                scopes: Vec::new(),
                env_var: None,
                oauth: BTreeMap::new(),
            },
            connector_slug: None,
            tools: ToolsSpec::default(),
            install,
            post_install: String::new(),
            suggest: None,
            manifest_path: PathBuf::from("manifest.yaml"),
        }
    }

    fn install_spec(ref_name: &str, bootstrap: &[&str]) -> InstallSpec {
        InstallSpec {
            url: "https://example.test/repo.git".to_owned(),
            ref_name: ref_name.to_owned(),
            bootstrap: bootstrap.iter().map(|value| (*value).to_owned()).collect(),
        }
    }

    #[test]
    fn sha_ref_detection_matches_upstream() {
        assert!(is_sha_ref("abc1234"));
        assert!(is_sha_ref("abc1234567890abcdef1234567890abcdef12345"));
        assert!(!is_sha_ref("abc123"));
        assert!(!is_sha_ref("ABC1234567890ABCDEF1234567890ABCDEF12345"));
        assert!(!is_sha_ref("main"));
        assert!(!is_sha_ref("v1.2.3"));
        assert!(!is_sha_ref("abc123g"));
    }

    #[test]
    fn branch_install_uses_shallow_clone_runs_bootstrap_and_replaces_existing() {
        let profile = tempfile::tempdir().unwrap();
        let seam = FakeSeam::with_git();
        let catalog_entry = entry(
            Some(install_spec("main", &["printf booted > booted-by-shell"])),
            "${INSTALL_DIR}/run",
        );
        // A stale checkout must be removed before cloning (idempotent reinstall).
        let dest = install_dir(profile.path(), "demo");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("stale.txt"), "old").unwrap();

        let installed = git_install_entry(profile.path(), &catalog_entry, &seam).unwrap();
        assert_eq!(installed, dest);
        assert!(!dest.join("stale.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dest.join("checkout-marker")).unwrap(),
            "cloned"
        );
        assert!(
            std::fs::read_to_string(dest.join("bootstrapped"))
                .unwrap()
                .contains("booted")
        );
        assert_eq!(
            *seam.removed.lock().unwrap(),
            vec![install_dir(profile.path(), "demo")]
        );
        let calls = seam.git_calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![vec![
                "clone".to_owned(),
                "--depth".to_owned(),
                "1".to_owned(),
                "--branch".to_owned(),
                "main".to_owned(),
                "https://example.test/repo.git".to_owned(),
                dest.to_string_lossy().into_owned(),
            ]]
        );
        let bootstrap = seam.bootstrap_calls.lock().unwrap().clone();
        assert_eq!(bootstrap.len(), 1);
        assert_eq!(bootstrap[0].0, dest);
        assert_eq!(bootstrap[0].1, "printf booted > booted-by-shell");

        // Second install is idempotent: replaces the checkout with a fresh one.
        std::fs::write(dest.join("stale.txt"), "again").unwrap();
        let again = git_install_entry(profile.path(), &catalog_entry, &seam).unwrap();
        assert_eq!(again, dest);
        assert!(!dest.join("stale.txt").exists());
        assert_eq!(seam.git_calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn sha_ref_skips_branch_clone_and_checks_out() {
        let profile = tempfile::tempdir().unwrap();
        let seam = FakeSeam::with_git();
        let shas = "abc1234567890abcdef1234567890abcdef12345";
        let catalog_entry = entry(Some(install_spec(shas, &[])), "${INSTALL_DIR}/run");
        let installed = git_install_entry(profile.path(), &catalog_entry, &seam).unwrap();
        let calls = seam.git_calls.lock().unwrap().clone();
        assert!(
            calls
                .iter()
                .all(|args| !args.iter().any(|arg| arg == "--branch")),
            "{calls:?}"
        );
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0][0], "clone");
        assert_eq!(
            calls[1],
            vec![
                "-C".to_owned(),
                installed.to_string_lossy().into_owned(),
                "checkout".to_owned(),
                shas.to_owned(),
            ]
        );
    }

    #[test]
    fn failed_branch_clone_falls_back_to_full_clone_and_bootstrap_failure_is_classified() {
        let profile = tempfile::tempdir().unwrap();
        let mut seam = FakeSeam::with_git();
        seam.branch_clone_fails = true;
        let catalog_entry = entry(
            Some(install_spec("release", &["echo hi"])),
            "${INSTALL_DIR}/run",
        );
        let installed = git_install_entry(profile.path(), &catalog_entry, &seam).unwrap();
        assert!(installed.join("checkout-marker").is_file());
        let calls = seam.git_calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(calls[0].iter().any(|arg| arg == "--branch"));
        assert!(!calls[1].iter().any(|arg| arg == "--branch"));
        assert_eq!(calls[2][2], "checkout");

        let mut failing = FakeSeam::with_git();
        failing.bootstrap_fails = true;
        let profile = tempfile::tempdir().unwrap();
        let error = git_install_entry(profile.path(), &catalog_entry, &failing).unwrap_err();
        assert_eq!(error.failure_class, "bootstrap_failed");
        assert!(
            error.message.contains("bootstrap step failed (exit 7)"),
            "{error}"
        );
    }

    #[test]
    fn clone_checkout_missing_git_and_validation_fail_with_failure_classes() {
        let profile = tempfile::tempdir().unwrap();
        let catalog_entry = entry(Some(install_spec("main", &[])), "${INSTALL_DIR}/run");

        let missing = FakeSeam {
            git: None,
            ..FakeSeam::default()
        };
        let error = git_install_entry(profile.path(), &catalog_entry, &missing).unwrap_err();
        assert_eq!(error.failure_class, "git_missing");
        assert!(error.message.contains("git is required"), "{error}");

        let mut clone_fail = FakeSeam::with_git();
        clone_fail.full_clone_fails = true;
        let shas = "abc1234567890abcdef1234567890abcdef12345";
        let sha_entry = entry(Some(install_spec(shas, &[])), "${INSTALL_DIR}/run");
        let error = git_install_entry(profile.path(), &sha_entry, &clone_fail).unwrap_err();
        assert_eq!(error.failure_class, "clone_failed");
        assert!(error.message.contains("git clone failed"), "{error}");

        let mut checkout_fail = FakeSeam::with_git();
        checkout_fail.checkout_fails = true;
        let error = git_install_entry(profile.path(), &sha_entry, &checkout_fail).unwrap_err();
        assert_eq!(error.failure_class, "clone_failed");
        assert!(error.message.contains("git checkout"), "{error}");

        let no_install = entry(None, "run");
        let error =
            git_install_entry(profile.path(), &no_install, &FakeSeam::with_git()).unwrap_err();
        assert_eq!(error.failure_class, "config_invalid");

        let mut bad = entry(Some(install_spec("main", &[])), "run");
        bad.name = "../escape".to_owned();
        let error = git_install_entry(profile.path(), &bad, &FakeSeam::with_git()).unwrap_err();
        assert_eq!(error.failure_class, "config_invalid");

        let mut control = entry(Some(install_spec("ma\nin", &[])), "run");
        control.name = "demo".to_owned();
        let error = git_install_entry(profile.path(), &control, &FakeSeam::with_git()).unwrap_err();
        assert_eq!(error.failure_class, "config_invalid");
    }

    #[cfg(unix)]
    #[test]
    fn system_seam_finds_git_runs_bootstrap_and_isolates_env() {
        use std::os::unix::fs::PermissionsExt;

        let temporary = tempfile::tempdir().unwrap();
        let fake_git = temporary.path().join("fake-git");
        let log = temporary.path().join("git.log");
        let env_log = temporary.path().join("git.env");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '%s' \"$GIT_TERMINAL_PROMPT:$GIT_CONFIG_NOSYSTEM\" > '{}'\n",
            log.display(),
            env_log.display()
        );
        std::fs::write(&fake_git, script).unwrap();
        let mut permissions = std::fs::metadata(&fake_git).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_git, permissions).unwrap();

        let seam = SystemCatalogInstallSeam::new();
        let outcome = seam
            .run_git(
                &fake_git,
                &["clone".to_owned(), "--depth".to_owned(), "1".to_owned()],
            )
            .unwrap();
        assert!(outcome.success);
        let args = std::fs::read_to_string(&log).unwrap();
        assert_eq!(args, "clone\n--depth\n1\n");
        assert_eq!(std::fs::read_to_string(&env_log).unwrap(), "0:1");

        let cwd = temporary.path().join("checkout");
        std::fs::create_dir_all(&cwd).unwrap();
        let outcome = seam.run_bootstrap(&cwd, "printf booted > booted").unwrap();
        assert!(outcome.success);
        assert_eq!(
            std::fs::read_to_string(cwd.join("booted")).unwrap(),
            "booted"
        );
    }
}
