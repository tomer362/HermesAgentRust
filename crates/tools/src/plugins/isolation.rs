//! Static plugin-host isolation audit (`hermes_cli/plugin_isolation_audit.py`).
//!
//! Answers "will this plugin run in the plugin host (`plugins.isolation: host`)?" without
//! importing plugin code. The bounded native port reads the plugin manifest and Python source
//! text (line-based, conservative static analysis instead of a Python AST) and flags the
//! cross-process hazards the host rejects: live-object `ctx` methods, monkeypatching Hermes
//! modules, direct registry mutation, streaming dashboard APIs, platform adapters and
//! model-provider `create_client` classes. Results are informational for `plugins validate`
//! (never a validation failure) just like upstream.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::Serialize;
use serde_json::Value;

use hermes_config::document as doc;

pub const VERDICT_HOST: &str = "host";
pub const VERDICT_IN_PROCESS: &str = "in_process";
pub const VERDICT_PORTABLE: &str = "portable";

const HERMES_PACKAGES: [&str; 27] = [
    "agent",
    "tools",
    "browser",
    "speech",
    "approval",
    "bots",
    "terminal_backends",
    "hermes_cli",
    "gateway",
    "cron",
    "providers",
    "plugins",
    "tui_gateway",
    "acp_adapter",
    "run_agent",
    "cli",
    "model_tools",
    "toolsets",
    "hermes_state",
    "hermes_constants",
    "hermes_logging",
    "hermes_time",
    "utils",
    "registration_lifecycle",
    "hermes_platform",
    "hermes_agent",
    "hermes_agent.compat",
];

const DIRECT_REGISTRY_CALLS: [(&str, &str); 4] = [
    ("tools.registry", "register"),
    ("tools.registry", "deregister"),
    ("gateway.platform_registry", "register"),
    ("providers", "register_provider"),
];

const UNSUPPORTED_CTX_METHODS: [(&str, &str); 13] = [
    (
        "register_login_backend",
        "browser-vault fills hold a server-local context manager",
    ),
    (
        "register_browser_page_backend",
        "browser-vault fill scripts carry credentials that stay in the Hermes process",
    ),
    (
        "register_platform",
        "platform adapters run on the gateway's event loop with native SDK clients",
    ),
    (
        "register_platform_handler",
        "the handler factory receives the platform's native SDK client",
    ),
    (
        "register_telegram_handler",
        "the handler factory receives the native Telegram Application",
    ),
    (
        "register_slack_action_handler",
        "the callback receives native slack_bolt ack/body objects",
    ),
    (
        "register_dashboard_auth_provider",
        "dashboard auth is owned by the launch process, not a profile",
    ),
    (
        "register_approval_transport",
        "approval transports hold the live approval request/response channel",
    ),
    (
        "post_message",
        "the returned handle is bound to the gateway's event loop and live adapter",
    ),
    (
        "apost_message",
        "the returned handle is bound to the gateway's event loop and live adapter",
    ),
    (
        "fork_session",
        "the returned handle tracks a fork thread of the live session agent in the Hermes process",
    ),
    (
        "post_card",
        "the card is admitted on the gateway's event loop into a session it owns",
    ),
    (
        "apost_card",
        "the card is admitted on the gateway's event loop into a session it owns",
    ),
];

const SKIPPED_CTX_METHODS: [(&str, &str); 1] = [(
    "register_cli_command",
    "`hermes <command>` subcommands are wired into the local CLI parser",
)];

const DEGRADED_HOOKS: [(&str, &str); 1] = [(
    "pre_gateway_dispatch",
    "receives the live gateway runner and session store",
)];

const MANIFEST_KIND_REASONS: [(&str, &str); 1] = [(
    "platform",
    "kind 'platform': gateway platform adapters run in the Hermes process",
)];

const STREAMING_MARKERS: [&str; 4] = [
    "StreamingResponse",
    "EventSourceResponse",
    ".websocket(",
    "WebSocket",
];

const SKIP_DIRS: [&str; 8] = [
    "tests",
    "test",
    ".git",
    "__pycache__",
    "node_modules",
    ".venv",
    "venv",
    "docs",
];

