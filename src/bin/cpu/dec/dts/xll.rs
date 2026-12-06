//! The DTS-HD extension substream (EXSS) header and the XLL lossless extension (DTS-HD Master Audio): channel
//! sets with adaptive / fixed prediction, pairwise decorrelation, Rice / hybrid / linear residual codes, MSB/LSB
//! split, hierarchical downmix undo, two-band (192 kHz) assembly, and the lossy core added back where a channel is
//! coded as a residual.
use super::bits::Bits;
use super::core::{clip23, mul, norm, Core, EXSS_CORE, EXSS_LBR, EXSS_X96, EXSS_XBR, EXSS_XLL, EXSS_XXCH};
use super::tables as t;
use super::*;

type R<T = ()> = Result<T, Err>;
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Err { Invalid, Again }

const SAMPLING_FREQS: [u32; 16] = [8000, 16000, 32000, 64000, 128000, 22050, 44100, 88200, 176400, 352800, 12000, 24000, 48000, 96000, 192000, 384000];
const PBR_MAX: usize = 240 << 10;
const DECI: usize = 8; // decimator history, kept in front of every band buffer

#[derive(Default, Clone)]
pub struct Asset {
    pub asset_offset: usize,
    pub asset_size: usize,
    pub pcm_bit_res: u32,
    pub max_sample_rate: u32,
    pub nchannels_total: u32,
    pub one_to_one_map_ch_to_spkr: bool,
    pub embedded_stereo: bool,
    pub embedded_6ch: bool,
    pub spkr_mask: u32,
    pub representation_type: u32,
    pub coding_mode: u32,
    pub extension_mask: u32,
    pub core_offset: usize,
    pub core_size: usize,
    pub xbr_offset: usize,
    pub xbr_size: usize,
    pub xxch_offset: usize,
    pub xxch_size: usize,
    pub x96_offset: usize,
    pub x96_size: usize,
    pub lbr_offset: usize,
    pub lbr_size: usize,
    pub xll_offset: usize,
    pub xll_size: usize,
    pub xll_sync_present: bool,
    pub xll_delay_nframes: u32,
    pub xll_sync_offset: usize,
    pub hd_stream_id: u32,
}

#[derive(Default)]
pub struct Exss {
    exss_size_nbits: u32,
    pub exss_size: usize,
    static_fields_present: bool,
    mix_metadata_enabled: bool,
    nmixoutconfigs: usize,
    nmixoutchs: [u32; 4],
    pub asset: Asset,
}

fn count_chs_for_mask(mask: u32) -> u32 { ((mask & 0xffff) | ((mask & 0xae66) << 16)).count_ones() }

impl Exss {
    fn parse_xll_parameters(&mut self, b: &mut Bits) {
        let a = &mut self.asset;
        a.xll_size = b.get(self.exss_size_nbits) as usize + 1;
        a.xll_sync_present = b.bit();
        if a.xll_sync_present {
            b.skip(4);
            let nbits = b.get(5) + 1;
            a.xll_delay_nframes = b.get(nbits);
            a.xll_sync_offset = b.get(self.exss_size_nbits) as usize;
        } else {
            a.xll_delay_nframes = 0;
            a.xll_sync_offset = 0;
        }
    }
    fn parse_lbr_parameters(&mut self, b: &mut Bits) {
        self.asset.lbr_size = b.get(14) as usize + 1;
        if b.bit() { b.skip(2); }
    }

    fn parse_descriptor(&mut self, b: &mut Bits) -> Option<()> {
        let descr_pos = b.pos();
        let descr_size = b.get(9) as usize + 1;
        b.skip(3); // asset index
        if self.static_fields_present {
            if b.bit() { b.skip(4); }
            if b.bit() { b.skip(24); }
            if b.bit() {
                let n = b.get(10) as i64 + 1;
                if b.left() < n * 8 { return None; }
                b.skip(n as usize * 8);
            }
            let a = &mut self.asset;
            a.pcm_bit_res = b.get(5) + 1;
            a.max_sample_rate = SAMPLING_FREQS[b.get(4) as usize];
            a.nchannels_total = b.get(8) + 1;
            a.one_to_one_map_ch_to_spkr = b.bit();
            if a.one_to_one_map_ch_to_spkr {
                let mut spkr_mask_nbits = 0;
                a.embedded_stereo = a.nchannels_total > 2 && b.bit();
                a.embedded_6ch = a.nchannels_total > 6 && b.bit();
                if b.bit() {
                    spkr_mask_nbits = (b.get(2) + 1) << 2;
                    a.spkr_mask = b.get(spkr_mask_nbits);
                }
                let nsets = b.get(3) as usize;
                if nsets != 0 && spkr_mask_nbits == 0 { return None; }
                let mut nspeakers = [0u32; 8];
                for n in nspeakers[..nsets].iter_mut() { *n = count_chs_for_mask(b.get(spkr_mask_nbits)); }
                for &ns in &nspeakers[..nsets] {
                    let nch = b.get(5) + 1;
                    for _ in 0..ns {
                        let m = b.get(nch);
                        b.skip(m.count_ones() as usize * 5);
                    }
                }
            } else {
                a.embedded_stereo = false;
                a.embedded_6ch = false;
                a.spkr_mask = 0;
                a.representation_type = b.get(3);
            }
        }
        let drc = b.bit();
        if drc { b.skip(8); }
        if b.bit() { b.skip(5); }
        if drc && self.asset.embedded_stereo { b.skip(8); }
        if self.mix_metadata_enabled && b.bit() {
            b.skip(1);
            b.skip(6);
            if b.get(2) == 3 { b.skip(8); } else { b.skip(3); }
            if b.bit() {
                for i in 0..self.nmixoutconfigs { b.skip(6 * self.nmixoutchs[i] as usize); }
            } else {
                b.skip(6 * self.nmixoutconfigs);
            }
            let mut ndmix = self.asset.nchannels_total;
            if self.asset.embedded_6ch { ndmix += 6; }
            if self.asset.embedded_stereo { ndmix += 2; }
            for i in 0..self.nmixoutconfigs {
                if self.nmixoutchs[i] == 0 { return None; }
                for _ in 0..ndmix {
                    let m = b.get(self.nmixoutchs[i]);
                    b.skip(m.count_ones() as usize * 6);
                }
            }
        }
        self.asset.coding_mode = b.get(2);
        match self.asset.coding_mode {
            0 => {
                let m = b.get(12);
                self.asset.extension_mask = m;
                if m & EXSS_CORE != 0 {
                    self.asset.core_size = b.get(14) as usize + 1;
                    if b.bit() { b.skip(2); }
                }
                if m & EXSS_XBR != 0 { self.asset.xbr_size = b.get(14) as usize + 1; }
                if m & EXSS_XXCH != 0 { self.asset.xxch_size = b.get(14) as usize + 1; }
                if m & EXSS_X96 != 0 { self.asset.x96_size = b.get(12) as usize + 1; }
                if m & EXSS_LBR != 0 { self.parse_lbr_parameters(b); }
                if m & EXSS_XLL != 0 { self.parse_xll_parameters(b); }
                if m & 0x400 != 0 { b.skip(16); }
                if m & 0x800 != 0 { b.skip(16); }
            }
            1 => {
                self.asset.extension_mask = EXSS_XLL;
                self.parse_xll_parameters(b);
            }
            2 => {
                self.asset.extension_mask = EXSS_LBR;
                self.parse_lbr_parameters(b);
            }
            _ => {
                self.asset.extension_mask = 0;
                b.skip(14);
                b.skip(8);
                if b.bit() { b.skip(3); }
            }
        }
        if self.asset.extension_mask & EXSS_XLL != 0 { self.asset.hd_stream_id = b.get(3); }
        if !b.seek(descr_pos + descr_size * 8) { return None; }
        Some(())
    }

