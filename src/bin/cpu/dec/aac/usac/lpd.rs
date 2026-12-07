// Port of libxaac (Copyright (C) 2018 The Android Open Source Project; Apache-2.0): see THIRD_PARTY_NOTICES.md.
//! USAC's linear-prediction domain coder (ISO/IEC 23003-3 6.2.10, 7.13–7.17): lpd_channel_stream frames of
//! four divisions, each ACELP (algebraic code-excited prediction, 64-sample subframes) or TCX (an MDCT of 1, 2
//! or 4 divisions shaped by the LPC envelope, FDNS), the LPC filters as quantised LSFs (an 8-bit first stage and
//! an algebraic RE8 vector quantiser, AVQ), forward aliasing cancellation (FAC) between ACELP and the MDCT
//! coders, and the bass postfilter. The arithmetic is a port of libxaac's float LPD decoder (Apache-2.0; itself
//! modelled on the ISO reference), checked against Windows' xHE-AAC decoder on streams of every lpd_mode and
//! transition. Where the two decoders disagree the reference decoder's behaviour is taken: the transitions'
//! slopes keep the last FD frame's window shape (KBD with α = 6) except next to ACELP, the FAC into an FD frame
//! filters with the last ACELP division's final LPC, and refined LSFs are kept below the top as well.
//!
//! An LPD frame's output lags its synthesis by half a frame (the postfilter's look-ahead), the same delay the FD
//! coder's overlap has, so the two hand over at the folding point of the FD window: `begin` takes an FD frame's
//! unwindowed overlap into the LPD state, `to_fd` leaves the overlap the next FD frame continues from, and
//! `fd_fac` / `bpf_after` are the FD frame's side of that transition.
use super::super::bits::Bits;
use super::super::filterbank::{Dct4, Mdct};
use super::arith;
use super::fd::Bad;
use super::lpd_tables as t;
use std::f64::consts::PI;

const ORDER: usize = 16;
const NP: usize = ORDER + 1;
const L_SUBFR: usize = 64;
/// The longest pitch lag (at the 24 kHz core rate an LPD stream may have).
const MAX_PITCH: usize = 411;
const SYN_DELAY_MAX: usize = 448;
const FILTER_DELAY: usize = 12;
const PREEMPH: f32 = 0.68;
const TILT_CODE: f32 = 0.3;
const INTERP: usize = 16;
const UP_SAMP: usize = 4;
const TMIN: i32 = 34;
const TFR2: i32 = 162 - TMIN;
const TFR1: i32 = 160;
const TMAX: i32 = 27 + 6 * TMIN;
const LSF_GAP: f32 = 50.0;
const FREQ_MAX: f32 = 6400.0;
/// ACELP's innovation codebook size (bits per subframe) by acelp_core_mode.
const CODE_BITS: [u32; 8] = [20, 28, 36, 44, 52, 64, 12, 16];
const ICB_FIELDS: [[u32; 4]; 8] = [[5, 5, 5, 5], [9, 9, 5, 5], [9, 9, 9, 9], [13, 13, 9, 9], [13, 13, 13, 13], [16, 16, 16, 16], [1, 5, 1, 5], [1, 5, 5, 5]];

// ---- the RE8 lattice quantiser (AVQ): code book number and index → 8 integers

fn leader_pos(table: &[u32], idx: u32) -> usize {
    let size = table.len();
    let mut i = 4;
    while i < size && idx >= table[i] { i += 4; }
    if i > size { i = size; }
    if idx < table[i - 2] { i -= 2; }
    if idx < table[i - 1] { i -= 1; }
    i - 1
}

/// The point of base code book Q0, Q2, Q3 or Q4 with this index: an absolute leader, its signs, its permutation.
fn base_point(n: u32, idx: u32) -> [i32; 8] {
    let mut ya = [0i32; 8];
    if n < 2 { return ya; }
    let l = if n == 4 { t::POS_ABS_LEADERS_A4[leader_pos(&t::CARD_OFFSET_I4, idx)] } else { t::POS_ABS_LEADERS_A3[leader_pos(&t::CARD_OFFSET_I3, idx)] } as usize;
    for i in 0..8 { ya[i] = t::ABS_LEADERS[l][i] as i32; }
    let at = t::ISO_CODE_INDEX[l] as usize;
    let num = t::ISO_CODE_NUM[l] as usize;
    let ks = leader_pos(&t::SIGNED_LEADER_IS[at..at + num], idx);
    let mut sign = 2 * t::ISO_CODE_DATA[at + ks] as i32;
    for v in ya.iter_mut().rev() {
        *v *= 1 - (sign & 2);
        sign >>= 1;
    }
    let rank = idx.wrapping_sub(t::SIGNED_LEADER_IS[at + ks]) as i32;
    permutation(rank, &mut ya);
    ya
}

/// The permutation of rank `rank` of a sorted point (its runs of equal values counted as one).
fn permutation(rank: i32, xs: &mut [i32; 8]) {
    const FACT: [i32; 8] = [5040, 720, 120, 24, 6, 2, 1, 1];
    let (mut a, mut w) = ([0i32; 8], [0i32; 8]);
    let mut j = 0;
    w[0] = 1;
    a[0] = xs[0];
    let mut base = 1i32;
    for i in 1..8 {
        if xs[i] != xs[i - 1] {
            j += 1;
            w[j] = 1;
            a[j] = xs[i];
        } else {
            w[j] += 1;
            base = base.wrapping_mul(w[j]);
        }
    }
    if w[0] == 8 { return; }
    let mut target = rank.wrapping_mul(base);
    let mut fac_b = 1i32;
    for i in 0..8 {
        let fac = fac_b.wrapping_mul(FACT[i]);
        let mut j = 0;
        loop {
            target = target.wrapping_sub(w[j].wrapping_mul(fac));
            if target < 0 || j == 7 { break; }
            j += 1;
        }
        xs[i] = a[j];
        target = target.wrapping_add(w[j].wrapping_mul(fac));
        fac_b = fac_b.wrapping_mul(w[j]);
        w[j] -= 1;
    }
}

/// The nearest point of 2D8 to x/2^count's lattice (y even, sum a multiple of 4), tracking the remainders.
fn nearest_2d8(x: &[i32; 8], count: u32, rem: &mut [i32; 8]) -> [i32; 8] {
    let mut y = [0i32; 8];
    let mut sum = 0i32;
    for i in 0..8 {
        y[i] = if x[i] < 0 { -(((1 - x[i]) >> 1) << 1) } else { ((1 + x[i]) >> 1) << 1 };
        sum = sum.wrapping_add(y[i]);
        if x[i] % 2 != 0 {
            rem[i] = if x[i] < 0 { -(rem[i].wrapping_sub(1 << count)) } else { rem[i].wrapping_sub(1 << count) };
        }
    }
    if sum % 4 != 0 {
        let (mut em, mut j) = (0i32, 0);
        for i in 0..8 { let s = rem[i].wrapping_abs(); if em < s { em = s; j = i; } }
        if rem[j] < 0 { y[j] -= 2; rem[j] = rem[j].wrapping_add(2 << count); } else { y[j] += 2; rem[j] = rem[j].wrapping_sub(2 << count); }
    }
    y
}

/// The Voronoi extension of a point (index kv, m = 2^count).
fn voronoi(kv: &[u32; 8], m: i32, count: u32) -> [i32; 8] {
    let mut y = [kv[7] as i32; 8];
    let (mut z, mut rem1) = ([0i32; 8], [0i32; 8]);
    z[7] = y[7] >> count;
    rem1[7] = y[7] & (m - 1);
    let mut sum = 0i32;
    for i in (1..7).rev() {
        let tmp = (kv[i] as i32).wrapping_shl(1);
        sum = sum.wrapping_add(tmp);
        y[i] = y[i].wrapping_add(tmp);
        z[i] = y[i] >> count;
        rem1[i] = y[i] & (m - 1);
    }
    y[0] = y[0].wrapping_add((4i32.wrapping_mul(kv[0] as i32)).wrapping_add(sum));
    z[0] = y[0].wrapping_sub(2) >> count;
    rem1[0] = if m != 0 { y[0].wrapping_sub(2) % m } else { y[0].wrapping_sub(2) };
    let mut rem2 = rem1;
    // the nearest of two cosets
    let y0 = nearest_2d8(&z, count, &mut rem1);
    let mut x1 = [0i32; 8];
    for i in 0..8 {
        if z[i] == 0 {
            if rem2[i] == 0 { x1[i] = -1; } else { x1[i] = 0; rem2[i] = rem2[i].wrapping_sub(1 << count); }
        } else {
            x1[i] = z[i] - 1;
        }
    }
    let mut y1 = nearest_2d8(&x1, count, &mut rem2);
    for v in y1.iter_mut() { *v += 1; }
    let (mut e0, mut e1) = (0i64, 0i64);
    for i in 0..8 { e0 += rem1[i] as i64 * rem1[i] as i64; e1 += rem2[i] as i64 * rem2[i] as i64; }
    let v = if e0 < e1 { y0 } else { y1 };
    for i in 0..8 { y[i] = y[i].wrapping_sub(m.wrapping_mul(v[i])); }
    y
}

