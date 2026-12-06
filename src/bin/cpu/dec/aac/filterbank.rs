//! The AAC filterbank: an FFT (radix 2/3/4/5, so the 960-sample frames work too), the inverse MDCT and its
//! windows (sine and Kaiser-Bessel-derived), the window-sequence overlap-add, and the forward MDCT that
//! long-term prediction needs.
use std::f64::consts::PI;
use std::sync::OnceLock;

#[derive(Clone, Copy, Default)]
pub struct C { pub re: f32, pub im: f32 }

/// A complex FFT of one size (forward, exp(−2πi·nk/n)): iterative radix-2 for powers of two, recursive
/// mixed radix otherwise.
pub struct Fft { n: usize, tw: Vec<C>, factors: Vec<usize>, rev: Vec<u32>, stage_tw: Vec<C> }

impl Fft {
    pub fn new(n: usize) -> Fft {
        let tw = (0..n).map(|t| { let a = -2.0 * PI * t as f64 / n as f64; C { re: a.cos() as f32, im: a.sin() as f32 } }).collect();
        let mut factors = Vec::new();
        let mut m = n;
        for r in [4usize, 2, 3, 5] {
            while m % r == 0 && m > 1 { factors.push(r); m /= r; }
        }
        let mut p = 7;
        while m > 1 { while m % p == 0 { factors.push(p); m /= p; } p += 2; }
        let (mut rev, mut stage_tw) = (Vec::new(), Vec::new());
        if n.is_power_of_two() && n > 1 {
            let bits = n.trailing_zeros();
            rev = (0..n as u32).map(|i| i.reverse_bits() >> (32 - bits)).collect();
            let mut len = 2;
            while len <= n {
                let a: &Vec<C> = &tw;
                stage_tw.extend((0..len / 2).map(|j| a[j * (n / len)]));
                len *= 2;
            }
        }
        Fft { n, tw, factors, rev, stage_tw }
    }
    pub fn run(&self, inp: &[C], out: &mut [C]) {
        if self.rev.is_empty() { return self.rec(inp, 0, 1, out, self.n, 0); }
        let n = self.n;
        let out = &mut out[..n];
        for (i, &r) in self.rev.iter().enumerate() { out[r as usize] = inp[i]; }
        let mut len = 2;
        let mut base = 0;
        while len <= n {
            let half = len / 2;
            let tw = &self.stage_tw[base..base + half];
            for chunk in out.chunks_exact_mut(len) {
                let (a, b) = chunk.split_at_mut(half);
                for j in 0..half {
                    let w = tw[j];
                    let y = b[j];
                    let t = C { re: y.re * w.re - y.im * w.im, im: y.re * w.im + y.im * w.re };
                    let x = a[j];
                    a[j] = C { re: x.re + t.re, im: x.im + t.im };
                    b[j] = C { re: x.re - t.re, im: x.im - t.im };
                }
            }
            base += half;
            len *= 2;
        }
    }
    fn rec(&self, inp: &[C], off: usize, stride: usize, out: &mut [C], n: usize, fi: usize) {
        if n == 1 { out[0] = inp[off]; return; }
        let r = self.factors[fi];
        let m = n / r;
        for j in 0..r { self.rec(inp, off + j * stride, stride * r, &mut out[j * m..(j + 1) * m], m, fi + 1); }
        let step = self.n / n; // W_n^x = tw[x·step]
        let mut t = [C::default(); 16];
        match r {
            2 => for k in 0..m {
                let a = out[k];
                let w = self.tw[k * step];
                let b = out[m + k];
                let b = C { re: b.re * w.re - b.im * w.im, im: b.re * w.im + b.im * w.re };
                out[k] = C { re: a.re + b.re, im: a.im + b.im };
                out[m + k] = C { re: a.re - b.re, im: a.im - b.im };
            },
            4 => for k in 0..m {
                let mut v = [C::default(); 4];
                for j in 0..4 {
                    let x = out[j * m + k];
                    let w = self.tw[j * k * step];
                    v[j] = if j == 0 { x } else { C { re: x.re * w.re - x.im * w.im, im: x.re * w.im + x.im * w.re } };
                }
                let (a0, a1) = (C { re: v[0].re + v[2].re, im: v[0].im + v[2].im }, C { re: v[0].re - v[2].re, im: v[0].im - v[2].im });
                let (b0, b1) = (C { re: v[1].re + v[3].re, im: v[1].im + v[3].im }, C { re: v[1].re - v[3].re, im: v[1].im - v[3].im });
                // −i·b1
                let nb1 = C { re: b1.im, im: -b1.re };
                out[k] = C { re: a0.re + b0.re, im: a0.im + b0.im };
                out[m + k] = C { re: a1.re + nb1.re, im: a1.im + nb1.im };
                out[2 * m + k] = C { re: a0.re - b0.re, im: a0.im - b0.im };
                out[3 * m + k] = C { re: a1.re - nb1.re, im: a1.im - nb1.im };
            },
            _ => for k in 0..m {
                for j in 0..r {
                    let x = out[j * m + k];
                    let w = self.tw[(j * k * step) % self.n];
                    t[j] = C { re: x.re * w.re - x.im * w.im, im: x.re * w.im + x.im * w.re };
                }
                for q in 0..r {
                    let mut s = C::default();
                    for j in 0..r {
                        let w = self.tw[((j * q) % r) * m * step];
                        s.re += t[j].re * w.re - t[j].im * w.im;
                        s.im += t[j].re * w.im + t[j].im * w.re;
                    }
                    out[q * m + k] = s;
                }
            },
        }
    }
}

