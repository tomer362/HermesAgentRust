//! Desktop Chat GUI artifact discovery and removal.
//!
//! Bounded port of upstream `hermes_cli/gui_uninstall.py`: removes only the desktop workspace's
//! own build outputs, the packaged app bundle/desktop entries, the desktop install record and (when
//! requested) Electron's `userData` directory. Agent source, venv, shared workspace `node_modules`,
//! config, sessions and `.env` are never touched.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::json;

use crate::gateway_service::CommandRunner;
use crate::gateway_service::paths::TargetOs;
use crate::uninstall_cleanup::remove_path_force;

const LINUX_DESKTOP_ENTRIES: [&str; 3] = [
    "com.nousresearch.hermes.desktop",
    "hermes.desktop",
    "Hermes.desktop",
];
const LINUX_ICON_SIZES: [&str; 7] = [
    "scalable",
    "24x24",
    "32x32",
    "48x48",
    "256x256",
    "512x512",
    "1024x1024",
];

/// Platform/environment inputs for GUI path discovery (injectable for host-independent tests).
#[derive(Clone, Debug)]
pub struct GuiEnvironment {
    pub platform: TargetOs,
    pub home: PathBuf,
    pub xdg_config_home: Option<PathBuf>,
    pub xdg_data_home: Option<PathBuf>,
    pub appdata: Option<PathBuf>,
    pub local_appdata: Option<PathBuf>,
    pub program_files: Option<PathBuf>,
}

impl GuiEnvironment {
    pub fn from_environment(home: &Path) -> Self {
        let env_path = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| !path.as_os_str().is_empty())
        };
        Self {
            platform: TargetOs::detect(),
            home: home.to_path_buf(),
            xdg_config_home: env_path("XDG_CONFIG_HOME"),
            xdg_data_home: env_path("XDG_DATA_HOME"),
            appdata: env_path("APPDATA"),
            local_appdata: env_path("LOCALAPPDATA"),
            program_files: env_path("ProgramFiles"),
        }
    }

    pub fn userdata_dir(&self) -> PathBuf {
        match self.platform {
            TargetOs::MacOs => self
                .home
                .join("Library")
                .join("Application Support")
                .join("Hermes"),
            TargetOs::Windows => self
                .appdata
                .clone()
                .unwrap_or_else(|| self.home.join("AppData").join("Roaming"))
                .join("Hermes"),
            TargetOs::Linux => self
                .xdg_config_home
                .clone()
                .unwrap_or_else(|| self.home.join(".config"))
                .join("Hermes"),
        }
    }

    pub fn packaged_app_paths(&self) -> Vec<PathBuf> {
        match self.platform {
            TargetOs::MacOs => vec![
                PathBuf::from("/Applications/Hermes.app"),
                self.home.join("Applications").join("Hermes.app"),
            ],
            TargetOs::Windows => {
                let local = self
                    .local_appdata
                    .clone()
                    .unwrap_or_else(|| self.home.join("AppData").join("Local"));
                let mut paths = vec![
                    local.join("Programs").join("Hermes"),
                    local.join("hermes-desktop"),
                ];
                if let Some(program_files) = &self.program_files {
                    paths.push(program_files.join("Hermes"));
                }
                paths
            }
            TargetOs::Linux => {
                let data = self
                    .xdg_data_home
                    .clone()
                    .unwrap_or_else(|| self.home.join(".local").join("share"));
                let mut paths: Vec<PathBuf> = LINUX_DESKTOP_ENTRIES
                    .iter()
                    .map(|name| data.join("applications").join(name))
                    .collect();
                for size in LINUX_ICON_SIZES {
                    paths.push(
                        data.join("icons")
                            .join("hicolor")
                            .join(size)
                            .join("apps")
                            .join("hermes.png"),
                    );
                }
                paths
            }
        }
    }
}

/// Source-built GUI artifacts inside the checkout layout (`<root>/hermes-agent/apps/desktop`).
pub fn source_built_gui_artifacts(root: &Path) -> Vec<PathBuf> {
    let desktop = root.join("hermes-agent").join("apps").join("desktop");
    vec![
        desktop.join("dist"),
        desktop.join("release"),
        desktop.join("node_modules"),
        root.join("desktop-build-stamp.json"),
    ]
}

