//! Game Boy DMG APU: two pulses (the first with a sweep), the 32-step 4-bit wave channel, the noise LFSR, the
//! 512 Hz frame sequencer (length, sweep, envelope), each channel's DAC, NR51 panning and NR50 master volume. Each
//! output sample covers 16 cycles of the 4.19 MHz clock, every channel integrated exactly over them.
use super::Chip;

pub const W: u32 = 16;

#[derive(Default, Clone, Copy)]
struct Ch {
    on: bool,
    dac: bool,
    len: u16,
    len_en: bool,
    freq: u16,
    duty: u8,
    pos: u8,
    cnt: u32,
    vol: u8,
    env_init: u8,
    env_up: bool,
    env_per: u8,
    env_cnt: u8,
}

impl Ch {
    fn env_clock(&mut self) {
        if self.env_per == 0 { return; }
        if self.env_cnt > 0 { self.env_cnt -= 1; }
        if self.env_cnt == 0 {
            self.env_cnt = self.env_per;
            if self.env_up && self.vol < 15 { self.vol += 1; } else if !self.env_up && self.vol > 0 { self.vol -= 1; }
        }
    }
    fn len_clock(&mut self) { if self.len_en && self.len > 0 { self.len -= 1; if self.len == 0 { self.on = false; } } }
}

pub struct Gb {
    reg: [u8; 0x30],
    c: [Ch; 4],
    sw_per: u8,
    sw_neg: bool,
    sw_shift: u8,
    sw_cnt: u8,
    sw_en: bool,
    shadow: u16,
    lfsr: u16,
    seq: u8,
    seq_cnt: u32,
    power: bool,
    dc: [f32; 2],
}

const DUTY: [u8; 4] = [0b0000_0001, 0b1000_0001, 0b1000_0111, 0b0111_1110];

impl Gb {
    pub fn new() -> Gb {
        Gb { reg: [0; 0x30], c: [Ch::default(); 4], sw_per: 0, sw_neg: false, sw_shift: 0, sw_cnt: 0, sw_en: false, shadow: 0, lfsr: 0x7fff, seq: 0, seq_cnt: 0, power: false, dc: [0.0; 2] }
    }
    fn sweep_calc(&mut self) -> u16 {
        let d = self.shadow >> self.sw_shift;
        let f = if self.sw_neg { self.shadow.wrapping_sub(d) } else { self.shadow + d };
        if f > 2047 { self.c[0].on = false; }
        f
    }
    fn trigger(&mut self, i: usize) {
        let c = &mut self.c[i];
        c.on = c.dac;
        if c.len == 0 { c.len = if i == 2 { 256 } else { 64 }; }
        c.cnt = 0;
        c.vol = c.env_init;
        c.env_cnt = c.env_per;
        if i == 2 { c.pos = 0; }
        if i == 3 { self.lfsr = 0x7fff; }
        if i == 0 {
            self.shadow = self.c[0].freq;
            self.sw_cnt = if self.sw_per == 0 { 8 } else { self.sw_per };
            self.sw_en = self.sw_per != 0 || self.sw_shift != 0;
            if self.sw_shift != 0 { self.sweep_calc(); }
        }
    }
    fn period(&self, i: usize) -> u32 {
        let c = &self.c[i];
        match i {
            0 | 1 => (2048 - c.freq as u32) * 4,
            2 => (2048 - c.freq as u32) * 2,
            _ => {
                let nr43 = self.reg[0x12];
                let div = [8u32, 16, 32, 48, 64, 80, 96, 112][(nr43 & 7) as usize];
                div << (nr43 >> 4)
            }
        }
    }
    fn digital(&self, i: usize) -> u32 {
        let c = &self.c[i];
        if !c.on { return 0; }
        match i {
            0 | 1 => if DUTY[c.duty as usize] >> (7 - c.pos) & 1 != 0 { c.vol as u32 } else { 0 },
            2 => {
                let b = self.reg[0x20 + (c.pos as usize >> 1)];
                let s = if c.pos & 1 == 0 { b >> 4 } else { b & 15 };
                match (self.reg[0x0c] >> 5) & 3 { 0 => 0, 1 => s as u32, 2 => (s >> 1) as u32, _ => (s >> 2) as u32 }
            }
            _ => if self.lfsr & 1 == 0 { c.vol as u32 } else { 0 },
        }
    }
    /// The digital level × cycles of channel i over n cycles.
    fn run(&mut self, i: usize, n: u32) -> u32 {
        let per = self.period(i).max(1);
        let (mut left, mut acc) = (n, 0);
        while left > 0 {
            if self.c[i].cnt == 0 { self.c[i].cnt = per; }
            let s = left.min(self.c[i].cnt);
            acc += self.digital(i) * s;
            self.c[i].cnt -= s;
            left -= s;
            if self.c[i].cnt == 0 {
                if i == 3 {
                    let x = (self.lfsr ^ (self.lfsr >> 1)) & 1;
                    self.lfsr = (self.lfsr >> 1) | (x << 14);
                    if self.reg[0x12] & 8 != 0 { self.lfsr = (self.lfsr & !0x40) | (x << 6); }
                } else {
                    let c = &mut self.c[i];
                    c.pos = (c.pos + 1) & if i == 2 { 31 } else { 7 };
                }
            }
        }
        acc
    }
}

