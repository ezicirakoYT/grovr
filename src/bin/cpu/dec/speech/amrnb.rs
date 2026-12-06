//! AMR-NB (3GPP TS 26.090, floating point): 160-sample frames at 8 kHz in eight modes (4.75 … 12.2 kbit/s),
//! each 4 subframes of 40. Per frame: split / predictive LSF VQ → LSPs interpolated per subframe; per subframe a
//! fractional pitch lag (1/3 or 1/6) on the past excitation, an algebraic pulse codebook with pitch sharpening,
//! gains (MA-predicted fixed gain), anti-sparseness, LP synthesis, then the adaptive postfilter and a high-pass.
//! Also comfort noise for SID / no-data frames (DTX) and concealment of bad frames (TS 26.091 / 26.092).
use super::celp::{self, Pulses};
use super::nb_tab::*;

const SUB: usize = 40;
const ORDER: usize = 10;
const FRAME: usize = 160;
const PITCH_MAX: usize = 143;
const EXC_AT: usize = PITCH_MAX + ORDER + 1; // where the current subframe starts in the excitation buffer
const EXC_LEN: usize = EXC_AT + SUB;
const SAMPLE_BOUND: f32 = 32768.0;
const SAMPLE_SCALE: f32 = 2.0 / 32768.0;
const PRED_FAC_12K2: f32 = 0.65;
const LSF_R_FAC: f32 = 8000.0 / 32768.0;
const MIN_LSF_SPACING: f32 = 50.0488 / 8000.0;
const LSF_ALPHA: f32 = 29491.0 / 32768.0;
const LSF_ONE_ALPHA: f32 = 3277.0 / 32768.0;
const LSF_ALPHA_5: f32 = 31128.0 / 32768.0;
const LSF_ONE_ALPHA_5: f32 = 1639.0 / 32768.0;
const MIN_ENERGY: f32 = -14.0;
const SHARP_MAX: f32 = 0.794_494_628_906_25;
const TILT_RESPONSE: usize = 22;
const HIGHPASS_GAIN: f32 = 0.939_819_335;
const DTX_HIST: usize = 8;
const DTX_MAX_EMPTY: i32 = 50;
const DTX_HANG: i32 = 7;
const DTX_ELAPSED: i32 = 30;
const CN_SEED_INIT: u32 = 0x7081_6958;
const CN_LEVEL_SCALE: f32 = 1.0 / 8.0;

const M4K75: usize = 0;
const M5K15: usize = 1;
const M5K9: usize = 2;
const M6K7: usize = 3;
const M7K4: usize = 4;
const M7K95: usize = 5;
const M10K2: usize = 6;
const M12K2: usize = 7;

/// Payload bytes after the one-byte header, by frame type (storage format, RFC 4867); 0 for the empty ones.
pub const FRAME_BYTES: [usize; 16] = [12, 13, 15, 17, 19, 20, 26, 31, 5, 6, 5, 5, 0, 0, 0, 0];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rx { SpeechGood, SpeechBad, SidFirst, SidUpdate, SidBad, NoData }
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dtx { Speech, Dtx, Mute }

fn order_table(mode: usize) -> &'static [u8] {
    match mode {
        0 => &ORDER_MODE_4K75, 1 => &ORDER_MODE_5K15, 2 => &ORDER_MODE_5K9, 3 => &ORDER_MODE_6K7,
        4 => &ORDER_MODE_7K4, 5 => &ORDER_MODE_7K95, 6 => &ORDER_MODE_10K2, _ => &ORDER_MODE_12K2,
    }
}
fn row<T: Copy>(t: &[T], w: usize, i: usize) -> &[T] { let i = i.min(t.len() / w - 1); &t[i * w..i * w + w] }

pub struct AmrNb {
    prm: [u16; 57], // lsf[5], then per subframe: p_lag, p_gain, fixed_gain, pulses[10]
    mode: usize,
    prev_lsf_r: [i16; ORDER],
    lsp: [[f64; ORDER]; 4],
    prev_lsp_sub4: [f64; ORDER],
    lsf_q: [[f32; ORDER]; 4],
    lsf_avg: [f32; ORDER],
    lpc: [[f32; ORDER]; 4],
    pitch_lag_int: usize,
    exc: [f32; EXC_LEN],
    pitch_vector: [f32; SUB],
    fixed_vector: [f32; SUB],
    prediction_error: [f32; 4],
    pitch_gain: [f32; 5],
    fixed_gain: [f32; 5],
    beta: f32,
    diff_count: u8,
    hang_count: u8,
    prev_sparse_fixed_gain: f32,
    prev_ir_filter_nr: u8,
    ir_filter_onset: u8,
    postfilter_mem: [f32; ORDER],
    tilt_mem: f32,
    postfilter_agc: f32,
    high_pass_mem: [f32; 2],
    samples_in: [f32; ORDER + SUB],
    // comfort noise
    dtx_state: Dtx,
    since_last_sid: i32,
    sid_period_inv: f32,
    cn_log_en: f32,
    cn_log_en_old: f32,
    cn_lsp: [f32; ORDER],
    cn_lsp_old: [f32; ORDER],
    cn_seed: u32,
    lsf_hist: [[f32; ORDER]; DTX_HIST],
    lsf_hist_mean: [[f32; ORDER]; DTX_HIST],
    log_en_hist: [f32; DTX_HIST],
    lsf_hist_ptr: usize,
    log_en_hist_ptr: usize,
    log_en_adjust: f32,
    log_pg_mean: f32,
    hangover_count: i32,
    dec_ana_elapsed: i32,
    hangover_added: bool,
    sid_frame: bool,
    valid_data: bool,
    data_updated: bool,
    prev_bf: bool,
    // bad frame handling
    bfh_state: usize,
    no_data_seed: u32,
    ec_gain_pbuf: [f32; 5],
    ec_gain_past_pit: f32,
    ec_gain_prev_pit: f32,
    ec_gain_gbuf: [f32; 5],
    ec_gain_past_code: f32,
    ec_gain_prev_code: f32,
}

