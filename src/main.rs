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
use rodio::{Decoder, OutputStream, OutputStreamHandle, Sink, Source, source::SeekError};
use std::{
    collections::HashSet,
    env,
    fs::File,
    io::{self, BufReader},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use walkdir::WalkDir;

// ---------------------------------------------------------------------------
// Real-time waveform capture
// ---------------------------------------------------------------------------

/// Number of amplitude bins kept in the rolling buffer.
const WAVEFORM_BINS: usize = 512;

/// Shared state written by the audio thread (via Source iterator) and
/// read by the UI thread each frame.
struct WaveformState {
    /// Rolling peak amplitudes in chronological order (ring buffer).
    bins: Vec<f32>,
    /// Next write index.
    write_pos: usize,
    /// Peak within the current accumulation window.
    peak: f32,
    /// Samples collected toward the next bin.
    count: usize,
    /// How many interleaved samples form one display bin.
    samples_per_bin: usize,
}

impl WaveformState {
    fn new() -> Self {
        Self {
            bins: vec![0.0; WAVEFORM_BINS],
            write_pos: 0,
            peak: 0.0,
            count: 0,
            // ~512 samples ≈ 11 ms at 44.1 kHz mono; stereo is handled by
            // only tracking every sample (still fine for visual rate).
            samples_per_bin: 400,
        }
    }

    fn clear(&mut self) {
        self.bins.fill(0.0);
        self.write_pos = 0;
        self.peak = 0.0;
        self.count = 0;
    }

    fn configure_rate(&mut self, sample_rate: u32, channels: u16) {
        // Target roughly 60–90 bins per second of audio so the display
        // scrolls at a readable speed.
        let ch = channels.max(1) as u32;
        let per_sec = sample_rate.saturating_mul(ch);
        self.samples_per_bin = (per_sec / 70).max(64) as usize;
    }

    fn push_sample(&mut self, sample: f32) {
        let a = sample.abs();
        if a > self.peak {
            self.peak = a;
        }
        self.count += 1;
        if self.count >= self.samples_per_bin {
            self.bins[self.write_pos] = self.peak.min(1.0);
            self.write_pos = (self.write_pos + 1) % self.bins.len();
            self.peak = 0.0;
            self.count = 0;
        }
    }

    /// Return the most recent `width` bins in chronological order (oldest→newest).
    fn snapshot(&self, width: usize) -> Vec<f32> {
        let n = self.bins.len();
        let width = width.min(n).max(1);
        let mut out = Vec::with_capacity(width);
        // Start from write_pos (oldest after wrap) and walk forward.
        let start = self.write_pos;
        // We want the last `width` written values.
        let origin = (start + n - width) % n;
        for i in 0..width {
            out.push(self.bins[(origin + i) % n]);
        }
        out
    }
}

/// Wraps any rodio `Source` and records amplitude peaks into shared state
/// without altering the audio stream. Uses `i16` so we can wrap `Decoder`
/// directly and preserve seeking.
struct VisualizerSource<S> {
    inner: S,
    state: Arc<Mutex<WaveformState>>,
}

impl<S> VisualizerSource<S>
where
    S: Source<Item = i16>,
{
    fn new(inner: S, state: Arc<Mutex<WaveformState>>) -> Self {
        if let Ok(mut st) = state.lock() {
            st.clear();
            st.configure_rate(inner.sample_rate(), inner.channels());
        }
        Self { inner, state }
    }
}

impl<S> Iterator for VisualizerSource<S>
where
    S: Iterator<Item = i16>,
{
    type Item = i16;

    fn next(&mut self) -> Option<Self::Item> {
        let sample = self.inner.next()?;
        if let Ok(mut st) = self.state.try_lock() {
            // Normalize i16 → ~-1.0..1.0 for peak tracking.
            st.push_sample(sample as f32 / 32768.0);
        }
        Some(sample)
    }
}

impl<S> Source for VisualizerSource<S>
where
    S: Source<Item = i16>,
{
    fn current_frame_len(&self) -> Option<usize> {
        self.inner.current_frame_len()
    }

    fn channels(&self) -> u16 {
        self.inner.channels()
    }

    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        // Forward seek to the decoder; clear stale visual data on success.
        self.inner.try_seek(pos)?;
        if let Ok(mut st) = self.state.lock() {
            st.clear();
        }
        Ok(())
    }
}

