//! `hermes checkpoints` — inspect and clear the profile's filesystem checkpoint store
//! (`agent/checkpoints/maintenance.py::store_status`, `clear_all`, `clear_legacy`).
//!
//! The store is a shared git repo under `<profile>/checkpoints/store` with per-project metadata in
//! `store/projects/*.json`; pre-v2 per-project shadow repos and `legacy-<ts>/` archives live beside
//! it. History-shrinking GC (`pruning.py` size cap) and the store lock remain recorded gaps.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;

const STORE_DIR: &str = "store";
const PROJECTS_DIR: &str = "projects";
const LEGACY_PREFIX: &str = "legacy-";
const REFS_PREFIX: &str = "refs/hermes";

pub(crate) fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut size = bytes as f64;
    for unit in ["KB", "MB", "GB"] {
        size /= 1024.0;
        if size < 1024.0 {
            return format!("{size:.1} {unit}");
        }
    }
    format!("{:.1} TB", size / 1024.0)
}

fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_dir() && !metadata.is_symlink() {
            total += dir_size(&path);
        } else if metadata.is_file() {
            total += metadata.len();
        }
    }
    total
}

fn age(stamp: Option<f64>) -> String {
    let Some(stamp) = stamp else {
        return "—".to_owned();
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64());
    let seconds = now - stamp;
    if seconds < 0.0 {
        "now".to_owned()
    } else if seconds < 60.0 {
        format!("{}s ago", seconds as i64)
    } else if seconds < 3600.0 {
        format!("{}m ago", (seconds / 60.0) as i64)
    } else if seconds < 86_400.0 {
        format!("{}h ago", (seconds / 3600.0) as i64)
    } else {
        format!("{}d ago", (seconds / 86_400.0) as i64)
    }
}

fn commits(store: &Path, hash: &str) -> u64 {
    let output = git_store(
        store,
        &["rev-list", "--count", &format!("{REFS_PREFIX}/{hash}")],
    );
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().parse().ok())
        .flatten()
        .unwrap_or(0)
}

fn git_store(store: &Path, args: &[&str]) -> std::process::Output {
    let bare = store.join("HEAD").is_file() && !store.join(".git").is_dir();
    let mut command = std::process::Command::new("git");
    if bare {
        command.arg(format!("--git-dir={}", store.display()));
    } else {
        command.arg("-C").arg(store);
    }
    command
        .args(args)
        .output()
        .unwrap_or_else(|_| std::process::Output {
            status: std::process::ExitStatus::default(),
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
}

#[derive(Clone, Debug)]
struct Project {
    hash: String,
    workdir: String,
    exists: bool,
    last_touch: Option<f64>,
    commits: u64,
    parent_dev: Option<u64>,
    parent_ino: Option<u64>,
}

#[derive(Clone, Debug)]
struct PreV2 {
    path: PathBuf,
    workdir: Option<String>,
    exists: bool,
    marker_unreadable: bool,
}

#[derive(Clone, Debug)]
struct Archive {
    name: String,
    size: u64,
    mtime: f64,
}

fn mtime_of(path: &Path) -> f64 {
    path.metadata()
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// Integer metadata value; booleans and non-integers are ignored, as upstream.
fn int_field(meta: &Value, key: &str) -> Option<u64> {
    meta.get(key).and_then(Value::as_u64)
}

/// Registered projects under the store (upstream `_list_projects`), sorted by hash for stability.
fn list_projects(store: &Path) -> Vec<Project> {
    let Ok(entries) = fs::read_dir(store.join(PROJECTS_DIR)) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
            continue;
        };
        if !meta.is_object() {
            continue;
        }
        let hash = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_owned();
        let workdir = meta
            .get("workdir")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        rows.push(Project {
            exists: !workdir.is_empty() && Path::new(&workdir).exists(),
            commits: commits(store, &hash),
            last_touch: meta.get("last_touch").and_then(Value::as_f64),
            parent_dev: int_field(&meta, "workdir_parent_dev"),
            parent_ino: int_field(&meta, "workdir_parent_ino"),
            hash,
            workdir,
        });
    }
    rows.sort_by(|a, b| a.hash.cmp(&b.hash));
    rows
}

/// Pre-v2 per-project shadow repos directly under `base` (upstream `_pre_v2_shadow_repos`).
fn pre_v2_repos(base: &Path) -> Vec<PreV2> {
    let Ok(entries) = fs::read_dir(base) else {
        return Vec::new();
    };
    let mut repos = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .filter(|path| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            name != STORE_DIR && !name.starts_with(LEGACY_PREFIX) && path.join("HEAD").exists()
        })
        .map(|path| {
            let marker = path.join("HERMES_WORKDIR");
            let (workdir, marker_unreadable) = if marker.exists() {
                match fs::read_to_string(&marker) {
                    Ok(text) => (
                        Some(text.trim_start_matches('\u{feff}').trim().to_owned()),
                        false,
                    ),
                    Err(_) => (None, true),
                }
            } else {
                (None, false)
            };
            PreV2 {
                exists: workdir
                    .as_deref()
                    .is_some_and(|dir| !dir.is_empty() && Path::new(dir).exists()),
                path,
                workdir,
                marker_unreadable,
            }
        })
        .collect::<Vec<_>>();
    repos.sort_by(|a, b| a.path.cmp(&b.path));
    repos
}