impl AmrNb {
    pub fn new() -> Box<AmrNb> {
        let mut p = Box::new(AmrNb {
            prm: [0; 57], mode: M12K2, prev_lsf_r: [0; ORDER], lsp: [[0.0; ORDER]; 4], prev_lsp_sub4: [0.0; ORDER],
            lsf_q: [[0.0; ORDER]; 4], lsf_avg: [0.0; ORDER], lpc: [[0.0; ORDER]; 4], pitch_lag_int: 40,
            exc: [0.0; EXC_LEN], pitch_vector: [0.0; SUB], fixed_vector: [0.0; SUB], prediction_error: [MIN_ENERGY; 4],
            pitch_gain: [0.0; 5], fixed_gain: [0.0; 5], beta: 0.0, diff_count: 0, hang_count: 0,
            prev_sparse_fixed_gain: 0.0, prev_ir_filter_nr: 0, ir_filter_onset: 0, postfilter_mem: [0.0; ORDER],
            tilt_mem: 0.0, postfilter_agc: 0.0, high_pass_mem: [0.0; 2], samples_in: [0.0; ORDER + SUB],
            dtx_state: Dtx::Dtx, since_last_sid: 0, sid_period_inv: 0.25, cn_log_en: 3500.0 / 2048.0,
            cn_log_en_old: 3500.0 / 2048.0, cn_lsp: CN_LSP_INIT, cn_lsp_old: CN_LSP_INIT, cn_seed: CN_SEED_INIT,
            lsf_hist: [[0.0; ORDER]; DTX_HIST], lsf_hist_mean: [[0.0; ORDER]; DTX_HIST], log_en_hist: [3500.0 / 2048.0; DTX_HIST],
            lsf_hist_ptr: 0, log_en_hist_ptr: 0, log_en_adjust: 0.0, log_pg_mean: 0.0, hangover_count: DTX_HANG,
            dec_ana_elapsed: 32767, hangover_added: false, sid_frame: false, valid_data: false, data_updated: false,
            prev_bf: false, bfh_state: 0, no_data_seed: 21845, ec_gain_pbuf: [0.0; 5], ec_gain_past_pit: 0.0,
            ec_gain_prev_pit: 1.0, ec_gain_gbuf: [0.0; 5], ec_gain_past_code: 0.0, ec_gain_prev_code: 1.0,
        });
        for i in 0..ORDER {
            p.prev_lsp_sub4[i] = LSP_SUB4_INIT[i] as f64 * 1000.0 / 32768.0;
            let v = LSP_AVG_INIT[i] as f32 / 32768.0;
            p.lsf_avg[i] = v;
            p.lsf_q[3][i] = v;
        }
        for h in p.lsf_hist.iter_mut() { for j in 0..ORDER { h[j] = LSF_3_MEAN[j] / 8000.0; } }
        p.ec_reset();
        p
    }

    fn ec_reset(&mut self) {
        self.bfh_state = 0;
        self.no_data_seed = 21845;
        self.ec_gain_pbuf = [1640.0 / 16384.0; 5];
        self.ec_gain_gbuf = [1.0; 5];
        self.ec_gain_past_pit = 0.0;
        self.ec_gain_prev_pit = 1.0;
        self.ec_gain_past_code = 0.0;
        self.ec_gain_prev_code = 1.0;
    }

    fn interpolate_lsf(&mut self, new: &[f32; ORDER]) {
        for i in 0..4 {
            let (a, b) = (0.25 * (3 - i) as f32, 0.25 * (i + 1) as f32);
            for j in 0..ORDER { self.lsf_q[i][j] = self.lsf_q[3][j] * a + new[j] * b; }
        }
    }

    fn lsf2lsp_12k2(&mut self, lsf_no_r: &[f32; ORDER], q: &[&[i16]; 5], off: usize, sign: bool, update: bool) -> [f64; ORDER] {
        let mut lsf_r = [0i16; ORDER];
        for i in 0..5 { lsf_r[2 * i] = q[i][off]; lsf_r[2 * i + 1] = q[i][off + 1]; }
        if sign { lsf_r[4] = lsf_r[4].wrapping_neg(); lsf_r[5] = lsf_r[5].wrapping_neg(); }
        if update { self.prev_lsf_r = lsf_r; }
        let mut lsf = [0f32; ORDER];
        for i in 0..ORDER { lsf[i] = lsf_r[i] as f32 * (LSF_R_FAC / 8000.0) + lsf_no_r[i] * (1.0 / 8000.0); }
        celp::set_min_dist(&mut lsf, MIN_LSF_SPACING);
        if update { self.interpolate_lsf(&lsf); }
        let mut lsp = [0f64; ORDER];
        celp::lsf2lsp(&lsf, &mut lsp);
        lsp
    }

    fn half(a: &[f64; ORDER], b: &[f64; ORDER]) -> [f64; ORDER] { let mut o = [0f64; ORDER]; for i in 0..ORDER { o[i] = 0.5 * a[i] + 0.5 * b[i]; } o }

    fn lsf2lsp_5(&mut self, bfi: bool) {
        if bfi {
            let mut lsf = [0f32; ORDER];
            for i in 0..ORDER { lsf[i] = (LSF_ALPHA_5 * self.lsf_q[3][i] * 8000.0 + LSF_ONE_ALPHA_5 * LSF_5_MEAN[i]) * (1.0 / 8000.0); }
            for i in 0..ORDER {
                let r = (lsf[i] * 8000.0 - (LSF_5_MEAN[i] + PRED_FAC_12K2 * self.prev_lsf_r[i] as f32 * LSF_R_FAC)) / LSF_R_FAC;
                self.prev_lsf_r[i] = r.round_ties_even().clamp(-32768.0, 32767.0) as i16;
            }
            celp::set_min_dist(&mut lsf, MIN_LSF_SPACING);
            self.interpolate_lsf(&lsf);
            celp::lsf2lsp(&lsf, &mut self.lsp[3]);
            self.lsp[1] = self.lsp[3];
            self.lsp[0] = Self::half(&self.prev_lsp_sub4, &self.lsp[1]);
            self.lsp[2] = Self::half(&self.lsp[1], &self.lsp[3]);
            return;
        }
        let p = self.prm;
        let q: [&[i16]; 5] = [row(&LSF_5_1, 4, p[0] as usize), row(&LSF_5_2, 4, p[1] as usize), row(&LSF_5_3, 4, (p[2] >> 1) as usize),
            row(&LSF_5_4, 4, p[3] as usize), row(&LSF_5_5, 4, p[4] as usize)];
        let mut lsf_no_r = [0f32; ORDER];
        for i in 0..ORDER { lsf_no_r[i] = self.prev_lsf_r[i] as f32 * LSF_R_FAC * PRED_FAC_12K2 + LSF_5_MEAN[i]; }
        let sign = p[2] & 1 != 0;
        self.lsp[1] = self.lsf2lsp_12k2(&lsf_no_r, &q, 0, sign, false);
        self.lsp[3] = self.lsf2lsp_12k2(&lsf_no_r, &q, 2, sign, true);
        self.lsp[0] = Self::half(&self.prev_lsp_sub4, &self.lsp[1]);
        self.lsp[2] = Self::half(&self.lsp[1], &self.lsp[3]);
    }

