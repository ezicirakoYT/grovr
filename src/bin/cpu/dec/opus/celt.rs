#![allow(dead_code)] // decoder state kept for debugging and future packet-loss concealment
//! The CELT half of the Opus decoder (RFC 6716 §4.3 + RFC 8251): a port of libopus v1.3.1's CELT decoder, float
//! build, standard 48 kHz / 960-sample mode as Opus uses it (celt_decoder.c, bands.c, quant_bands.c, laplace.c,
//! rate.c, cwrs.c, vq.c, mdct.c, kiss_fft.c, pitch.c, celt_lpc.c). Integer parts (entropy decoding, allocation,
//! PVQ) are exact; float parts keep libopus' formulas and evaluation order.

#![allow(clippy::too_many_arguments, clippy::needless_range_loop)]

use super::rc::RangeDecoder;

#[path = "celt_tables.rs"]
mod celt_tables;
#[path = "celt_mdct.rs"]
mod celt_mdct;

use celt_mdct::{Cpx, Mdct};
use celt_tables::*;
use std::sync::OnceLock;

const BITRES: i32 = 3;
const MAX_FINE_BITS: i32 = 8;
const FINE_OFFSET: i32 = 21;
const QTHETA_OFFSET: i32 = 4;
const QTHETA_OFFSET_TWOPHASE: i32 = 16;
const LOG_MAX_PSEUDO: i32 = 6;
const ALLOC_STEPS: i32 = 6;
const SPREAD_NONE: i32 = 0;
const SPREAD_NORMAL: i32 = 2;
const SPREAD_AGGRESSIVE: i32 = 3;
const OVERLAP: usize = 120;
const DBS: usize = 2048; // DECODE_BUFFER_SIZE
const CHAN_MEM: usize = DBS + OVERLAP;
const LPC_ORDER: usize = 24;
const MAX_PERIOD: usize = 1024;
const PLC_PITCH_LAG_MAX: usize = 720;
const PLC_PITCH_LAG_MIN: usize = 100;
const COMBFILTER_MINPERIOD: i32 = 15;
const PREEMPH: f32 = 0.850_006_1;
const MAX_BAND: usize = 176; // widest band: 22 bins << 3
const PVQ_MAX: usize = 180;
const ROT_K: usize = MAX_BAND / 2 + 1; // exp_rotation only runs for 2K < len

#[inline(always)]
fn max16(a: f32, b: f32) -> f32 { if a > b { a } else { b } }
#[inline(always)]
fn min16(a: f32, b: f32) -> f32 { if a < b { a } else { b } }
#[inline(always)]
fn lcg_rand(seed: u32) -> u32 { seed.wrapping_mul(1664525).wrapping_add(1013904223) }
#[inline(always)]
fn celt_exp2(x: f32) -> f32 { (0.6931471805599453094f64 * x as f64).exp() as f32 }
#[inline(always)]
fn ilog(x: u32) -> i32 { 32 - x.leading_zeros() as i32 }

// ---------------------------------------------------------------------------------------------------------------
// Mode (static data computed once)

struct Mode {
    window: [f32; OVERLAP],
    mdct: Mdct,
    /// U(n,k) for min(n,k) ≤ ... as a square table [a][b], saturated to u32::MAX.
    pvq_u: Vec<u32>,
    /// exp_rotation (cos, sin) pairs, packed f32 bits; 0 = not computed yet.
    rot_cache: Vec<std::sync::atomic::AtomicU64>,
}

impl Mode {
    fn new() -> Self {
        let mut window = [0f32; OVERLAP];
        for i in 0..OVERLAP {
            let s = (0.5 * std::f64::consts::PI * (i as f64 + 0.5) / OVERLAP as f64).sin();
            window[i] = (0.5 * std::f64::consts::PI * s * s).sin() as f32;
        }
        let w = PVQ_MAX + 1;
        let mut u = vec![0u64; w * w];
        u[0] = 1;
        for a in 1..w {
            for b in 1..w {
                u[a * w + b] = u[(a - 1) * w + b].saturating_add(u[a * w + b - 1]).saturating_add(u[(a - 1) * w + b - 1]);
            }
        }
        let pvq_u = u.iter().map(|&v| v.min(u32::MAX as u64) as u32).collect();
        let rot_cache = (0..3 * (MAX_BAND + 1) * ROT_K).map(|_| std::sync::atomic::AtomicU64::new(0)).collect();
        Mode { window, mdct: Mdct::new(), pvq_u, rot_cache }
    }
    #[inline]
    fn u(&self, n: usize, k: usize) -> u32 {
        if n > PVQ_MAX || k > PVQ_MAX { return u32::MAX; }
        self.pvq_u[n * (PVQ_MAX + 1) + k]
    }
    #[inline]
    fn v(&self, n: usize, k: usize) -> u32 { self.u(n, k).saturating_add(self.u(n, k + 1)) }
}

static MODE: OnceLock<Mode> = OnceLock::new();
fn mode() -> &'static Mode { MODE.get_or_init(Mode::new) }

// ---------------------------------------------------------------------------------------------------------------
// Entropy decoder view (adds libopus' "pretend we've read everything" adjustment for silence frames)

struct Ec<'a, 'b> {
    rc: &'b mut RangeDecoder<'a>,
    bias: i32,
}

impl<'a, 'b> Ec<'a, 'b> {
    #[inline]
    fn tell(&self) -> i32 { self.rc.tell() + self.bias }
    #[inline]
    fn tell_frac(&self) -> i32 { (self.rc.tell_frac() as i32).wrapping_add(self.bias << BITRES) }
    #[inline]
    fn storage_bits(&self) -> i32 { (self.rc.storage as i32).wrapping_mul(8) }
    #[inline]
    fn bit_logp(&mut self, logp: u32) -> bool { self.rc.bit_logp(logp) }
    #[inline]
    fn icdf(&mut self, t: &[u8], ftb: u32) -> usize { self.rc.icdf(t, ftb) }
    #[inline]
    fn uint(&mut self, ft: u32) -> u32 { self.rc.uint(ft) }
    #[inline]
    fn bits(&mut self, n: u32) -> u32 { self.rc.bits(n) }
}

// ---------------------------------------------------------------------------------------------------------------
// laplace.c

fn laplace_decode(ec: &mut Ec, fs0: u32, decay: i32) -> i32 {
    let mut val = 0i32;
    let fm = ec.rc.decode_bin(15);
    let mut fl = 0u32;
    let mut fs = fs0;
    if fm >= fs {
        val += 1;
        fl = fs;
        let ft = 32768u32.wrapping_sub(2 * 16).wrapping_sub(fs);
        fs = ((ft as i64 * (16384 - decay) as i64) >> 15) as u32;
        fs = fs.wrapping_add(1);
        while fs > 1 && fm as u64 >= fl as u64 + 2 * fs as u64 {
            fs *= 2;
            fl += fs;
            fs = (((fs - 2) as i64 * decay as i64) >> 15) as u32;
            fs += 1;
            val += 1;
        }
        if fs <= 1 {
            let di = (fm - fl) >> 1;
            val += di as i32;
            fl += 2 * di;
        }
        if (fm as u64) < fl as u64 + fs as u64 { val = -val; } else { fl += fs; }
    }
    let fh = (fl as u64 + fs as u64).min(32768) as u32;
    let fl = fl.min(fh.saturating_sub(1));
    ec.rc.update(fl, fh, 32768);
    val
}

// ---------------------------------------------------------------------------------------------------------------
// cwrs.c / vq.c

fn decode_pulses(md: &Mode, iy: &mut [i32], n: usize, k: usize, ec: &mut Ec) -> f32 {
    let idx = ec.uint(md.v(n, k));
    cwrsi(md, n, k, idx, iy)
}

fn cwrsi(md: &Mode, n: usize, k: usize, mut i: u32, y: &mut [i32]) -> f32 {
    const W: usize = PVQ_MAX + 1;
    let mut n = n;
    let mut k = k;
    let mut yy = 0f32;
    let mut pos = 0usize;
    if n > PVQ_MAX || k + 1 > PVQ_MAX || y.len() < n {
        for v in y.iter_mut() { *v = 0; }
        return 0.0;
    }
    while n > 2 {
        // U is symmetric, so row n holds both CELT_PVQ_U_ROW[n][k] and CELT_PVQ_U_ROW[k][n].
        let row = &md.pvq_u[n * W..(n + 1) * W];
        let val;
        if k >= n {
            // Lots of pulses
            let mut p = row[k + 1];
            let s: i32 = if i >= p { -1 } else { 0 };
            i = i.wrapping_sub(p & (s as u32));
            let k0 = k;
            let q = row[n];
            if q > i {
                k = n;
                loop {
                    k -= 1;
                    p = row[k];
                    if p <= i || k == 0 { break; }
                }
            } else {
                p = row[k];
                while p > i && k > 0 {
                    k -= 1;
                    p = row[k];
                }
            }
            i = i.wrapping_sub(p);
            val = ((k0 as i32 - k as i32) + s) ^ s;
        } else {
            // Lots of dimensions
            let mut p = row[k];
            let q = row[k + 1];
            if p <= i && i < q {
                i -= p;
                val = 0;
            } else {
                let s: i32 = if i >= q { -1 } else { 0 };
                i = i.wrapping_sub(q & (s as u32));
                let k0 = k;
                loop {
                    if k == 0 { p = 0; break; }
                    k -= 1;
                    p = row[k];
                    if p <= i { break; }
                }
                i = i.wrapping_sub(p);
                val = ((k0 as i32 - k as i32) + s) ^ s;
            }
        }
        y[pos] = val;
        pos += 1;
        yy += (val * val) as f32;
        n -= 1;
    }
    // n == 2
    let p = 2 * k as u32 + 1;
    let s: i32 = if i >= p { -1 } else { 0 };
    i = i.wrapping_sub(p & (s as u32));
    let k0 = k as i32;
    let kk = (i.wrapping_add(1) >> 1) as i32;
    if kk != 0 { i = i.wrapping_sub((2 * kk - 1) as u32); }
    let val = ((k0 - kk) + s) ^ s;
    y[pos] = val;
    yy += (val as f32) * (val as f32);
    // n == 1
    let s = -(i as i32);
    let val = (kk + s) ^ s;
    y[pos + 1] = val;
    yy += (val as f32) * (val as f32);
    yy
}

fn exp_rotation1(x: &mut [f32], len: usize, stride: usize, c: f32, s: f32) {
    let ms = -s;
    if len <= stride || len > x.len() { return; }
    let x = &mut x[..len];
    for i in 0..len - stride {
        let x1 = x[i];
        let x2 = x[i + stride];
        x[i + stride] = c * x2 + s * x1;
        x[i] = c * x1 + ms * x2;
    }
    if len < 2 * stride + 1 { return; }
    let mut i = len as isize - 2 * stride as isize - 1;
    while i >= 0 {
        let iu = i as usize;
        let x1 = x[iu];
        let x2 = x[iu + stride];
        x[iu + stride] = c * x2 + s * x1;
        x[iu] = c * x1 + ms * x2;
        i -= 1;
    }
}

/// celt_cos_norm(theta), celt_cos_norm(1-theta) of exp_rotation, memoised per (spread, len, K) (exact: the same
/// computation, done once).
fn rotation_gains(len: usize, k: usize, spread: i32, factor: i32) -> (f32, f32) {
    let compute = || {
        let gain = (len as f32) / ((len as i32 + factor * k as i32) as f32);
        let theta = 0.5 * (gain * gain);
        let half_pi = 0.5f32 * 3.141592653f32;
        let c = ((half_pi * theta) as f64).cos() as f32;
        let s = ((half_pi * (1.0 - theta)) as f64).cos() as f32;
        (c, s)
    };
    if len > MAX_BAND || k >= ROT_K {
        return compute();
    }
    let slot = &mode().rot_cache[((spread as usize - 1) * (MAX_BAND + 1) + len) * ROT_K + k];
    let v = slot.load(std::sync::atomic::Ordering::Relaxed);
    if v != 0 {
        return (f32::from_bits((v >> 32) as u32), f32::from_bits(v as u32));
    }
    let (c, s) = compute();
    slot.store(((c.to_bits() as u64) << 32) | s.to_bits() as u64, std::sync::atomic::Ordering::Relaxed);
    (c, s)
}

