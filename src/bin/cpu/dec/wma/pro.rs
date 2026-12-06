//! WMA Pro / WMA 10 Pro (0x0162): up to 8 channels, 24-bit sources, rates to 96 kHz. A frame holds a fixed number
//! of samples per channel; each channel splits it into subframes of its own sizes, and channels whose subframes line
//! up are coded together (M/S or a rotation matrix, per scale-factor band). Coefficients are vector-coded (4, 2 and 1
//! per symbol) and then run/level-coded; scale factors are DPCM-coded and may be shared between subframes. Frames
//! cross the fixed-size packets freely, so a bit reservoir joins them.
//!
//! The behaviour follows FFmpeg's reverse-engineered decoder (wmaprodec.c), including how it skips the first frame
//! after a start and the encoder's trim of the first and last frames.
use super::bits::{sine_window, Gb, Imdct, Pb, Vlc};
use super::standard::{frame_len_bits, ilog2, large_val, run_level};
use super::tab_pro as t;

const MAX_CH: usize = 8;
const MAX_SUBFRAMES: usize = 32;
const MAX_BANDS: usize = 29;
const MAX_FRAMESIZE: usize = 32768;
const BLOCK_MIN_BITS: u32 = 6;
const BLOCK_MAX_BITS: u32 = 13;
const BLOCK_MAX_SIZE: usize = 1 << BLOCK_MAX_BITS;
const BLOCK_SIZES: usize = (BLOCK_MAX_BITS - BLOCK_MIN_BITS + 1) as usize;
const VLCBITS: u32 = 9;
const HUFF_VEC1_SIZE: i32 = 101;

struct Tables {
    sf: Vlc,
    sf_rl: Vlc,
    coef: [Vlc; 2],
    vec4: Vlc,
    vec2: Vlc,
    vec1: Vlc,
}

fn pairs(tab: &[u8], off: i32) -> (Vec<i8>, Vec<i32>) {
    let n = tab.len() / 2;
    ((0..n).map(|i| tab[2 * i + 1] as i8).collect(), (0..n).map(|i| tab[2 * i] as i32 + off).collect())
}

fn tables() -> &'static Tables {
    static T: std::sync::OnceLock<Tables> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let (l, s) = pairs(&t::SCALE_TABLE, -60);
        let sf = Vlc::from_lengths(&l, &s, 8);
        let (l, s) = pairs(&t::SCALE_RL_TABLE, 0);
        let sf_rl = Vlc::from_lengths(&l, &s, VLCBITS);
        let l: Vec<i8> = t::COEF0_LENS.iter().map(|&x| x as i8).collect();
        let s: Vec<i32> = t::COEF0_SYMS.iter().map(|&x| x as i32).collect();
        let c0 = Vlc::from_lengths(&l, &s, VLCBITS);
        let (l, s) = pairs(&t::COEF1_TABLE, 0);
        let c1 = Vlc::from_lengths(&l, &s, VLCBITS);
        let l: Vec<i8> = t::VEC4_LENS.iter().map(|&x| x as i8).collect();
        let s: Vec<i32> = t::VEC4_SYMS.iter().map(|&x| x as i32 - 1).collect();
        let vec4 = Vlc::from_lengths(&l, &s, VLCBITS);
        let (l, s) = pairs(&t::VEC2_TABLE, -1);
        let vec2 = Vlc::from_lengths(&l, &s, VLCBITS);
        let (l, s) = pairs(&t::VEC1_TABLE, 0);
        let vec1 = Vlc::from_lengths(&l, &s, VLCBITS);
        Tables { sf, sf_rl, coef: [c0, c1], vec4, vec2, vec1 }
    })
}

#[derive(Clone)]
struct Chan {
    prev_block_len: usize,
    transmit_coefs: bool,
    num_subframes: usize,
    subframe_len: [usize; MAX_SUBFRAMES],
    cur_subframe: usize,
    decoded_samples: usize,
    grouped: bool,
    quant_step: i32,
    reuse_sf: bool,
    scale_factor_step: i32,
    max_scale_factor: i32,
    saved_scale_factors: [[i32; MAX_BANDS]; 2],
    scale_factor_idx: usize,
    /// Which of the two saved arrays the current scale factors are.
    sf_sel: usize,
    table_idx: usize,
    /// Where the subframe's coefficients sit in `out`.
    coeffs: usize,
    num_vec_coeffs: usize,
    out: Vec<f32>,
}

#[derive(Clone)]
struct Group {
    num_channels: usize,
    transform: bool,
    transform_band: [bool; MAX_BANDS],
    matrix: [f32; MAX_CH * MAX_CH],
    chans: Vec<usize>,
}

impl Default for Group {
    fn default() -> Self { Group { num_channels: 0, transform: false, transform_band: [false; MAX_BANDS], matrix: [0.0; MAX_CH * MAX_CH], chans: Vec::new() } }
}

