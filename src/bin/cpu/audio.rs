//! Real playback. Two threads, so the window thread never waits on audio:
//!   decoder — opens files (symphonia for FLAC/MP3/M4A/WAV, our own reader for DSF), applies ReplayGain, and keeps a
//!             ring of f32 frames ~1-3 s ahead. At the end of a track it opens the next one into the same ring
//!             (gapless): a mark in the ring says where each track starts.
//!   output  — WASAPI, event-driven, MMCSS "Pro Audio". Shared mode takes f32 at the track's own rate (Windows
//!             converts); exclusive mode takes integers at the track's rate and depth, bit-exact when nothing is
//!             applied (volume 100%, EQ off, no ReplayGain), TPDF-dithered when something is. Volume and the
//!             equalizer run here, so they answer at once instead of after the ring.
//! What differs from Halcyon's engine on purpose: the queue keeps going after a track (Halcyon stops unless repeat or
//! shuffle is on), mono plays at its own speed (Halcyon's exclusive path assumed 2 channels), integer output uses the
//! same 2^(n-1) scale symphonia decodes with (Halcyon's 32767 was one step off), and seeking flushes the ring.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{Decoder, DecoderOptions};
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, StandardTagKey, Tag};
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

use windows::core::{w, GUID, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ};
use windows::Win32::System::Threading::{AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent, WaitForMultipleObjects, INFINITE};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

/// Posted to the window: wparam = kind | generation << 8, lparam = the track.
pub const WM_AUDIO: u32 = 0x8000 + 7;
pub const EV_STARTED: usize = 1; // a track began sounding (the first of a Play, or the next one, gaplessly)
pub const EV_END: usize = 2; // the queue ran out and the last sample has played
pub const EV_ERROR: usize = 3; // a track could not be opened

/// The ring: about 3 s of 44.1 kHz stereo, 0.7 s at 192 kHz.
const CAP: usize = 1 << 18;

pub enum Cmd {
    /// Play a track from `at` seconds; everything queued in the ring is dropped. Generation tags what follows.
    Play { track: u64, path: PathBuf, at: f64, gen: u32 },
    /// What plays after the current track (None: the queue ends there).
    Next(Option<(u64, PathBuf)>),
    Replay(u8), // 0 off, 1 track gain, 2 album gain
    Gapless(bool),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Fmt { pub rate: u32, pub ch: u16, pub bits: u16 } // bits: the source's depth (0 = lossy / float)

#[derive(Clone, Copy)]
enum Kind { Track { track: u64, gen: u32, fmt: Fmt, start: u64, drain: bool, touched: bool }, End { gen: u32 } }
#[derive(Clone, Copy)]
struct Mark { at: u64, kind: Kind }

struct Ring {
    buf: VecDeque<f32>,
    marks: VecDeque<Mark>,
    pushed: u64, popped: u64, // samples ever pushed / taken (marks are placed on this count)
    flush: bool,
    output: (Option<String>, bool), reopen: bool, // the device (None: the system default) and exclusive mode
    eq: (bool, [i8; 10]), eq_ver: u32,
}

pub struct Shared {
    st: Mutex<Ring>, space: Condvar,
    wake: isize, hwnd: isize,
    /// The target volume (f32 bits, already shaped) and pause. The output thread ramps to them.
    vol: AtomicU32, paused: AtomicBool,
    /// What is sounding: its generation, track, frames into it, and rate.
    pub gen: AtomicU32, pub track: AtomicU64, pub frames: AtomicU64, pub rate: AtomicU32,
    /// The output devices (id, name), filled once by the output thread; and what the output is doing, for Settings.
    pub devices: Mutex<Vec<(String, String)>>,
    pub status: Mutex<String>,
    /// More devices playing the same (Settings: "Also play on"), and a count that changes with them.
    also: Mutex<Vec<String>>, also_ver: AtomicU32,
    /// The main device's id as it is now (the system default resolved), so Settings doesn't offer it again.
    pub main_id: Mutex<String>,
}
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    fn wake(&self) { unsafe { let _ = SetEvent(HANDLE(self.wake as _)); } }
    fn post(&self, kind: usize, gen: u32, track: u64) { unsafe { let _ = PostMessageW(HWND(self.hwnd as _), WM_AUDIO, WPARAM(kind | (gen as usize) << 8), LPARAM(track as isize)); } }
}

pub struct Engine { tx: Sender<Cmd>, pub sh: Arc<Shared> }

impl Engine {
    pub fn new(hwnd: HWND) -> Engine {
        let wake = unsafe { CreateEventW(None, false, false, None).map(|h| h.0 as isize).unwrap_or(0) };
        let sh = Arc::new(Shared {
            st: Mutex::new(Ring { buf: VecDeque::with_capacity(CAP), marks: VecDeque::new(), pushed: 0, popped: 0, flush: false, output: (None, false), reopen: false, eq: (false, [0; 10]), eq_ver: 0 }),
            space: Condvar::new(), wake, hwnd: hwnd.0 as isize,
            vol: AtomicU32::new(1f32.to_bits()), paused: AtomicBool::new(true),
            gen: AtomicU32::new(0), track: AtomicU64::new(u64::MAX), frames: AtomicU64::new(0), rate: AtomicU32::new(44100),
            devices: Mutex::new(Vec::new()), status: Mutex::new(String::new()), also: Mutex::new(Vec::new()), also_ver: AtomicU32::new(0), main_id: Mutex::new(String::new()),
        });
        let (tx, rx) = channel();
        let s = sh.clone();
        let _ = std::thread::Builder::new().name("decoder".into()).stack_size(1 << 20).spawn(move || Dec { sh: s, rx, cur: None, next: None, gen: 0, gapless: true, replay: 2, waiting: false, chunk: Vec::with_capacity(1 << 16) }.run());
        let s = sh.clone();
        let _ = std::thread::Builder::new().name("output".into()).stack_size(1 << 20).spawn(move || unsafe { output(s) });
        Engine { tx, sh }
    }
    pub fn send(&self, c: Cmd) { let _ = self.tx.send(c); self.sh.space.notify_all(); }
    pub fn set_paused(&self, p: bool) { self.sh.paused.store(p, Relaxed); self.sh.wake(); }
    /// Volume 0..1 as the slider shows it; heard as its cube (half the slider = -18 dB), 1 = untouched.
    pub fn set_volume(&self, v: f32) { self.sh.vol.store((v * v * v).to_bits(), Relaxed); }
    pub fn set_eq(&self, on: bool, gains: [i8; 10]) {
        let mut st = self.sh.st.lock().unwrap();
        if st.eq != (on, gains) { st.eq = (on, gains); st.eq_ver += 1; }
    }
    /// The devices that play along with the main one (by id); the main device itself is never one of them.
    pub fn set_also(&self, ids: Vec<String>) {
        let mut a = self.sh.also.lock().unwrap();
        if *a != ids { *a = ids; self.sh.also_ver.fetch_add(1, Relaxed); drop(a); self.sh.wake(); }
    }
    pub fn set_output(&self, device: Option<String>, exclusive: bool) {
        let mut st = self.sh.st.lock().unwrap();
        if st.output != (device.clone(), exclusive) { st.output = (device, exclusive); st.reopen = true; drop(st); self.sh.wake(); }
    }
}

// ---------- sources

trait Src: Send {
    fn fmt(&self) -> Fmt;
    /// Appends the next block of interleaved frames; false at the end.
    fn read(&mut self, out: &mut Vec<f32>) -> bool;
}
struct Opened { src: Box<dyn Src>, start: u64, gain: f32 }

