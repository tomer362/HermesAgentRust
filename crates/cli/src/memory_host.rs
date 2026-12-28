//! CLI runtime wiring for external memory providers.
//!
//! Builds the profile's `MemoryManager` through the injectable [`MemoryProviderRegistry`]
//! seam, emits the upstream-style unavailable warning once per profile/provider, and wraps
//! the manager as runtime [`hermes_runtime::TurnHooks`] (composed with the plugin host hooks
//! when present).

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use hermes_runtime::TurnHooks;
use hermes_tools::memory_provider::{MemoryManager, MemoryProviderRegistry};
use hermes_tools::memory_turn::{CompositeTurnHooks, MemoryTurnHooks};

/// Attach the default registry's provider lifecycle hook (on_profile_created / on_profile_renamed).
pub fn profile_lifecycle_hook(
    registry: MemoryProviderRegistry,
) -> Arc<dyn hermes_config::profile_memory_config::ProfileLifecycleHook> {
    Arc::new(hermes_tools::memory_provider::RegistryProfileLifecycleHook::new(registry))
}

/// Registry used by the native CLI. External provider plugin code is not loaded in this
/// bounded port; native providers can be registered here by future slices/tests.
pub fn default_registry() -> MemoryProviderRegistry {
    MemoryProviderRegistry::new()
}

fn warned() -> &'static Mutex<HashSet<String>> {
    static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    WARNED.get_or_init(|| Mutex::new(HashSet::new()))
}

fn warn_once(profile: &Path, reason: &str) {
    let key = format!("{}:{reason}", profile.display());
    let fresh = warned()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key);
    if fresh {
        eprintln!("⚠ {reason}");
    }
}

/// Resolve, initialize and return the profile's external memory manager through an explicit
/// registry, or `None` for the built-in store / unconfigured provider. Failures warn once and
/// fail open.
pub fn load_manager_with_registry(
    registry: &MemoryProviderRegistry,
    profile: &Path,
    session_id: &str,
    platform: &str,
) -> Option<Arc<Mutex<MemoryManager>>> {
    match registry.load_profile_manager(profile, session_id, platform) {
        Ok(manager) => manager,
        Err(reason) => {
            warn_once(profile, &reason);
            None
        }
    }
}

/// Tools after memory attachment, plus the manager and combined turn-hook chain.
type AttachedMemory = (
    hermes_tools::Tools,
    Option<Arc<Mutex<MemoryManager>>>,
    Option<Arc<dyn TurnHooks>>,
);

/// Attach the manager (if any) to a tool set and build the combined turn-hook chain.
pub fn attach(
    profile: &Path,
    session_id: &str,
    platform: &'static str,
    tools: hermes_tools::Tools,
    plugin_host: Option<Arc<dyn TurnHooks>>,
) -> AttachedMemory {
    let registry = default_registry();
    attach_with_registry(&registry, profile, session_id, platform, tools, plugin_host)
}