    fn set_offsets(&mut self) -> Option<()> {
        let a = &mut self.asset;
        let mut offs = a.asset_offset;
        let mut size = a.asset_size;
        let mut one = |mask: u32, sz: usize, off: &mut usize| -> Option<()> {
            if a.extension_mask & mask != 0 {
                *off = offs;
                if sz > size { return None; }
                offs += sz;
                size -= sz;
            }
            Some(())
        };
        let (mut co, mut xo, mut xxo, mut x9o, mut lo, mut llo) = (0, 0, 0, 0, 0, 0);
        one(EXSS_CORE, a.core_size, &mut co)?;
        one(EXSS_XBR, a.xbr_size, &mut xo)?;
        one(EXSS_XXCH, a.xxch_size, &mut xxo)?;
        one(EXSS_X96, a.x96_size, &mut x9o)?;
        one(EXSS_LBR, a.lbr_size, &mut lo)?;
        one(EXSS_XLL, a.xll_size, &mut llo)?;
        a.core_offset = co;
        a.xbr_offset = xo;
        a.xxch_offset = xxo;
        a.x96_offset = x9o;
        a.lbr_offset = lo;
        a.xll_offset = llo;
        Some(())
    }

    /// Parses an EXSS frame header (data starts at its sync word).
    pub fn parse(&mut self, data: &[u8]) -> Option<()> {
        let mut b = Bits::new(data);
        b.skip(32);
        b.skip(8);
        let exss_index = b.get(2);
        let wide = b.bit() as u32;
        let header_size = b.get(8 + 4 * wide) as usize + 1;
        self.exss_size_nbits = 16 + 4 * wide;
        self.exss_size = b.get(self.exss_size_nbits) as usize + 1;
        if self.exss_size > data.len() { return None; }
        self.static_fields_present = b.bit();
        let nassets;
        if self.static_fields_present {
            b.skip(2);
            b.skip(3);
            if b.bit() { b.skip(36); }
            let npresents = b.get(3) + 1;
            if npresents > 1 { return None; }
            nassets = b.get(3) + 1;
            if nassets > 1 { return None; }
            let active = b.get(exss_index + 1);
            b.skip(active.count_ones() as usize * 8);
            self.mix_metadata_enabled = b.bit();
            if self.mix_metadata_enabled {
                b.skip(2);
                let nbits = (b.get(2) + 1) << 2;
                self.nmixoutconfigs = b.get(2) as usize + 1;
                for i in 0..self.nmixoutconfigs { self.nmixoutchs[i] = count_chs_for_mask(b.get(nbits)); }
            }
        } else {
            nassets = 1;
        }
        let _ = nassets;
        let offset = header_size;
        self.asset.asset_offset = offset;
        self.asset.asset_size = b.get(self.exss_size_nbits) as usize + 1;
        if offset + self.asset.asset_size > self.exss_size { return None; }
        self.parse_descriptor(&mut b)?;
        self.set_offsets()?;
        if !b.seek(header_size * 8) { return None; }
        Some(())
    }
}

/// EXSS frame size from its first bytes (for framing), or None.
pub fn exss_frame_size(h: &[u8]) -> Option<usize> {
    if h.len() < 12 || u32::from_be_bytes(h[0..4].try_into().unwrap()) != SYNC_SUBSTREAM { return None; }
    let mut b = Bits::new(h);
    b.skip(32 + 8 + 2);
    let wide = b.bit() as u32;
    let _header = b.get(8 + 4 * wide);
    Some(b.get(16 + 4 * wide) as usize + 1)
}

// ---------- XLL

#[derive(Clone, Default)]
struct Band {
    decor_enabled: bool,
    orig_order: [usize; 8],
    decor_coeff: [i32; 4],
    adapt_pred_order: [usize; 8],
    highest_pred_order: usize,
    fixed_pred_order: [usize; 8],
    adapt_refl_coeff: [[i32; 16]; 8],
    dmix_embedded: bool,
    lsb_section_size: usize,
    nscalablelsbs: [u32; 8],
    bit_width_adjust: [u32; 8],
    msb: Vec<Vec<i32>>, // [ch][DECI + nframesamples]
    lsb: Vec<Vec<i32>>, // [ch][nframesamples] when lsb_section_size
}

