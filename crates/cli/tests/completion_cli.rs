use std::process::{Command, Output};

use tempfile::TempDir;

fn completion(
    state: Option<&std::path::Path>,
    profile: Option<&str>,
    home: Option<&std::path::Path>,
    shell: &str,
) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    if let Some(state) = state {
        command.arg("--state-dir").arg(state);
    }
    if let Some(profile) = profile {
        command.arg("--profile").arg(profile);
    }
    if let Some(home) = home {
        command.env("HOME", home);
    }
    command.args(["completion", shell]).output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn seed_named_profile(state: &std::path::Path, name: &str) -> std::path::PathBuf {
    let profile = state.join("profiles").join(name);
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "model:\n  default: m\n").unwrap();
    profile
}

#[test]
fn scripts_complete_profiles_under_the_selected_state_dir() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state dir");

    let bash = stdout(&completion(Some(&state), None, None, "bash"));
    let expected = format!("local profiles_dir='{}'", state.join("profiles").display());
    assert!(bash.contains(&expected), "{bash}");
    assert!(bash.contains("_hermes_profiles"), "{bash}");
    assert!(
        bash.contains("complete -F _hermes_completion hermes"),
        "{bash}"
    );

    let zsh = stdout(&completion(Some(&state), None, None, "zsh"));
    assert!(
        zsh.contains(&format!("[[ -d '{}' ]]", state.join("profiles").display())),
        "{zsh}"
    );
    assert!(zsh.contains("_hermes_profiles"), "{zsh}");

    let fish = stdout(&completion(Some(&state), None, None, "fish"));
    assert!(
        fish.contains(&format!(
            "if test -d '{}'",
            state.join("profiles").display()
        )),
        "{fish}"
    );
    assert!(fish.contains("function __hermes_profiles"), "{fish}");
}

#[test]
fn without_a_state_dir_the_home_default_is_used() {
    let temporary = TempDir::new().unwrap();
    let home = temporary.path().join("home");
    let bash = stdout(&completion(None, None, Some(&home), "bash"));
    let expected = format!(
        "local profiles_dir='{}'",
        home.join(".hermes").join("profiles").display()
    );
    assert!(bash.contains(&expected), "{bash}");
}

#[test]
fn selected_profile_directory_resolves_back_to_the_state_root() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let profile = seed_named_profile(&state, "coder");
    let expected = format!("local profiles_dir='{}'", state.join("profiles").display());

    let launched = stdout(&completion(Some(&profile), None, None, "bash"));
    assert!(launched.contains(&expected), "{launched}");

    let selected = stdout(&completion(Some(&state), Some("coder"), None, "bash"));
    assert!(selected.contains(&expected), "{selected}");
}

#[test]
fn state_dir_indirection_through_hermes_rust_home_is_honored() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("env state");
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HERMES_RUST_HOME", &state)
        .args(["completion", "bash"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = stdout(&output);
    let expected = format!("local profiles_dir='{}'", state.join("profiles").display());
    assert!(text.contains(&expected), "{text}");
}
