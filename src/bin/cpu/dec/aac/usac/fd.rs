//! USAC's frequency-domain coder (ISO/IEC 23003-3 6.2.9, 7.2–7.9): fd_channel_stream (ics_info, scalefactors,
//! TNS, arithmetic-coded spectra), noise filling, the stereo tools of a channel pair (M/S and complex
//! prediction with its MDST estimate), TNS filtering and the IMDCT with USAC's window sequences, for 1024- and
//! 768-line frames. Spectra are in the 16-bit sample scale, as in the AAC core.
use super::super::bits::{Bits, Vlc};
use super::super::filterbank::Mdct;
use super::super::tables as aac_t;
use super::arith;
use super::lpd::{self, Lpd};
use std::f64::consts::PI;
use std::sync::OnceLock;

pub const ONLY_LONG: u8 = 0;
pub const LONG_START: u8 = 1;
pub const EIGHT_SHORT: u8 = 2;
pub const LONG_STOP: u8 = 3;

pub const SWB_768: [&[u16]; 13] = [
    &SWB_768_96, &SWB_768_96, &SWB_768_64, &SWB_768_48, &SWB_768_48, &SWB_768_48, &SWB_768_24, &SWB_768_24,
    &SWB_768_16, &SWB_768_16, &SWB_768_16, &SWB_768_8, &SWB_768_8,
];
const SWB_768_96: [u16; 38] = [0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 48, 52, 56, 64, 72, 80, 88, 96, 108, 120, 132, 144, 156, 172, 188, 212, 240, 276, 320, 384, 448, 512, 576, 640, 704, 768];
const SWB_768_64: [u16; 42] = [0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 48, 52, 56, 64, 72, 80, 88, 100, 112, 124, 140, 156, 172, 192, 216, 240, 268, 304, 344, 384, 424, 464, 504, 544, 584, 624, 664, 704, 744, 768];
const SWB_768_48: [u16; 44] = [0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 48, 56, 64, 72, 80, 88, 96, 108, 120, 132, 144, 160, 176, 196, 216, 240, 264, 292, 320, 352, 384, 416, 448, 480, 512, 544, 576, 608, 640, 672, 704, 736, 768];
const SWB_768_24: [u16; 44] = [0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 52, 60, 68, 76, 84, 92, 100, 108, 116, 124, 136, 148, 160, 172, 188, 204, 220, 240, 260, 284, 308, 336, 364, 396, 432, 468, 508, 552, 600, 652, 704, 768];
const SWB_768_16: [u16; 40] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 72, 80, 88, 100, 112, 124, 136, 148, 160, 172, 184, 196, 212, 228, 244, 260, 280, 300, 320, 344, 368, 396, 424, 456, 492, 532, 572, 616, 664, 716, 768];
const SWB_768_8: [u16; 38] = [0, 12, 24, 36, 48, 60, 72, 84, 96, 108, 120, 132, 144, 156, 172, 188, 204, 220, 236, 252, 268, 288, 308, 328, 348, 372, 396, 420, 448, 476, 508, 544, 580, 620, 664, 712, 764, 768];
pub const SWB_96: [&[u16]; 13] = [
    &SWB_96_96, &SWB_96_96, &SWB_96_96, &SWB_96_48, &SWB_96_48, &SWB_96_48, &SWB_96_24, &SWB_96_24,
    &SWB_96_16, &SWB_96_16, &SWB_96_16, &SWB_96_8, &SWB_96_8,
];
const SWB_96_96: [u16; 13] = [0, 4, 8, 12, 16, 20, 24, 32, 40, 48, 64, 92, 96];
const SWB_96_48: [u16; 13] = [0, 4, 8, 12, 16, 20, 28, 36, 44, 56, 68, 80, 96];
const SWB_96_24: [u16; 15] = [0, 4, 8, 12, 16, 20, 24, 28, 36, 44, 52, 64, 76, 92, 96];
const SWB_96_16: [u16; 15] = [0, 4, 8, 12, 16, 20, 24, 28, 32, 40, 48, 60, 72, 88, 96];
const SWB_96_8: [u16; 15] = [0, 4, 8, 12, 16, 20, 24, 28, 36, 44, 52, 60, 72, 88, 96];
const TNS_MAX_LONG: [u8; 13] = [31, 31, 34, 40, 42, 51, 47, 47, 43, 43, 43, 40, 40];
const TNS_MAX_SHORT: [u8; 13] = [9, 9, 10, 14, 14, 14, 15, 15, 15, 15, 15, 15, 15];