    fn lsf2lsp_3(&mut self, bfi: bool) {
        let mut lsf = [0f32; ORDER];
        if bfi {
            for i in 0..ORDER { lsf[i] = (LSF_ALPHA * self.lsf_q[3][i] * 8000.0 + LSF_ONE_ALPHA * LSF_3_MEAN[i]) * (1.0 / 8000.0); }
            for i in 0..ORDER {
                let r = (lsf[i] * 8000.0 - (LSF_3_MEAN[i] + PRED_FAC[i] * self.prev_lsf_r[i] as f32 * LSF_R_FAC)) / LSF_R_FAC;
                self.prev_lsf_r[i] = r.round_ties_even().clamp(-32768.0, 32767.0) as i16;
            }
            celp::set_min_dist(&mut lsf, MIN_LSF_SPACING);
            self.interpolate_lsf(&lsf);
        } else {
            let p = self.prm;
            let mut lsf_r = [0i16; ORDER];
            let t1: &[i16] = if self.mode == M7K95 { &LSF_3_1_MODE_7K95 } else { &LSF_3_1 };
            lsf_r[0..3].copy_from_slice(row(t1, 3, p[0] as usize));
            lsf_r[3..6].copy_from_slice(row(&LSF_3_2, 3, (p[1] as usize) << (self.mode <= M5K15) as usize));
            let t3: &[i16] = if self.mode <= M5K15 { &LSF_3_3_MODE_5K15 } else { &LSF_3_3 };
            lsf_r[6..10].copy_from_slice(row(t3, 4, p[2] as usize));
            for i in 0..ORDER {
                lsf[i] = (lsf_r[i] as f32 + self.prev_lsf_r[i] as f32 * PRED_FAC[i]) * (LSF_R_FAC / 8000.0) + LSF_3_MEAN[i] * (1.0 / 8000.0);
            }
            celp::set_min_dist(&mut lsf, MIN_LSF_SPACING);
            self.interpolate_lsf(&lsf);
            self.prev_lsf_r = lsf_r;
        }
        celp::lsf2lsp(&lsf, &mut self.lsp[3]);
        for i in 1..=3 {
            for j in 0..ORDER { self.lsp[i - 1][j] = self.prev_lsp_sub4[j] + (self.lsp[3][j] - self.prev_lsp_sub4[j]) * 0.25 * i as f64; }
        }
    }

    fn decode_pitch_vector(&mut self, sf: usize, bfi: bool) {
        let mode = self.mode;
        let idx = self.prm[5 + 13 * sf] as i32;
        let (lag_int, lag_frac): (i32, i32);
        if bfi {
            lag_int = if mode != M12K2 { (self.pitch_lag_int as i32 + 1).min(PITCH_MAX as i32) } else { self.pitch_lag_int as i32 };
            lag_frac = 0;
        } else if mode == M12K2 {
            if sf == 0 || sf == 2 {
                if idx < 463 { let li = (idx + 107) * 10923 >> 16; lag_int = li; lag_frac = idx - li * 6 + 105; } else { lag_int = idx - 368; lag_frac = 0; }
            } else {
                let li = ((idx + 5) * 10923 >> 16) - 1;
                lag_frac = idx - li * 6 - 3;
                lag_int = li + (self.pitch_lag_int as i32 - 5).clamp(18, PITCH_MAX as i32 - 9);
            }
        } else {
            let res = if mode <= M6K7 { 4 } else if mode == M7K95 { 5 } else { 6 };
            let third_as_first = mode != M4K75 && mode != M5K15;
            let prev = self.pitch_lag_int as i32;
            let mut pi = idx;
            if sf == 0 || (sf == 2 && third_as_first) {
                pi = if pi < 197 { pi + 59 } else { 3 * pi - 335 };
            } else if res == 4 {
                let m = (prev - 5).clamp(20, PITCH_MAX as i32 - 9);
                pi = if pi < 4 { 3 * (pi + m) + 1 } else if pi < 12 { pi + 3 * m + 7 } else { 3 * (pi + m - 6) + 1 };
            } else {
                pi -= 1;
                pi += 3 * if res == 5 { (prev - 10).clamp(20, PITCH_MAX as i32 - 19) } else { (prev - 5).clamp(20, PITCH_MAX as i32 - 9) };
            }
            let li = pi * 10923 >> 15;
            lag_int = li;
            lag_frac = 2 * (pi - 3 * li - 1);
        }
        let lag_int = lag_int.clamp(1, PITCH_MAX as i32);
        self.pitch_lag_int = lag_int as usize;
        let l = (lag_int + (lag_frac > 0) as i32) as usize;
        let frac = (lag_frac + 6 - 6 * (lag_frac > 0) as i32).clamp(0, 6) as usize;
        celp::interpolate(&mut self.exc, EXC_AT, EXC_AT + 1 - l, &FF_B60_SINC, 6, frac, 10, SUB);
        self.pitch_vector.copy_from_slice(&self.exc[EXC_AT..EXC_AT + SUB]);
    }

