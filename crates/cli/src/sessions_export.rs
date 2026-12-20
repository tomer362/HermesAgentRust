//! `hermes sessions export`, ported from upstream `hermes_cli/sessions_cmd.py::_cmd_export`.
//!
//! Formats: `jsonl` (default), `md`/`qmd` (one file per session plus a manifest), `html` and
//! `trace` (Claude Code JSONL). Gaps: compression-lineage exports (`--lineage logical`), the
//! Hugging Face trace upload and upstream's themed multi-session HTML page.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Args, ValueEnum};
use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_sqlite::{SessionExportMetadata, SqliteSession};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::sessions_cmd::{BULK_LIMIT, export_file_stem, not_found, resolve_session};
use crate::sessions_filters::{Built, FilterArgs};
use crate::{qmd_export, save_transcript, trace_export};

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum ExportFormat {
    Jsonl,
    Md,
    Qmd,
    Html,
    Trace,
}

impl ExportFormat {
    fn name(self) -> &'static str {
        match self {
            Self::Jsonl => "jsonl",
            Self::Md => "md",
            Self::Qmd => "qmd",
            Self::Html => "html",
            Self::Trace => "trace",
        }
    }
}

#[derive(Args, Clone, Debug)]
pub struct ExportArgs {
    /// Where to write. jsonl/html/trace: a file path, or a directory (existing, or ending in /) to
    /// write a default-named file into; - for stdout (jsonl/trace only; jsonl requires OUTPUT).
    /// md/qmd: a directory, one file per session (default: <hermes home>/session-exports).
    #[arg(value_name = "OUTPUT")]
    pub output: Option<String>,
    /// Export format. 'trace' emits Claude Code JSONL for the Hugging Face Agent Trace Viewer.
    #[arg(long, value_enum, default_value = "jsonl")]
    pub format: ExportFormat,
    /// trace only: upload to your Hugging Face traces dataset instead of writing a local file
    /// (needs HF_TOKEN).
    #[arg(long)]
    pub upload: bool,
    /// trace --upload only: create/update a public dataset instead of private.
    #[arg(long)]
    pub public: bool,
    /// trace only: skip the forced secret redaction; only use after manual review.
    #[arg(long)]
    pub no_redact: bool,
    /// Export only a filtered view (user-prompts: one prompt record per line for jsonl, headed
    /// sections for md).
    #[arg(long, value_parser = ["user-prompts"])]
    pub only: Option<String>,
    /// Session ID or unique prefix to export.
    #[arg(long)]
    pub session_id: Option<String>,
    #[command(flatten)]
    pub filters: FilterArgs,
    /// Redact secrets (API keys, tokens, credentials) from exported content.
    #[arg(long)]
    pub redact: bool,
    /// md/qmd only: export one row or its compression lineage.
    #[arg(long, value_parser = ["single", "logical"], default_value = "single")]
    pub lineage: String,
    /// md/qmd only: after verified single-session export, delete that session (needs --yes).
    #[arg(long)]
    pub delete_after_verified: bool,
    /// md/qmd only: overwrite an existing export file.
    #[arg(long)]
    pub force: bool,
}

struct Exported {
    id: String,
    metadata: Option<SessionExportMetadata>,
    messages: Vec<Message>,
}

impl Exported {
    /// The upstream export dict: the session row fields plus the stored messages.
    fn dict(&self, redact: bool) -> Value {
        let mut record = json!({"id": self.id});
        if let Some(metadata) = &self.metadata {
            let object = record.as_object_mut().expect("object");
            object.insert("source".to_owned(), json!(metadata.source));
            object.insert("model".to_owned(), json!(metadata.model));
            object.insert("title".to_owned(), json!(metadata.title));
            object.insert("started_at".to_owned(), json!(metadata.started_at));
            object.insert("ended_at".to_owned(), json!(metadata.ended_at));
            object.insert("billing_provider".to_owned(), json!(metadata.provider));
            object.insert("cwd".to_owned(), json!(metadata.cwd));
            object.insert("git_branch".to_owned(), json!(metadata.git_branch));
            object.insert("archived".to_owned(), json!(metadata.archived));
            object.insert("message_count".to_owned(), json!(metadata.message_count));
            object.insert(
                "tool_call_count".to_owned(),
                json!(metadata.tool_call_count),
            );
        }
        record["messages"] = serde_json::to_value(&self.messages).unwrap_or(Value::Null);
        if redact {
            save_transcript::redact_value(&mut record);
        }
        record
    }
}

