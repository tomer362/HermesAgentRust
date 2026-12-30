//! Pet RPC surface: `pet.info`, `pet.info.meta`, `pet.cells`, `pet.gallery`, `pet.select`,
//! `pet.remove`, `pet.export`, `pet.rename`, `pet.thumb`, `pet.disable`, `pet.scale`, `pet.cancel`,
//! `pet.generate.status`, `pet.generate` and `pet.hatch`.
//!
//! Local state lives under `<profile>/pets/<slug>/` (`pet.json` + spritesheet) with display config
//! in `display.pet.*`; drafts stage under `<profile>/cache/pet-gen/<token>/`. Rendering is a
//! bounded pure-Rust half-block/kitty port (PNG/BMP sheets decode through `hermes_tools::image_codec`).
//! Petdex manifest/install/thumb fetch and generation/hatching sit behind the injectable
//! [`PetBackend`] seam, whose default fails closed without network or image-provider access.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hermes_tools::image_codec::{self, RgbaImage};
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

const E_MISSING: i32 = 4004;
const E_PET: i32 = 5031;
const FRAME_W: u32 = 192;
const FRAME_H: u32 = 208;
const FRAMES_PER_STATE: usize = 6;
const LOOP_MS: f64 = 1100.0;
const DEFAULT_SCALE: f64 = 0.33;
const MIN_SCALE: f64 = 0.1;
const MAX_SCALE: f64 = 3.0;
const BASE_UNICODE_COLS: f64 = 24.0;
const UNICODE_MIN_COLS: u32 = 16;
const THUMB_FRAME_W: u32 = 192;
const THUMB_FRAME_H: u32 = 208;
const THUMB_W: u32 = 96;
const PET_REFERENCE_MAX_BYTES_DEFAULT: usize = 16 * 1024 * 1024;
const ROWCOL_DIACRITICS: [u32; 40] = [
    0x0305, 0x030D, 0x030E, 0x0310, 0x0312, 0x033D, 0x033E, 0x033F, 0x0346, 0x034A, 0x034B, 0x034C,
    0x0350, 0x0351, 0x0352, 0x0357, 0x035B, 0x0363, 0x0364, 0x0365, 0x0366, 0x0367, 0x0368, 0x0369,
    0x036A, 0x036B, 0x036C, 0x036D, 0x036E, 0x036F, 0x0483, 0x0484, 0x0485, 0x0486, 0x0487, 0x0592,
    0x0593, 0x0594, 0x0595, 0x0597,
];
const CODEX_STATE_ROWS: [&str; 9] = [
    "idle",
    "running-right",
    "running-left",
    "waving",
    "jumping",
    "failed",
    "waiting",
    "running",
    "review",
];
const LEGACY_STATE_ROWS: [&str; 8] = [
    "idle", "wave", "run", "failed", "review", "jump", "extra1", "extra2",
];
const PET_STATES: [&str; 7] = ["idle", "wave", "run", "failed", "review", "jump", "waiting"];

#[derive(Clone, Debug)]
pub struct PetDraft {
    pub index: i64,
    pub data_uri: String,
}

#[derive(Clone, Debug)]
pub struct PetGenerateRequest {
    pub token: String,
    pub prompt: String,
    pub count: i64,
    pub style: String,
    pub provider: Option<String>,
    pub reference_images: Vec<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct PetHatchRequest {
    pub token: String,
    pub cancel_token: String,
    pub base_image: PathBuf,
    pub slug: String,
    pub display_name: String,
    pub description: String,
    pub concept: String,
    pub style: String,
    pub provider: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PetHatchOutcome {
    pub slug: String,
    pub display_name: String,
    pub spritesheet: Vec<u8>,
    pub warnings: Vec<Value>,
    pub progress: Vec<Value>,
}

#[async_trait]
pub trait PetBackend: Send + Sync {
    /// Remote petdex manifest rows (`slug`, `displayName`, `spritesheetUrl`). The default fails
    /// closed, which `pet.gallery` renders as installed-only.
    fn manifest(&self, _profile_root: &Path, _local_only: bool) -> Result<Vec<Value>, String> {
        Err("petdex manifest is unavailable on this backend".to_owned())
    }

    /// Download/install one petdex pet into `<profile>/pets/<slug>/`. The default fails closed.
    fn install(&self, _profile_root: &Path, _slug: &str) -> Result<(), String> {
        Err("pet install requires a configured petdex backend".to_owned())
    }

    /// Fetch one petdex-hosted spritesheet source for `pet.thumb` (the module enforces the host
    /// allowlist before calling this seam).
    fn thumbnail_source(&self, _profile_root: &Path, _url: &str) -> Result<Vec<u8>, String> {
        Err("remote pet thumbnail fetch is unavailable on this backend".to_owned())
    }

    /// `(available, providers)` for `pet.generate.status`.
    fn generation_status(&self, _profile_root: &Path) -> (bool, Vec<Value>) {
        (false, Vec::new())
    }

    async fn generate_drafts(
        &self,
        _profile_root: &Path,
        _request: &PetGenerateRequest,
    ) -> Result<Vec<PetDraft>, String> {
        Err(
            "Pet generation needs an image backend that supports reference images. \
             Configure an image provider in this backend first."
                .to_owned(),
        )
    }

    async fn hatch(
        &self,
        _profile_root: &Path,
        _request: &PetHatchRequest,
    ) -> Result<PetHatchOutcome, String> {
        Err(
            "Pet generation needs an image backend that supports reference images. \
             Configure an image provider in this backend first."
                .to_owned(),
        )
    }
}

pub struct UnavailablePetBackend;

impl PetBackend for UnavailablePetBackend {}

#[derive(Default)]
pub struct PetRuntimeState {
    pub(crate) cancelled: HashSet<String>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => {
            !text.trim().is_empty()
                && !matches!(
                    text.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "no" | "off"
                )
        }
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn param_string(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

fn param_string_or(params: &Map<String, Value>, key: &str, default: &str) -> String {
    let value = param_string(params, key);
    if value.is_empty() {
        default.to_owned()
    } else {
        value
    }
}

fn param_int(params: &Map<String, Value>, key: &str, default: i64) -> i64 {
    match params.get(key) {
        Some(Value::Bool(flag)) => i64::from(*flag),
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value.trunc() as i64))
            .unwrap_or(default),
        Some(Value::String(text)) => text
            .trim()
            .parse::<i64>()
            .or_else(|_| text.trim().parse::<f64>().map(|value| value.trunc() as i64))
            .unwrap_or(default),
        _ => default,
    }
}

// ── pet store ───────────────────────────────────────────────────────────────

#[derive(Clone)]
struct Pet {
    slug: String,
    display_name: String,
    spritesheet: PathBuf,
    created_by: String,
}

impl Pet {
    fn exists(&self) -> bool {
        self.spritesheet.is_file()
    }

    fn generated(&self) -> bool {
        self.created_by == "generator"
    }
}

fn pets_dir(root: &Path) -> PathBuf {
    root.join("pets")
}

fn ensure_dir(path: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(path)?;
    Ok(path.to_path_buf())
}

fn thumb_path(root: &Path, slug: &str) -> PathBuf {
    pets_dir(root).join(".thumbs").join(format!("{slug}.png"))
}

fn safe_slug(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return String::new();
    }
    let segment = Path::new(trimmed)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if matches!(segment, "" | "." | "..") {
        String::new()
    } else {
        segment.to_owned()
    }
}

fn read_pet_json(directory: &Path) -> Option<Map<String, Value>> {
    let path = directory.join("pet.json");
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
        .ok()?
        .as_object()
        .cloned()
}

fn resolve_spritesheet(directory: &Path, meta: &Map<String, Value>) -> PathBuf {
    let declared = meta
        .get("spritesheetPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let mut names: Vec<&str> = Vec::new();
    if let Some(declared) = declared {
        names.push(declared);
    }
    names.extend([
        "spritesheet.webp",
        "spritesheet.png",
        "sprite.webp",
        "sprite.png",
    ]);
    names
        .into_iter()
        .map(|name| directory.join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| directory.join("spritesheet.webp"))
}

fn load_pet(root: &Path, slug: &str) -> Option<Pet> {
    let slug = safe_slug(slug);
    if slug.is_empty() {
        return None;
    }
    let directory = pets_dir(root).join(&slug);
    if !directory.is_dir() {
        return None;
    }
    let meta = read_pet_json(&directory).unwrap_or_default();
    let field = |key: &str| {
        meta.get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|value| !value.is_empty())
    };
    let display_name = field("displayName").unwrap_or_else(|| slug.clone());
    let created_by = field("createdBy").unwrap_or_default();
    let spritesheet = resolve_spritesheet(&directory, &meta);
    Some(Pet {
        slug,
        display_name,
        spritesheet,
        created_by,
    })
}

fn usable_pet(root: &Path, slug: &str) -> Option<Pet> {
    load_pet(root, slug).filter(Pet::exists)
}

fn installed_pets(root: &Path) -> Vec<Pet> {
    let dir = pets_dir(root);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|slug| usable_pet(root, &slug))
        .collect()
}

