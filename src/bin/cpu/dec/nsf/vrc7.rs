//! Konami VRC7's sound: a cut-down YM2413 (OPLL) with six two-operator FM channels, fifteen preset instruments (the
//! VRC7's own patch ROM, as dumped from the die by Nuke.YKT) and one user instrument. Modelled on the YM2413 as
//! reverse-engineered (log-sine / exponent ROM arithmetic, 7-bit envelope with the 4-state generator plus the damp
//! phase, rate-dependent increment patterns, KSL/KSR, AM 4.8 dB at 3.7 Hz, PM vibrato at 6.1 Hz, modulator feedback,
//! half-sine waveforms), in the structure of Okazaki's emu2413. One sample every 36 CPU clocks (3.58 MHz / 72).
use super::apu::PULSE15;
use super::blip::Blip;

const EG_MUTE: u16 = 127;
const EG_MAX: u16 = 123;
const DAMP_RATE: u8 = 12;

/// The VRC7 instrument ROM (instrument 0 is the user's, from registers $00-$07).
const ROM: [[u8; 8]; 16] = [
    [0, 0, 0, 0, 0, 0, 0, 0],
    [0x03, 0x21, 0x05, 0x06, 0xE8, 0x81, 0x42, 0x27],
    [0x13, 0x41, 0x14, 0x0D, 0xD8, 0xF6, 0x23, 0x12],
    [0x11, 0x11, 0x08, 0x08, 0xFA, 0xB2, 0x20, 0x12],
    [0x31, 0x61, 0x0C, 0x07, 0xA8, 0x64, 0x61, 0x27],
    [0x32, 0x21, 0x1E, 0x06, 0xE1, 0x76, 0x01, 0x28],
    [0x02, 0x01, 0x06, 0x00, 0xA3, 0xE2, 0xF4, 0xF4],
    [0x21, 0x61, 0x1D, 0x07, 0x82, 0x81, 0x11, 0x07],
    [0x23, 0x21, 0x22, 0x17, 0xA2, 0x72, 0x01, 0x17],
    [0x35, 0x11, 0x25, 0x00, 0x40, 0x73, 0x72, 0x01],
    [0xB5, 0x01, 0x0F, 0x0F, 0xA8, 0xA5, 0x51, 0x02],
    [0x17, 0xC1, 0x24, 0x07, 0xF8, 0xF8, 0x22, 0x12],
    [0x71, 0x23, 0x11, 0x06, 0x65, 0x74, 0x18, 0x16],
    [0x01, 0x02, 0xD3, 0x05, 0xC9, 0x95, 0x03, 0x02],
    [0x61, 0x63, 0x0C, 0x00, 0x94, 0xC0, 0x33, 0xF6],
    [0x21, 0x72, 0x0D, 0x00, 0xC1, 0xD5, 0x56, 0x06],
];

const ML: [u32; 16] = [1, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 20, 24, 24, 30, 30];
/// Key scale level base (in units of 0.5 dB... doubled dB), by the top 4 bits of the F-number.
const KL: [f64; 16] = [0.0, 18.0, 24.0, 27.75, 30.0, 32.25, 33.75, 35.25, 36.0, 37.5, 38.25, 39.0, 39.75, 40.5, 41.25, 42.0];
const PM: [[i32; 8]; 8] = [
    [0, 0, 0, 0, 0, 0, 0, 0],
    [0, 0, 1, 0, 0, 0, -1, 0],
    [0, 1, 2, 1, 0, -1, -2, -1],
    [0, 1, 3, 1, 0, -1, -3, -1],
    [0, 2, 4, 2, 0, -2, -4, -2],
    [0, 2, 5, 2, 0, -2, -5, -2],
    [0, 3, 6, 3, 0, -3, -6, -3],
    [0, 3, 7, 3, 0, -3, -7, -3],
];
const EG_STEPS: [[u8; 8]; 4] = [[0, 1, 0, 1, 0, 1, 0, 1], [0, 1, 0, 1, 1, 1, 0, 1], [0, 1, 1, 1, 0, 1, 1, 1], [0, 1, 1, 1, 1, 1, 1, 1]];

#[derive(Clone, Copy, Default)]
struct Op {
    am: bool,
    pm: bool,
    eg: bool,
    kr: bool,
    ml: u8,
    kl: u8,
    tl: u8,
    ws: u8,
    fb: u8,
    ar: u8,
    dr: u8,
    sl: u8,
    rr: u8,
}