#[derive(Clone, Default)]
struct ChSet {
    nchannels: usize,
    residual_encode: u32,
    pcm_bit_res: u32,
    storage_bit_res: u32,
    freq: u32,
    primary_chset: bool,
    dmix_coeffs_present: bool,
    dmix_embedded: bool,
    dmix_type: usize,
    hier_chset: bool,
    hier_ofs: usize,
    dmix_coeff: Vec<i32>,
    dmix_scale: Vec<i32>,
    dmix_scale_inv: Vec<i32>,
    ch_mask: u32,
    ch_remap: [usize; 8],
    nfreqbands: usize,
    nabits: u32,
    bands: [Band; 2],
    seg_common: bool,
    rice_code_flag: [bool; 8],
    bitalloc_hybrid_linear: [u32; 8],
    bitalloc_part_a: [u32; 8],
    bitalloc_part_b: [u32; 8],
    nsamples_part_a: [usize; 8],
    deci_history: [[i32; DECI]; 8],
    out: Vec<Vec<i32>>, // assembled two-band output
}

pub struct Xll {
    frame_size: usize,
    nchsets: usize,
    nframesegs: usize,
    nsegsamples_log2: u32,
    nsegsamples: usize,
    nframesamples: usize,
    seg_size_nbits: u32,
    band_crc_present: u32,
    scalable_lsbs: bool,
    ch_mask_nbits: u32,
    fixed_lsb_width: u32,
    chset: [ChSet; 3],
    navi: Vec<usize>,
    nfreqbands: usize,
    nchannels: usize,
    pub nreschsets: usize,
    pub nchsets_pub: usize,
    hd_stream_id: u32,
    pbr: Vec<u8>,
    pbr_length: usize,
    pbr_delay: u32,
    /// After filter(): the output speaker mask, rate, storage bits and per speaker samples (24-bit range or 16-bit).
    pub output_mask: u32,
    pub rate: u32,
    pub storage_bits: u32,
    pub nsamples: usize,
    pub out: Vec<Vec<i32>>,
}

fn get_linear(b: &mut Bits, n: u32) -> i32 {
    let v = b.get(n);
    ((v >> 1) as i32) ^ -((v & 1) as i32)
}
fn get_rice(b: &mut Bits, k: u32) -> i32 {
    let u = b.unary();
    let v = (u << k) | b.get(k);
    ((v >> 1) as i32) ^ -((v & 1) as i32)
}

impl Xll {
    pub fn new() -> Xll {
        Xll {
            frame_size: 0, nchsets: 0, nframesegs: 0, nsegsamples_log2: 0, nsegsamples: 0, nframesamples: 0,
            seg_size_nbits: 0, band_crc_present: 0, scalable_lsbs: false, ch_mask_nbits: 0, fixed_lsb_width: 0,
            chset: Default::default(), navi: Vec::new(), nfreqbands: 0, nchannels: 0, nreschsets: 0, nchsets_pub: 0, hd_stream_id: u32::MAX,
            pbr: Vec::new(), pbr_length: 0, pbr_delay: 0, output_mask: 0, rate: 0, storage_bits: 0, nsamples: 0, out: vec![Vec::new(); 32],
        }
    }
    pub fn flush(&mut self) { self.pbr_length = 0; self.pbr_delay = 0; }
    /// The first channel set's (first band's) sampling frequency.
    pub fn freq0(&self) -> u32 { self.chset[0].freq }

    fn parse_dmix_coeffs(b: &mut Bits, c: &mut ChSet) -> R {
        let m = if c.primary_chset { t::DMIX_PRIMARY_NCH[c.dmix_type] as usize } else { c.hier_ofs };
        c.dmix_coeff.clear();
        c.dmix_scale.clear();
        c.dmix_scale_inv.clear();
        for _ in 0..m {
            let mut scale_inv = 0;
            if !c.primary_chset {
                let code = b.get(9) as i32;
                let sign = (code >> 8) - 1;
                let index = ((code & 0xff) - 41) as u32 as usize;
                if index >= 201 { return Err(Err::Invalid); }
                let scale = t::DMIXTABLE[index + 41];
                scale_inv = t::INV_DMIXTABLE[index];
                c.dmix_scale.push((scale ^ sign) - sign);
                c.dmix_scale_inv.push((scale_inv ^ sign) - sign);
            }
            for _ in 0..c.nchannels {
                let code = b.get(9) as i32;
                let sign = (code >> 8) - 1;
                let index = (code & 0xff) as usize;
                if index >= 242 { return Err(Err::Invalid); }
                let mut coeff = t::DMIXTABLE[index];
                if !c.primary_chset { coeff = mul(scale_inv, coeff, 16); }
                c.dmix_coeff.push((coeff ^ sign) - sign);
            }
        }
        Ok(())
    }

