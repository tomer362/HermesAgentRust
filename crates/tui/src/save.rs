//! `/save` argument parsing and client-side destination resolution.
//!
//! Mirrors upstream `ui-tui/src/app/slash/commands/core.ts` (`parseSaveArgs`)
//! and `ui-tui/src/lib/sessionExport.ts` (`writeSessionExport`): the gateway
//! renders the snapshot (`session.export`), while the TUI writes the returned
//! content on the user's machine.

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveArgs {
    pub format: String,
    pub filename: Option<String>,
    pub redact: bool,
}

/// True for the format tokens accepted by `session.export`.
pub fn is_save_format(token: &str) -> bool {
    matches!(
        token.trim().to_ascii_lowercase().as_str(),
        "json" | "snapshot" | "md" | "markdown" | "html"
    )
}

/// Parse `/save [json|md|html] [filename] [redact|--redact]`.
pub fn parse_save_args(args: &str) -> SaveArgs {
    let mut parts: Vec<&str> = args.split_whitespace().collect();
    let redact = parts
        .last()
        .is_some_and(|part| matches!(part.to_ascii_lowercase().as_str(), "redact" | "--redact"));
    if redact {
        parts.pop();
    }
    let format = parts
        .first()
        .map(|value| value.to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "json".to_owned());
    let filename = parts
        .get(1)
        .map(|value| value.trim().trim_matches(['"', '\'']).to_owned())
        .filter(|value| !value.is_empty());
    SaveArgs {
        format,
        filename,
        redact,
    }
}

fn env_home(env: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    for key in ["HOME", "USERPROFILE"] {
        if let Some(value) = env(key)
            && !value.trim().is_empty()
        {
            return Some(PathBuf::from(value.trim()));
        }
    }
    let drive = env("HOMEDRIVE").unwrap_or_default();
    let path = env("HOMEPATH").unwrap_or_default();
    if !drive.trim().is_empty() && !path.trim().is_empty() {
        return Some(PathBuf::from(format!("{}{}", drive.trim(), path.trim())));
    }
    None
}

/// Resolve the local destination for a `session.export` payload:
/// - a named file resolves against the session/launch cwd (or is used as-is
///   when absolute, with a leading `~` expanded),
/// - otherwise `<HERMES_HOME>/sessions/saved/<payload filename>`.
pub fn resolve_save_destination(
    payload_filename: &str,
    format: &str,
    filename: Option<&str>,
    cwd: &str,
    state_dir: Option<&Path>,
    env: impl Fn(&str) -> Option<String>,
) -> PathBuf {
    if let Some(name) = filename.map(str::trim).filter(|name| !name.is_empty()) {
        let home = env_home(&env);
        let expanded = crate::state::expand_path_with(name, home.as_deref());
        if expanded.is_absolute() {
            return expanded;
        }
        let base = if !cwd.trim().is_empty() {
            PathBuf::from(cwd.trim())
        } else {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        };
        let mut destination = base;
        for component in expanded.components() {
            destination.push(component);
        }
        return destination;
    }
    let root = state_dir
        .map(Path::to_path_buf)
        .or_else(|| crate::state::resolve_state_dir(None, &env))
        .unwrap_or_else(|| PathBuf::from(".hermes"));
    let file = Path::new(payload_filename.trim())
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("hermes_conversation.{format}"));
    root.join("sessions").join("saved").join(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn env_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        move |key: &str| map.get(key).cloned()
    }

    #[test]
    fn parses_formats_names_and_trailing_redact_flag() {
        assert_eq!(
            parse_save_args(""),
            SaveArgs {
                format: "json".to_owned(),
                filename: None,
                redact: false
            }
        );
        assert_eq!(
            parse_save_args("html session.html redact"),
            SaveArgs {
                format: "html".to_owned(),
                filename: Some("session.html".to_owned()),
                redact: true
            }
        );
        assert_eq!(
            parse_save_args("md --redact"),
            SaveArgs {
                format: "md".to_owned(),
                filename: None,
                redact: true
            }
        );
        assert!(is_save_format("HTML"));
        assert!(!is_save_format("pdf"));
    }

    #[test]
    fn resolves_named_relative_absolute_tilde_and_default_paths() {
        let env = env_from(&[("HOME", "/home/ada")]);
        assert_eq!(
            resolve_save_destination(
                "ignored.json",
                "json",
                Some("out.json"),
                "/work/repo",
                None,
                &env
            ),
            PathBuf::from("/work/repo/out.json")
        );
        assert_eq!(
            resolve_save_destination(
                "ignored.json",
                "json",
                Some("/tmp/out.json"),
                "/work",
                None,
                &env
            ),
            PathBuf::from("/tmp/out.json")
        );
        assert_eq!(
            resolve_save_destination(
                "ignored.md",
                "md",
                Some("~/notes/out.md"),
                "/work",
                None,
                &env
            ),
            PathBuf::from("/home/ada/notes/out.md")
        );
        assert_eq!(
            resolve_save_destination(
                "hermes_session_sess-1.html",
                "html",
                None,
                "/work",
                None,
                &env
            ),
            PathBuf::from("/home/ada/.hermes/sessions/saved/hermes_session_sess-1.html")
        );
        assert_eq!(
            resolve_save_destination(
                "hermes_session_sess-1.json",
                "json",
                None,
                "/work",
                Some(Path::new("/state")),
                &env
            ),
            PathBuf::from("/state/sessions/saved/hermes_session_sess-1.json")
        );
        // Payload filenames are stripped to a basename so a server reply can
        // never escape the saved directory.
        assert_eq!(
            resolve_save_destination(
                "../evil.json",
                "json",
                None,
                "",
                Some(Path::new("/state")),
                &env
            ),
            PathBuf::from("/state/sessions/saved/evil.json")
        );
    }
}
