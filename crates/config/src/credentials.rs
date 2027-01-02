//! Credential and environment resolution for the selected profile.
//!
//! Mirrors upstream `hermes_cli.env_loader` / `hermes_cli.config.get_env_value`: the selected
//! profile's own `.env` overrides stale shell exports, `.op.env` fills gaps, the project
//! directory's `.env` is a dev fallback (fills gaps when the profile has a `.env`, overrides the
//! process environment when it does not), and the administrator-managed `.env` wins last.
//! Other profiles' files are never read, values interpolate `${VAR}` / `${VAR:-default}` as
//! python-dotenv does, and launch-only keys can only come from the real process environment.
//! Values are resolved into an explicit map; the process environment is never mutated.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const ENV_FILE: &str = ".env";
const OP_ENV_FILE: &str = ".op.env";
const MAX_ENV_BYTES: u64 = 1024 * 1024;
const CREDENTIAL_SUFFIXES: [&str; 4] = ["_API_KEY", "_TOKEN", "_SECRET", "_KEY"];
/// Upstream `LAUNCH_ONLY_ENV_KEYS`: only the real launch environment may set these.
const LAUNCH_ONLY: [&str; 4] = [
    "HERMES_MANAGED_DIR",
    "HERMES_HOME",
    "GATEWAY_STATUS_REPORT_URL",
    "HERMES_INSTALL_STATE_DIR",
];
/// Upstream `_SPAWN_CREDENTIAL_KEYS`: a parent-minted per-process credential wins over `.env`.
const SPAWN_CREDENTIAL_KEYS: [&str; 1] = ["HERMES_DASHBOARD_SESSION_TOKEN"];

#[derive(Clone)]
struct Layer {
    assignments: Vec<(String, Option<String>)>,
    /// `override=True` in upstream `_load_dotenv_with_fallback`: file values replace the
    /// current environment (including earlier lines of the same layer).
    override_layer: bool,
}

/// The key/value pairs the profile's dotenv layers define. Debug output never shows values.
#[derive(Clone, Default)]
pub struct ProfileEnv {
    layers: Vec<Layer>,
    root: Option<PathBuf>,
}

impl std::fmt::Debug for ProfileEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut names: Vec<_> = self
            .layers
            .iter()
            .flat_map(|layer| layer.assignments.iter().map(|(name, _)| name.as_str()))
            .filter(|name| !is_launch_only(name))
            .collect();
        names.sort();
        names.dedup();
        f.debug_struct("ProfileEnv").field("keys", &names).finish()
    }
}

fn is_launch_only(name: &str) -> bool {
    LAUNCH_ONLY.contains(&name.to_ascii_uppercase().as_str())
}

fn is_spawn_credential(name: &str) -> bool {
    SPAWN_CREDENTIAL_KEYS.contains(&name)
}

impl ProfileEnv {
    /// Load only the profile's own `.env` layer; project, managed and process layers are excluded.
    /// Used by the profile secret scope so a hook sees the target profile's secrets and never a
    /// caller shell fallback.
    pub fn load_profile_only(profile_root: &Path) -> Self {
        let user_path = profile_root.join(ENV_FILE);
        let mut layers = Vec::new();
        // A profile a plugin runs elsewhere owns its home; no host reader opens its `.env`.
        if !crate::profiles_run_elsewhere::home_runs_elsewhere(profile_root)
            && let Some(assignments) = read_env_file(&user_path, "profile .env")
        {
            layers.push(Layer {
                assignments,
                override_layer: true,
            });
        }
        Self { layers, root: None }
    }

    /// Read the profile's `.env`, `.op.env`, the project directory's `.env` and the
    /// administrator-managed `.env` (from `$HERMES_MANAGED_DIR`, launch-only).
    pub fn load(profile_root: &Path) -> Self {
        let project_env = std::env::current_dir().ok().map(|dir| dir.join(ENV_FILE));
        let managed_env = std::env::var("HERMES_MANAGED_DIR")
            .ok()
            .map(|dir| dir.trim().to_owned())
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .filter(|dir| dir.is_dir())
            .map(|dir| dir.join(ENV_FILE));
        let process_op_token = std::env::var("OP_SERVICE_ACCOUNT_TOKEN")
            .ok()
            .is_some_and(|value| !value.is_empty());
        let mut env = Self::load_layers(
            profile_root,
            project_env.as_deref(),
            managed_env.as_deref(),
            process_op_token,
        );
        env.root = Some(profile_root.to_path_buf());
        env
    }

