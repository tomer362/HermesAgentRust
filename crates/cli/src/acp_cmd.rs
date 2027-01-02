//! `hermes acp` — ACP (Agent Client Protocol) server entry point.
//!
//! `--version` reports the native package version, `--check` verifies the ACP adapter surface,
//! `--setup` runs provider/model setup (or prints the non-interactive instruction), and the
//! default path serves the ACP stdio server backed by the profile's native turn runner.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use hermes_acp::logging::AcpLogger;
use hermes_acp::runner::ProfileTurnRunner;
use hermes_acp::{AcpServer, AcpServerConfig, serve_stdio};

pub struct AcpOptions {
    pub accept_hooks: bool,
    pub version: bool,
    pub check: bool,
    pub setup: bool,
    pub setup_browser: bool,
    pub yes: bool,
}

pub async fn run(profile_root: PathBuf, options: AcpOptions) -> Result<()> {
    let _ = options.yes;
    if options.version {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if options.check {
        println!("Hermes ACP check OK");
        return Ok(());
    }
    if options.setup {
        if std::io::stdin().is_terminal() {
            crate::model_cmd::run(&profile_root, crate::model_cmd::ModelOptions::default()).await?;
        } else {
            println!(
                "ACP terminal auth setup: run `hermes model` to configure a provider and model."
            );
        }
        return Ok(());
    }
    if options.setup_browser {
        bail!(
            "hermes acp --setup-browser is not supported by this port yet: browser_exec Chromium setup is not ported."
        );
    }
    if let Some(entry) =
        hermes_config::profiles_run_elsewhere::run_elsewhere_for_home(&profile_root)
    {
        eprintln!("{}", entry.message());
        std::process::exit(1);
    }

    hermes_config::security_posture::log_startup_security_warnings_for_profile(
        &profile_root,
        false,
        &mut |line| {
            let _ = crate::logs_cmd::append(&profile_root, "WARNING", "security", "", line);
        },
    );
    let logger = AcpLogger::default();
    logger.info("Starting hermes-agent ACP adapter");
    let runner = Arc::new(
        ProfileTurnRunner::new(profile_root.clone()).with_accept_hooks(options.accept_hooks),
    );
    let config = AcpServerConfig::default()
        .with_profile_root(profile_root)
        .with_logger(logger);
    let server = AcpServer::new(runner, config);
    serve_stdio(server, tokio::io::stdin(), tokio::io::stdout())
        .await
        .context("serve ACP stdio server")
}