fn patch(d: &[u8; 8]) -> [Op; 2] {
    let op = |i: usize| Op {
        am: d[i] & 0x80 != 0,
        pm: d[i] & 0x40 != 0,
        eg: d[i] & 0x20 != 0,
        kr: d[i] & 0x10 != 0,
        ml: d[i] & 15,
        kl: d[2 + i] >> 6,
        tl: if i == 0 { d[2] & 63 } else { 0 },
        ws: (d[3] >> (3 + i)) & 1,
        fb: if i == 0 { d[3] & 7 } else { 0 },
        ar: d[4 + i] >> 4,
        dr: d[4 + i] & 15,
        sl: d[6 + i] >> 4,
        rr: d[6 + i] & 15,
    };
    [op(0), op(1)]
}

#[derive(Clone, Copy, PartialEq)]
enum Eg {
    Attack,
    Decay,
    Sustain,
    Release,
    Damp,
}

#[derive(Clone, Copy)]
struct Slot {
    state: Eg,
    eg: u16,
    phase: u32,
    pg_out: u32,
    out: [i32; 2],
}

#[derive(Clone, Copy, Default)]
struct Chan {
    fnum: u32,
    blk: u32,
    inst: u8,
    vol: u8,
    key: bool,
    sus: bool,
}

struct Tables {
    wave: [[u16; 1024]; 2],
    exp: [u16; 256],
    /// key scale attenuation by (block, fnum >> 5, KL)
    ksl: [[[u16; 4]; 16]; 8],
}

fn tables() -> Tables {
    let mut full = [0u16; 1024];
    for x in 0..256 {
        let v = -((((x as f64) + 0.5) * std::f64::consts::PI / 512.0).sin().log2()) * 256.0;
        full[x] = v.round() as u16;
    }
    for x in 0..256 { full[256 + x] = full[255 - x]; }
    for x in 0..512 { full[512 + x] = 0x8000 | full[x]; }
    let mut half = full;
    for v in half[512..].iter_mut() { *v = 0xFFF; }
    let mut exp = [0u16; 256];
    for (i, e) in exp.iter_mut().enumerate() { *e = (((i as f64 / 256.0).exp2() - 1.0) * 1024.0).round() as u16; }
    let mut ksl = [[[0u16; 4]; 16]; 8];
    for blk in 0..8 {
        for f in 0..16 {
            for kl in 1..4 {
                let tmp = (KL[f] - 6.0 * (7 - blk) as f64) as i32;
                if tmp > 0 { ksl[blk][f][kl] = (((tmp >> (3 - kl)) as f64) / 0.375) as u16; }
            }
        }
    }
    Tables { wave: [full, half], exp, ksl }
}

pub struct Vrc7 {
    t: Box<Tables>,
    addr: u8,
    user: [u8; 8],
    patches: [[Op; 2]; 16],
    ch: [Chan; 6],
    slots: [Slot; 12],
    eg_counter: u16,
    pm_phase: u32,
    am_phase: u32,
    next: u64,
    time: u64,
    level: f32,
    gain: f32,
}

impl Vrc7 {
    pub fn new(gain: f32) -> Vrc7 {
        let mut patches = [[Op::default(); 2]; 16];
        for (i, p) in patches.iter_mut().enumerate() { *p = patch(&ROM[i]); }
        Vrc7 {
            t: Box::new(tables()),
            addr: 0,
            user: [0; 8],
            patches,
            ch: [Chan::default(); 6],
            slots: [Slot { state: Eg::Release, eg: EG_MUTE, phase: 0, pg_out: 0, out: [0; 2] }; 12],
            eg_counter: 0,
            pm_phase: 0,
            am_phase: 0,
            next: 36,
            time: 0,
            level: 0.0,
            // a channel at full scale is ~1.9 APU pulses (NSFPlay)
            gain: gain * 1.15 * PULSE15 / 1223.0,
        }
    }

    pub fn write_addr(&mut self, v: u8) { self.addr = v; }

