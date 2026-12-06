//! AMR-WB / G.722.2 (3GPP TS 26.190, floating point): 320-sample frames at 16 kHz in nine modes (6.60 … 23.85 kbit/s).
//! The core codes 0–6.4 kHz at 12.8 kHz: per frame 16 ISFs (split multistage VQ with 1st-order MA prediction),
//! per 64-sample subframe a fractional pitch lag (with an optional low-pass on the adaptive vector), an algebraic
//! codebook of 1–6 pulses per track, vector-quantized gains, noise / pitch enhancement and LP synthesis; the output is
//! de-emphasized, high-passed and resampled 5/4 to 16 kHz, and the 6.4–7 kHz band is filled with shaped noise.
//! Comfort noise (SID frames, DTX) follows TS 26.193.
use super::celp;
use super::wb_tab::*;

const ORDER: usize = 16;
const ORDER_16K: usize = 20;
const HB_FIR: usize = 30;
const UPS_FIR: usize = 12;
const UPS_MEM: usize = 2 * UPS_FIR;
const MIN_ISF_SPACING: f32 = 128.0 / 32768.0;
const PRED_FACTOR: f32 = 1.0 / 3.0;
const MIN_ENERGY: f32 = -14.0;
const ENERGY_MEAN: f32 = 30.0;
const PREEMPH_FAC: f32 = 0.68;
const DTX_HIST: usize = 8;
const DTX_MAX_EMPTY: i32 = 50;
const DTX_ELAPSED: i32 = 30;
const DTX_HANG: i32 = 7;
const ISF_DITH_GAP: f32 = 448.0 / 32768.0;
const ISF_DITH_FAC_LOW: f32 = 256.0 / 32768.0;
const ISF_DITH_FAC_STEP: f32 = 2.0 / 32768.0;
const CN_DITH_GAIN_FAC: f32 = 150.0 / 512.0;
const CN_LOG_EN_INIT: f32 = 3500.0 / 512.0;
const CN_LOG_EN_HIST_INIT: f32 = (3500 >> 3) as f32 / 128.0;
const CN_LOG_EN_MUTE_STEP: f32 = 1.0 / 8.0;
const CN_SEED_INIT: i16 = 21845;
const CN_HF_GAIN_FAC: f32 = 0.25;
const SFR: usize = 64;
const SFR16: usize = 80;
const P_DELAY_MAX: usize = 231;
const P_DELAY_MIN: i32 = 34;
const EXC_AT: usize = P_DELAY_MAX + ORDER + 1;
const EXC_LEN: usize = P_DELAY_MAX + ORDER + 2 + SFR;
const HPF_31_GAIN: f32 = 0.989_501_953;
const HPF_400_GAIN: f32 = 0.893_554_687;

const M6K60: usize = 0;
const M8K85: usize = 1;
const M23K85: usize = 8;
const MSID: usize = 9;

/// Payload bytes after the one-byte header, by frame type (storage format, RFC 4867).
pub const FRAME_BYTES: [usize; 16] = [17, 23, 32, 36, 40, 46, 50, 58, 60, 5, 0, 0, 0, 0, 0, 0];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rx { SpeechGood, SpeechLost, SpeechBad, SidFirst, SidUpdate, SidBad, NoData }
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dtx { Speech, Dtx, Mute }

fn order_table(mode: usize) -> &'static [u16] {
    match mode {
        0 => &ORDER_MODE_6K60, 1 => &ORDER_MODE_8K85, 2 => &ORDER_MODE_12K65, 3 => &ORDER_MODE_14K25, 4 => &ORDER_MODE_15K85,
        5 => &ORDER_MODE_18K25, 6 => &ORDER_MODE_19K85, 7 => &ORDER_MODE_23K05, _ => &ORDER_MODE_23K85,
    }
}
fn row<T: Copy>(t: &[T], w: usize, i: usize) -> &[T] { let i = i.min(t.len() / w - 1); &t[i * w..i * w + w] }
fn noise_gen(seed: &mut i16) -> i16 { *seed = (*seed as i32).wrapping_mul(31821).wrapping_add(13849) as i16; *seed }

pub struct AmrWb {
    prm: [u16; 56], // vad, isp_id[7], per subframe: adap, ltp, vq_gain, hb_gain, pul_ih[4], pul_il[4]
    mode: usize,
    isf_cur: [f32; ORDER],
    isf_q_past: [f32; ORDER],
    isf_past_final: [f32; ORDER],
    isp: [[f64; ORDER]; 4],
    isp_sub4_past: [f64; ORDER],
    lp_coef: [[f32; ORDER]; 4],
    base_pitch_lag: i32,
    pitch_lag_int: i32,
    exc: [f32; EXC_LEN],
    pitch_vector: [f32; SFR],
    fixed_vector: [f32; SFR],
    prediction_error: [f32; 4],
    pitch_gain: [f32; 6],
    fixed_gain: [f32; 2],
    tilt_coef: f32,
    prev_ir_filter_nr: u8,
    prev_tr_gain: f32,
    samples_az: [f32; ORDER + SFR],
    samples_up: [f32; UPS_MEM + SFR],
    samples_hb: [f32; ORDER_16K + SFR16],
    hpf_31_mem: [f32; 2],
    hpf_400_mem: [f32; 2],
    demph_mem: f32,
    bpf_6_7_mem: [f32; HB_FIR],
    lpf_7_mem: [f32; HB_FIR],
    hf_seed: i16,
    first_frame: bool,
    // comfort noise
    dtx_state: Dtx,
    since_last_sid: i32,
    sid_period_inv: f32,
    cn_log_en: f32,
    cn_log_en_old: f32,
    cn_isf: [f32; ORDER],
    cn_isf_old: [f32; ORDER],
    cn_seed: i16,
    cn_dither_seed: i16,
    cn_dith: bool,
    isf_hist: [[f32; ORDER]; DTX_HIST],
    log_en_hist: [f32; DTX_HIST],
    hist_ptr: usize,
    hangover_count: i32,
    dec_ana_elapsed: i32,
    hangover_added: bool,
    sid_frame: bool,
    valid_data: bool,
    data_updated: bool,
    vad_hist: i32,
}