/// A stream from Grovr's own decoders (dec/) as a source.
struct Own(Box<dyn crate::dec::Stream>);
impl Src for Own {
    fn fmt(&self) -> Fmt { Fmt { rate: self.0.rate(), ch: self.0.channels(), bits: self.0.bits() } }
    fn read(&mut self, out: &mut Vec<f32>) -> bool { self.0.read(out) }
}

fn open(path: &Path, at: f64, replay: u8) -> Result<Opened, String> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if ext == "dsf" { return Dsf::open(path, at).map(|(s, start)| Opened { src: Box::new(s), start, gain: 1.0 }); }
    if let Some(r) = crate::dec::open(path, at) {
        let (s, start) = r?;
        let i = if replay != 0 { crate::dec::probe(path).unwrap_or_default() } else { Default::default() };
        let rg = Rg { track: i.rg_track_gain, track_peak: i.rg_track_peak, album: i.rg_album_gain, album_peak: i.rg_album_peak };
        return Ok(Opened { src: Box::new(Own(s)), start, gain: rg.gain(replay) });
    }
    let mss = MediaSourceStream::new(crate::scan::media_source(path, &ext).map_err(|e| e.to_string())?, Default::default());
    let mut hint = Hint::new();
    hint.with_extension(&ext);
    // an MPEG file without a Xing / Info header: no gapless trim, and symphonia's guessed length mustn't cut it short
    let gapless = !(matches!(ext.as_str(), "mp3" | "mp2" | "mp1" | "mpa") && crate::scan::mpeg_no_info(path));
    let mut probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions { enable_gapless: gapless, ..Default::default() }, &MetadataOptions::default())
        .map_err(|e| e.to_string())?;
    let mut rg = Rg::default();
    if let Some(m) = probed.metadata.get() { if let Some(r) = m.current() { rg.read(r.tags()); } }
    let mut reader = probed.format;
    if let Some(r) = reader.metadata().current() { rg.read(r.tags()); }
    let track = reader.default_track().ok_or("no audio track")?;
    let (tid, params) = (track.id, track.codec_params.clone());
    let mut dec = symphonia::default::get_codecs().make(&params, &DecoderOptions::default()).map_err(|e| e.to_string())?;
    let rate = params.sample_rate.unwrap_or(44100);
    // MP4's encoder priming (the edit list's media time), which symphonia leaves in: dropped, like other players do
    let delay = if matches!(ext.as_str(), "m4a" | "mp4" | "m4b" | "aac") { mp4_delay(path, rate) } else { 0 };
    let (mut skip, mut start) = (delay, 0u64);
    if at > 0.05 {
        // landed 0.1 s early: a lossy decoder needs the frame before (MDCT overlap, the MP3 bit reservoir) to get the
        // first wanted one right after a reset; the extra is dropped below with the rest
        let from = (at - 0.1).max(0.0) + delay as f64 / rate as f64;
        if let Ok(s) = reader.seek(SeekMode::Accurate, SeekTo::Time { time: Time::from(from), track_id: Some(tid) }) {
            let frames = |ts: u64| match params.time_base { Some(tb) => { let t = tb.calc_time(ts); ((t.seconds as f64 + t.frac) * rate as f64).round() as u64 } None => ts };
            // the wanted frame in whole frames (not via float time, which lands one off), then what to drop to reach it
            start = (at * rate as f64).round() as u64;
            skip = (start + delay).saturating_sub(frames(s.actual_ts));
            let _ = s.required_ts;
        }
        dec.reset();
    }
    let mut s = Sym { reader, dec, tid, f: Fmt { rate, ch: params.channels.map(|c| c.count() as u16).unwrap_or(2), bits: params.bits_per_sample.unwrap_or(0) as u16 }, skip, sb: None, first: Vec::new() };
    // the first block says what the stream really is (HE-AAC's parametric stereo reports mono until decoded)
    let mut first = Vec::new();
    if !s.decode(&mut first, true) { return Err("nothing to decode".into()); }
    s.first = first;
    Ok(Opened { src: Box::new(s), start, gain: rg.gain(replay) })
}

/// The first edit list's media time in an MP4 (in frames at `rate`): where the audio really starts.
fn mp4_delay(path: &Path, rate: u32) -> u64 {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else { return 0 };
    let end = f.metadata().map(|m| m.len()).unwrap_or(0);
    // walks boxes in [from, to) and returns the payload span of the first one named `name`
    fn find(f: &mut std::fs::File, from: u64, to: u64, name: &[u8; 4]) -> Option<(u64, u64)> {
        let mut at = from;
        while at + 8 <= to {
            f.seek(SeekFrom::Start(at)).ok()?;
            let mut h = [0u8; 16];
            f.read_exact(&mut h[..8]).ok()?;
            let mut size = u32::from_be_bytes(h[..4].try_into().unwrap()) as u64;
            let mut hdr = 8;
            if size == 1 { f.read_exact(&mut h[8..16]).ok()?; size = u64::from_be_bytes(h[8..16].try_into().unwrap()); hdr = 16; }
            if size == 0 { size = to - at; }
            if size < hdr { return None; }
            if &h[4..8] == name { return Some((at + hdr, at + size)); }
            at += size;
        }
        None
    }
    let Some(moov) = find(&mut f, 0, end, b"moov") else { return 0 };
    let Some(trak) = find(&mut f, moov.0, moov.1, b"trak") else { return 0 };
    let Some(edts) = find(&mut f, trak.0, trak.1, b"edts") else { return 0 };
    let Some(elst) = find(&mut f, edts.0, edts.1, b"elst") else { return 0 };
    let scale = find(&mut f, trak.0, trak.1, b"mdia").and_then(|m| find(&mut f, m.0, m.1, b"mdhd")).and_then(|(a, _)| {
        let mut b = [0u8; 32];
        f.seek(SeekFrom::Start(a)).ok()?; f.read_exact(&mut b).ok()?;
        Some(if b[0] == 1 { u32::from_be_bytes(b[20..24].try_into().unwrap()) } else { u32::from_be_bytes(b[12..16].try_into().unwrap()) })
    }).unwrap_or(rate).max(1);
    let mut b = [0u8; 28];
    if f.seek(SeekFrom::Start(elst.0)).is_err() || f.read_exact(&mut b).is_err() { return 0 }
    let n = u32::from_be_bytes(b[4..8].try_into().unwrap());
    if n == 0 { return 0; }
    let t = if b[0] == 1 { i64::from_be_bytes(b[16..24].try_into().unwrap()) } else { i32::from_be_bytes(b[12..16].try_into().unwrap()) as i64 };
    if t <= 0 { return 0; }
    (t as u64 * rate as u64 / scale as u64).min(rate as u64) // never more than a second
}

