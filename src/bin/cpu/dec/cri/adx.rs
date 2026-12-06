//! CRI ADX. The header: 0x8000, the offset of "(c)CRI" + 6 (where the data starts) − 4, the coding type (3 is the
//! standard one; 2 fixed filters and 4 exponential scales are rare), frame size 18, 4 bits, channels, rate, total
//! samples, the high-pass cutoff the prediction filter is derived from, and a version (3, 4 or 5) whose second
//! byte 8 / 9 marks the scale encryption. Version 4 then holds each channel's starting history and, when there is
//! room, the loop info, whose first field counts the blank samples the encoder put in front to align the loop: those
//! are trimmed, like the encoder delay they are. The data: frames of 18 bytes per channel, interleaved, each a
//! 16-bit scale and 32 signed nibbles, predicted from the two samples before; a scale with its top bit set ends it.
//!
//! The decoding follows CRI's own library (as VGAudio and vgmstream reproduce it): the scale is stored minus one,
//! the filter coefficients are truncated, and version 3 rounds the two prediction terms apart. FFmpeg's decoder
//! takes the scale as is, rounds the coefficients and starts from silent history, so it differs by a few LSB.
//!
//! The prediction carries through the whole file, so a seek decodes from the start (fast: integer ADPCM).
use super::super::Stream;
use super::{frame_at, CHUNK};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Bytes per channel per frame, and samples in it.
const FRAME: usize = 18;
const SPF: usize = 32;
/// The scale's top bit: the end-of-stream marker (0x8001 + size).
const END: u16 = 0x8000;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Coding { Fixed, Standard, Exp }

/// The fixed filters of coding type 2 (the XA ones, in 4.12).
const FIXED: [[i32; 2]; 4] = [[0, 0], [0x0F00, 0], [0x1CC0, -0x0D00], [0x1880, -0x0DC0]];