impl AmrWb {
    pub fn new() -> Box<AmrWb> {
        let mut isf = [0f32; ORDER];
        for i in 0..ORDER { isf[i] = ISF_INIT[i] as f32 / 32768.0; }
        Box::new(AmrWb {
            prm: [0; 56], mode: 0, isf_cur: [0.0; ORDER], isf_q_past: [0.0; ORDER], isf_past_final: isf,
            isp: [[0.0; ORDER]; 4], isp_sub4_past: [0.0; ORDER], lp_coef: [[0.0; ORDER]; 4], base_pitch_lag: 0, pitch_lag_int: 0,
            exc: [0.0; EXC_LEN], pitch_vector: [0.0; SFR], fixed_vector: [0.0; SFR], prediction_error: [MIN_ENERGY; 4],
            pitch_gain: [0.0; 6], fixed_gain: [0.0; 2], tilt_coef: 0.0, prev_ir_filter_nr: 0, prev_tr_gain: 0.0,
            samples_az: [0.0; ORDER + SFR], samples_up: [0.0; UPS_MEM + SFR], samples_hb: [0.0; ORDER_16K + SFR16],
            hpf_31_mem: [0.0; 2], hpf_400_mem: [0.0; 2], demph_mem: 0.0, bpf_6_7_mem: [0.0; HB_FIR], lpf_7_mem: [0.0; HB_FIR],
            hf_seed: 21845, first_frame: true, dtx_state: Dtx::Speech, since_last_sid: 0, sid_period_inv: 0.25,
            cn_log_en: CN_LOG_EN_INIT, cn_log_en_old: CN_LOG_EN_INIT, cn_isf: isf, cn_isf_old: isf, cn_seed: CN_SEED_INIT,
            cn_dither_seed: CN_SEED_INIT, cn_dith: false, isf_hist: [isf; DTX_HIST], log_en_hist: [CN_LOG_EN_HIST_INIT; DTX_HIST],
            hist_ptr: 0, hangover_count: DTX_HANG, dec_ana_elapsed: 32767, hangover_added: false, sid_frame: false,
            valid_data: false, data_updated: false, vad_hist: 0,
        })
    }

    /// Moves the noise generators on past frames a seek skipped: `noisy` frames that drew high-band noise (320 draws
    /// each) of which `cn` were comfort noise (256 more), so a decode started part way into a file draws the same
    /// noise as one from the start.
    pub fn skip_noise(&mut self, noisy: u64, cn: u64) {
        fn jump(seed: &mut i16, steps: u64) {
            // x -> a·x + c (mod 2^16), composed with itself by squaring
            let (mut a, mut c) = (31821u32, 13849u32);
            let (mut ra, mut rc) = (1u32, 0u32);
            let mut n = steps;
            while n > 0 {
                if n & 1 != 0 { ra = ra.wrapping_mul(a) & 0xFFFF; rc = (rc.wrapping_mul(a).wrapping_add(c)) & 0xFFFF; }
                c = (c.wrapping_mul(a).wrapping_add(c)) & 0xFFFF;
                a = a.wrapping_mul(a) & 0xFFFF;
                n >>= 1;
            }
            *seed = ((ra.wrapping_mul(*seed as u16 as u32).wrapping_add(rc)) & 0xFFFF) as u16 as i16;
        }
        jump(&mut self.hf_seed, noisy.saturating_mul(320));
        jump(&mut self.cn_seed, cn.saturating_mul(256));
    }

    /// Starts in comfort-noise mode (a seek landing inside a silent stretch), so no-data frames keep making noise.
    pub fn start_in_dtx(&mut self) { self.dtx_state = Dtx::Dtx; }

    fn decode_isf(&mut self) {
        let p = self.prm;
        let s = 1.0 / 32768.0;
        let q = &mut self.isf_cur;
        let d1 = row(&DICO1_ISF, 9, p[1] as usize);
        let d2 = row(&DICO2_ISF, 7, p[2] as usize);
        for i in 0..9 { q[i] = d1[i] as f32 * s; }
        for i in 0..7 { q[i + 9] = d2[i] as f32 * s; }
        if self.mode == M6K60 {
            let a = row(&DICO21_ISF_36B, 5, p[3] as usize);
            let b = row(&DICO22_ISF_36B, 4, p[4] as usize);
            let c = row(&DICO23_ISF_36B, 7, p[5] as usize);
            for i in 0..5 { q[i] += a[i] as f32 * s; }
            for i in 0..4 { q[i + 5] += b[i] as f32 * s; }
            for i in 0..7 { q[i + 9] += c[i] as f32 * s; }
        } else {
            let t: [(&[i16], usize, usize); 5] = [(&DICO21_ISF, 3, 0), (&DICO22_ISF, 3, 3), (&DICO23_ISF, 3, 6), (&DICO24_ISF, 3, 9), (&DICO25_ISF, 4, 12)];
            for (k, (tab, w, at)) in t.iter().enumerate() {
                let r = row(tab, *w, p[3 + k] as usize);
                for i in 0..*w { q[at + i] += r[i] as f32 * s; }
            }
        }
        for i in 0..ORDER {
            let tmp = q[i];
            q[i] += ISF_MEAN[i] as f32 * s + PRED_FACTOR * self.isf_q_past[i];
            self.isf_q_past[i] = tmp;
        }
    }

