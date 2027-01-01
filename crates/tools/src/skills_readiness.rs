//! Skill readiness: required environment variables, secret-capture seam, credential files and
//! setup notes.
//!
//! Ports `tools/skills_tool_setup.py` and the `_skill_readiness` slice of `tools/skills_tool.py`.
//! The secret prompt is a caller-injected callback (`SecretCapture`) so the tool layer can wire
//! CLI/gateway prompt surfaces without this module touching stdin; tests use a deterministic
//! callback that persists into the profile `.env`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use regex::Regex;
use serde_json::{Map, Value};

use crate::skills_tool::J;

pub const AVAILABLE: &str = "available";
pub const SETUP_NEEDED: &str = "setup_needed";
pub const UNSUPPORTED: &str = "unsupported";

const REMOTE_ENV_BACKENDS: [&str; 5] = ["docker", "modal", "ssh", "daytona", "vercel_sandbox"];

#[derive(Clone, Debug, PartialEq)]
pub struct RequiredEnv {
    pub name: String,
    pub prompt: String,
    pub help: Option<String>,
    pub required_for: Option<String>,
    pub optional: bool,
}

impl RequiredEnv {
    pub(crate) fn to_json(&self) -> J {
        let mut pairs = vec![
            ("name", J::S(self.name.clone())),
            ("prompt", J::S(self.prompt.clone())),
        ];
        if let Some(help) = &self.help {
            pairs.push(("help", J::S(help.clone())));
        }
        if let Some(required_for) = &self.required_for {
            pairs.push(("required_for", J::S(required_for.clone())));
        }
        if self.optional {
            pairs.push(("optional", J::B(true)));
        }
        J::O(pairs)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretCaptureRequest {
    pub skill_name: String,
    pub name: String,
    pub prompt: String,
    pub help: Option<String>,
    pub required_for: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretCaptureResponse {
    pub success: bool,
    pub skipped: bool,
}

impl SecretCaptureResponse {
    pub fn stored() -> Self {
        Self {
            success: true,
            skipped: false,
        }
    }

    pub fn skipped() -> Self {
        Self {
            success: true,
            skipped: true,
        }
    }
}

pub type SecretCapture = Arc<dyn Fn(&SecretCaptureRequest) -> SecretCaptureResponse + Send + Sync>;

/// Build a ready-to-attach [`SecretCapture`] callback over an injectable prompt function: the
/// returned value is trimmed (empty/`None` skips setup), persisted to the profile `.env` through
/// the shared atomic env writer, and reported as stored. Headless surfaces simply attach no
/// callback, keeping the existing fail-closed `setup_needed` path.
pub fn secret_capture_with_prompt<F>(profile: &Path, prompt: F) -> SecretCapture
where
    F: Fn(&SecretCaptureRequest) -> Option<String> + Send + Sync + 'static,
{
    let profile = profile.to_path_buf();
    Arc::new(move |request| {
        let Some(raw) = prompt(request) else {
            return SecretCaptureResponse::skipped();
        };
        let value = raw.trim();
        if value.is_empty() {
            return SecretCaptureResponse::skipped();
        }
        match hermes_config::env_file::set_env_value(&profile, &request.name, value) {
            Ok(()) => SecretCaptureResponse::stored(),
            Err(_) => SecretCaptureResponse {
                success: false,
                skipped: false,
            },
        }
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReadinessResult {
    pub required_environment_variables: Vec<RequiredEnv>,
    pub missing_required_environment_variables: Vec<String>,
    pub missing_credential_files: Vec<String>,
    pub setup_needed: bool,
    pub setup_skipped: bool,
    pub readiness_status: &'static str,
    pub setup_help: Option<String>,
    pub gateway_setup_hint: Option<String>,
    pub setup_note: Option<String>,
}

fn clean_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no" | "off"
        ),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
        _ => false,
    }
}

fn env_var_name_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").expect("env var name regex"))
}

fn as_dict_list(value: Option<&Value>) -> Vec<&Map<String, Value>> {
    match value {
        Some(Value::Object(map)) => vec![map],
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_object).collect(),
        _ => Vec::new(),
    }
}

/// Merge `required_environment_variables`, `setup.collect_secrets` and legacy
/// `prerequisites.env_vars` into one deduped, validated list (first entry wins).
pub fn get_required_environment_variables(frontmatter: &Map<String, Value>) -> Vec<RequiredEnv> {
    let setup = frontmatter.get("setup").and_then(Value::as_object);
    let setup_help = setup.and_then(|setup| clean_str(setup.get("help")));
    let legacy_raw = frontmatter
        .get("prerequisites")
        .and_then(Value::as_object)
        .and_then(|prereqs| prereqs.get("env_vars"));
    let legacy: Vec<&Value> = match legacy_raw {
        Some(Value::String(_)) => legacy_raw.into_iter().collect(),
        Some(Value::Array(items)) => items.iter().collect(),
        _ => Vec::new(),
    };

    // Each entry is normalized into the fields the upstream `entries` list carries:
    // name, prompt, help candidates (help/provider_url/url), required_for, optional.
    struct RawEntry {
        name: Option<String>,
        prompt: Option<String>,
        help_candidates: Vec<Option<String>>,
        required_for: Option<String>,
        optional: bool,
    }
    let mut entries: Vec<RawEntry> = Vec::new();
    for value in frontmatter
        .get("required_environment_variables")
        .map(|value| match value {
            Value::Object(_) => vec![value],
            Value::Array(items) => items.iter().collect(),
            _ => Vec::new(),
        })
        .unwrap_or_default()
    {
        match value {
            Value::String(name) => entries.push(RawEntry {
                name: Some(name.clone()),
                prompt: None,
                help_candidates: Vec::new(),
                required_for: None,
                optional: false,
            }),
            Value::Object(map) => entries.push(RawEntry {
                name: clean_str(map.get("name")),
                prompt: clean_str(map.get("prompt")),
                help_candidates: vec![
                    clean_str(map.get("help")),
                    clean_str(map.get("provider_url")),
                    clean_str(map.get("url")),
                ],
                required_for: clean_str(map.get("required_for")),
                optional: truthy(map.get("optional")),
            }),
            _ => {}
        }
    }
    if let Some(setup) = setup {
        for map in as_dict_list(setup.get("collect_secrets")) {
            entries.push(RawEntry {
                name: clean_str(map.get("env_var")),
                prompt: clean_str(map.get("prompt")),
                help_candidates: vec![
                    clean_str(map.get("provider_url")),
                    clean_str(map.get("url")),
                ],
                required_for: None,
                optional: false,
            });
        }
    }
    for value in legacy {
        entries.push(RawEntry {
            name: match value {
                Value::String(text) => Some(text.clone()),
                other => Some(other.to_string()),
            },
            prompt: None,
            help_candidates: Vec::new(),
            required_for: None,
            optional: false,
        });
    }

    let mut required: BTreeMap<String, RequiredEnv> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for entry in entries {
        let name = entry.name.unwrap_or_default().trim().to_owned();
        if name.is_empty() || required.contains_key(&name) || !env_var_name_re().is_match(&name) {
            continue;
        }
        let prompt = entry
            .prompt
            .filter(|text| !text.trim().is_empty())
            .map(|text| text.trim().to_owned())
            .unwrap_or_else(|| format!("Enter value for {name}"));
        let help = entry
            .help_candidates
            .into_iter()
            .flatten()
            .next()
            .or_else(|| setup_help.clone());
        let normalized = RequiredEnv {
            name: name.clone(),
            prompt,
            help,
            required_for: entry.required_for,
            optional: entry.optional,
        };
        order.push(name.clone());
        required.insert(name, normalized);
    }
    order
        .into_iter()
        .filter_map(|name| required.remove(&name))
        .collect()
}

fn env_file_snapshot(profile: &Path) -> BTreeMap<String, String> {
    let loaded = hermes_config::credentials::ProfileEnv::load_profile_only(profile);
    let mut values = BTreeMap::new();
    for name in loaded.names() {
        let value = loaded.resolve(&name, |_| None).unwrap_or_default();
        values.insert(name, value);
    }
    values
}

pub fn is_env_var_persisted(
    _profile: &Path,
    name: &str,
    snapshot: &BTreeMap<String, String>,
) -> bool {
    if let Some(value) = snapshot.get(name) {
        return !value.trim().is_empty();
    }
    // Fall through to the profile/process secret scope (process env, profile .env,
    // external secret sources) without ever treating an empty value as present.
    hermes_config::credentials::get(name).is_some_and(|value| !value.trim().is_empty())
}

fn is_gateway_surface() -> bool {
    truthy(
        std::env::var("HERMES_GATEWAY_SESSION")
            .ok()
            .map(Value::String)
            .as_ref(),
    ) || std::env::var("HERMES_SESSION_PLATFORM")
        .ok()
        .is_some_and(|value| !value.trim().is_empty())
}

fn is_interactive() -> bool {
    let value = std::env::var("HERMES_INTERACTIVE").unwrap_or_default();
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

fn display_home(profile: &Path) -> String {
    profile.display().to_string()
}

fn terminal_backend(profile: &Path) -> String {
    let loaded = hermes_config::credentials::ProfileEnv::load_profile_only(profile);
    loaded
        .resolve("TERMINAL_ENV", |name| std::env::var(name).ok())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

fn is_remote_backend(backend: &str) -> bool {
    REMOTE_ENV_BACKENDS.contains(&backend)
}

fn required_credential_files(frontmatter: &Map<String, Value>) -> Vec<String> {
    let Some(Value::Array(items)) = frontmatter.get("required_credential_files") else {
        return Vec::new();
    };
    let mut missing = Vec::new();
    for item in items {
        let Some(raw) = item.as_str().map(str::trim).filter(|path| !path.is_empty()) else {
            continue;
        };
        let expanded = hermes_config::skills::expand_path(raw);
        let path = if expanded.is_absolute() {
            expanded
        } else {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|home| Path::new(&home).join(&expanded))
                .unwrap_or(expanded)
        };
        if !path.is_file() {
            missing.push(raw.to_owned());
        }
    }
    missing
}

/// Resolve readiness fields and extras for one skill view.
pub fn resolve_readiness(
    profile: &Path,
    skill_name: &str,
    frontmatter: &Map<String, Value>,
    capture: Option<&SecretCapture>,
) -> ReadinessResult {
    let required_environment_variables = get_required_environment_variables(frontmatter);
    let snapshot = env_file_snapshot(profile);
    let initial_missing: Vec<&RequiredEnv> = required_environment_variables
        .iter()
        .filter(|entry| !entry.optional && !is_env_var_persisted(profile, &entry.name, &snapshot))
        .collect();

    let mut remaining_names: BTreeSet<String> = BTreeSet::new();
    let mut gateway_setup_hint = None;
    let mut setup_skipped = false;
    if !initial_missing.is_empty() {
        let missing_names: Vec<String> = initial_missing.iter().map(|e| e.name.clone()).collect();
        if capture.is_none() && is_gateway_surface() && !is_interactive() {
            gateway_setup_hint = Some(format!(
                "Secure secret entry is not available. Load this skill in the local CLI to be prompted, or add the key to {}/.env manually.",
                display_home(profile)
            ));
            remaining_names.extend(missing_names);
        } else if let Some(capture) = capture {
            for entry in &initial_missing {
                let request = SecretCaptureRequest {
                    skill_name: skill_name.to_owned(),
                    name: entry.name.clone(),
                    prompt: entry.prompt.clone(),
                    help: entry.help.clone(),
                    required_for: entry.required_for.clone(),
                };
                let response =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| capture(&request)))
                        .unwrap_or(SecretCaptureResponse {
                            success: false,
                            skipped: true,
                        });
                if !(response.success && !response.skipped) {
                    remaining_names.insert(entry.name.clone());
                }
            }
            setup_skipped = !remaining_names.is_empty();
        } else {
            remaining_names.extend(missing_names);
        }
    }

