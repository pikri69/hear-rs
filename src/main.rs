use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal;
use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, StandardTagKey};
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;
use symphonia::default::{get_codecs, get_probe};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const BARS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
const AUDIO_EXTS: &[&str] = &[
    "mp3", "m4a", "mp4", "aac", "alac", "flac", "ogg", "oga", "wav", "aif", "aiff", "caf", "mkv",
    "webm", "mp1", "mp2",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopMode {
    Off,
    Queue,
    One,
}

impl LoopMode {
    fn next(self) -> Self {
        match self {
            LoopMode::Off => LoopMode::Queue,
            LoopMode::Queue => LoopMode::One,
            LoopMode::One => LoopMode::Off,
        }
    }

    fn label(self) -> &'static str {
        match self {
            LoopMode::Off => "off",
            LoopMode::Queue => "all",
            LoopMode::One => "one",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    Mpv,
    Pacat,
    Aplay,
    Play,
    Ffplay,
}

impl Backend {
    fn as_str(self) -> &'static str {
        match self {
            Backend::Mpv => "mpv",
            Backend::Pacat => "pacat",
            Backend::Aplay => "aplay",
            Backend::Play => "play",
            Backend::Ffplay => "ffplay",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "mpv" => Some(Backend::Mpv),
            "pacat" => Some(Backend::Pacat),
            "aplay" => Some(Backend::Aplay),
            "play" | "sox" => Some(Backend::Play),
            "ffplay" => Some(Backend::Ffplay),
            _ => None,
        }
    }
}

enum TrackAction {
    Ended,
    Next,
    Prev,
    Jump(usize),
    Quit,
}

#[derive(Clone)]
struct Metadata {
    title: String,
    artist: Option<String>,
    album: Option<String>,
    track: Option<String>,
    genre: Option<String>,
    year: Option<String>,
    codec: String,
    encoding: String,
    sample_rate: String,
    sample_rate_num: f64,
    bitrate: String,
    channels: String,
    replay_gain: String,
    file_size: String,
    file_size_bytes: u64,
    duration: f64,
    lyrics: String,
}

impl Metadata {
    fn fallback(file: &str) -> Self {
        let size = fs::metadata(file).map(|m| m.len()).unwrap_or(0);
        let title = Path::new(file)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(file)
            .to_string();
        Self {
            title: sanitize_text(&title),
            artist: None,
            album: None,
            track: None,
            genre: None,
            year: None,
            codec: String::new(),
            encoding: String::new(),
            sample_rate: String::new(),
            sample_rate_num: 44100.0,
            bitrate: String::new(),
            channels: String::new(),
            replay_gain: "off".to_string(),
            file_size: fmt_bytes(size),
            file_size_bytes: size,
            duration: 0.0,
            lyrics: String::new(),
        }
    }
}

#[derive(Clone)]
struct LyricWord {
    t: f64,
    text: String,
}

#[derive(Clone)]
struct LyricLine {
    t: f64,
    text: String,
    words: Vec<LyricWord>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LyricsKind {
    None,
    Synced,
    Plain,
}

#[derive(Clone)]
struct LyricsData {
    kind: LyricsKind,
    lines: Vec<LyricLine>,
}

impl LyricsData {
    fn empty() -> Self {
        Self {
            kind: LyricsKind::None,
            lines: Vec::new(),
        }
    }
}

#[derive(Clone, Copy)]
struct PaletteEntry {
    rgb: [u8; 3],
    count: usize,
}

struct RawGuard;

impl RawGuard {
    fn enable() -> Self {
        let _ = terminal::enable_raw_mode();
        let _ = io::stdout().write_all(b"\x1b[?25l");
        let _ = io::stdout().flush();
        Self
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        let _ = io::stdout().write_all(b"\x1b[?2026l\x1b[?25h\r\n");
        let _ = io::stdout().flush();
        let _ = terminal::disable_raw_mode();
    }
}

#[derive(Clone)]
struct TrackState {
    meta: Metadata,
    meta_loaded: bool,
    palette: Vec<PaletteEntry>,
    accent: [u8; 3],
    lyrics: LyricsData,
    waveform: Vec<f32>,
    vu_l: f32,
    vu_r: f32,
    headroom_db: Option<f32>,
    clip_count: u64,
}

struct ActiveProcs {
    sink: Option<Child>,
    ipc_path: PathBuf,
}

impl ActiveProcs {
    fn new(ipc_path: PathBuf) -> Self {
        Self {
            sink: None,
            ipc_path,
        }
    }

    fn kill_all(&mut self) {
        if let Some(mut s) = self.sink.take() {
            let _ = s.kill();
            let _ = s.wait();
        }
        let _ = fs::remove_file(&self.ipc_path);
    }
}

fn has_cmd(cmd: &str) -> bool {
    let Some(path_var) = env::var_os("PATH") else {
        return false;
    };
    #[cfg(windows)]
    let exts: Vec<String> = env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
        .split(';')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect();

    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(cmd);
        if is_executable(&candidate) {
            return true;
        }
        #[cfg(windows)]
        {
            for ext in &exts {
                let with_ext = dir.join(format!("{cmd}{ext}"));
                if with_ext.is_file() {
                    return true;
                }
            }
        }
    }
    false
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn detect_backend() -> Option<Backend> {
    if has_cmd("mpv") {
        Some(Backend::Mpv)
    } else if has_cmd("pacat") {
        Some(Backend::Pacat)
    } else if has_cmd("aplay") {
        Some(Backend::Aplay)
    } else if has_cmd("play") {
        Some(Backend::Play)
    } else if has_cmd("ffplay") {
        Some(Backend::Ffplay)
    } else {
        None
    }
}

fn term_size() -> (usize, usize) {
    if let Ok((c, r)) = terminal::size() {
        if c > 0 && r > 0 {
            return ((c as usize).max(20), (r as usize).max(5));
        }
    }
    let cols = env::var("COLUMNS")
        .ok()
        .and_then(|c| c.parse::<usize>().ok())
        .unwrap_or(80)
        .max(20);
    let rows = env::var("LINES")
        .ok()
        .and_then(|r| r.parse::<usize>().ok())
        .unwrap_or(24)
        .max(5);
    (cols, rows)
}

fn char_display_width(ch: char) -> usize {
    let c = ch as u32;
    if c == 0
        || c == '\r' as u32
        || c < 0x20
        || (0x7F..=0x9F).contains(&c)
        || (0x0300..=0x036F).contains(&c)
        || (0x0591..=0x05BD).contains(&c)
        || (0x0610..=0x061A).contains(&c)
        || (0x064B..=0x065F).contains(&c)
        || (0x0E31..=0x0E31).contains(&c)
        || (0x0E34..=0x0E3A).contains(&c)
        || (0x0E47..=0x0E4E).contains(&c)
        || (0x1AB0..=0x1AFF).contains(&c)
        || (0x1DC0..=0x1DFF).contains(&c)
        || (0x200B..=0x200F).contains(&c)
        || (0x202A..=0x202E).contains(&c)
        || (0x2060..=0x206F).contains(&c)
        || (0x20D0..=0x20FF).contains(&c)
        || (0xFE00..=0xFE0F).contains(&c)
        || (0xFE20..=0xFE2F).contains(&c)
        || c == 0xFEFF
        || (0xE0100..=0xE01EF).contains(&c)
    {
        0
    } else if (0x1100..=0x115F).contains(&c)
        || (0x2E80..=0xA4CF).contains(&c)
        || (0xAC00..=0xD7A3).contains(&c)
        || (0xF900..=0xFAFF).contains(&c)
        || (0xFE10..=0xFE19).contains(&c)
        || (0xFE30..=0xFE6F).contains(&c)
        || (0xFF00..=0xFF60).contains(&c)
        || (0xFFE0..=0xFFE6).contains(&c)
        || (0x1F300..=0x1FAFF).contains(&c)
        || (0x20000..=0x2FFFD).contains(&c)
        || (0x30000..=0x3FFFD).contains(&c)
    {
        2
    } else {
        1
    }
}

fn sanitize_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_esc = false;
    for ch in s.chars() {
        if in_esc {
            if ch.is_ascii_alphabetic() {
                in_esc = false;
            }
            continue;
        }
        match ch {
            '\x1b' => in_esc = true,
            '\n' | '\r' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn extract_year(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    for win in bytes.windows(4) {
        if win.iter().all(|b| b.is_ascii_digit()) {
            if let Ok(yr) = std::str::from_utf8(win) {
                return Some(yr.to_string());
            }
        }
    }
    None
}

fn strip_ansi_len(s: &str) -> usize {
    let mut len = 0;
    let mut in_esc = false;
    for ch in s.chars() {
        if in_esc {
            if ch.is_ascii_alphabetic() {
                in_esc = false;
            }
        } else if ch == '\x1b' {
            in_esc = true;
        } else {
            len += char_display_width(ch);
        }
    }
    len
}

fn truncate_ansi(s: &str, max_w: usize) -> (String, usize) {
    let total_w = strip_ansi_len(s);
    if total_w <= max_w {
        return (s.to_string(), total_w);
    }
    if max_w == 0 {
        return (String::new(), 0);
    }
    let use_ellipsis = max_w >= 4;
    let limit = if use_ellipsis { max_w - 1 } else { max_w };
    let mut out = String::with_capacity(s.len() + 12);
    let mut w = 0usize;
    let mut in_esc = false;
    let mut saw_esc = false;

    for ch in s.chars() {
        if in_esc {
            out.push(ch);
            if ch.is_ascii_alphabetic() {
                in_esc = false;
            }
            continue;
        }
        if ch == '\x1b' {
            in_esc = true;
            saw_esc = true;
            out.push(ch);
            continue;
        }
        let cw = char_display_width(ch);
        if w + cw > limit {
            break;
        }
        out.push(ch);
        w += cw;
    }
    if saw_esc {
        out.push_str("\x1b[0m");
    }
    if use_ellipsis {
        out.push('…');
        w += 1;
    }
    (out, w)
}

fn wrap_ansi_lines(s: &str, max_w: usize, cont_indent: &str) -> Vec<String> {
    if max_w == 0 || strip_ansi_len(s) <= max_w {
        return vec![s.to_string()];
    }

    let indent_w = strip_ansi_len(cont_indent);
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    let mut active_sgr = String::new();
    let mut in_esc = false;
    let mut esc_buf = String::new();

    for ch in s.chars() {
        if in_esc {
            esc_buf.push(ch);
            if ch.is_ascii_alphabetic() {
                in_esc = false;
                cur.push_str(&esc_buf);
                if ch == 'm' {
                    if esc_buf == "\x1b[0m" || esc_buf == "\x1b[m" {
                        active_sgr.clear();
                    } else {
                        active_sgr.push_str(&esc_buf);
                    }
                }
                esc_buf.clear();
            }
            continue;
        }
        if ch == '\x1b' {
            in_esc = true;
            esc_buf.clear();
            esc_buf.push(ch);
            continue;
        }

        let cw = char_display_width(ch);
        if cur_w > 0 && cur_w + cw > max_w {
            if !active_sgr.is_empty() {
                cur.push_str("\x1b[0m");
            }
            out.push(cur);
            cur = String::new();
            cur.push_str(cont_indent);
            cur_w = indent_w;
            if !active_sgr.is_empty() {
                cur.push_str(&active_sgr);
            }
            if ch == ' ' {
                continue;
            }
        }
        cur.push(ch);
        cur_w += cw;
    }

    if !cur.is_empty() || out.is_empty() {
        out.push(cur);
    }
    out
}

fn fmt_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn fmt_samples(count: f64) -> String {
    if count >= 1e6 {
        format!("{:.2}M", count / 1e6)
    } else if count >= 1e3 {
        format!("{}k", (count / 1e3).round() as u64)
    } else {
        format!("{}", count.max(0.0) as u64)
    }
}

fn fmt_time(sec: f64, show_cs: bool) -> String {
    let clamped = sec.max(0.0);
    let s = clamped.floor() as u64;
    let m = s / 60;
    let r = s % 60;
    if !show_cs {
        format!("{m:02}:{r:02}")
    } else {
        let cs = ((clamped - s as f64) * 100.0).floor().min(99.0) as u64;
        format!("{m:02}:{r:02}.{cs:02}")
    }
}

fn open_symphonia(file: &str) -> Option<symphonia::core::probe::ProbeResult> {
    let src = File::open(file).ok()?;
    let mss = MediaSourceStream::new(Box::new(src), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = Path::new(file).extension().and_then(|s| s.to_str()) {
        hint.with_extension(ext);
    }
    get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .ok()
}

fn is_lyric_key(k: &str) -> bool {
    k.starts_with("lyrics")
        || k == "lyric"
        || k == "unsyncedlyrics"
        || k == "unsynced lyrics"
        || k == "uslt"
        || k == "sylt"
        || k == "©lyr"
}

fn append_lyric_tag(meta: &mut Metadata, val: &str) {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return;
    }
    if meta.lyrics.is_empty() {
        meta.lyrics = trimmed.to_string();
        return;
    }
    if meta.lyrics == trimmed || meta.lyrics.contains(trimmed) {
        return;
    }
    if trimmed.contains(&meta.lyrics) {
        meta.lyrics = trimmed.to_string();
        return;
    }
    // Prefer synced lyrics if one tag is synced and the other is plain
    let existing_synced = parse_lyrics_text(&meta.lyrics).kind == LyricsKind::Synced;
    let new_synced = parse_lyrics_text(trimmed).kind == LyricsKind::Synced;
    if new_synced && !existing_synced {
        meta.lyrics = trimmed.to_string();
    } else if !new_synced && existing_synced {
        // Keep existing synced lyrics
    } else {
        meta.lyrics.push('\n');
        meta.lyrics.push_str(trimmed);
    }
}

fn apply_meta_rev(
    rev: &symphonia::core::meta::MetadataRevision,
    meta: &mut Metadata,
    fallback_title: &str,
) {
    for tag in rev.tags() {
        let raw_val = tag.value.to_string();
        let v = raw_val.trim();
        if v.is_empty() {
            continue;
        }
        let k_low = tag.key.trim().to_lowercase();
        match tag.std_key {
            Some(StandardTagKey::TrackTitle) => {
                if meta.title == fallback_title {
                    let clean = sanitize_text(v);
                    if !clean.is_empty() {
                        meta.title = clean;
                    }
                }
            }
            Some(StandardTagKey::Artist) if meta.artist.is_none() => {
                let clean = sanitize_text(v);
                if !clean.is_empty() {
                    meta.artist = Some(clean);
                }
            }
            Some(StandardTagKey::Album) if meta.album.is_none() => {
                let clean = sanitize_text(v);
                if !clean.is_empty() {
                    meta.album = Some(clean);
                }
            }
            Some(StandardTagKey::TrackNumber) if meta.track.is_none() => {
                let clean = sanitize_text(v);
                if !clean.is_empty() {
                    meta.track = Some(clean);
                }
            }
            Some(StandardTagKey::Genre) if meta.genre.is_none() => {
                let clean = sanitize_text(v);
                if !clean.is_empty() {
                    meta.genre = Some(clean);
                }
            }
            Some(StandardTagKey::Date) if meta.year.is_none() => {
                meta.year = extract_year(v);
            }
            Some(StandardTagKey::Lyrics) => {
                append_lyric_tag(meta, v);
            }
            Some(StandardTagKey::ReplayGainTrackGain) => {
                let clean = sanitize_text(v);
                if !clean.is_empty() {
                    meta.replay_gain = clean;
                }
            }
            _ => {
                if is_lyric_key(&k_low) {
                    append_lyric_tag(meta, v);
                } else if k_low == "replaygain_track_gain"
                    || (k_low == "replaygain_album_gain" && meta.replay_gain == "off")
                {
                    let clean = sanitize_text(v);
                    if !clean.is_empty() {
                        meta.replay_gain = clean;
                    }
                } else if k_low == "year" && meta.year.is_none() {
                    meta.year = extract_year(v);
                } else if k_low == "title" && meta.title == fallback_title {
                    let clean = sanitize_text(v);
                    if !clean.is_empty() {
                        meta.title = clean;
                    }
                } else if k_low == "artist" && meta.artist.is_none() {
                    let clean = sanitize_text(v);
                    if !clean.is_empty() {
                        meta.artist = Some(clean);
                    }
                } else if k_low == "album" && meta.album.is_none() {
                    let clean = sanitize_text(v);
                    if !clean.is_empty() {
                        meta.album = Some(clean);
                    }
                } else if k_low == "genre" && meta.genre.is_none() {
                    let clean = sanitize_text(v);
                    if !clean.is_empty() {
                        meta.genre = Some(clean);
                    }
                }
            }
        }
    }
}

fn get_duration(file: &str) -> f64 {
    let Some(probed) = open_symphonia(file) else {
        return 0.0;
    };
    let Some(track) = probed
        .format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
    else {
        return 0.0;
    };
    let cp = &track.codec_params;
    if let (Some(n_frames), Some(tb)) = (cp.n_frames, cp.time_base) {
        let t = tb.calc_time(n_frames);
        return t.seconds as f64 + t.frac;
    }
    if let (Some(n_frames), Some(sr)) = (cp.n_frames, cp.sample_rate) {
        if sr > 0 {
            return n_frames as f64 / sr as f64;
        }
    }
    0.0
}

fn fetch_metadata(file: &str) -> Metadata {
    let mut meta = Metadata::fallback(file);
    let fallback_title = meta.title.clone();
    let file_len = fs::metadata(file).map(|m| m.len()).unwrap_or(0);

    let Some(mut probed) = open_symphonia(file) else {
        return meta;
    };

    let mut visuals_bytes = 0u64;
    if let Some(m) = probed.metadata.get() {
        if let Some(rev) = m.current() {
            apply_meta_rev(rev, &mut meta, &fallback_title);
            for v in rev.visuals() {
                visuals_bytes = visuals_bytes.saturating_add(v.data.len() as u64);
            }
        }
    }
    if let Some(rev) = probed.format.metadata().current() {
        apply_meta_rev(rev, &mut meta, &fallback_title);
        for v in rev.visuals() {
            visuals_bytes = visuals_bytes.saturating_add(v.data.len() as u64);
        }
    }

    if let Some(track) = probed
        .format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
    {
        let cp = &track.codec_params;
        if let Some(sr) = cp.sample_rate {
            meta.sample_rate_num = sr as f64;
            meta.sample_rate = format!("{sr} Hz");
        }
        if let Some(ch) = cp.channels {
            meta.channels = match ch.count() {
                1 => "mono".to_string(),
                2 => "stereo".to_string(),
                n => format!("{n} channels"),
            };
        }
        if let Some(n_frames) = cp.n_frames {
            if let Some(tb) = cp.time_base {
                let t = tb.calc_time(n_frames);
                meta.duration = t.seconds as f64 + t.frac;
            } else if let Some(sr) = cp.sample_rate {
                if sr > 0 {
                    meta.duration = n_frames as f64 / sr as f64;
                }
            }
        }
        let audio_bytes = file_len.saturating_sub(visuals_bytes).max(file_len / 2);
        if meta.duration > 0.1 && audio_bytes > 0 {
            let kbps = ((audio_bytes as f64 * 8.0) / meta.duration / 1000.0).round() as u64;
            if kbps > 0 {
                meta.bitrate = format!("{kbps} kb/s");
            }
        }
        let real_codec = get_codecs()
            .get_codec(cp.codec)
            .map(|d| d.short_name.to_uppercase())
            .or_else(|| {
                Path::new(file)
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|s| s.to_uppercase())
            })
            .unwrap_or_default();
        if !real_codec.is_empty() {
            meta.codec = real_codec;
            meta.encoding = if let Some(bps) = cp.bits_per_sample {
                format!("{} ({bps}-bit)", meta.codec)
            } else {
                meta.codec.clone()
            };
        }
    }

    meta
}

fn dist_sq(a: [u8; 3], b: [u8; 3]) -> i64 {
    let dr = a[0] as i64 - b[0] as i64;
    let dg = a[1] as i64 - b[1] as i64;
    let db = a[2] as i64 - b[2] as i64;
    dr * dr + dg * dg + db * db
}

fn fetch_palette(file: &str, k: usize) -> Vec<PaletteEntry> {
    let Some(mut probed) = open_symphonia(file) else {
        return Vec::new();
    };

    let mut fallback_bytes: Option<Vec<u8>> = None;
    let mut front_bytes: Option<Vec<u8>> = None;

    let mut scan_rev = |rev: &symphonia::core::meta::MetadataRevision| {
        if front_bytes.is_some() {
            return;
        }
        for v in rev.visuals() {
            if v.data.is_empty() {
                continue;
            }
            if v.usage == Some(symphonia::core::meta::StandardVisualKey::FrontCover) {
                front_bytes = Some(v.data.to_vec());
                return;
            }
            if fallback_bytes.is_none() {
                fallback_bytes = Some(v.data.to_vec());
            }
        }
    };

    if let Some(m) = probed.metadata.get() {
        if let Some(rev) = m.current() {
            scan_rev(rev);
        }
    }
    if let Some(rev) = probed.format.metadata().current() {
        scan_rev(rev);
    }

    let Some(raw_img) = front_bytes.or(fallback_bytes) else {
        return Vec::new();
    };

    let Ok(img) = image::load_from_memory(&raw_img) else {
        return Vec::new();
    };
    let rgb = img
        .resize_exact(32, 32, image::imageops::FilterType::Nearest)
        .to_rgb8();
    let buf = rgb.as_raw();
    if buf.len() < 3 * k {
        return Vec::new();
    }

    let pixels: Vec<[u8; 3]> = buf.as_chunks::<3>().0.to_vec();
    let mut centroids = vec![pixels[0]];
    while centroids.len() < k {
        let mut best_px = pixels[0];
        let mut best_d = -1i64;
        for &p in &pixels {
            let min_d = centroids.iter().map(|&c| dist_sq(p, c)).min().unwrap_or(0);
            if min_d > best_d {
                best_d = min_d;
                best_px = p;
            }
        }
        centroids.push(best_px);
    }

    let mut counts = vec![0usize; k];
    for _ in 0..8 {
        let mut sums = vec![[0u64; 3]; k];
        counts.fill(0);
        for &p in &pixels {
            let mut idx = 0;
            let mut best = i64::MAX;
            for (j, &c) in centroids.iter().enumerate() {
                let d = dist_sq(p, c);
                if d < best {
                    best = d;
                    idx = j;
                }
            }
            sums[idx][0] += p[0] as u64;
            sums[idx][1] += p[1] as u64;
            sums[idx][2] += p[2] as u64;
            counts[idx] += 1;
        }
        for j in 0..k {
            if counts[j] > 0 {
                centroids[j] = [
                    (sums[j][0] / counts[j] as u64) as u8,
                    (sums[j][1] / counts[j] as u64) as u8,
                    (sums[j][2] / counts[j] as u64) as u8,
                ];
            }
        }
    }

    let mut res: Vec<PaletteEntry> = centroids
        .into_iter()
        .zip(counts)
        .filter(|(_, c)| *c > 0)
        .map(|(rgb, count)| PaletteEntry { rgb, count })
        .collect();
    res.sort_by_key(|a| std::cmp::Reverse(a.count));
    res
}

fn rgb_to_hsl(rgb: [u8; 3]) -> (f32, f32, f32) {
    let r = rgb[0] as f32 / 255.0;
    let g = rgb[1] as f32 / 255.0;
    let b = rgb[2] as f32 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) * 0.5;
    let d = max - min;
    if d < 1e-5 {
        return (0.0, 0.0, l);
    }
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let h = if (max - r).abs() < 1e-5 {
        ((g - b) / d + if g < b { 6.0 } else { 0.0 }) / 6.0
    } else if (max - g).abs() < 1e-5 {
        ((b - r) / d + 2.0) / 6.0
    } else {
        ((r - g) / d + 4.0) / 6.0
    };
    (h, s.clamp(0.0, 1.0), l.clamp(0.0, 1.0))
}

fn hue_to_rgb(p: f32, q: f32, mut t: f32) -> f32 {
    if t < 0.0 {
        t += 1.0;
    }
    if t > 1.0 {
        t -= 1.0;
    }
    if t < 1.0 / 6.0 {
        p + (q - p) * 6.0 * t
    } else if t < 0.5 {
        q
    } else if t < 2.0 / 3.0 {
        p + (q - p) * (2.0 / 3.0 - t) * 6.0
    } else {
        p
    }
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> [u8; 3] {
    if s < 1e-5 {
        let v = (l * 255.0).round().clamp(0.0, 255.0) as u8;
        return [v, v, v];
    }
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    let r = (hue_to_rgb(p, q, h + 1.0 / 3.0) * 255.0)
        .round()
        .clamp(0.0, 255.0) as u8;
    let g = (hue_to_rgb(p, q, h) * 255.0).round().clamp(0.0, 255.0) as u8;
    let b = (hue_to_rgb(p, q, h - 1.0 / 3.0) * 255.0)
        .round()
        .clamp(0.0, 255.0) as u8;
    [r, g, b]
}

fn rainbow_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 18);
    // Gradien kalem (cyan -> biru -> ungu lembut) ala tokyonight-moon
    let base_h = 0.52f32;
    let range_h = 0.24f32;
    let max_cols = text
        .lines()
        .map(|l| l.chars().count())
        .max()
        .unwrap_or(1)
        .max(1) as f32;
    let total_rows = text.lines().count().max(1) as f32;
    for (row, line) in text.lines().enumerate() {
        for (col, ch) in line.chars().enumerate() {
            if ch.is_whitespace() {
                out.push(ch);
            } else {
                let t = ((col as f32 / max_cols) * 0.75 + (row as f32 / total_rows) * 0.25)
                    .clamp(0.0, 1.0);
                let h = (base_h + t * range_h).rem_euclid(1.0);
                let [r, g, b] = hsl_to_rgb(h, 0.52, 0.74);
                out.push_str(&format!("\x1b[38;2;{r};{g};{b}m{ch}"));
            }
        }
        out.push_str("\x1b[0m\n");
    }
    out
}

fn pick_neon_accent(palette: &[PaletteEntry]) -> [u8; 3] {
    if palette.is_empty() {
        return [56, 224, 255];
    }
    let best = palette
        .iter()
        .max_by(|a, b| {
            let (_, sa, la) = rgb_to_hsl(a.rgb);
            let (_, sb, lb) = rgb_to_hsl(b.rgb);
            let score_a = sa * 1.5 + (0.5 - (la - 0.55).abs()).max(0.0);
            let score_b = sb * 1.5 + (0.5 - (lb - 0.55).abs()).max(0.0);
            score_a
                .partial_cmp(&score_b)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|e| e.rgb)
        .unwrap_or([56, 224, 255]);
    let (h, s, l) = rgb_to_hsl(best);
    if s < 0.10 {
        return [240, 245, 255];
    }
    let neon_s = (s * 1.35).clamp(0.85, 1.0);
    let neon_l = if (0.58..=0.78).contains(&h) {
        l.clamp(0.68, 0.76)
    } else {
        l.clamp(0.62, 0.70)
    };
    hsl_to_rgb(h, neon_s, neon_l)
}

fn render_palette(palette: &[PaletteEntry]) -> String {
    let blocks: String = palette
        .iter()
        .map(|p| {
            format!(
                "\x1b[48;2;{};{};{}m    \x1b[0m",
                p.rgb[0], p.rgb[1], p.rgb[2]
            )
        })
        .collect();
    let hexes: Vec<String> = palette
        .iter()
        .map(|p| {
            format!(
                "\x1b[2m#{:02x}{:02x}{:02x}\x1b[0m",
                p.rgb[0], p.rgb[1], p.rgb[2]
            )
        })
        .collect();
    format!("{blocks}  {}", hexes.join(" "))
}

fn fetch_waveform(file: &str, bars: usize, stop: &AtomicBool) -> (Vec<f32>, f64) {
    if bars == 0 {
        return (Vec::new(), 0.0);
    }
    let Some(mut probed) = open_symphonia(file) else {
        return (Vec::new(), 0.0);
    };
    let Some(track) = probed
        .format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .cloned()
    else {
        return (Vec::new(), 0.0);
    };
    let track_id = track.id;
    let total_frames = track.codec_params.n_frames.unwrap_or(0);
    let mut last_sr = track.codec_params.sample_rate.unwrap_or(44100).max(1) as f64;
    let Ok(mut decoder) = get_codecs().make(&track.codec_params, &DecoderOptions::default()) else {
        return (Vec::new(), 0.0);
    };

    // Accumulate directly into `bars` buckets when `n_frames` is known (low memory)
    let mut bucket_sq = vec![0.0f64; bars];
    let mut bucket_cnt = vec![0u64; bars];
    // Fallback when container omits `n_frames`
    let mut dyn_peaks = Vec::<f32>::new();
    let mut dyn_sum_sq = 0.0f64;
    let mut dyn_cnt = 0u64;
    let dyn_chunk = 2048u64;

    let mut frame_pos = 0u64;
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    while !stop.load(Ordering::Relaxed) {
        let packet = match probed.format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(SymphoniaError::IoError(_)) => break,
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(_) => break,
        };
        let spec = *decoded.spec();
        if spec.rate > 0 {
            last_sr = spec.rate as f64;
        }
        let ch = spec.channels.count().max(1);
        let need_new = sample_buf
            .as_ref()
            .map(|b| b.capacity() < decoded.capacity())
            .unwrap_or(true);
        if need_new {
            sample_buf = Some(SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
        }
        let sbuf = sample_buf.as_mut().unwrap();
        sbuf.copy_interleaved_ref(decoded);
        let samples = sbuf.samples();

        for frame in samples.chunks_exact(ch) {
            let mut mono = 0.0f64;
            for &s in frame {
                if s.is_finite() {
                    mono += s as f64;
                }
            }
            mono /= ch as f64;
            let sq = mono * mono;
            if total_frames > 0 {
                let bi = (((frame_pos as f64) / (total_frames as f64)) * (bars as f64)) as usize;
                let bi = bi.min(bars - 1);
                bucket_sq[bi] += sq;
                bucket_cnt[bi] += 1;
            } else {
                dyn_sum_sq += sq;
                dyn_cnt += 1;
                if dyn_cnt >= dyn_chunk {
                    dyn_peaks.push((dyn_sum_sq / dyn_cnt as f64).sqrt() as f32);
                    dyn_sum_sq = 0.0;
                    dyn_cnt = 0;
                }
            }
            frame_pos += 1;
        }
    }

    let decoded_dur = if frame_pos > 0 && last_sr > 0.0 {
        frame_pos as f64 / last_sr
    } else {
        0.0
    };

    let raw_peaks: Vec<f32> = if total_frames > 0 {
        bucket_sq
            .into_iter()
            .zip(bucket_cnt)
            .map(|(sq, c)| {
                if c > 0 {
                    (sq / c as f64).sqrt() as f32
                } else {
                    0.0
                }
            })
            .collect()
    } else {
        if dyn_cnt > 0 {
            dyn_peaks.push((dyn_sum_sq / dyn_cnt as f64).sqrt() as f32);
        }
        if dyn_peaks.is_empty() {
            return (vec![0.15; bars], decoded_dur);
        }
        resample_waveform(&dyn_peaks, bars)
    };

    let max_peak = raw_peaks.iter().copied().fold(0.001f32, f32::max);
    let wave = raw_peaks
        .into_iter()
        .map(|p| (p / max_peak).clamp(0.08, 1.0))
        .collect();
    (wave, decoded_dur)
}

fn resample_waveform(raw: &[f32], target: usize) -> Vec<f32> {
    if raw.is_empty() || target == 0 {
        return Vec::new();
    }
    if target == raw.len() {
        return raw.to_vec();
    }
    let mut out = Vec::with_capacity(target);
    let src_len = raw.len() as f32;
    let tgt_len = target as f32;
    for i in 0..target {
        let start = ((i as f32 * src_len) / tgt_len).floor() as usize;
        let mut end = (((i + 1) as f32 * src_len) / tgt_len).ceil() as usize;
        if end <= start {
            end = start + 1;
        }
        let end = end.min(raw.len());
        let peak = raw[start..end].iter().copied().fold(0.0f32, f32::max);
        out.push(peak);
    }
    out
}

fn parse_timestamp(tag: &str) -> Option<f64> {
    let normalized = tag.trim().replace(',', ".");
    let tag = normalized.as_str();
    let mut parts = tag.split(':');
    let p0 = parts.next()?;
    let p1 = parts.next()?;
    let p2 = parts.next();
    if parts.next().is_some() {
        return None;
    }

    if p0.is_empty() || !p0.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }

    match p2 {
        None => {
            if p1.is_empty() {
                return None;
            }
            let (sec_int, sec_frac) = match p1.split_once('.') {
                Some((a, b)) => (a, Some(b)),
                None => (p1, None),
            };
            if sec_int.is_empty() || !sec_int.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            if let Some(f) = sec_frac {
                if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
            }
            let m: f64 = p0.parse().ok()?;
            let s: f64 = p1.parse().ok()?;
            Some(m * 60.0 + s)
        }
        Some(c) => {
            if p1.is_empty() || !p1.bytes().all(|b| b.is_ascii_digit()) || c.is_empty() {
                return None;
            }
            if let Some((sec_int, sec_frac)) = c.split_once('.') {
                if sec_int.is_empty()
                    || !sec_int.bytes().all(|b| b.is_ascii_digit())
                    || sec_frac.is_empty()
                    || !sec_frac.bytes().all(|b| b.is_ascii_digit())
                {
                    return None;
                }
                let h: f64 = p0.parse().ok()?;
                let m: f64 = p1.parse().ok()?;
                let s: f64 = c.parse().ok()?;
                Some(h * 3600.0 + m * 60.0 + s)
            } else if c.bytes().all(|b| b.is_ascii_digit()) && (c.len() == 2 || c.len() == 3) {
                let m: f64 = p0.parse().ok()?;
                let s: f64 = p1.parse().ok()?;
                let frac: f64 = c.parse().ok()?;
                let scale = if c.len() == 2 { 100.0 } else { 1000.0 };
                Some(m * 60.0 + s + frac / scale)
            } else {
                None
            }
        }
    }
}

fn find_ts_spans(s: &str, open_ch: char, close_ch: char) -> Vec<(usize, usize, f64)> {
    let mut spans = Vec::new();
    let mut pos = 0;
    while pos < s.len() {
        let Some(rel_open) = s[pos..].find(open_ch) else {
            break;
        };
        let open = pos + rel_open;
        let after_open = open + open_ch.len_utf8();
        let Some(rel_close) = s[after_open..].find(close_ch) else {
            break;
        };
        let close = after_open + rel_close;
        let tag = &s[after_open..close];
        if let Some(t) = parse_timestamp(tag) {
            let end = close + close_ch.len_utf8();
            spans.push((open, end, t));
            pos = end;
        } else {
            pos = after_open;
        }
    }
    spans
}

fn parse_word_segments(
    body: &str,
    open_ch: char,
    close_ch: char,
    default_t: f64,
) -> Option<Vec<LyricWord>> {
    let spans = find_ts_spans(body, open_ch, close_ch);
    if spans.is_empty() {
        return None;
    }

    let mut words: Vec<LyricWord> = Vec::new();
    let prefix = &body[..spans[0].0];
    if !prefix.trim().is_empty() {
        words.push(LyricWord {
            t: default_t,
            text: prefix.to_string(),
        });
    }

    for i in 0..spans.len() {
        let (_, end, t) = spans[i];
        let next_start = if i + 1 < spans.len() {
            spans[i + 1].0
        } else {
            body.len()
        };
        let chunk = &body[end..next_start];
        if chunk.is_empty() {
            continue;
        }
        if chunk.trim().is_empty() {
            if let Some(prev) = words.last_mut() {
                if !prev.text.ends_with(char::is_whitespace) {
                    prev.text.push_str(chunk);
                }
            }
            continue;
        }
        words.push(LyricWord {
            t,
            text: chunk.to_string(),
        });
    }

    if let Some(first) = words.first_mut() {
        first.text = first.text.trim_start().to_string();
    }
    if let Some(last) = words.last_mut() {
        last.text = last.text.trim_end().to_string();
    }
    words.retain(|w| !w.text.is_empty());

    if words.is_empty() {
        None
    } else {
        Some(words)
    }
}

fn is_lrc_meta_line(line: &str) -> bool {
    let t = line.trim();
    if !(t.starts_with('[') && t.ends_with(']')) {
        return false;
    }
    let inner = &t[1..t.len() - 1];
    let Some((tag, _)) = inner.split_once(':') else {
        return false;
    };
    matches!(
        tag.trim().to_ascii_lowercase().as_str(),
        "ti" | "ar"
            | "al"
            | "au"
            | "by"
            | "offset"
            | "length"
            | "re"
            | "ve"
            | "id"
            | "la"
            | "title"
            | "artist"
            | "album"
            | "tool"
            | "total"
            | "author"
            | "hash"
            | "sign"
            | "qq"
            | "kana"
            | "composer"
            | "lyricist"
    )
}

fn parse_lrc_offset(line: &str) -> Option<f64> {
    let t = line.trim();
    if !(t.starts_with('[') && t.ends_with(']')) {
        return None;
    }
    let inner = &t[1..t.len() - 1];
    let (tag, val) = inner.split_once(':')?;
    if !tag.trim().eq_ignore_ascii_case("offset") {
        return None;
    }
    let v = val.trim();
    let v = v
        .strip_suffix("ms")
        .or_else(|| v.strip_suffix("MS"))
        .unwrap_or(v)
        .trim();
    v.parse::<f64>().ok().map(|ms| ms / 1000.0)
}

fn parse_lyrics_text(raw: &str) -> LyricsData {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    if raw.trim().is_empty() {
        return LyricsData::empty();
    }

    let mut synced = Vec::new();
    let mut plain = Vec::new();
    let mut offset_sec = 0.0f64;

    for line in raw.lines() {
        if let Some(off) = parse_lrc_offset(line) {
            offset_sec = off;
            continue;
        }

        let b_spans = find_ts_spans(line, '[', ']');
        if b_spans.is_empty() {
            let a_spans = find_ts_spans(line, '<', '>');
            if !a_spans.is_empty() {
                if let Some(words) = parse_word_segments(line, '<', '>', a_spans[0].2) {
                    let line_t = words[0].t;
                    let text: String = words.iter().map(|w| w.text.as_str()).collect();
                    synced.push(LyricLine {
                        t: line_t,
                        text,
                        words,
                    });
                }
                continue;
            }
            if !is_lrc_meta_line(line) {
                let text = sanitize_text(line);
                if !text.is_empty() {
                    plain.push(LyricLine {
                        t: 0.0,
                        text,
                        words: Vec::new(),
                    });
                }
            }
            continue;
        }

        let mut leading_ts = Vec::new();
        let mut cursor = 0usize;
        let mut body_start = 0usize;
        for &(start, end, t) in &b_spans {
            if line[cursor..start].trim().is_empty() {
                leading_ts.push(t);
                cursor = end;
                body_start = end;
            } else {
                break;
            }
        }

        if leading_ts.is_empty() {
            let text = sanitize_text(line);
            if !text.is_empty() {
                plain.push(LyricLine {
                    t: 0.0,
                    text,
                    words: Vec::new(),
                });
            }
            continue;
        }

        let body = &line[body_start..];
        let inner_b = find_ts_spans(body, '[', ']');
        let inner_a = find_ts_spans(body, '<', '>');
        let first_lead_t = leading_ts[0];

        let parsed_words = if !inner_a.is_empty() {
            parse_word_segments(body, '<', '>', first_lead_t)
        } else if !inner_b.is_empty()
            && inner_b
                .iter()
                .any(|&(_, end, _)| !body[end..].trim().is_empty())
        {
            parse_word_segments(body, '[', ']', first_lead_t)
        } else {
            None
        };

        if let Some(base_words) = parsed_words {
            let text: String = base_words.iter().map(|w| w.text.as_str()).collect();
            for &lead_t in &leading_ts {
                let delta = lead_t - first_lead_t;
                let words = base_words
                    .iter()
                    .map(|w| LyricWord {
                        t: (w.t + delta).max(0.0),
                        text: w.text.clone(),
                    })
                    .collect();
                synced.push(LyricLine {
                    t: lead_t,
                    text: text.clone(),
                    words,
                });
            }
        } else {
            let clean_body = if !inner_b.is_empty() {
                let mut tmp = String::with_capacity(body.len());
                let mut pos = 0usize;
                for &(start, end, _) in &inner_b {
                    tmp.push_str(&body[pos..start]);
                    pos = end;
                }
                tmp.push_str(&body[pos..]);
                tmp
            } else {
                body.to_string()
            };
            let text = sanitize_text(&clean_body);
            for &lead_t in &leading_ts {
                synced.push(LyricLine {
                    t: lead_t,
                    text: text.clone(),
                    words: Vec::new(),
                });
            }
        }
    }

    if !synced.is_empty() {
        if offset_sec != 0.0 {
            for l in &mut synced {
                l.t = (l.t - offset_sec).max(0.0);
                for w in &mut l.words {
                    w.t = (w.t - offset_sec).max(0.0);
                }
            }
        }
        synced.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
        LyricsData {
            kind: LyricsKind::Synced,
            lines: synced,
        }
    } else if !plain.is_empty() {
        LyricsData {
            kind: LyricsKind::Plain,
            lines: plain,
        }
    } else {
        LyricsData::empty()
    }
}

fn load_lyrics(file: &str, embedded: &str) -> LyricsData {
    let base = Path::new(file);
    for ext in ["lrc", "LRC", "elrc", "ELRC"] {
        let lrc_path = base.with_extension(ext);
        if lrc_path.is_file() {
            if let Ok(raw) = fs::read_to_string(&lrc_path) {
                let parsed = parse_lyrics_text(&raw);
                if parsed.kind != LyricsKind::None {
                    return parsed;
                }
            }
        }
    }
    parse_lyrics_text(embedded)
}

fn render_word_line(words: &[LyricWord], elapsed: f64, accent: [u8; 3]) -> String {
    let [nr, ng, nb] = accent;
    let sr = ((nr as f32) * 0.72).round() as u8;
    let sg = ((ng as f32) * 0.72).round() as u8;
    let sb = ((nb as f32) * 0.72).round() as u8;
    let active_w = words.iter().rposition(|w| w.t <= elapsed);
    let mut out = String::new();

    for (i, w) in words.iter().enumerate() {
        let lead_len = w.text.len() - w.text.trim_start().len();
        let trail_start = w.text.trim_end().len();
        if trail_start <= lead_len {
            out.push_str(&w.text);
            continue;
        }
        let (lead, rest) = w.text.split_at(lead_len);
        let (core, trail) = rest.split_at(trail_start - lead_len);

        match active_w {
            Some(aw) if i < aw => {
                out.push_str(&format!("\x1b[0;38;2;{sr};{sg};{sb}m{}\x1b[0m", w.text));
            }
            Some(aw) if i == aw => {
                if !lead.is_empty() {
                    out.push_str(lead);
                }
                if !core.is_empty() {
                    out.push_str(&format!("\x1b[1;4;38;2;{nr};{ng};{nb}m{core}\x1b[0m"));
                }
                if !trail.is_empty() {
                    out.push_str(trail);
                }
            }
            _ => {
                out.push_str(&format!("\x1b[0;38;2;145;145;158m{}\x1b[0m", w.text));
            }
        }
    }
    out
}

fn push_wrapped_lyric_view(
    lines: &mut Vec<String>,
    items: Vec<String>,
    active_idx: usize,
    avail: usize,
    max_w: usize,
) {
    if items.is_empty() || avail == 0 {
        return;
    }
    let wrapped: Vec<Vec<String>> = items
        .into_iter()
        .map(|s| wrap_ansi_lines(&s, max_w, "   "))
        .collect();
    let cur_i = active_idx.min(wrapped.len().saturating_sub(1));

    let mut start = cur_i;
    let mut end = cur_i + 1;
    let mut used = wrapped[cur_i].len();

    let target_before = avail / 3;
    let mut before_rows = 0usize;
    while start > 0 && before_rows + wrapped[start - 1].len() <= target_before {
        let len = wrapped[start - 1].len();
        if used + len > avail {
            break;
        }
        start -= 1;
        used += len;
        before_rows += len;
    }
    while end < wrapped.len() && used + wrapped[end].len() <= avail {
        used += wrapped[end].len();
        end += 1;
    }
    while start > 0 && used + wrapped[start - 1].len() <= avail {
        start -= 1;
        used += wrapped[start].len();
    }

    for group in &wrapped[start..end] {
        for wl in group {
            lines.push(wl.clone());
        }
    }
}

fn render_vu_meter(peak_l: f32, peak_r: f32) -> String {
    let w = 5usize;
    let fill_l = (peak_l * w as f32).round().clamp(0.0, w as f32) as usize;
    let fill_r = (peak_r * w as f32).round().clamp(0.0, w as f32) as usize;
    let left_clip = if peak_l >= 0.99 { '!' } else { ' ' };
    let right_clip = if peak_r >= 0.99 { '!' } else { ' ' };
    format!(
        "[{}{}{}|{}{}{}]",
        left_clip,
        " ".repeat(w - fill_l),
        "=".repeat(fill_l),
        "=".repeat(fill_r),
        " ".repeat(w - fill_r),
        right_clip
    )
}

fn send_mpv_cmd(ipc_path: &Path, json_cmd: &str) {
    #[cfg(unix)]
    {
        if !ipc_path.exists() {
            return;
        }
        if let Ok(mut stream) = UnixStream::connect(ipc_path) {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(120)));
            let _ = writeln!(stream, "{json_cmd}");
            let _ = stream.flush();
        }
    }
    #[cfg(windows)]
    {
        if let Ok(mut pipe) = fs::OpenOptions::new().write(true).open(ipc_path) {
            let _ = writeln!(pipe, "{json_cmd}");
            let _ = pipe.flush();
        }
    }
}