    /// Names defined by any of the profile's dotenv layers (values are not exposed).
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .layers
            .iter()
            .flat_map(|layer| layer.assignments.iter())
            .filter(|(name, value)| value.is_some() && !is_launch_only(name))
            .map(|(name, _)| name.clone())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Load the layered dotenv files. Only regular, non-symlink files up to 1 MiB are read.
    fn load_layers(
        profile_root: &Path,
        project_env: Option<&Path>,
        managed_env: Option<&Path>,
        process_op_token: bool,
    ) -> Self {
        let mut layers = Vec::new();
        let elsewhere = crate::profiles_run_elsewhere::home_runs_elsewhere(profile_root);
        let user_path = profile_root.join(ENV_FILE);
        let has_user_env = !elsewhere
            && fs::symlink_metadata(&user_path)
                .is_ok_and(|metadata| metadata.file_type().is_file());
        if !elsewhere && let Some(assignments) = read_env_file(&user_path, "profile .env") {
            layers.push(Layer {
                assignments,
                override_layer: true,
            });
        }
        // `.op.env` comes AFTER `.env` so `.env` wins; override=False lets a shell/systemd
        // `OP_SERVICE_ACCOUNT_TOKEN` win and only fills gaps. A marked home's `.op.env` counts as
        // absent too (upstream `load_hermes_dotenv`).
        let op_path = profile_root.join(OP_ENV_FILE);
        if !elsewhere
            && !process_op_token
            && let Some(assignments) = read_env_file(&op_path, "profile .op.env")
        {
            layers.push(Layer {
                assignments,
                override_layer: false,
            });
        }
        if let Some(project) = project_env
            && project != user_path
            && let Some(assignments) = read_env_file(project, "project .env")
        {
            layers.push(Layer {
                assignments,
                // A project `.env` only fills gaps when the profile has its own `.env`;
                // otherwise it overrides the process environment like a dev fallback.
                override_layer: !has_user_env,
            });
        }
        if let Some(managed) = managed_env
            && managed != user_path
            && managed != project_env.unwrap_or_else(|| Path::new(""))
            && let Some(assignments) = read_env_file(managed, "managed .env")
        {
            layers.push(Layer {
                assignments,
                override_layer: true,
            });
        }
        Self { layers, root: None }
    }

    /// A single dotenv layer with upstream's user-file precedence.
    pub fn parse(text: &str) -> Self {
        Self {
            layers: vec![Layer {
                assignments: parse_dotenv(text),
                override_layer: true,
            }],
            root: None,
        }
    }

    /// Resolved values of every key defined by the dotenv layers (for the external secret-source
    /// environment view). Launch-only keys are already excluded by `effective`.
    pub(crate) fn resolved_assignments(
        &self,
        process: impl Fn(&str) -> Option<String>,
    ) -> BTreeMap<String, String> {
        self.effective(&process).into_iter().collect()
    }

    #[cfg(test)]
    pub fn has_key(&self, name: &str) -> bool {
        !is_launch_only(name)
            && self.layers.iter().any(|layer| {
                layer
                    .assignments
                    .iter()
                    .any(|(key, value)| key == name && value.is_some())
            })
    }

