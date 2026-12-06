//! The DTS Coherent Acoustics core (ETSI TS 102 114 §5): frame header, subband ADPCM with joint intensity and high
//! frequency VQ, the XCH / XXCH / X96 / XBR extensions, the 32/64-band QMF synthesis (fixed point, bit-exact, for
//! the lossless residual; floating point for lossy output) and LFE interpolation.
use super::bits::{books, crc16, Bits};
use super::tables as t;
use super::xll::Asset;
use super::*;

const CHS: usize = 7; // primary channels incl. extensions
const SUBFRAMES: usize = 16;
const SSAMPLES: usize = 8; // subband samples per subsubframe
const ABITS_MAX: usize = 26;
const LFE_HIST: usize = 8;

const AMODE_STEREO: usize = 2;
const AMODE_STEREO_SUMDIFF: usize = 3;
const AMODE_2F2R: usize = 8;

const EXT_XCH: u32 = 0;
const EXT_X96: u32 = 2;
const EXT_XXCH: u32 = 6;

pub const CSS_XXCH: u32 = 0x002;
pub const CSS_X96: u32 = 0x004;
pub const CSS_XCH: u32 = 0x008;
pub const EXSS_CORE: u32 = 0x010;
pub const EXSS_XBR: u32 = 0x020;
pub const EXSS_XXCH: u32 = 0x040;
pub const EXSS_X96: u32 = 0x080;
pub const EXSS_LBR: u32 = 0x100;
pub const EXSS_XLL: u32 = 0x200;

const PRM_CH_TO_SPKR: [[i8; 5]; 10] = [
    [SP_C as i8, -1, -1, -1, -1],
    [SP_L as i8, SP_R as i8, -1, -1, -1],
    [SP_L as i8, SP_R as i8, -1, -1, -1],
    [SP_L as i8, SP_R as i8, -1, -1, -1],
    [SP_L as i8, SP_R as i8, -1, -1, -1],
    [SP_C as i8, SP_L as i8, SP_R as i8, -1, -1],
    [SP_L as i8, SP_R as i8, SP_CS as i8, -1, -1],
    [SP_C as i8, SP_L as i8, SP_R as i8, SP_CS as i8, -1],
    [SP_L as i8, SP_R as i8, SP_LS as i8, SP_RS as i8, -1],
    [SP_C as i8, SP_L as i8, SP_R as i8, SP_LS as i8, SP_RS as i8],
];
const AMODE_MASK: [u32; 10] = [
    M_C, M_L | M_R, M_L | M_R, M_L | M_R, M_L | M_R, M_C | M_L | M_R, M_L | M_R | M_CS, M_C | M_L | M_R | M_CS,
    M_L | M_R | M_LS | M_RS, M_C | M_L | M_R | M_LS | M_RS,
];
const BLOCK_CODE_NBITS: [u32; 7] = [7, 10, 12, 13, 15, 17, 19];

#[derive(Clone, Copy, PartialEq)]
enum Hdr { Core, Xch, Xxch }

type R<T = ()> = Result<T, ()>;

#[inline]
pub fn clip23(a: i32) -> i32 { a.clamp(-(1 << 23), (1 << 23) - 1) }
#[inline]
pub fn norm(a: i64, bits: i32) -> i32 { if bits > 0 { ((a + (1i64 << (bits - 1))) >> bits) as i32 } else { a as i32 } }
#[inline]
pub fn mul(a: i32, b: i32, bits: i32) -> i32 { norm(a as i64 * b as i64, bits) }

/// Per channel synthesis state: the QMF history ring, its partial sums and the ring position.
#[derive(Clone, Default)]
struct Qmf { fh1: Vec<f32>, fh2: Vec<f32>, ih1: Vec<f64>, ih2: Vec<i32>, off: usize }
impl Qmf {
    fn new() -> Qmf { Qmf { fh1: vec![0.0; 1024], fh2: vec![0.0; 64], ih1: vec![0.0; 1024], ih2: vec![0; 64], off: 0 } }
    fn clear(&mut self) {
        self.fh1.iter_mut().for_each(|x| *x = 0.0);
        self.fh2.iter_mut().for_each(|x| *x = 0.0);
        self.ih1.iter_mut().for_each(|x| *x = 0.0);
        self.ih2.iter_mut().for_each(|x| *x = 0);
        self.off = 0;
    }
}

pub struct Core {
    // frame header
    crc_present: bool,
    pub npcmblocks: usize,
    pub frame_size: usize,
    pub audio_mode: usize,
    pub sample_rate: u32,
    bit_rate: u32,
    drc_present: bool,
    ts_present: bool,
    aux_present: bool,
    ext_audio_type: u32,
    ext_audio_present: bool,
    sync_ssf: bool,
    pub lfe_present: u32,
    predictor_history: bool,
    filter_perfect: bool,
    es_format: bool,
    sumdiff_front: bool,
    sumdiff_surround: bool,
    // coding header
    nsubframes: usize,
    pub nchannels: usize,
    pub ch_mask: u32,
    nsubbands: [usize; CHS],
    subband_vq_start: [usize; CHS],
    joint_intensity_index: [usize; CHS],
    transition_mode_sel: [usize; CHS],
    scale_factor_sel: [usize; CHS],
    bit_allocation_sel: [usize; CHS],
    quant_index_sel: [[usize; 10]; CHS],
    scale_factor_adj: [[i32; 10]; CHS],
    // side information
    nsubsubframes: [usize; SUBFRAMES],
    prediction_mode: [[bool; 64]; CHS],
    prediction_vq_index: [[usize; 64]; CHS],
    bit_allocation: [[usize; 64]; CHS],
    transition_mode: [[[usize; 32]; CHS]; SUBFRAMES],
    scale_factors: [[[i32; 2]; 32]; CHS],
    joint_scale_sel: [usize; CHS],
    joint_scale_factors: [[i32; 64]; CHS],
    // extensions
    pub ext_audio_mask: u32,
    xch_pos: usize,
    xxch_pos: usize,
    x96_pos: usize,
    xxch_crc_present: bool,
    xxch_mask_nbits: u32,
    xxch_core_mask: u32,
    xxch_spkr_mask: u32,
    xxch_dmix_embedded: bool,
    xxch_dmix_scale_inv: i32,
    xxch_dmix_mask: [u32; 2],
    xxch_dmix_coeff: [i32; 2 * 32],
    x96_rev_no: u32,
    x96_crc_present: bool,
    pub x96_nchannels: usize,
    x96_high_res: bool,
    x96_subband_start: usize,
    x96_rand: u32,
    // sample buffers: subband samples [ch][band][-4 .. npcmblocks), stride 4 + npcmblocks
    stride: usize,
    sb: Vec<i32>,
    x96: Vec<i32>,
    x96_stride: usize,
    lfe: Vec<i32>,
    // synthesis
    qmf: Vec<Qmf>,
    filter_mode: i32,
    lfe_hist_i: i32,
    lfe_hist_f: f32,
    /// Fixed point output per speaker (filter_fixed)
    pub out: Vec<Vec<i32>>,
    pub npcmsamples: usize,
    pub output_rate: u32,
}

const MODE_FIXED: i32 = 2;

impl Core {
    pub fn new() -> Core {
        Core {
            crc_present: false, npcmblocks: 0, frame_size: 0, audio_mode: 0, sample_rate: 0, bit_rate: 0, drc_present: false,
            ts_present: false, aux_present: false, ext_audio_type: 0, ext_audio_present: false, sync_ssf: false, lfe_present: 0,
            predictor_history: false, filter_perfect: false, es_format: false, sumdiff_front: false,
            sumdiff_surround: false, nsubframes: 0, nchannels: 0, ch_mask: 0, nsubbands: [0; CHS], subband_vq_start: [0; CHS],
            joint_intensity_index: [0; CHS], transition_mode_sel: [0; CHS], scale_factor_sel: [0; CHS], bit_allocation_sel: [0; CHS],
            quant_index_sel: [[0; 10]; CHS], scale_factor_adj: [[0; 10]; CHS], nsubsubframes: [0; SUBFRAMES],
            prediction_mode: [[false; 64]; CHS], prediction_vq_index: [[0; 64]; CHS], bit_allocation: [[0; 64]; CHS],
            transition_mode: [[[0; 32]; CHS]; SUBFRAMES], scale_factors: [[[0; 2]; 32]; CHS], joint_scale_sel: [0; CHS],
            joint_scale_factors: [[0; 64]; CHS], ext_audio_mask: 0, xch_pos: 0, xxch_pos: 0, x96_pos: 0, xxch_crc_present: false,
            xxch_mask_nbits: 0, xxch_core_mask: 0, xxch_spkr_mask: 0, xxch_dmix_embedded: false, xxch_dmix_scale_inv: 0,
            xxch_dmix_mask: [0; 2], xxch_dmix_coeff: [0; 64], x96_rev_no: 0, x96_crc_present: false, x96_nchannels: 0,
            x96_high_res: false, x96_subband_start: 0, x96_rand: 1, stride: 0, sb: Vec::new(), x96: Vec::new(), x96_stride: 0,
            lfe: Vec::new(), qmf: vec![Qmf::new(); CHS], filter_mode: -1, lfe_hist_i: 0, lfe_hist_f: 0.0,
            out: vec![Vec::new(); 32], npcmsamples: 0, output_rate: 0,
        }
    }

    /// Forget all history (a seek).
    pub fn flush(&mut self) {
        self.sb.iter_mut().for_each(|x| *x = 0);
        self.x96.iter_mut().for_each(|x| *x = 0);
        self.lfe.iter_mut().for_each(|x| *x = 0);
        for q in &mut self.qmf { q.clear(); }
        self.lfe_hist_i = 0;
        self.lfe_hist_f = 0.0;
        self.x96_rand = 1;
    }

    #[inline]
    fn sbi(&self, ch: usize, band: usize) -> usize { (ch * 32 + band) * self.stride + 4 }
    #[inline]
    fn x96i(&self, ch: usize, band: usize) -> usize { (ch * 64 + band) * self.x96_stride + 4 }

    // 5.3.1 frame header
    fn parse_frame_header(&mut self, b: &mut Bits) -> R {
        let h = parse_header(b).ok_or(())?;
        self.crc_present = h.crc_present;
        self.npcmblocks = h.npcmblocks;
        self.frame_size = h.frame_size;
        self.audio_mode = h.audio_mode;
        self.sample_rate = t::SAMPLE_RATES[h.sr_code];
        self.bit_rate = t::BIT_RATES[h.br_code];
        self.drc_present = h.drc_present;
        self.ts_present = h.ts_present;
        self.aux_present = h.aux_present;
        self.ext_audio_type = h.ext_audio_type;
        self.ext_audio_present = h.ext_audio_present;
        self.sync_ssf = h.sync_ssf;
        self.lfe_present = h.lfe_present;
        self.predictor_history = h.predictor_history;
        self.filter_perfect = h.filter_perfect;
        self.es_format = h.pcmr_code & 1 != 0;
        self.sumdiff_front = h.sumdiff_front;
        self.sumdiff_surround = h.sumdiff_surround;
        Ok(())
    }

