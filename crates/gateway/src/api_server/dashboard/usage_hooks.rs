//! Profile plugin `fetch_account_usage` hook runner for dashboard background warming.
//!
//! The dashboard's `UsageWarmer` fallback fetches plugin-provider usage on the background worker
//! thread. Loading the profile plugin host lazily per fetch keeps the hot model-options request
//! off the plugin worker while reusing the host's isolated hook dispatch (`fetch_account_usage`)
//! and fail-open semantics (a discovery failure yields no hook results).

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use hermes_providers::usage_windows::hooks::AccountUsageHookRunner;
use hermes_tools::plugins::PluginHost;
use serde_json::Value;

pub(super) struct ProfilePluginUsageHooks {
    profile_root: PathBuf,
}

impl ProfilePluginUsageHooks {
    pub(super) fn new(profile_root: &Path) -> Self {
        Self {
            profile_root: profile_root.to_path_buf(),
        }
    }
}

#[async_trait]
impl AccountUsageHookRunner for ProfilePluginUsageHooks {
    async fn fetch_account_usage(
        &self,
        provider: &str,
        base_url: Option<&str>,
        api_key: Option<&str>,
    ) -> Result<Vec<Value>, String> {
        let Ok(host) = PluginHost::load_profile(&self.profile_root).await else {
            return Ok(Vec::new());
        };
        let host = std::sync::Arc::new(host);
        let results = host
            .fetch_account_usage_hook(provider, base_url, api_key)
            .await;
        host.shutdown().await;
        Ok(results)
    }
}
