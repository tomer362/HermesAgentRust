//! Pure-Rust RTF text extraction: groups, destinations, control words,
//! `\'hh` escapes, `\uN` Unicode escapes, and paragraph/line breaks.

use super::{ExtractionError, extraction_error};

const MAX_RTF_CHARS: usize = 8 * 1024 * 1024;

pub(super) struct RtfExtraction {
    pub text: String,
    pub truncated: bool,
}

const SKIP_DESTINATIONS: &[&str] = &[
    "fonttbl",
    "colortbl",
    "stylesheet",
    "info",
    "pict",
    "object",
    "header",
    "footer",
    "headerl",
    "headerr",
    "headerf",
    "footerl",
    "footerr",
    "footerf",
    "fldinst",
    "listtable",
    "listoverridetable",
    "rsidtbl",
    "generator",
    "xmlnstbl",
    "themedata",
    "colorschememapping",
    "latentstyles",
    "datastore",
    "panose",
    "filetbl",
    "revtbl",
    "bkmkstart",
    "bkmkend",
    "annotation",
    "comment",
    "comments",
];

#[derive(Clone)]
struct Group {
    uc: usize,
    skip: bool,
}

fn cp1252(byte: u8) -> char {
    match byte {
        0x80 => '\u{20ac}',
        0x82 => '\u{201a}',
        0x83 => '\u{0192}',
        0x84 => '\u{201e}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{02c6}',
        0x89 => '\u{2030}',
        0x8a => '\u{0160}',
        0x8b => '\u{2039}',
        0x8c => '\u{0152}',
        0x8e => '\u{017d}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201c}',
        0x94 => '\u{201d}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{02dc}',
        0x99 => '\u{2122}',
        0x9a => '\u{0161}',
        0x9b => '\u{203a}',
        0x9c => '\u{0153}',
        0x9e => '\u{017e}',
        0x9f => '\u{0178}',
        other => char::from(other),
    }
}

