//! The GBA's sound ($04000060-$040000A7): the four Game Boy channels (two squares, the first with sweep; the wave
//! channel with the GBA's two 32-sample banks; noise), Direct Sound A and B (8-bit signed samples through 32-byte
//! FIFOs, a sample taken on each overflow of the timer chosen in SOUNDCNT_H, the FIFO asking its DMA for 16 more
//! bytes once half empty) and the mixer of SOUNDCNT_L / _H / _X and SOUNDBIAS.
//!
//! The mixer works as the hardware's: every 512 >> r cycles (r = SOUNDBIAS's resolution: 32 768 Hz at 9 bits, the
//! usual, up to 262 144 Hz at 6 bits) it samples the channels, adds them with their volumes into the 10-bit range,
//! adds the bias, clamps to 0-1023 and drops the low bits the resolution doesn't output. That held signal (less the
//! bias) is resampled to 48 kHz by averaging it over each output sample's span (a box filter over the exact cycle
//! intervals: 2^24 cycles = 48 000 frames exactly, as 375 units a cycle, 131 072 a frame).
//!
//! Levels: Direct Sound at 100 % is the sample × 4 (50 %: × 2), so ±512 is full scale; a PSG channel is ±8 × its
//! 4-bit volume, scaled by SOUNDCNT_L's master volume (+1)/8 and SOUNDCNT_H's PSG ratio (25 / 50 / 100 %): one channel
//! at full volume is ±120, the four together about as loud as a Direct Sound channel at 100 %.
//! The Game Boy channels clock at the GBA's 16.78 MHz / 4: square steps every (2048 - f) × 16 cycles, wave samples
//! every (2048 - f) × 8, the 512 Hz frame sequencer every 32 768 (lengths 256 Hz, sweep 128 Hz, envelopes 64 Hz).
pub const RATE: u32 = 48000;
const UNITS_PER_CYCLE: u64 = 375;
const UNITS_PER_FRAME: u64 = 131072;
const SEQ: u64 = 32768;

#[derive(Clone, Copy, Default)]
struct Env {
    reg: u8,
    vol: u8,
    timer: u8,
}

impl Env {
    fn dac(&self) -> bool { self.reg & 0xF8 != 0 }
    fn trigger(&mut self) {
        self.vol = self.reg >> 4;
        self.timer = self.reg & 7;
    }
    fn clock(&mut self) {
        let p = self.reg & 7;
        if p == 0 { return; }
        self.timer = self.timer.saturating_sub(1);
        if self.timer == 0 {
            self.timer = p;
            if self.reg & 8 != 0 { if self.vol < 15 { self.vol += 1; } } else if self.vol > 0 { self.vol -= 1; }
        }
    }
}

/// Steps of a timer with `period` over `el` cycles, `delay` being the cycles left to its next step.
#[inline]
fn steps(delay: &mut u64, period: u64, el: u64) -> u64 {
    if el < *delay {
        *delay -= el;
        return 0;
    }
    let e = el - *delay;
    *delay = period - e % period;
    1 + e / period
}

#[derive(Clone, Copy, Default)]
struct Len {
    left: u32,
    on: bool,
}

#[derive(Clone, Copy, Default)]
struct Square {
    on: bool,
    duty: u8,
    len: Len,
    env: Env,
    freq: u32,
    phase: u32,
    delay: u64,
    sweep: u8,
    shadow: u32,
    sweep_timer: u8,
    sweep_on: bool,
}

/// Duty patterns, bit n = the output at step n (12.5, 25, 50, 75 %).
const DUTY: [u8; 4] = [0x80, 0x81, 0xE1, 0x7E];