    fn decode_pitch_vector(&mut self, sf: usize) {
        let b = 8 + 12 * sf;
        let idx = self.prm[b] as i32;
        let (mut li, lf);
        if self.mode <= M8K85 {
            if sf == 0 || (sf == 2 && self.mode != M6K60) {
                if idx < 116 { li = (idx + 69) >> 1; lf = (idx - (li << 1) + 68) * 2; } else { li = idx - 24; lf = 0; }
                self.base_pitch_lag = (li - 8 - (lf < 0) as i32).clamp(P_DELAY_MIN, P_DELAY_MAX as i32 - 15);
            } else {
                li = (idx + 1) >> 1;
                lf = (idx - (li << 1)) * 2;
                li += self.base_pitch_lag;
            }
        } else if sf == 0 || sf == 2 {
            if idx < 376 { li = (idx + 137) >> 2; lf = idx - (li << 2) + 136; }
            else if idx < 440 { li = (idx + 257 - 376) >> 1; lf = (idx - (li << 1) + 256 - 376) * 2; }
            else { li = idx - 280; lf = 0; }
            self.base_pitch_lag = (li - 8 - (lf < 0) as i32).clamp(P_DELAY_MIN, P_DELAY_MAX as i32 - 15);
        } else {
            li = (idx + 1) >> 2;
            lf = idx - (li << 2);
            li += self.base_pitch_lag;
        }
        let li = li.clamp(1, P_DELAY_MAX as i32);
        // the comb of the pitch sharpening uses the lag rounded the reference's way (x.5 down, x.75 up)
        self.pitch_lag_int = (li - (lf <= -2) as i32).max(1);
        let l = (li + (lf > 0) as i32) as usize;
        let frac = (lf + if lf > 0 { 0 } else { 4 }).clamp(0, 4) as usize;
        celp::interpolate(&mut self.exc, EXC_AT, EXC_AT + 1 - l, &AC_INTER, 4, frac, ORDER, SFR + 1);
        if self.prm[b + 1] != 0 {
            self.pitch_vector.copy_from_slice(&self.exc[EXC_AT..EXC_AT + SFR]);
        } else {
            for i in 0..SFR {
                let e = &self.exc;
                self.pitch_vector[i] = 0.18 * e[EXC_AT + i - 1] + 0.64 * e[EXC_AT + i] + 0.18 * e[EXC_AT + i + 1];
            }
            self.exc[EXC_AT..EXC_AT + SFR].copy_from_slice(&self.pitch_vector);
        }
    }

    fn decode_fixed_vector(&mut self, sf: usize) {
        let b = 8 + 12 * sf;
        let hi = |i: usize| self.prm[b + 4 + i] as i32;
        let lo = |i: usize| self.prm[b + 8 + i] as i32;
        let mut sig = [[0i32; 6]; 4];
        fn bs(x: i32, lsb: i32, len: i32) -> i32 { (x >> lsb) & ((1 << len) - 1) }
        fn bp(x: i32, p: i32) -> i32 { (x >> p) & 1 }
        fn d1(out: &mut [i32], code: i32, m: i32, off: i32) { let pos = bs(code, 0, m) + off; out[0] = if bp(code, m) != 0 { -pos } else { pos }; }
        fn d2(out: &mut [i32], code: i32, m: i32, off: i32) {
            let p0 = bs(code, m, m) + off;
            let p1 = bs(code, 0, m) + off;
            out[0] = if bp(code, 2 * m) != 0 { -p0 } else { p0 };
            out[1] = if bp(code, 2 * m) != 0 { -p1 } else { p1 };
            if p0 > p1 { out[1] = -out[1]; }
        }
        fn d3(out: &mut [i32], code: i32, m: i32, off: i32) {
            let half = bp(code, 2 * m - 1) << (m - 1);
            d2(out, bs(code, 0, 2 * m - 1), m - 1, off + half);
            d1(&mut out[2..], bs(code, 2 * m, m + 1), m, off);
        }
        fn d4(out: &mut [i32], code: i32, m: i32, off: i32) {
            let bo = 1 << (m - 1);
            match bs(code, 4 * m - 2, 2) {
                0 => {
                    let half = bp(code, 4 * m - 3) << (m - 1);
                    let sub = bp(code, 2 * m - 3) << (m - 2);
                    d2(out, bs(code, 0, 2 * m - 3), m - 2, off + half + sub);
                    d2(&mut out[2..], bs(code, 2 * m - 2, 2 * m - 1), m - 1, off + half);
                }
                1 => { d1(out, bs(code, 3 * m - 2, m), m - 1, off); d3(&mut out[1..], bs(code, 0, 3 * m - 2), m - 1, off + bo); }
                2 => { d2(out, bs(code, 2 * m - 1, 2 * m - 1), m - 1, off); d2(&mut out[2..], bs(code, 0, 2 * m - 1), m - 1, off + bo); }
                _ => { d3(out, bs(code, m, 3 * m - 2), m - 1, off); d1(&mut out[3..], bs(code, 0, m), m - 1, off + bo); }
            }
        }
        fn d5(out: &mut [i32], code: i32, m: i32, off: i32) {
            let half = bp(code, 5 * m - 1) << (m - 1);
            d3(out, bs(code, 2 * m + 1, 3 * m - 2), m - 1, off + half);
            d2(&mut out[3..], bs(code, 0, 2 * m + 1), m, off);
        }
        fn d6(out: &mut [i32], code: i32, m: i32, off: i32) {
            let bo = 1 << (m - 1);
            let more = bp(code, 6 * m - 5) << (m - 1);
            let other = bo - more;
            match bs(code, 6 * m - 4, 2) {
                0 => { d1(out, bs(code, 0, m), m - 1, off + more); d5(&mut out[1..], bs(code, m, 5 * m - 5), m - 1, off + more); }
                1 => { d1(out, bs(code, 0, m), m - 1, off + other); d5(&mut out[1..], bs(code, m, 5 * m - 5), m - 1, off + more); }
                2 => { d2(out, bs(code, 0, 2 * m - 1), m - 1, off + other); d4(&mut out[2..], bs(code, 2 * m - 1, 4 * m - 4), m - 1, off + more); }
                _ => { d3(out, bs(code, 3 * m - 2, 3 * m - 2), m - 1, off); d3(&mut out[3..], bs(code, 0, 3 * m - 2), m - 1, off + bo); }
            }
        }
        match self.mode {
            0 => for i in 0..2 { d1(&mut sig[i], lo(i), 5, 1) },
            1 => for i in 0..4 { d1(&mut sig[i], lo(i), 4, 1) },
            2 => for i in 0..4 { d2(&mut sig[i], lo(i), 4, 1) },
            3 => { for i in 0..2 { d3(&mut sig[i], lo(i), 4, 1) } for i in 2..4 { d2(&mut sig[i], lo(i), 4, 1) } }
            4 => for i in 0..4 { d3(&mut sig[i], lo(i), 4, 1) },
            5 => for i in 0..4 { d4(&mut sig[i], lo(i) + (hi(i) << 14), 4, 1) },
            6 => { for i in 0..2 { d5(&mut sig[i], lo(i) + (hi(i) << 10), 4, 1) } for i in 2..4 { d4(&mut sig[i], lo(i) + (hi(i) << 14), 4, 1) } }
            _ => for i in 0..4 { d6(&mut sig[i], lo(i) + (hi(i) << 11), 4, 1) },
        }
        let spacing = if self.mode == M6K60 { 2 } else { 4 };
        self.fixed_vector = [0.0; SFR];
        for i in 0..4 {
            for j in 0..PULSES_NB_PER_MODE_TR[self.mode.min(8) * 4 + i] as usize {
                let s = sig[i][j];
                let pos = (s.unsigned_abs() as usize).saturating_sub(1) * spacing + i;
                if pos < SFR { self.fixed_vector[pos] += if s < 0 { -1.0 } else { 1.0 }; }
            }
        }
    }