fn resolve_active_pet(root: &Path, configured: &str) -> Option<Pet> {
    let configured = configured.trim();
    if !configured.is_empty()
        && let Some(pet) = usable_pet(root, configured)
    {
        return Some(pet);
    }
    installed_pets(root).into_iter().next()
}

fn slugify(name: &str) -> String {
    let mut out = String::new();
    let mut pending_dash = false;
    for ch in name.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.push(ch);
        } else {
            pending_dash = true;
        }
    }
    if out.is_empty() {
        "pet".to_owned()
    } else {
        out
    }
}

fn unique_slug(root: &Path, name: &str) -> String {
    let base = slugify(name);
    let dir = pets_dir(root);
    let mut index = 1u32;
    loop {
        let candidate = if index == 1 {
            base.clone()
        } else {
            format!("{base}-{index}")
        };
        if !dir.join(&candidate).exists() {
            return candidate;
        }
        index += 1;
    }
}

fn write_pet_json(directory: &Path, meta: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(meta).map_err(io::Error::other)?;
    crate::files::atomic_replace(&directory.join("pet.json"), &bytes)
}

// ── pet config ──────────────────────────────────────────────────────────────

fn pet_display_config(root: &Path) -> Map<String, Value> {
    crate::settings::get_value(root, "display.pet")
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn config_scale(cfg: &Map<String, Value>) -> f64 {
    cfg.get("scale")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value != 0.0)
        .unwrap_or(DEFAULT_SCALE)
}

fn set_pet_values(
    root: &Path,
    write_lock: &Mutex<()>,
    values: &[(&str, Value)],
) -> Result<(), RpcError> {
    let _guard = lock(write_lock);
    for (key, value) in values {
        crate::settings::set_value(root, &format!("display.pet.{key}"), value)
            .map_err(|error| RpcError::new(E_PET, format!("pet config update failed: {error}")))?;
    }
    Ok(())
}

fn active_pet(root: &Path) -> Option<(Pet, f64, Map<String, Value>)> {
    let cfg = pet_display_config(root);
    let enabled = truthy(cfg.get("enabled"));
    if !enabled {
        return None;
    }
    let configured = cfg.get("slug").and_then(Value::as_str).unwrap_or_default();
    let pet = resolve_active_pet(root, configured)?;
    if !pet.exists() {
        return None;
    }
    let scale = config_scale(&cfg);
    Some((pet, scale, cfg))
}

// ── sprite geometry / rendering ─────────────────────────────────────────────

fn state_rows_for_grid(row_count: usize) -> Vec<&'static str> {
    if row_count >= CODEX_STATE_ROWS.len() {
        CODEX_STATE_ROWS.to_vec()
    } else {
        LEGACY_STATE_ROWS.to_vec()
    }
}

fn state_row_index(state: &str, row_count: usize) -> usize {
    let rows = state_rows_for_grid(row_count);
    let alias = match state {
        "wave" => "waving",
        "jump" => "jumping",
        "run" => "running",
        other => other,
    };
    rows.iter()
        .position(|row| *row == state)
        .or_else(|| rows.iter().position(|row| *row == alias))
        .unwrap_or(0)
}

