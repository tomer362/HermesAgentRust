#![forbid(unsafe_code)]

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;

fn run(state: &Path, arguments: &[&str], stdin: Option<&str>, env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().unwrap();
    if let Some(input) = stdin {
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    }
    child.wait_with_output().unwrap()
}

fn cli(state: &Path, arguments: &[&str]) -> Output {
    run(state, arguments, None, &[])
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn combined(output: &Output) -> String {
    format!("{}{}", stdout(output), stderr(output))
}

fn seed(state: &Path, config: &str) -> std::path::PathBuf {
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    std::fs::write(profile.join(".env"), "").unwrap();
    profile
}

#[test]
fn vault_and_secrets_non_interactive_lifecycle_and_permissions() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state, "model:\n  default: safe-model\n");

    let before = cli(&state, &["vault", "status", "--json"]);
    assert!(before.status.success(), "{}", stderr(&before));
    let status: serde_json::Value = serde_json::from_str(&stdout(&before)).unwrap();
    assert_eq!(status["initialized"], false);

    let init = cli(&state, &["vault", "init"]);
    assert!(init.status.success(), "{}", stderr(&init));
    assert!(stdout(&init).contains("Initialized vault"));
    let key_path = profile.join("vault/vault.key");
    let vault_path = profile.join("vault/vault.json.enc");
    assert!(key_path.is_file());
    assert!(vault_path.is_file());
    let key_bytes = std::fs::read(&key_path).unwrap();
    assert_eq!(key_bytes.len(), 32);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&vault_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(profile.join("vault"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    let status = cli(&state, &["vault", "status", "--json"]);
    assert!(status.status.success());
    let parsed: serde_json::Value = serde_json::from_str(&stdout(&status)).unwrap();
    assert_eq!(parsed["initialized"], true);
    assert_eq!(parsed["locked"], false);
    assert_eq!(parsed["item_count"], 0);
    assert_eq!(parsed["healthy"], true);
    #[cfg(unix)]
    assert_eq!(parsed["key_mode"], 0o600);

    // Init is idempotent and never overwrites an existing key.
    let again = cli(&state, &["vault", "init"]);
    assert!(again.status.success(), "{}", stderr(&again));
    assert_eq!(std::fs::read(&key_path).unwrap(), key_bytes);

    let secret = "vault-secret-value-1234567890";
    let set = run(
        &state,
        &["secrets", "set", "API_KEY", "--stdin"],
        Some(&format!("{secret}\n")),
        &[],
    );
    assert!(set.status.success(), "{}", stderr(&set));
    assert!(!combined(&set).contains(secret), "{}", combined(&set));

    // Metadata never contains the secret value.
    for arguments in [
        &["secrets", "list", "--json"][..],
        &["vault", "list", "--json"][..],
        &["vault", "status", "--json"][..],
    ] {
        let listed = cli(&state, arguments);
        assert!(listed.status.success(), "{}", stderr(&listed));
        let text = combined(&listed);
        assert!(text.contains("API_KEY") || arguments == ["vault", "status", "--json"]);
        assert!(!text.contains(secret), "{text}");
    }

    let resolved = cli(&state, &["secrets", "resolve", "${vault:API_KEY}"]);
    assert!(resolved.status.success(), "{}", stderr(&resolved));
    assert_eq!(stdout(&resolved).trim(), secret);

    let got = cli(&state, &["vault", "get", "API_KEY"]);
    assert!(got.status.success(), "{}", stderr(&got));
    assert_eq!(stdout(&got).trim(), secret);

    let rotated_value = "rotated-secret-value-abcdefghij";
    let rotate = cli(
        &state,
        &["secrets", "rotate", "API_KEY", "--value", rotated_value],
    );
    assert!(rotate.status.success(), "{}", stderr(&rotate));
    assert!(!combined(&rotate).contains(rotated_value));
    let resolved = cli(&state, &["secrets", "resolve", "${secret:API_KEY}"]);
    assert_eq!(stdout(&resolved).trim(), rotated_value);

    let missing_rotate = cli(&state, &["secrets", "rotate", "ABSENT", "--generate"]);
    assert!(!missing_rotate.status.success());
    assert!(combined(&missing_rotate).contains("missing"));

    let generated = cli(&state, &["vault", "set", "GENERATED", "--generate"]);
    assert!(generated.status.success(), "{}", stderr(&generated));
    let generated_value = stdout(&cli(&state, &["vault", "get", "GENERATED"]));
    assert_eq!(generated_value.trim().len(), 64);
    assert!(
        generated_value
            .trim()
            .chars()
            .all(|ch| ch.is_ascii_hexdigit())
    );

    let remove = cli(&state, &["secrets", "remove", "API_KEY"]);
    assert!(remove.status.success(), "{}", stderr(&remove));
    let missing = cli(&state, &["secrets", "resolve", "${vault:API_KEY}"]);
    assert!(!missing.status.success());
    let text = combined(&missing);
    assert!(text.contains("missing"), "{text}");
    assert!(!text.contains(rotated_value));

    let env_missing = run(
        &state,
        &["secrets", "resolve", "${env:HERMES_TEST_MISSING_VAR}"],
        None,
        &[("HERMES_TEST_MISSING_VAR", "")],
    );
    assert!(!env_missing.status.success());
    assert!(combined(&env_missing).contains("could not be resolved"));
}

#[test]
fn vault_lock_unlock_blocks_secret_resolution_and_reads() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "model:\n  provider: openrouter\n  default: safe-model\n  api_key: ${vault:API_KEY}\n",
    );
    let secret = "lock-secret-value-1234567890";
    let set = cli(&state, &["vault", "set", "API_KEY", "--value", secret]);
    assert!(set.status.success(), "{}", stderr(&set));

    let lock = cli(&state, &["vault", "lock"]);
    assert!(lock.status.success(), "{}", stderr(&lock));
    assert!(profile.join("vault/vault.lock").is_file());

    let status = cli(&state, &["vault", "status", "--json"]);
    let parsed: serde_json::Value = serde_json::from_str(&stdout(&status)).unwrap();
    assert_eq!(parsed["locked"], true);
    assert_eq!(parsed["item_count"], serde_json::Value::Null);

    for arguments in [
        &["vault", "get", "API_KEY"][..],
        &["secrets", "resolve", "${vault:API_KEY}"][..],
        &["config", "get", "model.api_key", "--raw"][..],
    ] {
        let blocked = cli(&state, arguments);
        assert!(!blocked.status.success(), "{arguments:?}");
        let text = combined(&blocked);
        assert!(text.contains("locked"), "{arguments:?}: {text}");
        assert!(!text.contains(secret), "{arguments:?}: {text}");
    }

    let unlock = cli(&state, &["vault", "unlock"]);
    assert!(unlock.status.success(), "{}", stderr(&unlock));
    assert!(!profile.join("vault/vault.lock").exists());
    let got = cli(&state, &["vault", "get", "API_KEY"]);
    assert_eq!(stdout(&got).trim(), secret);
}