/// The MDST-from-MDCT estimation filters for the current frame (Table 154): [window sequence: long or short,
/// start, stop, stop-start][previous/current shape: sine-sine, kbd-kbd, sine-kbd, kbd-sine].
const MDST_CUR: [[[f32; 7]; 4]; 4] = [
    [[0.000000, 0.000000, 0.500000, 0.000000, -0.500000, 0.000000, 0.000000],
     [0.091497, 0.000000, 0.581427, 0.000000, -0.581427, 0.000000, -0.091497],
     [0.045748, 0.057238, 0.540714, 0.000000, -0.540714, -0.057238, -0.045748],
     [0.045748, -0.057238, 0.540714, 0.000000, -0.540714, 0.057238, -0.045748]],
    [[0.102658, 0.103791, 0.567149, 0.000000, -0.567149, -0.103791, -0.102658],
     [0.150512, 0.047969, 0.608574, 0.000000, -0.608574, -0.047969, -0.150512],
     [0.104763, 0.105207, 0.567861, 0.000000, -0.567861, -0.105207, -0.104763],
     [0.148406, 0.046553, 0.607863, 0.000000, -0.607863, -0.046553, -0.148406]],
    [[0.102658, -0.103791, 0.567149, 0.000000, -0.567149, 0.103791, -0.102658],
     [0.150512, -0.047969, 0.608574, 0.000000, -0.608574, 0.047969, -0.150512],
     [0.148406, -0.046553, 0.607863, 0.000000, -0.607863, 0.046553, -0.148406],
     [0.104763, -0.105207, 0.567861, 0.000000, -0.567861, 0.105207, -0.104763]],
    [[0.205316, 0.000000, 0.634298, 0.000000, -0.634298, 0.000000, -0.205316],
     [0.209526, 0.000000, 0.635722, 0.000000, -0.635722, 0.000000, -0.209526],
     [0.207421, 0.001416, 0.635010, 0.000000, -0.635010, -0.001416, -0.207421],
     [0.207421, -0.001416, 0.635010, 0.000000, -0.635010, 0.001416, -0.207421]],
];
/// The filters for the previous frame's contribution (Table 155): [long, start or short / stop or stop-start]
/// [previous shape: sine, kbd]; symmetric, the first four taps.
const MDST_PREV: [[[f32; 4]; 2]; 2] = [
    [[0.000000, 0.106103, 0.250000, 0.318310], [0.059509, 0.123714, 0.186579, 0.213077]],
    [[0.038498, 0.039212, 0.039645, 0.039790], [0.026142, 0.026413, 0.026577, 0.026631]],
];

struct Books { sf: Vlc, pow43: Vec<f32> }
fn books() -> &'static Books {
    static B: OnceLock<Books> = OnceLock::new();
    B.get_or_init(|| {
        let codes: Vec<(u32, u8, i32)> = (0..121).map(|i| (aac_t::SF_CODES[i], aac_t::SF_BITS[i], i as i32)).collect();
        Books { sf: Vlc::new(&codes, 8), pow43: (0..8192).map(|q: i32| (q as f64).powf(4.0 / 3.0) as f32).collect() }
    })
}

/// A scalefactor-codebook difference (−60…60), as complex prediction also codes its coefficients.
pub fn sf_delta(b: &mut Bits) -> Option<i32> { books().sf.read(b).map(|v| v - 60) }

#[derive(Debug)]
pub struct Bad;

#[derive(Clone, Default)]
pub struct Tns { n_filt: [u8; 8], length: [[u8; 4]; 8], order: [[u8; 4]; 8], direction: [[bool; 4]; 8], coef: [[[f32; 16]; 4]; 8] }

/// One channel of the core coder: its parsed frame and its state between frames.
pub struct Chan {
    pub n: usize,
    /// current, previous
    pub seq: [u8; 2],
    pub shape: [bool; 2],
    pub max_sfb: usize,
    pub groups: usize,
    pub group_len: [usize; 8],
    pub windows: usize,
    pub swb: &'static [u16],
    pub num_swb: usize,
    tns_max: usize,
    /// scalefactor − 100 per group and band
    sf: [i32; 128],
    q: Vec<i32>,
    pub coef: Vec<f32>,
    pub tns: Tns,
    /// TNS data present (read with the channel, or shared from the pair's)
    pub tns_on: bool,
    noise_level: u32,
    noise_offset: i32,
    arith: arith::State,
    pub seed: u32,
    overlap: Vec<f32>,
    /// the time signal of the frame
    pub out: Vec<f32>,
    /// the last transform's second half before its window (where an LPD frame takes over), or after an LPD
    /// frame the overlap it leaves for the next FD frame
    raw: Vec<f32>,
    /// the LPD coder's state, once the channel has had an LPD frame
    pub lpd: Option<Box<Lpd>>,
    /// the previous frame was LPD
    pub prev_lpd: bool,
    /// FAC data of an FD frame after LPD: present, gain index, coefficients
    fac_on: bool,
    fac_gain: u32,
    fac: [i32; 128],
}

impl Chan {
    pub fn new(n: usize, seed: u32) -> Chan {
        Chan {
            n, seq: [ONLY_LONG; 2], shape: [false; 2], max_sfb: 0, groups: 1, group_len: [1; 8], windows: 1, swb: &[0], num_swb: 0, tns_max: 0,
            sf: [0; 128], q: vec![0; n], coef: vec![0.0; n], tns: Tns::default(), tns_on: false, noise_level: 0, noise_offset: 0,
            arith: arith::State::default(), seed, overlap: vec![0.0; n], out: vec![0.0; n],
            raw: vec![0.0; n], lpd: None, prev_lpd: false, fac_on: false, fac_gain: 0, fac: [0; 128],
        }
    }

    /// The band layout of the current window sequence (grouping from the 7-bit scale_factor_grouping).
    fn layout(&mut self, sf_index: usize, grouping: u32) -> Result<(), Bad> {
        let short = self.seq[0] == EIGHT_SHORT;
        let long = self.n == 1024;
        self.swb = match (short, long) { (true, true) => aac_t::SWB_128[sf_index], (true, false) => SWB_96[sf_index], (false, true) => aac_t::SWB_1024[sf_index], (false, false) => SWB_768[sf_index] };
        self.num_swb = self.swb.len() - 1;
        self.tns_max = if short { TNS_MAX_SHORT[sf_index] } else { TNS_MAX_LONG[sf_index] } as usize;
        self.group_len = [1; 8];
        if short {
            self.windows = 8;
            self.groups = 1;
            for j in 0..7 {
                if grouping & (1 << (6 - j)) != 0 { self.group_len[self.groups - 1] += 1; } else { self.groups += 1; }
            }
        } else {
            self.windows = 1;
            self.groups = 1;
        }
        if self.max_sfb > self.num_swb { self.max_sfb = 0; return Err(Bad); }
        Ok(())
    }