async fn load(root: &Path, id: &str) -> Result<Exported> {
    let session_id: SessionId = id.parse().context("parse session id")?;
    let session = SqliteSession::open(root.to_path_buf(), session_id.clone(), true)
        .await
        .map_err(anyhow::Error::from_boxed)
        .context("open session")?;
    let messages = session.load().await.map_err(anyhow::Error::from_boxed)?;
    let metadata = hermes_sqlite::session_export_metadata(root.to_path_buf(), session_id)
        .await
        .map_err(anyhow::Error::from_boxed)
        .context("read session export metadata")?;
    Ok(Exported {
        id: id.to_owned(),
        metadata,
        messages,
    })
}

/// `_print_dry_run_preview`.
fn dry_run_preview(candidates: &[hermes_sqlite::SessionListingEntry], description: &str) {
    println!(
        "Would export {} session(s) ({description}).",
        candidates.len()
    );
    for entry in candidates.iter().take(100) {
        println!(
            "  {}  {}",
            entry.session_id,
            entry.source.as_deref().unwrap_or("")
        );
    }
    if candidates.len() > 100 {
        println!("  \u{2026} {} more", candidates.len() - 100);
    }
}

/// Upstream `_output_file_in_dir`: an existing directory, or one spelled with a trailing separator,
/// means `<dir>/<default_name>`.
fn output_file_in_dir(output: Option<&str>, default_name: &str) -> Result<Option<String>> {
    let Some(path) = output.filter(|output| !output.is_empty() && *output != "-") else {
        return Ok(output.map(str::to_owned));
    };
    if path.ends_with(['/', std::path::MAIN_SEPARATOR]) || Path::new(path).is_dir() {
        std::fs::create_dir_all(path)?;
        return Ok(Some(
            Path::new(path)
                .join(default_name)
                .to_string_lossy()
                .into_owned(),
        ));
    }
    Ok(Some(path.to_owned()))
}

/// Upstream `_write_output`: stdout when `output` is empty or `-`, else the file plus `summary`.
fn write_output(output: Option<&str>, text: &str, summary: &str) -> Result<()> {
    match output.filter(|output| !output.is_empty() && *output != "-") {
        None => {
            print!("{text}");
            std::io::stdout().flush()?;
        }
        Some(path) => {
            std::fs::write(path, text).with_context(|| format!("write {path}"))?;
            println!("{summary}");
        }
    }
    Ok(())
}

fn export_dir(root: &Path, output: Option<&str>) -> PathBuf {
    match output.filter(|output| !output.is_empty() && *output != "-") {
        Some(output) => {
            if let Some(rest) = output.strip_prefix("~/")
                && let Some(home) = std::env::var_os("HOME")
            {
                return PathBuf::from(home).join(rest);
            }
            PathBuf::from(output)
        }
        None => root.join("session-exports"),
    }
}

/// Upstream `default_save_filename`.
fn default_save_filename(id: &str, format: &str) -> String {
    let safe: String = id
        .chars()
        .filter(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_'))
        .collect();
    let safe = if safe.is_empty() {
        "session".to_owned()
    } else {
        safe
    };
    format!("hermes_session_{safe}.{format}")
}

/// Upstream `safe_session_filename`, with the id also made path-safe.
fn markdown_filename(id: &str, title: Option<&str>, format: &str) -> String {
    let mut slug = String::new();
    let mut pending_dash = false;
    for ch in title
        .filter(|title| !title.is_empty())
        .unwrap_or("session")
        .chars()
    {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            if pending_dash {
                slug.push('-');
                pending_dash = false;
            }
            slug.push(ch);
        } else {
            pending_dash = true;
        }
    }
    if pending_dash {
        slug.push('-');
    }
    let slug = slug
        .trim_matches(|ch| matches!(ch, '.' | '-' | '_'))
        .to_lowercase();
    let slug = if slug.is_empty() {
        "session".to_owned()
    } else {
        slug
    };
    let slug: String = slug.chars().take(60).collect();
    format!("{}-{slug}.{format}", export_file_stem(id))
}