const MAX_FILES: usize = 4_000;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolationVerdict {
    Host,
    InProcess,
    Portable,
}

impl IsolationVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Host => VERDICT_HOST,
            Self::InProcess => VERDICT_IN_PROCESS,
            Self::Portable => VERDICT_PORTABLE,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct IsolationReport {
    pub verdict: IsolationVerdict,
    pub host_ready: bool,
    pub reasons: Vec<String>,
    pub notes: Vec<String>,
    pub ctx_methods: BTreeSet<String>,
}

impl IsolationReport {
    fn new(
        verdict: IsolationVerdict,
        reasons: Vec<String>,
        notes: Vec<String>,
        ctx_methods: BTreeSet<String>,
    ) -> Self {
        Self {
            verdict,
            host_ready: matches!(verdict, IsolationVerdict::Host | IsolationVerdict::Portable),
            reasons: dedupe(reasons),
            notes: dedupe(notes),
            ctx_methods,
        }
    }

    pub fn portable() -> Self {
        Self::new(
            IsolationVerdict::Portable,
            Vec::new(),
            Vec::new(),
            BTreeSet::new(),
        )
    }

    pub fn summary(&self) -> String {
        match self.verdict {
            IsolationVerdict::Portable => "portable plugin (no Python): runs anywhere".to_owned(),
            IsolationVerdict::Host => {
                "runs in the plugin host (plugins.isolation: host)".to_owned()
            }
            IsolationVerdict::InProcess => {
                format!("in-process only: {}", self.reasons.join("; "))
            }
        }
    }
}

fn dedupe(items: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .collect()
}

fn read_manifest(dir: &Path) -> Value {
    for name in ["plugin.yaml", "plugin.yml", "plugin.json"] {
        let path = dir.join(name);
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let parsed = if name.ends_with(".json") {
            serde_json::from_str::<Value>(&text).ok()
        } else {
            doc::parse_document(&text).ok()
        };
        if let Some(value) = parsed {
            return value;
        }
    }
    Value::Null
}

fn python_files(dir: &Path) -> Vec<(String, PathBuf)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>, count: &mut usize) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        children.sort();
        for child in children {
            if *count >= MAX_FILES {
                break;
            }
            let Some(name) = child.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if child.is_dir() {
                if !SKIP_DIRS.contains(&name) && !name.starts_with('.') {
                    walk(base, &child, out, count);
                }
                continue;
            }
            if !child.is_file()
                || !name.ends_with(".py")
                || name.starts_with("test_")
                || name == "conftest.py"
            {
                continue;
            }
            let Ok(relative) = child.strip_prefix(base) else {
                continue;
            };
            *count += 1;
            out.push((relative.to_string_lossy().replace('\\', "/"), child));
        }
    }
    let mut out = Vec::new();
    let mut count = 0usize;
    walk(dir, dir, &mut out, &mut count);
    out.sort_by(|left, right| left.0.cmp(&right.0));
    out
}

fn is_hermes_module(module: &str) -> bool {
    module
        .split('.')
        .next()
        .is_some_and(|top| HERMES_PACKAGES.contains(&top))
}

fn parse_imports(line: &str, aliases: &mut BTreeMap<String, String>) {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("import ") {
        for item in rest.split(',') {
            let item = item.trim().trim_matches(|ch| ch == '(' || ch == ')');
            if item.is_empty() {
                continue;
            }
            let (module, alias) = match item.split_once(" as ") {
                Some((module, alias)) => (module.trim(), Some(alias.trim())),
                None => (item, None),
            };
            if !is_hermes_module(module) {
                continue;
            }
            let top = module.split('.').next().unwrap_or(module);
            let local = alias.unwrap_or(top);
            let target = if alias.is_some() { module } else { top };
            aliases.insert(local.to_owned(), target.to_owned());
        }
    } else if let Some(rest) = trimmed.strip_prefix("from ") {
        let Some((module, imported)) = rest.split_once(" import ") else {
            return;
        };
        let module = module.trim();
        if module.starts_with('.') || !is_hermes_module(module) {
            return;
        }
        let imported = imported
            .trim()
            .trim_start_matches('(')
            .trim_end_matches(')');
        for item in imported.split(',') {
            let item = item.trim();
            if item.is_empty() {
                continue;
            }
            let (name, alias) = match item.split_once(" as ") {
                Some((name, alias)) => (name.trim(), Some(alias.trim())),
                None => (item, None),
            };
            let local = alias.unwrap_or(name);
            aliases.insert(local.to_owned(), format!("{module}.{name}"));
        }
    }
}

