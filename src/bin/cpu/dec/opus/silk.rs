#![allow(dead_code)] // decoder state kept for debugging and future packet-loss concealment
//! The SILK decoder of Opus (RFC 6716 §4.2, with RFC 8251's fixes): a bit-exact port of libopus 1.3.1's
//! fixed-point SILK decoder (dec_API.c and what it calls), including PLC, CNG, stereo unmixing and the
//! IIR/FIR resampler to the 48 kHz API rate. One `decode` call yields one 10/20 ms SILK frame, like
//! `silk_Decode`. Never panics on corrupt input: indices are clamped and every buffer access is bounded.
//!
//! Derived from libopus (Copyright (c) 2006-2011, Skype Limited; BSD licence).

#[path = "silk_tables.rs"]
mod tables;

use super::rc::RangeDecoder;
use tables::*;

// ----------------------------------------------------------------------------------------------------------------
// Constants (silk/define.h, PLC.h, resampler)
// ----------------------------------------------------------------------------------------------------------------

const MAX_NB_SUBFR: usize = 4;
const MAX_LPC_ORDER: usize = 16;
const LTP_ORDER: usize = 5;
const MAX_FRAME_LENGTH: usize = 320;
const MAX_SUB_FRAME_LENGTH: usize = 80;
const MAX_LTP_MEM_LENGTH: usize = 320;
const OUT_BUF_LEN: usize = MAX_FRAME_LENGTH + 2 * MAX_SUB_FRAME_LENGTH;
const TYPE_NO_VOICE_ACTIVITY: i32 = 0;
const TYPE_VOICED: i32 = 2;
const CODE_INDEPENDENTLY: i32 = 0;
const CODE_INDEPENDENTLY_NO_LTP_SCALING: i32 = 1;
const CODE_CONDITIONALLY: i32 = 2;
const NLSF_QUANT_MAX_AMPLITUDE: i32 = 4;
const NLSF_QUANT_LEVEL_ADJ_Q10: i32 = 102; // SILK_FIX_CONST(0.1, 10)
const SHELL_CODEC_FRAME_LENGTH: usize = 16;
const MAX_NB_SHELL_BLOCKS: usize = MAX_FRAME_LENGTH / SHELL_CODEC_FRAME_LENGTH;
const SILK_MAX_PULSES: usize = 16;
const N_RATE_LEVELS: usize = 10;
const QUANT_LEVEL_ADJUST_Q10: i32 = 80;
const BWE_AFTER_LOSS_Q16: i32 = 63570;
const CNG_BUF_MASK_MAX: usize = 255;
const CNG_GAIN_SMTH_Q16: i32 = 4634;
const CNG_NLSF_SMTH_Q16: i32 = 16348;
const MAX_LPC_STABILIZE_ITERATIONS: i32 = 16;
const STEREO_INTERP_LEN_MS: usize = 8;
const MIN_DELTA_GAIN_QUANT: i32 = -4;
const MAX_DELTA_GAIN_QUANT: i32 = 36;
const N_LEVELS_QGAIN: i32 = 64;
const GAIN_OFFSET: i32 = (2 * 128) / 6 + 16 * 128; // ( MIN_QGAIN_DB * 128 ) / 6 + 16 * 128
const GAIN_INV_SCALE_Q16: i32 = (65536 * (((88 - 2) * 128) / 6)) / (N_LEVELS_QGAIN - 1);
// PLC
const BWE_COEF_Q16: i32 = 64881; // SILK_FIX_CONST(0.99, 16)
const V_PITCH_GAIN_START_MIN_Q14: i32 = 11469;
const V_PITCH_GAIN_START_MAX_Q14: i32 = 15565;
const MAX_PITCH_LAG_MS: i32 = 18;
const RAND_BUF_SIZE: usize = 128;
const RAND_BUF_MASK: i32 = RAND_BUF_SIZE as i32 - 1;
const LOG2_INV_LPC_GAIN_HIGH_THRES: i32 = 3;
const LOG2_INV_LPC_GAIN_LOW_THRES: i32 = 8;
const PITCH_DRIFT_FAC_Q16: i32 = 655;
/// Loss concealment as in libopus 1.3.1 (false) or as in libopus ≥ 1.4 (true): 1.4 always decays the PLC
/// excitation (1.3.1 not after no-voice-activity frames) and lets the CNG gain smoothing drop faster
/// (CNG_GAIN_SMTH_THRESHOLD_Q16). Only concealed frames (and the frames right after them) are affected.
/// With `true`, concealment was verified bit-exact against libopus 1.5.2.
const LIBOPUS_1_4_PLC: bool = true;
const CNG_GAIN_SMTH_THRESHOLD_Q16: i32 = 46396; // -3 dB
const HARM_ATT_Q15: [i32; 2] = [32440, 31130];
const PLC_RAND_ATTENUATE_V_Q15: [i32; 2] = [31130, 26214];
const PLC_RAND_ATTENUATE_UV_Q15: [i32; 2] = [32440, 29491];
// LPC
const INV_PRED_QA: u32 = 24;
const A_LIMIT: i32 = 16773022; // SILK_FIX_CONST(0.99975, 24)
const MIN_INV_PRED_GAIN_Q30: i32 = 107374; // SILK_FIX_CONST(1.0f / MAX_PREDICTION_POWER_GAIN, 30)
// Resampler
const API_RATE: i32 = 48000;
const RESAMPLER_ORDER_FIR_12: usize = 8;
const RESAMPLER_MAX_BATCH_SIZE_MS: usize = 10;
const DELAY_MATRIX_DEC: [[u8; 5]; 3] = [[4, 0, 2, 0, 0], [0, 9, 4, 7, 4], [0, 3, 12, 7, 7]];

// ----------------------------------------------------------------------------------------------------------------
// Fixed-point primitives (silk/macros.h, SigProc_FIX.h, Inlines.h), with C's wrapping behaviour
// ----------------------------------------------------------------------------------------------------------------

#[inline(always)]
fn smulwb(a: i32, b: i32) -> i32 { ((a as i64 * (b as i16) as i64) >> 16) as i32 }
#[inline(always)]
fn smlawb(a: i32, b: i32, c: i32) -> i32 { a.wrapping_add(smulwb(b, c)) }
#[inline(always)]
fn smulww(a: i32, b: i32) -> i32 { ((a as i64 * b as i64) >> 16) as i32 }
#[inline(always)]
fn smlaww(a: i32, b: i32, c: i32) -> i32 { a.wrapping_add(smulww(b, c)) }
#[inline(always)]
fn smulbb(a: i32, b: i32) -> i32 { (a as i16 as i32) * (b as i16 as i32) }
#[inline(always)]
fn smlabb(a: i32, b: i32, c: i32) -> i32 { a.wrapping_add(smulbb(b, c)) }
#[inline(always)]
fn smultt(a: i32, b: i32) -> i32 { (a >> 16).wrapping_mul(b >> 16) }
#[inline(always)]
fn smmul(a: i32, b: i32) -> i32 { ((a as i64 * b as i64) >> 32) as i32 }
#[inline(always)]
fn smull(a: i32, b: i32) -> i64 { a as i64 * b as i64 }
#[inline(always)]
fn rshift_round(a: i32, s: u32) -> i32 {
    if s == 1 { (a >> 1).wrapping_add(a & 1) } else { ((a >> (s - 1)).wrapping_add(1)) >> 1 }
}
#[inline(always)]
fn rshift_round64(a: i64, s: u32) -> i64 {
    if s == 1 { (a >> 1).wrapping_add(a & 1) } else { ((a >> (s - 1)).wrapping_add(1)) >> 1 }
}
#[inline(always)]
fn sat16(a: i32) -> i16 { a.clamp(i16::MIN as i32, i16::MAX as i32) as i16 }
#[inline(always)]
fn lshift_sat32(a: i32, s: u32) -> i32 {
    let s = s.min(31);
    a.clamp(i32::MIN >> s, i32::MAX >> s) << s
}
#[inline(always)]
fn clz32(a: i32) -> i32 { (a as u32).leading_zeros() as i32 }
/// silk_LIMIT: works with the limits in either order.
#[inline(always)]
fn limit(a: i32, l1: i32, l2: i32) -> i32 {
    if l1 > l2 { if a > l1 { l1 } else if a < l2 { l2 } else { a } } else if a > l2 { l2 } else if a < l1 { l1 } else { a }
}
#[inline(always)]
fn silk_rand(seed: i32) -> i32 { 907633515i32.wrapping_add(seed.wrapping_mul(196314165)) }
#[inline(always)]
fn div(a: i32, b: i32) -> i32 { if b == 0 { 0 } else { a.wrapping_div(b) } }
#[inline(always)]
fn shl(a: i32, s: i32) -> i32 { if s <= 0 { a >> (-s).min(31) } else { a.wrapping_shl(s.min(31) as u32) } }

fn ror32(a: i32, rot: i32) -> i32 { (a as u32).rotate_right(rot.rem_euclid(32) as u32) as i32 }

fn sqrt_approx(x: i32) -> i32 {
    if x <= 0 {
        return 0;
    }
    let lz = clz32(x);
    let frac_q7 = ror32(x, 24 - lz) & 0x7f;
    let mut y: i32 = if lz & 1 != 0 { 32768 } else { 46214 };
    y >>= lz >> 1;
    smlawb(y, y, smulbb(213, frac_q7))
}

/// silk_DIV32_varQ: about (a32 << q_res) / b32.
fn div32_varq(a32: i32, b32: i32, q_res: i32) -> i32 {
    if b32 == 0 {
        return if a32 >= 0 { i32::MAX } else { i32::MIN };
    }
    let a_headrm = (clz32(a32.wrapping_abs()) - 1).max(0);
    let a32_nrm = shl(a32, a_headrm);
    let b_headrm = (clz32(b32.wrapping_abs()) - 1).max(0);
    let b32_nrm = shl(b32, b_headrm);
    let b32_inv = div(i32::MAX >> 2, b32_nrm >> 16);
    let mut result = smulwb(a32_nrm, b32_inv);
    let a32_nrm = a32_nrm.wrapping_sub(smmul(b32_nrm, result).wrapping_shl(3));
    result = smlawb(result, a32_nrm, b32_inv);
    let lshift = 29 + a_headrm - b_headrm - q_res;
    if lshift < 0 {
        lshift_sat32(result, (-lshift) as u32)
    } else if lshift < 32 {
        result >> lshift
    } else {
        0
    }
}

/// silk_INVERSE32_varQ: about (1 << q_res) / b32.
fn inverse32_varq(b32: i32, q_res: i32) -> i32 {
    if b32 == 0 {
        return i32::MAX;
    }
    let b_headrm = (clz32(b32.wrapping_abs()) - 1).max(0);
    let b32_nrm = shl(b32, b_headrm);
    let b32_inv = div(i32::MAX >> 2, b32_nrm >> 16);
    let mut result = b32_inv.wrapping_shl(16);
    let err_q32 = ((1i32 << 29).wrapping_sub(smulwb(b32_nrm, b32_inv))).wrapping_shl(3);
    result = smlaww(result, err_q32, b32_inv);
    let lshift = 61 - b_headrm - q_res;
    if lshift <= 0 {
        lshift_sat32(result, (-lshift) as u32)
    } else if lshift < 32 {
        result >> lshift
    } else {
        0
    }
}

/// silk_log2lin: about 2^(in_log_q7 / 128).
fn log2lin(in_log_q7: i32) -> i32 {
    if in_log_q7 < 0 {
        return 0;
    } else if in_log_q7 >= 3967 {
        return i32::MAX;
    }
    let mut out = 1i32 << (in_log_q7 >> 7);
    let frac_q7 = in_log_q7 & 0x7F;
    let t = smlawb(frac_q7, smulbb(frac_q7, 128 - frac_q7), -174);
    if in_log_q7 < 2048 {
        out = out.wrapping_add(out.wrapping_mul(t) >> 7);
    } else {
        out = out.wrapping_add((out >> 7).wrapping_mul(t));
    }
    out
}

/// silk_sum_sqr_shift: (energy, shift).
fn sum_sqr_shift(x: &[i16]) -> (i32, i32) {
    let len = x.len();
    let pass = |shft: i32, init: i32| -> i32 {
        let mut nrg = init;
        let mut i = 0;
        while i + 1 < len {
            let mut t = smulbb(x[i] as i32, x[i] as i32) as u32;
            t = t.wrapping_add(smulbb(x[i + 1] as i32, x[i + 1] as i32) as u32);
            nrg = (nrg as u32).wrapping_add(t >> shft) as i32;
            i += 2;
        }
        if i < len {
            let t = smulbb(x[i] as i32, x[i] as i32) as u32;
            nrg = (nrg as u32).wrapping_add(t >> shft) as i32;
        }
        nrg
    };
    let shft = 31 - clz32(len as i32);
    let nrg = pass(shft.clamp(0, 31), len as i32);
    let shft = (shft + 3 - clz32(nrg)).clamp(0, 31);
    (pass(shft, 0), shft)
}