/// Type 8 keys (start, multiplier, increment) from the keystrings of known games, as vgmstream lists them.
const KEYS8: &[(u16, u16, u16)] = &[
    (0x49e1, 0x4a57, 0x553d), (0x5f5d, 0x58bd, 0x55ed), (0x50fb, 0x5803, 0x5701), (0x4f3f, 0x472f, 0x562f),
    (0x66f5, 0x58bd, 0x4459), (0x5deb, 0x5f27, 0x673f), (0x46d3, 0x5ced, 0x474d), (0x440b, 0x6539, 0x5723),
    (0x586d, 0x5d65, 0x63eb), (0x4969, 0x5deb, 0x467f), (0x4d65, 0x5eb7, 0x5dfd), (0x55b7, 0x6191, 0x5a77),
    (0x5a17, 0x509f, 0x5bfd), (0x4c01, 0x549d, 0x676f), (0x5803, 0x4555, 0x47bf), (0x59ed, 0x4679, 0x46c9),
    (0x6157, 0x6809, 0x4045), (0x45af, 0x5f27, 0x52b1), (0x5f65, 0x5b3d, 0x5f65), (0x5563, 0x5047, 0x43ed),
    (0x4f7b, 0x4fdb, 0x5cbf), (0x4f7b, 0x5071, 0x4c61), (0x53e9, 0x586d, 0x4eaf), (0x47e1, 0x60e9, 0x51c1),
    (0x481d, 0x4f25, 0x5243), (0x413b, 0x543b, 0x57d1), (0x440b, 0x4327, 0x564b), (0x5f5d, 0x552b, 0x5507),
    (0x645d, 0x6011, 0x5c29), (0x62ad, 0x4b13, 0x5957), (0x6305, 0x509f, 0x4c01), (0x55b7, 0x67e5, 0x5387),
    (0x6731, 0x645d, 0x566b), (0x5fc5, 0x63d9, 0x599f), (0x4c73, 0x4d8d, 0x5827), (0x5a11, 0x67e5, 0x6751),
    (0x5e75, 0x4a89, 0x4c61), (0x64ab, 0x5297, 0x632f), (0x4d81, 0x5243, 0x58c7), (0x54d1, 0x526d, 0x5e8b),
    (0x4d05, 0x663b, 0x6343), (0x40a9, 0x46b1, 0x62ad), (0x4609, 0x671f, 0x4b65), (0x41ef, 0x463d, 0x5507),
    (0x4369, 0x486d, 0x5461), (0x6809, 0x5fd5, 0x5bb1), (0x5c33, 0x4133, 0x4ce7), (0x4133, 0x5a01, 0x5723),
    (0x55d9, 0x46d3, 0x5b01), (0x658f, 0x4a89, 0x5213), (0x6109, 0x5135, 0x673f), (0x4919, 0x612d, 0x4919),
    (0x5761, 0x6283, 0x4531), (0x481d, 0x44f9, 0x4e35), (0x5381, 0x5701, 0x665b), (0x67cd, 0x5ca7, 0x655f),
    (0x5347, 0x4fb7, 0x6415), (0x61c7, 0x4549, 0x4337), (0x5381, 0x52e5, 0x53e9), (0x52ff, 0x649f, 0x448f),
    (0x58a3, 0x66f5, 0x599f), (0x62d7, 0x483d, 0x4fb7), (0x5827, 0x612d, 0x5585), (0x60ad, 0x5689, 0x5281),
];
/// Type 9 keys: a known (start, multiplier, increment), or 0s and the game's 64-bit keycode to derive them from.
const KEYS9: &[(u16, u16, u16, u64)] = &[
    (0x07d2, 0x1ec5, 0x0c7f, 0), (0x0003, 0x0d19, 0x043b, 416383518), (0x0005, 0x0bcd, 0x1add, 683461999),
    (0x0000, 0x2b99, 0x3e33, 45719322), (0x0000, 0x12fd, 0x1fbd, 19910623), (0x5e4b, 0x190d, 0x76bb, 145552191146490718),
    (0x3f10, 0x3651, 0x6d31, 4867249871962584729), (0x5152, 0x7979, 0x152b, 165521992944278), (0x03fc, 0x0749, 0x12ef, 0),
    (0x2669, 0x1495, 0x2407, 6183755869466481156), (0x2378, 0x5511, 0x0201, 5613126134333697),
    (0x0613, 0x0e3d, 0x6dff, 1175268187653273344), (0x0000, 0x1c85, 0x7043, 29915170), (0, 0, 0, 10882899),
    (0, 0, 0, 22759300), (0, 0, 0, 6349046567469313), (0, 0, 0, 9170825592834449000), (0, 0, 0, 1991062320101111),
    (0, 0, 0, 1731948526), (0, 0, 0, 9923540143823782), (0, 0, 0, 301179795002661), (0, 0, 0, 1655728931134731873),
    (0, 0, 0, 32105414741057402), (0, 0, 0, 32931609366120192),
];

/// The type 9 key from a keycode (no subkey: that only comes from an AWB container).
fn key9(code: u64) -> (u16, u16, u16) {
    let k = code.wrapping_sub(1);
    (((k >> 27) & 0x7FFF) as u16, (((k >> 12) & 0x7FFC) | 1) as u16, (((k << 1) & 0x7FFF) | 1) as u16)
}

#[derive(Clone, Debug)]
pub(super) struct Hdr {
    ch: usize,
    rate: u32,
    coding: Coding,
    /// version 3's separately rounded prediction terms
    v3: bool,
    coef: [i32; 2],
    hist: Vec<[i32; 2]>,
    data_at: u64,
    /// samples of data the file holds (header count, or less when the file is cut short)
    total: u64,
    /// blank alignment samples at the front, trimmed
    skip: u64,
    /// encrypted: the scale key (start, multiplier, increment)
    key: Option<(u16, u16, u16)>,
    /// what a stored scale becomes: (s & mask) + bias
    mask: u16,
    bias: i32,
}
impl Hdr {
    fn len(&self) -> u64 { self.total.saturating_sub(self.skip) }
}

