//! WMA Voice (format tag 0x000A, "Windows Media Audio 9 Voice"): a CELP speech codec, mono, 8–22 kHz.
//!
//! Stream layout: every codec packet (block_align bytes; an ASF media object holds one or more) starts with a header
//! (sequence number, whether LSPs are coded per superframe, the count of superframes starting in it, and how many
//! bits of the packet finish the superframe begun in the previous packet). A superframe is 480 samples (optionally
//! fewer, for the stream's end): three frames of 160, each of 1–8 blocks. A frame's type (a VLC through the stream's
//! own tree, from the extra data) picks the excitation: comfort noise or a fixed hardcoded codebook (no pitch), or an
//! adaptive codebook (past excitation at a pitch lag, fractional by interpolation filters; pitch per frame, swept per
//! sample, or per block) plus fixed-codebook pulses (pitch-adaptive windowed pulses, or pulse tracks). LSPs come per
//! frame (independent vector quantizers) or per superframe (the last frame's, plus residual interpolation for the
//! first two); each block's LPCs are interpolated between the previous and this frame's LSPs. The synthesis is
//! followed by the "averaging projection" postfilter: an inverse (zero) filter back to the excitation, pitch-based
//! (Kalman) smoothing, re-synthesis, a Wiener denoiser built from the LPC spectrum (FFT domain), adaptive gain
//! control and an optional DC filter.
//!
//! The decoding follows FFmpeg's (reverse-engineered) decoder closely, down to the float operation order of the
//! filters and the exact layout its transforms leave their outputs in (one slot of which the denoiser reads), so the
//! two decode alike: the excitation and synthesis to the bit, the postfilter to float rounding, except that its
//! denoiser rounds some FFT results to table indices, where now and then a value within rounding of a boundary goes
//! the other way and a frame differs slightly (−40…−60 dB, fading over a few frames). The packet handling
//! (superframes spilling over packet boundaries through a bit cache, the drain of the last one at the end, what an
//! error throws away) is the same too, so the lengths agree; except that a stream's last superframe too large for
//! FFmpeg's cache is decoded from its own bits here (see CACHE_BYTES).
//!
//! The decoder can also run without making audio (`Mode::Parse`): the same parsing and integer state, no synthesis.
//! That counts the exact length and finds a seek's position fast (every superframe's place is known from the start);
//! the synthesis then starts a while before the wanted sample (`Mode::Core`, no postfilter yet) and the postfilter a
//! little later, so the memories have settled by then. (Not to the bit: the postfilter's gain control keeps a few
//! ulps of its start for long, about 100 dB down.)
use super::bits::{Gb, Pb, Vlc};
use super::tab_voice as tab;
use std::f64::consts::PI;

const MAX_LSPS: usize = 16;
const FRAME: usize = 160;
const SFRAME: usize = 480;
const MAX_HIST: usize = 416;
/// The superframe cache FFmpeg's decoder keeps (bytes). A packet's last superframe that doesn't fit is lost there
/// (its 8.0 decodes stale cache bytes in its place, the newer versions nothing); here the cache also holds a whole
/// packet, so that superframe is decoded from its own bits.
const CACHE_BYTES: usize = 256;
/// Zeros before the excitation history (nothing reaches there; a guard).
const FRONT: usize = 32;
/// Samples per superframe (the most one holds).
pub const SUPERFRAME: usize = SFRAME;

/// How long before a seek's wanted sample the synthesis starts (after parsing only up to there), and how long before
/// it the postfilter: (Core, Full) pre-rolls in samples. The synthesis memories (pitch history, LPC filter) and the
/// postfilter's (its own LPC filter, gain control) settle to within float rounding of the continuous decode's.
pub fn preroll(rate: u32) -> (i64, i64) { (10 * rate as i64, rate as i64 / 2) }

const ACB_NONE: u8 = 0;
const ACB_ASYM: u8 = 1;
const ACB_HAMMING: u8 = 2;
const FCB_SILENCE: u8 = 0;
const FCB_HARDCODED: u8 = 1;
const FCB_AW: u8 = 2;
const FCB_EXC: u8 = 3;

/// A frame type: blocks per frame (and log2), adaptive and fixed codebook kinds, how many pulse tracks hold pairs.
#[derive(Clone, Copy)]
struct Desc {
    n_blocks: usize,
    log_n: u32,
    acb: u8,
    fcb: u8,
    dbl: usize,
}

const fn d(n_blocks: usize, log_n: u32, acb: u8, fcb: u8, dbl: usize) -> Desc { Desc { n_blocks, log_n, acb, fcb, dbl } }

static DESCS: [Desc; 17] = [
    d(1, 0, ACB_NONE, FCB_SILENCE, 0),
    d(2, 1, ACB_NONE, FCB_HARDCODED, 0),
    d(2, 1, ACB_ASYM, FCB_AW, 0),
    d(2, 1, ACB_ASYM, FCB_EXC, 2),
    d(2, 1, ACB_ASYM, FCB_EXC, 5),
    d(4, 2, ACB_ASYM, FCB_EXC, 0),
    d(4, 2, ACB_ASYM, FCB_EXC, 2),
    d(4, 2, ACB_ASYM, FCB_EXC, 5),
    d(2, 1, ACB_HAMMING, FCB_EXC, 0),
    d(2, 1, ACB_HAMMING, FCB_EXC, 2),
    d(2, 1, ACB_HAMMING, FCB_EXC, 5),
    d(4, 2, ACB_HAMMING, FCB_EXC, 0),
    d(4, 2, ACB_HAMMING, FCB_EXC, 2),
    d(4, 2, ACB_HAMMING, FCB_EXC, 5),
    d(8, 3, ACB_HAMMING, FCB_EXC, 0),
    d(8, 3, ACB_HAMMING, FCB_EXC, 2),
    d(8, 3, ACB_HAMMING, FCB_EXC, 5),
];

/// Where the first pitch-adaptive window pulse goes, by its 6–8 bit index.
static AW_START: [i32; 94] = [
    -11, -9, -7, -5, -3, -1, 1, 3, 5, 7, 9, 11, 13, 15, 18, 17, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 35,
    37, 39, 41, 43, 45, 47, 49, 51, 53, 55, 57, 59, 61, 63, 65, 67, 69, 71, 73, 75, 77, 79, 81, 83, 85, 87, 89, 91, 93, 95, 97,
    99, 101, 103, 105, 107, 109, 111, 113, 115, 117, 119, 121, 123, 125, 127, 129, 131, 133, 135, 137, 139, 141, 143, 145, 147,
    149, 151, 153, 155, 157, 159,
];

/// Fixed-codebook pulses: positions, signs, which ones don't repeat at the pitch lag.
struct Fixed {
    n: usize,
    x: [i32; 10],
    y: [f32; 10],
    no_repeat_mask: i32,
    pitch_lag: i32,
    pitch_fac: f32,
}

impl Fixed {
    fn push(&mut self, x: i32, y: f32) {
        if self.n < 10 {
            self.x[self.n] = x;
            self.y[self.n] = y;
            self.n += 1;
        }
    }
}

/// How much of the decoding runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Bits and integer state only (and the LSP / gain memories, which are cheap): no audio.
    Parse,
    /// Also the excitation and the synthesis filter (whose memories reach far back), not the postfilter: no audio.
    Core,
    /// Everything.
    Full,
}

/// ceil(log2(x)) as FFmpeg's av_ceil_log2 (0 for 0 and 1).
fn ceil_log2(x: u32) -> u32 { if x <= 1 { 0 } else { 32 - (x - 1).leading_zeros() } }

/// A float to int conversion as x86 does it (truncation; out of range or NaN gives i32::MIN).
fn cvt(v: f32) -> i32 {
    if v.is_finite() && v >= -2147483648.0 && v < 2147483648.0 { v as i32 } else { i32::MIN }
}

/// Σ a[i]·b[i] summed in order in single precision (FFmpeg's ff_scalarproduct_float_c).
#[inline]
fn dot(a: &[f32], b: &[f32], n: usize) -> f32 {
    let mut p = 0f32;
    for i in 0..n { p += a[i] * b[i]; }
    p
}

/// The LPC synthesis filter out[n] = in[n] − Σ c[i−1]·out[n−i] (order ≥ 4, even), with FFmpeg's operation order (four
/// outputs at a time), over buf[o..o+len] with its history before o.
fn lp_synth(buf: &mut [f32], o: usize, c: &[f32], inp: &[f32], len: usize, order: usize) {
    let a = c[0];
    let mut b = c[1];
    let mut cc = c[2];
    b -= c[0] * c[0];
    cc -= c[1] * c[0];
    cc -= c[0] * b;
    let mut old0 = buf[o - 4];
    let mut old1 = buf[o - 3];
    let mut old2 = buf[o - 2];
    let mut old3 = buf[o - 1];
    let mut n = 0;
    while n + 4 <= len {
        let p = o + n;
        let mut out0 = inp[n];
        let mut out1 = inp[n + 1];
        let mut out2 = inp[n + 2];
        let mut out3 = inp[n + 3];
        out0 -= c[2] * old1;
        out1 -= c[2] * old2;
        out2 -= c[2] * old3;
        out0 -= c[1] * old2;
        out1 -= c[1] * old3;
        out0 -= c[0] * old3;
        let val = c[3];
        out0 -= val * old0;
        out1 -= val * old1;
        out2 -= val * old2;
        out3 -= val * old3;
        let mut i = 5;
        while i < order {
            old3 = buf[p - i];
            let val = c[i - 1];
            out0 -= val * old3;
            out1 -= val * old0;
            out2 -= val * old1;
            out3 -= val * old2;
            old2 = buf[p - i - 1];
            let val = c[i];
            out0 -= val * old2;
            out1 -= val * old3;
            out2 -= val * old0;
            out3 -= val * old1;
            std::mem::swap(&mut old0, &mut old2);
            old1 = old3;
            i += 2;
        }
        let (t0, t1, t2) = (out0, out1, out2);
        out3 -= a * t2;
        out2 -= a * t1;
        out1 -= a * t0;
        out3 -= b * t1;
        out2 -= b * t0;
        out3 -= cc * t0;
        buf[p] = out0;
        buf[p + 1] = out1;
        buf[p + 2] = out2;
        buf[p + 3] = out3;
        old0 = out0;
        old1 = out1;
        old2 = out2;
        old3 = out3;
        n += 4;
    }
    while n < len {
        let p = o + n;
        let mut v = inp[n];
        for i in 1..=order { v -= c[i - 1] * buf[p - i]; }
        buf[p] = v;
        n += 1;
    }
}

