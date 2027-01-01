//! Cross-platform plain-text clipboard helpers for `/copy` and `/paste`.
//!
//! Mirrors the fallback ladder in upstream `ui-tui/src/lib/clipboard.ts` and
//! the OSC 52 helpers in `ui-tui/src/lib/osc52.ts`: macOS `pbcopy`/`pbpaste`,
//! Windows PowerShell `Set-Clipboard`/`Get-Clipboard` (base64 UTF-8 so CJK and
//! emoji survive the ANSI codepage), WSL `powershell.exe`, Wayland
//! `wl-copy`/`wl-paste`, X11 `xclip`, then `xsel`. Failures fall through and
//! are reported to the caller; no unsafe code and no shell interpolation.

use std::io::{Read, Write};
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

const POWERSHELL_READ_SCRIPT: &str =
    "[Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes((Get-Clipboard -Raw)))";

/// Candidate clipboard read commands for a platform.
pub fn read_candidates(platform: &str, wayland: bool, wsl: bool) -> Vec<ClipboardCommand> {
    match platform {
        "macos" => vec![ClipboardCommand {
            program: "pbpaste",
            args: vec![],
        }],
        "windows" => vec![ClipboardCommand {
            program: "powershell",
            args: vec![
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                POWERSHELL_READ_SCRIPT,
            ],
        }],
        _ => {
            let mut commands = Vec::new();
            if wsl {
                commands.push(ClipboardCommand {
                    program: "powershell.exe",
                    args: vec![
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        POWERSHELL_READ_SCRIPT,
                    ],
                });
            }
            if wayland {
                commands.push(ClipboardCommand {
                    program: "wl-paste",
                    args: vec!["--type", "text"],
                });
            }
            commands.push(ClipboardCommand {
                program: "xclip",
                args: vec!["-selection", "clipboard", "-out"],
            });
            commands.push(ClipboardCommand {
                program: "xsel",
                args: vec!["--clipboard", "--output"],
            });
            commands
        }
    }
}

pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 63) as usize] as char);
        out.push(TABLE[((triple >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut values = Vec::with_capacity(input.len());
    for ch in input.trim().chars() {
        let value = match ch {
            'A'..='Z' => ch as u8 - b'A',
            'a'..='z' => ch as u8 - b'a' + 26,
            '0'..='9' => ch as u8 - b'0' + 52,
            '+' => 62,
            '/' => 63,
            '=' => {
                values.push(None);
                continue;
            }
            ch if ch.is_whitespace() => continue,
            _ => return None,
        };
        values.push(Some(value));
    }
    let mut out = Vec::new();
    for chunk in values.chunks(4) {
        if chunk.len() < 2 {
            break;
        }
        let a = chunk[0]? as u32;
        let b = chunk[1]? as u32;
        out.push(((a << 2) | (b >> 4)) as u8);
        if chunk.len() > 2 {
            let c = match chunk[2] {
                Some(value) => value as u32,
                None => break,
            };
            out.push((((b & 0x0f) << 4) | (c >> 2)) as u8);
            if chunk.len() > 3 {
                let d = match chunk[3] {
                    Some(value) => value as u32,
                    None => break,
                };
                out.push((((c & 0x03) << 6) | d) as u8);
            }
        }
    }
    Some(out)
}

/// PowerShell command argument used by the write fallback. Base64 avoids the
/// ANSI-codepage stdin mangling on Windows/WSL.
pub fn powershell_write_script(text: &str) -> String {
    let encoded = base64_encode(text.as_bytes());
    format!(
        "Set-Clipboard -Value ([System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String('{encoded}')))"
    )
}

/// OSC 52 clipboard escape sequence (base64 UTF-8 payload).
pub fn osc52_sequence(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64_encode(text.as_bytes()))
}

/// OSC 52 clipboard contents query (`ESC ] 52 ; c ; ? BEL`).
pub const OSC52_CLIPBOARD_QUERY: &str = "\x1b]52;c;?\x07";

pub fn multiplexer_env(env: impl Fn(&str) -> Option<String>) -> (bool, bool) {
    let active = |key: &str| {
        env(key)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
    };
    (active("TMUX"), active("STY"))
}

pub fn force_osc52_env(env: impl Fn(&str) -> Option<String>) -> bool {
    env("HERMES_TUI_FORCE_OSC52")
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "on" | "yes"
            )
        })
        .unwrap_or(false)
}

