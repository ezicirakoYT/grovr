//! The sample players: Sega PCM (16 channels of 8-bit ROM samples, System 16 / X / Y / OutRun), RF5C68 / RF5C164
//! (8 channels from 64 KB of wave RAM, sign-magnitude samples, 0xFF loop marker; FM Towns, Mega-CD), and the OKI
//! ADPCM chips: MSM6295 (4 voices, phrases from a ROM table) and MSM6258 (one voice fed byte by byte, X68000).
use super::Chip;

pub struct SegaPcm {
    ram: [u8; 0x800],
    low: [u8; 16],
    rom: Vec<u8>,
    shift: u32,
    mask_cfg: u32,
}

impl SegaPcm {
    /// `intf`: the header's interface register (bank shift in the low byte, bank mask in bits 16-23).
    pub fn new(intf: u32) -> SegaPcm {
        let mut ram = [0xffu8; 0x800];
        for c in 0..16 { ram[c * 8 + 0x86] = 1; }
        let mask = (intf >> 16) & 0xff;
        SegaPcm { ram, low: [0; 16], rom: Vec::new(), shift: (intf & 0xff).min(24), mask_cfg: if mask == 0 { 0x70 } else { mask } }
    }
}

impl Chip for SegaPcm {
    fn write(&mut self, _port: u8, _reg: u8, _v: u8) {}
    fn mem(&mut self, addr: u32, v: u8) { self.ram[(addr & 0x7ff) as usize] = v; }
    fn rom(&mut self, kind: u8, total: u32, start: u32, data: &[u8]) { if kind == 0x80 { super::load_rom(&mut self.rom, total, start, data); } }
    fn render(&mut self, out: &mut [[f32; 2]]) {
        let romlen = self.rom.len().max(1) as u32;
        let bankmask = self.mask_cfg & ((romlen.next_power_of_two() - 1) >> self.shift);
        for o in out.iter_mut() {
            let (mut l, mut r) = (0i32, 0i32);
            for c in 0..16 {
                let b = c * 8;
                let flags = self.ram[b + 0x86];
                if flags & 1 != 0 { continue; }
                let base = ((flags as u32 & bankmask) << self.shift) as usize;
                let mut addr = (self.ram[b + 0x85] as u32) << 16 | (self.ram[b + 0x84] as u32) << 8 | self.low[c] as u32;
                let lp = (self.ram[b + 5] as u32) << 16 | (self.ram[b + 4] as u32) << 8;
                let end = (self.ram[b + 6] as u32 + 1) & 0xff;
                if (addr >> 16) & 0xff == end {
                    if flags & 2 != 0 { self.ram[b + 0x86] |= 1; continue; }
                    addr = lp;
                }
                let v = self.rom.get(base + (addr >> 8) as usize).map_or(0, |&x| x as i32 - 128);
                l += v * (self.ram[b + 2] & 0x7f) as i32;
                r += v * (self.ram[b + 3] & 0x7f) as i32;
                addr = (addr + self.ram[b + 7] as u32) & 0xffffff;
                self.ram[b + 0x84] = (addr >> 8) as u8;
                self.ram[b + 0x85] = (addr >> 16) as u8;
                self.low[c] = addr as u8;
            }
            *o = [l.clamp(-32768, 32767) as f32 / 32768.0, r.clamp(-32768, 32767) as f32 / 32768.0];
        }
    }
}

#[derive(Default, Clone, Copy)]
struct RfCh { env: u8, pan: u8, step: u16, lp: u16, start: u8, addr: u32, on: bool }

pub struct Rf5c {
    ram: Vec<u8>,
    ch: [RfCh; 8],
    cbank: usize,
    wbank: usize,
    enable: bool,
}

impl Rf5c {
    pub fn new() -> Rf5c { Rf5c { ram: vec![0; 0x10000], ch: [RfCh::default(); 8], cbank: 0, wbank: 0, enable: false } }
}

