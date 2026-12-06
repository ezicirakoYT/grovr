//! The classic predictor (modes fast … extra, and every pre-"new" file): a high-order linear predictor whose
//! coefficients are the least-squares solution over an exponentially forgotten past, re-solved every `period`
//! samples. The decoder keeps the correlation of the newest sample with each lag, rebuilds the covariance matrix
//! from it by the shift recursion R[i][j] = (R[i-1][j-1] - x_i·x_j)/λ (plus λ^t times the matrix of the first
//! window), and solves by LDLᵀ. In stereo each channel's regressors are its own past and the other channel's
//! (for the second channel that includes the first channel's current sample).
//!
//! Everything is IEEE double arithmetic in a fixed order, so the order of every sum here is the format's.

/// Solves the system whose lower triangle is at `a` (row stride `st`) for the right-hand side at `b`, in place,
/// by LDLᵀ with `d` as the diagonal (all offsets into `m`, with b < d < a). False when a pivot is (nearly) zero.
/// The products are formed as (L[i][k]·D[k])·L[j][k] and (L[i][k]·L[i][k])·D[k], subtracted in order of k.
pub fn ldl(m: &mut [f64], a: usize, b: usize, d: usize, n: usize, st: usize) -> bool {
    const EPS: f64 = 1.0 / 131072.0;
    if n == 0 { return true; }
    let (lo, am) = m.split_at_mut(a);
    let (lb, ld) = lo.split_at_mut(d);
    let bv = &mut lb[b..b + n];
    let dv = &mut ld[..n];
    dv[0] = am[0];
    if EPS > dv[0].abs() { return false; }
    am[0] = 1.0;
    let mut t = [0.0f64; 128];
    for i in 1..n {
        let (prev, cur) = am.split_at_mut(i * st);
        let ri = &mut cur[..=i];
        for j in 0..i {
            let rj = &prev[j * st..j * st + j];
            let mut x = ri[j];
            for (tk, l) in t[..j].iter().zip(rj) { x -= tk * l; }
            let l = x / dv[j];
            ri[j] = l;
            t[j] = l * dv[j];
        }
        let mut x = ri[i];
        ri[i] = 1.0;
        for (l, dk) in ri[..i].iter().zip(&dv[..i]) { x -= l * l * dk; }
        dv[i] = x;
        if EPS > x.abs() { return false; }
    }
    for i in 1..n {
        let row = &am[i * st..i * st + i];
        let mut x = bv[i];
        for (l, bk) in row.iter().zip(&bv[..i]) { x -= l * bk; }
        bv[i] = x;
    }
    bv[n - 1] /= dv[n - 1];
    for i in (0..n - 1).rev() {
        let mut x = bv[i] / dv[i];
        for k in i + 1..n { x -= am[k * st + i] * bv[k]; }
        bv[i] = x;
    }
    true
}

/// λ^e by repeated squaring, in the format's order.
fn powi(l: f64, mut e: u32) -> f64 {
    let (mut r, mut b) = (1.0, l);
    while e != 0 {
        if e & 1 != 0 { r *= b; }
        e >>= 1;
        b *= b;
    }
    r
}

/// Loop trip counts of the vector kernels: `n` elements `step` at a time, always at least once.
fn trips(n: usize, step: usize) -> usize { if n == 0 { 1 } else { n.div_ceil(step) } }

/// Dot product of `w` with `x` (groups of four, two partial sums: pairs (0+1) and (2+3) of each group).
fn dot4(acc: &mut [f64; 2], x: impl Fn(usize) -> f64, w: &[f64], w0: usize, groups: usize) {
    for g in 0..groups {
        let i = 4 * g;
        let p = |k: usize| x(i + k) * w.get(w0 + i + k).copied().unwrap_or(0.0);
        acc[0] += p(0) + p(1);
        acc[1] += p(2) + p(3);
    }
}

const RAD: f64 = 1.0 / 1073741824.0;
const S: usize = 128;

