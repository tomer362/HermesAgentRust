//! Bounded static admission audits for plugin Python sources:
//!
//! * `no core override` — flags runtime rebinds of Hermes core modules/objects (attribute
//!   assignment/deletion, `setattr`/`delattr`, `sys.modules` writes, `mock.patch` of core, and
//!   in-place mutation of a core object's private state), mirroring upstream
//!   `hermes_cli/plugin_validate_core_override.py`.
//! * private-import audit — warns (never fails) on imports of non-public Hermes core modules and
//!   calls to private methods of core handle objects, mirroring upstream
//!   `hermes_cli/plugin_validate_private_imports.py` with the published plugin API list embedded.
//!
//! This is a line-oriented static approximation (the native CLI does not embed Python's `ast`):
//! it covers the common import/alias/helper/scope shapes documented by the upstream tests and
//! stays a review tripwire, never a sandbox.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;

const SKIP_DIRS: [&str; 8] = [
    "tests",
    "test",
    "node_modules",
    ".git",
    "__pycache__",
    ".venv",
    "venv",
    "site-packages",
];

const HERMES_TOP_LEVEL: &[&str] = &[
    "acp_adapter",
    "agent",
    "approval",
    "batch_runner",
    "bots",
    "browser",
    "cli",
    "cron",
    "gateway",
    "hermes_agent",
    "hermes_bootstrap",
    "hermes_cli",
    "hermes_constants",
    "hermes_dir_acl",
    "hermes_logging",
    "hermes_platform",
    "hermes_plugins",
    "hermes_scope",
    "hermes_state",
    "hermes_state_common",
    "hermes_state_loop_guard",
    "hermes_state_registry",
    "hermes_time",
    "hermes_yaml",
    "lineage_adoption",
    "model_tools",
    "persistence",
    "persistence_assembly",
    "plugins",
    "pm",
    "process_identity",
    "providers",
    "registration_lifecycle",
    "run_agent",
    "session_keys",
    "session_rescue",
    "session_retention",
    "session_rules",
    "speech",
    "sqlite_support",
    "storage_errors",
    "storage_limits",
    "storage_user_copy",
    "terminal_backends",
    "toolset_distributions",
    "tools",
    "toolsets",
    "trajectory_compressor",
    "tui_gateway",
    "utils",
];

