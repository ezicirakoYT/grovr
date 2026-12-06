//! NES Sound Format: NSF (v1, and v2 with its appended NSFe-style metadata) and NSFe. A file holds a 6502 program
//! (init and play routines) and its data; the songs are played by emulating the NES CPU and its sound hardware: the
//! 2A03 APU and the expansion chips a file declares (VRC6, VRC7, FDS, MMC5, Namco 163, Sunsoft 5B). Each song is
//! its own track ("<file>?<n>"); NSFe playlists ('plst') reorder / select the songs as Game_Music_Emu does.
//!
//! Playback follows the NSF conventions (and Game_Music_Emu's player logic, so lengths and timing compare): memory
//! cleared, APU reset, banks set, A = song, X = PAL flag, init called; play called at the header's rate (NTSC's
//! standard 60.1 Hz exactly as a frame of 29780.5 clocks); a play that runs long skips calls; an init that doesn't
//! return is interrupted by play after four frames and resumed after it. Up to two seconds of leading silence are
//! skipped (in 1024-frame blocks). Length: NSFe 'time' (and 'fade') when given, else 2:30 then an 8 s fade.
//!
//! The chips' outputs are stepped in CPU-clock time and band-limited into 44.1 kHz mono (blip.rs). A seek
//! emulates from the song's start (roughly 100-400x real time, the FM chip being the slowest), so it lands exactly
//! where continuous playback would be. Not emulated: NSF2's IRQ support and DMC CPU stalls; the MMC5's PCM read
//! mode (only its written samples play).
use super::{Info, Stream};
use std::path::Path;

mod apu;
mod blip;
mod cpu;
mod exp;
mod fds;
mod vrc7;
#[cfg(test)]
mod tests;

use apu::Apu;
use blip::{Blip, RATE};
use cpu::{Bus, Cpu, Regs, SENTINEL};

pub const EXTS: &[&str] = &["nsf", "nsfe"];

/// The most frames one read hands out.
const CHUNK: usize = 16384;
/// Files larger than this aren't NSFs.
const MAX_FILE: u64 = 16 << 20;
/// Game_Music_Emu's defaults: a song without a known length plays 2:30, then fades for 8 s.
const DEFAULT_MS: u64 = 150_000;
const DEFAULT_FADE_MS: u64 = 8_000;
/// Leading silence skipped: whole blocks of this many frames, at most this many blocks (~2 s), as gme does.
const SILENCE_BLOCK: usize = 1024;
const SILENCE_BLOCKS: usize = 87;
const SILENCE_LEVEL: f32 = 8.0 / 32768.0;

const NTSC_CLOCK: f64 = 1789772.727272727;
const PAL_CLOCK: f64 = 1662607.125;

const VRC6: u8 = 1;
const VRC7: u8 = 2;
const FDS: u8 = 4;
const MMC5: u8 = 8;
const N163: u8 = 16;
const S5B: u8 = 32;

/// A parsed NSF / NSFe.
#[derive(Clone, Debug, Default)]
struct Nsf {
    load: u16,
    init: u16,
    play: u16,
    songs: u32,
    game: String,
    artist: String,
    copyright: String,
    ntsc_rate: u16,
    pal_rate: u16,
    banks: [u8; 8],
    bankswitched: bool,
    pal: bool,
    chips: u8,
    /// NSF2: init doesn't return / no play routine
    no_play: bool,
    data: Vec<u8>,
    times: Vec<i32>,
    fades: Vec<i32>,
    labels: Vec<String>,
    playlist: Vec<u8>,
}

/// A 32-byte header string / an NSFe string: UTF-8 when it is, else Latin-1; NSF's "<?>" (unknown) is empty.
fn text(b: &[u8]) -> String {
    let b = &b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())];
    let s = match std::str::from_utf8(b) { Ok(s) => s.to_string(), Err(_) => b.iter().map(|&c| c as char).collect() };
    let s = s.trim().to_string();
    if s == "<?>" || s == "?" { String::new() } else { s }
}