/// silk_bwexpander (16-bit coefficients).
fn bwexpander(ar: &mut [i16], mut chirp_q16: i32) {
    let d = ar.len();
    if d == 0 {
        return;
    }
    let chirp_minus_one_q16 = chirp_q16 - 65536;
    for a in ar[..d - 1].iter_mut() {
        *a = rshift_round(chirp_q16.wrapping_mul(*a as i32), 16) as i16;
        chirp_q16 = chirp_q16.wrapping_add(rshift_round(chirp_q16.wrapping_mul(chirp_minus_one_q16), 16));
    }
    ar[d - 1] = rshift_round(chirp_q16.wrapping_mul(ar[d - 1] as i32), 16) as i16;
}

/// silk_bwexpander_32.
fn bwexpander_32(ar: &mut [i32], mut chirp_q16: i32) {
    let d = ar.len();
    if d == 0 {
        return;
    }
    let chirp_minus_one_q16 = chirp_q16 - 65536;
    for a in ar[..d - 1].iter_mut() {
        *a = smulww(chirp_q16, *a);
        chirp_q16 = chirp_q16.wrapping_add(rshift_round(chirp_q16.wrapping_mul(chirp_minus_one_q16), 16));
    }
    ar[d - 1] = smulww(chirp_q16, ar[d - 1]);
}

/// LPC_inverse_pred_gain_QA_c: 0 if unstable, else the inverse prediction gain in Q30.
fn lpc_inverse_pred_gain_qa(a_qa: &mut [i32; MAX_LPC_ORDER], order: usize) -> i32 {
    let mul32_frac_q31 = |a: i32, b: i32| rshift_round64(smull(a, b), 31) as i32;
    let mut inv_gain_q30: i32 = 1 << 30;
    let mut k = order - 1;
    while k > 0 {
        if a_qa[k] > A_LIMIT || a_qa[k] < -A_LIMIT {
            return 0;
        }
        let rc_q31 = -(a_qa[k] << (31 - INV_PRED_QA));
        let rc_mult1_q30 = (1i32 << 30).wrapping_sub(smmul(rc_q31, rc_q31));
        inv_gain_q30 = smmul(inv_gain_q30, rc_mult1_q30).wrapping_shl(2);
        if inv_gain_q30 < MIN_INV_PRED_GAIN_Q30 {
            return 0;
        }
        let mult2q = 32 - clz32(rc_mult1_q30.wrapping_abs());
        let rc_mult2 = inverse32_varq(rc_mult1_q30, mult2q + 30);
        let sh = mult2q.clamp(1, 63) as u32;
        for n in 0..(k + 1) >> 1 {
            let tmp1 = a_qa[n];
            let tmp2 = a_qa[k - n - 1];
            let t = rshift_round64(smull(tmp1.saturating_sub(mul32_frac_q31(tmp2, rc_q31)), rc_mult2), sh);
            if t > i32::MAX as i64 || t < i32::MIN as i64 {
                return 0;
            }
            a_qa[n] = t as i32;
            let t = rshift_round64(smull(tmp2.saturating_sub(mul32_frac_q31(tmp1, rc_q31)), rc_mult2), sh);
            if t > i32::MAX as i64 || t < i32::MIN as i64 {
                return 0;
            }
            a_qa[k - n - 1] = t as i32;
        }
        k -= 1;
    }
    if a_qa[0] > A_LIMIT || a_qa[0] < -A_LIMIT {
        return 0;
    }
    let rc_q31 = -(a_qa[0] << (31 - INV_PRED_QA));
    let rc_mult1_q30 = (1i32 << 30).wrapping_sub(smmul(rc_q31, rc_q31));
    inv_gain_q30 = smmul(inv_gain_q30, rc_mult1_q30).wrapping_shl(2);
    if inv_gain_q30 < MIN_INV_PRED_GAIN_Q30 {
        return 0;
    }
    inv_gain_q30
}

/// silk_LPC_inverse_pred_gain for Q12 coefficients.
fn lpc_inverse_pred_gain(a_q12: &[i16]) -> i32 {
    let order = a_q12.len().min(MAX_LPC_ORDER);
    if order == 0 {
        return 1 << 30;
    }
    let mut atmp = [0i32; MAX_LPC_ORDER];
    let mut dc_resp = 0i32;
    for k in 0..order {
        dc_resp += a_q12[k] as i32;
        atmp[k] = (a_q12[k] as i32) << (INV_PRED_QA - 12);
    }
    if dc_resp >= 4096 {
        return 0;
    }
    lpc_inverse_pred_gain_qa(&mut atmp, order)
}

/// silk_LPC_fit: int32 (q_in) to int16 (q_out) coefficients without wrap-around.
fn lpc_fit(a_qout: &mut [i16], a_qin: &mut [i32], q_out: u32, q_in: u32) {
    let d = a_qin.len();
    let sh = q_in - q_out;
    let mut idx = 0usize;
    let mut i = 0;
    while i < 10 {
        let mut maxabs = 0i32;
        for (k, &a) in a_qin.iter().enumerate() {
            let absval = a.wrapping_abs();
            if absval > maxabs {
                maxabs = absval;
                idx = k;
            }
        }
        maxabs = rshift_round(maxabs, sh);
        if maxabs > i16::MAX as i32 {
            maxabs = maxabs.min(163838);
            let chirp_q16 =
                65470 - div((maxabs - i16::MAX as i32) << 14, maxabs.wrapping_mul(idx as i32 + 1) >> 2);
            bwexpander_32(a_qin, chirp_q16);
        } else {
            break;
        }
        i += 1;
    }
    if i == 10 {
        for k in 0..d {
            a_qout[k] = sat16(rshift_round(a_qin[k], sh));
            a_qin[k] = (a_qout[k] as i32) << sh;
        }
    } else {
        for k in 0..d {
            a_qout[k] = rshift_round(a_qin[k], sh) as i16;
        }
    }
}

/// silk_NLSF2A: normalised LSFs (Q15) to monic whitening filter coefficients (Q12).
fn nlsf2a(a_q12: &mut [i16], nlsf: &[i16], d: usize) {
    const QA: u32 = 16;
    const ORDERING16: [usize; 16] = [0, 15, 8, 7, 4, 11, 12, 3, 2, 13, 10, 5, 6, 9, 14, 1];
    const ORDERING10: [usize; 10] = [0, 9, 6, 3, 4, 5, 8, 1, 2, 7];
    let ordering: &[usize] = if d == 16 { &ORDERING16 } else { &ORDERING10 };
    let mut cos_lsf_qa = [0i32; MAX_LPC_ORDER];
    for k in 0..d {
        let n = (nlsf[k] as i32).max(0);
        let f_int = (n >> (15 - 7)).min(127);
        let f_frac = n - (f_int << (15 - 7));
        let cos_val = LSF_COS_TAB_FIX_Q12[f_int as usize] as i32;
        let delta = LSF_COS_TAB_FIX_Q12[f_int as usize + 1] as i32 - cos_val;
        cos_lsf_qa[ordering[k]] = rshift_round((cos_val << 8) + delta * f_frac, 20 - QA);
    }
    let dd = d >> 1;
    let find_poly = |out: &mut [i32; MAX_LPC_ORDER / 2 + 1], off: usize| {
        let c = |i: usize| cos_lsf_qa[off + i];
        out[0] = 1 << QA;
        out[1] = -c(0);
        for k in 1..dd {
            let ftmp = c(2 * k);
            out[k + 1] = out[k - 1].wrapping_shl(1).wrapping_sub(rshift_round64(smull(ftmp, out[k]), QA) as i32);
            let mut n = k;
            while n > 1 {
                out[n] = out[n]
                    .wrapping_add(out[n - 2].wrapping_sub(rshift_round64(smull(ftmp, out[n - 1]), QA) as i32));
                n -= 1;
            }
            out[1] = out[1].wrapping_sub(ftmp);
        }
    };
    let mut p = [0i32; MAX_LPC_ORDER / 2 + 1];
    let mut q = [0i32; MAX_LPC_ORDER / 2 + 1];
    find_poly(&mut p, 0);
    find_poly(&mut q, 1);
    let mut a32_qa1 = [0i32; MAX_LPC_ORDER];
    for k in 0..dd {
        let ptmp = p[k + 1].wrapping_add(p[k]);
        let qtmp = q[k + 1].wrapping_sub(q[k]);
        a32_qa1[k] = qtmp.wrapping_neg().wrapping_sub(ptmp);
        a32_qa1[d - k - 1] = qtmp.wrapping_sub(ptmp);
    }
    lpc_fit(&mut a_q12[..d], &mut a32_qa1[..d], 12, QA + 1);
    let mut i = 0;
    while lpc_inverse_pred_gain(&a_q12[..d]) == 0 && i < MAX_LPC_STABILIZE_ITERATIONS {
        bwexpander_32(&mut a32_qa1[..d], 65536 - (2 << i));
        for k in 0..d {
            a_q12[k] = rshift_round(a32_qa1[k], QA + 1 - 12) as i16;
        }
        i += 1;
    }
}

/// silk_NLSF_stabilize.
fn nlsf_stabilize(nlsf: &mut [i16], delta_min: &[i16]) {
    let l = nlsf.len();
    const MAX_LOOPS: usize = 20;
    let mut loops = 0;
    while loops < MAX_LOOPS {
        let mut min_diff = nlsf[0] as i32 - delta_min[0] as i32;
        let mut ii = 0usize;
        for i in 1..l {
            let diff = nlsf[i] as i32 - (nlsf[i - 1] as i32 + delta_min[i] as i32);
            if diff < min_diff {
                min_diff = diff;
                ii = i;
            }
        }
        let diff = (1 << 15) - (nlsf[l - 1] as i32 + delta_min[l] as i32);
        if diff < min_diff {
            min_diff = diff;
            ii = l;
        }
        if min_diff >= 0 {
            return;
        }
        if ii == 0 {
            nlsf[0] = delta_min[0];
        } else if ii == l {
            nlsf[l - 1] = ((1 << 15) - delta_min[l] as i32) as i16;
        } else {
            let mut min_center = 0i32;
            for k in 0..ii {
                min_center += delta_min[k] as i32;
            }
            min_center += (delta_min[ii] as i32) >> 1;
            let mut max_center = 1i32 << 15;
            for k in (ii + 1..=l).rev() {
                max_center -= delta_min[k] as i32;
            }
            max_center -= (delta_min[ii] as i32) >> 1;
            let center =
                limit(rshift_round(nlsf[ii - 1] as i32 + nlsf[ii] as i32, 1), min_center, max_center) as i16;
            nlsf[ii - 1] = (center as i32 - ((delta_min[ii] as i32) >> 1)) as i16;
            nlsf[ii] = (nlsf[ii - 1] as i32 + delta_min[ii] as i32) as i16;
        }
        loops += 1;
    }
    // Fall back: insertion sort, then enforce the minimum distances.
    for i in 1..l {
        let value = nlsf[i];
        let mut j = i;
        while j > 0 && value < nlsf[j - 1] {
            nlsf[j] = nlsf[j - 1];
            j -= 1;
        }
        nlsf[j] = value;
    }
    nlsf[0] = nlsf[0].max(delta_min[0]);
    for i in 1..l {
        nlsf[i] = (nlsf[i] as i32).max(sat16(nlsf[i - 1] as i32 + delta_min[i] as i32) as i32) as i16;
    }
    nlsf[l - 1] = (nlsf[l - 1] as i32).min((1 << 15) - delta_min[l] as i32) as i16;
    for i in (0..l - 1).rev() {
        nlsf[i] = (nlsf[i] as i32).min(nlsf[i + 1] as i32 - delta_min[i + 1] as i32) as i16;
    }
}

/// silk_NLSF_unpack: entropy-table offsets and predictor coefficients for a first-stage vector.
fn nlsf_unpack(ec_ix: &mut [usize; MAX_LPC_ORDER], pred_q8: &mut [u8; MAX_LPC_ORDER], cb: &NlsfCb, cb1_index: usize) {
    let order = cb.order;
    let sel = &cb.ec_sel[cb1_index.min(cb.n_vectors - 1) * order / 2..];
    for i in (0..order).step_by(2) {
        let entry = sel[i / 2] as usize;
        ec_ix[i] = ((entry >> 1) & 7) * (2 * NLSF_QUANT_MAX_AMPLITUDE as usize + 1);
        pred_q8[i] = cb.pred_q8[i + (entry & 1) * (order - 1)];
        ec_ix[i + 1] = ((entry >> 5) & 7) * (2 * NLSF_QUANT_MAX_AMPLITUDE as usize + 1);
        pred_q8[i + 1] = cb.pred_q8[i + ((entry >> 4) & 1) * (order - 1) + 1];
    }
}