/// Remote shell sessions where the local clipboard tools cannot reach the
/// user's desktop clipboard (upstream `isRemoteShellSession`).
pub fn remote_shell_env(env: impl Fn(&str) -> Option<String>) -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY", "MOSH_CONNECTION"]
        .iter()
        .any(|key| {
            env(key)
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false)
        })
}

fn wrap_multiplexer(sequence: &str, tmux: bool, screen: bool) -> String {
    if tmux {
        let doubled = sequence.replace('\x1b', "\x1b\x1b");
        format!("\x1bPtmux;{doubled}\x1b\\")
    } else if screen {
        format!("\x1bP{sequence}\x1b\\")
    } else {
        sequence.to_owned()
    }
}

/// Wrap any terminal escape sequence for tmux/screen passthrough when active
/// (upstream `wrapForMultiplexer`); reused by OSC 10/11 color probes.
pub fn wrap_osc_sequence(sequence: &str, tmux: bool, screen: bool) -> String {
    wrap_multiplexer(sequence, tmux, screen)
}

/// OSC 52 query wrapped for tmux or GNU screen passthrough when active.
pub fn osc52_query_wrapped(tmux: bool, screen: bool) -> String {
    wrap_multiplexer(OSC52_CLIPBOARD_QUERY, tmux, screen)
}

/// OSC 52 sequence wrapped for tmux or GNU screen passthrough when active.
pub fn osc52_sequence_wrapped(text: &str, tmux: bool, screen: bool) -> String {
    wrap_multiplexer(&osc52_sequence(text), tmux, screen)
}

/// Parse the `c;<base64>` / `p;<base64>` body of an OSC 52 response.
pub fn parse_osc52_clipboard_data(data: &str) -> Option<String> {
    let (selection, payload) = data.split_once(';')?;
    if !matches!(selection, "c" | "p") || payload.is_empty() || payload == "?" {
        return None;
    }
    let bytes = base64_decode(payload)?;
    String::from_utf8(bytes).ok()
}