#[test]
fn tampered_vault_fails_closed_without_leaking_key_or_secret() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state, "model:\n  default: safe-model\n");
    let secret = "tamper-secret-value-1234567890";
    let set = cli(&state, &["secrets", "set", "API_KEY", "--value", secret]);
    assert!(set.status.success(), "{}", stderr(&set));

    let vault_path = profile.join("vault/vault.json.enc");
    let text = std::fs::read_to_string(&vault_path).unwrap();
    let mut envelope: serde_json::Value = serde_json::from_str(&text).unwrap();
    let ciphertext = envelope["ciphertext"].as_str().unwrap();
    let mut bytes = hex::decode(ciphertext).unwrap();
    bytes[0] ^= 0xff;
    envelope["ciphertext"] = serde_json::Value::String(hex::encode(bytes));
    std::fs::write(&vault_path, serde_json::to_vec(&envelope).unwrap()).unwrap();
    let key_hex = hex::encode(std::fs::read(profile.join("vault/vault.key")).unwrap());

    let got = cli(&state, &["vault", "get", "API_KEY"]);
    assert!(!got.status.success());
    let output = combined(&got);
    assert!(output.contains("could not be decrypted"), "{output}");
    assert!(!output.contains(secret), "{output}");
    assert!(!output.contains(&key_hex), "{output}");

    let status = cli(&state, &["vault", "status", "--json"]);
    assert!(status.status.success());
    let parsed: serde_json::Value = serde_json::from_str(&stdout(&status)).unwrap();
    assert_eq!(parsed["healthy"], false);
    assert!(
        parsed["error"]
            .as_str()
            .unwrap()
            .contains("could not be decrypted")
    );
    assert!(!combined(&status).contains(secret));

    let locked = cli(&state, &["vault", "lock"]);
    assert!(locked.status.success(), "{}", stderr(&locked));
    let unlock = cli(&state, &["vault", "unlock"]);
    assert!(!unlock.status.success());
    assert!(
        profile.join("vault/vault.lock").is_file(),
        "failed unlock keeps lock"
    );
    assert!(!combined(&unlock).contains(secret));
}

