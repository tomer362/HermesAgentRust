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
