//! Dolby TrueHD (.thd) and Meridian Lossless Packing (.mlp) raw bitstreams, decoded by Grovr itself.
//!
//! A stream is a chain of access units (AUs), each 40·2^k samples long (40 at 44.1/48 kHz … 160 at 176.4/192 kHz).
//! Every so often an AU starts with a major sync (rate, channel arrangement, substream count), and its substreams
//! start with restart headers, so decoding can begin there. Each AU carries one to four substreams: TrueHD's first
//! is a stereo presentation, the next ones add channels for 5.1/7.1 (later substreams can read the channels earlier
//! ones decoded, so all of them up to the chosen one are decoded into one shared buffer). We decode the
//! highest-channel presentation (substream 2 at most: an Atmos fourth substream holds object data, not PCM).
//! A substream is blocks of residuals (Huffman MSBs + raw LSBs), each channel through its FIR/IIR predictor, then
//! the primitive matrices (with their noise and bypassed LSBs) rebuild the channels, which are shifted, reordered
//! from the TrueHD/MLP channel assignment into WAV order and written out as 24-bit (or 16-bit) integers.
//!
//! Checks: the AU header parity, the major sync CRC, each substream's parity byte and CRC-8 (an AU that fails it is
//! muted rather than played as noise) and the restart headers' lossless check (an XOR of all output samples).
//! The arithmetic follows FFmpeg's decoder (libavcodec/mlpdec.c) exactly, so the output is bit-identical to it.
//!
//! Seeking: an index of major syncs (byte offset, frame) built by walking the AU chain once per file (cached), then
//! decoding from the sync before the wanted frame. The length is the AU count up to the last major sync plus a decode
//! of the stream from there (the very last AU may be shortened by an end-of-stream marker).
use super::{Info, Stream};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const EXTS: &[&str] = &["thd", "mlp", "truehd"];

const MAX_CH: usize = 8;
const MAX_BLOCK: usize = 160;
const MAX_POW2: usize = 256;
const MAX_AU_BYTES: usize = 0xfff * 2;

// ---------- checksums (FFmpeg's av_crc, MSB-first tables stored byte-swapped)

const fn crc_table(bits: u32, poly: u32) -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u32) << 24;
        let mut j = 0;
        while j < 8 {
            c = (c << 1) ^ ((poly << (32 - bits)) & (((c as i32) >> 31) as u32));
            j += 1;
        }
        t[i] = c.swap_bytes();
        i += 1;
    }
    t
}
static CRC_63: [u32; 256] = crc_table(8, 0x63);
static CRC_2D: [u32; 256] = crc_table(16, 0x2D);
static CRC_1D: [u32; 256] = crc_table(8, 0x1D);

fn crc(t: &[u32; 256], mut c: u32, b: &[u8]) -> u32 {
    for &x in b { c = t[((c as u8) ^ x) as usize] ^ (c >> 8); }
    c
}
/// The major sync's 16-bit check over `n` bytes (the last two XORed in, as MLP does).
fn checksum16(b: &[u8], n: usize) -> u16 { (crc(&CRC_2D, 0, &b[..n - 2]) as u16) ^ u16::from_le_bytes([b[n - 2], b[n - 1]]) }
fn checksum8(b: &[u8], n: usize) -> u8 { (crc(&CRC_63, 0x3c, &b[..n - 1]) as u8) ^ b[n - 1] }
fn parity(b: &[u8]) -> u8 { b.iter().fold(0, |a, &x| a ^ x) }
fn xor32to8(v: u32) -> u8 { let v = v ^ (v >> 16); (v ^ (v >> 8)) as u8 }
/// The restart header's 8-bit check: `bits` bits starting two bits into `b`.
fn restart_checksum(b: &[u8], bits: usize) -> u8 {
    let nb = (bits + 2) / 8;
    if nb == 0 || nb > b.len() { return 0; }
    let mut c = crc(&CRC_1D, (b[0] & 0xC0) as u32, &b[..nb - 1]) ^ b[nb - 1] as u32;
    let next = b.get(nb).copied().unwrap_or(0);
    for i in 0..((bits + 2) & 7) {
        c <<= 1;
        if c & 0x100 != 0 { c ^= 0x11D; }
        c ^= ((next >> (7 - i)) & 1) as u32;
    }
    c as u8
}

// ---------- bits

