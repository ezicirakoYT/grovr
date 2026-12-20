//! The library scanner (replaces the Python tools): walks the music folders, reads each file's tags and length with the
//! same decoder playback uses, finds every album's cover (an image in its folder, else the art inside its files) and
//! lyrics (.lrc beside a track), groups artists, builds the folder tree, and writes a complete library database —
//! the same schema the app reads — to library.new.db, with artist pictures in artists.new. It runs on its own thread;
//! the window swaps the new library in when it's done. Hearts and ratings are carried over by file path, artist
//! pictures and bios by artist name.
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;

use rusqlite::{params, Connection};
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataBuilder, MetadataOptions, StandardTagKey, Tag};
use symphonia::core::probe::Hint;
use windows::core::{Interface, HSTRING};
use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, IStream, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::library::{norm, norm_v1};

/// Posted to the window when a scan ends: wparam 1 = the new library is ready, 0 = it failed (scan_error.txt says why).
pub const WM_SCAN: u32 = 0x8000 + 8;
/// The library format this scanner writes. Raise it when a scan would now read files differently (a new format, a
/// fix that makes unreadable files play): a library written by an older scanner is rescanned once at launch.
pub const VERSION: u32 = 12;
// (plus every format Grovr's own decoders in dec/ play)
const AUDIO: [&str; 16] = ["flac", "mp3", "m4a", "m4b", "mp4", "aac", "wav", "dsf", "ogg", "oga", "mp2", "mp1", "mpa", "mka", "webm", "mkv"];

/// What the settings window shows while a scan runs.
#[derive(Default)]
pub struct Progress { pub phase: AtomicU64, pub done: AtomicU64, pub total: AtomicU64 } // phase: 1 finding, 2 tags, 3 covers, 4 writing

/// Testing: a scan on this thread (RT_SCAN).
pub fn run_blocking(folders: &[PathBuf], dir: &Path) -> Result<(), String> { run(folders, dir, &Progress::default()) }

pub fn spawn(folders: Vec<PathBuf>, dir: PathBuf, hwnd: isize, prog: Arc<Progress>) {
    let _ = std::thread::Builder::new().name("scan".into()).spawn(move || {
        let r = run(&folders, &dir, &prog);
        if let Err(e) = &r { let _ = std::fs::write(dir.join("scan_error.txt"), e); }
        prog.phase.store(0, Relaxed);
        unsafe { let _ = PostMessageW(HWND(hwnd as _), WM_SCAN, WPARAM(r.is_ok() as usize), LPARAM(0)); }
    });
}

#[derive(Default, Clone)]
struct Meta { title: String, artist: String, album: String, aa: String, aa_exact: bool, year: String, genre: String, disc: u32, no: u32, secs: f64, ok: bool }

fn digits(s: &str) -> u32 { s.trim().chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0) }

fn apply(m: &mut Meta, tags: &[Tag]) {
    // an original-release date only stands in for the year when there's no release date (whatever the tags' order)
    let mut tags: Vec<&Tag> = tags.iter().collect();
    tags.sort_by_key(|t| t.std_key == Some(StandardTagKey::OriginalDate));
    for t in tags {
        let v = t.value.to_string().trim().to_string();
        if v.is_empty() { continue; }
        match t.std_key {
            Some(StandardTagKey::TrackTitle) if m.title.is_empty() => m.title = v,
            Some(StandardTagKey::Artist) if m.artist.is_empty() => m.artist = v,
            Some(StandardTagKey::Album) if m.album.is_empty() => m.album = v,
            // an ALBUMARTIST tag wins over "ALBUM ARTIST"; of several values, the first
            Some(StandardTagKey::AlbumArtist) => {
                let exact = t.key.eq_ignore_ascii_case("albumartist");
                if m.aa.is_empty() || (exact && !m.aa_exact) { m.aa = v; m.aa_exact = exact; }
            }
            // a year only when it looks like one (not ID3's day-month TDAT "2801", nor TIME)
            Some(StandardTagKey::Date | StandardTagKey::OriginalDate) if m.year.is_empty() && !crate::dec::tags::not_a_year(&t.key) => {
                let y: String = v.chars().take(4).collect();
                if y.len() == 4 && y.parse::<u32>().map_or(false, |n| n >= 1000) { m.year = y; }
            }
            Some(StandardTagKey::Genre) if m.genre.is_empty() => m.genre = v,
            Some(StandardTagKey::DiscNumber) if m.disc == 0 => m.disc = digits(&v),
            Some(StandardTagKey::TrackNumber) if m.no == 0 => m.no = digits(&v),
            _ => {}
        }
    }
}

/// Tags and length, without decoding any audio; and the first embedded picture when `want_art`.
/// The art inside a file (the play bar shows the playing track's own).
pub(crate) fn art(p: &Path) -> Option<Vec<u8>> { read(p, true).1 }

fn read(p: &Path, want_art: bool) -> (Meta, Option<Vec<u8>>) {
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let mut m = Meta::default();
    if ext == "dsf" { return read_dsf(p, want_art).unwrap_or_default(); }
    // Grovr's own decoders read their formats' tags themselves
    if crate::dec::claims(p) {
        let Some(i) = crate::dec::probe(p) else { return (m, None) };
        let m = Meta { title: i.title, artist: i.artist, album: i.album, aa_exact: !i.album_artist.is_empty(), aa: i.album_artist, year: i.year, genre: i.genre, disc: i.disc, no: i.track, secs: i.secs, ok: true };
        return (m, if want_art { i.art } else { None });
    }
    if std::fs::metadata(p).map(|x| x.len() == 0).unwrap_or(true) { return (m, None); }
    let Ok(src) = media_source(p, &ext) else { return (m, None) };
    let mss = MediaSourceStream::new(src, Default::default());
    let mut hint = Hint::new();
    hint.with_extension(&ext);
    let Ok(mut probed) = symphonia::default::get_probe().format(&hint, mss, &FormatOptions { enable_gapless: true, ..Default::default() }, &MetadataOptions::default()) else { return (m, None) };
    let mut art = None;
    if let Some(md) = probed.metadata.get() {
        if let Some(r) = md.current() { apply(&mut m, r.tags()); if want_art { art = r.visuals().first().map(|v| v.data.to_vec()); } }
    }
    if let Some(r) = probed.format.metadata().current() {
        apply(&mut m, r.tags());
        if want_art && art.is_none() { art = r.visuals().first().map(|v| v.data.to_vec()); }
    }
    if let Some(t) = probed.format.default_track() {
        let cp = &t.codec_params;
        m.secs = match (cp.n_frames, cp.sample_rate, cp.time_base) {
            (Some(n), Some(sr), _) if sr > 0 => n as f64 / sr as f64,
            (Some(n), _, Some(tb)) => { let x = tb.calc_time(n); x.seconds as f64 + x.frac }
            _ => 0.0,
        };
    }
    if ext == "wav" {
        // symphonia reads a WAV's LIST/INFO only: its 'id3 ' chunk (where the tag editor writes) is fuller, and wins
        if let Some(i) = crate::dec::wav64::probe(p) {
            let put = |d: &mut String, s: String| if !s.is_empty() { *d = s };
            put(&mut m.title, i.title); put(&mut m.artist, i.artist); put(&mut m.album, i.album); put(&mut m.year, i.year); put(&mut m.genre, i.genre);
            if !i.album_artist.is_empty() { m.aa = i.album_artist; m.aa_exact = true; }
            if i.track != 0 { m.no = i.track; }
            if i.disc != 0 { m.disc = i.disc; }
            if want_art && art.is_none() { art = i.art; }
        }
    }
    if ext == "mp3" {
        if let Some(l) = mp3_cbr_len(p) { m.secs = l; }
        // symphonia drops a whole ID3 tag when one frame puzzles it: read the plain text frames ourselves then
        if m.title.is_empty() && m.artist.is_empty() && m.album.is_empty() { id3_text(p, &mut m); }
    }
    // after a blank lead-in, the exact length from walking the frames
    let lead_in = if matches!(ext.as_str(), "mp3" | "mp2" | "mp1" | "mpa") { mpeg_start(p) } else { 0 };
    if lead_in > 0 { if let Some(l) = mpeg_walk_secs(p, lead_in) { m.secs = l; } }
    // an MPEG file whose only tag is an ID3v1 at its end (symphonia reads none; the damaged rips with a blank lead-in
    // often have just that)
    if matches!(ext.as_str(), "mp3" | "mp2" | "mp1" | "mpa") && m.title.is_empty() && m.artist.is_empty() && m.album.is_empty() {
        let mut i = crate::dec::Info::default();
        if crate::dec::tags::id3v1(p, &mut i) {
            (m.title, m.artist, m.album) = (i.title, i.artist, i.album);
            if m.year.is_empty() { m.year = i.year; }
            if m.no == 0 { m.no = i.track; }
        }
    }
    m.ok = true;
    (m, art)
}

