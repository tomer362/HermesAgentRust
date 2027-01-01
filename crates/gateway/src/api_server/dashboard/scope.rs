//! Dashboard profile-scope resolution shared by PTY, console, workspaces and WebSocket routes.
//!
//! Mirrors upstream `_resolve_profile_dir` / `_profile_scope`: `None`/empty/`current` mean the
//! listener's own profile; a named existing profile resolves under the host state root. The
//! running listener still serves one profile for RPC/chat routes, while file-backed console
//! and workspace views may scope to a sibling profile's directory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use axum::response::Response;

use super::super::GatewayState;
use super::json_error;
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
    RunsElsewhere(String),
    Internal(String),
}

impl ProfileScopeError {
    pub(super) fn status(&self) -> StatusCode {
        match self {
            Self::Invalid(_) => StatusCode::BAD_REQUEST,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::RunsElsewhere(_) => StatusCode::CONFLICT,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub(super) fn detail(&self) -> &str {
        match self {
            Self::Invalid(message)
            | Self::NotFound(message)
            | Self::RunsElsewhere(message)
            | Self::Internal(message) => message,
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
    resolve_requested_inner(state, requested, allow_sibling, false)
}

/// `resolve_requested` for routes that run profile work (cron, session/file, Webapp, session
/// tickets): a profile a plugin runs elsewhere answers 409 like upstream `_cron_profile_home`.
pub(super) fn resolve_requested_gated(
    state: &GatewayState,
    requested: Option<&str>,
    allow_sibling: bool,
) -> Result<ProfileScope, ProfileScopeError> {
    resolve_requested_inner(state, requested, allow_sibling, true)
}

fn resolve_requested_inner(
    state: &GatewayState,
    requested: Option<&str>,
    allow_sibling: bool,
    gate_run_elsewhere: bool,
) -> Result<ProfileScope, ProfileScopeError> {
    let served = served_profile_name(state);
    if is_current(requested) {
        return gated_scope(
            ProfileScope {
                name: served,
                root: state.profile_root.clone(),
            },
            gate_run_elsewhere,
        );
    }
    let raw = requested.unwrap_or("").trim();
    if raw.eq_ignore_ascii_case(&served) {
        return gated_scope(
            ProfileScope {
                name: served,
                root: state.profile_root.clone(),
            },
            gate_run_elsewhere,
        );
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
    gated_scope(
        ProfileScope {
            name,
            root: details.path,
        },
        gate_run_elsewhere,
    )
}

fn gated_scope(
    scope: ProfileScope,
    gate_run_elsewhere: bool,
) -> Result<ProfileScope, ProfileScopeError> {
    if gate_run_elsewhere
        && let Some(entry) =
            hermes_config::profiles_run_elsewhere::run_elsewhere_for_home(&scope.root)
    {
        return Err(ProfileScopeError::RunsElsewhere(entry.message()));
    }
    Ok(scope)
}

/// All local profile homes in deterministic order: `default` first, then the served profile,
/// then sibling profiles by name. The served profile is always included even when it has no
/// roster entry (standalone/custom state root).
pub(super) fn profile_homes(state: &GatewayState) -> Vec<(String, PathBuf)> {
    let served = served_profile_name(state);
    let root = state_root(&state.profile_root);
    let mut homes =
        crate::cron_ticker::enumerate_profile_homes(&root, &served, &state.profile_root);
    let served_canonical = state
        .profile_root
        .canonicalize()
        .unwrap_or_else(|_| state.profile_root.clone());
    if !homes
        .iter()
        .any(|(_, home)| home == &served_canonical || home == &state.profile_root)
    {
        homes.push((served.clone(), served_canonical));
    }
    let mut seen_roots = std::collections::HashSet::new();
    homes.retain(|(_, home)| seen_roots.insert(home.clone()));
    homes.sort_by(|left, right| {
        let rank = |name: &str| {
            if name == "default" {
                0
            } else if name == served {
                1
            } else {
                2
            }
        };
        rank(&left.0)
            .cmp(&rank(&right.0))
            .then_with(|| left.0.cmp(&right.0))
    });
    homes
}

/// Resolve the optional `?profile=` query selected for a read or bounded mutation route.
/// `None`/empty/`current` selects the served profile; a named sibling requires `allow_sibling`
/// and otherwise answers the scope's 404/400 JSON error.
pub(super) fn resolve_query(
    state: &GatewayState,
    query: &HashMap<String, String>,
    allow_sibling: bool,
) -> Result<ProfileScope, Response> {
    resolve_requested(
        state,
        query.get("profile").map(String::as_str),
        allow_sibling,
    )
    .map_err(|error| json_error(error.status(), error.detail()))
}

/// `resolve_query` for profile-work routes (`_cron_profile_home` gating).
pub(super) fn resolve_query_gated(
    state: &GatewayState,
    query: &HashMap<String, String>,
    allow_sibling: bool,
) -> Result<ProfileScope, Response> {
    resolve_requested_gated(
        state,
        query.get("profile").map(String::as_str),
        allow_sibling,
    )
    .map_err(|error| json_error(error.status(), error.detail()))
}
