//! R2 release channel wire protocol and in-memory publication state machine.
//!
//! Bounded port of `hermes_cli/release_channels.py` (validators, canonical JSON, duplicate-key
//! rejection) and `scripts/releases/channels.py` (preview channel create/allocate/promote with
//! ETag CAS). Storage and authorization are injectable seams; no network or filesystem is touched
//! by this module.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use regex::Regex;
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::release_metadata::{artifact_key, package_versions, parse_attempt_ref, public_base};

pub const MAX_SEQUENCE: u64 = (1u64 << 32) - 1;
pub const MAX_METADATA: usize = 4 * 1024 * 1024;
pub const POLICIES: [&str; 4] = [
    "preview",
    "stable-release",
    "canary-release",
    "source-branch",
];
pub const BRANDINGS: [&str; 2] = ["preview", "stable"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelErrorKind {
    Invalid,
    NotFound,
    Conflict,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelError {
    pub kind: ChannelErrorKind,
    pub message: String,
}

impl ChannelError {
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            kind: ChannelErrorKind::Invalid,
            message: message.into(),
        }
    }
    fn not_found(message: impl Into<String>) -> Self {
        Self {
            kind: ChannelErrorKind::NotFound,
            message: message.into(),
        }
    }
    fn conflict(message: impl Into<String>) -> Self {
        Self {
            kind: ChannelErrorKind::Conflict,
            message: message.into(),
        }
    }
    pub fn is_conflict(&self) -> bool {
        self.kind == ChannelErrorKind::Conflict
    }
    pub fn is_not_found(&self) -> bool {
        self.kind == ChannelErrorKind::NotFound
    }
}

impl fmt::Display for ChannelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ChannelError {}

type Result<T> = std::result::Result<T, ChannelError>;

fn matches(pattern: &str, value: Option<&Value>, label: &str) -> Result<String> {
    let Some(text) = value.and_then(Value::as_str) else {
        return Err(ChannelError::invalid(format!("Invalid {label}")));
    };
    let regex = Regex::new(&format!("^(?:{pattern})$")).expect("valid static regex");
    if !regex.is_match(text) {
        return Err(ChannelError::invalid(format!("Invalid {label}")));
    }
    Ok(text.to_owned())
}

fn matches_text(pattern: &str, text: &str, label: &str) -> Result<String> {
    let regex = Regex::new(&format!("^(?:{pattern})$")).expect("valid static regex");
    if !regex.is_match(text) {
        return Err(ChannelError::invalid(format!("Invalid {label}")));
    }
    Ok(text.to_owned())
}

fn is_int(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(number)) if number.is_i64() || number.is_u64() => number.as_i64(),
        _ => None,
    }
}

fn integer(value: Option<&Value>, label: &str, minimum: i64, maximum: i64) -> Result<i64> {
    let Some(number) = is_int(value) else {
        return Err(ChannelError::invalid(format!("Invalid {label}")));
    };
    if number < minimum || number > maximum {
        return Err(ChannelError::invalid(format!("Invalid {label}")));
    }
    Ok(number)
}

pub fn validate_name_value(value: Option<&Value>) -> Result<String> {
    let name = matches(r"[a-z0-9]+(?:-[a-z0-9]+)*", value, "channel name")?;
    if name.len() > 32 || reserved_name(&name) {
        return Err(ChannelError::invalid("Invalid channel name"));
    }
    Ok(name)
}

pub fn validate_name(value: &str) -> Result<String> {
    validate_name_value(Some(&Value::String(value.to_owned())))
}

fn reserved_name(name: &str) -> bool {
    matches!(
        name,
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    )
}

pub fn validate_repository_value(value: Option<&Value>) -> Result<String> {
    matches(
        r"[A-Za-z0-9][A-Za-z0-9_-]*/[A-Za-z0-9][A-Za-z0-9_.-]*",
        value,
        "repository",
    )
}

pub fn validate_repository(value: &str) -> Result<String> {
    validate_repository_value(Some(&Value::String(value.to_owned())))
}

pub fn require_sha256(value: Option<&Value>) -> Result<String> {
    matches(r"[a-f0-9]{64}", value, "SHA256")
}

pub fn require_commit(value: Option<&Value>) -> Result<String> {
    matches(r"[a-f0-9]{40}", value, "commit")
}

pub fn build_prefix(build_id: Option<&Value>) -> Result<String> {
    Ok(format!(
        "releases/channel-builds/{}/",
        matches(r"[a-f0-9]{32}", build_id, "build ID")?
    ))
}

pub fn channel_key(name: &str) -> Result<String> {
    Ok(format!("releases/channels/{}.json", validate_name(name)?))
}

fn escape_canonical_string(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{09}' => out.push_str("\\t"),
            '\u{0a}' => out.push_str("\\n"),
            '\u{0c}' => out.push_str("\\f"),
            '\u{0d}' => out.push_str("\\r"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch if (ch as u32) <= 0x7e => out.push(ch),
            ch => {
                let mut buffer = [0u16; 2];
                for unit in ch.encode_utf16(&mut buffer) {
                    out.push_str(&format!("\\u{:04x}", unit));
                }
            }
        }
    }
    out.push('"');
}