    fn chs_parse_header(&mut self, b: &mut Bits, ci: usize, asset: &Asset) -> R {
        let header_pos = b.pos();
        let header_size = b.get(10) as usize + 1;
        let nchsets = self.nchsets;
        let ch_mask_nbits = self.ch_mask_nbits;
        let (p_nfreqbands, p_freq, p_pcm, p_storage) = { let p = &self.chset[0]; (p.nfreqbands, p.freq, p.pcm_bit_res, p.storage_bit_res) };
        let c = &mut self.chset[ci];
        c.nchannels = b.get(4) as usize + 1;
        if c.nchannels > 8 { return Err(Err::Invalid); }
        c.residual_encode = b.get(c.nchannels as u32);
        c.pcm_bit_res = b.get(5) + 1;
        c.storage_bit_res = b.get(5) + 1;
        if c.storage_bit_res != 16 && c.storage_bit_res != 20 && c.storage_bit_res != 24 { return Err(Err::Invalid); }
        if c.pcm_bit_res > c.storage_bit_res { return Err(Err::Invalid); }
        c.freq = SAMPLING_FREQS[b.get(4) as usize];
        if c.freq > 192000 { return Err(Err::Invalid); }
        if b.get(2) != 0 { return Err(Err::Invalid); }
        if b.get(2) != 0 { return Err(Err::Invalid); }
        if asset.one_to_one_map_ch_to_spkr {
            c.primary_chset = b.bit();
            if c.primary_chset != (ci == 0) { return Err(Err::Invalid); }
            c.dmix_coeffs_present = b.bit();
            c.dmix_embedded = c.dmix_coeffs_present && b.bit();
            if c.dmix_coeffs_present && c.primary_chset {
                c.dmix_type = b.get(3) as usize;
                if c.dmix_type >= 7 { return Err(Err::Invalid); }
            }
            c.hier_chset = b.bit();
            if !c.hier_chset && nchsets != 1 { return Err(Err::Invalid); }
            if c.dmix_coeffs_present { Self::parse_dmix_coeffs(b, c)?; }
            if !b.bit() { return Err(Err::Invalid); }
            c.ch_mask = b.get(ch_mask_nbits);
            if c.ch_mask.count_ones() as usize != c.nchannels { return Err(Err::Invalid); }
            let mut j = 0;
            for i in 0..ch_mask_nbits {
                if c.ch_mask & (1 << i) != 0 { c.ch_remap[j] = i as usize; j += 1; }
            }
        } else {
            if c.nchannels != 2 || nchsets != 1 || b.bit() { return Err(Err::Invalid); }
            c.primary_chset = true;
            c.dmix_coeffs_present = false;
            c.dmix_embedded = false;
            c.hier_chset = false;
            c.ch_mask = M_L | M_R;
            c.ch_remap[0] = SP_L;
            c.ch_remap[1] = SP_R;
        }
        if c.freq > 96000 {
            if b.bit() { return Err(Err::Invalid); }
            c.nfreqbands = 2;
        } else {
            c.nfreqbands = 1;
        }
        c.freq >>= c.nfreqbands - 1;
        if ci != 0 && (c.nfreqbands != p_nfreqbands || c.freq != p_freq || c.pcm_bit_res != p_pcm || c.storage_bit_res != p_storage) {
            return Err(Err::Invalid);
        }
        c.nabits = if c.storage_bit_res > 16 { 5 } else if c.storage_bit_res > 8 { 4 } else { 3 };
        if (nchsets > 1 || c.nfreqbands > 1) && c.nabits < 5 { c.nabits += 1; }
        for band in 0..c.nfreqbands {
            let nch = c.nchannels;
            let dmix_embedded = c.dmix_embedded;
            let bd = &mut c.bands[band];
            bd.decor_enabled = b.bit();
            if bd.decor_enabled && nch > 1 {
                let ch_nbits = 32 - ((nch - 1) as u32).leading_zeros(); // ceil(log2(nch))
                for i in 0..nch {
                    bd.orig_order[i] = b.get(ch_nbits) as usize;
                    if bd.orig_order[i] >= nch { return Err(Err::Invalid); }
                }
                for i in 0..nch / 2 { bd.decor_coeff[i] = if b.bit() { get_linear(b, 7) } else { 0 }; }
            } else {
                for i in 0..nch { bd.orig_order[i] = i; }
                for i in 0..nch / 2 { bd.decor_coeff[i] = 0; }
            }
            bd.highest_pred_order = 0;
            for i in 0..nch {
                bd.adapt_pred_order[i] = b.get(4) as usize;
                bd.highest_pred_order = bd.highest_pred_order.max(bd.adapt_pred_order[i]);
            }
            if bd.highest_pred_order > self.nsegsamples { return Err(Err::Invalid); }
            for i in 0..nch { bd.fixed_pred_order[i] = if bd.adapt_pred_order[i] != 0 { 0 } else { b.get(2) as usize }; }
            for i in 0..nch {
                for j in 0..bd.adapt_pred_order[i] {
                    let k = get_linear(b, 8);
                    if k == -128 { return Err(Err::Invalid); }
                    bd.adapt_refl_coeff[i][j] = if k < 0 { -t::XLL_REFL_COEFF[(-k) as usize] } else { t::XLL_REFL_COEFF[k as usize] };
                }
            }
            bd.dmix_embedded = dmix_embedded && (band == 0 || b.bit());
            if (band == 0 && self.scalable_lsbs) || (band != 0 && b.bit()) {
                bd.lsb_section_size = b.get(self.seg_size_nbits) as usize;
                if bd.lsb_section_size > self.frame_size { return Err(Err::Invalid); }
                if bd.lsb_section_size != 0 && (self.band_crc_present > 2 || (band == 0 && self.band_crc_present > 1)) { bd.lsb_section_size += 2; }
                for i in 0..nch {
                    bd.nscalablelsbs[i] = b.get(4);
                    if bd.nscalablelsbs[i] != 0 && bd.lsb_section_size == 0 { return Err(Err::Invalid); }
                }
            } else {
                bd.lsb_section_size = 0;
                for i in 0..nch { bd.nscalablelsbs[i] = 0; }
            }
            if (band == 0 && self.scalable_lsbs) || (band != 0 && b.bit()) {
                for i in 0..nch { bd.bit_width_adjust[i] = b.get(4); }
            } else {
                for i in 0..nch { bd.bit_width_adjust[i] = 0; }
            }
        }
        if !b.seek(header_pos + header_size * 8) { return Err(Err::Invalid); }
        Ok(())
    }

    fn chs_alloc(&mut self, ci: usize) {
        let n = self.nframesamples;
        let c = &mut self.chset[ci];
        for band in 0..c.nfreqbands {
            let nch = c.nchannels;
            let bd = &mut c.bands[band];
            bd.msb.resize(nch.max(bd.msb.len()), Vec::new());
            for v in bd.msb.iter_mut() { if v.len() != DECI + n { *v = vec![0; DECI + n]; } }
            if bd.lsb_section_size != 0 {
                bd.lsb.resize(nch.max(bd.lsb.len()), Vec::new());
                for v in bd.lsb.iter_mut() { if v.len() != n { *v = vec![0; n]; } }
            }
        }
    }

