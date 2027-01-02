//! Deterministic TTS text normalization shared by the speech tools, streaming sentence
//! chunker and dashboard speech surfaces.
//!
//! Mirrors `speech/synthesis/text_normalize.py` at the pinned upstream commit: unspeechable
//! reasoning/verifier blocks, Markdown/Telegram markup, units/currency/emoji symbol expansion,
//! identifier-dense token silencing, line/whitespace smoothing, newline flattening and the
//! final `prepare_spoken_text` pipeline. Pure text; no I/O or network.

use std::sync::LazyLock;

use regex::{Captures, Regex};

/// Canonical reasoning tag names (`agent/think_scrubber.py:THINK_TAG_NAMES`).
pub const THINK_TAG_NAMES: [&str; 10] = [
    "think",
    "thinking",
    "reasoning",
    "thought",
    "REASONING_SCRATCHPAD",
    "思考",
    "反思",
    "推理",
    "推敲",
    "mm:think",
];

/// Default `prepare_spoken_text(max_chars=...)`.
pub const DEFAULT_PREPARE_MAX_CHARS: usize = 4000;

const HEAD_SENTINEL: char = '\u{E000}';

static THINK_COMPLETE_REGEXES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    THINK_TAG_NAMES
        .iter()
        .map(|name| {
            let escaped = regex::escape(name);
            Regex::new(&format!(r"(?is)<{escaped}[\s>].*?</{escaped}>")).expect("think block regex")
        })
        .collect()
});

static THINK_OPEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    let names = THINK_TAG_NAMES
        .iter()
        .map(|name| regex::escape(name))
        .collect::<Vec<_>>()
        .join("|");
    Regex::new(&format!(r"(?is)<(?:{names})(?:[\s>]|$)")).expect("think open regex")
});

static VERIFIER_FOOTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("(?m)^\\s*\u{26A0}\u{FE0F}?\\s*File-mutation verifier:.*(?:\\n[ \t]+\u{2022}.*)*")
        .expect("verifier footer regex")
});

static MD_CODE_BLOCK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)```.*?```").expect("code block regex"));
static MD_IMAGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"!\[([^\]]*)\]\((?:[^()]|\([^)]*\))*\)").expect("image regex"));
static MD_LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[([^\]]+)\]\((?:[^()]|\([^)]*\))*\)").expect("link regex"));
static MD_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https?://\S+").expect("url regex"));
static MD_INLINE_CODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"`([^`]+)`").expect("inline code regex"));
static MD_BOLD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\*\*(.+?)\*\*").expect("bold regex"));
static MD_UNDERSCORE_BOLD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)__(.+?)__").expect("underscore bold regex"));
static MD_STRIKE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)~~(.+?)~~").expect("strike regex"));
static MD_HEADING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^[ \t]{0,3}#{1,6}[ \t]+(.+?)[ \t]*#*[ \t]*$").expect("heading regex")
});
static MD_BLOCKQUOTE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*>\s?").expect("blockquote regex"));
static MD_LIST_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*(?:[-*+]|\d+[.)])\s+").expect("list regex"));
static MD_HR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*[-*_]{3,}\s*$").expect("hr regex"));
static MD_TABLE_PIPE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*\|\s*").expect("table pipe regex"));