fn write_canonical(out: &mut String, value: &Value) -> Result<()> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                out.push_str(&integer.to_string());
            } else if let Some(integer) = number.as_u64() {
                out.push_str(&integer.to_string());
            } else if let Some(float) = number.as_f64() {
                if !float.is_finite() {
                    return Err(ChannelError::invalid("Invalid channel JSON"));
                }
                out.push_str(&float.to_string());
            } else {
                return Err(ChannelError::invalid("Invalid channel JSON"));
            }
        }
        Value::String(text) => escape_canonical_string(out, text),
        Value::Array(values) => {
            out.push('[');
            for (index, item) in values.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(out, item)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                escape_canonical_string(out, key);
                out.push(':');
                write_canonical(out, item)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Python `json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True)` + `\n`.
pub fn canonical_json(value: &Value) -> Result<Vec<u8>> {
    let mut out = String::new();
    write_canonical(&mut out, value)?;
    out.push('\n');
    Ok(out.into_bytes())
}

struct UniqueValue(Value);

impl<'de> Deserialize<'de> for UniqueValue {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct UniqueVisitor;
        impl<'de> Visitor<'de> for UniqueVisitor {
            type Value = UniqueValue;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("JSON value without duplicate object keys")
            }
            fn visit_bool<E>(self, value: bool) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(Value::Bool(value)))
            }
            fn visit_i64<E>(self, value: i64) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(Value::Number(value.into())))
            }
            fn visit_u64<E>(self, value: u64) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(Value::Number(value.into())))
            }
            fn visit_f64<E>(self, value: f64) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(Value::Number(
                    serde_json::Number::from_f64(value).unwrap_or_else(|| 0.into()),
                )))
            }
            fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(Value::String(value.to_owned())))
            }
            fn visit_string<E>(self, value: String) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(Value::String(value)))
            }
            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }
            fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }
            fn visit_some<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                UniqueValue::deserialize(deserializer)
            }
            fn visit_seq<A>(self, mut access: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut values = Vec::new();
                while let Some(item) = access.next_element::<UniqueValue>()? {
                    values.push(item.0);
                }
                Ok(UniqueValue(Value::Array(values)))
            }
            fn visit_map<A>(self, mut access: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut map = Map::new();
                while let Some(key) = access.next_key::<String>()? {
                    if map.contains_key(&key) {
                        return Err(de::Error::custom("Duplicate JSON key"));
                    }
                    let value: UniqueValue = access.next_value()?;
                    map.insert(key, value.0);
                }
                Ok(UniqueValue(Value::Object(map)))
            }
        }
        deserializer.deserialize_any(UniqueVisitor)
    }
}

/// Decode a channel JSON object, refusing duplicate keys and non-object roots.
pub fn decode_json(body: &[u8]) -> Result<Value> {
    let text =
        std::str::from_utf8(body).map_err(|_| ChannelError::invalid("Invalid channel JSON"))?;
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let value = UniqueValue::deserialize(&mut deserializer)
        .map_err(|_| ChannelError::invalid("Invalid channel JSON"))?
        .0;
    if !value.is_object() {
        return Err(ChannelError::invalid("Channel metadata must be an object"));
    }
    Ok(value)
}

fn schema(value: &Value) -> Result<&Value> {
    if !value.is_object() || is_int(value.get("schema")) != Some(1) {
        return Err(ChannelError::invalid("Unsupported channel schema"));
    }
    Ok(value)
}

pub fn validate_identity(value: &Value) -> Result<Value> {
    if !value.is_object() {
        return Err(ChannelError::invalid("Invalid channel identity"));
    }
    matches(r"[a-f0-9]{16}", value.get("token"), "identity token")?;
    matches(
        r"[A-Za-z0-9][A-Za-z0-9 ._-]{0,79}",
        value.get("displayName"),
        "identity display name",
    )?;
    for field in ["appNamePascal", "artifactNamePascal"] {
        matches(r"[A-Za-z][A-Za-z0-9]{0,63}", value.get(field), field)?;
    }
    matches(r"[a-z][a-z0-9.-]{2,127}", value.get("appId"), "app ID")?;
    matches(
        r"[A-Za-z][A-Za-z0-9.-]{2,49}",
        value.get("msixAppIdWithOrg"),
        "MSIX identity",
    )?;
    matches(r"[a-z][a-z0-9-]{0,63}", value.get("cliName"), "CLI name")?;
    matches(
        r"[A-Za-z][A-Za-z0-9 ._-]{0,79}",
        value.get("windowsExecutableName"),
        "Windows executable",
    )?;
    Ok(value.clone())
}

fn validate_bundle_env(value: Option<&Value>) -> Result<()> {
    let Some(Value::Object(values)) = value else {
        return Err(ChannelError::invalid("Invalid bundle environment"));
    };
    for (key, item) in values {
        matches_text(r"[A-Za-z_][A-Za-z0-9_]*", key, "bundle environment name")?;
        if !item.is_null() {
            let Some(text) = item.as_str() else {
                return Err(ChannelError::invalid("Invalid bundle environment value"));
            };
            if text.contains('\0') {
                return Err(ChannelError::invalid("Invalid bundle environment value"));
            }
        }
    }
    Ok(())
}

pub fn validate_request(
    value: &Value,
    repository: Option<&str>,
    base_url: Option<&str>,
    policy: &str,
) -> Result<Value> {
    schema(value)?;
    build_prefix(value.get("buildId"))?;
    validate_name_value(value.get("channel"))?;
    let actual_repo = validate_repository_value(value.get("repository"))?;
    if let Some(repository) = repository
        && actual_repo.to_lowercase() != repository.to_lowercase()
    {
        return Err(ChannelError::invalid(
            "Channel repository authority mismatch",
        ));
    }
    require_commit(value.get("commit"))?;
    if value.get("controllerCommit").is_some() {
        require_commit(value.get("controllerCommit"))?;
    }
    matches(
        r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)",
        value.get("sourceVersion"),
        "source version",
    )?;
    let sequence = integer(value.get("sequence"), "sequence", 1, MAX_SEQUENCE as i64)? as u64;
    let versions =
        package_versions(sequence).map_err(|error| ChannelError::invalid(error.to_string()))?;
    if policy == "preview" {
        if value.get("version").and_then(Value::as_str) != Some(versions.0.as_str())
            || value.get("windowsVersion").and_then(Value::as_str) != Some(versions.1.as_str())
        {
            return Err(ChannelError::invalid(
                "Channel package version does not match sequence",
            ));
        }
    } else {
        let release_tag = matches(
            r"(?:canary\.20[0-9]{6}T[0-9]{6}Z-)?v[0-9]+\.[0-9]+\.[0-9]+(?:\+canary\.20[0-9]{6}T[0-9]{6}Z)?",
            value.get("releaseTag"),
            "release tag",
        )?;
        let published = crate::release_metadata::published_release_version(&release_tag);
        if value.get("version").and_then(Value::as_str) != published.as_deref() {
            return Err(ChannelError::invalid("Release package version mismatch"));
        }
        if let Some(archive_ref) = value.get("archiveRef").filter(|value| !value.is_null()) {
            let parsed = archive_ref.as_str().and_then(parse_attempt_ref);
            match parsed {
                None => {
                    if archive_ref.as_str() != Some(release_tag.as_str()) {
                        return Err(ChannelError::invalid("Invalid archive ref"));
                    }
                }
                Some((version, _)) => {
                    if value.get("version").and_then(Value::as_str) != Some(version.as_str()) {
                        return Err(ChannelError::invalid(
                            "Archive ref does not name the release version",
                        ));
                    }
                }
            }
        }
        let pattern = if policy == "canary-release" {
            r"[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+"
        } else {
            r"[0-9]+\.[0-9]+\.[0-9]+\.0"
        };
        let quad = matches(pattern, value.get("windowsVersion"), "Windows version")?;
        if quad
            .split('.')
            .any(|part| part.parse::<u64>().unwrap_or(u64::MAX) > 65535)
        {
            return Err(ChannelError::invalid("Invalid Windows version"));
        }
    }
    validate_identity(value.get("identity").unwrap_or(&Value::Null))?;
    validate_bundle_env(value.get("bundleEnv"))?;
    let base = value
        .get("publicBase")
        .and_then(Value::as_str)
        .ok_or_else(|| ChannelError::invalid("Invalid request archive authority"))?;
    let trimmed = public_base(base).map_err(|error| ChannelError::invalid(error.to_string()))?;
    if trimmed != base {
        return Err(ChannelError::invalid("Invalid request archive authority"));
    }
    if let Some(base_url) = base_url {
        let expected =
            public_base(base_url).map_err(|error| ChannelError::invalid(error.to_string()))?;
        if base != expected {
            return Err(ChannelError::invalid("Request archive authority mismatch"));
        }
    }
    Ok(value.clone())
}

