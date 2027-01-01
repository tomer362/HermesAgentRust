//! Platform registry modelled on upstream `gateway/platform_registry.py`
//! (`PlatformEntry`, `PlatformRegistry`). Deferred plugin loading, scopes and dependency
//! checks are not ported; entries are registered eagerly.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;

use crate::authz::AuthzNames;
use crate::platform::{Platform, PlatformConfig, PlatformId, SendResult};
use crate::target_syntax::{TargetRefParser, TargetRefValidator, TargetSyntax};

type Factory = dyn Fn(&PlatformConfig) -> Option<Box<dyn Platform>> + Send + Sync;

/// Request handed to a plugin platform's out-of-process (`standalone_sender_fn`) sender.
#[derive(Debug, Clone, Default)]
pub struct StandaloneSendRequest {
    pub config: PlatformConfig,
    pub profile_root: Option<PathBuf>,
    pub chat_id: String,
    pub thread_id: Option<String>,
    pub message: String,
    /// `(path, is_voice, as_document)` media descriptors extracted from the message.
    pub media: Vec<(PathBuf, bool, bool)>,
    pub mentions: Vec<String>,
    pub notify: Option<bool>,
    pub job_id: Option<String>,
}

/// Out-of-process delivery seam for plugin platforms (upstream `standalone_sender_fn`).
#[async_trait]
pub trait StandaloneSender: Send + Sync {
    async fn send(&self, request: &StandaloneSendRequest) -> SendResult;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformSource {
    Builtin,
    Plugin,
}

#[derive(Clone)]
pub struct PlatformEntry {
    pub id: PlatformId,
    pub label: String,
    pub source: PlatformSource,
    /// Environment variables that must be set for the platform to be considered configured.
    pub required_env: Vec<String>,
    /// Allowlist env names the router authorizes this platform's senders with.
    pub authz: AuthzNames,
    factory: Arc<Factory>,
    target_parser: Option<TargetRefParser>,
    target_validator: Option<TargetRefValidator>,
    standalone_sender: Option<Arc<dyn StandaloneSender>>,
}

impl PlatformEntry {
    pub fn new(
        name: &str,
        label: &str,
        source: PlatformSource,
        required_env: &[&str],
        factory: impl Fn(&PlatformConfig) -> Option<Box<dyn Platform>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            id: PlatformId::new(name),
            label: label.to_owned(),
            source,
            required_env: required_env.iter().map(|s| (*s).to_owned()).collect(),
            authz: AuthzNames::for_platform(name),
            factory: Arc::new(factory),
            target_parser: None,
            target_validator: None,
            standalone_sender: None,
        }
    }

    #[must_use]
    pub fn with_authz(mut self, authz: AuthzNames) -> Self {
        self.authz = authz;
        self
    }

    /// Declare the platform's native target-reference syntax parser.
    #[must_use]
    pub fn with_target_parser(mut self, parser: TargetRefParser) -> Self {
        self.target_parser = Some(parser);
        self
    }

    /// Declare a parser from a plain function.
    #[must_use]
    pub fn with_target_parser_fn(
        mut self,
        parser: impl Fn(&str) -> Result<TargetSyntax, String> + Send + Sync + 'static,
    ) -> Self {
        self.target_parser = Some(Arc::new(parser));
        self
    }

    /// Declare a parser from a pure syntax rule (`TargetSyntax` function).
    #[must_use]
    pub fn with_target_syntax(
        mut self,
        parser: impl Fn(&str) -> TargetSyntax + Send + Sync + 'static,
    ) -> Self {
        self.target_parser = Some(Arc::new(move |reference| Ok(parser(reference))));
        self
    }

    /// Declare a validator with the final say over every resolved chat id.
    #[must_use]
    pub fn with_target_validator(mut self, validator: TargetRefValidator) -> Self {
        self.target_validator = Some(validator);
        self
    }

    /// Declare a validator from a plain function.
    #[must_use]
    pub fn with_target_validator_fn(
        mut self,
        validator: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        self.target_validator = Some(Arc::new(validator));
        self
    }

    /// Declare an out-of-process sender (upstream `standalone_sender_fn`).
    #[must_use]
    pub fn with_standalone_sender(mut self, sender: Arc<dyn StandaloneSender>) -> Self {
        self.standalone_sender = Some(sender);
        self
    }

    pub fn target_parser(&self) -> Option<&TargetRefParser> {
        self.target_parser.as_ref()
    }

    pub fn target_validator(&self) -> Option<&TargetRefValidator> {
        self.target_validator.as_ref()
    }

    pub fn standalone_sender(&self) -> Option<Arc<dyn StandaloneSender>> {
        self.standalone_sender.clone()
    }

    pub fn is_plugin(&self) -> bool {
        self.source == PlatformSource::Plugin
    }
}

#[derive(Default)]
pub struct PlatformRegistry {
    entries: BTreeMap<PlatformId, PlatformEntry>,
}

