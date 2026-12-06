//! ATRAC9 (PS Vita / PS4 .at9). A superframe holds 1 or 4 frames of 64 / 128 / 256 samples; each frame is a
//! sequence of blocks (mono, a stereo pair with intensity stereo, or LFE) per the 4-byte configuration word. A
//! block codes quantization units with scale factors (several prediction modes, also from the previous frame),
//! a bit-allocation gradient that sets coarse / fine precisions, Huffman or fixed-length coefficients, and an
//! optional band extension that rebuilds the top bands from mirrored spectrum or noise. Synthesis: a half
//! IMDCT and a sine-shaped overlap window. The band extension's noise comes from a generator restarted per
//! superframe (so a seek reproduces it); other decoders use their own generators, so those bands match them in
//! level, not sample by sample.
use super::at9_tab as t;
use super::dsp::{fmul_window, sext, Bits, Imdct, Vlc};
use super::Codec;

const SCE: u8 = 0;
const CPE: u8 = 1;
const LFE: u8 = 2;

struct Layout { types: &'static [u8], planes: &'static [[usize; 2]] }
const LAYOUTS: [Layout; 6] = [
    Layout { types: &[SCE], planes: &[[0, 0]] },
    Layout { types: &[SCE, SCE], planes: &[[0, 0], [1, 0]] },
    Layout { types: &[CPE], planes: &[[0, 1]] },
    Layout { types: &[CPE, SCE, LFE, CPE], planes: &[[0, 1], [2, 0], [3, 0], [4, 5]] },
    Layout { types: &[CPE, SCE, LFE, CPE, CPE], planes: &[[0, 1], [2, 0], [3, 0], [4, 5], [6, 7]] },
    Layout { types: &[CPE, CPE], planes: &[[0, 1], [2, 3]] },
];
const LAYOUT_CHANNELS: [usize; 6] = [1, 2, 2, 6, 8, 4];

/// The 4-byte configuration word of a RIFF 'fmt ' chunk (after the version).
pub struct Config { pub sri: usize, layout: usize, frame_bytes: usize, frames: usize, log2: u32 }
impl Config {
    pub fn parse(c: &[u8; 4]) -> Result<Config, String> {
        let mut b = Bits::new(c);
        if b.get(8) != 0xFE { return Err("bad ATRAC9 configuration".into()); }
        let sri = b.get(4) as usize;
        let layout = b.get(3) as usize;
        if layout > 5 { return Err("bad ATRAC9 block layout".into()); }
        if b.get1() != 0 { return Err("bad ATRAC9 configuration".into()); }
        let frame_bytes = b.get(11) as usize + 1;
        let sfi = b.get(2);
        if sfi & 1 != 0 { return Err("bad ATRAC9 superframe index".into()); }
        Ok(Config { sri, layout, frame_bytes, frames: 1 << sfi, log2: t::SRI_FRAME_LOG2[sri] as u32 })
    }
    pub fn spf(&self) -> usize { self.frames << self.log2 }
    pub fn channels(&self) -> usize { LAYOUT_CHANNELS[self.layout] }
    pub fn rate(&self) -> u32 { t::SAMPLERATES[self.sri] as u32 }
}

struct Tabs { sf: [Option<Vlc>; 16], coef: Vec<Option<Vlc>> }

fn table(src: &[u8], at: &mut usize, n: usize, offset: i32) -> Vlc {
    let e = &src[*at * 2..(*at + n) * 2];
    *at += n;
    let lens: Vec<u8> = e.chunks(2).map(|p| p[1]).collect();
    let syms: Vec<i32> = e.chunks(2).map(|p| p[0] as i32 + offset).collect();
    Vlc::from_lengths(&lens, &syms)
}

fn tabs() -> &'static Tabs {
    static T: std::sync::OnceLock<Tabs> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut sf: [Option<Vlc>; 16] = Default::default();
        let mut at = 0;
        for i in 1..7 { sf[i] = Some(table(&t::SFB_A_TAB, &mut at, t::HUFFMAN_SF_UNSIGNED[i * 4] as usize, 0)); }
        let mut at = 0;
        for i in 2..6 { sf[8 + i] = Some(table(&t::SFB_B_TAB, &mut at, t::HUFFMAN_SF_SIGNED[i * 4] as usize, -16)); }
        let mut coef: Vec<Option<Vlc>> = (0..64).map(|_| None).collect();
        let mut at = 0;
        for i in 0..2 {
            for j in 2..8 {
                for k in i..4 {
                    let n = t::HUFFMAN_COEFFS[((i * 8 + j) * 4 + k) * 4] as usize;
                    coef[(i * 8 + j) * 4 + k] = Some(table(&t::COEFFS_TAB, &mut at, n, 0));
                }
            }
        }
        Tabs { sf, coef }
    })
}

#[derive(Clone)]
struct Chan {
    band_ext: usize,
    qu: usize,
    ext_data: [i32; 4],
    sf: [i32; 31],
    sf_prev: [i32; 31],
    pc: [i32; 30],
    pf: [i32; 30],
    mask: [i32; 30],
    cbs: [usize; 30],
    qc: [i32; 256],
    qf: [i32; 256],
    coef: [f32; 256],
    prev: [f32; 128],
}
impl Default for Chan {
    fn default() -> Self {
        Chan { band_ext: 0, qu: 0, ext_data: [0; 4], sf: [0; 31], sf_prev: [0; 31], pc: [0; 30], pf: [0; 30], mask: [0; 30], cbs: [0; 30], qc: [0; 256], qf: [0; 256], coef: [0.0; 256], prev: [0.0; 128] }
    }
}

#[derive(Clone, Default)]
struct Block {
    ch: [Chan; 2],
    band_count: usize,
    qu: usize,
    qu_prev: usize,
    stereo_qu: usize,
    has_ext: bool,
    has_ext_data: bool,
    ext_qu: usize,
    grad_mode: u32,
    grad_boundary: usize,
    gradient: [i32; 31],
    base: usize,
    is_signs: [i32; 30],
    reusable: bool,
}

pub struct At9 {
    cfg: Config,
    blocks: Vec<Block>,
    mdct: Imdct,
    win: Vec<f32>,
    curve: Vec<[u8; 48]>,
    temp: Vec<f32>,
    rng: u64,
    count: u64,
}

