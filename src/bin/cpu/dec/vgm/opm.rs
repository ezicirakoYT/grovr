//! YM2151 (OPM): 8 four-operator channels at clock / 64, notes set by key code (octave + note) and key fraction
//! (1/64 semitone), two detunes (DT1 like OPN's, DT2 the coarse 600 / 781 / 950 cents), an LFO with four waveforms
//! (saw, square, triangle, noise) and separate AM / PM depths, and the noise generator that can replace channel 8's
//! last operator. Envelopes and algorithms are the OPN ones (fm.rs).
use super::fm::{self, eff_rate, Env};
use super::Chip;

#[derive(Clone, Copy, Default)]
struct Op { dt1: u8, dt2: u8, mul: u8, tl: u8, ks: u8, ar: u8, d1r: u8, d2r: u8, rr: u8, d1l: u8, am: bool, env: Env, phase: u32, key: bool, kc: u32, step: u32 }

#[derive(Clone, Copy, Default)]
struct Ch { op: [Op; 4], kc: u8, kf: u8, alg: u8, fb: u8, l: bool, r: bool, pms: u8, ams: u8, fbm: [i32; 2], dirty: bool }

pub struct Opm {
    ch: [Ch; 8],
    lfrq: u8,
    pmd: u8,
    amd: u8,
    wave: u8,
    lfo_reset: bool,
    lfo_cnt: u32,
    noise_on: bool,
    nfrq: u8,
    nlfsr: u32,
    ncnt: u32,
    nstate: u32,
    lfo_noise: [u8; 256],
    eg: u32,
    fast: bool,
}

const SLOT: [usize; 4] = [0, 2, 1, 3]; // register order M1, M2, C1, C2 = S1, S3, S2, S4

/// Phase step (20-bit phase per sample) of a key code / fraction, `delta` in 1/64 semitones, at any clock (the
/// sample rate scales with the clock, so the step doesn't depend on it): A4 = key code 0x4A = 440 Hz at 3.579545 MHz.
fn kc_step(kc: u8, kf: u8, delta: i32) -> u32 {
    static T: std::sync::OnceLock<[u32; 768]> = std::sync::OnceLock::new();
    const K: f64 = 440.0 * 1048576.0 * 64.0 / 3579545.0;
    let t = T.get_or_init(|| std::array::from_fn(|f| (K * (f as f64 / 768.0).exp2() * 256.0).round() as u32));
    let oct = (kc >> 4) as i32 & 7;
    let code = (kc & 15) as i32;
    let n = code - code / 4; // the unused codes 3, 7, 11, 15 act as the next note
    // in 1/64 semitones from A4, moved up 5 octaves to stay positive
    let u = ((oct - 4) * 12 * 64 + (n - 8) * 64 + kf as i32 + delta + 5 * 768).max(0) as u32;
    let st = ((t[(u % 768) as usize] as u64) << (u / 768).min(12)) >> 13;
    st.min(0x1ffff) as u32
}

impl Opm {
    pub fn new() -> Opm {
        let mut ch = [Ch::default(); 8];
        for c in &mut ch { c.dirty = true; }
        Opm { ch, lfrq: 0, pmd: 0, amd: 0, wave: 0, lfo_reset: false, lfo_cnt: 0, noise_on: false, nfrq: 0, nlfsr: 0, ncnt: 0, nstate: 0, lfo_noise: [0; 256], eg: 0, fast: false }
    }
    fn prepare(&mut self, c: usize, pm: i32) {
        let ch = &mut self.ch[c];
        let kc5 = (ch.kc as u32 >> 2) & 31;
        let pdelta = if ch.pms == 0 { 0 } else if ch.pms < 6 { pm >> (6 - ch.pms) } else { pm << (ch.pms - 5) };
        for o in &mut ch.op {
            o.kc = kc5;
            let ksr = kc5 >> (o.ks ^ 3);
            o.env.rate = [0, eff_rate(o.ar as u32 * 2, ksr), eff_rate(o.d1r as u32 * 2, ksr), eff_rate(o.d2r as u32 * 2, ksr), eff_rate(o.rr as u32 * 4 + 2, ksr)];
            let sl = o.d1l as u32;
            o.env.sl = (sl | ((sl + 1) & 0x10)) << 5;
            const DT2: [i32; 4] = [0, (600 * 64 + 50) / 100, (781 * 64 + 50) / 100, (950 * 64 + 50) / 100];
            let base = kc_step(ch.kc, ch.kf, DT2[o.dt2 as usize] + pdelta) as i32 + fm::detune(o.dt1, kc5);
            let mul = if o.mul == 0 { 1 } else { o.mul as u32 * 2 };
            o.step = ((base & 0x1ffff) as u32 * mul) >> 1;
        }
        ch.dirty = false;
    }
}