impl PlatformRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registry preloaded with the platforms implemented in this crate.
    pub fn with_builtin() -> Self {
        let mut registry = Self::new();
        registry.register(crate::api_server::platform::entry());
        registry.register(crate::slack::entry());
        registry.register(crate::telegram::entry());
        registry.register(crate::discord::entry());
        registry.register(crate::whatsapp_cloud::entry());
        registry.register(crate::matrix::entry());
        registry.register(crate::signal::entry());
        registry.register(crate::mattermost::entry());
        registry.register(crate::teams::entry());
        registry.register(crate::irc::entry());
        registry.register(crate::google_chat::entry());
        registry.register(crate::ntfy::entry());
        registry.register(crate::webhook::entry());
        registry.register(crate::email::entry());
        registry.register(crate::sms::entry());
        registry.register(crate::line::entry());
        registry.register(crate::simplex::entry());
        registry.register(crate::bluebubbles::entry());
        registry.register(crate::buzz::entry());
        registry.register(crate::photon::entry());
        registry.register(crate::raft::entry());
        registry.register(crate::a2a::entry());
        registry.register(crate::msgraph_webhook::entry());
        registry.register(crate::whatsapp_bridge::entry());
        registry
    }

    /// Register an entry; a later registration of the same name replaces the earlier one
    /// (upstream logs and overwrites). Returns the replaced entry.
    pub fn register(&mut self, entry: PlatformEntry) -> Option<PlatformEntry> {
        self.entries.insert(entry.id.clone(), entry)
    }

    pub fn unregister(&mut self, name: &str) -> bool {
        self.entries.remove(&PlatformId::new(name)).is_some()
    }

    pub fn get(&self, name: &str) -> Option<&PlatformEntry> {
        self.entries.get(&PlatformId::new(name))
    }

    pub fn standalone_sender(&self, name: &str) -> Option<Arc<dyn StandaloneSender>> {
        self.get(name).and_then(PlatformEntry::standalone_sender)
    }

    pub fn is_registered(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    pub fn registered_names(&self) -> Vec<String> {
        self.entries.keys().map(|id| id.to_string()).collect()
    }

    pub fn plugin_entries(&self) -> Vec<&PlatformEntry> {
        self.entries
            .values()
            .filter(|entry| entry.source == PlatformSource::Plugin)
            .collect()
    }

    pub fn required_env_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .entries
            .values()
            .flat_map(|entry| entry.required_env.iter().cloned())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Build the platform adapter, or `None` for an unknown name, a disabled config, or a
    /// factory that declines.
    pub fn create_adapter(&self, name: &str, config: &PlatformConfig) -> Option<Box<dyn Platform>> {
        let entry = self.get(name)?;
        if !config.enabled {
            return None;
        }
        (entry.factory)(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{PlatformCapabilities, SendResult};
    use async_trait::async_trait;
    use serde_json::Value;

    struct Dummy(PlatformId);

    #[async_trait]
    impl Platform for Dummy {
        fn id(&self) -> PlatformId {
            self.0.clone()
        }
        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities::default()
        }
        async fn connect(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn disconnect(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send(&self, _: &str, _: &str, _: Option<&str>, _: Option<&Value>) -> SendResult {
            SendResult::ok(Some("1".into()))
        }
    }

    fn dummy_entry(name: &str, source: PlatformSource, env: &[&str]) -> PlatformEntry {
        let id = PlatformId::new(name);
        PlatformEntry::new(name, name, source, env, move |_| {
            Some(Box::new(Dummy(id.clone())))
        })
    }

    fn enabled() -> PlatformConfig {
        PlatformConfig {
            enabled: true,
            ..PlatformConfig::default()
        }
    }

    #[test]
    fn builtin_registry_has_api_server() {
        let registry = PlatformRegistry::with_builtin();
        assert!(registry.is_registered("API_SERVER"));
        let adapter = registry.create_adapter("api_server", &enabled()).unwrap();
        assert_eq!(adapter.id(), PlatformId::api_server());
    }

    #[test]
    fn register_replaces_and_lookup_is_case_insensitive() {
        let mut registry = PlatformRegistry::new();
        assert!(
            registry
                .register(dummy_entry("Foo", PlatformSource::Plugin, &[]))
                .is_none()
        );
        assert!(
            registry
                .register(dummy_entry("foo", PlatformSource::Builtin, &[]))
                .is_some()
        );
        assert_eq!(registry.registered_names(), vec!["foo"]);
        assert!(registry.plugin_entries().is_empty());
        assert!(registry.unregister("FOO"));
        assert!(!registry.unregister("foo"));
    }

    #[test]
    fn create_adapter_requires_known_and_enabled() {
        let mut registry = PlatformRegistry::new();
        registry.register(dummy_entry("foo", PlatformSource::Plugin, &[]));
        assert!(registry.create_adapter("bar", &enabled()).is_none());
        assert!(
            registry
                .create_adapter("foo", &PlatformConfig::default())
                .is_none()
        );
        assert!(registry.create_adapter("foo", &enabled()).is_some());
    }

    #[test]
    fn required_env_names_are_sorted_and_deduplicated() {
        let mut registry = PlatformRegistry::new();
        registry.register(dummy_entry(
            "a",
            PlatformSource::Plugin,
            &["Z_TOKEN", "A_TOKEN"],
        ));
        registry.register(dummy_entry("b", PlatformSource::Plugin, &["A_TOKEN"]));
        assert_eq!(registry.required_env_names(), vec!["A_TOKEN", "Z_TOKEN"]);
        assert_eq!(registry.plugin_entries().len(), 2);
    }
}
