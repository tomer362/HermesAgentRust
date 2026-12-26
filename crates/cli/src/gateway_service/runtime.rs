//! Gateway service discovery, uninstall and restart hooks.
//!
//! Upstream installs systemd user units (Linux), launchd LaunchAgents (macOS) and Windows
//! scheduled tasks. This port does not install services, but it removes and restarts the Hermes
//! service artifacts an external installer (or another Hermes install) left on disk, using an
//! injectable command runner (`HERMES_FAKE_SERVICE_RUNNER` logs commands instead of executing
//! them for deterministic tests).

use std::fs;
use std::path::{Path, PathBuf};

/// Injectable system command runner.
pub trait ServiceRunner {
    fn run(&self, program: &str, args: &[String]) -> std::result::Result<(), String>;
}

pub struct SystemRunner;

impl ServiceRunner for SystemRunner {
    fn run(&self, program: &str, args: &[String]) -> std::result::Result<(), String> {
        std::process::Command::new(program)
            .args(args)
            .status()
            .map(|_| ())
            .map_err(|error| format!("{program}: {error}"))
    }
}

/// Test seam: log each invocation line to `path` instead of spawning a process.
pub struct LogRunner {
    pub path: PathBuf,
}

impl ServiceRunner for LogRunner {
    fn run(&self, program: &str, args: &[String]) -> std::result::Result<(), String> {
        use std::io::Write;
        let mut line = program.to_owned();
        for arg in args {
            line.push(' ');
            line.push_str(arg);
        }
        line.push('\n');
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|error| format!("open runner log {}: {error}", self.path.display()))?;
        file.write_all(line.as_bytes())
            .map_err(|error| format!("write runner log {}: {error}", self.path.display()))
    }
}

pub fn default_runner() -> Box<dyn ServiceRunner> {
    if let Some(path) = std::env::var_os("HERMES_FAKE_SERVICE_RUNNER")
        && !path.is_empty()
    {
        return Box::new(LogRunner {
            path: PathBuf::from(path),
        });
    }
    Box::new(SystemRunner)
}

fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|home| !home.as_os_str().is_empty())
}