pub struct WmaPro {
    pub nch: usize,
    block_align: usize,
    bits_per_sample: u32,
    pub len_prefix: bool,
    drc: bool,
    pub samples_per_frame: usize,
    pub log2_frame_size: u32,
    max_num_subframes: usize,
    subframe_len_bits: u32,
    max_subframe_len_bit: bool,
    min_samples_per_subframe: usize,
    num_sfb: [usize; BLOCK_SIZES],
    sfb_offsets: [[usize; MAX_BANDS]; BLOCK_SIZES],
    sf_offsets: Vec<[[u8; MAX_BANDS]; BLOCK_SIZES]>,
    subwoofer_cutoffs: [usize; BLOCK_SIZES],
    lfe_channel: i32,
    mdct: Vec<Option<Imdct>>,
    windows: Vec<Vec<f32>>,
    sin64: [f32; 33],
    // the packet / reservoir state
    frame_data: Vec<u8>,
    pb: Pb,
    next_packet_start: usize,
    packet_offset: usize,
    packet_sequence_number: u32,
    num_saved_bits: usize,
    frame_offset: usize,
    packet_loss: bool,
    packet_done: bool,
    /// The frame reader's place in frame_data (it persists between calls).
    gb_pos: usize,
    gb_size: usize,
    // the frame state
    skip_frame: bool,
    parsed_all_subframes: bool,
    trim_start: usize,
    trim_end: usize,
    subframe_len: usize,
    channels_for_cur_subframe: usize,
    chan_idx: [usize; MAX_CH],
    num_bands: usize,
    transmit_num_vec_coeffs: bool,
    table_idx: usize,
    esc_len: u32,
    num_chgroups: usize,
    chgroup: Vec<Group>,
    channel: Vec<Chan>,
    tmp: Vec<f32>,
    /// The frame decoded by the current call (planar), and whether there is one.
    frame: Vec<f32>,
    got: bool,
    /// Frames decoded since the start (with the skipped first one).
    pub frames_decoded: u64,
    /// The index of the first frame decoded (frames counted from the stream's start).
    pub base: i64,
    /// The samples the stream's first output frame was trimmed by at its start (its output timeline starts there).
    pub t1: Option<i64>,
}

impl WmaPro {
    pub fn new(nch_hdr: usize, rate: u32, block_align: usize, extra: &[u8]) -> Result<WmaPro, String> {
        if extra.len() < 18 { return Err("WMA Pro: unknown extra data".into()); }
        if block_align == 0 || rate == 0 { return Err("WMA Pro: bad stream parameters".into()); }
        let decode_flags = u16::from_le_bytes([extra[14], extra[15]]) as u32;
        let channel_mask = u32::from_le_bytes([extra[2], extra[3], extra[4], extra[5]]);
        let bits_per_sample = u16::from_le_bytes([extra[0], extra[1]]) as u32;
        let nch = if channel_mask != 0 { channel_mask.count_ones() as usize } else { nch_hdr };
        if bits_per_sample == 0 || bits_per_sample > 32 { return Err("WMA Pro: bad bit depth".into()); }
        let log2_frame_size = ilog2(block_align as u32) + 4;
        if log2_frame_size > 25 { return Err("WMA Pro: block align too large".into()); }
        let bits = frame_len_bits(rate, 3, decode_flags);
        if bits > BLOCK_MAX_BITS { return Err("WMA Pro: 14-bit block sizes".into()); }
        let samples_per_frame = 1usize << bits;
        let log2_max = ((decode_flags & 0x38) >> 3) as usize;
        let max_num_subframes = 1usize << log2_max;
        let max_subframe_len_bit = max_num_subframes == 16 || max_num_subframes == 4;
        let subframe_len_bits = ilog2(log2_max as u32) + 1;
        let num_possible = log2_max + 1;
        let min_samples_per_subframe = samples_per_frame / max_num_subframes;
        if max_num_subframes > MAX_SUBFRAMES { return Err("WMA Pro: too many subframes".into()); }
        if min_samples_per_subframe < 1 << BLOCK_MIN_BITS { return Err("WMA Pro: subframes too small".into()); }
        if nch == 0 || nch > MAX_CH || nch > nch_hdr { return Err("WMA Pro: unsupported channel count".into()); }
        if num_possible > BLOCK_SIZES { return Err("WMA Pro: bad block sizes".into()); }
        let mut lfe_channel = -1;
        if channel_mask & 8 != 0 {
            let mut m = 1;
            while m < 16 {
                if channel_mask & m != 0 { lfe_channel += 1; }
                m <<= 1;
            }
        }
        let mut num_sfb = [0usize; BLOCK_SIZES];
        let mut sfb_offsets = [[0usize; MAX_BANDS]; BLOCK_SIZES];
        for i in 0..num_possible {
            let subframe_len = samples_per_frame >> i;
            let mut band = 1usize;
            sfb_offsets[i][0] = 0;
            let mut x = 0;
            while x < MAX_BANDS - 1 && sfb_offsets[i][band - 1] < subframe_len {
                let mut offset = (subframe_len * 2 * t::CRITICAL_FREQ[x] as usize) / rate as usize + 2;
                offset &= !3;
                if offset > sfb_offsets[i][band - 1] {
                    sfb_offsets[i][band] = offset;
                    band += 1;
                }
                if offset >= subframe_len { break; }
                x += 1;
            }
            sfb_offsets[i][band - 1] = subframe_len;
            if band < 2 { return Err("WMA Pro: no scale factor bands".into()); }
            num_sfb[i] = band - 1;
        }
        let mut sf_offsets = vec![[[0u8; MAX_BANDS]; BLOCK_SIZES]; BLOCK_SIZES];
        for i in 0..num_possible {
            for b in 0..num_sfb[i] {
                let offset = ((sfb_offsets[i][b] + sfb_offsets[i][b + 1] - 1) << i) >> 1;
                for x in 0..num_possible {
                    let mut v = 0;
                    while v + 1 < MAX_BANDS - 1 && sfb_offsets[x][v + 1] << x < offset { v += 1; }
                    sf_offsets[i][x][b] = v as u8;
                }
            }
        }
        let mut subwoofer_cutoffs = [0usize; BLOCK_SIZES];
        for i in 0..num_possible {
            let bs = (samples_per_frame >> i) as i64;
            let cutoff = (440 * bs + 3 * (rate as i64 >> 1) - 1) / rate as i64;
            subwoofer_cutoffs[i] = cutoff.clamp(4, bs) as usize;
        }
        let mut mdct = Vec::new();
        let mut windows = Vec::new();
        for i in 0..BLOCK_SIZES {
            let n = 1usize << (BLOCK_MIN_BITS as usize + i);
            // only the sizes this stream can use
            let used = n <= samples_per_frame && n >= min_samples_per_subframe;
            let scale = 1.0 / (1u64 << (BLOCK_MIN_BITS as usize + i - 1)) as f64 / (1u64 << (bits_per_sample - 1)) as f64;
            mdct.push(if used { Some(Imdct::new(n, scale)) } else { None });
            windows.push(sine_window(n));
        }
        let mut sin64 = [0f32; 33];
        for (i, v) in sin64.iter_mut().enumerate() { *v = (i as f64 * std::f64::consts::PI / 64.0).sin() as f32; }
        let ch = Chan {
            prev_block_len: samples_per_frame,
            transmit_coefs: false,
            num_subframes: 0,
            subframe_len: [0; MAX_SUBFRAMES],
            cur_subframe: 0,
            decoded_samples: 0,
            grouped: false,
            quant_step: 0,
            reuse_sf: false,
            scale_factor_step: 0,
            max_scale_factor: 0,
            saved_scale_factors: [[0; MAX_BANDS]; 2],
            scale_factor_idx: 0,
            sf_sel: 0,
            table_idx: 0,
            coeffs: 0,
            num_vec_coeffs: 0,
            out: vec![0.0; BLOCK_MAX_SIZE + BLOCK_MAX_SIZE / 2],
        };
        tables();
        Ok(WmaPro {
            nch,
            block_align,
            bits_per_sample,
            len_prefix: decode_flags & 0x40 != 0,
            drc: decode_flags & 0x80 != 0,
            samples_per_frame,
            log2_frame_size,
            max_num_subframes,
            subframe_len_bits,
            max_subframe_len_bit,
            min_samples_per_subframe,
            num_sfb,
            sfb_offsets,
            sf_offsets,
            subwoofer_cutoffs,
            lfe_channel,
            mdct,
            windows,
            sin64,
            frame_data: vec![0; MAX_FRAMESIZE + 64],
            pb: Pb { pos: 0 },
            next_packet_start: 0,
            packet_offset: 0,
            packet_sequence_number: 0,
            num_saved_bits: 0,
            frame_offset: 0,
            packet_loss: true,
            packet_done: false,
            gb_pos: 0,
            gb_size: 0,
            skip_frame: true,
            parsed_all_subframes: false,
            trim_start: 0,
            trim_end: 0,
            subframe_len: 0,
            channels_for_cur_subframe: 0,
            chan_idx: [0; MAX_CH],
            num_bands: 0,
            transmit_num_vec_coeffs: false,
            table_idx: 0,
            esc_len: 0,
            num_chgroups: 0,
            chgroup: vec![Group::default(); MAX_CH],
            channel: vec![ch; nch],
            tmp: vec![0.0; BLOCK_MAX_SIZE],
            frame: Vec::new(),
            got: false,
            frames_decoded: 0,
            base: 0,
            t1: None,
        })
    }

