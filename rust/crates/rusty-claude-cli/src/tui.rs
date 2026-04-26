//! Ratatui TUI — single-threaded, call-and-response architecture.
//!
//! `run_tui_turn()` runs the event loop until the user presses Enter,
//! then returns the action to the caller. The caller processes the action
//! (runs the conversation turn), then calls `run_tui_turn()` again.
//! This avoids threading issues while keeping the TUI responsive.

use std::collections::VecDeque;
use std::io;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation, Wrap};
use ratatui::{DefaultTerminal, Frame};

use crate::render::ColorTheme;

const MAX_MESSAGES: usize = 500;
const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const POPUP_MAX_LINES: usize = 12;

#[derive(Debug, Clone)]
pub enum TuiMessage {
    Assistant(String),
    ToolStart { tool: String, detail: String },
    ToolEnd { tool: String, success: bool, summary: String },
    System(String),
    User(String),
    Error(String),
    Done,
}

pub enum Popup {
    None,
    SlashCommands { prefix: String, matches: Vec<(String, String)> },
    Permission { tool_name: String, tool_input: String, reason: Option<String> },
}

#[derive(Debug, Clone)]
pub enum TuiAction {
    Submit(String),
    PermissionAllow,
    PermissionDeny,
    PermissionAllowAlways,
    Exit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionChoice {
    Allow, AllowAlways, Deny,
}

pub fn show_permission_dialog(
    tool_name: &str, tool_input: &str, reason: Option<&str>,
) -> io::Result<PermissionChoice> {
    use std::io::{Read, Write};
    let mut stdout = io::stdout();
    let display = if tool_input.len() > 50 { format!("{}...", &tool_input[..47]) } else { tool_input.to_string() };
    let _ = writeln!(stdout, "\r\x1b[2K╭── Permission Required ───────────────────────╮");
    let _ = writeln!(stdout, "\r\x1b[2K│ {tool_name} wants to run:");
    let _ = writeln!(stdout, "\r\x1b[2K│   \x1b[1m{display}\x1b[0m");
    if let Some(r) = reason {
        let t = if r.len() > 48 { format!("{}...", &r[..45]) } else { r.to_string() };
        let _ = writeln!(stdout, "\r\x1b[2K│ \x1b[2m  {t}\x1b[0m");
    }
    let _ = writeln!(stdout, "\r\x1b[2K│──────────────────────────────────────────────│");
    let _ = writeln!(stdout, "\r\x1b[2K│  [A]llow  [D]eny  [W]orkspace allow  [Enter]  │");
    let _ = writeln!(stdout, "\r\x1b[2K╰──────────────────────────────────────────────╯");
    stdout.flush()?;

    let mut buf = [0u8; 4];
    loop {
        let n = io::stdin().read(&mut buf)?;
        if n == 0 { return Ok(PermissionChoice::Deny); }
        match buf[0] {
            b'a'|b'A'|b'\r'|b'\n' => { let lines = 5 + if reason.is_some() {1} else {0}; for _ in 0..lines { let _ = write!(stdout, "\x1b[F\x1b[2K"); } stdout.flush()?; return Ok(PermissionChoice::Allow); }
            b'd'|b'D' => { let lines = 5 + if reason.is_some() {1} else {0}; for _ in 0..lines { let _ = write!(stdout, "\x1b[F\x1b[2K"); } stdout.flush()?; return Ok(PermissionChoice::Deny); }
            b'w'|b'W' => { let lines = 5 + if reason.is_some() {1} else {0}; for _ in 0..lines { let _ = write!(stdout, "\x1b[F\x1b[2K"); } stdout.flush()?; return Ok(PermissionChoice::AllowAlways); }
            _ => {}
        }
    }
}

pub struct TuiApp {
    pub messages: VecDeque<TuiMessage>,
    pub input: String,
    /// Byte-position cursor. For display, use `cursor_char_pos()`.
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
}

impl TuiApp {
    pub fn new(completions: Vec<String>, theme: ColorTheme) -> Self {
        Self { messages: VecDeque::with_capacity(MAX_MESSAGES), input: String::new(), cursor: 0,
            popup: Popup::None, status_model: "sonnet".into(), status_mode: "workspace-write".into(),
            status_tokens: "0".into(), thinking: false, completions, color_theme: theme,
            scroll_offset: 0, spinner_idx: 0, last_spin: Instant::now() }
    }
    pub fn push_message(&mut self, msg: TuiMessage) {
        if self.messages.len() >= MAX_MESSAGES { self.messages.pop_front(); }
        self.messages.push_back(msg);
    }
    /// Convert byte cursor to char position for display.
    fn cursor_char_pos(&self) -> usize {
        self.input[..self.cursor.min(self.input.len())].chars().count()
    }
    /// Byte position of the char before the cursor (for Backspace).
    fn cursor_prev_byte(&self) -> usize {
        if self.cursor == 0 { return 0; }
        let mut prev = self.cursor - 1;
        while prev > 0 && !self.input.is_char_boundary(prev) { prev -= 1; }
        prev
    }
    /// Byte position of the char after the cursor (for Delete/Right).
    fn cursor_next_byte(&self) -> usize {
        if self.cursor >= self.input.len() { return self.input.len(); }
        let mut next = self.cursor + 1;
        while next < self.input.len() && !self.input.is_char_boundary(next) { next += 1; }
        next
    }
    fn update_slash_popup(&mut self) {
        if !self.input.starts_with('/') { self.popup = Popup::None; return; }
        let prefix = self.input.to_lowercase();
        let matches: Vec<(String, String)> = self.completions.iter()
            .filter(|c| c.to_lowercase().starts_with(&prefix)).take(POPUP_MAX_LINES)
            .map(|c| if let Some((n,d)) = c.split_once(" - ") {(n.into(),d.into())} else {(c.clone(),String::new())}).collect();
        self.popup = if matches.is_empty() && prefix == "/" {
            let all = self.completions.iter().take(POPUP_MAX_LINES).map(|c|(c.clone(),String::new())).collect();
            Popup::SlashCommands { prefix, matches: all }
        } else if !matches.is_empty() { Popup::SlashCommands { prefix, matches } } else { Popup::None };
    }
}

/// Run one TUI turn. Blocks until user presses Enter or Ctrl+D/ESC.
/// The caller processes the returned action, then calls this again.
pub fn run_tui_turn(terminal: &mut DefaultTerminal, app: &mut TuiApp) -> io::Result<TuiAction> {
    let tick_rate = Duration::from_millis(50);
    loop {
        if app.thinking && app.last_spin.elapsed() >= Duration::from_millis(80) {
            app.spinner_idx = (app.spinner_idx + 1) % SPINNER_FRAMES.len();
            app.last_spin = Instant::now();
        }
        terminal.draw(|f| render(f, app))?;
        if event::poll(tick_rate)? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => match &app.popup {
                    Popup::Permission { .. } => match key.code {
                        KeyCode::Char('a')|KeyCode::Char('A')|KeyCode::Enter => { app.popup=Popup::None; return Ok(TuiAction::PermissionAllow); }
                        KeyCode::Char('d')|KeyCode::Char('D')|KeyCode::Esc => { app.popup=Popup::None; return Ok(TuiAction::PermissionDeny); }
                        KeyCode::Char('w')|KeyCode::Char('W') => { app.popup=Popup::None; return Ok(TuiAction::PermissionAllowAlways); }
                        _ => {}
                    },
                    _ => match key.code {
                        KeyCode::Enter => {
                            let input = std::mem::take(&mut app.input);
                            app.cursor = 0; app.popup = Popup::None;
                            app.push_message(TuiMessage::User(input.clone()));
                            return Ok(TuiAction::Submit(input));
                        }
                        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                            if app.input.is_empty() { return Ok(TuiAction::Exit); }
                            app.input.clear(); app.cursor = 0; app.popup = Popup::None;
                        }
                        KeyCode::Char('d') if key.modifiers == KeyModifiers::CONTROL => return Ok(TuiAction::Exit),
                        KeyCode::Char(ch) => {
                            let len = ch.len_utf8();
                            app.input.insert(app.cursor, ch);
                            app.cursor += len;
                            app.update_slash_popup();
                        }
                        KeyCode::Backspace => {
                            if app.cursor > 0 {
                                let prev = app.cursor_prev_byte();
                                app.input.remove(prev);
                                app.cursor = prev;
                                app.update_slash_popup();
                            }
                        }
                        KeyCode::Delete => {
                            if app.cursor < app.input.len() {
                                app.input.remove(app.cursor);
                                app.update_slash_popup();
                            }
                        }
                        KeyCode::Left => app.cursor = app.cursor_prev_byte(),
                        KeyCode::Right => app.cursor = app.cursor_next_byte(),
                        KeyCode::Home => app.cursor = 0,
                        KeyCode::End => app.cursor = app.input.len(),
                        KeyCode::Tab => { if let Popup::SlashCommands{ref matches,..}=app.popup { if let Some((n,_))=matches.first() { app.input=n.clone(); app.cursor=app.input.len(); app.update_slash_popup(); } } }
                        KeyCode::Up => app.scroll_offset = app.scroll_offset.saturating_add(1),
                        KeyCode::Down => app.scroll_offset = app.scroll_offset.saturating_sub(1),
                        KeyCode::PageUp => app.scroll_offset = app.scroll_offset.saturating_add(10),
                        KeyCode::PageDown => app.scroll_offset = app.scroll_offset.saturating_sub(10),
                        _ => {}
                    },
                },
                Event::Resize(_, _) => {}
                _ => {}
            }
        }
    }
}

