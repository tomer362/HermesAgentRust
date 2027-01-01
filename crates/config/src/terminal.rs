use std::collections::BTreeMap;
use std::io;

use saphyr::Scalar;

use crate::yaml::{document_for, field, scalar};

/// The `terminal` section settings the port can read: the execution backend (upstream's
/// `TERMINAL_ENV`, default `local`), the default command timeout, the configured cwd, the
/// sandbox home mode, environment lifetime, auto-notify for waits, client env passthrough and
/// Docker settings. `terminal.timeout` drives the default command timeout; the Docker values are
/// consumed by the Docker backend in `hermes-exec`.
#[derive(Clone, Debug, PartialEq)]
pub struct TerminalConfig {
    pub backend: String,
    pub timeout: u64,
    pub cwd: String,
    pub home_mode: String,
    pub lifetime_seconds: u64,
    pub process_wait_auto_notify: bool,
    pub client_env_passthrough: Vec<String>,
    pub docker_image: String,
    pub docker_forward_env: Vec<String>,
    pub docker_env: BTreeMap<String, String>,
    pub docker_volumes: Vec<String>,
    pub docker_mount_cwd_to_workspace: bool,
    pub docker_network: bool,
    pub docker_extra_args: Vec<String>,
    pub docker_shm_size: String,
    pub docker_run_as_host_user: bool,
    pub docker_snap_compat: bool,
    pub docker_persist_across_processes: bool,
    pub docker_shared_container_key: String,
    pub docker_orphan_reaper: bool,
    pub docker_image_pinned: bool,
    pub container_cpu: f64,
    pub container_memory: u64,
    pub container_disk: u64,
    pub container_persistent: bool,
    /// Carry exported env vars between shell commands (`TERMINAL_LOCAL_PERSISTENT`).
    pub persistent_shell: bool,
    /// Carry exported env vars between local shell commands (`TERMINAL_LOCAL_PERSISTENT`).
    pub local_persistent: bool,
    pub degraded_mode: String,
    pub temp_dir: String,
    /// CSS font family for the desktop app's terminal pane (upstream `terminal.font_family`).
    pub font_family: String,
    /// Seconds between SIGTERM and escalated SIGKILL for host process trees.
    pub daemon_term_grace_seconds: f64,
    /// Max seconds a one-shot CLI run lingers for notify-on-complete background jobs.
    pub oneshot_completion_wait_seconds: f64,
    /// Refuse to extract a remote sync-back archive larger than this (bytes).
    pub sync_back_max_bytes: u64,
    pub env_passthrough: Vec<String>,
    pub shell_init_files: Vec<String>,
    pub auto_source_bashrc: bool,
    pub modal_mode: String,
    pub modal_image: String,
    pub daytona_image: String,
    pub vercel_runtime: String,
    pub vercel_image: String,
    pub ssh_host: String,
    pub ssh_user: String,
    pub ssh_port: u16,
    pub ssh_key: String,
    pub ssh_persistent: bool,
    /// Optional `IdentityAgent` for the SSH client (empty keeps ssh-agent/config default).
    pub ssh_agent: String,
    /// Extra OpenSSH `-o` options applied to `ssh`/`scp`.
    pub ssh_options: Vec<String>,
    /// Profile-relative credential files synced to remote backends (master stores refused).
    pub credential_files: Vec<String>,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            backend: "local".into(),
            timeout: 180,
            cwd: ".".into(),
            home_mode: "auto".into(),
            lifetime_seconds: 300,
            process_wait_auto_notify: true,
            client_env_passthrough: Vec::new(),
            docker_image: "nousresearch/hermes-sandbox:desktop".into(),
            docker_forward_env: Vec::new(),
            docker_env: BTreeMap::new(),
            docker_volumes: Vec::new(),
            docker_mount_cwd_to_workspace: false,
            docker_network: true,
            docker_extra_args: Vec::new(),
            docker_shm_size: "1g".into(),
            docker_run_as_host_user: false,
            docker_snap_compat: false,
            docker_persist_across_processes: true,
            docker_shared_container_key: String::new(),
            docker_orphan_reaper: true,
            docker_image_pinned: false,
            container_cpu: 1.0,
            container_memory: 5120,
            container_disk: 51200,
            container_persistent: true,
            persistent_shell: true,
            local_persistent: true,
            degraded_mode: "warn".into(),
            temp_dir: String::new(),
            font_family: String::new(),
            daemon_term_grace_seconds: 2.0,
            oneshot_completion_wait_seconds: 600.0,
            sync_back_max_bytes: 2 * 1024 * 1024 * 1024,
            env_passthrough: Vec::new(),
            shell_init_files: Vec::new(),
            auto_source_bashrc: true,
            modal_mode: "auto".into(),
            modal_image: "nousresearch/hermes-sandbox:desktop".into(),
            daytona_image: "nousresearch/hermes-sandbox:desktop".into(),
            vercel_runtime: String::new(),
            vercel_image: "vercel/sandbox/universal:latest".into(),
            ssh_host: String::new(),
            ssh_user: String::new(),
            ssh_port: 22,
            ssh_key: String::new(),
            ssh_persistent: true,
            ssh_agent: String::new(),
            ssh_options: Vec::new(),
            credential_files: Vec::new(),
        }
    }
}

impl TerminalConfig {
    /// A missing or non-mapping `terminal` section keeps every default; malformed scalars keep
    /// their own default instead of failing the whole section.
    pub fn parse(document: &str) -> io::Result<Self> {
        Self::parse_inner(document, None::<fn(&str) -> Option<String>>)
    }