fn read_sheet(path: &Path) -> Option<RgbaImage> {
    let bytes = fs::read(path).ok()?;
    image_codec::decode_image(&bytes)
        .ok()
        .map(|(image, _)| image)
}

fn frame_is_blank(frame: &RgbaImage) -> bool {
    frame.pixels().chunks_exact(4).all(|pixel| pixel[3] <= 8)
}

fn raw_frames(sheet: &RgbaImage, state: &str) -> Vec<RgbaImage> {
    let cols = (sheet.width() / FRAME_W).max(1);
    let rows = (sheet.height() / FRAME_H).max(1);
    let row = state_row_index(state, rows as usize) as u32;
    let top = (row * FRAME_H).min(sheet.height().saturating_sub(FRAME_H));
    let mut frames = Vec::new();
    for index in 0..(cols.min(FRAMES_PER_STATE as u32)) {
        let left = index * FRAME_W;
        let right = (left + FRAME_W).min(sheet.width());
        let bottom = (top + FRAME_H).min(sheet.height());
        let Ok(frame) = sheet.crop(left as i64, top as i64, right as i64, bottom as i64) else {
            break;
        };
        if frame_is_blank(&frame) {
            break;
        }
        frames.push(frame);
    }
    frames
}

fn scaled_frames(sheet: &RgbaImage, state: &str, scale: f64) -> Vec<RgbaImage> {
    let frames = raw_frames(sheet, state);
    let width = ((FRAME_W as f64 * scale) as u32).max(1);
    let height = ((FRAME_H as f64 * scale) as u32).max(1);
    frames
        .into_iter()
        .map(|frame| {
            if frame.width() == width && frame.height() == height {
                frame
            } else {
                frame.resize(width, height).unwrap_or(frame)
            }
        })
        .collect()
}

fn spritesheet_revision(path: &Path) -> String {
    let Ok(metadata) = fs::metadata(path) else {
        return "0:0".to_owned();
    };
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("{modified}:{}", metadata.len())
}

fn frames_by_row(sheet: &RgbaImage) -> Map<String, Value> {
    let mut out = Map::new();
    let cols = (sheet.width() / FRAME_W).max(1);
    let row_count = (sheet.height() / FRAME_H).max(1) as usize;
    let rows = state_rows_for_grid(row_count);
    for (row_index, name) in rows.iter().take(row_count).enumerate() {
        let top = row_index as u32 * FRAME_H;
        let mut count = cols;
        for col in 0..cols {
            let left = col * FRAME_W;
            let right = (left + FRAME_W).min(sheet.width());
            let bottom = (top + FRAME_H).min(sheet.height());
            let blank = sheet
                .crop(left as i64, top as i64, right as i64, bottom as i64)
                .map(|frame| frame_is_blank(&frame))
                .unwrap_or(true);
            if blank {
                count = col;
                break;
            }
        }
        out.insert((*name).to_owned(), json!(count));
    }
    out
}

fn frames_by_state(sheet: &RgbaImage) -> Map<String, Value> {
    let mut out = Map::new();
    for state in PET_STATES {
        out.insert(state.to_owned(), json!(raw_frames(sheet, state).len()));
    }
    out
}

fn state_rows_for_sheet(sheet: Option<&RgbaImage>) -> Vec<&'static str> {
    let row_count = sheet
        .map(|sheet| (sheet.height() / FRAME_H).max(1) as usize)
        .unwrap_or(CODEX_STATE_ROWS.len());
    state_rows_for_grid(row_count)
}

fn sprite_payload(pet: &Pet, scale: f64) -> Value {
    let raw = fs::read(&pet.spritesheet).unwrap_or_default();
    let mime = if pet
        .spritesheet
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
    {
        "image/png"
    } else {
        "image/webp"
    };
    let sheet = read_sheet(&pet.spritesheet);
    let state_rows: Vec<Value> = state_rows_for_sheet(sheet.as_ref())
        .into_iter()
        .map(|row| json!(row))
        .collect();
    json!({
        "slug": pet.slug,
        "displayName": pet.display_name,
        "mime": mime,
        "spritesheetBase64": BASE64.encode(&raw),
        "spritesheetRevision": spritesheet_revision(&pet.spritesheet),
        "frameW": FRAME_W,
        "frameH": FRAME_H,
        "framesPerState": FRAMES_PER_STATE,
        "framesByState": sheet.as_ref().map(frames_by_state).unwrap_or_default(),
        "framesByRow": sheet.as_ref().map(frames_by_row).unwrap_or_default(),
        "loopMs": 1100,
        "scale": scale,
        "stateRows": state_rows,
    })
}

fn resolve_cols(scale: f64, unicode_cols: i64) -> u32 {
    if unicode_cols > 0 {
        return unicode_cols.min(u32::MAX as i64) as u32;
    }
    let cols = (BASE_UNICODE_COLS * scale).round() as u32;
    cols.max(UNICODE_MIN_COLS)
}

fn downscale_cells(image: &RgbaImage, target_cols: u32) -> Vec<Vec<[u8; 8]>> {
    let target_cols = target_cols.max(4);
    let ratio = image.height() as f64 / image.width().max(1) as f64;
    let target_rows = ((target_cols as f64 * ratio * 0.5).round() as u32).max(2) * 2;
    let resized = image
        .resize(target_cols, target_rows)
        .unwrap_or_else(|_| image.clone());
    let mut rows = Vec::new();
    let mut y = 0;
    while y < resized.height() {
        let mut row = Vec::with_capacity(resized.width() as usize);
        for x in 0..resized.width() {
            let top = resized.pixel(x, y);
            let bottom = if y + 1 < resized.height() {
                resized.pixel(x, y + 1)
            } else {
                [0, 0, 0, 0]
            };
            row.push([
                top[0], top[1], top[2], top[3], bottom[0], bottom[1], bottom[2], bottom[3],
            ]);
        }
        rows.push(row);
        y += 2;
    }
    rows
}

