//! Injectable line-oriented prompts for the interactive CLI commands.
//!
//! Upstream's `hermes model` / `hermes moa configure` / `hermes fallback add` flows read from
//! `input()` and print to stdout with numbered-list fallbacks when curses is unavailable
//! (`hermes_cli/main_provider_setup.py:_prompt_provider_choice`, `auth_model_picker.py`,
//! `moa_cmd.py:_prompt_choice`). This module keeps the scripted-stdin (piped or test) behaviour
//! deterministic by owning an injectable reader/writer pair instead of touching global stdio.

use std::fmt;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};

/// One line-oriented console, backed by real stdio in the binary and by in-memory buffers in
/// unit tests. Output is flushed at every prompt so scripted input never races a buffered write.
pub struct Console<'a> {
    input: Box<dyn BufRead + 'a>,
    output: Box<dyn Write + 'a>,
    pushback: Option<String>,
    tty: bool,
}

impl Console<'static> {
    /// The process's standard input/output.
    pub fn stdio() -> Self {
        Self {
            input: Box::new(BufReader::new(io::stdin())),
            output: Box::new(io::stdout()),
            pushback: None,
            tty: io::stdin().is_terminal(),
        }
    }
}

impl<'a> Console<'a> {
    /// Build a console from an arbitrary reader/writer (tests use `Cursor` + `Vec<u8>`).
    #[cfg(test)]
    pub fn from_parts(input: Box<dyn BufRead + 'a>, output: Box<dyn Write + 'a>) -> Self {
        Self {
            input,
            output,
            pushback: None,
            tty: false,
        }
    }

    /// Whether the backing input is an interactive terminal.
    pub(crate) fn is_tty(&self) -> bool {
        self.tty
    }

    /// Borrow the underlying reader/writer pair (used to delegate a prompt flow without
    /// copying scripted input or captured output).
    pub(crate) fn split(&mut self) -> (&mut dyn BufRead, &mut dyn Write) {
        (&mut *self.input, &mut *self.output)
    }

    /// Return one already-read answer to the next read (used when a menu treats an input as
    /// "keep" and the same scripted line should answer the following menu).
    pub fn push_back(&mut self, answer: String) {
        self.pushback = Some(answer);
    }

    /// Print one line.
    pub fn line(&mut self, text: impl AsRef<str>) {
        let _ = writeln!(self.output, "{}", text.as_ref());
    }

    /// Print a blank line.
    pub fn blank(&mut self) {
        self.line("");
    }

    /// Print formatted output on one line.
    pub fn print(&mut self, args: fmt::Arguments<'_>) {
        let _ = write!(self.output, "{args}");
    }

    /// Print a prompt (without a newline) and flush it.
    pub fn prompt(&mut self, text: &str) {
        let _ = write!(self.output, "{text}");
        let _ = self.output.flush();
    }

    /// Read one line, stripping the trailing newline and terminal bracketed-paste markers.
    /// Returns `None` on EOF or a read error.
    pub fn read_line(&mut self) -> Option<String> {
        if let Some(answer) = self.pushback.take() {
            return Some(answer);
        }
        let mut line = String::new();
        match self.input.read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(sanitize_pasted(&line).trim().to_owned()),
        }
    }

    /// Print `prompt`, read one trimmed line. `None` means EOF/cancel.
    pub fn ask(&mut self, prompt: &str) -> Option<String> {
        self.prompt(prompt);
        self.read_line()
    }

    /// Masked secret prompt fallback: scripted input is already unmasked, so this is an alias of
    /// [`Self::ask`] that keeps the prompt text (the secret never echoes in output).
    pub fn ask_secret(&mut self, prompt: &str) -> Option<String> {
        self.ask(prompt)
    }

    /// A `[y/N]` / `[Y/n]` question. Empty answer or EOF picks *default*.
    pub fn confirm(&mut self, prompt: &str, default: bool) -> bool {
        match self.ask(prompt) {
            None => default,
            Some(answer) => match answer.to_lowercase().as_str() {
                "" => default,
                "y" | "yes" => true,
                "n" | "no" => false,
                _ => default,
            },
        }
    }

    /// Upstream `_prompt_provider_choice` numbered fallback: prints the title and rows with the
    /// default marker, then reads `Choice [1-N] (default M): `. Blank chooses *default*; invalid
    /// answers re-prompt (`Please enter a number` / `Please enter 1-N`); EOF returns `None`.
    pub fn choose(&mut self, title: &str, rows: &[String], default: usize) -> Option<usize> {
        if rows.is_empty() {
            return None;
        }
        let default = default.min(rows.len() - 1);
        self.line(title);
        for (index, row) in rows.iter().enumerate() {
            let marker = if index == default { "\u{2192}" } else { " " };
            self.line(format!("  {marker} {}. {row}", index + 1));
        }
        self.blank();
        loop {
            let prompt = format!("Choice [1-{}] (default {}): ", rows.len(), default + 1);
            let answer = self.ask(&prompt)?;
            if answer.is_empty() {
                return Some(default);
            }
            match answer.parse::<usize>() {
                Ok(number) if (1..=rows.len()).contains(&number) => return Some(number - 1),
                Ok(_) => self.line(format!("Please enter 1-{}", rows.len())),
                Err(_) => self.line("Please enter a number"),
            }
        }
    }
}

