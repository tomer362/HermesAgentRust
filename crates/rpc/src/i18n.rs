//! Pluggable-language catalog RPCs (`i18n.languages`, `i18n.catalog`).
//!
//! Serves the bundled language picker rows plus profile `<locales>/` overlays and enabled plugin
//! locale packs discovered from `provides_locales` + `locales/*.yaml`. Only the pack/overlay layer
//! is returned by `i18n.catalog`; clients merge it over their bundled English catalog, matching
//! upstream `tui_gateway/methods_i18n.py`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use hermes_config::document::{merged_config, parse_document};
use hermes_tools::plugins::PluginLocaleRegistration;
use hermes_tools::plugins::manifest::{discover_plugins, enabled_selection, is_enabled};
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

const CORE_SURFACE: &str = "core";
const SURFACES: [&str; 3] = ["core", "tui", "desktop"];
const I18N_ERR: i32 = 5400;

const BUNDLED: &[(&str, &str, bool)] = &[
    ("af", "Afrikaans", false),
    ("ar", "العربية", true),
    ("de", "Deutsch", false),
    ("en", "English", false),
    ("es", "Español", false),
    ("fr", "Français", false),
    ("ga", "Gaeilge", false),
    ("hu", "Magyar", false),
    ("it", "Italiano", false),
    ("ja", "日本語", false),
    ("ko", "한국어", false),
    ("pt", "Português", false),
    ("ru", "Русский", false),
    ("tr", "Türkçe", false),
    ("uk", "Українська", false),
    ("zh", "简体中文", false),
    ("zh-hant", "繁體中文", false),
];

#[derive(Clone, Debug, Default)]
struct PackLanguage {
    source: String,
    endonym: Option<String>,
    rtl: bool,
    surfaces: BTreeSet<String>,
}

#[derive(Clone, Debug, Default)]
struct LocaleFile {
    lang: String,
    surface: String,
}

fn normalize_lang(raw: &str) -> String {
    let lowered = raw.trim().to_ascii_lowercase().replace('_', "-");
    match lowered.as_str() {
        "zh-tw" | "zh-hk" | "zh-mo" => "zh-hant".to_owned(),
        "zh-cn" | "zh-sg" => "zh".to_owned(),
        other => other.to_owned(),
    }
}

fn bundled_lookup(lang: &str) -> Option<(&'static str, &'static str, bool)> {
    BUNDLED
        .iter()
        .find(|(id, _, _)| *id == lang)
        .map(|(id, endonym, rtl)| (*id, *endonym, *rtl))
}

fn parse_locale_filename(name: &str) -> Option<LocaleFile> {
    let stem = name
        .strip_suffix(".yaml")
        .or_else(|| name.strip_suffix(".yml"))?;
    if stem.is_empty() || stem == "removed" {
        return None;
    }
    for surface in ["tui", "desktop", "core"] {
        if let Some(lang) = stem.strip_suffix(&format!(".{surface}")) {
            if lang.is_empty() {
                return None;
            }
            return Some(LocaleFile {
                lang: normalize_lang(lang),
                surface: surface.to_owned(),
            });
        }
    }
    Some(LocaleFile {
        lang: normalize_lang(stem),
        surface: CORE_SURFACE.to_owned(),
    })
}

fn locale_files(dir: &Path) -> Vec<LocaleFile> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    files.sort();
    files
        .iter()
        .filter_map(|name| parse_locale_filename(name))
        .collect()
}

fn flatten_into(value: &Value, prefix: &str, out: &mut BTreeMap<String, String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten_into(child, &path, out);
            }
        }
        Value::String(text) if !prefix.is_empty() => {
            out.insert(prefix.to_owned(), text.clone());
        }
        _ => {}
    }
}

fn read_messages(path: &Path) -> BTreeMap<String, String> {
    let Ok(text) = fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let Ok(document) = parse_document(&text) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    flatten_into(&document, "", &mut out);
    out
}