fn exp_rotation(x: &mut [f32], len: usize, dir: i32, stride: usize, k: usize, spread: i32) {
    const SPREAD_FACTOR: [i32; 3] = [15, 10, 5];
    if 2 * k >= len || spread == SPREAD_NONE || stride == 0 || !(1..=3).contains(&spread) { return; }
    let factor = SPREAD_FACTOR[(spread - 1) as usize];
    let (c, s) = rotation_gains(len, k, spread, factor);
    let mut stride2 = 0usize;
    if len >= 8 * stride {
        stride2 = 1;
        while (stride2 * stride2 + stride2) * stride + (stride >> 2) < len { stride2 += 1; }
    }
    let l = len / stride;
    for i in 0..stride {
        let xs = &mut x[i * l..(i + 1) * l];
        if dir < 0 {
            if stride2 != 0 { exp_rotation1(xs, l, stride2, s, c); }
            exp_rotation1(xs, l, 1, c, s);
        } else {
            exp_rotation1(xs, l, 1, c, -s);
            if stride2 != 0 { exp_rotation1(xs, l, stride2, s, -c); }
        }
    }
}

fn renormalise_vector(x: &mut [f32], gain: f32) {
    let mut e = 0f32;
    for &v in x.iter() { e += v * v; }
    let e = 1e-15f32 + e;
    let g = (1.0f32 / (e as f64).sqrt() as f32) * gain;
    for v in x.iter_mut() { *v *= g; }
}

fn alg_unquant(md: &Mode, x: &mut [f32], n: usize, k: usize, spread: i32, b: usize, ec: &mut Ec, gain: f32) -> u32 {
    let mut iy = [0i32; MAX_BAND + 2];
    if n < 2 || n > MAX_BAND || k == 0 {
        let l = n.min(x.len());
        for v in x[..l].iter_mut() { *v = 0.0; }
        return 0;
    }
    let ryy = decode_pulses(md, &mut iy, n, k, ec);
    let g = (1.0f32 / (ryy as f64).sqrt() as f32) * gain;
    for i in 0..n { x[i] = g * iy[i] as f32; }
    exp_rotation(x, n, -1, b, k, spread);
    // extract_collapse_mask
    if b <= 1 { return 1; }
    let n0 = n / b;
    let mut mask = 0u32;
    for i in 0..b {
        let mut tmp = 0i32;
        for j in 0..n0 { tmp |= iy[i * n0 + j]; }
        if tmp != 0 { mask |= 1 << i; }
    }
    mask
}

// ---------------------------------------------------------------------------------------------------------------
// rate.c

#[inline]
fn get_pulses(i: i32) -> i32 { if i < 8 { i } else { (8 + (i & 7)) << ((i >> 3) - 1) } }

#[inline]
fn cache_for(lm: i32, band: usize) -> Option<&'static [u8]> {
    let row = lm + 1;
    if !(0..=4).contains(&row) || band >= NB_EBANDS { return None; }
    let idx = CACHE_INDEX50[row as usize * NB_EBANDS + band];
    if idx < 0 { None } else { Some(&CACHE_BITS50[idx as usize..]) }
}

fn bits2pulses(band: usize, lm: i32, bits: i32) -> i32 {
    let cache = match cache_for(lm, band) { Some(c) => c, None => return 0 };
    let mut lo = 0i32;
    let mut hi = cache[0] as i32;
    let bits = bits - 1;
    for _ in 0..LOG_MAX_PSEUDO {
        let mid = (lo + hi + 1) >> 1;
        if cache[mid as usize] as i32 >= bits { hi = mid; } else { lo = mid; }
    }
    let lo_bits = if lo == 0 { -1 } else { cache[lo as usize] as i32 };
    if bits - lo_bits <= cache[hi as usize] as i32 - bits { lo } else { hi }
}

fn pulses2bits(band: usize, lm: i32, pulses: i32) -> i32 {
    match cache_for(lm, band) {
        Some(c) if pulses > 0 => c[pulses as usize] as i32 + 1,
        _ => 0,
    }
}

struct Alloc {
    pulses: [i32; NB_EBANDS],
    fine_quant: [i32; NB_EBANDS],
    fine_priority: [i32; NB_EBANDS],
    intensity: i32,
    dual_stereo: bool,
    balance: i32,
    coded_bands: i32,
}

fn compute_allocation(start: usize, end: usize, offsets: &[i32; NB_EBANDS], cap: &[i32; NB_EBANDS], alloc_trim: i32,
                      total: i32, c: i32, lm: i32, ec: &mut Ec) -> Alloc {
    let len = NB_EBANDS;
    let mut total = total.max(0);
    let mut skip_start = start;
    let skip_rsv = if total >= 1 << BITRES { 1 << BITRES } else { 0 };
    total -= skip_rsv;
    let mut intensity_rsv = 0;
    let mut dual_stereo_rsv = 0;
    if c == 2 {
        intensity_rsv = LOG2_FRAC_TABLE[end - start] as i32;
        if intensity_rsv > total {
            intensity_rsv = 0;
        } else {
            total -= intensity_rsv;
            dual_stereo_rsv = if total >= 1 << BITRES { 1 << BITRES } else { 0 };
            total -= dual_stereo_rsv;
        }
    }
    let mut bits1 = [0i32; NB_EBANDS];
    let mut bits2 = [0i32; NB_EBANDS];
    let mut thresh = [0i32; NB_EBANDS];
    let mut trim_offset = [0i32; NB_EBANDS];
    for j in start..end {
        let w = EBANDS[j + 1] - EBANDS[j];
        thresh[j] = (c << BITRES).max(((3 * w) << lm << BITRES) >> 4);
        trim_offset[j] = (c * w * (alloc_trim - 5 - lm) * (end as i32 - j as i32 - 1) * (1 << (lm + BITRES))) >> 6;
        if w << lm == 1 { trim_offset[j] -= c << BITRES; }
    }
    let mut lo = 1i32;
    let mut hi = NB_ALLOC_VECTORS as i32 - 1;
    loop {
        let mut done = false;
        let mut psum = 0i32;
        let mid = (lo + hi) >> 1;
        for j in (start..end).rev() {
            let n = EBANDS[j + 1] - EBANDS[j];
            let mut bitsj = (c * n * BAND_ALLOCATION[mid as usize * len + j] as i32) << lm >> 2;
            if bitsj > 0 { bitsj = (bitsj + trim_offset[j]).max(0); }
            bitsj += offsets[j];
            if bitsj >= thresh[j] || done {
                done = true;
                psum += bitsj.min(cap[j]);
            } else if bitsj >= c << BITRES {
                psum += c << BITRES;
            }
        }
        if psum > total { hi = mid - 1; } else { lo = mid + 1; }
        if lo > hi { break; }
    }
    hi = lo;
    lo -= 1;
    for j in start..end {
        let n = EBANDS[j + 1] - EBANDS[j];
        let mut bits1j = (c * n * BAND_ALLOCATION[lo as usize * len + j] as i32) << lm >> 2;
        let mut bits2j = if hi >= NB_ALLOC_VECTORS as i32 { cap[j] } else { (c * n * BAND_ALLOCATION[hi as usize * len + j] as i32) << lm >> 2 };
        if bits1j > 0 { bits1j = (bits1j + trim_offset[j]).max(0); }
        if bits2j > 0 { bits2j = (bits2j + trim_offset[j]).max(0); }
        if lo > 0 { bits1j += offsets[j]; }
        bits2j += offsets[j];
        if offsets[j] > 0 { skip_start = j; }
        bits2j = (bits2j - bits1j).max(0);
        bits1[j] = bits1j;
        bits2[j] = bits2j;
    }
    interp_bits2pulses(start, end, skip_start, &bits1, &bits2, &thresh, cap, total, skip_rsv, intensity_rsv, dual_stereo_rsv, c, lm, ec)
}

fn interp_bits2pulses(start: usize, end: usize, skip_start: usize, bits1: &[i32; NB_EBANDS], bits2: &[i32; NB_EBANDS],
                      thresh: &[i32; NB_EBANDS], cap: &[i32; NB_EBANDS], mut total: i32, skip_rsv: i32,
                      mut intensity_rsv: i32, mut dual_stereo_rsv: i32, c: i32, lm: i32, ec: &mut Ec) -> Alloc {
    let alloc_floor = c << BITRES;
    let stereo = if c > 1 { 1 } else { 0 };
    let log_m = lm << BITRES;
    let mut lo = 0i32;
    let mut hi = 1i32 << ALLOC_STEPS;
    let mut bits = [0i32; NB_EBANDS];
    let mut ebits = [0i32; NB_EBANDS];
    let mut fine_priority = [0i32; NB_EBANDS];
    for _ in 0..ALLOC_STEPS {
        let mid = (lo + hi) >> 1;
        let mut psum = 0i32;
        let mut done = false;
        for j in (start..end).rev() {
            let tmp = bits1[j] + ((mid * bits2[j]) >> ALLOC_STEPS);
            if tmp >= thresh[j] || done {
                done = true;
                psum += tmp.min(cap[j]);
            } else if tmp >= alloc_floor {
                psum += alloc_floor;
            }
        }
        if psum > total { hi = mid; } else { lo = mid; }
    }
    let mut psum = 0i32;
    let mut done = false;
    for j in (start..end).rev() {
        let mut tmp = bits1[j] + ((lo * bits2[j]) >> ALLOC_STEPS);
        if tmp < thresh[j] && !done {
            tmp = if tmp >= alloc_floor { alloc_floor } else { 0 };
        } else {
            done = true;
        }
        tmp = tmp.min(cap[j]);
        bits[j] = tmp;
        psum += tmp;
    }
    let mut coded_bands = end as i32;
    loop {
        let j = (coded_bands - 1) as usize;
        if coded_bands - 1 <= skip_start as i32 {
            total += skip_rsv;
            break;
        }
        let cb = coded_bands as usize;
        let mut left = total - psum;
        let w_all = (EBANDS[cb] - EBANDS[start]) as u32;
        let percoeff = ((left as u32) / w_all) as i32;
        left = left.wrapping_sub((w_all as i32).wrapping_mul(percoeff));
        let rem = (left - (EBANDS[j] - EBANDS[start])).max(0);
        let band_width = EBANDS[cb] - EBANDS[j];
        let mut band_bits = bits[j].wrapping_add(percoeff.wrapping_mul(band_width)).wrapping_add(rem);
        if band_bits >= thresh[j].max(alloc_floor + (1 << BITRES)) {
            if ec.bit_logp(1) { break; }
            psum += 1 << BITRES;
            band_bits -= 1 << BITRES;
        }
        psum -= bits[j] + intensity_rsv;
        if intensity_rsv > 0 { intensity_rsv = LOG2_FRAC_TABLE[j - start] as i32; }
        psum += intensity_rsv;
        if band_bits >= alloc_floor {
            psum += alloc_floor;
            bits[j] = alloc_floor;
        } else {
            bits[j] = 0;
        }
        coded_bands -= 1;
    }
    let mut intensity = 0i32;
    if intensity_rsv > 0 {
        intensity = start as i32 + ec.uint((coded_bands + 1 - start as i32) as u32) as i32;
    }
    if intensity <= start as i32 {
        total += dual_stereo_rsv;
        dual_stereo_rsv = 0;
    }
    let dual_stereo = if dual_stereo_rsv > 0 { ec.bit_logp(1) } else { false };
    let cbu = coded_bands as usize;
    let mut left = total - psum;
    let w_all = (EBANDS[cbu] - EBANDS[start]) as u32;
    let percoeff = ((left as u32) / w_all) as i32;
    left = left.wrapping_sub((w_all as i32).wrapping_mul(percoeff));
    for j in start..cbu { bits[j] = bits[j].wrapping_add(percoeff.wrapping_mul(EBANDS[j + 1] - EBANDS[j])); }
    for j in start..cbu {
        let tmp = left.min(EBANDS[j + 1] - EBANDS[j]);
        bits[j] += tmp;
        left -= tmp;
    }
    let mut balance = 0i32;
    let mut j = start;
    while j < cbu {
        let n0 = EBANDS[j + 1] - EBANDS[j];
        let n = n0 << lm;
        let bit = bits[j].wrapping_add(balance);
        let mut excess;
        if n > 1 {
            excess = (bit - cap[j]).max(0);
            bits[j] = bit - excess;
            let den = c * n + if c == 2 && n > 2 && !dual_stereo && (j as i32) < intensity { 1 } else { 0 };
            let nc_log_n = den * (LOGN[j] + log_m);
            let mut offset = (nc_log_n >> 1) - den * FINE_OFFSET;
            if n == 2 { offset += (den << BITRES) >> 2; }
            if bits[j] + offset < (den * 2) << BITRES {
                offset += nc_log_n >> 2;
            } else if bits[j] + offset < (den * 3) << BITRES {
                offset += nc_log_n >> 3;
            }
            let e = (bits[j] + offset + (den << (BITRES - 1))).max(0);
            ebits[j] = (((e as u32) / den as u32) >> BITRES) as i32;
            if c * ebits[j] > (bits[j] >> BITRES) { ebits[j] = bits[j] >> stereo >> BITRES; }
            ebits[j] = ebits[j].min(MAX_FINE_BITS);
            fine_priority[j] = (ebits[j] * (den << BITRES) >= bits[j] + offset) as i32;
            bits[j] -= (c * ebits[j]) << BITRES;
        } else {
            excess = (bit - (c << BITRES)).max(0);
            bits[j] = bit - excess;
            ebits[j] = 0;
            fine_priority[j] = 1;
        }
        if excess > 0 {
            let extra_fine = (excess >> (stereo + BITRES)).min(MAX_FINE_BITS - ebits[j]);
            ebits[j] += extra_fine;
            let extra_bits = (extra_fine * c) << BITRES;
            fine_priority[j] = (extra_bits >= excess - balance) as i32;
            excess -= extra_bits;
        }
        balance = excess;
        j += 1;
    }
    while j < end {
        ebits[j] = bits[j] >> stereo >> BITRES;
        bits[j] = 0;
        fine_priority[j] = (ebits[j] < 1) as i32;
        j += 1;
    }
    Alloc { pulses: bits, fine_quant: ebits, fine_priority, intensity, dual_stereo, balance, coded_bands }
}