fn crc32(data: &[u8]) -> u32 {
    let mut value = 0xFFFF_FFFFu32;
    for byte in data {
        value ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (value & 1).wrapping_neg();
            value = (value >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !value
}

fn kitty_image_id(slug: &str) -> u32 {
    (crc32(slug.as_bytes()) % 0x7FFE) + 1
}

fn kitty_apc(control: &str, data: &str) -> String {
    let pieces: Vec<&str> = if data.is_empty() {
        vec![""]
    } else {
        data.as_bytes()
            .chunks(4096)
            .map(|chunk| std::str::from_utf8(chunk).unwrap_or(""))
            .collect()
    };
    let last = pieces.len().saturating_sub(1);
    pieces
        .iter()
        .enumerate()
        .map(|(index, piece)| {
            let prefix = if index == 0 {
                format!("{control},")
            } else {
                String::new()
            };
            format!(
                "\x1b_G{prefix}m={};{piece}\x1b\\",
                usize::from(index != last)
            )
        })
        .collect()
}

fn placeholder_rows(cols: u32, rows: u32) -> Vec<String> {
    let cols = cols.max(1);
    (0..rows.max(1))
        .map(|row| {
            let diacritic =
                char::from_u32(ROWCOL_DIACRITICS[(row as usize).min(ROWCOL_DIACRITICS.len() - 1)])
                    .unwrap_or('\0');
            let mut line = String::new();
            line.push('\u{10EEEE}');
            line.push(diacritic);
            for _ in 1..cols {
                line.push('\u{10EEEE}');
            }
            line
        })
        .collect()
}

fn fit_frames_to_cell_grid(frames: &[RgbaImage]) -> Vec<RgbaImage> {
    let mut union: Option<(u32, u32, u32, u32)> = None;
    for frame in frames {
        let mut min_x = u32::MAX;
        let mut min_y = u32::MAX;
        let mut max_x = 0u32;
        let mut max_y = 0u32;
        let mut any = false;
        for y in 0..frame.height() {
            for x in 0..frame.width() {
                if frame.pixel(x, y)[3] > 0 {
                    any = true;
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x + 1);
                    max_y = max_y.max(y + 1);
                }
            }
        }
        if any {
            union = Some(match union {
                None => (min_x, min_y, max_x, max_y),
                Some((l, t, r, b)) => (l.min(min_x), t.min(min_y), r.max(max_x), b.max(max_y)),
            });
        }
    }
    let Some((left, top, right, bottom)) = union else {
        return frames.to_vec();
    };
    let cropped: Vec<RgbaImage> = frames
        .iter()
        .filter_map(|frame| {
            frame
                .crop(left as i64, top as i64, right as i64, bottom as i64)
                .ok()
        })
        .collect();
    let Some(first) = cropped.first() else {
        return frames.to_vec();
    };
    let target_w = (((first.width() as f64 / 8.0).round() as u32).max(1)) * 8;
    let target_h = (((first.height() as f64 / 16.0).round() as u32).max(1)) * 16;
    cropped
        .into_iter()
        .map(|frame| {
            if frame.width() == target_w && frame.height() == target_h {
                frame
            } else {
                frame.resize(target_w, target_h).unwrap_or(frame)
            }
        })
        .collect()
}

fn kitty_cells(sheet: &RgbaImage, state: &str, scale: f64, slug: &str) -> Option<Value> {
    let frames = scaled_frames(sheet, state, scale);
    if frames.is_empty() {
        return None;
    }
    let frames = fit_frames_to_cell_grid(&frames);
    let first = frames.first()?;
    let cols = (first.width() / 8).max(1);
    let rows = (first.height() / 16).max(1);
    let image_id = kitty_image_id(slug);
    let color = format!("#{:06x}", image_id & 0x00FF_FFFF);
    let encoded: Vec<String> = frames
        .iter()
        .filter_map(|frame| {
            image_codec::encode_png(frame).ok().map(|png| {
                kitty_apc(
                    &format!("a=T,U=1,i={image_id},c={cols},r={rows},f=100,q=2"),
                    &BASE64.encode(png),
                )
            })
        })
        .collect();
    if encoded.is_empty() {
        return None;
    }
    Some(json!({
        "graphics": "kitty",
        "imageId": image_id,
        "color": color,
        "cols": cols,
        "rows": rows,
        "placeholder": placeholder_rows(cols, rows),
        "frames": encoded,
        "frameMs": LOOP_MS / encoded.len().max(1) as f64,
        "scale": scale,
    }))
}

// ── export zip ──────────────────────────────────────────────────────────────

fn export_pet(root: &Path, slug: &str) -> Result<(String, Vec<u8>), String> {
    let slug = safe_slug(slug);
    if slug.is_empty() {
        return Err("invalid pet slug".to_owned());
    }
    let directory = pets_dir(root).join(&slug);
    if !directory.is_dir() {
        return Err(format!("pet '{slug}' is not installed"));
    }
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut entries: Vec<_> = fs::read_dir(&directory)
        .map_err(|error| error.to_string())?
        .flatten()
        .collect();
    entries.sort_by_key(|entry| entry.file_name());
    let mut total = 0usize;
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !entry.path().is_file() {
            continue;
        }
        let data = fs::read(entry.path()).map_err(|error| error.to_string())?;
        total += data.len();
        if total > 64 * 1024 * 1024 {
            return Err("pet export exceeds 64 MiB".to_owned());
        }
        files.push((format!("{slug}/{name}"), data));
    }
    let mut out = Vec::new();
    let mut central: Vec<(String, u32, u32, u32)> = Vec::new();
    for (name, data) in files {
        let offset = out.len() as u32;
        let checksum = crc32(&data);
        let size = data.len() as u32;
        let name_bytes = name.as_bytes();
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&checksum.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&data);
        central.push((name, checksum, size, offset));
    }
    let central_offset = out.len() as u32;
    for (name, checksum, size, offset) in &central {
        let name_bytes = name.as_bytes();
        out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&checksum.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(name_bytes);
    }
    let central_size = out.len() as u32 - central_offset;
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(central.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u16).to_le_bytes());
    out.extend_from_slice(&central_size.to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok((format!("{slug}.zip"), out))
}

// ── thumbnail ───────────────────────────────────────────────────────────────