// Stereo state, laid out as the format's predictor keeps it (offsets in doubles), so that every read, also the
// ones past a short vector, sees what the encoder's saw.
const V: [usize; 2] = [0x40 / 8, 0x850 / 8];
const W: [usize; 2] = [0x1060 / 8, 0x1460 / 8];
const D: usize = 0x1860 / 8;
const M: [usize; 2] = [0x1c60 / 8, 0x21c60 / 8];
const A: usize = 0x41c60 / 8;
const H: [usize; 2] = [0x61c60 / 8, 0x63c60 / 8];
const HLEN: usize = 1024;
const SIZE: usize = 0x65c70 / 8;

pub struct Stereo {
    n: usize,
    own: usize,
    cross: usize,
    period: u32,
    lambda: f64,
    cnt: [u32; 2],
    last: [u32; 2],
    pos: [usize; 2],
    mem: Vec<f64>,
    /// Set while the other predictor is in use: re-solving is put off.
    pub nosolve: [bool; 2],
}

impl Stereo {
    /// `n` taps per channel, `cross` of them on the other channel, re-solved every `period` samples.
    pub fn new(n: usize, cross: usize, period: u32, lambda: f64) -> Result<Stereo, String> {
        if n > 128 || cross > n || n == 0 { return Err(format!("unsupported predictor order {n}/{cross}")); }
        let own = n - cross;
        let mut mem = vec![0.0; SIZE];
        mem[W[0]] = 1.0;
        mem[W[1]] = 1.0;
        Ok(Stereo { n, own, cross, period, lambda, cnt: [0; 2], last: [0; 2], pos: [H[0] + HLEN - 1 - own, H[1] + HLEN - 1 - own], mem, nosolve: [false; 2] })
    }

    /// Channel `c`'s history, newest first (element `k` is k samples back from the newest pushed).
    fn h(&self, c: usize, k: usize) -> f64 { self.mem.get(self.pos[c] + k).copied().unwrap_or(0.0) }

    pub fn predict(&self, c: usize) -> f64 {
        let o = 1 - c;
        let mut acc = [0.0f64; 2];
        let g1 = trips(self.own, 4);
        dot4(&mut acc, |k| self.h(c, k), &self.mem, W[c], g1);
        let g2 = trips(self.cross, 4);
        dot4(&mut acc, |k| self.h(o, k), &self.mem, W[c] + 4 * g1, g2);
        acc[0] + acc[1]
    }

    pub fn push(&mut self, c: usize, x: f64) {
        let own = self.own;
        if self.pos[c] == H[c] {
            for r in 0..own { self.mem[H[c] + HLEN - own + r] = self.mem[H[c] + r]; }
            self.pos[c] = H[c] + HLEN - own;
        }
        self.pos[c] -= 1;
        self.mem[self.pos[c]] = x;
        self.cnt[c] = self.cnt[c].wrapping_add(1);
        let cnt = self.cnt[c];
        if (cnt as usize) < own + 1 { return; }
        if cnt as usize == own + 1 {
            self.first_window(c);
            self.last[c] = cnt;
        }
        self.correlate(c);
        if cnt.wrapping_sub(self.last[c]) >= self.period {
            let v0 = self.mem[V[c]];
            if RAD > v0 && v0 != 0.0 {
                for e in 0..=2 * self.n { self.mem[V[c] + e] = 0.0; }
            }
            if self.nosolve[c] { return; }
            self.solve(c);
            self.last[c] = cnt;
        }
    }

    /// The matrix of the first full window (products of the history at that moment).
    fn first_window(&mut self, c: usize) {
        let (own, n, o, m) = (self.own, self.n, 1 - c, M[c]);
        for i in 0..own {
            for j in 0..=i { self.mem[m + i * S + j] = self.h(c, j + 1) * self.h(c, i + 1); }
        }
        for i in own + 1..n {
            for j in 0..own { self.mem[m + i * S + j] = self.h(o, i - own) * self.h(c, j + 1); }
            for j in own + 1..=i { self.mem[m + i * S + j] = self.h(o, j - own) * self.h(o, i - own); }
        }
    }

