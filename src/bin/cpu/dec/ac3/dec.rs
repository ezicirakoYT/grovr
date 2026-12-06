//! One AC-3 / E-AC-3 frame at a time: the bit stream information, the audio blocks (exponents, parametric bit
//! allocation, mantissas, coupling, rematrixing, spectral extension, adaptive hybrid transform), and the inverse
//! transform with its overlap. Written from ATSC A/52 (Annex E) and FFmpeg's decoder, whose choices it follows so
//! that the two decode alike: the state is one context shared by an independent frame and its dependent frame,
//! the coefficients are 24-bit fixed point up to the scaling, dither noise comes from FFmpeg's lagged Fibonacci
//! generator seeded from the packet ("consistent noise generation"), and the dynamic range words apply in full.
use super::tables::*;

/// Channel slots of one frame: the coupling channel, five full-bandwidth channels, the LFE.
pub const NCH: usize = 7;
const CPL: usize = 0;

const EXP_REUSE: u8 = 0;
const EXP_D45: u8 = 3;
const DBA_REUSE: u8 = 0;
const DBA_NEW: u8 = 1;
const DBA_NONE: u8 = 2;
const DBA_RESERVED: u8 = 3;

pub const FT_INDEPENDENT: u8 = 0;
pub const FT_DEPENDENT: u8 = 1;
pub const FT_AC3: u8 = 2;
const FT_RESERVED: u8 = 3;

pub const CHANNELS: [usize; 8] = [2, 1, 2, 3, 3, 4, 4, 5];
pub const SAMPLE_RATES: [u32; 3] = [48000, 44100, 32000];
const BITRATES: [u32; 19] = [32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640];
const EAC3_BLOCKS: [usize; 4] = [1, 2, 3, 6];

const SLOW_DECAY: [i32; 4] = [0x0f, 0x11, 0x13, 0x15];
const FAST_DECAY: [i32; 4] = [0x3f, 0x53, 0x67, 0x7b];
const SLOW_GAIN: [i32; 4] = [0x540, 0x4d8, 0x478, 0x410];
const DB_PER_BIT: [i32; 4] = [0x000, 0x700, 0x900, 0xb00];
const FLOOR: [i32; 8] = [0x2f0, 0x2b0, 0x270, 0x230, 0x1f0, 0x170, 0x0f0, -0x800];
const FAST_GAIN: [i32; 8] = [0x080, 0x100, 0x180, 0x200, 0x280, 0x300, 0x380, 0x400];
const BAP_TAB: [u8; 64] = [
    0, 1, 1, 1, 1, 1, 2, 2, 3, 3, 3, 4, 4, 5, 5, 6, 6, 6, 6, 7, 7, 7, 7, 8, 8, 8, 8, 9, 9, 9, 9, 10,
    10, 10, 10, 11, 11, 11, 11, 12, 12, 12, 12, 13, 13, 13, 13, 14, 14, 14, 14, 14, 14, 14, 14, 15, 15, 15, 15, 15, 15, 15, 15, 15,
];
const HEBAP_TAB: [u8; 64] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 8, 8, 8, 9, 9, 9, 10, 10, 10, 10, 11, 11, 11, 11, 12, 12, 12, 12, 13, 13, 13, 13, 14,
    14, 14, 14, 15, 15, 15, 15, 16, 16, 16, 16, 17, 17, 17, 17, 18, 18, 18, 18, 18, 18, 18, 18, 19, 19, 19, 19, 19, 19, 19, 19, 19,
];
const QUANT_BITS: [u32; 16] = [0, 3, 5, 7, 11, 15, 5, 6, 7, 8, 9, 10, 11, 12, 14, 16];
const REMATRIX_BANDS: [usize; 5] = [13, 25, 37, 61, 253];
const DEFAULT_CPL_BAND_STRUCT: [u8; 18] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 1, 1, 0, 1, 1, 1, 1, 1];
const DEFAULT_SPX_BAND_STRUCT: [u8; 17] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1];
/// E-AC-3 frame exponent strategies (32 combinations over 6 blocks): 0 reuse, 1 D15, 2 D25, 3 D45
const FRM_EXPSTR: [[u8; 6]; 32] = [
    [1, 0, 0, 0, 0, 0], [1, 0, 0, 0, 0, 3], [1, 0, 0, 0, 2, 0], [1, 0, 0, 0, 3, 3],
    [2, 0, 0, 2, 0, 0], [2, 0, 0, 2, 0, 3], [2, 0, 0, 3, 2, 0], [2, 0, 0, 3, 3, 3],
    [2, 0, 1, 0, 0, 0], [2, 0, 2, 0, 0, 3], [2, 0, 2, 0, 2, 0], [2, 0, 2, 0, 3, 3],
    [2, 0, 3, 2, 0, 0], [2, 0, 3, 2, 0, 3], [2, 0, 3, 3, 2, 0], [2, 0, 3, 3, 3, 3],
    [3, 1, 0, 0, 0, 0], [3, 1, 0, 0, 0, 3], [3, 2, 0, 0, 2, 0], [3, 2, 0, 0, 3, 3],
    [3, 2, 0, 2, 0, 0], [3, 2, 0, 2, 0, 3], [3, 2, 0, 3, 2, 0], [3, 2, 0, 3, 3, 3],
    [3, 3, 1, 0, 0, 0], [3, 3, 2, 0, 0, 3], [3, 3, 2, 0, 2, 0], [3, 3, 2, 0, 3, 3],
    [3, 3, 3, 2, 0, 0], [3, 3, 3, 2, 0, 3], [3, 3, 3, 3, 2, 0], [3, 3, 3, 3, 3, 3],
];

/// AC-3 frame size in 16-bit words, by frame size code and sample rate code.
pub fn ac3_frame_words(code: usize, sr: usize) -> usize {
    let br = BITRATES[code >> 1] as usize;
    match sr { 0 => br * 2, 1 => br * 320 / 147 + (code & 1), _ => br * 3 }
}

// ---------- bits

/// An MSB-first reader; reads past the end give zero bits.
pub struct Bits<'a> { d: &'a [u8], pos: usize }

impl<'a> Bits<'a> {
    pub fn new(d: &'a [u8]) -> Bits<'a> { Bits { d, pos: 0 } }
    #[inline(always)]
    fn window(&self) -> u64 {
        let i = self.pos >> 3;
        let w = if i + 8 <= self.d.len() {
            u64::from_be_bytes(self.d[i..i + 8].try_into().unwrap())
        } else {
            let mut b = [0u8; 8];
            for (k, v) in b.iter_mut().enumerate() { if let Some(&x) = self.d.get(i.wrapping_add(k)) { *v = x; } }
            u64::from_be_bytes(b)
        };
        w << (self.pos & 7)
    }
    /// n bits (0..=32) as an unsigned value.
    #[inline(always)]
    pub fn get(&mut self, n: u32) -> u32 {
        if n == 0 { return 0; }
        let v = (self.window() >> (64 - n)) as u32;
        self.pos = self.pos.saturating_add(n as usize);
        v
    }
    #[inline(always)]
    pub fn bit(&mut self) -> bool { self.get(1) != 0 }
    /// n bits (1..=32) as a two's complement value.
    #[inline(always)]
    pub fn sget(&mut self, n: u32) -> i32 {
        let v = self.get(n);
        ((v << (32 - n)) as i32) >> (32 - n)
    }
    pub fn skip(&mut self, n: usize) { self.pos = self.pos.saturating_add(n); }
    pub fn peek(&self, n: u32) -> u32 { if n == 0 { 0 } else { (self.window() >> (64 - n)) as u32 } }
}

// ---------- dither noise (FFmpeg's AVLFG, seeded as av_lfg_init_from_data does)

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u32) << 24;
        let mut j = 0;
        while j < 8 { c = (c << 1) ^ (0x04C1_1DB7 & (((c as i32) >> 31) as u32)); j += 1; }
        t[i] = c.swap_bytes();
        i += 1;
    }
    t
}
static CRC: [u32; 256] = crc_table();

pub struct Lfg { s: [u32; 64], i: u32 }

impl Lfg {
    fn new() -> Lfg { Lfg { s: [0; 64], i: 0 } }
    /// The state from a packet's bytes: a running CRC-32 over 64 slices.
    pub fn seed(&mut self, data: &[u8]) {
        let len = data.len();
        let mut crc: u32 = 1;
        let mut beg = 0;
        for seg in 0..64 {
            let end = (seg + 1) * len / 64;
            for &b in &data[beg..end] { crc = CRC[((crc as u8) ^ b) as usize] ^ (crc >> 8); }
            self.s[seg] = crc;
            beg = end;
        }
        self.i = 0;
    }
    #[inline(always)]
    fn get(&mut self) -> u32 {
        let a = self.s[(self.i.wrapping_sub(24) & 63) as usize].wrapping_add(self.s[(self.i.wrapping_sub(55) & 63) as usize]);
        self.s[(self.i & 63) as usize] = a;
        self.i = self.i.wrapping_add(1);
        a
    }
}

// ---------- header