// ---------------------------------------------------------------------------------------------------------------
// bands.c (decoder side)

const BIT_INTERLEAVE: [u8; 16] = [0, 1, 1, 1, 2, 3, 3, 3, 2, 3, 3, 3, 2, 3, 3, 3];
const BIT_DEINTERLEAVE: [u8; 16] = [0x00, 0x03, 0x0C, 0x0F, 0x30, 0x33, 0x3C, 0x3F, 0xC0, 0xC3, 0xCC, 0xCF, 0xF0, 0xF3, 0xFC, 0xFF];
const ORDERY_TABLE: [usize; 30] = [1, 0, 3, 0, 2, 1, 7, 0, 4, 3, 6, 1, 5, 2, 15, 0, 8, 7, 12, 3, 11, 4, 14, 1, 9, 6, 13, 2, 10, 5];

fn haar1(x: &mut [f32], n0: usize, stride: usize) {
    let n0 = n0 >> 1;
    let k = 0.70710678f32;
    for i in 0..stride {
        for j in 0..n0 {
            let a = stride * 2 * j + i;
            let b = stride * (2 * j + 1) + i;
            let tmp1 = k * x[a];
            let tmp2 = k * x[b];
            x[a] = tmp1 + tmp2;
            x[b] = tmp1 - tmp2;
        }
    }
}

fn deinterleave_hadamard(x: &mut [f32], n0: usize, stride: usize, hadamard: bool) {
    let n = n0 * stride;
    let mut tmp = [0f32; MAX_BAND];
    if n > MAX_BAND || n > x.len() || stride < 2 { return; }
    if hadamard && stride <= 16 {
        let ordery = &ORDERY_TABLE[stride - 2..];
        for i in 0..stride {
            for j in 0..n0 { tmp[ordery[i] * n0 + j] = x[j * stride + i]; }
        }
    } else {
        for i in 0..stride {
            for j in 0..n0 { tmp[i * n0 + j] = x[j * stride + i]; }
        }
    }
    x[..n].copy_from_slice(&tmp[..n]);
}

fn interleave_hadamard(x: &mut [f32], n0: usize, stride: usize, hadamard: bool) {
    let n = n0 * stride;
    let mut tmp = [0f32; MAX_BAND];
    if n > MAX_BAND || n > x.len() || stride < 2 { return; }
    if hadamard && stride <= 16 {
        let ordery = &ORDERY_TABLE[stride - 2..];
        for i in 0..stride {
            for j in 0..n0 { tmp[j * stride + i] = x[ordery[i] * n0 + j]; }
        }
    } else {
        for i in 0..stride {
            for j in 0..n0 { tmp[j * stride + i] = x[i * n0 + j]; }
        }
    }
    x[..n].copy_from_slice(&tmp[..n]);
}

fn bitexact_cos(x: i32) -> i32 {
    let tmp = (4096 + x * x) >> 13;
    let x2 = tmp;
    let x2 = (32767 - x2) + frac_mul16(x2, -7651 + frac_mul16(x2, 8277 + frac_mul16(-626, x2)));
    1 + x2
}

#[inline]
fn frac_mul16(a: i32, b: i32) -> i32 { (16384 + (a as i16 as i32) * (b as i16 as i32)) >> 15 }

fn bitexact_log2tan(isin: i32, icos: i32) -> i32 {
    let lc = ilog(icos as u32);
    let ls = ilog(isin as u32);
    let icos = icos << (15 - lc);
    let isin = isin << (15 - ls);
    (ls - lc) * (1 << 11) + frac_mul16(isin, frac_mul16(isin, -2597) + 7932) - frac_mul16(icos, frac_mul16(icos, -2597) + 7932)
}

fn isqrt32(v: u32) -> u32 {
    if v == 0 { return 0; }
    let mut g = 0u32;
    let mut val = v;
    let mut bshift = (ilog(val) - 1) >> 1;
    let mut b = 1u32 << bshift;
    loop {
        let t = ((g << 1) + b) << bshift;
        if t <= val {
            g += b;
            val -= t;
        }
        b >>= 1;
        bshift -= 1;
        if bshift < 0 { break; }
    }
    g
}

fn compute_qn(n: i32, b: i32, offset: i32, pulse_cap: i32, stereo: bool) -> i32 {
    const EXP2_TABLE8: [i32; 8] = [16384, 17866, 19483, 21247, 23170, 25267, 27554, 30048];
    let mut n2 = 2 * n - 1;
    if stereo && n == 2 { n2 -= 1; }
    let mut qb = (b + n2 * offset) / n2;
    qb = qb.min(b - pulse_cap - (4 << BITRES));
    qb = qb.min(8 << BITRES);
    if qb < (1 << BITRES >> 1) {
        1
    } else {
        let qn = EXP2_TABLE8[(qb & 0x7) as usize] >> (14 - (qb >> BITRES));
        (qn + 1) >> 1 << 1
    }
}

struct BandCtx {
    i: usize,
    intensity: i32,
    spread: i32,
    tf_change: i32,
    remaining_bits: i32,
    seed: u32,
    disable_inv: bool,
}

struct Theta {
    inv: bool,
    imid: i32,
    iside: i32,
    delta: i32,
    itheta: i32,
    qalloc: i32,
}

fn compute_theta(ctx: &mut BandCtx, ec: &mut Ec, n: usize, b: &mut i32, bb: i32, b0: i32, lm: i32, stereo: bool,
                 fill: &mut i32) -> Theta {
    let n_i = n as i32;
    let pulse_cap = LOGN[ctx.i] + lm * (1 << BITRES);
    let offset = (pulse_cap >> 1) - if stereo && n == 2 { QTHETA_OFFSET_TWOPHASE } else { QTHETA_OFFSET };
    let mut qn = compute_qn(n_i, *b, offset, pulse_cap, stereo);
    if stereo && ctx.i as i32 >= ctx.intensity { qn = 1; }
    let tell = ec.tell_frac();
    let mut itheta = 0i32;
    let mut inv = false;
    if qn != 1 {
        if stereo && n > 2 {
            let p0 = 3i32;
            let x0 = qn / 2;
            let ft = p0 * (x0 + 1) + x0;
            let fs = ec.rc.decode(ft as u32) as i32;
            let x = if fs < (x0 + 1) * p0 { fs / p0 } else { x0 + 1 + (fs - (x0 + 1) * p0) };
            let (fl, fh) = if x <= x0 { (p0 * x, p0 * (x + 1)) } else { ((x - 1 - x0) + (x0 + 1) * p0, (x - x0) + (x0 + 1) * p0) };
            ec.rc.update(fl as u32, fh as u32, ft as u32);
            itheta = x;
        } else if b0 > 1 || stereo {
            itheta = ec.uint((qn + 1) as u32) as i32;
        } else {
            let ft = ((qn >> 1) + 1) * ((qn >> 1) + 1);
            let fm = ec.rc.decode(ft as u32) as i32;
            let (fl, fs);
            if fm < ((qn >> 1) * ((qn >> 1) + 1) >> 1) {
                itheta = ((isqrt32(8 * fm as u32 + 1) as i32) - 1) >> 1;
                fs = itheta + 1;
                fl = (itheta * (itheta + 1)) >> 1;
            } else {
                itheta = (2 * (qn + 1) - isqrt32(8 * (ft - fm - 1) as u32 + 1) as i32) >> 1;
                fs = qn + 1 - itheta;
                fl = ft - (((qn + 1 - itheta) * (qn + 2 - itheta)) >> 1);
            }
            ec.rc.update(fl as u32, (fl + fs) as u32, ft as u32);
        }
        itheta = ((itheta.max(0) as u32 * 16384) / qn as u32) as i32;
    } else if stereo {
        if *b > 2 << BITRES && ctx.remaining_bits > 2 << BITRES {
            inv = ec.bit_logp(2);
        }
        if ctx.disable_inv { inv = false; }
        itheta = 0;
    }
    let qalloc = ec.tell_frac() - tell;
    *b -= qalloc;
    let (imid, iside, delta);
    if itheta == 0 {
        imid = 32767;
        iside = 0;
        *fill &= (1 << bb) - 1;
        delta = -16384;
    } else if itheta == 16384 {
        imid = 0;
        iside = 32767;
        *fill &= ((1 << bb) - 1) << bb;
        delta = 16384;
    } else {
        imid = bitexact_cos(itheta);
        iside = bitexact_cos(16384 - itheta);
        delta = frac_mul16((n_i - 1) << 7, bitexact_log2tan(iside, imid));
    }
    Theta { inv, imid, iside, delta, itheta, qalloc }
}

fn quant_band_n1(ctx: &mut BandCtx, ec: &mut Ec, x: &mut [f32], y: Option<&mut [f32]>, lowband_out: Option<&mut [f32]>) -> u32 {
    let mut sign = 0;
    if ctx.remaining_bits >= 1 << BITRES {
        sign = ec.bits(1);
        ctx.remaining_bits -= 1 << BITRES;
    }
    x[0] = if sign != 0 { -1.0 } else { 1.0 };
    if let Some(y) = y {
        let mut sign = 0;
        if ctx.remaining_bits >= 1 << BITRES {
            sign = ec.bits(1);
            ctx.remaining_bits -= 1 << BITRES;
        }
        y[0] = if sign != 0 { -1.0 } else { 1.0 };
    }
    if let Some(lo) = lowband_out { lo[0] = x[0]; }
    1
}