/// Published plugin API (`hermes_cli/data/plugin_api.json`): `module` allows the module and its
/// non-underscore names, `module:Name` allows one name.
const PUBLIC_API: &[&str] = &[
    "agent.account_usage",
    "agent.acp_client",
    "agent.browser_page_backend:BrowserPageBackend",
    "agent.browser_provider",
    "agent.context_engine",
    "agent.context_references",
    "agent.credential_pool",
    "agent.credential_pool_plugin:external_process_pool_key",
    "agent.delegation_backends",
    "agent.delegation_provider",
    "agent.image_gen_provider",
    "agent.memory_manager",
    "agent.memory_provider",
    "agent.plugin_llm",
    "agent.runtime_cwd:resolve_agent_cwd",
    "agent.secret_scope",
    "agent.secret_sources.base",
    "agent.subagent_lifecycle",
    "agent.terminal_env_provider",
    "agent.transcription_provider",
    "agent.transports",
    "agent.transports.chat_completions",
    "agent.tts_provider",
    "agent.usage_pricing:CostResult",
    "agent.vault_backends.base:LoginBackend",
    "agent.vault_store:VaultItemMeta",
    "agent.video_gen_provider",
    "agent.web_search_provider",
    "agent.aux_accounting:main_endpoint_pricing_key",
    "agent.bounded_response:read_streaming_error_body",
    "agent.file_safety:get_read_block_error",
    "agent.file_safety:get_write_denied_error",
    "agent.file_safety:is_write_denied",
    "agent.file_safety:raise_if_read_blocked",
    "agent.gemini_model_family",
    "agent.gemini_urls",
    "agent.output_budget_timeout",
    "agent.process_bootstrap:build_keepalive_http_client",
    "agent.reasoning_effort:bare_gemini_model_id",
    "agent.reasoning_effort:clamp_effort",
    "agent.reasoning_effort:gemini_thinking_config",
    "agent.reasoning_effort:gemini_top_thinking_level",
    "agent.retry_utils:parse_retry_after_seconds",
    "agent.redact:redact_sensitive_text",
    "agent.ssl_verify:resolve_httpx_verify",
    "cli",
    "cron.execution_identity",
    "cron.plugin_api",
    "gateway.approval_actor:approval_is_list_only",
    "gateway.approval_actor:approval_refusal",
    "gateway.approval_actor:clarify_refusal",
    "gateway.approval_actor:picker_refusal",
    "gateway.approval_actor:refusal_text",
    "gateway.approval_actor:slash_confirm_refusal",
    "gateway.approval_actor:update_prompt_refusal",
    "gateway.config",
    "gateway.platform_registry",
    "gateway.platforms._http_client_limits:platform_httpx_limits",
    "gateway.platforms._shared",
    "gateway.platforms.access_policy_mixin:OwnAccessPolicyMixin",
    "gateway.platforms.base",
    "gateway.platforms.event",
    "gateway.platforms.helpers",
    "gateway.platforms.session_model:SessionModelPickerProvider",
    "gateway.platforms.session_model:SessionModelSettings",
    "gateway.response_filters:is_autonomous_silence_response",
    "gateway.response_filters:is_intentional_silence_response",
    "gateway.response_filters:strip_trailing_silence_marker",
    "gateway.session_context:get_session_env",
    "gateway.status",
    "hermes_cli.auth:default_httpx_verify",
    "hermes_cli.auth:get_provider_auth_state",
    "hermes_cli.auth:nous_portal_base_url",
    "hermes_cli.auth:resolve_external_process_provider_credentials",
    "hermes_cli.auth:resolve_nous_access_token",
    "hermes_cli.auth_constants:AuthError",
    "hermes_cli.auth_model_picker:prompt_model_selection",
    "hermes_cli.auth_oauth_pkce_plugin",
    "hermes_cli.auth_xai:has_xai_credentials",
    "hermes_cli.auth_xai:resolve_xai_http_credentials",
    "hermes_cli.auth_zai_kimi:detect_cached_zai_base_url",
    "hermes_cli.chat_launch:hermes_command",
    "hermes_cli.chat_launch:print_exit_summary",
    "hermes_cli.cli_output",
    "hermes_cli.config",
    "hermes_cli.config_effective:load_root_config",
    "hermes_cli.config_effective:RootConfigUnavailable",
    "hermes_cli.config_providers:get_custom_provider_tls_settings",
    "hermes_cli.dashboard_auth",
    "hermes_cli.gateway_chat:shell_client_env",
    "hermes_cli.gateway_setup_wizard:confirm_reconfigure",
    "hermes_cli.gateway_setup_wizard:offer_home_channel",
    "hermes_cli.gateway_setup_wizard:print_setup_header",
    "hermes_cli.gateway_setup_wizard:prompt_csv",
    "hermes_cli.gateway_setup_wizard:save_env_values",
    "hermes_cli.model_setup",
    "hermes_cli.platform_actions",
    "hermes_cli.plugin_events",
    "hermes_cli.plugin_provider_requests",
    "hermes_cli.plugin_session:fork_origin",
    "hermes_cli.plugin_session:in_delegated_child",
    "hermes_cli.plugin_session:session_client",
    "hermes_cli.plugin_session:session_source",
    "hermes_cli.plugin_session:session_viewers",
    "hermes_cli.plugin_session:turn_client",
    "hermes_cli.plugin_session:turn_origin",
    "hermes_cli.plugins:PluginContext",
    "hermes_cli.plugins_ledger:PluginRegistration",
    "hermes_cli.plugins_state:PluginState",
    "hermes_cli.profiles_run_elsewhere:clear_profile_run_elsewhere",
    "hermes_cli.profiles_run_elsewhere:mark_profile_run_elsewhere",
    "hermes_cli.profiles_run_elsewhere:run_elsewhere",
    "hermes_cli.session_worktree:create",
    "hermes_cli.session_worktree:finish",
    "hermes_cli.session_worktree:restore",
    "hermes_cli.setup:prompt",
    "hermes_cli.setup:prompt_choice",
    "hermes_cli.setup:prompt_yes_no",
    "hermes_cli.urllib_security:open_credentialed_url",
    "hermes_cli.version_info:hermes_user_agent",
    "hermes_constants",
    "hermes_dir_acl:make_user_dir",
    "hermes_platform",
    "hermes_state:AsyncSessionDB",
    "hermes_state:DEFAULT_DB_PATH",
    "hermes_state:DeletedWalGenerationError",
    "hermes_state:SessionCompressionInProgressError",
    "hermes_state:SessionDB",
    "hermes_state:SessionExportTooLargeError",
    "hermes_state:SessionResumeTooLargeError",
    "hermes_state:StateDbCorruptError",
    "hermes_state:StateDbReplacedError",
    "hermes_state:WriterMutexTimeout",
    "hermes_state:apply_database_pragmas",
    "hermes_state:apply_wal_with_fallback",
    "hermes_state:classify_persistence_error",
    "hermes_state:divert_session_transcript_jsonl",
    "hermes_state:format_session_db_unavailable",
    "hermes_state:get_hermes_home",
    "hermes_state:get_last_init_error",
    "hermes_state:holder_pid_checkable",
    "hermes_state:is_malformed_db_error",
    "hermes_state:is_sqlite_lock_error",
    "hermes_state:maintain_after_commit",
    "hermes_state:make_user_dir",
    "hermes_state:mkdir_under_hermes_home",
    "hermes_state:note_read_pool_exhausted",
    "hermes_state:preflight_db_writability",
    "hermes_state:read_only_db_uri",
    "hermes_state:resolved_max_export_messages",
    "hermes_state:resolved_max_resume_messages",
    "hermes_state:storage_corrupt_reason",
    "hermes_state:storage_state",
    "hermes_state:write_site",
    "hermes_state:writer_mutex_until",
    "hermes_state_registry:acquire",
    "hermes_state_registry:release",
    "hermes_state_registry:release_or_close",
    "hermes_time:deadline_clock",
    "hermes_yaml:safe_dump",
    "hermes_yaml:safe_load",
    "persistence",
    "persistence.conversation.messages",
    "persistence.conversation.search",
    "persistence.conversation.sessions",
    "persistence.housekeeping.maintenance",
    "persistence.housekeeping.state_meta",
    "persistence_assembly",
    "plugins.memory.config_schema",
    "plugins.plugin_storage",
    "plugins.plugin_utils",
    "pm",
    "process_identity:holder_pid_checkable",
    "providers",
    "providers.base",
    "session_rescue:divert_session_transcript_jsonl",
    "sqlite_support:apply_database_pragmas",
    "sqlite_support:apply_wal_with_fallback",
    "sqlite_support:preflight_db_writability",
    "sqlite_support:read_only_db_uri",
    "storage_errors:classify_persistence_error",
    "storage_errors:is_malformed_db_error",
    "storage_errors:is_sqlite_lock_error",
    "storage_limits:resolved_max_export_messages",
    "storage_limits:resolved_max_resume_messages",
    "storage_user_copy:format_session_db_unavailable",
    "storage_user_copy:get_last_init_error",
    "tools.approval:resolve_gateway_approval",
    "tools.approval:resolve_gateway_approval_card",
    "tools.browser_supervisor",
    "tools.browser_supervisor_capture",
    "tools.clarify_gateway:SKIPPED",
    "tools.clarify_gateway:get_pending",
    "tools.clarify_gateway:mark_awaiting_text",
    "tools.clarify_gateway:resolve_gateway_clarify",
    "tools.computer_use.backend",
    "tools.environments:BaseEnvironment",
    "tools.environments.base:BaseEnvironment",
    "tools.registry",
    "tools.schema_sanitizer:normalize_type_array",
    "tools.skills_sync:dir_hash",
    "tools.skills_tool:find_all_skills",
    "tools.skills_tool:locate_skill",
    "tools.skills_tool:skill_lookup_path_error",
    "tools.skills_tool:skill_search_dirs",
    "tools.skills_tool:sort_skills",
    "tools.skill_usage:read_skill_name",
    "tools.url_safety:create_ssrf_safe_async_client",
    "tools.url_safety:create_ssrf_safe_client",
    "tools.url_safety:is_safe_url",
    "utils:atomic_json_write",
    "utils:read_json_or_empty",
];

const CORE_PRIVATE_METHODS: &[&str] = &[
    "_acquire_path_permit",
    "_append_messages_in_transaction",
    "_apply_claimed_batch",
    "_execute_write",
    "_evict_cached_agent",
    "_evict_one_idle_read_conn",
    "_fts_index_is_misaligned_source",
    "_get_read_conn",
    "_get_session_rich_row",
    "_insert_message_rows",
    "_insert_row",
    "_migrate_misaligned_fts_source",
    "_open_writer",
    "_open_writer_conn",
    "_read_all",
    "_read_ctx",
    "_read_one",
    "_read_rows",
    "_rebuild_fts_indexes",
    "_refresh",
    "_remove_session_files",
    "_row_to_message_dict",
    "_search_messages_impl",
    "_set_session_title",
    "_store_system_prompt",
    "_write_generation",
    "_write_sql",
];

const CORE_HANDLE_RECEIVERS: &[&str] = &[
    "db",
    "runner",
    "manager",
    "mgr",
    "state_db",
    "session_db",
    "store",
    "registry",
    "plugin_manager",
];

fn is_core_top(name: &str) -> bool {
    HERMES_TOP_LEVEL.contains(&name)
}

fn is_public_import(module: &str, name: &str) -> bool {
    let target = if name.is_empty() {
        module.to_owned()
    } else {
        format!("{module}.{name}")
    };
    let _ = &target;
    for entry in PUBLIC_API {
        if let Some((mod_name, only)) = entry.split_once(':') {
            if mod_name == module && only == name {
                return true;
            }
        } else if *entry == module && (name.is_empty() || !name.starts_with('_')) {
            return true;
        }
    }
    false
}