enum KeyEvent {
    Char(char),
    Space,
    Enter,
    Esc,
    Tab,
    Backspace,
    Home,
    End,
    Up,
    Down,
    Left,
    Right,
    CtrlLeft,
    CtrlRight,
    CtrlL,
    CtrlC,
}

fn spawn_input_reader(tx: mpsc::Sender<KeyEvent>, stop: Arc<AtomicBool>) {
    thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            if event::poll(Duration::from_millis(20)).unwrap_or(false) {
                if let Ok(Event::Key(k)) = event::read() {
                    let is_repeat = k.kind == KeyEventKind::Repeat;
                    if k.kind != KeyEventKind::Press && !is_repeat {
                        continue;
                    }
                    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
                    let ev = match k.code {
                        KeyCode::Char('c' | 'C') if ctrl && !is_repeat => Some(KeyEvent::CtrlC),
                        KeyCode::Char('l' | 'L') if ctrl && !is_repeat => Some(KeyEvent::CtrlL),
                        KeyCode::Char(' ') if !is_repeat => Some(KeyEvent::Space),
                        KeyCode::Enter if !is_repeat => Some(KeyEvent::Enter),
                        KeyCode::Esc if !is_repeat => Some(KeyEvent::Esc),
                        KeyCode::Tab if !is_repeat => Some(KeyEvent::Tab),
                        KeyCode::Backspace => Some(KeyEvent::Backspace),
                        KeyCode::Home if !is_repeat => Some(KeyEvent::Home),
                        KeyCode::End if !is_repeat => Some(KeyEvent::End),
                        KeyCode::Up => Some(KeyEvent::Up),
                        KeyCode::Down => Some(KeyEvent::Down),
                        KeyCode::Left if ctrl && !is_repeat => Some(KeyEvent::CtrlLeft),
                        KeyCode::Right if ctrl && !is_repeat => Some(KeyEvent::CtrlRight),
                        KeyCode::Left => Some(KeyEvent::Left),
                        KeyCode::Right => Some(KeyEvent::Right),
                        KeyCode::Char(c) if matches!(c, '+' | '=' | '-' | '_') || !is_repeat => {
                            Some(KeyEvent::Char(c))
                        }
                        _ => None,
                    };
                    if let Some(e) = ev {
                        let _ = tx.send(e);
                    }
                }
            }
        }
    });
}

