use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

mod provider_tokens;
mod text;

pub use text::redact_sensitive_text;

pub const PRIVATE_KEY_MARKER: &str = "[REDACTED PRIVATE KEY]";

static KEY_DELIMITER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----(BEGIN|END)(?:[A-Z ]*PRIVATE KEY| PGP PRIVATE KEY BLOCK)-----")
        .expect("private key delimiter regex")
});

#[derive(Default)]
pub struct PrivateKeyBlocks {
    inside: bool,
}

pub enum KeyLine {
    Ordinary,
    Beginning,
    Covered,
}

impl PrivateKeyBlocks {
    /// Observe every original line so a page or search cannot expose the middle of a key.
    pub fn observe(&mut self, line: &str) -> KeyLine {
        let covered = self.inside;
        let mut began = false;
        if line.contains("PRIVATE KEY") {
            for delimiter in KEY_DELIMITER.captures_iter(line) {
                self.inside = &delimiter[1] == "BEGIN";
                began |= self.inside;
            }
        }
        if covered {
            KeyLine::Covered
        } else if began {
            KeyLine::Beginning
        } else {
            KeyLine::Ordinary
        }
    }
}

static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^[ \t]*(?:[<>][ \t]+)?",
        r"(?P<name>(?:Proxy-)?Authorization|(?:Set-)?Cookie|x-api-key|x-goog-api-key|",
        r"api-key|apikey|x-api-token|x-auth-token|x-access-token)[ \t]*:[ \t]*",
    ))
    .expect("HTTP header regex")
});
static COOKIE_PAIR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[!#$%&'*+\-.^_\x60|~0-9A-Za-z]+=").expect("cookie pair regex"));
static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\A(?:\$[A-Z_][A-Z0-9_]*|\$env:[A-Za-z_]\w*|\$\{(?:env:)?[A-Za-z_$][\w$]*(?:\.[A-Za-z_$][\w$]*)*\}|",
        r"\{[A-Za-z_][\w.]*\}|<[A-Za-z][\w.-]*>|%[A-Z_][A-Z0-9_]*%|%s)\z",
    ))
    .expect("credential reference regex")
});
static AUTH_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\A(\x60?[A-Za-z][\w.+-]*[ \t]+)?([^\s"']+)"#).expect("authorization value regex")
});

pub fn file_line(line: &str) -> Cow<'_, str> {
    let tokens = provider_tokens::mask(line);
    match http_header(&tokens) {
        Cow::Owned(header) => Cow::Owned(header),
        Cow::Borrowed(_) => tokens,
    }
}

/// Mask literal credentials on a raw HTTP header line.
fn http_header(line: &str) -> Cow<'_, str> {
    if !line.contains(':') {
        return Cow::Borrowed(line);
    }
    let Some(header) = HEADER.captures(line) else {
        return Cow::Borrowed(line);
    };
    let prefix = header.get(0).expect("whole header match").as_str();
    let name = header["name"].to_ascii_lowercase();
    let payload = &line[prefix.len()..];
    let value = payload.strip_suffix('\r').unwrap_or(payload);
    if value.is_empty() || REFERENCE.is_match(value.trim()) {
        return Cow::Borrowed(line);
    }
    let suffix = &payload[value.len()..];
    let replacement = match name.as_str() {
        "authorization" | "proxy-authorization" => redact_authorization(value),
        "cookie" | "set-cookie" if !COOKIE_PAIR.is_match(value) => None,
        _ => Some("***".to_owned()),
    };
    replacement.map_or(Cow::Borrowed(line), |replacement| {
        Cow::Owned(format!("{prefix}{replacement}{suffix}"))
    })
}

fn redact_authorization(value: &str) -> Option<String> {
    let captures = AUTH_VALUE.captures(value)?;
    let prefix = captures.get(1).map_or("", |scheme| scheme.as_str());
    let token = captures.get(2)?;
    let unpunctuated = token
        .as_str()
        .trim_end_matches(['`', ')', ']', ',', '.', ';', ':', '!', '?']);
    if REFERENCE.is_match(token.as_str())
        || matches!(
            unpunctuated.to_ascii_lowercase().as_str(),
            "bearer" | "basic" | "bot" | "token" | "digest" | "negotiate" | "ntlm" | "oauth"
        )
    {
        return None;
    }
    Some(format!(
        "{prefix}{}{}",
        mask_token(token.as_str()),
        &value[token.end()..]
    ))
}

fn mask_token(token: &str) -> String {
    let mut head = String::new();
    let mut tail = ['\0'; 4];
    let tail_slots = tail.len();
    let mut count = 0;
    for character in token.chars().filter(|character| {
        !character.is_control()
            && !matches!(
                character,
                '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}'
            )
    }) {
        if count < 6 {
            head.push(character);
        }
        tail[count % tail_slots] = character;
        count += 1;
    }
    if count == 0 {
        return String::new();
    }
    if count < 18 {
        return "***".to_owned();
    }
    head.push_str("...");
    head.extend((count..count + tail_slots).map(|index| tail[index % tail_slots]));
    head
}

#[cfg(test)]
mod tests {
    use super::http_header;

    #[test]
    fn masks_literal_headers_and_preserves_references_and_prose() {
        for (line, redacted) in [
            (
                "Authorization: Bearer DemoOpaque1234567890\r",
                "Authorization: Bearer DemoOp...7890\r",
            ),
            (
                "pRoXy-AuthoriZation: Basic short",
                "pRoXy-AuthoriZation: Basic ***",
            ),
            ("x-api-key: synthetic value", "x-api-key: ***"),
            ("Set-Cookie: sid=synthetic; Path=/", "Set-Cookie: ***"),
            (
                "Authorization: Bearer ${DEMO_KEY}",
                "Authorization: Bearer ${DEMO_KEY}",
            ),
            ("Authorization: Basic", "Authorization: Basic"),
            ("x-api-key: $DEMO_KEY", "x-api-key: $DEMO_KEY"),
            ("Cookie: browser feature", "Cookie: browser feature"),
        ] {
            assert_eq!(http_header(line), redacted);
        }
    }
}
