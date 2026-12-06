//! Band-limited synthesis. Every sound chip's output is a step function of CPU-clock time; each step is added to
//! the 44.1 kHz output as a band-limited step (an integrated Kaiser-windowed sinc, 32 taps, 512 sub-sample phases),
//! so nothing the chips make above ~20 kHz folds back into the audible band. The buffer holds the steps'
//! derivatives; reading integrates them through a leaky integrator, which is also the output's DC-blocking
//! high-pass (~55 Hz, the same one Game_Music_Emu applies to NSF output).
use std::sync::OnceLock;

pub const RATE: u64 = 44100;
const WIDTH: usize = 32;
/// The output lags the input by this many samples (the kernel's centre); `Blip` hides it.
const LAG: usize = WIDTH / 2;
const PHASE_BITS: u32 = 9;
const PHASES: usize = 1 << PHASE_BITS;
/// The step is fully settled within ±HALF samples of its centre.
const HALF: f64 = 14.0;
/// Cut-off of the band limit (Hz) and the Kaiser window's beta: ≥ 80 dB down from 22.05 kHz on.
const CUTOFF: f64 = 18000.0;
const BETA: f64 = 8.5;
/// The integrator's leak per output sample (1/128: a one-pole high-pass at ~55 Hz).
const LEAK: f32 = 1.0 / 128.0;

fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, mut k) = (1.0, 1.0, 1.0);
    while term > 1e-12 * sum {
        term *= (x / (2.0 * k)) * (x / (2.0 * k));
        sum += term;
        k += 1.0;
    }
    sum
}

/// kernel[p][k]: what a unit step at sub-sample phase p/PHASES adds to buffer sample i + k.
fn kernel() -> &'static [[f32; WIDTH]] {
    static K: OnceLock<Vec<[f32; WIDTH]>> = OnceLock::new();
    K.get_or_init(|| {
        // the windowed sinc on a grid of PHASES points per sample over [-HALF, HALF], integrated into the step S(x)
        let n = (2.0 * HALF) as usize * PHASES;
        let fc = CUTOFF / RATE as f64;
        let mut s = vec![0f64; n + 1];
        let mut acc = 0.0;
        for i in 0..n {
            let x = -HALF + (i as f64 + 0.5) / PHASES as f64;
            let r = x / HALF;
            let w = bessel_i0(BETA * (1.0 - r * r).max(0.0).sqrt()) / bessel_i0(BETA);
            let a = std::f64::consts::PI * 2.0 * fc * x;
            let sinc = if a.abs() < 1e-12 { 1.0 } else { a.sin() / a };
            acc += 2.0 * fc * sinc * w;
            s[i + 1] = acc;
        }
        let total = acc;
        let step = |x: f64| -> f64 {
            // S at x (a multiple of 1/PHASES), 0 before the window, 1 after it
            let g = ((x + HALF) * PHASES as f64).round();
            if g <= 0.0 { 0.0 } else if g as usize >= n { 1.0 } else { s[g as usize] / total }
        };
        (0..PHASES)
            .map(|p| {
                let frac = p as f64 / PHASES as f64;
                let mut k = [0f32; WIDTH];
                let mut sum = 0f64;
                for (j, v) in k.iter_mut().enumerate() {
                    let x = j as f64 - LAG as f64 - frac;
                    let d = step(x) - step(x - 1.0);
                    *v = d as f32;
                    sum += d;
                }
                // each phase adds exactly one unit in total (the step settles at its full height)
                let fix = (1.0 - sum) as f32;
                k[LAG] += fix;
                k
            })
            .collect()
    })
}

/// A band-limited output: steps go in at CPU-clock times, finished 44.1 kHz samples come out.
pub struct Blip {
    /// output samples per clock, 32.32 fixed point
    step: u64,
    ker: &'static [[f32; WIDTH]],
    buf: Vec<f32>,
    /// absolute (lagged) output index of buf[0]
    base: u64,
    acc: f32,
    /// samples still to drop at the very start (the kernel's lag)
    skip: usize,
    /// an extra one-pole low-pass applied to this output when reading (FDS's RC filter), as (coefficient, state)
    lowpass: Option<(f32, f32)>,
}

impl Blip {
    pub fn new(clock: f64) -> Blip {
        Blip { step: ((RATE as f64 / clock) * 4294967296.0).round() as u64, ker: kernel(), buf: vec![0.0; 4096], base: 0, acc: 0.0, skip: LAG, lowpass: None }
    }