/// ReplayGain from the tags: (gain dB, peak) for the track and the album.
#[derive(Default)]
struct Rg { track: Option<f32>, track_peak: Option<f32>, album: Option<f32>, album_peak: Option<f32> }
impl Rg {
    fn read(&mut self, tags: &[Tag]) {
        for t in tags {
            let num = || t.value.to_string().trim().trim_end_matches("dB").trim_end_matches("db").trim().parse::<f32>().ok();
            let key = t.key.to_ascii_uppercase();
            let k = match t.std_key {
                Some(StandardTagKey::ReplayGainTrackGain) => 0, Some(StandardTagKey::ReplayGainTrackPeak) => 1,
                Some(StandardTagKey::ReplayGainAlbumGain) => 2, Some(StandardTagKey::ReplayGainAlbumPeak) => 3,
                _ if key.ends_with("REPLAYGAIN_TRACK_GAIN") => 0, _ if key.ends_with("REPLAYGAIN_TRACK_PEAK") => 1,
                _ if key.ends_with("REPLAYGAIN_ALBUM_GAIN") => 2, _ if key.ends_with("REPLAYGAIN_ALBUM_PEAK") => 3,
                _ => continue,
            };
            let v = num();
            match k { 0 => self.track = v, 1 => self.track_peak = v, 2 => self.album = v, _ => self.album_peak = v }
        }
    }
    /// The linear gain for a mode (album falls back to track and back), never so loud the peak would clip.
    fn gain(&self, mode: u8) -> f32 {
        let (g, p) = match mode {
            1 => (self.track.or(self.album), self.track_peak.or(self.album_peak)),
            2 => (self.album.or(self.track), self.album_peak.or(self.track_peak)),
            _ => return 1.0,
        };
        let Some(g) = g else { return 1.0 };
        let lin = 10f32.powf(g / 20.0);
        match p { Some(p) if p > 0.0 => lin.min(1.0 / p), _ => lin }
    }
}

struct Sym { reader: Box<dyn FormatReader>, dec: Box<dyn Decoder>, tid: u32, f: Fmt, skip: u64, sb: Option<SampleBuffer<f32>>, first: Vec<f32> }
impl Sym {
    fn decode(&mut self, out: &mut Vec<f32>, learn: bool) -> bool {
        loop {
            let Ok(pkt) = self.reader.next_packet() else { return false };
            if pkt.track_id() != self.tid { continue; }
            let buf = match self.dec.decode(&pkt) { Ok(b) => b, Err(symphonia::core::errors::Error::DecodeError(_)) => continue, Err(_) => return false };
            let spec = *buf.spec();
            let n = buf.frames();
            if n == 0 { continue; }
            if self.sb.as_ref().map_or(true, |b| b.capacity() < buf.capacity() * spec.channels.count()) { self.sb = Some(SampleBuffer::new(buf.capacity() as u64, spec)); }
            let sb = self.sb.as_mut().unwrap();
            sb.copy_interleaved_ref(buf);
            let ch = spec.channels.count();
            if learn { self.f.ch = ch as u16; self.f.rate = spec.rate; }
            let drop = (self.skip.min(n as u64) as usize) * ch;
            self.skip -= (drop / ch) as u64;
            let s = &sb.samples()[drop..n * ch];
            if s.is_empty() { continue; }
            let want = self.f.ch as usize;
            if ch == want { out.extend_from_slice(s); } else {
                // a stream that changes its channel count midway keeps the first count
                for fr in s.chunks_exact(ch) { for c in 0..want { out.push(fr[if ch == 1 { 0 } else { c.min(ch - 1) }]); } }
            }
            return true;
        }
    }
}
impl Src for Sym {
    fn fmt(&self) -> Fmt { self.f }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        if !self.first.is_empty() { out.append(&mut self.first); return true; }
        self.decode(out, false)
    }
}

/// DSF (1-bit DSD) to 88.2 kHz PCM: one FIR low-pass applied while decimating, through per-byte tables (each byte
/// of 8 one-bit samples looks up its share of the sum). Windowed sinc, flat to 20 kHz.
struct Dsf { file: std::io::BufReader<std::fs::File>, ch: usize, d: usize, taps: usize, table: Vec<f32>, hist: Vec<Vec<u8>>, block: Vec<u8>, left_blocks: u64, left_frames: u64, skip: u64, tail: u64, lag: u64, msb: bool, rate: u32 }
impl Dsf {
    fn open(path: &Path, at: f64) -> Result<(Dsf, u64), String> {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut h = [0u8; 92];
        f.read_exact(&mut h).map_err(|e| e.to_string())?;
        let u32at = |o: usize| u32::from_le_bytes(h[o..o + 4].try_into().unwrap());
        let u64at = |o: usize| u64::from_le_bytes(h[o..o + 8].try_into().unwrap());
        if &h[0..4] != b"DSD " || &h[28..32] != b"fmt " || &h[80..84] != b"data" { return Err("not a DSF file".into()); }
        let (ch, fs, bits, nbits, bsz) = (u32at(52) as usize, u32at(56), u32at(60), u64at(64), u32at(72) as usize);
        if ch == 0 || ch > 8 || bsz != 4096 || fs % 88200 != 0 { return Err("unsupported DSF layout".into()); }
        let data_bytes = u64at(84).saturating_sub(12);
        let d = (fs / 88200 / 8) as usize; // bytes per output sample
        let taps = (48 * d).min(768); // bytes in the filter window
        let l = taps * 8;
        let width = 5.5 * fs as f64 / l as f64; // the Blackman window's transition
        let fc = (20000.0 + width / 2.0) / fs as f64;
        let mid = (l as f64 - 1.0) / 2.0;
        let mut hk: Vec<f64> = (0..l).map(|n| {
            let x = n as f64 - mid;
            let sinc = if x == 0.0 { 2.0 * fc } else { (2.0 * std::f64::consts::PI * fc * x).sin() / (std::f64::consts::PI * x) };
            let w = 0.42 - 0.5 * (2.0 * std::f64::consts::PI * n as f64 / (l as f64 - 1.0)).cos() + 0.08 * (4.0 * std::f64::consts::PI * n as f64 / (l as f64 - 1.0)).cos();
            sinc * w
        }).collect();
        let sum: f64 = hk.iter().sum();
        for x in &mut hk { *x /= sum; }
        let mut table = vec![0f32; taps * 256];
        for k in 0..taps { for b in 0..256usize { table[k * 256 + b] = (0..8).map(|i| if (b >> i) & 1 == 1 { hk[8 * k + i] } else { -hk[8 * k + i] }).sum::<f64>() as f32; } }
        let total_frames = nbits / (8 * d as u64);
        let blocks = data_bytes / (4096 * ch as u64);
        // seek: whole blocks, then drop the outputs before the wanted one inside the block
        let want = ((at * 88200.0).round() as u64).min(total_frames);
        let per_block = (4096 / d) as u64;
        let b0 = want / per_block;
        // the filter's window reaches back into the block before: its real bytes (silence only at the very start)
        let mut hist = vec![vec![0x69u8; taps]; ch];
        if b0 > 0 {
            f.seek(SeekFrom::Start(92 + (b0 - 1) * 4096 * ch as u64)).map_err(|e| e.to_string())?;
            let mut prev = vec![0u8; 4096 * ch];
            f.read_exact(&mut prev).map_err(|e| e.to_string())?;
            for (c, h) in hist.iter_mut().enumerate() {
                h.copy_from_slice(&prev[(c + 1) * 4096 - taps..(c + 1) * 4096]);
                if bits == 8 { for b in h.iter_mut() { *b = b.reverse_bits(); } }
            }
        }
        f.seek(SeekFrom::Start(92 + b0 * 4096 * ch as u64)).map_err(|e| e.to_string())?;
        let lag = ((l - 1) / 2 / (8 * d)) as u64; // the filter's delay in output frames, dropped so the timing is the file's
        let s = Dsf { file: std::io::BufReader::with_capacity(4096 * ch, f), ch, d, taps, table, hist, block: vec![0; 4096 * ch], left_blocks: blocks.saturating_sub(b0), left_frames: total_frames - b0 * per_block, skip: want - b0 * per_block + lag, tail: lag, lag, msb: bits == 8, rate: fs / (8 * d as u32) };
        Ok((s, want))
    }
}
impl Src for Dsf {
    fn fmt(&self) -> Fmt { Fmt { rate: self.rate, ch: self.ch as u16, bits: 0 } }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        use std::io::Read;
        let (d, t, per) = (self.d, self.taps, 4096 / self.d);
        // the filter delays the output by `tail` frames (dropped at the start): after the music, that many more are
        // let out of it, fed with silence
        let mut fade = None; // (the first of those frames in this block, its place among them)
        let n = if self.left_blocks > 0 && self.left_frames > 0 && self.file.read_exact(&mut self.block).is_ok() {
            self.left_blocks -= 1;
            let v = per.min(self.left_frames as usize);
            self.left_frames -= v as u64;
            if self.left_frames == 0 || self.left_blocks == 0 {
                // the last block: after the music the file pads with zeros (a full-scale step to DSD); silence instead
                if v < per { for c in 0..self.ch { self.block[c * 4096 + v * d..(c + 1) * 4096].fill(0x69); } }
                let extra = (per - v).min(self.tail as usize);
                if extra > 0 { fade = Some((v, self.lag - self.tail)); }
                self.tail -= extra as u64;
                v + extra
            } else { v }
        } else if self.tail > 0 {
            self.left_blocks = 0; self.left_frames = 0;
            self.block.fill(0x69);
            let v = per.min(self.tail as usize);
            fade = Some((0, self.lag - self.tail));
            self.tail -= v as u64;
            v
        } else { return false };
        let base = out.len();
        out.resize(base + n * self.ch, 0.0);
        for c in 0..self.ch {
            // window = the last `taps` bytes before this block, then the block
            let mut w = std::mem::take(&mut self.hist[c]);
            w.extend_from_slice(&self.block[c * 4096..(c + 1) * 4096]);
            if self.msb { for b in &mut w[t..] { *b = b.reverse_bits(); } }
            for j in 0..n {
                let s = &w[(j + 1) * d..(j + 1) * d + t];
                let mut acc = 0f32;
                for (k, &b) in s.iter().enumerate() { acc += self.table[k * 256 + b as usize]; }
                out[base + j * self.ch + c] = acc;
            }
            let len = w.len();
            w.drain(..len - t);
            self.hist[c] = w;
        }
        // those last frames see the end of the data (half the filter's window is past it): faded out over them, so
        // the track ends on zero instead of on the filter's ripple
        if let Some((from, k0)) = fade {
            for j in from..n {
                let k = k0 + (j - from) as u64;
                let g = 0.5 * (1.0 + (std::f32::consts::PI * (k + 1) as f32 / (self.lag + 1) as f32).cos());
                for x in &mut out[base + j * self.ch..base + (j + 1) * self.ch] { *x *= g; }
            }
        }
        let drop = (self.skip.min(n as u64)) as usize;
        if drop > 0 { out.drain(base..base + drop * self.ch); self.skip -= drop as u64; }
        true
    }
}