    // 5.3.2 primary audio coding header
    fn parse_coding_header(&mut self, b: &mut Bits, hdr: Hdr, xch_base: usize) -> R {
        let header_pos = b.pos();
        let mut header_size = 0usize;
        if b.left() < 0 { return Err(()); }
        match hdr {
            Hdr::Core => {
                self.nsubframes = b.get(4) as usize + 1;
                self.nchannels = b.get(3) as usize + 1;
                if self.nchannels != t::CHANNELS[self.audio_mode] as usize { return Err(()); }
                self.ch_mask = AMODE_MASK[self.audio_mode];
                if self.lfe_present != 0 { self.ch_mask |= M_LFE1; }
            }
            Hdr::Xch => {
                self.nchannels = t::CHANNELS[self.audio_mode] as usize + 1;
                self.ch_mask |= M_CS;
            }
            Hdr::Xxch => {
                header_size = b.get(7) as usize + 1;
                if self.xxch_crc_present && !crc_ok(b, header_pos, header_pos + header_size * 8) { return Err(()); }
                let nchannels = b.get(3) as usize + 1;
                if nchannels > 2 { return Err(()); }
                self.nchannels = t::CHANNELS[self.audio_mode] as usize + nchannels;
                if self.nchannels > CHS { return Err(()); }
                let mask = b.get(self.xxch_mask_nbits - SP_CS as u32);
                self.xxch_spkr_mask = mask << SP_CS;
                if self.xxch_spkr_mask.count_ones() as usize != nchannels { return Err(()); }
                if self.xxch_core_mask & self.xxch_spkr_mask != 0 { return Err(()); }
                self.ch_mask = self.xxch_core_mask | self.xxch_spkr_mask;
                if b.bit() {
                    self.xxch_dmix_embedded = b.bit();
                    let index = (b.get(6) as i32 * 4 - (242 - 201) - 3) as u32 as usize;
                    if index >= 201 { return Err(()); }
                    self.xxch_dmix_scale_inv = t::INV_DMIXTABLE[index];
                    for ch in 0..nchannels {
                        let m = b.get(self.xxch_mask_nbits);
                        if m & self.xxch_core_mask != m { return Err(()); }
                        self.xxch_dmix_mask[ch] = m;
                    }
                    let mut k = 0;
                    for ch in 0..nchannels {
                        for n in 0..self.xxch_mask_nbits {
                            if self.xxch_dmix_mask[ch] & (1 << n) != 0 {
                                let code = b.get(7) as i32;
                                let sign = (code >> 6) - 1;
                                let c = code & 63;
                                let v = if c != 0 {
                                    let index = (c * 4 - 3) as usize;
                                    if index >= 242 { return Err(()); }
                                    (t::DMIXTABLE[index] ^ sign) - sign
                                } else { 0 };
                                if k < self.xxch_dmix_coeff.len() { self.xxch_dmix_coeff[k] = v; k += 1; }
                            }
                        }
                    }
                } else {
                    self.xxch_dmix_embedded = false;
                }
            }
        }
        let nch = self.nchannels;
        for ch in xch_base..nch {
            self.nsubbands[ch] = b.get(5) as usize + 2;
            if self.nsubbands[ch] > 32 { return Err(()); }
        }
        for ch in xch_base..nch { self.subband_vq_start[ch] = b.get(5) as usize + 1; }
        for ch in xch_base..nch {
            let mut n = b.get(3) as usize;
            if n != 0 && hdr == Hdr::Xxch { n += xch_base - 1; }
            if n > nch { return Err(()); }
            self.joint_intensity_index[ch] = n;
        }
        for ch in xch_base..nch { self.transition_mode_sel[ch] = b.get(2) as usize; }
        for ch in xch_base..nch {
            self.scale_factor_sel[ch] = b.get(3) as usize;
            if self.scale_factor_sel[ch] == 7 { return Err(()); }
        }
        for ch in xch_base..nch {
            self.bit_allocation_sel[ch] = b.get(3) as usize;
            if self.bit_allocation_sel[ch] == 7 { return Err(()); }
        }
        for n in 0..10 {
            for ch in xch_base..nch { self.quant_index_sel[ch][n] = b.get(t::QUANT_INDEX_SEL_NBITS[n] as u32) as usize; }
        }
        for n in 0..10 {
            for ch in xch_base..nch {
                if self.quant_index_sel[ch][n] < t::QUANT_INDEX_GROUP_SIZE[n] as usize {
                    self.scale_factor_adj[ch][n] = t::SCALE_FACTOR_ADJ[b.get(2) as usize];
                }
            }
        }
        if hdr == Hdr::Xxch {
            if !b.seek(header_pos + header_size * 8) { return Err(()); }
        } else if self.crc_present {
            b.skip(16);
        }
        Ok(())
    }

    fn parse_scale(b: &mut Bits, idx: &mut i32, sel: usize) -> R<i32> {
        let table: &[i32] = if sel > 5 { &t::SCALE_FACTOR_QUANT7 } else { &t::SCALE_FACTOR_QUANT6 };
        if sel < 5 { *idx += books().scale[sel].read(b); } else { *idx = b.get(sel as u32 + 1) as i32; }
        if *idx < 0 || *idx as usize >= table.len() { return Err(()); }
        Ok(table[*idx as usize])
    }

    fn parse_joint_scale(b: &mut Bits, sel: usize) -> R<i32> {
        let mut idx = if sel < 5 { books().scale[sel].read(b) } else { b.get(sel as u32 + 1) as i32 };
        idx += 64;
        if idx < 0 || idx as usize >= t::JOINT_SCALE_FACTORS.len() { return Err(()); }
        Ok(t::JOINT_SCALE_FACTORS[idx as usize])
    }

    // 5.4.1 primary audio coding side information
    fn parse_subframe_header(&mut self, b: &mut Bits, sf: usize, hdr: Hdr, xch_base: usize) -> R {
        if b.left() < 0 { return Err(()); }
        let nch = self.nchannels;
        if hdr == Hdr::Core {
            self.nsubsubframes[sf] = b.get(2) as usize + 1;
            b.skip(3);
        }
        for ch in xch_base..nch {
            for band in 0..self.nsubbands[ch] { self.prediction_mode[ch][band] = b.bit(); }
        }
        for ch in xch_base..nch {
            for band in 0..self.nsubbands[ch] {
                if self.prediction_mode[ch][band] { self.prediction_vq_index[ch][band] = b.get(12) as usize; }
            }
        }
        let bk = books();
        for ch in xch_base..nch {
            let sel = self.bit_allocation_sel[ch];
            for band in 0..self.subband_vq_start[ch] {
                let abits = if sel < 5 { bk.bit_alloc[sel].read(b) } else { b.get(sel as u32 - 1) as i32 };
                if abits < 0 || abits as usize > ABITS_MAX { return Err(()); }
                self.bit_allocation[ch][band] = abits as usize;
            }
        }
        for ch in xch_base..nch {
            self.transition_mode[sf][ch] = [0; 32];
            if self.nsubsubframes[sf] > 1 {
                let sel = self.transition_mode_sel[ch];
                for band in 0..self.subband_vq_start[ch] {
                    if self.bit_allocation[ch][band] != 0 { self.transition_mode[sf][ch][band] = bk.tmode[sel].read(b) as usize; }
                }
            }
        }
        for ch in xch_base..nch {
            let sel = self.scale_factor_sel[ch];
            let mut idx = 0i32;
            for band in 0..self.subband_vq_start[ch] {
                if self.bit_allocation[ch][band] != 0 {
                    self.scale_factors[ch][band][0] = Self::parse_scale(b, &mut idx, sel)?;
                    if self.transition_mode[sf][ch][band] != 0 {
                        self.scale_factors[ch][band][1] = Self::parse_scale(b, &mut idx, sel)?;
                    }
                } else {
                    self.scale_factors[ch][band][0] = 0;
                }
            }
            for band in self.subband_vq_start[ch]..self.nsubbands[ch] {
                self.scale_factors[ch][band][0] = Self::parse_scale(b, &mut idx, sel)?;
            }
        }
        for ch in xch_base..nch {
            if self.joint_intensity_index[ch] != 0 {
                self.joint_scale_sel[ch] = b.get(3) as usize;
                if self.joint_scale_sel[ch] == 7 { return Err(()); }
            }
        }
        for ch in xch_base..nch {
            let src = self.joint_intensity_index[ch];
            if src > 0 {
                let sel = self.joint_scale_sel[ch];
                for band in self.nsubbands[ch]..self.nsubbands[src - 1] {
                    self.joint_scale_factors[ch][band] = Self::parse_joint_scale(b, sel)?;
                }
            }
        }
        if self.drc_present && hdr == Hdr::Core { b.skip(8); }
        if self.crc_present { b.skip(16); }
        Ok(())
    }

    fn extract_audio(&self, b: &mut Bits, audio: &mut [i32; 16], abits: usize, ch: usize) -> R<bool> {
        if abits == 0 {
            audio[..SSAMPLES].iter_mut().for_each(|x| *x = 0);
            return Ok(false);
        }
        if abits <= 10 {
            let sel = self.quant_index_sel[ch][abits - 1];
            if sel < t::QUANT_INDEX_GROUP_SIZE[abits - 1] as usize {
                let v = &books().quant[abits - 1][sel];
                for a in audio[..SSAMPLES].iter_mut() { *a = v.read(b); }
                return Ok(true);
            }
            if abits <= 7 {
                block_codes(b, audio, abits)?;
                return Ok(false);
            }
        }
        for a in audio[..SSAMPLES].iter_mut() { *a = b.gets(abits as u32 - 3); }
        Ok(false)
    }

    fn inverse_adpcm(buf: &mut [i32], base: impl Fn(usize) -> usize, vq: &[usize; 64], pm: &[bool; 64], start: usize, end: usize, ofs: usize, len: usize) {
        for i in start..end {
            if !pm[i] { continue; }
            let c = &t::ADPCM_VB[vq[i] * 4..vq[i] * 4 + 4];
            let p = base(i) + ofs;
            for j in 0..len {
                let k = p + j;
                let pred = buf[k - 1] as i64 * c[0] as i64 + buf[k - 2] as i64 * c[1] as i64 + buf[k - 3] as i64 * c[2] as i64 + buf[k - 4] as i64 * c[3] as i64;
                let x = clip23(norm(pred, 13));
                buf[k] = clip23(buf[k].wrapping_add(x));
            }
        }
    }