/// LSPs (cosine domain) to LPCs (FFmpeg's ff_acelp_lspd2lpc).
fn lsp2lpc(lsp: &[f64], lpc: &mut [f32], half: usize) {
    fn poly(lsp: &[f64], step0: usize, f: &mut [f64; 9], half: usize) {
        f[0] = 1.0;
        f[1] = -2.0 * lsp[step0];
        for i in 2..=half {
            let val = -2.0 * lsp[step0 + 2 * i - 2];
            f[i] = val * f[i - 1] + 2.0 * f[i - 2];
            let mut j = i - 1;
            while j > 1 {
                f[j] += f[j - 1] * val + f[j - 2];
                j -= 1;
            }
            f[1] += val;
        }
    }
    let mut pa = [0f64; 9];
    let mut qa = [0f64; 9];
    poly(lsp, 0, &mut pa, half);
    poly(lsp, 1, &mut qa, half);
    let mut k = half;
    while k > 0 {
        k -= 1;
        let paf = pa[k + 1] + pa[k];
        let qaf = qa[k + 1] - qa[k];
        lpc[k] = (0.5 * (paf + qaf)) as f32;
        lpc[2 * half - 1 - k] = (0.5 * (paf - qaf)) as f32;
    }
}

/// FFmpeg's ff_tilt_compensation.
fn tilt_comp(mem: &mut f32, tilt: f32, s: &mut [f32], size: usize) {
    let new_mem = s[size - 1];
    let mut i = size - 1;
    while i > 0 {
        s[i] -= tilt * s[i - 1];
        i -= 1;
    }
    s[0] -= tilt * *mem;
    *mem = new_mem;
}

fn tilt_factor(l: &[f32], n: usize) -> f32 {
    let rh0 = (1.0 + dot(l, l, n) as f64) as f32;
    let rh1 = l[0] + dot(l, &l[1..], n - 1);
    rh1 / rh0
}

/// A pseudo-random offset into the 1000-entry codebook from the frame counter and block (FFmpeg's pRNG).
fn prng(frame_cntr: i32, block_num: usize, block_size: usize) -> usize {
    const DIV: [[u32; 2]; 9] = [
        [8332, 3 * 715827883],
        [4545, 0],
        [3124, 11 * 268435456],
        [2380, 15 * 204522253],
        [1922, 23 * 165191050],
        [1612, 23 * 138547333],
        [1388, 27 * 119304648],
        [1219, 16 * 104755300],
        [1086, 39 * 93368855],
    ];
    let mut x = (block_num as u32).wrapping_mul(1877).wrapping_add(frame_cntr as u32);
    if x >= 0xFFFF { x -= 0xFFFF; }
    let y = (x % 9) as usize;
    let z = x.wrapping_mul(DIV[y][0]).wrapping_add(((x as u64 * DIV[y][1] as u64) >> 32) as u32) as u16;
    z as usize % (1000 - block_size)
}

/// Fractional-delay interpolation in place over one buffer: out[n] = Σ in[n±i]·filter (FFmpeg's ff_acelp_interpolatef).
#[allow(clippy::too_many_arguments)]
fn interpolate(buf: &mut [f32], out: usize, inp: usize, coeffs: &[f32], precision: usize, frac: usize, flen: usize, len: usize) {
    for n in 0..len {
        let mut idx = 0;
        let mut v = 0f32;
        for i in 0..flen {
            v += buf[inp + n + i] * coeffs[idx + frac];
            idx += precision;
            v += buf[inp + n - i - 1] * coeffs[idx - frac];
        }
        buf[out + n] = v;
    }
}

/// The transforms of the denoiser, with the output layout FFmpeg's (av_tx) leave behind. Computed in double
/// precision: the denoiser rounds some of their results to table indices, so the closer to exact, the fewer
/// decisions differ from the reference's.
struct Tx {
    /// e^{−2πik/128}, k < 64 (the 64-point FFT's twiddles are every other one).
    w: [(f64, f64); 64],
    rev: [u8; 64],
    /// The DCT-I and DST-I as 64×64 matrices (scale included), row by row; cos / sin(2π·64m/65) (the leftover slot).
    dct: Vec<f64>,
    dst: Vec<f64>,
    g65: [(f64, f64); 65],
}

impl Tx {
    fn new() -> Tx {
        let mut w = [(0f64, 0f64); 64];
        for k in 0..64 {
            let a = 2.0 * PI * k as f64 / 128.0;
            w[k] = (a.cos(), -a.sin());
        }
        let mut rev = [0u8; 64];
        for i in 0..64u8 { rev[i as usize] = i.reverse_bits() >> 2; }
        let mut dct = vec![0f64; 64 * 64];
        let mut dst = vec![0f64; 64 * 64];
        for k in 0..64 {
            for n in 0..64 {
                dct[k * 64 + n] = match n {
                    0 => 1.0 / 64.0,
                    63 => if k & 1 == 0 { 1.0 / 64.0 } else { -1.0 / 64.0 },
                    _ => 2.0 * (PI * ((n * k) % 126) as f64 / 63.0).cos() / 64.0,
                };
                dst[k * 64 + n] = 2.0 * (2.0 * PI * (((n + 1) * (k + 1)) % 130) as f64 / 130.0).sin() / 64.0;
            }
        }
        let mut g65 = [(0f64, 0f64); 65];
        for m in 0..65 {
            let a = 2.0 * PI * ((64 * m) % 65) as f64 / 65.0;
            g65[m] = (a.cos(), a.sin());
        }
        Tx { w, rev, dct, dst, g65 }
    }

    /// In-place 64-point complex FFT (forward e^{−i}, or inverse e^{+i}), natural order in and out.
    fn fft64(&self, z: &mut [(f64, f64); 64], inverse: bool) {
        for i in 0..64 {
            let j = self.rev[i] as usize;
            if j > i { z.swap(i, j); }
        }
        let mut h = 1;
        while h < 64 {
            let step = 64 / h; // twiddle e^{∓2πik/2h} = w128[k·step]
            for blk in (0..64).step_by(2 * h) {
                for k in 0..h {
                    let (wr, wi0) = self.w[k * step];
                    let wi = if inverse { -wi0 } else { wi0 };
                    let (a, b) = (z[blk + k], z[blk + k + h]);
                    let t = (b.0 * wr - b.1 * wi, b.0 * wi + b.1 * wr);
                    z[blk + k] = (a.0 + t.0, a.1 + t.1);
                    z[blk + k + h] = (a.0 - t.0, a.1 - t.1);
                }
            }
            h *= 2;
        }
    }

    /// Real-to-complex DFT of 128 samples (only the first `nz` may be nonzero): 65 bins, interleaved re/im.
    fn rdft(&self, x: &[f32], nz: usize, out: &mut [f32]) {
        let mut z = [(0f64, 0f64); 64];
        for n in 0..nz.min(128) {
            if n & 1 == 0 { z[n >> 1].0 = x[n] as f64 } else { z[n >> 1].1 = x[n] as f64 }
        }
        self.fft64(&mut z, false);
        out[0] = (z[0].0 + z[0].1) as f32;
        out[1] = 0.0;
        out[128] = (z[0].0 - z[0].1) as f32;
        out[129] = 0.0;
        for k in 1..64 {
            let a = z[k];
            let b = (z[64 - k].0, -z[64 - k].1);
            // X = ½(a + b) − ½i·w^k·(a − b)
            let (er, ei) = (0.5 * (a.0 + b.0), 0.5 * (a.1 + b.1));
            let (dr, di) = (a.0 - b.0, a.1 - b.1);
            let (wr, wi) = self.w[k];
            let (pr, pi) = (wr * dr - wi * di, wr * di + wi * dr);
            out[2 * k] = (er + 0.5 * pi) as f32;
            out[2 * k + 1] = (ei - 0.5 * pr) as f32;
        }
    }

    /// Complex-to-real inverse DFT of 65 bins (unnormalized; the imaginary parts of DC and Nyquist ignored).
    fn irdft(&self, c: &[f32], out: &mut [f32]) {
        let mut z = [(0f64, 0f64); 64];
        let bin = |k: usize| -> (f64, f64) { if k == 0 || k == 64 { (c[2 * k] as f64, 0.0) } else { (c[2 * k] as f64, c[2 * k + 1] as f64) } };
        for k in 0..64 {
            let a = bin(k);
            let b0 = bin(64 - k);
            let b = (b0.0, -b0.1);
            let (sr, si) = (a.0 + b.0, a.1 + b.1);
            let (dr, di) = (a.0 - b.0, a.1 - b.1);
            // + i·conj(w^k)·(a − b)
            let (wr, wi) = (self.w[k].0, -self.w[k].1);
            let (pr, pi) = (wr * dr - wi * di, wr * di + wi * dr);
            z[k] = (sr - pi, si + pr);
        }
        self.fft64(&mut z, true);
        for n in 0..64 {
            out[2 * n] = z[n].0 as f32;
            out[2 * n + 1] = z[n].1 as f32;
        }
    }