fn locale_messages_for(dir: &Path, lang: &str, surface: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    for name in names {
        let Some(parsed) = parse_locale_filename(&name) else {
            continue;
        };
        if parsed.lang == lang && parsed.surface == surface {
            for (key, value) in read_messages(&dir.join(&name)) {
                out.insert(key, value);
            }
        }
    }
    out
}

fn profile_config(profile_root: &Path) -> Value {
    let raw = hermes_config::profile_config::read_config(profile_root).unwrap_or_default();
    merged_config(&raw).unwrap_or(Value::Null)
}

type PluginLanguages = BTreeMap<String, PackLanguage>;
type PluginMessages = BTreeMap<(String, String), BTreeMap<String, String>>;

fn plugin_packs(profile_root: &Path) -> (PluginLanguages, PluginMessages) {
    let mut languages: PluginLanguages = BTreeMap::new();
    let mut messages: PluginMessages = BTreeMap::new();
    let config = profile_config(profile_root);
    let (enabled, disabled) = enabled_selection(&config);
    let (manifests, _) = discover_plugins(profile_root);
    for manifest in manifests {
        if !is_enabled(&manifest, &enabled, &disabled) {
            continue;
        }
        let locales_dir = manifest.dir.join("locales");
        let files = locale_files(&locales_dir);
        let declared = manifest.raw.get("provides_locales");
        let mut declared_ids: BTreeSet<String> = BTreeSet::new();
        let mut surface_map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for file in &files {
            surface_map
                .entry(file.lang.clone())
                .or_default()
                .insert(file.surface.clone());
        }
        if let Some(items) = declared {
            let entries: Vec<(String, Option<String>, bool)> = match items {
                Value::Array(items) => items
                    .iter()
                    .filter_map(|item| match item {
                        Value::String(id) if !id.trim().is_empty() => {
                            Some((normalize_lang(id), None, false))
                        }
                        Value::Object(object) => {
                            let id = object.get("id").and_then(Value::as_str)?.trim();
                            if id.is_empty() {
                                return None;
                            }
                            let endonym = object
                                .get("endonym")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let rtl = object.get("rtl").and_then(Value::as_bool).unwrap_or(false);
                            Some((normalize_lang(id), endonym, rtl))
                        }
                        _ => None,
                    })
                    .collect(),
                Value::String(id) if !id.trim().is_empty() => {
                    vec![(normalize_lang(id), None, false)]
                }
                _ => Vec::new(),
            };
            for (id, endonym, rtl) in entries {
                declared_ids.insert(id.clone());
                let entry = languages.entry(id.clone()).or_insert_with(|| PackLanguage {
                    source: format!("plugin:{}", manifest.name),
                    endonym: None,
                    rtl: false,
                    surfaces: BTreeSet::new(),
                });
                entry.source = format!("plugin:{}", manifest.name);
                if entry.endonym.is_none() {
                    entry.endonym = endonym;
                }
                entry.rtl |= rtl;
            }
        }
        for lang in surface_map.keys().chain(declared_ids.iter()) {
            let entry = languages
                .entry(lang.clone())
                .or_insert_with(|| PackLanguage {
                    source: format!("plugin:{}", manifest.name),
                    endonym: None,
                    rtl: false,
                    surfaces: BTreeSet::new(),
                });
            if entry.source.is_empty() {
                entry.source = format!("plugin:{}", manifest.name);
            }
            if let Some(surfaces) = surface_map.get(lang) {
                entry.surfaces.extend(surfaces.iter().cloned());
            }
            for surface in &entry.surfaces {
                let map = messages.entry((lang.clone(), surface.clone())).or_default();
                for (key, value) in locale_messages_for(&locales_dir, lang, surface) {
                    map.insert(key, value);
                }
            }
        }
    }
    (languages, messages)
}