    fn decode_fixed(&self, sf: usize) -> Pulses {
        let mut f = Pulses::default();
        let p = &self.prm[5 + 13 * sf + 3..5 + 13 * sf + 13];
        let g = |i: u16| GRAY_DECODE[(i & 7) as usize] as usize;
        match self.mode {
            M12K2 => {
                f.n = 10;
                for i in 0..5 {
                    let pos1 = g(p[2 * i + 1]) + i;
                    let pos2 = g(p[2 * i]) + i;
                    let s = if p[2 * i + 1] & 8 != 0 { -1.0 } else { 1.0 };
                    f.x[2 * i + 1] = pos1; f.x[2 * i] = pos2;
                    f.y[2 * i + 1] = s; f.y[2 * i] = if pos2 < pos1 { -s } else { s };
                }
            }
            M10K2 => {
                let mut pp = [0usize; 8];
                let ten = |code: u16, pp: &mut [usize; 8], i1: usize, i2: usize, i3: usize| {
                    let b = row(&BASE_FIVE_TABLE, 3, (code >> 3) as usize);
                    pp[i1] = ((b[2] as usize) << 1) + (code & 1) as usize;
                    pp[i2] = ((b[1] as usize) << 1) + ((code >> 1) & 1) as usize;
                    pp[i3] = ((b[0] as usize) << 1) + ((code >> 2) & 1) as usize;
                };
                ten(p[4], &mut pp, 0, 4, 1);
                ten(p[5], &mut pp, 2, 6, 5);
                let t = (((p[6] >> 2) as usize) * 25 + 12) >> 5;
                let (mut a, b) = (t % 5, t / 5);
                if b & 1 != 0 { a = 4usize.saturating_sub(a); }
                pp[3] = (a << 1) + (p[6] & 1) as usize;
                pp[7] = (b << 1) + ((p[6] >> 1) & 1) as usize;
                f.n = 8;
                for i in 0..4 {
                    let pos1 = (pp[i] << 2) + i;
                    let pos2 = (pp[i + 4] << 2) + i;
                    let s = if p[i] != 0 { -1.0 } else { 1.0 };
                    f.x[i] = pos1; f.x[i + 4] = pos2;
                    f.y[i] = s; f.y[i + 4] = if pos2 < pos1 { -s } else { s };
                }
            }
            mode => {
                let fi = p[0] as usize;
                if mode <= M5K15 {
                    let sub = ((fi >> 3) & 8) + (sf << 1);
                    f.x[0] = (fi & 7) * 5 + TRACK_POSITION[sub] as usize;
                    f.x[1] = ((fi >> 3) & 7) * 5 + TRACK_POSITION[sub + 1] as usize;
                    f.n = 2;
                } else if mode == M5K9 {
                    let s = ((fi & 1) << 1) + 1;
                    f.x[0] = ((fi >> 1) & 7) * 5 + s;
                    let s = (fi >> 4) & 3;
                    f.x[1] = ((fi >> 6) & 7) * 5 + s + (s == 3) as usize;
                    f.n = if f.x[0] == f.x[1] { 1 } else { 2 };
                } else if mode == M6K7 {
                    f.x[0] = (fi & 7) * 5;
                    f.x[1] = ((fi >> 4) & 7) * 5 + ((fi >> 2) & 2) + 1;
                    f.x[2] = ((fi >> 8) & 7) * 5 + ((fi >> 6) & 2) + 2;
                    f.n = 3;
                } else {
                    f.x[0] = GRAY_DECODE[fi & 7] as usize;
                    f.x[1] = GRAY_DECODE[(fi >> 3) & 7] as usize + 1;
                    f.x[2] = GRAY_DECODE[(fi >> 6) & 7] as usize + 2;
                    f.x[3] = GRAY_DECODE[(fi >> 10) & 7] as usize + ((fi >> 9) & 1) + 3;
                    f.n = 4;
                }
                for i in 0..f.n { f.y[i] = if (p[1] >> i) & 1 != 0 { 1.0 } else { -1.0 }; }
            }
        }
        for i in 0..f.n { f.x[i] = f.x[i].min(SUB - 1); }
        f
    }

    fn pitch_sharpening(&mut self, sf: usize, f: &mut Pulses) {
        if self.mode == M12K2 { self.beta = self.pitch_gain[4].min(1.0); }
        f.pitch_lag = self.pitch_lag_int;
        f.pitch_fac = self.beta;
        if self.mode != M4K75 || sf & 1 != 0 { self.beta = self.pitch_gain[4].clamp(0.0, SHARP_MAX); }
    }

    fn fixed_gain_smooth(&mut self, sf: usize) -> f32 {
        let mut diff = 0f32;
        for i in 0..ORDER { diff += (self.lsf_avg[i] - self.lsf_q[sf][i]).abs() / self.lsf_avg[i]; }
        self.diff_count = self.diff_count.wrapping_add(1);
        if diff <= 0.65 { self.diff_count = 0; }
        if self.diff_count > 10 { self.hang_count = 0; self.diff_count -= 1; }
        if self.hang_count < 40 {
            self.hang_count += 1;
        } else if self.mode < M7K4 || self.mode == M10K2 {
            let sm = (4.0 * diff - 1.6).clamp(0.0, 1.0);
            let mean = self.fixed_gain.iter().sum::<f32>() * 0.2;
            return sm * self.fixed_gain[4] + (1.0 - sm) * mean;
        }
        self.fixed_gain[4]
    }

    fn decode_gains(&mut self, sf: usize) -> f32 {
        let b = 5 + 13 * sf;
        if self.mode == M12K2 || self.mode == M7K95 {
            self.pitch_gain[4] = QUA_GAIN_PIT[(self.prm[b + 1] & 15) as usize] as f32 / 16384.0;
            QUA_GAIN_CODE[(self.prm[b + 2] & 31) as usize] as f32 / 2048.0
        } else {
            let g: &[u16] = if self.mode >= M6K7 {
                row(&GAINS_HIGH, 2, self.prm[b + 1] as usize)
            } else if self.mode >= M5K15 {
                row(&GAINS_LOW, 2, self.prm[b + 1] as usize)
            } else {
                row(&GAINS_MODE_4K75, 2, ((self.prm[5 + 13 * (sf & 2) + 1] as usize) << 1) + (sf & 1))
            };
            self.pitch_gain[4] = g[0] as f32 / 16384.0;
            g[1] as f32 / 4096.0
        }
    }

    fn median5(b: &[f32; 5]) -> f32 { let mut t = *b; t.sort_by(|a, b| a.total_cmp(b)); t[2] }

    fn ec_gain_pitch(&mut self) {
        const PDOWN: [f32; 7] = [32767.0 / 32768.0, 32112.0 / 32768.0, 32112.0 / 32768.0, 26214.0 / 32768.0, 9830.0 / 32768.0, 6553.0 / 32768.0, 6553.0 / 32768.0];
        let g = Self::median5(&self.ec_gain_pbuf).min(self.ec_gain_past_pit);
        self.pitch_gain[4] = g * PDOWN[self.bfh_state];
    }
    fn ec_gain_pitch_update(&mut self, bfi: bool) {
        if !bfi {
            if self.prev_bf && self.pitch_gain[4] > self.ec_gain_prev_pit { self.pitch_gain[4] = self.ec_gain_prev_pit; }
            self.ec_gain_prev_pit = self.pitch_gain[4];
        }
        self.ec_gain_past_pit = self.pitch_gain[4].min(1.0);
        self.ec_gain_pbuf.copy_within(1..5, 0);
        self.ec_gain_pbuf[4] = self.ec_gain_past_pit;
    }
    fn ec_gain_code(&mut self) {
        const CDOWN: [f32; 7] = [32767.0 / 32768.0, 32112.0 / 32768.0, 32112.0 / 32768.0, 32112.0 / 32768.0, 32112.0 / 32768.0, 32112.0 / 32768.0, 22937.0 / 32768.0];
        let g = Self::median5(&self.ec_gain_gbuf).min(self.ec_gain_past_code);
        self.fixed_gain[4] = g * CDOWN[self.bfh_state];
        let avg = (self.prediction_error.iter().sum::<f32>() * 0.25).max(MIN_ENERGY);
        self.prediction_error.copy_within(1..4, 0);
        self.prediction_error[3] = avg;
    }
    fn ec_gain_code_update(&mut self, bfi: bool) {
        if !bfi {
            if self.prev_bf && self.fixed_gain[4] > self.ec_gain_prev_code { self.fixed_gain[4] = self.ec_gain_prev_code; }
            self.ec_gain_prev_code = self.fixed_gain[4];
        }
        self.ec_gain_past_code = self.fixed_gain[4];
        self.ec_gain_gbuf.copy_within(1..5, 0);
        self.ec_gain_gbuf[4] = self.fixed_gain[4];
    }

