//! Redacted stderr logging for the ACP stdio transport.
//!
//! Stdout carries ACP JSON-RPC frames, so every diagnostic goes to stderr and passes through the
//! shared credential redactor before it is written.

use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use hermes_tools::redact::redact_sensitive_text;

/// Redact credentials from one log line (upstream `RedactingFormatter` boundary).
pub fn redact_log_line(line: &str) -> String {
    redact_sensitive_text(line, true)
}

/// One timestamped, redacted stderr logger usable by CLI and server diagnostics.
#[derive(Clone)]
pub struct AcpLogger {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl Default for AcpLogger {
    fn default() -> Self {
        Self {
            writer: Arc::new(Mutex::new(Box::new(io::stderr()))),
        }
    }
}

impl AcpLogger {
    pub fn new(writer: impl Write + Send + 'static) -> Self {
        Self {
            writer: Arc::new(Mutex::new(Box::new(writer))),
        }
    }

    /// Write one level-prefixed diagnostic line after credential redaction.
    pub fn log(&self, level: &str, message: &str) {
        let stamp = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S");
        let line = format!("{stamp} [{level}] acp: {message}");
        let line = redact_log_line(&line);
        if let Ok(mut writer) = self.writer.lock() {
            let _ = writeln!(writer, "{line}");
            let _ = writer.flush();
        }
    }

    pub fn info(&self, message: &str) {
        self.log("INFO", message);
    }

    pub fn warn(&self, message: &str) {
        self.log("WARNING", message);
    }
}