    /// ics_info(): window sequence and shape, max_sfb and grouping.
    pub fn ics_info(&mut self, b: &mut Bits, sf_index: usize) -> Result<(), Bad> {
        self.seq[1] = self.seq[0];
        self.shape[1] = self.shape[0];
        self.seq[0] = b.get(2) as u8;
        self.shape[0] = b.bit();
        let mut grouping = 0;
        if self.seq[0] == EIGHT_SHORT {
            self.max_sfb = b.get(4) as usize;
            grouping = b.get(7);
        } else {
            self.max_sfb = b.get(6) as usize;
        }
        self.layout(sf_index, grouping)
    }

    /// The pair's shared ics_info, copied into the second channel (its own previous sequence and shape kept).
    pub fn copy_window(&mut self, from: &Chan, max_sfb: usize) -> Result<(), Bad> {
        self.seq = [from.seq[0], self.seq[0]];
        self.shape = [from.shape[0], self.shape[0]];
        self.max_sfb = max_sfb;
        self.swb = from.swb;
        self.num_swb = from.num_swb;
        self.tns_max = from.tns_max;
        self.groups = from.groups;
        self.group_len = from.group_len;
        self.windows = from.windows;
        if self.max_sfb > self.num_swb { self.max_sfb = 0; return Err(Bad); }
        Ok(())
    }

    /// The max_sfb field alone (4 or 6 bits by the window sequence).
    pub fn read_max_sfb(&self, b: &mut Bits) -> usize { b.get(if self.seq[0] == EIGHT_SHORT { 4 } else { 6 }) as usize }

    /// tns_data() (USAC widths: 4-bit order for long windows).
    pub fn tns_data(&mut self, b: &mut Bits) {
        let short = self.seq[0] == EIGHT_SHORT;
        let t = &mut self.tns;
        for w in 0..self.windows {
            t.n_filt[w] = b.get(if short { 1 } else { 2 }) as u8;
            if t.n_filt[w] == 0 { continue; }
            let res = b.get(1) as usize;
            for f in 0..t.n_filt[w] as usize {
                t.length[w][f] = b.get(if short { 4 } else { 6 }) as u8;
                t.order[w][f] = b.get(if short { 3 } else { 4 }) as u8;
                if t.order[w][f] > 0 {
                    t.direction[w][f] = b.bit();
                    let compress = b.get(1) as usize;
                    let len = res + 3 - compress;
                    let map: &[f32] = match 2 * compress + res { 0 => &aac_t::TNS_TMP2_MAP_0_3, 1 => &aac_t::TNS_TMP2_MAP_0_4, 2 => &aac_t::TNS_TMP2_MAP_1_3, _ => &aac_t::TNS_TMP2_MAP_1_4 };
                    for i in 0..t.order[w][f] as usize { t.coef[w][f][i] = map[(b.get(len as u32) as usize).min(map.len() - 1)]; }
                }
            }
        }
    }

    /// fd_channel_stream() after its ics_info (read here unless the pair shares one) up to the spectra; then
    /// the spectra are dequantised (with noise filling) into `coef`.
    #[allow(clippy::too_many_arguments)]
    pub fn fd_stream(&mut self, b: &mut Bits, sf_index: usize, noise_filling: bool, common_window: bool, tw: bool, read_tns: bool, indep: bool) -> Result<(), Bad> {
        let global_gain = b.get(8) as i32;
        self.noise_level = 0;
        if noise_filling {
            self.noise_level = b.get(3);
            self.noise_offset = b.get(5) as i32 - 16;
        }
        if !common_window { self.ics_info(b, sf_index)?; }
        if tw && b.bit() {
            // tw_data(): time-warped MDCT is not supported; the ratios are skipped and the frame decoded unwarped
            b.skip(16 * 3);
        }
        // scalefactors: the first band's is the global gain
        let mut sf = global_gain;
        for g in 0..self.groups {
            for s in 0..self.max_sfb {
                if g > 0 || s > 0 { sf += sf_delta(b).ok_or(Bad)?; }
                if !(0..=255).contains(&sf) { return Err(Bad); }
                self.sf[g * self.max_sfb + s] = sf - 100;
            }
        }
        if read_tns { self.tns_data(b); }
        // arithmetic-coded spectra, window by window
        let reset = indep || b.bit();
        let wl = self.n / self.windows;
        let lg = self.swb[self.max_sfb] as usize;
        for w in 0..self.windows {
            let q = &mut self.q[w * wl..(w + 1) * wl];
            if !arith::spectrum(b, &mut self.arith, reset && w == 0, lg, wl, q) { return Err(Bad); }
        }
        // fac_data: the transition from a preceding LPD frame
        self.fac_on = b.bit();
        if self.fac_on {
            self.fac_gain = b.get(7);
            let len = if self.seq[0] == EIGHT_SHORT { self.n / 16 } else { self.n / 8 };
            lpd::read_fac(b, len, &mut self.fac);
        }
        if b.left() < -8 { return Err(Bad); }
        self.dequant(noise_filling);
        Ok(())
    }

