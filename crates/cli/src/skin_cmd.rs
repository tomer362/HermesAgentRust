//! `hermes skin` — list, switch and tweak display skins.
//!
//! Ports the config/file slice of upstream `hermes_cli/skin_cmd.py`: built-in names, user
//! `skins/*.yaml`, `display.skin` switching and single-color tweaks that fork a `-custom` skin.
//! Rendering, full built-in palette forking, the live gateway watcher and CSS branding remain
//! gaps.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, ensure};
use hermes_config::document as doc;
use hermes_config::profiles::read_config;
use regex::Regex;
use serde_json::{Value, json};

const BUILTIN_SKINS: [(&str, &str); 9] = [
    ("default", "Classic Hermes \u{2014} gold and kawaii"),
    ("ares", "War-god theme \u{2014} crimson and bronze"),
    ("mono", "Monochrome \u{2014} clean grayscale"),
    ("slate", "Cool blue \u{2014} developer-focused"),
    (
        "daylight",
        "Light theme for bright terminals with dark text and cool blue accents",
    ),
    (
        "warm-lightmode",
        "Warm light mode \u{2014} dark brown/gold text for light terminal backgrounds",
    ),
    ("poseidon", "Ocean-god theme \u{2014} deep blue and seafoam"),
    (
        "sisyphus",
        "Sisyphean theme \u{2014} austere grayscale with persistence",
    ),
    (
        "charizard",
        "Volcanic theme \u{2014} burnt orange and ember",
    ),
];

fn hex_pattern() -> &'static Regex {
    static HEX: OnceLock<Regex> = OnceLock::new();
    HEX.get_or_init(|| Regex::new(r"^#[0-9a-fA-F]{6}$").expect("hex color pattern is valid"))
}

fn skins_dir(root: &Path) -> PathBuf {
    root.join("skins")
}

fn active_skin(root: &Path) -> String {
    read_config(root)
        .ok()
        .and_then(|source| doc::parse_document(&source).ok())
        .and_then(|config| {
            doc::get_path(&config, "display.skin")
                .ok()
                .flatten()
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "default".to_owned())
}

struct Skin {
    name: String,
    description: String,
    source: &'static str,
}

/// User skins: `skins/*.yaml` with a mapping carrying `name` (upstream `_load_skin_from_yaml`).
fn user_skins(root: &Path) -> Vec<Skin> {
    let dir = skins_dir(root);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut skins = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension == "yaml" || extension == "yml")
        })
        .filter_map(|path| {
            let text = fs::read_to_string(&path).ok()?;
            let data = doc::parse_document(text.trim_start_matches('\u{feff}')).ok()?;
            let name = data
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())?;
            Some(Skin {
                name: name.to_owned(),
                description: data
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                source: "user",
            })
        })
        .collect::<Vec<_>>();
    skins.sort_by(|left, right| left.name.cmp(&right.name));
    skins
}

