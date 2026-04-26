//! Ratatui-based TUI for the interactive REPL.
//!
//! Layout:
//! ```text
//! ┌─ Messages ────────────────────────────────────┐
//! │  [assistant] streaming text...                 │
//! │  [tool] ⠋ Running: Bash(cargo build)           │
//! ├─ Popup (optional) ────────────────────────────┤
//! ├─ Input ───────────────────────────────────────┤
//! │ > user typing here█                           │
//! ├─ Status ──────────────────────────────────────┤
//! │ sonnet | read-only | 1.2k tokens               │
//! └───────────────────────────────────────────────┘
//! ```

use std::collections::VecDeque;
use std::io;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation, Wrap};
use ratatui::{DefaultTerminal, Frame};

use crate::render::ColorTheme;

/// Convert crossterm colors (used by ColorTheme/render.rs) to ratatui colors.
fn to_ratatui(c: crossterm::style::Color) -> Color {
    use crossterm::style::Color as C;
    match c {
        C::Reset => Color::Reset,
        C::Black => Color::Black,
        C::DarkGrey => Color::Gray,
        C::Red => Color::Red,
        C::DarkRed => Color::Red,
        C::Green => Color::Green,
        C::DarkGreen => Color::Green,
        C::Yellow => Color::Yellow,
        C::DarkYellow => Color::Yellow,
        C::Blue => Color::Blue,
        C::DarkBlue => Color::Blue,
        C::Magenta => Color::Magenta,
        C::DarkMagenta => Color::Magenta,
        C::Cyan => Color::Cyan,
        C::DarkCyan => Color::Cyan,
        C::White => Color::White,
        C::Grey => Color::Gray,
        _ => Color::Gray,
    }
}

const MAX_MESSAGES: usize = 500;
const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const POPUP_MAX_LINES: usize = 12;

/// Message types displayed in the output area.
#[derive(Debug, Clone)]
pub enum TuiMessage {
    Assistant(String),
    ToolStart { tool: String, detail: String },
    ToolEnd { tool: String, success: bool, summary: String },
    System(String),
    User(String),
    Error(String),
    Thinking,
    Done,
}

/// Popup dialog type.
pub enum Popup {
    None,
    SlashCommands {
        prefix: String,
        matches: Vec<(String, String)>, // (name, description)
    },
    Permission {
        tool_name: String,
        tool_input: String,
        reason: Option<String>,
    },
}

/// User action returned from the TUI loop.
pub enum TuiAction {
    Submit(String),
    PermissionAllow,
    PermissionDeny,
    PermissionAllowAlways,
    Exit,
}

/// TUI application state.
pub struct TuiApp {
    pub messages: VecDeque<TuiMessage>,
    pub input: String,
    pub cursor: usize,
    pub popup: Popup,
    pub status_model: String,
    pub status_mode: String,
    pub status_tokens: String,
    pub thinking: bool,
    pub completions: Vec<String>,
    pub color_theme: ColorTheme,
    scroll_offset: usize,
    spinner_idx: usize,
    last_spin: Instant,
    needs_redraw: bool,
}

impl TuiApp {
    pub fn new(completions: Vec<String>, theme: ColorTheme) -> Self {
        Self {
            messages: VecDeque::with_capacity(MAX_MESSAGES),
            input: String::new(),
            cursor: 0,
            popup: Popup::None,
            status_model: String::from("sonnet"),
            status_mode: String::from("workspace-write"),
            status_tokens: String::from("0"),
            thinking: false,
            completions,
            color_theme: theme,
            scroll_offset: 0,
            spinner_idx: 0,
            last_spin: Instant::now(),
            needs_redraw: true,
        }
    }

    fn push_message(&mut self, msg: TuiMessage) {
        if self.messages.len() >= MAX_MESSAGES {
            self.messages.pop_front();
        }
        self.messages.push_back(msg);
        self.needs_redraw = true;
    }

