//! Profile-scoped secret resolution for lifecycle hooks and multiplex-safe callers.
//!
//! Bounded port of upstream `agent/secret_scope.py`: a profile's secrets are its own `.env`
//! layer plus values hydrated from configured external secret sources and the managed `.env`
//! layer. A bound scope never falls back to the caller's process environment for a missing
//! profile secret; `get_secret` fails closed to `None` inside a bound scope (upstream's
//! multiplex semantics) and only reads `os.environ` when no scope is installed.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::credentials::ProfileEnv;
use crate::secret_sources;

/// A hydrated snapshot of one profile's secrets. Values are never printed by `Debug`.
#[derive(Clone)]
pub struct ProfileSecretScope {
    profile_home: PathBuf,
    values: Arc<BTreeMap<String, String>>,
}

impl std::fmt::Debug for ProfileSecretScope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProfileSecretScope")
            .field("profile_home", &self.profile_home)
            .field("keys", &self.values.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl ProfileSecretScope {
    /// Build a scope from the profile's `.env`, then hydrate its configured external secret
    /// sources (best-effort; failures never fail the lifecycle hook) and overlay the managed
    /// `.env` last, matching upstream `build_profile_secret_scope`.
    pub fn hydrate(profile_dir: &Path) -> Self {
        let _ = secret_sources::hydrate_profile_secret_sources(profile_dir);
        Self::from_hydrated(profile_dir)
    }

    /// Build a scope without running external secret sources.
    pub fn from_profile(profile_dir: &Path) -> Self {
        Self::load_values(profile_dir)
    }

    fn from_hydrated(profile_dir: &Path) -> Self {
        Self::load_values(profile_dir)
    }

    fn load_values(profile_dir: &Path) -> Self {
        let elsewhere = crate::profiles_run_elsewhere::home_runs_elsewhere(profile_dir);
        let profile_env = ProfileEnv::load_profile_only(profile_dir);
        let mut values: BTreeMap<String, String> = profile_env
            .resolved_assignments(|_| None)
            .into_iter()
            .collect();
        if !elsewhere {
            for name in secret_sources::applied_secret_names(profile_dir) {
                if let Some(value) = secret_sources::lookup_applied_secret(profile_dir, &name) {
                    values.insert(name, value);
                }
            }
        }
        // Administrator-managed `.env` wins last, like upstream's scope builder.
        values.extend(crate::managed::load_managed_env());
        Self {
            profile_home: profile_dir.to_path_buf(),
            values: Arc::new(values),
        }
    }

    pub fn profile_home(&self) -> &Path {
        &self.profile_home
    }

    /// Resolve a secret from this profile's snapshot only (never the caller environment).
    pub fn get(&self, name: &str) -> Option<String> {
        self.values.get(name).cloned()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.values.contains_key(name)
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn keys(&self) -> Vec<&str> {
        self.values.keys().map(String::as_str).collect()
    }
}

thread_local! {
    static BOUND_SCOPE: RefCell<Vec<ProfileSecretScope>> = const { RefCell::new(Vec::new()) };
}

struct ScopeGuard;

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        BOUND_SCOPE.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

/// Bind `scope` for the current thread while `call` runs; nested scopes restore the outer one.
pub fn with_secret_scope<T>(scope: ProfileSecretScope, call: impl FnOnce() -> T) -> T {
    BOUND_SCOPE.with(|stack| stack.borrow_mut().push(scope));
    let _guard = ScopeGuard;
    call()
}

/// The innermost scope bound on this thread, if any.
pub fn current_secret_scope() -> Option<ProfileSecretScope> {
    BOUND_SCOPE.with(|stack| stack.borrow().last().cloned())
}

/// Resolve a credential as upstream `get_secret`: with a bound profile scope a miss returns
/// `None` (no caller-environment fallback); with no scope bound it falls back to the process
/// environment for single-profile callers.
pub fn get_secret(name: &str) -> Option<String> {
    if let Some(scope) = current_secret_scope() {
        return scope.get(name);
    }
    std::env::var(name).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn scope_reads_only_the_profile_env_and_managed_layer() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path();
        fs::write(
            profile.join(".env"),
            "PROBE_PROFILE_KEY=profile-value\nPROBE_EMPTY=\n",
        )
        .unwrap();
        let scope = ProfileSecretScope::hydrate(profile);
        assert_eq!(scope.profile_home(), profile);
        assert_eq!(
            scope.get("PROBE_PROFILE_KEY").as_deref(),
            Some("profile-value")
        );
        assert_eq!(scope.get("PROBE_EMPTY").as_deref(), Some(""));
        // A missing profile secret is absent from the snapshot even though PATH exists in the
        // process environment.
        assert_eq!(scope.get("PATH"), None);
        let debug = format!("{scope:?}");
        assert!(debug.contains("PROBE_PROFILE_KEY"));
        assert!(!debug.contains("profile-value"));
    }

    #[test]
    fn bound_scope_never_falls_back_to_the_caller_environment() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path();
        fs::write(profile.join(".env"), "PROBE_PROFILE_KEY=clone-value\n").unwrap();
        let scope = ProfileSecretScope::from_profile(profile);
        let (inside, missing) = with_secret_scope(scope, || {
            (get_secret("PROBE_PROFILE_KEY"), get_secret("PATH"))
        });
        assert_eq!(inside.as_deref(), Some("clone-value"));
        // PATH is present in the process environment but not the target profile's scope.
        assert_eq!(missing, None);
        // Without a bound scope the single-profile fallback still reads the process environment.
        assert!(get_secret("PATH").is_some());
        assert!(current_secret_scope().is_none());
    }

    #[test]
    fn nested_scopes_restore_the_outer_scope_and_pop_on_unwind() {
        let outer_dir = tempfile::tempdir().unwrap();
        let inner_dir = tempfile::tempdir().unwrap();
        fs::write(outer_dir.path().join(".env"), "PROBE_SCOPE=outer\n").unwrap();
        fs::write(inner_dir.path().join(".env"), "PROBE_SCOPE=inner\n").unwrap();
        let outer = ProfileSecretScope::from_profile(outer_dir.path());
        let inner = ProfileSecretScope::from_profile(inner_dir.path());
        with_secret_scope(outer, || {
            assert_eq!(get_secret("PROBE_SCOPE").as_deref(), Some("outer"));
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                with_secret_scope(inner, || {
                    assert_eq!(get_secret("PROBE_SCOPE").as_deref(), Some("inner"));
                    panic!("scope boom");
                });
            }));
            assert!(result.is_err());
            assert_eq!(get_secret("PROBE_SCOPE").as_deref(), Some("outer"));
        });
        assert!(current_secret_scope().is_none());
    }

    #[test]
    fn external_secret_source_values_are_merged_into_the_scope() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path();
        fs::write(profile.join(".env"), "PROBE_BASE=base\n").unwrap();
        let values = BTreeMap::from([("PROBE_EXTERNAL".to_owned(), "hydrated".to_owned())]);
        secret_sources::publish_applied_values(profile, values);
        let scope = ProfileSecretScope::from_hydrated(profile);
        assert_eq!(scope.get("PROBE_BASE").as_deref(), Some("base"));
        assert_eq!(scope.get("PROBE_EXTERNAL").as_deref(), Some("hydrated"));
        secret_sources::clear_applied_values(profile);
    }

    #[test]
    fn marked_home_scope_holds_nothing_from_the_home() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let home = root.join("profiles/ops");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("config.yaml"), "{}\n").unwrap();
        fs::write(
            home.join(".env"),
            "PROBE_MARKED=from-home\nPROBE_OTHER=second\n",
        )
        .unwrap();
        let values = BTreeMap::from([("PROBE_EXTERNAL".to_owned(), "hydrated".to_owned())]);
        secret_sources::publish_applied_values(&home, values);

        let scope = ProfileSecretScope::from_profile(&home);
        assert_eq!(scope.get("PROBE_MARKED").as_deref(), Some("from-home"));
        assert_eq!(scope.get("PROBE_EXTERNAL").as_deref(), Some("hydrated"));

        crate::profiles_run_elsewhere::mark_profile_run_elsewhere(root, "ops", "sandbox-plugin")
            .unwrap();
        let scope = ProfileSecretScope::hydrate(&home);
        assert_eq!(scope.get("PROBE_MARKED"), None);
        assert_eq!(scope.get("PROBE_OTHER"), None);
        assert_eq!(scope.get("PROBE_EXTERNAL"), None);
        assert!(scope.is_empty());
        crate::profiles_run_elsewhere::clear_profile_run_elsewhere(root, "ops", "sandbox-plugin")
            .unwrap();
        let scope = ProfileSecretScope::from_profile(&home);
        assert_eq!(scope.get("PROBE_MARKED").as_deref(), Some("from-home"));
    }
}
