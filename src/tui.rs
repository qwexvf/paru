//! Live worker view for the concurrent fetch/build stages.
//!
//! Packages list down the right-hand sidebar; the selected one's progress
//! and live makepkg output fill the left. Arrow keys or a click move the
//! selection.
//!
//! The TUI only exists while concurrent work is running. It is torn down
//! before the serial install loop starts, so it never has to share the
//! terminal with pacman or a sudo password prompt.

use std::collections::VecDeque;
use std::io::{self, IsTerminal, Stdout};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event as TermEvent, EventStream, KeyCode,
    KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use futures::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::{Frame, Terminal};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;

/// How many output lines to keep per job. The full log still goes to the
/// error message on failure; this is only what the pane can scroll.
const LOG_LINES: usize = 500;

/// What a worker is doing. Derived from makepkg's own `==>` output, so it
/// tracks whatever makepkg actually reports rather than what we assume.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stage {
    Queued,
    Downloading,
    Verifying,
    Extracting,
    Building,
    Checking,
    Packaging,
    Compressing,
    Done,
    Failed,
}

impl Stage {
    fn label(self) -> &'static str {
        match self {
            Stage::Queued => "queued",
            Stage::Downloading => "downloading",
            Stage::Verifying => "verifying",
            Stage::Extracting => "extracting",
            Stage::Building => "building",
            Stage::Checking => "checking",
            Stage::Packaging => "packaging",
            Stage::Compressing => "compressing",
            Stage::Done => "done",
            Stage::Failed => "failed",
        }
    }

    fn color(self) -> Color {
        match self {
            Stage::Queued => Color::DarkGray,
            Stage::Downloading | Stage::Verifying => Color::Cyan,
            Stage::Extracting | Stage::Compressing => Color::Magenta,
            Stage::Building | Stage::Checking | Stage::Packaging => Color::Yellow,
            Stage::Done => Color::Green,
            Stage::Failed => Color::Red,
        }
    }

    fn finished(self) -> bool {
        matches!(self, Stage::Done | Stage::Failed)
    }

    /// Whether this stage has a meaningful byte counter attached.
    fn transfers(self) -> bool {
        matches!(self, Stage::Downloading)
    }

    /// Recognise a makepkg status line. Returns None for anything else.
    fn from_output(line: &str) -> Option<Stage> {
        let line = line.trim();
        let rest = line
            .strip_prefix("==>")
            .or_else(|| line.strip_prefix("->"))?;
        let rest = rest.trim();

        // longest / most specific prefixes first
        const MAP: &[(&str, Stage)] = &[
            ("Retrieving sources", Stage::Downloading),
            ("Downloading", Stage::Downloading),
            ("Cloning", Stage::Downloading),
            ("Updating", Stage::Downloading),
            ("Validating source files", Stage::Verifying),
            ("Verifying source file signatures", Stage::Verifying),
            ("Extracting sources", Stage::Extracting),
            ("Starting prepare()", Stage::Building),
            ("Starting build()", Stage::Building),
            ("Starting check()", Stage::Checking),
            ("Entering fakeroot environment", Stage::Packaging),
            ("Starting package", Stage::Packaging),
            ("Tidying install", Stage::Packaging),
            ("Creating package", Stage::Compressing),
            ("Compressing package", Stage::Compressing),
            ("Finished making", Stage::Done),
        ];

        MAP.iter()
            .find(|(prefix, _)| rest.starts_with(prefix))
            .map(|(_, stage)| *stage)
    }
}

/// Messages workers send to the view.
pub enum Event {
    Line(usize, String),
    Finished(usize, bool),
}

/// Cloneable worker-side handle. Cheap to clone, never blocks.
#[derive(Clone)]
pub struct Handle {
    tx: UnboundedSender<Event>,
}

impl Handle {
    pub fn line(&self, job: usize, line: &str) {
        let _ = self.tx.send(Event::Line(job, line.to_string()));
    }

    pub fn finished(&self, job: usize, ok: bool) {
        let _ = self.tx.send(Event::Finished(job, ok));
    }
}

struct Job {
    name: String,
    dir: PathBuf,
    stage: Stage,
    started: Option<Instant>,
    elapsed: Duration,
    /// bytes currently on disk for the in-flight download
    bytes: u64,
    /// exponentially weighted bytes/sec
    rate: f64,
    log: VecDeque<String>,
    scroll: u16,
    follow: bool,
}