#[derive(Clone, Copy, Debug, Default)]
pub struct Header {
    pub bsid: u8,
    pub frame_type: u8,
    pub substreamid: u8,
    pub frame_size: usize,
    pub sr_code: u8,
    pub sr_shift: u8,
    pub sample_rate: u32,
    pub num_blocks: usize,
    pub acmod: u8,
    pub lfe_on: bool,
    pub channel_map: u16,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HErr { Sync, Bsid, Rate, Size, Type, Map }

/// The synchronisation information and bit stream information of a frame (FFmpeg's ff_ac3_parse_header): the
/// reader is left at the end of the BSI.
pub fn parse_header(b: &mut Bits) -> Result<Header, HErr> {
    let mut h = Header::default();
    if b.get(16) != 0x0B77 { return Err(HErr::Sync); }
    h.bsid = (b.peek(29) & 0x1f) as u8;
    if h.bsid > 16 { return Err(HErr::Bsid); }
    h.num_blocks = 6;
    if h.bsid <= 10 {
        b.skip(16); // crc1
        h.sr_code = b.get(2) as u8;
        if h.sr_code == 3 { return Err(HErr::Rate); }
        let code = b.get(6) as usize;
        if code > 37 { return Err(HErr::Size); }
        b.skip(5);
        b.skip(3); // bsmod
        h.acmod = b.get(3) as u8;
        if h.acmod == 2 { b.skip(2); } else {
            if h.acmod & 1 != 0 && h.acmod != 1 { b.skip(2); }
            if h.acmod & 4 != 0 { b.skip(2); }
        }
        h.lfe_on = b.bit();
        h.sr_shift = h.bsid.max(8) - 8;
        h.sample_rate = SAMPLE_RATES[h.sr_code as usize] >> h.sr_shift;
        h.frame_size = ac3_frame_words(code, h.sr_code as usize) * 2;
        h.frame_type = FT_AC3;
        for _ in 0..if h.acmod != 0 { 1 } else { 2 } {
            b.skip(5); // dialnorm
            if b.bit() { b.skip(8); } // compr
            if b.bit() { b.skip(8); } // langcod
            if b.bit() { b.skip(7); } // mixlevel, roomtyp
        }
        b.skip(2); // copyrightb, origbs
        if h.bsid != 6 {
            if b.bit() { b.skip(14); }
            if b.bit() { b.skip(14); }
        } else {
            if b.bit() { b.skip(2 + 3 + 3 + 3 + 3); }
            if b.bit() { b.skip(2 + 2 + 10); }
        }
        if b.bit() {
            let n = b.get(6) as usize;
            b.skip((n + 1) * 8);
        }
    } else {
        h.frame_type = b.get(2) as u8;
        if h.frame_type == FT_RESERVED { return Err(HErr::Type); }
        h.substreamid = b.get(3) as u8;
        h.frame_size = (b.get(11) as usize + 1) << 1;
        if h.frame_size < 7 { return Err(HErr::Size); }
        h.sr_code = b.get(2) as u8;
        if h.sr_code == 3 {
            let c2 = b.get(2);
            if c2 == 3 { return Err(HErr::Rate); }
            h.sample_rate = SAMPLE_RATES[c2 as usize] / 2;
            h.sr_shift = 1;
        } else {
            h.num_blocks = EAC3_BLOCKS[b.get(2) as usize];
            h.sample_rate = SAMPLE_RATES[h.sr_code as usize];
        }
        h.acmod = b.get(3) as u8;
        h.lfe_on = b.bit();
        if h.substreamid != 0 { return Err(HErr::Type); }
        b.skip(5); // bsid
        for _ in 0..if h.acmod != 0 { 1 } else { 2 } {
            b.skip(5); // dialnorm
            if b.bit() { b.skip(8); } // compr
        }
        if h.frame_type == FT_DEPENDENT && b.bit() {
            h.channel_map = b.get(16) as u16;
            let mut n = 0;
            for i in 0..16 { if h.channel_map & (1 << (15 - i)) != 0 { n += if CHANMAP_PAIR[i] { 2 } else { 1 }; } }
            if n > 16 { return Err(HErr::Map); }
        }
        if b.bit() { // mixing metadata
            if h.acmod > 2 {
                b.skip(2);
                if h.acmod & 1 != 0 { b.skip(6); }
                if h.acmod & 4 != 0 { b.skip(6); }
            }
            if h.lfe_on && b.bit() { b.skip(5); }
            if h.frame_type == FT_INDEPENDENT {
                for _ in 0..if h.acmod != 0 { 1 } else { 2 } { if b.bit() { b.skip(6); } }
                if b.bit() { b.skip(6); }
                match b.get(2) {
                    1 => b.skip(5),
                    2 => b.skip(12),
                    3 => { let n = (b.get(5) as usize + 2) << 3; b.skip(n); }
                    _ => {}
                }
                if h.acmod < 2 {
                    for _ in 0..if h.acmod != 0 { 1 } else { 2 } { if b.bit() { b.skip(14); } }
                }
                if b.bit() {
                    for _ in 0..h.num_blocks { if h.num_blocks == 1 || b.bit() { b.skip(5); } }
                }
            }
        }
        if b.bit() { // informational metadata
            b.skip(3 + 2);
            if h.acmod == 2 { b.skip(4); }
            if h.acmod >= 6 { b.skip(2); }
            for _ in 0..if h.acmod != 0 { 1 } else { 2 } { if b.bit() { b.skip(8); } }
            if h.sr_code != 3 { b.skip(1); }
        }
        if h.frame_type == FT_INDEPENDENT && h.num_blocks != 6 { b.skip(1); }
        if h.frame_type == FT_AC3 && (h.num_blocks == 6 || b.bit()) { b.skip(6); }
        if b.bit() {
            let n = b.get(6) as usize;
            let mut i = 0;
            while i < n + 1 {
                if i == 0 {
                    b.skip(7);
                    if b.bit() { b.skip(8); i += 1; }
                } else { b.skip(8); }
                i += 1;
            }
        }
    }
    Ok(h)
}

/// Which dependent channel map locations are pairs (Lc/Rc, Lrs/Rrs, Lsd/Rsd, Lw/Rw, Vhl/Vhr, Lts/Rts).
pub const CHANMAP_PAIR: [bool; 16] = [false, false, false, false, false, true, true, false, false, true, true, true, false, true, false, false];

// ---------- inverse transform

/// A radix-2 complex FFT (forward) of 64 or 128 points, on input already in bit-reversed order.
struct Fft {
    n: usize,
    rev: Vec<u16>,
    /// e^(-2 pi i k / len) for k < len/2, for len = 8, 16, ... n, one stage after another
    tw: Vec<(f32, f32)>,
}

impl Fft {
    fn new(n: usize) -> Fft {
        let bits = n.trailing_zeros();
        let rev = (0..n).map(|i| ((i as u32).reverse_bits() >> (32 - bits)) as u16).collect();
        let mut tw = Vec::new();
        let mut len = 8;
        while len <= n {
            for k in 0..len / 2 { let a = -2.0 * std::f64::consts::PI * k as f64 / len as f64; tw.push((a.cos() as f32, a.sin() as f32)); }
            len *= 2;
        }
        Fft { n, rev, tw }
    }
    fn run(&self, re: &mut [f32], im: &mut [f32]) {
        let n = self.n;
        let (re, im) = (&mut re[..n], &mut im[..n]);
        // the first two stages together (their twiddles are 1 and -i)
        for (r, i) in re.chunks_exact_mut(4).zip(im.chunks_exact_mut(4)) {
            let (r0, i0, r1, i1) = (r[0] + r[1], i[0] + i[1], r[0] - r[1], i[0] - i[1]);
            let (r2, i2, r3, i3) = (r[2] + r[3], i[2] + i[3], r[2] - r[3], i[2] - i[3]);
            r[0] = r0 + r2;
            i[0] = i0 + i2;
            r[2] = r0 - r2;
            i[2] = i0 - i2;
            r[1] = r1 + i3;
            i[1] = i1 - r3;
            r[3] = r1 - i3;
            i[3] = i1 + r3;
        }
        let (mut len, mut off) = (8, 0);
        while len <= n {
            let half = len / 2;
            let tw = &self.tw[off..off + half];
            for (r, i) in re.chunks_exact_mut(len).zip(im.chunks_exact_mut(len)) {
                let (ra, rb) = r.split_at_mut(half);
                let (ia, ib) = i.split_at_mut(half);
                for ((((ar, br), ai), bi), &(wr, wi)) in ra.iter_mut().zip(rb.iter_mut()).zip(ia.iter_mut()).zip(ib.iter_mut()).zip(tw) {
                    let tr = *br * wr - *bi * wi;
                    let ti = *br * wi + *bi * wr;
                    *br = *ar - tr;
                    *bi = *ai - ti;
                    *ar += tr;
                    *ai += ti;
                }
            }
            off += half;
            len *= 2;
        }
    }
}

/// The inverse MDCT of m coefficients, giving the middle m samples of its 2m outputs (FFmpeg's "half" form).
struct Imdct { m: usize, fft: Fft, pre: Vec<(f32, f32)>, post: Vec<(f32, f32)> }

impl Imdct {
    fn new(m: usize) -> Imdct {
        let l = m / 2;
        let pi = std::f64::consts::PI;
        let pre = (0..l).map(|k| { let a = -pi * (4 * k + 1) as f64 / (4 * m) as f64; (a.cos() as f32, a.sin() as f32) }).collect();
        let post = (0..l).map(|n| { let a = -pi * n as f64 / m as f64; (a.cos() as f32, a.sin() as f32) }).collect();
        Imdct { m, fft: Fft::new(l), pre, post }
    }
    /// out[j] = DCT-IV(x)[m-1-j] for j < m (x: m coefficients): FFmpeg's sign.
    fn run(&self, x: &[f32], out: &mut [f32]) {
        let m = self.m;
        let l = m / 2;
        let (x, out) = (&x[..m], &mut out[..m]);
        let mut re = [0f32; 128];
        let mut im = [0f32; 128];
        // pre-twiddle, into bit-reversed order
        for (k, (&(c, s), &j)) in self.pre.iter().zip(&self.fft.rev).enumerate() {
            let (a, b) = (x[2 * k], x[m - 1 - 2 * k]);
            re[j as usize & 127] = a * c - b * s;
            im[j as usize & 127] = a * s + b * c;
        }
        self.fft.run(&mut re[..l], &mut im[..l]);
        for (n, &(c, s)) in self.post.iter().enumerate() {
            let vr = re[n] * c - im[n] * s;
            let vi = re[n] * s + im[n] * c;
            // u[2n] = vr, u[m-1-2n] = -vi; out[j] = u[m-1-j]
            out[m - 1 - 2 * n] = vr;
            out[2 * n] = -vi;
        }
    }
}

/// The Kaiser-Bessel derived window (alpha 5) of the 512-sample transform, its rising half and the falling one.
fn kbd_window() -> [f32; 256] {
    fn i0(x: f64) -> f64 {
        let (mut sum, mut term, q) = (1.0f64, 1.0f64, x * x / 4.0);
        for k in 1..200 { term *= q / (k * k) as f64; sum += term; if term < sum * 1e-18 { break; } }
        sum
    }
    let n = 256usize;
    let alpha2 = 4.0 * (5.0 * std::f64::consts::PI / n as f64).powi(2);
    let mut temp = [0f64; 129];
    let mut scale = 0.0;
    for i in 0..=n / 2 {
        temp[i] = i0(((i * (n - i)) as f64 * alpha2).sqrt());
        scale += temp[i] * if i != 0 && i < n / 2 { 2.0 } else { 1.0 };
    }
    let scale = 1.0 / (scale + 1.0);
    let mut w = [0f32; 256];
    let mut sum = 0.0;
    for i in 0..n {
        sum += if i <= n / 2 { temp[i] } else { temp[n - i] };
        w[i] = (sum * scale).sqrt() as f32;
    }
    w
}

// ---------- the decoder

#[derive(Default, Clone, Copy)]
struct BaParams {
    sr_code: usize,
    sr_shift: u32,
    slow_decay: i32,
    fast_decay: i32,
    slow_gain: i32,
    db_per_bit: i32,
    floor: i32,
    cpl_fast_leak: i32,
    cpl_slow_leak: i32,
}

/// Why a frame gave no audio of its own.
#[derive(Debug, PartialEq)]
pub enum FrameErr {
    /// Not part of the program decoded (another independent substream): no output at all.
    Skip,
    /// Damaged: the frame plays as silence.
    Bad,
}

pub struct Dec {
    pub eac3: bool,
    pub frame_type: u8,
    pub substreamid: u8,
    pub acmod: u8,
    pub lfe_on: bool,
    pub channels: usize,
    pub fbw: usize,
    pub lfe_ch: usize,
    pub num_blocks: usize,
    pub sample_rate: u32,
    pub frame_size: usize,
    pub channel_map: u16,
    bsid: u8,
    ba: BaParams,
    snr_offset_strategy: u32,
    block_switch_syntax: bool,
    dither_flag_syntax: bool,
    bit_allocation_syntax: bool,
    fast_gain_syntax: bool,
    dba_syntax: bool,
    skip_syntax: bool,
    cpl_strategy_exists: [bool; 6],
    cpl_in_use: [bool; 6],
    exp_strategy: [[u8; NCH]; 6],
    channel_uses_aht: [bool; NCH],
    spx_atten_code: [i8; NCH],
    first_spx_coords: [bool; NCH],
    first_cpl_coords: [bool; NCH],
    first_cpl_leak: bool,
    block_switch: [bool; NCH],
    dither_flag: [bool; NCH],
    dynamic_range: [f32; 2],
    spx_in_use: bool,
    channel_uses_spx: [bool; NCH],
    spx_dst_start_freq: usize,
    spx_src_start_freq: usize,
    spx_dst_end_freq: usize,
    num_spx_bands: usize,
    spx_band_sizes: [u8; 22],
    spx_band_struct: [u8; 17],
    spx_noise_blend: [[f32; 22]; NCH],
    spx_signal_blend: [[f32; 22]; NCH],
    channel_in_cpl: [bool; NCH],
    phase_flags_in_use: bool,
    phase_flags: [bool; 22],
    num_cpl_bands: usize,
    cpl_band_sizes: [u8; 22],
    cpl_band_struct: [u8; 18],
    cpl_coords: [[i32; 22]; NCH],
    num_rematrixing_bands: usize,
    rematrixing_flags: [bool; 4],
    start_freq: [usize; NCH],
    end_freq: [usize; NCH],
    num_exp_groups: [usize; NCH],
    dexps: [[i8; 272]; NCH],
    psd: [[i16; 256]; NCH],
    band_psd: [[i16; 51]; NCH],
    mask: [[i16; 51]; NCH],
    bap: [[u8; 256]; NCH],
    snr_offset: [i32; NCH],
    fast_gain: [i32; NCH],
    dba_mode: [u8; NCH],
    dba_nsegs: [usize; NCH],
    dba_offsets: [[u8; 8]; NCH],
    dba_lengths: [[u8; 8]; NCH],
    dba_values: [[u8; 8]; NCH],
    pre_mantissa: [[[i32; 6]; 256]; NCH],
    fixed: [[i32; 256]; NCH],
    coeffs: [[f32; 256]; NCH],
    pub lfg: Lfg,
    /// overlap halves: slots 0..7 for an independent frame's channels, 7..14 for its dependent frame's
    delay: [[f32; 128]; 14],
    window: [f32; 256],
    imdct256: Imdct,
    imdct128: Imdct,
    dynrng_tab: [f32; 256],
    b1: [[i32; 3]; 32],
    b2: [[i32; 3]; 128],
    b3: [i32; 8],
    b4: [[i32; 2]; 128],
    b5: [i32; 16],
    /// decoded samples per bitstream channel (same slots as `delay`), num_blocks × 256 each
    pub out: [[f32; 1536]; 14],
    /// Tests only: reproduce FFmpeg's one-off disturbance of the overlap at the first block whose channels use
    /// different transform lengths (its "upmix the delay samples" step runs there although nothing was downmixed).
    #[cfg(test)]
    pub ffmpeg_upmix_quirk: bool,
}

fn sym_dequant(code: i32, levels: i32) -> i32 { ((code - (levels >> 1)) * (1 << 24)) / levels }

#[inline(always)]
fn mulh(a: i32, b: i32) -> i32 { ((a as i64 * b as i64) >> 32) as i32 }

impl Dec {
    pub fn new() -> Box<Dec> {
        // the context is large: build it zeroed in place
        let mut d: Box<std::mem::MaybeUninit<Dec>> = Box::new_uninit();
        // SAFETY: every field below is plain data for which all-zero bytes are valid, except the Imdct tables
        // (Vecs), which are written before use.
        unsafe {
            std::ptr::write_bytes(d.as_mut_ptr() as *mut u8, 0, std::mem::size_of::<Dec>());
            let p = d.as_mut_ptr();
            std::ptr::addr_of_mut!((*p).imdct256).write(Imdct::new(256));
            std::ptr::addr_of_mut!((*p).imdct128).write(Imdct::new(128));
            std::ptr::addr_of_mut!((*p).lfg).write(Lfg::new());
        }
        let mut d = unsafe { d.assume_init() };
        d.window = kbd_window();
        for i in 0..256 {
            let v = (i as i32 >> 5) - ((i as i32 >> 7) << 3) - 5;
            d.dynrng_tab[i] = 2f32.powi(v) * ((i as i32 & 0x1f) | 0x20) as f32;
        }
        for i in 0..32 {
            d.b1[i] = [sym_dequant(i as i32 / 9, 3), sym_dequant((i as i32 % 9) / 3, 3), sym_dequant(i as i32 % 3, 3)];
        }
        for i in 0..128 {
            let i = i as i32;
            d.b2[i as usize] = [sym_dequant(i / 25, 5), sym_dequant((i % 25) / 5, 5), sym_dequant(i % 5, 5)];
            d.b4[i as usize] = [sym_dequant(i / 11, 11), sym_dequant(i % 11, 11)];
        }
        for i in 0..7 { d.b3[i] = sym_dequant(i as i32, 7); }
        for i in 0..15 { d.b5[i] = sym_dequant(i as i32, 15); }
        d
    }