    // ---------------------------------------------------------------------------------------------------------------
    // frame decoding
    // ---------------------------------------------------------------------------------------------------------------

    fn decode_subframe_length(&self, g: &mut Gb, offset: usize) -> Result<usize, ()> {
        if offset == self.samples_per_frame - self.min_samples_per_subframe { return Ok(self.min_samples_per_subframe); }
        if g.left() < 1 { return Err(()); }
        let mut shift = 0;
        if self.max_subframe_len_bit {
            if g.bit() { shift = 1 + g.get(self.subframe_len_bits - 1); }
        } else {
            shift = g.get(self.subframe_len_bits);
        }
        let len = self.samples_per_frame >> shift.min(31);
        if len < self.min_samples_per_subframe || len > self.samples_per_frame { return Err(()); }
        Ok(len)
    }

    fn decode_tilehdr(&mut self, g: &mut Gb) -> Result<(), ()> {
        let nch = self.nch;
        let mut num_samples = [0usize; MAX_CH];
        let mut contains = [false; MAX_CH];
        let mut channels_for_cur = nch;
        let mut fixed = false;
        let mut min_channel_len = 0usize;
        for c in self.channel.iter_mut() { c.num_subframes = 0; }
        if self.max_num_subframes == 1 || g.bit() { fixed = true; }
        let mut guard = 0;
        loop {
            guard += 1;
            if guard > 4096 { return Err(()); }
            for c in 0..nch {
                if num_samples[c] == min_channel_len {
                    contains[c] = if fixed || channels_for_cur == 1 || min_channel_len == self.samples_per_frame - self.min_samples_per_subframe { true } else { g.bit() };
                } else {
                    contains[c] = false;
                }
            }
            let sl = self.decode_subframe_length(g, min_channel_len)?;
            min_channel_len += sl;
            for c in 0..nch {
                let ch = &mut self.channel[c];
                if contains[c] {
                    if ch.num_subframes >= MAX_SUBFRAMES { return Err(()); }
                    ch.subframe_len[ch.num_subframes] = sl;
                    num_samples[c] += sl;
                    ch.num_subframes += 1;
                    if num_samples[c] > self.samples_per_frame { return Err(()); }
                } else if num_samples[c] <= min_channel_len {
                    if num_samples[c] < min_channel_len {
                        channels_for_cur = 0;
                        min_channel_len = num_samples[c];
                    }
                    channels_for_cur += 1;
                }
            }
            if min_channel_len >= self.samples_per_frame { break; }
        }
        Ok(())
    }