    pub fn write_data(&mut self, t: u64, v: u8, blip: &mut Blip) {
        self.run_until(t, blip);
        let mut reg = self.addr as usize;
        if (0x19..=0x1F).contains(&reg) || (0x29..=0x2F).contains(&reg) || (0x39..=0x3F).contains(&reg) { reg -= 9; }
        match reg {
            0x00..=0x07 => { self.user[reg] = v; self.patches[0] = patch(&self.user); }
            0x10..=0x15 => { let c = &mut self.ch[reg - 0x10]; c.fnum = (c.fnum & 0x100) | v as u32; }
            0x20..=0x25 => {
                let i = reg - 0x20;
                let c = &mut self.ch[i];
                c.fnum = (c.fnum & 0xFF) | (v as u32 & 1) << 8;
                c.blk = (v as u32 >> 1) & 7;
                c.sus = v & 0x20 != 0;
                let key = v & 0x10 != 0;
                if key != c.key {
                    c.key = key;
                    if key {
                        self.slots[i * 2].state = Eg::Damp;
                        self.slots[i * 2 + 1].state = Eg::Damp;
                    } else {
                        self.slots[i * 2 + 1].state = Eg::Release;
                    }
                }
            }
            0x30..=0x35 => { let c = &mut self.ch[reg - 0x30]; c.inst = v >> 4; c.vol = v & 15; }
            _ => {}
        }
    }

    pub fn run_until(&mut self, end: u64, blip: &mut Blip) {
        while self.next < end {
            let t = self.next;
            let m = self.sample() as f32;
            if m != self.level { blip.add(t, (m - self.level) * self.gain); self.level = m; }
            self.next += 36;
            self.time = t;
        }
        self.time = self.time.max(end);
    }

    #[inline]
    fn to_linear(&self, h: u16, eg: u16, tll: u16, am: u16) -> i32 {
        if eg > EG_MAX { return 0; }
        let att = (eg + tll + am).min(EG_MUTE) << 4;
        let i = h as u32 + att as u32;
        let tv = self.t.exp[((i & 0xFF) ^ 0xFF) as usize] as i32 + 1024;
        let sh = (i & 0x7F00) >> 8;
        let res = if sh > 15 { 0 } else { tv >> sh };
        (if i & 0x8000 != 0 { !res } else { res }) << 1
    }

    fn rate(op: &Op, state: Eg, key: bool, carrier: bool, sus: bool) -> u8 {
        if !carrier && !key { return 0; }
        match state {
            Eg::Attack => op.ar,
            Eg::Decay => op.dr,
            Eg::Sustain => if op.eg { 0 } else { op.rr },
            Eg::Release => if sus { 5 } else if op.eg { op.rr } else { 7 },
            Eg::Damp => DAMP_RATE,
        }
    }

    /// One slot's envelope step (emu2413's calc_envelope); returns true when a carrier's damp phase ended (the
    /// channel's phases restart).
    fn envelope(s: &mut Slot, op: &Op, ch: &Chan, carrier: bool, counter: u16) -> bool {
        let rks = if op.kr { (ch.blk << 1 | ch.fnum >> 8) as u8 } else { (ch.blk >> 1) as u8 };
        let sus = carrier && ch.sus;
        let p = Self::rate(op, s.state, ch.key, carrier, sus);
        let (rate_h, rate_l, shift) = if p == 0 {
            (0u8, 0u8, 0u32)
        } else {
            let h = (p + (rks >> 2)).min(15);
            let sh = if s.state == Eg::Attack { if 0 < h && h < 12 { 13 - h } else { 0 } } else if h < 13 { 13 - h } else { 0 };
            (h, rks & 3, sh as u32)
        };
        let mask = (1u16 << shift) - 1;
        let c = counter;
        if s.state == Eg::Attack {
            if s.eg > 0 && rate_h > 0 && (c & mask & !3) == 0 {
                let step = match rate_h {
                    12 => 4 - EG_STEPS[rate_l as usize][((c & 0xC) >> 1) as usize],
                    13 => 3 - EG_STEPS[rate_l as usize][((c & 0xC) >> 1) as usize],
                    14 => 2 - EG_STEPS[rate_l as usize][((c & 0xC) >> 1) as usize],
                    0 | 15 => 0,
                    _ => if EG_STEPS[rate_l as usize][((c >> shift) & 7) as usize] != 0 { 4 } else { 0 },
                };
                if step > 0 { s.eg = (s.eg as i32 - (s.eg >> step) as i32 - 1).max(0) as u16; }
            }
        } else if rate_h > 0 && (c & mask) == 0 {
            let step = match rate_h {
                13 => EG_STEPS[rate_l as usize][(((c & 0xC) >> 1) | (c & 1)) as usize],
                14 => EG_STEPS[rate_l as usize][((c & 0xC) >> 1) as usize] + 1,
                15 => 2,
                _ => EG_STEPS[rate_l as usize][((c >> shift) & 7) as usize],
            };
            s.eg = (s.eg + step as u16).min(EG_MUTE);
        }
        let mut restart = false;
        match s.state {
            Eg::Damp => {
                if s.eg >= EG_MAX && (c & mask) == 0 {
                    if (op.ar + (rks >> 2)).min(15) == 15 { s.state = Eg::Decay; s.eg = 0; } else { s.state = Eg::Attack; }
                    restart = carrier;
                }
            }
            Eg::Attack => if s.eg == 0 { s.state = Eg::Decay },
            Eg::Decay => if (s.eg >> 3) as u8 == op.sl { s.state = Eg::Sustain },
            _ => {}
        }
        restart
    }