fn uid() -> u32 {
    #[cfg(unix)]
    {
        rustix::process::getuid().as_raw()
    }
    #[cfg(not(unix))]
    {
        0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ServiceKind {
    Launchd,
    SystemdUser,
}

struct ServiceArtifact {
    path: PathBuf,
    kind: ServiceKind,
    label_or_unit: String,
}

fn profile_name(state_root: &Path, home: &Path) -> Option<String> {
    let relative = home.strip_prefix(state_root).ok()?;
    let mut components = relative.components();
    let profiles = components.next()?.as_os_str();
    if profiles != "profiles" {
        return None;
    }
    let name = components.next()?.as_os_str();
    if components.next().is_some() {
        return None;
    }
    name.to_str().map(str::to_owned)
}

fn derived_service_name(state_root: &Path, home: &Path) -> String {
    match profile_name(state_root, home) {
        Some(name) => format!("hermes-gateway-{name}"),
        None => "hermes-gateway".to_owned(),
    }
}

fn launchd_pattern(label: &str) -> bool {
    label.starts_with("ai.hermes.gateway")
        || label.starts_with("io.nousresearch.hermes-agent.gateway")
}

fn systemd_unit_dirs(user_home: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME")
        && !config.is_empty()
    {
        dirs.push(PathBuf::from(config).join("systemd").join("user"));
    }
    let default = user_home.join(".config").join("systemd").join("user");
    if !dirs.contains(&default) {
        dirs.push(default);
    }
    dirs
}

fn artifact_matches_state(content: &str, state_root: &Path, home: &Path, exact_unit: &str) -> bool {
    if content.trim().is_empty() {
        return false;
    }
    let canonical = fs::canonicalize(state_root)
        .unwrap_or_else(|_| state_root.to_path_buf())
        .display()
        .to_string();
    let raw = state_root.display().to_string();
    let home_raw = home.display().to_string();
    let home_canonical = fs::canonicalize(home)
        .unwrap_or_else(|_| home.to_path_buf())
        .display()
        .to_string();
    content.contains(&canonical)
        || content.contains(&raw)
        || content.contains(&home_canonical)
        || content.contains(&home_raw)
        || content.contains(exact_unit)
}

fn service_artifacts(
    user_home: &Path,
    state_root: &Path,
    home: &Path,
    sweep_all_launchd: bool,
) -> Vec<ServiceArtifact> {
    let mut artifacts = Vec::new();
    let exact_unit = derived_service_name(state_root, home);
    let launch_agents = user_home.join("Library").join("LaunchAgents");
    if let Ok(entries) = fs::read_dir(&launch_agents) {
        let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            if path.extension().and_then(|ext| ext.to_str()) != Some("plist") {
                continue;
            }
            let Some(stem) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_owned)
            else {
                continue;
            };
            if !launchd_pattern(&stem) {
                continue;
            }
            if sweep_all_launchd {
                artifacts.push(ServiceArtifact {
                    path,
                    kind: ServiceKind::Launchd,
                    label_or_unit: stem,
                });
                continue;
            }
            let content = fs::read_to_string(&path).unwrap_or_default();
            if artifact_matches_state(&content, state_root, home, &exact_unit) {
                artifacts.push(ServiceArtifact {
                    path,
                    kind: ServiceKind::Launchd,
                    label_or_unit: stem,
                });
            }
        }
    }
    for unit_dir in systemd_unit_dirs(user_home) {
        if let Ok(entries) = fs::read_dir(&unit_dir) {
            let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
            paths.sort();
            for path in paths {
                let Some(name) = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
                else {
                    continue;
                };
                if !name.starts_with("hermes-gateway") || !name.ends_with(".service") {
                    continue;
                }
                let unit_name = name.strip_suffix(".service").unwrap_or(&name).to_owned();
                let content = fs::read_to_string(&path).unwrap_or_default();
                if unit_name == exact_unit
                    || artifact_matches_state(&content, state_root, home, &exact_unit)
                {
                    artifacts.push(ServiceArtifact {
                        path,
                        kind: ServiceKind::SystemdUser,
                        label_or_unit: name,
                    });
                }
            }
        }
    }
    artifacts
}

/// Remove Hermes gateway service definitions and stop a standalone gateway process if present.
pub fn uninstall_gateway_service(
    state_root: &Path,
    home: &Path,
    runner: &dyn ServiceRunner,
) -> bool {
    let Some(user_home) = user_home() else {
        return false;
    };
    uninstall_gateway_service_with_home(&user_home, state_root, home, runner)
}