/// silk_NLSF_decode.
fn nlsf_decode(nlsf_q15: &mut [i16; MAX_LPC_ORDER], indices: &[i8; MAX_LPC_ORDER + 1], cb: &NlsfCb) {
    let order = cb.order;
    let cb1 = (indices[0] as u8 as usize).min(cb.n_vectors - 1);
    let mut ec_ix = [0usize; MAX_LPC_ORDER];
    let mut pred_q8 = [0u8; MAX_LPC_ORDER];
    nlsf_unpack(&mut ec_ix, &mut pred_q8, cb, cb1);
    // Predictive residual dequantiser
    let mut res_q10 = [0i16; MAX_LPC_ORDER];
    let mut out_q10 = 0i32;
    for i in (0..order).rev() {
        let pred_q10 = smulbb(out_q10, pred_q8[i] as i32) >> 8;
        out_q10 = (indices[i + 1] as i32) << 10;
        if out_q10 > 0 {
            out_q10 -= NLSF_QUANT_LEVEL_ADJ_Q10;
        } else if out_q10 < 0 {
            out_q10 += NLSF_QUANT_LEVEL_ADJ_Q10;
        }
        out_q10 = smlawb(pred_q10, out_q10, cb.quant_step_size_q16);
        res_q10[i] = out_q10 as i16;
    }
    let cb_el = &cb.cb1_nlsf_q8[cb1 * order..cb1 * order + order];
    let cb_w = &cb.cb1_wght_q9[cb1 * order..cb1 * order + order];
    for i in 0..order {
        let t = div((res_q10[i] as i32) << 14, cb_w[i] as i32).wrapping_add((cb_el[i] as i32) << 7);
        nlsf_q15[i] = t.clamp(0, 32767) as i16;
    }
    nlsf_stabilize(&mut nlsf_q15[..order], cb.delta_min_q15);
}

/// silk_LPC_analysis_filter: out[d..len] = residual of in[] through B (Q12); out[..d] = 0.
fn lpc_analysis_filter(out: &mut [i16], inp: &[i16], b: &[i16], len: usize, d: usize) {
    for ix in d..len {
        let mut acc = smulbb(inp[ix - 1] as i32, b[0] as i32);
        for j in 1..d {
            acc = acc.wrapping_add(smulbb(inp[ix - 1 - j] as i32, b[j] as i32));
        }
        acc = ((inp[ix] as i32) << 12).wrapping_sub(acc);
        out[ix] = sat16(rshift_round(acc, 12));
    }
    for o in out[..d.min(len)].iter_mut() {
        *o = 0;
    }
}

// ----------------------------------------------------------------------------------------------------------------
// Resampler (silk/resampler.c, resampler_private_IIR_FIR.c, resampler_private_up2_HQ.c), decoder side to 48 kHz
// ----------------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Resampler {
    s_iir: [i32; 6],
    s_fir: [i16; RESAMPLER_ORDER_FIR_12],
    delay_buf: [i16; 48],
    batch_size: usize,
    inv_ratio_q16: i32,
    fs_in_khz: usize,
    fs_out_khz: usize,
    input_delay: usize,
}

impl Resampler {
    const fn zero() -> Self {
        Resampler {
            s_iir: [0; 6],
            s_fir: [0; RESAMPLER_ORDER_FIR_12],
            delay_buf: [0; 48],
            batch_size: 0,
            inv_ratio_q16: 0,
            fs_in_khz: 0,
            fs_out_khz: 0,
            input_delay: 0,
        }
    }

    /// silk_resampler_init (decoder) for fs_in ∈ {8,12,16} kHz to fs_out = 48 kHz (always the IIR/FIR path).
    fn init(&mut self, fs_in: i32, fs_out: i32) {
        *self = Resampler::zero();
        let rate_id = |r: i32| ((((r >> 12) - (r > 16000) as i32) >> (r > 24000) as i32) - 1).clamp(0, 4) as usize;
        self.input_delay = DELAY_MATRIX_DEC[rate_id(fs_in).min(2)][rate_id(fs_out)] as usize;
        self.fs_in_khz = (fs_in / 1000) as usize;
        self.fs_out_khz = (fs_out / 1000) as usize;
        self.batch_size = self.fs_in_khz * RESAMPLER_MAX_BATCH_SIZE_MS;
        let up2x = 1;
        self.inv_ratio_q16 = div(fs_in << (14 + up2x), fs_out) << 2;
        while smulww(self.inv_ratio_q16, fs_out) < (fs_in << up2x) {
            self.inv_ratio_q16 += 1;
        }
    }

    /// silk_resampler: `inp` holds ≥ 1 ms; `out` receives inp.len() * fs_out / fs_in samples.
    fn process(&mut self, out: &mut [i16], inp: &[i16]) {
        let fs_in = self.fs_in_khz;
        if fs_in == 0 || inp.len() < fs_in || self.input_delay > fs_in {
            return;
        }
        let n_samples = fs_in - self.input_delay;
        self.delay_buf[self.input_delay..fs_in].copy_from_slice(&inp[..n_samples]);
        let db = self.delay_buf;
        self.iir_fir(out, &db[..fs_in]);
        let in_len = inp.len();
        if let Some(o) = out.get_mut(self.fs_out_khz..) {
            self.iir_fir(o, &inp[n_samples..in_len - self.input_delay]);
        }
        let d = self.input_delay;
        self.delay_buf[..d].copy_from_slice(&inp[in_len - d..]);
    }

    fn iir_fir(&mut self, out: &mut [i16], mut inp: &[i16]) {
        const BUF: usize = 2 * 16 * RESAMPLER_MAX_BATCH_SIZE_MS + RESAMPLER_ORDER_FIR_12;
        let mut buf = [0i16; BUF];
        buf[..RESAMPLER_ORDER_FIR_12].copy_from_slice(&self.s_fir);
        let inc = self.inv_ratio_q16.max(1);
        let batch = self.batch_size.clamp(1, 16 * RESAMPLER_MAX_BATCH_SIZE_MS);
        let mut o = 0usize;
        let mut n_in;
        loop {
            n_in = inp.len().min(batch);
            up2_hq(&mut self.s_iir, &mut buf[RESAMPLER_ORDER_FIR_12..RESAMPLER_ORDER_FIR_12 + 2 * n_in], &inp[..n_in]);
            let max_index_q16 = (n_in as i32) << (16 + 1);
            let mut index_q16 = 0i32;
            while index_q16 < max_index_q16 {
                let ti = smulwb(index_q16 & 0xFFFF, 12) as usize;
                let p = &buf[(index_q16 >> 16) as usize..];
                let f = &RESAMPLER_FRAC_FIR_12[ti];
                let g = &RESAMPLER_FRAC_FIR_12[11 - ti];
                let mut r = smulbb(p[0] as i32, f[0] as i32);
                r = smlabb(r, p[1] as i32, f[1] as i32);
                r = smlabb(r, p[2] as i32, f[2] as i32);
                r = smlabb(r, p[3] as i32, f[3] as i32);
                r = smlabb(r, p[4] as i32, g[3] as i32);
                r = smlabb(r, p[5] as i32, g[2] as i32);
                r = smlabb(r, p[6] as i32, g[1] as i32);
                r = smlabb(r, p[7] as i32, g[0] as i32);
                if let Some(x) = out.get_mut(o) {
                    *x = sat16(rshift_round(r, 15));
                }
                o += 1;
                index_q16 += inc;
            }
            inp = &inp[n_in..];
            if !inp.is_empty() {
                buf.copy_within(2 * n_in..2 * n_in + RESAMPLER_ORDER_FIR_12, 0);
            } else {
                break;
            }
        }
        self.s_fir.copy_from_slice(&buf[2 * n_in..2 * n_in + RESAMPLER_ORDER_FIR_12]);
    }
}

/// silk_resampler_private_up2_HQ.
fn up2_hq(s: &mut [i32; 6], out: &mut [i16], inp: &[i16]) {
    for (k, &x) in inp.iter().enumerate() {
        let in32 = (x as i32) << 10;
        // Even output sample
        let y = in32.wrapping_sub(s[0]);
        let xx = smulwb(y, RESAMPLER_UP2_HQ_0[0] as i32);
        let out32_1 = s[0].wrapping_add(xx);
        s[0] = in32.wrapping_add(xx);
        let y = out32_1.wrapping_sub(s[1]);
        let xx = smulwb(y, RESAMPLER_UP2_HQ_0[1] as i32);
        let out32_2 = s[1].wrapping_add(xx);
        s[1] = out32_1.wrapping_add(xx);
        let y = out32_2.wrapping_sub(s[2]);
        let xx = smlawb(y, y, RESAMPLER_UP2_HQ_0[2] as i32);
        let out32_1 = s[2].wrapping_add(xx);
        s[2] = out32_2.wrapping_add(xx);
        out[2 * k] = sat16(rshift_round(out32_1, 10));
        // Odd output sample
        let y = in32.wrapping_sub(s[3]);
        let xx = smulwb(y, RESAMPLER_UP2_HQ_1[0] as i32);
        let out32_1 = s[3].wrapping_add(xx);
        s[3] = in32.wrapping_add(xx);
        let y = out32_1.wrapping_sub(s[4]);
        let xx = smulwb(y, RESAMPLER_UP2_HQ_1[1] as i32);
        let out32_2 = s[4].wrapping_add(xx);
        s[4] = out32_1.wrapping_add(xx);
        let y = out32_2.wrapping_sub(s[5]);
        let xx = smlawb(y, y, RESAMPLER_UP2_HQ_1[2] as i32);
        let out32_1 = s[5].wrapping_add(xx);
        s[5] = out32_2.wrapping_add(xx);
        out[2 * k + 1] = sat16(rshift_round(out32_1, 10));
    }
}

// ----------------------------------------------------------------------------------------------------------------
// Per-channel decoder state (silk/structs.h)
// ----------------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct Indices {
    gains_indices: [i8; MAX_NB_SUBFR],
    ltp_index: [i8; MAX_NB_SUBFR],
    nlsf_indices: [i8; MAX_LPC_ORDER + 1],
    lag_index: i16,
    contour_index: i8,
    signal_type: i8,
    quant_offset_type: i8,
    nlsf_interp_coef_q2: i8,
    per_index: i8,
    ltp_scale_index: i8,
    seed: i8,
}

#[derive(Clone, Copy, Default)]
struct Plc {
    pitch_l_q8: i32,
    ltp_coef_q14: [i16; LTP_ORDER],
    prev_lpc_q12: [i16; MAX_LPC_ORDER],
    last_frame_lost: bool,
    rand_seed: i32,
    rand_scale_q14: i16,
    conc_energy: i32,
    conc_energy_shift: i32,
    prev_ltp_scale_q14: i16,
    prev_gain_q16: [i32; 2],
    fs_khz: i32,
    nb_subfr: usize,
    subfr_length: usize,
}

#[derive(Clone, Copy)]
struct Cng {
    exc_buf_q14: [i32; MAX_FRAME_LENGTH],
    smth_nlsf_q15: [i16; MAX_LPC_ORDER],
    synth_state: [i32; MAX_LPC_ORDER],
    smth_gain_q16: i32,
    rand_seed: i32,
    fs_khz: i32,
}

#[derive(Clone, Copy, Default)]
struct DecCtrl {
    pitch_l: [i32; MAX_NB_SUBFR],
    gains_q16: [i32; MAX_NB_SUBFR],
    pred_coef_q12: [[i16; MAX_LPC_ORDER]; 2],
    ltp_coef_q14: [i16; LTP_ORDER * MAX_NB_SUBFR],
    ltp_scale_q14: i32,
}

#[derive(Clone)]
struct ChannelState {
    prev_gain_q16: i32,
    exc_q14: [i32; MAX_FRAME_LENGTH],
    s_lpc_q14_buf: [i32; MAX_LPC_ORDER],
    out_buf: [i16; OUT_BUF_LEN],
    lag_prev: i32,
    last_gain_index: i8,
    fs_khz: i32,
    fs_api_hz: i32,
    nb_subfr: usize,
    frame_length: usize,
    subfr_length: usize,
    ltp_mem_length: usize,
    lpc_order: usize,
    prev_nlsf_q15: [i16; MAX_LPC_ORDER],
    first_frame_after_reset: bool,
    pitch_lag_low_bits_icdf: &'static [u8],
    pitch_contour_icdf: &'static [u8],
    n_frames_decoded: usize,
    n_frames_per_packet: usize,
    ec_prev_signal_type: i32,
    ec_prev_lag_index: i16,
    vad_flags: [bool; 3],
    lbrr_flag: bool,
    lbrr_flags: [bool; 3],
    resampler: Resampler,
    nlsf_cb: &'static NlsfCb,
    indices: Indices,
    cng: Cng,
    loss_cnt: i32,
    prev_signal_type: i32,
    plc: Plc,
}

impl ChannelState {
    /// silk_init_decoder.
    fn new() -> Self {
        let mut s = ChannelState {
            prev_gain_q16: 0,
            exc_q14: [0; MAX_FRAME_LENGTH],
            s_lpc_q14_buf: [0; MAX_LPC_ORDER],
            out_buf: [0; OUT_BUF_LEN],
            lag_prev: 0,
            last_gain_index: 0,
            fs_khz: 0,
            fs_api_hz: 0,
            nb_subfr: 0,
            frame_length: 0,
            subfr_length: 0,
            ltp_mem_length: 0,
            lpc_order: 0,
            prev_nlsf_q15: [0; MAX_LPC_ORDER],
            first_frame_after_reset: false,
            pitch_lag_low_bits_icdf: &UNIFORM4_ICDF,
            pitch_contour_icdf: &PITCH_CONTOUR_NB_ICDF,
            n_frames_decoded: 0,
            n_frames_per_packet: 0,
            ec_prev_signal_type: 0,
            ec_prev_lag_index: 0,
            vad_flags: [false; 3],
            lbrr_flag: false,
            lbrr_flags: [false; 3],
            resampler: Resampler::zero(),
            nlsf_cb: &NLSF_CB_NB_MB,
            indices: Indices::default(),
            cng: Cng {
                exc_buf_q14: [0; MAX_FRAME_LENGTH],
                smth_nlsf_q15: [0; MAX_LPC_ORDER],
                synth_state: [0; MAX_LPC_ORDER],
                smth_gain_q16: 0,
                rand_seed: 0,
                fs_khz: 0,
            },
            loss_cnt: 0,
            prev_signal_type: 0,
            plc: Plc::default(),
        };
        s.first_frame_after_reset = true;
        s.prev_gain_q16 = 65536;
        s.cng_reset();
        s.plc_reset();
        s
    }