static TEMP_RANGE_C: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(^|[^\p{L}\p{N}_])([-+\u{2212}]?\d+(?:\.\d+)?)\s*[\u{2013}\u{2014}-]\s*([-+\u{2212}]?\d+(?:\.\d+)?)\s*\u{00B0}\s*C\b",
    )
    .expect("temperature range C regex")
});
static TEMP_RANGE_F: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(^|[^\p{L}\p{N}_])([-+\u{2212}]?\d+(?:\.\d+)?)\s*[\u{2013}\u{2014}-]\s*([-+\u{2212}]?\d+(?:\.\d+)?)\s*\u{00B0}\s*F\b",
    )
    .expect("temperature range F regex")
});
static DEGREE_UNIT_C: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(^|[^\p{L}\p{N}_])([-+]?\d+(?:\.\d+)?)\s*\u{00B0}\s*C\b")
        .expect("degree C regex")
});
static DEGREE_UNIT_F: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(^|[^\p{L}\p{N}_])([-+]?\d+(?:\.\d+)?)\s*\u{00B0}\s*F\b")
        .expect("degree F regex")
});
static BARE_DEGREE_C: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\u{00B0}\s*C\b").expect("bare degree C regex"));
static BARE_DEGREE_F: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\u{00B0}\s*F\b").expect("bare degree F regex"));
static NUMBER_DEGREE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(^|[^\p{L}\p{N}_])([-+]?\d+(?:\.\d+)?)\s*\u{00B0}").expect("number degree regex")
});
static UNIT_REGEXES: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r"km\s*/\s*h", "kilometres per hour"),
        (r"km/h", "kilometres per hour"),
        (r"mm", "millimetres"),
        (r"cm", "centimetres"),
        (r"m", "metres"),
    ]
    .into_iter()
    .map(|(pattern, word)| {
        (
            Regex::new(&format!(r"(?i)(\d)\s*{pattern}\b")).expect("unit regex"),
            word,
        )
    })
    .collect()
});
static NUMERIC_RATE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\d)\s*/\s*([A-Za-z])").expect("rate regex"));
static CURRENCY_REGEXES: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r"(?i)NZ\$\s*([\d,]*\d(?:\.\d+)?)", "New Zealand dollars"),
        (r"(?i)A\$\s*([\d,]*\d(?:\.\d+)?)", "Australian dollars"),
        (r"(?i)US\$\s*([\d,]*\d(?:\.\d+)?)", "US dollars"),
        ("€\\s*([\\d,]*\\d(?:\\.\\d+)?)", "euros"),
        ("£\\s*([\\d,]*\\d(?:\\.\\d+)?)", "pounds"),
        (r"\$\s*([\d,]*\d(?:\.\d+)?)", "dollars"),
    ]
    .into_iter()
    .map(|(pattern, word)| (Regex::new(pattern).expect("currency regex"), word))
    .collect()
});
static PERCENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\d)\s*%").expect("percent regex"));
static EMOJI_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"[\u{1F1E6}-\u{1F1FF}\u{1F300}-\u{1F5FF}\u{1F600}-\u{1F64F}\u{1F680}-\u{1F6FF}\u{1F700}-\u{1F77F}\u{1F780}-\u{1F7FF}\u{1F800}-\u{1F8FF}\u{1F900}-\u{1F9FF}\u{1FA00}-\u{1FAFF}\u{2600}-\u{27BF}]+",
    )
    .expect("emoji regex")
});
static VARIATION_SELECTOR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\u{FE0E}\u{FE0F}]").expect("variation selector regex"));

static FILENAME_EXT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)[\w.-]{0,60}\.(?:wav|ogg|mp3|flac|m4a|aac|py|pyc|ts|tsx|js|jsx|mjs|cjs|json|yaml|yml|toml|",
        r"md|mdx|txt|csv|xlsx|xls|pdf|png|jpg|jpeg|gif|webp|svg|log|sql|sh|bash|zsh|rs|go|java|rb|php|",
        r"html|css|lock|tar|gz|zip|db|sqlite|sqlite3|onnx|pt|bin|env|ini|conf|cfg|xml)\b"
    ))
    .expect("filename extension regex")
});
static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
        .expect("uuid regex")
});
static HASH_PREFIX_HEX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:sha(?:-?256|-?512|-?1|3)?|blake2[ab]?|md5|crc32?)[:\s]+[0-9a-fA-F]{7,64}")
        .expect("hash prefix regex")
});
static HEX_RUN_FULL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-fA-F]{7,64}$").expect("hex run regex"));
static IDENTIFIER_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9_./~@-]+").expect("identifier token regex"));
static DATE_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{4}[-/]\d{1,2}(?:[-/]\d{1,2})?$").expect("date token regex"));

static SMOOTH_TRIPLE_NEWLINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n{3,}").expect("triple newline regex"));
static SMOOTH_MULTISPACE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[ \t]{2,}").expect("multispace regex"));
static SMOOTH_SPACE_BEFORE_PUNCT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+([,.;:!?])").expect("space before punct regex"));
static FOUR_DOTS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.{4,}").expect("four dots regex"));
static COLON_CLOSE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([^0-9])(?:[:;]\s*)+$").expect("colon close regex"));
static NEWLINE_AFTER_PUNCT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([.!?;:,])\n").expect("newline after punct regex"));
static DOUBLE_NEWLINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n{2,}").expect("double newline regex"));
static DOT_SPACE_DOT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.\s*\.").expect("dot space dot regex"));

