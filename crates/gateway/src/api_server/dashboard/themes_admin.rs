//! Authenticated dashboard theme and font routes.
//!
//! Bounded port of the theme/font half of upstream `hermes_cli/web_routers/dashboard_ui.py`
//! and `hermes_cli/web_server_dashboard.py`: `GET /api/dashboard/themes` merges the built-in
//! theme names with normalized user themes from `<profile>/dashboard-themes/*.yaml`;
//! `PUT /api/dashboard/theme`, `GET /api/dashboard/font` and `PUT /api/dashboard/font` persist
//! the `dashboard.theme` / `dashboard.font` keys through the comment-preserving config editor.
//! Unknown font ids coerce to `theme` like upstream so a stale client cannot wedge the picker.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{json_error, read_config, scope, state_write_lock};
use hermes_config::document;

const MAX_THEME_FILE_BYTES: u64 = 256 * 1024;
const MAX_THEME_FILES: usize = 64;
const MAX_THEME_NAME_CHARS: usize = 128;
const THEME_CUSTOM_CSS_MAX: usize = 32 * 1024;

const BUILTIN_THEMES: [(&str, &str, &str); 8] = [
    (
        "default",
        "Hermes Teal",
        "Classic dark teal — the canonical Hermes look",
    ),
    (
        "default-large",
        "Hermes Teal (Large)",
        "Hermes Teal with bigger fonts and roomier spacing",
    ),
    (
        "nous-blue",
        "Nous Blue",
        "Light mode — vivid Nous-blue accents on cream canvas",
    ),
    ("midnight", "Midnight", "Deep blue-violet with cool accents"),
    ("ember", "Ember", "Warm crimson and bronze — forge vibes"),
    ("mono", "Mono", "Clean grayscale — minimal and focused"),
    (
        "cyberpunk",
        "Cyberpunk",
        "Neon green on black — matrix terminal",
    ),
    (
        "rose",
        "Rosé",
        "Soft pink and warm ivory — easy on the eyes",
    ),
];

const FONT_DEFAULT_ID: &str = "theme";
const FONT_CHOICES: [&str; 14] = [
    "system-sans",
    "system-serif",
    "system-mono",
    "inter",
    "ibm-plex-sans",
    "work-sans",
    "atkinson-hyperlegible",
    "dm-sans",
    "spectral",
    "fraunces",
    "source-serif",
    "jetbrains-mono",
    "ibm-plex-mono",
    "space-mono",
];

const THEME_OVERRIDE_KEYS: [&str; 19] = [
    "card",
    "cardForeground",
    "popover",
    "popoverForeground",
    "primary",
    "primaryForeground",
    "secondary",
    "secondaryForeground",
    "muted",
    "mutedForeground",
    "accent",
    "accentForeground",
    "destructive",
    "destructiveForeground",
    "success",
    "warning",
    "border",
    "input",
    "ring",
];

const THEME_NAMED_ASSET_KEYS: [&str; 6] = ["bg", "hero", "logo", "crest", "sidebar", "header"];
const THEME_COMPONENT_BUCKETS: [&str; 9] = [
    "card", "header", "footer", "sidebar", "tab", "progress", "badge", "backdrop", "page",
];
const THEME_LAYOUT_VARIANTS: [&str; 3] = ["standard", "cockpit", "tiled"];

fn dict_field<'a>(data: &'a Value, key: &str) -> Option<&'a Map<String, Value>> {
    data.get(key).and_then(Value::as_object)
}

fn nonempty_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
}

