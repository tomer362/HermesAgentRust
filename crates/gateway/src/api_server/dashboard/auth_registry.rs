//! Process-local dashboard auth provider registry (upstream `hermes_cli/dashboard_auth/registry.py`).
//!
//! Providers are exact-named (no normalization), ordered by registration, and layered: a
//! process-global layer plus optional per-profile (`scope`) overlays. Lookups merge the two layers
//! (a scoped provider shadows a same-name global provider at the global entry's position; new
//! scoped providers append in registration order). [register_provider](DashboardAuthRegistry::register_provider)
//! rejects duplicate names; [register_global_provider](DashboardAuthRegistry::register_global_provider)
//! is the host-owned upsert used by plugin re-discovery, paired with
//! [unregister_global_provider](DashboardAuthRegistry::unregister_global_provider) which removes
//! only the exact still-current provider handle (a stale handle never clears a replacement).
//!
//! Capability filters mirror upstream: token providers for the route-agnostic token-auth seam,
//! peer-pass providers for `/api/peer`, session providers for cookie verification/refresh, and
//! interactive providers for login surfaces.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::DashboardTokenProvider;

pub(super) fn normalize_scope_key(scope: Option<&str>) -> Option<String> {
    scope
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn validate_provider(provider: &Arc<dyn DashboardTokenProvider>) -> Result<(), String> {
    let name = provider.name();
    if name.is_empty()
        || name.len() > 128
        || name.chars().any(char::is_control)
        || name.trim() != name
    {
        return Err(format!("invalid dashboard-auth provider name {name:?}"));
    }
    if provider.display_name().trim().is_empty() {
        return Err(format!(
            "dashboard-auth provider {name:?} is missing a display name"
        ));
    }
    Ok(())
}

fn merged(
    global: &[Arc<dyn DashboardTokenProvider>],
    scoped: Option<&Vec<Arc<dyn DashboardTokenProvider>>>,
) -> Vec<Arc<dyn DashboardTokenProvider>> {
    let mut merged = global.to_vec();
    if let Some(layer) = scoped {
        for provider in layer {
            if let Some(index) = merged
                .iter()
                .position(|existing| existing.name() == provider.name())
            {
                merged[index] = Arc::clone(provider);
            } else {
                merged.push(Arc::clone(provider));
            }
        }
    }
    merged
}

/// Named provider registry with the process-global layer plus per-scope overlays.
#[derive(Default)]
pub(super) struct DashboardAuthRegistry {
    global: Vec<Arc<dyn DashboardTokenProvider>>,
    scoped: BTreeMap<String, Vec<Arc<dyn DashboardTokenProvider>>>,
}

impl DashboardAuthRegistry {
    #[allow(dead_code)]
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Register a provider in the global layer (or `scope` overlay); duplicate names raise.
    pub(super) fn register_provider(
        &mut self,
        scope: Option<&str>,
        provider: Arc<dyn DashboardTokenProvider>,
    ) -> Result<(), String> {
        validate_provider(&provider)?;
        let scope = normalize_scope_key(scope);
        let effective = merged(
            &self.global,
            scope.as_deref().and_then(|key| self.scoped.get(key)),
        );
        if effective
            .iter()
            .any(|existing| existing.name() == provider.name())
        {
            return Err(format!(
                "dashboard-auth provider already registered: {:?}",
                provider.name()
            ));
        }
        match &scope {
            Some(key) => self.scoped.entry(key.clone()).or_default().push(provider),
            None => self.global.push(provider),
        }
        Ok(())
    }

    /// Host-owned upsert into the global layer (replaces a same-name provider in place).
    pub(super) fn register_global_provider(&mut self, provider: Arc<dyn DashboardTokenProvider>) {
        let _ = validate_provider(&provider);
        if let Some(index) = self
            .global
            .iter()
            .position(|existing| existing.name() == provider.name())
        {
            self.global[index] = provider;
        } else {
            self.global.push(provider);
        }
    }

    /// Remove a global provider only when `provider` is still the exact current registration.
    pub(super) fn unregister_global_provider(
        &mut self,
        name: &str,
        provider: &Arc<dyn DashboardTokenProvider>,
    ) -> bool {
        let Some(index) = self.global.iter().position(|entry| entry.name() == name) else {
            return false;
        };
        if !Arc::ptr_eq(&self.global[index], provider) {
            return false;
        }
        self.global.remove(index);
        true
    }

    pub(super) fn get(
        &self,
        name: &str,
        scope: Option<&str>,
    ) -> Option<Arc<dyn DashboardTokenProvider>> {
        let scope = normalize_scope_key(scope);
        merged(
            &self.global,
            scope.as_deref().and_then(|key| self.scoped.get(key)),
        )
        .into_iter()
        .find(|provider| provider.name() == name)
    }

    pub(super) fn list(&self, scope: Option<&str>) -> Vec<Arc<dyn DashboardTokenProvider>> {
        let scope = normalize_scope_key(scope);
        merged(
            &self.global,
            scope.as_deref().and_then(|key| self.scoped.get(key)),
        )
    }

    pub(super) fn list_token_providers(
        &self,
        scope: Option<&str>,
    ) -> Vec<Arc<dyn DashboardTokenProvider>> {
        self.list(scope)
            .into_iter()
            .filter(|provider| provider.supports_token())
            .collect()
    }

    pub(super) fn list_peer_pass_providers(
        &self,
        scope: Option<&str>,
    ) -> Vec<Arc<dyn DashboardTokenProvider>> {
        self.list(scope)
            .into_iter()
            .filter(|provider| provider.supports_peer_pass())
            .collect()
    }

    pub(super) fn list_session_providers(
        &self,
        scope: Option<&str>,
    ) -> Vec<Arc<dyn DashboardTokenProvider>> {
        self.list(scope)
            .into_iter()
            .filter(|provider| provider.supports_session())
            .collect()
    }

    pub(super) fn list_interactive_providers(
        &self,
        scope: Option<&str>,
    ) -> Vec<Arc<dyn DashboardTokenProvider>> {
        self.list(scope)
            .into_iter()
            .filter(|provider| provider.supports_session() && provider.interactive_login())
            .collect()
    }

    pub(super) fn has_peer_pass_provider(&self, scope: Option<&str>) -> bool {
        self.list(scope)
            .iter()
            .any(|provider| provider.supports_peer_pass())
    }

    pub(super) fn clear(&mut self) {
        self.global.clear();
        self.scoped.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_server::dashboard::{TokenPrincipal, TokenProviderError};

    struct StubProvider {
        name: &'static str,
        token: bool,
        peer: bool,
        session: bool,
        interactive: bool,
    }

    impl DashboardTokenProvider for StubProvider {
        fn name(&self) -> &'static str {
            self.name
        }
        fn display_name(&self) -> &'static str {
            self.name
        }
        fn supports_token(&self) -> bool {
            self.token
        }
        fn supports_peer_pass(&self) -> bool {
            self.peer
        }
        fn supports_session(&self) -> bool {
            self.session
        }
        fn interactive_login(&self) -> bool {
            self.interactive
        }
        fn verify_token(&self, token: &str) -> Result<Option<TokenPrincipal>, TokenProviderError> {
            if token == self.name {
                Ok(Some(TokenPrincipal {
                    provider: self.name,
                    subject: format!("user-{}", self.name),
                    email: String::new(),
                    scopes: Vec::new(),
                }))
            } else {
                Ok(None)
            }
        }
    }

    fn provider(name: &'static str) -> Arc<dyn DashboardTokenProvider> {
        Arc::new(StubProvider {
            name,
            token: true,
            peer: false,
            session: true,
            interactive: true,
        })
    }

    #[test]
    fn registry_duplicate_scope_overlay_and_capability_filters() {
        let mut registry = DashboardAuthRegistry::new();
        let global = provider("global-token");
        registry.register_provider(None, global).unwrap();
        assert!(
            registry
                .register_provider(None, provider("global-token"))
                .unwrap_err()
                .contains("already registered")
        );
        assert!(
            registry
                .register_provider(Some("  "), provider("global-token"))
                .unwrap_err()
                .contains("already registered")
        );
        // Scoped overlays cannot duplicate an effective merged name but append new providers
        // after globals in registration order.
        assert!(
            registry
                .register_provider(Some("work"), provider("global-token"))
                .unwrap_err()
                .contains("already registered")
        );
        registry
            .register_provider(
                Some("work"),
                Arc::new(StubProvider {
                    name: "peer-only",
                    token: false,
                    peer: true,
                    session: false,
                    interactive: false,
                }),
            )
            .unwrap();
        registry
            .register_provider(Some("work"), provider("work-session"))
            .unwrap();
        let names: Vec<&str> = registry
            .list(Some("work"))
            .iter()
            .map(|provider| provider.name())
            .collect();
        assert_eq!(names, vec!["global-token", "peer-only", "work-session"]);
        assert_eq!(registry.list(None).len(), 1);
        assert!(
            !registry
                .get("global-token", Some("work"))
                .unwrap()
                .supports_peer_pass()
        );
        assert_eq!(
            registry
                .list_token_providers(Some("work"))
                .iter()
                .map(|provider| provider.name())
                .collect::<Vec<_>>(),
            vec!["global-token", "work-session"]
        );
        assert_eq!(
            registry
                .list_peer_pass_providers(Some("work"))
                .iter()
                .map(|provider| provider.name())
                .collect::<Vec<_>>(),
            vec!["peer-only"]
        );
        assert_eq!(
            registry
                .list_session_providers(Some("work"))
                .iter()
                .map(|provider| provider.name())
                .collect::<Vec<_>>(),
            vec!["global-token", "work-session"]
        );
        assert_eq!(
            registry
                .list_interactive_providers(Some("work"))
                .iter()
                .map(|provider| provider.name())
                .collect::<Vec<_>>(),
            vec!["global-token", "work-session"]
        );
        assert!(registry.has_peer_pass_provider(Some("work")));
        assert!(!registry.has_peer_pass_provider(None));
    }

    #[test]
    fn global_upsert_and_stale_handle_unregister() {
        let mut registry = DashboardAuthRegistry::new();
        registry.register_global_provider(provider("first"));
        let old = provider("rotating");
        registry.register_global_provider(Arc::clone(&old));
        let new = provider("rotating");
        registry.register_global_provider(Arc::clone(&new));
        let names: Vec<&str> = registry
            .list(None)
            .iter()
            .map(|provider| provider.name())
            .collect();
        assert_eq!(names, vec!["first", "rotating"]);
        // A stale handle never clears the replacement.
        assert!(!registry.unregister_global_provider("rotating", &old));
        assert!(registry.get("rotating", None).is_some());
        assert!(registry.unregister_global_provider("rotating", &new));
        assert!(registry.get("rotating", None).is_none());
        assert!(!registry.unregister_global_provider("missing", &new));
        registry.clear();
        assert!(registry.list(None).is_empty());
        assert!(registry.list(Some("work")).is_empty());
    }
}
