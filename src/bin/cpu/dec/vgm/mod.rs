//! VGM / VGZ: sound-chip register logs (versions 1.00 – 1.71; .vgz is the same gzipped, and a gzipped .vgm plays
//! too). The header gives each chip's clock, the loop point and the volume; the command stream is chip writes and
//! waits at 44100 Hz, plus data blocks (sample ROMs and RAMs, PCM banks, compressed banks), PCM RAM writes and the
//! DAC stream control commands (0x90-0x95) that feed a bank to a chip register at a set rate. GD3 tags give title,
//! game (album), author (artist) and date (year).
//!
//! Chips emulated (each its own module, each run at its own native rate and band-limited to 44100 Hz by
//! resample.rs): SN76489 (+ Game Gear stereo), YM2612 / YM3438, YM2151, YM2413, AY-3-8910 / YM2149, YM2203,
//! YM2608 (FM, SSG, ADPCM-B; no rhythm ROM), YM2610 / YM2610B (FM, SSG, ADPCM-A, ADPCM-B), YM3812, YM3526, Y8950
//! (FM only), YMF262, Sega PCM, RF5C68 / RF5C164, OKIM6258, OKIM6295, HuC6280, NES APU (no FDS), Game Boy DMG.
//! Two of a chip (bit 30 of its clock) are supported. Other chips' writes are skipped.
//!
//! Length: a looped file plays the intro and the loop twice (the header's loop modifier / base adjust the count),
//! then fades out over 10 s; a file without a loop plays to its end. A seek runs the stream from the start (chips
//! emulated, nothing resampled), so it lands exactly where continuous playback would be.
use super::{Info, Stream};
use std::path::Path;

mod fm;
mod gb;
mod huc;
pub(super) mod inflate;
mod nes;
mod opl;
mod opm;
mod opn;
mod pcm;
mod psg;
mod resample;
#[cfg(test)]
mod tests;

use resample::Rs;

pub const EXTS: &[&str] = &["vgm", "vgz"];

const RATE: u64 = 44100;
const FADE: u64 = 10 * RATE;
const CHUNK: usize = 4096;
/// The most a file (or its decompressed content) may hold.
const MAX_FILE: usize = 256 << 20;
/// The largest sample ROM / RAM a chip gets.
const MAX_ROM: usize = 64 << 20;

/// One sound chip: register writes, memory writes (Sega PCM, RF5C), ROM / RAM data blocks, and its output at its
/// native rate as stereo frames, about ±1.0 at the chip's full scale.
pub(crate) trait Chip: Send {
    fn write(&mut self, port: u8, reg: u8, v: u8);
    fn render(&mut self, out: &mut [[f32; 2]]);
    fn mem(&mut self, _addr: u32, _v: u8) {}
    fn rom(&mut self, _kind: u8, _total: u32, _start: u32, _data: &[u8]) {}
    /// Runs n samples whose output isn't needed (a seek), leaving the chip exactly as `render` would.
    fn skip(&mut self, n: usize) { skip_by_render(self, n) }
}

/// `skip` by rendering into a scratch buffer (for chips with no cheaper way).
pub(crate) fn skip_by_render<C: Chip + ?Sized>(c: &mut C, mut n: usize) {
    let mut buf = [[0f32; 2]; 512];
    while n > 0 { let k = n.min(512); c.render(&mut buf[..k]); n -= k; }
}

/// Copies a ROM data block into a chip's ROM image (grown to the ROM size the block states).
pub(crate) fn load_rom(rom: &mut Vec<u8>, total: u32, start: u32, data: &[u8]) {
    let total = (total as usize).min(MAX_ROM);
    if rom.len() < total { rom.resize(total, 0); }
    let start = start as usize;
    if start >= MAX_ROM { return; }
    let end = (start + data.len()).min(MAX_ROM);
    if rom.len() < end { rom.resize(end, 0); }
    rom[start..end].copy_from_slice(&data[..end - start]);
}

fn u16_at(d: &[u8], o: usize) -> u32 { d.get(o..o + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]) as u32) }
fn u24_at(d: &[u8], o: usize) -> u32 { d.get(o..o + 3).map_or(0, |b| b[0] as u32 | (b[1] as u32) << 8 | (b[2] as u32) << 16) }
fn u32_at(d: &[u8], o: usize) -> u32 { d.get(o..o + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])) }

/// The file's bytes, un-gzipped when they're gzip.
fn load(path: &Path) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > MAX_FILE as u64 { return Err("VGM: file too large".into()); }
    let raw = std::fs::read(path).map_err(|e| e.to_string())?;
    let d = inflate::gunzip(&raw, MAX_FILE).unwrap_or(raw);
    if d.len() < 0x40 || &d[0..4] != b"Vgm " { return Err("not a VGM file".into()); }
    Ok(d)
}

