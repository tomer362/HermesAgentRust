//! OS-keychain storage seam for the local vault key (upstream `agent/vault_keychain.py`).
//!
//! The default `file` mode keeps the key in `vault.key`; opt-in `vault.key_storage: keychain`
//! stores it through a [`KeychainBackend`] and leaves only a non-secret `vault.keyref` pointer
//! (`0600`, atomic) beside the ciphertext. The default command backend uses `security` on macOS
//! and `secret-tool` on Linux through the injectable [`CommandRunner`] seam; tests replace it
//! with an in-memory backend. No secret value or key material appears in error messages.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::secret_sources::command::{
    CommandOutput, CommandRequest, CommandRunner, SystemCommandRunner, build_minimal_provider_env,
};

use super::{VaultError, atomic_write};

pub const KEYCHAIN_SERVICE: &str = "Hermes Agent vault key";
pub const KEYREF_FILE: &str = "vault.keyref";

/// Injectable OS credential-store backend. Errors are safe strings (no key/password).
pub trait KeychainBackend: Send + Sync {
    fn label(&self) -> String;
    fn is_available(&self) -> bool {
        true
    }
    fn get_password(&self, service: &str, account: &str) -> Result<Option<String>, String>;
    fn set_password(&self, service: &str, account: &str, password: &str) -> Result<(), String>;
    /// True once the entry is gone (including when an earlier cleanup already removed it).
    fn delete_password(&self, service: &str, account: &str) -> Result<bool, String>;

    /// Write the key and read it back: a store that accepts a write it cannot return is unusable.
    fn store_key(&self, service: &str, account: &str, key: &str) -> Result<(), String> {
        self.set_password(service, account, key)?;
        match self.get_password(service, account)? {
            Some(readback) if readback == key => Ok(()),
            _ => Err("the OS keychain did not return the key it was given".to_owned()),
        }
    }
}

/// Non-secret pointer naming one keychain entry; `vault_dir` records which directory owns it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct KeyRef {
    pub storage: String,
    pub service: String,
    pub account: String,
    #[serde(default)]
    pub vault_dir: String,
}

impl KeyRef {
    pub(super) fn service(&self) -> &str {
        if self.service.trim().is_empty() {
            KEYCHAIN_SERVICE
        } else {
            &self.service
        }
    }
}

/// Handle to one keychain entry created for a copied vault, so a failed publication can
/// delete exactly the entry it created (upstream `discard_unpublished_vault_key`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeychainHandle {
    pub service: String,
    pub account: String,
}

pub(super) fn normalize_dir(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

pub(super) fn new_ref(vault_dir: &Path) -> KeyRef {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut random = [0u8; 9];
    let suffix = match SystemRandom::new().fill(&mut random) {
        Ok(()) => hex::encode(random),
        Err(_) => format!("{:x}", std::process::id()),
    };
    KeyRef {
        storage: "keychain".to_owned(),
        service: KEYCHAIN_SERVICE.to_owned(),
        account: format!("vault-{suffix}"),
        vault_dir: normalize_dir(vault_dir),
    }
}

pub(super) fn owns_ref(reference: &KeyRef, vault_dir: &Path) -> bool {
    !reference.vault_dir.is_empty() && reference.vault_dir == normalize_dir(vault_dir)
}

pub(super) fn read_ref(path: &Path) -> Result<Option<KeyRef>, VaultError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(VaultError::InvalidKeyRef(format!(
                "{} is unreadable; see `hermes vault key`",
                path.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(KEYREF_FILE)
            )));
        }
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let parsed: Value = serde_json::from_str(text).map_err(|_| {
        VaultError::InvalidKeyRef(format!(
            "{} is unreadable; see `hermes vault key`",
            KEYREF_FILE
        ))
    })?;
    let Some(object) = parsed.as_object() else {
        return Err(VaultError::InvalidKeyRef(format!(
            "{KEYREF_FILE} does not describe a keychain entry; see `hermes vault key`"
        )));
    };
    let storage = object.get("storage").and_then(Value::as_str).unwrap_or("");
    let account = object.get("account").and_then(Value::as_str).unwrap_or("");
    if storage != "keychain" || account.trim().is_empty() {
        return Err(VaultError::InvalidKeyRef(format!(
            "{KEYREF_FILE} does not describe a keychain entry; see `hermes vault key`"
        )));
    }
    Ok(Some(KeyRef {
        storage: storage.to_owned(),
        service: object
            .get("service")
            .and_then(Value::as_str)
            .unwrap_or(KEYCHAIN_SERVICE)
            .to_owned(),
        account: account.to_owned(),
        vault_dir: object
            .get("vault_dir")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    }))
}

pub(super) fn write_ref(path: &Path, reference: &KeyRef) -> Result<(), VaultError> {
    let bytes = serde_json::to_vec_pretty(reference)
        .map_err(|_| VaultError::Io("could not serialize vault key reference".to_owned()))?;
    atomic_write(path, &bytes, 0o600)
}

fn keychain_env() -> BTreeMap<String, String> {
    let source: BTreeMap<String, String> = std::env::vars().collect();
    build_minimal_provider_env(&source, &[], &BTreeMap::new())
}