    /// Forgets the overlap (a fresh start, as after a seek).
    pub fn reset(&mut self) {
        self.delay = [[0.0; 128]; 14];
    }

    /// Decodes the frame at the start of `buf` (the rest of the packet may follow it) into `out[offset..]`.
    pub fn frame(&mut self, buf: &[u8], offset: usize) -> Result<(), FrameErr> {
        let mut b = Bits::new(buf);
        match self.parse_frame_header(&mut b) {
            Ok(()) => {}
            Err(HErr::Type) if self.substreamid != 0 => return Err(FrameErr::Skip),
            Err(_) => return Err(FrameErr::Bad),
        }
        if self.frame_size > buf.len() { return Err(FrameErr::Bad); }
        for blk in 0..self.num_blocks {
            if self.audio_block(&mut b, blk, offset).is_err() {
                // the rest of the frame is silent (FFmpeg repeats the last good block instead)
                for ch in 0..self.channels { self.out[offset + ch][blk * 256..self.num_blocks * 256].fill(0.0); }
                return Ok(());
            }
        }
        Ok(())
    }

    fn parse_frame_header(&mut self, b: &mut Bits) -> Result<(), HErr> {
        let h = parse_header(b)?;
        self.ba.sr_code = h.sr_code as usize;
        self.bsid = h.bsid;
        self.acmod = h.acmod;
        self.lfe_on = h.lfe_on;
        self.ba.sr_shift = h.sr_shift as u32;
        self.sample_rate = h.sample_rate;
        self.channels = CHANNELS[h.acmod as usize] + h.lfe_on as usize;
        self.fbw = self.channels - h.lfe_on as usize;
        self.lfe_ch = self.fbw + 1;
        self.frame_size = h.frame_size;
        self.num_blocks = h.num_blocks;
        self.frame_type = h.frame_type;
        self.substreamid = h.substreamid;
        self.channel_map = h.channel_map;
        if self.lfe_on {
            let l = self.lfe_ch;
            self.start_freq[l] = 0;
            self.end_freq[l] = 7;
            self.num_exp_groups[l] = 2;
            self.channel_in_cpl[l] = false;
        }
        if self.bsid <= 10 {
            self.eac3 = false;
            self.snr_offset_strategy = 2;
            self.block_switch_syntax = true;
            self.dither_flag_syntax = true;
            self.bit_allocation_syntax = true;
            self.fast_gain_syntax = false;
            self.first_cpl_leak = false;
            self.dba_syntax = true;
            self.skip_syntax = true;
            self.channel_uses_aht = [false; NCH];
            return Ok(());
        }
        self.eac3 = true;
        self.eac3_header(b)
    }