fn le16(b: &[u8], i: usize) -> u16 { u16::from_le_bytes([b[i], b[i + 1]]) }

/// NSFe-style chunks (an NSFe body, or the metadata an NSF2 appends) into `n`. Returns false when malformed.
fn chunks(b: &[u8], n: &mut Nsf, nsfe: bool) -> bool {
    let mut p = 0usize;
    let mut have_info = !nsfe;
    let mut have_data = !nsfe;
    while p + 8 <= b.len() {
        let len = u32::from_le_bytes(b[p..p + 4].try_into().unwrap()) as usize;
        let id = &b[p + 4..p + 8];
        p += 8;
        if len > b.len() - p { break; }
        let c = &b[p..p + len];
        p += len;
        let strs = || c.split(|&x| x == 0).map(text).collect::<Vec<_>>();
        match id {
            b"INFO" if nsfe && len >= 9 => {
                n.load = le16(c, 0);
                n.init = le16(c, 2);
                n.play = le16(c, 4);
                n.pal = c[6] & 3 == 1;
                n.chips = c[7];
                n.songs = if len >= 9 { c[8] as u32 } else { 1 };
                have_info = true;
            }
            b"DATA" if nsfe => { n.data = c.to_vec(); have_data = true; }
            b"BANK" if nsfe => {
                for (i, &v) in c.iter().take(8).enumerate() { n.banks[i] = v; }
                n.bankswitched = n.banks.iter().any(|&v| v != 0);
            }
            b"RATE" if nsfe => {
                if len >= 2 { n.ntsc_rate = le16(c, 0); }
                if len >= 4 { n.pal_rate = le16(c, 2); }
            }
            b"auth" => {
                let s = strs();
                let mut it = s.into_iter();
                if let Some(v) = it.next() { if !v.is_empty() { n.game = v; } }
                if let Some(v) = it.next() { if !v.is_empty() { n.artist = v; } }
                if let Some(v) = it.next() { if !v.is_empty() { n.copyright = v; } }
            }
            b"time" => n.times = c.chunks_exact(4).map(|x| i32::from_le_bytes(x.try_into().unwrap())).collect(),
            b"fade" => n.fades = c.chunks_exact(4).map(|x| i32::from_le_bytes(x.try_into().unwrap())).collect(),
            b"tlbl" => { let mut s = strs(); if c.last() == Some(&0) { s.pop(); } n.labels = s; }
            b"plst" => n.playlist = c.to_vec(),
            b"NEND" => break,
            _ => {}
        }
    }
    have_info && have_data
}

fn parse(b: &[u8]) -> Option<Nsf> {
    let mut n = Nsf::default();
    if b.len() >= 128 && &b[0..5] == b"NESM\x1A" {
        n.songs = b[6] as u32;
        n.load = le16(b, 8);
        n.init = le16(b, 10);
        n.play = le16(b, 12);
        n.game = text(&b[0x0E..0x2E]);
        n.artist = text(&b[0x2E..0x4E]);
        n.copyright = text(&b[0x4E..0x6E]);
        n.ntsc_rate = le16(b, 0x6E);
        n.banks.copy_from_slice(&b[0x70..0x78]);
        n.bankswitched = n.banks.iter().any(|&v| v != 0);
        n.pal_rate = le16(b, 0x78);
        n.pal = b[0x7A] & 3 == 1;
        n.chips = b[0x7B];
        let mut end = b.len();
        if b[5] >= 2 {
            let flags = b[0x7C];
            n.no_play = flags & 0x40 != 0;
            let plen = b[0x7D] as usize | (b[0x7E] as usize) << 8 | (b[0x7F] as usize) << 16;
            if plen != 0 && 128 + plen < b.len() {
                end = 128 + plen;
                if flags & 0x80 != 0 { chunks(&b[end..], &mut n, false); }
            }
        }
        n.data = b[128..end].to_vec();
    } else if b.len() >= 4 && &b[0..4] == b"NSFE" {
        if !chunks(&b[4..], &mut n, true) { return None; }
        n.ntsc_rate = if n.ntsc_rate == 0 { 16666 } else { n.ntsc_rate };
        n.pal_rate = if n.pal_rate == 0 { 20000 } else { n.pal_rate };
    } else {
        return None;
    }
    // NSF programs live at $8000 and up ($6000 for FDS ones, whose RAM starts there)
    let lowest = if n.chips & FDS != 0 { 0x6000 } else { 0x8000 };
    if n.load == 0 { n.load = 0x8000; }
    if n.init == 0 { n.init = 0x8000; }
    if n.play == 0 { n.play = 0x8000; }
    if n.load < lowest || n.init < lowest || n.data.is_empty() || n.songs == 0 { return None; }
    n.playlist.retain(|&s| (s as u32) < n.songs);
    Some(n)
}

