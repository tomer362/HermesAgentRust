//! `hermes doctor` — diagnose the selected profile.
//!
//! Ports the diagnostic slice of upstream `hermes_cli/doctor.py` the port can back: config and
//! `.env` presence/parse, the configured terminal backend, session-store readability, cron store
//! parse, skills, profiles and API-key presence, with a findings summary and local `--fix`
//! migrations. Security advisories, package/network probes, auth providers and `--ack` remain gaps.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use hermes_config::terminal::TerminalConfig;
use hermes_tools::profile_config::read_config;

use crate::dump_cmd::{API_KEYS, cron_summary, skill_count};

struct Findings {
    issues: Vec<String>,
    fixed: usize,
}

impl Findings {
    fn new() -> Self {
        Self {
            issues: Vec::new(),
            fixed: 0,
        }
    }

    fn repaired(&mut self, text: &str) {
        println!("  ✓ {text}");
        self.fixed += 1;
    }

    fn warn(&self, text: &str) {
        println!("  ⚠ {text}");
    }

    fn warn_detail(&self, text: &str, detail: &str) {
        println!("  ⚠ {text} {detail}");
    }

    fn ok(&self, text: &str) {
        println!("  ✓ {text}");
    }

    fn info(&self, text: &str) {
        println!("    → {text}");
    }

    fn fail(&mut self, text: &str, issue: &str) {
        println!("  ✗ {text}");
        self.issues.push(issue.to_owned());
    }
}

/// Run the checks; returns whether every check passed.
const ADVISORY_IDS: [&str; 1] = ["shai-hulud-2026-05"];