    fn reinit(&mut self) {
        // Reuse the allocation: assign field by field via a fresh value (it is plain data).
        *self = ChannelState::new();
    }

    /// silk_decoder_set_fs.
    fn set_fs(&mut self, fs_khz: i32, fs_api_hz: i32) {
        self.subfr_length = 5 * fs_khz as usize;
        let frame_length = self.nb_subfr * self.subfr_length;
        if self.fs_khz != fs_khz || self.fs_api_hz != fs_api_hz {
            self.resampler.init(fs_khz * 1000, fs_api_hz);
            self.fs_api_hz = fs_api_hz;
        }
        if self.fs_khz != fs_khz || frame_length != self.frame_length {
            self.pitch_contour_icdf = if fs_khz == 8 {
                if self.nb_subfr == MAX_NB_SUBFR { &PITCH_CONTOUR_NB_ICDF } else { &PITCH_CONTOUR_10_MS_NB_ICDF }
            } else if self.nb_subfr == MAX_NB_SUBFR {
                &PITCH_CONTOUR_ICDF
            } else {
                &PITCH_CONTOUR_10_MS_ICDF
            };
            if self.fs_khz != fs_khz {
                self.ltp_mem_length = 20 * fs_khz as usize;
                if fs_khz == 8 || fs_khz == 12 {
                    self.lpc_order = 10;
                    self.nlsf_cb = &NLSF_CB_NB_MB;
                } else {
                    self.lpc_order = 16;
                    self.nlsf_cb = &NLSF_CB_WB;
                }
                self.pitch_lag_low_bits_icdf = match fs_khz {
                    16 => &UNIFORM8_ICDF,
                    12 => &UNIFORM6_ICDF,
                    _ => &UNIFORM4_ICDF,
                };
                self.first_frame_after_reset = true;
                self.lag_prev = 100;
                self.last_gain_index = 10;
                self.prev_signal_type = TYPE_NO_VOICE_ACTIVITY;
                self.out_buf = [0; OUT_BUF_LEN];
                self.s_lpc_q14_buf = [0; MAX_LPC_ORDER];
            }
            self.fs_khz = fs_khz;
            self.frame_length = frame_length;
        }
    }

    /// silk_decode_indices.
    fn decode_indices(&mut self, rc: &mut RangeDecoder, frame_index: usize, decode_lbrr: bool, cond_coding: i32) {
        let vad = self.vad_flags.get(frame_index).copied().unwrap_or(false);
        let ix = if decode_lbrr || vad {
            rc.icdf(&TYPE_OFFSET_VAD_ICDF, 8) + 2
        } else {
            rc.icdf(&TYPE_OFFSET_NO_VAD_ICDF, 8)
        };
        let ind = &mut self.indices;
        ind.signal_type = (ix >> 1) as i8;
        ind.quant_offset_type = (ix & 1) as i8;
        let signal_type = ind.signal_type as usize;

        // Gains
        if cond_coding == CODE_CONDITIONALLY {
            ind.gains_indices[0] = rc.icdf(&DELTA_GAIN_ICDF, 8) as i8;
        } else {
            ind.gains_indices[0] = (rc.icdf(&GAIN_ICDF[signal_type.min(2)], 8) << 3) as i8;
            ind.gains_indices[0] = ind.gains_indices[0].wrapping_add(rc.icdf(&UNIFORM8_ICDF, 8) as i8);
        }
        for i in 1..self.nb_subfr {
            ind.gains_indices[i] = rc.icdf(&DELTA_GAIN_ICDF, 8) as i8;
        }

        // NLSF indices
        let cb = self.nlsf_cb;
        let cb1 = rc.icdf(&cb.cb1_icdf[(signal_type >> 1) * cb.n_vectors..], 8).min(cb.n_vectors - 1);
        ind.nlsf_indices[0] = cb1 as i8;
        let mut ec_ix = [0usize; MAX_LPC_ORDER];
        let mut pred_q8 = [0u8; MAX_LPC_ORDER];
        nlsf_unpack(&mut ec_ix, &mut pred_q8, cb, cb1);
        for i in 0..cb.order {
            let mut ix = rc.icdf(&cb.ec_icdf[ec_ix[i].min(cb.ec_icdf.len() - 1)..], 8) as i32;
            if ix == 0 {
                ix -= rc.icdf(&NLSF_EXT_ICDF, 8) as i32;
            } else if ix == 2 * NLSF_QUANT_MAX_AMPLITUDE {
                ix += rc.icdf(&NLSF_EXT_ICDF, 8) as i32;
            }
            ind.nlsf_indices[i + 1] = (ix - NLSF_QUANT_MAX_AMPLITUDE) as i8;
        }
        ind.nlsf_interp_coef_q2 =
            if self.nb_subfr == MAX_NB_SUBFR { rc.icdf(&NLSF_INTERPOLATION_FACTOR_ICDF, 8) as i8 } else { 4 };

        if ind.signal_type as i32 == TYPE_VOICED {
            // Pitch lags
            let mut decode_absolute = true;
            if cond_coding == CODE_CONDITIONALLY && self.ec_prev_signal_type == TYPE_VOICED {
                let delta = rc.icdf(&PITCH_DELTA_ICDF, 8) as i32;
                if delta > 0 {
                    ind.lag_index = (self.ec_prev_lag_index as i32).wrapping_add(delta - 9) as i16;
                    decode_absolute = false;
                }
            }
            if decode_absolute {
                ind.lag_index = (rc.icdf(&PITCH_LAG_ICDF, 8) as i32 * (self.fs_khz >> 1)) as i16;
                ind.lag_index = ind.lag_index.wrapping_add(rc.icdf(self.pitch_lag_low_bits_icdf, 8) as i16);
            }
            self.ec_prev_lag_index = ind.lag_index;
            ind.contour_index = rc.icdf(self.pitch_contour_icdf, 8) as i8;
            // LTP gains
            ind.per_index = rc.icdf(&LTP_PER_INDEX_ICDF, 8).min(2) as i8;
            let icdf: &[u8] = match ind.per_index {
                0 => &LTP_GAIN_ICDF_0,
                1 => &LTP_GAIN_ICDF_1,
                _ => &LTP_GAIN_ICDF_2,
            };
            for k in 0..self.nb_subfr {
                ind.ltp_index[k] = rc.icdf(icdf, 8) as i8;
            }
            ind.ltp_scale_index =
                if cond_coding == CODE_INDEPENDENTLY { rc.icdf(&LTPSCALE_ICDF, 8) as i8 } else { 0 };
        }
        self.ec_prev_signal_type = ind.signal_type as i32;
        ind.seed = rc.icdf(&UNIFORM4_ICDF, 8) as i8;
    }

    /// silk_decode_parameters.
    fn decode_parameters(&mut self, ctrl: &mut DecCtrl, cond_coding: i32) {
        let order = self.lpc_order;
        gains_dequant(
            &mut ctrl.gains_q16,
            &self.indices.gains_indices,
            &mut self.last_gain_index,
            cond_coding == CODE_CONDITIONALLY,
            self.nb_subfr,
        );
        let mut nlsf_q15 = [0i16; MAX_LPC_ORDER];
        nlsf_decode(&mut nlsf_q15, &self.indices.nlsf_indices, self.nlsf_cb);
        nlsf2a(&mut ctrl.pred_coef_q12[1], &nlsf_q15, order);
        if self.first_frame_after_reset {
            self.indices.nlsf_interp_coef_q2 = 4;
        }
        if self.indices.nlsf_interp_coef_q2 < 4 {
            let c = self.indices.nlsf_interp_coef_q2 as i32;
            let mut nlsf0 = [0i16; MAX_LPC_ORDER];
            for i in 0..order {
                let p = self.prev_nlsf_q15[i] as i32;
                nlsf0[i] = (p + ((c * (nlsf_q15[i] as i32 - p)) >> 2)) as i16;
            }
            nlsf2a(&mut ctrl.pred_coef_q12[0], &nlsf0, order);
        } else {
            ctrl.pred_coef_q12[0] = ctrl.pred_coef_q12[1];
        }
        self.prev_nlsf_q15[..order].copy_from_slice(&nlsf_q15[..order]);
        if self.loss_cnt != 0 {
            bwexpander(&mut ctrl.pred_coef_q12[0][..order], BWE_AFTER_LOSS_Q16);
            bwexpander(&mut ctrl.pred_coef_q12[1][..order], BWE_AFTER_LOSS_Q16);
        }
        if self.indices.signal_type as i32 == TYPE_VOICED {
            decode_pitch(
                self.indices.lag_index,
                self.indices.contour_index,
                &mut ctrl.pitch_l,
                self.fs_khz,
                self.nb_subfr,
            );
            for k in 0..self.nb_subfr {
                let ix = self.indices.ltp_index[k] as u8 as usize;
                let row: &[i8; 5] = match self.indices.per_index {
                    0 => &LTP_GAIN_VQ_0[ix.min(7)],
                    1 => &LTP_GAIN_VQ_1[ix.min(15)],
                    _ => &LTP_GAIN_VQ_2[ix.min(31)],
                };
                for i in 0..LTP_ORDER {
                    ctrl.ltp_coef_q14[k * LTP_ORDER + i] = (row[i] as i16) << 7;
                }
            }
            ctrl.ltp_scale_q14 = LTP_SCALES_TABLE_Q14[(self.indices.ltp_scale_index as u8 as usize).min(2)] as i32;
        } else {
            ctrl.pitch_l = [0; MAX_NB_SUBFR];
            ctrl.ltp_coef_q14 = [0; LTP_ORDER * MAX_NB_SUBFR];
            self.indices.per_index = 0;
            ctrl.ltp_scale_q14 = 0;
        }
    }

