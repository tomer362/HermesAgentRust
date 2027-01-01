//! Interactive terminal secret prompt for `skill_view` readiness
//! (`hermes_cli/callbacks.py::_secret_capture_callback` slice).
//!
//! Wraps the shared [`secret_capture_with_prompt`] seam with a line-oriented prompt over stdio so
//! an interactive CLI session can capture missing `required_environment_variables` into the
//! profile `.env`. Headless/non-TTY surfaces do not attach this callback and stay fail-closed;
//! the prompt logic itself is injectable for deterministic tests.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;

use hermes_tools::skills_readiness::{
    SecretCapture, SecretCaptureRequest, secret_capture_with_prompt,
};

/// Whether stdin is an interactive terminal (TTY). Only TTY CLI sessions attach the prompt hook.
pub fn is_interactive_stdin() -> bool {
    io::stdin().is_terminal()
}

/// Show the entry's prompt/help and read one non-empty trimmed line. `None` on EOF/empty skip.
fn prompt_secret_line<R: BufRead, W: Write>(
    request: &SecretCaptureRequest,
    input: &mut R,
    output: &mut W,
) -> Option<String> {
    if let Some(help) = request
        .help
        .as_deref()
        .filter(|help| !help.trim().is_empty())
    {
        let _ = writeln!(output, "{help}");
    }
    let _ = write!(output, "{}: ", request.prompt);
    let _ = output.flush();
    let mut line = String::new();
    if input.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let value = line.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// Prompt for one secret value on the terminal (same line-oriented prompt as skill setup).
pub fn prompt_secret_value(prompt: &str, help: Option<&str>) -> Option<String> {
    let request = SecretCaptureRequest {
        skill_name: String::new(),
        name: String::new(),
        prompt: prompt.to_owned(),
        help: help.map(str::to_owned),
        required_for: None,
    };
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut output = io::stdout();
    prompt_secret_line(&request, &mut input, &mut output)
}

/// Terminal-backed secret capture persisted into `profile/.env`.
pub fn terminal_secret_capture(profile: &Path) -> SecretCapture {
    secret_capture_with_prompt(profile, |request| {
        let stdin = io::stdin();
        let mut input = stdin.lock();
        let mut output = io::stdout();
        prompt_secret_line(request, &mut input, &mut output)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> SecretCaptureRequest {
        SecretCaptureRequest {
            skill_name: "demo".to_owned(),
            name: "DEMO_API_KEY".to_owned(),
            prompt: "Enter DEMO_API_KEY".to_owned(),
            help: Some("Get one at https://example.test".to_owned()),
            required_for: None,
        }
    }

    #[test]
    fn prompt_secret_line_prints_help_and_skips_blank_or_eof() {
        let mut output = Vec::new();
        let value = prompt_secret_line(
            &request(),
            &mut b"  secret-value  \n".as_slice(),
            &mut output,
        );
        assert_eq!(value.as_deref(), Some("secret-value"));
        let rendered = String::from_utf8(output).unwrap();
        assert!(
            rendered.contains("Get one at https://example.test"),
            "{rendered}"
        );
        assert!(rendered.contains("Enter DEMO_API_KEY: "), "{rendered}");

        let mut output = Vec::new();
        assert_eq!(
            prompt_secret_line(&request(), &mut b"\n".as_slice(), &mut output),
            None
        );

        let mut output = Vec::new();
        assert_eq!(
            prompt_secret_line(&request(), &mut b"".as_slice(), &mut output),
            None
        );
    }
}