    fn anti_sparseness(&mut self, buf: &mut [f32; SFR]) -> bool {
        if self.mode > M8K85 { return false; }
        let mut nr: u8 = if self.pitch_gain[0] < 0.6 { 0 } else if self.pitch_gain[0] < 0.9 { 1 } else { 2 };
        if self.fixed_gain[0] > 3.0 * self.fixed_gain[1] {
            if nr < 2 { nr += 1; }
        } else {
            if self.pitch_gain.iter().filter(|&&g| g < 0.6).count() > 2 { nr = 0; }
            if nr > self.prev_ir_filter_nr + 1 { nr -= 1; }
        }
        self.prev_ir_filter_nr = nr;
        nr += (self.mode == M8K85) as u8;
        if nr < 2 {
            let coef: &[f32] = if nr == 0 { &IR_FILTER_STR } else { &IR_FILTER_MID };
            buf.fill(0.0);
            for i in 0..SFR {
                if self.fixed_vector[i] != 0.0 { let t = *buf; celp::circ_add(buf, &t, coef, i, self.fixed_vector[i], SFR); }
            }
            return true;
        }
        false
    }

    fn synthesis(&mut self, sf: usize, exc_out: &mut [f32; SFR], gain: f32, fixed: &[f32; SFR]) {
        let pg = self.pitch_gain[0];
        for i in 0..SFR { exc_out[i] = pg * self.pitch_vector[i] + gain * fixed[i]; }
        if pg > 0.5 && self.mode <= M8K85 {
            let energy = celp::dot(exc_out, exc_out);
            // the reference adds the pitch vector at 1/8 scale: gain*gain/4 of a vector shifted down by 3 bits
            let pf = pg * pg / 32.0;
            for i in 0..SFR { exc_out[i] += pf * self.pitch_vector[i]; }
            celp::scale_to_energy(exc_out, energy);
        }
        self.samples_az[ORDER..].copy_from_slice(exc_out);
        let lp = self.lp_coef[sf];
        celp::lp_synth(&mut self.samples_az, ORDER, &lp, SFR);
    }

    /// Extends 16 ISFs (in 1/32768 of 12.8 kHz, the 16th undoubled) to the 20 of the 16 kHz high-band filter
    /// (TS 26.190 §6.3.2.3), in the reference's units: 16384 = 6400 Hz.
    fn extrapolate_isf(f: &[f32; ORDER]) -> [f32; ORDER_16K] {
        let mut h = [0f32; ORDER_16K];
        for i in 0..ORDER { h[i] = f[i] * 32768.0; }
        h[ORDER_16K - 1] = h[ORDER - 1];
        let mut diff = [0f32; ORDER - 2];
        for i in 1..ORDER - 1 { diff[i - 1] = h[i] - h[i - 1]; }
        let mean = diff[2..ORDER - 2].iter().sum::<f32>() / 12.0;
        let corr = |lag: usize| -> f32 { (7..ORDER - 2).map(|i| { let p = (diff[i] - mean) * (diff[i - lag] - mean); p * p }).sum() };
        let c = [corr(2), corr(3), corr(4)];
        let mut mc = if c[0] > c[1] { 0 } else { 1 };
        if c[2] > c[mc] { mc = 2; }
        let mc = mc + 1;
        for i in ORDER - 1..ORDER_16K - 1 { h[i] = h[i - 1] + h[i - 1 - mc] - h[i - 2 - mc]; }
        // stretch the new ones so the last lands near 7600 Hz
        let top = ((h[2] - h[3] - h[4]) / 6.0 + 20390.0).min(19456.0);
        let span = h[ORDER_16K - 2] - h[ORDER - 2];
        let coeff = if span != 0.0 { (top - h[ORDER - 2]) / span } else { 1.0 };
        let mut d = [0f32; ORDER_16K - ORDER];
        for i in ORDER - 1..ORDER_16K - 1 { d[i - (ORDER - 1)] = coeff * (h[i] - h[i - 1]); }
        // ISF(n) and ISF(n-2) at least 500 Hz apart
        for i in ORDER..ORDER_16K - 1 {
            let (a, b) = (i - (ORDER - 1), i - ORDER);
            if d[a] + d[b] < 1280.0 { if d[a] > d[b] { d[b] = 1280.0 - d[a]; } else { d[a] = 1280.0 - d[b]; } }
        }
        for i in ORDER - 1..ORDER_16K - 1 { h[i] = h[i - 1] + d[i - (ORDER - 1)]; }
        // 12.8 kHz → 16 kHz scale (all but the last, which is the reflection-like term, doubled when used)
        for v in h[..ORDER_16K - 1].iter_mut() { *v *= 0.8; }
        for v in h.iter_mut() { *v /= 32768.0; }
        h
    }