    /// Parse config YAML, then backfill settings the `terminal` section did not declare from
    /// `TERMINAL_*` environment variables (the bridge upstream's launcher applies before the
    /// terminal tool reads its environment). Explicit config keys always win.
    pub fn parse_with_env<F>(document: &str, env: F) -> io::Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        Self::parse_inner(document, Some(env))
    }

    fn parse_inner<F>(document: &str, env: Option<F>) -> io::Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut config = Self::default();
        let root = document_for(document)?;
        let section = root
            .as_ref()
            .and_then(|root| field(root, "terminal"))
            .filter(|section| section.is_mapping());
        let declared = |name: &str| section.and_then(|s| field(s, name)).is_some();

        if let Some(section) = section {
            if let Some(node) = field(section, "backend") {
                match scalar(node) {
                    Some(Scalar::String(text)) if !text.trim().is_empty() => {
                        config.backend = text.trim().to_owned();
                    }
                    Some(Scalar::Boolean(flag)) => {
                        config.backend = if flag { "True" } else { "False" }.to_owned();
                    }
                    Some(Scalar::Integer(number)) => config.backend = number.to_string(),
                    _ => {}
                }
            }
            if let Some(Scalar::Integer(number)) = field(section, "timeout").and_then(scalar)
                && number > 0
            {
                config.timeout = number as u64;
            }
            if let Some(Scalar::String(text)) = field(section, "cwd").and_then(scalar)
                && !text.trim().is_empty()
            {
                config.cwd = text.trim().to_owned();
            }
            if let Some(Scalar::String(text)) = field(section, "home_mode").and_then(scalar)
                && !text.trim().is_empty()
            {
                config.home_mode = text.trim().to_ascii_lowercase();
            }
            if let Some(Scalar::Integer(number)) =
                field(section, "lifetime_seconds").and_then(scalar)
                && number > 0
            {
                config.lifetime_seconds = number as u64;
            }
            if let Some(flag) = field(section, "process_wait_auto_notify").and_then(truthy) {
                config.process_wait_auto_notify = flag;
            }
            if let Some(flag) = field(section, "docker_mount_cwd_to_workspace").and_then(truthy) {
                config.docker_mount_cwd_to_workspace = flag;
            }
            if let Some(node) = field(section, "client_env_passthrough")
                && let Some(sequence) = node.as_sequence()
            {
                config.client_env_passthrough = string_list(sequence);
            }
            if let Some(text) = field(section, "docker_image")
                .and_then(scalar)
                .and_then(scalar_string)
                && !text.trim().is_empty()
            {
                config.docker_image = text.trim().to_owned();
            }
            if let Some(node) = field(section, "docker_forward_env")
                && let Some(sequence) = node.as_sequence()
            {
                config.docker_forward_env = string_list(sequence);
            }
            if let Some(node) = field(section, "docker_env")
                && let Some(mapping) = node.as_mapping()
            {
                config.docker_env = env_mapping(mapping);
            }
            if let Some(node) = field(section, "docker_volumes")
                && let Some(sequence) = node.as_sequence()
            {
                config.docker_volumes = string_list(sequence);
            }
            if let Some(flag) = field(section, "docker_network").and_then(truthy) {
                config.docker_network = flag;
            }
            if let Some(node) = field(section, "docker_extra_args")
                && let Some(sequence) = node.as_sequence()
            {
                config.docker_extra_args = string_list_keep(sequence);
            }
            if let Some(text) = field(section, "docker_shm_size")
                .and_then(scalar)
                .and_then(scalar_string)
            {
                config.docker_shm_size = text.trim().to_owned();
            }
            if let Some(flag) = field(section, "docker_run_as_host_user").and_then(truthy) {
                config.docker_run_as_host_user = flag;
            }
            if let Some(flag) = field(section, "docker_snap_compat").and_then(truthy) {
                config.docker_snap_compat = flag;
            }
            if let Some(flag) = field(section, "docker_persist_across_processes").and_then(truthy) {
                config.docker_persist_across_processes = flag;
            }
            if let Some(text) = field(section, "docker_shared_container_key")
                .and_then(scalar)
                .and_then(scalar_string)
            {
                config.docker_shared_container_key = text.trim().to_owned();
            }
            if let Some(flag) = field(section, "docker_orphan_reaper").and_then(truthy) {
                config.docker_orphan_reaper = flag;
            }
            if let Some(flag) = field(section, "docker_image_pinned").and_then(truthy) {
                config.docker_image_pinned = flag;
            }
            if let Some(number) = field(section, "container_cpu")
                .and_then(scalar)
                .and_then(number_f64)
                && number > 0.0
            {
                config.container_cpu = number;
            }
            if let Some(number) = field(section, "container_memory")
                .and_then(scalar)
                .and_then(number_u64)
                && number > 0
            {
                config.container_memory = number;
            }
            if let Some(number) = field(section, "container_disk")
                .and_then(scalar)
                .and_then(number_u64)
            {
                config.container_disk = number;
            }
            if let Some(flag) = field(section, "container_persistent").and_then(truthy) {
                config.container_persistent = flag;
            }
            if let Some(flag) = field(section, "persistent_shell").and_then(truthy) {
                config.persistent_shell = flag;
            }
            if let Some(flag) = field(section, "local_persistent").and_then(truthy) {
                config.local_persistent = flag;
            }
            if let Some(text) = field(section, "degraded_mode")
                .and_then(scalar)
                .and_then(scalar_string)
                && !text.trim().is_empty()
            {
                config.degraded_mode = text.trim().to_ascii_lowercase();
            }
            if let Some(text) = field(section, "temp_dir")
                .and_then(scalar)
                .and_then(scalar_string)
            {
                config.temp_dir = text.trim().to_owned();
            }
            if let Some(text) = field(section, "font_family")
                .and_then(scalar)
                .and_then(scalar_string)
            {
                config.font_family = text.trim().to_owned();
            }
            if let Some(number) = field(section, "daemon_term_grace_seconds")
                .and_then(scalar)
                .and_then(number_f64)
                && number.is_finite()
            {
                config.daemon_term_grace_seconds = number.max(0.0);
            }
            if let Some(number) = field(section, "oneshot_completion_wait_seconds")
                .and_then(scalar)
                .and_then(number_f64)
                && number.is_finite()
            {
                config.oneshot_completion_wait_seconds = number.max(0.0);
            }
            if let Some(number) = field(section, "sync_back_max_bytes")
                .and_then(scalar)
                .and_then(number_u64)
                && number > 0
            {
                config.sync_back_max_bytes = number;
            }
            if let Some(node) = field(section, "env_passthrough")
                && let Some(sequence) = node.as_sequence()
            {
                config.env_passthrough = string_list(sequence);
            }
            if let Some(node) = field(section, "shell_init_files")
                && let Some(sequence) = node.as_sequence()
            {
                config.shell_init_files = string_list(sequence);
            }
            if let Some(flag) = field(section, "auto_source_bashrc").and_then(truthy) {
                config.auto_source_bashrc = flag;
            }
            if let Some(text) = field(section, "modal_mode")
                .and_then(scalar)
                .and_then(scalar_string)
                && !text.trim().is_empty()
            {
                config.modal_mode = text.trim().to_ascii_lowercase();
            }
            if let Some(text) = field(section, "modal_image")
                .and_then(scalar)
                .and_then(scalar_string)
                && !text.trim().is_empty()
            {
                config.modal_image = text.trim().to_owned();
            }
            if let Some(text) = field(section, "daytona_image")
                .and_then(scalar)
                .and_then(scalar_string)
                && !text.trim().is_empty()
            {
                config.daytona_image = text.trim().to_owned();
            }
            if let Some(text) = field(section, "vercel_runtime")
                .and_then(scalar)
                .and_then(scalar_string)
            {
                config.vercel_runtime = text.trim().to_owned();
            }
            if let Some(text) = field(section, "vercel_image")
                .and_then(scalar)
                .and_then(scalar_string)
                && !text.trim().is_empty()
            {
                config.vercel_image = text.trim().to_owned();
            }
            if let Some(text) = field(section, "ssh_host")
                .and_then(scalar)
                .and_then(scalar_string)
            {
                config.ssh_host = text.trim().to_owned();
            }
            if let Some(text) = field(section, "ssh_user")
                .and_then(scalar)
                .and_then(scalar_string)
            {
                config.ssh_user = text.trim().to_owned();
            }
            if let Some(number) = field(section, "ssh_port")
                .and_then(scalar)
                .and_then(number_u64)
                && (1..=65535).contains(&number)
            {
                config.ssh_port = number as u16;
            }
            if let Some(text) = field(section, "ssh_key")
                .and_then(scalar)
                .and_then(scalar_string)
            {
                config.ssh_key = text.trim().to_owned();
            }
            if let Some(flag) = field(section, "ssh_persistent").and_then(truthy) {
                config.ssh_persistent = flag;
            }
            if let Some(text) = field(section, "ssh_agent")
                .and_then(scalar)
                .and_then(scalar_string)
            {
                config.ssh_agent = text.trim().to_owned();
            }
            if let Some(node) = field(section, "ssh_options")
                && let Some(sequence) = node.as_sequence()
            {
                config.ssh_options = string_list(sequence);
            }
            if let Some(node) = field(section, "credential_files")
                && let Some(sequence) = node.as_sequence()
            {
                config.credential_files = string_list(sequence);
            }
        }

        // Upstream derives SSH env carry-over from `terminal.persistent_shell` unless
        // `ssh_persistent` / TERMINAL_SSH_PERSISTENT explicitly overrides it.
        let mut ssh_persistent_explicit = declared("ssh_persistent");
        if let Some(env) = env {
            let get = |name: &str| env(name).filter(|value| !value.is_empty());
            if !declared("backend")
                && let Some(value) = get("TERMINAL_ENV")
            {
                config.backend = value.trim().to_owned();
            }
            if !declared("timeout")
                && let Some(value) =
                    get("TERMINAL_TIMEOUT").and_then(|v| v.trim().parse::<u64>().ok())
                && value > 0
            {
                config.timeout = value;
            }
            if !declared("cwd")
                && let Some(value) = get("TERMINAL_CWD")
                && !value.trim().is_empty()
            {
                config.cwd = value.trim().to_owned();
            }
            if !declared("docker_image")
                && let Some(value) = get("TERMINAL_DOCKER_IMAGE")
                && !value.trim().is_empty()
            {
                config.docker_image = value.trim().to_owned();
            }
            if !declared("docker_image_pinned")
                && let Some(value) = get("TERMINAL_DOCKER_IMAGE_PINNED")
            {
                config.docker_image_pinned = env_bool(&value, config.docker_image_pinned);
            }
            if !declared("docker_forward_env")
                && let Some(value) = get("TERMINAL_DOCKER_FORWARD_ENV")
                && let Ok(names) = serde_json::from_str::<Vec<String>>(&value)
            {
                config.docker_forward_env = names
                    .into_iter()
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
                    .collect();
            }
            if !declared("docker_env")
                && let Some(value) = get("TERMINAL_DOCKER_ENV")
                && let Ok(map) =
                    serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&value)
            {
                config.docker_env = map
                    .into_iter()
                    .filter_map(|(key, value)| json_scalar(&value).map(|value| (key, value)))
                    .collect();
            }
            if !declared("docker_volumes")
                && let Some(value) = get("TERMINAL_DOCKER_VOLUMES")
                && let Ok(items) = serde_json::from_str::<Vec<String>>(&value)
            {
                config.docker_volumes = items
                    .into_iter()
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
                    .collect();
            }
            if !declared("docker_mount_cwd_to_workspace")
                && let Some(value) = get("TERMINAL_DOCKER_MOUNT_CWD_TO_WORKSPACE")
            {
                config.docker_mount_cwd_to_workspace =
                    env_bool(&value, config.docker_mount_cwd_to_workspace);
            }
            if !declared("docker_network")
                && let Some(value) = get("TERMINAL_DOCKER_NETWORK")
            {
                config.docker_network = env_bool(&value, config.docker_network);
            }
            if !declared("docker_extra_args")
                && let Some(value) = get("TERMINAL_DOCKER_EXTRA_ARGS")
                && let Ok(items) = serde_json::from_str::<Vec<String>>(&value)
            {
                config.docker_extra_args = items;
            }
            if !declared("docker_shm_size")
                && let Some(value) = get("TERMINAL_DOCKER_SHM_SIZE")
            {
                config.docker_shm_size = value.trim().to_owned();
            }
            if !declared("docker_run_as_host_user")
                && let Some(value) = get("TERMINAL_DOCKER_RUN_AS_HOST_USER")
            {
                config.docker_run_as_host_user = env_bool(&value, config.docker_run_as_host_user);
            }
            if !declared("docker_snap_compat")
                && let Some(value) = get("TERMINAL_DOCKER_SNAP_COMPAT")
            {
                config.docker_snap_compat = env_bool(&value, config.docker_snap_compat);
            }
            if !declared("docker_persist_across_processes")
                && let Some(value) = get("TERMINAL_DOCKER_PERSIST_ACROSS_PROCESSES")
            {
                config.docker_persist_across_processes =
                    env_bool(&value, config.docker_persist_across_processes);
            }
            if !declared("docker_shared_container_key")
                && let Some(value) = get("TERMINAL_DOCKER_SHARED_CONTAINER_KEY")
            {
                config.docker_shared_container_key = value.trim().to_owned();
            }
            if !declared("docker_orphan_reaper")
                && let Some(value) = get("TERMINAL_DOCKER_ORPHAN_REAPER")
            {
                config.docker_orphan_reaper = env_bool(&value, config.docker_orphan_reaper);
            }
            if !declared("container_cpu")
                && let Some(value) =
                    get("TERMINAL_CONTAINER_CPU").and_then(|v| v.trim().parse::<f64>().ok())
                && value > 0.0
            {
                config.container_cpu = value;
            }
            if !declared("container_memory")
                && let Some(value) =
                    get("TERMINAL_CONTAINER_MEMORY").and_then(|v| v.trim().parse::<u64>().ok())
                && value > 0
            {
                config.container_memory = value;
            }
            if !declared("container_disk")
                && let Some(value) =
                    get("TERMINAL_CONTAINER_DISK").and_then(|v| v.trim().parse::<u64>().ok())
            {
                config.container_disk = value;
            }
            if !declared("container_persistent")
                && let Some(value) = get("TERMINAL_CONTAINER_PERSISTENT")
            {
                config.container_persistent = env_bool(&value, config.container_persistent);
            }
            if !declared("persistent_shell")
                && let Some(value) = get("TERMINAL_PERSISTENT_SHELL")
            {
                config.persistent_shell = env_bool(&value, config.persistent_shell);
            }
            if !declared("local_persistent")
                && let Some(value) = get("TERMINAL_LOCAL_PERSISTENT")
            {
                config.local_persistent = env_bool(&value, config.local_persistent);
            }
            if !declared("degraded_mode")
                && let Some(value) = get("TERMINAL_DEGRADED_MODE")
                && !value.trim().is_empty()
            {
                config.degraded_mode = value.trim().to_ascii_lowercase();
            }
            if !declared("temp_dir")
                && let Some(value) = get("TERMINAL_TEMP_DIR")
            {
                config.temp_dir = value.trim().to_owned();
            }
            if !declared("sync_back_max_bytes")
                && let Some(value) = get("TERMINAL_SYNC_BACK_MAX_BYTES")
                && let Ok(number) = value.trim().parse::<u64>()
                && number > 0
            {
                config.sync_back_max_bytes = number;
            }
            if !declared("env_passthrough")
                && let Some(value) = get("TERMINAL_ENV_PASSTHROUGH")
                && let Ok(items) = serde_json::from_str::<Vec<String>>(&value)
            {
                config.env_passthrough = items
                    .into_iter()
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
                    .collect();
            }
            if !declared("shell_init_files")
                && let Some(value) = get("TERMINAL_SHELL_INIT_FILES")
                && let Ok(items) = serde_json::from_str::<Vec<String>>(&value)
            {
                config.shell_init_files = items
                    .into_iter()
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
                    .collect();
            }
            if !declared("auto_source_bashrc")
                && let Some(value) = get("TERMINAL_AUTO_SOURCE_BASHRC")
            {
                config.auto_source_bashrc = env_bool(&value, config.auto_source_bashrc);
            }
            if !declared("modal_mode")
                && let Some(value) = get("TERMINAL_MODAL_MODE")
                && !value.trim().is_empty()
            {
                config.modal_mode = value.trim().to_ascii_lowercase();
            }
            if !declared("modal_image")
                && let Some(value) = get("TERMINAL_MODAL_IMAGE")
                && !value.trim().is_empty()
            {
                config.modal_image = value.trim().to_owned();
            }
            if !declared("daytona_image")
                && let Some(value) = get("TERMINAL_DAYTONA_IMAGE")
                && !value.trim().is_empty()
            {
                config.daytona_image = value.trim().to_owned();
            }
            if !declared("vercel_runtime")
                && let Some(value) = get("TERMINAL_VERCEL_RUNTIME")
            {
                config.vercel_runtime = value.trim().to_owned();
            }
            if !declared("vercel_image")
                && let Some(value) = get("TERMINAL_VERCEL_IMAGE")
                && !value.trim().is_empty()
            {
                config.vercel_image = value.trim().to_owned();
            }
            if !declared("ssh_host")
                && let Some(value) = get("TERMINAL_SSH_HOST")
            {
                config.ssh_host = value.trim().to_owned();
            }
            if !declared("ssh_user")
                && let Some(value) = get("TERMINAL_SSH_USER")
            {
                config.ssh_user = value.trim().to_owned();
            }
            if !declared("ssh_port")
                && let Some(value) = get("TERMINAL_SSH_PORT")
                && let Ok(port) = value.trim().parse::<u16>()
                && port > 0
            {
                config.ssh_port = port;
            }
            if !declared("ssh_key")
                && let Some(value) = get("TERMINAL_SSH_KEY")
            {
                config.ssh_key = value.trim().to_owned();
            }
            if !declared("ssh_persistent")
                && let Some(value) = get("TERMINAL_SSH_PERSISTENT")
            {
                ssh_persistent_explicit = true;
                config.ssh_persistent = env_bool(&value, config.ssh_persistent);
            }
            if !declared("ssh_agent")
                && let Some(value) = get("TERMINAL_SSH_AGENT")
            {
                config.ssh_agent = value.trim().to_owned();
            }
            if !declared("ssh_options")
                && let Some(value) = get("TERMINAL_SSH_OPTIONS")
                && let Ok(items) = serde_json::from_str::<Vec<String>>(&value)
            {
                config.ssh_options = items
                    .into_iter()
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
                    .collect();
            }
            if !declared("credential_files")
                && let Some(value) = get("TERMINAL_CREDENTIAL_FILES")
                && let Ok(items) = serde_json::from_str::<Vec<String>>(&value)
            {
                config.credential_files = items
                    .into_iter()
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
                    .collect();
            }
        }
        if !ssh_persistent_explicit {
            config.ssh_persistent = config.persistent_shell;
        }
        Ok(config)
    }
}

