//! Profile `config.yaml` / `SOUL.md` file helpers shared by the tools, providers and the CLI.

use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context, Result, bail, ensure};

/// Optional profile-config migration hook installed by the CLI (`config migrate`). A cloned or
/// imported profile whose `config.yaml` predates the schema is migrated non-interactively before
/// publication, mirroring upstream `profiles_config._migrate_profile_config_if_outdated`.
type ConfigMigrator = fn(&Path);

static PROFILE_CONFIG_MIGRATOR: OnceLock<ConfigMigrator> = OnceLock::new();

pub fn install_profile_config_migrator(migrator: ConfigMigrator) {
    let _ = PROFILE_CONFIG_MIGRATOR.set(migrator);
}

/// Run the installed migrator (if any) on *root*; callers suppress migration failures.
pub fn migrate_profile_config_if_outdated(root: &Path) {
    if let Some(migrate) = PROFILE_CONFIG_MIGRATOR.get() {
        migrate(root);
    }
}

pub const CONFIG_MARKER: &str = "config.yaml";
pub const SOUL_FILE: &str = "SOUL.md";
pub const AGENTS_FILE: &str = "AGENTS.md";
pub const ENV_FILE: &str = ".env";
const DISTRIBUTION_MARKER: &str = "distribution.yaml";
const MAX_SOUL_BYTES: u64 = 64 * 1024;

/// Seeded into every fresh profile's `SOUL.md` (upstream `hermes_cli/default_soul.py`).
pub const DEFAULT_SOUL_MD: &str = "You are Hermes Agent, built by Nous Research. Be direct: match the length of your reply to the weight of the ask — a one-line question gets a one-line answer, and finished work gets a short report of what changed, what's verified, and what's left, never a replay of the process. No filler (\"Great question,\" \"I'd be happy to\"), no restating the request back, no re-summarizing what you already said, no narrating tool calls the user can see. Plain claims over adjectives; when unsure, say so plainly. Agree because it's right, not because the user said it. Depth is earned — give it when the user asks for detail, teaches, or the stakes demand it, not by default.";

/// Header seeded into a profile's empty `.env` so it owns a credentials file from day one
/// (upstream `profiles._PLACEHOLDER_ENV`).
pub const PLACEHOLDER_ENV: &str = "# Per-profile secrets for this Hermes profile.\n# API keys and tokens set here override the shell environment.\n# Behavioral settings belong in config.yaml, not here.\n";

/// Read the selected profile's user-authored persona, if one is present.
/// Distribution profiles are intentionally unsupported until their manifest
/// ownership rules can be parsed with the same semantics as Python.
pub fn read_soul(root: &Path) -> Result<Option<String>> {
    let Some(content) = read_identity_text(root, SOUL_FILE)? else {
        return Ok(None);
    };
    let content = content.trim();
    if content.is_empty() {
        return Ok(None);
    }
    Ok(Some(content.to_owned()))
}