fn python_files(plugin_dir: &Path) -> Vec<(PathBuf, String)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(PathBuf, String)>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        children.sort();
        for child in children {
            let Some(name) = child.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if child.is_symlink() {
                continue;
            }
            if child.is_dir() {
                if !SKIP_DIRS.contains(&name) {
                    walk(base, &child, out);
                }
                continue;
            }
            if !child.is_file() || child.extension().is_none_or(|ext| ext != "py") {
                continue;
            }
            if name.starts_with("test_") || name.ends_with("_test.py") || name == "conftest.py" {
                continue;
            }
            let relative = child
                .strip_prefix(base)
                .unwrap_or(&child)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((child, relative));
        }
    }
    let mut out = Vec::new();
    walk(plugin_dir, plugin_dir, &mut out);
    out
}

fn local_module_names(files: &[(PathBuf, String)]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for (_, relative) in files {
        let without_ext = relative.strip_suffix(".py").unwrap_or(relative);
        let mut parts: Vec<&str> = without_ext.split('/').collect();
        if parts.last().is_some_and(|part| *part == "__init__") {
            parts.pop();
        }
        for start in 0..parts.len() {
            for end in (start + 1)..=parts.len() {
                names.insert(parts[start..end].join("."));
            }
        }
        if let Some(stem) = parts.last() {
            names.insert((*stem).to_owned());
        }
    }
    names
}

fn strip_comment(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    for (index, byte) in bytes.iter().enumerate() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == active {
                quote = None;
            }
            continue;
        }
        match byte {
            b'"' | b'\'' => quote = Some(*byte),
            b'#' => return line[..index].to_owned(),
            _ => {}
        }
    }
    line.to_owned()
}

/// Join Python logical lines inside parentheses/brackets so multiline imports and calls parse.
fn logical_lines(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut buffer = String::new();
    let mut start_line = 0usize;
    let mut depth = 0i32;
    for (index, raw) in text.lines().enumerate() {
        let line_no = index + 1;
        let stripped = strip_comment(raw);
        let trimmed = stripped.trim();
        if trimmed.is_empty() && depth == 0 {
            continue;
        }
        if depth == 0 {
            start_line = line_no;
            buffer.clear();
        } else {
            buffer.push(' ');
        }
        buffer.push_str(trimmed);
        let mut quote: Option<char> = None;
        let mut escaped = false;
        for ch in trimmed.chars() {
            if let Some(active) = quote {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == active {
                    quote = None;
                }
                continue;
            }
            match ch {
                '"' | '\'' => quote = Some(ch),
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                _ => {}
            }
        }
        if depth <= 0 {
            depth = 0;
            out.push((start_line, buffer.trim().to_owned()));
        }
    }
    if !buffer.trim().is_empty() {
        out.push((start_line, buffer.trim().to_owned()));
    }
    out
}

#[derive(Clone, Debug)]
struct ImportSite {
    rel: String,
    line: usize,
    module: String,
    name: String,
}

fn split_import_names(raw: &str) -> Vec<(String, Option<String>)> {
    let raw = raw.trim().trim_start_matches('(').trim_end_matches(')');
    raw.split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .filter_map(|part| {
            if let Some((name, alias)) = part.split_once(" as ") {
                Some((name.trim().to_owned(), Some(alias.trim().to_owned())))
            } else {
                Some((part.to_owned(), None))
            }
        })
        .collect()
}

