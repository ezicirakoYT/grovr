//! The two-operator Yamaha FM chips: YM3526 (OPL), YM3812 (OPL2, four waveforms), Y8950 (OPL with an ADPCM unit,
//! here without it), YMF262 (OPL3: two register banks, 18 channels, eight waveforms, 4-operator pairs, stereo)
//! and YM2413 (OPLL: 9 channels playing 15 built-in instruments or one user instrument, with a rhythm mode).
//! One sample per clock / 72 (OPL3: clock / 288); envelopes every sample, the fixed AM (3.7 Hz) and vibrato
//! (6.1 Hz) LFOs, and the rhythm section built from channels 7-9 with the noise generator.
use super::fm::{self, eff_rate, Env, St};
use super::Chip;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind { Ym3526, Ym3812, Y8950, Ymf262 }

#[derive(Clone, Copy, Default)]
struct Op { am: bool, vib: bool, egt: bool, ksr: bool, mul: u8, ksl: u8, tl: u8, ar: u8, dr: u8, sl: u8, rr: u8, ws: u8, env: Env, phase: u32, step: u32, key: u8 }

#[derive(Clone, Copy, Default)]
struct Ch { op: [Op; 2], fnum: u16, block: u8, fb: u8, cnt: u8, out: u8, fbm: [i32; 2], key: bool, dirty: bool }

/// OPL key scaling: attenuation in 0.75 dB steps for 6 dB / octave by block and the top 4 F-number bits.
fn ksl_atten(block: u32, f4: u32) -> u32 {
    const T: [i32; 16] = [0, 24, 32, 37, 40, 43, 45, 47, 48, 50, 51, 52, 53, 54, 55, 56];
    (T[f4 as usize & 15] - 8 * (7 - block as i32)).max(0) as u32
}

fn mul2(m: u8) -> u32 { let v = (((m & 0xe) as u32) | ((0xc2aa >> m) & 1)) * 2; if v == 0 { 1 } else { v } }

/// Phase step from a 10-bit F-number and block (OPL), with the vibrato offset.
fn opl_step(fnum: u32, block: u32, mul: u8, pm: i32) -> u32 {
    let f = ((((fnum << 2) as i32) + ((pm * ((fnum >> 7) & 7) as i32) >> 1)) & 0xfff) as u32;
    (((f << block) >> 2) * mul2(mul)) >> 1
}

/// The LFOs and the noise generator shared by OPL and OPLL.
#[derive(Default)]
struct Lfo { am_cnt: u32, pm_cnt: u32, noise: u32 }

impl Lfo {
    /// (AM attenuation, PM value) for this sample; `deep_am` / `deep_pm` pick 4.8 dB / 14 cents (else 1 dB / 7).
    fn clock(&mut self, deep_am: bool, deep_pm: bool) -> (u32, i32) {
        self.noise = (self.noise << 1) | (((self.noise >> 23) ^ (self.noise >> 9) ^ (self.noise >> 8) ^ (self.noise >> 1)) & 1);
        let a = self.am_cnt;
        self.am_cnt += 1;
        if a >= 210 * 64 - 1 { self.am_cnt = 0; }
        let shift = if deep_am { 7 } else { 9 };
        let am = (if a < 105 * 64 { a } else { 210 * 64 + 63 - a }) >> shift;
        let p = self.pm_cnt;
        self.pm_cnt = self.pm_cnt.wrapping_add(1);
        const PM: [i32; 8] = [8, 4, 0, -4, -8, -4, 0, 4];
        (am, PM[((p >> 10) & 7) as usize] >> if deep_pm { 0 } else { 1 })
    }
    fn bit(&self) -> u32 { (self.noise >> 23) & 1 }
}