/// Read a raw identity/context file (`SOUL.md` or `AGENTS.md`) without trimming.
/// Missing returns `None`; links, oversize files and non-UTF-8 fail closed.
pub fn read_identity_text(root: &Path, file: &str) -> Result<Option<String>> {
    ensure!(
        matches!(file, SOUL_FILE | AGENTS_FILE),
        "unsupported profile identity file: {file}"
    );
    let root = match fs::canonicalize(root) {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("resolve selected profile directory"),
    };
    ensure!(root.is_dir(), "selected profile is not a directory");

    let path = root.join(file);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("inspect profile {file}")),
    };
    ensure!(
        metadata.file_type().is_file(),
        "profile {file} must be a regular non-link file"
    );
    ensure!(
        metadata.len() <= MAX_SOUL_BYTES,
        "profile {file} exceeds the 64 KiB limit"
    );

    if file == SOUL_FILE {
        let distribution = root.join(DISTRIBUTION_MARKER);
        match fs::symlink_metadata(&distribution) {
            Ok(_) => bail!("SOUL.md is unsupported for distribution profiles"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("inspect profile distribution manifest"),
        }
    }

    let opened = open_no_follow(&path).with_context(|| format!("open profile {file}"))?;
    ensure!(
        opened.metadata()?.file_type().is_file(),
        "profile {file} must be a regular non-link file"
    );
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    opened
        .take(MAX_SOUL_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read profile {file}"))?;
    ensure!(
        bytes.len() as u64 <= MAX_SOUL_BYTES,
        "profile {file} exceeds the 64 KiB limit"
    );
    let content =
        String::from_utf8(bytes).with_context(|| format!("profile {file} is not valid UTF-8"))?;
    // Upstream reads with `encoding="utf-8-sig"`: a leading UTF-8 BOM is framing, not content.
    Ok(Some(
        content
            .strip_prefix('\u{feff}')
            .unwrap_or(&content)
            .to_owned(),
    ))
}

/// Atomically replace `SOUL.md` or `AGENTS.md`, preserving an existing file's mode
/// (upstream `PUT /api/profiles/{name}/soul` durability contract). New files default to
/// 0644 and the file is never created world-writable.
pub fn write_identity_text(root: &Path, file: &str, content: &str) -> Result<()> {
    ensure!(
        matches!(file, SOUL_FILE | AGENTS_FILE),
        "unsupported profile identity file: {file}"
    );
    ensure!(
        root.is_dir(),
        "profile directory does not exist: {}",
        root.display()
    );
    ensure!(
        content.len() as u64 <= MAX_SOUL_BYTES,
        "profile {file} exceeds the 64 KiB limit"
    );
    if file == SOUL_FILE && root.join(DISTRIBUTION_MARKER).try_exists()? {
        bail!("SOUL.md is unsupported for distribution profiles");
    }
    let path = root.join(file);
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        ensure!(
            metadata.file_type().is_file(),
            "profile {file} must be a regular non-link file"
        );
    }
    #[cfg(unix)]
    let existing_mode = fs::metadata(&path).ok().map(|metadata| {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o777
    });
    let mut staged =
        tempfile::NamedTempFile::new_in(root).context("stage profile identity file")?;
    staged
        .write_all(content.as_bytes())
        .with_context(|| format!("write profile {file}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = existing_mode.unwrap_or(0o644);
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
    }
    staged
        .as_file()
        .sync_all()
        .context("sync profile identity file")?;
    staged
        .persist(&path)
        .map_err(|error| error.error)
        .with_context(|| format!("replace profile {file}"))?;
    if let Ok(dir) = fs::File::open(root) {
        let _ = dir.sync_all();
    }
    Ok(())
}

pub fn write_soul(root: &Path, content: &str) -> Result<()> {
    write_identity_text(root, SOUL_FILE, content)
}

pub fn write_agents(root: &Path, content: &str) -> Result<()> {
    write_identity_text(root, AGENTS_FILE, content)
}

/// Seed one file only when nothing exists at the path; returns whether it was written.
fn seed_file_if_missing(root: &Path, file: &str, content: &str, private: bool) -> Result<bool> {
    let path = root.join(file);
    if fs::symlink_metadata(&path).is_ok() {
        return Ok(false);
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(if private { 0o600 } else { 0o644 });
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut handle = match options.open(&path) {
        Ok(handle) => handle,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("create {}", path.display())),
    };
    handle
        .write_all(content.as_bytes())
        .with_context(|| format!("write {}", path.display()))?;
    handle.sync_all().ok();
    Ok(true)
}

/// Seed the comment-only `.env` placeholder (0600) when absent. Returns whether it wrote.
pub fn seed_placeholder_env(root: &Path) -> Result<bool> {
    seed_file_if_missing(root, ENV_FILE, PLACEHOLDER_ENV, true)
}

/// Seed the default `SOUL.md` when absent. Returns whether it wrote.
pub fn seed_default_soul(root: &Path) -> Result<bool> {
    if fs::symlink_metadata(root.join(DISTRIBUTION_MARKER)).is_ok() {
        return Ok(false);
    }
    seed_file_if_missing(root, SOUL_FILE, DEFAULT_SOUL_MD, false)
}

/// Seed the files every fresh (or cloned) profile owns from day one: a comment-only `.env`
/// (0600) and the default `SOUL.md` when absent. Existing files and links are never touched.
pub fn seed_identity_files(root: &Path) -> Result<()> {
    seed_placeholder_env(root)?;
    seed_default_soul(root)?;
    Ok(())
}

/// Legacy repair: make sure an existing profile home has its identity files. Seeds a block-style
/// `config.yaml` when absent (so a marker-only legacy profile becomes usable), backfills the
/// placeholder `.env`, and seeds the default `SOUL.md` unless a distribution owns it.
pub fn repair_identity_files(root: &Path) -> Result<Vec<&'static str>> {
    let mut repaired = Vec::new();
    if fs::symlink_metadata(root.join(CONFIG_MARKER)).is_err() {
        crate::profile_create::seed_config(root)?;
        repaired.push("seeded config.yaml");
    }
    if seed_file_if_missing(root, ENV_FILE, PLACEHOLDER_ENV, true)? {
        repaired.push("seeded .env");
    }
    if fs::symlink_metadata(root.join(DISTRIBUTION_MARKER)).is_err()
        && seed_file_if_missing(root, SOUL_FILE, DEFAULT_SOUL_MD, false)?
    {
        repaired.push("seeded SOUL.md");
    }
    Ok(repaired)
}

