//! What the Yamaha FM chips share: the log-sine / exponent tables the operators are built from, the
//! envelope generator (one 10-bit attenuation, 0.09375 dB per step, clocked by a counter and a 64-rate increment
//! table), the operator output and the 4-operator algorithms. OPN (YM2612/2203/2608/2610), OPM (YM2151), OPL
//! (YM3526/3812, YMF262) and OPLL (YM2413) all use these with their own register maps, rates and clocks.
use std::sync::OnceLock;

/// The waveforms as attenuation (4.8 fixed log2 units, bit 15 = negative), 1024 steps a cycle: 0..8 the OPL3 set
/// (0 is the plain sine every FM chip has).
pub struct Tabs {
    pub wave: [[u16; 1024]; 8],
    /// 2^(i/256) − 1, × 1024
    exp: [u16; 256],
}

pub fn tabs() -> &'static Tabs {
    static T: OnceLock<Tabs> = OnceLock::new();
    T.get_or_init(|| {
        let mut logsin = [0u16; 256];
        for (i, v) in logsin.iter_mut().enumerate() {
            let s = (((2 * i + 1) as f64) * std::f64::consts::PI / 1024.0).sin();
            *v = (-s.log2() * 256.0).round() as u16;
        }
        let mut exp = [0u16; 256];
        for (i, v) in exp.iter_mut().enumerate() { *v = (((i as f64 / 256.0).exp2() - 1.0) * 1024.0).round() as u16; }
        const OFF: u16 = 0x1fff; // attenuation past audibility
        let sine = |i: usize| -> u16 {
            let q = if i & 0x100 != 0 { 255 - (i & 0xff) } else { i & 0xff };
            logsin[q] | if i & 0x200 != 0 { 0x8000 } else { 0 }
        };
        let mut wave = [[0u16; 1024]; 8];
        for i in 0..1024 {
            let s = sine(i);
            wave[0][i] = s;
            wave[1][i] = if i & 0x200 != 0 { OFF } else { s };
            wave[2][i] = s & 0x7fff;
            wave[3][i] = if i & 0x100 != 0 { OFF } else { s & 0x7fff };
            wave[4][i] = if i & 0x200 != 0 { OFF } else { sine((i * 2) & 0x3ff) };
            wave[5][i] = if i & 0x200 != 0 { OFF } else { sine((i * 2) & 0x3ff) & 0x7fff };
            wave[6][i] = if i & 0x200 != 0 { 0x8000 } else { 0 };
            wave[7][i] = if i & 0x200 != 0 { (((1023 - i) as u16) << 3) | 0x8000 } else { (i as u16) << 3 };
        }
        Tabs { wave, exp }
    })
}

impl Tabs {
    /// One operator's 14-bit signed output: waveform `w` at 10-bit phase `idx`, attenuated by `att` (10-bit EG units).
    #[inline(always)]
    pub fn op(&self, w: usize, idx: u32, att: u32) -> i32 {
        let s = self.wave[w & 7][(idx & 1023) as usize] as u32;
        let a = (s & 0x7fff) + (att << 2);
        let sh = a >> 8;
        if sh >= 14 { return 0; }
        let v = (((self.exp[(!a & 0xff) as usize] as u32) | 0x400) << 2) >> sh;
        if s & 0x8000 != 0 { -(v as i32) } else { v as i32 }
    }
}

