//! The pieces the ATRAC family shares: an MSB-first bit reader, Huffman tables built from code lengths, the
//! (inverse) MDCT on a small complex FFT, the gain compensation of ATRAC3 / ATRAC3plus, the 48-tap QMF synthesis
//! of ATRAC1 / ATRAC3, and the scale factor and sine window tables.
use std::f64::consts::PI;

/// MSB-first bit reader over a byte slice; reads past the end give zeros, and `over` tells afterwards.
pub struct Bits<'a> { d: &'a [u8], pos: usize }
impl<'a> Bits<'a> {
    pub fn new(d: &'a [u8]) -> Self { Bits { d, pos: 0 } }
    /// The next n ≤ 32 bits without consuming them.
    #[inline]
    pub fn peek(&self, n: u32) -> u32 {
        if n == 0 { return 0; }
        let byte = self.pos >> 3;
        let w = if let Some(s) = self.d.get(byte..byte + 8) {
            u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
        } else {
            let mut b = [0u8; 8];
            for (k, e) in b.iter_mut().enumerate() { *e = self.d.get(byte + k).copied().unwrap_or(0); }
            u64::from_be_bytes(b)
        };
        ((w << (self.pos & 7)) >> (64 - n)) as u32
    }
    #[inline]
    pub fn skip(&mut self, n: u32) { self.pos += n as usize; }
    #[inline]
    pub fn get(&mut self, n: u32) -> u32 { let v = self.peek(n); self.pos += n as usize; v }
    #[inline]
    pub fn get1(&mut self) -> u32 { self.get(1) }
    /// n bits as a two's complement number
    #[inline]
    pub fn sget(&mut self, n: u32) -> i32 { sext(self.get(n), n) }
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn pos(&self) -> usize { self.pos }
    pub fn left(&self) -> isize { (self.d.len() * 8) as isize - self.pos as isize }
    pub fn over(&self) -> bool { self.pos > self.d.len() * 8 }
    pub fn align(&mut self) { self.pos = (self.pos + 7) & !7; }
}

/// The low n bits of v as a signed number.
#[inline]
pub fn sext(v: u32, n: u32) -> i32 {
    if n == 0 { return 0; }
    let s = 32 - n;
    ((v << s) as i32) >> s
}

/// A Huffman decoding table. Entries are (symbol, length): length > 0 a code, < 0 a second-level table at
/// `symbol` indexed by −length more bits, 0 no code (an invalid bit pattern, read as −1).
pub struct Vlc { bits: u32, tab: Vec<(i32, i8)> }
impl Vlc {
    /// Codes handed out in list order, each the next free one of its length (entries of length 0 are skipped):
    /// for lengths sorted ascending that is the canonical code.
    pub fn from_lengths(lens: &[u8], syms: &[i32]) -> Vlc {
        let codes = Vlc::codes(lens, syms);
        let maxlen = codes.iter().map(|c| c.1).max().unwrap_or(1);
        let bits = maxlen.min(10);
        let mut tab = vec![(-1i32, 0i8); 1 << bits];
        // first level
        for &(code, len, sym) in &codes {
            if len <= bits {
                let base = (code << (bits - len)) as usize;
                for e in &mut tab[base..base + (1 << (bits - len))] { *e = (sym, len as i8); }
            }
        }
        // second level: per prefix, a table as deep as its longest code
        if maxlen > bits {
            let mut deep: Vec<(u32, u32)> = Vec::new(); // (prefix, extra bits)
            for &(code, len, _) in &codes {
                if len > bits {
                    let p = code >> (len - bits);
                    match deep.iter_mut().find(|d| d.0 == p) { Some(d) => d.1 = d.1.max(len - bits), None => deep.push((p, len - bits)) }
                }
            }
            for &(p, extra) in &deep {
                let off = tab.len();
                tab.extend(std::iter::repeat((-1i32, 0i8)).take(1 << extra));
                tab[p as usize] = (off as i32, -(extra as i8));
                for &(code, len, sym) in &codes {
                    if len > bits && code >> (len - bits) == p {
                        let rest = len - bits;
                        let low = code & ((1 << rest) - 1);
                        let base = off + (low << (extra - rest)) as usize;
                        for e in &mut tab[base..base + (1 << (extra - rest))] { *e = (sym, rest as i8); }
                    }
                }
            }
        }
        Vlc { bits, tab }
    }
    /// The (code, length, symbol) list `from_lengths` builds its table from.
    pub fn codes(lens: &[u8], syms: &[i32]) -> Vec<(u32, u32, i32)> {
        let mut codes = Vec::with_capacity(lens.len());
        let mut next: u64 = 0; // left-aligned in 32 bits
        for (&l, &s) in lens.iter().zip(syms) {
            if l == 0 || l > 32 { continue; }
            let l = l as u32;
            if next >= 1u64 << 32 { break; }
            codes.push(((next >> (32 - l)) as u32, l, s));
            next += 1u64 << (32 - l);
        }
        codes
    }
    /// The next symbol, or −1 for a bit pattern that is no code (nothing consumed then).
    #[inline]
    pub fn read(&self, b: &mut Bits) -> i32 {
        let (s, l) = self.tab[b.peek(self.bits) as usize];
        if l > 0 { b.skip(l as u32); return s; }
        if l == 0 { return -1; }
        let extra = (-l) as u32;
        let (s2, l2) = self.tab[s as usize + (b.peek(self.bits + extra) & ((1 << extra) - 1)) as usize];
        if l2 <= 0 { return -1; }
        b.skip(self.bits + l2 as u32);
        s2
    }
}

/// Radix-2 complex FFT (forward, e^−2πi·jk/n) of a power-of-two size.
struct Fft { n: usize, rev: Vec<u32>, tw: Vec<(f32, f32)> }
impl Fft {
    fn new(n: usize) -> Fft {
        let bits = n.trailing_zeros();
        let rev = (0..n as u32).map(|i| if bits == 0 { 0 } else { i.reverse_bits() >> (32 - bits) }).collect();
        let tw = (0..n / 2).map(|k| { let a = -2.0 * PI * k as f64 / n as f64; (a.cos() as f32, a.sin() as f32) }).collect();
        Fft { n, rev, tw }
    }
    fn run(&self, re: &mut [f32], im: &mut [f32]) {
        let n = self.n;
        for i in 0..n {
            let j = self.rev[i] as usize;
            if j > i { re.swap(i, j); im.swap(i, j); }
        }
        let mut len = 2;
        while len <= n {
            let half = len / 2;
            let step = n / len;
            for start in (0..n).step_by(len) {
                for k in 0..half {
                    let (wr, wi) = self.tw[k * step];
                    let (a, b) = (start + k, start + k + half);
                    let tr = re[b] * wr - im[b] * wi;
                    let ti = re[b] * wi + im[b] * wr;
                    re[b] = re[a] - tr;
                    im[b] = im[a] - ti;
                    re[a] += tr;
                    im[a] += ti;
                }
            }
            len *= 2;
        }
    }
}

/// Inverse MDCT of n coefficients: y[t] = −scale · Σk X[k]·cos(π/n·(t + ½ + n/2)·(k + ½)), t in 0..2n (the
/// reference decoders' sign convention). `half` gives the middle n samples (y[n/2..3n/2]), `full` all 2n.
pub struct Imdct { n: usize, scale: f32, tw: Vec<(f32, f32)>, fft: Fft, re: Vec<f32>, im: Vec<f32>, c: Vec<f32> }
impl Imdct {
    pub fn new(n: usize, scale: f32) -> Imdct {
        let tw = (0..n / 2).map(|k| { let a = -PI * (k as f64 + 0.125) / n as f64; (a.cos() as f32, a.sin() as f32) }).collect();
        Imdct { n, scale: -scale, tw, fft: Fft::new(n / 2), re: vec![0.0; n / 2], im: vec![0.0; n / 2], c: vec![0.0; n] }
    }
    /// c = scale · DCT-IV(x): c[t] = Σk x[k]·cos(π/n·(t + ½)(k + ½))
    fn dct4(&mut self, x: &[f32]) {
        let n = self.n;
        let h = n / 2;
        for k in 0..h {
            let (a, b) = (x[2 * k], x[n - 1 - 2 * k]);
            let (wr, wi) = self.tw[k];
            self.re[k] = a * wr - b * wi;
            self.im[k] = a * wi + b * wr;
        }
        self.fft.run(&mut self.re, &mut self.im);
        let s = self.scale;
        for j in 0..h {
            let (wr, wi) = self.tw[j];
            let (a, b) = (self.re[j], self.im[j]);
            self.c[2 * j] = (a * wr - b * wi) * s;
            self.c[n - 1 - 2 * j] = -(a * wi + b * wr) * s;
        }
    }
    pub fn half(&mut self, x: &[f32], out: &mut [f32]) {
        self.dct4(x);
        let n = self.n;
        for m in 0..n { out[m] = -self.c[n - 1 - m]; }
    }
    pub fn full(&mut self, x: &[f32], out: &mut [f32]) {
        self.dct4(x);
        let n = self.n;
        let h = n / 2;
        for t in 0..h { out[t] = self.c[t + h]; }
        for m in 0..n { out[h + m] = -self.c[n - 1 - m]; }
        for t in 0..h { out[h + n + t] = -self.c[t]; }
    }
}

/// dst[0..2len] from the overlap of src0[0..len] and src1[0..len] under the window win[0..2len].
#[inline]
pub fn fmul_window(dst: &mut [f32], src0: &[f32], src1: &[f32], win: &[f32], len: usize) {
    for t in 0..len {
        let (s0, s1) = (src0[t], src1[len - 1 - t]);
        let (wi, wj) = (win[t], win[2 * len - 1 - t]);
        dst[t] = s0 * wj - s1 * wi;
        dst[2 * len - 1 - t] = s0 * wi + s1 * wj;
    }
}

/// The sine window of n points: sin((i + ½)·π / 2n).
pub fn sine_window(n: usize) -> Vec<f32> { (0..n).map(|i| ((i as f64 + 0.5) * PI / (2.0 * n as f64)).sin() as f32).collect() }

/// ATRAC1/3 scale factors: 2^((i − 15) / 3).
pub fn sf_table() -> &'static [f32; 64] {
    static T: std::sync::OnceLock<[f32; 64]> = std::sync::OnceLock::new();
    T.get_or_init(|| std::array::from_fn(|i| 2f64.powf((i as f64 - 15.0) / 3.0) as f32))
}