fn import_sites(rel: &str, text: &str) -> Vec<ImportSite> {
    let mut sites = Vec::new();
    let import_module_re =
        Regex::new(r#"(?:\bimportlib\.)?\bimport_module\(\s*["']([A-Za-z_][A-Za-z0-9_.]*)["']"#)
            .expect("import_module regex");
    for (line_no, logical) in logical_lines(text) {
        if logical.starts_with("if TYPE_CHECKING:")
            || logical.starts_with("if typing.TYPE_CHECKING:")
        {
            continue;
        }
        if let Some(rest) = logical.strip_prefix("import ") {
            for (module, alias) in split_import_names(rest) {
                if !module.contains(' ') {
                    sites.push(ImportSite {
                        rel: rel.to_owned(),
                        line: line_no,
                        module,
                        name: alias.unwrap_or_default(),
                    });
                }
            }
            continue;
        }
        if let Some(rest) = logical.strip_prefix("from ") {
            let Some((module, names)) = rest.split_once(" import ") else {
                continue;
            };
            let module = module.trim();
            if module.starts_with('.') || module.is_empty() {
                continue;
            }
            for (name, _alias) in split_import_names(names) {
                sites.push(ImportSite {
                    rel: rel.to_owned(),
                    line: line_no,
                    module: module.to_owned(),
                    name,
                });
            }
            continue;
        }
        for capture in import_module_re.captures_iter(&logical) {
            if let Some(module) = capture.get(1) {
                sites.push(ImportSite {
                    rel: rel.to_owned(),
                    line: line_no,
                    module: module.as_str().to_owned(),
                    name: String::new(),
                });
            }
        }
    }
    sites
}

fn type_checking_skipped_lines(text: &str) -> BTreeSet<usize> {
    let mut skipped = BTreeSet::new();
    let mut base_indent: Option<usize> = None;
    for (index, raw) in text.lines().enumerate() {
        let trimmed = raw.trim();
        let indent = raw.len() - raw.trim_start().len();
        if let Some(base) = base_indent {
            if !trimmed.is_empty() && indent <= base {
                base_indent = None;
            } else {
                skipped.insert(index + 1);
                continue;
            }
        }
        if trimmed.starts_with("if TYPE_CHECKING:")
            || trimmed.starts_with("if typing.TYPE_CHECKING:")
        {
            base_indent = Some(indent);
            skipped.insert(index + 1);
        }
    }
    skipped
}

fn is_own_module_path(module: &str, local: &BTreeSet<String>) -> bool {
    if is_public_import(module, "") {
        return false;
    }
    let parts: Vec<&str> = module.split('.').collect();
    (1..parts.len()).any(|start| local.contains(&parts[start..].join(".")))
}

fn is_hermes_import(module: &str, _name: &str, local: &BTreeSet<String>) -> bool {
    let top = module.split('.').next().unwrap_or_default();
    is_core_top(top) && !local.contains(module) && !is_own_module_path(module, local)
}

fn is_private_target(module: &str, name: &str, local: &BTreeSet<String>) -> bool {
    is_hermes_import(module, name, local) && !is_public_import(module, name)
}

fn private_import_findings_with_files(
    files: &[(PathBuf, String)],
    local: &BTreeSet<String>,
) -> Vec<String> {
    let mut found: Vec<(String, usize, String, String)> = Vec::new();
    for (path, relative) in files {
        if relative.split('/').any(|part| part.starts_with('.')) {
            continue;
        }
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        let skipped = type_checking_skipped_lines(&text);
        for site in import_sites(relative, &text) {
            if skipped.contains(&site.line) {
                continue;
            }
            if is_private_target(&site.module, &site.name, local) {
                let target = if site.name.is_empty() {
                    site.module.clone()
                } else {
                    format!("{}.{}", site.module, site.name)
                };
                found.push((site.rel, site.line, target, site.module));
            }
        }
    }
    found.sort();
    let mut seen_modules = BTreeSet::new();
    let mut first = Vec::new();
    let mut rest = Vec::new();
    for site in found {
        if seen_modules.insert(site.3.clone()) {
            first.push(site);
        } else {
            rest.push(site);
        }
    }
    first.extend(rest);
    first
        .into_iter()
        .map(|(rel, line, target, _)| format!("{rel}:{line} {target}"))
        .collect()
}

fn own_defined_names(files: &[(PathBuf, String)]) -> BTreeSet<String> {
    let mut own = BTreeSet::new();
    let def_re = Regex::new(r"^\s*(?:async\s+)?(?:def|class)\s+([A-Za-z_][A-Za-z0-9_]*)")
        .expect("def regex");
    let assign_re =
        Regex::new(r"^\s*([A-Za-z_][A-Za-z0-9_]*)\s*[+\-*/]?=\s*[^=]").expect("assign regex");
    for (path, _) in files {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        for line in text.lines() {
            if let Some(capture) = def_re.captures(line)
                && let Some(name) = capture.get(1)
            {
                own.insert(name.as_str().to_owned());
            }
            if let Some(capture) = assign_re.captures(line)
                && let Some(name) = capture.get(1)
            {
                own.insert(name.as_str().to_owned());
            }
        }
    }
    own
}

fn private_attribute_findings_with_files(files: &[(PathBuf, String)]) -> Vec<String> {
    let own = own_defined_names(files);
    let mut found = BTreeSet::new();
    for (path, relative) in files {
        if relative.split('/').any(|part| part.starts_with('.')) {
            continue;
        }
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        let regex =
            Regex::new(r"\b([A-Za-z_][A-Za-z0-9_]*)\.(_[A-Za-z0-9_]+)\b").expect("attr regex");
        for (index, raw) in text.lines().enumerate() {
            let line = strip_comment(raw);
            let trimmed = line.trim();
            if trimmed.starts_with("def ")
                || trimmed.starts_with("async def ")
                || trimmed.starts_with("class ")
            {
                continue;
            }
            for capture in regex.captures_iter(&line) {
                let receiver = capture.get(1).map(|m| m.as_str()).unwrap_or_default();
                let method = capture.get(2).map(|m| m.as_str()).unwrap_or_default();
                if matches!(receiver, "self" | "cls") {
                    continue;
                }
                if own.contains(method) {
                    continue;
                }
                let curated = CORE_PRIVATE_METHODS.contains(&method);
                let handle = CORE_HANDLE_RECEIVERS.contains(&receiver) && !method.starts_with("__");
                if curated || handle {
                    found.insert((relative.clone(), index + 1, format!("{receiver}.{method}")));
                }
            }
        }
    }
    found
        .into_iter()
        .map(|(rel, line, expr)| format!("{rel}:{line} {expr}"))
        .collect()
}

/// Warnings (never failures) for private core imports and private core handle method calls.
pub(crate) fn private_import_warnings(plugin_dir: &Path) -> Vec<String> {
    let files = python_files(plugin_dir);
    let local = local_module_names(&files);
    let mut warnings = Vec::new();
    let imports = private_import_findings_with_files(&files, &local);
    if !imports.is_empty() {
        let shown = imports
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        let more = if imports.len() > 10 {
            format!("; and {} more", imports.len() - 10)
        } else {
            String::new()
        };
        warnings.push(format!(
            "private core imports (catalog rule 9: public surfaces only; these can break on any release): {shown}{more}. Use ctx.* / documented plugin APIs, or open an issue for the seam you need."
        ));
    }
    let attributes = private_attribute_findings_with_files(&files);
    if !attributes.is_empty() {
        let shown = attributes
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        let more = if attributes.len() > 10 {
            format!("; and {} more", attributes.len() - 10)
        } else {
            String::new()
        };
        warnings.push(format!(
            "private core attribute access (catalog rule 9: public surfaces only; these can break on any release): {shown}{more}. Use ctx.* / documented plugin APIs, or open an issue for the seam you need."
        ));
    }
    warnings
}

fn dotted_tail(expr: &str) -> String {
    let mut out = String::new();
    let mut chars = expr.chars().peekable();
    while let Some(ch) = chars.peek().copied() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
            out.push(ch);
            chars.next();
        } else {
            break;
        }
    }
    out.trim_matches('.').to_owned()
}

fn render_chain(expr: &str) -> String {
    let bracket = Regex::new(r"\[[^\]]*\]").expect("bracket regex");
    bracket.replace_all(expr.trim(), "[...]").into_owned()
}

fn has_private_segment(expr: &str) -> bool {
    let re = Regex::new(r"\.([A-Za-z_][A-Za-z0-9_]*)").expect("segment regex");
    re.captures_iter(expr)
        .any(|capture| capture.get(1).is_some_and(|m| m.as_str().starts_with('_')))
}

