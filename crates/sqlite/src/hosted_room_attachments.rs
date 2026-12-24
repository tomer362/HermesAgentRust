//! Private hosted-room attachment policy and bounded byte store.
//!
//! Bounded port of upstream `gateway/hosted_room_attachments.py` and
//! `session_rules/hosted_attachments.py`: manifest validation, MIME/kind byte sniffing, bounded
//! private blob storage beside `shared-state.db`, recipient/event read authorization and a viewer
//! authority-epoch fence. Task-manifest aggregation is included for the driver contract.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::hosted_room_log::open_room_db;
use crate::hosted_rooms::shared_db_path;

pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 8;
pub const MAX_ATTACHMENT_BYTES: usize = 15_000_000;
pub const MAX_MESSAGE_ATTACHMENT_BYTES: usize = 25_000_000;
pub const MAX_TASK_ATTACHMENTS: usize = 16;
pub const MAX_TASK_ATTACHMENT_BYTES: usize = 50_000_000;
pub const UNCOMMITTED_TTL_SECONDS: f64 = 60.0 * 60.0;
pub const MAX_ATTACHMENT_NAME_CHARS: usize = 255;
pub const MAX_ATTACHMENT_MIME_CHARS: usize = 127;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentManifestEntry {
    pub attachment_id: String,
    pub kind: String,
    pub name: String,
    pub size: usize,
    pub mime: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentRecord {
    pub attachment_id: String,
    pub kind: String,
    pub name: String,
    pub mime: String,
    pub size: usize,
    pub sha256: String,
    pub state: String,
    pub event_id: Option<String>,
    pub idempotent: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentData {
    pub attachment: AttachmentRecord,
    pub data: Vec<u8>,
}

fn store_error(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn validate_identifier(value: &str, label: &str) -> Result<String, String> {
    let value = value.trim();
    let mut chars = value.chars();
    let valid_start = chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric());
    let valid_rest = chars
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '@' | '/' | '-'));
    if !valid_start || !valid_rest || value.len() > 128 {
        return Err(format!("invalid {label}"));
    }
    Ok(value.to_owned())
}

fn validate_attachment_id(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.len() != 36
        || !value.starts_with("att_")
        || !value[4..].chars().all(|ch| ch.is_ascii_hexdigit())
        || value[4..].chars().any(|ch| ch.is_ascii_uppercase())
    {
        return Err("invalid attachment_id".to_owned());
    }
    Ok(value.to_owned())
}

fn validate_name(value: &str) -> Result<String, String> {
    let normalized = value.trim();
    if normalized.is_empty()
        || normalized.chars().count() > MAX_ATTACHMENT_NAME_CHARS
        || normalized == "."
        || normalized == ".."
        || normalized.contains(['/', '\\', '\0', '\n', '\r'])
    {
        return Err("attachment name must be a bounded basename".to_owned());
    }
    Ok(normalized.to_owned())
}

fn validate_mime(value: &str) -> Result<String, String> {
    let normalized = value.trim().to_ascii_lowercase();
    let Some((head, tail)) = normalized.split_once('/') else {
        return Err("attachment mime is invalid".to_owned());
    };
    let valid_part = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(
                        byte,
                        b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-'
                    )
            })
    };
    if normalized.len() > MAX_ATTACHMENT_MIME_CHARS || !valid_part(head) || !valid_part(tail) {
        return Err("attachment mime is invalid".to_owned());
    }
    Ok(normalized)
}

fn validate_kind(value: &str) -> Result<String, String> {
    match value {
        "image" | "pdf" | "file" => Ok(value.to_owned()),
        _ => Err("attachment kind must be image, pdf, or file".to_owned()),
    }
}

fn validate_entry(entry: &AttachmentManifestEntry) -> Result<AttachmentManifestEntry, String> {
    if entry.size == 0 || entry.size > MAX_ATTACHMENT_BYTES {
        return Err("attachment size is outside the per-file limit".to_owned());
    }
    let kind = validate_kind(&entry.kind)?;
    let mime = validate_mime(&entry.mime)?;
    if kind == "image" && !mime.starts_with("image/") {
        return Err("image attachments require an image MIME type".to_owned());
    }
    if kind == "pdf" && mime != "application/pdf" {
        return Err("PDF attachments require application/pdf".to_owned());
    }
    Ok(AttachmentManifestEntry {
        attachment_id: validate_attachment_id(&entry.attachment_id)?,
        kind,
        name: validate_name(&entry.name)?,
        size: entry.size,
        mime,
    })
}

