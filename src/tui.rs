use crate::client::Client;
use crate::protocol::{Request, Response, SessionInfo, TranscriptEntry, TranscriptSource};
use anyhow::{Result, bail};
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use std::io::{IsTerminal, stdout};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Sessions,
    Terminal,
}

struct AppState {
    focus: Focus,
    sessions: Vec<SessionInfo>,
    selected: usize,
    home: Option<PathBuf>,
    transcript: Option<Vec<TranscriptEntry>>,
    transcript_for: Option<TranscriptSource>,
    scroll: u16,
}

impl AppState {
    fn new() -> Self {
        Self {
            focus: Focus::Sessions,
            sessions: Vec::new(),
            selected: 0,
            home: std::env::var_os("HOME").map(PathBuf::from),
            transcript: None,
            transcript_for: None,
            scroll: 0,
        }
    }

    fn toggle_focus(&mut self) {
        self.focus = match self.focus {
            Focus::Sessions => Focus::Terminal,
            Focus::Terminal => Focus::Sessions,
        };
    }

    fn move_selection(&mut self, delta: isize) {
        if self.sessions.is_empty() {
            self.selected = 0;
            return;
        }
        let n = self.sessions.len() as isize;
        let new = (self.selected as isize + delta).clamp(0, n - 1);
        if new as usize != self.selected {
            self.selected = new as usize;
            self.scroll = 0;
        }
    }

    fn scroll_by(&mut self, delta: i32) {
        let new = (self.scroll as i32 + delta).max(0) as u16;
        self.scroll = new;
    }

    fn selected_source(&self) -> Option<TranscriptSource> {
        self.sessions
            .get(self.selected)
            .and_then(|i| i.transcript_source.clone())
    }
}

struct TerminalGuard;
impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), LeaveAlternateScreen);
    }
}

pub async fn launch() -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("phalanx TUI requires a terminal; use `phalanx run <cmd>` for non-interactive use");
    }

    {
        let mut c = Client::connect_or_spawn().await?;
        c.request(Request::Ping).await?;
    }

    let state = Arc::new(Mutex::new(AppState::new()));

    spawn_refresher(Arc::clone(&state));

    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen)?;
    let _guard = TerminalGuard;

    let backend = CrosstermBackend::new(stdout());
    let mut term = Terminal::new(backend)?;

    loop {
        {
            let s = state.lock().unwrap();
            term.draw(|f| draw(f, &s))?;
        }

        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                let mut s = state.lock().unwrap();
                match key.code {
                    KeyCode::Char('q') => break,
                    KeyCode::Tab => s.toggle_focus(),
                    KeyCode::Down | KeyCode::Char('j') => match s.focus {
                        Focus::Sessions => s.move_selection(1),
                        Focus::Terminal => s.scroll_by(1),
                    },
                    KeyCode::Up | KeyCode::Char('k') => match s.focus {
                        Focus::Sessions => s.move_selection(-1),
                        Focus::Terminal => s.scroll_by(-1),
                    },
                    KeyCode::PageDown => s.scroll_by(15),
                    KeyCode::PageUp => s.scroll_by(-15),
                    KeyCode::Home => s.scroll = 0,
                    KeyCode::End => s.scroll = u16::MAX / 2,
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

fn spawn_refresher(state: Arc<Mutex<AppState>>) {
    tokio::spawn(async move {
        let mut client = match Client::connect().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "refresher failed to connect");
                return;
            }
        };
        loop {
            let _ = client.send(Request::ListSessions).await;
            let infos: Option<Vec<SessionInfo>> = match client.recv().await {
                Ok(Response::SessionList(v)) => Some(v),
                _ => None,
            };

            let selected_source = {
                let mut s = state.lock().unwrap();
                if let Some(v) = infos {
                    s.sessions = v;
                    if s.selected >= s.sessions.len() {
                        s.selected = s.sessions.len().saturating_sub(1);
                    }
                }
                s.selected_source()
            };

            if let Some(source) = &selected_source {
                let _ = client
                    .send(Request::ReadTranscript {
                        source: source.clone(),
                    })
                    .await;
                if let Ok(Response::TranscriptContent { entries }) = client.recv().await {
                    let mut s = state.lock().unwrap();
                    let changed = s.transcript_for.as_ref() != Some(source);
                    s.transcript = Some(entries);
                    s.transcript_for = Some(source.clone());
                    if changed {
                        s.scroll = 0;
                    }
                }
            } else {
                let mut s = state.lock().unwrap();
                s.transcript = None;
                s.transcript_for = None;
            }

            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
}

fn draw(f: &mut ratatui::Frame, app: &AppState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(f.area());

    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(55), Constraint::Min(1)])
        .split(chunks[0]);

    draw_sessions(f, body[0], app);
    draw_terminal(f, body[1], app);
    draw_status_bar(f, chunks[1], app);
}