/// The rhythm section's outputs (bass drum, hi-hat + snare, tom + cymbal) from channels 6, 7, 8's operators.
fn rhythm(t: &fm::Tabs, ch: &mut [Ch], att: &[[u32; 2]; 3], noise: u32, rshift: u32, ws: [[usize; 2]; 3]) -> i32 {
    let p13 = ch[7].op[0].phase >> 10;
    let p17 = ch[8].op[1].phase >> 10;
    let sel = (((p13 >> 2) ^ (p13 >> 7)) & 1) | ((p13 >> 3) & 1) | (((p17 >> 5) ^ (p17 >> 3)) & 1);
    // bass drum: channel 6 as a 2-op channel (AM connection ignores op 1)
    let c6 = &mut ch[6];
    let m = if c6.fb != 0 { (c6.fbm[0] + c6.fbm[1]) >> (10 - c6.fb) } else { 0 };
    let o1 = t.op(ws[0][0], (c6.op[0].phase >> 10).wrapping_add(m as u32), att[0][0]);
    c6.fbm = [c6.fbm[1], o1];
    let md = if c6.cnt & 1 != 0 { 0 } else { o1 >> 1 };
    let bd = t.op(ws[0][1], (c6.op[1].phase >> 10).wrapping_add(md as u32), att[0][1]) >> rshift;
    let hh_ph = (sel << 9) | (0xd0 >> (2 * (noise ^ sel)));
    let hh = t.op(ws[1][0], hh_ph, att[1][0]) >> rshift;
    let sd_ph = (0x100 << ((p13 >> 8) & 1)) ^ (noise << 8);
    let sd = t.op(ws[1][1], sd_ph, att[1][1]) >> rshift;
    let tom = t.op(ws[2][0], ch[8].op[0].phase >> 10, att[2][0]) >> rshift;
    let cy = t.op(ws[2][1], 0x100 | (sel << 9), att[2][1]) >> rshift;
    2 * (bd + (hh + sd).clamp(-32768, 32767) + (tom + cy).clamp(-32768, 32767))
}

pub struct Opl {
    kind: Kind,
    ch: [Ch; 18],
    wse: bool,
    nts: bool,
    bd: u8,
    new: bool,
    four: u8,
    lfo: Lfo,
    fast: bool,
}

impl Opl {
    pub fn new(kind: Kind) -> Opl {
        let mut ch = [Ch::default(); 18];
        for c in &mut ch { c.out = 0x0f; c.dirty = true; }
        Opl { kind, ch, wse: false, nts: false, bd: 0, new: false, four: 0, lfo: Lfo { noise: 1, ..Default::default() }, fast: false }
    }
    fn nch(&self) -> usize { if self.kind == Kind::Ymf262 { 18 } else { 9 } }
    fn prepare(&mut self, c: usize) {
        let nts = self.nts as u32;
        let ch = &mut self.ch[c];
        let (f, b) = (ch.fnum as u32, ch.block as u32);
        let kc = (b << 1) | ((f >> (9 - nts)) & 1);
        for o in &mut ch.op {
            let ksr = kc >> if o.ksr { 0 } else { 2 };
            o.env.rate = [0, eff_rate(o.ar as u32 * 4, ksr), eff_rate(o.dr as u32 * 4, ksr), if o.egt { 0 } else { eff_rate(o.rr as u32 * 4, ksr) }, eff_rate(o.rr as u32 * 4, ksr)];
            let sl = o.sl as u32;
            o.env.sl = (sl | ((sl + 1) & 0x10)) << 5;
            o.step = opl_step(f, b, o.mul, 0);
        }
        ch.dirty = false;
    }
    fn tl(o: &Op, f: u32, b: u32) -> u32 {
        let k = [0u32, 2, 1, 3][o.ksl as usize & 3];
        ((o.tl as u32) << 3) + if k != 0 { ksl_atten(b, f >> 6) << k } else { 0 }
    }
    fn set_key(&mut self, c: usize, op: usize, bit: u8, on: bool) {
        if self.ch[c].dirty { self.prepare(c); }
        let o = &mut self.ch[c].op[op];
        let was = o.key != 0;
        if on { o.key |= bit } else { o.key &= !bit }
        if o.key != 0 && !was { if o.env.attack(false) { o.phase = 0; } } else if o.key == 0 && was { o.env.release(); }
    }
    fn wave(&self, o: &Op) -> usize {
        match self.kind {
            Kind::Ymf262 => if self.new { o.ws as usize & 7 } else { o.ws as usize & 3 },
            Kind::Ym3812 => if self.wse { o.ws as usize & 3 } else { 0 },
            _ => 0,
        }
    }
}