    /// Resolve the layered dotenv files against `process`: files of an `override` layer replace
    /// earlier values; gap-filling layers only supply names the environment does not define.
    fn effective(&self, process: &impl Fn(&str) -> Option<String>) -> HashMap<String, String> {
        let mut current: HashMap<String, String> = HashMap::new();
        for layer in &self.layers {
            let mut resolved: HashMap<String, Option<String>> = HashMap::new();
            let mut order: Vec<String> = Vec::new();
            for (name, value) in &layer.assignments {
                if !resolved.contains_key(name) {
                    order.push(name.clone());
                }
                let Some(raw) = value else {
                    resolved.insert(name.clone(), None);
                    continue;
                };
                let lookup = |var: &str, default: Option<&str>| -> String {
                    if layer.override_layer {
                        match resolved.get(var) {
                            Some(Some(value)) => return value.clone(),
                            Some(None) => return String::new(),
                            None => {}
                        }
                        if let Some(value) = current.get(var) {
                            return value.clone();
                        }
                        if let Some(value) = process(var) {
                            return value;
                        }
                    } else {
                        if let Some(value) = current.get(var) {
                            return value.clone();
                        }
                        if let Some(value) = process(var) {
                            return value;
                        }
                        match resolved.get(var) {
                            Some(Some(value)) => return value.clone(),
                            Some(None) => return String::new(),
                            None => {}
                        }
                    }
                    default.unwrap_or("").to_owned()
                };
                let expanded = expand_dotenv_value(raw, &lookup);
                resolved.insert(name.clone(), Some(expanded));
            }
            for name in order {
                let Some(Some(value)) = resolved.get(&name) else {
                    continue;
                };
                if is_launch_only(&name) {
                    continue;
                }
                if is_spawn_credential(&name)
                    && !current.contains_key(&name)
                    && process(&name).is_some_and(|value| !value.is_empty())
                {
                    continue;
                }
                let value = clean(&name, value.clone());
                if layer.override_layer
                    || (!current.contains_key(&name) && process(&name).is_none())
                {
                    current.insert(name, value);
                }
            }
        }
        current
    }

    /// Resolve `name` as upstream does after a load: a non-blank `.env` value beats the process
    /// value; an empty or absent `.env` assignment falls through to the process environment.
    pub fn resolve(&self, name: &str, process: impl Fn(&str) -> Option<String>) -> Option<String> {
        if let Some(root) = &self.root
            && let Some(value) = crate::secret_sources::lookup_applied_secret(root, name)
        {
            return Some(clean(name, value));
        }
        let current = self.effective(&process);
        let value = current
            .get(name)
            .filter(|value| !value.trim().is_empty())
            .cloned()
            .or_else(|| process(name));
        value.map(|value| clean(name, value))
    }
}

/// Upstream strips non-ASCII from credential-named variables, since they become HTTP headers.
fn clean(name: &str, value: String) -> String {
    if value.is_ascii()
        || !CREDENTIAL_SUFFIXES
            .iter()
            .any(|suffix| name.ends_with(suffix))
    {
        return value;
    }
    eprintln!("Warning: {name} contained non-ASCII characters; they were stripped");
    value.chars().filter(char::is_ascii).collect()
}

/// Parse `.env` text into a key/value map (used by the managed-scope `.env` loader).
pub fn parse_env_map(text: &str) -> BTreeMap<String, String> {
    parse_dotenv(text)
        .into_iter()
        .filter_map(|(name, value)| {
            let value = value?;
            if LAUNCH_ONLY.contains(&name.to_ascii_uppercase().as_str()) {
                return None;
            }
            Some((name, value))
        })
        .collect()
}

fn decode(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => bytes.iter().map(|&byte| char::from(byte)).collect(),
    }
}

/// Read one bounded regular, non-symlink dotenv file. An absent file contributes nothing; an
/// invalid or unreadable file contributes nothing and warns without ever printing values.
fn read_env_file(path: &Path, label: &str) -> Option<Vec<(String, Option<String>)>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("Warning: {label} is unreadable; ignoring it");
            }
            return None;
        }
    };
    if !metadata.file_type().is_file() || metadata.len() > MAX_ENV_BYTES {
        eprintln!("Warning: {label} is not a regular file under 1 MiB; ignoring it");
        return None;
    }
    let mut bytes = Vec::new();
    let read =
        fs::File::open(path).and_then(|file| file.take(MAX_ENV_BYTES + 1).read_to_end(&mut bytes));
    if read.is_err() {
        eprintln!("Warning: {label} is unreadable; ignoring it");
        return None;
    }
    Some(parse_dotenv(&decode(&bytes)))
}