/// A lenient ID3v2 reader for the basic text frames (title, artist, album artist, album, year, disc, track).
fn id3_text(p: &Path, m: &mut Meta) {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(p) else { return };
    let mut h = [0u8; 10];
    if f.read_exact(&mut h).is_err() || &h[0..3] != b"ID3" { return; }
    let (ver, size) = (h[3], (h[6] as usize & 127) << 21 | (h[7] as usize & 127) << 14 | (h[8] as usize & 127) << 7 | (h[9] as usize & 127));
    let mut b = vec![0u8; size.min(4 << 20)];
    if f.read_exact(&mut b).is_err() { return; }
    let text = |d: &[u8]| -> String {
        let (enc, d) = match d.split_first() { Some((&e, r)) => (e, r), None => return String::new() };
        let s = match enc {
            1 | 2 => {
                let be = enc == 2 || d.starts_with(&[0xfe, 0xff]);
                let d = if d.starts_with(&[0xff, 0xfe]) || d.starts_with(&[0xfe, 0xff]) { &d[2..] } else { d };
                let u: Vec<u16> = d.chunks_exact(2).map(|c| if be { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) }).take_while(|&c| c != 0).collect();
                String::from_utf16_lossy(&u)
            }
            3 => String::from_utf8_lossy(d.split(|&c| c == 0).next().unwrap_or(&[])).into_owned(),
            _ => d.iter().take_while(|&&c| c != 0).map(|&c| c as char).collect(),
        };
        s.trim().to_string()
    };
    let mut i = 0;
    let (idl, szl) = if ver == 2 { (3, 3) } else { (4, 4) };
    while i + idl + szl + 2 <= b.len() {
        let id = &b[i..i + idl];
        if id[0] == 0 { break; }
        let sz = if ver == 2 { (b[i + 3] as usize) << 16 | (b[i + 4] as usize) << 8 | b[i + 5] as usize }
                 else if ver == 4 { (b[i + 4] as usize & 127) << 21 | (b[i + 5] as usize & 127) << 14 | (b[i + 6] as usize & 127) << 7 | (b[i + 7] as usize & 127) }
                 else { u32::from_be_bytes([b[i + 4], b[i + 5], b[i + 6], b[i + 7]]) as usize };
        let head = if ver == 2 { 6 } else { 10 };
        let Some(d) = b.get(i + head..i + head + sz) else { break };
        let v = text(d);
        match id {
            b"TIT2" | b"TT2" if m.title.is_empty() => m.title = v,
            b"TPE1" | b"TP1" if m.artist.is_empty() => m.artist = v,
            b"TPE2" | b"TP2" if m.aa.is_empty() => m.aa = v,
            b"TALB" | b"TAL" if m.album.is_empty() => m.album = v,
            b"TDRC" | b"TYER" | b"TYE" if m.year.is_empty() => m.year = v.chars().take(4).collect(),
            b"TPOS" | b"TPA" if m.disc == 0 => m.disc = digits(&v),
            b"TRCK" | b"TRK" if m.no == 0 => m.no = digits(&v),
            b"TCON" | b"TCO" if m.genre.is_empty() => m.genre = v,
            _ => {}
        }
        i += head + sz;
    }
}

/// The first MPEG audio frame (after an ID3v2 tag, or past a blank lead-in): its offset, and the bytes from there
/// (up to 64 KiB).
fn first_frame(p: &Path) -> Option<(u64, Vec<u8>)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(p).ok()?;
    let mut b = vec![0u8; 65536];
    let n = f.read(&mut b).ok()?;
    b.truncate(n);
    let start = if b.len() > 10 && &b[0..3] == b"ID3" { 10 + ((b[6] as usize & 127) << 21 | (b[7] as usize & 127) << 14 | (b[8] as usize & 127) << 7 | (b[9] as usize & 127)) } else { mpeg_start(p) as usize };
    if start >= b.len() { f.seek(SeekFrom::Start(start as u64)).ok()?; b = vec![0u8; 65536]; let n = f.read(&mut b).ok()?; b.truncate(n); } else { b.drain(..start); }
    let i = (0..b.len().saturating_sub(4)).find(|&i| b[i] == 0xff && b[i + 1] & 0xe0 == 0xe0 && (b[i + 1] >> 1) & 3 != 0 && b[i + 2] >> 4 != 0 && b[i + 2] >> 4 != 15)?;
    b.drain(..i);
    Some(((start + i) as u64, b))
}

/// Whether a frame (its first bytes) is a Xing / Info / VBRI header: the exact length, and LAME's gapless trim.
fn info_frame(b: &[u8]) -> bool { b[..b.len().min(200)].windows(4).any(|w| w == b"Xing" || w == b"Info" || w == b"VBRI") }

/// Whether an MPEG audio file's first frame is no Xing / Info / VBRI header. Then symphonia's frame count is a guess
/// from the bitrate (short for a VBR file), and playback must not cut the audio off there: it has no gapless trim
/// to apply anyway.
pub(crate) fn mpeg_no_info(p: &Path) -> bool { first_frame(p).map_or(false, |(_, b)| !info_frame(&b)) }

/// An MP3 without a Xing/Info/VBRI header is constant bitrate: its length is the audio's bytes over the first frame's
/// bitrate (what ffprobe and mutagen report; symphonia's sampled estimate can be far off). None when there is a header.
fn mp3_cbr_len(p: &Path) -> Option<f64> {
    let len = std::fs::metadata(p).ok()?.len();
    let (at, b) = first_frame(p)?;
    if info_frame(&b) { return None; }
    let (ver, layer, bi) = ((b[1] >> 3) & 3, (b[1] >> 1) & 3, (b[2] >> 4) as usize);
    const L3_1: [u32; 15] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
    const L3_2: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    const L2_1: [u32; 15] = [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384];
    let kbps = match (ver, layer) { (3, 1) => L3_1[bi], (3, 2) => L2_1[bi], (_, 1) | (_, 2) => L3_2[bi], _ => return None };
    if kbps == 0 { return None; }
    let audio = len.saturating_sub(at + 128);
    Some(audio as f64 * 8.0 / (kbps as f64 * 1000.0))
}

/// The exact length of an MPEG audio stream from byte `at` on: every frame's samples, walking the headers (past junk
/// between frames, as the decoder resyncs). For the files with a blank lead-in, which are often VBR without a Xing
/// header (the start that held it is gone), where a length from the first frame's bitrate is far off.
fn mpeg_walk_secs(p: &Path, at: u64) -> Option<f64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(p).ok()?;
    f.seek(SeekFrom::Start(at)).ok()?;
    let mut b = Vec::new();
    f.take(64 << 20).read_to_end(&mut b).ok()?; // the audio after a blank lead-in: a damaged file's surviving tail
    let (mut i, mut secs) = (0usize, 0f64);
    while i + 4 <= b.len() {
        match mpeg_frame(&b[i..]) {
            Some((n, _, samples, rate)) if i + n <= b.len() => { secs += samples as f64 / rate as f64; i += n; }
            _ => match (i + 1..b.len()).find(|&j| b[j] == 0xff && mpeg_chain(&b, j)) { Some(j) => i = j, None => break },
        }
    }
    (secs > 0.0).then_some(secs)
}

/// An MPEG audio frame header (4 bytes): its length in bytes, what must stay the same from frame to frame (version,
/// layer, rate), its samples and rate. None for anything that can't be one (free format too: its length isn't in the
/// header).
fn mpeg_frame(h: &[u8]) -> Option<(usize, u32, u32, u32)> {
    if h.len() < 4 || h[0] != 0xff || h[1] & 0xe0 != 0xe0 { return None; }
    let (ver, layer, bi, ri, pad) = ((h[1] >> 3) & 3, (h[1] >> 1) & 3, (h[2] >> 4) as usize, ((h[2] >> 2) & 3) as usize, ((h[2] >> 1) & 1) as usize);
    if ver == 1 || layer == 0 || bi == 0 || bi == 15 || ri == 3 { return None; }
    const KBPS: [[u16; 15]; 5] = [
        [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448], // MPEG-1 layer I
        [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384],    // MPEG-1 layer II
        [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320],     // MPEG-1 layer III
        [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256],    // MPEG-2 / 2.5 layer I
        [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],         // MPEG-2 / 2.5 layers II, III
    ];
    let v1 = ver == 3;
    let kbps = KBPS[match (v1, layer) { (true, 3) => 0, (true, 2) => 1, (true, _) => 2, (false, 3) => 3, _ => 4 }][bi] as usize * 1000;
    let rate = [44100, 48000, 32000][ri] >> match ver { 3 => 0, 2 => 1, _ => 2 };
    let len = match layer { 3 => (12 * kbps / rate + pad) * 4, 1 if !v1 => 72 * kbps / rate + pad, _ => 144 * kbps / rate + pad };
    let samples = match layer { 3 => 384, 1 if !v1 => 576, _ => 1152 };
    Some((len, ((h[1] & 0xfe) as u32) << 8 | (h[2] & 0x0c) as u32, samples, rate as u32))
}

/// Where the first MPEG audio frame of a file is, when the file starts with neither an ID3v2 tag nor a frame (nor
/// another container's marker): some damaged rips (their start lost and zeroed) open with megabytes of blank bytes,
/// beyond symphonia's 1 MiB probe window, so it refuses them; FFmpeg skips to the first frame and plays the rest.
/// The blank run is skipped whatever its length; then a frame counts only when the next two follow it where its
/// length says (with the same version, layer and rate), so a stray 0xFF in junk isn't taken for one. 0: nothing to skip.
pub(crate) fn mpeg_start(p: &Path) -> u64 {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(p) else { return 0 };
    let mut b = vec![0u8; 16384];
    let n = f.read(&mut b).unwrap_or(0);
    b.truncate(n);
    if n < 4 || b.starts_with(b"ID3") || [b"RIFF", b"fLaC", b"OggS", b"MAC ", b"APET"].iter().any(|m| b.starts_with(*m)) || mpeg_chain(&b, 0) { return 0; }
    // past the blank run, in 1 MiB steps
    let mut base = 0u64;
    let nz = loop {
        if let Some(i) = b.iter().position(|&x| x != 0) { break base + i as u64; }
        if b.is_empty() { return 0; }
        base += b.len() as u64;
        b.resize(1 << 20, 0);
        let n = f.read(&mut b).unwrap_or(0);
        b.truncate(n);
    };
    // the first chained frame within 1 MiB of the blank run's end (plus room for the frames after it)
    if f.seek(SeekFrom::Start(nz)).is_err() { return 0; }
    b.resize((1 << 20) + 8192, 0);
    let n = f.read(&mut b).unwrap_or(0);
    b.truncate(n);
    (0..b.len().min(1 << 20)).find(|&i| b[i] == 0xff && mpeg_chain(&b, i)).map_or(0, |i| nz + i as u64)
}