fn validate_head(value: &Value) -> Result<Option<Value>> {
    if value.is_null() {
        return Ok(None);
    }
    if !value.is_object() {
        return Err(ChannelError::invalid("Invalid channel head"));
    }
    let prefix = build_prefix(value.get("buildId"))?;
    integer(
        value.get("sequence"),
        "head sequence",
        1,
        MAX_SEQUENCE as i64,
    )?;
    if value.get("manifestKey").and_then(Value::as_str)
        != Some(format!("{prefix}build.json").as_str())
    {
        return Err(ChannelError::invalid("Invalid channel manifest key"));
    }
    require_sha256(value.get("sha256"))?;
    Ok(Some(value.clone()))
}

pub fn validate_record(
    value: &Value,
    name: Option<&str>,
    repository: Option<&str>,
) -> Result<Value> {
    schema(value)?;
    for field in [
        "name",
        "repository",
        "policy",
        "state",
        "revision",
        "nextSequence",
        "identity",
        "head",
    ] {
        if value.get(field).is_none() {
            return Err(ChannelError::invalid("Missing channel record fields"));
        }
    }
    let record_name = validate_name_value(value.get("name"))?;
    if let Some(name) = name
        && record_name != name
    {
        return Err(ChannelError::invalid(
            "Channel name does not match object key",
        ));
    }
    let actual_repo = validate_repository_value(value.get("repository"))?;
    if let Some(repository) = repository
        && actual_repo.to_lowercase() != repository.to_lowercase()
    {
        return Err(ChannelError::invalid(
            "Channel repository authority mismatch",
        ));
    }
    let policy = value.get("policy").and_then(Value::as_str).unwrap_or("");
    let state = value.get("state").and_then(Value::as_str).unwrap_or("");
    if !POLICIES.contains(&policy) || !["active", "retired"].contains(&state) {
        return Err(ChannelError::invalid("Invalid channel policy or state"));
    }
    let revision = integer(
        value.get("revision"),
        "channel revision",
        1,
        (1i64 << 53) - 1,
    )?;
    let _ = revision;
    let next_sequence = integer(
        value.get("nextSequence"),
        "next sequence",
        1,
        MAX_SEQUENCE as i64 + 1,
    )?;
    let head = validate_head(value.get("head").unwrap_or(&Value::Null))?;
    if let Some(head) = &head {
        let head_sequence = head.get("sequence").and_then(Value::as_i64).unwrap_or(0);
        if head_sequence >= next_sequence {
            return Err(ChannelError::invalid(
                "Channel head exceeds allocation high-water",
            ));
        }
    }
    if policy == "source-branch" {
        let delivery = value.get("delivery").cloned().unwrap_or(Value::Null);
        if !value.get("identity").is_some_and(Value::is_null)
            || head.is_some()
            || delivery.get("kind").and_then(Value::as_str) != Some("source-branch")
        {
            return Err(ChannelError::invalid(
                "Source branch cannot carry native artifacts",
            ));
        }
        let branch = matches(
            r"[A-Za-z0-9][A-Za-z0-9_./-]*",
            delivery.get("branch"),
            "source branch",
        )?;
        if branch.contains("..")
            || branch.contains("//")
            || branch.ends_with('/')
            || branch.ends_with('.')
            || branch.ends_with(".lock")
        {
            return Err(ChannelError::invalid("Invalid source branch"));
        }
    } else {
        validate_identity(value.get("identity").unwrap_or(&Value::Null))?;
    }
    if state == "retired" {
        validate_name_value(value.get("destination"))?;
        matches(
            r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)",
            value.get("minimumVersion"),
            "retirement minimum version",
        )?;
        if validate_head(value.get("destinationHead").unwrap_or(&Value::Null))?.is_none() {
            return Err(ChannelError::invalid(
                "Retirement requires a pinned destination head",
            ));
        }
        if is_int(value.get("receiverProtocol")) != Some(1) {
            return Err(ChannelError::invalid(
                "Unsupported retirement receiver protocol",
            ));
        }
        let receiver = value.get("receiver").cloned().unwrap_or(Value::Null);
        if !["in-place", "discontinued"]
            .contains(&receiver.get("kind").and_then(Value::as_str).unwrap_or(""))
        {
            return Err(ChannelError::invalid("Invalid retirement receiver kind"));
        }
        let last_head = validate_head(value.get("lastHead").unwrap_or(&Value::Null))?;
        if last_head != head {
            return Err(ChannelError::invalid("Retirement last head mismatch"));
        }
    }
    Ok(value.clone())
}

