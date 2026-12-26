//! Cross-platform service identity and definition paths.
//!
//! Mirrors upstream `hermes_cli/gateway.py` (`get_service_name`, `user_systemd_unit_dir`,
//! `get_systemd_unit_path`, `get_launchd_plist_path`), `gateway_launchd.py` and
//! `gateway_windows.py` (`get_task_name`, task script, Startup entry), plus `service_manager.py`
//! s6 slot paths. Every path is derived from an injected [`ServiceContext`], so tests can plan any
//! backend against a temporary account home/state root on any host.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetOs {
    Linux,
    MacOs,
    Windows,
}

impl TargetOs {
    pub fn detect() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Linux
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceBackend {
    Systemd,
    Launchd,
    Windows,
    S6,
}

impl ServiceBackend {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "systemd" => Some(Self::Systemd),
            "launchd" => Some(Self::Launchd),
            "windows" | "win32" => Some(Self::Windows),
            "s6" => Some(Self::S6),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Systemd => "systemd",
            Self::Launchd => "launchd",
            Self::Windows => "windows",
            Self::S6 => "s6",
        }
    }
}

/// Everything a service definition or plan depends on. Construct with [`ServiceContext::from_environment`]
/// for the live host, or with explicit paths/OS/backend in tests or `--backend` dry runs.
#[derive(Clone, Debug)]
pub struct ServiceContext {
    pub backend: ServiceBackend,
    pub os: TargetOs,
    pub system: bool,
    pub run_as_user: Option<String>,
    pub state_root: PathBuf,
    pub profile_root: PathBuf,
    /// Named profile, or `None` for the default profile.
    pub profile: Option<String>,
    pub account_home: PathBuf,
    pub executable: PathBuf,
    pub xdg_config_home: Option<PathBuf>,
    pub appdata: Option<PathBuf>,
    pub s6_scandir: PathBuf,
    pub s6_static_scandir: PathBuf,
    pub uid: Option<u32>,
    pub path_env: String,
    /// Managed-install / bundled-resource environment baked into generated definitions.
    pub overlay: BTreeMap<String, String>,
}