struct Bits<'a> { b: &'a [u8], pos: usize }
impl<'a> Bits<'a> {
    fn new(b: &'a [u8]) -> Self { Bits { b, pos: 0 } }
    /// The next 57+ bits, MSB first (zeros past the end).
    #[inline(always)]
    fn peek64(&self) -> u64 {
        let i = self.pos >> 3;
        let w = if i + 8 <= self.b.len() {
            u64::from_be_bytes([self.b[i], self.b[i + 1], self.b[i + 2], self.b[i + 3], self.b[i + 4], self.b[i + 5], self.b[i + 6], self.b[i + 7]])
        } else {
            let mut t = [0u8; 8];
            if i < self.b.len() { let n = self.b.len() - i; t[..n].copy_from_slice(&self.b[i..]); }
            u64::from_be_bytes(t)
        };
        w << (self.pos & 7)
    }
    #[inline(always)]
    fn get(&mut self, n: u32) -> u32 {
        if n == 0 { return 0; }
        let v = (self.peek64() >> (64 - n)) as u32;
        self.pos += n as usize;
        v
    }
    #[inline(always)]
    fn sbits(&mut self, n: u32) -> i32 { if n == 0 { return 0; } (((self.get(n) as u64) << (64 - n)) as i64 >> (64 - n)) as i32 }
    #[inline(always)]
    fn bit(&mut self) -> bool { self.get(1) != 0 }
    fn skip(&mut self, n: usize) { self.pos = self.pos.saturating_add(n); }
}

// ---------- major sync

const AV_FL: u64 = 1; const AV_FR: u64 = 2; const AV_FC: u64 = 4; const AV_LFE: u64 = 8;
const AV_BL: u64 = 0x10; const AV_BR: u64 = 0x20; const AV_FLC: u64 = 0x40; const AV_FRC: u64 = 0x80;
const AV_BC: u64 = 0x100; const AV_SL: u64 = 0x200; const AV_SR: u64 = 0x400; const AV_TC: u64 = 0x800;
const AV_TFL: u64 = 0x1000; const AV_TFC: u64 = 0x2000; const AV_TFR: u64 = 0x4000;
const AV_WL: u64 = 1 << 31; const AV_WR: u64 = 1 << 32; const AV_SDL: u64 = 1 << 33; const AV_SDR: u64 = 1 << 34; const AV_LFE2: u64 = 1 << 35;
const L_MONO: u64 = AV_FC;
const L_STEREO: u64 = AV_FL | AV_FR;
const L_2_1: u64 = L_STEREO | AV_BC;
const L_QUAD: u64 = L_STEREO | AV_BL | AV_BR;
const L_SURROUND: u64 = L_STEREO | AV_FC;
const L_4_0: u64 = L_SURROUND | AV_BC;
const L_5_0B: u64 = L_SURROUND | AV_BL | AV_BR;
const L_5_1B: u64 = L_5_0B | AV_LFE;

/// MLP's channel arrangements (5 bits) as channel masks.
const MLP_LAYOUT: [u64; 21] = [
    L_MONO, L_STEREO, L_2_1, L_QUAD, L_STEREO | AV_LFE, L_2_1 | AV_LFE, L_QUAD | AV_LFE, L_SURROUND, L_4_0, L_5_0B,
    L_SURROUND | AV_LFE, L_4_0 | AV_LFE, L_5_1B, L_4_0, L_5_0B, L_SURROUND | AV_LFE, L_4_0 | AV_LFE, L_5_1B,
    L_QUAD | AV_LFE, L_5_0B, L_5_1B,
];
/// TrueHD's channel arrangement bits: LR, C, LFE, LRs, LRvh, LRc, LRrs, Cs, Ts, LRsd, LRw, Cvh, LFE2.
const THD_LAYOUT: [u64; 13] = [AV_FL | AV_FR, AV_FC, AV_LFE, AV_SL | AV_SR, AV_TFL | AV_TFR, AV_FLC | AV_FRC, AV_BL | AV_BR, AV_BC, AV_TC, AV_SDL | AV_SDR, AV_WL | AV_WR, AV_TFC, AV_LFE2];
/// TrueHD's channel order (as channel bit numbers), which its channel assignment indexes.
const THD_ORDER: [u8; 20] = [0, 1, 2, 3, 9, 10, 12, 14, 6, 7, 4, 5, 8, 11, 33, 34, 31, 32, 13, 35];

fn thd_layout(map: u32) -> u64 { (0..13).filter(|i| map >> i & 1 != 0).fold(0, |l, i| l | THD_LAYOUT[i]) }
fn rate_of(bits: u32) -> u32 { if bits == 0xF { 0 } else { (if bits & 8 != 0 { 44100 } else { 48000 }) << (bits & 7) } }

#[derive(Clone, Copy, Debug)]
struct Major {
    truehd: bool,
    size: usize,
    bits1: u32,
    bits2: u32,
    rate: u32,
    rate2: u32,
    arrangement: u32,
    mlp_layout: u64,
    layout1: u64,
    layout2: u64,
    au_size: usize,
    au_pow2: usize,
    substreams: usize,
    substream_info: u8,
}

/// The major sync at the start of an AU's body (after its 4-byte header), checksum verified.
fn parse_major(b: &[u8]) -> Option<Major> {
    if b.len() < 28 { return None; }
    let mut size = 28;
    if b[..4] == [0xf8, 0x72, 0x6f, 0xba] && b[25] & 1 != 0 { size += 2 + (b[26] >> 4) as usize * 2; }
    if b.len() < size || checksum16(b, size - 2) != u16::from_le_bytes([b[size - 2], b[size - 1]]) { return None; }
    let mut g = Bits::new(b);
    if g.get(24) != 0xf8726f { return None; }
    let ty = g.get(8);
    let quants = |q: u32| [16u32, 20, 24].get(q as usize).copied().unwrap_or(0);
    let (truehd, bits1, bits2, ratebits, rate2, arrangement, mlp_layout, layout1, layout2);
    if ty == 0xbb {
        truehd = false;
        bits1 = quants(g.get(4));
        bits2 = quants(g.get(4));
        ratebits = g.get(4);
        rate2 = rate_of(g.get(4));
        g.skip(11);
        arrangement = g.get(5);
        mlp_layout = MLP_LAYOUT.get(arrangement as usize).copied().unwrap_or(0);
        layout1 = 0;
        layout2 = 0;
    } else if ty == 0xba {
        truehd = true;
        bits1 = 24;
        bits2 = 0;
        ratebits = g.get(4);
        rate2 = 0;
        g.skip(4 + 2 + 2);
        arrangement = g.get(5);
        layout1 = thd_layout(arrangement);
        g.skip(2);
        layout2 = thd_layout(g.get(13));
        mlp_layout = 0;
    } else {
        return None;
    }
    g.skip(48 + 16);
    let substreams = g.get(4) as usize;
    g.skip(4);
    let substream_info = g.get(8) as u8;
    Some(Major {
        truehd, size, bits1, bits2, rate: rate_of(ratebits), rate2, arrangement, mlp_layout, layout1, layout2,
        au_size: 40 << (ratebits & 7), au_pow2: 64 << (ratebits & 7), substreams, substream_info,
    })
}

/// The channel count the stream announces (what a demuxer reports: the 8-channel presentation if there is one).
fn announced_channels(m: &Major) -> u32 {
    if !m.truehd { m.mlp_layout.count_ones() } else if m.layout2 != 0 { m.layout2.count_ones() } else { m.layout1.count_ones() }
}

// ---------- the decoder

#[derive(Clone, Copy, Default)]
struct Filter { order: u8, shift: u8, state: [i32; 8] }

#[derive(Clone, Copy, Default)]
struct ChanParams {
    fir: Filter,
    iir: Filter,
    coeff: [[i32; 8]; 2],
    huff_offset: i32,
    sign_huff_offset: i32,
    codebook: u8,
    huff_lsbs: u8,
}

#[derive(Clone, Copy, Default)]
struct Sub {
    restart_seen: bool,
    end_of_stream: bool,
    noise_type: bool,
    min_channel: usize,
    max_channel: usize,
    coded_channels: u64,
    max_matrix_channel: usize,
    ch_assign: [u8; MAX_CH],
    mask: u64,
    cp: [ChanParams; MAX_CH],
    noise_shift: u32,
    noisegen_seed: u32,
    data_check_present: bool,
    param_presence: u8,
    num_matrices: usize,
    matrix_out_ch: [u8; 8],
    lsb_bypass: [bool; 8],
    matrix_coeff: [[i32; MAX_CH]; 8],
    matrix_noise_shift: [u8; 8],
    quant_step: [u8; MAX_CH],
    blocksize: usize,
    blockpos: usize,
    output_shift: [u8; MAX_CH],
    lossless_check: u32,
}

const PARAM_BLOCKSIZE: u8 = 1 << 7;
const PARAM_MATRIX: u8 = 1 << 6;
const PARAM_OUTSHIFT: u8 = 1 << 5;
const PARAM_QUANTSTEP: u8 = 1 << 4;
const PARAM_FIR: u8 = 1 << 3;
const PARAM_IIR: u8 = 1 << 2;
const PARAM_HUFFOFFSET: u8 = 1 << 1;
const PARAM_PRESENCE: u8 = 1;

/// MLP's three residual codebooks: (code, length) per symbol.
const HUFF: [[(u16, u8); 18]; 3] = [
    [(0x01, 9), (0x01, 8), (0x01, 7), (0x01, 6), (0x01, 5), (0x01, 4), (0x01, 3), (0x04, 3), (0x05, 3), (0x06, 3), (0x07, 3), (0x03, 3), (0x05, 4), (0x09, 5), (0x11, 6), (0x21, 7), (0x41, 8), (0x81, 9)],
    [(0x01, 9), (0x01, 8), (0x01, 7), (0x01, 6), (0x01, 5), (0x01, 4), (0x01, 3), (0x02, 2), (0x03, 2), (0x03, 3), (0x05, 4), (0x09, 5), (0x11, 6), (0x21, 7), (0x41, 8), (0x81, 9), (0, 0), (0, 0)],
    [(0x01, 9), (0x01, 8), (0x01, 7), (0x01, 6), (0x01, 5), (0x01, 4), (0x01, 3), (0x01, 1), (0x03, 3), (0x05, 4), (0x09, 5), (0x11, 6), (0x21, 7), (0x41, 8), (0x81, 9), (0, 0), (0, 0), (0, 0)],
];

const NOISE_TABLE: [i8; 256] = [
    30, 51, 22, 54, 3, 7, -4, 38, 14, 55, 46, 81, 22, 58, -3, 2, 52, 31, -7, 51, 15, 44, 74, 30, 85, -17, 10, 33, 18, 80, 28, 62,
    10, 32, 23, 69, 72, 26, 35, 17, 73, 60, 8, 56, 2, 6, -2, -5, 51, 4, 11, 50, 66, 76, 21, 44, 33, 47, 1, 26, 64, 48, 57, 40,
    38, 16, -10, -28, 92, 22, -18, 29, -10, 5, -13, 49, 19, 24, 70, 34, 61, 48, 30, 14, -6, 25, 58, 33, 42, 60, 67, 17, 54, 17, 22, 30,
    67, 44, -9, 50, -11, 43, 40, 32, 59, 82, 13, 49, -14, 55, 60, 36, 48, 49, 31, 47, 15, 12, 4, 65, 1, 23, 29, 39, 45, -2, 84, 69,
    0, 72, 37, 57, 27, 41, -15, -16, 35, 31, 14, 61, 24, 0, 27, 24, 16, 41, 55, 34, 53, 9, 56, 12, 25, 29, 53, 5, 20, -20, -8, 20,
    13, 28, -3, 78, 38, 16, 11, 62, 46, 29, 21, 24, 46, 65, 43, -23, 89, 18, 74, 21, 38, -12, 19, 12, -19, 8, 15, 33, 4, 57, 9, -8,
    36, 35, 26, 28, 7, 83, 63, 79, 75, 11, 3, 87, 37, 47, 34, 40, 39, 19, 20, 42, 27, 34, 39, 77, 13, 42, 59, 64, 45, -1, 32, 37,
    45, -5, 53, -6, 7, 36, 50, 23, 6, 32, 9, -21, 18, 71, 27, 52, -25, 31, 35, 42, -1, 68, 63, 52, 26, 43, 66, 37, 41, 25, 40, 70,
];

type Res<T> = Result<T, ()>;

struct Dec {
    truehd: bool,
    params_valid: bool,
    substreams: usize,
    substream_info: u8,
    max_decoded: usize,
    needs_reordering: bool,
    au_size: usize,
    au_pow2: usize,
    /// The output layout's channel count as the decoder sees it (FFmpeg's avctx channel count).
    nb_channels: u32,
    sub: [Sub; 4],
    matrix_changed: u32,
    filter_changed: [[u32; 2]; MAX_CH],
    noise: [i8; MAX_POW2],
    lsbs: [[u8; MAX_CH]; MAX_BLOCK],
    samples: [[i32; MAX_CH]; MAX_BLOCK],
    /// The filters' scratch histories (FIR outputs, IIR errors).
    fbuf: [i32; MAX_BLOCK + 8],
    ibuf: [i32; MAX_BLOCK + 8],
    /// 9-bit lookup per codebook: (symbol, code length; 0 = invalid).
    vlc: [[(u8, u8); 512]; 3],
    /// Set when a substream's parity or CRC failed in the AU just decoded.
    bad_crc: bool,
    /// Set when the AU just decoded ended the stream (its length may be shortened).
    eos: bool,
    pub crc_failures: u64,
    pub lossless_failures: u64,
    pub lossless_checks: u64,
}

impl Dec {
    fn new(truehd: bool, nb_channels: u32) -> Box<Dec> {
        let mut vlc = [[(0u8, 0u8); 512]; 3];
        for (cb, t) in HUFF.iter().enumerate() {
            for (sym, &(code, len)) in t.iter().enumerate() {
                if len == 0 { continue; }
                let base = (code as usize) << (9 - len);
                for k in 0..(1usize << (9 - len)) { vlc[cb][base | k] = (sym as u8, len); }
            }
        }
        let mut sub = [Sub::default(); 4];
        for s in &mut sub { s.lossless_check = 0xffff_ffff; }
        Box::new(Dec {
            truehd, params_valid: false, substreams: 0, substream_info: 0, max_decoded: 0, needs_reordering: false, au_size: 0, au_pow2: 0,
            nb_channels, sub, matrix_changed: 0, filter_changed: [[0; 2]; MAX_CH], noise: [0; MAX_POW2], lsbs: [[0; MAX_CH]; MAX_BLOCK],
            samples: [[0; MAX_CH]; MAX_BLOCK], fbuf: [0; MAX_BLOCK + 8], ibuf: [0; MAX_BLOCK + 8], vlc, bad_crc: false, eos: false, crc_failures: 0, lossless_failures: 0, lossless_checks: 0,
        })
    }