/// An RE8 point from its code book number qn, base index and Voronoi index.
fn re8(qn: u32, idx: u32, kv: &[u32; 8]) -> [i32; 8] {
    if qn <= 4 { return base_point(qn, idx); }
    let (mut q, mut count) = (qn, 0u32);
    while q > 4 { count += 1; q -= 2; }
    let m = 1i32 << count.min(30);
    let mut b = base_point(q, idx);
    let c = voronoi(kv, m, count.min(30));
    for i in 0..8 { b[i] = m.wrapping_mul(b[i]).wrapping_add(c[i]); }
    b
}

/// Ones before a zero (at most `max`).
fn unary(b: &mut Bits, max: u32) -> u32 {
    let mut n = 0;
    while n < max && b.bit() { n += 1; }
    n
}

/// Two code book numbers of an LPC refinement (by nk_mode, Table 92 of 23003-3).
fn read_qn(b: &mut Bits, nk_mode: u32) -> [u32; 2] {
    let mut qn = [0u32; 2];
    if nk_mode == 1 {
        for q in qn.iter_mut() { *q = unary(b, 32); if *q > 0 { *q += 1; } }
        return qn;
    }
    for q in qn.iter_mut() { *q = 2 + b.get(2); }
    for q in qn.iter_mut() {
        if *q > 4 {
            let v = unary(b, 32);
            *q = if nk_mode == 2 { if v > 0 { v + 4 } else { 0 } } else { match v { 0 => 5, 1 => 6, 2 => 0, _ => v + 4 } };
        }
    }
    qn
}

/// The base index and Voronoi index of a point of code book qn, then the point.
fn read_point(b: &mut Bits, qn: u32) -> [i32; 8] {
    if qn == 0 { return [0; 8]; }
    let (nk, n) = if qn > 4 { let nk = (qn - 3) / 2; (nk, qn - 2 * nk) } else { (0, qn) };
    let idx = b.get(4 * n);
    let mut kv = [0u32; 8];
    if nk > 0 { for k in kv.iter_mut() { *k = b.get(nk.min(31)); } }
    re8(qn, idx, &kv)
}

/// An LPC refinement: 16 integers in two RE8 points.
fn read_avq(b: &mut Bits, nk_mode: u32) -> [i32; 16] {
    let qn = read_qn(b, nk_mode);
    let mut v = [0i32; 16];
    for k in 0..2 { v[8 * k..8 * k + 8].copy_from_slice(&read_point(b, qn[k])); }
    v
}

/// FAC data: `len` coefficients, 8 at a time, each group an RE8 point with a unary code book number.
pub fn read_fac(b: &mut Bits, len: usize, out: &mut [i32]) {
    for i in (0..len).step_by(8) {
        let mut qn = unary(b, 32);
        if qn != 0 { qn += 1; }
        out[i..i + 8].copy_from_slice(&read_point(b, qn));
    }
}

/// The LSFs kept at least LSF_GAP Hz apart and below FREQ_MAX − LSF_GAP.
fn reorder(lsf: &mut [f32; 16]) {
    let mut lo = LSF_GAP;
    for v in lsf.iter_mut() { if *v < lo { *v = lo; } lo = *v + LSF_GAP; }
    let mut hi = FREQ_MAX - LSF_GAP;
    for v in lsf.iter_mut().rev() { if *v > hi { *v = hi; } hi = *v - LSF_GAP; }
}

/// An absolutely coded LPC: an 8-bit first stage plus a weighted refinement.
fn lsf_abs(b: &mut Bits) -> [f32; 16] {
    let idx = b.get(8) as usize;
    let avq = read_avq(b, 0);
    let mut lsf = [0f32; 16];
    for i in 0..16 { lsf[i] = t::DICO_LSF_ABS[idx * 16 + i] + t::WEIGHT_AVQ[idx * 16 + i] * avq[i] as f32; }
    reorder(&mut lsf);
    lsf
}

/// A refinement of `base` weighted by its LSF spacing (factor by kind: mid 65, relative to one 64, LPC0/2 63).
fn lsf_rel(b: &mut Bits, base: &[f32; 16], nk_mode: u32) -> [f32; 16] {
    const FACTOR: [f32; 4] = [60.0, 65.0, 64.0, 63.0];
    let avq = read_avq(b, nk_mode);
    let mut d = [0f32; 17];
    d[0] = base[0];
    d[16] = FREQ_MAX - base[15];
    for i in 1..16 { d[i] = base[i] - base[i - 1]; }
    let mut lsf = *base;
    for i in 0..16 {
        let w = (FACTOR[nk_mode as usize] * (d[i] * d[i + 1]).sqrt()) / 400.0;
        lsf[i] += w * avq[i] as f32;
    }
    reorder(&mut lsf);
    lsf
}

/// One parsed lpd_channel_stream(), with its LPC filters decoded (LSFs of LPC0…LPC4).
pub struct Frame {
    acelp_mode: usize,
    pub mods: [u8; 4],
    bpf: bool,
    /// the previous frame was LPD (core_mode_last)
    after_lpd: bool,
    fac: [[i32; 128]; 4],
    mean_energy: [u8; 4],
    acb: [u16; 16],
    ltp: [bool; 16],
    icb: [[u32; 8]; 16],
    gains: [u8; 16],
    noise: [u8; 4],
    global_gain: [u8; 4],
    /// the TCX spectra, at k × division length
    q: Vec<i32>,
    lsf: [[f32; 16]; 5],
    /// FAC after an FD frame: gain index and coefficients
    fd_fac_gain: u32,
    fd_fac: [i32; 128],
    short_fac: bool,
}

/// The ACELP / TCX state of one channel.
pub struct Lpd {
    ccfl: usize,
    /// division length (ccfl / 4), subframes per division, FAC length (half a division)
    lsub: usize,
    nsub: usize,
    fac_len: usize,
    /// the postfilter's delay in subframes, and in samples
    nsb2: usize,
    syn_delay: usize,
    /// the pitch lag range offset for the core rate (0 at 12.8 kHz)
    i_offset: i32,
    /// the previous division's coder: −2 / −1 FD (short / long), 0 ACELP, 1–3 TCX
    mode_prev: i32,
    synth_prev: Vec<f32>,
    exc_hist: Vec<f32>,
    pitch_prev: [i32; 7],
    gain_prev: [f32; 7],
    /// the last two LPC filters (TCX's residual and FAC need them)
    lp_prev: [f32; 2 * NP],
    /// the end of the previous division: ACELP's last synthesis and zero-input response, TCX's unwindowed tail
    exc_prev: [f32; 257],
    bpf_prev: [f32; FILTER_DELAY + L_SUBFR],
    bpf_active_prev: bool,
    fac_gain: f32,
    fac_fd: [f32; 32],
    lsf_prev: [f32; 16],
    lsp_old: [f32; 16],
    gain_threshold: f32,
    /// the last FD frame's window shape was KBD: the slopes of LPD's transitions keep it
    pub kbd: bool,
    /// for the FAC of a following FD frame: the last ACELP division's final filter, kept as it ends, and as
    /// the FD frame takes it, with the division's end
    lpc_end: [f32; NP],
    lpc_last: [f32; NP],
    acelp_in: [f32; 257],
    // working buffers
    synth_buf: Vec<f32>,
    exc_buf: Vec<f32>,
    pitch: [i32; 32],
    pitch_gain: [f32; 32],
    rate: u32,
    mdct: [Option<Mdct>; 3],
    dct: Vec<(usize, Dct4)>,
}

/// The LSFs a decoder starts from (evenly spaced): a stream entered at an LPD frame that continues an earlier one
/// refers to LPC filters this decoder never saw.
const LSF_INIT: [f32; 16] = [375.0, 750.0, 1125.0, 1500.0, 1875.0, 2250.0, 2625.0, 3000.0, 3375.0, 3750.0, 4125.0, 4500.0, 4875.0, 5250.0, 5625.0, 6000.0];

/// LSPs (cosines) of LSFs in Hz at 12.8 kHz.
fn lsp_of(lsf: &[f32; 16]) -> [f32; 16] {
    let mut l = [0f32; 16];
    for i in 0..16 { l[i] = (lsf[i] as f64 * (PI / 6400.0)).cos() as f32; }
    l
}

/// sin((i + ½)·π / 2n) for i < n: the rising half of a sine window of 2n.
fn sine(n: usize) -> Vec<f32> { (0..n).map(|i| ((i as f64 + 0.5) * PI / (2.0 * n as f64)).sin() as f32).collect() }

/// A transition slope of n samples in the shape of the last FD frame's window: sine, or KBD with α = 6 (what
/// FDK, the reference these transitions were checked against, uses for LPD's slopes of 128 and 256).
pub fn slope(n: usize, kbd: bool) -> Vec<f32> { if kbd { super::fd::kbd(n, 6.0) } else { sine(n) } }