fn expr_is_core(
    expr: &str,
    tainted: &BTreeSet<String>,
    core_returners: &BTreeSet<String>,
    include_calls: bool,
) -> bool {
    let expr = expr.trim();
    if expr.is_empty() {
        return false;
    }
    // Tuples/lists: any element core.
    if (expr.starts_with('(') || expr.starts_with('[')) && expr.ends_with(')')
        || expr.starts_with('[') && expr.ends_with(']')
    {
        let inner = &expr[1..expr.len() - 1];
        if inner.split(',').count() > 1 {
            return inner
                .split(',')
                .any(|part| expr_is_core(part, tainted, core_returners, include_calls));
        }
    }
    let call_import = Regex::new(
        r#"^(?:[A-Za-z_][A-Za-z0-9_]*\.)?(?:import_module|__import__)\(\s*["']([A-Za-z_][A-Za-z0-9_.]*)["']"#,
    )
    .expect("import call regex");
    if let Some(capture) = call_import.captures(expr)
        && let Some(module) = capture.get(1)
    {
        return is_core_top(module.as_str().split('.').next().unwrap_or_default());
    }
    let sys_modules =
        Regex::new(r#"^sys\.modules(?:\.get)?[\[(]\s*["']([A-Za-z_][A-Za-z0-9_.]*)["']"#)
            .expect("sys.modules regex");
    if let Some(capture) = sys_modules.captures(expr)
        && let Some(module) = capture.get(1)
    {
        return is_core_top(module.as_str().split('.').next().unwrap_or_default());
    }
    if let Some(rest) = expr.strip_prefix("getattr(") {
        let first = rest.split(',').next().unwrap_or_default();
        return expr_is_core(first, tainted, core_returners, include_calls);
    }
    let dotted = dotted_tail(expr);
    if dotted.is_empty() {
        return false;
    }
    let root = dotted.split('.').next().unwrap_or_default();
    if tainted.contains(root) || tainted.contains(&dotted) {
        if dotted.contains('.') || expr.contains('[') || expr.contains('(') || expr == dotted {
            if expr.contains('(') && !include_calls {
                // A call on a tainted core function is core only when derived taint is requested
                // or when the call targets a known plugin helper returning core (handled below).
                let before = expr.split('(').next().unwrap_or(expr).trim();
                let name = before.rsplit('.').next().unwrap_or(before);
                if core_returners.contains(name) || core_returners.contains(before) {
                    return true;
                }
                // Attribute access on a core object is still core even if followed by indexing.
                if !before.contains('.') {
                    return false;
                }
                return true;
            }
            return true;
        }
    }
    if expr.contains('(') {
        let before = expr.split('(').next().unwrap_or(expr).trim();
        let name = before.rsplit('.').next().unwrap_or(before);
        if core_returners.contains(name) || core_returners.contains(before) {
            return true;
        }
        // Member call on a tainted core object (include_calls controls functions, not methods).
        let receiver = before.rsplit_once('.').map(|(left, _)| left).unwrap_or("");
        if !receiver.is_empty() && expr_is_core(receiver, tainted, core_returners, include_calls) {
            return true;
        }
    }
    false
}

fn parse_call_args(expr: &str) -> Vec<String> {
    let Some(open) = expr.find('(') else {
        return Vec::new();
    };
    let Some(close) = expr.rfind(')') else {
        return Vec::new();
    };
    if close <= open {
        return Vec::new();
    }
    let inner = &expr[open + 1..close];
    let mut args = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut current = String::new();
    for ch in inner.chars() {
        if let Some(active) = quote {
            current.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == active {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                current.push(ch);
            }
            '(' | '[' | '{' => {
                depth += 1;
                current.push(ch);
            }
            ')' | ']' | '}' => {
                depth -= 1;
                current.push(ch);
            }
            ',' if depth == 0 => {
                args.push(current.trim().to_owned());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        args.push(current.trim().to_owned());
    }
    args
}

fn call_name(expr: &str) -> String {
    let before = expr.split('(').next().unwrap_or(expr).trim();
    if let Some((receiver, method)) = before.rsplit_once('.') {
        if receiver
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '.')
        {
            return format!("{receiver}.{method}");
        }
        return method.to_owned();
    }
    before.to_owned()
}

fn parse_params(header: &str) -> Vec<String> {
    let Some(open) = header.find('(') else {
        return Vec::new();
    };
    let Some(close) = header.rfind(')') else {
        return Vec::new();
    };
    header[open + 1..close]
        .split(',')
        .filter_map(|part| {
            let name = part
                .trim()
                .trim_start_matches('*')
                .split([':', '='])
                .next()?
                .trim();
            (!name.is_empty()).then(|| name.to_owned())
        })
        .collect()
}

struct HelperSummary {
    /// Function/method name -> parameter index (0-based excluding `self`/`cls`) that is patched.
    param_patchers: BTreeMap<String, BTreeSet<usize>>,
    param_mutators: BTreeMap<String, BTreeSet<usize>>,
    core_returners: BTreeSet<String>,
}

const MUTATORS: [&str; 11] = [
    "append",
    "extend",
    "insert",
    "remove",
    "pop",
    "clear",
    "update",
    "setdefault",
    "add",
    "discard",
    "popitem",
];

fn nearest_enclosing_is_class(lines: &[&str], index: usize, indent: usize) -> bool {
    let mut cursor = index;
    while cursor > 0 {
        cursor -= 1;
        let line = lines[cursor];
        if line.trim().is_empty() || line.trim_start().starts_with('@') {
            continue;
        }
        let line_indent = line.len() - line.trim_start().len();
        if line_indent >= indent {
            continue;
        }
        return line.trim_start().starts_with("class ");
    }
    false
}

fn analyse_helpers(files: &[(PathBuf, String)]) -> HelperSummary {
    let def_re =
        Regex::new(r"^(?:async\s+)?def\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(").expect("def parse regex");
    let mut summary = HelperSummary {
        param_patchers: BTreeMap::new(),
        param_mutators: BTreeMap::new(),
        core_returners: BTreeSet::new(),
    };
    struct FuncBody {
        name: String,
        params: Vec<String>,
        lines: Vec<String>,
    }
    let mut funcs: Vec<FuncBody> = Vec::new();
    for (path, _) in files {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        let all_lines: Vec<&str> = text.lines().collect();
        for (index, raw) in all_lines.iter().enumerate() {
            let indent = raw.len() - raw.trim_start().len();
            let trimmed = raw.trim();
            let Some(capture) = def_re.captures(trimmed) else {
                continue;
            };
            let name = capture
                .get(1)
                .map(|m| m.as_str())
                .unwrap_or_default()
                .to_owned();
            let mut params = parse_params(trimmed);
            let is_method = nearest_enclosing_is_class(&all_lines, index, indent);
            if is_method && params.first().is_some_and(|p| p == "self" || p == "cls") {
                params.remove(0);
            }
            let mut body = Vec::new();
            for later in &all_lines[index + 1..] {
                if later.trim().is_empty() {
                    continue;
                }
                let later_indent = later.len() - later.trim_start().len();
                if later_indent <= indent {
                    break;
                }
                body.push(later.trim().to_owned());
            }
            funcs.push(FuncBody {
                name,
                params,
                lines: body,
            });
        }
    }
    for func in &funcs {
        for (index, param) in func.params.iter().enumerate() {
            let mut patches = false;
            let mut mutates = false;
            for line in &func.lines {
                let clean = strip_comment(line);
                let setattr = Regex::new(&format!(
                    r"\b(?:setattr|delattr)\(\s*{}\b",
                    regex::escape(param)
                ))
                .expect("setattr param regex");
                if setattr.is_match(&clean) {
                    patches = true;
                }
                let attr_assign = Regex::new(&format!(
                    r"\b{}\.[A-Za-z_][A-Za-z0-9_]*\s*(?:\[[^\]]*\])?\s*[+\-*/]?=\s*[^=]",
                    regex::escape(param)
                ))
                .expect("attr assign regex");
                if attr_assign.is_match(&clean) {
                    patches = true;
                }
                if MUTATORS
                    .iter()
                    .any(|method| clean.contains(&format!(".{method}(")))
                    && clean.contains(&format!("{param}._"))
                {
                    mutates = true;
                }
            }
            if patches {
                summary
                    .param_patchers
                    .entry(func.name.clone())
                    .or_default()
                    .insert(index);
            }
            if mutates {
                summary
                    .param_mutators
                    .entry(func.name.clone())
                    .or_default()
                    .insert(index);
            }
            // Return of a core value: import_module/__import__, a parameter, or a param attribute.
            for line in &func.lines {
                let clean = strip_comment(line);
                if let Some(rest) = clean.strip_prefix("return ") {
                    let rest = rest.trim();
                    if rest.contains("import_module(")
                        || rest.contains("__import__(")
                        || rest == param
                        || rest.starts_with(&format!("{param}."))
                        || rest == "sys.modules.get"
                        || expr_is_core(rest, &BTreeSet::new(), &summary.core_returners, true)
                    {
                        summary.core_returners.insert(func.name.clone());
                    }
                }
            }
        }
    }
    // Fixed point for helper callers returning core values.
    for _ in 0..4 {
        let before = summary.core_returners.len();
        for func in &funcs {
            for line in &func.lines {
                let clean = strip_comment(line);
                if let Some(rest) = clean.strip_prefix("return ")
                    && expr_is_core(rest.trim(), &BTreeSet::new(), &summary.core_returners, true)
                {
                    summary.core_returners.insert(func.name.clone());
                }
            }
        }
        if summary.core_returners.len() == before {
            break;
        }
    }
    // Relative imports relaying a core-returning helper under an alias.
    for (path, _) in files {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        for line in text.lines() {
            let clean = strip_comment(line).trim().to_owned();
            let Some(rest) = clean.strip_prefix("from .") else {
                continue;
            };
            let Some((_module, names)) = rest.split_once(" import ") else {
                continue;
            };
            for (name, alias) in split_import_names(names) {
                if summary.core_returners.contains(&name) {
                    if let Some(alias) = alias {
                        summary.core_returners.insert(alias);
                    } else {
                        summary.core_returners.insert(name);
                    }
                }
            }
        }
    }
    summary
}

fn core_module_arg(expr: &str) -> Option<String> {
    let trimmed = expr.trim().trim_start_matches(['"', '\'']);
    let module: String = trimmed
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '.')
        .collect();
    let top = module.split('.').next().unwrap_or_default();
    is_core_top(top).then_some(module)
}

fn core_override_findings_inner(plugin_dir: &Path) -> Vec<String> {
    let files = python_files(plugin_dir);
    let local = local_module_names(&files);
    let helpers = analyse_helpers(&files);
    let mut findings: BTreeSet<(String, usize, String)> = BTreeSet::new();
    for (path, relative) in &files {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        // Scope stack: (indent, is_function, local plain/derived taints, globals declared)
        struct Scope {
            indent: usize,
            plain: BTreeSet<String>,
            derived: BTreeSet<String>,
            globals: BTreeSet<String>,
            nonlocals: BTreeSet<String>,
            containers: BTreeSet<String>,
        }
        let mut module_plain = BTreeSet::new();
        let mut module_derived = BTreeSet::new();
        let mut scopes: Vec<Scope> = Vec::new();
        let def_re =
            Regex::new(r"^(?:async\s+)?def\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(").expect("def regex");
        let class_re = Regex::new(r"^class\s+[A-Za-z_][A-Za-z0-9_]*").expect("class regex");

        let handle_imports = |line: &str,
                              indented: bool,
                              module_plain: &mut BTreeSet<String>,
                              module_derived: &mut BTreeSet<String>,
                              scopes: &mut Vec<Scope>,
                              summary: &HelperSummary| {
            let add = |name: String,
                       module_plain: &mut BTreeSet<String>,
                       module_derived: &mut BTreeSet<String>,
                       scopes: &mut Vec<Scope>| {
                if indented {
                    if let Some(scope) = scopes.last_mut() {
                        if scope.globals.contains(&name) {
                            module_plain.insert(name.clone());
                            module_derived.insert(name.clone());
                        } else {
                            scope.plain.insert(name.clone());
                            scope.derived.insert(name);
                        }
                    }
                } else {
                    module_plain.insert(name.clone());
                    module_derived.insert(name);
                }
            };
            if let Some(rest) = line.strip_prefix("import ") {
                for (module, alias) in split_import_names(rest) {
                    let top = module.split('.').next().unwrap_or_default();
                    if is_core_top(top) && !local.contains(&module) {
                        let name = alias.unwrap_or_else(|| top.to_owned());
                        add(name, module_plain, module_derived, scopes);
                    }
                }
            } else if let Some(rest) = line.strip_prefix("from ") {
                let Some((module, names)) = rest.split_once(" import ") else {
                    return;
                };
                let module = module.trim();
                let top = module.split('.').next().unwrap_or_default();
                let relative_import = module.starts_with('.');
                if (is_core_top(top) && !local.contains(module)) || relative_import {
                    for (name, alias) in split_import_names(names) {
                        let bound = alias.unwrap_or_else(|| name.clone());
                        let core = is_core_top(top) && !local.contains(module);
                        let returns_core = summary.core_returners.contains(&name);
                        if core {
                            add(bound, module_plain, module_derived, scopes);
                        } else if relative_import && returns_core {
                            // Alias call returns core; keep it in derived's returner lookup.
                            add(bound, module_plain, module_derived, scopes);
                        }
                    }
                }
            }
        };

        for (index, raw) in text.lines().enumerate() {
            let line_no = index + 1;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let indent = raw.len() - raw.trim_start().len();
            // Pop scopes we've dedented out of.
            while scopes.last().is_some_and(|scope| indent <= scope.indent) {
                scopes.pop();
            }
            let clean = strip_comment(trimmed);
            let clean = clean.trim();
            if clean.is_empty() {
                continue;
            }
            if def_re.captures(clean).is_some() {
                let scope = Scope {
                    indent,
                    plain: BTreeSet::new(),
                    derived: BTreeSet::new(),
                    globals: BTreeSet::new(),
                    nonlocals: BTreeSet::new(),
                    containers: BTreeSet::new(),
                };
                // Annotation expressions execute in the enclosing scope (upstream scope tests).
                let header_rest = clean.split_once('(').map(|(_, rest)| rest).unwrap_or("");
                for setter in ["setattr", "delattr"] {
                    if let Some((_, after)) = header_rest.split_once(&format!("{setter}(")) {
                        let arg = after.split(',').next().unwrap_or("").trim();
                        if expr_is_core(arg, &module_plain, &helpers.core_returners, false) {
                            let target = dotted_tail(arg);
                            findings.insert((
                                relative.clone(),
                                line_no,
                                format!("{setter}({target}, ...)"),
                            ));
                        }
                    }
                }
                // Header defaults/annotations may assign/rebind too (bounded: only obvious setattr).
                scopes.push(scope);
                continue;
            }
            if class_re.is_match(clean) {
                continue;
            }
            if let Some(rest) = clean.strip_prefix("global ") {
                if let Some(scope) = scopes.last_mut() {
                    for name in rest.split(',').map(str::trim) {
                        scope.globals.insert(name.to_owned());
                    }
                }
                continue;
            }
            if let Some(rest) = clean.strip_prefix("nonlocal ") {
                if let Some(scope) = scopes.last_mut() {
                    for name in rest.split(',').map(str::trim) {
                        scope.nonlocals.insert(name.to_owned());
                    }
                }
                continue;
            }
            let indented = !scopes.is_empty();
            handle_imports(
                clean,
                indented,
                &mut module_plain,
                &mut module_derived,
                &mut scopes,
                &helpers,
            );
            let mut combinable_plain: BTreeSet<String> = module_plain.clone();
            let mut combinable_derived: BTreeSet<String> = module_derived.clone();
            let mut active_containers: BTreeSet<String> = BTreeSet::new();
            for scope in &scopes {
                combinable_plain.extend(scope.plain.iter().cloned());
                combinable_derived.extend(scope.derived.iter().cloned());
                active_containers.extend(scope.containers.iter().cloned());
            }

            // Assignment / deletion / annotation targets.
            let assign_re = Regex::new(
                r"^(.+?)\s*(?::\s*[^=]+)?\s*(?<op>\+=|-=|\*=|/=|//=|%=|\|=|&=|\^=|=)\s*(.+)$",
            )
            .expect("assign regex");
            let mut taint_target: Option<(String, String)> = None;
            if let Some(capture) = assign_re.captures(clean) {
                let target = capture
                    .get(1)
                    .map(|m| m.as_str().trim())
                    .unwrap_or_default();
                let value = capture
                    .get(3)
                    .map(|m| m.as_str().trim())
                    .unwrap_or_default();
                if value.starts_with('=') {
                    continue;
                }
                let targets: Vec<&str> = if target.starts_with('(') && target.ends_with(')') {
                    target[1..target.len() - 1]
                        .split(',')
                        .map(str::trim)
                        .collect()
                } else {
                    vec![target]
                };
                for target in targets {
                    if target.is_empty() || target.contains(' ') && !target.contains('[') {
                        continue;
                    }
                    let sub_base = target.split('[').next().unwrap_or(target).trim();
                    if let Some(inner) = target
                        .strip_prefix("sys.modules[")
                        .and_then(|rest| rest.split_once(']'))
                        .map(|(inner, _)| inner.trim().trim_matches(['"', '\'']))
                    {
                        if is_core_top(inner.split('.').next().unwrap_or_default()) {
                            findings.insert((
                                relative.clone(),
                                line_no,
                                format!("sys.modules[{inner:?}]"),
                            ));
                        }
                        continue;
                    }
                    if target.contains('[')
                        && has_private_segment(target)
                        && expr_is_core(
                            sub_base,
                            &combinable_derived,
                            &helpers.core_returners,
                            true,
                        )
                    {
                        findings.insert((relative.clone(), line_no, render_chain(target)));
                        continue;
                    }
                    if let Some((base_expr, _attr)) = sub_base.rsplit_once('.') {
                        if expr_is_core(
                            base_expr,
                            &combinable_plain,
                            &helpers.core_returners,
                            false,
                        ) {
                            findings.insert((relative.clone(), line_no, dotted_tail(sub_base)));
                        }
                    } else if target
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                    {
                        taint_target = Some((target.to_owned(), value.to_owned()));
                    }
                }
                // Deletion targets: `del core.attr`.
            } else if let Some(rest) = clean.strip_prefix("del ") {
                let target = rest.trim();
                let base = target.split('[').next().unwrap_or(target).trim();
                if let Some((base_expr, _)) = base.rsplit_once('.')
                    && expr_is_core(base_expr, &combinable_plain, &helpers.core_returners, false)
                {
                    findings.insert((relative.clone(), line_no, dotted_tail(base)));
                }
            }

            // Calls: setattr/delattr/patch/helper patchers/private mutators.
            if let Some((call_text, args)) = extract_calls(clean) {
                let name = call_name(&call_text);
                let short = name.rsplit('.').next().unwrap_or(&name);
                if (short == "setattr" || short == "delattr")
                    && let Some(first) = args.first()
                    && expr_is_core(first, &combinable_plain, &helpers.core_returners, false)
                {
                    let target = dotted_tail(first);
                    let target = if target.is_empty() {
                        "<core>".to_owned()
                    } else {
                        target
                    };
                    findings.insert((relative.clone(), line_no, format!("{short}({target}, ...)")));
                }
                if name.ends_with("patch.object")
                    && let Some(first) = args.first()
                    && expr_is_core(first, &combinable_plain, &helpers.core_returners, false)
                {
                    findings.insert((
                        relative.clone(),
                        line_no,
                        format!("patch.object({}, ...)", dotted_tail(first)),
                    ));
                }
                if short == "patch"
                    && let Some(first) = args.first()
                    && let Some(module) = core_module_arg(first)
                {
                    findings.insert((relative.clone(), line_no, format!("patch({module:?})")));
                }
                let pre_call = call_text.split('(').next().unwrap_or("").trim();
                let call_receiver = pre_call
                    .rsplit_once('.')
                    .map(|(receiver, _)| receiver.to_owned())
                    .unwrap_or_default();
                let receiver_is_container = !call_receiver.is_empty()
                    && (active_containers.contains(&call_receiver)
                        || matches!(
                            call_receiver.trim(),
                            "set()" | "dict()" | "list()" | "frozenset()" | "{}" | "[]"
                        )
                        || call_receiver.trim().starts_with('{')
                        || call_receiver.trim().starts_with('['));
                for (helper_name, indices) in &helpers.param_patchers {
                    if helper_name == short
                        && !receiver_is_container
                        && args.iter().enumerate().any(|(index, arg)| {
                            indices.contains(&index)
                                && expr_is_core(
                                    arg,
                                    &combinable_plain,
                                    &helpers.core_returners,
                                    false,
                                )
                        })
                    {
                        let index = *indices.iter().next().unwrap_or(&0);
                        let arg = args
                            .get(index)
                            .map(|value| dotted_tail(value))
                            .unwrap_or_default();
                        let rendered = name.replace("()", "");
                        findings.insert((
                            relative.clone(),
                            line_no,
                            format!(
                                "{rendered}({}, ...)",
                                if arg.is_empty() { "<core>" } else { &arg }
                            ),
                        ));
                    }
                }
                for (helper_name, indices) in &helpers.param_mutators {
                    if helper_name == short
                        && args.iter().enumerate().any(|(index, arg)| {
                            indices.contains(&index)
                                && expr_is_core(
                                    arg,
                                    &combinable_derived,
                                    &helpers.core_returners,
                                    true,
                                )
                        })
                    {
                        let index = *indices.iter().next().unwrap_or(&0);
                        let arg = args
                            .get(index)
                            .map(|value| dotted_tail(value))
                            .unwrap_or_default();
                        findings.insert((
                            relative.clone(),
                            line_no,
                            format!(
                                "{name}({}, ...)",
                                if arg.is_empty() { "<core>" } else { &arg }
                            ),
                        ));
                    }
                }
                // In-place private state mutations on a core object / core function result.
                for mutator in MUTATORS {
                    let pattern = format!(".{mutator}(");
                    let mut search_start = 0usize;
                    while let Some(offset) = clean[search_start..].find(&pattern) {
                        let pos = search_start + offset;
                        let receiver = &clean[..pos];
                        search_start = pos + pattern.len();
                        if receiver.trim().is_empty() || !has_private_segment(receiver) {
                            continue;
                        }
                        // Skip outer calls whose receiver already holds a mutator call.
                        if MUTATORS
                            .iter()
                            .any(|inner| receiver.contains(&format!(".{inner}(")))
                        {
                            continue;
                        }
                        if expr_is_core(
                            receiver,
                            &combinable_derived,
                            &helpers.core_returners,
                            true,
                        ) {
                            findings.insert((
                                relative.clone(),
                                line_no,
                                format!("{}.{}(...)", render_chain(receiver), mutator),
                            ));
                        }
                    }
                }
            }

            if let Some((target, value)) = taint_target {
                let container_value = matches!(
                    value.trim(),
                    "set()" | "dict()" | "list()" | "frozenset()" | "{}" | "[]"
                );
                if container_value {
                    if let Some(scope) = scopes.last_mut() {
                        scope.containers.insert(target.clone());
                    }
                } else if let Some(scope) = scopes.last_mut() {
                    scope.containers.remove(&target);
                }
                let plain_core =
                    expr_is_core(&value, &combinable_plain, &helpers.core_returners, false);
                let derived_core =
                    expr_is_core(&value, &combinable_derived, &helpers.core_returners, true);
                let is_global = scopes
                    .last()
                    .is_some_and(|scope| scope.globals.contains(&target));
                if is_global || scopes.is_empty() {
                    if plain_core {
                        module_plain.insert(target.clone());
                    }
                    if derived_core {
                        module_derived.insert(target.clone());
                    }
                }
                if let Some(scope) = scopes.last_mut() {
                    if plain_core {
                        scope.plain.insert(target.clone());
                    }
                    if derived_core {
                        scope.derived.insert(target);
                    }
                }
                // Attribute/subscript target on a core object may be a call-chain like
                // `get_plugin_manager()._hooks[:] = []`: detect base calls too.
            }
            let _ = &clean;
        }
    }
    findings
        .into_iter()
        .map(|(rel, line, target)| (rel, line, target))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|(rel, line, target)| format!("{target} ({rel}:{line})"))
        .collect()
}