impl Chip for Opl {
    fn skip(&mut self, n: usize) { self.fast = true; super::skip_by_render(self, n); self.fast = false; }
    fn write(&mut self, port: u8, r: u8, v: u8) {
        let bank = if self.kind == Kind::Ymf262 { (port & 1) as usize } else { 0 };
        if bank == 1 && r == 0x04 { self.four = v & 0x3f; return; }
        if bank == 1 && r == 0x05 { self.new = v & 1 != 0; return; }
        match r {
            0x01 if bank == 0 => self.wse = v & 0x20 != 0,
            0x08 if bank == 0 => self.nts = v & 0x40 != 0,
            0x20..=0x95 | 0xe0..=0xf5 => {
                let o = (r & 0x1f) as usize;
                if o & 7 >= 6 || o >= 0x16 { return; }
                let c = (o / 8) * 3 + (o & 7) % 3 + 9 * bank;
                let op = &mut self.ch[c].op[(o & 7) / 3];
                match r & 0xe0 {
                    0x20 => { op.am = v & 0x80 != 0; op.vib = v & 0x40 != 0; op.egt = v & 0x20 != 0; op.ksr = v & 0x10 != 0; op.mul = v & 15; }
                    0x40 => { op.ksl = v >> 6; op.tl = v & 0x3f; }
                    0x60 => { op.ar = v >> 4; op.dr = v & 15; }
                    0x80 => { op.sl = v >> 4; op.rr = v & 15; }
                    _ => op.ws = v & 7,
                }
                self.ch[c].dirty = true;
            }
            0xa0..=0xa8 => { let c = &mut self.ch[(r - 0xa0) as usize + 9 * bank]; c.fnum = (c.fnum & 0x300) | v as u16; c.dirty = true; }
            0xb0..=0xb8 => {
                let c = (r - 0xb0) as usize + 9 * bank;
                { let ch = &mut self.ch[c]; ch.fnum = (ch.fnum & 0xff) | ((v as u16 & 3) << 8); ch.block = (v >> 2) & 7; ch.dirty = true; }
                let on = v & 0x20 != 0;
                if on != self.ch[c].key {
                    self.ch[c].key = on;
                    self.set_key(c, 0, 1, on);
                    self.set_key(c, 1, 1, on);
                }
            }
            0xbd if bank == 0 => {
                self.bd = v;
                let rh = v & 0x20 != 0;
                // BD: both ops of ch 6; HH: ch 7 op 0; SD: ch 7 op 1; TOM: ch 8 op 0; CY: ch 8 op 1
                self.set_key(6, 0, 2, rh && v & 0x10 != 0);
                self.set_key(6, 1, 2, rh && v & 0x10 != 0);
                self.set_key(7, 0, 2, rh && v & 0x01 != 0);
                self.set_key(7, 1, 2, rh && v & 0x08 != 0);
                self.set_key(8, 0, 2, rh && v & 0x04 != 0);
                self.set_key(8, 1, 2, rh && v & 0x02 != 0);
            }
            0xc0..=0xc8 => {
                let c = &mut self.ch[(r - 0xc0) as usize + 9 * bank];
                c.fb = (v >> 1) & 7;
                c.cnt = v & 1;
                c.out = if self.kind == Kind::Ymf262 { v >> 4 } else { 0x0f };
            }
            _ => {}
        }
    }
    fn render(&mut self, out: &mut [[f32; 2]]) {
        let t = fm::tabs();
        let nch = self.nch();
        let rhythm_on = self.bd & 0x20 != 0;
        for o in out.iter_mut() {
            let (am, pm) = self.lfo.clock(self.bd & 0x80 != 0, self.bd & 0x40 != 0);
            let mut att = [[0x3ffu32; 2]; 18];
            let mut idle = 0u32;
            for c in 0..nch {
                if self.ch[c].dirty { self.prepare(c); }
                // a silent, settled channel is skipped (the rhythm channels' phases feed the drums, so not those)
                if !(rhythm_on && (6..9).contains(&c)) && fm::idle(&[&self.ch[c].op[0].env, &self.ch[c].op[1].env], &self.ch[c].fbm) { idle |= 1 << c; continue; }
                let (f, b) = (self.ch[c].fnum as u32, self.ch[c].block as u32);
                for k in 0..2 {
                    let op = &mut self.ch[c].op[k];
                    op.env.clock(0);
                    let st = if op.vib && pm != 0 { opl_step(f, b, op.mul, pm) } else { op.step };
                    op.phase = op.phase.wrapping_add(st) & 0xfffff;
                    att[c][k] = op.env.out(Self::tl(op, f, b), if op.am { am } else { 0 });
                }
            }
            let (mut l, mut r) = (0i32, 0i32);
            let mut c = 0;
            while c < nch {
                let bank_c = c % 9;
                let four = self.new && bank_c < 3 && self.four >> (bank_c + 3 * (c / 9)) & 1 != 0;
                if self.fast {
                    if rhythm_on && c == 6 {
                        let w = self.wave(&self.ch[6].op[0]);
                        let (fb, ph) = (self.ch[6].fb as u32, self.ch[6].op[0].phase >> 10);
                        fm::feed(t, w, fb, &mut self.ch[6].fbm, ph, att[6][0]);
                        c = 9;
                        continue;
                    }
                    let second = self.new && (3..6).contains(&bank_c) && self.four >> (bank_c - 3 + 3 * (c / 9)) & 1 != 0;
                    if idle >> c & 1 == 0 && !second {
                        let w = self.wave(&self.ch[c].op[0]);
                        let (fb, ph) = (self.ch[c].fb as u32, self.ch[c].op[0].phase >> 10);
                        fm::feed(t, w, fb, &mut self.ch[c].fbm, ph, att[c][0]);
                    }
                    c += 1;
                    continue;
                }
                if rhythm_on && c == 6 {
                    let ws: [[usize; 2]; 3] = [6, 7, 8].map(|k| [self.wave(&self.ch[k].op[0]), self.wave(&self.ch[k].op[1])]);
                    let a3 = [att[6], att[7], att[8]];
                    let noise = self.lfo.bit();
                    let v = rhythm(t, &mut self.ch, &a3, noise, 1, ws);
                    let mask = self.ch[6].out;
                    let both = self.kind != Kind::Ymf262 || !self.new;
                    if both || mask & 5 != 0 { l += v; }
                    if both || mask & 10 != 0 { r += v; }
                    c = 9;
                    continue;
                }
                let (v, mask) = if four {
                    let (a, b) = (c, c + 3);
                    let alg = 8 + ((self.ch[a].cnt << 1) | self.ch[b].cnt) as usize;
                    let ph = [self.ch[a].op[0].phase >> 10, self.ch[a].op[1].phase >> 10, self.ch[b].op[0].phase >> 10, self.ch[b].op[1].phase >> 10];
                    let w = [self.wave(&self.ch[a].op[0]), self.wave(&self.ch[a].op[1]), self.wave(&self.ch[b].op[0]), self.wave(&self.ch[b].op[1])];
                    let at = [att[a][0], att[a][1], att[b][0], att[b][1]];
                    let fb = self.ch[a].fb as u32;
                    let mask = self.ch[a].out;
                    (fm::alg4(t, alg, fb, &mut self.ch[a].fbm, ph, at, w, 1, 32767, None), mask)
                } else if self.new && bank_c >= 3 && bank_c < 6 && self.four >> (bank_c - 3 + 3 * (c / 9)) & 1 != 0 {
                    (0, 0) // the second half of a 4-op pair
                } else if idle >> c & 1 != 0 {
                    (0, 0)
                } else {
                    let ch = &self.ch[c];
                    let ph = [ch.op[0].phase >> 10, ch.op[1].phase >> 10];
                    let w = [self.wave(&ch.op[0]), self.wave(&ch.op[1])];
                    let (cnt, fb, mask) = (ch.cnt, ch.fb as u32, ch.out);
                    (fm::alg2(t, cnt, fb, &mut self.ch[c].fbm, ph, att[c], w, 1, 32767), mask)
                };
                let both = self.kind != Kind::Ymf262 || !self.new;
                if both || mask & 5 != 0 { l += v; }
                if both || mask & 10 != 0 { r += v; }
                c += 1;
            }
            *o = [l.clamp(-32768, 32767) as f32 / 32768.0, r.clamp(-32768, 32767) as f32 / 32768.0];
        }
    }
}