impl ServiceContext {
    /// Build the host context for the selected profile.
    pub fn from_environment(
        state_root: &Path,
        profile_root: &Path,
        profile: Option<&str>,
        backend_override: Option<ServiceBackend>,
        system: bool,
        run_as_user: Option<String>,
    ) -> Self {
        let os = TargetOs::detect();
        let backend = backend_override.unwrap_or_else(|| {
            crate::gateway_service::supervision::detect_service_manager(
                &crate::gateway_service::SystemCommandRunner,
                os,
                Path::new("/proc/1/comm"),
                Path::new("/run/s6/basedir"),
            )
            .unwrap_or(ServiceBackend::Systemd)
        });
        let account_home = home_dir();
        let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty());
        let appdata = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty());
        let s6_scandir = std::env::var_os("HERMES_S6_SCANDIR")
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| PathBuf::from("/run/hermes-service"));
        let s6_static_scandir = std::env::var_os("HERMES_S6_STATIC_SCANDIR")
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| PathBuf::from("/run/service"));
        let executable = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("hermes"));
        let path_env = service_path_env(&executable, profile_root);
        let overlay = hermes_config::managed::service_env_overlay(profile_root);
        Self {
            backend,
            os,
            system,
            run_as_user,
            state_root: state_root.to_path_buf(),
            profile_root: profile_root.to_path_buf(),
            profile: profile.map(str::to_owned),
            account_home,
            executable,
            xdg_config_home,
            appdata,
            s6_scandir,
            s6_static_scandir,
            uid: current_uid(),
            path_env,
            overlay,
        }
    }

    fn suffix(&self) -> Option<&str> {
        self.profile.as_deref().filter(|name| !name.is_empty())
    }

    /// `hermes-gateway` for the default profile, `hermes-gateway-<profile>` otherwise.
    pub fn service_name(&self) -> String {
        match self.suffix() {
            Some(suffix) => format!("hermes-gateway-{suffix}"),
            None => "hermes-gateway".to_owned(),
        }
    }

    /// `ai.hermes.gateway` / `ai.hermes.gateway-<profile>`.
    pub fn launchd_label(&self) -> String {
        match self.suffix() {
            Some(suffix) => format!("ai.hermes.gateway-{suffix}"),
            None => "ai.hermes.gateway".to_owned(),
        }
    }

    pub fn launchd_plist_path(&self) -> PathBuf {
        self.account_home
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{}.plist", self.launchd_label()))
    }

    /// `$XDG_CONFIG_HOME/systemd/user` (account home default) or `/etc/systemd/system` for system scope.
    pub fn systemd_unit_dir(&self) -> PathBuf {
        if self.system {
            PathBuf::from("/etc/systemd/system")
        } else {
            self.xdg_config_home
                .clone()
                .unwrap_or_else(|| self.account_home.join(".config"))
                .join("systemd")
                .join("user")
        }
    }

    pub fn systemd_unit_path(&self) -> PathBuf {
        self.systemd_unit_dir()
            .join(format!("{}.service", self.service_name()))
    }

    /// `Hermes_Gateway` / `Hermes_Gateway_<profile>` (upstream `get_task_name`).
    pub fn windows_task_name(&self) -> String {
        match self.suffix() {
            Some(suffix) => format!("Hermes_Gateway_{}", sanitize_windows_name(suffix)),
            None => "Hermes_Gateway".to_owned(),
        }
    }

    pub fn windows_script_dir(&self) -> PathBuf {
        self.profile_root.join("gateway-service")
    }

    pub fn windows_cmd_path(&self) -> PathBuf {
        self.windows_script_dir()
            .join(format!("{}.cmd", self.windows_task_name()))
    }

    pub fn windows_vbs_path(&self) -> PathBuf {
        self.windows_script_dir()
            .join(format!("{}.vbs", self.windows_task_name()))
    }

    pub fn windows_task_xml_path(&self) -> PathBuf {
        self.windows_script_dir()
            .join(format!("{}.task.xml", self.windows_task_name()))
    }

    pub fn windows_startup_dir(&self) -> PathBuf {
        let roaming = self
            .appdata
            .clone()
            .unwrap_or_else(|| self.account_home.join("AppData").join("Roaming"));
        roaming
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("Startup")
    }

    pub fn windows_startup_entry_path(&self) -> PathBuf {
        self.windows_startup_dir()
            .join(format!("{}.vbs", self.windows_task_name()))
    }

    pub fn windows_legacy_startup_entry_path(&self) -> PathBuf {
        self.windows_startup_dir()
            .join(format!("{}.cmd", self.windows_task_name()))
    }

    pub fn s6_service_name(&self) -> String {
        format!(
            "gateway-{}",
            self.profile
                .as_deref()
                .filter(|name| !name.is_empty())
                .unwrap_or("default")
        )
    }

    pub fn s6_service_dir(&self) -> PathBuf {
        self.s6_scandir.join(self.s6_service_name())
    }

    /// argv for the foreground gateway command a definition launches.
    pub fn gateway_command(&self, replace: bool) -> Vec<String> {
        let mut argv = vec![
            self.executable.display().to_string(),
            "--state-dir".to_owned(),
            self.state_root.display().to_string(),
        ];
        if let Some(profile) = self.suffix() {
            argv.push("--profile".to_owned());
            argv.push(profile.to_owned());
        }
        argv.push("gateway".to_owned());
        argv.push("run".to_owned());
        if replace {
            argv.push("--replace".to_owned());
        }
        argv
    }

    pub fn profile_home(&self) -> String {
        self.profile_root.display().to_string()
    }
}

