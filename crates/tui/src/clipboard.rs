//! Cross-platform plain-text clipboard writes for `/copy`.
//!
//! Mirrors the fallback ladder in upstream `ui-tui/src/lib/clipboard.ts`:
//! macOS `pbcopy`, Windows PowerShell `Set-Clipboard`, WSL `powershell.exe`,
//! Wayland `wl-copy`, X11 `xclip`, then `xsel`. Failures fall through and are
//! reported to the caller; no unsafe code and no shell interpolation.

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardCommand {
    pub program: &'static str,
    pub args: Vec<&'static str>,
}

/// Candidate clipboard write commands for a platform (`macos`, `windows`, `linux`).
pub fn candidates(platform: &str, wayland: bool, wsl: bool) -> Vec<ClipboardCommand> {
    match platform {
        "macos" => vec![ClipboardCommand {
            program: "pbcopy",
            args: vec![],
        }],
        "windows" => vec![
            ClipboardCommand {
                program: "powershell",
                args: vec!["-NoProfile", "-NonInteractive", "-Command"],
            },
            ClipboardCommand {
                program: "clip",
                args: vec![],
            },
        ],
        _ => {
            let mut commands = Vec::new();
            if wsl {
                commands.push(ClipboardCommand {
                    program: "powershell.exe",
                    args: vec!["-NoProfile", "-NonInteractive", "-Command"],
                });
            }
            if wayland {
                commands.push(ClipboardCommand {
                    program: "wl-copy",
                    args: vec!["--type", "text/plain"],
                });
            }
            commands.push(ClipboardCommand {
                program: "xclip",
                args: vec!["-selection", "clipboard", "-in"],
            });
            commands.push(ClipboardCommand {
                program: "xsel",
                args: vec!["--clipboard", "--input"],
            });
            commands
        }
    }
}

fn platform_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

fn run_candidate(candidate: &ClipboardCommand, text: &str) -> Result<(), String> {
    let mut command = Command::new(candidate.program);
    command.args(&candidate.args);
    if candidate.program.starts_with("powershell") {
        command.arg("Set-Clipboard -Value ([Console]::In.ReadToEnd())");
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("{} exited with {status}", candidate.program)),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} timed out", candidate.program));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// Copy `text` to the local clipboard, trying each platform candidate in order.
pub fn write_text(text: &str) -> Result<(), String> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let wsl =
        std::env::var_os("WSL_INTEROP").is_some() || std::env::var_os("WSL_DISTRO_NAME").is_some();
    let mut last_error = "no clipboard backend available".to_owned();
    for candidate in candidates(platform_name(), wayland, wsl) {
        match run_candidate(&candidate, text) {
            Ok(()) => return Ok(()),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}
