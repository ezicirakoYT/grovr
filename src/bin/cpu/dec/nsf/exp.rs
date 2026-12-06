//! Expansion chips with simple tone generators: Konami VRC6 (two pulses, a sawtooth), Nintendo MMC5 (two APU-style
//! pulses, 8-bit PCM), Namco 163 (up to eight wavetable channels sharing 128 bytes of RAM), Sunsoft 5B (an AY-3-8910
//! variant: three square tones, noise, envelope, logarithmic volume). Event-driven like the APU. Levels are relative
//! to one APU pulse at full volume (NSFPlay's hardware-measured mix). Polarity and the phase details nobody can hear
//! follow Game_Music_Emu, so outputs compare.
use super::apu::{pulse_dac, Pulse, PULSE15};
use super::blip::Blip;

const NEVER: u64 = u64::MAX;

#[derive(Default)]
struct VrcSquare {
    vol: u8,
    duty: u8,
    mode: bool,
    period: u16,
    on: bool,
    phase: u8,
    next: u64,
}

#[derive(Default)]
struct VrcSaw {
    rate: u8,
    period: u16,
    on: bool,
    acc: u8,
    out: u8,
    phase: u8,
    next: u64,
}

/// VRC6. The duty steps' phase, when a stopped timer restarts and the polarity follow Game_Music_Emu (none of it
/// audible), so its output compares with gme's sample for sample.
pub struct Vrc6 {
    sq: [VrcSquare; 2],
    saw: VrcSaw,
    halt: bool,
    shift: u8,
    time: u64,
    level: f32,
    gain: f32,
}

impl Vrc6 {
    pub fn new(gain: f32) -> Vrc6 {
        Vrc6 {
            sq: [VrcSquare { phase: 1, next: NEVER, ..Default::default() }, VrcSquare { phase: 1, next: NEVER, ..Default::default() }],
            saw: VrcSaw { phase: 1, next: NEVER, ..Default::default() },
            halt: false,
            shift: 0,
            time: 0,
            level: 0.0,
            // a VRC6 pulse at 15 matches an APU pulse at 15 (NSFPlay)
            gain: gain * PULSE15 / 15.0,
        }
    }
    fn period(&self, p: u16) -> u64 { (p >> self.shift) as u64 + 1 }
    fn mix(&self) -> f32 {
        let sq = |s: &VrcSquare| if s.on && (s.mode || s.phase <= s.duty) { s.vol } else { 0 };
        (sq(&self.sq[0]) + sq(&self.sq[1]) + self.saw.out) as f32
    }
    fn emit(&mut self, t: u64, blip: &mut Blip) {
        let m = self.mix();
        if m != self.level { blip.add(t, (m - self.level) * self.gain); self.level = m; }
    }
    /// After a change that may stop or restart a timer, at clock `now` (a restarted timer steps at once).
    fn resched(&mut self, now: u64) {
        for i in 0..2 {
            let p = self.period(self.sq[i].period);
            let s = &mut self.sq[i];
            let run = s.on && s.vol > 0 && !s.mode && !self.halt && p > 4;
            if !run { s.next = NEVER } else if s.next == NEVER { s.next = now }
        }
        let s = &mut self.saw;
        let run = s.on && (s.rate | s.acc) != 0 && !self.halt;
        if !run { s.next = NEVER } else if s.next == NEVER { s.next = now }
    }
    pub fn run_until(&mut self, end: u64, blip: &mut Blip) {
        loop {
            let t = self.sq[0].next.min(self.sq[1].next).min(self.saw.next);
            if t >= end { break; }
            self.time = t;
            for i in 0..2 {
                if self.sq[i].next == t {
                    let p = self.period(self.sq[i].period);
                    let s = &mut self.sq[i];
                    s.phase = (s.phase + 1) & 15;
                    s.next += p;
                }
            }
            if self.saw.next == t {
                // the accumulator adds its rate every second timer step and clears after the seventh
                let p = 2 * self.period(self.saw.period);
                let s = &mut self.saw;
                s.phase -= 1;
                if s.phase == 0 { s.phase = 7; s.acc = 0; }
                s.out = s.acc >> 3;
                s.acc = s.acc.wrapping_add(s.rate);
                s.next += p;
            }
            self.emit(t, blip);
            self.resched(t);
        }
        self.time = self.time.max(end);
    }
    pub fn write(&mut self, t: u64, addr: u16, v: u8, blip: &mut Blip) {
        self.run_until(t, blip);
        let now = self.time;
        match addr {
            0x9000 | 0xA000 => {
                let s = &mut self.sq[(addr == 0xA000) as usize];
                s.vol = v & 15;
                s.duty = (v >> 4) & 7;
                s.mode = v & 0x80 != 0;
            }
            0x9001 | 0xA001 => { let s = &mut self.sq[(addr == 0xA001) as usize]; s.period = (s.period & 0xF00) | v as u16; }
            0x9002 | 0xA002 => {
                let s = &mut self.sq[(addr == 0xA002) as usize];
                s.period = (s.period & 0xFF) | ((v as u16 & 15) << 8);
                s.on = v & 0x80 != 0;
            }
            0x9003 => {
                self.halt = v & 1 != 0;
                self.shift = if v & 4 != 0 { 8 } else if v & 2 != 0 { 4 } else { 0 };
            }
            0xB000 => self.saw.rate = v & 0x3F,
            0xB001 => self.saw.period = (self.saw.period & 0xF00) | v as u16,
            0xB002 => {
                self.saw.period = (self.saw.period & 0xFF) | ((v as u16 & 15) << 8);
                self.saw.on = v & 0x80 != 0;
            }
            _ => return,
        }
        self.resched(now);
        self.emit(now, blip);
    }
}