fn legacy_archives(base: &Path) -> Vec<Archive> {
    let Ok(entries) = fs::read_dir(base) else {
        return Vec::new();
    };
    let mut archives = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(LEGACY_PREFIX))
        })
        .map(|path| Archive {
            name: path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_owned(),
            size: dir_size(&path),
            mtime: mtime_of(&path),
        })
        .collect::<Vec<_>>();
    archives.sort_by(|a, b| a.name.cmp(&b.name));
    archives
}

fn checkpoint_base(root: &Path) -> PathBuf {
    root.join("checkpoints")
}

fn print_archives(archives: &[Archive]) {
    for archive in archives {
        println!("  {:<40}  {:>10}", archive.name, format_bytes(archive.size));
    }
}

fn by_mtime_desc(archives: &[Archive]) -> Vec<Archive> {
    let mut sorted = archives.to_vec();
    sorted.sort_by(|a, b| {
        b.mtime
            .partial_cmp(&a.mtime)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    sorted
}

pub(crate) fn status(root: &Path, limit: usize) -> Result<()> {
    let base = checkpoint_base(root);
    let (store_size, legacy_size, total, mut projects, archives) = if base.exists() {
        let store = base.join(STORE_DIR);
        let projects = if store.join("HEAD").exists() {
            list_projects(&store)
        } else {
            Vec::new()
        };
        let archives = legacy_archives(&base);
        (
            dir_size(&store),
            archives.iter().map(|archive| archive.size).sum::<u64>(),
            dir_size(&base),
            projects,
            archives,
        )
    } else {
        (0, 0, 0, Vec::new(), Vec::new())
    };
    println!("Checkpoint base: {}", base.display());
    println!("Total size:      {}", format_bytes(total));
    println!("  store/         {}", format_bytes(store_size));
    println!("  legacy-*       {}", format_bytes(legacy_size));
    println!("Projects:        {}", projects.len());
    projects.sort_by(|a, b| {
        b.last_touch
            .unwrap_or(0.0)
            .partial_cmp(&a.last_touch.unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    if !projects.is_empty() {
        println!();
        println!(
            "  {:<60}  {:>7}  {:>12}  STATE",
            "WORKDIR", "COMMITS", "LAST TOUCH"
        );
        let limit = if limit == 0 { 20 } else { limit };
        for project in projects.iter().take(limit) {
            let workdir = if project.workdir.is_empty() {
                "(unknown)".to_owned()
            } else {
                project.workdir.clone()
            };
            let length = workdir.chars().count();
            let shown = if length > 60 {
                format!(
                    "\u{2026}{}",
                    workdir.chars().skip(length - 59).collect::<String>()
                )
            } else {
                workdir
            };
            println!(
                "  {shown:<60}  {:>7}  {:>12}  {}",
                project.commits,
                age(project.last_touch),
                if project.exists { "live" } else { "orphan" }
            );
        }
    }
    if !archives.is_empty() {
        println!();
        println!("Legacy archives ({}):", archives.len());
        print_archives(&by_mtime_desc(&archives));
        println!();
        println!("Clear with: hermes checkpoints clear-legacy");
    }
    Ok(())
}

fn confirm(prompt: &str) -> bool {
    use std::io::Write;
    print!("{prompt} [y/N]: ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    match std::io::stdin().read_line(&mut answer) {
        Ok(0) | Err(_) => {
            println!();
            false
        }
        Ok(_) => matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"),
    }
}

/// `--force` or an interactive yes; prints `Aborted.` otherwise.
fn confirmed(force: bool, prompt: &str) -> bool {
    if force || confirm(prompt) {
        return true;
    }
    println!("Aborted.");
    false
}

/// Delete a directory tree, clearing read-only bits first on Windows (git objects are read-only).
fn rmtree_force(path: &Path) -> std::io::Result<()> {
    if fs::remove_dir_all(path).is_ok() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        fn clear_readonly(path: &Path) {
            if let Ok(metadata) = fs::symlink_metadata(path) {
                let mut permissions = metadata.permissions();
                permissions.set_readonly(false);
                let _ = fs::set_permissions(path, permissions);
                if metadata.is_dir()
                    && let Ok(entries) = fs::read_dir(path)
                {
                    for entry in entries.flatten() {
                        clear_readonly(&entry.path());
                    }
                }
            }
        }
        clear_readonly(path);
    }
    fs::remove_dir_all(path)
}

/// True only when the workdir was positively observed to be removed (upstream
/// `_workdir_is_observably_gone`): the parent is present, is the directory recorded while the
/// project was live, and is populated or a live mount point. An unmounted volume never counts.
fn workdir_is_observably_gone(
    workdir: &str,
    parent_dev: Option<u64>,
    parent_ino: Option<u64>,
    require_parent_identity: bool,
) -> bool {
    if workdir.is_empty() {
        return false;
    }
    let path = Path::new(workdir);
    if path.exists() {
        return false;
    }
    let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return false;
    };
    if parent == path || !parent.is_dir() {
        return false;
    }
    if let (Some(device), Some(inode)) = (parent_dev, parent_ino) {
        match identity(parent) {
            Some((found_device, found_inode)) if (found_device, found_inode) == (device, inode) => {
            }
            _ => return false,
        }
    } else if require_parent_identity {
        return false;
    }
    match fs::read_dir(parent) {
        Ok(mut entries) => entries.next().is_some() || is_mount_point(parent),
        Err(_) => false,
    }
}

#[cfg(unix)]
fn identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn identity(_path: &Path) -> Option<(u64, u64)> {
    None
}

#[cfg(unix)]
fn is_mount_point(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Ok(own), Some(parent)) = (fs::metadata(path), path.parent()) else {
        return false;
    };
    fs::metadata(parent).is_ok_and(|parent| parent.dev() != own.dev())
}

#[cfg(not(unix))]
fn is_mount_point(_path: &Path) -> bool {
    false
}

pub(crate) fn prune(
    root: &Path,
    retention_days: i64,
    max_size_mb: i64,
    keep_orphans: bool,
    force: bool,
) -> Result<i32> {
    let base = checkpoint_base(root);
    let delete_orphans = !keep_orphans;
    let store = base.join(STORE_DIR);

    // Restricts orphan deletion to exactly the identities shown in the confirmation preview.
    let mut allowlist: Option<std::collections::HashSet<String>> = None;
    if delete_orphans && !force {
        let projects = if store.join("HEAD").exists() {
            list_projects(&store)
        } else {
            Vec::new()
        };
        let orphans = projects
            .iter()
            .filter(|project| !project.exists)
            .collect::<Vec<_>>();
        let pre_v2 = pre_v2_repos(&base)
            .into_iter()
            .filter(|repo| !repo.exists)
            .collect::<Vec<_>>();
        if !orphans.is_empty() || !pre_v2.is_empty() {
            println!(
                "This will permanently delete {} orphan checkpoint project(s) whose workdir is not currently reachable:",
                orphans.len() + pre_v2.len()
            );
            println!();
            for project in &orphans {
                println!(
                    "  {}  ({} commit(s))",
                    if project.workdir.is_empty() {
                        "(unknown)"
                    } else {
                        &project.workdir
                    },
                    project.commits
                );
            }
            for repo in &pre_v2 {
                println!(
                    "  {}  (pre-v2 shadow repo)",
                    repo.workdir
                        .as_deref()
                        .filter(|dir| !dir.is_empty())
                        .unwrap_or("(unknown)")
                );
            }
            println!();
            println!("A workdir can be unreachable because the project was deleted,");
            println!("or because an external volume / network share / VPN is down.");
            println!("Pass --keep-orphans to prune stale entries only.");
            if !confirm("Delete these orphan projects?") {
                println!("Aborted.");
                return Ok(1);
            }
        }
        // An empty preview binds an empty allowlist: a later rescan can never authorize orphans.
        let mut set = orphans
            .iter()
            .map(|project| project.hash.clone())
            .collect::<std::collections::HashSet<_>>();
        set.extend(pre_v2.iter().map(|repo| repo.path.display().to_string()));
        allowlist = Some(set);
    }

    println!("Pruning checkpoint store\u{2026}");
    println!("  retention_days:    {retention_days}");
    println!(
        "  delete_orphans:    {}",
        if delete_orphans { "True" } else { "False" }
    );
    println!("  max_total_size_mb: {max_size_mb}");
    println!();

    let mut scanned = 0usize;
    let mut deleted_orphan = 0usize;
    let mut deleted_stale = 0usize;
    let mut errors = 0usize;
    let mut bytes_freed = 0u64;

    if base.exists() {
        let size_before = dir_size(&base);
        let cutoff = if retention_days > 0 {
            now() - retention_days as f64 * 86_400.0
        } else {
            0.0
        };

        // Legacy archives older than the retention window.
        if retention_days > 0 {
            for archive in legacy_archives(&base) {
                if archive.mtime >= cutoff {
                    continue;
                }
                match rmtree_force(&base.join(&archive.name)) {
                    Ok(()) => {
                        bytes_freed += archive.size;
                        deleted_stale += 1;
                    }
                    Err(_) => errors += 1,
                }
            }
        }

        // Pre-v2 per-project shadow repos.
        for repo in pre_v2_repos(&base) {
            scanned += 1;
            let mut reason = None;
            if delete_orphans
                && !repo.marker_unreadable
                && repo
                    .workdir
                    .as_deref()
                    .is_none_or(|dir| workdir_is_observably_gone(dir, None, None, false))
                && allowlist
                    .as_ref()
                    .is_none_or(|set| set.contains(&repo.path.display().to_string()))
            {
                reason = Some("orphan");
            }
            if reason.is_none() && retention_days > 0 {
                let newest = newest_mtime(&repo.path);
                if newest > 0.0 && newest < cutoff {
                    reason = Some("stale");
                }
            }
            let Some(reason) = reason else {
                continue;
            };
            let size = dir_size(&repo.path);
            match rmtree_force(&repo.path) {
                Ok(()) => {
                    bytes_freed += size;
                    if reason == "orphan" {
                        deleted_orphan += 1;
                    } else {
                        deleted_stale += 1;
                    }
                }
                Err(_) => errors += 1,
            }
        }

        // v2 shared store: per-project ref pruning via metadata.
        if store.join("HEAD").exists() {
            for project in list_projects(&store) {
                scanned += 1;
                let mut reason = None;
                if delete_orphans
                    && (project.workdir.is_empty()
                        || workdir_is_observably_gone(
                            &project.workdir,
                            project.parent_dev,
                            project.parent_ino,
                            true,
                        ))
                    && allowlist
                        .as_ref()
                        .is_none_or(|set| set.contains(&project.hash))
                {
                    reason = Some("orphan");
                } else if retention_days > 0 {
                    let last_touch = project.last_touch.unwrap_or(0.0);
                    if last_touch > 0.0 && last_touch < cutoff {
                        reason = Some("stale");
                    }
                }
                let Some(reason) = reason else {
                    continue;
                };
                let ref_name = format!("{REFS_PREFIX}/{}", project.hash);
                if !git_store(&store, &["update-ref", "-d", &ref_name])
                    .status
                    .success()
                {
                    errors += 1;
                    break;
                }
                let _ = fs::remove_file(store.join("indexes").join(&project.hash));
                let _ = fs::remove_file(
                    store
                        .join(PROJECTS_DIR)
                        .join(format!("{}.json", project.hash)),
                );
                if reason == "orphan" {
                    deleted_orphan += 1;
                } else {
                    deleted_stale += 1;
                }
            }
        }
        bytes_freed = bytes_freed.max(size_before.saturating_sub(dir_size(&base)));
    }

    println!("Scanned:         {scanned}");
    println!("Deleted orphan:  {deleted_orphan}");
    println!("Deleted stale:   {deleted_stale}");
    println!("Errors:          {errors}");
    println!("Bytes reclaimed: {}", format_bytes(bytes_freed));
    Ok(0)
}

fn newest_mtime(path: &Path) -> f64 {
    let mut newest = 0.0f64;
    let Ok(entries) = fs::read_dir(path) else {
        return newest;
    };
    for entry in entries.flatten() {
        let child = entry.path();
        newest = newest.max(mtime_of(&child));
        if child.is_dir() && !child.is_symlink() {
            newest = newest.max(newest_mtime(&child));
        }
    }
    newest
}

pub(crate) fn clear(root: &Path, force: bool) -> Result<i32> {
    let base = checkpoint_base(root);
    let total = if base.exists() { dir_size(&base) } else { 0 };
    if total == 0 && !base.exists() {
        println!("Nothing to clear \u{2014} checkpoint base does not exist.");
        return Ok(0);
    }
    let store = base.join(STORE_DIR);
    let projects = if store.join("HEAD").exists() {
        list_projects(&store).len()
    } else {
        0
    };
    println!(
        "This will delete the ENTIRE checkpoint base at {}",
        base.display()
    );
    println!("  size:        {}", format_bytes(total));
    println!("  projects:    {projects}");
    println!("  legacy dirs: {}", legacy_archives(&base).len());
    println!();
    println!("All /rollback history for every working directory will be lost.");
    if !confirmed(force, "Proceed?") {
        return Ok(1);
    }
    if rmtree_force(&base).is_ok() {
        println!("Cleared. Reclaimed {}.", format_bytes(total));
        return Ok(0);
    }
    println!("Could not clear checkpoint base (see logs).");
    Ok(2)
}

pub(crate) fn clear_legacy(root: &Path, force: bool) -> Result<i32> {
    let base = checkpoint_base(root);
    let archives = legacy_archives(&base);
    if archives.is_empty() {
        println!("No legacy archives to clear.");
        return Ok(0);
    }
    let total = archives.iter().map(|archive| archive.size).sum::<u64>();
    println!(
        "Found {} legacy archive(s), total {}:",
        archives.len(),
        format_bytes(total)
    );
    print_archives(&archives);
    println!();
    println!("Legacy archives hold pre-v2 per-project shadow repos, moved aside");
    println!("during the single-store migration. Delete when you're confident");
    println!("you don't need the old /rollback history.");
    if !confirmed(force, "Delete all legacy archives?") {
        return Ok(1);
    }
    let mut freed = 0u64;
    let mut deleted = 0usize;
    let mut errors = 0usize;
    for archive in &archives {
        match rmtree_force(&base.join(&archive.name)) {
            Ok(()) => {
                freed += archive.size;
                deleted += 1;
            }
            Err(_) => errors += 1,
        }
    }
    println!(
        "Deleted {deleted} archive(s), reclaimed {}.",
        format_bytes(freed)
    );
    if errors > 0 {
        println!("Could not delete {errors} archive(s) (see logs).");
        return Ok(2);
    }
    Ok(0)
}
