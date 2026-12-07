//! SNES SPC (.spc): a snapshot of the Super Nintendo's sound module — the SPC700's registers, its 64 KB of RAM,
//! the 128 DSP registers and the boot ROM area — that plays by running the module's own program. The file: a
//! 0x100-byte header (signature, CPU registers, an ID666 tag in its text or binary layout), the RAM at 0x100, the DSP
//! registers at 0x10100, 64 bytes of "extra RAM" at 0x101C0, then optionally an extended "xid6" tag at 0x10200.
//!
//! The emulation (apu.rs: SPC700 CPU, timers, memory map; dsp.rs: the S-DSP) is modelled on Game_Music_Emu's SPC
//! core and its playback layer, so the output matches libgme at 32 kHz sample for sample: the same 1.4× output gain,
//! the same skipping of up to 2 s of silence at the start (in blocks of 1024 frames), the same 6-seconds-of-silence
//! end (after which this decoder plays silence to the track's length), and gme's exponential fade.
//!
//! Length: the ID666 play time and fade (gme's own reading of the play time: text digits, else a binary 16-bit
//! value; the fade in the same layout). A track without a play time gets gme's defaults: 2:30 then an 8-second fade.
//! A play time with no fade gets gme's 50 ms fade, so the cut doesn't click. Tags: title = song, album = game,
//! artist = artist (or the dumper), and from xid6 the OST track / disc and the copyright year.
//!
//! Seeking runs the emulation from the start (there's no other way to know the state); snapshots taken every
//! 15 s along the way (for the last few files) let later seeks start from the nearest one.
mod apu;
mod dsp;
pub(super) mod sjis;
#[cfg(test)]
mod tests;

use super::{tags, Info, Stream};
use apu::Apu;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

pub const EXTS: &[&str] = &["spc"];

const RATE: u32 = 32000;
/// The shortest file gme plays: header, RAM and DSP registers.
const MIN_SIZE: usize = 0x10180;
/// Where the xid6 tag starts.
const XID6_AT: usize = 0x10200;
/// Frames per playback step (ffmpeg's libgme demuxer asks gme for 256 samples at a time; the silence handling
/// depends on the step, so this one keeps the output identical).
const STEP: usize = 128;
/// Frames handed out per `read`.
const CHUNK: usize = 4096;
/// Steps between seek snapshots (15 s).
const SNAP_EVERY: u64 = 15 * RATE as u64 / STEP as u64;
const SNAPS_PER_FILE: usize = 48;
const SNAP_FILES: usize = 3;
/// gme's output gain for SPC: 1.4 in 8.8 fixed point.
const GAIN: i32 = 358;

// ---------------------------------------------------------------- tags

#[derive(Default, Debug, Clone, PartialEq)]
struct Tags {
    song: String,
    game: String,
    artist: String,
    dumper: String,
    comment: String,
    ost: String,
    year: u32,
    track: u32,
    disc: u32,
    /// play time in seconds (0: none) and fade in ms
    len_secs: u32,
    fade_ms: u32,
}

/// A tag string: up to the first NUL, trimmed; UTF-8 when it is, else Shift-JIS (code page 932, what Japanese
/// rips use) when it parses as that, else Latin-1.
pub(super) fn text(b: &[u8]) -> String {
    static SJIS: std::sync::OnceLock<Vec<char>> = std::sync::OnceLock::new();
    let b = &b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())];
    if let Ok(s) = std::str::from_utf8(b) { return s.trim().to_string(); }
    let mut s = String::new();
    let mut i = 0;
    let mut sjis = true;
    while i < b.len() {
        let c = b[i];
        match c {
            0x00..=0x7F => s.push(c as char),
            0xA1..=0xDF => s.push(char::from_u32(0xFF61 + (c - 0xA1) as u32).unwrap_or('\u{FFFD}')),
            0x81..=0x9F | 0xE0..=0xFC if i + 1 < b.len() && matches!(b[i + 1], 0x40..=0x7E | 0x80..=0xFC) => {
                let lead = if c < 0xA0 { c - 0x81 } else { c - 0xE0 + 31 } as usize;
                let t = b[i + 1];
                let trail = if t < 0x7F { t - 0x40 } else { t - 0x80 + 63 } as usize;
                let table = SJIS.get_or_init(|| sjis::TABLE.chars().collect());
                s.push(table.get(lead * 188 + trail).copied().unwrap_or('\u{FFFD}'));
                i += 1;
            }
            _ => {
                sjis = false;
                break;
            }
        }
        i += 1;
    }
    if !sjis { s = b.iter().map(|&c| c as char).collect(); }
    s.trim().to_string()
}