fn load(path: &Path) -> Option<Nsf> {
    let (file, _) = super::split_sub(path);
    let len = std::fs::metadata(&file).ok()?.len();
    if len > MAX_FILE { return None; }
    parse(&std::fs::read(&file).ok()?)
}

impl Nsf {
    fn count(&self) -> u32 { if self.playlist.is_empty() { self.songs } else { self.playlist.len() as u32 } }
    /// Track n (from 1) → the file's song index (from 0).
    fn song(&self, n: u32) -> Option<u8> {
        if n == 0 || n > self.count() { return None; }
        Some(if self.playlist.is_empty() { (n - 1) as u8 } else { self.playlist[(n - 1) as usize] })
    }
    /// (play length, fade length) of a song, in output frames.
    fn length(&self, song: u8) -> (u64, u64) {
        let ms = match self.times.get(song as usize) { Some(&t) if t > 0 => t as u64, _ => DEFAULT_MS };
        let fade = match self.fades.get(song as usize) { Some(&f) if f >= 0 => f as u64, _ => DEFAULT_FADE_MS };
        let frames = |ms: u64| (ms * RATE + 500) / 1000;
        (frames(ms), frames(ms + fade) - frames(ms))
    }
}

pub fn songs(path: &Path) -> u32 { load(path).map_or(0, |n| n.count()) }

pub fn probe(path: &Path) -> Option<Info> {
    let n = load(path)?;
    let k = super::split_sub(path).1.unwrap_or(1);
    let song = n.song(k)?;
    let game = if n.game.is_empty() {
        super::split_sub(path).0.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    } else {
        n.game.clone()
    };
    let title = match n.labels.get(song as usize) {
        Some(t) if !t.is_empty() => t.clone(),
        _ => format!("{game} – Track {k}"),
    };
    let (play, fade) = n.length(song);
    let mut i = Info { title, artist: n.artist.clone(), album: game, track: k, secs: (play + fade) as f64 / RATE as f64, ..Default::default() };
    // a year in the copyright line ("1987 Konami")
    let c = n.copyright.as_bytes();
    if let Some(y) = (0..c.len().saturating_sub(3)).map(|j| &c[j..j + 4]).find(|w| w.iter().all(|d| d.is_ascii_digit()) && (w[0..2] == *b"19" || w[0..2] == *b"20")) {
        i.year = String::from_utf8_lossy(y).into_owned();
    }
    Some(i)
}

/// CPU memory and the bank switching.
struct Mem {
    ram: [u8; 0x800],
    sram: [u8; 0x2000],
    /// the program image in 4 KB banks
    rom: Vec<u8>,
    nbanks: usize,
    slot: [usize; 8],
    /// FDS: RAM at $6000-$FFFF, banks copied into it
    fds: Option<Vec<u8>>,
    exram: [u8; 0x400],
    mul: [u8; 2],
}

