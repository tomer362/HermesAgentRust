//! Shared `/save` snapshot rendering behind `session.export` and `session.save`.
//!
//! The snapshot builder and JSON/Markdown/HTML renderers live in `hermes_tools::session_export` so
//! the CLI `/save` slash command and these RPCs produce the same bytes.

use std::path::Path;

use hermes_contracts::{Message, SessionId};
use hermes_tools::session_export::{
    build_snapshot, default_save_filename, normalize_save_format, render,
};
use serde_json::Value;

use crate::files;
use crate::host;
use crate::protocol::{RpcError, refusal, refusal_detail};

const MAX_MESSAGES: usize = 10_000;
const MAX_EXPORT_BYTES: usize = 16 * 1024 * 1024;

const E_EXPORT: i32 = 5000;

struct Prepared {
    id: SessionId,
    metadata: hermes_sqlite::SessionExportMetadata,
    rows: Vec<hermes_sqlite::SessionExportMessage>,
    fallback: Vec<Message>,
}

async fn prepare(
    profile_root: &Path,
    session_id: &str,
    live_messages: Option<Vec<Message>>,
) -> Result<Prepared, RpcError> {
    let id: SessionId = session_id
        .parse()
        .map_err(|_| refusal_detail("not_found", "not_found", None, None))?;
    let metadata = hermes_sqlite::session_export_metadata(profile_root.to_path_buf(), id.clone())
        .await
        .map_err(|error| refusal_detail("storage_unavailable", error.to_string(), None, None))?;
    let rows = hermes_sqlite::session_export_messages(profile_root.to_path_buf(), id.clone())
        .await
        .map_err(|error| refusal_detail("storage_unavailable", error.to_string(), None, None))?;
    let fallback = if rows.is_empty() {
        live_messages.unwrap_or_default()
    } else {
        Vec::new()
    };
    if metadata.is_none() && rows.is_empty() && fallback.is_empty() {
        return Err(refusal_detail("not_found", "not_found", None, None));
    }
    if rows.len() + fallback.len() > MAX_MESSAGES {
        return Err(refusal_detail(
            "export_too_large",
            "export_too_large",
            None,
            None,
        ));
    }
    Ok(Prepared {
        id,
        metadata: metadata.unwrap_or_default(),
        rows,
        fallback,
    })
}

pub(crate) async fn handle(
    server: &crate::RpcServer,
    method: &str,
    params: &serde_json::Map<String, Value>,
) -> Result<Value, RpcError> {
    let session_id = params
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if session_id.is_empty() {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("session_id"),
            None,
        ));
    }
    let profile = params
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !profile.is_empty() && !host::profile_matches(server.profile_root(), profile) {
        return Err(refusal("profile_mismatch"));
    }
    let live = server.live_session(&session_id);
    let (messages, model, provider) = if let Some(session) = live {
        let state = session
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        (
            Some(state.messages),
            state.model.filter(|model| !model.is_empty()),
            state.provider.filter(|provider| !provider.is_empty()),
        )
    } else {
        (None, None, None)
    };
    let root = server.profile_root();
    if method == "session.save" {
        save(
            root,
            &session_id,
            messages,
            model.as_deref(),
            provider.as_deref(),
        )
        .await
    } else {
        export(
            root,
            &session_id,
            params,
            messages,
            model.as_deref(),
            provider.as_deref(),
        )
        .await
    }
}

pub(crate) async fn export(
    profile_root: &Path,
    session_id: &str,
    params: &serde_json::Map<String, Value>,
    live_messages: Option<Vec<Message>>,
    live_model: Option<&str>,
    live_provider: Option<&str>,
) -> Result<Value, RpcError> {
    let raw_format = match params.get("format") {
        None | Some(Value::Null) => "json",
        Some(Value::String(text)) => text.as_str(),
        Some(_) => {
            return Err(refusal_detail(
                "invalid_params",
                "invalid_params",
                Some("format"),
                None,
            ));
        }
    };
    let Some(format) = normalize_save_format(raw_format) else {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("format"),
            None,
        ));
    };
    let redact = match params.get("redact") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err(refusal_detail(
                "invalid_params",
                "invalid_params",
                Some("redact"),
                None,
            ));
        }
    };
    let prepared = prepare(profile_root, session_id, live_messages).await?;
    let mut snapshot = build_snapshot(
        &prepared.id,
        &prepared.metadata,
        &prepared.rows,
        &prepared.fallback,
        live_model,
        live_provider,
    );
    let content = render(&mut snapshot, format, redact)
        .map_err(|error| RpcError::new(E_EXPORT, format!("session export failed: {error:#}")))?;
    if content.len() > MAX_EXPORT_BYTES {
        return Err(refusal_detail(
            "export_too_large",
            "export_too_large",
            None,
            None,
        ));
    }
    let filename = default_save_filename(prepared.id.as_str(), format);
    Ok(serde_json::json!({
        "format": format,
        "filename": filename,
        "content": content,
    }))
}

pub(crate) async fn save(
    profile_root: &Path,
    session_id: &str,
    live_messages: Option<Vec<Message>>,
    live_model: Option<&str>,
    live_provider: Option<&str>,
) -> Result<Value, RpcError> {
    let prepared = prepare(profile_root, session_id, live_messages).await?;
    let mut snapshot = build_snapshot(
        &prepared.id,
        &prepared.metadata,
        &prepared.rows,
        &prepared.fallback,
        live_model,
        live_provider,
    );
    let content = render(&mut snapshot, "json", false).map_err(|error| {
        RpcError::new(E_EXPORT, format!("failed to save transcript: {error:#}"))
    })?;
    if content.len() > MAX_EXPORT_BYTES {
        return Err(refusal_detail(
            "export_too_large",
            "export_too_large",
            None,
            None,
        ));
    }
    let dir = profile_root.join("sessions").join("saved");
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let base = format!("hermes_conversation_{stamp}");
    let mut path = dir.join(format!("{base}.json"));
    let mut suffix = 2u32;
    loop {
        match files::atomic_create_new(&path, content.as_bytes()) {
            Ok(true) => break,
            Ok(false) => {
                path = dir.join(format!("{base}_{suffix}.json"));
                suffix += 1;
            }
            Err(error) => {
                return Err(refusal_detail(
                    "storage_unavailable",
                    format!("failed to save {}: {error}", path.display()),
                    None,
                    None,
                ));
            }
        }
    }
    Ok(serde_json::json!({"file": path.to_string_lossy()}))
}