/// gme's reading of a decimal field: digits up to the first non-digit (a lone digit followed by an artist field that
/// starts right after it doesn't count).
fn digits(h: &[u8], at: usize, n: usize) -> u32 {
    let mut v = 0u32;
    for i in 0..n {
        let d = h[at + i].wrapping_sub(b'0');
        if d > 9 {
            if i == 1 && (h[0xB0] != 0 || h[0xB1] == 0) { v = 0; }
            break;
        }
        v = v * 10 + d as u32;
    }
    v
}

/// The ID666 tag in the 0x100-byte header and the xid6 tag (if any) after the RAM.
fn parse_tags(h: &[u8], xid6: &[u8]) -> Tags {
    let mut t = Tags::default();
    if h.len() < 0x100 { return t; }
    if h[0x23] == 0x1A {
        // play time: text digits, else binary
        let txt = digits(h, 0xA9, 3);
        let (len, text_layout) = if txt == 0 || txt > 0x1FFF { (u16::from_le_bytes([h[0xA9], h[0xAA]]) as u32, false) } else { (txt, true) };
        if len < 0x1FFF { t.len_secs = len; }
        t.fade_ms = if text_layout {
            digits(h, 0xAC, 5)
        } else {
            let f = u32::from_le_bytes([h[0xAC], h[0xAD], h[0xAE], h[0xAF]]);
            if f <= 600_000 { f } else { 0 }
        };
        t.song = text(&h[0x2E..0x4E]);
        t.game = text(&h[0x4E..0x6E]);
        t.dumper = text(&h[0x6E..0x7E]);
        t.comment = text(&h[0x7E..0x9E]);
        // the artist is at 0xB1 in the text layout, 0xB0 in the binary one
        let off = (h[0xB0] < b' ' || h[0xB0].is_ascii_digit()) as usize;
        t.artist = text(&h[0xB0 + off..0xD0]);
    }
    if xid6.len() >= 8 && &xid6[0..4] == b"xid6" {
        let size = u32::from_le_bytes([xid6[4], xid6[5], xid6[6], xid6[7]]) as usize;
        let end = xid6.len().min(8usize.saturating_add(size));
        let mut p = 8;
        while end - p >= 4 {
            let (id, typ) = (xid6[p], xid6[p + 1]);
            let data = u16::from_le_bytes([xid6[p + 2], xid6[p + 3]]) as u32;
            let len = if typ != 0 { data as usize } else { 0 };
            p += 4;
            if len > end - p { break; }
            let v = &xid6[p..p + len];
            match id {
                0x01 => t.song = text(v),
                0x02 => t.game = text(v),
                0x03 => t.artist = text(v),
                0x04 => t.dumper = text(v),
                0x07 => t.comment = text(v),
                0x10 => t.ost = text(v),
                0x11 if typ == 0 => t.disc = data & 0xFF,
                0x12 if typ == 0 => t.track = data >> 8,
                0x14 if typ == 0 => t.year = data,
                _ => {}
            }
            p += len;
            // blocks are padded to 4 bytes with zeros (some files don't pad)
            let unaligned = p;
            while p & 3 != 0 && p < end {
                if xid6[p] != 0 {
                    p = unaligned;
                    break;
                }
                p += 1;
            }
        }
    }
    t
}