type R = Result<(), ()>;

impl At9 {
    pub fn new(cfg: &Config, _block: usize) -> At9 {
        tabs();
        let n = 1usize << cfg.log2;
        let pi = std::f64::consts::PI;
        let win = (0..n).map(|i| {
            let s = (((i as f64 + 0.5) / n as f64 * pi - pi / 2.0).sin() * 0.5 + 0.5) as f32;
            let e = (((n as f64 - i as f64 - 0.5) / n as f64 * pi - pi / 2.0).sin() * 0.5 + 0.5) as f32;
            s / (s * s + e * e)
        }).collect();
        // the bit allocation curves: the base curve resampled to every length 1…48
        let mut dist = t::B_DIST;
        if old_curve() { dist[24] = 6; }
        let len = dist.len();
        let curve = (1..=len).map(|i| { let mut c = [0u8; 48]; for j in 0..i { c[j] = dist[j * len / i]; } c }).collect();
        At9 {
            cfg: Config { ..*cfg }, blocks: vec![Block::default(); LAYOUTS[cfg.layout].types.len()],
            mdct: Imdct::new(n, 1.0 / 32768.0), win, curve, temp: vec![0.0; n], rng: 0, count: 0,
        }
    }

    /// Gaussian noise for the band extension (seeded per superframe, so a seek reproduces it)
    fn gauss(&mut self) -> (f64, f64) {
        let mut next = || {
            self.rng ^= self.rng << 13; self.rng ^= self.rng >> 7; self.rng ^= self.rng << 17;
            ((self.rng >> 11) as f64 + 0.5) / (1u64 << 53) as f64
        };
        let (u1, u2) = (next(), next());
        let r = (-2.0 * u1.ln()).sqrt();
        let a = 2.0 * std::f64::consts::PI * u2;
        (r * a.cos(), r * a.sin())
    }

    fn fill_noise(&mut self, b: usize, c: usize, start: usize, count: usize) {
        let mut maxval = 0f32;
        let mut i = 0;
        while i < count {
            let (x, y) = self.gauss();
            let co = &mut self.blocks[b].ch[c].coef;
            if start + i < 256 { co[start + i] = x as f32; }
            if start + i + 1 < 256 { co[start + i + 1] = y as f32; }
            maxval = maxval.max((x as f32).abs()).max((y as f32).abs());
            i += 2;
        }
        let co = &mut self.blocks[b].ch[c].coef;
        if maxval > 0.0 { for v in co[start.min(256)..(start + count).min(256)].iter_mut() { *v /= maxval; } }
    }

    fn band_extension(&mut self, bi: usize, stereo: bool) {
        let qi = self.blocks[bi].qu;
        if !(13..=20).contains(&qi) { return; }
        let grp = &t::BAND_EXT_GROUP[(qi - 13) * 3..(qi - 13) * 3 + 3];
        let gu = [qi, grp[0] as usize, grp[1] as usize, (grp[1] as usize).max(22)];
        let gb = gu.map(|u| t::Q_UNIT_TO_COEFF_IDX[u] as usize);
        for ch in 0..=stereo as usize {
            let c = &mut self.blocks[bi].ch[ch];
            for i in 0..3 {
                for j in 0..gb[i + 1].saturating_sub(gb[i]) {
                    if let Some(k) = gb[i].checked_sub(j + 1) { c.coef[gb[i] + j] = c.coef[k]; }
                }
            }
            let data = c.ext_data.map(|d| d.max(0) as usize);
            match c.band_ext {
                0 => {
                    let mut sf = [0f32; 16];
                    let l = gu[3] - gu[0] - 1;
                    let n_start = t::Q_UNIT_TO_COEFF_IDX[gu[3] - 1] as usize;
                    let n_cnt = t::Q_UNIT_TO_COEFF_CNT[gu[3] - 1] as usize;
                    let m0 = |a: usize, b: usize, d: usize| t::BAND_EXT_SCALES_M0[(a * 5 + b) * 32 + d.min(31)];
                    match grp[2] {
                        3 => { sf[0] = m0(0, 0, data[0]); sf[1] = m0(0, 1, data[0]); sf[2] = m0(0, 2, data[1]); sf[3] = m0(0, 3, data[2]); sf[4] = m0(0, 4, data[3]); }
                        4 => { sf[0] = m0(1, 0, data[0]); sf[1] = m0(1, 1, data[0]); sf[2] = m0(1, 2, data[1]); sf[3] = m0(1, 3, data[2]); sf[4] = m0(1, 4, data[3]); }
                        5 => { sf[0] = m0(2, 0, data[0]); sf[1] = m0(2, 1, data[1]); sf[2] = m0(2, 2, data[1]); }
                        _ => {}
                    }
                    sf[l.min(15)] = t::SCALEFACTOR_C[(c.sf[gu[0]] & 31) as usize];
                    self.fill_noise(bi, ch, n_start, n_cnt);
                    scale_units(&mut self.blocks[bi].ch[ch].coef, &sf, gu[0], gu[3]);
                }
                1 => {
                    let mut sf = [0f32; 16];
                    for i in gu[0]..gu[3] { sf[(i - gu[0]).min(15)] = t::SCALEFACTOR_C[(c.sf[i] & 31) as usize]; }
                    self.fill_noise(bi, ch, gb[0], gb[3] - gb[0]);
                    scale_units(&mut self.blocks[bi].ch[ch].coef, &sf, gu[0], gu[3]);
                }
                2 => {
                    let g = [t::BAND_EXT_SCALES_M2[data[0].min(63)], t::BAND_EXT_SCALES_M2[data[1].min(63)]];
                    for i in 0..2 { for j in gb[i]..gb[i + 1] { c.coef[j] *= g[i]; } }
                }
                3 => {
                    let mut scale = t::BAND_EXT_SCALES_M3[data[0].min(15) * 2];
                    let rate = 2f64.powf(t::BAND_EXT_SCALES_M3[data[1].min(15) * 2 + 1] as f64) as f32;
                    for i in gb[0]..gb[3] { scale *= rate; c.coef[i] *= scale; }
                }
                _ => {
                    let m = t::BAND_EXT_SCALES_M4[data[0].min(7)];
                    let g = [0.7079468 * m, 0.5011902 * m, 0.3548279 * m];
                    for i in 0..3 { for j in gb[i]..gb[i + 1] { c.coef[j] *= g[i]; } }
                }
            }
        }
    }

