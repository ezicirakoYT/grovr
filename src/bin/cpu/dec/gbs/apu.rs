//! The Game Boy APU ($FF10-$FF3F): two square channels (the first with frequency sweep), the wave channel (32 4-bit
//! samples in wave RAM), the noise channel (15- or 7-bit LFSR), the 512 Hz frame sequencer clocking lengths (256 Hz),
//! sweep (128 Hz) and envelopes (64 Hz), panning (NR51), master volume (NR50) and power (NR52).
//!
//! Run lazily: `run_until(t)` brings every channel up to clock t, segment by segment between frame-sequencer steps, and
//! each channel hands its output changes to the synth as steps at their exact clock. Register writes first run the
//! APU up to the write's clock. The behaviour follows the Pan Docs / gbdev "Gameboy sound hardware" notes, including
//! the quirks music drivers lean on: "zombie" envelope writes, the extra length clock, sweep negate lock-out, the
//! square duty position surviving a trigger, and CGB-style wave RAM access while the wave channel plays. Channel
//! output is the DAC's: digital 0-15 less a bias of 7 while the DAC is on, 0 when it's off (the high-pass after the
//! mixer removes the offset, as the console's capacitor does).
use super::synth::Synth;

const FRAME_PERIOD: u64 = 8192; // 512 Hz
const BIAS: i32 = 7;
/// Wave RAM after power-up as GBS players set it.
const WAVE_INIT: [u8; 16] = [0xAC, 0xDD, 0xDA, 0x48, 0x36, 0x02, 0xCF, 0x16, 0x2C, 0x04, 0xE5, 0x2C, 0xAC, 0xDD, 0xDA, 0x48];

/// What every channel has: its five registers, timer, length counter and current output.
#[derive(Clone, Copy, Default)]
struct Osc {
    r: [u8; 5],
    /// Clocks from the channel's last run time to its next timer event.
    delay: i64,
    enabled: bool,
    length: u32,
    /// The output now, in DAC units (before panning and master volume).
    amp: i32,
    // envelope (squares and noise)
    volume: i32,
    env_delay: i32,
    env_on: bool,
}

impl Osc {
    fn freq(&self) -> i64 { ((self.r[4] as i64 & 7) << 8) | self.r[3] as i64 }
    fn env_dac(&self) -> bool { self.r[2] & 0xF8 != 0 }

    fn clock_length(&mut self) {
        if self.r[4] & 0x40 != 0 && self.length > 0 {
            self.length -= 1;
            if self.length == 0 { self.enabled = false; }
        }
    }

    /// NRx4 written: the extra length clock when enabling length in the first half of a length period, and the
    /// trigger. True when triggered.
    fn write_trig(&mut self, frame_phase: u32, max_len: u32, old: u8) -> bool {
        let data = self.r[4];
        // frame_phase is the next step: an odd one won't clock lengths
        if frame_phase & 1 != 0 && old & 0x40 == 0 && self.length > 0 && data & 0x40 != 0 { self.length -= 1; }
        let trig = data & 0x80 != 0;
        if trig {
            self.enabled = true;
            if self.length == 0 {
                self.length = max_len;
                if frame_phase & 1 != 0 && data & 0x40 != 0 { self.length -= 1; }
            }
        }
        if self.length == 0 { self.enabled = false; }
        trig
    }

    fn reload_env(&mut self) -> i32 {
        let raw = (self.r[2] & 7) as i32;
        self.env_delay = if raw == 0 { 8 } else { raw };
        raw
    }

    fn clock_env(&mut self) {
        if !self.env_on { return; }
        self.env_delay -= 1;
        if self.env_delay <= 0 && self.reload_env() != 0 {
            let v = self.volume + if self.r[2] & 8 != 0 { 1 } else { -1 };
            if (0..=15).contains(&v) { self.volume = v; } else { self.env_on = false; }
        }
    }

    /// A register write to a channel with an envelope; true when it triggered.
    fn env_write(&mut self, frame_phase: u32, reg: usize, old: u8, data: u8) -> bool {
        match reg {
            1 => self.length = 64 - (data as u32 & 63),
            2 => {
                if !self.env_dac() { self.enabled = false; }
                // "zombie mode": writing the envelope while playing nudges the volume (CGB-04 / MGB behaviour)
                let mut v = self.volume;
                if old & 7 == 0 && self.env_on { v += 1; } else if old & 8 == 0 { v += 2; }
                if (old ^ data) & 8 != 0 { v = 16 - v; }
                self.volume = v & 15;
                if data & 7 != 0 && self.env_delay == 8 {
                    self.env_delay = 1;
                    self.clock_env();
                }
            }
            4 => if self.write_trig(frame_phase, 64, old) {
                self.volume = (self.r[2] >> 4) as i32;
                self.reload_env();
                self.env_on = true;
                if frame_phase == 7 { self.env_delay += 1; }
                if !self.env_dac() { self.enabled = false; }
                return true;
            },
            _ => {}
        }
        false
    }
}