    // 5.5 primary audio data arrays
    fn parse_subframe_audio(&mut self, b: &mut Bits, sf: usize, hdr: Hdr, xch_base: usize, sub_pos: &mut usize, lfe_pos: &mut usize) -> R {
        let nsamples = self.nsubsubframes[sf] * SSAMPLES;
        if *sub_pos + nsamples > self.npcmblocks { return Err(()); }
        if b.left() < 0 { return Err(()); }
        let nch = self.nchannels;
        // high frequency VQ
        for ch in xch_base..nch {
            for band in self.subband_vq_start[ch]..self.nsubbands[ch] {
                let vq = b.get(10) as usize;
                let coeff = &t::HIGH_FREQ_VQ[vq * 32..vq * 32 + 32];
                let scale = self.scale_factors[ch][band][0];
                let p = self.sbi(ch, band) + *sub_pos;
                for j in 0..nsamples { self.sb[p + j] = clip23((coeff[j] as i32).wrapping_mul(scale).wrapping_add(8) >> 4); }
            }
        }
        // LFE
        if self.lfe_present != 0 && hdr == Hdr::Core {
            let n = 2 * self.lfe_present as usize * self.nsubsubframes[sf];
            let mut audio = [0i32; 16];
            for a in audio[..n].iter_mut() { *a = b.gets(8); }
            let index = b.get(8) as usize;
            if index >= 128 { return Err(()); }
            let scale = mul(4697620, t::SCALE_FACTOR_QUANT7[index], 23);
            if *lfe_pos + n > self.lfe.len() { return Err(()); }
            for k in 0..n { self.lfe[*lfe_pos + k] = clip23(audio[k].wrapping_mul(scale) >> 4); }
            *lfe_pos += n;
        }
        // audio data
        let mut ofs = *sub_pos;
        let mut audio = [0i32; 16];
        for ssf in 0..self.nsubsubframes[sf] {
            for ch in xch_base..nch {
                if b.left() < 0 { return Err(()); }
                for band in 0..self.subband_vq_start[ch] {
                    let abits = self.bit_allocation[ch][band];
                    let huff = self.extract_audio(b, &mut audio, abits, ch)?;
                    let step = if self.bit_rate == 3 { t::LOSSLESS_QUANT[abits] } else { t::LOSSY_QUANT[abits] };
                    let trans = self.transition_mode[sf][ch][band];
                    let mut scale = if trans == 0 || ssf < trans { self.scale_factors[ch][band][0] } else { self.scale_factors[ch][band][1] };
                    if huff {
                        let adj = self.scale_factor_adj[ch][abits - 1] as i64;
                        scale = clip23(((adj * scale as i64) >> 22) as i32);
                    }
                    let p = self.sbi(ch, band) + ofs;
                    dequantize(&mut self.sb[p..p + SSAMPLES], &audio[..SSAMPLES], step, scale, false);
                }
            }
            if (ssf == self.nsubsubframes[sf] - 1 || self.sync_ssf) && b.get(16) != 0xffff { return Err(()); }
            ofs += SSAMPLES;
        }
        // inverse ADPCM
        let stride = self.stride;
        for ch in xch_base..nch {
            let (vq, pm) = (self.prediction_vq_index[ch], self.prediction_mode[ch]);
            Self::inverse_adpcm(&mut self.sb, |band| (ch * 32 + band) * stride + 4, &vq, &pm, 0, self.nsubbands[ch], *sub_pos, nsamples);
        }
        // joint subband coding
        for ch in xch_base..nch {
            let src = self.joint_intensity_index[ch];
            if src > 0 {
                for band in self.nsubbands[ch]..self.nsubbands[src - 1] {
                    let scale = self.joint_scale_factors[ch][band];
                    let (d, s) = (self.sbi(ch, band) + *sub_pos, self.sbi(src - 1, band) + *sub_pos);
                    for j in 0..nsamples { self.sb[d + j] = clip23(mul(self.sb[s + j], scale, 17)); }
                }
            }
        }
        *sub_pos = ofs;
        Ok(())
    }

    fn alloc_sample_buffer(&mut self) {
        let stride = 4 + self.npcmblocks;
        if stride != self.stride {
            self.stride = stride;
            self.sb = vec![0; stride * CHS * 32];
            self.lfe = vec![0; LFE_HIST + self.npcmblocks / 2];
        }
        if !self.predictor_history {
            for ch in 0..CHS {
                for band in 0..32 {
                    let p = self.sbi(ch, band);
                    self.sb[p - 4..p].iter_mut().for_each(|x| *x = 0);
                }
            }
        }
    }

    fn parse_frame_data(&mut self, b: &mut Bits, hdr: Hdr, xch_base: usize) -> R {
        self.parse_coding_header(b, hdr, xch_base)?;
        let (mut sub_pos, mut lfe_pos) = (0usize, LFE_HIST);
        for sf in 0..self.nsubframes {
            self.parse_subframe_header(b, sf, hdr, xch_base)?;
            self.parse_subframe_audio(b, sf, hdr, xch_base, &mut sub_pos, &mut lfe_pos)?;
        }
        for ch in xch_base..self.nchannels {
            let mut n = self.nsubbands[ch];
            if self.joint_intensity_index[ch] != 0 { n = n.max(self.nsubbands[self.joint_intensity_index[ch] - 1]); }
            for band in 0..32 {
                let p = self.sbi(ch, band) - 4;
                if band < n {
                    self.sb.copy_within(p + self.npcmblocks..p + self.npcmblocks + 4, p);
                } else {
                    self.sb[p..p + self.stride].iter_mut().for_each(|x| *x = 0);
                }
            }
        }
        Ok(())
    }

    fn parse_xch_frame(&mut self, b: &mut Bits) -> R {
        if self.ch_mask & M_CS != 0 { return Err(()); }
        self.parse_frame_data(b, Hdr::Xch, self.nchannels)?;
        if !b.seek(self.frame_size * 8) { return Err(()); }
        Ok(())
    }

    fn parse_xxch_frame(&mut self, b: &mut Bits) -> R {
        let header_pos = b.pos();
        if b.get(32) != SYNC_XXCH { return Err(()); }
        let header_size = b.get(6) as usize + 1;
        if !crc_ok(b, header_pos + 32, header_pos + header_size * 8) { return Err(()); }
        self.xxch_crc_present = b.bit();
        self.xxch_mask_nbits = b.get(5) + 1;
        if self.xxch_mask_nbits <= SP_CS as u32 { return Err(()); }
        let nchsets = b.get(2) + 1;
        if nchsets > 1 { return Err(()); }
        let frame_size = b.get(14) as usize + 1;
        self.xxch_core_mask = b.get(self.xxch_mask_nbits);
        let mut mask = self.ch_mask;
        if mask & M_LS != 0 && self.xxch_core_mask & M_LSS != 0 { mask = (mask & !M_LS) | M_LSS; }
        if mask & M_RS != 0 && self.xxch_core_mask & M_RSS != 0 { mask = (mask & !M_RS) | M_RSS; }
        if mask != self.xxch_core_mask { return Err(()); }
        if !b.seek(header_pos + header_size * 8) { return Err(()); }
        self.parse_frame_data(b, Hdr::Xxch, self.nchannels)?;
        if !b.seek(header_pos + header_size * 8 + frame_size * 8) { return Err(()); }
        Ok(())
    }

    fn parse_xbr_subframe(&mut self, b: &mut Bits, base_ch: usize, end_ch: usize, nsubbands: &[usize], tmode: bool, sf: usize, sub_pos: &mut usize) -> R {
        let mut nabits = [0u32; CHS];
        let mut alloc = [[0usize; 32]; CHS];
        let mut scale_nbits = [0u32; CHS];
        let mut scales = [[[0i32; 2]; 32]; CHS];
        if *sub_pos + self.nsubsubframes[sf] * SSAMPLES > self.npcmblocks { return Err(()); }
        if b.left() < 0 { return Err(()); }
        for ch in base_ch..end_ch { nabits[ch] = b.get(2) + 2; }
        for ch in base_ch..end_ch {
            for band in 0..nsubbands[ch] {
                alloc[ch][band] = b.get(nabits[ch]) as usize;
                if alloc[ch][band] > ABITS_MAX { return Err(()); }
            }
        }
        for ch in base_ch..end_ch {
            scale_nbits[ch] = b.get(3);
            if scale_nbits[ch] == 0 { return Err(()); }
        }
        for ch in base_ch..end_ch {
            let table: &[i32] = if self.scale_factor_sel[ch] > 5 { &t::SCALE_FACTOR_QUANT7 } else { &t::SCALE_FACTOR_QUANT6 };
            for band in 0..nsubbands[ch] {
                if alloc[ch][band] != 0 {
                    let i = b.get(scale_nbits[ch]) as usize;
                    if i >= table.len() { return Err(()); }
                    scales[ch][band][0] = table[i];
                    if tmode && self.transition_mode[sf][ch][band] != 0 {
                        let i = b.get(scale_nbits[ch]) as usize;
                        if i >= table.len() { return Err(()); }
                        scales[ch][band][1] = table[i];
                    }
                }
            }
        }
        let mut ofs = *sub_pos;
        let mut audio = [0i32; 16];
        for ssf in 0..self.nsubsubframes[sf] {
            for ch in base_ch..end_ch {
                if b.left() < 0 { return Err(()); }
                for band in 0..nsubbands[ch] {
                    let abits = alloc[ch][band];
                    if abits > 7 {
                        for a in audio[..SSAMPLES].iter_mut() { *a = b.gets(abits as u32 - 3); }
                    } else if abits > 0 {
                        block_codes(b, &mut audio, abits)?;
                    } else { continue; }
                    let step = t::LOSSLESS_QUANT[abits];
                    let trans = if tmode { self.transition_mode[sf][ch][band] } else { 0 };
                    let scale = if trans == 0 || ssf < trans { scales[ch][band][0] } else { scales[ch][band][1] };
                    let p = self.sbi(ch, band) + ofs;
                    dequantize(&mut self.sb[p..p + SSAMPLES], &audio[..SSAMPLES], step, scale, true);
                }
            }
            if (ssf == self.nsubsubframes[sf] - 1 || self.sync_ssf) && b.get(16) != 0xffff { return Err(()); }
            ofs += SSAMPLES;
        }
        *sub_pos = ofs;
        Ok(())
    }

    fn parse_xbr_frame(&mut self, b: &mut Bits) -> R {
        let mut header_pos = b.pos();
        if b.get(32) != SYNC_XBR { return Err(()); }
        let header_size = b.get(6) as usize + 1;
        if !crc_ok(b, header_pos + 32, header_pos + header_size * 8) { return Err(()); }
        let nchsets = b.get(2) as usize + 1;
        let mut frame_size = [0usize; 4];
        for f in frame_size[..nchsets].iter_mut() { *f = b.get(14) as usize + 1; }
        let tmode = b.bit();
        let mut nchannels = [0usize; 4];
        let mut nsubbands = [0usize; 32];
        let mut ch2 = 0;
        for i in 0..nchsets {
            nchannels[i] = b.get(3) as usize + 1;
            let band_nbits = b.get(2) + 5;
            for _ in 0..nchannels[i] {
                nsubbands[ch2] = b.get(band_nbits) as usize + 1;
                if nsubbands[ch2] > 32 { return Err(()); }
                ch2 += 1;
            }
        }
        if !b.seek(header_pos + header_size * 8) { return Err(()); }
        let mut base_ch = 0;
        for i in 0..nchsets {
            header_pos = b.pos();
            if base_ch + nchannels[i] <= self.nchannels {
                let mut sub_pos = 0;
                for sf in 0..self.nsubframes {
                    self.parse_xbr_subframe(b, base_ch, base_ch + nchannels[i], &nsubbands, tmode, sf, &mut sub_pos)?;
                }
            }
            base_ch += nchannels[i];
            if !b.seek(header_pos + frame_size[i] * 8) { return Err(()); }
        }
        Ok(())
    }

    fn rand_x96(&mut self) -> i32 {
        self.x96_rand = self.x96_rand.wrapping_mul(1103515245).wrapping_add(12345);
        (self.x96_rand & 0x7fffffff) as i32 - 0x40000000
    }

