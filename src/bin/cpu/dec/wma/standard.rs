//! WMA Standard: version 1 (0x0160) and version 2 (0x0161). An MDCT codec with one to five block sizes per frame,
//! exponents (a spectral envelope coded as LSPs or as Huffman-coded steps), run/level-coded coefficients, noise
//! substitution in the high bands, and mid/side stereo. Frames are packed into fixed-size superframes, and with the
//! bit reservoir a frame may start in one superframe and end in the next.
//!
//! The behaviour follows FFmpeg's reverse-engineered decoder (wmadec.c / wma.c), including its corner cases, so the
//! output agrees with it to float rounding.
use super::bits::{sine_window, Gb, Imdct, Vlc};
use super::tab_std as t;

const BLOCK_MIN_BITS: u32 = 7;
const BLOCK_MAX_SIZE: usize = 2048;
const BLOCK_NB_SIZES: usize = 5;
const HIGH_BAND_MAX_SIZE: usize = 16;
const NB_LSP_COEFS: usize = 10;
const MAX_SUPERFRAME: usize = 32768;
const NOISE_TAB_SIZE: usize = 8192;
const LSP_POW_BITS: u32 = 7;
const VLCBITS: u32 = 9;

const CRITICAL_FREQS: [u32; 25] = [
    100, 200, 300, 400, 510, 630, 770, 920, 1080, 1270, 1480, 1720, 2000, 2320, 2700, 3150, 3700, 4400, 5300, 6400,
    7700, 9500, 12000, 15500, 24500,
];

/// log2 of the frame length for a rate (shared with WMA Pro, `version` 3, whose decode flags adjust it).
pub fn frame_len_bits(rate: u32, version: u32, flags: u32) -> u32 {
    let mut b = if rate <= 16000 {
        9
    } else if rate <= 22050 || (rate <= 32000 && version == 1) {
        10
    } else if rate <= 48000 || version < 3 {
        11
    } else if rate <= 96000 {
        12
    } else {
        13
    };
    if version == 3 {
        match flags & 6 {
            2 => b += 1,
            4 => b -= 1,
            6 => b -= 2,
            _ => {}
        }
    }
    b
}

struct CoefTable {
    vlc: Vlc,
    run: Vec<u16>,
    level: Vec<f32>,
}

fn coef_table(k: usize) -> CoefTable {
    let (codes, bits, levels): (&[u32], &[u8], &[u16]) = match k {
        0 => (&t::COEF0_HUFFCODES, &t::COEF0_HUFFBITS, &t::LEVELS0),
        1 => (&t::COEF1_HUFFCODES, &t::COEF1_HUFFBITS, &t::LEVELS1),
        2 => (&t::COEF2_HUFFCODES, &t::COEF2_HUFFBITS, &t::LEVELS2),
        3 => (&t::COEF3_HUFFCODES, &t::COEF3_HUFFBITS, &t::LEVELS3),
        4 => (&t::COEF4_HUFFCODES, &t::COEF4_HUFFBITS, &t::LEVELS4),
        _ => (&t::COEF5_HUFFCODES, &t::COEF5_HUFFBITS, &t::LEVELS5),
    };
    let n = bits.len();
    let c: Vec<(u32, u8, i32)> = (0..n).map(|i| (codes[i], bits[i], i as i32)).collect();
    let vlc = Vlc::new(&c, VLCBITS);
    let mut run = vec![0u16; n];
    let mut level = vec![0f32; n];
    let (mut i, mut lv, mut k) = (2usize, 1u32, 0usize);
    while i < n {
        let l = *levels.get(k).unwrap_or(&1) as usize;
        k += 1;
        for j in 0..l {
            if i >= n { break; }
            run[i] = j as u16;
            level[i] = lv as f32;
            i += 1;
        }
        lv += 1;
    }
    CoefTable { vlc, run, level }
}

/// An uncompressed coefficient (WMA Pro's escape): 8, 16, 24 or 31 bits.
pub fn large_val(g: &mut Gb) -> u32 {
    let mut n = 8;
    if g.bit() {
        n += 8;
        if g.bit() {
            n += 8;
            if g.bit() { n += 7; }
        }
    }
    g.get(n)
}

/// Run/level-coded coefficients into `ptr` from `offset` up to `num`. `pro`: WMA Pro's escape coding. Err on an
/// overflow or a broken escape.
#[allow(clippy::too_many_arguments)]
pub fn run_level(g: &mut Gb, vlc: &Vlc, level: &[f32], run: &[u16], pro: bool, ptr: &mut [f32], mut offset: usize, num: usize, block_len: usize, frame_len_bits: u32, coef_nb_bits: u32) -> Result<(), ()> {
    let mask = block_len - 1;
    while offset < num {
        let code = vlc.read(g);
        if code > 1 {
            let c = code as usize;
            offset += run[c] as usize;
            let v = level[c];
            ptr[offset & mask] = if g.bit() { v } else { -v };
        } else if code == 1 {
            break;
        } else {
            let lvl;
            if !pro {
                lvl = g.get(coef_nb_bits) as i32;
                offset += g.get(frame_len_bits) as usize;
            } else {
                lvl = large_val(g) as i32;
                if g.bit() {
                    if g.bit() {
                        if g.bit() { return Err(()); }
                        offset += g.get(frame_len_bits) as usize + 4;
                    } else {
                        offset += g.get(2) as usize + 1;
                    }
                }
            }
            let sign = g.get(1) as i32 - 1;
            ptr[offset & mask] = ((lvl ^ sign) - sign) as f32;
        }
        offset += 1;
    }
    if offset > num { return Err(()); }
    Ok(())
}

