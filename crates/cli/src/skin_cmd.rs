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
            let data = doc::parse_document(&text).ok()?;
            let name = data
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| {
                    path.file_stem()
                        .and_then(|stem| stem.to_str())
                        .unwrap_or("")
                });
            if name.is_empty() {
                return None;
            }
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

fn write_skin(root: &Path, path: &Path, data: &Value) -> Result<()> {
    fs::create_dir_all(skins_dir(root))?;
    let text = doc::render_value(data, false);
    let mut temporary = tempfile::NamedTempFile::new_in(skins_dir(root))?;
    std::io::Write::write_all(&mut temporary, format!("{text}\n").as_bytes())?;
    temporary
        .persist(path)
        .with_context(|| format!("write {}", path.display()))?;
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
                "colors": {},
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
