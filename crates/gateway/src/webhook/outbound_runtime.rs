//! Agent-runtime lifecycle bridge for outbound hook webhooks.
//!
//! Wraps an [`OutboundWebhookDispatcher`] as a runtime [`TurnHooks`] layer so native turn loops
//! (`post_tool_call`, `pre_tool_call`, `post_llm_call`, `on_session_end`, …) enqueue the same
//! signed lifecycle deliveries `hermes hooks test` exercises. Targets come from the profile's
//! `hooks.outbound` block with `secret_env` resolved through that profile's own secret scope;
//! queued deliveries are persisted in the profile SQLite queue for restart-safe draining.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use async_trait::async_trait;
use serde_json::Value;

use hermes_runtime::TurnHooks;

use super::outbound::{
    OutboundWebhookDispatcher, VALID_HOOKS, flush_registered, iter_profile_targets,
    safe_mode_enabled,
};

#[derive(Clone)]
pub struct OutboundWebhookHooks {
    dispatcher: Arc<OutboundWebhookDispatcher>,
}

type ProfileDispatcherMap = Mutex<HashMap<(PathBuf, String), Arc<OutboundWebhookDispatcher>>>;
static PROFILE_DISPATCHERS: LazyLock<ProfileDispatcherMap> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn profile_name(profile_root: &Path, explicit: Option<&str>) -> String {
    if let Some(name) = explicit.map(str::trim).filter(|name| !name.is_empty()) {
        return name.to_owned();
    }
    if profile_root
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some("profiles")
    {
        return profile_root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("default")
            .to_owned();
    }
    "default".to_owned()
}

impl OutboundWebhookHooks {
    /// Build the profile-scoped lifecycle layer, or `None` when the profile configures no
    /// outbound webhook targets (or `HERMES_SAFE_MODE` is active).
    pub fn for_profile(profile_root: &Path, explicit_profile: Option<&str>) -> Option<Self> {
        let profile_env = hermes_config::credentials::ProfileEnv::load(profile_root);
        let env = |name: &str| profile_env.resolve(name, |key| std::env::var(key).ok());
        if safe_mode_enabled(&env) {
            return None;
        }
        let profile = profile_name(profile_root, explicit_profile);
        let key = (profile_root.to_path_buf(), profile.clone());
        let mut cache = PROFILE_DISPATCHERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = cache.get(&key) {
            return Some(Self {
                dispatcher: Arc::clone(existing),
            });
        }
        let targets = iter_profile_targets(profile_root);
        if targets.is_empty() {
            return None;
        }
        let dispatcher = Arc::new(OutboundWebhookDispatcher::with_queue(
            targets,
            profile,
            false,
            Some(profile_root.to_path_buf()),
        ));
        dispatcher.register();
        cache.insert(key, Arc::clone(&dispatcher));
        Some(Self { dispatcher })
    }

    pub fn from_dispatcher(dispatcher: Arc<OutboundWebhookDispatcher>) -> Self {
        dispatcher.register();
        Self { dispatcher }
    }

    /// Rebuild and re-register the profile's outbound webhook dispatcher after a plugin
    /// force-reload or config change. Only this profile's cached dispatcher is replaced;
    /// registration is idempotent so a multiplexed profile manager keeps its other profiles live
    /// and repeated reloads never duplicate the process-exit registration.
    pub fn reload_profile(profile_root: &Path, explicit_profile: Option<&str>) -> Option<Self> {
        let profile = profile_name(profile_root, explicit_profile);
        let key = (profile_root.to_path_buf(), profile.clone());
        let previous = {
            let mut cache = PROFILE_DISPATCHERS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.remove(&key)
        };
        drop(previous);
        Self::for_profile(profile_root, Some(&profile))
    }

    /// Drop a cached dispatcher for a profile (plugin unload/removal); returns true when one was
    /// cached.
    pub fn unload_profile(profile_root: &Path, explicit_profile: Option<&str>) -> bool {
        let profile = profile_name(profile_root, explicit_profile);
        let key = (profile_root.to_path_buf(), profile);
        PROFILE_DISPATCHERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&key)
            .is_some()
    }

    pub fn dispatcher(&self) -> &Arc<OutboundWebhookDispatcher> {
        &self.dispatcher
    }
}

#[async_trait]
impl TurnHooks for OutboundWebhookHooks {
    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        if VALID_HOOKS.contains(&name) {
            let kwargs = payload.as_object().cloned().unwrap_or_default();
            self.dispatcher.enqueue_event(name, &kwargs);
        }
        Vec::new()
    }
}