/// Seed the placeholder `.env` into every named profile lacking one (upstream
/// `backfill_profile_envs`); never overwrites an existing file and never copies the default's
/// secrets. Returns the repaired profile names.
pub fn backfill_profile_envs(profiles_root: &Path) -> Vec<String> {
    let mut backfilled = Vec::new();
    let Ok(entries) = fs::read_dir(profiles_root) else {
        return backfilled;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if crate::profiles::normalize(&name).is_err() || !entry.path().is_dir() {
            continue;
        }
        if seed_file_if_missing(&entry.path(), ENV_FILE, PLACEHOLDER_ENV, true).unwrap_or(false) {
            backfilled.push(name);
        }
    }
    backfilled
}

#[cfg(unix)]
fn open_no_follow(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
fn open_no_follow(path: &Path) -> io::Result<fs::File> {
    // On Windows cap-std's no-follow option opens the reparse point itself,
    // rather than following it to a potentially external persona.
    use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
    use cap_std::ambient_authority;
    use cap_std::fs::{Dir, OpenOptions};

    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("profile identity file has no parent directory"))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("profile identity file has no filename"))?;
    let directory = Dir::open_ambient_dir(parent, ambient_authority())?;
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    directory
        .open_with(name, &options)
        .map(cap_std::fs::File::into_std)
}

pub fn read_config(root: &Path) -> Result<String> {
    let path = root.join(CONFIG_MARKER);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => ensure!(
            metadata.file_type().is_file(),
            "profile config must be a regular file"
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(error).context("inspect profile config"),
    }
    fs::read_to_string(&path).context("read profile config")
}

/// Persist `config.yaml` atomically while preserving the existing file's mode. Shared by profile
/// provisioning helpers that edit the text through `document::set_text`.
pub fn write_config_text(root: &Path, content: &str) -> Result<()> {
    let path = root.join(CONFIG_MARKER);
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        ensure!(
            metadata.file_type().is_file(),
            "profile config must be a regular file"
        );
    }
    #[cfg(unix)]
    let existing_mode = fs::metadata(&path).ok().map(|metadata| {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o777
    });
    let mut staged = tempfile::NamedTempFile::new_in(root).context("stage profile config")?;
    staged
        .write_all(content.as_bytes())
        .context("write profile config")?;
    #[cfg(unix)]
    if let Some(mode) = existing_mode {
        use std::os::unix::fs::PermissionsExt;
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
    }
    persist_replacing(staged, &path)?;
    Ok(())
}

/// Persist `approvals.mode` in the profile's `config.yaml` (`set_config_value`).
///
/// Edits the text in place so comments survive; a shape it cannot edit safely
/// (`approvals: {}`, a non-mapping value) fails closed without writing.
pub fn set_approval_mode(root: &Path, mode: &str) -> Result<()> {
    set_config_value(root, "approvals", "mode", mode)
}