/// Sends a channel's output change to the synth, through its panning and the master volume.
#[inline]
fn step(o: &mut Osc, synth: &mut Synth, g: (i32, i32), t: u64, amp: i32) {
    let d = amp - o.amp;
    if d != 0 {
        o.amp = amp;
        synth.add(t, d * g.0, d * g.1);
    }
}

#[derive(Clone, Copy, Default)]
struct Square { o: Osc, phase: i64, sweep: bool, sweep_freq: i64, sweep_delay: i32, sweep_on: bool, sweep_neg: bool }

impl Square {
    fn period(&self) -> i64 { (2048 - self.o.freq()) * 4 }

    fn run(&mut self, synth: &mut Synth, g: (i32, i32), from: u64, to: u64) {
        const OFFSETS: [i64; 4] = [1, 1, 3, 7];
        const DUTIES: [i64; 4] = [1, 2, 4, 6];
        let code = (self.o.r[1] >> 6) as usize;
        let (off, duty) = (OFFSETS[code], DUTIES[code]);
        let mut ph = (self.phase + off) & 7;
        // the output is `lo`, plus `vol` while the duty position is high
        let (mut lo, mut vol) = (0, 0);
        if self.o.env_dac() {
            if self.o.enabled { vol = self.o.volume; }
            lo = -BIAS;
            // a pitch above hearing plays as its average
            if self.o.freq() >= 0x7FA {
                lo += (vol * duty as i32) >> 3;
                vol = 0;
            }
        }
        step(&mut self.o, synth, g, from, if ph < duty { lo + vol } else { lo });
        let mut time = from as i64 + self.o.delay;
        let end = to as i64;
        if time < end {
            let per = self.period();
            if vol == 0 || !synth.on {
                let count = (end - time + per - 1) / per;
                ph = (ph + count) & 7;
                time += count * per;
                if !synth.on { self.o.amp = if ph < duty { lo + vol } else { lo }; }
            } else {
                loop {
                    ph = (ph + 1) & 7;
                    if ph == 0 || ph == duty { step(&mut self.o, synth, g, time as u64, if ph < duty { lo + vol } else { lo }); }
                    time += per;
                    if time >= end { break; }
                }
            }
            self.phase = (ph - off) & 7;
        }
        self.o.delay = time - end;
    }

    fn reload_sweep(&mut self) {
        self.sweep_delay = ((self.o.r[0] >> 4) & 7) as i32;
        if self.sweep_delay == 0 { self.sweep_delay = 8; }
    }

    fn calc_sweep(&mut self, update: bool) {
        let shift = self.o.r[0] & 7;
        let delta = self.sweep_freq >> shift;
        self.sweep_neg = self.o.r[0] & 8 != 0;
        let f = self.sweep_freq + if self.sweep_neg { -delta } else { delta };
        if f > 0x7FF {
            self.o.enabled = false;
        } else if shift != 0 && update {
            self.sweep_freq = f;
            self.o.r[3] = f as u8;
            self.o.r[4] = (self.o.r[4] & !7) | ((f >> 8) as u8 & 7);
        }
    }

    fn clock_sweep(&mut self) {
        self.sweep_delay -= 1;
        if self.sweep_delay <= 0 {
            self.reload_sweep();
            if self.sweep_on && self.o.r[0] & 0x70 != 0 {
                self.calc_sweep(true);
                self.calc_sweep(false);
            }
        }
    }