fn html_unescape(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut idx = 0usize;
    while let Some(rel) = input[idx..].find('&') {
        let start = idx + rel;
        out.push_str(&input[idx..start]);
        let rest = &input[start + 1..];
        let Some(semi_rel) = rest.find(';') else {
            out.push_str(&input[start..]);
            return out;
        };
        if semi_rel == 0 || semi_rel > 32 || rest[..semi_rel].chars().any(char::is_whitespace) {
            out.push('&');
            idx = start + 1;
            continue;
        }
        let entity = &rest[..semi_rel];
        let decoded = if let Some(hex) = entity
            .strip_prefix("#x")
            .or_else(|| entity.strip_prefix("#X"))
        {
            u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
        } else if let Some(decimal) = entity.strip_prefix('#') {
            decimal.parse::<u32>().ok().and_then(char::from_u32)
        } else {
            match entity.to_ascii_lowercase().as_str() {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{00A0}'),
                "mdash" => Some('\u{2014}'),
                "ndash" => Some('\u{2013}'),
                "hellip" => Some('\u{2026}'),
                "copy" => Some('\u{00A9}'),
                "reg" => Some('\u{00AE}'),
                "trade" => Some('\u{2122}'),
                "rsquo" => Some('\u{2019}'),
                "lsquo" => Some('\u{2018}'),
                "ldquo" => Some('\u{201C}'),
                "rdquo" => Some('\u{201D}'),
                "middot" => Some('\u{00B7}'),
                "bull" => Some('\u{2022}'),
                "deg" => Some('\u{00B0}'),
                "euro" => Some('\u{20AC}'),
                "pound" => Some('\u{00A3}'),
                "yen" => Some('\u{00A5}'),
                "cent" => Some('\u{00A2}'),
                _ => None,
            }
        };
        match decoded {
            Some(ch) => {
                out.push(ch);
                idx = start + 1 + semi_rel + 1;
            }
            None => {
                out.push('&');
                idx = start + 1;
            }
        }
    }
    out.push_str(&input[idx..]);
    out
}

/// Remove complete `<think ...>...</think>`-style blocks (all canonical tag names).
pub fn strip_complete_think_blocks(text: &str) -> String {
    let mut out = text.to_owned();
    for regex in THINK_COMPLETE_REGEXES.iter() {
        out = regex.replace_all(&out, "").into_owned();
    }
    out
}

/// True when `text` contains an opening reasoning tag (complete or unterminated).
pub fn has_open_think_tag(text: &str) -> bool {
    THINK_OPEN_RE.is_match(text)
}

/// Byte offset of the earliest opening reasoning tag, if any.
pub fn open_think_tag_start(text: &str) -> Option<usize> {
    THINK_OPEN_RE.find(text).map(|matched| matched.start())
}

fn strip_single_delimited(text: &str, delim: char) -> String {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let delim_len = delim.len_utf8();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        let (idx, ch) = chars[i];
        let isolated = ch == delim
            && (i == 0 || chars[i - 1].1 != delim)
            && (i + 1 >= chars.len() || chars[i + 1].1 != delim);
        if isolated && idx >= cursor {
            let mut found = None;
            let mut j = i + 1;
            while j < chars.len() {
                let (jidx, jch) = chars[j];
                if jch == delim
                    && chars[j - 1].1 != delim
                    && (j + 1 >= chars.len() || chars[j + 1].1 != delim)
                {
                    found = Some((j, jidx));
                    break;
                }
                j += 1;
            }
            if let Some((j, jidx)) = found {
                out.push_str(&text[cursor..idx]);
                out.push_str(&text[idx + delim_len..jidx]);
                cursor = jidx + delim_len;
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&text[cursor..]);
    out
}

fn strip_media_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("MEDIA:") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let end = after
            .char_indices()
            .find(|(_, ch)| ch.is_whitespace())
            .map_or(after.len(), |(idx, _)| idx);
        let token = &after[..end];
        let mut trim = end;
        for (idx, ch) in token.char_indices().rev() {
            if matches!(ch, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']') {
                trim = idx;
            } else {
                break;
            }
        }
        out.push(' ');
        rest = &after[trim.max(1)..];
    }
    out.push_str(rest);
    out
}

