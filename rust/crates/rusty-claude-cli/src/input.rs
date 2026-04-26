use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::io::{self, IsTerminal, Write};

use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::{CmdKind, Highlighter};
use rustyline::hint::Hinter;
use rustyline::history::DefaultHistory;
use rustyline::validate::Validator;
use rustyline::{
    Cmd, CompletionType, Config, Context, EditMode, Editor, Helper, KeyCode, KeyEvent, Modifiers,
};

const MAX_POPUP_LINES: usize = 10;
const POPUP_WIDTH: usize = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOutcome {
    Submit(String),
    Cancel,
    Exit,
}

struct SlashCommandHelper {
    completions: Vec<String>,
    current_line: RefCell<String>,
    last_popup_count: RefCell<usize>,
}

impl SlashCommandHelper {
    fn new(completions: Vec<String>) -> Self {
        Self {
            completions: normalize_completions(completions),
            current_line: RefCell::new(String::new()),
            last_popup_count: RefCell::new(0),
        }
    }

    fn reset_current_line(&self) {
        self.current_line.borrow_mut().clear();
    }

    fn current_line(&self) -> String {
        self.current_line.borrow().clone()
    }

    fn set_current_line(&self, line: &str) {
        let mut current = self.current_line.borrow_mut();
        current.clear();
        current.push_str(line);
    }

    fn set_completions(&mut self, completions: Vec<String>) {
        self.completions = normalize_completions(completions);
    }

    fn matching(&self, prefix: &str) -> Vec<&String> {
        let lowered = prefix.to_lowercase();
        let mut matches: Vec<&String> = self
            .completions
            .iter()
            .filter(|c| c.to_lowercase().starts_with(&lowered))
            .collect();
        matches.sort_by_key(|c| c.len());
        matches
    }

    /// Render the slash command popup directly to stdout using ANSI escapes.
    /// This is called inside `highlight()` on every keystroke.
    fn render_popup_now(&self, line: &str) {
        let mut stdout = io::stdout();
        let mut last_count = self.last_popup_count.borrow_mut();

        // Clear previous popup lines (move up + clear each line)
        if *last_count > 0 {
            for _ in 0..*last_count {
                let _ = write!(stdout, "\x1b[F\x1b[2K");
            }
            *last_count = 0;
        }

        if !line.starts_with('/') || line.is_empty() {
            let _ = stdout.flush();
            return;
        }

        let prefix = line;
        let matches = if prefix == "/" {
            // Show all commands when just "/"
            let all: Vec<&String> = self.completions.iter().collect();
            all
        } else {
            self.matching(prefix)
        };

        if matches.is_empty() {
            let _ = stdout.flush();
            return;
        }

        let total = matches.len();
        let shown: Vec<&String> = matches.into_iter().take(MAX_POPUP_LINES).collect();
        let line_count = shown.len() + if total > MAX_POPUP_LINES { 1 } else { 0 } + 1; // +1 for header

        // Build popup content
        let header = format!(
            "\x1b[2m  Slash commands ({} total, type to filter)\x1b[0m",
            total
        );

        // Print header + commands: each line moves cursor down.
        // We print them now and will move cursor back up.
        let _ = write!(stdout, "\r\x1b[2K{header}\n");
        for cmd in &shown {
            let display = if cmd.len() > POPUP_WIDTH { &cmd[..POPUP_WIDTH - 1] } else { cmd };
            // Highlight the matching prefix in bright, rest dim
            if cmd.len() > prefix.len() && cmd.starts_with(prefix) {
                let matched = &cmd[..prefix.len()];
                let rest = &cmd[prefix.len()..];
                let _ = write!(stdout, "\r\x1b[2K  \x1b[1;36m{matched}\x1b[0;2m{rest}\x1b[0m\n");
            } else {
                let _ = write!(stdout, "\r\x1b[2K  \x1b[2m{display}\x1b[0m\n");
            }
        }

        if total > MAX_POPUP_LINES {
            let _ = write!(
                stdout,
                "\r\x1b[2K  \x1b[2m... and {} more\x1b[0m\n",
                total - MAX_POPUP_LINES
            );
        }

        // Move cursor back up so rustyline's prompt renders below
        let _ = write!(stdout, "\x1b[{line_count}A");
        let _ = stdout.flush();

        *last_count = line_count;
    }
}