pub(crate) fn uninstall_gateway_service_with_home(
    user_home: &Path,
    state_root: &Path,
    home: &Path,
    runner: &dyn ServiceRunner,
) -> bool {
    let mut removed = false;
    let pid_file_home = if home.exists() { home } else { state_root };
    if let Some(pid) = hermes_config::gateway_pid::read(pid_file_home)
        && hermes_config::gateway_pid::alive(&pid)
        && pid.pid != std::process::id()
    {
        if hermes_config::gateway_pid::terminate(&pid) {
            println!("\u{2713} Stopped running gateway process (pid {})", pid.pid);
        } else {
            println!("\u{26a0} Could not stop gateway process (pid {})", pid.pid);
        }
        removed = true;
    }
    let artifacts = service_artifacts(user_home, state_root, home, true);
    for artifact in artifacts {
        match artifact.kind {
            ServiceKind::Launchd => {
                let label = &artifact.label_or_unit;
                let mut spawn_error = None;
                for domain in [
                    format!("gui/{}/{label}", uid()),
                    format!("user/{}/{label}", uid()),
                ] {
                    if spawn_error.is_some() {
                        break;
                    }
                    if let Err(error) = runner.run("launchctl", &["bootout".to_owned(), domain]) {
                        spawn_error = Some(error);
                    }
                }
                if spawn_error.is_none()
                    && let Err(error) = runner.run(
                        "launchctl",
                        &["unload".to_owned(), artifact.path.display().to_string()],
                    )
                {
                    spawn_error = Some(error);
                }
                if let Some(error) = spawn_error {
                    println!("\u{26a0} Could not remove launchd gateway service: {error}");
                    continue;
                }
                match fs::remove_file(&artifact.path) {
                    Ok(()) => {
                        println!(
                            "\u{2713} Removed macOS gateway service ({})",
                            artifact.path.display()
                        );
                        removed = true;
                    }
                    Err(error) => println!(
                        "\u{26a0} Could not remove {}: {error}",
                        artifact.path.display()
                    ),
                }
            }
            ServiceKind::SystemdUser => {
                let unit = &artifact.label_or_unit;
                let mut spawn_error = None;
                for verb in ["stop", "disable"] {
                    if spawn_error.is_some() {
                        break;
                    }
                    if let Err(error) = runner.run(
                        "systemctl",
                        &["--user".to_owned(), verb.to_owned(), unit.clone()],
                    ) {
                        spawn_error = Some(error);
                    }
                }
                if let Some(error) = spawn_error {
                    println!("\u{26a0} Could not stop systemd gateway service: {error}");
                    continue;
                }
                match fs::remove_file(&artifact.path) {
                    Ok(()) => {
                        println!(
                            "\u{2713} Removed user gateway service ({})",
                            artifact.path.display()
                        );
                        removed = true;
                    }
                    Err(error) => {
                        println!(
                            "\u{26a0} Could not remove {}: {error}",
                            artifact.path.display()
                        );
                        continue;
                    }
                }
                let _ = runner.run(
                    "systemctl",
                    &["--user".to_owned(), "daemon-reload".to_owned()],
                );
            }
        }
    }
    removed
}

/// Whether a gateway service artifact is installed for this state root.
pub fn gateway_service_installed(state_root: &Path, home: &Path) -> bool {
    let Some(user_home) = user_home() else {
        return false;
    };
    !service_artifacts(&user_home, state_root, home, false).is_empty()
}

/// Restart installed gateway service definitions belonging to `state_root` after an update.
pub fn restart_gateway_services_for_state(state_root: &Path, runner: &dyn ServiceRunner) -> usize {
    let Some(user_home) = user_home() else {
        return 0;
    };
    restart_gateway_services_for_state_with_home(&user_home, state_root, runner)
}

pub(crate) fn restart_gateway_services_for_state_with_home(
    user_home: &Path,
    state_root: &Path,
    runner: &dyn ServiceRunner,
) -> usize {
    let artifacts = service_artifacts(user_home, state_root, state_root, false);
    let mut seen = std::collections::BTreeSet::new();
    let mut count = 0;
    for artifact in artifacts {
        let key = (
            format!("{:?}", artifact.kind),
            artifact.label_or_unit.clone(),
        );
        if !seen.insert(key) {
            continue;
        }
        match artifact.kind {
            ServiceKind::Launchd => {
                let target = format!("gui/{}/{}", uid(), artifact.label_or_unit);
                if let Err(error) = runner.run(
                    "launchctl",
                    &["kickstart".to_owned(), "-k".to_owned(), target],
                ) {
                    println!("\u{26a0} Could not restart launchd gateway service: {error}");
                } else {
                    println!(
                        "\u{2713} Restarted macOS gateway service ({})",
                        artifact.label_or_unit
                    );
                    count += 1;
                }
            }
            ServiceKind::SystemdUser => {
                if let Err(error) = runner.run(
                    "systemctl",
                    &[
                        "--user".to_owned(),
                        "restart".to_owned(),
                        artifact.label_or_unit.clone(),
                    ],
                ) {
                    println!("\u{26a0} Could not restart systemd gateway service: {error}");
                } else {
                    println!(
                        "\u{2713} Restarted user gateway service ({})",
                        artifact.label_or_unit
                    );
                    count += 1;
                }
            }
        }
    }
    if count == 0
        && let Some(pid) = hermes_config::gateway_pid::read(state_root)
        && hermes_config::gateway_pid::alive(&pid)
    {
        println!(
            "  \u{2139} Gateway is running manually (pid {}); restart it to pick up the update.",
            pid.pid
        );
    }
    count
}