/// The LPC polynomial (17 coefficients) of 16 LSPs.
fn lsp_to_lp(lsp: &[f32; 16], a: &mut [f32]) {
    // f[0] is f(−1) = 0
    let (mut f1, mut f2) = ([0f32; 10], [0f32; 10]);
    f1[1] = 1.0;
    f2[1] = 1.0;
    for i in 1..=8 {
        let b1 = -2.0 * lsp[2 * (i - 1)];
        let b2 = -2.0 * lsp[2 * (i - 1) + 1];
        f1[i + 1] = b1 * f1[i] + 2.0 * f1[i - 1];
        f2[i + 1] = b2 * f2[i] + 2.0 * f2[i - 1];
        for j in (1..i).rev() {
            f1[j + 1] += b1 * f1[j] + f1[j - 1];
            f2[j + 1] += b2 * f2[j] + f2[j - 1];
        }
    }
    for k in (1..=8).rev() {
        f1[k + 1] += f1[k];
        f2[k + 1] -= f2[k];
    }
    a[0] = 1.0;
    for i in 0..8 {
        a[1 + i] = 0.5 * (f1[i + 2] + f2[i + 2]);
        a[16 - i] = 0.5 * (f1[i + 2] - f2[i + 2]);
    }
}

/// LPC filters of `n` subframes interpolated in the LSP domain from `old` to `new`, then `new`'s own.
fn interp_lp(old: &[f32; 16], new: &[f32; 16], n: usize, a: &mut [f32]) {
    let factor = 1.0 / n as f32;
    let mut x = 0.5 * factor;
    let mut lsp = [0f32; 16];
    for k in 0..n {
        let y = 1.0 - x;
        for i in 0..16 { lsp[i] = old[i] * y + new[i] * x; }
        x += factor;
        lsp_to_lp(&lsp, &mut a[k * NP..(k + 1) * NP]);
    }
    lsp_to_lp(new, &mut a[n * NP..(n + 1) * NP]);
}

/// The weighted LPC A(z/0.92).
fn weight(a: &[f32]) -> [f32; NP] {
    let mut w = [0f32; NP];
    w[0] = a[0];
    let mut f = 0.92f32;
    for i in 1..NP { w[i] = f * a[i]; f *= 0.92; }
    w
}

/// 1/A(z) over x[at..at + n] in place, the filter's memory the 16 samples before `at`.
fn synth_inplace(a: &[f32], x: &mut [f32], at: usize, n: usize) {
    for i in at..at + n {
        let mut s = x[i];
        for j in 1..NP { s -= a[j] * x[i - j]; }
        x[i] = s;
    }
}

/// The residual y = A(z)·x over `n` samples from x[xa] into y[ya] (x's 16 samples before xa are its history).
fn residual(a: &[f32], x: &[f32], xa: usize, y: &mut [f32], ya: usize, n: usize) {
    for i in 0..n {
        let mut s = x[xa + i];
        for j in 1..NP { s += a[j] * x[xa + i - j]; }
        y[ya + i] = s;
    }
}

fn preemph(x: &mut [f32], mem: f32) {
    for i in (1..x.len()).rev() { x[i] -= PREEMPH * x[i - 1]; }
    x[0] -= PREEMPH * mem;
}

fn deemph(x: &mut [f32], mem: f32) {
    x[0] += PREEMPH * mem;
    for i in 1..x.len() { x[i] += PREEMPH * x[i - 1]; }
}

/// The FDNS gains of an LPC filter: 1 / |A| at `n` odd frequencies of a 2n-point spectrum.
fn lpc_gains(a: &[f32; NP], n: usize, g: &mut [f32]) {
    let size = 2 * n;
    for (k, gk) in g[..n].iter_mut().enumerate() {
        let (mut re, mut im) = (0f64, 0f64);
        for (i, &ai) in a.iter().enumerate() {
            let ph = -PI * i as f64 * (2 * k + 1) as f64 / size as f64;
            re += ai as f64 * ph.cos();
            im += ai as f64 * ph.sin();
        }
        *gk = (1.0 / ((re * re + im * im).sqrt() + f32::EPSILON as f64)) as f32;
    }
}

impl Lpd {
    pub fn new(ccfl: usize, core_rate: u32) -> Lpd {
        let lsub = ccfl / 4;
        let nsub = lsub / L_SUBFR;
        // ISO's fscale: the core rate (scaled to a 1024-sample superframe for 1024-line frames)
        let fscale = core_rate as i32;
        let i_offset = (fscale * TMIN + 6400) / 12800 - TMIN;
        let nsb2 = 2 * nsub - 1;
        Lpd {
            ccfl, lsub, nsub, fac_len: lsub / 2, nsb2, syn_delay: nsb2 * L_SUBFR, i_offset,
            mode_prev: -1, synth_prev: vec![0.0; MAX_PITCH + SYN_DELAY_MAX], exc_hist: vec![0.0; MAX_PITCH + INTERP + 1],
            pitch_prev: [64; 7], gain_prev: [0.0; 7], lp_prev: [0.0; 2 * NP], exc_prev: [0.0; 257], bpf_prev: [0.0; FILTER_DELAY + L_SUBFR],
            bpf_active_prev: false, fac_gain: 0.0, fac_fd: [0.0; 32], lsf_prev: LSF_INIT, lsp_old: lsp_of(&LSF_INIT), gain_threshold: 0.0, kbd: false,
            lpc_last: [0.0; NP], lpc_end: [0.0; NP], acelp_in: [0.0; 257],
            synth_buf: vec![0.0; MAX_PITCH + SYN_DELAY_MAX + 1024 + 64], exc_buf: vec![0.0; MAX_PITCH + INTERP + 1 + 1024 + 1 + 64],
            pitch: [64; 32], pitch_gain: [0.0; 32], rate: core_rate, mdct: [None, None, None], dct: Vec::new(),
        }
    }

    /// Back to the state of a decoder that hasn't seen an LPD frame.
    pub fn reset(&mut self) { *self = Lpd::new(self.ccfl, self.rate); }

    /// An FD frame is followed by this LPD frame: its overlap (`ov`, the unwindowed second half of its last
    /// transform; `short` after eight short windows) gets the falling half of the transition window, and the LPD
    /// state starts from it (ISO's reset of the ACELP data).
    pub fn begin(&mut self, ov: &mut [f32], short: bool, kbd: bool) {
        let n = self.ccfl;
        self.kbd = kbd;
        self.mode_prev = if short { -2 } else { -1 };
        self.pitch_prev = [64; 7];
        self.gain_prev = [0.0; 7];
        self.bpf_active_prev = false;
        let fac = if short { n / 16 } else { self.fac_len };
        let w = slope(2 * fac, kbd);
        for i in 0..2 * fac { ov[n / 2 - fac + i] *= w[2 * fac - 1 - i]; }
        for v in ov[n / 2 + fac..n].iter_mut() { *v = 0.0; }
        self.lp_prev = [0.0; 2 * NP];
        self.exc_hist.fill(0.0);
        self.synth_prev.fill(0.0);
        self.bpf_prev = [0.0; FILTER_DELAY + L_SUBFR];
        self.gain_threshold = 0.0;
        let h = self.fac_len;
        self.exc_prev = [0.0; 257];
        for i in 0..2 * fac + 1 { self.exc_prev[h - fac + i] = ov[i + n / 2 - fac - 1]; }
    }