    fn read_major_sync(&mut self, b: &[u8]) -> Res<usize> {
        let mh = parse_major(b).ok_or(())?;
        if mh.bits1 == 0 || mh.bits2 > mh.bits1 { return Err(()); }
        if mh.rate2 != 0 && mh.rate2 != mh.rate { return Err(()); }
        if mh.rate == 0 || mh.rate > 192000 || mh.au_size > MAX_BLOCK || mh.au_pow2 > MAX_POW2 { return Err(()); }
        if mh.substreams == 0 || (!self.truehd && mh.substreams > 2) || mh.substreams > 4 { return Err(()); }
        if mh.truehd != self.truehd { return Err(()); }
        self.au_size = mh.au_size;
        self.au_pow2 = mh.au_pow2;
        self.substreams = mh.substreams;
        self.substream_info = mh.substream_info;
        self.max_decoded = (mh.substreams - 1).min(2);
        self.params_valid = true;
        for s in &mut self.sub { s.restart_seen = false; }
        // each substream's layout: the first is stereo when there are more; the others come from the major sync
        if !self.truehd {
            let i = (mh.substreams > 1) as usize;
            if i == 1 { self.sub[0].mask = L_STEREO; }
            self.sub[i].mask = mh.mlp_layout;
        } else {
            let (c1, c2) = (mh.layout1.count_ones(), mh.layout2.count_ones());
            self.sub[1].mask = mh.layout1;
            if c1 == 2 && c2 == 2 { self.sub[0].mask = L_STEREO; }
            if mh.substreams > 1 { self.sub[0].mask = L_STEREO; }
            if mh.substreams == 1 && c1 == 1 && c2 == 1 { self.sub[0].mask = L_MONO; }
            if mh.substreams > 2 { self.sub[2].mask = if mh.layout2 != 0 { mh.layout2 } else { mh.layout1 }; }
            if mh.substreams == 2 { self.sub[1].mask = mh.layout2; }
        }
        self.needs_reordering = (18..=20).contains(&mh.arrangement);
        Ok(mh.size)
    }