    fn subframe_output(&mut self, sf: usize, out: &mut [f32], synth_exc: &[f32; SFR], hb_idx: usize, vad: bool, hf_gain: f32) {
        // de-emphasis into the upsampler's buffer, then the 50 Hz high-pass
        let mut m = self.demph_mem;
        for i in 0..SFR { m = self.samples_az[ORDER + i] + m * PREEMPH_FAC; self.samples_up[UPS_MEM + i] = m; }
        self.demph_mem = m;
        celp::order2(&mut self.samples_up[UPS_MEM..], &HPF_ZEROS, &HPF_31_POLES, HPF_31_GAIN, &mut self.hpf_31_mem);
        // 12.8 → 16 kHz
        let mut ip = 0usize;
        let mut o = 0usize;
        for _ in 0..SFR16 / 5 {
            out[o] = self.samples_up[UPS_FIR + ip];
            o += 1;
            for k in 0..4 {
                out[o] = celp::dot(&self.samples_up[1 + ip..1 + ip + UPS_MEM], &UPSAMPLE_FIR[k * UPS_MEM..k * UPS_MEM + UPS_MEM]);
                ip += 1;
                o += 1;
            }
        }
        // the high band's gain: from the 23.85 kbit/s index, else from the synthesis' tilt
        let mut hp = [0f32; SFR];
        hp.copy_from_slice(&self.samples_up[UPS_MEM..]);
        celp::order2(&mut hp, &HPF_ZEROS, &HPF_400_POLES, HPF_400_GAIN, &mut self.hpf_400_mem);
        let hb_gain = if self.mode == M23K85 {
            QUA_HB_GAIN[hb_idx & 15] as f32 / 16384.0
        } else {
            let t = celp::dot(&hp[..SFR - 1], &hp[1..]);
            let e = celp::dot(&hp, &hp);
            let tilt = if t > 0.0 && e > 0.0 { t / e } else { 0.0 };
            ((1.0 - tilt) * if vad { 1.0 } else { 1.25 }).clamp(0.1, 1.0)
        };
        let g = hb_gain * hf_gain;
        let mut hb = [0f32; SFR16];
        for v in hb.iter_mut() { *v = (noise_gen(&mut self.hf_seed) >> 3) as f32; }
        // the noise takes the excitation's energy; the reference computes twice the scale in a 16-bit fraction,
        // so it saturates at 0.5 (loud passages get a quieter high band)
        let (ee, eh) = (celp::dot(synth_exc, synth_exc), celp::dot(&hb, &hb));
        let s = if eh > 0.0 { (ee / eh).sqrt().min(0.5) } else { 0.0 };
        for v in hb.iter_mut() { *v *= s * g; }
        // the high band's synthesis filter
        let mut a = [0f32; ORDER_16K];
        let order;
        if self.mode == M6K60 {
            // ISFs interpolated from the last frame's toward this one's, extended to 20 (the 16th undoubled)
            let f = ISFP_INTER[sf];
            let mut cur = [0f32; ORDER];
            for i in 0..ORDER { cur[i] = self.isf_past_final[i] * (1.0 - f) + self.isf_cur[i] * f; }
            cur[ORDER - 1] *= 0.5;
            let mut e = Self::extrapolate_isf(&cur);
            e[ORDER_16K - 1] *= 2.0;
            let mut isp = [0f64; ORDER_16K];
            celp::lsf2lsp(&e, &mut isp);
            celp::isp2lpc(&isp, &mut a, ORDER_16K);
            let mut fac = 0.9f32;
            for v in a.iter_mut() { *v *= fac; fac *= 0.9; }
            order = ORDER_16K;
        } else {
            let mut fac = 0.6f32;
            for i in 0..ORDER { a[i] = self.lp_coef[sf][i] * fac; fac *= 0.6; }
            order = ORDER;
        }
        self.samples_hb[ORDER_16K..].copy_from_slice(&hb);
        celp::lp_synth(&mut self.samples_hb, ORDER_16K, &a[..order], SFR16);
        // 6–7 kHz band-pass (and the 7 kHz low-pass at 23.85)
        let fir = |coef: &[f32], mem: &mut [f32; HB_FIR], x: &[f32], y: &mut [f32; SFR16]| {
            let mut d = [0f32; SFR16 + HB_FIR];
            d[..HB_FIR].copy_from_slice(mem);
            d[HB_FIR..].copy_from_slice(x);
            for i in 0..SFR16 { y[i] = celp::dot(&d[i..i + HB_FIR + 1], coef); }
            mem.copy_from_slice(&d[SFR16..]);
        };
        let mut hs = [0f32; SFR16];
        let src: [f32; SFR16] = self.samples_hb[ORDER_16K..].try_into().unwrap();
        fir(&BPF_6_7_COEF, &mut self.bpf_6_7_mem, &src, &mut hs);
        if self.mode == M23K85 { let t = hs; fir(&LPF_7_COEF, &mut self.lpf_7_mem, &t, &mut hs); }
        for i in 0..SFR16 { out[i] = (out[i] + hs[i]) * (1.0 / 32768.0); }
        // shift the histories
        self.exc.copy_within(SFR..SFR + EXC_AT, 0);
        self.pitch_gain.copy_within(0..5, 1);
        self.fixed_gain[1] = self.fixed_gain[0];
        self.samples_az.copy_within(SFR.., 0);
        self.samples_up.copy_within(SFR.., 0);
        self.samples_hb.copy_within(SFR16.., 0);
    }

