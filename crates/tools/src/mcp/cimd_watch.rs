//! Live reconciliation and config watching for the profile's saved self-hosted CIMD document.
//!
//! [`super::cimd::publish_profile_document_for_config`] publishes when a CIMD login actually
//! presents the hosted document, and the CLI can publish explicitly. A profile whose
//! `mcp_servers.<name>.oauth` config changes afterwards (a new `client_metadata_url`, `cimd:
//! false`, a pinned client/redirect, or a switch back to the built-in default) otherwise kept
//! serving the stale saved file until the next login or CLI publish. [`reconcile_profile_cimd_document`]
//! closes that gap deterministically and [`CimdConfigWatch`] drives it from config content
//! changes when a long-running gateway is serving the public document route.
//!
//! Selection matches the CLI's config lookup: the first server (sorted name order) declaring an
//! `oauth.client_metadata_url`, else the first server with `auth: oauth`. A profile with no OAuth
//! entry leaves a manually published document untouched; an OAuth entry that disables/pins CIMD
//! removes the saved document so the dashboard falls back to the built-in default.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::cimd::{
    load_profile_document, profile_cimd_path, profile_document_for_config, publish_profile_document,
};
use super::config::{OAuthConfig, ServerConfig, try_load_servers};
use super::content::sanitize_error;

const MAX_ERROR_CHARS: usize = 400;
const MAX_CONFIG_CHARS: usize = 4 * 1024 * 1024;

/// Outcome of reconciling the saved profile CIMD document with the profile's current config.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CimdRebindOutcome {
    /// The saved document already matches the config, or there is nothing to bind.
    Unchanged,
    /// A saved document was written/replaced to match config.
    Published {
        client_id: String,
        location: String,
        bytes: usize,
    },
    /// An existing saved document was removed because the OAuth config disables/pins CIMD.
    Removed { path: String },
}

impl CimdRebindOutcome {
    /// Stable short label for logs/tests (`unchanged`, `published`, `removed`).
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Published { .. } => "published",
            Self::Removed { .. } => "removed",
        }
    }
}

fn bounded_error(error: &str) -> String {
    let sanitized = sanitize_error(error);
    if sanitized.trim().is_empty() {
        "error".to_owned()
    } else {
        sanitized.chars().take(MAX_ERROR_CHARS).collect()
    }
}

fn selected_oauth_config(servers: &BTreeMap<String, ServerConfig>) -> Option<OAuthConfig> {
    servers
        .values()
        .find(|server| {
            server
                .oauth
                .client_metadata_url
                .as_deref()
                .map(str::trim)
                .is_some_and(|url| !url.is_empty())
        })
        .or_else(|| servers.values().find(|server| server.is_oauth()))
        .map(|server| server.oauth.clone())
}

/// Reconcile the saved `<profile>/oauth/client-metadata.json` against `<profile>/config.yaml`.
///
/// Malformed config or a failed config read returns `Err` so callers keep the last saved
/// document instead of deleting it on a transient edit. When the profile has no OAuth MCP entry
/// a manually published document is preserved (`Ok(Unchanged)`).
pub fn reconcile_profile_cimd_document(profile_root: &Path) -> Result<CimdRebindOutcome, String> {
    let source = crate::profile_config::read_config(profile_root)
        .map_err(|error| bounded_error(&format!("could not read profile config: {error:#}")))?;
    reconcile_profile_cimd_document_from_source(profile_root, &source)
}

