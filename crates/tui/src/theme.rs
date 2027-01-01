//! Bounded TUI color themes (dark/light + auto detection).
//!
//! Mirrors the shape of upstream `ui-tui/src/theme.ts` at a smaller scale: a named
//! palette drives transcript, prompt, footer and markdown/code styling so a theme
//! switch restyles the whole screen without touching widget code.

use ratatui::style::Color;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeName {
    #[default]
    Dark,
    Light,
    Auto,
}

impl ThemeName {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" => Some(Self::Auto),
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::Auto => "auto",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub user: Color,
    pub assistant: Color,
    pub system: Color,
    pub system_text: Color,
    pub tool: Color,
    pub error: Color,
    pub accent: Color,
    pub muted: Color,
    pub heading: Color,
    pub bullet: Color,
    pub quote: Color,
    pub code: Color,
    pub code_border: Color,
    pub inline_code: Color,
    pub link: Color,
    pub syntax_keyword: Color,
    pub syntax_string: Color,
    pub syntax_number: Color,
    pub syntax_comment: Color,
    pub diff_added: Color,
    pub diff_removed: Color,
}

pub const DARK_PALETTE: Palette = Palette {
    user: Color::Cyan,
    assistant: Color::Green,
    system: Color::Yellow,
    system_text: Color::Gray,
    tool: Color::DarkGray,
    error: Color::Red,
    accent: Color::Cyan,
    muted: Color::DarkGray,
    heading: Color::LightCyan,
    bullet: Color::Yellow,
    quote: Color::DarkGray,
    code: Color::White,
    code_border: Color::DarkGray,
    inline_code: Color::LightMagenta,
    link: Color::LightBlue,
    syntax_keyword: Color::LightMagenta,
    syntax_string: Color::LightGreen,
    syntax_number: Color::LightYellow,
    syntax_comment: Color::DarkGray,
    diff_added: Color::LightGreen,
    diff_removed: Color::LightRed,
};

pub const LIGHT_PALETTE: Palette = Palette {
    user: Color::Blue,
    assistant: Color::Green,
    system: Color::Magenta,
    system_text: Color::DarkGray,
    tool: Color::Gray,
    error: Color::Red,
    accent: Color::Blue,
    muted: Color::Gray,
    heading: Color::Blue,
    bullet: Color::Magenta,
    quote: Color::Gray,
    code: Color::Black,
    code_border: Color::Gray,
    inline_code: Color::Magenta,
    link: Color::Blue,
    syntax_keyword: Color::Magenta,
    syntax_string: Color::Green,
    syntax_number: Color::DarkGray,
    syntax_comment: Color::Gray,
    diff_added: Color::Green,
    diff_removed: Color::Red,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub name: ThemeName,
    pub resolved: ThemeName,
    pub palette: Palette,
}

impl Default for Theme {
    fn default() -> Self {
        Self::dark()
    }
}

impl Theme {
    pub fn dark() -> Self {
        Self {
            name: ThemeName::Dark,
            resolved: ThemeName::Dark,
            palette: DARK_PALETTE,
        }
    }

    pub fn light() -> Self {
        Self {
            name: ThemeName::Light,
            resolved: ThemeName::Light,
            palette: LIGHT_PALETTE,
        }
    }

    pub fn from_name(name: ThemeName) -> Self {
        match name {
            ThemeName::Light => Self::light(),
            ThemeName::Dark => Self::dark(),
            ThemeName::Auto => Self::auto(),
        }
    }

    /// Resolve a theme name against the environment plus live OSC 10/11
    /// probe answers (injectable for tests; explicit env pins still win).
    pub fn resolve_with_probe(
        name: ThemeName,
        probed_background: Option<&str>,
        probed_foreground: Option<&str>,
    ) -> Self {
        match name {
            ThemeName::Light => Self::light(),
            ThemeName::Dark => Self::dark(),
            ThemeName::Auto => {
                let light = detect_light_mode_with_probe(
                    |key| std::env::var(key).ok(),
                    &["Apple_Terminal"],
                    probed_background,
                    probed_foreground,
                );
                Self {
                    name: ThemeName::Auto,
                    resolved: if light {
                        ThemeName::Light
                    } else {
                        ThemeName::Dark
                    },
                    palette: if light { LIGHT_PALETTE } else { DARK_PALETTE },
                }
            }
        }
    }

