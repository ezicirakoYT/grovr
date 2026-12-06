//! NES APU (2A03): two pulses with envelopes and sweeps, the triangle, the noise LFSR and the DMC (1-bit delta
//! samples read from the memory the VGM's data blocks fill), driven by the frame counter, mixed with the console's
//! non-linear DAC curves. Each output sample covers 8 CPU cycles; every channel's level is integrated exactly over
//! them (each timer is stepped event by event), which is the first anti-alias stage before the resampler.
use super::Chip;

const LEN: [u8; 32] = [10, 254, 20, 2, 40, 4, 80, 6, 160, 8, 60, 10, 14, 12, 26, 14, 12, 16, 24, 18, 48, 20, 96, 22, 192, 24, 72, 26, 16, 28, 32, 30];
const NOISE: [u32; 16] = [4, 8, 16, 32, 64, 96, 128, 160, 202, 254, 380, 508, 762, 1016, 2034, 4068];
const DMC: [u32; 16] = [428, 380, 340, 320, 286, 254, 226, 214, 190, 160, 142, 128, 106, 84, 72, 54];
const DUTY: [u8; 4] = [0b0100_0000, 0b0110_0000, 0b0111_1000, 0b1001_1111];
pub const W: u32 = 8;

#[derive(Default, Clone, Copy)]
struct Env { start: bool, div: u8, decay: u8, period: u8, lp: bool, constant: bool }
impl Env {
    fn clock(&mut self) {
        if self.start { self.start = false; self.decay = 15; self.div = self.period; }
        else if self.div == 0 { self.div = self.period; if self.decay > 0 { self.decay -= 1 } else if self.lp { self.decay = 15 } }
        else { self.div -= 1; }
    }
    fn vol(&self) -> u8 { if self.constant { self.period } else { self.decay } }
    fn write(&mut self, v: u8) { self.lp = v & 0x20 != 0; self.constant = v & 0x10 != 0; self.period = v & 15; }
}

#[derive(Default, Clone, Copy)]
struct Pulse { duty: u8, env: Env, sw_en: bool, sw_period: u8, sw_neg: bool, sw_shift: u8, sw_reload: bool, sw_div: u8, timer: u16, len: u8, seq: u8, cnt: u32, second: bool }
impl Pulse {
    fn target(&self) -> i32 {
        let c = (self.timer >> self.sw_shift) as i32;
        if self.sw_neg { self.timer as i32 - c - if self.second { 0 } else { 1 } } else { self.timer as i32 + c }
    }
    fn muted(&self) -> bool { self.timer < 8 || self.target() > 0x7ff }
    fn level(&self) -> u32 { if self.len > 0 && !self.muted() && DUTY[self.duty as usize] >> (7 - self.seq) & 1 != 0 { self.env.vol() as u32 } else { 0 } }
    fn half(&mut self) {
        if !self.env.lp && self.len > 0 { self.len -= 1; }
        if self.sw_div == 0 && self.sw_en && self.sw_shift > 0 && !self.muted() { self.timer = self.target().max(0) as u16; }
        if self.sw_div == 0 || self.sw_reload { self.sw_div = self.sw_period; self.sw_reload = false; } else { self.sw_div -= 1; }
    }
    /// Level × cycles over `n` CPU cycles.
    fn run(&mut self, n: u32) -> u32 {
        let per = (self.timer as u32 + 1) * 2;
        let (mut left, mut acc) = (n, 0);
        while left > 0 {
            if self.cnt == 0 { self.cnt = per; }
            let s = left.min(self.cnt);
            acc += self.level() * s;
            self.cnt -= s;
            left -= s;
            if self.cnt == 0 { self.seq = (self.seq + 1) & 7; }
        }
        acc
    }
}

#[derive(Default, Clone, Copy)]
struct Tri { timer: u16, len: u8, lin: u8, lin_reload: u8, reload: bool, ctrl: bool, seq: u8, cnt: u32 }
impl Tri {
    fn level(&self) -> u32 { let s = self.seq as u32; if s < 16 { 15 - s } else { s - 16 } }
    fn run(&mut self, n: u32) -> u32 {
        let active = self.len > 0 && self.lin > 0 && self.timer >= 2;
        if !active { return self.level() * n; }
        let per = self.timer as u32 + 1;
        let (mut left, mut acc) = (n, 0);
        while left > 0 {
            if self.cnt == 0 { self.cnt = per; }
            let s = left.min(self.cnt);
            acc += self.level() * s;
            self.cnt -= s;
            left -= s;
            if self.cnt == 0 { self.seq = (self.seq + 1) & 31; }
        }
        acc
    }
}