/// The header: fields past the data start are command data, not header, and read as 0.
struct Hdr {
    ver: u32,
    data: usize,
    end: usize,
    total: u64,
    loop_pos: Option<usize>,
    loop_len: u64,
    gd3: usize,
    vol: f32,
    loops: u64,
}

impl Hdr {
    fn parse(d: &[u8]) -> Hdr {
        let ver = u32_at(d, 8);
        let data = if ver >= 0x150 && u32_at(d, 0x34) != 0 { 0x34 + u32_at(d, 0x34) as usize } else { 0x40 };
        let data = data.clamp(0x40, d.len());
        let eof = u32_at(d, 4) as usize + 4;
        let end = if eof > data && eof <= d.len() { eof } else { d.len() };
        let h = |o: usize| -> u32 { if o + 4 <= data { u32_at(d, o) } else { 0 } };
        let b = |o: usize| -> u8 { if o < data { d[o] } else { 0 } };
        let lo = h(0x1c) as usize;
        let loop_pos = if lo != 0 && lo + 0x1c >= data && lo + 0x1c < end { Some(lo + 0x1c) } else { None };
        let total = h(0x18) as u64;
        let loop_len = h(0x20) as u64;
        let gd3 = h(0x14) as usize;
        let vm = if ver >= 0x150 { let v = b(0x7c) as i32; let v = if v > 0xc0 { v - 256 } else { v }; if v == -63 { -64 } else { v } } else { 0 };
        let lmod = if ver >= 0x151 && b(0x7f) != 0 { b(0x7f) as i64 } else { 0x10 };
        let lbase = if ver >= 0x151 { b(0x7e) as i8 as i64 } else { 0 };
        let loops = ((2 * lmod + 8) / 16 - lbase).max(1) as u64;
        Hdr { ver, data, end, total, loop_pos, loop_len, gd3: if gd3 != 0 { gd3 + 0x14 } else { 0 }, vol: (vm as f32 / 32.0).exp2(), loops }
    }
    /// (frames to play, where the fade starts).
    fn length(&self, d: &[u8]) -> (u64, u64) {
        // a header claiming more than the commands hold (damage) is held to what they hold, plus 10 s
        let scanned = scan_waits(d, self);
        let total = if self.total == 0 { scanned } else { self.total.min(scanned + FADE) }.min(4 * 3600 * RATE);
        if self.loop_pos.is_some() && self.loop_len > 0 && self.loop_len <= total {
            let play = total - self.loop_len + self.loops * self.loop_len;
            (play + FADE, play)
        } else { (total, total) }
    }
}

/// The length of a command at p and the wait it makes (None: the end, or a command that stops the stream).
fn cmd_info(d: &[u8], p: usize, ver: u32) -> Option<(usize, u64)> {
    let c = *d.get(p)?;
    Some(match c {
        0x66 => return None,
        0x61 => (3, u16_at(d, p + 1) as u64),
        0x62 => (1, 735),
        0x63 => (1, 882),
        0x70..=0x7f => (1, (c & 15) as u64 + 1),
        0x80..=0x8f => (1, (c & 15) as u64),
        0x67 => (7 + (u32_at(d, p + 3) & 0x7fff_ffff) as usize, 0),
        0x68 => (12, 0),
        0x90 => (5, 0),
        0x91 => (5, 0),
        0x92 => (6, 0),
        0x93 => (11, 0),
        0x94 => (2, 0),
        0x95 => (5, 0),
        0x00 => (1, 0),
        0x30..=0x3f | 0x4f | 0x50 => (2, 0),
        0x40..=0x4e => (if ver >= 0x160 { 3 } else { 2 }, 0),
        0x51..=0x5f | 0xa0..=0xbf => (3, 0),
        0xc0..=0xdf => (4, 0),
        0xe0..=0xff => (5, 0),
        _ => return None,
    })
}

/// The sum of the waits up to the end (for a header without a sample count).
fn scan_waits(d: &[u8], h: &Hdr) -> u64 {
    let (mut p, mut t) = (h.data, 0u64);
    while p < h.end {
        let Some((len, w)) = cmd_info(&d[..h.end], p, h.ver) else { break };
        t += w;
        p += len;
    }
    t
}