/// Whether a frame at `i` is followed by the next two where their lengths say, with the same version, layer and rate
/// (the next one only, when `b` or the audio ends before the third: a tag at the end).
fn mpeg_chain(b: &[u8], i: usize) -> bool {
    let Some((n, key, _, _)) = b.get(i..).and_then(mpeg_frame) else { return false };
    let (mut at, mut seen) = (i + n, 1);
    while seen < 3 && at + 4 <= b.len() {
        if seen == 2 && (b[at..].starts_with(b"TAG") || b[at..].starts_with(b"APETAGEX")) { break; }
        match mpeg_frame(&b[at..]) { Some((m, k, _, _)) if k == key => { at += m; seen += 1; } _ => return false }
    }
    seen >= 2
}

/// A file seen from byte `off` on: what symphonia reads of an MPEG file with a blank lead-in (`mpeg_start`).
struct FromOffset { f: std::fs::File, off: u64, len: u64 }
impl std::io::Read for FromOffset {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> { self.f.read(b) }
}
impl std::io::Seek for FromOffset {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        use std::io::SeekFrom::*;
        let to = match to { Start(n) => Start(self.off + n), Current(d) => Current(d), End(d) => End(d) };
        let at = self.f.seek(to)?;
        if at < self.off { self.f.seek(Start(self.off))?; return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek before the start")); }
        Ok(at - self.off)
    }
}
impl symphonia::core::io::MediaSource for FromOffset {
    fn is_seekable(&self) -> bool { true }
    fn byte_len(&self) -> Option<u64> { Some(self.len - self.off) }
}

/// A file for symphonia (playback and the scan both): an MPEG audio file from its first frame when blank bytes lead in.
pub(crate) fn media_source(p: &Path, ext: &str) -> std::io::Result<Box<dyn symphonia::core::io::MediaSource>> {
    let mut f = std::fs::File::open(p)?;
    let off = if matches!(ext, "mp3" | "mp2" | "mp1" | "mpa") { mpeg_start(p) } else { 0 };
    if off == 0 { return Ok(Box::new(f)); }
    let len = f.metadata()?.len();
    std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(off))?;
    Ok(Box::new(FromOffset { f, off, len }))
}

/// DSF: the length from its header, the tags from the ID3 block its header points to.
fn read_dsf(p: &Path, want_art: bool) -> Option<(Meta, Option<Vec<u8>>)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(p).ok()?;
    let mut h = [0u8; 92];
    f.read_exact(&mut h).ok()?;
    if &h[0..4] != b"DSD " { return None; }
    let id3 = u64::from_le_bytes(h[20..28].try_into().ok()?);
    let fs = u32::from_le_bytes(h[56..60].try_into().ok()?);
    let n = u64::from_le_bytes(h[64..72].try_into().ok()?);
    let mut m = Meta { secs: if fs > 0 { n as f64 / fs as f64 } else { 0.0 }, ok: true, ..Default::default() };
    let mut art = None;
    if id3 > 0 && f.seek(SeekFrom::Start(id3)).is_ok() {
        let mut mss = MediaSourceStream::new(Box::new(f), Default::default());
        let mut b = MetadataBuilder::new();
        if symphonia_metadata::id3v2::read_id3v2(&mut mss, &mut b).is_ok() {
            let md = b.metadata();
            apply(&mut m, md.tags());
            if want_art { art = md.visuals().first().map(|v| v.data.to_vec()); }
        }
    }
    Some((m, art))
}

/// A stable number for a path (covers are named by their album folder, so a rescan reuses them).
fn hash(s: &str) -> u64 { s.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3)) & 0x7fff_ffff_ffff_ffff }

/// A cover, cropped square and scaled to 512 px, written as JPEG.
unsafe fn make_cover(wic: &IWICImagingFactory, src: &CoverSrc, out: &Path) -> bool {
    let go = || -> windows::core::Result<()> {
        let dec = match src {
            CoverSrc::File(p) => wic.CreateDecoderFromFilename(&HSTRING::from(p.as_os_str()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)?,
            CoverSrc::Bytes(b) => { let st = wic.CreateStream()?; st.InitializeFromMemory(b)?; wic.CreateDecoderFromStream(&st, std::ptr::null(), WICDecodeMetadataCacheOnDemand)? }
        };
        let frame = dec.GetFrame(0)?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h)?;
        if w == 0 || h == 0 { return Err(windows::core::Error::empty()); }
        let k = 512.0 / w.min(h) as f64;
        let (sw, sh) = (((w as f64 * k).round() as u32).max(512), ((h as f64 * k).round() as u32).max(512));
        let scaler = wic.CreateBitmapScaler()?;
        scaler.Initialize(&frame, sw, sh, WICBitmapInterpolationModeHighQualityCubic)?;
        let clip = wic.CreateBitmapClipper()?;
        clip.Initialize(&scaler, &WICRect { X: ((sw - 512) / 2) as i32, Y: ((sh - 512) / 2) as i32, Width: 512, Height: 512 })?;
        let conv = wic.CreateFormatConverter()?;
        conv.Initialize(&clip, &GUID_WICPixelFormat24bppBGR, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
        let tmp = out.with_extension("tmp");
        {
        let st = wic.CreateStream()?;
        st.InitializeFromFilename(&HSTRING::from(tmp.as_os_str()), GENERIC_WRITE.0)?;
        let enc = wic.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())?;
        enc.Initialize(&st.cast::<IStream>()?, WICBitmapEncoderNoCache)?;
        let (mut fe, mut bag) = (None, None);
        enc.CreateNewFrame(&mut fe, &mut bag)?;
        let fe = fe.ok_or(windows::core::Error::empty())?;
        fe.Initialize(bag.as_ref())?;
        fe.SetSize(512, 512)?;
        let mut fmt = GUID_WICPixelFormat24bppBGR;
        fe.SetPixelFormat(&mut fmt)?;
        fe.WriteSource(&conv, std::ptr::null())?;
        fe.Commit()?;
        enc.Commit()?;
        } // the encoder and its stream let go of the file here, or the rename fails
        std::fs::rename(&tmp, out).map_err(|_| windows::core::Error::empty())?;
        Ok(())
    };
    go().is_ok()
}
enum CoverSrc { File(PathBuf), Bytes(Vec<u8>) }

/// A file's size and modified time (100 ns ticks) — what says it hasn't changed since it was read; (-1, -1) when it
/// can't be looked at. A cue sheet's track is its audio file's.
fn stamp(p: &Path) -> (i64, i64) {
    let Ok(m) = std::fs::metadata(crate::dec::split_sub(p).0) else { return (-1, -1) };
    let t = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| (d.as_nanos() / 100) as i64).unwrap_or(-1);
    (m.len() as i64, t)
}
/// The tags every file had at the last scan, by its path, with its stamp then — when that library was written by
/// this same scanner (a newer one may read files differently: it reads them all again).
fn prior_tags(dir: &Path) -> HashMap<String, ((i64, i64), Meta)> {
    let Ok(o) = Connection::open_with_flags(dir.join("library.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else { return HashMap::new() };
    let v: String = o.query_row("SELECT value FROM meta WHERE key='version'", [], |r| r.get(0)).unwrap_or_default();
    if v != VERSION.to_string() { return HashMap::new(); }
    let Ok(mut st) = o.prepare("SELECT path, size, mtime, ok, title, artist, album, aa, aa_exact, year, genre, disc, no, secs FROM files") else { return HashMap::new() };
    st.query_map([], |r| Ok((r.get::<_, String>(0)?, ((r.get(1)?, r.get(2)?), Meta {
        ok: r.get(3)?, title: r.get(4)?, artist: r.get(5)?, album: r.get(6)?, aa: r.get(7)?, aa_exact: r.get(8)?, year: r.get(9)?, genre: r.get(10)?,
        disc: r.get(11)?, no: r.get(12)?, secs: r.get(13)?,
    })))).map(|rows| rows.flatten().collect()).unwrap_or_default()
}
fn mtime(p: &Path) -> i64 { std::fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0) }

/// Every audio file under a folder, in name order. Hidden folders (".") are skipped, and so is the folder that holds
/// Grovr's own library (`own`: covers, artist pictures — its parent, the app's folder, can sit inside the music).
fn walk(dir: &Path, out: &mut Vec<PathBuf>, own: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut items: Vec<(String, PathBuf, bool)> = rd.flatten().map(|e| (e.file_name().to_string_lossy().into_owned(), e.path(), e.file_type().map(|t| t.is_dir()).unwrap_or(false))).collect();
    items.sort_by_key(|x| x.0.to_lowercase());
    for (name, p, is_dir) in items {
        if name.starts_with('.') { continue; }
        if is_dir { if !p.to_string_lossy().eq_ignore_ascii_case(&own.to_string_lossy()) { walk(&p, out, own); } }
        // a file of several songs (game music) becomes one track per song
        else if is_audio(&p) { let n = crate::dec::subsongs(&p); if n > 1 { out.extend((1..=n).map(|k| crate::dec::with_sub(&p, k))); } else { out.push(p); } }
    }
}
/// A file Grovr plays (by its extension).
/// Every audio extension Grovr plays (lower case, each once).
pub(crate) fn audio_exts() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = AUDIO.iter().copied().chain(crate::dec::exts()).collect();
    v.sort_unstable();
    v.dedup();
    v
}
pub(crate) fn is_audio(p: &Path) -> bool { let (p, _) = crate::dec::split_sub(p); p.extension().and_then(|e| e.to_str()).map(|e| { let e = e.to_ascii_lowercase(); AUDIO.contains(&e.as_str()) || crate::dec::handles(&e) }).unwrap_or(false) }
/// Every audio file under a folder (opened from outside the library), in name order.
pub(crate) fn audio_under(dir: &Path, out: &mut Vec<PathBuf>) { walk(dir, out, Path::new("")) }
fn is_disc_folder(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ["disc", "disk", "cd"].iter().any(|p| n.strip_prefix(p).map(|r| r.trim_start().starts_with(|c: char| c.is_ascii_digit())).unwrap_or(false))
}
fn most_common<'a>(it: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut c: Vec<(&str, usize)> = Vec::new();
    for s in it.filter(|s| !s.is_empty()) { match c.iter_mut().find(|x| x.0 == s) { Some(x) => x.1 += 1, None => c.push((s, 1)) } }
    c.into_iter().fold(None, |b: Option<(&str, usize)>, x| if b.map_or(true, |b| x.1 > b.1) { Some(x) } else { b }).map(|x| x.0.to_string())
}
/// The most common value, when at least half of the album's n files carry one (a stray tagged file in a folder of
/// untagged rips doesn't name all of them).
fn majority<'a>(it: impl Iterator<Item = &'a str> + Clone, n: usize) -> Option<String> {
    if it.clone().filter(|s| !s.is_empty()).count() * 2 < n { return None; }
    most_common(it)
}
/// The lines of the .lrc file beside a track: its timed lines ([mm:ss.xx] text) in the file's order; or, when it has
/// none, its plain lines at time -1 (lyrics without timing), its [tag:value] lines left out.
pub fn lrc(track: &Path) -> Vec<(f64, String)> {
    let Ok(txt) = std::fs::read(track.with_extension("lrc")) else { return Vec::new() };
    let txt = String::from_utf8_lossy(&txt);
    let txt = txt.trim_start_matches('\u{feff}');
    let timed: Vec<(f64, String)> = txt.lines().filter_map(|ln| {
        let (ts, text) = ln.trim().strip_prefix('[')?.split_once(']')?;
        let (mm, ss) = ts.split_once(':')?;
        let at = mm.parse::<f64>().ok()? * 60.0 + ss.parse::<f64>().ok()?;
        (!text.trim().is_empty()).then(|| (at, text.trim().to_string()))
    }).collect();
    if !timed.is_empty() { return timed; }
    let tag = |ln: &str| ln.starts_with('[') && ln.ends_with(']') && ln[1..].split_once(':').is_some_and(|(k, _)| !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphabetic()));
    txt.lines().map(str::trim).filter(|ln| !ln.is_empty() && !tag(ln)).map(|ln| (-1.0, ln.to_string())).collect()
}