/// The play time before the fade and the fade, in ms.
fn timing(t: &Tags) -> (u64, u64) {
    if t.len_secs == 0 { return (150_000, 8_000); }
    (t.len_secs as u64 * 1000, if t.fade_ms == 0 { 50 } else { t.fade_ms as u64 })
}

fn check(data: &[u8]) -> Result<(), String> {
    if data.len() < 27 || &data[..27] != b"SNES-SPC700 Sound File Data" { return Err("not an SPC file".into()); }
    if data.len() < MIN_SIZE { return Err("truncated SPC file".into()); }
    Ok(())
}

// ---------------------------------------------------------------- playback

#[inline(always)]
fn clamp16(v: i32) -> i32 { if v as i16 as i32 != v { (v >> 31) ^ 0x7FFF } else { v } }

/// Runs the emulator for `out.len()` samples (gme's emu_play): the output gain, or silence once the emulation ended.
fn emu_play(apu: &mut Apu, emu_time: &mut i64, emu_ended: &mut bool, out: &mut [i16]) {
    *emu_time += out.len() as i64;
    if *emu_ended {
        out.fill(0);
    } else if apu.play(out) {
        // the CPU stopped: gme ends the track (this block keeps its samples, without the gain)
        *emu_ended = true;
    } else {
        for s in out.iter_mut() { *s = clamp16((*s as i32 * GAIN) >> 8) as i16; }
    }
}

/// The run of silent samples (within ±8) at the end of a block; the first sample never counts.
fn count_silence(s: &[i16]) -> i64 {
    let mut p = s.len();
    while p > 1 {
        p -= 1;
        if (s[p] as i32 + 8) as u32 > 16 { return (s.len() - p) as i64; }
    }
    s.len() as i64
}

/// unit / 2^(x / step)
fn int_log(x: i64, step: i64, unit: i64) -> i64 {
    let shift = x / step;
    let fraction = (x - shift * step) * unit / step;
    if !(0..=62).contains(&shift) { return 0; }
    ((unit - fraction) + (fraction >> 1)) >> shift
}

const BUF: i64 = 2048;

/// The emulator and gme's Music_Emu layer around it (silence skipping, silence detection, fade). Times are in
/// samples (2 per frame).
#[derive(Clone)]
struct Emu {
    apu: Apu,
    out_time: i64,
    emu_time: i64,
    emu_ended: bool,
    ended: bool,
    fade_start: i64,
    fade_step: i64,
    silence_time: i64,
    silence_count: i64,
    buf_remain: i64,
    buf: Box<[i16; BUF as usize]>,
    /// playback steps done
    steps: u64,
}

impl Emu {
    fn new(data: &[u8], len_ms: u64, fade_ms: u64) -> Emu {
        let mut apu = Apu::load(data);
        apu.clear_echo();
        let mut e = Emu {
            apu,
            out_time: 0,
            emu_time: 0,
            emu_ended: false,
            ended: false,
            fade_start: i32::MAX as i64 / 2 + 1,
            fade_step: 1,
            silence_time: 0,
            silence_count: 0,
            buf_remain: 0,
            buf: Box::new([0; BUF as usize]),
            steps: 0,
        };
        e.fade_step = (RATE as i64 * fade_ms as i64 / (512 * 8 * 1000 / 2)).max(1);
        e.fade_start = ((len_ms / 1000) as i64 * RATE as i64 + (len_ms % 1000) as i64 * RATE as i64 / 1000) * 2;
        // skip up to 2 s of silence at the start
        while e.emu_time < 2 * 2 * RATE as i64 {
            e.fill_buf();
            if e.buf_remain != 0 || e.emu_ended { break; }
        }
        e.emu_time = e.buf_remain;
        e.out_time = 0;
        e.silence_time = 0;
        e.silence_count = 0;
        e
    }

