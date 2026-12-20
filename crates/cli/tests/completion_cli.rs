use std::process::{Command, Output};

use tempfile::TempDir;

fn completion(
    state: Option<&std::path::Path>,
    home: Option<&std::path::Path>,
    shell: &str,
) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    if let Some(state) = state {
        command.arg("--state-dir").arg(state);
    }
    if let Some(home) = home {
        command.env("HOME", home);
    }
    command.args(["completion", shell]).output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn scripts_complete_profiles_under_the_selected_state_dir() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state dir");

    let bash = stdout(&completion(Some(&state), None, "bash"));
    let expected = format!("local profiles_dir='{}'", state.join("profiles").display());
    assert!(bash.contains(&expected), "{bash}");
    assert!(bash.contains("_hermes_profiles"), "{bash}");
    assert!(
        bash.contains("complete -F _hermes_completion hermes"),
        "{bash}"
    );

    let zsh = stdout(&completion(Some(&state), None, "zsh"));
    assert!(
        zsh.contains(&format!("[[ -d '{}' ]]", state.join("profiles").display())),
        "{zsh}"
    );
    assert!(zsh.contains("_hermes_profiles"), "{zsh}");

    let fish = stdout(&completion(Some(&state), None, "fish"));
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
    let bash = stdout(&completion(None, Some(&home), "bash"));
    let expected = format!(
        "local profiles_dir='{}'",
        home.join(".hermes").join("profiles").display()
    );
    assert!(bash.contains(&expected), "{bash}");
}
