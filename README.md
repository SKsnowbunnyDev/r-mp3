# r-mp3

A terminal audio player with a Library, playback queue, and seek controls.

Run `cargo run -- [audio-file-or-folder ...]` to load audio on startup. You can
also press `a` to add a file or folder while the player is running.

Use `Tab` to switch focus between Library and Queue. On narrow terminals, the
focused pane fills the screen. Press `?` for the complete keyboard reference.

GitHub Actions builds a Windows release binary on pushes and pull requests.
Download it from the workflow run's Artifacts section.

[![Build](https://github.com/SKsnowbunnyDev/r-mp3/actions/workflows/build.yml/badge.svg)](https://github.com/SKsnowbunnyDev/r-mp3/actions/workflows/build.yml)