    // ---- comfort noise ----

    fn dtx_handler(&mut self, rx: Rx) -> Dtx {
        let mut ns;
        if matches!(rx, Rx::SidFirst | Rx::SidUpdate | Rx::SidBad) || (self.dtx_state != Dtx::Speech && matches!(rx, Rx::NoData | Rx::SpeechBad | Rx::SpeechLost)) {
            ns = Dtx::Dtx;
            if self.dtx_state == Dtx::Mute && matches!(rx, Rx::SidBad | Rx::SidFirst | Rx::SpeechLost | Rx::NoData) { ns = Dtx::Mute; }
            self.since_last_sid = (self.since_last_sid + 1).min(32767);
            if rx != Rx::SidUpdate && self.since_last_sid > DTX_MAX_EMPTY { ns = Dtx::Mute; }
        } else {
            ns = Dtx::Speech;
            self.since_last_sid = 0;
        }
        if !self.data_updated && rx == Rx::SidUpdate { self.dec_ana_elapsed = 0; }
        self.dec_ana_elapsed = (self.dec_ana_elapsed + 1).min(32767);
        self.hangover_added = false;
        let enc_dtx = matches!(rx, Rx::SidFirst | Rx::SidUpdate | Rx::SidBad)
            || (rx == Rx::NoData && (self.dtx_state != Dtx::Speech || self.vad_hist >= DTX_HANG));
        if !enc_dtx {
            self.hangover_count = DTX_HANG;
        } else if self.dec_ana_elapsed > DTX_ELAPSED {
            self.hangover_added = true;
            self.dec_ana_elapsed = 0;
            self.hangover_count = 0;
        } else if self.hangover_count == 0 {
            self.dec_ana_elapsed = 0;
        } else {
            self.hangover_count -= 1;
        }
        if ns != Dtx::Speech {
            self.sid_frame = false;
            self.valid_data = false;
            match rx {
                Rx::SidFirst => self.sid_frame = true,
                Rx::SidUpdate => { self.sid_frame = true; self.valid_data = true; }
                Rx::SidBad => { self.sid_frame = true; self.hangover_added = false; }
                _ => {}
            }
        }
        ns
    }

    fn cn_dither_noise(&mut self) -> f32 {
        let a = noise_gen(&mut self.cn_dither_seed) >> 1;
        let b = noise_gen(&mut self.cn_dither_seed) >> 1;
        (a as i32 + b as i32) as f32 * (1.0 / 32768.0)
    }

    fn dtx_dec(&mut self, cn_exc: &mut [f32; 4 * SFR], ns: Dtx, ind: &[usize; 5], en_idx: usize) {
        if self.hangover_added && self.sid_frame {
            let ptr = (self.hist_ptr + 1) & (DTX_HIST - 1);
            self.isf_hist[ptr] = self.isf_hist[self.hist_ptr];
            self.log_en_hist[ptr] = self.log_en_hist[self.hist_ptr];
            self.cn_log_en = (self.log_en_hist.iter().sum::<f32>() / DTX_HIST as f32 + 2.0).max(0.0);
            for j in 0..ORDER { self.cn_isf[j] = (0..DTX_HIST).map(|i| self.isf_hist[i][j]).sum::<f32>() / DTX_HIST as f32; }
        }
        if self.sid_frame {
            self.cn_isf_old = self.cn_isf;
            self.cn_log_en_old = self.cn_log_en;
            if self.valid_data {
                let period = self.since_last_sid.min(32);
                self.sid_period_inv = if period >= 2 { 1.0 / period as f32 } else { 0.5 };
                let s = 1.0 / 32768.0;
                let q = &mut self.cn_isf;
                let d1 = row(&DICO1_ISF_NOISE, 2, ind[0]);
                q[0] = d1[0] as f32 * s;
                q[1] = d1[1] as f32 * s;
                for i in 0..3 {
                    q[i + 2] = row(&DICO2_ISF_NOISE, 3, ind[1])[i] as f32 * s;
                    q[i + 5] = row(&DICO3_ISF_NOISE, 3, ind[2])[i] as f32 * s;
                }
                for i in 0..4 {
                    q[i + 8] = row(&DICO4_ISF_NOISE, 4, ind[3])[i] as f32 * s;
                    q[i + 12] = row(&DICO5_ISF_NOISE, 4, ind[4])[i] as f32 * s;
                }
                for i in 0..ORDER { q[i] += MEAN_ISF_NOISE[i] as f32 * s; }
                celp::set_min_dist(&mut q[..ORDER - 1], MIN_ISF_SPACING);
                self.cn_log_en = en_idx as f32 * (1.0 / 2.625);
                if !self.data_updated || self.dtx_state == Dtx::Speech {
                    self.cn_isf_old = self.cn_isf;
                    self.cn_log_en_old = self.cn_log_en;
                }
            }
        }
        if self.sid_frame && self.valid_data { self.since_last_sid = 0; }
        let int_fac = (self.since_last_sid as f32 * self.sid_period_inv).min(1.0);
        let mut log_en = int_fac * self.cn_log_en + (1.0 - int_fac) * self.cn_log_en_old;
        for j in 0..ORDER { self.isf_cur[j] = int_fac * self.cn_isf[j] + (1.0 - int_fac) * self.cn_isf_old[j]; }
        if self.cn_dith {
            log_en = (log_en + self.cn_dither_noise() * CN_DITH_GAIN_FAC).max(0.0);
            let mut fac = ISF_DITH_FAC_LOW;
            self.isf_cur[0] = (self.isf_cur[0] + self.cn_dither_noise() * fac).max(MIN_ISF_SPACING);
            for i in 1..ORDER - 1 {
                fac += ISF_DITH_FAC_STEP;
                let cur = self.isf_cur[i] + self.cn_dither_noise() * fac;
                self.isf_cur[i] = cur.max(self.isf_cur[i - 1] + ISF_DITH_GAP);
            }
            self.isf_cur[ORDER - 2] = self.isf_cur[ORDER - 2].min(0.5);
        }
        for v in cn_exc.iter_mut() { *v = (noise_gen(&mut self.cn_seed) >> 4) as f32; }
        celp::scale_to_energy(cn_exc, (4 * SFR) as f32 * (log_en - 2.0).exp2());
        if ns == Dtx::Mute {
            let mut period = self.since_last_sid.min(32);
            if period <= 0 { period = 8; }
            self.sid_period_inv = 1.0 / period as f32;
            self.since_last_sid = 0;
            self.cn_log_en_old = self.cn_log_en;
            self.cn_log_en -= CN_LOG_EN_MUTE_STEP;
        }
        if self.sid_frame && (self.valid_data || self.hangover_added) {
            self.since_last_sid = 0;
            self.data_updated = true;
        }
    }