    fn read_restart_header(&mut self, g: &mut Bits, data: &[u8], si: usize) -> Res<()> {
        let truehd = self.truehd;
        let is_max = si == self.max_decoded;
        let start = g.pos;
        if g.get(13) != 0x31ea >> 1 { return Err(()); }
        let noise_type = g.bit();
        if !truehd && noise_type { return Err(()); }
        g.skip(16); // output timestamp
        let min_channel = g.get(4) as usize;
        let max_channel = g.get(4) as usize;
        let max_matrix_channel = g.get(4) as usize;
        if max_matrix_channel > if truehd { 7 } else { 5 } { return Err(()); }
        if max_matrix_channel > 5 && !noise_type { return Err(()); }
        if max_channel + 1 > MAX_CH || max_channel + 1 < min_channel { return Err(()); }
        let s = &mut self.sub[si];
        s.min_channel = min_channel;
        s.max_channel = max_channel;
        let n = (max_channel + 1 - min_channel) as u32;
        s.coded_channels = ((1u64 << n) - 1) << min_channel;
        s.max_matrix_channel = max_matrix_channel;
        s.noise_type = noise_type;
        s.noise_shift = g.get(4);
        s.noisegen_seed = g.get(23);
        g.skip(19);
        s.data_check_present = g.bit();
        let lossless_check = g.get(8) as u8;
        if is_max && s.lossless_check != 0xffff_ffff {
            self.lossless_checks += 1;
            if xor32to8(s.lossless_check) != lossless_check { self.lossless_failures += 1; }
        }
        g.skip(16);
        s.ch_assign = [0; MAX_CH];
        for ch in 0..=max_matrix_channel {
            let mut a = g.get(6) as usize;
            if truehd {
                // the a-th channel of this substream's layout in TrueHD order, as an index in WAV (mask bit) order
                let mask = s.mask;
                let ch_bit = if (mask.count_ones() as usize) <= a { None } else { THD_ORDER.iter().filter(|&&c| mask >> c & 1 != 0).nth(a).copied() };
                a = match ch_bit { Some(c) => (mask & ((1u64 << c) - 1)).count_ones() as usize, None => usize::MAX };
            }
            if a > max_matrix_channel { return Err(()); }
            s.ch_assign[a] = ch as u8;
        }
        let _restart_ok = restart_checksum(data, g.pos - start) == g.get(8) as u8;
        s.param_presence = 0xff;
        s.num_matrices = 0;
        s.blocksize = 8;
        s.lossless_check = 0;
        s.output_shift = [0; MAX_CH];
        s.quant_step = [0; MAX_CH];
        for ch in min_channel..=max_channel.min(MAX_CH - 1) {
            if ch < min_channel { break; }
            let cp = &mut s.cp[ch];
            cp.fir.order = 0;
            cp.iir.order = 0;
            cp.fir.shift = 0;
            cp.iir.shift = 0;
            cp.huff_offset = 0;
            cp.sign_huff_offset = -(1 << 23);
            cp.codebook = 0;
            cp.huff_lsbs = 24;
        }
        if is_max {
            self.nb_channels = s.mask.count_ones();
            if !truehd && self.needs_reordering {
                if s.mask == L_QUAD | AV_LFE || s.mask == L_5_0B {
                    let i = s.ch_assign[4];
                    s.ch_assign[4] = s.ch_assign[3];
                    s.ch_assign[3] = s.ch_assign[2];
                    s.ch_assign[2] = i;
                } else if s.mask == L_5_1B {
                    s.ch_assign.swap(2, 4);
                    s.ch_assign.swap(3, 5);
                }
            }
        }
        Ok(())
    }

    fn read_filter_params(&mut self, g: &mut Bits, si: usize, ch: usize, filter: usize) -> Res<()> {
        let max_order = if filter == 1 { 4 } else { 8 };
        let fc = &mut self.filter_changed[ch][filter];
        *fc += 1;
        if *fc > 2 { return Err(()); }
        let cp = &mut self.sub[si].cp[ch];
        let order = g.get(4) as usize;
        if order > max_order { return Err(()); }
        let fp = if filter == 1 { &mut cp.iir } else { &mut cp.fir };
        fp.order = order as u8;
        if order > 0 {
            fp.shift = g.get(4) as u8;
            let coeff_bits = g.get(5);
            let coeff_shift = g.get(3);
            if !(1..=16).contains(&coeff_bits) || coeff_bits + coeff_shift > 16 { return Err(()); }
            for i in 0..order { cp.coeff[filter][i] = g.sbits(coeff_bits) << coeff_shift; }
            if g.bit() {
                if filter == 0 { return Err(()); }
                let state_bits = g.get(4);
                let state_shift = g.get(4);
                let fp = &mut cp.iir;
                for i in 0..order { fp.state[i] = if state_bits != 0 { g.sbits(state_bits).wrapping_shl(state_shift) } else { 0 }; }
            }
        }
        Ok(())
    }

    fn read_matrix_params(&mut self, g: &mut Bits, si: usize) -> Res<()> {
        let max_mats = if self.truehd { 8 } else { 6 };
        self.matrix_changed += 1;
        if self.matrix_changed > 2 { return Err(()); }
        let s = &mut self.sub[si];
        s.num_matrices = g.get(4) as usize;
        let fail = |s: &mut Sub| { s.num_matrices = 0; s.matrix_out_ch = [0; 8]; Err(()) };
        if s.num_matrices > max_mats { return fail(s); }
        for mat in 0..s.num_matrices {
            s.matrix_out_ch[mat] = g.get(4) as u8;
            let frac_bits = g.get(4);
            s.lsb_bypass[mat] = g.bit();
            if s.matrix_out_ch[mat] as usize > s.max_matrix_channel || frac_bits > 14 { return fail(s); }
            let max_chan = s.max_matrix_channel + if s.noise_type { 0 } else { 2 };
            for ch in 0..=max_chan.min(MAX_CH - 1) {
                let v = if g.bit() { g.sbits(frac_bits + 2) } else { 0 };
                s.matrix_coeff[mat][ch] = v << (14 - frac_bits);
            }
            s.matrix_noise_shift[mat] = if s.noise_type { g.get(4) as u8 } else { 0 };
        }
        Ok(())
    }

    fn read_channel_params(&mut self, g: &mut Bits, si: usize, ch: usize) -> Res<()> {
        let pf = self.sub[si].param_presence;
        if pf & PARAM_FIR != 0 && g.bit() { self.read_filter_params(g, si, ch, 0)?; }
        if pf & PARAM_IIR != 0 && g.bit() { self.read_filter_params(g, si, ch, 1)?; }
        let cp = &mut self.sub[si].cp[ch];
        if cp.fir.order + cp.iir.order > 8 { return Err(()); }
        if cp.fir.order != 0 && cp.iir.order != 0 && cp.fir.shift != cp.iir.shift { return Err(()); }
        // with only an IIR filter, its precision serves for both
        if cp.fir.order == 0 && cp.iir.order != 0 { cp.fir.shift = cp.iir.shift; }
        if pf & PARAM_HUFFOFFSET != 0 && g.bit() { cp.huff_offset = g.sbits(15); }
        cp.codebook = g.get(2) as u8;
        cp.huff_lsbs = g.get(5) as u8;
        if cp.codebook > 0 && cp.huff_lsbs > 24 { cp.huff_lsbs = 0; return Err(()); }
        Ok(())
    }

