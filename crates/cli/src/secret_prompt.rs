//! Masked secret prompts and interactive wizard input (`hermes_cli/secret_prompt.py` +
//! `hermes_cli/_secrets_common.py` prompt helpers).
//!
//! The masked collector is a pure function over injectable read/write closures: backspace
//! erases one mask character, Enter finishes, Ctrl-C interrupts, EOF cancels, escape-prefixed
//! terminal key sequences are folded to a single ignored ESC (POSIX arrow/Home/Delete/function
//! keys never type `[A` into the secret). [`TerminalPrompt`] is the default line/raw-terminal
//! surface (raw mode via `rustix::termios` on Unix; a line fallback elsewhere); tests and
//! embedding surfaces inject their own [`SecretPrompt`] with scripted answers and no TTY.

use std::collections::VecDeque;
use std::io::{IsTerminal, Write};
use std::sync::Mutex;

#[cfg_attr(not(unix), allow(dead_code))]
const BACKSPACE_CHARS: [char; 2] = ['\u{0008}', '\u{007f}'];
#[cfg_attr(not(unix), allow(dead_code))]
const ENTER_CHARS: [char; 2] = ['\r', '\n'];

#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptError {
    Interrupted,
    Eof,
    NotInteractive,
}

impl std::fmt::Display for PromptError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Interrupted => formatter.write_str("prompt interrupted"),
            Self::Eof => formatter.write_str("input closed before a value was entered"),
            Self::NotInteractive => formatter.write_str("no interactive terminal is available"),
        }
    }
}

impl std::error::Error for PromptError {}

/// Read one masked secret line through injectable character/output closures. Returns the secret
/// without echoing it (only `mask` characters are written per typed character).
#[cfg_attr(not(unix), allow(dead_code))]
pub fn collect_masked_input(
    mut read_char: impl FnMut() -> Option<char>,
    mut write: impl FnMut(&str),
    prompt: &str,
    mask: &str,
) -> Result<String, PromptError> {
    let mut value = String::new();
    write(prompt);
    loop {
        let Some(ch) = read_char() else {
            write("\r\n");
            return Err(PromptError::Eof);
        };
        if ENTER_CHARS.contains(&ch) {
            write("\r\n");
            return Ok(value);
        }
        if ch == '\u{0003}' {
            write("\r\n");
            return Err(PromptError::Interrupted);
        }
        if ch == '\u{0004}' || ch == '\u{001a}' {
            write("\r\n");
            return Err(PromptError::Eof);
        }
        if BACKSPACE_CHARS.contains(&ch) {
            if !value.is_empty() {
                value.pop();
                write("\u{0008} \u{0008}");
            }
            continue;
        }
        if ch == '\u{001b}' {
            // Terminal navigation/delete/function keys arrive as ESC sequences; they must not
            // become secret text.
            continue;
        }
        value.push(ch);
        if !mask.is_empty() {
            write(mask);
        }
    }
}