/// GD3 strings: track, game, system, author (English then Japanese each), date, ripper, notes.
fn gd3(d: &[u8], at: usize) -> Vec<String> {
    let mut v = Vec::new();
    if at == 0 || d.get(at..at + 4) != Some(b"Gd3 ") { return v; }
    let len = u32_at(d, at + 8) as usize;
    let s = &d[(at + 12).min(d.len())..(at + 12).saturating_add(len).min(d.len())];
    let mut cur = Vec::new();
    for c in s.chunks_exact(2) {
        let u = u16::from_le_bytes([c[0], c[1]]);
        if u == 0 { v.push(String::from_utf16_lossy(&cur)); cur.clear(); if v.len() == 11 { break; } } else { cur.push(u); }
    }
    v
}

pub fn probe(path: &Path) -> Option<Info> {
    let d = load(path).ok()?;
    let h = Hdr::parse(&d);
    let mut i = Info::default();
    let g = gd3(&d, h.gd3);
    let pick = |a: usize| -> String {
        let en = g.get(a).map(|s| s.trim()).unwrap_or("");
        if !en.is_empty() { en.to_string() } else { g.get(a + 1).map(|s| s.trim().to_string()).unwrap_or_default() }
    };
    i.title = pick(0);
    i.album = pick(2);
    i.artist = pick(6);
    if let Some(date) = g.get(8) {
        let c: Vec<char> = date.chars().collect();
        for w in 0..c.len().saturating_sub(3) {
            let y: String = c[w..w + 4].iter().collect();
            let before = w == 0 || !c[w - 1].is_ascii_digit();
            let after = c.get(w + 4).is_none_or(|x| !x.is_ascii_digit());
            if before && after && y.chars().all(|x| x.is_ascii_digit()) { i.year = y; break; }
        }
    }
    let (frames, _) = h.length(&d);
    i.secs = frames as f64 / RATE as f64;
    Some(i)
}

/// A chip and its resampler. Rendering starts at the chip's first write (it is silent until then).
struct Slot {
    chip: Box<dyn Chip>,
    rs: Rs,
    gain: f32,
    active: bool,
    pos: u64,
}

#[derive(Default, Clone)]
struct Bank {
    data: Vec<u8>,
    blocks: Vec<(u32, u32)>,
}

#[derive(Default, Clone, Copy)]
struct Dac {
    ty: u8,
    num: u8,
    port: u8,
    cmd: u8,
    bank: u8,
    step_size: u8,
    step_base: u8,
    freq: u32,
    running: bool,
    looping: bool,
    reverse: bool,
    start: u32,
    cmds: u32,
    remain: u32,
    /// the sample at which the stream's step count is 1
    t0: u64,
    pos: u64,
    real: i64,
    sent: bool,
    set: bool,
    /// the bank's length when the stream started
    len: u32,
}

impl Dac {
    fn data_step(&self) -> u64 { (self.step_size as u64).max(1) }
    /// The first sample after t at which this stream writes or changes state (None: never).
    fn next_due(&self, t: u64) -> Option<u64> {
        if !self.running { return None; }
        let valid = (self.start as i64 + self.real) >= 0 && ((self.start as i64 + self.real) as u64) < self.len as u64;
        if (!self.sent && valid) || self.remain == 0 { return Some(t + 1); }
        let rate = self.data_step() * self.freq as u64;
        if rate == 0 { return None; }
        let s = ((self.pos + 1) * RATE - RATE / 2).div_ceil(rate);
        Some((self.t0 + s).saturating_sub(1).max(t + 1))
    }
}

/// The chip type at each 0x51-0x5F command (and 0xA1-0xAF for the second chip): (type, port).
const FM_CMD: [(u8, u8); 15] = [(0x01, 0), (0x02, 0), (0x02, 1), (0x03, 0), (0x06, 0), (0x07, 0), (0x07, 1), (0x08, 0), (0x08, 1), (0x09, 0), (0x0a, 0), (0x0b, 0), (0x0f, 0), (0x0c, 0), (0x0c, 1)];
/// The chip type at each 0xB0-0xBF command.
const B_CMD: [u8; 16] = [0x05, 0x10, 0x11, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x1b, 0x1d, 0x1e, 0x21, 0x23, 0x24, 0x28];

struct Vgm {
    d: Vec<u8>,
    ver: u32,
    end: usize,
    loop_pos: Option<usize>,
    pos: usize,
    /// data blocks before this offset were loaded on an earlier pass
    loaded_to: usize,
    last_loop_t: Option<u64>,
    t: u64,
    wait: u64,
    ended: bool,
    slots: Vec<Slot>,
    /// slot by [type][chip number][part] (part 1: the SSG of an OPN chip)
    map: Vec<[[Option<u8>; 2]; 2]>,
    banks: Vec<Bank>,
    tables: Vec<(u8, u8, u8, Vec<u16>)>,
    pcm_pos: usize,
    dacs: Vec<Dac>,
    dac_t: Option<u64>,
    fast: bool,
    k: u64,
    frames: u64,
    fade_at: u64,
    vol: f32,
    lat: u64,
    scratch: Vec<[f32; 2]>,
}