    /// Folds the newest sample of channel `c` into its correlation vector.
    fn correlate(&mut self, c: usize) {
        let o = 1 - c;
        let (a, b) = (self.h(c, 0), self.h(o, 0));
        let l = self.lambda;
        let mut vi = V[c];
        let mut prev = a;
        let step = |mem: &mut Vec<f64>, next: f64, prev: &mut f64, vi: &mut usize| {
            mem[*vi] = mem[*vi] * l + *prev * a;
            mem[*vi + 1] = mem[*vi + 1] * l + next * b;
            *prev = next;
            *vi += 2;
        };
        let mut k = 1;
        for _ in 0..2 * trips(self.own, 2) { let nx = self.h(c, k); k += 1; step(&mut self.mem, nx, &mut prev, &mut vi); }
        let mut k = 0;
        for _ in 0..2 * trips(self.cross, 2) { let nx = self.h(o, k); k += 1; step(&mut self.mem, nx, &mut prev, &mut vi); }
        self.mem[vi] = self.mem[vi] * l + prev * a;
    }

    fn solve(&mut self, c: usize) {
        let (n, own) = (self.n, self.own);
        let (v, w, m) = (V[c], W[c], M[c]);
        let (pc, po) = (self.pos[c], self.pos[1 - c]);
        let mem = &mut self.mem;
        if 0.5 > mem[v] {
            mem[w] = 1.0;
            for i in 1..n { mem[w + i] = 0.0; }
            return;
        }
        let cnt = self.cnt[c];
        let inv = 1.0 / self.lambda;
        let decay = if cnt < 48000 { Some(powi(self.lambda, cnt.wrapping_sub(own as u32).wrapping_sub(1))) } else { None };
        let at = |mem: &[f64], p: usize| mem.get(p).copied().unwrap_or(0.0);
        let cell = |mem: &[f64], prev: f64, hh: f64, i: usize, j: usize| -> f64 {
            let t = (prev - hh) * inv;
            match decay { Some(x2) => t + x2 * mem[m + i * S + j], None => t }
        };
        for i in 0..own {
            let hi = at(mem, pc + i);
            mem[A + i * S] = cell(mem, mem[v + 2 * i], hi * at(mem, pc), i, 0);
            for j in 1..=i {
                mem[A + i * S + j] = cell(mem, mem[A + (i - 1) * S + j - 1], hi * at(mem, pc + j), i, j);
            }
            mem[w + i] = mem[v + 2 * i + 2];
            mem[A + own * S + i] = mem[v + 2 * i + 1];
        }
        for i in own + 1..n {
            let y = at(mem, po + i - own - 1);
            mem[A + i * S] = cell(mem, mem[v + 2 * i], y * at(mem, pc), i, 0);
            for j in 1..own {
                mem[A + i * S + j] = cell(mem, mem[A + (i - 1) * S + j - 1], y * at(mem, pc + j), i, j);
            }
        }
        for i in own..n {
            mem[A + i * S + own] = mem[v + 2 * i + 1];
            for j in own + 1..=i {
                let hh = at(mem, po + i - own - 1) * at(mem, po + j - own - 1);
                mem[A + i * S + j] = cell(mem, mem[A + (i - 1) * S + j - 1], hh, i, j);
            }
            mem[w + i] = mem[v + 2 * i + 2];
        }
        if ldl(mem, A, w, D, n, S) { return; }
        for i in 0..n { mem[w + i] = 0.0; }
        for e in 1..=n {
            if mem[v] == mem[v + 2 * e] { mem[w + e - 1] = 1.0; return; }
        }
        // Fall back to the channel's own past only.
        let early = cnt < 48000;
        for i in 0..own {
            let hi = at(mem, pc + i);
            for j in 0..=i {
                let prev = if j == 0 { mem[v + 2 * i] } else { mem[A + (i - 1) * S + j - 1] };
                let t = (prev - hi * at(mem, pc + j)) * inv;
                mem[A + i * S + j] = if early { t + mem[m + i * S + j] } else { t };
            }
            mem[w + i] = mem[v + 2 * i + 2];
        }
        if !ldl(mem, A, w, D, own, S) {
            mem[w] = 1.0;
            for i in 1..own { mem[w + i] = 0.0; }
        }
    }
}

