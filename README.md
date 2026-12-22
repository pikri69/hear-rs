# hear

Fast, lightweight terminal audio player & metadata viewer written in Rust - with pure-Rust decoding, waveform generation, and cover-art palette extraction

## Features

- **Pure-Rust audio engine** powered by `symphonia` (MP3, AAC/M4A, FLAC, OGG/Vorbis, WAV)
- **Flexible audio output backends:** `mpv`, `pacat`, `aplay`, `play` (SoX), or `ffplay`
- **Cross-platform:** Linux, Android (Termux), Windows x64, and macOS (via `crossterm`)
- **Rich metadata viewer:** Title, Artist, Album, Genre, Year, Format, Sample Rate, Bitrate, Channels, File Size, and ReplayGain
- **Pure-Rust cover-art palette:** extracts a 4-color dominant palette and neon accent from embedded JPEG/PNG artwork using `image`
- **Responsive waveform & VU meter:** SoundCloud-style progress waveform with headroom (`Hd`) and clip counter
- **Synced & plain lyrics:** supports line-by-line and word-by-word Enhanced LRC (`<mm:ss.xx>` / `[mm:ss.xx]`, including `[offset:]`), plus a dedicated lyrics-only view (`Ctrl+L`)
- **Queue controls:** sort by `longest`, `shortest`, `az`, `za`, or `random`, plus `--shuffle` and `--loop`

## Requirements

- **OS:** Linux, Android (Termux), Windows x64, or macOS
- **Audio backend (at least one):** `mpv`, `pacat`, `aplay`, `play` (SoX), or `ffplay`

## Install

### Via Cargo (crates.io)

```bash
cargo install hear
```

### From GitHub source

```bash
cargo install --git https://github.com/pikri69/hear-rs
```

### Prebuilt binaries (no Rust required)

**Termux / Android (`aarch64`):**

```bash
curl -fsSL https://github.com/pikri69/hear-rs/releases/latest/download/hear-aarch64-linux-android -o "$PREFIX/bin/hear" && chmod +x "$PREFIX/bin/hear"
```

**Windows (`x86_64`):**

Download `hear-x86_64-pc-windows-msvc.exe` from the [GitHub Releases](https://github.com/pikri69/hear-rs/releases/latest) page and place it in a directory listed in your `PATH`.

## Usage

```bash
hear [--shuffle] [--loop] [--no-viz] [-s|--sort <mode>] <file1> [file2 ...]
```

### Options

| Flag | Description |
| :--- | :--- |
| `--shuffle` | Shuffle playback order |
| `--loop` | Loop the queue continuously |
| `--no-viz` | Disable the waveform visualizer |
| `-s`, `--sort <mode>` | Sort queue: `longest`, `shortest`, `az`, `za`, `random` |
| `-v`, `-V`, `--version` | Print version |
| `-h`, `--help` | Print help message |

## Controls

| Key | Action |
| :--- | :--- |
| `Space` | Pause / resume |
| `←` / `→` | Seek backward / forward (default 5s) |
| `↑` / `↓` | Jump to previous / next lyric timestamp (or scroll plain-text lyrics) |
| `Ctrl+←` / `Ctrl+→` | Set custom seek step (seconds) |
| `+` / `-` | Volume up / down (up to 200%; capped at 100% on `ffplay`) |
| `L` | Toggle lyric line |
| `Ctrl+L` | Toggle lyrics-only view |
| `P` / `N` | Previous / next track |
| `Q` / `Ctrl+C` | Quit |

## License

MIT