impl Vgm {
    fn new(d: Vec<u8>) -> Result<Vgm, String> {
        let h = Hdr::parse(&d);
        let (frames, fade_at) = h.length(&d);
        let mut v = Vgm {
            ver: h.ver, end: h.end, loop_pos: h.loop_pos, pos: h.data, loaded_to: 0, last_loop_t: None, t: 0, wait: 0, ended: false,
            slots: Vec::new(), map: vec![[[None; 2]; 2]; 0x40], banks: vec![Bank::default(); 0x40], tables: Vec::new(), pcm_pos: 0,
            dacs: Vec::new(), dac_t: None, fast: false, k: 0, frames, fade_at, vol: h.vol, lat: 0, scratch: vec![[0.0; 2]; CHUNK], d: Vec::new(),
        };
        v.chips(&d, &h);
        v.d = d;
        if v.slots.is_empty() { return Err("VGM: none of its sound chips is supported".into()); }
        v.lat = v.slots.iter().map(|s| s.rs.lat).max().unwrap_or(0);
        Ok(v)
    }

    fn add(&mut self, ty: u8, num: usize, part: usize, chip: Box<dyn Chip>, rate_num: u64, rate_den: u64, gain: f32) {
        // a clock outside any real chip's range (damage) would mean rendering millions of samples a second for nothing
        if rate_den == 0 || !(1000..=1_500_000).contains(&(rate_num / rate_den)) { return; }
        self.map[ty as usize][num][part] = Some(self.slots.len() as u8);
        self.slots.push(Slot { chip, rs: Rs::new(rate_num, rate_den), gain, active: false, pos: 0 });
    }

    /// Creates the chips the header gives clocks for.
    fn chips(&mut self, d: &[u8], h: &Hdr) {
        let hd = |o: usize| -> u32 { if o + 4 <= h.data { u32_at(d, o) } else { 0 } };
        let hb = |o: usize| -> u8 { if o < h.data { d[o] } else { 0 } };
        let old = h.ver < 0x110;
        for (ty, off) in [(0x00u8, 0x0c), (0x01, 0x10), (0x02, 0x2c), (0x03, 0x30), (0x04, 0x38), (0x05, 0x40), (0x06, 0x44), (0x07, 0x48), (0x08, 0x4c),
                          (0x09, 0x50), (0x0a, 0x54), (0x0b, 0x58), (0x0c, 0x5c), (0x10, 0x6c), (0x12, 0x74), (0x13, 0x80), (0x14, 0x84), (0x17, 0x90),
                          (0x18, 0x98), (0x1b, 0xa4)] {
            let raw = if old && (ty == 0x02 || ty == 0x03) { hd(0x10) } else { hd(off) };
            let clk = (raw & 0x3fff_ffff) as u64;
            if clk == 0 { continue; }
            let count = if raw & 0x4000_0000 != 0 { 2 } else { 1 };
            let hi = raw & 0x8000_0000 != 0;
            for n in 0..count {
                match ty {
                    0x00 => {
                        let (fb, w, fl) = if old { (9, 16, 0) } else { (u16_at(d, 0x28) as u16, hb(0x2a), if h.ver >= 0x151 { hb(0x2b) } else { 0 }) };
                        self.add(ty, n, 0, Box::new(psg::Sn::new(fb, w, fl)), clk, 16, 0.5);
                    }
                    0x01 => self.add(ty, n, 0, Box::new(opl::Opll::new()), clk, 72, 1.0),
                    0x02 => self.add(ty, n, 0, Box::new(opn::Opn::new(opn::Kind::Ym2612 { ladder: !hi })), clk, 144, 1.0),
                    0x03 => self.add(ty, n, 0, Box::new(opm::Opm::new()), clk, 64, 1.0),
                    0x04 => self.add(ty, n, 0, Box::new(pcm::SegaPcm::new(hd(0x3c))), clk, 128, 1.5),
                    0x05 | 0x10 => self.add(ty, n, 0, Box::new(pcm::Rf5c::new()), clk, 384, 0.6875),
                    0x06 | 0x07 | 0x08 => {
                        let kind = match ty { 0x06 => opn::Kind::Ym2203, 0x07 => opn::Kind::Ym2608, _ => opn::Kind::Ym2610 { six: hi } };
                        let (fm_div, ssg_div) = if ty == 0x06 { (72, 32) } else { (144, 64) };
                        self.add(ty, n, 0, Box::new(opn::Opn::new(kind)), clk, fm_div, 1.0);
                        self.add(ty, n, 1, Box::new(psg::Ay::new(true, 0.15)), clk, ssg_div, 1.0);
                    }
                    0x09 => self.add(ty, n, 0, Box::new(opl::Opl::new(opl::Kind::Ym3812)), clk, 72, 1.0),
                    0x0a => self.add(ty, n, 0, Box::new(opl::Opl::new(opl::Kind::Ym3526)), clk, 72, 1.0),
                    0x0b => self.add(ty, n, 0, Box::new(opl::Opl::new(opl::Kind::Y8950)), clk, 72, 1.0),
                    0x0c => self.add(ty, n, 0, Box::new(opl::Opl::new(opl::Kind::Ymf262)), clk, 288, 1.0),
                    0x12 => {
                        let ym = hb(0x78) >= 0x10;
                        let div = if hb(0x79) & 0x10 != 0 { 16 } else { 8 };
                        self.add(ty, n, 0, Box::new(psg::Ay::new(ym, 0.25)), clk, div, 0.5);
                    }
                    0x13 => self.add(ty, n, 0, Box::new(gb::Gb::new()), clk, gb::W as u64, 0.75),
                    0x14 => self.add(ty, n, 0, Box::new(nes::Nes::new()), clk, nes::W as u64, 1.0),
                    0x17 => self.add(ty, n, 0, Box::new(pcm::Oki6258::new(hb(0x94))), clk, 512, 1.0),
                    0x18 => self.add(ty, n, 0, Box::new(pcm::Oki6295::new(hi)), clk, 132, 0.5),
                    0x1b => self.add(ty, n, 0, Box::new(huc::Huc::new()), clk, huc::W as u64, 1.0),
                    _ => {}
                }
            }
        }
    }