    fn read_decoding_params(&mut self, g: &mut Bits, si: usize) -> Res<()> {
        let au_size = self.au_size;
        let mut recompute = 0u32;
        let mut ret = Ok(());
        {
            let s = &mut self.sub[si];
            if s.param_presence & PARAM_PRESENCE != 0 && g.bit() { s.param_presence = g.get(8) as u8; }
            if s.param_presence & PARAM_BLOCKSIZE != 0 && g.bit() {
                s.blocksize = g.get(9) as usize;
                if s.blocksize < 8 || s.blocksize > au_size { s.blocksize = 0; return Err(()); }
            }
        }
        if self.sub[si].param_presence & PARAM_MATRIX != 0 && g.bit() { self.read_matrix_params(g, si)?; }
        {
            let s = &mut self.sub[si];
            if s.param_presence & PARAM_OUTSHIFT != 0 && g.bit() {
                for ch in 0..=s.max_matrix_channel { s.output_shift[ch] = g.sbits(4).max(0) as u8; }
            }
            if s.param_presence & PARAM_QUANTSTEP != 0 && g.bit() {
                for ch in 0..=s.max_channel { s.quant_step[ch] = g.get(4) as u8; recompute |= 1 << ch; }
            }
        }
        let (lo, hi) = (self.sub[si].min_channel, self.sub[si].max_channel);
        for ch in lo..=hi {
            if g.bit() {
                recompute |= 1 << ch;
                if self.read_channel_params(g, si, ch).is_err() { ret = Err(()); break; }
            }
        }
        let s = &mut self.sub[si];
        for ch in 0..=s.max_channel {
            if recompute & (1 << ch) == 0 { continue; }
            let cp = &mut s.cp[ch];
            if cp.codebook > 0 && cp.huff_lsbs < s.quant_step[ch] {
                ret = Err(());
                s.quant_step[ch] = 0;
            }
            // the offset that recentres the residual, folded with the codebook's own bias
            let lsb_bits = cp.huff_lsbs as i32 - s.quant_step[ch] as i32;
            let sign_shift = lsb_bits + if cp.codebook != 0 { 2 - cp.codebook as i32 } else { -1 };
            let mut o = cp.huff_offset;
            if cp.codebook > 0 { o = o.wrapping_sub(7i32.wrapping_shl(lsb_bits as u32)); }
            if sign_shift >= 0 { o = o.wrapping_sub(1i32.wrapping_shl(sign_shift as u32)); }
            cp.sign_huff_offset = o;
        }
        ret
    }

    fn read_block_data(&mut self, g: &mut Bits, si: usize) -> Res<()> {
        let s = &self.sub[si];
        let (blocksize, blockpos) = (s.blocksize, s.blockpos);
        let data_check = s.data_check_present;
        if data_check { let at = g.pos; let _expected = at + g.get(16) as usize; }
        if blockpos + blocksize > self.au_size { return Err(()); }
        for row in &mut self.lsbs[blockpos..blockpos + blocksize] { *row = [0; MAX_CH]; }
        let (lo, hi) = (s.min_channel, s.max_channel);
        // each coded channel's residual coding: (codebook, LSB bits, offset, quantiser shift)
        let mut prm = [(0usize, 0u32, 0i32, 0u32); MAX_CH];
        let nch = (hi + 1).saturating_sub(lo);
        for (k, p) in prm[..nch].iter_mut().enumerate() {
            let cp = &s.cp[lo + k];
            let q = s.quant_step[lo + k] as i32;
            *p = (cp.codebook as usize, (cp.huff_lsbs as i32 - q).max(0) as u32, cp.sign_huff_offset, q as u32);
        }
        let mut bypass = [0usize; 8];
        let mut nbypass = 0;
        for mat in 0..s.num_matrices { if s.lsb_bypass[mat] { bypass[nbypass] = mat; nbypass += 1; } }
        // residuals: per sample, the bypassed matrix LSBs then each channel's Huffman MSBs and raw LSBs
        for i in 0..blocksize {
            let pos = blockpos + i;
            for &mat in &bypass[..nbypass] { self.lsbs[pos][mat] = g.get(1) as u8; }
            for (k, &(cb, lsb_bits, offset, q)) in prm[..nch].iter().enumerate() {
                // one 57-bit window holds the longest code (9 bits) and the LSBs (31 at most)
                let w = g.peek64();
                let (mut r, mut used) = (0i32, 0u32);
                if cb > 0 {
                    let (sym, len) = self.vlc[cb - 1][(w >> 55) as usize];
                    if len == 0 { return Err(()); }
                    r = sym as i32;
                    used = len as u32;
                }
                if lsb_bits > 0 {
                    r = r.wrapping_shl(lsb_bits).wrapping_add(((w << used) >> (64 - lsb_bits)) as i32);
                    used += lsb_bits;
                }
                g.pos += used as usize;
                self.samples[pos][lo + k] = r.wrapping_add(offset).wrapping_shl(q);
            }
        }
        for ch in lo..=hi { self.filter_channel(si, ch); }
        self.sub[si].blockpos += blocksize;
        if data_check { g.skip(8); }
        Ok(())
    }

    /// The prediction filters: each sample is its residual plus the FIR (past outputs) and IIR (past errors) sums.
    fn filter_channel(&mut self, si: usize, ch: usize) {
        let s = &mut self.sub[si];
        let (blocksize, blockpos) = (s.blocksize, s.blockpos);
        let mask = (-1i64) << s.quant_step[ch];
        let cp = &mut s.cp[ch];
        let (fo, io) = (cp.fir.order as usize, cp.iir.order as usize);
        let shift = cp.fir.shift as u32;
        // the coefficients past each filter's order as zeros, so the sums are fixed 8- and 4-tap loops
        let mut fc = [0i64; 8];
        let mut ic = [0i64; 4];
        for k in 0..fo.min(8) { fc[k] = cp.coeff[0][k] as i64; }
        for k in 0..io.min(4) { ic[k] = cp.coeff[1][k] as i64; }
        // history newest first: the buffers grow downwards from MAX_BLOCK
        let (fir, iir) = (&mut self.fbuf, &mut self.ibuf);
        fir[MAX_BLOCK..].copy_from_slice(&cp.fir.state);
        iir[MAX_BLOCK..MAX_BLOCK + 4].copy_from_slice(&cp.iir.state[..4]);
        let mut p = MAX_BLOCK;
        for i in 0..blocksize {
            let row = &mut self.samples[blockpos + i];
            let mut acc: i64 = 0;
            if fo + io != 0 {
                let f: &[i32; 8] = fir[p..p + 8].try_into().unwrap_or(&[0; 8]);
                let r: &[i32; 4] = iir[p..p + 4].try_into().unwrap_or(&[0; 4]);
                for k in 0..8 { acc += f[k] as i64 * fc[k]; }
                for k in 0..4 { acc += r[k] as i64 * ic[k]; }
                acc >>= shift;
            }
            let result = ((acc + row[ch] as i64) & mask) as i32;
            p -= 1;
            fir[p] = result;
            iir[p] = (result as i64 - acc) as i32;
            row[ch] = result;
        }
        cp.fir.state.copy_from_slice(&fir[p..p + 8]);
        cp.iir.state[..4].copy_from_slice(&iir[p..p + 4]);
    }