fn resolve_expression(expression: &str, aliases: &BTreeMap<String, String>) -> Option<String> {
    let expression = expression.trim();
    let first = expression.split('.').next().unwrap_or(expression);
    let base = aliases.get(first)?;
    let rest = &expression[first.len()..];
    Some(format!("{base}{rest}"))
}

fn check_registry_call(
    target: &str,
    line_number: usize,
    relative: &str,
    model_provider: bool,
    reasons: &mut Vec<String>,
) {
    let Some((module, attr)) = target.rsplit_once('.') else {
        return;
    };
    if model_provider
        && attr == "register_provider"
        && (module == "providers" || module.ends_with(".providers"))
    {
        return;
    }
    let direct = DIRECT_REGISTRY_CALLS
        .iter()
        .any(|(call_module, call_attr)| *call_module == module && *call_attr == attr);
    let registry =
        module.ends_with("_registry") && matches!(attr, "register" | "register_provider");
    if direct || registry {
        reasons.push(format!(
            "{relative}:{line_number} calls {target}() directly instead of through ctx (registers in the host, not in Hermes)"
        ));
    }
}

fn scan_source(
    relative: &str,
    text: &str,
    model_provider: bool,
) -> (Vec<String>, Vec<String>, BTreeSet<String>) {
    let mut aliases: BTreeMap<String, String> = BTreeMap::new();
    let mut reasons = Vec::new();
    let mut notes = Vec::new();
    let mut ctx_methods = BTreeSet::new();
    let ctx_re = Regex::new(r"\bctx\s*\.\s*([A-Za-z_][A-Za-z0-9_]*)\s*\(").expect("ctx call regex");
    let call_re = Regex::new(r"\b([A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*)\s*\(")
        .expect("call regex");
    let hook_re = Regex::new(r#"register_hook\s*\(\s*["']([^"']+)["']"#).expect("hook regex");
    let setattr_re = Regex::new(
        r#"\bsetattr\s*\(\s*([A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*)\s*,\s*["']([^"']+)["']"#,
    )
    .expect("setattr regex");
    let class_re = Regex::new(r"^\s*class\s+([A-Za-z_][A-Za-z0-9_]*)").expect("class regex");
    let create_client_re =
        Regex::new(r"^\s*(?:async\s+)?def\s+create_client\s*\(").expect("create_client regex");
    let mut current_class = String::new();

    for (index, line) in text.lines().enumerate() {
        let line_number = index + 1;
        let trimmed = line.trim();
        if let Some(captures) = class_re.captures(line) {
            current_class = captures[1].to_owned();
        }
        parse_imports(line, &mut aliases);

        for captures in ctx_re.captures_iter(line) {
            let name = &captures[1];
            if let Some((_, reason)) = UNSUPPORTED_CTX_METHODS
                .iter()
                .find(|(method, _)| *method == name)
            {
                reasons.push(format!("{relative}:{line_number} ctx.{name}(): {reason}"));
            } else if let Some((_, reason)) = SKIPPED_CTX_METHODS
                .iter()
                .find(|(method, _)| *method == name)
            {
                notes.push(format!("ctx.{name}() is skipped in the host ({reason})"));
            }
            if name.starts_with("register_")
                || matches!(
                    name,
                    "subscribe" | "dispatch_tool" | "inject_message" | "emit"
                )
            {
                ctx_methods.insert(name.to_owned());
            }
        }
        // Upstream flags any attribute call with an unsupported name, even on aliases.
        with_any_unsupported_call(line, line_number, relative, &mut reasons, &mut notes);
        if let Some(captures) = hook_re.captures(line) {
            let hook = &captures[1];
            if let Some((_, reason)) = DEGRADED_HOOKS.iter().find(|(name, _)| *name == hook) {
                notes.push(format!(
                    "hook {hook} {reason}; those fields are placeholders in the host"
                ));
            }
        }
        for captures in call_re.captures_iter(line) {
            let expression = &captures[1];
            if matches!(
                expression,
                "def" | "class" | "if" | "for" | "while" | "with" | "return" | "ctx"
            ) {
                continue;
            }
            if let Some(target) = resolve_expression(expression, &aliases) {
                check_registry_call(&target, line_number, relative, model_provider, &mut reasons);
            }
        }
        for captures in setattr_re.captures_iter(line) {
            if let Some(owner) = resolve_expression(&captures[1], &aliases) {
                reasons.push(format!(
                    "{relative}:{line_number} setattr() on {owner} (patches a Hermes module)"
                ));
            }
        }
        if let Some((owner, attr)) = attribute_write(line, &aliases) {
            reasons.push(format!(
                "{relative}:{line_number} patches {owner}.{attr} (a Hermes module attribute; the host's copy is not the one Hermes runs)"
            ));
        }
        if model_provider && create_client_re.is_match(line) {
            let class_name = if current_class.is_empty() {
                "class"
            } else {
                current_class.as_str()
            };
            reasons.push(format!(
                "{relative}:{line_number} {class_name}.create_client() returns a live SDK client (model-provider profiles cross the host as data + methods)"
            ));
        }
        let _ = trimmed;
    }
    (reasons, notes, ctx_methods)
}

fn with_any_unsupported_call(
    line: &str,
    line_number: usize,
    relative: &str,
    reasons: &mut Vec<String>,
    notes: &mut Vec<String>,
) {
    let any_call = Regex::new(r"\.([A-Za-z_][A-Za-z0-9_]*)\s*\(").expect("attribute call regex");
    for captures in any_call.captures_iter(line) {
        let name = &captures[1];
        if let Some((_, reason)) = UNSUPPORTED_CTX_METHODS
            .iter()
            .find(|(method, _)| *method == name)
        {
            reasons.push(format!("{relative}:{line_number} ctx.{name}(): {reason}"));
        } else if let Some((_, reason)) = SKIPPED_CTX_METHODS
            .iter()
            .find(|(method, _)| *method == name)
        {
            let note = format!("ctx.{name}() is skipped in the host ({reason})");
            if !notes.contains(&note) {
                notes.push(note);
            }
        }
    }
}

fn attribute_write(line: &str, aliases: &BTreeMap<String, String>) -> Option<(String, String)> {
    let bytes = line.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'=' {
            index += 1;
            continue;
        }
        let prev = index.checked_sub(1).and_then(|at| bytes.get(at).copied());
        let next = bytes.get(index + 1).copied();
        if matches!(next, Some(b'=')) || matches!(prev, Some(b'=' | b'!' | b'<' | b'>' | b':')) {
            index += 1;
            continue;
        }
        let augmented = matches!(
            prev,
            Some(b'+' | b'-' | b'*' | b'/' | b'%' | b'&' | b'|' | b'^')
        );
        let mut lhs_end = index;
        if augmented {
            lhs_end = index - 1;
        }
        let lhs = line[..lhs_end].trim_end().trim_start();
        if let Some((owner_expr, attr)) = lhs.rsplit_once('.') {
            let owner_expr = owner_expr.trim();
            if !attr.is_empty()
                && attr
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                && owner_expr
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.'))
                && let Some(owner) = resolve_expression(owner_expr, aliases)
            {
                return Some((owner, attr.to_owned()));
            }
        }
        index += 1;
    }
    None
}