    fn slot(&self, ty: u8, num: u8, part: usize) -> Option<usize> {
        self.map.get(ty as usize).and_then(|m| m[(num & 1) as usize][part]).map(|i| i as usize)
    }

    /// The slot for a write, started (at the current time) if this is its first.
    fn live(&mut self, ty: u8, num: u8, part: usize) -> Option<&mut Slot> {
        let i = self.slot(ty, num, part)?;
        let t = self.t;
        let s = &mut self.slots[i];
        if !s.active { s.active = true; s.pos = s.rs.native(t); s.rs.start_at(s.pos); }
        Some(s)
    }

    fn write(&mut self, ty: u8, num: u8, port: u8, reg: u8, v: u8) {
        // the SSG of the OPN chips (registers 0-0x0F of the first port)
        let part = if matches!(ty, 0x06..=0x08) && port == 0 && reg < 0x10 { 1 } else { 0 };
        if let Some(s) = self.live(ty, num, part) { s.chip.write(port, reg, v); }
    }

    fn mem(&mut self, ty: u8, num: u8, addr: u32, v: u8) {
        if let Some(s) = self.live(ty, num, 0) { s.chip.mem(addr, v); }
    }

    fn rom(&mut self, ty: u8, num: u8, kind: u8, total: u32, start: u32, data: &[u8]) {
        if let Some(i) = self.slot(ty, num, 0) { self.slots[i].chip.rom(kind, total, start, data); }
    }

    /// Runs every started chip up to 44.1 kHz time t.
    fn render_to(&mut self, t: u64) {
        for s in self.slots.iter_mut().filter(|s| s.active) {
            let target = s.rs.native(t);
            if self.fast { s.chip.skip((target - s.pos) as usize); s.pos = target; continue; }
            while s.pos < target {
                let n = ((target - s.pos) as usize).min(CHUNK);
                s.chip.render(&mut self.scratch[..n]);
                s.rs.push(&self.scratch[..n]);
                s.pos += n as u64;
            }
        }
    }

    /// Runs the command stream and the chips up to time `target`.
    fn run_to(&mut self, target: u64) {
        while self.t < target {
            if self.wait == 0 && !self.ended { self.command(); continue; }
            let mut step = target - self.t;
            if !self.ended { step = step.min(self.wait); }
            if self.dacs.iter().any(|s| s.running) {
                // the streams' writes due at this sample, then run to the next sample one is due
                if self.dac_t != Some(self.t) { self.dac_tick(); self.dac_t = Some(self.t); }
                if let Some(due) = self.dacs.iter().filter_map(|s| s.next_due(self.t)).min() { step = step.min(due - self.t); }
            }
            self.render_to(self.t + step);
            self.t += step;
            if !self.ended { self.wait -= step; }
        }
    }