impl Job {
    fn new(name: String, dir: PathBuf) -> Self {
        Self {
            name,
            dir,
            stage: Stage::Queued,
            started: None,
            elapsed: Duration::ZERO,
            bytes: 0,
            rate: 0.0,
            log: VecDeque::with_capacity(LOG_LINES),
            scroll: 0,
            follow: true,
        }
    }

    fn push(&mut self, line: String) {
        if self.log.len() == LOG_LINES {
            self.log.pop_front();
        }
        self.log.push_back(line);
    }
}

struct App {
    jobs: Vec<Job>,
    selected: usize,
    title: String,
    frame: usize,
    /// sidebar geometry, for mouse hit-testing
    rows_top: u16,
    rows_left: u16,
    rows_width: u16,
    total_bytes: u64,
}

impl App {
    fn active(&self) -> usize {
        self.jobs.iter().filter(|j| !j.stage.finished()).count()
    }

    fn done(&self) -> usize {
        self.jobs.iter().filter(|j| j.stage == Stage::Done).count()
    }

    fn failed(&self) -> usize {
        self.jobs
            .iter()
            .filter(|j| j.stage == Stage::Failed)
            .count()
    }

    fn rate(&self) -> f64 {
        self.jobs.iter().map(|j| j.rate).sum()
    }

    /// Poll on-disk size of each downloading job's partial files.
    ///
    /// makepkg hands the download to curl, which writes progress with \r
    /// and no newline, so it never reaches us as a line. Watching the
    /// `.part` file is both simpler and more accurate. VCS sources clone
    /// into a directory instead, so those show no rate — a known gap.
    fn poll_bytes(&mut self, dt: f64) {
        for job in &mut self.jobs {
            if !job.stage.transfers() {
                job.rate = 0.0;
                continue;
            }

            let mut bytes = 0;
            if let Ok(entries) = std::fs::read_dir(&job.dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if name.ends_with(".part") {
                        if let Ok(meta) = entry.metadata() {
                            bytes += meta.len();
                        }
                    }
                }
            }

            let delta = bytes.saturating_sub(job.bytes) as f64;
            job.bytes = bytes;
            self.total_bytes += delta as u64;

            // EWMA so the number doesn't jitter every tick
            let instant = if dt > 0.0 { delta / dt } else { 0.0 };
            job.rate = job.rate * 0.6 + instant * 0.4;
        }
    }

    fn tick_elapsed(&mut self) {
        for job in &mut self.jobs {
            if let Some(start) = job.started {
                if !job.stage.finished() {
                    job.elapsed = start.elapsed();
                }
            }
        }
    }

    fn apply(&mut self, event: Event) {
        match event {
            Event::Line(i, line) => {
                let Some(job) = self.jobs.get_mut(i) else {
                    return;
                };
                if let Some(stage) = Stage::from_output(&line) {
                    // "Finished making" arrives before the process exits;
                    // don't let it mark the job done early.
                    if stage != Stage::Done {
                        job.stage = stage;
                    }
                    if job.started.is_none() {
                        job.started = Some(Instant::now());
                    }
                }
                job.push(line);
                if job.follow {
                    job.scroll = u16::MAX;
                }
            }
            Event::Finished(i, ok) => {
                if let Some(job) = self.jobs.get_mut(i) {
                    job.stage = if ok { Stage::Done } else { Stage::Failed };
                    job.rate = 0.0;
                    if let Some(start) = job.started {
                        job.elapsed = start.elapsed();
                    }
                }
            }
        }
    }

    fn select(&mut self, i: usize) {
        if i < self.jobs.len() {
            self.selected = i;
        }
    }

    /// Was this click inside the sidebar, and if so on which row?
    fn hit(&self, col: u16, row: u16) -> Option<usize> {
        if row < self.rows_top || col < self.rows_left || col >= self.rows_left + self.rows_width {
            return None;
        }
        let i = (row - self.rows_top) as usize;
        (i < self.jobs.len()).then_some(i)
    }
}

fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{}{}", n, UNITS[u])
    } else {
        format!("{:.1}{}", v, UNITS[u])
    }
}

fn human_rate(bytes_per_sec: f64) -> String {
    if bytes_per_sec < 1.0 {
        return "0B/s".to_string();
    }
    format!("{}/s", human_bytes(bytes_per_sec as u64))
}