    fn chs_parse_band_data(&mut self, b: &mut Bits, ci: usize, band: usize, seg: usize, band_data_end: usize) -> R {
        let nsegsamples = self.nsegsamples;
        let nsl2 = self.nsegsamples_log2;
        let c = &mut self.chset[ci];
        let nch = c.nchannels;
        if !(seg != 0 && b.bit()) {
            c.seg_common = b.bit();
            let k = if c.seg_common { 1 } else { nch };
            for i in 0..k {
                c.rice_code_flag[i] = b.bit();
                c.bitalloc_hybrid_linear[i] = if !c.seg_common && c.rice_code_flag[i] && b.bit() { b.get(c.nabits) + 1 } else { 0 };
            }
            for i in 0..k {
                if seg == 0 {
                    c.bitalloc_part_a[i] = b.get(c.nabits);
                    if !c.rice_code_flag[i] && c.bitalloc_part_a[i] != 0 { c.bitalloc_part_a[i] += 1; }
                    c.nsamples_part_a[i] = if !c.seg_common { c.bands[band].adapt_pred_order[i] } else { c.bands[band].highest_pred_order };
                } else {
                    c.bitalloc_part_a[i] = 0;
                    c.nsamples_part_a[i] = 0;
                }
                c.bitalloc_part_b[i] = b.get(c.nabits);
                if !c.rice_code_flag[i] && c.bitalloc_part_b[i] != 0 { c.bitalloc_part_b[i] += 1; }
            }
        }
        for i in 0..nch {
            let k = if c.seg_common { 0 } else { i };
            let na = c.nsamples_part_a[k].min(nsegsamples);
            let nb = nsegsamples - na;
            let start = DECI + seg * nsegsamples;
            let buf = &mut c.bands[band].msb[i][start..start + nsegsamples];
            if b.left() < 0 { return Err(Err::Invalid); }
            let (pa, pb) = buf.split_at_mut(na);
            if !c.rice_code_flag[k] {
                let n = c.bitalloc_part_a[k];
                for x in pa.iter_mut() { *x = if n == 0 { 0 } else { get_linear(b, n) }; }
                let n = c.bitalloc_part_b[k];
                for x in pb.iter_mut() { *x = if n == 0 { 0 } else { get_linear(b, n) }; }
            } else {
                let ka = c.bitalloc_part_a[k];
                for x in pa.iter_mut() {
                    if b.left() <= ka as i64 { return Err(Err::Invalid); }
                    *x = get_rice(b, ka);
                }
                let kb = c.bitalloc_part_b[k];
                if c.bitalloc_hybrid_linear[k] != 0 {
                    let niso = b.get(nsl2) as usize;
                    pb.iter_mut().for_each(|x| *x = 0);
                    for _ in 0..niso {
                        let loc = b.get(nsl2) as usize;
                        if loc >= nb { return Err(Err::Invalid); }
                        pb[loc] = -1;
                    }
                    let hl = c.bitalloc_hybrid_linear[k];
                    for x in pb.iter_mut() {
                        *x = if *x != 0 { get_linear(b, hl) } else { get_rice(b, kb) };
                    }
                } else {
                    for x in pb.iter_mut() {
                        if b.left() <= kb as i64 { return Err(Err::Invalid); }
                        *x = get_rice(b, kb);
                    }
                }
            }
        }
        if seg == 0 && band == 1 {
            let nbits = b.get(5) + 1;
            for i in 0..nch {
                for j in 1..DECI { c.deci_history[i][j] = b.gets(nbits); }
            }
        }
        let bd = &mut c.bands[band];
        if bd.lsb_section_size != 0 {
            if band_data_end < bd.lsb_section_size * 8 || !b.seek(band_data_end - bd.lsb_section_size * 8) { return Err(Err::Invalid); }
            for i in 0..nch {
                if bd.nscalablelsbs[i] != 0 {
                    let n = bd.nscalablelsbs[i];
                    for x in bd.lsb[i][seg * nsegsamples..(seg + 1) * nsegsamples].iter_mut() { *x = b.get(n) as i32; }
                }
            }
        }
        if !b.seek(band_data_end) { return Err(Err::Invalid); }
        Ok(())
    }

    fn chs_clear_band_data(&mut self, ci: usize, band: usize, seg: Option<usize>) {
        let (offset, n) = match seg { None => (0, self.nframesamples), Some(s) => (s * self.nsegsamples, self.nsegsamples) };
        let c = &mut self.chset[ci];
        let nch = c.nchannels;
        let bd = &mut c.bands[band];
        for i in 0..nch {
            if let Some(v) = bd.msb.get_mut(i) { for x in v[DECI + offset..DECI + offset + n].iter_mut() { *x = 0; } }
            if bd.lsb_section_size != 0 { if let Some(v) = bd.lsb.get_mut(i) { for x in v[offset..offset + n].iter_mut() { *x = 0; } } }
        }
        if seg.map_or(true, |s| s == 0) && band != 0 { c.deci_history = [[0; DECI]; 8]; }
        if seg.is_none() {
            bd.nscalablelsbs = [0; 8];
            bd.bit_width_adjust = [0; 8];
        }
    }

    fn parse_common_header(&mut self, b: &mut Bits) -> R {
        if b.get(32) != SYNC_XLL { return Err(Err::Again); }
        let ver = b.get(4) + 1;
        if ver > 1 { return Err(Err::Invalid); }
        let header_size = b.get(8) as usize + 1;
        let fs_nbits = b.get(5) + 1;
        let fs = b.get(fs_nbits) as usize;
        if fs >= PBR_MAX { return Err(Err::Invalid); }
        self.frame_size = fs + 1;
        self.nchsets = b.get(4) as usize + 1;
        if self.nchsets > 3 { return Err(Err::Invalid); }
        let nfs_log2 = b.get(4);
        self.nframesegs = 1 << nfs_log2;
        if self.nframesegs > 1024 { return Err(Err::Invalid); }
        self.nsegsamples_log2 = b.get(4);
        if self.nsegsamples_log2 == 0 { return Err(Err::Invalid); }
        self.nsegsamples = 1 << self.nsegsamples_log2;
        if self.nsegsamples > 512 { return Err(Err::Invalid); }
        let nfr_log2 = self.nsegsamples_log2 + nfs_log2;
        self.nframesamples = 1 << nfr_log2;
        if self.nframesamples > 65536 { return Err(Err::Invalid); }
        self.seg_size_nbits = b.get(5) + 1;
        self.band_crc_present = b.get(2);
        self.scalable_lsbs = b.bit();
        self.ch_mask_nbits = b.get(5) + 1;
        self.fixed_lsb_width = if self.scalable_lsbs { b.get(4) } else { 0 };
        if !b.seek(header_size * 8) { return Err(Err::Invalid); }
        Ok(())
    }

    fn is_hier_dmix(&self, ci: usize) -> bool { let c = &self.chset[ci]; !c.primary_chset && c.dmix_embedded && c.hier_chset }
    fn next_hier_dmix(&self, ci: usize) -> Option<usize> {
        if self.chset[ci].hier_chset {
            for o in ci + 1..self.nchsets { if self.is_hier_dmix(o) { return Some(o); } }
        }
        None
    }