/// The YM2413's instruments: 15 melodic, then bass drum, hi-hat / snare, tom / cymbal (8 bytes each, as the user
/// instrument registers 0-7).
const OPLL_ROM: [[u8; 8]; 18] = [
    [0x71, 0x61, 0x1e, 0x17, 0xd0, 0x78, 0x00, 0x17], [0x13, 0x41, 0x1a, 0x0d, 0xd8, 0xf7, 0x23, 0x13],
    [0x13, 0x01, 0x99, 0x00, 0xf2, 0xc4, 0x21, 0x23], [0x11, 0x61, 0x0e, 0x07, 0x8d, 0x64, 0x70, 0x27],
    [0x32, 0x21, 0x1e, 0x06, 0xe1, 0x76, 0x01, 0x28], [0x31, 0x22, 0x16, 0x05, 0xe0, 0x71, 0x00, 0x18],
    [0x21, 0x61, 0x1d, 0x07, 0x82, 0x81, 0x11, 0x07], [0x33, 0x21, 0x2d, 0x13, 0xb0, 0x70, 0x00, 0x07],
    [0x61, 0x61, 0x1b, 0x06, 0x64, 0x65, 0x10, 0x17], [0x41, 0x61, 0x0b, 0x18, 0x85, 0xf0, 0x81, 0x07],
    [0x33, 0x01, 0x83, 0x11, 0xea, 0xef, 0x10, 0x04], [0x17, 0xc1, 0x24, 0x07, 0xf8, 0xf8, 0x22, 0x12],
    [0x61, 0x50, 0x0c, 0x05, 0xd2, 0xf5, 0x40, 0x42], [0x01, 0x01, 0x55, 0x03, 0xe9, 0x90, 0x03, 0x02],
    [0x41, 0x41, 0x89, 0x03, 0xf1, 0xe4, 0xc0, 0x13],
    [0x01, 0x01, 0x18, 0x0f, 0xdf, 0xf8, 0x6a, 0x6d], [0x01, 0x01, 0x00, 0x00, 0xc8, 0xd8, 0xa7, 0x68],
    [0x05, 0x01, 0x00, 0x00, 0xf8, 0xaa, 0x59, 0x55],
];