pub fn validate_manifest(value: &Value, record: &Value, base_url: &str) -> Result<Value> {
    schema(value)?;
    if let Some(protocol) = value
        .get("receiverProtocol")
        .filter(|value| !value.is_null())
    {
        integer(Some(protocol), "receiver protocol", 1, (1i64 << 53) - 1)?;
    }
    let repository = record
        .get("repository")
        .and_then(Value::as_str)
        .ok_or_else(|| ChannelError::invalid("Missing channel record fields"))?;
    let policy = record
        .get("policy")
        .and_then(Value::as_str)
        .unwrap_or("preview");
    let request_value = value
        .get("request")
        .ok_or_else(|| ChannelError::invalid("Unsupported channel schema"))?;
    let request = validate_request(request_value, Some(repository), Some(base_url), policy)?;
    if request.get("identity") != record.get("identity") {
        return Err(ChannelError::invalid("Manifest channel identity mismatch"));
    }
    if request.get("channel") != record.get("name") {
        return Err(ChannelError::invalid("Manifest channel mismatch"));
    }
    if let Some(head) = record.get("head").filter(|head| !head.is_null())
        && ["buildId", "sequence"]
            .iter()
            .any(|field| request.get(*field) != head.get(*field))
    {
        return Err(ChannelError::invalid(
            "Manifest does not match channel head",
        ));
    }
    let Some(packages) = value.get("packages").and_then(Value::as_array) else {
        return Err(ChannelError::invalid("Build manifest has no packages"));
    };
    if packages.is_empty() {
        return Err(ChannelError::invalid("Build manifest has no packages"));
    }
    let build_id = request.get("buildId").cloned().unwrap_or(Value::Null);
    let mut prefixes = vec![build_prefix(Some(&build_id))?];
    if ["stable-release", "canary-release"].contains(&policy) {
        let archive = request
            .get("archiveRef")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .or_else(|| request.get("releaseTag").and_then(Value::as_str))
            .ok_or_else(|| ChannelError::invalid("Invalid archive ref"))?;
        prefixes.push(format!("releases/tag/{archive}/"));
    }
    let mut seen = std::collections::BTreeSet::new();
    for package in packages {
        if !package.is_object() {
            return Err(ChannelError::invalid("Invalid native package"));
        }
        let platform = package
            .get("platform")
            .and_then(Value::as_str)
            .unwrap_or("");
        let arch = package.get("arch").and_then(Value::as_str).unwrap_or("");
        let variant = package.get("variant").and_then(Value::as_str).unwrap_or("");
        if !["darwin", "win32"].contains(&platform)
            || !["arm64", "x64"].contains(&arch)
            || variant != "bundled"
        {
            return Err(ChannelError::invalid("Unsupported channel package target"));
        }
        let target = (platform.to_owned(), arch.to_owned(), variant.to_owned());
        if !seen.insert(target) {
            return Err(ChannelError::invalid("Duplicate package target"));
        }
        let Some(artifact) = package.get("artifact").filter(|value| value.is_object()) else {
            return Err(ChannelError::invalid("Invalid package artifact"));
        };
        let key = artifact.get("key").and_then(Value::as_str).unwrap_or("");
        let key = artifact_key(key).map_err(|_| ChannelError::invalid("Invalid artifact key"))?;
        if !prefixes.iter().any(|prefix| key.starts_with(prefix)) {
            return Err(ChannelError::invalid(
                "Artifact outside admitted build namespace",
            ));
        }
        require_sha256(artifact.get("sha256"))?;
        integer(artifact.get("size"), "artifact size", 1, (1i64 << 53) - 1)?;
        let (identity_field, version_field, signing_field) = if platform == "darwin" {
            ("appId", "version", "teamId")
        } else {
            ("msixAppIdWithOrg", "windowsVersion", "publisher")
        };
        let identity = request.get("identity").unwrap_or(&Value::Null);
        if package.get("identity") != identity.get(identity_field)
            || package.get("version") != request.get(version_field)
        {
            return Err(ChannelError::invalid(
                "Native package identity or version mismatch",
            ));
        }
        let signing = package
            .get(signing_field)
            .and_then(Value::as_str)
            .unwrap_or("");
        if signing.is_empty() || signing.chars().any(|ch| (ch as u32) < 32) {
            return Err(ChannelError::invalid("Missing native signing identity"));
        }
        if platform == "darwin" {
            matches_text(r"[A-Z0-9]{10}", signing, "Apple team ID")?;
        }
        let Some(feed) = package.get("feed").filter(|value| value.is_object()) else {
            return Err(ChannelError::invalid(
                "Channel native metadata requires a neutral stable feed",
            ));
        };
        if feed.get("channel").and_then(Value::as_str) != Some("stable") {
            return Err(ChannelError::invalid(
                "Channel native metadata requires a neutral stable feed",
            ));
        }
        let feed_key = feed.get("key").and_then(Value::as_str).unwrap_or("");
        let feed_key =
            artifact_key(feed_key).map_err(|_| ChannelError::invalid("Invalid artifact key"))?;
        if !prefixes.iter().any(|prefix| feed_key.starts_with(prefix)) {
            return Err(ChannelError::invalid(
                "Native metadata outside admitted build namespace",
            ));
        }
    }
    Ok(value.clone())
}

/// Injectable channel object store (R2ChannelStore stand-in).
pub trait ChannelStore: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, String)>>;
    fn put(&self, key: &str, body: &[u8], etag: Option<&str>) -> Result<()>;
    fn keys(&self, prefix: &str) -> Result<Vec<String>>;
}

/// Deterministic in-memory channel object store with ETag CAS semantics.
#[derive(Default)]
pub struct MemoryChannelStore {
    inner: Mutex<BTreeMap<String, (Vec<u8>, String)>>,
    counter: AtomicU64,
}

impl MemoryChannelStore {
    pub fn new() -> Self {
        Self::default()
    }
}

fn store_key(key: &str) -> Result<String> {
    artifact_key(key).map_err(|_| ChannelError::invalid("Invalid artifact key"))
}

impl ChannelStore for MemoryChannelStore {
    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, String)>> {
        let key = store_key(key)?;
        Ok(self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned())
    }

    fn put(&self, key: &str, body: &[u8], etag: Option<&str>) -> Result<()> {
        let key = store_key(key)?;
        if body.len() > MAX_METADATA {
            return Err(ChannelError::invalid("Channel metadata exceeds size limit"));
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match (etag, inner.get(&key)) {
            (Some(expected), Some((_, current))) if current != expected => {
                return Err(ChannelError::conflict(format!(
                    "Channel write conflict: {key}"
                )));
            }
            (Some(_), None) => {
                return Err(ChannelError::conflict(format!(
                    "Channel write conflict: {key}"
                )));
            }
            (None, Some(_)) => {
                return Err(ChannelError::conflict(format!(
                    "Channel write conflict: {key}"
                )));
            }
            _ => {}
        }
        let next = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
        inner.insert(key, (body.to_vec(), format!("\"etag-{next}\"")));
        Ok(())
    }

    fn keys(&self, prefix: &str) -> Result<Vec<String>> {
        Ok(self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .filter(|key| key.starts_with(prefix))
            .cloned()
            .collect())
    }
}