/// Collapse POSIX terminal key sequences (read one char at a time) into a single ESC.
#[cfg_attr(not(unix), allow(dead_code))]
pub struct PosixKeyReader {
    pending: VecDeque<char>,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl PosixKeyReader {
    pub fn new() -> Self {
        Self {
            pending: VecDeque::new(),
        }
    }

    fn take(&mut self, read: &mut impl FnMut() -> Option<char>) -> Option<char> {
        self.pending.pop_front().or_else(read)
    }

    fn end_on_non_sequence(&mut self, ch: Option<char>) -> bool {
        match ch {
            Some(ch) if (' '..='~').contains(&ch) => false,
            Some(ch) => {
                self.pending.push_back(ch);
                true
            }
            None => true,
        }
    }

    /// Next key: printable/control characters pass through; CSI (`ESC [ ... final`), SS3
    /// (`ESC O x`) and console function-key sequences fold to `'\u{1b}'`; a lone ESC stays ESC
    /// and the following character remains queued for the next call.
    pub fn next_key(&mut self, mut read: impl FnMut() -> Option<char>) -> Option<char> {
        let ch = self.take(&mut read)?;
        if ch != '\u{001b}' {
            return Some(ch);
        }
        let Some(follow) = self.take(&mut read) else {
            return Some('\u{001b}');
        };
        if follow == '[' {
            let mut tail = self.take(&mut read);
            if tail == Some('[') {
                tail = self.take(&mut read);
            }
            while let Some(current) = tail {
                if !self.end_on_non_sequence(Some(current)) && !('@'..='~').contains(&current) {
                    tail = self.take(&mut read);
                } else {
                    break;
                }
            }
        } else if follow == 'O' {
            let next = self.take(&mut read);
            let _ = self.end_on_non_sequence(next);
        } else {
            self.pending.push_back(follow);
        }
        Some('\u{001b}')
    }
}

impl Default for PosixKeyReader {
    fn default() -> Self {
        Self::new()
    }
}

/// Injectable prompt surface for interactive secret CLI flows and wizard choices.
pub trait SecretPrompt: Send + Sync {
    fn is_tty(&self) -> bool;

    /// Read one secret value with masked feedback.
    fn masked_secret(&self, prompt: &str) -> Result<String, PromptError>;

    /// Read one visible line (trimmed of its trailing newline).
    fn line(&self, prompt: &str) -> Result<String, PromptError>;

    /// Informational output (tables/prompts already write through the surface).
    fn write_line(&self, text: &str) {
        let _ = text;
    }

    /// Loop until the user enters an integer in `1..=count`; blank returns `0` when
    /// `allow_empty`, otherwise repeats with `empty_message`.
    fn select_index(
        &self,
        prompt: &str,
        count: usize,
        allow_empty: bool,
        empty_message: Option<&str>,
    ) -> Result<usize, PromptError> {
        if count == 0 {
            return Err(PromptError::NotInteractive);
        }
        loop {
            let choice = self.line(prompt)?.trim().to_owned();
            if choice.is_empty() {
                if allow_empty {
                    return Ok(0);
                }
                if let Some(message) = empty_message {
                    self.write_line(message);
                }
                continue;
            }
            match choice.parse::<usize>() {
                Ok(index) if (1..=count).contains(&index) => return Ok(index),
                Ok(_) => self.write_line(&format!("  Out of range \u{2014} pick 1-{count}.")),
                Err(_) => self.write_line("  Enter a number."),
            }
        }
    }
}

/// Default terminal prompt: raw masked input on Unix ttys, line input otherwise.
#[derive(Default)]
pub struct TerminalPrompt {
    _lock: Mutex<()>,
}

impl TerminalPrompt {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(not(unix))]
    fn read_line_visible(prompt: &str) -> Result<String, PromptError> {
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(prompt.as_bytes());
        let _ = stdout.flush();
        let mut line = String::new();
        let read = std::io::stdin().read_line(&mut line);
        match read {
            Ok(0) | Err(_) => Err(PromptError::Eof),
            Ok(_) => Ok(line.trim_end_matches(['\r', '\n']).to_owned()),
        }
    }
}

impl SecretPrompt for TerminalPrompt {
    fn is_tty(&self) -> bool {
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
    }

    fn masked_secret(&self, prompt: &str) -> Result<String, PromptError> {
        if !self.is_tty() {
            return Err(PromptError::NotInteractive);
        }
        #[cfg(unix)]
        {
            masked_terminal(prompt)
        }
        #[cfg(not(unix))]
        {
            Self::read_line_visible(prompt)
        }
    }

    fn line(&self, prompt: &str) -> Result<String, PromptError> {
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(prompt.as_bytes());
        let _ = stdout.flush();
        let mut line = String::new();
        let read = std::io::stdin().read_line(&mut line);
        match read {
            Ok(0) | Err(_) => Err(PromptError::Eof),
            Ok(_) => Ok(line.trim_end_matches(['\r', '\n']).to_owned()),
        }
    }
}