/// A DCT-IV of size m (even), through an m/2-point complex FFT: y[n] = Σ x[k]·cos(π/m·(n+½)(k+½)).
pub struct Dct4 { m: usize, fft: Fft, tw: Vec<C>, buf: Vec<C>, buf2: Vec<C> }

impl Dct4 {
    pub fn new(m: usize) -> Dct4 {
        let tw = (0..m / 2).map(|k| { let a = -PI * (k as f64 + 0.125) / m as f64; C { re: a.cos() as f32, im: a.sin() as f32 } }).collect();
        Dct4 { m, fft: Fft::new(m / 2), tw, buf: vec![C::default(); m / 2], buf2: vec![C::default(); m / 2] }
    }
    pub fn run(&mut self, x: &[f32], y: &mut [f32]) {
        let m = self.m;
        for k in 0..m / 2 {
            let (a, b) = (x[2 * k], x[m - 1 - 2 * k]);
            let w = self.tw[k];
            self.buf[k] = C { re: a * w.re - b * w.im, im: a * w.im + b * w.re };
        }
        self.fft.run(&self.buf, &mut self.buf2);
        for k in 0..m / 2 {
            let v = self.buf2[k];
            let w = self.tw[k];
            let u = C { re: v.re * w.re - v.im * w.im, im: v.re * w.im + v.im * w.re };
            y[2 * k] = u.re;
            y[m - 1 - 2 * k] = -u.im;
        }
    }
}

/// Inverse and forward MDCT of one size (m coefficients, 2m samples), scaled as ISO 14496-3 defines them:
/// inverse x[n] = (1/m)·Σ X[k]·cos(π/m·(n + ½ + m/2)(k + ½)), forward X[k] = 2·Σ x[n]·cos(…).
pub struct Mdct { m: usize, dct: Dct4, y: Vec<f32>, u: Vec<f32> }