fn reconcile_profile_cimd_document_from_source(
    profile_root: &Path,
    source: &str,
) -> Result<CimdRebindOutcome, String> {
    if source.chars().count() > MAX_CONFIG_CHARS {
        return Err("profile config is too large to reconcile".to_owned());
    }
    // `parse_servers_with_profile` treats a YAML parse failure as an empty server map; validate
    // first so a broken edit never looks like "no OAuth servers" and clears the saved document.
    hermes_config::schema::Config::parse(source)
        .map_err(|error| bounded_error(&format!("profile config parse failed: {error}")))?;
    let servers = try_load_servers(profile_root).map_err(|error| bounded_error(&error))?;
    let Some(oauth) = selected_oauth_config(&servers) else {
        return Ok(CimdRebindOutcome::Unchanged);
    };
    let desired = profile_document_for_config(&oauth).map_err(|error| bounded_error(&error))?;
    let path = profile_cimd_path(profile_root);
    let saved_exists = path.exists();
    match desired {
        Some(document) => {
            let explicitly_custom = oauth
                .client_metadata_url
                .as_deref()
                .map(str::trim)
                .is_some_and(|url| !url.is_empty());
            // Ordinary default OAuth server edits never create a saved file on their own; a
            // self-hosted URL override or an already saved document does.
            if !saved_exists && !explicitly_custom {
                return Ok(CimdRebindOutcome::Unchanged);
            }
            if load_profile_document(profile_root).as_ref() == Some(&document) {
                return Ok(CimdRebindOutcome::Unchanged);
            }
            let receipt = publish_profile_document(profile_root, &document)
                .map_err(|error| bounded_error(&error))?;
            Ok(CimdRebindOutcome::Published {
                client_id: document.client_id.clone(),
                location: receipt.location,
                bytes: receipt.bytes,
            })
        }
        None => {
            if !saved_exists {
                return Ok(CimdRebindOutcome::Unchanged);
            }
            match std::fs::remove_file(&path) {
                Ok(()) => Ok(CimdRebindOutcome::Removed {
                    path: path.to_string_lossy().into_owned(),
                }),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Ok(CimdRebindOutcome::Unchanged)
                }
                Err(error) => Err(bounded_error(&format!(
                    "could not remove saved CIMD document: {error}"
                ))),
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ConfigVersion {
    Source([u8; 32]),
    Unreadable,
}

fn version_of_source(source: &str) -> ConfigVersion {
    let mut hasher = Sha256::new();
    hasher.update(source.as_bytes());
    let digest = hasher.finalize();
    let mut out = [0_u8; 32];
    out.copy_from_slice(&digest);
    ConfigVersion::Source(out)
}

/// Result of one [`CimdConfigWatch::poll`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CimdWatchPoll {
    /// Config content is unchanged since the previous poll.
    Unchanged,
    /// Config changed and reconciliation ran (the nested outcome may itself be `Unchanged` for
    /// an edit unrelated to OAuth/CIMD).
    Rebound(CimdRebindOutcome),
    /// Config changed but could not be parsed/read or the document could not be updated; the
    /// previous saved document is kept and the same version is retried next poll.
    Failed { error: String, first_time: bool },
}

/// Content-change watcher for a profile's CIMD config. `poll` hashes the raw config text (small,
/// avoids timestamp-resolution misses on same-length edits) and reconciles only on change.
pub struct CimdConfigWatch {
    profile_root: PathBuf,
    baseline: Option<ConfigVersion>,
    failed_version: Option<ConfigVersion>,
}

impl std::fmt::Debug for CimdConfigWatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CimdConfigWatch")
            .field("profile_root", &self.profile_root)
            .field("baselined", &self.baseline.is_some())
            .field("failed", &self.failed_version.is_some())
            .finish()
    }
}

impl CimdConfigWatch {
    /// Start watching `profile_root`; the current config content is the baseline.
    pub fn new(profile_root: impl Into<PathBuf>) -> Self {
        let profile_root = profile_root.into();
        let baseline = crate::profile_config::read_config(&profile_root)
            .ok()
            .map(|source| version_of_source(&source));
        Self {
            profile_root,
            baseline,
            failed_version: None,
        }
    }

    pub fn profile_root(&self) -> &Path {
        &self.profile_root
    }

    /// Poll the profile config; reconcile the saved CIMD document only when its content changed.
    pub fn poll(&mut self) -> CimdWatchPoll {
        match crate::profile_config::read_config(&self.profile_root) {
            Ok(source) => {
                let version = version_of_source(&source);
                if self.baseline.as_ref() == Some(&version) {
                    return CimdWatchPoll::Unchanged;
                }
                let result =
                    reconcile_profile_cimd_document_from_source(&self.profile_root, &source);
                self.apply_poll(version, result)
            }
            Err(error) => {
                let version = ConfigVersion::Unreadable;
                if self.baseline.as_ref() == Some(&version) {
                    return CimdWatchPoll::Unchanged;
                }
                let error = bounded_error(&format!("could not read profile config: {error:#}"));
                self.apply_poll(version, Err(error))
            }
        }
    }