#[cfg(unix)]
fn masked_terminal(prompt: &str) -> Result<String, PromptError> {
    use rustix::termios::{OptionalActions, tcgetattr, tcsetattr};
    use std::io::{Read, Write};

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let fd = stdin.as_fd();
    let old = tcgetattr(fd).map_err(|_| PromptError::NotInteractive)?;
    let mut raw = old.clone();
    raw.make_raw();
    tcsetattr(fd, OptionalActions::Drain, &raw).map_err(|_| PromptError::NotInteractive)?;
    let result = {
        let mut reader = stdin.lock();
        let mut pending_bytes: Vec<u8> = Vec::new();
        let mut read_char = move || -> Option<char> {
            loop {
                if let Ok(text) = std::str::from_utf8(&pending_bytes)
                    && let Some(ch) = text.chars().next()
                {
                    let len = ch.len_utf8();
                    pending_bytes.drain(..len);
                    return Some(ch);
                }
                let mut byte = [0u8; 1];
                match reader.read(&mut byte) {
                    Ok(0) | Err(_) => return None,
                    Ok(_) => pending_bytes.push(byte[0]),
                }
                if pending_bytes.len() > 4 {
                    pending_bytes.clear();
                    return None;
                }
            }
        };
        let mut write_output = |text: &str| {
            let mut lock = stdout.lock();
            let _ = lock.write_all(text.as_bytes());
            let _ = lock.flush();
        };
        let mut keys = PosixKeyReader::new();
        collect_masked_input(
            || keys.next_key(&mut read_char),
            &mut write_output,
            prompt,
            "*",
        )
    };
    let _ = tcsetattr(fd, OptionalActions::Drain, &old);
    result
}

