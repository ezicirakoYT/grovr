//! The residual coder (the one current encoders write): each residual is zig-zag folded and coded against a
//! running mean m of the folded values. With k = m/4 + 1, a 32-symbol adaptive model gives the quotient by k (or by
//! a power of two near k when k is large) and the rest follows uniformly; symbol 31 escapes to an explicit length.
use super::rc::{cvtt64, log2, Model, Rc};

pub struct Resid {
    keep: f64,
    take: f64,
    mean: [f64; 2],
    model: Model,
    /// The longest value in bits (from the block's sample range).
    maxbits: u32,
    pub err: bool,
}

impl Resid {
    pub fn new(rc: &mut Rc, maxbits: u32) -> Resid {
        let mut x = rc.shift(12);
        x = if x == 0xfff { rc.u16() + 0x1001 } else { x + 2 };
        let x = x as f64;
        let keep = (x - 1.0) / x;
        Resid { keep, take: 1.0 - keep, mean: [0.0; 2], model: Model::new(32, 0x8000), maxbits, err: false }
    }

    fn escape(&mut self, rc: &mut Rc, floor: u32) -> u32 {
        let lo = log2(floor);
        if self.maxbits <= lo { self.err = true; return 0; }
        let nb = lo + rc.uniform(self.maxbits - lo);
        1u32.wrapping_shl(nb).wrapping_add(rc.bits(nb))
    }

    /// The next residual of channel `c` (0 or 1: the channels of a stereo pair keep their own means).
    pub fn next(&mut self, rc: &mut Rc, c: usize) -> i32 {
        let k = ((cvtt64(self.mean[c]) as u32) >> 2).wrapping_add(1);
        let v = if k <= 0x4000 {
            let s = rc.sym(&mut self.model);
            if s != 31 { s.wrapping_mul(k).wrapping_add(rc.uniform(k)) } else { self.escape(rc, k.wrapping_mul(31)) }
        } else {
            let sh = log2(k);
            let s = rc.sym(&mut self.model);
            if s != 31 { s.wrapping_shl(sh).wrapping_add(rc.bits(sh)) } else { self.escape(rc, 1u32.wrapping_shl(sh).wrapping_mul(31)) }
        };
        self.mean[c] = (v as f64) * self.take + self.keep * self.mean[c];
        if v & 1 != 0 { !((v >> 1) as i32) } else { (v >> 1) as i32 }
    }
}

/// The older residual coder: a running mean e of (r² + 1) picks, by its binary exponent, one of 2·bits adaptive
/// models; a symbol below 8 is the folded value itself, above it codes a length class (3 bits of mantissa,
/// then raw bits).
pub struct Resid1 {
    keep: f64,
    take: f64,
    energy: [f64; 2],
    models: Vec<Model>,
    pub err: bool,
}

impl Resid1 {
    pub fn new(rc: &mut Rc, bits: u32) -> Resid1 {
        let mut x = rc.shift(12);
        x = if x == 0xfff { rc.u16() + 0x1001 } else { x + 2 };
        let x = x as f64;
        let keep = (x - 1.0) / x;
        let syms = if bits <= 3 { 1usize << bits } else { 8 * bits as usize - 16 };
        let models = (0..2 * bits).map(|_| Model::new(syms, 0x8000)).collect();
        Resid1 { keep, take: 1.0 - keep, energy: [1.0; 2], models, err: false }
    }

    pub fn next(&mut self, rc: &mut Rc, c: usize) -> i32 {
        let e = self.energy[c];
        let exp = (((e.to_bits() >> 52) as u32) & 0xfff).wrapping_sub(1023) as usize;
        let Some(m) = self.models.get_mut(exp) else { self.err = true; return 0 };
        let s = rc.sym(m);
        let v = if s < 8 { s } else {
            let s = s - 8;
            let nb = s >> 3;
            let raw = rc.bits(nb);
            ((s & 7) << nb).wrapping_add(raw.wrapping_add(1u32.wrapping_shl(nb + 3)))
        };
        let f = v as f64;
        self.energy[c] = f * f * self.take + self.take + self.keep * e;
        if v & 1 != 0 { !((v >> 1) as i32) } else { (v >> 1) as i32 }
    }
}