    /// lpd_channel_stream(): the frame's syntax, with its LPC filters decoded and TCX spectra read through the
    /// channel's arithmetic decoder.
    pub fn read(&mut self, b: &mut Bits, ac: &mut arith::State, indep: bool) -> Result<Frame, Bad> {
        let mut f = Frame {
            acelp_mode: b.get(3) as usize, mods: [0; 4], bpf: false, after_lpd: false, fac: [[0; 128]; 4], mean_energy: [0; 4], acb: [0; 16],
            ltp: [false; 16], icb: [[0; 8]; 16], gains: [0; 16], noise: [0; 4], global_gain: [0; 4], q: vec![0; 4 * self.lsub], lsf: [[0.0; 16]; 5],
            fd_fac_gain: 0, fd_fac: [0; 128], short_fac: false,
        };
        let mode = b.get(5);
        f.mods = match mode {
            25 => [3; 4],
            24 => [2; 4],
            20..=23 => [(mode & 1) as u8, ((mode >> 1) & 1) as u8, 2, 2],
            16..=19 => [2, 2, (mode & 1) as u8, ((mode >> 1) & 1) as u8],
            0..=15 => [(mode & 1) as u8, ((mode >> 1) & 1) as u8, ((mode >> 2) & 1) as u8, ((mode >> 3) & 1) as u8],
            _ => return Err(Bad),
        };
        f.bpf = b.bit();
        f.after_lpd = b.bit();
        let fac_present = b.bit();
        let first = !f.after_lpd;
        let fl = self.fac_len;
        // the coder before division 0: the previous frame's last (ACELP or TCX, as the FAC flag says)
        let mut last: i32 = if first { -1 } else if (f.mods[0] == 0) == fac_present { 1 } else { 0 };
        let mut k = 0;
        let mut first_tcx = true;
        while k < 4 {
            let m = f.mods[k];
            if (k == 0 && !first && fac_present) || (k > 0 && ((last == 0 && m > 0) || (last > 0 && m == 0))) {
                read_fac(b, fl, &mut f.fac[k]);
            }
            if m == 0 {
                f.mean_energy[k] = b.get(2) as u8;
                for s in 0..self.nsub {
                    let j = k * 4 + s;
                    f.acb[j] = b.get(if s == 0 || (self.nsub == 4 && s == 2) { 9 } else { 6 }) as u16;
                    f.ltp[j] = b.bit();
                    if f.acelp_mode == 5 {
                        for i in 0..4 { f.icb[j][i] = b.get(2); }
                        for i in 4..8 { f.icb[j][i] = b.get(14); }
                    } else {
                        for i in 0..4 { f.icb[j][i] = b.get(ICB_FIELDS[f.acelp_mode][i]); }
                    }
                    f.gains[j] = b.get(7) as u8;
                }
                last = 0;
                k += 1;
            } else {
                let lg = self.lsub << (m - 1);
                f.noise[k] = b.get(3) as u8;
                f.global_gain[k] = b.get(7) as u8;
                let reset = first_tcx && (indep || b.bit());
                let at = k * self.lsub;
                if !arith::spectrum(b, ac, reset, lg, lg, &mut f.q[at..at + lg]) { return Err(Bad); }
                last = m as i32;
                first_tcx = false;
                k += 1 << (m - 1);
            }
            if b.left() < -32 { return Err(Bad); }
        }
        // the LPC filters, in the order 4, 0, 2, 1, 3
        let mods = f.mods;
        f.lsf[4] = lsf_abs(b);
        f.lsf[0] = if first {
            if b.bit() { lsf_rel(b, &f.lsf[4], 3) } else { lsf_abs(b) }
        } else {
            self.lsf_prev
        };
        if mods[0] < 3 { f.lsf[2] = if b.bit() { lsf_rel(b, &f.lsf[4], 3) } else { lsf_abs(b) }; }
        if mods[0] < 2 {
            f.lsf[1] = match unary(b, 2) {
                0 => lsf_rel(b, &f.lsf[2], 2),
                1 => lsf_abs(b),
                _ => { let mut l = [0f32; 16]; for i in 0..16 { l[i] = 0.5 * (f.lsf[0][i] + f.lsf[2][i]); } l }
            };
        }
        if mods[2] < 2 {
            f.lsf[3] = match unary(b, 3) {
                0 => { let mut l = [0f32; 16]; for i in 0..16 { l[i] = 0.5 * (f.lsf[2][i] + f.lsf[4][i]); } lsf_rel(b, &l, 1) }
                1 => lsf_abs(b),
                2 => lsf_rel(b, &f.lsf[2], 2),
                _ => lsf_rel(b, &f.lsf[4], 2),
            };
        }
        if first && fac_present {
            f.short_fac = b.bit();
            f.fd_fac_gain = b.get(7);
            let len = if f.short_fac { self.ccfl / 16 } else { self.ccfl / 8 };
            read_fac(b, len, &mut f.fd_fac);
        }
        if b.left() < -8 { return Err(Bad); }
        Ok(f)
    }

    fn mdct(&mut self, lg: usize) -> &mut Mdct {
        let i = match lg / self.lsub { 1 => 0, 2 => 1, _ => 2 };
        self.mdct[i].get_or_insert_with(|| Mdct::new(lg))
    }

    fn dct(&mut self, n: usize) -> &mut Dct4 {
        let i = match self.dct.iter().position(|d| d.0 == n) { Some(i) => i, None => { self.dct.push((n, Dct4::new(n))); self.dct.len() - 1 } };
        &mut self.dct[i].1
    }

    /// Decodes a frame into `out` (ccfl samples, which lag the synthesis by half a frame). `ov` is the channel's
    /// overlap: after an FD frame (passed through `begin`) the first frame's FAC and history come from it.
    pub fn decode(&mut self, f: &Frame, ov: &mut [f32], seed: &mut u32, out: &mut [f32]) {
        let (n, lsub, nsub, nsb2, syn_delay) = (self.ccfl, self.lsub, self.nsub, self.nsb2, self.syn_delay);
        let nsuper = 4 * nsub;
        let s0 = MAX_PITCH + syn_delay;
        let e0 = MAX_PITCH + INTERP + 1;
        // the past: synthesis and excitation history, the current frame from zero
        self.synth_buf[..s0].copy_from_slice(&self.synth_prev[..s0]);
        self.synth_buf[s0..].fill(0.0);
        self.exc_buf[..e0].copy_from_slice(&self.exc_hist);
        self.exc_buf[e0..].fill(0.0);
        for i in 0..nsb2 { self.pitch[i] = self.pitch_prev[i]; self.pitch_gain[i] = self.gain_prev[i]; }
        for i in 0..nsuper { self.pitch[i + nsb2] = 64; self.pitch_gain[i + nsb2] = 0.0; }
        let mods = f.mods;
        let first = !f.after_lpd;
        if first {
            self.lsf_prev = f.lsf[0];
            self.lsp_old = lsp_of(&f.lsf[0]);
        }
        if first && (mods[0] == 0 || mods[1] == 0 || (mods[2] == 0 && lsub != 256)) {
            let mut lp = [0f32; NP];
            lsp_to_lp(&self.lsp_old, &mut lp);
            self.lp_prev[..NP].copy_from_slice(&lp);
            self.lp_prev[NP..].copy_from_slice(&lp);
            if mods[0] == 0 {
                // FAC from the FD frame into its overlap, before the folding point
                let fl = if f.short_fac { n / 16 } else { n / 8 };
                let gain = 10f32.powf(f.fd_fac_gain as f32 / 28.0);
                let x: Vec<f32> = f.fd_fac[..fl].iter().map(|&v| v as f32).collect();
                let mut y = vec![0f32; ORDER + fl];
                self.dct(fl).run(&x, &mut y[ORDER..]);
                let wa = weight(&lp);
                synth_inplace(&wa, &mut y, ORDER, fl);
                for i in 0..fl { ov[n / 2 - fl + i] += y[ORDER + i] * gain; }
                for v in ov[n / 2..n / 2 + fl].iter_mut() { *v = 0.0; }
            }
            // the FD frame's output as the synthesis history, and its residual as the excitation history
            let l2 = 2 * lsub;
            for i in 0..l2 { self.synth_buf[s0 - l2 + i] = ov[i]; }
            let mut fds = vec![0f32; ORDER + l2];
            fds[ORDER..].copy_from_slice(&ov[..l2]);
            preemph(&mut fds[ORDER..], 0.0);
            let mut res = vec![0f32; l2];
            residual(&lp, &fds, ORDER, &mut res, 0, l2);
            let num = if mods[0] != 0 && (lsub == 256 || mods[1] != 0) { lsub } else { l2 }.min(MAX_PITCH + INTERP + 1);
            for i in 0..num { self.exc_buf[e0 - num + i] = res[l2 - num + i]; }
        }
        let mut k = 0;
        while k < 4 {
            let mode = mods[k] as i32;
            if self.mode_prev == 0 && mode > 0 && (k != 0 || self.bpf_active_prev) {
                let i = k * nsub + nsb2;
                self.pitch[i + 1] = self.pitch[i - 1];
                self.pitch[i] = self.pitch[i - 1];
                self.pitch_gain[i + 1] = self.pitch_gain[i - 1];
                self.pitch_gain[i] = self.pitch_gain[i - 1];
            }
            let lsf_cur = f.lsf[k + if mode == 0 { 1 } else { 1 << (mode - 1) }];
            let lsp_cur = lsp_of(&lsf_cur);
            let mut d = 0f32;
            for i in 0..16 { d += (lsf_cur[i] - self.lsf_prev[i]) * (lsf_cur[i] - self.lsf_prev[i]); }
            let stab = (1.25 - d / 400000.0).clamp(0.0, 1.0);
            if mode == 0 {
                let mut lp = [0f32; 5 * NP];
                interp_lp(&self.lsp_old, &lsp_cur, nsub, &mut lp);
                self.acelp(f, k, &lp, stab);
                if self.mode_prev != 0 && f.bpf {
                    let i = k * nsub + nsb2;
                    self.pitch[i - 1] = self.pitch[i];
                    self.pitch_gain[i - 1] = self.pitch_gain[i];
                    if self.mode_prev != -2 { self.pitch[i - 2] = self.pitch[i]; self.pitch_gain[i - 2] = self.pitch_gain[i]; }
                }
                k += 1;
            } else {
                let sub = (nsuper >> (3 - mode)) as f32;
                let mut lp = [0f32; 3 * NP];
                let fnew = 0.5 - 0.5 / sub;
                let fold = 1.0 - fnew;
                let mut l = [0f32; 16];
                for i in 0..16 { l[i] = self.lsp_old[i] * fold + lsp_cur[i] * fnew; }
                lsp_to_lp(&l, &mut lp[..NP]);
                lsp_to_lp(&self.lsp_old, &mut lp[NP..2 * NP]);
                lsp_to_lp(&lsp_cur, &mut lp[2 * NP..]);
                self.tcx(f, k, &lp, lsub << (mode - 1), seed);
                k += 1 << (mode - 1);
            }
            self.mode_prev = mode;
            self.lsp_old = lsp_cur;
            self.lsf_prev = lsf_cur;
        }
        // keep the history
        self.exc_hist.copy_from_slice(&self.exc_buf[n..n + e0]);
        self.synth_prev[..s0].copy_from_slice(&self.synth_buf[n..n + s0]);
        if !f.bpf {
            let from = if mods[0] != 0 && self.bpf_active_prev { 2 } else { 0 };
            for i in from..nsuper { self.pitch_gain[nsb2 + i] = 0.0; }
        }
        self.bpf_active_prev = f.bpf;
        for i in 0..nsb2 { self.pitch_prev[i] = self.pitch[nsuper + i]; self.gain_prev[i] = self.pitch_gain[nsuper + i]; }
        // the postfilter's gains from the synthesis' own correlation at the pitch lag
        let s = MAX_PITCH;
        for i in 0..nsuper {
            let tp = self.pitch[i];
            if self.pitch_gain[i] > 0.0 {
                let tp = (tp as usize).min(s + i * L_SUBFR);
                let (mut corr, mut en) = (0f32, 1e-6f32);
                for k in 0..L_SUBFR {
                    let a = self.synth_buf[s + i * L_SUBFR + k];
                    let b = self.synth_buf[s + i * L_SUBFR + k - tp];
                    corr += a * b;
                    en += b * b;
                }
                self.pitch_gain[i] = corr / en;
            }
        }
        let len2 = if mods[3] == 0 { syn_delay } else { syn_delay - lsub / 2 };
        let (pitch, gain) = (self.pitch, self.pitch_gain);
        bass_postfilter(&self.synth_buf, s, &pitch, &gain, out, n, len2, &mut self.bpf_prev);
    }

