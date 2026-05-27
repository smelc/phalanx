use crate::client::Client;
use crate::protocol::{Request, Response, SessionInfo, TranscriptEntry, TranscriptSource};
use anyhow::{Result, anyhow, bail};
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
use std::collections::VecDeque;
use std::io::{IsTerminal, Stdout, Write, stdout};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

const ERRORS_PANEL_HEIGHT: u16 = 8;
const ERRORS_MAX: usize = 50;
const YY_WINDOW_MS: u64 = 500;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Sessions,
    Terminal,
    Errors,
}

struct AppState {
    focus: Focus,
    sessions: Vec<SessionInfo>,
    selected: usize,
    home: Option<PathBuf>,
    transcript: Option<Vec<TranscriptEntry>>,
    transcript_for: Option<TranscriptSource>,
    scroll: u16,
    errors: VecDeque<String>,
    errors_selected: usize,
    show_errors: bool,
    flash: Option<(String, Instant)>,
    last_y_press: Option<Instant>,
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
            errors: VecDeque::new(),
            errors_selected: 0,
            show_errors: false,
            flash: None,
            last_y_press: None,
        }
    }

    fn cycle_focus(&mut self) {
        self.focus = match self.focus {
            Focus::Sessions => Focus::Terminal,
            Focus::Terminal if self.show_errors => Focus::Errors,
            Focus::Terminal => Focus::Sessions,
            Focus::Errors => Focus::Sessions,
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

    fn move_error_selection(&mut self, delta: isize) {
        if self.errors.is_empty() {
            self.errors_selected = 0;
            return;
        }
        let n = self.errors.len() as isize;
        let new = (self.errors_selected as isize + delta).clamp(0, n - 1);
        self.errors_selected = new as usize;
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

    fn push_error(&mut self, msg: String) {
        self.errors.push_front(msg);
        while self.errors.len() > ERRORS_MAX {
            self.errors.pop_back();
        }
        // Keep the user's cursor pinned to whichever error they were viewing,
        // unless they were already on the most recent one.
        if self.errors_selected > 0 {
            self.errors_selected = (self.errors_selected + 1).min(self.errors.len() - 1);
        }
        self.show_errors = true;
    }

    fn set_flash(&mut self, msg: impl Into<String>) {
        self.flash = Some((msg.into(), Instant::now()));
    }
}

enum Action {
    None,
    Quit,
    Attach(SessionInfo),
    CopyLine,
    CopyPanel,
}

fn handle_key(state: &mut AppState, code: KeyCode) -> Action {
    // Any key that isn't `y` cancels a pending `y` (vim-style operator-pending
    // is broken by non-motion input).
    if !matches!(code, KeyCode::Char('y')) {
        state.last_y_press = None;
    }
    match code {
        KeyCode::Char('q') => return Action::Quit,
        KeyCode::Tab => state.cycle_focus(),
        KeyCode::Down | KeyCode::Char('j') => match state.focus {
            Focus::Sessions => state.move_selection(1),
            Focus::Terminal => state.scroll_by(1),
            Focus::Errors => state.move_error_selection(1),
        },
        KeyCode::Up | KeyCode::Char('k') => match state.focus {
            Focus::Sessions => state.move_selection(-1),
            Focus::Terminal => state.scroll_by(-1),
            Focus::Errors => state.move_error_selection(-1),
        },
        KeyCode::PageDown if state.focus == Focus::Terminal => state.scroll_by(15),
        KeyCode::PageUp if state.focus == Focus::Terminal => state.scroll_by(-15),
        KeyCode::Home if state.focus == Focus::Terminal => state.scroll = 0,
        KeyCode::End if state.focus == Focus::Terminal => state.scroll = u16::MAX / 2,
        KeyCode::Enter => {
            if let Some(info) = state.sessions.get(state.selected).cloned() {
                return Action::Attach(info);
            }
        }
        KeyCode::Char('e') => {
            state.show_errors = !state.show_errors;
            if !state.show_errors && state.focus == Focus::Errors {
                state.focus = Focus::Sessions;
            }
        }
        KeyCode::Char('c') if state.show_errors => {
            state.errors.clear();
            state.errors_selected = 0;
            state.set_flash("errors cleared");
        }
        KeyCode::Char('y') => {
            let now = Instant::now();
            let is_double = state
                .last_y_press
                .map(|t| now.duration_since(t) < Duration::from_millis(YY_WINDOW_MS))
                .unwrap_or(false);
            return if is_double {
                state.last_y_press = None;
                Action::CopyPanel
            } else {
                state.last_y_press = Some(now);
                Action::CopyLine
            };
        }
        _ => {}
    }
    Action::None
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
                let action = {
                    let mut s = state.lock().unwrap();
                    handle_key(&mut s, key.code)
                };
                match action {
                    Action::Quit => break,
                    Action::None => {}
                    Action::Attach(info) => {
                        if let Err(e) = attach_to_session(&info, &mut term) {
                            let cwd = info.cwd.clone();
                            state
                                .lock()
                                .unwrap()
                                .push_error(format!("attach `{cwd}`: {e:#}"));
                        }
                    }
                    Action::CopyLine => {
                        let text = compute_current_line(&state.lock().unwrap());
                        if let Some(t) = text {
                            copy_to_clipboard(&t);
                            state.lock().unwrap().set_flash("copied line");
                        }
                    }
                    Action::CopyPanel => {
                        let text = compute_panel_content(&state.lock().unwrap());
                        if let Some(t) = text {
                            copy_to_clipboard(&t);
                            state.lock().unwrap().set_flash("copied panel");
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Lazygit-style shell-out: suspend the ratatui screen, run `claude --resume`
/// (or the docker equivalent) with stdout inherited so it takes over the
/// terminal, capture stderr to a temp file, and surface non-zero exits / spawn
/// errors as Err so the caller can push them to the errors panel.
fn attach_to_session(
    info: &SessionInfo,
    term: &mut Terminal<CrosstermBackend<Stdout>>,
) -> Result<()> {
    let Some(cmd) = build_attach_command(info) else {
        return Err(anyhow!("session has no transcript_source; cannot attach"));
    };

    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let stderr_path = std::env::temp_dir()
        .join(format!("phalanx-attach-{}-{nanos}.log", std::process::id()));
    let stderr_file = std::fs::File::create(&stderr_path)?;

    disable_raw_mode()?;
    execute!(stdout(), LeaveAlternateScreen)?;

    let mut command = Command::new(&cmd[0]);
    command.args(&cmd[1..]);
    command.stderr(stderr_file);
    if let Some(TranscriptSource::LocalFile { .. }) = &info.transcript_source {
        command.current_dir(&info.cwd);
    }
    let status_result = command.status();

    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen)?;
    term.clear()?;

    let stderr_content = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    let _ = std::fs::remove_file(&stderr_path);

    match status_result {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => {
            let code = s
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "killed".into());
            let trimmed = truncate(stderr_content.trim(), 800);
            let detail = if trimmed.is_empty() {
                String::new()
            } else {
                format!(": {trimmed}")
            };
            Err(anyhow!("`{}` exited code {code}{detail}", cmd.join(" ")))
        }
        Err(e) => Err(anyhow!("spawn `{}` failed: {e}", cmd[0])),
    }
}

fn build_attach_command(info: &SessionInfo) -> Option<Vec<String>> {
    match info.transcript_source.as_ref()? {
        TranscriptSource::LocalFile { .. } => Some(vec![
            "claude".into(),
            "--resume".into(),
            info.session_id.clone(),
        ]),
        TranscriptSource::DockerExec { container, .. } => Some(vec![
            "docker".into(),
            "exec".into(),
            "-it".into(),
            "-w".into(),
            info.cwd.clone(),
            container.clone(),
            "claude".into(),
            "--resume".into(),
            info.session_id.clone(),
        ]),
    }
}

/// Emit OSC 52 to ask the terminal emulator (or tmux) to put `text` on the
/// system clipboard. Works over SSH and without xclip/wl-copy. The user's
/// terminal must support OSC 52; tmux needs `set -g set-clipboard on`.
fn copy_to_clipboard(text: &str) {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    let encoded = STANDARD.encode(text);
    let osc52 = format!("\x1b]52;c;{encoded}\x07");
    let mut out = stdout().lock();
    let _ = out.write_all(osc52.as_bytes());
    let _ = out.flush();
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let mut end = n;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

/// Render the same "one line" of the focused panel that `y` will copy.
fn compute_current_line(state: &AppState) -> Option<String> {
    match state.focus {
        Focus::Sessions => state.sessions.get(state.selected).map(format_session_line),
        Focus::Terminal => {
            let entries = state.transcript.as_ref()?;
            let lines = transcript_plain_lines(entries);
            lines.into_iter().nth(state.scroll as usize)
        }
        Focus::Errors => state.errors.get(state.errors_selected).cloned(),
    }
}

/// Render the full plain-text content of the focused panel that `yy` copies.
fn compute_panel_content(state: &AppState) -> Option<String> {
    match state.focus {
        Focus::Sessions => {
            if state.sessions.is_empty() {
                return None;
            }
            Some(
                state
                    .sessions
                    .iter()
                    .map(format_session_line)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        }
        Focus::Terminal => {
            let entries = state.transcript.as_ref()?;
            Some(transcript_plain_lines(entries).join("\n"))
        }
        Focus::Errors => {
            if state.errors.is_empty() {
                return None;
            }
            Some(
                state
                    .errors
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            )
        }
    }
}

fn format_session_line(info: &SessionInfo) -> String {
    let mut parts = Vec::new();
    if let Some(TranscriptSource::DockerExec { container, .. }) = &info.transcript_source {
        parts.push(format!("[{container}]"));
    }
    parts.push(info.cwd.clone());
    if let Some(branch) = &info.git_branch {
        parts.push(format!("[{branch}]"));
    }
    parts.push(format!("({})", format_ago(info.last_active_secs_ago)));
    parts.join(" ")
}

/// The plain-text equivalent of `build_transcript_lines`, kept structurally
/// identical so scroll offset 0 maps to the same content line in both.
fn transcript_plain_lines(entries: &[TranscriptEntry]) -> Vec<String> {
    let mut lines = Vec::new();
    for entry in entries {
        let label = match entry.role.as_str() {
            "user" => "YOU",
            "assistant" => "CLAUDE",
            other => other,
        };
        let time = entry
            .timestamp
            .as_deref()
            .and_then(|t| t.get(11..16))
            .unwrap_or("");
        lines.push(format!("[{label}] {time}"));
        for text_line in entry.text.lines() {
            lines.push(text_line.to_string());
        }
        lines.push(String::new());
    }
    lines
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

    if app.show_errors {
        let right = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(5),
                Constraint::Length(ERRORS_PANEL_HEIGHT),
            ])
            .split(body[1]);
        draw_terminal(f, right[0], app);
        draw_errors(f, right[1], app);
    } else {
        draw_terminal(f, body[1], app);
    }

    draw_status_bar(f, chunks[1], app);
}

fn focus_border(app: &AppState, panel: Focus, default: Color) -> Style {
    if app.focus == panel {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(default)
    }
}

fn draw_sessions(f: &mut ratatui::Frame, area: Rect, app: &AppState) {
    let border = focus_border(app, Focus::Sessions, Color::Reset);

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
    let border = focus_border(app, Focus::Terminal, Color::Reset);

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

fn draw_errors(f: &mut ratatui::Frame, area: Rect, app: &AppState) {
    let border = focus_border(app, Focus::Errors, Color::Red);
    let block = Block::default()
        .title(format!(" Errors ({}) ", app.errors.len()))
        .borders(Borders::ALL)
        .border_style(border);

    let items: Vec<ListItem> = if app.errors.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "(no errors)",
            Style::default().fg(Color::DarkGray),
        )))]
    } else {
        app.errors
            .iter()
            .map(|err| {
                let lines: Vec<Line> = err
                    .lines()
                    .map(|l| {
                        Line::from(Span::styled(
                            l.to_string(),
                            Style::default().fg(Color::Red),
                        ))
                    })
                    .collect();
                ListItem::new(lines)
            })
            .collect()
    };

    let list = List::new(items).block(block).highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );

    let mut state = ListState::default();
    if !app.errors.is_empty() {
        state.select(Some(app.errors_selected));
    }
    f.render_stateful_widget(list, area, &mut state);
}