    pub fn auto() -> Self {
        let light = detect_light_mode(|key| std::env::var(key).ok());
        Self {
            name: ThemeName::Auto,
            resolved: if light {
                ThemeName::Light
            } else {
                ThemeName::Dark
            },
            palette: if light { LIGHT_PALETTE } else { DARK_PALETTE },
        }
    }

    /// Apply a gateway skin palette over the base theme, respecting paired
    /// light/dark overlays and skin-authored background polarity.
    pub fn with_skin(self, skin: &crate::skin::Skin) -> Self {
        let resolved = match skin.background_is_light() {
            Some(true) => ThemeName::Light,
            Some(false) => ThemeName::Dark,
            None => self.resolved,
        };
        let base = if resolved == ThemeName::Light {
            LIGHT_PALETTE
        } else {
            DARK_PALETTE
        };
        let colors = skin.merged_colors(resolved == ThemeName::Light);
        let hex = |key: &str| -> Option<Color> {
            colors
                .get(key)
                .and_then(|value| crate::skin::parse_hex(value))
                .map(|(r, g, b)| Color::Rgb(r, g, b))
        };
        let accent = hex("ui_accent").or_else(|| hex("banner_accent"));
        let label = hex("ui_label");
        let primary = hex("ui_primary").or_else(|| hex("banner_title"));
        let muted = hex("banner_dim")
            .or_else(|| hex("status_bar_dim"))
            .or_else(|| hex("ui_border"));
        let palette = Palette {
            user: hex("session_label")
                .or(label)
                .or(accent)
                .unwrap_or(base.user),
            assistant: hex("ui_ok")
                .or_else(|| hex("status_bar_good"))
                .unwrap_or(base.assistant),
            system: hex("ui_warn")
                .or_else(|| hex("status_bar_warn"))
                .unwrap_or(base.system),
            system_text: hex("ui_text")
                .or_else(|| hex("banner_text"))
                .unwrap_or(base.system_text),
            tool: hex("ui_tool").or(muted).unwrap_or(base.tool),
            error: hex("ui_error")
                .or_else(|| hex("status_bar_critical"))
                .unwrap_or(base.error),
            accent: accent.unwrap_or(base.accent),
            muted: muted.unwrap_or(base.muted),
            heading: primary.or(accent).unwrap_or(base.heading),
            bullet: accent.unwrap_or(base.bullet),
            quote: muted.unwrap_or(base.quote),
            code: hex("ui_text")
                .or_else(|| hex("banner_text"))
                .unwrap_or(base.code),
            code_border: hex("ui_border")
                .or_else(|| hex("banner_border"))
                .unwrap_or(base.code_border),
            inline_code: hex("ui_accent")
                .or_else(|| hex("banner_accent"))
                .unwrap_or(base.inline_code),
            link: hex("status_bar_strong")
                .or_else(|| hex("ui_accent"))
                .unwrap_or(base.link),
            syntax_keyword: hex("syntax_keyword").unwrap_or(base.syntax_keyword),
            syntax_string: hex("syntax_string").unwrap_or(base.syntax_string),
            syntax_number: hex("syntax_number").unwrap_or(base.syntax_number),
            syntax_comment: hex("syntax_comment")
                .or(muted)
                .unwrap_or(base.syntax_comment),
            diff_added: hex("diff_added")
                .or_else(|| hex("ui_ok"))
                .unwrap_or(base.diff_added),
            diff_removed: hex("diff_removed")
                .or_else(|| hex("ui_error"))
                .unwrap_or(base.diff_removed),
        };
        Self {
            name: self.name,
            resolved,
            palette,
        }
    }
}