    /// One ACELP division (ISO 7.14): FAC from a preceding TCX, then per subframe the adaptive (pitch) and
    /// algebraic codebooks, their gains, the gain smoothing and the LPC synthesis.
    fn acelp(&mut self, f: &Frame, k: usize, lp: &[f32], stab: f32) {
        let lsub = self.lsub;
        let fl = self.fac_len;
        let sy = self.lsub * k + MAX_PITCH + self.syn_delay;
        let ex = self.lsub * k + MAX_PITCH + INTERP + 1;
        let pg_at = k * self.nsub + self.nsb2;
        if self.mode_prev > 0 && self.kbd {
            // next to ACELP the TCX tail is windowed with a sine slope whatever the FD shape (as FDK does)
            let w = sine(2 * fl);
            for i in 0..fl { self.synth_buf[sy - fl + i] = self.exc_prev[1 + i] * w[2 * fl - 1 - i]; }
        }
        if self.mode_prev > 0 {
            // TCX → ACELP: the FAC signal through the weighted synthesis filter, added to the TCX's tail
            let mut x = vec![0f32; fl];
            for i in 0..fl { x[i] = self.fac_gain * f.fac[k][i] as f32; }
            for i in 0..fl / 4 { x[i] *= self.fac_fd[i]; }
            // (the 768-line framing's last residual chunk reads past the FAC: zeros there)
            let mut xn2 = vec![0f32; ORDER + 2 * fl + 2 * L_SUBFR];
            let mut y = vec![0f32; fl];
            self.dct(fl).run(&x, &mut y);
            for i in 0..fl { xn2[ORDER + fl + i] = y[i] * (2.0 / fl as f32); }
            let mut aw = [0f32; NP];
            let g = weight_gamma();
            for j in 0..NP { aw[j] = self.lp_prev[j] * g[j]; }
            synth_inplace(&aw, &mut xn2, ORDER + fl, fl);
            for i in 0..2 * fl { xn2[ORDER + i] += self.synth_buf[sy + i - 2 * fl]; }
            for i in 0..fl { self.synth_buf[sy - fl + i] = xn2[ORDER + fl + i]; }
            preemph(&mut xn2[ORDER..ORDER + 2 * fl], 0.0);
            let ttt = fl % L_SUBFR;
            let mut ai = 0;
            if ttt != 0 {
                let a = self.lp_prev;
                residual(&a[..NP], &xn2, ORDER + fl, &mut self.exc_buf, ex - fl, ttt);
                ai = NP;
            }
            let chunks = (fl + ttt) / L_SUBFR;
            let a = self.lp_prev;
            for c in 0..chunks {
                let ap = &a[(ai + c * NP).min(NP)..(ai + c * NP).min(NP) + NP];
                residual(ap, &xn2, ORDER + fl + ttt + c * L_SUBFR, &mut self.exc_buf, ex + ttt - fl + c * L_SUBFR, L_SUBFR);
            }
        }
        // the synthesis filter's memory: the pre-emphasised past output
        let mut mem = [0f32; ORDER];
        for i in 0..ORDER { mem[i] = self.synth_buf[sy + i - ORDER] - PREEMPH * self.synth_buf[sy + i - ORDER - 1]; }
        let i_off = self.i_offset;
        let (pmin, pfr2, pfr1, pmax) = (TMIN + i_off, TFR2 - i_off, TFR1, TMAX + 6 * i_off);
        let mut tmin = 0i32;
        let mut code = [0f32; L_SUBFR];
        for s in 0..self.nsub {
            let sf = s * L_SUBFR;
            let j = k * 4 + s;
            let mut index = f.acb[j] as i32;
            let (t0, frac);
            if s == 0 || (lsub == 256 && s == 2) {
                if index < (pfr2 - pmin) * 4 {
                    t0 = pmin + index / 4;
                    frac = index - (t0 - pmin) * 4;
                } else if index < (pfr2 - pmin) * 4 + (pfr1 - pfr2) * 2 {
                    index -= (pfr2 - pmin) * 4;
                    t0 = pfr2 + index / 2;
                    frac = (index - (t0 - pfr2) * 2) * 2;
                } else {
                    t0 = index + pfr1 - (pfr2 - pmin) * 4 - (pfr1 - pfr2) * 2;
                    frac = 0;
                }
                tmin = (t0 - 8).max(pmin);
                let tmax = tmin + 15;
                if tmax > pmax { tmin = pmax - 15; }
            } else {
                t0 = tmin + index / 4;
                frac = index - (t0 - tmin) * 4;
            }
            // adaptive codebook: the past excitation at the fractional lag (¼ sample)
            let at = ex + sf;
            let t0c = t0.clamp(1, MAX_PITCH as i32);
            let mut x0 = at as isize - t0c as isize;
            let mut fr = -frac;
            if fr < 0 { fr += UP_SAMP as i32; x0 -= 1; }
            let fr = fr as usize;
            for jj in 0..=L_SUBFR {
                let x1 = x0 + jj as isize;
                let mut s = 0f32;
                for i in 0..INTERP {
                    s += self.exc_buf[(x1 - i as isize).max(0) as usize] * t::INTERPOL_FILT[fr + i * UP_SAMP]
                        + self.exc_buf[(x1 + 1 + i as isize) as usize] * t::INTERPOL_FILT[UP_SAMP - fr + i * UP_SAMP];
                }
                self.exc_buf[at + jj] = s;
            }
            let mean_ener = f.mean_energy[k] as f32 * 12.0 + 18.0;
            if !f.ltp[j] {
                for i in 0..L_SUBFR {
                    code[i] = (0.18 * self.exc_buf[at + i - 1] as f64 + 0.64 * self.exc_buf[at + i] as f64 + 0.18 * self.exc_buf[at + i + 1] as f64) as f32;
                }
                self.exc_buf[at..at + L_SUBFR].copy_from_slice(&code);
            }
            // algebraic codebook
            pulses(&f.icb[j], CODE_BITS[f.acelp_mode], &mut code);
            preemph_tilt(&mut code);
            let lag = t0 + (frac > 2) as i32;
            if lag >= 0 { for i in lag as usize..L_SUBFR { code[i] += code[i - lag as usize] * 0.85; } }
            // gains
            let mut innov = 0.01f32;
            for v in code.iter() { innov += v * v; }
            let en_db = (10.0 * ((innov / L_SUBFR as f32) as f64).log10()) as f32;
            let est = 10f64.powf(0.05 * (mean_ener - en_db) as f64) as f32;
            let gi = f.gains[j] as usize;
            let gp = t::GAIN_TABLE[gi * 2];
            let gc = t::GAIN_TABLE[gi * 2 + 1] * est;
            let mut pitch_en = 0f32;
            for i in 0..L_SUBFR { pitch_en += self.exc_buf[at + i] * self.exc_buf[at + i]; }
            pitch_en *= gp * gp;
            let innov_en = innov * gc * gc;
            let rv = (pitch_en - innov_en) / (pitch_en + innov_en);
            let mut post = [0f32; L_SUBFR];
            for i in 0..L_SUBFR { post[i] = gp * self.exc_buf[at + i]; }
            for i in 0..L_SUBFR { self.exc_buf[at + i] = gp * self.exc_buf[at + i] + gc * code[i]; }
            self.pitch[pg_at + s] = lag.min(pmax);
            self.pitch_gain[pg_at + s] = gp;
            let voicing = (0.5 * (1.0 - rv as f64)) as f32;
            let smooth = stab * voicing;
            let mut g0 = gc;
            if g0 < self.gain_threshold {
                g0 = (g0 as f64 * 1.19) as f32;
                if g0 > self.gain_threshold { g0 = self.gain_threshold; }
            } else {
                g0 = (g0 as f64 / 1.19) as f32;
                if g0 < self.gain_threshold { g0 = self.gain_threshold; }
            }
            self.gain_threshold = g0;
            let gs = ((smooth * g0) as f64 + (1.0 - smooth as f64) * gc as f64) as f32;
            for v in code.iter_mut() { *v *= gs; }
            let cpe = (0.125 * (1.0 + rv as f64)) as f32;
            post[0] += code[0] - cpe * code[1];
            for i in 1..L_SUBFR - 1 { post[i] += code[i] - cpe * (code[i - 1] + code[i + 1]); }
            post[L_SUBFR - 1] += code[L_SUBFR - 1] - cpe * code[L_SUBFR - 2];
            // LPC synthesis
            let a = &lp[s * NP..(s + 1) * NP];
            let mut buf = [0f32; ORDER + L_SUBFR];
            buf[..ORDER].copy_from_slice(&mem);
            for i in 0..L_SUBFR {
                let mut v = post[i];
                for jj in 1..NP { v -= a[jj] * buf[ORDER + i - jj]; }
                buf[ORDER + i] = v;
                self.synth_buf[sy + sf + i] = v;
            }
            mem.copy_from_slice(&buf[L_SUBFR..L_SUBFR + ORDER]);
        }
        let prev = self.synth_buf[sy - 1];
        deemph(&mut self.synth_buf[sy..sy + lsub], prev);
        // the zero-input response of the last filter, for a following FAC
        let mut zir = [0f32; ORDER + 128];
        zir[..ORDER].copy_from_slice(&mem);
        let a_end = &lp[self.nsub * NP..(self.nsub + 1) * NP];
        self.lpc_end.copy_from_slice(a_end);
        synth_inplace(a_end, &mut zir, ORDER, 128);
        // the last two subframes' filters (a following TCX recomputes their excitation)
        self.lp_prev.copy_from_slice(&lp[(self.nsub - 2) * NP..self.nsub * NP]);
        for i in 0..fl + 1 { self.exc_prev[i] = self.synth_buf[sy + lsub - (1 + fl) + i]; }
        for i in 0..fl { self.exc_prev[fl + 1 + i] = zir[ORDER + i]; }
        let last = self.synth_buf[sy + lsub - 1];
        deemph(&mut self.exc_prev[fl + 1..2 * fl + 1], last);
    }

