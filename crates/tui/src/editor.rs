//! `$VISUAL` / `$EDITOR` prompt composition helpers.
//!
//! Mirrors upstream `ui-tui/src/lib/editor.ts` and `openEditor` in
//! `useComposerState.ts`: resolve the editor argv from the environment, fall
//! back to PATH tools or `notepad.exe` on Windows, edit a temporary markdown
//! file, and remove the temporary directory even when the editor fails or the
//! user aborts.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const FALLBACK_EDITORS: &[&str] = &["editor", "nano", "pico", "vi", "emacs"];
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Resolve the editor invocation argv (without the file argument).
///
/// 1. `$VISUAL` / `$EDITOR`, whitespace-tokenized (`code --wait` works).
/// 2. On POSIX, the first fallback editor resolvable on `$PATH`.
/// 3. On Windows, `notepad.exe`.
/// 4. Literal `vi` as the last-resort POSIX floor.
pub fn resolve_editor(
    env: impl Fn(&str) -> Option<String>,
    is_executable: &dyn Fn(&Path) -> bool,
    platform: &str,
) -> Vec<String> {
    let explicit = env("VISUAL").or_else(|| env("EDITOR"));
    if let Some(explicit) = explicit.map(|value| value.trim().to_owned())
        && !explicit.is_empty()
    {
        return explicit.split_whitespace().map(str::to_owned).collect();
    }
    if platform == "windows" {
        return vec!["notepad.exe".to_owned()];
    }
    let dirs: Vec<PathBuf> = env("PATH")
        .map(|path| std::env::split_paths(&OsString::from(path)).collect())
        .unwrap_or_default();
    for name in FALLBACK_EDITORS {
        for dir in &dirs {
            let candidate = dir.join(name);
            if is_executable(&candidate) {
                return vec![candidate.to_string_lossy().into_owned()];
            }
        }
    }
    vec!["vi".to_owned()]
}

/// Host-platform name used by [`resolve_editor`].
pub fn platform_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else {
        "unix"
    }
}

pub fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    let is_file = metadata.is_file();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        is_file && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        is_file
    }
}

fn temp_edit_file() -> io::Result<(PathBuf, PathBuf)> {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("hermes-edit-{}-{counter}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok((dir.clone(), dir.join("prompt.md")))
}

/// Open `initial` in the resolved editor and return the edited text. `Ok(None)`
/// means the editor exited non-zero (cancelled); the temp directory is always
/// removed.
pub fn edit_text(initial: &str) -> Result<Option<String>, String> {
    let argv = resolve_editor(
        |key| std::env::var(key).ok(),
        &is_executable,
        platform_name(),
    );
    edit_text_with(initial, &argv, |argv, file| {
        let Some((program, args)) = argv.split_first() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no editor configured",
            ));
        };
        let status = std::process::Command::new(program)
            .args(args)
            .arg(file)
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .status()?;
        Ok(status.success())
    })
}

/// Testable core of [`edit_text`]: create a temp file with `initial`, invoke
/// `run(argv, file)` (returning whether the editor accepted), read the edited
/// file on success, and clean the temp directory in every path.
pub fn edit_text_with(
    initial: &str,
    argv: &[String],
    run: impl FnOnce(&[String], &Path) -> io::Result<bool>,
) -> Result<Option<String>, String> {
    let (dir, file) = temp_edit_file().map_err(|error| error.to_string())?;
    let result = (|| -> Result<Option<String>, String> {
        std::fs::write(&file, initial).map_err(|error| error.to_string())?;
        let success = run(argv, &file).map_err(|error| error.to_string())?;
        if !success {
            return Ok(None);
        }
        std::fs::read_to_string(&file)
            .map(Some)
            .map_err(|error| error.to_string())
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_resolution_prefers_visual_then_editor_then_path_then_platform() {
        let yes = |_path: &Path| true;
        let no = |_path: &Path| false;
        assert_eq!(
            resolve_editor(
                |key| match key {
                    "VISUAL" => Some("helix".to_owned()),
                    "EDITOR" => Some("vim".to_owned()),
                    _ => None,
                },
                &yes,
                "unix"
            ),
            vec!["helix"]
        );
        assert_eq!(
            resolve_editor(
                |key| match key {
                    "EDITOR" => Some("code --wait".to_owned()),
                    _ => None,
                },
                &yes,
                "unix"
            ),
            vec!["code", "--wait"]
        );
        assert_eq!(
            resolve_editor(|_| None, &yes, "windows"),
            vec!["notepad.exe"]
        );
        assert_eq!(resolve_editor(|_| None, &no, "unix"), vec!["vi"]);
        let found = resolve_editor(
            |key| (key == "PATH").then(|| "/opt/bin:/usr/bin".to_owned()),
            &|path| path == Path::new("/usr/bin/nano"),
            "unix",
        );
        if cfg!(windows) {
            // Host `split_paths` uses ';' on Windows, so the POSIX fixture is one segment.
            assert_eq!(found, vec!["vi"]);
        } else {
            assert_eq!(found, vec!["/usr/bin/nano"]);
        }
    }

    #[test]
    fn edit_text_writes_reads_and_cleans_up_the_temp_file() {
        let edited = edit_text_with("draft", &["fake".to_owned()], |_argv, file| {
            assert_eq!(std::fs::read_to_string(file).unwrap(), "draft");
            std::fs::write(file, "edited prompt").unwrap();
            Ok(true)
        })
        .unwrap();
        assert_eq!(edited.as_deref(), Some("edited prompt"));

        let mut seen: Option<PathBuf> = None;
        let cancelled = edit_text_with("draft", &["fake".to_owned()], |_argv, file| {
            seen = Some(file.to_path_buf());
            Ok(false)
        })
        .unwrap();
        assert!(cancelled.is_none());
        let seen = seen.unwrap();
        assert!(!seen.exists());
        assert!(!seen.parent().unwrap().exists());
    }
}