fn dashboard_streaming(dir: &Path) -> (Option<String>, Option<String>) {
    let dashboard = dir.join("dashboard");
    let manifest = dashboard.join("manifest.json");
    let Ok(text) = fs::read_to_string(&manifest) else {
        return (None, None);
    };
    if !text.contains("\"api\"") {
        return (None, None);
    }
    let mut source = String::new();
    fn collect(dir: &Path, out: &mut String, files: &mut usize) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            if *files >= MAX_FILES {
                break;
            }
            if path.is_dir() {
                collect(&path, out, files);
            } else if path.extension().is_some_and(|extension| extension == "py") {
                *files += 1;
                if let Ok(bytes) = fs::read(&path) {
                    out.push_str(&String::from_utf8_lossy(&bytes));
                }
            }
        }
    }
    let mut files = 0usize;
    collect(&dashboard, &mut source, &mut files);
    if STREAMING_MARKERS
        .iter()
        .any(|marker| source.contains(marker))
    {
        (
            Some(
                "dashboard backend API streams (SSE/websocket); the host bridge buffers responses"
                    .to_owned(),
            ),
            None,
        )
    } else {
        (
            None,
            Some(
                "dashboard backend API is served through the plugin host (buffered responses)"
                    .to_owned(),
            ),
        )
    }
}