fn css_ident(key: &str) -> bool {
    !key.is_empty()
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

fn parse_theme_layer(
    value: Option<&Value>,
    default_hex: &str,
    default_alpha: f64,
) -> Option<Value> {
    let Some(value) = value else {
        return Some(json!({"hex": default_hex, "alpha": default_alpha}));
    };
    match value {
        Value::Null => Some(json!({"hex": default_hex, "alpha": default_alpha})),
        Value::String(hex) => Some(json!({"hex": hex, "alpha": default_alpha})),
        Value::Object(map) => {
            let hex = match map.get("hex") {
                None => default_hex.to_owned(),
                Some(Value::String(text)) => text.clone(),
                Some(_) => return None,
            };
            let alpha = map
                .get("alpha")
                .and_then(|raw| match raw {
                    Value::Number(number) => number.as_f64(),
                    Value::String(text) => text.trim().parse::<f64>().ok(),
                    _ => None,
                })
                .unwrap_or(default_alpha)
                .clamp(0.0, 1.0);
            Some(json!({"hex": hex, "alpha": alpha}))
        }
        _ => None,
    }
}

/// Normalize a user theme YAML mapping into the wire format the dashboard expects; `None` when
/// unusable (no non-empty `name`). Mirrors upstream `_normalise_theme_definition`.
pub(super) fn normalize_theme_definition(data: &Value) -> Option<Value> {
    let object = data.as_object()?;
    let name = nonempty_str(object.get("name"))?.to_owned();
    let palette_src = dict_field(data, "palette");
    let colors_src = dict_field(data, "colors");
    let layer = |key: &str, default_hex: &str, default_alpha: f64| -> Value {
        let value = palette_src
            .and_then(|map| map.get(key))
            .or_else(|| colors_src.and_then(|map| map.get(key)));
        parse_theme_layer(value, default_hex, default_alpha)
            .unwrap_or_else(|| json!({"hex": default_hex, "alpha": default_alpha}))
    };
    let noise_opacity = palette_src
        .and_then(|map| map.get("noiseOpacity"))
        .or_else(|| object.get("noiseOpacity"))
        .and_then(|raw| match raw {
            Value::Number(number) => number.as_f64(),
            Value::String(text) => text.trim().parse::<f64>().ok(),
            _ => None,
        })
        .unwrap_or(1.0);
    let warm_glow = palette_src
        .and_then(|map| map.get("warmGlow"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .or_else(|| {
            object
                .get("warmGlow")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        })
        .unwrap_or("rgba(255, 189, 56, 0.35)");
    let palette = json!({
        "background": layer("background", "#041c1c", 1.0),
        "midground": layer("midground", "#ffe6cb", 1.0),
        "foreground": layer("foreground", "#ffffff", 0.0),
        "warmGlow": warm_glow,
        "noiseOpacity": noise_opacity,
    });

    let mut typography = Map::new();
    typography.insert(
        "fontSans".to_owned(),
        json!("\"Mona Sans\", system-ui, -apple-system, \"Segoe UI\", Roboto, \"Helvetica Neue\", Arial, sans-serif"),
    );
    typography.insert(
        "fontMono".to_owned(),
        json!("ui-monospace, \"SF Mono\", \"Cascadia Mono\", Menlo, Consolas, monospace"),
    );
    typography.insert("baseSize".to_owned(), json!("15px"));
    typography.insert("lineHeight".to_owned(), json!("1.55"));
    typography.insert("letterSpacing".to_owned(), json!("0"));
    if let Some(source) = dict_field(data, "typography") {
        for key in [
            "fontSans",
            "fontMono",
            "fontDisplay",
            "fontUrl",
            "baseSize",
            "lineHeight",
            "letterSpacing",
        ] {
            if let Some(value) = nonempty_str(source.get(key)) {
                typography.insert(key.to_owned(), json!(value));
            }
        }
    }

    let mut layout = Map::new();
    layout.insert("radius".to_owned(), json!("0.5rem"));
    layout.insert("density".to_owned(), json!("comfortable"));
    if let Some(source) = dict_field(data, "layout") {
        if let Some(value) = nonempty_str(source.get("radius")) {
            layout.insert("radius".to_owned(), json!(value));
        }
        if let Some(density) = source.get("density").and_then(Value::as_str)
            && matches!(density, "compact" | "comfortable" | "spacious")
        {
            layout.insert("density".to_owned(), json!(density));
        }
    }

    let mut color_overrides = Map::new();
    if let Some(source) = dict_field(data, "colorOverrides") {
        for (key, value) in source {
            if THEME_OVERRIDE_KEYS.contains(&key.as_str())
                && let Some(text) = nonempty_str(Some(value))
            {
                color_overrides.insert(key.clone(), json!(text));
            }
        }
    }

    let mut assets = Map::new();
    if let Some(source) = dict_field(data, "assets") {
        for key in THEME_NAMED_ASSET_KEYS {
            if let Some(value) = nonempty_str(source.get(key)) {
                assets.insert(key.to_owned(), json!(value));
            }
        }
        if let Some(custom) = dict_field(data, "assets").and_then(|map| map.get("custom"))
            && let Some(custom) = custom.as_object()
        {
            let mut clean = Map::new();
            for (key, value) in custom {
                if css_ident(key)
                    && let Some(text) = nonempty_str(Some(value))
                {
                    clean.insert(key.clone(), json!(text));
                }
            }
            if !clean.is_empty() {
                assets.insert("custom".to_owned(), Value::Object(clean));
            }
        }
    }

    let custom_css = nonempty_str(object.get("customCSS"))
        .map(|text| text.chars().take(THEME_CUSTOM_CSS_MAX).collect::<String>());

    let mut component_styles = Map::new();
    if let Some(buckets) = dict_field(data, "componentStyles") {
        for (bucket, props) in buckets {
            if !THEME_COMPONENT_BUCKETS.contains(&bucket.as_str()) {
                continue;
            }
            let Some(props) = props.as_object() else {
                continue;
            };
            let mut clean = Map::new();
            for (prop, value) in props {
                if !css_ident(prop) {
                    continue;
                }
                let rendered = match value {
                    Value::String(text) => text.clone(),
                    Value::Number(number) => number.to_string(),
                    Value::Bool(flag) => flag.to_string(),
                    _ => continue,
                };
                if !rendered.trim().is_empty() {
                    clean.insert(prop.clone(), json!(rendered));
                }
            }
            if !clean.is_empty() {
                component_styles.insert(bucket.clone(), Value::Object(clean));
            }
        }
    }

    let layout_variant = object
        .get("layoutVariant")
        .and_then(Value::as_str)
        .filter(|variant| THEME_LAYOUT_VARIANTS.contains(variant))
        .unwrap_or("standard");

    let mut result = Map::new();
    result.insert("name".to_owned(), json!(name));
    result.insert(
        "label".to_owned(),
        json!(nonempty_str(object.get("label")).unwrap_or(&name)),
    );
    result.insert(
        "description".to_owned(),
        json!(
            object
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
    );
    result.insert("palette".to_owned(), palette);
    result.insert("typography".to_owned(), Value::Object(typography));
    result.insert("layout".to_owned(), Value::Object(layout));
    result.insert("layoutVariant".to_owned(), json!(layout_variant));
    if !color_overrides.is_empty() {
        result.insert("colorOverrides".to_owned(), Value::Object(color_overrides));
    }
    if !assets.is_empty() {
        result.insert("assets".to_owned(), Value::Object(assets));
    }
    if let Some(css) = custom_css {
        result.insert("customCSS".to_owned(), json!(css));
    }
    if !component_styles.is_empty() {
        result.insert(
            "componentStyles".to_owned(),
            Value::Object(component_styles),
        );
    }
    Some(Value::Object(result))
}

fn theme_dirs(profile_root: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![profile_root.join("dashboard-themes")];
    let state_root = scope::state_root(profile_root);
    if state_root != profile_root {
        dirs.push(state_root.join("dashboard-themes"));
    }
    dirs
}

/// Discover normalized user themes from the profile and host state roots (first name wins).
pub(super) fn discover_user_themes(profile_root: &Path) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut themes = Vec::new();
    for dir in theme_dirs(profile_root) {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("yaml"))
            })
            .collect();
        files.sort();
        for path in files.into_iter().take(MAX_THEME_FILES) {
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !metadata.file_type().is_file() || metadata.len() > MAX_THEME_FILE_BYTES {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let text = text.trim_start_matches('\u{feff}');
            let Ok(parsed) = document::parse_document(text) else {
                continue;
            };
            let Some(normalized) = normalize_theme_definition(&parsed) else {
                continue;
            };
            let Some(name) = normalized.get("name").and_then(Value::as_str) else {
                continue;
            };
            if seen.insert(name.to_owned()) {
                themes.push(normalized);
            }
        }
    }
    themes
}

fn active_setting(root: &Path, key: &str, default: &str) -> String {
    let raw = read_config(root).unwrap_or_default();
    let config = document::merged_config(&raw).unwrap_or_else(|_| json!({}));
    document::get_path(&config, &format!("dashboard.{key}"))
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| default.to_owned())
}