#[test]
fn config_doctor_dump_resolve_vault_refs_and_never_dump_secret_values() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let secret = "vault-model-secret-abcdefghij";
    let profile = seed(
        &state,
        "model:\n  provider: openrouter\n  default: safe-model\n  api_key: ${vault:API_KEY}\nmcp_servers:\n  demo:\n    command: npx\n    env:\n      TOKEN: ${vault:API_KEY}\n",
    );
    std::fs::write(
        profile.join(".env"),
        "OPENROUTER_API_KEY=sk-or-v1-abcdefghijklmnop\n",
    )
    .unwrap();
    let set = cli(&state, &["vault", "set", "API_KEY", "--value", secret]);
    assert!(set.status.success(), "{}", stderr(&set));

    let masked = cli(&state, &["config", "get", "model.api_key"]);
    assert!(masked.status.success(), "{}", stderr(&masked));
    assert_eq!(stdout(&masked).trim(), "vaul...ghij");
    assert!(!stdout(&masked).contains(secret));
    let raw = cli(&state, &["config", "get", "model.api_key", "--raw"]);
    assert_eq!(stdout(&raw).trim(), secret);

    let show = cli(&state, &["config", "show"]);
    assert!(show.status.success(), "{}", stderr(&show));
    assert!(stdout(&show).contains("initialized (1 item(s))"));
    assert!(!stdout(&show).contains(secret));

    let dump = cli(&state, &["dump"]);
    assert!(dump.status.success(), "{}", stderr(&dump));
    assert!(!combined(&dump).contains(secret));
    let dump_keys = cli(&state, &["dump", "--show-keys"]);
    assert!(dump_keys.status.success(), "{}", stderr(&dump_keys));
    assert!(!combined(&dump_keys).contains(secret));

    let doctor = cli(&state, &["doctor"]);
    let doctor_text = combined(&doctor);
    assert!(doctor_text.contains("◆ Secrets & Vault"), "{doctor_text}");
    assert!(
        doctor_text.contains("profile vault readable"),
        "{doctor_text}"
    );
    assert!(
        doctor_text.contains("No unresolved vault secret references"),
        "{doctor_text}"
    );
    assert!(!doctor_text.contains(secret), "{doctor_text}");

    // Missing reference fails closed on reader commands and diagnostics, without leaking values.
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  provider: openrouter\n  default: safe-model\n  api_key: ${vault:MISSING_KEY}\n",
    )
    .unwrap();
    let missing = cli(&state, &["config", "get", "model.api_key"]);
    assert!(!missing.status.success());
    let text = combined(&missing);
    assert!(text.contains("missing"), "{text}");
    assert!(!text.contains(secret));
    let show_missing = cli(&state, &["config", "show"]);
    assert!(!show_missing.status.success());
    assert!(!combined(&show_missing).contains(secret));
    let dump_missing = cli(&state, &["dump"]);
    assert!(!dump_missing.status.success());
    assert!(!combined(&dump_missing).contains(secret));
    let check = cli(&state, &["config", "check"]);
    assert!(check.status.success(), "{}", stderr(&check));
    let check_text = stdout(&check);
    assert!(check_text.contains("cannot be resolved"), "{check_text}");
    assert!(check_text.contains("MISSING_KEY"), "{check_text}");
    let doctor_missing = cli(&state, &["doctor"]);
    assert!(!doctor_missing.status.success());
    let doctor_text = combined(&doctor_missing);
    assert!(
        doctor_text.contains("unresolved vault secret reference"),
        "{doctor_text}"
    );
    assert!(!doctor_text.contains(secret), "{doctor_text}");
}

#[test]
fn config_check_and_doctor_report_locked_vault_and_bad_key_permissions() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "model:\n  provider: openrouter\n  default: safe-model\n  api_key: ${vault:API_KEY}\n",
    );
    std::fs::write(
        profile.join(".env"),
        "OPENROUTER_API_KEY=sk-or-v1-abcdefghijklmnop\n",
    )
    .unwrap();
    let secret = "perm-lock-secret-value-123456";
    let set = cli(&state, &["vault", "set", "API_KEY", "--value", secret]);
    assert!(set.status.success(), "{}", stderr(&set));
    let lock = cli(&state, &["vault", "lock"]);
    assert!(lock.status.success());
    let check = cli(&state, &["config", "check"]);
    assert!(check.status.success());
    let text = stdout(&check);
    assert!(text.contains("profile vault is locked"), "{text}");
    assert!(text.contains("locked"), "{text}");
    assert!(!text.contains(secret));
    let doctor = cli(&state, &["doctor"]);
    assert!(!doctor.status.success());
    let doctor_text = combined(&doctor);
    assert!(doctor_text.contains("locked"), "{doctor_text}");
    assert!(!doctor_text.contains(secret));
    let unlock = cli(&state, &["vault", "unlock"]);
    assert!(unlock.status.success());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            profile.join("vault/vault.key"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let check = cli(&state, &["config", "check"]);
        let text = stdout(&check);
        assert!(text.contains("expected 0600"), "{text}");
        // Reading the key repairs it as a precaution; loosen it again so doctor --fix exercises
        // its repair path end to end.
        std::fs::set_permissions(
            profile.join("vault/vault.key"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let fixed = cli(&state, &["doctor", "--fix"]);
        let fixed_text = combined(&fixed);
        assert!(
            fixed_text.contains("Repaired vault.key permissions"),
            "{fixed_text}"
        );
        assert_eq!(
            std::fs::metadata(profile.join("vault/vault.key"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[test]
fn migrate_xai_preserves_vault_references_without_writing_secret_values() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "model:\n  provider: openrouter\n  default: grok-4-0709\n  api_key: ${vault:API_KEY}\n",
    );
    let secret = "migrate-secret-value-abcdefgh";
    let set = cli(&state, &["vault", "set", "API_KEY", "--value", secret]);
    assert!(set.status.success(), "{}", stderr(&set));
    let output = cli(&state, &["migrate", "xai", "--apply", "--no-backup"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(text.contains("grok-4.3"), "{text}");
    assert!(text.contains("${vault:API_KEY}"), "{text}");
    assert!(!text.contains(secret), "{text}");
}