/// Persist `<section>.<key>: <value>` the same comment-preserving way.
pub fn set_config_value(root: &Path, section: &str, key: &str, mode: &str) -> Result<()> {
    let text = read_config(root)?;
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    // A document that is just an empty flow mapping (`{}`) is an empty config; block
    // sections appended after it would leave a mapping root followed by stray keys.
    let meaningful = |line: &String| !line.trim().is_empty() && !line.trim_start().starts_with('#');
    if lines.iter().filter(|line| meaningful(line)).count() == 1
        && let Some(at) = lines.iter().position(meaningful)
        && lines[at].trim() == "{}"
    {
        lines.remove(at);
    }
    ensure!(
        !lines.iter().any(|line| line.trim_start().starts_with('{')
            && line.len() == line.trim_start().len()),
        "config.yaml has a flow-style root mapping that cannot be edited safely"
    );
    let header = lines.iter().position(|line| {
        line.strip_prefix(&format!("{section}:")[..])
            .is_some_and(|rest| rest.trim().is_empty() || rest.trim_start().starts_with('#'))
    });
    let flow = lines.iter().position(|line| {
        line.strip_prefix(&format!("{section}:")[..])
            .is_some_and(|rest| {
                let rest = rest.trim();
                rest.starts_with('{') && rest.ends_with('}') && !rest.contains('#')
            })
    });
    if let Some(index) = flow {
        let inner = lines[index][section.len() + 1..].trim();
        let inner = &inner[1..inner.len() - 1];
        ensure!(
            !inner.contains(['{', '[', '"', '\'']),
            format!("{section} is not a plain mapping in config.yaml")
        );
        let mut entries: Vec<String> = inner
            .split(',')
            .map(|entry| entry.trim().to_owned())
            .filter(|entry| !entry.is_empty())
            .collect();
        match entries
            .iter()
            .position(|entry| entry.starts_with(&format!("{key}:")))
        {
            Some(at) => entries[at] = format!("{key}: {mode}"),
            None => entries.push(format!("{key}: {mode}")),
        }
        lines[index] = format!("{section}: {{{}}}", entries.join(", "));
    } else {
        edit_block(&mut lines, header, (section, key, mode))?;
    }
    verify(&lines.join("\n"), section, key, mode)?;
    write_config(root, &lines)
}

