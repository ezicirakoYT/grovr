//! MIDI: Standard MIDI Files (.mid / .midi, formats 0, 1 and 2), RIFF RMID (.rmi) and karaoke files (.kar, an SMF
//! whose lyrics we ignore), played by Grovr's own General MIDI synthesizer (synth.rs) from a sound bank: a SoundFont
//! named `soundfont.sf2` next to Grovr.exe when there is one (sf2.rs), else Windows' gm.dls (dls.rs, the Roland GS
//! sound set). The output is 44.1 kHz stereo float. A song lasts until its last event plus a fixed release tail,
//! so its length is known from the file alone (the tempo map) without rendering.
//!
//! Seeking fast-forwards the sequencer (controllers, programs, pedals) to a little before the target, re-strikes the
//! notes held there, renders the few seconds up to the target and drops them, so what follows matches an unbroken
//! render (voices, envelopes and reverb tails included).
mod bank;
mod dls;
mod sf2;
mod smf;
mod synth;
#[cfg(test)]
mod tests;

use super::{Info, Stream};
use std::path::Path;
use synth::{Mode, Synth, BLOCK};

pub const EXTS: &[&str] = &["mid", "midi", "rmi", "kar"];

/// The output rate.
pub const RATE: u32 = 44100;
/// The release tail after the last event, and the fade over its end (only audible if something still sounds).
const TAIL: u64 = RATE as u64 * 5 / 2;
const FADE: u64 = RATE as u64 / 4;
/// A seek renders from at least this far before the target (release and reverb tails), further back to the
/// start of notes still held at the target, but never more than `MAX_PREROLL`.
const MIN_PREROLL: u64 = RATE as u64 * 3;
const MAX_PREROLL: u64 = RATE as u64 * 20;
/// Frames handed out per read.
const CHUNK: usize = 16384;
/// Bigger files aren't MIDI songs.
const MAX_FILE: u64 = 64 << 20;

fn song(path: &Path) -> Result<smf::Song, String> {
    let n = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if n > MAX_FILE { return Err("file too large for a MIDI file".into()); }
    let d = std::fs::read(path).map_err(|e| e.to_string())?;
    smf::parse(&d)
}

/// The song's length in frames: its last event plus the release tail (nothing to play: 0).
fn length(s: &smf::Song) -> u64 { if s.events.is_empty() { 0 } else { s.end + TAIL } }

/// Where a seek to `target` starts rendering: before the oldest note still held there (pedal included).
fn preroll(s: &smf::Song, target: u64) -> u64 {
    let mut on = [[u64::MAX; 128]; 16];
    let mut pedal = [false; 16];
    let mut by_pedal = [[false; 128]; 16];
    for e in s.events.iter().take_while(|e| e.frame < target) {
        let c = (e.st & 0x0F) as usize;
        match e.st & 0xF0 {
            0x90 if e.b > 0 => { on[c][e.a as usize] = e.frame; by_pedal[c][e.a as usize] = false; }
            0x80 | 0x90 => if pedal[c] { by_pedal[c][e.a as usize] = true } else { on[c][e.a as usize] = u64::MAX },
            0xB0 if e.a == 64 => {
                pedal[c] = e.b >= 64;
                if !pedal[c] { for k in 0..128 { if by_pedal[c][k] { on[c][k] = u64::MAX; by_pedal[c][k] = false; } } }
            }
            0xB0 if e.a >= 120 => { on[c] = [u64::MAX; 128]; }
            _ => {}
        }
    }
    let oldest = on.iter().flatten().copied().min().unwrap_or(u64::MAX);
    let start = oldest.min(target.saturating_sub(MIN_PREROLL)).max(target.saturating_sub(MAX_PREROLL));
    start / BLOCK as u64 * BLOCK as u64
}

struct Midi {
    song: smf::Song,
    synth: Synth,
    /// The next event to apply, the song's length, the next frame to hand out.
    next: usize,
    len: u64,
    pos: u64,
    /// Note-ons re-striking held notes after a seek, applied at the first rendered block.
    replay: Vec<smf::Ev>,
    block: Vec<f32>,
}

impl Stream for Midi {
    fn rate(&self) -> u32 { RATE }
    fn channels(&self) -> u16 { 2 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        if self.pos >= self.len { return false; }
        let mut n = 0usize;
        while n < CHUNK && self.pos < self.len {
            let b = self.synth.frame;
            let mut evs = std::mem::take(&mut self.replay);
            while let Some(e) = self.song.events.get(self.next) {
                if e.frame >= b + BLOCK as u64 { break; }
                evs.push(*e);
                self.next += 1;
            }
            self.block.clear();
            self.synth.block(&evs, &self.song.sysex, &mut self.block);
            // hand out the block's frames from `pos` (a seek may land inside the block) up to the length
            for (i, f) in self.block.chunks_exact(2).enumerate() {
                let fr = b + i as u64;
                if fr < self.pos || fr >= self.len { continue; }
                let left = self.len - fr;
                let g = if left < FADE { left as f32 / FADE as f32 } else { 1.0 };
                out.push(f[0] * g);
                out.push(f[1] * g);
                n += 1;
            }
            self.pos = self.pos.max((b + BLOCK as u64).min(self.len));
        }
        n > 0
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let song = song(path)?;
    let (m, at) = start(song, bank::get()?, at);
    Ok((Box::new(m), at))
}

/// A song's stream on a bank, positioned at `at` seconds, and the frame that is.
fn start(song: smf::Song, bank: std::sync::Arc<bank::Bank>, at: f64) -> (Midi, u64) {
    let len = length(&song);
    let target = if at.is_finite() && at > 0.0 { ((at * RATE as f64).round() as u64).min(len) } else { 0 };
    // load the samples this song plays (only those), before playback needs them
    let mut s = Synth::new(bank.clone());
    s.mode = Mode::Preload;
    for e in &song.events { s.event(e, &song.sysex, 0); }
    // fast-forward to where rendering starts, then render from there
    let mut synth = Synth::new(bank);
    let mut next = 0;
    let mut replay = Vec::new();
    if target > 0 {
        let start = preroll(&song, target);
        synth.mode = Mode::Track;
        while let Some(e) = song.events.get(next) {
            if e.frame >= start { break; }
            synth.event(e, &song.sysex, 0);
            next += 1;
        }
        replay = synth.take_held(start);
        synth.frame = start;
    }
    (Midi { song, synth, next, len, pos: target, replay, block: Vec::with_capacity(BLOCK * 2) }, target)
}

pub fn probe(path: &Path) -> Option<Info> {
    let s = song(path).ok()?;
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    Some(Info {
        title: if s.title.is_empty() { stem } else { s.title.clone() },
        artist: s.copyright.clone(),
        secs: length(&s) as f64 / RATE as f64,
        ..Default::default()
    })
}