impl Mdct {
    pub fn new(m: usize) -> Mdct { Mdct { m, dct: Dct4::new(m), y: vec![0.0; m], u: vec![0.0; m] } }
    /// 2m output samples from m coefficients.
    pub fn inverse(&mut self, x: &[f32], out: &mut [f32]) {
        let m = self.m;
        let mut y = std::mem::take(&mut self.y);
        self.dct.run(x, &mut y);
        let s = 1.0 / m as f32;
        let h = m / 2;
        for n in 0..h { out[n] = y[n + h] * s; }
        for n in h..3 * h { out[n] = -y[3 * h - 1 - n] * s; }
        for n in 3 * h..2 * m { out[n] = -y[n - 3 * h] * s; }
        self.y = y;
    }
    /// m coefficients from 2m windowed samples.
    pub fn forward(&mut self, z: &[f32], out: &mut [f32]) {
        let m = self.m;
        let h = m / 2;
        let mut u = std::mem::take(&mut self.u);
        for i in 0..h { u[i] = -z[3 * h - 1 - i] - z[i + 3 * h]; }
        for i in h..m { u[i] = z[i - h] - z[3 * h - 1 - i]; }
        self.dct.run(&u, out);
        for v in out[..m].iter_mut() { *v *= 2.0; }
        self.u = u;
    }
}

/// The rising halves of the windows: [shape][long, short] with shape 0 = sine, 1 = KBD; for 1024 and 960 frames.
pub struct Windows { pub long: [Vec<f32>; 2], pub short: [Vec<f32>; 2] }

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = x * x / 4.0;
    for k in 1..200 {
        term *= q / (k as f64 * k as f64);
        sum += term;
        if term < sum * 1e-17 { break; }
    }
    sum
}

/// The first half (n values) of a KBD window of length 2n with parameter alpha (its Kaiser kernel has n + 1 points).
fn kbd(n: usize, alpha: f64) -> Vec<f32> {
    let alpha2 = 4.0 * (alpha * PI / n as f64).powi(2);
    let temp: Vec<f64> = (0..=n / 2).map(|i| bessel_i0(((i * (n - i)) as f64 * alpha2).sqrt())).collect();
    let mut scale = 0.0;
    for (i, t) in temp.iter().enumerate() { scale += t * if i > 0 && i < n / 2 { 2.0 } else { 1.0 }; }
    let scale = 1.0 / (scale + 1.0);
    let mut sum = 0.0;
    (0..n).map(|i| { sum += if i <= n / 2 { temp[i] } else { temp[n - i] }; (sum * scale).sqrt() as f32 }).collect()
}

fn sine(n: usize) -> Vec<f32> { (0..n).map(|i| ((i as f64 + 0.5) * PI / (2.0 * n as f64)).sin() as f32).collect() }

pub fn windows(short_frame: bool) -> &'static Windows {
    static W1024: OnceLock<Windows> = OnceLock::new();
    static W960: OnceLock<Windows> = OnceLock::new();
    let (cell, l, s) = if short_frame { (&W960, 960, 120) } else { (&W1024, 1024, 128) };
    cell.get_or_init(|| Windows { long: [sine(l), kbd(l, 4.0)], short: [sine(s), kbd(s, 6.0)] })
}

pub const ONLY_LONG: u8 = 0;
pub const LONG_START: u8 = 1;
pub const EIGHT_SHORT: u8 = 2;
pub const LONG_STOP: u8 = 3;

/// The inverse transforms of one frame length, with their scratch buffers.
pub struct Bank { pub n: usize, long: Mdct, short: Mdct, buf: Vec<f32>, frame: Vec<f32>, win: Vec<f32> }

