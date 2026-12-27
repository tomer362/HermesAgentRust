//! In-memory secret handoff for persistent shell snapshots (upstream
//! `terminal_backends/local_secret_handoff.py` and `environment_session_env.py`).
//!
//! The on-disk session snapshot only carries ordinary shell state. Credential-shaped exports are
//! sent to the host through a bounded NUL-delimited stdout marker and kept by generation id in
//! this process; the next command receives the declarations of the generation named by its
//! snapshot on stdin. Nothing secret is ever written to the snapshot file or placed in process
//! environment / command arguments.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::Mutex;

/// One dump's ceiling: a runaway export must not grow the host process without bound.
pub const MAX_HANDOFF_BYTES: usize = 16 * 1024 * 1024;
/// Unpublished dumps kept per snapshot file besides the one it names.
pub const PENDING_KEPT: usize = 8;
pub const GEN_PREFIX: &str = "__hermes_sgen=";

/// Credential-shaped shell variable globs (matched case-insensitively by bash `nocasematch`).
pub const SECRET_NAME_GLOBS: &[&str] = &[
    "*_TOKEN",
    "*_TOKENS",
    "TOKEN",
    "*APIKEY",
    "*_KEY",
    "KEY",
    "*PRIVATEKEY",
    "*_KEY_ID",
    "*_ACCESS_KEY*",
    "*_CLIENT_ID",
    "*_SECRET",
    "*_SECRET_*",
    "SECRET",
    "*PASSWORD",
    "*_PASSWD",
    "PASSWD",
    "*_PASS",
    "PASS",
    "*_PWD",
    "*_AUTH",
    "*_BEARER",
    "*_DSN",
    "*_CREDENTIAL*",
    "*_CREDS*",
    "*COOKIE*",
    "*_WEBHOOK*",
];

/// Names whose value may embed `user:pass@`; only these have their value inspected.
pub const URL_SHAPED_NAME_GLOBS: &[&str] = &[
    "*URL*",
    "*URI*",
    "*_DSN*",
    "*PROXY*",
    "*DATABASE*",
    "*CONN*",
    "*_HOST*",
];

/// Cheap superset for `compgen -X` (bash tests every export against every pattern there).
const CANDIDATE_NAME_GLOBS: &[&str] = &[
    "*TOKEN*",
    "*KEY*",
    "*SECRET*",
    "*PASS*",
    "*PWD*",
    "*AUTH*",
    "*BEARER*",
    "*DSN*",
    "*CRED*",
    "*COOKIE*",
    "*WEBHOOK*",
    "*_CLIENT_ID",
    "*UR[LI]*",
    "*PROXY*",
    "*DATABASE*",
    "*CONN*",
    "*_HOST*",
];

pub fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(ch) if ch.is_ascii_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// `*glob*` with every letter as a `[Xx]` class so bash 3.2's `compgen -X` matches any case.
fn any_case(glob: &str) -> String {
    let chars: Vec<char> = glob.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '[' {
            if let Some(close) = chars[index + 1..].iter().position(|ch| *ch == ']') {
                let close = index + 1 + close;
                let mut seen = Vec::new();
                for ch in &chars[index + 1..close] {
                    if ch.is_ascii_alphabetic() {
                        for variant in [ch.to_ascii_uppercase(), ch.to_ascii_lowercase()] {
                            if !seen.contains(&variant) {
                                seen.push(variant);
                            }
                        }
                    } else if !seen.contains(ch) {
                        seen.push(*ch);
                    }
                }
                out.push('[');
                out.extend(seen);
                out.push(']');
                index = close + 1;
                continue;
            }
        }
        let ch = chars[index];
        if ch.is_ascii_alphabetic() {
            out.push('[');
            out.push(ch.to_ascii_uppercase());
            out.push(ch.to_ascii_lowercase());
            out.push(']');
        } else {
            out.push(ch);
        }
        index += 1;
    }
    out
}