    fn decode_decorrelation_matrix(&mut self, g: &mut Gb, gi: usize) {
        let n = self.chgroup[gi].num_channels;
        let nn = self.nch * self.nch;
        let m = &mut self.chgroup[gi].matrix;
        m[..nn].fill(0.0);
        let mut rot = [0u32; MAX_CH * MAX_CH];
        for r in rot.iter_mut().take(n * (n.saturating_sub(1)) >> 1) { *r = g.get(6); }
        for i in 0..n { m[n * i + i] = if g.bit() { 1.0 } else { -1.0 }; }
        let mut offset = 0;
        for i in 1..n {
            for x in 0..i {
                for y in 0..i + 1 {
                    let v1 = m[x * n + y];
                    let v2 = m[i * n + y];
                    let k = rot[offset + x] as usize;
                    let (sinv, cosv) = if k < 32 { (self.sin64[k], self.sin64[32 - k]) } else { (self.sin64[64 - k], -self.sin64[k - 32]) };
                    m[y + x * n] = v1 * sinv - v2 * cosv;
                    m[y + i * n] = v1 * cosv + v2 * sinv;
                }
            }
            offset += i;
        }
    }

    fn decode_channel_transform(&mut self, g: &mut Gb) -> Result<(), ()> {
        self.num_chgroups = 0;
        if self.nch <= 1 { return Ok(()); }
        let mut remaining = self.channels_for_cur_subframe;
        if g.bit() { return Err(()); }
        while remaining > 0 && self.num_chgroups < self.channels_for_cur_subframe {
            let gi = self.num_chgroups;
            self.chgroup[gi].num_channels = 0;
            self.chgroup[gi].transform = false;
            self.chgroup[gi].chans.clear();
            if remaining > 2 {
                for i in 0..self.channels_for_cur_subframe {
                    let ci = self.chan_idx[i];
                    if !self.channel[ci].grouped && g.bit() {
                        self.chgroup[gi].num_channels += 1;
                        self.channel[ci].grouped = true;
                        self.chgroup[gi].chans.push(ci);
                    }
                }
            } else {
                self.chgroup[gi].num_channels = remaining;
                for i in 0..self.channels_for_cur_subframe {
                    let ci = self.chan_idx[i];
                    if !self.channel[ci].grouped { self.chgroup[gi].chans.push(ci); }
                    self.channel[ci].grouped = true;
                }
            }
            let n = self.chgroup[gi].num_channels;
            if n == 2 {
                if g.bit() {
                    if g.bit() { return Err(()); }
                } else {
                    let grp = &mut self.chgroup[gi];
                    grp.transform = true;
                    if self.nch == 2 {
                        grp.matrix[..4].copy_from_slice(&[1.0, -1.0, 1.0, 1.0]);
                    } else {
                        grp.matrix[..4].copy_from_slice(&[0.70703125, -0.70703125, 0.70703125, 0.70703125]);
                    }
                }
            } else if n > 2 {
                if g.bit() {
                    self.chgroup[gi].transform = true;
                    if g.bit() {
                        self.decode_decorrelation_matrix(g, gi);
                    } else if n <= 6 {
                        let off = [0usize, 0, 1, 5, 14, 30, 55][n];
                        self.chgroup[gi].matrix[..n * n].copy_from_slice(&t::DEFAULT_DECORRELATION_MATRICES[off..off + n * n]);
                    }
                }
            }
            if self.chgroup[gi].transform {
                if !g.bit() {
                    for i in 0..self.num_bands { self.chgroup[gi].transform_band[i] = g.bit(); }
                } else {
                    for i in 0..self.num_bands { self.chgroup[gi].transform_band[i] = true; }
                }
            }
            remaining = remaining.saturating_sub(n);
            self.num_chgroups += 1;
        }
        Ok(())
    }

    fn decode_coeffs(&mut self, g: &mut Gb, c: usize) -> Result<(), ()> {
        const FVAL: [f32; 16] = [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0, 13.0, 14.0, 15.0];
        let tb = tables();
        let vlctable = g.bit() as usize;
        let (run, level): (&[u16], &[f32]) = if vlctable == 1 { (&t::COEF1_RUN, &t::COEF1_LEVEL) } else { (&t::COEF0_RUN, &t::COEF0_LEVEL) };
        let mut rl_mode = false;
        let mut cur = 0usize;
        let mut num_zeros = 0usize;
        let sl = self.subframe_len;
        let base = self.channel[c].coeffs;
        let nvec = self.channel[c].num_vec_coeffs;
        let coeffs = &mut self.channel[c].out[base..base + sl];
        while (self.transmit_num_vec_coeffs || !rl_mode) && cur + 3 < nvec {
            let mut vals = [0f32; 4];
            let idx = tb.vec4.read(g);
            if idx < 0 {
                let mut i = 0;
                while i < 4 {
                    let idx = tb.vec2.read(g);
                    if idx < 0 {
                        let mut v0 = tb.vec1.read(g) as u32;
                        if v0 == (HUFF_VEC1_SIZE - 1) as u32 { v0 = v0.wrapping_add(large_val(g)); }
                        let mut v1 = tb.vec1.read(g) as u32;
                        if v1 == (HUFF_VEC1_SIZE - 1) as u32 { v1 = v1.wrapping_add(large_val(g)); }
                        vals[i] = v0 as f32;
                        vals[i + 1] = v1 as f32;
                    } else {
                        let idx = idx as usize;
                        vals[i] = FVAL[(idx >> 4) & 15];
                        vals[i + 1] = FVAL[idx & 15];
                    }
                    i += 2;
                }
            } else {
                let idx = idx as usize;
                vals = [FVAL[(idx >> 12) & 15], FVAL[(idx >> 8) & 15], FVAL[(idx >> 4) & 15], FVAL[idx & 15]];
            }
            for v in vals {
                if v != 0.0 {
                    coeffs[cur] = if g.bit() { v } else { -v };
                    num_zeros = 0;
                } else {
                    coeffs[cur] = 0.0;
                    num_zeros += 1;
                    rl_mode |= num_zeros > sl >> 8;
                }
                cur += 1;
            }
        }
        if cur < sl {
            coeffs[cur..].fill(0.0);
            run_level(g, &tb.coef[vlctable], level, run, true, coeffs, cur, sl, sl, self.esc_len, 0)?;
        }
        Ok(())
    }