/// Run the restart hook with the default runner.
pub fn restart_after_update(state_root: &Path) -> usize {
    let runner = default_runner();
    restart_gateway_services_for_state(state_root, runner.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninstall_sweeps_launchd_labels_and_keeps_unrelated_agents() {
        let temporary = tempfile::tempdir().unwrap();
        let user_home = temporary.path().join("home");
        let state_root = temporary.path().join("state");
        let launch_agents = user_home.join("Library/LaunchAgents");
        fs::create_dir_all(&launch_agents).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        for name in [
            "ai.hermes.gateway.plist",
            "ai.hermes.gateway-work.plist",
            "io.nousresearch.hermes-agent.gateway.plist",
            "com.other.agent.plist",
        ] {
            fs::write(
                launch_agents.join(name),
                format!("<plist>{}</plist>", state_root.display()),
            )
            .unwrap();
        }
        let log = temporary.path().join("runner.log");
        let runner = LogRunner { path: log.clone() };
        assert!(uninstall_gateway_service_with_home(
            &user_home,
            &state_root,
            &state_root,
            &runner,
        ));
        assert!(!launch_agents.join("ai.hermes.gateway.plist").exists());
        assert!(!launch_agents.join("ai.hermes.gateway-work.plist").exists());
        assert!(
            !launch_agents
                .join("io.nousresearch.hermes-agent.gateway.plist")
                .exists()
        );
        assert!(launch_agents.join("com.other.agent.plist").exists());
        let calls = fs::read_to_string(&log).unwrap();
        assert!(calls.contains("launchctl bootout gui/"), "{calls}");
        assert!(calls.contains("unload"), "{calls}");
    }

    #[test]
    fn uninstall_removes_matching_systemd_user_unit() {
        let temporary = tempfile::tempdir().unwrap();
        let user_home = temporary.path().join("home");
        let state_root = temporary.path().join("state");
        let unit_dir = user_home.join(".config/systemd/user");
        fs::create_dir_all(&unit_dir).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        fs::write(
            unit_dir.join("hermes-gateway.service"),
            format!(
                "[Service]\nEnvironment=HERMES_HOME={}\n",
                state_root.display()
            ),
        )
        .unwrap();
        let log = temporary.path().join("runner.log");
        let runner = LogRunner { path: log.clone() };
        assert!(uninstall_gateway_service_with_home(
            &user_home,
            &state_root,
            &state_root,
            &runner,
        ));
        assert!(!unit_dir.join("hermes-gateway.service").exists());
        let calls = fs::read_to_string(&log).unwrap();
        assert!(
            calls.contains("systemctl --user stop hermes-gateway.service"),
            "{calls}"
        );
        assert!(
            calls.contains("systemctl --user disable hermes-gateway.service"),
            "{calls}"
        );
        assert!(calls.contains("systemctl --user daemon-reload"), "{calls}");
    }

    #[test]
    fn restart_hook_uses_matching_service_and_fake_runner() {
        let temporary = tempfile::tempdir().unwrap();
        let user_home = temporary.path().join("home");
        let state_root = temporary.path().join("state");
        let launch_agents = user_home.join("Library/LaunchAgents");
        fs::create_dir_all(&launch_agents).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        fs::write(
            launch_agents.join("ai.hermes.gateway.plist"),
            format!("<plist>{}</plist>", state_root.display()),
        )
        .unwrap();
        let log = temporary.path().join("runner.log");
        let runner = LogRunner { path: log.clone() };
        assert_eq!(
            restart_gateway_services_for_state_with_home(&user_home, &state_root, &runner),
            1
        );
        let calls = fs::read_to_string(&log).unwrap();
        assert!(calls.contains("launchctl kickstart -k gui/"), "{calls}");
    }
}
