//! `hermes acp` — ACP (Agent Client Protocol) server entry point.
//!
//! The ACP adapter is not ported yet. `--version` still reports the native package version;
//! `--check`, setup flags and the server itself answer explicit parity errors.

use anyhow::{Result, bail};

pub struct AcpOptions {
    pub accept_hooks: bool,
    pub version: bool,
    pub check: bool,
    pub setup: bool,
    pub setup_browser: bool,
    pub yes: bool,
}

pub fn run(options: AcpOptions) -> Result<()> {
    let _ = (options.accept_hooks, options.yes);
    if options.version {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if options.check {
        bail!(
            "hermes acp --check is not supported by this port yet: the ACP adapter protocol packages and server are not ported."
        );
    }
    if options.setup {
        bail!(
            "hermes acp --setup is not supported by this port yet: configure a model with `hermes model` instead (ACP is not ported)."
        );
    }
    if options.setup_browser {
        bail!(
            "hermes acp --setup-browser is not supported by this port yet: browser_exec Chromium setup is not ported."
        );
    }
    bail!(
        "hermes acp is not supported by this port yet: the ACP (Agent Client Protocol) server adapter is not ported."
    )
}