/// [`attach`] with an explicit provider registry (tests / embedders can inject fake
/// providers deterministically).
pub fn attach_with_registry(
    registry: &MemoryProviderRegistry,
    profile: &Path,
    session_id: &str,
    platform: &'static str,
    tools: hermes_tools::Tools,
    plugin_host: Option<Arc<dyn TurnHooks>>,
) -> AttachedMemory {
    let manager = load_manager_with_registry(registry, profile, session_id, platform);
    let mut tools = tools;
    let mut layers: Vec<Arc<dyn TurnHooks>> = Vec::new();
    if let Some(host) = plugin_host {
        layers.push(host);
    }
    if let Some(shell_hooks) = hermes_tools::plugins::ShellHookHooks::for_profile(profile, false) {
        layers.push(Arc::new(shell_hooks) as Arc<dyn TurnHooks>);
    }
    if let Some(manager) = &manager {
        tools = tools.with_memory_manager(Arc::clone(manager));
        layers.push(Arc::new(MemoryTurnHooks::with_profile(
            Arc::clone(manager),
            profile.to_path_buf(),
            platform,
        )));
    }
    if let Some(outbound) =
        hermes_gateway::webhook::OutboundWebhookHooks::for_profile(profile, None)
    {
        layers.push(Arc::new(outbound) as Arc<dyn TurnHooks>);
    }
    let hooks: Option<Arc<dyn TurnHooks>> = match layers.len() {
        0 => None,
        1 => Some(Arc::clone(&layers[0])),
        _ => Some(Arc::new(CompositeTurnHooks::new(layers))),
    };
    let tools = match &hooks {
        Some(hooks) => tools.with_turn_hooks(Arc::clone(hooks)),
        None => tools,
    };
    (tools, manager, hooks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_tools::memory_provider::{
        MemoryProvider, MemoryProviderInit, ProviderToolContext, RecallStatus, TurnStartContext,
    };
    use serde_json::{Value, json};

    struct Fake {
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl MemoryProvider for Fake {
        fn name(&self) -> &str {
            "fake"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn initialize(&mut self, session_id: &str, context: &MemoryProviderInit) {
            self.seen.lock().unwrap().push(format!(
                "init:{session_id}:{}",
                context.hermes_home.display()
            ));
        }
        fn system_prompt_block(&self) -> String {
            "PROVIDER BLOCK".to_owned()
        }
        fn prefetch(&mut self, query: &str, session_id: &str) -> String {
            self.seen
                .lock()
                .unwrap()
                .push(format!("prefetch:{session_id}:{query}"));
            "- recalled".to_owned()
        }
        fn recall_status(&self) -> Option<RecallStatus> {
            Some(RecallStatus::new("Fake", 1))
        }
        fn sync_turn(
            &mut self,
            user: &str,
            assistant: &str,
            session_id: &str,
            _messages: Option<&[Value]>,
            _turn_author: Option<&Value>,
        ) {
            self.seen
                .lock()
                .unwrap()
                .push(format!("sync:{session_id}:{user}:{assistant}"));
        }
        fn get_tool_schemas(&self) -> Result<Vec<Value>, String> {
            Ok(vec![json!({
                "name": "fake_recall",
                "description": "Recall",
                "parameters": {"type": "object", "properties": {}}
            })])
        }
        fn handle_tool_call(
            &mut self,
            name: &str,
            _args: &Value,
            _context: &ProviderToolContext,
        ) -> String {
            json!({"handled": name}).to_string()
        }
        fn on_turn_start(&mut self, turn: u64, message: &str, _context: &TurnStartContext) {
            self.seen
                .lock()
                .unwrap()
                .push(format!("turn:{turn}:{message}"));
        }
    }

    #[test]
    fn attach_injects_provider_tools_prompt_and_turn_hooks() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path();
        std::fs::write(profile.join("config.yaml"), "memory:\n  provider: fake\n").unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let mut registry = MemoryProviderRegistry::new();
        registry.register("fake", move || {
            Ok(Box::new(Fake {
                seen: Arc::clone(&seen_clone),
            }))
        });
        let tools =
            hermes_tools::Tools::new(false, &[hermes_tools::Toolset::MEMORY], None, profile);
        let (tools, manager, hooks) =
            attach_with_registry(&registry, profile, "sess-1", "cli", tools, None);
        assert!(manager.is_some());
        assert!(tools.has_tool("fake_recall"));
        let prompt = tools.system_prompt(None).unwrap_or_default();
        assert!(prompt.contains("PROVIDER BLOCK"), "{prompt}");
        let hooks = hooks.expect("memory turn hooks");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let results = hooks
                .invoke_hook(
                    "pre_llm_call",
                    json!({"session_id": "sess-1", "user_message": "remember tea"}),
                )
                .await;
            assert_eq!(results.len(), 1);
            assert!(
                results[0]["context"]
                    .as_str()
                    .unwrap()
                    .contains("- recalled")
            );
            hooks
                .invoke_hook(
                    "post_llm_call",
                    json!({"session_id": "sess-1", "assistant_response": "noted"}),
                )
                .await;
        });
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter().any(|event| event == "turn:1:remember tea"),
            "{seen:?}"
        );
        assert!(
            seen.iter()
                .any(|event| event == "sync:sess-1:remember tea:noted"),
            "{seen:?}"
        );
    }
}
