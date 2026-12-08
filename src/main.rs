use anyhow::{Context, Result};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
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

// ---------------------------------------------------------------------------
// Terminal lifecycle
// ---------------------------------------------------------------------------

struct TerminalGuard;

impl TerminalGuard {
    fn new() -> Result<Self> {
        enable_raw_mode()?;
        let guard = Self;
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
        let _ = disable_raw_mode();
    }
}

// ---------------------------------------------------------------------------
// Core types
// ---------------------------------------------------------------------------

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

    fn short(self) -> &'static str {
        match self {
            Self::Off => "○",
            Self::All => "↻",
            Self::One => "①",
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

/// What the bottom input line is currently doing.
#[derive(Clone, PartialEq, Eq)]
enum InputMode {
    None,
    /// Adding a path (`a`)
    AddPath(String),
    /// Filtering the library (`/`)
    Filter(String),
}

struct Theme {
    accent: Color,
    muted: Color,
    playing: Color,
    selection_bg: Color,
    border: Color,
    background: Color,
    surface: Color,
    warn: Color,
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
                warn: Color::Reset,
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
                warn: Color::Rgb(255, 180, 80),
                no_color: false,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Application state
// ---------------------------------------------------------------------------

struct App {
    /// Canonicalized track paths. Indices into this vec are stable track IDs.
    tracks: Vec<PathBuf>,
    watched_folders: HashSet<PathBuf>,
    /// Ordered list of track IDs currently in the playback queue.
    queue: Vec<usize>,
    /// Selected index inside `queue`.
    selected: usize,
    /// Selected index inside the *filtered* library view.
    library_selected: usize,
    focused_pane: Pane,
    library_state: ListState,
    queue_state: ListState,
    show_help: bool,
    theme: Theme,
    /// Index into `queue` of the currently playing item.
    current: Option<usize>,
    sink: Option<Sink>,
    duration: Option<Duration>,
    volume: f32,
    muted: bool,
    /// Volume before mute, so we can restore it.
    volume_before_mute: f32,
    input: InputMode,
    message: String,
    message_until: Option<Instant>,
    shuffle: bool,
    repeat: Repeat,
    /// Track IDs already played in the current shuffle cycle.
    played: HashSet<usize>,
    /// Current library filter (lowercase). Empty = show everything.
    filter: String,
    /// Cached filtered library indices (into `tracks`).
    filtered_library: Vec<usize>,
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
            muted: false,
            volume_before_mute: 0.5,
            input: InputMode::None,
            message: "Press a to add files · / to search · ? for help".into(),
            message_until: None,
            shuffle: false,
            repeat: Repeat::Off,
            played: HashSet::new(),
            filter: String::new(),
            filtered_library: Vec::new(),
        }
    }

    fn set_message(&mut self, msg: impl Into<String>) {
        self.message = msg.into();
        self.message_until = Some(Instant::now() + Duration::from_secs(4));
    }

    fn effective_volume(&self) -> f32 {
        if self.muted {
            0.0
        } else {
            self.volume
        }
    }

    fn apply_volume(&self) {
        if let Some(sink) = &self.sink {
            sink.set_volume(self.effective_volume());
        }
    }

    fn rebuild_filter(&mut self) {
        let q = self.filter.to_ascii_lowercase();
        if q.is_empty() {
            self.filtered_library = (0..self.tracks.len()).collect();
        } else {
            self.filtered_library = self
                .tracks
                .iter()
                .enumerate()
                .filter(|(_, path)| {
                    let name = path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_ascii_lowercase();
                    let parent = path
                        .parent()
                        .map(|p| p.to_string_lossy().to_ascii_lowercase())
                        .unwrap_or_default();
                    name.contains(&q) || parent.contains(&q)
                })
                .map(|(i, _)| i)
                .collect();
        }
        if self.library_selected >= self.filtered_library.len() {
            self.library_selected = self.filtered_library.len().saturating_sub(1);
        }
    }

    fn display_name(path: &Path) -> String {
        let file = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        if let Some(parent) = path.parent().and_then(|p| p.file_name()) {
            let parent = parent.to_string_lossy();
            // Keep it compact: only show last folder component.
            if !parent.is_empty() && parent != "/" {
                return format!("{parent}/{file}");
            }
        }
        file.into_owned()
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

        self.rebuild_filter();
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
        sink.set_volume(self.effective_volume());
        sink.append(decoder);

        self.sink = Some(sink);
        self.current = Some(queue_pos);
        self.selected = queue_pos;
        // Keep library selection in sync when possible.
        if let Some(pos) = self.filtered_library.iter().position(|&id| id == track_id) {
            self.library_selected = pos;
        }
        self.duration = duration;
        self.played.insert(track_id);
        self.set_message("Playing");

        Ok(())
    }

    /// Try each candidate position at most once. Skip unreadable tracks.
    fn try_candidates(&mut self, candidates: Vec<usize>, handle: &OutputStreamHandle) {
        self.sink = None;
        self.current = None;
        self.duration = None;

        let mut failures = Vec::new();

        for pos in candidates {
            match self.start(pos, handle) {
                Ok(()) => {
                    if !failures.is_empty() {
                        self.set_message(format!(
                            "Skipped {} unreadable track(s)",
                            failures.len()
                        ));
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
            self.set_message("Queue finished");
        } else {
            self.set_message(format!("Could not play: {}", failures.join(" | ")));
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
                self.set_message("Already at the start of the queue");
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
            self.set_message(format!("Removed: {}", Self::display_name(&self.tracks[removed])));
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
        self.set_message("Queue cleared");
    }

    fn play_library_selection(&mut self, handle: &OutputStreamHandle) {
        let Some(&track_id) = self.filtered_library.get(self.library_selected) else {
            return;
        };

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
            self.set_message(format!("Seek not supported: {err}"));
        }
    }

    fn jump_to_current_in_library(&mut self) {
        let Some(pos) = self.current else {
            self.set_message("Nothing is playing");
            return;
        };
        let track_id = self.queue[pos];
        if let Some(idx) = self.filtered_library.iter().position(|&id| id == track_id) {
            self.library_selected = idx;
            self.focused_pane = Pane::Library;
            self.set_message("Jumped to current track in Library");
        } else {
            self.set_message("Current track not in filtered Library");
        }
    }

    fn toggle_mute(&mut self) {
        if self.muted {
            self.muted = false;
            self.volume = self.volume_before_mute;
            self.set_message(format!("Unmuted · {}%", (self.volume * 100.0).round() as u32));
        } else {
            self.volume_before_mute = self.volume;
            self.muted = true;
            self.set_message("Muted");
        }
        self.apply_volume();
    }

    fn finish_add_path(&mut self) {
        if let InputMode::AddPath(path_str) = std::mem::replace(&mut self.input, InputMode::None) {
            let path = PathBuf::from(path_str.trim());
            if path.as_os_str().is_empty() {
                self.set_message("Cancelled");
                return;
            }
            let is_folder = path.is_dir();
            match self.add_path(&path) {
                Ok(count) if is_folder => {
                    self.set_message(format!(
                        "Added {count} file(s) · folder will auto-update"
                    ));
                }
                Ok(count) => self.set_message(format!("Added {count} file(s)")),
                Err(err) => self.set_message(format!("Could not add: {err}")),
            }
        }
    }

    fn finish_filter(&mut self) {
        // Keep the filter text; just leave the input mode.
        if let InputMode::Filter(q) = std::mem::replace(&mut self.input, InputMode::None) {
            self.filter = q;
            self.rebuild_filter();
            let n = self.filtered_library.len();
            self.set_message(format!("Filter: {} match(es)", n));
        }
    }

    fn clear_filter(&mut self) {
        self.filter.clear();
        self.rebuild_filter();
        self.input = InputMode::None;
        self.set_message("Filter cleared");
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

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
    let total = duration.as_secs();
    let m = total / 60;
    let s = total % 60;
    if m >= 60 {
        format!("{}:{:02}:{:02}", m / 60, m % 60, s)
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn pane_block<'a>(title: String, focused: bool, theme: &Theme) -> Block<'a> {
    Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if focused {
            theme.accent
        } else {
            theme.border
        }))
        .style(Style::default().bg(theme.surface))
        .padding(Padding::horizontal(1))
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

// ---------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------

fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let theme = &app.theme;

    // Background
    frame.render_widget(
        Block::default().style(Style::default().bg(theme.background)),
        area,
    );

    let chunks = Layout::vertical([
        Constraint::Length(6), // now playing
        Constraint::Min(4),    // library + queue
        Constraint::Length(1), // status / input
        Constraint::Length(1), // key hints
    ])
    .split(area);

    // ----- Header / Now Playing -----
    let header = Block::default()
        .title(" r-mp3 ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.accent))
        .style(Style::default().bg(theme.surface))
        .padding(Padding::horizontal(1));
    let header_inner = header.inner(chunks[0]);
    frame.render_widget(header, chunks[0]);

    let header_rows = Layout::vertical([
        Constraint::Length(1),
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
        .map(App::display_name)
        .unwrap_or_else(|| "Nothing playing".into());

    let paused = app.sink.as_ref().map(Sink::is_paused).unwrap_or(false);
    let playback_icon = if paused {
        "⏸"
    } else if app.sink.is_some() {
        "▶"
    } else {
        "♪"
    };

    // Line 0: branding + volume
    let vol_pct = (app.volume * 100.0).round() as u32;
    let vol_label = if app.muted {
        format!("MUTED  (was {vol_pct}%)")
    } else {
        // Simple text bar
        let filled = (vol_pct / 10).min(10) as usize;
        let bar = "█".repeat(filled) + &"░".repeat(10 - filled);
        format!("VOL {bar} {vol_pct}%")
    };

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                "YOUR MUSIC, IN FLOW",
                Style::default()
                    .fg(theme.muted)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("   "),
            Span::styled(
                vol_label,
                Style::default().fg(if app.muted { theme.warn } else { theme.accent }),
            ),
        ])),
        header_rows[0],
    );

    // Line 1: track title
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                format!("{playback_icon} "),
                Style::default()
                    .fg(theme.playing)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                track_title,
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
        ])),
        header_rows[1],
    );

    // Line 2: progress gauge
    let position = app.sink.as_ref().map(Sink::get_pos);
    let (ratio, time_label) = position
        .zip(app.duration)
        .map(|(elapsed, duration)| {
            let ratio = if duration.is_zero() {
                0.0
            } else {
                (elapsed.as_secs_f64() / duration.as_secs_f64()).clamp(0.0, 1.0)
            };
            let remaining = duration.saturating_sub(elapsed);
            (
                ratio,
                format!(
                    "{} / {}  (−{})",
                    format_time(elapsed),
                    format_time(duration),
                    format_time(remaining)
                ),
            )
        })
        .unwrap_or((0.0, "--:-- / --:--".into()));

    frame.render_widget(
        Gauge::default()
            .ratio(ratio)
            .label(time_label)
            .gauge_style(Style::default().fg(theme.accent).bg(theme.border))
            .label_style(Style::default().fg(Color::White)),
        header_rows[2],
    );

    // Line 3: playback mode summary
    let mode_line = format!(
        "{}  ·  SHUFFLE {}  ·  REPEAT {} {}",
        if paused {
            "PAUSED"
        } else if app.sink.is_some() {
            "PLAYING"
        } else {
            "STOPPED"
        },
        if app.shuffle { "ON" } else { "OFF" },
        app.repeat.short(),
        app.repeat.label().to_uppercase()
    );
    frame.render_widget(
        Paragraph::new(mode_line).style(Style::default().fg(theme.muted)),
        header_rows[3],
    );

    // ----- Library + Queue panes -----
    let (library_area, queue_area) = if area.width >= 80 {
        let panes =
            Layout::horizontal([Constraint::Percentage(42), Constraint::Min(0)]).split(chunks[1]);
        (Some(panes[0]), Some(panes[1]))
    } else if app.focused_pane == Pane::Library {
        (Some(chunks[1]), None)
    } else {
        (None, Some(chunks[1]))
    };

    // Library
    if let Some(library_area) = library_area {
        let filter_hint = if app.filter.is_empty() {
            String::new()
        } else {
            format!("  “{}”", app.filter)
        };

        let title = if app.filter.is_empty() {
            format!(" Library · {} tracks ", app.tracks.len())
        } else {
            format!(
                " Library · {}/{}{}",
                app.filtered_library.len(),
                app.tracks.len(),
                filter_hint
            )
        };

        if app.filtered_library.is_empty() {
            let empty_msg = if app.tracks.is_empty() {
                "No tracks yet\nPress a to add audio files or folders"
            } else {
                "No matches for filter\nPress Esc or / to clear"
            };
            frame.render_widget(
                Paragraph::new(empty_msg)
                    .style(Style::default().fg(theme.muted))
                    .alignment(Alignment::Center)
                    .block(pane_block(
                        title,
                        app.focused_pane == Pane::Library,
                        theme,
                    )),
                library_area,
            );
        } else {
            let items: Vec<ListItem> = app
                .filtered_library
                .iter()
                .enumerate()
                .map(|(view_idx, &track_id)| {
                    let path = &app.tracks[track_id];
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
                        "  "
                    };
                    let name = App::display_name(path);
                    let style = if is_playing {
                        Style::default()
                            .fg(theme.playing)
                            .add_modifier(Modifier::ITALIC | Modifier::BOLD)
                    } else {
                        Style::default()
                    };
                    // Subtle numbering
                    let num = format!("{:3} ", view_idx + 1);
                    ListItem::new(Line::from(vec![
                        Span::styled(num, Style::default().fg(theme.muted)),
                        Span::styled(marker, style),
                        Span::styled(name, style),
                    ]))
                })
                .collect();

            app.library_state.select(Some(app.library_selected));

            let list = List::new(items)
                .block(pane_block(
                    title,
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
                .highlight_symbol("›");
            frame.render_stateful_widget(list, library_area, &mut app.library_state);
        }
    }

    // Queue
    if let Some(queue_area) = queue_area {
        let title = format!(" Queue · {} tracks ", app.queue.len());

        if app.queue.is_empty() {
            frame.render_widget(
                Paragraph::new("Queue is empty\nSelect a Library track and press Enter")
                    .style(Style::default().fg(theme.muted))
                    .alignment(Alignment::Center)
                    .block(pane_block(
                        title,
                        app.focused_pane == Pane::Queue,
                        theme,
                    )),
                queue_area,
            );
        } else {
            let items: Vec<ListItem> = app
                .queue
                .iter()
                .enumerate()
                .map(|(pos, &track_id)| {
                    let path = &app.tracks[track_id];
                    let is_playing = app.current == Some(pos);
                    let marker = if is_playing {
                        if paused {
                            "⏸ "
                        } else {
                            "▶ "
                        }
                    } else {
                        "  "
                    };
                    let name = App::display_name(path);
                    let style = if is_playing {
                        Style::default()
                            .fg(theme.playing)
                            .add_modifier(Modifier::ITALIC | Modifier::BOLD)
                    } else {
                        Style::default()
                    };
                    let num = format!("{:3} ", pos + 1);
                    ListItem::new(Line::from(vec![
                        Span::styled(num, Style::default().fg(theme.muted)),
                        Span::styled(marker, style),
                        Span::styled(name, style),
                    ]))
                })
                .collect();

            app.queue_state.select(Some(app.selected));

            let list = List::new(items)
                .block(pane_block(
                    title,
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
                .highlight_symbol("›");
            frame.render_stateful_widget(list, queue_area, &mut app.queue_state);
        }
    }

    // ----- Status / input line -----
    match &app.input {
        InputMode::AddPath(s) => {
            let prompt = format!(" Add path: {s}█");
            frame.render_widget(
                Paragraph::new(prompt).style(Style::default().fg(theme.accent).bg(theme.surface)),
                chunks[2],
            );
        }
        InputMode::Filter(s) => {
            let prompt = format!(" Filter library: {s}█  (Enter apply · Esc clear)");
            frame.render_widget(
                Paragraph::new(prompt).style(Style::default().fg(theme.accent).bg(theme.surface)),
                chunks[2],
            );
        }
        InputMode::None => {
            // Expire old messages
            if let Some(until) = app.message_until {
                if Instant::now() > until {
                    app.message = if app.filter.is_empty() {
                        "Press / to search · a to add · ? for help".into()
                    } else {
                        format!("Filter active: “{}” · Esc to clear", app.filter)
                    };
                    app.message_until = None;
                }
            }

            let status = format!(
                " {}  ·  {}",
                if paused {
                    "⏸ PAUSED"
                } else if app.sink.is_some() {
                    "▶ PLAYING"
                } else {
                    "■ STOPPED"
                },
                app.message
            );
            frame.render_widget(
                Paragraph::new(status)
                    .style(Style::default().fg(theme.muted).bg(theme.surface)),
                chunks[2],
            );
        }
    }

    // ----- Key hints footer -----
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" TAB", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled(" pane  ", Style::default().fg(theme.muted)),
            Span::styled("↑↓", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled(" nav  ", Style::default().fg(theme.muted)),
            Span::styled("⏎", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled(" play  ", Style::default().fg(theme.muted)),
            Span::styled("SPC", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled(" pause  ", Style::default().fg(theme.muted)),
            Span::styled("/", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled(" search  ", Style::default().fg(theme.muted)),
            Span::styled("?", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled(" help  ", Style::default().fg(theme.muted)),
            Span::styled("q", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled(" quit", Style::default().fg(theme.muted)),
        ]))
        .style(Style::default().bg(theme.background)),
        chunks[3],
    );

    // ----- Help overlay -----
    if app.show_help {
        let popup = centered_rect(72, 78, area);
        frame.render_widget(Clear, popup);
        frame.render_widget(
            Paragraph::new(
                "\
  PLAYBACK                          LIBRARY & QUEUE
  Space       Pause / resume        Tab         Switch pane
  Enter       Play selection        ↑ ↓ / j k   Move selection
  n / p       Next / previous       Home / End  First / last
  ← / →       Seek ±10 s            PgUp / PgDn Page up / down
  , / .       Seek ±30 s            g           Jump to current
  + / -       Volume up / down      < / >       Reorder queue item
  u           Mute / unmute         d           Remove from queue
  s           Toggle shuffle        m           Clear queue
  r           Cycle repeat mode

  FILES                             SEARCH
  a           Add file or folder    /           Filter library
              (folders auto-scan)   Enter       Apply filter
  Esc         Cancel input          Esc         Clear filter

  ?           Toggle this help      q           Quit
",
            )
            .alignment(Alignment::Left)
            .wrap(Wrap { trim: false })
            .style(Style::default().fg(Color::White))
            .block(
                Block::default()
                    .title(" Help · press ? or Esc to close ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(theme.accent))
                    .style(Style::default().bg(theme.surface))
                    .padding(Padding::uniform(1)),
            ),
            popup,
        );
    }
}

// ---------------------------------------------------------------------------
// Event loop
// ---------------------------------------------------------------------------

fn run(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    handle: &OutputStreamHandle,
) -> Result<()> {
    let mut next_folder_scan = Instant::now() + Duration::from_secs(2);

    loop {
        terminal.draw(|frame| draw(frame, app))?;

        // Periodic folder rescan
        if Instant::now() >= next_folder_scan {
            match app.refresh_watched_folders() {
                Ok(count) if count > 0 => {
                    app.set_message(format!("Found {count} new audio file(s)"));
                }
                Ok(_) => {}
                Err(err) => app.set_message(format!("Scan error: {err}")),
            }
            next_folder_scan = Instant::now() + Duration::from_secs(2);
        }

        // Auto-advance when track ends
        if app.sink.as_ref().map(Sink::empty).unwrap_or(false) {
            app.next(handle, true);
        }

        if !event::poll(Duration::from_millis(120))? {
            continue;
        }

        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }

        // Help takes priority
        if app.show_help {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('?')) {
                app.show_help = false;
            }
            continue;
        }

        // Input modes
        match &mut app.input {
            InputMode::AddPath(buf) | InputMode::Filter(buf) => {
                match key.code {
                    KeyCode::Esc => {
                        if matches!(app.input, InputMode::Filter(_)) {
                            app.clear_filter();
                        } else {
                            app.input = InputMode::None;
                            app.set_message("Cancelled");
                        }
                    }
                    KeyCode::Enter => {
                        if matches!(app.input, InputMode::AddPath(_)) {
                            app.finish_add_path();
                        } else {
                            app.finish_filter();
                        }
                    }
                    KeyCode::Backspace => {
                        buf.pop();
                    }
                    KeyCode::Char(ch) => {
                        buf.push(ch);
                    }
                    _ => {}
                }
                continue;
            }
            InputMode::None => {}
        }

        // Global keys
        match key.code {
            KeyCode::Char('q') => break,
            KeyCode::Char('?') => app.show_help = true,
            KeyCode::Tab => app.focused_pane = app.focused_pane.other(),
            KeyCode::Char('a') => app.input = InputMode::AddPath(String::new()),
            KeyCode::Char('/') => {
                app.focused_pane = Pane::Library;
                app.input = InputMode::Filter(app.filter.clone());
            }
            KeyCode::Char(' ') => {
                if let Some(sink) = &app.sink {
                    if sink.is_paused() {
                        sink.play();
                        app.set_message("Resumed");
                    } else {
                        sink.pause();
                        app.set_message("Paused");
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
            KeyCode::Char('d') => app.set_message("Focus the Queue to remove a track"),
            KeyCode::Char('m') => app.clear_queue(),
            KeyCode::Char('u') => app.toggle_mute(),
            KeyCode::Char('s') => {
                app.shuffle = !app.shuffle;
                app.played.clear();
                app.set_message(format!(
                    "Shuffle {}",
                    if app.shuffle { "enabled" } else { "disabled" }
                ));
            }
            KeyCode::Char('r') => {
                app.repeat = app.repeat.next();
                app.set_message(format!("Repeat: {}", app.repeat.label()));
            }
            KeyCode::Char('g') => app.jump_to_current_in_library(),
            KeyCode::Left => app.seek(-10),
            KeyCode::Right => app.seek(10),
            KeyCode::Char(',') => app.seek(-30),
            KeyCode::Char('.') => app.seek(30),
            KeyCode::Char('+') | KeyCode::Char('=') => {
                app.volume = (app.volume + 0.05).min(1.0);
                if app.muted {
                    app.muted = false;
                }
                app.apply_volume();
                app.set_message(format!("Volume {}%", (app.volume * 100.0).round() as u32));
            }
            KeyCode::Char('-') => {
                app.volume = (app.volume - 0.05).max(0.0);
                app.apply_volume();
                app.set_message(format!("Volume {}%", (app.volume * 100.0).round() as u32));
            }
            KeyCode::Char('<') if app.focused_pane == Pane::Queue => {
                app.move_selected(app.selected.saturating_sub(1));
            }
            KeyCode::Char('>') if app.focused_pane == Pane::Queue => {
                if !app.queue.is_empty() {
                    app.move_selected((app.selected + 1).min(app.queue.len() - 1));
                }
            }
            KeyCode::Char('<') | KeyCode::Char('>') => {
                app.set_message("Focus the Queue to reorder tracks");
            }
            KeyCode::Home => match app.focused_pane {
                Pane::Library => app.library_selected = 0,
                Pane::Queue => app.selected = 0,
            },
            KeyCode::End => match app.focused_pane {
                Pane::Library if !app.filtered_library.is_empty() => {
                    app.library_selected = app.filtered_library.len() - 1;
                }
                Pane::Queue if !app.queue.is_empty() => {
                    app.selected = app.queue.len() - 1;
                }
                _ => {}
            },
            KeyCode::PageUp => match app.focused_pane {
                Pane::Library => {
                    app.library_selected = app.library_selected.saturating_sub(10);
                }
                Pane::Queue => {
                    app.selected = app.selected.saturating_sub(10);
                }
            },
            KeyCode::PageDown => match app.focused_pane {
                Pane::Library if !app.filtered_library.is_empty() => {
                    app.library_selected =
                        (app.library_selected + 10).min(app.filtered_library.len() - 1);
                }
                Pane::Queue if !app.queue.is_empty() => {
                    app.selected = (app.selected + 10).min(app.queue.len() - 1);
                }
                _ => {}
            },
            KeyCode::Up | KeyCode::Char('k') => match app.focused_pane {
                Pane::Library => {
                    app.library_selected = app.library_selected.saturating_sub(1);
                }
                Pane::Queue => app.selected = app.selected.saturating_sub(1),
            },
            KeyCode::Down | KeyCode::Char('j') => match app.focused_pane {
                Pane::Library if !app.filtered_library.is_empty() => {
                    app.library_selected =
                        (app.library_selected + 1).min(app.filtered_library.len() - 1);
                }
                Pane::Queue if !app.queue.is_empty() => {
                    app.selected = (app.selected + 1).min(app.queue.len() - 1);
                }
                _ => {}
            },
            KeyCode::Enter => match app.focused_pane {
                Pane::Library => app.play_library_selection(handle),
                Pane::Queue if !app.queue.is_empty() => {
                    app.try_candidates(vec![app.selected], handle);
                }
                Pane::Queue => {}
            },
            // Ctrl+C also quits cleanly
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break,
            _ => {}
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn main() -> Result<()> {
    let (_stream, stream_handle) =
        OutputStream::try_default().context("Could not open an audio output device")?;

    let mut app = App::new();
    for arg in env::args().skip(1) {
        let path = Path::new(&arg);
        match app.add_path(path) {
            Ok(count) if path.is_dir() => {
                app.set_message(format!(
                    "Loaded {count} file(s) · folder will auto-update"
                ));
            }
            Ok(count) => app.set_message(format!("Loaded {count} file(s)")),
            Err(err) => app.set_message(format!("Could not load {arg}: {err}")),
        }
    }

    // Guard must outlive the terminal so cleanup order is correct.
    let _terminal_guard = TerminalGuard::new()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    run(&mut terminal, &mut app, &stream_handle)
}