async fn select(root: &Path, built: &Built) -> Result<Vec<hermes_sqlite::SessionListingEntry>> {
    let list_root = root.to_path_buf();
    let mut filters = built.filters.clone();
    // A backup includes protected rows: archived and pinned sessions are exported too.
    filters.include_archived = true;
    let entries =
        tokio::task::spawn_blocking(move || hermes_sqlite::list_sessions(&list_root, &filters))
            .await?
            .map_err(anyhow::Error::from_boxed)
            .context("list profile sessions")?;
    let mut candidates = entries
        .into_iter()
        .filter(|entry| {
            built
                .older_than
                .is_none_or(|cutoff| entry.last_active < cutoff)
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| left.last_active.total_cmp(&right.last_active));
    Ok(candidates)
}

/// Returns the process exit code.
pub async fn run(root: &Path, args: ExportArgs) -> Result<i32> {
    let built = if args.filters.has_filter() {
        match args.filters.build(BULK_LIMIT) {
            Ok(built) => Some(built),
            Err(error) => {
                println!("Error: {error}");
                return Ok(1);
            }
        }
    } else {
        None
    };
    let resolved = match args.session_id.as_deref() {
        Some(raw) => match resolve_session(root, raw).await? {
            Some(id) => Some(id),
            None => return Ok(not_found(raw)),
        },
        None => None,
    };
    let built = built.as_ref();
    let resolved = resolved.as_deref();
    if args.only.is_some() {
        return export_flat(root, &args, built, resolved, Kind::Only).await;
    }
    match args.format {
        ExportFormat::Trace => export_trace(root, &args, built, resolved).await,
        ExportFormat::Jsonl => export_flat(root, &args, built, resolved, Kind::Jsonl).await,
        ExportFormat::Html => export_flat(root, &args, built, resolved, Kind::Html).await,
        ExportFormat::Md | ExportFormat::Qmd => export_markdown(root, &args, built, resolved).await,
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Kind {
    Only,
    Html,
    Jsonl,
}

/// The sessions a flat export covers, or an exit code after a preview.
enum Collected {
    Sessions(Vec<Exported>),
    Done(i32),
}

async fn collect(
    root: &Path,
    args: &ExportArgs,
    built: Option<&Built>,
    resolved: Option<&str>,
) -> Result<Collected> {
    if let Some(id) = resolved {
        return Ok(Collected::Sessions(vec![load(root, id).await?]));
    }
    if let Some(built) = built {
        let candidates = select(root, built).await?;
        if args.filters.dry_run {
            dry_run_preview(&candidates, &built.description);
            return Ok(Collected::Done(0));
        }
        let mut sessions = Vec::new();
        for entry in &candidates {
            sessions.push(load(root, &entry.session_id).await?);
        }
        return Ok(Collected::Sessions(sessions));
    }
    if args.filters.dry_run {
        println!("--dry-run requires at least one filter.");
        return Ok(Collected::Done(1));
    }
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
    let mut sessions = Vec::new();
    for entry in entries.iter().rev() {
        sessions.push(load(root, &entry.session_id).await?);
    }
    Ok(Collected::Sessions(sessions))
}

fn prompt_records(sessions: &[Exported], redact: bool) -> Vec<Value> {
    let mut records = Vec::new();
    for session in sessions {
        let mut index = 0;
        for message in &session.messages {
            let Message::User { content } = message else {
                continue;
            };
            index += 1;
            let mut record = json!({
                "session_id": session.id,
                "index": index,
                "created_at": Value::Null,
                "role": "user",
                "text": content,
            });
            if redact {
                save_transcript::redact_value(&mut record);
            }
            records.push(record);
        }
    }
    records
}

async fn export_flat(
    root: &Path,
    args: &ExportArgs,
    built: Option<&Built>,
    resolved: Option<&str>,
    kind: Kind,
) -> Result<i32> {
    let output = args.output.as_deref();
    let unusable = match kind {
        Kind::Only if !matches!(args.format, ExportFormat::Jsonl | ExportFormat::Md) => {
            Some("--only user-prompts supports --format jsonl or md.")
        }
        Kind::Html if output.is_none_or(|output| output.is_empty() || output == "-") => {
            Some("HTML export requires an output file path.")
        }
        Kind::Jsonl if output.is_none_or(str::is_empty) => {
            Some("JSONL export requires an output path (use - for stdout).")
        }
        _ => None,
    };
    if let Some(message) = unusable {
        println!("{message}");
        return Ok(1);
    }
    let sessions = match collect(root, args, built, resolved).await? {
        Collected::Sessions(sessions) => sessions,
        Collected::Done(code) => return Ok(code),
    };
    let format = args.format.name();
    let (text, summary_prefix) = match kind {
        Kind::Only => {
            let records = prompt_records(&sessions, args.redact);
            let count = records.len();
            let text = if args.format == ExportFormat::Jsonl {
                records
                    .iter()
                    .map(|record| serde_json::to_string(record).map(|line| format!("{line}\n")))
                    .collect::<Result<String, _>>()?
            } else {
                prompts_markdown(&sessions, &records)
            };
            (
                text,
                format!(
                    "Exported {count} prompt{}",
                    if count == 1 { "" } else { "s" }
                ),
            )
        }
        Kind::Jsonl => {
            let text = sessions
                .iter()
                .map(|session| {
                    serde_json::to_string(&session.dict(args.redact))
                        .map(|line| format!("{line}\n"))
                })
                .collect::<Result<String, _>>()?;
            let noun = if args.session_id.is_some() {
                "session"
            } else {
                "sessions"
            };
            (text, format!("Exported {} {noun}", sessions.len()))
        }
        Kind::Html => {
            if sessions.len() != 1 {
                println!(
                    "Multi-session HTML export is not ported; export one session with --session-id."
                );
                return Ok(1);
            }
            let mut snapshot = sessions[0].dict(false);
            let text = save_transcript::render(&mut snapshot, "html", args.redact)?;
            (text, "Exported 1 session".to_owned())
        }
    };
    let name = if let [session] = sessions.as_slice() {
        default_save_filename(&session.id, format)
    } else {
        format!("hermes_sessions.{format}")
    };
    let output = output_file_in_dir(output, &name)?;
    let suffix = if kind == Kind::Html { " (HTML)" } else { "" };
    let summary = format!(
        "{summary_prefix} to {}{suffix}",
        output.as_deref().unwrap_or("-")
    );
    write_output(output.as_deref(), &text, &summary)?;
    Ok(0)
}

fn prompts_markdown(sessions: &[Exported], records: &[Value]) -> String {
    let texts = |session: &Exported| {
        records
            .iter()
            .filter(|record| record["session_id"] == json!(session.id))
            .filter_map(|record| record["text"].as_str().map(str::to_owned))
            .collect::<Vec<_>>()
    };
    if let [session] = sessions {
        return save_transcript::render_prompts_markdown(&session.id, &texts(session));
    }
    let mut lines = vec!["# User prompts export".to_owned(), String::new()];
    for session in sessions {
        lines.push(format!("## Session {}", session.id));
        lines.push(String::new());
        let prompts = texts(session);
        if prompts.is_empty() {
            lines.push("_No user prompts found._".to_owned());
            lines.push(String::new());
        }
        for (index, prompt) in prompts.iter().enumerate() {
            lines.push(format!("### {}. timestamp unavailable", index + 1));
            lines.push(prompt.clone());
            lines.push(String::new());
        }
    }
    if sessions.is_empty() {
        lines.push("_No user prompts found._".to_owned());
        lines.push(String::new());
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n") + "\n"
}

async fn export_trace(
    root: &Path,
    args: &ExportArgs,
    built: Option<&Built>,
    resolved: Option<&str>,
) -> Result<i32> {
    let mut session_id = resolved.map(str::to_owned);
    if session_id.is_none() && built.is_none() {
        // "the last thing I did"
        let list_root = root.to_path_buf();
        let rows = tokio::task::spawn_blocking(move || {
            hermes_sqlite::list_sessions(
                &list_root,
                &hermes_sqlite::SessionFilters {
                    limit: 1,
                    show_all: true,
                    ..Default::default()
                },
            )
        })
        .await?
        .map_err(anyhow::Error::from_boxed)
        .context("list profile sessions")?;
        match rows.into_iter().next() {
            Some(row) => session_id = Some(row.session_id),
            None => {
                println!("No session found to export. Pass --session-id.");
                return Ok(1);
            }
        }
    }
    if args.upload {
        println!(
            "Hugging Face trace upload is not ported; omit --upload to write a local trace file."
        );
        return Ok(1);
    }
    let redact = !args.no_redact;
    let ids = match (&session_id, built) {
        (Some(id), _) => vec![id.clone()],
        (None, Some(built)) => {
            let candidates = select(root, built).await?;
            if args.filters.dry_run {
                dry_run_preview(&candidates, &built.description);
                return Ok(0);
            }
            candidates
                .into_iter()
                .map(|entry| entry.session_id)
                .collect()
        }
        (None, None) => unreachable!("handled above"),
    };
    let render = |session: &Exported| {
        if session.messages.is_empty() {
            return String::new();
        }
        let metadata = session.metadata.as_ref();
        trace_export::render(
            &session.messages,
            &session.id,
            redact,
            metadata
                .and_then(|metadata| metadata.model.as_deref())
                .unwrap_or_default(),
            metadata
                .and_then(|metadata| metadata.git_branch.as_deref())
                .unwrap_or_default(),
            metadata
                .and_then(|metadata| metadata.cwd.as_deref())
                .unwrap_or_default(),
        )
    };
    if let [id] = ids.as_slice() {
        let session = load(root, id).await?;
        let jsonl = render(&session);
        if jsonl.is_empty() {
            println!("No transcript to export for session '{id}'.");
            return Ok(1);
        }
        let output = output_file_in_dir(
            args.output.as_deref(),
            &format!("{}.trace.jsonl", export_file_stem(id)),
        )?;
        let summary = format!(
            "Exported 1 session trace to {}",
            output.as_deref().unwrap_or("-")
        );
        write_output(output.as_deref(), &jsonl, &summary)?;
    } else {
        let dir = export_dir(root, args.output.as_deref());
        std::fs::create_dir_all(&dir)?;
        let mut exported = 0;
        for id in &ids {
            let jsonl = render(&load(root, id).await?);
            if !jsonl.is_empty() {
                std::fs::write(
                    dir.join(format!("{}.trace.jsonl", export_file_stem(id))),
                    jsonl,
                )?;
                exported += 1;
            }
        }
        println!("Exported {exported} session trace(s) to {}", dir.display());
    }
    Ok(0)
}

/// Write `session` as `<dir>/<id>-<slug>.<fmt>` plus its manifest entry; `Err(path)` when the file
/// exists and `--force` is off.
fn write_markdown(
    dir: &Path,
    session: &Exported,
    args: &ExportArgs,
) -> Result<std::result::Result<PathBuf, PathBuf>> {
    let format = args.format.name();
    let metadata = session.metadata.as_ref();
    let content = qmd_export::render(
        &session.messages,
        &session.id,
        metadata,
        args.redact,
        format,
    );
    // The slug comes from the (possibly redacted) title, like upstream.
    let title = metadata
        .and_then(|metadata| metadata.title.clone())
        .map(|title| {
            if args.redact {
                let mut value = Value::String(title);
                save_transcript::redact_value(&mut value);
                value.as_str().unwrap_or_default().to_owned()
            } else {
                title
            }
        });
    std::fs::create_dir_all(dir)?;
    let path = dir.join(markdown_filename(&session.id, title.as_deref(), format));
    if path.exists() && !args.force {
        return Ok(Err(path));
    }
    std::fs::write(&path, &content).with_context(|| format!("write {}", path.display()))?;
    let digest = Sha256::digest(std::fs::read(&path)?);
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let entry = json!({
        "session_id": session.id,
        "lineage_session_ids": [session.id],
        "path": path.display().to_string(),
        "format": format,
        "message_count": session.messages.len(),
        "sha256": hex,
        "exported_at": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64()),
    });
    let mut manifest = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("manifest.jsonl"))?;
    manifest.write_all(format!("{}\n", serde_json::to_string(&entry)?).as_bytes())?;
    Ok(Ok(path))
}

async fn export_markdown(
    root: &Path,
    args: &ExportArgs,
    built: Option<&Built>,
    resolved: Option<&str>,
) -> Result<i32> {
    if args.output.as_deref() == Some("-") {
        println!(
            "Markdown/QMD export writes files; stdout (-) is only supported with --format jsonl."
        );
        return Ok(1);
    }
    let dir = export_dir(root, args.output.as_deref());
    if args.delete_after_verified && !args.filters.yes {
        println!("--delete-after-verified requires --yes.");
        return Ok(1);
    }
    if args.delete_after_verified && args.session_id.is_none() {
        println!("--delete-after-verified is only supported with --session-id.");
        return Ok(1);
    }
    if args.lineage == "logical" {
        println!(
            "--lineage logical is not ported: the Rust session store keeps no compression lineage."
        );
        return Ok(1);
    }
    if let Some(id) = resolved {
        let session = load(root, id).await?;
        let path = match write_markdown(&dir, &session, args)? {
            Ok(path) => path,
            Err(path) => {
                println!(
                    "Export already exists: {}. Pass --force to overwrite.",
                    path.display()
                );
                return Ok(1);
            }
        };
        let count = session.messages.len();
        println!(
            "Exported 1 session ({count} message{}) to {}",
            if count == 1 { "" } else { "s" },
            path.display()
        );
        if !args.delete_after_verified {
            return Ok(0);
        }
        let on_disk = std::fs::read_to_string(&path).unwrap_or_default();
        if let Err(reason) = qmd_export::verify(&on_disk, id, count) {
            println!("Export verification failed; not deleting session '{id}': {reason}");
            return Ok(1);
        }
        let delete_root = root.to_path_buf();
        let delete_id = id.to_owned();
        tokio::task::spawn_blocking(move || {
            hermes_sqlite::delete_session_records(&delete_root, &delete_id)
        })
        .await?
        .map_err(anyhow::Error::from_boxed)
        .context("delete exported session")?;
        println!("Deleted exported session '{id}'.");
        return Ok(0);
    }
    let Some(built) = built else {
        println!(
            "Refusing bulk export without a filter. Pass --session-id or at least one filter (e.g. --older-than 90, --source telegram)."
        );
        return Ok(1);
    };
    let candidates = select(root, built).await?;
    if args.filters.dry_run {
        dry_run_preview(&candidates, &built.description);
        return Ok(0);
    }
    let mut exported = 0;
    for entry in &candidates {
        let session = load(root, &entry.session_id).await?;
        match write_markdown(&dir, &session, args)? {
            Ok(_) => exported += 1,
            Err(path) => println!(
                "Skipping existing export: {}. Pass --force to overwrite.",
                path.display()
            ),
        }
    }
    println!("Exported {exported} session(s) to {}", dir.display());
    Ok(0)
}
