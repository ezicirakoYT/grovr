//! The square-wave PSGs. SN76489 / SN76496 (Sega Master System, Game Gear with its stereo port, Mega Drive, BBC…):
//! three tone counters and a noise LFSR at clock / 16, 2 dB volume steps. AY-3-8910 / YM2149 (and the SSG inside
//! the OPN chips): three 12-bit tone counters, a 17-bit noise LFSR and the shared envelope at clock / 8.
use super::Chip;

/// SN76489 output per channel at full volume (the four together reach 1.0).
const SN_FULL: f32 = 0.25;

pub struct Sn {
    reg: [u16; 8],
    latch: usize,
    cnt: [u32; 4],
    out: [bool; 4],
    lfsr: u32,
    taps: u32,
    width: u32,
    vol: [f32; 16],
    /// Game Gear stereo: bit n = channel n right, bit n + 4 = left
    gg: u8,
    zero_is_400: bool,
}

impl Sn {
    /// `fb` / `width`: the noise feedback taps and LFSR width from the header (0 → Sega's 0x0009, 16).
    pub fn new(fb: u16, width: u8, flags: u8) -> Sn {
        let width = if (1..=24).contains(&width) { width as u32 } else { 16 };
        let taps = if fb == 0 { 0x0009 } else { fb as u32 };
        let mut vol = [0f32; 16];
        for (i, v) in vol.iter_mut().enumerate().take(15) { *v = SN_FULL * 10f32.powf(-0.1 * i as f32); }
        let mut reg = [0u16; 8];
        for c in 0..4 { reg[2 * c + 1] = 0xf; }
        Sn { reg, latch: 0, cnt: [1; 4], out: [false; 4], lfsr: 1 << (width - 1), taps, width, vol, gg: 0xff, zero_is_400: flags & 1 != 0 }
    }
    fn period(&self, c: usize) -> u32 {
        let p = self.reg[2 * c] as u32;
        if p == 0 && self.zero_is_400 { 0x400 } else { p }
    }
    fn noise_period(&self) -> u32 {
        match self.reg[6] & 3 { 0 => 0x10, 1 => 0x20, 2 => 0x40, _ => self.period(2).max(1) }
    }
}

impl Chip for Sn {
    fn write(&mut self, port: u8, _reg: u8, v: u8) {
        if port == 1 { self.gg = v; return; }
        if v & 0x80 != 0 {
            self.latch = ((v >> 4) & 7) as usize;
            let r = &mut self.reg[self.latch];
            *r = if self.latch & 1 == 0 && self.latch != 6 { (*r & 0x3f0) | (v & 0xf) as u16 } else { (v & 0xf) as u16 };
        } else {
            let r = &mut self.reg[self.latch];
            if self.latch & 1 == 0 && self.latch != 6 { *r = (*r & 0xf) | (((v & 0x3f) as u16) << 4); } else { *r = (v & 0xf) as u16; }
        }
        if self.latch == 6 { self.lfsr = 1 << (self.width - 1); }
    }
    fn render(&mut self, out: &mut [[f32; 2]]) {
        let per = [self.period(0), self.period(1), self.period(2)];
        let np = self.noise_period();
        let vols = [self.vol[self.reg[1] as usize & 15], self.vol[self.reg[3] as usize & 15], self.vol[self.reg[5] as usize & 15], self.vol[self.reg[7] as usize & 15]];
        let white = self.reg[6] & 4 != 0;
        for o in out.iter_mut() {
            let (mut l, mut r) = (0f32, 0f32);
            for c in 0..3 {
                // a period of 0 or 1 holds the output high (how Sega's PSG plays samples through the volume)
                let v = if per[c] <= 1 { vols[c] } else {
                    self.cnt[c] -= 1;
                    if self.cnt[c] == 0 { self.cnt[c] = per[c]; self.out[c] = !self.out[c]; }
                    if self.out[c] { vols[c] } else { -vols[c] }
                };
                if self.gg >> (c + 4) & 1 != 0 { l += v; }
                if self.gg >> c & 1 != 0 { r += v; }
            }
            self.cnt[3] = self.cnt[3].saturating_sub(1);
            if self.cnt[3] == 0 {
                self.cnt[3] = np;
                self.out[3] = !self.out[3];
                if self.out[3] {
                    let fb = if white { (self.lfsr & self.taps).count_ones() & 1 } else { self.lfsr & 1 };
                    self.lfsr = (self.lfsr >> 1) | (fb << (self.width - 1));
                }
            }
            let v = if self.lfsr & 1 != 0 { vols[3] } else { -vols[3] };
            if self.gg & 0x80 != 0 { l += v; }
            if self.gg & 0x08 != 0 { r += v; }
            *o = [l, r];
        }
    }
}