/// Expand python-dotenv `variables.parse_variables` syntax: `${NAME}` and `${NAME:-default}`.
/// The regex is `\$\{(?P<name>[^\}:]*)(?::-(?P<default>[^\}]*))?\}`; an unmatched `$`/template
/// stays literal. `lookup` receives the default separately so an explicitly present empty value
/// wins over the default, as python-dotenv's `Mapping.get(name, default)` does.
fn expand_dotenv_value(raw: &str, lookup: &impl Fn(&str, Option<&str>) -> String) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::new();
    let mut pos = 0;
    while pos < chars.len() {
        if chars[pos] == '$' && chars.get(pos + 1) == Some(&'{') {
            let mut cursor = pos + 2;
            let mut name = String::new();
            let mut matched: Option<(usize, Option<String>)> = None;
            while cursor < chars.len() {
                let c = chars[cursor];
                if c == '}' {
                    matched = Some((cursor, None));
                    break;
                }
                if c == ':' {
                    if chars.get(cursor + 1) == Some(&'-') {
                        let mut d = cursor + 2;
                        let mut default = String::new();
                        while d < chars.len() {
                            if chars[d] == '}' {
                                matched = Some((d, Some(default)));
                                break;
                            }
                            default.push(chars[d]);
                            d += 1;
                        }
                    }
                    break;
                }
                name.push(c);
                cursor += 1;
            }
            if let Some((end, default)) = matched {
                out.push_str(&lookup(&name, default.as_deref()));
                pos = end + 1;
                continue;
            }
        }
        out.push(chars[pos]);
        pos += 1;
    }
    out
}

/// Tokenizer matching python-dotenv with interpolation off: `export` prefix, comments, quoted
/// (possibly multi-line) values, bare keys (no value). Malformed lines are skipped. Values are
/// interpolated later by [`ProfileEnv::effective`], per layer and in file order.
fn parse_dotenv(text: &str) -> Vec<(String, Option<String>)> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut pos = 0;
    let blank = |c: char| c == ' ' || c == '\t';
    let skip_line = |mut pos: usize| {
        while pos < chars.len() && chars[pos] != '\n' && chars[pos] != '\r' {
            pos += 1;
        }
        pos
    };
    while pos < chars.len() {
        if chars[pos].is_whitespace() {
            pos += 1;
            continue;
        }
        if chars[pos] == '#' {
            pos = skip_line(pos);
            continue;
        }
        let line_start = pos;
        if chars[pos..].starts_with(&['e', 'x', 'p', 'o', 'r', 't'])
            && chars.get(pos + 6).is_some_and(|&c| blank(c))
        {
            pos += 6;
            while pos < chars.len() && blank(chars[pos]) {
                pos += 1;
            }
        }
        let key: String;
        if chars.get(pos) == Some(&'\'') {
            let end = chars[pos + 1..]
                .iter()
                .position(|&c| c == '\'' || c == '\n' || c == '\r');
            match end {
                Some(offset) if chars[pos + 1 + offset] == '\'' => {
                    key = chars[pos + 1..pos + 1 + offset].iter().collect();
                    pos += offset + 2;
                }
                _ => {
                    pos = skip_line(line_start);
                    continue;
                }
            }
        } else {
            let start = pos;
            while pos < chars.len()
                && !chars[pos].is_whitespace()
                && !matches!(chars[pos], '=' | '#')
            {
                pos += 1;
            }
            key = chars[start..pos].iter().collect();
        }
        if key.is_empty() {
            pos = skip_line(line_start);
            continue;
        }
        while pos < chars.len() && blank(chars[pos]) {
            pos += 1;
        }
        let mut value = None;
        let mut ok = true;
        if chars.get(pos) == Some(&'=') {
            pos += 1;
            while pos < chars.len() && blank(chars[pos]) {
                pos += 1;
            }
            match chars.get(pos) {
                Some(&quote @ ('\'' | '"')) => match quoted(&chars, pos, quote) {
                    Some((parsed, next)) => {
                        value = Some(parsed);
                        pos = next;
                    }
                    None => ok = false,
                },
                _ => {
                    let end = skip_line(pos);
                    let raw: String = chars[pos..end].iter().collect();
                    value = Some(strip_inline_comment(&raw));
                    pos = end;
                }
            }
        }
        if ok {
            while pos < chars.len() && blank(chars[pos]) {
                pos += 1;
            }
            ok = pos >= chars.len() || matches!(chars[pos], '#' | '\n' | '\r');
        }
        if ok {
            out.push((key, value));
        }
        pos = skip_line(pos);
    }
    out
}

