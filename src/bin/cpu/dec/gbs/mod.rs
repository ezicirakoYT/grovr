//! Game Boy Sound System (GBS v1): a Game Boy music driver and its data, ripped from a game, with a header saying where
//! it loads and which routines to call. Played by emulating the console: the SM83 CPU running the driver (cpu.rs) and
//! the APU it writes (apu.rs), synthesized band-limited at 44.1 kHz (synth.rs).
//!
//! The header ($70 bytes): "GBS", version, song count, first song, load / init / play addresses, stack pointer, timer
//! modulo and control (play-call rate), then title, author and copyright (32 bytes each). The data follows, loaded at
//! the load address; beyond $4000 it's in 16 KiB banks the driver switches.
//!
//! One file holds many songs: track paths are "<file>?<n>". A GBS has no song lengths: each song plays 2:30 (the
//! length Game_Music_Emu gives a GBS song), fading out over its last 8 seconds. Seeking emulates from the song's start
//! (no synthesis until just before the target), so it lands on exactly the frame a straight decode would reach.
use super::{split_sub, tags, Info, Stream};
use std::path::Path;

mod apu;
mod cpu;
mod synth;
#[cfg(test)]
mod tests;

use cpu::Machine;
use synth::RATE;

pub const EXTS: &[&str] = &["gbs"];

/// Seconds a song plays (Game_Music_Emu's default for formats without lengths), the last FADE of them fading out.
const SONG_SECS: u64 = 150;
const FADE_SECS: u64 = 8;
/// Frames handed out per `read`.
const CHUNK: usize = 4096;
/// A seek synthesizes this many frames before its target (the high-pass's memory, many times over).
const PREROLL: i64 = 16384;
/// The most data a GBS can bank in (256 banks).
const MAX_ROM: usize = 0x40_0000;

struct Header {
    songs: u32,
    first: u32,
    load: u16,
    init: u16,
    play: u16,
    sp: u16,
    tma: u8,
    tac: u8,
    title: String,
    author: String,
    copyright: String,
}

fn text(b: &[u8]) -> String {
    let b = &b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())];
    // ASCII in practice; anything else read as Latin-1
    b.iter().map(|&c| c as char).collect::<String>().trim().to_string()
}

fn header(b: &[u8]) -> Result<Header, String> {
    if b.len() < 0x70 || &b[0..3] != b"GBS" { return Err("not a GBS file".into()); }
    let u16at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
    let h = Header {
        songs: b[4] as u32,
        first: b[5] as u32,
        load: u16at(6),
        init: u16at(8),
        play: u16at(10),
        sp: u16at(12),
        tma: b[14],
        tac: b[15],
        title: text(&b[0x10..0x30]),
        author: text(&b[0x30..0x50]),
        copyright: text(&b[0x50..0x70]),
    };
    if h.songs == 0 { return Err("GBS file without songs".into()); }
    if h.load >= 0x8000 { return Err(format!("GBS load address ${:04X} is outside ROM", h.load)); }
    Ok(h)
}

fn read_header(path: &Path) -> Result<Header, String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut b = [0u8; 0x70];
    f.read_exact(&mut b).map_err(|_| "not a GBS file".to_string())?;
    header(&b)
}

/// How many songs a GBS file holds (1 when it isn't readable).
pub fn songs(path: &Path) -> u32 {
    let (file, _) = split_sub(path);
    read_header(&file).map_or(1, |h| h.songs.max(1))
}

/// The song a track path names (from 1), checked against the header.
fn song_of(path: &Path, h: &Header) -> Result<u32, String> {
    let (_, n) = split_sub(path);
    let n = n.unwrap_or(if (1..=h.songs).contains(&h.first) { h.first } else { 1 });
    if n == 0 || n > h.songs { return Err(format!("GBS song {n} of {}", h.songs)); }
    Ok(n)
}