/// Render a vector of 0..1 amplitudes as a block-character waveform line.
fn render_wave_line(levels: &[f32], height_chars: &[char]) -> String {
    let n = height_chars.len().saturating_sub(1).max(1);
    let mut s = String::with_capacity(levels.len());
    for &lvl in levels {
        // Gentle boost so quiet tracks still show activity
        let boosted = (lvl * 1.35).min(1.0);
        let idx = (boosted * n as f32).round() as usize;
        s.push(height_chars[idx.min(n)]);
    }
    s
}

fn render_wave_mirror(levels: &[f32]) -> (String, String) {
    // Upper half grows upward; lower half is a mirror for a scope look.
    let upper_chars = [' ', '░', '▒', '▓', '█'];
    let lower_chars = [' ', '░', '▒', '▓', '█'];
    let upper = render_wave_line(levels, &upper_chars);
    let lower = render_wave_line(levels, &lower_chars);
    (upper, lower)
}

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
            Self::Off => "OFF",
            Self::All => "ALL",
            Self::One => "ONE",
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

#[derive(Clone, PartialEq, Eq)]
enum InputMode {
    None,
    AddPath(String),
    Filter(String),
    SaveQueue(String),
}

struct Theme {
    accent: Color,
    accent2: Color,
    muted: Color,
    playing: Color,
    selection_bg: Color,
    border: Color,
    background: Color,
    surface: Color,
    warn: Color,
    dim: Color,
    no_color: bool,
}