/// Upstream-compatible `HERMES_TUI_LIGHT` / `HERMES_TUI_THEME` precedence with
/// `HERMES_TUI_BACKGROUND` luminance, `COLORFGBG` and the Terminal.app
/// fallback allow-list; unknown input falls through to dark.
///
/// Order:
/// 1. `HERMES_TUI_LIGHT` boolean (`1`/`true`/`yes`/`on` vs false words)
/// 2. `HERMES_TUI_THEME` `light` / `dark`
/// 3. `HERMES_TUI_BACKGROUND` strict 3- or 6-digit hex luminance ≥ 0.6
/// 4. `COLORFGBG` last field: 7/15 light, other 0–15 slots authoritative dark
/// 5. `TERM_PROGRAM` Apple Terminal fallback
pub fn detect_light_mode(env: impl Fn(&str) -> Option<String>) -> bool {
    detect_light_mode_with_defaults(env, &["Apple_Terminal"])
}

/// Same as [`detect_light_mode`] with an injectable light-default
/// `TERM_PROGRAM` allow-list so precedence over `COLORFGBG` can be tested.
pub fn detect_light_mode_with_defaults(
    env: impl Fn(&str) -> Option<String>,
    light_default_term_programs: &[&str],
) -> bool {
    detect_light_mode_with_probe(env, light_default_term_programs, None, None)
}

/// Full precedence chain with live OSC 10/11 probe answers injected: explicit
/// env pins, trusted probed background (pure black is the unset-default
/// fingerprint and is distrusted), probed foreground polarity tiebreaker, then
/// `HERMES_TUI_BACKGROUND`, `COLORFGBG` and the `TERM_PROGRAM` allow-list.
pub fn detect_light_mode_with_probe(
    env: impl Fn(&str) -> Option<String>,
    light_default_term_programs: &[&str],
    probed_background: Option<&str>,
    probed_foreground: Option<&str>,
) -> bool {
    let true_word = |value: &str| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        )
    };
    let false_word = |value: &str| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    };
    if let Some(value) = env("HERMES_TUI_LIGHT") {
        if true_word(&value) {
            return true;
        }
        if false_word(&value) {
            return false;
        }
    }
    if let Some(value) = env("HERMES_TUI_THEME") {
        match value.trim().to_ascii_lowercase().as_str() {
            "light" => return true,
            "dark" => return false,
            _ => {}
        }
    }
    if let Some(value) = probed_background.filter(|value| value.trim() != "#000000")
        && let Some(luminance) = background_luminance(value)
    {
        return luminance >= 0.6;
    }
    if let Some(foreground) = probed_foreground
        && let Some(inferred) = crate::terminal::polarity_background_from_foreground(foreground)
        && let Some(luminance) = background_luminance(inferred)
    {
        return luminance >= 0.6;
    }
    if let Some(value) = env("HERMES_TUI_BACKGROUND")
        && let Some(luminance) = background_luminance(&value)
    {
        return luminance >= 0.6;
    }
    if let Some(value) = env("COLORFGBG") {
        let last = value.rsplit(';').next().unwrap_or_default().trim();
        if !last.is_empty()
            && last.chars().all(|ch| ch.is_ascii_digit())
            && let Ok(index) = last.parse::<u32>()
        {
            if index == 7 || index == 15 {
                return true;
            }
            if index < 16 {
                return false;
            }
        }
        // Malformed/non-ANSI trailing fields fall through instead of reading as black (0).
    }
    env("TERM_PROGRAM")
        .map(|value| value.trim().to_owned())
        .is_some_and(|value| {
            light_default_term_programs
                .iter()
                .any(|allowed| *allowed == value)
        })
}