fn quant_partition(ctx: &mut BandCtx, ec: &mut Ec, md: &Mode, x: &mut [f32], n: usize, mut b: i32, bb: i32,
                   lowband: Option<&mut [f32]>, lm: i32, gain: f32, mut fill: i32) -> u32 {
    let b0 = bb;
    let split = lm != -1 && n > 2 && match cache_for(lm, ctx.i) { Some(c) => b > c[c[0] as usize] as i32 + 12, None => false };
    if split {
        let n = n >> 1;
        let (xa, ya) = x.split_at_mut(n);
        let lm = lm - 1;
        if bb == 1 { fill = (fill & 1) | (fill << 1); }
        let bb = (bb + 1) >> 1;
        let th = compute_theta(ctx, ec, n, &mut b, bb, b0, lm, false, &mut fill);
        let mid = (1.0f32 / 32768.0) * th.imid as f32;
        let side = (1.0f32 / 32768.0) * th.iside as f32;
        let mut delta = th.delta;
        if b0 > 1 && (th.itheta & 0x3fff) != 0 {
            if th.itheta > 8192 {
                delta -= delta >> (4 - lm);
            } else {
                delta = 0.min(delta + (((n as i32) << BITRES) >> (5 - lm)));
            }
        }
        let mut mbits = 0.max(b.min((b - delta) / 2));
        let mut sbits = b - mbits;
        ctx.remaining_bits -= th.qalloc;
        let (lb1, lb2) = match lowband {
            Some(l) => {
                let (p, q) = l.split_at_mut(n);
                (Some(p), Some(q))
            }
            None => (None, None),
        };
        let rebalance = ctx.remaining_bits;
        let mut cm;
        if mbits >= sbits {
            cm = quant_partition(ctx, ec, md, xa, n, mbits, bb, lb1, lm, gain * mid, fill);
            let rebalance = mbits - (rebalance - ctx.remaining_bits);
            if rebalance > 3 << BITRES && th.itheta != 0 { sbits += rebalance - (3 << BITRES); }
            cm |= quant_partition(ctx, ec, md, ya, n, sbits, bb, lb2, lm, gain * side, fill >> bb) << (b0 >> 1);
        } else {
            cm = quant_partition(ctx, ec, md, ya, n, sbits, bb, lb2, lm, gain * side, fill >> bb) << (b0 >> 1);
            let rebalance = sbits - (rebalance - ctx.remaining_bits);
            if rebalance > 3 << BITRES && th.itheta != 16384 { mbits += rebalance - (3 << BITRES); }
            cm |= quant_partition(ctx, ec, md, xa, n, mbits, bb, lb1, lm, gain * mid, fill);
        }
        cm
    } else {
        let mut q = bits2pulses(ctx.i, lm, b);
        let mut curr_bits = pulses2bits(ctx.i, lm, q);
        ctx.remaining_bits -= curr_bits;
        while ctx.remaining_bits < 0 && q > 0 {
            ctx.remaining_bits += curr_bits;
            q -= 1;
            curr_bits = pulses2bits(ctx.i, lm, q);
            ctx.remaining_bits -= curr_bits;
        }
        if q != 0 {
            let k = get_pulses(q) as usize;
            alg_unquant(md, x, n, k, ctx.spread, bb.max(0) as usize, ec, gain)
        } else {
            let cm_mask = ((1u64 << bb.clamp(0, 31)) - 1) as u32;
            fill &= cm_mask as i32;
            if fill == 0 {
                for v in x[..n].iter_mut() { *v = 0.0; }
                0
            } else {
                let cm;
                match lowband {
                    None => {
                        for j in 0..n {
                            ctx.seed = lcg_rand(ctx.seed);
                            x[j] = ((ctx.seed as i32) >> 20) as f32;
                        }
                        cm = cm_mask;
                    }
                    Some(lb) => {
                        for j in 0..n {
                            ctx.seed = lcg_rand(ctx.seed);
                            let tmp = if ctx.seed & 0x8000 != 0 { 1.0f32 / 256.0 } else { -1.0f32 / 256.0 };
                            x[j] = lb[j] + tmp;
                        }
                        cm = fill as u32;
                    }
                }
                renormalise_vector(&mut x[..n], gain);
                cm
            }
        }
    }
}

fn quant_band(ctx: &mut BandCtx, ec: &mut Ec, md: &Mode, x: &mut [f32], n: usize, b: i32, bb: i32,
              mut lowband: Option<&mut [f32]>, lm: i32, lowband_out: Option<&mut [f32]>, gain: f32, mut fill: i32) -> u32 {
    let n0 = n;
    let mut n_b = n;
    let b0 = bb;
    let mut bb = bb;
    let mut time_divide = 0;
    let mut recombine = 0;
    let long_blocks = b0 == 1;
    if bb <= 0 { return 0; }
    n_b /= bb as usize;
    if n == 1 { return quant_band_n1(ctx, ec, x, None, lowband_out); }
    let mut tf_change = ctx.tf_change;
    if tf_change > 0 { recombine = tf_change; }
    for k in 0..recombine {
        if let Some(lb) = lowband.as_deref_mut() { haar1(lb, n >> k, 1 << k); }
        fill = BIT_INTERLEAVE[(fill & 0xF) as usize] as i32 | (BIT_INTERLEAVE[((fill >> 4) & 0xF) as usize] as i32) << 2;
    }
    bb >>= recombine;
    n_b <<= recombine;
    while (n_b & 1) == 0 && tf_change < 0 && bb > 0 {
        if let Some(lb) = lowband.as_deref_mut() { haar1(lb, n_b, bb as usize); }
        fill |= fill << bb;
        bb <<= 1;
        n_b >>= 1;
        time_divide += 1;
        tf_change += 1;
    }
    if bb <= 0 { return 0; }
    let b0b = bb;
    let n_b0 = n_b;
    if b0b > 1 {
        if let Some(lb) = lowband.as_deref_mut() { deinterleave_hadamard(lb, n_b >> recombine, (b0b << recombine) as usize, long_blocks); }
    }
    let mut cm = quant_partition(ctx, ec, md, x, n, b, bb, lowband, lm, gain, fill);
    if b0b > 1 { interleave_hadamard(x, n_b >> recombine, (b0b << recombine) as usize, long_blocks); }
    n_b = n_b0;
    bb = b0b;
    for _ in 0..time_divide {
        bb >>= 1;
        n_b <<= 1;
        cm |= cm >> bb;
        haar1(x, n_b, bb as usize);
    }
    for k in 0..recombine {
        cm = BIT_DEINTERLEAVE[(cm & 0xF) as usize] as u32;
        haar1(x, n0 >> k, 1 << k);
    }
    bb <<= recombine;
    if let Some(lo) = lowband_out {
        let nn = (n0 as f64).sqrt() as f32;
        for j in 0..n0 { lo[j] = nn * x[j]; }
    }
    cm & (((1u64 << bb.clamp(0, 31)) - 1) as u32)
}

fn stereo_merge(x: &mut [f32], y: &mut [f32], mid: f32, n: usize) {
    let mut xp = 0f32;
    let mut side = 0f32;
    for j in 0..n {
        xp += y[j] * x[j];
        side += y[j] * y[j];
    }
    xp *= mid;
    let mid2 = mid;
    let el = mid2 * mid2 + side - 2.0 * xp;
    let er = mid2 * mid2 + side + 2.0 * xp;
    if er < 6e-4f32 || el < 6e-4f32 {
        y[..n].copy_from_slice(&x[..n]);
        return;
    }
    let lgain = 1.0f32 / (el as f64).sqrt() as f32;
    let rgain = 1.0f32 / (er as f64).sqrt() as f32;
    for j in 0..n {
        let l = mid * x[j];
        let r = y[j];
        x[j] = lgain * (l - r);
        y[j] = rgain * (l + r);
    }
}

fn quant_band_stereo(ctx: &mut BandCtx, ec: &mut Ec, md: &Mode, x: &mut [f32], y: &mut [f32], n: usize, mut b: i32,
                     bb: i32, lowband: Option<&mut [f32]>, lm: i32, lowband_out: Option<&mut [f32]>, mut fill: i32) -> u32 {
    if n == 1 { return quant_band_n1(ctx, ec, x, Some(y), lowband_out); }
    let orig_fill = fill;
    let th = compute_theta(ctx, ec, n, &mut b, bb, bb, lm, true, &mut fill);
    let mid = (1.0f32 / 32768.0) * th.imid as f32;
    let side = (1.0f32 / 32768.0) * th.iside as f32;
    let mut cm;
    if n == 2 {
        let mut mbits = b;
        let mut sbits = 0;
        if th.itheta != 0 && th.itheta != 16384 { sbits = 1 << BITRES; }
        mbits -= sbits;
        let c = th.itheta > 8192;
        ctx.remaining_bits -= th.qalloc + sbits;
        let mut sign = 0i32;
        if sbits != 0 { sign = ec.bits(1) as i32; }
        sign = 1 - 2 * sign;
        let sf = sign as f32;
        if c {
            cm = quant_band(ctx, ec, md, y, n, mbits, bb, lowband, lm, lowband_out, 1.0, orig_fill);
            x[0] = -sf * y[1];
            x[1] = sf * y[0];
        } else {
            cm = quant_band(ctx, ec, md, x, n, mbits, bb, lowband, lm, lowband_out, 1.0, orig_fill);
            y[0] = -sf * x[1];
            y[1] = sf * x[0];
        }
        x[0] *= mid;
        x[1] *= mid;
        y[0] *= side;
        y[1] *= side;
        let tmp = x[0];
        x[0] = tmp - y[0];
        y[0] = tmp + y[0];
        let tmp = x[1];
        x[1] = tmp - y[1];
        y[1] = tmp + y[1];
    } else {
        let mut mbits = 0.max(b.min((b - th.delta) / 2));
        let mut sbits = b - mbits;
        ctx.remaining_bits -= th.qalloc;
        let rebalance = ctx.remaining_bits;
        if mbits >= sbits {
            cm = quant_band(ctx, ec, md, x, n, mbits, bb, lowband, lm, lowband_out, 1.0, fill);
            let rebalance = mbits - (rebalance - ctx.remaining_bits);
            if rebalance > 3 << BITRES && th.itheta != 0 { sbits += rebalance - (3 << BITRES); }
            cm |= quant_band(ctx, ec, md, y, n, sbits, bb, None, lm, None, side, fill >> bb);
        } else {
            cm = quant_band(ctx, ec, md, y, n, sbits, bb, None, lm, None, side, fill >> bb);
            let rebalance = sbits - (rebalance - ctx.remaining_bits);
            if rebalance > 3 << BITRES && th.itheta != 16384 { mbits += rebalance - (3 << BITRES); }
            cm |= quant_band(ctx, ec, md, x, n, mbits, bb, lowband, lm, lowband_out, 1.0, fill);
        }
    }
    if n != 2 { stereo_merge(x, y, mid, n); }
    if th.inv {
        for v in y[..n].iter_mut() { *v = -*v; }
    }
    cm
}

fn copy_lowband(dst: &mut [f32; MAX_BAND], src: &[f32], off: usize, n: usize) {
    for j in 0..n.min(MAX_BAND) { dst[j] = src.get(off + j).copied().unwrap_or(0.0); }
}