/// Critical-CSS `<style>` bootstrap for the active *user* theme (upstream
/// `_render_active_theme_bootstrap_css`): built-in themes answer `""` because the bundle owns
/// them, while a user YAML theme gets first-paint palette/typography variables injected into the
/// embedded index page's `<head>`.
pub(super) fn active_theme_bootstrap_css(profile_root: &Path) -> String {
    let active = active_setting(profile_root, "theme", "default");
    if active.is_empty() || BUILTIN_THEMES.iter().any(|(name, _, _)| *name == active) {
        return String::new();
    }
    let Some(theme) = discover_user_themes(profile_root)
        .into_iter()
        .find(|theme| theme.get("name").and_then(Value::as_str) == Some(active.as_str()))
    else {
        return String::new();
    };
    let palette = theme.get("palette");
    let layer_hex = |key: &str, default: &str| -> String {
        palette
            .and_then(|palette| palette.get(key))
            .and_then(|layer| layer.get("hex"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or(default)
            .to_owned()
    };
    let typography = theme.get("typography");
    let typo_value = |key: &str, default: &str| -> String {
        typography
            .and_then(|typo| typo.get(key))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or(default)
            .to_owned()
    };
    let escape = |value: &str| value.replace("</", "<\\/");
    format!(
        "<style id=\"hermes-theme-bootstrap\">:root{{--background-base:{background};--midground-base:{midground};--theme-font-sans:{font_sans};--theme-base-size:{base_size};}}html,body{{background-color:var(--background-base);color:var(--midground-base);font-family:var(--theme-font-sans);font-size:var(--theme-base-size);}}</style>",
        background = escape(&layer_hex("background", "#0a0a0a")),
        midground = escape(&layer_hex("midground", "#e5e5e5")),
        font_sans = escape(&typo_value(
            "fontSans",
            "\"Mona Sans\", system-ui, -apple-system, \"Segoe UI\", Roboto, \"Helvetica Neue\", Arial, sans-serif"
        )),
        base_size = escape(&typo_value("baseSize", "15px")),
    )
}

/// `GET /api/dashboard/themes`.
pub(super) async fn themes(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let raw = read_config(&root).map_err(|error| format!("{error:#}"))?;
        let config = document::merged_config(&raw).unwrap_or_else(|_| json!({}));
        let active = document::get_path(&config, "dashboard.theme")
            .ok()
            .flatten()
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("default")
            .to_owned();
        let mut seen: HashSet<String> = BUILTIN_THEMES
            .iter()
            .map(|(name, _, _)| (*name).to_owned())
            .collect();
        let mut rows: Vec<Value> = BUILTIN_THEMES
            .iter()
            .map(|(name, label, description)| {
                json!({"name": name, "label": label, "description": description})
            })
            .collect();
        for definition in discover_user_themes(&root) {
            let Some(name) = definition
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                continue;
            };
            if !seen.insert(name.clone()) {
                continue;
            }
            rows.push(json!({
                "name": name,
                "label": definition.get("label").and_then(Value::as_str).unwrap_or(&name),
                "description": definition.get("description").and_then(Value::as_str).unwrap_or(""),
                "definition": definition,
            }));
        }
        Ok(json!({"themes": rows, "active": active}))
    })
    .await;
    match result {
        Ok(Ok(payload)) => Json(payload).into_response(),
        Ok(Err(detail)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list dashboard themes",
        ),
    }
}