pub trait ChannelAuthorize: Send + Sync {
    fn authorize(&self, action: &str, record: &Value) -> Result<()>;
}

#[derive(Clone, Debug, Default)]
pub struct AllowAllAuthorize;

impl ChannelAuthorize for AllowAllAuthorize {
    fn authorize(&self, _action: &str, _record: &Value) -> Result<()> {
        Ok(())
    }
}

pub type BuildVerifier = Arc<dyn Fn(&Value, &Value) -> bool + Send + Sync>;

/// Preview channel administrative/publish state machine.
pub struct ChannelPublisher {
    pub store: Arc<dyn ChannelStore>,
    pub repository: String,
    pub public_base: String,
    pub authorize: Arc<dyn ChannelAuthorize>,
    pub verify_build: Option<BuildVerifier>,
}

fn preview_identity(name: &str, token: &str) -> Result<Value> {
    let pascal = format!("HermesChannel{token}");
    let identity = json!({
        "token": token,
        "displayName": format!("Hermes {name}"),
        "appId": format!("ai.hermes.channel.h{token}"),
        "appNamePascal": pascal,
        "artifactNamePascal": pascal,
        "cliName": format!("hermes-{name}"),
        "windowsExecutableName": pascal,
        "msixAppIdWithOrg": format!("NousResearch.{pascal}"),
    });
    validate_identity(&identity)
}

impl ChannelPublisher {
    pub fn new(
        store: Arc<dyn ChannelStore>,
        repository: &str,
        public_base_url: &str,
        authorize: Arc<dyn ChannelAuthorize>,
    ) -> Result<Self> {
        let repository = validate_repository(repository)
            .map_err(|error| ChannelError::invalid(error.message))?;
        let public_base = public_base(public_base_url)
            .map_err(|error| ChannelError::invalid(error.to_string()))?;
        Ok(Self {
            store,
            repository,
            public_base,
            authorize,
            verify_build: None,
        })
    }

    pub fn with_verify_build(mut self, verify: BuildVerifier) -> Self {
        self.verify_build = Some(verify);
        self
    }

    fn read_record(&self, name: &str) -> Result<Option<(Value, String)>> {
        let Some((body, etag)) = self.store.get(&channel_key(name)?)? else {
            return Ok(None);
        };
        let value = decode_json(&body)?;
        let record = validate_record(&value, Some(name), Some(&self.repository))?;
        Ok(Some((record, etag)))
    }

    fn write_object(&self, key: &str, value: &Value, etag: Option<&str>) -> Result<()> {
        let body = canonical_json(value)?;
        self.store.put(key, &body, etag)?;
        let current = self.store.get(key)?;
        match current {
            Some((stored, _)) if stored == body => Ok(()),
            Some(_) => Err(ChannelError::conflict(format!(
                "Channel changed before authenticated readback: {key}"
            ))),
            None => Err(ChannelError::invalid(format!(
                "Committed {key}; authenticated readback missing"
            ))),
        }
    }

    fn preview(&self, action: &str, record: &Value) -> Result<()> {
        if record.get("policy").and_then(Value::as_str) != Some("preview") {
            return Err(ChannelError::invalid(
                "Protected release policy requires its existing release gate",
            ));
        }
        if record.get("state").and_then(Value::as_str) != Some("active") {
            return Err(ChannelError::invalid(
                "Retired channel is permanently closed to publication",
            ));
        }
        self.authorize.authorize(action, record)
    }

    /// Create (or return existing) preview channel with a caller-supplied identity token.
    pub fn create_preview(&self, name: &str, token: &str) -> Result<Value> {
        validate_name(name)?;
        if let Some((record, _)) = self.read_record(name)? {
            self.preview("create", &record)?;
            return Ok(record);
        }
        matches_text(r"[a-f0-9]{16}", token, "identity token")?;
        let record = json!({
            "schema": 1,
            "name": name,
            "repository": self.repository,
            "policy": "preview",
            "state": "active",
            "revision": 1,
            "nextSequence": 1,
            "head": null,
            "identity": preview_identity(name, token)?,
        });
        self.authorize.authorize("create", &record)?;
        validate_record(&record, Some(name), Some(&self.repository))?;
        let identity_key = format!("releases/channel-identities/{token}.json");
        if self.store.get(&identity_key)?.is_none() {
            let identity_record = canonical_json(&json!({
                "schema": 1,
                "repository": self.repository,
                "channel": name,
            }))?;
            self.store.put(&identity_key, &identity_record, None)?;
        }
        match self.write_object(&channel_key(name)?, &record, None) {
            Ok(()) => Ok(record),
            Err(error) if error.is_conflict() => {
                let Some((winner, _)) = self.read_record(name)? else {
                    return Err(error);
                };
                self.preview("create", &winner)?;
                Ok(winner)
            }
            Err(error) => Err(error),
        }
    }

    /// Allocate the next immutable build request on a preview channel.
    pub fn allocate(
        &self,
        build_id: &str,
        name: &str,
        commit: &str,
        source_version: &str,
        bundle_env: Value,
        controller_commit: Option<&str>,
    ) -> Result<Value> {
        let Some((record, etag)) = self.read_record(name)? else {
            return Err(ChannelError::not_found(format!(
                "Channel not found: {name}"
            )));
        };
        self.preview("allocate", &record)?;
        let sequence = record
            .get("nextSequence")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let (version, windows_version) =
            package_versions(sequence).map_err(|error| ChannelError::invalid(error.to_string()))?;
        let mut request = json!({
            "schema": 1,
            "buildId": build_id,
            "channel": name,
            "sequence": sequence,
            "repository": self.repository,
            "commit": commit,
            "sourceVersion": source_version,
            "version": version,
            "windowsVersion": windows_version,
            "identity": record.get("identity").cloned().unwrap_or(Value::Null),
            "bundleEnv": bundle_env,
            "publicBase": self.public_base,
        });
        if let Some(controller_commit) = controller_commit {
            request["controllerCommit"] = Value::String(controller_commit.to_owned());
        }
        validate_request(
            &request,
            Some(&self.repository),
            Some(&self.public_base),
            "preview",
        )?;
        let mut updated = record.clone();
        let revision = record.get("revision").and_then(Value::as_u64).unwrap_or(0);
        updated["revision"] = json!(revision + 1);
        updated["nextSequence"] = json!(sequence + 1);
        updated["lastAllocation"] = json!({"buildId": build_id, "sequence": sequence});
        validate_record(&updated, Some(name), Some(&self.repository))?;
        self.write_object(&channel_key(name)?, &updated, Some(&etag))?;
        let prefix = build_prefix(Some(&Value::String(build_id.to_owned())))?;
        self.write_object(&format!("{prefix}request.json"), &request, None)?;
        Ok(request)
    }