#[derive(Clone, Copy, Default)]
struct LCh { fnum: u16, block: u8, sus: bool, key: bool, inst: u8, vol: u8, op: [Op; 2], fbm: [i32; 2], rkey: [bool; 2], tl: [u32; 2], fb: u32, dirty: bool }

pub struct Opll {
    user: [u8; 8],
    rhythm: u8,
    ch: [LCh; 9],
    lfo: Lfo,
    fast: bool,
}

impl Opll {
    pub fn new() -> Opll { Opll { user: [0; 8], rhythm: 0, ch: [LCh { dirty: true, ..Default::default() }; 9], lfo: Lfo { noise: 1, ..Default::default() }, fast: false } }
    fn patch(&self, c: usize) -> [u8; 8] {
        if self.rhythm & 0x20 != 0 && c >= 6 { return OPLL_ROM[15 + c - 6]; }
        let i = self.ch[c].inst;
        if i == 0 { self.user } else { OPLL_ROM[i as usize - 1] }
    }
    /// The attenuation-free parts of operator k of channel c: rates, sustain, total level, step, waveform.
    fn setup(&self, c: usize, k: usize) -> (Op, u32) {
        let p = self.patch(c);
        let ch = &self.ch[c];
        let (f, b) = (ch.fnum as u32, ch.block as u32);
        let mut o = ch.op[k];
        let b0 = p[k];
        o.am = b0 & 0x80 != 0;
        o.vib = b0 & 0x40 != 0;
        o.egt = b0 & 0x20 != 0;
        o.ksr = b0 & 0x10 != 0;
        o.mul = b0 & 15;
        let ksl = (if k == 0 { p[2] } else { p[3] }) >> 6;
        o.ws = if k == 0 { (p[3] >> 3) & 1 } else { (p[3] >> 4) & 1 };
        o.ar = p[4 + k] >> 4;
        o.dr = p[4 + k] & 15;
        o.sl = p[6 + k] >> 4;
        o.rr = p[6 + k] & 15;
        let rh = self.rhythm & 0x20 != 0 && c >= 7;
        let tl = if k == 1 || rh { (if k == 0 { ch.inst } else { ch.vol }) as u32 * 4 } else { (p[2] & 0x3f) as u32 };
        let tl = (tl << 3) + if ksl != 0 { ksl_atten(b, f >> 5) << ksl } else { 0 };
        let kc = (b << 1) | (f >> 8);
        let ksr = kc >> if o.ksr { 0 } else { 2 };
        const DP: u8 = 48;
        const RR: u8 = 28;
        const RS: u8 = 20;
        let (sus_r, rel_r) = if o.egt { (0, if ch.sus { RS } else { eff_rate(o.rr as u32 * 4, ksr) }) } else { (eff_rate(o.rr as u32 * 4, ksr), if ch.sus { RS } else { RR }) };
        o.env.rate = [DP, eff_rate(o.ar as u32 * 4, ksr), eff_rate(o.dr as u32 * 4, ksr), sus_r, rel_r];
        let sl = o.sl as u32;
        o.env.sl = (sl | ((sl + 1) & 0x10)) << 5;
        o.step = opl_step(f << 1, b, o.mul, 0);
        (o, tl)
    }
    fn fb(&self, c: usize) -> u32 { (self.patch(c)[3] & 7) as u32 }
    fn touch(&mut self, c: usize) {
        self.ch[c].dirty = true;
        self.ch[c].fb = self.fb(c);
    }
    fn key(&mut self, c: usize, k: usize, on: bool) {
        let (mut o, tl) = self.setup(c, k);
        self.ch[c].tl[k] = tl;
        let was = o.key != 0;
        o.key = on as u8;
        if on && !was { o.env.st = St::Depress; } else if !on && was { o.env.release(); }
        self.ch[c].op[k] = o;
    }
}