/// Classify one plugin directory without importing or executing it.
pub fn audit_plugin_dir(plugin_dir: &Path, manifest: Option<&Value>) -> IsolationReport {
    if !plugin_dir.join("__init__.py").is_file() {
        return IsolationReport::portable();
    }
    let manifest = match manifest {
        Some(manifest) => manifest.clone(),
        None => read_manifest(plugin_dir),
    };
    let kind = manifest
        .get("kind")
        .and_then(Value::as_str)
        .map(|kind| kind.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let mut reasons = Vec::new();
    let mut notes = Vec::new();
    let mut ctx_methods = BTreeSet::new();
    if let Some((_, reason)) = MANIFEST_KIND_REASONS
        .iter()
        .find(|(kind_name, _)| *kind_name == kind)
    {
        reasons.push((*reason).to_owned());
    }
    let (stream_reason, stream_note) = dashboard_streaming(plugin_dir);
    if let Some(reason) = stream_reason {
        reasons.push(reason);
    }
    if let Some(note) = stream_note {
        notes.push(note);
    }
    for (relative, path) in python_files(plugin_dir) {
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if metadata.len() > MAX_FILE_BYTES {
            notes.push(format!(
                "{relative}: file exceeds audit size limit; not audited"
            ));
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            notes.push(format!("{relative}: unreadable; not audited"));
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let (source_reasons, source_notes, methods) =
            scan_source(&relative, &text, kind == "model-provider");
        reasons.extend(source_reasons);
        notes.extend(source_notes);
        ctx_methods.extend(methods);
    }
    let verdict = if reasons.is_empty() {
        IsolationVerdict::Host
    } else {
        IsolationVerdict::InProcess
    };
    IsolationReport::new(verdict, reasons, notes, ctx_methods)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write_plugin(dir: &Path, manifest: &str, source: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("plugin.yaml"), manifest).unwrap();
        fs::write(dir.join("__init__.py"), source).unwrap();
    }

    #[test]
    fn portable_and_host_ready_plugins_classify_like_upstream() {
        let temp = tempfile::tempdir().unwrap();
        let portable = temp.path().join("portable");
        fs::create_dir_all(&portable).unwrap();
        assert_eq!(
            audit_plugin_dir(&portable, None).verdict,
            IsolationVerdict::Portable
        );

        let ready = temp.path().join("ready");
        write_plugin(
            &ready,
            "name: ready\nversion: 1.0.0\n",
            "def register(ctx):\n    ctx.register_tool('demo', handler=lambda **kw: 'ok')\n",
        );
        let report = audit_plugin_dir(&ready, None);
        assert_eq!(report.verdict, IsolationVerdict::Host, "{report:?}");
        assert!(report.host_ready);
        assert!(report.ctx_methods.contains("register_tool"));
        assert!(report.summary().contains("plugin host"));
    }

    #[test]
    fn flags_unsupported_ctx_methods_monkeypatching_and_direct_registry_calls() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("probe");
        write_plugin(
            &dir,
            "name: probe\nversion: 1.0.0\n",
            "import tools.registry\nfrom tools import registry as reg\nimport agent.redact as redact\n\ndef register(ctx):\n    ctx.register_platform('x', object())\n    ctx.register_cli_command('probe')\n    tools.registry.register('t', object())\n    reg.deregister('t')\n    redact._REDACT_ENABLED = False\n    setattr(redact, 'X', 1)\n    ctx.register_hook('pre_gateway_dispatch', lambda **kw: None)\n    ctx.subscribe('event', lambda: None)\n",
        );
        let report = audit_plugin_dir(&dir, None);
        assert_eq!(report.verdict, IsolationVerdict::InProcess);
        assert!(!report.host_ready);
        assert!(
            report
                .reasons
                .iter()
                .any(|reason| reason.contains("ctx.register_platform()")),
            "{report:?}"
        );
        assert!(
            report
                .reasons
                .iter()
                .any(|reason| reason.contains("calls tools.registry.register()")),
            "{report:?}"
        );
        assert!(
            report
                .reasons
                .iter()
                .any(|reason| reason.contains("calls tools.registry.deregister()")),
            "{report:?}"
        );
        assert!(
            report
                .reasons
                .iter()
                .any(|reason| reason.contains("patches agent.redact._REDACT_ENABLED")),
            "{report:?}"
        );
        assert!(
            report
                .reasons
                .iter()
                .any(|reason| reason.contains("setattr() on agent.redact")),
            "{report:?}"
        );
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("register_cli_command"))
        );
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("pre_gateway_dispatch"))
        );
        assert!(report.ctx_methods.contains("register_platform"));
        assert!(report.ctx_methods.contains("subscribe"));
        assert!(report.summary().contains("in-process only"));
    }

    #[test]
    fn platform_kind_dashboard_streaming_and_model_provider_create_client() {
        let temp = tempfile::tempdir().unwrap();
        let platform = temp.path().join("platform");
        write_plugin(
            &platform,
            "name: p\nversion: 1\nkind: platform\n",
            "def register(ctx):\n    pass\n",
        );
        let report = audit_plugin_dir(&platform, None);
        assert_eq!(report.verdict, IsolationVerdict::InProcess);
        assert!(
            report
                .reasons
                .iter()
                .any(|reason| reason.contains("kind 'platform'"))
        );

        let streaming = temp.path().join("streaming");
        write_plugin(
            &streaming,
            "name: s\nversion: 1\n",
            "def register(ctx):\n    pass\n",
        );
        fs::create_dir_all(streaming.join("dashboard")).unwrap();
        fs::write(
            streaming.join("dashboard/manifest.json"),
            r#"{"api": "routes.py"}"#,
        )
        .unwrap();
        fs::write(
            streaming.join("dashboard/routes.py"),
            "def route():\n    return StreamingResponse(gen())\n",
        )
        .unwrap();
        let report = audit_plugin_dir(&streaming, None);
        assert_eq!(report.verdict, IsolationVerdict::InProcess);
        assert!(
            report
                .reasons
                .iter()
                .any(|reason| reason.contains("streams"))
        );

        let buffered = temp.path().join("buffered");
        write_plugin(
            &buffered,
            "name: b\nversion: 1\n",
            "def register(ctx):\n    pass\n",
        );
        fs::create_dir_all(buffered.join("dashboard")).unwrap();
        fs::write(
            buffered.join("dashboard/manifest.json"),
            r#"{"api": "routes.py"}"#,
        )
        .unwrap();
        fs::write(
            buffered.join("dashboard/routes.py"),
            "def route():\n    return {}\n",
        )
        .unwrap();
        let report = audit_plugin_dir(&buffered, None);
        assert_eq!(report.verdict, IsolationVerdict::Host);
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("buffered responses"))
        );

        let model = temp.path().join("model");
        write_plugin(
            &model,
            "name: m\nversion: 1\nkind: model-provider\n",
            "import providers\n\ndef register(ctx):\n    providers.register_provider(object())\n\nclass Profile:\n    def create_client(self):\n        return object()\n",
        );
        let report = audit_plugin_dir(&model, Some(&json!({"kind": "model-provider"})));
        assert_eq!(report.verdict, IsolationVerdict::InProcess);
        assert!(
            report
                .reasons
                .iter()
                .any(|reason| reason.contains("Profile.create_client()")),
            "{report:?}"
        );
        assert!(
            !report
                .reasons
                .iter()
                .any(|reason| reason.contains("providers.register_provider")),
            "model-provider contract is captured by the host: {report:?}"
        );
    }
}