    /// Read and validate an immutable admitted request by build id.
    pub fn request(&self, build_id: &str) -> Result<Value> {
        let build_id_value = Value::String(build_id.to_owned());
        let prefix = build_prefix(Some(&build_id_value))?;
        let key = format!("{prefix}request.json");
        let Some((body, _)) = self.store.get(&key)? else {
            return Err(ChannelError::not_found(format!(
                "Request not found: {build_id}"
            )));
        };
        let decoded = decode_json(&body)?;
        let channel_name = validate_name_value(decoded.get("channel"))?;
        let Some((record, _)) = self.read_record(&channel_name)? else {
            return Err(ChannelError::not_found("Request channel not found"));
        };
        let policy = record
            .get("policy")
            .and_then(Value::as_str)
            .unwrap_or("preview");
        let request = validate_request(
            &decoded,
            Some(&self.repository),
            Some(&self.public_base),
            policy,
        )?;
        if request.get("buildId").and_then(Value::as_str) != Some(build_id) {
            return Err(ChannelError::invalid("Request build ID mismatch"));
        }
        Ok(request)
    }

    /// Store a completed build manifest under `build_prefix(build_id) + build.json`.
    pub fn put_build_manifest(&self, build_id: &str, manifest: &Value) -> Result<()> {
        let prefix = build_prefix(Some(&Value::String(build_id.to_owned())))?;
        let body = canonical_json(manifest)?;
        self.store.put(&format!("{prefix}build.json"), &body, None)
    }

    /// Promote a completed build manifest to the preview channel head.
    pub fn promote(&self, build_id: &str) -> Result<Value> {
        let request = self.request(build_id)?;
        let prefix = build_prefix(Some(&Value::String(build_id.to_owned())))?;
        let manifest_key = format!("{prefix}build.json");
        let Some((raw, _)) = self.store.get(&manifest_key)? else {
            return Err(ChannelError::not_found("Complete build manifest not found"));
        };
        let manifest = decode_json(&raw)?;
        if manifest.get("request") != Some(&request) {
            return Err(ChannelError::invalid(
                "Build manifest differs from immutable admitted request",
            ));
        }
        let head = json!({
            "buildId": build_id,
            "sequence": request.get("sequence").cloned().unwrap_or(Value::Null),
            "manifestKey": manifest_key,
            "sha256": hex::encode(Sha256::digest(&raw)),
        });
        let channel_name = request
            .get("channel")
            .and_then(Value::as_str)
            .ok_or_else(|| ChannelError::invalid("Invalid channel name"))?;
        let Some((record, etag)) = self.read_record(channel_name)? else {
            return Err(ChannelError::not_found("Publication channel not found"));
        };
        self.preview("promote", &record)?;
        if record.get("identity") != request.get("identity")
            || request.get("sequence").and_then(Value::as_u64)
                >= record.get("nextSequence").and_then(Value::as_u64)
        {
            return Err(ChannelError::invalid(
                "Request channel identity or allocation mismatch",
            ));
        }
        let mut candidate = record.clone();
        candidate["head"] = head.clone();
        let revision = record.get("revision").and_then(Value::as_u64).unwrap_or(0);
        candidate["revision"] = json!(revision + 1);
        validate_record(&candidate, Some(channel_name), Some(&self.repository))?;
        validate_manifest(&manifest, &candidate, &self.public_base)?;
        if record.get("head") == Some(&head) {
            return Ok(record);
        }
        if let Some(live) = record.get("head").filter(|head| !head.is_null()) {
            let live_sequence = live.get("sequence").and_then(Value::as_u64).unwrap_or(0);
            let request_sequence = request.get("sequence").and_then(Value::as_u64).unwrap_or(0);
            if live_sequence >= request_sequence {
                return Err(ChannelError::invalid(
                    "A newer build is published; stale completion refused",
                ));
            }
        }
        if let Some(verify) = &self.verify_build
            && !verify(&request, &manifest)
        {
            return Err(ChannelError::invalid(
                "Publication requires complete native build qualification",
            ));
        }
        self.write_object(&channel_key(channel_name)?, &candidate, Some(&etag))?;
        Ok(candidate)
    }

    /// List every channel record in the namespace.
    pub fn list(&self) -> Result<Vec<Value>> {
        let mut result = Vec::new();
        let mut keys = self.store.keys("releases/channels/")?;
        keys.sort();
        for key in keys {
            let name = key
                .strip_prefix("releases/channels/")
                .and_then(|rest| rest.strip_suffix(".json"))
                .unwrap_or("");
            if channel_key(name)? != key {
                return Err(ChannelError::invalid("Invalid object in channel namespace"));
            }
            let Some((record, _)) = self.read_record(name)? else {
                return Err(ChannelError::invalid("Listed channel disappeared"));
            };
            result.push(record);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn identity() -> Value {
        json!({
            "token": "0123456789abcdef",
            "displayName": "Hermes preview",
            "appId": "ai.hermes.channel.h0123456789abcdef",
            "appNamePascal": "HermesChannel0123456789abcdef",
            "artifactNamePascal": "HermesChannel0123456789abcdef",
            "cliName": "hermes-preview",
            "windowsExecutableName": "HermesChannel0123456789abcdef",
            "msixAppIdWithOrg": "NousResearch.HermesChannel0123456789abcdef",
        })
    }

    fn build_id() -> &'static str {
        "0123456789abcdef0123456789abcdef"
    }

    fn publisher(store: Arc<MemoryChannelStore>) -> ChannelPublisher {
        ChannelPublisher::new(
            store,
            "NousResearch/hermes-agent",
            "https://cdn.example.com",
            Arc::new(AllowAllAuthorize),
        )
        .unwrap()
    }

    fn manifest(request: &Value) -> Value {
        let prefix = build_prefix(request.get("buildId")).unwrap();
        let key = format!("{prefix}Hermes-win.msixbundle");
        let feed_key = format!("{prefix}stable.appinstaller");
        json!({
            "schema": 1,
            "request": request,
            "packages": [{
                "platform": "win32",
                "arch": "x64",
                "variant": "bundled",
                "identity": request["identity"]["msixAppIdWithOrg"],
                "version": request["windowsVersion"],
                "publisher": "CN=Hermes",
                "artifact": {"key": key, "sha256": "a".repeat(64), "size": 123},
                "feed": {"channel": "stable", "key": feed_key},
            }],
        })
    }

    #[test]
    fn canonical_json_matches_python_sorting_and_escaping() {
        let value = json!({"b": [1, 2.5, null, true], "a": "é\n", "c": {"z": 1}});
        let bytes = canonical_json(&value).unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "{\"a\":\"\\u00e9\\n\",\"b\":[1,2.5,null,true],\"c\":{\"z\":1}}\n"
        );
        assert_eq!(decode_json(b"{\"a\":1}").unwrap(), json!({"a": 1}));
        assert!(decode_json(b"{\"a\":1,\"a\":2}").is_err());
        assert!(decode_json(b"[]").is_err());
        assert!(decode_json(b"{bad").is_err());
    }