fn human_secs(d: Duration) -> String {
    let s = d.as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

const SPINNER: [char; 10] = ['⣾', '⣽', '⣻', '⢿', '⡿', '⣟', '⣯', '⣷', '⣾', '⣽'];

/// A bar for a job with no measurable progress: a lit band sliding through
/// a dim track, so the row reads as "working" rather than "stuck".
fn skeleton(width: usize, frame: usize, lit: Style, dim: Style) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let band = (width / 4).max(2);
    let period = width + band;
    let head = (frame * 2) % period;

    let mut spans = Vec::with_capacity(width);
    for x in 0..width {
        let inside = x + band >= head && x < head;
        spans.push(Span::styled(
            if inside { "▓" } else { "░" },
            if inside { lit } else { dim },
        ));
    }
    spans
}

/// Split: progress + log on the left, package list as a sidebar on the
/// right. The sidebar is a picker — whatever is selected there is what the
/// left side shows.
fn draw(f: &mut Frame, app: &mut App) {
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(6),
        Constraint::Length(1),
    ])
    .split(f.area());

    let sidebar_w = app
        .jobs
        .iter()
        .map(|j| j.name.chars().count())
        .max()
        .unwrap_or(16)
        .saturating_add(16)
        .clamp(26, 44) as u16;

    let body =
        Layout::horizontal([Constraint::Min(30), Constraint::Length(sidebar_w)]).split(chunks[1]);

    let left = Layout::vertical([Constraint::Length(4), Constraint::Min(0)]).split(body[0]);

    draw_header(f, chunks[0], app);
    draw_detail(f, left[0], app);
    draw_log(f, left[1], app);
    draw_sidebar(f, body[1], app);
    draw_footer(f, chunks[2], app);
}

fn draw_header(f: &mut Frame, area: Rect, app: &App) {
    let mut spans = vec![
        Span::styled(
            format!(" {} ", app.title),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{} running", app.active()),
            Style::default().fg(Color::Yellow),
        ),
        Span::raw(" · "),
        Span::styled(
            format!("{} done", app.done()),
            Style::default().fg(Color::Green),
        ),
    ];

    if app.failed() > 0 {
        spans.push(Span::raw(" · "));
        spans.push(Span::styled(
            format!("{} failed", app.failed()),
            Style::default().fg(Color::Red),
        ));
    }

    spans.push(Span::raw(" · ↓ "));
    spans.push(Span::styled(
        human_rate(app.rate()),
        Style::default().fg(Color::Cyan),
    ));
    spans.push(Span::styled(
        format!(" ({} total)", human_bytes(app.total_bytes)),
        Style::default().fg(Color::DarkGray),
    ));

    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Progress for the selected job: stage, a bar, and the counters.
fn draw_detail(f: &mut Frame, area: Rect, app: &App) {
    let dim = Style::default().fg(Color::DarkGray);
    let block = Block::default().borders(Borders::ALL);
    let inner = block.inner(area);
    f.render_widget(block, area);

    let Some(job) = app.jobs.get(app.selected) else {
        return;
    };

    let head = Line::from(vec![
        Span::styled(
            format!("{} ", job.name),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(job.stage.label(), Style::default().fg(job.stage.color())),
    ]);
    f.render_widget(
        Paragraph::new(head),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );

    // bar line: real progress has no total to divide by, so anything still
    // moving gets the sliding skeleton instead of a fake percentage.
    let bar_w = inner.width.saturating_sub(2) as usize;
    let bar = if job.stage.finished() {
        vec![Span::styled(
            "─".repeat(bar_w),
            Style::default().fg(job.stage.color()),
        )]
    } else {
        skeleton(
            bar_w,
            app.frame,
            Style::default().fg(job.stage.color()),
            dim,
        )
    };
    f.render_widget(
        Paragraph::new(Line::from(bar)),
        Rect::new(inner.x + 1, inner.y + 1, inner.width.saturating_sub(1), 1),
    );

    let stats = Line::from(vec![
        Span::styled("↓ ", dim),
        Span::styled(human_rate(job.rate), Style::default().fg(Color::Cyan)),
        Span::styled("   ↑ ", dim),
        Span::styled("0B/s", dim),
        Span::styled("   fetched ", dim),
        Span::styled(human_bytes(job.bytes), Style::default().fg(Color::Cyan)),
        Span::styled("   elapsed ", dim),
        Span::styled(human_secs(job.elapsed), Style::default().fg(Color::White)),
    ]);
    f.render_widget(
        Paragraph::new(stats),
        Rect::new(inner.x, inner.y + 2, inner.width, 1),
    );
}

fn draw_sidebar(f: &mut Frame, area: Rect, app: &mut App) {
    let dim = Style::default().fg(Color::DarkGray);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(" packages ", dim));
    let inner = block.inner(area);
    f.render_widget(block, area);

    app.rows_top = inner.y;
    app.rows_left = inner.x;
    app.rows_width = inner.width;

    // status glyph is 2 cols, plus the marker
    let name_w = inner.width.saturating_sub(6) as usize;

    for (i, job) in app.jobs.iter().enumerate() {
        let y = inner.y + i as u16;
        if y >= inner.y + inner.height {
            break;
        }

        let selected = app.selected == i;
        let mut name = job.name.clone();
        if name.chars().count() > name_w {
            name = name
                .chars()
                .take(name_w.saturating_sub(1))
                .collect::<String>()
                + "…";
        }

        let glyph = match job.stage {
            Stage::Done => Span::styled("✓", Style::default().fg(Color::Green)),
            Stage::Failed => Span::styled("✗", Style::default().fg(Color::Red)),
            Stage::Queued => Span::styled("·", dim),
            _ => Span::styled(
                SPINNER[app.frame % SPINNER.len()].to_string(),
                Style::default().fg(job.stage.color()),
            ),
        };

        let name_style = if selected {
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else if job.stage.finished() {
            dim
        } else {
            Style::default()
        };

        let line = Line::from(vec![
            Span::styled(if selected { "▸ " } else { "  " }, name_style),
            glyph,
            Span::raw(" "),
            Span::styled(format!("{:<w$}", name, w = name_w), name_style),
        ]);

        let row = Rect::new(inner.x, y, inner.width, 1);
        if selected {
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    " ".repeat(inner.width as usize),
                    Style::default().bg(Color::Rgb(40, 40, 48)),
                ))),
                row,
            );
        }
        f.render_widget(Paragraph::new(line), row);
    }
}