fn quant_all_bands(ec: &mut Ec, md: &Mode, start: usize, end: usize, xbuf: &mut [f32], c: usize, nfull: usize,
                   collapse: &mut [u8], alloc: &Alloc, short_blocks: bool, spread: i32, tf_res: &[i32; NB_EBANDS],
                   total_bits: i32, lm: usize, seed: &mut u32, disable_inv: bool, norm_buf: &mut [f32]) {
    let m = 1usize << lm;
    let bblocks: i32 = if short_blocks { m as i32 } else { 1 };
    let norm_offset = m * EBANDS[start] as usize;
    let norm_len = m * EBANDS[NB_EBANDS - 1] as usize - norm_offset;
    let (norm, rest) = norm_buf.split_at_mut(norm_len);
    let norm2 = &mut rest[..norm_len];
    let (xs, ys) = xbuf.split_at_mut(nfull);
    let mut dual_stereo = alloc.dual_stereo;
    let mut balance = alloc.balance;
    let coded_bands = alloc.coded_bands;
    let mut lowband_offset = 0usize;
    let mut update_lowband = true;
    let mut ctx = BandCtx { i: start, intensity: alloc.intensity, spread, tf_change: 0, remaining_bits: 0, seed: *seed, disable_inv };
    let mut lbx = [0f32; MAX_BAND];
    let mut lby = [0f32; MAX_BAND];
    for i in start..end {
        ctx.i = i;
        let last = i == end - 1;
        let bstart = m * EBANDS[i] as usize;
        let n = m * EBANDS[i + 1] as usize - bstart;
        let tell = ec.tell_frac();
        if i != start { balance -= tell; }
        let remaining_bits = total_bits - tell - 1;
        ctx.remaining_bits = remaining_bits;
        let b = if (i as i32) <= coded_bands - 1 {
            let curr_balance = balance / 3.min(coded_bands - i as i32);
            0.max(16383.min((remaining_bits + 1).min(alloc.pulses[i] + curr_balance)))
        } else {
            0
        };
        if (bstart as i32 - n as i32 >= (m * EBANDS[start] as usize) as i32 || i == start + 1) && (update_lowband || lowband_offset == 0) {
            lowband_offset = i;
        }
        if i == start + 1 && start + 2 <= NB_EBANDS {
            // special_hybrid_folding
            let n1 = m * (EBANDS[start + 1] - EBANDS[start]) as usize;
            let n2 = m * (EBANDS[start + 2] - EBANDS[start + 1]) as usize;
            if n2 > n1 {
                norm.copy_within(2 * n1 - n2..n1, n1);
                if dual_stereo { norm2.copy_within(2 * n1 - n2..n1, n1); }
            }
        }
        let tf_change = tf_res[i];
        ctx.tf_change = tf_change;
        let mut effective_lowband: i64 = -1;
        let (mut x_cm, mut y_cm): (u32, u32);
        if lowband_offset != 0 && (spread != SPREAD_AGGRESSIVE || bblocks > 1 || tf_change < 0) {
            let eff = (m as i64 * EBANDS[lowband_offset] as i64 - norm_offset as i64 - n as i64).max(0);
            effective_lowband = eff;
            let mut fold_start = lowband_offset;
            loop {
                if fold_start == 0 { break; }
                fold_start -= 1;
                if !((m as i64 * EBANDS[fold_start] as i64) > eff + norm_offset as i64) { break; }
            }
            let mut fold_end = lowband_offset - 1;
            loop {
                fold_end += 1;
                if !(fold_end < i && (m as i64 * EBANDS[fold_end] as i64) < eff + norm_offset as i64 + n as i64) { break; }
            }
            x_cm = 0;
            y_cm = 0;
            let mut fold_i = fold_start;
            loop {
                x_cm |= collapse[fold_i * c] as u32;
                y_cm |= collapse[fold_i * c + c - 1] as u32;
                fold_i += 1;
                if fold_i >= fold_end { break; }
            }
        } else {
            x_cm = ((1u32 << bblocks) - 1) as u32;
            y_cm = x_cm;
        }
        if dual_stereo && i as i32 == alloc.intensity {
            dual_stereo = false;
            for j in 0..(bstart - norm_offset) { norm[j] = 0.5 * (norm[j] + norm2[j]); }
        }
        let lo_off = bstart - norm_offset;
        let has_lb = effective_lowband >= 0;
        let el = effective_lowband.max(0) as usize;
        let xb = &mut xs[bstart..bstart + n];
        if dual_stereo {
            let yb = &mut ys[bstart..bstart + n];
            if has_lb { copy_lowband(&mut lbx, norm, el, n); }
            x_cm = quant_band(&mut ctx, ec, md, xb, n, b / 2, bblocks, if has_lb { Some(&mut lbx[..n]) } else { None }, lm as i32,
                              if last { None } else { Some(&mut norm[lo_off..lo_off + n]) }, 1.0, x_cm as i32);
            if has_lb { copy_lowband(&mut lby, norm2, el, n); }
            y_cm = quant_band(&mut ctx, ec, md, yb, n, b / 2, bblocks, if has_lb { Some(&mut lby[..n]) } else { None }, lm as i32,
                              if last { None } else { Some(&mut norm2[lo_off..lo_off + n]) }, 1.0, y_cm as i32);
        } else {
            if has_lb { copy_lowband(&mut lbx, norm, el, n); }
            let lb = if has_lb { Some(&mut lbx[..n]) } else { None };
            let lo = if last { None } else { Some(&mut norm[lo_off..lo_off + n]) };
            if c == 2 {
                let yb = &mut ys[bstart..bstart + n];
                x_cm = quant_band_stereo(&mut ctx, ec, md, xb, yb, n, b, bblocks, lb, lm as i32, lo, (x_cm | y_cm) as i32);
            } else {
                x_cm = quant_band(&mut ctx, ec, md, xb, n, b, bblocks, lb, lm as i32, lo, 1.0, (x_cm | y_cm) as i32);
            }
            y_cm = x_cm;
        }
        collapse[i * c] = x_cm as u8;
        collapse[i * c + c - 1] = y_cm as u8;
        balance += alloc.pulses[i] + tell;
        update_lowband = b > ((n as i32) << BITRES);
    }
    *seed = ctx.seed;
}

// ---------------------------------------------------------------------------------------------------------------
// celt.c comb filter

fn comb_filter_inplace(buf: &mut [f32], off: usize, t0: i32, t1: i32, n: usize, g0: f32, g1: f32, tap0: usize, tap1: usize,
                       window: &[f32], overlap: usize) {
    if g0 == 0.0 && g1 == 0.0 { return; }
    let t0 = t0.max(COMBFILTER_MINPERIOD) as usize;
    let t1 = t1.max(COMBFILTER_MINPERIOD) as usize;
    if off < t0.max(t1) + 2 { return; }
    let tap0 = tap0.min(2);
    let tap1 = tap1.min(2);
    let g00 = g0 * COMB_GAINS[tap0][0];
    let g01 = g0 * COMB_GAINS[tap0][1];
    let g02 = g0 * COMB_GAINS[tap0][2];
    let g10 = g1 * COMB_GAINS[tap1][0];
    let g11 = g1 * COMB_GAINS[tap1][1];
    let g12 = g1 * COMB_GAINS[tap1][2];
    let mut x1 = buf[off - t1 + 1];
    let mut x2 = buf[off - t1];
    let mut x3 = buf[off - t1 - 1];
    let mut x4 = buf[off - t1 - 2];
    let overlap = if g0 == g1 && t0 == t1 && tap0 == tap1 { 0 } else { overlap.min(n) };
    let mut i = 0usize;
    while i < overlap {
        let p = off + i;
        let x0 = buf[p + 2 - t1];
        let f = window[i] * window[i];
        let nf = 1.0 - f;
        let y = buf[p]
            + (nf * g00) * buf[p - t0]
            + (nf * g01) * (buf[p + 1 - t0] + buf[p - t0 - 1])
            + (nf * g02) * (buf[p + 2 - t0] + buf[p - t0 - 2])
            + (f * g10) * x2
            + (f * g11) * (x1 + x3)
            + (f * g12) * (x0 + x4);
        buf[p] = y;
        x4 = x3;
        x3 = x2;
        x2 = x1;
        x1 = x0;
        i += 1;
    }
    if g1 == 0.0 { return; }
    // comb_filter_const on the rest
    let o = off + i;
    let mut x4 = buf[o - t1 - 2];
    let mut x3 = buf[o - t1 - 1];
    let mut x2 = buf[o - t1];
    let mut x1 = buf[o - t1 + 1];
    for k in 0..n - i {
        let p = o + k;
        let x0 = buf[p + 2 - t1];
        buf[p] = buf[p] + g10 * x2 + g11 * (x1 + x3) + g12 * (x0 + x4);
        x4 = x3;
        x3 = x2;
        x2 = x1;
        x1 = x0;
    }
}

// ---------------------------------------------------------------------------------------------------------------
// celt_lpc.c / pitch.c (float)

fn celt_autocorr(x: &[f32], ac: &mut [f32], window: Option<&[f32]>, overlap: usize, lag: usize, n: usize, xx: &mut [f32]) {
    let fast_n = n - lag;
    let xs: &[f32] = match window {
        Some(w) if overlap > 0 => {
            xx[..n].copy_from_slice(&x[..n]);
            for i in 0..overlap {
                xx[i] = x[i] * w[i];
                xx[n - i - 1] = x[n - i - 1] * w[i];
            }
            &xx[..n]
        }
        _ => &x[..n],
    };
    for k in 0..=lag {
        let mut s = 0f32;
        for i in 0..fast_n { s += xs[i] * xs[i + k]; }
        ac[k] = s;
    }
    for k in 0..=lag {
        let mut d = 0f32;
        for i in k + fast_n..n { d += xs[i] * xs[i - k]; }
        ac[k] += d;
    }
}

fn celt_lpc(lpc: &mut [f32], ac: &[f32], p: usize) {
    let mut error = ac[0];
    for v in lpc[..p].iter_mut() { *v = 0.0; }
    if ac[0] != 0.0 {
        for i in 0..p {
            let mut rr = 0f32;
            for j in 0..i { rr += lpc[j] * ac[i - j]; }
            rr += ac[i + 1];
            let r = -(rr / error);
            lpc[i] = r;
            for j in 0..(i + 1) >> 1 {
                let tmp1 = lpc[j];
                let tmp2 = lpc[i - 1 - j];
                lpc[j] = tmp1 + r * tmp2;
                lpc[i - 1 - j] = tmp2 + r * tmp1;
            }
            error = error - (r * r) * error;
            if error < 0.001f32 * ac[0] { break; }
        }
    }
}

/// celt_fir: y[i] = x[i] + Σ num[k]·x[i-k-1]; `x` holds `ord` history samples before x_off.
fn celt_fir(x: &[f32], x_off: usize, num: &[f32], y: &mut [f32], n: usize, ord: usize) {
    let mut rnum = [0f32; LPC_ORDER];
    for i in 0..ord { rnum[i] = num[ord - i - 1]; }
    for i in 0..n {
        let mut sum = x[x_off + i];
        for j in 0..ord { sum += rnum[j] * x[x_off + i + j - ord]; }
        y[i] = sum;
    }
}

/// celt_iir in place on buf[off..off+n] (libopus' 4-way unrolled order); `mem` = last outputs, newest first.
fn celt_iir(buf: &mut [f32], off: usize, den: &[f32], n: usize, ord: usize, mem: &mut [f32], y: &mut [f32]) {
    let mut rden = [0f32; LPC_ORDER];
    for i in 0..ord { rden[i] = den[ord - i - 1]; }
    for i in 0..ord { y[i] = -mem[ord - i - 1]; }
    for v in y[ord..n + ord].iter_mut() { *v = 0.0; }
    let mut i = 0usize;
    while i + 3 < n {
        let mut sum = [buf[off + i], buf[off + i + 1], buf[off + i + 2], buf[off + i + 3]];
        for j in 0..ord {
            let r = rden[j];
            sum[0] += r * y[i + j];
            sum[1] += r * y[i + j + 1];
            sum[2] += r * y[i + j + 2];
            sum[3] += r * y[i + j + 3];
        }
        y[i + ord] = -sum[0];
        buf[off + i] = sum[0];
        sum[1] += y[i + ord] * den[0];
        y[i + ord + 1] = -sum[1];
        buf[off + i + 1] = sum[1];
        sum[2] += y[i + ord + 1] * den[0];
        sum[2] += y[i + ord] * den[1];
        y[i + ord + 2] = -sum[2];
        buf[off + i + 2] = sum[2];
        sum[3] += y[i + ord + 2] * den[0];
        sum[3] += y[i + ord + 1] * den[1];
        sum[3] += y[i + ord] * den[2];
        y[i + ord + 3] = -sum[3];
        buf[off + i + 3] = sum[3];
        i += 4;
    }
    while i < n {
        let mut sum = buf[off + i];
        for j in 0..ord { sum += rden[j] * y[i + j]; }
        y[i + ord] = -sum;
        buf[off + i] = sum;
        i += 1;
    }
    for i in 0..ord { mem[i] = buf[off + n - i - 1]; }
}

fn find_best_pitch(xcorr: &[f32], y: &[f32], len: usize, max_pitch: usize, best_pitch: &mut [usize; 2]) {
    let mut syy = 1f32;
    let mut best_num = [-1f32, -1f32];
    let mut best_den = [0f32, 0f32];
    best_pitch[0] = 0;
    best_pitch[1] = 1;
    for j in 0..len { syy += y[j] * y[j]; }
    for i in 0..max_pitch {
        if xcorr[i] > 0.0 {
            let mut xcorr16 = xcorr[i];
            xcorr16 *= 1e-12f32;
            let num = xcorr16 * xcorr16;
            if num * best_den[1] > best_num[1] * syy {
                if num * best_den[0] > best_num[0] * syy {
                    best_num[1] = best_num[0];
                    best_den[1] = best_den[0];
                    best_pitch[1] = best_pitch[0];
                    best_num[0] = num;
                    best_den[0] = syy;
                    best_pitch[0] = i;
                } else {
                    best_num[1] = num;
                    best_den[1] = syy;
                    best_pitch[1] = i;
                }
            }
        }
        syy += y[i + len] * y[i + len] - y[i] * y[i];
        syy = max16(1.0, syy);
    }
}

#[inline]
fn inner_prod(x: &[f32], y: &[f32], n: usize) -> f32 {
    let mut s = 0f32;
    for i in 0..n { s += x[i] * y[i]; }
    s
}

struct PlcScratch {
    exc: Vec<f32>,      // MAX_PERIOD + LPC_ORDER
    lp_pitch: Vec<f32>, // DBS/2
    fir_tmp: Vec<f32>,  // MAX_PERIOD
    etmp: Vec<f32>,     // OVERLAP
    xx: Vec<f32>,       // MAX_PERIOD
    xcorr: Vec<f32>,
    x_lp4: Vec<f32>,
    y_lp4: Vec<f32>,
    iir_y: Vec<f32>,
}