    fn end_of_data(&mut self) {
        match self.loop_pos {
            Some(lp) if self.last_loop_t != Some(self.t) => {
                self.loaded_to = self.loaded_to.max(self.pos);
                self.pos = lp;
                self.last_loop_t = Some(self.t);
            }
            _ => self.ended = true,
        }
    }

    /// Executes the command at the read position.
    fn command(&mut self) {
        let p = self.pos;
        if p >= self.end { return self.end_of_data(); }
        let Some((len, wait)) = cmd_info(&self.d[..self.end], p, self.ver) else { return self.end_of_data() };
        if p + len > self.end { return self.end_of_data(); }
        self.pos = p + len;
        self.wait = wait;
        let c = self.d[p];
        let (a, b) = (self.d.get(p + 1).copied().unwrap_or(0), self.d.get(p + 2).copied().unwrap_or(0));
        match c {
            0x4f => self.write(0x00, 0, 1, 0, a),
            0x3f => self.write(0x00, 1, 1, 0, a),
            0x50 => self.write(0x00, 0, 0, 0, a),
            0x30 => self.write(0x00, 1, 0, 0, a),
            0x51..=0x5f => { let (ty, port) = FM_CMD[(c - 0x51) as usize]; self.write(ty, 0, port, a, b); }
            0xa1..=0xaf => { let (ty, port) = FM_CMD[(c - 0xa1) as usize]; self.write(ty, 1, port, a, b); }
            0xa0 => self.write(0x12, a >> 7, 0, a & 0x7f, b),
            0xb0..=0xbf => self.write(B_CMD[(c - 0xb0) as usize], a >> 7, 0, a & 0x7f, b),
            0xc0..=0xc2 => {
                let addr = u16_at(&self.d, p + 1);
                let v = self.d[p + 3];
                let ty = [0x04, 0x05, 0x10][(c - 0xc0) as usize];
                self.mem(ty, (addr >> 15) as u8, addr & 0x7fff, v);
            }
            0x80..=0x8f => {
                let v = self.banks[0].data.get(self.pcm_pos).copied().unwrap_or(0x80);
                self.pcm_pos += 1;
                self.write(0x02, 0, 0, 0x2a, v);
            }
            0xe0 => self.pcm_pos = u32_at(&self.d, p + 1) as usize,
            0x67 => self.block(p),
            0x68 => self.pcm_ram(p),
            0x90..=0x95 => self.dac_cmd(p),
            _ => {}
        }
    }

    fn block(&mut self, p: usize) {
        if p < self.loaded_to { return; }
        let ty = self.d[p + 2];
        let raw = u32_at(&self.d, p + 3);
        let num = (raw >> 31) as u8;
        let size = (raw & 0x7fff_ffff) as usize;
        let body = self.d[p + 7..p + 7 + size].to_vec();
        match ty {
            0x00..=0x3f => self.bank_add(ty, &body),
            0x40..=0x7e => if let Some(v) = self.decompress(&body) { self.bank_add(ty - 0x40, &v) },
            0x7f => {
                if body.len() < 6 { return; }
                let (ct, st, bd) = (body[0], body[1], body[2]);
                let n = u16_at(&body, 4) as usize;
                let w = if bd > 8 { 2 } else { 1 };
                let vals = (0..n).map(|i| if w == 2 { u16_at(&body, 6 + 2 * i) as u16 } else { body.get(6 + i).copied().unwrap_or(0) as u16 }).collect();
                self.tables.retain(|t| (t.0, t.1) != (ct, st));
                self.tables.push((ct, st, bd, vals));
            }
            0x80..=0xbf => {
                if body.len() < 8 { return; }
                let (total, start) = (u32_at(&body, 0), u32_at(&body, 4));
                let ty_chip = match ty { 0x80 => 0x04, 0x81 => 0x07, 0x82 | 0x83 => 0x08, 0x88 => 0x0b, 0x8b => 0x18, _ => return };
                self.rom(ty_chip, num, ty, total, start, &body[8..]);
            }
            0xc0..=0xdf => {
                if body.len() < 2 { return; }
                let start = u16_at(&body, 0);
                let ty_chip = match ty { 0xc0 => 0x05, 0xc1 => 0x10, 0xc2 => 0x14, _ => return };
                self.rom(ty_chip, num, ty, 0, start, &body[2..]);
            }
            _ => {}
        }
    }

    fn bank_add(&mut self, ty: u8, data: &[u8]) {
        let b = &mut self.banks[ty as usize];
        if b.data.len() + data.len() > MAX_ROM { return; }
        b.blocks.push((b.data.len() as u32, data.len() as u32));
        b.data.extend_from_slice(data);
    }