    // Re-read after capture: a successful callback may have persisted into `.env` or env.
    let refreshed = if initial_missing.is_empty() {
        snapshot
    } else {
        env_file_snapshot(profile)
    };
    let remaining: Vec<String> = required_environment_variables
        .iter()
        .filter(|entry| {
            !entry.optional
                && (remaining_names.contains(&entry.name)
                    || !is_env_var_persisted(profile, &entry.name, &refreshed))
        })
        .map(|entry| entry.name.clone())
        .collect();
    let missing_credential_files = required_credential_files(frontmatter);
    let setup_needed = !remaining.is_empty() || !missing_credential_files.is_empty();
    let setup_help = required_environment_variables
        .iter()
        .find_map(|entry| entry.help.clone());
    let mut setup_note = None;
    if setup_needed {
        let mut missing_items: Vec<String> = remaining
            .iter()
            .map(|name| format!("env ${name}"))
            .collect();
        missing_items.extend(
            missing_credential_files
                .iter()
                .map(|path| format!("file {path}")),
        );
        let missing_text = if missing_items.is_empty() {
            "required prerequisites".to_owned()
        } else {
            missing_items.join(", ")
        };
        let mut note = format!("Setup needed before using this skill: missing {missing_text}.");
        if let Some(help) = &setup_help {
            note.push(' ');
            note.push_str(help);
        }
        let backend = terminal_backend(profile);
        if is_remote_backend(&backend) {
            note.push_str(&format!(
                " {}-backed skills need these requirements available inside the remote environment as well.",
                backend.to_ascii_uppercase()
            ));
        }
        setup_note = Some(note);
    }
    ReadinessResult {
        required_environment_variables,
        missing_required_environment_variables: remaining,
        missing_credential_files,
        setup_needed,
        setup_skipped,
        readiness_status: if setup_needed {
            SETUP_NEEDED
        } else {
            AVAILABLE
        },
        setup_help,
        gateway_setup_hint,
        setup_note,
    }
}