    /// Inverse quantisation with the scalefactors, and noise filling of the lines quantised to zero (7.2).
    fn dequant(&mut self, noise_filling: bool) {
        let bk = books();
        let wl = self.n / self.windows;
        self.coef.fill(0.0);
        let mut w0 = 0;
        // noise filling starts at 160 lines (20 for short windows), ¾ of that for 768-line frames
        let start = (if self.windows == 8 { 20 } else { 160 }) * self.n / 1024;
        let noise_val = if self.noise_level > 0 { 2f32.powf((self.noise_level as f32 - 14.0) / 3.0) } else { 0.0 };
        for g in 0..self.groups {
            for s in 0..self.max_sfb {
                let (lo, hi) = (self.swb[s] as usize, self.swb[s + 1] as usize);
                let mut sf = self.sf[g * self.max_sfb + s];
                let nf = noise_filling && lo >= start;
                let mut zero = true;
                if nf {
                    for w in w0..w0 + self.group_len[g] { if self.q[w * wl + lo..w * wl + hi].iter().any(|&x| x != 0) { zero = false; break; } }
                    if zero { sf += self.noise_offset; }
                }
                let gain = 2f64.powf(0.25 * sf as f64) as f32;
                for w in w0..w0 + self.group_len[g] {
                    let o = w * wl;
                    for k in lo..hi {
                        let x = self.q[o + k];
                        if x != 0 {
                            let m = x.unsigned_abs() as usize;
                            let v = if m < 8192 { bk.pow43[m] } else { (m as f64).powf(4.0 / 3.0) as f32 };
                            self.coef[o + k] = if x < 0 { -v * gain } else { v * gain };
                        } else if nf {
                            self.seed = self.seed.wrapping_mul(69069).wrapping_add(5);
                            let v = noise_val * gain;
                            self.coef[o + k] = if self.seed & 0x10000 != 0 { -v } else { v };
                        }
                    }
                }
            }
            w0 += self.group_len[g];
        }
    }

    /// TNS filtering of the spectrum.
    pub fn apply_tns(&mut self) {
        if !self.tns_on { return; }
        let mmm = self.tns_max.min(self.max_sfb);
        if mmm == 0 { return; }
        let wl = self.n / self.windows;
        for w in 0..self.windows {
            let mut bottom = self.num_swb;
            for f in 0..self.tns.n_filt[w] as usize {
                let top = bottom;
                bottom = top.saturating_sub(self.tns.length[w][f] as usize);
                let order = self.tns.order[w][f] as usize;
                if order == 0 { continue; }
                let mut lpc = [0f32; 16];
                for i in 0..order {
                    let r = -self.tns.coef[w][f][i];
                    lpc[i] = r;
                    for j in 0..(i + 1) >> 1 {
                        let (fj, bj) = (lpc[j], lpc[i - 1 - j]);
                        lpc[j] = fj + r * bj;
                        lpc[i - 1 - j] = bj + r * fj;
                    }
                }
                let start = self.swb[bottom.min(mmm)] as usize;
                let end = self.swb[top.min(mmm)] as usize;
                if end <= start { continue; }
                let c = &mut self.coef[w * wl..(w + 1) * wl];
                if self.tns.direction[w][f] {
                    for m in 0..end - start {
                        let p = end - 1 - m;
                        let mut v = c[p];
                        for i in 1..=m.min(order) { v -= c[p + i] * lpc[i - 1]; }
                        c[p] = v;
                    }
                } else {
                    for m in 0..end - start {
                        let p = start + m;
                        let mut v = c[p];
                        for i in 1..=m.min(order) { v -= c[p - i] * lpc[i - 1]; }
                        c[p] = v;
                    }
                }
            }
        }
    }

    /// The frame through the IMDCT and the overlap-add into `out`. After an LPD frame the left half is the
    /// transition (the LPD synthesis up to the folding point, then the FAC or a short overlap), and the start of
    /// the output still gets the bass postfilter.
    pub fn synth(&mut self, bank: &mut Bank) {
        if !self.prev_lpd || self.lpd.is_none() {
            bank.synth(&self.coef, self.seq, self.shape, &mut self.overlap, &mut self.raw, &mut self.out);
            return;
        }
        let short = self.seq[0] == EIGHT_SHORT;
        let lfac = if short { self.n / 16 } else { self.n / 8 };
        let lpd = self.lpd.as_mut().unwrap();
        lpd.to_fd(&mut self.raw);
        let mut facv = [0f32; 256];
        if self.fac_on { lpd.fd_fac(self.fac_gain, &self.fac, lfac, &mut facv); }
        let ov = self.raw.clone();
        bank.synth_after_lpd(&self.coef, self.seq[0], self.shape, &ov, self.fac_on.then_some(&facv[..2 * lfac]), &mut self.overlap, &mut self.raw, &mut self.out);
        lpd.bpf_after(short, &mut self.out);
        self.prev_lpd = false;
    }

    /// An LPD frame (lpd_channel_stream) into `out`: after an FD frame the LPD state starts from that frame's
    /// overlap, and the output's first half combines the two (ISO's td_frm_dec).
    pub fn lpd_frame(&mut self, b: &mut Bits, indep: bool, core_rate: u32) -> Result<(), Bad> {
        let n = self.n;
        let lpd = self.lpd.get_or_insert_with(|| Box::new(Lpd::new(n, core_rate)));
        let short = self.seq[0] == EIGHT_SHORT;
        let after_fd = !self.prev_lpd;
        if after_fd { lpd.begin(&mut self.raw, short, self.shape[0]); }
        let f = lpd.read(b, &mut self.arith, indep)?;
        lpd.decode(&f, &mut self.raw, &mut self.seed, &mut self.out);
        if after_fd {
            let lfac = if short { n / 16 } else { n / 8 };
            let cut = if f.mods[0] == 0 { n / 2 - lfac - 64 } else { n / 2 - lfac };
            self.out[..cut].fill(0.0);
            if f.mods[0] == 0 { self.raw[cut..n / 2].fill(0.0); } else { self.raw[cut..].fill(0.0); }
        }
        for (o, r) in self.out.iter_mut().zip(self.raw.iter_mut()) { *o += *r; *r = 0.0; }
        // what an FD frame after LPD continues from: short-window bookkeeping, the last FD frame's shape
        self.seq = [EIGHT_SHORT, EIGHT_SHORT];
        self.shape = [self.shape[0]; 2];
        self.prev_lpd = true;
        self.overlap.fill(0.0);
        Ok(())
    }