/// Strict 3- or 6-digit hex luminance (Rec. 709) used for background hints.
fn background_luminance(raw: &str) -> Option<f64> {
    let trimmed = raw.trim().to_ascii_lowercase();
    let hex = trimmed.strip_prefix('#').unwrap_or(&trimmed);
    let parse_byte = |text: &str| u8::from_str_radix(text, 16).ok();
    let (r, g, b) = match hex.len() {
        6 => (
            parse_byte(&hex[0..2])?,
            parse_byte(&hex[2..4])?,
            parse_byte(&hex[4..6])?,
        ),
        3 => {
            let r = parse_byte(&hex[0..1])?;
            let g = parse_byte(&hex[1..2])?;
            let b = parse_byte(&hex[2..3])?;
            (r * 17, g * 17, b * 17)
        }
        _ => return None,
    };
    Some((0.2126 * f64::from(r) + 0.7152 * f64::from(g) + 0.0722 * f64::from(b)) / 255.0)
}

/// Terminal default colors (OSC 11 background + OSC 10 foreground) for a
/// resolved theme and optional gateway skin. A skin owns both defaults only
/// when it authors a paintable `background`; otherwise both restore to the
/// terminal's own defaults. The foreground resolves to the skin's text tone
/// (or the base theme text seed) via the theme's resolved polarity.
pub fn terminal_defaults_for(
    theme: &Theme,
    skin: Option<&crate::skin::Skin>,
) -> (Option<String>, Option<String>) {
    const DARK_TEXT_HEX: &str = "#fff8dc";
    const LIGHT_TEXT_HEX: &str = "#3d2f13";
    let background = skin
        .and_then(|skin| skin.colors.get("background"))
        .filter(|value| crate::terminal::is_paintable_hex(value))
        .cloned();
    let foreground = background.as_ref().map(|_| {
        let from_skin = skin.and_then(|skin| {
            let merged = skin.merged_colors(theme.resolved == ThemeName::Light);
            merged
                .get("ui_text")
                .or_else(|| merged.get("banner_text"))
                .and_then(|value| crate::skin::parse_hex(value))
                .map(|(r, g, b)| format!("#{r:02x}{g:02x}{b:02x}"))
        });
        from_skin.unwrap_or_else(|| match theme.resolved {
            ThemeName::Light => LIGHT_TEXT_HEX.to_owned(),
            _ => DARK_TEXT_HEX.to_owned(),
        })
    });
    (background, foreground)
}

/// Explicit user shell/environment theme pin. Persisted state is consulted
/// only when the environment does not pin a theme.
pub fn env_theme_override(env: impl Fn(&str) -> Option<String>) -> Option<ThemeName> {
    if let Some(value) = env("HERMES_TUI_LIGHT") {
        match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "yes" => return Some(ThemeName::Light),
            "0" | "false" | "off" | "no" => return Some(ThemeName::Dark),
            _ => {}
        }
    }
    if let Some(value) = env("HERMES_TUI_THEME") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return ThemeName::parse(trimmed);
        }
    }
    None
}

// ── Limited-palette (Apple Terminal) ANSI-256 quantization ──────────────
//
// Ports upstream `ui-tui/src/theme.ts`: when Terminal.app advertises
// truecolor but the user did not opt in, foregrounds are remapped onto the
// xterm 256-color cube (muted roles pinned to bucket 245) and bright colors
// are steered to a readable bucket under the light-mode luminance ceiling.

const XTERM_6_LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
const ANSI_LIGHT_MAX_LUMINANCE: f64 = 0.72;
const ANSI_LIGHT_TARGET_LUMINANCE: f64 = 0.34;
const ANSI_LIGHT_MIN_SATURATION: f64 = 0.22;
const ANSI_MUTED_BUCKET: u8 = 245;