/// A file's tags as the scanner reads them (for one opened from outside the music folders); None when it can't be read.
pub struct Tags { pub title: String, pub artist: String, pub album: String, pub album_artist: String, pub year: String, pub no: u32, pub secs: f64 }
pub fn tags(p: &Path) -> Option<Tags> {
    let (m, _) = read(p, false);
    let tidy = |s: &str| if junk(s) { String::new() } else { clean(s) };
    m.ok.then(|| Tags { title: clean(&m.title), artist: tidy(&m.artist), album: clean(&m.album), album_artist: tidy(&m.aa), year: clean(&m.year), no: m.no, secs: m.secs })
}

fn clean(s: &str) -> String { s.replace(['\r', '\n'], " ").trim().to_string() }
fn junk(s: &str) -> bool { let t = s.trim().to_lowercase(); t.is_empty() || t == "<?>" || t == "unknown" }

/// ID3v1's numbered genres (ID3v2 TCON may say "(17)" or "17" for Rock).
const ID3_GENRES: [&str; 80] = ["Blues", "Classic Rock", "Country", "Dance", "Disco", "Funk", "Grunge", "Hip-Hop", "Jazz", "Metal", "New Age", "Oldies",
    "Other", "Pop", "R&B", "Rap", "Reggae", "Rock", "Techno", "Industrial", "Alternative", "Ska", "Death Metal", "Pranks", "Soundtrack", "Euro-Techno",
    "Ambient", "Trip-Hop", "Vocal", "Jazz+Funk", "Fusion", "Trance", "Classical", "Instrumental", "Acid", "House", "Game", "Sound Clip", "Gospel", "Noise",
    "Alternative Rock", "Bass", "Soul", "Punk", "Space", "Meditative", "Instrumental Pop", "Instrumental Rock", "Ethnic", "Gothic", "Darkwave",
    "Techno-Industrial", "Electronic", "Pop-Folk", "Eurodance", "Dream", "Southern Rock", "Comedy", "Cult", "Gangsta", "Top 40", "Christian Rap",
    "Pop/Funk", "Jungle", "Native American", "Cabaret", "New Wave", "Psychedelic", "Rave", "Showtunes", "Trailer", "Lo-Fi", "Tribal", "Acid Punk",
    "Acid Jazz", "Polka", "Retro", "Musical", "Rock & Roll", "Hard Rock"];
/// The genres a tag holds: several are split ("Rock;Metalcore", "Rock / Pop", "Rock, Pop"), ID3's numbers become
/// names, "(17)Rock" keeps the name.
fn genres_of(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in raw.split([';', '/', ',', '\0', '|']) {
        let mut g = part.trim();
        // "(17)" or "(17)Rock": the name after it, else the number's name
        let mut num: Option<usize> = None;
        while let Some(rest) = g.strip_prefix('(') {
            let Some(end) = rest.find(')') else { break };
            if let Ok(n) = rest[..end].parse::<usize>() { num = num.or(Some(n)); }
            g = rest[end + 1..].trim();
        }
        let name = if !g.is_empty() { if let Ok(n) = g.parse::<usize>() { ID3_GENRES.get(n).map(|s| s.to_string()) } else { Some(g.to_string()) } } else { num.and_then(|n| ID3_GENRES.get(n)).map(|s| s.to_string()) };
        if let Some(n) = name.map(|n| clean(&n)).filter(|n| !n.is_empty() && !junk(n)) { if !out.iter().any(|o| o.eq_ignore_ascii_case(&n)) { out.push(n); } }
    }
    out
}

struct Album { dir: PathBuf, section: usize, title: String, artist: String, year: String, added: i64, tracks: Vec<usize>, cover: i64 }
struct Track { path: PathBuf, m: Meta, album: usize, title: String, artist: String, fmt: String }

