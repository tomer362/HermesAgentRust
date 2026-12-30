//! `hermes sessions ...` subcommands.

use std::io::{self, BufRead, IsTerminal, Write as _};
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Subcommand;
use hermes_contracts::SessionId;
use hermes_sqlite::SqliteSession;

use crate::profiles::Profiles;
use crate::sessions_export::{self, ExportArgs};
use crate::sessions_filters::{FilterArgs, format_epoch, parse_duration_seconds};
use crate::{sessions_import, sessions_repair_prompts, sessions_retitle};

/// Bulk operations (archive/prune/pinned/export) scan every session the store lists; this is the
/// store listing's own hard ceiling, not a per-command cap.
pub(crate) const BULK_LIMIT: u32 = 100_000;

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
pub enum SessionsAction {
    /// Interactive session picker — browse, search, and resume sessions.
    Browse {
        /// Filter by source (cli, telegram, discord, etc.).
        #[arg(long)]
        source: Option<String>,
        /// Maximum number of sessions to load (default: 500).
        #[arg(long, default_value_t = 500)]
        limit: u32,
        /// Show every source and sessions with no messages.
        #[arg(long)]
        all: bool,
    },
    /// List human conversations by last activity without opening transcript content.
    List {
        /// Maximum number of sessions to print (1–200).
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Include automated and empty sessions.
        #[arg(long)]
        all: bool,
        /// Show only sessions from this source; includes empty sessions.
        #[arg(long)]
        source: Option<String>,
        /// Only sessions whose title contains this substring.
        #[arg(long)]
        title: Option<String>,
        /// Only sessions in one workspace (git repo root or cwd path/basename).
        #[arg(long)]
        workspace: Option<String>,
        /// Only sessions with at least this many messages.
        #[arg(long)]
        min_messages: Option<i64>,
        /// Only sessions with at most this many messages.
        #[arg(long)]
        max_messages: Option<i64>,
        /// Only sessions with at least this many total tokens (input + output).
        #[arg(long)]
        min_tokens: Option<i64>,
        /// Only sessions with at most this many total tokens (input + output).
        #[arg(long)]
        max_tokens: Option<i64>,
        /// Only sessions costing at least this many USD (actual or estimated).
        #[arg(long)]
        min_cost: Option<f64>,
        /// Only sessions costing at most this many USD (actual or estimated).
        #[arg(long)]
        max_cost: Option<f64>,
        /// Only sessions with at least this many tool calls.
        #[arg(long)]
        min_tool_calls: Option<i64>,
        /// Only sessions with at most this many tool calls.
        #[arg(long)]
        max_tool_calls: Option<i64>,
        /// Only sessions active within the last AGE ('5h', '2d') or after an ISO timestamp.
        #[arg(long)]
        newer_than: Option<String>,
        /// Only sessions started before TIME (duration ago or ISO timestamp).
        #[arg(long)]
        before: Option<String>,
        /// Only sessions started at/after TIME (duration ago or ISO timestamp).
        #[arg(long)]
        after: Option<String>,
        /// Only sessions with this end reason.
        #[arg(long)]
        end_reason: Option<String>,
        /// Only sessions whose working directory contains this path.
        #[arg(long)]
        cwd: Option<String>,
        /// Only sessions whose model contains this substring.
        #[arg(long)]
        model: Option<String>,
        /// Only sessions billed through this provider.
        #[arg(long)]
        provider: Option<String>,
        /// Only sessions from this user ID.
        #[arg(long)]
        user: Option<String>,
        /// Only sessions from this chat/channel ID.
        #[arg(long)]
        chat_id: Option<String>,
        /// Only sessions with this chat type.
        #[arg(long)]
        chat_type: Option<String>,
        /// Only sessions whose git branch contains this substring.
        #[arg(long)]
        branch: Option<String>,
    },
    /// Count sessions, messages, sources and database size without loading content.
    Stats,
    /// Make continuing sessions rebuild their system prompt on their next turn.
    RefreshPrompts {
        /// Refresh only this session (id or unique prefix).
        #[arg(long, value_name = "SESSION_ID")]
        session: Option<String>,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Delete one session and all its messages.
    Delete {
        /// Session ID or unique prefix to delete.
        session_id: String,
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Set or change a session's title.
    Rename {
        /// Session ID or unique prefix to rename.
        session_id: String,
        /// New title.
        #[arg(required = true, num_args = 1..)]
        title: Vec<String>,
    },
    /// Pin one or more sessions so they are kept and always listed.
    Pin {
        /// Session IDs or unique prefixes to pin.
        #[arg(required = true, num_args = 1..)]
        session_ids: Vec<String>,
    },
    /// Remove the pin from one or more sessions.
    Unpin {
        /// Session IDs or unique prefixes to unpin.
        #[arg(required = true, num_args = 1..)]
        session_ids: Vec<String>,
    },
    /// Bulk-archive (soft-hide) sessions matching filters; nothing is deleted.
    Archive {
        #[command(flatten)]
        filters: FilterArgs,
        /// Also archive never-ended sessions (accepted for upstream parity; every stored session
        /// is eligible because the Rust runtime does not record `ended_at`).
        #[arg(long)]
        include_open: bool,
    },
    /// Delete old sessions (filterable by time window, source, title, ...).
    Prune {
        #[command(flatten)]
        filters: FilterArgs,
        /// Also delete archived sessions (excluded by default).
        #[arg(long)]
        include_archived: bool,
        /// Also delete pinned sessions (excluded by default; pin is a keep flag).
        #[arg(long)]
        include_pinned: bool,
        /// Instead of ended sessions, delete rows that were opened and never used (no messages or
        /// title) and are older than AGE (default 30 days).
        #[arg(long)]
        never_active: bool,
        /// Accepted for upstream parity: the Rust CLI has no gateway owner to bypass.
        #[arg(long)]
        force: bool,
    },
    /// Convert the session store's journal mode offline.
    SetJournalMode {
        /// Target journal mode.
        #[arg(value_parser = ["delete", "wal"])]
        mode: String,
        /// Convert another SQLite store instead of the profile's session store.
        #[arg(long)]
        db: Option<PathBuf>,
        /// Proceed when the holder scan fails (the scan is not ported yet).
        #[arg(long)]
        force: bool,
    },
    /// Clear stale bare tool-call marker content from assistant rows.
    CleanMarkers {
        /// Only report the affected rows.
        #[arg(long)]
        dry_run: bool,
        /// Skip the VACUUM INTO backup.
        #[arg(long)]
        no_backup: bool,
    },
    /// Check and repair the session store.
    Repair {
        /// Only report the health check; never modify the store.
        #[arg(long)]
        check_only: bool,
        /// Skip the timestamped backup before a repair.
        #[arg(long)]
        no_backup: bool,
    },
    /// Re-title sessions whose auto-title came from a /skill's own text.
    RetitleSkills {
        /// Write the new titles (default: dry run).
        #[arg(long)]
        apply: bool,
        /// Maximum sessions to examine.
        #[arg(long, default_value_t = 200)]
        limit: u32,
    },
    /// Inspect a source session database for offline recovery.
    Recover {
        /// Source session database (or a preserved backup).
        #[arg(long)]
        source: PathBuf,
        /// New recovery database path (required unless --inspect-only).
        #[arg(long)]
        output: Option<PathBuf>,
        /// Only report canonical table readability; do not create an output database.
        #[arg(long)]
        inspect_only: bool,
        /// Existing directory for a disposable source copy (not used by inspect-only).
        #[arg(long)]
        work_dir: Option<PathBuf>,
        /// Rows committed per recovery batch.
        #[arg(long, default_value_t = 1000)]
        chunk_size: usize,
        /// Best-effort salvage across damaged row ranges (not ported).
        #[arg(long)]
        allow_partial: bool,
        /// JSON report path (defaults to stdout).
        #[arg(long)]
        report: Option<PathBuf>,
    },
    /// Report or clear stored system prompts degraded to a reduced-toolset build.
    RepairPrompts {
        /// Clear the verified prompts (default: report only).
        #[arg(long)]
        apply: bool,
        /// Machine-readable output; with --apply, apply without an interactive confirmation.
        #[arg(long)]
        json: bool,
        /// Destructive override: clear this session even when its stored prompt is healthy.
        session_id: Option<String>,
    },
    /// Optimize the search-index storage layout.
    OptimizeStorage {
        /// Rebuild the index but skip the final VACUUM.
        #[arg(long)]
        no_vacuum: bool,
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Reclaim space and refresh query planning in the session store.
    Optimize,
    /// List pinned sessions.
    Pinned {
        #[arg(long)]
        json: bool,
    },
    /// Import a Claude Code or Codex CLI session into the profile's store.
    Import {
        /// Which tool to import from (default: infer from the path or pick across both).
        #[arg(long = "from", value_parser = ["claude", "codex"])]
        from_source: Option<String>,
        /// Foreign session JSONL file (skips the picker).
        path: Option<String>,
    },
    /// Export sessions to JSONL, Markdown, QMD, HTML or a Claude Code trace.
    Export(ExportArgs),
}

/// `hermes sessions browse` / `hermes browse`: bounded numbered picker over stored sessions.
/// The upstream curses UI is not ported; the line-oriented picker mirrors upstream's fallback
/// prompt/error copy, supports `/text` filtering, prints the same leading
/// "Resuming session: <id>" line after a selection and leaves the relaunch to the caller.
pub(crate) fn pick_session_with_io(
    entries: &[hermes_sqlite::SessionListingEntry],
    input: &mut dyn BufRead,
    output: &mut dyn io::Write,
    tty: bool,
) -> io::Result<Option<String>> {
    if entries.is_empty() {
        writeln!(output, "No sessions found.")?;
        return Ok(None);
    }
    let mut visible: Vec<usize> = (0..entries.len()).collect();
    loop {
        writeln!(
            output,
            "\n  Browse sessions  (enter number to resume, q to cancel, /text to search)\n"
        )?;
        for (position, entry_index) in visible.iter().enumerate() {
            let entry = &entries[*entry_index];
            let label = entry
                .title
                .as_deref()
                .or(entry.preview.as_deref())
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .unwrap_or(&entry.session_id);
            let label: String = label.chars().take(50).collect();
            let label = label.escape_debug().to_string();
            let source: String = entry
                .source
                .as_deref()
                .unwrap_or("")
                .chars()
                .take(6)
                .collect();
            writeln!(
                output,
                "  {:>3}. {:<50}  {:>5}  {:<10}  {}",
                position + 1,
                label,
                entry.message_count,
                relative_time(entry.last_active),
                source.escape_debug()
            )?;
        }
        write!(output, "\n  Select [1-{}]: ", visible.len())?;
        output.flush()?;
        let mut line = String::new();
        let read = input.read_line(&mut line)?;
        if read == 0 {
            if tty {
                writeln!(output)?;
            }
            return Ok(None);
        }
        let answer = line.trim();
        if answer.is_empty()
            || matches!(answer.to_ascii_lowercase().as_str(), "q" | "quit" | "exit")
        {
            return Ok(None);
        }
        if let Some(query) = answer.strip_prefix('/') {
            let needle = query.trim().to_lowercase();
            if needle.is_empty() {
                visible = (0..entries.len()).collect();
                continue;
            }
            let matched: Vec<usize> = (0..entries.len())
                .filter(|index| {
                    let entry = &entries[*index];
                    [
                        entry.title.as_deref(),
                        entry.preview.as_deref(),
                        Some(entry.session_id.as_str()),
                        entry.source.as_deref(),
                        entry.workspace.as_deref(),
                    ]
                    .into_iter()
                    .flatten()
                    .any(|text| text.to_lowercase().contains(&needle))
                })
                .collect();
            if matched.is_empty() {
                writeln!(output, "  No sessions match '{}'.", query.trim())?;
            } else {
                visible = matched;
            }
            continue;
        }
        match answer.parse::<usize>() {
            Ok(number) if (1..=visible.len()).contains(&number) => {
                return Ok(Some(entries[visible[number - 1]].session_id.clone()));
            }
            Ok(_) => writeln!(
                output,
                "  Invalid selection. Enter 1-{} or q to cancel.",
                visible.len()
            )?,
            Err(_) => writeln!(output, "  Invalid input. Enter a number or q to cancel.")?,
        }
    }
}

pub async fn browse(
    profiles: &Profiles,
    profile: Option<&str>,
    source: Option<String>,
    limit: u32,
    all: bool,
) -> Result<()> {
    let root = profiles.select(profile)?;
    let filters = hermes_sqlite::SessionFilters {
        limit,
        show_all: all,
        source,
        ..Default::default()
    };
    let entries =
        tokio::task::spawn_blocking(move || hermes_sqlite::list_sessions(&root, &filters))
            .await?
            .map_err(anyhow::Error::from_boxed)
            .context("list profile sessions")?;
    if entries.is_empty() {
        println!("No sessions found.");
        return Ok(());
    }
    let stdin = io::stdin();
    let tty = stdin.is_terminal();
    let stdout = io::stdout();
    let selected = {
        let mut input = stdin.lock();
        let mut output = stdout.lock();
        pick_session_with_io(&entries, &mut input, &mut output, tty)?
    };
    match selected {
        Some(session_id) => {
            println!("Resuming session: {session_id}");
            println!("Run: hermes chat --resume {session_id}");
        }
        None => println!("Cancelled."),
    }
    Ok(())
}

fn default_sessions_action(tty: bool) -> SessionsAction {
    if tty {
        SessionsAction::Browse {
            source: None,
            limit: 500,
            all: false,
        }
    } else {
        SessionsAction::List {
            limit: 20,
            all: false,
            source: None,
            title: None,
            workspace: None,
            min_messages: None,
            max_messages: None,
            min_tokens: None,
            max_tokens: None,
            min_cost: None,
            max_cost: None,
            min_tool_calls: None,
            max_tool_calls: None,
            newer_than: None,
            before: None,
            after: None,
            end_reason: None,
            cwd: None,
            model: None,
            provider: None,
            user: None,
            chat_id: None,
            chat_type: None,
            branch: None,
        }
    }
}

pub async fn run(
    profiles: &Profiles,
    profile: Option<&str>,
    action: Option<SessionsAction>,
) -> Result<()> {
    let action = action.unwrap_or_else(|| {
        default_sessions_action(io::stdin().is_terminal() && io::stdout().is_terminal())
    });
    match action {
        SessionsAction::Browse { source, limit, all } => {
            browse(profiles, profile, source, limit, all).await?;
        }
        SessionsAction::RefreshPrompts { session, json } => {
            let root = profiles.select(profile)?;
            if !crate::refresh_prompts::run(&root, session, json).await? {
                std::process::exit(1);
            }
        }
        SessionsAction::List {
            limit,
            all,
            source,
            title,
            workspace,
            min_messages,
            max_messages,
            min_tokens,
            max_tokens,
            min_cost,
            max_cost,
            min_tool_calls,
            max_tool_calls,
            newer_than,
            before,
            after,
            end_reason,
            cwd,
            model,
            provider,
            user,
            chat_id,
            chat_type,
            branch,
        } => {
            anyhow::ensure!(limit <= 200, "--limit must be between 0 and 200");
            let root = profiles.select(profile)?;
            let parse_time = |value: &str| -> Result<f64> {
                crate::sessions_filters::parse_point_in_time(value, "--newer-than")
            };
            let has_workspace_filter = workspace
                .as_deref()
                .is_some_and(|workspace| !workspace.trim().is_empty());
            let filters = hermes_sqlite::SessionFilters {
                limit,
                show_all: all,
                source,
                title,
                workspace,
                min_messages,
                max_messages,
                min_tokens,
                max_tokens,
                min_cost,
                max_cost,
                min_tool_calls,
                max_tool_calls,
                newer_than: newer_than.as_deref().map(parse_time).transpose()?,
                before: before.as_deref().map(parse_time).transpose()?,
                after: after.as_deref().map(parse_time).transpose()?,
                end_reason,
                cwd,
                model,
                provider,
                user,
                chat_id,
                chat_type,
                branch,
                include_archived: false,
                include_hidden: false,
            };
            let entries =
                tokio::task::spawn_blocking(move || hermes_sqlite::list_sessions(&root, &filters))
                    .await?
                    .map_err(anyhow::Error::from_boxed)
                    .context("list profile sessions")?;
            if entries.is_empty() {
                println!("No sessions found.");
            } else {
                let has_workspace =
                    has_workspace_filter || entries.iter().any(|entry| entry.workspace.is_some());
                if has_workspace {
                    println!(
                        "{:<34} {:>7}  {:<12} {:<13} {:<16} Title",
                        "ID", "Messages", "Source", "Last Active", "Workspace"
                    );
                    println!("{}", "─".repeat(126));
                } else {
                    println!(
                        "{:<34} {:>7}  {:<12} {:<13} Title",
                        "ID", "Messages", "Source", "Last Active"
                    );
                    println!("{}", "─".repeat(110));
                }
                for entry in entries {
                    let id = entry.session_id.escape_debug().to_string();
                    let source = entry
                        .source
                        .as_deref()
                        .unwrap_or("—")
                        .escape_debug()
                        .to_string();
                    let label = entry
                        .title
                        .as_deref()
                        .or(entry.preview.as_deref())
                        .unwrap_or("—");
                    let title = label
                        .chars()
                        .take(48)
                        .collect::<String>()
                        .escape_debug()
                        .to_string();
                    let last_active = relative_time(entry.last_active);
                    if has_workspace {
                        let workspace = entry
                            .workspace
                            .as_deref()
                            .map(|workspace| {
                                workspace
                                    .trim_end_matches(['/', '\\'])
                                    .rsplit(['/', '\\'])
                                    .next()
                                    .unwrap_or(workspace)
                            })
                            .unwrap_or("—");
                        let workspace = workspace.chars().take(16).collect::<String>();
                        println!(
                            "{:<34} {:>7}  {:<12} {:<13} {:<16} {}",
                            id, entry.message_count, source, last_active, workspace, title
                        );
                    } else {
                        println!(
                            "{:<34} {:>7}  {:<12} {:<13} {}",
                            id, entry.message_count, source, last_active, title
                        );
                    }
                }
            }
        }
        SessionsAction::Delete { session_id, yes } => {
            let root = profiles.select(profile)?;
            let Some(resolved) = resolve_session(&root, &session_id).await? else {
                std::process::exit(not_found(&session_id));
            };
            let id: SessionId = resolved.parse().context("parse session id")?;
            let session = SqliteSession::open(root.clone(), id, true)
                .await
                .map_err(anyhow::Error::from_boxed)
                .context("open session")?;
            let pinned = session.pinned().await.map_err(anyhow::Error::from_boxed)?;
            let note = if pinned {
                " (this session is PINNED)"
            } else {
                ""
            };
            if !yes {
                if let Some(code) = confirm_or_exit_code(
                    &format!("Delete session '{resolved}'{note} and all its messages? [y/N] "),
                    "Cancelled.",
                    Some("--yes"),
                )? {
                    std::process::exit(code);
                }
            } else if pinned {
                println!("Warning: deleting a pinned session '{resolved}'.");
            }
            session.delete().await.map_err(anyhow::Error::from_boxed)?;
            println!("Deleted session '{resolved}'.");
        }
        SessionsAction::Rename { session_id, title } => {
            let root = profiles.select(profile)?;
            let Some(resolved) = resolve_session(&root, &session_id).await? else {
                std::process::exit(not_found(&session_id));
            };
            let title = title.join(" ");
            // Empty titles render as "—" and newlines corrupt the `list` table.
            if title.trim().is_empty() {
                println!("Error: title cannot be empty or whitespace-only.");
                std::process::exit(1);
            }
            if title.contains(['\n', '\r']) {
                println!("Error: title cannot contain newlines.");
                std::process::exit(1);
            }
            let title = match sanitize_title(&title) {
                Ok(title) => title,
                Err(message) => {
                    println!("Error: {message}");
                    std::process::exit(1);
                }
            };
            let id: SessionId = resolved.parse().context("parse session id")?;
            let session = SqliteSession::open(root.clone(), id, true)
                .await
                .map_err(anyhow::Error::from_boxed)
                .context("open session")?;
            if let Some(owner) = session
                .set_title(title.clone())
                .await
                .map_err(anyhow::Error::from_boxed)?
            {
                println!("Error: Title '{title}' is already in use by session {owner}");
                std::process::exit(1);
            }
            println!("Session '{resolved}' renamed to: {title}");
        }
        SessionsAction::Pin { session_ids } => {
            if pin_sessions(&profiles.select(profile)?, session_ids, true).await? > 0 {
                std::process::exit(1);
            }
        }
        SessionsAction::Unpin { session_ids } => {
            if pin_sessions(&profiles.select(profile)?, session_ids, false).await? > 0 {
                std::process::exit(1);
            }
        }
        SessionsAction::Archive {
            filters,
            include_open: _,
        } => {
            let root = profiles.select(profile)?;
            let code = prune_or_archive(&root, &filters, Action::Archive, false, false).await?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        SessionsAction::Prune {
            filters,
            include_archived,
            include_pinned,
            never_active,
            force: _,
        } => {
            let root = profiles.select(profile)?;
            let code = if never_active {
                prune_never_active(&root, &filters).await?
            } else {
                prune_or_archive(
                    &root,
                    &filters,
                    Action::Prune,
                    include_archived,
                    include_pinned,
                )
                .await?
            };
            if code != 0 {
                std::process::exit(code);
            }
        }
        SessionsAction::SetJournalMode { mode, db, force } => {
            let root = profiles.select(profile)?;
            let path = db.unwrap_or_else(|| root.join("sessions.sqlite3"));
            if force {
                println!(
                    "Note: the full holder scan is not ported; --force skips the sidecar check."
                );
            }
            let actual = tokio::task::spawn_blocking(move || {
                hermes_sqlite::set_journal_mode(&path, &mode, force)
            })
            .await?
            .map_err(anyhow::Error::from_boxed)
            .context("convert journal mode")?;
            println!("Journal mode: {actual}");
        }
        SessionsAction::CleanMarkers { dry_run, no_backup } => {
            let root = profiles.select(profile)?;
            let report = tokio::task::spawn_blocking(move || {
                hermes_sqlite::clean_stale_tool_call_markers(&root, dry_run, !no_backup)
            })
            .await?
            .map_err(anyhow::Error::from_boxed)
            .context("clean stale tool-call markers")?;
            if report.rows_affected == 0 {
                println!("No affected rows found — nothing to clean.");
            } else if report.dry_run {
                println!(
                    "Would clear {} row(s): ids {:?}",
                    report.rows_affected, report.row_ids
                );
            } else {
                if let Some(path) = &report.backup_path {
                    println!("  backup: {path}");
                }
                println!("Cleared {} row(s).", report.rows_affected);
            }
        }
        SessionsAction::Repair {
            check_only,
            no_backup,
        } => {
            let root = profiles.select(profile)?;
            let path = resolve_parent(root.join("sessions.sqlite3"));
            if !path.is_file() {
                println!(
                    "No session database at {} (nothing to repair).",
                    path.display()
                );
                return Ok(());
            }
            let check_path = path.clone();
            let health = tokio::task::spawn_blocking(move || {
                hermes_sqlite::session_store_health(&check_path)
            })
            .await?
            .map_err(anyhow::Error::from_boxed)
            .context("check session store health")?;
            match health {
                None => println!("✓ {} opens cleanly — no repair needed.", path.display()),
                Some(reason) => {
                    println!("✗ {} does not open cleanly: {reason}", path.display());
                    if check_only {
                        std::process::exit(1);
                    }
                    let backup = if no_backup {
                        None
                    } else {
                        let stamp = chrono::Local::now().format("%Y%m%d%H%M%S");
                        let backup = path.with_file_name(format!("sessions.sqlite3.bak-{stamp}"));
                        std::fs::copy(&path, &backup)
                            .with_context(|| format!("back up {}", path.display()))?;
                        for suffix in ["-wal", "-shm", "-journal"] {
                            let sidecar =
                                std::path::PathBuf::from(format!("{}{suffix}", path.display()));
                            if sidecar.is_file() {
                                std::fs::copy(
                                    &sidecar,
                                    std::path::PathBuf::from(format!(
                                        "{}{suffix}",
                                        backup.display()
                                    )),
                                )?;
                            }
                        }
                        Some(backup)
                    };

                    let initialize_path = path.clone();
                    let initialized = tokio::task::spawn_blocking(move || {
                        hermes_sqlite::initialize_session_store(&initialize_path)
                    })
                    .await?
                    .is_ok();
                    if initialized {
                        let health_path = path.clone();
                        let health = tokio::task::spawn_blocking(move || {
                            hermes_sqlite::session_store_health(&health_path)
                        })
                        .await?
                        .map_err(anyhow::Error::from_boxed)
                        .context("check repaired session store health")?;
                        if health.is_none() {
                            println!("✓ Repaired the session-store schema.");
                            if let Some(backup) = &backup {
                                println!("  backup: {}", backup.display());
                            }
                            return Ok(());
                        }
                    }

                    let repaired = root.join("sessions.sqlite3.repaired");
                    if repaired.exists() {
                        std::fs::remove_file(&repaired)?;
                    }
                    let source_path = path.clone();
                    let output_path = repaired.clone();
                    let rebuild = tokio::task::spawn_blocking(move || {
                        hermes_sqlite::recover_session_database(&source_path, &output_path)
                    })
                    .await?
                    .map_err(anyhow::Error::from_boxed);
                    let rebuild = match rebuild {
                        Ok(report) => report,
                        Err(error) => {
                            println!("✗ Could not rebuild the session store: {error}");
                            if let Some(backup) = &backup {
                                println!("  backup: {}", backup.display());
                            }
                            std::process::exit(1);
                        }
                    };
                    for suffix in ["-wal", "-shm", "-journal"] {
                        let sidecar =
                            std::path::PathBuf::from(format!("{}{suffix}", path.display()));
                        let _ = std::fs::remove_file(sidecar);
                    }
                    std::fs::rename(&repaired, &path)
                        .with_context(|| format!("replace {}", path.display()))?;
                    let health_path = path.clone();
                    let health = tokio::task::spawn_blocking(move || {
                        hermes_sqlite::session_store_health(&health_path)
                    })
                    .await?
                    .map_err(anyhow::Error::from_boxed)
                    .context("check rebuilt session store health")?;
                    if let Some(reason) = health {
                        anyhow::bail!(
                            "rebuilt session store still does not open cleanly: {reason}"
                        );
                    }
                    println!(
                        "✓ Rebuilt canonical session data ({} tables, {} rows).",
                        rebuild.tables.len(),
                        rebuild.tables.iter().map(|(_, count)| *count).sum::<u64>()
                    );
                    if let Some(backup) = &backup {
                        println!("  backup: {}", backup.display());
                    }
                }
            }
        }
        SessionsAction::RetitleSkills { apply, limit } => {
            let root = profiles.select(profile)?;
            if !sessions_retitle::run(&root, apply, limit).await? {
                std::process::exit(1);
            }
        }
        SessionsAction::Recover {
            source,
            output,
            inspect_only,
            work_dir,
            chunk_size,
            allow_partial,
            report,
        } => {
            let _ = (work_dir, chunk_size);
            if inspect_only && output.is_some() {
                println!("Error: --output cannot be used with --inspect-only.");
                std::process::exit(2);
            }
            if inspect_only && allow_partial {
                println!("Error: --allow-partial cannot be used with --inspect-only.");
                std::process::exit(2);
            }
            if !inspect_only && output.is_none() {
                println!("Error: --output is required unless --inspect-only is used.");
                std::process::exit(2);
            }
            if !inspect_only && allow_partial {
                println!("Error: salvage (--allow-partial) is not ported; re-run without it.");
                std::process::exit(1);
            }
            if let Some(path) = &report
                && path.exists()
            {
                println!(
                    "Error: refusing to overwrite existing report: {}",
                    path.display()
                );
                std::process::exit(2);
            }
            let payload = if inspect_only {
                let inspection_path = resolve_parent(source.clone());
                let inspection = tokio::task::spawn_blocking(move || {
                    hermes_sqlite::inspect_session_database(&inspection_path)
                })
                .await?
                .map_err(anyhow::Error::from_boxed)
                .context("inspect session database")?;
                let tables = inspection
                    .tables
                    .iter()
                    .map(|(table, count)| (table.clone(), serde_json::json!(count)))
                    .collect::<serde_json::Map<_, _>>();
                let payload = serde_json::json!({
                    "operation": "inspect",
                    "source": source.display().to_string(),
                    "recoverable": inspection.recoverable,
                    "error": inspection.error,
                    "tables": tables,
                });
                if !inspection.recoverable {
                    if let Some(path) = report {
                        std::fs::write(&path, serde_json::to_string_pretty(&payload)? + "\n")?;
                        println!("Recovery report: {}", path.display());
                    } else {
                        println!("{}", serde_json::to_string_pretty(&payload)?);
                    }
                    std::process::exit(1);
                }
                payload
            } else {
                let output_path = output.expect("output is present for rebuild");
                if output_path.exists() {
                    println!(
                        "Error: refusing to overwrite existing database: {}",
                        output_path.display()
                    );
                    std::process::exit(2);
                }
                println!("Recovering canonical session data into a new database\u{2026}");
                let source_path = resolve_parent(source.clone());
                let rebuild_output = output_path.clone();
                let rebuild = tokio::task::spawn_blocking(move || {
                    hermes_sqlite::recover_session_database(&source_path, &rebuild_output)
                })
                .await?
                .map_err(anyhow::Error::from_boxed)
                .context("rebuild session database")?;
                let tables = rebuild
                    .tables
                    .iter()
                    .map(|(table, count)| (table.clone(), serde_json::json!(count)))
                    .collect::<serde_json::Map<_, _>>();
                serde_json::json!({
                    "operation": "recover",
                    "source": rebuild.source,
                    "output": rebuild.output,
                    "recoverable": true,
                    "tables": tables,
                })
            };
            if let Some(path) = report {
                std::fs::write(&path, serde_json::to_string_pretty(&payload)? + "\n")?;
                println!("Recovery report: {}", path.display());
            } else {
                println!("{}", serde_json::to_string_pretty(&payload)?);
            }
        }
        SessionsAction::RepairPrompts {
            apply,
            json,
            session_id,
        } => {
            let root = profiles.select(profile)?;
            if !sessions_repair_prompts::run(&root, session_id, apply, json).await? {
                std::process::exit(1);
            }
        }
        SessionsAction::OptimizeStorage { no_vacuum, yes } => {
            let _ = (no_vacuum, yes);
            let root = profiles.select(profile)?;
            let path = root.join("sessions.sqlite3");
            if !path.is_file() {
                println!("Session database not found: {}", path.display());
                std::process::exit(1);
            }
            let compact_path = path.clone();
            let compact = tokio::task::spawn_blocking(move || {
                hermes_sqlite::fts_storage_compact(&compact_path)
            })
            .await?
            .map_err(anyhow::Error::from_boxed)
            .context("check search-index storage")?;
            if compact {
                println!("Search index is already on the compact layout \u{2014} nothing to do.");
            } else {
                println!(
                    "FTS storage optimization is not ported; run `hermes sessions optimize` to reclaim space."
                );
                std::process::exit(1);
            }
        }
        SessionsAction::Optimize => {
            let root = profiles.select(profile)?;
            tokio::task::spawn_blocking(move || hermes_sqlite::optimize_session_store(&root))
                .await?
                .map_err(anyhow::Error::from_boxed)
                .context("optimize session store")?;
            println!("Session store optimized.");
        }
        SessionsAction::Pinned { json } => {
            let root = profiles.select(profile)?;
            let entries = tokio::task::spawn_blocking(move || {
                hermes_sqlite::list_sessions(
                    &root,
                    &hermes_sqlite::SessionFilters {
                        limit: BULK_LIMIT,
                        show_all: true,
                        include_archived: true,
                        ..Default::default()
                    },
                )
            })
            .await?
            .map_err(anyhow::Error::from_boxed)
            .context("list profile sessions")?;
            let pinned = entries
                .into_iter()
                .filter(|entry| entry.pinned)
                .collect::<Vec<_>>();
            if json {
                let rows = pinned
                    .iter()
                    .map(|entry| {
                        serde_json::json!({
                            "id": entry.session_id,
                            "title": entry.title,
                            "source": entry.source,
                            "last_active": entry.last_active,
                            "message_count": entry.message_count,
                        })
                    })
                    .collect::<Vec<_>>();
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if pinned.is_empty() {
                println!("No pinned sessions. Pin one with: hermes sessions pin <session_id>");
            } else {
                println!("{:<32} {:<13} {:<9} ID", "Title", "Last Active", "Src");
                println!("{}", "\u{2500}".repeat(100));
                for entry in pinned {
                    let title: String = entry
                        .title
                        .as_deref()
                        .filter(|title| !title.is_empty())
                        .or(entry
                            .preview
                            .as_deref()
                            .filter(|preview| !preview.is_empty()))
                        .unwrap_or("\u{2014}")
                        .chars()
                        .take(30)
                        .collect();
                    let source = entry.source.as_deref().unwrap_or("-");
                    println!(
                        "{title:<32} {:<13} {source:<9} {}",
                        relative_time(entry.last_active),
                        entry.session_id
                    );
                }
            }
        }
        SessionsAction::Import { from_source, path } => {
            let root = profiles.select(profile)?;
            let had_path = path.is_some();
            let imported = sessions_import::run(&root, from_source, path).await?;
            if imported.is_none() && had_path {
                std::process::exit(1);
            }
        }
        SessionsAction::Export(args) => {
            let root = profiles.select(profile)?;
            let code = sessions_export::run(&root, args).await?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        SessionsAction::Stats => {
            let root = profiles.select(profile)?;
            let stats = tokio::task::spawn_blocking(move || hermes_sqlite::session_stats(&root))
                .await?
                .map_err(anyhow::Error::from_boxed)
                .context("read profile session stats")?;
            println!("Total sessions: {}", stats.sessions);
            println!("Total messages: {}", stats.messages);
            for source in ["cli", "telegram", "discord", "whatsapp", "slack"] {
                if let Some((_, count)) = stats.sources.iter().find(|(name, _)| name == source)
                    && *count > 0
                {
                    println!("  {source}: {count} sessions");
                }
            }
            if stats.database_bytes > 0 {
                println!(
                    "Database size: {:.1} MB",
                    stats.database_bytes as f64 / 1024.0 / 1024.0
                );
            }
        }
    }
    Ok(())
}

/// A session id becomes a default export file stem; refuse separators and parent hops so a
/// hand-written id cannot write outside the export directory.
pub(crate) fn export_file_stem(id: &str) -> String {
    let stem: String = id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let stem = stem.trim_matches('.').to_owned();
    if stem.is_empty() {
        "session".to_owned()
    } else {
        stem
    }
}

/// Upstream `_not_found`: prints the message and returns the exit code.
pub(crate) fn not_found(raw: &str) -> i32 {
    println!("No session '{raw}'. Run: hermes sessions list to find the id.");
    1
}

/// Resolve an id, exact title or unique id prefix (`resolve_id`). Both a miss and an ambiguous
/// prefix resolve to `None`, like upstream.
pub(crate) async fn resolve_session(root: &std::path::Path, raw: &str) -> Result<Option<String>> {
    let root = root.to_path_buf();
    let raw = raw.to_owned();
    let found =
        tokio::task::spawn_blocking(move || hermes_sqlite::lookup_session_target(&root, &raw))
            .await?
            .map_err(anyhow::Error::from_boxed)
            .context("resolve session")?;
    Ok(match found {
        hermes_sqlite::SessionTargetLookup::Resolved(id) => Some(id),
        _ => None,
    })
}

/// Upstream `_confirm_or_exit_code`: `None` to proceed, else the exit code after saying why not.
/// A decline exits 0; a run nobody could answer exits 1.
fn confirm_or_exit_code(
    prompt: &str,
    declined: &str,
    unattended: Option<&str>,
) -> Result<Option<i32>> {
    use std::io::IsTerminal as _;
    print!("{prompt}");
    io::stdout().flush()?;
    let mut answer = String::new();
    if io::stdin().read_line(&mut answer)? == 0 {
        println!();
        if io::stdin().is_terminal() {
            println!("{declined}");
            return Ok(Some(0));
        }
        let hint = match unattended {
            Some(flag) => format!(" Pass {flag} to run it unattended."),
            None => " Run it from an interactive terminal.".to_owned(),
        };
        println!("No answer on a non-interactive stdin; nothing was changed.{hint}");
        return Ok(Some(1));
    }
    if matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
        return Ok(None);
    }
    println!("{declined}");
    Ok(Some(0))
}

/// Upstream `sanitize_title`: drop control/zero-width/bidi characters, collapse whitespace and
/// refuse more than 100 characters.
fn sanitize_title(title: &str) -> std::result::Result<String, String> {
    let cleaned: String = title
        .chars()
        .filter(|ch| {
            let control = ch.is_control() && !matches!(ch, '\t' | '\n' | '\r');
            let invisible = matches!(
                ch,
                '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2060}'..='\u{2064}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{feff}'
                    | '\u{fffc}'
                    | '\u{fff9}'..='\u{fffb}'
            );
            !control && !invisible
        })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        return Err("title cannot be empty or whitespace-only.".to_owned());
    }
    let length = cleaned.chars().count();
    if length > 100 {
        return Err(format!("Title too long ({length} chars, max 100)"));
    }
    Ok(cleaned)
}

/// `_cmd_pin`: returns the number of sessions that could not be found.
async fn pin_sessions(root: &std::path::Path, ids: Vec<String>, pinning: bool) -> Result<u32> {
    let mut failures = 0;
    for raw in ids {
        let Some(resolved) = resolve_session(root, &raw).await? else {
            failures += not_found(&raw) as u32;
            continue;
        };
        let id: SessionId = resolved.parse().context("parse session id")?;
        let session = SqliteSession::open(root.to_path_buf(), id, true)
            .await
            .map_err(anyhow::Error::from_boxed)
            .context("open session")?;
        session
            .set_pinned(pinning)
            .await
            .map_err(anyhow::Error::from_boxed)?;
        let title = session
            .title()
            .await
            .map_err(anyhow::Error::from_boxed)?
            .filter(|title| !title.is_empty());
        let verb = if pinning { "Pinned" } else { "Unpinned" };
        match title {
            Some(title) => println!("{verb} session '{resolved}'.  ({title})"),
            None => println!("{verb} session '{resolved}'."),
        }
    }
    Ok(failures)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Action {
    Prune,
    Archive,
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// Upstream `_cmd_prune_or_archive`. Unlike upstream, open (never-ended) sessions are selectable:
/// the Rust runtime does not record `ended_at`, so every stored session counts as eligible.
async fn prune_or_archive(
    root: &std::path::Path,
    filters: &FilterArgs,
    action: Action,
    include_archived: bool,
    include_pinned: bool,
) -> Result<i32> {
    let prune = action == Action::Prune;
    // Bare `prune` keeps the historical "older than 90 days" default. ANY filter suppresses the
    // implicit cutoff; the preview + confirmation below is the safety net.
    let mut effective = filters.clone();
    if prune && !filters.has_filter() {
        effective.older_than = Some("90".to_owned());
    }
    let built = match effective.build(BULK_LIMIT) {
        Ok(built) => built,
        Err(error) => {
            println!("Error: {error}");
            return Ok(1);
        }
    };
    if !prune && !effective.has_filter() {
        println!(
            "Refusing to archive every ended session: pass at least one filter (e.g. --newer-than 5h, --source cli, --title codex)."
        );
        return Ok(1);
    }
    // Prune skips archived rows unless --include-archived; archive only targets not-yet-archived rows.
    let mut query = built.filters.clone();
    query.include_archived = prune && include_archived;
    let list_root = root.to_path_buf();
    let entries =
        tokio::task::spawn_blocking(move || hermes_sqlite::list_sessions(&list_root, &query))
            .await?
            .map_err(anyhow::Error::from_boxed)
            .context("list profile sessions")?;
    let mut matching = entries
        .into_iter()
        .filter(|entry| {
            built
                .older_than
                .is_none_or(|cutoff| entry.last_active > 0.0 && entry.last_active < cutoff)
        })
        .filter(|entry| prune && include_archived || !entry.archived)
        .collect::<Vec<_>>();
    matching.sort_by(|left, right| left.last_active.total_cmp(&right.last_active));
    let skipped_pinned = matching.iter().filter(|entry| entry.pinned).count();
    if !include_pinned && skipped_pinned > 0 {
        let (verb, optin) = if prune {
            (
                "deleted",
                "Pass --include-pinned to delete them anyway, or unpin first with `hermes sessions unpin <id>`.",
            )
        } else {
            (
                "archived",
                "Unpin first with `hermes sessions unpin <id>` to include them.",
            )
        };
        println!(
            "Note: {skipped_pinned} pinned session{} also match these filters but will NOT be {verb} (pin is a keep flag). {optin}",
            plural(skipped_pinned)
        );
    }
    let candidates = matching
        .into_iter()
        .filter(|entry| include_pinned || !entry.pinned)
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        println!("No sessions match ({}).", built.description);
        return Ok(0);
    }
    // Candidates are oldest-activity-first; show the span so a long-lived but recently used
    // conversation cannot look old merely by creation date.
    let span = format!(
        "oldest activity {}, newest activity {}",
        format_epoch(candidates.first().map(|entry| entry.last_active)),
        format_epoch(candidates.last().map(|entry| entry.last_active))
    );
    if effective.dry_run || !effective.yes {
        let shown = if effective.dry_run {
            candidates.len()
        } else {
            candidates.len().min(15)
        };
        println!(
            "{} session(s) match ({}; {span}):",
            candidates.len(),
            built.description
        );
        for entry in &candidates[..shown] {
            let metadata = hermes_sqlite::session_export_metadata(
                root.to_path_buf(),
                entry.session_id.parse().context("parse session id")?,
            )
            .await
            .ok()
            .flatten();
            let model = metadata
                .and_then(|metadata| metadata.model)
                .unwrap_or_else(|| "-".to_owned());
            let model: String = model
                .rsplit('/')
                .next()
                .unwrap_or("-")
                .chars()
                .take(24)
                .collect();
            let title: String = entry
                .title
                .as_deref()
                .unwrap_or("")
                .chars()
                .take(36)
                .collect();
            println!(
                "  {}  {:<17} {:<10} {:<24} {:>4} msgs  {}",
                entry.session_id,
                format_epoch(Some(entry.last_active)),
                entry.source.as_deref().unwrap_or("cli"),
                model,
                entry.message_count,
                title
            );
        }
        if candidates.len() > shown {
            println!("  \u{2026} {} more", candidates.len() - shown);
        }
        if effective.dry_run {
            println!(
                "Dry run \u{2014} nothing {}.",
                if prune { "deleted" } else { "archived" }
            );
            return Ok(0);
        }
    }
    if !effective.yes {
        let verb = if prune { "Delete" } else { "Archive" };
        if let Some(code) = confirm_or_exit_code(
            &format!(
                "{verb} these {} session(s) ({span})? [y/N] ",
                candidates.len()
            ),
            "Cancelled.",
            Some("--yes"),
        )? {
            return Ok(code);
        }
    }
    let mut changed = 0usize;
    for entry in &candidates {
        if prune && entry.message_count == 0 {
            hermes_sqlite::delete_session_records(root, &entry.session_id)
                .map_err(anyhow::Error::from_boxed)?;
        } else {
            let id: SessionId = entry.session_id.parse().context("parse session id")?;
            let session = SqliteSession::open(root.to_path_buf(), id, true)
                .await
                .map_err(anyhow::Error::from_boxed)
                .with_context(|| format!("open session {}", entry.session_id))?;
            if prune {
                session.delete().await.map_err(anyhow::Error::from_boxed)?;
            } else {
                session
                    .set_archived(true)
                    .await
                    .map_err(anyhow::Error::from_boxed)?;
            }
        }
        changed += 1;
    }
    if prune {
        println!("Pruned {changed} session(s).");
    } else {
        println!(
            "Archived {changed} session(s). They're hidden from listings but fully recoverable (nothing was deleted)."
        );
    }
    Ok(0)
}

/// Python `format(days, 'g')` for the day counts printed by `prune --never-active`.
fn general_format(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e6 {
        format!("{}", value as i64)
    } else {
        let text = format!("{value:.6}");
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

/// `prune --never-active`: drop sessions that were opened and never used (no messages or title).
async fn prune_never_active(root: &std::path::Path, filters: &FilterArgs) -> Result<i32> {
    let days = match filters.older_than.as_deref() {
        None => 30.0,
        Some(value) => match parse_duration_seconds(value) {
            Some(seconds) => seconds / 86_400.0,
            None => {
                println!(
                    "Error: --older-than '{value}' is not a duration. Use a bare number of days or a form like '2d' / '1w'."
                );
                return Ok(1);
            }
        },
    };
    let cutoff = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
        - days * 86_400.0;
    let list_root = root.to_path_buf();
    let entries = tokio::task::spawn_blocking(move || {
        hermes_sqlite::list_sessions(
            &list_root,
            &hermes_sqlite::SessionFilters {
                limit: BULK_LIMIT,
                show_all: true,
                include_archived: true,
                ..Default::default()
            },
        )
    })
    .await?
    .map_err(anyhow::Error::from_boxed)
    .context("list profile sessions")?;
    let mut candidates = entries
        .into_iter()
        .filter(|entry| {
            entry.message_count == 0
                && entry
                    .title
                    .as_deref()
                    .is_none_or(|title| title.trim().is_empty())
                && entry.last_active < cutoff
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| left.last_active.total_cmp(&right.last_active));
    let days_text = general_format(days);
    if candidates.is_empty() {
        println!("No never-active keyed sessions older than {days_text} day(s).");
        return Ok(0);
    }
    let shown = if filters.dry_run {
        candidates.len()
    } else {
        candidates.len().min(15)
    };
    println!(
        "{} never-active keyed session(s) older than {days_text} day(s) \u{2014} no messages, tokens, tool calls or title:",
        candidates.len()
    );
    for entry in &candidates[..shown] {
        println!(
            "  {}  {:<17} {:<10} -",
            entry.session_id,
            format_epoch(Some(entry.last_active)),
            entry.source.as_deref().unwrap_or("-")
        );
    }
    if candidates.len() > shown {
        println!("  \u{2026} {} more", candidates.len() - shown);
    }
    if filters.dry_run {
        println!("Dry run \u{2014} nothing deleted.");
        return Ok(0);
    }
    if !filters.yes
        && let Some(code) = confirm_or_exit_code(
            &format!("Delete {} session(s)? [y/N] ", candidates.len()),
            "Aborted.",
            Some("--yes"),
        )?
    {
        return Ok(code);
    }
    for entry in &candidates {
        hermes_sqlite::delete_session_records(root, &entry.session_id)
            .map_err(anyhow::Error::from_boxed)?;
    }
    println!(
        "Deleted {} never-active session(s) and 0 stale routing entr(ies).",
        candidates.len()
    );
    Ok(0)
}

/// Upstream `relative_time`: `?` when unset, local-date form past a week.
fn relative_time(timestamp: f64) -> String {
    if timestamp <= 0.0 || !timestamp.is_finite() {
        return "?".to_owned();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64());
    let delta = now - timestamp;
    if delta < 60.0 {
        "just now".to_owned()
    } else if delta < 3600.0 {
        format!("{}m ago", (delta / 60.0) as i64)
    } else if delta < 86_400.0 {
        format!("{}h ago", (delta / 3600.0) as i64)
    } else if delta < 172_800.0 {
        "yesterday".to_owned()
    } else if delta < 604_800.0 {
        format!("{}d ago", (delta / 86_400.0) as i64)
    } else {
        format_epoch(Some(timestamp))
            .split(' ')
            .next()
            .unwrap_or("?")
            .to_owned()
    }
}

/// Resolve symlinks in a store path's directory (the store opens with `NOFOLLOW`, which would
/// otherwise refuse a path such as macOS `/var/...` -> `/private/var/...`). The final component
/// stays as given so a symlinked store file is still refused.
fn resolve_parent(path: PathBuf) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => parent
            .canonicalize()
            .map_or_else(|_| path.clone(), |parent| parent.join(name)),
        _ => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn entry(id: &str, title: &str, source: &str) -> hermes_sqlite::SessionListingEntry {
        hermes_sqlite::SessionListingEntry {
            session_id: id.to_owned(),
            title: Some(title.to_owned()),
            source: Some(source.to_owned()),
            message_count: 3,
            last_active: 0.0,
            pinned: false,
            workspace: None,
            archived: false,
            hidden: false,
            preview: None,
        }
    }

    #[test]
    fn picker_selects_retries_invalid_and_filters_with_search() {
        let entries = vec![
            entry("alpha-id", "Alpha project", "cli"),
            entry("beta-id", "Beta project", "telegram"),
        ];
        let mut output = Vec::new();
        {
            let mut input = Cursor::new(b"nope\n9\n/Beta\n1\n");
            let selected = pick_session_with_io(&entries, &mut input, &mut output, false).unwrap();
            assert_eq!(selected.as_deref(), Some("beta-id"));
        }
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("Browse sessions"), "{text}");
        assert!(
            text.contains("Invalid input. Enter a number or q to cancel."),
            "{text}"
        );
        assert!(
            text.contains("Invalid selection. Enter 1-2 or q to cancel."),
            "{text}"
        );
        assert!(text.contains("Beta project"), "{text}");
    }

    #[test]
    fn picker_handles_eof_quit_and_empty_results() {
        let entries = vec![entry("alpha-id", "Alpha", "cli")];
        let mut output = Vec::new();
        let mut input = Cursor::new(b"");
        assert_eq!(
            pick_session_with_io(&entries, &mut input, &mut output, true).unwrap(),
            None
        );
        assert_eq!(
            pick_session_with_io(&[], &mut Cursor::new(b"1\n"), &mut output, false).unwrap(),
            None
        );
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("No sessions found."), "{text}");
        assert!(text.ends_with('\n'), "{text:?}");

        let mut output = Vec::new();
        let mut input = Cursor::new(b"q\n");
        assert_eq!(
            pick_session_with_io(&entries, &mut input, &mut output, false).unwrap(),
            None
        );
    }

    #[test]
    fn bare_sessions_defaults_to_browse_on_a_tty_and_list_otherwise() {
        assert!(matches!(
            default_sessions_action(true),
            SessionsAction::Browse { .. }
        ));
        assert!(matches!(
            default_sessions_action(false),
            SessionsAction::List { .. }
        ));
    }
}
