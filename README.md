# hear

Fast, lightweight terminal audio player & metadata viewer written in Rust - with pure-Rust decoding, waveform generation, and cover-art palette extraction

## Features

- **Pure-Rust audio engine** powered by `symphonia` (MP1/MP2/MP3, AAC/M4A, ALAC, FLAC, OGG/Vorbis, WAV/PCM/ADPCM, AIFF, CAF, MKV/WebM)
- **Flexible audio output backends:** `mpv`, `pacat`, `aplay`, `play` (SoX), or `ffplay` (auto-detected via `PATH` or selectable with `--backend`)
- **Cross-platform:** Linux, Android (Termux), Windows x64, and macOS (via `crossterm`)
- **Rich metadata viewer:** Title, Artist, Album, Genre, Year, Format (real codec name), Sample Rate, Bitrate (excluding cover art), Channels, File Size, and ReplayGain, plus `--info` inspection mode
- **Pure-Rust cover-art palette:** extracts a 4-color dominant palette and neon accent from embedded JPEG/PNG/WebP artwork using `image`
- **Responsive waveform & VU meter:** SoundCloud-style progress waveform with headroom (`Hd`) and clip counter
- **Synced & plain lyrics:** supports sidecar `.lrc`/`.elrc` (including UTF-8 BOM, comma decimals, `[offset:]`) and embedded tags, line-by-line and word-by-word Enhanced LRC (`<mm:ss.xx>` / `[mm:ss.xx]`), plus a dedicated lyrics-only view (`Ctrl+L`)
- **Queue controls:** directory scanning (`-r`/`--recursive`), interactive queue view (`Tab`), sort by `longest`, `shortest`, `az`, `za`, or `random`, `--shuffle`, `--loop`, `--loop-one`, and live shuffle/loop toggling

## Requirements

- **OS:** Linux, Android (Termux), Windows x64, or macOS
- **Audio backend (at least one, not required for `--info`):** `mpv`, `pacat`, `aplay`, `play` (SoX), or `ffplay`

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

**Linux (`x86_64`):**

```bash
curl -fsSL https://github.com/pikri69/hear-rs/releases/latest/download/hear-x86_64-unknown-linux-gnu -o ~/.local/bin/hear && chmod +x ~/.local/bin/hear
```

**Windows (`x86_64`):**

Download `hear-x86_64-pc-windows-msvc.exe` from the [GitHub Releases](https://github.com/pikri69/hear-rs/releases/latest) page and place it in a directory listed in your `PATH`.

## Usage

```bash
hear [options] [--] <file_or_dir ...>
```

### Options

| Flag | Description |
| :--- | :--- |
| `--shuffle` | Shuffle playback order |
| `--loop` | Loop the queue continuously |
| `--loop-one`, `--repeat-one` | Repeat the current track |
| `--no-viz` | Disable the waveform visualizer |
| `--no-lyrics` | Hide lyrics on startup |
| `--lyrics-only` | Start in lyrics-only view |
| `--info` | Print metadata, palette, and lyrics summary without playing |
| `-r`, `--recursive` | Scan directories recursively for audio files |
| `-s`, `--sort <mode>` | Sort queue: `longest`, `shortest`, `az`, `za`, `random` |
| `-b`, `--backend <name>` | Force audio backend: `mpv`, `pacat`, `aplay`, `play`, `ffplay` |
| `--volume <0-200>` | Initial volume percentage (capped at 100% on `ffplay`) |
| `--start <seconds>` | Start playback at an offset in seconds |
| `-v`, `-V`, `--version` | Print version |
| `-h`, `--help` | Print help message |

## Controls

| Key | Action |
| :--- | :--- |
| `Space` | Pause / resume |
| `←` / `→` | Seek backward / forward (default 5s) |
| `0` / `Home` | Restart current track |
| `1` – `9` | Seek to 10% – 90% of track |
| `End` | Jump near end of track |
| `↑` / `↓` | Jump to previous / next lyric timestamp (or scroll plain-text lyrics / move in queue view) |
| `Ctrl+←` / `Ctrl+→` | Set custom seek step (seconds) |
| `+` / `-` | Volume up / down (up to 200%; capped at 100% on `ffplay`) |
| `M` | Toggle mute |
| `O` | Cycle loop mode (`off` → `all` → `one`) |
| `S` | Shuffle remaining tracks in queue |
| `L` | Toggle lyric line |
| `Ctrl+L` | Toggle lyrics-only view |
| `Tab` | Toggle interactive queue view (`Enter` to jump, `Esc`/`Tab` to close) |
| `P` / `N` | Previous / next track |
| `Q` / `Ctrl+C` | Quit |

## License

MIT