impl Chip for Opm {
    fn write(&mut self, _port: u8, r: u8, v: u8) {
        match r {
            0x01 => self.lfo_reset = v & 2 != 0,
            0x08 => {
                let c = (v & 7) as usize;
                if self.ch[c].dirty { self.prepare(c, 0); }
                for s in 0..4 {
                    let on = v >> (3 + s) & 1 != 0;
                    let o = &mut self.ch[c].op[s];
                    if on && !o.key { if o.env.attack(false) { o.phase = 0; } } else if !on && o.key { o.env.release(); }
                    o.key = on;
                }
            }
            0x0f => { self.noise_on = v & 0x80 != 0; self.nfrq = v & 31; }
            0x18 => self.lfrq = v,
            0x19 => if v & 0x80 != 0 { self.pmd = v & 0x7f } else { self.amd = v & 0x7f },
            0x1b => self.wave = v & 3,
            0x20..=0x27 => { let c = &mut self.ch[(r & 7) as usize]; c.l = v & 0x40 != 0; c.r = v & 0x80 != 0; c.fb = (v >> 3) & 7; c.alg = v & 7; }
            0x28..=0x2f => { let c = &mut self.ch[(r & 7) as usize]; c.kc = v & 0x7f; c.dirty = true; }
            0x30..=0x37 => { let c = &mut self.ch[(r & 7) as usize]; c.kf = v >> 2; c.dirty = true; }
            0x38..=0x3f => { let c = &mut self.ch[(r & 7) as usize]; c.pms = (v >> 4) & 7; c.ams = v & 3; c.dirty = true; }
            0x40..=0xff => {
                let c = (r & 7) as usize;
                let o = &mut self.ch[c].op[SLOT[((r >> 3) & 3) as usize]];
                match r & 0xe0 {
                    0x40 => { o.dt1 = (v >> 4) & 7; o.mul = v & 15; }
                    0x60 => o.tl = v & 0x7f,
                    0x80 => { o.ks = v >> 6; o.ar = v & 31; }
                    0xa0 => { o.am = v & 0x80 != 0; o.d1r = v & 31; }
                    0xc0 => { o.dt2 = v >> 6; o.d2r = v & 31; }
                    _ => { o.d1l = v >> 4; o.rr = v & 15; }
                }
                self.ch[c].dirty = true;
            }
            _ => {}
        }
    }
    fn skip(&mut self, n: usize) { self.fast = true; super::skip_by_render(self, n); self.fast = false; }
    fn render(&mut self, out: &mut [[f32; 2]]) {
        let t = fm::tabs();
        for o in out.iter_mut() {
            // noise: the LFSR runs at twice the sample rate, its output latched at the noise frequency
            let nf = (self.nfrq ^ 0x1f) as u32;
            for _ in 0..2 {
                self.nlfsr = (self.nlfsr << 1) | (((self.nlfsr >> 17) ^ (self.nlfsr >> 14) ^ 1) & 1);
                self.ncnt += 1;
                if self.ncnt > nf { self.ncnt = 0; self.nstate = (self.nlfsr >> 17) & 1; }
            }
            // LFO
            self.lfo_cnt = self.lfo_cnt.wrapping_add((0x10 | (self.lfrq as u32 & 15)) << (self.lfrq >> 4));
            if self.lfo_reset { self.lfo_cnt = 0; }
            let lfo = (self.lfo_cnt >> 22) & 0xff;
            self.lfo_noise[((lfo + 1) & 0xff) as usize] = ((self.nlfsr >> 17) & 0xff) as u8;
            let (am_raw, pm_raw): (u32, i32) = match self.wave {
                0 => (lfo ^ 0xff, lfo as u8 as i8 as i32),
                1 => if lfo < 128 { (0xff, 0x7f) } else { (0, -0x80) },
                2 => {
                    let am = if lfo < 128 { 255 - lfo * 2 } else { lfo * 2 - 256 };
                    let pm = if lfo < 64 { lfo as i32 * 2 } else if lfo < 192 { 255 - lfo as i32 * 2 } else { lfo as i32 * 2 - 511 };
                    (am, pm)
                }
                _ => { let n = self.lfo_noise[lfo as usize]; (n as u32, n as i8 as i32) }
            };
            let am = (am_raw * self.amd as u32) >> 7;
            let pm = (pm_raw * self.pmd as i32) >> 7;
            self.eg = self.eg.wrapping_add(1);
            if self.eg & 3 == 3 { self.eg = self.eg.wrapping_add(1); }
            let eg_tick = self.eg & 3 == 0;
            let egc = self.eg >> 2;
            let (mut l, mut r) = (0i32, 0i32);
            for c in 0..8 {
                if self.ch[c].dirty || (self.ch[c].pms != 0 && pm != 0) { self.prepare(c, pm); self.ch[c].dirty = self.ch[c].pms != 0 && pm != 0; }
                let ch = &mut self.ch[c];
                if fm::idle(&[&ch.op[0].env, &ch.op[1].env, &ch.op[2].env, &ch.op[3].env], &ch.fbm) && !(c == 7 && self.noise_on) { continue; }
                let amo = if ch.ams == 0 { 0 } else { am << (ch.ams - 1) };
                let mut ph = [0u32; 4];
                let mut att = [0u32; 4];
                for s in 0..4 {
                    let op = &mut ch.op[s];
                    if eg_tick { op.env.clock(egc); }
                    op.phase = op.phase.wrapping_add(op.step) & 0xfffff;
                    ph[s] = op.phase >> 10;
                    att[s] = op.env.out((op.tl as u32) << 3, if op.am { amo } else { 0 });
                }
                let noise = if c == 7 && self.noise_on {
                    let v = ((att[3] ^ 0x3ff) << 1) as i32;
                    Some(if self.nstate & 1 != 0 { -v } else { v })
                } else { None };
                if self.fast { fm::feed(t, 0, ch.fb as u32, &mut ch.fbm, ph[0], att[0]); continue; }
                if att.iter().all(|&a| a >= 0x380) && ch.fbm == [0, 0] && noise.is_none() { continue; }
                let v = fm::alg4(t, ch.alg as usize, ch.fb as u32, &mut ch.fbm, ph, att, [0; 4], 0, 32767, noise);
                if ch.l { l += v; }
                if ch.r { r += v; }
            }
            *o = [l.clamp(-32768, 32767) as f32 / 32768.0, r.clamp(-32768, 32767) as f32 / 32768.0];
        }
    }
}
