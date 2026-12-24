//! Dashboard profile-scope resolution shared by PTY, console, workspaces and WebSocket routes.
//!
//! Mirrors upstream `_resolve_profile_dir` / `_profile_scope`: `None`/empty/`current` mean the
//! listener's own profile; a named existing profile resolves under the host state root. The
//! running listener still serves one profile for RPC/chat routes, while file-backed console
//! and workspace views may scope to a sibling profile's directory.

use std::path::{Path, PathBuf};

use axum::http::StatusCode;

use super::super::GatewayState;
use hermes_config::profiles::{Profiles, normalize_name};

#[derive(Clone, Debug)]
pub(super) struct ProfileScope {
    pub(super) name: String,
    pub(super) root: PathBuf,
}

#[derive(Debug)]
pub(super) enum ProfileScopeError {
    Invalid(String),
    NotFound(String),
    Internal(String),
}

impl ProfileScopeError {
    pub(super) fn status(&self) -> StatusCode {
        match self {
            Self::Invalid(_) => StatusCode::BAD_REQUEST,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub(super) fn detail(&self) -> &str {
        match self {
            Self::Invalid(message) | Self::NotFound(message) | Self::Internal(message) => message,
        }
    }
}

pub(super) fn state_root(profile_root: &Path) -> PathBuf {
    let Some(parent) = profile_root.parent() else {
        return profile_root.to_path_buf();
    };
    if parent.file_name().and_then(|name| name.to_str()) == Some("profiles") {
        parent
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    } else {
        profile_root.to_path_buf()
    }
}

pub(super) fn served_profile_name(state: &GatewayState) -> String {
    state
        .profile_name
        .clone()
        .or_else(|| super::super::selected_profile_name(&state.profile_root))
        .unwrap_or_else(|| "default".to_owned())
}

fn is_current(requested: Option<&str>) -> bool {
    let requested = requested.unwrap_or("").trim();
    requested.is_empty() || requested.eq_ignore_ascii_case("current")
}

pub(super) fn resolve_requested(
    state: &GatewayState,
    requested: Option<&str>,
    allow_sibling: bool,
) -> Result<ProfileScope, ProfileScopeError> {
    let served = served_profile_name(state);
    if is_current(requested) {
        return Ok(ProfileScope {
            name: served,
            root: state.profile_root.clone(),
        });
    }
    let raw = requested.unwrap_or("").trim();
    if raw.eq_ignore_ascii_case(&served) {
        return Ok(ProfileScope {
            name: served,
            root: state.profile_root.clone(),
        });
    }
    if !allow_sibling {
        return Err(ProfileScopeError::NotFound(format!(
            "Profile '{raw}' is not served by this listener."
        )));
    }
    let name =
        normalize_name(raw).map_err(|error| ProfileScopeError::Invalid(error.to_string()))?;
    let profiles = Profiles::at(state_root(&state.profile_root))
        .map_err(|error| ProfileScopeError::Internal(error.to_string()))?;
    let details = profiles
        .show_details(&name)
        .map_err(|_| ProfileScopeError::NotFound(format!("Profile '{name}' does not exist.")))?;
    Ok(ProfileScope {
        name,
        root: details.path,
    })
}