    /// A frame that couldn't be decoded: silence out, and the next frame starts without overlap.
    pub fn silence(&mut self) {
        self.out.fill(0.0);
        self.overlap.fill(0.0);
        self.raw.fill(0.0);
        self.coef.fill(0.0);
        self.prev_lpd = false;
        if let Some(l) = self.lpd.as_mut() { l.reset(); }
    }
}

fn sine(n: usize) -> Vec<f32> { (0..n).map(|i| ((i as f64 + 0.5) * PI / (2.0 * n as f64)).sin() as f32).collect() }

fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term) = (1.0, 1.0);
    let q = x * x / 4.0;
    for k in 1..200 {
        term *= q / (k as f64 * k as f64);
        sum += term;
        if term < sum * 1e-17 { break; }
    }
    sum
}

/// The rising half (n values) of a KBD window of length 2n.
pub fn kbd(n: usize, alpha: f64) -> Vec<f32> {
    let alpha2 = 4.0 * (alpha * PI / n as f64).powi(2);
    let temp: Vec<f64> = (0..=n / 2).map(|i| bessel_i0(((i * (n - i)) as f64 * alpha2).sqrt())).collect();
    let mut scale = 0.0;
    for (i, t) in temp.iter().enumerate() { scale += t * if i > 0 && i < n / 2 { 2.0 } else { 1.0 }; }
    let scale = 1.0 / (scale + 1.0);
    let mut sum = 0.0;
    (0..n).map(|i| { sum += if i <= n / 2 { temp[i] } else { temp[n - i] }; (sum * scale).sqrt() as f32 }).collect()
}

/// The inverse transforms and windows of one frame length.
pub struct Bank {
    n: usize,
    long: Mdct,
    short: Mdct,
    /// rising window halves: [sine, kbd]
    wl: [Vec<f32>; 2],
    ws: [Vec<f32>; 2],
    buf: Vec<f32>,
    frame: Vec<f32>,
}

impl Bank {
    pub fn new(n: usize) -> Bank {
        let s = n / 8;
        Bank { n, long: Mdct::new(n), short: Mdct::new(s), wl: [sine(n), kbd(n, 4.0)], ws: [sine(s), kbd(s, 6.0)], buf: vec![0.0; 2 * n], frame: vec![0.0; 2 * n] }
    }

    /// One frame: the left half overlaps long only when both this sequence and the previous one are long there
    /// (a "meaningless" long/short transition is taken as short); the right half is short after a start window.
    pub fn synth(&mut self, coef: &[f32], seq: [u8; 2], shape: [bool; 2], overlap: &mut [f32], raw: &mut [f32], out: &mut [f32]) {
        let n = self.n;
        let ls = n / 8;
        let flat = n / 2 - ls / 2;
        let (cur, prev) = (shape[0] as usize, shape[1] as usize);
        if seq[0] == EIGHT_SHORT {
            self.frame.fill(0.0);
            for b in 0..8 {
                self.short.inverse(&coef[b * ls..(b + 1) * ls], &mut self.buf[..2 * ls]);
                let rise = &self.ws[if b == 0 { prev } else { cur }];
                let fall = &self.ws[cur];
                let at = flat + b * ls;
                for i in 0..ls {
                    self.frame[at + i] += self.buf[i] * rise[i];
                    self.frame[at + ls + i] += self.buf[ls + i] * fall[ls - 1 - i];
                }
            }
        } else {
            self.long.inverse(coef, &mut self.buf);
            let long_left = matches!(seq[1], ONLY_LONG | LONG_STOP) && matches!(seq[0], ONLY_LONG | LONG_START);
            if long_left {
                let w = &self.wl[prev];
                for i in 0..n { self.frame[i] = self.buf[i] * w[i]; }
            } else {
                let w = &self.ws[prev];
                self.frame[..flat].fill(0.0);
                for i in 0..ls { self.frame[flat + i] = self.buf[flat + i] * w[i]; }
                self.frame[flat + ls..n].copy_from_slice(&self.buf[flat + ls..n]);
            }
            if seq[0] == LONG_START {
                let w = &self.ws[cur];
                self.frame[n..n + flat].copy_from_slice(&self.buf[n..n + flat]);
                for i in 0..ls { self.frame[n + flat + i] = self.buf[n + flat + i] * w[ls - 1 - i]; }
                self.frame[n + flat + ls..].fill(0.0);
            } else {
                let w = &self.wl[cur];
                for i in 0..n { self.frame[n + i] = self.buf[n + i] * w[n - 1 - i]; }
            }
        }
        for i in 0..n { out[i] = overlap[i] + self.frame[i]; }
        overlap[..n].copy_from_slice(&self.frame[n..2 * n]);
        self.keep_raw(seq[0], raw);
    }

    /// The second half without the last window's fall (an LPD frame next applies its own).
    fn keep_raw(&self, seq: u8, raw: &mut [f32]) {
        let n = self.n;
        if seq == EIGHT_SHORT {
            let ls = n / 8;
            raw[..n].copy_from_slice(&self.frame[n..2 * n]);
            let at = n / 2 - ls / 2;
            raw[at..at + ls].copy_from_slice(&self.buf[ls..2 * ls]);
        } else {
            raw[..n].copy_from_slice(&self.buf[n..2 * n]);
        }
    }

