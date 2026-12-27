//! A model client's live pool lease: the credential its requests carry, refreshed before it
//! expires and swapped when the provider refuses it.

use std::path::{Path, PathBuf};

use super::{Credential, Failure, Pool, STATUS_DEAD, Strategy, now};
use crate::oauth;

/// The pool a model client draws its key from.
#[derive(Debug)]
pub struct Binding {
    root: PathBuf,
    provider: String,
    strategy: Strategy,
    current: Credential,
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
        }))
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

    fn pool(&self) -> std::io::Result<Pool> {
        Pool::load(&self.root, &self.provider, self.strategy)
    }

    /// Refresh an OAuth credential that is about to expire. Returns the new key when it
    /// changed; a dead grant rotates to the next entry.
    pub async fn ensure_fresh(&mut self) -> Option<String> {
        if !oauth::can_refresh(&self.current) || !oauth::is_expiring(&self.current, now()) {
            return None;
        }
        self.refresh().await
    }

    async fn refresh(&mut self) -> Option<String> {
        match oauth::refresh_credential_for_root(Some(&self.root), &self.current).await {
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
        let auth_refusal = crate::auxiliary_recovery::is_refreshable_auth_error(status, message);
        if !rotates_on(status) && !auth_refusal {
            return None;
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
        self.rotate(&Failure {
            status: Some(status),
            reason: None,
            message: Some(message.to_owned()),
            reset_at: None,
            dead: false,
        })
    }
}