// ---------- the decoder thread

struct Dec { sh: Arc<Shared>, rx: Receiver<Cmd>, cur: Option<Opened>, next: Option<(u64, PathBuf)>, gen: u32, gapless: bool, replay: u8, waiting: bool, chunk: Vec<f32> }
impl Dec {
    fn run(mut self) {
        loop {
            loop {
                let c = if self.cur.is_none() { match self.rx.recv() { Ok(c) => c, Err(_) => return } }
                        else { match self.rx.try_recv() { Ok(c) => c, Err(TryRecvError::Empty) => break, Err(_) => return } };
                self.handle(c);
            }
            self.step();
        }
    }
    fn mark(&self, kind: Kind) {
        let mut st = self.sh.st.lock().unwrap();
        let at = st.pushed;
        st.marks.push_back(Mark { at, kind });
        drop(st);
        self.sh.wake();
    }
    fn start(&mut self, track: u64, o: Opened, start: u64, drain: bool) {
        self.mark(Kind::Track { track, gen: self.gen, fmt: o.src.fmt(), start, drain, touched: o.gain != 1.0 });
        self.cur = Some(o);
    }
    fn handle(&mut self, c: Cmd) {
        match c {
            Cmd::Play { track, path, at, gen } => {
                self.gen = gen; self.cur = None; self.waiting = false;
                { let mut st = self.sh.st.lock().unwrap(); st.buf.clear(); st.marks.clear(); st.popped = st.pushed; st.flush = true; }
                self.sh.wake();
                match open(&path, at, self.replay) { Ok(o) => { let s = o.start; self.start(track, o, s, false) } Err(_) => self.sh.post(EV_ERROR, gen, track) }
            }
            Cmd::Next(n) => {
                self.next = n;
                if self.waiting { self.waiting = false; self.advance(); }
                // the queue's end was already written (the window says what follows a track only once it is heard, and
                // a short track can end before that): while the end is still ahead, the next track replaces it
                else if self.cur.is_none() && self.next.is_some() {
                    let mut st = self.sh.st.lock().unwrap();
                    let unheard = matches!(st.marks.back(), Some(Mark { kind: Kind::End { gen }, .. }) if *gen == self.gen);
                    if unheard { st.marks.pop_back(); }
                    drop(st);
                    if unheard { self.advance(); }
                }
            }
            Cmd::Replay(m) => self.replay = m,
            Cmd::Gapless(g) => self.gapless = g,
        }
    }
    /// The current track ended: the next one joins the ring (gaplessly, unless that's off), or the queue ends.
    fn advance(&mut self) {
        match self.next.take() {
            Some((t, p)) => match open(&p, 0.0, self.replay) {
                Ok(o) => { let g = !self.gapless; self.start(t, o, 0, g) }
                Err(_) => { self.waiting = true; self.sh.post(EV_ERROR, self.gen, t); } // the window answers with the one after
            },
            None => self.mark(Kind::End { gen: self.gen }),
        }
    }
    fn step(&mut self) {
        let Some(o) = &mut self.cur else { return };
        self.chunk.clear();
        if !o.src.read(&mut self.chunk) { self.cur = None; self.advance(); return; }
        let g = o.gain;
        if g != 1.0 { for x in &mut self.chunk { *x *= g; } }
        let mut off = 0;
        while off < self.chunk.len() {
            let mut st = self.sh.st.lock().unwrap();
            let room = CAP - st.buf.len();
            if room == 0 {
                drop(self.sh.space.wait_timeout(st, Duration::from_millis(100)).unwrap());
                match self.rx.try_recv() {
                    Ok(c) => { let flush = matches!(c, Cmd::Play { .. }); self.handle(c); if flush { return; } }
                    Err(TryRecvError::Disconnected) => { self.cur = None; return; }
                    Err(TryRecvError::Empty) => {}
                }
                continue;
            }
            let n = room.min(self.chunk.len() - off);
            st.buf.extend(&self.chunk[off..off + n]);
            st.pushed += n as u64;
            off += n;
            drop(st);
            self.sh.wake();
        }
    }
}

// ---------- the output thread

#[derive(Clone, Copy, PartialEq)]
enum Sample { F32, I16, I24, I32 }

/// `slot`: exclusive mode may write a packet now (once after opening or stopping, then once per device event: the
/// device double-buffers, so it takes one on every event even while its padding still shows the other)
struct Out { client: IAudioClient, render: IAudioRenderClient, fmt: Fmt, dch: usize, sample: Sample, frames: u32, started: bool, slot: bool }

const SUB_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const SUB_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
const PKEY_NAME: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0), pid: 14 };