pub struct Mmc5 {
    p: [Pulse; 2],
    pcm: u8,
    pcm_read: bool,
    frame: u64,
    next_frame: u64,
    time: u64,
    level: f32,
    gain: f32,
}

impl Mmc5 {
    pub fn new(clock: f64, gain: f32) -> Mmc5 {
        let frame = (clock / 240.0).round() as u64;
        let mut p = [Pulse::default(), Pulse::default()];
        for q in &mut p { q.next = q.period(); }
        Mmc5 { p, pcm: 0, pcm_read: false, frame, next_frame: frame, time: 0, level: 0.0, gain }
    }
    fn mix(&self) -> f32 {
        // the pulses through a DAC like the APU's; PCM linear, a step being half a pulse volume step (NSFPlay)
        pulse_dac(self.p[0].level() + self.p[1].level()) + self.pcm as f32 * (PULSE15 / 30.0)
    }
    fn emit(&mut self, t: u64, blip: &mut Blip) {
        let m = self.mix();
        if m != self.level { blip.add(t, (m - self.level) * self.gain); self.level = m; }
    }
    pub fn run_until(&mut self, end: u64, blip: &mut Blip) {
        loop {
            let t = self.p[0].due().min(self.p[1].due()).min(self.next_frame);
            if t >= end { break; }
            self.time = t;
            if self.next_frame == t {
                // envelopes and length counters both run at 240 Hz
                for q in &mut self.p { q.catch_up(t); q.env.clock(); q.clock_length(); q.settle(); }
                self.next_frame += self.frame;
            }
            for q in &mut self.p { if q.due() == t { q.tick(); } }
            self.emit(t, blip);
        }
        self.time = self.time.max(end);
    }
    pub fn write(&mut self, t: u64, addr: u16, v: u8, blip: &mut Blip) {
        self.run_until(t, blip);
        let now = self.time;
        for q in &mut self.p { q.catch_up(now); }
        match addr {
            0x5000..=0x5003 => self.p[0].write(addr, v),
            0x5004..=0x5007 => self.p[1].write(addr, v),
            0x5010 => self.pcm_read = v & 1 != 0,
            0x5011 => if !self.pcm_read && v != 0 { self.pcm = v },
            0x5015 => { self.p[0].set_enabled(v & 1 != 0); self.p[1].set_enabled(v & 2 != 0); }
            _ => return,
        }
        for q in &mut self.p { q.settle(); }
        self.emit(now, blip);
    }
    pub fn status(&self) -> u8 { (self.p[0].len > 0) as u8 | ((self.p[1].len > 0) as u8) << 1 }
}

