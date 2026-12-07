//! The SPU: 512 KB of sound RAM, 24 voices playing 4-bit ADPCM (16-byte blocks of 28 samples, five prediction
//! filters, loop flags) at their own pitch with 4-point Gaussian interpolation, an ADSR envelope each, volume sweeps,
//! the noise generator, pitch modulation by the previous voice, and the reverb unit (the full register set: same-side
//! and cross reflections, four combs, two all-pass stages, working in a ring of sound RAM at 22.05 kHz). One `tick` is
//! one 44.1 kHz stereo sample. CD audio input is silent (rips have no disc), and the capture buffers get what the
//! hardware writes there (silence for CD, voices 1 and 3) since some drivers time themselves by them.
//!
//! The voice, envelope and reverb maths follow the hardware as documented by nocash's psx-spx and as Mednafen and
//! DuckStation implement it. Two parts are this module's own, not copies of the hardware's tables (which aren't
//! available here): the Gaussian interpolation table (a 4-tap Gaussian kernel normalized per phase, the same shape and
//! gain as the original) and the reverb's 22.05 kHz resampling filters (39-tap Blackman half-band). Both affect only
//! fine detail of the sound.
use std::sync::OnceLock;

pub const RAM_BYTES: usize = 0x8_0000;

/// The interpolation table: entry n weighs a sample (511.5 − n) / 256 samples from the point played.
fn gauss() -> &'static [i32; 512] {
    static T: OnceLock<[i32; 512]> = OnceLock::new();
    T.get_or_init(|| {
        // spread chosen so the middle tap weighs as on the hardware (~0.7 at phase 0, ~0.15 each neighbour)
        let k = |n: usize| (-((511.5 - n as f64) / 256.0).powi(2) / (2.0 * 0.324)).exp();
        let mut t = [0i32; 512];
        for (n, v) in t.iter_mut().enumerate() {
            let p = n & 0xFF;
            let sum = k(0xFF - p) + k(0x1FF - p) + k(0x100 + p) + k(p);
            *v = (k(n) * 32767.0 / sum).round() as i32;
        }
        t
    })
}

/// The reverb's half-band filter: its odd taps (1, 3, … 19) in Q15; the middle tap is ½.
fn halfband() -> &'static [i32; 10] {
    static T: OnceLock<[i32; 10]> = OnceLock::new();
    T.get_or_init(|| {
        let mut h = [0f64; 10];
        for (i, v) in h.iter_mut().enumerate() {
            let j = (2 * i + 1) as f64;
            let w = 0.42 + 0.5 * (std::f64::consts::PI * j / 20.0).cos() + 0.08 * (2.0 * std::f64::consts::PI * j / 20.0).cos();
            *v = (std::f64::consts::PI * j / 2.0).sin() / (std::f64::consts::PI * j) * w;
        }
        // one side's odd taps sum to ¼, so DC passes at unity
        let s: f64 = h.iter().sum();
        let mut t = [0i32; 10];
        for (o, v) in t.iter_mut().zip(h) { *o = (v * 0.25 / s * 32768.0).round() as i32; }
        t
    })
}

#[inline(always)]
fn clamp16(v: i32) -> i32 { v.clamp(-0x8000, 0x7FFF) }

/// An envelope stepper (ADSR phases and volume sweeps): `rate` is shift × 4 + step.
#[derive(Clone, Copy, Default)]
struct Env {
    counter: u32,
    inc: u32,
    step: i32,
    rate: u8,
    dec: bool,
    exp: bool,
}

impl Env {
    fn new(rate: u8, mask: u8, dec: bool, exp: bool) -> Env {
        let mut step = if dec { -8 + (rate & 3) as i32 } else { 7 - (rate & 3) as i32 };
        let mut inc = 0x8000u32;
        if rate < 44 { step <<= 11 - (rate >> 2) } else if rate >= 48 { inc >>= (rate >> 2) - 11 }
        // the slowest rate stands still
        if rate & mask == mask { inc = 0; }
        Env { counter: 0, inc, step, rate, dec, exp }
    }
    #[inline(always)]
    fn tick(&mut self, level: i32) -> i32 {
        let (mut inc, mut step) = (self.inc, self.step);
        if self.exp {
            if self.dec {
                step = (step * level) >> 15;
            } else if level >= 0x6000 {
                // exponential increase: four times slower above 6000h
                if self.rate < 40 {
                    step >>= 2;
                } else if self.rate >= 44 {
                    inc >>= 2;
                } else {
                    step >>= 1;
                    inc >>= 1;
                }
            }
        }
        self.counter += inc;
        if self.counter & 0x8000 == 0 { return level; }
        self.counter = 0;
        (level + step).clamp(0, 0x7FFF)
    }
}