fn sort_queue(mut list: Vec<String>, mode: Option<&str>) -> Vec<String> {
    let Some(m) = mode else {
        return list;
    };
    match m {
        "random" | "rand" | "shuffle" => {
            shuffle_vec(&mut list);
        }
        "az" | "a-z" | "asc" => {
            list.sort_by(|a, b| {
                let na = Path::new(a)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(a)
                    .to_lowercase();
                let nb = Path::new(b)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(b)
                    .to_lowercase();
                na.cmp(&nb)
            });
        }
        "za" | "z-a" | "desc" => {
            list.sort_by(|a, b| {
                let na = Path::new(a)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(a)
                    .to_lowercase();
                let nb = Path::new(b)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(b)
                    .to_lowercase();
                nb.cmp(&na)
            });
        }
        "longest" | "dur-desc" | "terlama" => {
            println!(
                "\x1b[2mSorting {} tracks by duration (longest)...\x1b[0m",
                list.len()
            );
            let mut cached: Vec<(String, f64)> = list
                .into_iter()
                .map(|f| {
                    let d = get_duration(&f);
                    (f, d)
                })
                .collect();
            cached.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            return cached.into_iter().map(|(f, _)| f).collect();
        }
        "shortest" | "dur-asc" | "terpendek" => {
            println!(
                "\x1b[2mSorting {} tracks by duration (shortest)...\x1b[0m",
                list.len()
            );
            let mut cached: Vec<(String, f64)> = list
                .into_iter()
                .map(|f| {
                    let d = get_duration(&f);
                    (f, d)
                })
                .collect();
            cached.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
            return cached.into_iter().map(|(f, _)| f).collect();
        }
        _ => {}
    }
    list
}