pub fn validate_manifest(
    entries: &[AttachmentManifestEntry],
) -> Result<Vec<AttachmentManifestEntry>, String> {
    if entries.len() > MAX_ATTACHMENTS_PER_MESSAGE {
        return Err(format!(
            "attachments must contain at most {MAX_ATTACHMENTS_PER_MESSAGE} entries"
        ));
    }
    let normalized = entries
        .iter()
        .map(validate_entry)
        .collect::<Result<Vec<_>, _>>()?;
    let unique: HashSet<&str> = normalized
        .iter()
        .map(|entry| entry.attachment_id.as_str())
        .collect();
    if unique.len() != normalized.len() {
        return Err("attachment ids must be unique within one message".to_owned());
    }
    let total: usize = normalized.iter().map(|entry| entry.size).sum();
    if total > MAX_MESSAGE_ATTACHMENT_BYTES {
        return Err("attachments exceed the per-message total size limit".to_owned());
    }
    Ok(normalized)
}

pub fn validate_task_manifest(
    entries: &[AttachmentManifestEntry],
) -> Result<Vec<AttachmentManifestEntry>, String> {
    if entries.len() > MAX_TASK_ATTACHMENTS {
        return Err(format!(
            "task attachments must contain at most {MAX_TASK_ATTACHMENTS} entries"
        ));
    }
    let normalized = entries
        .iter()
        .map(validate_entry)
        .collect::<Result<Vec<_>, _>>()?;
    let unique: HashSet<&str> = normalized
        .iter()
        .map(|entry| entry.attachment_id.as_str())
        .collect();
    if unique.len() != normalized.len() {
        return Err("task attachment ids must be unique".to_owned());
    }
    let total: usize = normalized.iter().map(|entry| entry.size).sum();
    if total > MAX_TASK_ATTACHMENT_BYTES {
        return Err("task attachments exceed the aggregate byte limit".to_owned());
    }
    Ok(normalized)
}

fn sniff_known_mime(data: &[u8]) -> &'static str {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if data.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        "image/gif"
    } else if data.starts_with(b"BM") {
        "image/bmp"
    } else if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        "image/webp"
    } else if data.starts_with(b"%PDF-") {
        "application/pdf"
    } else if data.starts_with(b"PK\x03\x04") {
        "application/zip"
    } else if data.starts_with(b"\x1f\x8b") {
        "application/gzip"
    } else if !data.contains(&0) && std::str::from_utf8(data).is_ok() {
        "text/plain"
    } else {
        "application/octet-stream"
    }
}

fn validate_mime_kind(data: &[u8], kind: &str, mime: &str) -> Result<(), String> {
    let sniffed = sniff_known_mime(data);
    if kind == "image" {
        if !mime.starts_with("image/") || sniffed != mime {
            return Err("image bytes do not match the declared MIME type".to_owned());
        }
        return Ok(());
    }
    if kind == "pdf" {
        if mime != "application/pdf" || sniffed != "application/pdf" {
            return Err("PDF bytes do not match application/pdf".to_owned());
        }
        return Ok(());
    }
    if mime.starts_with("image/") || mime == "application/pdf" {
        return Err("image and PDF MIME types require their matching kind".to_owned());
    }
    if mime.starts_with("text/") && sniffed != "text/plain" {
        return Err("text bytes do not match the declared MIME type".to_owned());
    }
    Ok(())
}

