//! GSF (Game Boy Advance Sound Format): a GBA game's sound driver and music data ripped from the cartridge, in a PSF
//! container (psf.rs; .minigsf files hold a song's few bytes and name a .gsflib with the rest). Played by emulating
//! the console: the ARM7TDMI (arm.rs) running the game's code from its entry point, the memory map, timers, DMA and
//! interrupts (bus.rs), the sound hardware (audio.rs), and the BIOS calls done in Rust (bios.rs: there is no BIOS
//! image). Most rips run Nintendo's m4a ("Sappy") engine: its mixer fills a buffer each frame and DMA 1 / 2 stream it
//! into the Direct Sound FIFOs, clocked by a timer; some use the Game Boy channels as well.
//!
//! Output: 48 kHz stereo, the mixer's own output (32 768 Hz at the usual 9-bit SOUNDBIAS resolution) averaged over
//! each output sample (audio.rs). Length: the `length` tag, then a linear fade-out over `fade` (no `fade`: none);
//! untagged, 2:22 + 8 s of fade (2:30, as the GBS module plays a song). `volume` scales the output. Info.secs is length
//! + fade. Seeking runs the emulation from the start without handing anything out (a GBA second takes about 3 ms here
//! for a light driver, 20 ms for a busy software mixer), so it lands on exactly the frame a straight decode reaches.
use super::{tags, Info, Stream};
use std::path::Path;

mod arm;
mod audio;
mod bios;
mod bus;
mod psf;
use super::vgm::inflate;
use super::spc::sjis;
#[cfg(test)]
mod tests;

use arm::Cpu;
use audio::RATE;
use bus::Bus;

pub const EXTS: &[&str] = &["gsf", "minigsf"];

/// Untagged files: seconds played, then seconds of fade.
const DEFAULT_LENGTH: f64 = 142.0;
const DEFAULT_FADE: f64 = 8.0;
/// Frames handed out per `read`.
const CHUNK: usize = 4096;
/// Cycles emulated at a time while output is wanted (about 2 ms).
const SLICE: u64 = 32768;

pub struct Gba {
    pub cpu: Cpu,
    pub bus: Bus,
}

impl Gba {
    /// The console after the BIOS hands over: the image in the cartridge space (or EWRAM for a multiboot image), the
    /// CPU at its entry point.
    pub fn new(img: psf::Image) -> Gba {
        let psf::Image { entry, data } = img;
        let (rom, ewram) = if entry >> 24 == 2 { (Vec::new(), data) } else { (data, Vec::new()) };
        let mut bus = Bus::new(bios::image(), rom);
        let n = ewram.len().min(bus.ewram.len());
        bus.ewram[..n].copy_from_slice(&ewram[..n]);
        Gba { cpu: Cpu::new(entry), bus }
    }

    /// Runs until cycle `until` (or a little past it: an instruction or DMA isn't cut).
    pub fn run(&mut self, until: u64) {
        let (cpu, bus) = (&mut self.cpu, &mut self.bus);
        while bus.now < until {
            if bus.now >= bus.next_event { bus.events(); }
            if bus.halted {
                if bus.ie & bus.iflags != 0 {
                    bus.halted = false;
                } else {
                    bus.now = bus.now.max(bus.next_event.min(until));
                    continue;
                }
            }
            if bus.irq_pending() && cpu.cpsr & arm::I == 0 { cpu.irq(bus); }
            cpu.step(bus);
        }
    }
}

/// (length, fade) in seconds from the tags.
fn timing(t: &psf::Tags) -> (f64, f64) {
    let fade = t.get("fade").and_then(psf::parse_time);
    match t.get("length").and_then(psf::parse_time).filter(|&l| l > 0.0) {
        Some(l) => (l, fade.unwrap_or(0.0)),
        None => (DEFAULT_LENGTH, fade.unwrap_or(DEFAULT_FADE)),
    }
}

fn frames(secs: f64) -> u64 { (secs * RATE as f64).round() as u64 }

pub fn probe(path: &Path) -> Option<Info> {
    let t = psf::read_tags(path).ok()?;
    let mut i = Info::default();
    for (k, v) in t.iter() {
        match k.as_str() {
            "game" => if i.album.is_empty() { i.album = v.trim().to_string() },
            "copyright" | "comment" => {}
            _ => tags::set(&mut i, k, v),
        }
    }
    if let Some(c) = t.get("copyright") { tags::set(&mut i, "date", c); }
    if i.title.is_empty() { i.title = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(); }
    let (len, fade) = timing(&t);
    i.secs = frames(len + fade) as f64 / RATE as f64;
    Some(i)
}

struct Gsf {
    gba: Box<Gba>,
    /// The next frame handed out.
    frame: u64,
    total: u64,
    fade_at: u64,
    gain: f32,
}

impl Gsf {
    /// Emulates until `n` frames are waiting.
    fn fill(&mut self, n: usize) {
        while self.gba.bus.audio.out.len() < 2 * n {
            let t = self.gba.bus.now + SLICE;
            self.gba.run(t);
        }
    }

    /// Moves on to frame `to` without handing anything out.
    fn skip(&mut self, to: u64) {
        while self.frame < to {
            let n = ((to - self.frame) as usize).min(CHUNK);
            self.fill(n);
            self.gba.bus.audio.out.drain(..2 * n);
            self.frame += n as u64;
        }
    }
}

impl Stream for Gsf {
    fn rate(&self) -> u32 { RATE }
    fn channels(&self) -> u16 { 2 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        if self.frame >= self.total { return false; }
        let n = (self.total - self.frame).min(CHUNK as u64) as usize;
        self.fill(n);
        let fade_len = (self.total - self.fade_at) as f32;
        for (i, f) in self.gba.bus.audio.out[..2 * n].chunks_exact(2).enumerate() {
            let k = self.frame + i as u64;
            let g = if k < self.fade_at { self.gain } else { self.gain * (self.total - k) as f32 / fade_len };
            out.push((f[0] * g).clamp(-1.0, 1.0));
            out.push((f[1] * g).clamp(-1.0, 1.0));
        }
        self.gba.bus.audio.out.drain(..2 * n);
        self.frame += n as u64;
        true
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let (img, t) = psf::load(path)?;
    let (len, fade) = timing(&t);
    let total = frames(len + fade);
    let fade_at = frames(len).min(total);
    let gain = t.get("volume").and_then(|v| v.trim().parse::<f32>().ok()).filter(|g| g.is_finite() && *g >= 0.0).unwrap_or(1.0);
    let to = frames(at.max(0.0)).min(total);
    let mut g = Gsf { gba: Box::new(Gba::new(img)), frame: 0, total, fade_at, gain };
    g.skip(to);
    Ok((Box::new(g), to))
}
