//! A model client's live pool lease: the credential its requests carry, refreshed before it
//! expires and swapped when the provider refuses it.

use std::path::{Path, PathBuf};

use std::sync::Arc;

use super::classifier::{
    ErrorClassificationHook, classify_failure_with_hook, should_rotate_reason,
};
use super::{Credential, FAILURE_REASON_AUTH, Failure, Pool, STATUS_DEAD, Strategy, now};
use crate::oauth;

/// The pool a model client draws its key from.
pub struct Binding {
    root: PathBuf,
    provider: String,
    strategy: Strategy,
    current: Credential,
    /// Whether `current` came from a pool row (as opposed to a stored OAuth singleton fallback).
    from_pool: bool,
    /// Optional plugin hook invoked before the built-in error classifier.
    error_classification_hook: Option<Arc<dyn ErrorClassificationHook>>,
}

impl std::fmt::Debug for Binding {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Binding")
            .field("provider", &self.provider)
            .field("strategy", &self.strategy)
            .field("from_pool", &self.from_pool)
            .field(
                "has_error_classification_hook",
                &self.error_classification_hook.is_some(),
            )
            .finish()
    }
}

enum StoreSync {
    Unchanged,
    Adopted { key_changed: bool, benched: bool },
    Removed,
}

/// Statuses that rotate to the next credential, as upstream's agent loop does.
pub fn rotates_on(status: u16) -> bool {
    matches!(status, 401 | 402 | 429)
}

impl Binding {
    /// Lease a credential from `provider`'s pool, or `None` when it has no usable entry.
    pub fn attach(profile_root: &Path, provider: &str) -> std::io::Result<Option<Self>> {
        let strategy = Strategy::for_profile(profile_root, provider);
        let mut pool = Pool::load(profile_root, provider, strategy)?;
        if pool.is_empty() {
            return Ok(None);
        }
        Ok(pool.select(now())?.map(|current| Self {
            root: profile_root.to_owned(),
            provider: provider.to_owned(),
            strategy,
            current,
            from_pool: true,
            error_classification_hook: None,
        }))
    }