    fn apply_ir_filter(out: &mut [f32; SUB], f: &Pulses, filter: &[f32]) {
        let (mut f1, mut f2) = ([0f32; SUB], [0f32; SUB]);
        let lag = f.pitch_lag;
        if lag < SUB {
            celp::circ_add(&mut f1, filter, filter, lag, f.pitch_fac, SUB);
            if lag < SUB / 2 { let t = f1; celp::circ_add(&mut f2, filter, &t, lag, f.pitch_fac, SUB); }
        }
        out.fill(0.0);
        for i in 0..f.n {
            let (x, y) = (f.x[i], f.y[i]);
            let fp: &[f32] = if x + lag >= SUB { filter } else if x + 2 * lag >= SUB { &f1 } else { &f2 };
            let t = *out;
            celp::circ_add(out, &t, fp, x, y, SUB);
        }
    }

    /// Returns whether `spare` holds the vector to use (else the plain fixed vector).
    fn anti_sparseness(&mut self, f: &Pulses, gain: f32, spare: &mut [f32; SUB]) -> bool {
        let mut nr: u8 = if self.pitch_gain[4] < 0.6 { 0 } else if self.pitch_gain[4] < 0.9 { 1 } else { 2 };
        if gain > 2.0 * self.prev_sparse_fixed_gain { self.ir_filter_onset = 2; } else if self.ir_filter_onset > 0 { self.ir_filter_onset -= 1; }
        if self.ir_filter_onset == 0 {
            if self.pitch_gain.iter().filter(|&&g| g < 0.6).count() > 2 { nr = 0; }
            if nr > self.prev_ir_filter_nr + 1 { nr -= 1; }
        } else if nr < 2 { nr += 1; }
        if gain < 5.0 { nr = 2; }
        let mut used = false;
        if self.mode != M7K4 && self.mode < M10K2 && nr < 2 {
            let filt: &[f32] = match (self.mode == M7K95, nr) { (true, 0) => &IR_FILTER_STRONG_MODE_7K95, (false, 0) => &IR_FILTER_STRONG, _ => &IR_FILTER_MEDIUM };
            Self::apply_ir_filter(spare, f, filt);
            used = true;
        }
        self.prev_ir_filter_nr = nr;
        self.prev_sparse_fixed_gain = gain;
        used
    }

    fn synthesis(&mut self, sf: usize, gain: f32, fixed: &[f32; SUB], overflow: bool) -> bool {
        if overflow { for v in self.pitch_vector.iter_mut() { *v *= 0.25; } }
        let mut e = [0f32; SUB];
        let pg = self.pitch_gain[4];
        for i in 0..SUB { e[i] = pg * self.pitch_vector[i] + gain * fixed[i]; }
        // the pitch emphasis; at 10.2 kbit/s the reference quarters its factor for lags over 45, which turns it off
        let off_102 = self.mode == M10K2 && self.pitch_lag_int > SUB + 5;
        if pg > 0.5 && !overflow && !off_102 {
            let energy = celp::dot(&e, &e);
            let pf = pg * if self.mode == M12K2 { 0.25 * pg.min(1.0) } else { 0.5 * pg.min(SHARP_MAX) };
            for i in 0..SUB { e[i] += pf * self.pitch_vector[i]; }
            celp::scale_to_energy(&mut e, energy);
        }
        self.samples_in[ORDER..].copy_from_slice(&e);
        let lpc = self.lpc[sf];
        celp::lp_synth(&mut self.samples_in, ORDER, &lpc, SUB);
        self.samples_in[ORDER..].iter().any(|v| !(v.abs() <= SAMPLE_BOUND))
    }

    fn tilt_factor(lpc_n: &[f32; ORDER], lpc_d: &[f32; ORDER]) -> f32 {
        let mut b = [0f32; ORDER + TILT_RESPONSE];
        b[ORDER] = 1.0;
        b[ORDER + 1..ORDER + 1 + ORDER].copy_from_slice(lpc_n);
        celp::lp_synth(&mut b, ORDER, lpc_d, TILT_RESPONSE);
        let hf = &b[ORDER..];
        let rh0 = celp::dot(hf, hf);
        let rh1 = celp::dot(&hf[..TILT_RESPONSE - 1], &hf[1..]);
        if rh1 >= 0.0 && rh0 > 0.0 { rh1 / rh0 * 0.8 } else { 0.0 }
    }

    fn postfilter(&mut self, sf: usize, out: &mut [f32]) {
        let lpc = self.lpc[sf];
        let samples = &self.samples_in[ORDER..];
        let speech_gain = celp::dot(samples, samples);
        let (gn, gd): (&[f32; 10], &[f32; 10]) = if self.mode == M12K2 || self.mode == M10K2 { (&POW_0_7, &POW_0_75) } else { (&POW_0_55, &POW_0_7) };
        let (mut ln, mut ld) = ([0f32; ORDER], [0f32; ORDER]);
        for i in 0..ORDER { ln[i] = lpc[i] * gn[i]; ld[i] = lpc[i] * gd[i]; }
        let mut pole = [0f32; SUB + ORDER];
        pole[..ORDER].copy_from_slice(&self.postfilter_mem);
        pole[ORDER..].copy_from_slice(samples);
        celp::lp_synth(&mut pole, ORDER, &ld, SUB);
        self.postfilter_mem.copy_from_slice(&pole[SUB..SUB + ORDER]);
        celp::lp_zero(out, &pole, ORDER, &ln, SUB);
        // tilt compensation
        let tilt = Self::tilt_factor(&ln, &ld);
        let new_mem = out[SUB - 1];
        for i in (1..SUB).rev() { out[i] -= tilt * out[i - 1]; }
        out[0] -= tilt * self.tilt_mem;
        self.tilt_mem = new_mem;
        // adaptive gain control
        let pe = celp::dot(&out[..SUB], &out[..SUB]);
        let mut g = if pe != 0.0 { (speech_gain / pe).sqrt() } else { 1.0 };
        g *= 1.0 - 0.9;
        let mut mem = self.postfilter_agc;
        for v in out[..SUB].iter_mut() { mem = 0.9 * mem + g; *v *= mem; }
        self.postfilter_agc = mem;
    }