    fn parse_x96_subframe_audio(&mut self, b: &mut Bits, sf: usize, xch_base: usize, sub_pos: &mut usize) -> R {
        let nsamples = self.nsubsubframes[sf] * SSAMPLES;
        if *sub_pos + nsamples > self.npcmblocks { return Err(()); }
        if b.left() < 0 { return Err(()); }
        for ch in xch_base..self.x96_nchannels {
            for band in self.x96_subband_start..self.nsubbands[ch] {
                let p = self.x96i(ch, band) + *sub_pos;
                let scale = self.scale_factors[ch][band >> 1][band & 1];
                match self.bit_allocation[ch][band] {
                    0 => {
                        if scale <= 1 {
                            self.x96[p..p + nsamples].iter_mut().for_each(|x| *x = 0);
                        } else {
                            for n in 0..nsamples { let r = self.rand_x96(); self.x96[p + n] = mul(r, scale, 31); }
                        }
                    }
                    1 => {
                        let mut q = p;
                        for ssf in 0..(self.nsubsubframes[sf] + 1) / 2 {
                            let vq = b.get(10) as usize;
                            let v = &t::HIGH_FREQ_VQ[vq * 32..vq * 32 + 32];
                            for n in 0..(nsamples - ssf * 16).min(16) {
                                self.x96[q] = clip23((v[n] as i32).wrapping_mul(scale).wrapping_add(8) >> 4);
                                q += 1;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut ofs = *sub_pos;
        let mut audio = [0i32; 16];
        for ssf in 0..self.nsubsubframes[sf] {
            for ch in xch_base..self.x96_nchannels {
                if b.left() < 0 { return Err(()); }
                for band in self.x96_subband_start..self.nsubbands[ch] {
                    let abits = self.bit_allocation[ch][band] as i32 - 1;
                    if abits < 1 { continue; }
                    let abits = abits as usize;
                    self.extract_audio(b, &mut audio, abits, ch)?;
                    let step = if self.bit_rate == 3 { t::LOSSLESS_QUANT[abits] } else { t::LOSSY_QUANT[abits] };
                    let scale = self.scale_factors[ch][band >> 1][band & 1];
                    let p = self.x96i(ch, band) + ofs;
                    dequantize(&mut self.x96[p..p + SSAMPLES], &audio[..SSAMPLES], step, scale, false);
                }
            }
            if (ssf == self.nsubsubframes[sf] - 1 || self.sync_ssf) && b.get(16) != 0xffff { return Err(()); }
            ofs += SSAMPLES;
        }
        let stride = self.x96_stride;
        for ch in xch_base..self.x96_nchannels {
            let (vq, pm) = (self.prediction_vq_index[ch], self.prediction_mode[ch]);
            Self::inverse_adpcm(&mut self.x96, |band| (ch * 64 + band) * stride + 4, &vq, &pm, self.x96_subband_start, self.nsubbands[ch], *sub_pos, nsamples);
        }
        for ch in xch_base..self.x96_nchannels {
            let src = self.joint_intensity_index[ch];
            if src > 0 {
                for band in self.nsubbands[ch]..self.nsubbands[src - 1] {
                    let scale = self.joint_scale_factors[ch][band];
                    let (d, s) = (self.x96i(ch, band) + *sub_pos, self.x96i(src - 1, band) + *sub_pos);
                    for j in 0..nsamples { self.x96[d + j] = clip23(mul(self.x96[s + j], scale, 17)); }
                }
            }
        }
        *sub_pos = ofs;
        Ok(())
    }

    fn alloc_x96_sample_buffer(&mut self) {
        let stride = 4 + self.npcmblocks;
        if stride != self.x96_stride {
            self.x96_stride = stride;
            self.x96 = vec![0; stride * CHS * 64];
        }
        if !self.predictor_history {
            for ch in 0..CHS {
                for band in 0..64 {
                    let p = self.x96i(ch, band);
                    self.x96[p - 4..p].iter_mut().for_each(|x| *x = 0);
                }
            }
        }
    }

    fn parse_x96_subframe_header(&mut self, b: &mut Bits, xch_base: usize) -> R {
        if b.left() < 0 { return Err(()); }
        let (start, nch) = (self.x96_subband_start, self.x96_nchannels);
        for ch in xch_base..nch {
            for band in start..self.nsubbands[ch] { self.prediction_mode[ch][band] = b.bit(); }
        }
        for ch in xch_base..nch {
            for band in start..self.nsubbands[ch] {
                if self.prediction_mode[ch][band] { self.prediction_vq_index[ch][band] = b.get(12) as usize; }
            }
        }
        let bk = books();
        for ch in xch_base..nch {
            let sel = self.bit_allocation_sel[ch];
            let mut abits = 0i32;
            for band in start..self.nsubbands[ch] {
                if sel < 7 {
                    abits += bk.quant[5 + 2 * self.x96_high_res as usize][sel].read(b);
                } else {
                    abits = b.get(3 + self.x96_high_res as u32) as i32;
                }
                if abits < 0 || abits > 7 + 8 * self.x96_high_res as i32 { return Err(()); }
                self.bit_allocation[ch][band] = abits as usize;
            }
        }
        for ch in xch_base..nch {
            let sel = self.scale_factor_sel[ch];
            let mut idx = 0i32;
            for band in start..self.nsubbands[ch] {
                self.scale_factors[ch][band >> 1][band & 1] = Self::parse_scale(b, &mut idx, sel)?;
            }
        }
        for ch in xch_base..nch {
            if self.joint_intensity_index[ch] != 0 {
                self.joint_scale_sel[ch] = b.get(3) as usize;
                if self.joint_scale_sel[ch] == 7 { return Err(()); }
            }
        }
        for ch in xch_base..nch {
            let src = self.joint_intensity_index[ch];
            if src > 0 {
                let sel = self.joint_scale_sel[ch];
                for band in self.nsubbands[ch]..self.nsubbands[src - 1] {
                    self.joint_scale_factors[ch][band] = Self::parse_joint_scale(b, sel)?;
                }
            }
        }
        if self.crc_present { b.skip(16); }
        Ok(())
    }

    fn parse_x96_coding_header(&mut self, b: &mut Bits, exss: bool, xch_base: usize) -> R {
        let header_pos = b.pos();
        let mut header_size = 0;
        if b.left() < 0 { return Err(()); }
        if exss {
            header_size = b.get(7) as usize + 1;
            if self.x96_crc_present && !crc_ok(b, header_pos, header_pos + header_size * 8) { return Err(()); }
        }
        self.x96_high_res = b.bit();
        if self.x96_rev_no < 8 {
            self.x96_subband_start = b.get(5) as usize;
            if self.x96_subband_start > 27 { return Err(()); }
        } else {
            self.x96_subband_start = 32;
        }
        let nch = self.x96_nchannels;
        for ch in xch_base..nch {
            self.nsubbands[ch] = b.get(6) as usize + 1;
            if self.nsubbands[ch] < 32 { return Err(()); }
        }
        for ch in xch_base..nch {
            let mut n = b.get(3) as usize;
            if n != 0 && xch_base != 0 { n += xch_base - 1; }
            if n > nch { return Err(()); }
            self.joint_intensity_index[ch] = n;
        }
        for ch in xch_base..nch {
            self.scale_factor_sel[ch] = b.get(3) as usize;
            if self.scale_factor_sel[ch] >= 6 { return Err(()); }
        }
        for ch in xch_base..nch { self.bit_allocation_sel[ch] = b.get(3) as usize; }
        for n in 0..6 + 4 * self.x96_high_res as usize {
            for ch in xch_base..nch { self.quant_index_sel[ch][n] = b.get(t::QUANT_INDEX_SEL_NBITS[n] as u32) as usize; }
        }
        if exss {
            if !b.seek(header_pos + header_size * 8) { return Err(()); }
        } else if self.crc_present {
            b.skip(16);
        }
        Ok(())
    }

    fn parse_x96_frame_data(&mut self, b: &mut Bits, exss: bool, xch_base: usize) -> R {
        self.parse_x96_coding_header(b, exss, xch_base)?;
        let mut sub_pos = 0;
        for sf in 0..self.nsubframes {
            self.parse_x96_subframe_header(b, xch_base)?;
            self.parse_x96_subframe_audio(b, sf, xch_base, &mut sub_pos)?;
        }
        for ch in xch_base..self.x96_nchannels {
            let mut n = self.nsubbands[ch];
            if self.joint_intensity_index[ch] != 0 { n = n.max(self.nsubbands[self.joint_intensity_index[ch] - 1]); }
            for band in 0..64 {
                let p = self.x96i(ch, band) - 4;
                if band >= self.x96_subband_start && band < n {
                    self.x96.copy_within(p + self.npcmblocks..p + self.npcmblocks + 4, p);
                } else {
                    self.x96[p..p + self.x96_stride].iter_mut().for_each(|x| *x = 0);
                }
            }
        }
        Ok(())
    }

    fn parse_x96_frame(&mut self, b: &mut Bits) -> R {
        self.x96_rev_no = b.get(4);
        if self.x96_rev_no < 1 || self.x96_rev_no > 8 { return Err(()); }
        self.x96_crc_present = false;
        self.x96_nchannels = self.nchannels;
        self.alloc_x96_sample_buffer();
        self.parse_x96_frame_data(b, false, 0)?;
        if !b.seek(self.frame_size * 8) { return Err(()); }
        Ok(())
    }

    fn parse_x96_frame_exss(&mut self, b: &mut Bits) -> R {
        let mut header_pos = b.pos();
        if b.get(32) != SYNC_X96 { return Err(()); }
        let header_size = b.get(6) as usize + 1;
        if !crc_ok(b, header_pos + 32, header_pos + header_size * 8) { return Err(()); }
        self.x96_rev_no = b.get(4);
        if self.x96_rev_no < 1 || self.x96_rev_no > 8 { return Err(()); }
        self.x96_crc_present = b.bit();
        let nchsets = b.get(2) as usize + 1;
        let mut frame_size = [0usize; 4];
        let mut nchannels = [0usize; 4];
        for f in frame_size[..nchsets].iter_mut() { *f = b.get(12) as usize + 1; }
        for n in nchannels[..nchsets].iter_mut() { *n = b.get(3) as usize + 1; }
        if !b.seek(header_pos + header_size * 8) { return Err(()); }
        self.alloc_x96_sample_buffer();
        self.x96_nchannels = 0;
        let mut base = 0;
        for i in 0..nchsets {
            header_pos = b.pos();
            if base + nchannels[i] <= self.nchannels {
                self.x96_nchannels = base + nchannels[i];
                self.parse_x96_frame_data(b, true, base)?;
            }
            base += nchannels[i];
            if !b.seek(header_pos + frame_size[i] * 8) { return Err(()); }
        }
        Ok(())
    }

    fn parse_aux_data(&mut self, b: &mut Bits) -> R {
        if b.left() < 0 { return Err(()); }
        b.skip(6);
        b.align(32);
        if b.get(32) != SYNC_REV1AUX { return Err(()); }
        if b.bit() { b.skip(47); }
        if b.bit() {
            let dmix_type = b.get(3) as usize;
            if dmix_type >= 7 { return Err(()); }
            let m = t::DMIX_PRIMARY_NCH[dmix_type] as usize;
            let n = t::CHANNELS[self.audio_mode] as usize + (self.lfe_present != 0) as usize;
            for _ in 0..m * n {
                if (b.get(9) & 0xff) >= 242 { return Err(()); }
            }
        }
        b.align(8);
        b.skip(16);
        Ok(())
    }

    fn parse_optional_info(&mut self, b: &mut Bits) -> R {
        if self.ts_present { b.skip(32); }
        if self.aux_present { let _ = self.parse_aux_data(b); }
        if self.ext_audio_present {
            let buf = b.buf();
            let size_bits = b.size();
            let mut sync_pos = (self.frame_size / 4).min(size_bits / 32) as i64 - 1;
            let last_pos = (b.pos() / 32) as i64;
            let word = |p: i64| -> u32 { let p = p as usize * 4; if p + 4 <= buf.len() { u32::from_be_bytes(buf[p..p + 4].try_into().unwrap()) } else { 0 } };
            let mut w2: u32 = 0;
            match self.ext_audio_type {
                EXT_XCH => {
                    while sync_pos >= last_pos {
                        let w1 = word(sync_pos);
                        if w1 == SYNC_XCH {
                            let size = (w2 >> 22) as i64 + 1;
                            let dist = self.frame_size as i64 - sync_pos * 4;
                            if size >= 96 && (size == dist || size - 1 == dist) && (w2 >> 15 & 0x7f) == 0x08 {
                                self.xch_pos = sync_pos as usize * 32 + 49;
                                break;
                            }
                        }
                        w2 = w1;
                        sync_pos -= 1;
                    }
                }
                EXT_X96 => {
                    while sync_pos >= last_pos {
                        let w1 = word(sync_pos);
                        if w1 == SYNC_X96 {
                            let size = (w2 >> 20) as i64 + 1;
                            let dist = self.frame_size as i64 - sync_pos * 4;
                            if size >= 96 && size == dist {
                                self.x96_pos = sync_pos as usize * 32 + 44;
                                break;
                            }
                        }
                        w2 = w1;
                        sync_pos -= 1;
                    }
                }
                EXT_XXCH => {
                    while sync_pos >= last_pos {
                        let w1 = word(sync_pos);
                        if w1 == SYNC_XXCH {
                            let size = (w2 >> 26) as i64 + 1;
                            let dist = (size_bits / 8) as i64 - sync_pos * 4;
                            let st = (sync_pos as usize + 1) * 4;
                            if size >= 11 && size <= dist && st + size as usize - 4 <= buf.len() && crc16(&buf[st..st + size as usize - 4]) == 0 {
                                self.xxch_pos = sync_pos as usize * 32;
                                break;
                            }
                        }
                        w2 = w1;
                        sync_pos -= 1;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Parses a core frame (data starts at its sync word, big-endian 16-bit form).
    pub fn parse(&mut self, data: &[u8]) -> R {
        self.ext_audio_mask = 0;
        self.xch_pos = 0;
        self.xxch_pos = 0;
        self.x96_pos = 0;
        let mut b = Bits::new(data);
        self.parse_frame_header(&mut b)?;
        self.alloc_sample_buffer();
        self.parse_frame_data(&mut b, Hdr::Core, 0)?;
        self.parse_optional_info(&mut b)?;
        if self.frame_size > data.len() { self.frame_size = data.len(); }
        Ok(())
    }

    /// The core extensions: (X)XCH, XBR, and X96 unless decoding XLL. `data` is the EXSS frame when there is one.
    pub fn parse_exss(&mut self, core: &[u8], data: &[u8], asset: Option<&Asset>, xll: bool) {
        let mask = asset.map_or(0, |a| a.extension_mask);
        let mut ok = None;
        if mask & EXSS_XXCH != 0 {
            let a = asset.unwrap();
            if let Some(s) = data.get(a.xxch_offset..a.xxch_offset + a.xxch_size) {
                ok = Some((self.parse_xxch_frame(&mut Bits::new(s)), EXSS_XXCH));
            } else { ok = Some((Err(()), 0)); }
        } else if self.xxch_pos != 0 {
            let mut b = Bits::new(core);
            b.set_pos(self.xxch_pos);
            ok = Some((self.parse_xxch_frame(&mut b), CSS_XXCH));
        } else if self.xch_pos != 0 {
            let mut b = Bits::new(core);
            b.set_pos(self.xch_pos);
            ok = Some((self.parse_xch_frame(&mut b), CSS_XCH));
        }
        match ok {
            Some((Ok(()), ext)) => self.ext_audio_mask |= ext,
            Some((Err(()), _)) => {
                self.nchannels = t::CHANNELS[self.audio_mode] as usize;
                self.ch_mask = AMODE_MASK[self.audio_mode];
                if self.lfe_present != 0 { self.ch_mask |= M_LFE1; }
            }
            None => {}
        }
        if mask & EXSS_XBR != 0 {
            let a = asset.unwrap();
            if let Some(s) = data.get(a.xbr_offset..a.xbr_offset + a.xbr_size) {
                if self.parse_xbr_frame(&mut Bits::new(s)).is_ok() { self.ext_audio_mask |= EXSS_XBR; }
            }
        }
        if !xll {
            if mask & EXSS_X96 != 0 {
                let a = asset.unwrap();
                if let Some(s) = data.get(a.x96_offset..a.x96_offset + a.x96_size) {
                    if self.parse_x96_frame_exss(&mut Bits::new(s)).is_ok() { self.ext_audio_mask |= EXSS_X96; }
                }
            } else if self.x96_pos != 0 {
                let mut b = Bits::new(core);
                b.set_pos(self.x96_pos);
                if self.parse_x96_frame(&mut b).is_ok() { self.ext_audio_mask |= CSS_X96; }
            }
        }
    }

    fn map_prm_ch_to_spkr(&self, ch: usize) -> Option<usize> {
        let mut pos = t::CHANNELS[self.audio_mode] as usize;
        if ch < pos {
            let spkr = PRM_CH_TO_SPKR[self.audio_mode][ch];
            if spkr < 0 { return None; }
            let spkr = spkr as usize;
            if self.ext_audio_mask & (CSS_XXCH | EXSS_XXCH) != 0 {
                if self.xxch_core_mask & (1 << spkr) != 0 { return Some(spkr); }
                if spkr == SP_LS && self.xxch_core_mask & M_LSS != 0 { return Some(SP_LSS); }
                if spkr == SP_RS && self.xxch_core_mask & M_RSS != 0 { return Some(SP_RSS); }
                return None;
            }
            return Some(spkr);
        }
        if self.ext_audio_mask & CSS_XCH != 0 && ch == pos { return Some(SP_CS); }
        if self.ext_audio_mask & (CSS_XXCH | EXSS_XXCH) != 0 {
            for spkr in SP_CS..self.xxch_mask_nbits as usize {
                if self.xxch_spkr_mask & (1 << spkr) != 0 {
                    if pos == ch { return Some(spkr); }
                    pos += 1;
                }
            }
        }
        None
    }

    /// The speaker a channel of the XLL stream maps to in the core (ff_dca_core_map_spkr).
    pub fn map_spkr(&self, spkr: usize) -> Option<usize> {
        if self.ch_mask & (1 << spkr) != 0 { return Some(spkr); }
        if spkr == SP_LSS && self.ch_mask & M_LS != 0 { return Some(SP_LS); }
        if spkr == SP_RSS && self.ch_mask & M_RS != 0 { return Some(SP_RS); }
        None
    }

    fn set_filter_mode(&mut self, mode: i32) {
        if self.filter_mode != mode {
            for q in &mut self.qmf { q.clear(); }
            self.lfe_hist_i = 0;
            self.lfe_hist_f = 0.0;
            self.filter_mode = mode;
        }
    }

    /// Fixed point synthesis into `out` (per speaker, 24-bit range): the bit-exact core the XLL residual adds to.
    /// x96_synth: 1 forces 64-band synthesis (X96 data ignored), -1/0 as the stream says.
    pub fn filter_fixed(&mut self, x96_synth: i32) -> R {
        let mut x96_nch = 0;
        let mut x96 = x96_synth;
        if x96 == 0 && self.ext_audio_mask & (CSS_X96 | EXSS_X96) != 0 {
            x96_nch = self.x96_nchannels;
            x96 = 1;
        }
        if x96 < 0 { x96 = 0; }
        let x96 = x96 as usize;
        self.output_rate = self.sample_rate << x96;
        let nsamples = (self.npcmblocks * 32) << x96;
        self.npcmsamples = nsamples;
        for spkr in 0..32 {
            if self.ch_mask & (1 << spkr) != 0 {
                self.out[spkr].clear();
                self.out[spkr].resize(nsamples, 0);
            } else {
                self.out[spkr].clear();
            }
        }
        self.set_filter_mode(x96 as i32 | MODE_FIXED);
        let fw = fixed_windows();
        let coeff: &[f64] = if x96 != 0 { &fw.bands64 } else if self.filter_perfect { &fw.perfect } else { &fw.nonperfect };
        for ch in 0..self.nchannels {
            let spkr = self.map_prm_ch_to_spkr(ch).ok_or(())?;
            let mut out = std::mem::take(&mut self.out[spkr]);
            let mut q = std::mem::take(&mut self.qmf[ch]);
            if x96 == 0 {
                let mut input = [0i32; 32];
                for j in 0..self.npcmblocks {
                    for i in 0..32 { input[i] = self.sb[self.sbi(ch, i) + j]; }
                    synth_fixed_32(&mut q, coeff, &mut out[j * 32..j * 32 + 32], &input);
                }
            } else {
                let mut input = [0i32; 64];
                for j in 0..self.npcmblocks {
                    if ch < x96_nch {
                        for i in 0..32 { input[i] = self.sb[self.sbi(ch, i) + j].wrapping_add(self.x96[self.x96i(ch, i) + j]); }
                        for i in 32..64 { input[i] = self.x96[self.x96i(ch, i) + j]; }
                    } else {
                        for i in 0..32 { input[i] = self.sb[self.sbi(ch, i) + j]; }
                    }
                    synth_fixed_64(&mut q, coeff, &mut out[j * 64..j * 64 + 64], &input);
                }
            }
            self.qmf[ch] = q;
            self.out[spkr] = out;
        }
        if self.lfe_present != 0 {
            if self.lfe_present == 1 { return Err(()); } // 128x interpolation has no fixed point form
            let nlfe = self.npcmblocks >> 1;
            let mut out = std::mem::take(&mut self.out[SP_LFE1]);
            let start = if x96 != 0 { nsamples / 2 } else { 0 };
            {
                let pcm = &mut out[start..];
                let c = &t::LFE_FIR_64_FIXED;
                for i in 0..nlfe {
                    let l = LFE_HIST + i;
                    for j in 0..32 {
                        let (mut a, mut bb) = (0i64, 0i64);
                        for k in 0..8 {
                            let s = self.lfe[l - k] as i64;
                            a += c[j * 8 + k] as i64 * s;
                            bb += c[255 - j * 8 - k] as i64 * s;
                        }
                        pcm[i * 64 + j] = clip23(norm(a, 23));
                        pcm[i * 64 + 32 + j] = clip23(norm(bb, 23));
                    }
                }
            }
            if x96 != 0 {
                let src: Vec<i32> = out[nsamples / 2..].to_vec();
                let mut prev = self.lfe_hist_i;
                for (i, &s) in src.iter().enumerate() {
                    let a = 2097471i64 * s as i64 + 6291137i64 * prev as i64;
                    let bb = 6291137i64 * s as i64 + 2097471i64 * prev as i64;
                    prev = s;
                    out[2 * i] = clip23(norm(a, 23));
                    out[2 * i + 1] = clip23(norm(bb, 23));
                }
                self.lfe_hist_i = prev;
            }
            self.out[SP_LFE1] = out;
            for n in (0..LFE_HIST).rev() { self.lfe[n] = self.lfe[nlfe + n]; }
        }
        Ok(())
    }

    /// Floating point synthesis (lossy output): planes per speaker at full scale ±1.0, extensions and sum/difference
    /// coding undone. Returns the output rate's samples per channel.
    pub fn filter_float(&mut self, out: &mut [Vec<f32>]) -> R<usize> {
        let mut x96_nch = 0;
        let mut x96 = 0usize;
        if self.ext_audio_mask & (CSS_X96 | EXSS_X96) != 0 {
            x96_nch = self.x96_nchannels;
            x96 = 1;
        }
        self.output_rate = self.sample_rate << x96;
        let nsamples = (self.npcmblocks * 32) << x96;
        self.npcmsamples = nsamples;
        for spkr in 0..32 {
            out[spkr].clear();
            if self.ch_mask & (1 << spkr) != 0 { out[spkr].resize(nsamples, 0.0); }
        }
        self.set_filter_mode(x96 as i32);
        let coeff: &[f32] = if x96 != 0 { &t::FIR_64BANDS } else if self.filter_perfect { &t::FIR_32BANDS_PERFECT } else { &t::FIR_32BANDS_NONPERFECT };
        let scale = 1.0f32 / (1 << (17 - x96)) as f32;
        let tw = twiddles();
        for ch in 0..self.nchannels {
            let spkr = self.map_prm_ch_to_spkr(ch).ok_or(())?;
            let o = &mut out[spkr];
            let q = &mut self.qmf[ch];
            if x96 == 0 {
                let mut input = [0f32; 32];
                for j in 0..self.npcmblocks {
                    for i in 0..32 {
                        let v = self.sb[(ch * 32 + i) * self.stride + 4 + j];
                        input[i] = if (i.wrapping_sub(1)) & 2 != 0 { -(v as f32) } else { v as f32 };
                    }
                    synth_float(q, &tw.c32, 32, coeff, &mut o[j * 32..j * 32 + 32], &input, scale);
                }
            } else {
                let mut input = [0f32; 64];
                for j in 0..self.npcmblocks {
                    for i in 0..64 {
                        let lo = if i < 32 { self.sb[(ch * 32 + i) * self.stride + 4 + j] } else { 0 };
                        let hi = if ch < x96_nch { self.x96[(ch * 64 + i) * self.x96_stride + 4 + j] } else { 0 };
                        let v = lo.wrapping_add(hi);
                        input[i] = if (i.wrapping_sub(1)) & 2 != 0 { -(v as f32) } else { v as f32 };
                    }
                    synth_float(q, &tw.c64, 64, coeff, &mut o[j * 64..j * 64 + 64], &input, scale);
                }
            }
        }
        if self.lfe_present != 0 {
            let dec = (self.lfe_present == 1) as usize;
            let nlfe = self.npcmblocks >> (dec + 1);
            let c: &[f32] = if dec != 0 { &t::LFE_FIR_128 } else { &t::LFE_FIR_64 };
            let factor = 64 << dec;
            let ncoeffs = 8 >> dec;
            let o = &mut out[SP_LFE1];
            let start = if x96 != 0 { nsamples / 2 } else { 0 };
            for i in 0..nlfe {
                let l = LFE_HIST + i;
                for j in 0..factor / 2 {
                    let (mut a, mut bb) = (0f32, 0f32);
                    for k in 0..ncoeffs {
                        let s = self.lfe[l - k] as f32;
                        a += c[j * ncoeffs + k] * s;
                        bb += c[255 - j * ncoeffs - k] * s;
                    }
                    o[start + i * factor + j] = a;
                    o[start + i * factor + factor / 2 + j] = bb;
                }
            }
            if x96 != 0 {
                let src: Vec<f32> = o[nsamples / 2..].to_vec();
                let mut prev = self.lfe_hist_f;
                for (i, &s) in src.iter().enumerate() {
                    o[2 * i] = 0.25 * s + 0.75 * prev;
                    o[2 * i + 1] = 0.75 * s + 0.25 * prev;
                    prev = s;
                }
                self.lfe_hist_f = prev;
            }
            for n in (0..LFE_HIST).rev() { self.lfe[n] = self.lfe[nlfe + n]; }
        }
        // undo the embedded XCH downmix
        if self.es_format && self.ext_audio_mask & CSS_XCH != 0 && self.audio_mode >= AMODE_2F2R {
            let m = -std::f32::consts::FRAC_1_SQRT_2;
            let cs = out[SP_CS].clone();
            for (d, s) in out[SP_LS].iter_mut().zip(&cs) { *d += *s * m; }
            for (d, s) in out[SP_RS].iter_mut().zip(&cs) { *d += *s * m; }
        }
        // undo the embedded XXCH downmix
        if self.ext_audio_mask & (CSS_XXCH | EXSS_XXCH) != 0 && self.xxch_dmix_embedded {
            let scale_inv = self.xxch_dmix_scale_inv as f32 * (1.0 / 65536.0);
            let xch_base = t::CHANNELS[self.audio_mode] as usize;
            let mut k = 0;
            for ch in xch_base..self.nchannels {
                let src = self.map_prm_ch_to_spkr(ch).ok_or(())?;
                for spkr in 0..self.xxch_mask_nbits as usize {
                    if self.xxch_dmix_mask[ch - xch_base] & (1 << spkr) != 0 {
                        let coeff = self.xxch_dmix_coeff[k.min(63)];
                        k += 1;
                        if coeff != 0 && spkr != src {
                            let m = coeff as f32 * (-1.0 / 32768.0);
                            let s = out[src].clone();
                            for (d, s) in out[spkr].iter_mut().zip(&s) { *d += *s * m; }
                        }
                    }
                }
            }
            for spkr in 0..self.xxch_mask_nbits as usize {
                if self.xxch_core_mask & (1 << spkr) != 0 { for d in out[spkr].iter_mut() { *d *= scale_inv; } }
            }
        }
        if self.ext_audio_mask & (CSS_XXCH | CSS_XCH | EXSS_XXCH) == 0 {
            if (self.sumdiff_front && self.audio_mode > 0) || self.audio_mode == AMODE_STEREO_SUMDIFF {
                butterflies(out, SP_L, SP_R);
            }
            if self.sumdiff_surround && self.audio_mode >= AMODE_2F2R {
                butterflies(out, SP_LS, SP_RS);
            }
        }
        let _ = AMODE_STEREO;
        Ok(nsamples)
    }
}

fn butterflies(out: &mut [Vec<f32>], a: usize, b: usize) {
    let (x, y) = if a < b { let (l, r) = out.split_at_mut(b); (&mut l[a], &mut r[0]) } else { let (l, r) = out.split_at_mut(a); (&mut r[0], &mut l[b]) };
    for (p, q) in x.iter_mut().zip(y.iter_mut()) {
        let t = *p - *q;
        *p += *q;
        *q = t;
    }
}

fn block_codes(b: &mut Bits, audio: &mut [i32; 16], abits: usize) -> R {
    let n = BLOCK_CODE_NBITS[abits - 1];
    let mut c1 = b.get(n) as i32;
    let mut c2 = b.get(n) as i32;
    let levels = t::QUANT_LEVELS[abits];
    let offset = (levels - 1) / 2;
    for a in audio[..4].iter_mut() {
        let d = c1 / levels;
        *a = c1 - d * levels - offset;
        c1 = d;
    }
    for a in audio[4..8].iter_mut() {
        let d = c2 / levels;
        *a = c2 - d * levels - offset;
        c2 = d;
    }
    if c1 | c2 != 0 { return Err(()); }
    Ok(())
}

pub fn dequantize(out: &mut [i32], input: &[i32], step: i32, scale: i32, residual: bool) {
    let mut ss = step as i64 * scale as i64;
    let mut shift = 0i32;
    if ss > (1 << 23) {
        shift = 64 - (ss >> 23).leading_zeros() as i32; // av_log2(x) + 1
        ss >>= shift;
    }
    for (o, &i) in out.iter_mut().zip(input) {
        let v = clip23(norm(i as i64 * ss, 22 - shift));
        if residual { *o = o.wrapping_add(v); } else { *o = v; }
    }
}

/// Header CRCs are not enforced (FFmpeg's default doesn't either: damage shows up as failed parses instead); the
/// span must still make sense.
fn crc_ok(_b: &Bits, p1: usize, p2: usize) -> bool { p1 <= p2 }

pub struct Header {
    pub normal_frame: bool,
    pub crc_present: bool,
    pub npcmblocks: usize,
    pub frame_size: usize,
    pub audio_mode: usize,
    pub sr_code: usize,
    pub br_code: usize,
    pub drc_present: bool,
    pub ts_present: bool,
    pub aux_present: bool,
    pub ext_audio_type: u32,
    pub ext_audio_present: bool,
    pub sync_ssf: bool,
    pub lfe_present: u32,
    pub predictor_history: bool,
    pub filter_perfect: bool,
    pub pcmr_code: u32,
    pub sumdiff_front: bool,
    pub sumdiff_surround: bool,
}

/// The core frame header, validated (ff_dca_parse_core_frame_header).
pub fn parse_header(b: &mut Bits) -> Option<Header> {
    if b.get(32) != SYNC_CORE_BE { return None; }
    let normal_frame = b.bit();
    let deficit = b.get(5) + 1;
    if deficit != 32 { return None; }
    let crc_present = b.bit();
    let npcmblocks = b.get(7) as usize + 1;
    if npcmblocks & 7 != 0 { return None; }
    let frame_size = b.get(14) as usize + 1;
    if frame_size < 96 { return None; }
    let audio_mode = b.get(6) as usize;
    if audio_mode >= 10 { return None; }
    let sr_code = b.get(4) as usize;
    if t::SAMPLE_RATES[sr_code] == 0 { return None; }
    let br_code = b.get(5) as usize;
    if b.bit() { return None; }
    let drc_present = b.bit();
    let ts_present = b.bit();
    let aux_present = b.bit();
    let _hdcd = b.bit();
    let ext_audio_type = b.get(3);
    let ext_audio_present = b.bit();
    let sync_ssf = b.bit();
    let lfe_present = b.get(2);
    if lfe_present == 3 { return None; }
    let predictor_history = b.bit();
    if crc_present { b.skip(16); }
    let filter_perfect = b.bit();
    let _rev = b.get(4);
    let _copy = b.get(2);
    let pcmr_code = b.get(3);
    if [16, 16, 20, 20, 0, 24, 24, 0][pcmr_code as usize] == 0 { return None; }
    let sumdiff_front = b.bit();
    let sumdiff_surround = b.bit();
    let _dn = b.get(4);
    Some(Header {
        normal_frame, crc_present, npcmblocks, frame_size, audio_mode, sr_code, br_code, drc_present, ts_present, aux_present,
        ext_audio_type, ext_audio_present, sync_ssf, lfe_present, predictor_history, filter_perfect, pcmr_code, sumdiff_front,
        sumdiff_surround,
    })
}

// ---------- QMF synthesis

fn synth_fixed_32(q: &mut Qmf, w: &[f64], out: &mut [i32], input: &[i32; 32]) {
    let mut buf = [0i32; 32];
    imdct_half_32(&mut buf, input);
    window_fixed::<32>(q, &buf, w, out, 21);
}

fn synth_fixed_64(q: &mut Qmf, w: &[f64], out: &mut [i32], input: &[i32; 64]) {
    let mut buf = [0i32; 64];
    imdct_half_64(&mut buf, input);
    window_fixed::<64>(q, &buf, w, out, 20);
}

/// The polyphase window of the fixed point synthesis: N new IMDCT outputs into the 16N ring, N PCM samples out.
/// The sums are formed in f64, which is exact here: every operand is an integer, every product is below 2^46 and
/// every sum below 2^51, so the result equals the 64-bit integer sum while running at SIMD speed.
#[inline(always)]
fn window_fixed<const N: usize>(q: &mut Qmf, buf: &[i32], w: &[f64], out: &mut [i32], sh: i32) {
    let ring = 16 * N;
    let half = N / 2;
    let off = q.off & (ring - 1);
    for i in 0..N { q.ih1[off + i] = buf[i] as f64; }
    let (mut a, mut b, mut c, mut d) = ([0f64; 32], [0f64; 32], [0f64; 32], [0f64; 32]);
    let m = (1i64 << sh) as f64;
    for i in 0..half {
        a[i] = q.ih2[i] as f64 * m;
        b[i] = q.ih2[i + half] as f64 * m;
    }
    let h = &q.ih1;
    for jj in 0..8 {
        let j = jj * 2 * N;
        let p = (off + j) & (ring - 1);
        let blk = &h[p..p + N];
        let wj = &w[j..j + 2 * N];
        for i in 0..half {
            a[i] += wj[i] * blk[i];
            b[i] += wj[i + half] * blk[half - 1 - i];
            c[i] += wj[i + N] * blk[half + i];
            d[i] += wj[i + N + half] * blk[N - 1 - i];
        }
    }
    for i in 0..half {
        out[i] = clip23(norm(a[i] as i64, sh));
        out[i + half] = clip23(norm(b[i] as i64, sh));
        q.ih2[i] = norm(c[i] as i64, sh);
        q.ih2[i + half] = norm(d[i] as i64, sh);
    }
    q.off = off.wrapping_sub(N) & (ring - 1);
}

/// The fixed point windows as f64 (exact copies) for window_fixed.
pub struct FixedWindows { pub perfect: Vec<f64>, pub nonperfect: Vec<f64>, pub bands64: Vec<f64> }
pub fn fixed_windows() -> &'static FixedWindows {
    static W: std::sync::OnceLock<FixedWindows> = std::sync::OnceLock::new();
    W.get_or_init(|| FixedWindows {
        perfect: t::FIR_32BANDS_PERFECT_FIXED.iter().map(|&x| x as f64).collect(),
        nonperfect: t::FIR_32BANDS_NONPERFECT_FIXED.iter().map(|&x| x as f64).collect(),
        bands64: t::FIR_64BANDS_FIXED.iter().map(|&x| x as f64).collect(),
    })
}

/// The half inverse MDCT of av_tx (n coefficients in, the middle n samples of the 2n-point IMDCT out), computed as
/// a DCT-IV through an n/2-point complex FFT in f64: out[i] = X[n-1-i], out[n/2+i] = X[n/2-1-i].
pub struct Dct4 { n: usize, pre: Vec<(f64, f64)>, post: Vec<(f64, f64)>, tw: Vec<(f64, f64)>, rev: Vec<usize>, place: Vec<usize> }
impl Dct4 {
    fn new(n: usize) -> Dct4 {
        let m = n / 2;
        let half = n / 2;
        let pi = std::f64::consts::PI;
        let cis = |a: f64| (a.cos(), a.sin());
        let pre = (0..m).map(|t| cis(-pi * (4 * t + 1) as f64 / (4 * n) as f64)).collect();
        let post = (0..m).map(|t| cis(-pi * t as f64 / n as f64)).collect();
        let tw = (0..m / 2).map(|k| cis(-2.0 * pi * k as f64 / m as f64)).collect();
        let bits = m.trailing_zeros();
        let rev = (0..m).map(|i| i.reverse_bits() >> (usize::BITS - bits)).collect();
        let place = (0..n).map(|k| if k >= half { n - 1 - k } else { half + (half - 1 - k) }).collect();
        Dct4 { n, pre, post, tw, rev, place }
    }
    fn run(&self, x: &[f32], out: &mut [f64]) {
        let (n, m) = (self.n, self.n / 2);
        let mut re = [0f64; 32];
        let mut im = [0f64; 32];
        for t in 0..m {
            let (a, b) = (x[2 * t] as f64, x[n - 1 - 2 * t] as f64);
            let (c, s) = self.pre[t];
            let r = self.rev[t];
            re[r] = a * c - b * s;
            im[r] = a * s + b * c;
        }
        let mut len = 2;
        while len <= m {
            let step = m / len;
            for st in (0..m).step_by(len) {
                for k in 0..len / 2 {
                    let (c, s) = self.tw[k * step];
                    let (i, j) = (st + k, st + k + len / 2);
                    let (xr, xi) = (re[j] * c - im[j] * s, re[j] * s + im[j] * c);
                    re[j] = re[i] - xr;
                    im[j] = im[i] - xi;
                    re[i] += xr;
                    im[i] += xi;
                }
            }
            len *= 2;
        }
        for t in 0..m {
            let (c, s) = self.post[t];
            // X[2t] = Re, X[n-1-2t] = -Im of the post-rotated bin
            out[self.place[2 * t]] = re[t] * c - im[t] * s;
            out[self.place[n - 1 - 2 * t]] = -(re[t] * s + im[t] * c);
        }
    }
}

pub struct Twiddles { pub c32: Dct4, pub c64: Dct4 }

fn twiddles() -> &'static Twiddles {
    static T: std::sync::OnceLock<Twiddles> = std::sync::OnceLock::new();
    T.get_or_init(|| Twiddles { c32: Dct4::new(32), c64: Dct4::new(64) })
}

fn synth_float(q: &mut Qmf, tw: &Dct4, n: usize, w: &[f32], out: &mut [f32], input: &[f32], scale: f32) {
    if n == 32 { synth_float_n::<32>(q, tw, w, out, input, scale) } else { synth_float_n::<64>(q, tw, w, out, input, scale) }
}

#[inline(always)]
fn synth_float_n<const N: usize>(q: &mut Qmf, tw: &Dct4, w: &[f32], out: &mut [f32], input: &[f32], scale: f32) {
    let ring = N * 16; // 512 or 1024
    let half = N / 2;
    let off = q.off & (ring - 1);
    let mut acc = [0f64; 64];
    tw.run(input, &mut acc);
    for i in 0..N { q.fh1[off + i] = acc[i] as f32; }
    let (mut a, mut b, mut c, mut d) = ([0f32; 32], [0f32; 32], [0f32; 32], [0f32; 32]);
    a[..half].copy_from_slice(&q.fh2[..half]);
    b[..half].copy_from_slice(&q.fh2[half..N]);
    let h = &q.fh1;
    for jj in 0..8 {
        let j = jj * 2 * N;
        let p = (off + j) & (ring - 1);
        let blk = &h[p..p + N];
        let wj = &w[j..j + 2 * N];
        for i in 0..half {
            a[i] += wj[i] * -blk[half - 1 - i];
            b[i] += wj[i + half] * blk[i];
            c[i] += wj[i + N] * blk[half + i];
            d[i] += wj[i + N + half] * blk[N - 1 - i];
        }
    }
    for i in 0..half {
        out[i] = a[i] * scale;
        out[i + half] = b[i] * scale;
    }
    q.fh2[..half].copy_from_slice(&c[..half]);
    q.fh2[half..N].copy_from_slice(&d[..half]);
    q.off = off.wrapping_sub(N) & (ring - 1);
}

// ---------- the fixed point half IMDCT (TS 102 114 reference integer DCT)

fn sum_a(i: &[i32], o: &mut [i32], len: usize) { for k in 0..len { o[k] = i[2 * k].wrapping_add(i[2 * k + 1]); } }
fn sum_b(i: &[i32], o: &mut [i32], len: usize) {
    o[0] = i[0];
    for k in 1..len { o[k] = i[2 * k].wrapping_add(i[2 * k - 1]); }
}
fn sum_c(i: &[i32], o: &mut [i32], len: usize) { for k in 0..len { o[k] = i[2 * k]; } }
fn sum_d(i: &[i32], o: &mut [i32], len: usize) {
    o[0] = i[1];
    for k in 1..len { o[k] = i[2 * k - 1].wrapping_add(i[2 * k + 1]); }
}

const DCT_A: [[i32; 8]; 8] = [
    [8348215, 8027397, 7398092, 6484482, 5321677, 3954362, 2435084, 822227],
    [8027397, 5321677, 822227, -3954362, -7398092, -8348215, -6484482, -2435084],
    [7398092, 822227, -6484482, -8027397, -2435084, 5321677, 8348215, 3954362],
    [6484482, -3954362, -8027397, 822227, 8348215, 2435084, -7398092, -5321677],
    [5321677, -7398092, -2435084, 8348215, -822227, -8027397, 3954362, 6484482],
    [3954362, -8348215, 5321677, 2435084, -8027397, 6484482, 822227, -7398092],
    [2435084, -6484482, 8348215, -7398092, 3954362, 822227, -5321677, 8027397],
    [822227, -2435084, 3954362, -5321677, 6484482, -7398092, 8027397, -8348215],
];
const DCT_B: [[i32; 7]; 8] = [
    [8227423, 7750063, 6974873, 5931642, 4660461, 3210181, 1636536],
    [6974873, 3210181, -1636536, -5931642, -8227423, -7750063, -4660461],
    [4660461, -3210181, -8227423, -5931642, 1636536, 7750063, 6974873],
    [1636536, -7750063, -4660461, 5931642, 6974873, -3210181, -8227423],
    [-1636536, -7750063, 4660461, 5931642, -6974873, -3210181, 8227423],
    [-4660461, -3210181, 8227423, -5931642, -1636536, 7750063, -6974873],
    [-6974873, 3210181, 1636536, -5931642, 8227423, -7750063, 4660461],
    [-8227423, 7750063, -6974873, 5931642, -4660461, 3210181, -1636536],
];
const MOD_A: [i32; 16] = [4199362, 4240198, 4323885, 4454708, 4639772, 4890013, 5221943, 5660703, -6245623, -7040975, -8158494, -9809974, -12450076, -17261920, -28585092, -85479984];
const MOD_B: [i32; 8] = [4214598, 4383036, 4755871, 5425934, 6611520, 8897610, 14448934, 42791536];
const MOD_C: [i32; 32] = [
    1048892, 1051425, 1056522, 1064244, 1074689, 1087987, 1104313, 1123884, 1146975, 1173922, 1205139, 1241133, 1282529, 1330095, 1384791, 1447815,
    -1520688, -1605358, -1704360, -1821051, -1959964, -2127368, -2332183, -2587535, -2913561, -3342802, -3931480, -4785806, -6133390, -8566050, -14253820, -42727120,
];
const MOD64_A: [i32; 32] = [
    4195568, 4205700, 4226086, 4256977, 4298755, 4351949, 4417251, 4495537, 4587901, 4695690, 4820557, 4964534, 5130115, 5320382, 5539164, 5791261,
    -6082752, -6421430, -6817439, -7284203, -7839855, -8509474, -9328732, -10350140, -11654242, -13371208, -15725922, -19143224, -24533560, -34264200, -57015280, -170908480,
];
const MOD64_B: [i32; 16] = [4199362, 4240198, 4323885, 4454708, 4639772, 4890013, 5221943, 5660703, 6245623, 7040975, 8158494, 9809974, 12450076, 17261920, 28585092, 85479984];
const MOD64_C: [i32; 64] = [
    741511, 741958, 742853, 744199, 746001, 748262, 750992, 754197, 757888, 762077, 766777, 772003, 777772, 784105, 791021, 798546,
    806707, 815532, 825054, 835311, 846342, 858193, 870912, 884554, 899181, 914860, 931667, 949686, 969011, 989747, 1012012, 1035941,
    -1061684, -1089412, -1119320, -1151629, -1186595, -1224511, -1265719, -1310613, -1359657, -1413400, -1472490, -1537703, -1609974, -1690442, -1780506, -1881904,
    -1996824, -2128058, -2279225, -2455101, -2662128, -2909200, -3208956, -3579983, -4050785, -4667404, -5509372, -6726913, -8641940, -12091426, -20144284, -60420720,
];

// (sums in f64 are exact: integer operands, products below 2^47, sums below 2^51)
fn dct_a(i: &[i32], o: &mut [i32]) {
    let x: [f64; 8] = std::array::from_fn(|j| i[j] as f64);
    for k in 0..8 {
        let mut r = 0f64;
        for j in 0..8 { r += DCT_A[k][j] as f64 * x[j]; }
        o[k] = norm(r as i64, 23);
    }
}
fn dct_b(i: &[i32], o: &mut [i32]) {
    let x: [f64; 8] = std::array::from_fn(|j| i[j] as f64);
    for k in 0..8 {
        let mut r = x[0] * 8388608.0;
        for j in 0..7 { r += DCT_B[k][j] as f64 * x[1 + j]; }
        o[k] = norm(r as i64, 23);
    }
}
fn mod_a(i: &[i32], o: &mut [i32]) {
    for k in 0..8 { o[k] = mul(MOD_A[k], i[k].wrapping_add(i[8 + k]), 23); }
    for (k, m) in (8..16).zip((0..8).rev()) { o[k] = mul(MOD_A[k], i[m].wrapping_sub(i[8 + m]), 23); }
}
fn mod_b(i: &mut [i32], o: &mut [i32]) {
    for k in 0..8 { i[8 + k] = mul(MOD_B[k], i[8 + k], 23); }
    for k in 0..8 { o[k] = i[k].wrapping_add(i[8 + k]); }
    for (k, m) in (8..16).zip((0..8).rev()) { o[k] = i[m].wrapping_sub(i[8 + m]); }
}
fn mod_c(i: &[i32], o: &mut [i32]) {
    for k in 0..16 { o[k] = mul(MOD_C[k], i[k].wrapping_add(i[16 + k]), 23); }
    for (k, m) in (16..32).zip((0..16).rev()) { o[k] = mul(MOD_C[k], i[m].wrapping_sub(i[16 + m]), 23); }
}
fn mod64_a(i: &[i32], o: &mut [i32]) {
    for k in 0..16 { o[k] = mul(MOD64_A[k], i[k].wrapping_add(i[16 + k]), 23); }
    for (k, m) in (16..32).zip((0..16).rev()) { o[k] = mul(MOD64_A[k], i[m].wrapping_sub(i[16 + m]), 23); }
}
fn mod64_b(i: &mut [i32], o: &mut [i32]) {
    for k in 0..16 { i[16 + k] = mul(MOD64_B[k], i[16 + k], 23); }
    for k in 0..16 { o[k] = i[k].wrapping_add(i[16 + k]); }
    for (k, m) in (16..32).zip((0..16).rev()) { o[k] = i[m].wrapping_sub(i[16 + m]); }
}
fn mod64_c(i: &[i32], o: &mut [i32]) {
    for k in 0..32 { o[k] = mul(MOD64_C[k], i[k].wrapping_add(i[32 + k]), 23); }
    for (k, m) in (32..64).zip((0..32).rev()) { o[k] = mul(MOD64_C[k], i[m].wrapping_sub(i[32 + m]), 23); }
}
fn clp(v: &mut [i32]) { for x in v { *x = clip23(*x); } }

fn imdct_half_32(out: &mut [i32; 32], input: &[i32; 32]) {
    let mut a = [0i32; 32];
    let mut b = [0i32; 32];
    let mag: i64 = input.iter().map(|&x| (x as i64).abs()).sum();
    let shift = if mag > 0x400000 { 2 } else { 0 };
    let round = if shift > 0 { 1 << (shift - 1) } else { 0 };
    for k in 0..32 { a[k] = input[k].wrapping_add(round) >> shift; }
    sum_a(&a, &mut b[0..], 16);
    sum_b(&a, &mut b[16..], 16);
    clp(&mut b);
    sum_a(&b[0..], &mut a[0..], 8);
    sum_b(&b[0..], &mut a[8..], 8);
    sum_c(&b[16..], &mut a[16..], 8);
    sum_d(&b[16..], &mut a[24..], 8);
    clp(&mut a);
    dct_a(&a[0..], &mut b[0..]);
    dct_b(&a[8..], &mut b[8..]);
    dct_b(&a[16..], &mut b[16..]);
    dct_b(&a[24..], &mut b[24..]);
    clp(&mut b);
    mod_a(&b[0..], &mut a[0..]);
    mod_b(&mut b[16..], &mut a[16..]);
    clp(&mut a);
    mod_c(&a, &mut b);
    for x in b.iter_mut() { *x = clip23(x.wrapping_mul(1 << shift)); }
    for (i, k) in (0..16).zip((16..32).rev()) {
        out[i] = clip23(b[i].wrapping_sub(b[k]));
        out[16 + i] = clip23(b[i].wrapping_add(b[k]));
    }
}

fn imdct_half_64(out: &mut [i32; 64], input: &[i32; 64]) {
    let mut a = [0i32; 64];
    let mut b = [0i32; 64];
    let mag: i64 = input.iter().map(|&x| (x as i64).abs()).sum();
    let shift = if mag > 0x400000 { 2 } else { 0 };
    let round = if shift > 0 { 1 << (shift - 1) } else { 0 };
    for k in 0..64 { a[k] = input[k].wrapping_add(round) >> shift; }
    sum_a(&a, &mut b[0..], 32);
    sum_b(&a, &mut b[32..], 32);
    clp(&mut b);
    sum_a(&b[0..], &mut a[0..], 16);
    sum_b(&b[0..], &mut a[16..], 16);
    sum_c(&b[32..], &mut a[32..], 16);
    sum_d(&b[32..], &mut a[48..], 16);
    clp(&mut a);
    sum_a(&a[0..], &mut b[0..], 8);
    sum_b(&a[0..], &mut b[8..], 8);
    sum_c(&a[16..], &mut b[16..], 8);
    sum_d(&a[16..], &mut b[24..], 8);
    sum_c(&a[32..], &mut b[32..], 8);
    sum_d(&a[32..], &mut b[40..], 8);
    sum_c(&a[48..], &mut b[48..], 8);
    sum_d(&a[48..], &mut b[56..], 8);
    clp(&mut b);
    for k in 0..8 {
        if k == 0 { dct_a(&b[0..], &mut a[0..]); } else { dct_b(&b[k * 8..], &mut a[k * 8..]); }
    }
    clp(&mut a);
    mod_a(&a[0..], &mut b[0..]);
    mod_b(&mut a[16..], &mut b[16..]);
    mod_b(&mut a[32..], &mut b[32..]);
    mod_b(&mut a[48..], &mut b[48..]);
    clp(&mut b);
    mod64_a(&b[0..], &mut a[0..]);
    mod64_b(&mut b[32..], &mut a[32..]);
    clp(&mut a);
    mod64_c(&a, &mut b);
    for x in b.iter_mut() { *x = clip23(x.wrapping_mul(1 << shift)); }
    for (i, k) in (0..32).zip((32..64).rev()) {
        out[i] = clip23(b[i].wrapping_sub(b[k]));
        out[32 + i] = clip23(b[i].wrapping_add(b[k]));
    }
}

#[cfg(test)]
mod kbench {
    use super::*;

    /// The FFT form of the half IMDCT equals av_tx's definition (its naive inverse MDCT).
    #[test]
    fn dct4_matches_naive_imdct() {
        for n in [32usize, 64] {
            let d = Dct4::new(n);
            let x: Vec<f32> = (0..n).map(|j| ((j * 7919 % 113) as f32 - 56.0) * 1000.0).collect();
            let mut got = vec![0f64; 64];
            d.run(&x, &mut got);
            let (half, phase) = (n / 2, std::f64::consts::PI / (4.0 * n as f64));
            for i in 0..half {
                let (mut sd, mut su) = (0f64, 0f64);
                for j in 0..n {
                    let a = (2 * j + 1) as f64;
                    sd += (a * phase * (4 * half - 2 * i - 1) as f64).cos() * x[j] as f64;
                    su += (a * phase * (3 * n + 2 * i + 1) as f64).cos() * x[j] as f64;
                }
                assert!((got[i] - sd).abs() < 1e-6 && (got[i + half] + su).abs() < 1e-6, "n {n} i {i}");
            }
        }
    }

    /// The f64 window sums equal 64-bit integer sums on full-scale input.
    #[test]
    fn fixed_window_is_exact() {
        let w = fixed_windows();
        let mut q = Qmf::new();
        let mut s = 1u32;
        for _ in 0..200 {
            let buf: [i32; 32] = std::array::from_fn(|_| { s = s.wrapping_mul(1103515245).wrapping_add(12345); if s & 1 == 0 { (1 << 23) - 1 } else { -(1 << 23) } });
            let (h2, off) = (q.ih2.clone(), q.off);
            let mut out = [0i32; 32];
            window_fixed::<32>(&mut q, &buf, &w.perfect, &mut out, 21);
            for i in 0..16 {
                let mut a = (h2[i] as i64) << 21;
                for jj in 0..8 {
                    let j = jj * 64;
                    a += t::FIR_32BANDS_PERFECT_FIXED[i + j] as i64 * q.ih1[(off + j + i) & 511] as i64;
                }
                assert_eq!(out[i], clip23(norm(a, 21)));
            }
        }
    }
    #[test]
    #[ignore]
    fn kernels() {
        let mut q = Qmf::new();
        let mut x = [0i32; 32];
        let mut s = 12345u32;
        let n = 200_000;
        let mut out = [0i32; 32];
        let t = std::time::Instant::now();
        for _ in 0..n {
            for v in x.iter_mut() { s = s.wrapping_mul(1103515245).wrapping_add(12345); *v = (s as i32) >> 12; }
            synth_fixed_32(&mut q, &fixed_windows().perfect, &mut out, &x);
        }
        let e = t.elapsed().as_secs_f64();
        let t2 = std::time::Instant::now();
        let mut buf = [0i32; 32];
        for _ in 0..n {
            for v in x.iter_mut() { s = s.wrapping_mul(1103515245).wrapping_add(12345); *v = (s as i32) >> 12; }
            imdct_half_32(&mut buf, &x);
            std::hint::black_box(&buf);
        }
        let e2 = t2.elapsed().as_secs_f64();
        let mut fo = [0f32; 32];
        let mut fx = [0f32; 32];
        let tw = twiddles();
        let t3 = std::time::Instant::now();
        for _ in 0..n {
            for v in fx.iter_mut() { s = s.wrapping_mul(1103515245).wrapping_add(12345); *v = ((s as i32) >> 12) as f32; }
            synth_float(&mut q, &tw.c32, 32, &t::FIR_32BANDS_PERFECT, &mut fo, &fx, 1.0);
        }
        let e3 = t3.elapsed().as_secs_f64();
        println!("fixed synth {:.1} ns/sample, int imdct {:.1} ns/sample, float synth {:.1} ns/sample {}", e * 1e9 / (n as f64 * 32.0), e2 * 1e9 / (n as f64 * 32.0), e3 * 1e9 / (n as f64 * 32.0), out[3] as f32 + fo[2]);
    }
}