fn draw_sessions(f: &mut ratatui::Frame, area: Rect, app: &AppState) {
    let border = if app.focus == Focus::Sessions {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default()
    };

    let items: Vec<ListItem> = if app.sessions.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "  (scanning ~/.claude/projects + docker...)",
            Style::default().fg(Color::DarkGray),
        )))]
    } else {
        app.sessions
            .iter()
            .map(|info| {
                let active = info.last_active_secs_ago < 60;
                let dot = if active { "●" } else { "○" };
                let dot_style = if active {
                    Style::default().fg(Color::Green)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                let mut spans = vec![Span::styled(format!("{dot} "), dot_style)];

                if info.waiting_for_user && info.last_active_secs_ago < 3600 {
                    spans.push(Span::styled(
                        "🔔 ",
                        Style::default().fg(Color::Yellow),
                    ));
                }

                if let Some(TranscriptSource::DockerExec { container, .. }) =
                    &info.transcript_source
                {
                    spans.push(Span::styled(
                        format!("🐳{container} "),
                        Style::default().fg(Color::Blue),
                    ));
                }

                let path = shrink_home(&info.cwd, app.home.as_deref());
                spans.push(Span::raw(path));

                if let Some(branch) = &info.git_branch {
                    spans.push(Span::styled(
                        format!("  [{branch}]"),
                        Style::default().fg(Color::Magenta),
                    ));
                }
                spans.push(Span::styled(
                    format!("  {}", format_ago(info.last_active_secs_ago)),
                    Style::default().fg(Color::DarkGray),
                ));
                ListItem::new(Line::from(spans))
            })
            .collect()
    };

    let list = List::new(items)
        .block(
            Block::default()
                .title(format!(" Sessions ({}) ", app.sessions.len()))
                .borders(Borders::ALL)
                .border_style(border),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");

    let mut list_state = ListState::default();
    if !app.sessions.is_empty() {
        list_state.select(Some(app.selected));
    }
    f.render_stateful_widget(list, area, &mut list_state);
}

fn draw_terminal(f: &mut ratatui::Frame, area: Rect, app: &AppState) {
    let border = if app.focus == Focus::Terminal {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default()
    };

    let title = if let Some(info) = app.sessions.get(app.selected) {
        let container_prefix = match &info.transcript_source {
            Some(TranscriptSource::DockerExec { container, .. }) => format!("🐳{container}: "),
            _ => String::new(),
        };
        format!(
            " Transcript — {container_prefix}{} ",
            shrink_home(&info.cwd, app.home.as_deref())
        )
    } else {
        " Transcript ".to_string()
    };

    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(border);

    let lines: Vec<Line> = if let Some(entries) = &app.transcript {
        if entries.is_empty() {
            vec![Line::from(Span::styled(
                "(transcript is empty)",
                Style::default().fg(Color::DarkGray),
            ))]
        } else {
            build_transcript_lines(entries)
        }
    } else if app.sessions.get(app.selected).is_some() {
        vec![Line::from(Span::styled(
            "(loading transcript...)",
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        vec![Line::from("(no session selected)")]
    };

    let para = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false })
        .scroll((app.scroll, 0));
    f.render_widget(para, area);
}

fn build_transcript_lines(entries: &[TranscriptEntry]) -> Vec<Line<'_>> {
    let mut lines = Vec::new();
    for entry in entries {
        let (label, color) = match entry.role.as_str() {
            "user" => ("YOU", Color::Cyan),
            "assistant" => ("CLAUDE", Color::Green),
            other => (other, Color::Gray),
        };
        let time = entry
            .timestamp
            .as_deref()
            .and_then(|t| t.get(11..16))
            .unwrap_or("");
        lines.push(Line::from(vec![
            Span::styled(
                format!("[{label}]"),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(time, Style::default().fg(Color::DarkGray)),
        ]));
        for text_line in entry.text.lines() {
            lines.push(Line::from(text_line.to_string()));
        }
        lines.push(Line::from(""));
    }
    lines
}

fn draw_status_bar(f: &mut ratatui::Frame, area: Rect, app: &AppState) {
    let hint = match app.focus {
        Focus::Sessions => "j/k select session",
        Focus::Terminal => "j/k scroll  PgUp/PgDn jump  Home/End",
    };
    let status = Paragraph::new(Line::from(vec![
        Span::styled(" Tab ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw("switch panel  "),
        Span::raw(hint),
        Span::raw("  "),
        Span::styled(" q ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw("quit"),
    ]));
    f.render_widget(status, area);
}

fn shrink_home(path: &str, home: Option<&std::path::Path>) -> String {
    if let Some(h) = home.and_then(|p| p.to_str()) {
        if let Some(rest) = path.strip_prefix(h) {
            return format!("~{rest}");
        }
    }
    path.to_string()
}

fn format_ago(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    }
}