impl Theme {
    fn from_environment() -> Self {
        let no_color = env::var_os("NO_COLOR").is_some()
            || env::var("TERM").map_or(false, |term| term == "dumb");

        if no_color {
            Self {
                accent: Color::Reset,
                accent2: Color::Reset,
                muted: Color::Reset,
                playing: Color::Reset,
                selection_bg: Color::Reset,
                border: Color::Reset,
                background: Color::Reset,
                surface: Color::Reset,
                warn: Color::Reset,
                dim: Color::Reset,
                no_color: true,
            }
        } else {
            // Phosphor / cyberpunk terminal
            Self {
                accent: Color::Rgb(0, 255, 100),
                accent2: Color::Rgb(0, 220, 255),
                muted: Color::Rgb(0, 140, 90),
                playing: Color::Rgb(0, 255, 180),
                selection_bg: Color::Rgb(0, 45, 28),
                border: Color::Rgb(0, 130, 75),
                background: Color::Rgb(0, 0, 0),
                surface: Color::Rgb(4, 10, 7),
                warn: Color::Rgb(255, 200, 40),
                dim: Color::Rgb(0, 65, 40),
                no_color: false,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// ASCII art
// ---------------------------------------------------------------------------

const VINYL: &[&str] = &[
    "    .--~~~~--.    ",
    "  /'          '\\  ",
    " |  .--~~~~--.  | ",
    " | /  (•)(•)  \\ | ",
    " | |    ░░    | | ",
    " |  \\  ▓▓▓▓  /  | ",
    " |   '--▓▓--'   | ",
    "  \\            /  ",
    "   '--~~~~~~--'   ",
];



// ---------------------------------------------------------------------------
// Application state
// ---------------------------------------------------------------------------

struct App {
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
    muted: bool,
    volume_before_mute: f32,
    input: InputMode,
    message: String,
    message_until: Option<Instant>,
    shuffle: bool,
    repeat: Repeat,
    played: HashSet<usize>,
    filter: String,
    filtered_library: Vec<usize>,
    tick: u64,
    show_paths: bool,
    /// Shared with the audio callback for real-time visualization.
    waveform: Arc<Mutex<WaveformState>>,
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
            message: "SYS.READY  ·  [a] add  [/] search  [?] help".into(),
            message_until: None,
            shuffle: false,
            repeat: Repeat::Off,
            played: HashSet::new(),
            filter: String::new(),
            filtered_library: Vec::new(),
            tick: 0,
            show_paths: false,
            waveform: Arc::new(Mutex::new(WaveformState::new())),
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

    fn display_name(path: &Path, full: bool) -> String {
        if full {
            return path.display().to_string();
        }
        let file = path.file_name().unwrap_or_default().to_string_lossy();
        if let Some(parent) = path.parent().and_then(|p| p.file_name()) {
            let parent = parent.to_string_lossy();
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
            if self.tracks.iter().any(|e| e == &file) {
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
        // Tap samples for the real-time waveform (wraps Decoder directly so seek works).
        let visualized = VisualizerSource::new(decoder, Arc::clone(&self.waveform));
        sink.append(visualized);
        self.sink = Some(sink);
        self.current = Some(queue_pos);
        self.selected = queue_pos;
        if let Some(pos) = self.filtered_library.iter().position(|&id| id == track_id) {
            self.library_selected = pos;
        }
        self.duration = duration;
        self.played.insert(track_id);
        self.set_message("▶ PLAYBACK.ACTIVE");
        Ok(())
    }

    fn try_candidates(&mut self, candidates: Vec<usize>, handle: &OutputStreamHandle) {
        self.sink = None;
        self.current = None;
        self.duration = None;
        if let Ok(mut st) = self.waveform.lock() {
            st.clear();
        }
        let mut failures = Vec::new();
        for pos in candidates {
            match self.start(pos, handle) {
                Ok(()) => {
                    if !failures.is_empty() {
                        self.set_message(format!("Skipped {} unreadable", failures.len()));
                    }
                    return;
                }
                Err(err) => {
                    let track_id = self.queue[pos];
                    failures.push(format!("{}: {err}", self.tracks[track_id].display()));
                }
            }
        }
        if failures.is_empty() {
            self.set_message("QUEUE.END");
        } else {
            self.set_message(format!("ERR: {}", failures.join(" | ")));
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
                .filter(|id| !self.played.contains(id))
                .collect();
            if ids.is_empty() && self.repeat == Repeat::All {
                self.played.clear();
                ids = self.queue.clone();
            }
            ids.shuffle(&mut rand::thread_rng());
            ids.into_iter()
                .filter_map(|id| self.queue.iter().position(|q| *q == id))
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
                self.set_message("Already at start");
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
            if let Ok(mut st) = self.waveform.lock() {
                st.clear();
            }
            self.set_message(format!(
                "Removed: {}",
                Self::display_name(&self.tracks[removed], false)
            ));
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
        self.current = current_track.and_then(|id| self.queue.iter().position(|i| *i == id));
    }

    fn clear_queue(&mut self) {
        self.sink = None;
        self.queue.clear();
        self.played.clear();
        self.selected = 0;
        self.current = None;
        self.duration = None;
        if let Ok(mut st) = self.waveform.lock() {
            st.clear();
        }
        self.set_message("QUEUE.CLEARED");
    }

    fn play_library_selection(&mut self, handle: &OutputStreamHandle) {
        let Some(&track_id) = self.filtered_library.get(self.library_selected) else {
            return;
        };
        let queue_pos = if let Some(pos) = self.queue.iter().position(|q| *q == track_id) {
            pos
        } else {
            self.queue.push(track_id);
            self.queue.len() - 1
        };
        self.selected = queue_pos;
        self.try_candidates(vec![queue_pos], handle);
    }

    fn queue_library_selection(&mut self) {
        let Some(&track_id) = self.filtered_library.get(self.library_selected) else {
            return;
        };
        if self.queue.iter().any(|q| *q == track_id) {
            self.set_message("Already in queue");
            return;
        }
        self.queue.push(track_id);
        self.set_message(format!(
            "Queued: {}",
            Self::display_name(&self.tracks[track_id], false)
        ));
    }

    fn play_random(&mut self, handle: &OutputStreamHandle) {
        if self.filtered_library.is_empty() {
            self.set_message("No tracks to randomize");
            return;
        }
        let idx = rand::random::<usize>() % self.filtered_library.len();
        self.library_selected = idx;
        self.play_library_selection(handle);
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
        let target = self.duration.map_or(target, |d| target.min(d));
        match sink.try_seek(target) {
            Ok(()) => {
                // Drop stale waveform samples from the old position.
                if let Ok(mut st) = self.waveform.lock() {
                    st.clear();
                }
            }
            Err(err) => self.set_message(format!("Seek unsupported: {err}")),
        }
    }

    fn jump_to_current_in_library(&mut self) {
        let Some(pos) = self.current else {
            self.set_message("Nothing playing");
            return;
        };
        let track_id = self.queue[pos];
        if let Some(idx) = self.filtered_library.iter().position(|&id| id == track_id) {
            self.library_selected = idx;
            self.focused_pane = Pane::Library;
            self.set_message("→ CURRENT in library");
        } else {
            self.set_message("Current track not in filter");
        }
    }

    fn toggle_mute(&mut self) {
        if self.muted {
            self.muted = false;
            self.volume = self.volume_before_mute;
            self.set_message(format!("UNMUTED · {}%", (self.volume * 100.0).round() as u32));
        } else {
            self.volume_before_mute = self.volume;
            self.muted = true;
            self.set_message("MUTED");
        }
        self.apply_volume();
    }

    fn save_queue_to(&mut self, path: &Path) {
        use std::io::Write;
        match File::create(path) {
            Ok(mut f) => {
                for &id in &self.queue {
                    let _ = writeln!(f, "{}", self.tracks[id].display());
                }
                self.set_message(format!("Saved {} tracks → {}", self.queue.len(), path.display()));
            }
            Err(e) => self.set_message(format!("Save failed: {e}")),
        }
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
                    self.set_message(format!("+{count} files · folder watched"));
                }
                Ok(count) => self.set_message(format!("+{count} files")),
                Err(err) => self.set_message(format!("ERR: {err}")),
            }
        }
    }

    fn finish_filter(&mut self) {
        if let InputMode::Filter(q) = std::mem::replace(&mut self.input, InputMode::None) {
            self.filter = q;
            self.rebuild_filter();
            self.set_message(format!("FILTER · {} hits", self.filtered_library.len()));
        }
    }

    fn finish_save(&mut self) {
        if let InputMode::SaveQueue(path_str) = std::mem::replace(&mut self.input, InputMode::None) {
            let path = PathBuf::from(path_str.trim());
            if path.as_os_str().is_empty() {
                self.set_message("Cancelled");
                return;
            }
            self.save_queue_to(&path);
        }
    }

    fn clear_filter(&mut self) {
        self.filter.clear();
        self.rebuild_filter();
        self.input = InputMode::None;
        self.set_message("FILTER.CLEARED");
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
        .title(Span::styled(
            title,
            Style::default()
                .fg(if focused { theme.accent } else { theme.muted })
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if focused {
            theme.accent
        } else {
            theme.dim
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
// Drawing — cyberpunk / phosphor aesthetic
// ---------------------------------------------------------------------------

fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let theme = &app.theme;

    frame.render_widget(
        Block::default().style(Style::default().bg(theme.background)),
        area,
    );

    // Layout: top meta bar | main body (vinyl+nowplaying | lists) | waveform | status | hints
    let root = Layout::vertical([
        Constraint::Length(1),  // top status strip
        Constraint::Length(11), // now-playing + vinyl
        Constraint::Min(5),     // library / queue
        Constraint::Length(3),  // waveform strip
        Constraint::Length(1),  // message / input
        Constraint::Length(1),  // key hints
    ])
    .split(area);

    // --- TOP STRIP ---
    let paused = app.sink.as_ref().map(Sink::is_paused).unwrap_or(false);
    let state_tag = if paused {
        "PAUSED"
    } else if app.sink.is_some() {
        "PLAYING"
    } else {
        "STANDBY"
    };
    let top = format!(
        " r-mp3  │  {}  │  SHUFFLE:{}  REPEAT:{}  │  TRACKS:{}  QUEUE:{}  │  VOL:{}%{} ",
        state_tag,
        if app.shuffle { "ON" } else { "OFF" },
        app.repeat.label(),
        app.tracks.len(),
        app.queue.len(),
        (app.volume * 100.0).round() as u32,
        if app.muted { " [MUTE]" } else { "" },
    );
    frame.render_widget(
        Paragraph::new(top).style(
            Style::default()
                .fg(theme.accent)
                .bg(theme.surface)
                .add_modifier(Modifier::BOLD),
        ),
        root[0],
    );

    // --- NOW PLAYING + VINYL ---
    let np_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border))
        .style(Style::default().bg(theme.surface))
        .title(Span::styled(
            " ◆ NOW PLAYING ",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ));
    let np_inner = np_block.inner(root[1]);
    frame.render_widget(np_block, root[1]);

    let np_cols = Layout::horizontal([
        Constraint::Length(20), // vinyl
        Constraint::Min(20),    // info
        Constraint::Length(22), // controls / meta
    ])
    .split(np_inner);

    // Vinyl ASCII
    let vinyl_lines: Vec<Line> = VINYL
        .iter()
        .map(|l| {
            Line::from(Span::styled(
                *l,
                Style::default().fg(if app.sink.is_some() && !paused {
                    theme.playing
                } else {
                    theme.dim
                }),
            ))
        })
        .collect();
    frame.render_widget(Paragraph::new(vinyl_lines), np_cols[0]);

    // Track info
    let current_track = app
        .current
        .and_then(|pos| app.queue.get(pos))
        .and_then(|id| app.tracks.get(*id));

    let title = current_track
        .map(|p| App::display_name(p, false))
        .unwrap_or_else(|| "— NO SIGNAL —".into());
    let full_path = current_track
        .map(|p| p.display().to_string())
        .unwrap_or_default();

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
                    "{} / {}   −{}",
                    format_time(elapsed),
                    format_time(duration),
                    format_time(remaining)
                ),
            )
        })
        .unwrap_or((0.0, "--:-- / --:--".into()));

    let info_rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
    ])
    .split(np_cols[1]);

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                if paused {
                    "⏸  "
                } else if app.sink.is_some() {
                    "▶  "
                } else {
                    "♪  "
                },
                Style::default().fg(theme.playing),
            ),
            Span::styled(
                title,
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
        ])),
        info_rows[0],
    );

    frame.render_widget(
        Paragraph::new(full_path).style(Style::default().fg(theme.muted)),
        info_rows[1],
    );

    frame.render_widget(
        Gauge::default()
            .ratio(ratio)
            .label(time_label)
            .gauge_style(Style::default().fg(theme.accent).bg(theme.dim)),
        info_rows[2],
    );

    // Volume bar
    let vol_pct = (app.volume * 100.0).round() as u32;
    let filled = (vol_pct / 5).min(20) as usize;
    let vol_bar = format!(
        "VOL {}{} {:3}%{}",
        "█".repeat(filled),
        "░".repeat(20 - filled),
        vol_pct,
        if app.muted { " MUTE" } else { "" }
    );
    frame.render_widget(
        Paragraph::new(vol_bar).style(Style::default().fg(if app.muted {
            theme.warn
        } else {
            theme.accent2
        })),
        info_rows[3],
    );

    frame.render_widget(
        Paragraph::new(format!(
            "MODE  shuffle:{}  repeat:{} {}",
            if app.shuffle { "ON " } else { "OFF" },
            app.repeat.short(),
            app.repeat.label()
        ))
        .style(Style::default().fg(theme.muted)),
        info_rows[4],
    );

    // Right meta panel
    let meta_lines = vec![
        Line::from(Span::styled(
            "┌─ CONTROLS ─────┐",
            Style::default().fg(theme.dim),
        )),
        Line::from(vec![
            Span::styled("│ ", Style::default().fg(theme.dim)),
            Span::styled(
                if paused { "[PAUSED]" } else if app.sink.is_some() { "[PLAY]  " } else { "[STOP]  " },
                Style::default()
                    .fg(theme.playing)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" │", Style::default().fg(theme.dim)),
        ]),
        Line::from(Span::styled(
            "│ SPC pause/play │",
            Style::default().fg(theme.muted),
        )),
        Line::from(Span::styled(
            "│ n/p  next/prev │",
            Style::default().fg(theme.muted),
        )),
        Line::from(Span::styled(
            "│ ←→   seek 10s  │",
            Style::default().fg(theme.muted),
        )),
        Line::from(Span::styled(
            "│ +/-  volume    │",
            Style::default().fg(theme.muted),
        )),
        Line::from(Span::styled(
            "│ u    mute      │",
            Style::default().fg(theme.muted),
        )),
        Line::from(Span::styled(
            "└────────────────┘",
            Style::default().fg(theme.dim),
        )),
    ];
    frame.render_widget(Paragraph::new(meta_lines), np_cols[2]);

    // --- LIBRARY + QUEUE ---
    let (lib_area, queue_area) = if area.width >= 80 {
        let panes = Layout::horizontal([Constraint::Percentage(48), Constraint::Min(0)]).split(root[2]);
        (Some(panes[0]), Some(panes[1]))
    } else if app.focused_pane == Pane::Library {
        (Some(root[2]), None)
    } else {
        (None, Some(root[2]))
    };

    if let Some(library_area) = lib_area {
        let title = if app.filter.is_empty() {
            format!(" ▣ LOCAL AUDIO FILES · {} ", app.tracks.len())
        } else {
            format!(
                " ▣ LOCAL AUDIO FILES · {}/{} “{}” ",
                app.filtered_library.len(),
                app.tracks.len(),
                app.filter
            )
        };

        if app.filtered_library.is_empty() {
            let msg = if app.tracks.is_empty() {
                "NO FILES LOADED\n[a] add path  ·  folders auto-scan"
            } else {
                "NO MATCHES\n[Esc] clear filter"
            };
            frame.render_widget(
                Paragraph::new(msg)
                    .style(Style::default().fg(theme.muted))
                    .alignment(Alignment::Center)
                    .block(pane_block(title, app.focused_pane == Pane::Library, theme)),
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
                        .map(|q| *q == track_id)
                        .unwrap_or(false);
                    let marker = if is_playing {
                        if paused {
                            "⏸"
                        } else {
                            "▶"
                        }
                    } else {
                        "·"
                    };
                    let name = App::display_name(path, app.show_paths);
                    let style = if is_playing {
                        Style::default()
                            .fg(theme.playing)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(theme.accent)
                    };
                    ListItem::new(Line::from(vec![
                        Span::styled(
                            format!("{:3} ", view_idx + 1),
                            Style::default().fg(theme.dim),
                        ),
                        Span::styled(format!("{marker} "), style),
                        Span::styled(name, style),
                    ]))
                })
                .collect();

            app.library_state.select(Some(app.library_selected));
            let list = List::new(items)
                .block(pane_block(title, app.focused_pane == Pane::Library, theme))
                .highlight_style(if theme.no_color {
                    Style::default().add_modifier(Modifier::REVERSED)
                } else {
                    Style::default()
                        .bg(theme.selection_bg)
                        .fg(theme.playing)
                        .add_modifier(Modifier::BOLD)
                })
                .highlight_symbol("▸");
            frame.render_stateful_widget(list, library_area, &mut app.library_state);
        }
    }

    if let Some(queue_area) = queue_area {
        let title = format!(" ▣ QUEUE · {} ", app.queue.len());
        if app.queue.is_empty() {
            frame.render_widget(
                Paragraph::new("QUEUE EMPTY\nSelect library track + Enter")
                    .style(Style::default().fg(theme.muted))
                    .alignment(Alignment::Center)
                    .block(pane_block(title, app.focused_pane == Pane::Queue, theme)),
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
                            "⏸"
                        } else {
                            "▶"
                        }
                    } else {
                        "·"
                    };
                    let name = App::display_name(path, app.show_paths);
                    let style = if is_playing {
                        Style::default()
                            .fg(theme.playing)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(theme.accent)
                    };
                    ListItem::new(Line::from(vec![
                        Span::styled(format!("{:3} ", pos + 1), Style::default().fg(theme.dim)),
                        Span::styled(format!("{marker} "), style),
                        Span::styled(name, style),
                    ]))
                })
                .collect();

            app.queue_state.select(Some(app.selected));
            let list = List::new(items)
                .block(pane_block(title, app.focused_pane == Pane::Queue, theme))
                .highlight_style(if theme.no_color {
                    Style::default().add_modifier(Modifier::REVERSED)
                } else {
                    Style::default()
                        .bg(theme.selection_bg)
                        .fg(theme.playing)
                        .add_modifier(Modifier::BOLD)
                })
                .highlight_symbol("▸");
            frame.render_stateful_widget(list, queue_area, &mut app.queue_state);
        }
    }

    // --- WAVEFORM STRIP (real-time from audio samples) ---
    let wf_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.dim))
        .style(Style::default().bg(theme.surface))
        .title(Span::styled(
            " ≈ SIGNAL ",
            Style::default().fg(theme.accent2),
        ));
    let wf_inner = wf_block.inner(root[3]);
    frame.render_widget(wf_block, root[3]);

    let active = app.sink.is_some() && !paused;
    let w = wf_inner.width as usize;
    let levels = app
        .waveform
        .lock()
        .map(|st| st.snapshot(w))
        .unwrap_or_else(|_| vec![0.0; w]);
    let (line1, line2) = render_wave_mirror(&levels);
    let wf_style = Style::default().fg(if active {
        theme.accent
    } else {
        theme.dim
    });
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(line1, wf_style)),
            Line::from(Span::styled(line2, wf_style)),
        ]),
        wf_inner,
    );

    // --- MESSAGE / INPUT ---
    match &app.input {
        InputMode::AddPath(s) => {
            frame.render_widget(
                Paragraph::new(format!(" ▸ ADD PATH: {s}█"))
                    .style(Style::default().fg(theme.accent).bg(theme.surface)),
                root[4],
            );
        }
        InputMode::Filter(s) => {
            frame.render_widget(
                Paragraph::new(format!(" ▸ FILTER: {s}█  [Enter] apply  [Esc] clear"))
                    .style(Style::default().fg(theme.accent2).bg(theme.surface)),
                root[4],
            );
        }
        InputMode::SaveQueue(s) => {
            frame.render_widget(
                Paragraph::new(format!(" ▸ SAVE QUEUE TO: {s}█"))
                    .style(Style::default().fg(theme.warn).bg(theme.surface)),
                root[4],
            );
        }
        InputMode::None => {
            if let Some(until) = app.message_until {
                if Instant::now() > until {
                    app.message = if app.filter.is_empty() {
                        "SYS.READY  ·  [/] search  [a] add  [S] save queue  [?] help".into()
                    } else {
                        format!("FILTER ACTIVE “{}”  ·  [Esc] clear", app.filter)
                    };
                    app.message_until = None;
                }
            }
            frame.render_widget(
                Paragraph::new(format!(" {state_tag}  ·  {}", app.message)).style(
                    Style::default()
                        .fg(theme.muted)
                        .bg(theme.surface),
                ),
                root[4],
            );
        }
    }

    // --- KEY HINTS ---
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" TAB", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled(" pane ", Style::default().fg(theme.dim)),
            Span::styled("⏎", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled(" play ", Style::default().fg(theme.dim)),
            Span::styled("SPC", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled(" pause ", Style::default().fg(theme.dim)),
            Span::styled("/", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled(" find ", Style::default().fg(theme.dim)),
            Span::styled("o", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled(" queue ", Style::default().fg(theme.dim)),
            Span::styled("R", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled(" random ", Style::default().fg(theme.dim)),
            Span::styled("S", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled(" save ", Style::default().fg(theme.dim)),
            Span::styled("?", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled(" help ", Style::default().fg(theme.dim)),
            Span::styled("q", Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled(" quit", Style::default().fg(theme.dim)),
        ]))
        .style(Style::default().bg(theme.background)),
        root[5],
    );

    // --- HELP OVERLAY ---
    if app.show_help {
        let popup = centered_rect(74, 80, area);
        frame.render_widget(Clear, popup);
        frame.render_widget(
            Paragraph::new(
                "\
  PLAYBACK                            LIBRARY & QUEUE
  Space       Pause / resume          Tab         Switch pane
  Enter       Play selection          ↑ ↓ / j k   Move
  n / p       Next / previous         Home / End  First / last
  ← / →       Seek ±10 s              PgUp / PgDn Page
  , / .       Seek ±30 s              g           Jump to current
  + / -       Volume                  < / >       Reorder queue
  u           Mute / unmute           d           Remove from queue
  s           Toggle shuffle          m           Clear queue
  r           Cycle repeat            o           Queue without play
  R           Play random from filter

  FILES                               SEARCH / VIEW
  a           Add file or folder      /           Filter library
  S           Save queue to file      Esc         Clear filter
              (paths, one per line)   P           Toggle full paths

  ?           Toggle this help        q           Quit
",
            )
            .alignment(Alignment::Left)
            .wrap(Wrap { trim: false })
            .style(Style::default().fg(theme.accent))
            .block(
                Block::default()
                    .title(Span::styled(
                        " ▣ HELP  ·  ? or Esc to close ",
                        Style::default()
                            .fg(theme.playing)
                            .add_modifier(Modifier::BOLD),
                    ))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(theme.accent))
                    .style(Style::default().bg(Color::Rgb(0, 8, 5)))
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
        app.tick = app.tick.wrapping_add(1);
        terminal.draw(|frame| draw(frame, app))?;

        if Instant::now() >= next_folder_scan {
            match app.refresh_watched_folders() {
                Ok(count) if count > 0 => {
                    app.set_message(format!("+{count} new files detected"));
                }
                Ok(_) => {}
                Err(err) => app.set_message(format!("Scan err: {err}")),
            }
            next_folder_scan = Instant::now() + Duration::from_secs(2);
        }

        if app.sink.as_ref().map(Sink::empty).unwrap_or(false) {
            app.next(handle, true);
        }

        if !event::poll(Duration::from_millis(80))? {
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

        match &mut app.input {
            InputMode::AddPath(buf) | InputMode::Filter(buf) | InputMode::SaveQueue(buf) => {
                match key.code {
                    KeyCode::Esc => {
                        if matches!(app.input, InputMode::Filter(_)) {
                            app.clear_filter();
                        } else {
                            app.input = InputMode::None;
                            app.set_message("Cancelled");
                        }
                    }
                    KeyCode::Enter => match app.input {
                        InputMode::AddPath(_) => app.finish_add_path(),
                        InputMode::Filter(_) => app.finish_filter(),
                        InputMode::SaveQueue(_) => app.finish_save(),
                        InputMode::None => {}
                    },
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

        match key.code {
            KeyCode::Char('q') => break,
            KeyCode::Char('?') => app.show_help = true,
            KeyCode::Tab => app.focused_pane = app.focused_pane.other(),
            KeyCode::Char('a') => app.input = InputMode::AddPath(String::new()),
            KeyCode::Char('S') => app.input = InputMode::SaveQueue(String::new()),
            KeyCode::Char('/') => {
                app.focused_pane = Pane::Library;
                app.input = InputMode::Filter(app.filter.clone());
            }
            KeyCode::Char('P') => {
                app.show_paths = !app.show_paths;
                app.set_message(if app.show_paths {
                    "Full paths ON"
                } else {
                    "Compact names ON"
                });
            }
            KeyCode::Char(' ') => {
                if let Some(sink) = &app.sink {
                    if sink.is_paused() {
                        sink.play();
                        app.set_message("▶ RESUMED");
                    } else {
                        sink.pause();
                        app.set_message("⏸ PAUSED");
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
            KeyCode::Char('d') => app.set_message("Focus Queue to remove"),
            KeyCode::Char('m') => app.clear_queue(),
            KeyCode::Char('u') => app.toggle_mute(),
            KeyCode::Char('o') if app.focused_pane == Pane::Library => app.queue_library_selection(),
            KeyCode::Char('o') => app.set_message("Focus Library to queue track"),
            KeyCode::Char('R') => app.play_random(handle),
            KeyCode::Char('s') => {
                app.shuffle = !app.shuffle;
                app.played.clear();
                app.set_message(format!(
                    "SHUFFLE {}",
                    if app.shuffle { "ON" } else { "OFF" }
                ));
            }
            KeyCode::Char('r') => {
                app.repeat = app.repeat.next();
                app.set_message(format!("REPEAT {}", app.repeat.label()));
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
                app.set_message(format!("VOL {}%", (app.volume * 100.0).round() as u32));
            }
            KeyCode::Char('-') => {
                app.volume = (app.volume - 0.05).max(0.0);
                app.apply_volume();
                app.set_message(format!("VOL {}%", (app.volume * 100.0).round() as u32));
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
                app.set_message("Focus Queue to reorder");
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
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break,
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
        match app.add_path(path) {
            Ok(count) if path.is_dir() => {
                app.set_message(format!("Loaded {count} · folder watched"));
            }
            Ok(count) => app.set_message(format!("Loaded {count} files")),
            Err(err) => app.set_message(format!("Load err {arg}: {err}")),
        }
    }

    let _terminal_guard = TerminalGuard::new()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    run(&mut terminal, &mut app, &stream_handle)
}