fn decode_ansi(byte: u8, codepage: u16) -> char {
    match codepage {
        1251 => match byte {
            0x80..=0x9f => cp1252(byte),
            0xa8 => '\u{0401}',
            0xb8 => '\u{0451}',
            0xc0..=0xdf => char::from_u32(0x0410 + u32::from(byte - 0xc0)).unwrap_or('\u{fffd}'),
            0xe0..=0xff => char::from_u32(0x0430 + u32::from(byte - 0xe0)).unwrap_or('\u{fffd}'),
            other => char::from(other),
        },
        _ => cp1252(byte),
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub(super) fn extract(data: &[u8]) -> Result<RtfExtraction, ExtractionError> {
    if !data.starts_with(b"{\\rtf") {
        return Err(extraction_error(
            "Not a valid RTF document: missing {\\rtf header",
        ));
    }
    let mut out = String::new();
    let mut stack = vec![Group { uc: 1, skip: false }];
    let mut fallback_skip = 0usize;
    let mut codepage = 1252u16;
    let mut pending_high_surrogate: Option<u16> = None;
    let mut index = 0usize;
    let mut output_truncated = false;
    let mut out_chars = 0usize;
    let mut push_char = |out: &mut String, c: char, truncated: &mut bool| {
        if out_chars >= MAX_RTF_CHARS {
            *truncated = true;
            return;
        }
        out_chars += 1;
        out.push(c);
    };
    while index < data.len() {
        let state = stack
            .last()
            .cloned()
            .unwrap_or(Group { uc: 1, skip: false });
        let byte = data[index];
        match byte {
            b'{' => {
                stack.push(state);
                index += 1;
            }
            b'}' => {
                if stack.len() > 1 {
                    stack.pop();
                }
                index += 1;
            }
            b'\\' => {
                index += 1;
                if index >= data.len() {
                    break;
                }
                let next = data[index];
                match next {
                    b'\\' | b'{' | b'}' => {
                        if !state.skip {
                            if fallback_skip > 0 {
                                fallback_skip -= 1;
                            } else {
                                push_char(&mut out, next as char, &mut output_truncated);
                            }
                        }
                        index += 1;
                    }
                    b'~' => {
                        if !state.skip {
                            if fallback_skip > 0 {
                                fallback_skip -= 1;
                            } else {
                                push_char(&mut out, '\u{00a0}', &mut output_truncated);
                            }
                        }
                        index += 1;
                    }
                    b'-' => index += 1,
                    b'_' => {
                        if !state.skip {
                            if fallback_skip > 0 {
                                fallback_skip -= 1;
                            } else {
                                push_char(&mut out, '\u{2011}', &mut output_truncated);
                            }
                        }
                        index += 1;
                    }
                    b'*' => {
                        if let Some(group) = stack.last_mut() {
                            group.skip = true;
                        }
                        index += 1;
                    }
                    b'\'' => {
                        index += 1;
                        if index + 1 < data.len() {
                            let hi = hex_value(data[index]);
                            let lo = hex_value(data[index + 1]);
                            if let (Some(hi), Some(lo)) = (hi, lo)
                                && !state.skip
                            {
                                if fallback_skip > 0 {
                                    fallback_skip -= 1;
                                } else {
                                    push_char(
                                        &mut out,
                                        decode_ansi(hi * 16 + lo, codepage),
                                        &mut output_truncated,
                                    );
                                }
                            }
                            index += 2;
                        }
                    }
                    _ => {
                        // Control word: letters/param.
                        if !next.is_ascii_alphabetic() {
                            index += 1;
                            continue;
                        }
                        let word_start = index;
                        while index < data.len() && data[index].is_ascii_alphabetic() {
                            index += 1;
                        }
                        let word = String::from_utf8_lossy(&data[word_start..index]).into_owned();
                        let mut sign = 1i32;
                        if index < data.len() && data[index] == b'-' {
                            sign = -1;
                            index += 1;
                        }
                        let digit_start = index;
                        while index < data.len() && data[index].is_ascii_digit() {
                            index += 1;
                        }
                        let parameter = if digit_start < index {
                            std::str::from_utf8(&data[digit_start..index])
                                .ok()
                                .and_then(|value| value.parse::<i32>().ok())
                                .map(|value| sign * value)
                        } else {
                            None
                        };
                        // A single space delimits a control word and is not text.
                        if index < data.len() && data[index] == b' ' {
                            index += 1;
                        }
                        if SKIP_DESTINATIONS.contains(&word.as_str()) {
                            if let Some(group) = stack.last_mut() {
                                group.skip = true;
                            }
                            continue;
                        }
                        if word == "uc" {
                            if let Some(group) = stack.last_mut() {
                                group.uc = parameter.unwrap_or(1).max(0) as usize;
                            }
                            continue;
                        }
                        if word == "ansicpg" {
                            codepage = parameter
                                .and_then(|value| u16::try_from(value).ok())
                                .unwrap_or(1252);
                            continue;
                        }
                        if word == "bin" {
                            let count = parameter.unwrap_or(0).max(0) as usize;
                            index = index.saturating_add(count).min(data.len());
                            continue;
                        }
                        if state.skip {
                            continue;
                        }
                        if word == "u" {
                            let raw = parameter.unwrap_or(0);
                            let unit = if raw < 0 {
                                (raw + 65536) as u32 as u16
                            } else {
                                raw as u32 as u16
                            };
                            if (0xd800..=0xdbff).contains(&unit) {
                                pending_high_surrogate = Some(unit);
                            } else if (0xdc00..=0xdfff).contains(&unit) {
                                if let Some(high) = pending_high_surrogate.take() {
                                    let code = 0x1_0000
                                        + ((u32::from(high - 0xd800)) << 10)
                                        + u32::from(unit - 0xdc00);
                                    push_char(
                                        &mut out,
                                        char::from_u32(code).unwrap_or('\u{fffd}'),
                                        &mut output_truncated,
                                    );
                                } else {
                                    push_char(&mut out, '\u{fffd}', &mut output_truncated);
                                }
                            } else {
                                pending_high_surrogate = None;
                                push_char(
                                    &mut out,
                                    char::from_u32(u32::from(unit)).unwrap_or('\u{fffd}'),
                                    &mut output_truncated,
                                );
                            }
                            fallback_skip = state.uc;
                            continue;
                        }
                        match word.as_str() {
                            "par" | "line" | "sect" | "page" => {
                                if fallback_skip > 0 {
                                    fallback_skip -= 1;
                                } else {
                                    push_char(&mut out, '\n', &mut output_truncated);
                                }
                            }
                            "tab" | "cell" => {
                                push_char(&mut out, '\t', &mut output_truncated);
                            }
                            "row" => push_char(&mut out, '\n', &mut output_truncated),
                            "emdash" => push_char(&mut out, '\u{2014}', &mut output_truncated),
                            "endash" => push_char(&mut out, '\u{2013}', &mut output_truncated),
                            "lquote" => push_char(&mut out, '\u{2018}', &mut output_truncated),
                            "rquote" => push_char(&mut out, '\u{2019}', &mut output_truncated),
                            "ldblquote" => push_char(&mut out, '\u{201c}', &mut output_truncated),
                            "rdblquote" => push_char(&mut out, '\u{201d}', &mut output_truncated),
                            "bullet" => push_char(&mut out, '\u{2022}', &mut output_truncated),
                            "enspace" => push_char(&mut out, '\u{2002}', &mut output_truncated),
                            "emspace" => push_char(&mut out, '\u{2003}', &mut output_truncated),
                            "qmspace" => push_char(&mut out, '\u{2005}', &mut output_truncated),
                            _ => {}
                        }
                    }
                }
            }
            b'\r' | b'\n' => index += 1,
            _ => {
                if !state.skip {
                    if fallback_skip > 0 {
                        fallback_skip -= 1;
                    } else if byte < 0x80 {
                        push_char(&mut out, byte as char, &mut output_truncated);
                    } else {
                        push_char(&mut out, decode_ansi(byte, codepage), &mut output_truncated);
                    }
                }
                index += 1;
            }
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        return Err(extraction_error("RTF contains no extractable text"));
    }
    let mut result = trimmed.to_owned();
    if output_truncated {
        result.push_str("\n… [RTF extraction truncated at the bounded output limit]");
    }
    result.push('\n');
    Ok(RtfExtraction {
        text: result,
        truncated: output_truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_plain_and_formatted_rtf_groups() {
        let rtf =
            br"{\rtf1\ansi\deff0{\fonttbl{\f0 Arial;}}\fs24 {\b Bold title}\par plain body\par}";
        let text = extract(rtf).unwrap().text;
        assert_eq!(text, "Bold title\nplain body\n");
        assert!(!text.contains("Arial"));
    }

    #[test]
    fn decodes_hex_unicode_and_skips_fields_instruction() {
        let rtf =
            r#"{\rtf1{\field{\*\fldinst HYPERLINK \"x\"}{\fldrslt link}} \'e9 \u8364?}"#.as_bytes();
        let text = extract(rtf).unwrap().text;
        assert!(text.contains("link"), "{text}");
        assert!(!text.contains("HYPERLINK"), "{text}");
        assert!(text.contains("é"), "{text}");
        assert!(text.contains("€"), "{text}");
    }

    #[test]
    fn rejects_non_rtf_bytes() {
        assert!(extract(b"hello").is_err());
    }
}