    fn decode_scale_factors(&mut self, g: &mut Gb) -> Result<(), ()> {
        let tb = tables();
        for i in 0..self.channels_for_cur_subframe {
            let c = self.chan_idx[i];
            let nb = self.num_bands;
            let ti = self.table_idx;
            let ch = &mut self.channel[c];
            ch.sf_sel = (ch.scale_factor_idx == 0) as usize;
            let sel = ch.sf_sel;
            if ch.reuse_sf {
                let so = &self.sf_offsets[ti][ch.table_idx];
                for b in 0..nb {
                    ch.saved_scale_factors[sel][b] = ch.saved_scale_factors[ch.scale_factor_idx][so[b] as usize];
                }
            }
            if ch.cur_subframe == 0 || g.bit() {
                if !ch.reuse_sf {
                    ch.scale_factor_step = g.get(2) as i32 + 1;
                    let mut val = 45 / ch.scale_factor_step;
                    for b in 0..nb {
                        val = val.wrapping_add(tb.sf.read(g));
                        ch.saved_scale_factors[sel][b] = val;
                    }
                } else {
                    let mut i = 0usize;
                    while i < nb {
                        let idx = tb.sf_rl.read(g);
                        let (skip, val, sign);
                        if idx == 0 {
                            let code = g.get(14) as i32;
                            val = code >> 6;
                            sign = (code & 1) - 1;
                            skip = ((code & 0x3f) >> 1) as usize;
                        } else if idx == 1 {
                            break;
                        } else if idx < 0 {
                            return Err(());
                        } else {
                            skip = t::SCALE_RL_RUN[idx as usize] as usize;
                            val = t::SCALE_RL_LEVEL[idx as usize] as i32;
                            sign = g.get(1) as i32 - 1;
                        }
                        i += skip;
                        if i >= nb { return Err(()); }
                        ch.saved_scale_factors[sel][i] += (val ^ sign) - sign;
                        i += 1;
                    }
                }
                ch.scale_factor_idx = (ch.scale_factor_idx == 0) as usize;
                ch.table_idx = ti;
                ch.reuse_sf = true;
            }
            let sf = &ch.saved_scale_factors[sel];
            ch.max_scale_factor = sf[..nb.max(1)].iter().copied().max().unwrap_or(0);
        }
        Ok(())
    }

    fn inverse_channel_transform(&mut self) {
        let sl = self.subframe_len;
        let offs = self.sfb_offsets[self.table_idx];
        for gi in 0..self.num_chgroups {
            if !self.chgroup[gi].transform { continue; }
            let n = self.chgroup[gi].num_channels.min(self.chgroup[gi].chans.len());
            let chans: Vec<usize> = self.chgroup[gi].chans.clone();
            let mat = self.chgroup[gi].matrix;
            let stride = self.chgroup[gi].num_channels;
            for b in 0..self.num_bands {
                let (s, e) = (offs[b], offs[b + 1].min(sl));
                if self.chgroup[gi].transform_band[b] {
                    let mut data = [0f32; MAX_CH];
                    for y in s..e {
                        for (k, &c) in chans.iter().take(n).enumerate() { data[k] = self.channel[c].out[self.channel[c].coeffs + y]; }
                        let mut mi = 0;
                        for &c in chans.iter().take(n) {
                            let mut sum = 0f32;
                            for d in data.iter().take(stride.min(MAX_CH)) {
                                sum += d * mat[mi];
                                mi += 1;
                            }
                            let co = self.channel[c].coeffs;
                            self.channel[c].out[co + y] = sum;
                        }
                    }
                } else if self.nch == 2 {
                    for &c in chans.iter().take(2) {
                        let co = self.channel[c].coeffs;
                        for v in &mut self.channel[c].out[co + s..co + e.max(s)] { *v *= 181.0 / 128.0; }
                    }
                }
            }
        }
    }

    fn window(&mut self) {
        for i in 0..self.channels_for_cur_subframe {
            let c = self.chan_idx[i];
            let ch = &mut self.channel[c];
            let mut winlen = ch.prev_block_len;
            let mut start = ch.coeffs as isize - (winlen >> 1) as isize;
            if self.subframe_len < winlen {
                start += ((winlen - self.subframe_len) >> 1) as isize;
                winlen = self.subframe_len;
            }
            let wi = ilog2(winlen as u32) as usize;
            if wi < BLOCK_MIN_BITS as usize || start < 0 { ch.prev_block_len = self.subframe_len; continue; }
            let w = &self.windows[wi - BLOCK_MIN_BITS as usize];
            let len = winlen >> 1;
            let b = start as usize;
            let buf = &mut ch.out;
            if b + 2 * len > buf.len() { ch.prev_block_len = self.subframe_len; continue; }
            for k in 0..len {
                let s0 = buf[b + k];
                let s1 = buf[b + 2 * len - 1 - k];
                let wi = w[k];
                let wj = w[2 * len - 1 - k];
                buf[b + k] = s0 * wj - s1 * wi;
                buf[b + 2 * len - 1 - k] = s0 * wi + s1 * wj;
            }
            ch.prev_block_len = self.subframe_len;
        }
    }