    /// silk_decode_core: inverse NSQ (LTP + LPC synthesis).
    fn decode_core(&mut self, ctrl: &mut DecCtrl, xq: &mut [i16], pulses: &[i16]) {
        let ltp_mem = self.ltp_mem_length;
        let fl = self.frame_length;
        let sl = self.subfr_length;
        let order = self.lpc_order;
        let mut s_ltp = [0i16; MAX_LTP_MEM_LENGTH];
        let mut s_ltp_q15 = [0i32; MAX_LTP_MEM_LENGTH + MAX_FRAME_LENGTH];
        let mut res_q14 = [0i32; MAX_SUB_FRAME_LENGTH];
        let mut s_lpc_q14 = [0i32; MAX_SUB_FRAME_LENGTH + MAX_LPC_ORDER];

        let sig = self.indices.signal_type as i32;
        let offset_q10 = QUANTIZATION_OFFSETS_Q10[((sig >> 1) as usize).min(1)]
            [(self.indices.quant_offset_type as usize).min(1)] as i32;
        let nlsf_interpolation_flag = self.indices.nlsf_interp_coef_q2 < 4;

        // Excitation
        let mut rand_seed = self.indices.seed as i32;
        for i in 0..fl {
            rand_seed = silk_rand(rand_seed);
            let mut e = (pulses[i] as i32) << 14;
            if e > 0 {
                e -= QUANT_LEVEL_ADJUST_Q10 << 4;
            } else if e < 0 {
                e += QUANT_LEVEL_ADJUST_Q10 << 4;
            }
            e += offset_q10 << 4;
            if rand_seed < 0 {
                e = -e;
            }
            self.exc_q14[i] = e;
            rand_seed = rand_seed.wrapping_add(pulses[i] as i32);
        }

        s_lpc_q14[..MAX_LPC_ORDER].copy_from_slice(&self.s_lpc_q14_buf);
        let mut pexc = 0usize;
        let mut s_ltp_buf_idx = ltp_mem;
        let max_lag = ltp_mem as i32 - order as i32 - LTP_ORDER as i32 / 2 - 1;
        for k in 0..self.nb_subfr {
            let a_q12 = ctrl.pred_coef_q12[k >> 1];
            let b_off = k * LTP_ORDER;
            let mut signal_type = sig;
            let gain_q16 = ctrl.gains_q16[k];
            let gain_q10 = gain_q16 >> 6;
            let mut inv_gain_q31 = inverse32_varq(gain_q16, 47);
            let gain_adj_q16 = if gain_q16 != self.prev_gain_q16 {
                let g = div32_varq(self.prev_gain_q16, gain_q16, 16);
                for v in s_lpc_q14[..MAX_LPC_ORDER].iter_mut() {
                    *v = smulww(g, *v);
                }
                g
            } else {
                1 << 16
            };
            self.prev_gain_q16 = gain_q16;

            // Avoid abrupt transition from voiced PLC to unvoiced normal decoding
            if self.loss_cnt != 0
                && self.prev_signal_type == TYPE_VOICED
                && sig != TYPE_VOICED
                && k < MAX_NB_SUBFR / 2
            {
                ctrl.ltp_coef_q14[b_off..b_off + LTP_ORDER].fill(0);
                ctrl.ltp_coef_q14[b_off + LTP_ORDER / 2] = 4096; // SILK_FIX_CONST(0.25, 14)
                signal_type = TYPE_VOICED;
                ctrl.pitch_l[k] = self.lag_prev;
            }

            let mut lag = 0usize;
            if signal_type == TYPE_VOICED {
                lag = ctrl.pitch_l[k].clamp(LTP_ORDER as i32 / 2, max_lag.max(2)) as usize;
                if k == 0 || (k == 2 && nlsf_interpolation_flag) {
                    // Re-whitening with the new A coefficients
                    let start_idx = ltp_mem - lag - order - LTP_ORDER / 2;
                    if k == 2 {
                        self.out_buf[ltp_mem..ltp_mem + 2 * sl].copy_from_slice(&xq[..2 * sl]);
                    }
                    lpc_analysis_filter(
                        &mut s_ltp[start_idx..ltp_mem],
                        &self.out_buf[start_idx + k * sl..ltp_mem + k * sl],
                        &a_q12,
                        ltp_mem - start_idx,
                        order,
                    );
                    if k == 0 {
                        // LTP downscaling to reduce inter-packet dependency
                        inv_gain_q31 = smulwb(inv_gain_q31, ctrl.ltp_scale_q14).wrapping_shl(2);
                    }
                    for i in 0..lag + LTP_ORDER / 2 {
                        s_ltp_q15[s_ltp_buf_idx - i - 1] = smulwb(inv_gain_q31, s_ltp[ltp_mem - i - 1] as i32);
                    }
                } else if gain_adj_q16 != 1 << 16 {
                    // Update LTP state when the gain changes
                    for i in 0..lag + LTP_ORDER / 2 {
                        let j = s_ltp_buf_idx - i - 1;
                        s_ltp_q15[j] = smulww(gain_adj_q16, s_ltp_q15[j]);
                    }
                }
            }

            // Long-term prediction
            if signal_type == TYPE_VOICED {
                let b = &ctrl.ltp_coef_q14[b_off..b_off + LTP_ORDER];
                let mut p = s_ltp_buf_idx - lag + LTP_ORDER / 2;
                for i in 0..sl {
                    let mut ltp_pred_q13 = 2;
                    ltp_pred_q13 = smlawb(ltp_pred_q13, s_ltp_q15[p], b[0] as i32);
                    ltp_pred_q13 = smlawb(ltp_pred_q13, s_ltp_q15[p - 1], b[1] as i32);
                    ltp_pred_q13 = smlawb(ltp_pred_q13, s_ltp_q15[p - 2], b[2] as i32);
                    ltp_pred_q13 = smlawb(ltp_pred_q13, s_ltp_q15[p - 3], b[3] as i32);
                    ltp_pred_q13 = smlawb(ltp_pred_q13, s_ltp_q15[p - 4], b[4] as i32);
                    p += 1;
                    res_q14[i] = self.exc_q14[pexc + i].wrapping_add(ltp_pred_q13.wrapping_shl(1));
                    s_ltp_q15[s_ltp_buf_idx] = res_q14[i].wrapping_shl(1);
                    s_ltp_buf_idx += 1;
                }
            } else {
                res_q14[..sl].copy_from_slice(&self.exc_q14[pexc..pexc + sl]);
            }

            // Short-term prediction
            for i in 0..sl {
                let mut pred_q10 = (order >> 1) as i32;
                let base = MAX_LPC_ORDER + i;
                for j in 0..order {
                    pred_q10 = smlawb(pred_q10, s_lpc_q14[base - j - 1], a_q12[j] as i32);
                }
                let v = res_q14[i].saturating_add(lshift_sat32(pred_q10, 4));
                s_lpc_q14[base] = v;
                xq[k * sl + i] = sat16(rshift_round(smulww(v, gain_q10), 8));
            }
            s_lpc_q14.copy_within(sl..sl + MAX_LPC_ORDER, 0);
            pexc += sl;
        }
        self.s_lpc_q14_buf.copy_from_slice(&s_lpc_q14[..MAX_LPC_ORDER]);
    }

    // ---------------------------------------------------------------- PLC (silk/PLC.c)

    fn plc_reset(&mut self) {
        self.plc.pitch_l_q8 = (self.frame_length as i32) << (8 - 1);
        self.plc.prev_gain_q16 = [1 << 16, 1 << 16];
        self.plc.subfr_length = 20;
        self.plc.nb_subfr = 2;
    }

    fn plc(&mut self, ctrl: &mut DecCtrl, frame: &mut [i16], lost: bool) {
        if self.fs_khz != self.plc.fs_khz {
            self.plc_reset();
            self.plc.fs_khz = self.fs_khz;
        }
        if lost {
            self.plc_conceal(ctrl, frame);
            self.loss_cnt += 1;
        } else {
            self.plc_update(ctrl);
        }
    }

    fn plc_update(&mut self, ctrl: &DecCtrl) {
        let nb = self.nb_subfr;
        self.prev_signal_type = self.indices.signal_type as i32;
        let mut ltp_gain_q14 = 0i32;
        if self.indices.signal_type as i32 == TYPE_VOICED {
            let mut j = 0usize;
            while (j * self.subfr_length) < ctrl.pitch_l[nb - 1].max(0) as usize {
                if j == nb {
                    break;
                }
                let off = (nb - 1 - j) * LTP_ORDER;
                let temp: i32 = ctrl.ltp_coef_q14[off..off + LTP_ORDER].iter().map(|&c| c as i32).sum();
                if temp > ltp_gain_q14 {
                    ltp_gain_q14 = temp;
                    self.plc.ltp_coef_q14.copy_from_slice(&ctrl.ltp_coef_q14[off..off + LTP_ORDER]);
                    self.plc.pitch_l_q8 = ctrl.pitch_l[nb - 1 - j].wrapping_shl(8);
                }
                j += 1;
            }
            self.plc.ltp_coef_q14 = [0; LTP_ORDER];
            self.plc.ltp_coef_q14[LTP_ORDER / 2] = ltp_gain_q14 as i16;
            if ltp_gain_q14 < V_PITCH_GAIN_START_MIN_Q14 {
                let scale_q10 = div(V_PITCH_GAIN_START_MIN_Q14 << 10, ltp_gain_q14.max(1));
                for c in self.plc.ltp_coef_q14.iter_mut() {
                    *c = (smulbb(*c as i32, scale_q10) >> 10) as i16;
                }
            } else if ltp_gain_q14 > V_PITCH_GAIN_START_MAX_Q14 {
                let scale_q14 = div(V_PITCH_GAIN_START_MAX_Q14 << 14, ltp_gain_q14.max(1));
                for c in self.plc.ltp_coef_q14.iter_mut() {
                    *c = (smulbb(*c as i32, scale_q14) >> 14) as i16;
                }
            }
        } else {
            self.plc.pitch_l_q8 = smulbb(self.fs_khz, 18) << 8;
            self.plc.ltp_coef_q14 = [0; LTP_ORDER];
        }
        let order = self.lpc_order;
        self.plc.prev_lpc_q12[..order].copy_from_slice(&ctrl.pred_coef_q12[1][..order]);
        self.plc.prev_ltp_scale_q14 = ctrl.ltp_scale_q14 as i16;
        self.plc.prev_gain_q16 = [ctrl.gains_q16[nb - 2], ctrl.gains_q16[nb - 1]];
        self.plc.subfr_length = self.subfr_length;
        self.plc.nb_subfr = nb;
    }

    fn plc_conceal(&mut self, ctrl: &mut DecCtrl, frame: &mut [i16]) {
        let ltp_mem = self.ltp_mem_length;
        let fl = self.frame_length;
        let sl = self.subfr_length;
        let nb = self.nb_subfr;
        let order = self.lpc_order;
        let mut s_ltp = [0i16; MAX_LTP_MEM_LENGTH];
        let mut s_ltp_q14 = [0i32; MAX_LTP_MEM_LENGTH + MAX_FRAME_LENGTH];
        let prev_gain_q10 = [self.plc.prev_gain_q16[0] >> 6, self.plc.prev_gain_q16[1] >> 6];

        if self.first_frame_after_reset {
            self.plc.prev_lpc_q12 = [0; MAX_LPC_ORDER];
        }

        // Energies of the last two subframes' excitation
        let mut exc_buf = [0i16; 2 * MAX_SUB_FRAME_LENGTH];
        for k in 0..2 {
            for i in 0..sl {
                let e = self.exc_q14[(i + (k + nb - 2) * sl).min(MAX_FRAME_LENGTH - 1)];
                exc_buf[k * sl + i] = sat16(smulww(e, prev_gain_q10[k]) >> 8);
            }
        }
        let (energy1, shift1) = sum_sqr_shift(&exc_buf[..sl]);
        let (energy2, shift2) = sum_sqr_shift(&exc_buf[sl..2 * sl]);
        let rand_off = if (energy1 >> shift2) < (energy2 >> shift1) {
            ((self.plc.nb_subfr as isize - 1) * self.plc.subfr_length as isize - RAND_BUF_SIZE as isize).max(0)
        } else {
            (self.plc.nb_subfr as isize * self.plc.subfr_length as isize - RAND_BUF_SIZE as isize).max(0)
        } as usize;
        let rand_off = rand_off.min(MAX_FRAME_LENGTH - RAND_BUF_SIZE);

        let mut rand_scale_q14 = self.plc.rand_scale_q14;
        let att = (self.loss_cnt.clamp(0, 1)) as usize;
        let harm_gain_q15 = HARM_ATT_Q15[att];
        let mut rand_gain_q15 = if self.prev_signal_type == TYPE_VOICED {
            PLC_RAND_ATTENUATE_V_Q15[att]
        } else {
            PLC_RAND_ATTENUATE_UV_Q15[att]
        };

        // LPC concealment: bandwidth-expand the previous LPC
        bwexpander(&mut self.plc.prev_lpc_q12[..order], BWE_COEF_Q16);
        let a_q12 = self.plc.prev_lpc_q12;

        if self.loss_cnt == 0 {
            rand_scale_q14 = 1 << 14;
            if self.prev_signal_type == TYPE_VOICED {
                for i in 0..LTP_ORDER {
                    rand_scale_q14 = rand_scale_q14.wrapping_sub(self.plc.ltp_coef_q14[i]);
                }
                rand_scale_q14 = rand_scale_q14.max(3277);
                rand_scale_q14 =
                    (smulbb(rand_scale_q14 as i32, self.plc.prev_ltp_scale_q14 as i32) >> 14) as i16;
            } else {
                let inv_gain_q30 = lpc_inverse_pred_gain(&self.plc.prev_lpc_q12[..order]);
                let mut down_scale_q30 = ((1i32 << 30) >> LOG2_INV_LPC_GAIN_HIGH_THRES).min(inv_gain_q30);
                down_scale_q30 = ((1i32 << 30) >> LOG2_INV_LPC_GAIN_LOW_THRES).max(down_scale_q30);
                down_scale_q30 <<= LOG2_INV_LPC_GAIN_HIGH_THRES;
                rand_gain_q15 = smulwb(down_scale_q30, rand_gain_q15) >> 14;
            }
        }

        let mut rand_seed = self.plc.rand_seed;
        let max_lag = (ltp_mem as i32 - order as i32 - LTP_ORDER as i32 / 2 - 1).max(2);
        let mut lag = rshift_round(self.plc.pitch_l_q8, 8).clamp(2, max_lag) as usize;
        let mut s_ltp_buf_idx = ltp_mem;

        // Rewhiten the LTP state
        let idx = ltp_mem - lag - order - LTP_ORDER / 2;
        lpc_analysis_filter(&mut s_ltp[idx..ltp_mem], &self.out_buf[idx..ltp_mem], &a_q12, ltp_mem - idx, order);
        let inv_gain_q30 = inverse32_varq(self.plc.prev_gain_q16[1], 46).min(i32::MAX >> 1);
        for i in idx + order..ltp_mem {
            s_ltp_q14[i] = smulwb(inv_gain_q30, s_ltp[i] as i32);
        }

        // LTP synthesis
        for _k in 0..nb {
            let b = self.plc.ltp_coef_q14;
            let mut p = s_ltp_buf_idx - lag + LTP_ORDER / 2;
            for _ in 0..sl {
                let mut ltp_pred_q12 = 2;
                ltp_pred_q12 = smlawb(ltp_pred_q12, s_ltp_q14[p], b[0] as i32);
                ltp_pred_q12 = smlawb(ltp_pred_q12, s_ltp_q14[p - 1], b[1] as i32);
                ltp_pred_q12 = smlawb(ltp_pred_q12, s_ltp_q14[p - 2], b[2] as i32);
                ltp_pred_q12 = smlawb(ltp_pred_q12, s_ltp_q14[p - 3], b[3] as i32);
                ltp_pred_q12 = smlawb(ltp_pred_q12, s_ltp_q14[p - 4], b[4] as i32);
                p += 1;
                rand_seed = silk_rand(rand_seed);
                let ridx = ((rand_seed >> 25) & RAND_BUF_MASK) as usize;
                s_ltp_q14[s_ltp_buf_idx] =
                    smlawb(ltp_pred_q12, self.exc_q14[rand_off + ridx], rand_scale_q14 as i32).wrapping_shl(2);
                s_ltp_buf_idx += 1;
            }
            // Gradually reduce LTP gain
            for c in self.plc.ltp_coef_q14.iter_mut() {
                *c = (smulbb(harm_gain_q15, *c as i32) >> 15) as i16;
            }
            if LIBOPUS_1_4_PLC || self.indices.signal_type as i32 != TYPE_NO_VOICE_ACTIVITY {
                // Gradually reduce excitation gain
                rand_scale_q14 = (smulbb(rand_scale_q14 as i32, rand_gain_q15) >> 15) as i16;
            }
            // Slowly increase pitch lag
            self.plc.pitch_l_q8 = smlawb(self.plc.pitch_l_q8, self.plc.pitch_l_q8, PITCH_DRIFT_FAC_Q16);
            self.plc.pitch_l_q8 = self.plc.pitch_l_q8.min(smulbb(MAX_PITCH_LAG_MS, self.fs_khz) << 8);
            lag = rshift_round(self.plc.pitch_l_q8, 8).clamp(2, max_lag) as usize;
        }

        // LPC synthesis
        let base = ltp_mem - MAX_LPC_ORDER;
        s_ltp_q14[base..ltp_mem].copy_from_slice(&self.s_lpc_q14_buf);
        for i in 0..fl {
            let mut pred_q10 = (order >> 1) as i32;
            let b = base + MAX_LPC_ORDER + i;
            for j in 0..order {
                pred_q10 = smlawb(pred_q10, s_ltp_q14[b - j - 1], a_q12[j] as i32);
            }
            let v = s_ltp_q14[b].saturating_add(lshift_sat32(pred_q10, 4));
            s_ltp_q14[b] = v;
            frame[i] = sat16(rshift_round(smulww(v, prev_gain_q10[1]), 8));
        }
        self.s_lpc_q14_buf.copy_from_slice(&s_ltp_q14[base + fl..base + fl + MAX_LPC_ORDER]);

        self.plc.rand_seed = rand_seed;
        self.plc.rand_scale_q14 = rand_scale_q14;
        ctrl.pitch_l = [lag as i32; MAX_NB_SUBFR];
    }