fn ensure_attachment_schema(connection: &rusqlite::Connection) -> Result<(), String> {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS hosted_room_attachments (
                room_id TEXT NOT NULL,
                upload_id TEXT NOT NULL,
                attachment_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                name TEXT NOT NULL,
                mime TEXT NOT NULL,
                size INTEGER NOT NULL CHECK (size > 0),
                sha256 TEXT NOT NULL,
                state TEXT NOT NULL,
                event_id TEXT,
                viewer_access INTEGER NOT NULL DEFAULT 0,
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL,
                PRIMARY KEY (room_id, upload_id),
                UNIQUE (room_id, attachment_id)
            );
            CREATE TABLE IF NOT EXISTS hosted_room_attachment_recipients (
                room_id TEXT NOT NULL,
                attachment_id TEXT NOT NULL,
                event_id TEXT NOT NULL,
                recipient_member_id TEXT NOT NULL,
                PRIMARY KEY (room_id, attachment_id, event_id, recipient_member_id)
            );",
        )
        .map_err(store_error)
}

fn open_attachment_db(profile_root: &Path) -> Result<rusqlite::Connection, String> {
    let connection = open_room_db(profile_root)?;
    ensure_attachment_schema(&connection)?;
    Ok(connection)
}

fn attachment_dir(profile_root: &Path) -> PathBuf {
    shared_db_path(profile_root)
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("hosted-room-attachments")
}

fn blob_path(profile_root: &Path, sha256: &str) -> PathBuf {
    attachment_dir(profile_root).join(format!("blob_{sha256}"))
}