#[derive(Clone, Copy)]
struct Noise { env: Env, mode: bool, period: u32, len: u8, lfsr: u16, cnt: u32 }
impl Noise {
    fn level(&self) -> u32 { if self.len > 0 && self.lfsr & 1 == 0 { self.env.vol() as u32 } else { 0 } }
    fn run(&mut self, n: u32) -> u32 {
        let (mut left, mut acc) = (n, 0);
        while left > 0 {
            if self.cnt == 0 { self.cnt = self.period; }
            let s = left.min(self.cnt);
            acc += self.level() * s;
            self.cnt -= s;
            left -= s;
            if self.cnt == 0 {
                let b = if self.mode { 6 } else { 1 };
                let f = (self.lfsr ^ (self.lfsr >> b)) & 1;
                self.lfsr = (self.lfsr >> 1) | (f << 14);
            }
        }
        acc
    }
}

#[derive(Default, Clone, Copy)]
struct Dmc { irq_loop: bool, rate: u32, level: u8, start: u16, length: u16, addr: u16, remain: u16, buf: Option<u8>, shift: u8, bits: u8, silent: bool, cnt: u32 }

pub struct Nes {
    p: [Pulse; 2],
    t: Tri,
    n: Noise,
    d: Dmc,
    mem: Vec<u8>,
    five: bool,
    en: u8,
    fc: u32,
    dc: [f32; 2],
}

impl Nes {
    pub fn new() -> Nes {
        let mut p = [Pulse::default(); 2];
        p[1].second = true;
        Nes { p, t: Tri::default(), n: Noise { env: Env::default(), mode: false, period: 4, len: 0, lfsr: 1, cnt: 0 },
              d: Dmc { rate: 428, bits: 8, silent: true, ..Default::default() }, mem: vec![0; 0x10000], five: false, en: 0, fc: 0, dc: [0.0; 2] }
    }
    fn quarter(&mut self) {
        self.p[0].env.clock();
        self.p[1].env.clock();
        self.n.env.clock();
        let t = &mut self.t;
        if t.reload { t.lin = t.lin_reload; } else if t.lin > 0 { t.lin -= 1; }
        if !t.ctrl { t.reload = false; }
    }
    fn half(&mut self) {
        self.p[0].half();
        self.p[1].half();
        if !self.t.ctrl && self.t.len > 0 { self.t.len -= 1; }
        if !self.n.env.lp && self.n.len > 0 { self.n.len -= 1; }
    }
    fn dmc_run(&mut self, n: u32) -> u32 {
        let (mut left, mut acc) = (n, 0);
        while left > 0 {
            let d = &mut self.d;
            if d.buf.is_none() && d.remain > 0 {
                d.buf = Some(self.mem[d.addr as usize]);
                d.addr = if d.addr == 0xffff { 0x8000 } else { d.addr + 1 };
                d.remain -= 1;
                if d.remain == 0 && d.irq_loop { d.addr = d.start; d.remain = d.length; }
            }
            if d.cnt == 0 { d.cnt = d.rate; }
            let s = left.min(d.cnt);
            acc += d.level as u32 * s;
            d.cnt -= s;
            left -= s;
            if d.cnt == 0 {
                if !d.silent {
                    if d.shift & 1 != 0 { if d.level <= 125 { d.level += 2; } } else if d.level >= 2 { d.level -= 2; }
                }
                d.shift >>= 1;
                d.bits -= 1;
                if d.bits == 0 {
                    d.bits = 8;
                    match d.buf.take() { Some(b) => { d.shift = b; d.silent = false; } None => d.silent = true }
                }
            }
        }
        acc
    }
}