    /// One access unit → `out` (interleaved, max_matrix_channel + 1 channels, 24-bit-aligned integers).
    /// Ok(None): skipped (no stream parameters yet); Ok(Some(channels)) with the frames appended.
    fn decode_au(&mut self, buf: &[u8], out: &mut Vec<i32>) -> Res<Option<usize>> {
        self.bad_crc = false;
        self.eos = false;
        if buf.len() < 4 { return Err(()); }
        let length = ((u16::from_be_bytes([buf[0], buf[1]]) & 0xfff) as usize) * 2;
        if length < 4 || length > buf.len() { return Err(()); }
        let body = &buf[4..length];
        let mut g = Bits::new(body);
        let mut header_size = 4;
        let is_major = (g.peek64() >> 33) as u32 == 0xf8726fba >> 1;
        if is_major {
            match self.read_major_sync(body) {
                Ok(n) => { header_size += n; g.skip(n * 8); }
                Err(()) => { self.params_valid = false; return Err(()); }
            }
        }
        if !self.params_valid { return Ok(None); }
        let mut substream_start = 0usize;
        let mut sub_hdr = 0usize;
        let mut parity_present = [false; 4];
        let mut data_len = [0usize; 4];
        let fail = |d: &mut Dec| { d.params_valid = false; Err(()) };
        for si in 0..self.substreams {
            let extraword = g.bit();
            let nonrestart = g.bit();
            let checkdata = g.bit();
            g.skip(1);
            let mut end = g.get(12) as usize * 2;
            sub_hdr += 2;
            if extraword {
                if !self.truehd { return fail(self); }
                g.skip(16);
                sub_hdr += 2;
            }
            if length < header_size + sub_hdr { return fail(self); }
            if nonrestart == is_major { return fail(self); }
            if end + header_size + sub_hdr > length { end = length - header_size - sub_hdr; }
            if end < substream_start { return fail(self); }
            if si > self.max_decoded { continue; }
            parity_present[si] = checkdata;
            data_len[si] = end - substream_start;
            substream_start = end;
        }
        let p = parity(&buf[..4]) ^ parity(&buf[header_size..header_size + sub_hdr]);
        if ((p >> 4) ^ p) & 0xF != 0xF { return fail(self); }

        let mut off = header_size + sub_hdr;
        for si in 0..=self.max_decoded {
            let len = data_len[si];
            let data = &buf[off..off + len];
            off += len;
            let mut g = Bits::new(data);
            self.matrix_changed = 0;
            self.filter_changed = [[0; 2]; MAX_CH];
            self.sub[si].blockpos = 0;
            let bits = len * 8;
            let mut skipped = false;
            loop {
                if g.bit() {
                    if g.bit() {
                        if self.read_restart_header(&mut g, data, si).is_err() { skipped = true; break; }
                        self.sub[si].restart_seen = true;
                    }
                    if !self.sub[si].restart_seen || self.read_decoding_params(&mut g, si).is_err() { skipped = true; break; }
                }
                if !self.sub[si].restart_seen { skipped = true; break; }
                let s = &self.sub[si];
                let info = self.substream_info;
                let odd6 = self.nb_channels == 6 && (info >> 2) & 3 != 3;
                let odd8 = self.nb_channels == 8 && !matches!((info >> 4) & 7, 7 | 6 | 3);
                if (odd6 || odd8) && si > 0 && si < self.max_decoded && s.min_channel <= self.sub[si - 1].max_channel { skipped = true; break; }
                // a lower substream coding the final one's channels is a separate presentation: not needed
                if si != self.max_decoded && s.coded_channels & self.sub[self.max_decoded].coded_channels != 0 { skipped = true; break; }
                self.read_block_data(&mut g, si)?;
                if g.pos >= bits { return Err(()); }
                if g.bit() { break; }
            }
            if skipped { continue; }
            g.skip(g.pos.wrapping_neg() & 15);
            if bits as i64 - g.pos as i64 >= 32 {
                if g.get(16) != 0xD234 { return Err(()); }
                let shorten = g.get(16) as usize;
                let s = &mut self.sub[si];
                if self.truehd && shorten & 0x2000 != 0 { s.blockpos -= (shorten & 0x1FFF).min(s.blockpos); }
                else if !self.truehd && shorten != 0xD234 { return Err(()); }
                s.end_of_stream = true;
                self.eos = true;
            }
            if parity_present[si] {
                if bits as i64 - g.pos as i64 != 16 || len < 3 { return Err(()); }
                let p = parity(&data[..len - 2]);
                let c = checksum8(data, len - 2);
                if (g.get(8) as u8) ^ p != 0xa9 || g.get(8) as u8 != c { self.bad_crc = true; self.crc_failures += 1; }
            }
            if bits != g.pos { return Err(()); }
        }
        let ch = self.output(out)?;
        for s in &mut self.sub[..=self.max_decoded] {
            if s.end_of_stream {
                s.lossless_check = 0xffff_ffff;
                s.end_of_stream = false;
                self.params_valid = false;
            }
        }
        Ok(Some(ch))
    }

