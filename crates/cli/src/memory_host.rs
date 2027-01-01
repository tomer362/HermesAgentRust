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
use hermes_tools::memory_provider::{
    MemoryManager, MemoryProviderRegistry, PRE_COMPRESS_CHECKPOINT_API_VERSION,
    sanitize_memory_context, with_manager,
};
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

/// Gather provider pre-compress context for manual `/compress` (`/compress` preparation).
/// Mirrors the automatic turn-loop gate: with `compression.checkpoint_required` armed a
/// missing provider checkpoints fail closed with the shared remediation message; otherwise
/// provider context is best-effort and sanitized for the summary request.
pub fn manual_compress_memory_context(
    manager: Option<&Arc<Mutex<MemoryManager>>>,
    transcript: &[hermes_contracts::Message],
    require_checkpoint: bool,
) -> Result<String, String> {
    let Some(manager) = manager else {
        return if require_checkpoint {
            Err(hermes_runtime::compaction::checkpoint_unavailable(
                "no active provider implements checkpoint API v2",
                true,
            ))
        } else {
            Ok(String::new())
        };
    };
    let raw = hermes_runtime::compaction::raw_messages(transcript);
    let evidence = hermes_runtime::compaction::direct_messages(transcript);
    with_manager(manager, |manager| {
        if require_checkpoint
            && !manager.supports_pre_compress_checkpoint(PRE_COMPRESS_CHECKPOINT_API_VERSION)
        {
            return Err(hermes_runtime::compaction::checkpoint_unavailable(
                "no active provider implements checkpoint API v2",
                true,
            ));
        }
        match manager.on_pre_compress(
            &raw,
            Some(&evidence),
            require_checkpoint,
            PRE_COMPRESS_CHECKPOINT_API_VERSION,
        ) {
            Ok(context) => Ok(sanitize_memory_context(&context)),
            Err(reason) if require_checkpoint => {
                Err(hermes_runtime::compaction::checkpoint_unavailable(
                    &format!("provider checkpoint API v2 failed: {reason}"),
                    false,
                ))
            }
            Err(_) => Ok(String::new()),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_contracts::Message;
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

    struct CheckpointFake {
        api_version: u32,
        fail: bool,
        inputs: Arc<Mutex<Vec<Vec<Value>>>>,
    }

    impl MemoryProvider for CheckpointFake {
        fn name(&self) -> &str {
            "checkpoint_fake"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn pre_compress_checkpoint_api_version(&self) -> u32 {
            self.api_version
        }
        fn on_pre_compress(&mut self, _messages: &[Value]) -> String {
            if self.fail {
                String::new()
            } else {
                "provider fact".to_owned()
            }
        }
        fn on_pre_compress_checked(
            &mut self,
            messages: &[Value],
            require_checkpoint: bool,
        ) -> Result<String, String> {
            self.inputs.lock().unwrap().push(messages.to_vec());
            if self.fail && require_checkpoint {
                Err("store down".to_owned())
            } else if self.fail {
                Ok(String::new())
            } else {
                Ok("provider fact".to_owned())
            }
        }
    }

    #[test]
    fn manual_compress_memory_context_gate_and_provider_inputs() {
        let transcript = vec![
            Message::User {
                content: "raw user".to_owned(),
            },
            Message::Assistant {
                content: "raw assistant".to_owned(),
                reasoning: Vec::new(),
            },
        ];
        let incapable = manual_compress_memory_context(None, &transcript, true).unwrap_err();
        assert!(
            incapable.starts_with("BLOCKED_MISSING_PREREQUISITE:")
                && incapable.contains("compression.checkpoint_required"),
            "{incapable}"
        );
        assert_eq!(
            manual_compress_memory_context(None, &transcript, false).unwrap(),
            ""
        );

        let inputs = Arc::new(Mutex::new(Vec::new()));
        let mut manager = MemoryManager::new();
        manager
            .add_provider(Box::new(CheckpointFake {
                api_version: 2,
                fail: false,
                inputs: Arc::clone(&inputs),
            }))
            .unwrap();
        let manager = Arc::new(Mutex::new(manager));
        let context = manual_compress_memory_context(Some(&manager), &transcript, false).unwrap();
        assert_eq!(context, "provider fact");
        // v2 providers receive the direct user/assistant evidence rows.
        assert_eq!(
            &*inputs.lock().unwrap(),
            &[vec![
                json!({"role": "user", "content": "raw user"}),
                json!({"role": "assistant", "content": "raw assistant"}),
            ]]
        );

        let inputs = Arc::new(Mutex::new(Vec::new()));
        let mut failing = MemoryManager::new();
        failing
            .add_provider(Box::new(CheckpointFake {
                api_version: 2,
                fail: true,
                inputs: Arc::clone(&inputs),
            }))
            .unwrap();
        let failing = Arc::new(Mutex::new(failing));
        assert_eq!(
            manual_compress_memory_context(Some(&failing), &transcript, false).unwrap(),
            ""
        );
        let blocked =
            manual_compress_memory_context(Some(&failing), &transcript, true).unwrap_err();
        assert!(
            blocked.starts_with("BLOCKED_MISSING_PREREQUISITE:")
                && blocked.contains("provider checkpoint API v2 failed"),
            "{blocked}"
        );

        let mut legacy = MemoryManager::new();
        legacy
            .add_provider(Box::new(CheckpointFake {
                api_version: 1,
                fail: false,
                inputs: Arc::new(Mutex::new(Vec::new())),
            }))
            .unwrap();
        let legacy = Arc::new(Mutex::new(legacy));
        let blocked = manual_compress_memory_context(Some(&legacy), &transcript, true).unwrap_err();
        assert!(
            blocked.starts_with("BLOCKED_MISSING_PREREQUISITE:"),
            "{blocked}"
        );
    }
}