pub struct N163 {
    pub ram: [u8; 128],
    addr: u8,
    inc: bool,
    slot: u8,
    next: u64,
    outs: [i32; 8],
    time: u64,
    level: f32,
    gain: f32,
}

impl N163 {
    pub fn new(gain: f32) -> N163 {
        // full digital output (sample 15 × volume 15, averaged over the channels) is ~6 APU pulses (NSFPlay's average of
        // measured carts, which vary from 3.4 to 8.5)
        N163 { ram: [0; 128], addr: 0, inc: false, slot: 0, next: 15, outs: [0; 8], time: 0, level: 0.0, gain: gain * 6.0 * PULSE15 / 225.0 }
    }
    fn channels(&self) -> usize { ((self.ram[0x7F] >> 4) & 7) as usize + 1 }
    fn mix(&self) -> f32 {
        let n = self.channels();
        let sum: i32 = self.outs[8 - n..].iter().sum();
        // the hardware time-multiplexes the channels; averaged here, no further quieter past six channels
        const DIV: [f32; 9] = [1.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 6.0, 6.0];
        sum as f32 / DIV[n]
    }
    fn emit(&mut self, t: u64, blip: &mut Blip) {
        let m = self.mix();
        if m != self.level { blip.add(t, (m - self.level) * self.gain); self.level = m; }
    }
    pub fn run_until(&mut self, end: u64, blip: &mut Blip) {
        while self.next < end {
            let t = self.next;
            self.time = t;
            let n = self.channels() as u8;
            if self.slot >= n { self.slot = 0; }
            let c = 7 - self.slot as usize;
            self.slot = (self.slot + 1) % n;
            let b = 0x40 + c * 8;
            let r = &mut self.ram;
            let freq = r[b] as u32 | (r[b + 2] as u32) << 8 | (r[b + 4] as u32 & 3) << 16;
            let len = (256 - (r[b + 4] & 0xFC) as u32) << 16;
            let mut phase = r[b + 1] as u32 | (r[b + 3] as u32) << 8 | (r[b + 5] as u32) << 16;
            phase = (phase + freq) % len;
            r[b + 1] = phase as u8;
            r[b + 3] = (phase >> 8) as u8;
            r[b + 5] = (phase >> 16) as u8;
            let idx = (((phase >> 16) + r[b + 6] as u32) & 0xFF) as usize;
            let sample = (r[idx >> 1] >> ((idx & 1) * 4)) & 15;
            self.outs[c] = sample as i32 * (r[b + 7] & 15) as i32;
            self.next += 15;
            self.emit(t, blip);
        }
        self.time = self.time.max(end);
    }
    pub fn write_addr(&mut self, v: u8) { self.addr = v & 0x7F; self.inc = v & 0x80 != 0; }
    pub fn write_data(&mut self, t: u64, v: u8, blip: &mut Blip) {
        self.run_until(t, blip);
        self.ram[self.addr as usize] = v;
        if self.inc { self.addr = (self.addr + 1) & 0x7F; }
        let now = self.time;
        self.emit(now, blip);
    }
    pub fn read_data(&mut self, t: u64, blip: &mut Blip) -> u8 {
        self.run_until(t, blip);
        let v = self.ram[self.addr as usize];
        if self.inc { self.addr = (self.addr + 1) & 0x7F; }
        v
    }
}

pub struct S5b {
    regs: [u8; 16],
    latch: u8,
    tone: [bool; 3],
    tone_next: [u64; 3],
    lfsr: u32,
    noise_next: u64,
    env_pos: u8,
    env_attack: bool,
    env_hold: bool,
    env_next: u64,
    amp: [f32; 32],
    time: u64,
    level: f32,
    gain: f32,
}