    fn parse_sub_headers(&mut self, b: &mut Bits, asset: &Asset) -> R {
        self.nfreqbands = 0;
        self.nchannels = 0;
        self.nreschsets = 0;
        for ci in 0..self.nchsets {
            self.chset[ci].hier_ofs = self.nchannels;
            self.chs_parse_header(b, ci, asset)?;
            let c = &self.chset[ci];
            self.nfreqbands = self.nfreqbands.max(c.nfreqbands);
            if c.hier_chset { self.nchannels += c.nchannels; }
            if c.residual_encode != (1 << c.nchannels) - 1 { self.nreschsets += 1; }
        }
        // pre-scale the downmix coefficients of the non-primary channel sets
        for ci in (1..self.nchsets).rev() {
            if self.is_hier_dmix(ci) {
                if let Some(o) = self.next_hier_dmix(ci) {
                    let (os, osi) = (self.chset[o].dmix_scale.clone(), self.chset[o].dmix_scale_inv.clone());
                    let c = &mut self.chset[ci];
                    let nch = c.nchannels;
                    for i in 0..c.hier_ofs {
                        let (scale, scale_inv) = (*os.get(i).unwrap_or(&0), *osi.get(i).unwrap_or(&0));
                        if let Some(v) = c.dmix_scale.get_mut(i) { *v = mul(*v, scale, 15); }
                        if let Some(v) = c.dmix_scale_inv.get_mut(i) { *v = mul(*v, scale_inv, 16); }
                        for j in 0..nch {
                            if let Some(v) = c.dmix_coeff.get_mut(i * nch + j) {
                                let coeff = mul(*v, scale_inv, 16);
                                *v = mul(coeff, *os.get(c.hier_ofs + j).unwrap_or(&0), 15);
                            }
                        }
                    }
                }
            }
        }
        self.nchsets_pub = self.nchsets;
        Ok(())
    }

    fn parse_navi(&mut self, b: &mut Bits) -> R {
        let n = self.nfreqbands * self.nframesegs * self.nchsets;
        if n > 1024 { return Err(Err::Invalid); }
        self.navi.clear();
        for band in 0..self.nfreqbands {
            for _seg in 0..self.nframesegs {
                for ci in 0..self.nchsets {
                    let mut size = 0;
                    if self.chset[ci].nfreqbands > band {
                        size = b.get(self.seg_size_nbits) as usize;
                        if size >= self.frame_size { return Err(Err::Invalid); }
                        size += 1;
                    }
                    self.navi.push(size);
                }
            }
        }
        b.align(8);
        b.skip(16);
        Ok(())
    }

    fn parse_band_data(&mut self, b: &mut Bits) -> R {
        for ci in 0..self.nchsets { self.chs_alloc(ci); }
        let mut navi_pos = b.pos();
        let mut k = 0;
        for band in 0..self.nfreqbands {
            for seg in 0..self.nframesegs {
                for ci in 0..self.nchsets {
                    if self.chset[ci].nfreqbands > band {
                        navi_pos += self.navi[k] * 8;
                        if navi_pos > b.size() { return Err(Err::Invalid); }
                        if self.chs_parse_band_data(b, ci, band, seg, navi_pos).is_err() {
                            self.chs_clear_band_data(ci, band, Some(seg));
                        }
                        b.set_pos(navi_pos);
                    }
                    k += 1;
                }
            }
        }
        Ok(())
    }

    fn parse_frame(&mut self, data: &[u8], asset: &Asset) -> R {
        let mut b = Bits::new(data);
        self.parse_common_header(&mut b)?;
        self.parse_sub_headers(&mut b, asset)?;
        self.parse_navi(&mut b)?;
        self.parse_band_data(&mut b)?;
        if !b.seek(self.frame_size * 8) { return Err(Err::Invalid); }
        Ok(())
    }

    fn copy_to_pbr(&mut self, data: &[u8], delay: u32) -> R {
        if data.len() > PBR_MAX { return Err(Err::Invalid); }
        self.pbr.clear();
        self.pbr.extend_from_slice(data);
        self.pbr_length = data.len();
        self.pbr_delay = delay;
        Ok(())
    }

    fn parse_no_pbr(&mut self, data: &[u8], asset: &Asset) -> R {
        let mut data = data;
        let mut r = self.parse_frame(data, asset);
        if r == Err(Err::Again) && asset.xll_sync_present && asset.xll_sync_offset < data.len() {
            data = &data[asset.xll_sync_offset..];
            if asset.xll_delay_nframes > 0 {
                self.copy_to_pbr(data, asset.xll_delay_nframes)?;
                return Err(Err::Again);
            }
            r = self.parse_frame(data, asset);
        }
        r?;
        if self.frame_size > data.len() { return Err(Err::Invalid); }
        if self.frame_size < data.len() { self.copy_to_pbr(&data[self.frame_size..], 0)?; }
        Ok(())
    }

    fn parse_pbr(&mut self, data: &[u8], asset: &Asset) -> R {
        let r = (|| -> R {
            if data.len() > PBR_MAX - self.pbr_length { return Err(Err::Invalid); }
            self.pbr.truncate(self.pbr_length);
            self.pbr.extend_from_slice(data);
            self.pbr_length += data.len();
            if self.pbr_delay > 0 {
                self.pbr_delay -= 1;
                if self.pbr_delay != 0 { return Err(Err::Again); }
            }
            let buf = std::mem::take(&mut self.pbr);
            let r = self.parse_frame(&buf[..self.pbr_length], asset);
            self.pbr = buf;
            r?;
            if self.frame_size > self.pbr_length { return Err(Err::Invalid); }
            if self.frame_size == self.pbr_length {
                self.pbr_length = 0;
                self.pbr_delay = 0;
            } else {
                self.pbr_length -= self.frame_size;
                self.pbr.copy_within(self.frame_size..self.frame_size + self.pbr_length, 0);
                self.pbr.truncate(self.pbr_length);
            }
            Ok(())
        })();
        if let Err(e) = r {
            if e == Err::Again && self.pbr_delay > 0 { return r; }
            self.pbr_length = 0;
            self.pbr_delay = 0;
        }
        r
    }

