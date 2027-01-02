#![forbid(unsafe_code)]

mod acp_cmd;
mod approvals_cmd;
mod approvals_suggest;
mod auth_cmd;
mod backup_archive;
mod backup_cmd;
mod backup_external;
mod backup_holders;
mod backup_messaging_off;
mod backup_restore;
mod browser_cmd;
mod bundles_cmd;
mod checkpoints_cmd;
mod clipboard_cmd;
mod compaction;
mod completion;
mod computer_use_cmd;
mod config_cmd;
mod config_interactive;
mod connectors_cmd;
mod context_cmd;
mod cron_doctor;
mod cron_edit;
mod cron_incidents_cmd;
mod cron_list;
mod cron_log;
mod cron_monitor;
mod cron_notepad_cmd;
mod cron_output;
mod cron_run;
mod cron_scheduler;
mod cron_script;
mod cron_status;
mod cron_tick;
mod cron_worker;
mod curator_cmd;
mod debug_cmd;
mod doctor_cmd;
mod doctor_live;
mod dump_cmd;
mod egress;
mod egress_cmd;
mod eval_cmd;
mod fallback_cmd;
mod gateway_service;
mod gateway_status;
mod hooks_cmd;
mod insights_cmd;
mod installer_helpers;
mod interactive;
mod kanban_cmd;
mod logs_cmd;
mod lsp_cmd;
pub(crate) use hermes_runtime::manual_compress;
mod mcp_cmd;
mod mcp_list;
mod mcp_picker;
mod mcp_tool_filters;
mod memory_cmd;
mod memory_host;
mod migrate_agent;
mod migrate_agent_setup;
mod migrate_agent_sync;
mod migrate_openbot_db;
mod migrate_relay;
mod migrate_xai;
mod moa_cmd;
mod model_cmd;
mod model_setup;
mod monitoring_cmd;
mod pairing_cmd;
mod peer_cmd;
mod plugin_audit;
mod plugin_cadence;
mod plugin_catalog;
mod plugin_doctor;
mod plugin_download;
mod plugin_git;
mod plugin_install;
mod plugin_lifecycle;
mod plugin_packs;
mod plugin_pm;
mod plugin_probe;
mod plugin_scan;
mod plugin_store;
mod plugin_updates;
mod plugin_validate;
mod plugins_cmd;
mod pm_cmd;
mod profile_cmd;
mod profile_info;
mod profiles;
mod prompt;
mod prompt_size;
mod qmd_export;
mod refresh_prompts;
mod release_candidate;
mod release_channel;
mod release_cli;
mod release_cmd;
mod release_docs;
mod release_metadata;
mod release_r2;
mod release_verify;
mod release_waiver;
mod save_transcript;
mod secret_prompt;
mod secrets_cmd;
mod security_cmd;
mod send_cmd;
mod sessions_cmd;
mod sessions_export;
mod sessions_filters;
mod sessions_import;
mod sessions_repair_prompts;
mod sessions_retitle;
mod setup_cmd;
mod setup_terminal;
mod skills_config_cmd;
mod skills_hub_cmd;
mod skills_opt;
mod skills_secret_prompt;
mod skills_tap;
mod skills_trust;
mod skin_cmd;
mod slash;
mod slash_registry;
mod status_cmd;
mod status_gateway;
mod status_probes;
mod tools_cmd;
mod tools_ui;
mod trace_export;
mod uninstall_cleanup;
mod uninstall_cmd;
mod uninstall_gui;
mod uninstall_windows;
mod update_cmd;
mod update_fleet;
mod update_git;
mod update_state_db;
mod usage_cmd;
mod vault_cmd;
mod verify_cmd;
mod webhook_cmd;
mod windows_env;
mod worktree_cmd;

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use hermes_config::approval::ApprovalPolicy;
use hermes_config::model::ModelConfig;
use hermes_contracts::{SessionId, TurnEvent};
use hermes_gateway::api_server as gateway;
use hermes_gateway::{background_review, session_prompt};
use hermes_providers::{ApiMode, ChatModel, FixtureModel};
use hermes_providers::{auxiliary, custom as providers};
use hermes_runtime::{Session, TurnInput, TurnLimits, run_turn_with_policy};
use hermes_sqlite::{
    SqliteApprovalGrants, SqliteSession, import_python_session, import_python_sessions,
};
use hermes_tools::{PromptIdentity, Tools, Toolset, skill_manage, skills_list};
use profiles::Profiles;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[arg(long, env = "HERMES_RUST_HOME", global = true)]
    state_dir: Option<PathBuf>,
    #[arg(short, long, global = true)]
    profile: Option<String>,
    #[command(subcommand)]
    action: Action,
}

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum MigrateAction {
    /// Import your OpenClaw setup into Hermes.
    Openclaw {
        /// OpenClaw directory (default: auto-detect ~/.openclaw and legacy names).
        #[arg(long)]
        source: Option<String>,
        /// Preview only.
        #[arg(long)]
        dry_run: bool,
        /// Replace existing items on name conflicts.
        #[arg(long)]
        overwrite: bool,
        /// Skip the confirmation prompt.
        #[arg(short = 'y', long)]
        yes: bool,
        /// Also import OpenClaw's allowlisted API keys and bot tokens.
        #[arg(long)]
        migrate_secrets: bool,
        /// Skip the pre-migration backup archive under backups/pre-migration-*.zip.
        #[arg(long)]
        no_backup: bool,
    },
    /// Import your Claude Code setup into Hermes.
    #[command(name = "claude-code")]
    ClaudeCode {
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        overwrite: bool,
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Import your Codex CLI setup into Hermes.
    Codex {
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        overwrite: bool,
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Import your Cursor setup into Hermes.
    Cursor {
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        overwrite: bool,
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Import a Grok Bot export into Hermes.
    #[command(name = "grok-bot")]
    GrokBot {
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        overwrite: bool,
        #[arg(short = 'y', long)]
        yes: bool,
        /// Created routines run instead of staying paused (not imported by this bounded port).
        #[arg(long)]
        activate_routines: bool,
        /// Only this Bot, by name (repeatable).
        #[arg(long = "bot", value_name = "NAME")]
        bots: Vec<String>,
    },
    /// Import OpenBot agent workspaces into Hermes.
    Openbot {
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        overwrite: bool,
        #[arg(short = 'y', long)]
        yes: bool,
        #[arg(long)]
        activate_routines: bool,
        #[arg(long = "bot", value_name = "NAME")]
        bots: Vec<String>,
    },
    /// Rewrite xAI models retired on May 15, 2026 in config.yaml.
    Xai {
        /// Rewrite config.yaml in-place (default: dry-run).
        #[arg(long)]
        apply: bool,
        /// Skip the timestamped backup when applying.
        #[arg(long)]
        no_backup: bool,
    },
    /// Convert legacy NeMo Relay exporter variables into relay-plugins.toml.
    Relay {
        /// Migrate the default home and every named profile.
        #[arg(long)]
        all_profiles: bool,
        /// Skip activating the generated file through Relay's validator (not available here).
        #[arg(long)]
        no_validate: bool,
    },
}

#[derive(Subcommand)]
enum SecurityAction {
    /// Run a one-shot supply-chain audit.
    Audit {
        /// Emit machine-readable JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
        /// Exit non-zero when any finding meets this severity.
        #[arg(
            long,
            default_value = "critical",
            value_parser = ["low", "moderate", "high", "critical"]
        )]
        fail_on: String,
        /// Skip scanning the Hermes Python venv (no-op for this binary).
        #[arg(long)]
        skip_venv: bool,
        /// Skip scanning plugin requirements files.
        #[arg(long)]
        skip_plugins: bool,
        /// Skip scanning pinned MCP servers in config.yaml.
        #[arg(long)]
        skip_mcp: bool,
    },
}

#[derive(Subcommand)]
enum Action {
    /// Run a model turn, or a line-oriented interactive session without `-q`.
    Chat {
        #[arg(short, long)]
        query: Option<String>,
        /// Retry the last unanswered input in the resumed session.
        #[arg(long, requires = "resume", conflicts_with = "query")]
        retry: bool,
        #[arg(short, long)]
        resume: Option<SessionId>,
        #[arg(long, conflicts_with_all = ["model", "base_url", "api_mode", "stream", "fixture_tools"])]
        fixture: Option<PathBuf>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        base_url: Option<String>,
        #[arg(long, value_enum)]
        api_mode: Option<ApiModeArg>,
        #[arg(long)]
        stream: bool,
        #[arg(long)]
        fixture_tools: bool,
        /// Maximum model calls for this chat turn (0 or a negative value means unlimited).
        #[arg(long, value_name = "N", allow_hyphen_values = true)]
        max_turns: Option<i64>,
        /// Enable a native toolset (replaces the `platform_toolsets.cli` default).
        ///
        /// `mcp-<server>` adds the tools of a server from `mcp_servers`.
        #[arg(long = "toolset", value_parser = ToolsetParser)]
        toolsets: Vec<ToolsetChoice>,
        /// Directory the native file toolset is allowed to read.
        #[arg(long, requires = "toolsets")]
        workspace: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Inspect a Rust session transcript as JSON.
    Transcript { session: SessionId },
    /// Inspect context compaction decisions.
    Compaction {
        #[command(subcommand)]
        action: CompactionAction,
    },
    /// Import text and completed tool calls from a Python SQLite snapshot.
    ImportSession {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        session: SessionId,
    },
    /// Import several explicitly selected conversations atomically from a Python SQLite snapshot.
    ImportSessions {
        #[arg(long)]
        source: PathBuf,
        #[arg(long = "session", required = true)]
        sessions: Vec<SessionId>,
    },
    /// List recent sessions in the selected profile.
    Sessions {
        #[command(subcommand)]
        action: Option<Box<sessions_cmd::SessionsAction>>,
    },
    /// Inspect approval settings or revoke permanent approvals for a Rust profile.
    Approvals {
        #[command(subcommand)]
        action: ApprovalAction,
    },
    /// Create, list, or select an isolated Rust profile.
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
    /// Serve the API server and messaging platforms, or manage the gateway process.
    Gateway {
        #[command(subcommand)]
        action: Option<GatewayAction>,
    },
    /// Diagnose the selected profile.
    Doctor {
        /// Attempt to fix issues automatically.
        #[arg(long)]
        fix: bool,
        /// Opt-in: run one bounded, read-only real-call health probe per configured tool backend
        /// (Firecrawl/FAL/browser/MCP/TTS/STT) after the static checks. Makes real network calls.
        #[arg(long)]
        live: bool,
        /// Acknowledge a security advisory by ID and exit. After ack, the advisory will no
        /// longer trigger startup banners. Run `hermes doctor` first to see active advisories
        /// and their IDs.
        #[arg(long, value_name = "ADVISORY_ID")]
        ack: Option<String>,
    },
    /// Debug tools: print a redacted support report locally.
    Debug {
        #[command(subcommand)]
        action: Option<DebugAction>,
    },
    /// Inspect gateway monitoring (health and diagnostics export).
    Monitoring {
        #[command(subcommand)]
        action: MonitoringAction,
    },
    /// Show a byte breakdown of the system prompt and tool schemas.
    PromptSize {
        /// Platform to simulate (cli, telegram, discord, ...).
        #[arg(long, default_value = "cli")]
        platform: String,
        /// Emit the breakdown as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Deprecated login command (use auth/model/setup).
    Login {
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        portal_url: Option<String>,
        #[arg(long)]
        inference_url: Option<String>,
        #[arg(long)]
        client_id: Option<String>,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        no_browser: bool,
        #[arg(long, default_value_t = 15.0)]
        timeout: f64,
        #[arg(long)]
        ca_bundle: Option<String>,
        #[arg(long)]
        insecure: bool,
    },
    /// Clear authentication for an inference provider.
    Logout {
        /// Provider to log out from (default: the active provider).
        #[arg(long)]
        provider: Option<String>,
    },
    /// Manage pooled provider credentials.
    Auth {
        #[command(subcommand)]
        action: auth_cmd::AuthAction,
    },
    /// Manage DM pairing: list requests, approve codes, revoke users.
    Pairing {
        #[command(subcommand)]
        action: pairing_cmd::PairingAction,
    },
    /// Engage the global emergency stop (halt new cron dispatch).
    Pause {
        /// Optional reason stored in the sentinel and shown to users.
        #[arg(long)]
        reason: Option<String>,
    },
    /// Lift the emergency stop set by `hermes pause`.
    Resume,
    /// Inspect cron jobs stored in the selected Rust profile.
    Cron {
        #[command(subcommand)]
        action: Box<CronAction>,
    },
    /// Explicit opt-in Kanban dispatcher tick/daemon over the profile's board store.
    Kanban {
        #[command(subcommand)]
        action: Box<KanbanAction>,
    },
    /// Manage dynamic webhook subscriptions.
    Webhook {
        #[command(subcommand)]
        action: WebhookAction,
    },
    /// Inspect and revoke shell-script hook approvals.
    Hooks {
        #[command(subcommand)]
        action: Option<HooksAction>,
    },
    /// Manage MCP server configuration entries.
    Mcp {
        #[command(subcommand)]
        action: Option<McpAction>,
    },
    /// List profile-local SKILL.md metadata without executing skills.
    Skills {
        #[command(subcommand)]
        action: SkillsAction,
    },
    /// Background skill maintenance (curator) — status, pin/lock, archive, usage, ledger.
    Curator {
        #[command(subcommand)]
        action: CuratorAction,
    },
    /// Migrate retired models and deprecated settings.
    Migrate {
        #[command(subcommand)]
        action: Option<MigrateAction>,
    },
    /// Import another agent's setup (OpenClaw, Claude Code, Codex CLI, Cursor, Grok Bot, OpenBot).
    ImportAgent {
        /// Agent source name (auto-detect a single source when omitted).
        agent: Option<String>,
        /// Where the agent's setup (or, for Grok Bot, its export file) is.
        #[arg(long)]
        source: Option<String>,
        /// Preview only.
        #[arg(long)]
        dry_run: bool,
        /// Replace existing items on name conflicts.
        #[arg(long)]
        overwrite: bool,
        /// Skip the confirmation prompt.
        #[arg(short = 'y', long)]
        yes: bool,
        /// Also import OpenClaw's allowlisted API keys and bot tokens.
        #[arg(long)]
        migrate_secrets: bool,
        /// Create the imported cron jobs running instead of paused.
        #[arg(long)]
        activate_routines: bool,
        /// Only this Bot or agent, by name (repeatable).
        #[arg(long = "bot", value_name = "NAME")]
        bots: Vec<String>,
        /// Re-import registered sources whose files changed since the last import.
        #[arg(long)]
        sync: bool,
        /// Skip the pre-migration backup archive for OpenClaw imports.
        #[arg(long)]
        no_backup: bool,
        /// Internal setup-step marker accepted for plugin command parity.
        #[arg(long, hide = true)]
        from_setup: bool,
    },
    /// Supply-chain audit (OSV.dev) for plugins and pinned MCP servers.
    Security {
        #[command(subcommand)]
        action: Option<SecurityAction>,
    },
    /// Manage profile-vault secrets and resolve secret references.
    Secrets {
        #[command(subcommand)]
        action: secrets_cmd::SecretsAction,
    },
    /// Manage the local encrypted profile vault.
    Vault {
        #[command(subcommand)]
        action: Option<vault_cmd::VaultAction>,
    },
    /// View and edit configuration.
    Config {
        #[command(subcommand)]
        action: config_cmd::ConfigAction,
    },
    /// Configure which toolsets are enabled per platform.
    Tools {
        /// Print a summary of enabled toolsets per platform.
        #[arg(long)]
        summary: bool,
        #[command(subcommand)]
        action: Option<tools_cmd::ToolsAction>,
    },
    /// Send a message to a configured messaging platform.
    Send {
        /// Delivery target: `platform` (home channel), `platform:chat_id`, or
        /// `platform:chat_id:thread_id`.
        #[arg(short = 't', long = "to", value_name = "TARGET")]
        to: Option<String>,
        /// Message text. If omitted, read from --file or piped stdin (also an optional list
        /// filter with --list).
        #[arg(value_name = "MESSAGE")]
        message: Option<String>,
        /// Read message body from a text file (`-` forces stdin). Use `MEDIA:<path>` in the
        /// message text for native attachments.
        #[arg(short = 'f', long = "file", value_name = "PATH")]
        file: Option<String>,
        /// Prepend a subject/header line before the message body.
        #[arg(short = 's', long = "subject", value_name = "LINE")]
        subject: Option<String>,
        /// WhatsApp only: add a native participant mention (repeatable; phone number or JID).
        #[arg(long = "mention", value_name = "PHONE_OR_JID")]
        mentions: Vec<String>,
        /// List available targets. Optional positional filter: `hermes send --list telegram`.
        #[arg(short = 'l', long = "list")]
        list: bool,
        /// Suppress stdout on success (exit code only).
        #[arg(short = 'q', long = "quiet")]
        quiet: bool,
        /// Emit raw JSON result instead of human-readable output.
        #[arg(long = "json")]
        json: bool,
    },
    /// Dump setup summary for support/debugging.
    Dump {
        /// Show redacted API key prefixes instead of just set/not set.
        #[arg(long)]
        show_keys: bool,
    },
    /// Show usage insights and analytics.
    Insights {
        /// Number of days to analyze (default: 30).
        #[arg(long, default_value_t = 30, allow_negative_numbers = true)]
        days: i64,
        /// Filter by platform (cli, telegram, discord, etc.).
        #[arg(long)]
        source: Option<String>,
    },
    /// Show account rate-limit windows (the /usage block) without starting a session.
    Usage {
        /// Provider to query (default: the configured model provider).
        #[arg(long)]
        provider: Option<String>,
        /// Print one JSON document instead of the human-readable block.
        #[arg(long)]
        json: bool,
    },
    /// List, switch and tweak display skins.
    Skin {
        #[command(subcommand)]
        action: Option<SkinAction>,
    },
    /// Back up the profile's state files.
    Backup {
        /// Output path for a full zip backup (default: ~/hermes-backup-<timestamp>.zip).
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Quick snapshot of critical state files.
        #[arg(short, long)]
        quick: bool,
        /// Label for a quick snapshot.
        #[arg(short, long)]
        label: Option<String>,
        /// Keep this many older full backups (default 3; 0 keeps everything).
        #[arg(short, long, default_value_t = 3)]
        keep: usize,
    },
    /// Restore a full Hermes backup from a zip file.
    #[command(visible_alias = "restore")]
    Import {
        /// Path to the backup zip file.
        zipfile: PathBuf,
        /// Overwrite existing files without confirmation.
        #[arg(short, long)]
        force: bool,
        /// Validate and print the restore plan without changing files.
        #[arg(long)]
        dry_run: bool,
        /// Keep the host's root config sections, host-owned .env names and Nous sign-in rows.
        #[arg(long)]
        keep_host: bool,
        /// With --keep-host: arrive with every messaging bot switched off (tokens kept).
        #[arg(long)]
        messaging_off: bool,
    },
    /// Remove Hermes profile data with safety guards and confirmation.
    Uninstall {
        /// Full uninstall — remove the profile's data (named profiles are kept unless --remove-profiles).
        #[arg(long, conflicts_with_all = ["data", "gui"])]
        full: bool,
        /// Remove only the active home's user data, leaving installed code/sibling profiles intact.
        #[arg(long, conflicts_with_all = ["full", "gui"])]
        data: bool,
        /// Uninstall only the desktop Chat GUI, leaving the agent intact.
        #[arg(long, conflicts_with_all = ["full", "data"])]
        gui: bool,
        /// Print a JSON summary of installed GUI/agent artifacts and exit.
        #[arg(long)]
        gui_summary: bool,
        /// Also remove named profiles on a full uninstall.
        #[arg(long)]
        remove_profiles: bool,
        /// Skip confirmation prompts.
        #[arg(short = 'y', long)]
        yes: bool,
        /// Print what uninstall would remove without changing anything.
        #[arg(long)]
        dry_run: bool,
        /// Compatibility mode matching `python -m hermes_cli.uninstall --mode <gui|lite|full|data>`.
        #[arg(long, value_name = "MODE", hide = true)]
        mode: Option<String>,
        /// Override the desktop userData directory removed with data-only uninstall.
        #[arg(long, hide = true)]
        desktop_userdata: Option<PathBuf>,
    },
    /// Check for, verify and install a Hermes update artifact.
    Update {
        /// Check whether an update is available without installing anything.
        #[arg(long)]
        check: bool,
        /// Show the update plan and exit without changing anything.
        #[arg(long)]
        plan: bool,
        /// Skip confirmation prompts.
        #[arg(short = 'y', long)]
        yes: bool,
        /// Validate metadata/plan without downloading or changing files.
        #[arg(long)]
        dry_run: bool,
        /// URL or path of the update metadata JSON (or HERMES_UPDATE_METADATA_URL).
        #[arg(long)]
        metadata: Option<String>,
        /// Compare/select the given release channel.
        #[arg(long)]
        channel: Option<String>,
        /// Override the artifact source with a local file.
        #[arg(long)]
        artifact: Option<PathBuf>,
        /// Directory containing the installed artifact to verify or replace.
        #[arg(long)]
        install_dir: Option<PathBuf>,
        /// Override the platform key used to select an artifact.
        #[arg(long)]
        platform: Option<String>,
        /// Verify the installed artifact against metadata checksum without changes.
        #[arg(long)]
        verify: bool,
        /// Reinstall the verified artifact when the installed copy is missing or mismatched.
        #[arg(long)]
        repair: bool,
        /// Apply even when the metadata version is not newer than this build.
        #[arg(long)]
        force: bool,
        /// Do not keep a pre-update backup of the replaced artifact.
        #[arg(long)]
        no_backup: bool,
        /// Print this install's sha16 id and path and exit.
        #[arg(long)]
        install_id: bool,
        /// Persist the update channel for this install in config.yaml and exit.
        #[arg(long, value_name = "CHANNEL")]
        set_channel: Option<String>,
        /// Emit machine-readable JSON where supported.
        #[arg(long)]
        json: bool,
    },
    /// Release metadata, stamps, versioning, artifact verification and update seams.
    Release {
        #[command(subcommand)]
        action: ReleaseAction,
    },
    /// Deterministic eval, batch-runner and trajectory-compressor tooling.
    Eval {
        #[command(subcommand)]
        action: eval_cmd::EvalAction,
    },
    /// Detect a project's run recipe and smoke-test it.
    Verify {
        /// Project root to verify (default: current directory).
        path: Option<PathBuf>,
        /// Only detect and print the recipe as JSON; run nothing.
        #[arg(long)]
        detect_only: bool,
        /// Save the recipe as .hermes/environment.json in the project.
        #[arg(long)]
        save: bool,
        /// Run command phases but skip starting the app / readiness poll.
        #[arg(long)]
        skip_start: bool,
        /// Run only the given phase(s); repeatable.
        #[arg(long = "phase", value_parser = ["bootstrap", "build", "test", "start"])]
        phase: Vec<String>,
        /// Override the port used for the readiness poll.
        #[arg(long)]
        port: Option<u16>,
        /// Per-phase timeout in seconds (default: 600).
        #[arg(long, default_value_t = 600.0)]
        timeout: f64,
        /// Readiness poll timeout in seconds (default: 60).
        #[arg(long, default_value_t = 60.0)]
        ready_timeout: f64,
        /// Emit a machine-readable JSON result.
        #[arg(long)]
        json: bool,
    },
    /// Show status of all components.
    Status {
        /// Show every section instead of the one-screen summary.
        #[arg(long, alias = "all")]
        full: bool,
        /// Run deep checks (implies --full).
        #[arg(long)]
        deep: bool,
    },
    /// View and filter profile log files.
    Logs {
        /// Log to view: agent (default), errors, gateway, gui, desktop, update, handoff, mcp, or list.
        #[arg(default_value = "agent")]
        log_name: String,
        /// Number of recent lines to show (default 50).
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: usize,
        /// Follow the log in real time.
        #[arg(short, long)]
        follow: bool,
        /// Minimum log level to show (DEBUG, INFO, WARNING, ERROR, CRITICAL).
        #[arg(long)]
        level: Option<String>,
        /// Filter by session ID substring.
        #[arg(long)]
        session: Option<String>,
        /// Show lines since TIME ago (e.g. 1h, 30m, 2d).
        #[arg(long)]
        since: Option<String>,
        /// Filter by component: gateway, agent, tools, cli, cron, gui.
        #[arg(long)]
        component: Option<String>,
    },
    /// Inspect built-in memory, disable an external provider, or erase the built-in stores.
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
    /// Plan, install, update, remove, list, admit or verify Python dependencies through bounded PM.
    Pm {
        #[command(subcommand)]
        action: pm_cmd::PmAction,
    },
    /// List, inspect, enable or disable installed plugins.
    Plugins {
        #[command(subcommand)]
        action: PluginsAction,
    },
    /// Register and manage peer Hermes gateways.
    Peer {
        #[command(subcommand)]
        action: Option<peer_cmd::PeerAction>,
    },
    /// Audit accumulated git worktrees and merged local branches.
    Worktree {
        #[command(subcommand)]
        action: Option<worktree_cmd::WorktreeAction>,
    },
    /// Manage hosted app connectors and their accounts.
    Connectors {
        #[command(subcommand)]
        action: Option<connectors_cmd::ConnectorsAction>,
    },
    /// Browser automation helpers: connect/status CDP or manage real-profile browsing.
    Browser {
        #[command(subcommand)]
        action: Option<browser_cmd::BrowserAction>,
    },
    /// Manage the Computer Use (cua-driver) backend status and permissions.
    ComputerUse {
        #[command(subcommand)]
        action: Option<computer_use_cmd::ComputerUseAction>,
    },
    /// Interactively browse stored sessions and pick one to resume.
    Browse {
        /// Filter by source (cli, telegram, discord, etc.).
        #[arg(long)]
        source: Option<String>,
        /// Maximum number of sessions to load (default: 500).
        #[arg(long, default_value_t = 500)]
        limit: u32,
        /// Show every source and sessions with no messages.
        #[arg(long)]
        all: bool,
    },
    /// Run Hermes Agent as an ACP (Agent Client Protocol) server.
    Acp {
        /// Auto-approve unseen shell hooks declared in config.yaml.
        #[arg(long)]
        accept_hooks: bool,
        /// Print Hermes ACP version and exit.
        #[arg(long = "version")]
        version: bool,
        /// Verify ACP dependencies and adapter imports, then exit.
        #[arg(long)]
        check: bool,
        /// Run interactive provider/model setup for ACP terminal auth.
        #[arg(long)]
        setup: bool,
        /// Install the pinned Chromium for browser_exec.
        #[arg(long)]
        setup_browser: bool,
        /// Accept all prompts.
        #[arg(short = 'y', long = "yes")]
        yes: bool,
    },
    /// Read this machine's clipboard (device-local).
    Clipboard {
        #[command(subcommand)]
        action: ClipboardAction,
    },
    /// Configure Mixture of Agents provider/model slots.
    Moa {
        #[command(subcommand)]
        action: Option<MoaAction>,
    },
    /// Create, list, show or delete skill bundles.
    Bundles {
        #[command(subcommand)]
        action: Option<BundlesAction>,
    },
    /// Inspect or clear the filesystem checkpoint store.
    Checkpoints {
        #[command(subcommand)]
        action: Option<CheckpointsAction>,
    },
    /// Manage the iron-proxy egress credential-injection firewall.
    Egress {
        #[command(subcommand)]
        action: Option<egress_cmd::EgressAction>,
    },
    /// Manage Language Server Protocol servers and managed installs.
    Lsp {
        #[command(subcommand)]
        action: Option<lsp_cmd::LspAction>,
    },
    /// Select the default model and provider.
    Model {
        /// Wipe the model picker disk cache and re-fetch every provider's live /v1/models list.
        #[arg(long)]
        refresh: bool,
        /// Print the provider/model option rows as JSON instead of opening the picker.
        #[arg(long)]
        json: bool,
        /// Portal base URL for Nous login.
        #[arg(long)]
        portal_url: Option<String>,
        /// Inference API base URL for Nous login.
        #[arg(long)]
        inference_url: Option<String>,
        /// OAuth client id to use for Nous login.
        #[arg(long)]
        client_id: Option<String>,
        /// OAuth scope to request for Nous login.
        #[arg(long)]
        scope: Option<String>,
        /// Do not attempt to open the browser automatically during Nous login.
        #[arg(long)]
        no_browser: bool,
        /// HTTP request timeout in seconds for Nous login.
        #[arg(long)]
        timeout: Option<f64>,
        /// Path to CA bundle PEM file for Nous TLS verification.
        #[arg(long)]
        ca_bundle: Option<String>,
        /// Disable TLS verification for Nous login (testing only).
        #[arg(long)]
        insecure: bool,
    },
    /// Manage fallback providers (tried when the primary model fails).
    Fallback {
        #[command(subcommand)]
        action: Option<FallbackAction>,
    },
    /// Interactive setup wizard.
    Setup {
        /// Run a specific setup section instead of the full wizard.
        #[arg(value_parser = ["model", "tts", "terminal", "gateway", "tools", "telemetry", "agent"])]
        section: Option<String>,
        /// Non-interactive mode (print configuration commands).
        #[arg(long)]
        non_interactive: bool,
        /// Reset configuration to defaults.
        #[arg(long)]
        reset: bool,
        /// Re-run the full wizard, showing current values as defaults (compat alias).
        #[arg(long)]
        reconfigure: bool,
        /// On existing installs: only prompt for missing or unset items.
        #[arg(long)]
        quick: bool,
        /// One-shot Nous Portal setup.
        #[arg(long)]
        portal: bool,
    },
    /// Print a shell completion script for bash, zsh or fish.
    Completion {
        #[arg(value_enum, default_value = "bash")]
        shell: completion::Shell,
    },
}

#[derive(Subcommand)]
enum KanbanAction {
    /// Run one dispatcher pass: recover stale claims, promote ready children, claim and
    /// hand off ready/review cards. Never implicit; requires --enable-dispatcher-tick.
    Tick {
        /// Explicit opt-in: Kanban dispatch stays disabled until cutover.
        #[arg(long, required = true)]
        enable_dispatcher_tick: bool,
        /// Board slug (default: the store's default board).
        #[arg(long, default_value = "default")]
        board: String,
        /// Plan/spawn nothing while still reclaiming/promoting; reports planned work.
        #[arg(long)]
        dry_run: bool,
        /// Override the clock (RFC 3339 with offset, or epoch seconds).
        #[arg(long)]
        now: Option<String>,
        /// Maximum workers running on this board (concurrency cap).
        #[arg(long)]
        max_spawn: Option<usize>,
        /// Per-assignee concurrency cap.
        #[arg(long)]
        max_in_progress_per_profile: Option<usize>,
        /// Consecutive failures before a card is auto-blocked (gave_up).
        #[arg(long, default_value_t = 2)]
        failure_limit: i64,
        /// Claim TTL for claimed worker runs (seconds).
        #[arg(long, default_value_t = 1800)]
        claim_ttl_seconds: i64,
        /// Reclaim running tasks with no heartbeat for this many seconds (0 disables).
        #[arg(long, default_value_t = 0)]
        stale_timeout_seconds: i64,
        /// Apply to unassigned ready cards before spawning.
        #[arg(long)]
        default_assignee: Option<String>,
        /// Do not claim/dispatch review-lane cards.
        #[arg(long)]
        no_review_dispatch: bool,
        /// Worker executable (default: current hermes binary in `chat -q` mode).
        #[arg(long)]
        worker_program: Option<PathBuf>,
        /// Emit JSON reports instead of the human summary lines.
        #[arg(long)]
        json: bool,
    },
    /// Run a bounded dispatcher loop with explicit opt-in, finite iterations and a
    /// per-profile daemon lock. Never started implicitly.
    Daemon {
        /// Explicit opt-in: Kanban dispatch stays disabled until cutover.
        #[arg(long, required = true)]
        enable_dispatcher_daemon: bool,
        /// Board slug (default: the store's default board).
        #[arg(long, default_value = "default")]
        board: String,
        #[arg(long)]
        dry_run: bool,
        /// Override the initial clock; each pass advances by --interval-seconds.
        #[arg(long)]
        now: Option<String>,
        /// Seconds between passes (or fake-clock step when --now is set).
        #[arg(long, default_value_t = 60)]
        interval_seconds: u64,
        /// Maximum passes before exiting (finite bound).
        #[arg(long, default_value_t = 1)]
        max_iterations: usize,
        #[arg(long)]
        max_spawn: Option<usize>,
        #[arg(long)]
        max_in_progress_per_profile: Option<usize>,
        #[arg(long, default_value_t = 2)]
        failure_limit: i64,
        #[arg(long, default_value_t = 1800)]
        claim_ttl_seconds: i64,
        #[arg(long, default_value_t = 0)]
        stale_timeout_seconds: i64,
        #[arg(long)]
        default_assignee: Option<String>,
        #[arg(long)]
        no_review_dispatch: bool,
        #[arg(long)]
        worker_program: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum GatewayAction {
    /// Run the gateway API server in the foreground.
    Run {
        /// Replace a running gateway for this profile instead of refusing to start.
        #[arg(long)]
        replace: bool,
    },
    /// Start a detached gateway and wait for its pid file.
    Start,
    /// Stop the pid-file gateway and start a fresh one.
    Restart,
    /// Stop the pid-file gateway.
    Stop,
    /// Show gateway status.
    Status {
        /// Deep status check.
        #[arg(long)]
        deep: bool,
        /// Show full, untruncated service/log output where supported.
        #[arg(short = 'l', long)]
        full: bool,
    },
    /// Install the gateway service (launchd/systemd/Windows Scheduled Task/s6 slot).
    Install {
        /// Reinstall an existing service definition.
        #[arg(long)]
        force: bool,
        /// Install a system-scope systemd unit (requires root).
        #[arg(long)]
        system: bool,
        /// Print the plan without writing files or running commands.
        #[arg(long)]
        dry_run: bool,
        /// Install without starting the service.
        #[arg(long)]
        no_start_now: bool,
        /// Install without enabling login/boot startup.
        #[arg(long)]
        no_start_on_login: bool,
        /// Setup/installer step: install only with recorded consent or explicit options.
        #[arg(long)]
        if_missing: bool,
        /// Repoint a service definition that pins another HERMES_HOME at this one.
        #[arg(long)]
        force_unit_path: bool,
        /// Override the detected service backend (used by dry-run/plan tests).
        #[arg(long, value_parser = ["systemd", "launchd", "windows", "s6"])]
        backend: Option<String>,
        /// User for a system-scope systemd unit.
        #[arg(long)]
        run_as_user: Option<String>,
        /// Emit the plan/outcome as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove legacy hermes.service units from pre-rename installs.
    MigrateLegacy {
        /// List what would be removed without doing it.
        #[arg(long)]
        dry_run: bool,
        /// Skip the confirmation prompt.
        #[arg(short = 'y', long)]
        yes: bool,
        /// Emit the plan/outcome as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Uninstall the gateway service definition.
    Uninstall {
        /// Remove a system-scope systemd unit.
        #[arg(long)]
        system: bool,
        /// Print the plan without removing files or running commands.
        #[arg(long)]
        dry_run: bool,
        #[arg(long, value_parser = ["systemd", "launchd", "windows", "s6"])]
        backend: Option<String>,
        /// Emit the plan/outcome as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show or record gateway service setup state.
    Setup {
        /// Install the gateway service and record consent.
        #[arg(long)]
        install: bool,
        /// Record that setup declined service installation.
        #[arg(long, conflicts_with = "install")]
        decline: bool,
        /// Start an already-installed gateway service.
        #[arg(long, conflicts_with_all = ["install", "decline"])]
        start: bool,
        /// With --install/--start: print the plan without applying it.
        #[arg(long)]
        dry_run: bool,
        /// With --install: reinstall an existing definition.
        #[arg(long)]
        force: bool,
        /// With --install: do not start the service.
        #[arg(long)]
        no_start_now: bool,
        /// Use system-scope systemd.
        #[arg(long)]
        system: bool,
        #[arg(long, value_parser = ["systemd", "launchd", "windows", "s6"])]
        backend: Option<String>,
        #[arg(long)]
        run_as_user: Option<String>,
        /// Emit status/plan/outcome as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum ReleaseAction {
    /// Show resolved version identity (install stamp first, live git second).
    Version {
        /// Checkout/root to inspect (default: current directory).
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Include untracked files in the dirty probe.
        #[arg(long)]
        include_untracked: bool,
        #[arg(long)]
        json: bool,
    },
    /// Generate an install-stamp.json file for packaged builds.
    Stamp {
        /// Repository root used for provenance auto-detection.
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Output path for install-stamp.json.
        #[arg(short, long)]
        output: PathBuf,
        /// Who applies the next update (self/app-installer/electron-updater/external/microsoft-store).
        #[arg(long)]
        update_mechanism: String,
        #[arg(long)]
        commit: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        dirty: bool,
        #[arg(long)]
        base_version: Option<String>,
        #[arg(long)]
        display_version: Option<String>,
        #[arg(long)]
        distance: Option<u64>,
        #[arg(long)]
        commit_date: Option<i64>,
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        distribution: Option<String>,
        #[arg(long)]
        runtime_dir: Option<String>,
        /// Payload variant: bootstrap/bundled/light/store/runtime.
        #[arg(long)]
        payload: Option<String>,
        #[arg(long)]
        tag: Option<String>,
        /// Override builtAt timestamp (default: current UTC time).
        #[arg(long, hide = true)]
        built_at: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Verify .hermes-bootstrap-complete against the installed checkout.
    VerifyBootstrap {
        #[arg(long)]
        stamp: PathBuf,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        expect_commit: Option<String>,
        #[arg(long)]
        expect_branch: Option<String>,
        #[arg(long)]
        no_source_stamp: bool,
        #[arg(long)]
        json: bool,
    },
    /// Rewrite external builder version files (nix/tauri/Cargo) under a tree.
    StampBuilders {
        #[arg(long)]
        tree: PathBuf,
        #[arg(long)]
        version: String,
        #[arg(long)]
        json: bool,
    },
    /// Compute the next stable version from the published head.
    NextVersion {
        #[arg(long)]
        published: Option<String>,
        #[arg(long, default_value = "patch")]
        bump: String,
        #[arg(long)]
        json: bool,
    },
    /// Verify a DMG blockmap covers the artifact size.
    VerifyBlockmap {
        #[arg(long)]
        artifact: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Verify a macOS app/DMG signature and print its Team ID.
    VerifySigned {
        #[arg(long)]
        path: PathBuf,
        #[arg(long)]
        expected_team: Option<String>,
        /// Use `codesign --verify --strict` (app bundle) instead of `--verbose=2` (DMG).
        #[arg(long)]
        strict: bool,
        #[arg(long)]
        json: bool,
    },
    /// Verify a Squirrel.Mac update ZIP size and owner-write metadata.
    VerifyUpdateZip {
        #[arg(long)]
        package: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Verify a built package's install-stamp provenance.
    VerifyStamp {
        #[arg(long)]
        stamp: PathBuf,
        #[arg(long)]
        tag: String,
        #[arg(long)]
        commit: String,
        #[arg(long)]
        channel_request: Option<PathBuf>,
        #[arg(long)]
        legacy_commit_build: bool,
        #[arg(long)]
        json: bool,
    },
    /// Validate a macOS update feed and its optional artifact entry.
    VerifyMacFeed {
        #[arg(long)]
        feed: PathBuf,
        #[arg(long)]
        artifact: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Validate a candidate release manifest and local file receipts.
    VerifyCandidate {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long)]
        public_base: String,
        #[arg(long)]
        json: bool,
    },
    /// Read-only git/update preflight summary for a checkout.
    GitStatus {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, default_value = "main")]
        target_branch: String,
        #[arg(long)]
        no_auto_switch: bool,
        #[arg(long)]
        home: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Evaluate the in-place update admission gate for an install tree.
    Admission {
        #[arg(long)]
        project_root: PathBuf,
        #[arg(long)]
        home_root: Option<PathBuf>,
        #[arg(long)]
        managed_system: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Read-only fleet version matrix from profile gateway_state.json files.
    FleetStatus {
        #[arg(long)]
        state_root: PathBuf,
        #[arg(long)]
        expected_sha: Option<String>,
        /// Comma-separated PIDs that were alive before the update.
        #[arg(long)]
        pre_restart_pids: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Strictly validate a candidate release manifest (identity, rows, smoke results).
    ValidateCandidate {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        tag: String,
        #[arg(long)]
        commit: String,
        #[arg(long)]
        public_base: String,
        #[arg(long)]
        archive: String,
        #[arg(long)]
        release_epoch: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// Assemble a candidate manifest from local handoff receipts and metadata rows.
    AssembleCandidate {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long)]
        tag: String,
        #[arg(long)]
        commit: String,
        #[arg(long)]
        public_base: String,
        #[arg(long)]
        archive: String,
        #[arg(long)]
        release_epoch: u64,
        #[arg(long)]
        smoke_results: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Plan package transitions between two candidate manifests.
    TransitionPlan {
        #[arg(long)]
        previous: PathBuf,
        #[arg(long)]
        candidate: PathBuf,
        #[arg(long)]
        public_base: String,
        #[arg(long)]
        receipt: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Write SHA256SUMS for a candidate manifest's local files.
    WriteChecksums {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Verify a SHA256SUMS file against local files.
    VerifyChecksums {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long)]
        checksums: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Write an App Installer descriptor.
    AppInstaller {
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        identity: String,
        #[arg(long)]
        publisher: String,
        #[arg(long)]
        version: String,
        #[arg(long)]
        self_uri: String,
        #[arg(long)]
        artifact_uri: String,
        #[arg(long, default_value = "automatic")]
        update_policy: String,
        #[arg(long)]
        json: bool,
    },
    /// Generate llms.txt and llms-full.txt from a documentation tree.
    DocsIndex {
        #[arg(long)]
        docs_dir: PathBuf,
        #[arg(long)]
        output_dir: PathBuf,
        #[arg(long, default_value = "https://hermes-agent.nousresearch.com/docs")]
        site_base: String,
        #[arg(long, default_value = "website/docs")]
        source_prefix: String,
        #[arg(long)]
        json: bool,
    },
    /// Check or fix route-style links in documentation.
    DocsLinks {
        #[arg(long)]
        docs_dir: PathBuf,
        #[arg(long)]
        fix: bool,
        #[arg(long)]
        include_generated: bool,
        /// Explicit translated docs mirror root (default: sibling i18n/zh-Hans/... tree).
        #[arg(long)]
        mirror: Option<PathBuf>,
        /// Skip the zh-Hans mirror scan.
        #[arg(long)]
        en_only: bool,
        #[arg(long)]
        json: bool,
    },
    /// Render a release downloads page from a candidate manifest.
    DownloadsPage {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        base_url: String,
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long, default_value = "NousResearch/hermes-agent")]
        repo: String,
        #[arg(long)]
        proofs: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Print the installer stage manifest JSON.
    InstallerManifest {
        #[arg(long)]
        include_desktop: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum DebugAction {
    /// Upload an allowlisted debug summary to a public paste (full logs: --nous).
    Share {
        /// Log lines per file.
        #[arg(long, default_value_t = 200)]
        lines: usize,
        /// dpaste.com fallback retention in days (minimum 1; default 1).
        #[arg(long, default_value_t = 1)]
        expire: u32,
        /// Print the report locally instead of uploading.
        #[arg(long)]
        local: bool,
        /// Skip the confirmation prompt when uploading.
        #[arg(short = 'y', long)]
        yes: bool,
        /// Upload the debug bundle to Nous-internal storage (private, auto-deletes in 14 days).
        #[arg(long)]
        nous: bool,
        /// Disable secret redaction.
        #[arg(long)]
        no_redact: bool,
    },
    /// Delete a paste uploaded by 'hermes debug share'.
    Delete {
        /// Paste URLs to delete.
        urls: Vec<String>,
    },
}

#[derive(Subcommand)]
enum MonitoringAction {
    /// Show monitoring settings, export state and redaction posture.
    Status,
}

#[derive(Subcommand)]
enum CompactionAction {
    /// Print the trigger, kept window and summary request for a JSON message list.
    Plan {
        #[arg(long)]
        messages: PathBuf,
        #[arg(long, default_value_t = 256_000)]
        context_length: u64,
        #[arg(long, default_value_t = 0.50)]
        threshold: f64,
        #[arg(long)]
        threshold_tokens: Option<u64>,
        #[arg(long)]
        max_tokens: Option<u64>,
        #[arg(long, default_value_t = 3)]
        protect_first_n: usize,
        #[arg(long, default_value_t = 20)]
        protect_last_n: usize,
        #[arg(long, default_value = "")]
        today: String,
        /// Also print the request body this adapter would send for the summary.
        #[arg(long, value_parser = ["anthropic_messages", "codex_responses"])]
        wire_api: Option<String>,
        #[arg(long, default_value = "test-model")]
        wire_model: String,
        /// Tail/summary strategy: lean (default) or legacy.
        #[arg(long, default_value = "lean")]
        tail_mode: String,
        /// Legacy tail budget target ratio (`compression.target_ratio`).
        #[arg(long, default_value_t = 0.20)]
        target_ratio: f64,
        /// Actionable user turns guaranteed in the tail.
        #[arg(long, default_value_t = 1)]
        min_tail_user_messages: usize,
    },
}

fn parse_catch_up(value: &str) -> Result<bool, String> {
    match value {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err("use 'on' (run missed runs once) or 'off' (skip them)".to_owned()),
    }
}

#[derive(Subcommand)]
enum CronAction {
    /// Internal detached delivery-drain worker entry point (spawned by the gateway ticker).
    #[command(hide = true)]
    DrainWorker {
        /// Profile root to drain (absolute path passed by the spawner).
        #[arg(long)]
        root: PathBuf,
        /// Maximum pending queue rows to process.
        #[arg(long, default_value_t = cron_worker::DEFAULT_DRAIN_LIMIT)]
        limit: u32,
        /// Override the clock (RFC 3339 with an offset).
        #[arg(long)]
        now: Option<String>,
    },
    /// Run the current occurrence of a prompt-only job once, without tools or delivery.
    Run {
        job: String,
        /// Use a scripted model fixture instead of the configured provider.
        #[arg(long)]
        fixture: Option<PathBuf>,
        /// Confirm the Python scheduler is stopped for this profile.
        #[arg(long, required = true)]
        confirm_python_scheduler_stopped: bool,
    },
    /// Run one scheduler pass: recover stale claims, run due prompt-only jobs, record outcomes.
    /// Never started implicitly and never loops; there is no outbound delivery.
    Tick {
        /// Explicit opt-in: scheduling stays disabled until cutover.
        #[arg(long, required = true)]
        enable_scheduler_tick: bool,
        /// Confirm the Python scheduler is stopped for this profile.
        #[arg(long, required = true)]
        confirm_python_scheduler_stopped: bool,
        /// Use a scripted model fixture instead of the configured provider.
        #[arg(long)]
        fixture: Option<PathBuf>,
        /// Override the clock with an RFC 3339 instant (testing).
        #[arg(long)]
        now: Option<String>,
        /// Seconds after which an unfinished claim is considered stale.
        #[arg(long, default_value_t = cron_tick::DEFAULT_CLAIM_TTL_SECONDS)]
        claim_ttl_seconds: i64,
    },
    /// Run a bounded explicit-opt-in scheduler loop over the profile's cron store: durable
    /// claims/executions, grace/missed/catch-up, script/skill/toolset jobs, retry/quota policy and
    /// delivery through the gateway router/ledger. Never started implicitly; requires explicit
    /// opt-in flags and a finite iteration bound.
    Daemon {
        /// Explicit opt-in: scheduling stays disabled until cutover.
        #[arg(long, required = true)]
        enable_scheduler_daemon: bool,
        /// Confirm the Python scheduler is stopped for this profile.
        #[arg(long, required = true)]
        confirm_python_scheduler_stopped: bool,
        /// Use a scripted model fixture instead of the configured provider.
        #[arg(long)]
        fixture: Option<PathBuf>,
        /// Override the initial clock with an RFC 3339 instant; each pass advances by
        /// --interval-seconds deterministically instead of sleeping.
        #[arg(long)]
        now: Option<String>,
        /// Seconds between scheduler passes (or fake-clock step with --now).
        #[arg(long, default_value_t = 60)]
        interval_seconds: u64,
        /// Maximum scheduler passes before exiting (finite bound).
        #[arg(long, default_value_t = 1)]
        max_iterations: usize,
        /// Seconds after which an unfinished claim is considered stale.
        #[arg(long, default_value_t = cron_tick::DEFAULT_CLAIM_TTL_SECONDS)]
        claim_ttl_seconds: i64,
        /// Per-script execution timeout in seconds (overrides HERMES_CRON_SCRIPT_TIMEOUT and
        /// cron.script_timeout_seconds; defaults to 3600).
        #[arg(long)]
        script_timeout_seconds: Option<u64>,
        /// Maximum due jobs dispatched in one pass.
        #[arg(long, default_value_t = cron_scheduler::DEFAULT_MAX_JOBS_PER_TICK)]
        max_jobs_per_tick: usize,
        /// Maximum parallel worker tasks per pass (overrides HERMES_CRON_MAX_PARALLEL and
        /// cron.max_parallel_jobs; defaults to unbounded, capped by --max-jobs-per-tick).
        #[arg(long)]
        max_parallel_jobs: Option<usize>,
    },
    /// Read or write a job's durable key/value notepad.
    Notepad {
        /// Job ID the notepad belongs to.
        job_id: String,
        /// Action to perform; defaults to list.
        #[arg(value_enum, default_value_t = cron_notepad_cmd::NotepadAction::List)]
        notepad_action: cron_notepad_cmd::NotepadAction,
        /// Notepad key (get/set/delete).
        key: Option<String>,
        /// Value to store (set).
        value: Option<String>,
    },
    /// List or acknowledge durable cron failure incidents.
    Incidents {
        /// Action (default: list).
        #[arg(value_enum, default_value_t = cron_incidents_cmd::IncidentAction::List)]
        incident_action: cron_incidents_cmd::IncidentAction,
        /// Incident ID to acknowledge (ack).
        incident_id: Option<String>,
        /// Filter incidents by lifecycle state.
        #[arg(long, value_parser = ["detected", "alerted", "resolved", "closed"])]
        state: Option<String>,
    },
    /// Release a job's outstanding durable claim (live-process cancellation is not ported).
    Cancel {
        /// Job ID whose claim to release.
        job: String,
        /// Optional note recorded with the cancellation.
        #[arg(long)]
        reason: Option<String>,
    },
    /// List durable cron execution attempts.
    #[command(visible_alias = "history")]
    Runs {
        /// Only attempts for this job ID.
        job: Option<String>,
        /// Maximum number of attempts to print.
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Show the local scheduler status for active jobs.
    #[command(name = "status")]
    CronStatus,
    /// Run read-only health checks over active jobs.
    Doctor,
    /// Inspect the Rust outcome for the current job occurrence.
    Outcome {
        job: String,
        /// Inspect a specific RFC 3339 occurrence, even after the job changes or is deleted.
        #[arg(long)]
        occurrence: Option<String>,
    },
    /// Inspect an unfinished claim after interruption.
    Claim { job: String },
    /// Resolve a stopped claim after inspecting its session and effects.
    Resolve {
        job: String,
        #[arg(long)]
        token: String,
        #[arg(long, value_enum)]
        outcome: cron_run::Resolution,
        /// Confirm the original execution has stopped.
        #[arg(long, required = true)]
        confirm_stopped: bool,
    },
    /// Pause a scheduled job.
    Pause { job: String },
    /// Resume a paused job or re-arm a completed one-shot.
    Resume {
        job: String,
        /// Re-arm a one-shot at this schedule (timestamp or 'in 30m').
        #[arg(long)]
        at: Option<String>,
        /// Re-arm a one-shot to run now.
        #[arg(long)]
        run_now: bool,
    },
    /// Create a scheduled job from a schedule and prompt.
    #[command(visible_alias = "add")]
    Create {
        /// Schedule like '30m', 'every 2h', 'in 30m', an ISO timestamp or '0 9 * * *'.
        schedule: String,
        /// Optional self-contained prompt or task instruction.
        prompt: Option<String>,
        /// Optional human-friendly job name.
        #[arg(long)]
        name: Option<String>,
        /// Delivery target; only local is ported.
        #[arg(long)]
        deliver: Option<String>,
        /// Override the failure delivery target; only local is ported.
        #[arg(long)]
        failure_deliver: Option<String>,
        /// Optional repeat count.
        #[arg(long)]
        repeat: Option<i64>,
        /// Runs missed while the machine was off: 'on' runs once on return, 'off' skips them.
        #[arg(long, value_parser = parse_catch_up)]
        catch_up: Option<bool>,
        /// Wrap this job's output in the cron header/footer.
        #[arg(long, conflicts_with = "no_wrap_response")]
        wrap_response: bool,
        /// Deliver this job's output raw, without the cron header/footer.
        #[arg(long)]
        no_wrap_response: bool,
        /// Attach a skill (repeatable).
        #[arg(long = "skill")]
        skills: Vec<String>,
        /// Path to a script under the profile's scripts directory.
        #[arg(long)]
        script: Option<String>,
        /// Skip the LLM: run --script on schedule and deliver its stdout.
        #[arg(long)]
        no_agent: bool,
        /// Monitor source script run before the agent each tick.
        #[arg(long)]
        monitor_script: Option<String>,
        /// Monitor source URL fetched before the agent each tick.
        #[arg(long)]
        monitor_url: Option<String>,
        /// Absolute working directory for the job.
        #[arg(long)]
        workdir: Option<String>,
        /// Pin this job to a specific inference model.
        #[arg(long)]
        model: Option<String>,
        /// Lock the current main agent model (and its provider) onto this job; ignored when --model is given.
        #[arg(long)]
        pin: bool,
        /// Inference provider paired with --model.
        #[arg(long)]
        provider: Option<String>,
        /// Pin this job's reasoning effort (none, minimal, low, medium, high, xhigh, max, ultra).
        #[arg(long)]
        reasoning_effort: Option<String>,
        /// Python interpreter for .py scripts.
        #[arg(long)]
        interpreter: Option<String>,
        /// IANA zone for this job's schedule (omit to inherit the profile timezone).
        #[arg(long)]
        timezone: Option<String>,
        /// Catch-up window override in minutes (0-1440) for a cron schedule; 0 = never catch up.
        #[arg(long)]
        grace_minutes: Option<String>,
        /// Each run sees the job's own previous output.
        #[arg(long)]
        continuity: bool,
        /// Create the job paused.
        #[arg(long)]
        paused: bool,
        /// Auditable reason recorded with --paused.
        #[arg(long)]
        paused_reason: Option<String>,
    },
    /// Edit an existing scheduled job.
    Edit {
        /// Job ID or name.
        job: String,
        /// New schedule.
        #[arg(long)]
        schedule: Option<String>,
        /// New prompt or task instruction.
        #[arg(long)]
        prompt: Option<String>,
        /// New human-friendly job name.
        #[arg(long)]
        name: Option<String>,
        /// New delivery target; only local is ported.
        #[arg(long)]
        deliver: Option<String>,
        /// Override the failure delivery target ('' clears it).
        #[arg(long)]
        failure_deliver: Option<String>,
        /// New repeat count.
        #[arg(long)]
        repeat: Option<i64>,
        /// Runs missed while the machine was off: 'on' runs once on return, 'off' skips them.
        #[arg(long, value_parser = parse_catch_up)]
        catch_up: Option<bool>,
        /// Wrap this job's output in the cron header/footer.
        #[arg(long, conflicts_with_all = ["no_wrap_response", "inherit_wrap_response"])]
        wrap_response: bool,
        /// Deliver this job's output raw, without the cron header/footer.
        #[arg(long, conflicts_with = "inherit_wrap_response")]
        no_wrap_response: bool,
        /// Remove this job's override so it follows the global cron.wrap_response again.
        #[arg(long)]
        inherit_wrap_response: bool,
        /// Replace the job's skills with this set (repeatable).
        #[arg(long = "skill")]
        skills: Vec<String>,
        /// Append a skill without replacing the existing list (repeatable).
        #[arg(long = "add-skill")]
        add_skills: Vec<String>,
        /// Remove a specific attached skill (repeatable).
        #[arg(long = "remove-skill")]
        remove_skills: Vec<String>,
        /// Remove all attached skills from the job.
        #[arg(long)]
        clear_skills: bool,
        /// New script path (empty clears it).
        #[arg(long)]
        script: Option<String>,
        /// Enable no-agent mode (requires a script).
        #[arg(long, conflicts_with = "agent")]
        no_agent: bool,
        /// Disable no-agent mode.
        #[arg(long)]
        agent: bool,
        /// Turn on run-to-run continuity.
        #[arg(long, conflicts_with = "no_continuity")]
        continuity: bool,
        /// Turn off run-to-run continuity (other context_from refs are preserved).
        #[arg(long)]
        no_continuity: bool,
        /// New monitor source script (empty clears it).
        #[arg(long)]
        monitor_script: Option<String>,
        /// New monitor source URL (empty clears it).
        #[arg(long)]
        monitor_url: Option<String>,
        /// New absolute working directory (empty clears it).
        #[arg(long)]
        workdir: Option<String>,
        /// Pin this job to a specific inference model (empty clears the pin).
        #[arg(long)]
        model: Option<String>,
        /// Lock the current main agent model (and its provider) onto this job.
        #[arg(long, conflicts_with = "unpin")]
        pin: bool,
        /// Release the job's model pin so it follows the main agent model again.
        #[arg(long)]
        unpin: bool,
        /// Inference provider paired with --model (empty clears it).
        #[arg(long)]
        provider: Option<String>,
        /// Pin this job's reasoning effort (empty clears it).
        #[arg(long)]
        reasoning_effort: Option<String>,
        /// New Python interpreter (empty clears it).
        #[arg(long)]
        interpreter: Option<String>,
        /// IANA zone for this job's schedule (empty clears the pin).
        #[arg(long)]
        timezone: Option<String>,
        /// Catch-up window override in minutes (0-1440); empty restores the computed window.
        #[arg(long)]
        grace_minutes: Option<String>,
    },
    /// Remove a scheduled job by id or name.
    #[command(visible_aliases = ["rm", "delete"])]
    Remove { job: String },
    /// List scheduled jobs from the selected profile's local cron store.
    List {
        /// Include disabled and completed jobs.
        #[arg(long)]
        all: bool,
        /// Print stable JSON fields for scripting.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum McpAction {
    /// Open the interactive MCP catalog picker (default when no subcommand is given).
    Picker,
    /// Add an MCP server entry to config.yaml.
    Add {
        /// Server name used as the config key.
        name: String,
        /// HTTP/SSE endpoint URL.
        #[arg(long)]
        url: Option<String>,
        /// Stdio command (e.g. npx).
        #[arg(long)]
        command: Option<String>,
        /// Arguments for the stdio command.
        #[arg(long, num_args = 0.., allow_hyphen_values = true)]
        args: Vec<String>,
        /// Environment variables for stdio servers (KEY=VALUE).
        #[arg(long, num_args = 0.., value_name = "KEY=VALUE")]
        env: Vec<String>,
        /// Auth method (oauth or header).
        #[arg(long, value_parser = ["oauth", "header"])]
        auth: Option<String>,
        /// Timeout in seconds for the initial connection and tool discovery.
        #[arg(long)]
        connect_timeout: Option<f64>,
        /// Remote transport: streamable-http (default) or sse.
        #[arg(long, value_parser = ["http", "streamable-http", "sse"])]
        transport: Option<String>,
        /// Known MCP preset name (e.g. codex) filling transport when omitted.
        #[arg(long)]
        preset: Option<String>,
    },
    /// Remove an MCP server entry by name.
    #[command(visible_alias = "rm")]
    Remove { name: String },
    /// Test connection to a configured MCP server and list its tools.
    Test { name: String },
    /// Re-probe a configured MCP server and update its enabled tools.
    #[command(visible_alias = "config")]
    Configure { name: String },
    /// Authorize an OAuth MCP server (browser PKCE or device flow).
    Login {
        name: String,
        /// OAuth flow: browser (default) or device.
        #[arg(long, value_parser = ["browser", "device"])]
        flow: Option<String>,
    },
    /// Re-authenticate one OAuth MCP server, or every OAuth server with --all.
    Reauth {
        name: Option<String>,
        /// Re-authenticate every OAuth-configured server sequentially.
        #[arg(long)]
        all: bool,
        /// OAuth flow: browser (default) or device.
        #[arg(long, value_parser = ["browser", "device"])]
        flow: Option<String>,
    },
    /// Remove stored OAuth tokens for one server (or all with --all).
    Logout {
        name: Option<String>,
        /// Remove stored OAuth state for every configured OAuth server.
        #[arg(long)]
        all: bool,
    },
    /// List configured MCP servers using safe summary fields.
    #[command(visible_alias = "ls")]
    List {
        /// Print stable JSON metadata for scripting.
        #[arg(long)]
        json: bool,
    },
    /// List built-in MCP presets usable with `hermes mcp add --preset`.
    Presets {
        /// Print stable JSON metadata for scripting.
        #[arg(long)]
        json: bool,
    },
    /// List optional MCP catalog manifests available for install.
    Catalog {
        /// Print stable JSON metadata for scripting.
        #[arg(long)]
        json: bool,
    },
    /// Install a catalog MCP manifest by name (e.g. `hermes mcp install demo`).
    Install {
        /// Catalog entry name (or `official/<name>`).
        identifier: String,
        /// Credential/non-secret env values as KEY=VALUE.
        #[arg(long, num_args = 0.., value_name = "KEY=VALUE")]
        env: Vec<String>,
    },
    /// Show or publish the OAuth Client ID Metadata Document for self-hosted CIMD.
    Cimd {
        /// Write the document to the profile (`<profile>/oauth/client-metadata.json`).
        #[arg(long)]
        publish: bool,
        /// Client ID URL for the generated document (must be a valid HTTPS CIMD URL).
        #[arg(long)]
        client_id: Option<String>,
        /// Write the document to a specific path instead of the profile.
        #[arg(long)]
        output: Option<std::path::PathBuf>,
        /// Read the default document from a checkout's website/static/oauth/client-metadata.json.
        #[arg(long)]
        checkout: Option<std::path::PathBuf>,
        /// Print stable JSON metadata for scripting.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum WebhookAction {
    /// Create or update a webhook subscription.
    #[command(visible_alias = "add")]
    Subscribe {
        /// Route name used in the URL: /webhooks/<name>.
        name: String,
        /// Prompt template with {dot.notation} payload references.
        #[arg(long, default_value = "")]
        prompt: String,
        /// Comma-separated event types to accept.
        #[arg(long, default_value = "")]
        events: String,
        /// What this subscription does.
        #[arg(long, default_value = "")]
        description: String,
        /// Comma-separated skill names to load.
        #[arg(long, default_value = "")]
        skills: String,
        /// Delivery target name (log, telegram, discord, slack, ...).
        #[arg(long, default_value = "log")]
        deliver: String,
        /// Target chat ID for cross-platform delivery.
        #[arg(long, default_value = "")]
        deliver_chat_id: String,
        /// HMAC secret (auto-generated if omitted).
        #[arg(long, default_value = "", allow_hyphen_values = true)]
        secret: String,
        /// Signature scheme this route accepts.
        #[arg(long, value_parser = ["generic", "github", "gitlab", "linear"])]
        signature: Option<String>,
        /// Bind the route to a multiplexed profile.
        #[arg(long)]
        route_profile: Option<String>,
        /// Skip the agent and deliver the rendered prompt directly.
        #[arg(long)]
        deliver_only: bool,
        /// Also write each delivered message into the target chat's session.
        #[arg(long)]
        mirror_to_session: bool,
        /// Filter/transform script under the profile's scripts directory.
        #[arg(long, default_value = "")]
        script: String,
        /// Fire an existing cron job when this route receives an event.
        #[arg(long, default_value = "")]
        cron_job: String,
    },
    /// List all dynamic subscriptions.
    #[command(visible_alias = "ls")]
    List,
    /// Remove a subscription.
    #[command(visible_alias = "rm")]
    Remove { name: String },
    /// Send a test POST to a webhook route.
    Test {
        name: String,
        #[arg(long, default_value = "")]
        payload: String,
    },
}

#[derive(Subcommand)]
enum HooksAction {
    /// List configured hooks with matcher, timeout and consent state.
    #[command(visible_alias = "ls")]
    List,
    /// Remove a command's allowlist entries.
    #[command(visible_aliases = ["remove", "rm"])]
    Revoke { command: String },
    /// Fire the configured hooks for one event with a synthetic payload.
    Test {
        /// Hook event to fire.
        event: String,
        /// Override the synthetic tool name and apply tool matchers.
        #[arg(long)]
        for_tool: Option<String>,
        /// JSON object merged into the synthetic payload.
        #[arg(long)]
        payload_file: Option<PathBuf>,
    },
    /// Check each hook's script and allowlist state without running it.
    Doctor,
}

#[derive(Subcommand)]
enum SkillsAction {
    /// Stop bundled skills from being seeded into this profile.
    OptOut {
        /// Also delete already-present unmodified bundled skills (not ported).
        #[arg(long)]
        remove: bool,
        /// Skip confirmation when using --remove.
        #[arg(long)]
        yes: bool,
    },
    /// Re-enable bundled-skill seeding (undo opt-out).
    OptIn {
        /// Re-seed bundled skills after removing the marker.
        #[arg(long)]
        sync: bool,
    },
    /// Backfill or restore official optional skills from repo source.
    RepairOfficial {
        name: String,
        #[arg(long)]
        restore: bool,
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Trust a project so its repo-local skills load.
    Trust {
        /// Project root (default: nearest ancestor with .git).
        path: Option<String>,
    },
    /// Revoke project-skill trust for a repo.
    Untrust {
        /// Project root (default: nearest ancestor with .git).
        path: Option<String>,
    },
    /// Manage custom GitHub skill sources.
    Tap {
        #[command(subcommand)]
        action: SkillsTapAction,
    },
    /// List installed skills from the selected profile's skills directory.
    List {
        /// Restrict to installed source types (local/create_dir/external/project roots are loaded).
        #[arg(long, default_value = "all", value_parser = ["all", "hub", "builtin", "local"])]
        source: String,
        /// Hide skills disabled in the selected profile's config.yaml.
        #[arg(long)]
        enabled_only: bool,
        /// Print stable JSON metadata for scripting.
        #[arg(long)]
        json: bool,
    },
    /// Show a bounded preview of an installed profile-local skill without loading it.
    #[command(alias = "show", alias = "info")]
    Inspect {
        /// Installed skill name or profile-relative path.
        identifier: String,
        /// Print stable JSON metadata and the bounded SKILL.md preview.
        #[arg(long)]
        json: bool,
    },
    /// Search local skills plus configured Skills Hub registries.
    Search {
        query: String,
        #[arg(long, default_value = "all")]
        source: String,
        #[arg(long, default_value_t = 25, allow_negative_numbers = true)]
        limit: i64,
        #[arg(long)]
        json: bool,
    },
    /// Install a skill from a local directory, URL or registry identifier (quarantine + scan).
    Install {
        identifier: String,
        #[arg(long, default_value = "")]
        category: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        force: bool,
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Remove a hub-installed skill.
    Uninstall {
        name: String,
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Check installed hub skills for upstream updates.
    Check { name: Option<String> },
    /// Update installed hub skills from their recorded source registry.
    Update {
        name: Option<String>,
        /// Overwrite skills that have local edits (skipped by default).
        #[arg(long)]
        force: bool,
    },
    /// Re-scan installed hub skills; --deep adds the Python AST diagnostic.
    Audit {
        name: Option<String>,
        #[arg(long)]
        deep: bool,
    },
    /// List bundled skills you have edited.
    ListModified {
        #[arg(long)]
        json: bool,
    },
    /// Show how your copy of a bundled skill differs from stock.
    Diff { name: String },
    /// Reset a bundled skill's manifest tracking (optionally restoring from stock).
    Reset {
        name: String,
        #[arg(long)]
        restore: bool,
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Browse all available Skills Hub skills, paginated (official first).
    Browse {
        #[arg(long, default_value_t = 1, allow_negative_numbers = true)]
        page: i64,
        #[arg(long = "size", default_value_t = 20, allow_negative_numbers = true)]
        size: i64,
        #[arg(long, default_value = "all")]
        source: String,
    },
    /// List or toggle per-skill enablement, globally or for one platform.
    Config {
        #[arg(long)]
        platform: Option<String>,
        #[arg(long = "enable")]
        enable: Vec<String>,
        #[arg(long = "disable")]
        disable: Vec<String>,
        /// Enable every skill in a category (repeatable).
        #[arg(long = "enable-category")]
        enable_category: Vec<String>,
        /// Disable every skill in a category (repeatable; essential skills stay enabled).
        #[arg(long = "disable-category")]
        disable_category: Vec<String>,
        /// Interactive numbered checklist (upstream checklist parity when no curses UI).
        #[arg(long)]
        interactive: bool,
        #[arg(long)]
        json: bool,
    },
    /// Publish a local skill to a registry (GitHub PR or ClawHub submission).
    Publish {
        skill_path: String,
        #[arg(long = "to", default_value = "github")]
        target: String,
        #[arg(long, default_value = "")]
        repo: String,
    },
    /// Export/import hub skill configuration and taps.
    Snapshot {
        #[command(subcommand)]
        action: SkillsSnapshotAction,
    },
}

#[derive(Subcommand)]
enum SkillsSnapshotAction {
    /// Export installed skills and taps to a file (use `-` for stdout).
    Export { output: String },
    /// Import taps and install skills from a snapshot file.
    Import {
        input: String,
        #[arg(long)]
        force: bool,
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum CuratorAction {
    /// Show curator status and skill stats.
    Status,
    /// Show usage telemetry for all skills with provenance.
    Usage {
        #[arg(long, default_value = "activity", value_parser = ["activity", "recent", "name"])]
        sort: String,
        #[arg(long, value_parser = ["agent", "bundled", "hub", "external", "plugin"])]
        provenance: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Trigger a curator review now (LLM consolidation uses auxiliary.curator).
    Run {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        synchronous: bool,
        #[arg(long)]
        background: bool,
        #[arg(long)]
        consolidate: bool,
    },
    /// Pause the curator until resumed.
    Pause,
    /// Resume a paused curator.
    Resume,
    /// Pin a skill so the curator never auto-transitions it.
    Pin { skill: String },
    /// Unpin a skill.
    Unpin { skill: String },
    /// Lock a skill so the agent cannot change it.
    Lock { skill: String },
    /// Lift a content lock.
    Unlock { skill: String },
    /// List curation-eligible skills with no provenance marker.
    ListUnmanaged,
    /// Hand unmanaged skills to the curator (provenance is a user declaration).
    Adopt {
        /// Skill name(s) to adopt. Omit when using --all-unmanaged.
        skill: Vec<String>,
        #[arg(long)]
        all_unmanaged: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Restore an archived skill.
    Restore { skill: String },
    /// List archived skills.
    ListArchived,
    /// Manually archive a skill (move to .archive/, excluded from prompt).
    Archive { skill: String },
    /// Bulk-archive curator-managed skills idle for >= N days.
    Prune {
        #[arg(long, allow_negative_numbers = true)]
        days: Option<i64>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Permanently delete archived skills older than curator.archive_ttl_days.
    Purge {
        #[arg(long, allow_negative_numbers = true)]
        days: Option<i64>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Take a manual tar.gz snapshot of skills.
    Backup {
        #[arg(long)]
        reason: Option<String>,
    },
    /// List the per-mutation skill audit ledger, or compact it.
    Ledger {
        #[arg(long)]
        skill: Option<String>,
        #[arg(long, default_value_t = 20, allow_negative_numbers = true)]
        limit: i64,
        #[arg(long)]
        compact: bool,
    },
    /// Restore a single mutation by ledger entry id.
    Rollback {
        entry_id: Option<String>,
        #[arg(long)]
        list: bool,
        #[arg(long)]
        id: Option<String>,
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum PluginsAction {
    /// List installed plugins.
    #[command(visible_alias = "ls")]
    List {
        /// Show only enabled plugins.
        #[arg(long)]
        enabled: bool,
        /// Show only user-installed plugins (hides bundled).
        #[arg(long)]
        user: bool,
        /// Hide bundled plugins.
        #[arg(long)]
        no_bundled: bool,
        /// Print compact plain-text output instead of the table view.
        #[arg(long)]
        plain: bool,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show details for one plugin.
    #[command(visible_alias = "info")]
    Show {
        /// Plugin name or key to show.
        name: String,
    },
    /// Enable a disabled plugin.
    Enable {
        /// Plugin name or key to enable.
        name: String,
    },
    /// Disable a plugin without removing it.
    Disable {
        /// Plugin name or key to disable.
        name: String,
    },
    /// View a plugin's declared settings.
    #[command(visible_aliases = ["configure", "settings"])]
    Config {
        /// Plugin name or key to configure.
        name: String,
    },
    /// Show declared vs granted capabilities per plugin.
    Capabilities {
        /// Plugin id to inspect (omit to list all).
        name: Option<String>,
    },
    /// Show or set unattended plugin updates (plugins.auto_apply).
    #[command(visible_alias = "autoupdate")]
    AutoUpdate {
        /// on or off (omit to show the current setting).
        #[arg(value_parser = ["on", "off"])]
        state: Option<String>,
    },
    /// Check whether installed plugins have updates (read-only).
    #[command(visible_alias = "check")]
    CheckUpdates {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Adopt a self-cloned git plugin directory into tracked provenance.
    Adopt {
        /// Installed plugin name or directory name.
        name: String,
    },
    /// Trust a plugin manifest's update_url after review.
    TrustUpdateUrl {
        /// Installed plugin name or directory name.
        name: String,
    },
    /// Validate one plugin through static discovery and registration checks.
    Doctor {
        /// Plugin directory or installed plugin id (default: current directory).
        #[arg(default_value = ".")]
        target: String,
        /// Exit non-zero when any error finding is reported.
        #[arg(long)]
        ci: bool,
        /// Prepare declared Python dependencies through the bounded PM before probing.
        #[arg(long)]
        install_deps: bool,
        /// Answer the Python dependency consent question non-interactively for doctor.
        #[arg(long)]
        yes_deps: bool,
    },
    /// Remove an installed plugin.
    #[command(visible_aliases = ["rm", "uninstall"])]
    Remove {
        /// Plugin directory name or key to remove.
        name: String,
    },
    /// Declarative, shareable plugin sets (hermes-pack.yaml).
    Pack {
        #[command(subcommand)]
        action: PackAction,
    },
    /// Validate a plugin directory for catalog admission.
    Validate {
        /// Path to the plugin directory.
        path: String,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// List plugin idle tasks or pause/resume one.
    IdleTasks {
        /// Plugin id (required with --pause/--resume).
        plugin: Option<String>,
        /// Stop running TASK until resumed.
        #[arg(long, conflicts_with = "resume")]
        pause: Option<String>,
        /// Resume a paused TASK.
        #[arg(long, conflicts_with = "pause")]
        resume: Option<String>,
    },
    /// Install a plugin from a local directory, ZIP archive, catalog name, or Git URL.
    Install {
        /// Local plugin directory/archive path, catalog name, Git URL, or owner/repo shorthand.
        identifier: String,
        /// Reinstall over an existing plugin (replaces its tree).
        #[arg(long, short = 'f')]
        force: bool,
        /// Exact 40-character commit pin for Git/catalog installs.
        #[arg(long = "ref", value_name = "COMMIT_SHA")]
        reference: Option<String>,
        /// DANGEROUS: bypass the catalog removed-plugin blocklist check.
        #[arg(long)]
        allow_removed: bool,
        /// Skip dependency consent (installs disabled).
        #[arg(long, conflicts_with = "yes_deps")]
        no_deps: bool,
        /// Answer Python dependency consent yourself (prepares declared Python deps through the bounded PM).
        #[arg(long, conflicts_with = "no_deps")]
        yes_deps: bool,
        /// Answer Node sidecar consent yourself (runs npm ci/install in the plugin's own node_modules).
        #[arg(long, conflicts_with = "no_deps")]
        yes_node: bool,
        /// Enable the plugin after install.
        #[arg(long, conflicts_with = "no_enable")]
        enable: bool,
        /// Install disabled.
        #[arg(long, conflicts_with = "enable")]
        no_enable: bool,
    },
    /// Update an installed plugin, or all plugins with updates when no name is given.
    Update {
        /// Plugin name to update (omit to plan/update every plugin with an update).
        name: Option<String>,
        /// Update all listed plugins without an interactive confirmation.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Apply even when a security scan returns a caution verdict (one named plugin).
        #[arg(long, short = 'f')]
        force: bool,
        /// Answer Python dependency consent for new/changed requirements on this update.
        #[arg(long)]
        yes_deps: bool,
        /// Answer Node sidecar (package.json) refresh consent for this update.
        #[arg(long)]
        yes_node: bool,
    },
    /// Search the curated plugin catalog (local YAML directory or live JSON catalog).
    Search {
        /// Query matched against names, descriptions and declared tools.
        term: Option<String>,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// List every entry in the curated plugin catalog.
    Browse,
}

#[derive(Subcommand)]
enum PackAction {
    /// Emit a pack YAML for the current install on stdout.
    Export {
        /// Only include plugins currently in plugins.enabled.
        #[arg(long)]
        enabled_only: bool,
        /// Pack name to embed in the exported YAML.
        #[arg(long, default_value = "my-hermes-pack")]
        name: String,
    },
    /// Dry-run: parse and display a pack without installing.
    Show {
        /// Path to a hermes-pack.yaml file or https:// URL.
        source: String,
    },
    /// Install every pinned plugin in a pack (review, confirm, fan out).
    Install {
        /// Path to a hermes-pack.yaml file or https:// URL.
        source: String,
        /// Reinstall over existing plugins.
        #[arg(long, short = 'f')]
        force: bool,
        /// Confirm the reviewed pack non-interactively.
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum CheckpointsAction {
    /// Show total size, project count and per-project breakdown.
    #[command(alias = "list")]
    Status {
        /// Max projects to list.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Delete orphan/stale checkpoints and reclaim store space.
    Prune {
        /// Drop projects whose last_touch is older than N days.
        #[arg(long, default_value_t = 7)]
        retention_days: i64,
        /// Store size cap in MB (reported; history shrinking remains unported).
        #[arg(long, default_value_t = 500)]
        max_size_mb: i64,
        /// Skip deleting projects whose workdir no longer exists.
        #[arg(long)]
        keep_orphans: bool,
        /// Skip the orphan-deletion confirmation.
        #[arg(short = 'f', long)]
        force: bool,
    },
    /// Delete the entire checkpoint base (all /rollback history).
    Clear {
        /// Skip the confirmation.
        #[arg(short = 'f', long)]
        force: bool,
    },
    /// Delete only the legacy-<ts>/ archives from v1 migration.
    ClearLegacy {
        /// Skip the confirmation.
        #[arg(short = 'f', long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum ClipboardAction {
    /// Write the clipboard image to a file.
    Image {
        /// File to write (overwritten).
        #[arg(long)]
        out: PathBuf,
        /// Print one JSON object on stdout.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum MoaAction {
    /// Show current MoA model slots.
    #[command(visible_alias = "ls")]
    List,
    /// Interactively pick MoA models.
    #[command(visible_alias = "config")]
    Configure { name: Option<String> },
    /// Delete a MoA preset.
    #[command(visible_alias = "rm")]
    Delete { name: String },
}

#[derive(Subcommand)]
enum BundlesAction {
    /// List installed skill bundles.
    List,
    /// Show one bundle's contents.
    Show { name: String },
    /// Create a bundle from one or more skills.
    Create {
        name: String,
        /// Skill name to include (repeatable).
        #[arg(short = 's', long = "skill")]
        skills: Vec<String>,
        /// Human-readable description shown in listings.
        #[arg(short = 'd', long, default_value = "")]
        description: String,
        /// Extra guidance prepended to the loaded skill content.
        #[arg(short = 'i', long, default_value = "")]
        instruction: String,
        /// Overwrite an existing bundle with the same name.
        #[arg(short = 'f', long)]
        force: bool,
    },
    /// Delete a skill bundle.
    Delete { name: String },
    /// Re-scan the bundles directory and report changes.
    Reload,
}

#[derive(Subcommand)]
enum SkillsTapAction {
    /// List configured taps.
    List,
    /// Add a GitHub repo as a skill source.
    Add {
        /// GitHub repo (e.g. owner/repo).
        repo: String,
    },
    /// Remove a tap.
    Remove {
        /// Tap name to remove.
        name: String,
    },
}

#[derive(Subcommand)]
enum FallbackAction {
    /// Show the current fallback chain.
    #[command(visible_alias = "ls")]
    List,
    /// Pick a provider + model and append it to the chain.
    Add {
        /// Wipe the model picker disk cache while choosing.
        #[arg(long)]
        refresh: bool,
    },
    /// Check each entry's provider and credential without starting a session.
    Check {
        /// Also send one live inference request per entry.
        #[arg(long)]
        live: bool,
        /// Print the results as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Pick an entry to delete from the chain.
    #[command(visible_alias = "rm")]
    Remove,
    /// Remove all fallback entries.
    Clear {
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum MemoryAction {
    /// Show built-in memory settings and the configured external provider.
    Status,
    /// Select and configure an external memory provider.
    Setup {
        /// Provider to configure directly, skipping the picker.
        provider: Option<String>,
    },
    /// Disable the external memory provider (built-in memory stays active).
    Off,
    /// Erase built-in memory files after listing them.
    Reset {
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
        /// Which store to reset: all (default), memory, or user.
        #[arg(long, default_value = "all", value_parser = ["all", "memory", "user"])]
        target: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum ApiModeArg {
    #[value(name = "chat_completions")]
    ChatCompletions,
    #[value(name = "anthropic_messages")]
    AnthropicMessages,
    #[value(name = "codex_responses")]
    CodexResponses,
    #[value(name = "bedrock_converse", alias = "bedrock", alias = "converse")]
    BedrockConverse,
    #[value(
        name = "gemini_native",
        alias = "gemini",
        alias = "generate_content",
        alias = "vertex_native"
    )]
    GeminiNative,
}

impl From<ApiModeArg> for ApiMode {
    fn from(arg: ApiModeArg) -> Self {
        match arg {
            ApiModeArg::ChatCompletions => Self::ChatCompletions,
            ApiModeArg::AnthropicMessages => Self::AnthropicMessages,
            ApiModeArg::CodexResponses => Self::CodexResponses,
            ApiModeArg::BedrockConverse => Self::BedrockConverse,
            ApiModeArg::GeminiNative => Self::GeminiNative,
        }
    }
}

#[derive(Subcommand)]
enum SkinAction {
    /// List available skins.
    List,
    /// Switch the active skin.
    Use { name: String },
    /// Set one color of the active skin in place.
    Set {
        /// Color key (e.g. ui_tool, ui_accent, background).
        key: String,
        /// Hex color (#rrggbb).
        value: String,
        /// Target a specific skin instead of the active one.
        #[arg(long)]
        skin: Option<String>,
    },
}

#[derive(Subcommand)]
enum ProfileAction {
    /// Create a new profile.
    Create {
        name: String,
        /// Copy config.yaml, .env, SOUL.md and skills from the selected profile.
        #[arg(long)]
        clone: bool,
        /// Full copy of the selected profile (all state, excluding per-profile history).
        #[arg(long)]
        clone_all: bool,
        /// Source profile to clone from; implies --clone unless --clone-all is set.
        #[arg(long, value_name = "SOURCE")]
        clone_from: Option<String>,
        /// Also copy the source's messaging channels (bot tokens, allowlists, platform sections).
        #[arg(long)]
        clone_channels: bool,
        /// With --clone/--clone-from: also carry the agent-importers sync manifest.
        #[arg(long)]
        sync_imports: bool,
        /// Pin the new profile's main model (requires a provider; dashboard/CLI picker value).
        #[arg(long, value_name = "MODEL")]
        model: Option<String>,
        /// Provider for --model.
        #[arg(long, value_name = "PROVIDER")]
        provider: Option<String>,
        /// MCP server JSON object (or @FILE/path with a JSON object or array); repeatable.
        #[arg(long = "mcp-server", alias = "mcp-servers", value_name = "JSON")]
        mcp_servers: Vec<String>,
        /// Keep only these installed skills after create (repeatable or comma-separated).
        #[arg(long = "keep-skills", value_name = "NAME", value_delimiter = ',')]
        keep_skills: Vec<String>,
        /// Skip wrapper script creation.
        #[arg(long)]
        no_alias: bool,
        /// Create an empty profile with no bundled skills.
        #[arg(long)]
        no_skills: bool,
        /// One- or two-sentence description of what this profile is good at.
        #[arg(long)]
        description: Option<String>,
        /// Copy the logins (auth.json) once instead of sharing the default profile's.
        #[arg(long)]
        isolated_auth: bool,
        /// Copy no API keys, logins or model from the launch profile.
        #[arg(long)]
        no_credentials: bool,
    },
    /// Set the sticky default profile.
    Use { name: String },
    /// List all profiles.
    List,
    /// Show profile details.
    Show { name: String },
    /// Delete a profile.
    Delete {
        profile_name: String,
        /// Skip the confirmation prompt.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Read or set a profile's description.
    Describe {
        profile_name: Option<String>,
        /// Set the description to this exact text.
        #[arg(long)]
        text: Option<String>,
        /// Auto-generate the description via the auxiliary LLM (not ported).
        #[arg(long)]
        auto: bool,
        /// With --auto, replace user-authored descriptions too.
        #[arg(long)]
        overwrite: bool,
        /// With --auto, run on every profile missing a description.
        #[arg(long = "all")]
        all_missing: bool,
    },
    /// Manage wrapper scripts.
    Alias {
        profile_name: String,
        /// Remove the wrapper script.
        #[arg(long)]
        remove: bool,
        /// Custom alias name (default: profile name).
        #[arg(long = "name", value_name = "NAME")]
        alias_name: Option<String>,
    },
    /// Rename a profile ('default': sets a display name; id unchanged).
    Rename { old_name: String, new_name: String },
    /// Retry session/routing/kanban identity migration for a renamed profile.
    MigrateIdentity { old_name: String, new_name: String },
    /// Show a profile's distribution manifest.
    Info { profile_name: String },
    /// Export a profile to a tar.gz archive.
    Export {
        profile_name: String,
        /// Output archive file (default: profile-exports/<name>-<timestamp>.tar.gz).
        #[arg(short = 'o', long)]
        output: Option<std::path::PathBuf>,
    },
    /// Import a profile from a tar.gz archive.
    Import {
        archive: std::path::PathBuf,
        /// Profile name (default: inferred from the archive's top-level directory).
        #[arg(long = "name")]
        name: Option<String>,
    },
    /// Read or replace a profile's SOUL.md (or AGENTS.md with --agents).
    Soul {
        profile_name: String,
        /// Set the file contents to this exact text.
        #[arg(long, conflicts_with = "file")]
        text: Option<String>,
        /// Set the file contents from a local UTF-8 file.
        #[arg(long, conflicts_with = "text")]
        file: Option<std::path::PathBuf>,
        /// Edit AGENTS.md instead of SOUL.md.
        #[arg(long)]
        agents: bool,
    },
    /// Backfill identity files and remove stale staging trees for named profiles.
    Repair { profile_name: Option<String> },
}

#[derive(Subcommand)]
enum ApprovalAction {
    /// Show the selected profile's approval policy as JSON.
    Policy,
    List,
    /// Dry-run the approval verdict for a command.
    Test {
        /// Terminal backend type to evaluate against (only local is ported).
        #[arg(long, default_value = "local")]
        env_type: String,
        #[arg(long)]
        json: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Propose command_allowlist entries from past approvals.
    Suggest {
        /// Merge the numbered proposals (from a prior run) into command_allowlist.
        #[arg(long)]
        apply: Option<String>,
        /// Emit machine-readable JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
        /// How far back to scan session history (0 = all).
        #[arg(long, default_value_t = 90)]
        days: i64,
        /// Minimum approval count for a pattern to be proposed.
        #[arg(long, default_value_t = 2)]
        min_count: i64,
        /// Maximum number of proposals to show.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Path to an alternate session database.
        #[arg(long)]
        db: Option<PathBuf>,
    },
    /// Import `command_allowlist` from an upstream profile's config.yaml as permanent grants.
    ImportAllowlist {
        /// The upstream profile's config.yaml.
        #[arg(long)]
        source: PathBuf,
    },
    Revoke {
        tool: String,
        rule: String,
    },
}

/// Stack size for the thread that runs the CLI. Windows gives the main thread
/// only 1 MiB, which the clap command tree and the async state machines outgrow.
const MAIN_STACK_BYTES: usize = 16 * 1024 * 1024;

fn main() -> Result<()> {
    std::thread::Builder::new()
        .name("hermes-main".into())
        .stack_size(MAIN_STACK_BYTES)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("build the tokio runtime")?
                .block_on(async {
                    let result = run().await;
                    // Stop shared MCP servers; statics are never dropped at exit.
                    hermes_tools::mcp::shutdown_sessions();
                    result
                })
        })
        .context("spawn the main thread")?
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// Print the run-elsewhere refusal and exit 1 for commands that run a profile turn before any
/// banner, agent construction or credential read (upstream `exit_if_profile_runs_elsewhere`).
fn refuse_if_profile_runs_elsewhere(home: &std::path::Path) {
    if let Some(entry) = hermes_config::profiles_run_elsewhere::run_elsewhere_for_home(home) {
        eprintln!("{}", entry.message());
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    hermes_gateway::code_skew::record_boot_fingerprint();
    hermes_config::profile_config::install_profile_config_migrator(
        config_cmd::migrate_profile_config_if_outdated,
    );
    cron_scheduler::install_gateway_event_runner();
    let cli = Cli::parse();
    let root = match cli.state_dir.clone() {
        Some(root) => root,
        None if matches!(&cli.action, Action::Completion { .. }) => {
            let home = std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(std::path::PathBuf::from)
                .unwrap_or_default();
            home.join(".hermes")
        }
        None if matches!(&cli.action, Action::Verify { .. } | Action::Update { .. }) => {
            std::env::temp_dir()
        }
        None => anyhow::bail!("set --state-dir or HERMES_RUST_HOME"),
    };

    // `Profiles::at` resolves a selected profile directory (`<state>/profiles/<name>`) back to
    // its state root, so every command (including completion) works from either launch form.
    let profiles = Profiles::at(root)?.with_lifecycle_hook(
        crate::memory_host::profile_lifecycle_hook(crate::memory_host::default_registry()),
    );
    let profiles_dir = profiles.state_root().join("profiles");

    match cli.action {
        Action::Chat {
            query,
            retry,
            resume,
            fixture,
            model,
            base_url,
            api_mode,
            stream,
            fixture_tools,
            max_turns,
            toolsets,
            workspace,
            json,
        } => {
            let root = profiles.select(cli.profile.as_deref())?;
            refuse_if_profile_runs_elsewhere(&root);
            if let Some(notice) = hermes_tools::terminal::startup_availability_notice(&root) {
                eprintln!("{notice}");
            }
            let explicit_toolsets = !toolsets.is_empty();
            let config_source = profiles::read_config(&root)?;
            let posture_config =
                hermes_config::document::merged_config_for_profile(&root, &config_source)
                    .unwrap_or_else(|_| serde_json::json!({}));
            hermes_config::security_posture::log_startup_security_warnings(
                &root,
                &posture_config,
                false,
                &mut |line| {
                    let _ = crate::logs_cmd::append(&root, "WARNING", "security", "", line);
                },
            );
            let _ = hermes_tools::checkpoints::auto_prune_from_config(
                &root,
                &config_source,
                &hermes_runtime::clock::SystemClock,
            );
            let disabled_toolsets =
                hermes_tools::toolset_scope::DisabledToolsets::load(&config_source);
            let mut mcp_servers = Vec::new();
            let mut toolsets: Vec<Toolset> = toolsets
                .into_iter()
                .filter_map(|choice| match choice {
                    ToolsetChoice::Native(toolset) => Some(toolset),
                    ToolsetChoice::Mcp(server) => {
                        mcp_servers.push(server);
                        None
                    }
                })
                .collect();
            toolsets.retain(|toolset| {
                hermes_config::toolsets::toolset_allowed_for_platform(toolset.name(), "cli")
                    && !disabled_toolsets.is_disabled(toolset.name())
            });
            anyhow::ensure!(
                (toolsets.contains(&Toolset::FILE)
                    || toolsets.contains(&Toolset::TERMINAL)
                    || toolsets.contains(&Toolset::CODE_EXECUTION))
                    == workspace.is_some(),
                "--workspace must be specified together with --toolset file, terminal or code_execution"
            );
            let workspace = workspace
                .map(|path| kanban_cmd::open_chat_workspace(&path, profiles.state_root()))
                .transpose()
                .context("open tool workspace")?;
            let interactive_chat = query.is_none() && !retry;
            if interactive_chat
                && let Some(notice) =
                    hermes_tools::checkpoints::checkpoint_footprint_notice_from_config(
                        &root,
                        &config_source,
                    )
            {
                eprintln!("{notice}");
            }
            if interactive_chat
                && let Some(notice) =
                    hermes_config::skills::project_skills_notice_for_profile(&root, None)
            {
                eprintln!("{notice}");
            }
            // Interactive chat uses the profile's toolsets. One-shot chat retains explicit tool selection.
            let toolsets = if !explicit_toolsets && interactive_chat && !fixture_tools {
                hermes_tools::cli_default_toolsets(&config_source)
                    .context("read selected profile toolsets")?
            } else {
                toolsets
            };
            let fixture_model = fixture
                .as_ref()
                .map(|path| FixtureModel::open(path))
                .transpose()?;
            let project_cwd = workspace
                .as_ref()
                .map(|workspace| workspace.root_path().to_path_buf())
                .or_else(|| std::env::current_dir().ok());
            let mut tools = Tools::new(
                fixture.is_some() || fixture_tools,
                &toolsets,
                workspace,
                &root,
            )
            .with_project_cwd(project_cwd);
            if !interactive_chat {
                tools = tools.with_oneshot_footprint();
            }
            if interactive_chat && crate::skills_secret_prompt::is_interactive_stdin() {
                tools = tools.with_skill_secret_capture(
                    crate::skills_secret_prompt::terminal_secret_capture(&root),
                );
            }
            if let Some(search_config) = hermes_tools::deferral::config_from_yaml(&config_source) {
                tools = tools.with_tool_search(search_config);
            }
            // Explicit toolsets are an allowlist, so only named MCP servers join them; otherwise
            // the profile's CLI selection applies, for one-shot queries too.
            let mcp_selection = if explicit_toolsets {
                hermes_tools::mcp::McpSelection::Only(mcp_servers.clone())
            } else {
                hermes_tools::mcp::McpSelection::Configured(
                    hermes_config::toolsets::platform_toolsets(&config_source, "cli")
                        .context("read selected profile toolsets")?,
                )
            };
            if !mcp_servers.is_empty() {
                let configured = hermes_tools::mcp::try_load_servers(&root)
                    .map_err(anyhow::Error::msg)
                    .context("read mcp_servers")?;
                for server in &mcp_servers {
                    anyhow::ensure!(
                        hermes_tools::mcp::server_name(server, &configured).is_some(),
                        "--toolset {server}: no such server in mcp_servers"
                    );
                }
            }
            let mcp_context = hermes_tools::mcp::SessionInteractiveContext::new();
            let mcp = hermes_tools::mcp::session_tools_with_context(
                &root,
                &mcp_selection,
                Some(Arc::clone(&mcp_context)),
            )
            .await;
            for problem in &mcp.problems {
                eprintln!("warning: {problem}");
            }
            tools = tools.with_mcp_tools(mcp.tools);
            // Only `plugins.isolation: host` starts the external Python worker; the default
            // in-process runtime remains Python-free and profiles with no enabled plugins
            // spawn nothing. The host is always attached to the native turn loop as the
            // lifecycle-hook seam; without a host every hook call is a no-op.
            let plugin_host = match hermes_tools::plugins::PluginHost::load_profile(&root).await {
                Ok(host) => {
                    let host = Arc::new(host);
                    let plugin_tools = host.plugin_tools().await;
                    if !plugin_tools.is_empty() {
                        tools = tools.with_plugin_tools(plugin_tools);
                    }
                    let plugin_skills: Vec<hermes_tools::skills_tool::PluginSkill> = host
                        .skill_registrations()
                        .await
                        .into_iter()
                        .map(|skill| hermes_tools::skills_tool::PluginSkill {
                            qualified_name: skill.qualified_name,
                            namespace: skill.namespace,
                            name: skill.name,
                            path: skill.path,
                            description: skill.description,
                            frontmatter: skill.frontmatter.as_object().cloned().unwrap_or_default(),
                        })
                        .collect();
                    if !plugin_skills.is_empty() {
                        tools = tools.with_plugin_skills(plugin_skills);
                    }
                    let mut providers_by_owner: std::collections::BTreeMap<
                        String,
                        Vec<hermes_providers::registry::PluginProviderProfile>,
                    > = std::collections::BTreeMap::new();
                    for provider in host.provider_registrations().await {
                        providers_by_owner
                            .entry(provider.plugin_key.clone())
                            .or_default()
                            .push(hermes_providers::registry::PluginProviderProfile {
                                owner: provider.plugin_key,
                                name: provider.name,
                                base_url: provider.base_url,
                                key_env: provider.key_env,
                                aliases: provider.aliases,
                                api_mode: provider.api_mode,
                                display_name: provider.display_name,
                                model: provider.model,
                            });
                    }
                    for (owner, profiles) in providers_by_owner {
                        if let Err(error) =
                            hermes_providers::registry::register_plugin_profiles(&owner, profiles)
                        {
                            eprintln!("warning: plugin provider registration skipped: {error}");
                        }
                    }
                    Some(host)
                }
                Err(error) => {
                    eprintln!("warning: plugin host discovery failed: {error}");
                    None
                }
            };
            let is_resume = resume.is_some();
            let id = resume.unwrap_or_else(SessionId::new_interactive);
            mcp_context.set_session_id(id.as_str());
            let _skill_lifecycle_observer = plugin_host
                .as_ref()
                .map(|host| crate::plugin_lifecycle::subscribe_skill_lifecycle(Arc::clone(host)));
            let plugin_turn_hooks = plugin_host
                .clone()
                .map(|host| host as Arc<dyn hermes_runtime::TurnHooks>);
            let (mut tools, memory_manager, _lifecycle_hooks) =
                crate::memory_host::attach(&root, id.as_str(), "cli", tools, plugin_turn_hooks);
            let profile_config =
                ModelConfig::parse_for_profile(&root, &profiles::read_config(&root)?)
                    .context("read selected profile model settings")?;
            let mut compaction = Some(compaction::policy(&profile_config));
            if let Some(policy) = compaction.as_mut() {
                policy.archive_root = Some(root.clone());
            }
            let (host_model, host_provider, host_base_url, host_mode, host_api_key) = if fixture
                .is_some()
            {
                let base_url = profile_config.base_url.clone().unwrap_or_default();
                let mode = ApiMode::resolve_for(
                    profile_config.provider.as_deref(),
                    None,
                    profile_config.api_mode.as_deref(),
                    &base_url,
                    profile_config.model.as_deref(),
                )
                .unwrap_or(ApiMode::ChatCompletions);
                (
                    profile_config
                        .model
                        .clone()
                        .unwrap_or_else(|| "fixture".to_owned()),
                    profile_config
                        .provider
                        .clone()
                        .filter(|name| !name.eq_ignore_ascii_case("auto")),
                    base_url,
                    mode,
                    None,
                )
            } else {
                let explicit_config = ModelConfig::default();
                let config = if model.is_some() && base_url.is_some() {
                    &explicit_config
                } else {
                    &profile_config
                };
                let api_mode_arg = api_mode.map(ApiMode::from);
                let custom = providers::main_route_for_profile(
                    Some(&root),
                    config,
                    base_url.as_deref(),
                    api_mode_arg,
                );
                let base_url = base_url
                    .clone()
                    .or_else(|| custom.as_ref().map(|route| route.base_url.clone()))
                    .or_else(|| config.base_url.clone())
                    .unwrap_or_default();
                let model_name = model
                    .clone()
                    .or_else(|| config.model.clone())
                    .or_else(|| custom.as_ref().and_then(|route| route.model.clone()))
                    .unwrap_or_default();
                let mode = match &custom {
                    Some(route) => route.mode,
                    None => ApiMode::resolve_for(
                        custom
                            .as_ref()
                            .map(|route| route.provider.as_str())
                            .or(config.provider.as_deref()),
                        api_mode_arg,
                        config.api_mode.as_deref(),
                        &base_url,
                        Some(model_name.as_str()),
                    )
                    .unwrap_or(ApiMode::ChatCompletions),
                };
                let provider = custom
                    .as_ref()
                    .map(|route| route.provider.clone())
                    .or_else(|| {
                        config
                            .provider
                            .clone()
                            .filter(|name| !name.eq_ignore_ascii_case("auto"))
                    });
                let api_key = custom
                    .as_ref()
                    .map(|route| route.key.clone())
                    .filter(|key| !key.is_empty());
                (model_name, provider, base_url, mode, api_key)
            };
            let cache_route = (
                host_model.clone(),
                host_provider.clone(),
                host_base_url.clone(),
                host_mode,
            );
            let approval_context = tools.approval_context();
            let process_registry = tools.process_registry_root().map(|r| (*r).clone());
            let host = std::sync::Arc::new(hermes_tools::delegation::DelegationHost::new(
                hermes_tools::delegation::DelegationHostOptions {
                    profile: root.clone(),
                    workspace_root: tools.workspace_root().map(PathBuf::from),
                    workspace_state: profiles.state_root().to_path_buf(),
                    toolsets: tools.selected_toolsets(),
                    mcp_tools: tools.mcp_tools(),
                    depth: 0,
                    parent_session_id: Some(id.to_string()),
                    parent_model: host_model,
                    parent_provider: host_provider,
                    parent_base_url: host_base_url,
                    parent_mode: host_mode,
                    parent_api_key: host_api_key.clone(),
                    fixture: fixture_model
                        .as_ref()
                        .and_then(FixtureModel::delegation_schedule),
                    compaction: compaction.clone(),
                    approval_context,
                    process_registry,
                    hooks: tools.turn_hook_handle(),
                },
            ));
            let host_dyn: Arc<dyn hermes_runtime::subagent::SubagentHost> = host.clone();
            let mut interactive_subagents = None;
            if interactive_chat {
                let runner = Arc::new(hermes_runtime::subagent::HostBackgroundRunner::new(
                    Arc::clone(&host_dyn),
                ));
                let auto_resume_policy =
                    hermes_config::delegation::DelegationConfig::parse_for_profile(
                        &root,
                        &profiles::read_config(&root).unwrap_or_default(),
                    )
                    .unwrap_or_default();
                let registry = Arc::new(
                    hermes_runtime::subagent::BackgroundSubagentRegistry::new(
                        runner,
                        Arc::new(hermes_runtime::clock::SystemClock),
                        root.clone(),
                    )
                    .with_journal(Arc::new(hermes_sqlite::SqliteSubagentJournal::new(
                        root.clone(),
                    )))
                    .with_auto_resume_policy(
                        hermes_runtime::subagent::AutoResumePolicy {
                            enabled: auto_resume_policy.auto_resume,
                            deadline_seconds: auto_resume_policy.auto_resume_deadline_minutes
                                * 60.0,
                            ..hermes_runtime::subagent::AutoResumePolicy::default()
                        },
                    ),
                );
                tools = tools.with_subagent_registry(Arc::clone(&registry));
                interactive_subagents = Some(registry);
            }
            let mut tools = tools.with_delegation_host(host_dyn);
            let prompt_identity = if fixture.is_some() {
                PromptIdentity::new(None, None, "cli")
            } else {
                let explicit_config = ModelConfig::default();
                let config = if model.is_some() && base_url.is_some() {
                    &explicit_config
                } else {
                    &profile_config
                };
                let custom = providers::main_route_for_profile(
                    Some(&root),
                    config,
                    base_url.as_deref(),
                    api_mode.map(ApiMode::from),
                );
                let identity_model = model
                    .clone()
                    .or_else(|| config.model.clone())
                    .or_else(|| custom.as_ref().and_then(|route| route.model.clone()));
                let identity_provider = custom
                    .as_ref()
                    .map(|route| route.provider.clone())
                    .or_else(|| {
                        config
                            .provider
                            .clone()
                            .filter(|name| !name.eq_ignore_ascii_case("auto"))
                    });
                PromptIdentity::new(identity_model, identity_provider, "cli")
            };
            let mut soul = profiles::read_soul(&root)?;
            if let Some(plugin_host) = &plugin_host {
                let session_info = serde_json::json!({
                    "session_id": id.as_str(),
                    "model": prompt_identity.model,
                    "provider": prompt_identity.provider,
                    "platform": prompt_identity.platform,
                });
                if let Some(sections) = plugin_host
                    .system_prompt_sections_text_with_session(session_info)
                    .await
                {
                    soul = Some(match soul {
                        Some(existing) if !existing.trim().is_empty() => {
                            format!("{existing}\n\n{sections}")
                        }
                        _ => sections,
                    });
                }
            }
            let static_system_prefix = tools.static_system_prefix(soul.as_deref());
            // A session keeps the system prompt it started with; a new one assembles it fresh.
            let system_prompt = session_prompt::resolve_with_identity(
                &root,
                &id,
                &mut tools,
                soul,
                &prompt_identity,
            )
            .await?;
            let max_model_calls = max_turns
                .map(|value| {
                    if value <= 0 {
                        usize::MAX
                    } else {
                        usize::try_from(value).unwrap_or(usize::MAX)
                    }
                })
                .or(profile_config.max_turns)
                .unwrap_or(32);
            let cache_ttl = profile_config.cache_ttl;
            let route_ttl_ceilings = profile_config.route_ttl_ceilings.clone();
            let mut provider_name: Option<String> = None;
            let mut review_main: Option<background_review::MainRoute> = None;
            let mut model = match fixture_model {
                Some(model) => ChatModel::Fixture(model),
                None => {
                    let explicit_config = ModelConfig::default();
                    let config = if model.is_some() && base_url.is_some() {
                        &explicit_config
                    } else {
                        &profile_config
                    };
                    let api_mode = api_mode.map(ApiMode::from);
                    let custom = providers::main_route_for_profile(
                        Some(&root),
                        config,
                        base_url.as_deref(),
                        api_mode,
                    )
                    .map(|route| route.with_session_id(Some(id.as_str())));
                    let base_url = base_url
                        .or_else(|| custom.as_ref().map(|route| route.base_url.clone()))
                        .or(config.base_url.clone())
                        .context("set --base-url or model.base_url in the selected profile")?;
                    let model = model
                        .or(config.model.clone())
                        .or_else(|| custom.as_ref().and_then(|route| route.model.clone()))
                        .context("set --model or model.default in the selected profile")?;
                    let api_mode = match &custom {
                        Some(route) => route.mode,
                        None => ApiMode::resolve_for(
                            provider_name.as_deref(),
                            api_mode,
                            config.api_mode.as_deref(),
                            &base_url,
                            Some(&model),
                        )?,
                    };
                    provider_name =
                        custom
                            .as_ref()
                            .map(|route| route.provider.clone())
                            .or_else(|| {
                                config
                                    .provider
                                    .clone()
                                    .filter(|name| !name.eq_ignore_ascii_case("auto"))
                            });
                    let custom_providers = config.custom_providers.clone();
                    let definitions = tools.definitions()?;
                    let compression = &config.compression;
                    let main_model_name = model.clone();
                    let built = providers::build(providers::Build {
                        base_url: &base_url,
                        model,
                        mode: api_mode,
                        stream,
                        definitions,
                        session_system_prompt: system_prompt.clone(),
                        system_prompt,
                        static_system_prefix: static_system_prefix.clone(),
                        provider: provider_name.as_deref(),
                        session_source: Some(if interactive_chat { "cli" } else { "oneshot" }),
                        custom_providers: Some(&custom_providers),
                        cache_ttl,
                        route_ttl_ceilings: &route_ttl_ceilings,
                        reasoning: profile_config.reasoning_for_model(&main_model_name),
                    })?
                    .with_native_options(&config.native)
                    .with_default_headers(&config.default_headers)?
                    .with_session_scope(Some(id.as_str()))
                    .with_profile_rejected_thinking(&root);
                    let built = match &custom {
                        Some(route) => providers::finish(built, route)?,
                        None => built,
                    };
                    let pool_key = hermes_providers::pool::route_pool_key(
                        config.provider.as_deref(),
                        custom.as_ref(),
                    );
                    let built = built
                        .with_pool(hermes_providers::pool::lease(&root, pool_key.as_deref()))?;
                    review_main = Some(background_review::MainRoute {
                        base_url: base_url.clone(),
                        model: main_model_name.clone(),
                        mode: api_mode,
                        provider: provider_name.clone(),
                        cache_ttl,
                        route_ttl_ceilings: route_ttl_ceilings.clone(),
                        reasoning: profile_config.reasoning_for_model(&main_model_name),
                        custom: custom.map(std::sync::Arc::new),
                        default_headers: config.default_headers.clone(),
                        session_scope: Some(id.as_str().to_owned()),
                        native: config.native.clone(),
                    });
                    let built = auxiliary::apply_for_native_with_headers(
                        &root,
                        Some(id.as_str()),
                        built,
                        &main_model_name,
                        compression,
                        &custom_providers,
                        &config.native,
                        &config.default_headers,
                    );
                    built.with_native_compaction(
                        compression.codex_responses_native.unwrap_or(false),
                        compression.codex_responses_compact_threshold,
                        compaction.as_ref().map(|policy| policy.threshold_tokens()),
                        compression.checkpoint_required.unwrap_or(false),
                    )
                }
            };
            let mut session = SqliteSession::open(root.clone(), id, is_resume)
                .await
                .map_err(anyhow::Error::from_boxed)
                .context("open session")?;
            let session_id = session.id().to_string();
            if let Some(manager) = hermes_tools::checkpoints::CheckpointManager::from_profile_config(
                &root,
                &profiles::read_config(&root)?,
                Some(&session_id),
            ) {
                tools = tools.with_checkpoint_manager(manager);
            }
            if !interactive_chat {
                // Bind the session owner/key before the turn so terminal evidence and file-tool
                // entries share the session id the native loop reports to verify-on-stop.
                tools.scope_process_registry(session.id());
            }
            let clock_store = std::sync::Arc::new(
                hermes_providers::prompt_cache_lifecycle::MemoryClockStore::new(),
            );
            if let Ok(Some(stored)) = session.prompt_cache_clock().await {
                hermes_providers::prompt_cache_lifecycle::ClockStore::save(
                    &*clock_store,
                    &session_id,
                    &stored,
                );
            }
            let cache_generation = session.prompt_cache_generation().await.ok();
            let mut warm_config = hermes_providers::prompt_cache_lifecycle::host_warm_config(
                cache_route.1.as_deref(),
                &cache_route.2,
                &cache_route.0,
                cache_route.3.wire_name(),
                &session_id,
                Some(if interactive_chat { "cli" } else { "oneshot" }),
                cache_generation,
                Some(root.join("cache").join("prompt_cache_routes.json")),
            );
            warm_config.use_prompt_caching = cache_ttl != hermes_config::model::CacheTtl::Disabled;
            warm_config.cache_disabled = cache_ttl == hermes_config::model::CacheTtl::Disabled;
            let replay = host_api_key
                .as_deref()
                .filter(|key| !key.trim().is_empty())
                .map(|key| {
                    std::sync::Arc::new(
                        hermes_providers::prompt_cache_lifecycle::HttpWarmReplay::new(
                            hermes_providers::prompt_cache_lifecycle::ReplayTarget::new(
                                cache_route.3.wire_name(),
                                &cache_route.2,
                                cache_route.1.as_deref().unwrap_or(""),
                                &cache_route.0,
                            )
                            .with_api_key(key),
                            std::sync::Arc::new(
                                hermes_providers::prompt_cache_lifecycle::ReqwestReplayHttp,
                            ),
                        ),
                    )
                        as std::sync::Arc<
                            dyn hermes_providers::prompt_cache_lifecycle::host::WarmReplay,
                        >
                });
            let prompt_cache = hermes_providers::prompt_cache_lifecycle::PromptCacheHost::new(
                warm_config,
                clock_store,
                std::sync::Arc::new(hermes_providers::prompt_cache_lifecycle::ThreadScheduler),
                replay,
            );
            model.set_request_trace(Some(prompt_cache.request_trace()));
            if interactive_chat {
                let reviewer = review_main.map(|main| {
                    background_review::Reviewer::new(
                        background_review::ReviewSetup {
                            root: root.clone(),
                            custom_providers: profile_config.custom_providers.clone(),
                            memory_available: tools.has_tool("memory"),
                            skills_available: tools.has_tool(skill_manage::TOOL),
                            files: tools.read_only_file_tools(),
                            memory_manager: memory_manager.clone(),
                        },
                        main,
                    )
                    .with_platform("cli")
                });
                interactive::run(interactive::Setup {
                    root,
                    session,
                    model,
                    tools,
                    max_model_calls,
                    compaction,
                    json,
                    provider: provider_name,
                    stream,
                    reviewer,
                    plugin_host: plugin_host.clone(),
                    prompt_cache: Some(prompt_cache),
                    memory_manager: memory_manager.clone(),
                    subagents: interactive_subagents,
                    mcp_context: Some(Arc::clone(&mcp_context)),
                    mcp_selection: Some(mcp_selection.clone()),
                })
                .await?;
            } else {
                let input = query.map_or(TurnInput::Retry, TurnInput::New);
                let show_reasoning = profile_config.display.show_for_platform(Some("cli"));
                tools.begin_turn();
                let result = {
                    let mut tracked =
                        hermes_providers::prompt_cache_lifecycle::PromptCacheTrackingSession::new(
                            &mut session,
                            Some(&prompt_cache),
                        );
                    run_one_turn(
                        &root,
                        &mut tracked,
                        &mut model,
                        &tools,
                        input,
                        max_model_calls,
                        Duration::from_secs(60),
                        compaction,
                        json,
                        show_reasoning,
                    )
                    .await
                };
                if let Some(event) = prompt_cache.clock_event() {
                    let raw =
                        hermes_providers::prompt_cache_lifecycle::clock::event_to_json(&event);
                    let _ = session.set_prompt_cache_clock(Some(&raw)).await;
                }
                if let Some(manager) = &memory_manager {
                    if let Ok(messages) = session.load().await {
                        let rows: Vec<serde_json::Value> = messages
                            .iter()
                            .filter_map(|message| serde_json::to_value(message).ok())
                            .collect();
                        hermes_tools::memory_provider::with_manager(manager, |manager| {
                            manager.on_session_end(&rows);
                        });
                    }
                    hermes_tools::memory_provider::with_manager(manager, |manager| {
                        manager.shutdown_all();
                    });
                }
                // One-shot exit linger: wait (bounded by terminal.oneshot_completion_wait_seconds)
                // for notify-on-complete background processes before teardown drops the registry.
                let _ = tools.wait_for_pending_completions().await;
                result?;
            }
            if let Some(host) = &plugin_host {
                host.shutdown().await;
            }
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                hermes_gateway::webhook::flush_process_queue(),
            )
            .await;
        }
        Action::Compaction {
            action:
                CompactionAction::Plan {
                    messages,
                    context_length,
                    threshold,
                    threshold_tokens,
                    max_tokens,
                    protect_first_n,
                    protect_last_n,
                    today,
                    wire_api,
                    wire_model,
                    tail_mode,
                    target_ratio,
                    min_tail_user_messages,
                },
        } => compaction::plan(compaction::PlanArgs {
            messages,
            context_length,
            threshold,
            threshold_tokens,
            max_tokens,
            protect_first_n,
            protect_last_n,
            today,
            wire_api,
            wire_model,
            tail_mode,
            target_ratio,
            min_tail_user_messages,
        })?,
        Action::Transcript { session } => {
            let root = profiles.select(cli.profile.as_deref())?;
            let session = SqliteSession::open(root, session, true)
                .await
                .map_err(anyhow::Error::from_boxed)
                .context("open session")?;
            let messages = session.load().await.map_err(anyhow::Error::from_boxed)?;
            let mut stdout = io::stdout().lock();
            serde_json::to_writer(&mut stdout, &messages)?;
            writeln!(stdout)?;
        }
        Action::ImportSession { source, session } => {
            let root = profiles.select(cli.profile.as_deref())?;
            let source_id = session.clone();
            let count = tokio::task::spawn_blocking(move || {
                import_python_session(&source, &root, &source_id)
            })
            .await?
            .map_err(anyhow::Error::from_boxed)
            .context("import Python session")?;
            let mut stdout = io::stdout().lock();
            serde_json::to_writer(
                &mut stdout,
                &serde_json::json!({
                    "success": true,
                    "session_id": session,
                    "messages_imported": count,
                }),
            )?;
            writeln!(stdout)?;
        }
        Action::ImportSessions { source, sessions } => {
            let root = profiles.select(cli.profile.as_deref())?;
            let imported = tokio::task::spawn_blocking(move || {
                import_python_sessions(&source, &root, &sessions)
            })
            .await?
            .map_err(anyhow::Error::from_boxed)
            .context("import Python sessions atomically")?;
            let mut stdout = io::stdout().lock();
            serde_json::to_writer(
                &mut stdout,
                &serde_json::json!({
                    "success": true,
                    "sessions_imported": imported.into_iter().map(|(id, count)| {
                        serde_json::json!({"session_id": id, "messages_imported": count})
                    }).collect::<Vec<_>>(),
                }),
            )?;
            writeln!(stdout)?;
        }
        Action::Sessions { action } => {
            sessions_cmd::run(
                &profiles,
                cli.profile.as_deref(),
                action.map(|action| *action),
            )
            .await?;
        }
        Action::Approvals { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            let open_grants = async {
                SqliteApprovalGrants::open(root.clone())
                    .await
                    .map_err(anyhow::Error::from_boxed)
                    .context("open profile approval store")
            };
            match action {
                ApprovalAction::Suggest {
                    apply,
                    json,
                    days,
                    min_count,
                    limit,
                    db,
                } => {
                    let code =
                        approvals_suggest::run(&root, db, apply, json, days, min_count, limit)?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
                ApprovalAction::Test {
                    env_type,
                    json,
                    command,
                } => {
                    let mut words = command.as_slice();
                    if words.first().is_some_and(|word| word == "--") {
                        words = &words[1..];
                    }
                    if words.is_empty() {
                        println!(
                            "usage: hermes approvals test [--env-type TYPE] [--json] -- <command...>"
                        );
                        std::process::exit(1);
                    }
                    let command = words.join(" ");
                    match approvals_cmd::test(&root, &command, &env_type, json)? {
                        approvals_cmd::Verdict::Allow => {}
                        approvals_cmd::Verdict::Ask => std::process::exit(2),
                        approvals_cmd::Verdict::Deny => std::process::exit(3),
                    }
                }
                ApprovalAction::Policy => {
                    let source = profiles::read_config(&root)?;
                    let policy = ApprovalPolicy::parse(&source)?;
                    let mut stdout = io::stdout().lock();
                    serde_json::to_writer(&mut stdout, &policy)?;
                    writeln!(stdout)?;
                }
                ApprovalAction::List => {
                    let grants = open_grants
                        .await?
                        .list()
                        .await
                        .map_err(anyhow::Error::from_boxed)?;
                    let mut stdout = io::stdout().lock();
                    for (tool, rule) in grants {
                        writeln!(stdout, "{}\t{}", tool.escape_debug(), rule.escape_debug())?;
                    }
                }
                ApprovalAction::ImportAllowlist { source } => {
                    let text = std::fs::read_to_string(&source)
                        .with_context(|| format!("read {}", source.display()))?;
                    let entries = hermes_config::approval::parse_command_allowlist(&text)
                        .with_context(|| format!("invalid {}", source.display()))?;
                    let total = entries.len();
                    let added = open_grants
                        .await?
                        .import(
                            entries
                                .into_iter()
                                .map(|entry| ("command_allowlist".to_owned(), entry))
                                .collect(),
                        )
                        .await
                        .map_err(anyhow::Error::from_boxed)?;
                    let mut stdout = io::stdout().lock();
                    serde_json::to_writer(
                        &mut stdout,
                        &serde_json::json!({"success": true, "entries": total, "imported": added}),
                    )?;
                    writeln!(stdout)?;
                }
                ApprovalAction::Revoke { tool, rule } => {
                    open_grants
                        .await?
                        .revoke(&tool, &rule)
                        .await
                        .map_err(anyhow::Error::from_boxed)?;
                }
            }
        }
        Action::Profile { action } => {
            if let Some(explicit) = cli.profile.as_deref() {
                profiles.select(Some(explicit))?;
            }
            match action {
                ProfileAction::Create {
                    name,
                    clone,
                    clone_all,
                    clone_from,
                    clone_channels,
                    sync_imports,
                    model,
                    provider,
                    mcp_servers,
                    keep_skills,
                    no_alias,
                    no_skills,
                    description,
                    isolated_auth,
                    no_credentials,
                } => profile_cmd::create(
                    &profiles,
                    cli.profile.as_deref(),
                    profile_cmd::CreateArgs {
                        name,
                        clone,
                        clone_all,
                        clone_from,
                        clone_channels,
                        sync_imports,
                        model,
                        provider,
                        mcp_servers,
                        keep_skills,
                        no_alias,
                        no_skills,
                        description,
                        isolated_auth,
                        no_credentials,
                    },
                ),
                ProfileAction::Use { name } => profile_cmd::use_profile(&profiles, &name),
                ProfileAction::List => {
                    profile_cmd::guard(profile_cmd::list(&profiles, cli.profile.as_deref()))
                }
                ProfileAction::Show { name } => profile_cmd::show(&profiles, &name),
                ProfileAction::Delete { profile_name, yes } => {
                    profile_cmd::delete(&profiles, &profile_name, yes)
                }
                ProfileAction::Describe {
                    profile_name,
                    text,
                    auto,
                    overwrite,
                    all_missing,
                } => profile_cmd::describe(
                    &profiles,
                    profile_cmd::DescribeArgs {
                        name: profile_name,
                        text,
                        auto,
                        overwrite,
                        all: all_missing,
                    },
                ),
                ProfileAction::Alias {
                    profile_name,
                    remove,
                    alias_name,
                } => profile_cmd::alias(&profiles, &profile_name, alias_name.as_deref(), remove),
                ProfileAction::Rename { old_name, new_name } => {
                    profile_cmd::rename(&profiles, &old_name, &new_name)
                }
                ProfileAction::MigrateIdentity { old_name, new_name } => {
                    profile_cmd::migrate_identity(&profiles, &old_name, &new_name)
                }
                ProfileAction::Info { profile_name } => {
                    profile_cmd::guard(profile_info::info(profiles.state_root(), &profile_name))
                }
                ProfileAction::Export {
                    profile_name,
                    output,
                } => profile_cmd::export(&profiles, &profile_name, output),
                ProfileAction::Import { archive, name } => {
                    profile_cmd::import(&profiles, &archive, name.as_deref())
                }
                ProfileAction::Soul {
                    profile_name,
                    text,
                    file,
                    agents,
                } => profile_cmd::soul(
                    &profiles,
                    profile_cmd::SoulArgs {
                        name: profile_name,
                        text,
                        file,
                        agents,
                    },
                ),
                ProfileAction::Repair { profile_name } => {
                    profile_cmd::repair(&profiles, profile_name.as_deref())
                }
            }
        }
        Action::Gateway { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            match action {
                Some(GatewayAction::Status { deep, full }) => {
                    gateway_status::status(&root, deep, full).await?
                }
                Some(GatewayAction::Start) => {
                    let code = gateway_status::start(
                        profiles.state_root(),
                        &root,
                        gateway::selected_profile_name(&root).as_deref(),
                    )?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
                Some(GatewayAction::Restart) => {
                    let code = gateway_status::restart(
                        profiles.state_root(),
                        &root,
                        gateway::selected_profile_name(&root).as_deref(),
                    )?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
                Some(GatewayAction::Stop) => {
                    let code = gateway_status::stop(&root).await?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
                Some(GatewayAction::Install {
                    force,
                    system,
                    dry_run,
                    no_start_now,
                    no_start_on_login,
                    if_missing,
                    force_unit_path,
                    backend,
                    run_as_user,
                    json,
                }) => {
                    let backend = backend
                        .as_deref()
                        .and_then(gateway_service::paths::ServiceBackend::parse);
                    let profile_name = gateway::selected_profile_name(&root);
                    let code = gateway_service::cli::run_install(
                        &root,
                        profiles.state_root(),
                        profile_name.as_deref(),
                        &gateway_service::cli::InstallCommand {
                            force,
                            system,
                            dry_run,
                            no_start_now,
                            no_start_on_login,
                            if_missing,
                            force_unit_path,
                            backend,
                            run_as_user,
                            json,
                        },
                        &gateway_service::cli::real_runner(),
                    )?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
                Some(GatewayAction::MigrateLegacy { dry_run, yes, json }) => {
                    let profile_name = gateway::selected_profile_name(&root);
                    let code = gateway_service::cli::run_migrate_legacy(
                        &root,
                        profiles.state_root(),
                        profile_name.as_deref(),
                        &gateway_service::cli::MigrateLegacyCommand { dry_run, yes, json },
                        &gateway_service::cli::real_runner(),
                    )?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
                Some(GatewayAction::Uninstall {
                    system,
                    dry_run,
                    backend,
                    json,
                }) => {
                    let backend = backend
                        .as_deref()
                        .and_then(gateway_service::paths::ServiceBackend::parse);
                    let profile_name = gateway::selected_profile_name(&root);
                    let code = gateway_service::cli::run_uninstall(
                        &root,
                        profiles.state_root(),
                        profile_name.as_deref(),
                        &gateway_service::cli::UninstallCommand {
                            system,
                            dry_run,
                            backend,
                            json,
                        },
                        &gateway_service::cli::real_runner(),
                    )?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
                Some(GatewayAction::Setup {
                    install,
                    decline,
                    start,
                    dry_run,
                    force,
                    no_start_now,
                    system,
                    backend,
                    run_as_user,
                    json,
                }) => {
                    let backend = backend
                        .as_deref()
                        .and_then(gateway_service::paths::ServiceBackend::parse);
                    let profile_name = gateway::selected_profile_name(&root);
                    let code = gateway_service::cli::run_setup(
                        &root,
                        profiles.state_root(),
                        profile_name.as_deref(),
                        &gateway_service::cli::SetupCommand {
                            install,
                            decline,
                            start,
                            dry_run,
                            force,
                            no_start_now,
                            system,
                            backend,
                            run_as_user,
                            json,
                        },
                        &gateway_service::cli::real_runner(),
                    )?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
                Some(GatewayAction::Run { .. }) | None => {
                    if let Some(elsewhere) =
                        hermes_config::profiles_run_elsewhere::run_elsewhere_for_home(&root)
                    {
                        // Upstream `gateway.run_bootstrap._refuse_profile_run_elsewhere`: fatal
                        // config exit before reading config or touching the pid file.
                        eprintln!("{}", elsewhere.message());
                        std::process::exit(78);
                    }
                    if matches!(action, Some(GatewayAction::Run { replace: true })) {
                        let _ = gateway_status::stop(&root).await?;
                    }
                    let profile_name = gateway::selected_profile_name(&root);
                    let config_source = profiles::read_config(&root).unwrap_or_default();
                    let posture_config =
                        hermes_config::document::merged_config_for_profile(&root, &config_source)
                            .unwrap_or_else(|_| serde_json::json!({}));
                    let log_root = root.clone();
                    hermes_config::security_posture::log_startup_security_warnings(
                        &root,
                        &posture_config,
                        false,
                        &mut |line| {
                            let _ = hermes_gateway::logging::append(
                                &log_root,
                                "gateway.log",
                                "WARNING",
                                "hermes.security_audit",
                                "",
                                line,
                            );
                        },
                    );
                    let ticker_shutdown = tokio_util::sync::CancellationToken::new();
                    let state_root = profiles.state_root().to_path_buf();
                    let launch_name = profile_name.clone().unwrap_or_else(|| "default".to_owned());
                    let launch_root = root.clone();
                    let homes_state = state_root.clone();
                    let homes: hermes_gateway::cron_ticker::ProfileHomes = Arc::new(move || {
                        cron_scheduler::enumerate_profile_homes(
                            &homes_state,
                            &launch_name,
                            &launch_root,
                        )
                    });
                    let tickers: Arc<
                        Mutex<HashMap<PathBuf, Arc<dyn hermes_gateway::cron_ticker::CronTick>>>,
                    > = Arc::new(Mutex::new(HashMap::new()));
                    let tick_for: hermes_gateway::cron_ticker::ProfileTickFactory =
                        Arc::new(move |_name, profile| {
                            let mut cache = tickers
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            cache
                                .entry(profile.to_path_buf())
                                .or_insert_with(|| {
                                    Arc::new(cron_scheduler::GatewayTicker::for_profile(
                                        profile.to_path_buf(),
                                    ))
                                })
                                .clone()
                        });
                    let gate: hermes_gateway::cron_ticker::ProfileGate =
                        Arc::new(|name, profile| {
                            hermes_gateway::cron_ticker::profile_gate_allows_served(name, profile)
                        });
                    let hooks = hermes_gateway::cron_ticker::TickerHooks {
                        drain_spawner: Some(Arc::new(|home: &std::path::Path| {
                            crate::cron_worker::spawn_detached_drain(home)
                        })),
                        stale_code_gate: Some(Arc::new(|name: &str, home: &std::path::Path| {
                            hermes_gateway::cron_ticker::stale_code_yield_for_profile(name, home)
                        })),
                        housekeeping: Some(Arc::new(|name: &str, home: &std::path::Path| {
                            hermes_gateway::cron_ticker::checkpoint_housekeeping(name, home)
                        })),
                    };
                    let ticker = hermes_gateway::cron_ticker::spawn_profiles_with_hooks(
                        state_root,
                        homes,
                        cron_scheduler::resolve_gateway_ticker_interval(&root, &config_source),
                        ticker_shutdown.clone(),
                        tick_for,
                        gate,
                        hooks,
                    );
                    // Gateway boot plugin update-check cadence (clock-gated; a failed or
                    // in-flight check never blocks startup or applies anything by default).
                    let cadence_root = root.clone();
                    let cadence = tokio::task::spawn_blocking(move || {
                        let _ = crate::plugin_cadence::maybe_run_gateway_check(&cadence_root);
                    });
                    // Project the CLI command registry into the Telegram menu / inline catalog
                    // before adapters connect (upstream `commands_platforms`).
                    hermes_gateway::telegram::set_process_command_catalog(
                        slash_registry::telegram_command_catalog(),
                    );
                    let result = hermes_gateway::serve::run(profile_name.as_deref(), root).await;
                    ticker_shutdown.cancel();
                    ticker.abort();
                    let _ = cadence.await;
                    result?;
                }
            }
        }
        Action::Kanban { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            if let Some(reply) = hermes_config::estop::paused_reply(&root) {
                println!("{reply}");
                return Ok(());
            }
            match *action {
                KanbanAction::Tick {
                    enable_dispatcher_tick: _,
                    board,
                    dry_run,
                    now,
                    max_spawn,
                    max_in_progress_per_profile,
                    failure_limit,
                    claim_ttl_seconds,
                    stale_timeout_seconds,
                    default_assignee,
                    no_review_dispatch,
                    worker_program,
                    json,
                } => {
                    let options = kanban_cmd::TickOptions {
                        board,
                        dry_run,
                        max_spawn,
                        max_in_progress_per_profile,
                        failure_limit,
                        claim_ttl_seconds,
                        stale_timeout_seconds,
                        default_assignee,
                        review_dispatch: !no_review_dispatch,
                        worker_program,
                        now,
                    };
                    let report = kanban_cmd::run_tick(&root, &options).await?;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else {
                        kanban_cmd::print_report(&report);
                    }
                }
                KanbanAction::Daemon {
                    enable_dispatcher_daemon: _,
                    board,
                    dry_run,
                    now,
                    interval_seconds,
                    max_iterations,
                    max_spawn,
                    max_in_progress_per_profile,
                    failure_limit,
                    claim_ttl_seconds,
                    stale_timeout_seconds,
                    default_assignee,
                    no_review_dispatch,
                    worker_program,
                    json,
                } => {
                    let options = kanban_cmd::TickOptions {
                        board,
                        dry_run,
                        max_spawn,
                        max_in_progress_per_profile,
                        failure_limit,
                        claim_ttl_seconds,
                        stale_timeout_seconds,
                        default_assignee,
                        review_dispatch: !no_review_dispatch,
                        worker_program,
                        now,
                    };
                    let reports =
                        kanban_cmd::run_daemon(&root, &options, interval_seconds, max_iterations)
                            .await?;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&reports)?);
                    } else {
                        for report in &reports {
                            kanban_cmd::print_report(report);
                        }
                    }
                }
            }
        }
        Action::Doctor { fix, live, ack } => {
            let root = profiles.select(cli.profile.as_deref())?;
            if !doctor_cmd::run(&root, fix, live, ack.as_deref()).await? {
                std::process::exit(1);
            }
        }
        Action::Debug { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            debug_cmd::sweep_on_entry(&root).await;
            match action {
                None => println!("{}", debug_cmd::USAGE),
                Some(DebugAction::Share {
                    lines,
                    expire,
                    local,
                    yes,
                    nous,
                    no_redact,
                }) => {
                    debug_cmd::share(
                        &root,
                        debug_cmd::ShareOptions {
                            lines,
                            expire,
                            local,
                            yes,
                            nous,
                            redact: !no_redact,
                        },
                    )
                    .await?
                }
                Some(DebugAction::Delete { urls }) => debug_cmd::delete(&urls).await?,
            }
        }
        Action::Monitoring { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            match action {
                MonitoringAction::Status => monitoring_cmd::status(&root)?,
            }
        }
        Action::PromptSize { platform, json } => {
            let root = profiles.select(cli.profile.as_deref())?;
            prompt_size::run(&root, &platform, json)?;
        }
        Action::Login { .. } => auth_cmd::login(),
        Action::Logout { provider } => {
            let root = profiles.select(cli.profile.as_deref())?;
            auth_cmd::logout(&root, profiles.state_root(), provider.as_deref(), false)?;
        }
        Action::Auth { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            auth_cmd::run(&root, profiles.state_root(), action).await?;
        }
        Action::Pairing { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            let profile_name = gateway::selected_profile_name(&root);
            pairing_cmd::run(&root, profile_name.as_deref(), action)?;
        }
        Action::Pause { reason } => {
            let root = profiles.select(cli.profile.as_deref())?;
            let already = hermes_config::estop::is_engaged(&root);
            let path = hermes_config::estop::engage(&root, reason.as_deref());
            let state = hermes_config::estop::state(&root);
            let detail = state
                .as_ref()
                .and_then(|state| state.reason.as_deref())
                .map(|reason| format!(" \u{2014} reason: {reason}"))
                .unwrap_or_default();
            println!(
                "\u{23f8}\u{fe0f}  {}{detail}",
                if already {
                    "Still paused"
                } else {
                    "Hermes paused"
                }
            );
            println!("    sentinel: {}", path.display());
            println!(
                "    Cron dispatch, kanban dispatch, and new gateway turns (messaging and interactive\n    CLI, TUI and Desktop turns alike) are on hold. In-flight work keeps running.\n    Run `hermes resume` to lift the pause."
            );
        }
        Action::Resume => {
            let root = profiles.select(cli.profile.as_deref())?;
            if hermes_config::estop::disengage(&root) {
                println!(
                    "\u{25b6}\u{fe0f}  Hermes resumed \u{2014} dispatch picks up on the next tick."
                );
            } else {
                println!(
                    "Hermes is not paused (no sentinel at {}).",
                    root.join("ESTOP").display()
                );
            }
        }
        Action::Cron { action } => match *action {
            CronAction::DrainWorker { root, limit, now } => {
                let now = match now {
                    Some(value) => Some(
                        chrono::DateTime::parse_from_rfc3339(&value)
                            .context("--now must be RFC 3339 with an offset")?
                            .with_timezone(&chrono::Utc),
                    ),
                    None => None,
                };
                for line in cron_worker::run_drain_worker(root, limit, now).await? {
                    println!("{line}");
                }
            }
            CronAction::Run {
                job,
                fixture,
                confirm_python_scheduler_stopped: _,
            } => {
                let root = profiles.select(cli.profile.as_deref())?;
                if let Some(reply) = hermes_config::estop::paused_reply(&root) {
                    println!("{reply}");
                    return Ok(());
                }
                let report = cron_tick::run_manual(
                    root,
                    chrono::Utc::now(),
                    fixture,
                    cron_tick::DEFAULT_CLAIM_TTL_SECONDS,
                    &job,
                )
                .await?;
                for line in &report.lines {
                    println!("{line}");
                }
                if let Some(response) = &report.response {
                    println!("{response}");
                }
                if !report.success {
                    std::process::exit(1);
                }
            }
            CronAction::Tick {
                enable_scheduler_tick: _,
                confirm_python_scheduler_stopped: _,
                fixture,
                now,
                claim_ttl_seconds,
            } => {
                let root = profiles.select(cli.profile.as_deref())?;
                if let Some(reply) = hermes_config::estop::paused_reply(&root) {
                    println!("{reply}");
                    return Ok(());
                }
                let now = match now {
                    Some(value) => chrono::DateTime::parse_from_rfc3339(&value)
                        .context("--now must be RFC 3339 with an offset")?
                        .with_timezone(&chrono::Utc),
                    None => chrono::Utc::now(),
                };
                for line in cron_tick::tick(root, now, fixture, claim_ttl_seconds).await? {
                    println!("{line}");
                }
            }
            CronAction::Daemon {
                enable_scheduler_daemon: _,
                confirm_python_scheduler_stopped: _,
                fixture,
                now,
                interval_seconds,
                max_iterations,
                claim_ttl_seconds,
                script_timeout_seconds,
                max_jobs_per_tick,
                max_parallel_jobs,
            } => {
                let root = profiles.select(cli.profile.as_deref())?;
                let fake_now = match now {
                    Some(value) => Some(
                        chrono::DateTime::parse_from_rfc3339(&value)
                            .context("--now must be RFC 3339 with an offset")?
                            .with_timezone(&chrono::Utc),
                    ),
                    None => None,
                };
                let config_source = profiles::read_config(&root).unwrap_or_default();
                let script_timeout = cron_scheduler::resolve_script_timeout_seconds_at(
                    &root,
                    &config_source,
                    script_timeout_seconds,
                    fake_now.unwrap_or_else(chrono::Utc::now),
                );
                let mut config = cron_scheduler::SchedulerConfig::new(root.clone())
                    .with_fixture(fixture)
                    .with_claim_ttl_seconds(claim_ttl_seconds)
                    .with_script_timeout(Duration::from_secs(script_timeout))
                    .with_max_jobs_per_tick(max_jobs_per_tick)
                    .with_max_parallel(max_parallel_jobs);
                match hermes_gateway::serve::configured_messenger(&root) {
                    Ok(messenger) if !messenger.platform_ids().is_empty() => {
                        config = config.with_messenger(messenger);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        eprintln!(
                            "warning: could not load gateway platform adapters for cron delivery: {error:#}"
                        );
                    }
                }
                let options = cron_scheduler::DaemonOptions {
                    interval: Duration::from_secs(interval_seconds),
                    max_iterations,
                    fake_now,
                };
                cron_scheduler::run_daemon(config, options).await?;
            }
            CronAction::Outcome { job, occurrence } => {
                let root = profiles.select(cli.profile.as_deref())?;
                cron_run::status(root, &job, occurrence.as_deref()).await?;
            }
            CronAction::Claim { job } => {
                let root = profiles.select(cli.profile.as_deref())?;
                cron_run::claim(root, &job).await?;
            }
            CronAction::Resolve {
                job,
                token,
                outcome,
                confirm_stopped: _,
            } => {
                let root = profiles.select(cli.profile.as_deref())?;
                cron_run::resolve(root, &job, &token, outcome).await?;
            }
            CronAction::Pause { job } => {
                let root = profiles.select(cli.profile.as_deref())?;
                cron_edit::pause(&root, &job)?;
            }
            CronAction::Resume { job, at, run_now } => {
                let root = profiles.select(cli.profile.as_deref())?;
                cron_edit::resume(&root, &job, at.as_deref(), run_now)?;
            }
            CronAction::Create {
                schedule,
                prompt,
                name,
                deliver,
                failure_deliver,
                repeat,
                catch_up,
                wrap_response,
                no_wrap_response,
                skills,
                script,
                no_agent,
                monitor_script,
                monitor_url,
                workdir,
                model,
                pin,
                provider,
                reasoning_effort,
                interpreter,
                timezone,
                grace_minutes,
                continuity,
                paused,
                paused_reason,
            } => {
                let root = profiles.select(cli.profile.as_deref())?;
                cron_edit::create(
                    &root,
                    cron_edit::CreateRequest {
                        schedule,
                        prompt,
                        name,
                        deliver,
                        repeat,
                        paused,
                        paused_reason,
                        timezone,
                        grace_minutes,
                        catch_up,
                        wrap_response: if wrap_response {
                            Some(true)
                        } else if no_wrap_response {
                            Some(false)
                        } else {
                            None
                        },
                        model,
                        provider,
                        pinned: pin,
                        skills,
                        script,
                        no_agent,
                        monitor_script,
                        monitor_url,
                        workdir,
                        interpreter,
                        continuity,
                        failure_deliver,
                        reasoning_effort,
                    },
                )?;
            }
            CronAction::Edit {
                job,
                schedule,
                prompt,
                name,
                deliver,
                failure_deliver,
                repeat,
                catch_up,
                wrap_response,
                no_wrap_response,
                inherit_wrap_response,
                skills,
                add_skills,
                remove_skills,
                clear_skills,
                script,
                no_agent,
                agent,
                continuity,
                no_continuity,
                monitor_script,
                monitor_url,
                workdir,
                model,
                pin,
                unpin,
                provider,
                reasoning_effort,
                interpreter,
                timezone,
                grace_minutes,
            } => {
                let root = profiles.select(cli.profile.as_deref())?;
                cron_edit::edit(
                    &root,
                    cron_edit::EditRequest {
                        job,
                        schedule,
                        prompt,
                        name,
                        deliver,
                        repeat,
                        timezone,
                        grace_minutes,
                        catch_up,
                        wrap_response: if wrap_response {
                            Some(Some(true))
                        } else if no_wrap_response {
                            Some(Some(false))
                        } else if inherit_wrap_response {
                            Some(None)
                        } else {
                            None
                        },
                        model,
                        provider,
                        pinned: if pin {
                            Some(true)
                        } else if unpin {
                            Some(false)
                        } else {
                            None
                        },
                        skills: if skills.is_empty() {
                            None
                        } else {
                            Some(skills)
                        },
                        add_skills,
                        remove_skills,
                        clear_skills,
                        script,
                        no_agent: if no_agent {
                            Some(true)
                        } else if agent {
                            Some(false)
                        } else {
                            None
                        },
                        monitor_script,
                        monitor_url,
                        workdir,
                        interpreter,
                        continuity: if continuity {
                            Some(true)
                        } else if no_continuity {
                            Some(false)
                        } else {
                            None
                        },
                        failure_deliver,
                        reasoning_effort,
                    },
                )?;
            }
            CronAction::Remove { job } => {
                let root = profiles.select(cli.profile.as_deref())?;
                cron_edit::remove(&root, &job)?;
            }
            CronAction::List { all, json } => {
                let root = profiles.select(cli.profile.as_deref())?;
                cron_list::list(&root, all, json)?;
            }
            CronAction::Notepad {
                job_id,
                notepad_action,
                key,
                value,
            } => {
                let root = profiles.select(cli.profile.as_deref())?;
                if !cron_notepad_cmd::run(
                    &root,
                    &job_id,
                    notepad_action,
                    key.as_deref(),
                    value.as_deref(),
                )? {
                    std::process::exit(1);
                }
            }
            CronAction::Incidents {
                incident_action,
                incident_id,
                state,
            } => {
                let root = profiles.select(cli.profile.as_deref())?;
                if !cron_incidents_cmd::run(
                    &root,
                    incident_action,
                    incident_id.as_deref(),
                    state.as_deref(),
                )? {
                    std::process::exit(1);
                }
            }
            CronAction::Cancel { job, reason } => {
                let root = profiles.select(cli.profile.as_deref())?;
                // Upstream resolves the job by ID or name first (tools/cronjob_tools.py
                // _resolve_job_or_error) and reports it by name. A job already removed from
                // the store can still have a claim to clear, so fall back to the literal ID.
                let resolved = cron_list::resolve_job(&root, &job)?;
                let id = resolved
                    .as_ref()
                    .and_then(|found| found.get("id"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(&job)
                    .to_owned();
                let label = format!(
                    "{} ({job})",
                    resolved
                        .as_ref()
                        .and_then(|found| found.get("name"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(&job)
                );
                let claims = hermes_sqlite::SqliteCronClaims::open(root)
                    .await
                    .map_err(anyhow::Error::from_boxed)
                    .context("open profile cron claims")?;
                // Token-fenced: only the claim observed inside the cancel transaction is
                // released, and a terminal `cancelled` outcome is recorded for it.
                match claims
                    .cancel(&id, reason.as_deref())
                    .await
                    .map_err(anyhow::Error::from_boxed)
                    .context("cancel the cron run")?
                {
                    Some(claim) => {
                        // Upstream prints the execution id and pid of the in-flight attempt
                        // (hermes_cli/cron.py:1013-1016). The port's execution id is the run's
                        // session id (`cron-<claim token>`); it records no pid, so upstream's
                        // own `None` spelling is used.
                        println!("Cancel requested for {label}");
                        println!("  Execution: cron-{} (pid None)", claim.token);
                        println!("  Cancel requested; the run stops at its next cancel check.");
                    }
                    None if resolved.is_none() => {
                        println!(
                            "Failed to cancel run: Job with ID or name '{job}' not found. Use cronjob(action='list') to inspect jobs."
                        );
                        std::process::exit(1);
                    }
                    None => println!("Nothing to cancel for {label}"),
                }
            }
            CronAction::Runs { job, limit } => {
                let root = profiles.select(cli.profile.as_deref())?;
                let records = tokio::task::spawn_blocking(move || {
                    hermes_sqlite::cron_run_history(&root, job.as_deref(), limit)
                })
                .await?
                .map_err(anyhow::Error::from_boxed)
                .context("read cron execution history")?;
                if records.is_empty() {
                    println!("No cron execution attempts recorded.");
                } else {
                    for record in records {
                        let claimed = record
                            .claimed_at
                            .and_then(|stamp| chrono::DateTime::from_timestamp(stamp, 0))
                            .map(|stamp| stamp.to_rfc3339())
                            .unwrap_or_else(|| "—".to_owned());
                        let reason = record
                            .reason
                            .as_deref()
                            .map(|reason| format!("  reason={reason}"))
                            .unwrap_or_default();
                        println!(
                            "{}  {:<9}  job={}  claimed_at={claimed}{reason}",
                            record.occurrence, record.status, record.job_id
                        );
                    }
                }
            }
            CronAction::CronStatus => {
                let root = profiles.select(cli.profile.as_deref())?;
                cron_status::status(&root)?;
            }
            CronAction::Doctor => {
                let root = profiles.select(cli.profile.as_deref())?;
                if cron_doctor::doctor(&root)? {
                    std::process::exit(1);
                }
            }
        },
        Action::Mcp { action } => {
            let Some(action) = action else {
                let root = profiles.select(cli.profile.as_deref())?;
                mcp_picker::run(&root)?;
                return Ok(());
            };
            match action {
                McpAction::Picker => {
                    let root = profiles.select(cli.profile.as_deref())?;
                    mcp_picker::run(&root)?;
                }
                McpAction::Add {
                    name,
                    url,
                    command,
                    args,
                    env,
                    auth,
                    connect_timeout,
                    transport,
                    preset,
                } => {
                    let root = profiles.select(cli.profile.as_deref())?;
                    mcp_cmd::add(
                        &root,
                        &name,
                        url.as_deref(),
                        command.as_deref(),
                        &args,
                        &env,
                        auth.as_deref(),
                        connect_timeout,
                        transport.as_deref(),
                        preset.as_deref(),
                    )
                    .await?;
                }
                McpAction::Remove { name } => {
                    let root = profiles.select(cli.profile.as_deref())?;
                    mcp_cmd::remove(&root, &name)?;
                }
                McpAction::List { json } => {
                    let root = profiles.select(cli.profile.as_deref())?;
                    mcp_list::list(&root, json)?;
                }
                McpAction::Test { name } => {
                    let root = profiles.select(cli.profile.as_deref())?;
                    let code = mcp_cmd::test(&root, &name)?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
                McpAction::Configure { name } => {
                    let root = profiles.select(cli.profile.as_deref())?;
                    mcp_cmd::configure(&root, &name)?;
                }
                McpAction::Login { name, flow } => {
                    let root = profiles.select(cli.profile.as_deref())?;
                    let code = mcp_cmd::login(&root, &name, flow.as_deref()).await?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
                McpAction::Reauth { name, all, flow } => {
                    let root = profiles.select(cli.profile.as_deref())?;
                    let code =
                        mcp_cmd::reauth(&root, name.as_deref(), all, flow.as_deref()).await?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
                McpAction::Logout { name, all } => {
                    let root = profiles.select(cli.profile.as_deref())?;
                    let code = mcp_cmd::logout(&root, name.as_deref(), all)?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
                McpAction::Presets { json } => {
                    mcp_cmd::presets(json)?;
                }
                McpAction::Catalog { json } => {
                    let root = profiles.select(cli.profile.as_deref())?;
                    mcp_cmd::catalog(&root, json)?;
                }
                McpAction::Install { identifier, env } => {
                    let root = profiles.select(cli.profile.as_deref())?;
                    let code = mcp_cmd::install(&root, &identifier, &env)?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
                McpAction::Cimd {
                    publish,
                    client_id,
                    output,
                    checkout,
                    json,
                } => {
                    let root = profiles.select(cli.profile.as_deref())?;
                    mcp_cmd::cimd(
                        &root,
                        json,
                        publish,
                        client_id.as_deref(),
                        output.as_deref(),
                        checkout.as_deref(),
                    )?;
                }
            }
        }
        Action::Webhook { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            let code = match action {
                WebhookAction::Subscribe {
                    name,
                    prompt,
                    events,
                    description,
                    skills,
                    deliver,
                    deliver_chat_id,
                    secret,
                    signature,
                    route_profile,
                    deliver_only,
                    mirror_to_session,
                    script,
                    cron_job,
                } => webhook_cmd::subscribe(
                    &root,
                    profiles.state_root(),
                    webhook_cmd::SubscribeArgs {
                        name,
                        prompt,
                        events,
                        description,
                        skills,
                        deliver,
                        deliver_chat_id,
                        secret,
                        signature,
                        route_profile,
                        deliver_only,
                        mirror_to_session,
                        script,
                        cron_job,
                    },
                )?,
                WebhookAction::List => webhook_cmd::list(&root)?,
                WebhookAction::Remove { name } => webhook_cmd::remove(&root, &name)?,
                WebhookAction::Test { name, payload } => {
                    webhook_cmd::test(&root, &name, &payload).await?
                }
            };
            if code != 0 {
                std::process::exit(code);
            }
        }
        Action::Hooks { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            let Some(action) = action else {
                println!("Usage: hermes hooks {{list|test|revoke|doctor}}");
                println!("Run 'hermes hooks --help' for details.");
                return Ok(());
            };
            match action {
                HooksAction::List => hooks_cmd::list(&root)?,
                HooksAction::Revoke { command } => hooks_cmd::revoke(&root, &command)?,
                HooksAction::Test {
                    event,
                    for_tool,
                    payload_file,
                } => {
                    hooks_cmd::test(&root, &event, for_tool.as_deref(), payload_file.as_deref())
                        .await?
                }
                HooksAction::Doctor => {
                    if !hooks_cmd::doctor(&root).await? {
                        std::process::exit(1);
                    }
                }
            }
        }
        Action::Skills { action } => match action {
            SkillsAction::List {
                source,
                enabled_only,
                json,
            } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_list::list(&root, &source, enabled_only, json)?;
            }
            SkillsAction::OptOut { remove, yes } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_opt::opt_out(&root, remove, yes)?;
            }
            SkillsAction::OptIn { sync } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_opt::opt_in(&root, sync)?;
            }
            SkillsAction::Trust { path } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_trust::trust(&root, path.as_deref())?;
            }
            SkillsAction::Untrust { path } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_trust::untrust(&root, path.as_deref())?;
            }
            SkillsAction::Tap { action } => {
                let root = profiles.select(cli.profile.as_deref())?;
                match action {
                    SkillsTapAction::List => skills_tap::list(&root)?,
                    SkillsTapAction::Add { repo } => skills_tap::add(&root, &repo)?,
                    SkillsTapAction::Remove { name } => skills_tap::remove(&root, &name)?,
                }
            }
            SkillsAction::Inspect { identifier, json } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_hub_cmd::inspect(&root, &identifier, json)?;
            }
            SkillsAction::Search {
                query,
                source,
                limit,
                json,
            } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_hub_cmd::search(
                    &root,
                    &query,
                    &source,
                    usize::try_from(limit.max(1)).unwrap_or(25),
                    json,
                )?;
            }
            SkillsAction::Install {
                identifier,
                category,
                name,
                force,
                yes,
            } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_hub_cmd::install(
                    &root,
                    &identifier,
                    &category,
                    name.as_deref(),
                    force,
                    yes,
                )?;
            }
            SkillsAction::Uninstall { name, yes } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_hub_cmd::uninstall(&root, &name, yes)?;
            }
            SkillsAction::Check { name } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_hub_cmd::check(&root, name.as_deref())?;
            }
            SkillsAction::Update { name, force } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_hub_cmd::update(&root, name.as_deref(), force)?;
            }
            SkillsAction::Audit { name, deep } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_hub_cmd::audit(&root, name.as_deref(), deep)?;
            }
            SkillsAction::ListModified { json } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_hub_cmd::list_modified(&root, json)?;
            }
            SkillsAction::Diff { name } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_hub_cmd::diff(&root, &name)?;
            }
            SkillsAction::Reset { name, restore, yes } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_hub_cmd::reset(&root, &name, restore, yes)?;
            }
            SkillsAction::RepairOfficial { name, restore, yes } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_hub_cmd::repair_official(&root, &name, restore, yes)?;
            }
            SkillsAction::Browse { page, size, source } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_hub_cmd::browse(
                    &root,
                    usize::try_from(page.max(1)).unwrap_or(1),
                    usize::try_from(size.max(1)).unwrap_or(20),
                    &source,
                )?;
            }
            SkillsAction::Config {
                platform,
                enable,
                disable,
                enable_category,
                disable_category,
                interactive,
                json,
            } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_config_cmd::run(
                    &root,
                    skills_config_cmd::ConfigRequest {
                        platform: platform.as_deref(),
                        enable: &enable,
                        disable: &disable,
                        enable_category: &enable_category,
                        disable_category: &disable_category,
                        interactive,
                        json,
                    },
                )?;
            }
            SkillsAction::Publish {
                skill_path,
                target,
                repo,
            } => {
                let root = profiles.select(cli.profile.as_deref())?;
                skills_hub_cmd::publish(&root, &skill_path, &target, &repo)?;
            }
            SkillsAction::Snapshot { action } => {
                let root = profiles.select(cli.profile.as_deref())?;
                match action {
                    SkillsSnapshotAction::Export { output } => {
                        skills_hub_cmd::snapshot_export(&root, &output)?;
                    }
                    SkillsSnapshotAction::Import { input, force, yes } => {
                        skills_hub_cmd::snapshot_import(&root, &input, force, yes)?;
                    }
                }
            }
        },
        Action::Curator { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            let code = match action {
                CuratorAction::Status => curator_cmd::status(&root),
                CuratorAction::Usage {
                    sort,
                    provenance,
                    json,
                } => curator_cmd::usage(&root, &sort, provenance.as_deref(), json).await,
                CuratorAction::Run {
                    dry_run,
                    synchronous,
                    background,
                    consolidate,
                } => curator_cmd::run(&root, dry_run, synchronous, background, consolidate).await,
                CuratorAction::Pause => curator_cmd::set_paused(&root, true),
                CuratorAction::Resume => curator_cmd::set_paused(&root, false),
                CuratorAction::Pin { skill } => curator_cmd::pin(&root, &skill),
                CuratorAction::Unpin { skill } => curator_cmd::unpin(&root, &skill),
                CuratorAction::Lock { skill } => curator_cmd::lock(&root, &skill, true),
                CuratorAction::Unlock { skill } => curator_cmd::lock(&root, &skill, false),
                CuratorAction::ListUnmanaged => curator_cmd::list_unmanaged(&root),
                CuratorAction::Adopt {
                    skill,
                    all_unmanaged,
                    dry_run,
                    yes,
                } => curator_cmd::adopt(&root, &skill, all_unmanaged, dry_run, yes),
                CuratorAction::Restore { skill } => curator_cmd::restore(&root, &skill),
                CuratorAction::ListArchived => curator_cmd::list_archived(&root),
                CuratorAction::Archive { skill } => curator_cmd::archive(&root, &skill),
                CuratorAction::Prune { days, dry_run, yes } => {
                    curator_cmd::prune(&root, days, dry_run, yes)
                }
                CuratorAction::Purge { days, dry_run, yes } => {
                    curator_cmd::purge(&root, days, dry_run, yes)
                }
                CuratorAction::Backup { reason } => curator_cmd::backup(&root, reason.as_deref()),
                CuratorAction::Ledger {
                    skill,
                    limit,
                    compact,
                } => curator_cmd::ledger(
                    &root,
                    skill.as_deref(),
                    usize::try_from(limit.max(1)).unwrap_or(20),
                    compact,
                ),
                CuratorAction::Rollback {
                    entry_id,
                    list,
                    id,
                    yes,
                } => {
                    if list {
                        curator_cmd::list_backups(&root)
                    } else if let Some(entry_id) = entry_id.as_deref() {
                        curator_cmd::rollback_entry(&root, entry_id, yes)
                    } else {
                        curator_cmd::rollback_snapshot(&root, id.as_deref(), yes)
                    }
                }
            };
            if code != 0 {
                std::process::exit(code);
            }
        }
        Action::Pm { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            pm_cmd::run(&root, action)?;
        }
        Action::Plugins { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            match action {
                PluginsAction::List {
                    enabled,
                    user,
                    no_bundled,
                    plain,
                    json,
                } => plugins_cmd::list(&root, enabled, user || no_bundled, plain, json)?,
                PluginsAction::Show { name } => plugins_cmd::show(&root, &name)?,
                PluginsAction::Enable { name } => plugins_cmd::enable(&root, &name)?,
                PluginsAction::Disable { name } => plugins_cmd::disable(&root, &name)?,
                PluginsAction::Config { name } => plugins_cmd::config(&root, &name)?,
                PluginsAction::Capabilities { name } => {
                    plugins_cmd::capabilities(&root, name.as_deref())?
                }
                PluginsAction::AutoUpdate { state } => {
                    plugins_cmd::auto_update(&root, state.as_deref())?
                }
                PluginsAction::CheckUpdates { json } => plugins_cmd::check_updates(&root, json)?,
                PluginsAction::Adopt { name } => plugins_cmd::adopt(&root, &name)?,
                PluginsAction::TrustUpdateUrl { name } => {
                    plugins_cmd::trust_update_url(&root, &name)?
                }
                PluginsAction::Doctor {
                    target,
                    ci,
                    install_deps,
                    yes_deps,
                } => {
                    if !plugins_cmd::doctor_with_options(
                        &root,
                        &target,
                        ci,
                        install_deps,
                        yes_deps,
                    )? {
                        std::process::exit(1);
                    }
                }
                PluginsAction::Remove { name } => plugins_cmd::remove(&root, &name)?,
                PluginsAction::Pack { action } => match action {
                    PackAction::Export { enabled_only, name } => {
                        plugins_cmd::pack_export(&root, enabled_only, &name)?
                    }
                    PackAction::Show { source } => plugins_cmd::pack_show(&root, &source)?,
                    PackAction::Install { source, force, yes } => {
                        if !plugins_cmd::pack_install(&root, &source, force, yes)? {
                            std::process::exit(1);
                        }
                    }
                },
                PluginsAction::Validate { path, json } => {
                    if !plugins_cmd::validate(&path, json)? {
                        std::process::exit(1);
                    }
                }
                PluginsAction::IdleTasks {
                    plugin,
                    pause,
                    resume,
                } => plugins_cmd::idle_tasks(
                    &root,
                    plugin.as_deref(),
                    pause.as_deref(),
                    resume.as_deref(),
                )?,
                PluginsAction::Install {
                    identifier,
                    force,
                    reference,
                    allow_removed,
                    no_deps,
                    yes_deps,
                    yes_node,
                    enable,
                    no_enable,
                } => plugins_cmd::install(
                    &root,
                    &identifier,
                    force,
                    reference.as_deref(),
                    allow_removed,
                    if enable {
                        Some(true)
                    } else if no_enable {
                        Some(false)
                    } else {
                        None
                    },
                    no_deps,
                    yes_deps,
                    yes_node,
                )?,
                PluginsAction::Update {
                    name,
                    yes,
                    force,
                    yes_deps,
                    yes_node,
                } => {
                    if !plugins_cmd::update(&root, name.as_deref(), yes, force, yes_deps, yes_node)?
                    {
                        std::process::exit(1);
                    }
                }
                PluginsAction::Search { term, json } => {
                    plugins_cmd::search(&root, term.as_deref().unwrap_or(""), json)?
                }
                PluginsAction::Browse => plugins_cmd::browse(&root)?,
            }
        }
        Action::Peer { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            peer_cmd::run(&root, action).await?;
        }
        Action::Worktree { action } => {
            worktree_cmd::run(action)?;
        }
        Action::Connectors { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            connectors_cmd::run(&root, action)?;
        }
        Action::Browser { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            browser_cmd::run(&root, action).await?;
        }
        Action::ComputerUse { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            computer_use_cmd::run(&root, action)?;
        }
        Action::Browse { source, limit, all } => {
            sessions_cmd::browse(&profiles, cli.profile.as_deref(), source, limit, all).await?;
        }
        Action::Acp {
            accept_hooks,
            version,
            check,
            setup,
            setup_browser,
            yes,
        } => {
            let root = profiles.select(cli.profile.as_deref())?;
            acp_cmd::run(
                root,
                acp_cmd::AcpOptions {
                    accept_hooks,
                    version,
                    check,
                    setup,
                    setup_browser,
                    yes,
                },
            )
            .await?;
        }
        Action::Clipboard { action } => match action {
            ClipboardAction::Image { out, json } => {
                let code = clipboard_cmd::image(&out, json)?;
                if code != 0 {
                    std::process::exit(code);
                }
            }
        },
        Action::Moa { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            match action {
                Some(MoaAction::Delete { name }) => moa_cmd::delete(&root, &name)?,
                Some(MoaAction::Configure { name }) => {
                    moa_cmd::configure(&root, name.as_deref()).await?;
                }
                Some(MoaAction::List) | None => moa_cmd::list(&root)?,
            }
        }
        Action::Bundles { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            match action {
                Some(BundlesAction::Show { name }) => bundles_cmd::show(&root, &name)?,
                Some(BundlesAction::Create {
                    name,
                    skills,
                    description,
                    instruction,
                    force,
                }) => {
                    bundles_cmd::create(&root, &name, &skills, &description, &instruction, force)?
                }
                Some(BundlesAction::Delete { name }) => bundles_cmd::delete(&root, &name)?,
                Some(BundlesAction::Reload) => bundles_cmd::reload(&root)?,
                Some(BundlesAction::List) | None => bundles_cmd::list(&root)?,
            }
        }
        Action::Lsp { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            std::process::exit(lsp_cmd::run(&root, action)?);
        }
        Action::Egress { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            let code = egress_cmd::run(
                &root,
                action.unwrap_or(egress_cmd::EgressAction::Status {
                    show_tokens: false,
                    json: false,
                }),
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Action::Checkpoints { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            let code = match action.unwrap_or(CheckpointsAction::Status { limit: 20 }) {
                CheckpointsAction::Status { limit } => {
                    checkpoints_cmd::status(&root, limit)?;
                    0
                }
                CheckpointsAction::Prune {
                    retention_days,
                    max_size_mb,
                    keep_orphans,
                    force,
                } => {
                    checkpoints_cmd::prune(&root, retention_days, max_size_mb, keep_orphans, force)?
                }
                CheckpointsAction::Clear { force } => checkpoints_cmd::clear(&root, force)?,
                CheckpointsAction::ClearLegacy { force } => {
                    checkpoints_cmd::clear_legacy(&root, force)?
                }
            };
            if code != 0 {
                std::process::exit(code);
            }
        }
        Action::Model {
            refresh,
            json,
            portal_url,
            inference_url,
            client_id,
            scope,
            no_browser,
            timeout,
            ca_bundle,
            insecure,
        } => {
            let root = profiles.select(cli.profile.as_deref())?;
            model_cmd::run(
                &root,
                model_cmd::ModelOptions {
                    refresh,
                    json,
                    portal_url,
                    inference_url,
                    client_id,
                    scope,
                    no_browser,
                    timeout,
                    ca_bundle,
                    insecure,
                },
            )
            .await?;
        }
        Action::Fallback { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            match action {
                Some(FallbackAction::Add { refresh }) => {
                    fallback_cmd::add(&root, refresh).await?;
                }
                Some(FallbackAction::Remove) => fallback_cmd::remove(&root)?,
                Some(FallbackAction::Clear { yes }) => fallback_cmd::clear(&root, yes)?,
                Some(FallbackAction::Check { live, json }) => {
                    if !fallback_cmd::run(&root, json, live).await? {
                        std::process::exit(1);
                    }
                }
                Some(FallbackAction::List) | None => fallback_cmd::list(&root)?,
            }
        }
        Action::Migrate { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            let code = match action {
                Some(MigrateAction::Xai { apply, no_backup }) => {
                    migrate_xai::run(&root, apply, no_backup)?;
                    0
                }
                Some(MigrateAction::Relay {
                    all_profiles,
                    no_validate: _,
                }) => {
                    if all_profiles {
                        migrate_relay::run_all(profiles.state_root())?
                    } else {
                        migrate_relay::run_single(&root)?
                    }
                    0
                }
                Some(MigrateAction::Openclaw {
                    source,
                    dry_run,
                    overwrite,
                    yes,
                    migrate_secrets,
                    no_backup,
                }) => migrate_agent::run_named(
                    &root,
                    "openclaw",
                    migrate_agent::AgentImportArgs {
                        source,
                        dry_run,
                        overwrite,
                        yes,
                        migrate_secrets,
                        activate_routines: false,
                        bots: Vec::new(),
                        no_backup,
                    },
                )?,
                Some(MigrateAction::ClaudeCode {
                    source,
                    dry_run,
                    overwrite,
                    yes,
                }) => migrate_agent::run_named(
                    &root,
                    "claude-code",
                    migrate_agent::AgentImportArgs {
                        source,
                        dry_run,
                        overwrite,
                        yes,
                        migrate_secrets: false,
                        activate_routines: false,
                        bots: Vec::new(),
                        no_backup: false,
                    },
                )?,
                Some(MigrateAction::Codex {
                    source,
                    dry_run,
                    overwrite,
                    yes,
                }) => migrate_agent::run_named(
                    &root,
                    "codex",
                    migrate_agent::AgentImportArgs {
                        source,
                        dry_run,
                        overwrite,
                        yes,
                        migrate_secrets: false,
                        activate_routines: false,
                        bots: Vec::new(),
                        no_backup: false,
                    },
                )?,
                Some(MigrateAction::Cursor {
                    source,
                    dry_run,
                    overwrite,
                    yes,
                }) => migrate_agent::run_named(
                    &root,
                    "cursor",
                    migrate_agent::AgentImportArgs {
                        source,
                        dry_run,
                        overwrite,
                        yes,
                        migrate_secrets: false,
                        activate_routines: false,
                        bots: Vec::new(),
                        no_backup: false,
                    },
                )?,
                Some(MigrateAction::GrokBot {
                    source,
                    dry_run,
                    overwrite,
                    yes,
                    activate_routines,
                    bots,
                }) => migrate_agent::run_named(
                    &root,
                    "grok-bot",
                    migrate_agent::AgentImportArgs {
                        source,
                        dry_run,
                        overwrite,
                        yes,
                        migrate_secrets: false,
                        activate_routines,
                        bots,
                        no_backup: false,
                    },
                )?,
                Some(MigrateAction::Openbot {
                    source,
                    dry_run,
                    overwrite,
                    yes,
                    activate_routines,
                    bots,
                }) => migrate_agent::run_named(
                    &root,
                    "openbot",
                    migrate_agent::AgentImportArgs {
                        source,
                        dry_run,
                        overwrite,
                        yes,
                        migrate_secrets: false,
                        activate_routines,
                        bots,
                        no_backup: false,
                    },
                )?,
                None => migrate_agent::run_bare(&root)?,
            };
            if code != 0 {
                std::process::exit(code);
            }
        }
        Action::ImportAgent {
            agent,
            source,
            dry_run,
            overwrite,
            yes,
            migrate_secrets,
            activate_routines,
            bots,
            sync,
            no_backup,
            from_setup: _,
        } => {
            let root = profiles.select(cli.profile.as_deref())?;
            let code = if sync {
                migrate_agent_sync::run_sync(&root, agent.as_deref(), dry_run, overwrite)?
            } else {
                migrate_agent::run_import_agent(
                    &root,
                    agent.as_deref(),
                    migrate_agent::AgentImportArgs {
                        source,
                        dry_run,
                        overwrite,
                        yes,
                        migrate_secrets,
                        activate_routines,
                        bots,
                        no_backup,
                    },
                )?
            };
            if code != 0 {
                std::process::exit(code);
            }
        }
        Action::Security { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            let args = match action {
                Some(SecurityAction::Audit {
                    json,
                    fail_on,
                    skip_venv,
                    skip_plugins,
                    skip_mcp,
                }) => security_cmd::SecurityAuditArgs {
                    json,
                    fail_on,
                    skip_venv,
                    skip_plugins,
                    skip_mcp,
                },
                None => security_cmd::SecurityAuditArgs {
                    json: false,
                    fail_on: "critical".to_owned(),
                    skip_venv: false,
                    skip_plugins: false,
                    skip_mcp: false,
                },
            };
            let code = security_cmd::run(&root, args).await;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Action::Config { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            config_cmd::run(&root, action)?;
        }
        Action::Secrets { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            secrets_cmd::run(&root, action)?;
        }
        Action::Vault { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            vault_cmd::run(&root, action)?;
        }
        Action::Tools { summary, action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            tools_cmd::run(&root, action, summary)?;
        }
        Action::Skin { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            match action {
                Some(SkinAction::Use { name }) => skin_cmd::use_skin(&root, &name)?,
                Some(SkinAction::Set { key, value, skin }) => {
                    let code = skin_cmd::set(&root, &key, &value, skin.as_deref())?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
                Some(SkinAction::List) | None => skin_cmd::list(&root)?,
            }
        }
        Action::Backup {
            output,
            quick,
            label,
            keep,
        } => {
            let root = profiles.select(cli.profile.as_deref())?;
            if quick {
                backup_cmd::quick(&root, label.as_deref())?;
            } else {
                backup_cmd::full(&root, output, keep)?;
            }
        }
        Action::Import {
            zipfile,
            force,
            dry_run,
            keep_host,
            messaging_off,
        } => {
            let root = profiles.select(cli.profile.as_deref())?;
            backup_cmd::restore_with_options(
                &root,
                &zipfile,
                &backup_cmd::RestoreOptions {
                    force,
                    dry_run,
                    keep_host,
                    messaging_off,
                    proc_root: None,
                },
            )?;
            if !dry_run {
                gateway_service::revive_gateway_after_restore(profiles.state_root(), &root);
            }
        }
        Action::Uninstall {
            full,
            data,
            gui,
            gui_summary,
            remove_profiles,
            yes,
            dry_run,
            mode,
            desktop_userdata,
        } => {
            let state_root = profiles.state_root().to_path_buf();
            let home = profiles.select(cli.profile.as_deref())?;
            uninstall_cmd::run(
                &state_root,
                &home,
                uninstall_cmd::UninstallArgs {
                    full,
                    data,
                    gui,
                    gui_summary,
                    yes,
                    dry_run,
                    remove_profiles,
                    mode,
                    desktop_userdata,
                },
            )?;
        }
        Action::Update {
            check,
            plan,
            yes,
            dry_run,
            metadata,
            channel,
            artifact,
            install_dir,
            platform,
            verify,
            repair,
            force,
            no_backup,
            install_id,
            set_channel,
            json,
        } => {
            let state_root = profiles.state_root().to_path_buf();
            let install_root = install_dir
                .clone()
                .or_else(|| std::env::var_os("HERMES_INSTALL_ROOT").map(PathBuf::from))
                .or_else(|| {
                    std::env::current_exe()
                        .ok()
                        .and_then(|exe| exe.parent().map(Path::to_path_buf))
                })
                .unwrap_or_else(|| state_root.clone());
            if install_id {
                println!("{}", release_metadata::install_key(&install_root));
                return Ok(());
            }
            if let Some(channel) = set_channel {
                match release_metadata::set_install_channel(&state_root, &install_root, &channel) {
                    Ok(key) => {
                        println!(
                            "Update channel for {key}: {channel} ({})",
                            install_root.display()
                        );
                        if channel == release_metadata::CHANNEL_CANARY {
                            println!(
                                "Canary builds can write forward-incompatible state. Back up your data before switching."
                            );
                        } else if channel == release_metadata::CHANNEL_STABLE {
                            println!(
                                "Switching to an older stable release may not read state written by canary. Back up your data first."
                            );
                        }
                        return Ok(());
                    }
                    Err(error) => {
                        eprintln!("{error}");
                        std::process::exit(2);
                    }
                }
            }
            let code = update_cmd::run(update_cmd::UpdateArgs {
                state_root: cli.state_dir.clone().unwrap_or_default(),
                check,
                plan,
                yes,
                dry_run,
                metadata,
                channel,
                artifact,
                install_dir,
                platform,
                verify,
                repair,
                force,
                no_backup,
                json,
            })
            .await?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Action::Release { action } => {
            let code = match action {
                ReleaseAction::Version {
                    root,
                    include_untracked,
                    json,
                } => release_cmd::version(&root, include_untracked, json)?,
                ReleaseAction::Stamp {
                    root,
                    output,
                    update_mechanism,
                    commit,
                    branch,
                    dirty,
                    base_version,
                    display_version,
                    distance,
                    commit_date,
                    source,
                    distribution,
                    runtime_dir,
                    payload,
                    tag,
                    built_at,
                    json,
                } => {
                    let input =
                        release_metadata::cli_stamp_input(release_metadata::StampCliOptions {
                            update_mechanism,
                            commit,
                            branch,
                            dirty: dirty.then_some(true),
                            base_version,
                            display_version,
                            distance,
                            commit_date,
                            source,
                            distribution,
                            runtime_dir,
                            payload_variant: payload,
                            payload_tag: tag,
                            built_at,
                        });
                    release_cmd::stamp(&root, &output, &input, json)?
                }
                ReleaseAction::VerifyBootstrap {
                    stamp,
                    repo,
                    expect_commit,
                    expect_branch,
                    no_source_stamp,
                    json,
                } => release_cmd::verify_bootstrap(
                    &stamp,
                    &repo,
                    expect_commit.as_deref(),
                    expect_branch.as_deref(),
                    no_source_stamp,
                    json,
                )?,
                ReleaseAction::StampBuilders {
                    tree,
                    version,
                    json,
                } => release_cmd::stamp_builders(&tree, &version, json)?,
                ReleaseAction::NextVersion {
                    published,
                    bump,
                    json,
                } => release_cmd::next_version(published.as_deref(), &bump, json)?,
                ReleaseAction::VerifyBlockmap { artifact, json } => {
                    release_cmd::verify_blockmap(&artifact, json)?
                }
                ReleaseAction::VerifySigned {
                    path,
                    expected_team,
                    strict,
                    json,
                } => release_cmd::verify_signed(&path, expected_team.as_deref(), strict, json)?,
                ReleaseAction::VerifyUpdateZip { package, json } => {
                    release_cmd::verify_update_zip(&package, json)?
                }
                ReleaseAction::VerifyStamp {
                    stamp,
                    tag,
                    commit,
                    channel_request,
                    legacy_commit_build,
                    json,
                } => release_cmd::verify_stamp_provenance(
                    &stamp,
                    &tag,
                    &commit,
                    channel_request.as_deref(),
                    legacy_commit_build,
                    json,
                )?,
                ReleaseAction::VerifyMacFeed {
                    feed,
                    artifact,
                    json,
                } => release_cmd::verify_mac_feed(&feed, artifact.as_deref(), json)?,
                ReleaseAction::VerifyCandidate {
                    manifest,
                    root,
                    public_base,
                    json,
                } => release_cmd::verify_candidate(&manifest, &root, &public_base, json)?,
                ReleaseAction::GitStatus {
                    repo,
                    target_branch,
                    no_auto_switch,
                    home,
                    json,
                } => release_cmd::git_status(
                    &repo,
                    &target_branch,
                    !no_auto_switch,
                    home.as_deref(),
                    json,
                )?,
                ReleaseAction::Admission {
                    project_root,
                    home_root,
                    managed_system,
                    json,
                } => release_cmd::admission(
                    &project_root,
                    home_root.as_deref(),
                    managed_system.as_deref(),
                    json,
                )?,
                ReleaseAction::FleetStatus {
                    state_root,
                    expected_sha,
                    pre_restart_pids,
                    json,
                } => {
                    let pids: Vec<u32> = pre_restart_pids
                        .as_deref()
                        .map(|raw| {
                            raw.split(',')
                                .filter_map(|part| part.trim().parse::<u32>().ok())
                                .collect()
                        })
                        .unwrap_or_default();
                    release_cmd::fleet_status(&state_root, expected_sha.as_deref(), &pids, json)?
                }
                ReleaseAction::ValidateCandidate {
                    manifest,
                    tag,
                    commit,
                    public_base,
                    archive,
                    release_epoch,
                    json,
                } => release_cli::validate_candidate(
                    &manifest,
                    &tag,
                    &commit,
                    &public_base,
                    &archive,
                    release_epoch,
                    json,
                )?,
                ReleaseAction::AssembleCandidate {
                    root,
                    tag,
                    commit,
                    public_base,
                    archive,
                    release_epoch,
                    smoke_results,
                    output,
                    json,
                } => release_cli::assemble_candidate(
                    &root,
                    &tag,
                    &commit,
                    &public_base,
                    &archive,
                    release_epoch,
                    &smoke_results,
                    &output,
                    json,
                )?,
                ReleaseAction::TransitionPlan {
                    previous,
                    candidate,
                    public_base,
                    receipt,
                    json,
                } => release_cli::transition_plan(
                    &previous,
                    &candidate,
                    receipt.as_deref(),
                    &public_base,
                    json,
                )?,
                ReleaseAction::WriteChecksums {
                    manifest,
                    root,
                    output,
                    json,
                } => release_cli::write_checksums(&manifest, &root, &output, json)?,
                ReleaseAction::VerifyChecksums {
                    root,
                    checksums,
                    json,
                } => release_cli::verify_checksums(&root, &checksums, json)?,
                ReleaseAction::AppInstaller {
                    output,
                    identity,
                    publisher,
                    version,
                    self_uri,
                    artifact_uri,
                    update_policy,
                    json,
                } => release_cli::appinstaller(
                    &output,
                    &identity,
                    &publisher,
                    &version,
                    &self_uri,
                    &artifact_uri,
                    &update_policy,
                    json,
                )?,
                ReleaseAction::DocsIndex {
                    docs_dir,
                    output_dir,
                    site_base,
                    source_prefix,
                    json,
                } => release_cli::docs_index(
                    &docs_dir,
                    &output_dir,
                    &site_base,
                    &source_prefix,
                    json,
                )?,
                ReleaseAction::DocsLinks {
                    docs_dir,
                    fix,
                    include_generated,
                    mirror,
                    en_only,
                    json,
                } => release_cli::docs_links_with_options(
                    &docs_dir,
                    mirror.as_deref(),
                    en_only,
                    fix,
                    include_generated,
                    json,
                )?,
                ReleaseAction::DownloadsPage {
                    manifest,
                    base_url,
                    output,
                    repo,
                    proofs,
                    json,
                } => release_cli::downloads_page(
                    &manifest,
                    &base_url,
                    output.as_deref(),
                    &repo,
                    proofs.as_deref(),
                    json,
                )?,
                ReleaseAction::InstallerManifest {
                    include_desktop,
                    json,
                } => release_cli::installer_manifest(include_desktop, json)?,
            };
            if code != 0 {
                std::process::exit(code);
            }
        }
        Action::Eval { action } => {
            let code = match action {
                eval_cmd::EvalAction::TrajectoryCompress {
                    input,
                    output,
                    config,
                    target_max_tokens,
                    tokenizer,
                    sample_percent,
                    seed,
                    dry_run,
                    summary_fixture,
                } => eval_cmd::trajectory_compress(
                    input,
                    output,
                    config,
                    target_max_tokens,
                    tokenizer,
                    sample_percent,
                    seed,
                    dry_run,
                    summary_fixture,
                )?,
                eval_cmd::EvalAction::BatchRun {
                    dataset_file,
                    batch_size,
                    run_name,
                    distribution,
                    model,
                    max_turns,
                    num_workers,
                    resume,
                    verbose,
                    max_samples,
                    output_dir,
                    results_fixture,
                    seed,
                } => eval_cmd::batch_run(
                    dataset_file,
                    batch_size,
                    run_name,
                    distribution,
                    model,
                    max_turns,
                    num_workers,
                    resume,
                    verbose,
                    max_samples,
                    output_dir,
                    results_fixture,
                    seed,
                )?,
                eval_cmd::EvalAction::SessionSearchReport { files } => {
                    eval_cmd::session_search_report(&files)?
                }
                eval_cmd::EvalAction::CompactionReport { results_dir } => {
                    eval_cmd::compaction_report(&results_dir)?
                }
                eval_cmd::EvalAction::Grade {
                    suite,
                    task,
                    answer,
                    answer_file,
                    json,
                } => eval_cmd::grade(&suite, &task, answer, answer_file, json)?,
                eval_cmd::EvalAction::VerifyGatewayReceipt {
                    receipt,
                    manifest,
                    expected_sha,
                    expected_os,
                } => eval_cmd::verify_gateway_receipt(
                    &receipt,
                    &manifest,
                    &expected_sha,
                    &expected_os,
                )?,
                eval_cmd::EvalAction::ReadtoolReport {
                    results_dir,
                    labels,
                    model,
                } => eval_cmd::readtool_report(&results_dir, &labels, model.as_deref())?,
                eval_cmd::EvalAction::ReadtoolWorkspace { dest, skip_fifo } => {
                    eval_cmd::readtool_workspace(&dest, skip_fifo)?
                }
                eval_cmd::EvalAction::AbRun {
                    root,
                    arm,
                    model,
                    reps,
                    only,
                    fixture,
                } => eval_cmd::ab_run(&root, &arm, &model, reps, only.as_deref(), &fixture)?,
                eval_cmd::EvalAction::AbReport { root, models } => {
                    eval_cmd::ab_report(&root, &models)?
                }
            };
            if code != 0 {
                std::process::exit(code);
            }
        }
        Action::Verify {
            path,
            detect_only,
            save,
            skip_start,
            phase,
            port,
            timeout,
            ready_timeout,
            json,
        } => {
            let code = verify_cmd::run(verify_cmd::VerifyArgs {
                path,
                detect_only,
                save,
                skip_start,
                phases: phase,
                port,
                timeout,
                ready_timeout,
                json,
            });
            if code != 0 {
                std::process::exit(code);
            }
        }
        Action::Status { full, deep } => {
            let root = profiles.select(cli.profile.as_deref())?;
            status_cmd::run(&root, full, deep).await?;
        }
        Action::Logs {
            log_name,
            lines,
            follow,
            level,
            session,
            since,
            component,
        } => {
            let root = profiles.select(cli.profile.as_deref())?;
            logs_cmd::run(
                &root,
                &logs_cmd::Options {
                    log_name: &log_name,
                    lines,
                    follow,
                    level: level.as_deref(),
                    session: session.as_deref(),
                    since: since.as_deref(),
                    component: component.as_deref(),
                },
            )?;
        }
        Action::Memory { action } => {
            let root = profiles.select(cli.profile.as_deref())?;
            match action {
                MemoryAction::Status => memory_cmd::status(&root)?,
                MemoryAction::Setup { provider } => memory_cmd::setup(&root, provider.as_deref())?,
                MemoryAction::Off => memory_cmd::off(&root)?,
                MemoryAction::Reset { yes, target } => memory_cmd::reset(&root, yes, &target)?,
            }
        }
        Action::Send {
            to,
            message,
            file,
            subject,
            mentions,
            list,
            quiet,
            json,
        } => {
            let root = profiles.select(cli.profile.as_deref())?;
            refuse_if_profile_runs_elsewhere(&root);
            let code = send_cmd::run(
                &root,
                send_cmd::SendOptions {
                    to,
                    message,
                    file,
                    subject,
                    mentions,
                    list,
                    quiet,
                    json,
                },
            )
            .await?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Action::Dump { show_keys } => {
            let root = profiles.select(cli.profile.as_deref())?;
            dump_cmd::run(&root, show_keys)?;
        }
        Action::Insights { days, source } => {
            let root = profiles.select(cli.profile.as_deref())?;
            insights_cmd::run(&root, days, source).await?;
        }
        Action::Usage { provider, json } => {
            let root = profiles.select(cli.profile.as_deref())?;
            let code = usage_cmd::run(&root, provider.as_deref(), json).await?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Action::Setup {
            section,
            non_interactive,
            reset,
            reconfigure,
            quick,
            portal,
        } => {
            let root = profiles.select(cli.profile.as_deref())?;
            setup_cmd::run(
                &root,
                setup_cmd::SetupOptions {
                    section,
                    non_interactive,
                    reset,
                    reconfigure,
                    quick,
                    portal,
                },
            )
            .await?;
        }
        Action::Completion { shell } => {
            println!("{}", completion::script(shell, &profiles_dir));
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_one_turn(
    root: &std::path::Path,
    session: &mut (impl Session + ?Sized),
    model: &mut ChatModel,
    tools: &impl hermes_runtime::ToolDispatcher,
    input: TurnInput,
    max_model_calls: usize,
    timeout: Duration,
    compaction: Option<hermes_runtime::compaction::CompactionPolicy>,
    json: bool,
    show_reasoning: bool,
) -> Result<String> {
    let session_label = session.id().as_str().to_owned();
    let _ = logs_cmd::append(root, "INFO", "agent", &session_label, "turn started");
    let cancel = CancellationToken::new();
    let interrupt = cancel.clone();
    let signal = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            interrupt.cancel();
        }
    });
    let (sender, receiver) = mpsc::channel(32);
    let policy = hermes_runtime::reliability::ReliabilityPolicy::legacy()
        .with_reasoning_redactor(hermes_tools::redact::reasoning_redactor_for_profile(root));
    let run = run_turn_with_policy(
        session,
        model,
        tools,
        input,
        sender,
        cancel,
        TurnLimits {
            max_model_calls,
            timeout,
            compaction,
            max_input_tokens: None,
        },
        policy,
    );
    let output = tokio::task::spawn_blocking(move || render(receiver, json, show_reasoning));
    let (result, output) = tokio::join!(run, output);
    signal.abort();
    match result {
        Ok(committed) => {
            let label = committed.session_id.as_str().escape_debug().to_string();
            let output_error = || format!("session {label} committed, then output failed");
            output
                .with_context(output_error)?
                .with_context(output_error)?;
            let _ = logs_cmd::append(
                root,
                "INFO",
                "agent",
                committed.session_id.as_str(),
                &format!(
                    "turn committed ({} chars)",
                    committed.response.chars().count()
                ),
            );
            write_event(
                TurnEvent::Committed {
                    session_id: committed.session_id,
                    response: committed.response.clone(),
                },
                json,
            )
            .with_context(output_error)?;
            Ok(committed.response)
        }
        Err(error) => {
            output??;
            let id = session.id().as_str().escape_debug();
            let _ = logs_cmd::append(root, "ERROR", "agent", session.id().as_str(), "turn failed");
            let mut failure = anyhow::Error::from(error);
            let home = root.display().to_string();
            let guidance = failure
                .downcast_ref::<hermes_runtime::TurnError>()
                .and_then(|turn_error| {
                    hermes_runtime::reasoning_timeout::thinking_timeout_guidance_for_error(
                        turn_error,
                        model.provider().unwrap_or("provider"),
                        model.name().unwrap_or_default(),
                        &home,
                    )
                });
            if let Some(guidance) = guidance {
                failure = failure.context(guidance);
            }
            Err(failure.context(format!("session {id}")))
        }
    }
}

fn render(mut events: mpsc::Receiver<TurnEvent>, json: bool, show_reasoning: bool) -> Result<()> {
    let mut open_text_line = false;
    let mut reasoning_open = false;
    while let Some(event) = events.blocking_recv() {
        match &event {
            TurnEvent::Reasoning { delta } => {
                if !show_reasoning {
                    continue;
                }
                if !json && !delta.is_empty() {
                    let mut stdout = io::stdout().lock();
                    if !reasoning_open {
                        write!(stdout, "[thinking] ")?;
                        reasoning_open = true;
                    }
                    write!(stdout, "{delta}")?;
                    stdout.flush()?;
                    drop(stdout);
                    continue;
                }
            }
            TurnEvent::Text { delta } if !json && !delta.is_empty() => {
                if reasoning_open {
                    let mut stdout = io::stdout().lock();
                    writeln!(stdout)?;
                    reasoning_open = false;
                }
                open_text_line = !delta.ends_with('\n');
            }
            TurnEvent::ToolStarted { .. } | TurnEvent::ToolBlocked { .. }
                if !json && (open_text_line || reasoning_open) =>
            {
                let mut stdout = io::stdout().lock();
                writeln!(stdout)?;
                open_text_line = false;
                reasoning_open = false;
            }
            _ => {}
        }
        write_event(event, json)?;
    }
    Ok(())
}

fn write_event(event: TurnEvent, json: bool) -> Result<()> {
    let mut stdout = io::stdout().lock();
    if json {
        serde_json::to_writer(&mut stdout, &event)?;
        writeln!(stdout)?;
    } else {
        match event {
            TurnEvent::Text { delta } => write!(stdout, "{delta}")?,
            TurnEvent::Committed { session_id, .. } => {
                writeln!(stdout)?;
                writeln!(
                    io::stderr().lock(),
                    "Session {}",
                    session_id.as_str().escape_debug()
                )?;
            }
            TurnEvent::Reasoning { .. }
            | TurnEvent::ToolStarted { .. }
            | TurnEvent::ToolFinished { .. }
            | TurnEvent::ToolBlocked { .. }
            | TurnEvent::Usage { .. } => {}
        }
    }
    stdout.flush()?;
    Ok(())
}

/// One `--toolset` value: a registry toolset, or `mcp-<server>` for a configured MCP server.
#[derive(Clone, Debug)]
enum ToolsetChoice {
    Native(Toolset),
    Mcp(String),
}

#[derive(Clone)]
struct ToolsetParser;

impl clap::builder::TypedValueParser for ToolsetParser {
    type Value = ToolsetChoice;

    fn parse_ref(
        &self,
        command: &clap::Command,
        argument: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> std::result::Result<Self::Value, clap::Error> {
        if let Some(server) = value.to_str().filter(|name| name.starts_with("mcp-")) {
            return Ok(ToolsetChoice::Mcp(server.to_owned()));
        }
        let name = native_toolset_names().parse_ref(command, argument, value)?;
        Ok(ToolsetChoice::Native(
            Toolset::from_name(&name).expect("possible values are registry toolsets"),
        ))
    }

    fn possible_values(
        &self,
    ) -> Option<Box<dyn Iterator<Item = clap::builder::PossibleValue> + '_>> {
        Some(Box::new(
            hermes_tools::registry::toolset_names().map(clap::builder::PossibleValue::new),
        ))
    }
}

fn native_toolset_names() -> clap::builder::PossibleValuesParser {
    clap::builder::PossibleValuesParser::new(hermes_tools::registry::toolset_names())
}