    /// Lease from `provider`'s pool; when the pool is empty, fall back to the provider's stored
    /// OAuth singleton (`providers.<provider>`), as upstream's runtime resolvers do.
    pub fn attach_or_stored(profile_root: &Path, provider: &str) -> std::io::Result<Option<Self>> {
        if let Some(binding) = Self::attach(profile_root, provider)? {
            return Ok(Some(binding));
        }
        let Some(current) = crate::oauth::stored_credential(profile_root, provider) else {
            return Ok(None);
        };
        if current.runtime_key().trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(Self {
            root: profile_root.to_owned(),
            provider: provider.to_owned(),
            strategy: Strategy::for_profile(profile_root, provider),
            current,
            from_pool: false,
            error_classification_hook: None,
        }))
    }

    /// Attach the optional `transform_api_error_classification` plugin hook consulted before the
    /// built-in credential-pool classifier.
    #[must_use]
    pub fn with_error_classification_hook(
        mut self,
        hook: Option<Arc<dyn ErrorClassificationHook>>,
    ) -> Self {
        self.error_classification_hook = hook;
        self
    }

    /// Attach or clear the error-classification hook on a live binding.
    pub fn set_error_classification_hook(
        &mut self,
        hook: Option<Arc<dyn ErrorClassificationHook>>,
    ) {
        self.error_classification_hook = hook;
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn credential(&self) -> &Credential {
        &self.current
    }

    /// The key requests carry now.
    pub fn key(&self) -> &str {
        self.current.runtime_key()
    }

    /// The credential-derived base URL for this provider, when the row records one.
    pub fn base_url(&self) -> Option<String> {
        self.current.runtime_base_url(&self.provider)
    }

    fn pool(&self) -> std::io::Result<Pool> {
        Pool::load(&self.root, &self.provider, self.strategy)
    }

    /// Bring this binding's row in line with the auth store: adopt a peer process's rotation
    /// (or health change), or report that the row was removed. Never persists.
    fn sync_from_store(&mut self) -> StoreSync {
        if !self.from_pool {
            return StoreSync::Unchanged;
        }
        let Ok(pool) = self.pool() else {
            return StoreSync::Unchanged;
        };
        let Some(entry) = pool.find(&self.current.id) else {
            return StoreSync::Removed;
        };
        let sole = pool
            .entries()
            .iter()
            .filter(|entry| entry.last_status.as_deref() != Some(STATUS_DEAD))
            .count()
            <= 1;
        let benched = entry.last_status.as_deref() == Some(STATUS_DEAD)
            || entry
                .exhausted_until(sole)
                .is_some_and(|until| until > now());
        let old_key = self.current.runtime_key().to_owned();
        let changed = self.current.access_token != entry.access_token
            || self.current.refresh_token != entry.refresh_token
            || self.current.agent_key != entry.agent_key
            || self.current.expires_at != entry.expires_at
            || self.current.last_status != entry.last_status
            || self.current.last_error_reset_at != entry.last_error_reset_at;
        if changed {
            self.current = entry.clone();
            return StoreSync::Adopted {
                key_changed: old_key != self.current.runtime_key(),
                benched,
            };
        }
        StoreSync::Unchanged
    }

    /// Refresh an OAuth credential that is about to expire. Returns the new key when it
    /// changed; a dead grant rotates to the next entry. Before refreshing, adopt a rotation
    /// another process wrote to the store, drop a row another process removed, and leave
    /// dead/benched rows alone (reactive recovery owns those).
    pub async fn ensure_fresh(&mut self) -> Option<String> {
        let sync = self.sync_from_store();
        match sync {
            StoreSync::Removed => return None,
            StoreSync::Adopted {
                key_changed,
                benched,
            } => {
                if benched {
                    return None;
                }
                if key_changed && !oauth::is_expiring(&self.current, now()) {
                    return Some(self.key().to_owned());
                }
            }
            StoreSync::Unchanged => {}
        }
        if !oauth::can_refresh(&self.current) || !oauth::is_expiring(&self.current, now()) {
            return None;
        }
        self.refresh().await
    }

    async fn refresh(&mut self) -> Option<String> {
        let owner_root = self
            .pool()
            .map(|pool| pool.auth_write_root())
            .unwrap_or_else(|_| self.root.clone());
        match oauth::refresh_credential_for_root(Some(&owner_root), &self.current).await {
            Ok(updated) => {
                if let Err(error) = self.pool().and_then(|mut pool| pool.update(&updated)) {
                    eprintln!("credential pool: could not save the refreshed credential: {error}");
                }
                self.current = updated;
                Some(self.key().to_owned())
            }
            Err(error) if error.terminal => {
                eprintln!(
                    "credential pool: {} credential {} can no longer refresh: {error}",
                    self.provider,
                    self.label()
                );
                let failure = Failure {
                    status: Some(401),
                    reason: error.code.clone(),
                    message: Some(error.message.clone()),
                    reset_at: None,
                    dead: true,
                    failure_reason: Some(FAILURE_REASON_AUTH.to_owned()),
                    model: None,
                    model_scoped: false,
                };
                self.rotate(&failure)
            }
            Err(error) => {
                eprintln!(
                    "credential pool: refreshing {} credential {} failed: {error}",
                    self.provider,
                    self.label()
                );
                None
            }
        }
    }

    fn label(&self) -> &str {
        if self.current.label.is_empty() {
            &self.current.id
        } else {
            &self.current.label
        }
    }

    fn rotate(&mut self, failure: &Failure) -> Option<String> {
        let next = self
            .pool()
            .and_then(|mut pool| pool.mark_exhausted_and_rotate(&self.current.id, failure, now()));
        match next {
            Ok(Some(next)) => {
                let verdict = if failure.dead {
                    STATUS_DEAD
                } else {
                    "exhausted"
                };
                eprintln!(
                    "credential pool: {} credential {} {verdict} (HTTP {}); switching to {}",
                    self.provider,
                    self.label(),
                    failure
                        .status
                        .map_or_else(|| "-".to_owned(), |s| s.to_string()),
                    if next.label.is_empty() {
                        &next.id
                    } else {
                        &next.label
                    }
                );
                self.current = next;
                Some(self.key().to_owned())
            }
            Ok(None) => None,
            Err(error) => {
                eprintln!(
                    "credential pool: could not update {}: {error}",
                    self.provider
                );
                None
            }
        }
    }

    /// Recover from a refused request: a 401 (or an OAuth-refreshable 403 such as xAI's
    /// `bad-credentials`) on a refreshable credential refreshes it once (`refreshed` tracks that
    /// per request); otherwise the credential is marked and the pool rotates. Returns the key
    /// to retry with, or `None` to give up.
    pub async fn recover(
        &mut self,
        status: u16,
        message: &str,
        refreshed: &mut bool,
    ) -> Option<String> {
        let secret_strings = [
            self.current.runtime_key().to_owned(),
            self.current.access_token.clone(),
            self.current.refresh_token.clone().unwrap_or_default(),
        ];
        let secrets: Vec<&str> = secret_strings
            .iter()
            .map(String::as_str)
            .filter(|secret| !secret.trim().is_empty())
            .collect();
        let failure = classify_failure_with_hook(
            self.error_classification_hook.as_deref(),
            Some(status),
            message,
            &[],
            Some(&self.provider),
            None,
            now(),
            &secrets,
        )
        .await;
        self.recover_failure(&failure, refreshed).await
    }

    /// Recover from a typed adapter failure, using its HTTP status plus response body/headers
    /// (and the request's model for a model-scoped cooldown).
    pub async fn recover_error(
        &mut self,
        status: u16,
        body: Option<&str>,
        headers: &[(String, String)],
        model: Option<&str>,
        message: &str,
        refreshed: &mut bool,
    ) -> Option<String> {
        let secrets = [
            self.current.runtime_key().to_owned(),
            self.current.access_token.clone(),
            self.current.refresh_token.clone().unwrap_or_default(),
        ];
        let secret_refs: Vec<&str> = secrets
            .iter()
            .map(String::as_str)
            .filter(|secret| !secret.trim().is_empty())
            .collect();
        let failure = classify_failure_with_hook(
            self.error_classification_hook.as_deref(),
            Some(status),
            body.unwrap_or(message),
            headers,
            Some(&self.provider),
            model,
            now(),
            &secret_refs,
        )
        .await;
        let failure = if failure.message.is_none() && !message.trim().is_empty() {
            Failure {
                message: Some(super::redact_error_text(message, &secret_refs)),
                ..failure
            }
        } else {
            failure
        };
        self.recover_failure(&failure, refreshed).await
    }

    async fn recover_failure(&mut self, failure: &Failure, refreshed: &mut bool) -> Option<String> {
        let status = failure.status.unwrap_or(0);
        let message = failure.message.as_deref().unwrap_or("");
        let auth_refusal = crate::auxiliary_recovery::is_refreshable_auth_error(status, message)
            || (failure.reason.as_deref().is_some_and(|reason| {
                reason.eq_ignore_ascii_case("bad-credentials")
                    || reason.eq_ignore_ascii_case("unauthenticated")
            }) && status == 403);
        let rotate = if failure.failure_reason.is_some() {
            should_rotate_reason(failure.failure_reason.as_deref())
        } else {
            rotates_on(status) || auth_refusal
        };
        if !rotate && !auth_refusal {
            return None;
        }
        if auth_refusal && self.from_pool {
            match self.sync_from_store() {
                StoreSync::Removed => return None,
                StoreSync::Adopted {
                    key_changed: true,
                    benched: false,
                } => return Some(self.key().to_owned()),
                _ => {}
            }
        }
        if auth_refusal && !*refreshed && oauth::can_refresh(&self.current) {
            *refreshed = true;
            let before = self.current.id.clone();
            if let Some(key) = self.refresh().await {
                // A terminal refresh already rotated to a different entry.
                if self.current.id != before {
                    *refreshed = false;
                }
                return Some(key);
            }
        }
        *refreshed = false;
        self.rotate(failure)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_on_matches_upstream_statuses() {
        assert!(rotates_on(401));
        assert!(rotates_on(402));
        assert!(rotates_on(429));
        assert!(!rotates_on(400));
        assert!(!rotates_on(500));
    }
}