    #[test]
    fn validators_accept_and_reject_channel_shapes() {
        assert_eq!(validate_name("stable").unwrap(), "stable");
        assert!(validate_name("CON").is_err());
        assert!(validate_name("a--b").is_err());
        assert!(validate_name(&"a".repeat(33)).is_err());
        assert_eq!(validate_repository("Org/repo.js").unwrap(), "Org/repo.js");
        assert!(validate_repository("bad").is_err());
        let build_id_value = json!(build_id());
        assert_eq!(
            build_prefix(Some(&build_id_value)).unwrap(),
            "releases/channel-builds/0123456789abcdef0123456789abcdef/"
        );
        assert_eq!(
            channel_key("stable").unwrap(),
            "releases/channels/stable.json"
        );
        let identity = identity();
        assert_eq!(validate_identity(&identity).unwrap(), identity);
        let mut bad_identity = identity.clone();
        bad_identity["token"] = json!("XYZ");
        assert!(validate_identity(&bad_identity).is_err());

        let request = json!({
            "schema": 1,
            "buildId": build_id(),
            "channel": "preview-one",
            "sequence": 1,
            "repository": "NousResearch/hermes-agent",
            "commit": "abcdef1234567890abcdef1234567890abcdef12",
            "sourceVersion": "0.19.0",
            "version": "0.0.1",
            "windowsVersion": "0.0.1.0",
            "identity": identity,
            "bundleEnv": {"HERMES_HOME": "/x", "OPTIONAL": null},
            "publicBase": "https://cdn.example.com",
        });
        assert!(validate_request(&request, None, None, "preview").is_ok());
        let mut mismatch = request.clone();
        mismatch["version"] = json!("0.0.2");
        assert!(
            validate_request(&mismatch, None, None, "preview")
                .unwrap_err()
                .message
                .contains("does not match sequence")
        );
        let mut bad_env = request.clone();
        bad_env["bundleEnv"]["BAD-KEY"] = json!("x");
        assert!(validate_request(&bad_env, None, None, "preview").is_err());
        let mut wrong_repo = request.clone();
        wrong_repo["repository"] = json!("Other/repo");
        assert!(
            validate_request(
                &wrong_repo,
                Some("NousResearch/hermes-agent"),
                None,
                "preview"
            )
            .is_err()
        );
        let record = json!({
            "schema": 1,
            "name": "preview-one",
            "repository": "NousResearch/hermes-agent",
            "policy": "preview",
            "state": "active",
            "revision": 1,
            "nextSequence": 2,
            "identity": identity,
            "head": null,
        });
        assert!(
            validate_record(
                &record,
                Some("preview-one"),
                Some("NousResearch/hermes-agent")
            )
            .is_ok()
        );
        let mut head_too_new = record.clone();
        head_too_new["head"] = json!({
            "buildId": build_id(),
            "sequence": 2,
            "manifestKey": "releases/channel-builds/0123456789abcdef0123456789abcdef/build.json",
            "sha256": "a".repeat(64)
        });
        assert!(validate_record(&head_too_new, None, None).is_err());
        let mut source = record.clone();
        source["policy"] = json!("source-branch");
        source["identity"] = json!(null);
        source["delivery"] = json!({"kind": "source-branch", "branch": "release/0.19"});
        assert!(validate_record(&source, None, None).is_ok());
        source["delivery"]["branch"] = json!("../bad");
        assert!(validate_record(&source, None, None).is_err());
        let mut retired = record.clone();
        retired["state"] = json!("retired");
        retired["destination"] = json!("stable");
        retired["minimumVersion"] = json!("0.19.0");
        retired["destinationHead"] = head_too_new["head"].clone();
        retired["destinationHead"]["sequence"] = json!(1);
        retired["receiverProtocol"] = json!(1);
        retired["receiver"] = json!({"kind": "in-place"});
        retired["lastHead"] = json!(null);
        assert!(validate_record(&retired, None, None).is_ok());
        retired["receiverProtocol"] = json!(2);
        assert!(validate_record(&retired, None, None).is_err());
    }