fn draw_log(f: &mut Frame, area: Rect, app: &mut App) {
    let selected = app.selected;
    let Some(job) = app.jobs.get_mut(selected) else {
        return;
    };

    let title = format!(
        " output — {} lines{} ",
        job.log.len(),
        if job.follow { "" } else { " [paused]" }
    );

    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(title, Style::default().fg(Color::DarkGray)));
    let inner = block.inner(area);

    let height = inner.height as usize;
    let max_scroll = job.log.len().saturating_sub(height) as u16;
    if job.follow || job.scroll > max_scroll {
        job.scroll = max_scroll;
    }

    let lines: Vec<Line> = job
        .log
        .iter()
        .skip(job.scroll as usize)
        .take(height)
        .map(|l| Line::from(Span::raw(l.clone())))
        .collect();

    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_footer(f: &mut Frame, area: Rect, app: &App) {
    let _ = app;
    f.render_widget(
        Paragraph::new(Span::styled(
            "↑↓/click select · pgup/pgdn scroll · end follow · ctrl-c abort",
            Style::default().fg(Color::DarkGray),
        )),
        area,
    );
}

/// Owns the terminal for the lifetime of one concurrent stage.
pub struct Ui {
    tx: UnboundedSender<Event>,
    task: JoinHandle<Vec<String>>,
}

impl Ui {
    /// Set up the alternate screen and spawn the render loop.
    ///
    /// Returns None when there is no terminal to draw on (piped output, CI,
    /// `--nointeractive`), so callers fall back to plain logging.
    pub fn start(title: String, jobs: Vec<(String, PathBuf)>) -> Option<Ui> {
        if jobs.is_empty() || !io::stdout().is_terminal() {
            return None;
        }

        // A pty with no window size (some CI runners, `script` without
        // stty) reports 0x0 and every frame comes out blank. Fall back to
        // the plain progress bar rather than draw nothing.
        let rows_needed = (jobs.len() as u16).max(6) + 4;
        match crossterm::terminal::size() {
            Ok((cols, rows)) if cols >= 60 && rows >= rows_needed => {}
            _ => return None,
        }

        let mut term = match setup() {
            Ok(t) => t,
            Err(_) => return None,
        };

        let (tx, rx) = unbounded_channel();

        let app = App {
            jobs: jobs.into_iter().map(|(n, d)| Job::new(n, d)).collect(),
            selected: 0,
            title,
            frame: 0,
            rows_top: 0,
            rows_left: 0,
            rows_width: 0,
            total_bytes: 0,
        };

        let task = tokio::spawn(async move {
            let summary = run(&mut term, app, rx).await;
            let _ = teardown(&mut term);
            summary.unwrap_or_default()
        });

        Some(Ui { tx, task })
    }