impl Completer for SlashCommandHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Self::Candidate>)> {
        let Some(prefix) = slash_command_prefix(line, pos) else {
            return Ok((0, Vec::new()));
        };

        let matches: Vec<Pair> = self
            .completions
            .iter()
            .filter(|c| c.starts_with(prefix))
            .map(|c| Pair {
                display: c.clone(),
                replacement: c.clone(),
            })
            .collect();

        Ok((0, matches))
    }
}

impl Hinter for SlashCommandHelper {
    type Hint = String;

    fn hint(&self, line: &str, _pos: usize, _ctx: &Context<'_>) -> Option<String> {
        if !line.starts_with('/') || line.len() < 2 {
            return None;
        }
        self.completions
            .iter()
            .find(|c| c.starts_with(line))
            .map(|c| c[line.len()..].to_string())
    }
}

impl Highlighter for SlashCommandHelper {
    fn highlight<'l>(&self, line: &'l str, _pos: usize) -> Cow<'l, str> {
        self.set_current_line(line);

        // Render popup on EVERY keystroke when line starts with /
        self.render_popup_now(line);

        // Style the input line: bright green for slash commands
        if line.starts_with('/') {
            let styled = format!("\x1b[1;32m{line}\x1b[0m");
            return Cow::Owned(styled);
        }

        Cow::Borrowed(line)
    }

    fn highlight_char(&self, line: &str, _pos: usize, _kind: CmdKind) -> bool {
        self.set_current_line(line);
        false
    }
}

impl Validator for SlashCommandHelper {}
impl Helper for SlashCommandHelper {}

// ─── Permission Dialog ───────────────────────────────────────────────

/// Permission prompt result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionChoice {
    Allow,
    AllowAlways,
    Deny,
}

/// Show a terminal dialog asking the user to confirm a tool execution.
/// Uses ANSI box-drawing to create a visual popup above the input area.
pub fn show_permission_dialog(
    tool_name: &str,
    tool_input: &str,
    reason: Option<&str>,
) -> io::Result<PermissionChoice> {
    let mut stdout = io::stdout();

    // Truncate long input for display
    let display_input = if tool_input.len() > 60 {
        format!("{}...", &tool_input[..57])
    } else {
        tool_input.to_string()
    };

    let width = 56;
    let pad = "─".repeat(32);
    let top = format!("╭── Permission Required {pad}╮");
    let mid1 = format!("│ {:<54} │", format!("{tool_name} wants to run:"));
    let mid2 = format!("│   \x1b[1m{:<52}\x1b[0m │", display_input);
    let mid3 = if let Some(r) = reason {
        let truncated = if r.len() > 52 { format!("{}...", &r[..49]) } else { r.to_string() };
        format!("│ \x1b[2m  {:<52}\x1b[0m │", truncated)
    } else {
        String::new()
    };
    let sep = "│------------------------------------------------------│";
    let btn = "│  [A]llow  [D]eny  [W]orkspace allow  [Enter=Allow]   │";
    let bot = "╰──────────────────────────────────────────────────────╯";

    // Print dialog
    let _ = writeln!(stdout, "\r\x1b[2K{top}");
    let _ = writeln!(stdout, "\r\x1b[2K{mid1}");
    let _ = writeln!(stdout, "\r\x1b[2K{mid2}");
    if !mid3.is_empty() {
        let _ = writeln!(stdout, "\r\x1b[2K{mid3}");
    }
    let _ = writeln!(stdout, "\r\x1b[2K{sep}");
    let _ = writeln!(stdout, "\r\x1b[2K{btn}");
    let _ = writeln!(stdout, "\r\x1b[2K{bot}");
    let _ = stdout.flush();

    // Read single key
    let choice = read_permission_key()?;

    // Clear dialog (move up and clear lines)
    let dialog_lines = 6 + if !mid3.is_empty() { 1 } else { 0 };
    for _ in 0..dialog_lines {
        let _ = write!(stdout, "\x1b[F\x1b[2K");
    }
    let _ = stdout.flush();

    Ok(choice)
}