fn petdex_host(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .split('@')
        .next_back()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host == "petdex.dev" || host.ends_with(".petdex.dev")
}

fn thumbnail_png(
    root: &Path,
    slug: &str,
    source_url: &str,
    backend: &dyn PetBackend,
) -> Option<Vec<u8>> {
    let slug = safe_slug(slug);
    if slug.is_empty() {
        return None;
    }
    let cache = thumb_path(root, &slug);
    if cache.is_file() {
        return fs::read(&cache).ok();
    }
    let sheet_bytes = usable_pet(root, &slug).and_then(|pet| fs::read(pet.spritesheet).ok());
    let sheet_bytes = match sheet_bytes {
        Some(bytes) => Some(bytes),
        None if !source_url.is_empty() && petdex_host(source_url) => {
            backend.thumbnail_source(root, source_url).ok()
        }
        None => None,
    }?;
    let (image, _) = image_codec::decode_image(&sheet_bytes).ok()?;
    let width = image.width().min(THUMB_FRAME_W).max(1);
    let height = image.height().min(THUMB_FRAME_H).max(1);
    let frame = image.crop(0, 0, width as i64, height as i64).ok()?;
    let thumb_w = THUMB_W;
    let thumb_h = ((THUMB_W as f64 * THUMB_FRAME_H as f64 / THUMB_FRAME_W as f64).round()) as u32;
    let thumb = frame.resize(thumb_w, thumb_h).ok()?;
    let png = image_codec::encode_png(&thumb).ok()?;
    if let Some(parent) = cache.parent() {
        let _ = ensure_dir(parent);
        let _ = fs::write(&cache, &png);
    }
    Some(png)
}

// ── generation staging ──────────────────────────────────────────────────────

fn gen_root(root: &Path) -> Result<PathBuf, RpcError> {
    ensure_dir(&root.join("cache").join("pet-gen"))
        .map_err(|error| RpcError::new(E_PET, format!("pet cache unavailable: {error}")))
}