/// Markdown/Telegram markup stripping step (`text_normalize.strip_markdown_for_tts` step).
pub fn strip_markdown_markup(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut out = html_unescape(text);
    out = MD_CODE_BLOCK_RE.replace_all(&out, " ").into_owned();
    out = MD_IMAGE_RE
        .replace_all(&out, |caps: &Captures| {
            let inner = caps.get(1).map_or("", |m| m.as_str());
            if inner.is_empty() {
                " ".to_owned()
            } else {
                format!(" {inner} ")
            }
        })
        .into_owned();
    out = MD_LINK_RE
        .replace_all(&out, |caps: &Captures| {
            caps.get(1).map_or("", |m| m.as_str()).to_owned()
        })
        .into_owned();
    out = MD_URL_RE.replace_all(&out, "").into_owned();
    out = strip_media_paths(&out);
    out = MD_INLINE_CODE_RE
        .replace_all(&out, |caps: &Captures| {
            caps.get(1).map_or("", |m| m.as_str()).to_owned()
        })
        .into_owned();
    out = MD_BOLD_RE
        .replace_all(&out, |caps: &Captures| {
            caps.get(1).map_or("", |m| m.as_str()).to_owned()
        })
        .into_owned();
    out = MD_UNDERSCORE_BOLD_RE
        .replace_all(&out, |caps: &Captures| {
            caps.get(1).map_or("", |m| m.as_str()).to_owned()
        })
        .into_owned();
    out = strip_single_delimited(&out, '*');
    out = strip_single_delimited(&out, '_');
    out = MD_STRIKE_RE
        .replace_all(&out, |caps: &Captures| {
            caps.get(1).map_or("", |m| m.as_str()).to_owned()
        })
        .into_owned();
    out = MD_HEADING_RE
        .replace_all(&out, |caps: &Captures| {
            let title = caps.get(1).map_or("", |m| m.as_str()).trim_end();
            format!("{title}{HEAD_SENTINEL}")
        })
        .into_owned();
    out = MD_BLOCKQUOTE_RE.replace_all(&out, "").into_owned();
    out = MD_LIST_RE.replace_all(&out, "").into_owned();
    out = MD_HR_RE.replace_all(&out, "").into_owned();
    out = MD_TABLE_PIPE_RE.replace_all(&out, "; ").into_owned();
    out
}

fn temperature_range_replacement(caps: &Captures, word: &str) -> String {
    let prefix = caps.get(1).map_or("", |m| m.as_str());
    let start = caps
        .get(2)
        .map_or("", |m| m.as_str())
        .replace('\u{2212}', "-");
    let end = caps
        .get(3)
        .map_or("", |m| m.as_str())
        .replace('\u{2212}', "-");
    format!("{prefix}{start} to {end} degrees {word}")
}

fn degree_unit_replacement(caps: &Captures, word: &str) -> String {
    let prefix = caps.get(1).map_or("", |m| m.as_str());
    let number = caps.get(2).map_or("", |m| m.as_str());
    format!("{prefix}{number} degrees {word}")
}