/// `hermes update`'s record of installed app bundles (deleted with the GUI so updates stop
/// putting the app back).
pub fn desktop_install_record(root: &Path) -> PathBuf {
    root.join("desktop-installed-apps.json")
}

fn exists_or_link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Existing GUI artifacts/userData discovered on disk.
#[derive(Clone, Debug, Default)]
pub struct GuiDiscovery {
    pub userdata_dir: PathBuf,
    pub source_built_artifacts: Vec<PathBuf>,
    pub packaged_app_paths: Vec<PathBuf>,
    pub install_record: PathBuf,
    pub userdata_exists: bool,
    pub gui_installed: bool,
}

pub fn discover(root: &Path, env: &GuiEnvironment) -> GuiDiscovery {
    let source_built_artifacts: Vec<PathBuf> = source_built_gui_artifacts(root)
        .into_iter()
        .filter(|path| exists_or_link(path))
        .collect();
    let packaged_app_paths: Vec<PathBuf> = env
        .packaged_app_paths()
        .into_iter()
        .filter(|path| exists_or_link(path))
        .collect();
    let install_record = desktop_install_record(root);
    let record_exists = exists_or_link(&install_record);
    let userdata_dir = env.userdata_dir();
    let userdata_exists = exists_or_link(&userdata_dir);
    let gui_installed = !source_built_artifacts.is_empty()
        || !packaged_app_paths.is_empty()
        || record_exists
        || userdata_exists;
    GuiDiscovery {
        userdata_dir,
        source_built_artifacts,
        packaged_app_paths,
        install_record,
        userdata_exists,
        gui_installed,
    }
}

/// Every exact path GUI removal would delete. `remove_userdata` is false for keep-data agent
/// uninstalls and true for `--gui` / full uninstalls.
pub fn uninstall_paths(root: &Path, env: &GuiEnvironment, remove_userdata: bool) -> Vec<PathBuf> {
    let discovery = discover(root, env);
    let mut paths = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !paths.contains(&path) {
            paths.push(path);
        }
    };
    for path in discovery.source_built_artifacts {
        push_unique(path);
    }
    if exists_or_link(&discovery.install_record) {
        push_unique(discovery.install_record);
    }
    for path in discovery.packaged_app_paths {
        push_unique(path);
    }
    if remove_userdata && discovery.userdata_exists {
        push_unique(discovery.userdata_dir);
    }
    paths.sort();
    paths
}

fn remove_path(path: &Path, platform: TargetOs) -> bool {
    if fs::symlink_metadata(path).is_err() {
        return false;
    }
    match remove_path_force(path) {
        Ok(true) => {
            println!("\u{2713} Removed {}", path.display());
            true
        }
        Ok(false) => false,
        Err(error) => {
            println!("\u{26a0} Could not remove {}: {error}", path.display());
            if platform == TargetOs::Windows {
                println!(
                    "  If this is a per-machine Windows install, approve the UAC prompt or run the uninstaller as administrator."
                );
            }
            false
        }
    }
}

/// Reindex Linux application-menu caches after a `.desktop` entry was removed (best-effort,
/// injectable command runner so tests never invoke host tools).
pub fn refresh_desktop_databases(applications_dir: &Path, runner: &dyn CommandRunner) {
    let dir = applications_dir.display().to_string();
    if let Ok(output) = runner.run("update-desktop-database", std::slice::from_ref(&dir))
        && output.success
    {
        println!("Refreshed the application menu cache (update-desktop-database)");
    }
    for tool in ["kbuildsycoca6", "kbuildsycoca5"] {
        let args = vec!["--noincremental".to_owned()];
        if let Ok(output) = runner.run(tool, &args)
            && output.success
        {
            println!("Refreshed the application menu cache ({tool})");
            break;
        }
    }
}

