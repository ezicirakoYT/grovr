//! A chip's native-rate output to 44100 Hz: a Kaiser-windowed sinc low-pass (16 zero crossings at the cutoff,
//! 20 kHz or 0.45 × the input rate when that is lower), as a polyphase bank. Output frame k sits at input position
//! k × in / 44100 exactly (rational arithmetic, no drift), so a chip's output keeps its timing to the sample, and
//! frame k depends only on the input around it: decoding is the same however the reads are cut.
use std::sync::{Arc, Mutex};

const OUT: u128 = 44100;
const ZEROS: f64 = 16.0;
const BETA: f64 = 8.6;

struct Bank {
    /// taps per phase (even), phases + 1 rows
    taps: usize,
    phases: usize,
    w: Vec<f32>,
}

/// Banks by (input rate num, den), shared by chips of the same rate.
fn bank(num: u64, den: u64) -> Arc<Bank> {
    static BANKS: Mutex<Vec<((u64, u64), Arc<Bank>)>> = Mutex::new(Vec::new());
    let mut g = BANKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(b) = g.iter().find(|b| b.0 == (num, den)) { return b.1.clone(); }
    let rin = num as f64 / den as f64;
    let fc_hz = (0.45 * rin).min(20000.0);
    let fc = fc_hz / rin; // cycles per input sample
    let half = ZEROS / (2.0 * fc);
    let h = (half.ceil() as usize).div_ceil(4) * 4; // taps a multiple of 8
    let taps = 2 * h;
    let phases = (65536 / taps).clamp(64, 2048);
    let i0 = bessel_i0(BETA);
    let mut w = vec![0f32; (phases + 1) * taps];
    for ph in 0..=phases {
        let frac = ph as f64 / phases as f64;
        let row = &mut w[ph * taps..(ph + 1) * taps];
        let mut sum = 0.0;
        let mut tmp = vec![0f64; taps];
        for (j, t) in tmp.iter_mut().enumerate() {
            let d = j as f64 - h as f64 + 1.0 - frac;
            let x = d / half;
            if x.abs() >= 1.0 { continue; }
            let s = 2.0 * fc * d;
            let sinc = if s.abs() < 1e-12 { 1.0 } else { (std::f64::consts::PI * s).sin() / (std::f64::consts::PI * s) };
            *t = 2.0 * fc * sinc * bessel_i0(BETA * (1.0 - x * x).sqrt()) / i0;
            sum += *t;
        }
        for (r, t) in row.iter_mut().zip(&tmp) { *r = (t / sum) as f32; }
    }
    let b = Arc::new(Bank { taps, phases, w });
    g.push(((num, den), b.clone()));
    b
}

fn bessel_i0(x: f64) -> f64 {
    let (mut s, mut t) = (1.0, 1.0);
    for k in 1..50 {
        t *= (x / (2.0 * k as f64)).powi(2);
        s += t;
        if t < 1e-14 * s { break; }
    }
    s
}

pub struct Rs {
    num: u128,
    den: u128,
    b: Arc<Bank>,
    l: Vec<f32>,
    r: Vec<f32>,
    /// the native index of l[0] / r[0]; inputs before it are silence
    base: u64,
    /// output frames of look-ahead: frame k needs the chip run to 44.1 kHz time k + lat
    pub lat: u64,
}

impl Rs {
    /// For an input rate of num / den Hz.
    pub fn new(num: u64, den: u64) -> Rs {
        let b = bank(num, den);
        let ratio = num as f64 / den as f64 / 44100.0;
        let lat = ((b.taps / 2 + 2) as f64 / ratio).ceil() as u64 + 2;
        Rs { num: num as u128, den: den as u128, b, l: Vec::new(), r: Vec::new(), base: 0, lat }
    }
    /// Native samples rendered by 44.1 kHz time t (the count of native ticks before t).
    pub fn native(&self, t: u64) -> u64 { (t as u128 * self.num / (self.den * OUT)) as u64 }
    /// Starts fresh at native index `at` (everything before it silent).
    pub fn start_at(&mut self, at: u64) { self.l.clear(); self.r.clear(); self.base = at; }
    pub fn push(&mut self, s: &[[f32; 2]]) {
        self.l.extend(s.iter().map(|x| x[0]));
        self.r.extend(s.iter().map(|x| x[1]));
    }
    /// Adds output frames k0 .. k0 + n, × gain, into the interleaved stereo `out`.
    pub fn mix(&mut self, k0: u64, n: usize, gain: f32, out: &mut [f32]) {
        let b = &*self.b;
        let taps = b.taps;
        let h = (taps / 2) as i64;
        // the position of frame k0 exactly, then stepped by whole and fractional input samples (exact integers, so
        // the same frames come out however the reads are cut)
        let dd = (self.den * OUT) as u64;
        let x0 = k0 as u128 * self.num;
        let (mut ip, mut rem) = ((x0 / dd as u128) as i64, (x0 % dd as u128) as u64);
        let (sti, stf) = ((self.num / dd as u128) as i64, (self.num % dd as u128) as u64);
        let phases = b.phases as u64;
        for i in 0..n {
            if i > 0 { ip += sti; rem += stf; if rem >= dd { rem -= dd; ip += 1; } }
            let ph = (rem * phases * 2 + dd) / (2 * dd); // rounded phase, 0..=phases
            let w = &b.w[ph as usize * taps..(ph as usize + 1) * taps];
            let start = ip - h + 1 - self.base as i64;
            let (mut sl, mut sr) = (0f32, 0f32);
            if start >= 0 && (start as usize + taps) <= self.l.len() {
                let s = start as usize;
                let (xl, xr) = (&self.l[s..s + taps], &self.r[s..s + taps]);
                // 8 partial sums so the compiler can vectorise
                let (mut al, mut ar) = ([0f32; 8], [0f32; 8]);
                for ((wc, lc), rc) in w.chunks_exact(8).zip(xl.chunks_exact(8)).zip(xr.chunks_exact(8)) {
                    for j in 0..8 { al[j] += wc[j] * lc[j]; ar[j] += wc[j] * rc[j]; }
                }
                sl = al.iter().sum();
                sr = ar.iter().sum();
            } else {
                for (j, wj) in w.iter().enumerate() {
                    let idx = start + j as i64;
                    if idx >= 0 && (idx as usize) < self.l.len() { sl += wj * self.l[idx as usize]; sr += wj * self.r[idx as usize]; }
                }
            }
            out[2 * i] += sl * gain;
            out[2 * i + 1] += sr * gain;
        }
    }
    /// Drops the input that no output frame from k on needs.
    pub fn trim(&mut self, k: u64) {
        let need = (k as u128 * self.num / (self.den * OUT)) as i64 - (self.b.taps / 2) as i64 - 2;
        let drop = need - self.base as i64;
        if drop > 32768 || (drop > 0 && drop as usize >= self.l.len()) {
            let d = (drop as usize).min(self.l.len());
            self.l.drain(..d);
            self.r.drain(..d);
            self.base += d as u64;
        }
    }
}
