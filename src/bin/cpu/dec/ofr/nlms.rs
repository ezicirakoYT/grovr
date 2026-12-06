//! The predictor of the "new" modes (turbonew … ultranew): per channel a cascade of single-precision NLMS
//! filters (each stage predicts what the previous stages left, from its own channel's and in stereo the other
//! channel's stage input), after a first-order pre-emphasis; the stage outputs are summed and the partial sums
//! mixed by a small least-squares combiner. The classic predictor runs alongside, and the block says per segment
//! (one re-solve period) and channel which of the two predicts.
use super::lpc;
use super::rc::{cvt, Model, Rc};

/// Loop trips of the 8-wide float kernels (at least one).
fn trips8(n: usize) -> usize { if n == 0 { 1 } else { n.div_ceil(8) } }

/// One stage input history: a float ring that slides back to the front when it reaches its capacity.
struct Hist {
    buf: Vec<f32>,
    cur: usize,
    len: usize,
}

const CAP: usize = 1024;

impl Hist {
    fn new(len: usize) -> Hist { Hist { buf: vec![0.0; CAP + 64], cur: len, len } }
    fn at(&self, i: isize) -> f32 { if i < 0 { 0.0 } else { self.buf.get(i as usize).copied().unwrap_or(0.0) } }
    fn advance(&mut self) {
        self.cur += 1;
        if self.cur == CAP {
            for r in 0..self.len { self.buf[r] = self.buf[CAP - self.len + r]; }
            self.cur = self.len;
        }
        self.buf[self.cur] = 0.0;
    }
}

/// An NLMS filter over `len` taps of its own history and `other` taps of the other channel's.
struct Stage {
    w: Vec<f32>,
    wo: Vec<f32>,
    len: usize,
    other: usize,
    energy: f64,
    mu: f64,
    delta: f64,
}

impl Stage {
    fn new(len: usize, other: usize, mu: f64, delta: f64) -> Stage {
        Stage { w: vec![0.0; 8 * trips8(len) + 8], wo: vec![0.0; 8 * trips8(other) + 8], len, other, energy: 0.0, mu, delta }
    }

    fn predict(&self, h: &Hist, ho: Option<&Hist>) -> f64 {
        let mut acc = [0.0f32; 4];
        dot(&mut acc, h, h.cur as isize - self.len as isize, &self.w[..8 * trips8(self.len)]);
        if let Some(ho) = ho { dot(&mut acc, ho, ho.cur as isize - self.other as isize + 1, &self.wo[..8 * trips8(self.other)]); }
        (acc[0] as f64 + acc[1] as f64) + (acc[2] as f64 + acc[3] as f64)
    }

    fn update(&mut self, h: &Hist, ho: Option<&Hist>, err: f32) {
        let sq = |x: f32| { let d = x as f64; d * d };
        let c = h.cur as isize;
        let mut e = self.energy - sq(h.at(c - self.len as isize - 1));
        e = sq(h.at(c - 1)) + e;
        if let Some(ho) = ho {
            let co = ho.cur as isize;
            e -= sq(ho.at(co - self.other as isize));
            e = sq(ho.at(co)) + e;
        }
        self.energy = e;
        let m = ((err as f64 * self.mu) / (e + self.delta)) as f32;
        let n = 8 * trips8(self.len);
        adapt(&mut self.w[..n], h, c - self.len as isize, m);
        if let Some(ho) = ho {
            let n = 8 * trips8(self.other);
            adapt(&mut self.wo[..n], ho, ho.cur as isize - self.other as isize + 1, m);
            if self.other % 8 == 4 { for i in 4..8 { self.w[i] = 0.0; self.wo[i] = 0.0; } }
        } else if self.len % 8 == 4 {
            for i in 4..8 { self.w[i] = 0.0; }
        }
    }
}

/// acc[l] += x[4q + l]·w[4q + l], q ascending (four single-precision partial sums).
fn dot(acc: &mut [f32; 4], h: &Hist, base: isize, w: &[f32]) {
    if base >= 0 && base as usize + w.len() <= h.buf.len() {
        let x = &h.buf[base as usize..base as usize + w.len()];
        for (xc, wc) in x.chunks_exact(4).zip(w.chunks_exact(4)) {
            acc[0] += xc[0] * wc[0];
            acc[1] += xc[1] * wc[1];
            acc[2] += xc[2] * wc[2];
            acc[3] += xc[3] * wc[3];
        }
    } else {
        for (i, wv) in w.iter().enumerate() { acc[i & 3] += h.at(base + i as isize) * wv; }
    }
}

/// w[i] += x[i]·m.
fn adapt(w: &mut [f32], h: &Hist, base: isize, m: f32) {
    if base >= 0 && base as usize + w.len() <= h.buf.len() {
        let x = &h.buf[base as usize..base as usize + w.len()];
        for (wv, xv) in w.iter_mut().zip(x) { *wv += xv * m; }
    } else {
        for (i, wv) in w.iter_mut().enumerate() { *wv += h.at(base + i as isize) * m; }
    }
}