fn wfx(rate: u32, ch: u16, bits: u16, valid: u16, float: bool) -> WAVEFORMATEXTENSIBLE {
    let block = ch * bits / 8;
    // the speaker layout: the usual ones, else the first `ch` positions (a device with 16 channels refuses none)
    let mask = match ch { 1 => 0x4, 2 => 0x3, 4 => 0x33, 6 => 0x3f, 8 => 0x63f, n => ((1u64 << n.min(18)) - 1) as u32 };
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX { wFormatTag: 0xfffe, nChannels: ch, nSamplesPerSec: rate, nAvgBytesPerSec: rate * block as u32, nBlockAlign: block, wBitsPerSample: bits, cbSize: 22 },
        Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: valid }, dwChannelMask: mask, SubFormat: if float { SUB_FLOAT } else { SUB_PCM },
    }
}

unsafe fn device(en: &IMMDeviceEnumerator, id: &Option<String>) -> windows::core::Result<IMMDevice> {
    if let Some(id) = id {
        let w: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
        if let Ok(d) = en.GetDevice(PCWSTR(w.as_ptr())) { return Ok(d); }
    }
    en.GetDefaultAudioEndpoint(eRender, eConsole)
}

unsafe fn list_devices(en: &IMMDeviceEnumerator) -> Vec<(String, String)> {
    let mut v = Vec::new();
    let Ok(c) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return v };
    for i in 0..c.GetCount().unwrap_or(0) {
        let Ok(d) = c.Item(i) else { continue };
        let Ok(id) = d.GetId() else { continue };
        let ids = id.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id.0 as _));
        let name = d.OpenPropertyStore(STGM_READ).and_then(|p| p.GetValue(&PKEY_NAME)).map(|p| p.to_string()).unwrap_or_else(|_| "Output".into());
        v.push((ids, name));
    }
    v
}

/// Opens the device for a format: shared f32 (Windows converts rate and layout), or exclusive integers at the
/// track's own rate, deepest first. Exclusive falls back to shared when the device refuses.
unsafe fn open_out(en: &IMMDeviceEnumerator, output: &(Option<String>, bool), f: Fmt, event: HANDLE, status: &Mutex<String>) -> Option<Out> {
    let dev = device(en, &output.0).ok()?;
    let dch = (f.ch as usize).max(2);
    let khz = format!("{:.1} kHz", f.rate as f32 / 1000.0).replace(".0 kHz", " kHz");
    if output.1 {
        let order: &[(u16, u16, Sample)] = if f.bits == 16 { &[(16, 16, Sample::I16), (32, 24, Sample::I32), (24, 24, Sample::I24), (32, 32, Sample::I32)] } else { &[(32, 24, Sample::I32), (24, 24, Sample::I24), (32, 32, Sample::I32), (16, 16, Sample::I16)] };
        for &(bits, valid, sample) in order {
            let w = wfx(f.rate, dch as u16, bits, valid, false);
            let Ok(client) = dev.Activate::<IAudioClient>(CLSCTX_ALL, None) else { return None };
            let (mut def, mut min) = (0i64, 0i64);
            let _ = client.GetDevicePeriod(Some(&mut def), Some(&mut min));
            let p = def.max(min).max(30_000);
            let mut r = client.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, p, p, &w as *const _ as *const WAVEFORMATEX, None);
            let mut client = client;
            if let Err(e) = &r {
                if e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
                    let n = client.GetBufferSize().unwrap_or(0);
                    let p = (10_000_000.0 * n as f64 / f.rate as f64 + 0.5) as i64;
                    let Ok(c2) = dev.Activate::<IAudioClient>(CLSCTX_ALL, None) else { return None };
                    client = c2;
                    r = client.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, p, p, &w as *const _ as *const WAVEFORMATEX, None);
                }
            }
            if r.is_err() { continue; }
            if client.SetEventHandle(event).is_err() { continue; }
            let (Ok(frames), Ok(render)) = (client.GetBufferSize(), client.GetService::<IAudioRenderClient>()) else { continue };
            *status.lock().unwrap() = format!("Exclusive · {khz} · {valid}-bit");
            return Some(Out { client, render, fmt: f, dch, sample, frames, started: false, slot: true });
        }
    }
    let (client, dch) = shared(&dev, f.rate, dch, 500_000)?;
    client.SetEventHandle(event).ok()?;
    let frames = client.GetBufferSize().ok()?;
    let render = client.GetService::<IAudioRenderClient>().ok()?;
    let mix = client.GetMixFormat().ok().map(|m| { let r = (*m).nSamplesPerSec; CoTaskMemFree(Some(m as _)); r }).unwrap_or(f.rate);
    *status.lock().unwrap() = if output.1 { format!("Shared · {khz} (exclusive refused)") } else if mix != f.rate { format!("Shared · {khz} → {:.1} kHz", mix as f32 / 1000.0).replace(".0 kHz", " kHz") } else { format!("Shared · {khz}") };
    Some(Out { client, render, fmt: f, dch, sample: Sample::F32, frames, started: false, slot: true })
}

/// A shared-mode stream at `rate` with `ch` channels (Windows converts the rate and format); a device that refuses
/// that many channels (a 16-channel virtual cable takes no stereo) is opened with its own count, the music on its
/// first channels. Returns the client and the channel count it took.
unsafe fn shared(dev: &IMMDevice, rate: u32, ch: usize, buf: i64) -> Option<(IAudioClient, usize)> {
    let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    let own = dev.Activate::<IAudioClient>(CLSCTX_ALL, None).ok().and_then(|c| c.GetMixFormat().ok().map(|m| { let n = (*m).nChannels as usize; CoTaskMemFree(Some(m as _)); n }));
    for n in [Some(ch), own.filter(|&n| n != ch && n > 0)].into_iter().flatten() {
        let Ok(client) = dev.Activate::<IAudioClient>(CLSCTX_ALL, None) else { return None };
        let w = wfx(rate, n as u16, 32, 32, true);
        if client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, buf, 0, &w as *const _ as *const WAVEFORMATEX, None).is_ok() { return Some((client, n)); }
    }
    None
}

/// A 10-band peaking equalizer (RBJ biquads, one octave wide), state per channel; changing a band keeps the state.
struct Eq { ver: u32, rate: u32, on: bool, pre: f32, c: [[f64; 5]; 10], z: [[[f64; 2]; 8]; 10] }
const BANDS: [f64; 10] = [32.0, 64.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0];
impl Eq {
    fn set(&mut self, on: bool, g: [i8; 10], rate: u32) {
        let was = self.on;
        self.on = on && g.iter().any(|&x| x != 0);
        // switched back on: start from silence, not from what the filters held when they were switched off
        if self.on && !was { self.z = [[[0.0; 2]; 8]; 10]; }
        for (i, &f0) in BANDS.iter().enumerate() {
            let a = 10f64.powf(g[i] as f64 / 40.0);
            let w0 = 2.0 * std::f64::consts::PI * f0.min(rate as f64 * 0.45) / rate as f64;
            let alpha = w0.sin() / (2.0 * 1.41);
            let a0 = 1.0 + alpha / a;
            self.c[i] = [(1.0 + alpha * a) / a0, -2.0 * w0.cos() / a0, (1.0 - alpha * a) / a0, -2.0 * w0.cos() / a0, (1.0 - alpha / a) / a0];
        }
        // headroom for the loudest point of the whole curve (neighbouring boosts add up, so the biggest band alone
        // isn't enough): the response on a log grid from 20 Hz to Nyquist
        let mut peak = 1f64;
        for k in 0..=240 {
            let f = 20.0 * (rate as f64 * 0.5 / 20.0).powf(k as f64 / 240.0);
            let w = 2.0 * std::f64::consts::PI * f / rate as f64;
            let (c1, s1, c2, s2) = (w.cos(), w.sin(), (2.0 * w).cos(), (2.0 * w).sin());
            let mut m = 1f64;
            for b in &self.c {
                let (nr, ni) = (b[0] + b[1] * c1 + b[2] * c2, -(b[1] * s1 + b[2] * s2));
                let (dr, di) = (1.0 + b[3] * c1 + b[4] * c2, -(b[3] * s1 + b[4] * s2));
                m *= ((nr * nr + ni * ni) / (dr * dr + di * di)).sqrt();
            }
            peak = peak.max(m);
        }
        self.pre = (1.0 / peak) as f32;
        self.rate = rate;
    }
    fn run(&mut self, x: &mut [f32], ch: usize) {
        for fr in x.chunks_exact_mut(ch) {
            for (c, s) in fr.iter_mut().enumerate().take(8) {
                let mut v = *s as f64 * self.pre as f64;
                for b in 0..10 {
                    let k = &self.c[b];
                    let z = &mut self.z[b][c];
                    let y = k[0] * v + z[0];
                    z[0] = k[1] * v - k[3] * y + z[1];
                    z[1] = k[2] * v - k[4] * y;
                    v = y;
                }
                *s = v as f32;
            }
        }
    }
}

