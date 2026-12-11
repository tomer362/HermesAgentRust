//! `hermes clipboard image` — write this machine's clipboard image to a file.
//!
//! Ports upstream `hermes_cli/clipboard_cmd.py` and `hermes_cli/clipboard.py`: Wayland
//! (`wl-paste`) then X11 (`xclip`) on Linux, `pngpaste` then `osascript` (bitmap clipboards) on
//! macOS, staged atomic writes and upstream's exit codes (0 written, 1 no image, 3 no tool,
//! 4 write failed). Windows/WSL PowerShell extraction, macOS Finder file-url extraction and
//! Pillow-based normalization (ImageMagick `convert` is used) remain gaps.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Result;
use serde_json::{Value, json};

const EXIT_OK: i32 = 0;
const EXIT_NO_IMAGE: i32 = 1;
const EXIT_NO_TOOL: i32 = 3;
const EXIT_WRITE_FAILED: i32 = 4;

const WAYLAND_MIME_PREFERENCE: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "image/bmp",
    "image/gif",
    "image/webp",
];

fn find_tool(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .flat_map(|dir| {
            [
                dir.join(name),
                #[cfg(windows)]
                dir.join(format!("{name}.exe")),
            ]
        })
        .find(|candidate| candidate.is_file())
}

/// Image MIME type by magic bytes; PNG is what the extractor prefers, but a copied image file is
/// written byte for byte.
fn mime(head: &[u8]) -> &'static str {
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return "image/webp";
    }
    const SIGNATURES: [(&[u8], &str); 6] = [
        (b"\x89PNG\r\n\x1a\n", "image/png"),
        (b"\xff\xd8\xff", "image/jpeg"),
        (b"GIF8", "image/gif"),
        (b"BM", "image/bmp"),
        (b"II*\x00", "image/tiff"),
        (b"MM\x00*", "image/tiff"),
    ];
    SIGNATURES
        .iter()
        .find(|(signature, _)| head.starts_with(signature))
        .map_or("application/octet-stream", |(_, mime)| mime)
}

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

fn run(command: &mut Command) -> Option<std::process::Output> {
    command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
}

fn nonempty(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0)
}

fn is_png_file(path: &Path) -> bool {
    fs::read(path).is_ok_and(|bytes| bytes.starts_with(PNG_SIGNATURE))
}

/// Convert an image file to PNG in place with ImageMagick; leaves it untouched on failure.
fn convert_to_png(path: &Path) -> bool {
    let staged = path.with_extension("bmp");
    if fs::rename(path, &staged).is_err() {
        return nonempty(path);
    }
    let converted = run(Command::new("convert")
        .arg(&staged)
        .arg(format!("png:{}", path.display())))
    .is_some_and(|output| output.status.success())
        && nonempty(path);
    if converted {
        let _ = fs::remove_file(&staged);
        return true;
    }
    let _ = fs::remove_file(path);
    let _ = fs::rename(&staged, path);
    nonempty(path)
}

fn pipe_to_file(command: &mut Command, dest: &Path) -> bool {
    match run(command) {
        Some(output) if output.status.success() => {
            fs::write(dest, &output.stdout).is_ok() && nonempty(dest)
        }
        _ => false,
    }
}

fn wayland_save(dest: &Path) -> bool {
    let Some(types) = run(Command::new("wl-paste").arg("--list-types")) else {
        return false;
    };
    let listing = if types.status.success() {
        String::from_utf8_lossy(&types.stdout).into_owned()
    } else {
        String::new()
    };
    let Some(mime) = WAYLAND_MIME_PREFERENCE
        .iter()
        .find(|mime| listing.lines().any(|line| line == **mime))
    else {
        return false;
    };
    // Every non-PNG payload is normalized and re-verified before reporting success.
    if pipe_to_file(Command::new("wl-paste").args(["--type", mime]), dest)
        && (*mime == "image/png" || (convert_to_png(dest) && is_png_file(dest)))
    {
        return true;
    }
    let _ = fs::remove_file(dest);
    false
}

fn xclip_save(dest: &Path) -> bool {
    let targets = ["-selection", "clipboard", "-t", "TARGETS", "-o"];
    let Some(output) = run(Command::new("xclip").args(targets)) else {
        return false;
    };
    if !String::from_utf8_lossy(&output.stdout).contains("image/png") {
        return false;
    }
    if pipe_to_file(
        Command::new("xclip").args(["-selection", "clipboard", "-t", "image/png", "-o"]),
        dest,
    ) {
        return true;
    }
    let _ = fs::remove_file(dest);
    false
}

fn macos_pngpaste(dest: &Path) -> bool {
    run(Command::new("pngpaste").arg(dest))
        .is_some_and(|output| output.status.success() && nonempty(dest))
}

fn osascript(expression: &str) -> String {
    run(Command::new("osascript").args(["-e", expression]))
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default()
}