fn sweep_gen_root(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let now = now_secs();
    for entry in entries.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let stale = entry
            .metadata()
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .is_some_and(|elapsed| now - elapsed.as_secs_f64() > 3600.0);
        if stale {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn reference_max_bytes() -> usize {
    std::env::var("HERMES_PET_REFERENCE_MAX_BYTES")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value >= 1)
        .unwrap_or(PET_REFERENCE_MAX_BYTES_DEFAULT)
}

fn decode_reference_data_url(raw: &str, stage: &Path) -> Result<PathBuf, RpcError> {
    let Some(rest) = raw.strip_prefix("data:image/") else {
        return Err(RpcError::new(E_MISSING, "invalid reference image format"));
    };
    let Some((mime, payload)) = rest.split_once(";base64,") else {
        return Err(RpcError::new(E_MISSING, "invalid reference image format"));
    };
    let ext = match mime.to_ascii_lowercase().as_str() {
        "png" => "png",
        "jpeg" => "jpg",
        "jpg" => "jpg",
        "webp" => "webp",
        "gif" => "gif",
        _ => return Err(RpcError::new(E_MISSING, "unsupported reference image type")),
    };
    let compact: String = payload.chars().filter(|ch| !ch.is_whitespace()).collect();
    let max = reference_max_bytes();
    if (compact.len().saturating_mul(3)) / 4 > max {
        return Err(RpcError::new(E_MISSING, "reference image too large"));
    }
    let bytes = BASE64
        .decode(compact.as_bytes())
        .map_err(|_| RpcError::new(E_MISSING, "invalid reference image data"))?;
    if bytes.len() > max {
        return Err(RpcError::new(E_MISSING, "reference image too large"));
    }
    let path = stage.join(format!("reference.{ext}"));
    fs::write(&path, bytes).map_err(|error| {
        RpcError::new(E_PET, format!("could not stage reference image: {error}"))
    })?;
    Ok(path)
}

fn decode_draft_data_uri(data_uri: &str) -> Option<(String, Vec<u8>)> {
    let rest = data_uri.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    if !meta.ends_with(";base64") {
        return None;
    }
    let mime = meta.trim_end_matches(";base64");
    let bytes = BASE64.decode(payload.as_bytes()).ok()?;
    Some((mime.to_owned(), bytes))
}

fn fail_open_off() -> Value {
    json!({"enabled": false})
}

// ── RPC handler ─────────────────────────────────────────────────────────────

pub(crate) async fn handle(
    profile_root: &Path,
    write_lock: &Mutex<()>,
    method: &str,
    params: &Map<String, Value>,
    state: &Mutex<PetRuntimeState>,
    backend: &ArcPetBackend,
    emit: &(dyn Fn(&str, Value) + Send + Sync),
) -> Result<Value, RpcError> {
    match method {
        "pet.info" => {
            let Some((pet, scale, _)) = active_pet(profile_root) else {
                return Ok(fail_open_off());
            };
            let mut payload = sprite_payload(&pet, scale);
            let known = param_string(params, "knownRevision");
            if !known.is_empty()
                && payload.get("spritesheetRevision").and_then(Value::as_str)
                    == Some(known.as_str())
            {
                if let Some(object) = payload.as_object_mut() {
                    object.remove("spritesheetBase64");
                    object.insert("spritesheetUnchanged".to_owned(), json!(true));
                }
            }
            if let Some(object) = payload.as_object_mut() {
                object.insert("enabled".to_owned(), json!(true));
            }
            Ok(payload)
        }
        "pet.info.meta" => {
            let Some((pet, scale, _)) = active_pet(profile_root) else {
                return Ok(fail_open_off());
            };
            Ok(json!({
                "enabled": true,
                "slug": pet.slug,
                "displayName": pet.display_name,
                "scale": scale,
                "spritesheetRevision": spritesheet_revision(&pet.spritesheet),
            }))
        }
        "pet.cells" => {
            let Some((pet, scale, cfg)) = active_pet(profile_root) else {
                return Ok(fail_open_off());
            };
            let state_name = param_string_or(params, "state", "idle");
            let unicode_cols = cfg.get("unicode_cols").and_then(Value::as_i64).unwrap_or(0);
            let requested_cols = param_int(params, "cols", 0);
            let cols = if requested_cols > 0 {
                requested_cols.min(u32::MAX as i64) as u32
            } else {
                resolve_cols(scale, unicode_cols)
            };
            let mut base = Map::new();
            base.insert("enabled".to_owned(), json!(true));
            base.insert("slug".to_owned(), json!(pet.slug));
            base.insert("displayName".to_owned(), json!(pet.display_name));
            base.insert("state".to_owned(), json!(state_name));
            let sheet = read_sheet(&pet.spritesheet);
            if truthy(params.get("graphics")) {
                let configured = cfg
                    .get("render_mode")
                    .and_then(Value::as_str)
                    .unwrap_or("auto")
                    .to_ascii_lowercase();
                let terminal = params
                    .get("terminal")
                    .and_then(Value::as_str)
                    .unwrap_or("unicode");
                let effective = if configured.is_empty() || configured == "auto" {
                    terminal
                } else {
                    configured.as_str()
                };
                if effective == "kitty"
                    && let Some(sheet) = sheet.as_ref()
                    && let Some(kitty) = kitty_cells(sheet, &state_name, scale, &pet.slug)
                {
                    if let Some(kitty) = kitty.as_object() {
                        for (key, value) in kitty {
                            base.insert(key.clone(), value.clone());
                        }
                    }
                    return Ok(Value::Object(base));
                }
            }
            let frames = sheet
                .as_ref()
                .map(|sheet| {
                    let frames = scaled_frames(sheet, &state_name, scale);
                    if frames.is_empty() {
                        vec![Vec::<Vec<[u8; 8]>>::new()]
                    } else {
                        frames
                            .iter()
                            .map(|frame| downscale_cells(frame, cols))
                            .collect()
                    }
                })
                .unwrap_or_else(|| vec![Vec::new()]);
            let count = frames.len().max(1);
            let frames_value: Vec<Value> = frames
                .into_iter()
                .map(|rows| {
                    Value::Array(
                        rows.into_iter()
                            .map(|row| {
                                Value::Array(
                                    row.into_iter()
                                        .map(|cell| {
                                            Value::Array(
                                                cell.into_iter()
                                                    .map(|channel| json!(channel))
                                                    .collect(),
                                            )
                                        })
                                        .collect(),
                                )
                            })
                            .collect(),
                    )
                })
                .collect();
            base.insert("cols".to_owned(), json!(cols));
            base.insert("frameMs".to_owned(), json!(LOOP_MS / count as f64));
            base.insert("frames".to_owned(), Value::Array(frames_value));
            base.insert("scale".to_owned(), json!(scale));
            Ok(Value::Object(base))
        }
        "pet.gallery" => {
            let local_only = truthy(params.get("localOnly"));
            let cfg = pet_display_config(profile_root);
            let installed: BTreeMap<String, Pet> = installed_pets(profile_root)
                .into_iter()
                .map(|pet| (pet.slug.clone(), pet))
                .collect();
            let mut gallery: Vec<Value> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            if !local_only {
                if let Ok(entries) = backend.manifest(profile_root, local_only) {
                    for entry in entries {
                        let Some(slug) = entry.get("slug").and_then(Value::as_str) else {
                            continue;
                        };
                        let slug = slug.trim();
                        if slug.is_empty() || !seen.insert(slug.to_owned()) {
                            continue;
                        }
                        let installed_pet = installed.get(slug);
                        let display_name = entry
                            .get("displayName")
                            .and_then(Value::as_str)
                            .filter(|name| !name.is_empty())
                            .unwrap_or(slug);
                        let spritesheet_url = entry
                            .get("spritesheetUrl")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        gallery.push(json!({
                            "slug": slug,
                            "displayName": display_name,
                            "installed": installed_pet.is_some(),
                            "spritesheetUrl": spritesheet_url,
                            "curated": spritesheet_url.contains("/curated/"),
                            "generated": installed_pet.is_some_and(Pet::generated),
                        }));
                    }
                }
            }
            for (slug, pet) in &installed {
                if seen.contains(slug) {
                    continue;
                }
                gallery.push(json!({
                    "slug": slug,
                    "displayName": pet.display_name,
                    "installed": true,
                    "spritesheetUrl": "",
                    "generated": pet.generated(),
                }));
            }
            Ok(json!({
                "enabled": truthy(cfg.get("enabled")),
                "active": cfg.get("slug").and_then(Value::as_str).unwrap_or(""),
                "pets": gallery,
            }))
        }
        "pet.select" => {
            let slug = param_string(params, "slug");
            if slug.is_empty() {
                return Err(RpcError::new(E_MISSING, "missing slug"));
            }
            let pet = match usable_pet(profile_root, &slug) {
                Some(pet) => pet,
                None => {
                    backend.install(profile_root, &slug).map_err(|error| {
                        RpcError::new(E_PET, format!("could not adopt '{slug}': {error}"))
                    })?;
                    usable_pet(profile_root, &slug).ok_or_else(|| {
                        RpcError::new(
                            E_PET,
                            format!(
                                "could not adopt '{slug}': install did not produce a spritesheet"
                            ),
                        )
                    })?
                }
            };
            set_pet_values(
                profile_root,
                write_lock,
                &[("slug", json!(pet.slug)), ("enabled", json!(true))],
            )?;
            Ok(json!({
                "ok": true,
                "slug": pet.slug,
                "displayName": pet.display_name,
            }))
        }
        "pet.remove" => {
            let slug = param_string(params, "slug");
            if slug.is_empty() {
                return Err(RpcError::new(E_MISSING, "missing slug"));
            }
            let (removed, _was_active) = {
                let _guard = lock(write_lock);
                let safe = safe_slug(&slug);
                let removed = if safe.is_empty() {
                    false
                } else {
                    let directory = pets_dir(profile_root).join(&safe);
                    if directory.is_dir() {
                        let _ = fs::remove_file(thumb_path(profile_root, &safe));
                        let removed = fs::remove_dir_all(&directory).is_ok();
                        removed
                    } else {
                        false
                    }
                };
                let cfg = pet_display_config(profile_root);
                let active = cfg.get("slug").and_then(Value::as_str) == Some(slug.as_str());
                if active {
                    crate::settings::set_value(profile_root, "display.pet.slug", &json!(""))
                        .map_err(|error| {
                            RpcError::new(E_PET, format!("pet.remove failed: {error}"))
                        })?;
                    crate::settings::set_value(profile_root, "display.pet.enabled", &json!(false))
                        .map_err(|error| {
                            RpcError::new(E_PET, format!("pet.remove failed: {error}"))
                        })?;
                }
                (removed, active)
            };
            Ok(json!({"ok": removed, "slug": slug}))
        }
        "pet.export" => {
            let slug = param_string(params, "slug");
            if slug.is_empty() {
                return Err(RpcError::new(E_MISSING, "missing slug"));
            }
            let (filename, data) = export_pet(profile_root, &slug)
                .map_err(|error| RpcError::new(E_PET, format!("pet.export failed: {error}")))?;
            Ok(json!({
                "ok": true,
                "filename": filename,
                "zipBase64": BASE64.encode(&data),
            }))
        }
        "pet.rename" => {
            let slug = param_string(params, "slug");
            if slug.is_empty() {
                return Err(RpcError::new(E_MISSING, "missing slug"));
            }
            let name = param_string(params, "name");
            if name.is_empty() {
                return Err(RpcError::new(E_MISSING, "missing name"));
            }
            let (new_slug, old_slug) = {
                let _guard = lock(write_lock);
                let old = safe_slug(&slug);
                let directory = pets_dir(profile_root).join(&old);
                if old.is_empty() || !directory.join("pet.json").is_file() {
                    return Err(RpcError::new(E_PET, "pet.rename failed"));
                }
                let mut meta = read_pet_json(&directory).unwrap_or_default();
                meta.insert("displayName".to_owned(), json!(name));
                let desired = slugify(&name);
                let mut new_slug = old.clone();
                let mut target = directory.clone();
                if desired != old && !pets_dir(profile_root).join(&desired).exists() {
                    let new_dir = pets_dir(profile_root).join(&desired);
                    if fs::rename(&directory, &new_dir).is_ok() {
                        let old_thumb = thumb_path(profile_root, &old);
                        if old_thumb.is_file() {
                            let new_thumb = thumb_path(profile_root, &desired);
                            let _ = fs::rename(&old_thumb, &new_thumb);
                        }
                        target = new_dir;
                        new_slug = desired.clone();
                        meta.insert("id".to_owned(), json!(desired));
                    }
                }
                write_pet_json(&target, &Value::Object(meta))
                    .map_err(|_| RpcError::new(E_PET, "pet.rename failed"))?;
                if new_slug != old {
                    let cfg = pet_display_config(profile_root);
                    if cfg.get("slug").and_then(Value::as_str) == Some(old.as_str()) {
                        crate::settings::set_value(
                            profile_root,
                            "display.pet.slug",
                            &json!(new_slug),
                        )
                        .map_err(|error| {
                            RpcError::new(E_PET, format!("pet.rename failed: {error}"))
                        })?;
                    }
                }
                (new_slug, old)
            };
            let _ = old_slug;
            Ok(json!({"ok": true, "slug": new_slug, "displayName": name}))
        }
        "pet.thumb" => {
            let slug = param_string(params, "slug");
            if slug.is_empty() {
                return Err(RpcError::new(E_MISSING, "missing slug"));
            }
            let url = param_string(params, "url");
            match thumbnail_png(profile_root, &slug, &url, backend.as_ref()) {
                Some(png) => Ok(json!({
                    "ok": true,
                    "slug": slug,
                    "dataUri": format!("data:image/png;base64,{}", BASE64.encode(png)),
                })),
                None => Ok(json!({"ok": false, "slug": slug})),
            }
        }
        "pet.disable" => {
            set_pet_values(profile_root, write_lock, &[("enabled", json!(false))])?;
            Ok(json!({"ok": true}))
        }
        "pet.scale" => {
            let raw = params.get("scale");
            let parsed = match raw {
                Some(Value::Number(number)) => number.as_f64(),
                Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
                Some(Value::Bool(flag)) => Some(if *flag { 1.0 } else { 0.0 }),
                _ => None,
            };
            let Some(scale) = parsed.filter(|value| value.is_finite()) else {
                let display = match raw {
                    Some(Value::String(text)) => format!("'{text}'"),
                    Some(other) => other.to_string(),
                    None => "None".to_owned(),
                };
                return Err(RpcError::new(
                    E_MISSING,
                    format!("not a number: {display} — try a value like 0.5"),
                ));
            };
            let scale = scale.clamp(MIN_SCALE, MAX_SCALE);
            set_pet_values(profile_root, write_lock, &[("scale", json!(scale))])?;
            Ok(json!({"ok": true, "scale": scale}))
        }
        "pet.cancel" => {
            let token = param_string(params, "token");
            if !token.is_empty() {
                lock(state).cancelled.insert(token);
            }
            Ok(json!({"ok": true}))
        }
        "pet.generate.status" => {
            let (available, providers) = backend.generation_status(profile_root);
            Ok(json!({"available": available, "providers": providers}))
        }
        "pet.generate" => {
            let prompt = param_string(params, "prompt");
            let reference = param_string(params, "referenceImage");
            if prompt.is_empty() && reference.is_empty() {
                return Err(RpcError::new(E_MISSING, "missing prompt"));
            }
            let count = {
                let parsed = param_int(params, "count", 4);
                let parsed = if parsed == 0 { 4 } else { parsed };
                parsed.clamp(1, 4)
            };
            let style = param_string_or(params, "style", "auto");
            let provider = {
                let value = param_string(params, "provider");
                (!value.is_empty()).then_some(value)
            };
            let root = gen_root(profile_root)?;
            sweep_gen_root(&root);
            let token: String = uuid::Uuid::new_v4()
                .simple()
                .to_string()
                .chars()
                .take(12)
                .collect();
            lock(state).cancelled.remove(&token);
            let stage = root.join(&token);
            fs::create_dir_all(&stage).map_err(|error| {
                RpcError::new(E_PET, format!("could not stage pet drafts: {error}"))
            })?;
            let mut reference_images = Vec::new();
            if !reference.is_empty() {
                match decode_reference_data_url(&reference, &stage) {
                    Ok(path) => reference_images.push(path),
                    Err(error) => {
                        lock(state).cancelled.remove(&token);
                        return Err(error);
                    }
                }
            }
            emit(
                "pet.generate.progress",
                json!({"token": token, "count": count}),
            );
            let request = PetGenerateRequest {
                token: token.clone(),
                prompt: if prompt.is_empty() {
                    "a pet based on the reference image".to_owned()
                } else {
                    prompt
                },
                count,
                style,
                provider,
                reference_images,
            };
            let result = backend.generate_drafts(profile_root, &request).await;
            let cancelled = lock(state).cancelled.remove(&token);
            if cancelled {
                let _ = fs::remove_dir_all(&stage);
                return Err(RpcError::new(E_PET, "generation cancelled"));
            }
            let mut drafts = match result {
                Ok(drafts) => drafts,
                Err(error) => {
                    let _ = fs::remove_dir_all(&stage);
                    return Err(RpcError::new(E_PET, error));
                }
            };
            if drafts.is_empty() {
                let _ = fs::remove_dir_all(&stage);
                return Err(RpcError::new(E_PET, "generation produced no usable drafts"));
            }
            drafts.sort_by_key(|draft| draft.index);
            let mut out = Vec::new();
            for draft in drafts {
                if let Some((_mime, bytes)) = decode_draft_data_uri(&draft.data_uri) {
                    let _ = fs::write(stage.join(format!("draft-{}.png", draft.index)), bytes);
                }
                emit(
                    "pet.generate.progress",
                    json!({
                        "token": token,
                        "index": draft.index,
                        "dataUri": draft.data_uri,
                        "count": count,
                    }),
                );
                out.push(json!({"index": draft.index, "dataUri": draft.data_uri}));
            }
            Ok(json!({"ok": true, "token": token, "drafts": out}))
        }
        "pet.hatch" => {
            let token = param_string(params, "token");
            let name = param_string(params, "name");
            if token.is_empty() {
                return Err(RpcError::new(E_MISSING, "missing token"));
            }
            if name.is_empty() {
                return Err(RpcError::new(E_MISSING, "missing name"));
            }
            let cancel_token = {
                let value = param_string(params, "cancelToken");
                if value.is_empty() {
                    token.clone()
                } else {
                    value
                }
            };
            let stage_root = gen_root(profile_root)?;
            let index = param_int(params, "index", 0);
            let base_image = stage_root.join(&token).join(format!("draft-{index}.png"));
            if !base_image.is_file() {
                return Err(RpcError::new(E_MISSING, "draft expired — generate again"));
            }
            let description = params
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let prompt = param_string(params, "prompt");
            let style = param_string_or(params, "style", "auto");
            let provider = {
                let value = param_string(params, "provider");
                (!value.is_empty()).then_some(value)
            };
            let slug = unique_slug(profile_root, &name);
            lock(state).cancelled.remove(&cancel_token);
            let request = PetHatchRequest {
                token: token.clone(),
                cancel_token: cancel_token.clone(),
                base_image,
                slug: slug.clone(),
                display_name: name.clone(),
                description: description.clone(),
                concept: if prompt.is_empty() {
                    name.clone()
                } else {
                    prompt
                },
                style,
                provider,
            };
            let outcome = backend.hatch(profile_root, &request).await;
            let cancelled = lock(state).cancelled.remove(&cancel_token);
            if cancelled {
                return Err(RpcError::new(E_PET, "hatch cancelled"));
            }
            let outcome = match outcome {
                Ok(outcome) => outcome,
                Err(error) => return Err(RpcError::new(E_PET, error)),
            };
            let installed_slug = if outcome.slug.trim().is_empty() {
                slug.clone()
            } else {
                safe_slug(&outcome.slug)
            };
            if installed_slug.is_empty() || outcome.spritesheet.is_empty() {
                return Err(RpcError::new(
                    E_PET,
                    "pet.hatch failed: invalid generated pet",
                ));
            }
            for progress in &outcome.progress {
                emit("pet.hatch.progress", progress.clone());
            }
            let directory = pets_dir(profile_root).join(&installed_slug);
            fs::create_dir_all(&directory)
                .map_err(|error| RpcError::new(E_PET, format!("pet.hatch failed: {error}")))?;
            let is_png = outcome.spritesheet.starts_with(b"\x89PNG\r\n\x1a\n");
            let extension = if is_png { "png" } else { "webp" };
            let sprite_name = format!("spritesheet.{extension}");
            fs::write(directory.join(&sprite_name), &outcome.spritesheet)
                .map_err(|error| RpcError::new(E_PET, format!("pet.hatch failed: {error}")))?;
            let display_name = if outcome.display_name.trim().is_empty() {
                name.clone()
            } else {
                outcome.display_name.clone()
            };
            let meta = json!({
                "id": installed_slug.clone(),
                "displayName": display_name.clone(),
                "description": description,
                "spritesheetPath": sprite_name,
                "createdBy": "generator",
            });
            write_pet_json(&directory, &meta)
                .map_err(|error| RpcError::new(E_PET, format!("pet.hatch failed: {error}")))?;
            emit(
                "pet.hatch.progress",
                json!({"event": "save", "detail": installed_slug}),
            );
            let pet_payload = load_pet(profile_root, &installed_slug)
                .filter(Pet::exists)
                .map(|pet| sprite_payload(&pet, config_scale(&pet_display_config(profile_root))))
                .unwrap_or_else(|| json!({}));
            Ok(json!({
                "ok": true,
                "slug": installed_slug,
                "displayName": display_name,
                "warnings": outcome.warnings,
                "pet": pet_payload,
            }))
        }
        _ => Err(RpcError::new(
            E_PET,
            format!("{method} failed: unsupported pet method"),
        )),
    }
}

pub(crate) type ArcPetBackend = std::sync::Arc<dyn PetBackend>;