    /// silk_PLC_glue_frames.
    fn plc_glue_frames(&mut self, frame: &mut [i16]) {
        if self.loss_cnt != 0 {
            let (e, s) = sum_sqr_shift(frame);
            self.plc.conc_energy = e;
            self.plc.conc_energy_shift = s;
            self.plc.last_frame_lost = true;
        } else {
            if self.plc.last_frame_lost {
                let (mut energy, energy_shift) = sum_sqr_shift(frame);
                if energy_shift > self.plc.conc_energy_shift {
                    self.plc.conc_energy >>= (energy_shift - self.plc.conc_energy_shift).min(31);
                } else if energy_shift < self.plc.conc_energy_shift {
                    energy >>= (self.plc.conc_energy_shift - energy_shift).min(31);
                }
                if energy > self.plc.conc_energy {
                    let lz = clz32(self.plc.conc_energy) - 1;
                    self.plc.conc_energy = shl(self.plc.conc_energy, lz);
                    energy >>= (24 - lz).clamp(0, 31);
                    let frac_q24 = div(self.plc.conc_energy, energy.max(1));
                    let mut gain_q16 = sqrt_approx(frac_q24) << 4;
                    let mut slope_q16 = div((1i32 << 16) - gain_q16, frame.len() as i32);
                    slope_q16 = slope_q16.wrapping_shl(2);
                    for x in frame.iter_mut() {
                        *x = smulwb(gain_q16, *x as i32) as i16;
                        gain_q16 = gain_q16.wrapping_add(slope_q16);
                        if gain_q16 > 1 << 16 {
                            break;
                        }
                    }
                }
            }
            self.plc.last_frame_lost = false;
        }
    }

    // ---------------------------------------------------------------- CNG (silk/CNG.c)

    fn cng_reset(&mut self) {
        let step = div(i16::MAX as i32, self.lpc_order as i32 + 1);
        let mut acc = 0i32;
        for i in 0..self.lpc_order {
            acc += step;
            self.cng.smth_nlsf_q15[i] = acc as i16;
        }
        self.cng.smth_gain_q16 = 0;
        self.cng.rand_seed = 3176576;
    }

    fn cng(&mut self, ctrl: &DecCtrl, frame: &mut [i16]) {
        let order = self.lpc_order;
        let length = frame.len();
        if self.fs_khz != self.cng.fs_khz {
            self.cng_reset();
            self.cng.fs_khz = self.fs_khz;
        }
        if self.loss_cnt == 0 && self.prev_signal_type == TYPE_NO_VOICE_ACTIVITY {
            // Smoothing of LSFs
            for i in 0..order {
                let s = self.cng.smth_nlsf_q15[i] as i32;
                self.cng.smth_nlsf_q15[i] =
                    (s + smulwb(self.prev_nlsf_q15[i] as i32 - s, CNG_NLSF_SMTH_Q16)) as i16;
            }
            // Subframe with the highest gain
            let mut max_gain_q16 = 0;
            let mut subfr = 0;
            for i in 0..self.nb_subfr {
                if ctrl.gains_q16[i] > max_gain_q16 {
                    max_gain_q16 = ctrl.gains_q16[i];
                    subfr = i;
                }
            }
            let sl = self.subfr_length;
            let nb = self.nb_subfr;
            self.cng.exc_buf_q14.copy_within(0..(nb - 1) * sl, sl);
            self.cng.exc_buf_q14[..sl].copy_from_slice(&self.exc_q14[subfr * sl..subfr * sl + sl]);
            // Smooth gains
            for i in 0..nb {
                self.cng.smth_gain_q16 = self.cng.smth_gain_q16.wrapping_add(smulwb(
                    ctrl.gains_q16[i].wrapping_sub(self.cng.smth_gain_q16),
                    CNG_GAIN_SMTH_Q16,
                ));
                // libopus ≥ 1.4: adapt faster when the smoothed gain is 3 dB above this subframe's
                if LIBOPUS_1_4_PLC && smulww(self.cng.smth_gain_q16, CNG_GAIN_SMTH_THRESHOLD_Q16) > ctrl.gains_q16[i] {
                    self.cng.smth_gain_q16 = ctrl.gains_q16[i];
                }
            }
        }

        if self.loss_cnt != 0 {
            let mut sig_q14 = [0i32; MAX_FRAME_LENGTH + MAX_LPC_ORDER];
            let mut gain_q16 = smulww(self.plc.rand_scale_q14 as i32, self.plc.prev_gain_q16[1]);
            if gain_q16 >= (1 << 21) || self.cng.smth_gain_q16 > (1 << 23) {
                gain_q16 = smultt(gain_q16, gain_q16);
                gain_q16 = smultt(self.cng.smth_gain_q16, self.cng.smth_gain_q16).wrapping_sub(gain_q16.wrapping_shl(5));
                gain_q16 = sqrt_approx(gain_q16).wrapping_shl(16);
            } else {
                gain_q16 = smulww(gain_q16, gain_q16);
                gain_q16 = smulww(self.cng.smth_gain_q16, self.cng.smth_gain_q16).wrapping_sub(gain_q16.wrapping_shl(5));
                gain_q16 = sqrt_approx(gain_q16).wrapping_shl(8);
            }
            let gain_q10 = gain_q16 >> 6;

            // Excitation
            let mut exc_mask = CNG_BUF_MASK_MAX;
            while exc_mask > length {
                exc_mask >>= 1;
            }
            let mut seed = self.cng.rand_seed;
            for i in 0..length {
                seed = silk_rand(seed);
                let idx = ((seed >> 24) as usize) & exc_mask;
                sig_q14[MAX_LPC_ORDER + i] = self.cng.exc_buf_q14[idx];
            }
            self.cng.rand_seed = seed;

            let mut a_q12 = [0i16; MAX_LPC_ORDER];
            nlsf2a(&mut a_q12, &self.cng.smth_nlsf_q15, order);

            sig_q14[..MAX_LPC_ORDER].copy_from_slice(&self.cng.synth_state);
            for i in 0..length {
                let b = MAX_LPC_ORDER + i;
                let mut pred_q10 = (order >> 1) as i32;
                for j in 0..order {
                    pred_q10 = smlawb(pred_q10, sig_q14[b - j - 1], a_q12[j] as i32);
                }
                sig_q14[b] = sig_q14[b].saturating_add(lshift_sat32(pred_q10, 4));
                let add = sat16(rshift_round(smulww(sig_q14[b], gain_q10), 8)) as i32;
                frame[i] = sat16(frame[i] as i32 + add);
            }
            self.cng.synth_state.copy_from_slice(&sig_q14[length..length + MAX_LPC_ORDER]);
        } else {
            self.cng.synth_state[..order].fill(0);
        }
    }

    // ---------------------------------------------------------------- frame (silk/decode_frame.c)

    /// silk_decode_frame: decodes (or conceals) one frame into `out[..frame_length]`.
    fn decode_frame(&mut self, rc: Option<&mut RangeDecoder>, out: &mut [i16], lost: bool, cond_coding: i32) -> usize {
        let l = self.frame_length;
        let mut ctrl = DecCtrl::default();
        let out = &mut out[..l];
        match rc {
            Some(rc) if !lost => {
                let mut pulses = [0i16; MAX_FRAME_LENGTH];
                let fi = self.n_frames_decoded;
                self.decode_indices(rc, fi, false, cond_coding);
                decode_pulses(
                    rc,
                    &mut pulses,
                    self.indices.signal_type as i32,
                    self.indices.quant_offset_type as i32,
                    l,
                );
                self.decode_parameters(&mut ctrl, cond_coding);
                self.decode_core(&mut ctrl, out, &pulses);
                self.plc(&mut ctrl, out, false);
                self.loss_cnt = 0;
                self.prev_signal_type = self.indices.signal_type as i32;
                self.first_frame_after_reset = false;
            }
            _ => {
                self.indices.signal_type = self.prev_signal_type as i8;
                self.plc(&mut ctrl, out, true);
            }
        }
        // Update the output buffer
        let mv_len = self.ltp_mem_length - l;
        self.out_buf.copy_within(l..l + mv_len, 0);
        self.out_buf[mv_len..mv_len + l].copy_from_slice(out);
        self.cng(&ctrl, out);
        self.plc_glue_frames(out);
        self.lag_prev = ctrl.pitch_l[self.nb_subfr - 1];
        l
    }
}

/// silk_gains_dequant.
fn gains_dequant(gain_q16: &mut [i32; MAX_NB_SUBFR], ind: &[i8; MAX_NB_SUBFR], prev_ind: &mut i8, conditional: bool, nb_subfr: usize) {
    for k in 0..nb_subfr {
        let mut p = *prev_ind as i32;
        if k == 0 && !conditional {
            p = (ind[k] as i32).max(p - 16);
        } else {
            let ind_tmp = ind[k] as i32 + MIN_DELTA_GAIN_QUANT;
            let thr = 2 * MAX_DELTA_GAIN_QUANT - N_LEVELS_QGAIN + p;
            if ind_tmp > thr {
                p += (ind_tmp << 1) - thr;
            } else {
                p += ind_tmp;
            }
        }
        p = (p as i8 as i32).clamp(0, N_LEVELS_QGAIN - 1);
        *prev_ind = p as i8;
        gain_q16[k] = log2lin((smulwb(GAIN_INV_SCALE_Q16, p) + GAIN_OFFSET).min(3967));
    }
}

/// silk_decode_pitch.
fn decode_pitch(lag_index: i16, contour_index: i8, pitch_lags: &mut [i32; MAX_NB_SUBFR], fs_khz: i32, nb_subfr: usize) {
    let min_lag = 2 * fs_khz;
    let max_lag = 18 * fs_khz;
    let lag = min_lag + lag_index as i32;
    let ci = contour_index as u8 as usize;
    for k in 0..nb_subfr.min(MAX_NB_SUBFR) {
        let d = if fs_khz == 8 {
            if nb_subfr == MAX_NB_SUBFR { CB_LAGS_STAGE2[k][ci.min(10)] } else { CB_LAGS_STAGE2_10_MS[k.min(1)][ci.min(2)] }
        } else if nb_subfr == MAX_NB_SUBFR {
            CB_LAGS_STAGE3[k][ci.min(33)]
        } else {
            CB_LAGS_STAGE3_10_MS[k.min(1)][ci.min(11)]
        };
        pitch_lags[k] = limit(lag + d as i32, min_lag, max_lag);
    }
}