impl Write for Console<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.output.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

/// Upstream `_sanitize_pasted_input`: strip terminal bracketed-paste control markers.
pub fn sanitize_pasted(value: &str) -> String {
    value.replace("\u{1b}[200~", "").replace("\u{1b}[201~", "")
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn ask_trims_strips_paste_markers_and_reports_eof() {
        let input = "\u{1b}[200~  hello  \u{1b}[201~\r\nsecond\n";
        let mut output = Vec::new();
        {
            let mut console = Console::from_parts(
                Box::new(Cursor::new(input.as_bytes())),
                Box::new(&mut output),
            );
            assert_eq!(console.ask("Q: ").as_deref(), Some("hello"));
            assert_eq!(console.ask("").as_deref(), Some("second"));
            assert_eq!(console.ask(""), None);
        }
        assert_eq!(String::from_utf8(output).unwrap(), "Q: ");
    }

    #[test]
    fn choose_defaults_on_blank_reprompts_invalid_and_handles_eof() {
        let input = "9\nnope\n2\n";
        let mut output = Vec::new();
        {
            let mut console = Console::from_parts(
                Box::new(Cursor::new(input.as_bytes())),
                Box::new(&mut output),
            );
            let rows = vec!["a".to_owned(), "b".to_owned()];
            assert_eq!(console.choose("Pick:", &rows, 0), Some(1));
        }
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("\u{2192} 1. a"), "{text}");
        assert!(text.contains("Please enter 1-2"), "{text}");
        assert!(text.contains("Please enter a number"), "{text}");

        let mut output = Vec::new();
        {
            let mut console = Console::from_parts(
                Box::new(Cursor::new(b"\n".as_slice())),
                Box::new(&mut output),
            );
            let rows = vec!["a".to_owned(), "b".to_owned()];
            assert_eq!(console.choose("Pick:", &rows, 1), Some(1));
            assert_eq!(console.choose("Pick:", &rows, 1), None);
        }
    }

    #[test]
    fn push_back_answers_the_next_prompt_before_input() {
        let mut output = Vec::new();
        {
            let mut console = Console::from_parts(
                Box::new(Cursor::new(b"second\n".as_slice())),
                Box::new(&mut output),
            );
            console.push_back("first".to_owned());
            assert_eq!(console.ask("a: ").as_deref(), Some("first"));
            assert_eq!(console.ask("b: ").as_deref(), Some("second"));
        }
    }

    #[test]
    fn confirm_uses_default_for_blank_eof_and_unknown() {
        let input = "\ny\nn\nnope\n";
        let mut output = Vec::new();
        let mut console = Console::from_parts(
            Box::new(Cursor::new(input.as_bytes())),
            Box::new(&mut output),
        );
        assert!(!console.confirm("Clear?", false));
        assert!(console.confirm("Clear?", false));
        assert!(!console.confirm("Clear?", true));
        assert!(console.confirm("Clear?", true));
        assert!(console.confirm("Clear?", true));
    }
}