    fn update_state(&mut self) {
        self.prev_lsp_sub4 = self.lsp[3];
        self.exc.copy_within(SUB.., 0);
        self.pitch_gain.copy_within(1.., 0);
        self.fixed_gain.copy_within(1.., 0);
        self.samples_in.copy_within(SUB.., 0);
    }

    // ---- comfort noise ----

    fn pseudonoise(reg: &mut u32, bits: u32) -> u32 {
        let mut nb = 0u32;
        for _ in 0..bits {
            let sn = (*reg & 1) ^ ((*reg >> 28) & 1);
            nb = (nb << 1) | (*reg & 1);
            *reg >>= 1;
            if sn != 0 { *reg |= 0x4000_0000; }
        }
        nb
    }

    fn dtx_activity_update(&mut self, synth: &[f32; FRAME]) {
        self.lsf_hist_ptr = (self.lsf_hist_ptr + 1) % DTX_HIST;
        self.lsf_hist[self.lsf_hist_ptr] = self.lsf_q[3];
        self.log_en_hist_ptr = (self.log_en_hist_ptr + 1) % DTX_HIST;
        let e = celp::dot(synth, synth);
        self.log_en_hist[self.log_en_hist_ptr] = 0.5 * (e.max(1.0) / FRAME as f32).log2();
    }

    fn dtx_handler(&mut self, rx: Rx) -> Dtx {
        let mut new_state;
        if matches!(rx, Rx::SidFirst | Rx::SidUpdate | Rx::SidBad) || (self.dtx_state != Dtx::Speech && matches!(rx, Rx::NoData | Rx::SpeechBad)) {
            new_state = Dtx::Dtx;
            if self.dtx_state == Dtx::Mute && matches!(rx, Rx::SidBad | Rx::SidFirst | Rx::NoData) { new_state = Dtx::Mute; }
            self.since_last_sid = (self.since_last_sid + 1).min(32767);
            if rx != Rx::SidUpdate && self.since_last_sid > DTX_MAX_EMPTY { new_state = Dtx::Mute; }
        } else {
            new_state = Dtx::Speech;
            self.since_last_sid = 0;
        }
        if !self.data_updated && rx == Rx::SidUpdate { self.dec_ana_elapsed = 0; }
        self.dec_ana_elapsed = (self.dec_ana_elapsed + 1).min(32767);
        self.hangover_added = false;
        let mut enc_dtx = matches!(rx, Rx::SidFirst | Rx::SidUpdate | Rx::SidBad | Rx::NoData);
        if rx == Rx::NoData && new_state == Dtx::Speech { enc_dtx = false; }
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
        if new_state != Dtx::Speech {
            self.sid_frame = false;
            self.valid_data = false;
            match rx {
                Rx::SidFirst => self.sid_frame = true,
                Rx::SidUpdate => { self.sid_frame = true; self.valid_data = true; }
                Rx::SidBad => { self.sid_frame = true; self.hangover_added = false; }
                _ => {}
            }
        }
        new_state
    }

    fn lsf_to_lsp_f32(lsf: &[f32; ORDER]) -> [f32; ORDER] {
        let mut d = [0f64; ORDER];
        celp::lsf2lsp(lsf, &mut d);
        d.map(|v| v as f32)
    }

    fn cn_reuse_speech_history(&mut self, mode: usize) {
        let ptr = (self.lsf_hist_ptr + 1) % DTX_HIST;
        self.lsf_hist[ptr] = self.lsf_hist[self.lsf_hist_ptr];
        let ptr = (self.log_en_hist_ptr + 1) % DTX_HIST;
        self.log_en_hist[ptr] = self.log_en_hist[self.log_en_hist_ptr];
        self.log_en_adjust = DTX_LOG_EN_ADJUST[mode.min(8)];
        let mut lsf = [0f32; ORDER];
        self.cn_log_en = 0.0;
        for i in 0..DTX_HIST {
            self.cn_log_en += self.log_en_hist[i];
            for j in 0..ORDER { lsf[j] += self.lsf_hist[i][j]; }
        }
        self.cn_log_en /= DTX_HIST as f32;
        for v in lsf.iter_mut() { *v /= DTX_HIST as f32; }
        self.cn_log_en -= self.log_en_adjust;
        for j in 0..ORDER {
            let mean = (0..DTX_HIST).map(|i| self.lsf_hist[i][j]).sum::<f32>() / DTX_HIST as f32;
            for i in 0..DTX_HIST {
                let dev = (self.lsf_hist[i][j] - mean) * LSF_HIST_MEAN_SCALE[j];
                let sign = if dev < 0.0 { -1.0 } else { 1.0 };
                let mut d = dev.abs();
                if d > 655.0 / 32768.0 { d = 655.0 / 32768.0 + (d - 655.0 / 32768.0) * 0.25; }
                d = d.min(1310.0 / 32768.0);
                self.lsf_hist_mean[i][j] = d * sign;
            }
        }
        celp::set_min_dist(&mut lsf, MIN_LSF_SPACING);
        self.cn_lsp = Self::lsf_to_lsp_f32(&lsf);
    }

    fn cn_update_from_sid(&mut self, ind: &[usize; 5]) {
        self.cn_lsp_old = self.cn_lsp;
        self.cn_log_en_old = self.cn_log_en;
        if self.valid_data {
            let period = self.since_last_sid.min(32);
            self.since_last_sid = 0;
            self.sid_period_inv = if period >= 2 { 1.0 / period as f32 } else { 0.5 };
            let mut lsf = [0f32; ORDER];
            let f = LSF_R_FAC / 8000.0;
            for i in 0..3 { lsf[i] = row(&LSF_3_1, 3, ind[1])[i] as f32 * f; }
            for i in 0..3 { lsf[i + 3] = row(&LSF_3_2, 3, ind[2])[i] as f32 * f; }
            for i in 0..4 { lsf[i + 6] = row(&LSF_3_3, 4, ind[3])[i] as f32 * f; }
            for i in 0..ORDER {
                lsf[i] += row(&PAST_RQ_INIT, ORDER, ind[0])[i] as f32 * f;
                lsf[i] += LSF_3_MEAN[i] / 8000.0;
            }
            celp::set_min_dist(&mut lsf, MIN_LSF_SPACING);
            self.cn_lsp = Self::lsf_to_lsp_f32(&lsf);
            self.cn_log_en = if ind[4] != 0 { ind[4] as f32 / 4.0 - 2.5 } else { -16.0 };
            if !self.data_updated || self.dtx_state == Dtx::Speech {
                self.cn_lsp_old = self.cn_lsp;
                self.cn_log_en_old = self.cn_log_en;
            }
        }
        let pi = (self.cn_log_en - 9000.0 / 1024.0).min(0.0).max(MIN_ENERGY);
        self.prediction_error = [pi; 4];
    }