    fn apply_poll(
        &mut self,
        version: ConfigVersion,
        result: Result<CimdRebindOutcome, String>,
    ) -> CimdWatchPoll {
        match result {
            Ok(outcome) => {
                self.baseline = Some(version);
                self.failed_version = None;
                CimdWatchPoll::Rebound(outcome)
            }
            Err(error) => {
                let first_time = self.failed_version.as_ref() != Some(&version);
                self.failed_version = Some(version);
                CimdWatchPoll::Failed { error, first_time }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::cimd::CimdDocument;
    use crate::mcp::oauth::CIMD_CLIENT_METADATA_URL;
    use serde_json::json;

    fn write_config(profile: &Path, body: &str) {
        std::fs::write(profile.join("config.yaml"), body).unwrap();
    }

    fn oauth_config(url: &str) -> String {
        format!(
            "model:\n  default: safe-model\nmcp_servers:\n  remote:\n    url: https://mcp.example.test/mcp\n    auth: oauth\n    oauth:\n      client_metadata_url: {url}\n"
        )
    }

    #[test]
    fn reconcile_publishes_custom_url_rebinds_edits_and_clears_when_ineligible() {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        let first = "https://first.example.test/oauth/client-metadata.json";
        let second = "https://second.example.test/oauth/client-metadata.json";
        write_config(profile, &oauth_config(first));

        let outcome = reconcile_profile_cimd_document(profile).unwrap();
        let CimdRebindOutcome::Published {
            client_id, bytes, ..
        } = outcome
        else {
            panic!("expected published, got {outcome:?}");
        };
        assert_eq!(client_id, first);
        assert!(bytes > 0);
        assert_eq!(load_profile_document(profile).unwrap().client_id, first);
        assert_eq!(
            reconcile_profile_cimd_document(profile).unwrap(),
            CimdRebindOutcome::Unchanged
        );

        write_config(profile, &oauth_config(second));
        let outcome = reconcile_profile_cimd_document(profile).unwrap();
        assert!(matches!(
            outcome,
            CimdRebindOutcome::Published { ref client_id, .. } if client_id == second
        ));
        assert_eq!(load_profile_document(profile).unwrap().client_id, second);

        // Removing the custom URL while keeping the OAuth server rebinds to the default doc.
        write_config(
            profile,
            "model:\n  default: safe-model\nmcp_servers:\n  remote:\n    url: https://mcp.example.test/mcp\n    auth: oauth\n",
        );
        let outcome = reconcile_profile_cimd_document(profile).unwrap();
        assert!(matches!(
            outcome,
            CimdRebindOutcome::Published { ref client_id, .. } if client_id == CIMD_CLIENT_METADATA_URL
        ));
        assert_eq!(
            load_profile_document(profile).unwrap(),
            CimdDocument::hermes_default()
        );

        // cimd: false (or a pinned identity) clears the saved document.
        write_config(
            profile,
            "model:\n  default: safe-model\nmcp_servers:\n  remote:\n    url: https://mcp.example.test/mcp\n    auth: oauth\n    oauth:\n      cimd: false\n",
        );
        let outcome = reconcile_profile_cimd_document(profile).unwrap();
        assert!(matches!(outcome, CimdRebindOutcome::Removed { .. }));
        assert!(!profile_cimd_path(profile).exists());
        assert!(load_profile_document(profile).is_none());
        assert_eq!(
            reconcile_profile_cimd_document(profile).unwrap(),
            CimdRebindOutcome::Unchanged
        );
    }

    #[test]
    fn reconcile_preserves_manual_doc_without_oauth_and_explicit_cimd_customization() {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        let manual = CimdDocument::for_client_id(
            "https://manual.example.test/oauth/client-metadata.json",
            &crate::mcp::CIMD_REDIRECT_HOSTS,
            &crate::mcp::CIMD_PORTS,
        )
        .unwrap();
        publish_profile_document(profile, &manual).unwrap();

        // No OAuth server entry: unrelated config edits leave the manual document untouched.
        write_config(
            profile,
            "model:\n  default: safe-model\nmcp_servers:\n  local:\n    command: npx\n",
        );
        assert_eq!(
            reconcile_profile_cimd_document(profile).unwrap(),
            CimdRebindOutcome::Unchanged
        );
        assert_eq!(load_profile_document(profile).unwrap(), manual);

        // An ordinary OAuth entry without a saved/custom CIMD URL creates no saved file.
        let dir2 = tempfile::tempdir().unwrap();
        write_config(
            dir2.path(),
            "model:\n  default: safe-model\nmcp_servers:\n  remote:\n    url: https://mcp.example.test/mcp\n    auth: oauth\n",
        );
        assert_eq!(
            reconcile_profile_cimd_document(dir2.path()).unwrap(),
            CimdRebindOutcome::Unchanged
        );
        assert!(!profile_cimd_path(dir2.path()).exists());
    }

    #[test]
    fn config_watch_rebinds_on_edit_retries_failures_and_ignores_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        write_config(profile, "model:\n  default: safe-model\n");
        let mut watch = CimdConfigWatch::new(profile);
        assert_eq!(watch.poll(), CimdWatchPoll::Unchanged);
        assert_eq!(watch.profile_root(), profile);

        let first = "https://first.example.test/oauth/client-metadata.json";
        write_config(profile, &oauth_config(first));
        assert!(matches!(
            watch.poll(),
            CimdWatchPoll::Rebound(CimdRebindOutcome::Published { ref client_id, .. })
                if client_id == first
        ));
        assert_eq!(watch.poll(), CimdWatchPoll::Unchanged);
        assert_eq!(load_profile_document(profile).unwrap().client_id, first);

        // Malformed config keeps the saved document and retries the same version on every poll,
        // reporting only the first failure for that version.
        write_config(profile, "mcp_servers: [broken yaml\n");
        match watch.poll() {
            CimdWatchPoll::Failed {
                first_time: true,
                error,
            } => assert!(error.contains("parse failed"), "{error}"),
            other => panic!("expected first failure, got {other:?}"),
        }
        match watch.poll() {
            CimdWatchPoll::Failed {
                first_time: false, ..
            } => {}
            other => panic!("expected repeated failure, got {other:?}"),
        }
        assert_eq!(load_profile_document(profile).unwrap().client_id, first);

        // A fixed config rebinds the document to the new URL.
        let second = "https://second.example.test/oauth/client-metadata.json";
        write_config(profile, &oauth_config(second));
        assert!(matches!(
            watch.poll(),
            CimdWatchPoll::Rebound(CimdRebindOutcome::Published { ref client_id, .. })
                if client_id == second
        ));
        assert_eq!(load_profile_document(profile).unwrap().client_id, second);
        assert!(format!("{watch:?}").contains("CimdConfigWatch"));
    }

    #[test]
    fn manage_writes_rebind_the_saved_cimd_document() {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        write_config(profile, "model:\n  default: safe-model\n");
        let url = "https://managed.example.test/oauth/client-metadata.json";
        crate::mcp::manage::save_server_entry(
            profile,
            "remote",
            &json!({
                "url": "https://mcp.example.test/mcp",
                "auth": "oauth",
                "oauth": {"client_metadata_url": url}
            }),
        )
        .unwrap();
        assert_eq!(load_profile_document(profile).unwrap().client_id, url);
        crate::mcp::manage::remove_server(profile, "remote").unwrap();
        // Removing the last OAuth entry leaves a manually/auto published document alone; a
        // subsequent OAuth entry edit with a pinned client clears it instead.
        crate::mcp::manage::save_server_entry(
            profile,
            "remote",
            &json!({
                "url": "https://mcp.example.test/mcp",
                "auth": "oauth",
                "oauth": {"client_id": "pinned-client"}
            }),
        )
        .unwrap();
        assert!(!profile_cimd_path(profile).exists());
    }
}
