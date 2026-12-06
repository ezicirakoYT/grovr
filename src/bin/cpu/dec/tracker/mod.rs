//! Tracker modules: ProTracker MOD (and its multi-channel / Startrekker / 15-sample Soundtracker variants),
//! Scream Tracker 3 S3M, FastTracker 2 XM, Impulse Tracker IT and OpenMPT MPTM (read as IT: its extensions are
//! ignored). Pure Rust, written from the formats' documentation, following libopenmpt's playback semantics
//! (and quirks, checked against it) so the output is comparable to it.
//!
//! Render settings, chosen to match libopenmpt's defaults: 44.1 kHz stereo f32; 8-tap Kaiser-windowed sinc
//! interpolation with low-pass variants for voices played faster than 1.1875× / 1.5× (libopenmpt's default
//! "sinc + low-pass"); volume ramps of 16 frames up / 42 down, stretched over the whole tick for ordinary
//! volume changes; 100 % stereo separation with the formats' own panning (MOD channels 25 % / 75 %, S3M
//! 0x33 / 0xCC, IT / XM from the file); linear panning; the format's sample pre-amp as libopenmpt's
//! "compatible" mix levels (play.rs `master_gain`). Not emulated: libopenmpt's Amiga (Paula) resampler, which
//! it uses instead of sinc for 4-channel ProTracker files without panning commands, and the random volume /
//! panning swing of IT instruments (random in libopenmpt too).
//! The song plays once: it ends at the end of the order list or where it would loop (a row reached again in
//! the same pattern-loop state), then every voice ramps down over 100 ms, as libopenmpt does. Peaks above
//! 0.9 are soft-limited (libopenmpt's float output isn't limited).
//!
//! Layout: song.rs (the module in memory), load_mod.rs (MOD, S3M), load_xm.rs, load_it.rs (IT, MPTM, sample
//! decompression), play.rs (sequencer, song end), fx.rs (effects), note.rs (notes, instruments, NNA),
//! voice.rs (envelopes, vibrato, per-tick voice state), mix.rs (interpolation, loops, ramps, filter),
//! tables.rs (periods, LFO tables), tests.rs.
use super::{Info, Stream};
use std::path::Path;
use std::sync::Arc;

mod fx;
mod load_it;
mod load_mod;
mod load_xm;
mod mix;
mod note;
mod play;
mod song;
mod tables;
mod voice;

use play::{Player, RATE};

pub const EXTS: &[&str] = &["mod", "s3m", "xm", "it", "mptm"];

/// Frames handed out per `read`.
const CHUNK: usize = 8192;
/// Files bigger than this aren't modules we'd play.
const MAX_FILE: u64 = 256 << 20;
/// The fade-out after the song's end (100 ms).
const FADE_TAIL: usize = RATE as usize / 10;

/// Parses a module from its bytes (by content: IT / MPTM, XM, S3M, then MOD).
fn load(d: &[u8]) -> Option<Player> {
    let (song, midi) = if let Some(x) = load_it::load_it(d) { x }
        else if let Some(s) = load_xm::load_xm(d) { (s, play::Midi::default_it()) }
        else if let Some(s) = load_mod::load_s3m(d) { (s, play::Midi::default_it()) }
        else if let Some(s) = load_mod::load_mod(d) { (s, play::Midi::default_it()) }
        else { return None };
    if song.chans == 0 || song.orders.is_empty() { return None; }
    Some(Player::new(Arc::new(song), midi))
}

fn read_file(path: &Path) -> Result<Vec<u8>, String> {
    let m = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if m.len() > MAX_FILE { return Err("file too large for a module".into()); }
    std::fs::read(path).map_err(|e| e.to_string())
}

struct Trk {
    p: Player,
    /// frames left in the current tick
    left: usize,
    done: bool,
    /// the song has ended: the 100 ms fade-out tail (as libopenmpt) is playing
    tail: bool,
    mixbuf: Vec<f32>,
}

impl Trk {
    fn new(p: Player) -> Trk { Trk { p, left: 0, done: false, tail: false, mixbuf: Vec::new() } }

    /// Renders up to `n` frames (appended to `out`, or with `out` None only advanced); the frames made.
    fn render(&mut self, n: usize, mut out: Option<&mut Vec<f32>>) -> usize {
        let mut made = 0;
        while made < n && !self.done {
            if self.left == 0 {
                if self.tail { self.done = true; break; }
                if !self.p.tick() {
                    // libopenmpt ramps every voice down over 100 ms after the song's end
                    self.tail = true;
                    self.left = FADE_TAIL;
                    self.p.fade_out(FADE_TAIL);
                } else {
                    self.left = self.p.tick_len;
                    self.p.start_ramps(self.left);
                }
            }
            let k = self.left.min(n - made);
            match out.as_deref_mut() {
                Some(o) => {
                    self.mixbuf.clear();
                    self.mixbuf.resize(k * 2, 0.0);
                    let mut buf = std::mem::take(&mut self.mixbuf);
                    self.p.mix(k, Some(&mut buf));
                    o.extend(buf.iter().map(|&x| soft_limit(x)));
                    self.mixbuf = buf;
                }
                None => self.p.mix(k, None),
            }
            self.left -= k;
            made += k;
        }
        made
    }
}

/// Transparent below 0.9, then bends smoothly towards ±1.
#[inline]
fn soft_limit(x: f32) -> f32 {
    let a = x.abs();
    if a <= 0.9 { return x; }
    let y = 0.9 + 0.1 * ((a - 0.9) / 0.1).tanh();
    if x < 0.0 { -y } else { y }
}

impl Stream for Trk {
    fn rate(&self) -> u32 { RATE }
    fn channels(&self) -> u16 { 2 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        if self.done { return false; }
        let before = out.len();
        self.render(CHUNK, Some(out));
        out.len() > before
    }
}

/// The song's length in frames (the sequencer run without mixing).
fn length(p: &Player) -> u64 {
    let mut q = p.clone();
    q.fast = true;
    let mut n = 0u64;
    while q.tick() { n += q.tick_len as u64; }
    n + FADE_TAIL as u64
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let d = read_file(path)?;
    let p = load(&d).ok_or("not a module this player reads")?;
    let want = if at.is_finite() && at > 0.0 { (at * RATE as f64).round() as u64 } else { 0 };
    let mut t = Trk::new(p);
    if want > 0 {
        let len = length(&t.p);
        let want = want.min(len);
        // run ahead without mixing, then mix (and drop) the last stretch so filters and ramps settle
        let settle = 8192u64;
        let mut pos = 0u64;
        while pos + settle < want {
            let k = (want - settle - pos).min(1 << 20) as usize;
            let m = t.render(k, None) as u64;
            if m == 0 { break; }
            pos += m;
        }
        let mut sink = Vec::new();
        while pos < want {
            sink.clear();
            let k = (want - pos).min(CHUNK as u64) as usize;
            let m = t.render(k, Some(&mut sink)) as u64;
            if m == 0 { break; }
            pos += m;
        }
        return Ok((Box::new(t), want));
    }
    Ok((Box::new(t), 0))
}

pub fn probe(path: &Path) -> Option<Info> {
    let d = read_file(path).ok()?;
    let p = load(&d)?;
    let frames = length(&p);
    Some(Info { title: p.song.title.clone(), secs: frames as f64 / RATE as f64, ..Default::default() })
}

#[cfg(test)]
mod tests;