impl Mem {
    #[inline]
    fn peek(&self, a: u16) -> u8 {
        match a {
            0x0000..=0x1FFF => self.ram[(a & 0x7FF) as usize],
            0x6000..=0xFFFF if self.fds.is_some() => self.fds.as_ref().unwrap()[(a - 0x6000) as usize],
            0x6000..=0x7FFF => self.sram[(a - 0x6000) as usize],
            0x8000..=0xFFFF => self.rom[self.slot[((a >> 12) - 8) as usize] + (a & 0xFFF) as usize],
            _ => (a >> 8) as u8,
        }
    }
    fn bank(&mut self, reg: u16, v: u8) {
        let off = (v as usize % self.nbanks) * 0x1000;
        match &mut self.fds {
            Some(ram) => {
                // $5FF6/7 → $6000/$7000, $5FF8-F → $8000-$F000: the bank's bytes are copied into RAM
                let at = (reg - 0x5FF6) as usize * 0x1000;
                ram[at..at + 0x1000].copy_from_slice(&self.rom[off..off + 0x1000]);
            }
            None => if reg >= 0x5FF8 { self.slot[(reg - 0x5FF8) as usize] = off },
        }
    }
}

/// The NES as an NSF player sees it.
struct Machine {
    mem: Mem,
    apu: Apu,
    vrc6: Option<exp::Vrc6>,
    vrc7: Option<vrc7::Vrc7>,
    fds: Option<fds::Fds>,
    mmc5: Option<exp::Mmc5>,
    n163: Option<exp::N163>,
    s5b: Option<exp::S5b>,
    blip: Blip,
    /// FDS output (through its low-pass)
    fds_blip: Option<Blip>,
}

impl Bus for Machine {
    #[inline]
    fn read(&mut self, a: u16, t: u64) -> u8 {
        if a < 0x2000 || a >= 0x8000 && self.n163.is_none() { return self.mem.peek(a); }
        let Machine { mem, apu, blip, .. } = self;
        match a {
            0x4015 => apu.status(t, &|x| mem.peek(x), blip),
            0x4040..=0x4092 if self.fds.is_some() => {
                let b = self.fds_blip.as_mut().unwrap();
                self.fds.as_mut().unwrap().read(t, a, b).unwrap_or((a >> 8) as u8)
            }
            0x4800..=0x4FFF if self.n163.is_some() => self.n163.as_mut().unwrap().read_data(t, &mut self.blip),
            0x5015 if self.mmc5.is_some() => self.mmc5.as_ref().unwrap().status(),
            0x5205 if self.mmc5.is_some() => (self.mem.mul[0] as u16 * self.mem.mul[1] as u16) as u8,
            0x5206 if self.mmc5.is_some() => ((self.mem.mul[0] as u16 * self.mem.mul[1] as u16) >> 8) as u8,
            0x5C00..=0x5FF5 if self.mmc5.is_some() => self.mem.exram[(a - 0x5C00) as usize],
            _ => self.mem.peek(a),
        }
    }