/// silk_decode_pulses (with silk_shell_decoder and silk_decode_signs).
fn decode_pulses(rc: &mut RangeDecoder, pulses: &mut [i16; MAX_FRAME_LENGTH], signal_type: i32, quant_offset_type: i32, frame_length: usize) {
    let rate_level = rc.icdf(&RATE_LEVELS_ICDF[((signal_type >> 1) as usize).min(1)], 8).min(N_RATE_LEVELS - 1);
    let mut iter = frame_length >> 4;
    if iter * SHELL_CODEC_FRAME_LENGTH < frame_length {
        iter += 1;
    }
    let iter = iter.min(MAX_NB_SHELL_BLOCKS);
    let mut sum_pulses = [0usize; MAX_NB_SHELL_BLOCKS];
    let mut n_lshifts = [0usize; MAX_NB_SHELL_BLOCKS];
    for i in 0..iter {
        sum_pulses[i] = rc.icdf(&PULSES_PER_BLOCK_ICDF[rate_level], 8);
        while sum_pulses[i] == SILK_MAX_PULSES + 1 {
            n_lshifts[i] += 1;
            let tab = &PULSES_PER_BLOCK_ICDF[N_RATE_LEVELS - 1][(n_lshifts[i] == 10) as usize..];
            sum_pulses[i] = rc.icdf(tab, 8);
            if n_lshifts[i] > 10 {
                break; // unreachable with the shifted table; a guard against looping forever
            }
        }
        sum_pulses[i] = sum_pulses[i].min(SILK_MAX_PULSES);
    }
    // Shell decoding
    for i in 0..iter {
        let blk = &mut pulses[i * SHELL_CODEC_FRAME_LENGTH..(i + 1) * SHELL_CODEC_FRAME_LENGTH];
        if sum_pulses[i] > 0 {
            shell_decoder(blk, rc, sum_pulses[i]);
        } else {
            blk.fill(0);
        }
    }
    // LSB decoding
    for i in 0..iter {
        if n_lshifts[i] > 0 {
            let nls = n_lshifts[i];
            for k in 0..SHELL_CODEC_FRAME_LENGTH {
                let p = &mut pulses[i * SHELL_CODEC_FRAME_LENGTH + k];
                let mut abs_q = *p as i32;
                for _ in 0..nls {
                    abs_q = (abs_q << 1) + rc.icdf(&LSB_ICDF, 8) as i32;
                }
                *p = abs_q as i16;
            }
            sum_pulses[i] |= nls << 5;
        }
    }
    // Signs
    let mut icdf = [0u8, 0u8];
    let base = 7 * ((quant_offset_type + (signal_type << 1)) as usize).min(5);
    let icdf_ptr = &SIGN_ICDF[base..base + 7];
    let len = ((frame_length + SHELL_CODEC_FRAME_LENGTH / 2) >> 4).min(MAX_NB_SHELL_BLOCKS);
    for i in 0..len {
        let p = sum_pulses[i];
        if p > 0 {
            icdf[0] = icdf_ptr[(p & 0x1F).min(6)];
            for q in pulses[i * SHELL_CODEC_FRAME_LENGTH..(i + 1) * SHELL_CODEC_FRAME_LENGTH].iter_mut() {
                if *q > 0 {
                    let s = rc.icdf(&icdf, 8) as i16;
                    *q = q.wrapping_mul((s << 1) - 1);
                }
            }
        }
    }
}

fn shell_decoder(pulses0: &mut [i16], rc: &mut RangeDecoder, pulses4: usize) {
    fn split(rc: &mut RangeDecoder, p: usize, table: &[u8]) -> (usize, usize) {
        if p > 0 {
            let p = p.min(16);
            let c1 = rc.icdf(&table[SHELL_CODE_TABLE_OFFSETS[p] as usize..], 8).min(p);
            (c1, p - c1)
        } else {
            (0, 0)
        }
    }
    let mut pulses3 = [0usize; 2];
    let mut pulses2 = [0usize; 4];
    let mut pulses1 = [0usize; 8];
    (pulses3[0], pulses3[1]) = split(rc, pulses4, &SHELL_CODE_TABLE3);
    for j in 0..2 {
        (pulses2[2 * j], pulses2[2 * j + 1]) = split(rc, pulses3[j], &SHELL_CODE_TABLE2);
        for m in 0..2 {
            let i1 = 2 * j + m;
            (pulses1[2 * i1], pulses1[2 * i1 + 1]) = split(rc, pulses2[i1], &SHELL_CODE_TABLE1);
            for n in 0..2 {
                let i0 = 2 * i1 + n;
                let (a, b) = split(rc, pulses1[i0], &SHELL_CODE_TABLE0);
                pulses0[2 * i0] = a as i16;
                pulses0[2 * i0 + 1] = b as i16;
            }
        }
    }
}

// ----------------------------------------------------------------------------------------------------------------
// Stereo (silk/stereo_decode_pred.c, stereo_MS_to_LR.c)
// ----------------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct StereoState {
    pred_prev_q13: [i16; 2],
    s_mid: [i16; 2],
    s_side: [i16; 2],
}

fn stereo_decode_pred(rc: &mut RangeDecoder, pred_q13: &mut [i32; 2]) {
    let n = rc.icdf(&STEREO_PRED_JOINT_ICDF, 8).min(24);
    let mut ix = [[0usize; 3]; 2];
    ix[0][2] = n / 5;
    ix[1][2] = n - 5 * ix[0][2];
    for row in ix.iter_mut() {
        row[0] = rc.icdf(&UNIFORM3_ICDF, 8).min(2);
        row[1] = rc.icdf(&UNIFORM5_ICDF, 8).min(4);
    }
    for n in 0..2 {
        ix[n][0] += 3 * ix[n][2];
        let low_q13 = STEREO_PRED_QUANT_Q13[ix[n][0]] as i32;
        let step_q13 = smulwb(STEREO_PRED_QUANT_Q13[ix[n][0] + 1] as i32 - low_q13, 6554); // 0.5/5 in Q16
        pred_q13[n] = smlabb(low_q13, step_q13, 2 * ix[n][1] as i32 + 1);
    }
    pred_q13[0] -= pred_q13[1];
}

/// silk_stereo_MS_to_LR; x1/x2 hold 2 history samples followed by `frame_length` new ones.
fn stereo_ms_to_lr(state: &mut StereoState, x1: &mut [i16], x2: &mut [i16], pred_q13: &[i32; 2], fs_khz: usize, frame_length: usize) {
    x1[..2].copy_from_slice(&state.s_mid);
    x2[..2].copy_from_slice(&state.s_side);
    state.s_mid.copy_from_slice(&x1[frame_length..frame_length + 2]);
    state.s_side.copy_from_slice(&x2[frame_length..frame_length + 2]);

    let mut pred0_q13 = state.pred_prev_q13[0] as i32;
    let mut pred1_q13 = state.pred_prev_q13[1] as i32;
    let interp = (STEREO_INTERP_LEN_MS * fs_khz).min(frame_length);
    let denom_q16 = div(1 << 16, (STEREO_INTERP_LEN_MS * fs_khz).max(1) as i32);
    let delta0_q13 = rshift_round(smulbb(pred_q13[0] - state.pred_prev_q13[0] as i32, denom_q16), 16);
    let delta1_q13 = rshift_round(smulbb(pred_q13[1] - state.pred_prev_q13[1] as i32, denom_q16), 16);
    let mut step = |n: usize, p0: i32, p1: i32| {
        let mut sum = ((x1[n] as i32 + x1[n + 2] as i32).wrapping_add((x1[n + 1] as i32) << 1)) << 9;
        sum = smlawb((x2[n + 1] as i32) << 8, sum, p0);
        sum = smlawb(sum, (x1[n + 1] as i32) << 11, p1);
        x2[n + 1] = sat16(rshift_round(sum, 8));
    };
    for n in 0..interp {
        pred0_q13 += delta0_q13;
        pred1_q13 += delta1_q13;
        step(n, pred0_q13, pred1_q13);
    }
    for n in interp..frame_length {
        step(n, pred_q13[0], pred_q13[1]);
    }
    state.pred_prev_q13 = [pred_q13[0] as i16, pred_q13[1] as i16];

    for n in 0..frame_length {
        let sum = x1[n + 1] as i32 + x2[n + 1] as i32;
        let diff = x1[n + 1] as i32 - x2[n + 1] as i32;
        x1[n + 1] = sat16(sum);
        x2[n + 1] = sat16(diff);
    }
}

// ----------------------------------------------------------------------------------------------------------------
// Public API (silk/dec_API.c)
// ----------------------------------------------------------------------------------------------------------------

/// The per-call control of `SilkDecoder::decode` (the relevant fields of libopus' silk_DecControlStruct).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SilkCtl {
    /// Output channels (1 or 2).
    pub channels_api: usize,
    /// Channels coded in the stream (1 or 2).
    pub channels_internal: usize,
    /// 8000, 12000 or 16000.
    pub internal_rate: u32,
    /// The Opus frame's duration: 10, 20, 40 or 60 (0 is taken as 10, as libopus does on loss).
    pub payload_ms: u32,
}

/// libopus' silk_decoder super-struct, output always at 48 kHz.
pub struct SilkDecoder {
    ch: [ChannelState; 2],
    stereo: StereoState,
    n_channels_api: usize,
    n_channels_internal: usize,
    prev_decode_only_middle: bool,
    /// Per internal channel: 2 history samples + one frame.
    tmp: [[i16; MAX_FRAME_LENGTH + 2]; 2],
    /// Resampler output for one channel (20 ms at 48 kHz).
    res: [i16; 960],
}

impl Default for SilkDecoder {
    fn default() -> Self { Self::new() }
}

impl SilkDecoder {
    /// silk_InitDecoder on zeroed memory (API rate 48000).
    pub fn new() -> Self {
        SilkDecoder {
            ch: [ChannelState::new(), ChannelState::new()],
            stereo: StereoState::default(),
            n_channels_api: 0,
            n_channels_internal: 0,
            prev_decode_only_middle: false,
            tmp: [[0; MAX_FRAME_LENGTH + 2]; 2],
            res: [0; 960],
        }
    }

    /// silk_InitDecoder again (OPUS_RESET_STATE). As in libopus, the remembered API/internal channel counts survive.
    pub fn reset(&mut self) {
        self.ch[0].reinit();
        self.ch[1].reinit();
        self.stereo = StereoState::default();
        self.prev_decode_only_middle = false;
    }

