//! `/status` trailing Docker egress proxy section.
//!
//! The implementation is shared with the dashboard (`hermes_config::egress`) so the CLI and
//! `GET /api/egress/status` render the same status text and redacted mapping previews.

pub use hermes_config::egress::status_lines;
