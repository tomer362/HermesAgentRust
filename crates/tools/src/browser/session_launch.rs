//! Local browser session launch orchestration for `browser_exec`
//! (upstream `browser/session.py` local branch and `browser/session_real_profile.py`).
//!
//! When no configured/live CDP override or cloud provider serves a session and
//! `browser.use_real_profile` is on, the session layer launches the consented real-profile
//! browser. If that fails (unsupported default, locked profile, purged copy, missing binary,
//! ...), a fresh local Chromium (or Lightpanda when `browser.engine` selects it) serves the
//! session instead and the tool result carries the `real_profile_unavailable` note telling the
//! model its session is signed out. Every launch goes through the injectable
//! [`SessionBrowserLauncher`] seam so tests never spawn a process.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use hermes_config::browser::BrowserSettings;

use crate::browser::launch::{
    ChromiumLaunchOptions, LaunchedBrowser, LightpandaLaunchOptions, SystemSpawner,
    launch_chromium, launch_lightpanda,
};
use crate::browser::real_profile_lifecycle::{RealProfileSession, real_profile_cdp};

/// Stop handle kept by the owning [`crate::browser::Browser`] for a locally launched session.
pub trait SessionKeepalive: Send + Sync {
    fn stop(&self);
}

struct RealProfileKeepalive(RealProfileSession);

impl SessionKeepalive for RealProfileKeepalive {
    fn stop(&self) {
        self.0.terminate();
    }
}

struct BrowserKeepalive(LaunchedBrowser);

impl SessionKeepalive for BrowserKeepalive {
    fn stop(&self) {
        self.0.stop();
    }
}

/// A launched local browser endpoint plus its optional process-stop handle.
pub struct SessionLaunch {
    pub cdp_url: String,
    pub keepalive: Option<Arc<dyn SessionKeepalive>>,
}

impl SessionLaunch {
    pub fn endpoint(cdp_url: impl Into<String>) -> Self {
        Self {
            cdp_url: cdp_url.into(),
            keepalive: None,
        }
    }
}

/// Injectable local session launch seam.
#[async_trait]
pub trait SessionBrowserLauncher: Send + Sync {
    /// `Ok(Some(launch))` when the consented real profile is ready, `Ok(None)` when consent is
    /// off, or `Err(message)` when it cannot load (caller falls back to a fresh browser).
    async fn launch_real_profile(
        &self,
        profile: &Path,
        settings: &BrowserSettings,
    ) -> Result<Option<SessionLaunch>, String>;

    /// Launch a fresh local browser (Chromium by default, Lightpanda when configured).
    async fn launch_fresh(
        &self,
        profile: &Path,
        settings: &BrowserSettings,
        session_key: &str,
    ) -> Result<SessionLaunch, String>;
}

/// Production launcher using the consented real-profile lifecycle and local launcher seams.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemSessionLauncher;

#[async_trait]
impl SessionBrowserLauncher for SystemSessionLauncher {
    async fn launch_real_profile(
        &self,
        profile: &Path,
        settings: &BrowserSettings,
    ) -> Result<Option<SessionLaunch>, String> {
        let Some(session) = real_profile_cdp(profile, settings).await? else {
            return Ok(None);
        };
        let cdp_url = session.cdp_url.clone();
        Ok(Some(SessionLaunch {
            cdp_url,
            keepalive: Some(Arc::new(RealProfileKeepalive(session))),
        }))
    }

    async fn launch_fresh(
        &self,
        profile: &Path,
        settings: &BrowserSettings,
        session_key: &str,
    ) -> Result<SessionLaunch, String> {
        let spawner = SystemSpawner;
        let launched = if settings.engine.eq_ignore_ascii_case("lightpanda") {
            let mut options = LightpandaLaunchOptions::for_session(format!("hermes-{session_key}"));
            options.block_private_networks = !settings.allow_private_urls;
            launch_lightpanda(profile, &options, &spawner).await?
        } else {
            let mut options = ChromiumLaunchOptions::for_key(format!("session-{session_key}"));
            options.ephemeral = settings.user_data_dir.trim().is_empty();
            options.sandbox_bypass = true;
            options.timeout =
                std::time::Duration::from_secs((settings.command_timeout.max(5) as u64).min(120));
            launch_chromium(profile, settings, &options, &spawner).await?
        };
        let cdp_url = launched.cdp_url.clone();
        Ok(SessionLaunch {
            cdp_url,
            keepalive: Some(Arc::new(BrowserKeepalive(launched))),
        })
    }
}