/// One channel of the "advanced modelling" residual coder.
struct Acm {
    /// The estimate also looks at the next slower average.
    widen: bool,
    run: u32,
    left: u32,
    state: usize,
    avg: [i64; 8],
    runs: Vec<Model>,
    /// Per value length class (bit position of the estimate): which model, its scale and symbol count.
    map: Vec<i32>,
    models: Vec<Model>,
    scale: Vec<u32>,
    syms: Vec<u32>,
}

/// The residual coder of --acm / --advanced-compression files: per channel a run-length state (one of 8 speeds,
/// or 8 = a run of zeros) chosen every `run` values by a 9-symbol model, eight exponential averages of the
/// folded values (16 fraction bits), and per length class an adaptive model of the quotient by an estimate.
pub struct Resid3 {
    ch: Vec<Acm>,
    bits: u32,
    pub err: bool,
}

impl Resid3 {
    pub fn new(rc: &mut Rc, bits: u32, ch: usize) -> Resid3 {
        let mut chans = Vec::new();
        for _ in 0..ch {
            let widen = rc.half();
            let s = rc.shift(4);
            let mut run = 1u32 << (s / 2 + 6);
            if s & 1 != 0 { run += run / 2; }
            let shared = rc.half();
            let (g3, g0, g2) = if shared {
                let _ = rc.half();
                let g3 = 1u32 << (rc.shift(3) + 12);
                let g0 = rc.u8() + 1;
                (g3, g0, rc.shift(7) + 2)
            } else { (0, 0, 0) };
            let (mut map, mut models, mut scale, mut syms) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
            let mut idx = -1i32;
            for _ in 0..bits {
                if rc.half() {
                    idx += 1;
                    let (lim, q, n) = if shared { (g3, g0, g2) } else {
                        let _ = rc.half();
                        let lim = 1u32 << (rc.shift(3) + 12);
                        let q = rc.u8() + 1;
                        (lim, q, rc.shift(7) + 2)
                    };
                    models.push(Model::new(n as usize, lim));
                    scale.push(q);
                    syms.push(n);
                }
                map.push(idx);
            }
            chans.push(Acm { widen, run, left: 0, state: 0, avg: [0; 8], runs: (0..9).map(|_| Model::new(9, 0x8000)).collect(), map, models, scale, syms });
        }
        Resid3 { ch: chans, bits, err: false }
    }

    pub fn next(&mut self, rc: &mut Rc, c: usize) -> i32 {
        let bits = self.bits;
        let Some(t) = self.ch.get_mut(c) else { self.err = true; return 0 };
        if t.left == 0 {
            let s = rc.sym(&mut t.runs[t.state]) as usize;
            t.left = t.run;
            t.state = s;
            if s == 8 { t.avg = [0; 8]; }
        }
        t.left = t.left.wrapping_sub(1);
        if t.state == 8 { return 0; }
        let mut est = t.avg[t.state];
        if t.widen && t.state != 0 && est < t.avg[t.state - 1] { est = t.avg[t.state - 1]; }
        let b = log2((est >> 16) as u32) as usize;
        let mi = match t.map.get(b) { Some(&m) if m >= 0 => m as usize, _ => { self.err = true; return 0 } };
        let k = ((t.scale[mi] as i64).wrapping_mul(est) >> 24) as u32;
        let k = k.wrapping_add(1);
        let s = rc.sym(&mut t.models[mi]);
        let n = t.syms[mi];
        let v = if s == n - 1 {
            let lo = log2(n.wrapping_sub(1).wrapping_mul(k));
            if bits <= lo { self.err = true; return 0; }
            let nb = lo + rc.uniform(bits - lo);
            rc.bits(nb).wrapping_add(1u32.wrapping_shl(nb))
        } else {
            let r = if k <= 0x4000 { rc.uniform(k) } else {
                let d = (k.wrapping_add(0x3fff)) >> 14;
                let hi = rc.uniform((d.wrapping_sub(1).wrapping_add(k)) / d);
                let lo = rc.uniform(d);
                hi.wrapping_mul(d).wrapping_add(lo)
            };
            s.wrapping_mul(k).wrapping_add(r)
        };
        let x = (v as i64) << 16;
        for (i, a) in t.avg.iter_mut().enumerate() { *a += (x - *a) >> (3 + i); }
        if v & 1 != 0 { !((v >> 1) as i32) } else { (v >> 1) as i32 }
    }
}