    #[test]
    fn preview_publisher_create_allocate_promote_state_machine() {
        let store = Arc::new(MemoryChannelStore::new());
        let publisher = publisher(store.clone());
        let record = publisher
            .create_preview("preview-one", "0123456789abcdef")
            .unwrap();
        assert_eq!(record["revision"], 1);
        assert_eq!(record["nextSequence"], 1);
        assert!(record["head"].is_null());
        assert!(
            store
                .get("releases/channel-identities/0123456789abcdef.json")
                .unwrap()
                .is_some()
        );
        // Idempotent create returns existing record.
        let again = publisher
            .create_preview("preview-one", "0123456789abcdef")
            .unwrap();
        assert_eq!(again, record);

        let request = publisher
            .allocate(
                build_id(),
                "preview-one",
                "abcdef1234567890abcdef1234567890abcdef12",
                "0.19.0",
                json!({}),
                Some("abcdef1234567890abcdef1234567890abcdef12"),
            )
            .unwrap();
        assert_eq!(request["sequence"], 1);
        assert_eq!(request["version"], "0.0.1");
        assert_eq!(request["windowsVersion"], "0.0.1.0");
        assert_eq!(
            request["controllerCommit"],
            "abcdef1234567890abcdef1234567890abcdef12"
        );
        let updated = publisher.read_record("preview-one").unwrap().unwrap().0;
        assert_eq!(updated["revision"], 2);
        assert_eq!(updated["nextSequence"], 2);
        assert_eq!(updated["lastAllocation"]["buildId"], build_id());
        assert_eq!(publisher.request(build_id()).unwrap(), request);

        // Promote requires a complete manifest matching the request.
        let build_manifest = manifest(&request);
        assert!(
            publisher
                .promote(build_id())
                .unwrap_err()
                .message
                .contains("Complete build manifest not found")
        );
        publisher
            .put_build_manifest(build_id(), &build_manifest)
            .unwrap();
        let promoted = publisher.promote(build_id()).unwrap();
        assert_eq!(promoted["revision"], 3);
        assert_eq!(promoted["head"]["buildId"], build_id());
        assert_eq!(promoted["head"]["sequence"], 1);
        assert_eq!(
            promoted["head"]["manifestKey"],
            "releases/channel-builds/0123456789abcdef0123456789abcdef/build.json"
        );
        // Idempotent re-promote returns the current record.
        assert_eq!(publisher.promote(build_id()).unwrap(), promoted);
        assert_eq!(publisher.list().unwrap(), vec![promoted.clone()]);

        // A live head at a higher sequence refuses a stale completion.
        let stale_store = Arc::new(MemoryChannelStore::new());
        let stale_publisher = publisher_for(&stale_store);
        stale_publisher
            .create_preview("preview-one", "0123456789abcdef")
            .unwrap();
        let stale_request = stale_publisher
            .allocate(
                build_id(),
                "preview-one",
                "abcdef1234567890abcdef1234567890abcdef12",
                "0.19.0",
                json!({}),
                None,
            )
            .unwrap();
        stale_publisher
            .put_build_manifest(build_id(), &manifest(&stale_request))
            .unwrap();
        let mut live = stale_store
            .get("releases/channels/preview-one.json")
            .unwrap()
            .unwrap();
        let mut live_record = decode_json(&live.0).unwrap();
        live_record["head"] = json!({
            "buildId": "ffffffffffffffffffffffffffffffff",
            "sequence": 2,
            "manifestKey": "releases/channel-builds/ffffffffffffffffffffffffffffffff/build.json",
            "sha256": "b".repeat(64)
        });
        live_record["nextSequence"] = json!(4);
        live.0 = canonical_json(&live_record).unwrap();
        stale_store
            .put("releases/channels/preview-one.json", &live.0, Some(&live.1))
            .unwrap();
        let stale_error = stale_publisher.promote(build_id()).unwrap_err();
        assert!(
            stale_error.message.contains("stale completion refused"),
            "{}",
            stale_error.message
        );

        // Manifest validation catches identity/version/signing/feed mistakes.
        let mut bad_manifest = manifest(&request);
        bad_manifest["packages"][0]["publisher"] = json!("");
        assert!(validate_manifest(&bad_manifest, &promoted, "https://cdn.example.com").is_err());
        let mut bad_artifact = manifest(&request);
        bad_artifact["packages"][0]["artifact"]["key"] = json!("releases/other/x.msixbundle");
        assert!(validate_manifest(&bad_artifact, &promoted, "https://cdn.example.com").is_err());
        let mut bad_feed = manifest(&request);
        bad_feed["packages"][0]["feed"]["channel"] = json!("canary");
        assert!(validate_manifest(&bad_feed, &promoted, "https://cdn.example.com").is_err());
        let mut bad_request_manifest = manifest(&request);
        bad_request_manifest["request"]["channel"] = json!("other");
        assert!(
            validate_manifest(&bad_request_manifest, &promoted, "https://cdn.example.com").is_err()
        );
    }

    fn publisher_for(store: &Arc<MemoryChannelStore>) -> ChannelPublisher {
        ChannelPublisher::new(
            store.clone(),
            "NousResearch/hermes-agent",
            "https://cdn.example.com",
            Arc::new(AllowAllAuthorize),
        )
        .unwrap()
    }

    #[test]
    fn publisher_requires_authorization_and_qualification_and_rejects_retired_channel() {
        struct Reject;
        impl ChannelAuthorize for Reject {
            fn authorize(&self, action: &str, _record: &Value) -> Result<()> {
                Err(ChannelError::invalid(format!("denied {action}")))
            }
        }
        let store = Arc::new(MemoryChannelStore::new());
        let rejecting = ChannelPublisher::new(
            store.clone(),
            "NousResearch/hermes-agent",
            "https://cdn.example.com",
            Arc::new(Reject),
        )
        .unwrap();
        assert!(
            rejecting
                .create_preview("preview-one", "0123456789abcdef")
                .unwrap_err()
                .message
                .contains("denied create")
        );

        // Build a channel directly, then fail qualification on promote.
        let publisher = publisher(store);
        publisher
            .create_preview("preview-one", "0123456789abcdef")
            .unwrap();
        let request = publisher
            .allocate(
                build_id(),
                "preview-one",
                "abcdef1234567890abcdef1234567890abcdef12",
                "0.19.0",
                json!({}),
                None,
            )
            .unwrap();
        publisher
            .put_build_manifest(build_id(), &manifest(&request))
            .unwrap();
        let qualified = Arc::new(AtomicBool::new(false));
        let flag = qualified.clone();
        let publisher = publisher.with_verify_build(Arc::new(move |_request, _manifest| {
            flag.load(Ordering::SeqCst)
        }));
        let error = publisher.promote(build_id()).unwrap_err();
        assert!(
            error
                .message
                .contains("complete native build qualification")
        );
        qualified.store(true, Ordering::SeqCst);
        assert_eq!(
            publisher.promote(build_id()).unwrap()["head"]["buildId"],
            build_id()
        );

        // Invalid channel names and retired records stay closed.
        assert!(
            publisher
                .create_preview("Bad Name", "0123456789abcdef")
                .unwrap_err()
                .message
                .contains("Invalid channel name")
        );
        let mut retired = publisher.read_record("preview-one").unwrap().unwrap().0;
        retired["state"] = json!("retired");
        retired["destination"] = json!("preview-one");
        let mut retired_value = retired.clone();
        retired_value["destination"] = json!("preview-one");
        let error = publisher.preview("promote", &retired_value).unwrap_err();
        assert!(error.message.contains("Retired channel"));
    }
}