/// Symbol/unit/currency/emoji expansion step (`normalize_symbols_for_tts`).
pub fn normalize_symbols_for_tts(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut out = text.to_owned();
    out = out.replace(['\u{00A0}', '\u{2007}', '\u{202F}'], " ");
    out = out.replace('\u{2212}', "-").replace('\u{2026}', "...");
    out = TEMP_RANGE_C
        .replace_all(&out, |caps: &Captures| {
            temperature_range_replacement(caps, "Celsius")
        })
        .into_owned();
    out = TEMP_RANGE_F
        .replace_all(&out, |caps: &Captures| {
            temperature_range_replacement(caps, "Fahrenheit")
        })
        .into_owned();
    out = DEGREE_UNIT_C
        .replace_all(&out, |caps: &Captures| {
            degree_unit_replacement(caps, "Celsius")
        })
        .into_owned();
    out = DEGREE_UNIT_F
        .replace_all(&out, |caps: &Captures| {
            degree_unit_replacement(caps, "Fahrenheit")
        })
        .into_owned();
    out = BARE_DEGREE_C
        .replace_all(&out, "degrees Celsius")
        .into_owned();
    out = BARE_DEGREE_F
        .replace_all(&out, "degrees Fahrenheit")
        .into_owned();
    out = NUMBER_DEGREE
        .replace_all(&out, |caps: &Captures| {
            let prefix = caps.get(1).map_or("", |m| m.as_str());
            let number = caps.get(2).map_or("", |m| m.as_str());
            format!("{prefix}{number} degrees")
        })
        .into_owned();
    out = out.replace('\u{00B0}', " degrees");
    for (regex, word) in UNIT_REGEXES.iter() {
        out = regex
            .replace_all(&out, |caps: &Captures| {
                let digit = caps.get(1).map_or("", |m| m.as_str());
                format!("{digit} {word}")
            })
            .into_owned();
    }
    out = NUMERIC_RATE_RE
        .replace_all(&out, |caps: &Captures| {
            let digit = caps.get(1).map_or("", |m| m.as_str());
            let letter = caps.get(2).map_or("", |m| m.as_str());
            format!("{digit} per {letter}")
        })
        .into_owned();
    for (regex, word) in CURRENCY_REGEXES.iter() {
        out = regex
            .replace_all(&out, |caps: &Captures| {
                let amount = caps.get(1).map_or("", |m| m.as_str());
                format!("{amount} {word}")
            })
            .into_owned();
    }
    out = PERCENT_RE
        .replace_all(&out, |caps: &Captures| {
            let digit = caps.get(1).map_or("", |m| m.as_str());
            format!("{digit} percent")
        })
        .into_owned();
    out = out.replace('&', " and ");
    for bullet in ['\u{2022}', '\u{25E6}', '\u{25AA}', '\u{25AB}'] {
        out = out.replace(bullet, " ");
    }
    out = out.replace('\u{2192}', " to ");
    out = out.replace('\u{21D2}', " to ");
    out = out.replace('\u{2248}', " about ");
    out = out.replace('~', " about ");
    out = VARIATION_SELECTOR_RE.replace_all(&out, "").into_owned();
    EMOJI_RE.replace_all(&out, "").into_owned()
}

fn is_dense_identifier(token: &str) -> bool {
    if token.contains('@') || DATE_TOKEN_RE.is_match(token) {
        return false;
    }
    if token.starts_with("~/")
        || token.starts_with("./")
        || token.starts_with("../")
        || token.starts_with('/')
    {
        return true;
    }
    let has_digit = token.chars().any(|ch| ch.is_ascii_digit());
    if token.contains('/') && (FILENAME_EXT_RE.is_match(token) || has_digit) {
        return true;
    }
    if FILENAME_EXT_RE.is_match(token) || UUID_RE.is_match(token) {
        return true;
    }
    if HEX_RUN_FULL_RE.is_match(token) && has_digit {
        return true;
    }
    if !has_digit {
        return false;
    }
    let seps = ['_', '.', '/']
        .iter()
        .filter(|ch| token.contains(**ch))
        .count();
    let hyphens = token.matches('-').count();
    if seps >= 2 || hyphens >= 2 {
        return true;
    }
    token.contains('/') || (hyphens >= 1 && seps >= 1)
}

/// Silence identifier-dense machine tokens (filenames, hashes, UUIDs, model ids, paths).
pub fn prune_identifier_tokens_for_tts(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let out = HASH_PREFIX_HEX_RE.replace_all(text, " ");
    IDENTIFIER_TOKEN_RE
        .replace_all(&out, |caps: &Captures| {
            let token = caps.get(0).map_or("", |m| m.as_str());
            if is_dense_identifier(token) {
                " ".to_owned()
            } else {
                token.to_owned()
            }
        })
        .into_owned()
}

fn space_after_sentence_punctuation(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 8);
    for (index, ch) in chars.iter().enumerate() {
        out.push(*ch);
        if matches!(ch, ',' | '.' | ';' | ':' | '!' | '?') {
            let previous_alnum = index > 0 && chars[index - 1].is_ascii_alphanumeric();
            let next_letter = chars
                .get(index + 1)
                .is_some_and(|next| next.is_ascii_alphabetic());
            if !previous_alnum && next_letter {
                out.push(' ');
            }
        }
    }
    out
}

fn close_trailing_colon(text: &str) -> String {
    COLON_CLOSE_RE
        .replace(text, |caps: &Captures| {
            format!("{}.", caps.get(1).map_or("", |m| m.as_str()))
        })
        .into_owned()
}