    /// A 64×64 matrix times a vector.
    fn mat(m: &[f64], x: &[f64; 64], out: &mut [f32]) {
        for (k, row) in m.chunks_exact(64).enumerate() {
            let mut acc = [0f64; 4];
            for (r, v) in row.chunks_exact(4).zip(x.chunks_exact(4)) {
                for i in 0..4 { acc[i] += r[i] * v[i]; }
            }
            out[k] = ((acc[0] + acc[1]) + (acc[2] + acc[3])) as f32;
        }
    }

    /// DCT-I of 64 points scaled by 1/64.
    fn dct1(&self, x: &[f32], out: &mut [f32]) {
        let mut xd = [0f64; 64];
        for n in 0..64 { xd[n] = x[n] as f64; }
        Self::mat(&self.dct, &xd, out);
    }

    /// DST-I of 64 points scaled by 1/64 into out[0..64], and in out[64] what av_tx leaves there: the imaginary
    /// part of the top bin of its 65-point complex FFT stage (unscaled).
    fn dst1(&self, x: &[f32], out: &mut [f32]) {
        let mut xd = [0f64; 64];
        for n in 0..64 { xd[n] = x[n] as f64; }
        Self::mat(&self.dst, &xd, out);
        // the 130-point input t: 0, −x[0..64], 0, x[63..0]; its complex pairs z[m] = t[2m] + i·t[2m+1]
        let t = |i: usize| -> f64 { if i == 0 || i == 65 { 0.0 } else if i < 65 { -xd[i - 1] } else { xd[129 - i] } };
        let mut g = 0f64;
        for m in 0..65 {
            let (c, sn) = self.g65[m];
            g += t(2 * m + 1) * c - t(2 * m) * sn;
        }
        out[64] = g as f32;
    }
}

pub struct WmaVoice {
    block_align: usize,
    vlc: Vlc,
    vbm_tree: [i8; 25],
    spillover_bitsize: u32,
    history: usize,
    do_apf: bool,
    denoise_strength: usize,
    denoise_tilt_corr: bool,
    dc_level: u32,
    lsps: usize,
    lsp_q_mode: bool,
    lsp_def_mode: usize,
    min_pitch: i32,
    max_pitch: i32,
    pitch_nbits: u32,
    block_pitch_nbits: u32,
    block_pitch_range: i32,
    block_delta_pitch_nbits: u32,
    block_delta_pitch_hrange: i32,
    conv: [i32; 4],
    // packet state
    spillover_nbits: i64,
    has_residual_lsps: bool,
    skip_bits_next: usize,
    cache: Vec<u8>,
    cache_bits: usize,
    pb_pos: usize,
    nb_superframes: i32,
    // frame state
    prev_lsps: [f64; MAX_LSPS],
    last_pitch_val: i32,
    last_acb_type: u8,
    pitch_diff_sh16: i32,
    silence_gain: f32,
    aw_idx_is_ext: bool,
    aw_pulse_range: i32,
    aw_n_pulses: [i32; 2],
    aw_first_pulse_off: [i32; 2],
    aw_next_pulse_off_cache: i32,
    frame_cntr: i32,
    gain_pred_err: [f32; 6],
    excitation_history: [f32; MAX_HIST],
    synth_history: [f32; MAX_LSPS],
    // postfilter
    tx: Tx,
    sin: [f32; 511],
    cos: [f32; 511],
    postfilter_agc: f32,
    dcf_mem: [f32; 2],
    zero_exc_pf: Vec<f32>,
    denoise_cache: [f32; FRAME],
    denoise_cache_size: usize,
    denoise_coeffs: [f32; 0x82],
    synth_out: [f32; 0x80 + MAX_LSPS],
    // scratch
    exc: Vec<f32>,
    synth: Vec<f32>,
    samples: Vec<f32>,
    /// What runs now.
    pub mode: Mode,
    /// From Parse, the synthesis (Core) starts with the first superframe at or after this output position, and the
    /// full decoding with the first at or after `full_from`.
    pub core_from: i64,
    pub full_from: i64,
    /// The output position of the next sample (samples output since the start, those not made in Parse included).
    pub pos: i64,
}

type R<T> = Result<T, ()>;

impl WmaVoice {
    pub fn new(rate: u32, block_align: usize, extra: &[u8]) -> Result<WmaVoice, String> {
        if extra.len() < 29 { return Err("WMA Voice: bad extra data".into()); }
        if block_align == 0 || block_align > 1 << 22 { return Err("WMA Voice: bad block align".into()); }
        let flags = u32::from_le_bytes([extra[18], extra[19], extra[20], extra[21]]);
        let denoise_strength = ((flags >> 2) & 0xF) as usize;
        if denoise_strength >= 12 { return Err("WMA Voice: bad denoise strength".into()); }
        let lsps = if flags & 0x1000 != 0 { 16 } else { 10 };
        // the VBM tree: 17 × 3 bits, which VLC codes the frame types use
        let mut vbm_tree = [-1i8; 25];
        let mut g = Gb::new(&extra[22..], (extra.len() - 22) * 8);
        let mut cntr = [0usize; 8];
        for n in 0..17 {
            let res = g.get(3) as usize;
            if cntr[res] > 3 { return Err("WMA Voice: bad VBM tree".into()); }
            vbm_tree[res * 3 + cntr[res]] = n as i8;
            cntr[res] += 1;
        }
        if rate == 0 || rate >= (i32::MAX / (256 * 37)) as u32 { return Err("WMA Voice: bad sample rate".into()); }
        let r = rate as i32;
        let min_pitch = ((r << 8) / 400 + 50) >> 8;
        let max_pitch = ((r << 8) * 37 / 2000 + 50) >> 8;
        let pitch_range = max_pitch - min_pitch;
        if pitch_range <= 0 { return Err("WMA Voice: bad pitch range".into()); }
        let history = (max_pitch + 8) as usize;
        if min_pitch < 1 || history > MAX_HIST { return Err(format!("WMA Voice: unsupported sample rate {rate}")); }
        let conv = [min_pitch, (pitch_range * 25) >> 6, (pitch_range * 44) >> 6, max_pitch - 1];
        let hrange = (pitch_range >> 3) & !0xF;
        if hrange <= 0 { return Err("WMA Voice: bad delta pitch range".into()); }
        let block_pitch_range = conv[2] + conv[3] + 1 + 2 * (conv[1] - 2 * min_pitch);
        if block_pitch_range <= 0 { return Err("WMA Voice: bad block pitch range".into()); }
        const BITS: [i8; 22] = [2, 2, 2, 4, 4, 4, 6, 6, 6, 8, 8, 8, 10, 10, 10, 12, 12, 12, 14, 14, 14, 14];
        let syms: Vec<i32> = (0..22).collect();
        // the postfilter's phase tables: a 256-point sine window spread over [−π, π]
        let mut cos = [0f32; 511];
        let mut sin = [0f32; 511];
        for i in 0..256 { cos[i] = ((((i as f64 + 0.5) * (PI / 512.0)) as f32) as f64).sin() as f32; }
        sin[255..511].copy_from_slice(&cos[..256]);
        for n in 0..255 {
            sin[n] = -sin[510 - n];
            cos[510 - n] = cos[n];
        }
        let mut v = WmaVoice {
            block_align,
            vlc: Vlc::from_lengths(&BITS, &syms, 6),
            vbm_tree,
            spillover_bitsize: 3 + ceil_log2(block_align as u32),
            history,
            do_apf: flags & 1 != 0,
            denoise_strength,
            denoise_tilt_corr: flags & 0x40 != 0,
            dc_level: (flags >> 7) & 0xF,
            lsps,
            lsp_q_mode: flags & 0x2000 != 0,
            lsp_def_mode: (flags & 0x4000 != 0) as usize,
            min_pitch,
            max_pitch,
            pitch_nbits: ceil_log2(pitch_range as u32),
            block_pitch_nbits: ceil_log2(block_pitch_range as u32),
            block_pitch_range,
            block_delta_pitch_nbits: 1 + ceil_log2(hrange as u32),
            block_delta_pitch_hrange: hrange,
            conv,
            spillover_nbits: 0,
            has_residual_lsps: false,
            skip_bits_next: 0,
            cache: vec![0; CACHE_BYTES.max(block_align) + 16],
            cache_bits: 0,
            pb_pos: 0,
            nb_superframes: 0,
            prev_lsps: [0.0; MAX_LSPS],
            last_pitch_val: 40,
            last_acb_type: ACB_NONE,
            pitch_diff_sh16: 0,
            silence_gain: 0.0,
            aw_idx_is_ext: false,
            aw_pulse_range: 0,
            aw_n_pulses: [0; 2],
            aw_first_pulse_off: [0; 2],
            aw_next_pulse_off_cache: 0,
            frame_cntr: 0,
            gain_pred_err: [0.0; 6],
            excitation_history: [0.0; MAX_HIST],
            synth_history: [0.0; MAX_LSPS],
            tx: Tx::new(),
            sin,
            cos,
            postfilter_agc: 0.0,
            dcf_mem: [0.0; 2],
            zero_exc_pf: vec![0.0; MAX_HIST + SFRAME],
            denoise_cache: [0.0; FRAME],
            denoise_cache_size: 0,
            denoise_coeffs: [0.0; 0x82],
            synth_out: [0.0; 0x80 + MAX_LSPS],
            exc: vec![0.0; FRONT + MAX_HIST + SFRAME + 32],
            synth: vec![0.0; MAX_LSPS + SFRAME],
            samples: vec![0.0; SFRAME],
            mode: Mode::Full,
            core_from: 0,
            full_from: 0,
            pos: 0,
        };
        v.reset_lsps();
        Ok(v)
    }