fn write_dashboard_key(root: &Path, key: &str, value: &str) -> Result<(), (StatusCode, String)> {
    let _guard = state_write_lock();
    let raw = read_config(root).map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to read config: {error:#}"),
        )
    })?;
    let updated = document::set_text(
        &raw,
        &format!("dashboard.{key}"),
        &Value::String(value.to_owned()),
        false,
    )
    .map_err(|error| {
        (
            StatusCode::BAD_REQUEST,
            format!("Failed to update dashboard.{key}: {error:#}"),
        )
    })?;
    hermes_tools::profile_store::write_config(root, &updated).map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to save config: {error:#}"),
        )
    })
}

/// `PUT /api/dashboard/theme`.
pub(super) async fn set_theme(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(name) = payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include a non-empty 'name' field",
        );
    };
    if name.chars().count() > MAX_THEME_NAME_CHARS || name.chars().any(char::is_control) {
        return json_error(StatusCode::BAD_REQUEST, "Invalid theme name");
    }
    let name = name.to_owned();
    let root = scope.root;
    let name_for_write = name.clone();
    let result =
        tokio::task::spawn_blocking(move || write_dashboard_key(&root, "theme", &name_for_write))
            .await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true, "theme": name})).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save dashboard theme",
        ),
    }
}

/// `GET /api/dashboard/font`.
pub(super) async fn font(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || {
        let font = active_setting(&root, "font", FONT_DEFAULT_ID);
        if FONT_CHOICES.contains(&font.as_str()) {
            font
        } else {
            FONT_DEFAULT_ID.to_owned()
        }
    })
    .await;
    match result {
        Ok(font) => Json(json!({"font": font})).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read dashboard font",
        ),
    }
}