    fn fill_buf(&mut self) {
        if !self.emu_ended {
            emu_play(&mut self.apu, &mut self.emu_time, &mut self.emu_ended, &mut self.buf[..]);
            let silence = count_silence(&self.buf[..]);
            if silence < BUF {
                self.silence_time = self.emu_time - silence;
                self.buf_remain = BUF;
                return;
            }
        }
        self.silence_count += BUF;
    }

    /// The next STEP frames (gme's Music_Emu::play).
    fn play(&mut self, out: &mut [i16; STEP * 2]) {
        let n = out.len() as i64;
        self.steps += 1;
        if self.ended {
            out.fill(0);
            self.out_time += n;
            return;
        }
        let mut pos = 0i64;
        if self.silence_count != 0 {
            // during silence, run the emulator ahead to see whether it ends
            let ahead = 3 * (self.out_time + n - self.silence_time) + self.silence_time;
            while self.emu_time < ahead && self.buf_remain == 0 && !self.emu_ended { self.fill_buf(); }
            pos = self.silence_count.min(n);
            out[..pos as usize].fill(0);
            self.silence_count -= pos;
            if self.emu_time - self.silence_time > 6 * 2 * RATE as i64 {
                self.ended = true;
                self.emu_ended = true;
                self.silence_count = 0;
                self.buf_remain = 0;
            }
        }
        if self.buf_remain != 0 {
            let k = self.buf_remain.min(n - pos);
            let from = (BUF - self.buf_remain) as usize;
            out[pos as usize..(pos + k) as usize].copy_from_slice(&self.buf[from..from + k as usize]);
            self.buf_remain -= k;
            pos += k;
        }
        let remain = n - pos;
        if remain != 0 {
            let o = &mut out[pos as usize..];
            emu_play(&mut self.apu, &mut self.emu_time, &mut self.emu_ended, o);
            self.ended |= self.emu_ended;
            let silence = count_silence(o);
            if silence < remain { self.silence_time = self.emu_time - silence; }
            if self.emu_time - self.silence_time >= BUF { self.fill_buf(); }
        }
        if self.fade_start >= 0 && self.out_time > self.fade_start {
            // the fade, in blocks of 512 samples
            for i in (0..n).step_by(512) {
                let gain = int_log((self.out_time + i - self.fade_start) / 512, self.fade_step, 1 << 14);
                if gain < (1 << 14) >> 8 {
                    self.ended = true;
                    self.emu_ended = true;
                }
                for s in &mut out[i as usize..(i + 512).min(n) as usize] { *s = ((*s as i64 * gain) >> 14) as i16; }
            }
        }
        self.out_time += n;
    }
}

// ---------------------------------------------------------------- seek snapshots

/// A file as it was: path, length, modification time.
type Key = (PathBuf, u64, Option<SystemTime>);
/// Emulator states every SNAP_EVERY steps, for the last few files.
static SNAPS: Mutex<Vec<(Key, Vec<Box<Emu>>)>> = Mutex::new(Vec::new());

fn file_key(path: &Path) -> Option<Key> {
    let m = std::fs::metadata(path).ok()?;
    Some((path.to_path_buf(), m.len(), m.modified().ok()))
}

/// The latest snapshot at or before step `step`.
fn snap_before(key: &Key, step: u64) -> Option<Box<Emu>> {
    let mut all = SNAPS.lock().ok()?;
    let i = all.iter().position(|(k, _)| k == key)?;
    let e = all.remove(i);
    let found = e.1.iter().filter(|s| s.steps <= step).max_by_key(|s| s.steps).cloned();
    all.push(e);
    found
}

