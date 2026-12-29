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

/// Upstream-compatible `HERMES_TUI_LIGHT` / `HERMES_TUI_THEME` precedence with a small
/// `COLORFGBG` sniff; unknown input falls through to dark.
pub fn detect_light_mode(env: impl Fn(&str) -> Option<String>) -> bool {
    if let Some(value) = env("HERMES_TUI_LIGHT") {
        let value = value.trim().to_ascii_lowercase();
        match value.as_str() {
            "1" | "true" | "on" | "yes" => return true,
            "0" | "false" | "off" | "no" => return false,
            _ => {}
        }
    }
    if let Some(value) = env("HERMES_TUI_THEME") {
        match value.trim().to_ascii_lowercase().as_str() {
            "light" => return true,
            "dark" => return false,
            _ => {}
        }
    }
    if let Some(value) = env("COLORFGBG") {
        let last = value.rsplit(';').next().unwrap_or_default().trim();
        if let Ok(index) = last.parse::<u32>() {
            return index == 7 || index == 15;
        }
        // Malformed trailing fields fall through instead of reading as black (0).
    }
    env("TERM_PROGRAM").is_some_and(|value| value.trim() == "Apple_Terminal")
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