    /// Noise, the primitive matrices, output shift and channel assignment for the final substream.
    fn output(&mut self, out: &mut Vec<i32>) -> Res<usize> {
        let si = self.max_decoded;
        let s = &mut self.sub[si];
        let mmc = s.max_matrix_channel;
        if self.nb_channels as usize != mmc + 1 || s.blockpos == 0 { return Err(()); }
        let n = s.blockpos;
        let mut maxchan = mmc;
        if !s.noise_type {
            // two pseudo-random noise channels after the coded ones
            let mut seed = s.noisegen_seed;
            for i in 0..n {
                let shr7 = (seed >> 7) as u16;
                self.samples[i][mmc + 1] = ((seed >> 15) as i8 as i32) << s.noise_shift;
                self.samples[i][mmc + 2] = (shr7 as i8 as i32) << s.noise_shift;
                seed = (seed << 16) ^ shr7 as u32 ^ ((shr7 as u32) << 5);
            }
            s.noisegen_seed = seed;
            maxchan += 2;
        } else {
            let mut seed = s.noisegen_seed;
            for i in 0..self.au_pow2 {
                let shr15 = (seed >> 15) as u8;
                self.noise[i] = NOISE_TABLE[shr15 as usize];
                seed = (seed << 8) ^ shr15 as u32 ^ ((shr15 as u32) << 5);
            }
            s.noisegen_seed = seed;
        }
        let pow2_mask = self.au_pow2.wrapping_sub(1);
        for mat in 0..s.num_matrices {
            let dest = s.matrix_out_ch[mat] as usize;
            let coeffs = s.matrix_coeff[mat];
            let noise_shift = s.matrix_noise_shift[mat] as u32;
            let mask = (-1i64) << s.quant_step[dest];
            let mut index = s.num_matrices - mat;
            let index2 = 2 * index + 1;
            // only the channels this matrix actually mixes in
            let mut terms = [(0usize, 0i64); MAX_CH];
            let mut nt = 0;
            for src in 0..=maxchan.min(MAX_CH - 1) { if coeffs[src] != 0 { terms[nt] = (src, coeffs[src] as i64); nt += 1; } }
            let terms = &terms[..nt];
            for i in 0..n {
                let row = &mut self.samples[i];
                let mut acc: i64 = 0;
                for &(src, c) in terms { acc += row[src] as i64 * c; }
                if noise_shift != 0 {
                    index &= pow2_mask;
                    acc += (self.noise[index] as i64) << (noise_shift + 7);
                    index += index2;
                }
                row[dest] = (((acc >> 14) & mask) as i32).wrapping_add(self.lsbs[i][mat] as i32);
            }
        }
        let mut lc = s.lossless_check;
        out.reserve(n * (mmc + 1));
        let mute = self.bad_crc;
        for i in 0..n {
            for oc in 0..=mmc {
                let mc = s.ch_assign[oc] as usize;
                let v = self.samples[i][mc].wrapping_mul(1 << s.output_shift[mc]);
                lc ^= ((v & 0xffffff) as u32) << mc;
                out.push(if mute { 0 } else { v });
            }
        }
        s.lossless_check = lc;
        Ok(mmc + 1)
    }
}

// ---------- the access unit chain

/// Splits a file into access units the way FFmpeg's parser does: find a major sync, then follow the length fields,
/// checking each AU's header parity (or the major sync's CRC), and search again for a major sync when one fails.
struct AuReader {
    f: File,
    buf: Vec<u8>,
    pos: usize,
    /// The file offset of buf[0].
    base: u64,
    eof: bool,
    in_sync: bool,
    substreams: usize,
    chunk: usize,
}

struct Au { off: u64, start: usize, end: usize, major: Option<Major> }

impl AuReader {
    fn open(path: &Path, chunk: usize) -> Result<AuReader, String> {
        let f = File::open(path).map_err(|e| e.to_string())?;
        Ok(AuReader { f, buf: Vec::with_capacity(chunk + MAX_AU_BYTES + 16), pos: 0, base: 0, eof: false, in_sync: false, substreams: 0, chunk })
    }
    fn seek(&mut self, off: u64) -> Result<(), String> {
        self.f.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
        self.buf.clear();
        self.pos = 0;
        self.base = off;
        self.eof = false;
        self.in_sync = false;
        Ok(())
    }
    /// At least `need` bytes after pos, unless the file ends first.
    fn fill(&mut self, need: usize) {
        while !self.eof && self.buf.len() - self.pos < need {
            if self.pos > 0 {
                self.buf.drain(..self.pos);
                self.base += self.pos as u64;
                self.pos = 0;
            }
            let have = self.buf.len();
            self.buf.resize(have + self.chunk, 0);
            match self.f.read(&mut self.buf[have..]) {
                Ok(0) | Err(_) => { self.buf.truncate(have); self.eof = true; }
                Ok(n) => self.buf.truncate(have + n),
            }
        }
    }
    fn next(&mut self) -> Option<Au> {
        loop {
            self.fill(MAX_AU_BYTES + 8);
            let avail = &self.buf[self.pos..];
            if !self.in_sync {
                let hit = avail.windows(4).skip(4).position(|w| w[0] == 0xf8 && w[1] == 0x72 && w[2] == 0x6f && (w[3] & 0xfe) == 0xba);
                match hit {
                    Some(i) => { self.pos += i; self.in_sync = true; }
                    None if self.eof => { self.pos = self.buf.len(); return None; }
                    None => { self.pos += avail.len().saturating_sub(8); }
                }
                continue;
            }
            if avail.len() < 4 { return None; }
            let len = ((u16::from_be_bytes([avail[0], avail[1]]) & 0xfff) as usize) * 2;
            if len == 0 { self.lost(); continue; }
            if avail.len() < len { return None; } // a truncated last AU
            let au = &avail[..len];
            let major = if len >= 8 && au[4..8] == [0xf8, 0x72, 0x6f, 0xba] || len >= 8 && au[4..8] == [0xf8, 0x72, 0x6f, 0xbb] {
                match parse_major(&au[4..]) { Some(m) => Some(m), None => { self.lost(); continue; } }
            } else {
                // the first nibble is a parity check over the AU header and the substream headers
                let mut p = 0u8;
                let mut i = 0usize;
                let mut ok = true;
                for k in 0..=self.substreams {
                    let n = if k == 0 || au.get(i).is_some_and(|&b| b & 0x80 != 0) { 4 } else { 2 };
                    if i + n > len { ok = false; break; }
                    p ^= parity(&au[i..i + n]);
                    i += n;
                }
                if !ok || ((p >> 4) ^ p) & 0xF != 0xF { self.lost(); continue; }
                None
            };
            if let Some(m) = &major { self.substreams = m.substreams; }
            let start = self.pos;
            self.pos += len;
            return Some(Au { off: self.base + start as u64, start, end: start + len, major });
        }
    }
    fn lost(&mut self) { self.in_sync = false; self.pos += 1; }
}

// ---------- index (major syncs → frames) and length

struct Index { syncs: Vec<(u64, u64)>, total: u64 }

static CACHE: Mutex<Vec<(PathBuf, u64, Option<std::time::SystemTime>, Arc<Index>)>> = Mutex::new(Vec::new());

fn index(path: &Path) -> Option<Arc<Index>> {
    let md = std::fs::metadata(path).ok()?;
    let (len, mtime) = (md.len(), md.modified().ok());
    if let Ok(c) = CACHE.lock() {
        if let Some(e) = c.iter().find(|e| e.0 == path && e.1 == len && e.2 == mtime) { return Some(e.3.clone()); }
    }
    let idx = Arc::new(build_index(path)?);
    if let Ok(mut c) = CACHE.lock() {
        c.retain(|e| e.0 != path);
        if c.len() >= 8 { c.remove(0); }
        c.push((path.to_path_buf(), len, mtime, idx.clone()));
    }
    Some(idx)
}

fn build_index(path: &Path) -> Option<Index> {
    let mut rd = AuReader::open(path, 1 << 20).ok()?;
    let (mut frames, mut au_size, mut first, mut last) = (0u64, 0u64, None, None);
    let mut syncs: Vec<(u64, u64)> = Vec::new();
    let mut spacing = 0u64;
    while let Some(a) = rd.next() {
        if let Some(m) = a.major {
            au_size = m.au_size as u64;
            if first.is_none() { first = Some(m); spacing = m.rate as u64 / 2; }
            // keep syncs about half a second apart: seeking decodes forward from one anyway
            if syncs.last().map_or(true, |&(_, f)| frames - f >= spacing) { syncs.push((a.off, frames)); }
            last = Some((a.off, frames));
        }
        frames += au_size;
    }
    let first = first?;
    // the exact end: decode from the last major sync (the final AU may be shortened)
    let (off, f0) = last?;
    let mut rd = AuReader::open(path, 1 << 18).ok()?;
    rd.seek(off).ok()?;
    let mut dec = Dec::new(first.truehd, announced_channels(&first));
    let mut tail = 0u64;
    let mut pcm = Vec::new();
    while let Some(a) = rd.next() {
        pcm.clear();
        tail += frames_of(&mut dec, &rd.buf[a.start..a.end], &mut pcm).1 as u64;
    }
    Some(Index { syncs, total: f0 + tail })
}

/// Decodes one AU: (channels, frames). A damaged AU (once a major sync gave the AU size) counts as one AU of
/// silence, so the timing stays that of the AU chain (which the seek index counts).
fn frames_of(dec: &mut Dec, au: &[u8], pcm: &mut Vec<i32>) -> (usize, usize) {
    let n0 = pcm.len();
    let r = dec.decode_au(au, pcm);
    let au_size = dec.au_size;
    match r {
        Ok(Some(ch)) if ch > 0 => {
            // an AU always holds au_size frames, but for the one that ends a stream: a damaged one is padded
            let n = (pcm.len() - n0) / ch;
            if n < au_size && !dec.eos { pcm.resize(n0 + au_size * ch, 0); return (ch, au_size); }
            (ch, n)
        }
        // an AU skipped while waiting for a good major sync also keeps its time
        _ => { pcm.truncate(n0); (0, au_size) }
    }
}

// ---------- the stream

struct Thd {
    rd: AuReader,
    dec: Box<Dec>,
    ch: usize,
    rate: u32,
    bits16: bool,
    skip: u64,
    pcm: Vec<i32>,
}

impl Stream for Thd {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.ch as u16 }
    fn bits(&self) -> u16 { if self.bits16 { 16 } else { 24 } }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        let start = out.len();
        let want = 4096 * self.ch;
        while out.len() - start < want {
            let Some(a) = self.rd.next() else { break };
            self.pcm.clear();
            let (ch, n) = frames_of(&mut self.dec, &self.rd.buf[a.start..a.end], &mut self.pcm);
            if n == 0 { continue; }
            let drop = self.skip.min(n as u64) as usize;
            self.skip -= drop as u64;
            let conv = |v: i32| if self.bits16 { ((v >> 8) as i16) as f32 * (1.0 / 32768.0) } else { v.wrapping_mul(256) as f32 * (1.0 / 2147483648.0) };
            if ch == self.ch {
                out.extend(self.pcm[drop * ch..n * ch].iter().map(|&v| conv(v)));
            } else {
                // silence for a damaged AU, and for channels a later layout change took away
                for i in drop..n { for c in 0..self.ch { out.push(if c < ch { conv(self.pcm[i * ch + c]) } else { 0.0 }); } }
            }
        }
        out.len() > start
    }
}