    /// Parses the XLL part of an EXSS frame.
    pub fn parse(&mut self, exss: &[u8], asset: &Asset) -> R {
        if self.hd_stream_id != asset.hd_stream_id {
            self.pbr_length = 0;
            self.pbr_delay = 0;
            self.hd_stream_id = asset.hd_stream_id;
        }
        let data = exss.get(asset.xll_offset..asset.xll_offset + asset.xll_size).ok_or(Err::Invalid)?;
        if self.pbr_length != 0 { self.parse_pbr(data, asset) } else { self.parse_no_pbr(data, asset) }
    }

    fn get_lsb_width(&self, ci: usize, band: usize, ch: usize) -> u32 {
        let bd = &self.chset[ci].bands[band];
        let adj = bd.bit_width_adjust[ch];
        let shift = bd.nscalablelsbs[ch];
        if self.fixed_lsb_width != 0 { self.fixed_lsb_width } else if shift != 0 && adj != 0 { shift + adj - 1 } else { shift + adj }
    }

    fn chs_filter_band_data(&mut self, ci: usize, band: usize) {
        let n = self.nframesamples;
        let c = &mut self.chset[ci];
        let nch = c.nchannels;
        let bd = &mut c.bands[band];
        for i in 0..nch {
            let buf = &mut bd.msb[i][DECI..DECI + n];
            let order = bd.adapt_pred_order[i];
            if order > 0 {
                let mut coeff = [0i32; 16];
                for j in 0..order {
                    let rc = bd.adapt_refl_coeff[i][j];
                    for k in 0..(j + 1) / 2 {
                        let t1 = coeff[k];
                        let t2 = coeff[j - k - 1];
                        coeff[k] = t1.wrapping_add(mul(rc, t2, 16));
                        coeff[j - k - 1] = t2.wrapping_add(mul(rc, t1, 16));
                    }
                    coeff[j] = rc;
                }
                if n > order {
                    for j in 0..n - order {
                        let mut err = 0i64;
                        for k in 0..order { err += buf[j + k] as i64 * coeff[order - k - 1] as i64; }
                        buf[j + order] = buf[j + order].wrapping_sub(clip23(norm(err, 16)));
                    }
                }
            } else {
                for _ in 0..bd.fixed_pred_order[i] {
                    for k in 1..n { buf[k] = buf[k].wrapping_add(buf[k - 1]); }
                }
            }
        }
        if bd.decor_enabled {
            for i in 0..nch / 2 {
                let coeff = bd.decor_coeff[i];
                if coeff != 0 {
                    let (l, r) = bd.msb.split_at_mut(i * 2 + 1);
                    let (src, dst) = (&l[i * 2], &mut r[0]);
                    for k in DECI..DECI + n {
                        dst[k] = dst[k].wrapping_add((src[k].wrapping_mul(coeff).wrapping_add(4)) >> 3);
                    }
                }
            }
            let tmp: Vec<Vec<i32>> = bd.msb.drain(..nch).collect();
            let mut slots: Vec<Option<Vec<i32>>> = vec![None; nch];
            let mut rest: Vec<Vec<i32>> = Vec::new();
            for (i, v) in tmp.into_iter().enumerate() {
                let o = bd.orig_order[i];
                if slots[o].is_none() { slots[o] = Some(v); } else { rest.push(v); }
            }
            // orig_order is a permutation in valid streams; a repeated index leaves a slot to fill with a spare buffer
            let mut fixed: Vec<Vec<i32>> = slots.into_iter().map(|s| s.unwrap_or_else(|| rest.pop().unwrap_or_else(|| vec![0; DECI + n]))).collect();
            fixed.extend(bd.msb.drain(..));
            bd.msb = fixed;
        }
    }

    fn chs_assemble_msbs_lsbs(&mut self, ci: usize, band: usize) {
        let n = self.nframesamples;
        for ch in 0..self.chset[ci].nchannels {
            let shift = self.get_lsb_width(ci, band, ch);
            if shift == 0 { continue; }
            let bd = &mut self.chset[ci].bands[band];
            let m = 1i32.wrapping_shl(shift);
            if bd.nscalablelsbs[ch] != 0 && bd.lsb.len() > ch {
                let adj = bd.bit_width_adjust[ch];
                let (msb, lsb) = (&mut bd.msb[ch], &bd.lsb[ch]);
                for k in 0..n { msb[DECI + k] = msb[DECI + k].wrapping_mul(m).wrapping_add(lsb[k].wrapping_shl(adj)); }
            } else {
                for x in bd.msb[ch][DECI..DECI + n].iter_mut() { *x = x.wrapping_mul(m); }
            }
        }
    }

    fn chs_assemble_freq_bands(&mut self, ci: usize) {
        let n = self.nframesamples;
        let c = &mut self.chset[ci];
        let co = &t::XLL_BAND_COEFF;
        c.out.resize(c.nchannels.max(c.out.len()), Vec::new());
        for ch in 0..c.nchannels {
            let (b0, b1) = { let (x, y) = c.bands.split_at_mut(1); (&mut x[0].msb[ch], &mut y[0].msb[ch]) };
            b0[..DECI].copy_from_slice(&c.deci_history[ch]);
            // filter0 / filter1 on src0 = band0 (shifting back through the history), src1 = band1
            let f0 = |d: &mut [i32], doff: usize, s: &[i32], soff: usize, cf: i32| { for i in 0..n { d[doff + i] = d[doff + i].wrapping_sub(mul(s[soff + i], cf, 22)); } };
            let f1 = |d: &mut [i32], doff: usize, s: &[i32], soff: usize, cf: i32| { for i in 0..n { d[doff + i] = d[doff + i].wrapping_sub(mul(s[soff + i], cf, 23)); } };
            let mut s0 = DECI; // index of src0 in b0
            let s1 = DECI;
            f0(b0, s0, b1, s1, co[0]);
            f0(b1, s1, b0, s0, co[1]);
            f0(b0, s0, b1, s1, co[2]);
            f0(b1, s1, b0, s0, co[3]);
            for i in 0..8 {
                f1(b0, s0, b1, s1, co[i + 4]);
                f1(b1, s1, b0, s0, co[i + 12]);
                f1(b0, s0, b1, s1, co[i + 4]);
                s0 -= 1;
            }
            let o = &mut c.out[ch];
            o.clear();
            o.reserve(2 * n);
            for i in 0..n {
                o.push(b1[s1 + i]);
                o.push(b0[s0 + 1 + i]);
            }
        }
    }