    fn write(&mut self, a: u16, v: u8, t: u64) {
        match a {
            0x0000..=0x1FFF => { self.mem.ram[(a & 0x7FF) as usize] = v; return; }
            0x4000..=0x4013 | 0x4015 | 0x4017 => {
                let Machine { mem, apu, blip, .. } = self;
                apu.write(t, a, v, &|x| mem.peek(x), blip);
                return;
            }
            0x4040..=0x408A => {
                if let (Some(f), Some(b)) = (self.fds.as_mut(), self.fds_blip.as_mut()) { f.write(t, a, v, b); }
                return;
            }
            0x4800..=0x4FFF => { if let Some(n) = self.n163.as_mut() { n.write_data(t, v, &mut self.blip); } return; }
            0x5000..=0x5015 => { if let Some(m) = self.mmc5.as_mut() { m.write(t, a, v, &mut self.blip); } return; }
            0x5205 | 0x5206 => { self.mem.mul[(a - 0x5205) as usize] = v; return; }
            0x5C00..=0x5FF5 => { self.mem.exram[(a - 0x5C00) as usize] = v; return; }
            0x5FF6..=0x5FFF => { self.mem.bank(a, v); return; }
            0x6000..=0x7FFF => {
                match &mut self.mem.fds { Some(r) => r[(a - 0x6000) as usize] = v, None => self.mem.sram[(a - 0x6000) as usize] = v }
                return;
            }
            0x8000..=0xFFFF => {
                if let Some(r) = &mut self.mem.fds { r[(a - 0x6000) as usize] = v; }
            }
            _ => return,
        }
        // writes to the cartridge space: the expansion chips' ports
        if let Some(c) = self.vrc6.as_mut() {
            if matches!(a, 0x9000..=0x9003 | 0xA000..=0xA002 | 0xB000..=0xB002) { c.write(t, a, v, &mut self.blip); return; }
        }
        if let Some(c) = self.vrc7.as_mut() {
            if a == 0x9010 { c.write_addr(v); return; }
            if (0x9028..=0x9030).contains(&a) { c.write_data(t, v, &mut self.blip); return; }
        }
        if let Some(c) = self.n163.as_mut() {
            if a >= 0xF800 { c.write_addr(v); return; }
        }
        if let Some(c) = self.s5b.as_mut() {
            match a & 0xE000 {
                0xC000 => c.write_latch(v),
                0xE000 => c.write_data(t, v, &mut self.blip),
                _ => {}
            }
        }
    }
}

impl Machine {
    fn run_chips(&mut self, t: u64) {
        let Machine { mem, apu, blip, .. } = self;
        apu.run_until(t, &|x| mem.peek(x), blip);
        if let Some(c) = self.vrc6.as_mut() { c.run_until(t, &mut self.blip); }
        if let Some(c) = self.vrc7.as_mut() { c.run_until(t, &mut self.blip); }
        if let Some(c) = self.mmc5.as_mut() { c.run_until(t, &mut self.blip); }
        if let Some(c) = self.n163.as_mut() { c.run_until(t, &mut self.blip); }
        if let Some(c) = self.s5b.as_mut() { c.run_until(t, &mut self.blip); }
        if let (Some(c), Some(b)) = (self.fds.as_mut(), self.fds_blip.as_mut()) { c.run_until(t, b); }
    }
}

/// One song being played.
struct Emu {
    m: Machine,
    cpu: Cpu,
    play: u16,
    no_play: bool,
    /// play period and the next play call, in twelfths of a clock
    period12: u64,
    next_play12: u64,
    play_ready: u32,
    saved: Option<Regs>,
    /// clocks per internal step (output is made in fixed steps, so it never depends on how it is read)
    step: u64,
    /// the clock the output is made up to
    until: u64,
    /// samples made but not handed out yet, from `head`
    out: Vec<f32>,
    head: usize,
}