/// Attenuation increments per rate (6-bit), 8 steps of 4 bits each, lowest nibble first.
const INC: [u32; 64] = [
    0x00000000, 0x00000000, 0x10101010, 0x10101010, 0x10101010, 0x10101010, 0x11101110, 0x11101110,
    0x10101010, 0x10111010, 0x11101110, 0x11111110, 0x10101010, 0x10111010, 0x11101110, 0x11111110,
    0x10101010, 0x10111010, 0x11101110, 0x11111110, 0x10101010, 0x10111010, 0x11101110, 0x11111110,
    0x10101010, 0x10111010, 0x11101110, 0x11111110, 0x10101010, 0x10111010, 0x11101110, 0x11111110,
    0x10101010, 0x10111010, 0x11101110, 0x11111110, 0x10101010, 0x10111010, 0x11101110, 0x11111110,
    0x10101010, 0x10111010, 0x11101110, 0x11111110, 0x10101010, 0x10111010, 0x11101110, 0x11111110,
    0x11111111, 0x21112111, 0x21212121, 0x22212221, 0x22222222, 0x42224222, 0x42424242, 0x44424442,
    0x44444444, 0x84448444, 0x84848484, 0x88848884, 0x88888888, 0x88888888, 0x88888888, 0x88888888,
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum St { Depress = 0, Attack = 1, Decay = 2, Sustain = 3, Release = 4 }

/// One operator's envelope: state, attenuation (0 loud … 0x3ff silent), the effective 6-bit rate of each state and
/// the sustain level.
#[derive(Clone, Copy, Debug)]
pub struct Env {
    pub st: St,
    pub att: u32,
    pub rate: [u8; 5],
    pub sl: u32,
    /// SSG-EG (OPN): enabled, mode bits, inverted output
    pub ssg: u8,
    pub inv: bool,
}

impl Default for Env {
    fn default() -> Self { Env { st: St::Release, att: 0x3ff, rate: [0; 5], sl: 0, ssg: 0, inv: false } }
}

/// min(raw + ksr, 63), 0 staying 0
pub fn eff_rate(raw: u32, ksr: u32) -> u8 { if raw == 0 { 0 } else { (raw + ksr).min(63) as u8 } }

impl Env {
    /// Starts the attack (a key on, or an SSG-EG / depress restart); true when the phase should reset.
    pub fn attack(&mut self, restart: bool) -> bool {
        if self.st == St::Attack { return false; }
        self.st = St::Attack;
        if !restart { self.inv = self.ssg & 8 != 0 && self.ssg & 4 != 0; }
        if self.rate[St::Attack as usize] >= 62 { self.att = 0; }
        !restart
    }
    pub fn release(&mut self) {
        if self.st == St::Release { return; }
        self.st = St::Release;
        if self.inv { self.att = (0x200u32.wrapping_sub(self.att)) & 0x3ff; self.inv = false; }
    }
    /// One envelope clock at counter value `cnt`; true when a depress phase just ended (start the attack).
    #[inline]
    pub fn clock(&mut self, cnt: u32) -> bool {
        if self.st == St::Attack && self.att == 0 { self.st = St::Decay; }
        if self.st == St::Decay && self.att >= self.sl { self.st = St::Sustain; }
        let rate = self.rate[self.st as usize] as u32;
        let shift = rate >> 2;
        let c = cnt << shift;
        if c & 0x7ff != 0 { return false; }
        let bits = (c >> if shift <= 11 { 11 } else { shift }) & 7;
        let inc = (INC[rate as usize] >> (4 * bits)) & 0xf;
        if self.st == St::Attack {
            if rate < 62 { self.att = (self.att as i32 + ((!(self.att as i32)) * inc as i32 >> 4)).max(0) as u32; }
            false
        } else {
            if self.ssg & 8 == 0 { self.att += inc; } else if self.att < 0x200 { self.att += 4 * inc; }
            if self.att >= 0x400 { self.att = 0x3ff; }
            self.st == St::Depress && self.att >= 0x200
        }
    }
    /// SSG-EG (OPN): the repeat / hold / alternate handling once the attenuation crosses 0x200; true: reset phase.
    pub fn ssg_clock(&mut self) -> bool {
        if self.ssg & 8 == 0 { self.inv = false; return false; }
        if self.att & 0x200 == 0 { return false; }
        let mode = self.ssg & 7;
        let mut reset = false;
        if mode & 1 != 0 {
            self.inv = ((mode >> 2) ^ (mode >> 1)) & 1 != 0;
            if self.st != St::Attack { self.att = if self.inv { 0x200 } else { 0x3ff }; }
        } else {
            if mode & 2 != 0 { self.inv = !self.inv; }
            if self.st == St::Decay || self.st == St::Sustain { self.attack(true); }
            reset = mode & 2 == 0;
        }
        if self.st == St::Release { self.att = 0x3ff; }
        reset
    }
    /// The attenuation the operator sounds at: envelope (inverted by SSG-EG) + total level + AM, at most 0x3ff.
    #[inline(always)]
    pub fn out(&self, tl: u32, am: u32) -> u32 {
        let a = if self.inv { 0x200u32.wrapping_sub(self.att) & 0x3ff } else { self.att };
        (a + tl + am).min(0x3ff)
    }
}

/// The 4-operator algorithms (OPN / OPM 0..7, OPL3 4-op 8..11): which output feeds O2, O3, O4 (0 none, 1 O1,
/// 2 O2, 3 O3, 5 O1+O2, 6 O1+O3, 7 O2+O3) and which of O1, O2, O3 are also carriers.
const ALG: [(u8, u8, u8, u8); 12] = [
    (1, 2, 3, 0b000), (0, 5, 3, 0b000), (0, 2, 6, 0b000), (1, 0, 7, 0b000),
    (1, 0, 3, 0b010), (1, 1, 1, 0b110), (1, 0, 0, 0b110), (0, 0, 0, 0b111),
    (1, 2, 3, 0b000), (0, 2, 3, 0b001), (1, 0, 3, 0b010), (0, 2, 0, 0b101),
];

/// One sample of a 4-operator channel. `ph`: the 10-bit phases, `att`: the attenuations, `w`: waveforms, `fb`:
/// feedback depth with the last two O1 outputs in `fbm`; `last` computes O4 (a noise operator on OPM channel 8).
/// The result is shifted right by `rshift` and each carrier sum clamped to ±clip.
#[inline]
#[allow(clippy::too_many_arguments)]
pub fn alg4(t: &Tabs, alg: usize, fb: u32, fbm: &mut [i32; 2], ph: [u32; 4], att: [u32; 4], w: [usize; 4], rshift: u32, clip: i32,
            noise: Option<i32>) -> i32 {
    let m = if fb != 0 { (fbm[0] + fbm[1]) >> (10 - fb) } else { 0 };
    let o1 = t.op(w[0], ph[0].wrapping_add(m as u32), att[0]);
    fbm[0] = fbm[1];
    fbm[1] = o1;
    let (i2, i3, i4, outs) = ALG[alg.min(11)];
    let mut o = [0i32; 8];
    o[1] = o1;
    o[2] = if att[1] >= 0x3ff { 0 } else { t.op(w[1], ph[1].wrapping_add((o[i2 as usize] >> 1) as u32), att[1]) };
    o[5] = o[1] + o[2];
    o[3] = if att[2] >= 0x3ff { 0 } else { t.op(w[2], ph[2].wrapping_add((o[i3 as usize] >> 1) as u32), att[2]) };
    o[6] = o[1] + o[3];
    o[7] = o[2] + o[3];
    let mut r = match noise { Some(n) => n, None => if att[3] >= 0x3ff { 0 } else { t.op(w[3], ph[3].wrapping_add((o[i4 as usize] >> 1) as u32), att[3]) } };
    r >>= rshift;
    for (k, ok) in [1usize, 2, 3].iter().enumerate() {
        if outs >> k & 1 != 0 { r = (r + (o[*ok] >> rshift)).clamp(-clip - 1, clip); }
    }
    r
}

/// Only operator 1 and the feedback memory (when the output isn't needed: a seek, or a channel the DAC replaces).
#[inline]
pub fn feed(t: &Tabs, w: usize, fb: u32, fbm: &mut [i32; 2], ph: u32, att: u32) {
    let m = if fb != 0 { (fbm[0] + fbm[1]) >> (10 - fb) } else { 0 };
    let o1 = if att >= 0x3ff { 0 } else { t.op(w, ph.wrapping_add(m as u32), att) };
    fbm[0] = fbm[1];
    fbm[1] = o1;
}

/// Whether a channel's operators are all silent and settled (released to the bottom, no SSG-EG, no feedback left):
/// nothing about it can change until a key-on, which resets the phases that matter.
#[inline]
pub fn idle(envs: &[&Env], fbm: &[i32; 2]) -> bool {
    *fbm == [0, 0] && envs.iter().all(|e| e.st == St::Release && e.att >= 0x3ff && e.ssg & 8 == 0)
}

/// One sample of a 2-operator channel (OPL / OPLL): FM (alg 0: O1 → O2) or AM (alg 1: O1 + O2).
#[inline]
#[allow(clippy::too_many_arguments)]
pub fn alg2(t: &Tabs, alg: u8, fb: u32, fbm: &mut [i32; 2], ph: [u32; 2], att: [u32; 2], w: [usize; 2], rshift: u32, clip: i32) -> i32 {
    let m = if fb != 0 { (fbm[0] + fbm[1]) >> (10 - fb) } else { 0 };
    let o1 = if att[0] >= 0x3ff { 0 } else { t.op(w[0], ph[0].wrapping_add(m as u32), att[0]) };
    fbm[0] = fbm[1];
    fbm[1] = o1;
    let md = if alg & 1 != 0 { 0 } else { o1 >> 1 };
    let mut r = if att[1] >= 0x3ff { 0 } else { t.op(w[1], ph[1].wrapping_add(md as u32), att[1]) } >> rshift;
    if alg & 1 != 0 { r = (r + (o1 >> rshift)).clamp(-clip - 1, clip); }
    r
}

/// OPN / OPM detune: phase-step offset by 5-bit keycode and 3-bit DT1 (bit 2 = negative).
pub fn detune(dt: u8, kc: u32) -> i32 {
    const D: [[u8; 4]; 32] = [
        [0, 0, 1, 2], [0, 0, 1, 2], [0, 0, 1, 2], [0, 0, 1, 2], [0, 1, 2, 2], [0, 1, 2, 3], [0, 1, 2, 3], [0, 1, 2, 3],
        [0, 1, 2, 4], [0, 1, 3, 4], [0, 1, 3, 4], [0, 1, 3, 5], [0, 2, 4, 5], [0, 2, 4, 6], [0, 2, 4, 6], [0, 2, 5, 7],
        [0, 2, 5, 8], [0, 3, 6, 8], [0, 3, 6, 9], [0, 3, 7, 10], [0, 4, 8, 11], [0, 4, 8, 12], [0, 4, 9, 13], [0, 5, 10, 14],
        [0, 5, 11, 16], [0, 6, 12, 17], [0, 6, 13, 19], [0, 7, 14, 20], [0, 8, 16, 22], [0, 8, 16, 22], [0, 8, 16, 22], [0, 8, 16, 22],
    ];
    let r = D[(kc & 31) as usize][(dt & 3) as usize] as i32;
    if dt & 4 != 0 { -r } else { r }
}