    fn update_slash_popup(&mut self) {
        if !self.input.starts_with('/') {
            self.popup = Popup::None;
            return;
        }

        let prefix = self.input.to_lowercase();
        let matches: Vec<(String, String)> = self
            .completions
            .iter()
            .filter(|c| c.to_lowercase().starts_with(&prefix))
            .take(POPUP_MAX_LINES)
            .map(|c| {
                // Extract description if present (format: "/name - description")
                if let Some((name, desc)) = c.split_once(" - ") {
                    (name.to_string(), desc.to_string())
                } else {
                    (c.clone(), String::new())
                }
            })
            .collect();

        self.popup = if matches.is_empty() && prefix == "/" {
            // Show all when just "/"
            let all: Vec<(String, String)> = self
                .completions
                .iter()
                .take(POPUP_MAX_LINES)
                .map(|c| (c.clone(), String::new()))
                .collect();
            Popup::SlashCommands {
                prefix,
                matches: all,
            }
        } else if !matches.is_empty() {
            Popup::SlashCommands { prefix, matches }
        } else {
            Popup::None
        };
    }
}

// ─── Permission Dialog (used by TUI and non-TUI paths) ────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionChoice {
    Allow,
    AllowAlways,
    Deny,
}

/// Show a terminal dialog asking the user to confirm a tool execution.
/// Used by the CliPermissionPrompter — works independently from the TUI.
pub fn show_permission_dialog(
    tool_name: &str,
    tool_input: &str,
    reason: Option<&str>,
) -> io::Result<PermissionChoice> {
    use std::io::Write;
    let mut stdout = io::stdout();

    let display_input = if tool_input.len() > 50 {
        format!("{}...", &tool_input[..47])
    } else {
        tool_input.to_string()
    };

    let _ = writeln!(stdout, "\r\x1b[2K╭── Permission Required ───────────────────────╮");
    let _ = writeln!(stdout, "\r\x1b[2K│ {tool_name} wants to run:");
    let _ = writeln!(stdout, "\r\x1b[2K│   \x1b[1m{display_input}\x1b[0m");
    if let Some(r) = reason {
        let truncated = if r.len() > 48 { format!("{}...", &r[..45]) } else { r.to_string() };
        let _ = writeln!(stdout, "\r\x1b[2K│ \x1b[2m  {truncated}\x1b[0m");
    }
    let _ = writeln!(stdout, "\r\x1b[2K│──────────────────────────────────────────────│");
    let _ = writeln!(stdout, "\r\x1b[2K│  [A]llow  [D]eny  [W]orkspace allow  [Enter]  │");
    let _ = writeln!(stdout, "\r\x1b[2K╰──────────────────────────────────────────────╯");
    let _ = stdout.flush();

    let choice = read_single_key()?;

    // Clear dialog
    let lines = 5 + if reason.is_some() { 1 } else { 0 };
    for _ in 0..lines {
        let _ = write!(stdout, "\x1b[F\x1b[2K");
    }
    let _ = stdout.flush();

    Ok(choice)
}

fn read_single_key() -> io::Result<PermissionChoice> {
    use std::io::Read;
    let mut buf = [0u8; 4];
    loop {
        let n = std::io::stdin().read(&mut buf)?;
        if n == 0 { return Ok(PermissionChoice::Deny); }
        match buf[0] {
            b'a' | b'A' | b'\r' | b'\n' => return Ok(PermissionChoice::Allow),
            b'd' | b'D' => return Ok(PermissionChoice::Deny),
            b'w' | b'W' => return Ok(PermissionChoice::AllowAlways),
            _ => {}
        }
    }
}

// ─── TUI Event Loop ──────────────────────────────────────────────────

/// Run the TUI event loop. Returns when the user exits or submits input.
pub fn run_tui(
    app: &mut TuiApp,
    action_tx: mpsc::Sender<TuiAction>,
    message_rx: mpsc::Receiver<TuiMessage>,
) -> io::Result<()> {
    let mut terminal = ratatui::init();
    let result = tui_loop(&mut terminal, app, action_tx, message_rx);
    ratatui::restore();
    result
}

