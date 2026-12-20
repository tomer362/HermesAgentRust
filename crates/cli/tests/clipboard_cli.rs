#![forbid(unsafe_code)]
#![cfg(all(unix, not(target_os = "macos")))]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

fn cli(state: &Path, arguments: &[&str], path: &Path, wayland: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .args(arguments)
        .env("PATH", path);
    match wayland {
        Some(display) => {
            command.env("WAYLAND_DISPLAY", display);
        }
        None => {
            command.env_remove("WAYLAND_DISPLAY");
        }
    }
    command.output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

const PNG: &str = "printf '\\211PNG\\r\\n\\032\\n\\000\\000\\000\\rIHDR'\n";

fn wayland_tool(dir: &Path, has_image: bool) {
    script(
        dir,
        "wl-paste",
        &format!(
            "if [ \"$1\" = \"--list-types\" ]; then\n  echo text/plain\n{}  exit 0\nfi\nif [ \"$1\" = \"--type\" ] && [ \"$2\" = \"image/png\" ]; then\n{}  exit 0\nfi\nexit 1",
            if has_image { "  echo image/png\n" } else { "" },
            if has_image { PNG } else { "  exit 1\n" }
        ),
    );
}

fn xclip_tool(dir: &Path, has_image: bool) {
    script(
        dir,
        "xclip",
        &format!(
            "case \"$*\" in\n  *TARGETS*)\n    {}\n    exit 0\n    ;;\n  *image/png*)\n    {}\n    exit 0\n    ;;\nesac\nexit 1",
            if has_image {
                "echo image/png"
            } else {
                "echo text/plain"
            },
            if has_image { PNG } else { "exit 1\n" }
        ),
    );
}

#[test]
fn wayland_and_x11_images_are_written_atomically() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let tools = temporary.path().join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    wayland_tool(&tools, true);

    let out = temporary.path().join("shots/wayland.png");
    let output = cli(
        &state,
        &[
            "clipboard",
            "image",
            "--out",
            out.to_str().unwrap(),
            "--json",
        ],
        &tools,
        Some("wayland-0"),
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let reply: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["mime"], "image/png");
    assert_eq!(reply["path"], out.display().to_string());
    let bytes = std::fs::read(&out).unwrap();
    assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "{bytes:?}");
    assert_eq!(reply["bytes"], bytes.len());

    let x11_tools = temporary.path().join("x11");
    std::fs::create_dir_all(&x11_tools).unwrap();
    xclip_tool(&x11_tools, true);
    let out = temporary.path().join("x11.png");
    let output = cli(
        &state,
        &["clipboard", "image", "--out", out.to_str().unwrap()],
        &x11_tools,
        None,
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output).trim(), out.display().to_string());
    assert!(std::fs::read(&out).unwrap().starts_with(b"\x89PNG"));
}

#[test]
fn no_image_no_tool_and_write_failures_use_upstream_exit_codes() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let tools = temporary.path().join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    wayland_tool(&tools, false);
    xclip_tool(&tools, false);

    let out = temporary.path().join("empty.png");
    let no_image = cli(
        &state,
        &[
            "clipboard",
            "image",
            "--out",
            out.to_str().unwrap(),
            "--json",
        ],
        &tools,
        Some("wayland-0"),
    );
    assert_eq!(no_image.status.code(), Some(1));
    let reply: serde_json::Value = serde_json::from_str(stdout(&no_image).trim()).unwrap();
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["reason"], "no_image");
    assert!(!out.exists());

    let empty = temporary.path().join("empty-path");
    std::fs::create_dir_all(&empty).unwrap();
    let no_tool = cli(
        &state,
        &[
            "clipboard",
            "image",
            "--out",
            out.to_str().unwrap(),
            "--json",
        ],
        &empty,
        None,
    );
    assert_eq!(no_tool.status.code(), Some(3));
    let reply: serde_json::Value = serde_json::from_str(stdout(&no_tool).trim()).unwrap();
    assert_eq!(reply["reason"], "no_tool");
    assert_eq!(reply["tools"], serde_json::json!(["xclip"]));

    wayland_tool(&tools, true);
    let directory_out = temporary.path().join("a-directory");
    std::fs::create_dir_all(&directory_out).unwrap();
    let failed = cli(
        &state,
        &[
            "clipboard",
            "image",
            "--out",
            directory_out.to_str().unwrap(),
            "--json",
        ],
        &tools,
        Some("wayland-0"),
    );
    assert_eq!(failed.status.code(), Some(4));
    let reply: serde_json::Value = serde_json::from_str(stdout(&failed).trim()).unwrap();
    assert_eq!(reply["reason"], "write_failed");
    assert!(reply["message"].as_str().unwrap().contains("cannot write"));
}