    fn block(&mut self, b: &mut Bits, bi: usize, frame: usize, out: &mut [Vec<f32>]) -> R {
        let tb = tabs();
        let sri = self.cfg.sri;
        let ty = LAYOUTS[self.cfg.layout].types[bi];
        let first = b.get1() == 0;
        let reuse = b.get1() != 0;
        let stereo = ty == CPE;
        let blk = &mut self.blocks[bi];
        if ty == LFE {
            let c = &mut blk.ch[0];
            let prec = if reuse { 8 } else { 4 };
            c.qu = 2;
            blk.qu = 2;
            c.sf = [0; 31];
            c.qf = [0; 256];
            c.qc = [0; 256];
            for i in 0..2 { c.sf[i] = b.get(5) as i32; c.pc[i] = prec; c.pf[i] = 0; }
            for i in 0..2 {
                for j in t::Q_UNIT_TO_COEFF_IDX[i] as usize..t::Q_UNIT_TO_COEFF_IDX[i + 1] as usize { c.qc[j] = b.get(prec as u32 + 1) as i32; }
            }
            dequantize(c);
            scale(blk, false);
        } else {
            if first && reuse { return Err(()); }
            if !reuse {
                let min_bands = if sri > 7 { 1 } else { 3 };
                blk.reusable = false;
                blk.band_count = b.get(4) as usize + min_bands;
                if blk.band_count > t::SRI_MAX_BANDS[sri] as usize { return Err(()); }
                blk.qu = t::BAND_Q_UNIT_MAP[blk.band_count] as usize;
                blk.ext_qu = blk.qu;
                blk.stereo_qu = blk.qu;
                if stereo {
                    let sb = b.get(4) as usize + min_bands;
                    if sb > blk.band_count { return Err(()); }
                    blk.stereo_qu = t::BAND_Q_UNIT_MAP[sb] as usize;
                }
                blk.has_ext = b.get1() != 0;
                if blk.has_ext {
                    let eb = b.get(4) as usize + min_bands;
                    if eb < blk.band_count || eb > 18 { return Err(()); }
                    blk.ext_qu = t::BAND_Q_UNIT_MAP[eb] as usize;
                }
                blk.reusable = true;
            }
            if !blk.reusable { return Err(()); }
            // bit allocation gradient
            blk.grad_mode = b.get(2);
            let (r0, r1, v0, v1) = if blk.grad_mode != 0 {
                let r0 = b.get(5) as usize;
                let v0 = b.get(5) as i32;
                (r0, 31usize, v0, 31i32)
            } else {
                let r0 = b.get(6) as usize;
                let r1 = b.get(6) as usize + 1;
                let v0 = b.get(5) as i32;
                let v1 = b.get(5) as i32;
                (r0, r1, v0, v1)
            };
            blk.grad_boundary = b.get(4) as usize;
            if r0 >= r1 || r1 > 31 || blk.grad_boundary > blk.qu { return Err(()); }
            gradient(blk, &self.curve[r1 - r0 - 1], r0, r1, v0, v1);
            // intensity stereo
            blk.base = 0;
            if stereo {
                blk.base = b.get1() as usize;
                if b.get1() != 0 {
                    for i in blk.stereo_qu..blk.qu { blk.is_signs[i] = 1 - 2 * b.get1() as i32; }
                } else {
                    blk.is_signs = [1; 30];
                }
            }
            // band extension parameters
            let mut ext_band = 0usize;
            if blk.has_ext {
                if blk.qu < 13 || blk.qu > 20 { return Err(()); }
                ext_band = t::BAND_EXT_GROUP[(blk.qu - 13) * 3 + 2] as usize;
                if stereo {
                    let v = b.get(2) as usize;
                    blk.ch[1].band_ext = if ext_band > 2 { v } else { 4 };
                } else {
                    b.skip(1);
                }
            }
            blk.has_ext_data = b.get1() != 0;
            if blk.has_ext_data {
                if !blk.has_ext {
                    b.skip(2);
                    let n = b.get(5);
                    b.skip(n);
                } else {
                    let v = b.get(2) as usize;
                    blk.ch[0].band_ext = if ext_band > 2 { v } else { 4 };
                    let read = b.get(5) != 0;
                    for i in 0..=stereo as usize {
                        let c = &mut blk.ch[i];
                        let count = t::BAND_EXT_CNT[c.band_ext * 6 + ext_band] as usize;
                        for j in 0..count.min(4) {
                            let len = t::BAND_EXT_LENGTHS[(c.band_ext * 6 + ext_band) * 4 + j] as u32;
                            c.ext_data[j] = if read { b.get(len) as i32 } else { c.ext_data[j].clamp(0, (1 << len) - 1) };
                        }
                    }
                }
            }
            // scale factors, precisions and coefficients per channel
            for i in 0..=stereo as usize {
                blk.ch[i].qu = if i == blk.base { blk.qu } else { blk.stereo_qu };
                read_sf(b, blk, i, first)?;
                calc_precision(blk, i);
                calc_codebooks(blk, i, sri);
                read_coeffs(b, tb, &mut blk.ch[i], sri);
                dequantize(&mut blk.ch[i]);
            }
            blk.qu_prev = if blk.has_ext { blk.ext_qu } else { blk.qu };
            if stereo && blk.qu > blk.stereo_qu {
                let (src, dst) = if blk.base == 0 { let (a, b2) = blk.ch.split_at_mut(1); (&a[0], &mut b2[0]) } else { let (a, b2) = blk.ch.split_at_mut(1); (&b2[0], &mut a[0]) };
                for i in blk.stereo_qu..blk.qu {
                    let s = blk.is_signs[i] as f32;
                    for j in t::Q_UNIT_TO_COEFF_IDX[i] as usize..t::Q_UNIT_TO_COEFF_IDX[i + 1] as usize { dst.coef[j] = s * src.coef[j]; }
                }
            }
            scale(blk, stereo);
            if blk.has_ext && blk.has_ext_data { self.band_extension(bi, stereo); }
        }
        // IMDCT and overlap
        let n = 1usize << self.cfg.log2;
        let planes = LAYOUTS[self.cfg.layout].planes[bi];
        for i in 0..=stereo as usize {
            let c = &mut self.blocks[bi].ch[i];
            self.mdct.half(&c.coef[..n], &mut self.temp);
            let dst = &mut out[planes[i]][frame * n..frame * n + n];
            fmul_window(dst, &c.prev[..n / 2], &self.temp[..n / 2], &self.win, n / 2);
            c.prev[..n / 2].copy_from_slice(&self.temp[n / 2..n]);
        }
        Ok(())
    }
}