/// osascript extraction: a bitmap (`PNGf`) clipboard written to `dest`.
fn macos_osascript(dest: &Path) -> bool {
    let info = osascript("clipboard info");
    if !(info.contains("\u{ab}class PNGf\u{bb}") || info.contains("\u{ab}class TIFF\u{bb}")) {
        return false;
    }
    let path = dest
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let script = format!(
        "try\n  set imgData to the clipboard as \u{ab}class PNGf\u{bb}\n  set f to open for access POSIX file \"{path}\" with write permission\n  write imgData to f\n  close access f\non error\n  return \"fail\"\nend try\n"
    );
    run(Command::new("osascript").args(["-e", &script])).is_some_and(|output| {
        output.status.success()
            && !String::from_utf8_lossy(&output.stdout).contains("fail")
            && nonempty(dest)
    })
}

/// Executables the extractor can use on this host, in its fallback order (installed or not).
fn clipboard_image_tools() -> Vec<&'static str> {
    if cfg!(target_os = "macos") {
        return vec!["pngpaste", "osascript"];
    }
    if cfg!(windows) {
        return vec!["powershell", "pwsh"];
    }
    let mut tools = Vec::new();
    if env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty()) {
        tools.push("wl-paste");
    }
    tools.push("xclip");
    tools
}

/// Save the clipboard image to `dest` as PNG; true when an image was found and written.
fn save_clipboard_image(dest: &Path) -> bool {
    if let Some(parent) = dest.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if cfg!(target_os = "macos") {
        return macos_pngpaste(dest) || macos_osascript(dest);
    }
    if cfg!(windows) {
        return false;
    }
    (clipboard_image_tools().contains(&"wl-paste") && wayland_save(dest)) || xclip_save(dest)
}

/// `~` expansion and an absolute path without resolving symlinks, as `Path.expanduser().absolute()`.
fn absolute(out: &Path) -> PathBuf {
    let text = out.to_string_lossy();
    let expanded = if let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
        if text == "~" {
            PathBuf::from(home)
        } else if let Some(rest) = text.strip_prefix("~/") {
            Path::new(&home).join(rest)
        } else {
            out.to_path_buf()
        }
    } else {
        out.to_path_buf()
    };
    if expanded.is_absolute() {
        expanded
    } else {
        env::current_dir().map_or(expanded.clone(), |cwd| cwd.join(&expanded))
    }
}

fn writable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| !metadata.permissions().readonly())
}

/// Stage the extraction beside `dest`, then rename it into place; `Ok(None)` when no image.
fn extract(dest: &Path) -> std::io::Result<Option<Value>> {
    let parent = dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    if !writable(parent) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "directory is not writable",
        ));
    }
    if fs::symlink_metadata(dest).is_ok() && (dest.is_dir() || !writable(dest)) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "file is not writable",
        ));
    }
    let staging = tempfile::Builder::new()
        .prefix(".hermes-clipboard-")
        .tempdir_in(parent)?;
    let staged = staging
        .path()
        .join(dest.file_name().unwrap_or_else(|| "clipboard.png".as_ref()));
    if !save_clipboard_image(&staged) {
        return Ok(None);
    }
    let mut head = [0u8; 16];
    let read = std::io::Read::read(&mut fs::File::open(&staged)?, &mut head)?;
    let reply = json!({
        "ok": true,
        "path": dest.display().to_string(),
        "mime": mime(&head[..read]),
        "bytes": fs::metadata(&staged)?.len(),
    });
    if let Ok(existing) = fs::metadata(dest) {
        // Keep an overwritten file's mode: a 0600 temp file stays private.
        let _ = fs::set_permissions(&staged, existing.permissions());
    }
    fs::rename(&staged, dest)?;
    Ok(Some(reply))
}

fn emit(reply: &Value, as_json: bool) {
    if as_json {
        println!("{reply}");
    } else if reply["ok"] == true {
        println!("{}", reply["path"].as_str().unwrap_or_default());
    } else {
        eprintln!("{}", reply["message"].as_str().unwrap_or_default());
    }
}

/// Write the clipboard image to `out`; returns upstream's exit code.
pub fn image(out: &Path, as_json: bool) -> Result<i32> {
    let dest = absolute(out);
    let (code, reply) = match extract(&dest) {
        Ok(Some(reply)) => (EXIT_OK, reply),
        Err(error) => (
            EXIT_WRITE_FAILED,
            json!({
                "ok": false,
                "reason": "write_failed",
                "message": format!("cannot write {}: {error}", dest.display()),
            }),
        ),
        Ok(None) => {
            let tools = clipboard_image_tools();
            if tools.iter().any(|tool| find_tool(tool).is_some()) {
                (
                    EXIT_NO_IMAGE,
                    json!({"ok": false, "reason": "no_image", "message": "the clipboard holds no image"}),
                )
            } else {
                (
                    EXIT_NO_TOOL,
                    json!({
                        "ok": false,
                        "reason": "no_tool",
                        "tools": tools,
                        "message": format!("no clipboard tool found; install one of: {}", tools.join(", ")),
                    }),
                )
            }
        }
    };
    emit(&reply, as_json);
    Ok(code)
}