    /// The E-AC-3 audio frame element (FFmpeg's ff_eac3_parse_header after the BSI).
    fn eac3_header(&mut self, b: &mut Bits) -> Result<(), HErr> {
        if self.frame_type == FT_RESERVED { return Err(HErr::Type); }
        if self.substreamid != 0 { return Err(HErr::Type); }
        if self.ba.sr_code == 3 { return Err(HErr::Rate); } // reduced sample rates: not supported (as in FFmpeg)
        let nb = self.num_blocks;
        let (ac3_expstr, parse_aht) = if nb == 6 { (b.bit(), b.bit()) } else { (true, false) };
        self.snr_offset_strategy = b.get(2);
        let parse_transient = b.bit();
        self.block_switch_syntax = b.bit();
        if !self.block_switch_syntax { self.block_switch = [false; NCH]; }
        self.dither_flag_syntax = b.bit();
        if !self.dither_flag_syntax { for ch in 1..=self.fbw { self.dither_flag[ch] = true; } }
        self.dither_flag[CPL] = false;
        self.dither_flag[self.lfe_ch.min(NCH - 1)] = false;
        self.bit_allocation_syntax = b.bit();
        if !self.bit_allocation_syntax {
            self.ba.slow_decay = SLOW_DECAY[2];
            self.ba.fast_decay = FAST_DECAY[1];
            self.ba.slow_gain = SLOW_GAIN[1];
            self.ba.db_per_bit = DB_PER_BIT[2];
            self.ba.floor = FLOOR[7];
        }
        self.fast_gain_syntax = b.bit();
        self.dba_syntax = b.bit();
        self.skip_syntax = b.bit();
        let parse_spx_atten = b.bit();
        let mut num_cpl_blocks = 0;
        if self.acmod > 1 {
            for blk in 0..nb {
                self.cpl_strategy_exists[blk] = blk == 0 || b.bit();
                self.cpl_in_use[blk] = if self.cpl_strategy_exists[blk] { b.bit() } else { self.cpl_in_use[blk - 1] };
                num_cpl_blocks += self.cpl_in_use[blk] as usize;
            }
        } else {
            self.cpl_in_use = [false; 6];
        }
        if ac3_expstr {
            for blk in 0..nb {
                for ch in (!self.cpl_in_use[blk]) as usize..=self.fbw { self.exp_strategy[blk][ch] = b.get(2) as u8; }
            }
        } else {
            let first = !(self.acmod > 1 && num_cpl_blocks > 0) as usize;
            for ch in first..=self.fbw {
                let e = b.get(5) as usize;
                for blk in 0..6 { self.exp_strategy[blk][ch] = FRM_EXPSTR[e][blk]; }
            }
        }
        if self.lfe_on {
            for blk in 0..nb { self.exp_strategy[blk][self.lfe_ch] = b.get(1) as u8; }
        }
        if self.frame_type == FT_INDEPENDENT && (nb == 6 || b.bit()) { b.skip(5 * self.fbw); }
        if parse_aht {
            self.channel_uses_aht[CPL] = false;
            for ch in (num_cpl_blocks != 6) as usize..=self.channels {
                let mut use_aht = true;
                for blk in 1..6 {
                    if self.exp_strategy[blk][ch] != EXP_REUSE || (ch == 0 && self.cpl_strategy_exists[blk]) { use_aht = false; break; }
                }
                self.channel_uses_aht[ch] = use_aht && b.bit();
            }
        } else {
            self.channel_uses_aht = [false; NCH];
        }
        if self.snr_offset_strategy == 0 {
            let csnr = (b.get(6) as i32 - 15) << 4;
            let snr = (csnr + b.get(4) as i32) << 2;
            for ch in 0..=self.channels { self.snr_offset[ch] = snr; }
        }
        if parse_transient {
            for _ in 1..=self.fbw { if b.bit() { b.skip(10 + 8); } }
        }
        for ch in 1..=self.fbw {
            self.spx_atten_code[ch] = if parse_spx_atten && b.bit() { b.get(5) as i8 } else { -1 };
        }
        if nb > 1 && b.bit() {
            let fs = self.frame_size.saturating_sub(2).max(1);
            let log2 = 31 - (fs as u32).leading_zeros() as usize;
            b.skip((nb - 1) * (4 + log2));
        }
        for ch in 1..=self.fbw {
            self.first_spx_coords[ch] = true;
            self.first_cpl_coords[ch] = true;
        }
        self.first_cpl_leak = true;
        Ok(())
    }

    fn band_structure(b: &mut Bits, blk: usize, eac3: bool, start: usize, end: usize, default: &[u8], bs: &mut [u8], sizes: &mut [u8; 22]) -> usize {
        let n_sub = end - start;
        if blk == 0 { bs.copy_from_slice(default); }
        if !eac3 || b.bit() {
            for s in 0..n_sub.saturating_sub(1) { bs[start + 1 + s] = b.get(1) as u8; }
        }
        let mut n = n_sub;
        let mut sz = [0u8; 22];
        sz[0] = 12;
        let mut bnd = 0;
        for s in 1..n_sub {
            if bs[start + s] != 0 { n -= 1; sz[bnd] += 12; } else { bnd += 1; sz[bnd] = 12; }
        }
        sizes[..n].copy_from_slice(&sz[..n]);
        n
    }

    fn spx_strategy(&mut self, b: &mut Bits, blk: usize) -> Result<(), ()> {
        if self.acmod == 1 {
            self.channel_uses_spx[1] = true;
        } else {
            let mut m = b.get(self.fbw as u32);
            for ch in (1..=self.fbw).rev() { self.channel_uses_spx[ch] = m & 1 != 0; m >>= 1; }
        }
        let dst_start = b.get(2) as usize;
        let mut start_sub = b.get(3) as usize + 2;
        if start_sub > 7 { start_sub += start_sub - 7; }
        let mut end_sub = b.get(3) as usize + 5;
        if end_sub > 7 { end_sub += end_sub - 7; }
        let dst_start = dst_start * 12 + 25;
        let src_start = start_sub * 12 + 25;
        let dst_end = end_sub * 12 + 25;
        if start_sub >= end_sub || dst_start >= src_start { return Err(()); }
        self.spx_dst_start_freq = dst_start;
        self.spx_src_start_freq = src_start;
        self.spx_dst_end_freq = dst_end;
        let mut sizes = [0u8; 22];
        self.num_spx_bands = Self::band_structure(b, blk, self.eac3, start_sub, end_sub, &DEFAULT_SPX_BAND_STRUCT, &mut self.spx_band_struct, &mut sizes);
        self.spx_band_sizes = sizes;
        Ok(())
    }