/// The bit allocation gradient: v0 below unit r0, v1 from r1 on, the allocation curve between.
fn gradient(blk: &mut Block, curve: &[u8; 48], r0: usize, r1: usize, v0: i32, v1: i32) {
    let values = v1 - v0;
    let sign = if values < 0 { -1 } else { 1 };
    let base = v0 + sign;
    let sc = (values.abs() - 1) as f32 / 31.0;
    for i in 0..=blk.qu { blk.gradient[i] = if i >= r0 { v1 } else { v0 }; }
    for i in r0..r1 { blk.gradient[i] = base + sign * ((sc * curve[i - r0] as f32) as i32); }
}

/// FFmpeg up to 8.0 had 6 for the base curve's 25th value (fixed to 16 in 2026; tests only: to show that
/// everything else matches that release exactly).
#[cfg(test)]
pub static OLD_CURVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
fn old_curve() -> bool {
    #[cfg(test)]
    { OLD_CURVE.load(std::sync::atomic::Ordering::Relaxed) }
    #[cfg(not(test))]
    { false }
}

fn scale_units(coef: &mut [f32; 256], sf: &[f32; 16], s: usize, e: usize) {
    for i in s..e {
        let f = sf[(i - s).min(15)];
        for j in t::Q_UNIT_TO_COEFF_IDX[i] as usize..t::Q_UNIT_TO_COEFF_IDX[i + 1] as usize { coef[j] *= f; }
    }
}

fn dequantize(c: &mut Chan) {
    c.coef = [0.0; 256];
    for i in 0..c.qu {
        let qc = t::QUANT_STEP_COARSE[c.pc[i].clamp(0, 15) as usize];
        let qf = t::QUANT_STEP_FINE[c.pf[i].clamp(0, 15) as usize];
        for j in t::Q_UNIT_TO_COEFF_IDX[i] as usize..t::Q_UNIT_TO_COEFF_IDX[i + 1] as usize {
            c.coef[j] = c.qc[j] as f32 * qc + c.qf[j] as f32 * qf;
        }
    }
}

fn scale(blk: &mut Block, stereo: bool) {
    let qu = blk.qu;
    for c in blk.ch.iter_mut().take(1 + stereo as usize) {
        for j in 0..qu {
            let s = t::SCALEFACTOR_C[(c.sf[j] & 31) as usize];
            for k in t::Q_UNIT_TO_COEFF_IDX[j] as usize..t::Q_UNIT_TO_COEFF_IDX[j + 1] as usize { c.coef[k] *= s; }
        }
    }
}

fn read_sf(b: &mut Bits, blk: &mut Block, ci: usize, first: bool) -> R {
    const MODE_MAP: [[u32; 4]; 2] = [[0, 1, 2, 3], [0, 2, 3, 4]];
    let tb = tabs();
    let mode = MODE_MAP[ci][b.get(2) as usize];
    let ext_qu = blk.ext_qu;
    let (qu_prev,) = (blk.qu_prev,);
    let ch0_sf = blk.ch[0].sf;
    let c = &mut blk.ch[ci];
    c.sf = [0; 31];
    if first && (mode == 4 || (mode == 3 && ci == 0)) { return Err(()); }
    match mode {
        0 => {
            let w = &t::SF_WEIGHTS[b.get(3) as usize * 32..];
            let base = b.get(5) as i32;
            let len = b.get(2) + 3;
            let v = tb.sf[len as usize].as_ref().unwrap();
            c.sf[0] = b.get(len) as i32;
            for i in 1..ext_qu { c.sf[i] = (c.sf[i - 1] + v.read(b)) & ((1 << len) - 1); }
            for i in 0..ext_qu { c.sf[i] += base - w[i] as i32; }
        }
        1 => {
            let len = b.get(2) + 2;
            let base = if len < 5 { b.get(5) as i32 } else { 0 };
            for i in 0..ext_qu { c.sf[i] = base + b.get(len) as i32; }
        }
        2 | 4 => {
            let (baseline, blen) = if mode == 4 { (c.sf_prev, qu_prev) } else if ci != 0 { (ch0_sf, ext_qu) } else { (c.sf_prev, qu_prev) };
            let len = b.get(2) + 2;
            let n = ext_qu.min(blen);
            let v = tb.sf[8 + len as usize].as_ref().unwrap();
            for i in 0..n { c.sf[i] = baseline[i] + v.read(b); }
            for i in n..ext_qu { c.sf[i] = b.get(5) as i32; }
        }
        _ => {
            let (baseline, blen) = if ci != 0 { (ch0_sf, ext_qu) } else { (c.sf_prev, qu_prev) };
            let base = b.get(5) as i32 - 16;
            let len = b.get(2) + 1;
            let n = ext_qu.min(blen);
            let v = tb.sf[len as usize].as_ref().unwrap();
            c.sf[0] = b.get(len) as i32;
            for i in 1..n { c.sf[i] = (c.sf[i - 1] + v.read(b)) & ((1 << len) - 1); }
            for i in 0..n { c.sf[i] += base + baseline[i]; }
            for i in n..ext_qu { c.sf[i] = b.get(5) as i32; }
        }
    }
    if c.sf[..ext_qu].iter().any(|&s| !(0..=31).contains(&s)) { return Err(()); }
    c.sf_prev = c.sf;
    Ok(())
}