    fn decode_subframe(&mut self, g: &mut Gb) -> Result<(), ()> {
        let mut offset = self.samples_per_frame;
        let mut subframe_len = self.samples_per_frame;
        let mut total_samples = self.samples_per_frame * self.nch;
        let mut transmit_coeffs = false;
        for ch in self.channel.iter_mut() {
            ch.grouped = false;
            if offset > ch.decoded_samples {
                offset = ch.decoded_samples;
                subframe_len = ch.subframe_len[ch.cur_subframe.min(MAX_SUBFRAMES - 1)];
            }
        }
        self.channels_for_cur_subframe = 0;
        for i in 0..self.nch {
            let ch = &mut self.channel[i];
            let cs = ch.cur_subframe.min(MAX_SUBFRAMES - 1);
            total_samples = total_samples.wrapping_sub(ch.decoded_samples);
            if offset == ch.decoded_samples && subframe_len == ch.subframe_len[cs] {
                total_samples = total_samples.wrapping_sub(ch.subframe_len[cs]);
                ch.decoded_samples += ch.subframe_len[cs];
                self.chan_idx[self.channels_for_cur_subframe] = i;
                self.channels_for_cur_subframe += 1;
            }
        }
        if total_samples == 0 { self.parsed_all_subframes = true; }
        if subframe_len == 0 || self.channels_for_cur_subframe == 0 { return Err(()); }
        self.table_idx = ilog2((self.samples_per_frame / subframe_len) as u32) as usize;
        if self.table_idx >= BLOCK_SIZES { return Err(()); }
        self.num_bands = self.num_sfb[self.table_idx];
        let cutoff = self.subwoofer_cutoffs[self.table_idx];
        let off = offset + (self.samples_per_frame >> 1);
        for i in 0..self.channels_for_cur_subframe {
            let c = self.chan_idx[i];
            self.channel[c].coeffs = off;
        }
        if off + subframe_len > BLOCK_MAX_SIZE + BLOCK_MAX_SIZE / 2 { return Err(()); }
        self.subframe_len = subframe_len;
        self.esc_len = ilog2(subframe_len as u32 - 1) + 1;
        if g.bit() {
            let mut num_fill_bits = g.get(2) as usize;
            if num_fill_bits == 0 {
                let len = g.get(4);
                num_fill_bits = g.get(len) as usize + 1;
            }
            if g.pos + num_fill_bits > self.num_saved_bits { return Err(()); }
            g.skip(num_fill_bits);
        }
        if g.bit() { return Err(()); }
        self.decode_channel_transform(g)?;
        for i in 0..self.channels_for_cur_subframe {
            let c = self.chan_idx[i];
            self.channel[c].transmit_coefs = g.bit();
            if self.channel[c].transmit_coefs { transmit_coeffs = true; }
        }
        if transmit_coeffs {
            let mut quant_step = (90 * self.bits_per_sample as i32) >> 4;
            self.transmit_num_vec_coeffs = g.bit();
            if self.transmit_num_vec_coeffs {
                let num_bits = ilog2(((subframe_len + 3) / 4) as u32) + 1;
                for i in 0..self.channels_for_cur_subframe {
                    let c = self.chan_idx[i];
                    let nvc = (g.get(num_bits) as usize) << 2;
                    if nvc > subframe_len { return Err(()); }
                    self.channel[c].num_vec_coeffs = nvc;
                }
            } else {
                for i in 0..self.channels_for_cur_subframe {
                    let c = self.chan_idx[i];
                    self.channel[c].num_vec_coeffs = subframe_len;
                }
            }
            let mut step = g.sget(6);
            quant_step += step;
            if step == -32 || step == 31 {
                let sign = (step == 31) as i32 - 1;
                let mut quant = 0i32;
                while g.pos + 5 < self.num_saved_bits {
                    step = g.get(5) as i32;
                    if step != 31 { break; }
                    quant += 31;
                }
                quant_step += ((quant + step) ^ sign) - sign;
            }
            if self.channels_for_cur_subframe == 1 {
                self.channel[self.chan_idx[0]].quant_step = quant_step;
            } else {
                let modifier_len = g.get(3);
                for i in 0..self.channels_for_cur_subframe {
                    let c = self.chan_idx[i];
                    self.channel[c].quant_step = quant_step;
                    if g.bit() {
                        if modifier_len > 0 {
                            self.channel[c].quant_step += g.get(modifier_len) as i32 + 1;
                        } else {
                            self.channel[c].quant_step += 1;
                        }
                    }
                }
            }
            self.decode_scale_factors(g)?;
        }
        for i in 0..self.channels_for_cur_subframe {
            let c = self.chan_idx[i];
            if self.channel[c].transmit_coefs && g.pos < self.num_saved_bits {
                // (the reference ignores a coefficient decoding error here)
                let _ = self.decode_coeffs(g, c);
            } else {
                let co = self.channel[c].coeffs;
                self.channel[c].out[co..co + subframe_len].fill(0.0);
            }
        }
        if transmit_coeffs {
            let ti = ilog2(subframe_len as u32) as usize - BLOCK_MIN_BITS as usize;
            self.inverse_channel_transform();
            for i in 0..self.channels_for_cur_subframe {
                let c = self.chan_idx[i];
                if c as i32 == self.lfe_channel { self.tmp[cutoff.min(subframe_len)..subframe_len].fill(0.0); }
                let nb = self.num_bands;
                let ch = &self.channel[c];
                let sf = &ch.saved_scale_factors[ch.sf_sel];
                for b in 0..nb {
                    let end = self.sfb_offsets[self.table_idx][b + 1].min(subframe_len);
                    let start = self.sfb_offsets[self.table_idx][b];
                    let exp = ch.quant_step - (ch.max_scale_factor - sf[b]) * ch.scale_factor_step;
                    let quant = 10f64.powf(exp as f64 / 20.0) as f32;
                    for k in start..end.max(start) { self.tmp[k] = ch.out[ch.coeffs + k] * quant; }
                }
                let co = self.channel[c].coeffs;
                if let Some(m) = self.mdct.get_mut(ti).and_then(|m| m.as_mut()) {
                    let (tmp, out) = (&self.tmp, &mut self.channel[c].out);
                    m.half(&tmp[..subframe_len], &mut out[co..co + subframe_len]);
                } else {
                    return Err(());
                }
            }
        }
        self.window();
        for i in 0..self.channels_for_cur_subframe {
            let c = self.chan_idx[i];
            if self.channel[c].cur_subframe >= self.channel[c].num_subframes { return Err(()); }
            self.channel[c].cur_subframe += 1;
        }
        Ok(())
    }