/// Least-squares mix of the K partial sums of the cascade, re-solved every `period` samples.
struct Mixer {
    k: usize,
    cnt: u32,
    last: u32,
    period: u32,
    lambda: f64,
    r: [f64; 64],
    p: [f64; 9],
    w: [f64; 8],
}

impl Mixer {
    fn new(k: usize, period: u32, lambda: f64, first: u32) -> Mixer {
        let mut w = [0.0; 8];
        w[0] = 1.0;
        Mixer { k, cnt: 0, last: first, period, lambda, r: [0.0; 64], p: [0.0; 9], w }
    }

    /// `x[0..=k]`: the partial sums (x[0] = 0).
    fn predict(&self, x: &[f64]) -> f64 {
        let mut y = 0.0;
        for i in 0..self.k { y += x[self.k - i] * self.w[i]; }
        y
    }

    /// `x[0..=k+1]`: the partial sums and, last, the value they predicted.
    fn update(&mut self, x: &[f64]) {
        let k = self.k;
        let l = self.lambda;
        self.cnt = self.cnt.wrapping_add(1);
        for i in 0..k {
            for j in 0..=i { self.r[i * 8 + j] = self.r[i * 8 + j] * l + x[k - j] * x[k - i]; }
        }
        let t = x[k + 1];
        for j in 0..=k { self.p[j] = self.p[j] * l + x[k + 1 - j] * t; }
        if self.cnt >= self.period.wrapping_add(self.last) {
            self.solve();
            self.last = self.cnt;
        }
    }

    fn solve(&mut self) {
        let k = self.k;
        let p0 = self.p[0];
        if 0.5 > p0 {
            if p0 != 0.0 && 1.0 / 1073741824.0 > p0 {
                for i in 0..k { for j in 0..=i { self.r[i * 8 + j] = 0.0; } }
                for j in 0..=k { self.p[j] = 0.0; }
            }
            self.w = [0.0; 8];
            self.w[0] = 1.0;
            return;
        }
        // scratch: right-hand side, diagonal, matrix
        let mut m = [0.0f64; 8 + 8 + 64];
        for i in 0..k { for j in 0..=i { m[16 + i * 8 + j] = self.r[i * 8 + j]; } }
        for j in 0..k { m[j] = self.p[j + 1]; }
        if lpc::ldl(&mut m, 16, 0, 8, k, 8) {
            self.w[..k].copy_from_slice(&m[..k]);
            return;
        }
        self.w = [0.0; 8];
        for e in 1..=k {
            if p0 == self.p[e] { self.w[e - 1] = 1.0; return; }
        }
        self.w[0] = 1.0;
    }
}

/// The cascade of one or two channels.
struct Cascade {
    ch: usize,
    k: usize,
    f: f64,
    dc: [f64; 2],
    stage: [Vec<Stage>; 2],
    hist: [Vec<Hist>; 2],
    mix: [Mixer; 2],
    pred: [[f64; 9]; 2],
    sums: [[f64; 10]; 2],
}

/// The cascade's parameters as a block gives them.
pub struct Params {
    k: usize,
    f: f64,
    x1: u32,
    period: u32,
    first: u32,
    mu: [f64; 8],
    len: [usize; 8],
    other: [usize; 8],
}

impl Cascade {
    fn new(ch: usize, p: &Params, delta: f64) -> Cascade {
        let x1 = p.x1 as f64;
        let lambda = (x1 - 1.0) / x1;
        let mk = |c: usize| -> (Vec<Stage>, Vec<Hist>) {
            let _ = c;
            let mut st = Vec::new();
            let mut hs = Vec::new();
            for s in 0..p.k {
                let other = if ch == 2 { p.other[s] } else { 0 };
                st.push(Stage::new(p.len[s], other, p.mu[s], delta));
                hs.push(Hist::new((p.len[s] + 1).max(other)));
            }
            (st, hs)
        };
        let (s0, h0) = mk(0);
        let (s1, h1) = if ch == 2 { mk(1) } else { (Vec::new(), Vec::new()) };
        Cascade {
            ch, k: p.k, f: p.f, dc: [0.0; 2], stage: [s0, s1], hist: [h0, h1],
            mix: [Mixer::new(p.k, p.period, lambda, p.first), Mixer::new(p.k, p.period, lambda, p.first)],
            pred: [[0.0; 9]; 2], sums: [[0.0; 10]; 2],
        }
    }