fn tui_loop(
    terminal: &mut DefaultTerminal,
    app: &mut TuiApp,
    action_tx: mpsc::Sender<TuiAction>,
    message_rx: mpsc::Receiver<TuiMessage>,
) -> io::Result<()> {
    let tick_rate = Duration::from_millis(50);

    loop {
        // Process incoming messages
        while let Ok(msg) = message_rx.try_recv() {
            match &msg {
                TuiMessage::Thinking => {
                    // Thinking is a state toggle, not a message line
                    app.thinking = true;
                }
                TuiMessage::Done => {
                    app.thinking = false;
                    app.push_message(msg);
                }
                _ => {
                    app.thinking = false;
                    app.push_message(msg);
                }
            }
        }

        // Advance spinner frame while thinking
        if app.thinking && app.last_spin.elapsed() >= Duration::from_millis(80) {
            app.spinner_idx = (app.spinner_idx + 1) % SPINNER_FRAMES.len();
            app.last_spin = Instant::now();
            app.needs_redraw = true;
        }

        // Render
        terminal.draw(|f| render(f, app))?;

        // Handle input with timeout
        if event::poll(tick_rate)? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    match app.popup {
                        Popup::Permission { .. } => {
                            match key.code {
                                KeyCode::Char('a') | KeyCode::Char('A') | KeyCode::Enter => {
                                    let _ = action_tx.send(TuiAction::PermissionAllow);
                                    app.popup = Popup::None;
                                }
                                KeyCode::Char('d') | KeyCode::Char('D') | KeyCode::Esc => {
                                    let _ = action_tx.send(TuiAction::PermissionDeny);
                                    app.popup = Popup::None;
                                }
                                KeyCode::Char('w') | KeyCode::Char('W') => {
                                    let _ = action_tx.send(TuiAction::PermissionAllowAlways);
                                    app.popup = Popup::None;
                                }
                                _ => {}
                            }
                        }
                        _ => {
                            match key.code {
                                KeyCode::Enter => {
                                    let input = std::mem::take(&mut app.input);
                                    app.cursor = 0;
                                    app.popup = Popup::None;
                                    app.push_message(TuiMessage::User(input.clone()));
                                    let _ = action_tx.send(TuiAction::Submit(input));
                                }
                                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                    if app.input.is_empty() {
                                        let _ = action_tx.send(TuiAction::Exit);
                                        return Ok(());
                                    }
                                    app.input.clear();
                                    app.cursor = 0;
                                    app.popup = Popup::None;
                                }
                                KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                    let _ = action_tx.send(TuiAction::Exit);
                                    return Ok(());
                                }
                                KeyCode::Char(ch) => {
                                    app.input.insert(app.cursor, ch);
                                    app.cursor += 1;
                                    app.update_slash_popup();
                                }
                                KeyCode::Backspace => {
                                    if app.cursor > 0 {
                                        app.input.remove(app.cursor - 1);
                                        app.cursor -= 1;
                                        app.update_slash_popup();
                                    }
                                }
                                KeyCode::Delete => {
                                    if app.cursor < app.input.len() {
                                        app.input.remove(app.cursor);
                                        app.update_slash_popup();
                                    }
                                }
                                KeyCode::Left => {
                                    app.cursor = app.cursor.saturating_sub(1);
                                }
                                KeyCode::Right => {
                                    app.cursor = (app.cursor + 1).min(app.input.len());
                                }
                                KeyCode::Home => app.cursor = 0,
                                KeyCode::End => app.cursor = app.input.len(),
                                KeyCode::Tab => {
                                    // Auto-complete: find first match
                                    if let Popup::SlashCommands { ref matches, .. } = app.popup {
                                        if let Some((name, _)) = matches.first() {
                                            app.input = name.clone();
                                            app.cursor = app.input.len();
                                            app.update_slash_popup();
                                        }
                                    }
                                }
                                KeyCode::Up => {
                                    app.scroll_offset = app.scroll_offset.saturating_add(1);
                                }
                                KeyCode::Down => {
                                    app.scroll_offset = app.scroll_offset.saturating_sub(1);
                                }
                                KeyCode::PageUp => {
                                    app.scroll_offset = app.scroll_offset.saturating_add(10);
                                }
                                KeyCode::PageDown => {
                                    app.scroll_offset = app.scroll_offset.saturating_sub(10);
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Event::Resize(_, _) => {
                    app.needs_redraw = true;
                }
                _ => {}
            }
        }
    }
}