    /// One frame; Ok(more frames follow in the packet). Sets `got` and `frame` when it outputs one.
    fn decode_frame(&mut self, g: &mut Gb) -> bool {
        let mut len = 0usize;
        if self.len_prefix { len = g.get(self.log2_frame_size) as usize; }
        if self.decode_tilehdr(g).is_err() {
            self.packet_loss = true;
            return false;
        }
        if self.nch > 1 && g.bit() && g.bit() {
            for _ in 0..self.nch * self.nch { g.skip(4); }
        }
        if self.drc { g.skip(8); }
        if g.bit() {
            let nb = ilog2((self.samples_per_frame * 2) as u32);
            if g.bit() { self.trim_start = g.get(nb) as usize; }
            if g.bit() { self.trim_end = g.get(nb) as usize; }
        } else {
            self.trim_start = 0;
            self.trim_end = 0;
        }
        self.parsed_all_subframes = false;
        for ch in self.channel.iter_mut() {
            ch.decoded_samples = 0;
            ch.cur_subframe = 0;
            ch.reuse_sf = false;
        }
        let mut guard = 0;
        while !self.parsed_all_subframes {
            guard += 1;
            if guard > MAX_SUBFRAMES * MAX_CH + 1 || self.decode_subframe(g).is_err() {
                self.packet_loss = true;
                return false;
            }
        }
        let spf = self.samples_per_frame;
        let nch = self.nch;
        self.frame.resize(spf * nch, 0.0);
        for c in 0..nch {
            self.frame[c * spf..c * spf + spf].copy_from_slice(&self.channel[c].out[..spf]);
            self.channel[c].out.copy_within(spf..spf + spf / 2, 0);
        }
        self.frames_decoded += 1;
        if self.skip_frame {
            self.skip_frame = false;
            self.got = false;
        } else {
            self.got = true;
        }
        if self.len_prefix {
            let used = g.pos as isize - self.frame_offset as isize;
            if len as isize != used + 2 {
                self.packet_loss = true;
                return false;
            }
            g.skip((len as isize - used - 1).max(0) as usize);
        } else {
            while g.pos < self.num_saved_bits && !g.bit() {}
        }
        g.bit()
    }

    /// Runs decode_frame on the reservoir.
    fn frame_in_reservoir(&mut self) -> bool {
        let fd = std::mem::take(&mut self.frame_data);
        let mut g = Gb { b: &fd, pos: self.gb_pos, size: self.gb_size };
        let more = self.decode_frame(&mut g);
        self.gb_pos = g.pos;
        self.frame_data = fd;
        more
    }

    // ---------------------------------------------------------------------------------------------------------------
    // packets and the bit reservoir
    // ---------------------------------------------------------------------------------------------------------------

    fn save_bits(&mut self, g: &mut Gb, len: isize, append: bool) {
        let buflen;
        if !append {
            self.frame_offset = g.pos & 7;
            self.num_saved_bits = self.frame_offset;
            self.pb.pos = 0;
            buflen = (self.num_saved_bits as isize + len + 7) >> 3;
        } else {
            buflen = (self.pb.pos as isize + len + 7) >> 3;
        }
        if len <= 0 || buflen > MAX_FRAMESIZE as isize {
            self.packet_loss = true;
            return;
        }
        let mut len = len as usize;
        self.num_saved_bits += len;
        if !append {
            self.pb.copy(&mut self.frame_data, g.b, g.pos >> 3, self.num_saved_bits);
        } else {
            let align = (8 - (g.pos & 7)).min(len);
            let v = g.get(align as u32);
            self.pb.put(&mut self.frame_data, align as u32, v);
            len -= align;
            self.pb.copy(&mut self.frame_data, g.b, g.pos >> 3, len);
        }
        g.skip(len);
        // what a flush leaves: zeros after the last bit in its byte
        let p = self.pb.pos;
        if p & 7 != 0 {
            if let Some(x) = self.frame_data.get_mut(p >> 3) { *x &= !(0xFFu8 >> (p & 7)); }
        }
        self.gb_pos = self.frame_offset;
        self.gb_size = self.num_saved_bits;
    }