impl PlcScratch {
    fn new() -> Self {
        PlcScratch {
            exc: vec![0.0; MAX_PERIOD + LPC_ORDER],
            lp_pitch: vec![0.0; DBS / 2],
            fir_tmp: vec![0.0; MAX_PERIOD],
            etmp: vec![0.0; OVERLAP],
            xx: vec![0.0; MAX_PERIOD.max(DBS / 2)],
            xcorr: vec![0.0; PLC_PITCH_LAG_MAX],
            x_lp4: vec![0.0; DBS],
            y_lp4: vec![0.0; DBS],
            iir_y: vec![0.0; DBS + OVERLAP + LPC_ORDER],
        }
    }
}

fn pitch_downsample(mem: &[f32], cc: usize, x_lp: &mut [f32], len: usize, xx: &mut [f32]) {
    let half = len >> 1;
    for ch in 0..cc {
        let x = &mem[ch * CHAN_MEM..ch * CHAN_MEM + len];
        for i in 1..half {
            let v = 0.5f32 * (0.5f32 * (x[2 * i - 1] + x[2 * i + 1]) + x[2 * i]);
            if ch == 0 { x_lp[i] = v; } else { x_lp[i] += v; }
        }
        let v = 0.5f32 * (0.5f32 * x[1] + x[0]);
        if ch == 0 { x_lp[0] = v; } else { x_lp[0] += v; }
    }
    let mut ac = [0f32; 5];
    celt_autocorr(x_lp, &mut ac, None, 0, 4, half, xx);
    ac[0] *= 1.0001f32;
    for i in 1..=4 {
        let f = 0.008f32 * i as f32;
        ac[i] -= ac[i] * f * f;
    }
    let mut lpc = [0f32; 4];
    celt_lpc(&mut lpc, &ac, 4);
    let mut tmp = 1.0f32;
    for i in 0..4 {
        tmp *= 0.9f32;
        lpc[i] *= tmp;
    }
    let c1 = 0.8f32;
    let lpc2 = [lpc[0] + 0.8f32, lpc[1] + c1 * lpc[0], lpc[2] + c1 * lpc[1], lpc[3] + c1 * lpc[2], c1 * lpc[3]];
    let mut mem5 = [0f32; 5];
    for i in 0..half {
        let xi = x_lp[i];
        let mut sum = xi;
        sum += lpc2[0] * mem5[0];
        sum += lpc2[1] * mem5[1];
        sum += lpc2[2] * mem5[2];
        sum += lpc2[3] * mem5[3];
        sum += lpc2[4] * mem5[4];
        mem5[4] = mem5[3];
        mem5[3] = mem5[2];
        mem5[2] = mem5[1];
        mem5[1] = mem5[0];
        mem5[0] = xi;
        x_lp[i] = sum;
    }
}

fn pitch_search(lp: &[f32], x_off: usize, len: usize, max_pitch: usize, s: &mut PlcScratch) -> i32 {
    let lag = len + max_pitch;
    let x_lp = &lp[x_off..];
    let y = lp;
    for j in 0..len >> 2 { s.x_lp4[j] = x_lp[2 * j]; }
    for j in 0..lag >> 2 { s.y_lp4[j] = y[2 * j]; }
    let mut best = [0usize; 2];
    for i in 0..max_pitch >> 2 { s.xcorr[i] = inner_prod(&s.x_lp4, &s.y_lp4[i..], len >> 2); }
    find_best_pitch(&s.xcorr, &s.y_lp4, len >> 2, max_pitch >> 2, &mut best);
    for i in 0..max_pitch >> 1 {
        s.xcorr[i] = 0.0;
        if (i as i32 - 2 * best[0] as i32).abs() > 2 && (i as i32 - 2 * best[1] as i32).abs() > 2 { continue; }
        let sum = inner_prod(x_lp, &y[i..], len >> 1);
        s.xcorr[i] = max16(-1.0, sum);
    }
    find_best_pitch(&s.xcorr, y, len >> 1, max_pitch >> 1, &mut best);
    let offset;
    if best[0] > 0 && best[0] < (max_pitch >> 1) - 1 {
        let a = s.xcorr[best[0] - 1];
        let b = s.xcorr[best[0]];
        let c = s.xcorr[best[0] + 1];
        if (c - a) > 0.7f32 * (b - a) {
            offset = 1;
        } else if (a - c) > 0.7f32 * (b - c) {
            offset = -1;
        } else {
            offset = 0;
        }
    } else {
        offset = 0;
    }
    2 * best[0] as i32 - offset
}

// ---------------------------------------------------------------------------------------------------------------
// The decoder

/// CELT decoder state for one Opus stream (48 kHz, 1 or 2 output channels).
pub struct CeltDecoder {
    cc: usize,
    c: usize,
    start: usize,
    end: usize,
    disable_inv: bool,
    rng: u32,
    last_pitch_index: i32,
    loss_count: i32,
    skip_plc: bool,
    pf_period: i32,
    pf_period_old: i32,
    pf_gain: f32,
    pf_gain_old: f32,
    pf_tapset: usize,
    pf_tapset_old: usize,
    preemph_mem: [f32; 2],
    decode_mem: Vec<f32>,
    lpc: [[f32; LPC_ORDER]; 2],
    old_band_e: [f32; 2 * NB_EBANDS],
    old_log_e: [f32; 2 * NB_EBANDS],
    old_log_e2: [f32; 2 * NB_EBANDS],
    background_log_e: [f32; 2 * NB_EBANDS],
    // scratch (no per-call allocation)
    x: Vec<f32>,
    freq: Vec<f32>,
    freq2: Vec<f32>,
    norm: Vec<f32>,
    fft: Vec<Cpx>,
    plc: PlcScratch,
}

impl CeltDecoder {
    pub fn new(channels: usize) -> Self {
        let cc = channels.clamp(1, 2);
        let mut d = CeltDecoder {
            cc,
            c: cc,
            start: 0,
            end: NB_EBANDS,
            disable_inv: cc == 1,
            rng: 0,
            last_pitch_index: 0,
            loss_count: 0,
            skip_plc: true,
            pf_period: 0,
            pf_period_old: 0,
            pf_gain: 0.0,
            pf_gain_old: 0.0,
            pf_tapset: 0,
            pf_tapset_old: 0,
            preemph_mem: [0.0; 2],
            decode_mem: vec![0.0; 2 * CHAN_MEM],
            lpc: [[0.0; LPC_ORDER]; 2],
            old_band_e: [0.0; 2 * NB_EBANDS],
            old_log_e: [0.0; 2 * NB_EBANDS],
            old_log_e2: [0.0; 2 * NB_EBANDS],
            background_log_e: [0.0; 2 * NB_EBANDS],
            x: vec![0.0; 2 * 960],
            freq: vec![0.0; 960],
            freq2: vec![0.0; 960],
            norm: vec![0.0; 2 * 960],
            fft: vec![Cpx::default(); 480],
            plc: PlcScratch::new(),
        };
        let _ = mode();
        d.reset();
        d
    }

    /// OPUS_RESET_STATE: clears everything from `rng` on (start/end/stream channels are kept).
    pub fn reset(&mut self) {
        self.rng = 0;
        self.last_pitch_index = 0;
        self.loss_count = 0;
        self.pf_period = 0;
        self.pf_period_old = 0;
        self.pf_gain = 0.0;
        self.pf_gain_old = 0.0;
        self.pf_tapset = 0;
        self.pf_tapset_old = 0;
        self.preemph_mem = [0.0; 2];
        self.decode_mem.iter_mut().for_each(|v| *v = 0.0);
        self.lpc = [[0.0; LPC_ORDER]; 2];
        self.old_band_e = [0.0; 2 * NB_EBANDS];
        self.background_log_e = [0.0; 2 * NB_EBANDS];
        self.old_log_e = [-28.0; 2 * NB_EBANDS];
        self.old_log_e2 = [-28.0; 2 * NB_EBANDS];
        self.skip_plc = true;
    }

    pub fn set_start_band(&mut self, b: usize) { self.start = b.min(NB_EBANDS - 1); }
    pub fn set_end_band(&mut self, b: usize) { self.end = b.clamp(1, NB_EBANDS); }
    pub fn set_stream_channels(&mut self, c: usize) { self.c = c.clamp(1, 2); }
    pub fn final_range(&self) -> u32 { self.rng }

    /// = celt_decode_with_ec(): data None (or len ≤ 1) → PLC. `rc` = the shared range decoder already positioned
    /// after SILK (hybrid) or None (a new one is started on `data`). frame_size = 120|240|480|960 per channel.
    /// `out` is interleaved; accum adds into it. Returns samples per channel; Err on bad arguments or when the
    /// frame overran its bits (libopus' OPUS_INTERNAL_ERROR; the output is still written).
    pub fn decode(&mut self, data: Option<&[u8]>, rc: Option<&mut RangeDecoder>, out: &mut [f32], frame_size: usize, accum: bool) -> Result<usize, ()> {
        let lm = match frame_size { 120 => 0, 240 => 1, 480 => 2, 960 => 3, _ => return Err(()) };
        if out.len() < frame_size * self.cc { return Err(()); }
        match data {
            Some(d) if d.len() > 1 => {
                if d.len() > 1275 { return Err(()); }
                let ok = match rc {
                    Some(r) => {
                        let mut ec = Ec { rc: r, bias: 0 };
                        self.decode_frame(&mut ec, d.len(), lm, out, accum)
                    }
                    None => {
                        let mut r = RangeDecoder::new(d);
                        let mut ec = Ec { rc: &mut r, bias: 0 };
                        self.decode_frame(&mut ec, d.len(), lm, out, accum)
                    }
                };
                if ok { Ok(frame_size) } else { Err(()) }
            }
            _ => {
                self.decode_lost(frame_size, lm);
                self.deemphasis(out, frame_size, accum);
                Ok(frame_size)
            }
        }
    }

    fn deemphasis(&mut self, out: &mut [f32], n: usize, accum: bool) {
        let cc = self.cc;
        for ch in 0..cc {
            let base = ch * CHAN_MEM + DBS - n;
            let mut m = self.preemph_mem[ch];
            let x = &self.decode_mem[base..base + n];
            for j in 0..n {
                let tmp = x[j] + 1e-30f32 + m;
                m = PREEMPH * tmp;
                let v = tmp * (1.0f32 / 32768.0);
                if accum { out[j * cc + ch] += v; } else { out[j * cc + ch] = v; }
            }
            self.preemph_mem[ch] = m;
        }
    }

    /// celt_synthesis: X (C channels, N each) → IMDCT into decode_mem's out_syn of the CC channels.
    fn synthesis(&mut self, c: usize, cc: usize, start: usize, eff_end: usize, is_transient: bool, lm: usize, silence: bool) {
        let md = mode();
        let m = 1usize << lm;
        let n = 120 << lm;
        let (b, nb, shift) = if is_transient { (m, 120usize, 3usize) } else { (1, n, 3 - lm) };
        let w = &md.window;
        if cc == 2 && c == 1 {
            denormalise_bands(&self.x[..n], &mut self.freq[..n], &self.old_band_e[..NB_EBANDS], start, eff_end, m, silence);
            for ch in 0..2 {
                let base = ch * CHAN_MEM + DBS - n;
                for bi in 0..b {
                    md.mdct.backward(&self.freq, bi, b, &mut self.decode_mem, base + nb * bi, w, OVERLAP, shift, &mut self.fft);
                }
            }
        } else if cc == 1 && c == 2 {
            denormalise_bands(&self.x[..n], &mut self.freq[..n], &self.old_band_e[..NB_EBANDS], start, eff_end, m, silence);
            denormalise_bands(&self.x[n..2 * n], &mut self.freq2[..n], &self.old_band_e[NB_EBANDS..], start, eff_end, m, silence);
            for i in 0..n { self.freq[i] = 0.5 * self.freq[i] + 0.5 * self.freq2[i]; }
            let base = DBS - n;
            for bi in 0..b {
                md.mdct.backward(&self.freq, bi, b, &mut self.decode_mem, base + nb * bi, w, OVERLAP, shift, &mut self.fft);
            }
        } else {
            for ch in 0..cc {
                denormalise_bands(&self.x[ch * n..(ch + 1) * n], &mut self.freq[..n], &self.old_band_e[ch * NB_EBANDS..], start, eff_end, m, silence);
                let base = ch * CHAN_MEM + DBS - n;
                for bi in 0..b {
                    md.mdct.backward(&self.freq, bi, b, &mut self.decode_mem, base + nb * bi, w, OVERLAP, shift, &mut self.fft);
                }
            }
        }
    }