    /// A frame after an LPD frame: its left half starts at the folding point with a slope of 2·lfac (n/8, n/16
    /// for short windows). With FAC the LPD overlap `ov` ends there, the slope's upper half windows the transform
    /// and the FAC signal (2·lfac) is added; without, `ov` (a TCX tail) and the transform overlap on the slope.
    #[allow(clippy::too_many_arguments)]
    pub fn synth_after_lpd(&mut self, coef: &[f32], seq: u8, shape: [bool; 2], ov: &[f32], fac: Option<&[f32]>, overlap: &mut [f32], raw: &mut [f32], out: &mut [f32]) {
        let n = self.n;
        let ls = n / 8;
        let short = seq == EIGHT_SHORT;
        let lfac = if short { n / 16 } else { n / 8 };
        let w = lpd::slope(2 * lfac, shape[1]);
        let flat = n / 2 - lfac;
        let cur = shape[0] as usize;
        self.frame.fill(0.0);
        if short {
            let sflat = n / 2 - ls / 2;
            for b in 0..8 {
                self.short.inverse(&coef[b * ls..(b + 1) * ls], &mut self.buf[..2 * ls]);
                let at = sflat + b * ls;
                let fall = &self.ws[cur];
                if b == 0 {
                    for i in if fac.is_some() { lfac } else { 0 }..ls { self.frame[at + i] += self.buf[i] * w[i]; }
                } else {
                    for i in 0..ls { self.frame[at + i] += self.buf[i] * self.ws[cur][i]; }
                }
                for i in 0..ls { self.frame[at + ls + i] += self.buf[ls + i] * fall[ls - 1 - i]; }
            }
        } else {
            self.long.inverse(coef, &mut self.buf);
            let from = if fac.is_some() { n / 2 } else { flat };
            for i in from..flat + 2 * lfac { self.frame[i] = self.buf[i] * w[i - flat]; }
            self.frame[flat + 2 * lfac..n].copy_from_slice(&self.buf[flat + 2 * lfac..n]);
            let lflat = n / 2 - ls / 2;
            if seq == LONG_START {
                let wr = &self.ws[cur];
                self.frame[n..n + lflat].copy_from_slice(&self.buf[n..n + lflat]);
                for i in 0..ls { self.frame[n + lflat + i] = self.buf[n + lflat + i] * wr[ls - 1 - i]; }
            } else {
                let wr = &self.wl[cur];
                for i in 0..n { self.frame[n + i] = self.buf[n + i] * wr[n - 1 - i]; }
            }
        }
        match fac {
            Some(f) => {
                for i in 0..n / 2 { out[i] = ov[i] + self.frame[i]; }
                out[n / 2..n].copy_from_slice(&self.frame[n / 2..n]);
                for i in 0..2 * lfac { out[n / 2 + i] += f[i]; }
            }
            None => {
                for i in 0..n {
                    let o = if i < flat { ov[i] } else if i < flat + 2 * lfac { ov[i] * w[2 * lfac - 1 - (i - flat)] } else { 0.0 };
                    out[i] = o + self.frame[i];
                }
            }
        }
        overlap[..n].copy_from_slice(&self.frame[n..2 * n]);
        self.keep_raw(seq, raw);
    }
}

/// The stereo side of a channel pair: M/S or complex prediction, and what prediction keeps between frames.
pub struct Stereo {
    pub ms_mode: u32,
    pub max_sfb_ste: usize,
    ms_used: [[bool; 64]; 8],
    // complex prediction
    pred_dir: bool,
    complex_coef: bool,
    use_prev_frame: bool,
    alpha_re: [[i32; 64]; 8],
    alpha_im: [[i32; 64]; 8],
    alpha_re_prev: [[i32; 64]; 8],
    alpha_im_prev: [[i32; 64]; 8],
    groups_prev: usize,
    /// the previous frame's final spectra (for its downmix), when usable
    prev_spec: [Vec<f32>; 2],
    pub prev_ok: bool,
    dmx_re: Vec<f32>,
    dmx_im: Vec<f32>,
    dmx_prev: Vec<f32>,
}

impl Stereo {
    pub fn new(n: usize) -> Stereo {
        Stereo {
            ms_mode: 0, max_sfb_ste: 0, ms_used: [[false; 64]; 8], pred_dir: false, complex_coef: false, use_prev_frame: false,
            alpha_re: [[0; 64]; 8], alpha_im: [[0; 64]; 8], alpha_re_prev: [[0; 64]; 8], alpha_im_prev: [[0; 64]; 8], groups_prev: 0,
            prev_spec: [vec![0.0; n], vec![0.0; n]], prev_ok: false, dmx_re: vec![0.0; n], dmx_im: vec![0.0; n], dmx_prev: vec![0.0; n],
        }
    }

    /// No common window this frame: prediction can't refer back to this frame's coefficients.
    pub fn no_common(&mut self) {
        self.ms_mode = 0;
        self.alpha_re_prev = [[0; 64]; 8];
        self.alpha_im_prev = [[0; 64]; 8];
    }

    /// ms_mask_present and its mask, or cplx_pred_data(); `ch0` has the frame's (shared) window.
    pub fn read(&mut self, b: &mut Bits, ch0: &Chan, max_sfb_ste: usize, cplx_allowed: bool, indep: bool) -> Result<(), Bad> {
        self.max_sfb_ste = max_sfb_ste;
        self.ms_mode = b.get(2);
        self.ms_used = [[false; 64]; 8];
        match self.ms_mode {
            1 => for g in 0..ch0.groups { for s in 0..max_sfb_ste { self.ms_used[g][s] = b.bit(); } },
            2 => for g in 0..ch0.groups { for s in 0..max_sfb_ste { self.ms_used[g][s] = true; } },
            3 if cplx_allowed => self.read_cplx(b, ch0, indep)?,
            3 => self.ms_mode = 0,
            _ => {}
        }
        Ok(())
    }