fn render(f: &mut Frame, app: &TuiApp) {
    let theme = &app.color_theme;
    let area = f.area();

    // Calculate popup height
    let popup_height = match &app.popup {
        Popup::SlashCommands { matches, .. } => {
            (matches.len() + 1).min(POPUP_MAX_LINES) as u16 + 2
        }
        Popup::Permission { .. } => 8,
        Popup::None => 0,
    };

    let has_popup = popup_height > 0;
    let status_height: u16 = 1;

    // Main layout: messages | [popup] input | status
    let main_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(3),                    // messages
            Constraint::Length(popup_height),       // popup (0 if none)
            Constraint::Length(3),                  // input
            Constraint::Length(status_height),      // status
        ])
        .split(area);

    let messages_area = main_chunks[0];
    let popup_area = if has_popup { main_chunks[1] } else { Rect::default() };
    let input_area = main_chunks[2];
    let status_area = main_chunks[3];

    // ── Messages ──
    render_messages(f, messages_area, app, theme);

    // ── Popup ──
    if has_popup {
        render_popup(f, popup_area, app, theme);
    }

    // ── Input ──
    render_input(f, input_area, app, theme);

    // ── Status ──
    render_status(f, status_area, app, theme);
}

fn render_messages(f: &mut Frame, area: Rect, app: &TuiApp, theme: &ColorTheme) {
    let block = Block::default()
        .borders(Borders::NONE);

    let mut lines: Vec<Line> = Vec::new();
    let skip = app.scroll_offset;
    let _show = app.messages.len().saturating_sub(skip);

    // Live spinner line — shown at the top when thinking
    if app.thinking {
        let spinner = SPINNER_FRAMES[app.spinner_idx % SPINNER_FRAMES.len()];
        lines.push(Line::from(Span::styled(
            format!("  {spinner} 🦀 Thinking..."),
            Style::default().fg(to_ratatui(theme.spinner_active)),
        )));
    }

    for msg in app.messages.iter().rev().skip(skip).take(area.height as usize).rev() {
        match msg {
            TuiMessage::Assistant(text) => {
                for line in text.lines() {
                    lines.push(Line::from(Span::styled(line, Style::default().fg(to_ratatui(theme.emphasis)))));
                }
            }
            TuiMessage::User(text) => {
                lines.push(Line::from(vec![
                    Span::styled("> ", Style::default().fg(Color::Gray)),
                    Span::styled(text.clone(), Style::default().fg(Color::White).add_modifier(Modifier::BOLD)),
                ]));
            }
            TuiMessage::ToolStart { tool, detail } => {
                let spinner = SPINNER_FRAMES[app.spinner_idx % SPINNER_FRAMES.len()];
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("  {spinner} "),
                        Style::default().fg(to_ratatui(theme.spinner_active)),
                    ),
                    Span::styled(
                        format!("Running: {tool}({detail})"),
                        Style::default().fg(Color::Gray).italic(),
                    ),
                ]));
            }
            TuiMessage::ToolEnd { tool: _, success, summary } => {
                let icon = if *success { "✔" } else { "✗" };
                let color = if *success { to_ratatui(theme.spinner_done) } else { to_ratatui(theme.spinner_failed) };
                lines.push(Line::from(vec![
                    Span::styled(format!("  {icon} "), Style::default().fg(color)),
                    Span::styled(summary.clone(), Style::default().fg(Color::Gray)),
                ]));
            }
            TuiMessage::System(text) => {
                lines.push(Line::from(Span::styled(text.clone(), Style::default().fg(Color::Gray))));
            }
            TuiMessage::Error(text) => {
                lines.push(Line::from(Span::styled(text.clone(), Style::default().fg(Color::Red))));
            }
            TuiMessage::Thinking => {} // No-op: handled as live state above
            TuiMessage::Done => {
                lines.push(Line::from(Span::styled(
                    "  ✔ ✨ Done",
                    Style::default().fg(to_ratatui(theme.spinner_done)),
                )));
            }
        }
    }

    let paragraph = Paragraph::new(Text::from(lines))
        .block(block)
        .wrap(Wrap { trim: false })
        .scroll((0, 0));

    f.render_widget(paragraph, area);

    // Scrollbar
    if app.messages.len() > area.height as usize {
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None);
        f.render_stateful_widget(
            scrollbar,
            area,
            &mut ratatui::widgets::ScrollbarState::new(app.messages.len())
                .position(app.messages.len().saturating_sub(app.scroll_offset + area.height as usize)),
        );
    }
}