fn calc_precision(blk: &mut Block, ci: usize) {
    let (qu, mode, boundary, grad) = (blk.qu, blk.grad_mode, blk.grad_boundary, blk.gradient);
    let c = &mut blk.ch[ci];
    c.mask = [0; 30];
    for i in 1..qu {
        let delta = (c.sf[i] - c.sf[i - 1]).abs() - 1;
        if delta > 0 {
            let neg = (c.sf[i - 1] > c.sf[i]) as usize;
            c.mask[i - neg] += delta.min(5);
        }
    }
    for i in 0..qu {
        if mode != 0 {
            c.pc[i] = c.sf[i] + c.mask[i] - grad[i];
            if c.pc[i] >= 0 {
                c.pc[i] = match mode { 1 => c.pc[i] >> 1, 2 => (3 * c.pc[i]) >> 3, _ => c.pc[i] >> 2 };
            }
        } else {
            c.pc[i] = c.sf[i] - grad[i];
        }
    }
    for i in 0..qu { c.pc[i] = c.pc[i].max(1); }
    for i in 0..boundary.min(30) { c.pc[i] += 1; }
    for i in 0..qu {
        c.pf[i] = 0;
        if c.pc[i] > 15 { c.pf[i] = c.pc[i].min(30) - 15; c.pc[i] = 15; }
    }
}

fn calc_codebooks(blk: &mut Block, ci: usize, sri: usize) {
    let c = &mut blk.ch[ci];
    c.cbs = [0; 30];
    let q = c.qu;
    if q <= 1 || sri > 7 { return; }
    let last = c.sf[q];
    c.sf[q] = c.sf[q - 1];
    let mut avg = 0;
    if q > 12 { for i in 0..12 { avg += c.sf[i]; } avg = (avg + 6) / 12; }
    for i in 8..q {
        let (prev, cur, next) = (c.sf[i - 1], c.sf[i], c.sf[i + 1]);
        if cur - prev.min(next) >= 3 || 2 * cur - prev - next >= 3 { c.cbs[i] = 1; }
    }
    for i in 12..q {
        let cur = c.sf[i];
        let cnd = (t::Q_UNIT_TO_COEFF_CNT[i] == 16) as i32;
        let min = c.sf[i + 1].min(c.sf[i - 1]);
        if c.cbs[i] != 0 { continue; }
        c.cbs[i] = (cur - min >= 2 && cur >= avg - cnd) as usize;
    }
    c.sf[q] = last;
}

fn read_coeffs(b: &mut Bits, tb: &Tabs, c: &mut Chan, sri: usize) {
    let max_prec = if sri > 7 { 1 } else { 7 };
    c.qc = [0; 256];
    for i in 0..c.qu {
        let at = t::Q_UNIT_TO_COEFF_IDX[i] as usize;
        let bands = t::Q_UNIT_TO_COEFF_CNT[i] as usize;
        let prec = c.pc[i] + 1;
        if prec <= max_prec {
            let (cb, cbi) = (c.cbs[i], t::Q_UNIT_TO_CODEBOOKIDX[i] as usize);
            let k = ((cb * 8 + prec as usize) * 4 + cbi) as usize;
            let h = &t::HUFFMAN_COEFFS[k * 4..k * 4 + 4];
            let (cnt, pow, bits) = (h[1] as usize, h[2] as u32, h[3] as u32);
            let Some(v) = tb.coef[k].as_ref() else { continue };
            let mut p = at;
            for _ in 0..bands >> pow {
                let mut val = v.read(b) as u32 & 0xFFFF;
                for _ in 0..cnt {
                    if p < 256 { c.qc[p] = sext(val, bits); }
                    p += 1;
                    val >>= bits;
                }
            }
        } else {
            for j in 0..bands { c.qc[at + j] = b.sget(prec as u32); }
        }
    }
    c.qf = [0; 256];
    for i in 0..c.qu {
        if c.pf[i] <= 0 { continue; }
        let len = c.pf[i] as u32 + 1;
        for j in t::Q_UNIT_TO_COEFF_IDX[i] as usize..t::Q_UNIT_TO_COEFF_IDX[i + 1] as usize { c.qf[j] = b.sget(len); }
    }
}

impl Codec for At9 {
    fn decode(&mut self, pkt: &[u8], out: &mut [Vec<f32>]) -> bool {
        // the band extension's noise restarts from this superframe's number
        self.rng = 0x9E37_79B9_7F4A_7C15 ^ self.count.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1;
        self.count += 1;
        let frames = (pkt.len() / self.cfg.frame_bytes).min(self.cfg.frames);
        if frames < self.cfg.frames { return false; }
        let mut b = Bits::new(pkt);
        for f in 0..frames {
            for bi in 0..self.blocks.len() {
                if self.block(&mut b, bi, f, out).is_err() { return false; }
                b.align();
            }
        }
        !b.over()
    }
    fn seek(&mut self, packet: u64) { self.count = packet; }
}

#[cfg(test)]
mod tests {
    //! A random-stream generator: valid ATRAC9 superframes built field by field (random band layouts, gradients,
    //! scale factor modes, Huffman / fixed-length coefficients, intensity stereo, band extension modes 2–4), each
    //! block checked by decoding it. Written as .at9 files, they let the decoder be compared with the reference
    //! one on a format for which no sample files are public.
    use super::*;