    #[inline]
    fn phase(s: &mut Slot, op: &Op, ch: &Chan, pm_phase: u32) {
        let pm = if op.pm { PM[((ch.fnum >> 6) & 7) as usize][((pm_phase >> 10) & 7) as usize] } else { 0 };
        let inc = ((((ch.fnum & 0x1FF) as i32 * 2 + pm) as u32 * ML[op.ml as usize]) << ch.blk) >> 2;
        s.phase = s.phase.wrapping_add(inc) & 0x7FFFF;
        s.pg_out = s.phase >> 9;
    }

    /// The next 49.7 kHz sample: the sum of the six channels (in Game_Music_Emu's polarity).
    fn sample(&mut self) -> i32 {
        self.pm_phase = self.pm_phase.wrapping_add(1);
        self.am_phase = self.am_phase.wrapping_add(1);
        let am_idx = (self.am_phase >> 6) % 210;
        // the tremolo: up 0..13 (8 steps each, 3 at the top), down again
        let lfo_am = if am_idx < 104 { am_idx / 8 } else if am_idx < 107 { 13 } else if am_idx < 203 { 12 - (am_idx - 107) / 8 } else { 0 } as u16;
        self.eg_counter = self.eg_counter.wrapping_add(1);
        let counter = self.eg_counter;
        let mut sum = 0;
        for c in 0..6 {
            let ch = self.ch[c];
            let [mop, cop] = self.patches[ch.inst as usize];
            let (mi, ci) = (c * 2, c * 2 + 1);
            // a silent, released channel: nothing to compute until its next key-on
            if self.slots[ci].state == Eg::Release && self.slots[ci].eg >= EG_MUTE { continue; }
            let mut ms = self.slots[mi];
            let mut cs = self.slots[ci];
            Self::envelope(&mut ms, &mop, &ch, false, counter);
            Self::phase(&mut ms, &mop, &ch, self.pm_phase);
            // a carrier leaving its damp phase restarts both operators' phases
            if Self::envelope(&mut cs, &cop, &ch, true, counter) { cs.phase = 0; ms.phase = 0; }
            Self::phase(&mut cs, &cop, &ch, self.pm_phase);
            let f4 = ((ch.fnum >> 5) & 15) as usize;
            let blk = ch.blk as usize;
            let m_tll = self.t.ksl[blk][f4][mop.kl as usize] + mop.tl as u16 * 2;
            let c_tll = self.t.ksl[blk][f4][cop.kl as usize] + ch.vol as u16 * 8;
            // modulator with feedback
            let fb = if mop.fb > 0 { (ms.out[1] + ms.out[0]) >> (9 - mop.fb) } else { 0 };
            let h = self.t.wave[mop.ws as usize][((ms.pg_out as i32 + fb) & 1023) as usize];
            let mo = self.to_linear(h, ms.eg, m_tll, if mop.am { lfo_am } else { 0 });
            ms.out = [mo, ms.out[0]];
            let h = self.t.wave[cop.ws as usize][((cs.pg_out as i32 + 2 * (mo >> 1)) & 1023) as usize];
            let co = self.to_linear(h, cs.eg, c_tll, if cop.am { lfo_am } else { 0 });
            cs.out = [co, cs.out[0]];
            self.slots[mi] = ms;
            self.slots[ci] = cs;
            sum += co >> 1;
        }
        sum
    }
}