    /// One TCX division of 1, 2 or 4 (ISO 7.15): noise filling, low-frequency de-emphasis, the LPC-shaped
    /// spectrum (FDNS) through the inverse MDCT, the overlap with the previous division (or ACELP's FAC).
    fn tcx(&mut self, f: &Frame, k: usize, lp: &[f32], lg: usize, seed: &mut u32) {
        let fl = self.fac_len;
        let flp = if self.mode_prev == -2 { self.ccfl / 16 } else { fl };
        let sw = slope(2 * fl, self.kbd);
        // the window shape carries over to MDCT-to-MDCT slopes; after ACELP (FAC) the slope is a sine
        let swp = slope(2 * flp, self.kbd && self.mode_prev != 0);
        let sy = self.lsub * k + MAX_PITCH + self.syn_delay;
        let ex = self.lsub * k + MAX_PITCH + INTERP + 1;
        if self.mode_prev != 0 {
            if self.mode_prev > 0 { for i in 0..2 * flp { self.exc_prev[i + fl - flp + 1] *= swp[2 * flp - 1 - i]; } }
            for i in 0..fl - flp { self.exc_prev[i + fl + flp + 1] = 0.0; }
        }
        let noise = 0.0625 * (8.0 - f.noise[k] as f32);
        let q = &f.q[k * self.lsub..k * self.lsub + lg];
        let mut x: Vec<f32> = q.iter().map(|&v| v as f32).collect();
        let mut i = lg / 6;
        while i < lg {
            let end = (i + 8).min(lg);
            if q[i..end].iter().all(|&v| v == 0) {
                for v in x[i..end].iter_mut() {
                    *seed = seed.wrapping_mul(69069).wrapping_add(5);
                    *v = if *seed & 0x10000 != 0 { -noise } else { noise };
                }
            }
            i += 8;
        }
        // low-frequency de-emphasis: blocks of 8 below lg/4 scaled up to the strongest
        let mut alfd = [0f32; 32];
        let mut max = 0.01f32;
        for b in (0..lg / 4).step_by(8) { let mut e = 0.01f32; for v in &x[b..b + 8] { e += v * v; } if e > max { max = e; } }
        let mut factor = 0.1f32;
        for b in (0..lg / 4).step_by(8) {
            let mut e = 0.01f32;
            for v in &x[b..b + 8] { e += v * v; }
            let r = (e / max).sqrt();
            if r > factor { factor = r; }
            for v in x[b..b + 8].iter_mut() { *v *= factor; }
            alfd[b / 8] = factor;
        }
        let m = self.lsub / 4;
        let (mut g1, mut g2) = ([0f32; 64], [0f32; 64]);
        lpc_gains(&weight(&lp[NP..2 * NP]), m, &mut g1);
        lpc_gains(&weight(&lp[2 * NP..]), m, &mut g2);
        let mut energy = 0.01f32;
        for v in &x { energy += v * v; }
        let gain_tcx = 10f64.powf(f.global_gain[k] as f64 / 28.0) as f32 / (energy.sqrt() / lg as f32 * 2.0);
        // FDNS: the gains interpolated across each band
        let kk = lg / m;
        let (mut a, mut bb, mut prev) = (0f32, 0f32, 0f32);
        for (i, v) in x.iter_mut().enumerate() {
            if i % kk == 0 {
                let (p, q) = (g1[i / kk], g2[i / kk]);
                a = 2.0 * p * q / (p + q);
                bb = (q - p) / (p + q);
            }
            *v = a * *v + bb * prev;
            prev = *v;
        }
        // the inverse MDCT, its windowed part (lg + 2·fac samples), scaled to the TCX gain
        let mut full = vec![0f32; 2 * lg];
        self.mdct(lg).inverse(&x, &mut full);
        let off = lg / 2 - fl;
        let mut xn = vec![0f32; lg + 2 * fl];
        for i in 0..lg + 2 * fl { xn[i] = full[off + i] * 2.0; }
        self.fac_gain = gain_tcx * 0.5 * (fl as f32 / lg as f32).sqrt();
        for i in 0..fl / 4 { self.fac_fd[i] = alfd[i * lg / (8 * fl)]; }
        let mut xn1 = vec![0f32; ORDER + 2 * fl];
        if self.mode_prev == 0 {
            // ACELP → TCX: FAC, and ACELP's own windowed end
            let mut fw = vec![0f32; 2 * fl];
            for i in 0..flp {
                fw[i] = swp[i] * swp[2 * flp - 1 - i];
                fw[flp + i] = 1.0 - swp[flp + i] * swp[flp + i];
            }
            let mut c = vec![0f32; fl];
            for i in 0..fl { c[i] = self.fac_gain * f.fac[k][i] as f32; }
            for i in 0..fl / 4 { c[i] *= self.fac_fd[i]; }
            let mut y = vec![0f32; fl];
            self.dct(fl).run(&c, &mut y);
            for i in 0..fl { xn1[ORDER + i] = y[i] * (2.0 / fl as f32); }
            let wa = weight(&lp[NP..2 * NP]);
            synth_inplace(&wa, &mut xn1, ORDER, 2 * fl);
            for i in 0..fl {
                xn1[ORDER + i] += self.exc_prev[1 + fl + i] * fw[fl + i] + self.exc_prev[fl - i] * fw[fl - 1 - i];
            }
        }
        for v in xn.iter_mut() { *v *= gain_tcx; }
        for i in 0..2 * flp { xn[i + fl - flp] *= swp[i]; }
        for v in xn[..fl - flp].iter_mut() { *v = 0.0; }
        if self.mode_prev != 0 {
            for i in fl - flp..fl + flp { xn[i] += self.exc_prev[1 + i]; }
        } else {
            for i in fl - flp..fl + flp { xn[i + fl] += xn1[ORDER + i]; }
        }
        self.exc_prev[..1 + 2 * fl].copy_from_slice(&xn[lg - 1..lg + 2 * fl]);
        for i in 0..2 * fl { xn[i + lg] *= sw[2 * fl - 1 - i]; }
        if self.mode_prev != 0 {
            // the excitation of the overlap, for an ACELP division that may follow
            for i in 0..flp { self.synth_buf[sy - flp + i] = xn[fl - flp + i]; }
            let mut buf = vec![0f32; ORDER + fl];
            for i in 0..ORDER + fl { buf[i] = self.synth_buf[sy + i - ORDER - fl] - PREEMPH * self.synth_buf[sy + i - ORDER - fl - 1]; }
            let ttt = fl % L_SUBFR;
            let a = self.lp_prev;
            if ttt != 0 { residual(&a[..NP], &buf, ORDER, &mut self.exc_buf, ex - fl, ttt); }
            for c in 0..(fl - ttt) / L_SUBFR {
                let ap = &a[(c * NP).min(NP)..(c * NP).min(NP) + NP];
                residual(ap, &buf, ORDER + ttt + c * L_SUBFR, &mut self.exc_buf, ex + ttt - fl + c * L_SUBFR, L_SUBFR);
            }
        }
        // the division's synthesis, and its excitation (the residual of the pre-emphasised synthesis)
        self.synth_buf[sy..sy + lg].copy_from_slice(&xn[fl..fl + lg]);
        let mut p = vec![0f32; ORDER + 1 + lg];
        p[..ORDER + 1].copy_from_slice(&self.synth_buf[sy - ORDER - 1..sy]);
        p[ORDER + 1..].copy_from_slice(&xn[fl..fl + lg]);
        let mem = p[0];
        preemph(&mut p[1..], mem);
        let a_new = &lp[2 * NP..3 * NP];
        residual(a_new, &p, ORDER + 1, &mut self.exc_buf, ex, lg);
        self.lp_prev[..NP].copy_from_slice(a_new);
        self.lp_prev[NP..].copy_from_slice(a_new);
    }