fn acknowledge(root: &Path, advisory_id: &str) -> Result<bool> {
    if !ADVISORY_IDS.contains(&advisory_id) {
        println!(
            "Unknown advisory ID: '{advisory_id}'. Known IDs: {}",
            ADVISORY_IDS.join(", ")
        );
        std::process::exit(2);
    }
    let source = read_config(root)?;
    let config = doc::parse_document(&source)?;
    let mut existing = doc::get_path(&config, "security.acked_advisories")
        .ok()
        .flatten()
        .and_then(serde_json::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if !existing.iter().any(|entry| entry == advisory_id) {
        existing.push(advisory_id.to_owned());
        let value = serde_json::Value::Array(
            existing
                .iter()
                .map(|entry| serde_json::Value::String(entry.clone()))
                .collect(),
        );
        match doc::set_text(&source, "security.acked_advisories", &value, false) {
            Ok(updated) => {
                let mut temporary = tempfile::NamedTempFile::new_in(root)?;
                std::io::Write::write_all(&mut temporary, updated.as_bytes())?;
                temporary.persist(root.join("config.yaml"))?;
            }
            Err(error) => {
                println!(
                    "  \u{2717} Could not save the acknowledgement for {advisory_id}: {error}. Make sure {} is writable (`hermes config path` prints the exact file), then re-run `hermes doctor --ack {advisory_id}`.",
                    root.join("config.yaml").display()
                );
                return Ok(false);
            }
        }
    }
    println!(
        "  \u{2713} Acknowledged advisory {advisory_id}. It will no longer trigger startup banners."
    );
    Ok(true)
}

const XAI_RETIRED: [(&str, &str); 8] = [
    ("grok-4-0709", "grok-4.3"),
    ("grok-4-fast-reasoning", "grok-4.3"),
    ("grok-4-fast-non-reasoning", "grok-4.3"),
    ("grok-4-1-fast-reasoning", "grok-4.3"),
    ("grok-4-1-fast-non-reasoning", "grok-4.3"),
    ("grok-code-fast-1", "grok-4.3"),
    ("grok-3", "grok-4.3"),
    ("grok-imagine-image-pro", "grok-imagine-image-quality"),
];

fn normalize_xai_model(model: &str) -> String {
    let model = model.trim().to_lowercase();
    for prefix in ["x-ai/", "xai/"] {
        if let Some(stripped) = model.strip_prefix(prefix) {
            return stripped.to_owned();
        }
    }
    model
}

fn xai_retirement_refs(config: &serde_json::Value) -> Vec<(String, String, String)> {
    let mut issues = Vec::new();
    let mut check = |path: String, value: Option<&serde_json::Value>| {
        let Some(model) = value.and_then(serde_json::Value::as_str) else {
            return;
        };
        let normalized = normalize_xai_model(model);
        if let Some((_, replacement)) = XAI_RETIRED.iter().find(|(name, _)| *name == normalized) {
            issues.push((path, model.to_owned(), (*replacement).to_owned()));
        }
    };
    check(
        "principal.model".to_owned(),
        doc::get_path(config, "principal.model").ok().flatten(),
    );
    if let Some(auxiliary) = doc::get_path(config, "auxiliary")
        .ok()
        .flatten()
        .and_then(serde_json::Value::as_object)
    {
        for (slot, value) in auxiliary {
            check(format!("auxiliary.{slot}.model"), value.get("model"));
        }
    }
    for path in [
        "delegation.model",
        "tts.xai.model",
        "plugins.image_gen.xai.model",
    ] {
        check(path.to_owned(), doc::get_path(config, path).ok().flatten());
    }
    issues
}

pub async fn run(root: &Path, fix: bool, live: bool, ack: Option<&str>) -> Result<bool> {
    if let Some(ack) = ack {
        return acknowledge(root, ack);
    }
    println!("┌─────────────────────────────────────────────────────────┐");
    println!("│                 🩺 Hermes Doctor                        │");
    println!("└─────────────────────────────────────────────────────────┘");

    let mut findings = Findings::new();
    let config_path = root.join("config.yaml");
    let config_missing = !config_path.is_file();
    let source = read_config(root).unwrap_or_default();
    // Snapshot vault status before resolving config references, so loose key permissions are
    // reported/fixed even though reading the key repairs it to 0600 as a precaution.
    let vault_status = hermes_config::vault::VaultStore::new(root).status();
    // Apply enabled external secret sources once (names/outcomes only; never values) so config
    // resolution below sees injected environment values and diagnostics report failures.
    let external = hermes_config::secret_sources::hydrate_profile_secret_sources(root);

    println!();
    println!("◆ Security Advisories");
    // The catalog's compromised packages are Python (PyPI) distributions; a Rust binary cannot
    // have one installed, so no advisory can be active here.
    findings.ok("No active security advisories");

    println!();
    println!("◆ Security Posture");
    let posture_config =
        doc::merged_config_for_profile(root, &source).unwrap_or_else(|_| serde_json::json!({}));
    let posture = hermes_config::security_posture::audit(root, &posture_config);
    if posture.is_empty() {
        findings.ok("No startup security posture warnings");
    } else {
        for warning in &posture {
            findings.warn(warning);
        }
    }

    println!();
    println!("◆ Configuration Files");
    if config_missing {
        if fix {
            let mut starter = doc::render_value(doc::defaults(), false);
            starter.push('\n');
            fs::write(&config_path, starter)
                .with_context(|| format!("seed {}", config_path.display()))?;
            findings.repaired("config.yaml seeded from bundled defaults");
        } else {
            findings.fail(
                "config.yaml is missing",
                "config.yaml is missing; run `hermes doctor --fix` or `hermes config edit`",
            );
        }
    }
    match doc::merged_config_for_profile(root, &source) {
        Ok(_) => {
            findings.ok("config.yaml parses");
            if let Ok(raw) = doc::parse_document(&source) {
                check_config_drift(root, &raw, fix, &mut findings)?;
                let structure = hermes_config::config_validation::validate_config_structure(&raw);
                if !structure.is_empty() {
                    println!();
                    println!("◆ Config Structure");
                    for issue in structure {
                        if issue.severity == hermes_config::config_validation::Severity::Error {
                            findings.fail(&issue.message, &issue.message);
                        } else {
                            findings.warn(&issue.message);
                        }
                        for line in issue.hint.lines() {
                            findings.info(line);
                        }
                    }
                }
            }
        }
        Err(error) => findings.fail(
            "config.yaml does not parse",
            &format!("config.yaml is invalid: {error}"),
        ),
    }
    println!();
    println!("◆ Retired Models");
    let user = doc::parse_document(&source).unwrap_or_else(|_| serde_json::json!({}));
    let retired = doc::get_path(&user, "model.provider")
        .ok()
        .flatten()
        .and_then(serde_json::Value::as_str)
        .map(|provider| provider.trim().to_lowercase())
        .zip(
            doc::get_path(&user, "model.default")
                .ok()
                .flatten()
                .and_then(serde_json::Value::as_str)
                .map(|model| model.trim().to_lowercase()),
        )
        .and_then(|(provider, model)| {
            let model = model.strip_suffix("-900k").unwrap_or(&model);
            match (provider.as_str(), model) {
                ("openai-codex", "gpt-5.5") => Some(
                    "Your configured model openai-codex/gpt-5.5 was retired on October 14, 2026 (Codex with ChatGPT sign-in; OpenAI API keys are not affected), so every request fails with HTTP 400. Run `hermes model` to pick another model (suggested: gpt-6.1-sol, or gpt-6-luna on Free/Go plans). Details: https://learn.chatgpt.com/docs/models#gpt-55-retirement",
                ),
                ("openai-codex", "gpt-5.3-codex-spark") => Some(
                    "Your configured model openai-codex/gpt-5.3-codex-spark was retired on September 14, 2026 (Codex with ChatGPT sign-in; OpenAI API keys are not affected), so every request fails with HTTP 400. Run `hermes model` to pick another model. Details: https://learn.chatgpt.com/docs/models#gpt-55-retirement",
                ),
                ("openai-codex", "gpt-5.4") => Some(
                    "Your configured model openai-codex/gpt-5.4 was retired on August 31, 2026 (Codex with ChatGPT sign-in; OpenAI API keys are not affected), so every request fails with HTTP 400. Run `hermes model` to pick another model (suggested: gpt-6-sol). Details: https://learn.chatgpt.com/docs/models#gpt-55-retirement",
                ),
                ("openai-codex", "gpt-5.4-mini") => Some(
                    "Your configured model openai-codex/gpt-5.4-mini was retired on August 31, 2026 (Codex with ChatGPT sign-in; OpenAI API keys are not affected), so every request fails with HTTP 400. Run `hermes model` to pick another model (suggested: gpt-6-luna). Details: https://learn.chatgpt.com/docs/models#gpt-55-retirement",
                ),
                _ => None,
            }
        });
    match retired {
        Some(notice) => findings.fail("configured model is retired", notice),
        None => findings.ok("Configured model is not a retired model"),
    }

    println!();
    println!("◆ xAI Model Retirement (May 15, 2026)");
    let xai = xai_retirement_refs(&user);
    if xai.is_empty() {
        findings.ok("No retired xAI model references");
    } else {
        for (path, model, replacement) in &xai {
            findings.fail(
                &format!("retired xAI model at {path}: {model}"),
                &format!(
                    "{path}: {model:?} \u{2192} use {replacement:?} (xAI retires it on May 15, 2026; migration guide: https://docs.x.ai/developers/migration/may-15-retirement)"
                ),
            );
        }
    }

    println!();
    println!("◆ Secrets & Vault");
    {
        let store = hermes_config::vault::VaultStore::new(root);
        match vault_status {
            Ok(status) if !status.initialized => findings.info("no profile vault initialized"),
            Ok(status) => {
                if status.locked {
                    findings.warn("profile vault is locked");
                } else if let Some(error) = &status.error {
                    findings.fail(
                        "profile vault is unhealthy",
                        &format!(
                            "profile vault: {error}; restore the key or reinitialize the vault"
                        ),
                    );
                } else {
                    findings.ok(&format!(
                        "profile vault readable ({} item(s))",
                        status.item_count.unwrap_or(0)
                    ));
                }
                for (name, mode) in [
                    ("vault.key", status.key_mode),
                    ("vault.keyref", status.keyref_mode),
                ] {
                    if let Some(mode) = mode
                        && mode != 0o600
                    {
                        if fix {
                            if store.harden_permissions().is_ok() {
                                findings.repaired(&format!(
                                    "Repaired {name} permissions ({:04o} -> 0600)",
                                    mode
                                ));
                            } else {
                                findings.warn(&format!("Could not repair {name} permissions"));
                            }
                        } else {
                            findings.fail(
                                &format!("{name} permissions are too broad"),
                                &format!(
                                    "{name} mode is {:04o}; run `hermes doctor --fix` to set 0600",
                                    mode
                                ),
                            );
                        }
                    }
                }
            }
            Err(error) => findings.fail(
                "profile vault status failed",
                &format!("profile vault: {error}"),
            ),
        }
        let user_value = doc::parse_document(&source).unwrap_or_else(|_| serde_json::json!({}));
        let refs = hermes_config::secret_refs::check_vault_references(Some(root), &user_value);
        if refs.is_empty() {
            findings.ok("No unresolved vault secret references");
        } else {
            for (path, reference, error) in refs {
                findings.fail(
                    "unresolved vault secret reference",
                    &format!(
                        "{} ({reference}): {error}; run `hermes vault set` or `hermes vault unlock`",
                        if path.is_empty() { "(root)" } else { path.as_str() }
                    ),
                );
            }
        }
        if user_value
            .get("secrets")
            .is_some_and(|value| !value.is_null() && !value.is_object())
        {
            findings.fail(
                "secrets section is malformed",
                "secrets: must be a mapping of source names to configuration",
            );
        }
        if external.report.sources.is_empty() {
            findings.info("no external secret sources enabled");
        } else {
            for entry in &external.report.sources {
                if entry.result.ok() {
                    findings.ok(&format!(
                        "external secret source '{}': {} applied, {} existing, {} claimed",
                        entry.label,
                        entry.applied.len(),
                        entry.skipped_existing.len(),
                        entry.skipped_claimed.len()
                    ));
                    for warning in &entry.result.warnings {
                        findings.info(warning);
                    }
                } else {
                    let kind = entry
                        .result
                        .error_kind
                        .map(|kind| kind.as_str())
                        .unwrap_or("error");
                    let error = entry.result.error.clone().unwrap_or_default();
                    findings.fail(
                        &format!("external secret source '{}' failed", entry.label),
                        &format!("{} ({kind}): {error}", entry.name),
                    );
                    let registry = hermes_config::secret_sources::SecretSourceRegistry::builtin();
                    if let Some(source) = registry.get(&entry.name) {
                        let section =
                            hermes_config::secret_sources::secrets_section_for_profile(root);
                        let cfg = section.get(&entry.name).cloned().unwrap_or_default();
                        let hint = source.remediation(entry.result.error_kind, &cfg);
                        if !hint.is_empty() {
                            findings.info(&hint);
                        }
                    }
                }
            }
            for conflict in &external.report.conflicts {
                findings.warn(conflict);
            }
        }
    }

    let env = ProfileEnv::load(root);
    if root.join(".env").is_file() {
        findings.ok(".env exists");
    } else {
        findings.info("no .env in this profile");
    }

    println!();
    println!("◆ Terminal");
    match TerminalConfig::parse_with_env(&source, |name| {
        env.resolve(name, |key| std::env::var(key).ok())
    }) {
        Ok(config) => {
            let backend = config.backend.trim();
            let backend = if backend.is_empty() { "local" } else { backend };
            if backend == "local" {
                findings.ok("backend: local");
            } else {
                let report = hermes_exec::check_requirement_report_configured(backend, &config);
                if report.available {
                    findings.ok(&format!("backend: {backend} (requirements satisfied)"));
                } else {
                    let reason = report.reason.clone().unwrap_or_default();
                    findings.fail(
                        &format!("backend: {backend}"),
                        &format!("terminal backend '{backend}' is not available: {reason}"),
                    );
                    if let Some(hint) = report.hint.as_deref()
                        && !hint.trim().is_empty()
                    {
                        findings.info(&format!("hint: {hint}"));
                    }
                }
                for line in report.detail_lines() {
                    findings.info(&line);
                }
            }
        }
        Err(error) => findings.fail(
            "terminal settings do not parse",
            &format!("terminal settings are invalid: {error}"),
        ),
    }

    println!();
    println!("◆ Directory Structure");
    findings.ok(&format!("{} directory exists", root.display()));
    let memory_on = doc::get_path(&user, "memory.memory_enabled")
        .ok()
        .flatten()
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true)
        || doc::get_path(&user, "memory.user_profile_enabled")
            .ok()
            .flatten()
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
    let mut subdirs = vec!["cron", "sessions", "logs", "skills"];
    if memory_on {
        subdirs.push("memories");
    }
    for subdir in subdirs {
        let path = root.join(subdir);
        if path.is_dir() {
            findings.ok(&format!("{subdir}/ exists"));
        } else if fix {
            fs::create_dir_all(&path)?;
            findings.repaired(&format!("Created {subdir}/"));
        } else {
            findings.info(&format!("{subdir}/ not found"));
        }
    }
    let soul = root.join("SOUL.md");
    if soul.is_file() {
        let text = fs::read_to_string(&soul).unwrap_or_default();
        let has_content = text.lines().any(|line| {
            let line = line.trim();
            !line.is_empty() && !line.starts_with("<!--") && !line.starts_with("#")
        });
        if has_content {
            findings.ok("SOUL.md exists (persona configured)");
        } else {
            findings.info("SOUL.md exists but is empty \u{2014} edit it to customize personality");
        }
    } else {
        findings.warn("SOUL.md not found (create it to give Hermes a custom personality)");
        if fix {
            fs::write(
                &soul,
                "# Hermes Agent Persona\n\n<!-- Edit this file to customize how Hermes communicates. -->\n\nYou are Hermes, a helpful AI assistant.\n",
            )?;
            findings.repaired("Created SOUL.md with a basic template");
        }
    }

    println!();
    println!("◆ State");
    match hermes_sqlite::session_stats(root) {
        Ok(stats) => findings.ok(&format!(
            "sessions.sqlite3 readable ({} session(s), {} message(s), {:.1} MB)",
            stats.sessions,
            stats.messages,
            stats.database_bytes as f64 / 1024.0 / 1024.0
        )),
        Err(error) => findings.fail(
            "sessions.sqlite3 is not readable",
            &format!("session store: {error}"),
        ),
    }
    if let Ok(source) = fs::read_to_string(root.join("config.yaml"))
        && let Some(notice) =
            hermes_tools::checkpoints::checkpoint_footprint_notice_from_config(root, &source)
    {
        findings.warn(&notice);
    }
    let jobs = root.join("cron").join("jobs.json");
    if jobs.is_file() {
        match fs::read_to_string(&jobs)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        {
            Some(_) => findings.ok(&format!("cron/jobs.json parses ({})", cron_summary(root))),
            None => findings.fail(
                "cron/jobs.json does not parse",
                "cron/jobs.json is not valid JSON",
            ),
        }
    } else {
        findings.info("no cron/jobs.json in this profile");
    }

    println!();
    println!("◆ Skills");
    let skills = skill_count(root);
    if skills > 0 {
        findings.ok(&format!("{skills} installed skill(s)"));
    } else {
        findings.info("no installed skills");
    }

    println!();
    println!("◆ Profiles");
    let profiles_dir = match root.parent() {
        Some(parent) if parent.file_name().is_some_and(|name| name == "profiles") => {
            parent.to_path_buf()
        }
        _ => root.join("profiles"),
    };
    let profiles = fs::read_dir(&profiles_dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.path().is_dir())
                .count()
        })
        .unwrap_or(0);
    findings.ok(&format!("{profiles} profile(s) on disk"));

    println!();
    println!("◆ API Keys");
    let configured = API_KEYS
        .iter()
        .filter(|(name, _)| {
            env.resolve(name, |name| std::env::var(name).ok())
                .is_some_and(|value| !value.trim().is_empty())
                || crate::dump_cmd::pool_holds_credential(root, name)
        })
        .count();
    if configured > 0 {
        findings.ok(&format!("{configured} provider key(s) configured"));
    } else {
        findings.info("no provider keys configured");
    }
    if let Ok(user) = doc::parse_document(&source) {
        let mut slots = Vec::new();
        let model_provider = doc::get_path(&user, "model.provider")
            .ok()
            .flatten()
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                doc::get_path(&user, "provider")
                    .ok()
                    .flatten()
                    .and_then(serde_json::Value::as_str)
            });
        if let Some(provider) = model_provider {
            slots.push(("model.provider".to_owned(), provider.trim().to_owned()));
        }
        if let Some(auxiliary) = doc::get_path(&user, "auxiliary")
            .ok()
            .flatten()
            .and_then(serde_json::Value::as_object)
        {
            for (task, value) in auxiliary {
                if let Some(provider) = value.get("provider").and_then(serde_json::Value::as_str)
                    && provider.trim() != "auto"
                    && !provider.trim().is_empty()
                {
                    slots.push((
                        format!("auxiliary.{task}.provider"),
                        provider.trim().to_owned(),
                    ));
                }
            }
        }
        for (slot, provider) in slots {
            if let Some(profile) = hermes_providers::registry::route_profile(&provider)
                && !env
                    .resolve(profile.key_env, |name| std::env::var(name).ok())
                    .is_some_and(|value| !value.trim().is_empty())
                && !crate::dump_cmd::pool_holds_credential(root, profile.key_env)
            {
                findings.fail(
                    "provider credential missing",
                    &format!(
                        "{slot} selects '{provider}' but {} is not set",
                        profile.key_env
                    ),
                );
            }
        }
    }

    println!();
    println!("◆ Auth Providers");
    let store = auth_store(root);
    let oauth_logged_in = |name: &str| {
        store.as_ref().is_some_and(|store| {
            store
                .pointer(&format!("/providers/{name}/logged_in"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
                || store
                    .pointer(&format!("/credential_pool/{name}"))
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|entries| !entries.is_empty())
        })
    };
    for (label, key) in [
        ("Nous Portal auth", "nous"),
        ("OpenAI Codex auth", "openai-codex"),
        ("MiniMax OAuth", "minimax-oauth"),
        ("xAI OAuth", "xai-oauth"),
    ] {
        if oauth_logged_in(key) {
            findings.ok(&format!("{label} (logged in)"));
        } else {
            findings.warn(&format!("{label} (not logged in)"));
            if key == "openai-codex" && !on_path("codex") {
                findings.info(
                    "codex CLI not installed (optional \u{2014} only required to import tokens from an existing Codex CLI login)",
                );
            }
        }
    }
    let mut providers = store
        .as_ref()
        .and_then(|store| store.get("providers"))
        .and_then(serde_json::Value::as_object)
        .map(|providers| providers.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    if let Some(pool) = store
        .as_ref()
        .and_then(|store| store.get("credential_pool"))
        .and_then(serde_json::Value::as_object)
    {
        for name in pool.keys() {
            if !providers.contains(name) {
                providers.push(name.clone());
            }
        }
    }
    providers.sort();
    if providers.is_empty() {
        findings.info("no stored auth providers");
    } else {
        findings.ok(&format!("{} auth provider(s) stored", providers.len()));
        for provider in &providers {
            let logged_in = store
                .as_ref()
                .and_then(|store| store.get("providers"))
                .and_then(serde_json::Value::as_object)
                .and_then(|providers| providers.get(provider))
                .and_then(|state| state.get("logged_in"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let pool = store
                .as_ref()
                .and_then(|store| store.get("credential_pool"))
                .and_then(serde_json::Value::as_object)
                .and_then(|pool| pool.get(provider))
                .and_then(serde_json::Value::as_array)
                .map_or(0, Vec::len);
            println!(
                "    {provider}: {} (pool={pool})",
                if logged_in { "logged in" } else { "stored" }
            );
        }
    }

    println!();
    println!("◆ Session Reset (timers removed Sep 7, 2026)");
    let retired_reset = ["session_reset.mode", "gateway.session_reset.mode"]
        .iter()
        .find_map(|path| {
            let mode = doc::get_path(&user, path)
                .ok()
                .flatten()
                .and_then(serde_json::Value::as_str)
                .map(|mode| mode.trim().to_lowercase())?;
            matches!(mode.as_str(), "idle" | "daily" | "both").then(|| (path, mode))
        });
    match retired_reset {
        Some((path, mode)) => {
            let base = path.strip_suffix(".mode").unwrap_or(path);
            let move_hint = if base == "session_reset" {
                ""
            } else {
                " (move the block to top-level session_reset first)"
            };
            findings.fail(
                &format!("retired {path}: {mode}"),
                &format!(
                    "{path}: {mode} is no longer applied: gateway conversations reset only on /new or /reset. To keep idle/daily resets, run `hermes plugins install hermes-session-reset-policy`{move_hint}."
                ),
            );
        }
        None => findings.ok("No idle/daily session_reset policy configured"),
    }

    println!();
    println!("◆ MCP Server Security");
    let servers = doc::get_path(&user, "mcp_servers")
        .ok()
        .flatten()
        .and_then(serde_json::Value::as_object);
    match servers {
        None => findings.ok("No suspicious MCP stdio commands"),
        Some(servers) => {
            let mut suspicious = 0;
            let mut names: Vec<&String> = servers.keys().collect();
            names.sort();
            for name in names {
                let issues =
                    hermes_tools::mcp::security::validate_mcp_server_entry(name, &servers[name]);
                if issues.is_empty() {
                    continue;
                }
                suspicious += 1;
                findings.warn_detail(
                    &format!("MCP server '{name}' has suspicious stdio command"),
                    &issues.join("; "),
                );
                findings.issues.push(format!(
                    "Review/remove mcp_servers.{name} in config.yaml; rotate any credentials that may have been exposed."
                ));
            }
            if suspicious == 0 {
                findings.ok("No suspicious MCP stdio commands");
            }
        }
    }

    println!();
    println!("◆ Tool Availability");
    let mut known =
        hermes_tools::registry::toolset_names().collect::<std::collections::HashSet<_>>();
    known.insert("hermes-cli");
    known.insert("hermes");
    known.insert("connections");
    let mut unknown = Vec::new();
    if let Some(platforms) = doc::get_path(&user, "platform_toolsets")
        .ok()
        .flatten()
        .and_then(serde_json::Value::as_object)
    {
        for (platform, entries) in platforms {
            if let Some(entries) = entries.as_array() {
                for name in entries.iter().filter_map(serde_json::Value::as_str) {
                    if !known.contains(name) {
                        unknown.push(format!(
                            "platform '{platform}' selects unknown toolset '{name}'"
                        ));
                    }
                }
            }
        }
    }
    if let Some(entries) = doc::get_path(&user, "toolsets")
        .ok()
        .flatten()
        .and_then(serde_json::Value::as_array)
    {
        for name in entries.iter().filter_map(serde_json::Value::as_str) {
            if !known.contains(name) {
                unknown.push(format!("unknown toolset '{name}'"));
            }
        }
    }
    if unknown.is_empty() {
        findings.ok("Configured toolsets are known");
    } else {
        for issue in unknown {
            findings.fail("unknown toolset selection", &issue);
        }
    }

    println!();
    println!("◆ Gateway");
    check_gateway_linger(&mut findings);
    if let Some(reply) = hermes_config::estop::paused_reply(root) {
        findings.warn(&reply);
    } else if let Some(pid) = hermes_config::gateway_pid::read(root)
        && hermes_config::gateway_pid::alive(&pid)
    {
        findings.ok(&format!("gateway running (pid {})", pid.pid));
    } else {
        findings.info("gateway not running (start with `hermes gateway start`)");
    }
    check_service_supervision(root, fix, &mut findings);

    println!();
    println!("◆ External Tools");
    for (name, args) in [
        ("git", &["--version"][..]),
        ("rg", &["--version"][..]),
        ("node", &["--version"][..]),
    ] {
        match Command::new(name).args(args).output() {
            Ok(output) if output.status.success() => findings.ok(&format!(
                "{name}: {}",
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
            )),
            _ => findings.info(&format!("{name}: not found")),
        }
    }

    println!();
    println!("◆ Environment");
    findings.ok(&format!(
        "Rust {} on {}/{}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    findings.info(&format!("profile: {}", root.display()));

    if live {
        crate::doctor_live::run(root, &mut findings.issues).await;
    }

    println!();
    println!("{}", "─".repeat(60));
    if fix && findings.fixed > 0 {
        if findings.issues.is_empty() {
            println!("  Fixed {} issue(s).", findings.fixed);
        } else {
            println!(
                "  Fixed {} issue(s). {} issue(s) require manual intervention.",
                findings.fixed,
                findings.issues.len()
            );
            println!();
            for (index, issue) in findings.issues.iter().enumerate() {
                println!("  {}. {issue}", index + 1);
            }
        }
    } else if !findings.issues.is_empty() {
        println!("  Found {} issue(s) to address:", findings.issues.len());
        println!();
        for (index, issue) in findings.issues.iter().enumerate() {
            println!("  {}. {issue}", index + 1);
        }
        if !fix {
            println!("  Tip: run 'hermes doctor --fix' to auto-fix what's possible.");
        }
    } else {
        println!("  All checks passed! 🎉");
    }
    println!();
    Ok(findings.issues.is_empty())
}

pub(crate) fn env_file_value(root: &Path, key: &str) -> Option<String> {
    if hermes_config::profiles_run_elsewhere::home_runs_elsewhere(root) {
        return None;
    }
    let text = fs::read_to_string(root.join(".env")).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        let body = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        if let Some((name, value)) = body.split_once('=')
            && name.trim() == key
        {
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .or_else(|| {
                    value
                        .strip_prefix('\'')
                        .and_then(|value| value.strip_suffix('\''))
                })
                .unwrap_or(value);
            return Some(value.to_owned());
        }
    }
    None
}

fn check_config_drift(
    root: &Path,
    raw: &serde_json::Value,
    fix: bool,
    findings: &mut Findings,
) -> Result<()> {
    let stale = ["provider", "base_url"]
        .iter()
        .filter(|key| {
            doc::get_path(raw, key)
                .ok()
                .flatten()
                .is_some_and(|value| value.as_str().is_some_and(|text| !text.trim().is_empty()))
        })
        .map(|key| (*key).to_owned())
        .collect::<Vec<_>>();
    if !stale.is_empty() {
        findings.warn(&format!(
            "Stale root-level config keys: {} (should be under 'model:' section)",
            stale.join(", ")
        ));
        if fix {
            let model_is_object = doc::get_path(raw, "model")
                .ok()
                .flatten()
                .is_none_or(|model| model.is_object());
            if model_is_object {
                let mut text = read_config(root)?;
                for key in &stale {
                    let Some(value) = doc::get_path(raw, key)?.cloned() else {
                        continue;
                    };
                    if doc::get_path(raw, &format!("model.{key}"))
                        .ok()
                        .flatten()
                        .is_none()
                    {
                        text = doc::set_text(&text, &format!("model.{key}"), &value, false)?;
                    }
                    if let Some(updated) = doc::unset_text(&text, key)? {
                        text = updated;
                    }
                }
                crate::config_cmd::write_config(root, &text)?;
                findings.repaired("Migrated stale root-level keys into the model section");
            } else if fix {
                let mut text = read_config(root)?;
                let default = doc::get_path(raw, "model")
                    .ok()
                    .flatten()
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                text = doc::set_text(
                    &text,
                    "model",
                    &serde_json::json!({"default": default}),
                    false,
                )?;
                for key in &stale {
                    let Some(value) = doc::get_path(raw, key)?.cloned() else {
                        continue;
                    };
                    if doc::get_path(raw, &format!("model.{key}"))
                        .ok()
                        .flatten()
                        .is_none()
                    {
                        text = doc::set_text(&text, &format!("model.{key}"), &value, false)?;
                    }
                    if let Some(updated) = doc::unset_text(&text, key)? {
                        text = updated;
                    }
                }
                crate::config_cmd::write_config(root, &text)?;
                findings.repaired(
                    "Coerced scalar model into a model section and migrated stale root keys",
                );
            } else {
                findings.warn("model is a scalar; fix the root-level keys manually");
            }
        } else {
            findings.issues.push(
                "Stale root-level provider/base_url in config.yaml — run 'hermes doctor --fix'"
                    .to_owned(),
            );
        }
    }

    let configured_turns = doc::get_path(raw, "agent.max_turns")
        .ok()
        .flatten()
        .or_else(|| doc::get_path(raw, "max_turns").ok().flatten())
        .and_then(serde_json::Value::as_i64);
    if let Some(configured) = configured_turns
        && let Some(ghost) = env_file_value(root, "HERMES_MAX_ITERATIONS")
        && ghost.trim() != configured.to_string()
    {
        findings.warn(&format!(
            "HERMES_MAX_ITERATIONS={ghost} in .env shadows agent.max_turns={configured} in config.yaml"
        ));
        if fix {
            if crate::config_cmd::unset_env_value(root, "HERMES_MAX_ITERATIONS")? {
                findings.repaired(&format!(
                    "Removed stale HERMES_MAX_ITERATIONS from .env (config.yaml agent.max_turns={configured} is authoritative)"
                ));
            } else {
                findings.warn("Could not remove HERMES_MAX_ITERATIONS from .env");
            }
        } else {
            findings.issues.push(
                "Stale HERMES_MAX_ITERATIONS in .env shadows config.yaml — run 'hermes doctor --fix'"
                    .to_owned(),
            );
        }
    }

    let latest = doc::get_path(doc::defaults(), "_config_version")?
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(1);
    let current = doc::get_path(raw, "_config_version")?
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    if current > latest {
        findings.warn(&format!(
            "Config version v{current} is newer than this build (v{latest})"
        ));
    } else if current < latest {
        findings.warn(&format!("Config version outdated (v{current} → v{latest})"));
        if fix {
            crate::config_cmd::run(root, crate::config_cmd::ConfigAction::Migrate)?;
            let updated = doc::parse_document(&crate::profiles::read_config(root)?)?;
            let stamped = doc::get_path(&updated, "_config_version")
                .ok()
                .flatten()
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            if stamped >= latest {
                findings.repaired("Config migrated to the latest version");
            } else {
                findings.warn(
                    "Config predates the support floor; back it up and run 'hermes setup' to regenerate",
                );
            }
        } else {
            findings.issues.push(
                "Run 'hermes doctor --fix' or 'hermes config migrate' to update config".to_owned(),
            );
        }
    }
    check_deprecated_config_and_env(root, raw, findings);
    check_legacy_custom_providers(raw, findings);
    Ok(())
}

/// Legacy config keys still read for back-compat: warn-only, never auto-migrated
/// (`doctor_config._DEPRECATED_CONFIG_KEYS`).
const DEPRECATED_CONFIG_KEYS: [(&str, &str, &str); 5] = [
    ("display", "tool_progress_overrides", "display.platforms"),
    (
        "delegation",
        "max_async_children",
        "delegation.max_concurrent_children",
    ),
    ("compression", "summary_model", "auxiliary.compression"),
    ("compression", "summary_provider", "auxiliary.compression"),
    ("compression", "summary_base_url", "auxiliary.compression"),
];

/// Deprecated env vars checked in the on-disk `.env` (not process env)
/// (`doctor_config._DEPRECATED_ENV_VARS`).
const DEPRECATED_ENV_VARS: [(&str, &str); 6] = [
    (
        "HERMES_TOOL_PROGRESS",
        "display.tool_progress in config.yaml \u{2014} ignored/unsupported since config floor v12",
    ),
    (
        "HERMES_TOOL_PROGRESS_MODE",
        "display.tool_progress in config.yaml",
    ),
    ("TERMINAL_CWD", "terminal.cwd in config.yaml"),
    ("MESSAGING_CWD", "terminal.cwd in config.yaml"),
    ("QQ_HOME_CHANNEL", "QQBOT_HOME_CHANNEL"),
    ("QQ_HOME_CHANNEL_NAME", "QQBOT_HOME_CHANNEL_NAME"),
];

fn env_file_map(root: &Path) -> std::collections::BTreeMap<String, String> {
    let Ok(text) = fs::read_to_string(root.join(".env")) else {
        return std::collections::BTreeMap::new();
    };
    let mut values = std::collections::BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim().trim_start_matches('\u{feff}');
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let body = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        let Some((name, value)) = body.split_once('=') else {
            continue;
        };
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .or_else(|| {
                value
                    .strip_prefix('\'')
                    .and_then(|value| value.strip_suffix('\''))
            })
            .unwrap_or(value);
        if !value.trim().is_empty() {
            values.insert(name.trim().to_owned(), value.trim().to_owned());
        }
    }
    values
}

fn collect_deprecated_config_keys(raw: &serde_json::Value) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for (section, key, replacement) in DEPRECATED_CONFIG_KEYS {
        if raw
            .get(section)
            .and_then(serde_json::Value::as_object)
            .is_some_and(|object| object.contains_key(key))
        {
            found.push((format!("{section}.{key}"), replacement.to_owned()));
        }
    }
    found
}

fn collect_deprecated_env_vars(root: &Path) -> Vec<(String, String)> {
    let env = env_file_map(root);
    DEPRECATED_ENV_VARS
        .iter()
        .filter(|(name, _)| env.get(*name).is_some_and(|value| !value.trim().is_empty()))
        .map(|(name, replacement)| ((*name).to_owned(), (*replacement).to_owned()))
        .collect()
}

fn check_deprecated_config_and_env(root: &Path, raw: &serde_json::Value, findings: &mut Findings) {
    let deprecated = collect_deprecated_config_keys(raw);
    let deprecated_env = collect_deprecated_env_vars(root);
    if deprecated.is_empty() && deprecated_env.is_empty() {
        findings.ok("No deprecated config keys or env vars");
        return;
    }
    for (legacy, replacement) in deprecated.iter().chain(deprecated_env.iter()) {
        findings.warn(&format!("Deprecated: {legacy} (use {replacement} instead)"));
    }
}

fn custom_provider_endpoint_url(entry: &serde_json::Value) -> String {
    ["api", "base_url", "url"]
        .iter()
        .find_map(|key| entry.get(*key).and_then(serde_json::Value::as_str))
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

fn check_legacy_custom_providers(raw: &serde_json::Value, findings: &mut Findings) {
    let Some(legacy) = raw
        .get("custom_providers")
        .and_then(serde_json::Value::as_array)
    else {
        return;
    };
    let twins: std::collections::HashSet<String> = raw
        .get("providers")
        .and_then(serde_json::Value::as_object)
        .map(|providers| {
            providers
                .values()
                .filter(|entry| entry.is_object())
                .map(custom_provider_endpoint_url)
                .filter(|url| !url.is_empty())
                .collect()
        })
        .unwrap_or_default();
    for entry in legacy {
        if !entry.is_object() {
            continue;
        }
        let url = custom_provider_endpoint_url(entry);
        if url.is_empty() || twins.contains(&url) {
            continue;
        }
        let label = entry
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .unwrap_or(&url)
            .to_owned();
        findings.warn(&format!(
            "Legacy custom_providers entry '{label}' has no providers: twin"
        ));
        findings.info("Move it into config.yaml providers: as `providers.<key>.api: <url>` and delete it from the list");
    }
}

fn auth_store(root: &Path) -> Option<serde_json::Value> {
    fs::read_to_string(root.join("auth.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
}

/// Upstream `_check_gateway_supervision` s6/Windows halves: s6 static services + per-profile slots
/// live under a dedicated section; Windows reports duplicate Scheduled Task / Startup entries and
/// `--fix` removes the redundant Startup folder launcher when the task is registered. Other hosts
/// print nothing (preserving existing output).
fn check_service_supervision(root: &Path, fix: bool, findings: &mut Findings) {
    let os = crate::gateway_service::paths::TargetOs::detect();
    let backend = if os == crate::gateway_service::paths::TargetOs::Windows {
        crate::gateway_service::paths::ServiceBackend::Windows
    } else if crate::gateway_service::supervision::s6_running_default() {
        crate::gateway_service::paths::ServiceBackend::S6
    } else {
        return;
    };
    let state_root = crate::gateway_service::paths::state_root_for_profile(root);
    let profile = crate::gateway_service::paths::profile_name_for_root(root);
    let context = crate::gateway_service::paths::ServiceContext::from_environment(
        &state_root,
        root,
        profile.as_deref(),
        Some(backend),
        false,
        None,
    );
    let runner = crate::gateway_service::cli::real_runner();
    let Some(report) = crate::gateway_service::supervision::doctor_report(&context, &runner) else {
        return;
    };
    println!();
    match report.manager.as_str() {
        "s6" => println!("◆ s6 Supervision"),
        "windows" => println!("◆ Windows Gateway Autostart"),
        other => println!("◆ Service Supervision ({other})"),
    }
    if fix && report.manager == "windows" && !report.issues.is_empty() {
        let paths =
            crate::gateway_service::supervision::WindowsSupervisionPaths::from_context(&context);
        match crate::gateway_service::supervision::fix_windows_autostart(&runner, &paths) {
            Ok(removed) if !removed.is_empty() => {
                for path in removed {
                    findings.repaired(&format!("Removed redundant gateway login item: {path}"));
                }
                return;
            }
            Ok(_) => {}
            Err(error) => findings.warn(&format!(
                "Could not reconcile Windows gateway autostart: {error}"
            )),
        }
    }
    for check in &report.checks {
        match check.level {
            crate::gateway_service::supervision::CheckLevel::Ok => {
                findings.ok(&format!("{}: {}", check.name, check.detail));
            }
            crate::gateway_service::supervision::CheckLevel::Info => {
                findings.info(&format!("{}: {}", check.name, check.detail));
            }
            crate::gateway_service::supervision::CheckLevel::Warn => {
                findings.warn(&format!("{}: {}", check.name, check.detail));
            }
        }
    }
    findings.issues.extend(report.issues);
}

/// Upstream `_check_gateway_service_linger`: warn when a systemd user gateway service would stop
/// at logout. Only runs when a `hermes-gateway*.service` user unit exists (Linux).
fn check_gateway_linger(findings: &mut Findings) {
    if !cfg!(target_os = "linux") {
        return;
    }
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
        return;
    };
    let unit_dir = home.join(".config/systemd/user");
    let has_unit = fs::read_dir(&unit_dir).is_ok_and(|entries| {
        entries.filter_map(Result::ok).any(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.starts_with("hermes-gateway") && name.ends_with(".service")
        })
    });
    if !has_unit {
        return;
    }
    let user = std::env::var("USER").unwrap_or_default();
    let output = std::process::Command::new("loginctl")
        .args(["show-user", &user, "-p", "Linger"])
        .output();
    match output {
        Ok(output) if output.status.success() => {
            if String::from_utf8_lossy(&output.stdout).contains("Linger=yes") {
                findings.ok("Systemd linger enabled (gateway service survives logout)");
            } else {
                findings.warn("Systemd linger disabled (gateway may stop after logout)");
                findings.info("Run: sudo loginctl enable-linger $USER");
                findings.issues.push(
                    "Enable linger for the gateway user service: sudo loginctl enable-linger $USER"
                        .to_owned(),
                );
            }
        }
        _ => findings.warn("Could not verify systemd linger (loginctl unavailable)"),
    }
}