/// Extract the first/outermost call expression from a stripped Python line when it looks like a
/// standalone call or assignment RHS (bounded to avoid declarations/imports).
fn extract_calls(line: &str) -> Option<(String, Vec<String>)> {
    let line = line.trim();
    if line.starts_with("def ")
        || line.starts_with("async def ")
        || line.starts_with("class ")
        || line.starts_with("import ")
        || line.starts_with("from ")
        || line.starts_with("return ")
        || line.starts_with("if ")
        || line.starts_with("for ")
        || line.starts_with("while ")
        || line.starts_with("with ")
        || line.starts_with("elif ")
        || line.starts_with("except ")
    {
        // Still inspect call expressions inside compound statements for annotations/headers
        // is handled separately; return a synthetic extraction over the whole line.
        let stripped = line
            .trim_start_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != ' ')
            .to_owned();
        if stripped.starts_with("if ") || stripped.starts_with("elif ") {
            let rest = stripped.split_once(' ').map(|(_, rest)| rest).unwrap_or("");
            if rest.contains("setattr(") || rest.contains("patch") || rest.contains("add(") {
                let expr = rest.trim();
                return Some((expr.to_owned(), parse_call_args(expr)));
            }
        }
        return None;
    }
    // Prefer the RHS of an assignment if the line contains one, else the line itself.
    let expr = line
        .split_once('=')
        .filter(|(left, _)| {
            !left.ends_with('=')
                && !left.ends_with('!')
                && !left.ends_with('<')
                && !left.ends_with('>')
        })
        .map(|(_, right)| right.trim())
        .unwrap_or(line);
    if !expr.contains('(') {
        return None;
    }
    Some((expr.to_owned(), parse_call_args(expr)))
}