fn quoted(chars: &[char], start: usize, quote: char) -> Option<(String, usize)> {
    let mut value = String::new();
    let mut pos = start + 1;
    while pos < chars.len() {
        let c = chars[pos];
        if c == quote {
            return Some((value, pos + 1));
        }
        if c == '\\'
            && let Some(&next) = chars.get(pos + 1)
        {
            let decoded = match (quote, next) {
                (_, '\\') => Some('\\'),
                (_, '\'') => Some('\''),
                ('"', '"') => Some('"'),
                ('"', 'n') => Some('\n'),
                ('"', 't') => Some('\t'),
                ('"', 'r') => Some('\r'),
                ('"', 'a') => Some('\u{7}'),
                ('"', 'b') => Some('\u{8}'),
                ('"', 'f') => Some('\u{c}'),
                ('"', 'v') => Some('\u{b}'),
                _ => None,
            };
            if let Some(decoded) = decoded {
                value.push(decoded);
                pos += 2;
                continue;
            }
        }
        value.push(c);
        pos += 1;
    }
    None
}

fn strip_inline_comment(raw: &str) -> String {
    let mut end = raw.len();
    let mut previous_blank = false;
    for (index, c) in raw.char_indices() {
        if c == '#' && previous_blank {
            end = index;
            break;
        }
        previous_blank = c.is_whitespace();
    }
    raw[..end].trim_end().to_owned()
}

static ACTIVE: Mutex<Option<Arc<ProfileEnv>>> = Mutex::new(None);

static ACTIVE_ROOT: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