fn read_permission_key() -> io::Result<PermissionChoice> {
    use std::io::Read;

    // Switch terminal to raw mode to read single characters
    // Read bytes until we get a valid choice
    let mut stdin = io::stdin();
    let mut buf = [0u8; 4];

    loop {
        let n = stdin.read(&mut buf)?;
        if n == 0 { return Ok(PermissionChoice::Deny); }

        match buf[0] {
            b'a' | b'A' | b'\r' | b'\n' => return Ok(PermissionChoice::Allow),
            b'd' | b'D' => return Ok(PermissionChoice::Deny),
            b'w' | b'W' => return Ok(PermissionChoice::AllowAlways),
            _ => {} // Ignore other keys
        }
    }
}

// ─── Tool Spinner ────────────────────────────────────────────────────

/// Spinner frames for tool execution animation.
const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Print a tool execution status line with spinner.
/// Call this before executing a tool to show "animating" state.
pub fn print_tool_started(tool_name: &str, input: &str) {
    let display_input = if input.len() > 50 {
        format!("{}...", &input[..47])
    } else {
        input.to_string()
    };
    let mut stdout = io::stdout();
    let _ = write!(
        stdout,
        "\r\x1b[2K\x1b[2m  {} Running: {}({})\x1b[0m\n",
        SPINNER_FRAMES[0], tool_name, display_input
    );
    let _ = stdout.flush();
}

/// Clear the tool execution status line.
pub fn print_tool_finished() {
    let mut stdout = io::stdout();
    let _ = write!(stdout, "\x1b[F\x1b[2K");
    let _ = stdout.flush();
}

// ─── Line Editor ─────────────────────────────────────────────────────

pub struct LineEditor {
    prompt: String,
    editor: Editor<SlashCommandHelper, DefaultHistory>,
}

impl LineEditor {
    #[must_use]
    pub fn new(prompt: impl Into<String>, completions: Vec<String>) -> Self {
        let config = Config::builder()
            .completion_type(CompletionType::List)
            .edit_mode(EditMode::Emacs)
            .build();
        let mut editor = Editor::<SlashCommandHelper, DefaultHistory>::with_config(config)
            .expect("rustyline editor should initialize");
        editor.set_helper(Some(SlashCommandHelper::new(completions)));
        editor.bind_sequence(KeyEvent(KeyCode::Char('J'), Modifiers::CTRL), Cmd::Newline);
        editor.bind_sequence(KeyEvent(KeyCode::Enter, Modifiers::SHIFT), Cmd::Newline);

        Self {
            prompt: prompt.into(),
            editor,
        }
    }

    pub fn push_history(&mut self, entry: impl Into<String>) {
        let entry = entry.into();
        if entry.trim().is_empty() {
            return;
        }
        let _ = self.editor.add_history_entry(entry);
    }

    pub fn set_completions(&mut self, completions: Vec<String>) {
        if let Some(helper) = self.editor.helper_mut() {
            helper.set_completions(completions);
        }
    }

