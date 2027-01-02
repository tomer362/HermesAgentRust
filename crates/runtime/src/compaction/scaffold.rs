//! Skill-scaffold user turns as the user typed them (`_typed_user_text`).
//!
//! A `/skill`, bundle or gateway auto-load turn is expanded into a message that embeds the whole
//! skill body. Compaction must quote what the user typed (`/skill do X`), never the skill body.
//! Ported from `agent/context_compressor.py::_typed_user_text`,
//! `agent/skill_commands.py::skills_loaded_by_scaffold` and
//! `session_rules/turns.py::{describe_skill_invocation, extract_user_instruction_from_skill_message}`
//! at 403e21026342e4fb5856fee10926213e10b9e678. The upstream registry of auto-load scaffolds
//! (`register_auto_load_scaffold`) has no producer in this port, so only its footer-based
//! fallback boundary applies.

use std::sync::OnceLock;

use regex::Regex;

use super::summarize::collapse;

const SKILL_INVOCATION_PREFIX: &str = "[IMPORTANT: The user has invoked the ";
const SINGLE_SKILL_MARKER: &str = "The full skill content is loaded below.]";
const SINGLE_SKILL_INSTRUCTION: &str =
    "The user has provided the following instruction alongside the skill invocation: ";
const RUNTIME_NOTE: &str = "\n\n[Runtime note:";
const BUNDLE_MARKER: &str = " skill bundle,";
const BUNDLE_USER_INSTRUCTION: &str = "\nUser instruction: ";
const BUNDLE_FIRST_SKILL_BLOCK: &str = "\n\n[Loaded as part of the ";
pub(super) const AUTO_LOAD_PREFIX: &str = "[IMPORTANT: The \"";
const SKILL_DIR_NOTE_END: &str = "then run them with the terminal tool using the absolute path.";
const SUPPORTING_FILES_END: &str = "/scripts/foo.js`).";
const TRAILING_BLOCK_ENDS: [(&str, &str); 3] = [
    ("[Skill config (", "\n]"),
    ("[Skill setup note: ", "]\n\n"),
    ("[This skill has supporting files", SUPPORTING_FILES_END),
];
/// Where a preview query joined the head and tail of a long scaffolded message.
pub const SKILL_EXCERPT_JOINT: char = '\x1e';

fn auto_load_header() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"\[IMPORTANT: The "([^"]*)" skill is auto-loaded\. Follow its instructions for this session\.\]"#,
        )
        .expect("auto-load header pattern")
    })
}

fn skill_name() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"^\[IMPORTANT: The user has invoked the "([^"]*)""#)
            .expect("skill name pattern")
    })
}

fn bundle_loaded() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^Skills loaded: (.+)$").expect("bundle pattern"))
}

/// Skill names a slash-skill, bundle or gateway auto-load turn carries inline; empty for any
/// other text. Only a complete activation header counts.
fn skills_loaded_by_scaffold(content: &str) -> Vec<String> {
    if content.starts_with(AUTO_LOAD_PREFIX) {
        let header = auto_load_header();
        return if header.find(content).is_some_and(|found| found.start() == 0) {
            header
                .captures_iter(content)
                .map(|captures| captures[1].to_owned())
                .collect()
        } else {
            Vec::new()
        };
    }
    if !content.starts_with(SKILL_INVOCATION_PREFIX) {
        return Vec::new();
    }
    let header = content.split('\n').next().unwrap_or("");
    if header.contains(BUNDLE_MARKER) {
        return bundle_loaded()
            .captures(content)
            .map(|captures| {
                captures[1]
                    .split(',')
                    .map(|name| name.trim().to_owned())
                    .filter(|name| !name.is_empty())
                    .collect()
            })
            .unwrap_or_default();
    }
    match skill_name().captures(content) {
        Some(captures) if header.ends_with(SINGLE_SKILL_MARKER) && !captures[1].is_empty() => {
            vec![captures[1].to_owned()]
        }
        _ => Vec::new(),
    }
}