fn be16(b: &[u8], o: usize) -> u16 { u16::from_be_bytes([b[o], b[o + 1]]) }
fn be32(b: &[u8], o: usize) -> u32 { u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }

/// The prediction filter for a high-pass cutoff (CRI truncates; FFmpeg rounds).
fn coefs(cutoff: u32, rate: u32, round: bool) -> [i32; 2] {
    let s2 = std::f64::consts::SQRT_2;
    let a = s2 - (2.0 * std::f64::consts::PI * cutoff as f64 / rate as f64).cos();
    let b = s2 - 1.0;
    let c = (a - ((a + b) * (a - b)).max(0.0).sqrt()) / b;
    if round { [(c * 8192.0).round() as i32, (-(c * c) * 4096.0).round() as i32] } else { [(c * 8192.0) as i16 as i32, (c * c * -4096.0) as i16 as i32] }
}

fn header(f: &mut File) -> Result<Hdr, String> {
    let flen = f.metadata().map_err(|e| e.to_string())?.len();
    let mut h = [0u8; 0x14];
    f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    f.read_exact(&mut h).map_err(|_| "not an ADX file")?;
    if be16(&h, 0) != 0x8000 { return Err("not an ADX file".into()); }
    let data_at = be16(&h, 2) as u64 + 4;
    if data_at < 0x14 + 6 || data_at > flen { return Err("not an ADX file (bad header size)".into()); }
    let mut hd = vec![0u8; data_at as usize];
    f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    f.read_exact(&mut hd).map_err(|e| e.to_string())?;
    if &hd[hd.len() - 6..] != b"(c)CRI" { return Err("not an ADX file (no (c)CRI)".into()); }
    let coding = match h[4] {
        2 => Coding::Fixed,
        3 => Coding::Standard,
        4 => Coding::Exp,
        0x10 | 0x11 => return Err("AHX (CRI's MPEG audio) is not supported".into()),
        t => return Err(format!("unsupported ADX coding type {t}")),
    };
    if h[5] as usize != FRAME || h[6] != 4 { return Err(format!("unsupported ADX frame layout ({} bytes, {} bits)", h[5], h[6])); }
    let ch = h[7] as usize;
    if ch == 0 || ch > 8 { return Err(format!("unsupported ADX channel count {ch}")); }
    let rate = be32(&h, 8);
    if !(1000..=192_000).contains(&rate) { return Err(format!("unsupported ADX sample rate {rate}")); }
    let mut total = be32(&h, 12) as u64;
    let cutoff = be16(&h, 16) as u32;
    let (version, flags) = (h[18], h[19]);
    if !matches!(version, 3..=5) { return Err(format!("unsupported ADX version {version}")); }
    let enc = match flags { 0 => 0, 8 | 9 => flags, f => return Err(format!("unsupported ADX revision {f}")) };
    let version = if enc != 0 { 4 } else { version };
    // the data really there: whole frames before the end of the file
    let frames_in_file = (flen - data_at) / (FRAME * ch) as u64;
    if total == 0 { total = count_frames(f, data_at, ch, frames_in_file) * SPF as u64; }
    total = total.min(frames_in_file * SPF as u64);
    // a count that takes in the end marker's frame (FFmpeg's muxer writes one): the data ends a frame sooner
    let last = total.div_ceil(SPF as u64);
    if last > 0 {
        let mut fr = vec![0u8; FRAME * ch];
        if f.seek(SeekFrom::Start(data_at + (last - 1) * (FRAME * ch) as u64)).is_ok() && f.read_exact(&mut fr).is_ok()
            && fr.chunks_exact(FRAME).any(|b| be16(b, 0) & END != 0) {
            total = (last - 1) * SPF as u64;
        }
    }

    let mut hist = vec![[0i32; 2]; ch];
    let mut skip = 0u64;
    // the loop info's place, when the header has room for it (version 4: after the history samples)
    let loops_at = match version {
        3 => Some(0x14usize),
        4 => {
            let hsize = (4 * ch).max(8);
            if 0x18 + hsize <= hd.len() {
                for (c, hc) in hist.iter_mut().enumerate() {
                    *hc = [be16(&hd, 0x18 + 4 * c) as i16 as i32, be16(&hd, 0x1A + 4 * c) as i16 as i32];
                }
            }
            Some(0x18 + hsize)
        }
        _ => None,
    };
    if let Some(at) = loops_at {
        // "AINF" right after would mean an info chunk instead of loop data
        if at + 0x18 <= hd.len() - 6 && hd.get(at + 4..at + 8) != Some(b"AINF") {
            let ins = be16(&hd, at) as u64;
            if ins < SPF as u64 * 2 && ins < total { skip = ins; }
        }
    }
    let mut hdr = Hdr { ch, rate, coding, v3: version == 3, coef: coefs(cutoff, rate, false), hist, data_at, total, skip, key: None, mask: 0x1FFF, bias: 1 };
    if coding == Coding::Fixed { hdr.coef = [0, 0]; }
    if enc != 0 { hdr.key = Some(find_key(f, &hdr, enc).ok_or("encrypted ADX")?); }
    Ok(hdr)
}