    fn write(&mut self, frame_phase: u32, reg: usize, old: u8, data: u8) {
        // clearing negate after a sweep calculation used it silences the channel
        if self.sweep && reg == 0 && self.sweep_on && self.sweep_neg && data & 8 == 0 { self.o.enabled = false; }
        if self.o.env_write(frame_phase, reg, old, data) {
            // the timer restarts; the duty position carries on
            self.o.delay = (self.o.delay & 3) + self.period();
            if self.sweep {
                self.sweep_freq = self.o.freq();
                self.sweep_neg = false;
                self.reload_sweep();
                self.sweep_on = self.o.r[0] & 0x77 != 0;
                if self.o.r[0] & 7 != 0 { self.calc_sweep(false); }
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Wave { o: Osc, phase: i64, sample_buf: u8 }

impl Wave {
    fn dac(&self) -> bool { self.o.r[0] & 0x80 != 0 }
    fn period(&self) -> i64 { (2048 - self.o.freq()) * 2 }

    fn run(&mut self, synth: &mut Synth, g: (i32, i32), from: u64, to: u64, ram: &[u8; 16]) {
        const VOLUMES: [i32; 4] = [0, 4, 2, 1]; // × 1/4: mute, 100 %, 50 %, 25 %
        let vm = VOLUMES[((self.o.r[2] >> 5) & 3) as usize];
        let mut playing = false;
        let mut amp = 0;
        if self.dac() {
            let mut a = 8 << 4; // a pitch above hearing plays as (roughly) its average
            if self.o.freq() <= 0x7FB {
                if vm != 0 { playing = self.o.enabled; }
                a = if playing { ((self.sample_buf as i32) << ((self.phase << 2) & 4)) & 0xF0 } else { 0 };
            }
            amp = ((a * vm) >> 6) - BIAS;
        }
        step(&mut self.o, synth, g, from, amp);
        let mut time = from as i64 + self.o.delay;
        let end = to as i64;
        if time < end {
            let mut ph = (self.phase + 1) & 31; // the position the next tick reads
            let per = self.period();
            if !playing || !synth.on {
                let count = (end - time + per - 1) / per;
                ph += count;
                time += count * per;
                if playing {
                    // the last sample read
                    let p = (ph - 1) & 31;
                    let nyb = ((ram[(p >> 1) as usize] as i32) << ((p << 2) & 4)) & 0xF0;
                    self.o.amp = ((nyb * vm) >> 6) - BIAS;
                }
            } else {
                loop {
                    let nyb = ((ram[(ph >> 1) as usize] as i32) << ((ph << 2) & 4)) & 0xF0;
                    ph = (ph + 1) & 31;
                    step(&mut self.o, synth, g, time as u64, ((nyb * vm) >> 6) - BIAS);
                    time += per;
                    if time >= end { break; }
                }
            }
            ph = (ph - 1) & 31;
            if self.o.enabled { self.sample_buf = ram[(ph >> 1) as usize]; }
            self.phase = ph;
        }
        self.o.delay = time - end;
    }

    /// The wave RAM byte an access to `i` reaches: while playing, the one being played (CGB behaviour).
    fn access(&self, i: usize) -> usize { if self.o.enabled { ((self.phase & 31) >> 1) as usize } else { i & 15 } }

    fn write(&mut self, frame_phase: u32, reg: usize, old: u8, data: u8) {
        match reg {
            0 => if !self.dac() { self.o.enabled = false; },
            1 => self.o.length = 256 - data as u32,
            4 => if self.o.write_trig(frame_phase, 256, old) {
                if !self.dac() { self.o.enabled = false; }
                self.phase = 0;
                self.o.delay = self.period() + 6;
            },
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Noise { o: Osc, lfsr: u32, divider: i64 }

impl Noise {
    fn run(&mut self, synth: &mut Synth, g: (i32, i32), from: u64, to: u64) {
        let dac = self.o.env_dac();
        let vol = if dac && self.o.enabled { self.o.volume } else { 0 };
        let lo = if dac { -BIAS } else { 0 };
        let amp_of = |bits: u32| if bits & 1 == 0 { lo + vol } else { lo };
        step(&mut self.o, synth, g, from, amp_of(self.lfsr));
        // the divider ticks every period1 clocks; the LFSR clocks when the divider passes the shift's bit
        const P1: [i64; 8] = [1, 2, 4, 6, 8, 10, 12, 14];
        let p1 = P1[(self.o.r[3] & 7) as usize];
        let shift = (self.o.r[3] >> 4) as i64;
        let end = to as i64;
        let mut time;
        {
            let extra = (end - from as i64) - self.o.delay;
            let per2 = 8i64 << shift;
            time = from as i64 + self.o.delay + ((self.divider ^ (per2 >> 1)) & (per2 - 1)) * p1;
            let count = if extra < 0 { 0 } else { (extra + p1 - 1) / p1 };
            self.divider = (self.divider - count) & 0x1FFFF;
            self.o.delay = count * p1 - extra;
        }
        if time < end && shift < 14 {
            let mask: u32 = if self.o.r[3] & 8 != 0 { !0x4040 } else { !0x4000 };
            let mut bits = self.lfsr;
            let per = (p1 * 8) << shift;
            let count = (end - time + per - 1) / per;
            if vol == 0 || !synth.on {
                bits = run_lfsr(bits, mask, count as u64);
                if !synth.on { self.o.amp = amp_of(bits); }
            } else {
                for _ in 0..count {
                    let fb = (bits ^ (bits >> 1)) & 1;
                    bits = (bits >> 1) & mask;
                    if fb != 0 {
                        bits |= !mask;
                        step(&mut self.o, synth, g, time as u64, amp_of(bits));
                    }
                    time += per;
                }
            }
            self.lfsr = bits;
        }
    }

    fn write(&mut self, frame_phase: u32, reg: usize, old: u8, data: u8) {
        if self.o.env_write(frame_phase, reg, old, data) {
            self.lfsr = 0x7FFF;
            self.o.delay += 8;
        }
    }
}

/// `count` LFSR clocks (the state repeats with period 32767, or 127 in 7-bit mode once the upper bits have filled).
fn run_lfsr(mut bits: u32, mask: u32, mut count: u64) -> u32 {
    let period = if mask == !0x4040 { 127 } else { 32767 };
    if count > 64 + period { count = 64 + (count - 64) % period; }
    for _ in 0..count {
        let fb = (bits ^ (bits >> 1)) & 1;
        bits = (bits >> 1) & mask;
        if fb != 0 { bits |= !mask; }
    }
    bits & 0x7FFF
}

pub struct Apu {
    sq: [Square; 2],
    wave: Wave,
    noise: Noise,
    ram: [u8; 16],
    nr50: u8,
    nr51: u8,
    nr52: u8,
    unused: [u8; 9],
    last_time: u64,
    frame_time: u64,
    frame_phase: u32,
    /// Per channel (left, right) gain: panning × (master volume + 1).
    gain: [(i32, i32); 4],
}

impl Apu {
    /// The APU as a GBS player leaves it before init: powered, NR50 = $77, NR51 = $F3, wave RAM set, channels silent.
    pub fn new() -> Apu {
        let mut a = Apu {
            sq: [Square { sweep: true, ..Square::default() }, Square::default()],
            wave: Wave::default(),
            noise: Noise::default(),
            ram: WAVE_INIT,
            nr50: 0x77,
            nr51: 0xF3,
            nr52: 0xF1,
            unused: [0xFF; 9],
            last_time: 0,
            frame_time: 0,
            frame_phase: 0,
            gain: [(0, 0); 4],
        };
        a.noise.o.delay = 4;
        a.reset_lengths();
        a.sq[0].o.r = [0x80, 0xBF, 0x00, 0x00, 0x3F];
        a.sq[1].o.r = [0x00, 0x3F, 0x00, 0x00, 0x3F];
        a.wave.o.r = [0x7F, 0xFF, 0x9F, 0x00, 0x3F];
        a.noise.o.r = [0x00, 0xFF, 0x00, 0x00, 0x3F];
        a.gain = a.gains();
        a
    }

    fn reset_lengths(&mut self) {
        self.sq[0].o.length = 64;
        self.sq[1].o.length = 64;
        self.wave.o.length = 256;
        self.noise.o.length = 64;
    }

    fn gains(&self) -> [(i32, i32); 4] {
        let (vl, vr) = (((self.nr50 >> 4) & 7) as i32 + 1, (self.nr50 & 7) as i32 + 1);
        std::array::from_fn(|i| (if self.nr51 >> (4 + i) & 1 != 0 { vl } else { 0 }, if self.nr51 >> i & 1 != 0 { vr } else { 0 }))
    }

    fn osc(&mut self, i: usize) -> &mut Osc {
        match i { 0 => &mut self.sq[0].o, 1 => &mut self.sq[1].o, 2 => &mut self.wave.o, _ => &mut self.noise.o }
    }

    /// The output level now, (left, right), in synth units: what a seek's synth restarts from.
    pub fn level(&mut self) -> [i32; 2] {
        let mut l = [0; 2];
        for i in 0..4 {
            let (a, g) = (self.osc(i).amp, self.gain[i]);
            l[0] += a * g.0;
            l[1] += a * g.1;
        }
        l
    }

    /// New panning / master volume at `t`: every channel's current output moves to its new gain.
    fn regain(&mut self, synth: &mut Synth, t: u64) {
        let new = self.gains();
        for i in 0..4 {
            let (a, old) = (self.osc(i).amp, self.gain[i]);
            synth.add(t, a * (new[i].0 - old.0), a * (new[i].1 - old.1));
        }
        self.gain = new;
    }

    pub fn run_until(&mut self, synth: &mut Synth, end: u64) {
        if end <= self.last_time { return; }
        loop {
            let t = end.min(self.frame_time);
            if t > self.last_time {
                let from = self.last_time;
                self.sq[0].run(synth, self.gain[0], from, t);
                self.sq[1].run(synth, self.gain[1], from, t);
                self.wave.run(synth, self.gain[2], from, t, &self.ram);
                self.noise.run(synth, self.gain[3], from, t);
                self.last_time = t;
            }
            if t == end { break; }
            // frame sequencer step
            self.frame_time += FRAME_PERIOD;
            let p = self.frame_phase;
            self.frame_phase = (p + 1) & 7;
            match p {
                0 | 2 | 4 | 6 => {
                    if p == 2 || p == 6 { self.sq[0].clock_sweep(); }
                    for i in 0..4 { self.osc(i).clock_length(); }
                }
                7 => {
                    self.sq[0].o.clock_env();
                    self.sq[1].o.clock_env();
                    self.noise.o.clock_env();
                }
                _ => {}
            }
        }
    }

    pub fn read(&mut self, synth: &mut Synth, t: u64, addr: u16) -> u8 {
        self.run_until(synth, t);
        let reg = (addr - 0xFF10) as usize;
        if reg >= 0x20 { return self.ram[self.wave.access(reg - 0x20)]; }
        const MASKS: [u8; 32] = [
            0x80, 0x3F, 0x00, 0xFF, 0xBF, 0xFF, 0x3F, 0x00, 0xFF, 0xBF, 0x7F, 0xFF, 0x9F, 0xFF, 0xBF, 0xFF,
            0xFF, 0x00, 0x00, 0xBF, 0x00, 0x00, 0x70, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        ];
        let v = match reg {
            0..=4 => self.sq[0].o.r[reg],
            5..=9 => self.sq[1].o.r[reg - 5],
            10..=14 => self.wave.o.r[reg - 10],
            15..=19 => self.noise.o.r[reg - 15],
            20 => self.nr50,
            21 => self.nr51,
            22 => (self.nr52 & 0x80) | self.sq[0].o.enabled as u8 | (self.sq[1].o.enabled as u8) << 1 | (self.wave.o.enabled as u8) << 2 | (self.noise.o.enabled as u8) << 3,
            _ => self.unused[reg - 23],
        };
        v | MASKS[reg]
    }

    pub fn write(&mut self, synth: &mut Synth, t: u64, addr: u16, data: u8) {
        let reg = (addr - 0xFF10) as usize;
        // powered off, only NR52 and wave RAM take writes (CGB)
        if reg < 0x16 && self.nr52 & 0x80 == 0 { return; }
        self.run_until(synth, t);
        if reg >= 0x20 {
            let i = self.wave.access(reg - 0x20);
            self.ram[i] = data;
            return;
        }
        let fp = self.frame_phase;
        match reg {
            0..=4 => { let old = std::mem::replace(&mut self.sq[0].o.r[reg], data); self.sq[0].write(fp, reg, old, data); }
            5..=9 => { let old = std::mem::replace(&mut self.sq[1].o.r[reg - 5], data); self.sq[1].write(fp, reg - 5, old, data); }
            10..=14 => { let old = std::mem::replace(&mut self.wave.o.r[reg - 10], data); self.wave.write(fp, reg - 10, old, data); }
            15..=19 => { let old = std::mem::replace(&mut self.noise.o.r[reg - 15], data); self.noise.write(fp, reg - 15, old, data); }
            20 => if data != self.nr50 { self.nr50 = data; self.regain(synth, t); },
            21 => if data != self.nr51 { self.nr51 = data; self.regain(synth, t); },
            22 => {
                if (data ^ self.nr52) & 0x80 != 0 {
                    // power switched: everything silent and cleared, the frame sequencer starts over at step 0
                    self.frame_phase = 0;
                    for i in 0..4 { let o = self.osc(i); o.r = [0; 5]; }
                    for i in 0..4 { let g = self.gain[i]; let o = self.osc(i); step(o, synth, g, t, 0); }
                    self.sq[0] = Square { sweep: true, ..Square::default() };
                    self.sq[1] = Square::default();
                    self.wave = Wave::default();
                    self.noise = Noise::default();
                    self.noise.o.delay = 4;
                    self.reset_lengths();
                    self.nr50 = 0;
                    self.nr51 = 0;
                    self.gain = self.gains();
                }
                self.nr52 = data;
            }
            _ => self.unused[reg - 23] = data,
        }
    }
}

#[cfg(test)]
pub fn run_lfsr_for_test(bits: u32, mask: u32, count: u64) -> u32 { run_lfsr(bits, mask, count) }