/// Text between `marker` and `stop`, stripped; `None` when absent or empty.
fn cut_after(message: &str, marker: &str, stop: &str, last: bool) -> Option<String> {
    let index = if last {
        message.rfind(marker)?
    } else {
        message.find(marker)?
    };
    let rest = &message[index + marker.len()..];
    let text = rest.split(stop).next().unwrap_or("").trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// The user's text after the auto-load payloads of a turn (`""` when none), found from the final
/// skill-directory footer.
fn auto_load_typed_text(content: &str) -> String {
    let Some(footer_end) = content.rfind(SKILL_DIR_NOTE_END) else {
        return String::new();
    };
    let mut tail = content[footer_end + SKILL_DIR_NOTE_END.len()..].trim_start();
    while let Some((_, end)) = TRAILING_BLOCK_ENDS
        .iter()
        .find(|(start, _)| tail.starts_with(start))
    {
        tail = match tail.find(end) {
            Some(cut) => tail[cut + end.len()..].trim_start(),
            None => "",
        };
    }
    tail.trim().to_owned()
}

/// Upstream `extract_user_instruction_from_skill_message` for an invocation scaffold.
fn invocation_instruction(content: &str) -> Option<String> {
    if content.contains(BUNDLE_MARKER) {
        return cut_after(
            content,
            BUNDLE_USER_INSTRUCTION,
            BUNDLE_FIRST_SKILL_BLOCK,
            false,
        );
    }
    if content.contains(SINGLE_SKILL_MARKER) {
        let instruction = cut_after(content, SINGLE_SKILL_INSTRUCTION, RUNTIME_NOTE, true)?;
        // A flattened preview excerpt turns the blank line before the runtime note into a
        // single space; still stop there rather than echoing the note into the preview.
        let text = instruction
            .split("[Runtime note:")
            .next()
            .unwrap_or("")
            .trim();
        return (!text.is_empty()).then(|| text.to_owned());
    }
    None
}

fn describe_auto_loaded_skill_turn(content: &str) -> Option<String> {
    let name = content
        .strip_prefix(AUTO_LOAD_PREFIX)
        .and_then(|rest| rest.split_once('"'))
        .map_or("", |(name, _)| name);
    let tail = auto_load_typed_text(content);
    if tail.is_empty() {
        return (!name.is_empty()).then(|| format!("/{name}"));
    }
    Some(collapse(&tail))
}

/// Upstream `describe_skill_invocation(content, separator)`: the turn as typed
/// (`/work — fix the title leak` with the default separator, `/work fix` with `" "`), or
/// `None` when `content` is not scaffolding.
pub fn describe_skill_invocation(content: &str, separator: &str) -> Option<String> {
    if content.starts_with(AUTO_LOAD_PREFIX) {
        return describe_auto_loaded_skill_turn(content);
    }
    if !content.starts_with(SKILL_INVOCATION_PREFIX) {
        return None;
    }
    let name = skill_name()
        .captures(content)
        .map_or("", |captures| captures.get(1).map_or("", |m| m.as_str()))
        .trim();
    let label = if name.starts_with('/') {
        name.to_owned()
    } else {
        format!("/{name}")
    };
    if let Some(instruction) = invocation_instruction(content) {
        let head = instruction.split(SKILL_EXCERPT_JOINT).next().unwrap_or("");
        let instruction = collapse(head);
        if !instruction.is_empty() {
            return Some(if name.is_empty() {
                instruction
            } else {
                format!("{label}{separator}{instruction}")
            });
        }
    }
    (!name.is_empty()).then_some(label)
}

/// A `/skill`, bundle or auto-load turn as the user typed it; any other text unchanged. The
/// inline skill body is not the user's words.
pub fn typed_user_text(content: &str) -> String {
    if skills_loaded_by_scaffold(content).is_empty() {
        return content.to_owned();
    }
    describe_skill_invocation(content, " ").unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn single(name: &str, body: &str, tail: &str) -> String {
        format!(
            "[IMPORTANT: The user has invoked the \"{name}\" skill, indicating they want you to follow its instructions. The full skill content is loaded below.]\n\n{body}{tail}"
        )
    }

    #[test]
    fn plain_text_is_unchanged() {
        for text in [
            "fix the bug",
            "[IMPORTANT: The \"config\" file is broken]",
            "[IMPORTANT: The user has invoked the \"x\" thing",
            "",
        ] {
            assert_eq!(typed_user_text(text), text);
        }
    }

    #[test]
    fn single_skill_turn_renders_as_typed() {
        let body = "# Work\nStep one.\n";
        let with = single(
            "work",
            body,
            &format!(
                "\n\n{SINGLE_SKILL_INSTRUCTION}fix  the title\nleak\n\n[Runtime note: cwd=/tmp]"
            ),
        );
        assert_eq!(typed_user_text(&with), "/work fix the title leak");
        // The instruction after the LAST marker wins when the body quotes the marker.
        let quoted = single(
            "work",
            &format!("{SINGLE_SKILL_INSTRUCTION}not this\n"),
            &format!("\n\n{SINGLE_SKILL_INSTRUCTION}this one"),
        );
        assert_eq!(typed_user_text(&quoted), "/work this one");
        assert_eq!(typed_user_text(&single("work", body, "")), "/work");
    }

    #[test]
    fn bundle_turn_renders_its_typed_keys_and_instruction() {
        let bundle = format!(
            "{SKILL_INVOCATION_PREFIX}\"/clean /work\" skill bundle, loaded together. The full skill content is loaded below.]\nSkills loaded: clean, work\nUser instruction: tidy up\n\n[Loaded as part of the bundle: clean]\nbody"
        );
        assert_eq!(skills_loaded_by_scaffold(&bundle), ["clean", "work"]);
        assert_eq!(typed_user_text(&bundle), "/clean /work tidy up");
    }

    #[test]
    fn auto_load_turn_renders_the_text_after_its_footer() {
        let header = "[IMPORTANT: The \"ops\" skill is auto-loaded. Follow its instructions for this session.]";
        let payload = format!("{header}\n\nbody\n\nsome note, {SKILL_DIR_NOTE_END}");
        assert_eq!(skills_loaded_by_scaffold(&payload), ["ops"]);
        assert_eq!(
            typed_user_text(&format!("{payload}\n\ncheck   the\nlogs")),
            "check the logs"
        );
        assert_eq!(typed_user_text(&payload), "/ops");
        let with_config = format!("{payload}\n\n[Skill config (x):\nk=v\n]\n\nrun it");
        assert_eq!(typed_user_text(&with_config), "run it");
    }
}