/// Frames before the end marker (for a header that leaves the total at 0).
fn count_frames(f: &mut File, data_at: u64, ch: usize, max: u64) -> u64 {
    let fb = FRAME * ch;
    let mut buf = vec![0u8; fb * 512];
    let mut n = 0u64;
    if f.seek(SeekFrom::Start(data_at)).is_err() { return 0; }
    while n < max {
        let want = ((max - n) as usize).min(512) * fb;
        if f.read_exact(&mut buf[..want]).is_err() { return n; }
        for fr in buf[..want].chunks_exact(fb) {
            if fr.chunks_exact(FRAME).any(|b| be16(b, 0) & END != 0) { return n; }
            n += 1;
        }
    }
    n
}

/// The key for an encrypted file: the first known one under which the frames' scales come out plausible. The
/// encoder never uses all 13 scale bits, so after the XOR the unused ones must equal the key stream's
/// (vgmstream's test: bits 13-14 for type 8; bit 12 for type 9). Blank frames aren't encrypted and are skipped.
fn find_key(f: &mut File, h: &Hdr, enc: u8) -> Option<(u16, u16, u16)> {
    const WANT: usize = 128;
    const BLANK: u16 = 0xFFFF;
    let blocks = (h.total.div_ceil(SPF as u64) * h.ch as u64) as usize;
    let mut buf = vec![0u8; FRAME * 256];
    f.seek(SeekFrom::Start(h.data_at)).ok()?;
    let (mut lead, mut scales, mut valid) = (0usize, Vec::new(), 0usize);
    let mut i = 0;
    'read: while i < blocks {
        let n = (blocks - i).min(256);
        if f.read_exact(&mut buf[..n * FRAME]).is_err() { break; }
        for b in buf[..n * FRAME].chunks_exact(FRAME) {
            i += 1;
            let blank = b.iter().all(|&x| x == 0);
            if blank && scales.is_empty() { lead += 1; continue; }
            if blank { scales.push(BLANK); continue; }
            scales.push(be16(b, 0));
            valid += 1;
            if valid >= WANT { break 'read; }
        }
    }
    if valid == 0 { return None; }
    let mask: u16 = if enc == 8 { 0x6000 } else { 0x1000 };
    let fits = |(start, mul, add): (u16, u16, u16)| {
        let mut x = start;
        for _ in 0..lead { x = x.wrapping_mul(mul).wrapping_add(add) & 0x7FFF; }
        for &s in &scales {
            if s != BLANK && (s & mask) != (x & mask) { return false; }
            x = x.wrapping_mul(mul).wrapping_add(add) & 0x7FFF;
        }
        true
    };
    if enc == 8 { KEYS8.iter().copied().find(|&k| fits(k)) } else {
        KEYS9.iter().map(|&(a, b, c, code)| if a | b | c != 0 { (a, b, c) } else { key9(code) }).find(|&k| fits(k))
    }
}