    fn cn_frame(&mut self, ns: Dtx, ind: &[usize; 5], en_idx: usize, out: &mut [f32; 320]) {
        let mut cn_exc = [0f32; 4 * SFR];
        self.dtx_dec(&mut cn_exc, ns, ind, en_idx);
        celp::set_min_dist(&mut self.isf_cur[..ORDER - 1], MIN_ISF_SPACING);
        self.isf_cur[ORDER - 1] *= 2.0;
        let isf = self.isf_cur;
        celp::lsf2lsp(&isf, &mut self.isp[3]);
        let isp = self.isp[3];
        let mut lp = [0f32; ORDER];
        celp::isp2lpc(&isp, &mut lp, ORDER);
        self.lp_coef = [lp; 4];
        self.pitch_gain[0] = 0.0;
        let vad = self.vad_hist == 0;
        for sub in 0..4 {
            self.fixed_vector.copy_from_slice(&cn_exc[sub * SFR..sub * SFR + SFR]);
            let mut se = [0f32; SFR];
            let fv = self.fixed_vector;
            self.synthesis(sub, &mut se, 1.0, &fv);
            self.subframe_output(sub, &mut out[sub * SFR16..sub * SFR16 + SFR16], &se, 0, vad, CN_HF_GAIN_FAC);
        }
        self.isp_sub4_past = self.isp[3];
        self.isf_past_final = self.isf_cur;
        // the speech decoder restarts from a known state when speech resumes
        self.exc = [0.0; EXC_LEN];
        self.isf_q_past = [0.0; ORDER];
        self.first_frame = true;
        self.prev_tr_gain = 0.0;
        self.prev_ir_filter_nr = 0;
        self.tilt_coef = 0.0;
        self.pitch_gain = [0.0; 6];
        self.fixed_gain = [0.0; 2];
        self.dtx_state = ns;
    }