unsafe fn output(sh: Arc<Shared>) {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let mut task = 0u32;
    let _ = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task);
    let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { *sh.status.lock().unwrap() = "No audio".into(); return };
    *sh.devices.lock().unwrap() = list_devices(&en);
    // which device "System default" is right now (Settings doesn't offer it to play along with itself)
    if let Some(id) = device(&en, &None).ok().and_then(|d| d.GetId().ok()) { *sh.main_id.lock().unwrap() = id.to_string().unwrap_or_default(); CoTaskMemFree(Some(id.0 as _)); }
    let event = CreateEventW(None, false, false, None).unwrap_or_default();
    let wake = HANDLE(sh.wake as _);
    let mut out: Option<Out> = None;
    // the track sounding: (track, gen, fmt, start frame, frames written, touched)
    let mut cur: Option<(u64, u32, Fmt, u64, u64, bool)> = None;
    let mut gain = 0f32; // the ramped gain (volume × pause)
    let mut eq = Eq { ver: u32::MAX, rate: 0, on: false, pre: 1.0, c: [[0.0; 5]; 10], z: [[[0.0; 2]; 8]; 10] };
    let mut scratch: Vec<f32> = Vec::with_capacity(1 << 16);
    let mut bytes_rng = 0x9e3779b97f4a7c15u64;
    let mut retry = false;
    let log = std::env::var("RT_AUDIOLOG").is_ok(); // testing: device opens on stderr
    // frames made ready for the device but not written yet (device layout, before quantizing). Exclusive mode can
    // only take whole packets (a smaller GetBuffer fails), so a packet is gathered here across a track change, and
    // finished with silence when nothing more can follow (the queue's end, a pause, a track that must play out)
    let mut pend: Vec<f32> = Vec::with_capacity(1 << 15);
    let mut again = false; // more can go into the packet right now: don't wait
    // the devices playing along (Settings: "Also play on"), and what they get of each packet
    let (mut mirrors, mut also_ver, mut mbuf): (Vec<Mirror>, u32, Vec<f32>) = (Vec::new(), u32::MAX, Vec::new());
    loop {
        let busy = out.as_ref().map_or(false, |o| o.started);
        let mut ret = u32::MAX;
        if !again { ret = WaitForMultipleObjects(&[event, wake], false, if busy { 200 } else if retry { 1000 } else { INFINITE }).0; }
        if ret == 0 { if let Some(o) = &mut out { o.slot = true; } } // the device's event: it wants a packet
        again = false;
        retry = false;
        let mut st = sh.st.lock().unwrap();
        // the devices playing along: started and stopped as Settings says (never the main device itself)
        if sh.also_ver.load(Relaxed) != also_ver || st.reopen {
            also_ver = sh.also_ver.load(Relaxed);
            let main = device(&en, &st.output.0).ok().and_then(|d| d.GetId().ok()).map(|p| { let s = p.to_string().unwrap_or_default(); CoTaskMemFree(Some(p.0 as _)); s });
            *sh.main_id.lock().unwrap() = main.clone().unwrap_or_default();
            let want: Vec<String> = sh.also.lock().unwrap().iter().filter(|id| Some(*id) != main.as_ref()).cloned().collect();
            mirrors.retain(|m| { let keep = want.contains(&m.id); if !keep { m.stop(); } keep });
            if log { crate::stall_log(format!("also: main {main:?}, want {want:?}")); }
            for id in want { if !mirrors.iter().any(|m| m.id == id) { mirrors.push(Mirror::start(id)); } }
        }
        if st.flush {
            for m in &mirrors { m.flush(); }
            st.flush = false;
            if let Some(o) = &mut out { let _ = o.client.Stop(); let _ = o.client.Reset(); o.started = false; o.slot = true; }
            cur = None; gain = 0.0; eq.z = [[[0.0; 2]; 8]; 10]; pend.clear();
        }
        if st.reopen { st.reopen = false; out = None; pend.clear(); }
        let paused = sh.paused.load(Relaxed);
        let target = if paused { 0.0 } else { f32::from_bits(sh.vol.load(Relaxed)) };
        let pad = |o: &Out| o.client.GetCurrentPadding().unwrap_or(0);
        // paused and faded out: the fade's last packet goes out, the buffer plays out, then the device stops (and is
        // reset, though empty: an exclusive stream restarted without it takes a packet only every other event)
        if paused && gain <= 0.0 {
            drop(st);
            if let Some(o) = &mut out {
                if !pend.is_empty() {
                    pend.resize(o.frames as usize * o.dch, 0.0);
                    if (o.slot || pad(o) == 0) && write(o, &mut pend).is_err() { out = None; pend.clear(); }
                }
            }
            if let Some(o) = &mut out { if pend.is_empty() && o.started && pad(o) == 0 { let _ = o.client.Stop(); let _ = o.client.Reset(); o.started = false; o.slot = true; } }
            continue;
        }
        // marks at the read head: a track starting (open or reopen the device when its format differs), or the end
        let mut hold = false;
        while let Some(m) = st.marks.front().copied() {
            if m.at > st.popped { break; }
            let queued = out.as_ref().map_or(0, |o| (if o.started { pad(o) as usize } else { 0 }) + pend.len() / o.dch);
            match m.kind {
                Kind::Track { track, gen, fmt, start, drain, touched } => {
                    // what the device was opened with: rate and channels; in exclusive mode also 16-bit or deeper
                    // (shared mode always takes f32, so a depth change alone mustn't break gapless playback)
                    let differs = out.as_ref().map_or(true, |o| o.fmt.rate != fmt.rate || o.fmt.ch != fmt.ch || (o.sample != Sample::F32 && (o.fmt.bits == 16) != (fmt.bits == 16)));
                    if (differs || drain) && queued > 0 { hold = true; break; } // let the last track finish first
                    if differs {
                        // the old stream lets go of the device first (exclusive mode: a second one is refused while it's held)
                        if let Some(o) = out.take() { let _ = o.client.Stop(); }
                        out = open_out(&en, &st.output, fmt, event, &sh.status);
                        if log { crate::stall_log(format!("device open {:?} -> {}", fmt, sh.status.lock().unwrap())); }
                        if out.is_none() { *sh.status.lock().unwrap() = "No output device".into(); retry = true; hold = true; break; }
                        eq.z = [[[0.0; 2]; 8]; 10];
                    }
                    cur = Some((track, gen, fmt, start, 0, touched));
                    sh.gen.store(gen, Relaxed); sh.track.store(track, Relaxed); sh.rate.store(fmt.rate, Relaxed); sh.frames.store(start, Relaxed);
                    sh.post(EV_STARTED, gen, track);
                }
                Kind::End { gen } => {
                    if queued > 0 { hold = true; break; }
                    if let Some(o) = &out { let _ = o.client.Stop(); }
                    out = None; cur = None; // let the device go (exclusive mode would hold it)
                    sh.post(EV_END, gen, 0);
                }
            }
            st.marks.pop_front();
        }
        // the device went away (unplugged, or taken exclusively): open it again for what's sounding
        if out.as_ref().map_or(false, |o| o.client.GetCurrentPadding().is_err()) { out = None; pend.clear(); }
        if let (None, Some(c)) = (&out, &cur) {
            out = open_out(&en, &st.output, c.2, event, &sh.status);
            if log { crate::stall_log(format!("device reopen {:?} -> {}", c.2, sh.status.lock().unwrap())); }
            if out.is_none() { retry = true; continue; }
        }
        let (Some(o), Some(c)) = (out.as_mut(), cur.as_mut()) else { continue };
        if eq.ver != st.eq_ver || eq.rate != o.fmt.rate { eq.ver = st.eq_ver; eq.set(st.eq.0, st.eq.1, o.fmt.rate); }
        let padding = pad(o) as usize;
        let (sch, dch, frames) = (o.fmt.ch as usize, o.dch, o.frames as usize);
        let excl = o.sample != Sample::F32;
        let space = frames - padding.min(frames);
        // room for new frames: exclusive mode fills one whole packet; shared mode whatever the device has room for
        let room = if excl { frames - (pend.len() / dch).min(frames) } else { space.saturating_sub(pend.len() / dch) };
        let limit = st.marks.front().map_or(u64::MAX, |m| m.at - st.popped) as usize / sch;
        let data = st.buf.len() / sch;
        let step = 1.0 / (o.fmt.rate as f32 * 0.008);
        let mut n = if hold { 0 } else { room.min(data).min(limit) };
        if paused { n = n.min(((gain / step).ceil() as usize).max(1)); }
        // an exclusive packet that can't be filled: either the next mark comes first (take it, then go on filling),
        // or nothing more can come now — the rest is silence (at a hold, the queue's end, the pause fade's end, or an
        // underrun while the device runs; before it starts, wait for more instead)
        let mut finish = false;
        if excl && n < room {
            if hold { finish = true; }
            else if limit < data.min(room) { again = true; }
            else { finish = paused || o.started; }
        }
        if n > 0 {
            scratch.clear();
            scratch.extend(st.buf.drain(..n * sch));
            st.popped += (n * sch) as u64;
        }
        drop(st);
        sh.space.notify_one();
        if n > 0 {
            mbuf.clear();
            if eq.on { eq.run(&mut scratch, sch); }
            let exact = !eq.on && gain == 1.0 && target == 1.0 && !c.5;
            let lsb = match o.sample { Sample::I16 => 1.0 / 32768.0, Sample::I24 | Sample::I32 => 1.0 / 8388608.0, Sample::F32 => 0.0 };
            for i in 0..n {
                if gain != target { gain = if gain < target { (gain + step).min(target) } else { (gain - step).max(target) }; }
                let fr = &scratch[i * sch..(i + 1) * sch];
                for k in 0..dch {
                    let mut x = if sch == 1 { if k < 2 { fr[0] } else { 0.0 } } else { fr.get(k).copied().unwrap_or(0.0) }; // mono on both sides; channels the source lacks silent
                    if !exact { x *= gain; }
                    if !mirrors.is_empty() { mbuf.push(x); } // the devices playing along get it before dither
                    if !exact {
                        if lsb > 0.0 { // TPDF dither, one step of the output's depth
                            bytes_rng ^= bytes_rng << 13; bytes_rng ^= bytes_rng >> 7; bytes_rng ^= bytes_rng << 17;
                            let (a, b) = ((bytes_rng & 0xffff) as f32 / 65536.0, ((bytes_rng >> 16) & 0xffff) as f32 / 65536.0);
                            x += (a - b) * lsb;
                        }
                    }
                    pend.push(x);
                }
            }
            c.4 += n as u64;
            for m in &mirrors { m.push(o.fmt.rate, dch, &mbuf); }
        }
        if excl && finish && !pend.is_empty() { pend.resize(frames * dch, 0.0); }
        let ready = pend.len() / dch;
        if ready > 0 && (if excl { ready == frames && o.slot } else { ready <= space }) {
            if write(o, &mut pend).is_err() { out = None; pend.clear(); retry = true; continue; }
        }
        let queued = pad(o) as usize + pend.len() / dch;
        sh.frames.store(c.3 + c.4.saturating_sub(queued as u64), Relaxed);
    }
}