/// `PUT /api/dashboard/font`.
pub(super) async fn set_font(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(requested) = payload.get("font").and_then(Value::as_str) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include a string 'font' field",
        );
    };
    let font = if FONT_CHOICES.contains(&requested) {
        requested.to_owned()
    } else {
        FONT_DEFAULT_ID.to_owned()
    };
    let root = scope.root;
    let font_for_write = font.clone();
    let result =
        tokio::task::spawn_blocking(move || write_dashboard_key(&root, "font", &font_for_write))
            .await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true, "font": font})).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save dashboard font",
        ),
    }
}

/// Dashboard router fragment for theme/font reads and writes.
pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, put};
    axum::Router::new()
        .route("/api/dashboard/themes", get(themes))
        .route("/api/dashboard/theme", put(set_theme))
        .route("/api/dashboard/font", get(font).put(set_font))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_loose_and_full_theme_definitions() {
        let loose = normalize_theme_definition(&json!({
            "name": "loose",
            "colors": {"background": "#000000", "midground": "#ffffff"},
        }))
        .unwrap();
        assert_eq!(loose["palette"]["background"]["hex"], json!("#000000"));
        assert_eq!(loose["palette"]["foreground"]["alpha"], json!(0.0));
        assert!(loose["typography"]["fontSans"].is_string());

        let full = normalize_theme_definition(&json!({
            "name": "full",
            "label": "Full",
            "palette": {"background": {"hex": "#0a1628", "alpha": 2}},
            "layout": {"density": "spacious", "radius": "1rem"},
            "layoutVariant": "cockpit",
            "colorOverrides": {"primary": "#fff", "bogus": "#000"},
            "assets": {"logo": "logo.svg", "custom": {"grain": "grain.png", "bad key": "x"}},
            "componentStyles": {"card": {"padding": "4px", "bad key": "x"}, "nope": {}},
            "customCSS": "a".repeat(THEME_CUSTOM_CSS_MAX + 10),
            "unknown": true,
        }))
        .unwrap();
        assert_eq!(full["palette"]["background"]["alpha"], json!(1.0));
        assert_eq!(full["layout"]["density"], json!("spacious"));
        assert_eq!(full["layoutVariant"], json!("cockpit"));
        assert_eq!(full["colorOverrides"], json!({"primary": "#fff"}));
        assert_eq!(full["assets"]["custom"], json!({"grain": "grain.png"}));
        assert_eq!(full["componentStyles"], json!({"card": {"padding": "4px"}}));
        assert_eq!(
            full["customCSS"].as_str().unwrap().chars().count(),
            THEME_CUSTOM_CSS_MAX
        );
        assert!(normalize_theme_definition(&json!({"name": ""})).is_none());
    }

    #[test]
    fn discovers_profile_themes_and_skips_malformed_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles/tester");
        let themes_dir = root.join("dashboard-themes");
        fs::create_dir_all(&themes_dir).unwrap();
        fs::write(
            themes_dir.join("ocean.yaml"),
            "name: ocean\nlabel: Ocean\npalette:\n  background:\n    hex: \"#0a1628\"\n",
        )
        .unwrap();
        fs::write(themes_dir.join("broken.yaml"), "name: [unterminated\n").unwrap();
        let rows = discover_user_themes(&root);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], json!("ocean"));
        assert_eq!(rows[0]["palette"]["background"]["hex"], json!("#0a1628"));
    }
}