impl Emu {
    fn new(n: &Nsf, song: u8) -> Emu {
        let pal = n.pal;
        let clock = if pal { PAL_CLOCK } else { NTSC_CLOCK };
        let exps = (n.chips & 0x3F).count_ones() as i32;
        // the hardware's levels ×2 (as loud as Game_Music_Emu), with its headroom for expansion audio: ×0.75 per chip
        let gain = 2.0 * 0.75f32.powi(exps);
        // the program image in 4 KB banks
        let (rom, slot, nbanks) = if n.bankswitched {
            let pad = (n.load & 0xFFF) as usize;
            let mut rom = vec![0u8; pad];
            rom.extend_from_slice(&n.data);
            rom.resize(rom.len().div_ceil(0x1000).max(1) * 0x1000, 0);
            let nb = rom.len() / 0x1000;
            let mut slot = [0usize; 8];
            for i in 0..8 { slot[i] = (n.banks[i] as usize % nb) * 0x1000; }
            (rom, slot, nb)
        } else {
            let mut rom = vec![0u8; 0x8000];
            let at = n.load.max(0x8000) as usize - 0x8000;
            let skip = 0x8000usize.saturating_sub(n.load as usize); // FDS programs may start below $8000
            if skip < n.data.len() {
                let d = &n.data[skip..];
                let k = d.len().min(0x8000 - at);
                rom[at..at + k].copy_from_slice(&d[..k]);
            }
            (rom, [0, 0x1000, 0x2000, 0x3000, 0x4000, 0x5000, 0x6000, 0x7000], 8)
        };
        let mut fds_ram = None;
        if n.chips & FDS != 0 {
            let mut ram = vec![0u8; 0xA000];
            if n.bankswitched {
                for i in 0..8 { let o = slot[i]; ram[0x2000 + i * 0x1000..0x3000 + i * 0x1000].copy_from_slice(&rom[o..o + 0x1000]); }
                for (i, b) in [n.banks[6], n.banks[7]].into_iter().enumerate() {
                    let o = (b as usize % nbanks) * 0x1000;
                    ram[i * 0x1000..(i + 1) * 0x1000].copy_from_slice(&rom[o..o + 0x1000]);
                }
            } else {
                let at = n.load as usize - 0x6000;
                let k = n.data.len().min(0xA000 - at);
                ram[at..at + k].copy_from_slice(&n.data[..k]);
            }
            fds_ram = Some(ram);
        }
        let mem = Mem { ram: [0; 0x800], sram: [0; 0x2000], rom, nbanks, slot, fds: fds_ram, exram: [0; 0x400], mul: [0; 2] };
        let c = n.chips;
        let mut m = Machine {
            mem,
            apu: Apu::new(pal, gain),
            vrc6: (c & VRC6 != 0).then(|| exp::Vrc6::new(gain)),
            vrc7: (c & VRC7 != 0).then(|| vrc7::Vrc7::new(gain)),
            fds: (c & FDS != 0).then(|| fds::Fds::new(gain)),
            mmc5: (c & MMC5 != 0).then(|| exp::Mmc5::new(clock, gain)),
            n163: (c & N163 != 0).then(|| exp::N163::new(gain)),
            s5b: (c & S5B != 0).then(|| exp::S5b::new(gain)),
            blip: Blip::new(clock),
            fds_blip: (c & FDS != 0).then(|| Blip::new(clock).with_lowpass(2000.0)),
        };
        // the APU reset as Game_Music_Emu does it (the NSF spec's zeroes, but $10 to the volume / linear counter
        // registers: silent, with the triangle's linear counter loaded as after a reset)
        for a in 0x4000..=0x4013u16 { m.write(a, if a & 3 == 0 { 0x10 } else { 0 }, 0); }
        m.write(0x4015, 0, 0);
        m.write(0x4015, 0x0F, 0);
        m.write(0x4017, 0x40, 0);
        // the play rate (gme: NTSC's standard 16666 µs is exactly 357366 / 12 clocks)
        let (rate, standard, std_period12) = if pal { (n.pal_rate, 20000, 33247 * 12) } else { (n.ntsc_rate, 16666, 357366) };
        let rate = if rate == 0 { standard } else { rate };
        let period12 = if rate == standard { std_period12 } else { (rate as f64 * clock / (1e6 / 12.0)) as u64 }.max(12 * 100);
        let mut cpu = Cpu::new();
        cpu.r.a = song;
        cpu.r.x = pal as u8;
        cpu.call(&mut m, n.init);
        let step = (clock * SILENCE_BLOCK as f64 / RATE as f64) as u64;
        Emu { m, cpu, play: n.play, no_play: n.no_play, period12, next_play12: period12, play_ready: 4, saved: None, step, until: 0, out: Vec::new(), head: 0 }
    }