    /// Adds a one-pole low-pass at `hz` to this output.
    pub fn with_lowpass(mut self, hz: f64) -> Blip {
        self.lowpass = Some(((-2.0 * std::f64::consts::PI * hz / RATE as f64).exp() as f32, 0.0));
        self
    }

    /// The 32.32 output position of clock `t`.
    #[inline]
    fn pos(&self, t: u64) -> u64 { (t as u128 * self.step as u128) as u64 }

    /// A step of height `delta` at clock `t` (t never earlier than the last `read_until`).
    #[inline]
    pub fn add(&mut self, t: u64, delta: f32) {
        if delta == 0.0 { return; }
        let p = self.pos(t);
        // (a step can't land before what was read already; clamp rather than trust every caller)
        let i = (p >> 32).saturating_sub(self.base) as usize;
        let phase = ((p >> (32 - PHASE_BITS)) as usize) & (PHASES - 1);
        if i + WIDTH > self.buf.len() { self.buf.resize((i + WIDTH).next_power_of_two(), 0.0); }
        let k = &self.ker[phase];
        let b = &mut self.buf[i..i + WIDTH];
        for j in 0..WIDTH { b[j] += delta * k[j]; }
    }

    /// Appends every sample complete before clock `t` to `out` (mono).
    pub fn read_until(&mut self, t: u64, out: &mut Vec<f32>) {
        let end = self.pos(t) >> 32;
        if end <= self.base { return; }
        let n = (end - self.base) as usize;
        if n + WIDTH > self.buf.len() { self.buf.resize((n + WIDTH).next_power_of_two(), 0.0); }
        let skip = self.skip.min(n);
        self.skip -= skip;
        out.reserve(n - skip);
        let mut acc = self.acc;
        match &mut self.lowpass {
            None => for (i, d) in self.buf[..n].iter().enumerate() {
                if i >= skip { out.push(acc); }
                acc += d - acc * LEAK;
            },
            Some((a, y)) => for (i, d) in self.buf[..n].iter().enumerate() {
                *y = acc + (*y - acc) * *a;
                if i >= skip { out.push(*y); }
                acc += d - acc * LEAK;
            },
        }
        self.acc = acc;
        self.buf.copy_within(n.., 0);
        let len = self.buf.len();
        self.buf[len - n..].fill(0.0);
        self.base = end;
    }

    /// Like `read_until`, adding into `out[from..]` (which holds as many samples as this output gives).
    pub fn mix_until(&mut self, t: u64, out: &mut Vec<f32>, from: usize) {
        let mut tmp = Vec::new();
        self.read_until(t, &mut tmp);
        if out.len() < from + tmp.len() { out.resize(from + tmp.len(), 0.0); }
        for (o, v) in out[from..].iter_mut().zip(tmp) { *o += v; }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_steps_sum_to_one() {
        for k in kernel() { let s: f32 = k.iter().sum(); assert!((s - 1.0).abs() < 1e-5, "{s}"); }
    }

    #[test]
    fn square_wave_has_no_aliases() {
        // a 5 kHz-ish square from a 1.79 MHz clock: odd harmonics only up to Nyquist; aliases would land in between
        let clock = 1789772.7272;
        let mut b = Blip::new(clock);
        let half = 179u64; // 4999.4 Hz
        let mut out = Vec::new();
        let mut t = 0;
        let mut v = 1.0f32;
        let total = (clock * 1.0) as u64;
        b.add(0, 0.5);
        while t < total {
            t += half;
            v = -v;
            b.add(t, v);
            if t % (half * 64) == 0 { b.read_until(t, &mut out); }
        }
        b.read_until(total, &mut out);
        let n = 32768;
        let x = &out[4096..4096 + n];
        // energy at the fundamental vs the strongest bin away from harmonics (by a direct DFT at a few frequencies)
        let f0 = clock / (2.0 * half as f64);
        let dft = |f: f64| {
            let (mut re, mut im) = (0f64, 0f64);
            for (i, &s) in x.iter().enumerate() {
                let w = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / n as f64).cos();
                let a = 2.0 * std::f64::consts::PI * f * i as f64 / RATE as f64;
                re += s as f64 * w * a.cos();
                im += s as f64 * w * a.sin();
            }
            (re * re + im * im).sqrt()
        };
        let fund = dft(f0);
        // 5th harmonic (25 kHz) would alias to 19.1 kHz; 7th (35 kHz) to 9.1 kHz
        for alias in [RATE as f64 - 5.0 * f0, 7.0 * f0 - RATE as f64] {
            let a = dft(alias);
            assert!(20.0 * (a / fund).log10() < -70.0, "alias at {alias:.0} Hz: {:.1} dB", 20.0 * (a / fund).log10());
        }
    }
}