    fn predict(&mut self, c: usize) -> i32 {
        let o = 1 - c;
        self.sums[c][0] = 0.0;
        for s in 0..self.k {
            self.hist[c][s].advance();
            let ho = if self.ch == 2 { Some(&self.hist[o][s]) } else { None };
            let v = self.stage[c][s].predict(&self.hist[c][s], ho);
            self.pred[c][s] = v;
            self.sums[c][s + 1] = v + self.sums[c][s];
        }
        cvt(self.mix[c].predict(&self.sums[c]) + self.dc[c])
    }

    fn update(&mut self, c: usize, x: f64) {
        let xd = x - self.dc[c];
        self.dc[c] = x * self.f;
        let mut e = xd;
        for s in 0..self.k {
            let en = e - self.pred[c][s];
            let (hc, ho) = if c == 0 { let (a, b) = self.hist.split_at_mut(1); (&mut a[0], &b[0]) } else { let (a, b) = self.hist.split_at_mut(1); (&mut b[0], &a[0]) };
            let ho = if self.ch == 2 { Some(&ho[s]) } else { None };
            self.stage[c][s].update(&hc[s], ho, en as f32);
            let h = &mut hc[s];
            h.buf[h.cur] = e as f32;
            e = en;
        }
        self.sums[c][self.k + 1] = xd;
        let k = self.k;
        let xs = self.sums[c];
        self.mix[c].update(&xs[..k + 2]);
    }
}

/// Reads the cascade parameters (after the classic predictor's).
fn params(rc: &mut Rc, ch: usize) -> Result<Params, String> {
    let k = rc.shift(3) as usize + 1;
    let f = if rc.half() { rc.shift(10) as f64 * (1.0 / 1024.0) } else { 1.0 };
    let x1 = rc.shift(12);
    let x1 = if x1 == 0xfff { rc.u16() + 0x1001 } else { x1 + 2 };
    let period = 1u32 << rc.shift(3);
    let first = if rc.half() { rc.u16() } else { 64 };
    let mut p = Params { k, f, x1, period, first, mu: [0.0; 8], len: [0; 8], other: [0; 8] };
    const LEN: [(usize, usize); 4] = [(512, 128), (256, 64), (128, 32), (64, 16)];
    for s in 0..k {
        let sym = rc.shift(5);
        if sym == 31 {
            p.len[s] = rc.u8() as usize * 4 + 4;
            if ch == 2 { p.other[s] = rc.u8() as usize * 4; }
        } else {
            let (l, o) = *LEN.get(sym as usize).ok_or("bad filter length")?;
            p.len[s] = l;
            p.other[s] = o;
        }
        let ok = |n: usize| n % 8 == 0;
        if !(ok(p.len[s]) && (ch == 1 || ok(p.other[s])) || p.len[s] == 4 && (ch == 1 || p.other[s] == 4)) { return Err("bad filter length".into()); }
        if p.len[s] + 1 >= CAP || p.other[s] + 1 >= CAP { return Err("filter too long".into()); }
        p.mu[s] = rc.shift(10) as f64 / 1000.0;
    }
    Ok(p)
}

/// Reads the per-segment choice flags of `ch` channels: a two-symbol model per channel and previous flag.
fn flags(rc: &mut Rc, ch: usize, segments: usize) -> [Vec<u8>; 2] {
    let mut m: [[Model; 2]; 2] = [[Model::new(2, 0x8000), Model::new(2, 0x8000)], [Model::new(2, 0x8000), Model::new(2, 0x8000)]];
    let mut f: [Vec<u8>; 2] = [Vec::with_capacity(segments + 2), Vec::with_capacity(segments + 2)];
    let mut prev = [0usize; 2];
    for i in 0..=segments {
        for c in 0..ch {
            let ctx = if i == 0 { 0 } else { prev[c] };
            let s = rc.sym(&mut m[c][ctx]) as usize;
            prev[c] = s;
            f[c].push(s as u8);
        }
    }
    for v in f.iter_mut() { v.push(1); }
    f
}

pub struct Predictor {
    ch: usize,
    lpc1: Option<lpc::Mono>,
    lpc2: Option<lpc::Stereo>,
    casc: Cascade,
    flags: [Vec<u8>; 2],
    seg: u32,
    seglen: u32,
    idx: usize,
    mode: [u8; 2],
}