    /// Runs the CPU and chips up to clock `end` and collects the finished samples.
    fn run_to(&mut self, end: u64) {
        while self.cpu.cycles < end {
            let next_play = self.next_play12 / 12;
            let stop = next_play.min(end);
            if self.cpu.run(&mut self.m, stop) {
                self.play_ready = 1;
                match self.saved.take() {
                    Some(r) => self.cpu.r = r,
                    None => self.cpu.cycles = self.cpu.cycles.max(stop),
                }
            }
            if self.cpu.cycles >= next_play {
                self.next_play12 += self.period12;
                if self.play_ready > 0 {
                    self.play_ready -= 1;
                    if self.play_ready == 0 && !self.no_play {
                        if self.cpu.r.pc != SENTINEL { self.saved = Some(self.cpu.r); }
                        let play = self.play;
                        self.cpu.call(&mut self.m, play);
                    }
                }
            }
        }
        self.m.run_chips(end);
        let from = self.out.len();
        self.m.blip.read_until(end, &mut self.out);
        if let Some(b) = self.m.fds_blip.as_mut() { b.mix_until(end, &mut self.out, from); }
    }

    /// Appends the next `n` samples to `dst`.
    fn take(&mut self, n: usize, dst: &mut Vec<f32>) {
        while self.out.len() - self.head < n {
            if self.head > 0 { self.out.drain(..self.head); self.head = 0; }
            self.until += self.step;
            let end = self.until;
            self.run_to(end);
        }
        dst.extend_from_slice(&self.out[self.head..self.head + n]);
        self.head += n;
    }

    /// Drops the next `n` samples.
    fn skip(&mut self, mut n: u64) {
        let mut scratch = Vec::with_capacity(CHUNK);
        while n > 0 {
            let k = n.min(CHUNK as u64) as usize;
            scratch.clear();
            self.take(k, &mut scratch);
            n -= k as u64;
        }
    }
}

struct NsfStream {
    emu: Emu,
    /// output frames handed out (from the song's start after the skipped silence)
    pos: u64,
    total: u64,
    fade_at: u64,
    fade_len: u64,
}

impl Stream for NsfStream {
    fn rate(&self) -> u32 { RATE as u32 }
    fn channels(&self) -> u16 { 1 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        if self.pos >= self.total { return false; }
        let n = (self.total - self.pos).min(CHUNK as u64) as usize;
        let start = out.len();
        self.emu.take(n, out);
        for (i, s) in out[start..].iter_mut().enumerate() {
            let f = self.pos + i as u64;
            let mut v = *s;
            if f >= self.fade_at && self.fade_len > 0 {
                // gme's fade: down 48 dB over the fade, here reaching silence exactly at its end
                let x = (f - self.fade_at) as f32 / self.fade_len as f32;
                v *= ((-8.0 * x).exp2() - 1.0 / 256.0) / (1.0 - 1.0 / 256.0);
            }
            *s = v.clamp(-1.0, 1.0);
        }
        self.pos += n as u64;
        true
    }
}

fn start(path: &Path) -> Result<(Nsf, u8, Emu), String> {
    let n = load(path).ok_or("not a playable NSF / NSFe file")?;
    let k = super::split_sub(path).1.unwrap_or(1);
    let song = n.song(k).ok_or_else(|| format!("no song {k} in this file"))?;
    let mut emu = Emu::new(&n, song);
    // skip leading silence in whole blocks (as gme does), keeping the first block that has sound
    let mut block = Vec::with_capacity(SILENCE_BLOCK);
    for _ in 0..SILENCE_BLOCKS {
        block.clear();
        emu.take(SILENCE_BLOCK, &mut block);
        if block.iter().any(|v| v.abs() > SILENCE_LEVEL) { emu.head -= SILENCE_BLOCK; break; }
    }
    Ok((n, song, emu))
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let (n, song, mut emu) = start(path)?;
    let (play, fade) = n.length(song);
    let total = play + fade;
    let frame = ((at.max(0.0) * RATE as f64).round() as u64).min(total);
    emu.skip(frame);
    Ok((Box::new(NsfStream { emu, pos: frame, total, fade_at: play, fade_len: fade }), frame))
}
