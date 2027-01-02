//! Parsers for the `browser` and `computer_use` sections of `config.yaml`.
//!
//! Mirrors the bounded permissive readers in upstream `browser/session_cloud.py` and
//! `tools/computer_use/cua_backend.py`: missing or malformed values fall back to the
//! upstream defaults rather than disabling the tool.

use std::io;

use saphyr::{Scalar, Yaml};

use crate::yaml::{document_for, field, scalar};

fn string_or(node: Option<&Yaml<'_>>, default: &str) -> String {
    match node.and_then(scalar) {
        Some(Scalar::String(text)) => text.trim().to_owned(),
        Some(Scalar::Integer(number)) => number.to_string(),
        Some(Scalar::Boolean(flag)) => flag.to_string(),
        Some(Scalar::Null) | None => default.to_owned(),
        _ => default.to_owned(),
    }
}

fn bool_or(node: Option<&Yaml<'_>>, default: bool) -> bool {
    match node.and_then(scalar) {
        Some(Scalar::Boolean(flag)) => flag,
        Some(Scalar::Integer(number)) => number != 0,
        Some(Scalar::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "" => default,
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        _ => default,
    }
}

fn i64_or(node: Option<&Yaml<'_>>, default: i64) -> i64 {
    match node.and_then(scalar) {
        Some(Scalar::Integer(number)) => number,
        Some(Scalar::FloatingPoint(number)) => number.into_inner() as i64,
        Some(Scalar::String(text)) => text.trim().parse().unwrap_or(default),
        _ => default,
    }
}

fn string_list(node: Option<&Yaml<'_>>) -> Vec<String> {
    match node {
        Some(node) if node.is_sequence() => node
            .as_sequence()
            .into_iter()
            .flatten()
            .filter_map(scalar)
            .filter_map(|value| match value {
                Scalar::String(text) => Some(text.trim().to_owned()),
                _ => None,
            })
            .filter(|value| !value.is_empty())
            .collect(),
        Some(node) => string_or(Some(node), "")
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect(),
        None => Vec::new(),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct BrowserSettings {
    pub inactivity_timeout: i64,
    pub command_timeout: i64,
    pub headed: bool,
    pub allow_private_urls: bool,
    pub engine: String,
    pub executable_path: String,
    pub user_data_dir: String,
    pub chromium_args: Vec<String>,
    pub auto_local_for_private_urls: bool,
    pub cloud_provider: String,
    pub cdp_url: String,
    pub use_real_profile: bool,
    pub real_profile_autoclose: bool,
    pub real_profile_pin: String,
    pub dialog_policy: String,
    pub dialog_timeout_s: f64,
}

impl Default for BrowserSettings {
    fn default() -> Self {
        Self {
            inactivity_timeout: 120,
            command_timeout: 30,
            headed: false,
            allow_private_urls: false,
            engine: "auto".to_owned(),
            executable_path: String::new(),
            user_data_dir: String::new(),
            chromium_args: Vec::new(),
            auto_local_for_private_urls: true,
            cloud_provider: String::new(),
            cdp_url: String::new(),
            use_real_profile: false,
            real_profile_autoclose: false,
            real_profile_pin: String::new(),
            dialog_policy: "must_respond".to_owned(),
            dialog_timeout_s: 300.0,
        }
    }
}

impl BrowserSettings {
    pub fn parse(document: &str) -> io::Result<Self> {
        let root = document_for(document)?;
        let section = root
            .as_ref()
            .and_then(|node| field(node, "browser"))
            .filter(|node| node.is_mapping());
        let defaults = Self::default();
        let engine =
            string_or(section.and_then(|node| field(node, "engine")), "auto").to_ascii_lowercase();
        let engine = if engine == "chrome" || engine.is_empty() {
            "auto".to_owned()
        } else {
            engine
        };
        let dialog_policy = string_or(
            section.and_then(|node| field(node, "dialog_policy")),
            "must_respond",
        );
        let dialog_policy = match dialog_policy.as_str() {
            "must_respond" | "auto_dismiss" | "auto_accept" => dialog_policy,
            _ => "must_respond".to_owned(),
        };
        let timeout = i64_or(
            section.and_then(|node| field(node, "dialog_timeout_s")),
            300,
        );
        Ok(Self {
            inactivity_timeout: i64_or(
                section.and_then(|node| field(node, "inactivity_timeout")),
                defaults.inactivity_timeout,
            )
            .max(30),
            command_timeout: i64_or(
                section.and_then(|node| field(node, "command_timeout")),
                defaults.command_timeout,
            )
            .max(5),
            headed: bool_or(section.and_then(|node| field(node, "headed")), false),
            allow_private_urls: bool_or(
                section.and_then(|node| field(node, "allow_private_urls")),
                false,
            ),
            engine,
            executable_path: string_or(section.and_then(|node| field(node, "executable_path")), ""),
            user_data_dir: string_or(section.and_then(|node| field(node, "user_data_dir")), ""),
            chromium_args: string_list(section.and_then(|node| field(node, "chromium_args"))),
            auto_local_for_private_urls: bool_or(
                section.and_then(|node| field(node, "auto_local_for_private_urls")),
                true,
            ),
            cloud_provider: string_or(section.and_then(|node| field(node, "cloud_provider")), "")
                .to_ascii_lowercase(),
            cdp_url: string_or(section.and_then(|node| field(node, "cdp_url")), ""),
            use_real_profile: bool_or(
                section.and_then(|node| field(node, "use_real_profile")),
                false,
            ),
            real_profile_autoclose: bool_or(
                section.and_then(|node| field(node, "real_profile_autoclose")),
                false,
            ),
            real_profile_pin: string_or(
                section.and_then(|node| field(node, "real_profile_pin")),
                "",
            ),
            dialog_policy,
            dialog_timeout_s: if timeout > 0 { timeout as f64 } else { 300.0 },
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ComputerUseSettings {
    pub cua_telemetry: bool,
    pub autostart: bool,
    pub native_wayland: bool,
    pub max_image_dimension: i64,
    pub capture_after_mode: String,
    pub ax_max_elements: i64,
    pub permission_mode: String,
    pub capability_manifest: String,
    pub allow_unsigned_driver: bool,
    pub no_overlay: Option<bool>,
}

impl Default for ComputerUseSettings {
    fn default() -> Self {
        Self {
            cua_telemetry: false,
            autostart: false,
            native_wayland: false,
            max_image_dimension: 1456,
            capture_after_mode: "som".to_owned(),
            ax_max_elements: 200,
            permission_mode: "standard".to_owned(),
            capability_manifest: String::new(),
            allow_unsigned_driver: false,
            no_overlay: None,
        }
    }
}

impl ComputerUseSettings {
    pub fn parse(document: &str) -> io::Result<Self> {
        let root = document_for(document)?;
        let section = root
            .as_ref()
            .and_then(|node| field(node, "computer_use"))
            .filter(|node| node.is_mapping());
        let defaults = Self::default();
        let mode = string_or(
            section.and_then(|node| field(node, "permission_mode")),
            "standard",
        )
        .to_ascii_lowercase();
        let permission_mode = if mode == "bounded" {
            "bounded".to_owned()
        } else {
            "standard".to_owned()
        };
        let no_overlay = match section
            .and_then(|node| field(node, "no_overlay"))
            .and_then(scalar)
        {
            Some(Scalar::Boolean(flag)) => Some(flag),
            Some(Scalar::Integer(number)) => Some(number != 0),
            Some(Scalar::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Some(true),
                "0" | "false" | "no" | "off" => Some(false),
                _ => None,
            },
            _ => None,
        };
        Ok(Self {
            cua_telemetry: bool_or(section.and_then(|node| field(node, "cua_telemetry")), false),
            autostart: bool_or(section.and_then(|node| field(node, "autostart")), false),
            native_wayland: bool_or(
                section.and_then(|node| field(node, "native_wayland")),
                false,
            ),
            max_image_dimension: i64_or(
                section.and_then(|node| field(node, "max_image_dimension")),
                defaults.max_image_dimension,
            ),
            capture_after_mode: string_or(
                section.and_then(|node| field(node, "capture_after_mode")),
                "som",
            ),
            ax_max_elements: i64_or(
                section.and_then(|node| field(node, "ax_max_elements")),
                defaults.ax_max_elements,
            )
            .max(0),
            permission_mode,
            capability_manifest: string_or(
                section.and_then(|node| field(node, "capability_manifest")),
                "",
            ),
            allow_unsigned_driver: bool_or(
                section.and_then(|node| field(node, "allow_unsigned_driver")),
                false,
            ),
            no_overlay,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_section_parses_defaults_and_overrides() {
        let parsed = BrowserSettings::parse(
            "browser:\n  allow_private_urls: true\n  cloud_provider: BrowserBase\n  cdp_url: ws://127.0.0.1:9222/devtools/browser/x\n  dialog_policy: auto_dismiss\n  dialog_timeout_s: 12\n  chromium_args: [--no-sandbox, --x]\n",
        )
        .unwrap();
        assert!(parsed.allow_private_urls);
        assert_eq!(parsed.cloud_provider, "browserbase");
        assert_eq!(parsed.cdp_url, "ws://127.0.0.1:9222/devtools/browser/x");
        assert_eq!(parsed.dialog_policy, "auto_dismiss");
        assert_eq!(parsed.dialog_timeout_s, 12.0);
        assert_eq!(parsed.chromium_args, vec!["--no-sandbox", "--x"]);
        assert_eq!(parsed.command_timeout, 30);
    }

    #[test]
    fn invalid_values_fall_back_permissively() {
        let parsed = BrowserSettings::parse(
            "browser:\n  dialog_policy: nope\n  engine: chrome\n  allow_private_urls: nope\n",
        )
        .unwrap();
        assert_eq!(parsed.dialog_policy, "must_respond");
        assert_eq!(parsed.engine, "auto");
        assert!(!parsed.allow_private_urls);
    }

    #[test]
    fn computer_use_section_parses_and_clamps() {
        let parsed = ComputerUseSettings::parse(
            "computer_use:\n  permission_mode: unrestricted\n  ax_max_elements: -5\n  capture_after_mode: vision\n  no_overlay: false\n",
        )
        .unwrap();
        assert_eq!(parsed.permission_mode, "standard");
        assert_eq!(parsed.ax_max_elements, 0);
        assert_eq!(parsed.capture_after_mode, "vision");
        assert_eq!(parsed.no_overlay, Some(false));
        let auto = ComputerUseSettings::parse("computer_use:\n  no_overlay: null\n").unwrap();
        assert_eq!(auto.no_overlay, None);
        let invalid = ComputerUseSettings::parse("computer_use:\n  no_overlay: nope\n").unwrap();
        assert_eq!(invalid.no_overlay, None);
    }
}