/// RGB for an xterm 256-color index (0-15 mirror the basic black slot, as
/// upstream's quantizer never selects them for normalization).
pub fn xterm_ansi256_rgb(color_number: u8) -> (u8, u8, u8) {
    if color_number >= 232 {
        let value = 8u16 + u16::from(color_number - 232) * 10;
        let value = value.min(255) as u8;
        return (value, value, value);
    }
    if color_number >= 16 {
        let offset = usize::from(color_number - 16);
        return (
            XTERM_6_LEVELS[(offset / 36) % 6],
            XTERM_6_LEVELS[(offset / 6) % 6],
            XTERM_6_LEVELS[offset % 6],
        );
    }
    (0, 0, 0)
}

fn rgb_to_hsl(red: u8, green: u8, blue: u8) -> (f64, f64, f64) {
    let rn = f64::from(red) / 255.0;
    let gn = f64::from(green) / 255.0;
    let bn = f64::from(blue) / 255.0;
    let max = rn.max(gn).max(bn);
    let min = rn.min(gn).min(bn);
    let lightness = (max + min) / 2.0;
    if max == min {
        return (0.0, 0.0, lightness);
    }
    let delta = max - min;
    let saturation = if lightness > 0.5 {
        delta / (2.0 - max - min)
    } else {
        delta / (max + min)
    };
    let hue = if max == rn {
        (gn - bn) / delta + if gn < bn { 6.0 } else { 0.0 }
    } else if max == gn {
        (bn - rn) / delta + 2.0
    } else {
        (rn - gn) / delta + 4.0
    } / 6.0;
    (hue, saturation, lightness)
}

fn circular_distance(a: f64, b: f64) -> f64 {
    let distance = (a - b).abs();
    distance.min(1.0 - distance)
}