    /// A compressed stream block (bit-packed or DPCM) → its values (little-endian when wider than 8 bits).
    fn decompress(&self, b: &[u8]) -> Option<Vec<u8>> {
        let ct = *b.first()?;
        let out_len = (u32_at(b, 1) as usize).min(MAX_ROM);
        let (bd, bc, st, add) = (*b.get(5)?, *b.get(6)?, *b.get(7)?, u16_at(b, 8) as u16);
        if bc == 0 || bc > 16 || bd == 0 || bd > 16 { return None; }
        let data = b.get(10..)?;
        let w = if bd > 8 { 2 } else { 1 };
        let table = self.tables.iter().find(|t| t.0 == ct && t.1 == st).map(|t| &t.3);
        let mut out = Vec::with_capacity(out_len);
        let mut bitpos = 0usize;
        let mut state = add;
        while out.len() + w <= out_len {
            if bitpos + bc as usize > data.len() * 8 { break; }
            let mut v = 0u16;
            for _ in 0..bc {
                let bit = (data[bitpos / 8] >> (7 - bitpos % 8)) & 1;
                v = (v << 1) | bit as u16;
                bitpos += 1;
            }
            let val = match (ct, st) {
                (0, 0) => v.wrapping_add(add),
                (0, 1) => (v << (bd - bc.min(bd))).wrapping_add(add),
                (0, 2) => table?.get(v as usize).copied().unwrap_or(0).wrapping_add(add),
                (1, _) => { state = state.wrapping_add(table?.get(v as usize).copied().unwrap_or(0)); state }
                _ => return None,
            };
            if w == 2 { out.extend_from_slice(&val.to_le_bytes()); } else { out.push(val as u8); }
        }
        Some(out)
    }

    fn pcm_ram(&mut self, p: usize) {
        let ty = self.d[p + 2];
        let (from, to, mut size) = (u24_at(&self.d, p + 3) as usize, u24_at(&self.d, p + 6), u24_at(&self.d, p + 9) as usize);
        if size == 0 { size = 0x100_0000; }
        let bank = &self.banks[(ty & 0x3f) as usize].data;
        let Some(src) = bank.get(from..(from + size).min(bank.len())) else { return };
        let src = src.to_vec();
        match ty {
            0x01 => self.rom(0x05, 0, 0xc0, 0, to, &src),
            0x02 => self.rom(0x10, 0, 0xc1, 0, to, &src),
            0x07 => self.rom(0x14, 0, 0xc2, 0, to, &src),
            _ => {}
        }
    }

    fn dac(&mut self, id: u8) -> &mut Dac {
        let id = id as usize;
        if self.dacs.len() <= id { self.dacs.resize(id + 1, Dac::default()); }
        &mut self.dacs[id]
    }

    fn dac_cmd(&mut self, p: usize) {
        let c = self.d[p];
        let id = self.d[p + 1];
        if id == 0xff && c != 0x94 { return; }
        match c {
            0x90 => { let (tt, pp, cc) = (self.d[p + 2], self.d[p + 3], self.d[p + 4]); let s = self.dac(id); s.ty = tt & 0x7f; s.num = tt >> 7; s.port = pp; s.cmd = cc; s.set = true; }
            0x91 => { let (b, ss, sb) = (self.d[p + 2], self.d[p + 3], self.d[p + 4]); let s = self.dac(id); s.bank = b & 0x3f; s.step_size = ss; s.step_base = sb; }
            0x92 => { let f = u32_at(&self.d, p + 2); self.dac(id).freq = f; }
            0x93 => {
                let (at, mode, len) = (u32_at(&self.d, p + 2), self.d[p + 6], u32_at(&self.d, p + 7));
                self.dac_start(id, at, mode, len);
            }
            0x94 => if id == 0xff { for s in &mut self.dacs { s.running = false; } } else { self.dac(id).running = false; },
            _ => {
                let (blk, fl) = (u16_at(&self.d, p + 2) as usize, self.d[p + 4]);
                let bank = self.dac(id).bank as usize;
                let Some(&(st, ln)) = self.banks[bank].blocks.get(blk) else { return };
                let mode = 0x0f | if fl & 1 != 0 { 0x80 } else { 0 } | if fl & 0x10 != 0 { 0x10 } else { 0 };
                self.dac_start(id, st, mode, ln);
            }
        }
    }