    fn spx_coordinates(&mut self, b: &mut Bits) {
        for ch in 1..=self.fbw {
            if !self.channel_uses_spx[ch] { self.first_spx_coords[ch] = true; continue; }
            if self.first_spx_coords[ch] || b.bit() {
                self.first_spx_coords[ch] = false;
                let blend = b.get(5) as f32 * (1.0 / 32.0);
                let master = b.get(2) * 3;
                let mut bin = self.spx_src_start_freq;
                for bnd in 0..self.num_spx_bands {
                    let size = self.spx_band_sizes[bnd] as usize;
                    let nratio = ((bin + (size >> 1)) as f32 / self.spx_dst_end_freq as f32 - blend).clamp(0.0, 1.0);
                    let nblend = (3.0 * nratio).sqrt();
                    let sblend = (1.0 - nratio).sqrt();
                    bin += size;
                    let e = b.get(4);
                    let mut m = b.get(2) as i32;
                    if e == 15 { m <<= 1; } else { m += 4; }
                    m <<= 25 - e - master;
                    let coord = m as f32 * (1.0 / (1 << 23) as f32);
                    self.spx_noise_blend[ch][bnd] = nblend * coord;
                    self.spx_signal_blend[ch][bnd] = sblend * coord;
                }
            }
        }
    }

    fn coupling_strategy(&mut self, b: &mut Bits, blk: usize, stages: &mut [u8; NCH]) -> Result<(), ()> {
        *stages = [3; NCH];
        if !self.eac3 { self.cpl_in_use[blk] = b.bit(); }
        if self.cpl_in_use[blk] {
            if self.acmod < 2 { return Err(()); }
            if self.eac3 && b.bit() { return Err(()); } // enhanced coupling: not supported (as in FFmpeg)
            if self.eac3 && self.acmod == 2 {
                self.channel_in_cpl[1] = true;
                self.channel_in_cpl[2] = true;
            } else {
                for ch in 1..=self.fbw { self.channel_in_cpl[ch] = b.bit(); }
            }
            if self.acmod == 2 { self.phase_flags_in_use = b.bit(); }
            let start = b.get(4) as i32;
            let end = if self.spx_in_use { (self.spx_src_start_freq as i32 - 37) / 12 } else { b.get(4) as i32 + 3 };
            if start >= end { return Err(()); }
            self.start_freq[CPL] = (start * 12 + 37) as usize;
            self.end_freq[CPL] = (end * 12 + 37) as usize;
            let mut sizes = [0u8; 22];
            self.num_cpl_bands = Self::band_structure(b, blk, self.eac3, start as usize, end as usize, &DEFAULT_CPL_BAND_STRUCT, &mut self.cpl_band_struct, &mut sizes);
            self.cpl_band_sizes = sizes;
        } else {
            for ch in 1..=self.fbw {
                self.channel_in_cpl[ch] = false;
                self.first_cpl_coords[ch] = true;
            }
            self.first_cpl_leak = self.eac3;
            self.phase_flags_in_use = false;
        }
        Ok(())
    }

    fn coupling_coordinates(&mut self, b: &mut Bits, blk: usize) -> Result<(), ()> {
        let mut exist = false;
        for ch in 1..=self.fbw {
            if self.channel_in_cpl[ch] {
                if (self.eac3 && self.first_cpl_coords[ch]) || b.bit() {
                    self.first_cpl_coords[ch] = false;
                    exist = true;
                    let master = 3 * b.get(2);
                    for bnd in 0..self.num_cpl_bands {
                        let e = b.get(4);
                        let m = b.get(4) as i32;
                        let c = if e == 15 { m << 22 } else { (m + 16) << 21 };
                        self.cpl_coords[ch][bnd] = c >> (e + master);
                    }
                } else if blk == 0 {
                    return Err(());
                }
            } else {
                self.first_cpl_coords[ch] = true;
            }
        }
        if self.acmod == 2 && exist {
            for bnd in 0..self.num_cpl_bands { self.phase_flags[bnd] = if self.phase_flags_in_use { b.bit() } else { false }; }
        }
        Ok(())
    }

    fn decode_exponents(b: &mut Bits, strategy: u8, ngrps: usize, absexp: i32, dexps: &mut [i8]) -> Result<(), ()> {
        let group_size = strategy as usize + (strategy == EXP_D45) as usize;
        let mut prev = absexp;
        let mut j = 0;
        if ngrps * 3 * group_size > dexps.len() { return Err(()); }
        for _ in 0..ngrps {
            let acc = b.get(7) as i32;
            if acc >= 125 { return Err(()); }
            for d in [acc / 25, (acc % 25) / 5, (acc % 25) % 5] {
                prev += d - 2;
                if !(0..=24).contains(&prev) { return Err(()); }
                for _ in 0..group_size { dexps[j] = prev as i8; j += 1; }
            }
        }
        Ok(())
    }