impl Chip for Rf5c {
    fn write(&mut self, _port: u8, r: u8, v: u8) {
        let c = &mut self.ch[self.cbank];
        match r {
            0 => c.env = v,
            1 => c.pan = v,
            2 => c.step = (c.step & 0xff00) | v as u16,
            3 => c.step = (c.step & 0xff) | (v as u16) << 8,
            4 => c.lp = (c.lp & 0xff00) | v as u16,
            5 => c.lp = (c.lp & 0xff) | (v as u16) << 8,
            6 => { c.start = v; if !c.on { c.addr = (v as u32) << 19; } }
            7 => { self.enable = v & 0x80 != 0; if v & 0x40 != 0 { self.cbank = (v & 7) as usize } else { self.wbank = (v & 15) as usize } }
            8 => for (i, c) in self.ch.iter_mut().enumerate() {
                c.on = (!v >> i) & 1 != 0;
                if !c.on { c.addr = (c.start as u32) << 19; }
            },
            _ => {}
        }
    }
    fn mem(&mut self, addr: u32, v: u8) { self.ram[self.wbank * 0x1000 + (addr & 0xfff) as usize] = v; }
    fn rom(&mut self, _kind: u8, _total: u32, start: u32, data: &[u8]) {
        let at = self.wbank * 0x1000 + start as usize;
        for (i, &b) in data.iter().enumerate() { if at + i < 0x10000 { self.ram[at + i] = b; } }
    }
    fn render(&mut self, out: &mut [[f32; 2]]) {
        for o in out.iter_mut() {
            let (mut l, mut r) = (0i32, 0i32);
            if self.enable {
                for c in &mut self.ch {
                    if !c.on { continue; }
                    let lv = (c.pan & 15) as i32 * c.env as i32;
                    let rv = (c.pan >> 4) as i32 * c.env as i32;
                    let mut s = self.ram[((c.addr >> 11) & 0xffff) as usize];
                    if s == 0xff {
                        c.addr = (c.lp as u32) << 11;
                        s = self.ram[c.lp as usize];
                        if s == 0xff { continue; }
                    }
                    c.addr = c.addr.wrapping_add(c.step as u32) & 0x7ffffff;
                    let m = (s & 0x7f) as i32;
                    if s & 0x80 != 0 { l += (m * lv) >> 5; r += (m * rv) >> 5; } else { l -= (m * lv) >> 5; r -= (m * rv) >> 5; }
                }
            }
            let l = l.clamp(-32768, 32767) & !0x3f;
            let r = r.clamp(-32768, 32767) & !0x3f;
            *o = [l as f32 / 32768.0, r as f32 / 32768.0];
        }
    }
}

/// The OKI / Dialogic ADPCM decoder both MSM chips use (12-bit signal, 49 steps).
#[derive(Default, Clone, Copy)]
struct Adpcm { sig: i32, step: i32 }

impl Adpcm {
    fn clock(&mut self, n: u8) -> i32 {
        const STEPS: [i32; 49] = [16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107, 118, 130, 143, 157,
            173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552];
        const ADJ: [i32; 8] = [-1, -1, -1, -1, 2, 4, 6, 8];
        let sv = STEPS[self.step as usize];
        let mut d = sv / 8;
        if n & 4 != 0 { d += sv; }
        if n & 2 != 0 { d += sv / 2; }
        if n & 1 != 0 { d += sv / 4; }
        if n & 8 != 0 { d = -d; }
        self.sig = (self.sig + d).clamp(-2048, 2047);
        self.step = (self.step + ADJ[(n & 7) as usize]).clamp(0, 48);
        self.sig
    }
}

#[derive(Default, Clone, Copy)]
struct OkiVoice { on: bool, addr: u32, end: u32, dec: Adpcm, vol: i32, out: i32 }

pub struct Oki6295 {
    rom: Vec<u8>,
    v: [OkiVoice; 4],
    cmd: Option<u8>,
    div: u32,
    cnt: u32,
    bank: u32,
}

impl Oki6295 {
    /// `pin7`: the rate select pin (high: clock / 132, low: clock / 165); rendered at clock / 132.
    pub fn new(pin7: bool) -> Oki6295 { Oki6295 { rom: Vec::new(), v: [OkiVoice::default(); 4], cmd: None, div: if pin7 { 132 } else { 165 }, cnt: 0, bank: 0 } }
    fn byte(&self, a: u32) -> u8 { self.rom.get((self.bank + (a & 0x3ffff)) as usize).copied().unwrap_or(0) }
}