    fn undo_down_mix(&mut self, o: usize, band: usize) {
        let n = self.nframesamples;
        let coeffs = self.chset[o].dmix_coeff.clone();
        let onch = self.chset[o].nchannels;
        let hier_ofs = self.chset[o].hier_ofs;
        let src: Vec<Vec<i32>> = self.chset[o].bands[band].msb[..onch].to_vec();
        let src_hist = self.chset[o].deci_history;
        let mut k = 0usize;
        let mut nchannels = 0;
        for ci in 0..self.nchsets {
            if ci == o { break; }
            if !self.chset[ci].hier_chset { continue; }
            let c = &mut self.chset[ci];
            for j in 0..c.nchannels {
                for kk in 0..onch {
                    let coeff = *coeffs.get(k).unwrap_or(&0);
                    k += 1;
                    if coeff != 0 {
                        let d = &mut c.bands[band].msb[j];
                        for i in 0..n { d[DECI + i] = d[DECI + i].wrapping_sub(mul(src[kk][DECI + i], coeff, 15)); }
                        if band != 0 {
                            for i in 0..DECI { c.deci_history[j][i] = c.deci_history[j][i].wrapping_sub(mul(src_hist[kk][i], coeff, 15)); }
                        }
                    }
                }
            }
            nchannels += c.nchannels;
            if nchannels >= hier_ofs { break; }
        }
    }

    /// Reconstructs the frame into `out` / `output_mask` / `rate`. `core` is the fixed point core of the same frame
    /// (filtered) when the stream has one; `recovery` forces lossy (core) output for residual channels.
    pub fn filter(&mut self, core: Option<&Core>, recovery: bool) -> R {
        let n = self.nframesamples;
        if recovery {
            for ci in 0..self.nchsets {
                let nb = self.chset[ci].nfreqbands;
                for band in 0..nb { self.chs_clear_band_data(ci, band, None); }
                let c = &mut self.chset[ci];
                for ch in 0..c.nchannels {
                    if c.residual_encode & (1 << ch) == 0 { continue; }
                    if core.map_or(true, |k| k.map_spkr(c.ch_remap[ch]).is_none()) { continue; }
                    c.residual_encode &= !(1 << ch);
                }
                if !c.primary_chset { c.dmix_embedded = false; }
            }
            self.scalable_lsbs = false;
            self.fixed_lsb_width = 0;
        }
        // speaker -> (chset, index in chset or assembled buffer)
        let mut map: Vec<Option<(usize, usize)>> = vec![None; 32];
        self.output_mask = 0;
        for ci in 0..self.nchsets {
            self.chs_filter_band_data(ci, 0);
            let c = &self.chset[ci];
            if c.residual_encode != (1 << c.nchannels) - 1 { self.combine_residual(ci, core)?; }
            if self.scalable_lsbs { self.chs_assemble_msbs_lsbs(ci, 0); }
            if self.chset[ci].nfreqbands > 1 {
                self.chs_filter_band_data(ci, 1);
                self.chs_assemble_msbs_lsbs(ci, 1);
            }
            self.output_mask |= self.chset[ci].ch_mask;
        }
        for ci in 1..self.nchsets {
            if !self.is_hier_dmix(ci) { continue; }
            for band in 0..self.chset[ci].nfreqbands {
                if self.chset[ci].bands[band].dmix_embedded { self.undo_down_mix(ci, band); }
            }
        }
        if self.nfreqbands > 1 {
            for ci in 0..self.nchsets { self.chs_assemble_freq_bands(ci); }
        }
        for ci in 0..self.nchsets {
            let c = &self.chset[ci];
            for i in 0..c.nchannels { map[c.ch_remap[i]] = Some((ci, i)); }
        }
        let p = &self.chset[0];
        self.rate = p.freq << (self.nfreqbands - 1);
        let (shift, s16) = match p.storage_bit_res { 16 => (16 - p.pcm_bit_res, true), _ => (24 - p.pcm_bit_res, false) };
        self.storage_bits = if s16 { 16 } else { 24 };
        let ns = n << (self.nfreqbands - 1);
        self.nsamples = ns;
        for spkr in 0..32 {
            let o = &mut self.out[spkr];
            o.clear();
            if self.output_mask & (1 << spkr) == 0 { continue; }
            let Some((ci, i)) = map[spkr] else { o.resize(ns, 0); continue };
            let c = &self.chset[ci];
            let src: &[i32] = if self.nfreqbands > 1 { &c.out[i] } else { &c.bands[0].msb[i][DECI..DECI + n] };
            let m = 1i32 << shift;
            if s16 {
                o.extend(src.iter().map(|&x| x.wrapping_mul(m).clamp(-32768, 32767)));
            } else {
                o.extend(src.iter().map(|&x| clip23(x.wrapping_mul(m))));
            }
        }
        Ok(())
    }

    fn combine_residual(&mut self, ci: usize, core: Option<&Core>) -> R {
        let core = core.ok_or(Err::Invalid)?;
        let n = self.nframesamples;
        if self.chset[ci].freq != core.output_rate || n != core.npcmsamples { return Err(Err::Invalid); }
        let o = self.next_hier_dmix(ci);
        for ch in 0..self.chset[ci].nchannels {
            let c = &self.chset[ci];
            if c.residual_encode & (1 << ch) != 0 { continue; }
            let spkr = core.map_spkr(c.ch_remap[ch]).ok_or(Err::Invalid)?;
            let shift = 24 - c.pcm_bit_res as i32 + self.get_lsb_width(ci, 0, ch) as i32;
            if shift > 24 { return Err(Err::Invalid); }
            let round = if shift > 0 { 1 << (shift - 1) } else { 0 };
            let src = &core.out[spkr];
            if src.len() < n { return Err(Err::Invalid); }
            let scale_inv = o.map(|o| *self.chset[o].dmix_scale_inv.get(c.hier_ofs + ch).unwrap_or(&0));
            let dst = &mut self.chset[ci].bands[0].msb[ch];
            match scale_inv {
                Some(si) => for k in 0..n { dst[DECI + k] = dst[DECI + k].wrapping_add(clip23((mul(src[k], si, 16).wrapping_add(round)) >> shift)); },
                None => for k in 0..n { dst[DECI + k] = dst[DECI + k].wrapping_add((src[k].wrapping_add(round)) >> shift); },
            }
        }
        Ok(())
    }
}