/// Heading/sentence/whitespace smoothing step (`smooth_whitespace_for_tts`).
pub fn smooth_whitespace_for_tts(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let raw_lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let add_sentence_pauses = raw_lines
        .iter()
        .filter(|line| !line.replace(HEAD_SENTINEL, "").trim().is_empty())
        .count()
        > 1;
    let mut lines: Vec<String> = Vec::new();
    let mut pending_heading: Option<String> = None;
    for raw_line in &raw_lines {
        let is_heading = raw_line.trim_end().ends_with(HEAD_SENTINEL);
        let mut line = raw_line.replace(HEAD_SENTINEL, "").trim().to_owned();
        if line.is_empty() {
            if pending_heading.is_none()
                && lines.last().is_some_and(|previous| !previous.is_empty())
            {
                lines.push(String::new());
            }
            continue;
        }
        if is_heading {
            if let Some(heading) = pending_heading.take() {
                let trimmed = heading.trim_end_matches(['.', ':', ';', ',']);
                lines.push(format!("{trimmed}."));
            }
            pending_heading = Some(line.trim_end_matches(['.', ':', ';', ',']).to_owned());
            continue;
        }
        if let Some(heading) = pending_heading.take() {
            let trimmed = heading.trim_end_matches(['.', ':', ';', ',']);
            line = format!("{trimmed}, {line}");
        }
        if add_sentence_pauses {
            match line.chars().last() {
                Some(':') | Some(';') => {
                    let closed = line.trim_end_matches([':', ';']).trim_end();
                    line = format!("{closed}.");
                }
                Some('.') | Some('!') | Some('?') => {}
                _ => line.push('.'),
            }
        }
        lines.push(line);
    }
    if let Some(heading) = pending_heading.take() {
        let trimmed = heading.trim_end_matches(['.', ':', ';', ',']);
        lines.push(format!("{trimmed}."));
    }
    let mut out = lines.join("\n");
    out = SMOOTH_TRIPLE_NEWLINE_RE
        .replace_all(&out, "\n\n")
        .into_owned();
    out = SMOOTH_MULTISPACE_RE.replace_all(&out, " ").into_owned();
    out = SMOOTH_SPACE_BEFORE_PUNCT_RE
        .replace_all(&out, |caps: &Captures| {
            caps.get(1).map_or("", |m| m.as_str()).to_owned()
        })
        .into_owned();
    out = space_after_sentence_punctuation(&out);
    out = FOUR_DOTS_RE.replace_all(&out, "...").into_owned();
    out = close_trailing_colon(&out);
    out.trim().to_owned()
}

/// Newline flattening for single-line TTS payloads (`flatten_newlines_for_payload`).
pub fn flatten_newlines_for_payload(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut out = DOUBLE_NEWLINE_RE.replace_all(text, ". ").into_owned();
    out = NEWLINE_AFTER_PUNCT_RE
        .replace_all(&out, |caps: &Captures| {
            format!("{} ", caps.get(1).map_or("", |m| m.as_str()))
        })
        .into_owned();
    out = out.replace('\n', ". ");
    out = DOT_SPACE_DOT_RE.replace_all(&out, ".").into_owned();
    out = SMOOTH_MULTISPACE_RE.replace_all(&out, " ").into_owned();
    out = close_trailing_colon(&out);
    out.trim().to_owned()
}

/// Remove reasoning blocks and the turn-end file-mutation verifier footer.
pub fn strip_nonspoken_blocks(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut out = text.to_owned();
    for regex in THINK_COMPLETE_REGEXES.iter() {
        out = regex.replace_all(&out, " ").into_owned();
    }
    if let Some(start) = open_think_tag_start(&out) {
        out.truncate(start);
        out.push(' ');
    }
    VERIFIER_FOOTER_RE.replace_all(&out, " ").into_owned()
}

/// Full spoken-text pipeline (`prepare_spoken_text` with an explicit character cap).
pub fn prepare_spoken_text_with_limit(text: &str, max_chars: Option<usize>) -> String {
    let mut spoken = text.to_owned();
    for step in [
        strip_nonspoken_blocks,
        strip_markdown_markup,
        normalize_symbols_for_tts,
        prune_identifier_tokens_for_tts,
        smooth_whitespace_for_tts,
        flatten_newlines_for_payload,
    ] {
        spoken = step(&spoken);
    }
    if let Some(limit) = max_chars.filter(|limit| *limit > 0)
        && spoken.chars().count() > limit
    {
        spoken = spoken.chars().take(limit).collect::<String>();
        spoken = spoken.trim_end().to_owned();
    }
    spoken
}

/// Default `prepare_spoken_text` (4000-character cap).
pub fn prepare_spoken_text(text: &str) -> String {
    prepare_spoken_text_with_limit(text, Some(DEFAULT_PREPARE_MAX_CHARS))
}