impl Chip for Oki6295 {
    fn write(&mut self, _port: u8, r: u8, v: u8) {
        match r {
            0x00 => {
                if let Some(ph) = self.cmd.take() {
                    const VOL: [i32; 16] = [0x20, 0x16, 0x10, 0x0b, 0x08, 0x06, 0x04, 0x03, 0x02, 0, 0, 0, 0, 0, 0, 0];
                    let base = ph as u32 * 8;
                    let rd = |o: u32| -> u32 { (self.byte(base + o) as u32) << 16 | (self.byte(base + o + 1) as u32) << 8 | self.byte(base + o + 2) as u32 };
                    let (start, end) = (rd(0) & 0x3ffff, rd(3) & 0x3ffff);
                    for i in 0..4 {
                        if v >> (4 + i) & 1 == 0 || self.v[i].on { continue; }
                        if start < end { self.v[i] = OkiVoice { on: true, addr: start * 2, end: (end + 1) * 2, dec: Adpcm::default(), vol: VOL[(v & 15) as usize], out: 0 }; }
                    }
                } else if v & 0x80 != 0 { self.cmd = Some(v & 0x7f); }
                else { for i in 0..4 { if v >> (3 + i) & 1 != 0 { self.v[i].on = false; } } }
            }
            0x0c => self.div = if v != 0 { 132 } else { 165 },
            0x0f => self.bank = (v as u32) << 18,
            _ => {}
        }
    }
    fn rom(&mut self, kind: u8, total: u32, start: u32, data: &[u8]) { if kind == 0x8b { super::load_rom(&mut self.rom, total, start, data); } }
    fn render(&mut self, out: &mut [[f32; 2]]) {
        for o in out.iter_mut() {
            self.cnt += 132;
            while self.cnt >= self.div {
                self.cnt -= self.div;
                for i in 0..4 {
                    if !self.v[i].on { self.v[i].out = 0; continue; }
                    let a = self.v[i].addr;
                    let b = self.byte(a >> 1);
                    let n = if a & 1 == 0 { b >> 4 } else { b & 15 };
                    let vc = &mut self.v[i];
                    vc.out = vc.dec.clock(n) * vc.vol / 2;
                    vc.addr += 1;
                    if vc.addr >= vc.end { vc.on = false; }
                }
            }
            let s: i32 = self.v.iter().map(|v| v.out).sum();
            let f = s.clamp(-32768, 32767) as f32 / 32768.0;
            *o = [f, f];
        }
    }
}

pub struct Oki6258 {
    dec: Adpcm,
    data: u8,
    hi: bool,
    playing: bool,
    pan: u8,
    div: u32,
    cnt: u32,
    mask: i32,
    out: i32,
}

impl Oki6258 {
    /// `flags`: the header's OKIM6258 flags (clock divider, 10/12-bit output). Rendered at clock / 512.
    pub fn new(flags: u8) -> Oki6258 {
        let div = [1024, 768, 512, 512][(flags & 3) as usize];
        let bits = if flags & 8 != 0 { 12 } else { 10 };
        Oki6258 { dec: Adpcm::default(), data: 0, hi: false, playing: false, pan: 0, div, cnt: 0, mask: !((1 << (12 - bits)) - 1), out: 0 }
    }
}

impl Chip for Oki6258 {
    fn write(&mut self, _port: u8, r: u8, v: u8) {
        match r {
            0x00 => {
                if v & 1 != 0 { self.playing = false; }
                else if v & 2 != 0 && !self.playing { self.playing = true; self.dec = Adpcm { sig: -2, step: 0 }; self.hi = false; }
            }
            0x01 => self.data = v,
            0x02 => self.pan = v,
            0x0c => self.div = [1024, 768, 512, 512][(v & 3) as usize],
            _ => {}
        }
    }
    fn render(&mut self, out: &mut [[f32; 2]]) {
        for o in out.iter_mut() {
            self.cnt += 512;
            while self.cnt >= self.div {
                self.cnt -= self.div;
                self.out = if self.playing {
                    let n = if self.hi { self.data >> 4 } else { self.data & 15 };
                    self.hi = !self.hi;
                    ((self.dec.clock(n) << 4) & self.mask) as i16 as i32
                } else { 0 };
            }
            let f = self.out as f32 / 32768.0;
            *o = [if self.pan & 2 != 0 { 0.0 } else { f }, if self.pan & 1 != 0 { 0.0 } else { f }];
        }
    }
}
