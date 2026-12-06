//! The 2A03 APU: two pulses (envelope, sweep, length counter), triangle (linear counter), noise (15-bit LFSR, both
//! modes), DMC (sample fetches from CPU memory, loop, IRQ flag) and the frame sequencer (4- and 5-step, frame IRQ
//! flag), mixed through the hardware's nonlinear DACs:
//!   pulse = 95.88 / (8128 / (p1 + p2) + 100),  tnd = 159.79 / (1 / (t/8227 + n/12241 + d/22638) + 100).
//! Event-driven: every channel knows the clock of its next timer tick, so time advances from event to event and a
//! band-limited step goes out whenever the mixed level changes. The triangle stops at ultrasonic periods (< 2), as
//! most players do, instead of buzzing at 30+ kHz.
use super::blip::Blip;

const NEVER: u64 = u64::MAX;

const LENGTHS: [u8; 32] = [
    10, 254, 20, 2, 40, 4, 80, 6, 160, 8, 60, 10, 14, 12, 26, 14, 12, 16, 24, 18, 48, 20, 96, 22, 192, 24, 72, 26, 16, 28, 32, 30,
];
/// The duty waveforms in time order from the sequencer's reset (by a $4003 write).
const DUTY: [[u8; 8]; 4] = [[0, 1, 0, 0, 0, 0, 0, 0], [0, 1, 1, 0, 0, 0, 0, 0], [0, 1, 1, 1, 1, 0, 0, 0], [1, 0, 0, 1, 1, 1, 1, 1]];
const TRIANGLE: [u8; 32] = [15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
const NOISE_NTSC: [u16; 16] = [4, 8, 16, 32, 64, 96, 128, 160, 202, 254, 380, 508, 762, 1016, 2034, 4068];
const NOISE_PAL: [u16; 16] = [4, 8, 14, 30, 60, 88, 118, 148, 188, 236, 354, 472, 708, 944, 1890, 3778];
const DMC_NTSC: [u16; 16] = [428, 380, 340, 320, 286, 254, 226, 214, 190, 160, 142, 128, 106, 84, 72, 54];
const DMC_PAL: [u16; 16] = [398, 354, 316, 298, 276, 236, 210, 198, 176, 148, 132, 118, 98, 78, 66, 50];

/// The level of one APU pulse at volume 15 through the pulse DAC: the unit the expansion chips are scaled by.
pub const PULSE15: f32 = 0.149_382;

pub fn pulse_dac(n: u8) -> f32 { if n == 0 { 0.0 } else { 95.88 / (8128.0 / n as f32 + 100.0) } }
fn tnd_dac(t: u8, n: u8, d: u8) -> f32 {
    if t | n | d == 0 { return 0.0; }
    159.79 / (1.0 / (t as f32 / 8227.0 + n as f32 / 12241.0 + d as f32 / 22638.0) + 100.0)
}

#[derive(Default, Clone)]
pub struct Envelope {
    pub start: bool,
    pub div: u8,
    pub decay: u8,
    pub period: u8,
    pub constant: bool,
    pub looping: bool,
}

impl Envelope {
    pub fn clock(&mut self) {
        if self.start {
            self.start = false;
            self.decay = 15;
            self.div = self.period;
        } else if self.div == 0 {
            self.div = self.period;
            if self.decay > 0 { self.decay -= 1 } else if self.looping { self.decay = 15 }
        } else {
            self.div -= 1;
        }
    }
    pub fn volume(&self) -> u8 { if self.constant { self.period } else { self.decay } }
    /// $4000 / $4004 / $400C (and MMC5's $5000 / $5004) low six bits.
    pub fn write(&mut self, v: u8) {
        self.looping = v & 0x20 != 0;
        self.constant = v & 0x10 != 0;
        self.period = v & 15;
    }
}

/// A pulse channel; also MMC5's (which has no sweep: `sweep` false never mutes).
#[derive(Default, Clone)]
pub struct Pulse {
    pub second: bool,
    pub has_sweep: bool,
    pub duty: u8,
    pub env: Envelope,
    pub sweep_on: bool,
    pub sweep_period: u8,
    pub sweep_neg: bool,
    pub sweep_shift: u8,
    pub sweep_reload: bool,
    pub sweep_div: u8,
    pub timer: u16,
    pub seq: u8,
    pub len: u8,
    pub enabled: bool,
    /// the next timer tick (kept while asleep)
    pub next: u64,
    /// silent whatever the sequencer does (length 0, muted, volume 0): its ticks are caught up lazily, so an idle
    /// channel with a tiny period doesn't cost an event every two clocks
    pub asleep: bool,
}

impl Pulse {
    /// The next tick the event loop has to stop for.
    pub fn due(&self) -> u64 { if self.asleep { NEVER } else { self.next } }
    /// Brings a sleeping sequencer up to clock `now` (call before anything that may change it or wake it).
    pub fn catch_up(&mut self, now: u64) {
        // the ticks before `now` (one exactly at `now` is the event loop's, after whatever happens at `now`)
        if !self.asleep || self.next >= now { return; }
        let p = self.period();
        let k = (now - 1 - self.next) / p + 1;
        self.next += k * p;
        self.seq = ((self.seq as u64 + k) & 7) as u8;
    }
    pub fn settle(&mut self) { self.asleep = self.len == 0 || self.muted() || self.env.volume() == 0; }
    fn target(&self) -> i32 {
        let change = (self.timer >> self.sweep_shift) as i32;
        if self.sweep_neg { self.timer as i32 - change - if self.second { 0 } else { 1 } } else { self.timer as i32 + change }
    }
    fn muted(&self) -> bool { self.has_sweep && (self.timer < 8 || (!self.sweep_neg && self.target() > 0x7FF)) }
    pub fn level(&self) -> u8 {
        if self.len == 0 || self.muted() || DUTY[self.duty as usize][self.seq as usize] == 0 { 0 } else { self.env.volume() }
    }
    pub fn period(&self) -> u64 { (self.timer as u64 + 1) * 2 }
    pub fn tick(&mut self) {
        self.seq = (self.seq + 1) & 7;
        self.next += self.period();
    }
    pub fn clock_length(&mut self) { if self.len > 0 && !self.env.looping { self.len -= 1; } }
    fn clock_sweep(&mut self) {
        if self.sweep_div == 0 && self.sweep_on && self.sweep_shift > 0 && !self.muted() {
            let t = self.target();
            if (0..=0x7FF).contains(&t) { self.timer = t as u16; }
        }
        if self.sweep_div == 0 || self.sweep_reload {
            self.sweep_div = self.sweep_period;
            self.sweep_reload = false;
        } else {
            self.sweep_div -= 1;
        }
    }
    pub fn write(&mut self, reg: u16, v: u8) {
        match reg & 3 {
            0 => { self.duty = v >> 6; self.env.write(v); }
            1 => {
                self.sweep_on = v & 0x80 != 0;
                self.sweep_period = (v >> 4) & 7;
                self.sweep_neg = v & 8 != 0;
                self.sweep_shift = v & 7;
                self.sweep_reload = true;
            }
            2 => self.timer = (self.timer & 0x700) | v as u16,
            _ => {
                self.timer = (self.timer & 0xFF) | ((v as u16 & 7) << 8);
                if self.enabled { self.len = LENGTHS[(v >> 3) as usize]; }
                self.seq = 0;
                self.env.start = true;
            }
        }
    }
    pub fn set_enabled(&mut self, on: bool) { self.enabled = on; if !on { self.len = 0; } }
}

#[derive(Default)]
struct Triangle {
    control: bool,
    reload_value: u8,
    timer: u16,
    len: u8,
    linear: u8,
    reload: bool,
    seq: u8,
    enabled: bool,
    next: u64,
}

impl Triangle {
    fn running(&self) -> bool { self.len > 0 && self.linear > 0 && self.timer >= 2 }
    /// After anything that may start or stop the sequencer, at clock `now`. A restarted sequencer steps at once (as
    /// in Game_Music_Emu; on hardware its timer kept running, so the first step comes somewhere within a period).
    fn resched(&mut self, now: u64) {
        if !self.running() { self.next = NEVER } else if self.next == NEVER { self.next = now }
    }
}

#[derive(Default)]
struct Noise {
    env: Envelope,
    short: bool,
    period: u16,
    lfsr: u16,
    len: u8,
    enabled: bool,
    /// the next tick (kept even while asleep)
    next: u64,
    /// silent whatever the LFSR does (volume 0 or length 0): its ticks are caught up lazily
    asleep: bool,
}

impl Noise {
    fn level(&self) -> u8 { if self.len == 0 || self.lfsr & 1 != 0 { 0 } else { self.env.volume() } }
    #[inline]
    fn shift(&mut self) {
        let fb = (self.lfsr ^ (self.lfsr >> if self.short { 6 } else { 1 })) & 1;
        self.lfsr = (self.lfsr >> 1) | (fb << 14);
    }
    /// Brings a sleeping LFSR up to clock `now`.
    fn catch_up(&mut self, now: u64) {
        if !self.asleep || self.next >= now { return; }
        let p = self.period as u64;
        let k = (now - 1 - self.next) / p + 1;
        self.next += k * p;
        // the long sequence repeats every 32767 steps; the short ones have shorter cycles (the exact phase of noise
        // that played while muted is inaudible, so a long sleep just keeps a bounded number of steps)
        let steps = if self.short { k % (93 * 31) } else { k % 32767 };
        for _ in 0..steps { self.shift(); }
    }
    fn settle(&mut self) { self.asleep = self.len == 0 || self.env.volume() == 0; }
}

#[derive(Default)]
struct Dmc {
    irq_enabled: bool,
    looping: bool,
    period: u16,
    dac: u8,
    start_addr: u16,
    start_len: u16,
    addr: u16,
    remaining: u16,
    buffer: Option<u8>,
    shift: u8,
    bits: u8,
    silent: bool,
    irq: bool,
    next: u64,
}

impl Dmc {
    fn restart(&mut self) { self.addr = self.start_addr; self.remaining = self.start_len; }
    fn fetch<R: Fn(u16) -> u8>(&mut self, read: &R) {
        if self.buffer.is_some() || self.remaining == 0 { return; }
        self.buffer = Some(read(self.addr));
        self.addr = if self.addr == 0xFFFF { 0x8000 } else { self.addr + 1 };
        self.remaining -= 1;
        if self.remaining == 0 {
            if self.looping { self.restart() } else if self.irq_enabled { self.irq = true }
        }
    }
    fn tick<R: Fn(u16) -> u8>(&mut self, read: &R) {
        if !self.silent {
            if self.shift & 1 != 0 { if self.dac <= 125 { self.dac += 2 } } else if self.dac >= 2 { self.dac -= 2 }
        }
        self.shift >>= 1;
        self.bits -= 1;
        if self.bits == 0 {
            self.bits = 8;
            match self.buffer.take() {
                Some(b) => { self.silent = false; self.shift = b; self.fetch(read); }
                None => self.silent = true,
            }
        }
        self.next += self.period as u64;
    }
}

pub struct Apu {
    pal: bool,
    pulse: [Pulse; 2],
    tri: Triangle,
    noise: Noise,
    dmc: Dmc,
    five_step: bool,
    irq_inhibit: bool,
    frame_irq: bool,
    fc_base: u64,
    fc_step: usize,
    fc_next: u64,
    /// everything is emulated up to this clock
    time: u64,
    level: f32,
    gain: f32,
}

/// Frame-sequencer events: (clock from the sequence start, quarter, half, irq); then the sequence length.
const SEQ4_NTSC: ([(u64, bool, bool, bool); 4], u64) = ([(7457, true, false, false), (14913, true, true, false), (22371, true, false, false), (29829, true, true, true)], 29830);
const SEQ5_NTSC: ([(u64, bool, bool, bool); 5], u64) = ([(7457, true, false, false), (14913, true, true, false), (22371, true, false, false), (29829, false, false, false), (37281, true, true, false)], 37282);
const SEQ4_PAL: ([(u64, bool, bool, bool); 4], u64) = ([(8313, true, false, false), (16627, true, true, false), (24939, true, false, false), (33253, true, true, true)], 33254);
const SEQ5_PAL: ([(u64, bool, bool, bool); 5], u64) = ([(8313, true, false, false), (16627, true, true, false), (24939, true, false, false), (33253, false, false, false), (41565, true, true, false)], 41566);

impl Apu {
    pub fn new(pal: bool, gain: f32) -> Apu {
        let mut a = Apu {
            pal,
            pulse: [Pulse { has_sweep: true, ..Default::default() }, Pulse { has_sweep: true, second: true, ..Default::default() }],
            // the sequencer one step before its top (as gme starts it: 15, 15, 14, ...)
            tri: Triangle { next: NEVER, seq: 31, ..Default::default() },
            noise: Noise { lfsr: 1, period: 4, asleep: true, ..Default::default() },
            dmc: Dmc { bits: 8, silent: true, ..Default::default() },
            five_step: false,
            irq_inhibit: false,
            frame_irq: false,
            fc_base: 0,
            fc_step: 0,
            fc_next: 0,
            time: 0,
            level: 0.0,
            gain,
        };
        a.dmc.period = a.dmc_table()[0];
        a.pulse[0].next = a.pulse[0].period();
        a.pulse[1].next = a.pulse[1].period();
        a.noise.next = 4;
        a.dmc.next = a.dmc.period as u64;
        a.fc_next = a.seq_event(0).0;
        // no step at the start for the triangle's initial level
        a.level = a.mix();
        a
    }

    fn dmc_table(&self) -> &'static [u16; 16] { if self.pal { &DMC_PAL } else { &DMC_NTSC } }

    /// The frame sequencer's step `i`: (offset, quarter, half, irq), and the sequence length.
    fn seq_event(&self, i: usize) -> (u64, bool, bool, bool, u64) {
        let (four, five) = if self.pal { (SEQ4_PAL, SEQ5_PAL) } else { (SEQ4_NTSC, SEQ5_NTSC) };
        if self.five_step { let e = five.0[i]; (e.0, e.1, e.2, e.3, five.1) } else { let e = four.0[i]; (e.0, e.1, e.2, e.3, four.1) }
    }

    fn catch_up(&mut self, now: u64) {
        self.noise.catch_up(now);
        self.pulse[0].catch_up(now);
        self.pulse[1].catch_up(now);
    }

    fn settle(&mut self, now: u64) {
        self.tri.resched(now);
        self.noise.settle();
        self.pulse[0].settle();
        self.pulse[1].settle();
    }

    fn quarter(&mut self) {
        let now = self.time;
        self.catch_up(now);
        self.pulse[0].env.clock();
        self.pulse[1].env.clock();
        self.noise.env.clock();
        let t = &mut self.tri;
        if t.reload { t.linear = t.reload_value } else if t.linear > 0 { t.linear -= 1 }
        if !t.control { t.reload = false; }
        self.settle(now);
    }

    fn half(&mut self) {
        let now = self.time;
        self.catch_up(now);
        for p in &mut self.pulse { p.clock_length(); p.clock_sweep(); }
        if self.noise.len > 0 && !self.noise.env.looping { self.noise.len -= 1; }
        if self.tri.len > 0 && !self.tri.control { self.tri.len -= 1; }
        self.settle(now);
    }

    fn frame_event(&mut self) {
        let (_, q, h, irq, len) = self.seq_event(self.fc_step);
        if q { self.quarter(); }
        if h { self.half(); }
        if irq && !self.irq_inhibit { self.frame_irq = true; }
        self.fc_step += 1;
        let steps = if self.five_step { 5 } else { 4 };
        if self.fc_step == steps { self.fc_step = 0; self.fc_base += len; }
        self.fc_next = self.fc_base + self.seq_event(self.fc_step).0;
    }

    fn mix(&self) -> f32 {
        let p = self.pulse[0].level() + self.pulse[1].level();
        let t = TRIANGLE[self.tri.seq as usize];
        pulse_dac(p) + tnd_dac(t, self.noise.level(), self.dmc.dac)
    }

    fn emit(&mut self, t: u64, blip: &mut Blip) {
        let m = self.mix();
        if m != self.level {
            blip.add(t, (m - self.level) * self.gain);
            self.level = m;
        }
    }

    /// Emulates up to clock `end` (exclusive), reading DMC samples through `read`.
    pub fn run_until<R: Fn(u16) -> u8>(&mut self, end: u64, read: &R, blip: &mut Blip) {
        loop {
            let noise_next = if self.noise.asleep { NEVER } else { self.noise.next };
            let t = self.pulse[0].due().min(self.pulse[1].due()).min(self.tri.next).min(noise_next).min(self.dmc.next).min(self.fc_next);
            if t >= end { break; }
            self.time = t;
            if self.fc_next == t { self.frame_event(); }
            if self.pulse[0].due() == t { self.pulse[0].tick(); }
            if self.pulse[1].due() == t { self.pulse[1].tick(); }
            if self.tri.next == t {
                self.tri.seq = (self.tri.seq + 1) & 31;
                self.tri.next += self.tri.timer as u64 + 1;
            }
            if !self.noise.asleep && self.noise.next == t {
                self.noise.shift();
                self.noise.next += self.noise.period as u64;
            }
            if self.dmc.next == t { self.dmc.tick(read); }
            self.emit(t, blip);
        }
        if end > self.time { self.time = end; }
    }

    /// A register write ($4000-$4017) at clock `t` (after `run_until(t)`).
    pub fn write<R: Fn(u16) -> u8>(&mut self, t: u64, addr: u16, v: u8, read: &R, blip: &mut Blip) {
        self.run_until(t, read, blip);
        self.time = self.time.max(t);
        let now = self.time;
        self.catch_up(now);
        match addr {
            0x4000..=0x4003 => self.pulse[0].write(addr, v),
            0x4004..=0x4007 => self.pulse[1].write(addr, v),
            0x4008 => { self.tri.control = v & 0x80 != 0; self.tri.reload_value = v & 0x7F; }
            0x400A => self.tri.timer = (self.tri.timer & 0x700) | v as u16,
            0x400B => {
                self.tri.timer = (self.tri.timer & 0xFF) | ((v as u16 & 7) << 8);
                if self.tri.enabled { self.tri.len = LENGTHS[(v >> 3) as usize]; }
                self.tri.reload = true;
            }
            0x400C => self.noise.env.write(v),
            0x400E => {
                self.noise.short = v & 0x80 != 0;
                self.noise.period = if self.pal { NOISE_PAL } else { NOISE_NTSC }[(v & 15) as usize];
            }
            0x400F => {
                if self.noise.enabled { self.noise.len = LENGTHS[(v >> 3) as usize]; }
                self.noise.env.start = true;
            }
            0x4010 => {
                self.dmc.irq_enabled = v & 0x80 != 0;
                self.dmc.looping = v & 0x40 != 0;
                self.dmc.period = self.dmc_table()[(v & 15) as usize];
                if !self.dmc.irq_enabled { self.dmc.irq = false; }
            }
            0x4011 => self.dmc.dac = v & 0x7F,
            0x4012 => self.dmc.start_addr = 0xC000 | (v as u16) << 6,
            0x4013 => self.dmc.start_len = (v as u16) << 4 | 1,
            0x4015 => {
                self.pulse[0].set_enabled(v & 1 != 0);
                self.pulse[1].set_enabled(v & 2 != 0);
                self.tri.enabled = v & 4 != 0;
                if !self.tri.enabled { self.tri.len = 0; }
                self.noise.enabled = v & 8 != 0;
                if !self.noise.enabled { self.noise.len = 0; }
                self.dmc.irq = false;
                if v & 16 == 0 { self.dmc.remaining = 0 } else if self.dmc.remaining == 0 { self.dmc.restart(); self.dmc.fetch(read); }
            }
            0x4017 => {
                self.five_step = v & 0x80 != 0;
                self.irq_inhibit = v & 0x40 != 0;
                if self.irq_inhibit { self.frame_irq = false; }
                self.fc_base = now;
                self.fc_step = 0;
                self.fc_next = now + self.seq_event(0).0;
                if self.five_step { self.quarter(); self.half(); }
            }
            _ => return,
        }
        self.settle(now);
        self.emit(now, blip);
    }

    /// $4015 read at clock `t`: the length counters' and IRQ flags' status (clears the frame IRQ flag).
    pub fn status<R: Fn(u16) -> u8>(&mut self, t: u64, read: &R, blip: &mut Blip) -> u8 {
        self.run_until(t, read, blip);
        let mut s = 0;
        if self.pulse[0].len > 0 { s |= 1; }
        if self.pulse[1].len > 0 { s |= 2; }
        if self.tri.len > 0 { s |= 4; }
        if self.noise.len > 0 { s |= 8; }
        if self.dmc.remaining > 0 { s |= 16; }
        if self.frame_irq { s |= 0x40; }
        if self.dmc.irq { s |= 0x80; }
        self.frame_irq = false;
        s
    }
}