impl Bank {
    pub fn new(n: usize) -> Bank {
        Bank { n, long: Mdct::new(n), short: Mdct::new(n / 8), buf: vec![0.0; 2 * n], frame: vec![0.0; 2 * n], win: vec![0.0; 2 * n] }
    }
    /// The full 2n-sample window of a long-type sequence (rise with the previous shape, fall with this one).
    fn long_window(&mut self, seq: u8, shape: usize, prev_shape: usize) {
        let n = self.n;
        let w = windows(n == 960);
        let (ls, ss) = (n / 8, n / 16); // short window length, half of it
        let flat = n / 2 - ss; // 448 for 1024
        let win = &mut self.win;
        if seq == LONG_STOP {
            win[..flat].fill(0.0);
            for i in 0..ls { win[flat + i] = w.short[prev_shape][i]; }
            win[flat + ls..n].fill(1.0);
        } else {
            for i in 0..n { win[i] = w.long[prev_shape][i]; }
        }
        if seq == LONG_START {
            win[n..n + flat].fill(1.0);
            for i in 0..ls { win[n + flat + i] = w.short[shape][ls - 1 - i]; }
            win[n + flat + ls..].fill(0.0);
        } else {
            for i in 0..n { win[n + i] = w.long[shape][n - 1 - i]; }
        }
    }
    /// One channel's frame: coefficients → n output samples (overlap-added with `overlap`, which then holds this
    /// frame's windowed second half).
    pub fn synth(&mut self, coef: &[f32], seq: u8, shape: usize, prev_shape: usize, overlap: &mut [f32], out: &mut [f32]) {
        let n = self.n;
        if seq == EIGHT_SHORT {
            let ls = n / 8;
            let w = windows(n == 960);
            let flat = n / 2 - ls / 2;
            self.frame.fill(0.0);
            for b in 0..8 {
                self.short.inverse(&coef[b * ls..(b + 1) * ls], &mut self.buf[..2 * ls]);
                let rise = &w.short[if b == 0 { prev_shape } else { shape }];
                let fall = &w.short[shape];
                let at = flat + b * ls;
                for i in 0..ls {
                    self.frame[at + i] += self.buf[i] * rise[i];
                    self.frame[at + ls + i] += self.buf[ls + i] * fall[ls - 1 - i];
                }
            }
        } else {
            self.long.inverse(coef, &mut self.buf);
            self.long_window(seq, shape, prev_shape);
            for i in 0..2 * n { self.frame[i] = self.buf[i] * self.win[i]; }
        }
        for i in 0..n { out[i] = overlap[i] + self.frame[i]; }
        overlap[..n].copy_from_slice(&self.frame[n..2 * n]);
    }
    /// Long-term prediction's forward transform: the 2n predicted samples windowed as this frame is, to n coefficients.
    pub fn ltp_forward(&mut self, pred: &mut [f32], seq: u8, shape: usize, prev_shape: usize, out: &mut [f32]) {
        self.long_window(seq, shape, prev_shape);
        for i in 0..2 * self.n { pred[i] *= self.win[i]; }
        self.long.forward(pred, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn direct_imdct(x: &[f32]) -> Vec<f64> {
        let m = x.len();
        (0..2 * m).map(|n| (0..m).map(|k| x[k] as f64 * (PI / m as f64 * (n as f64 + 0.5 + m as f64 / 2.0) * (k as f64 + 0.5)).cos()).sum::<f64>() / m as f64).collect()
    }
    #[test]
    fn imdct_matches_definition() {
        for m in [16usize, 128, 120, 960, 1024] {
            let x: Vec<f32> = (0..m).map(|k| ((k * 7919 % 101) as f32 - 50.0) / 7.0).collect();
            let mut out = vec![0.0; 2 * m];
            Mdct::new(m).inverse(&x, &mut out);
            let d = direct_imdct(&x);
            let err = out.iter().zip(&d).map(|(a, b)| (*a as f64 - b).abs()).fold(0.0, f64::max);
            let peak = d.iter().fold(0.0f64, |a, b| a.max(b.abs()));
            assert!(err < peak * 1e-5, "m={m} err={err} peak={peak}");
        }
    }
    #[test]
    fn mdct_matches_definition() {
        let m = 64;
        let z: Vec<f32> = (0..2 * m).map(|k| ((k * 31 % 17) as f32 - 8.0) / 3.0).collect();
        let mut out = vec![0.0; m];
        Mdct::new(m).forward(&z, &mut out);
        for k in 0..m {
            let d: f64 = (0..2 * m).map(|n| 2.0 * z[n] as f64 * (PI / m as f64 * (n as f64 + 0.5 + m as f64 / 2.0) * (k as f64 + 0.5)).cos()).sum();
            assert!((out[k] as f64 - d).abs() < 1e-3, "k={k} {} {}", out[k], d);
        }
    }
}