    fn read_cplx(&mut self, b: &mut Bits, ch0: &Chan, indep: bool) -> Result<(), Bad> {
        let n = self.max_sfb_ste;
        if b.bit() {
            for g in 0..ch0.groups { for s in 0..n { self.ms_used[g][s] = true; } }
        } else {
            for g in 0..ch0.groups {
                let mut s = 0;
                while s < n {
                    let v = b.bit();
                    self.ms_used[g][s] = v;
                    if s + 1 < n { self.ms_used[g][s + 1] = v; }
                    s += 2;
                }
            }
        }
        self.pred_dir = b.bit();
        self.complex_coef = b.bit();
        self.use_prev_frame = self.complex_coef && !indep && b.bit();
        let delta_time = !indep && b.bit();
        let (cur_short, prev_short) = (ch0.seq[0] == EIGHT_SHORT, ch0.seq[1] == EIGHT_SHORT);
        if cur_short != prev_short {
            self.alpha_re_prev = [[0; 64]; 8];
            self.alpha_im_prev = [[0; 64]; 8];
        }
        self.alpha_re = [[0; 64]; 8];
        self.alpha_im = [[0; 64]; 8];
        for g in 0..ch0.groups {
            let mut s = 0;
            while s < n {
                let (lr, li) = if delta_time {
                    if g > 0 { (self.alpha_re[g - 1][s], self.alpha_im[g - 1][s]) }
                    else if cur_short && prev_short {
                        let gp = self.groups_prev.max(1) - 1;
                        (self.alpha_re_prev[gp][s], self.alpha_im_prev[gp][s])
                    } else { (self.alpha_re_prev[g][s], self.alpha_im_prev[g][s]) }
                } else if s > 0 { (self.alpha_re[g][s - 1], self.alpha_im[g][s - 1]) } else { (0, 0) };
                if self.ms_used[g][s] {
                    self.alpha_re[g][s] = lr - sf_delta(b).ok_or(Bad)?;
                    self.alpha_im[g][s] = if self.complex_coef { li - sf_delta(b).ok_or(Bad)? } else { 0 };
                } else {
                    self.alpha_re[g][s] = 0;
                    self.alpha_im[g][s] = 0;
                }
                if s + 1 < n {
                    self.alpha_re[g][s + 1] = self.alpha_re[g][s];
                    self.alpha_im[g][s + 1] = self.alpha_im[g][s];
                }
                self.alpha_re_prev[g][s] = self.alpha_re[g][s];
                self.alpha_im_prev[g][s] = self.alpha_im[g][s];
                s += 2;
            }
        }
        self.groups_prev = ch0.groups;
        Ok(())
    }

    /// M/S or complex prediction on the pair's spectra.
    pub fn apply(&mut self, c0: &mut Chan, c1: &mut Chan) {
        match self.ms_mode {
            1 | 2 => {
                let wl = c0.n / c0.windows;
                let mut w0 = 0;
                for g in 0..c0.groups {
                    for s in 0..self.max_sfb_ste {
                        if !self.ms_used[g][s] { continue; }
                        for w in w0..w0 + c0.group_len[g] {
                            for k in w * wl + c0.swb[s] as usize..w * wl + c0.swb[s + 1] as usize {
                                let (m, d) = (c0.coef[k], c1.coef[k]);
                                c0.coef[k] = m + d;
                                c1.coef[k] = m - d;
                            }
                        }
                    }
                    w0 += c0.group_len[g];
                }
            }
            3 => self.apply_cplx(c0, c1),
            _ => {}
        }
    }