    fn pred_gain_log(lpc: &[f32; ORDER]) -> f32 {
        let mut a = [0f32; ORDER + 1];
        let mut b = [0f32; ORDER + 1];
        a[1..].copy_from_slice(lpc);
        let mut err = 1f32;
        for m in (1..=ORDER).rev() {
            let k = a[m];
            err *= 1.0 - k * k;
            let d = 1.0 - k * k;
            for i in 1..m { b[i] = if d != 0.0 { (a[i] - k * a[m - i]) / d } else { 0.0 }; }
            a[1..m].copy_from_slice(&b[1..m]);
        }
        -0.5 * err.max(1e-6).log2()
    }

    fn cn_frame(&mut self, new_state: Dtx, ind: &[usize; 5], synth: &mut [f32; FRAME]) {
        let mode = self.mode;
        if self.hangover_added && self.sid_frame { self.cn_reuse_speech_history(mode); }
        if self.sid_frame { self.cn_update_from_sid(ind); }
        self.log_en_adjust = 0.9 * self.log_en_adjust + 0.1 * DTX_LOG_EN_ADJUST[mode.min(8)];
        let int_fac = ((1 + self.since_last_sid) as f32 * self.sid_period_inv).min(1.0);
        let log_en = int_fac * self.cn_log_en + (1.0 - int_fac) * self.cn_log_en_old;
        let mut lsf = [0f32; ORDER];
        for i in 0..ORDER {
            let l = int_fac * self.cn_lsp[i] + (1.0 - int_fac) * self.cn_lsp_old[i];
            lsf[i] = l.clamp(-1.0, 1.0).acos() / (2.0 * std::f32::consts::PI);
        }
        let variab_fac = (1.0 - (self.log_pg_mean - 0.6) * 0.3).clamp(0.0, 1.0);
        let vi = (Self::pseudonoise(&mut self.cn_seed, 3) as usize).min(DTX_HIST - 1);
        let mut lsf_v = lsf;
        for i in 0..ORDER { lsf_v[i] += variab_fac * self.lsf_hist_mean[vi][i]; }
        celp::set_min_dist(&mut lsf, MIN_LSF_SPACING);
        celp::set_min_dist(&mut lsf_v, MIN_LSF_SPACING);
        let (mut lsp, mut lsp_v) = ([0f64; ORDER], [0f64; ORDER]);
        celp::lsf2lsp(&lsf, &mut lsp);
        celp::lsf2lsp(&lsf_v, &mut lsp_v);
        self.lsf_q[3] = lsf;
        self.prev_lsp_sub4 = lsp;
        for i in 0..ORDER { self.lsf_avg[i] = 0.84 * self.lsf_avg[i] + 0.16 * lsf[i]; }
        let (mut lpc, mut lpc_v) = ([0f32; ORDER], [0f32; ORDER]);
        celp::lsp2lpc(&lsp, &mut lpc, 5);
        celp::lsp2lpc(&lsp_v, &mut lpc_v, 5);
        self.lpc = [lpc; 4];
        let log_pg = Self::pred_gain_log(&lpc);
        self.log_pg_mean = 0.9 * self.log_pg_mean + 0.1 * log_pg;
        let level = (log_en + 4.0 - log_pg + self.log_en_adjust).exp2() * CN_LEVEL_SCALE;
        // synthesis: noise pulses through the varied filter; the adaptive codebook and predictors restart
        let mut mem = [0f32; ORDER + FRAME];
        mem[..ORDER].copy_from_slice(&self.samples_in[..ORDER]);
        self.exc[..EXC_AT].fill(0.0);
        self.prev_lsf_r = [0; ORDER];
        self.beta = 0.0;
        self.pitch_lag_int = 40;
        self.ec_reset();
        self.prev_bf = new_state == Dtx::Mute;
        self.fixed_gain = [0.0; 5];
        self.pitch_gain = [0.0; 5];
        self.diff_count = 10;
        self.hang_count = 0;
        self.prev_ir_filter_nr = 0;
        self.ir_filter_onset = 0;
        self.prev_sparse_fixed_gain = 0.0;
        for sub in 0..4 {
            let at = ORDER + sub * SUB;
            mem[at..at + SUB].fill(0.0);
            for k in 0..10u32 {
                let i = Self::pseudonoise(&mut self.cn_seed, 2) as usize * 10 + k as usize;
                mem[at + i] = if Self::pseudonoise(&mut self.cn_seed, 1) > 0 { level } else { -level };
            }
            celp::lp_synth(&mut mem, at, &lpc_v, SUB);
        }
        synth.copy_from_slice(&mem[ORDER..]);
        self.samples_in[..ORDER].copy_from_slice(&mem[FRAME..]);
        if new_state == Dtx::Mute {
            let mut period = self.since_last_sid.min(32);
            if period <= 0 { period = 8; }
            self.sid_period_inv = 1.0 / period as f32;
            self.since_last_sid = 0;
            self.cn_lsp_old = self.cn_lsp;
            self.cn_log_en_old = self.cn_log_en;
            self.cn_log_en -= 0.125;
        }
        if self.sid_frame && (self.valid_data || self.hangover_added) {
            self.since_last_sid = 0;
            self.data_updated = true;
        }
        self.dtx_state = new_state;
    }

    fn build_bad_frame_params(&mut self) {
        self.no_data_seed = (self.no_data_seed.wrapping_mul(31821).wrapping_add(13849)) & 0xFFFF;
        let mut w = (self.no_data_seed & 0x7F) as usize;
        let t = order_table(self.mode);
        let mut k = 0;
        while k < t.len() && t[k] != 0 {
            let size = t[k] as usize;
            let field = t[k + 1] as usize;
            self.prm[field] = (WINDOW_200_40[w.min(WINDOW_200_40.len() - 1)] as u16) & ((1u32 << size) - 1) as u16;
            w += 1;
            k += 2 + size;
        }
    }