fn write_private_file(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(mut file) => {
            file.write_all(data)?;
            file.sync_all()
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn record_from_row(
    row: &rusqlite::Row<'_>,
    idempotent: bool,
) -> rusqlite::Result<AttachmentRecord> {
    Ok(AttachmentRecord {
        attachment_id: row.get(0)?,
        kind: row.get(1)?,
        name: row.get(2)?,
        mime: row.get(3)?,
        size: row.get::<_, i64>(4)? as usize,
        sha256: row.get(5)?,
        state: row.get(6)?,
        event_id: row.get(7)?,
        idempotent,
    })
}

const SELECT_ATTACHMENT: &str = "SELECT attachment_id, kind, name, mime, size, sha256, state, event_id \
     FROM hosted_room_attachments WHERE room_id = ?1 AND upload_id = ?2";

fn require_live_room(connection: &rusqlite::Connection, room_id: &str) -> Result<(), String> {
    let row: Option<Option<f64>> = connection
        .query_row(
            "SELECT disbanded_at FROM hosted_rooms WHERE room_id = ?1",
            [room_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(store_error)?;
    match row {
        Some(None) => Ok(()),
        Some(Some(_)) => Err("hosted room was disbanded".to_owned()),
        None => Err("hosted room not found".to_owned()),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn put_attachment(
    profile_root: &Path,
    room_id: &str,
    upload_id: &str,
    kind: &str,
    name: &str,
    mime: &str,
    data: &[u8],
    now: f64,
) -> Result<AttachmentRecord, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let upload_id = validate_identifier(upload_id, "upload_id")?;
    let kind = validate_kind(kind)?;
    let name = validate_name(name)?;
    let mime = validate_mime(mime)?;
    if data.is_empty() {
        return Err("attachment bytes must not be empty".to_owned());
    }
    if data.len() > MAX_ATTACHMENT_BYTES {
        return Err("attachment exceeds the per-file size limit".to_owned());
    }
    validate_mime_kind(data, &kind, &mime)?;
    let sha256 = hex(&Sha256::digest(data));
    let mut connection = open_attachment_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    require_live_room(&transaction, &room_id)?;
    if let Some(existing) = transaction
        .query_row(SELECT_ATTACHMENT, params![room_id, upload_id], |row| {
            record_from_row(row, false)
        })
        .optional()
        .map_err(store_error)?
    {
        if existing.kind == kind
            && existing.name == name
            && existing.mime == mime
            && existing.size == data.len()
            && existing.sha256 == sha256
        {
            transaction.commit().map_err(store_error)?;
            return Ok(AttachmentRecord {
                idempotent: true,
                ..existing
            });
        }
        return Err("upload_id was already used with different content".to_owned());
    }
    fs::create_dir_all(attachment_dir(profile_root)).map_err(store_error)?;
    write_private_file(&blob_path(profile_root, &sha256), data).map_err(store_error)?;
    let attachment_id = format!("att_{}", uuid::Uuid::new_v4().simple());
    transaction
        .execute(
            "INSERT INTO hosted_room_attachments(room_id, upload_id, attachment_id, kind, \
             name, mime, size, sha256, state, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'uploading', ?9, ?9)",
            params![
                room_id,
                upload_id,
                attachment_id,
                kind,
                name,
                mime,
                data.len() as i64,
                sha256,
                now
            ],
        )
        .map_err(store_error)?;
    let record = transaction
        .query_row(SELECT_ATTACHMENT, params![room_id, upload_id], |row| {
            record_from_row(row, false)
        })
        .map_err(store_error)?;
    transaction.commit().map_err(store_error)?;
    Ok(record)
}

#[allow(clippy::type_complexity)]
pub fn commit_attachment_message(
    profile_root: &Path,
    room_id: &str,
    event_id: &str,
    manifest: &[AttachmentManifestEntry],
    recipient_member_ids: &[String],
    viewer_access: bool,
    now: f64,
) -> Result<Vec<AttachmentRecord>, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let event_id = validate_identifier(event_id, "event_id")?;
    let normalized = validate_manifest(manifest)?;
    if recipient_member_ids.is_empty() {
        return Err("attachment commitment requires recipient ids".to_owned());
    }
    let mut recipients = Vec::with_capacity(recipient_member_ids.len());
    let mut seen = HashSet::new();
    for member_id in recipient_member_ids {
        let member_id = validate_identifier(member_id, "recipient_member_id")?;
        if !seen.insert(member_id.clone()) {
            return Err("recipient ids must be unique".to_owned());
        }
        recipients.push(member_id);
    }
    let mut connection = open_attachment_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    require_live_room(&transaction, &room_id)?;
    let mut committed = Vec::with_capacity(normalized.len());
    for entry in &normalized {
        let stored: Option<(
            String,
            String,
            String,
            String,
            i64,
            String,
            String,
            Option<String>,
            f64,
        )> = transaction
            .query_row(
                "SELECT attachment_id, kind, name, mime, size, sha256, state, event_id, created_at \
                     FROM hosted_room_attachments WHERE room_id = ?1 AND attachment_id = ?2",
                params![room_id, entry.attachment_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                    ))
                },
            )
            .optional()
            .map_err(store_error)?;
        let Some((attachment_id, kind, name, mime, size, _sha, state, event, created_at)) = stored
        else {
            return Err("attachment was not uploaded for this room".to_owned());
        };
        if kind != entry.kind
            || name != entry.name
            || mime != entry.mime
            || size != entry.size as i64
        {
            return Err("attachment manifest does not match the upload".to_owned());
        }
        if state == "committed" {
            if event.as_deref() == Some(event_id.as_str()) {
                let record = transaction
                    .query_row(
                        "SELECT attachment_id, kind, name, mime, size, sha256, state, event_id \
                         FROM hosted_room_attachments WHERE room_id = ?1 AND attachment_id = ?2",
                        params![room_id, attachment_id],
                        |row| record_from_row(row, true),
                    )
                    .map_err(store_error)?;
                committed.push(record);
                continue;
            }
            return Err("attachment was already committed to another event".to_owned());
        }
        if created_at + UNCOMMITTED_TTL_SECONDS <= now {
            return Err("attachment upload has expired".to_owned());
        }
        transaction
            .execute(
                "UPDATE hosted_room_attachments SET state = 'committed', event_id = ?3, \
                 viewer_access = ?4, updated_at = ?5 WHERE room_id = ?1 AND attachment_id = ?2",
                params![
                    room_id,
                    attachment_id,
                    event_id,
                    if viewer_access { 1 } else { 0 },
                    now
                ],
            )
            .map_err(store_error)?;
        for recipient in &recipients {
            transaction
                .execute(
                    "INSERT OR IGNORE INTO hosted_room_attachment_recipients(room_id, \
                     attachment_id, event_id, recipient_member_id) VALUES (?1, ?2, ?3, ?4)",
                    params![room_id, attachment_id, event_id, recipient],
                )
                .map_err(store_error)?;
        }
        let record = transaction
            .query_row(
                "SELECT attachment_id, kind, name, mime, size, sha256, state, event_id \
                 FROM hosted_room_attachments WHERE room_id = ?1 AND attachment_id = ?2",
                params![room_id, attachment_id],
                |row| record_from_row(row, false),
            )
            .map_err(store_error)?;
        committed.push(record);
    }
    transaction.commit().map_err(store_error)?;
    Ok(committed)
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::type_complexity)]
pub fn read_attachment(
    profile_root: &Path,
    room_id: &str,
    attachment_id: &str,
    recipient_member_id: Option<&str>,
    event_id: Option<&str>,
    viewer: bool,
    authority_gateway_id: &str,
    authority_epoch: i64,
    now: f64,
) -> Result<AttachmentData, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let attachment_id = validate_attachment_id(attachment_id)?;
    let event_filter = event_id
        .map(|event| validate_identifier(event, "event_id"))
        .transpose()?;
    let connection = open_attachment_db(profile_root)?;
    if viewer {
        let current: Option<(String, i64, Option<f64>)> = connection
            .query_row(
                "SELECT authority_gateway_id, authority_epoch, disbanded_at FROM hosted_rooms \
                 WHERE room_id = ?1",
                [&room_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(store_error)?;
        let Some((gateway, epoch, disbanded_at)) = current else {
            return Err("Group Chat viewer authority changed".to_owned());
        };
        if disbanded_at.is_some() || gateway != authority_gateway_id || epoch != authority_epoch {
            return Err("Group Chat viewer authority changed".to_owned());
        }
    }
    let stored: Option<(
        String,
        String,
        String,
        String,
        i64,
        String,
        String,
        Option<String>,
        bool,
    )> = connection
        .query_row(
            "SELECT attachment_id, kind, name, mime, size, sha256, state, event_id, viewer_access \
                 FROM hosted_room_attachments WHERE room_id = ?1 AND attachment_id = ?2",
            params![room_id, attachment_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get::<_, i64>(8)? != 0,
                ))
            },
        )
        .optional()
        .map_err(store_error)?;
    let Some((attachment_id, kind, name, mime, size, sha256, state, owner_event, viewer_access)) =
        stored
    else {
        return Err("attachment not found".to_owned());
    };
    if state != "committed" {
        return Err("attachment is not committed for this room".to_owned());
    }
    let Some(owner_event) = owner_event else {
        return Err("attachment is not committed for this room".to_owned());
    };
    if let Some(filter) = event_filter.as_deref()
        && filter != owner_event
    {
        return Err("attachment is not owned by this room event".to_owned());
    }
    // The room event must actually publish the attachment commitment.
    let event_payload: Option<String> = connection
        .query_row(
            "SELECT payload_json FROM hosted_room_events WHERE room_id = ?1 AND event_id = ?2",
            params![room_id, owner_event],
            |row| row.get(0),
        )
        .optional()
        .map_err(store_error)?;
    let Some(event_payload) = event_payload else {
        return Err("attachment is not published in this room".to_owned());
    };
    let published: bool = serde_json::from_str::<serde_json::Value>(&event_payload)
        .ok()
        .and_then(|value| value.get("attachments").and_then(|a| a.as_array()).cloned())
        .is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry
                    .get("attachment_id")
                    .and_then(serde_json::Value::as_str)
                    == Some(attachment_id.as_str())
            })
        });
    if !published {
        return Err("attachment is not published in this room".to_owned());
    }
    if viewer {
        if !viewer_access {
            return Err("attachment is unavailable to Group Chat viewers".to_owned());
        }
    } else {
        let recipient = recipient_member_id
            .map(|member| validate_identifier(member, "recipient_member_id"))
            .transpose()?;
        let Some(recipient) = recipient else {
            return Err("attachment is unavailable to this recipient".to_owned());
        };
        let allowed: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM hosted_room_attachment_recipients \
                 WHERE room_id = ?1 AND attachment_id = ?2 AND event_id = ?3 \
                 AND recipient_member_id = ?4)",
                params![room_id, attachment_id, owner_event, recipient],
                |row| row.get(0),
            )
            .map_err(store_error)?;
        if !allowed {
            return Err("attachment is unavailable to this recipient".to_owned());
        }
    }
    let _ = now;
    let bytes = fs::read(blob_path(profile_root, &sha256))
        .map_err(|_| "canonical attachment blob is unavailable".to_owned())?;
    if bytes.len() != size as usize {
        return Err("canonical attachment blob size changed".to_owned());
    }
    if hex(&Sha256::digest(&bytes)) != sha256 {
        return Err("canonical attachment blob failed SHA-256 validation".to_owned());
    }
    Ok(AttachmentData {
        attachment: AttachmentRecord {
            attachment_id,
            kind,
            name,
            mime,
            size: size as usize,
            sha256,
            state,
            event_id: Some(owner_event),
            idempotent: false,
        },
        data: bytes,
    })
}