impl Predictor {
    /// Reads the parameters of a block of `samples` samples; `lo`/`hi` are the channels' value ranges.
    pub fn new(rc: &mut Rc, ch: usize, samples: usize, lo: [i32; 2], hi: [i32; 2]) -> Result<Predictor, String> {
        let x = rc.shift(12);
        let x = if x == 0xfff { rc.u16() + 0x1001 } else { x + 2 };
        let lambda = { let x = x as f64; (x - 1.0) / x };
        let p = rc.shift(3);
        let period = if p == 7 { rc.u16() + 1 } else { [32, 64, 128, 256, 512, 1024, 2048][p as usize] };
        let o = rc.shift(5);
        const ORDER: [(usize, usize); 9] = [(12, 4), (24, 8), (36, 12), (48, 16), (64, 20), (96, 32), (128, 40), (192, 64), (256, 80)];
        let (n, cross) = if o == 31 {
            let n = rc.u8() as usize + 1;
            (n, if ch == 2 { rc.u8() as usize } else { 0 })
        } else { *ORDER.get(o as usize).ok_or("bad predictor order")? };
        let cp = params(rc, ch)?;
        let mut delta: f64 = 1.0;
        for c in 0..ch { for v in [lo[c], hi[c]] { let a = (v as f64).abs(); if !(delta >= a) { delta = a; } } }
        let frames = samples / ch;
        let own = if ch == 2 { n.saturating_sub(cross) } else { n };
        let first = ((own + 1) as u32).min(frames as u32);
        let segments = ((frames as u32).wrapping_sub(first).wrapping_add(period).wrapping_sub(1) / period.max(1)) as usize;
        if segments > 0x14000 { return Err("too many segments".into()); }
        let flags = flags(rc, ch, segments);
        let (lpc1, lpc2) = if ch == 2 { (None, Some(lpc::Stereo::new(n, cross, period, lambda)?)) } else { (Some(lpc::Mono::new(n, period, lambda)?), None) };
        let casc = Cascade::new(ch, &cp, delta);
        let mode = [flags[0][0], if ch == 2 { flags[1][0] } else { 0 }];
        Ok(Predictor { ch, lpc1, lpc2, casc, flags, seg: first, seglen: period, idx: 1, mode })
    }

    /// Reconstructs interleaved samples in place from residuals; false on an out-of-range sample.
    pub fn run(&mut self, x: &mut [i32], lo: [i32; 2], hi: [i32; 2], sh: u32) -> bool {
        for f in x.chunks_exact_mut(self.ch) {
            if self.seg == 1 {
                for c in 0..self.ch {
                    let ns = self.flags[c].get(self.idx).copied() == Some(1);
                    if let Some(l) = self.lpc2.as_mut() { l.nosolve[c] = ns; }
                    if let Some(l) = self.lpc1.as_mut() { l.nosolve = ns; }
                }
            }
            for c in 0..self.ch {
                let (l, h) = (lo[c], hi[c]);
                let clamp = |e: i32| if e <= l { l } else if e >= h { h } else { e };
                let s;
                if self.mode[c] == 0 {
                    let e = match (&self.lpc1, &self.lpc2) { (Some(m), _) => m.predict(), (_, Some(s)) => s.predict(c), _ => 0.0 };
                    s = (clamp(cvt(e)).wrapping_add(f[c]) << sh) >> sh;
                    if s < l || s > h { return false; }
                    self.push_lpc(c, s as f64);
                    self.casc.predict(c);
                    self.casc.update(c, s as f64);
                } else {
                    let e = self.casc.predict(c);
                    s = (clamp(e).wrapping_add(f[c]) << sh) >> sh;
                    if s < l || s > h { return false; }
                    self.casc.update(c, s as f64);
                    self.push_lpc(c, s as f64);
                }
                f[c] = s;
            }
            self.seg = self.seg.wrapping_sub(1);
            if self.seg == 0 {
                for c in 0..self.ch { self.mode[c] = self.flags[c].get(self.idx).copied().unwrap_or(1); }
                self.seg = self.seglen;
                self.idx += 1;
            }
        }
        true
    }

    fn push_lpc(&mut self, c: usize, v: f64) {
        if let Some(l) = self.lpc2.as_mut() { l.push(c, v); }
        if let Some(l) = self.lpc1.as_mut() { l.push(v); }
    }
}

/// The extrafast mode: the cascade alone.
pub struct Plain {
    ch: usize,
    casc: Cascade,
}

impl Plain {
    pub fn new(rc: &mut Rc, ch: usize, lo: [i32; 2], hi: [i32; 2]) -> Result<Plain, String> {
        let cp = params(rc, ch)?;
        let mut delta: f64 = 1.0;
        for c in 0..ch { for v in [lo[c], hi[c]] { let a = (v as f64).abs(); if !(delta >= a) { delta = a; } } }
        Ok(Plain { ch, casc: Cascade::new(ch, &cp, delta) })
    }

    pub fn run(&mut self, x: &mut [i32], lo: [i32; 2], hi: [i32; 2], sh: u32) -> bool {
        for f in x.chunks_exact_mut(self.ch) {
            for c in 0..self.ch {
                let (l, h) = (lo[c], hi[c]);
                let e = self.casc.predict(c);
                let q = if e <= l { l } else if e >= h { h } else { e };
                let s = (q.wrapping_add(f[c]) << sh) >> sh;
                if s < l || s > h { return false; }
                self.casc.update(c, s as f64);
                f[c] = s;
            }
        }
        true
    }
}
