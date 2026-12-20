use std::process::{Command, Output};

use tempfile::TempDir;

fn show(state_dir: &std::path::Path, profile: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state_dir)
        .arg("profile")
        .arg("show")
        .arg(profile)
        .output()
        .unwrap()
}

#[test]
fn show_reports_supported_profile_fields_without_reading_secrets() {
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path().join("hermes-home");
    std::fs::create_dir_all(state_dir.join("profiles").join("coder")).unwrap();
    let profile = state_dir.join("profiles").join("coder");
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: safe-model\n  api_key: CONFIG_SECRET_SENTINEL\n",
    )
    .unwrap();
    std::fs::write(profile.join(".env"), "API_KEY=ENV_SECRET_SENTINEL\n").unwrap();
    std::fs::write(profile.join("SOUL.md"), "SOUL_CONTENT_SENTINEL\n").unwrap();

    std::fs::write(
        state_dir.join("config.yaml"),
        "model: default-model\napi_key: DEFAULT_CONFIG_SECRET_SENTINEL\n",
    )
    .unwrap();
    let default_output = show(&state_dir, "default");
    assert!(default_output.status.success());
    let default_stdout = String::from_utf8(default_output.stdout).unwrap();
    assert!(default_stdout.contains("Profile: default"));
    assert!(default_stdout.contains(&format!("Path:    {}", state_dir.display())));
    assert!(default_stdout.contains("Model:   default-model"));
    assert!(default_stdout.contains(".env:    not configured"));
    assert!(default_stdout.contains("SOUL.md: not configured"));
    assert!(!default_stdout.contains("DEFAULT_CONFIG_SECRET_SENTINEL"));

    let output = show(&state_dir, "coder");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Profile: coder"));
    assert!(stdout.contains(&format!(
        "Path:    {}",
        profile.canonicalize().unwrap().display()
    )));
    assert!(stdout.contains("Model:   safe-model"));
    assert!(stdout.contains(".env:    exists"));
    assert!(stdout.contains("SOUL.md: exists"));
    for secret in [
        "CONFIG_SECRET_SENTINEL",
        "ENV_SECRET_SENTINEL",
        "SOUL_CONTENT_SENTINEL",
    ] {
        assert!(
            !stdout.contains(secret),
            "unexpected secret in output: {secret}"
        );
    }
    assert!(stdout.contains("Gateway: stopped") && stdout.contains("Skills:  0"));
    for unsupported in ["Distribution:", "Alias:"] {
        assert!(!stdout.contains(unsupported));
    }

    let normalized_profile = state_dir.join("profiles").join("k");
    std::fs::create_dir_all(&normalized_profile).unwrap();
    std::fs::write(normalized_profile.join("config.yaml"), "{}").unwrap();
    let normalized_output = show(&state_dir, "K");
    assert!(normalized_output.status.success());
    let normalized_stdout = String::from_utf8(normalized_output.stdout).unwrap();
    assert!(normalized_stdout.contains("Profile: k"));
    assert!(normalized_stdout.contains(&format!(
        "Path:    {}",
        normalized_profile.canonicalize().unwrap().display()
    )));
}

#[cfg(unix)]
#[test]
fn show_uses_the_profile_resolver_and_rejects_a_linked_profile_directory() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new().unwrap();
    let state_dir = temp.path().join("hermes-home");
    let outside = temp.path().join("outside");
    std::fs::create_dir_all(state_dir.join("profiles")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("config.yaml"), "model: outside-model\n").unwrap();
    symlink(&outside, state_dir.join("profiles").join("linked")).unwrap();

    let output = show(&state_dir, "linked");
    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains("outside-model"));
    assert!(!stderr.contains("outside-model"));
}

#[cfg(unix)]
#[test]
fn show_does_not_follow_profile_status_file_symlinks() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new().unwrap();
    let state_dir = temp.path().join("hermes-home");
    let profile = state_dir.join("profiles").join("coder");
    let secret = temp.path().join("secret");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "model: safe-model\n").unwrap();
    std::fs::write(&secret, "STATUS_SECRET_SENTINEL\n").unwrap();
    symlink(&secret, profile.join(".env")).unwrap();
    symlink(&secret, profile.join("SOUL.md")).unwrap();

    let output = show(&state_dir, "coder");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains(".env:    not configured"));
    assert!(stdout.contains("SOUL.md: not configured"));
    assert!(!stdout.contains("STATUS_SECRET_SENTINEL"));
}