#[cfg(unix)]
use std::os::fd::AsFd;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn masked_collector_handles_backspace_enter_interrupt_eof_escape_and_mask_writes() {
        let mut output = String::new();
        let input: Vec<char> = "ab\u{0008}c\r".chars().collect();
        let mut index = 0usize;
        let value = collect_masked_input(
            || {
                let ch = input.get(index).copied();
                index += 1;
                ch
            },
            |text| output.push_str(text),
            "PIN: ",
            "*",
        )
        .unwrap();
        assert_eq!(value, "ac");
        assert!(output.starts_with("PIN: "));
        assert!(output.contains("\u{0008} \u{0008}"));
        assert_eq!(output.matches('*').count(), 3);
        assert!(output.ends_with("\r\n"));

        let mut output = String::new();
        let mut reader = ['a', '\u{0003}'].into_iter();
        assert_eq!(
            collect_masked_input(|| reader.next(), |text| output.push_str(text), "P: ", "*"),
            Err(PromptError::Interrupted)
        );
        let mut output = String::new();
        let mut reader = ['a', '\u{0004}'].into_iter();
        assert_eq!(
            collect_masked_input(|| reader.next(), |text| output.push_str(text), "P: ", "*"),
            Err(PromptError::Eof)
        );
        let mut output = String::new();
        assert_eq!(
            collect_masked_input(|| None, |text| output.push_str(text), "P: ", "*"),
            Err(PromptError::Eof)
        );
        // Empty mask shows no feedback; ESC is dropped without adding a character.
        let mut output = String::new();
        let mut reader = ['\u{001b}', 'x', '\n'].into_iter();
        assert_eq!(
            collect_masked_input(|| reader.next(), |text| output.push_str(text), "", "").unwrap(),
            "x"
        );
        assert!(!output.contains("*"));
        // Backspace on empty input writes nothing.
        let mut output = String::new();
        let mut reader = ['\u{0008}', 'z', '\r'].into_iter();
        assert_eq!(
            collect_masked_input(|| reader.next(), |text| output.push_str(text), "", "*").unwrap(),
            "z"
        );
        assert_eq!(output.matches('*').count(), 1);
    }

    #[test]
    fn posix_key_reader_folds_arrow_home_delete_and_console_function_keys() {
        let read_all = |sequence: &str| -> Vec<char> {
            let chars: Vec<char> = sequence.chars().collect();
            let mut index = 0usize;
            let mut reader = PosixKeyReader::new();
            let mut out = Vec::new();
            loop {
                let mut read = || {
                    let ch = chars.get(index).copied();
                    index += 1;
                    ch
                };
                match reader.next_key(&mut read) {
                    Some(ch) => out.push(ch),
                    None => break,
                }
            }
            out
        };
        // CSI arrow up and delete, Home/End, function key, Linux console F1, SS3 arrow.
        assert_eq!(
            read_all("\u{001b}[A\u{001b}[3~\u{001b}[H\u{001b}[1;5Cx"),
            vec!['\u{001b}', '\u{001b}', '\u{001b}', '\u{001b}', 'x']
        );
        assert_eq!(read_all("\u{001b}OQy"), vec!['\u{001b}', 'y']);
        assert_eq!(read_all("\u{001b}[[Az"), vec!['\u{001b}', 'z']);
        // Lone ESC followed by text keeps the next character as input.
        assert_eq!(read_all("\u{001b}ab"), vec!['\u{001b}', 'a', 'b']);
        // Truncated ESC at EOF returns ESC only.
        assert_eq!(read_all("\u{001b}"), vec!['\u{001b}']);
        // Control chars after intro end the sequence and stay queued.
        assert_eq!(
            read_all("\u{001b}\u{0003}q"),
            vec!['\u{001b}', '\u{0003}', 'q']
        );
    }

    struct ScriptedPrompt {
        tty: bool,
        secrets: Mutex<VecDeque<Result<String, PromptError>>>,
        lines: Mutex<VecDeque<Result<String, PromptError>>>,
        writes: Mutex<Vec<String>>,
    }

    impl ScriptedPrompt {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                tty: true,
                secrets: Mutex::new(VecDeque::new()),
                lines: Mutex::new(VecDeque::new()),
                writes: Mutex::new(Vec::new()),
            })
        }

        fn push_line(&self, value: &str) {
            self.lines.lock().unwrap().push_back(Ok(value.to_owned()));
        }
    }

    impl SecretPrompt for ScriptedPrompt {
        fn is_tty(&self) -> bool {
            self.tty
        }

        fn masked_secret(&self, _prompt: &str) -> Result<String, PromptError> {
            self.secrets
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(PromptError::Eof))
        }

        fn line(&self, _prompt: &str) -> Result<String, PromptError> {
            self.lines
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(PromptError::Eof))
        }

        fn write_line(&self, text: &str) {
            self.writes.lock().unwrap().push(text.to_owned());
        }
    }

    #[test]
    fn select_index_validation_blank_and_range_rules_match_upstream() {
        let prompt = ScriptedPrompt::new();
        prompt.push_line("");
        prompt.push_line("nope");
        prompt.push_line("9");
        prompt.push_line(" 2 ");
        assert_eq!(prompt.select_index("Pick: ", 3, false, None).unwrap(), 2);
        let writes = prompt.writes.lock().unwrap();
        assert!(writes.iter().any(|line| line.contains("Enter a number")));
        assert!(writes.iter().any(|line| line.contains("pick 1-3")));

        let prompt = ScriptedPrompt::new();
        prompt.push_line("  ");
        assert_eq!(prompt.select_index("Pick: ", 3, true, None).unwrap(), 0);
        let prompt = ScriptedPrompt::new();
        let mut lines = prompt.lines.lock().unwrap();
        *lines = VecDeque::from([Err(PromptError::Eof)]);
        drop(lines);
        assert_eq!(
            prompt.select_index("Pick: ", 2, false, None),
            Err(PromptError::Eof)
        );
        assert_eq!(
            prompt.select_index("Pick: ", 0, false, None),
            Err(PromptError::NotInteractive)
        );
    }
}