fn rgb_luminance(red: u8, green: u8, blue: u8) -> f64 {
    let channel = |value: u8| {
        let normalized = f64::from(value) / 255.0;
        if normalized <= 0.03928 {
            normalized / 12.92
        } else {
            ((normalized + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(red) + 0.7152 * channel(green) + 0.0722 * channel(blue)
}

/// Rich 8-bit color number (upstream `richEightBitColorNumber`).
pub fn rich_eight_bit_color_number(red: u8, green: u8, blue: u8) -> u8 {
    let (_, saturation, lightness) = rgb_to_hsl(red, green, blue);
    if saturation < 0.15 {
        let gray = (lightness * 25.0).round() as u8;
        return if gray == 0 {
            16
        } else if gray == 25 {
            231
        } else {
            231 + gray
        };
    }
    let six = |value: u8| -> f64 {
        let value = f64::from(value);
        if value < 95.0 {
            value / 95.0
        } else {
            1.0 + (value - 95.0) / 40.0
        }
    };
    let (six_red, six_green, six_blue) = (six(red), six(green), six(blue));
    (16.0 + 36.0 * six_red.round() + 6.0 * six_green.round() + six_blue.round()) as u8
}

fn best_readable_ansi_color(red: u8, green: u8, blue: u8) -> u8 {
    let (hue, saturation, lightness) = rgb_to_hsl(red, green, blue);
    let mut best_color = rich_eight_bit_color_number(red, green, blue);
    let mut best_score = f64::INFINITY;
    for color_number in 16..=255u8 {
        let (cr, cg, cb) = xterm_ansi256_rgb(color_number);
        if rgb_luminance(cr, cg, cb) > ANSI_LIGHT_MAX_LUMINANCE {
            continue;
        }
        let (candidate_hue, candidate_saturation, candidate_lightness) = rgb_to_hsl(cr, cg, cb);
        let saturation_floor_penalty = if candidate_saturation < ANSI_LIGHT_MIN_SATURATION {
            (ANSI_LIGHT_MIN_SATURATION - candidate_saturation) * 3.0
        } else {
            0.0
        };
        let score = circular_distance(candidate_hue, hue) * 4.0
            + (candidate_saturation - saturation.max(ANSI_LIGHT_MIN_SATURATION)).abs() * 0.8
            + (candidate_lightness - lightness.min(ANSI_LIGHT_TARGET_LUMINANCE)).abs() * 2.0
            + saturation_floor_penalty;
        if score < best_score {
            best_color = color_number;
            best_score = score;
        }
    }
    best_color
}

/// Normalize one RGB color to the readable ANSI-256 bucket (upstream
/// `normalizeAnsiForeground`).
pub fn normalize_rgb_to_ansi256(red: u8, green: u8, blue: u8) -> u8 {
    let rich = rich_eight_bit_color_number(red, green, blue);
    let (rr, rg, rb) = xterm_ansi256_rgb(rich);
    if rgb_luminance(rr, rg, rb) > ANSI_LIGHT_MAX_LUMINANCE {
        best_readable_ansi_color(red, green, blue)
    } else {
        rich
    }
}

fn named_color_rgb(color: Color) -> Option<(u8, u8, u8)> {
    Some(match color {
        Color::Black => (0, 0, 0),
        Color::Red => (205, 0, 0),
        Color::Green => (0, 205, 0),
        Color::Yellow => (205, 205, 0),
        Color::Blue => (0, 0, 238),
        Color::Magenta => (205, 0, 205),
        Color::Cyan => (0, 205, 205),
        Color::Gray => (229, 229, 229),
        Color::DarkGray => (127, 127, 127),
        Color::LightRed => (255, 0, 0),
        Color::LightGreen => (0, 255, 0),
        Color::LightYellow => (255, 255, 0),
        Color::LightBlue => (92, 92, 255),
        Color::LightMagenta => (255, 0, 255),
        Color::LightCyan => (0, 255, 255),
        Color::White => (255, 255, 255),
        Color::Rgb(r, g, b) => (r, g, b),
        _ => return None,
    })
}

fn normalize_color(color: Color) -> Color {
    match color {
        Color::Indexed(_) | Color::Reset => color,
        other => named_color_rgb(other)
            .map(|(r, g, b)| Color::Indexed(normalize_rgb_to_ansi256(r, g, b)))
            .unwrap_or(other),
    }
}

/// True when the active terminal is Apple Terminal in light mode without
/// explicit truecolor (upstream `shouldNormalizeAnsiLightTheme`).
pub fn should_normalize_ansi_light_terminal(
    env: impl Fn(&str) -> Option<String>,
    is_light: bool,
) -> bool {
    if !is_light || crate::terminal::should_force_truecolor(&env) {
        return false;
    }
    let colorterm = env("COLORTERM")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let term_program = env("TERM_PROGRAM").unwrap_or_default();
    term_program.trim() == "Apple_Terminal" && colorterm != "truecolor" && colorterm != "24bit"
}

/// Quantize a theme's foreground roles for the limited-palette Apple Terminal
/// path. Other themes (dark, truecolor, non-Apple terminals) are returned
/// unchanged.
pub fn normalize_for_ansi_light_terminal(
    theme: Theme,
    env: impl Fn(&str) -> Option<String>,
    is_light: bool,
) -> Theme {
    if !should_normalize_ansi_light_terminal(&env, is_light) {
        return theme;
    }
    let palette = Palette {
        system_text: normalize_color(theme.palette.system_text),
        assistant: normalize_color(theme.palette.assistant),
        error: normalize_color(theme.palette.error),
        system: normalize_color(theme.palette.system),
        accent: normalize_color(theme.palette.accent),
        code: normalize_color(theme.palette.code),
        tool: normalize_color(theme.palette.tool),
        link: normalize_color(theme.palette.link),
        inline_code: normalize_color(theme.palette.inline_code),
        heading: normalize_color(theme.palette.heading),
        user: Color::Indexed(ANSI_MUTED_BUCKET),
        muted: Color::Indexed(ANSI_MUTED_BUCKET),
        code_border: Color::Indexed(ANSI_MUTED_BUCKET),
        quote: Color::Indexed(ANSI_MUTED_BUCKET),
        syntax_comment: Color::Indexed(ANSI_MUTED_BUCKET),
        ..theme.palette
    };
    Theme { palette, ..theme }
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
    fn probe_background_and_foreground_tiebreak_sit_between_pins_and_env() {
        let empty = env_from(&[]);
        assert!(detect_light_mode_with_probe(
            &empty,
            &["Apple_Terminal"],
            Some("#ffffff"),
            None
        ));
        assert!(!detect_light_mode_with_probe(
            &empty,
            &["Apple_Terminal"],
            Some("#1e1e1e"),
            None
        ));
        // Pure black is the unset-default fingerprint; fall through to the foreground.
        assert!(detect_light_mode_with_probe(
            &empty,
            &["Apple_Terminal"],
            Some("#000000"),
            Some("#333333")
        ));
        assert!(!detect_light_mode_with_probe(
            &empty,
            &["Apple_Terminal"],
            Some("#000000"),
            Some("#cccccc")
        ));
        // A mid-gray foreground is ambiguous and leaves the env chain untouched.
        assert!(detect_light_mode_with_probe(
            env_from(&[("HERMES_TUI_BACKGROUND", "#ffffff")]),
            &["Apple_Terminal"],
            Some("#000000"),
            Some("#808080")
        ));
        // Explicit pins outrank the probe.
        assert!(!detect_light_mode_with_probe(
            env_from(&[("HERMES_TUI_THEME", "dark")]),
            &["Apple_Terminal"],
            Some("#ffffff"),
            None
        ));
        assert!(detect_light_mode_with_probe(
            env_from(&[("HERMES_TUI_LIGHT", "1")]),
            &["Apple_Terminal"],
            Some("#000000"),
            None
        ));
    }

    #[test]
    fn ansi256_quantization_matches_upstream_policy_and_buckets() {
        assert_eq!(rich_eight_bit_color_number(0, 0, 0), 16);
        assert_eq!(rich_eight_bit_color_number(255, 255, 255), 231);
        assert_eq!(rich_eight_bit_color_number(255, 0, 0), 196);
        assert_eq!(xterm_ansi256_rgb(196), (255, 0, 0));
        assert_eq!(xterm_ansi256_rgb(232), (8, 8, 8));
        assert_eq!(xterm_ansi256_rgb(255), (238, 238, 238));

        let mut palette = LIGHT_PALETTE;
        palette.system_text = Color::Rgb(0, 0, 0);
        palette.user = Color::Rgb(12, 34, 56);
        let theme = Theme {
            name: ThemeName::Light,
            resolved: ThemeName::Light,
            palette,
        };
        let apple_light = env_from(&[("TERM_PROGRAM", "Apple_Terminal")]);
        assert!(should_normalize_ansi_light_terminal(&apple_light, true));
        let normalized = normalize_for_ansi_light_terminal(theme, &apple_light, true);
        assert_eq!(normalized.palette.user, Color::Indexed(245));
        assert_eq!(normalized.palette.muted, Color::Indexed(245));
        assert!(matches!(normalized.palette.system_text, Color::Indexed(_)));
        assert!(matches!(normalized.palette.accent, Color::Indexed(_)));

        // Dark themes, truecolor Apple Terminal and other terminals stay RGB.
        let dark = Theme::dark();
        assert_eq!(
            normalize_for_ansi_light_terminal(dark, &apple_light, false).palette,
            DARK_PALETTE
        );
        let apple_truecolor = env_from(&[
            ("TERM_PROGRAM", "Apple_Terminal"),
            ("COLORTERM", "truecolor"),
        ]);
        assert!(!should_normalize_ansi_light_terminal(
            &apple_truecolor,
            true
        ));
        let forced = env_from(&[
            ("TERM_PROGRAM", "Apple_Terminal"),
            ("HERMES_TUI_TRUECOLOR", "1"),
        ]);
        assert!(!should_normalize_ansi_light_terminal(&forced, true));
        let vscode = env_from(&[("TERM_PROGRAM", "vscode")]);
        assert!(!should_normalize_ansi_light_terminal(&vscode, true));
    }
}