/// Scan raw terminal bytes for an OSC 52 clipboard response and decode its
/// base64 payload. Accepts BEL and ST (`ESC \\`) terminators.
pub fn parse_osc52_response_bytes(bytes: &[u8]) -> Option<String> {
    const PREFIX: &[u8] = b"\x1b]52;";
    let start = bytes
        .windows(PREFIX.len())
        .position(|window| window == PREFIX)?;
    let body = &bytes[start + PREFIX.len()..];
    let end = body
        .iter()
        .enumerate()
        .find_map(|(index, byte)| {
            if *byte == 0x07 || (*byte == 0x1b && body.get(index + 1) == Some(&b'\\')) {
                Some(index)
            } else {
                None
            }
        })
        .unwrap_or(body.len());
    let payload = std::str::from_utf8(&body[..end]).ok()?;
    parse_osc52_clipboard_data(payload)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardWriteOutcome {
    Native,
    Osc52,
}

/// Clipboard write ladder: native tools first (unless OSC 52 is forced), then
/// OSC 52 as the fallback when every native writer fails. Generic over the
/// platform writers so tests can exercise every path deterministically.
pub fn write_text_with_fallback(
    text: &str,
    force_osc52: bool,
    native: impl FnOnce(&str) -> Result<(), String>,
    osc52: impl FnOnce(&str) -> Result<(), String>,
) -> Result<ClipboardWriteOutcome, String> {
    let native_error = if force_osc52 {
        None
    } else {
        match native(text) {
            Ok(()) => return Ok(ClipboardWriteOutcome::Native),
            Err(error) => Some(error),
        }
    };
    match osc52(text) {
        Ok(()) => Ok(ClipboardWriteOutcome::Osc52),
        Err(osc52_error) => Err(match native_error {
            Some(native_error) => format!("{native_error}; OSC52 failed: {osc52_error}"),
            None => format!("OSC52 failed: {osc52_error}"),
        }),
    }
}

/// Upstream clipboard sanity gate: reject empty/NUL-heavy or control-heavy
/// text (garbled clipboard reads or binary attachments) before pasting.
pub fn is_usable_clipboard_text(text: &str) -> bool {
    if text.is_empty() || !text.chars().any(|ch| !ch.is_whitespace()) {
        return false;
    }
    if text.contains('\0') {
        return false;
    }
    let mut suspicious = 0usize;
    let count = text.chars().count();
    for ch in text.chars() {
        let code = ch as u32;
        let is_control = code < 0x20 && !matches!(ch, '\n' | '\r' | '\t');
        if is_control || ch == '\u{FFFD}' {
            suspicious += 1;
        }
    }
    suspicious <= 2.max(count * 2 / 100)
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
    let powershell = candidate.program.starts_with("powershell");
    let mut command = Command::new(candidate.program);
    command.args(&candidate.args);
    if powershell {
        command.arg(powershell_write_script(text));
    }
    let mut child = command
        .stdin(if powershell {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    if !powershell && let Some(mut stdin) = child.stdin.take() {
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

fn run_read_candidate(candidate: &ClipboardCommand) -> Result<String, String> {
    let mut command = Command::new(candidate.program);
    command.args(&candidate.args);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} timed out", candidate.program));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => return Err(error.to_string()),
        }
    };
    if !status.success() {
        return Err(format!("{} exited with {status}", candidate.program));
    }
    let mut output = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        stdout
            .read_to_end(&mut output)
            .map_err(|error| error.to_string())?;
    }
    let text = String::from_utf8(output).map_err(|error| error.to_string())?;
    if candidate.program.starts_with("powershell") && !text.trim().is_empty() {
        let decoded =
            base64_decode(&text).ok_or_else(|| "invalid PowerShell clipboard base64".to_owned())?;
        String::from_utf8(decoded).map_err(|error| error.to_string())
    } else {
        Ok(text)
    }
}

/// Read plain text from the local clipboard using platform tools in fallback order.
pub fn read_text() -> Option<String> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let wsl =
        std::env::var_os("WSL_INTEROP").is_some() || std::env::var_os("WSL_DISTRO_NAME").is_some();
    for candidate in read_candidates(platform_name(), wayland, wsl) {
        if let Ok(text) = run_read_candidate(&candidate)
            && is_usable_clipboard_text(&text)
        {
            return Some(text);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_base64_and_builds_unicode_powershell_script() {
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(base64_encode("héllo".as_bytes()), "aMOpbGxv");
        assert_eq!(base64_decode("aMOpbGxv").unwrap(), "héllo".as_bytes());
        let script = powershell_write_script("héllo 😀");
        assert!(script.contains("FromBase64String"));
        let encoded = base64_encode("héllo 😀".as_bytes());
        assert!(script.contains(&encoded));
        assert_eq!(
            String::from_utf8(base64_decode(&encoded).unwrap()).unwrap(),
            "héllo 😀"
        );
    }

    #[test]
    fn builds_osc52_sequences_and_checks_clipboard_sanity() {
        assert_eq!(osc52_sequence("hi"), "\x1b]52;c;aGk=\x07");
        let wrapped = osc52_sequence_wrapped("hi", true, false);
        assert!(wrapped.starts_with("\x1bPtmux;"), "{wrapped:?}");
        assert!(wrapped.contains("\x1b\x1b]52;c;aGk="), "{wrapped:?}");
        assert!(is_usable_clipboard_text("hello\nworld"));
        assert!(!is_usable_clipboard_text("   "));
        assert!(!is_usable_clipboard_text("null\0byte"));
        assert!(!is_usable_clipboard_text("bad\u{1}\u{2}\u{3}text"));
    }

    #[test]
    fn osc52_query_parsing_and_multiplexer_wrapping_round_trip() {
        assert_eq!(
            osc52_query_wrapped(false, false),
            "\x1b]52;c;?\x07".to_owned()
        );
        let tmux = osc52_query_wrapped(true, false);
        assert!(tmux.starts_with("\x1bPtmux;"));
        assert!(tmux.contains("\x1b\x1b]52;c;?"));
        let screen = osc52_query_wrapped(false, true);
        assert!(screen.starts_with("\x1bP\x1b]52;c;?"));
        assert_eq!(
            parse_osc52_clipboard_data("c;aGVsbG8=").as_deref(),
            Some("hello")
        );
        assert_eq!(
            parse_osc52_clipboard_data("p;aMOpbGxv").as_deref(),
            Some("héllo")
        );
        assert!(parse_osc52_clipboard_data("c;?").is_none());
        assert!(parse_osc52_clipboard_data("x;aGk=").is_none());
        let raw = b"prefix\x1b]52;c;aGVsbG8=\x07tail";
        assert_eq!(parse_osc52_response_bytes(raw).as_deref(), Some("hello"));
        let st = b"\x1b]52;c;aGVsbG8=\x1b\\";
        assert_eq!(parse_osc52_response_bytes(st).as_deref(), Some("hello"));
        assert_eq!(
            multiplexer_env(|key| (key == "TMUX").then(|| "1".to_owned())),
            (true, false)
        );
        assert!(force_osc52_env(|key| {
            (key == "HERMES_TUI_FORCE_OSC52").then(|| "1".to_owned())
        }));
        assert!(remote_shell_env(|key| {
            (key == "SSH_CONNECTION").then(|| "1 2 3 4".to_owned())
        }));
    }

    #[test]
    fn write_fallback_prefers_native_unless_forced_then_falls_back_to_osc52() {
        let outcome = write_text_with_fallback(
            "hi",
            false,
            |_| Ok(()),
            |_| panic!("osc52 must not run when native succeeds"),
        )
        .unwrap();
        assert_eq!(outcome, ClipboardWriteOutcome::Native);

        let outcome = write_text_with_fallback(
            "hi",
            false,
            |_| Err("no pbcopy".to_owned()),
            |text| {
                assert_eq!(text, "hi");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(outcome, ClipboardWriteOutcome::Osc52);

        let outcome = write_text_with_fallback(
            "hi",
            true,
            |_| panic!("native must be skipped when OSC52 is forced"),
            |text| {
                assert_eq!(text, "hi");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(outcome, ClipboardWriteOutcome::Osc52);

        let error = write_text_with_fallback(
            "hi",
            false,
            |_| Err("no pbcopy".to_owned()),
            |_| Err("no tty".to_owned()),
        )
        .unwrap_err();
        assert!(error.contains("no pbcopy") && error.contains("no tty"));
    }

    #[test]
    fn platform_read_and_write_ladders_are_ordered() {
        let mac = candidates("macos", false, false);
        assert_eq!(mac[0].program, "pbcopy");
        let linux = candidates("linux", true, false);
        assert_eq!(linux[0].program, "wl-copy");
        assert_eq!(linux[1].program, "xclip");
        let wsl = candidates("linux", true, true);
        assert_eq!(wsl[0].program, "powershell.exe");

        let read_mac = read_candidates("macos", false, false);
        assert_eq!(read_mac[0].program, "pbpaste");
        let read_linux = read_candidates("linux", true, true);
        assert_eq!(read_linux[0].program, "powershell.exe");
        assert_eq!(read_linux[1].program, "wl-paste");
        assert_eq!(read_linux[2].program, "xclip");
    }
}