    fn dac_start(&mut self, id: u8, at: u32, mode: u8, len: u32) {
        let t = self.t;
        let banklen = { let b = self.dac(id).bank as usize; self.banks[b].data.len() as u32 };
        let s = self.dac(id);
        let step = (s.step_size as u32).max(1);
        let base = s.step_base as u32;
        if at != 0xffff_ffff { s.start = (at + base).min(banklen); }
        match mode & 0x0f {
            0 => {}
            1 => s.cmds = len,
            2 => s.cmds = (len as u64 * s.freq as u64 / 1000) as u32,
            3 => s.cmds = banklen.saturating_sub(s.start.saturating_sub(base)) / step,
            0x0f => s.cmds = len / step,
            _ => s.cmds = 0,
        }
        s.reverse = mode & 0x10 != 0;
        s.remain = s.cmds;
        s.t0 = t;
        s.len = banklen;
        s.pos = 0;
        s.real = if s.reverse { (s.cmds as i64 - 1) * step as i64 } else { 0 };
        s.looping = mode & 0x80 != 0;
        s.running = s.set;
        s.sent = false;
    }

    /// The writes every running DAC stream makes at sample t (as VGMPlay's stream control does them, one sample
    /// at a time: step count × frequency / 44100 commands are due by the step's end).
    fn dac_tick(&mut self) {
        let t = self.t;
        for i in 0..self.dacs.len() {
            if !self.dacs[i].running { continue; }
            let mut s = self.dacs[i];
            let ds = s.data_step();
            let step = t + 1 - s.t0;
            let newpos = (step * ds * s.freq as u64 + RATE / 2) / RATE;
            self.dac_send(&mut s);
            while s.remain > 0 && s.pos < newpos {
                self.dac_send(&mut s);
                s.pos += ds;
                s.real += if s.reverse { -(ds as i64) } else { ds as i64 };
                s.sent = false;
                s.remain -= 1;
            }
            if s.remain == 0 && s.looping {
                s.remain = s.cmds;
                s.t0 = t + 1;
                s.pos = 0;
                s.real = if s.reverse { (s.cmds as i64 - 1) * ds as i64 } else { 0 };
            }
            if s.remain == 0 { s.running = false; }
            self.dacs[i] = s;
        }
    }

    fn dac_send(&mut self, s: &mut Dac) {
        if s.sent { return; }
        let at = s.start as i64 + s.real;
        let bank = &self.banks[s.bank as usize].data;
        if at < 0 || at as usize >= bank.len() { return; }
        let v = bank[at as usize];
        s.sent = true;
        let (ty, num, port, cmd) = (s.ty, s.num, s.port, s.cmd);
        self.write(ty, num, port, cmd, v);
    }

    /// Advances (emulating, not resampling) to output frame `to`.
    fn skip(&mut self, to: u64) {
        // most of the way with the chips running output-free, then the last stretch rendered for real (enough for
        // the resampler's reach back from frame `to`)
        let margin = 2 * self.lat + 64;
        if to > self.k + margin {
            self.fast = true;
            self.run_to(to - margin);
            self.fast = false;
            for s in self.slots.iter_mut().filter(|s| s.active) { s.rs.start_at(s.pos); }
            self.k = to - margin;
        }
        while self.k < to {
            let n = (to - self.k).min(1 << 16);
            self.run_to(self.k + n + self.lat);
            self.k += n;
            for s in &mut self.slots { s.rs.trim(self.k); }
        }
    }
}

impl Stream for Vgm {
    fn rate(&self) -> u32 { RATE as u32 }
    fn channels(&self) -> u16 { 2 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        if self.k >= self.frames { return false; }
        let n = ((self.frames - self.k) as usize).min(CHUNK);
        self.run_to(self.k + n as u64 + self.lat);
        let at = out.len();
        out.resize(at + 2 * n, 0.0);
        let buf = &mut out[at..];
        for s in self.slots.iter_mut().filter(|s| s.active) {
            s.rs.mix(self.k, n, s.gain * self.vol, buf);
            s.rs.trim(self.k + n as u64);
        }
        for i in 0..n {
            let k = self.k + i as u64;
            let g = if k >= self.fade_at && self.frames > self.fade_at {
                let x = (k - self.fade_at) as f32 / (self.frames - self.fade_at) as f32;
                (1.0 - x) * (1.0 - x)
            } else { 1.0 };
            for c in 0..2 { let v = &mut buf[2 * i + c]; *v = (*v * g).clamp(-1.0, 1.0); }
        }
        self.k += n as u64;
        true
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let mut v = Vgm::new(load(path)?)?;
    let f = ((at.max(0.0) * RATE as f64).round() as u64).min(v.frames);
    v.skip(f);
    Ok((Box::new(v), f))
}