    pub struct W { pub v: Vec<u8>, pub n: usize }
    impl W {
        pub fn new() -> W { W { v: Vec::new(), n: 0 } }
        pub fn put(&mut self, val: u32, bits: u32) {
            for k in (0..bits).rev() {
                if self.n % 8 == 0 { self.v.push(0); }
                if (val >> k) & 1 != 0 { let l = self.v.len() - 1; self.v[l] |= 0x80 >> (self.n % 8); }
                self.n += 1;
            }
        }
        fn append(&mut self, o: &W) { for i in 0..o.n { self.put(((o.v[i / 8] >> (7 - i % 8)) & 1) as u32, 1); } }
        fn align(&mut self) { while self.n % 8 != 0 { self.put(0, 1); } }
    }
    pub struct Rng(pub u64);
    impl Rng {
        pub fn next(&mut self) -> u32 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; (self.0 >> 32) as u32 }
        pub fn below(&mut self, n: u32) -> u32 { if n == 0 { 0 } else { self.next() % n } }
        fn chance(&mut self, pct: u32) -> bool { self.below(100) < pct }
    }

    /// A random choice below n, or one of the listed values of an env knob (e.g. AT9_SF=1,2)
    fn knob(name: &str, n: u32, r: &mut Rng) -> u32 {
        match std::env::var(name) {
            Ok(v) => { let l: Vec<u32> = v.split(',').filter_map(|x| x.parse().ok()).collect(); l[r.below(l.len() as u32) as usize] }
            Err(_) => r.below(n),
        }
    }
    type Codes = Vec<(u32, u32, i32)>;
    fn lists() -> (Vec<Codes>, Vec<Codes>) {
        let pairs = |src: &[u8], at: &mut usize, n: usize, off: i32| {
            let e = &src[*at * 2..(*at + n) * 2];
            *at += n;
            let lens: Vec<u8> = e.chunks(2).map(|p| p[1]).collect();
            let syms: Vec<i32> = e.chunks(2).map(|p| p[0] as i32 + off).collect();
            Vlc::codes(&lens, &syms)
        };
        let mut sf = vec![Vec::new(); 16];
        let mut at = 0;
        for i in 1..7 { sf[i] = pairs(&t::SFB_A_TAB, &mut at, t::HUFFMAN_SF_UNSIGNED[i * 4] as usize, 0); }
        let mut at = 0;
        for i in 2..6 { sf[8 + i] = pairs(&t::SFB_B_TAB, &mut at, t::HUFFMAN_SF_SIGNED[i * 4] as usize, -16); }
        let mut coef = vec![Vec::new(); 64];
        let mut at = 0;
        for i in 0..2 { for j in 2..8 { for k in i..4 { coef[(i * 8 + j) * 4 + k] = pairs(&t::COEFFS_TAB, &mut at, t::HUFFMAN_COEFFS[((i * 8 + j) * 4 + k) * 4] as usize, 0); } } }
        (sf, coef)
    }
    fn put_code(w: &mut W, c: &(u32, u32, i32)) { w.put(c.0, c.1); }
    fn put_sym(w: &mut W, l: &Codes, sym: i32) -> bool {
        match l.iter().find(|c| c.2 == sym) { Some(c) => { put_code(w, c); true } None => false }
    }

    /// One channel's scale factors (mode bits included), random but checked by `read_sf`.
    fn gen_sf(r: &mut Rng, sl: &[Codes], blk: &Block, ci: usize, first: bool) -> (W, Block) {
        for _ in 0..10000 {
            let mut w = W::new();
            let code = knob("AT9_SF", 4, r);
            let mode = [[0, 1, 2, 3], [0, 2, 3, 4]][ci][code as usize];
            // a superframe's first frame doesn't lean on the previous one (Sony's rule; FFmpeg accepts channel 0 mode 2 there)
            if first && (mode == 4 || (ci == 0 && mode >= 2)) { continue; }
            w.put(code, 2);
            let n_ext = blk.ext_qu;
            match mode {
                0 => {
                    w.put(r.below(8), 3);
                    w.put(r.below(32), 5);
                    let lc = r.below(4);
                    let len = lc + 3;
                    w.put(lc, 2);
                    w.put(r.below(4), len);
                    for _ in 1..n_ext { let s = if r.chance(70) { 0 } else { r.below(1 << len) as i32 }; if !put_sym(&mut w, &sl[len as usize], s) { put_code(&mut w, &sl[len as usize][0]); } }
                }
                1 => {
                    let lc = r.below(4);
                    let len = lc + 2;
                    w.put(lc, 2);
                    if len < 5 { w.put(r.below(32 - (1 << len) + 1), 5); }
                    for _ in 0..n_ext { w.put(r.below(1 << len), len); }
                }
                2 | 4 => {
                    let lc = r.below(4);
                    let len = lc + 2;
                    w.put(lc, 2);
                    let blen = if mode == 4 || ci == 0 { blk.qu_prev } else { n_ext };
                    let base = if mode == 4 || ci == 0 { blk.ch[ci].sf_prev } else { blk.ch[0].sf };
                    for i in 0..n_ext.min(blen) {
                        let l = &sl[8 + len as usize];
                        let ok: Vec<&(u32, u32, i32)> = l.iter().filter(|c| (0..=31).contains(&(base[i] + c.2))).collect();
                        if ok.is_empty() { put_code(&mut w, &l[0]); } else { put_code(&mut w, ok[r.below(ok.len() as u32) as usize]); }
                    }
                    for _ in n_ext.min(blen)..n_ext { w.put(r.below(32), 5); }
                }
                _ => {
                    let blen = if ci != 0 { n_ext } else { blk.qu_prev };
                    let base = if ci != 0 { blk.ch[0].sf } else { blk.ch[ci].sf_prev };
                    let n = n_ext.min(blen);
                    let lo = base[..n].iter().copied().min().unwrap_or(0);
                    let hi = base[..n].iter().copied().max().unwrap_or(0);
                    let b0 = (-lo).max(-16);
                    let b1 = (31 - hi).min(15);
                    if b0 > b1 { continue; }
                    w.put((b0 + r.below((b1 - b0 + 1) as u32) as i32 + 16) as u32, 5);
                    let lc = r.below(4);
                    let len = lc + 1;
                    w.put(lc, 2);
                    w.put(0, len);
                    for _ in 1..n { put_sym(&mut w, &sl[len as usize], 0); }
                    for _ in n..n_ext { w.put(r.below(32), 5); }
                }
            }
            let mut b2 = blk.clone();
            let mut bits = Bits::new(&w.v);
            if read_sf(&mut bits, &mut b2, ci, first).is_ok() && bits.pos() == w.n { return (w, b2); }
        }
        panic!("no valid scale factors found");
    }

    /// One block (not byte-aligned), its expected decoder state afterwards checked by decoding it.
    fn gen_block(r: &mut Rng, dec: &mut At9, bi: usize, first: bool, budget: usize) -> W {
        let (sl, cl) = lists();
        let sri = dec.cfg.sri;
        let ty = LAYOUTS[dec.cfg.layout].types[bi];
        for _attempt in 0..1000 {
            let mut w = W::new();
            let mut blk = dec.blocks[bi].clone();
            w.put(!first as u32, 1);
            if ty == LFE {
                let reuse = r.below(2);
                w.put(reuse, 1);
                let prec = if reuse != 0 { 8 } else { 4 };
                for _ in 0..2 { w.put(r.below(32), 5); }
                for _ in 0..4 { w.put(r.below(1 << (prec + 1)), prec + 1); }
            } else {
                let stereo = ty == CPE;
                let reuse = !first && blk.reusable && r.chance(30);
                w.put(reuse as u32, 1);
                let min_bands = if sri > 7 { 1 } else { 3 };
                if !reuse {
                    let maxb = t::SRI_MAX_BANDS[sri] as u32;
                    let bc = min_bands + r.below(maxb - min_bands as u32 + 1).min(15) as usize;
                    w.put((bc - min_bands) as u32, 4);
                    blk.band_count = bc;
                    blk.qu = t::BAND_Q_UNIT_MAP[bc] as usize;
                    blk.ext_qu = blk.qu;
                    blk.stereo_qu = blk.qu;
                    if stereo {
                        let sb = min_bands + r.below((bc - min_bands + 1) as u32) as usize;
                        w.put((sb - min_bands) as u32, 4);
                        blk.stereo_qu = t::BAND_Q_UNIT_MAP[sb] as usize;
                    }
                    blk.has_ext = (13..=20).contains(&blk.qu) && knob("AT9_EXT", 2, r) == 1;
                    w.put(blk.has_ext as u32, 1);
                    if blk.has_ext {
                        let eb = bc + r.below((18 - bc + 1).min(16 - (bc - min_bands)) as u32) as usize;
                        w.put((eb - min_bands) as u32, 4);
                        blk.ext_qu = t::BAND_Q_UNIT_MAP[eb] as usize;
                    }
                    blk.reusable = true;
                }
                // gradient: mostly high values (coarser precisions keep frames small)
                let mode = knob("AT9_GRAD", 4, r);
                w.put(mode, 2);
                let (r0, r1, v0, v1) = if mode != 0 {
                    let r0 = r.below(31) as usize;
                    let v0 = 8 + r.below(24) as i32;
                    w.put(r0 as u32, 5); w.put(v0 as u32, 5);
                    (r0, 31, v0, 31)
                } else {
                    let flat = std::env::var("AT9_FLAT").is_ok();
                    let r0 = if flat { 0 } else { r.below(31) as usize };
                    let r1 = if flat { 31 } else { r0 + 1 + r.below((31 - r0) as u32) as usize };
                    let (v0, v1) = if flat { (20, 20) } else { (8 + r.below(24) as i32, 8 + r.below(24) as i32) };
                    w.put(r0 as u32, 6); w.put((r1 - 1) as u32, 6); w.put(v0 as u32, 5); w.put(v1 as u32, 5);
                    (r0, r1, v0, v1)
                };
                let bnd = r.below(blk.qu.min(15) as u32 + 1) as usize;
                w.put(bnd as u32, 4);
                blk.grad_mode = mode;
                blk.grad_boundary = bnd;
                gradient(&mut blk, &dec.curve[r1 - r0 - 1], r0, r1, v0, v1);
                blk.base = 0;
                if stereo {
                    blk.base = r.below(2) as usize;
                    w.put(blk.base as u32, 1);
                    let signs = r.below(2);
                    w.put(signs, 1);
                    if signs != 0 { for _ in blk.stereo_qu..blk.qu { w.put(r.below(2), 1); } }
                }
                // band extension: modes 2–4 only (0 and 1 add noise, which no two decoders share)
                let mut ext_band = 0usize;
                if blk.has_ext {
                    ext_band = t::BAND_EXT_GROUP[(blk.qu - 13) * 3 + 2] as usize;
                    if stereo {
                        let m = if std::env::var("AT9_NOISE").is_ok() { r.below(4) } else { 2 + r.below(2) } as usize;
                        w.put(m as u32, 2);
                        blk.ch[1].band_ext = if ext_band > 2 { m } else { 4 };
                    } else {
                        w.put(0, 1);
                    }
                }
                let data = knob("AT9_DATA", 2, r) == 1;
                w.put(data as u32, 1);
                if data {
                    if !blk.has_ext {
                        w.put(r.below(4), 2);
                        let n = r.below(32);
                        w.put(n, 5);
                        for _ in 0..n { w.put(r.below(2), 1); }
                    } else {
                        let m = if std::env::var("AT9_NOISE").is_ok() { r.below(4) } else { 2 + r.below(2) } as usize;
                        w.put(m as u32, 2);
                        blk.ch[0].band_ext = if ext_band > 2 { m } else { 4 };
                        w.put(1 + r.below(31), 5);
                        for i in 0..=stereo as usize {
                            let be = blk.ch[i].band_ext;
                            for j in 0..t::BAND_EXT_CNT[be * 6 + ext_band] as usize {
                                let len = t::BAND_EXT_LENGTHS[(be * 6 + ext_band) * 4 + j] as u32;
                                w.put(r.below(1 << len), len);
                            }
                        }
                    }
                }
                for ci in 0..=stereo as usize {
                    blk.ch[ci].qu = if ci == blk.base { blk.qu } else { blk.stereo_qu };
                    let (ws, b2) = gen_sf(r, &sl, &blk, ci, first);
                    blk = b2;
                    w.append(&ws);
                    calc_precision(&mut blk, ci);
                    calc_codebooks(&mut blk, ci, sri);
                    let c = &blk.ch[ci];
                    let max_prec = if sri > 7 { 1 } else { 7 };
                    for i in 0..c.qu {
                        let bands = t::Q_UNIT_TO_COEFF_CNT[i] as usize;
                        let prec = c.pc[i] + 1;
                        if prec <= max_prec {
                            let k = (c.cbs[i] * 8 + prec as usize) * 4 + t::Q_UNIT_TO_CODEBOOKIDX[i] as usize;
                            let l = &cl[k];
                            for _ in 0..bands >> t::HUFFMAN_COEFFS[k * 4 + 2] { put_code(&mut w, &l[r.below(l.len() as u32) as usize]); }
                        } else {
                            for _ in 0..bands { w.put(r.below(1 << prec), prec as u32); }
                        }
                    }
                    for i in 0..c.qu {
                        if c.pf[i] <= 0 { continue; }
                        for _ in 0..t::Q_UNIT_TO_COEFF_CNT[i] { w.put(r.below(1 << (c.pf[i] + 1)), c.pf[i] as u32 + 1); }
                    }
                }
                blk.qu_prev = if blk.has_ext { blk.ext_qu } else { blk.qu };
            }
            if w.n > budget { continue; }
            // the decoder must take exactly these bits
            let saved = dec.blocks[bi].clone();
            let mut out = vec![vec![0f32; dec.cfg.spf()]; 8];
            let mut bits = Bits::new(&w.v);
            if dec.block(&mut bits, bi, 0, &mut out).is_ok() && bits.pos() == w.n { return w; }
            dec.blocks[bi] = saved;
            panic!("generated block rejected by the decoder (read {} of {} bits)", bits.pos(), w.n);
        }
        panic!("no block within the bit budget");
    }

    /// A RIFF .at9 of `supers` random superframes; returns its bytes.
    pub fn gen_file(seed: u64, sri: usize, layout: usize, sfi: u32, frame_bytes: usize, supers: usize, skip: u32) -> Vec<u8> {
        let mut r = Rng(seed | 1);
        let mut cw = W::new();
        cw.put(0xFE, 8); cw.put(sri as u32, 4); cw.put(layout as u32, 3); cw.put(0, 1); cw.put(frame_bytes as u32 - 1, 11); cw.put(sfi, 2); cw.put(0, 3);
        let cfg_bytes: [u8; 4] = cw.v[..4].try_into().unwrap();
        let cfg = Config::parse(&cfg_bytes).unwrap();
        let mut dec = At9::new(&cfg, 0);
        let sbytes = frame_bytes * cfg.frames;
        let mut data = Vec::new();
        for _ in 0..supers {
            let mut sw = W::new();
            for f in 0..cfg.frames {
                for bi in 0..dec.blocks.len() {
                    let budget = (frame_bytes * 8 * (f + 1)).saturating_sub(sw.n + 16 * (dec.blocks.len() - bi));
                    let w = gen_block(&mut r, &mut dec, bi, f == 0, budget);
                    sw.append(&w);
                    sw.align();
                }
            }
            assert!(sw.v.len() <= sbytes);
            sw.v.resize(sbytes, 0);
            data.extend_from_slice(&sw.v);
        }
        let ch = cfg.channels() as u16;
        let total = (supers * cfg.spf()) as u32 - skip;
        let mut f = Vec::new();
        let mut fmt = Vec::new();
        fmt.extend(0xFFFEu16.to_le_bytes()); fmt.extend(ch.to_le_bytes()); fmt.extend(cfg.rate().to_le_bytes());
        fmt.extend(((cfg.rate() as usize * sbytes / cfg.spf()) as u32).to_le_bytes()); fmt.extend((sbytes as u16).to_le_bytes()); fmt.extend(0u16.to_le_bytes());
        fmt.extend(34u16.to_le_bytes()); fmt.extend((cfg.spf() as u16).to_le_bytes()); fmt.extend(0u32.to_le_bytes());
        fmt.extend(super::super::GUID_AT9); fmt.extend(1u32.to_le_bytes()); fmt.extend(cfg_bytes); fmt.extend(0u32.to_le_bytes());
        let mut body = Vec::new();
        body.extend(b"WAVE");
        body.extend(b"fmt "); body.extend((fmt.len() as u32).to_le_bytes()); body.extend(&fmt);
        body.extend(b"fact"); body.extend(12u32.to_le_bytes()); body.extend(total.to_le_bytes()); body.extend(skip.to_le_bytes()); body.extend(skip.to_le_bytes());
        body.extend(b"data"); body.extend((data.len() as u32).to_le_bytes()); body.extend(&data);
        f.extend(b"RIFF"); f.extend((body.len() as u32).to_le_bytes()); f.extend(&body);
        f
    }

    #[test]
    fn every_code_decodes_to_its_symbol() {
        let (sl, cl) = lists();
        let tb = tabs();
        for (k, l) in cl.iter().enumerate() {
            let Some(v) = tb.coef[k].as_ref() else { continue };
            for c in l {
                let mut w = W::new();
                put_code(&mut w, c);
                w.put(0x5A5A, 16);
                let mut b = Bits::new(&w.v);
                assert_eq!(v.read(&mut b), c.2, "table {k} code {:b}/{}", c.0, c.1);
                assert_eq!(b.pos() as u32, c.1);
            }
        }
        for (k, l) in sl.iter().enumerate() {
            let Some(v) = tb.sf[k].as_ref() else { continue };
            for c in l { let mut w = W::new(); put_code(&mut w, c); w.put(0xFFFF, 16); let mut b = Bits::new(&w.v); assert_eq!(v.read(&mut b), c.2); }
        }
        println!("max coefficient code length {}", cl.iter().flatten().map(|c| c.1).max().unwrap());
    }

    #[test]
    fn generated_streams_decode() {
        for (seed, sri, layout, sfi) in [(1u64, 6usize, 2usize, 2u32), (2, 7, 0, 0), (3, 3, 3, 2), (4, 8, 5, 2), (5, 4, 4, 0), (6, 1, 1, 2)] {
            let f = gen_file(seed, sri, layout, sfi, 1024, 3, 64);
            assert!(f.len() > 100);
        }
    }

    /// AT9_GEN=<dir> writes generated .at9 files there (for comparing with the reference decoder).
    #[test]
    fn write_generated() {
        let Ok(dir) = std::env::var("AT9_GEN") else { return };
        if std::env::var("ATRAC9_OLDCURVE").is_ok() { OLD_CURVE.store(true, std::sync::atomic::Ordering::Relaxed); }
        for (name, seed, sri, layout, sfi, fb, n) in [
            ("gen_stereo_44k", 11u64, 6usize, 2usize, 2u32, 1024usize, 40usize),
            ("gen_mono_48k", 12, 7, 0, 0, 512, 120),
            ("gen_51_22k", 13, 3, 3, 2, 2048, 20),
            ("gen_quad_96k", 14, 12, 5, 2, 2048, 20),
            ("gen_71_48k", 15, 7, 4, 2, 2048, 20),
            ("gen_dual_12k", 16, 1, 1, 0, 256, 60),
            ("gen_long_stereo_48k", 17, 7, 2, 2, 1024, 600),
        ] {
            let f = gen_file(seed, sri, layout, sfi, fb, n, 100);
            std::fs::write(std::path::Path::new(&dir).join(format!("{name}.at9")), f).unwrap();
        }
    }
}