/// State root containing `profile_root`: `<root>/profiles/<name>` maps to `<root>`, everything else
/// is its own root.
pub fn state_root_for_profile(profile_root: &Path) -> PathBuf {
    if profile_root
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "profiles")
    {
        profile_root
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(|| profile_root.to_path_buf())
    } else {
        profile_root.to_path_buf()
    }
}

/// Named profile from `<root>/profiles/<name>`, or `None` for the default root.
pub fn profile_name_for_root(profile_root: &Path) -> Option<String> {
    if profile_root
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "profiles")
    {
        profile_root
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    } else {
        None
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn current_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(rustix::process::getuid().as_raw())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn sanitize_windows_name(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// Deterministic PATH baked into service definitions: the CLI's directory (so helper binaries it
/// spawns are found), node dirs under the profile home, then the standard system directories.
pub fn service_path_env(executable: &Path, profile_root: &Path) -> String {
    let mut dirs: Vec<String> = Vec::new();
    let mut push = |value: String| {
        if !value.is_empty() && !dirs.contains(&value) {
            dirs.push(value);
        }
    };
    if let Some(parent) = executable.parent()
        && !parent.as_os_str().is_empty()
    {
        push(parent.display().to_string());
    }
    push(profile_root.join("node/bin").display().to_string());
    push(profile_root.join("node_modules/.bin").display().to_string());
    for dir in ["/usr/local/bin", "/usr/bin", "/bin"] {
        push(dir.to_owned());
    }
    dirs.join(":")
}

/// Extract the `HERMES_HOME` pinned by a generated service definition (systemd unit, launchd plist,
/// Windows launcher, or s6 run script), or `None` when absent. Used to refuse mutating another
/// install's service.
pub fn definition_pinned_home(backend: ServiceBackend, content: &str) -> Option<String> {
    match backend {
        ServiceBackend::Systemd => content.lines().find_map(|line| {
            let line = line.trim();
            let value = line.strip_prefix("Environment=")?;
            let value = value.trim_matches('"');
            value
                .strip_prefix("HERMES_HOME=")
                .map(unescape_systemd_home)
        }),
        ServiceBackend::Launchd => {
            let marker = "<key>HERMES_HOME</key>";
            let rest = content.split_once(marker)?.1;
            let start = rest.find("<string>")? + "<string>".len();
            let rest = &rest[start..];
            let end = rest.find("</string>")?;
            Some(
                rest[..end]
                    .replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&amp;", "&"),
            )
        }
        ServiceBackend::Windows => {
            if let Some(line) = content
                .lines()
                .find_map(|line| line.trim().strip_prefix("set \"HERMES_HOME="))
            {
                return Some(line.trim_end_matches('"').to_owned());
            }
            let marker = "env.Item(\"HERMES_HOME\") = \"";
            let rest = content.split_once(marker)?.1;
            let end = rest.find('"')?;
            Some(rest[..end].to_owned())
        }
        ServiceBackend::S6 => content.lines().find_map(|line| {
            let line = line.trim();
            line.strip_prefix("export HERMES_HOME=")
                .map(|home| home.trim_matches('\'').trim_matches('"').to_owned())
        }),
    }
}

fn unescape_systemd_home(raw: &str) -> String {
    raw.replace("\\\"", "\"")
        .replace("\\\\", "\\")
        .replace("%%", "%")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(backend: ServiceBackend, os: TargetOs, profile: Option<&str>) -> ServiceContext {
        let root = PathBuf::from("/tmp/hermes-test");
        let profile_root = match profile {
            Some(name) => root.join("profiles").join(name),
            None => root.clone(),
        };
        let mut ctx = ServiceContext {
            backend,
            os,
            system: false,
            run_as_user: None,
            state_root: root.clone(),
            profile_root,
            profile: profile.map(str::to_owned),
            account_home: PathBuf::from("/home/tester"),
            executable: PathBuf::from("/opt/hermes/bin/hermes"),
            xdg_config_home: None,
            appdata: None,
            s6_scandir: PathBuf::from("/run/hermes-service"),
            s6_static_scandir: PathBuf::from("/run/service"),
            uid: Some(501),
            path_env: "/usr/bin:/bin".to_owned(),
            overlay: BTreeMap::new(),
        };
        if ctx.system {
            ctx.xdg_config_home = None;
        }
        ctx
    }

    #[test]
    fn default_and_named_identities_match_upstream() {
        let default = context(ServiceBackend::Systemd, TargetOs::Linux, None);
        assert_eq!(default.service_name(), "hermes-gateway");
        assert_eq!(default.launchd_label(), "ai.hermes.gateway");
        assert_eq!(default.windows_task_name(), "Hermes_Gateway");
        assert_eq!(
            default.systemd_unit_path(),
            PathBuf::from("/home/tester/.config/systemd/user/hermes-gateway.service")
        );
        assert_eq!(
            default.launchd_plist_path(),
            PathBuf::from("/home/tester/Library/LaunchAgents/ai.hermes.gateway.plist")
        );

        let named = context(ServiceBackend::Systemd, TargetOs::Linux, Some("coder"));
        assert_eq!(named.service_name(), "hermes-gateway-coder");
        assert_eq!(named.launchd_label(), "ai.hermes.gateway-coder");
        assert_eq!(named.windows_task_name(), "Hermes_Gateway_coder");
        assert_eq!(named.s6_service_name(), "gateway-coder");
        assert_eq!(
            named.systemd_unit_path(),
            PathBuf::from("/home/tester/.config/systemd/user/hermes-gateway-coder.service")
        );
    }

    #[test]
    fn xdg_system_scope_and_windows_paths_are_cross_platform() {
        let mut system = context(ServiceBackend::Systemd, TargetOs::Linux, Some("coder"));
        system.system = true;
        assert_eq!(
            system.systemd_unit_path(),
            PathBuf::from("/etc/systemd/system/hermes-gateway-coder.service")
        );

        let mut xdg = context(ServiceBackend::Systemd, TargetOs::Linux, None);
        xdg.xdg_config_home = Some(PathBuf::from("/cfg"));
        assert_eq!(
            xdg.systemd_unit_path(),
            PathBuf::from("/cfg/systemd/user/hermes-gateway.service")
        );

        let windows = context(ServiceBackend::Windows, TargetOs::Windows, Some("coder"));
        assert_eq!(
            windows.windows_cmd_path(),
            PathBuf::from(
                "/tmp/hermes-test/profiles/coder/gateway-service/Hermes_Gateway_coder.cmd"
            )
        );
        assert_eq!(
            windows.windows_startup_entry_path(),
            PathBuf::from(
                "/home/tester/AppData/Roaming/Microsoft/Windows/Start Menu/Programs/Startup/Hermes_Gateway_coder.vbs"
            )
        );
    }

    #[test]
    fn pinned_home_parsing_covers_each_definition_kind() {
        assert_eq!(
            definition_pinned_home(
                ServiceBackend::Systemd,
                "[Service]\nEnvironment=\"HERMES_HOME=/home/a/.hermes/profiles/coder\"\n"
            )
            .as_deref(),
            Some("/home/a/.hermes/profiles/coder")
        );
        assert_eq!(
            definition_pinned_home(
                ServiceBackend::Launchd,
                "<key>EnvironmentVariables</key><dict><key>HERMES_HOME</key><string>/home/a/.hermes</string></dict>"
            )
            .as_deref(),
            Some("/home/a/.hermes")
        );
        assert_eq!(
            definition_pinned_home(
                ServiceBackend::Windows,
                "set \"HERMES_HOME=C:\\Users\\a\\.hermes\"\r\n"
            )
            .as_deref(),
            Some("C:\\Users\\a\\.hermes")
        );
        assert_eq!(
            definition_pinned_home(
                ServiceBackend::S6,
                "#!/command/with-contenv sh\nexport HERMES_HOME=/opt/data\n"
            )
            .as_deref(),
            Some("/opt/data")
        );
    }
}