/// The profile root [`activate`] last bound the process to.
pub fn active_root() -> Option<std::path::PathBuf> {
    ACTIVE_ROOT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Bind the process to the selected profile: load its `.env` once. A later selection replaces it.
pub fn activate(profile_root: &Path) {
    *ACTIVE_ROOT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(profile_root.to_path_buf());
    let env = Arc::new(ProfileEnv::load(profile_root));
    *ACTIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(env);
}

fn process(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Resolve `name` through the selected profile's `.env`, then the process environment.
pub fn get(name: &str) -> Option<String> {
    let active = ACTIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    match active {
        Some(env) => env.resolve(name, process),
        None => {
            if let Some(root) = active_root()
                && let Some(value) = crate::secret_sources::lookup_applied_secret(&root, name)
            {
                return Some(clean(name, value));
            }
            process(name).map(|value| clean(name, value))
        }
    }
}

/// Like [`get`], trimmed and `None` when blank: for credentials and other settings.
pub fn secret(name: &str) -> Option<String> {
    get(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Recursively expand `${VAR}` / `${env:VAR}` in string values, as upstream `_expand_env_vars`.
/// Keys and non-strings are untouched; unresolved or non-env secret references stay verbatim.
pub fn expand_env_refs(
    value: &serde_json::Value,
    lookup: impl Fn(&str) -> Option<String> + Copy,
) -> serde_json::Value {
    match value {
        serde_json::Value::String(text) => {
            serde_json::Value::String(expand_config_refs(text, lookup))
        }
        serde_json::Value::Array(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|item| expand_env_refs(item, lookup))
                .collect(),
        ),
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), expand_env_refs(item, lookup)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn expand_config_refs(text: &str, lookup: impl Fn(&str) -> Option<String> + Copy) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        // `$`/`{`/`}` are ASCII, so these byte offsets always sit on char boundaries.
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(close) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let trimmed = after[..close].trim();
        let name = if let Some(name) = trimmed.strip_prefix("env:") {
            Some(name.trim()).filter(|name| !name.is_empty())
        } else if is_non_env_secret_ref(trimmed) {
            None
        } else {
            Some(trimmed)
        };
        match name.and_then(|name| lookup(name).filter(|value| !value.is_empty())) {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[start..start + 2 + close + 1]),
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

/// A `source:NAME` body other than `env:` is an external secret source this resolver cannot read.
fn is_non_env_secret_ref(body: &str) -> bool {
    if !body.contains(':') {
        return false;
    }
    let mut chars = body.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() {
        return false;
    }
    body.split_once(':').is_some_and(|(source, _)| {
        source
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn proc(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn dotenv_value_is_used_and_overrides_process() {
        let env = ProfileEnv::parse("OPENAI_API_KEY=from-file\n");
        assert_eq!(
            env.resolve("OPENAI_API_KEY", proc(&[("OPENAI_API_KEY", "from-shell")])),
            Some("from-file".into())
        );
        assert_eq!(
            env.resolve("OTHER", proc(&[("OTHER", "shell")])),
            Some("shell".into())
        );
        assert_eq!(env.resolve("MISSING", proc(&[])), None);
    }

    #[test]
    fn blank_dotenv_value_falls_through_to_process() {
        let env = ProfileEnv::parse("K=\nL=  \n");
        assert_eq!(
            env.resolve("K", proc(&[("K", "shell")])),
            Some("shell".into())
        );
        assert_eq!(
            env.resolve("L", proc(&[("L", "shell")])),
            Some("shell".into())
        );
    }

    #[test]
    fn launch_only_keys_never_come_from_dotenv() {
        let env = ProfileEnv::parse("HERMES_HOME=/evil\nhermes_managed_dir=/evil\n");
        assert_eq!(env.resolve("HERMES_HOME", proc(&[])), None);
        assert!(!env.has_key("hermes_managed_dir"));
    }

    #[test]
    fn parser_handles_dotenv_syntax_and_skips_malformed_lines() {
        let text = "\u{feff}# comment\nexport A=1\nB = two # trailing\nC=\"x\\ny\"\nE=\"multi\nline\"\n=nokey\nBARE\nF=a#b\nG=\"unterminated\n";
        let env = ProfileEnv::parse(text);
        let get = |k: &str| env.resolve(k, proc(&[]));
        assert_eq!(get("A").as_deref(), Some("1"));
        assert_eq!(get("B").as_deref(), Some("two"));
        assert_eq!(get("C").as_deref(), Some("x\ny"));
        assert_eq!(get("E").as_deref(), Some("multi\nline"));
        assert_eq!(get("F").as_deref(), Some("a#b"));
        assert!(!env.has_key("BARE"));
        assert!(!env.has_key("G"));
        assert!(!env.has_key(""));
    }

    #[test]
    fn dotenv_values_interpolate_like_python_dotenv() {
        let env = ProfileEnv::parse(
            "BASE=sk-live\nA=${BASE}-suffix\nB=${UNSET:-fallback}/x\nC=${MISSING:-fallback}/y\nD=${MISSING}\nF=${BASE:-file-default}\nEMPTY=\nG=${EMPTY:-fallback}/z\nPLAIN=lit$eral\nBAD=${BROKEN:value}\nQUOTED=\"${BASE}/x\"\n",
        );
        let get = |k: &str| env.resolve(k, proc(&[("UNSET", "")]));
        assert_eq!(get("A").as_deref(), Some("sk-live-suffix"));
        // An explicitly present empty process value wins over `:-default`, as in python-dotenv.
        assert_eq!(get("B").as_deref(), Some("/x"));
        assert_eq!(get("C").as_deref(), Some("fallback/y"));
        // Missing process variable without a default expands to empty (blank resolves as absent).
        assert_eq!(get("D").as_deref(), None);
        assert_eq!(get("F").as_deref(), Some("sk-live"));
        // A prior line's explicit empty value is present, so `:-default` does not kick in.
        assert_eq!(get("G").as_deref(), Some("/z"));
        assert_eq!(get("PLAIN").as_deref(), Some("lit$eral"));
        assert_eq!(get("BAD").as_deref(), Some("${BROKEN:value}"));
        assert_eq!(get("QUOTED").as_deref(), Some("sk-live/x"));
    }

    #[test]
    fn later_lines_see_earlier_lines_and_unset_defaults_distinguish_empty() {
        let env = ProfileEnv::parse(
            "A=${UNSET:-fallback}\nEMPTY=\nB=${EMPTY:-not-used}/b\nC=${EMPTY}-c\nD=${A}/d\n",
        );
        let get = |k: &str| env.resolve(k, proc(&[]));
        assert_eq!(get("A").as_deref(), Some("fallback"));
        assert_eq!(get("B").as_deref(), Some("/b"));
        assert_eq!(get("C").as_deref(), Some("-c"));
        assert_eq!(get("D").as_deref(), Some("fallback/d"));
    }

    #[test]
    fn layered_files_follow_upstream_precedence_and_interpolation() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let managed = root.path().join("managed");
        let project = root.path().join("project/.env");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&managed).unwrap();
        fs::create_dir_all(project.parent().unwrap()).unwrap();
        fs::write(
            home.join(".env"),
            "CC_A=user\nCC_B=user\nXPATH=/x:${PATH}\n",
        )
        .unwrap();
        fs::write(home.join(".op.env"), "CC_B=op\nCC_E=op\n").unwrap();
        fs::write(
            &project,
            "CC_B=project\nCC_C=project\nCC_D=project\nYPATH=/p:${XPATH}\n",
        )
        .unwrap();
        fs::write(managed.join(".env"), "CC_C=managed\n").unwrap();
        let env =
            ProfileEnv::load_layers(&home, Some(&project), Some(&managed.join(".env")), false);
        let process = proc(&[("CC_A", "process"), ("CC_D", "process"), ("PATH", "/bin")]);
        let get = |name: &str| env.resolve(name, &process);
        assert_eq!(get("CC_A").as_deref(), Some("user"));
        assert_eq!(get("CC_B").as_deref(), Some("user"));
        assert_eq!(get("CC_C").as_deref(), Some("managed"));
        assert_eq!(get("CC_D").as_deref(), Some("process"));
        assert_eq!(get("CC_E").as_deref(), Some("op"));
        assert_eq!(get("XPATH").as_deref(), Some("/x:/bin"));
        assert_eq!(get("YPATH").as_deref(), Some("/p:/x:/bin"));

        // Without a profile `.env`, the project `.env` overrides the process and interpolation
        // resolves against the process environment.
        let empty_home = root.path().join("empty");
        fs::create_dir_all(&empty_home).unwrap();
        let env = ProfileEnv::load_layers(&empty_home, Some(&project), None, false);
        assert_eq!(env.resolve("CC_D", &process).as_deref(), Some("project"));
        fs::write(
            &project,
            "REF=${FROM_PROCESS:-fallback}\nMISSING=${UNSET:-default}\n",
        )
        .unwrap();
        let env = ProfileEnv::load_layers(&empty_home, Some(&project), None, false);
        assert_eq!(
            env.resolve("REF", proc(&[("FROM_PROCESS", "shell")]))
                .as_deref(),
            Some("shell")
        );
        assert_eq!(
            env.resolve("MISSING", proc(&[])).as_deref(),
            Some("default")
        );
    }

    #[test]
    fn op_env_is_skipped_when_a_process_token_exists() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join(".env"), "BASE=from-env\n").unwrap();
        fs::write(
            home.join(".op.env"),
            "OP_SERVICE_ACCOUNT_TOKEN=t\nBASE=from-op\n",
        )
        .unwrap();
        let loaded = ProfileEnv::load_layers(&home, None, None, false);
        assert_eq!(
            loaded.resolve("BASE", proc(&[])).as_deref(),
            Some("from-env")
        );
        assert_eq!(
            loaded
                .resolve("OP_SERVICE_ACCOUNT_TOKEN", proc(&[]))
                .as_deref(),
            Some("t")
        );
        let skipped = ProfileEnv::load_layers(&home, None, None, true);
        assert_eq!(
            skipped
                .resolve("OP_SERVICE_ACCOUNT_TOKEN", proc(&[]))
                .as_deref(),
            None
        );
        let custom_home = root.path().join("custom");
        fs::create_dir_all(&custom_home).unwrap();
        fs::write(custom_home.join(".op.env"), "ONLY_OP=from-op\n").unwrap();
        let env = ProfileEnv::load_layers(&custom_home, None, None, false);
        assert_eq!(
            env.resolve("ONLY_OP", proc(&[])).as_deref(),
            Some("from-op")
        );
    }

    #[test]
    fn credential_values_lose_non_ascii_only_for_credential_names() {
        let env = ProfileEnv::parse("MY_API_KEY=ab\u{200b}cd\nNOTE=caf\u{e9}\n");
        assert_eq!(env.resolve("MY_API_KEY", proc(&[])), Some("abcd".into()));
        assert_eq!(env.resolve("NOTE", proc(&[])), Some("caf\u{e9}".into()));
    }

    #[test]
    fn profiles_are_isolated_and_files_must_be_regular() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        fs::write(a.path().join(".env"), "SHARED_KEY=alpha\n").unwrap();
        fs::write(b.path().join(".env"), "SHARED_KEY=bravo\n").unwrap();
        assert_eq!(
            ProfileEnv::load_layers(a.path(), None, None, false).resolve("SHARED_KEY", proc(&[])),
            Some("alpha".into())
        );
        assert_eq!(
            ProfileEnv::load_layers(b.path(), None, None, false).resolve("SHARED_KEY", proc(&[])),
            Some("bravo".into())
        );
        let c = tempfile::tempdir().unwrap();
        assert_eq!(
            ProfileEnv::load_layers(c.path(), None, None, false).resolve("SHARED_KEY", proc(&[])),
            None
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(a.path().join(".env"), c.path().join(".env")).unwrap();
            assert_eq!(
                ProfileEnv::load_layers(c.path(), None, None, false)
                    .resolve("SHARED_KEY", proc(&[])),
                None
            );
        }
    }

    #[test]
    fn debug_never_prints_values() {
        let env = ProfileEnv::parse("TOKEN_X=super-secret-value\n");
        let shown = format!("{env:?}");
        assert!(shown.contains("TOKEN_X") && !shown.contains("super-secret-value"));
    }
}

#[cfg(test)]
mod expand_tests {
    use super::*;
    use serde_json::json;

    fn lookup(name: &str) -> Option<String> {
        (name == "SET").then(|| "v".to_owned())
    }

    #[test]
    fn expansion_is_utf8_safe_and_leaves_unresolved_refs_verbatim() {
        let value = json!({"a": "héllo ${SET} ü ${UNSET} ${env:SET} ${env:UNSET} ${vault:x} ${open", "n": 3});
        let out = expand_env_refs(&value, lookup);
        assert_eq!(
            out["a"],
            "héllo v ü ${UNSET} v ${env:UNSET} ${vault:x} ${open"
        );
        assert_eq!(out["n"], 3);
        assert_eq!(expand_env_refs(&json!("日本${SET}語"), lookup), "日本v語");
    }

    #[test]
    fn marked_home_withholds_profile_env_but_process_env_still_answers() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let home = root.join("profiles/ops");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("config.yaml"), "{}\n").unwrap();
        fs::write(
            home.join(".env"),
            "MARKED_KEY=from-home\nMARKED_OTHER=second\n",
        )
        .unwrap();
        fs::write(home.join(".op.env"), "MARKED_OP=from-op\n").unwrap();

        let resolved = |env: &ProfileEnv| env.resolved_assignments(|_| None);
        let loaded = ProfileEnv::load(&home);
        assert_eq!(
            resolved(&loaded).get("MARKED_KEY").map(String::as_str),
            Some("from-home")
        );
        assert_eq!(
            resolved(&ProfileEnv::load_profile_only(&home))
                .get("MARKED_KEY")
                .map(String::as_str),
            Some("from-home")
        );
        assert_eq!(
            resolved(&ProfileEnv::load_profile_only(&home)).get("MARKED_OP"),
            None
        );

        crate::profiles_run_elsewhere::mark_profile_run_elsewhere(root, "ops", "sandbox-plugin")
            .unwrap();
        let loaded = ProfileEnv::load(&home);
        assert!(resolved(&loaded).is_empty());
        assert!(resolved(&ProfileEnv::load_profile_only(&home)).is_empty());
        assert!(loaded.resolve("MARKED_KEY", |_| None).is_none());
        // The process environment is the host's own and still answers.
        assert_eq!(
            loaded
                .resolve("MARKED_KEY", |name| (name == "MARKED_KEY")
                    .then(|| "from-process".to_owned()))
                .as_deref(),
            Some("from-process")
        );

        crate::profiles_run_elsewhere::clear_profile_run_elsewhere(root, "ops", "sandbox-plugin")
            .unwrap();
        assert_eq!(
            resolved(&ProfileEnv::load(&home))
                .get("MARKED_KEY")
                .map(String::as_str),
            Some("from-home")
        );

        // An unreadable marker folder fails closed for every home.
        let _ = fs::remove_dir_all(root.join(crate::profiles_run_elsewhere::RUN_ELSEWHERE_DIRNAME));
        fs::write(
            root.join(crate::profiles_run_elsewhere::RUN_ELSEWHERE_DIRNAME),
            "not a folder",
        )
        .unwrap();
        assert!(resolved(&ProfileEnv::load(&home)).is_empty());
    }
}