    /// Decodes one frame: `frame` is the header byte (frame type, quality bit) and its payload.
    /// Writes 160 samples (±1.0).
    pub fn decode(&mut self, frame: &[u8], out: &mut [f32; FRAME]) {
        let hdr = frame.first().copied().unwrap_or(15 << 3);
        let ft = (hdr >> 3 & 15) as usize;
        let bad = hdr & 4 == 0;
        let payload = frame.get(1..).unwrap_or(&[]);
        let mut sid_ind = [0usize; 5];
        let rx = if ft >= 9 || payload.len() < FRAME_BYTES[ft] {
            Rx::NoData
        } else if ft == 8 {
            let mut b = celp::MsbBits::new(payload);
            sid_ind[0] = b.get(3) as usize;
            sid_ind[1] = b.get(8) as usize;
            sid_ind[2] = b.get(9) as usize;
            sid_ind[3] = b.get(9) as usize;
            sid_ind[4] = b.get(6) as usize;
            let upd = b.get(1) != 0;
            let m = b.get(3) as usize;
            self.mode = ((m & 4) >> 2) | (m & 2) | ((m & 1) << 2);
            if bad { Rx::SidBad } else if upd { Rx::SidUpdate } else { Rx::SidFirst }
        } else {
            self.mode = ft;
            celp::reorder(&mut self.prm, payload, order_table(ft));
            if bad { Rx::SpeechBad } else { Rx::SpeechGood }
        };
        let prev_dtx = self.dtx_state;
        let new_state = self.dtx_handler(rx);
        let mut synth = [0f32; FRAME];
        if new_state != Dtx::Speech {
            self.cn_frame(new_state, &sid_ind, &mut synth);
            for sf in 0..4 {
                self.samples_in[ORDER..].copy_from_slice(&synth[sf * SUB..sf * SUB + SUB]);
                self.postfilter(sf, &mut out[sf * SUB..sf * SUB + SUB]);
            }
            celp::order2(out, &HIGHPASS_ZEROS, &HIGHPASS_POLES, HIGHPASS_GAIN * SAMPLE_SCALE, &mut self.high_pass_mem);
            return;
        }
        let bfi = matches!(rx, Rx::SpeechBad | Rx::NoData);
        if bfi { self.bfh_state = (self.bfh_state + 1).min(6); } else { self.bfh_state = if self.bfh_state == 6 { 5 } else { 0 }; }
        if prev_dtx == Dtx::Dtx { self.bfh_state = 5; self.prev_bf = false; } else if prev_dtx == Dtx::Mute { self.bfh_state = 5; self.prev_bf = true; }
        if rx == Rx::NoData { self.build_bad_frame_params(); }
        self.dtx_state = new_state;
        if self.mode == M12K2 { self.lsf2lsp_5(bfi); } else { self.lsf2lsp_3(bfi); }
        for i in 0..4 { let l = self.lsp[i]; celp::lsp2lpc(&l, &mut self.lpc[i], 5); }
        for sf in 0..4 {
            self.decode_pitch_vector(sf, bfi);
            let mut fs = self.decode_fixed(sf);
            let mut fgf = 0f32;
            if bfi { self.ec_gain_pitch(); } else { fgf = self.decode_gains(sf); }
            self.ec_gain_pitch_update(bfi);
            self.pitch_sharpening(sf, &mut fs);
            self.fixed_vector = [0.0; SUB];
            fs.add_to(&mut self.fixed_vector, 1.0);
            if bfi {
                self.ec_gain_code();
            } else {
                let e = celp::dot(&self.fixed_vector, &self.fixed_vector) / SUB as f32;
                let pred = celp::dot(&ENERGY_PRED_FAC, &self.prediction_error);
                let v = fgf * 10f32.powf(0.05 * (pred + ENERGY_MEAN[self.mode])) / if e != 0.0 { e.sqrt() } else { 1.0 };
                self.prediction_error.copy_within(1..4, 0);
                self.prediction_error[3] = 20.0 * fgf.max(1e-10).log10();
                self.fixed_gain[4] = v;
            }
            self.ec_gain_code_update(bfi);
            // the excitation fed back: no smoothing or anti-sparseness, integer-truncated like the reference
            let pg = self.pitch_gain[4];
            for v in self.exc[EXC_AT..].iter_mut() { *v *= pg; }
            fs.add_to(&mut self.exc[EXC_AT..], self.fixed_gain[4]);
            for v in self.exc[EXC_AT..].iter_mut() { *v = v.trunc(); if !v.is_finite() { *v = 0.0; } }
            let g = self.fixed_gain_smooth(sf);
            let mut spare = [0f32; SUB];
            let fixed = if self.anti_sparseness(&fs, g, &mut spare) { spare } else { self.fixed_vector };
            if self.synthesis(sf, g, &fixed, false) { self.synthesis(sf, g, &fixed, true); }
            synth[sf * SUB..sf * SUB + SUB].copy_from_slice(&self.samples_in[ORDER..]);
            self.postfilter(sf, &mut out[sf * SUB..sf * SUB + SUB]);
            self.update_state();
        }
        celp::order2(out, &HIGHPASS_ZEROS, &HIGHPASS_POLES, HIGHPASS_GAIN * SAMPLE_SCALE, &mut self.high_pass_mem);
        for v in out.iter_mut() { if !v.is_finite() { *v = 0.0; } }
        self.prev_bf = bfi;
        self.dtx_activity_update(&synth);
        for i in 0..ORDER { self.lsf_avg[i] = 0.84 * self.lsf_avg[i] + 0.16 * self.lsf_q[3][i]; }
    }
}

static FF_B60_SINC: [f32; 61] = [
    0.898529, 0.865051, 0.769257, 0.624054, 0.448639, 0.265289, 0.0959167, -0.0412598, -0.134338, -0.178986, -0.178528,
    -0.142609, -0.0849304, -0.0205078, 0.0369568, 0.0773926, 0.0955200, 0.0912781, 0.0689392, 0.0357056, 0.0, -0.0305481,
    -0.0504150, -0.0570068, -0.0508423, -0.0350037, -0.0141602, 0.00665283, 0.0230713, 0.0323486, 0.0335388, 0.0275879,
    0.0167847, 0.00411987, -0.00747681, -0.0156860, -0.0193481, -0.0183716, -0.0137634, -0.00704956, 0.0, 0.00582886,
    0.00939941, 0.0103760, 0.00903320, 0.00604248, 0.00238037, -0.00109863, -0.00366211, -0.00497437, -0.00503540,
    -0.00402832, -0.00241089, -0.000579834, 0.00103760, 0.00222778, 0.00277710, 0.00271606, 0.00213623, 0.00115967, 0.0,
];
static POW_0_7: [f32; 10] = [0.700000, 0.490000, 0.343000, 0.240100, 0.168070, 0.117649, 0.082354, 0.057648, 0.040354, 0.028248];
static POW_0_75: [f32; 10] = [0.750000, 0.562500, 0.421875, 0.316406, 0.237305, 0.177979, 0.133484, 0.100113, 0.075085, 0.056314];
static POW_0_55: [f32; 10] = [0.550000, 0.302500, 0.166375, 0.091506, 0.050328, 0.027681, 0.015224, 0.008373, 0.004605, 0.002533];