impl Chip for Nes {
    fn write(&mut self, _port: u8, r: u8, v: u8) {
        match r {
            0x00 | 0x04 => { let p = &mut self.p[(r >> 2) as usize]; p.duty = v >> 6; p.env.write(v); }
            0x01 | 0x05 => { let p = &mut self.p[(r >> 2) as usize]; p.sw_en = v & 0x80 != 0; p.sw_period = (v >> 4) & 7; p.sw_neg = v & 8 != 0; p.sw_shift = v & 7; p.sw_reload = true; }
            0x02 | 0x06 => { let p = &mut self.p[(r >> 2) as usize]; p.timer = (p.timer & 0x700) | v as u16; }
            0x03 | 0x07 => {
                let en = self.enabled(r >> 2);
                let p = &mut self.p[(r >> 2) as usize];
                p.timer = (p.timer & 0xff) | ((v as u16 & 7) << 8);
                if en { p.len = LEN[(v >> 3) as usize]; }
                p.seq = 0;
                p.env.start = true;
            }
            0x08 => { self.t.ctrl = v & 0x80 != 0; self.t.lin_reload = v & 0x7f; }
            0x0a => self.t.timer = (self.t.timer & 0x700) | v as u16,
            0x0b => { self.t.timer = (self.t.timer & 0xff) | ((v as u16 & 7) << 8); if self.enabled(2) { self.t.len = LEN[(v >> 3) as usize]; } self.t.reload = true; }
            0x0c => self.n.env.write(v),
            0x0e => { self.n.mode = v & 0x80 != 0; self.n.period = NOISE[(v & 15) as usize]; }
            0x0f => { if self.enabled(3) { self.n.len = LEN[(v >> 3) as usize]; } self.n.env.start = true; }
            0x10 => { self.d.irq_loop = v & 0x40 != 0; self.d.rate = DMC[(v & 15) as usize]; }
            0x11 => self.d.level = v & 0x7f,
            0x12 => self.d.start = 0xc000 | ((v as u16) << 6),
            0x13 => self.d.length = ((v as u16) << 4) | 1,
            0x15 => {
                self.en = v;
                if v & 1 == 0 { self.p[0].len = 0; }
                if v & 2 == 0 { self.p[1].len = 0; }
                if v & 4 == 0 { self.t.len = 0; }
                if v & 8 == 0 { self.n.len = 0; }
                if v & 16 == 0 { self.d.remain = 0; } else if self.d.remain == 0 { self.d.addr = self.d.start; self.d.remain = self.d.length; }
            }
            0x17 => { self.five = v & 0x80 != 0; self.fc = 0; if self.five { self.quarter(); self.half(); } }
            _ => {}
        }
    }
    fn rom(&mut self, kind: u8, _total: u32, start: u32, data: &[u8]) {
        if kind != 0xc2 { return; }
        for (i, &b) in data.iter().enumerate() { let a = start as usize + i; if a < 0x10000 { self.mem[a] = b; } }
    }
    fn render(&mut self, out: &mut [[f32; 2]]) {
        let r = 1.0 - 2.0 * std::f32::consts::PI * 5.0 / (1789773.0 / W as f32);
        for o in out.iter_mut() {
            // frame counter (quarter / half frames, at CPU-cycle positions 7457, 14913, 22371, 29829 / 37281)
            let before = self.fc;
            self.fc += W;
            let crossed = |at: u32| before < at && self.fc >= at;
            let (q, h) = if !self.five {
                let q = crossed(7457) || crossed(14913) || crossed(22371) || crossed(29829);
                let h = crossed(14913) || crossed(29829);
                if self.fc >= 29830 { self.fc -= 29830; }
                (q, h)
            } else {
                let q = crossed(7457) || crossed(14913) || crossed(22371) || crossed(37281);
                let h = crossed(14913) || crossed(37281);
                if self.fc >= 37282 { self.fc -= 37282; }
                (q, h)
            };
            if q { self.quarter(); }
            if h { self.half(); }
            let p = (self.p[0].run(W) + self.p[1].run(W)) as f32 / W as f32;
            let t = self.t.run(W) as f32 / W as f32;
            let n = self.n.run(W) as f32 / W as f32;
            let d = self.dmc_run(W) as f32 / W as f32;
            let po = if p > 0.0 { 95.88 / (8128.0 / p + 100.0) } else { 0.0 };
            let tq = t / 8227.0 + n / 12241.0 + d / 22638.0;
            let to = if tq > 0.0 { 159.79 / (1.0 / tq + 100.0) } else { 0.0 };
            let s = po + to;
            let y = s - self.dc[0] + r * self.dc[1];
            self.dc = [s, y];
            *o = [y, y];
        }
    }
}

impl Nes {
    fn enabled(&self, ch: u8) -> bool { self.en >> ch & 1 != 0 }
}