/// Return a failed pre-event commitment to its bounded `uploading` state.
pub fn abort_attachment_commit(
    profile_root: &Path,
    room_id: &str,
    event_id: &str,
    attachment_ids: &[String],
    now: f64,
) -> Result<usize, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let event_id = validate_identifier(event_id, "event_id")?;
    let ids = attachment_ids
        .iter()
        .map(|id| validate_attachment_id(id))
        .collect::<Result<Vec<_>, _>>()?;
    let mut connection = open_attachment_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    let mut transitioned = 0;
    for attachment_id in ids {
        transaction
            .execute(
                "DELETE FROM hosted_room_attachment_recipients WHERE room_id = ?1 \
                 AND attachment_id = ?2 AND event_id = ?3",
                params![room_id, attachment_id, event_id],
            )
            .map_err(store_error)?;
        transitioned += transaction
            .execute(
                "UPDATE hosted_room_attachments SET state = 'uploading', event_id = NULL, \
                 viewer_access = 0, updated_at = ?4 WHERE room_id = ?1 AND attachment_id = ?2 \
                 AND event_id = ?3 AND state = 'committed'",
                params![room_id, attachment_id, event_id, now],
            )
            .map_err(store_error)?;
    }
    transaction.commit().map_err(store_error)?;
    Ok(transitioned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosted_room_log::{
        append_hosted_room_event, claim_hosted_room_authority, create_hosted_room,
    };

    fn setup() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("p");
        std::fs::create_dir_all(&root).unwrap();
        create_hosted_room(&root, "room", "Room", "[]", "gw", 10.0).unwrap();
        (dir, root)
    }

    #[test]
    fn manifest_policy_rejects_traversal_mime_and_size_violations() {
        let valid = AttachmentManifestEntry {
            attachment_id: format!("att_{}", "a".repeat(32)),
            kind: "file".into(),
            name: "notes.txt".into(),
            size: 5,
            mime: "text/plain".into(),
        };
        assert!(validate_manifest(std::slice::from_ref(&valid)).is_ok());
        let traversal = AttachmentManifestEntry {
            name: "../secret".into(),
            ..valid.clone()
        };
        assert!(validate_manifest(&[traversal]).is_err());
        let bad_image = AttachmentManifestEntry {
            kind: "image".into(),
            mime: "application/pdf".into(),
            ..valid.clone()
        };
        assert!(validate_manifest(&[bad_image]).is_err());
        let huge = AttachmentManifestEntry {
            size: MAX_ATTACHMENT_BYTES + 1,
            ..valid.clone()
        };
        assert!(validate_manifest(&[huge]).is_err());
        assert!(validate_manifest(&vec![valid; 9]).is_err());
    }

    #[test]
    fn upload_commit_read_and_viewer_authority_fence() {
        let (_dir, root) = setup();
        let data = b"hello";
        let record = put_attachment(
            &root,
            "room",
            "up-1",
            "file",
            "a.txt",
            "text/plain",
            data,
            110.0,
        )
        .unwrap();
        assert_eq!(record.state, "uploading");
        assert!(
            put_attachment(
                &root,
                "room",
                "up-1",
                "file",
                "a.txt",
                "text/plain",
                b"other",
                111.0
            )
            .is_err()
        );
        let manifest = vec![AttachmentManifestEntry {
            attachment_id: record.attachment_id.clone(),
            kind: record.kind.clone(),
            name: record.name.clone(),
            size: record.size,
            mime: record.mime.clone(),
        }];
        commit_attachment_message(
            &root,
            "room",
            "e1",
            &manifest,
            &["m1".to_owned()],
            true,
            120.0,
        )
        .unwrap();
        // Before publication the event cannot read the attachment.
        assert!(
            read_attachment(
                &root,
                "room",
                &record.attachment_id,
                Some("m1"),
                Some("e1"),
                false,
                "gw",
                1,
                130.0
            )
            .unwrap_err()
            .contains("not published")
        );
        let payload = serde_json::json!({"text": "hi", "attachments": manifest}).to_string();
        append_hosted_room_event(
            &root,
            "room",
            "e1",
            "message.user",
            r#"{"kind":"user","id":"u1"}"#,
            &payload,
            "gw",
            1,
            None,
            125.0,
        )
        .unwrap();
        let saved = read_attachment(
            &root,
            "room",
            &record.attachment_id,
            Some("m1"),
            Some("e1"),
            false,
            "gw",
            1,
            130.0,
        )
        .unwrap();
        assert_eq!(saved.data, data);
        assert!(
            read_attachment(
                &root,
                "room",
                &record.attachment_id,
                Some("m2"),
                Some("e1"),
                false,
                "gw",
                1,
                130.0
            )
            .is_err()
        );
        assert!(
            read_attachment(
                &root,
                "room",
                &record.attachment_id,
                None,
                Some("e1"),
                true,
                "gw",
                1,
                130.0
            )
            .is_ok()
        );
        claim_hosted_room_authority(&root, "room", "gw", 1, "gw-2", "claim", 140.0).unwrap();
        assert!(
            read_attachment(
                &root,
                "room",
                &record.attachment_id,
                None,
                Some("e1"),
                true,
                "gw",
                1,
                141.0
            )
            .unwrap_err()
            .contains("viewer authority changed")
        );
    }

    #[test]
    fn corrupted_blob_fails_integrity_check() {
        let (_dir, root) = setup();
        let record = put_attachment(
            &root,
            "room",
            "up-1",
            "file",
            "a.txt",
            "text/plain",
            b"hello",
            110.0,
        )
        .unwrap();
        let manifest = vec![AttachmentManifestEntry {
            attachment_id: record.attachment_id.clone(),
            kind: record.kind.clone(),
            name: record.name.clone(),
            size: record.size,
            mime: record.mime.clone(),
        }];
        commit_attachment_message(
            &root,
            "room",
            "e1",
            &manifest,
            &["m1".to_owned()],
            false,
            120.0,
        )
        .unwrap();
        append_hosted_room_event(
            &root,
            "room",
            "e1",
            "message.user",
            r#"{"kind":"user","id":"u1"}"#,
            &serde_json::json!({"attachments": manifest}).to_string(),
            "gw",
            1,
            None,
            125.0,
        )
        .unwrap();
        fs::write(blob_path(&root, &record.sha256), b"jello").unwrap();
        assert!(
            read_attachment(
                &root,
                "room",
                &record.attachment_id,
                Some("m1"),
                Some("e1"),
                false,
                "gw",
                1,
                130.0
            )
            .unwrap_err()
            .contains("SHA-256")
        );
    }

    #[test]
    fn abort_returns_unpublished_commit_to_uploading() {
        let (_dir, root) = setup();
        let record = put_attachment(
            &root,
            "room",
            "up-abort",
            "file",
            "a.txt",
            "text/plain",
            b"hello",
            110.0,
        )
        .unwrap();
        let manifest = vec![AttachmentManifestEntry {
            attachment_id: record.attachment_id.clone(),
            kind: record.kind.clone(),
            name: record.name.clone(),
            size: record.size,
            mime: record.mime.clone(),
        }];
        commit_attachment_message(
            &root,
            "room",
            "e-abort",
            &manifest,
            &["m1".to_owned()],
            true,
            120.0,
        )
        .unwrap();
        assert_eq!(
            abort_attachment_commit(
                &root,
                "room",
                "e-abort",
                std::slice::from_ref(&record.attachment_id),
                121.0
            )
            .unwrap(),
            1
        );
        assert!(
            read_attachment(
                &root,
                "room",
                &record.attachment_id,
                Some("m1"),
                Some("e-abort"),
                false,
                "gw",
                1,
                122.0
            )
            .unwrap_err()
            .contains("not committed")
        );
    }
}