    /// = silk_Decode(): one internal frame (10 or 20 ms), resampled to 48 kHz and written interleaved
    /// (`channels_api`) into `out`; returns the samples per channel written. `lost` = packet-loss concealment
    /// (`rc` is then ignored and may be None). `new_packet` = first call for this Opus frame.
    pub fn decode(
        &mut self,
        rc: Option<&mut RangeDecoder>,
        lost: bool,
        new_packet: bool,
        ctl: &SilkCtl,
        out: &mut [i16],
    ) -> Result<usize, ()> {
        let nci = ctl.channels_internal;
        let api = ctl.channels_api;
        if !(1..=2).contains(&nci) || !(1..=2).contains(&api) {
            return Err(());
        }
        let fs_khz_dec = ((ctl.internal_rate >> 10) + 1) as i32;
        if !matches!(fs_khz_dec, 8 | 12 | 16) || !matches!(ctl.internal_rate, 8000 | 12000 | 16000) {
            return Err(());
        }
        let (frames_per_packet, nb_subfr) = match ctl.payload_ms {
            0 | 10 => (1, 2),
            20 => (1, 4),
            40 => (2, 4),
            60 => (3, 4),
            _ => return Err(()),
        };
        let mut rc = rc;
        if !lost && rc.is_none() {
            return Err(());
        }

        if new_packet {
            for n in 0..nci {
                self.ch[n].n_frames_decoded = 0;
            }
        }
        // Mono -> stereo transition in the bitstream: init the second channel
        if nci > self.n_channels_internal {
            self.ch[1].reinit();
        }
        let stereo_to_mono =
            nci == 1 && self.n_channels_internal == 2 && ctl.internal_rate as i32 == 1000 * self.ch[0].fs_khz;

        if self.ch[0].n_frames_decoded == 0 {
            for n in 0..nci {
                let c = &mut self.ch[n];
                c.n_frames_per_packet = frames_per_packet;
                c.nb_subfr = nb_subfr;
                c.set_fs(fs_khz_dec, API_RATE);
            }
        }
        // Sanity (only misuse can break these: e.g. changing the channel count inside a packet)
        let fl = self.ch[0].frame_length;
        let fs0 = self.ch[0].fs_khz;
        for n in 0..nci {
            let c = &self.ch[n];
            if c.fs_khz != fs0
                || c.frame_length != fl
                || fl == 0
                || c.lpc_order != c.nlsf_cb.order
                || c.ltp_mem_length < fl
                || c.nb_subfr < 2
            {
                return Err(());
            }
        }
        let n_out = fl * 48 / fs0 as usize;
        if out.len() < n_out * api {
            return Err(());
        }

        if api == 2 && nci == 2 && (self.n_channels_api == 1 || self.n_channels_internal == 1) {
            self.stereo.pred_prev_q13 = [0; 2];
            self.stereo.s_side = [0; 2];
            self.ch[1].resampler = self.ch[0].resampler;
        }
        self.n_channels_api = api;
        self.n_channels_internal = nci;

        let mut ms_pred_q13 = [0i32; 2];
        let mut decode_only_middle = false;
        if !lost && self.ch[0].n_frames_decoded == 0 {
            let r = rc.as_deref_mut().ok_or(())?;
            // VAD and LBRR flags
            for n in 0..nci {
                let c = &mut self.ch[n];
                for i in 0..c.n_frames_per_packet {
                    c.vad_flags[i] = r.bit_logp(1);
                }
                c.lbrr_flag = r.bit_logp(1);
            }
            for n in 0..nci {
                let c = &mut self.ch[n];
                c.lbrr_flags = [false; 3];
                if c.lbrr_flag {
                    if c.n_frames_per_packet == 1 {
                        c.lbrr_flags[0] = true;
                    } else {
                        let tab: &[u8] =
                            if c.n_frames_per_packet == 2 { &LBRR_FLAGS_2_ICDF } else { &LBRR_FLAGS_3_ICDF };
                        let sym = r.icdf(tab, 8) + 1;
                        for i in 0..c.n_frames_per_packet {
                            c.lbrr_flags[i] = (sym >> i) & 1 != 0;
                        }
                    }
                }
            }
            // Regular decoding: skip all LBRR data
            for i in 0..self.ch[0].n_frames_per_packet {
                for n in 0..nci {
                    if self.ch[n].lbrr_flags[i] {
                        let mut pulses = [0i16; MAX_FRAME_LENGTH];
                        if nci == 2 && n == 0 {
                            stereo_decode_pred(r, &mut ms_pred_q13);
                            if !self.ch[1].lbrr_flags[i] {
                                decode_only_middle = r.icdf(&STEREO_ONLY_CODE_MID_ICDF, 8) != 0;
                            }
                        }
                        let c = &mut self.ch[n];
                        let cond = if i > 0 && c.lbrr_flags[i - 1] { CODE_CONDITIONALLY } else { CODE_INDEPENDENTLY };
                        c.decode_indices(r, i, true, cond);
                        decode_pulses(
                            r,
                            &mut pulses,
                            c.indices.signal_type as i32,
                            c.indices.quant_offset_type as i32,
                            c.frame_length,
                        );
                    }
                }
            }
        }

        // Mid/side predictor
        if nci == 2 {
            if !lost {
                let r = rc.as_deref_mut().ok_or(())?;
                stereo_decode_pred(r, &mut ms_pred_q13);
                let fi = self.ch[0].n_frames_decoded;
                if !self.ch[1].vad_flags.get(fi).copied().unwrap_or(false) {
                    decode_only_middle = r.icdf(&STEREO_ONLY_CODE_MID_ICDF, 8) != 0;
                } else {
                    decode_only_middle = false;
                }
            } else {
                ms_pred_q13 = [self.stereo.pred_prev_q13[0] as i32, self.stereo.pred_prev_q13[1] as i32];
            }
        }

        // Reset the side channel's prediction memory for the first frame with side coding
        if nci == 2 && !decode_only_middle && self.prev_decode_only_middle {
            let c = &mut self.ch[1];
            c.out_buf = [0; OUT_BUF_LEN];
            c.s_lpc_q14_buf = [0; MAX_LPC_ORDER];
            c.lag_prev = 100;
            c.last_gain_index = 10;
            c.prev_signal_type = TYPE_NO_VOICE_ACTIVITY;
            c.first_frame_after_reset = true;
        }

        let has_side = if !lost { !decode_only_middle } else { !self.prev_decode_only_middle };
        let mut n_dec = 0usize;
        for n in 0..nci {
            if n == 0 || has_side {
                let frame_index = self.ch[0].n_frames_decoded as isize - n as isize;
                let cond = if frame_index <= 0 {
                    CODE_INDEPENDENTLY
                } else if n > 0 && self.prev_decode_only_middle {
                    CODE_INDEPENDENTLY_NO_LTP_SCALING
                } else {
                    CODE_CONDITIONALLY
                };
                n_dec = self.ch[n].decode_frame(rc.as_deref_mut(), &mut self.tmp[n][2..], lost, cond);
            } else {
                self.tmp[n][2..2 + n_dec].fill(0);
            }
            self.ch[n].n_frames_decoded += 1;
        }

        if api == 2 && nci == 2 {
            let (t0, t1) = self.tmp.split_at_mut(1);
            stereo_ms_to_lr(&mut self.stereo, &mut t0[0], &mut t1[0], &ms_pred_q13, fs0 as usize, n_dec);
        } else {
            let t = &mut self.tmp[0];
            t[..2].copy_from_slice(&self.stereo.s_mid);
            self.stereo.s_mid.copy_from_slice(&t[n_dec..n_dec + 2]);
        }

        // Resample to 48 kHz and interleave
        for n in 0..api.min(nci) {
            let input = &self.tmp[n][1..1 + n_dec];
            if api == 2 {
                self.ch[n].resampler.process(&mut self.res[..n_out], input);
                for i in 0..n_out {
                    out[n + 2 * i] = self.res[i];
                }
            } else {
                self.ch[n].resampler.process(&mut out[..n_out], input);
            }
        }
        // Two-channel output from a mono stream
        if api == 2 && nci == 1 {
            if stereo_to_mono {
                // Resample the right channel for a newly collapsed stereo stream
                let input = &self.tmp[0][1..1 + n_dec];
                self.ch[1].resampler.process(&mut self.res[..n_out], input);
                for i in 0..n_out {
                    out[1 + 2 * i] = self.res[i];
                }
            } else {
                for i in 0..n_out {
                    out[1 + 2 * i] = out[2 * i];
                }
            }
        }

        if lost {
            for i in 0..self.n_channels_internal {
                self.ch[i].last_gain_index = 10;
            }
        } else {
            self.prev_decode_only_middle = decode_only_middle;
        }
        Ok(n_out)
    }

    /// The pitch lag of the last frame at 48 kHz, 0 if it was not voiced (silk_DecControlStruct.prevPitchLag).
    pub fn prev_pitch_lag(&self) -> i32 {
        let c = &self.ch[0];
        if c.prev_signal_type == TYPE_VOICED && matches!(c.fs_khz, 8 | 12 | 16) {
            c.lag_prev * [6, 4, 3][((c.fs_khz - 8) >> 2) as usize]
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn icdf_ok(t: &[u8]) -> bool { t.windows(2).all(|w| w[0] >= w[1]) && *t.last().unwrap() == 0 }

    #[test]
    fn icdf_tables_are_monotone() {
        let tabs: [&[u8]; 24] = [
            &STEREO_PRED_JOINT_ICDF, &STEREO_ONLY_CODE_MID_ICDF, &LBRR_FLAGS_2_ICDF, &LBRR_FLAGS_3_ICDF, &LSB_ICDF,
            &LTPSCALE_ICDF, &TYPE_OFFSET_VAD_ICDF, &TYPE_OFFSET_NO_VAD_ICDF, &NLSF_INTERPOLATION_FACTOR_ICDF,
            &UNIFORM3_ICDF, &UNIFORM4_ICDF, &UNIFORM5_ICDF, &UNIFORM6_ICDF, &UNIFORM8_ICDF, &NLSF_EXT_ICDF,
            &DELTA_GAIN_ICDF, &PITCH_LAG_ICDF, &PITCH_DELTA_ICDF, &PITCH_CONTOUR_ICDF, &PITCH_CONTOUR_NB_ICDF,
            &PITCH_CONTOUR_10_MS_ICDF, &PITCH_CONTOUR_10_MS_NB_ICDF, &LTP_PER_INDEX_ICDF, &LTP_GAIN_ICDF_2,
        ];
        for t in tabs {
            assert!(icdf_ok(t));
        }
        assert!(icdf_ok(&LTP_GAIN_ICDF_0) && icdf_ok(&LTP_GAIN_ICDF_1));
        for t in GAIN_ICDF.iter() {
            assert!(icdf_ok(t));
        }
        for t in PULSES_PER_BLOCK_ICDF.iter() {
            assert!(icdf_ok(t));
        }
        for t in RATE_LEVELS_ICDF.iter() {
            assert!(icdf_ok(t));
        }
        for tab in [&SHELL_CODE_TABLE0, &SHELL_CODE_TABLE1, &SHELL_CODE_TABLE2, &SHELL_CODE_TABLE3] {
            for p in 1..=16usize {
                let o = SHELL_CODE_TABLE_OFFSETS[p] as usize;
                assert!(icdf_ok(&tab[o..o + p + 1]), "shell table segment {p}");
            }
        }
        for cb in [&NLSF_CB_NB_MB, &NLSF_CB_WB] {
            assert!(icdf_ok(&cb.cb1_icdf[..32]) && icdf_ok(&cb.cb1_icdf[32..]));
            for s in cb.ec_icdf.chunks(9) {
                assert!(icdf_ok(s));
            }
        }
        for s in SIGN_ICDF.chunks(7) {
            assert!(s.iter().all(|&v| v > 0));
        }
    }

    /// The codebook vectors increase, and the stored weights equal RFC 6716 §4.2.7.5.3's formula.
    #[test]
    fn nlsf_codebooks_consistent() {
        for cb in [&NLSF_CB_NB_MB, &NLSF_CB_WB] {
            let d = cb.order;
            for v in 0..cb.n_vectors {
                let c = &cb.cb1_nlsf_q8[v * d..v * d + d];
                assert!(c.windows(2).all(|w| w[0] < w[1]), "vector {v}");
                for k in 0..d {
                    let prev = if k == 0 { 0 } else { c[k - 1] as i32 };
                    let next = if k + 1 == d { 256 } else { c[k + 1] as i32 };
                    let w2 = (1024 / (c[k] as i32 - prev) + 1024 / (next - c[k] as i32)) << 16;
                    let i = 32 - (w2 as u32).leading_zeros() as i32;
                    let f = (w2 >> (i - 8)) & 127;
                    let y = (if i & 1 != 0 { 32768 } else { 46214 }) >> ((32 - i) >> 1);
                    let w = y + ((213 * f * y) >> 16);
                    assert_eq!(w, cb.cb1_wght_q9[v * d + k] as i32, "order {d} vector {v} k {k}");
                }
            }
        }
    }

    #[test]
    fn resampler_ratio() {
        let mut r = Resampler::zero();
        r.init(16000, 48000);
        assert_eq!((r.inv_ratio_q16, r.input_delay), (43691, 7));
        r.init(12000, 48000);
        assert_eq!((r.inv_ratio_q16, r.input_delay), (32768, 4));
        r.init(8000, 48000);
        assert_eq!((r.inv_ratio_q16, r.input_delay), (21846, 0));
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 16) as u32
        }
    }

    /// Random bytes and random (valid and invalid) controls never panic, and outputs are filled.
    #[test]
    fn garbage_never_panics() {
        let mut rng = Rng(0x1234_5678_9abc_def1);
        let mut dec = SilkDecoder::new();
        let mut out = vec![0i16; 960 * 2];
        let rates = [8000u32, 12000, 16000, 44100];
        let mss = [10u32, 20, 40, 60, 0, 30];
        for iter in 0..20000 {
            let len = (rng.next() % 200) as usize;
            let data: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
            let ctl = SilkCtl {
                channels_api: 1 + (rng.next() % 2) as usize,
                channels_internal: 1 + (rng.next() % 2) as usize,
                internal_rate: rates[(rng.next() % if iter % 50 == 0 { 4 } else { 3 }) as usize],
                payload_ms: mss[(rng.next() % if iter % 50 == 1 { 6 } else { 4 }) as usize],
            };
            let frames = match ctl.payload_ms { 40 => 2, 60 => 3, _ => 1 };
            let mut r = RangeDecoder::new(&data);
            let lost_pkt = rng.next() % 8 == 0;
            for f in 0..frames {
                let lost = lost_pkt || rng.next() % 50 == 0;
                let res = dec.decode(if lost { None } else { Some(&mut r) }, lost, f == 0, &ctl, &mut out);
                if let Ok(n) = res {
                    assert!(n == 480 || n == 960);
                }
            }
            if rng.next() % 500 == 0 {
                dec.reset();
            }
        }
        // Misuse: more calls than frames, channel changes inside a packet
        let data = [0x55u8; 64];
        let mut r = RangeDecoder::new(&data);
        let c1 = SilkCtl { channels_api: 2, channels_internal: 1, internal_rate: 16000, payload_ms: 20 };
        let c2 = SilkCtl { channels_internal: 2, ..c1 };
        for i in 0..10 {
            let _ = dec.decode(Some(&mut r), false, i == 0, if i % 3 == 0 { &c1 } else { &c2 }, &mut out);
        }
        assert!(dec.decode(Some(&mut r), false, false, &c1, &mut out[..10]).is_err());
    }

    #[test]
    fn plc_from_cold_start() {
        let mut dec = SilkDecoder::new();
        let mut out = vec![0i16; 1920];
        for ms in [10, 20, 40, 60] {
            for rate in [8000, 12000, 16000] {
                let ctl = SilkCtl { channels_api: 2, channels_internal: 2, internal_rate: rate, payload_ms: ms };
                assert!(dec.decode(None, true, true, &ctl, &mut out).is_ok());
            }
        }
    }
}
