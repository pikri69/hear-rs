# hear

Fast terminal audio player & metadata viewer written in Rust with zero external crate dependencies.

## Features

- Audio playback via `mpv`, `pacat`, `aplay`, `play` (SoX), or `ffplay`
- Track metadata display (Title, Artist, Album, Genre, Year, Format, Bitrate, File Size, ReplayGain)
- 4-color dominant cover-art palette with neon accent extraction
- Responsive SoundCloud-style waveform with resize-safe ANSI truncation
- Synced lyrics (line-by-line and word-by-word Enhanced LRC `<mm:ss.xx>` / `[mm:ss.xx]`, including `[offset:]`)
- Plain-text (unsynced) lyrics viewer and dedicated lyrics-only mode (`Ctrl+L`)
- Queue sorting (`longest`, `shortest`, `az`, `za`), shuffle, and loop

## Requirements

- **OS:** Linux or Android (Termux)
- **`ffmpeg`** (used for decoding, metadata, waveform, and cover palette)
- At least one audio backend: `mpv`, `pacat`, `aplay`, `play`, or `ffplay`

## Install

```bash
cargo install hear
```

Or directly from GitHub:

```bash
cargo install --git [https://github.com/pikri69/hear-rs](https://github.com/pikri69/hear-rs)
```

Or prebuilt binary for Termux (`aarch64`, no Rust required):

```bash
curl -fsSL [https://github.com/pikri69/hear-rs/releases/latest/download/hear-aarch64-linux-android](https://github.com/pikri69/hear-rs/releases/latest/download/hear-aarch64-linux-android) -o "$PREFIX/bin/hear" && chmod +x "$PREFIX/bin/hear"
```

## Usage

```bash
hear [--shuffle] [--loop] [--no-viz] [-s|--sort <mode>] <file1> [file2 ...]
```

Sort modes: `longest`, `shortest`, `az`, `za`.

## Controls

- `Space` — Pause / resume
- `←` / `→` — Seek backward / forward (default 5s)
- `↑` / `↓` — Jump to previous / next lyric timestamp (or scroll plain-text lyrics)
- `Ctrl+←` / `Ctrl+→` — Set custom seek step (seconds)
- `+` / `-` — Volume up / down (up to 200%; capped at 100% on `ffplay`)
- `L` — Toggle lyric line
- `Ctrl+L` — Toggle lyrics-only view
- `P` / `N` — Previous / next track
- `Q` / `Ctrl+C` — Quit

## License

MIT