/// Another device playing what the main one plays (Settings: "Also play on"). The output thread hands it each
/// packet (after volume and EQ) through a queue; its own thread plays them in shared mode at the track's rate
/// (Windows converts to the device's), keeping about 60 ms queued. Its clock isn't the main device's: it reads the
/// queue a hair faster or slower (by how far the queue is from 60 ms, at most 0.3%, cubic interpolation) so the two
/// never drift apart, and plays silence while there's nothing (paused, between tracks).
struct Mirror { id: String, q: Arc<(Mutex<MirrorQ>, isize)> }
struct MirrorQ { buf: VecDeque<f32>, rate: u32, ch: usize, stop: bool, flush: bool }
impl Mirror {
    fn start(id: String) -> Mirror {
        let event = unsafe { CreateEventW(None, false, false, None).map(|h| h.0 as isize).unwrap_or(0) };
        let q = Arc::new((Mutex::new(MirrorQ { buf: VecDeque::new(), rate: 0, ch: 2, stop: false, flush: false }), event));
        let (id2, q2) = (id.clone(), q.clone());
        let _ = std::thread::Builder::new().name("also".into()).stack_size(1 << 20).spawn(move || unsafe { mirror_run(&id2, &q2) });
        Mirror { id, q }
    }
    fn wake(&self) { unsafe { let _ = SetEvent(HANDLE(self.q.1 as _)); } }
    fn stop(&self) { self.q.0.lock().unwrap().stop = true; self.wake(); }
    fn flush(&self) { self.q.0.lock().unwrap().flush = true; }
    /// A packet (interleaved, `ch` channels at `rate`); a new format starts the queue afresh.
    fn push(&self, rate: u32, ch: usize, x: &[f32]) {
        let mut q = self.q.0.lock().unwrap();
        if q.rate != rate || q.ch != ch { q.buf.clear(); q.rate = rate; q.ch = ch; }
        q.buf.extend(x.iter().copied());
        let cap = rate as usize * ch; // a device that stopped taking (unplugged) holds a second at most
        if q.buf.len() > cap { let d = q.buf.len() - cap; q.buf.drain(..d); }
    }
}
impl Drop for Mirror { fn drop(&mut self) { self.stop(); } }