/// Upstream `_strip_markdown_for_tts`: full spoken-text pipeline without a length cap.
pub fn strip_markdown_for_tts(text: &str) -> String {
    prepare_spoken_text_with_limit(text, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_celsius_and_weather_units() {
        let raw = "## Christchurch today\n\n- **Now:** about **14°C**, feels like **14°C**\n- **Wind:** 9 km/h\n- **Rain:** 1.3 mm\n- **Range:** 11\u{2013}17°C\n";
        let spoken = prepare_spoken_text(raw);
        assert!(!spoken.contains("##"));
        assert!(!spoken.contains("**"));
        assert!(spoken.contains("14 degrees Celsius"), "{spoken}");
        assert!(spoken.contains("11 to 17 degrees Celsius"), "{spoken}");
        assert!(spoken.contains("9 kilometres per hour"), "{spoken}");
        assert!(spoken.contains("1.3 millimetres"), "{spoken}");
        assert!(!spoken.contains("°C"));
        assert!(!spoken.contains("km/h"));
    }

    #[test]
    fn polish_edge_cases_match_upstream() {
        assert_eq!(
            prepare_spoken_text("## Weather\nIt will be sunny"),
            "Weather, It will be sunny."
        );
        assert!(prepare_spoken_text("measured in °C").contains("degrees Celsius"));
        assert!(prepare_spoken_text("US$300, next").contains("300 US dollars"));
        assert!(prepare_spoken_text("$5/month").contains("5 dollars per month"));
        assert!(prepare_spoken_text("choose and/or option").contains("and/or"));
        assert!(prepare_spoken_text("status N/A here").contains("N/A"));
        assert!(prepare_spoken_text("due 2026/06/02 ok").contains("2026/06/02"));
        assert_eq!(
            prepare_spoken_text("Here is the list:"),
            "Here is the list."
        );
        assert_eq!(prepare_spoken_text("Final score 3:2"), "Final score 3:2");
    }

    #[test]
    fn strips_media_and_identifier_links() {
        let raw = "The files are below.\nMEDIA:/Users/ricardo.mendes/Documents/inference-server-shopping-list.xlsx\nBye.";
        let spoken = prepare_spoken_text(raw);
        assert!(!spoken.contains("MEDIA"));
        assert!(!spoken.contains("shopping-list"));
        assert!(!spoken.contains("xlsx"));
        assert!(spoken.contains("below"));
        assert!(spoken.contains("Bye"));
        assert_eq!(
            prepare_spoken_text("See MEDIA:/tmp/report-2026-q3.xlsx. Then reply."),
            "See. Then reply."
        );
        let list = prepare_spoken_text("Here is the list:\nMEDIA:/tmp/x.py\nMore text");
        assert!(!list.contains("list:"));
        assert!(list.contains("list."));
    }

    #[test]
    fn think_blocks_and_verifier_footer_are_silenced() {
        assert!(!strip_nonspoken_blocks("<think>a秘密b</think>").contains("a秘密b"));
        let spoken = prepare_spoken_text("<think>\nsecret reasoning\n</think>\nThe answer is 42.");
        assert!(!spoken.contains("secret reasoning"));
        assert!(spoken.contains("42"));
        let spoken = prepare_spoken_text("<think budget=high>chain of thought</think>Visible.");
        assert!(!spoken.contains("chain of thought"));
        assert!(spoken.contains("Visible"));
        let spoken = prepare_spoken_text("Answer first. <think>\ntruncated reasoning stream");
        assert!(!spoken.contains("truncated reasoning"));
        assert!(spoken.contains("Answer first"));
        let multi = strip_nonspoken_blocks("<think>a</think>one<think>b</think> two");
        assert!(multi.contains("one") && multi.contains("two"));

        let footer = "I fixed the file.\n\n⚠️ File-mutation verifier: 2 file(s) were NOT modified this turn despite any wording above that may suggest otherwise. Run `git status` or `read_file` to confirm.\n  • `tools/foo.py` — [patch] old_string not found\n  • `bar.md` — [write_file] failed";
        let spoken = prepare_spoken_text(footer);
        assert!(!spoken.contains("File-mutation verifier"));
        assert!(!spoken.contains("NOT modified"));
        assert!(spoken.contains("fixed the file"));
        assert_eq!(
            strip_nonspoken_blocks("Just a normal reply about files.").trim(),
            "Just a normal reply about files."
        );
    }

    #[test]
    fn emoji_newlines_and_thinking_tail_rules() {
        let spoken = prepare_spoken_text("Done! 🎉🚀 All tests pass ✅");
        assert!(!spoken.contains("🎉"));
        assert!(!spoken.contains("✅"));
        assert!(spoken.contains("All tests pass"));
        let spoken = prepare_spoken_text("First line\nSecond line\n\nThird paragraph");
        assert!(!spoken.contains('\n'));
        assert!(spoken.contains("First line"));
        assert!(spoken.contains("Third paragraph"));
        let flat = flatten_newlines_for_payload("Alpha.\nBeta!");
        assert!(!flat.contains(".."));
        assert!(flat.contains("Alpha.") && flat.contains("Beta!"));
        assert_eq!(
            strip_markdown_for_tts("<think>hidden</think>**Loud** and clear 🎉"),
            "Loud and clear"
        );
        assert!(
            strip_markdown_for_tts("Temp is 14°C today\nand rising").contains("degrees Celsius")
        );
        assert!(!strip_markdown_for_tts("Temp is 14°C today\nand rising").contains('\n'));
    }

    #[test]
    fn identifier_corpus_matches_shared_policy() {
        let identifier_cases: &[(&str, &[&str], &[&str])] = &[
            (
                "Saved peyton-sample-20260922.wav and peyton-sample-20260922.ogg.",
                &["peyton", "20260922", ".wav", ".ogg"],
                &["Saved", "and"],
            ),
            (
                "The digest is sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855 for the file.",
                &["e3b0c442", "7852b855", "sha256:"],
                &["The digest is", "for the file"],
            ),
            (
                "Commit 73688014f78 landed.",
                &["73688014f78"],
                &["Commit", "landed"],
            ),
            (
                "Trace id 550e8400-e29b-41d4-a716-446655440000 appears once.",
                &["550e8400", "446655440000"],
                &["Trace id", "appears once"],
            ),
            (
                "Model meta-llama/Llama-3.3-70B-Instruct is large.",
                &["meta-llama/Llama-3.3-70B-Instruct", "70B"],
                &["Model", "is large"],
            ),
            (
                "Config at ~/.config/hermes/config.yaml was read.",
                &["config.yaml", "~/.config"],
                &["Config at", "was read"],
            ),
            (
                "Version v2.1.0-beta.3 shipped.",
                &["v2.1.0-beta.3"],
                &["Version", "shipped"],
            ),
        ];
        for (raw, forbidden, required) in identifier_cases {
            let spoken = prepare_spoken_text(raw);
            for needle in *forbidden {
                assert!(
                    !spoken.contains(needle),
                    "{needle:?} leaked from {raw:?} into {spoken:?}"
                );
            }
            for needle in *required {
                assert!(
                    spoken.contains(needle),
                    "{needle:?} lost from {raw:?} -> {spoken:?}"
                );
            }
        }
        for (raw, required) in [
            (
                "The samples played cleanly, so listen again.",
                "The samples played cleanly, so listen again",
            ),
            (
                "Use git status after the change.",
                "Use git status after the change",
            ),
            ("Email me at user@example.com.", "user@example.com"),
            ("COVID-19 and well-known facts stay.", "COVID-19"),
            ("Due 2026/06/02 and status N/A here.", "2026/06/02"),
            ("The final score was 3:2.", "3:2"),
        ] {
            let spoken = prepare_spoken_text(raw);
            assert!(
                spoken.contains(required),
                "{required:?} lost from {spoken:?}"
            );
        }
        let spoken = prepare_spoken_text("Due 2026/06/02; the score was 3:2.");
        assert!(spoken.contains("2026/06/02"));
        assert!(spoken.contains("3:2"));
    }

    #[test]
    fn prepare_respects_character_cap_and_think_helpers() {
        let capped = prepare_spoken_text_with_limit("one two three four", Some(7));
        assert_eq!(capped, "one two");
        assert!(has_open_think_tag("a <think>secret"));
        assert!(!has_open_think_tag("plain text"));
        assert_eq!(
            open_think_tag_start("a <think>secret").map(|i| i > 0),
            Some(true)
        );
        assert_eq!(
            strip_complete_think_blocks("a <think>secret</think> b"),
            "a  b"
        );
    }
}