pub struct WmaStd {
    version: u32,
    pub nch: usize,
    pub frame_len: usize,
    frame_len_bits: u32,
    nb_block_sizes: usize,
    block_align: usize,
    use_exp_vlc: bool,
    use_bit_reservoir: bool,
    use_variable_block_len: bool,
    use_noise_coding: bool,
    byte_offset_bits: u32,
    exponent_bands: [[u16; 25]; BLOCK_NB_SIZES],
    high_band_start: [usize; BLOCK_NB_SIZES],
    coefs_start: usize,
    coefs_end: [usize; BLOCK_NB_SIZES],
    exponent_high_sizes: [usize; BLOCK_NB_SIZES],
    exponent_high_bands: [[usize; HIGH_BAND_MAX_SIZE]; BLOCK_NB_SIZES],
    exp_vlc: Option<Vlc>,
    hgain_vlc: Option<Vlc>,
    coef: [CoefTable; 2],
    pow_tab: Vec<f32>,
    // block state
    reset_block_lengths: bool,
    block_len_bits: u32,
    next_block_len_bits: u32,
    prev_block_len_bits: u32,
    block_len: usize,
    block_pos: usize,
    ms_stereo: bool,
    channel_coded: [bool; 2],
    exponents_bsize: [u32; 2],
    exponents: [Vec<f32>; 2],
    max_exponent: [f32; 2],
    exponents_initialized: [bool; 2],
    high_band_coded: [[bool; HIGH_BAND_MAX_SIZE]; 2],
    high_band_values: [[i32; HIGH_BAND_MAX_SIZE]; 2],
    coefs1: [Vec<f32>; 2],
    coefs: [Vec<f32>; 2],
    output: Vec<f32>,
    mdct: Vec<Imdct>,
    windows: Vec<Vec<f32>>,
    frame_out: [Vec<f32>; 2],
    // the bit reservoir
    last_superframe: Vec<u8>,
    last_bitoffset: usize,
    last_superframe_len: usize,
    noise_table: Vec<f32>,
    noise_index: usize,
    noise_mult: f32,
    lsp_cos: Vec<f32>,
    lsp_pow_e: [f32; 256],
    lsp_pow_m1: [f32; 1 << LSP_POW_BITS],
    lsp_pow_m2: [f32; 1 << LSP_POW_BITS],
    eof_done: bool,
    /// Frames of the current superframe, decoded before an error drops them.
    tmp: Vec<f32>,
    /// The index of the first frame that starts in the next superframe (frames counted from the stream's start).
    pub idx: i64,
    /// Started mid-stream and nothing decoded yet: a superframe that ends no frame is skipped (with no frame start
    /// to decode from, the reservoir would only hold the tail of an unknown frame).
    fresh: bool,
}