fn run_command(
    runner: &dyn CommandRunner,
    program: &str,
    args: &[&str],
    stdin: Option<Vec<u8>>,
) -> CommandOutput {
    runner.run(&CommandRequest {
        program: program.to_owned(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        env: keychain_env(),
        timeout: Duration::from_secs(15),
        max_output_bytes: 64 * 1024,
        label: program.to_owned(),
        stdin,
    })
}

/// Command-backed keychain implementation: macOS `security`, Linux `secret-tool`. The command
/// runner seam keeps tests deterministic and never touches the real keychain.
pub struct CommandKeychain {
    runner: std::sync::Arc<dyn CommandRunner>,
}

impl CommandKeychain {
    pub fn new(runner: std::sync::Arc<dyn CommandRunner>) -> Self {
        Self { runner }
    }

    pub fn system() -> Self {
        Self {
            runner: std::sync::Arc::new(SystemCommandRunner),
        }
    }

    fn unsupported() -> bool {
        !(cfg!(target_os = "macos") || cfg!(target_os = "linux"))
    }

    fn run(
        &self,
        program: &str,
        args: &[&str],
        stdin: Option<Vec<u8>>,
    ) -> Result<CommandOutput, String> {
        if Self::unsupported() {
            return Err("no OS keychain command backend is available on this platform".to_owned());
        }
        let output = run_command(self.runner.as_ref(), program, args, stdin);
        if output.timed_out {
            return Err("the OS keychain command timed out".to_owned());
        }
        if output.spawn_error.is_some() {
            return Err("the OS keychain command is not installed or not executable".to_owned());
        }
        Ok(output)
    }
}

impl std::fmt::Debug for CommandKeychain {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CommandKeychain")
            .field("platform", &std::env::consts::OS)
            .finish()
    }
}

impl KeychainBackend for CommandKeychain {
    fn label(&self) -> String {
        if Self::unsupported() {
            return "unavailable: no OS keychain command backend on this platform".to_owned();
        }
        if cfg!(target_os = "macos") {
            "macOS Keychain (security)".to_owned()
        } else {
            "Secret Service (secret-tool)".to_owned()
        }
    }

    fn is_available(&self) -> bool {
        !Self::unsupported()
    }

    fn get_password(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        let output = if cfg!(target_os = "macos") {
            self.run(
                "security",
                &["find-generic-password", "-s", service, "-a", account, "-w"],
                None,
            )?
        } else {
            self.run(
                "secret-tool",
                &["lookup", "service", service, "account", account],
                None,
            )?
        };
        if output.status == 0 {
            let value = output.stdout_lossy();
            let value = value.trim_end_matches(['\r', '\n']);
            return Ok((!value.is_empty()).then(|| value.to_owned()));
        }
        if cfg!(target_os = "macos") && output.status == 44 {
            return Ok(None);
        }
        if !cfg!(target_os = "macos") {
            // `secret-tool lookup` exits 1 for a missing entry.
            let stderr = output.stderr_lossy().to_ascii_lowercase();
            if output.status == 1 && stderr.trim().is_empty() {
                return Ok(None);
            }
        }
        Err(format!(
            "the OS keychain did not answer (command exited {})",
            output.status
        ))
    }

    fn set_password(&self, service: &str, account: &str, password: &str) -> Result<(), String> {
        let output = if cfg!(target_os = "macos") {
            // Apple's security CLI accepts `-w <password>` only (no stdin contract).
            self.run(
                "security",
                &[
                    "add-generic-password",
                    "-U",
                    "-s",
                    service,
                    "-a",
                    account,
                    "-w",
                    password,
                ],
                None,
            )?
        } else {
            let label = format!("--label={KEYCHAIN_SERVICE}");
            self.run(
                "secret-tool",
                &["store", &label, "service", service, "account", account],
                Some(password.as_bytes().to_vec()),
            )?
        };
        if output.status == 0 {
            Ok(())
        } else {
            Err(format!(
                "the OS keychain refused the key (command exited {})",
                output.status
            ))
        }
    }

    fn delete_password(&self, service: &str, account: &str) -> Result<bool, String> {
        let output = if cfg!(target_os = "macos") {
            self.run(
                "security",
                &["delete-generic-password", "-s", service, "-a", account],
                None,
            )?
        } else {
            self.run(
                "secret-tool",
                &["clear", "service", service, "account", account],
                None,
            )?
        };
        if output.status == 0 {
            // `secret-tool clear` is idempotent; macOS `security` succeeds only when deleted.
            Ok(true)
        } else if cfg!(target_os = "macos") && output.status == 44 {
            Ok(true)
        } else if !cfg!(target_os = "macos") && output.status == 1 {
            // secret-tool clear exits 1 when nothing matched; treat as already gone.
            Ok(true)
        } else {
            // A missing entry on macOS may also surface as exit 44/253; verify by reading.
            match self.get_password(service, account) {
                Ok(None) => Ok(true),
                _ => Err(format!(
                    "the OS keychain did not remove the entry (command exited {})",
                    output.status
                )),
            }
        }
    }
}