/// The decoding state: each channel's two previous samples, and the key stream when encrypted.
#[derive(Clone)]
struct Dec { hist: Vec<[i32; 2]>, x: u16 }
impl Dec {
    /// Decodes one frame (all channels) into `out` (32 × ch interleaved); false at the end marker.
    #[inline]
    fn frame(&mut self, h: &Hdr, raw: &[u8], out: &mut [i16]) -> bool {
        if raw.chunks_exact(FRAME).any(|b| be16(b, 0) & END != 0) { return false; }
        let ch = h.ch;
        // each channel's block: its nibbles, scale and filter
        let mut lanes = [Lane { nib: [0; 16], scale: 0, coef: [0; 2] }; 8];
        for (lane, b) in lanes.iter_mut().zip(raw.chunks_exact(FRAME)) {
            let mut s = be16(b, 0);
            if let Some((_, mul, add)) = h.key {
                s ^= self.x;
                self.x = self.x.wrapping_mul(mul).wrapping_add(add) & 0x7FFF;
            }
            (lane.scale, lane.coef) = match h.coding {
                Coding::Standard => ((s & h.mask) as i32 + h.bias, h.coef),
                Coding::Fixed => ((s & 0x1FFF) as i32 + 1, FIXED[(b[0] >> 5) as usize & 3]),
                Coding::Exp => (1i32 << (12 - (s & 0x1FFF).min(12)), h.coef),
            };
            lane.nib.copy_from_slice(&b[2..]);
        }
        // channels two at a time: their prediction chains are independent, so the CPU runs them side by side
        let mut c = 0;
        while c < ch {
            let n = if c + 1 < ch { 2 } else { 1 };
            let mut tmp = [[0i16; SPF]; 2];
            let mut hist = [self.hist[c], self.hist[(c + 1).min(ch - 1)]];
            let l = [lanes[c], lanes[(c + 1).min(ch - 1)]];
            if h.v3 { block::<true>(&l, &mut hist, &mut tmp) } else { block::<false>(&l, &mut hist, &mut tmp) }
            for k in 0..n {
                self.hist[c + k] = hist[k];
                for (o, &v) in out[c + k..].iter_mut().step_by(ch).zip(&tmp[k]) { *o = v; }
            }
            c += n;
        }
        true
    }
}

#[derive(Clone, Copy)]
struct Lane { nib: [u8; 16], scale: i32, coef: [i32; 2] }

/// Two channels' 32 samples: each nibble (high first) times the scale, plus the prediction from the two before.
#[inline(always)]
fn block<const V3: bool>(l: &[Lane; 2], hist: &mut [[i32; 2]; 2], out: &mut [[i16; SPF]; 2]) {
    let [[mut a1, mut a2], [mut b1, mut b2]] = *hist;
    let ([ac1, ac2], [bc1, bc2]) = (l[0].coef, l[1].coef);
    let pred = |c1: i32, c2: i32, h1: i32, h2: i32| if V3 { ((c1 * h1) >> 12) + ((c2 * h2) >> 12) } else { (c1 * h1 + c2 * h2) >> 12 };
    for i in 0..SPF {
        let nib = |x: u8| if i & 1 == 0 { ((x as i8) >> 4) as i32 } else { (((x << 4) as i8) >> 4) as i32 };
        let va = (nib(l[0].nib[i / 2]) * l[0].scale + pred(ac1, ac2, a1, a2)).clamp(-32768, 32767);
        let vb = (nib(l[1].nib[i / 2]) * l[1].scale + pred(bc1, bc2, b1, b2)).clamp(-32768, 32767);
        (a2, a1, b2, b1) = (a1, va, b1, vb);
        out[0][i] = va as i16;
        out[1][i] = vb as i16;
    }
    *hist = [[a1, a2], [b1, b2]];
}