    fn reset_lsps(&mut self) {
        for n in 0..self.lsps { self.prev_lsps[n] = PI * (n as f64 + 1.0) / (self.lsps as f64 + 1.0); }
    }

    /// FFmpeg's wmavoice_flush (an unreadable superframe resets the memories).
    fn flush_state(&mut self) {
        self.postfilter_agc = 0.0;
        self.cache_bits = 0;
        self.skip_bits_next = 0;
        self.reset_lsps();
        self.excitation_history = [0.0; MAX_HIST];
        self.synth_history = [0.0; MAX_LSPS];
        self.gain_pred_err = [0.0; 6];
        if self.do_apf {
            self.synth_out[..MAX_LSPS].fill(0.0);
            self.dcf_mem = [0.0; 2];
            self.zero_exc_pf[..self.history].fill(0.0);
            self.denoise_cache = [0.0; FRAME];
        }
    }

    /// The synthesis memories, cleared for a start after parsing only (they settle over the pre-roll).
    fn clear_synthesis(&mut self) {
        self.excitation_history = [0.0; MAX_HIST];
        self.synth_history = [0.0; MAX_LSPS];
        self.postfilter_agc = 0.0;
        self.dcf_mem = [0.0; 2];
        self.zero_exc_pf.fill(0.0);
        self.denoise_cache = [0.0; FRAME];
        self.denoise_cache_size = 0;
        self.synth_out = [0.0; 0x80 + MAX_LSPS];
    }

