//! Band-limited step synthesis: the APU's outputs are steps at exact CPU-clock times. Each step goes into the output as
//! a band-limited impulse (a Kaiser-windowed sinc, 32 taps, 256 sub-sample phases, cut at 19.5 kHz) added to a
//! difference buffer, and a running sum turns the impulses back into steps, now without aliasing. The kernels are
//! integers that sum exactly to one unit per phase, so the running sum is the exact output level once a step's taps
//! have passed: that's what lets a seek start synthesizing late and still match a continuous decode sample for sample.
//! Then a DC-blocking high-pass like the console's output capacitor (DMG: 0.999958 per CPU clock).

/// CPU clocks per second.
pub const CLOCK: u64 = 4_194_304;
pub const RATE: u32 = 44_100;
/// Sample position in 32.32 fixed point per CPU clock: 44100 × 2^32 / 2^22, exact.
pub const POS_PER_CLOCK: u64 = 44_100 * 1024;
pub const TAPS: usize = 32;
const HALF: i64 = (TAPS / 2) as i64;
const PHASE_BITS: u32 = 8;
const PHASES: usize = 1 << PHASE_BITS;
const UNITY_BITS: u32 = 15;
/// Output level of one unit (amplitude step × master volume), before the high-pass.
const LEVEL: f64 = 1.0 / 480.0;

fn kernels() -> &'static [[i32; TAPS]] {
    static K: std::sync::OnceLock<Vec<[i32; TAPS]>> = std::sync::OnceLock::new();
    K.get_or_init(|| {
        fn i0(x: f64) -> f64 {
            let (mut s, mut t, mut k) = (1.0, 1.0, 1.0);
            while t > 1e-12 * s { t *= (x / (2.0 * k)).powi(2); s += t; k += 1.0; }
            s
        }
        let beta = 7.5;
        let fc = 19_500.0 / RATE as f64; // cutoff in cycles per sample
        let unity = (1i64 << UNITY_BITS) as f64;
        (0..PHASES).map(|p| {
            let frac = p as f64 / PHASES as f64;
            let mut h = [0f64; TAPS];
            for (j, v) in h.iter_mut().enumerate() {
                let x = j as f64 - (HALF - 1) as f64 - frac; // tap j is sample (step's sample - HALF + 1 + j)
                let w = (1.0 - (x / HALF as f64).powi(2)).max(0.0);
                let sinc = if x.abs() < 1e-12 { 1.0 } else { (std::f64::consts::PI * 2.0 * fc * x).sin() / (std::f64::consts::PI * 2.0 * fc * x) };
                *v = 2.0 * fc * sinc * i0(beta * w.sqrt()) / i0(beta);
            }
            let sum: f64 = h.iter().sum();
            let mut k = [0i32; TAPS];
            for j in 0..TAPS { k[j] = (h[j] / sum * unity).round() as i32; }
            // the rounding error goes to the biggest tap, so every phase sums to exactly one unit
            let err = (1i32 << UNITY_BITS) - k.iter().sum::<i32>();
            let big = (0..TAPS).max_by_key(|&j| k[j]).unwrap_or(0);
            k[big] += err;
            k
        }).collect()
    })
}

/// The two output channels' difference buffers, their running sums and high-pass state.
pub struct Synth {
    /// Off: steps are only counted into the level (fast-forward for a seek), not synthesized.
    pub on: bool,
    buf: [Vec<i32>; 2],
    /// The sample index of buf[_][0].
    base: i64,
    acc: [i64; 2],
    hp_x: [f64; 2],
    hp_y: [f64; 2],
    hp_r: f64,
    /// Sample position (32.32) per CPU clock: POS_PER_CLOCK (tests can mimic another player's resampling ratio).
    pub ratio: u64,
}

impl Synth {
    pub fn new() -> Synth {
        let r = 0.999958f64.powf(CLOCK as f64 / RATE as f64);
        // sample -TAPS onward: steps right at the start reach a little before sample 0
        Synth { on: true, buf: [vec![0; 4096], vec![0; 4096]], base: -(TAPS as i64), acc: [0; 2], hp_x: [0.0; 2], hp_y: [0.0; 2], hp_r: r, ratio: POS_PER_CLOCK }
    }

    /// The first sample index not yet handed out.
    pub fn base(&self) -> i64 { self.base }

    /// A step of (dl, dr) at CPU clock `clk`.
    #[inline]
    pub fn add(&mut self, clk: u64, dl: i32, dr: i32) {
        if !self.on || (dl == 0 && dr == 0) { return; }
        let pos = clk.wrapping_mul(self.ratio);
        let s = (pos >> 32) as i64;
        let ph = ((pos >> (32 - PHASE_BITS)) as usize) & (PHASES - 1);
        let start = s - HALF + 1 - self.base;
        if start < 0 { return; } // can't happen: steps come in time order, ahead of what was handed out
        let start = start as usize;
        if start + TAPS > self.buf[0].len() {
            let n = (start + TAPS + 1024).next_power_of_two();
            if n > 1 << 22 { return; }
            self.buf[0].resize(n, 0);
            self.buf[1].resize(n, 0);
        }
        let k = &kernels()[ph];
        if dl != 0 { for (b, &t) in self.buf[0][start..start + TAPS].iter_mut().zip(k) { *b += t * dl; } }
        if dr != 0 { for (b, &t) in self.buf[1][start..start + TAPS].iter_mut().zip(k) { *b += t * dr; } }
    }

    /// The CPU clock by which every step that reaches samples before `sample` must have been added.
    pub fn clock_for(&self, sample: i64) -> u64 {
        let s = (sample + HALF).max(0) as u64;
        // the first clock whose position is at or past sample s
        (s << 32).div_ceil(self.ratio)
    }

    /// Hands out the next `n` samples (interleaved stereo) into `out`, or just drops them when `out` is None.
    pub fn take(&mut self, n: usize, mut out: Option<&mut Vec<f32>>) {
        if n > self.buf[0].len() { for b in &mut self.buf { b.resize(n.next_power_of_two(), 0); } }
        let scale = LEVEL / (1i64 << UNITY_BITS) as f64;
        let r = self.hp_r;
        if let Some(o) = out.as_deref_mut() { o.reserve(n * 2); }
        for i in 0..n {
            let mut v = [0f32; 2];
            for c in 0..2 {
                self.acc[c] += self.buf[c][i] as i64;
                let x = self.acc[c] as f64 * scale;
                let y = x - self.hp_x[c] + r * self.hp_y[c];
                self.hp_x[c] = x;
                self.hp_y[c] = y;
                v[c] = y.clamp(-1.0, 1.0) as f32;
            }
            if let Some(o) = out.as_deref_mut() { o.push(v[0]); o.push(v[1]); }
        }
        for b in &mut self.buf {
            b.copy_within(n.., 0);
            let len = b.len();
            b[len - n..].fill(0);
        }
        self.base += n as i64;
    }

    /// Starts synthesizing from sample `at` on (after a fast-forward), with the output standing at `level` (left, right).
    pub fn restart(&mut self, at: i64, level: [i32; 2]) {
        self.on = true;
        for b in &mut self.buf { b.fill(0); }
        self.base = at;
        for c in 0..2 {
            self.acc[c] = (level[c] as i64) << UNITY_BITS;
            self.hp_x[c] = self.acc[c] as f64 * (LEVEL / (1i64 << UNITY_BITS) as f64);
            self.hp_y[c] = 0.0;
        }
    }
}