/// Flush every registered process dispatcher (used at process exit).
pub async fn flush_process_queue() {
    flush_registered().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webhook::outbound::iter_profile_targets;
    use serde_json::json;

    static REGISTRATION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[test]
    fn profile_targets_resolve_secret_env_from_profile_scope_only() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("profiles").join("work");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "hooks:\n  outbound:\n    - url: http://127.0.0.1:9/hook\n      events: [post_tool_call]\n      secret_env: WORK_HOOK_SECRET\n",
        )
        .unwrap();
        std::fs::write(root.join(".env"), "WORK_HOOK_SECRET=profile-only-secret\n").unwrap();
        let targets = iter_profile_targets(&root);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].secret.as_deref(), Some("profile-only-secret"));
        assert_eq!(targets[0].secret_env.as_deref(), Some("WORK_HOOK_SECRET"));
    }

    #[tokio::test]
    async fn turn_hook_enqueues_post_tool_and_session_end_payloads() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(
            root.join("config.yaml"),
            "hooks:\n  outbound:\n    - url: http://127.0.0.1:9/hook\n      events: [post_tool_call, on_session_end]\n      matcher: terminal|echo\n      name: audit\n",
        )
        .unwrap();
        let hooks = OutboundWebhookHooks::for_profile(root, Some("work")).unwrap();
        assert!(hooks.dispatcher().targets()[0].matches_tool(Some("terminal")));
        assert!(!hooks.dispatcher().targets()[0].matches_tool(Some("read_file")));
        let results = hooks
            .invoke_hook(
                "post_tool_call",
                json!({"session_id": "s1", "tool_name": "terminal", "args": {"command": "echo hi"}, "result": "ok"}),
            )
            .await;
        assert!(results.is_empty());
        hooks
            .invoke_hook(
                "on_session_end",
                json!({"session_id": "s1", "completed": true, "turn_exit_reason": "completed"}),
            )
            .await;
        // Unknown hook names are ignored (no extra event enqueued).
        hooks.invoke_hook("not_a_hook", json!({})).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runtime_hook_signs_with_profile_secret_and_drains_durable_queue() {
        let _guard = REGISTRATION_LOCK.lock().await;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(String, String)>(4);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        let read = stream.read(&mut chunk).await.unwrap_or(0);
                        if read == 0 {
                            break;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                        let text = String::from_utf8_lossy(&buffer);
                        if let Some(index) = text.find("\r\n\r\n") {
                            let head = &text[..index];
                            let length = head
                                .lines()
                                .find_map(|line| {
                                    let (key, value) = line.split_once(':')?;
                                    key.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            if buffer.len() >= index + 4 + length {
                                let body = text[index + 4..index + 4 + length].to_owned();
                                let _ = tx.send((head.to_owned(), body)).await;
                                break;
                            }
                        }
                    }
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(
            root.join("config.yaml"),
            format!(
                "hooks:\n  outbound:\n    - url: http://{addr}/hook\n      name: audit\n      events: [post_tool_call, on_session_end]\n      secret_env: AUDIT_HOOK_SECRET\n"
            ),
        )
        .unwrap();
        std::fs::write(root.join(".env"), "AUDIT_HOOK_SECRET=s3cret-profile\n").unwrap();
        // Simulate a delivery persisted by a previous process (restart-safe drain): no secret
        // stored, it is re-resolved from the profile config on drain.
        let queued_body = br#"{"hook_event_name":"on_session_end","delivery_id":"restored-1"}"#;
        let queue = hermes_sqlite::SqliteOutboundWebhookQueue::open(root);
        queue
            .enqueue(
                &format!("http://{addr}/hook"),
                "audit",
                "on_session_end",
                queued_body,
                5,
                1.0,
            )
            .unwrap();

        let hooks = OutboundWebhookHooks::for_profile(root, Some("work")).unwrap();
        hooks
            .invoke_hook(
                "post_tool_call",
                json!({"session_id": "s1", "tool_name": "terminal", "args": {"command": "echo hi"}}),
            )
            .await;
        let received = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut events = Vec::new();
            while events.len() < 2 {
                match tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await {
                    Ok(Some(item)) => events.push(item),
                    _ => break,
                }
            }
            events
        })
        .await
        .unwrap();
        hooks.dispatcher().flush().await;
        assert_eq!(received.len(), 2, "{received:?}");
        let mut saw_restored = false;
        for (head, body) in &received {
            let lower = head.to_ascii_lowercase();
            assert!(lower.contains("x-hermes-signature-256: sha256="), "{head}");
            if body.contains("restored-1") {
                saw_restored = true;
            }
        }
        assert!(saw_restored, "{received:?}");
        assert_eq!(queue.count().unwrap(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn registration_is_idempotent_and_force_reload_replaces_only_the_profile_dispatcher() {
        let _guard = REGISTRATION_LOCK.lock().await;
        let directory = tempfile::tempdir().unwrap();
        let root_a = directory.path().join("profiles").join("a");
        let root_b = directory.path().join("profiles").join("b");
        for root in [&root_a, &root_b] {
            std::fs::create_dir_all(root).unwrap();
            std::fs::write(
                root.join("config.yaml"),
                "hooks:\n  outbound:\n    - url: http://127.0.0.1:9/one\n      events: [post_tool_call]\n",
            )
            .unwrap();
        }
        let baseline = crate::webhook::outbound::registered_dispatcher_count();
        let a1 = OutboundWebhookHooks::for_profile(&root_a, Some("a")).unwrap();
        let a2 = OutboundWebhookHooks::for_profile(&root_a, Some("a")).unwrap();
        assert!(Arc::ptr_eq(a1.dispatcher(), a2.dispatcher()));
        let after_a = crate::webhook::outbound::registered_dispatcher_count();
        assert_eq!(after_a, baseline + 1);
        // Duplicate register calls for the same dispatcher are idempotent.
        a1.dispatcher().register();
        a1.dispatcher().register();
        assert_eq!(
            crate::webhook::outbound::registered_dispatcher_count(),
            after_a
        );

        let b = OutboundWebhookHooks::for_profile(&root_b, Some("b")).unwrap();
        assert_eq!(
            crate::webhook::outbound::registered_dispatcher_count(),
            baseline + 2
        );
        assert_eq!(b.dispatcher().targets()[0].url, "http://127.0.0.1:9/one");

        // Config change + force-reload rebuilds only profile a's dispatcher.
        std::fs::write(
            root_a.join("config.yaml"),
            "hooks:\n  outbound:\n    - url: http://127.0.0.1:9/two\n      events: [post_tool_call]\n",
        )
        .unwrap();
        let reloaded = OutboundWebhookHooks::reload_profile(&root_a, Some("a")).unwrap();
        assert_eq!(
            reloaded.dispatcher().targets()[0].url,
            "http://127.0.0.1:9/two"
        );
        assert!(!Arc::ptr_eq(a1.dispatcher(), reloaded.dispatcher()));
        assert!(Arc::ptr_eq(
            b.dispatcher(),
            OutboundWebhookHooks::for_profile(&root_b, Some("b"))
                .unwrap()
                .dispatcher()
        ));
        assert!(OutboundWebhookHooks::unload_profile(&root_a, Some("a")));
        assert!(!OutboundWebhookHooks::unload_profile(&root_a, Some("a")));
    }

    #[tokio::test]
    async fn restored_queue_rows_reresolve_rotated_secret_and_drop_removed_targets() {
        use crate::codec::{hex, hmac_sha256};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(String, String)>(4);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        let read = stream.read(&mut chunk).await.unwrap_or(0);
                        if read == 0 {
                            break;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                        let text = String::from_utf8_lossy(&buffer);
                        if let Some(index) = text.find("\r\n\r\n") {
                            let head = &text[..index];
                            let length = head
                                .lines()
                                .find_map(|line| {
                                    let (key, value) = line.split_once(':')?;
                                    key.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            if buffer.len() >= index + 4 + length {
                                let body = text[index + 4..index + 4 + length].to_owned();
                                let _ = tx.send((head.to_owned(), body)).await;
                                break;
                            }
                        }
                    }
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(
            root.join("config.yaml"),
            format!(
                "hooks:\n  outbound:\n    - url: http://{addr}/hook\n      name: audit\n      events: [on_session_end]\n      secret_env: ROTATED_SECRET\n"
            ),
        )
        .unwrap();
        std::fs::write(root.join(".env"), "ROTATED_SECRET=old-secret\n").unwrap();
        let queue = hermes_sqlite::SqliteOutboundWebhookQueue::open(root);
        let body = br#"{"hook_event_name":"on_session_end","delivery_id":"rotated-1"}"#;
        let id = queue
            .enqueue(
                &format!("http://{addr}/hook"),
                "audit",
                "on_session_end",
                body,
                5,
                1.0,
            )
            .unwrap();
        // Rotate the secret after the row was persisted; the drain must reseal with the new one.
        std::fs::write(root.join(".env"), "ROTATED_SECRET=new-secret\n").unwrap();
        assert_eq!(
            crate::webhook::outbound::target_secret_from_profile(
                root,
                &format!("http://{addr}/hook"),
                "on_session_end"
            ),
            Some(Some("new-secret".to_owned()))
        );
        let dispatcher = Arc::new(OutboundWebhookDispatcher::with_queue(
            iter_profile_targets(root),
            "work",
            false,
            Some(root.to_path_buf()),
        ));
        dispatcher.flush().await;
        let (head, _body) = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let expected = format!("sha256={}", hex(&hmac_sha256(b"new-secret", body)));
        assert!(
            head.to_ascii_lowercase()
                .contains(&format!("x-hermes-signature-256: {expected}")),
            "{head}"
        );
        assert_eq!(queue.count().unwrap(), 0);

        // A target removed from config before restart drops its stale row without sending.
        queue
            .enqueue(
                &format!("http://{addr}/removed"),
                "removed",
                "on_session_end",
                body,
                5,
                2.0,
            )
            .unwrap();
        std::fs::write(root.join("config.yaml"), "hooks:\n  outbound: []\n").unwrap();
        assert_eq!(
            crate::webhook::outbound::target_secret_from_profile(
                root,
                &format!("http://{addr}/removed"),
                "on_session_end"
            ),
            None
        );
        let empty = Arc::new(OutboundWebhookDispatcher::with_queue(
            Vec::new(),
            "work",
            false,
            Some(root.to_path_buf()),
        ));
        empty.flush().await;
        empty.enqueue_event("on_session_end", &serde_json::Map::new());
        assert_eq!(queue.count().unwrap(), 0);
        let _ = id;
        server.abort();
    }
}