fn merge_dynamic_packs(dynamic: &[PluginLocaleRegistration]) -> (PluginLanguages, PluginMessages) {
    let mut languages: PluginLanguages = BTreeMap::new();
    let mut messages: PluginMessages = BTreeMap::new();
    for registration in dynamic {
        let lang = normalize_lang(&registration.lang);
        let surface = registration.surface.trim().to_ascii_lowercase();
        if lang.is_empty() || !SURFACES.contains(&surface.as_str()) {
            continue;
        }
        let entries = languages
            .entry(lang.clone())
            .or_insert_with(|| PackLanguage {
                source: registration.source.clone(),
                endonym: None,
                rtl: false,
                surfaces: BTreeSet::new(),
            });
        entries.source = registration.source.clone();
        if entries.endonym.is_none() {
            entries.endonym = registration.endonym.clone();
        }
        entries.rtl |= registration.rtl;
        entries.surfaces.insert(surface.clone());
        let map = messages.entry((lang, surface)).or_default();
        map.extend(registration.messages.clone());
    }
    (languages, messages)
}

fn overlay_languages(
    profile_root: &Path,
) -> (BTreeSet<String>, BTreeMap<String, BTreeSet<String>>) {
    let dir = profile_root.join("locales");
    let mut ids = BTreeSet::new();
    let mut surfaces: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for file in locale_files(&dir) {
        ids.insert(file.lang.clone());
        surfaces.entry(file.lang).or_default().insert(file.surface);
    }
    (ids, surfaces)
}

fn languages(profile_root: &Path, dynamic: &[PluginLocaleRegistration]) -> Result<Value, RpcError> {
    let (overlay_ids, overlay_surfaces) = overlay_languages(profile_root);
    let (mut packs, _) = plugin_packs(profile_root);
    let (dynamic_packs, _) = merge_dynamic_packs(dynamic);
    for (lang, entry) in dynamic_packs {
        let target = packs.entry(lang).or_insert_with(|| PackLanguage {
            source: entry.source.clone(),
            endonym: None,
            rtl: false,
            surfaces: BTreeSet::new(),
        });
        target.source = entry.source;
        if target.endonym.is_none() {
            target.endonym = entry.endonym;
        }
        target.rtl |= entry.rtl;
        target.surfaces.extend(entry.surfaces);
    }
    let mut ids: BTreeSet<String> = BUNDLED.iter().map(|(id, _, _)| (*id).to_owned()).collect();
    ids.extend(overlay_ids);
    ids.extend(packs.keys().cloned());
    let mut ordered: Vec<String> = ids.into_iter().collect();
    ordered
        .sort_by(|left, right| (left != "en", left.as_str()).cmp(&(right != "en", right.as_str())));
    let mut rows = Vec::new();
    for id in ordered {
        let bundled = bundled_lookup(&id);
        let pack = packs.get(&id);
        let has_overlay = overlay_surfaces.contains_key(&id);
        let (endonym, rtl) = if let Some((_, endonym, rtl)) = bundled {
            (endonym.to_owned(), rtl)
        } else if let Some(endonym) = pack.and_then(|pack| pack.endonym.clone()) {
            (endonym, pack.map(|pack| pack.rtl).unwrap_or(false))
        } else {
            (id.clone(), pack.map(|pack| pack.rtl).unwrap_or(false))
        };
        let source = if let Some(pack) = pack {
            pack.source.clone()
        } else if has_overlay && bundled.is_none() {
            "overlay".to_owned()
        } else {
            "bundled".to_owned()
        };
        let mut surfaces: BTreeSet<String> = BTreeSet::new();
        if bundled.is_some() {
            surfaces.insert("core".to_owned());
            surfaces.insert("tui".to_owned());
        }
        if let Some(overlay) = overlay_surfaces.get(&id) {
            surfaces.extend(overlay.iter().cloned());
        }
        if let Some(pack) = pack {
            surfaces.extend(pack.surfaces.iter().cloned());
        }
        let surfaces: Vec<String> = SURFACES
            .iter()
            .filter(|surface| surfaces.contains(**surface))
            .map(|surface| (*surface).to_owned())
            .collect();
        rows.push(json!({
            "id": id,
            "endonym": endonym,
            "rtl": rtl,
            "source": source,
            "surfaces": surfaces,
        }));
    }
    Ok(json!({"languages": rows}))
}