    pub fn read_line(&mut self) -> io::Result<ReadOutcome> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return self.read_line_fallback();
        }

        if let Some(helper) = self.editor.helper_mut() {
            helper.reset_current_line();
        }

        match self.editor.readline(&self.prompt) {
            Ok(line) => Ok(ReadOutcome::Submit(line)),
            Err(ReadlineError::Interrupted) => {
                let has_input = !self.current_line().is_empty();
                self.finish_interrupted_read()?;
                if has_input {
                    Ok(ReadOutcome::Cancel)
                } else {
                    Ok(ReadOutcome::Exit)
                }
            }
            Err(ReadlineError::Eof) => {
                self.finish_interrupted_read()?;
                Ok(ReadOutcome::Exit)
            }
            Err(error) => Err(io::Error::other(error)),
        }
    }

    fn current_line(&self) -> String {
        self.editor
            .helper()
            .map_or_else(String::new, SlashCommandHelper::current_line)
    }

    fn finish_interrupted_read(&mut self) -> io::Result<()> {
        if let Some(helper) = self.editor.helper_mut() {
            helper.reset_current_line();
        }
        let mut stdout = io::stdout();
        writeln!(stdout)
    }

    fn read_line_fallback(&self) -> io::Result<ReadOutcome> {
        let mut stdout = io::stdout();
        write!(stdout, "{}", self.prompt)?;
        stdout.flush()?;

        let mut buffer = String::new();
        let bytes_read = io::stdin().read_line(&mut buffer)?;
        if bytes_read == 0 {
            return Ok(ReadOutcome::Exit);
        }

        while matches!(buffer.chars().last(), Some('\n' | '\r')) {
            buffer.pop();
        }
        Ok(ReadOutcome::Submit(buffer))
    }
}

// ─── Helpers ─────────────────────────────────────────────────────────

fn slash_command_prefix(line: &str, pos: usize) -> Option<&str> {
    if pos != line.len() {
        return None;
    }
    let prefix = &line[..pos];
    if !prefix.starts_with('/') {
        return None;
    }
    Some(prefix)
}

fn normalize_completions(completions: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    completions
        .into_iter()
        .filter(|c| c.starts_with('/'))
        .filter(|c| seen.insert(c.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{slash_command_prefix, LineEditor, SlashCommandHelper};
    use rustyline::completion::Completer;
    use rustyline::highlight::Highlighter;
    use rustyline::history::{DefaultHistory, History};
    use rustyline::Context;

    #[test]
    fn extracts_terminal_slash_command_prefixes_with_arguments() {
        assert_eq!(slash_command_prefix("/he", 3), Some("/he"));
        assert_eq!(slash_command_prefix("/help me", 8), Some("/help me"));
        assert_eq!(
            slash_command_prefix("/session switch ses", 19),
            Some("/session switch ses")
        );
        assert_eq!(slash_command_prefix("hello", 5), None);
        assert_eq!(slash_command_prefix("/help", 2), None);
    }

    #[test]
    fn completes_matching_slash_commands() {
        let helper = SlashCommandHelper::new(vec![
            "/help".to_string(),
            "/hello".to_string(),
            "/status".to_string(),
        ]);
        let history = DefaultHistory::new();
        let ctx = Context::new(&history);
        let (start, matches) = helper
            .complete("/he", 3, &ctx)
            .expect("completion should work");

        assert_eq!(start, 0);
        assert_eq!(
            matches
                .into_iter()
                .map(|candidate| candidate.replacement)
                .collect::<Vec<_>>(),
            vec!["/help".to_string(), "/hello".to_string()]
        );
    }

    #[test]
    fn ignores_non_slash_command_completion_requests() {
        let helper = SlashCommandHelper::new(vec!["/help".to_string()]);
        let history = DefaultHistory::new();
        let ctx = Context::new(&history);
        let (_, matches) = helper
            .complete("hello", 5, &ctx)
            .expect("completion should work");

        assert!(matches.is_empty());
    }

    #[test]
    fn push_history_ignores_blank_entries() {
        let mut editor = LineEditor::new("> ", vec!["/help".to_string()]);
        editor.push_history("   ");
        editor.push_history("/help");
        assert_eq!(editor.editor.history().len(), 1);
    }
}