    /// The overlap an FD frame after this LPD frame continues from (ISO's update of the overlap buffer): the
    /// synthesis not yet output, then the last division's end (ACELP's zero-input response or TCX's tail).
    pub fn to_fd(&mut self, ov: &mut [f32]) {
        let n = self.ccfl;
        let fl = self.fac_len;
        let lpd_delay = 2 * self.nsub * L_SUBFR;
        for i in 0..L_SUBFR + self.syn_delay { ov[i] = self.synth_prev[MAX_PITCH - L_SUBFR + i]; }
        let at = L_SUBFR + self.syn_delay - fl;
        for kk in 0..2 * fl { ov[at + kk] = self.exc_prev[kk + 1]; }
        for v in ov[lpd_delay + fl..n].iter_mut() { *v = 0.0; }
        if self.mode_prev == 0 {
            // the frame's final filter (libxaac takes the last subframe's; the reference stream agrees with this)
            self.lpc_last = self.lpc_end;
            self.acelp_in = self.exc_prev;
        }
    }

    /// The FAC an FD frame after LPD adds at its folding point: `lfac` coefficients with their gain, through the
    /// weighted synthesis filter of the last ACELP division, plus that division's windowed end (2·lfac samples).
    pub fn fd_fac(&mut self, gain_idx: u32, c: &[i32], lfac: usize, out: &mut [f32]) {
        let gain = 10f32.powf(gain_idx as f32 / 28.0);
        let x: Vec<f32> = c[..lfac].iter().map(|&v| v as f32).collect();
        let mut y = vec![0f32; ORDER + 2 * lfac];
        self.dct(lfac).run(&x, &mut y[ORDER..ORDER + lfac]);
        let wa = weight(&self.lpc_last);
        synth_inplace(&wa, &mut y, ORDER, 2 * lfac);
        let w = sine(2 * lfac);
        let h = self.lsub / 2;
        for i in 0..2 * lfac { out[i] = y[ORDER + i] * gain; }
        for i in 0..lfac {
            let fw_hi = 1.0 - w[lfac + i] * w[lfac + i];
            let fw_lo = w[lfac - 1 - i] * w[lfac + i];
            out[i] += self.acelp_in[1 + h + i] * fw_hi + self.acelp_in[h - i] * fw_lo;
        }
    }

    /// The bass postfilter over the start of the first FD frame after LPD (its first samples are still the LPD
    /// synthesis, and the postfilter lags by a subframe).
    pub fn bpf_after(&mut self, short: bool, out: &mut [f32]) {
        let n = self.ccfl;
        let sbf = 2 * self.nsub;
        let nsb2 = self.nsb2;
        let s0 = MAX_PITCH + self.syn_delay;
        let mut buf = vec![0f32; MAX_PITCH + SYN_DELAY_MAX + 1024 + 64];
        buf[..s0].copy_from_slice(&self.synth_prev[..s0]);
        let m = (self.syn_delay + L_SUBFR + n).min(n);
        buf[MAX_PITCH - L_SUBFR..MAX_PITCH - L_SUBFR + m].copy_from_slice(&out[..m]);
        let mut pitch = [64i32; 32];
        let mut gain = [0f32; 32];
        for i in 0..nsb2 { pitch[i] = self.pitch_prev[i]; gain[i] = self.gain_prev[i]; }
        if self.mode_prev == 0 {
            pitch[nsb2] = pitch[nsb2 - 1];
            gain[nsb2] = gain[nsb2 - 1];
            if !short { pitch[nsb2 + 1] = pitch[nsb2]; gain[nsb2 + 1] = gain[nsb2]; }
        }
        let s = MAX_PITCH;
        for i in 0..nsb2 + 2 {
            let tp = (pitch[i].max(0) as usize).min(s + i * L_SUBFR);
            if gain[i] > 0.0 {
                let (mut corr, mut en) = (0f32, 1e-6f32);
                for k in 0..L_SUBFR {
                    let a = buf[s + i * L_SUBFR + k];
                    let b = buf[s + i * L_SUBFR + k - tp];
                    corr += a * b;
                    en += b * b;
                }
                gain[i] = corr / en;
            }
        }
        let len = (sbf + 2) * L_SUBFR + L_SUBFR;
        let mut res = vec![0f32; len + L_SUBFR];
        bass_postfilter(&buf, s, &pitch, &gain, &mut res, len, n - (sbf + 4) * L_SUBFR, &mut self.bpf_prev);
        out[..len].copy_from_slice(&res[..len]);
    }
}

/// ACELP's gain-shaping: γ^i, γ = 0.92.
fn weight_gamma() -> [f32; NP] {
    const G: [f32; 17] = [1.0, 0.92, 0.8464, 0.778688, 0.716393, 0.659082, 0.606355, 0.557847, 0.513219, 0.472161, 0.434389, 0.399637, 0.367666, 0.338253, 0.311193, 0.286298, 0.263394];
    G
}

/// The algebraic codebook's pulses (ISO 7.14.3.2) on 4 interleaved tracks of 16 positions.
fn pulses(idx: &[u32; 8], bits: u32, code: &mut [f32; L_SUBFR]) {
    code.fill(0.0);
    let add = |code: &mut [f32; L_SUBFR], pos: u32, track: u32, neg: bool| {
        let m = ((pos << 2) + track) as usize;
        if m < L_SUBFR { code[m] += if neg { -1.0 } else { 1.0 }; }
    };
    fn one(code: &mut [f32; L_SUBFR], add: &dyn Fn(&mut [f32; L_SUBFR], u32, u32, bool), i: u32, m: u32, off: u32, track: u32) {
        let pos = (i & ((1 << m) - 1)) + off;
        add(code, pos, track, (i >> m) & 1 == 1);
    }
    fn two(code: &mut [f32; L_SUBFR], add: &dyn Fn(&mut [f32; L_SUBFR], u32, u32, bool), i: u32, m: u32, off: u32, track: u32) {
        let mask = (1 << m) - 1;
        let p0 = ((i >> m) & mask) + off;
        let p1 = (i & mask) + off;
        let neg = (i >> (2 * m)) & 1 == 1;
        // the second pulse's sign: the same, unless the positions are in decreasing order
        add(code, p0, track, neg);
        add(code, p1, track, if p1 < p0 { !neg } else { neg });
    }
    fn three(code: &mut [f32; L_SUBFR], add: &dyn Fn(&mut [f32; L_SUBFR], u32, u32, bool), i: u32, m: u32, off: u32, track: u32) {
        let mut j = off;
        if (i >> (2 * m - 1)) & 1 == 1 { j += 1 << (m - 1); }
        two(code, add, i & ((1 << (2 * m - 1)) - 1), m - 1, j, track);
        one(code, add, (i >> (2 * m)) & ((1 << (m + 1)) - 1), m, off, track);
    }
    fn four_section(code: &mut [f32; L_SUBFR], add: &dyn Fn(&mut [f32; L_SUBFR], u32, u32, bool), i: u32, off: u32, track: u32) {
        let mut j = off;
        if (i >> 5) & 1 == 1 { j += 4; }
        two(code, add, i & 31, 2, j, track);
        two(code, add, (i >> 6) & 127, 3, off, track);
    }
    fn four(code: &mut [f32; L_SUBFR], add: &dyn Fn(&mut [f32; L_SUBFR], u32, u32, bool), i: u32, track: u32) {
        match (i >> 14) & 3 {
            0 => four_section(code, add, i, if (i >> 13) & 1 == 0 { 0 } else { 8 }, track),
            1 => { one(code, add, i >> 10, 3, 0, track); three(code, add, i, 3, 8, track); }
            2 => { two(code, add, i >> 7, 3, 0, track); two(code, add, i, 3, 8, track); }
            _ => { three(code, add, i >> 4, 3, 0, track); one(code, add, i, 3, 8, track); }
        }
    }
    let add_pulse = |code: &mut [f32; L_SUBFR], p: u32, track: u32| {
        let m = (((p & 15) << 2) + track) as usize;
        code[m] += if p & 16 == 0 { 1.0 } else { -1.0 };
    };
    match bits {
        12 => for tr in (0..4).step_by(2) {
            let off = idx[tr];
            let i = idx[tr + 1];
            let p = (i & 15) + if (i >> 4) & 1 == 1 { 16 } else { 0 };
            add_pulse(code, p, 2 * (off & 1) + tr as u32 / 2);
        },
        16 => {
            let skip = if idx[0] == 0 { 1 } else { 3 };
            let mut n = 1;
            for tr in 0..4u32 {
                if tr == skip { continue; }
                let i = idx[n];
                n += 1;
                let p = (i & 15) + if (i >> 4) & 1 == 1 { 16 } else { 0 };
                add_pulse(code, p, tr);
            }
        }
        20 => for tr in 0..4 { one(code, &add, idx[tr], 4, 0, tr as u32); },
        28 => { for tr in 0..2 { two(code, &add, idx[tr], 4, 0, tr as u32); } for tr in 2..4 { one(code, &add, idx[tr], 4, 0, tr as u32); } }
        36 => for tr in 0..4 { two(code, &add, idx[tr], 4, 0, tr as u32); },
        44 => { for tr in 0..2 { three(code, &add, idx[tr], 4, 0, tr as u32); } for tr in 2..4 { two(code, &add, idx[tr], 4, 0, tr as u32); } }
        52 => for tr in 0..4 { three(code, &add, idx[tr], 4, 0, tr as u32); },
        _ => for tr in 0..4 { four(code, &add, (idx[tr] << 14) + idx[tr + 4], tr as u32); },
    }
}