impl WmaStd {
    /// `version` 1 or 2; `extra`: the WAVEFORMATEX extra data.
    pub fn new(version: u32, nch: usize, rate: u32, bit_rate: u32, block_align: usize, extra: &[u8]) -> Result<WmaStd, String> {
        if rate == 0 || rate > 50000 || nch == 0 || nch > 2 || bit_rate == 0 || block_align == 0 {
            return Err("unsupported WMA stream parameters".into());
        }
        let mut flags2 = 0u32;
        if version == 1 && extra.len() >= 4 { flags2 = u16::from_le_bytes([extra[2], extra[3]]) as u32; }
        if version == 2 && extra.len() >= 6 { flags2 = u16::from_le_bytes([extra[4], extra[5]]) as u32; }
        let use_exp_vlc = flags2 & 1 != 0;
        let use_bit_reservoir = flags2 & 2 != 0;
        let mut use_variable_block_len = flags2 & 4 != 0;
        if version == 2 && extra.len() >= 8 && u16::from_le_bytes([extra[4], extra[5]]) == 0xd && use_variable_block_len {
            use_variable_block_len = false;
        }
        let frame_len_bits = frame_len_bits(rate, version, 0);
        let frame_len = 1usize << frame_len_bits;
        let nb_block_sizes = if use_variable_block_len {
            let mut nb = ((flags2 >> 3) & 3) as usize + 1;
            if bit_rate / nch as u32 >= 32000 { nb += 2; }
            let nb_max = (frame_len_bits - BLOCK_MIN_BITS) as usize;
            nb.min(nb_max) + 1
        } else {
            1
        };
        let mut use_noise_coding = true;
        let mut high_freq = (rate as f64 * 0.5) as f32;
        let sc = |h: &mut f32, k: f64| *h = (*h as f64 * k) as f32;
        let mut rate1 = rate;
        if version == 2 {
            rate1 = if rate1 >= 44100 { 44100 } else if rate1 >= 22050 { 22050 } else if rate1 >= 16000 { 16000 } else if rate1 >= 11025 { 11025 } else if rate1 >= 8000 { 8000 } else { rate1 };
        }
        let bps = bit_rate as f32 / (nch as u32 * rate) as f32;
        let byte_offset_bits = ilog2(((bps * frame_len as f32) as f64 / 8.0 + 0.5) as i32 as u32) + 2;
        if byte_offset_bits + 3 > 25 { return Err("WMA: byte_offset_bits too large".into()); }
        let bps1 = if nch == 2 { (bps as f64 * 1.6) as f32 } else { bps };
        let (b1, b) = (bps1 as f64, bps as f64);
        let h = &mut high_freq;
        match rate1 {
            44100 => if b1 >= 0.61 { use_noise_coding = false } else { sc(h, 0.4) },
            22050 => if b1 >= 1.16 { use_noise_coding = false } else if b1 >= 0.72 { sc(h, 0.7) } else { sc(h, 0.6) },
            16000 => if b > 0.5 { sc(h, 0.5) } else { sc(h, 0.3) },
            11025 => sc(h, 0.7),
            8000 => if b <= 0.625 { sc(h, 0.5) } else if b > 0.75 { use_noise_coding = false } else { sc(h, 0.65) },
            _ => if b >= 0.8 { sc(h, 0.75) } else if b >= 0.6 { sc(h, 0.6) } else { sc(h, 0.5) },
        }
        let mut s_exponent_sizes = [0usize; BLOCK_NB_SIZES];
        let mut s_exponent_bands = [[0u16; 25]; BLOCK_NB_SIZES];
        let mut high_band_start = [0usize; BLOCK_NB_SIZES];
        let mut coefs_end = [0usize; BLOCK_NB_SIZES];
        let mut exponent_high_sizes = [0usize; BLOCK_NB_SIZES];
        let mut exponent_high_bands = [[0usize; HIGH_BAND_MAX_SIZE]; BLOCK_NB_SIZES];
        let coefs_start = if version == 1 { 3 } else { 0 };
        for k in 0..nb_block_sizes {
            let block_len = (frame_len >> k) as i64;
            if version == 1 {
                // (the reference keeps only one band layout for version 1, in slot 0, rewritten for each size)
                let mut lpos = 0i64;
                let mut i = 0usize;
                while i < 25 {
                    let a = CRITICAL_FREQS[i] as i64;
                    let bb = rate as i64;
                    let mut pos = (block_len * 2 * a + (bb >> 1)) / bb;
                    if pos > block_len { pos = block_len; }
                    s_exponent_bands[0][i] = (pos - lpos) as u16;
                    if pos >= block_len {
                        i += 1;
                        break;
                    }
                    lpos = pos;
                    i += 1;
                }
                s_exponent_sizes[0] = i;
            } else {
                let a = frame_len_bits as i64 - BLOCK_MIN_BITS as i64 - k as i64;
                let table: Option<&[u8]> = if a < 3 && a >= 0 {
                    let a = a as usize;
                    if rate >= 44100 {
                        Some(&t::EXPONENT_BAND_44100[a * 25..a * 25 + 25])
                    } else if rate >= 32000 {
                        Some(&t::EXPONENT_BAND_32000[a * 25..a * 25 + 25])
                    } else if rate >= 22050 {
                        Some(&t::EXPONENT_BAND_22050[a * 25..a * 25 + 25])
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(tb) = table {
                    let n = (tb[0] as usize).min(24);
                    for i in 0..n { s_exponent_bands[k][i] = tb[1 + i] as u16; }
                    s_exponent_sizes[k] = n;
                } else {
                    let (mut j, mut lpos) = (0usize, 0i64);
                    for i in 0..25 {
                        let a = CRITICAL_FREQS[i] as i64;
                        let bb = rate as i64;
                        let mut pos = (block_len * 2 * a + (bb << 1)) / (4 * bb);
                        pos <<= 2;
                        if pos > block_len { pos = block_len; }
                        if pos > lpos {
                            s_exponent_bands[k][j] = (pos - lpos) as u16;
                            j += 1;
                        }
                        if pos >= block_len { break; }
                        lpos = pos;
                    }
                    s_exponent_sizes[k] = j;
                }
            }
            coefs_end[k] = (frame_len - (frame_len * 9) / 100) >> k;
            high_band_start[k] = (((block_len * 2) as f32 * high_freq / rate as f32) as f64 + 0.5) as i32 as usize;
            let n = s_exponent_sizes[k];
            let (mut j, mut pos) = (0usize, 0usize);
            for i in 0..n {
                let mut start = pos;
                pos += s_exponent_bands[k][i] as usize;
                let mut end = pos;
                if start < high_band_start[k] { start = high_band_start[k]; }
                if end > coefs_end[k] { end = coefs_end[k]; }
                if end > start && j < HIGH_BAND_MAX_SIZE {
                    exponent_high_bands[k][j] = end - start;
                    j += 1;
                }
            }
            exponent_high_sizes[k] = j;
        }
        let mut windows = Vec::new();
        let mut mdct = Vec::new();
        for i in 0..nb_block_sizes {
            windows.push(sine_window(1 << (frame_len_bits as usize - i)));
            mdct.push(Imdct::new(1 << (frame_len_bits as usize - i), 1.0 / 32768.0));
        }
        let mut noise_table = vec![0f32; NOISE_TAB_SIZE];
        let mut noise_mult = 0f32;
        if use_noise_coding {
            noise_mult = if use_exp_vlc { 0.02 } else { 0.04 };
            let norm = ((1.0 / (1u64 << 31) as f32 as f64) * 3f64.sqrt() * noise_mult as f64) as f32;
            let mut seed = 1u32;
            for v in noise_table.iter_mut() {
                seed = seed.wrapping_mul(314159).wrapping_add(1);
                *v = (seed as i32) as f32 * norm;
            }
        }
        let tbl = if rate >= 32000 { if bps1 < 0.72 { 0 } else if bps1 < 1.16 { 1 } else { 2 } } else { 2 };
        let coef = [coef_table(tbl * 2), coef_table(tbl * 2 + 1)];
        let hgain_vlc = if use_noise_coding {
            let lens: Vec<i8> = (0..37).map(|i| t::HGAIN[i * 2 + 1] as i8).collect();
            let syms: Vec<i32> = (0..37).map(|i| t::HGAIN[i * 2] as i32 - 18).collect();
            Some(Vlc::from_lengths(&lens, &syms, 9))
        } else {
            None
        };
        let exp_vlc = if use_exp_vlc {
            let c: Vec<(u32, u8, i32)> = (0..121).map(|i| (t::SF_CODE[i], t::SF_BITS[i], i as i32)).collect();
            Some(Vlc::new(&c, 8))
        } else {
            None
        };
        let pow_tab = (-60..96).map(|i| 10f64.powf(i as f64 / 16.0) as f32).collect();
        let mut s = WmaStd {
            version,
            nch,
            frame_len,
            frame_len_bits,
            nb_block_sizes,
            block_align,
            use_exp_vlc,
            use_bit_reservoir,
            use_variable_block_len,
            use_noise_coding,
            byte_offset_bits,
            exponent_bands: s_exponent_bands,
            high_band_start,
            coefs_start,
            coefs_end,
            exponent_high_sizes,
            exponent_high_bands,
            exp_vlc,
            hgain_vlc,
            coef,
            pow_tab,
            reset_block_lengths: true,
            block_len_bits: frame_len_bits,
            next_block_len_bits: frame_len_bits,
            prev_block_len_bits: frame_len_bits,
            block_len: 0,
            block_pos: 0,
            ms_stereo: false,
            channel_coded: [false; 2],
            exponents_bsize: [0; 2],
            exponents: [vec![0.0; BLOCK_MAX_SIZE + 8], vec![0.0; BLOCK_MAX_SIZE + 8]],
            max_exponent: [1.0; 2],
            exponents_initialized: [false; 2],
            high_band_coded: [[false; HIGH_BAND_MAX_SIZE]; 2],
            high_band_values: [[0; HIGH_BAND_MAX_SIZE]; 2],
            coefs1: [vec![0.0; BLOCK_MAX_SIZE], vec![0.0; BLOCK_MAX_SIZE]],
            coefs: [vec![0.0; BLOCK_MAX_SIZE], vec![0.0; BLOCK_MAX_SIZE]],
            output: vec![0.0; BLOCK_MAX_SIZE * 2],
            mdct,
            windows,
            frame_out: [vec![0.0; BLOCK_MAX_SIZE * 2], vec![0.0; BLOCK_MAX_SIZE * 2]],
            last_superframe: vec![0; MAX_SUPERFRAME + 64],
            last_bitoffset: 0,
            last_superframe_len: 0,
            noise_table,
            noise_index: 0,
            noise_mult,
            lsp_cos: Vec::new(),
            lsp_pow_e: [0.0; 256],
            lsp_pow_m1: [0.0; 1 << LSP_POW_BITS],
            lsp_pow_m2: [0.0; 1 << LSP_POW_BITS],
            eof_done: false,
            tmp: Vec::new(),
            idx: 0,
            fresh: false,
        };
        if !use_exp_vlc { s.lsp_init(); }
        Ok(s)
    }

    /// A start mid-stream: the next superframe's first new frame is frame `idx`.
    pub fn start_at(&mut self, idx: i64) {
        self.idx = idx;
        self.fresh = true;
    }

    /// Where frame `k` starts in the output: the reference drops the first two frames (the MDCT's priming).
    pub fn position(&self, k: i64) -> i64 { (k - 2) * self.frame_len as i64 }

    fn lsp_init(&mut self) {
        let n = self.frame_len;
        let wdel = (std::f64::consts::PI / n as f64) as f32;
        self.lsp_cos = (0..n).map(|i| (2.0 * ((wdel * i as f32) as f64).cos()) as f32).collect();
        for i in 0..256 {
            let e = i as i32 - 126;
            self.lsp_pow_e[i] = ((e as f64 * -0.25) as f32).exp2();
        }
        let mut b = 1.0f32;
        for i in (0..1usize << LSP_POW_BITS).rev() {
            let m = (1 << LSP_POW_BITS) + i;
            let mut a = (m as f64 * (0.5 / (1 << LSP_POW_BITS) as f64)) as f32;
            a = (1.0 / (a as f64).sqrt().sqrt()) as f32;
            self.lsp_pow_m1[i] = 2.0 * a - b;
            self.lsp_pow_m2[i] = b - a;
            b = a;
        }
    }

    #[inline]
    fn pow_m1_4(&self, x: f32) -> f32 {
        let u = x.to_bits();
        let e = (u >> 23) as usize;
        let m = ((u >> (23 - LSP_POW_BITS)) & ((1 << LSP_POW_BITS) - 1)) as usize;
        let tv = f32::from_bits(((u << LSP_POW_BITS) & ((1 << 23) - 1)) | (127 << 23));
        let a = self.lsp_pow_m1[m];
        let b = self.lsp_pow_m2[m];
        self.lsp_pow_e[e & 255] * (a + b * tv)
    }

    fn decode_exp_lsp(&mut self, g: &mut Gb, ch: usize) {
        let mut lsp = [0f32; NB_LSP_COEFS];
        for (i, l) in lsp.iter_mut().enumerate() {
            let val = if i == 0 || i >= 8 { g.get(3) } else { g.get(4) } as usize;
            *l = t::LSP_CODEBOOK[i * 16 + val];
        }
        let n = self.block_len;
        let mut val_max = 0f32;
        for i in 0..n {
            let mut p = 0.5f32;
            let mut q = 0.5f32;
            let w = self.lsp_cos[i];
            let mut j = 1;
            while j < NB_LSP_COEFS {
                q *= w - lsp[j - 1];
                p *= w - lsp[j];
                j += 2;
            }
            p *= p * (2.0 - w);
            q *= q * (2.0 + w);
            let v = self.pow_m1_4(p + q);
            if v > val_max { val_max = v; }
            self.exponents[ch][i] = v;
        }
        self.max_exponent[ch] = val_max;
    }

    fn decode_exp_vlc(&mut self, g: &mut Gb, ch: usize) -> Result<(), ()> {
        let row = (self.frame_len_bits - self.block_len_bits) as usize;
        let mut pi = row * 25; // position in the flattened band table (the reference runs on past a row's end)
        let band = |s: &WmaStd, i: usize| -> usize { if i < BLOCK_NB_SIZES * 25 { s.exponent_bands[i / 25][i % 25] as usize } else { 0 } };
        let q_end = self.block_len;
        let mut q = 0usize;
        let mut max_scale = 0f32;
        let mut last_exp: i32;
        let fill = |e: &mut [f32], q: &mut usize, n: usize, v: f32| {
            let n = if n == 0 { 4 } else { n };
            for _ in 0..n {
                if *q < e.len() { e[*q] = v; }
                *q += 1;
            }
        };
        if self.version == 1 {
            last_exp = g.get(5) as i32 + 10;
            let v = self.pow_tab[(last_exp + 60) as usize];
            max_scale = v;
            let n = band(self, pi);
            pi += 1;
            fill(&mut self.exponents[ch], &mut q, n, v);
        } else {
            last_exp = 36;
        }
        let vlc = self.exp_vlc.as_ref().ok_or(())?;
        while q < q_end {
            let code = vlc.read(g);
            last_exp += code - 60;
            if (last_exp + 60) as u32 >= self.pow_tab.len() as u32 { return Err(()); }
            let v = self.pow_tab[(last_exp + 60) as usize];
            if v > max_scale { max_scale = v; }
            let n = band(self, pi);
            pi += 1;
            fill(&mut self.exponents[ch], &mut q, n, v);
        }
        self.max_exponent[ch] = max_scale;
        Ok(())
    }

    /// Windows the block's IMDCT output into the frame at `index` of channel `ch`.
    fn window(&mut self, ch: usize, index: usize) {
        let out = &mut self.frame_out[ch][index..];
        let inp = &self.output;
        let bl = self.block_len;
        if self.block_len_bits <= self.prev_block_len_bits {
            let w = &self.windows[(self.frame_len_bits - self.block_len_bits) as usize];
            for i in 0..bl { out[i] += inp[i] * w[i]; }
        } else {
            let pl = 1usize << self.prev_block_len_bits;
            let n = (bl - pl) / 2;
            let w = &self.windows[(self.frame_len_bits - self.prev_block_len_bits) as usize];
            for i in 0..pl { out[n + i] += inp[n + i] * w[i]; }
            out[n + pl..n + pl + n].copy_from_slice(&inp[n + pl..n + pl + n]);
        }
        let out = &mut out[bl..];
        let inp = &inp[bl..];
        if self.block_len_bits <= self.next_block_len_bits {
            let w = &self.windows[(self.frame_len_bits - self.block_len_bits) as usize];
            for i in 0..bl { out[i] = inp[i] * w[bl - 1 - i]; }
        } else {
            let nl = 1usize << self.next_block_len_bits;
            let n = (bl - nl) / 2;
            let w = &self.windows[(self.frame_len_bits - self.next_block_len_bits) as usize];
            out[..n].copy_from_slice(&inp[..n]);
            for i in 0..nl { out[n + i] = inp[n + i] * w[nl - 1 - i]; }
            out[n + nl..n + nl + n].fill(0.0);
        }
    }

    /// One block: Ok(true) when it was the frame's last.
    fn decode_block(&mut self, g: &mut Gb) -> Result<bool, ()> {
        let nch = self.nch;
        if self.use_variable_block_len {
            let n = ilog2(self.nb_block_sizes as u32 - 1) + 1;
            if self.reset_block_lengths {
                self.reset_block_lengths = false;
                let v = g.get(n) as usize;
                if v >= self.nb_block_sizes { return Err(()); }
                self.prev_block_len_bits = self.frame_len_bits - v as u32;
                let v = g.get(n) as usize;
                if v >= self.nb_block_sizes { return Err(()); }
                self.block_len_bits = self.frame_len_bits - v as u32;
            } else {
                self.prev_block_len_bits = self.block_len_bits;
                self.block_len_bits = self.next_block_len_bits;
            }
            let v = g.get(n) as usize;
            if v >= self.nb_block_sizes { return Err(()); }
            self.next_block_len_bits = self.frame_len_bits - v as u32;
        } else {
            self.next_block_len_bits = self.frame_len_bits;
            self.prev_block_len_bits = self.frame_len_bits;
            self.block_len_bits = self.frame_len_bits;
        }
        if (self.frame_len_bits - self.block_len_bits) as usize >= self.nb_block_sizes { return Err(()); }
        self.block_len = 1 << self.block_len_bits;
        if self.block_pos + self.block_len > self.frame_len { return Err(()); }
        if nch == 2 { self.ms_stereo = g.bit(); }
        let mut any = false;
        for ch in 0..nch {
            self.channel_coded[ch] = g.bit();
            any |= self.channel_coded[ch];
        }
        let bsize = (self.frame_len_bits - self.block_len_bits) as usize;
        if any {
            self.coded_block(g, bsize)?;
        }
        // the IMDCT and the overlap
        let n4 = self.block_len / 2;
        for ch in 0..nch {
            if self.channel_coded[ch] {
                let (out, coefs) = (&mut self.output, &self.coefs[ch]);
                self.mdct[bsize].full(&coefs[..self.block_len], &mut out[..2 * self.block_len]);
            } else if !(self.ms_stereo && ch == 1) {
                self.output.fill(0.0);
            }
            let index = self.frame_len / 2 + self.block_pos - n4;
            self.window(ch, index);
        }
        self.block_pos += self.block_len;
        Ok(self.block_pos >= self.frame_len)
    }

    fn coded_block(&mut self, g: &mut Gb, bsize: usize) -> Result<(), ()> {
        let nch = self.nch;
        let mut total_gain = 1i32;
        loop {
            if g.left() < 7 { return Err(()); }
            let a = g.get(7) as i32;
            total_gain += a;
            if a != 127 { break; }
        }
        let coef_nb_bits = total_gain_to_bits(total_gain);
        let n = self.coefs_end[bsize] as isize - self.coefs_start as isize;
        let mut nb_coefs = [n; 2];
        if self.use_noise_coding {
            for ch in 0..nch {
                if self.channel_coded[ch] {
                    for i in 0..self.exponent_high_sizes[bsize] {
                        let a = g.bit();
                        self.high_band_coded[ch][i] = a;
                        if a { nb_coefs[ch] -= self.exponent_high_bands[bsize][i] as isize; }
                    }
                }
            }
            for ch in 0..nch {
                if self.channel_coded[ch] {
                    let mut val = i32::MIN;
                    for i in 0..self.exponent_high_sizes[bsize] {
                        if self.high_band_coded[ch][i] {
                            if val == i32::MIN {
                                val = g.get(7) as i32 - 19;
                            } else {
                                val = val.wrapping_add(self.hgain_vlc.as_ref().map_or(-1, |v| v.read(g)));
                            }
                            self.high_band_values[ch][i] = val;
                        }
                    }
                }
            }
        }
        if self.block_len_bits == self.frame_len_bits || g.bit() {
            for ch in 0..nch {
                if self.channel_coded[ch] {
                    if self.use_exp_vlc {
                        self.decode_exp_vlc(g, ch)?;
                    } else {
                        self.decode_exp_lsp(g, ch);
                    }
                    self.exponents_bsize[ch] = bsize as u32;
                    self.exponents_initialized[ch] = true;
                }
            }
        }
        for ch in 0..nch {
            if self.channel_coded[ch] && !self.exponents_initialized[ch] { return Err(()); }
        }
        for ch in 0..nch {
            if self.channel_coded[ch] {
                let tindex = (ch == 1 && self.ms_stereo) as usize;
                let bl = self.block_len;
                self.coefs1[ch][..bl].fill(0.0);
                let num = nb_coefs[ch].max(0) as usize;
                let ct = &self.coef[tindex];
                run_level(g, &ct.vlc, &ct.level, &ct.run, false, &mut self.coefs1[ch], 0, num, bl, self.frame_len_bits, coef_nb_bits)?;
            }
            if self.version == 1 && nch >= 2 { g.align(); }
        }
        let n4 = self.block_len / 2;
        let mut mdct_norm = 1.0f32 / n4 as f32;
        if self.version == 1 { mdct_norm = (mdct_norm as f64 * (n4 as f64).sqrt()) as f32; }
        for ch in 0..nch {
            if !self.channel_coded[ch] { continue; }
            let esize = self.exponents_bsize[ch] as usize;
            let mut mult = (10f64.powf(total_gain as f64 * 0.05) / self.max_exponent[ch] as f64) as f32;
            mult *= mdct_norm;
            let bl = self.block_len;
            let ex = &self.exponents[ch];
            // exponents[i << bsize >> esize], with the index kept in bounds
            let e = |base: isize, i: usize| -> f32 {
                let k = base + ((i << bsize) >> esize) as isize;
                if k >= 0 { *ex.get(k as usize).unwrap_or(&0.0) } else { 0.0 }
            };
            let coefs = &mut self.coefs[ch];
            let coefs1 = &self.coefs1[ch];
            let mut ci = 0usize;
            if self.use_noise_coding {
                for i in 0..self.coefs_start {
                    coefs[ci] = self.noise_table[self.noise_index] * e(0, i) * mult;
                    ci += 1;
                    self.noise_index = (self.noise_index + 1) & (NOISE_TAB_SIZE - 1);
                }
                let n1 = self.exponent_high_sizes[bsize];
                let mut exp_power = [0f32; HIGH_BAND_MAX_SIZE];
                let mut eb = ((self.high_band_start[bsize] << bsize) >> esize) as isize;
                let mut last_high_band = 0usize;
                for j in 0..n1 {
                    let n = self.exponent_high_bands[bsize][j];
                    if self.high_band_coded[ch][j] {
                        let mut e2 = 0f32;
                        for i in 0..n {
                            let v = e(eb, i);
                            e2 += v * v;
                        }
                        exp_power[j] = e2 / n as f32;
                        last_high_band = j;
                    }
                    eb += ((n << bsize) >> esize) as isize;
                }
                let mut eb = ((self.coefs_start << bsize) >> esize) as isize;
                let mut c1 = 0usize;
                for j in -1i32..n1 as i32 {
                    let n = if j < 0 {
                        self.high_band_start[bsize].saturating_sub(self.coefs_start)
                    } else {
                        self.exponent_high_bands[bsize][j as usize]
                    };
                    if j >= 0 && self.high_band_coded[ch][j as usize] {
                        let ju = j as usize;
                        let mut mult1 = (exp_power[ju] / exp_power[last_high_band]).sqrt();
                        mult1 = (mult1 as f64 * 10f64.powf(self.high_band_values[ch][ju] as f64 * 0.05)) as f32;
                        mult1 /= self.max_exponent[ch] * self.noise_mult;
                        mult1 *= mdct_norm;
                        for i in 0..n {
                            let noise = self.noise_table[self.noise_index];
                            self.noise_index = (self.noise_index + 1) & (NOISE_TAB_SIZE - 1);
                            if ci < bl { coefs[ci] = noise * e(eb, i) * mult1; }
                            ci += 1;
                        }
                    } else {
                        for i in 0..n {
                            let noise = self.noise_table[self.noise_index];
                            self.noise_index = (self.noise_index + 1) & (NOISE_TAB_SIZE - 1);
                            if ci < bl { coefs[ci] = (coefs1.get(c1).copied().unwrap_or(0.0) + noise) * e(eb, i) * mult; }
                            ci += 1;
                            c1 += 1;
                        }
                    }
                    eb += ((n << bsize) >> esize) as isize;
                }
                let n = bl.saturating_sub(self.coefs_end[bsize]);
                // exponents[(-(1 << bsize)) >> esize]: the last exponent used
                let back = (-(1i64 << bsize)) >> esize;
                let k = eb + back as isize;
                let last = if k >= 0 { *ex.get(k as usize).unwrap_or(&0.0) } else { 0.0 };
                let mult1 = mult * last;
                for _ in 0..n {
                    if ci < bl { coefs[ci] = self.noise_table[self.noise_index] * mult1; }
                    ci += 1;
                    self.noise_index = (self.noise_index + 1) & (NOISE_TAB_SIZE - 1);
                }
            } else {
                for _ in 0..self.coefs_start {
                    coefs[ci] = 0.0;
                    ci += 1;
                }
                let n = nb_coefs[ch].max(0) as usize;
                for i in 0..n {
                    if ci < bl { coefs[ci] = coefs1[i] * e(0, i) * mult; }
                    ci += 1;
                }
                let n = bl.saturating_sub(self.coefs_end[bsize]);
                for _ in 0..n {
                    if ci < bl { coefs[ci] = 0.0; }
                    ci += 1;
                }
            }
        }
        if self.ms_stereo && self.channel_coded[1] {
            if !self.channel_coded[0] {
                self.coefs[0][..self.block_len].fill(0.0);
                self.channel_coded[0] = true;
            }
            let (a, b) = self.coefs.split_at_mut(1);
            for i in 0..self.block_len {
                let (x, y) = (a[0][i], b[0][i]);
                a[0][i] = x + y;
                b[0][i] = x - y;
            }
        }
        Ok(())
    }

    /// One frame of frame_len samples per channel, appended interleaved to `out`.
    fn decode_frame(&mut self, g: &mut Gb, out: &mut Vec<f32>) -> Result<(), ()> {
        self.block_pos = 0;
        for _ in 0..64 {
            if self.decode_block(g)? { break; }
        }
        let fl = self.frame_len;
        let base = out.len();
        out.resize(base + fl * self.nch, 0.0);
        for ch in 0..self.nch {
            for i in 0..fl { out[base + i * self.nch + ch] = self.frame_out[ch][i]; }
            self.frame_out[ch].copy_within(fl..2 * fl, 0);
        }
        Ok(())
    }

    /// Decodes a media object (whole superframes of block_align bytes), appending interleaved samples to `out` and,
    /// for each run of them, (its first frame's offset in `out`, its position in the output).
    pub fn decode(&mut self, obj: &[u8], out: &mut Vec<f32>, marks: &mut Vec<(usize, i64)>) {
        let mut p = 0;
        while p < obj.len() {
            if obj.len() - p < self.block_align { break; }
            let sf = &obj[p..p + self.block_align];
            p += self.block_align;
            // the frame the superframe's output starts with, and the next superframe's first new frame
            let cont = self.use_bit_reservoir && self.last_superframe_len > 0;
            let first = if cont { self.idx - 1 } else { self.idx };
            self.idx += if self.use_bit_reservoir { (sf[0] & 15) as i64 } else { 1 };
            if self.fresh && self.use_bit_reservoir && !cont && (sf[0] & 15) <= 1 { continue; }
            let mut tmp = std::mem::take(&mut self.tmp);
            tmp.clear();
            let r = self.superframe(sf, &mut tmp);
            if r.is_ok() && !tmp.is_empty() {
                self.fresh = false;
                marks.push((out.len() / self.nch, self.position(first)));
                out.extend_from_slice(&tmp);
            }
            self.tmp = tmp;
            if let Err(fatal) = r {
                if fatal { self.last_superframe_len = 0; }
                // an error drops the rest of the media object
                return;
            }
        }
    }

    /// The samples still held back at the end of the stream (the frame after the last one output).
    pub fn flush(&mut self, out: &mut Vec<f32>, marks: &mut Vec<(usize, i64)>) {
        if self.eof_done { return; }
        self.eof_done = true;
        let k = if self.use_bit_reservoir && self.last_superframe_len > 0 { self.idx - 1 } else { self.idx };
        self.last_superframe_len = 0;
        let fl = self.frame_len;
        marks.push((out.len() / self.nch, self.position(k)));
        let base = out.len();
        out.resize(base + fl * self.nch, 0.0);
        for ch in 0..self.nch {
            for i in 0..fl { out[base + i * self.nch + ch] = self.frame_out[ch][i]; }
        }
    }

    /// Err(true): an error that empties the reservoir; Err(false): one that leaves it.
    fn superframe(&mut self, buf: &[u8], out: &mut Vec<f32>) -> Result<(), bool> {
        let buf_size = buf.len();
        let mut g = Gb::new(buf, buf_size * 8);
        if !self.use_bit_reservoir {
            return self.decode_frame(&mut g, out).map_err(|_| true);
        }
        g.skip(4);
        let mut nb_frames = g.get(4) as i32 - (self.last_superframe_len == 0) as i32;
        if nb_frames <= 0 {
            let is_error = nb_frames < 0 || g.left() <= 8;
            if is_error { return Err(false); }
            if self.last_superframe_len + buf_size - 1 > MAX_SUPERFRAME { return Err(true); }
            // the whole superframe goes on the reservoir
            let mut q = self.last_superframe_len;
            for _ in 0..buf_size - 1 {
                self.last_superframe[q] = g.get(8) as u8;
                q += 1;
            }
            self.last_superframe[q..q + 8].fill(0);
            self.last_superframe_len += buf_size - 1;
            return Ok(());
        }
        let bit_offset = g.get(self.byte_offset_bits + 3) as usize;
        if bit_offset as isize > g.left() { return Err(true); }
        if self.last_superframe_len > 0 {
            if self.last_superframe_len + (bit_offset + 7) / 8 > MAX_SUPERFRAME { return Err(true); }
            let mut q = self.last_superframe_len;
            let mut len = bit_offset;
            while len > 7 {
                self.last_superframe[q] = g.get(8) as u8;
                q += 1;
                len -= 8;
            }
            if len > 0 {
                self.last_superframe[q] = (g.get(len as u32) << (8 - len)) as u8;
                q += 1;
            }
            self.last_superframe[q..q + 8].fill(0);
            let ls = std::mem::take(&mut self.last_superframe);
            let mut lg = Gb::new(&ls, self.last_superframe_len * 8 + bit_offset);
            if self.last_bitoffset > 0 { lg.skip(self.last_bitoffset); }
            let r = self.decode_frame(&mut lg, out);
            self.last_superframe = ls;
            r.map_err(|_| true)?;
            nb_frames -= 1;
        }
        let pos = bit_offset + 4 + 4 + self.byte_offset_bits as usize + 3;
        if pos >= MAX_SUPERFRAME * 8 || pos > buf_size * 8 { return Err(false); }
        let mut g = Gb::new(&buf[pos >> 3..], (buf_size - (pos >> 3)) * 8);
        g.skip(pos & 7);
        self.reset_block_lengths = true;
        for _ in 0..nb_frames {
            self.decode_frame(&mut g, out).map_err(|_| true)?;
        }
        let pos = g.pos + ((bit_offset + 4 + 4 + self.byte_offset_bits as usize + 3) & !7);
        self.last_bitoffset = pos & 7;
        let pos = pos >> 3;
        let len = buf_size as isize - pos as isize;
        if len > MAX_SUPERFRAME as isize || len < 0 { return Err(true); }
        let len = len as usize;
        self.last_superframe_len = len;
        self.last_superframe[..len].copy_from_slice(&buf[pos..pos + len]);
        Ok(())
    }
}

fn total_gain_to_bits(g: i32) -> u32 {
    if g < 15 { 13 } else if g < 32 { 12 } else if g < 40 { 11 } else if g < 45 { 10 } else { 9 }
}

/// floor(log2(x)), 0 for 0.
pub fn ilog2(x: u32) -> u32 { if x == 0 { 0 } else { 31 - x.leading_zeros() } }