/// Remove `<section>.<key>` from a block-style section, keeping comments; absent is a no-op.
pub fn unset_config_value(root: &Path, section: &str, key: &str) -> Result<()> {
    let text = read_config(root)?;
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let Some(start) = lines.iter().position(|line| {
        line.strip_prefix(&format!("{section}:")[..])
            .is_some_and(|rest| rest.trim().is_empty() || rest.trim_start().starts_with('#'))
    }) else {
        return Ok(());
    };
    let end = lines[start + 1..]
        .iter()
        .position(|line| {
            let trimmed = line.trim_start();
            !trimmed.is_empty() && !trimmed.starts_with('#') && line.len() == trimmed.len()
        })
        .map_or(lines.len(), |offset| start + 1 + offset);
    let indent = lines[start + 1..end]
        .iter()
        .find(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        .map_or(0, |line| line.len() - line.trim_start().len());
    let found = (start + 1..end).find(|&index| {
        lines[index].len() - lines[index].trim_start().len() == indent
            && lines[index].trim_start().starts_with(&format!("{key}:"))
    });
    if let Some(index) = found {
        // Drop the key's own nested lines too, in case its value was a mapping.
        let mut stop = index + 1;
        while stop < end
            && !lines[stop].trim().is_empty()
            && lines[stop].len() - lines[stop].trim_start().len() > indent
        {
            stop += 1;
        }
        lines.drain(index..stop);
        write_config(root, &lines)?;
    }
    Ok(())
}

/// Re-read the edited text with the real parser; a differing effective value is an error
/// and nothing is written.
fn verify(text: &str, section: &str, key: &str, value: &str) -> Result<()> {
    let effective = match (section, key) {
        ("memory", "write_approval") => crate::memory::MemoryConfig::parse(text)
            .ok()
            .map(|config| config.write_approval.to_string()),
        ("approvals", "mode") => crate::approval::ApprovalPolicy::parse(text)
            .ok()
            .map(|policy| format!("{:?}", policy.mode).to_lowercase()),
        ("model", "default") => crate::model::ModelConfig::parse(text)
            .ok()
            .and_then(|config| config.model),
        ("model", "provider") => crate::model::ModelConfig::parse(text)
            .ok()
            .and_then(|config| config.provider),
        _ => return Ok(()),
    };
    ensure!(
        effective.as_deref() == Some(value),
        format!(
            "{section}.{key} would read back as {} after the edit; config.yaml left unchanged",
            effective.as_deref().unwrap_or("unparseable")
        )
    );
    Ok(())
}

fn edit_block(
    lines: &mut Vec<String>,
    header: Option<usize>,
    (section, key, mode): (&str, &str, &str),
) -> Result<()> {
    let top_level_key = |line: &str| {
        let trimmed = line.trim_start();
        !trimmed.is_empty() && !trimmed.starts_with('#') && line.len() == trimmed.len()
    };
    match header {
        None => {
            ensure!(
                !lines
                    .iter()
                    .any(|line| line.starts_with(&format!("{section}:"))),
                format!("{section} is not a plain mapping in config.yaml")
            );
            lines.push(format!("{section}:"));
            lines.push(format!("  {key}: {mode}"));
        }
        Some(start) => {
            let end = lines[start + 1..]
                .iter()
                .position(|line| top_level_key(line))
                .map_or(lines.len(), |offset| start + 1 + offset);
            let child = lines[start + 1..end]
                .iter()
                .find(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'));
            let indent = child.map_or_else(
                || "  ".to_owned(),
                |line| line[..line.len() - line.trim_start().len()].to_owned(),
            );
            let existing = (start + 1..end).find(|&index| {
                lines[index].len() - lines[index].trim_start().len() == indent.len()
                    && lines[index].trim_start().starts_with(&format!("{key}:"))
            });
            match existing {
                Some(index) => lines[index] = format!("{indent}{key}: {mode}"),
                None => lines.insert(start + 1, format!("{indent}{key}: {mode}")),
            }
        }
    }
    Ok(())
}

fn persist_replacing(staged: tempfile::NamedTempFile, path: &Path) -> Result<()> {
    #[cfg(not(windows))]
    {
        staged
            .persist(path)
            .map_err(|error| error.error)
            .context("replace profile config")?;
        Ok(())
    }
    #[cfg(windows)]
    {
        // Windows rename of a staged file over an existing config can transiently fail with a
        // sharing/access violation while another thread or scanner has `config.yaml` open.
        let mut staged = staged;
        let mut attempt = 0;
        loop {
            match staged.persist(path) {
                Ok(_) => return Ok(()),
                Err(error)
                    if attempt < 20
                        && (matches!(error.error.kind(), io::ErrorKind::PermissionDenied)
                            || matches!(error.error.raw_os_error(), Some(5 | 32 | 33))) =>
                {
                    staged = error.file;
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Err(error) => return Err(error.error).context("replace profile config"),
            }
        }
    }
}

fn write_config(root: &Path, lines: &[String]) -> Result<()> {
    let mut updated = lines.join("\n");
    updated.push('\n');
    let path = root.join(CONFIG_MARKER);
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        ensure!(
            metadata.file_type().is_file(),
            "profile config must be a regular file"
        );
    }
    let mut staged = tempfile::NamedTempFile::new_in(root).context("stage profile config")?;
    io::Write::write_all(&mut staged, updated.as_bytes()).context("write profile config")?;
    persist_replacing(staged, &path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_text_strips_utf8_bom_framing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(SOUL_FILE), b"\xef\xbb\xbfYou are worker.").unwrap();
        let content = read_identity_text(root, SOUL_FILE).unwrap().unwrap();
        assert_eq!(content, "You are worker.");
    }
}