fn is_valid_sort_mode(m: &str) -> bool {
    matches!(
        m,
        "random"
            | "rand"
            | "shuffle"
            | "az"
            | "a-z"
            | "asc"
            | "za"
            | "z-a"
            | "desc"
            | "longest"
            | "dur-desc"
            | "terlama"
            | "shortest"
            | "dur-asc"
            | "terpendek"
    )
}

fn shuffle_vec(list: &mut [String]) {
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e3779b97f4a7c15)
        ^ (std::process::id() as u64).rotate_left(17);
    if seed == 0 {
        seed = 0x9e3779b97f4a7c15;
    }
    for i in (1..list.len()).rev() {
        // xorshift64*
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        let r = seed.wrapping_mul(0x2545F4914F6CDD1D);
        let j = (r >> 32) as usize % (i + 1);
        list.swap(i, j);
    }
}

fn spawn_child_watcher(
    child: Child,
    procs: Arc<Mutex<ActiveProcs>>,
    stopped: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    generation: u64,
    cur_gen: Arc<AtomicU64>,
    done_tx: mpsc::Sender<u64>,
) {
    procs.lock().unwrap().sink = Some(child);
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(80));
        if stopped.load(Ordering::Relaxed) || cur_gen.load(Ordering::Relaxed) != generation {
            break;
        }
        let exited = {
            let mut p = procs.lock().unwrap();
            match p.sink.as_mut() {
                Some(c) => matches!(c.try_wait(), Ok(Some(_)) | Err(_)),
                None => true,
            }
        };
        if exited && !paused.load(Ordering::Relaxed) {
            let _ = done_tx.send(generation);
            break;
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn start_playback(
    backend: Backend,
    file: &str,
    offset: f64,
    volume_pct: Arc<AtomicU32>,
    muted: Arc<AtomicBool>,
    procs: Arc<Mutex<ActiveProcs>>,
    state: Arc<Mutex<TrackState>>,
    stopped: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    generation: u64,
    cur_gen: Arc<AtomicU64>,
    done_tx: mpsc::Sender<u64>,
) {
    let ipc_path = {
        let mut p = procs.lock().unwrap();
        p.kill_all();
        p.ipc_path.clone()
    };
    let offset_str = format!("{offset:.3}");

    match backend {
        Backend::Mpv => {
            let vol = volume_pct.load(Ordering::Relaxed);
            let mute_str = if muted.load(Ordering::Relaxed) {
                "yes"
            } else {
                "no"
            };
            if let Ok(child) = Command::new("mpv")
                .args([
                    "--no-video",
                    "--really-quiet",
                    &format!("--input-ipc-server={}", ipc_path.display()),
                    &format!("--start={offset_str}"),
                    &format!("--volume={vol}"),
                    &format!("--mute={mute_str}"),
                    "--",
                    file,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                spawn_child_watcher(child, procs, stopped, paused, generation, cur_gen, done_tx);
            }
        }
        Backend::Ffplay => {
            let vol = if muted.load(Ordering::Relaxed) {
                0
            } else {
                volume_pct.load(Ordering::Relaxed).min(100)
            };
            if let Ok(child) = Command::new("ffplay")
                .args([
                    "-nodisp",
                    "-autoexit",
                    "-loglevel",
                    "quiet",
                    "-volume",
                    &vol.to_string(),
                    "-ss",
                    &offset_str,
                    "-i",
                    file,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                spawn_child_watcher(child, procs, stopped, paused, generation, cur_gen, done_tx);
            }
        }
        Backend::Pacat | Backend::Aplay | Backend::Play => {
            let sink = match backend {
                Backend::Pacat => Command::new("pacat")
                    .args([
                        "--format=s16le",
                        "--rate=44100",
                        "--channels=2",
                        "--latency-msec=40",
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn(),
                Backend::Aplay => Command::new("aplay")
                    .args([
                        "-f",
                        "S16_LE",
                        "-r",
                        "44100",
                        "-c",
                        "2",
                        "-q",
                        "--buffer-time=50000",
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn(),
                _ => Command::new("play")
                    .args([
                        "-t", "raw", "-e", "signed", "-b", "16", "-r", "44100", "-c", "2",
                        "--buffer", "4096", "-q", "-",
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn(),
            };

            let Ok(mut sink_child) = sink else {
                return;
            };
            let sink_in = sink_child.stdin.take();
            procs.lock().unwrap().sink = Some(sink_child);

            let file_owned = file.to_string();
            thread::spawn(move || {
                let Some(mut writer) = sink_in else {
                    return;
                };
                let Some(mut probed) = open_symphonia(&file_owned) else {
                    return;
                };
                let Some(track) = probed
                    .format
                    .tracks()
                    .iter()
                    .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
                    .cloned()
                else {
                    return;
                };
                let track_id = track.id;
                let Ok(mut decoder) =
                    get_codecs().make(&track.codec_params, &DecoderOptions::default())
                else {
                    return;
                };

                if offset > 0.05 {
                    let seek_res = probed.format.seek(
                        SeekMode::Accurate,
                        SeekTo::Time {
                            time: Time::from(offset),
                            track_id: Some(track_id),
                        },
                    );
                    if seek_res.is_ok() {
                        decoder.reset();
                    }
                }

                let mut sample_buf: Option<SampleBuffer<i16>> = None;
                let mut pcm_bytes = Vec::<u8>::with_capacity(8192);
                let out_sr = 44100.0f64;
                let mut src_pos = 0.0f64;
                let mut reached_eof = false;

                loop {
                    if stopped.load(Ordering::Relaxed)
                        || cur_gen.load(Ordering::Relaxed) != generation
                        || paused.load(Ordering::Relaxed)
                    {
                        break;
                    }
                    let packet = match probed.format.next_packet() {
                        Ok(p) => p,
                        Err(SymphoniaError::ResetRequired) => {
                            decoder.reset();
                            continue;
                        }
                        Err(SymphoniaError::IoError(_)) => {
                            reached_eof = true;
                            break;
                        }
                        Err(_) => {
                            reached_eof = true;
                            break;
                        }
                    };
                    if packet.track_id() != track_id {
                        continue;
                    }
                    let decoded = match decoder.decode(&packet) {
                        Ok(d) => d,
                        Err(SymphoniaError::ResetRequired) => {
                            decoder.reset();
                            continue;
                        }
                        Err(SymphoniaError::DecodeError(_)) => continue,
                        Err(_) => {
                            reached_eof = true;
                            break;
                        }
                    };

                    let spec = *decoded.spec();
                    let ch = spec.channels.count().max(1);
                    let in_sr = spec.rate.max(1) as f64;
                    let need_new = sample_buf
                        .as_ref()
                        .map(|b| b.capacity() < decoded.capacity())
                        .unwrap_or(true);
                    if need_new {
                        sample_buf =
                            Some(SampleBuffer::<i16>::new(decoded.capacity() as u64, spec));
                    }
                    let sbuf = sample_buf.as_mut().unwrap();
                    sbuf.copy_interleaved_ref(decoded);
                    let samples = sbuf.samples();
                    let frames = samples.len() / ch;
                    if frames == 0 {
                        continue;
                    }

                    let is_muted = muted.load(Ordering::Relaxed);
                    let vol_pct = volume_pct.load(Ordering::Relaxed);
                    let mut max_l = 0.0f32;
                    let mut max_r = 0.0f32;
                    let mut clips = 0u64;
                    pcm_bytes.clear();

                    let step = in_sr / out_sr;
                    while src_pos < frames as f64 {
                        let i0 = src_pos as usize;
                        let i1 = (i0 + 1).min(frames - 1);
                        let frac = src_pos - i0 as f64;

                        let l0 = samples[i0 * ch] as f64;
                        let r0 = if ch >= 2 {
                            samples[i0 * ch + 1] as f64
                        } else {
                            l0
                        };
                        let l1 = samples[i1 * ch] as f64;
                        let r1 = if ch >= 2 {
                            samples[i1 * ch + 1] as f64
                        } else {
                            l1
                        };

                        let (mut l, mut r) = if is_muted {
                            (0i32, 0i32)
                        } else {
                            (
                                (l0 + (l1 - l0) * frac).round() as i32,
                                (r0 + (r1 - r0) * frac).round() as i32,
                            )
                        };
                        if !is_muted && vol_pct != 100 {
                            l = (l * vol_pct as i32) / 100;
                            r = (r * vol_pct as i32) / 100;
                        }
                        if l > 32767 {
                            l = 32767;
                            clips += 1;
                        } else if l < -32768 {
                            l = -32768;
                            clips += 1;
                        }
                        if r > 32767 {
                            r = 32767;
                            clips += 1;
                        } else if r < -32768 {
                            r = -32768;
                            clips += 1;
                        }

                        let al = l.unsigned_abs() as f32 / 32768.0;
                        let ar = r.unsigned_abs() as f32 / 32768.0;
                        if al > max_l {
                            max_l = al;
                        }
                        if ar > max_r {
                            max_r = ar;
                        }

                        pcm_bytes.extend_from_slice(&(l as i16).to_le_bytes());
                        pcm_bytes.extend_from_slice(&(r as i16).to_le_bytes());
                        src_pos += step;
                    }
                    src_pos -= frames as f64;

                    {
                        let mut st = state.lock().unwrap();
                        st.vu_l = max_l;
                        st.vu_r = max_r;
                        let peak = max_l.max(max_r).max(0.0001);
                        st.headroom_db = Some((-20.0 * peak.log10()).max(0.0));
                        st.clip_count += clips;
                    }

                    if !pcm_bytes.is_empty() && writer.write_all(&pcm_bytes).is_err() {
                        break;
                    }
                }

                drop(writer);
                // Let the audio sink drain its buffered tail before signaling track completion.
                if reached_eof {
                    let drain_deadline = Instant::now() + Duration::from_secs(3);
                    while Instant::now() < drain_deadline {
                        if stopped.load(Ordering::Relaxed)
                            || cur_gen.load(Ordering::Relaxed) != generation
                            || paused.load(Ordering::Relaxed)
                        {
                            return;
                        }
                        let exited = {
                            let mut p = procs.lock().unwrap();
                            match p.sink.as_mut() {
                                Some(c) => matches!(c.try_wait(), Ok(Some(_)) | Err(_)),
                                None => true,
                            }
                        };
                        if exited {
                            break;
                        }
                        thread::sleep(Duration::from_millis(25));
                    }
                }

                if !stopped.load(Ordering::Relaxed)
                    && cur_gen.load(Ordering::Relaxed) == generation
                    && !paused.load(Ordering::Relaxed)
                {
                    let _ = done_tx.send(generation);
                }
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn play_track(
    backend: Backend,
    queue: &mut [String],
    idx: usize,
    no_viz: bool,
    initial_offset: f64,
    loop_mode: &mut LoopMode,
    show_lyrics: &mut bool,
    lyrics_only: &mut bool,
    volume_pct: Arc<AtomicU32>,
    muted: Arc<AtomicBool>,
    seek_step: &mut u64,
    last_line_widths: &mut Vec<usize>,
    last_frame: &mut String,
    last_size: &mut (usize, usize),
    key_rx: &mpsc::Receiver<KeyEvent>,
) -> TrackAction {
    let file = queue[idx].clone();
    let total = queue.len();
    let ext = Path::new(&file)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_uppercase();
    #[cfg(unix)]
    let ipc_path = env::temp_dir().join(format!("hear-mpv-{}.sock", std::process::id()));
    #[cfg(windows)]
    let ipc_path = PathBuf::from(format!(r"\\.\pipe\hear-mpv-{}", std::process::id()));

    let state = Arc::new(Mutex::new(TrackState {
        meta: Metadata::fallback(&file),
        meta_loaded: false,
        palette: Vec::new(),
        accent: [56, 224, 255],
        lyrics: load_lyrics(&file, ""),
        waveform: Vec::new(),
        vu_l: 0.0,
        vu_r: 0.0,
        headroom_db: None,
        clip_count: 0,
    }));

    let procs = Arc::new(Mutex::new(ActiveProcs::new(ipc_path.clone())));
    let stopped = Arc::new(AtomicBool::new(false));
    let paused = Arc::new(AtomicBool::new(false));
    let cur_gen = Arc::new(AtomicU64::new(1));
    let (done_tx, done_rx) = mpsc::channel::<u64>();

    {
        let st = Arc::clone(&state);
        let f = file.clone();
        let stop = Arc::clone(&stopped);
        thread::spawn(move || {
            let mut m = fetch_metadata(&f);
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let mut s = st.lock().unwrap();
            let emb = m.lyrics.clone();
            if m.duration <= 0.1 && s.meta.duration > 0.1 {
                m.duration = s.meta.duration;
                if m.bitrate.is_empty() && !s.meta.bitrate.is_empty() {
                    m.bitrate = s.meta.bitrate.clone();
                }
            }
            s.meta = m;
            s.meta_loaded = true;
            if s.lyrics.kind == LyricsKind::None && !emb.is_empty() {
                s.lyrics = parse_lyrics_text(&emb);
            }
        });
    }
    {
        let st = Arc::clone(&state);
        let f = file.clone();
        let stop = Arc::clone(&stopped);
        thread::spawn(move || {
            let p = fetch_palette(&f, 4);
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let acc = pick_neon_accent(&p);
            let mut s = st.lock().unwrap();
            s.palette = p;
            s.accent = acc;
        });
    }
    if !no_viz {
        let st = Arc::clone(&state);
        let f = file.clone();
        let stop = Arc::clone(&stopped);
        thread::spawn(move || {
            let (w, decoded_dur) = fetch_waveform(&f, 64, &stop);
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let mut s = st.lock().unwrap();
            s.waveform = w;
            if s.meta.duration <= 0.1 && decoded_dur > 0.1 {
                s.meta.duration = decoded_dur;
                if s.meta.bitrate.is_empty() && s.meta.file_size_bytes > 0 {
                    let kbps = ((s.meta.file_size_bytes as f64 * 8.0) / decoded_dur / 1000.0)
                        .round() as u64;
                    if kbps > 0 {
                        s.meta.bitrate = format!("{kbps} kb/s");
                    }
                }
            }
        });
    }

    let mut offset = initial_offset.max(0.0);
    let mut started_at = Instant::now();
    let mut editing_seek = false;
    let mut seek_input = String::new();
    let mut show_queue = false;
    let mut queue_cursor = idx;
    let mut status_msg: Option<(String, Instant)> = None;
    let mut plain_scroll = 0usize;
    let mut quit = false;

    start_playback(
        backend,
        &file,
        offset,
        Arc::clone(&volume_pct),
        Arc::clone(&muted),
        Arc::clone(&procs),
        Arc::clone(&state),
        Arc::clone(&stopped),
        Arc::clone(&paused),
        1,
        Arc::clone(&cur_gen),
        done_tx.clone(),
    );

    let mut last_render = Instant::now() - Duration::from_millis(100);

    let seek_to_abs = |target_raw: f64,
                       dur: f64,
                       offset: &mut f64,
                       started_at: &mut Instant,
                       paused: &Arc<AtomicBool>,
                       cur_gen: &Arc<AtomicU64>,
                       procs: &Arc<Mutex<ActiveProcs>>,
                       state: &Arc<Mutex<TrackState>>,
                       stopped: &Arc<AtomicBool>,
                       volume_pct: &Arc<AtomicU32>,
                       muted: &Arc<AtomicBool>,
                       done_tx: &mpsc::Sender<u64>,
                       ipc_path: &Path,
                       backend: Backend,
                       file: &str| {
        let target = if dur > 0.0 {
            target_raw.clamp(0.0, dur)
        } else {
            target_raw.max(0.0)
        };
        *offset = target;
        *started_at = Instant::now();
        if backend == Backend::Mpv {
            send_mpv_cmd(
                ipc_path,
                &format!(r#"{{"command":["seek",{target:.3},"absolute"]}}"#),
            );
        } else if !paused.load(Ordering::Relaxed) {
            let g = cur_gen.fetch_add(1, Ordering::Relaxed) + 1;
            start_playback(
                backend,
                file,
                *offset,
                Arc::clone(volume_pct),
                Arc::clone(muted),
                Arc::clone(procs),
                Arc::clone(state),
                Arc::clone(stopped),
                Arc::clone(paused),
                g,
                Arc::clone(cur_gen),
                done_tx.clone(),
            );
        }
    };

    loop {
        if let Ok(gen) = done_rx.try_recv() {
            if gen == cur_gen.load(Ordering::Relaxed) && !paused.load(Ordering::Relaxed) {
                break;
            }
        }

        if let Some((_, until)) = &status_msg {
            if Instant::now() >= *until {
                status_msg = None;
            }
        }

        while let Ok(ev) = key_rx.try_recv() {
            if editing_seek {
                match ev {
                    KeyEvent::Esc => {
                        editing_seek = false;
                        seek_input.clear();
                    }
                    KeyEvent::Enter => {
                        if let Ok(v) = seek_input.parse::<u64>() {
                            if v > 0 {
                                *seek_step = v;
                            }
                        }
                        editing_seek = false;
                        seek_input.clear();
                    }
                    KeyEvent::Backspace => {
                        seek_input.pop();
                    }
                    KeyEvent::Char(c) if c.is_ascii_digit() && seek_input.len() < 4 => {
                        seek_input.push(c);
                    }
                    KeyEvent::CtrlC => {
                        quit = true;
                    }
                    _ => {}
                }
                last_render = Instant::now() - Duration::from_millis(100);
                continue;
            }

            if show_queue {
                match ev {
                    KeyEvent::Esc | KeyEvent::Tab => {
                        show_queue = false;
                        last_render = Instant::now() - Duration::from_millis(100);
                        continue;
                    }
                    KeyEvent::Up => {
                        queue_cursor = queue_cursor.saturating_sub(1);
                        last_render = Instant::now() - Duration::from_millis(100);
                        continue;
                    }
                    KeyEvent::Down => {
                        if queue_cursor + 1 < total {
                            queue_cursor += 1;
                        }
                        last_render = Instant::now() - Duration::from_millis(100);
                        continue;
                    }
                    KeyEvent::Home => {
                        queue_cursor = 0;
                        last_render = Instant::now() - Duration::from_millis(100);
                        continue;
                    }
                    KeyEvent::End => {
                        queue_cursor = total.saturating_sub(1);
                        last_render = Instant::now() - Duration::from_millis(100);
                        continue;
                    }
                    KeyEvent::Enter => {
                        if queue_cursor == idx {
                            show_queue = false;
                            last_render = Instant::now() - Duration::from_millis(100);
                            continue;
                        }
                        stopped.store(true, Ordering::Relaxed);
                        cur_gen.fetch_add(1, Ordering::Relaxed);
                        procs.lock().unwrap().kill_all();
                        return TrackAction::Jump(queue_cursor);
                    }
                    _ => {}
                }
            }

            let can_next = idx + 1 < total || *loop_mode != LoopMode::Off;
            match ev {
                KeyEvent::CtrlC | KeyEvent::Char('q') | KeyEvent::Char('Q') => {
                    quit = true;
                }
                KeyEvent::Tab => {
                    show_queue = !show_queue;
                    queue_cursor = idx;
                    last_render = Instant::now() - Duration::from_millis(100);
                }
                KeyEvent::CtrlL => {
                    show_queue = false;
                    *lyrics_only = !*lyrics_only;
                    last_render = Instant::now() - Duration::from_millis(100);
                }
                KeyEvent::Char('m') | KeyEvent::Char('M') => {
                    let now_muted = !muted.load(Ordering::Relaxed);
                    muted.store(now_muted, Ordering::Relaxed);
                    if backend == Backend::Mpv {
                        let flag = if now_muted { "true" } else { "false" };
                        send_mpv_cmd(
                            &ipc_path,
                            &format!(r#"{{"command":["set_property","mute",{flag}]}}"#),
                        );
                    } else if backend == Backend::Ffplay && !paused.load(Ordering::Relaxed) {
                        offset += started_at.elapsed().as_secs_f64();
                        started_at = Instant::now();
                        let g = cur_gen.fetch_add(1, Ordering::Relaxed) + 1;
                        start_playback(
                            backend,
                            &file,
                            offset,
                            Arc::clone(&volume_pct),
                            Arc::clone(&muted),
                            Arc::clone(&procs),
                            Arc::clone(&state),
                            Arc::clone(&stopped),
                            Arc::clone(&paused),
                            g,
                            Arc::clone(&cur_gen),
                            done_tx.clone(),
                        );
                    }
                    status_msg = Some((
                        if now_muted {
                            "Muted".to_string()
                        } else {
                            "Unmuted".to_string()
                        },
                        Instant::now() + Duration::from_millis(1200),
                    ));
                    last_render = Instant::now() - Duration::from_millis(100);
                }
                KeyEvent::Char('o') | KeyEvent::Char('O') => {
                    *loop_mode = loop_mode.next();
                    status_msg = Some((
                        format!("Loop: {}", loop_mode.label()),
                        Instant::now() + Duration::from_millis(1200),
                    ));
                    last_render = Instant::now() - Duration::from_millis(100);
                }
                KeyEvent::Char('s') | KeyEvent::Char('S') => {
                    if idx + 1 < queue.len() && queue.len() - idx - 1 > 1 {
                        shuffle_vec(&mut queue[idx + 1..]);
                        status_msg = Some((
                            "Shuffled remaining queue".to_string(),
                            Instant::now() + Duration::from_millis(1500),
                        ));
                    } else {
                        status_msg = Some((
                            "Nothing left to shuffle".to_string(),
                            Instant::now() + Duration::from_millis(1200),
                        ));
                    }
                    last_render = Instant::now() - Duration::from_millis(100);
                }
                KeyEvent::Space => {
                    let is_paused = paused.load(Ordering::Relaxed);
                    if is_paused {
                        paused.store(false, Ordering::Relaxed);
                        started_at = Instant::now();
                        if backend == Backend::Mpv {
                            send_mpv_cmd(
                                &ipc_path,
                                r#"{"command":["set_property","pause",false]}"#,
                            );
                        } else {
                            let g = cur_gen.fetch_add(1, Ordering::Relaxed) + 1;
                            start_playback(
                                backend,
                                &file,
                                offset,
                                Arc::clone(&volume_pct),
                                Arc::clone(&muted),
                                Arc::clone(&procs),
                                Arc::clone(&state),
                                Arc::clone(&stopped),
                                Arc::clone(&paused),
                                g,
                                Arc::clone(&cur_gen),
                                done_tx.clone(),
                            );
                        }
                    } else {
                        offset += started_at.elapsed().as_secs_f64();
                        paused.store(true, Ordering::Relaxed);
                        {
                            let mut s = state.lock().unwrap();
                            s.vu_l = 0.0;
                            s.vu_r = 0.0;
                        }
                        if backend == Backend::Mpv {
                            send_mpv_cmd(&ipc_path, r#"{"command":["set_property","pause",true]}"#);
                        } else {
                            cur_gen.fetch_add(1, Ordering::Relaxed);
                            procs.lock().unwrap().kill_all();
                        }
                    }
                    last_render = Instant::now() - Duration::from_millis(100);
                }
                KeyEvent::CtrlLeft | KeyEvent::CtrlRight => {
                    editing_seek = true;
                    seek_input.clear();
                    last_render = Instant::now() - Duration::from_millis(100);
                }
                KeyEvent::Home | KeyEvent::Char('0') => {
                    let dur = state.lock().unwrap().meta.duration;
                    seek_to_abs(
                        0.0,
                        dur,
                        &mut offset,
                        &mut started_at,
                        &paused,
                        &cur_gen,
                        &procs,
                        &state,
                        &stopped,
                        &volume_pct,
                        &muted,
                        &done_tx,
                        &ipc_path,
                        backend,
                        &file,
                    );
                    last_render = Instant::now() - Duration::from_millis(100);
                }
                KeyEvent::End => {
                    let dur = state.lock().unwrap().meta.duration;
                    if dur > 0.0 {
                        seek_to_abs(
                            (dur - 2.0).max(0.0),
                            dur,
                            &mut offset,
                            &mut started_at,
                            &paused,
                            &cur_gen,
                            &procs,
                            &state,
                            &stopped,
                            &volume_pct,
                            &muted,
                            &done_tx,
                            &ipc_path,
                            backend,
                            &file,
                        );
                        last_render = Instant::now() - Duration::from_millis(100);
                    }
                }
                KeyEvent::Char(c) if ('1'..='9').contains(&c) => {
                    let dur = state.lock().unwrap().meta.duration;
                    if dur > 0.0 {
                        let frac = ((c as u8 - b'0') as f64) / 10.0;
                        seek_to_abs(
                            dur * frac,
                            dur,
                            &mut offset,
                            &mut started_at,
                            &paused,
                            &cur_gen,
                            &procs,
                            &state,
                            &stopped,
                            &volume_pct,
                            &muted,
                            &done_tx,
                            &ipc_path,
                            backend,
                            &file,
                        );
                        last_render = Instant::now() - Duration::from_millis(100);
                    }
                }
                KeyEvent::Up | KeyEvent::Down => {
                    let is_down = matches!(ev, KeyEvent::Down);
                    let cur = if paused.load(Ordering::Relaxed) {
                        offset
                    } else {
                        offset + started_at.elapsed().as_secs_f64()
                    };
                    let (seek_target, dur) = {
                        let s = state.lock().unwrap();
                        let d = s.meta.duration;
                        let target = match s.lyrics.kind {
                            LyricsKind::Synced => {
                                let jump_ts: Vec<f64> = s
                                    .lyrics
                                    .lines
                                    .iter()
                                    .filter(|l| !l.text.is_empty())
                                    .map(|l| l.t)
                                    .collect();
                                if jump_ts.is_empty() {
                                    None
                                } else {
                                    let active_i = jump_ts.iter().rposition(|&t| t <= cur);
                                    if is_down {
                                        match active_i {
                                            None => Some(jump_ts[0]),
                                            Some(i) if i + 1 < jump_ts.len() => {
                                                Some(jump_ts[i + 1])
                                            }
                                            Some(_) => None,
                                        }
                                    } else {
                                        match active_i {
                                            None => None,
                                            Some(0) => Some(0.0),
                                            Some(i) => Some(jump_ts[i - 1]),
                                        }
                                    }
                                }
                            }
                            LyricsKind::Plain => {
                                let n = s.lyrics.lines.len();
                                if n > 0 {
                                    if is_down {
                                        plain_scroll = (plain_scroll + 1).min(n - 1);
                                    } else {
                                        plain_scroll = plain_scroll.saturating_sub(1);
                                    }
                                }
                                None
                            }
                            LyricsKind::None => None,
                        };
                        (target, d)
                    };

                    if let Some(target_raw) = seek_target {
                        seek_to_abs(
                            target_raw,
                            dur,
                            &mut offset,
                            &mut started_at,
                            &paused,
                            &cur_gen,
                            &procs,
                            &state,
                            &stopped,
                            &volume_pct,
                            &muted,
                            &done_tx,
                            &ipc_path,
                            backend,
                            &file,
                        );
                    }
                    last_render = Instant::now() - Duration::from_millis(100);
                }
                KeyEvent::Left | KeyEvent::Right => {
                    let delta = if matches!(ev, KeyEvent::Right) {
                        *seek_step as f64
                    } else {
                        -(*seek_step as f64)
                    };
                    let cur = if paused.load(Ordering::Relaxed) {
                        offset
                    } else {
                        offset + started_at.elapsed().as_secs_f64()
                    };
                    let dur = state.lock().unwrap().meta.duration;
                    seek_to_abs(
                        cur + delta,
                        dur,
                        &mut offset,
                        &mut started_at,
                        &paused,
                        &cur_gen,
                        &procs,
                        &state,
                        &stopped,
                        &volume_pct,
                        &muted,
                        &done_tx,
                        &ipc_path,
                        backend,
                        &file,
                    );
                    last_render = Instant::now() - Duration::from_millis(100);
                }
                KeyEvent::Char('+') | KeyEvent::Char('=') => {
                    let cap = if backend == Backend::Ffplay { 100 } else { 200 };
                    let old_v = volume_pct.load(Ordering::Relaxed);
                    let v = (old_v + 10).min(cap);
                    volume_pct.store(v, Ordering::Relaxed);
                    if backend == Backend::Mpv {
                        send_mpv_cmd(
                            &ipc_path,
                            &format!(r#"{{"command":["set_property","volume",{v}]}}"#),
                        );
                    } else if backend == Backend::Ffplay
                        && v != old_v
                        && !paused.load(Ordering::Relaxed)
                        && !muted.load(Ordering::Relaxed)
                    {
                        offset += started_at.elapsed().as_secs_f64();
                        started_at = Instant::now();
                        let g = cur_gen.fetch_add(1, Ordering::Relaxed) + 1;
                        start_playback(
                            backend,
                            &file,
                            offset,
                            Arc::clone(&volume_pct),
                            Arc::clone(&muted),
                            Arc::clone(&procs),
                            Arc::clone(&state),
                            Arc::clone(&stopped),
                            Arc::clone(&paused),
                            g,
                            Arc::clone(&cur_gen),
                            done_tx.clone(),
                        );
                    }
                    last_render = Instant::now() - Duration::from_millis(100);
                }
                KeyEvent::Char('-') | KeyEvent::Char('_') => {
                    let old_v = volume_pct.load(Ordering::Relaxed);
                    let v = old_v.saturating_sub(10);
                    volume_pct.store(v, Ordering::Relaxed);
                    if backend == Backend::Mpv {
                        send_mpv_cmd(
                            &ipc_path,
                            &format!(r#"{{"command":["set_property","volume",{v}]}}"#),
                        );
                    } else if backend == Backend::Ffplay
                        && v != old_v
                        && !paused.load(Ordering::Relaxed)
                        && !muted.load(Ordering::Relaxed)
                    {
                        offset += started_at.elapsed().as_secs_f64();
                        started_at = Instant::now();
                        let g = cur_gen.fetch_add(1, Ordering::Relaxed) + 1;
                        start_playback(
                            backend,
                            &file,
                            offset,
                            Arc::clone(&volume_pct),
                            Arc::clone(&muted),
                            Arc::clone(&procs),
                            Arc::clone(&state),
                            Arc::clone(&stopped),
                            Arc::clone(&paused),
                            g,
                            Arc::clone(&cur_gen),
                            done_tx.clone(),
                        );
                    }
                    last_render = Instant::now() - Duration::from_millis(100);
                }
                KeyEvent::Char('l') | KeyEvent::Char('L') => {
                    if *lyrics_only {
                        *lyrics_only = false;
                        *show_lyrics = true;
                    } else {
                        *show_lyrics = !*show_lyrics;
                    }
                    last_render = Instant::now() - Duration::from_millis(100);
                }
                KeyEvent::Char('n') | KeyEvent::Char('N') if can_next => {
                    stopped.store(true, Ordering::Relaxed);
                    cur_gen.fetch_add(1, Ordering::Relaxed);
                    procs.lock().unwrap().kill_all();
                    return TrackAction::Next;
                }
                KeyEvent::Char('p') | KeyEvent::Char('P') => {
                    stopped.store(true, Ordering::Relaxed);
                    cur_gen.fetch_add(1, Ordering::Relaxed);
                    procs.lock().unwrap().kill_all();
                    return TrackAction::Prev;
                }
                _ => {}
            }
        }

        if quit {
            stopped.store(true, Ordering::Relaxed);
            cur_gen.fetch_add(1, Ordering::Relaxed);
            procs.lock().unwrap().kill_all();
            return TrackAction::Quit;
        }

        if last_render.elapsed() >= Duration::from_millis(50) {
            last_render = Instant::now();
            let (cols, rows) = term_size();
            let max_w = cols.saturating_sub(1).max(1);
            let resized = (cols, rows) != *last_size;

            let is_paused = paused.load(Ordering::Relaxed);
            let is_muted = muted.load(Ordering::Relaxed);
            let raw_elapsed = if is_paused {
                offset
            } else {
                offset + started_at.elapsed().as_secs_f64()
            };
            let st = state.lock().unwrap().clone();
            let dur = st.meta.duration;
            let elapsed = if dur > 0.0 {
                raw_elapsed.min(dur)
            } else {
                raw_elapsed
            };
            let rem = if dur > 0.0 {
                (dur - elapsed).max(0.0)
            } else {
                0.0
            };
            let pct = if dur > 0.0 {
                (elapsed / dur).clamp(0.0, 1.0)
            } else {
                0.0
            };

            let mut lines = Vec::new();

            if show_queue {
                lines.push(format!(
                    "\x1b[1;36mQueue\x1b[0m \x1b[2m[{}/{}]  loop:{}  [Enter] Play  [↑/↓] Move  [Tab/Esc] Back\x1b[0m",
                    idx + 1,
                    total,
                    loop_mode.label()
                ));
                lines.push(String::new());
                let avail = rows.saturating_sub(4).max(1);
                let mut start = queue_cursor.saturating_sub(avail / 2);
                let end = (start + avail).min(total);
                if end - start < avail {
                    start = end.saturating_sub(avail);
                }
                let [nr, ng, nb] = st.accent;
                for (qi, qpath) in queue.iter().enumerate().take(end).skip(start) {
                    let name = Path::new(qpath)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(qpath.as_str());
                    let clean_name = sanitize_text(name);
                    let marker = if qi == idx { "♪" } else { " " };
                    if qi == queue_cursor {
                        lines.push(format!(
                            "\x1b[1;38;2;{nr};{ng};{nb}m-> {marker} {:>3}. {clean_name}\x1b[0m",
                            qi + 1
                        ));
                    } else if qi == idx {
                        lines.push(format!(
                            "\x1b[1m   {marker} {:>3}. {clean_name}\x1b[0m",
                            qi + 1
                        ));
                    } else {
                        lines.push(format!(
                            "\x1b[2m   {marker} {:>3}. {clean_name}\x1b[0m",
                            qi + 1
                        ));
                    }
                }
                if let Some((msg, _)) = &status_msg {
                    lines.push(String::new());
                    lines.push(format!("  \x1b[36m{msg}\x1b[0m"));
                }
            } else if *lyrics_only {
                let tag = if st.lyrics.kind == LyricsKind::Plain {
                    " \x1b[2m[text]\x1b[0m"
                } else {
                    ""
                };
                lines.push(format!("\x1b[1mTitle:\x1b[0m {}{tag}", st.meta.title));
                if let Some(a) = &st.meta.artist {
                    lines.push(format!("\x1b[1mArtist:\x1b[0m {a}"));
                }

                let footer_rows = if editing_seek { 2 } else { 0 };
                let header_rows = lines.len();
                if rows > header_rows + footer_rows + 4 {
                    lines.push(String::new());
                }
                let avail = rows.saturating_sub(lines.len() + footer_rows).max(1);
                let [nr, ng, nb] = st.accent;

                match st.lyrics.kind {
                    LyricsKind::Synced => {
                        let non_empty: Vec<&LyricLine> = st
                            .lyrics
                            .lines
                            .iter()
                            .filter(|l| !l.text.is_empty())
                            .collect();
                        if !non_empty.is_empty() {
                            let active_idx = non_empty.iter().rposition(|l| l.t <= elapsed);
                            match active_idx {
                                Some(cur_i) => {
                                    let items: Vec<String> = non_empty
                                        .iter()
                                        .enumerate()
                                        .map(|(i, l)| {
                                            if i == cur_i {
                                                if !l.words.is_empty() {
                                                    let wline = render_word_line(
                                                        &l.words, elapsed, st.accent,
                                                    );
                                                    format!(
                                                        "\x1b[1;38;2;{nr};{ng};{nb}m-> \x1b[0m{wline}"
                                                    )
                                                } else {
                                                    format!(
                                                        "\x1b[1;38;2;{nr};{ng};{nb}m-> {}\x1b[0m",
                                                        l.text
                                                    )
                                                }
                                            } else if i < cur_i {
                                                format!("\x1b[2m   {}\x1b[0m", l.text)
                                            } else {
                                                format!(
                                                    "\x1b[38;2;155;155;165m   {}\x1b[0m",
                                                    l.text
                                                )
                                            }
                                        })
                                        .collect();
                                    push_wrapped_lyric_view(&mut lines, items, cur_i, avail, max_w);
                                }
                                None => {
                                    let mut items = Vec::with_capacity(non_empty.len() + 1);
                                    items.push(format!("\x1b[1;38;2;{nr};{ng};{nb}m-> ♪\x1b[0m"));
                                    for l in &non_empty {
                                        items.push(format!(
                                            "\x1b[38;2;155;155;165m   {}\x1b[0m",
                                            l.text
                                        ));
                                    }
                                    push_wrapped_lyric_view(&mut lines, items, 0, avail, max_w);
                                }
                            }
                        } else {
                            lines.push(format!("\x1b[1;38;2;{nr};{ng};{nb}m-> ♪\x1b[0m"));
                        }
                    }
                    LyricsKind::Plain => {
                        let total_l = st.lyrics.lines.len();
                        plain_scroll = plain_scroll.min(total_l.saturating_sub(1));
                        let cur_i = plain_scroll;
                        let items: Vec<String> = st
                            .lyrics
                            .lines
                            .iter()
                            .enumerate()
                            .map(|(i, l)| {
                                if i == cur_i {
                                    format!("\x1b[1;38;2;{nr};{ng};{nb}m-> {}\x1b[0m", l.text)
                                } else if i < cur_i {
                                    format!("\x1b[2m   {}\x1b[0m", l.text)
                                } else {
                                    format!("\x1b[38;2;155;155;165m   {}\x1b[0m", l.text)
                                }
                            })
                            .collect();
                        push_wrapped_lyric_view(&mut lines, items, cur_i, avail, max_w);
                    }
                    LyricsKind::None => {
                        if st.meta_loaded {
                            lines.push("\x1b[1;38;2;255;45;85mNot have lyric.\x1b[0m".to_string());
                        } else {
                            lines.push(format!("\x1b[1;38;2;{nr};{ng};{nb}m-> ♪\x1b[0m"));
                        }
                    }
                }

                if editing_seek {
                    lines.push(String::new());
                    lines.push(format!(
                        "\x1b[36mSeek step (s):\x1b[0m {seek_input}_  \x1b[2m[Enter] OK  [Esc] Cancel\x1b[0m"
                    ));
                }
            } else {
                let out_samples = fmt_samples(elapsed * st.meta.sample_rate_num);
                let vol = volume_pct.load(Ordering::Relaxed);

                let loop_badge = match *loop_mode {
                    LoopMode::Off => "",
                    LoopMode::Queue => " [LOOP]",
                    LoopMode::One => " [REPEAT]",
                };
                lines.push(format!(
                    "\x1b[1;36mhear\x1b[0m \x1b[2m[{}/{}] [{}]{}{loop_badge}\x1b[0m",
                    idx + 1,
                    total,
                    backend.as_str(),
                    if is_paused { " PAUSED" } else { "" }
                ));
                lines.push(format!("  \x1b[1mTitle\x1b[0m      : {}", st.meta.title));
                if let Some(a) = &st.meta.artist {
                    lines.push(format!("  \x1b[1mArtist\x1b[0m     : {a}"));
                }
                if let Some(al) = &st.meta.album {
                    let tr = st
                        .meta
                        .track
                        .as_deref()
                        .map(|t| format!(" (#{t})"))
                        .unwrap_or_default();
                    lines.push(format!("  \x1b[1mAlbum\x1b[0m      : {al}{tr}"));
                }
                if let Some(g) = &st.meta.genre {
                    let yr = st
                        .meta
                        .year
                        .as_deref()
                        .map(|y| format!(" ({y})"))
                        .unwrap_or_default();
                    lines.push(format!("  \x1b[1mGenre\x1b[0m      : {g}{yr}"));
                } else if let Some(y) = &st.meta.year {
                    lines.push(format!("  \x1b[1mYear\x1b[0m       : {y}"));
                }

                let enc = if !st.meta.encoding.is_empty() {
                    st.meta.encoding.as_str()
                } else if !st.meta.codec.is_empty() {
                    st.meta.codec.as_str()
                } else {
                    ext.as_str()
                };
                let mut fmt_parts = Vec::with_capacity(5);
                if !ext.is_empty() {
                    fmt_parts.push(ext.as_str());
                }
                if !enc.is_empty() && enc != ext.as_str() {
                    fmt_parts.push(enc);
                }
                for part in [
                    st.meta.sample_rate.as_str(),
                    st.meta.bitrate.as_str(),
                    st.meta.channels.as_str(),
                ] {
                    if !part.is_empty() {
                        fmt_parts.push(part);
                    }
                }
                lines.push(format!(
                    "  \x1b[1mFormat\x1b[0m     : {}",
                    fmt_parts.join(" · ")
                ));
                lines.push(format!(
                    "  \x1b[1mFile Size\x1b[0m  : {}   \x1b[1mReplayGain\x1b[0m: {}",
                    st.meta.file_size, st.meta.replay_gain
                ));
                if !st.palette.is_empty() {
                    lines.push(format!(
                        "  \x1b[1mPalette\x1b[0m    : {}",
                        render_palette(&st.palette)
                    ));
                }
                lines.push(String::new());

                let t_left = fmt_time(elapsed, true);
                let t_right = fmt_time(dur, true);
                let overhead = 2 + t_left.len() + 1 + 1 + t_right.len();
                let bar_target = max_w.saturating_sub(overhead).min(48);

                if !no_viz && !st.waveform.is_empty() && bar_target >= 8 {
                    let wave_bins = resample_waveform(&st.waveform, bar_target);
                    let played_idx = (pct * wave_bins.len() as f64).round() as usize;
                    let [ar, ag, ab] = st.accent;
                    let wave: String = wave_bins
                        .iter()
                        .enumerate()
                        .map(|(i, &v)| {
                            let bi = ((v * BARS.len() as f32) as usize).min(BARS.len() - 1);
                            if i < played_idx {
                                format!("\x1b[38;2;{ar};{ag};{ab}m{}\x1b[0m", BARS[bi])
                            } else {
                                format!("\x1b[2m{}\x1b[0m", BARS[bi])
                            }
                        })
                        .collect();
                    lines.push(format!("  {t_left} {wave} {t_right}"));
                } else {
                    let bar_w = max_w.saturating_sub(overhead).clamp(4, 28);
                    let filled = (pct * bar_w as f64).round() as usize;
                    let bar = format!(
                        "{}●{}",
                        "━".repeat(filled),
                        "─".repeat(bar_w.saturating_sub(filled))
                    );
                    lines.push(format!("  {t_left} {bar} {t_right}"));
                }

                let vol_label = if is_muted {
                    format!("vol:{vol}% [MUTED]")
                } else {
                    format!("vol:{vol}%")
                };
                let mut stats = vec![
                    format!("In:{:.1}%", pct * 100.0),
                    format!("-{}", fmt_time(rem, true)),
                    format!("Out:{out_samples}"),
                    vol_label,
                    format!("seek:{seek_step}s"),
                ];
                if let Some((msg, _)) = &status_msg {
                    stats.push(msg.clone());
                }
                if let Some(hd) = st.headroom_db {
                    stats.push(format!(
                        "{} Hd:{hd:.1} Clip:{}",
                        render_vu_meter(st.vu_l, st.vu_r),
                        st.clip_count
                    ));
                }
                lines.push(format!("  \x1b[2m{}\x1b[0m", stats.join("  ")));

                if *show_lyrics {
                    lines.push(String::new());
                    match st.lyrics.kind {
                        LyricsKind::Synced => {
                            let cur = st.lyrics.lines.iter().rfind(|l| l.t <= elapsed);
                            match cur {
                                Some(l) if !l.text.is_empty() => {
                                    let lyric_line = if !l.words.is_empty() {
                                        let wline = render_word_line(&l.words, elapsed, st.accent);
                                        format!("  \x1b[3m\"\x1b[0m{wline}\x1b[3m\"\x1b[0m")
                                    } else {
                                        format!("  \x1b[3m\"{}\"\x1b[0m", l.text)
                                    };
                                    for wl in wrap_ansi_lines(&lyric_line, max_w, "   ") {
                                        lines.push(wl);
                                    }
                                }
                                _ => {
                                    lines.push("  \x1b[36m♪\x1b[0m".to_string());
                                }
                            }
                        }
                        LyricsKind::Plain => {
                            let total_l = st.lyrics.lines.len();
                            plain_scroll = plain_scroll.min(total_l.saturating_sub(1));
                            let lyric_line = format!(
                                "  \x1b[3m\"{}\"\x1b[0m \x1b[2m[text {}/{}]\x1b[0m",
                                st.lyrics.lines[plain_scroll].text,
                                plain_scroll + 1,
                                total_l
                            );
                            for wl in wrap_ansi_lines(&lyric_line, max_w, "   ") {
                                lines.push(wl);
                            }
                        }
                        LyricsKind::None => {
                            if st.meta_loaded {
                                lines.push(
                                    "  \x1b[1;38;2;255;45;85mNot have lyric.\x1b[0m".to_string(),
                                );
                            } else {
                                lines.push("  \x1b[2m♪\x1b[0m".to_string());
                            }
                        }
                    }
                }

                lines.push(String::new());
                if editing_seek {
                    lines.push(format!(
                        "  \x1b[36mSeek step (s):\x1b[0m {seek_input}_  \x1b[2m[Enter] OK  [Esc] Cancel\x1b[0m"
                    ));
                } else {
                    lines.push(
                        "\x1b[2m  [Space] Pause  [←/→] Seek  [0-9] %  [↑/↓] Lyric  [Ctrl+←/→] Step  [+/-] Vol  [M] Mute  [O] Loop  [S] Shuffle  [L/Ctrl+L] Lyrics  [Tab] Queue  [P/N] Prev/Next  [Q] Quit\x1b[0m"
                            .to_string(),
                    );
                }
            }

            if lines.len() > rows {
                lines.truncate(rows);
            }

            let mut rendered_lines = Vec::with_capacity(lines.len());
            let mut new_widths = Vec::with_capacity(lines.len());
            for line in &lines {
                let (trunc, w) = truncate_ansi(line, max_w);
                rendered_lines.push(trunc);
                new_widths.push(w);
            }

            let frame = rendered_lines.join("\n");
            if resized || frame != *last_frame {
                *last_frame = frame;
                *last_size = (cols, rows);
                let mut out = String::from("\x1b[?2026h");
                if resized && !last_line_widths.is_empty() {
                    out.push_str("\x1b[2J\x1b[H");
                } else if !last_line_widths.is_empty() {
                    let prev_rows: usize = last_line_widths
                        .iter()
                        .map(|&w| if w == 0 { 1 } else { (w - 1) / cols + 1 })
                        .sum();
                    let up = prev_rows.saturating_sub(1).min(rows.saturating_sub(1));
                    if up > 0 {
                        out.push_str(&format!("\x1b[{up}A\r"));
                    } else {
                        out.push('\r');
                    }
                }
                for (i, line) in rendered_lines.iter().enumerate() {
                    out.push_str(line);
                    out.push_str("\x1b[K");
                    if i + 1 < rendered_lines.len() {
                        out.push_str("\r\n");
                    }
                }
                out.push_str("\x1b[J\x1b[?2026l");
                *last_line_widths = new_widths;
                let mut stdout = io::stdout();
                let _ = stdout.write_all(out.as_bytes());
                let _ = stdout.flush();
            }
        }

        thread::sleep(Duration::from_millis(15));
    }

    stopped.store(true, Ordering::Relaxed);
    cur_gen.fetch_add(1, Ordering::Relaxed);
    procs.lock().unwrap().kill_all();
    TrackAction::Ended
}

fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .map(|ext| {
            let low = ext.to_ascii_lowercase();
            AUDIO_EXTS.contains(&low.as_str())
        })
        .unwrap_or(false)
}

fn collect_audio_dir(dir: &Path, recursive: bool, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() && recursive {
            collect_audio_dir(&p, true, out);
        } else if p.is_file() && is_audio_file(&p) {
            if let Some(s) = p.to_str() {
                out.push(s.to_string());
            }
        }
    }
}

fn print_track_info(file: &str) {
    let ext = Path::new(file)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_uppercase();
    let meta = fetch_metadata(file);
    let palette = fetch_palette(file, 4);
    let lyrics = load_lyrics(file, &meta.lyrics);

    println!("\x1b[1;36m{}\x1b[0m", meta.title);
    if let Some(a) = &meta.artist {
        println!("  \x1b[1mArtist\x1b[0m     : {a}");
    }
    if let Some(al) = &meta.album {
        let tr = meta
            .track
            .as_deref()
            .map(|t| format!(" (#{t})"))
            .unwrap_or_default();
        println!("  \x1b[1mAlbum\x1b[0m      : {al}{tr}");
    }
    if let Some(g) = &meta.genre {
        let yr = meta
            .year
            .as_deref()
            .map(|y| format!(" ({y})"))
            .unwrap_or_default();
        println!("  \x1b[1mGenre\x1b[0m      : {g}{yr}");
    } else if let Some(y) = &meta.year {
        println!("  \x1b[1mYear\x1b[0m       : {y}");
    }
    let enc = if !meta.encoding.is_empty() {
        meta.encoding.as_str()
    } else if !meta.codec.is_empty() {
        meta.codec.as_str()
    } else {
        ext.as_str()
    };
    let mut fmt_parts = Vec::new();
    if !ext.is_empty() {
        fmt_parts.push(ext.as_str());
    }
    if !enc.is_empty() && enc != ext.as_str() {
        fmt_parts.push(enc);
    }
    for part in [
        meta.sample_rate.as_str(),
        meta.bitrate.as_str(),
        meta.channels.as_str(),
    ] {
        if !part.is_empty() {
            fmt_parts.push(part);
        }
    }
    println!("  \x1b[1mFormat\x1b[0m     : {}", fmt_parts.join(" · "));
    println!(
        "  \x1b[1mDuration\x1b[0m   : {}   \x1b[1mFile Size\x1b[0m: {}   \x1b[1mReplayGain\x1b[0m: {}",
        fmt_time(meta.duration, true),
        meta.file_size,
        meta.replay_gain
    );
    if !palette.is_empty() {
        println!("  \x1b[1mPalette\x1b[0m    : {}", render_palette(&palette));
    }
    let lyric_label = match lyrics.kind {
        LyricsKind::Synced => format!("synced ({} lines)", lyrics.lines.len()),
        LyricsKind::Plain => format!("plain ({} lines)", lyrics.lines.len()),
        LyricsKind::None => "none".to_string(),
    };
    println!("  \x1b[1mLyrics\x1b[0m     : {lyric_label}");
}

fn print_usage() {
    let text = format!(
        "hear {VERSION} - terminal audio player & metadata viewer\n\
Usage: hear [options] [--] <file_or_dir ...>\n\
Options:\n\
  --shuffle                  Shuffle playback order\n\
  --loop                     Loop the queue continuously\n\
  --loop-one, --repeat-one   Repeat the current track\n\
  --no-viz                   Disable the waveform visualizer\n\
  --no-lyrics                Hide lyrics on startup\n\
  --lyrics-only              Start in lyrics-only view\n\
  --info                     Print metadata and exit without playing\n\
  -r, --recursive            Scan directories recursively\n\
  -s, --sort <mode>          Sort queue: longest | shortest | az | za | random\n\
  -b, --backend <name>       Force backend: mpv | pacat | aplay | play | ffplay\n\
  -v, --volume <0-200>       Initial volume percentage (default: 100)\n\
  --start <seconds>          Start playback at offset in seconds\n\
  -V, --version              Print version\n\
  -h, --help                 Print help message"
    );
    print!("{}", rainbow_text(&text));
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();

    let mut flags = HashSet::new();
    let mut raw_paths = Vec::new();
    let mut sort_mode: Option<String> = None;
    let mut backend_opt: Option<Backend> = None;
    let mut init_volume = 100u32;
    let mut init_start = 0.0f64;
    let mut end_of_opts = false;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if !end_of_opts && a == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts && (a == "--version" || a == "-V") {
            print!("{}", rainbow_text(&format!("hear {VERSION}")));
            return;
        }
        if !end_of_opts && (a == "--help" || a == "-h") {
            print_usage();
            return;
        }

        if !end_of_opts && (a == "--sort" || a == "-s") {
            if i + 1 >= args.len() {
                eprintln!("Error: option '{a}' requires a value.");
                std::process::exit(1);
            }
            sort_mode = Some(args[i + 1].to_lowercase());
            i += 1;
        } else if !end_of_opts && a.starts_with("--sort=") {
            sort_mode = Some(a["--sort=".len()..].to_lowercase());
        } else if !end_of_opts && a.starts_with("-s=") {
            sort_mode = Some(a["-s=".len()..].to_lowercase());
        } else if !end_of_opts && (a == "--backend" || a == "-b") {
            if i + 1 >= args.len() {
                eprintln!("Error: option '{a}' requires a value.");
                std::process::exit(1);
            }
            let val = &args[i + 1];
            match Backend::parse(val) {
                Some(b) => backend_opt = Some(b),
                None => {
                    eprintln!(
                        "Error: invalid backend '{val}' (expected: mpv, pacat, aplay, play, ffplay)."
                    );
                    std::process::exit(1);
                }
            }
            i += 1;
        } else if !end_of_opts && a.starts_with("--backend=") {
            let val = &a["--backend=".len()..];
            match Backend::parse(val) {
                Some(b) => backend_opt = Some(b),
                None => {
                    eprintln!(
                        "Error: invalid backend '{val}' (expected: mpv, pacat, aplay, play, ffplay)."
                    );
                    std::process::exit(1);
                }
            }
        } else if !end_of_opts && a.starts_with("-b=") {
            let val = &a["-b=".len()..];
            match Backend::parse(val) {
                Some(b) => backend_opt = Some(b),
                None => {
                    eprintln!(
                        "Error: invalid backend '{val}' (expected: mpv, pacat, aplay, play, ffplay)."
                    );
                    std::process::exit(1);
                }
            }
        } else if !end_of_opts && (a == "--volume" || a == "-v") {
            if i + 1 >= args.len() {
                eprintln!("Error: option '{a}' requires a value.");
                std::process::exit(1);
            }
            match args[i + 1].parse::<u32>() {
                Ok(v) if v <= 200 => init_volume = v,
                _ => {
                    eprintln!(
                        "Error: invalid volume '{}' (expected 0..=200).",
                        args[i + 1]
                    );
                    std::process::exit(1);
                }
            }
            i += 1;
        } else if !end_of_opts && a.starts_with("--volume=") {
            let val = &a["--volume=".len()..];
            match val.parse::<u32>() {
                Ok(v) if v <= 200 => init_volume = v,
                _ => {
                    eprintln!("Error: invalid volume '{val}' (expected 0..=200).");
                    std::process::exit(1);
                }
            }
        } else if !end_of_opts && a.starts_with("-v=") {
            let val = &a["-v=".len()..];
            match val.parse::<u32>() {
                Ok(v) if v <= 200 => init_volume = v,
                _ => {
                    eprintln!("Error: invalid volume '{val}' (expected 0..=200).");
                    std::process::exit(1);
                }
            }
        } else if !end_of_opts && a == "--start" {
            if i + 1 >= args.len() {
                eprintln!("Error: option '--start' requires a value.");
                std::process::exit(1);
            }
            match args[i + 1].parse::<f64>() {
                Ok(v) if v.is_finite() && v >= 0.0 => init_start = v,
                _ => {
                    eprintln!("Error: invalid start offset '{}'.", args[i + 1]);
                    std::process::exit(1);
                }
            }
            i += 1;
        } else if !end_of_opts && a.starts_with("--start=") {
            let val = &a["--start=".len()..];
            match val.parse::<f64>() {
                Ok(v) if v.is_finite() && v >= 0.0 => init_start = v,
                _ => {
                    eprintln!("Error: invalid start offset '{val}'.");
                    std::process::exit(1);
                }
            }
        } else if !end_of_opts && a.starts_with('-') && a != "-" {
            match a.as_str() {
                "--shuffle" | "--loop" | "--loop-one" | "--repeat-one" | "--no-viz"
                | "--no-lyrics" | "--lyrics-only" | "--info" | "--recursive" | "-r" => {
                    flags.insert(a.clone());
                }
                _ => {
                    eprintln!("Error: unknown option '{a}'. Run 'hear --help' for usage.");
                    std::process::exit(1);
                }
            }
        } else {
            raw_paths.push(a.clone());
        }
        i += 1;
    }

    if let Some(m) = sort_mode.as_deref() {
        if !is_valid_sort_mode(m) {
            eprintln!(
                "Error: invalid sort mode '{m}' (expected: longest, shortest, az, za, random)."
            );
            std::process::exit(1);
        }
    }

    let recursive = flags.contains("--recursive") || flags.contains("-r");
    let mut files = Vec::new();
    for p_str in &raw_paths {
        let p = Path::new(p_str);
        if p.is_file() {
            files.push(p_str.clone());
        } else if p.is_dir() {
            collect_audio_dir(p, recursive, &mut files);
        } else {
            eprintln!("Warning: path not found, skipping '{p_str}'.");
        }
    }

    if files.is_empty() {
        print_usage();
        std::process::exit(1);
    }

    let mut queue = sort_queue(files, sort_mode.as_deref());
    if flags.contains("--shuffle")
        && !matches!(sort_mode.as_deref(), Some("random" | "rand" | "shuffle"))
    {
        shuffle_vec(&mut queue);
    }

    if flags.contains("--info") {
        for (i, f) in queue.iter().enumerate() {
            if i > 0 {
                println!();
            }
            print_track_info(f);
        }
        return;
    }

    let backend = match backend_opt {
        Some(b) => {
            if !has_cmd(b.as_str()) {
                eprintln!(
                    "Error: requested backend '{}' was not found in PATH.",
                    b.as_str()
                );
                std::process::exit(1);
            }
            b
        }
        None => match detect_backend() {
            Some(b) => b,
            None => {
                eprintln!(
                    "Error: no supported audio backend found (install mpv, pacat, aplay, play, or ffplay)."
                );
                std::process::exit(1);
            }
        },
    };

    if backend == Backend::Ffplay && init_volume > 100 {
        init_volume = 100;
    }

    let no_viz = flags.contains("--no-viz");
    let mut loop_mode = if flags.contains("--loop-one") || flags.contains("--repeat-one") {
        LoopMode::One
    } else if flags.contains("--loop") {
        LoopMode::Queue
    } else {
        LoopMode::Off
    };
    let mut show_lyrics = !flags.contains("--no-lyrics");
    let mut lyrics_only = flags.contains("--lyrics-only");
    let volume_pct = Arc::new(AtomicU32::new(init_volume));
    let muted = Arc::new(AtomicBool::new(false));
    let mut seek_step = 5u64;
    let mut last_line_widths = Vec::new();
    let mut last_frame = String::new();
    let mut last_size = (0usize, 0usize);

    let _raw = RawGuard::enable();
    let stop_input = Arc::new(AtomicBool::new(false));
    let (key_tx, key_rx) = mpsc::channel();
    spawn_input_reader(key_tx, Arc::clone(&stop_input));

    let mut idx = 0usize;
    let mut first_track = true;
    while idx < queue.len() {
        let start_at = if first_track {
            first_track = false;
            init_start
        } else {
            0.0
        };
        let total = queue.len();
        match play_track(
            backend,
            &mut queue,
            idx,
            no_viz,
            start_at,
            &mut loop_mode,
            &mut show_lyrics,
            &mut lyrics_only,
            Arc::clone(&volume_pct),
            Arc::clone(&muted),
            &mut seek_step,
            &mut last_line_widths,
            &mut last_frame,
            &mut last_size,
            &key_rx,
        ) {
            TrackAction::Quit => break,
            TrackAction::Jump(target) => {
                idx = target.min(total - 1);
            }
            TrackAction::Prev => {
                if idx > 0 {
                    idx -= 1;
                } else if loop_mode != LoopMode::Off {
                    idx = total - 1;
                }
            }
            TrackAction::Ended => match loop_mode {
                LoopMode::One => {}
                LoopMode::Queue => {
                    idx = (idx + 1) % total;
                }
                LoopMode::Off => {
                    idx += 1;
                    if idx >= total {
                        break;
                    }
                }
            },
            TrackAction::Next => {
                idx += 1;
                if idx >= total {
                    if loop_mode != LoopMode::Off {
                        idx = 0;
                    } else {
                        break;
                    }
                }
            }
        }
    }

    stop_input.store(true, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_timestamp_formats() {
        assert_eq!(parse_timestamp("01:30"), Some(90.0));
        let t = parse_timestamp("01:30.50").unwrap();
        assert!((t - 90.5).abs() < 1e-6);
        let t_comma = parse_timestamp("00:12,34").unwrap();
        assert!((t_comma - 12.34).abs() < 1e-6);
        let t_colon_cs = parse_timestamp("02:03:45").unwrap();
        assert!((t_colon_cs - 123.45).abs() < 1e-6);
        let t_colon_ms = parse_timestamp("00:05:250").unwrap();
        assert!((t_colon_ms - 5.25).abs() < 1e-6);
        let t_hms = parse_timestamp("01:02:03.5").unwrap();
        assert!((t_hms - 3723.5).abs() < 1e-6);
        assert_eq!(parse_timestamp("invalid"), None);
        assert_eq!(parse_timestamp("01:"), None);
        assert_eq!(parse_timestamp("01:02:03:04"), None);
    }

    #[test]
    fn test_parse_lyrics_bom_and_offset() {
        let raw = "\u{feff}[offset:+500ms]\n[ar:Test]\n[00:10.00]Hello world\n[00:12.00][01:00.00]Chorus\n";
        let data = parse_lyrics_text(raw);
        assert_eq!(data.kind, LyricsKind::Synced);
        assert_eq!(data.lines.len(), 3);
        assert!((data.lines[0].t - 9.5).abs() < 1e-6);
        assert_eq!(data.lines[0].text, "Hello world");
        assert!((data.lines[1].t - 11.5).abs() < 1e-6);
        assert!((data.lines[2].t - 59.5).abs() < 1e-6);
    }

    #[test]
    fn test_parse_lyrics_enhanced_words() {
        let raw = "[00:01.00]<00:01.00>Hello <00:01.50>world\n";
        let data = parse_lyrics_text(raw);
        assert_eq!(data.kind, LyricsKind::Synced);
        assert_eq!(data.lines.len(), 1);
        assert_eq!(data.lines[0].words.len(), 2);
        assert!((data.lines[0].words[1].t - 1.5).abs() < 1e-6);
        assert_eq!(data.lines[0].text, "Hello world");
    }

    #[test]
    fn test_parse_lyrics_plain() {
        let raw = "Line one\nLine two\n";
        let data = parse_lyrics_text(raw);
        assert_eq!(data.kind, LyricsKind::Plain);
        assert_eq!(data.lines.len(), 2);
    }

    #[test]
    fn test_sanitize_text_strips_ansi_and_controls() {
        let dirty = "Song\x1b[31m Name\nLine\t2\r\x07!";
        assert_eq!(sanitize_text(dirty), "Song Name Line 2 !");
    }

    #[test]
    fn test_extract_year() {
        assert_eq!(extract_year("2024-05-01"), Some("2024".to_string()));
        assert_eq!(extract_year("15-06-2023"), Some("2023".to_string()));
        assert_eq!(extract_year("unknown"), None);
    }

    #[test]
    fn test_strip_ansi_len_and_truncate() {
        let colored = "\x1b[1;36mhello\x1b[0m world";
        assert_eq!(strip_ansi_len(colored), 11);
        let (tr, w) = truncate_ansi(colored, 6);
        assert_eq!(w, 6);
        assert!(tr.ends_with('…'));
        assert_eq!(char_display_width('\u{0301}'), 0);
        assert_eq!(char_display_width('\u{feff}'), 0);
        assert_eq!(char_display_width('あ'), 2);
    }

    #[test]
    fn test_fmt_helpers() {
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(2048), "2.0 KB");
        assert_eq!(fmt_bytes(2 * 1024 * 1024), "2.00 MB");
        assert_eq!(fmt_time(65.25, false), "01:05");
        assert_eq!(fmt_time(65.25, true), "01:05.25");
        assert_eq!(fmt_time(-3.0, false), "00:00");
    }

    #[test]
    fn test_sort_and_loop_mode() {
        let items = vec![
            "b.mp3".to_string(),
            "a.mp3".to_string(),
            "c.mp3".to_string(),
        ];
        assert_eq!(
            sort_queue(items.clone(), Some("az")),
            vec!["a.mp3", "b.mp3", "c.mp3"]
        );
        assert_eq!(
            sort_queue(items, Some("za")),
            vec!["c.mp3", "b.mp3", "a.mp3"]
        );
        assert_eq!(LoopMode::Off.next(), LoopMode::Queue);
        assert_eq!(LoopMode::Queue.next(), LoopMode::One);
        assert_eq!(LoopMode::One.next(), LoopMode::Off);
    }

    #[test]
    fn test_backend_parse_and_audio_ext() {
        assert_eq!(Backend::parse("MPV"), Some(Backend::Mpv));
        assert_eq!(Backend::parse("sox"), Some(Backend::Play));
        assert_eq!(Backend::parse("invalid"), None);
        assert!(is_audio_file(Path::new("track.FLAC")));
        assert!(is_audio_file(Path::new("track.aiff")));
        assert!(!is_audio_file(Path::new("notes.txt")));
    }

    #[test]
    fn test_lrc_offset_with_plus_and_no_suffix() {
        assert_eq!(parse_lrc_offset("[offset:+250]"), Some(0.25));
        assert_eq!(parse_lrc_offset("[offset:-500ms]"), Some(-0.5));
        assert_eq!(parse_lrc_offset("[ar:Artist]"), None);
    }
}