    fn decode_frame(&mut self, ec: &mut Ec, len: usize, lm: usize, out: &mut [f32], accum: bool) -> bool {
        let md = mode();
        let cc = self.cc;
        let c = self.c;
        let start = self.start;
        let end = self.end.max(start + 1).min(NB_EBANDS);
        let m = 1usize << lm;
        let n = 120 << lm;
        let lmi = lm as i32;
        let eff_end = end.min(NB_EBANDS);

        self.skip_plc = self.loss_count != 0;
        if c == 1 {
            for i in 0..NB_EBANDS { self.old_band_e[i] = max16(self.old_band_e[i], self.old_band_e[NB_EBANDS + i]); }
        }
        let mut total_bits = (len * 8) as i32;
        let mut tell = ec.tell();
        let silence = if tell >= total_bits { true } else if tell == 1 { ec.bit_logp(15) } else { false };
        if silence {
            tell = len as i32 * 8;
            ec.bias += tell - ec.tell();
        }
        let mut pf_gain = 0f32;
        let mut pf_pitch = 0i32;
        let mut pf_tapset = 0usize;
        if start == 0 && tell + 16 <= total_bits {
            if ec.bit_logp(1) {
                let octave = ec.uint(6) as i32;
                pf_pitch = (16 << octave) + ec.bits((4 + octave) as u32) as i32 - 1;
                let qg = ec.bits(3) as i32;
                if ec.tell() + 2 <= total_bits { pf_tapset = ec.icdf(&TAPSET_ICDF, 2); }
                pf_gain = 0.09375f32 * (qg + 1) as f32;
            }
            tell = ec.tell();
        }
        let is_transient = if lm > 0 && tell + 3 <= total_bits {
            let t = ec.bit_logp(3);
            tell = ec.tell();
            t
        } else {
            false
        };
        let intra = if tell + 3 <= total_bits { ec.bit_logp(3) } else { false };

        // unquant_coarse_energy
        {
            let (coef, beta) = if intra { (0f32, BETA_INTRA) } else { (PRED_COEF[lm], BETA_COEF[lm]) };
            let prob = &E_PROB_MODEL[lm][intra as usize];
            let mut prev = [0f32; 2];
            let budget = ec.storage_bits();
            for i in start..end {
                for ch in 0..c {
                    let tell = ec.tell();
                    let qi = if budget - tell >= 15 {
                        let pi = 2 * i.min(20);
                        laplace_decode(ec, (prob[pi] as u32) << 7, (prob[pi + 1] as i32) << 6)
                    } else if budget - tell >= 2 {
                        let q = ec.icdf(&SMALL_ENERGY_ICDF, 2) as i32;
                        (q >> 1) ^ -(q & 1)
                    } else if budget - tell >= 1 {
                        -(ec.bit_logp(1) as i32)
                    } else {
                        -1
                    };
                    let q = qi as f32;
                    let k = i + ch * NB_EBANDS;
                    self.old_band_e[k] = max16(-9.0, self.old_band_e[k]);
                    let tmp = coef * self.old_band_e[k] + prev[ch] + q;
                    self.old_band_e[k] = tmp;
                    prev[ch] = prev[ch] + q - beta * q;
                }
            }
        }

        // tf_decode
        let mut tf_res = [0i32; NB_EBANDS];
        {
            let mut budget = ec.storage_bits() as i64;
            let mut tell = ec.tell() as i64;
            let mut logp = if is_transient { 2 } else { 4 };
            let tf_select_rsv = lm > 0 && tell + logp + 1 <= budget;
            budget -= tf_select_rsv as i64;
            let mut tf_changed = 0i32;
            let mut curr = 0i32;
            for i in start..end {
                if tell + logp <= budget {
                    curr ^= ec.bit_logp(logp as u32) as i32;
                    tell = ec.tell() as i64;
                    tf_changed |= curr;
                }
                tf_res[i] = curr;
                logp = if is_transient { 4 } else { 5 };
            }
            let it = 4 * is_transient as usize;
            let mut tf_select = 0usize;
            if tf_select_rsv && TF_SELECT_TABLE[lm][it + tf_changed as usize] != TF_SELECT_TABLE[lm][it + 2 + tf_changed as usize] {
                tf_select = ec.bit_logp(1) as usize;
            }
            for i in start..end { tf_res[i] = TF_SELECT_TABLE[lm][it + 2 * tf_select + tf_res[i] as usize] as i32; }
        }

        tell = ec.tell();
        let mut spread = SPREAD_NORMAL;
        if tell + 4 <= total_bits { spread = ec.icdf(&SPREAD_ICDF, 5) as i32; }

        // init_caps
        let mut cap = [0i32; NB_EBANDS];
        for i in 0..NB_EBANDS {
            let nn = (EBANDS[i + 1] - EBANDS[i]) << lm;
            cap[i] = ((CACHE_CAPS50[NB_EBANDS * (2 * lm + c - 1) + i] as i32 + 64) * c as i32 * nn) >> 2;
        }

        // dynalloc
        let mut offsets = [0i32; NB_EBANDS];
        let mut dynalloc_logp = 6i32;
        total_bits <<= BITRES;
        let mut tellf = ec.tell_frac();
        for i in start..end {
            let width = (c as i32 * (EBANDS[i + 1] - EBANDS[i])) << lm;
            let quanta = (width << BITRES).min((6 << BITRES).max(width));
            let mut loop_logp = dynalloc_logp;
            let mut boost = 0i32;
            while tellf + (loop_logp << BITRES) < total_bits && boost < cap[i] {
                let flag = ec.bit_logp(loop_logp as u32);
                tellf = ec.tell_frac();
                if !flag { break; }
                boost += quanta;
                total_bits -= quanta;
                loop_logp = 1;
            }
            offsets[i] = boost;
            if boost > 0 { dynalloc_logp = 2.max(dynalloc_logp - 1); }
        }
        let alloc_trim = if tellf + (6 << BITRES) <= total_bits { ec.icdf(&TRIM_ICDF, 7) as i32 } else { 5 };
        let mut bits = (((len as i32) * 8) << BITRES) - ec.tell_frac() - 1;
        let anti_collapse_rsv = if is_transient && lm >= 2 && bits >= ((lmi + 2) << BITRES) { 1 << BITRES } else { 0 };
        bits -= anti_collapse_rsv;
        let alloc = compute_allocation(start, end, &offsets, &cap, alloc_trim, bits, c as i32, lmi, ec);

        // unquant_fine_energy
        for i in start..end {
            let fq = alloc.fine_quant[i];
            if fq <= 0 { continue; }
            for ch in 0..c {
                let q2 = ec.bits(fq as u32);
                let offset = (q2 as f32 + 0.5f32) * (1i32 << (14 - fq)) as f32 * (1.0f32 / 16384.0) - 0.5f32;
                self.old_band_e[i + ch * NB_EBANDS] += offset;
            }
        }

        for ch in 0..cc {
            let b = ch * CHAN_MEM;
            self.decode_mem.copy_within(b + n..b + DBS + OVERLAP / 2, b);
        }

        let mut collapse = [0u8; 2 * NB_EBANDS];
        let mut seed = self.rng;
        quant_all_bands(ec, md, start, end, &mut self.x[..c * n], c, n, &mut collapse, &alloc, is_transient, spread, &tf_res,
                        (len as i32) * (8 << BITRES) - anti_collapse_rsv, lm, &mut seed, self.disable_inv, &mut self.norm);
        self.rng = seed;

        let anti_collapse_on = anti_collapse_rsv > 0 && ec.bits(1) != 0;

        // unquant_energy_finalise
        {
            let mut bits_left = len as i32 * 8 - ec.tell();
            for prio in 0..2 {
                let mut i = start;
                while i < end && bits_left >= c as i32 {
                    if alloc.fine_quant[i] >= MAX_FINE_BITS || alloc.fine_priority[i] != prio {
                        i += 1;
                        continue;
                    }
                    for ch in 0..c {
                        let q2 = ec.bits(1);
                        let offset = (q2 as f32 - 0.5f32) * (1i32 << (14 - alloc.fine_quant[i] - 1)) as f32 * (1.0f32 / 16384.0);
                        self.old_band_e[i + ch * NB_EBANDS] += offset;
                        bits_left -= 1;
                    }
                    i += 1;
                }
            }
        }

        if anti_collapse_on {
            anti_collapse(&mut self.x[..c * n], &collapse, lm, c, n, start, end, &self.old_band_e, &self.old_log_e,
                          &self.old_log_e2, &alloc.pulses, self.rng);
        }
        if silence {
            for i in 0..c * NB_EBANDS { self.old_band_e[i] = -28.0; }
        }

        self.synthesis(c, cc, start, eff_end, is_transient, lm, silence);

        for ch in 0..cc {
            self.pf_period = self.pf_period.max(COMBFILTER_MINPERIOD);
            self.pf_period_old = self.pf_period_old.max(COMBFILTER_MINPERIOD);
            let base = ch * CHAN_MEM + DBS - n;
            comb_filter_inplace(&mut self.decode_mem, base, self.pf_period_old, self.pf_period, 120, self.pf_gain_old, self.pf_gain,
                                self.pf_tapset_old, self.pf_tapset, &md.window, OVERLAP);
            if lm != 0 {
                comb_filter_inplace(&mut self.decode_mem, base + 120, self.pf_period, pf_pitch, n - 120, self.pf_gain, pf_gain,
                                    self.pf_tapset, pf_tapset, &md.window, OVERLAP);
            }
        }
        self.pf_period_old = self.pf_period;
        self.pf_gain_old = self.pf_gain;
        self.pf_tapset_old = self.pf_tapset;
        self.pf_period = pf_pitch;
        self.pf_gain = pf_gain;
        self.pf_tapset = pf_tapset;
        if lm != 0 {
            self.pf_period_old = self.pf_period;
            self.pf_gain_old = self.pf_gain;
            self.pf_tapset_old = self.pf_tapset;
        }

        if c == 1 {
            let (a, b) = self.old_band_e.split_at_mut(NB_EBANDS);
            b.copy_from_slice(a);
        }
        if !is_transient {
            self.old_log_e2 = self.old_log_e;
            self.old_log_e = self.old_band_e;
            let max_bg_inc = if self.loss_count < 10 { m as f32 * 0.001f32 } else { 1.0 };
            for i in 0..2 * NB_EBANDS {
                self.background_log_e[i] = min16(self.background_log_e[i] + max_bg_inc, self.old_band_e[i]);
            }
        } else {
            for i in 0..2 * NB_EBANDS { self.old_log_e[i] = min16(self.old_log_e[i], self.old_band_e[i]); }
        }
        for ch in 0..2 {
            for i in (0..start).chain(end..NB_EBANDS) {
                let k = ch * NB_EBANDS + i;
                self.old_band_e[k] = 0.0;
                self.old_log_e[k] = -28.0;
                self.old_log_e2[k] = -28.0;
            }
        }
        self.rng = ec.rc.rng();
        self.deemphasis(out, n, accum);
        self.loss_count = 0;
        ec.tell() <= 8 * len as i32
    }