fn draw_status_bar(f: &mut ratatui::Frame, area: Rect, app: &AppState) {
    let flash_active = app
        .flash
        .as_ref()
        .map(|(_, t)| t.elapsed() < Duration::from_secs(2))
        .unwrap_or(false);

    if flash_active {
        if let Some((msg, _)) = &app.flash {
            let para = Paragraph::new(Line::from(Span::styled(
                format!(" {msg}"),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )));
            f.render_widget(para, area);
            return;
        }
    }

    let navigate = match app.focus {
        Focus::Sessions => "j/k select",
        Focus::Terminal => "j/k scroll  PgUp/PgDn  Home/End",
        Focus::Errors => "j/k select",
    };
    let mut spans = vec![
        Span::styled(" Tab ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw("switch  "),
        Span::raw(navigate),
        Span::raw("  "),
    ];
    if app.focus == Focus::Sessions {
        spans.extend([
            Span::styled(" Enter ", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw("attach  "),
        ]);
    }
    spans.extend([
        Span::styled(" y ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw("copy line  "),
        Span::styled(" yy ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw("copy panel  "),
        Span::styled(" e ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(if app.show_errors { "hide  " } else { "errors  " }),
    ]);
    if app.show_errors {
        spans.extend([
            Span::styled(" c ", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw("clear  "),
        ]);
    }
    spans.extend([
        Span::styled(" q ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw("quit"),
    ]);
    let para = Paragraph::new(Line::from(spans));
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