struct Adx {
    f: File,
    h: Hdr,
    dec: Dec,
    /// raw frames read ahead, and the next one's offset in it
    buf: Vec<u8>,
    bpos: usize,
    /// ADX frames still in the file to decode (from the header's count)
    frames_left: u64,
    /// output samples still to give out, and leading samples of the next frame to drop
    left: u64,
    drop: usize,
    pcm: Vec<i16>,
    done: bool,
}
impl Adx {
    /// The next raw frame (ch × 18 bytes), reading ahead; None at the end of the data.
    fn next_raw(&mut self) -> Option<(usize, usize)> {
        let fb = FRAME * self.h.ch;
        if self.frames_left == 0 { return None; }
        if self.bpos + fb > self.buf.len() {
            let n = (self.frames_left.min(512) as usize) * fb;
            self.buf.resize(n, 0);
            if self.f.read_exact(&mut self.buf).is_err() { return None; }
            self.bpos = 0;
        }
        let at = self.bpos;
        self.bpos += fb;
        self.frames_left -= 1;
        Some((at, at + fb))
    }
    /// Decodes frames without output, up to the frame holding sample `n` (from the data's start).
    fn advance(&mut self, n: u64) {
        let mut scratch = [0i16; SPF * 8];
        for _ in 0..n / SPF as u64 {
            let Some((a, b)) = self.next_raw() else { self.done = true; return };
            let h = &self.h;
            if !self.dec.frame(h, &self.buf[a..b], &mut scratch[..SPF * h.ch]) { self.done = true; return; }
        }
        self.drop = (n % SPF as u64) as usize;
    }
}
impl Stream for Adx {
    fn rate(&self) -> u32 { self.h.rate }
    fn channels(&self) -> u16 { self.h.ch as u16 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        let ch = self.h.ch;
        let mut got = 0usize;
        while !self.done && self.left > 0 && got + SPF <= CHUNK {
            let Some((a, b)) = self.next_raw() else { self.done = true; break };
            self.pcm.resize(SPF * ch, 0);
            if !self.dec.frame(&self.h, &self.buf[a..b], &mut self.pcm) { self.done = true; break; }
            let take = ((SPF - self.drop) as u64).min(self.left) as usize;
            out.extend(self.pcm[self.drop * ch..(self.drop + take) * ch].iter().map(|&x| x as f32 * (1.0 / 32768.0)));
            self.left -= take as u64;
            self.drop = 0;
            got += take;
        }
        got > 0
    }
}

fn start(path: &Path, at: f64, tweak: impl FnOnce(&mut Hdr)) -> Result<(Adx, u64), String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut h = header(&mut f)?;
    tweak(&mut h);
    let want = frame_at(at, h.rate, h.len());
    f.seek(SeekFrom::Start(h.data_at)).map_err(|e| e.to_string())?;
    let dec = Dec { hist: h.hist.clone(), x: h.key.map_or(0, |k| k.0) };
    let frames_left = h.total.div_ceil(SPF as u64);
    let left = h.len() - want;
    let skip = h.skip;
    let mut s = Adx { f, h, dec, buf: Vec::new(), bpos: 0, frames_left, left, drop: 0, pcm: Vec::new(), done: false };
    s.advance(skip + want);
    Ok((s, want))
}

pub(super) fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let (s, want) = start(path, at, |_| {})?;
    Ok((Box::new(s), want))
}