    /// celt_decode_lost: pitch-based PLC for the first lost frames, noise-based afterwards / in hybrid.
    fn decode_lost(&mut self, n: usize, lm: usize) {
        let md = mode();
        let cc = self.cc;
        let start = self.start;
        let loss_count = self.loss_count;
        let noise_based = loss_count >= 5 || start != 0 || self.skip_plc;
        if noise_based {
            let end = self.end.max(start + 1).min(NB_EBANDS);
            let eff_end = start.max(end.min(NB_EBANDS));
            let decay = if loss_count == 0 { 1.5f32 } else { 0.5f32 };
            for ch in 0..cc {
                for i in start..end {
                    let k = ch * NB_EBANDS + i;
                    self.old_band_e[k] = max16(self.background_log_e[k], self.old_band_e[k] - decay);
                }
            }
            let mut seed = self.rng;
            for ch in 0..cc {
                for i in start..eff_end {
                    let boffs = n * ch + ((EBANDS[i] as usize) << lm);
                    let blen = ((EBANDS[i + 1] - EBANDS[i]) as usize) << lm;
                    for j in 0..blen {
                        seed = lcg_rand(seed);
                        self.x[boffs + j] = ((seed as i32) >> 20) as f32;
                    }
                    renormalise_vector(&mut self.x[boffs..boffs + blen], 1.0);
                }
            }
            self.rng = seed;
            for ch in 0..cc {
                let b = ch * CHAN_MEM;
                self.decode_mem.copy_within(b + n..b + DBS + OVERLAP / 2, b);
            }
            self.synthesis(cc, cc, start, eff_end, false, lm, false);
        } else {
            let mut fade = 1.0f32;
            let pitch_index;
            if loss_count == 0 {
                pitch_index = self.plc_pitch_search();
                self.last_pitch_index = pitch_index;
            } else {
                pitch_index = self.last_pitch_index;
                fade = 0.8f32;
            }
            let pitch_index = (pitch_index.max(1) as usize).min(MAX_PERIOD);
            let exc_length = (2 * pitch_index).min(MAX_PERIOD);
            let window = &md.window;
            let s = &mut self.plc;
            for ch in 0..cc {
                let bo = ch * CHAN_MEM;
                let buf = &mut self.decode_mem[bo..bo + CHAN_MEM];
                // exc[k] = s.exc[k + LPC_ORDER]
                for i in 0..MAX_PERIOD + LPC_ORDER { s.exc[i] = buf[DBS - MAX_PERIOD - LPC_ORDER + i]; }
                if loss_count == 0 {
                    let mut ac = [0f32; LPC_ORDER + 1];
                    celt_autocorr(&s.exc[LPC_ORDER..], &mut ac, Some(window), OVERLAP, LPC_ORDER, MAX_PERIOD, &mut s.xx);
                    ac[0] *= 1.0001f32;
                    for i in 1..=LPC_ORDER {
                        ac[i] -= ac[i] * (0.008f32 * 0.008f32) * i as f32 * i as f32;
                    }
                    celt_lpc(&mut self.lpc[ch], &ac, LPC_ORDER);
                }
                let lpc = self.lpc[ch];
                {
                    let x_off = LPC_ORDER + MAX_PERIOD - exc_length;
                    celt_fir(&s.exc, x_off, &lpc, &mut s.fir_tmp, exc_length, LPC_ORDER);
                    s.exc[x_off..x_off + exc_length].copy_from_slice(&s.fir_tmp[..exc_length]);
                }
                let decay;
                {
                    let mut e1 = 1f32;
                    let mut e2 = 1f32;
                    let decay_length = exc_length >> 1;
                    for i in 0..decay_length {
                        let e = s.exc[LPC_ORDER + MAX_PERIOD - decay_length + i];
                        e1 += e * e;
                        let e = s.exc[LPC_ORDER + MAX_PERIOD - 2 * decay_length + i];
                        e2 += e * e;
                    }
                    e1 = min16(e1, e2);
                    decay = ((e1 / e2) as f64).sqrt() as f32;
                }
                buf.copy_within(n..DBS, 0);
                let extrapolation_offset = MAX_PERIOD - pitch_index;
                let extrapolation_len = n + OVERLAP;
                let mut attenuation = fade * decay;
                let mut s1 = 0f32;
                let mut j = 0usize;
                for i in 0..extrapolation_len {
                    if j >= pitch_index {
                        j -= pitch_index;
                        attenuation *= decay;
                    }
                    buf[DBS - n + i] = attenuation * s.exc[LPC_ORDER + extrapolation_offset + j];
                    let tmp = buf[DBS - MAX_PERIOD - n + extrapolation_offset + j];
                    s1 += tmp * tmp;
                    j += 1;
                }
                let mut lpc_mem = [0f32; LPC_ORDER];
                for i in 0..LPC_ORDER { lpc_mem[i] = buf[DBS - n - 1 - i]; }
                celt_iir(buf, DBS - n, &lpc, extrapolation_len, LPC_ORDER, &mut lpc_mem, &mut s.iir_y);
                {
                    let mut s2 = 0f32;
                    for i in 0..extrapolation_len {
                        let tmp = buf[DBS - n + i];
                        s2 += tmp * tmp;
                    }
                    if !(s1 > 0.2f32 * s2) {
                        for i in 0..extrapolation_len { buf[DBS - n + i] = 0.0; }
                    } else if s1 < s2 {
                        let ratio = (((s1 + 1.0) / (s2 + 1.0)) as f64).sqrt() as f32;
                        for i in 0..OVERLAP {
                            let tmp_g = 1.0f32 - window[i] * (1.0f32 - ratio);
                            buf[DBS - n + i] *= tmp_g;
                        }
                        for i in OVERLAP..extrapolation_len { buf[DBS - n + i] *= ratio; }
                    }
                }
                // Pre-filter the overlap for the next frame (comb_filter with -gain, x != y, constant filter)
                {
                    let g = -self.pf_gain;
                    if g == 0.0 {
                        s.etmp.copy_from_slice(&buf[DBS..DBS + OVERLAP]);
                    } else {
                        let t = self.pf_period.max(COMBFILTER_MINPERIOD) as usize;
                        let tap = self.pf_tapset.min(2);
                        let g10 = g * COMB_GAINS[tap][0];
                        let g11 = g * COMB_GAINS[tap][1];
                        let g12 = g * COMB_GAINS[tap][2];
                        let x = &buf[..];
                        let o = DBS;
                        let mut x4 = x[o - t - 2];
                        let mut x3 = x[o - t - 1];
                        let mut x2 = x[o - t];
                        let mut x1 = x[o - t + 1];
                        for i in 0..OVERLAP {
                            let x0 = x[o + i + 2 - t];
                            s.etmp[i] = x[o + i] + g10 * x2 + g11 * (x1 + x3) + g12 * (x0 + x4);
                            x4 = x3;
                            x3 = x2;
                            x2 = x1;
                            x1 = x0;
                        }
                    }
                }
                for i in 0..OVERLAP / 2 {
                    buf[DBS + i] = window[i] * s.etmp[OVERLAP - 1 - i] + window[OVERLAP - i - 1] * s.etmp[i];
                }
            }
        }
        self.loss_count = loss_count.saturating_add(1);
    }

    fn plc_pitch_search(&mut self) -> i32 {
        let cc = self.cc;
        let s = &mut self.plc;
        pitch_downsample(&self.decode_mem, cc, &mut s.lp_pitch, DBS, &mut s.xx);
        let lp = std::mem::take(&mut s.lp_pitch);
        let p = pitch_search(&lp, PLC_PITCH_LAG_MAX >> 1, DBS - PLC_PITCH_LAG_MAX, PLC_PITCH_LAG_MAX - PLC_PITCH_LAG_MIN, s);
        s.lp_pitch = lp;
        PLC_PITCH_LAG_MAX as i32 - p
    }
}

fn denormalise_bands(x: &[f32], freq: &mut [f32], band_log_e: &[f32], start: usize, end: usize, m: usize, silence: bool) {
    let n = freq.len();
    let (mut start, mut end) = (start, end);
    let mut bound = m * EBANDS[end] as usize;
    if silence {
        bound = 0;
        start = 0;
        end = 0;
    }
    let s0 = m * EBANDS[start] as usize;
    for v in freq[..s0].iter_mut() { *v = 0.0; }
    for i in start..end {
        let j0 = m * EBANDS[i] as usize;
        let j1 = m * EBANDS[i + 1] as usize;
        let lg = band_log_e[i] + E_MEANS[i];
        let g = celt_exp2(min16(32.0, lg));
        for j in j0..j1 { freq[j] = x[j] * g; }
    }
    for v in freq[bound.min(n)..].iter_mut() { *v = 0.0; }
}

fn anti_collapse(x: &mut [f32], collapse: &[u8], lm: usize, c: usize, size: usize, start: usize, end: usize, log_e: &[f32],
                 prev1_log_e: &[f32], prev2_log_e: &[f32], pulses: &[i32; NB_EBANDS], mut seed: u32) {
    for i in start..end {
        let n0 = (EBANDS[i + 1] - EBANDS[i]) as usize;
        let depth = (((1 + pulses[i].max(0)) as u32 / n0 as u32) >> lm) as i32;
        let thresh = 0.5f32 * celt_exp2(-0.125f32 * depth as f32);
        let sqrt_1 = 1.0f32 / (((n0 << lm) as f64).sqrt() as f32);
        for ch in 0..c {
            let mut prev1 = prev1_log_e[ch * NB_EBANDS + i];
            let mut prev2 = prev2_log_e[ch * NB_EBANDS + i];
            if c == 1 {
                prev1 = max16(prev1, prev1_log_e[NB_EBANDS + i]);
                prev2 = max16(prev2, prev2_log_e[NB_EBANDS + i]);
            }
            let mut ediff = log_e[ch * NB_EBANDS + i] - min16(prev1, prev2);
            ediff = max16(0.0, ediff);
            let mut r = 2.0f32 * celt_exp2(-ediff);
            if lm == 3 { r *= 1.41421356f32; }
            r = min16(thresh, r);
            r *= sqrt_1;
            let xo = ch * size + ((EBANDS[i] as usize) << lm);
            let mut renormalize = false;
            for k in 0..1usize << lm {
                if collapse[i * c + ch] & (1 << k) == 0 {
                    for j in 0..n0 {
                        seed = lcg_rand(seed);
                        x[xo + (j << lm) + k] = if seed & 0x8000 != 0 { r } else { -r };
                    }
                    renormalize = true;
                }
            }
            if renormalize { renormalise_vector(&mut x[xo..xo + (n0 << lm)], 1.0); }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn log2_frac(mut val: u32, frac: i32) -> i32 {
        let mut l = ilog(val);
        if val & (val - 1) != 0 {
            if l > 16 { val = ((val - 1) >> (l - 16)) + 1; } else { val <<= 16 - l; }
            l = (l - 1) << frac;
            let mut f = frac;
            loop {
                let b = (val >> 16) as i32;
                l += b << f;
                val = (val + b as u32) >> b;
                val = (val * val + 0x7FFF) >> 15;
                if f <= 0 { break; }
                f -= 1;
            }
            l + (val > 0x8000) as i32
        } else {
            (l - 1) << frac
        }
    }

    #[test]
    fn pulse_cache_matches_pvq_sizes() {
        let md = mode();
        let mut seen = std::collections::HashSet::new();
        for row in 0..5 {
            for band in 0..NB_EBANDS {
                let idx = CACHE_INDEX50[row * NB_EBANDS + band];
                if idx < 0 || !seen.insert(idx) { continue; }
                let n = (((EBANDS[band + 1] - EBANDS[band]) << row) >> 1) as usize;
                let cache = &CACHE_BITS50[idx as usize..];
                let k = cache[0] as usize;
                for j in 1..=k {
                    let v = md.v(n, get_pulses(j as i32) as usize);
                    assert!(v < u32::MAX);
                    assert_eq!(log2_frac(v, BITRES) - 1, cache[j] as i32, "n={} j={}", n, j);
                }
            }
        }
        assert_eq!(seen.len(), 23);
    }

    #[test]
    fn logn_matches() {
        for i in 0..NB_EBANDS { assert_eq!(LOGN[i], log2_frac((EBANDS[i + 1] - EBANDS[i]) as u32, BITRES)); }
    }

    fn xorshift(s: &mut u32) -> u32 {
        *s ^= *s << 13;
        *s ^= *s >> 17;
        *s ^= *s << 5;
        *s
    }

    #[test]
    fn garbage_and_plc_never_panic() {
        let mut s = 0x1234_5678u32;
        for &ch in &[1usize, 2] {
            let mut d = CeltDecoder::new(ch);
            let mut out = vec![0f32; 960 * 2];
            for it in 0..3000 {
                let fs = [120, 240, 480, 960][(xorshift(&mut s) % 4) as usize];
                d.set_end_band([13, 17, 19, 21][(xorshift(&mut s) % 4) as usize]);
                d.set_stream_channels(1 + (xorshift(&mut s) % 2) as usize);
                d.set_start_band(if xorshift(&mut s) % 8 == 0 { 17 } else { 0 });
                let len = (xorshift(&mut s) % 300) as usize;
                let data: Vec<u8> = (0..len).map(|_| xorshift(&mut s) as u8).collect();
                let r = if it % 7 == 3 { d.decode(None, None, &mut out, fs, false) } else { d.decode(Some(&data), None, &mut out, fs, it % 5 == 0) };
                if let Ok(n) = r { assert_eq!(n, fs); }
                for v in &out[..fs * ch] { assert!(v.is_finite()); }
            }
        }
    }
}