/// Remove the planned GUI paths; returns how many paths were actually removed.
#[cfg(test)]
pub fn execute(paths: &[PathBuf]) -> usize {
    execute_with_runner(
        paths,
        TargetOs::detect(),
        &crate::gateway_service::SystemCommandRunner,
    )
}

/// Remove the planned GUI paths with an injected platform/command runner, refreshing the Linux
/// desktop menu cache when a desktop entry was removed.
pub fn execute_with_runner(
    paths: &[PathBuf],
    platform: TargetOs,
    runner: &dyn CommandRunner,
) -> usize {
    let mut removed = 0usize;
    let mut removed_paths = Vec::new();
    for path in paths {
        if remove_path(path, platform) {
            removed += 1;
            removed_paths.push(path.clone());
        }
    }
    if platform == TargetOs::Linux
        && let Some(entry) = removed_paths.iter().find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".desktop"))
        })
        && let Some(applications_dir) = entry.parent()
    {
        refresh_desktop_databases(applications_dir, runner);
    }
    removed
}

pub fn agent_artifacts_installed(root: &Path) -> bool {
    ["hermes_cli", "venv", ".venv"]
        .iter()
        .any(|sub| root.join("hermes-agent").join(sub).is_dir())
}

/// JSON summary shape shared by `--gui-summary` (with legacy port fields preserved).
pub fn summary_json(
    root: &Path,
    env: &GuiEnvironment,
    profiles: &[String],
    steward: &str,
    code_removal_allowed: bool,
) -> serde_json::Value {
    let discovery = discover(root, env);
    json!({
        "hermes_home": root.display().to_string(),
        "state_root": root.display().to_string(),
        "agent_installed": agent_artifacts_installed(root)
            || root.join("config.yaml").is_file()
            || root.join(".env").is_file()
            || !profiles.is_empty(),
        "gui_installed": discovery.gui_installed,
        "source_built_artifacts": discovery.source_built_artifacts.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        "packaged_app_paths": discovery.packaged_app_paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        "userdata_dir": discovery.userdata_dir.display().to_string(),
        "userdata_exists": discovery.userdata_exists,
        "platform": match env.platform {
            TargetOs::Windows => "win32",
            TargetOs::MacOs => "darwin",
            TargetOs::Linux => "linux",
        },
        "steward": steward,
        "code_removal_allowed": code_removal_allowed,
        "profiles": profiles,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(platform: TargetOs, home: &Path) -> GuiEnvironment {
        GuiEnvironment {
            platform,
            home: home.to_path_buf(),
            xdg_config_home: None,
            xdg_data_home: None,
            appdata: None,
            local_appdata: None,
            program_files: None,
        }
    }

    #[test]
    fn platform_paths_match_upstream_layouts() {
        let home = Path::new("/home/user");
        let mac = env(TargetOs::MacOs, home);
        assert_eq!(
            mac.userdata_dir(),
            home.join("Library/Application Support/Hermes")
        );
        assert_eq!(
            mac.packaged_app_paths(),
            vec![
                PathBuf::from("/Applications/Hermes.app"),
                home.join("Applications/Hermes.app")
            ]
        );

        let linux = env(TargetOs::Linux, home);
        assert_eq!(linux.userdata_dir(), home.join(".config/Hermes"));
        let linux_apps = linux.packaged_app_paths();
        assert!(
            linux_apps
                .contains(&home.join(".local/share/applications/com.nousresearch.hermes.desktop"))
        );
        assert!(linux_apps.contains(&home.join(".local/share/applications/hermes.desktop")));
        assert!(
            linux_apps.contains(&home.join(".local/share/icons/hicolor/512x512/apps/hermes.png"))
        );

        let windows = GuiEnvironment {
            platform: TargetOs::Windows,
            home: PathBuf::from(r"C:\Users\u"),
            xdg_config_home: None,
            xdg_data_home: None,
            appdata: Some(PathBuf::from(r"C:\Users\u\AppData\Roaming")),
            local_appdata: Some(PathBuf::from(r"C:\Users\u\AppData\Local")),
            program_files: Some(PathBuf::from(r"C:\Program Files")),
        };
        let roaming = PathBuf::from(r"C:\Users\u\AppData\Roaming");
        let expected_userdata = roaming.join("Hermes");
        assert_eq!(windows.userdata_dir(), expected_userdata);
        let apps = windows.packaged_app_paths();
        let expected_local = PathBuf::from(r"C:\Users\u\AppData\Local");
        assert!(apps.contains(&expected_local.join("Programs").join("Hermes")));
        assert!(apps.contains(&expected_local.join("hermes-desktop")));
        assert!(apps.contains(&PathBuf::from(r"C:\Program Files").join("Hermes")));
    }

    #[test]
    fn uninstall_removes_only_gui_artifacts_and_preserves_agent_shared_files() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("hermes");
        let home = temporary.path().join("user-home");
        let env = env(TargetOs::Linux, &home);
        let data = env.packaged_app_paths();
        let bundle = data
            .iter()
            .find(|path| path.ends_with("com.nousresearch.hermes.desktop"))
            .unwrap();
        for file in [
            root.join("hermes-agent/hermes_cli/__init__.py"),
            root.join("hermes-agent/node_modules/shared/index.js"),
            root.join("config.yaml"),
            root.join(".env"),
            root.join("sessions/s.json"),
            root.join("hermes-agent/apps/desktop/dist/index.html"),
            root.join("hermes-agent/apps/desktop/release/artifact"),
            root.join("hermes-agent/apps/desktop/node_modules/private.js"),
            root.join("desktop-build-stamp.json"),
            root.join("desktop-installed-apps.json"),
            bundle.clone(),
            env.userdata_dir().join("connections.json"),
        ] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, "fixture").unwrap();
        }
        let summary = discover(&root, &env);
        assert!(summary.gui_installed);
        assert!(summary.userdata_exists);
        let keep_paths = uninstall_paths(&root, &env, false);
        assert!(!keep_paths.contains(&env.userdata_dir()));
        let gui_paths = uninstall_paths(&root, &env, true);
        assert!(gui_paths.contains(&env.userdata_dir()));
        assert_eq!(execute(&gui_paths), 7);
        assert!(root.join("hermes-agent/hermes_cli/__init__.py").is_file());
        assert!(
            root.join("hermes-agent/node_modules/shared/index.js")
                .is_file()
        );
        assert!(root.join("config.yaml").is_file());
        assert!(root.join(".env").is_file());
        assert!(root.join("sessions/s.json").is_file());
        assert!(!root.join("hermes-agent/apps/desktop/dist").exists());
        assert!(!root.join("hermes-agent/apps/desktop/node_modules").exists());
        assert!(!env.userdata_dir().exists());
        assert!(!discover(&root, &env).gui_installed);
    }

    struct RecordingRunner {
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl CommandRunner for RecordingRunner {
        fn run(
            &self,
            program: &str,
            _args: &[String],
        ) -> Result<crate::gateway_service::CommandOutput, String> {
            self.calls.lock().unwrap().push(program.to_owned());
            if program == "kbuildsycoca6" {
                return Err("not installed".to_owned());
            }
            Ok(crate::gateway_service::CommandOutput {
                code: Some(0),
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn linux_desktop_entry_removal_refreshes_menu_cache_through_injected_runner() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("hermes");
        let home = temporary.path().join("user-home");
        let env = env(TargetOs::Linux, &home);
        let apps = home.join(".local/share/applications");
        let entry = apps.join("com.nousresearch.hermes.desktop");
        fs::create_dir_all(&apps).unwrap();
        fs::write(&entry, "[Desktop Entry]\nName=Hermes\n").unwrap();
        let runner = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
        };
        let paths = uninstall_paths(&root, &env, true);
        assert_eq!(execute_with_runner(&paths, TargetOs::Linux, &runner), 1);
        assert!(!entry.exists());
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls[0], "update-desktop-database", "{calls:?}");
        assert!(calls.contains(&"kbuildsycoca6".to_owned()), "{calls:?}");
        assert!(calls.contains(&"kbuildsycoca5".to_owned()), "{calls:?}");
    }
}