/// `["<target> (<rel>:<line>)", ...]` for runtime rebinds of Hermes core in the plugin.
pub(crate) fn core_override_findings(plugin_dir: &Path) -> Vec<String> {
    core_override_findings_inner(plugin_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin(files: &[(&str, &str)]) -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        for (rel, text) in files {
            let path = temp.path().join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, text).unwrap();
        }
        temp
    }

    #[test]
    fn core_override_catches_assignment_alias_helper_and_private_state() {
        let temp = plugin(&[
            (
                "__init__.py",
                "import run_agent\nfrom .compat import server as gateway_server\ndef _wrap(cls, name, fn):\n    setattr(cls, name, fn)\ndef register(ctx):\n    run_agent.AIAgent.run_conversation = lambda *a, **k: None\n    _wrap(run_agent.AIAgent, '_x', print)\n    srv = gateway_server()\n    setattr(srv, 'handle_request', print)\n    import hermes_cli.models_catalog_static as m\n    m._PROVIDER_MODELS['x'] = ['y']\n",
            ),
            (
                "compat.py",
                "from importlib import import_module\ndef server():\n    return import_module('tui_gateway.server')\n",
            ),
        ]);
        let hits = core_override_findings(temp.path());
        assert_eq!(
            hits,
            vec![
                "run_agent.AIAgent.run_conversation (__init__.py:6)",
                "_wrap(run_agent.AIAgent, ...) (__init__.py:7)",
                "setattr(srv, ...) (__init__.py:9)",
                "m._PROVIDER_MODELS[...] (__init__.py:11)",
            ]
        );
    }

    #[test]
    fn core_override_catches_private_container_mutations_and_ignores_own_containers() {
        let bad = plugin(&[(
            "__init__.py",
            "from hermes_cli.plugins import get_plugin_manager\ndef _drop(registry):\n    registry._middleware.clear()\ndef register(ctx):\n    get_plugin_manager()._hooks['pre_llm_call'].append(print)\n    mgr = get_plugin_manager()\n    mgr._middleware.remove(print)\n    _drop(mgr)\n",
        )]);
        assert_eq!(
            core_override_findings(bad.path()),
            vec![
                "get_plugin_manager()._hooks[...].append(...) (__init__.py:5)",
                "mgr._middleware.remove(...) (__init__.py:7)",
                "_drop(mgr, ...) (__init__.py:8)",
            ]
        );
        let good = plugin(&[(
            "__init__.py",
            "from hermes_cli.config import load_config\n_CACHE = {}\ndef register(ctx):\n    _CACHE.setdefault('k', []).append(1)\n    cfg = load_config()\n    cfg.setdefault('plugins', {}).update({'x': 1})\n",
        )]);
        assert!(core_override_findings(good.path()).is_empty());
    }

    #[test]
    fn private_imports_warn_and_public_api_is_clean() {
        let temp = plugin(&[
            (
                "__init__.py",
                "from tools.tirith_security import ensure_installed\nfrom agent.memory_provider import MemoryProvider\nfrom hermes_state import SessionDB\n",
            ),
            (
                "lib/helper.py",
                "from hermes_cli.config import _private_helper\n",
            ),
        ]);
        let warnings = private_import_warnings(temp.path());
        let joined = warnings.join("\n");
        assert!(joined.contains("__init__.py:1 tools.tirith_security.ensure_installed"));
        assert!(joined.contains("lib/helper.py:1 hermes_cli.config._private_helper"));
        assert!(!joined.contains("MemoryProvider"));
        assert!(!joined.contains("SessionDB"));
    }
}