fn snap_save(key: &Key, emu: &Emu) {
    let Ok(mut all) = SNAPS.lock() else { return };
    let i = match all.iter().position(|(k, _)| k == key) {
        Some(i) => i,
        None => {
            if all.len() >= SNAP_FILES { all.remove(0); }
            all.push((key.clone(), Vec::new()));
            all.len() - 1
        }
    };
    let list = &mut all[i].1;
    if list.len() < SNAPS_PER_FILE && !list.iter().any(|s| s.steps == emu.steps) { list.push(Box::new(emu.clone())); }
}

// ---------------------------------------------------------------- stream

struct Spc {
    emu: Box<Emu>,
    step: [i16; STEP * 2],
    /// frames of `step` already handed out
    used: usize,
    /// frames handed out so far (from the start of the track) and the track's length
    pos: u64,
    total: u64,
    key: Option<Key>,
}

impl Spc {
    fn next_step(&mut self) {
        if self.emu.steps > 0 && self.emu.steps % SNAP_EVERY == 0 {
            if let Some(k) = &self.key { snap_save(k, &self.emu); }
        }
        self.emu.play(&mut self.step);
        self.used = 0;
    }
}

impl Stream for Spc {
    fn rate(&self) -> u32 { RATE }
    fn channels(&self) -> u16 { 2 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        if self.pos >= self.total { return false; }
        let mut left = (self.total - self.pos).min(CHUNK as u64) as usize;
        out.reserve(left * 2);
        while left > 0 {
            if self.used == STEP { self.next_step(); }
            let n = (STEP - self.used).min(left);
            out.extend(self.step[self.used * 2..(self.used + n) * 2].iter().map(|&s| s as f32 * (1.0 / 32768.0)));
            self.used += n;
            left -= n;
            self.pos += n as u64;
        }
        true
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    check(&data)?;
    let t = parse_tags(&data[..0x100], data.get(XID6_AT..).unwrap_or(&[]));
    let (len_ms, fade_ms) = timing(&t);
    let total = (len_ms + fade_ms) * (RATE as u64 / 1000);
    let want = if at.is_finite() && at > 0.0 { ((at * RATE as f64).round() as u64).min(total) } else { 0 };
    let key = file_key(path);
    let (step, off) = (want / STEP as u64, (want % STEP as u64) as usize);
    let emu = key.as_ref().and_then(|k| snap_before(k, step)).unwrap_or_else(|| Box::new(Emu::new(&data, len_ms, fade_ms)));
    let mut s = Spc { emu, step: [0; STEP * 2], used: STEP, pos: want, total, key };
    while s.emu.steps < step { s.next_step(); }
    s.used = STEP;
    if off > 0 {
        s.next_step();
        s.used = off;
    }
    Ok((Box::new(s), want))
}

pub fn probe(path: &Path) -> Option<Info> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let size = f.metadata().ok()?.len();
    let mut h = vec![0u8; 0x100];
    f.read_exact(&mut h).ok()?;
    if &h[..27] != b"SNES-SPC700 Sound File Data" || size < MIN_SIZE as u64 { return None; }
    let mut x = Vec::new();
    if size > XID6_AT as u64 && size <= XID6_AT as u64 + (1 << 20) {
        f.seek(SeekFrom::Start(XID6_AT as u64)).ok()?;
        f.read_to_end(&mut x).ok()?;
    }
    let t = parse_tags(&h, &x);
    Some(info(&t))
}

fn info(t: &Tags) -> Info {
    let (len_ms, fade_ms) = timing(t);
    let mut i = Info { secs: (len_ms + fade_ms) as f64 / 1000.0, track: t.track, disc: t.disc, ..Default::default() };
    tags::set(&mut i, "title", &t.song);
    tags::set(&mut i, "album", &t.game);
    tags::set(&mut i, "album", &t.ost);
    tags::set(&mut i, "artist", &t.artist);
    tags::set(&mut i, "artist", &t.dumper);
    if t.year != 0 { tags::set(&mut i, "year", &t.year.to_string()); }
    i
}
