//! Upstream `ui-tui/src/lib/emoji.ts`: text-default emoji presentation
//! normalization used before markdown text is split into lines.
//!
//! Some code points (e.g. `❤`, `⚠`, `ℹ`, `✔`) default to monochrome text
//! presentation unless followed by U+FE0F (VS16). Public display text is
//! normalized with the same conservative rules as upstream: inject VS16 only
//! after known text-default emoji, skip explicit VS15/VS16, and preserve ZWJ
//! and keycap sequences.

const VS15: char = '\u{fe0e}';
const VS16: char = '\u{fe0f}';

const TEXT_DEFAULT_EMOJI: &[u32] = &[
    0x00a9, 0x00ae, 0x203c, 0x2049, 0x2122, 0x2139, 0x2194, 0x2195, 0x2196, 0x2197, 0x2198, 0x2199,
    0x21a9, 0x21aa, 0x2328, 0x23cf, 0x23ed, 0x23ee, 0x23ef, 0x23f1, 0x23f2, 0x23f8, 0x23f9, 0x23fa,
    0x24c2, 0x25aa, 0x25ab, 0x25b6, 0x25c0, 0x25fb, 0x25fc, 0x2600, 0x2601, 0x2602, 0x2603, 0x2604,
    0x260e, 0x2611, 0x2618, 0x261d, 0x2620, 0x2622, 0x2623, 0x2626, 0x262a, 0x262e, 0x262f, 0x2638,
    0x2639, 0x263a, 0x2640, 0x2642, 0x265f, 0x2660, 0x2663, 0x2665, 0x2666, 0x2668, 0x267b, 0x267e,
    0x2692, 0x2694, 0x2695, 0x2696, 0x2697, 0x2699, 0x269b, 0x269c, 0x26a0, 0x26a7, 0x26b0, 0x26b1,
    0x26c8, 0x26cf, 0x26d1, 0x26d3, 0x26d4, 0x26e9, 0x26f0, 0x26f1, 0x26f4, 0x26f7, 0x26f8, 0x26f9,
    0x2702, 0x2708, 0x2709, 0x270c, 0x270d, 0x270f, 0x2712, 0x2714, 0x2716, 0x271d, 0x2721, 0x2733,
    0x2734, 0x2744, 0x2747, 0x2763, 0x2764, 0x27a1, 0x2934, 0x2935, 0x2b05, 0x2b06, 0x2b07, 0x3030,
    0x303d, 0x3297, 0x3299,
];

fn is_text_default_emoji(cp: u32) -> bool {
    TEXT_DEFAULT_EMOJI.contains(&cp)
}

/// Insert U+FE0F after text-default emoji code points unless the next scalar
/// is already VS15/VS16. Idempotent; strings without text-default emoji pass
/// through allocation-free.
pub fn ensure_emoji_presentation(text: &str) -> String {
    let mut chars = text.chars().peekable();
    let mut out: Option<String> = None;
    let mut last = 0usize;
    let mut offset = 0usize;
    while let Some(ch) = chars.next() {
        offset += ch.len_utf8();
        if is_text_default_emoji(ch as u32) {
            let next = chars.peek().copied();
            if next != Some(VS16) && next != Some(VS15) {
                let out = out.get_or_insert_with(|| String::with_capacity(text.len() + 8));
                out.push_str(&text[last..offset]);
                out.push(VS16);
                last = offset;
            }
        }
    }
    match out {
        Some(mut out) => {
            out.push_str(&text[last..]);
            out
        }
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VS16: &str = "\u{fe0f}";

    #[test]
    fn passes_through_ascii_and_default_emoji_unchanged() {
        assert_eq!(ensure_emoji_presentation("hello world"), "hello world");
        assert_eq!(ensure_emoji_presentation(""), "");
        assert_eq!(ensure_emoji_presentation("🚀 rocket"), "🚀 rocket");
        assert_eq!(ensure_emoji_presentation("😀"), "😀");
    }

    #[test]
    fn injects_vs16_after_text_default_emoji() {
        assert_eq!(
            ensure_emoji_presentation("⚠ careful"),
            format!("⚠{VS16} careful")
        );
        assert_eq!(ensure_emoji_presentation("ℹ info"), format!("ℹ{VS16} info"));
        assert_eq!(
            ensure_emoji_presentation("love ❤ you"),
            format!("love ❤{VS16} you")
        );
        assert_eq!(ensure_emoji_presentation("✔ done"), format!("✔{VS16} done"));
        assert_eq!(
            ensure_emoji_presentation("⚠ path: /tmp/x ❤ done"),
            format!("⚠{VS16} path: /tmp/x ❤{VS16} done")
        );
    }

    #[test]
    fn is_idempotent_and_respects_explicit_selectors() {
        let already = format!("⚠{VS16} ℹ{VS16} ❤{VS16}");
        assert_eq!(ensure_emoji_presentation(&already), already);
        assert_eq!(
            ensure_emoji_presentation(&ensure_emoji_presentation("⚠")),
            format!("⚠{VS16}")
        );
        let explicit_text = format!("❤{VS15}");
        assert_eq!(ensure_emoji_presentation(&explicit_text), explicit_text);
    }

    #[test]
    fn preserves_keycaps_and_injects_before_zwj() {
        assert_eq!(ensure_emoji_presentation("1\u{20e3}"), "1\u{20e3}");
        assert_eq!(
            ensure_emoji_presentation("\u{2764}\u{200d}🔥"),
            format!("\u{2764}{VS16}\u{200d}🔥")
        );
    }
}
