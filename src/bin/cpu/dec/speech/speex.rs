//! Speex (the reference decoder's floating-point algorithm). Narrowband: 160-sample frames at 8 kHz, 4 subframes;
//! LSPs (multistage VQ), a 3-tap long-term predictor (or a forced pitch gain), split-VQ innovation, LP synthesis
//! delayed by one subframe behind a pitch "comb" enhancer, and a high-pass. Wideband / ultra-wideband stack a
//! high band (8 LSPs, folded or coded innovation) on the layer below through a 64-tap QMF synthesis bank. Frames are
//! packed MSB-first, several per packet; in-band stereo side data turns a mono frame into a panned stereo pair.
use super::spx_tab::*;

const NB_ORDER: usize = 10;
const NB_FRAME: usize = 160;
const NB_SUB: usize = 40;
const PITCH_START: i32 = 17;
const PITCH_END: usize = 144;
const NB_DEC_BUFFER: usize = NB_FRAME + 2 * PITCH_END + NB_SUB + 12;
const EXC_AT: usize = 2 * PITCH_END + NB_SUB + 6;
const QMF_ORDER: usize = 64;

/// MSB-first bit reader; reads past the end give zeros and `left()` goes negative.
pub struct Bits<'a> { d: &'a [u8], pos: usize }
impl<'a> Bits<'a> {
    pub fn new(d: &'a [u8]) -> Self { Bits { d, pos: 0 } }
    pub fn left(&self) -> isize { (self.d.len() * 8) as isize - self.pos as isize }
    pub fn get(&mut self, n: u32) -> u32 {
        let mut v = 0u32;
        for _ in 0..n {
            let b = self.d.get(self.pos >> 3).map_or(0, |&b| (b >> (7 - (self.pos & 7))) & 1);
            v = (v << 1) | b as u32;
            self.pos += 1;
        }
        v
    }
    pub fn peek(&self, n: u32) -> u32 { let mut c = Bits { d: self.d, pos: self.pos }; c.get(n) }
    fn skip(&mut self, n: usize) { self.pos += n; }
}

#[derive(Clone, Copy, PartialEq)]
enum Lsp { Lbr, Nb }
#[derive(Clone, Copy)]
enum Ltp { Forced, ThreeTap { cdbk: &'static [i8], gain_bits: u32, pitch_bits: u32 } }
#[derive(Clone, Copy)]
enum Innov { Noise, Split { size: usize, nb: usize, cb: &'static [i8], bits: u32, sign: bool } }
#[derive(Clone, Copy)]
struct Submode { lbr_pitch: i32, forced_pitch_gain: bool, subframe_gain: u8, double_cb: bool, lsp: Lsp, ltp: Ltp, innov: Innov, comb_gain: f32 }

const fn split(size: usize, nb: usize, cb: &'static [i8], bits: u32, sign: bool) -> Innov { Innov::Split { size, nb, cb, bits, sign } }
static NB_MODES: [Option<Submode>; 9] = [
    None,
    Some(Submode { lbr_pitch: 0, forced_pitch_gain: true, subframe_gain: 0, double_cb: false, lsp: Lsp::Lbr, ltp: Ltp::Forced, innov: Innov::Noise, comb_gain: -1.0 }),
    Some(Submode { lbr_pitch: 0, forced_pitch_gain: false, subframe_gain: 0, double_cb: false, lsp: Lsp::Lbr, ltp: Ltp::ThreeTap { cdbk: &GAIN_CDBK_LBR, gain_bits: 5, pitch_bits: 0 }, innov: split(10, 4, &EXC_10_16_TABLE, 4, false), comb_gain: 0.6 }),
    Some(Submode { lbr_pitch: -1, forced_pitch_gain: false, subframe_gain: 1, double_cb: false, lsp: Lsp::Lbr, ltp: Ltp::ThreeTap { cdbk: &GAIN_CDBK_LBR, gain_bits: 5, pitch_bits: 7 }, innov: split(10, 4, &EXC_10_32_TABLE, 5, false), comb_gain: 0.55 }),
    Some(Submode { lbr_pitch: -1, forced_pitch_gain: false, subframe_gain: 1, double_cb: false, lsp: Lsp::Lbr, ltp: Ltp::ThreeTap { cdbk: &GAIN_CDBK_LBR, gain_bits: 5, pitch_bits: 7 }, innov: split(8, 5, &EXC_8_128_TABLE, 7, false), comb_gain: 0.45 }),
    Some(Submode { lbr_pitch: -1, forced_pitch_gain: false, subframe_gain: 3, double_cb: false, lsp: Lsp::Nb, ltp: Ltp::ThreeTap { cdbk: &GAIN_CDBK_NB, gain_bits: 7, pitch_bits: 7 }, innov: split(5, 8, &EXC_5_64_TABLE, 6, false), comb_gain: 0.25 }),
    Some(Submode { lbr_pitch: -1, forced_pitch_gain: false, subframe_gain: 3, double_cb: false, lsp: Lsp::Nb, ltp: Ltp::ThreeTap { cdbk: &GAIN_CDBK_NB, gain_bits: 7, pitch_bits: 7 }, innov: split(5, 8, &EXC_5_256_TABLE, 8, false), comb_gain: 0.15 }),
    Some(Submode { lbr_pitch: -1, forced_pitch_gain: false, subframe_gain: 3, double_cb: true, lsp: Lsp::Nb, ltp: Ltp::ThreeTap { cdbk: &GAIN_CDBK_NB, gain_bits: 7, pitch_bits: 7 }, innov: split(5, 8, &EXC_5_64_TABLE, 6, false), comb_gain: 0.05 }),
    Some(Submode { lbr_pitch: 0, forced_pitch_gain: true, subframe_gain: 0, double_cb: false, lsp: Lsp::Lbr, ltp: Ltp::Forced, innov: split(20, 2, &EXC_20_32_TABLE, 5, false), comb_gain: 0.5 }),
];
/// High-band submodes: (innovation, double codebook); None = no high band.
static SB_MODES: [Option<(Option<Innov>, bool)>; 8] = [
    None,
    Some((None, false)),
    Some((Some(split(10, 4, &HEXC_10_32_TABLE, 5, false)), false)),
    Some((Some(split(8, 5, &HEXC_TABLE, 7, true)), false)),
    Some((Some(split(8, 5, &HEXC_TABLE, 7, true)), true)),
    None, None, None,
];
/// High-band bits per submode (to skip a wideband layer a narrowband-only decoder can't use).
const WB_SKIP: [i32; 8] = [4, 36, 112, 192, 352, -1, -1, -1];

fn speex_rand(std: f32, seed: &mut u32) -> f32 {
    *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    let f = f32::from_bits(0x3f80_0000 | (*seed & 0x007f_ffff)) - 1.5;
    3.4642 * std * f
}

fn compute_rms(x: &[f32]) -> f32 { (0.1 + x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt() }
fn inner(a: &[f32], b: &[f32]) -> f32 { a.iter().zip(b).map(|(x, y)| x * y).sum() }

/// 1/A(z) with the reference's transposed state: y may alias x (index-wise in place).
fn iir_mem(x: &[f32], den: &[f32], y: &mut [f32], mem: &mut [f32]) {
    let ord = den.len();
    for i in 0..x.len().min(y.len()) {
        let yi = x[i] + mem[0];
        let nyi = -yi;
        for j in 0..ord - 1 { mem[j] = mem[j + 1] + den[j] * nyi; }
        mem[ord - 1] = den[ord - 1] * nyi;
        y[i] = yi;
    }
}
fn iir_mem_inplace(y: &mut [f32], den: &[f32], mem: &mut [f32]) {
    let ord = den.len();
    for v in y.iter_mut() {
        let yi = *v + mem[0];
        let nyi = -yi;
        for j in 0..ord - 1 { mem[j] = mem[j + 1] + den[j] * nyi; }
        mem[ord - 1] = den[ord - 1] * nyi;
        *v = yi;
    }
}

fn lsp_interpolate(old: &[f32], new: &[f32], lsp: &mut [f32], sub: usize, nb: usize, margin: f32) {
    let t = (1.0 + sub as f32) / nb as f32;
    let len = lsp.len();
    for i in 0..len { lsp[i] = (1.0 - t) * old[i] + t * new[i]; }
    if lsp[0] < margin { lsp[0] = margin; }
    if lsp[len - 1] > std::f32::consts::PI - margin { lsp[len - 1] = std::f32::consts::PI - margin; }
    for i in 1..len - 1 {
        if lsp[i] < lsp[i - 1] + margin { lsp[i] = lsp[i - 1] + margin; }
        if lsp[i] > lsp[i + 1] - margin { lsp[i] = 0.5 * lsp[i] + 0.5 * (lsp[i + 1] - margin); }
    }
}

fn lsp_to_lpc(freq: &[f32], ak: &mut [f32]) {
    let ord = freq.len();
    let m = ord >> 1;
    let mut wp = [0f32; 4 * NB_ORDER + 2];
    let mut xf = [0f32; NB_ORDER];
    for i in 0..ord { xf[i] = freq[i].cos(); }
    let (mut xin1, mut xin2) = (1f32, 1f32);
    for j in 0..=ord {
        let mut i2 = 0;
        let mut n4 = 0;
        for i in 0..m {
            let n1 = i * 4;
            let xout1 = xin1 - 2.0 * xf[i2] * wp[n1] + wp[n1 + 1];
            let xout2 = xin2 - 2.0 * xf[i2 + 1] * wp[n1 + 2] + wp[n1 + 3];
            wp[n1 + 1] = wp[n1];
            wp[n1 + 3] = wp[n1 + 2];
            wp[n1] = xin1;
            wp[n1 + 2] = xin2;
            xin1 = xout1;
            xin2 = xout2;
            n4 = n1 + 3;
            i2 += 2;
        }
        let xout1 = xin1 + wp[n4 + 1];
        let xout2 = xin2 - wp[n4 + 2];
        if j > 0 { ak[j - 1] = (xout1 + xout2) * 0.5; }
        wp[n4 + 1] = xin1;
        wp[n4 + 2] = xin2;
        xin1 = 0.0;
        xin2 = 0.0;
    }
}

fn split_cb_unquant(exc: &mut [f32], inn: &Innov, b: &mut Bits, seed: &mut u32) {
    match *inn {
        Innov::Noise => for v in exc.iter_mut() { *v = speex_rand(1.0, seed) },
        Innov::Split { size, nb, cb, bits, sign } => {
            let (mut signs, mut ind) = ([false; 10], [0usize; 10]);
            for i in 0..nb {
                signs[i] = sign && b.get(1) != 0;
                ind[i] = b.get(bits) as usize;
            }
            for i in 0..nb {
                let s = if signs[i] { -1.0 } else { 1.0 };
                let row = &cb[(ind[i] * size).min(cb.len() - size)..];
                for j in 0..size { exc[size * i + j] += s * 0.03125 * row[j] as f32; }
            }
        }
    }
}

fn interp_pitch(buf: &[f32], exc: usize, interp: &mut [f32], pitch: i32, len: usize) {
    let at = |k: i64| -> f32 { buf.get(k as usize).copied().filter(|_| k >= 0).unwrap_or(0.0) };
    let e = exc as i64;
    let mut corr = [[0f32; 7]; 4];
    for i in 0..7 {
        let o = e - pitch as i64 - 3 + i as i64;
        corr[0][i] = (0..len as i64).map(|k| at(e + k) * at(o + k)).sum();
    }
    for i in 0..3 {
        for j in 0..7 {
            let i1 = (3 - j as i32).max(0) as usize;
            let i2 = (10 - j as i32).min(7) as usize;
            let mut t = 0f32;
            for k in i1..i2 { t += SHIFT_FILT[i * 7 + k] * corr[0][j + k - 3]; }
            corr[i + 1][j] = t;
        }
    }
    let (mut maxi, mut maxj, mut maxc) = (0usize, 0usize, corr[0][0]);
    for i in 0..4 { for j in 0..7 { if corr[i][j] > maxc { maxc = corr[i][j]; maxi = i; maxj = j; } } }
    let base = e - (pitch as i64 - maxj as i64 + 3);
    for i in 0..len {
        interp[i] = if maxi > 0 {
            (0..7).map(|k| at(base + i as i64 + k - 3) * SHIFT_FILT[(maxi - 1) * 7 + k as usize]).sum()
        } else {
            at(base + i as i64)
        };
    }
}

fn multicomb(buf: &[f32], exc: usize, out: &mut [f32], nsf: usize, pitch: i32, max_pitch: i32, comb_gain: f32) {
    let mut iexc = [0f32; 4 * NB_SUB];
    interp_pitch(buf, exc, &mut iexc[..80], pitch, 80);
    if pitch > max_pitch { interp_pitch(buf, exc, &mut iexc[nsf..nsf + 80], 2 * pitch, 80); } else { interp_pitch(buf, exc, &mut iexc[nsf..nsf + 80], -pitch, 80); }
    let x = &buf[exc..exc + nsf];
    let i0 = &iexc[..nsf];
    let i1 = &iexc[nsf..2 * nsf];
    let iexc0_mag = (1000.0 + inner(i0, i0)).sqrt();
    let iexc1_mag = (1000.0 + inner(i1, i1)).sqrt();
    let exc_mag = (1.0 + inner(x, x)).sqrt();
    let corr0 = inner(i0, x).max(0.0);
    let corr1 = inner(i1, x).max(0.0);
    let pgain1 = if corr0 > iexc0_mag * exc_mag { 1.0 } else { (corr0 / exc_mag) / iexc0_mag };
    let pgain2 = if corr1 > iexc1_mag * exc_mag { 1.0 } else { (corr1 / exc_mag) / iexc1_mag };
    let gg1 = exc_mag / iexc0_mag;
    let gg2 = exc_mag / iexc1_mag;
    let (c1, c2) = if comb_gain > 0.0 { let c1 = 0.4 * comb_gain + 0.07; (c1, 0.5 + 1.72 * (c1 - 0.07)) } else { (0.0, 0.0) };
    let g1 = c1 / (1.0 - c2 * pgain1 * pgain1).max(c1);
    let g2 = c1 / (1.0 - c2 * pgain2 * pgain2).max(c1);
    let (gain0, gain1) = if pitch > max_pitch { (0.7 * g1 * gg1, 0.3 * g2 * gg2) } else { (0.6 * g1 * gg1, 0.6 * g2 * gg2) };
    for i in 0..nsf { out[i] = x[i] + gain0 * i0[i] + gain1 * i1[i]; }
    let new_ener = compute_rms(&out[..nsf]).max(1.0);
    let old_ener = compute_rms(x).max(1.0).min(new_ener);
    let ng = old_ener / new_ener;
    for v in out[..nsf].iter_mut() { *v *= ng; }
}

/// The narrowband layer.
pub struct Nb {
    submode: usize,
    first: bool,
    exc_buf: [f32; NB_DEC_BUFFER],
    old_qlsp: [f32; NB_ORDER],
    interp_qlpc: [f32; NB_ORDER],
    mem_sp: [f32; NB_ORDER],
    mem_hp: [f32; 2],
    pub pi_gain: [f32; 4],
    pub exc_rms: [f32; 4],
    seed: u32,
    voc_m1: f32,
    voc_m2: f32,
    voc_mean: f32,
    voc_offset: i32,
    wideband: bool,
}

/// What in-band side data a frame carried.
#[derive(Default)]
pub struct Side { pub stereo: Option<(f32, f32)> }

pub enum Frame { Ok, End, Bad }

impl Nb {
    pub fn new(wideband: bool) -> Self {
        Nb {
            submode: 5, first: true, exc_buf: [0.0; NB_DEC_BUFFER], old_qlsp: [0.0; NB_ORDER], interp_qlpc: [0.0; NB_ORDER],
            mem_sp: [0.0; NB_ORDER], mem_hp: [0.0; 2], pi_gain: [0.0; 4], exc_rms: [0.0; 4], seed: 1000,
            voc_m1: 0.0, voc_m2: 0.0, voc_mean: 0.0, voc_offset: 0, wideband,
        }
    }

    fn lsp_unquant(kind: Lsp, b: &mut Bits) -> [f32; NB_ORDER] {
        let mut l = [0f32; NB_ORDER];
        for (i, v) in l.iter_mut().enumerate() { *v = 0.25 * i as f32 + 0.25; }
        let id = b.get(6) as usize;
        for i in 0..10 { l[i] += 0.003_906_25 * CDBK_NB[id * 10 + i] as f32; }
        let id = b.get(6) as usize;
        for i in 0..5 { l[i] += 0.001_953_125 * CDBK_NB_LOW1[id * 5 + i] as f32; }
        if kind == Lsp::Nb {
            let id = b.get(6) as usize;
            for i in 0..5 { l[i] += 0.000_976_562_5 * CDBK_NB_LOW2[id * 5 + i] as f32; }
        }
        let id = b.get(6) as usize;
        for i in 0..5 { l[i + 5] += 0.001_953_125 * CDBK_NB_HIGH1[id * 5 + i] as f32; }
        if kind == Lsp::Nb {
            let id = b.get(6) as usize;
            for i in 0..5 { l[i + 5] += 0.000_976_562_5 * CDBK_NB_HIGH2[id * 5 + i] as f32; }
        }
        l
    }

    /// Decodes one narrowband frame into out[0..160]; `innov_save` receives the innovation (for a high band to fold).
    pub fn decode(&mut self, b: &mut Bits, out: &mut [f32], mut innov_save: Option<&mut [f32]>, side: &mut Side) -> Frame {
        // the mode, skipping in-band requests and any wideband layers
        loop {
            if b.left() < 5 { return Frame::End; }
            if b.get(1) != 0 {
                // a wideband layer this (narrowband-only) decoder can't use
                for _ in 0..2 {
                    let sm = b.get(3) as usize;
                    let adv = WB_SKIP[sm];
                    if adv < 0 { return Frame::Bad; }
                    b.skip((adv - 4) as usize);
                    if b.left() < 5 { return Frame::Bad; }
                    if b.get(1) == 0 { break; }
                }
            }
            if b.left() < 4 { return Frame::End; }
            let m = b.get(4);
            match m {
                15 => return Frame::End,
                14 => {
                    let id = b.get(4);
                    if id == 9 {
                        let sign = if b.get(1) != 0 { -1.0 } else { 1.0 };
                        let bal = (sign * 0.25 * b.get(5) as f32).exp();
                        let er = E_RATIO_QUANT[b.get(2) as usize];
                        side.stereo = Some((bal, er));
                    } else {
                        let adv = match id { 0..=1 => 1, 2..=7 => 4, 8..=9 => 8, 10..=11 => 16, 12..=13 => 32, _ => 64 };
                        b.skip(adv);
                    }
                }
                13 => { let n = b.get(4) as usize; b.skip(5 + 8 * n); }
                9..=12 => return Frame::Bad,
                _ => { self.submode = m as usize; break; }
            }
        }
        self.exc_buf.copy_within(NB_FRAME..NB_DEC_BUFFER, 0);
        let Some(sm) = NB_MODES[self.submode] else {
            // no transmission: noise shaped by the last filter
            let mut lpc = [0f32; NB_ORDER];
            let mut t = 0.93f32;
            for i in 0..NB_ORDER { lpc[i] = t * self.interp_qlpc[i]; t *= 0.93; }
            let g = compute_rms(&self.exc_buf[EXC_AT..EXC_AT + NB_FRAME]);
            for v in self.exc_buf[EXC_AT..EXC_AT + NB_FRAME].iter_mut() { *v = speex_rand(g, &mut self.seed); }
            self.first = true;
            iir_mem(&self.exc_buf[EXC_AT..EXC_AT + NB_FRAME], &lpc, &mut out[..NB_FRAME], &mut self.mem_sp);
            if let Some(s) = innov_save.as_deref_mut() { s[..NB_FRAME].fill(0.0); }
            return Frame::Ok;
        };
        let qlsp = Self::lsp_unquant(sm.lsp, b);
        if self.first { self.old_qlsp = qlsp; }
        let mut ol_pitch = 0i32;
        let mut ol_pitch_coef = 0f32;
        if sm.lbr_pitch != -1 { ol_pitch = PITCH_START + b.get(7) as i32; }
        if sm.forced_pitch_gain { ol_pitch_coef = 0.066667 * b.get(4) as f32; }
        let ol_gain = (b.get(5) as f32 / 3.5).exp();
        if self.submode == 1 { b.get(4); }
        let (mut best_pitch, mut best_pitch_gain) = (40i32, 0f32);
        for sub in 0..4 {
            let off = EXC_AT + NB_SUB * sub;
            self.exc_buf[off..off + NB_SUB].fill(0.0);
            let (pit_min, _pit_max) = if sm.lbr_pitch != -1 {
                if sm.lbr_pitch != 0 { ((ol_pitch - sm.lbr_pitch + 1).max(PITCH_START), (ol_pitch + sm.lbr_pitch).min(PITCH_END as i32)) } else { (ol_pitch, ol_pitch) }
            } else { (PITCH_START, PITCH_END as i32) };
            let mut exc32 = [0f32; NB_SUB];
            let mut gain = [0f32; 3];
            let pitch;
            match sm.ltp {
                Ltp::Forced => {
                    let c = ol_pitch_coef.min(0.99);
                    let start = pit_min.max(1) as usize;
                    for i in 0..NB_SUB {
                        exc32[i] = self.exc_buf[off + i - start] * c;
                        self.exc_buf[off + i] = exc32[i];
                    }
                    pitch = start as i32;
                    gain[1] = c;
                }
                Ltp::ThreeTap { cdbk, gain_bits, pitch_bits } => {
                    let p = b.get(pitch_bits) as i32 + pit_min;
                    let gi = b.get(gain_bits) as usize;
                    for k in 0..3 { gain[k] = 0.015625 * cdbk[gi * 4 + k] as f32 + 0.5; }
                    pitch = p;
                    for i in 0..3 {
                        let pp = (p + 1 - i as i32).max(1) as usize;
                        let t1 = NB_SUB.min(pp);
                        for j in 0..t1 { exc32[j] += gain[2 - i] * self.exc_buf[off + j - pp]; }
                        let t3 = NB_SUB.min(pp + p as usize);
                        for j in t1..t3 { exc32[j] += gain[2 - i] * self.exc_buf[(off + j).saturating_sub(pp + p as usize)]; }
                    }
                }
            }
            for v in exc32.iter_mut() { if !(*v >= -32000.0 && *v <= 32000.0) { *v = if *v < -32000.0 { -32000.0 } else if *v > 32000.0 { 32000.0 } else { 0.0 }; } }
            let half = |g: f32| if g > 0.0 { g } else { -0.5 * g };
            let tmp = gain[1].abs() + half(gain[0]) + half(gain[2]);
            let near = |a: i32, b: i32, d: i32| (a - b).abs() < d;
            if (tmp > best_pitch_gain && !near(2 * best_pitch, pitch, 3) && !near(3 * best_pitch, pitch, 4) && !near(4 * best_pitch, pitch, 5))
                || (tmp > 0.6 * best_pitch_gain && (near(best_pitch, 2 * pitch, 3) || near(best_pitch, 3 * pitch, 4) || near(best_pitch, 4 * pitch, 5)))
                || (0.67 * tmp > best_pitch_gain && (near(2 * best_pitch, pitch, 3) || near(3 * best_pitch, pitch, 4) || near(4 * best_pitch, pitch, 5)))
            {
                best_pitch = pitch;
                if tmp > best_pitch_gain { best_pitch_gain = tmp; }
            }
            let ener = match sm.subframe_gain {
                3 => EXC_GAIN_QUANT_SCAL3[b.get(3) as usize] * ol_gain,
                1 => EXC_GAIN_QUANT_SCAL1[b.get(1) as usize] * ol_gain,
                _ => ol_gain,
            };
            let mut innov = [0f32; NB_SUB];
            split_cb_unquant(&mut innov, &sm.innov, b, &mut self.seed);
            for v in innov.iter_mut() { *v *= ener; }
            if sm.double_cb {
                let mut i2 = [0f32; NB_SUB];
                split_cb_unquant(&mut i2, &sm.innov, b, &mut self.seed);
                for i in 0..NB_SUB { innov[i] += i2[i] * 0.454545 * ener; }
            }
            for i in 0..NB_SUB { self.exc_buf[off + i] = exc32[i] + innov[i]; }
            if let Some(s) = innov_save.as_deref_mut() { s[NB_SUB * sub..NB_SUB * sub + NB_SUB].copy_from_slice(&innov); }
            if self.submode == 1 {
                // the vocoder mode: a pulse train at the pitch, mixed with the noise
                let g = (1.5 * (ol_pitch_coef - 0.2)).clamp(0.0, 1.0);
                let exc = &mut self.exc_buf[off..off + NB_SUB];
                exc.fill(0.0);
                if ol_pitch > 0 {
                    while self.voc_offset < NB_SUB as i32 {
                        if self.voc_offset >= 0 { exc[self.voc_offset as usize] = (2.0 * ol_pitch as f32).sqrt() * (g * ol_gain); }
                        self.voc_offset += ol_pitch;
                    }
                    self.voc_offset -= NB_SUB as i32;
                }
                for i in 0..NB_SUB {
                    let exci = exc[i];
                    exc[i] = (0.7 * exc[i] + 0.3 * self.voc_m1) + ((1.0 - 0.85 * g) * innov[i]) - 0.15 * g * self.voc_m2;
                    self.voc_m1 = exci;
                    self.voc_m2 = innov[i];
                    self.voc_mean = 0.8 * self.voc_mean + 0.2 * exc[i];
                    exc[i] -= self.voc_mean;
                }
            }
        }
        // the enhancer (output one subframe behind)
        if sm.comb_gain > 0.0 {
            multicomb(&self.exc_buf, EXC_AT - NB_SUB, &mut out[..2 * NB_SUB], 2 * NB_SUB, best_pitch, 40, sm.comb_gain);
            multicomb(&self.exc_buf, EXC_AT + NB_SUB, &mut out[2 * NB_SUB..4 * NB_SUB], 2 * NB_SUB, best_pitch, 40, sm.comb_gain);
        } else {
            out[..NB_FRAME].copy_from_slice(&self.exc_buf[EXC_AT - NB_SUB..EXC_AT - NB_SUB + NB_FRAME]);
        }
        let mut interp = [0f32; NB_ORDER];
        let mut ak = [0f32; NB_ORDER];
        for sub in 0..4 {
            lsp_interpolate(&self.old_qlsp, &qlsp, &mut interp, sub, 4, 0.002);
            lsp_to_lpc(&interp, &mut ak);
            let mut pi_g = 1f32;
            for i in (0..NB_ORDER).step_by(2) { pi_g += ak[i + 1] - ak[i]; }
            self.pi_gain[sub] = pi_g;
            let off = EXC_AT + NB_SUB * sub;
            self.exc_rms[sub] = compute_rms(&self.exc_buf[off..off + NB_SUB]);
            iir_mem_inplace(&mut out[NB_SUB * sub..NB_SUB * sub + NB_SUB], &self.interp_qlpc, &mut self.mem_sp);
            self.interp_qlpc = ak;
        }
        // high-pass (the output filter of the narrow- or wideband decoder)
        let (den, num): ([f32; 3], [f32; 3]) = if self.wideband { ([1.0, -1.97226, 0.97332], [0.98645, -1.97277, 0.98645]) } else { ([1.0, -1.92683, 0.93071], [0.96446, -1.92879, 0.96446]) };
        for v in out[..NB_FRAME].iter_mut() {
            let x = *v;
            let yi = num[0] * x + self.mem_hp[0];
            self.mem_hp[0] = self.mem_hp[1] + num[1] * x - den[1] * yi;
            self.mem_hp[1] = num[2] * x - den[2] * yi;
            *v = yi;
        }
        self.old_qlsp = qlsp;
        self.first = false;
        Frame::Ok
    }
}

/// A high-band layer (wideband over narrowband, or ultra-wideband over wideband).
pub struct Sb {
    submode: usize,
    first: bool,
    frame: usize,   // this layer's band, in samples per frame (160 or 320)
    sub: usize,     // subframe size (40 or 80)
    folding_gain: f32,
    old_qlsp: [f32; 8],
    interp_qlpc: [f32; 8],
    mem_sp: [f32; 8],
    exc_buf: [f32; 80],
    g0_mem: [f32; QMF_ORDER],
    g1_mem: [f32; QMF_ORDER],
    pub pi_gain: [f32; 4],
    pub exc_rms: [f32; 4],
    seed: u32,
    uwb: bool,
}

impl Sb {
    pub fn new(uwb: bool) -> Self {
        Sb {
            submode: if uwb { 1 } else { 3 }, first: true, frame: if uwb { 320 } else { 160 }, sub: if uwb { 80 } else { 40 },
            folding_gain: if uwb { 0.7 } else { 0.9 }, old_qlsp: [0.0; 8], interp_qlpc: [0.0; 8], mem_sp: [0.0; 8], exc_buf: [0.0; 80],
            g0_mem: [0.0; QMF_ORDER], g1_mem: [0.0; QMF_ORDER], pi_gain: [0.0; 4], exc_rms: [0.0; 4], seed: 1000, uwb,
        }
    }

    fn qmf_synth(x1: &[f32], x2: &[f32], y: &mut [f32], n: usize, mem1: &mut [f32; QMF_ORDER], mem2: &mut [f32; QMF_ORDER]) {
        let (m2, n2) = (QMF_ORDER / 2, n / 2);
        let mut xx1 = [0f32; 352];
        let mut xx2 = [0f32; 352];
        for i in 0..n2 { xx1[i] = x1[n2 - 1 - i]; xx2[i] = x2[n2 - 1 - i]; }
        for i in 0..m2 { xx1[n2 + i] = mem1[2 * i + 1]; xx2[n2 + i] = mem2[2 * i + 1]; }
        let a = &H0;
        let mut i = 0;
        while i < n2 {
            let (mut y0, mut y1, mut y2, mut y3) = (0f32, 0f32, 0f32, 0f32);
            let mut x10 = xx1[n2 - 2 - i];
            let mut x20 = xx2[n2 - 2 - i];
            let mut j = 0;
            while j < m2 {
                let (a0, a1) = (a[2 * j], a[2 * j + 1]);
                let x11 = xx1[n2 - 1 + j - i];
                let x21 = xx2[n2 - 1 + j - i];
                y0 += a0 * (x11 - x21);
                y1 += a1 * (x11 + x21);
                y2 += a0 * (x10 - x20);
                y3 += a1 * (x10 + x20);
                let (a0, a1) = (a[2 * j + 2], a[2 * j + 3]);
                x10 = xx1[n2 + j - i];
                x20 = xx2[n2 + j - i];
                y0 += a0 * (x10 - x20);
                y1 += a1 * (x10 + x20);
                y2 += a0 * (x11 - x21);
                y3 += a1 * (x11 + x21);
                j += 2;
            }
            y[2 * i] = 2.0 * y0;
            y[2 * i + 1] = 2.0 * y1;
            y[2 * i + 2] = 2.0 * y2;
            y[2 * i + 3] = 2.0 * y3;
            i += 2;
        }
        for i in 0..m2 { mem1[2 * i + 1] = xx1[i]; mem2[2 * i + 1] = xx2[i]; }
    }

    /// Decodes the high band into out[frame..2·frame] given the layer below's output in out[0..frame], its gains
    /// (`low_pi`, `low_rms`) and innovation (`low_innov`); then merges both bands into out[0..2·frame].
    pub fn decode(&mut self, b: &mut Bits, out: &mut [f32], low_pi: &[f32; 4], low_rms: &[f32; 4], low_innov: &[f32], mut innov_save: Option<&mut [f32]>) -> Frame {
        let (frame, subn) = (self.frame, self.sub);
        if let Some(s) = innov_save.as_deref_mut() { s[..2 * frame].fill(0.0); }
        if b.left() > 0 && b.peek(1) != 0 {
            b.get(1);
            self.submode = b.get(3) as usize;
            if self.uwb && self.submode > 1 || SB_MODES[self.submode].is_none() && self.submode != 0 { return Frame::Bad; }
        } else {
            self.submode = 0;
        }
        let mut high = [0f32; 320];
        let Some((innov, double)) = SB_MODES[self.submode] else {
            high[..frame].fill(1e-15);
            self.first = true;
            iir_mem_inplace(&mut high[..frame], &self.interp_qlpc, &mut self.mem_sp);
            let mut low = [0f32; 320];
            low[..frame].copy_from_slice(&out[..frame]);
            Self::qmf_synth(&low[..frame], &high[..frame], &mut out[..2 * frame], 2 * frame, &mut self.g0_mem, &mut self.g1_mem);
            return Frame::Ok;
        };
        let mut qlsp = [0f32; 8];
        for (i, v) in qlsp.iter_mut().enumerate() { *v = 0.3125 * i as f32 + 0.75; }
        let id = b.get(6) as usize;
        for i in 0..8 { qlsp[i] += 0.003_906_25 * HIGH_LSP_CDBK[id * 8 + i] as f32; }
        let id = b.get(6) as usize;
        for i in 0..8 { qlsp[i] += 0.001_953_125 * HIGH_LSP_CDBK2[id * 8 + i] as f32; }
        if self.first { self.old_qlsp = qlsp; }
        let mut interp = [0f32; 8];
        let mut ak = [0f32; 8];
        for sub in 0..4 {
            let off = subn * sub;
            lsp_interpolate(&self.old_qlsp, &qlsp, &mut interp, sub, 4, 0.05);
            lsp_to_lpc(&interp, &mut ak);
            self.pi_gain[sub] = 1.0;
            let mut rh = 1f32;
            for i in (0..8).step_by(2) { rh += ak[i + 1] - ak[i]; self.pi_gain[sub] += ak[i] + ak[i + 1]; }
            let filter_ratio = (low_pi[sub] + 0.01) / (rh + 0.01);
            let mut exc = [0f32; 80];
            match innov {
                None => {
                    let g = (0.125 * (b.get(5) as f32 - 10.0)).exp() / filter_ratio;
                    let mut i = 0;
                    while i < subn {
                        exc[i] = self.folding_gain * low_innov[off + i] * g;
                        exc[i + 1] = -self.folding_gain * low_innov[off + i + 1] * g;
                        i += 2;
                    }
                }
                Some(inn) => {
                    let mut gc = 0.87360 * GC_QUANT_BOUND[b.get(4) as usize];
                    if subn == 80 { gc *= 1.4142; }
                    let scale = gc * low_rms[sub] / filter_ratio;
                    split_cb_unquant(&mut exc[..subn], &inn, b, &mut self.seed);
                    for v in exc[..subn].iter_mut() { *v *= scale; }
                    if double {
                        let mut i2 = [0f32; 80];
                        split_cb_unquant(&mut i2[..subn], &inn, b, &mut self.seed);
                        for i in 0..subn { exc[i] += i2[i] * 0.4 * scale; }
                    }
                }
            }
            if let Some(s) = innov_save.as_deref_mut() { for i in 0..subn { s[2 * (off + i)] = exc[i]; } }
            iir_mem(&self.exc_buf[..subn], &self.interp_qlpc, &mut high[off..off + subn], &mut self.mem_sp);
            self.exc_buf[..subn].copy_from_slice(&exc[..subn]);
            self.interp_qlpc = ak;
            self.exc_rms[sub] = compute_rms(&self.exc_buf[..subn]);
        }
        let mut low = [0f32; 320];
        low[..frame].copy_from_slice(&out[..frame]);
        Self::qmf_synth(&low[..frame], &high[..frame], &mut out[..2 * frame], 2 * frame, &mut self.g0_mem, &mut self.g1_mem);
        self.old_qlsp = qlsp;
        self.first = false;
        Frame::Ok
    }
}

/// A whole Speex decoder for one mode (0 narrowband, 1 wideband, 2 ultra-wideband).
pub struct Decoder {
    pub mode: usize,
    nb: Nb,
    wb: Option<Sb>,
    uwb: Option<Sb>,
    // stereo
    balance: f32,
    e_ratio: f32,
    smooth_left: f32,
    smooth_right: f32,
}

impl Decoder {
    pub fn new(mode: usize) -> Self {
        Decoder {
            mode, nb: Nb::new(mode > 0), wb: (mode > 0).then(|| Sb::new(false)), uwb: (mode > 1).then(|| Sb::new(true)),
            balance: 1.0, e_ratio: 0.5, smooth_left: 1.0, smooth_right: 1.0,
        }
    }
    pub fn frame_size(&self) -> usize { 160 << self.mode }

    /// Decodes one frame into out[0..frame_size] (16-bit scale).
    pub fn decode(&mut self, b: &mut Bits, out: &mut [f32]) -> Frame {
        let mut side = Side::default();
        let mut nb_innov = [0f32; 160];
        let mut wb_innov = [0f32; 320];
        let r = self.nb.decode(b, out, if self.mode > 0 { Some(&mut nb_innov) } else { None }, &mut side);
        if let Some((bal, er)) = side.stereo { self.balance = bal; self.e_ratio = er; }
        if !matches!(r, Frame::Ok) { return r; }
        if let Some(wb) = self.wb.as_mut() {
            let (pi, rms) = (self.nb.pi_gain, self.nb.exc_rms);
            let r = wb.decode(b, out, &pi, &rms, &nb_innov, if self.mode > 1 { Some(&mut wb_innov) } else { None });
            if !matches!(r, Frame::Ok) { return r; }
            if let Some(uwb) = self.uwb.as_mut() {
                let (pi, rms) = (wb.pi_gain, wb.exc_rms);
                let r = uwb.decode(b, out, &pi, &rms, &wb_innov, None);
                if !matches!(r, Frame::Ok) { return r; }
            }
        }
        Frame::Ok
    }

    /// Spreads a decoded mono frame (in data[0..n]) to stereo in place (data[0..2n]).
    pub fn stereo(&mut self, data: &mut [f32], n: usize) {
        let e_right = 1.0 / (self.e_ratio * (1.0 + self.balance)).sqrt();
        let e_left = self.balance.sqrt() * e_right;
        for i in (0..n).rev() {
            let t = data[i];
            self.smooth_left = self.smooth_left * 0.98 + e_left * 0.02;
            self.smooth_right = self.smooth_right * 0.98 + e_right * 0.02;
            data[2 * i] = self.smooth_left * t;
            data[2 * i + 1] = self.smooth_right * t;
        }
    }
}