    fn apply_cplx(&mut self, c0: &mut Chan, c1: &mut Chan) {
        let wl = c0.n / c0.windows;
        let short = c0.seq[0] == EIGHT_SHORT;
        let sign = if self.pred_dir { -1.0f32 } else { 1.0 };
        let (cur_shape, prev_shape) = (c0.shape[0] as usize, c0.shape[1] as usize);
        let shapes = match (prev_shape, cur_shape) { (0, 0) => 0, (1, 1) => 1, (0, _) => 2, _ => 3 };
        let stop_start = c0.seq[0] == LONG_START && matches!(c0.seq[1], EIGHT_SHORT | LONG_START);
        let (filt, filt_prev) = match c0.seq[0] {
            LONG_START if stop_start => (MDST_CUR[3][shapes], MDST_PREV[1][prev_shape]),
            LONG_START => (MDST_CUR[1][shapes], MDST_PREV[0][prev_shape]),
            LONG_STOP => (MDST_CUR[2][shapes], MDST_PREV[1][prev_shape]),
            _ => (MDST_CUR[0][shapes], MDST_PREV[0][prev_shape]),
        };
        let top = c0.swb[self.max_sfb_ste] as usize;
        // the previous frame's downmix: its last window for a short frame
        if self.complex_coef && self.use_prev_frame {
            let off = if short { 7 * wl } else { 0 };
            for i in 0..wl {
                self.dmx_prev[i] = if self.prev_ok { 0.5 * (self.prev_spec[0][off + i] + sign * self.prev_spec[1][off + i]) } else { 0.0 };
            }
        }
        let mut w0 = 0;
        for g in 0..c0.groups {
            for w in w0..w0 + c0.group_len[g] {
                let o = w * wl;
                // the downmix MDCT: the coded downmix where prediction is used, else (L ± R) / 2
                for s in 0..self.max_sfb_ste {
                    for k in o + c0.swb[s] as usize..o + c0.swb[s + 1] as usize {
                        self.dmx_re[k] = if self.ms_used[g][s] { c0.coef[k] } else { 0.5 * (c0.coef[k] + sign * c1.coef[k]) };
                    }
                }
                self.dmx_re[o + top..o + wl].fill(0.0);
                self.dmx_im[o..o + wl].fill(0.0);
                if self.complex_coef {
                    let (re, im) = (&self.dmx_re, &mut self.dmx_im);
                    if short && w > 0 {
                        filter_cur(&re[o..o + wl], &MDST_CUR[0][cur_shape], &mut im[o..o + wl]);
                        filter_prev(&re[o - wl..o], &MDST_PREV[0][cur_shape], &mut im[o..o + wl]);
                    } else {
                        filter_cur(&re[o..o + wl], &filt, &mut im[o..o + wl]);
                        if self.use_prev_frame { filter_prev(&self.dmx_prev[..wl], &filt_prev, &mut im[o..o + wl]); }
                    }
                }
                for s in 0..self.max_sfb_ste {
                    if !self.ms_used[g][s] { continue; }
                    let (ar, ai) = (self.alpha_re[g][s] as f32 * 0.1, self.alpha_im[g][s] as f32 * 0.1);
                    for k in o + c0.swb[s] as usize..o + c0.swb[s + 1] as usize {
                        let side = c1.coef[k] - ar * self.dmx_re[k] - ai * self.dmx_im[k];
                        let l = c0.coef[k] + side;
                        let r = c0.coef[k] - side;
                        c0.coef[k] = l;
                        c1.coef[k] = sign * r;
                    }
                }
            }
            w0 += c0.group_len[g];
        }
    }

    /// Keeps the pair's final spectra for the next frame's prediction.
    pub fn keep(&mut self, c0: &Chan, c1: &Chan) {
        self.prev_spec[0].copy_from_slice(&c0.coef);
        self.prev_spec[1].copy_from_slice(&c1.coef);
        self.prev_ok = true;
    }
}

/// The current frame's MDST estimate: out[j] += Σ c[i]·x[j + 3 − i], the spectrum mirrored at its ends.
fn filter_cur(x: &[f32], c: &[f32; 7], out: &mut [f32]) {
    let n = x.len();
    let at = |i: isize| -> f32 { let i = if i < 0 { -1 - i } else if i >= n as isize { 2 * n as isize - 1 - i } else { i }; x[i.clamp(0, n as isize - 1) as usize] };
    for j in 0..n {
        let mut s = 0f32;
        if (3..n.saturating_sub(3)).contains(&j) {
            for (i, &ci) in c.iter().enumerate() { s += ci * x[j + 3 - i]; }
        } else {
            for (i, &ci) in c.iter().enumerate() { s += ci * at(j as isize + 3 - i as isize); }
        }
        out[j] += s;
    }
}

/// The previous frame's contribution (a symmetric filter): subtracted at even lines, added at odd ones.
fn filter_prev(x: &[f32], c4: &[f32; 4], out: &mut [f32]) {
    let n = x.len();
    let c = [c4[0], c4[1], c4[2], c4[3], c4[2], c4[1], c4[0]];
    let at = |i: isize| -> f32 { let i = if i < 0 { -1 - i } else if i >= n as isize { 2 * n as isize - 1 - i } else { i }; x[i.clamp(0, n as isize - 1) as usize] };
    for j in 0..n {
        let mut s = 0f32;
        if (3..n.saturating_sub(3)).contains(&j) {
            for (i, &ci) in c.iter().enumerate() { s += ci * x[j + i - 3]; }
        } else {
            for (i, &ci) in c.iter().enumerate() { s += ci * at(j as isize + i as isize - 3); }
        }
        if j & 1 == 0 { out[j] -= s; } else { out[j] += s; }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tables() {
        for i in 0..13 {
            assert_eq!(*SWB_768[i].last().unwrap(), 768);
            assert_eq!(*SWB_96[i].last().unwrap(), 96);
            assert!(SWB_768[i].windows(2).all(|w| w[0] < w[1]));
        }
    }
    /// Long and short frames through the bank reconstruct a signal (TDAC) when the coefficients come from a
    /// forward MDCT with the same windows.
    #[test]
    fn bank_perfect_reconstruction() {
        for n in [1024usize, 768] {
            let mut bank = Bank::new(n);
            let mut fwd = Mdct::new(n);
            let x: Vec<f32> = (0..6 * n).map(|i| ((i * 7919 % 1013) as f32 - 506.0) / 300.0).collect();
            let mut overlap = vec![0.0; n];
            let mut out = vec![0.0; n];
            let mut raw = vec![0.0; n];
            let mut got = Vec::new();
            let w = sine(n);
            for f in 0..5 {
                let mut z: Vec<f32> = x[f * n..f * n + 2 * n].to_vec();
                for i in 0..n { z[i] *= w[i]; z[n + i] *= w[n - 1 - i]; }
                let mut coef = vec![0.0; n];
                fwd.forward(&z, &mut coef);
                bank.synth(&coef, [ONLY_LONG, ONLY_LONG], [false, false], &mut overlap, &mut raw, &mut out);
                got.extend_from_slice(&out);
            }
            for i in n..4 * n { assert!((got[i] - x[i]).abs() < 1e-3, "n={n} i={i} {} {}", got[i], x[i]); }
        }
    }
}