impl ReadinessResult {
    /// Ordered `J` pairs matching upstream `fields` followed by `extras`.
    pub(crate) fn pairs(&self) -> Vec<(&'static str, J)> {
        let mut pairs: Vec<(&'static str, J)> = vec![
            (
                "required_environment_variables",
                J::A(
                    self.required_environment_variables
                        .iter()
                        .map(RequiredEnv::to_json)
                        .collect(),
                ),
            ),
            ("required_commands", J::A(Vec::new())),
            (
                "missing_required_environment_variables",
                J::strings(&self.missing_required_environment_variables),
            ),
            (
                "missing_credential_files",
                J::strings(&self.missing_credential_files),
            ),
            ("missing_required_commands", J::A(Vec::new())),
            ("setup_needed", J::B(self.setup_needed)),
            ("setup_skipped", J::B(self.setup_skipped)),
            ("readiness_status", J::S(self.readiness_status.to_owned())),
        ];
        if let Some(help) = &self.setup_help {
            pairs.push(("setup_help", J::S(help.clone())));
        }
        if let Some(hint) = &self.gateway_setup_hint {
            pairs.push(("gateway_setup_hint", J::S(hint.clone())));
        }
        if let Some(note) = &self.setup_note {
            pairs.push(("setup_note", J::S(note.clone())));
        }
        pairs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn normalizes_required_env_collect_secrets_and_legacy_prerequisites() {
        let frontmatter = map(json!({
            "required_environment_variables": [
                {"name": "TENOR_API_KEY", "prompt": "Tenor API key", "help": "Get a key", "required_for": "full functionality"},
                {"name": "bad name"},
                {"name": "OPTIONAL_KEY", "optional": true}
            ],
            "setup": {
                "help": "Default help",
                "collect_secrets": [
                    {"env_var": "EXTRA_KEY", "provider_url": "https://example.test/key"},
                    {"env_var": "TENOR_API_KEY", "prompt": "duplicate ignored"}
                ]
            },
            "prerequisites": {"env_vars": ["LEGACY_KEY"]}
        }));
        let parsed = get_required_environment_variables(&frontmatter);
        assert_eq!(
            parsed,
            vec![
                RequiredEnv {
                    name: "TENOR_API_KEY".into(),
                    prompt: "Tenor API key".into(),
                    help: Some("Get a key".into()),
                    required_for: Some("full functionality".into()),
                    optional: false,
                },
                RequiredEnv {
                    name: "OPTIONAL_KEY".into(),
                    prompt: "Enter value for OPTIONAL_KEY".into(),
                    help: Some("Default help".into()),
                    required_for: None,
                    optional: true,
                },
                RequiredEnv {
                    name: "EXTRA_KEY".into(),
                    prompt: "Enter value for EXTRA_KEY".into(),
                    help: Some("https://example.test/key".into()),
                    required_for: None,
                    optional: false,
                },
                RequiredEnv {
                    name: "LEGACY_KEY".into(),
                    prompt: "Enter value for LEGACY_KEY".into(),
                    help: Some("Default help".into()),
                    required_for: None,
                    optional: false,
                },
            ]
        );
    }

    #[test]
    fn missing_env_sets_setup_needed_and_capture_persists_or_skips() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        let frontmatter = map(json!({
            "required_environment_variables": [
                {"name": "RDM_DEPTH_KEY", "prompt": "Depth key", "help": "Get a key", "required_for": "testing"}
            ]
        }));
        let readiness = resolve_readiness(profile, "demo", &frontmatter, None);
        assert!(readiness.setup_needed);
        assert_eq!(
            readiness.missing_required_environment_variables,
            ["RDM_DEPTH_KEY"]
        );
        assert_eq!(readiness.readiness_status, SETUP_NEEDED);
        assert!(
            readiness
                .setup_note
                .as_deref()
                .unwrap()
                .contains("missing env $RDM_DEPTH_KEY")
        );
        assert!(
            readiness
                .setup_note
                .as_deref()
                .unwrap()
                .contains("Get a key")
        );

        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = std::sync::Arc::clone(&requests);
        let root = profile.to_path_buf();
        let capture: SecretCapture = Arc::new(move |request| {
            captured.lock().unwrap().push(request.clone());
            hermes_config::env_file::set_env_value(&root, &request.name, "stored-value").unwrap();
            SecretCaptureResponse::stored()
        });
        let readiness = resolve_readiness(profile, "demo", &frontmatter, Some(&capture));
        assert!(!readiness.setup_needed);
        assert!(!readiness.setup_skipped);
        assert_eq!(readiness.readiness_status, AVAILABLE);
        assert!(readiness.missing_required_environment_variables.is_empty());
        assert!(readiness.setup_note.is_none());
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].skill_name, "demo");
        assert_eq!(requests[0].help.as_deref(), Some("Get a key"));
        assert_eq!(requests[0].required_for.as_deref(), Some("testing"));

        // Skipping keeps setup_needed and flags setup_skipped.
        let frontmatter = map(json!({
            "prerequisites": {"env_vars": ["RDM_OTHER_KEY"]}
        }));
        let skip: SecretCapture = Arc::new(|_| SecretCaptureResponse::skipped());
        let skipped = resolve_readiness(profile, "demo", &frontmatter, Some(&skip));
        assert!(skipped.setup_needed);
        assert!(skipped.setup_skipped);
        assert_eq!(skipped.readiness_status, SETUP_NEEDED);
    }

    #[test]
    fn credential_files_and_remote_backend_note() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        let existing = profile.join("credentials.json");
        std::fs::write(&existing, "{}").unwrap();
        let frontmatter = map(json!({
            "required_credential_files": [existing.display().to_string(), "missing-cred.json"]
        }));
        let readiness = resolve_readiness(profile, "demo", &frontmatter, None);
        assert!(readiness.setup_needed);
        assert_eq!(readiness.missing_credential_files, ["missing-cred.json"]);
        assert!(
            readiness
                .setup_note
                .as_deref()
                .unwrap()
                .contains("missing file missing-cred.json")
        );
    }

    #[test]
    fn secret_capture_with_prompt_persists_trimmed_values_and_skips_empty() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        let prompt = |request: &SecretCaptureRequest| match request.name.as_str() {
            "RDM_PROMPT_KEY" => Some("  stored-from-prompt  ".to_owned()),
            "RDM_EMPTY_KEY" => Some("   ".to_owned()),
            _ => None,
        };
        let capture = secret_capture_with_prompt(profile, prompt);
        let stored = capture(&SecretCaptureRequest {
            skill_name: "demo".to_owned(),
            name: "RDM_PROMPT_KEY".to_owned(),
            prompt: "Key".to_owned(),
            help: None,
            required_for: None,
        });
        assert_eq!(stored, SecretCaptureResponse::stored());
        let env_text = std::fs::read_to_string(profile.join(".env")).unwrap();
        assert!(
            env_text.contains("RDM_PROMPT_KEY=stored-from-prompt"),
            "{env_text}"
        );
        let skipped = capture(&SecretCaptureRequest {
            skill_name: "demo".to_owned(),
            name: "RDM_EMPTY_KEY".to_owned(),
            prompt: "Key".to_owned(),
            help: None,
            required_for: None,
        });
        assert_eq!(skipped, SecretCaptureResponse::skipped());
        let cancelled = capture(&SecretCaptureRequest {
            skill_name: "demo".to_owned(),
            name: "RDM_CANCELLED_KEY".to_owned(),
            prompt: "Key".to_owned(),
            help: None,
            required_for: None,
        });
        assert_eq!(cancelled, SecretCaptureResponse::skipped());
        let frontmatter = map(json!({
            "required_environment_variables": ["RDM_PROMPT_KEY"]
        }));
        let ready = resolve_readiness(profile, "demo", &frontmatter, Some(&capture));
        assert!(!ready.setup_needed);
        assert_eq!(ready.readiness_status, AVAILABLE);
    }
}