fn glob_alternation(globs: &[&str], names: &[String]) -> String {
    globs
        .iter()
        .map(|glob| (*glob).to_owned())
        .chain(names.iter().cloned())
        .collect::<Vec<_>>()
        .join("|")
}

/// Whether a shell variable name is credential-shaped by convention.
pub fn secret_shaped_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    let matches = |glob: &str| glob_match(glob, &upper);
    SECRET_NAME_GLOBS.iter().any(|glob| matches(glob))
        || URL_SHAPED_NAME_GLOBS.iter().any(|glob| matches(glob))
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(star_index) = star {
            pi = star_index + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Parse `NAME=<declaration>\0` records closed by one empty record; `None` when the dump never
/// closed them (killed mid-write or a failed write), so a cut-off record never plants a partial
/// value.
pub fn parse_records(data: &[u8]) -> Option<BTreeMap<String, String>> {
    let body = if data.starts_with(b"\0") {
        &[][..]
    } else {
        let end = data.windows(2).position(|window| window == b"\0\0")?;
        &data[..end]
    };
    let mut declarations = BTreeMap::new();
    if body.is_empty() {
        return Some(declarations);
    }
    for record in body.split(|byte| *byte == 0) {
        if record.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(record);
        let Some((name, declaration)) = text.split_once('=') else {
            continue;
        };
        if valid_env_name(name) {
            declarations.insert(name.to_owned(), declaration.to_owned());
        }
    }
    Some(declarations)
}

/// Per-snapshot secret declarations, keyed by dump generation.
#[derive(Default)]
pub struct SecretHandoff {
    by_snapshot: Mutex<HashMap<String, VecDeque<(String, BTreeMap<String, String>)>>>,
    names: Mutex<Vec<String>>,
}

impl SecretHandoff {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn new_generation(&self) -> String {
        uuid::Uuid::new_v4().simple().to_string()
    }

    /// Remember names that must always travel through the handoff (profile `.env` keys, or
    /// names a session once held).
    pub fn add_names<I, S>(&self, names: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut known = self.names.lock().unwrap_or_else(|e| e.into_inner());
        for name in names {
            let name = name.as_ref();
            if valid_env_name(name) && !known.iter().any(|entry| entry == name) {
                known.push(name.to_owned());
            }
        }
    }

    pub fn names(&self) -> Vec<String> {
        let mut names = self.names.lock().unwrap_or_else(|e| e.into_inner()).clone();
        names.sort();
        names
    }

    pub fn record(
        &self,
        snapshot_path: &str,
        generation: &str,
        declarations: BTreeMap<String, String>,
    ) {
        if generation.is_empty() {
            return;
        }
        let mut keep = self.names.lock().unwrap_or_else(|e| e.into_inner());
        for name in declarations.keys() {
            if !keep.contains(name) {
                keep.push(name.clone());
            }
        }
        drop(keep);
        let mut by_snapshot = self.by_snapshot.lock().unwrap_or_else(|e| e.into_inner());
        let entries = by_snapshot.entry(snapshot_path.to_owned()).or_default();
        if let Some(existing) = entries
            .iter_mut()
            .find(|(existing_generation, _)| existing_generation == generation)
        {
            existing.1 = declarations;
            return;
        }
        entries.push_back((generation.to_owned(), declarations));
        if entries.len() > PENDING_KEPT + 1 {
            let published = file_generation(Path::new(snapshot_path));
            while entries.len() > PENDING_KEPT + 1 {
                let Some(index) = entries
                    .iter()
                    .position(|(candidate, _)| candidate != &published)
                else {
                    break;
                };
                entries.remove(index);
            }
        }
    }

    /// The declarations to restore for the snapshot the next command will source, encoded as
    /// eval-ready `declare` lines. `None` when the snapshot names no generation we hold.
    pub fn restore_payload(&self, snapshot_path: &str) -> Option<String> {
        let generation = file_generation(Path::new(snapshot_path));
        if generation.is_empty() {
            return None;
        }
        let by_snapshot = self.by_snapshot.lock().unwrap_or_else(|e| e.into_inner());
        let declarations = by_snapshot
            .get(snapshot_path)?
            .iter()
            .find(|(candidate, _)| candidate == &generation)
            .map(|(_, declarations)| declarations)?;
        if declarations.is_empty() {
            return None;
        }
        let mut payload = String::new();
        for declaration in declarations.values() {
            payload.push_str(declaration);
            payload.push('\n');
        }
        Some(payload)
    }

    pub fn forget(&self) {
        self.by_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.names.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// The generation id on the snapshot's first line (bounded read of the head bytes).
pub fn file_generation(path: &Path) -> String {
    let Ok(mut file) = fs::File::open(path) else {
        return String::new();
    };
    let mut head = Vec::new();
    let mut buffer = [0u8; 86];
    match file.read(&mut buffer) {
        Ok(count) if count > 0 => head.extend_from_slice(&buffer[..count]),
        _ => return String::new(),
    }
    let Ok(head) = std::str::from_utf8(&head) else {
        return String::new();
    };
    let Some(rest) = head.strip_prefix(GEN_PREFIX) else {
        return String::new();
    };
    rest.split(['\n', '\r'])
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// Marker strings for a session's secret stdout channel.
pub fn secret_markers(session_id: &str) -> (String, String) {
    (
        format!("__HERMES_SECRETS_START_{session_id}__"),
        format!("__HERMES_SECRETS_END_{session_id}__"),
    )
}

/// Split the secret marker pair out of command output, returning `(payload, cleaned_output)`.
/// Unlike the fixed 4 KiB cwd marker window, a large handoff (e.g. an 80 KiB secret) must parse.
pub fn split_secret_marker(
    output: &str,
    start_marker: &str,
    end_marker: &str,
) -> Option<(Option<String>, String)> {
    let start = output.rfind(start_marker)?;
    let after_start = start + start_marker.len();
    let end_offset = output[after_start..].find(end_marker)?;
    let end = after_start + end_offset;
    let payload = output[after_start..end].to_owned();
    let line_start = output[..start].rfind('\n').unwrap_or(start);
    let keep_end = if line_start < output.len() && output.as_bytes()[line_start] == b'\n' {
        line_start + 1
    } else {
        line_start
    };
    let line_end = output[end + end_marker.len()..]
        .find('\n')
        .map_or(output.len(), |index| end + end_marker.len() + index + 1);
    // Preserve the newline that separated preceding command output from the marker line so a
    // command whose output lacked a trailing newline is not glued onto the next control marker.
    let cleaned = format!("{}{}", &output[..keep_end], &output[line_end..]);
    Some(((!payload.is_empty()).then_some(payload), cleaned))
}

/// Bash function that prints credential-shaped exports to stdout as NUL-delimited
/// `NAME=<declare -p>\0` records and removes them from the shell before `export -p` runs.
pub fn secret_dump_function(
    secret_names: &[String],
    start_marker: &str,
    end_marker: &str,
) -> String {
    let names: Vec<String> = secret_names
        .iter()
        .filter(|name| valid_env_name(name))
        .cloned()
        .collect();
    let secret = glob_alternation(SECRET_NAME_GLOBS, &names);
    let url = glob_alternation(URL_SHAPED_NAME_GLOBS, &[]);
    let candidates = CANDIDATE_NAME_GLOBS
        .iter()
        .map(|glob| any_case(glob))
        .chain(names.iter().map(|name| any_case(name)))
        .collect::<Vec<_>>()
        .join("|");
    format!(
        "__hermes_secret_dump() {{ \
         builtin set +e; builtin trap '' PIPE; builtin shopt -s extglob; \
         __hermes_ifs=${{IFS-}}; IFS=$'\\n'; __hermes_bad=; \
         builtin printf '\\n{start_marker}'; \
         __hermes_c=$(builtin compgen -A export -X '!@({candidates})'); \
         builtin shopt -s nocasematch; \
         for __hermes_v in $__hermes_c; do \
           case \"$__hermes_v\" in \
             {secret}) ;; \
             {url}) case \"${{!__hermes_v-}}\" in *://*:*@*) ;; *) continue ;; esac ;; \
             *) continue ;; \
           esac; \
           {{ builtin printf '%s=' \"$__hermes_v\" && builtin declare -p \"$__hermes_v\" && builtin printf '\\0'; }} || __hermes_bad=1; \
           builtin export -n \"$__hermes_v\"; builtin unset \"$__hermes_v\" 2>/dev/null; \
         done; \
         [ -z \"$__hermes_bad\" ] && builtin printf '\\0'; \
         [ -z \"$__hermes_bad\" ] && builtin printf '{end_marker}'; \
         IFS=$__hermes_ifs; builtin unset __hermes_v __hermes_c __hermes_ifs __hermes_bad; \
         }}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_require_a_closing_marker_and_validate_names() {
        let data = b"TOKEN=declare -x TOKEN=\"secret\"\0OTHER=declare -x OTHER=\"ok\"\0\0";
        let parsed = parse_records(data).unwrap();
        assert_eq!(parsed.get("TOKEN").unwrap(), "declare -x TOKEN=\"secret\"");
        assert_eq!(parsed.get("OTHER").unwrap(), "declare -x OTHER=\"ok\"");
        assert!(parse_records(b"TOKEN=declare -x TOKEN=\"cut").is_none());
        assert!(parse_records(b"\0\0").unwrap().is_empty());
        let bad = parse_records(b"bad-name=declare -x bad-name=x\0\0").unwrap();
        assert!(bad.is_empty());
    }

    #[test]
    fn handoff_round_trips_by_generation_and_bounded_pending_queue() {
        let dir = tempfile::tempdir().unwrap();
        let snap = dir.path().join("snap.sh");
        fs::write(&snap, format!("{GEN_PREFIX}gen-1\n")).unwrap();
        let handoff = SecretHandoff::new();
        let mut declarations = BTreeMap::new();
        declarations.insert("TOKEN".to_owned(), "declare -x TOKEN=\"a b\"".to_owned());
        handoff.record(snap.to_string_lossy().as_ref(), "gen-1", declarations);
        assert_eq!(
            handoff
                .restore_payload(snap.to_string_lossy().as_ref())
                .as_deref(),
            Some("declare -x TOKEN=\"a b\"\n")
        );
        assert_eq!(handoff.names(), vec!["TOKEN".to_owned()]);
        assert!(secret_shaped_name("SERVICE_API_KEY"));
        assert!(secret_shaped_name("slack_webhook_url"));
        assert!(!secret_shaped_name("KEEP_ME"));
        assert_eq!(any_case("*_key*"), "*_[Kk][Ee][Yy]*");
    }

    #[test]
    fn secret_marker_split_accepts_payloads_larger_than_the_cwd_window() {
        let payload = "TOKEN=declare -x TOKEN=\"".to_owned() + &"x".repeat(80_000) + "\"";
        let raw = format!("out\n\n__START__{payload}__END__\nrest\n");
        let (value, cleaned) = split_secret_marker(&raw, "__START__", "__END__").unwrap();
        assert_eq!(value.unwrap().len(), payload.len());
        assert!(
            cleaned.starts_with("out\n") && cleaned.ends_with("rest\n"),
            "{cleaned:?}"
        );
        assert!(split_secret_marker("no markers", "__START__", "__END__").is_none());
        let no_newline = "abc\nxxxxx\n__START__x__END__\n__NEXT__";
        let (_, cleaned) = split_secret_marker(no_newline, "__START__", "__END__").unwrap();
        assert_eq!(cleaned, "abc\nxxxxx\n__NEXT__");
    }
}