/// (frames, rate)
pub(super) fn length(path: &Path) -> Result<(u64, u32), String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let h = header(&mut f)?;
    Ok((h.len(), h.rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coefficients() {
        // CRI truncates where FFmpeg rounds: 48 kHz is one apart
        assert_eq!(coefs(500, 44100, false), [7334, -3283]);
        assert_eq!(coefs(500, 48000, false), [7400, -3342]);
        assert_eq!(coefs(500, 48000, true), [7400, -3343]);
    }

    #[test]
    fn known_type9_keys_derive() {
        for &(a, b, c, code) in KEYS9 {
            if a | b | c != 0 && code != 0 { assert_eq!(key9(code), (a, b, c), "keycode {code}"); }
        }
    }

    /// Decodes a whole file the FFmpeg way (scale as stored, rounded coefficients, version 4 rounding, silent
    /// history, nothing trimmed, every frame in the file), to compare with its output bit for bit.
    pub(crate) fn decode_ffmpeg_way(path: &Path) -> Result<Vec<i16>, String> {
        let (mut s, _) = start(path, 0.0, |h| {
            let mut f = File::open(path).unwrap();
            let mut hb = [0u8; 0x14];
            f.read_exact(&mut hb).unwrap();
            h.coef = coefs(be16(&hb, 16) as u32, h.rate, true);
            h.v3 = false;
            h.hist.iter_mut().for_each(|x| *x = [0, 0]);
            h.skip = 0;
            h.mask = 0x7FFF;
            h.bias = 0;
            let flen = f.metadata().unwrap().len();
            h.total = (flen - h.data_at) / (FRAME * h.ch) as u64 * SPF as u64;
        })?;
        let mut v = Vec::new();
        while s.read(&mut v) {}
        Ok(v.iter().map(|&x| (x * 32768.0) as i16).collect())
    }

    /// ADX_FFCMP=<file.adx>=<ffmpeg s16le>;… : the FFmpeg-way decode must equal FFmpeg's (run with --nocapture)
    #[test]
    fn ffmpeg_way_matches() {
        let Ok(v) = std::env::var("ADX_FFCMP") else { return };
        for pair in v.split(';').filter(|p| !p.is_empty()) {
            let (a, r) = pair.rsplit_once('=').unwrap();
            let ours = decode_ffmpeg_way(Path::new(a)).unwrap();
            let raw = std::fs::read(r).unwrap();
            let theirs: Vec<i16> = raw.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
            let n = ours.len().min(theirs.len());
            let diff = ours[..n].iter().zip(&theirs[..n]).filter(|(a, b)| a != b).count();
            println!("{a}: ours {} theirs {} samples, {diff} differ", ours.len(), theirs.len());
            assert_eq!(diff, 0);
            assert_eq!(ours.len(), theirs.len());
        }
    }

    #[test]
    fn garbage_doesnt_panic() {
        let dir = std::env::temp_dir().join("grovr_adx_garbage");
        let _ = std::fs::create_dir_all(&dir);
        let mut x = 0x2468_ACE1u32;
        for len in [0usize, 3, 0x20, 0x200, 5000] {
            for ch in [1u8, 2, 8] {
                let mut d: Vec<u8> = (0..len).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect();
                if d.len() >= 0x20 {
                    d[0..2].copy_from_slice(&[0x80, 0]);
                    d[2..4].copy_from_slice(&0x1Cu16.to_be_bytes());
                    d[4..8].copy_from_slice(&[3, 18, 4, ch]);
                    d[8..12].copy_from_slice(&44100u32.to_be_bytes());
                    d[18] = 4;
                    d[19] = [0, 8, 9][(x % 3) as usize];
                    d[0x1A..0x20].copy_from_slice(b"(c)CRI");
                }
                let p = dir.join(format!("g{len}_{ch}.adx"));
                std::fs::write(&p, &d).unwrap();
                for at in [0.0, 0.01, 1e9] {
                    if let Ok((mut s, _)) = start(&p, at, |_| {}) { let mut v = Vec::new(); while s.read(&mut v) { v.clear(); } }
                }
                let _ = length(&p);
            }
        }
    }
}