unsafe fn mirror_run(id: &str, q: &(Mutex<MirrorQ>, isize)) {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let mut task = 0u32;
    let _ = AvSetMmThreadCharacteristicsW(w!("Audio"), &mut task);
    let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return };
    let event = HANDLE(q.1 as _);
    // the stream: client, render, buffer frames, (rate, channels it's fed), started, the device's channels
    let mut out: Option<(IAudioClient, IAudioRenderClient, u32, (u32, usize), bool, usize)> = None;
    let (mut pos, mut playing, mut tries) = (1.0f64, false, 0u32);
    let log = std::env::var_os("RT_AUDIOLOG").is_some();
    let (mut t_log, mut dry, mut wrote, mut got) = (std::time::Instant::now(), 0u32, 0usize, 0usize); // (testing: a line a second)
    let mut frame = Vec::new();
    loop {
        let _ = windows::Win32::System::Threading::WaitForSingleObject(event, 20);
        let mut qq = q.0.lock().unwrap();
        if qq.stop { break; }
        if qq.flush { qq.flush = false; qq.buf.clear(); playing = false; pos = 1.0; }
        let (rate, ch) = (qq.rate, qq.ch.max(1));
        if rate == 0 { continue; }
        // (re)opened for the format sounding; a device that's gone is tried again now and then
        if out.as_ref().map_or(true, |o| o.3 != (rate, ch)) {
            drop(qq);
            if let Some(o) = out.take() { let _ = o.0.Stop(); }
            if tries > 0 { tries -= 1; continue; }
            // (only by its id: never the default device instead, which `device` would fall back to)
            let w16: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
            let open = || -> Option<(IAudioClient, IAudioRenderClient, u32, usize)> {
                let dev = en.GetDevice(PCWSTR(w16.as_ptr())).ok()?;
                let (client, och) = shared(&dev, rate, ch, 400_000)?;
                client.SetEventHandle(event).ok()?;
                Some((client.clone(), client.GetService::<IAudioRenderClient>().ok()?, client.GetBufferSize().ok()?, och))
            };
            let r = open();
            if std::env::var_os("RT_AUDIOLOG").is_some() { crate::stall_log(format!("also {id}: open {rate} Hz {ch} ch -> {:?}", r.as_ref().map(|x| (x.2, x.3)))); }
            match r { Some((c, r, f, och)) => { out = Some((c, r, f, (rate, ch), false, och)); playing = false; } None => { tries = 100; } }
            continue;
        }
        let Some(o) = out.as_mut() else { continue };
        let Ok(pad) = o.0.GetCurrentPadding() else { out = None; tries = 100; continue };
        let space = o.2.saturating_sub(pad) as usize;
        if space == 0 { continue; }
        // how much is queued against the 60 ms it should hold: read a little faster when there's more, slower when less
        let target = rate as f64 * 0.06;
        let have = (qq.buf.len() / ch) as f64 - pos;
        if !playing && have >= target { playing = true; if std::env::var_os("RT_AUDIOLOG").is_some() { crate::stall_log(format!("also: playing, {have:.0} frames queued, space {space}")); } }
        let r = 1.0 + ((have - target) / target * 0.003).clamp(-0.003, 0.003);
        frame.clear();
        let mut made = 0;
        if playing {
            while made < space {
                let i = pos.floor() as usize;
                if (i + 3) * ch > qq.buf.len() { playing = false; dry += 1; break; } // ran dry: silence until it fills again
                let t = (pos - i as f64) as f32;
                for c in 0..o.5 {
                    if c >= ch { frame.push(0.0); continue; } // channels the music hasn't: silent
                    let s = |k: usize| qq.buf[(i + k - 1) * ch + c];
                    let (a, b, cc, d) = (s(0), s(1), s(2), s(3));
                    // cubic Hermite between b and cc
                    frame.push(b + 0.5 * t * (cc - a + t * (2.0 * a - 5.0 * b + 4.0 * cc - d + t * (3.0 * (b - cc) + d - a))));
                }
                pos += r;
                made += 1;
            }
            // the frames read are let go (one kept for the curve)
            let used = (pos.floor() as usize).saturating_sub(1).min(qq.buf.len() / ch);
            qq.buf.drain(..used * ch);
            pos -= used as f64;
        }
        drop(qq);
        wrote += space; got += made;
        if log && t_log.elapsed().as_secs_f32() >= 1.0 {
            crate::stall_log(format!("also: queue {:.0} ms, speed {:.5}, wrote {wrote} frames ({got} music), ran dry {dry}x, space now {space}", have / rate as f64 * 1000.0, r));
            (t_log, dry, wrote, got) = (std::time::Instant::now(), 0, 0, 0);
        }
        frame.resize(space * o.5, 0.0); // the rest silence
        let Ok(p) = o.1.GetBuffer(space as u32) else { out = None; tries = 100; continue };
        std::ptr::copy_nonoverlapping(frame.as_ptr(), p as *mut f32, space * o.5);
        if o.1.ReleaseBuffer(space as u32, 0).is_err() { out = None; tries = 100; continue; }
        if !o.4 && o.0.Start().is_ok() { o.4 = true; }
    }
    if let Some(o) = out { let _ = o.0.Stop(); }
    let _ = windows::Win32::Foundation::CloseHandle(event);
}

/// Writes the ready frames to the device (quantized to its format) and starts it. Ok(false): no room yet (kept for
/// the next event); Err: the device failed.
unsafe fn write(o: &mut Out, pend: &mut Vec<f32>) -> Result<bool, ()> {
    let n = pend.len() / o.dch;
    let p = match o.render.GetBuffer(n as u32) { Ok(p) => p, Err(e) if e.code() == AUDCLNT_E_BUFFER_TOO_LARGE => { o.slot = false; return Ok(false) } Err(_) => return Err(()) };
    for (at, &x) in pend.iter().enumerate() {
        match o.sample {
            Sample::F32 => *(p as *mut f32).add(at) = x,
            Sample::I16 => *(p as *mut i16).add(at) = (x * 32768.0).round().clamp(-32768.0, 32767.0) as i16,
            Sample::I32 => *(p as *mut i32).add(at) = ((x * 8388608.0).round().clamp(-8388608.0, 8388607.0) as i32) << 8,
            Sample::I24 => { let v = ((x * 8388608.0).round().clamp(-8388608.0, 8388607.0) as i32).to_le_bytes(); let q = p.add(at * 3); *q = v[0]; *q.add(1) = v[1]; *q.add(2) = v[2]; }
        }
    }
    if o.render.ReleaseBuffer(n as u32, 0).is_err() { return Err(()); }
    pend.clear();
    o.slot = false;
    if !o.started && o.client.Start().is_ok() { o.started = true; }
    Ok(true)
}

/// A track decoded from its start the way playback does (ReplayGain off), for converting it (share.rs).
pub struct Reader(Opened);
impl Reader {
    pub fn open(path: &Path) -> Result<Reader, String> { open(path, 0.0, 0).map(Reader) }
    pub fn fmt(&self) -> Fmt { self.0.src.fmt() }
    /// Appends the next block of interleaved frames; false at the end.
    pub fn read(&mut self, out: &mut Vec<f32>) -> bool { self.0.src.read(out) }
}

/// Testing: decode a file from `at` seconds the way playback does (ReplayGain off) and write raw f32 frames.
pub fn dump(path: &Path, at: f64, out: &Path) -> Result<Fmt, String> {
    let mut o = open(path, at, 0)?;
    let mut all = Vec::new();
    let mut v = Vec::new();
    while { v.clear(); o.src.read(&mut v) } { all.extend(v.iter().flat_map(|x| x.to_le_bytes())); }
    std::fs::write(out, all).map_err(|e| e.to_string())?;
    Ok(o.src.fmt())
}