pub fn probe(path: &Path) -> Option<Info> {
    let (file, _) = split_sub(path);
    let h = read_header(&file).ok()?;
    let n = song_of(path, &h).ok()?;
    let game = if h.title.is_empty() || h.title == "<?>" { file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default() } else { h.title.clone() };
    let mut i = Info { title: format!("{game} – Track {n}"), album: game, track: n, secs: SONG_SECS as f64, ..Info::default() };
    if h.author != "<?>" { i.artist = h.author.clone(); }
    tags::set(&mut i, "date", &h.copyright);
    Some(i)
}

struct Gbs {
    m: Machine,
    /// The next frame handed out.
    frame: u64,
    total: u64,
}

/// A song's machine, right after init was called, its synth at sample 0.
fn start(bytes: &[u8], h: &Header, song: u32) -> Machine {
    let data = &bytes[0x70..];
    let data = &data[..data.len().min(MAX_ROM - h.load as usize)];
    let mut m = Machine::new(data, h.load, h.init, h.play, h.sp, h.tma, h.tac, (song - 1) as u8);
    // samples before 0 only carry the first steps' leading taps
    let base = m.synth.base();
    let t = m.synth.clock_for(0);
    m.run(t);
    m.synth.take((-base) as usize, None);
    m
}

impl Gbs {
    /// Moves on to frame `to`, without handing anything out. Far ahead, the CPU and APU run without synthesis up to a
    /// little before `to`, then synthesis restarts from the output level there.
    fn skip(&mut self, to: u64) {
        let s = to as i64 - PREROLL;
        if s > self.m.synth.base() + 2 * PREROLL {
            self.m.synth.on = false;
            let t = self.m.synth.clock_for(s);
            self.m.run(t);
            let level = self.m.apu.level();
            // a restart early enough that every later step's first tap is still ahead
            let at = ((self.m.time as u128 * self.m.synth.ratio as u128) >> 32) as i64 - 2 * synth::TAPS as i64;
            self.m.synth.restart(at, level);
        }
        while (self.m.synth.base() as u64) < to {
            let n = (to - self.m.synth.base() as u64).min(CHUNK as u64) as usize;
            let b = self.m.synth.base();
            let t = self.m.synth.clock_for(b + n as i64);
            self.m.run(t);
            self.m.synth.take(n, None);
        }
        self.frame = to;
    }
}

impl Stream for Gbs {
    fn rate(&self) -> u32 { RATE }
    fn channels(&self) -> u16 { 2 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        if self.frame >= self.total { return false; }
        let n = (self.total - self.frame).min(CHUNK as u64) as usize;
        let t = self.m.synth.clock_for(self.frame as i64 + n as i64);
        self.m.run(t);
        let at = out.len();
        self.m.synth.take(n, Some(out));
        // the fade: down 48 dB over its 8 seconds
        let fade_at = (SONG_SECS - FADE_SECS) * RATE as u64;
        if self.frame + n as u64 > fade_at {
            for (i, f) in out[at..].chunks_exact_mut(2).enumerate() {
                let k = self.frame + i as u64;
                if k < fade_at { continue; }
                let g = (-((k - fade_at) as f64) / RATE as f64 * std::f64::consts::LN_2).exp() as f32;
                f[0] *= g;
                f[1] *= g;
            }
        }
        self.frame += n as u64;
        true
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let (file, _) = split_sub(path);
    let len = std::fs::metadata(&file).map_err(|e| e.to_string())?.len();
    if len > 64 << 20 { return Err("GBS file too large".into()); }
    let bytes = std::fs::read(&file).map_err(|e| e.to_string())?;
    let h = header(&bytes)?;
    let song = song_of(path, &h)?;
    let total = SONG_SECS * RATE as u64;
    let to = ((at.max(0.0) * RATE as f64).round() as u64).min(total);
    let mut g = Gbs { m: start(&bytes, &h, song), frame: 0, total };
    g.skip(to);
    Ok((Box::new(g), to))
}