    fn audio_block(&mut self, b: &mut Bits, blk: usize, offset: usize) -> Result<(), ()> {
        let fbw = self.fbw;
        let mut stages = [0u8; NCH];
        let mut different_transforms = false;
        if self.block_switch_syntax {
            for ch in 1..=fbw {
                self.block_switch[ch] = b.bit();
                if ch > 1 && self.block_switch[ch] != self.block_switch[1] { different_transforms = true; }
            }
        }
        if self.dither_flag_syntax {
            for ch in 1..=fbw { self.dither_flag[ch] = b.bit(); }
        }
        // dynamic range (drc_scale 1: the transmitted gain words apply as they are)
        let mut i = (self.acmod == 0) as usize;
        loop {
            if b.bit() {
                self.dynamic_range[i] = self.dynrng_tab[b.get(8) as usize];
            } else if blk == 0 {
                self.dynamic_range[i] = 1.0;
            }
            if i == 0 { break; }
            i -= 1;
        }
        // spectral extension
        if self.eac3 && (blk == 0 || b.bit()) {
            self.spx_in_use = b.bit();
            if self.spx_in_use { self.spx_strategy(b, blk)?; }
        }
        if !self.eac3 || !self.spx_in_use {
            self.spx_in_use = false;
            for ch in 1..=fbw {
                self.channel_uses_spx[ch] = false;
                self.first_spx_coords[ch] = true;
            }
        }
        if self.spx_in_use { self.spx_coordinates(b); }
        // coupling
        if if self.eac3 { self.cpl_strategy_exists[blk] } else { b.bit() } {
            self.coupling_strategy(b, blk, &mut stages)?;
        } else if !self.eac3 {
            if blk == 0 { return Err(()); }
            self.cpl_in_use[blk] = self.cpl_in_use[blk - 1];
        }
        let cpl_in_use = self.cpl_in_use[blk];
        if cpl_in_use { self.coupling_coordinates(b, blk)?; }
        // rematrixing
        if self.acmod == 2 {
            if (self.eac3 && blk == 0) || b.bit() {
                self.num_rematrixing_bands = 4;
                if cpl_in_use && self.start_freq[CPL] <= 61 {
                    self.num_rematrixing_bands -= 1 + (self.start_freq[CPL] == 37) as usize;
                } else if self.spx_in_use && self.spx_src_start_freq <= 61 {
                    self.num_rematrixing_bands -= 1;
                }
                for bnd in 0..self.num_rematrixing_bands { self.rematrixing_flags[bnd] = b.bit(); }
            } else if blk == 0 {
                self.num_rematrixing_bands = 0;
            }
        }
        // exponent strategies
        let first = (!cpl_in_use) as usize;
        for ch in first..=self.channels {
            if !self.eac3 { self.exp_strategy[blk][ch] = b.get(2 - (ch == self.lfe_ch) as u32) as u8; }
            if self.exp_strategy[blk][ch] != EXP_REUSE { stages[ch] = 3; }
        }
        // bandwidth
        for ch in 1..=fbw {
            self.start_freq[ch] = 0;
            let es = self.exp_strategy[blk][ch];
            if es != EXP_REUSE {
                let prev = self.end_freq[ch];
                if self.channel_in_cpl[ch] {
                    self.end_freq[ch] = self.start_freq[CPL];
                } else if self.channel_uses_spx[ch] {
                    self.end_freq[ch] = self.spx_src_start_freq;
                } else {
                    let code = b.get(6) as usize;
                    if code > 60 { return Err(()); }
                    self.end_freq[ch] = code * 3 + 73;
                }
                let gs = 3usize << (es - 1);
                self.num_exp_groups[ch] = (self.end_freq[ch] + gs - 4) / gs;
                if blk > 0 && self.end_freq[ch] != prev { stages = [3; NCH]; }
            }
        }
        if cpl_in_use && self.exp_strategy[blk][CPL] != EXP_REUSE {
            self.num_exp_groups[CPL] = (self.end_freq[CPL] - self.start_freq[CPL]) / (3 << (self.exp_strategy[blk][CPL] - 1));
        }
        // exponents
        for ch in first..=self.channels {
            let es = self.exp_strategy[blk][ch];
            if es != EXP_REUSE {
                let abs = (b.get(4) << (ch == 0) as u32) as i32;
                self.dexps[ch][0] = abs as i8;
                let at = self.start_freq[ch] + (ch != 0) as usize;
                let ng = self.num_exp_groups[ch];
                Self::decode_exponents(b, es, ng, abs, &mut self.dexps[ch][at..])?;
                if ch != CPL && ch != self.lfe_ch { b.skip(2); }
            }
        }
        // bit allocation parameters
        if self.bit_allocation_syntax {
            if b.bit() {
                let sh = self.ba.sr_shift;
                self.ba.slow_decay = SLOW_DECAY[b.get(2) as usize] >> sh;
                self.ba.fast_decay = FAST_DECAY[b.get(2) as usize] >> sh;
                self.ba.slow_gain = SLOW_GAIN[b.get(2) as usize];
                self.ba.db_per_bit = DB_PER_BIT[b.get(2) as usize];
                self.ba.floor = FLOOR[b.get(3) as usize];
                for ch in first..=self.channels { stages[ch] = stages[ch].max(2); }
            } else if blk == 0 {
                return Err(());
            }
        }
        // SNR offsets and fast gains
        if !self.eac3 || blk == 0 {
            if self.snr_offset_strategy != 0 && b.bit() {
                let mut snr = 0;
                let csnr = (b.get(6) as i32 - 15) << 4;
                for ch in first..=self.channels {
                    if ch == first || self.snr_offset_strategy == 2 { snr = (csnr + b.get(4) as i32) << 2; }
                    if blk != 0 && self.snr_offset[ch] != snr { stages[ch] = stages[ch].max(1); }
                    self.snr_offset[ch] = snr;
                    if !self.eac3 {
                        let prev = self.fast_gain[ch];
                        self.fast_gain[ch] = FAST_GAIN[b.get(3) as usize];
                        if blk != 0 && prev != self.fast_gain[ch] { stages[ch] = stages[ch].max(2); }
                    }
                }
            } else if !self.eac3 && blk == 0 {
                return Err(());
            }
        }
        if self.fast_gain_syntax && b.bit() {
            for ch in first..=self.channels {
                let prev = self.fast_gain[ch];
                self.fast_gain[ch] = FAST_GAIN[b.get(3) as usize];
                if blk != 0 && prev != self.fast_gain[ch] { stages[ch] = stages[ch].max(2); }
            }
        } else if self.eac3 && blk == 0 {
            for ch in first..=self.channels { self.fast_gain[ch] = FAST_GAIN[4]; }
        }
        if self.frame_type == FT_INDEPENDENT && b.bit() { b.skip(10); }
        // coupling leak
        if cpl_in_use {
            if self.first_cpl_leak || b.bit() {
                let fl = b.get(3) as i32;
                let sl = b.get(3) as i32;
                if blk != 0 && (fl != self.ba.cpl_fast_leak || sl != self.ba.cpl_slow_leak) { stages[CPL] = stages[CPL].max(2); }
                self.ba.cpl_fast_leak = fl;
                self.ba.cpl_slow_leak = sl;
            } else if !self.eac3 && blk == 0 {
                return Err(());
            }
            self.first_cpl_leak = false;
        }
        // delta bit allocation
        if self.dba_syntax && b.bit() {
            for ch in first..=fbw {
                self.dba_mode[ch] = b.get(2) as u8;
                if self.dba_mode[ch] == DBA_RESERVED { return Err(()); }
                stages[ch] = stages[ch].max(2);
            }
            for ch in first..=fbw {
                if self.dba_mode[ch] == DBA_NEW {
                    self.dba_nsegs[ch] = b.get(3) as usize + 1;
                    for seg in 0..self.dba_nsegs[ch] {
                        self.dba_offsets[ch][seg] = b.get(5) as u8;
                        self.dba_lengths[ch][seg] = b.get(4) as u8;
                        self.dba_values[ch][seg] = b.get(3) as u8;
                    }
                    stages[ch] = stages[ch].max(2);
                }
            }
        } else if blk == 0 {
            for ch in 0..=self.channels { self.dba_mode[ch] = DBA_NONE; }
        }
        // bit allocation
        for ch in first..=self.channels {
            if stages[ch] > 2 { self.calc_psd(ch); }
            if stages[ch] > 1 { self.calc_mask(ch)?; }
            if stages[ch] > 0 { self.calc_bap(ch); }
        }
        if self.skip_syntax && b.bit() {
            let n = b.get(9) as usize;
            b.skip(8 * n);
        }
        self.transform_coeffs(b, blk);
        if self.acmod == 2 { self.rematrix(); }
        // scaling: dynamic range and the fixed point headroom
        for ch in 1..=self.channels {
            let ach = if self.acmod == 0 && ch <= 2 { 2 - ch } else { 0 };
            let gain = self.dynamic_range[ach] * (1.0 / 4194304.0);
            for i in 0..256 { self.coeffs[ch][i] = self.fixed[ch][i] as f32 * gain; }
        }
        if self.spx_in_use { self.spectral_extension(); }
        #[cfg(test)]
        if different_transforms && self.ffmpeg_upmix_quirk {
            self.ffmpeg_upmix_quirk = false;
            let d = &mut self.delay;
            match self.acmod {
                0 | 2 => d[1] = d[0],
                6 => { d[3] = [0.0; 128]; d[2] = [0.0; 128]; }
                4 => d[2] = [0.0; 128],
                7 => { d[4] = [0.0; 128]; d[3] = [0.0; 128]; d[2] = d[1]; d[1] = [0.0; 128]; }
                5 => { d[3] = [0.0; 128]; d[2] = d[1]; d[1] = [0.0; 128]; }
                3 => { d[2] = d[1]; d[1] = [0.0; 128]; }
                _ => {}
            }
        }
        #[cfg(not(test))]
        let _ = different_transforms;
        self.imdct(blk, offset);
        Ok(())
    }

    fn calc_psd(&mut self, ch: usize) {
        let (start, end) = (self.start_freq[ch], self.end_freq[ch]);
        if start >= end { return; }
        for bin in start..end { self.psd[ch][bin] = 3072 - ((self.dexps[ch][bin] as i16) << 7); }
        let psd = &self.psd[ch];
        let band_psd = &mut self.band_psd[ch];
        let mut bin = start;
        let mut band = BIN_TO_BAND[start] as usize;
        loop {
            let mut v = psd[bin] as i32;
            bin += 1;
            let band_end = (BAND_START[band + 1] as usize).min(end);
            while bin < band_end {
                let p = psd[bin] as i32;
                let max = v.max(p);
                let adr = (max - ((v + p + 1) >> 1)).min(255);
                v = max + LOG_ADD[adr as usize] as i32;
                bin += 1;
            }
            band_psd[band] = v as i16;
            band += 1;
            if !(end > BAND_START[band] as usize) { break; }
        }
    }