impl Chip for Opll {
    fn write(&mut self, _port: u8, r: u8, v: u8) {
        match r {
            0x00..=0x07 => { self.user[r as usize] = v; for c in 0..9 { self.touch(c); } }
            0x0e => {
                let old = self.rhythm;
                self.rhythm = v & 0x3f;
                for c in 6..9 { self.touch(c); }
                let on = v & 0x20 != 0;
                // BD (bit 4): ch 6 both; HH (bit 0): ch 7 op 0; SD (bit 3): ch 7 op 1; TOM (bit 2): ch 8 op 0; CY (bit 1): ch 8 op 1
                for (c, k, bit) in [(6, 0, 4), (6, 1, 4), (7, 0, 0), (7, 1, 3), (8, 0, 2), (8, 1, 1)] {
                    let want = (on && v >> bit & 1 != 0) || self.ch[c].key;
                    let had = (old & 0x20 != 0 && old >> bit & 1 != 0) || self.ch[c].key;
                    self.ch[c].rkey[k] = on && v >> bit & 1 != 0;
                    if want != had { self.key(c, k, want); }
                }
            }
            0x10..=0x18 => { let c = &mut self.ch[(r - 0x10) as usize]; c.fnum = (c.fnum & 0x100) | v as u16; self.touch((r - 0x10) as usize); }
            0x20..=0x28 => {
                let ci = (r - 0x20) as usize;
                let c = &mut self.ch[ci];
                c.fnum = (c.fnum & 0xff) | ((v as u16 & 1) << 8);
                c.block = (v >> 1) & 7;
                c.sus = v & 0x20 != 0;
                let on = v & 0x10 != 0;
                self.touch(ci);
                let c = &mut self.ch[ci];
                if on != c.key {
                    c.key = on;
                    let rk = c.rkey;
                    for k in 0..2 { if !rk[k] { self.key(ci, k, on); } }
                }
            }
            0x30..=0x38 => { let c = &mut self.ch[(r - 0x30) as usize]; c.inst = v >> 4; c.vol = v & 15; self.touch((r - 0x30) as usize); }
            _ => {}
        }
    }
    fn skip(&mut self, n: usize) { self.fast = true; super::skip_by_render(self, n); self.fast = false; }
    fn render(&mut self, out: &mut [[f32; 2]]) {
        let t = fm::tabs();
        let rh = self.rhythm & 0x20 != 0;
        for o in out.iter_mut() {
            let (am, pm) = self.lfo.clock(true, true);
            let mut att = [[0x3ffu32; 2]; 9];
            let mut idle = 0u32;
            for c in 0..9 {
                if self.ch[c].dirty {
                    for k in 0..2 { let (op, tl) = self.setup(c, k); self.ch[c].op[k] = op; self.ch[c].tl[k] = tl; }
                    self.ch[c].dirty = false;
                }
                let ch = &mut self.ch[c];
                if !(rh && c >= 6) && fm::idle(&[&ch.op[0].env, &ch.op[1].env], &ch.fbm) { idle |= 1 << c; continue; }
                let (f, b) = ((ch.fnum as u32) << 1, ch.block as u32);
                for k in 0..2 {
                    let op = &mut ch.op[k];
                    if op.env.clock(0) && op.env.attack(false) { op.phase = 0; }
                    let st = if op.vib && pm != 0 { opl_step(f, b, op.mul, pm) } else { op.step };
                    op.phase = op.phase.wrapping_add(st) & 0xfffff;
                    att[c][k] = op.env.out(ch.tl[k], if op.am { am } else { 0 });
                }
            }
            let mut s = 0i32;
            for c in 0..if rh { 6 } else { 9 } {
                if idle >> c & 1 != 0 { continue; }
                let fb = self.ch[c].fb;
                let ch = &mut self.ch[c];
                let ph = [ch.op[0].phase >> 10, ch.op[1].phase >> 10];
                let w = [ch.op[0].ws as usize, ch.op[1].ws as usize];
                if self.fast || (att[c][1] >= 0x380 && ch.fbm == [0, 0]) { fm::feed(t, w[0], fb, &mut ch.fbm, ph[0], att[c][0]); continue; }
                s += fm::alg2(t, 0, fb, &mut ch.fbm, ph, att[c], w, 1, 32767);
            }
            if rh {
                if self.fast {
                    let ch = &mut self.ch[6];
                    let (w, fb, ph) = (ch.op[0].ws as usize, ch.fb, ch.op[0].phase >> 10);
                    fm::feed(t, w, fb, &mut ch.fbm, ph, att[6][0]);
                } else {
                    let mut chs = [Ch::default(); 9];
                    for c in 6..9 { chs[c] = Ch { op: self.ch[c].op, fb: if c == 6 { self.ch[6].fb as u8 } else { 0 }, fbm: self.ch[c].fbm, ..Default::default() }; }
                    let a3 = [att[6], att[7], att[8]];
                    let ws = [6, 7, 8].map(|c| [self.ch[c].op[0].ws as usize, self.ch[c].op[1].ws as usize]);
                    s += rhythm(t, &mut chs, &a3, self.lfo.bit(), 1, ws);
                    self.ch[6].fbm = chs[6].fbm;
                }
            }
            let v = s.clamp(-32768, 32767) as f32 / 32768.0;
            *o = [v, v];
        }
    }
}