/// Gain control points of one band: up to 7 (level, location) pairs.
#[derive(Clone, Copy, Default)]
pub struct Gain { pub n: usize, pub lev: [i32; 7], pub loc: [i32; 7] }

/// Gain compensation: levels 2^(offset − code), interpolated over 2^loc_scale samples.
pub struct GainComp { tab1: [f32; 16], tab2: [f32; 31], offset: i32, loc_scale: u32, loc_size: usize }
impl GainComp {
    pub fn new(offset: i32, loc_scale: u32) -> GainComp {
        let loc_size = 1usize << loc_scale;
        GainComp {
            tab1: std::array::from_fn(|i| 2f32.powf((offset - i as i32) as f32)),
            tab2: std::array::from_fn(|i| 2f32.powf(-1.0 / loc_size as f32 * (i as i32 - 15) as f32)),
            offset, loc_scale, loc_size,
        }
    }
    /// out[0..n] = (inp[0..n] · next's first level + prev) under `now`'s gain curve; prev ← inp[n..2n].
    pub fn apply(&self, inp: &[f32], prev: &mut [f32], now: &Gain, next: &Gain, n: usize, out: &mut [f32]) {
        let sc = if next.n > 0 { self.tab1[(next.lev[0] & 15) as usize] } else { 1.0 };
        let mut pos = 0usize;
        if now.n > 0 {
            for i in 0..now.n.min(7) {
                let last = ((now.loc[i].clamp(0, 31) as usize) << self.loc_scale).min(n - self.loc_size);
                let mut lev = self.tab1[(now.lev[i] & 15) as usize];
                let nx = if i + 1 < now.n { now.lev[i + 1] } else { self.offset };
                let inc = self.tab2[(nx - now.lev[i] + 15).clamp(0, 30) as usize];
                while pos < last { out[pos] = (inp[pos] * sc + prev[pos]) * lev; pos += 1; }
                while pos < last + self.loc_size { out[pos] = (inp[pos] * sc + prev[pos]) * lev; lev *= inc; pos += 1; }
            }
        }
        while pos < n { out[pos] = inp[pos] * sc + prev[pos]; pos += 1; }
        prev[..n].copy_from_slice(&inp[n..2 * n]);
    }
}