impl Square {
    fn period(&self) -> u64 { (2048 - self.freq as u64) * 16 }
    fn out(&self) -> i32 {
        if !self.on || !self.env.dac() { return 0; }
        let v = self.env.vol as i32 * 8;
        if DUTY[self.duty as usize] >> self.phase & 1 != 0 { v } else { -v }
    }
    fn advance(&mut self, el: u64) {
        let p = self.period();
        let n = steps(&mut self.delay, p, el);
        self.phase = ((self.phase as u64 + n) & 7) as u32;
    }
    fn sweep_calc(&mut self) -> u32 {
        let d = self.shadow >> (self.sweep & 7);
        let f = if self.sweep & 8 != 0 { self.shadow - d } else { self.shadow + d };
        if f > 2047 { self.on = false; }
        f
    }
    fn clock_sweep(&mut self) {
        self.sweep_timer = self.sweep_timer.saturating_sub(1);
        if self.sweep_timer == 0 {
            let p = (self.sweep >> 4) & 7;
            self.sweep_timer = if p == 0 { 8 } else { p };
            if self.sweep_on && p != 0 {
                let f = self.sweep_calc();
                if f <= 2047 && self.sweep & 7 != 0 {
                    self.shadow = f;
                    self.freq = f;
                    self.sweep_calc();
                }
            }
        }
    }
    fn trigger(&mut self, sweep: bool) {
        self.on = self.env.dac();
        if self.len.left == 0 { self.len.left = 64; }
        self.env.trigger();
        self.delay = self.period();
        if sweep {
            self.shadow = self.freq;
            let p = (self.sweep >> 4) & 7;
            self.sweep_timer = if p == 0 { 8 } else { p };
            self.sweep_on = p != 0 || self.sweep & 7 != 0;
            if self.sweep & 7 != 0 { self.sweep_calc(); }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Wave {
    on: bool,
    /// NR30 (DAC, two banks, the bank played), NR32 (volume).
    ctl: u8,
    vol: u8,
    len: Len,
    freq: u32,
    pos: u32,
    delay: u64,
}

impl Wave {
    fn period(&self) -> u64 { (2048 - self.freq as u64) * 8 }
    fn samples(&self) -> u32 { if self.ctl & 0x20 != 0 { 64 } else { 32 } }
    fn bank(&self) -> u32 { (self.ctl >> 6) as u32 & 1 }
    fn out(&self, ram: &[u8; 32]) -> i32 {
        if !self.on || self.ctl & 0x80 == 0 { return 0; }
        let i = (self.bank() * 32 + self.pos) & 63;
        let b = ram[(i / 2) as usize];
        let nyb = if i & 1 == 0 { b >> 4 } else { b & 15 } as i32;
        let k = if self.vol & 0x80 != 0 { 3 } else { [0, 4, 2, 1][((self.vol >> 5) & 3) as usize] };
        ((nyb * 2 - 15) * 8 * k) >> 2
    }
    fn advance(&mut self, el: u64) {
        let p = self.period();
        let n = steps(&mut self.delay, p, el);
        self.pos = ((self.pos as u64 + n) % self.samples() as u64) as u32;
    }
}

#[derive(Clone, Copy, Default)]
struct Noise {
    on: bool,
    len: Len,
    env: Env,
    reg: u8,
    lfsr: u16,
    delay: u64,
}

impl Noise {
    /// None: a clock shift of 14 or 15 stops the LFSR.
    fn period(&self) -> Option<u64> {
        let s = (self.reg >> 4) as u64;
        if s >= 14 { return None; }
        let r = (self.reg & 7) as u64;
        Some((if r == 0 { 8 } else { 16 * r } << s) * 4)
    }
    fn out(&self) -> i32 {
        if !self.on || !self.env.dac() { return 0; }
        let v = self.env.vol as i32 * 8;
        if self.lfsr & 1 == 0 { v } else { -v }
    }
    fn advance(&mut self, el: u64) {
        let Some(p) = self.period() else { return };
        let mut n = steps(&mut self.delay, p, el);
        let short = self.reg & 8 != 0;
        // the sequence repeats (every 32767 steps, or 127 once the 7-bit mode has filled)
        let rep = if short { 127 } else { 32767 };
        if n > 64 + rep { n = 64 + (n - 64) % rep; }
        let mut l = self.lfsr;
        for _ in 0..n {
            let fb = (l ^ (l >> 1)) & 1;
            l = (l >> 1) | (fb << 14);
            if short { l = (l & !0x40) | (fb << 6); }
        }
        self.lfsr = l;
    }
}

#[derive(Default)]
struct Psg {
    sq: [Square; 2],
    wave: Wave,
    noise: Noise,
    ram: [u8; 32],
    time: u64,
    seq_next: u64,
    seq_step: u32,
}

impl Psg {
    fn run(&mut self, to: u64) {
        while self.time < to {
            let end = to.min(self.seq_next);
            let el = end - self.time;
            self.sq[0].advance(el);
            self.sq[1].advance(el);
            self.wave.advance(el);
            self.noise.advance(el);
            self.time = end;
            if end == self.seq_next {
                self.seq_next += SEQ;
                self.clock_seq();
            }
        }
    }

    fn clock_seq(&mut self) {
        let s = self.seq_step;
        self.seq_step = (s + 1) & 7;
        if s & 1 == 0 {
            let len = |l: &mut Len, on: &mut bool| if l.on && l.left > 0 { l.left -= 1; if l.left == 0 { *on = false; } };
            for c in &mut self.sq { len(&mut c.len, &mut c.on); }
            len(&mut self.wave.len, &mut self.wave.on);
            len(&mut self.noise.len, &mut self.noise.on);
            if s == 2 || s == 6 { self.sq[0].clock_sweep(); }
        }
        if s == 7 {
            for c in &mut self.sq { c.env.clock(); }
            self.noise.env.clock();
        }
    }

    fn status(&self) -> u8 { self.sq[0].on as u8 | (self.sq[1].on as u8) << 1 | (self.wave.on as u8) << 2 | (self.noise.on as u8) << 3 }

    fn write(&mut self, off: u32, v: u8) {
        match off {
            0x60 => self.sq[0].sweep = v & 0x7F,
            0x62 | 0x68 => { let c = &mut self.sq[(off == 0x68) as usize]; c.duty = v >> 6; c.len.left = 64 - (v & 63) as u32; }
            0x63 | 0x69 => { let c = &mut self.sq[(off == 0x69) as usize]; c.env.reg = v; if !c.env.dac() { c.on = false; } }
            0x64 | 0x6C => { let c = &mut self.sq[(off == 0x6C) as usize]; c.freq = (c.freq & 0x700) | v as u32; }
            0x65 | 0x6D => {
                let i = (off == 0x6D) as usize;
                let c = &mut self.sq[i];
                c.freq = (c.freq & 0xFF) | ((v as u32 & 7) << 8);
                c.len.on = v & 0x40 != 0;
                if v & 0x80 != 0 { c.trigger(i == 0); }
            }
            0x70 => { self.wave.ctl = v & 0xE0; if v & 0x80 == 0 { self.wave.on = false; } }
            0x72 => self.wave.len.left = 256 - v as u32,
            0x73 => self.wave.vol = v & 0xE0,
            0x74 => self.wave.freq = (self.wave.freq & 0x700) | v as u32,
            0x75 => {
                let w = &mut self.wave;
                w.freq = (w.freq & 0xFF) | ((v as u32 & 7) << 8);
                w.len.on = v & 0x40 != 0;
                if v & 0x80 != 0 {
                    w.on = w.ctl & 0x80 != 0;
                    if w.len.left == 0 { w.len.left = 256; }
                    w.pos = 0;
                    w.delay = w.period();
                }
            }
            0x78 => self.noise.len.left = 64 - (v & 63) as u32,
            0x79 => { self.noise.env.reg = v; if !self.noise.env.dac() { self.noise.on = false; } }
            0x7C => self.noise.reg = v,
            0x7D => {
                let n = &mut self.noise;
                n.len.on = v & 0x40 != 0;
                if v & 0x80 != 0 {
                    n.on = n.env.dac();
                    if n.len.left == 0 { n.len.left = 64; }
                    n.env.trigger();
                    n.lfsr = 0x7FFF;
                    n.delay = n.period().unwrap_or(0);
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Fifo {
    buf: [i8; 32],
    read: usize,
    len: usize,
    /// The sample playing (the last one taken).
    latch: i8,
}

impl Fifo {
    fn push(&mut self, v: u8) {
        if self.len < 32 {
            self.buf[(self.read + self.len) & 31] = v as i8;
            self.len += 1;
        }
    }
    fn pop(&mut self) {
        if self.len > 0 {
            self.latch = self.buf[self.read];
            self.read = (self.read + 1) & 31;
            self.len -= 1;
        }
    }
}

pub struct Audio {
    psg: Psg,
    fifo: [Fifo; 2],
    /// $60-$A7 as written.
    regs: [u8; 0x48],
    pub next_tick: u64,
    last_tick: u64,
    /// The mixer's output now (10-bit units less the bias), left / right.
    held: [i32; 2],
    acc: [i64; 2],
    pos: u64,
    /// 48 kHz stereo frames made and not yet taken.
    pub out: Vec<f32>,
}

impl Audio {
    pub fn new() -> Audio {
        let mut a = Audio { psg: Psg::default(), fifo: [Fifo::default(); 2], regs: [0; 0x48], next_tick: 512, last_tick: 0, held: [0; 2], acc: [0; 2], pos: 0, out: Vec::new() };
        // the bias the BIOS leaves set
        a.regs[0x29] = 0x02;
        a
    }

    fn reg16(&self, off: u32) -> u16 { let i = (off - 0x60) as usize; u16::from_le_bytes([self.regs[i], self.regs[i + 1]]) }
    fn master(&self) -> bool { self.regs[0x24] & 0x80 != 0 }

    /// The timer (0 or 1) whose overflows clock FIFO `f`.
    pub fn timer_of(&self, f: usize) -> usize { ((self.reg16(0x82) >> (10 + 4 * f)) & 1) as usize }

    /// A timer overflow takes FIFO `f`'s next sample; true when it then wants its DMA (16 bytes or fewer left).
    pub fn pop(&mut self, f: usize) -> bool {
        if !self.master() { return false; }
        self.fifo[f].pop();
        self.fifo[f].len <= 16
    }

    pub fn read16(&mut self, now: u64, off: u32) -> u16 {
        if self.master() { self.psg.run(now); }
        let raw = if off < 0x8A { self.reg16(off) } else { 0 };
        match off {
            0x60 => raw & 0x7F,
            0x62 | 0x68 => raw & 0xFFC0,
            0x64 | 0x6C | 0x74 => raw & 0x4000,
            0x70 => raw & 0xE0,
            0x72 => raw & 0xE000,
            0x78 => raw & 0xFF00,
            0x7C => raw & 0x40FF,
            0x80 => raw & 0xFF77,
            0x82 => raw & 0x770F,
            0x84 => (raw & 0x80) | self.psg.status() as u16,
            0x88 => raw & 0xC3FE,
            0x90..=0x9F => {
                let b = ((self.psg.wave.bank() ^ 1) * 16 + (off - 0x90)) as usize;
                u16::from_le_bytes([self.psg.ram[b], self.psg.ram[b + 1]])
            }
            _ => 0,
        }
    }

    pub fn write8(&mut self, now: u64, off: u32, v: u8) {
        let on = self.master();
        if on { self.psg.run(now); }
        match off {
            // the Game Boy channels and SOUNDCNT_L take writes only while sound is on
            0x60..=0x81 => if on {
                self.regs[(off - 0x60) as usize] = v;
                self.psg.write(off, v);
            },
            0x83 => {
                for f in 0..2 {
                    if v & (0x08 << (4 * f)) != 0 { self.fifo[f].len = 0; self.fifo[f].read = 0; }
                }
                self.regs[0x23] = v & 0x77;
            }
            0x84 => {
                self.regs[0x24] = v & 0x80;
                if !on && v & 0x80 != 0 {
                    self.psg.time = now;
                    self.psg.seq_next = now + SEQ;
                    self.psg.seq_step = 0;
                } else if on && v & 0x80 == 0 {
                    self.clear_psg();
                }
            }
            0x90..=0x9F => { let b = ((self.psg.wave.bank() ^ 1) * 16 + (off - 0x90)) as usize; self.psg.ram[b] = v; }
            0xA0..=0xA3 => self.fifo[0].push(v),
            0xA4..=0xA7 => self.fifo[1].push(v),
            _ => if off < 0x8A { self.regs[(off - 0x60) as usize] = v; },
        }
    }

    /// Sound off: the Game Boy channels and their registers cleared.
    fn clear_psg(&mut self) {
        let ram = self.psg.ram;
        let (time, seq_next) = (self.psg.time, self.psg.seq_next);
        self.psg = Psg { ram, time, seq_next, ..Psg::default() };
        self.regs[..0x22].fill(0);
    }

    /// RegisterRamReset's sound part: every register but the bias cleared, the FIFOs emptied.
    pub fn reset_regs(&mut self, now: u64) {
        self.psg.run(now);
        self.clear_psg();
        self.regs[0x22..0x28].fill(0);
        self.fifo = [Fifo::default(); 2];
    }

    /// Averages the held output over `cycles` into 48 kHz frames.
    fn integrate(&mut self, cycles: u64) {
        let mut units = cycles * UNITS_PER_CYCLE;
        while units > 0 {
            let take = units.min(UNITS_PER_FRAME - self.pos);
            self.acc[0] += self.held[0] as i64 * take as i64;
            self.acc[1] += self.held[1] as i64 * take as i64;
            self.pos += take;
            units -= take;
            if self.pos == UNITS_PER_FRAME {
                const SCALE: f64 = 1.0 / (UNITS_PER_FRAME as f64 * 512.0);
                self.out.push((self.acc[0] as f64 * SCALE) as f32);
                self.out.push((self.acc[1] as f64 * SCALE) as f32);
                self.acc = [0; 2];
                self.pos = 0;
            }
        }
    }

    /// A mixer step at `at`: what was held since the last one is output, the next value is sampled.
    pub fn tick(&mut self, at: u64) {
        self.integrate(at - self.last_tick);
        self.last_tick = at;
        let bias = self.reg16(0x88);
        self.next_tick = at + (512 >> (bias >> 14));
        if !self.master() {
            self.held = [0; 2];
            return;
        }
        self.psg.run(at);
        let o = [self.psg.sq[0].out(), self.psg.sq[1].out(), self.psg.wave.out(&self.psg.ram), self.psg.noise.out()];
        let (vol, en) = (self.regs[0x20], self.regs[0x21]);
        let (mut l, mut r) = (0, 0);
        for (i, &x) in o.iter().enumerate() {
            if en >> (4 + i) & 1 != 0 { l += x; }
            if en >> i & 1 != 0 { r += x; }
        }
        let h = self.reg16(0x82);
        let ratio = [1, 2, 4, 0][(h & 3) as usize];
        l = (l * ratio * (((vol >> 4) & 7) as i32 + 1)) >> 5;
        r = (r * ratio * ((vol & 7) as i32 + 1)) >> 5;
        for f in 0..2 {
            let s = self.fifo[f].latch as i32 * if h & (4 << f) != 0 { 4 } else { 2 };
            if h & (0x200 << (4 * f)) != 0 { l += s; }
            if h & (0x100 << (4 * f)) != 0 { r += s; }
        }
        let level = (bias & 0x3FE) as i32;
        let drop = !((2 << (bias >> 14)) - 1);
        self.held = [((l + level).clamp(0, 0x3FF) & drop) - level, ((r + level).clamp(0, 0x3FF) & drop) - level];
    }

    /// SoundBias (BIOS): the bias level to $200 or 0, the resolution kept.
    pub fn set_bias_level(&mut self, up: bool) {
        let b = (self.reg16(0x88) & 0xC000) | if up { 0x200 } else { 0 };
        self.regs[0x28..0x2A].copy_from_slice(&b.to_le_bytes());
    }
}
