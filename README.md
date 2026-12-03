# r-mp3

A terminal audio player with a Library, playback queue, and seek controls.

Run `cargo run -- [audio-file-or-folder ...]` to load audio on startup. You can
also press `a` to add a file or folder while the player is running.

Use `Tab` to switch focus between Library and Queue. On narrow terminals, the
focused pane fills the screen. Press `?` for the complete keyboard reference.

GitHub Actions builds release binaries for Windows, macOS, and Linux on pushes
and pull requests. Download them from the workflow run's Artifacts section.