fn qmf_window() -> &'static [f32; 48] {
    static T: std::sync::OnceLock<[f32; 48]> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        const HALF: [f32; 24] = [
            -0.00001461907, -0.00009205479, -0.000056157569, 0.00030117269, 0.0002422519, -0.00085293897,
            -0.0005205574, 0.0020340169, 0.00078333891, -0.0042153862, -0.00075614988, 0.0078402944,
            -0.000061169922, -0.01344162, 0.0024626821, 0.021736089, -0.007801671, -0.034090221,
            0.01880949, 0.054326009, -0.043596379, -0.099384367, 0.13207909, 0.46424159,
        ];
        let mut w = [0f32; 48];
        for i in 0..24 { w[i] = HALF[i] * 2.0; w[47 - i] = HALF[i] * 2.0; }
        w
    })
}

/// Two-band QMF synthesis, first half: the bands lo/hi (n samples each) into `temp` after the 46-sample history.
pub fn iqmf_in(lo: &[f32], hi: &[f32], n: usize, delay: &mut [f32; 46], temp: &mut Vec<f32>) {
    temp.clear();
    temp.extend_from_slice(delay);
    for i in 0..n { temp.push(lo[i] + hi[i]); temp.push(lo[i] - hi[i]); }
    delay.copy_from_slice(&temp[2 * n..2 * n + 46]);
}
/// Second half: 2n output samples from `temp`.
pub fn iqmf_out(temp: &[f32], n: usize, out: &mut [f32]) {
    let w = qmf_window();
    for j in 0..n {
        let p = &temp[2 * j..2 * j + 48];
        let (mut s1, mut s2) = (0f32, 0f32);
        for i in (0..48).step_by(2) { s1 += p[i] * w[i]; s2 += p[i + 1] * w[i + 1]; }
        out[2 * j] = s2;
        out[2 * j + 1] = s1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn naive(x: &[f32], scale: f32) -> Vec<f32> {
        let n = x.len();
        (0..2 * n).map(|t| {
            let mut s = 0f64;
            for (k, &v) in x.iter().enumerate() { s += v as f64 * (PI / n as f64 * (t as f64 + 0.5 + n as f64 / 2.0) * (k as f64 + 0.5)).cos(); }
            (s * scale as f64) as f32
        }).collect()
    }

    #[test]
    fn imdct_matches_definition() {
        let mut seed = 12345u32;
        for n in [2usize, 4, 16, 32, 64, 128, 256] {
            let x: Vec<f32> = (0..n).map(|_| { seed = seed.wrapping_mul(1664525).wrapping_add(1013904223); (seed >> 8) as f32 / (1 << 24) as f32 - 0.5 }).collect();
            let r = naive(&x, -0.75);
            let mut m = Imdct::new(n, 0.75);
            let mut full = vec![0f32; 2 * n];
            m.full(&x, &mut full);
            let mut half = vec![0f32; n];
            m.half(&x, &mut half);
            for t in 0..2 * n { assert!((full[t] - r[t]).abs() < 1e-4, "n={n} t={t} {} vs {}", full[t], r[t]); }
            for t in 0..n { assert!((half[t] - r[t + n / 2]).abs() < 1e-4); }
        }
    }

    #[test]
    fn vlc_codes() {
        // lengths 1,3,3,4,4: codes 0, 100, 101, 1100, 1101
        let v = Vlc::from_lengths(&[1, 3, 3, 4, 4], &[10, 11, 12, 13, 14]);
        let d = [0b0100_1011u8, 0b1001_1011, 0b1111_1111];
        let mut b = Bits::new(&d);
        let got: Vec<i32> = (0..5).map(|_| v.read(&mut b)).collect();
        assert_eq!(got, vec![10, 11, 12, 13, 14]);
        assert_eq!(v.read(&mut b), -1); // 111… is no code
        // a deep code through the second level
        let mut lens = vec![1u8];
        lens.extend(std::iter::repeat(14).take(4)); // fills only part of the 1… half
        let syms: Vec<i32> = (0..5).collect();
        let v = Vlc::from_lengths(&lens, &syms);
        let d = [0b1000_0000u8, 0b0000_0100, 0];
        let mut b = Bits::new(&d);
        assert_eq!(v.read(&mut b), 2); // 10000000000001
        assert_eq!(b.pos(), 14);
    }
}