    /// Decodes one frame: `frame` is the header byte (frame type, quality bit) and its payload. Writes 320 samples.
    pub fn decode(&mut self, frame: &[u8], out: &mut [f32; 320]) {
        let hdr = frame.first().copied().unwrap_or(15 << 3);
        let ft = (hdr >> 3 & 15) as usize;
        let good = hdr & 4 != 0;
        let payload = frame.get(1..).unwrap_or(&[]);
        let mut sid_ind = [0usize; 5];
        let mut en_idx = 0;
        let rx = if ft < 9 && payload.len() < FRAME_BYTES[ft] {
            Rx::NoData
        } else if ft == MSID {
            if !good || payload.len() < 5 {
                Rx::SidBad
            } else {
                let mut b = celp::MsbBits::new(payload);
                for (k, n) in [6, 6, 6, 5, 5].into_iter().enumerate() { sid_ind[k] = b.get(n) as usize; }
                en_idx = b.get(6) as usize;
                let dith = b.get(1) != 0;
                let upd = b.get(1) != 0;
                if upd { self.cn_dith = dith; Rx::SidUpdate } else { Rx::SidFirst }
            }
        } else if ft == 14 {
            Rx::SpeechLost
        } else if ft > MSID {
            Rx::NoData
        } else if !good {
            Rx::SpeechBad
        } else {
            Rx::SpeechGood
        };
        let ns = self.dtx_handler(rx);
        if ns != Dtx::Speech {
            self.mode = MSID;
            self.cn_frame(ns, &sid_ind, en_idx, out);
            return;
        }
        if rx != Rx::SpeechGood {
            out.fill(0.0);
            return;
        }
        self.mode = ft;
        celp::reorder(&mut self.prm, payload, order_table(ft));
        self.decode_isf();
        celp::set_min_dist(&mut self.isf_cur[..ORDER - 1], MIN_ISF_SPACING);
        let mut acc = 0f32;
        for i in 0..ORDER - 1 { let d = self.isf_cur[i] - self.isf_past_final[i]; acc += d * d; }
        let stab_fac = (1.25 - acc * 0.8 * 512.0).max(0.0);
        self.isf_cur[ORDER - 1] *= 2.0;
        let isf = self.isf_cur;
        celp::lsf2lsp(&isf, &mut self.isp[3]);
        if self.first_frame { self.first_frame = false; self.isp_sub4_past = self.isp[3]; }
        for k in 0..3 {
            let c = ISFP_INTER[k] as f64;
            for i in 0..ORDER { self.isp[k][i] = (1.0 - c) * self.isp_sub4_past[i] + c * self.isp[3][i]; }
        }
        for s in 0..4 { let isp = self.isp[s]; celp::isp2lpc(&isp, &mut self.lp_coef[s], ORDER); }
        let mut frame_exc_energy = 0f32;
        for sf in 0..4 {
            let b = 8 + 12 * sf;
            self.decode_pitch_vector(sf);
            self.decode_fixed_vector(sf);
            // pitch sharpening: tilt, then a 0.85 comb at the integer lag
            for i in (1..SFR).rev() { self.fixed_vector[i] -= self.fixed_vector[i - 1] * self.tilt_coef; }
            let lag = self.pitch_lag_int.max(1) as usize;
            for i in lag..SFR { self.fixed_vector[i] += self.fixed_vector[i - lag] * 0.85; }
            let g: &[i16] = if self.mode <= M8K85 { row(&QUA_GAIN_6B, 2, self.prm[b + 2] as usize) } else { row(&QUA_GAIN_7B, 2, self.prm[b + 2] as usize) };
            self.pitch_gain[0] = g[0] as f32 / 16384.0;
            let fgf = g[1] as f32 / 2048.0;
            let e = celp::dot(&self.fixed_vector, &self.fixed_vector) / SFR as f32;
            let pred = celp::dot(&ENERGY_PRED_FAC, &self.prediction_error);
            self.fixed_gain[0] = fgf * 10f32.powf(0.05 * (pred + ENERGY_MEAN)) / if e != 0.0 { e.sqrt() } else { 1.0 };
            self.prediction_error.copy_within(1..4, 0);
            self.prediction_error[3] = 20.0 * fgf.max(1e-10).log10();
            // voicing factor (-1 unvoiced … 1 voiced)
            let pe = celp::dot(&self.pitch_vector, &self.pitch_vector) as f64 * (self.pitch_gain[0] as f64).powi(2);
            let fe = celp::dot(&self.fixed_vector, &self.fixed_vector) as f64 * (self.fixed_gain[0] as f64).powi(2);
            let voice_fac = ((pe - fe) / (pe + fe + 0.01)) as f32;
            self.tilt_coef = voice_fac * 0.25 + 0.25;
            let (pg, fg) = (self.pitch_gain[0], self.fixed_gain[0]);
            for i in 0..SFR {
                let v = (self.exc[EXC_AT + i] * pg + fg * self.fixed_vector[i]).trunc();
                self.exc[EXC_AT + i] = if v.is_finite() { v } else { 0.0 };
            }
            frame_exc_energy += celp::dot(&self.exc[EXC_AT..EXC_AT + SFR], &self.exc[EXC_AT..EXC_AT + SFR]);
            // noise enhancer
            let sm = 0.5 * (1.0 - voice_fac) * stab_fac;
            let g0 = if fg < self.prev_tr_gain { self.prev_tr_gain.min(fg + fg * (6226.0 / 32768.0)) } else { self.prev_tr_gain.max(fg * (27536.0 / 32768.0)) };
            self.prev_tr_gain = g0;
            let synth_gain = sm * g0 + (1.0 - sm) * fg;
            let mut spare = [0f32; SFR];
            let mut fixed = if self.anti_sparseness(&mut spare) { spare } else { self.fixed_vector };
            // pitch enhancer
            let cpe = 0.125 * (1.0 + voice_fac);
            let mut last = fixed[0];
            fixed[0] -= cpe * fixed[1];
            for i in 1..SFR - 1 { let cur = fixed[i]; fixed[i] -= cpe * (last + fixed[i + 1]); last = cur; }
            fixed[SFR - 1] -= cpe * last;
            let mut se = [0f32; SFR];
            self.synthesis(sf, &mut se, synth_gain, &fixed);
            let (hb, vad) = (self.prm[b + 3] as usize, self.prm[0] != 0);
            self.subframe_output(sf, &mut out[sf * SFR16..sf * SFR16 + SFR16], &se, hb, vad, 1.0);
        }
        for v in out.iter_mut() { if !v.is_finite() { *v = 0.0; } }
        self.isp_sub4_past = self.isp[3];
        self.isf_past_final = self.isf_cur;
        // the history for comfort noise keeps the 16th ISF undoubled
        let mut h = self.isf_cur;
        h[ORDER - 1] *= 0.5;
        self.hist_ptr = (self.hist_ptr + 1) & (DTX_HIST - 1);
        self.isf_hist[self.hist_ptr] = h;
        self.log_en_hist[self.hist_ptr] = (frame_exc_energy.max(1.0) / (4 * SFR) as f32).log2();
        self.vad_hist = if self.prm[0] != 0 { 0 } else { (self.vad_hist + 1).min(32767) };
        self.dtx_state = ns;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_jump_matches_stepping() {
        for frames in [0u64, 1, 7, 1000] {
            let mut a = AmrWb::new();
            a.skip_noise(frames, 0);
            let mut s = 21845i16;
            for _ in 0..frames * 320 { noise_gen(&mut s); }
            assert_eq!(a.hf_seed, s);
        }
    }
}
