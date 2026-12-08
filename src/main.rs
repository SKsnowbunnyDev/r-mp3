use anyhow::{Context, Result};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{
        disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
    },
};
use rand::seq::SliceRandom;
use ratatui::{
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Gauge, List, ListItem, ListState, Padding, Paragraph, Wrap},
    Frame, Terminal,
};
use rodio::{Decoder, OutputStream, OutputStreamHandle, Sink, Source};
use std::{
    collections::HashSet,
    env,
    fs::File,
    io::{self, BufReader},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use walkdir::WalkDir;

struct TerminalGuard;

impl TerminalGuard {
    fn new() -> Result<Self> {
        enable_raw_mode()?;
        let guard = Self;

        // If entering the alternate screen fails, `guard` still restores raw mode.
        execute!(io::stdout(), EnterAlternateScreen)?;

        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
        let _ = disable_raw_mode();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Repeat {
    Off,
    All,
    One,
}

impl Repeat {
    fn next(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::All => "All",
            Self::One => "One",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pane {
    Library,
    Queue,
}

impl Pane {
    fn other(self) -> Self {
        match self {
            Self::Library => Self::Queue,
            Self::Queue => Self::Library,
        }
    }
}

struct Theme {
    accent: Color,
    muted: Color,
    playing: Color,
    selection_bg: Color,
    border: Color,
    background: Color,
    surface: Color,
    no_color: bool,
}

impl Theme {
    fn from_environment() -> Self {
        let no_color = env::var_os("NO_COLOR").is_some()
            || env::var("TERM").map_or(false, |term| term == "dumb");

        if no_color {
            Self {
                accent: Color::Reset,
                muted: Color::Reset,
                playing: Color::Reset,
                selection_bg: Color::Reset,
                border: Color::Reset,
                background: Color::Reset,
                surface: Color::Reset,
                no_color: true,
            }
        } else {
            Self {
                accent: Color::Rgb(105, 190, 255),
                muted: Color::Rgb(145, 158, 178),
                playing: Color::Rgb(105, 220, 170),
                selection_bg: Color::Rgb(35, 57, 79),
                border: Color::Rgb(51, 63, 79),
                background: Color::Rgb(13, 17, 23),
                surface: Color::Rgb(22, 28, 37),
                no_color: false,
            }
        }
    }
}

struct App {
    // Track paths are canonicalized and track IDs remain stable as the queue changes.
    tracks: Vec<PathBuf>,
    watched_folders: HashSet<PathBuf>,
    queue: Vec<usize>,
    selected: usize,
    library_selected: usize,
    focused_pane: Pane,
    library_state: ListState,
    queue_state: ListState,
    show_help: bool,
    theme: Theme,
    current: Option<usize>,
    sink: Option<Sink>,
    duration: Option<Duration>,
    volume: f32,
    input: Option<String>,
    message: String,
    shuffle: bool,
    repeat: Repeat,
    played: HashSet<usize>,
}

impl App {
    fn new() -> Self {
        Self {
            tracks: Vec::new(),
            watched_folders: HashSet::new(),
            queue: Vec::new(),
            selected: 0,
            library_selected: 0,
            focused_pane: Pane::Queue,
            library_state: ListState::default(),
            queue_state: ListState::default(),
            show_help: false,
            theme: Theme::from_environment(),
            current: None,
            sink: None,
            duration: None,
            volume: 0.5,
            input: None,
            message: "Press a to add an audio file or folder.".into(),
            shuffle: false,
            repeat: Repeat::Off,
            played: HashSet::new(),
        }
    }

    fn add_path(&mut self, path: &Path) -> Result<usize> {
        if !path.exists() {
            anyhow::bail!("Path does not exist: {}", path.display());
        }

        let files = if path.is_file() {
            if is_supported_audio(path) {
                vec![path.canonicalize()?]
            } else {
                Vec::new()
            }
        } else {
            let folder = path.canonicalize()?;
            self.watched_folders.insert(folder.clone());
            audio_files_in_folder(&folder)?
        };

        Ok(self.add_files(files))
    }

    fn add_files(&mut self, mut files: Vec<PathBuf>) -> usize {
        files.sort();
        files.dedup();

        let mut added = 0;
        for file in files {
            if self.tracks.iter().any(|existing| existing == &file) {
                continue;
            }

            self.tracks.push(file);
            self.queue.push(self.tracks.len() - 1);
            added += 1;
        }

        if !self.queue.is_empty() && self.selected >= self.queue.len() {
            self.selected = self.queue.len() - 1;
        }

        added
    }

    fn refresh_watched_folders(&mut self) -> Result<usize> {
        let mut files = Vec::new();
        for folder in &self.watched_folders {
            files.extend(audio_files_in_folder(folder)?);
        }
        Ok(self.add_files(files))
    }

    fn start(&mut self, queue_pos: usize, handle: &OutputStreamHandle) -> Result<()> {
        let track_id = *self.queue.get(queue_pos).context("Queue is empty")?;
        let path = self.tracks[track_id].clone();

        let file = File::open(&path).with_context(|| format!("Opening {}", path.display()))?;
        let decoder = Decoder::new(BufReader::new(file))
            .with_context(|| format!("Decoding {}", path.display()))?;
        let duration = decoder.total_duration();

        let sink = Sink::try_new(handle)?;
        sink.set_volume(self.volume);
        sink.append(decoder);

        self.sink = Some(sink);
        self.current = Some(queue_pos);
        self.selected = queue_pos;
        self.library_selected = track_id;
        self.duration = duration;
        self.played.insert(track_id);
        self.message = "Playing.".into();

        Ok(())
    }

    // Attempts each candidate at most once. A corrupt or unreadable track is reported,
    // then playback continues with the next candidate instead of exiting the app.
    fn try_candidates(&mut self, candidates: Vec<usize>, handle: &OutputStreamHandle) {
        self.sink = None;
        self.current = None;
        self.duration = None;

        let mut failures = Vec::new();

        for pos in candidates {
            match self.start(pos, handle) {
                Ok(()) => {
                    if !failures.is_empty() {
                        self.message = format!(
                            "Skipped {} unreadable track(s). {}",
                            failures.len(),
                            self.message
                        );
                    }
                    return;
                }
                Err(err) => {
                    let track_id = self.queue[pos];
                    failures.push(format!(
                        "{}: {err}",
                        self.tracks[track_id].display()
                    ));
                }
            }
        }

        if failures.is_empty() {
            self.message = "Queue finished.".into();
        } else {
            self.message = format!("Could not play: {}", failures.join(" | "));
        }
    }

    fn next(&mut self, handle: &OutputStreamHandle, automatic: bool) {
        if self.queue.is_empty() {
            return;
        }

        if automatic && self.repeat == Repeat::One {
            if let Some(current) = self.current {
                self.try_candidates(vec![current], handle);
                return;
            }
        }

        let candidates = if self.shuffle {
            let mut ids: Vec<usize> = self
                .queue
                .iter()
                .copied()
                .filter(|track_id| !self.played.contains(track_id))
                .collect();

            if ids.is_empty() && self.repeat == Repeat::All {
                self.played.clear();
                ids = self.queue.clone();
            }

            ids.shuffle(&mut rand::thread_rng());
            ids.into_iter()
                .filter_map(|id| self.queue.iter().position(|queued| *queued == id))
                .collect()
        } else {
            let start = self.current.map_or(self.selected, |pos| pos + 1);
            let mut positions: Vec<usize> = (start..self.queue.len()).collect();

            if self.repeat == Repeat::All && start > 0 {
                positions.extend(0..start.min(self.queue.len()));
            }

            positions
        };

        self.try_candidates(candidates, handle);
    }

    fn previous(&mut self, handle: &OutputStreamHandle) {
        if self.queue.is_empty() {
            return;
        }

        let pos = match self.current {
            Some(pos) if pos > 0 => pos - 1,
            Some(_) if self.repeat == Repeat::All => self.queue.len() - 1,
            Some(_) => {
                self.message = "Already at the start of the queue.".into();
                return;
            }
            None => self.selected.saturating_sub(1),
        };

        self.try_candidates((0..=pos).rev().collect(), handle);
    }

    fn remove_selected(&mut self) {
        if self.selected >= self.queue.len() {
            return;
        }

        let removed = self.queue.remove(self.selected);
        self.played.remove(&removed);

        if self.current == Some(self.selected) {
            self.sink = None;
            self.current = None;
            self.duration = None;
            self.message = format!("Removed: {}", self.tracks[removed].display());
        } else if let Some(current) = self.current {
            if current > self.selected {
                self.current = Some(current - 1);
            }
        }

        self.selected = if self.queue.is_empty() {
            0
        } else {
            self.selected.min(self.queue.len() - 1)
        };
    }

    fn move_selected(&mut self, new_pos: usize) {
        if self.selected >= self.queue.len() || new_pos >= self.queue.len() {
            return;
        }

        let current_track = self.current.map(|pos| self.queue[pos]);
        let track = self.queue.remove(self.selected);
        self.queue.insert(new_pos, track);
        self.selected = new_pos;
        self.current = current_track.and_then(|id| self.queue.iter().position(|item| *item == id));
    }

    fn clear_queue(&mut self) {
        self.sink = None;
        self.queue.clear();
        self.played.clear();
        self.selected = 0;
        self.current = None;
        self.duration = None;
        self.message = "Queue cleared.".into();
    }

    fn play_library_selection(&mut self, handle: &OutputStreamHandle) {
        let track_id = self.library_selected;
        if track_id >= self.tracks.len() {
            return;
        }

        let queue_pos = if let Some(pos) = self.queue.iter().position(|queued| *queued == track_id)
        {
            pos
        } else {
            self.queue.push(track_id);
            self.queue.len() - 1
        };

        self.selected = queue_pos;
        self.try_candidates(vec![queue_pos], handle);
    }

    fn seek(&mut self, amount: i64) {
        let Some(sink) = &self.sink else {
            return;
        };

        let current = sink.get_pos();
        let target = if amount.is_negative() {
            current.saturating_sub(Duration::from_secs(amount.unsigned_abs()))
        } else {
            current.saturating_add(Duration::from_secs(amount as u64))
        };

        let target = self.duration.map_or(target, |duration| target.min(duration));

        if let Err(err) = sink.try_seek(target) {
            self.message = format!("Seeking is not supported for this track: {err}");
        }
    }

    fn add_input_path(&mut self) {
        let path = PathBuf::from(self.input.take().unwrap_or_default());
        let is_folder = path.is_dir();
        match self.add_path(&path) {
            Ok(count) if is_folder => {
                self.message =
                    format!("Added {count} audio file(s); folder will update automatically.")
            }
            Ok(count) => self.message = format!("Added {count} audio file(s)."),
            Err(err) => self.message = format!("Could not add path: {err}"),
        }
    }
}

fn is_supported_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "mp3" | "wav" | "flac" | "ogg" | "oga" | "opus"
            )
        })
        .unwrap_or(false)
}

fn audio_files_in_folder(folder: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in WalkDir::new(folder) {
        let entry = entry.with_context(|| format!("Scanning {}", folder.display()))?;
        if entry.file_type().is_file() && is_supported_audio(entry.path()) {
            files.push(
                entry
                    .path()
                    .canonicalize()
                    .with_context(|| format!("Resolving {}", entry.path().display()))?,
            );
        }
    }
    Ok(files)
}

fn format_time(duration: Duration) -> String {
    let seconds = duration.as_secs();
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

fn pane_block<'a>(title: String, focused: bool, theme: &Theme) -> Block<'a> {
    Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if focused { theme.accent } else { theme.border }))
        .style(Style::default().bg(theme.surface))
        .padding(Padding::horizontal(1))
}

fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    frame.render_widget(
        Block::default().style(Style::default().bg(app.theme.background)),
        area,
    );
    let chunks = Layout::vertical([
        Constraint::Length(5),
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(area);

    let theme = &app.theme;
    let header = Block::default()
        .title(" r-mp3  /  NOW PLAYING ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.accent))
        .style(Style::default().bg(theme.surface))
        .padding(Padding::horizontal(1));
    let header_inner = header.inner(chunks[0]);
    frame.render_widget(header, chunks[0]);

    let header_rows =
        Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(header_inner);
    let current_track = app
        .current
        .and_then(|pos| app.queue.get(pos))
        .and_then(|track_id| app.tracks.get(*track_id));
    let track_title = current_track
        .map(|path| {
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_else(|| "Nothing playing".into());
    let paused = app.sink.as_ref().map(Sink::is_paused).unwrap_or(false);
    let playback_icon = if paused {
        "⏸ "
    } else if app.sink.is_some() {
        "▶ "
    } else {
        "♪ "
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                "YOUR MUSIC, IN FLOW",
                Style::default()
                    .fg(theme.muted)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("   VOL {}%", (app.volume * 100.0).round() as u32),
                Style::default().fg(theme.accent),
            ),
        ])),
        header_rows[0],
    );
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                playback_icon,
                Style::default()
                    .fg(theme.playing)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(track_title, Style::default().add_modifier(Modifier::BOLD)),
        ])),
        header_rows[1],
    );

    let position = app.sink.as_ref().map(Sink::get_pos);
    let progress = position
        .zip(app.duration)
        .map(|(elapsed, duration)| {
            let ratio = if duration.is_zero() {
                0.0
            } else {
                (elapsed.as_secs_f64() / duration.as_secs_f64()).clamp(0.0, 1.0)
            };
            (
                ratio,
                format!("{} / {}", format_time(elapsed), format_time(duration)),
            )
        })
        .unwrap_or((0.0, "--:-- / --:--".into()));
    frame.render_widget(
        Gauge::default()
            .ratio(progress.0)
            .label(progress.1)
            .gauge_style(Style::default().fg(theme.accent).bg(theme.border)),
        header_rows[2],
    );

    let (library_area, queue_area) = if area.width >= 80 {
        let panes =
            Layout::horizontal([Constraint::Percentage(38), Constraint::Min(0)]).split(chunks[1]);
        (Some(panes[0]), Some(panes[1]))
    } else if app.focused_pane == Pane::Library {
        (Some(chunks[1]), None)
    } else {
        (None, Some(chunks[1]))
    };

    if let Some(library_area) = library_area {
        let library_items: Vec<ListItem> = app
            .tracks
            .iter()
            .enumerate()
            .map(|(track_id, path)| {
                let is_playing = app
                    .current
                    .and_then(|pos| app.queue.get(pos))
                    .map(|queued| *queued == track_id)
                    .unwrap_or(false);
                let marker = if is_playing {
                    if paused {
                        "⏸ "
                    } else {
                        "▶ "
                    }
                } else {
                    "♪ "
                };
                let name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let style = if is_playing {
                    Style::default()
                        .fg(theme.playing)
                        .add_modifier(Modifier::ITALIC)
                } else {
                    Style::default()
                };
                ListItem::new(Line::from(vec![
                    Span::styled(marker, style),
                    Span::styled(name, style),
                ]))
            })
            .collect();

        app.library_state.select(if app.tracks.is_empty() {
            None
        } else {
            Some(app.library_selected)
        });
        if library_items.is_empty() {
            frame.render_widget(
                Paragraph::new("No tracks yet\nPress a to add audio")
                    .style(Style::default().fg(theme.muted))
                    .alignment(Alignment::Center)
                    .block(pane_block(
                        " Library · 0 tracks ".into(),
                        app.focused_pane == Pane::Library,
                        theme,
                    )),
                library_area,
            );
        } else {
            let list = List::new(library_items)
                .block(pane_block(
                    format!(" Library · {} tracks ", app.tracks.len()),
                    app.focused_pane == Pane::Library,
                    theme,
                ))
                .highlight_style(if theme.no_color {
                    Style::default().add_modifier(Modifier::REVERSED)
                } else {
                    Style::default()
                        .bg(theme.selection_bg)
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD)
                })
                .highlight_symbol("› ");
            frame.render_stateful_widget(list, library_area, &mut app.library_state);
        }
    }

    if let Some(queue_area) = queue_area {
        let queue_items: Vec<ListItem> = app
            .queue
            .iter()
            .enumerate()
            .map(|(pos, track_id)| {
                let path = &app.tracks[*track_id];
                let is_playing = app.current == Some(pos);
                let marker = if is_playing {
                    if paused {
                        "⏸ "
                    } else {
                        "▶ "
                    }
                } else {
                    "♪ "
                };
                let name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let style = if is_playing {
                    Style::default()
                        .fg(theme.playing)
                        .add_modifier(Modifier::ITALIC)
                } else {
                    Style::default()
                };
                ListItem::new(Line::from(vec![
                    Span::styled(marker, style),
                    Span::styled(name, style),
                ]))
            })
            .collect();

        app.queue_state.select(if app.queue.is_empty() {
            None
        } else {
            Some(app.selected)
        });
        if queue_items.is_empty() {
            frame.render_widget(
                Paragraph::new("Queue is empty\nSelect a Library track and press Enter")
                    .style(Style::default().fg(theme.muted))
                    .alignment(Alignment::Center)
                    .block(pane_block(
                        " Queue · 0 tracks ".into(),
                        app.focused_pane == Pane::Queue,
                        theme,
                    )),
                queue_area,
            );
        } else {
            let list = List::new(queue_items)
                .block(pane_block(
                    format!(" Queue · {} tracks ", app.queue.len()),
                    app.focused_pane == Pane::Queue,
                    theme,
                ))
                .highlight_style(if theme.no_color {
                    Style::default().add_modifier(Modifier::REVERSED)
                } else {
                    Style::default()
                        .bg(theme.selection_bg)
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD)
                })
                .highlight_symbol("› ");
            frame.render_stateful_widget(list, queue_area, &mut app.queue_state);
        }
    }

    if let Some(input) = &app.input {
        let prompt = format!("Add path: {input}_");
        frame.render_widget(Paragraph::new(prompt), chunks[2]);
        if chunks[2].width > 0 {
            let input_width = input.chars().count().min(u16::MAX as usize) as u16;
            let cursor_x = chunks[2]
                .x
                .saturating_add(10)
                .saturating_add(input_width)
                .min(chunks[2].x + chunks[2].width - 1);
            frame.set_cursor_position((cursor_x, chunks[2].y));
        }
    } else {
        let status = format!(
            "{}  ·  SHUFFLE {}  ·  REPEAT {}  ·  {}",
            if paused {
                "⏸ PAUSED"
            } else if app.sink.is_some() {
                "▶ PLAYING"
            } else {
                "■ STOPPED"
            },
            if app.shuffle { "ON" } else { "OFF" },
            app.repeat.label().to_uppercase(),
            app.message
        );
        frame.render_widget(
            Paragraph::new(status)
                .style(Style::default().fg(theme.muted).bg(theme.surface)),
            chunks[2],
        );
    }

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" TAB ", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled("switch pane   ", Style::default().fg(theme.muted)),
            Span::styled("↑↓ ", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled("navigate   ", Style::default().fg(theme.muted)),
            Span::styled("ENTER ", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled("play   ", Style::default().fg(theme.muted)),
            Span::styled("SPACE ", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled("pause   ", Style::default().fg(theme.muted)),
            Span::styled("? ", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled("help   ", Style::default().fg(theme.muted)),
            Span::styled("Q ", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled("quit", Style::default().fg(theme.muted)),
        ]))
        .style(Style::default().bg(theme.background)),
        chunks[3],
    );

    if app.show_help {
        let popup = centered_rect(60, 70, area);
        frame.render_widget(Clear, popup);
        frame.render_widget(
            Paragraph::new(
                "Controls\n\
                 ↑/↓ or j/k   Select a track\n\
                 Tab          Switch Library/Queue focus\n\
                 Enter        Play selected / add Library track\n\
                 Space        Pause or resume\n\
                 ←/→          Seek 10 seconds\n\
                 n / p        Next / previous track\n\
                 s / r        Toggle shuffle / repeat mode\n\
                 a            Add an audio file or folder\n\
                 Added folders are scanned for new audio automatically\n\
                 d / m        Remove selected / clear queue\n\
                 < / >        Move selected Queue track\n\
                 + / -        Adjust volume\n\
                 ? / Esc      Close this help",
            )
            .alignment(Alignment::Left)
            .wrap(Wrap { trim: true })
            .block(
                Block::default()
                    .title(" Help ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(theme.accent)),
            ),
            popup,
        );
    }
}

fn centered_rect(width_percent: u16, height_percent: u16, area: Rect) -> Rect {
    let vertical = Layout::vertical([
        Constraint::Percentage((100 - height_percent) / 2),
        Constraint::Percentage(height_percent),
        Constraint::Percentage((100 - height_percent) / 2),
    ])
    .split(area);
    Layout::horizontal([
        Constraint::Percentage((100 - width_percent) / 2),
        Constraint::Percentage(width_percent),
        Constraint::Percentage((100 - width_percent) / 2),
    ])
    .split(vertical[1])[1]
}

fn run(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    handle: &OutputStreamHandle,
) -> Result<()> {
    let mut next_folder_scan = Instant::now() + Duration::from_secs(2);
    loop {
        terminal.draw(|frame| draw(frame, app))?;

        if Instant::now() >= next_folder_scan {
            match app.refresh_watched_folders() {
                Ok(count) if count > 0 => {
                    app.message = format!("Found {count} new audio file(s) in watched folders.");
                }
                Ok(_) => {}
                Err(err) => app.message = format!("Could not scan watched folder: {err}"),
            }
            next_folder_scan = Instant::now() + Duration::from_secs(2);
        }

        if app.sink.as_ref().map(Sink::empty).unwrap_or(false) {
            app.next(handle, true);
        }

        if !event::poll(Duration::from_millis(150))? {
            continue;
        }

        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }

        if app.show_help {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('?')) {
                app.show_help = false;
            }
            continue;
        }

        if app.input.is_some() {
            match key.code {
                KeyCode::Esc => app.input = None,
                KeyCode::Enter => app.add_input_path(),
                KeyCode::Backspace => {
                    if let Some(input) = &mut app.input {
                        input.pop();
                    }
                }
                KeyCode::Char(ch) => {
                    if let Some(input) = &mut app.input {
                        input.push(ch);
                    }
                }
                _ => {}
            }
            continue;
        }

        match key.code {
            KeyCode::Char('q') => break,
            KeyCode::Char('?') => app.show_help = true,
            KeyCode::Tab => app.focused_pane = app.focused_pane.other(),
            KeyCode::Char('a') => app.input = Some(String::new()),
            KeyCode::Char(' ') => {
                if let Some(sink) = &app.sink {
                    if sink.is_paused() {
                        sink.play();
                        app.message = "Resumed.".into();
                    } else {
                        sink.pause();
                        app.message = "Paused.".into();
                    }
                } else if app.focused_pane == Pane::Library {
                    app.play_library_selection(handle);
                } else if !app.queue.is_empty() {
                    app.try_candidates(vec![app.selected], handle);
                }
            }
            KeyCode::Char('n') => app.next(handle, false),
            KeyCode::Char('p') => app.previous(handle),
            KeyCode::Char('d') if app.focused_pane == Pane::Queue => app.remove_selected(),
            KeyCode::Char('d') => app.message = "Focus the Queue to remove a track.".into(),
            KeyCode::Char('m') => app.clear_queue(),
            KeyCode::Char('s') => {
                app.shuffle = !app.shuffle;
                app.played.clear();
                app.message = format!("Shuffle {}.", if app.shuffle { "enabled" } else { "disabled" });
            }
            KeyCode::Char('r') => {
                app.repeat = app.repeat.next();
                app.message = format!("Repeat: {}.", app.repeat.label());
            }
            KeyCode::Left => app.seek(-10),
            KeyCode::Right => app.seek(10),
            KeyCode::Char('+') | KeyCode::Char('=') => {
                app.volume = (app.volume + 0.05).min(1.0);
                if let Some(sink) = &app.sink {
                    sink.set_volume(app.volume);
                }
            }
            KeyCode::Char('-') => {
                app.volume = (app.volume - 0.05).max(0.0);
                if let Some(sink) = &app.sink {
                    sink.set_volume(app.volume);
                }
            }
            KeyCode::Char('<') if app.focused_pane == Pane::Queue => {
                app.move_selected(app.selected.saturating_sub(1))
            }
            KeyCode::Char('>') if app.focused_pane == Pane::Queue => {
                if !app.queue.is_empty() {
                    app.move_selected((app.selected + 1).min(app.queue.len() - 1));
                }
            }
            KeyCode::Char('<') | KeyCode::Char('>') => {
                app.message = "Focus the Queue to reorder tracks.".into()
            }
            KeyCode::Up | KeyCode::Char('k') => match app.focused_pane {
                Pane::Library => {
                    app.library_selected = app.library_selected.saturating_sub(1);
                }
                Pane::Queue => app.selected = app.selected.saturating_sub(1),
            },
            KeyCode::Down | KeyCode::Char('j') => match app.focused_pane {
                Pane::Library if !app.tracks.is_empty() => {
                    app.library_selected = (app.library_selected + 1).min(app.tracks.len() - 1);
                }
                Pane::Queue if !app.queue.is_empty() => {
                    app.selected = (app.selected + 1).min(app.queue.len() - 1);
                }
                _ => {}
            },
            KeyCode::Enter => match app.focused_pane {
                Pane::Library => app.play_library_selection(handle),
                Pane::Queue if !app.queue.is_empty() => {
                    app.try_candidates(vec![app.selected], handle)
                }
                Pane::Queue => {}
            },
            _ => {}
        }
    }

    Ok(())
}

fn main() -> Result<()> {
    let (_stream, stream_handle) =
        OutputStream::try_default().context("Could not open an audio output device")?;

    let mut app = App::new();
    for arg in env::args().skip(1) {
        let path = Path::new(&arg);
        match app.add_path(Path::new(&arg)) {
            Ok(count) if path.is_dir() => {
                app.message =
                    format!("Loaded {count} audio file(s); folder will update automatically.")
            }
            Ok(count) => app.message = format!("Loaded {count} audio file(s)."),
            Err(err) => app.message = format!("Could not load {arg}: {err}"),
        }
    }

    // Declared before the terminal so it is dropped after the terminal on return or error.
    let _terminal_guard = TerminalGuard::new()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    run(&mut terminal, &mut app, &stream_handle)
}