fn scalar_string(scalar: Scalar<'_>) -> Option<String> {
    match scalar {
        Scalar::String(text) => Some(text.into_owned()),
        Scalar::Integer(number) => Some(number.to_string()),
        Scalar::FloatingPoint(number) => Some(number.to_string()),
        Scalar::Boolean(flag) => Some(if flag { "True" } else { "False" }.to_owned()),
        Scalar::Null => None,
    }
}

fn string_list(sequence: &[saphyr::Yaml<'_>]) -> Vec<String> {
    sequence
        .iter()
        .filter_map(|item| match scalar(item) {
            Some(Scalar::String(text)) if !text.trim().is_empty() => Some(text.trim().to_owned()),
            _ => None,
        })
        .collect()
}

fn string_list_keep(sequence: &[saphyr::Yaml<'_>]) -> Vec<String> {
    sequence
        .iter()
        .filter_map(|item| match scalar(item) {
            Some(Scalar::String(text)) => Some(text.into_owned()),
            _ => None,
        })
        .collect()
}

fn env_mapping(mapping: &saphyr::Mapping<'_>) -> BTreeMap<String, String> {
    mapping
        .iter()
        .filter_map(|(key, value)| {
            let Some(Scalar::String(key)) = scalar(key) else {
                return None;
            };
            let value = scalar(value).and_then(scalar_string)?;
            Some((key.into_owned(), value))
        })
        .collect()
}

fn number_f64(scalar: Scalar<'_>) -> Option<f64> {
    match scalar {
        Scalar::Integer(number) => Some(number as f64),
        Scalar::FloatingPoint(number) => Some(number.into_inner()),
        Scalar::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn number_u64(scalar: Scalar<'_>) -> Option<u64> {
    match scalar {
        Scalar::Integer(number) if number >= 0 => Some(number as u64),
        Scalar::FloatingPoint(number) if number.into_inner() >= 0.0 => {
            Some(number.into_inner() as u64)
        }
        Scalar::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn json_scalar(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        serde_json::Value::Bool(flag) => Some(if *flag { "True" } else { "False" }.to_owned()),
        _ => None,
    }
}

fn env_bool(value: &str, default: bool) -> bool {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => default,
    }
}

/// A YAML 1.1-style flag; `None` (null, a list, an unknown word) keeps the field's default.
fn truthy(node: &saphyr::Yaml<'_>) -> Option<bool> {
    match scalar(node) {
        Some(Scalar::Boolean(value)) => Some(value),
        Some(Scalar::Integer(value)) => Some(value != 0),
        Some(Scalar::String(text)) => match text.trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// `terminal.<key>` -> env var read by terminal tools (upstream `TERMINAL_CONFIG_ENV_MAP`).
const TERMINAL_CONFIG_ENV_KEYS: [(&str, &str); 44] = [
    ("backend", "TERMINAL_ENV"),
    ("modal_mode", "TERMINAL_MODAL_MODE"),
    ("degraded_mode", "TERMINAL_DEGRADED_MODE"),
    ("cwd", "TERMINAL_CWD"),
    ("temp_dir", "TERMINAL_TEMP_DIR"),
    ("sync_back_max_bytes", "TERMINAL_SYNC_BACK_MAX_BYTES"),
    ("timeout", "TERMINAL_TIMEOUT"),
    ("lifetime_seconds", "TERMINAL_LIFETIME_SECONDS"),
    ("docker_image", "TERMINAL_DOCKER_IMAGE"),
    ("docker_forward_env", "TERMINAL_DOCKER_FORWARD_ENV"),
    ("modal_image", "TERMINAL_MODAL_IMAGE"),
    ("daytona_image", "TERMINAL_DAYTONA_IMAGE"),
    ("vercel_runtime", "TERMINAL_VERCEL_RUNTIME"),
    ("vercel_image", "TERMINAL_VERCEL_IMAGE"),
    ("ssh_host", "TERMINAL_SSH_HOST"),
    ("ssh_user", "TERMINAL_SSH_USER"),
    ("ssh_port", "TERMINAL_SSH_PORT"),
    ("ssh_key", "TERMINAL_SSH_KEY"),
    ("ssh_persistent", "TERMINAL_SSH_PERSISTENT"),
    ("ssh_agent", "TERMINAL_SSH_AGENT"),
    ("ssh_options", "TERMINAL_SSH_OPTIONS"),
    ("credential_files", "TERMINAL_CREDENTIAL_FILES"),
    ("container_cpu", "TERMINAL_CONTAINER_CPU"),
    ("container_memory", "TERMINAL_CONTAINER_MEMORY"),
    ("container_disk", "TERMINAL_CONTAINER_DISK"),
    ("container_persistent", "TERMINAL_CONTAINER_PERSISTENT"),
    ("docker_volumes", "TERMINAL_DOCKER_VOLUMES"),
    ("docker_env", "TERMINAL_DOCKER_ENV"),
    (
        "docker_mount_cwd_to_workspace",
        "TERMINAL_DOCKER_MOUNT_CWD_TO_WORKSPACE",
    ),
    ("docker_network", "TERMINAL_DOCKER_NETWORK"),
    ("docker_extra_args", "TERMINAL_DOCKER_EXTRA_ARGS"),
    ("docker_shm_size", "TERMINAL_DOCKER_SHM_SIZE"),
    (
        "docker_run_as_host_user",
        "TERMINAL_DOCKER_RUN_AS_HOST_USER",
    ),
    ("docker_snap_compat", "TERMINAL_DOCKER_SNAP_COMPAT"),
    (
        "docker_persist_across_processes",
        "TERMINAL_DOCKER_PERSIST_ACROSS_PROCESSES",
    ),
    (
        "docker_shared_container_key",
        "TERMINAL_DOCKER_SHARED_CONTAINER_KEY",
    ),
    ("docker_orphan_reaper", "TERMINAL_DOCKER_ORPHAN_REAPER"),
    ("sandbox_dir", "TERMINAL_SANDBOX_DIR"),
    ("persistent_shell", "TERMINAL_PERSISTENT_SHELL"),
    ("local_persistent", "TERMINAL_LOCAL_PERSISTENT"),
    ("env_passthrough", "TERMINAL_ENV_PASSTHROUGH"),
    ("shell_init_files", "TERMINAL_SHELL_INIT_FILES"),
    ("auto_source_bashrc", "TERMINAL_AUTO_SOURCE_BASHRC"),
    ("home_mode", "TERMINAL_HOME_MODE"),
];

pub fn terminal_config_env_map() -> impl Iterator<Item = (&'static str, &'static str)> {
    TERMINAL_CONFIG_ENV_KEYS.iter().copied()
}

/// Env var mirrored by a `terminal.*` config key.
pub fn terminal_config_env_var_for_key(key: &str) -> Option<&'static str> {
    let rest = key.strip_prefix("terminal.")?;
    TERMINAL_CONFIG_ENV_KEYS
        .iter()
        .find_map(|(name, var)| (*name == rest).then_some(*var))
}

fn terminal_env_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Bool(flag) => if *flag { "True" } else { "False" }.to_owned(),
        serde_json::Value::Null => "None".to_owned(),
        serde_json::Value::Number(number) => number.to_string(),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => python_json(value),
    }
}

fn python_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "null".to_owned(),
        serde_json::Value::Bool(flag) => if *flag { "true" } else { "false" }.to_owned(),
        serde_json::Value::Number(number) => number.to_string(),
        serde_json::Value::String(text) => serde_json::to_string(text).unwrap_or_default(),
        serde_json::Value::Array(items) => format!(
            "[{}]",
            items.iter().map(python_json).collect::<Vec<_>>().join(", ")
        ),
        serde_json::Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, value)| format!(
                    "{}: {}",
                    serde_json::to_string(key).unwrap_or_default(),
                    python_json(value)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn terminal_config_value_is_bridgeable(key: &str, value: &serde_json::Value) -> bool {
    !(key == "cwd"
        && matches!(
            value.as_str().unwrap_or_default().trim(),
            "." | "auto" | "cwd"
        ))
}

/// Env vars explicitly owned by a raw `terminal` config section.
pub fn terminal_config_owned_env_vars(
    terminal_config: Option<&serde_json::Value>,
) -> std::collections::BTreeSet<String> {
    let Some(terminal) = terminal_config.and_then(serde_json::Value::as_object) else {
        return std::collections::BTreeSet::new();
    };
    TERMINAL_CONFIG_ENV_KEYS
        .iter()
        .filter(|(key, _)| {
            terminal
                .get(*key)
                .is_some_and(|value| terminal_config_value_is_bridgeable(key, value))
        })
        .map(|(_, env_var)| (*env_var).to_owned())
        .collect()
}

fn expand_tilde_path(value: &str) -> String {
    if let Some(rest) = value.strip_prefix('~')
        && (rest.is_empty() || rest.starts_with(['/', '\\']))
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return std::path::Path::new(&home)
            .join(rest.trim_start_matches(['/', '\\']))
            .display()
            .to_string();
    }
    value.to_owned()
}

fn is_ssh_remote_tilde_cwd(backend: &str, cwd: &str) -> bool {
    backend.trim().eq_ignore_ascii_case("ssh") && (cwd == "~" || cwd.starts_with("~/"))
}

/// Bridge `terminal.*` config into the env vars terminal tools read (upstream
/// `apply_terminal_config_to_env`). Explicit keys in the user's raw `terminal` section override
/// matching env values; merged defaults only backfill missing env vars.
pub fn apply_terminal_config_to_env(
    env: &mut std::collections::BTreeMap<String, String>,
    config: &serde_json::Value,
    raw_terminal: Option<&serde_json::Value>,
    override_pin: Option<bool>,
    config_is_explicit: bool,
) {
    let raw_terminal_obj = raw_terminal.and_then(serde_json::Value::as_object);
    let file_has_terminal = raw_terminal_obj.is_some();
    let should_override = override_pin.unwrap_or(file_has_terminal);
    let Some(terminal) = config
        .get("terminal")
        .and_then(serde_json::Value::as_object)
    else {
        return;
    };
    let explicit_keys: Vec<&str> = if config_is_explicit {
        terminal.keys().map(String::as_str).collect()
    } else {
        raw_terminal_obj
            .map(|raw| raw.keys().map(String::as_str).collect())
            .unwrap_or_default()
    };
    let config_backend = terminal
        .get("backend")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let env_backend = env.get("TERMINAL_ENV").cloned();
    let backend =
        if config_is_explicit || raw_terminal_obj.is_some_and(|raw| raw.contains_key("backend")) {
            config_backend.or(env_backend).unwrap_or_default()
        } else {
            env_backend.or(config_backend).unwrap_or_default()
        };
    if should_override && explicit_keys.contains(&"docker_image") {
        env.insert("TERMINAL_DOCKER_IMAGE_PINNED".to_owned(), "1".to_owned());
    } else if !env.contains_key("TERMINAL_DOCKER_IMAGE_PINNED") {
        let pinned = env.contains_key("TERMINAL_DOCKER_IMAGE");
        env.insert(
            "TERMINAL_DOCKER_IMAGE_PINNED".to_owned(),
            if pinned { "1" } else { "0" }.to_owned(),
        );
    }
    for (cfg_key, env_var) in terminal_config_env_map() {
        let Some(value) = terminal.get(cfg_key) else {
            continue;
        };
        if !terminal_config_value_is_bridgeable(cfg_key, value) {
            continue;
        }
        let mut value = value.clone();
        if cfg_key == "cwd"
            && let Some(text) = value.as_str()
            && !is_ssh_remote_tilde_cwd(&backend, text.trim())
        {
            value = serde_json::Value::String(expand_tilde_path(text));
        }
        if (should_override && explicit_keys.contains(&cfg_key)) || !env.contains_key(env_var) {
            env.insert(env_var.to_owned(), terminal_env_value(&value));
        }
    }
}

pub fn terminal_value_for_env(value: &serde_json::Value) -> String {
    terminal_env_value(value)
}

/// `_terminal_env_value` for the complete per-profile policy scope: list/dict config values
/// are serialized as JSON so `json.loads` / serde consumers accept them.
pub fn terminal_policy_env_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            serde_json::to_string(value).unwrap_or_default()
        }
        other => terminal_env_value(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_local() {
        assert_eq!(TerminalConfig::parse("").unwrap().backend, "local");
        assert_eq!(
            TerminalConfig::parse("terminal:\n  cwd: .\n")
                .unwrap()
                .backend,
            "local"
        );
        assert_eq!(
            TerminalConfig::parse("terminal:\n  backend: ''\n")
                .unwrap()
                .backend,
            "local"
        );
    }

    #[test]
    fn reads_the_backend() {
        assert_eq!(
            TerminalConfig::parse("terminal:\n  backend: docker\n")
                .unwrap()
                .backend,
            "docker"
        );
    }
    #[test]
    fn reads_timeout_and_cwd() {
        let config = TerminalConfig::parse("terminal:\n  timeout: 42\n  cwd: /work\n").unwrap();
        assert_eq!(config.timeout, 42);
        assert_eq!(config.cwd, "/work");
        let invalid = TerminalConfig::parse("terminal:\n  timeout: 0\n").unwrap();
        assert_eq!(invalid.timeout, 180);
    }

    #[test]
    fn reads_flags_lifetime_and_passthrough() {
        let config = TerminalConfig::parse(
            "terminal:\n  home_mode: MANUAL\n  lifetime_seconds: 120\n  process_wait_auto_notify: false\n  client_env_passthrough: [A, B]\n  docker_mount_cwd_to_workspace: yes\n",
        )
        .unwrap();
        assert_eq!(config.home_mode, "manual");
        assert_eq!(config.lifetime_seconds, 120);
        assert!(!config.process_wait_auto_notify);
        assert_eq!(config.client_env_passthrough, vec!["A", "B"]);
        assert!(config.docker_mount_cwd_to_workspace);
    }

    #[test]
    fn reads_docker_settings() {
        let config = TerminalConfig::parse(
            "terminal:\n  backend: docker\n  docker_image: custom/image:tag\n  docker_forward_env: [TOKEN, EMPTY]\n  docker_env:\n    FOO: bar\n    COUNT: 3\n    FLAG: true\n  docker_volumes:\n    - /tmp/a:/a\n  docker_network: false\n  docker_extra_args: ['--user', '1009:1009']\n  docker_shm_size: 256m\n  docker_run_as_host_user: yes\n  docker_snap_compat: true\n  docker_persist_across_processes: false\n  docker_shared_container_key: team/box\n  docker_orphan_reaper: false\n  docker_image_pinned: true\n  container_cpu: 2.5\n  container_memory: 2048\n  container_disk: 0\n  container_persistent: false\n",
        )
        .unwrap();
        assert_eq!(config.backend, "docker");
        assert_eq!(config.docker_image, "custom/image:tag");
        assert_eq!(config.docker_forward_env, vec!["TOKEN", "EMPTY"]);
        assert_eq!(
            config.docker_env.get("FOO").map(String::as_str),
            Some("bar")
        );
        assert_eq!(
            config.docker_env.get("COUNT").map(String::as_str),
            Some("3")
        );
        assert_eq!(
            config.docker_env.get("FLAG").map(String::as_str),
            Some("True")
        );
        assert_eq!(config.docker_volumes, vec!["/tmp/a:/a"]);
        assert!(!config.docker_network);
        assert_eq!(config.docker_extra_args, vec!["--user", "1009:1009"]);
        assert_eq!(config.docker_shm_size, "256m");
        assert!(config.docker_run_as_host_user);
        assert!(config.docker_snap_compat);
        assert!(!config.docker_persist_across_processes);
        assert_eq!(config.docker_shared_container_key, "team/box");
        assert!(!config.docker_orphan_reaper);
        assert!(config.docker_image_pinned);
        assert_eq!(config.container_cpu, 2.5);
        assert_eq!(config.container_memory, 2048);
        assert_eq!(config.container_disk, 0);
        assert!(!config.container_persistent);
    }

    #[test]
    fn env_backfills_omitted_keys_but_config_wins() {
        let document = "terminal:\n  backend: docker\n  docker_image: from-config\n";
        let env = |name: &str| match name {
            "TERMINAL_ENV" => Some("ssh".to_owned()),
            "TERMINAL_DOCKER_IMAGE" => Some("from-env".to_owned()),
            "TERMINAL_DOCKER_NETWORK" => Some("false".to_owned()),
            "TERMINAL_DOCKER_ENV" => Some("{\"A\":\"1\",\"B\":2}".to_owned()),
            "TERMINAL_TIMEOUT" => Some("77".to_owned()),
            _ => None,
        };
        let config = TerminalConfig::parse_with_env(document, env).unwrap();
        assert_eq!(config.backend, "docker");
        assert_eq!(config.docker_image, "from-config");
        assert!(!config.docker_network);
        assert_eq!(config.docker_env.get("A").map(String::as_str), Some("1"));
        assert_eq!(config.docker_env.get("B").map(String::as_str), Some("2"));
        assert_eq!(config.timeout, 77);
    }

    #[test]
    fn null_or_unknown_flags_keep_their_defaults() {
        let config = TerminalConfig::parse(
            "terminal:\n  process_wait_auto_notify: maybe\n  docker_mount_cwd_to_workspace:\n",
        )
        .unwrap();
        assert!(config.process_wait_auto_notify);
        assert!(!config.docker_mount_cwd_to_workspace);
    }

    #[test]
    fn defaults_agree_with_the_typed_schema() {
        let schema = crate::schema::Config::default().terminal;
        let config = TerminalConfig::default();
        assert_eq!(config.backend, schema.backend);
        assert_eq!(config.timeout as i64, schema.timeout);
        assert_eq!(config.cwd, schema.cwd);
        assert_eq!(config.home_mode, schema.home_mode);
        assert_eq!(config.lifetime_seconds as i64, schema.lifetime_seconds);
        assert_eq!(
            config.process_wait_auto_notify,
            schema.process_wait_auto_notify
        );
        assert_eq!(config.client_env_passthrough, schema.client_env_passthrough);
        assert_eq!(config.docker_image, schema.docker_image);
        assert_eq!(config.docker_forward_env, schema.docker_forward_env);
        assert_eq!(config.docker_volumes, schema.docker_volumes);
        assert_eq!(
            config.docker_mount_cwd_to_workspace,
            schema.docker_mount_cwd_to_workspace
        );
        assert_eq!(config.docker_network, schema.docker_network);
        assert_eq!(config.docker_extra_args, schema.docker_extra_args);
        assert_eq!(config.docker_shm_size, schema.docker_shm_size);
        assert_eq!(
            config.docker_run_as_host_user,
            schema.docker_run_as_host_user
        );
        assert_eq!(config.docker_snap_compat, schema.docker_snap_compat);
        assert_eq!(
            config.docker_shared_container_key,
            schema.docker_shared_container_key
        );
        assert_eq!(config.container_cpu as i64, schema.container_cpu);
        assert_eq!(config.container_memory as i64, schema.container_memory);
        assert_eq!(config.container_disk as i64, schema.container_disk);
        assert_eq!(config.container_persistent, schema.container_persistent);
        assert_eq!(config.font_family, schema.font_family);
        assert_eq!(
            config.daemon_term_grace_seconds,
            schema.daemon_term_grace_seconds
        );
        assert_eq!(
            config.oneshot_completion_wait_seconds,
            schema.oneshot_completion_wait_seconds
        );
        assert_eq!(
            config.sync_back_max_bytes as i64,
            schema.sync_back_max_bytes
        );
    }
    #[test]
    fn bridges_config_values_and_reports_docker_image_pin_provenance() {
        use serde_json::json;
        let defaults = json!({
            "terminal": {
                "backend": "docker",
                "docker_image": "nousresearch/hermes-sandbox:desktop",
                "timeout": 180,
                "cwd": ".",
                "docker_network": true
            }
        });
        let mut env = std::collections::BTreeMap::new();
        apply_terminal_config_to_env(&mut env, &defaults, None, None, false);
        assert_eq!(
            env.get("TERMINAL_DOCKER_IMAGE").map(String::as_str),
            Some("nousresearch/hermes-sandbox:desktop")
        );
        assert_eq!(
            env.get("TERMINAL_DOCKER_IMAGE_PINNED").map(String::as_str),
            Some("0")
        );
        assert_eq!(
            env.get("TERMINAL_DOCKER_NETWORK").map(String::as_str),
            Some("True")
        );
        assert!(!env.contains_key("TERMINAL_CWD"));

        // A raw file key is a pin even when it equals the shipped default.
        let raw =
            json!({"backend": "docker", "docker_image": "nousresearch/hermes-sandbox:desktop"});
        let mut env = std::collections::BTreeMap::new();
        apply_terminal_config_to_env(&mut env, &defaults, Some(&raw), Some(true), false);
        assert_eq!(
            env.get("TERMINAL_DOCKER_IMAGE_PINNED").map(String::as_str),
            Some("1")
        );

        // A pre-set env image is pinned; an inherited launcher verdict is kept.
        let mut env = std::collections::BTreeMap::new();
        env.insert(
            "TERMINAL_DOCKER_IMAGE".to_owned(),
            "ghcr.io/me/mine:1".to_owned(),
        );
        apply_terminal_config_to_env(&mut env, &defaults, None, None, false);
        assert_eq!(
            env.get("TERMINAL_DOCKER_IMAGE_PINNED").map(String::as_str),
            Some("1")
        );
        let mut env = std::collections::BTreeMap::new();
        env.insert("TERMINAL_DOCKER_IMAGE_PINNED".to_owned(), "0".to_owned());
        apply_terminal_config_to_env(&mut env, &defaults, None, None, false);
        assert_eq!(
            env.get("TERMINAL_DOCKER_IMAGE_PINNED").map(String::as_str),
            Some("0")
        );
    }

    #[test]
    fn reads_remote_backend_and_scope_settings() {
        let config = TerminalConfig::parse(
            "terminal:\n  backend: ssh\n  ssh_host: box.example\n  ssh_user: dev\n  ssh_port: 2222\n  ssh_key: /keys/id\n  ssh_agent: /run/ssh-agent.sock\n  ssh_options: [ServerAliveInterval=30, 'UserKnownHostsFile=/dev/null']\n  credential_files: [creds/oauth.json, 'token file.json']\n  ssh_persistent: false\n  persistent_shell: false\n  degraded_mode: FAIL\n  temp_dir: /var/tmp/h\n  env_passthrough: [TOKEN, EMPTY]\n  shell_init_files: [/etc/profile.d/x.sh]\n  auto_source_bashrc: no\n  font_family: 'JetBrains Mono'\n  daemon_term_grace_seconds: 4.5\n  oneshot_completion_wait_seconds: 30\n  sync_back_max_bytes: 12345\n  modal_mode: direct\n  modal_image: modal/img:1\n  daytona_image: day/img:2\n  vercel_runtime: node22\n  vercel_image: vercel/img:3\n",
        )
        .unwrap();
        assert_eq!(config.ssh_host, "box.example");
        assert_eq!(config.ssh_user, "dev");
        assert_eq!(config.ssh_port, 2222);
        assert_eq!(config.ssh_key, "/keys/id");
        assert_eq!(config.ssh_agent, "/run/ssh-agent.sock");
        assert_eq!(
            config.ssh_options,
            vec!["ServerAliveInterval=30", "UserKnownHostsFile=/dev/null"]
        );
        assert_eq!(
            config.credential_files,
            vec!["creds/oauth.json", "token file.json"]
        );
        assert!(!config.ssh_persistent);
        assert!(!config.persistent_shell);
        assert_eq!(config.degraded_mode, "fail");
        assert_eq!(config.temp_dir, "/var/tmp/h");
        assert_eq!(config.env_passthrough, vec!["TOKEN", "EMPTY"]);
        assert_eq!(config.shell_init_files, vec!["/etc/profile.d/x.sh"]);
        assert!(!config.auto_source_bashrc);
        assert_eq!(config.font_family, "JetBrains Mono");
        assert_eq!(config.daemon_term_grace_seconds, 4.5);
        assert_eq!(config.oneshot_completion_wait_seconds, 30.0);
        assert_eq!(config.sync_back_max_bytes, 12345);
        assert_eq!(config.modal_mode, "direct");
        assert_eq!(config.modal_image, "modal/img:1");
        assert_eq!(config.daytona_image, "day/img:2");
        assert_eq!(config.vercel_runtime, "node22");
        assert_eq!(config.vercel_image, "vercel/img:3");

        let env = |name: &str| match name {
            "TERMINAL_SSH_HOST" => Some("env-box".to_owned()),
            "TERMINAL_SSH_PORT" => Some("2200".to_owned()),
            "TERMINAL_SSH_PERSISTENT" => Some("false".to_owned()),
            "TERMINAL_SSH_AGENT" => Some("/env/agent.sock".to_owned()),
            "TERMINAL_SSH_OPTIONS" => Some("[\"ServerAliveCountMax=2\"]".to_owned()),
            "TERMINAL_CREDENTIAL_FILES" => Some("[\"env/cred.json\"]".to_owned()),
            "TERMINAL_MODAL_MODE" => Some("managed".to_owned()),
            "TERMINAL_VERCEL_RUNTIME" => Some("node24".to_owned()),
            _ => None,
        };
        let from_env = TerminalConfig::parse_with_env("terminal:\n  backend: ssh\n", env).unwrap();
        assert_eq!(from_env.ssh_host, "env-box");
        assert_eq!(from_env.ssh_port, 2200);
        assert!(!from_env.ssh_persistent);
        assert_eq!(from_env.ssh_agent, "/env/agent.sock");
        assert_eq!(from_env.ssh_options, vec!["ServerAliveCountMax=2"]);
        assert_eq!(from_env.credential_files, vec!["env/cred.json"]);
        assert_eq!(from_env.modal_mode, "managed");
        assert_eq!(from_env.vercel_runtime, "node24");
        assert_eq!(from_env.ssh_user, "");

        // Without an explicit ssh_persistent/TERMINAL_SSH_PERSISTENT, SSH env persistence
        // follows terminal.persistent_shell; an explicit value still wins.
        let derived = TerminalConfig::parse("terminal:\n  persistent_shell: false\n").unwrap();
        assert!(!derived.persistent_shell);
        assert!(!derived.ssh_persistent);
        let explicit =
            TerminalConfig::parse("terminal:\n  persistent_shell: false\n  ssh_persistent: true\n")
                .unwrap();
        assert!(explicit.ssh_persistent);
        let env_derived =
            TerminalConfig::parse_with_env("terminal:\n  persistent_shell: false\n", |name| {
                (name == "TERMINAL_SSH_PERSISTENT").then(|| "true".to_owned())
            })
            .unwrap();
        assert!(env_derived.ssh_persistent);
        let env_shell = TerminalConfig::parse_with_env("terminal:\n  backend: ssh\n", |name| {
            (name == "TERMINAL_PERSISTENT_SHELL").then(|| "false".to_owned())
        })
        .unwrap();
        assert!(!env_shell.ssh_persistent);
    }

    #[test]
    fn terminal_env_map_covers_the_canonical_keys() {
        let keys: std::collections::BTreeSet<&str> =
            terminal_config_env_map().map(|(key, _)| key).collect();
        for key in [
            "backend",
            "timeout",
            "cwd",
            "docker_image",
            "docker_mount_cwd_to_workspace",
            "docker_run_as_host_user",
            "container_persistent",
            "home_mode",
            "persistent_shell",
        ] {
            assert!(keys.contains(key), "missing {key}");
        }
        assert_eq!(
            terminal_config_env_var_for_key("terminal.backend"),
            Some("TERMINAL_ENV")
        );
        assert_eq!(terminal_config_env_var_for_key("display.skin"), None);
        let owned = terminal_config_owned_env_vars(Some(&serde_json::json!({
            "backend": "local", "cwd": ".", "docker_image": "img"
        })));
        assert!(owned.contains("TERMINAL_ENV"));
        assert!(owned.contains("TERMINAL_DOCKER_IMAGE"));
        assert!(!owned.contains("TERMINAL_CWD"));
    }
}