impl Chip for Gb {
    fn write(&mut self, _port: u8, r: u8, v: u8) {
        let r = r as usize;
        if r >= 0x30 { return; }
        if r >= 0x20 { self.reg[r] = v; return; }
        if r == 0x16 {
            self.power = v & 0x80 != 0;
            if !self.power { self.reg = { let mut z = [0u8; 0x30]; z[0x20..].copy_from_slice(&self.reg[0x20..]); z }; for c in &mut self.c { *c = Ch::default(); } }
            return;
        }
        if !self.power { return; }
        self.reg[r] = v;
        let sq = |r: usize| -> Option<usize> { match r { 0x00..=0x04 => Some(0), 0x06..=0x09 => Some(1), 0x0a..=0x0e => Some(2), 0x10..=0x13 => Some(3), _ => None } };
        let Some(i) = sq(r) else { return };
        let k = match i { 0 => r, 1 => r - 5, 2 => r - 0x0a, _ => r - 0x0f };
        let c = &mut self.c[i];
        match (i, k) {
            (0, 0) => { self.sw_per = (v >> 4) & 7; self.sw_neg = v & 8 != 0; self.sw_shift = v & 7; }
            (2, 0) => { c.dac = v & 0x80 != 0; if !c.dac { c.on = false; } }
            (2, 1) => c.len = 256 - v as u16,
            (_, 1) => { if i < 2 { c.duty = v >> 6; } c.len = 64 - (v & 63) as u16; }
            (2, 2) => {}
            (_, 2) => { c.env_init = v >> 4; c.env_up = v & 8 != 0; c.env_per = v & 7; c.dac = v & 0xf8 != 0; if !c.dac { c.on = false; } }
            (3, 3) => {}
            (_, 3) => c.freq = (c.freq & 0x700) | v as u16,
            (_, 4) => {
                if i < 3 { c.freq = (c.freq & 0xff) | ((v as u16 & 7) << 8); }
                c.len_en = v & 0x40 != 0;
                if v & 0x80 != 0 { self.trigger(i); }
            }
            _ => {}
        }
    }
    fn render(&mut self, out: &mut [[f32; 2]]) {
        let r = 1.0 - 2.0 * std::f32::consts::PI * 5.0 / (4194304.0 / W as f32);
        for o in out.iter_mut() {
            if !self.power { let y = -self.dc[0] + r * self.dc[1]; self.dc = [0.0, y]; *o = [y, y]; continue; }
            self.seq_cnt += W;
            if self.seq_cnt >= 8192 {
                self.seq_cnt -= 8192;
                let s = self.seq;
                self.seq = (self.seq + 1) & 7;
                if s & 1 == 0 { for c in &mut self.c { c.len_clock(); } }
                if s == 2 || s == 6 {
                    if self.sw_cnt > 0 { self.sw_cnt -= 1; }
                    if self.sw_cnt == 0 {
                        self.sw_cnt = if self.sw_per == 0 { 8 } else { self.sw_per };
                        if self.sw_en && self.sw_per != 0 {
                            let f = self.sweep_calc();
                            if f <= 2047 && self.sw_shift != 0 { self.shadow = f; self.c[0].freq = f; self.sweep_calc(); }
                        }
                    }
                }
                if s == 7 { self.c[0].env_clock(); self.c[1].env_clock(); self.c[3].env_clock(); }
            }
            let nr51 = self.reg[0x15];
            let nr50 = self.reg[0x14];
            let (mut l, mut rr) = (0f32, 0f32);
            for i in 0..4 {
                let d = self.run(i, W) as f32 / W as f32;
                if !self.c[i].dac { continue; }
                let a = 1.0 - d / 7.5; // the DAC: 0 → +1, 15 → -1
                if nr51 >> (i + 4) & 1 != 0 { l += a; }
                if nr51 >> i & 1 != 0 { rr += a; }
            }
            let l = l * (((nr50 >> 4) & 7) + 1) as f32 / 8.0 * 0.25;
            let rr = rr * ((nr50 & 7) + 1) as f32 / 8.0 * 0.25;
            // shared high-pass (the capacitor) on the mono sum keeps it cheap; the stereo difference passes as is
            let m = (l + rr) * 0.5;
            let y = m - self.dc[0] + r * self.dc[1];
            let hp = y - m;
            self.dc = [m, y];
            *o = [l + hp, rr + hp];
        }
    }
}