/// A volume register: fixed, or sweeping (the level then moves by an envelope; "phase" inverts it).
#[derive(Clone, Copy, Default)]
struct Vol {
    level: i32,
    sweep: Option<Env>,
    invert: bool,
}

impl Vol {
    fn set(&mut self, v: u16) {
        if v & 0x8000 == 0 {
            self.level = (v << 1) as i16 as i32;
            self.sweep = None;
        } else {
            self.sweep = Some(Env::new((v & 0x7F) as u8, 0x7F, v & 0x2000 != 0, v & 0x4000 != 0));
            self.invert = v & 0x1000 != 0;
            self.level = self.level.abs().min(0x7FFF);
        }
    }
    #[inline(always)]
    fn get(&self) -> i32 { if self.sweep.is_some() && self.invert { -self.level } else { self.level } }
    #[inline(always)]
    fn tick(&mut self) {
        if let Some(e) = &mut self.sweep { self.level = e.tick(self.level); }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum Phase {
    #[default]
    Off,
    Attack,
    Decay,
    Sustain,
    Release,
}

#[derive(Clone, Copy, Default)]
pub struct Voice {
    vol: [Vol; 2],
    pitch: u16,
    start: u16,
    repeat: u16,
    /// ADSR registers (low half: attack, decay, sustain level; high half: sustain, release)
    adsr: u32,
    pub level: i32,
    pub phase: Phase,
    env: Env,
    target: i32,
    /// the block being played (byte address), the pitch counter (sample in bits 12+, Gaussian phase in bits 4–11)
    addr: u32,
    counter: u32,
    decoded: bool,
    /// the repeat address was written while playing, so the block's loop-start flag doesn't move it
    ignore_loop: bool,
    flags: u8,
    /// the last three samples of the previous block, then this block's 28
    buf: [i16; 31],
    hist: [i32; 2],
    /// the last output after the envelope, before volume (pitch modulation and capture use it)
    out: i32,
}

impl Voice {
    fn set_phase(&mut self, p: Phase) {
        self.phase = p;
        let (lo, hi) = (self.adsr & 0xFFFF, self.adsr >> 16);
        match p {
            Phase::Off => {
                self.env = Env::default();
                self.target = 0;
            }
            Phase::Attack => {
                self.target = 0x7FFF;
                self.env = Env::new(((lo >> 8) & 0x7F) as u8, 0x7F, false, lo & 0x8000 != 0);
            }
            Phase::Decay => {
                self.target = (((lo & 0xF) + 1) * 0x800).min(0x7FFF) as i32;
                self.env = Env::new((((lo >> 4) & 0xF) << 2) as u8, 0x1F << 2, true, true);
            }
            Phase::Sustain => {
                self.target = 0;
                self.env = Env::new(((hi >> 6) & 0x7F) as u8, 0x7F, hi & 0x4000 != 0, hi & 0x8000 != 0);
            }
            Phase::Release => {
                self.target = 0;
                self.env = Env::new(((hi & 0x1F) << 2) as u8, 0x1F << 2, true, hi & 0x20 != 0);
            }
        }
    }

    #[inline(always)]
    fn tick_adsr(&mut self) {
        self.level = self.env.tick(self.level);
        if self.phase != Phase::Sustain {
            let reached = if self.env.dec { self.level <= self.target } else { self.level >= self.target };
            if reached {
                let next = match self.phase {
                    Phase::Attack => Phase::Decay,
                    Phase::Decay => Phase::Sustain,
                    _ => Phase::Off,
                };
                self.set_phase(next);
            }
        }
    }

    fn key_on(&mut self) {
        self.addr = (self.start as u32 * 8) & 0x7FFF0;
        self.counter = 0;
        self.level = 0;
        self.hist = [0; 2];
        self.buf = [0; 31];
        self.decoded = false;
        self.ignore_loop = false;
        self.set_phase(Phase::Attack);
    }

    /// Decodes the ADPCM block at `addr`.
    fn decode(&mut self, ram: &[u8]) {
        const POS: [i32; 5] = [0, 60, 115, 98, 122];
        const NEG: [i32; 5] = [0, 0, -52, -55, -60];
        let a = (self.addr & 0x7FFF0) as usize;
        let hdr = ram[a];
        self.flags = ram[a + 1];
        let shift = match hdr & 0xF { s @ 0..=12 => s, _ => 9 };
        let f = ((hdr >> 4) & 7).min(4) as usize;
        self.buf.copy_within(28..31, 0);
        let [mut h0, mut h1] = self.hist;
        for i in 0..28 {
            let nib = (ram[a + 2 + i / 2] >> ((i & 1) * 4)) & 0xF;
            let mut s = (((nib as u16) << 12) as i16 as i32) >> shift;
            s += (h0 * POS[f] + h1 * NEG[f]) >> 6;
            let s = clamp16(s);
            h1 = h0;
            h0 = s;
            self.buf[3 + i] = s as i16;
        }
        self.hist = [h0, h1];
    }

    #[inline(always)]
    fn interpolate(&self) -> i32 {
        let g = gauss();
        let i = ((self.counter >> 12) as usize).min(27);
        let p = ((self.counter >> 4) & 0xFF) as usize;
        let b = &self.buf;
        (g[0xFF - p] * b[i] as i32 + g[0x1FF - p] * b[i + 1] as i32 + g[0x100 + p] * b[i + 2] as i32 + g[p] * b[i + 3] as i32) >> 15
    }
}

#[derive(Clone)]
pub struct Spu {
    pub ram: Vec<u8>,
    regs: Vec<u16>,
    pub voices: [Voice; 24],
    main: [Vol; 2],
    pub cnt: u16,
    irq_addr: u32,
    /// the SPU's interrupt flag (SPUSTAT bit 6), and a new interrupt for the CPU side to collect
    irq_flag: bool,
    pub irq: bool,
    taddr: u32,
    pub endx: u32,
    pmon: u32,
    non: u32,
    eon: u32,
    noise: u16,
    noise_timer: i32,
    capture: u32,
    // reverb: registers (dAPF1 … vRIN), the work area's start and the current address (halfwords)
    rev: [u16; 32],
    rbase: u32,
    rcur: u32,
    /// the reverb's input history (44.1 kHz), its outputs (22.05 kHz), positions, and which half of the pair this is
    rin: [[i32; 2]; 64],
    rout: [[i32; 2]; 32],
    rin_pos: usize,
    rout_pos: usize,
    odd: bool,
}

impl Spu {
    pub fn new() -> Spu {
        Spu {
            ram: vec![0; RAM_BYTES],
            regs: vec![0; 0x200],
            voices: [Voice::default(); 24],
            main: [Vol::default(); 2],
            cnt: 0,
            irq_addr: 0,
            irq_flag: false,
            irq: false,
            taddr: 0,
            endx: 0,
            pmon: 0,
            non: 0,
            eon: 0,
            noise: 0,
            noise_timer: 0,
            capture: 0,
            rev: [0; 32],
            rbase: 0,
            rcur: 0,
            rin: [[0; 2]; 64],
            rout: [[0; 2]; 32],
            rin_pos: 0,
            rout_pos: 0,
            odd: false,
        }
    }

    /// The interrupt when sound RAM bytes [a, a + len) hold the IRQ address.
    #[inline(always)]
    fn touch(&mut self, a: u32, len: u32) {
        if self.cnt & 0x40 != 0 && !self.irq_flag && self.irq_addr.wrapping_sub(a) < len {
            self.irq_flag = true;
            self.irq = true;
        }
    }

    fn ram16(&self, h: u32) -> i32 {
        let i = ((h & 0x3FFFF) * 2) as usize;
        i16::from_le_bytes([self.ram[i], self.ram[i + 1]]) as i32
    }
    fn set_ram16(&mut self, h: u32, v: i32) {
        let i = ((h & 0x3FFFF) * 2) as usize;
        self.ram[i..i + 2].copy_from_slice(&(v as i16).to_le_bytes());
    }

    /// A transfer halfword into sound RAM (DMA or the FIFO register).
    pub fn dma_write(&mut self, v: u16) {
        let a = self.taddr & 0x7FFFE;
        self.ram[a as usize..a as usize + 2].copy_from_slice(&v.to_le_bytes());
        self.touch(a, 2);
        self.taddr = (a + 2) & 0x7FFFF;
    }
    pub fn dma_read(&mut self) -> u16 {
        let a = self.taddr & 0x7FFFE;
        let v = u16::from_le_bytes([self.ram[a as usize], self.ram[a as usize + 1]]);
        self.touch(a, 2);
        self.taddr = (a + 2) & 0x7FFFF;
        v
    }

    /// Reads the register at byte offset `o` (from 1F801C00h, even).
    pub fn read(&self, o: usize) -> u16 {
        match o {
            0..=0x17F if o & 0xF == 0xC => self.voices[o >> 4].level as u16,
            0x19C => self.endx as u16,
            0x19E => (self.endx >> 16) as u16,
            0x1AE => (self.cnt & 0x3F) | (self.irq_flag as u16) << 6 | ((self.cnt >> 5) & 1) << 7 | ((self.capture >= 0x100) as u16) << 11,
            0x1B8 => self.main[0].level as u16,
            0x1BA => self.main[1].level as u16,
            0x200..=0x25F => self.voices[(o - 0x200) >> 2].vol[(o >> 1) & 1].level as u16,
            _ => self.regs[(o >> 1) & 0x1FF],
        }
    }

    /// Writes the register at byte offset `o`.
    pub fn write(&mut self, o: usize, v: u16) {
        self.regs[(o >> 1) & 0x1FF] = v;
        match o {
            0..=0x17F => {
                let vo = &mut self.voices[o >> 4];
                match o & 0xF {
                    0x0 => vo.vol[0].set(v),
                    0x2 => vo.vol[1].set(v),
                    0x4 => vo.pitch = v,
                    0x6 => vo.start = v,
                    0x8 | 0xA => {
                        vo.adsr = if o & 2 == 0 { (vo.adsr & 0xFFFF_0000) | v as u32 } else { (vo.adsr & 0xFFFF) | (v as u32) << 16 };
                        if vo.phase != Phase::Off { vo.set_phase(vo.phase); }
                    }
                    0xC => vo.level = (v as i16 as i32).max(0),
                    _ => {
                        vo.repeat = v;
                        vo.ignore_loop |= vo.phase != Phase::Off;
                    }
                }
            }
            0x180 => self.main[0].set(v),
            0x182 => self.main[1].set(v),
            0x188 | 0x18A => {
                let bits = (v as u32) << if o == 0x18A { 16 } else { 0 };
                for i in 0..24 {
                    if bits & (1 << i) != 0 {
                        self.voices[i].key_on();
                        self.endx &= !(1 << i);
                    }
                }
            }
            0x18C | 0x18E => {
                let bits = (v as u32) << if o == 0x18E { 16 } else { 0 };
                for i in 0..24 {
                    if bits & (1 << i) != 0 && self.voices[i].phase != Phase::Off { self.voices[i].set_phase(Phase::Release); }
                }
            }
            0x190 | 0x192 => self.pmon = self.pair(0x190),
            0x194 | 0x196 => self.non = self.pair(0x194),
            0x198 | 0x19A => self.eon = self.pair(0x198),
            0x1A2 => {
                self.rbase = v as u32 * 4;
                self.rcur = self.rbase;
            }
            0x1A4 => self.irq_addr = v as u32 * 8,
            0x1A6 => self.taddr = v as u32 * 8,
            0x1A8 => self.dma_write(v),
            0x1AA => {
                self.cnt = v;
                if v & 0x40 == 0 { self.irq_flag = false; }
            }
            0x1C0..=0x1FF => self.rev[(o - 0x1C0) >> 1] = v,
            _ => {}
        }
    }

    fn pair(&self, o: usize) -> u32 { (self.regs[o >> 1] as u32 | (self.regs[(o >> 1) + 1] as u32) << 16) & 0xFF_FFFF }

    fn noise_tick(&mut self) {
        let step = ((self.cnt >> 8) & 3) as i32 + 4;
        let shift = (self.cnt >> 10) & 0xF;
        self.noise_timer -= step;
        let n = self.noise;
        let parity = ((n >> 15) ^ (n >> 12) ^ (n >> 11) ^ (n >> 10) ^ 1) & 1;
        if self.noise_timer < 0 {
            self.noise = (n << 1) | parity;
            self.noise_timer += 0x20000 >> shift;
            if self.noise_timer < 0 { self.noise_timer += 0x20000 >> shift; }
        }
    }

    /// One voice's next sample: (left, right) after its volume.
    #[inline(always)]
    fn voice(&mut self, v: usize, prev_out: i32) -> (i32, i32) {
        if self.voices[v].phase == Phase::Off && self.cnt & 0x40 == 0 {
            self.voices[v].out = 0;
            return (0, 0);
        }
        if !self.voices[v].decoded {
            let a = self.voices[v].addr & 0x7FFF0;
            self.touch(a, 16);
            let vo = &mut self.voices[v];
            vo.decode(&self.ram);
            vo.decoded = true;
            if vo.flags & 4 != 0 && !vo.ignore_loop { vo.repeat = (a / 8) as u16; }
        }
        let noise = self.non & (1 << v) != 0;
        let pmod = v > 0 && self.pmon & (1 << v) != 0;
        let vo = &mut self.voices[v];
        let s = if noise { self.noise as i16 as i32 } else { vo.interpolate() };
        let s = (s * vo.level) >> 15;
        vo.out = s;
        if vo.phase != Phase::Off { vo.tick_adsr(); }
        let mut step = vo.pitch as u32;
        if pmod {
            let f = (clamp16(prev_out) + 0x8000) as i32;
            step = ((((step as i16 as i32) * f) >> 15) as u32) & 0xFFFF;
        }
        vo.counter += step.min(0x4000);
        if vo.counter >> 12 >= 28 {
            vo.counter -= 28 << 12;
            vo.decoded = false;
            if vo.flags & 1 != 0 {
                // loop end: on to the repeat address, the voice marked ended, and muted unless it repeats
                self.endx |= 1 << v;
                vo.addr = (vo.repeat as u32 * 8) & 0x7FFF0;
                if vo.flags & 2 == 0 && !noise {
                    vo.phase = Phase::Off;
                    vo.env = Env::default();
                    vo.level = 0;
                }
            } else {
                vo.addr = (vo.addr + 16) & 0x7FFF0;
            }
        }
        let out = ((s * vo.vol[0].get()) >> 15, (s * vo.vol[1].get()) >> 15);
        vo.vol[0].tick();
        vo.vol[1].tick();
        out
    }

    /// The next 44.1 kHz stereo sample.
    pub fn tick(&mut self) -> (i16, i16) {
        if self.cnt & 0x8000 == 0 { return (0, 0); }
        self.noise_tick();
        let (mut l, mut r, mut rl, mut rr) = (0i32, 0i32, 0i32, 0i32);
        let mut prev = 0;
        for v in 0..24 {
            let (a, b) = self.voice(v, prev);
            prev = self.voices[v].out;
            l += a;
            r += b;
            if self.eon & (1 << v) != 0 {
                rl += a;
                rr += b;
            }
        }
        if self.cnt & 0x4000 == 0 {
            l = 0;
            r = 0;
        }
        let (ol, or) = self.reverb(clamp16(rl), clamp16(rr));
        let out_l = (clamp16(l + ol) * self.main[0].get()) >> 15;
        let out_r = (clamp16(r + or) * self.main[1].get()) >> 15;
        self.main[0].tick();
        self.main[1].tick();
        // the capture buffers: CD left / right (silent), voice 1, voice 3
        let c = self.capture;
        let (v1, v3) = (clamp16(self.voices[1].out), clamp16(self.voices[3].out));
        for (k, s) in [0, 0, v1, v3].into_iter().enumerate() {
            let h = k as u32 * 0x200 + c;
            self.set_ram16(h, s);
            self.touch(h * 2, 2);
        }
        self.capture = (c + 1) & 0x1FF;
        (clamp16(out_l) as i16, clamp16(out_r) as i16)
    }

    /// The reverb's sound-RAM address (halfwords) `off` halfwords from the current one, wrapped in the work area.
    #[inline(always)]
    fn raddr(&self, off: i64) -> u32 {
        let size = (0x40000 - self.rbase as i64).max(1);
        ((self.rcur as i64 - self.rbase as i64 + off).rem_euclid(size) + self.rbase as i64) as u32
    }

    /// Resamples to 22.05 kHz, runs the reverb there, and back to 44.1 kHz: this sample's reverb output.
    fn reverb(&mut self, inl: i32, inr: i32) -> (i32, i32) {
        let h = halfband();
        self.rin_pos = (self.rin_pos + 1) & 63;
        self.rin[self.rin_pos] = [inl, inr];
        self.odd = !self.odd;
        if self.cnt & 0x80 == 0 && self.regs[0x184 >> 1] == 0 && self.regs[0x186 >> 1] == 0 {
            // off and silent (most drivers until they set it up): the work area still moves on, the outputs are 0
            if self.odd {
                self.rout_pos = (self.rout_pos + 1) & 31;
                self.rout[self.rout_pos] = [0; 2];
                self.rcur = if self.rcur + 1 >= 0x40000 { self.rbase } else { (self.rcur + 1).max(self.rbase) };
            }
            return (0, 0);
        }
        if self.odd {
            // the decimated input centred 19 samples back
            let at = |k: usize| self.rin[(self.rin_pos + 64 - k) & 63];
            let mut acc = [0i32; 2];
            for c in 0..2 {
                let mut s = at(19)[c] << 14;
                for (i, &t) in h.iter().enumerate() { s += t * (at(18 - 2 * i)[c] + at(20 + 2 * i)[c]); }
                acc[c] = clamp16(s >> 15);
            }
            let out = self.reverb_core(acc[0], acc[1]);
            self.rout_pos = (self.rout_pos + 1) & 31;
            self.rout[self.rout_pos] = out;
        }
        let y = |k: usize| self.rout[(self.rout_pos + 32 - k) & 31];
        let mut o = [0i32; 2];
        for (c, v) in o.iter_mut().enumerate() {
            *v = if self.odd {
                y(10)[c]
            } else {
                // between two outputs: both sides' odd taps, doubled for the zeros stuffed between
                let mut s = 0;
                for (i, &t) in h.iter().enumerate() { s += t * (y(10 + i)[c] + y(9 - i)[c]); }
                clamp16(s >> 14)
            };
        }
        (o[0], o[1])
    }

    /// One 22.05 kHz step of the reverb (psx-spx's description of the hardware), then the work area moves on.
    fn reverb_core(&mut self, inl: i32, inr: i32) -> [i32; 2] {
        let r = self.rev;
        let vol = |i: usize| r[i] as i16 as i32;
        let off = |i: usize| r[i] as i64 * 4;
        let rd = |s: &Spu, a: i64| s.ram16(s.raddr(a));
        let (apf1, apf2) = (off(0), off(1));
        let (iir, wall) = (vol(2), vol(7));
        let lin = (inl * vol(30)) >> 15;
        let rin = (inr * vol(31)) >> 15;
        if self.cnt & 0x80 != 0 {
            // same side (L→L, R→R) and the other side (R→L, L→R) reflections
            for (m, d, x) in [(10, 16, lin), (11, 17, rin), (18, 25, lin), (19, 24, rin)] {
                let prev = rd(self, off(m) - 1);
                let v = ((((x + ((rd(self, off(d)) * wall) >> 15) - prev) * iir) >> 15) + prev).clamp(-0x8000, 0x7FFF);
                let a = self.raddr(off(m));
                self.set_ram16(a, v);
            }
        }
        let mut out = [0i32; 2];
        for (c, o) in out.iter_mut().enumerate() {
            // the combs, then two all-pass stages
            let comb = |k: usize, m: usize| vol(k) as i64 * rd(self, off(m + c)) as i64;
            let mut s = clamp16(((comb(3, 12) + comb(4, 14) + comb(5, 20) + comb(6, 22)) >> 15) as i32);
            for (m, d, g) in [(26 + c, apf1, vol(8)), (28 + c, apf2, vol(9))] {
                let back = rd(self, off(m) - d);
                s = clamp16(s - ((g * back) >> 15));
                if self.cnt & 0x80 != 0 {
                    let a = self.raddr(off(m));
                    self.set_ram16(a, s);
                }
                s = clamp16(((s * g) >> 15) + back);
            }
            *o = (s * self.regs[(0x184 >> 1) + c] as i16 as i32) >> 15;
        }
        self.rcur = if self.rcur + 1 >= 0x40000 { self.rbase } else { (self.rcur + 1).max(self.rbase) };
        out
    }
}