/// AY-3-8910 / YM2149. Rendered at the AY clock / 8; channel levels follow the 1.5 dB-per-step YM table (the AY's
/// 16 levels are every other step of it).
pub struct Ay {
    reg: [u8; 16],
    cnt: [u32; 3],
    out: [bool; 3],
    ncnt: u32,
    lfsr: u32,
    ecnt: u32,
    estep: u32,
    eholding: bool,
    ym: bool,
    lvl: [f32; 32],
    /// a first-order high-pass (the output is unipolar)
    dc: [f32; 2],
}

impl Ay {
    /// `full`: one channel at its loudest.
    pub fn new(ym: bool, full: f32) -> Ay {
        let mut lvl = [0f32; 32];
        for (i, v) in lvl.iter_mut().enumerate().skip(1) { *v = full * 10f32.powf(-1.5 * (31 - i) as f32 / 20.0); }
        Ay { reg: [0; 16], cnt: [1; 3], out: [false; 3], ncnt: 1, lfsr: 1, ecnt: 1, estep: 0, eholding: false, ym, lvl, dc: [0.0; 2] }
    }
    fn env_restart(&mut self) { self.estep = 0; self.eholding = false; self.ecnt = 1; }
    /// The envelope level 0..31.
    fn env(&self) -> usize {
        let shape = self.reg[13] & 15;
        let att = shape & 4 != 0;
        let s = self.estep as usize & 31;
        if self.eholding {
            // continue off (shapes 0-7) → 0; hold → final level of the first cycle (inverted on alternate)
            if shape & 8 == 0 { return 0; }
            let end_high = att ^ (shape & 2 != 0);
            return if end_high { 31 } else { 0 };
        }
        // the AY's 16 levels sit on the odd steps of the YM's 32
        if att { if self.ym { s } else { s | 1 } } else { 31 - s }
    }
}

impl Chip for Ay {
    fn write(&mut self, _port: u8, reg: u8, v: u8) {
        let r = (reg & 15) as usize;
        self.reg[r] = v;
        if r == 13 { self.env_restart(); }
    }
    fn render(&mut self, out: &mut [[f32; 2]]) {
        let tp = [0, 1, 2].map(|c| (((self.reg[2 * c + 1] as u32 & 15) << 8) | self.reg[2 * c] as u32).max(1));
        let np = (self.reg[6] as u32 & 31).max(1);
        let ep = ((self.reg[12] as u32) << 8 | self.reg[11] as u32).max(1);
        let mix = self.reg[7];
        // the YM2149 envelope has 32 steps per ramp, the AY 16 (each held twice as long)
        let (estep_per, estep_inc) = if self.ym { (ep, 1) } else { (2 * ep, 2) };
        let r = 1.0 - 2.0 * std::f32::consts::PI * 4.0 / 250000.0;
        for o in out.iter_mut() {
            for c in 0..3 {
                self.cnt[c] += 1;
                if self.cnt[c] >= tp[c] { self.cnt[c] = 0; self.out[c] = !self.out[c]; }
            }
            self.ncnt += 1;
            if self.ncnt >= 2 * np {
                self.ncnt = 0;
                let b = (self.lfsr ^ (self.lfsr >> 3)) & 1;
                self.lfsr = (self.lfsr >> 1) | (b << 16);
            }
            if !self.eholding {
                self.ecnt += 1;
                if self.ecnt >= estep_per {
                    self.ecnt = 0;
                    self.estep += estep_inc;
                    if self.estep >= 32 {
                        let shape = self.reg[13] & 15;
                        if shape & 8 == 0 || shape & 1 != 0 { self.eholding = true; } else {
                            self.estep &= 31;
                            if shape & 2 != 0 { self.reg[13] ^= 4; }
                        }
                    }
                }
            }
            let e = self.env();
            let noise = self.lfsr & 1 != 0;
            let mut s = 0f32;
            for c in 0..3 {
                let on = (self.out[c] || mix >> c & 1 != 0) && (noise || mix >> (c + 3) & 1 != 0);
                if !on { continue; }
                let a = self.reg[8 + c];
                let l = if a & 0x10 != 0 { e } else if (a & 15) == 0 { 0 } else { 2 * (a as usize & 15) + 1 };
                s += self.lvl[l];
            }
            let y = s - self.dc[0] + r * self.dc[1];
            self.dc = [s, y];
            *o = [y, y];
        }
    }
}