    fn calc_mask(&mut self, ch: usize) -> Result<(), ()> {
        let (start, end) = (self.start_freq[ch], self.end_freq[ch]);
        if end == 0 { return Err(()); }
        if start >= end { return Ok(()); }
        let p = &self.ba;
        let fast_gain = self.fast_gain[ch];
        let is_lfe = self.lfe_on && ch == self.lfe_ch;
        let bp = &self.band_psd[ch];
        let bpsd = |i: usize| bp[i] as i32;
        let mut excite = [0i32; 51];
        let band_start = BIN_TO_BAND[start] as usize;
        let band_end = BIN_TO_BAND[end - 1] as usize + 1;
        let lowcomp1 = |a: i32, b0: i32, b1: i32, c: i32| -> i32 {
            if b0 + 256 == b1 { c } else if b0 > b1 { (a - 64).max(0) } else { a }
        };
        let lowcomp = |a: i32, b0: i32, b1: i32, bin: usize| -> i32 {
            if bin < 7 { lowcomp1(a, b0, b1, 384) } else if bin < 20 { lowcomp1(a, b0, b1, 320) } else { (a - 128).max(0) }
        };
        let begin;
        let (mut fastleak, mut slowleak);
        if band_start == 0 {
            let mut lc = 0;
            lc = lowcomp1(lc, bpsd(0), bpsd(1), 384);
            excite[0] = bpsd(0) - fast_gain - lc;
            lc = lowcomp1(lc, bpsd(1), bpsd(2), 384);
            excite[1] = bpsd(1) - fast_gain - lc;
            let mut bg = 7;
            fastleak = 0;
            slowleak = 0;
            for band in 2..7 {
                if !(is_lfe && band == 6) { lc = lowcomp1(lc, bpsd(band), bpsd(band + 1), 384); }
                fastleak = bpsd(band) - fast_gain;
                slowleak = bpsd(band) - p.slow_gain;
                excite[band] = fastleak - lc;
                if !(is_lfe && band == 6) && bpsd(band) <= bpsd(band + 1) { bg = band + 1; break; }
            }
            let end1 = band_end.min(22);
            for band in bg..end1 {
                if !(is_lfe && band == 6) { lc = lowcomp(lc, bpsd(band), bpsd(band + 1), band); }
                fastleak = (fastleak - p.fast_decay).max(bpsd(band) - fast_gain);
                slowleak = (slowleak - p.slow_decay).max(bpsd(band) - p.slow_gain);
                excite[band] = (fastleak - lc).max(slowleak);
            }
            begin = 22;
        } else {
            begin = band_start;
            fastleak = (p.cpl_fast_leak << 8) + 768;
            slowleak = (p.cpl_slow_leak << 8) + 768;
        }
        for band in begin..band_end {
            fastleak = (fastleak - p.fast_decay).max(bpsd(band) - fast_gain);
            slowleak = (slowleak - p.slow_decay).max(bpsd(band) - p.slow_gain);
            excite[band] = fastleak.max(slowleak);
        }
        let mask = &mut self.mask[ch];
        for band in band_start..band_end {
            let tmp = p.db_per_bit - bpsd(band);
            if tmp > 0 { excite[band] += tmp >> 2; }
            mask[band] = (HEARING_THRESHOLD[band >> p.sr_shift][p.sr_code] as i32).max(excite[band]) as i16;
        }
        let mode = self.dba_mode[ch];
        if mode == DBA_REUSE || mode == DBA_NEW {
            let nsegs = self.dba_nsegs[ch];
            if nsegs > 8 { return Err(()); }
            let mut band = band_start;
            for seg in 0..nsegs {
                band += self.dba_offsets[ch][seg] as usize;
                let len = self.dba_lengths[ch][seg] as usize;
                if band >= 50 || len > 50 - band { return Err(()); }
                let v = self.dba_values[ch][seg] as i32;
                let delta = if v >= 4 { (v - 3) * 128 } else { (v - 4) * 128 };
                for _ in 0..len {
                    mask[band] = (mask[band] as i32 + delta) as i16;
                    band += 1;
                }
            }
        }
        Ok(())
    }

    fn calc_bap(&mut self, ch: usize) {
        let (start, end) = (self.start_freq[ch], self.end_freq[ch]);
        let snr = self.snr_offset[ch];
        let floor = self.ba.floor;
        let tab = if self.channel_uses_aht[ch] { &HEBAP_TAB } else { &BAP_TAB };
        let bap = &mut self.bap[ch];
        if snr == -960 { *bap = [0; 256]; return; }
        if start >= end { return; }
        let mask = &self.mask[ch];
        let psd = &self.psd[ch];
        let mut bin = start;
        let mut band = BIN_TO_BAND[start] as usize;
        loop {
            let m = ((mask[band] as i32 - snr - floor).max(0) & 0x1fe0) + floor;
            band += 1;
            let band_end = (BAND_START[band] as usize).min(end);
            while bin < band_end {
                let a = ((psd[bin] as i32 - m) >> 5).clamp(0, 63);
                bap[bin] = tab[a as usize];
                bin += 1;
            }
            if !(end > band_end) { break; }
        }
    }

    fn transform_coeffs(&mut self, b: &mut Bits, blk: usize) {
        let mut g = Groups::default();
        let mut got_cpl = false;
        for ch in 1..=self.channels {
            self.coeffs_ch(b, blk, ch, &mut g);
            let mut end;
            if self.channel_in_cpl[ch] {
                if !got_cpl {
                    self.coeffs_ch(b, blk, CPL, &mut g);
                    self.uncouple();
                    got_cpl = true;
                }
                end = self.end_freq[CPL];
            } else {
                end = self.end_freq[ch];
            }
            loop {
                if end < 256 { self.fixed[ch][end] = 0; }
                end += 1;
                if end >= 256 { break; }
            }
        }
        // zero-bit coupled bins of channels that are not dithered
        for ch in 1..=self.fbw {
            if !self.dither_flag[ch] && self.channel_in_cpl[ch] {
                for i in self.start_freq[CPL]..self.end_freq[CPL] {
                    if self.bap[CPL][i] == 0 { self.fixed[ch][i] = 0; }
                }
            }
        }
    }

    fn coeffs_ch(&mut self, b: &mut Bits, blk: usize, ch: usize, g: &mut Groups) {
        if self.channel_uses_aht[ch] {
            if blk == 0 { self.aht_mantissas(b, ch); }
            for bin in self.start_freq[ch]..self.end_freq[ch] {
                self.fixed[ch][bin] = self.pre_mantissa[ch][bin][blk] >> self.dexps[ch][bin];
            }
            return;
        }
        let dither = ch == CPL || self.dither_flag[ch];
        let (start, end) = (self.start_freq[ch], self.end_freq[ch]);
        for freq in start..end {
            let bap = self.bap[ch][freq];
            let m: i32 = match bap {
                0 => {
                    if dither { ((((self.lfg.get() >> 8).wrapping_mul(181)) >> 8) as i32).wrapping_sub(5931008) } else { 0 }
                }
                1 => {
                    if g.b1 > 0 { g.b1 -= 1; g.b1_mant[g.b1] } else {
                        let v = b.get(5) as usize;
                        g.b1_mant = [self.b1[v][2], self.b1[v][1]];
                        g.b1 = 2;
                        self.b1[v][0]
                    }
                }
                2 => {
                    if g.b2 > 0 { g.b2 -= 1; g.b2_mant[g.b2] } else {
                        let v = b.get(7) as usize;
                        g.b2_mant = [self.b2[v][2], self.b2[v][1]];
                        g.b2 = 2;
                        self.b2[v][0]
                    }
                }
                3 => self.b3[b.get(3) as usize],
                4 => {
                    if g.b4 > 0 { g.b4 = 0; g.b4_mant } else {
                        let v = b.get(7) as usize;
                        g.b4_mant = self.b4[v][1];
                        g.b4 = 1;
                        self.b4[v][0]
                    }
                }
                5 => self.b5[b.get(4) as usize],
                _ => {
                    let q = QUANT_BITS[(bap as usize).min(15)];
                    ((b.sget(q) as u32) << (24 - q)) as i32
                }
            };
            self.fixed[ch][freq] = m >> self.dexps[ch][freq];
        }
    }

    fn uncouple(&mut self) {
        let mut bin = self.start_freq[CPL];
        for band in 0..self.num_cpl_bands {
            let bs = bin;
            let be = (bin + self.cpl_band_sizes[band] as usize).min(256);
            for ch in 1..=self.fbw {
                if !self.channel_in_cpl[ch] { continue; }
                let coord = self.cpl_coords[ch][band].wrapping_shl(5);
                for i in bs..be { self.fixed[ch][i] = mulh(self.fixed[CPL][i].wrapping_mul(16), coord); }
                if ch == 2 && self.phase_flags[band] {
                    for i in bs..be { self.fixed[2][i] = self.fixed[2][i].wrapping_neg(); }
                }
            }
            bin = be;
        }
    }

    fn rematrix(&mut self) {
        let end = self.end_freq[1].min(self.end_freq[2]);
        for bnd in 0..self.num_rematrixing_bands {
            if !self.rematrixing_flags[bnd] { continue; }
            let be = end.min(REMATRIX_BANDS[bnd + 1]);
            for i in REMATRIX_BANDS[bnd]..be {
                let t = self.fixed[1][i];
                self.fixed[1][i] = t.wrapping_add(self.fixed[2][i]);
                self.fixed[2][i] = t.wrapping_sub(self.fixed[2][i]);
            }
        }
    }

