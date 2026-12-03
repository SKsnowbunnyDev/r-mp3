# r-mp3

A lightweight terminal audio player built with Rust. Browse a **Library**, manage a
playback **Queue**, and control playback without leaving your terminal.

![Build](https://github.com/SKsnowbunnyDev/r-mp3/actions/workflows/build.yml/badge.svg)

## Features

- Load one or more audio files or folders at startup, or add them while the player is running.
- Scan folders recursively and automatically pick up new audio files while the app is open.
- Browse your Library and playback Queue, with responsive layouts for narrow terminals.
- Play, pause, seek, skip tracks, adjust volume, and reorder or remove queued tracks.
- Shuffle playback and choose between repeat off, repeat all, and repeat one.
- Skip unreadable tracks and continue playback when possible.
- Respect `NO_COLOR` and `TERM=dumb` for terminals where colored output is not desired.

## Supported audio formats

Files with these extensions are recognized: **MP3, WAV, FLAC, OGG, OGA, and OPUS**.
Playback also requires an available audio output device.

## Getting started

Install a stable Rust toolchain, then clone and run the project:

```sh
git clone https://github.com/SKsnowbunnyDev/r-mp3.git
cd r-mp3
cargo run --release
```

Pass audio files and/or folders after `--` to load them on startup. Folders are
searched recursively.

```sh
cargo run --release -- ./music/song.mp3 ./music/album
```

You can also build the executable without starting the player:

```sh
cargo build --release
```

The resulting executable is located at `target/release/r_mp3` (or
`target/release/r_mp3.exe` on Windows).

## Using the player

The screen shows the currently playing track and its progress, along with the
Library and Queue. Use `Tab` to switch focus. On terminals narrower than 80
columns, only the focused pane is shown; switch panes with `Tab` to view the
other one.

Press `a` to enter a path to an audio file or folder, then press `Enter` to add
it. Press `Esc` to cancel path entry. Newly added tracks are placed in both the
Library and Queue. Folders are rescanned automatically while the player runs.

In the Library, select a track and press `Enter` to play it. In the Queue,
select a track and press `Enter` to start playback. The full in-app keyboard
reference is available with `?`.

### Keyboard controls

| Key | Action |
| --- | --- |
| `↑` / `↓`, `k` / `j` | Move the selection in the focused pane |
| `Tab` | Switch focus between Library and Queue |
| `Enter` | Play the selected Library track or Queue item |
| `Space` | Pause/resume playback; if stopped, play the focused selection |
| `←` / `→` | Seek backward/forward by 10 seconds |
| `n` / `p` | Play next / previous track |
| `s` | Toggle shuffle |
| `r` | Cycle repeat mode: Off, All, One |
| `a` | Add an audio file or folder |
| `d` | Remove the selected item from the Queue (Queue focus) |
| `m` | Clear the Queue and stop playback |
| `<` / `>` | Move the selected Queue item up / down |
| `+` / `=` / `-` | Raise / lower volume |
| `?` / `Esc` | Open help / close help or cancel path entry |
| `q` | Quit |

## Windows builds

GitHub Actions builds a Windows executable on pushes and pull requests. Open the
[Build workflow](https://github.com/SKsnowbunnyDev/r-mp3/actions/workflows/build.yml),
choose a run, and download the `r-mp3-windows` artifact from its **Artifacts**
section. Workflow artifacts are retained for 14 days.

Version tags beginning with `v` also publish a GitHub Release containing a
`r-mp3-windows.zip` download. For example, pushing a tag such as `v0.1.0` starts
a release build. A release can also be started manually from the workflow's
**Run workflow** control.

## License

No license has been specified yet.
