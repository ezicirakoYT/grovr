//! Building blocks the two AMR decoders share: line spectral pairs to LPC, the LP synthesis / zero filters,
//! fractional-delay interpolation, gain helpers and a pulse list ("sparse" algebraic codebook vector).

/// The polynomial of the even (or, from lsp[1..], odd) LSPs: f[0..=half], f[0] = 1.
fn lsp2poly(lsp: &[f64], f: &mut [f64], half: usize) {
    f[0] = 1.0;
    f[1] = -2.0 * lsp[0];
    for i in 2..=half {
        let val = -2.0 * lsp[2 * (i - 1)];
        f[i] = val * f[i - 1] + 2.0 * f[i - 2];
        for j in (2..i).rev() { f[j] += f[j - 1] * val + f[j - 2]; }
        f[1] += val;
    }
}

/// LSPs (cosine domain) → LPC a[1..=2·half] (stored a[0..2·half]); the AMR-NB form.
pub fn lsp2lpc(lsp: &[f64], lpc: &mut [f32], half: usize) {
    let (mut pa, mut qa) = ([0f64; 11], [0f64; 11]);
    lsp2poly(lsp, &mut pa, half);
    lsp2poly(&lsp[1..], &mut qa, half);
    for k in (0..half).rev() {
        let paf = pa[k + 1] + pa[k];
        let qaf = qa[k + 1] - qa[k];
        lpc[k] = (0.5 * (paf + qaf)) as f32;
        lpc[2 * half - 1 - k] = (0.5 * (paf - qaf)) as f32;
    }
}

/// ISPs (cosine domain, the last one the order-th reflection coefficient) → LPC; the AMR-WB form.
pub fn isp2lpc(isp: &[f64], lp: &mut [f32], order: usize) {
    let half = order / 2;
    let mut pa = [0f64; 11];
    let mut qb = [0f64; 12]; // qa[k] = qb[k + 1], qa[-1] = 0
    lsp2poly(isp, &mut pa, half);
    lsp2poly(&isp[1..], &mut qb[1..], half - 1);
    let last = isp[order - 1];
    for i in 1..half {
        let j = order - i;
        let paf = pa[i] * (1.0 + last);
        let qaf = (qb[i + 1] - qb[i - 1]) * (1.0 - last);
        lp[i - 1] = ((paf + qaf) * 0.5) as f32;
        lp[j - 1] = ((paf - qaf) * 0.5) as f32;
    }
    lp[half - 1] = ((1.0 + last) * pa[half] * 0.5) as f32;
    lp[order - 1] = last as f32;
}

/// LSF (fraction of the sample rate) → LSP (cosine).
pub fn lsf2lsp(lsf: &[f32], lsp: &mut [f64]) {
    for (p, &f) in lsp.iter_mut().zip(lsf) { *p = (2.0 * std::f64::consts::PI * f as f64).cos(); }
}

/// Keeps consecutive LSFs at least `min` apart (and above 0).
pub fn set_min_dist(lsf: &mut [f32], min: f32) {
    let mut prev = 0f32;
    for v in lsf.iter_mut() { *v = v.max(prev + min); prev = *v; }
}

/// 1/A(z) in place: buf[at..at+n] holds the input and becomes the output; buf[at-a.len()..at] is the history.
pub fn lp_synth(buf: &mut [f32], at: usize, a: &[f32], n: usize) {
    let p = a.len();
    for k in at..at + n {
        let mut v = buf[k];
        for i in 1..=p { v -= a[i - 1] * buf[k - i]; }
        buf[k] = v;
    }
}

/// A(z) (the zeros): out[k] = x[at+k] + Σ a[i-1]·x[at+k-i].
pub fn lp_zero(out: &mut [f32], x: &[f32], at: usize, a: &[f32], n: usize) {
    for k in 0..n {
        let mut v = x[at + k];
        for (i, &c) in a.iter().enumerate() { v += c * x[at + k - i - 1]; }
        out[k] = v;
    }
}