impl Drop for Thd {
    fn drop(&mut self) {
        // GROVR_THD_STATS=1: the integrity checks' tally, for testing
        if std::env::var_os("GROVR_THD_STATS").is_some() {
            let d = &self.dec;
            eprintln!("truehd: lossless checks {} (failed {}), substream CRC failures {}", d.lossless_checks, d.lossless_failures, d.crc_failures);
        }
    }
}

/// The first major sync of a file and its offset.
fn first_sync(rd: &mut AuReader) -> Option<(u64, Major)> {
    while let Some(a) = rd.next() {
        if let Some(m) = a.major {
            let ok = m.rate != 0 && m.rate <= 192000 && m.au_size <= MAX_BLOCK && m.substreams > 0 && m.bits1 != 0;
            if ok { return Some((a.off, m)); }
        }
    }
    None
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let mut rd = AuReader::open(path, 1 << 18)?;
    let (first_off, m) = first_sync(&mut rd).ok_or("not a TrueHD/MLP stream")?;
    let ch = announced_channels(&m) as usize;
    if ch == 0 { return Err("unsupported TrueHD/MLP channel layout".into()); }
    let mut target = if at > 0.0 && at.is_finite() { (at * m.rate as f64).round() as u64 } else { 0 };
    let mut skip = 0;
    let mut off = first_off;
    if target > 0 {
        let idx = index(path).ok_or("unreadable TrueHD/MLP stream")?;
        target = target.min(idx.total);
        let i = idx.syncs.partition_point(|&(_, f)| f <= target);
        if i > 0 { let (o, f) = idx.syncs[i - 1]; off = o; skip = target - f; } else { skip = target; }
    }
    rd.seek(off)?;
    let s = Thd { rd, dec: Dec::new(m.truehd, ch as u32), ch, rate: m.rate, bits16: m.bits1 <= 16, skip, pcm: Vec::new() };
    Ok((Box::new(s), target))
}

pub fn probe(path: &Path) -> Option<Info> {
    let idx = index(path)?;
    let mut rd = AuReader::open(path, 1 << 16).ok()?;
    let (_, m) = first_sync(&mut rd)?;
    Some(Info { secs: idx.total as f64 / m.rate as f64, ..Default::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bits_and_crc() {
        let b = [0b1010_0000u8, 0xff, 0x00, 0x12];
        let mut g = Bits::new(&b);
        assert_eq!(g.get(3), 0b101);
        assert_eq!(g.sbits(5), 0);
        assert_eq!(g.sbits(4), -1);
        assert_eq!(g.get(32), 0xf0012000);
        // standard CRC-8 (poly 0x07 check value of "123456789" is 0xF4) through the same table builder
        let t = crc_table(8, 0x07);
        assert_eq!(crc(&t, 0, b"123456789") as u8, 0xF4);
    }

    /// THD_FILES="a.thd;b.mlp" cargo test --release --bin cpu -- --ignored --nocapture harness
    /// prints each file's probed length against the decoded frame count, and the decode speed.
    #[test]
    #[ignore]
    fn harness() {
        let files = std::env::var("THD_FILES").unwrap_or_default();
        for f in files.split(';').filter(|f| !f.is_empty()) {
            let p = Path::new(f);
            let t = std::time::Instant::now();
            let info = probe(p);
            let probe_ms = t.elapsed().as_secs_f64() * 1000.0;
            let t = std::time::Instant::now();
            let (mut s, _) = match open(p, 0.0) { Ok(x) => x, Err(e) => { println!("{f}: open error {e}"); continue; } };
            let (ch, rate) = (s.channels() as usize, s.rate());
            let mut v = Vec::new();
            let mut frames = 0usize;
            let mut most = 0usize;
            while { v.clear(); s.read(&mut v) } { frames += v.len() / ch; most = most.max(v.len() / ch); }
            let dt = t.elapsed().as_secs_f64();
            let secs = info.as_ref().map_or(-1.0, |i| i.secs);
            println!("{}: probe {:.6} s ({:.1} ms) decoded {} frames = {:.6} s, exact {}, {:.0}x realtime, max chunk {} frames",
                p.file_name().unwrap().to_string_lossy(), secs, probe_ms, frames, frames as f64 / rate as f64,
                (secs * rate as f64).round() as usize == frames, frames as f64 / rate as f64 / dt, most);
        }
    }

    #[test]
    fn garbage_does_not_panic() {
        let mut d = Dec::new(true, 2);
        let mut out = Vec::new();
        let mut x = 0x1234_5678u32;
        for n in 0..2000usize {
            let mut b = vec![0u8; n % 300 + 1];
            for v in &mut b { x ^= x << 13; x ^= x >> 17; x ^= x << 5; *v = x as u8; }
            let _ = d.decode_au(&b, &mut out);
        }
    }
}