fn render_popup(f: &mut Frame, area: Rect, app: &TuiApp, theme: &ColorTheme) {
    match &app.popup {
        Popup::SlashCommands { prefix: _, matches } => {
            let mut lines: Vec<Line> = Vec::new();
            lines.push(Line::from(Span::styled(
                format!(" Slash Commands ({} total, type to filter, Tab to complete)", app.completions.len()),
                Style::default().fg(Color::Gray).italic(),
            )));

            for (name, desc) in matches {
                lines.push(Line::from(vec![
                    Span::styled(name.clone(), Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
                    Span::styled(if desc.is_empty() { String::new() } else { format!(" — {desc}") }, Style::default().fg(Color::Gray)),
                ]));
            }

            let block = Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(Color::Cyan));
            let paragraph = Paragraph::new(Text::from(lines)).block(block);
            f.render_widget(Clear, area); // Clear background
            f.render_widget(paragraph, area);
        }
        Popup::Permission { tool_name, tool_input, reason } => {
            let mut lines: Vec<Line> = Vec::new();
            lines.push(Line::from(Span::styled(
                format!(" ╭── Permission Required ──"),
                Style::default().fg(Color::Yellow),
            )));
            lines.push(Line::from(Span::styled(
                format!(" │ {tool_name} wants to run:"),
                Style::default().fg(Color::White),
            )));
            lines.push(Line::from(Span::styled(
                format!(" │   {tool_input}"),
                Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
            )));
            if let Some(r) = reason {
                lines.push(Line::from(Span::styled(
                    format!(" │   {r}"),
                    Style::default().fg(Color::Gray).italic(),
                )));
            }
            lines.push(Line::from(Span::styled(
                " │──────────────────────────────────────",
                Style::default().fg(Color::Gray),
            )));
            lines.push(Line::from(Span::styled(
                " │  [A]llow  [D]eny  [W]orkspace allow",
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            )));

            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow));
            let paragraph = Paragraph::new(Text::from(lines)).block(block);
            f.render_widget(Clear, area);
            f.render_widget(paragraph, area);
        }
        Popup::None => {}
    }
}

fn render_input(f: &mut Frame, area: Rect, app: &TuiApp, theme: &ColorTheme) {
    let cursor_pos = app.cursor.min(app.input.len());
    let before = &app.input[..cursor_pos];
    let at = if cursor_pos < app.input.len() {
        app.input.chars().nth(cursor_pos).unwrap_or(' ')
    } else {
        ' '
    };
    let after = if cursor_pos < app.input.len() {
        &app.input[cursor_pos + 1..]
    } else {
        ""
    };

    let input_line = Line::from(vec![
        Span::styled("> ", Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)),
        Span::styled(before.to_string(), Style::default().fg(Color::White)),
        Span::styled(
            at.to_string(),
            Style::default().fg(Color::Black).bg(Color::White),
        ),
        Span::styled(after.to_string(), Style::default().fg(Color::White)),
    ]);

    let block = Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(Color::Gray));

    // Show inline completion hint
    let hint = if app.input.starts_with('/') {
        app.completions
            .iter()
            .find(|c| c.to_lowercase().starts_with(&app.input.to_lowercase()) && c.len() > app.input.len())
            .map(|c| c[app.input.len()..].to_string())
    } else {
        None
    };

    let mut lines = vec![input_line];
    if let Some(h) = hint {
        lines.push(Line::from(Span::styled(
            format!("  \x1b[2m{h}\x1b[0m"),
            Style::default().fg(Color::Gray),
        )));
    }

    let paragraph = Paragraph::new(Text::from(lines))
        .block(block)
        .wrap(Wrap { trim: true });

    f.render_widget(paragraph, area);
}

fn render_status(f: &mut Frame, area: Rect, app: &TuiApp, _theme: &ColorTheme) {
    let spinner = if app.thinking {
        SPINNER_FRAMES[app.spinner_idx]
    } else {
        " "
    };

    let status = Line::from(vec![
        Span::styled(
            format!(" {spinner} "),
            Style::default().fg(Color::Cyan),
        ),
        Span::styled(
            format!("{} | {} | {} tokens", app.status_model, app.status_mode, app.status_tokens),
            Style::default().fg(Color::Gray),
        ),
    ]);

    let block = Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(Color::Gray));

    let paragraph = Paragraph::new(Text::from(status)).block(block);
    f.render_widget(paragraph, area);
}