/// Fractional-delay interpolation in place: buf[out+n] = Σ over taps around buf[src+n] (src < out, so samples written
/// earlier in this call can feed later ones, the way a pitch lag shorter than the subframe repeats).
pub fn interpolate(buf: &mut [f32], out: usize, src: usize, filt: &[f32], prec: usize, frac: usize, taps: usize, n: usize) {
    for k in 0..n {
        let mut v = 0f32;
        let mut idx = 0;
        let c = src + k;
        let mut i = 0;
        while i < taps {
            v += buf[c + i] * filt[idx + frac];
            idx += prec;
            i += 1;
            v += buf[c - i] * filt[idx - frac];
        }
        buf[out + k] = v;
    }
}

/// The order-2 IIR+FIR section the AMR post-processing high-pass filters use.
pub fn order2(x: &mut [f32], zero: &[f32; 2], pole: &[f32; 2], gain: f32, mem: &mut [f32; 2]) {
    for v in x.iter_mut() {
        let t = gain * *v - pole[0] * mem[0] - pole[1] * mem[1];
        *v = t + zero[0] * mem[0] + zero[1] * mem[1];
        mem[1] = mem[0];
        mem[0] = t;
    }
}

pub fn dot(a: &[f32], b: &[f32]) -> f32 { a.iter().zip(b).map(|(x, y)| x * y).sum() }

/// Scales x so that its energy becomes `energy` (x untouched when it is all zero).
pub fn scale_to_energy(x: &mut [f32], energy: f32) {
    let e = dot(x, x);
    let s = if e != 0.0 { (energy / e).sqrt() } else { 0.0 };
    for v in x.iter_mut() { *v *= s; }
}

/// out[k] = inp[k] + fac·lagged[(k - lag) mod n]
pub fn circ_add(out: &mut [f32], inp: &[f32], lagged: &[f32], lag: usize, fac: f32, n: usize) {
    for k in 0..n {
        let l = if k < lag { lagged[n + k - lag] } else { lagged[k - lag] };
        out[k] = inp[k] + fac * l;
    }
}

/// An algebraic codebook vector as its pulses; each pulse repeats every `pitch_lag` samples, decaying by `pitch_fac`.
#[derive(Clone, Copy, Default)]
pub struct Pulses { pub n: usize, pub x: [usize; 10], pub y: [f32; 10], pub pitch_lag: usize, pub pitch_fac: f32 }
impl Pulses {
    pub fn add_to(&self, out: &mut [f32], scale: f32) {
        for i in 0..self.n {
            let (mut x, mut y) = (self.x[i], self.y[i] * scale);
            if self.pitch_lag == 0 { continue; }
            while x < out.len() {
                out[x] += y;
                y *= self.pitch_fac;
                x += self.pitch_lag;
            }
        }
    }
}

/// MSB-first bit reader over a byte slice; reading past the end gives zeros.
pub struct MsbBits<'a> { pub d: &'a [u8], pub pos: usize }
impl<'a> MsbBits<'a> {
    pub fn new(d: &'a [u8]) -> Self { MsbBits { d, pos: 0 } }
    pub fn get(&mut self, n: u32) -> u32 {
        let mut v = 0u32;
        for _ in 0..n {
            let b = self.d.get(self.pos >> 3).map_or(0, |&b| (b >> (7 - (self.pos & 7))) & 1);
            v = (v << 1) | b as u32;
            self.pos += 1;
        }
        v
    }
}

/// Unpacks an AMR frame's class-ordered bits into its parameters, following a reordering table:
/// (field width, field index, then that many bit positions)…, 0. Position b is bit (b & 7) of byte b >> 3.
pub fn reorder<T: Copy + Into<u32>>(out: &mut [u16], data: &[u8], table: &[T]) {
    out.fill(0);
    let mut k = 0;
    while k < table.len() {
        let size = table[k].into() as usize;
        if size == 0 { break; }
        let field = table[k + 1].into() as usize;
        let mut v = 0u32;
        for j in 0..size {
            let bit = table[k + 2 + j].into() as usize;
            let b = data.get(bit >> 3).map_or(0, |&x| (x >> (bit & 7)) & 1);
            v = (v << 1) | b as u32;
        }
        if field < out.len() { out[field] = v as u16; }
        k += 2 + size;
    }
}