    // ---------------------------------------------------------------------------------------------------------
    // LSPs
    // ---------------------------------------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn dequant(lsps: &mut [f64], num: usize, values: &[u16], sizes: &[u16], stages: usize, table: &[u8], mul: &[f64], base: &[f64]) {
        lsps[..num].fill(0.0);
        let mut toff = 0usize;
        for n in 0..stages {
            let t = &table[toff + values[n] as usize * num..];
            let (b, m) = (base[n], mul[n]);
            for k in 0..num { lsps[k] += b + m * t[k] as f64; }
            toff += sizes[n] as usize * num;
        }
    }

    fn lsp10i(g: &mut Gb, lsps: &mut [f64]) {
        const SIZES: [u16; 4] = [256, 64, 32, 32];
        const MUL: [f64; 4] = [5.2187144800e-3, 1.4626986422e-3, 9.6179549166e-4, 1.1325736225e-3];
        let base = [PI * -2.15522e-1, PI * -6.1646e-2, PI * -3.3486e-2, PI * -5.7408e-2];
        let v = [g.get(8) as u16, g.get(6) as u16, g.get(5) as u16, g.get(5) as u16];
        Self::dequant(lsps, 10, &v, &SIZES, 4, &tab::DQ_LSP10I, &MUL, &base);
    }

    fn lsp10r(g: &mut Gb, i_lsps: &mut [f64], old: &[f64], a1: &mut [f64], a2: &mut [f64], q_mode: bool) {
        const SIZES: [u16; 3] = [128, 64, 64];
        const MUL: [f64; 3] = [2.5807601174e-3, 1.2354460219e-3, 1.1763821673e-3];
        let base = [PI * -1.07448e-1, PI * -5.2706e-2, PI * -5.1634e-2];
        let ipol: &[f32] = if q_mode { &tab::LSP10_INTERCOEFF_B } else { &tab::LSP10_INTERCOEFF_A };
        Self::lsp10i(g, i_lsps);
        let interpol = g.get(5) as usize;
        let v = [g.get(7) as u16, g.get(6) as u16, g.get(6) as u16];
        for n in 0..10 {
            let delta = old[n] - i_lsps[n];
            a1[n] = ipol[interpol * 20 + n] as f64 * delta + i_lsps[n];
            a1[10 + n] = ipol[interpol * 20 + 10 + n] as f64 * delta + i_lsps[n];
        }
        Self::dequant(a2, 20, &v, &SIZES, 3, &tab::DQ_LSP10R, &MUL, &base);
    }

    fn lsp16i(g: &mut Gb, lsps: &mut [f64]) {
        const SIZES: [u16; 5] = [256, 64, 128, 64, 128];
        const MUL: [f64; 5] = [3.3439586280e-3, 6.9908173703e-4, 3.3216608306e-3, 1.0334960326e-3, 3.1899104283e-3];
        let base = [PI * -1.27576e-1, PI * -2.4292e-2, PI * -1.28094e-1, PI * -3.2128e-2, PI * -1.29816e-1];
        let v = [g.get(8) as u16, g.get(6) as u16, g.get(7) as u16, g.get(6) as u16, g.get(7) as u16];
        Self::dequant(lsps, 5, &v, &SIZES, 2, &tab::DQ_LSP16I1, &MUL, &base);
        Self::dequant(&mut lsps[5..], 5, &v[2..], &SIZES[2..], 2, &tab::DQ_LSP16I2, &MUL[2..], &base[2..]);
        Self::dequant(&mut lsps[10..], 6, &v[4..], &SIZES[4..], 1, &tab::DQ_LSP16I3, &MUL[4..], &base[4..]);
    }

    fn lsp16r(g: &mut Gb, i_lsps: &mut [f64], old: &[f64], a1: &mut [f64], a2: &mut [f64], q_mode: bool) {
        const SIZES: [u16; 3] = [128, 128, 128];
        const MUL: [f64; 3] = [1.2232979501e-3, 1.4062241527e-3, 1.6114744851e-3];
        let base = [PI * -5.5830e-2, PI * -5.2908e-2, PI * -5.4776e-2];
        let ipol: &[f32] = if q_mode { &tab::LSP16_INTERCOEFF_B } else { &tab::LSP16_INTERCOEFF_A };
        Self::lsp16i(g, i_lsps);
        let interpol = g.get(5) as usize;
        let v = [g.get(7) as u16, g.get(7) as u16, g.get(7) as u16];
        for n in 0..16 {
            let delta = old[n] - i_lsps[n];
            a1[n] = ipol[interpol * 32 + n] as f64 * delta + i_lsps[n];
            a1[16 + n] = ipol[interpol * 32 + 16 + n] as f64 * delta + i_lsps[n];
        }
        Self::dequant(a2, 10, &v, &SIZES, 1, &tab::DQ_LSP16R1, &MUL, &base);
        Self::dequant(&mut a2[10..], 10, &v[1..], &SIZES[1..], 1, &tab::DQ_LSP16R2, &MUL[1..], &base[1..]);
        Self::dequant(&mut a2[20..], 12, &v[2..], &SIZES[2..], 1, &tab::DQ_LSP16R3, &MUL[2..], &base[2..]);
    }

    /// Minimum first value, maximum last, minimum spacing, then order (FFmpeg's stabilize_lsps).
    fn stabilize(l: &mut [f64], num: usize) {
        l[0] = l[0].max(0.0015 * PI);
        for n in 1..num { l[n] = l[n].max(l[n - 1] + 0.0125 * PI); }
        l[num - 1] = l[num - 1].min(0.9985 * PI);
        for n in 1..num {
            if l[n] < l[n - 1] {
                for m in 1..num {
                    let tmp = l[m];
                    let mut k = m as isize - 1;
                    while k >= 0 {
                        if l[k as usize] <= tmp { break; }
                        l[k as usize + 1] = l[k as usize];
                        k -= 1;
                    }
                    l[(k + 1) as usize] = tmp;
                }
                break;
            }
        }
    }

    // ---------------------------------------------------------------------------------------------------------
    // Pitch-adaptive window pulses
    // ---------------------------------------------------------------------------------------------------------

    fn aw_parse_coords(&mut self, g: &mut Gb, pitch: &[i32; 8]) -> R<()> {
        self.aw_idx_is_ext = false;
        let mut bits = g.get(6) as usize;
        if bits >= 54 {
            self.aw_idx_is_ext = true;
            bits += (bits - 54) * 3 + g.get(2) as usize;
        }
        if pitch[0] < 1 || pitch[1] < 1 { return Err(()); }
        let range = if pitch[0].min(pitch[1]) > 32 { 24 } else { 16 };
        self.aw_pulse_range = range;
        let start = AW_START[bits.min(93)];
        let mut offset = start;
        while offset < 0 { offset += pitch[0]; }
        self.aw_n_pulses[0] = (pitch[0] - 1 + 80 - offset) / pitch[0];
        self.aw_first_pulse_off[0] = offset - range / 2;
        offset += self.aw_n_pulses[0] * pitch[0];
        self.aw_n_pulses[1] = (pitch[1] - 1 + 160 - offset) / pitch[1];
        self.aw_first_pulse_off[1] = offset - (160 + range) / 2;
        if start < 80 {
            while self.aw_first_pulse_off[1] - pitch[1] + range > 0 { self.aw_first_pulse_off[1] -= pitch[1]; }
            if start < 0 {
                while self.aw_first_pulse_off[0] - pitch[0] + range > 0 { self.aw_first_pulse_off[0] -= pitch[0]; }
            }
        }
        Ok(())
    }

    /// The second set of pulses; Err where FFmpeg conceals the block (no free position).
    fn aw_pulse_set2(&mut self, g: &mut Gb, b: usize, fcb: &mut Fixed) -> R<()> {
        let lag = fcb.pitch_lag;
        if lag < 1 { return Err(()); }
        let np = self.aw_n_pulses;
        let mut pulse_off = self.aw_first_pulse_off[b];
        if np[b] > 0 {
            while pulse_off + self.aw_pulse_range < 1 { pulse_off += lag; }
        }
        let range = if np[0] > 0 {
            if b == 0 {
                32
            } else {
                if np[b] > 0 { pulse_off = self.aw_next_pulse_off_cache; }
                8
            }
        } else {
            16
        };
        let mut pulse_start = if np[b] > 0 { pulse_off - range / 2 } else { 0 };
        // 80 positions as bits (the most significant first), two words of padding each side
        let mut mask = [0u16, 0, 0xFFFF, 0xFFFF, 0xFFFF, 0xFFFF, 0xFFFF, 0, 0];
        if np[b] > 0 {
            let mut idx = pulse_off;
            while idx < 80 {
                let mut excl = self.aw_pulse_range;
                let mut p = (idx >> 4) + 2;
                let first_sh = 16 - (idx & 15);
                if !(0..9).contains(&p) { return Err(()); }
                mask[p as usize] &= (0xFFFFu32 << first_sh) as u16;
                p += 1;
                excl -= first_sh;
                if excl >= 16 {
                    if p > 7 { return Err(()); }
                    mask[p as usize] = 0;
                    p += 1;
                    mask[p as usize] &= (0xFFFFu32 >> (excl - 16)) as u16;
                } else {
                    if p > 8 { return Err(()); }
                    mask[p as usize] &= (0xFFFFu32 >> excl) as u16;
                }
                idx += lag;
            }
        }
        let aidx = g.get(if np[0] > 0 { 5 - 2 * b as u32 } else { 4 }) as i32;
        let mut n = 0;
        let mut start_off = 0;
        let mut guard = 0;
        while n <= aidx {
            guard += 1;
            if guard > 4096 { return Err(()); }
            let mut idx = pulse_start;
            while idx < 0 { idx += lag; }
            if idx >= 80 {
                let Some(k) = (0..5).find(|&k| mask[2 + k] != 0) else { return Err(()) };
                idx = (k as i32 * 16 + 15) - (15 - mask[2 + k].leading_zeros() as i32);
            }
            let w = 2 + (idx >> 4) as usize;
            let bit = 0x8000u16 >> (idx & 15);
            if mask[w] & bit != 0 {
                mask[w] &= !bit;
                n += 1;
                start_off = idx;
            }
            pulse_start += 1;
        }
        let sign = if g.bit() { -1.0 } else { 1.0 };
        fcb.push(start_off, sign);
        let r = (80 - start_off) % lag;
        self.aw_next_pulse_off_cache = if r != 0 { lag - r } else { 0 };
        Ok(())
    }

    fn aw_pulse_set1(&mut self, g: &mut Gb, b: usize, fcb: &mut Fixed) {
        let mut val = g.get(12 - 2 * (self.aw_idx_is_ext && b == 0) as u32) as i32;
        if self.aw_n_pulses[b] > 0 {
            let (n_pulses, v_mask, i_mask, sh) = if self.aw_pulse_range == 24 { (3, 8, 7, 4) } else { (4, 4, 3, 3) };
            for n in (0..n_pulses).rev() {
                let y = if val & v_mask != 0 { -1.0 } else { 1.0 };
                let mut x = (val & i_mask) * n_pulses + n + self.aw_first_pulse_off[b];
                if fcb.pitch_lag > 0 {
                    while x < 0 { x += fcb.pitch_lag; }
                }
                if (0..80).contains(&x) { fcb.push(x, y); }
                val >>= sh;
            }
        } else {
            let num2 = (val & 0x1FF) >> 1;
            let (delta, idx) = if num2 < 79 {
                (1, num2 + 1)
            } else if num2 < 2 * 78 {
                (3, num2 + 1 - 77)
            } else if num2 < 3 * 77 {
                (5, num2 + 1 - 2 * 76)
            } else {
                (7, num2 + 1 - 3 * 75)
            };
            let v = if val & 0x200 != 0 { -1.0 } else { 1.0 };
            if fcb.n + 2 <= 10 {
                fcb.no_repeat_mask |= 3 << fcb.n;
                fcb.push(idx - delta, v);
                fcb.push(idx, if val & 1 != 0 { -v } else { v });
            }
        }
    }

    // ---------------------------------------------------------------------------------------------------------
    // Blocks and frames
    // ---------------------------------------------------------------------------------------------------------

    /// The excitation of a block without adaptive codebook: comfort noise or the hardcoded codebook.
    fn block_hardcoded(&mut self, g: &mut Gb, b: usize, size: usize, desc: &Desc, exc: &mut [f32], eo: usize) {
        let (r_idx, gain) = if desc.fcb == FCB_SILENCE {
            (prng(self.frame_cntr, b, size), self.silence_gain)
        } else {
            let r = g.get(8) as usize;
            (r, tab::GAIN_UNIVERSAL[g.get(6) as usize])
        };
        self.gain_pred_err = [0.0; 6];
        if self.mode != Mode::Parse {
            for n in 0..size { exc[eo + n] = tab::STD_CODEBOOK[(r_idx + n).min(999)] * gain; }
        }
    }

    /// The excitation of a block with adaptive (pitch) and fixed (pulse) codebooks.
    #[allow(clippy::too_many_arguments)]
    fn block_fcb_acb(&mut self, g: &mut Gb, b: usize, size: usize, pitch_sh2: i32, desc: &Desc, exc: &mut [f32], eo: usize) {
        const GAIN_COEFF: [f32; 6] = [0.8169f64 as f32, -0.06545f64 as f32, 0.1726f64 as f32, 0.0185f64 as f32, -0.0359f64 as f32, 0.0458f64 as f32];
        let full = self.mode != Mode::Parse;
        let mut pulses = [0f32; FRAME / 2];
        let mut fcb = Fixed { n: 0, x: [0; 10], y: [0.0; 10], no_repeat_mask: 0, pitch_lag: pitch_sh2 >> 2, pitch_fac: 1.0 };
        if desc.fcb == FCB_AW {
            self.aw_pulse_set1(g, b, &mut fcb);
            if self.aw_pulse_set2(g, b, &mut fcb).is_err() {
                // concealed with comfort noise; the bits it would have used are skipped
                if full {
                    let r_idx = prng(self.frame_cntr, b, size);
                    for n in 0..size { exc[eo + n] = tab::STD_CODEBOOK[(r_idx + n).min(999)] * self.silence_gain; }
                }
                g.skip(8);
                return;
            }
        } else {
            let offset_nbits = 5 - desc.log_n;
            fcb.no_repeat_mask = -1;
            for n in 0..5 {
                let sign = if g.bit() { 1.0 } else { -1.0 };
                let pos1 = g.get(offset_nbits) as i32;
                fcb.push(n + 5 * pos1, sign);
                if (n as usize) < desc.dbl {
                    let pos2 = g.get(offset_nbits) as i32;
                    fcb.push(n + 5 * pos2, if pos1 < pos2 { -sign } else { sign });
                }
            }
        }
        if full && fcb.pitch_lag > 0 {
            for i in 0..fcb.n {
                let mut x = fcb.x[i];
                let repeats = (fcb.no_repeat_mask >> i) & 1 == 0;
                let mut y = fcb.y[i];
                if !(0..size as i32).contains(&x) { continue; }
                loop {
                    pulses[x as usize] += y;
                    y *= fcb.pitch_fac;
                    x += fcb.pitch_lag;
                    if !(x < size as i32 && repeats) { break; }
                }
            }
        }
        // gains: the fixed one predicted from the past (in the log domain), the adaptive one from the same index
        let idx = g.get(7) as usize;
        let fcb_gain = ((dot(&self.gain_pred_err, &GAIN_COEFF, 6) as f64 - 5.2409161640 + tab::GAIN_CODEBOOK_FCB[idx] as f64) as f32).exp();
        let acb_gain = tab::GAIN_CODEBOOK_ACB[idx];
        let pred_err = tab::GAIN_CODEBOOK_FCB[idx].clamp(-2.9957322736f64 as f32, 1.6094379124f64 as f32);
        let gw = (8 >> desc.log_n) as usize;
        if gw < 6 { self.gain_pred_err.copy_within(0..6 - gw, gw); }
        for n in 0..gw.min(6) { self.gain_pred_err[n] = pred_err; }
        if !full { return; }
        let max_lag = self.max_pitch - 1;
        if desc.acb == ACB_ASYM {
            let mut n = 0usize;
            while n < size {
                let abs_idx = (b * size + n) as i32;
                let pitch_sh16 = (self.last_pitch_val << 16).wrapping_add(self.pitch_diff_sh16.wrapping_mul(abs_idx));
                let pitch = (pitch_sh16.wrapping_add(0x6FFF) >> 16).clamp(self.min_pitch.max(10), max_lag);
                let idx_sh16 = ((pitch << 16).wrapping_sub(pitch_sh16)).wrapping_mul(8).wrapping_add(0x58000);
                let frac = (idx_sh16 >> 16).clamp(0, 16) as usize;
                let len = if self.pitch_diff_sh16 != 0 {
                    let next = if self.pitch_diff_sh16 > 0 { idx_sh16 & !0xFFFF } else { idx_sh16.wrapping_add(0x10000) & !0xFFFF };
                    (idx_sh16.wrapping_sub(next) / self.pitch_diff_sh16 / 8).clamp(1, (size - n) as i32) as usize
                } else {
                    size
                };
                interpolate(exc, eo + n, eo + n - pitch as usize, &tab::IPOL1_COEFFS, 17, frac, 9, len);
                n += len;
            }
        } else {
            let block_pitch = ((pitch_sh2 >> 2).clamp(self.min_pitch.max(10), max_lag)) as usize;
            let frac = (pitch_sh2 & 3) as usize;
            if frac != 0 {
                interpolate(exc, eo, eo - block_pitch, &tab::IPOL2_COEFFS, 4, frac, 8, size);
            } else {
                for i in 0..size { exc[eo + i] = exc[eo + i - block_pitch]; }
            }
        }
        for i in 0..size { exc[eo + i] = acb_gain * exc[eo + i] + fcb_gain * pulses[i]; }
    }

    #[allow(clippy::too_many_arguments)]
    fn block(&mut self, g: &mut Gb, b: usize, size: usize, pitch_sh2: i32, lsps: &[f64], prev: &[f64], desc: &Desc, exc: &mut [f32], eo: usize, synth: &mut [f32], so: usize) {
        if desc.acb == ACB_NONE {
            self.block_hardcoded(g, b, size, desc, exc, eo);
        } else {
            self.block_fcb_acb(g, b, size, pitch_sh2, desc, exc, eo);
        }
        if self.mode == Mode::Parse { return; }
        let fac = ((b as f64 + 0.5) / desc.n_blocks as f64) as f32 as f64;
        let mut il = [0f64; MAX_LSPS];
        for n in 0..self.lsps { il[n] = (prev[n] + fac * (lsps[n] - prev[n])).cos(); }
        let mut lpcs = [0f32; MAX_LSPS];
        lsp2lpc(&il, &mut lpcs, self.lsps >> 1);
        let mut inp = [0f32; FRAME];
        inp[..size].copy_from_slice(&exc[eo..eo + size]);
        lp_synth(synth, so, &lpcs, &inp, size, self.lsps);
    }

    /// One frame of 160 samples into `samples`.
    #[allow(clippy::too_many_arguments)]
    fn frame(&mut self, g: &mut Gb, fi: usize, samples: &mut [f32], lsps: &[f64], prev: &[f64], exc: &mut [f32], eo: usize, synth: &mut [f32], so: usize) -> R<()> {
        let sym = self.vlc.read(g);
        let bd = if (0..25).contains(&sym) { self.vbm_tree[sym as usize] } else { -1 };
        if bd < 0 { return Err(()); }
        let desc = DESCS[bd as usize];
        let block_n = FRAME / desc.n_blocks;
        let mut pitch = [i32::MAX; 8];
        let mut cur_pitch_val = 0;
        let mut last_block_pitch = 0;
        if desc.acb == ACB_ASYM {
            // a pitch per frame (its last sample's), swept from the previous frame's
            let n_blocks_x2 = (desc.n_blocks << 1) as i32;
            let log_n_blocks_x2 = desc.log_n + 1;
            cur_pitch_val = (self.min_pitch + g.get(self.pitch_nbits) as i32).min(self.max_pitch - 1);
            if self.last_acb_type == ACB_NONE || 20 * (cur_pitch_val - self.last_pitch_val).abs() > cur_pitch_val + self.last_pitch_val {
                self.last_pitch_val = cur_pitch_val;
            }
            for n in 0..desc.n_blocks {
                let fac = n as i32 * 2 + 1;
                pitch[n] = (fac * cur_pitch_val + (n_blocks_x2 - fac) * self.last_pitch_val + desc.n_blocks as i32) >> log_n_blocks_x2;
            }
            self.pitch_diff_sh16 = (cur_pitch_val - self.last_pitch_val) * (1 << 16) / FRAME as i32;
        }
        match desc.fcb {
            FCB_SILENCE => self.silence_gain = tab::GAIN_SILENCE[g.get(8) as usize],
            FCB_AW => self.aw_parse_coords(g, &pitch)?,
            _ => {}
        }
        for n in 0..desc.n_blocks {
            let bl_pitch_sh2 = match desc.acb {
                ACB_HAMMING => {
                    // a pitch per block: the first absolute, the others as deltas; semi-logarithmic scale
                    let c = self.conv;
                    let t1 = (c[1] - c[0]) << 2;
                    let t2 = (c[2] - c[1]) << 1;
                    let t3 = c[3] - c[2] + 1;
                    let mut bp = if n == 0 {
                        g.get(self.block_pitch_nbits) as i32
                    } else {
                        last_block_pitch - self.block_delta_pitch_hrange + g.get(self.block_delta_pitch_nbits) as i32
                    };
                    last_block_pitch = bp.clamp(self.block_delta_pitch_hrange, (self.block_pitch_range - self.block_delta_pitch_hrange).max(self.block_delta_pitch_hrange));
                    let sh2 = if bp < t1 {
                        (c[0] << 2) + bp
                    } else {
                        bp -= t1;
                        if bp < t2 {
                            (c[1] << 2) + (bp << 1)
                        } else {
                            bp -= t2;
                            if bp < t3 { (c[2] + bp) << 2 } else { c[3] << 2 }
                        }
                    };
                    pitch[n] = sh2 >> 2;
                    sh2
                }
                ACB_ASYM => pitch[n] << 2,
                _ => 0,
            };
            self.block(g, n, block_n, bl_pitch_sh2, lsps, prev, &desc, exc, eo + n * block_n, synth, so + n * block_n);
        }
        if self.do_apf {
            if desc.fcb >= FCB_AW && pitch[0] == i32::MAX { return Err(()); }
            if self.mode == Mode::Full {
                let half = self.lsps >> 1;
                let mut il = [0f64; MAX_LSPS];
                let mut lpcs = [0f32; MAX_LSPS];
                for n in 0..self.lsps { il[n] = (0.5 * (prev[n] + lsps[n])).cos(); }
                lsp2lpc(&il, &mut lpcs, half);
                let zo = self.history + FRAME * fi;
                self.postfilter(synth, so, &mut samples[..80], &lpcs, zo, desc.fcb, pitch[0]);
                for n in 0..self.lsps { il[n] = lsps[n].cos(); }
                lsp2lpc(&il, &mut lpcs, half);
                self.postfilter(synth, so + 80, &mut samples[80..160], &lpcs, zo + 80, desc.fcb, pitch[0]);
            }
        } else if self.mode == Mode::Full {
            samples[..FRAME].copy_from_slice(&synth[so..so + FRAME]);
        }
        self.frame_cntr += 1;
        if self.frame_cntr >= 0xFFFF { self.frame_cntr -= 0xFFFF; }
        self.last_acb_type = desc.acb;
        self.last_pitch_val = match desc.acb {
            ACB_NONE => 0,
            ACB_ASYM => cur_pitch_val,
            _ => pitch[desc.n_blocks - 1],
        };
        Ok(())
    }

    // ---------------------------------------------------------------------------------------------------------
    // Postfilter
    // ---------------------------------------------------------------------------------------------------------

    /// The best match of the excitation `in` against its own past near the pitch lag, blended in: true when made.
    fn kalman(&self, pitch: i32, zo: usize, out: &mut [f32; 80]) -> bool {
        let size = 80;
        let z = &self.zero_exc_pf;
        let lo = self.min_pitch.max(pitch.saturating_sub(3)).clamp(1, zo as i32);
        let hi = self.max_pitch.min(pitch.saturating_add(3)).clamp(1, zo as i32);
        let inp = &z[zo..zo + size];
        let mut optimal = 0f32;
        let mut best = None;
        let mut k = lo;
        loop {
            let d = dot(inp, &z[zo - k as usize..], size);
            if d > optimal {
                optimal = d;
                best = Some(k as usize);
            }
            k += 1;
            if k > hi { break; }
        }
        if optimal <= 0.0 { return false; }
        let Some(bk) = best else { return false };
        let bp = &z[zo - bk..zo - bk + size];
        let d = dot(bp, bp, size);
        if d <= 0.0 { return false; }
        let f = if optimal <= d { (d as f64 / (d as f64 + 0.6 * optimal as f64)) as f32 } else { 0.625 };
        for n in 0..size { out[n] = bp[n] + f * (inp[n] - bp[n]); }
        true
    }

    /// The denoiser's filter, from the LPC spectrum (FFmpeg's calc_input_response).
    fn input_response(&mut self, src: &[f32; 0x82], fcb: u8, remainder: usize) {
        let mut coeffs = self.denoise_coeffs;
        let mut lpcs = [0f32; 0x82];
        self.tx.rdft(&src[..128], self.lsps + 2, &mut lpcs);
        let mut min = 15.0f32;
        let mut max = -15.0f32;
        let mut lr = |v: f32| -> f32 {
            let t = v.max(1e-31).log10();
            max = max.max(t);
            min = min.min(t);
            t
        };
        let last = lr(lpcs[64] * lpcs[64]);
        for n in 1..64 { lpcs[n] = lr(lpcs[n * 2] * lpcs[n * 2] + lpcs[n * 2 + 1] * lpcs[n * 2 + 1]); }
        lpcs[0] = lr(lpcs[0] * lpcs[0]);
        let range = max - min;
        lpcs[64] = last;
        let irange = if range > 0.0 { (64.0 / range as f64) as f32 } else { 0.0 };
        let gain_mul = (range as f64 * if fcb == FCB_HARDCODED { 5.0 / 13.0 } else { 5.0 / 14.7 }) as f32;
        let angle_mul = (gain_mul as f64 * (8.0 * std::f64::consts::LN_10 / PI)) as f32;
        let pt = &tab::DENOISE_POWER_TABLE[self.denoise_strength * 64..self.denoise_strength * 64 + 64];
        for n in 0..=64 {
            let x = (max - lpcs[n]) * irange - 1.0;
            let idx = if x.is_nan() { i32::MIN } else { (x as f64).round_ties_even().clamp(-1e9, 1e9) as i32 };
            let pwr = pt[idx.clamp(0, 63) as usize];
            lpcs[n] = angle_mul * pwr;
            let e = ((pwr * gain_mul) as f64 - 0.0295) * 70.570526123;
            let e = if e < 0.0 { 0.0 } else if e > (i32::MAX / 2) as f64 { (i32::MAX / 2) as f64 } else { e };
            let ei = if e.is_nan() { i32::MIN } else { e as i32 };
            coeffs[n] = if ei > 127 { tab::ENERGY_TABLE[127] * (1.0331663f64 as f32).powf((ei - 127) as f32) } else { tab::ENERGY_TABLE[ei.max(0) as usize] };
        }
        // the phase: a Hilbert transform of the gains by DCT-I then DST-I
        let mut dct = [0f32; 0x82];
        self.tx.dct1(&lpcs, &mut dct);
        self.tx.dst1(&dct, &mut lpcs);
        let ci = |v: f32| -> usize { (255 + cvt(v).clamp(-255, 255)) as usize };
        let idx = ci(lpcs[64]);
        coeffs[0] *= self.cos[idx];
        let idx = ci(lpcs[64] - 2.0 * lpcs[63]);
        let last = coeffs[64] * self.cos[idx];
        let mut n = 63;
        loop {
            let idx = ci(-lpcs[64] - 2.0 * lpcs[n - 1]);
            coeffs[n * 2 + 1] = coeffs[n] * self.sin[idx];
            coeffs[n * 2] = coeffs[n] * self.cos[idx];
            n -= 1;
            if n == 0 { break; }
            let idx = ci(lpcs[64] - 2.0 * lpcs[n - 1]);
            coeffs[n * 2 + 1] = coeffs[n] * self.sin[idx];
            coeffs[n * 2] = coeffs[n] * self.cos[idx];
            n -= 1;
        }
        coeffs[64] = last;
        let mut dst = [0f32; 128];
        self.tx.irdft(&coeffs, &mut dst);
        self.denoise_coeffs[..128].copy_from_slice(&dst);
        let cd = &mut self.denoise_coeffs;
        cd[remainder..128].fill(0.0);
        if self.denoise_tilt_corr {
            let mut mem = 0f32;
            cd[remainder - 1] = 0.0;
            let tf = (-1.8 * tilt_factor(&cd[..], remainder - 1) as f64) as f32;
            tilt_comp(&mut mem, tf, &mut cd[..], remainder);
        }
        let sq = ((1.0 / 64.0) * (1.0f32 / dot(&cd[..], &cd[..], remainder)).sqrt() as f64) as f32;
        for v in cd[..remainder].iter_mut() { *v *= sq; }
    }

    /// The Wiener denoiser over synth_out[16..16+128] (`size` samples in, the tail carried to the next call).
    fn wiener(&mut self, fcb: u8, size: usize, lpcs: &[f32; MAX_LSPS]) {
        let lsps = self.lsps;
        let mut remainder = 0;
        if fcb != FCB_SILENCE {
            let mut tilted = [0f32; 0x82];
            tilted[0] = 1.0;
            tilted[1..=lsps].copy_from_slice(&lpcs[..lsps]);
            let mut mem = 0f32;
            let tf = (0.7 * tilt_factor(lpcs, lsps) as f64) as f32;
            tilt_comp(&mut mem, tf, &mut tilted, lsps + 2);
            remainder = (127 - size).min(size - 1);
            self.input_response(&tilted, fcb, remainder);
            let pf = &mut self.synth_out[MAX_LSPS..MAX_LSPS + 128];
            pf[size..].fill(0.0);
            let mut sf = [0f32; 0x82];
            let mut cf = [0f32; 0x82];
            self.tx.rdft(pf, size, &mut sf);
            self.tx.rdft(&self.denoise_coeffs, remainder, &mut cf);
            sf[0] *= cf[0];
            sf[1] *= cf[1];
            for n in 1..=64 {
                let (v1, v2) = (sf[n * 2], sf[n * 2 + 1]);
                sf[n * 2] = v1 * cf[n * 2] - v2 * cf[n * 2 + 1];
                sf[n * 2 + 1] = v2 * cf[n * 2] + v1 * cf[n * 2 + 1];
            }
            let mut o = [0f32; 128];
            self.tx.irdft(&sf, &mut o);
            self.synth_out[MAX_LSPS..MAX_LSPS + 128].copy_from_slice(&o);
        }
        let pf = MAX_LSPS;
        if self.denoise_cache_size > 0 {
            let lim = self.denoise_cache_size.min(size);
            for n in 0..lim { self.synth_out[pf + n] += self.denoise_cache[n]; }
            self.denoise_cache_size -= lim;
            let cs = self.denoise_cache_size;
            if cs > 0 { self.denoise_cache.copy_within(size..(size + cs).min(FRAME), 0); }
        }
        if fcb != FCB_SILENCE {
            let lim = remainder.min(self.denoise_cache_size);
            for n in 0..lim { self.denoise_cache[n] += self.synth_out[pf + size + n]; }
            if lim < remainder {
                for n in lim..remainder { self.denoise_cache[n] = self.synth_out[pf + size + n]; }
                self.denoise_cache_size = remainder;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn postfilter(&mut self, synth: &[f32], so: usize, samples: &mut [f32], lpcs: &[f32; MAX_LSPS], zo: usize, fcb: u8, pitch: i32) {
        let size = 80;
        let lsps = self.lsps;
        // back to an excitation (the zero filter), smoothed by the pitch, synthesized again
        // (four outputs side by side, each summed in the reference's order)
        let x = &synth[so - lsps..so + size];
        for n in (0..size).step_by(4) {
            let b = n + lsps;
            let mut v = [x[b], x[b + 1], x[b + 2], x[b + 3]];
            for i in 1..=lsps {
                let c = lpcs[i - 1];
                for j in 0..4 { v[j] += c * x[b + j - i]; }
            }
            self.zero_exc_pf[zo + n..zo + n + 4].copy_from_slice(&v);
        }
        let mut smooth = [0f32; 80];
        let inp: [f32; 80] = if fcb >= FCB_AW && self.kalman(pitch, zo, &mut smooth) {
            smooth
        } else {
            let mut a = [0f32; 80];
            a.copy_from_slice(&self.zero_exc_pf[zo..zo + size]);
            a
        };
        lp_synth(&mut self.synth_out, MAX_LSPS, lpcs, &inp, size, lsps);
        self.synth_out.copy_within(MAX_LSPS + size - lsps..MAX_LSPS + size, MAX_LSPS - lsps);
        self.wiener(fcb, size, lpcs);
        // adaptive gain control (energies as sums of magnitudes)
        let alpha = 0.99f64 as f32;
        let pf = &self.synth_out[MAX_LSPS..MAX_LSPS + size];
        let mut se = 0f32;
        let mut pe = 0f32;
        for i in 0..size {
            se += synth[so + i].abs();
            pe += pf[i].abs();
        }
        let gsf = if pe == 0.0 { 0.0 } else { ((1.0 - alpha as f64) * se as f64 / pe as f64) as f32 };
        let mut mem = self.postfilter_agc;
        for i in 0..size {
            mem = alpha * mem + gsf;
            samples[i] = pf[i] * mem;
        }
        self.postfilter_agc = mem;
        if self.dc_level > 8 {
            // DC removal (a second-order high-pass)
            let (z0, z1) = (-1.99997f64 as f32, 1.0f32);
            let (p0, p1) = (-1.9330735188f64 as f32, 0.93589198496f64 as f32);
            let gain = 0.93980580475f64 as f32;
            let m = &mut self.dcf_mem;
            for s in samples[..size].iter_mut() {
                let tmp = gain * *s - p0 * m[0] - p1 * m[1];
                *s = tmp + z0 * m[0] + z1 * m[1];
                m[1] = m[0];
                m[0] = tmp;
            }
        }
    }

    // ---------------------------------------------------------------------------------------------------------
    // Superframes and packets
    // ---------------------------------------------------------------------------------------------------------

    /// One superframe (3 frames); Ok(samples it holds), its audio in `self.samples` (in Full mode).
    fn superframe(&mut self, g: &mut Gb) -> R<usize> {
        let lsps = self.lsps;
        let hist = self.history;
        let mut exc = std::mem::take(&mut self.exc);
        let mut synth = std::mem::take(&mut self.synth);
        let mut samples = std::mem::take(&mut self.samples);
        let r = self.superframe_in(g, &mut exc, &mut synth, &mut samples, lsps, hist);
        self.exc = exc;
        self.synth = synth;
        self.samples = samples;
        r
    }

    fn superframe_in(&mut self, g: &mut Gb, exc: &mut [f32], synth: &mut [f32], samples: &mut [f32], lsps: usize, hist: usize) -> R<usize> {
        let full = self.mode != Mode::Parse;
        let eb = FRONT + hist;
        if full {
            synth[..lsps].copy_from_slice(&self.synth_history[..lsps]);
            exc[FRONT..eb].copy_from_slice(&self.excitation_history[..hist]);
        }
        // the first bit tells speech from music (WMA Pro inside WMA Voice), which isn't supported (as in FFmpeg)
        if !g.bit() { return Err(()); }
        let mut n_samples = SFRAME;
        if g.bit() {
            n_samples = g.get(12) as usize;
            if n_samples > SFRAME { return Err(()); }
        }
        let mean: &[f64] = if lsps == 16 { &tab::MEAN_LSF16[self.lsp_def_mode * 16..][..16] } else { &tab::MEAN_LSF10[self.lsp_def_mode * 10..][..10] };
        let mut l = [[0f64; MAX_LSPS]; 3];
        if self.has_residual_lsps {
            let mut prev = [0f64; MAX_LSPS];
            let mut a1 = [0f64; MAX_LSPS * 2];
            let mut a2 = [0f64; MAX_LSPS * 2];
            for n in 0..lsps { prev[n] = self.prev_lsps[n] - mean[n]; }
            if lsps == 10 {
                Self::lsp10r(g, &mut l[2], &prev, &mut a1, &mut a2, self.lsp_q_mode);
            } else {
                Self::lsp16r(g, &mut l[2], &prev, &mut a1, &mut a2, self.lsp_q_mode);
            }
            for n in 0..lsps {
                l[0][n] = mean[n] + (a1[n] - a2[n * 2]);
                l[1][n] = mean[n] + (a1[lsps + n] - a2[n * 2 + 1]);
                l[2][n] += mean[n];
            }
            for k in 0..3 { Self::stabilize(&mut l[k], lsps); }
        }
        for n in 0..3 {
            if !self.has_residual_lsps {
                if lsps == 10 { Self::lsp10i(g, &mut l[n]); } else { Self::lsp16i(g, &mut l[n]); }
                for m in 0..lsps { l[n][m] += mean[m]; }
                Self::stabilize(&mut l[n], lsps);
            }
            let prev = if n == 0 { self.prev_lsps } else { l[n - 1] };
            let cur = l[n];
            self.frame(g, n, &mut samples[n * FRAME..n * FRAME + FRAME], &cur, &prev, exc, eb + n * FRAME, synth, lsps + n * FRAME)?;
        }
        // statistics (skipped)
        if g.bit() {
            let res = g.get(4) as usize;
            g.skip(10 * (res + 1));
        }
        if g.left() < 0 {
            self.flush_state();
            return Err(());
        }
        self.prev_lsps[..lsps].copy_from_slice(&l[2][..lsps]);
        if full {
            self.synth_history[..lsps].copy_from_slice(&synth[SFRAME..SFRAME + lsps]);
            self.excitation_history[..hist].copy_from_slice(&exc[FRONT + SFRAME..FRONT + SFRAME + hist]);
            let out = self.mode == Mode::Full;
            if self.do_apf && out { self.zero_exc_pf.copy_within(SFRAME..SFRAME + hist, 0); }
            // a corrupt stream can blow the filters up: silence, and memories cleared, rather than staying broken
            let sane = (!out || samples.iter().all(|v| v.is_finite() && v.abs() < 1e9)) && self.postfilter_agc.is_finite() && self.excitation_history.iter().all(|v| v.is_finite() && v.abs() < 1e9) && self.synth_history.iter().all(|v| v.is_finite() && v.abs() < 1e9);
            if !sane {
                samples.fill(0.0);
                self.clear_synthesis();
                self.denoise_coeffs = [0.0; 0x82];
            }
        }
        Ok(n_samples)
    }

    /// Bits from the packet (at the reader) onto the superframe cache (FFmpeg's copy_bits).
    fn copy_bits(&mut self, data: &[u8], size: usize, g: &mut Gb, nbits: i64) {
        let rmn = g.left() as i64;
        if rmn < nbits || nbits < 0 { return; }
        let cap = self.cache.len() - 16;
        if nbits > (cap * 8) as i64 - self.pb_pos as i64 { return; }
        let rmn_bits = rmn & 7;
        let rmn_bytes = (rmn >> 3) as usize;
        let mut pb = Pb { pos: self.pb_pos };
        let rb = rmn_bits.min(nbits);
        if rb > 0 {
            let v = g.get(rb as u32);
            pb.put(&mut self.cache[..cap], rb as u32, v);
        }
        let n = ((nbits - rb) as usize).min(rmn_bytes * 8);
        pb.copy(&mut self.cache[..cap], data, size.saturating_sub(rmn_bytes), n);
        self.pb_pos = pb.pos;
    }

    /// Hands a superframe's samples out.
    fn emit(&mut self, n: usize, out: &mut Vec<f32>, marks: &mut Vec<(usize, i64)>) {
        if self.mode == Mode::Full && n > 0 {
            marks.push((out.len(), self.pos));
            out.extend_from_slice(&self.samples[..n]);
        }
        self.pos += n as i64;
    }

    /// Whether the next superframe is the first to synthesize / to make audio.
    fn check_mode(&mut self) {
        if self.mode == Mode::Parse && self.pos >= self.core_from.min(self.full_from) {
            self.mode = Mode::Core;
            self.clear_synthesis();
        }
        if self.mode == Mode::Core && self.pos >= self.full_from {
            self.mode = Mode::Full;
        }
    }

    /// One call of FFmpeg's packet decoder over what's left of a media object (`avpkt`; empty: the drain at the
    /// end). Ok((bytes consumed, whether a superframe came out)); Err: the rest of the object is dropped.
    fn decode_packet(&mut self, avpkt: &[u8], out: &mut Vec<f32>, marks: &mut Vec<(usize, i64)>) -> R<(usize, bool)> {
        let ba = self.block_align;
        let mut size = avpkt.len();
        while size > ba { size -= ba; }
        let mut g = Gb::new(avpkt, size * 8);
        if size % ba == 0 {
            // a new packet: its header
            if size == 0 {
                self.spillover_nbits = 0;
                self.nb_superframes = 0;
            } else {
                g.skip(4);
                self.has_residual_lsps = g.bit();
                let mut n = 0u32;
                loop {
                    if g.left() < 6 + self.spillover_bitsize as isize { return Err(()); }
                    let res = g.get(6);
                    n = n.saturating_add(res);
                    if res != 0x3F { break; }
                }
                self.spillover_nbits = g.get(self.spillover_bitsize) as i64;
                if g.left() < 0 { return Err(()); }
                self.nb_superframes = n.min(i32::MAX as u32) as i32;
            }
            if self.cache_bits > 0 {
                // first the superframe begun in the previous packet
                let cnt = g.pos as i64;
                if cnt + self.spillover_nbits > avpkt.len() as i64 * 8 { self.spillover_nbits = avpkt.len() as i64 * 8 - cnt; }
                let sp = self.spillover_nbits;
                self.copy_bits(avpkt, size, &mut g, sp);
                self.cache_bits = self.pb_pos;
                let cache = std::mem::take(&mut self.cache);
                let mut cg = Gb::new(&cache, self.cache_bits);
                self.cache_bits = 0;
                self.check_mode();
                let r = self.superframe(&mut cg);
                self.cache = cache;
                match r {
                    Ok(n) => {
                        self.emit(n, out, marks);
                        let c = cnt + sp;
                        self.skip_bits_next = (c & 7) as usize;
                        return Ok(((c >> 3).max(0) as usize, true));
                    }
                    Err(()) => {
                        let s = sp - cnt + g.pos as i64;
                        if s > 0 { g.skip(s as usize); }
                    }
                }
            } else if self.spillover_nbits > 0 {
                g.skip(self.spillover_nbits as usize);
            }
        } else if self.skip_bits_next > 0 {
            g.skip(self.skip_bits_next);
        }
        self.cache_bits = 0;
        self.skip_bits_next = 0;
        let pos = g.left();
        let nb = self.nb_superframes;
        self.nb_superframes = nb.saturating_sub(1);
        if nb == 0 {
            return Ok((size, false));
        } else if self.nb_superframes > 0 {
            self.check_mode();
            let n = self.superframe(&mut g)?;
            self.emit(n, out, marks);
            let c = g.pos;
            self.skip_bits_next = c & 7;
            return Ok((c >> 3, true));
        } else if pos > 0 {
            // the last superframe goes on in the next packet: cache it
            self.pb_pos = 0;
            self.cache.fill(0);
            self.copy_bits(avpkt, size, &mut g, pos as i64);
            self.cache_bits = self.pb_pos;
        }
        Ok((size, false))
    }

    /// Decodes a media object, appending samples (mono) to `out` and, for each superframe, (its offset in `out`, its
    /// position in the output).
    pub fn decode(&mut self, obj: &[u8], out: &mut Vec<f32>, marks: &mut Vec<(usize, i64)>) {
        let mut p = 0usize;
        while p < obj.len() {
            match self.decode_packet(&obj[p..], out, marks) {
                Err(()) => return,
                Ok((0, _)) => return,
                Ok((n, _)) => p += n,
            }
        }
    }

    /// The end of the stream: the superframe still in the cache, if it's whole.
    pub fn flush(&mut self, out: &mut Vec<f32>, marks: &mut Vec<(usize, i64)>) {
        for _ in 0..22 {
            match self.decode_packet(&[], out, marks) {
                Ok((_, true)) | Err(()) => {}
                Ok((_, false)) => return,
            }
        }
    }
}
