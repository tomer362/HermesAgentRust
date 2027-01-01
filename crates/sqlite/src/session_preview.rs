//! Session preview shaping (`persistence/sqlite/_state/common.py::_shape_preview`).
//!
//! A `/skill` invocation embeds the whole skill body in the first user row; the listing
//! preview must show what the user typed (`/work — fix the title leak`) rather than the
//! skill's prose. Long scaffolded rows arrive from the listing query as a head + tail
//! excerpt joined by [`hermes_runtime::compaction::SKILL_EXCERPT_JOINT`], matching
//! upstream's `_PREVIEW_RAW_SELECT`.

use hermes_runtime::compaction::{SKILL_EXCERPT_JOINT, describe_skill_invocation};

const PREVIEW_MAX_CHARS: usize = 60;

/// Shape one `_preview_raw` value into the short preview callers show.
pub fn shape_session_preview(raw: &str) -> String {
    let text = raw.trim();
    if text.is_empty() {
        return String::new();
    }
    let text = match describe_skill_invocation(text, " \u{2014} ") {
        Some(described) => described,
        None => {
            let flat = text.replace(['\n', '\r'], " ");
            flat.split(SKILL_EXCERPT_JOINT)
                .next()
                .unwrap_or("")
                .to_owned()
        }
    };
    let text = text.replace(['\n', '\r'], " ");
    if text.chars().count() > PREVIEW_MAX_CHARS {
        let prefix: String = text.chars().take(PREVIEW_MAX_CHARS).collect();
        format!("{prefix}...")
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes_plain_text_and_scaffolded_invocations() {
        assert_eq!(shape_session_preview("  hello\nworld  "), "hello world");
        assert_eq!(shape_session_preview(""), "");
        let long = "x".repeat(80);
        assert_eq!(
            shape_session_preview(&long),
            format!("{}...", "x".repeat(60))
        );

        let body = "skill body filler line.\n".repeat(80);
        let scaffold = format!(
            "[IMPORTANT: The user has invoked the \"work\" skill, indicating they want you to follow its instructions. The full skill content is loaded below.]\n\n{body}\n\nThe user has provided the following instruction alongside the skill invocation: fix the title leak\n\n[Runtime note: cwd=/tmp]"
        );
        assert_eq!(
            shape_session_preview(&scaffold),
            "/work \u{2014} fix the title leak"
        );

        let auto_load = "[IMPORTANT: The \"ops\" skill is auto-loaded. Follow its instructions for this session.]\n\nbody\n\nthen run them with the terminal tool using the absolute path.\n\ncheck the logs";
        assert_eq!(shape_session_preview(auto_load), "check the logs");

        let flat = scaffold.replace(['\n', '\r'], " ");
        let chars: Vec<char> = flat.chars().collect();
        let head: String = chars.iter().take(400).collect();
        let tail: String = chars[chars.len().saturating_sub(400)..].iter().collect();
        let excerpt = format!("{head}\u{1e}{tail}");
        let shaped = shape_session_preview(&excerpt);
        assert_eq!(shaped, "/work \u{2014} fix the title leak");
        assert!(!shaped.contains(SKILL_EXCERPT_JOINT));
    }
}