/// Complete built-in palette for each shipped skin (upstream `skin_engine._BUILTIN_SKINS`), so a
/// forked `-custom` skin keeps every color instead of collapsing to one token.
fn builtin_colors(name: &str) -> Option<Value> {
    let colors = match name {
        "default" => json!({
            "banner_border": "#CD7F32", "banner_title": "#FFD700", "banner_accent": "#FFBF00",
            "banner_dim": "#B8860B", "banner_text": "#FFF8DC", "ui_accent": "#FFBF00",
            "ui_label": "#DAA520", "ui_ok": "#4caf50", "ui_error": "#ef5350", "ui_warn": "#ffa726",
            "prompt": "#FFF8DC", "input_rule": "#CD7F32", "response_border": "#FFD700",
            "status_bar_bg": "#1a1a2e", "status_bar_text": "#C0C0C0",
            "status_bar_strong": "#FFD700", "status_bar_dim": "#8A7A4A",
            "status_bar_good": "#8FBC8F", "status_bar_warn": "#FFD700", "status_bar_bad": "#FF8C00",
            "status_bar_critical": "#FF6B6B", "session_label": "#DAA520",
            "session_border": "#8B8682", "completion_menu_bg": "#1a1a2e",
            "completion_menu_current_bg": "#333355", "selection_bg": "#3a3a55",
            "shell_dollar": "#4dabf7", "voice_status_bg": "#1a1a2e"
        }),
        "ares" => json!({
            "banner_border": "#A93333", "banner_title": "#C7A96B", "banner_accent": "#DD4A3A",
            "banner_dim": "#905151", "banner_text": "#F1E6CF", "ui_accent": "#DD4A3A",
            "ui_label": "#C7A96B", "ui_ok": "#4caf50", "ui_error": "#ef5350", "ui_warn": "#ffa726",
            "prompt": "#F1E6CF", "input_rule": "#A93333", "response_border": "#C7A96B",
            "status_bar_bg": "#2A1212", "status_bar_text": "#F1E6CF",
            "status_bar_strong": "#C7A96B", "status_bar_dim": "#756054",
            "status_bar_good": "#7BC96F", "status_bar_warn": "#C7A96B", "status_bar_bad": "#DD4A3A",
            "status_bar_critical": "#EF5350", "session_label": "#C7A96B",
            "session_border": "#6E584B", "completion_menu_bg": "#2A1212",
            "completion_menu_current_bg": "#5C221D", "selection_bg": "#692620",
            "shell_dollar": "#DD4A3A", "voice_status_bg": "#2A1212"
        }),
        "mono" => json!({
            "banner_border": "#5E5E5E", "banner_title": "#e6edf3", "banner_accent": "#aaaaaa",
            "banner_dim": "#606060", "banner_text": "#c9d1d9", "ui_accent": "#aaaaaa",
            "ui_label": "#888888", "ui_ok": "#888888", "ui_error": "#cccccc", "ui_warn": "#999999",
            "prompt": "#c9d1d9", "input_rule": "#606060", "response_border": "#aaaaaa",
            "status_bar_bg": "#1F1F1F", "status_bar_text": "#C9D1D9",
            "status_bar_strong": "#E6EDF3", "status_bar_dim": "#777777",
            "status_bar_good": "#B5B5B5", "status_bar_warn": "#AAAAAA", "status_bar_bad": "#D0D0D0",
            "status_bar_critical": "#F0F0F0", "session_label": "#888888",
            "session_border": "#5E5E5E", "completion_menu_bg": "#1F1F1F",
            "completion_menu_current_bg": "#464646", "selection_bg": "#505050",
            "shell_dollar": "#aaaaaa", "voice_status_bg": "#1F1F1F"
        }),
        "slate" => json!({
            "banner_border": "#4169e1", "banner_title": "#7eb8f6", "banner_accent": "#8EA8FF",
            "banner_dim": "#545E6B", "banner_text": "#c9d1d9", "ui_accent": "#7eb8f6",
            "ui_label": "#8EA8FF", "ui_ok": "#63D0A6", "ui_error": "#F7A072", "ui_warn": "#e6a855",
            "prompt": "#c9d1d9", "input_rule": "#4169e1", "response_border": "#7eb8f6",
            "status_bar_bg": "#151C2F", "status_bar_text": "#C9D1D9",
            "status_bar_strong": "#7EB8F6", "status_bar_dim": "#5D6672",
            "status_bar_good": "#63D0A6", "status_bar_warn": "#E6A855", "status_bar_bad": "#F7A072",
            "status_bar_critical": "#FF7A7A", "session_label": "#7eb8f6",
            "session_border": "#545E6B", "completion_menu_bg": "#151C2F",
            "completion_menu_current_bg": "#324867", "selection_bg": "#3A5375",
            "shell_dollar": "#7eb8f6", "voice_status_bg": "#151C2F"
        }),
        "daylight" => json!({
            "banner_border": "#2563EB", "banner_title": "#0F172A", "banner_accent": "#1D4ED8",
            "banner_dim": "#475569", "banner_text": "#111827", "ui_accent": "#2563EB",
            "ui_label": "#0F766E", "ui_ok": "#15803D", "ui_error": "#B91C1C", "ui_warn": "#B45309",
            "prompt": "#111827", "input_rule": "#6E94BE", "response_border": "#2563EB",
            "status_bar_bg": "#E5EDF8", "status_bar_text": "#111827",
            "status_bar_strong": "#2563EB", "status_bar_dim": "#838890",
            "status_bar_good": "#15803D", "status_bar_warn": "#B45309", "status_bar_bad": "#B45309",
            "status_bar_critical": "#B91C1C", "session_label": "#1D4ED8",
            "session_border": "#64748B", "completion_menu_bg": "#F8FAFC",
            "completion_menu_current_bg": "#DBEAFE", "selection_bg": "#D3E0FB",
            "shell_dollar": "#2563EB", "voice_status_bg": "#E5EDF8"
        }),
        "warm-lightmode" => json!({
            "banner_border": "#8B6914", "banner_title": "#5C3D11", "banner_accent": "#8B4513",
            "banner_dim": "#8B7355", "banner_text": "#2C1810", "ui_accent": "#8B4513",
            "ui_label": "#5C3D11", "ui_ok": "#2E7D32", "ui_error": "#C62828", "ui_warn": "#E65100",
            "prompt": "#2C1810", "input_rule": "#8B6914", "response_border": "#8B6914",
            "status_bar_bg": "#F5F0E8", "status_bar_text": "#2C1810",
            "status_bar_strong": "#8B4513", "status_bar_dim": "#8A8F98",
            "status_bar_good": "#2E7D32", "status_bar_warn": "#E65100", "status_bar_bad": "#DA4D00",
            "status_bar_critical": "#C62828", "session_label": "#5C3D11",
            "session_border": "#A0845C", "completion_menu_bg": "#F5EFE0",
            "completion_menu_current_bg": "#E8DCC8", "selection_bg": "#E8DAD0",
            "shell_dollar": "#8B4513", "voice_status_bg": "#F5F0E8"
        }),
        "poseidon" => json!({
            "banner_border": "#2A6FB9", "banner_title": "#A9DFFF", "banner_accent": "#5DB8F5",
            "banner_dim": "#44638F", "banner_text": "#EAF7FF", "ui_accent": "#5DB8F5",
            "ui_label": "#A9DFFF", "ui_ok": "#4caf50", "ui_error": "#ef5350", "ui_warn": "#ffa726",
            "prompt": "#EAF7FF", "input_rule": "#2A6FB9", "response_border": "#5DB8F5",
            "status_bar_bg": "#0F2440", "status_bar_text": "#EAF7FF",
            "status_bar_strong": "#A9DFFF", "status_bar_dim": "#52708A",
            "status_bar_good": "#6ED7B0", "status_bar_warn": "#5DB8F5", "status_bar_bad": "#3576BC",
            "status_bar_critical": "#D94F4F", "session_label": "#A9DFFF",
            "session_border": "#496884", "completion_menu_bg": "#0F2440",
            "completion_menu_current_bg": "#254D73", "selection_bg": "#2A587F",
            "shell_dollar": "#5DB8F5", "voice_status_bg": "#0F2440"
        }),
        "sisyphus" => json!({
            "banner_border": "#B7B7B7", "banner_title": "#F5F5F5", "banner_accent": "#E7E7E7",
            "banner_dim": "#5C5C5C", "banner_text": "#D3D3D3", "ui_accent": "#E7E7E7",
            "ui_label": "#D3D3D3", "ui_ok": "#919191", "ui_error": "#E7E7E7", "ui_warn": "#B7B7B7",
            "prompt": "#F5F5F5", "input_rule": "#656565", "response_border": "#B7B7B7",
            "status_bar_bg": "#202020", "status_bar_text": "#D3D3D3",
            "status_bar_strong": "#F5F5F5", "status_bar_dim": "#6D6D6D",
            "status_bar_good": "#B7B7B7", "status_bar_warn": "#D3D3D3", "status_bar_bad": "#E7E7E7",
            "status_bar_critical": "#F5F5F5", "session_label": "#919191",
            "session_border": "#656565", "completion_menu_bg": "#202020",
            "completion_menu_current_bg": "#585858", "selection_bg": "#666666",
            "shell_dollar": "#E7E7E7", "voice_status_bg": "#202020"
        }),
        "charizard" => json!({
            "banner_border": "#C75B1D", "banner_title": "#FFD39A", "banner_accent": "#F29C38",
            "banner_dim": "#C58A45", "banner_text": "#FFF0D4", "ui_accent": "#F29C38",
            "ui_label": "#FFD39A", "ui_ok": "#4caf50", "ui_error": "#ef5350", "ui_warn": "#ffa726",
            "prompt": "#FFF0D4", "input_rule": "#C75B1D", "response_border": "#F29C38",
            "status_bar_bg": "#2B160E", "status_bar_text": "#FFF0D4",
            "status_bar_strong": "#FFD39A", "status_bar_dim": "#826144",
            "status_bar_good": "#6BCB77", "status_bar_warn": "#F29C38", "status_bar_bad": "#E2832B",
            "status_bar_critical": "#EF5350", "session_label": "#FFD39A",
            "session_border": "#7B593A", "completion_menu_bg": "#0B0503",
            "completion_menu_current_bg": "#4A1B07", "selection_bg": "#5A260D",
            "shell_dollar": "#F29C38", "voice_status_bg": "#2B160E"
        }),
        _ => return None,
    };
    Some(colors)
}