    /// One call of the reference's packet decoder on `pkt` (what is left of a media object): the bytes consumed, or
    /// None for an error (the rest of the object is dropped). A decoded frame goes onto `out`.
    fn decode_packet(&mut self, pkt: &[u8], out: &mut Vec<f32>, marks: &mut Vec<(usize, i64)>) -> Option<usize> {
        self.got = false;
        let mut pg;
        let buf_bit_size;
        if self.packet_done || self.packet_loss {
            self.packet_done = false;
            if pkt.len() < self.block_align {
                self.packet_loss = true;
                return None;
            }
            self.next_packet_start = pkt.len() - self.block_align;
            buf_bit_size = self.block_align * 8;
            pg = Gb::new(pkt, buf_bit_size);
            let seq = pg.get(4);
            pg.skip(2);
            let mut nbpf = pg.get(self.log2_frame_size) as isize;
            if !self.packet_loss && ((self.packet_sequence_number + 1) & 15) != seq { self.packet_loss = true; }
            self.packet_sequence_number = seq;
            if nbpf > 0 {
                let remaining = buf_bit_size as isize - pg.pos as isize;
                if nbpf >= remaining {
                    nbpf = remaining;
                    self.packet_done = true;
                }
                self.save_bits(&mut pg, nbpf, true);
                if !self.packet_loss { self.frame_in_reservoir(); }
            }
            if self.packet_loss {
                self.num_saved_bits = 0;
                self.packet_loss = false;
            }
        } else {
            if pkt.len() < self.next_packet_start {
                self.packet_loss = true;
                return None;
            }
            buf_bit_size = (pkt.len() - self.next_packet_start) * 8;
            pg = Gb::new(pkt, buf_bit_size);
            pg.skip(self.packet_offset);
            let remaining = buf_bit_size as isize - pg.pos as isize;
            let fs = if self.len_prefix && remaining > self.log2_frame_size as isize { pg.show(self.log2_frame_size) as isize } else { 0 };
            if self.len_prefix && remaining > self.log2_frame_size as isize && fs != 0 && fs <= remaining {
                self.save_bits(&mut pg, fs, false);
                if !self.packet_loss { self.packet_done = !self.frame_in_reservoir(); }
            } else if !self.len_prefix && self.num_saved_bits > self.gb_pos {
                self.packet_done = !self.frame_in_reservoir();
            } else {
                self.packet_done = true;
            }
        }
        let remaining = buf_bit_size as isize - pg.pos as isize;
        if remaining < 0 { self.packet_loss = true; }
        if self.packet_done && !self.packet_loss && remaining > 0 { self.save_bits(&mut pg, remaining, false); }
        self.packet_offset = pg.pos & 7;
        if self.packet_loss { return None; }
        let spf = self.samples_per_frame;
        let (mut from, mut to) = (0usize, spf);
        if self.trim_start > 0 {
            if self.trim_start < to - from { from += self.trim_start; } else { self.got = false; }
            self.trim_start = 0;
        }
        if self.trim_end > 0 {
            if self.trim_end < to - from { to -= self.trim_end; } else { self.got = false; }
            self.trim_end = 0;
        }
        if self.got {
            let k = self.base + self.frames_decoded as i64 - 1;
            if k == 1 && self.t1.is_none() { self.t1 = Some(from as i64); }
            marks.push((out.len() / self.nch, self.position(k, from)));
            let nch = self.nch;
            let base = out.len();
            out.resize(base + (to - from) * nch, 0.0);
            for c in 0..nch {
                let src = &self.frame[c * spf..c * spf + spf];
                for (k, i) in (from..to).enumerate() { out[base + k * nch + c] = src[i]; }
            }
        }
        Some(pg.pos >> 3)
    }

    /// Where sample `from` of frame `k` lands in the output: the first frame decoded is never output, and the
    /// first one output may be trimmed at its start.
    pub fn position(&self, k: i64, from: usize) -> i64 { (k - 1) * self.samples_per_frame as i64 - self.t1.unwrap_or(0) + from as i64 }

    /// Decodes a media object, appending interleaved samples to `out` and, for each frame, (its offset in `out`,
    /// its position in the output).
    pub fn decode(&mut self, obj: &[u8], out: &mut Vec<f32>, marks: &mut Vec<(usize, i64)>) {
        let mut p = 0usize;
        let mut stall = 0;
        while p < obj.len() {
            match self.decode_packet(&obj[p..], out, marks) {
                None => return,
                Some(n) => {
                    if n >= obj.len() - p { return; }
                    if n == 0 && !self.got {
                        stall += 1;
                        if stall > 64 { return; }
                    } else {
                        stall = 0;
                    }
                    p += n;
                }
            }
        }
    }

    /// The end of the stream. The reference's decoder doesn't drain (it isn't a delay codec), so the last half
    /// frame of overlap is not output; nor is it here, so the lengths agree.
    pub fn flush(&mut self, _out: &mut Vec<f32>, _marks: &mut Vec<(usize, i64)>) {}

    /// The bits the packet at the start of `obj` hands to the frame begun before it (0: a frame starts there).
    pub fn prev_frame_bits(&self, obj: &[u8]) -> u32 {
        let mut g = Gb::new(obj, obj.len() * 8);
        g.skip(6);
        g.get(self.log2_frame_size)
    }
}