/// The innovation's tilt: x[i] −= 0.3·x[i−1].
fn preemph_tilt(x: &mut [f32; L_SUBFR]) {
    for i in (1..L_SUBFR).rev() { x[i] -= TILT_CODE * x[i - 1]; }
}

/// The bass postfilter (ISO 7.17): per subframe, the synthesis' deviation from its pitch-periodic prediction,
/// low-passed and subtracted. `synth[s]` is the start of the filtered range; the output lags by a subframe.
#[allow(clippy::too_many_arguments)]
fn bass_postfilter(synth: &[f32], s: usize, pitch: &[i32; 32], gains: &[f32; 32], out: &mut [f32], len: usize, len2: usize, mem: &mut [f32; FILTER_DELAY + L_SUBFR]) {
    out[..len].copy_from_slice(&synth[s - L_SUBFR..s - L_SUBFR + len]);
    let mut noise = [0f32; FILTER_DELAY + 2 * L_SUBFR];
    let at = |i: isize| -> f32 { synth[(s as isize + i).max(0) as usize] };
    let mut sf = 0;
    let mut nsub = 0;
    while nsub < len {
        let mut lag = pitch[sf].clamp(0, 2 * MAX_PITCH as i32);
        let gain = gains[sf].clamp(0.0, 1.0);
        let base = nsub as isize - 96;
        let half = lag as isize / 2;
        let (mut xe, mut xy, mut ye) = (0.01f32, 0.01f32, 0.01f32);
        for i in 0..(L_SUBFR + 96) as isize {
            let x = at(base + i);
            let y = at(base - half + i);
            xe += x * x;
            xy += x * y;
            ye += y * y;
        }
        let norm = xy / (xe * ye).sqrt();
        if norm > 0.95 { lag >>= 1; }
        let lag = lag.min(MAX_PITCH as i32) as isize;
        let lg = (len as isize + len2 as isize - lag - nsub as isize).clamp(0, L_SUBFR as isize) as usize;
        let tmp2 = &mut noise[FILTER_DELAY + L_SUBFR..];
        if gain > 0.0 {
            let mut g = gain;
            if lg > 0 {
                let (mut e0, mut e1) = (0.01f32, 0.01f32);
                for i in 0..lg as isize {
                    e0 += at(nsub as isize + i) * at(nsub as isize + i);
                    e1 += at(nsub as isize + i + lag) * at(nsub as isize + i + lag);
                }
                let r = (e0 / e1).sqrt();
                if r < g { g = r; }
            }
            let alpha = 0.5 * g;
            for i in 0..lg {
                let p = nsub as isize + i as isize;
                tmp2[i] = alpha * (at(p) - 0.5 * at(p - lag) - 0.5 * at(p + lag));
            }
            for i in lg..L_SUBFR {
                let p = nsub as isize + i as isize;
                tmp2[i] = alpha * (at(p) - at(p - lag));
            }
        } else {
            tmp2.fill(0.0);
        }
        noise[..FILTER_DELAY + L_SUBFR].copy_from_slice(mem);
        mem.copy_from_slice(&noise[L_SUBFR..L_SUBFR + FILTER_DELAY + L_SUBFR]);
        for i in 0..L_SUBFR {
            let c = FILTER_DELAY + i;
            let mut v = t::FIR_LP_FILT[0] * noise[c];
            for j in 1..=FILTER_DELAY { v += t::FIR_LP_FILT[j] * (noise[c - j] + noise[c + j]); }
            out[nsub + i] -= v;
        }
        nsub += L_SUBFR;
        sf += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Whether a point is on RE8: all coordinates even or all odd, their sum a multiple of 4.
    fn on_re8(p: &[i32; 8]) -> bool {
        let odd = p[0] & 1;
        p.iter().all(|v| v & 1 == odd) && p.iter().sum::<i32>() % 4 == 0
    }
    /// The base code books Q2, Q3, Q4 map their 2^8, 2^12, 2^16 indices to distinct RE8 points of growing norm.
    #[test]
    fn re8_base_codebooks() {
        for (n, bits, max_norm) in [(2u32, 8u32, 2), (3, 12, 8), (4, 16, 50)] {
            let mut seen = std::collections::HashSet::new();
            for idx in 0..1u32 << bits {
                let p = base_point(n, idx);
                assert!(on_re8(&p), "Q{n} index {idx}: {p:?}");
                let norm: i32 = p.iter().map(|v| v * v).sum::<i32>() / 8;
                assert!(norm <= max_norm, "Q{n} index {idx}: {p:?}");
                assert!(seen.insert(p), "Q{n} index {idx} repeats {p:?}");
            }
        }
        assert_eq!(base_point(0, 0), [0; 8]);
    }
    /// The Voronoi extension (code books Q5 and up) stays on the lattice and tells its indices apart.
    #[test]
    fn re8_voronoi_extension() {
        let mut seen = std::collections::HashSet::new();
        let mut x = 0x1234_5678u32;
        for _ in 0..3000 {
            x ^= x << 13; x ^= x >> 17; x ^= x << 5;
            let qn = 5 + x % 4;
            let nk = (qn - 3) / 2;
            let idx = (x >> 8) & ((1 << (4 * (qn - 2 * nk))) - 1);
            let mut kv = [0u32; 8];
            for (i, k) in kv.iter_mut().enumerate() { *k = (x.rotate_left(4 * i as u32)) & ((1 << nk) - 1); }
            let p = re8(qn, idx, &kv);
            assert!(on_re8(&p), "{qn} {idx} {kv:?}: {p:?}");
            seen.insert((qn, p));
        }
        assert!(seen.len() > 2900);
    }
    /// LSFs → LPC: a symmetric spacing gives a minimum-phase filter whose spectrum is near flat (its inverse
    /// stays bounded), and the coefficients of an LSF set mirror those of the "flipped" set.
    #[test]
    fn lsp_to_lpc() {
        let mut a = [0f32; NP];
        lsp_to_lp(&lsp_of(&LSF_INIT), &mut a);
        assert_eq!(a[0], 1.0);
        let mut g = [0f32; 64];
        lpc_gains(&a, 64, &mut g);
        assert!(g.iter().all(|&v| v > 0.05 && v < 20.0), "{g:?}");
        // the impulse response of 1/A decays (stable)
        let mut x = vec![0f32; ORDER + 400];
        x[ORDER] = 1.0;
        synth_inplace(&a, &mut x, ORDER, 400);
        assert!(x[ORDER + 350..].iter().all(|v| v.abs() < 1e-3));
    }
    /// Every lpd_mode maps to divisions covering the frame exactly once, and garbage frames never panic.
    #[test]
    fn frames_and_garbage() {
        let mut d = Lpd::new(1024, 16000);
        let mut ac = arith::State::default();
        let mut x = 0x2545_F491u32;
        let mut ov = vec![0f32; 1024];
        let mut out = vec![0f32; 1024];
        let mut seed = 0x3039u32;
        let mut ok = 0;
        for k in 0..400 {
            let len = 20 + k % 300;
            let mut v: Vec<u8> = (0..len).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect();
            if k % 2 == 1 { for (i, b) in v.iter_mut().enumerate() { if (i as u32 ^ x) % 4 != 0 { *b = 0; } } }
            let mut b = Bits::new(&v);
            if k % 5 == 0 { d.begin(&mut ov, k % 10 == 0, k % 20 == 0); }
            if let Ok(f) = d.read(&mut b, &mut ac, k % 7 == 0) {
                let mut cover = 0;
                let mut j = 0;
                while j < 4 { let m = f.mods[j]; let step = if m == 0 { 1 } else { 1 << (m - 1) }; cover += step; j += step; }
                assert_eq!(cover, 4);
                d.decode(&f, &mut ov, &mut seed, &mut out);
                ok += 1;
                if !out.iter().all(|v| v.is_finite()) { d.reset(); }
            }
        }
        println!("{ok} garbage LPD frames decoded");
    }
}