fn all_skins(root: &Path) -> Vec<Skin> {
    let mut skins = BUILTIN_SKINS
        .iter()
        .map(|(name, description)| Skin {
            name: (*name).to_owned(),
            description: (*description).to_owned(),
            source: "builtin",
        })
        .collect::<Vec<_>>();
    for skin in user_skins(root) {
        if !skins.iter().any(|known| known.name == skin.name) {
            skins.push(skin);
        }
    }
    skins
}

/// Upstream routes through `config set display.skin <name>`: same writer, same `Set` line.
fn write_config(root: &Path, key: &str, value: &Value) -> Result<()> {
    let source = read_config(root)?;
    let updated =
        doc::set_text(&source, key, value, false).with_context(|| format!("write {key}"))?;
    crate::config_cmd::write_config(root, &updated)?;
    println!(
        "\u{2713} Set {key} = {} in {}",
        value.as_str().unwrap_or_default(),
        root.join("config.yaml").display()
    );
    Ok(())
}

/// Follow a symlinked skin file to its real target so a dotfiles-managed link stays a link
/// (upstream `atomic_replace` resolves links before replacing).
fn resolve_skin_write_target(path: &Path) -> std::result::Result<PathBuf, std::io::Error> {
    let mut current = path.to_path_buf();
    for _ in 0..8 {
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let target = fs::read_link(&current)?;
                current = if target.is_absolute() {
                    target
                } else {
                    current
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(target)
                };
            }
            _ => return Ok(current),
        }
    }
    Err(std::io::Error::other("too many skin symlink levels"))
}

