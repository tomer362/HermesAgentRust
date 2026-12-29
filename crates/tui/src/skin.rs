//! Gateway skin payload parsing and palette/branding application.
//!
//! Mirrors the bounded subset of upstream `ui-tui/src/theme.ts` (`fromSkin`)
//! and `apps/shared/src/skin.ts` needed by the Ratatui client: hexadecimal
//! color tokens (including light/dark paired overlays) and the branding
//! strings used in transcript prefixes, help headers and the composer.

use std::collections::BTreeMap;

use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkinBranding {
    pub agent_name: String,
    pub welcome: String,
    pub goodbye: String,
    pub response_label: String,
    pub prompt_symbol: String,
    pub help_header: String,
}

impl SkinBranding {
    pub fn agent_name_or_default(&self) -> &str {
        if self.agent_name.trim().is_empty() {
            "Hermes"
        } else {
            self.agent_name.trim()
        }
    }

    pub fn prompt_symbol_or_default(&self) -> &str {
        if self.prompt_symbol.trim().is_empty() {
            ">"
        } else {
            self.prompt_symbol.trim()
        }
    }

    pub fn help_header_or_default(&self) -> &str {
        if self.help_header.trim().is_empty() {
            "Local commands"
        } else {
            self.help_header.trim()
        }
    }

    pub fn response_label_or_default(&self) -> &str {
        if self.response_label.trim().is_empty() {
            "hermes"
        } else {
            self.response_label.trim()
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Skin {
    pub name: String,
    pub colors: BTreeMap<String, String>,
    pub light_colors: BTreeMap<String, String>,
    pub dark_colors: BTreeMap<String, String>,
    pub branding: SkinBranding,
    pub tool_prefix: String,
    pub help_header: String,
}

impl Skin {
    /// Parse one gateway `skin` payload. Returns `None` for an empty/absent
    /// object (the default gateway placeholder) or a non-object value.
    pub fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        if object.is_empty() {
            return None;
        }
        let colors = parse_color_map(object.get("colors"));
        let light_colors = parse_color_map(object.get("light_colors"));
        let dark_colors = parse_color_map(object.get("dark_colors"));
        let branding_object = object.get("branding").and_then(Value::as_object);
        let branding_text = |key: &str| {
            branding_object
                .and_then(|map| map.get(key))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let string = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        Some(Self {
            name: string("name"),
            colors,
            light_colors,
            dark_colors,
            branding: SkinBranding {
                agent_name: branding_text("agent_name"),
                welcome: branding_text("welcome"),
                goodbye: branding_text("goodbye"),
                response_label: branding_text("response_label"),
                prompt_symbol: branding_text("prompt_symbol"),
                help_header: branding_text("help_header"),
            },
            tool_prefix: string("tool_prefix"),
            help_header: string("help_header"),
        })
    }

    /// Paired polarity overlay merged over the base colors map, matching
    /// upstream `themeForSkin`: light terminals merge `light_colors`, dark
    /// terminals merge `dark_colors`.
    pub fn merged_colors(&self, resolved_light: bool) -> BTreeMap<String, String> {
        let mut merged = self.colors.clone();
        let paired = if resolved_light {
            &self.light_colors
        } else {
            &self.dark_colors
        };
        for (key, value) in paired {
            merged.insert(key.clone(), value.clone());
        }
        merged
    }

    /// Polarity override when the skin authors a `background` color: the
    /// skin's own canvas owns its polarity (upstream `skinIsLight`).
    pub fn background_is_light(&self) -> Option<bool> {
        let background = self.colors.get("background")?;
        let (r, g, b) = parse_hex(background)?;
        let luminance =
            (0.2126 * f64::from(r) + 0.7152 * f64::from(g) + 0.0722 * f64::from(b)) / 255.0;
        Some(luminance >= 0.55)
    }

    pub fn effective_branding(&self) -> SkinBranding {
        let mut branding = self.branding.clone();
        if branding.help_header.trim().is_empty() && !self.help_header.trim().is_empty() {
            branding.help_header = self.help_header.clone();
        }
        branding
    }
}

fn parse_color_map(value: Option<&Value>) -> BTreeMap<String, String> {
    let mut colors = BTreeMap::new();
    let Some(object) = value.and_then(Value::as_object) else {
        return colors;
    };
    for (key, value) in object {
        if let Some(text) = value.as_str()
            && parse_hex(text).is_some()
        {
            colors.insert(key.clone(), text.to_owned());
        }
    }
    colors
}

/// Parse `#RGB`, `#RRGGBB` or bare `RRGGBB` into RGB channels.
pub fn parse_hex(raw: &str) -> Option<(u8, u8, u8)> {
    let text = raw.trim().trim_start_matches('#');
    match text.len() {
        3 => {
            let r = u8::from_str_radix(&text[0..1], 16).ok()?;
            let g = u8::from_str_radix(&text[1..2], 16).ok()?;
            let b = u8::from_str_radix(&text[2..3], 16).ok()?;
            Some((r * 17, g * 17, b * 17))
        }
        6 => Some((
            u8::from_str_radix(&text[0..2], 16).ok()?,
            u8::from_str_radix(&text[2..4], 16).ok()?,
            u8::from_str_radix(&text[4..6], 16).ok()?,
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_skin_payload_and_paired_polarity_overlays() {
        let skin = Skin::from_value(&json!({
            "name": "ares",
            "colors": {
                "ui_accent": "#DD4A3A",
                "background": "#101010",
                "ui_ok": "not-a-color"
            },
            "light_colors": {"ui_accent": "#B71C1C"},
            "dark_colors": {"ui_accent": "#FF5722"},
            "branding": {
                "agent_name": "Ares Agent",
                "response_label": "⚔ Ares",
                "prompt_symbol": "⚔",
                "help_header": "[?] Available Commands"
            }
        }))
        .expect("skin");
        assert_eq!(skin.name, "ares");
        assert_eq!(
            skin.merged_colors(true).get("ui_accent").unwrap(),
            "#B71C1C"
        );
        assert_eq!(
            skin.merged_colors(false).get("ui_accent").unwrap(),
            "#FF5722"
        );
        assert!(!skin.colors.contains_key("ui_ok"));
        assert_eq!(skin.background_is_light(), Some(false));
        assert_eq!(skin.effective_branding().agent_name, "Ares Agent");
        assert_eq!(
            skin.effective_branding().help_header,
            "[?] Available Commands"
        );
        assert!(Skin::from_value(&json!({})).is_none());
    }

    #[test]
    fn hex_parser_accepts_short_and_long_forms() {
        assert_eq!(parse_hex("#fff"), Some((255, 255, 255)));
        assert_eq!(parse_hex("0a141e"), Some((10, 20, 30)));
        assert_eq!(parse_hex("#zzzzzz"), None);
    }
}