    fn aht_mantissas(&mut self, b: &mut Bits, ch: usize) {
        let gaq_mode = b.get(2);
        let end_bap = if gaq_mode < 2 { 12 } else { 17 };
        let (start, end) = (self.start_freq[ch], self.end_freq[ch]);
        let mut gain = [0i32; 264];
        let mut gs = 0;
        if gaq_mode == 1 || gaq_mode == 2 {
            for bin in start..end {
                let h = self.bap[ch][bin];
                if h > 7 && h < end_bap { gain[gs] = (b.get(1) << (gaq_mode - 1)) as i32; gs += 1; }
            }
        } else if gaq_mode == 3 {
            let mut gc = 2;
            for bin in start..end {
                let h = self.bap[ch][bin];
                if h > 7 && h < 17 {
                    let was = gc;
                    gc += 1;
                    if was == 2 {
                        let code = (b.get(5) as i32).min(26);
                        gain[gs] = code / 9;
                        gain[gs + 1] = (code % 9) / 3;
                        gain[gs + 2] = code % 3;
                        gs += 3;
                        gc = 0;
                    }
                }
            }
        }
        gs = 0;
        for bin in start..end {
            let hebap = self.bap[ch][bin] as usize;
            let bits = BITS_VS_HEBAP[hebap.min(19)] as u32;
            let pm = &mut self.pre_mantissa[ch][bin];
            if hebap == 0 {
                for blk in 0..6 { pm[blk] = (self.lfg.get() & 0x7f_ffff) as i32 - 0x40_0000; }
            } else if hebap < 8 {
                let v = b.get(bits) as usize;
                let row = match hebap { 1 => VQ1[v], 2 => VQ2[v], 3 => VQ3[v], 4 => VQ4[v], 5 => VQ5[v], 6 => VQ6[v], _ => VQ7[v] };
                for blk in 0..6 { pm[blk] = row[blk] as i32 * 256; }
            } else {
                let log_gain = if gaq_mode != 0 && (hebap as u8) < end_bap { let g = gain[gs]; gs += 1; g } else { 0 };
                let gbits = bits - log_gain as u32;
                for blk in 0..6 {
                    let mut mant = b.sget(gbits);
                    if log_gain != 0 && mant == -(1 << (gbits - 1)) {
                        let mbits = bits - (2 - log_gain) as u32;
                        mant = b.sget(mbits);
                        mant = ((mant as u32) << (23 - (mbits - 1))) as i32;
                        let bb = if mant >= 0 { 1 << (23 - log_gain) } else { GAQ_REMAP_2_4_B[hebap - 8][log_gain as usize - 1] as i32 * 256 };
                        mant = mant.wrapping_add(((GAQ_REMAP_2_4_A[hebap - 8][log_gain as usize - 1] as i64 * mant as i64) >> 15) as i32).wrapping_add(bb);
                    } else {
                        mant = mant.wrapping_mul(1 << (24 - bits));
                        if log_gain == 0 {
                            mant = mant.wrapping_add(((GAQ_REMAP_1[hebap - 8] as i64 * mant as i64) >> 15) as i32);
                        }
                    }
                    pm[blk] = mant;
                }
            }
            idct6(pm);
        }
    }

    fn spectral_extension(&mut self) {
        let mut wrapflag = [false; 22];
        wrapflag[0] = true;
        let mut copy_sizes = [0usize; 24];
        let mut ncopy = 0;
        let (dst0, src0) = (self.spx_dst_start_freq, self.spx_src_start_freq);
        let mut bin = dst0;
        for bnd in 0..self.num_spx_bands {
            let size = self.spx_band_sizes[bnd] as usize;
            if bin + size > src0 {
                copy_sizes[ncopy] = bin - dst0;
                ncopy += 1;
                bin = dst0;
                wrapflag[bnd] = true;
            }
            let mut i = 0;
            while i < size {
                if bin == src0 {
                    copy_sizes[ncopy] = bin - dst0;
                    ncopy += 1;
                    bin = dst0;
                }
                let cs = (size - i).min(src0 - bin);
                bin += cs;
                i += cs;
            }
        }
        copy_sizes[ncopy] = bin - dst0;
        ncopy += 1;
        for ch in 1..=self.fbw {
            if !self.channel_uses_spx[ch] { continue; }
            let c = &mut self.coeffs[ch];
            let mut bin = src0;
            for &n in &copy_sizes[..ncopy] {
                let n = n.min(256 - bin.min(256));
                c.copy_within(dst0..dst0 + n, bin);
                bin += n;
            }
            let mut rms = [0f32; 22];
            let mut bin = src0;
            for bnd in 0..self.num_spx_bands {
                let size = self.spx_band_sizes[bnd] as usize;
                let mut acc = 0f32;
                for _ in 0..size {
                    let v = if bin < 256 { c[bin] } else { 0.0 };
                    acc += v * v;
                    bin += 1;
                }
                rms[bnd] = (acc / size as f32).sqrt();
            }
            if self.spx_atten_code[ch] >= 0 {
                let code = self.spx_atten_code[ch] as i32;
                let att = |k: i32| 2f64.powf(-((code + 1) * (k + 1)) as f64 / 15.0) as f32;
                let (a0, a1, a2) = (att(0), att(1), att(2));
                let mut bin = src0 - 2;
                for bnd in 0..self.num_spx_bands {
                    if wrapflag[bnd] && bin + 5 <= 256 {
                        c[bin] *= a0;
                        c[bin + 1] *= a1;
                        c[bin + 2] *= a2;
                        c[bin + 3] *= a1;
                        c[bin + 4] *= a0;
                    }
                    bin += self.spx_band_sizes[bnd] as usize;
                }
            }
            let mut bin = src0;
            for bnd in 0..self.num_spx_bands {
                let nscale = self.spx_noise_blend[ch][bnd] * rms[bnd] * (1.0 / i32::MIN as f32);
                let sscale = self.spx_signal_blend[ch][bnd];
                for _ in 0..self.spx_band_sizes[bnd] {
                    let noise = nscale * (self.lfg.get() as i32) as f32;
                    if bin < 256 {
                        c[bin] *= sscale;
                        c[bin] += noise;
                    }
                    bin += 1;
                }
            }
        }
    }

    fn imdct(&mut self, blk: usize, offset: usize) {
        let mut tmp = [0f32; 256];
        let mut x = [0f32; 128];
        for ch in 1..=self.channels {
            let slot = ch - 1 + offset;
            let out = &mut self.out[slot][blk * 256..blk * 256 + 256];
            let delay = &mut self.delay[slot];
            let c = &self.coeffs[ch];
            if self.block_switch[ch] {
                for i in 0..128 { x[i] = c[2 * i]; }
                self.imdct128.run(&x, &mut tmp[..128]);
                window(out, delay, &tmp[..128], &self.window);
                for i in 0..128 { x[i] = c[2 * i + 1]; }
                self.imdct128.run(&x, &mut delay[..]);
            } else {
                self.imdct256.run(c, &mut tmp);
                window(out, delay, &tmp[..128], &self.window);
                delay.copy_from_slice(&tmp[128..]);
            }
        }
    }
}

/// FFmpeg's vector_fmul_window over 128 samples: the overlap of the previous block's tail and this block's head.
#[inline(always)]
fn window(dst: &mut [f32], prev: &[f32; 128], cur: &[f32], win: &[f32; 256]) {
    for a in 0..128 {
        let (s0, s1) = (prev[a], cur[127 - a]);
        let (wi, wj) = (win[a], win[255 - a]);
        dst[a] = s0 * wj - s1 * wi;
        dst[255 - a] = s0 * wi + s1 * wj;
    }
}

#[derive(Default)]
struct Groups { b1_mant: [i32; 2], b2_mant: [i32; 2], b4_mant: i32, b1: usize, b2: usize, b4: usize }

/// The 6-point inverse DCT of AHT pre-mantissas (24-bit fixed point, as the reference does it).
fn idct6(p: &mut [i32; 6]) {
    const C0: i64 = 10273905;
    const C1: i64 = 11863283;
    const C2: i64 = 3070444;
    let odd1 = p[1].wrapping_sub(p[3]).wrapping_sub(p[5]);
    let even2 = ((p[2] as i64 * C0) >> 23) as i32;
    let tmp = ((p[4] as i64 * C1) >> 23) as i32;
    let odd0 = (((p[1] as i64 + p[5] as i64) * C2) >> 23) as i32;
    let even0 = p[0].wrapping_add(tmp >> 1);
    let even1 = p[0].wrapping_sub(tmp);
    let (even0, even2) = (even0.wrapping_add(even2), even0.wrapping_sub(even2));
    let (odd0, odd2) = (odd0.wrapping_add(p[1]).wrapping_add(p[3]), odd0.wrapping_add(p[5]).wrapping_sub(p[3]));
    p[0] = even0.wrapping_add(odd0);
    p[1] = even1.wrapping_add(odd1);
    p[2] = even2.wrapping_add(odd2);
    p[3] = even2.wrapping_sub(odd2);
    p[4] = even1.wrapping_sub(odd1);
    p[5] = even0.wrapping_sub(odd0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imdct_matches_definition() {
        for m in [128usize, 256] {
            let t = Imdct::new(m);
            let x: Vec<f32> = (0..m).map(|i| ((i * 7919 % 113) as f32 - 56.0) / 50.0).collect();
            let mut out = vec![0f32; m];
            t.run(&x, &mut out);
            for j in 0..m {
                // the middle half of the full inverse MDCT y[n] = -sum X[k] cos(pi/m (n + 1/2 + m/2)(k + 1/2))
                let n = j + m / 2;
                let mut s = 0f64;
                for k in 0..m { s += x[k] as f64 * (std::f64::consts::PI / m as f64 * (n as f64 + 0.5 + m as f64 / 2.0) * (k as f64 + 0.5)).cos(); }
                assert!((s + out[j] as f64).abs() < 1e-3, "m {m} j {j}: {s} vs {}", out[j]);
            }
        }
    }

    #[test]
    fn frame_sizes() {
        assert_eq!(ac3_frame_words(0, 1), 69);
        assert_eq!(ac3_frame_words(1, 1), 70);
        assert_eq!(ac3_frame_words(37, 1), 1394);
        assert_eq!(ac3_frame_words(22, 1), 487);
        assert_eq!(ac3_frame_words(36, 2), 1920);
    }
}