impl S5b {
    pub fn new(gain: f32) -> S5b {
        // 1.5 dB per envelope step; a fixed volume v is envelope level 2v+1
        let mut amp = [0f32; 32];
        for (i, a) in amp.iter_mut().enumerate().skip(1) { *a = 10f32.powf((i as f32 - 31.0) * 1.5 / 20.0); }
        S5b {
            regs: [0; 16],
            latch: 0,
            tone: [false; 3],
            tone_next: [16; 3],
            lfsr: 1,
            noise_next: 32,
            env_pos: 0,
            env_attack: false,
            env_hold: true,
            env_next: NEVER,
            amp,
            time: 0,
            level: 0.0,
            // a channel at fixed volume 15 is ~2 APU pulses (NSFPlay)
            gain: -gain * 1.97 * PULSE15,
        }
    }
    fn tone_period(&self, c: usize) -> u64 { 16 * ((self.regs[c * 2] as u64 | (self.regs[c * 2 + 1] as u64 & 15) << 8).max(1)) }
    fn noise_period(&self) -> u64 { 32 * (self.regs[6] as u64 & 31).max(1) }
    fn env_period(&self) -> u64 { 16 * (self.regs[11] as u64 | (self.regs[12] as u64) << 8) }
    fn env_level(&self) -> u8 { if self.env_attack { self.env_pos } else { 31 - self.env_pos } }
    fn mix(&self) -> f32 {
        let mut s = 0.0;
        let noise = self.lfsr & 1 != 0;
        for c in 0..3 {
            let tdis = self.regs[7] >> c & 1 != 0;
            let ndis = self.regs[7] >> (c + 3) & 1 != 0;
            if (self.tone[c] || tdis) && (noise || ndis) {
                let v = self.regs[8 + c];
                let lvl = if v & 0x10 != 0 { self.env_level() } else if v & 15 == 0 { 0 } else { (v & 15) * 2 + 1 };
                s += self.amp[lvl as usize];
            }
        }
        s
    }
    fn emit(&mut self, t: u64, blip: &mut Blip) {
        let m = self.mix();
        if m != self.level { blip.add(t, (m - self.level) * self.gain); self.level = m; }
    }
    fn env_step(&mut self) {
        if self.env_hold { return; }
        self.env_pos += 1;
        if self.env_pos == 32 {
            let shape = self.regs[13];
            let (cont, att, alt, hold) = (shape & 8 != 0, shape & 4 != 0, shape & 2 != 0, shape & 1 != 0);
            if !cont {
                self.env_hold = true;
                self.env_attack = false;
                self.env_pos = 31; // level 0
            } else if hold {
                self.env_hold = true;
                let high = att ^ alt;
                self.env_attack = true;
                self.env_pos = if high { 31 } else { 0 };
            } else {
                if alt { self.env_attack = !self.env_attack; }
                self.env_pos = 0;
            }
        }
    }
    pub fn run_until(&mut self, end: u64, blip: &mut Blip) {
        loop {
            let t = self.tone_next[0].min(self.tone_next[1]).min(self.tone_next[2]).min(self.noise_next).min(self.env_next);
            if t >= end { break; }
            self.time = t;
            for c in 0..3 {
                if self.tone_next[c] == t { self.tone[c] = !self.tone[c]; self.tone_next[c] += self.tone_period(c); }
            }
            if self.noise_next == t {
                if self.lfsr & 1 != 0 { self.lfsr ^= 0x24000; }
                self.lfsr >>= 1;
                self.noise_next += self.noise_period();
            }
            if self.env_next == t {
                self.env_step();
                let p = self.env_period();
                self.env_next = if p == 0 || self.env_hold { NEVER } else { t + p };
            }
            self.emit(t, blip);
        }
        self.time = self.time.max(end);
    }
    pub fn write_latch(&mut self, v: u8) { self.latch = v; }
    pub fn write_data(&mut self, t: u64, v: u8, blip: &mut Blip) {
        if self.latch > 15 { return; }
        self.run_until(t, blip);
        let now = self.time;
        let r = self.latch as usize;
        self.regs[r] = v;
        match r {
            11 | 12 => {
                let p = self.env_period();
                if !self.env_hold { self.env_next = if p == 0 { NEVER } else { now + p }; }
            }
            13 => {
                self.env_attack = v & 4 != 0;
                self.env_pos = 0;
                self.env_hold = false;
                let p = self.env_period();
                self.env_next = if p == 0 { NEVER } else { now + p };
            }
            _ => {}
        }
        self.emit(now, blip);
    }
}