    pub fn handle(&self) -> Handle {
        Handle {
            tx: self.tx.clone(),
        }
    }

    /// Close the view and return the final per-job summary lines, for the
    /// caller to print now that the terminal is back to normal.
    pub async fn finish(self) -> Vec<String> {
        drop(self.tx);
        self.task.await.unwrap_or_default()
    }
}

type Term = Terminal<CrosstermBackend<Stdout>>;

fn setup() -> Result<Term> {
    enable_raw_mode()?;
    let mut out = io::stdout();
    execute!(out, EnterAlternateScreen, EnableMouseCapture)?;
    Ok(Terminal::new(CrosstermBackend::new(out))?)
}

fn teardown(term: &mut Term) -> Result<()> {
    disable_raw_mode()?;
    execute!(
        term.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    term.show_cursor()?;
    Ok(())
}

/// Render loop. Ends when every worker has reported in and the sender side
/// has been dropped.
async fn run(
    term: &mut Term,
    mut app: App,
    mut rx: UnboundedReceiver<Event>,
) -> Result<Vec<String>> {
    let mut input = EventStream::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_tick = Instant::now();
    let mut closed = false;

    loop {
        term.draw(|f| draw(f, &mut app))?;

        tokio::select! {
            event = rx.recv() => match event {
                Some(event) => app.apply(event),
                None => closed = true,
            },

            Some(Ok(event)) = input.next() => {
                if handle_input(&mut app, event) {
                    // ctrl-c in raw mode never becomes a signal, so the
                    // terminal has to be put back by hand before exiting.
                    let _ = teardown(term);
                    std::process::exit(130);
                }
            }

            _ = ticker.tick() => {
                let dt = last_tick.elapsed().as_secs_f64();
                last_tick = Instant::now();
                app.frame = app.frame.wrapping_add(1);
                app.poll_bytes(dt);
                app.tick_elapsed();
            }
        }

        if closed && rx.is_empty() {
            break;
        }
    }

    term.draw(|f| draw(f, &mut app))?;

    Ok(app
        .jobs
        .iter()
        .map(|j| {
            format!(
                "{} {} in {}",
                if j.stage == Stage::Failed {
                    "✗"
                } else {
                    "✓"
                },
                j.name,
                human_secs(j.elapsed)
            )
        })
        .collect())
}

/// Returns true when the user asked to abort.
fn handle_input(app: &mut App, event: TermEvent) -> bool {
    match event {
        TermEvent::Key(key) if key.kind == KeyEventKind::Press => match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return true,
            KeyCode::Up | KeyCode::Char('k') => {
                app.selected = app.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.selected = (app.selected + 1).min(app.jobs.len().saturating_sub(1));
            }
            KeyCode::PageUp => {
                if let Some(job) = app.jobs.get_mut(app.selected) {
                    job.follow = false;
                    job.scroll = job.scroll.saturating_sub(10);
                }
            }
            KeyCode::PageDown => {
                if let Some(job) = app.jobs.get_mut(app.selected) {
                    job.scroll = job.scroll.saturating_add(10);
                }
            }
            KeyCode::End => {
                if let Some(job) = app.jobs.get_mut(app.selected) {
                    job.follow = true;
                }
            }
            _ => {}
        },

        TermEvent::Mouse(mouse) => match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(i) = app.hit(mouse.column, mouse.row) {
                    app.select(i);
                }
            }
            MouseEventKind::ScrollUp => {
                if let Some(job) = app.jobs.get_mut(app.selected) {
                    job.follow = false;
                    job.scroll = job.scroll.saturating_sub(3);
                }
            }
            MouseEventKind::ScrollDown => {
                if let Some(job) = app.jobs.get_mut(app.selected) {
                    job.scroll = job.scroll.saturating_add(3);
                }
            }
            _ => {}
        },

        _ => {}
    }

    false
}