fn catalog(
    profile_root: &Path,
    params: &Map<String, Value>,
    dynamic: &[PluginLocaleRegistration],
) -> Result<Value, RpcError> {
    let surface = params
        .get("surface")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|surface| !surface.is_empty())
        .unwrap_or(CORE_SURFACE)
        .to_owned();
    if !SURFACES.contains(&surface.as_str()) {
        return Err(RpcError::new(
            4002,
            format!("surface must be one of {}", SURFACES.join(", ")),
        ));
    }
    let requested = params
        .get("lang")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let normalized = normalize_lang(requested);
    let (_, mut packs) = plugin_packs(profile_root);
    let (dynamic_packs, dynamic_messages) = merge_dynamic_packs(dynamic);
    for (key, map) in dynamic_messages {
        packs.entry(key).or_default().extend(map);
    }
    let known = BUNDLED.iter().any(|(id, _, _)| *id == normalized)
        || overlay_languages(profile_root).0.contains(&normalized)
        || plugin_packs(profile_root).0.contains_key(&normalized)
        || dynamic_packs.contains_key(&normalized);
    let lang = if requested.trim().is_empty() || !known {
        "en".to_owned()
    } else {
        normalized
    };
    let mut merged: BTreeMap<String, String> = BTreeMap::new();
    if known {
        if let Some(messages) = packs.get(&(lang.clone(), surface.clone())) {
            merged.extend(messages.clone());
        }
        let overlay = locale_messages_for(&profile_root.join("locales"), &lang, &surface);
        merged.extend(overlay);
    }
    let messages: Map<String, Value> = merged
        .into_iter()
        .map(|(key, value)| (key, Value::String(value)))
        .collect();
    Ok(json!({
        "lang": lang,
        "surface": surface,
        "messages": Value::Object(messages),
    }))
}

pub(crate) async fn handle(
    profile_root: &Path,
    method: &str,
    params: &Map<String, Value>,
    runner: &dyn crate::backend::TurnRunner,
) -> Result<Value, RpcError> {
    match method {
        "i18n.languages" => {
            let dynamic = runner.plugin_locale_registrations().await;
            languages(profile_root, &dynamic)
                .map_err(|error| RpcError::new(I18N_ERR, error.message))
        }
        "i18n.catalog" => {
            let dynamic = runner.plugin_locale_registrations().await;
            catalog(profile_root, params, &dynamic)
        }
        _ => Err(RpcError::new(
            crate::protocol::METHOD_NOT_FOUND,
            crate::protocol::unknown_method_message(method),
        )),
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn registration(lang: &str, surface: &str, key: &str, value: &str) -> PluginLocaleRegistration {
        let mut messages = BTreeMap::new();
        messages.insert(key.to_owned(), value.to_owned());
        PluginLocaleRegistration {
            plugin_key: "demo".to_owned(),
            lang: lang.to_owned(),
            surface: surface.to_owned(),
            messages,
            source: "plugin:demo".to_owned(),
            endonym: Some("Polski".to_owned()),
            rtl: false,
        }
    }

    #[test]
    fn dynamic_pack_merges_into_languages_and_catalog() {
        let profile = tempfile::tempdir().unwrap();
        let dynamic = vec![registration("pl", "core", "greeting", "Cześć")];
        let languages = languages(profile.path(), &dynamic).unwrap();
        let rows = languages["languages"].as_array().unwrap();
        let row = rows
            .iter()
            .find(|row| row["id"] == "pl")
            .expect("dynamic language row");
        assert_eq!(row["source"], "plugin:demo");
        assert_eq!(row["endonym"], "Polski");
        assert_eq!(row["surfaces"], json!(["core"]));

        let params = Map::from_iter([("lang".to_owned(), json!("pl"))]);
        let catalog = catalog(profile.path(), &params, &dynamic).unwrap();
        assert_eq!(catalog["lang"], "pl");
        assert_eq!(catalog["messages"]["greeting"], "Cześć");
    }
}