// Mono state, likewise.
const MV: usize = 0x30 / 8;
const MW: usize = 0x440 / 8;
const MD: usize = 0x840 / 8;
const MM: usize = 0xc40 / 8;
const MA: usize = 0x20c40 / 8;
const MH: usize = 0x40c40 / 8;
const MSIZE: usize = 0x42c50 / 8;

pub struct Mono {
    n: usize,
    period: u32,
    lambda: f64,
    cnt: u32,
    last: u32,
    pos: usize,
    mem: Vec<f64>,
    pub nosolve: bool,
}

impl Mono {
    pub fn new(n: usize, period: u32, lambda: f64) -> Result<Mono, String> {
        if n > 128 || n == 0 { return Err(format!("unsupported predictor order {n}")); }
        let mut mem = vec![0.0; MSIZE];
        mem[MW] = 1.0;
        Ok(Mono { n, period, lambda, cnt: 0, last: 0, pos: MH + HLEN - 1 - n, mem, nosolve: false })
    }

    fn h(&self, k: usize) -> f64 { self.mem.get(self.pos + k).copied().unwrap_or(0.0) }

    pub fn predict(&self) -> f64 {
        let mut acc = [0.0f64; 2];
        dot4(&mut acc, |k| self.h(k), &self.mem, MW, trips(self.n, 4));
        acc[0] + acc[1]
    }

    pub fn push(&mut self, x: f64) {
        let n = self.n;
        if self.pos == MH {
            for r in 0..n { self.mem[MH + HLEN - n + r] = self.mem[MH + r]; }
            self.pos = MH + HLEN - n;
        }
        self.pos -= 1;
        self.mem[self.pos] = x;
        self.cnt = self.cnt.wrapping_add(1);
        let cnt = self.cnt;
        if (cnt as usize) < n + 1 { return; }
        if cnt as usize == n + 1 {
            for i in 0..n {
                for j in 0..=i { self.mem[MM + i * S + j] = self.h(j + 1) * self.h(i + 1); }
            }
            self.last = cnt;
        }
        let (l, h0) = (self.lambda, self.h(0));
        let mut e = 0;
        for _ in 0..2 * trips(n, 2) + 1 {
            let hv = self.h(e);
            self.mem[MV + e] = self.mem[MV + e] * l + hv * h0;
            e += 1;
        }
        if cnt.wrapping_sub(self.last) >= self.period {
            let v0 = self.mem[MV];
            if RAD > v0 && v0 != 0.0 {
                for e in 0..=n { self.mem[MV + e] = 0.0; }
            }
            if self.nosolve { return; }
            self.solve();
            self.last = cnt;
        }
    }

    fn solve(&mut self) {
        let n = self.n;
        if 0.5 > self.mem[MV] {
            self.mem[MW] = 1.0;
            for i in 1..n { self.mem[MW + i] = 0.0; }
            return;
        }
        let cnt = self.cnt;
        let inv = 1.0 / self.lambda;
        let decay = if cnt < 48000 { Some(powi(self.lambda, cnt.wrapping_sub(n as u32).wrapping_sub(1))) } else { None };
        for i in 0..n {
            for j in 0..=i {
                let prev = if j == 0 { self.mem[MV + i] } else { self.mem[MA + (i - 1) * S + j - 1] };
                let t = (prev - self.h(i) * self.h(j)) * inv;
                self.mem[MA + i * S + j] = match decay { Some(x2) => t + x2 * self.mem[MM + i * S + j], None => t };
            }
            self.mem[MW + i] = self.mem[MV + i + 1];
        }
        if ldl(&mut self.mem, MA, MW, MD, n, S) { return; }
        for i in 0..n { self.mem[MW + i] = 0.0; }
        for e in 1..=n {
            if self.mem[MV] == self.mem[MV + e] { self.mem[MW + e - 1] = 1.0; return; }
        }
        self.mem[MW] = 1.0;
    }
}
