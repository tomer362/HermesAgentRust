//! Credential and environment resolution for the selected profile.
//!
//! Mirrors upstream `hermes_cli.env_loader` / `hermes_cli.config.get_env_value`: the selected
//! profile's own `.env` overrides stale shell exports, other profiles' files are never read,
//! and launch-only keys can only come from the real process environment. Values are resolved
//! into an explicit map; the process environment is never mutated.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};

const ENV_FILE: &str = ".env";
const MAX_ENV_BYTES: u64 = 1024 * 1024;
const CREDENTIAL_SUFFIXES: [&str; 4] = ["_API_KEY", "_TOKEN", "_SECRET", "_KEY"];
/// Upstream `LAUNCH_ONLY_ENV_KEYS`: only the real launch environment may set these.
const LAUNCH_ONLY: [&str; 4] = [
    "HERMES_MANAGED_DIR",
    "HERMES_HOME",
    "GATEWAY_STATUS_REPORT_URL",
    "HERMES_INSTALL_STATE_DIR",
];

/// The key/value pairs a profile's `.env` defines. Debug output never shows values.
#[derive(Clone, Default)]
pub struct ProfileEnv {
    values: HashMap<String, String>,
}

impl std::fmt::Debug for ProfileEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut names: Vec<_> = self.values.keys().collect();
        names.sort();
        f.debug_struct("ProfileEnv").field("keys", &names).finish()
    }
}

impl ProfileEnv {
    /// Read `<profile>/.env`. Only that exact file is read; an absent, non-regular, symlinked,
    /// oversized or unreadable file contributes nothing (a warning names the problem, never a value).
    pub fn load(profile_root: &Path) -> Self {
        let path = profile_root.join(ENV_FILE);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("Warning: profile .env is unreadable; ignoring it");
                }
                return Self::default();
            }
        };
        if !metadata.file_type().is_file() || metadata.len() > MAX_ENV_BYTES {
            eprintln!("Warning: profile .env is not a regular file under 1 MiB; ignoring it");
            return Self::default();
        }
        let mut bytes = Vec::new();
        let read = fs::File::open(&path)
            .and_then(|file| file.take(MAX_ENV_BYTES + 1).read_to_end(&mut bytes));
        if read.is_err() {
            eprintln!("Warning: profile .env is unreadable; ignoring it");
            return Self::default();
        }
        let mut env = Self::parse(&decode(&bytes));
        // The administrator-managed .env applies last, with override, so it beats the user's.
        for (name, value) in crate::managed::load_managed_env() {
            env.values.insert(name, value);
        }
        env
    }

    pub fn parse(text: &str) -> Self {
        let mut values = HashMap::new();
        for (name, value) in parse_dotenv(text) {
            if let Some(value) = value
                && !LAUNCH_ONLY.contains(&name.to_ascii_uppercase().as_str())
            {
                values.insert(name, value);
            }
        }
        Self { values }
    }

    #[cfg(test)]
    pub fn has_key(&self, name: &str) -> bool {
        self.values.contains_key(name)
    }

    /// Resolve `name` as upstream does after a load: a non-blank `.env` value beats the process
    /// value; an empty or absent `.env` assignment falls through to the process environment.
    pub fn resolve(&self, name: &str, process: impl Fn(&str) -> Option<String>) -> Option<String> {
        let value = self
            .values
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

/// Tokenizer matching python-dotenv with interpolation off: `export` prefix, comments, quoted
/// (possibly multi-line) values, bare keys (no value). Malformed lines are skipped.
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
        None => process(name).map(|value| clean(name, value)),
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
    use std::collections::{BTreeMap, HashMap};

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
        let get = |k: &str| env.values.get(k).cloned();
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
            ProfileEnv::load(a.path()).resolve("SHARED_KEY", proc(&[])),
            Some("alpha".into())
        );
        assert_eq!(
            ProfileEnv::load(b.path()).resolve("SHARED_KEY", proc(&[])),
            Some("bravo".into())
        );
        let c = tempfile::tempdir().unwrap();
        assert_eq!(
            ProfileEnv::load(c.path()).resolve("SHARED_KEY", proc(&[])),
            None
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(a.path().join(".env"), c.path().join(".env")).unwrap();
            assert_eq!(
                ProfileEnv::load(c.path()).resolve("SHARED_KEY", proc(&[])),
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
}