fn write_skin(root: &Path, path: &Path, data: &Value) -> Result<()> {
    fs::create_dir_all(skins_dir(root))?;
    let target_path = resolve_skin_write_target(path)?;
    let target_dir = target_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(target_dir)?;
    let text = doc::render_value(data, false);
    let mut temporary = tempfile::NamedTempFile::new_in(target_dir)?;
    std::io::Write::write_all(&mut temporary, format!("{text}\n").as_bytes())?;
    temporary.as_file().sync_all().context("sync skin file")?;
    let existing_mode = fs::metadata(&target_path).ok().map(|metadata| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode() & 0o777
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            0
        }
    });
    #[cfg(unix)]
    if let Some(mode) = existing_mode {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
    }
    temporary
        .persist(&target_path)
        .with_context(|| format!("write {}", target_path.display()))?;
    if let Ok(dir) = fs::File::open(target_dir) {
        let _ = dir.sync_all();
    }
    Ok(())
}

pub fn list(root: &Path) -> Result<()> {
    let active = active_skin(root);
    for skin in all_skins(root) {
        println!(
            "{} {:<16} {:<8} {}",
            if skin.name == active { "*" } else { " " },
            skin.name,
            skin.source,
            skin.description
        );
    }
    Ok(())
}

/// `_use`: persists `display.skin` through the config writer; upstream does not check the name
/// against the installed skins.
pub fn use_skin(root: &Path, name: &str) -> Result<()> {
    write_config(root, "display.skin", &Value::String(name.to_owned()))?;
    println!("\u{2713} active skin \u{2192} {name} (live within ~1s)");
    Ok(())
}

/// A skin name becomes a file stem under `skins/`; refuse separators and parent hops so a
/// hand-written `--skin` cannot escape the profile.
fn validate_skin_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && !name.contains('/')
            && !name.contains('\\')
            && !name.contains("..")
            && name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.')),
        "invalid skin name {name:?}"
    );
    Ok(())
}

pub fn set(root: &Path, key: &str, value: &str, skin: Option<&str>) -> Result<i32> {
    if !hex_pattern().is_match(value) {
        eprintln!("\u{2717} '{value}' is not a #rrggbb hex color");
        return Ok(1);
    }
    let name = match skin {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => active_skin(root),
    };
    // The name becomes a file stem under skins/: refuse anything that could leave it.
    if let Err(error) = validate_skin_name(&name) {
        eprintln!("\u{2717} {error}");
        return Ok(1);
    }
    let path = skins_dir(root).join(format!("{name}.yaml"));
    let (target, mut data) = if path.exists() {
        let text = fs::read_to_string(&path)?;
        // An empty file is an empty skin; a corrupt one must not be overwritten (and lose its
        // palette) by the edit.
        let data = if text.trim().is_empty() {
            json!({})
        } else {
            doc::parse_document(text.trim_start_matches('\u{feff}'))
                .with_context(|| format!("parse {}", path.display()))?
        };
        (name.clone(), data)
    } else {
        (
            format!("{name}-custom"),
            json!({
                "name": format!("{name}-custom"),
                "description": format!("{name} + custom {key}"),
                "colors": builtin_colors(&name).unwrap_or_else(|| json!({})),
                "tool_prefix": if matches!(name.as_str(), "ares" | "sisyphus" | "charizard") { "│" } else { "┊" },
            }),
        )
    };
    if !data.is_object() {
        data = json!({});
    }
    if !data.get("colors").is_some_and(Value::is_object) {
        data["colors"] = json!({});
    }
    data["colors"][key] = Value::String(value.to_owned());
    if data.get("name").is_none() {
        data["name"] = Value::String(target.clone());
    }
    write_skin(root, &skins_dir(root).join(format!("{target}.yaml")), &data)?;
    if target != name {
        write_config(root, "display.skin", &Value::String(target.clone()))?;
    }
    println!(
        "\u{2713} {key} = {value} in {}/skins/{target}.yaml (live within ~1s)",
        root.display()
    );
    Ok(0)
}