fn to_rata(c: crossterm::style::Color) -> Color {
    use crossterm::style::Color as C;
    match c { C::Black=>Color::Black, C::DarkGrey|C::Grey=>Color::Gray, C::Red|C::DarkRed=>Color::Red,
        C::Green|C::DarkGreen=>Color::Green, C::Yellow|C::DarkYellow=>Color::Yellow,
        C::Blue|C::DarkBlue=>Color::Blue, C::Magenta|C::DarkMagenta=>Color::Magenta,
        C::Cyan|C::DarkCyan=>Color::Cyan, C::White=>Color::White, _=>Color::Gray }
}

pub fn render(f: &mut Frame, app: &TuiApp) {
    let theme = &app.color_theme;
    let area = f.area();
    let popup_h = match &app.popup { Popup::SlashCommands{matches,..}=>(matches.len()+1).min(POPUP_MAX_LINES) as u16+2, Popup::Permission{..}=>8, Popup::None=>0 };
    let chunks = Layout::default().direction(Direction::Vertical).constraints([
        Constraint::Min(3), Constraint::Length(popup_h), Constraint::Length(3), Constraint::Length(2)
    ]).split(area);

    // Messages
    let mut lines: Vec<Line> = Vec::new();
    if app.thinking {
        let s = SPINNER_FRAMES[app.spinner_idx%SPINNER_FRAMES.len()];
        lines.push(Line::from(Span::styled(format!("  {s} 🦀 Thinking..."), Style::default().fg(to_rata(theme.spinner_active)))));
    }
    let skip = app.scroll_offset;
    for msg in app.messages.iter().rev().skip(skip).take(chunks[0].height as usize).rev() {
        match msg {
            TuiMessage::Assistant(t) => { for l in t.lines() { lines.push(Line::from(Span::styled(l, Style::default().fg(to_rata(theme.emphasis))))); } }
            TuiMessage::User(t) => lines.push(Line::from(vec![Span::styled("> ", Style::default().fg(Color::Gray)), Span::styled(t.clone(), Style::default().fg(Color::White).add_modifier(Modifier::BOLD))])),
            TuiMessage::ToolStart{tool,detail} => { let s=SPINNER_FRAMES[app.spinner_idx%SPINNER_FRAMES.len()]; lines.push(Line::from(vec![Span::styled(format!("  {s} "),Style::default().fg(to_rata(theme.spinner_active))), Span::styled(format!("Running: {tool}({detail})"),Style::default().fg(Color::Gray).italic())])); }
            TuiMessage::ToolEnd{tool:_,success,summary} => { let icon=if*success{"✔"}else{"✗"}; let c=if*success{to_rata(theme.spinner_done)}else{to_rata(theme.spinner_failed)}; lines.push(Line::from(vec![Span::styled(format!("  {icon} "),Style::default().fg(c)),Span::styled(summary.clone(),Style::default().fg(Color::Gray))])); }
            TuiMessage::System(t) => lines.push(Line::from(Span::styled(t.clone(),Style::default().fg(Color::Gray)))),
            TuiMessage::Error(t) => lines.push(Line::from(Span::styled(t.clone(),Style::default().fg(Color::Red)))),
            TuiMessage::Done => lines.push(Line::from(Span::styled("  ✔ ✨ Done",Style::default().fg(to_rata(theme.spinner_done))))),
        }
    }
    f.render_widget(Paragraph::new(Text::from(lines)).block(Block::default().borders(Borders::NONE)).wrap(Wrap{trim:false}), chunks[0]);
    if app.messages.len()>chunks[0].height as usize { f.render_stateful_widget(Scrollbar::new(ScrollbarOrientation::VerticalRight).begin_symbol(None).end_symbol(None), chunks[0], &mut ratatui::widgets::ScrollbarState::new(app.messages.len()).position(app.messages.len().saturating_sub(app.scroll_offset+chunks[0].height as usize))); }

    // Popup
    if popup_h > 0 {
        match &app.popup {
            Popup::SlashCommands{prefix:_,matches} => {
                let mut pl: Vec<Line> = vec![Line::from(Span::styled(format!(" Slash Commands ({} total, Tab to complete)",app.completions.len()),Style::default().fg(Color::Gray).italic()))];
                for (n,d) in matches { pl.push(Line::from(vec![Span::styled(n.clone(),Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),Span::styled(if d.is_empty(){String::new()}else{format!(" — {d}")},Style::default().fg(Color::Gray))])); }
                let b = Block::default().borders(Borders::TOP).border_style(Style::default().fg(Color::Cyan));
                f.render_widget(Clear, chunks[1]);
                f.render_widget(Paragraph::new(Text::from(pl)).block(b), chunks[1]);
            }
            Popup::Permission{tool_name,tool_input,reason} => {
                let mut pl: Vec<Line> = vec![Line::from(Span::styled(" ╭── Permission Required ──",Style::default().fg(Color::Yellow))),Line::from(Span::styled(format!(" │ {tool_name} wants to run:"),Style::default().fg(Color::White))),Line::from(Span::styled(format!(" │   {tool_input}"),Style::default().fg(Color::White).add_modifier(Modifier::BOLD)))];
                if let Some(r)=reason { pl.push(Line::from(Span::styled(format!(" │   {r}"),Style::default().fg(Color::Gray).italic()))); }
                pl.push(Line::from(Span::styled(" │──────────────────────────────────────",Style::default().fg(Color::Gray))));
                pl.push(Line::from(Span::styled(" │  [A]llow  [D]eny  [W]orkspace allow",Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD))));
                f.render_widget(Clear, chunks[1]);
                f.render_widget(Paragraph::new(Text::from(pl)).block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(Color::Yellow))), chunks[1]);
            }
            _ => {}
        }
    }

    // Input — convert byte cursor to char position for display
    let cp = app.cursor_char_pos();
    let before: String = app.input.chars().take(cp).collect();
    let at: char = app.input.chars().nth(cp).unwrap_or(' ');
    let after: String = app.input.chars().skip(cp + 1).collect();
    let hint = if app.input.starts_with('/') { app.completions.iter().find(|c|c.to_lowercase().starts_with(&app.input.to_lowercase())&&c.len()>app.input.len()).map(|c|c[app.input.len()..].to_string()) } else { None };
    let mut il = vec![Line::from(vec![Span::styled("> ",Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)),Span::styled(before,Style::default().fg(Color::White)),Span::styled(at.to_string(),Style::default().fg(Color::Black).bg(Color::White)),Span::styled(after,Style::default().fg(Color::White))])];
    if let Some(h)=hint { il.push(Line::from(Span::styled(format!("  {h}"),Style::default().fg(Color::Gray)))); }
    f.render_widget(Paragraph::new(Text::from(il)).block(Block::default().borders(Borders::TOP).border_style(Style::default().fg(Color::Gray))).wrap(Wrap{trim:true}), chunks[2]);

    // Status
    let sp = if app.thinking { SPINNER_FRAMES[app.spinner_idx] } else { " " };
    let status_text = Line::from(vec![
        Span::styled(format!(" {sp} "), Style::default().fg(Color::Cyan)),
        Span::styled(format!("{} | {} | {} tokens", app.status_model, app.status_mode, app.status_tokens), Style::default().fg(Color::Gray)),
    ]);
    f.render_widget(
        Paragraph::new(status_text).block(Block::default().borders(Borders::TOP).border_style(Style::default().fg(Color::Gray))),
        chunks[3],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_app() -> TuiApp {
        TuiApp::new(vec!["/help".into()], ColorTheme::default())
    }

    #[test]
    fn cursor_moves_by_char_not_byte() {
        let mut app = make_app();
        app.input = String::from("今");
        app.cursor = 3;
        assert_eq!(app.cursor_char_pos(), 1);
        app.cursor = app.cursor_prev_byte();
        assert_eq!(app.cursor, 0);
    }

    #[test]
    fn backspace_removes_cjk() {
        let mut app = make_app();
        app.input = String::from("今天");
        app.cursor = 6;
        let prev = app.cursor_prev_byte();
        app.input.remove(prev);
        app.cursor = prev;
        assert_eq!(app.input, "今");
    }

    #[test]
    fn insert_cjk_char() {
        let mut app = make_app();
        app.input = String::from("ab");
        app.cursor = 1;
        let ch = '今';
        app.input.insert(app.cursor, ch);
        app.cursor += ch.len_utf8();
        assert_eq!(app.input, "a今b");
        assert_eq!(app.cursor_char_pos(), 2);
    }

    #[test]
    fn mixed_cjk_ascii_cursor() {
        let mut app = make_app();
        app.input = String::from("hi你好");
        app.cursor = app.input.len();
        assert_eq!(app.cursor_char_pos(), 4);
        for _ in 0..4 { app.cursor = app.cursor_prev_byte(); }
        assert_eq!(app.cursor, 0);
    }
}