fn run(folders: &[PathBuf], dir: &Path, prog: &Progress) -> Result<(), String> {
    // 1. the files, grouped into albums by folder (a Disc 2 folder belongs to the album above it)
    // testing: RT_SCANTIME prints how long each phase took
    let (t0, marks) = (std::time::Instant::now(), std::cell::RefCell::new(Vec::<f32>::new()));
    let mark = || marks.borrow_mut().push(t0.elapsed().as_secs_f32());
    prog.phase.store(1, Relaxed);
    let mut files = Vec::new();
    let mut sections: Vec<String> = Vec::new();
    let mut album_dirs: BTreeMap<(usize, usize), (PathBuf, usize, Vec<PathBuf>)> = BTreeMap::new(); // (first file index) order
    let mut key_of: HashMap<PathBuf, (usize, usize)> = HashMap::new();
    // the library's folder and the app's folder around it (its exe, logs) are not music
    let own = dir.canonicalize().map(|d| d.parent().map(Path::to_path_buf).unwrap_or(d)).unwrap_or_else(|_| dir.to_path_buf());
    let own = PathBuf::from(own.to_string_lossy().trim_start_matches(r"\\?\"));
    for root in folders {
        let mut fs_ = Vec::new();
        walk(root, &mut fs_, &own);
        for p in fs_ {
            let parent = p.parent().unwrap_or(root).to_path_buf();
            let adir = if parent != *root && parent.file_name().map(|n| is_disc_folder(&n.to_string_lossy())).unwrap_or(false) { parent.parent().unwrap_or(&parent).to_path_buf() } else { parent };
            // the section: the folder right under the music folder (or the music folder itself)
            let sec_name = adir.strip_prefix(root).ok().and_then(|r| r.components().next()).map(|c| c.as_os_str().to_string_lossy().into_owned())
                .unwrap_or_else(|| root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
            let sec = sections.iter().position(|s| *s == sec_name).unwrap_or_else(|| { sections.push(sec_name.clone()); sections.len() - 1 });
            let n = files.len();
            let key = *key_of.entry(adir.clone()).or_insert((n, n));
            album_dirs.entry(key).or_insert_with(|| (adir, sec, Vec::new())).2.push(p.clone());
            files.push(p);
        }
    }
    if files.is_empty() { return Err("No music files found in the chosen folders.".into()); }
    // 2. tags and lengths, on a few threads (the disk is the limit)
    mark();
    prog.phase.store(2, Relaxed);
    prog.total.store(files.len() as u64, Relaxed);
    prog.done.store(0, Relaxed);
    //    A file whose size and modified time are what they were at the last scan (by this same scanner) keeps the
    //    tags read then: only new and changed files are opened.
    let prior = prior_tags(dir);
    let (next, reused) = (AtomicU64::new(0), AtomicU64::new(0));
    let metas: Vec<std::sync::Mutex<(Meta, (i64, i64))>> = (0..files.len()).map(|_| std::sync::Mutex::new((Meta::default(), (-1, -1)))).collect();
    std::thread::scope(|sc| {
        for _ in 0..4 {
            sc.spawn(|| loop {
                let i = next.fetch_add(1, Relaxed) as usize;
                if i >= files.len() { break; }
                let st = stamp(&files[i]);
                let m = match prior.get(&*files[i].to_string_lossy()) {
                    Some((was, m)) if *was == st && st.0 >= 0 => { reused.fetch_add(1, Relaxed); m.clone() }
                    _ => read(&files[i], false).0,
                };
                *metas[i].lock().unwrap() = (m, st);
                prog.done.fetch_add(1, Relaxed);
            });
        }
    });
    let (metas, stamps): (Vec<Meta>, Vec<(i64, i64)>) = metas.into_iter().map(|m| m.into_inner().unwrap()).unzip();
    let reused = reused.into_inner();
    // files that couldn't be read (the Playlists tab's "Unreadable files" lists them)
    let problems: Vec<(PathBuf, &str)> = files.iter().zip(&metas).filter(|(_, m)| !m.ok).map(|(p, _)| (p.clone(), if std::fs::metadata(crate::dec::split_sub(p).0).map(|m| m.len() == 0).unwrap_or(true) { "empty file" } else { "can't be read" })).collect();
    let idx: HashMap<&Path, usize> = files.iter().enumerate().map(|(i, p)| (p.as_path(), i)).collect();
    let size: u64 = files.iter().zip(&stamps).filter(|(p, _)| crate::dec::split_sub(p).1.is_none()).map(|(_, st)| st.0.max(0) as u64).sum();
    // albums: the most common album tag (else the folder's name without its year), artist, year
    let mut albums: Vec<Album> = Vec::new();
    let mut tracks: Vec<Track> = Vec::new();
    for (_, (adir, sec, paths)) in album_dirs {
        let mut rows: Vec<usize> = paths.iter().map(|p| idx[p.as_path()]).filter(|&i| metas[i].ok).collect();
        if rows.is_empty() { continue; }
        rows.sort_by_key(|&i| (metas[i].disc, metas[i].no, files[i].file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default()));
        let folder_name = adir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let tagged = majority(rows.iter().map(|&i| metas[i].album.as_str()), rows.len());
        let years = rows.iter().map(|&i| metas[i].year.as_str());
        // a tagged album takes a year a few of its files carry; a folder of mostly untagged files needs most of them
        let year = if tagged.is_some() { most_common(years) } else { majority(years, rows.len()) }.unwrap_or_default();
        let title = tagged.unwrap_or_else(|| {
            let t = folder_name.trim_end();
            match t.rfind(" (") { Some(k) if t.ends_with(')') && t[k + 2..t.len() - 1].len() == 4 && t[k + 2..t.len() - 1].chars().all(|c| c.is_ascii_digit()) => t[..k].to_string(), _ => t.to_string() }
        });
        let artist = majority(rows.iter().map(|&i| if metas[i].aa.is_empty() { metas[i].artist.as_str() } else { metas[i].aa.as_str() }), rows.len()).filter(|a| !junk(a)).unwrap_or_else(|| "Unknown artist".into());
        let a = albums.len();
        let mut ts = Vec::new();
        for &i in &rows {
            let m = &metas[i];
            let stem = files[i].file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let fmt = files[i].extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_uppercase();
            ts.push(tracks.len());
            tracks.push(Track { path: files[i].clone(), m: m.clone(), album: a, title: clean(if m.title.is_empty() { &stem } else { &m.title }), artist: clean(if junk(&m.artist) { &artist } else { &m.artist }), fmt });
        }
        albums.push(Album { added: mtime(&adir), dir: adir, section: sec, title: clean(&title), artist: clean(&artist), year: clean(&year), tracks: ts, cover: -1 });
    }
    // 3. covers: the album folder's own picture (cover/folder/front first); the art inside its files when the folder
    //    has none, or when its picture is one several albums share (a series' generic cover copied into each
    //    release's folder). Kept between scans under a number made from the folder and the choice, rebuilt only when
    //    the source is newer.
    mark();
    prog.phase.store(3, Relaxed);
    prog.total.store(albums.len() as u64, Relaxed);
    prog.done.store(0, Relaxed);
    let cdir = dir.join("covers");
    let _ = std::fs::create_dir_all(&cdir);
    let picks: Vec<Option<PathBuf>> = albums.iter().map(|a| folder_pick(&a.dir)).collect();
    // shared pictures: the same bytes picked for two or more albums (only files of a size seen twice are read)
    let shared: Vec<bool> = {
        let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let sizes: Vec<u64> = picks.iter().map(|p| p.as_deref().map_or(0, size)).collect();
        let mut by_size: HashMap<u64, usize> = HashMap::new();
        for &z in sizes.iter().filter(|&&z| z > 0) { *by_size.entry(z).or_default() += 1; }
        let fnv = |b: &[u8]| b.iter().fold(0xcbf29ce484222325u64, |h, &x| (h ^ x as u64).wrapping_mul(0x100000001b3));
        let mut content: HashMap<PathBuf, u64> = HashMap::new();
        let keys: Vec<Option<(u64, u64)>> = picks.iter().zip(&sizes).map(|(p, &z)| {
            let p = p.as_ref()?;
            if by_size.get(&z).copied().unwrap_or(0) < 2 { return None; }
            let h = *content.entry(p.clone()).or_insert_with(|| std::fs::read(p).map(|b| fnv(&b)).unwrap_or(0));
            Some((z, h))
        }).collect();
        let mut count: HashMap<(u64, u64), usize> = HashMap::new();
        for k in keys.iter().flatten() { *count.entry(*k).or_default() += 1; }
        keys.iter().map(|k| k.map_or(false, |k| count[&k] > 1)).collect()
    };
    let next = AtomicU64::new(0);
    let covers: Vec<std::sync::Mutex<i64>> = (0..albums.len()).map(|_| std::sync::Mutex::new(-1)).collect();
    std::thread::scope(|sc| {
        for _ in 0..3 {
            sc.spawn(|| unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let Ok(wic) = CoCreateInstance::<_, IWICImagingFactory>(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) else { return };
                loop {
                    let i = next.fetch_add(1, Relaxed) as usize;
                    if i >= albums.len() { break; }
                    let a = &albums[i];
                    let pick = picks[i].clone();
                    let folder_first = pick.is_some() && !shared[i];
                    let n = hash(&format!("art4|{}|{}", if folder_first { "f" } else { "e" }, a.dir.to_string_lossy().to_lowercase())) as i64;
                    let out = cdir.join(format!("{n}.jpg"));
                    let src_time = pick.as_ref().map(|p| mtime(p)).unwrap_or(0).max(a.tracks.first().map(|&t| mtime(&tracks[t].path)).unwrap_or(0));
                    let ok = if out.exists() && mtime(&out) >= src_time { true } else if folder_first {
                        make_cover(&wic, &CoverSrc::File(pick.unwrap()), &out)
                    } else {
                        // the art most of the album's tracks carry (one track can carry its single's art); the shared
                        // picture when the tracks carry none, or each a different one
                        let k = a.tracks.len().min(12);
                        let mut arts: Vec<(u64, usize, Vec<u8>)> = Vec::new(); // (hash, count, bytes)
                        for j in 0..k {
                            let t = a.tracks[j * a.tracks.len() / k];
                            if let Some(b) = read(&tracks[t].path, true).1 {
                                let h = b.iter().fold(0xcbf29ce484222325u64, |h, &x| (h ^ x as u64).wrapping_mul(0x100000001b3));
                                match arts.iter_mut().find(|x| x.0 == h) { Some(x) => x.1 += 1, None => arts.push((h, 1, b)) }
                            }
                        }
                        let best = arts.into_iter().max_by_key(|x| x.1).filter(|x| !(k >= 3 && x.1 == 1 && pick.is_some())).map(|x| x.2);
                        match (best, pick) {
                            (Some(b), p) => make_cover(&wic, &CoverSrc::Bytes(b), &out) || p.map_or(false, |p| make_cover(&wic, &CoverSrc::File(p), &out)),
                            (None, Some(p)) => make_cover(&wic, &CoverSrc::File(p), &out),
                            (None, None) => false,
                        }
                    };
                    if ok { *covers[i].lock().unwrap() = n; }
                    prog.done.fetch_add(1, Relaxed);
                }
            });
        }
    });
    for (a, c) in albums.iter_mut().zip(covers) { a.cover = c.into_inner().unwrap(); }
    mark();
    prog.phase.store(4, Relaxed);
    let known: Vec<(&Path, (i64, i64), &Meta)> = files.iter().zip(&stamps).zip(&metas).map(|((p, st), m)| (p.as_path(), *st, m)).collect();
    let r = write(dir, folders, &sections, &albums, &tracks, size, &problems, &known);
    mark();
    if std::env::var("RT_SCANTIME").is_ok() { let m = marks.borrow(); let d = |k: usize| m[k] - if k == 0 { 0.0 } else { m[k - 1] }; eprintln!("walk {:.2} s · tags {:.2} s ({reused} of {} files unchanged) · covers {:.2} s · write {:.2} s", d(0), d(1), files.len(), d(2), d(3)); }
    r
}

/// The album folder's own picture: one named cover, folder or front first, else the first that isn't a spectrogram.
pub(crate) fn folder_pick(dir: &Path) -> Option<PathBuf> {
    let mut imgs = Vec::new();
    walk_images(dir, &mut imgs, 0);
    imgs.iter().find(|p| p.file_stem().map(|s| matches!(s.to_string_lossy().to_lowercase().as_str(), "cover" | "folder" | "front")).unwrap_or(false))
        .or_else(|| imgs.iter().find(|p| !p.to_string_lossy().to_lowercase().contains("spectrogram"))).cloned()
}
fn walk_images(dir: &Path, out: &mut Vec<PathBuf>, depth: u32) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut items: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    items.sort_by_key(|p| p.to_string_lossy().to_lowercase());
    for p in items {
        if p.is_dir() { if depth < 3 { walk_images(&p, out, depth + 1); } }
        else if p.extension().and_then(|e| e.to_str()).map(|e| matches!(e.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png")).unwrap_or(false) { out.push(p); }
    }
}

const SCHEMA: &str = "
PRAGMA page_size=8192;
CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT);
CREATE TABLE sections(id INTEGER PRIMARY KEY, name TEXT, n_albums INTEGER);
CREATE TABLE albums(id INTEGER PRIMARY KEY, title TEXT, artist TEXT, year TEXT, section INTEGER, added INTEGER, cover INTEGER,
  nt TEXT, na TEXT, n_tracks INTEGER, multi_disc INTEGER, o_title INTEGER, o_year INTEGER, o_added INTEGER,
  s_artist INTEGER, s_title INTEGER, s_year INTEGER, s_added INTEGER);
CREATE TABLE tracks(id INTEGER PRIMARY KEY, album INTEGER, pos INTEGER, disc INTEGER, no INTEGER, title TEXT, artist TEXT,
  secs REAL, format TEXT, lp TEXT, nt TEXT, na TEXT, path TEXT, sx TEXT, fd TEXT, genre TEXT, gn TEXT, tagless INTEGER);
CREATE TABLE artists(id INTEGER PRIMARY KEY, name TEXT, nn TEXT, n_albums INTEGER, n_tracks INTEGER, secs INTEGER,
  cover INTEGER, pic INTEGER, backdrop INTEGER, years TEXT, bio TEXT);
CREATE TABLE artist_albums(artist INTEGER, pos INTEGER, album INTEGER, PRIMARY KEY(artist, pos)) WITHOUT ROWID;
CREATE TABLE artist_tracks(artist INTEGER, pos INTEGER, track INTEGER, PRIMARY KEY(artist, pos)) WITHOUT ROWID;
CREATE TABLE lyrics(track INTEGER, t REAL, text TEXT);
CREATE TABLE lyric_s(track INTEGER PRIMARY KEY, s TEXT);
CREATE TABLE user_tracks(track INTEGER PRIMARY KEY, loved INTEGER DEFAULT 0, rating INTEGER DEFAULT 0, plays INTEGER DEFAULT 0, skips INTEGER DEFAULT 0, last_played INTEGER DEFAULT 0);
CREATE TABLE genres(id INTEGER PRIMARY KEY, name TEXT, nn TEXT, n_albums INTEGER, n_tracks INTEGER, cover INTEGER);
CREATE TABLE genre_albums(genre INTEGER, pos INTEGER, album INTEGER, PRIMARY KEY(genre, pos)) WITHOUT ROWID;
CREATE TABLE problems(path TEXT, why TEXT);
CREATE TABLE files(path TEXT PRIMARY KEY, size INTEGER, mtime INTEGER, ok INTEGER, title TEXT, artist TEXT, album TEXT, aa TEXT, aa_exact INTEGER, year TEXT, genre TEXT, disc INTEGER, no INTEGER, secs REAL) WITHOUT ROWID;
CREATE TABLE folders(id INTEGER PRIMARY KEY, parent INTEGER, name TEXT, n_folders INTEGER, n_tracks INTEGER, n_all INTEGER, album INTEGER, cover_album INTEGER);
CREATE TABLE folder_children(parent INTEGER, pos INTEGER, child INTEGER, PRIMARY KEY(parent, pos)) WITHOUT ROWID;
CREATE TABLE folder_tracks(folder INTEGER, pos INTEGER, track INTEGER, name TEXT, PRIMARY KEY(folder, pos)) WITHOUT ROWID;
CREATE TABLE state(key TEXT PRIMARY KEY, value TEXT);
CREATE VIRTUAL TABLE track_fts USING fts5(sx, content='', tokenize='trigram');
CREATE VIRTUAL TABLE lyric_fts USING fts5(s, content='', tokenize='trigram');
CREATE VIRTUAL TABLE artist_fts USING fts5(nn, content='', tokenize='trigram');
";
const INDEXES: &str = "
CREATE INDEX albums_title ON albums(o_title); CREATE INDEX albums_year ON albums(o_year); CREATE INDEX albums_added ON albums(o_added);
CREATE INDEX albums_s_artist ON albums(section, s_artist); CREATE INDEX albums_s_title ON albums(section, s_title);
CREATE INDEX albums_s_year ON albums(section, s_year); CREATE INDEX albums_s_added ON albums(section, s_added);
CREATE INDEX tracks_album ON tracks(album, pos); CREATE INDEX tracks_path ON tracks(path COLLATE NOCASE); CREATE INDEX artist_albums_album ON artist_albums(album);
CREATE INDEX lyrics_track ON lyrics(track); CREATE INDEX folder_children_child ON folder_children(child); CREATE INDEX genre_albums_album ON genre_albums(album);
";

fn ranks(n: usize, key: impl Fn(usize) -> (String, String)) -> Vec<u64> {
    let mut o: Vec<usize> = (0..n).collect();
    o.sort_by_key(|&i| key(i));
    let mut r = vec![0u64; n];
    for (k, i) in o.into_iter().enumerate() { r[i] = k as u64; }
    r
}

fn split_artists(n: &str) -> Vec<String> {
    if n == "MYTH & ROID" { return vec![n.to_string()]; }
    n.split([',', '&', '/', ';', '；']).map(|p| { let p = p.trim(); p.strip_prefix("Chorus:").or_else(|| p.strip_prefix("chorus:")).unwrap_or(p).trim().to_string() }).filter(|p| !p.is_empty()).collect()
}
fn no_parens(n: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for c in n.chars() { match c { '(' | '[' => depth += 1, ')' | ']' => depth = (depth - 1).max(0), _ if depth == 0 => out.push(c), _ => {} } }
    out.trim().to_string()
}
fn artist_key(n: &str) -> String {
    let k = norm(&no_parens(n));
    let k = if k.is_empty() { norm(n) } else { k };
    if k.starts_with("variousartist") { "variousartists".into() } else { k }
}

fn write(dir: &Path, folders: &[PathBuf], sections: &[String], src_albums: &[Album], src_tracks: &[Track], size: u64, problems: &[(PathBuf, &str)], known: &[(&Path, (i64, i64), &Meta)]) -> Result<(), String> {
    let e = |x: rusqlite::Error| x.to_string();
    let yr = |y: &str| if y.is_empty() { "9999".to_string() } else { y.to_string() };
    // albums in the Artist order (unknown artist last, then artist, year, title): their ids
    let mut ao: Vec<usize> = (0..src_albums.len()).collect();
    ao.sort_by_key(|&i| { let a = &src_albums[i]; (a.artist == "Unknown artist", norm(&a.artist), yr(&a.year), norm(&a.title)) });
    let aid: HashMap<usize, usize> = ao.iter().enumerate().map(|(k, &i)| (i, k)).collect();
    let albums: Vec<&Album> = ao.iter().map(|&i| &src_albums[i]).collect();
    // tracks in the Tracks tab's order (artist, album title, number): their ids
    let mut to: Vec<usize> = (0..src_tracks.len()).collect();
    to.sort_by_key(|&i| { let t = &src_tracks[i]; (norm(&t.artist), norm(&src_albums[t.album].title), t.m.no) });
    let tid: HashMap<usize, usize> = to.iter().enumerate().map(|(k, &i)| (i, k)).collect();
    let tracks: Vec<&Track> = to.iter().map(|&i| &src_tracks[i]).collect();
    let na = albums.len();
    let o_title = ranks(na, |i| (norm(&albums[i].title), String::new()));
    let o_year = ranks(na, |i| (yr(&albums[i].year), norm(&albums[i].title)));
    let o_added = ranks(na, |i| (format!("{:020}", i64::MAX - albums[i].added), String::new()));
    let mut secr: Vec<Vec<u64>> = Vec::new();
    for o in [(0..na as u64).collect::<Vec<_>>(), o_title.clone(), o_year.clone(), o_added.clone()] {
        let mut by: Vec<usize> = (0..na).collect();
        by.sort_by_key(|&i| o[i]);
        let mut cnt: HashMap<usize, u64> = HashMap::new();
        let mut r = vec![0u64; na];
        for i in by { let c = cnt.entry(albums[i].section).or_insert(0); r[i] = *c; *c += 1; }
        secr.push(r);
    }
    // artists: shared credits split (one entry per person); only real ones (a lead credit, or on 2+ albums);
    // most albums first, Various Artists and Unknown artist last
    struct Ar { name: String, albums: Vec<usize>, lead: bool }
    let mut m: Vec<Ar> = Vec::new();
    let mut by_key: HashMap<String, usize> = HashMap::new();
    for (i, a) in albums.iter().enumerate() {
        let parts = split_artists(&a.artist);
        let mut seen = Vec::new();
        for p in &parts {
            let k = artist_key(p);
            if k.is_empty() || seen.contains(&k) { continue; }
            seen.push(k.clone());
            let j = *by_key.entry(k.clone()).or_insert_with(|| { m.push(Ar { name: if k == "variousartists" { "Various Artists".into() } else { p.clone() }, albums: Vec::new(), lead: false }); m.len() - 1 });
            m[j].albums.push(i);
            if parts.first().map(|f| artist_key(f) == k).unwrap_or(false) { m[j].lead = true; }
        }
    }
    let last = |x: &Ar| if x.name == "Unknown artist" { 2 } else if x.name == "Various Artists" { 1 } else { 0 };
    let mut arts: Vec<Ar> = m.into_iter().filter(|x| x.lead || x.albums.len() > 1).collect();
    arts.sort_by_key(|x| (last(x), usize::MAX - x.albums.len(), x.name.to_lowercase()));
    // pictures and bios from the library being replaced, matched by name
    let old = Connection::open_with_flags(dir.join("library.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok();
    let mut info: HashMap<String, (Option<Vec<u8>>, Option<Vec<u8>>, String)> = HashMap::new();
    let mut user: HashMap<PathBuf, [i64; 5]> = HashMap::new(); // loved, rating, plays, skips, last played
    let mut state: Vec<(String, String)> = Vec::new();
    if let Some(o) = &old {
        let root: String = o.query_row("SELECT value FROM meta WHERE key='root'", [], |r| r.get(0)).unwrap_or_default();
        if let Ok(mut st) = o.prepare("SELECT id, nn, pic, backdrop, bio FROM artists") {
            let rows: Vec<(i64, String, i64, i64, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).map(|x| x.flatten().collect()).unwrap_or_default();
            for (id, nn, pic, bd, bio) in rows {
                let ad = dir.join("artists");
                let p = if pic != 0 { std::fs::read(ad.join(format!("{id}.jpg"))).ok() } else { None };
                let b = if bd != 0 { std::fs::read(ad.join(format!("{id}_bg.jpg"))).ok() } else { None };
                info.insert(nn, (p, b, bio));
            }
        }
        // (libraries before version 10 kept hearts and stars only)
        let full = o.prepare("SELECT t.path, u.loved, u.rating, coalesce(u.plays, 0), coalesce(u.skips, 0), coalesce(u.last_played, 0) FROM user_tracks u JOIN tracks t ON t.id = u.track");
        let st = full.or_else(|_| o.prepare("SELECT t.path, u.loved, u.rating, 0, 0, 0 FROM user_tracks u JOIN tracks t ON t.id = u.track"));
        if let Ok(mut st) = st {
            let rows: Vec<(String, [i64; 5])> = st.query_map([], |r| Ok((r.get(0)?, [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?]))).map(|x| x.flatten().collect()).unwrap_or_default();
            for (p, u) in rows { user.insert(Path::new(&root).join(p), u); }
        }
        if let Ok(mut st) = o.prepare("SELECT key, value FROM state") { state = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map(|x| x.flatten().collect()).unwrap_or_default(); }
    }
    let new_ad = dir.join("artists.new");
    let _ = std::fs::remove_dir_all(&new_ad);
    let _ = std::fs::create_dir_all(&new_ad);
    let path = dir.join("library.new.db");
    let _ = std::fs::remove_file(&path);
    let db = Connection::open(&path).map_err(e)?;
    db.execute_batch("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA cache_size=-65536;").map_err(e)?;
    db.execute_batch(SCHEMA).map_err(e)?;
    db.execute_batch("BEGIN").map_err(e)?;
    for (k, n) in sections.iter().enumerate() { db.execute("INSERT INTO sections VALUES(?1,?2,?3)", params![k as i64, n, albums.iter().filter(|a| a.section == k).count() as i64]).map_err(e)?; }
    {
        let mut st = db.prepare("INSERT INTO albums VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)").map_err(e)?;
        for (i, a) in albums.iter().enumerate() {
            let disc = |t: usize| src_tracks[t].m.disc.max(1); // no disc tag means disc 1
            let multi = { let d0 = disc(a.tracks[0]); a.tracks.iter().any(|&t| disc(t) != d0) };
            st.execute(params![i as i64, a.title, a.artist, a.year, a.section as i64, a.added, a.cover, norm(&a.title), norm(&a.artist), a.tracks.len() as i64, multi as i64,
                o_title[i] as i64, o_year[i] as i64, o_added[i] as i64, secr[0][i] as i64, secr[1][i] as i64, secr[2][i] as i64, secr[3][i] as i64]).map_err(e)?;
        }
        let mut st = db.prepare("INSERT INTO tracks VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,'',?10,?11,?12,?13,?14,?15,?16,?17)").map_err(e)?;
        let mut sls = db.prepare("INSERT INTO lyric_s VALUES(?1,?2)").map_err(e)?;
        let mut pos: HashMap<usize, usize> = HashMap::new();
        for a in &albums { for (k, &t) in a.tracks.iter().enumerate() { pos.insert(t, k); } }
        let mut ust = db.prepare("INSERT INTO user_tracks VALUES(?1,?2,?3,?4,?5,?6)").map_err(e)?;
        let mut lst = db.prepare("INSERT INTO lyrics VALUES(?1,?2,?3)").map_err(e)?;
        for (i, t) in tracks.iter().enumerate() {
            let src = to[i];
            // what a search looks through: the track's title and artist, its album's title, artist and year, and the
            // folders it sits in under its music folder ('|' between them, so no word spans two). The format is matched
            // as a whole word apart from it (else "ac" would find every FLAC).
            let al = &src_albums[t.album];
            let dirp = t.path.parent().unwrap_or(&t.path);
            let fd = folders.iter().find_map(|r| dirp.strip_prefix(r).ok()).map(|rel| rel.iter().map(|c| norm(&c.to_string_lossy())).filter(|c| !c.is_empty()).collect::<Vec<_>>().join("|")).unwrap_or_default();
            let (nt, na) = (norm(&t.title), norm(&t.artist));
            let gs = genres_of(&t.m.genre);
            let gn = gs.iter().map(|g| norm(g)).collect::<Vec<_>>().join("|");
            let sx = [nt.as_str(), na.as_str(), &norm(&al.title), &norm(&al.artist), &norm(&al.year), &fd, &gn].join("|");
            // which tags the file lacks (the health lists): 1 title, 2 artist, 4 album
            let tagless = (t.m.title.trim().is_empty() as i64) | ((junk(&t.m.artist) as i64) << 1) | ((t.m.album.trim().is_empty() as i64) << 2);
            st.execute(params![i as i64, aid[&t.album] as i64, pos[&src] as i64, t.m.disc.max(1) as i64, t.m.no as i64, t.title, t.artist, t.m.secs, t.fmt, nt, na, t.path.to_string_lossy(), sx, fd, gs.join("; "), gn, tagless]).map_err(e)?;
            if let Some(u) = user.get(&t.path) { ust.execute(params![i as i64, u[0], u[1], u[2], u[3], u[4]]).map_err(e)?; }
            // lyrics: a .lrc file beside the track
            let mut ls = String::new();
            for (at, text) in lrc(&t.path) {
                lst.execute(params![i as i64, at, text]).map_err(e)?;
                if !ls.is_empty() { ls.push('|'); }
                ls.push_str(&norm(&text));
            }
            if !ls.is_empty() { sls.execute(params![i as i64, ls]).map_err(e)?; }
        }
        let mut st = db.prepare("INSERT INTO artists VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)").map_err(e)?;
        let mut sa = db.prepare("INSERT INTO artist_albums VALUES(?1,?2,?3)").map_err(e)?;
        let mut stt = db.prepare("INSERT INTO artist_tracks VALUES(?1,?2,?3)").map_err(e)?;
        for (n, x) in arts.iter_mut().enumerate() {
            x.albums.sort_by_key(|&i| yr(&albums[i].year));
            // the artist's album that has a cover and the most tracks (its album number; the app looks its cover up)
            let cover = x.albums.iter().copied().filter(|&i| albums[i].cover >= 0).max_by_key(|&i| albums[i].tracks.len()).map(|i| i as i64).unwrap_or(-1);
            let mut tl: Vec<usize> = x.albums.iter().flat_map(|&i| albums[i].tracks.iter().map(|t| tid[t])).collect();
            tl.sort_by_key(|&t| norm(&tracks[t].title));
            let secs: f64 = tl.iter().map(|&t| tracks[t].m.secs).sum();
            let mut ys: Vec<u32> = x.albums.iter().filter_map(|&i| albums[i].year.parse().ok()).collect();
            ys.sort_unstable();
            let years = match (ys.first(), ys.last()) { (Some(a), Some(b)) if a == b => a.to_string(), (Some(a), Some(b)) => format!("{a}–{b}"), _ => String::new() };
            let nn = norm(&x.name);
            // (libraries before version 9 keyed artists without folding accents)
            let (pic, bd, bio) = [nn.clone(), norm(&no_parens(&x.name)), norm_v1(&x.name), norm_v1(&no_parens(&x.name))].iter().find_map(|k| info.get(k)).cloned().unwrap_or((None, None, String::new()));
            if let Some(p) = &pic { let _ = std::fs::write(new_ad.join(format!("{n}.jpg")), p); }
            if let Some(b) = &bd { let _ = std::fs::write(new_ad.join(format!("{n}_bg.jpg")), b); }
            st.execute(params![n as i64, x.name, nn, x.albums.len() as i64, tl.len() as i64, secs as i64, cover, pic.is_some() as i64, bd.is_some() as i64, years, bio]).map_err(e)?;
            for (k, &a) in x.albums.iter().enumerate() { sa.execute(params![n as i64, k as i64, a as i64]).map_err(e)?; }
            for (k, &t) in tl.iter().enumerate() { stt.execute(params![n as i64, k as i64, t as i64]).map_err(e)?; }
        }
        // the folder tree: the music folders (under one "Library" node when there are several), their folders, files
        let multi = folders.len() > 1;
        let mut names: Vec<String> = vec![if multi { "Library".into() } else { folders[0].file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| folders[0].to_string_lossy().into_owned()) }];
        let mut parent: Vec<i64> = vec![-1];
        let mut kids: Vec<Vec<usize>> = vec![Vec::new()];
        let mut fls: Vec<Vec<(String, usize)>> = vec![Vec::new()];
        let mut ids: HashMap<PathBuf, usize> = HashMap::new();
        for root in folders {
            let id = if multi {
                let i = names.len();
                names.push(root.to_string_lossy().into_owned()); parent.push(0); kids.push(Vec::new()); fls.push(Vec::new()); kids[0].push(i);
                i
            } else { 0 };
            ids.insert(root.clone(), id);
        }
        fn node(p: &Path, ids: &mut HashMap<PathBuf, usize>, names: &mut Vec<String>, parent: &mut Vec<i64>, kids: &mut Vec<Vec<usize>>, fls: &mut Vec<Vec<(String, usize)>>) -> usize {
            if let Some(&i) = ids.get(p) { return i; }
            let pp = node(p.parent().unwrap_or(p), ids, names, parent, kids, fls);
            let i = names.len();
            names.push(p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
            parent.push(pp as i64); kids.push(Vec::new()); fls.push(Vec::new()); kids[pp].push(i);
            ids.insert(p.to_path_buf(), i);
            i
        }
        for (i, t) in tracks.iter().enumerate() {
            let dirp = t.path.parent().unwrap_or(&t.path).to_path_buf();
            if !folders.iter().any(|r| dirp.starts_with(r)) { continue; }
            let f = node(&dirp, &mut ids, &mut names, &mut parent, &mut kids, &mut fls);
            fls[f].push((t.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), i));
        }
        let mut own = vec![-1i64; names.len()];
        for (i, a) in albums.iter().enumerate() { if let Some(&f) = ids.get(&a.dir) { own[f] = i as i64; } }
        for k in kids.iter_mut() { k.sort_by_key(|&c| names[c].to_lowercase()); }
        for f in fls.iter_mut() { f.sort_by_key(|x| x.0.to_lowercase()); }
        let n = names.len();
        let (mut n_all, mut cov) = (vec![0i64; n], vec![-1i64; n]);
        // children always have larger ids than their parents: one pass from the deepest up
        for i in (0..n).rev() {
            let mut total = fls[i].len() as i64;
            let mut c = -1;
            for &k in &kids[i] { total += n_all[k]; if c < 0 && cov[k] >= 0 { c = cov[k]; } }
            n_all[i] = total;
            cov[i] = if own[i] >= 0 && albums[own[i] as usize].cover >= 0 { own[i] } else { c };
        }
        let mut sf = db.prepare("INSERT INTO folders VALUES(?1,?2,?3,?4,?5,?6,?7,?8)").map_err(e)?;
        let mut sc = db.prepare("INSERT INTO folder_children VALUES(?1,?2,?3)").map_err(e)?;
        let mut sft = db.prepare("INSERT INTO folder_tracks VALUES(?1,?2,?3,?4)").map_err(e)?;
        for i in 0..n {
            sf.execute(params![i as i64, parent[i], names[i], kids[i].len() as i64, fls[i].len() as i64, n_all[i], own[i], cov[i]]).map_err(e)?;
            for (k, &c) in kids[i].iter().enumerate() { sc.execute(params![i as i64, k as i64, c as i64]).map_err(e)?; }
            for (k, (name, t)) in fls[i].iter().enumerate() { sft.execute(params![i as i64, k as i64, *t as i64, name]).map_err(e)?; }
        }
        let mut sm = db.prepare("INSERT INTO meta VALUES(?1,?2)").map_err(e)?;
        sm.execute(params!["size", size.to_string()]).map_err(e)?;
        sm.execute(params!["version", VERSION.to_string()]).map_err(e)?;
        // genres: each spelling folded to one (the most common way it's written), with their albums in the Artist
        // order and the album with the most tracks for a picture; most albums first
        {
            struct G { names: HashMap<String, usize>, albums: Vec<usize>, tracks: usize }
            let mut gm: Vec<G> = Vec::new();
            let mut gi: HashMap<String, usize> = HashMap::new();
            for (i, t) in tracks.iter().enumerate() {
                let _ = i;
                for g in genres_of(&t.m.genre) {
                    let k = norm(&g);
                    if k.is_empty() { continue; }
                    let j = *gi.entry(k).or_insert_with(|| { gm.push(G { names: HashMap::new(), albums: Vec::new(), tracks: 0 }); gm.len() - 1 });
                    *gm[j].names.entry(g).or_default() += 1;
                    gm[j].tracks += 1;
                    let a = aid[&t.album];
                    if gm[j].albums.last() != Some(&a) && !gm[j].albums.contains(&a) { gm[j].albums.push(a); }
                }
            }
            let mut order: Vec<usize> = (0..gm.len()).collect();
            order.sort_by_key(|&j| (usize::MAX - gm[j].albums.len(), usize::MAX - gm[j].tracks));
            let mut sg = db.prepare("INSERT INTO genres VALUES(?1,?2,?3,?4,?5,?6)").map_err(e)?;
            let mut sga = db.prepare("INSERT INTO genre_albums VALUES(?1,?2,?3)").map_err(e)?;
            for (id, &j) in order.iter().enumerate() {
                let g = &mut gm[j];
                g.albums.sort_unstable();
                let name = g.names.iter().max_by_key(|(n, c)| (**c, std::cmp::Reverse((*n).clone()))).map(|(n, _)| n.clone()).unwrap_or_default();
                let cover = g.albums.iter().copied().filter(|&a| albums[a].cover >= 0).max_by_key(|&a| albums[a].tracks.len()).map(|a| a as i64).unwrap_or(-1);
                sg.execute(params![id as i64, name, norm(&name), g.albums.len() as i64, g.tracks as i64, cover]).map_err(e)?;
                for (k, &a) in g.albums.iter().enumerate() { sga.execute(params![id as i64, k as i64, a as i64]).map_err(e)?; }
            }
        }
        let mut sp = db.prepare("INSERT INTO problems VALUES(?1,?2)").map_err(e)?;
        for (p, why) in problems { sp.execute(params![p.to_string_lossy(), why]).map_err(e)?; }
        sm.execute(params!["root", ""]).map_err(e)?; // paths are absolute
        let mut ss = db.prepare("INSERT INTO state VALUES(?1,?2)").map_err(e)?;
        for (k, v) in &state { ss.execute(params![k, v]).map_err(e)?; }
        let paths: Vec<(&Path, u64)> = tracks.iter().enumerate().map(|(i, t)| (t.path.as_path(), i as u64)).collect();
        crate::playlists::carry(&db, old.as_ref(), folders, &paths).map_err(e)?; // playlists: the user's carried over, .m3u files read again
    }
    {
        // every file's tags as read, with its size and modified time (the next scan reuses them when those match)
        let mut sf = db.prepare("INSERT OR REPLACE INTO files VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)").map_err(e)?;
        for (p, (size, mtime), m) in known {
            sf.execute(params![p.to_string_lossy(), size, mtime, m.ok, m.title, m.artist, m.album, m.aa, m.aa_exact, m.year, m.genre, m.disc, m.no, m.secs]).map_err(e)?;
        }
    }
    db.execute_batch("COMMIT").map_err(e)?;
    db.execute_batch(INDEXES).map_err(e)?;
    db.execute_batch("INSERT INTO track_fts(rowid, sx) SELECT id, sx FROM tracks; INSERT INTO lyric_fts(rowid, s) SELECT track, s FROM lyric_s;
        INSERT INTO artist_fts(rowid, nn) SELECT id, nn FROM artists; INSERT INTO track_fts(track_fts) VALUES('optimize'); INSERT INTO lyric_fts(lyric_fts) VALUES('optimize'); ANALYZE;").map_err(e)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shared credits split on ';' too (how many taggers write several artists); one name stays whole.
    #[test]
    fn shared_credits() {
        assert_eq!(split_artists("boy pablo; Cuco"), ["boy pablo", "Cuco"]);
        assert_eq!(split_artists("¥$; Kanye West; Ty Dolla $ign"), ["¥$", "Kanye West", "Ty Dolla $ign"]);
        assert_eq!(split_artists("TV Girl"), ["TV Girl"]);
    }

    #[test]
    fn mpeg_headers() {
        // MPEG-1 layer III 128 kb/s 44.1 kHz: 417 bytes (418 padded); MPEG-2 layer III 64 kb/s 22.05 kHz: 208;
        // MPEG-1 layer II 192 kb/s 48 kHz: 576; MPEG-1 layer I 384 kb/s 44.1 kHz: 416 (4-byte slots)
        assert_eq!(mpeg_frame(&[0xff, 0xfb, 0x90, 0x00]).map(|f| f.0), Some(417));
        assert_eq!(mpeg_frame(&[0xff, 0xfb, 0x92, 0x00]).map(|f| f.0), Some(418));
        assert_eq!(mpeg_frame(&[0xff, 0xf3, 0x80, 0x00]).map(|f| f.0), Some(208));
        assert_eq!(mpeg_frame(&[0xff, 0xfd, 0xa4, 0x00]).map(|f| f.0), Some(576));
        assert_eq!(mpeg_frame(&[0xff, 0xff, 0xc0, 0x00]).map(|f| f.0), Some(416));
        // reserved version, reserved layer, free format, bad bitrate, reserved rate
        for h in [[0xff, 0xeb, 0x90, 0], [0xff, 0xf9, 0x90, 0], [0xff, 0xfb, 0x00, 0], [0xff, 0xfb, 0xf0, 0], [0xff, 0xfb, 0x9c, 0]] { assert_eq!(mpeg_frame(&h), None); }
    }

    /// Blank bytes (more than symphonia's 1 MiB probe window), junk with stray syncs, then frames: found exactly; a file
    /// that starts with a frame or a tag is left alone.
    #[test]
    fn blank_lead_in() {
        let frame = |pad: bool| { let mut f = vec![0xffu8, 0xfb, 0x90 | if pad { 2 } else { 0 }, 0x44]; f.resize(if pad { 418 } else { 417 }, 0x55); f };
        let mut frames = Vec::new();
        for k in 0..6 { frames.extend(frame(k % 3 == 1)); }
        let junk = [0x12u8, 0xff, 0xfb, 0x90, 0x00, 0xff, 0xe3, 0x07, 0xff];
        let p = std::env::temp_dir().join(format!("grovr_scan_leadin_{}.mp3", std::process::id()));
        let mut file = vec![0u8; 2_500_000];
        file.extend(junk);
        file.extend(&frames);
        std::fs::write(&p, &file).unwrap();
        assert_eq!(mpeg_start(&p), 2_500_000 + junk.len() as u64);
        // six frames of 1152 samples, junk between the fourth and fifth skipped, an ID3v1 tag at the end ignored
        let four = 417 * 3 + 418;
        let mut tail = frames[..four].to_vec();
        tail.extend([0u8, 0xff, 0x13]);
        tail.extend(&frames[four..]);
        tail.extend(b"TAG");
        tail.resize(tail.len() + 125, b' ');
        let mut walk = file[..2_500_000 + junk.len()].to_vec();
        walk.extend(&tail);
        std::fs::write(&p, &walk).unwrap();
        let secs = mpeg_walk_secs(&p, mpeg_start(&p)).unwrap();
        assert!((secs - 6.0 * 1152.0 / 44100.0).abs() < 1e-9, "{secs}");
        std::fs::write(&p, &frames).unwrap();
        assert_eq!(mpeg_start(&p), 0);
        let mut tagged = b"ID3\x03\0\0\0\0\0\0".to_vec();
        tagged.extend(&file);
        std::fs::write(&p, &tagged).unwrap();
        assert_eq!(mpeg_start(&p), 0);
        std::fs::write(&p, vec![0u8; 3_000_000]).unwrap();
        assert_eq!(mpeg_start(&p), 0);
        let _ = std::fs::remove_file(&p);
    }

    /// SCAN_READ="<file>;<file>…" prints what the scan reads from each: the first frame's offset, length, tags.
    #[test]
    fn read_env() {
        let Ok(v) = std::env::var("SCAN_READ") else { return };
        for f in v.split(';').filter(|f| !f.is_empty()) {
            let p = Path::new(f);
            let (m, _) = read(p, false);
            println!("{f}: first frame at {}, ok {}, {:.6} s | {} | {} | {} | {} | {}", mpeg_start(p), m.ok, m.secs, m.title, m.artist, m.album, m.year, m.no);
        }
    }
}
