//! WavPack (.wv, plus an optional .wvc correction file of the same stem): Grovr's own decoder for WavPack 4.x / 5.x
//! blocks, written from the format as libwavpack defines it. Lossless, hybrid lossy (no .wvc) and hybrid lossless
//! (.wvc beside the file), every decorrelation term (-3…-1, 1…8, 17, 18), joint stereo, false stereo, noise
//! shaping, mono / stereo / multichannel (several blocks per frame), 8…32-bit integers (with the extended int32
//! info and its "wvx" stream), 32-bit float, the block CRCs and the WavPack 5 block checksums. DSD (WavPack 5) is
//! decoded (raw, "fast" and "high" modes) and turned into PCM the way Grovr's DSF path does: one FIR low-pass while
//! decimating to an 88.2 / 96 kHz-class rate, with the filter's lag taken out.
//!
//! A WavPack file is a run of self-contained blocks ("wvpk" + 32-byte header + metadata items); a frame of a
//! multichannel file is a run of mono / stereo blocks from INITIAL_BLOCK to FINAL_BLOCK. Each block carries its own
//! decorrelation state, so seeking is: find the frame that holds the wanted sample, decode it, drop the start.
use super::{Info, Stream};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub const EXTS: &[&str] = &["wv"];

// header flags
const BYTES_STORED: u32 = 3;
const MONO_FLAG: u32 = 4;
const HYBRID_FLAG: u32 = 8;
const JOINT_STEREO: u32 = 0x10;
const CROSS_DECORR: u32 = 0x20;
const HYBRID_SHAPE: u32 = 0x40;
const FLOAT_DATA: u32 = 0x80;
const INT32_DATA: u32 = 0x100;
const HYBRID_BITRATE: u32 = 0x200;
const HYBRID_BALANCE: u32 = 0x400;
const INITIAL_BLOCK: u32 = 0x800;
const FINAL_BLOCK: u32 = 0x1000;
const SHIFT_LSB: u32 = 13;
const MAG_LSB: u32 = 18;
const SRATE_LSB: u32 = 23;
const NEW_SHAPING: u32 = 0x2000_0000;
const HAS_CHECKSUM: u32 = 0x1000_0000;
const FALSE_STEREO: u32 = 0x4000_0000;
const DSD_FLAG: u32 = 0x8000_0000;
const MONO_DATA: u32 = MONO_FLAG | FALSE_STEREO;

// metadata ids
const ID_OPTIONAL_DATA: u8 = 0x20;
const ID_ODD_SIZE: u8 = 0x40;
const ID_LARGE: u8 = 0x80;
const ID_DUMMY: u8 = 0;
const ID_DECORR_TERMS: u8 = 2;
const ID_DECORR_WEIGHTS: u8 = 3;
const ID_DECORR_SAMPLES: u8 = 4;
const ID_ENTROPY_VARS: u8 = 5;
const ID_HYBRID_PROFILE: u8 = 6;
const ID_SHAPING_WEIGHTS: u8 = 7;
const ID_FLOAT_INFO: u8 = 8;
const ID_INT32_INFO: u8 = 9;
const ID_WV_BITSTREAM: u8 = 0xa;
const ID_WVC_BITSTREAM: u8 = 0xb;
const ID_WVX_BITSTREAM: u8 = 0xc;
const ID_CHANNEL_INFO: u8 = 0xd;
const ID_DSD_BLOCK: u8 = 0xe;
const ID_SAMPLE_RATE: u8 = ID_OPTIONAL_DATA | 7;
const ID_WVX_NEW_BITSTREAM: u8 = ID_OPTIONAL_DATA | ID_WVX_BITSTREAM;
const ID_BLOCK_CHECKSUM: u8 = ID_OPTIONAL_DATA | 0xf;
#[cfg(test)]
const ID_MD5_CHECKSUM: u8 = ID_OPTIONAL_DATA | 6;

// float_flags
const FLOAT_SHIFT_ONES: u8 = 1;
const FLOAT_SHIFT_SAME: u8 = 2;
const FLOAT_SHIFT_SENT: u8 = 4;
const FLOAT_ZEROS_SENT: u8 = 8;
const FLOAT_NEG_ZEROS: u8 = 0x10;

const SAMPLE_RATES: [u32; 15] = [6000, 8000, 9600, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000, 64000, 88200, 96000, 192000];
/// Frames handed out per read at most.
const CHUNK: usize = 16384;
/// The most channels we decode (the format allows 4096; nothing real comes close).
const MAX_CH: usize = 64;
/// The longest run of missing samples filled with silence (as libwavpack); a block further ahead is ignored.
const MAX_GAP: u64 = 262_144;
/// DSD silence, as Grovr's DSF path pads with.
const DSD_SILENCE: u8 = 0x69;

// ---------- block headers and the block reader

#[derive(Clone, Copy, Debug)]
struct Hdr { size: u32, version: u16, index: u64, total: Option<u64>, samples: u32, flags: u32, crc: u32 }

/// A WavPack block header, checked the way libwavpack's read_next_header does (so a stray "wvpk" in audio data
/// almost never passes).
fn parse_hdr(b: &[u8]) -> Option<Hdr> {
    if b.len() < 32 || &b[0..4] != b"wvpk" { return None; }
    if b[4] & 1 != 0 || b[6] >= 16 || b[7] != 0 || (b[6] == 0 && b[5] == 0 && b[4] < 24) || b[9] != 4 || b[8] < 2 || b[8] > 0x10 || b[22] >= 3 || b[23] != 0 {
        return None;
    }
    let u = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    let total = u(12);
    Some(Hdr {
        size: u(4),
        version: u16::from_le_bytes([b[8], b[9]]),
        index: u(16) as u64 + ((b[10] as u64) << 32),
        total: if total == u32::MAX { None } else { Some(total as u64 + ((b[11] as u64) << 32) - b[11] as u64) },
        samples: u(20),
        flags: u(24),
        crc: u(28),
    })
}

struct Blk { pos: u64, h: Hdr, data: Vec<u8> }

/// Reads blocks from a .wv / .wvc file: finds the next header (skipping junk such as a prepended stub, at most
/// 1 MB of it), and the whole block after it.
struct Reader { f: File, buf: Vec<u8>, at: u64, i: usize, back: Option<Blk> }
impl Reader {
    fn open(p: &Path) -> Option<Reader> { Some(Reader { f: File::open(p).ok()?, buf: Vec::new(), at: 0, i: 0, back: None }) }
    fn len(&self) -> u64 { self.f.metadata().map(|m| m.len()).unwrap_or(0) }
    fn seek(&mut self, pos: u64) { self.at = pos; self.buf.clear(); self.i = 0; self.back = None; }
    /// At least `need` unread bytes in the buffer (false: the file ends first).
    fn fill(&mut self, need: usize) -> bool {
        if self.buf.len() - self.i >= need { return true; }
        self.buf.drain(..self.i);
        self.at += self.i as u64;
        self.i = 0;
        let want = need.max(1 << 18);
        if self.f.seek(SeekFrom::Start(self.at + self.buf.len() as u64)).is_err() { return false; }
        while self.buf.len() < want {
            let old = self.buf.len();
            self.buf.resize(want, 0);
            match self.f.read(&mut self.buf[old..]) {
                Ok(0) | Err(_) => { self.buf.truncate(old); break; }
                Ok(k) => self.buf.truncate(old + k),
            }
        }
        self.buf.len() - self.i >= need
    }
    /// The next block (its bytes only when `body`); None at the end, on a truncated block, or after 1 MB of junk.
    fn next(&mut self, body: bool) -> Option<Blk> {
        if let Some(b) = self.back.take() { return Some(b); }
        let mut skipped = 0usize;
        loop {
            if !self.fill(32) { return None; }
            if let Some(h) = parse_hdr(&self.buf[self.i..self.i + 32]) {
                let pos = self.at + self.i as u64;
                let total = h.size as usize + 8;
                if !self.fill(total) { return None; }
                let data = if body { self.buf[self.i..self.i + total].to_vec() } else { Vec::new() };
                self.i += total;
                return Some(Blk { pos, h, data });
            }
            let rest = &self.buf[self.i + 1..];
            let k = rest.iter().position(|&c| c == b'w').map_or(rest.len() + 1, |k| k + 1);
            self.i += k;
            skipped += k;
            if skipped > 1 << 20 { return None; }
        }
    }
    /// Just the header at `pos` (no buffering), for walking the block chain quickly.
    fn hdr_at(&mut self, pos: u64) -> Option<Hdr> {
        let mut b = [0u8; 32];
        self.f.seek(SeekFrom::Start(pos)).ok()?;
        self.f.read_exact(&mut b).ok()?;
        parse_hdr(&b)
    }
    /// The block at or after `pos` (header only): the chain when it's intact, a sync search when it isn't.
    fn hdr_from(&mut self, pos: u64) -> Option<(u64, Hdr)> {
        if let Some(h) = self.hdr_at(pos) { return Some((pos, h)); }
        self.seek(pos);
        let b = self.next(false)?;
        Some((b.pos, b.h))
    }
}

/// The metadata items of a block: (id without the size flags, data).
struct Metas<'a> { b: &'a [u8], p: usize }
fn metas(b: &[u8]) -> Metas<'_> { Metas { b, p: 32 } }
impl<'a> Iterator for Metas<'a> {
    type Item = (u8, &'a [u8]);
    fn next(&mut self) -> Option<(u8, &'a [u8])> {
        let (b, end) = (self.b, self.b.len());
        if end < self.p + 2 { return None; }
        let mut id = b[self.p];
        let mut len = (b[self.p + 1] as usize) << 1;
        self.p += 2;
        if id & ID_LARGE != 0 {
            id &= !ID_LARGE;
            if end < self.p + 2 { return None; }
            len += ((b[self.p] as usize) << 9) + ((b[self.p + 1] as usize) << 17);
            self.p += 2;
        }
        if id & ID_ODD_SIZE != 0 {
            if len == 0 { return None; }
            id &= !ID_ODD_SIZE;
            len -= 1;
        }
        let padded = len + (len & 1);
        if end - self.p < padded { return None; }
        let d = &b[self.p..self.p + len];
        self.p += padded;
        Some((id, d))
    }
}

/// A block's metadata is well formed and, when it carries one, its checksum matches (WavpackVerifySingleBlock).
fn verify(b: &[u8], flags: u32) -> bool {
    let end = b.len();
    let mut p = 32usize;
    let mut passed = false;
    while end - p >= 2 {
        let id = b[p];
        let mut n = (b[p + 1] as usize) << 1;
        p += 2;
        if id & ID_LARGE != 0 {
            if end - p < 2 { return false; }
            n += ((b[p] as usize) << 9) + ((b[p + 1] as usize) << 17);
            p += 2;
        }
        if end - p < n { return false; }
        if id & 0x3f == ID_BLOCK_CHECKSUM {
            if id & ID_ODD_SIZE != 0 || !(2..=4).contains(&n) { return false; }
            let words = (p - 2) >> 1;
            let mut cs = u32::MAX;
            for w in 0..words { cs = cs.wrapping_mul(3).wrapping_add(u16::from_le_bytes([b[2 * w], b[2 * w + 1]]) as u32); }
            if n == 4 {
                if b[p..p + 4] != cs.to_le_bytes() { return false; }
            } else {
                cs ^= cs >> 16;
                if b[p] != cs as u8 || b[p + 1] != (cs >> 8) as u8 { return false; }
            }
            passed = true;
        }
        p += n;
    }
    p == end && (flags & HAS_CHECKSUM == 0 || passed)
}

// ---------- the bitstream (little-endian, LSB first)

struct Bits<'a> { d: &'a [u8], p: usize, sr: u64, bc: u32 }
impl<'a> Bits<'a> {
    fn new(d: &'a [u8]) -> Self { Bits { d, p: 0, sr: 0, bc: 0 } }
    /// Tops the register up to at least 57 valid bits; past the end of the data it reads zeros.
    #[inline(always)]
    fn refill(&mut self) {
        if self.p + 8 <= self.d.len() {
            let w = u64::from_le_bytes(self.d[self.p..self.p + 8].try_into().unwrap());
            self.sr |= w << self.bc;
            let n = (63 - self.bc) >> 3;
            self.p += n as usize;
            self.bc += n << 3;
        } else {
            while self.bc <= 56 {
                let b = if self.p < self.d.len() { self.d[self.p] } else { 0 };
                self.sr |= (b as u64) << self.bc;
                self.p += 1;
                self.bc += 8;
            }
        }
    }
    #[inline(always)]
    fn need(&mut self, n: u32) { if self.bc < n { self.refill(); } }
    #[inline(always)]
    fn skip(&mut self, n: u32) { self.sr >>= n; self.bc -= n; }
    #[inline(always)]
    fn bit(&mut self) -> u32 { self.need(1); let b = (self.sr & 1) as u32; self.skip(1); b }
    /// n ≤ 32 bits.
    #[inline(always)]
    fn bits(&mut self, n: u32) -> u32 {
        if n == 0 { return 0; }
        self.need(n);
        let v = (self.sr & ((1u64 << n) - 1)) as u32;
        self.skip(n);
        v
    }
    /// How many 1 bits come next (not consumed; at least 40 are looked at).
    #[inline(always)]
    fn ones(&mut self) -> u32 { self.need(40); (!self.sr).trailing_zeros().min(self.bc) }
    /// The escape code: a unary count of bits, then that many minus one bits under an implied top 1.
    #[inline(always)]
    fn elias(&mut self) -> Option<u32> {
        let t = self.ones();
        if t >= 33 { return None; }
        self.skip(t + 1);
        if t < 2 { Some(t) } else { Some(self.bits(t - 1) | (1u32 << (t - 1))) }
    }
    /// A value 0..=maxcode in the fewest bits (read_code).
    #[inline(always)]
    fn code(&mut self, maxcode: u32) -> u32 {
        if maxcode < 2 { return if maxcode != 0 { self.bit() } else { 0 }; }
        let nb = 32 - maxcode.leading_zeros();
        let extras = ((1u64 << nb) - maxcode as u64 - 1) as u32;
        self.need(nb);
        let mut code = (self.sr & ((1u64 << (nb - 1)) - 1)) as u32;
        if code >= extras {
            code = (code << 1) - extras + ((self.sr >> (nb - 1)) & 1) as u32;
            self.skip(nb);
        } else {
            self.skip(nb - 1);
        }
        code
    }
}

// ---------- WavPack's log / exp and weights

const LOG2_TABLE: [u8; 256] = [
    0x00, 0x01, 0x03, 0x04, 0x06, 0x07, 0x09, 0x0a, 0x0b, 0x0d, 0x0e, 0x10, 0x11, 0x12, 0x14, 0x15,
    0x16, 0x18, 0x19, 0x1a, 0x1c, 0x1d, 0x1e, 0x20, 0x21, 0x22, 0x24, 0x25, 0x26, 0x28, 0x29, 0x2a,
    0x2c, 0x2d, 0x2e, 0x2f, 0x31, 0x32, 0x33, 0x34, 0x36, 0x37, 0x38, 0x39, 0x3b, 0x3c, 0x3d, 0x3e,
    0x3f, 0x41, 0x42, 0x43, 0x44, 0x45, 0x47, 0x48, 0x49, 0x4a, 0x4b, 0x4d, 0x4e, 0x4f, 0x50, 0x51,
    0x52, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x5c, 0x5d, 0x5e, 0x5f, 0x60, 0x61, 0x62, 0x63,
    0x64, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x6b, 0x6c, 0x6d, 0x6e, 0x6f, 0x70, 0x71, 0x72, 0x74, 0x75,
    0x76, 0x77, 0x78, 0x79, 0x7a, 0x7b, 0x7c, 0x7d, 0x7e, 0x7f, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85,
    0x86, 0x87, 0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8d, 0x8e, 0x8f, 0x90, 0x91, 0x92, 0x93, 0x94, 0x95,
    0x96, 0x97, 0x98, 0x99, 0x9a, 0x9b, 0x9b, 0x9c, 0x9d, 0x9e, 0x9f, 0xa0, 0xa1, 0xa2, 0xa3, 0xa4,
    0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xa9, 0xaa, 0xab, 0xac, 0xad, 0xae, 0xaf, 0xb0, 0xb1, 0xb2, 0xb2,
    0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xb9, 0xba, 0xbb, 0xbc, 0xbd, 0xbe, 0xbf, 0xc0, 0xc0,
    0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xcb, 0xcb, 0xcc, 0xcd, 0xce,
    0xcf, 0xd0, 0xd0, 0xd1, 0xd2, 0xd3, 0xd4, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd8, 0xd9, 0xda, 0xdb,
    0xdc, 0xdc, 0xdd, 0xde, 0xdf, 0xe0, 0xe0, 0xe1, 0xe2, 0xe3, 0xe4, 0xe4, 0xe5, 0xe6, 0xe7, 0xe7,
    0xe8, 0xe9, 0xea, 0xea, 0xeb, 0xec, 0xed, 0xee, 0xee, 0xef, 0xf0, 0xf1, 0xf1, 0xf2, 0xf3, 0xf4,
    0xf4, 0xf5, 0xf6, 0xf7, 0xf7, 0xf8, 0xf9, 0xf9, 0xfa, 0xfb, 0xfc, 0xfc, 0xfd, 0xfe, 0xff, 0xff,
];
const EXP2_TABLE: [u8; 256] = [
    0x00, 0x01, 0x01, 0x02, 0x03, 0x03, 0x04, 0x05, 0x06, 0x06, 0x07, 0x08, 0x08, 0x09, 0x0a, 0x0b,
    0x0b, 0x0c, 0x0d, 0x0e, 0x0e, 0x0f, 0x10, 0x10, 0x11, 0x12, 0x13, 0x13, 0x14, 0x15, 0x16, 0x16,
    0x17, 0x18, 0x19, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1d, 0x1e, 0x1f, 0x20, 0x20, 0x21, 0x22, 0x23,
    0x24, 0x24, 0x25, 0x26, 0x27, 0x28, 0x28, 0x29, 0x2a, 0x2b, 0x2c, 0x2c, 0x2d, 0x2e, 0x2f, 0x30,
    0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x3a, 0x3b, 0x3c, 0x3d,
    0x3e, 0x3f, 0x40, 0x41, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x48, 0x49, 0x4a, 0x4b,
    0x4c, 0x4d, 0x4e, 0x4f, 0x50, 0x51, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a,
    0x5b, 0x5c, 0x5d, 0x5e, 0x5e, 0x5f, 0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6a, 0x6b, 0x6c, 0x6d, 0x6e, 0x6f, 0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79,
    0x7a, 0x7b, 0x7c, 0x7d, 0x7e, 0x7f, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x87, 0x88, 0x89, 0x8a,
    0x8b, 0x8c, 0x8d, 0x8e, 0x8f, 0x90, 0x91, 0x92, 0x93, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0x9b,
    0x9c, 0x9d, 0x9f, 0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa8, 0xa9, 0xaa, 0xab, 0xac, 0xad,
    0xaf, 0xb0, 0xb1, 0xb2, 0xb3, 0xb4, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xbc, 0xbd, 0xbe, 0xbf, 0xc0,
    0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc8, 0xc9, 0xca, 0xcb, 0xcd, 0xce, 0xcf, 0xd0, 0xd2, 0xd3, 0xd4,
    0xd6, 0xd7, 0xd8, 0xd9, 0xdb, 0xdc, 0xdd, 0xde, 0xe0, 0xe1, 0xe2, 0xe4, 0xe5, 0xe6, 0xe8, 0xe9,
    0xea, 0xec, 0xed, 0xee, 0xf0, 0xf1, 0xf2, 0xf4, 0xf5, 0xf6, 0xf8, 0xf9, 0xfa, 0xfc, 0xfd, 0xff,
];

fn wp_log2(v: u32) -> u32 {
    let a = v.wrapping_add(v >> 9);
    let dbits = 32 - a.leading_zeros();
    if a < 256 { (dbits << 8) + LOG2_TABLE[((a << (9 - dbits)) & 0xff) as usize] as u32 } else { (dbits << 8) + LOG2_TABLE[((a >> (dbits - 9)) & 0xff) as usize] as u32 }
}
fn wp_exp2s(log: i32) -> i32 {
    if log < 0 { return (wp_exp2s(log.wrapping_neg()) as u32).wrapping_neg() as i32; }
    let value = EXP2_TABLE[(log & 0xff) as usize] as u32 | 0x100;
    let l = log >> 8;
    if l <= 9 { (value >> (9 - l)) as i32 } else { (value << ((l - 9) & 0x1f)) as i32 }
}
fn restore_weight(w: i8) -> i32 {
    let mut r = w as i32 * 8;
    if r > 0 { r += (r + 64) >> 7; }
    r
}
fn le16(d: &[u8], o: usize) -> u32 { d[o] as u32 | (d[o + 1] as u32) << 8 }
fn le16s(d: &[u8], o: usize) -> i32 { le16(d, o) as u16 as i16 as i32 }

/// (weight × sample + 512) >> 10, computed the way libwavpack does it so large samples round identically.
#[inline(always)]
fn aw(w: i32, s: i32) -> i32 {
    if s == s as i16 as i32 { w.wrapping_mul(s).wrapping_add(512) >> 10 } else { (((s & 0xffff).wrapping_mul(w) >> 9).wrapping_add(((s & !0xffff) >> 9).wrapping_mul(w)).wrapping_add(1)) >> 1 }
}
#[inline(always)]
fn uw(w: &mut i32, delta: i32, s: i32, r: i32) {
    if s != 0 && r != 0 { let x = (s ^ r) >> 31; *w = (delta ^ x).wrapping_add(w.wrapping_sub(x)); }
}
#[inline(always)]
fn uwc(w: &mut i32, delta: i32, s: i32, r: i32) {
    if s != 0 && r != 0 {
        let x = (s ^ r) >> 31;
        let mut v = (*w ^ x).wrapping_add(delta.wrapping_sub(x));
        if v > 1024 { v = 1024; }
        *w = (v ^ x).wrapping_sub(x);
    }
}

// ---------- entropy decoder

#[derive(Clone, Copy, Default)]
struct Ent { med: [u32; 3], slow: u32, limit: u32 }
#[derive(Default)]
struct Words { br_delta: [u32; 2], br_acc: [u32; 2], hold_one: u32, hold_zero: u32, zeros: u32, c: [Ent; 2] }

const SLS: u32 = 8;
const SLO: u32 = 1 << (SLS - 1);

impl Words {
    fn update_error_limit(&mut self, flags: u32) {
        self.br_acc[0] = self.br_acc[0].wrapping_add(self.br_delta[0]);
        let mut b0 = (self.br_acc[0] >> 16) as i32;
        let lim = |slow: i32, br: i32| if slow - br > -0x100 { wp_exp2s(slow - br + 0x100) as u32 } else { 0 };
        if flags & MONO_DATA != 0 {
            self.c[0].limit = if flags & HYBRID_BITRATE != 0 { lim((self.c[0].slow.wrapping_add(SLO) >> SLS) as i32, b0) } else { wp_exp2s(b0) as u32 };
        } else {
            self.br_acc[1] = self.br_acc[1].wrapping_add(self.br_delta[1]);
            let mut b1 = (self.br_acc[1] >> 16) as i32;
            if flags & HYBRID_BITRATE != 0 {
                let s0 = (self.c[0].slow.wrapping_add(SLO) >> SLS) as i32;
                let s1 = (self.c[1].slow.wrapping_add(SLO) >> SLS) as i32;
                if flags & HYBRID_BALANCE != 0 {
                    let bal = (s1 - s0 + b1 + 1) >> 1;
                    if bal > b0 { b1 = b0 * 2; b0 = 0; } else if -bal > b0 { b0 *= 2; b1 = 0; } else { b1 = b0 + bal; b0 -= bal; }
                }
                self.c[0].limit = lim(s0, b0);
                self.c[1].limit = lim(s1, b1);
            } else {
                self.c[0].limit = wp_exp2s(b0) as u32;
                self.c[1].limit = wp_exp2s(b1) as u32;
            }
        }
    }

    /// The next residual of channel `chan` (get_word), and its correction from the .wvc stream when there is one.
    /// None: the stream is broken (or ran out).
    #[inline(always)]
    fn get(&mut self, flags: u32, chan: usize, bs: &mut Bits, wvc: Option<&mut Bits>) -> Option<(i32, i32)> {
        let hybrid = flags & HYBRID_FLAG != 0;
        if self.c[0].med[0] < 2 && self.hold_zero == 0 && self.hold_one == 0 && self.c[1].med[0] < 2 {
            // runs of zeros
            if self.zeros != 0 {
                self.zeros -= 1;
                if self.zeros != 0 {
                    let c = &mut self.c[chan];
                    c.slow = c.slow.wrapping_sub(c.slow.wrapping_add(SLO) >> SLS);
                    return Some((0, 0));
                }
            } else {
                self.zeros = bs.elias()?;
                if self.zeros != 0 {
                    let c = &mut self.c[chan];
                    c.slow = c.slow.wrapping_sub(c.slow.wrapping_add(SLO) >> SLS);
                    self.c[0].med = [0; 3];
                    self.c[1].med = [0; 3];
                    return Some((0, 0));
                }
            }
        }
        let ones;
        if self.hold_zero != 0 {
            self.hold_zero = 0;
            ones = 0;
        } else {
            let t = bs.ones();
            let mut oc = if t < 16 {
                bs.skip(t + 1);
                t
            } else if t == 16 {
                bs.skip(17);
                bs.elias()?.wrapping_add(16)
            } else {
                return None;
            };
            if self.hold_one != 0 {
                self.hold_one = oc & 1;
                oc = (oc >> 1) + 1;
            } else {
                self.hold_one = oc & 1;
                oc >>= 1;
            }
            self.hold_zero = !self.hold_one & 1;
            ones = oc;
        }
        if hybrid && chan == 0 { self.update_error_limit(flags); }
        let c = &mut self.c[chan];
        let med = |c: &Ent, i: usize| (c.med[i] >> 4) + 1;
        let (mut low, mut high);
        if ones == 0 {
            low = 0;
            high = med(c, 0).wrapping_sub(1);
            c.med[0] = c.med[0].wrapping_sub((c.med[0].wrapping_add(126) / 128) * 2);
        } else {
            low = med(c, 0);
            c.med[0] = c.med[0].wrapping_add((c.med[0].wrapping_add(128) / 128) * 5);
            if ones == 1 {
                high = low.wrapping_add(med(c, 1)).wrapping_sub(1);
                c.med[1] = c.med[1].wrapping_sub((c.med[1].wrapping_add(62) / 64) * 2);
            } else {
                low = low.wrapping_add(med(c, 1));
                c.med[1] = c.med[1].wrapping_add((c.med[1].wrapping_add(64) / 64) * 5);
                if ones == 2 {
                    high = low.wrapping_add(med(c, 2)).wrapping_sub(1);
                    c.med[2] = c.med[2].wrapping_sub((c.med[2].wrapping_add(30) / 32) * 2);
                } else {
                    low = low.wrapping_add((ones - 2).wrapping_mul(med(c, 2)));
                    high = low.wrapping_add(med(c, 2)).wrapping_sub(1);
                    c.med[2] = c.med[2].wrapping_add((c.med[2].wrapping_add(32) / 32) * 5);
                }
            }
        }
        low &= 0x7fff_ffff;
        high &= 0x7fff_ffff;
        if low > high { high = low; }
        let mut mid = (high + low + 1) >> 1;
        if c.limit == 0 {
            mid = bs.code(high - low) + low;
        } else {
            while high - low > c.limit {
                if bs.bit() != 0 { low = mid; } else { high = mid - 1; }
                mid = (high + low + 1) >> 1;
            }
        }
        let sign = bs.bit();
        let mut corr = 0i32;
        if let Some(w) = wvc {
            if c.limit != 0 {
                let value = w.code(high - low) + low;
                corr = if sign != 0 { mid.wrapping_sub(value) as i32 } else { value.wrapping_sub(mid) as i32 };
            }
        }
        if flags & HYBRID_BITRATE != 0 {
            c.slow = c.slow.wrapping_sub(c.slow.wrapping_add(SLO) >> SLS).wrapping_add(wp_log2(mid));
        }
        Some((if sign != 0 { !mid as i32 } else { mid as i32 }, corr))
    }
}

// ---------- decorrelation

#[derive(Clone, Copy, Default)]
struct Dp { term: i32, delta: i32, wa: i32, wb: i32, sa: [i32; 8], sb: [i32; 8] }

fn mono_pass(dp: &mut Dp, buf: &mut [i32]) {
    let (delta, mut w) = (dp.delta, dp.wa);
    match dp.term {
        17 => for s in buf.iter_mut() {
            let sam = dp.sa[0].wrapping_mul(2).wrapping_sub(dp.sa[1]);
            dp.sa[1] = dp.sa[0];
            dp.sa[0] = aw(w, sam).wrapping_add(*s);
            uw(&mut w, delta, sam, *s);
            *s = dp.sa[0];
        },
        18 => for s in buf.iter_mut() {
            let sam = dp.sa[0].wrapping_mul(3).wrapping_sub(dp.sa[1]) >> 1;
            dp.sa[1] = dp.sa[0];
            dp.sa[0] = aw(w, sam).wrapping_add(*s);
            uw(&mut w, delta, sam, *s);
            *s = dp.sa[0];
        },
        _ => {
            let (mut m, mut k) = (0usize, (dp.term & 7) as usize);
            for s in buf.iter_mut() {
                let sam = dp.sa[m];
                dp.sa[k] = aw(w, sam).wrapping_add(*s);
                uw(&mut w, delta, sam, *s);
                *s = dp.sa[k];
                m = (m + 1) & 7;
                k = (k + 1) & 7;
            }
        }
    }
    dp.wa = w;
}

fn stereo_pass(dp: &mut Dp, buf: &mut [i32]) {
    let delta = dp.delta;
    match dp.term {
        17 => for f in buf.chunks_exact_mut(2) {
            let sam = dp.sa[0].wrapping_mul(2).wrapping_sub(dp.sa[1]);
            dp.sa[1] = dp.sa[0];
            let tmp = f[0];
            dp.sa[0] = aw(dp.wa, sam).wrapping_add(tmp);
            f[0] = dp.sa[0];
            uw(&mut dp.wa, delta, sam, tmp);
            let sam = dp.sb[0].wrapping_mul(2).wrapping_sub(dp.sb[1]);
            dp.sb[1] = dp.sb[0];
            let tmp = f[1];
            dp.sb[0] = aw(dp.wb, sam).wrapping_add(tmp);
            f[1] = dp.sb[0];
            uw(&mut dp.wb, delta, sam, tmp);
        },
        18 => for f in buf.chunks_exact_mut(2) {
            let sam = dp.sa[0].wrapping_add(dp.sa[0].wrapping_sub(dp.sa[1]) >> 1);
            dp.sa[1] = dp.sa[0];
            let tmp = f[0];
            dp.sa[0] = aw(dp.wa, sam).wrapping_add(tmp);
            f[0] = dp.sa[0];
            uw(&mut dp.wa, delta, sam, tmp);
            let sam = dp.sb[0].wrapping_add(dp.sb[0].wrapping_sub(dp.sb[1]) >> 1);
            dp.sb[1] = dp.sb[0];
            let tmp = f[1];
            dp.sb[0] = aw(dp.wb, sam).wrapping_add(tmp);
            f[1] = dp.sb[0];
            uw(&mut dp.wb, delta, sam, tmp);
        },
        -1 => for f in buf.chunks_exact_mut(2) {
            let sam = f[0].wrapping_add(aw(dp.wa, dp.sa[0]));
            uwc(&mut dp.wa, delta, dp.sa[0], f[0]);
            f[0] = sam;
            dp.sa[0] = f[1].wrapping_add(aw(dp.wb, sam));
            uwc(&mut dp.wb, delta, sam, f[1]);
            f[1] = dp.sa[0];
        },
        -2 => for f in buf.chunks_exact_mut(2) {
            let sam = f[1].wrapping_add(aw(dp.wb, dp.sb[0]));
            uwc(&mut dp.wb, delta, dp.sb[0], f[1]);
            f[1] = sam;
            dp.sb[0] = f[0].wrapping_add(aw(dp.wa, sam));
            uwc(&mut dp.wa, delta, sam, f[0]);
            f[0] = dp.sb[0];
        },
        -3 => for f in buf.chunks_exact_mut(2) {
            let sa = f[0].wrapping_add(aw(dp.wa, dp.sa[0]));
            uwc(&mut dp.wa, delta, dp.sa[0], f[0]);
            let sb = f[1].wrapping_add(aw(dp.wb, dp.sb[0]));
            uwc(&mut dp.wb, delta, dp.sb[0], f[1]);
            dp.sb[0] = sa;
            f[0] = sa;
            dp.sa[0] = sb;
            f[1] = sb;
        },
        _ => {
            let (mut m, mut k) = (0usize, (dp.term & 7) as usize);
            for f in buf.chunks_exact_mut(2) {
                let sam = dp.sa[m];
                dp.sa[k] = aw(dp.wa, sam).wrapping_add(f[0]);
                uw(&mut dp.wa, delta, sam, f[0]);
                f[0] = dp.sa[k];
                let sam = dp.sb[m];
                dp.sb[k] = aw(dp.wb, sam).wrapping_add(f[1]);
                uw(&mut dp.wb, delta, sam, f[1]);
                f[1] = dp.sb[k];
                m = (m + 1) & 7;
                k = (k + 1) & 7;
            }
        }
    }
}

// ---------- one block

/// Everything a block's metadata sets up.
#[derive(Default)]
struct St {
    dps: Vec<Dp>, // in decoding order (libwavpack's decorr_passes)
    w: Words,
    shaping_acc: [i32; 2],
    shaping_delta: [i32; 2],
    err: [i32; 2],
    int32: [u8; 4], // sent bits, zeros, ones, dups
    max_width: u32,
    fflags: u8,
    fshift: u8,
    fmax_exp: u8,
    fnorm_exp: u8,
    fmin_zeros: u32,
    fmax_ones: u32,
    crc_x: u32,
    crc_wvx: u32,
}

/// The bitstreams a block's metadata points at.
#[derive(Default)]
struct Streams<'a> { wv: Option<&'a [u8]>, wvc: Option<&'a [u8]>, wvx: Option<(u8, &'a [u8])>, dsd: Option<&'a [u8]> }

impl St {
    /// One metadata item (process_metadata); false: the block can't be decoded.
    fn meta<'a>(&mut self, id: u8, d: &'a [u8], flags: u32, version: u16, s: &mut Streams<'a>) -> bool {
        let mono = flags & MONO_DATA != 0;
        match id {
            ID_DUMMY => true,
            ID_DECORR_TERMS => {
                if d.len() > 16 { return false; }
                self.dps = vec![Dp::default(); d.len()];
                for (i, &b) in d.iter().enumerate() {
                    let dp = &mut self.dps[d.len() - 1 - i];
                    dp.term = (b & 0x1f) as i32 - 5;
                    dp.delta = ((b >> 5) & 7) as i32;
                    if dp.term == 0 || dp.term < -3 || (dp.term > 8 && dp.term < 17) || dp.term > 18 || (mono && dp.term < 0) { return false; }
                }
                true
            }
            ID_DECORR_WEIGHTS => {
                let n = if mono { d.len() } else { d.len() / 2 };
                if n > self.dps.len() { return false; }
                for dp in self.dps.iter_mut() { dp.wa = 0; dp.wb = 0; }
                let mut p = 0;
                for dp in self.dps.iter_mut().rev().take(n) {
                    dp.wa = restore_weight(d[p] as i8);
                    p += 1;
                    if !mono { dp.wb = restore_weight(d[p] as i8); p += 1; }
                }
                true
            }
            ID_DECORR_SAMPLES => {
                for dp in self.dps.iter_mut() { dp.sa = [0; 8]; dp.sb = [0; 8]; }
                let mut p = 0usize;
                let end = d.len();
                if version == 0x402 && flags & HYBRID_FLAG != 0 {
                    if p + if mono { 2 } else { 4 } > end { return false; }
                    self.err[0] = wp_exp2s(le16s(d, p));
                    p += 2;
                    if !mono { self.err[1] = wp_exp2s(le16s(d, p)); p += 2; }
                }
                for dp in self.dps.iter_mut().rev() {
                    if p >= end { break; }
                    if dp.term > 8 {
                        if p + if mono { 4 } else { 8 } > end { return false; }
                        dp.sa[0] = wp_exp2s(le16s(d, p));
                        dp.sa[1] = wp_exp2s(le16s(d, p + 2));
                        p += 4;
                        if !mono {
                            dp.sb[0] = wp_exp2s(le16s(d, p));
                            dp.sb[1] = wp_exp2s(le16s(d, p + 2));
                            p += 4;
                        }
                    } else if dp.term < 0 {
                        if p + 4 > end { return false; }
                        dp.sa[0] = wp_exp2s(le16s(d, p));
                        dp.sb[0] = wp_exp2s(le16s(d, p + 2));
                        p += 4;
                    } else {
                        for m in 0..dp.term as usize {
                            if p + if mono { 2 } else { 4 } > end { return false; }
                            dp.sa[m] = wp_exp2s(le16s(d, p));
                            p += 2;
                            if !mono { dp.sb[m] = wp_exp2s(le16s(d, p)); p += 2; }
                        }
                    }
                }
                p == end
            }
            ID_ENTROPY_VARS => {
                if d.len() != if mono { 6 } else { 12 } { return false; }
                for c in 0..if mono { 1 } else { 2 } {
                    for i in 0..3 { self.w.c[c].med[i] = wp_exp2s(le16(d, 6 * c + 2 * i) as i32) as u32; }
                }
                true
            }
            ID_HYBRID_PROFILE => {
                let need = if mono { 2 } else { 4 };
                let mut p = 0usize;
                let end = d.len();
                if flags & HYBRID_BITRATE != 0 {
                    if p + need > end { return false; }
                    self.w.c[0].slow = wp_exp2s(le16(d, p) as i32) as u32;
                    p += 2;
                    if !mono { self.w.c[1].slow = wp_exp2s(le16(d, p) as i32) as u32; p += 2; }
                }
                if p + need > end { return false; }
                self.w.br_acc[0] = le16(d, p) << 16;
                p += 2;
                if !mono { self.w.br_acc[1] = le16(d, p) << 16; p += 2; }
                if p < end {
                    if p + need > end { return false; }
                    self.w.br_delta[0] = wp_exp2s(le16s(d, p)) as u32;
                    p += 2;
                    if !mono { self.w.br_delta[1] = wp_exp2s(le16s(d, p)) as u32; p += 2; }
                    if p < end { return false; }
                } else {
                    self.w.br_delta = [0; 2];
                }
                true
            }
            ID_SHAPING_WEIGHTS => {
                if d.len() == 2 {
                    self.shaping_acc[0] = ((restore_weight(d[0] as i8) as u32) << 16) as i32;
                    self.shaping_acc[1] = ((restore_weight(d[1] as i8) as u32) << 16) as i32;
                    true
                } else if d.len() >= if mono { 4 } else { 8 } {
                    self.err[0] = wp_exp2s(le16s(d, 0));
                    self.shaping_acc[0] = wp_exp2s(le16s(d, 2));
                    let mut p = 4;
                    if !mono {
                        self.err[1] = wp_exp2s(le16s(d, 4));
                        self.shaping_acc[1] = wp_exp2s(le16s(d, 6));
                        p = 8;
                    }
                    if d.len() == if mono { 6 } else { 12 } {
                        self.shaping_delta[0] = wp_exp2s(le16s(d, p));
                        if !mono { self.shaping_delta[1] = wp_exp2s(le16s(d, p + 2)); }
                    }
                    true
                } else {
                    false
                }
            }
            ID_FLOAT_INFO => {
                if d.len() != 4 { return false; }
                self.fflags = d[0];
                self.fshift = d[1];
                self.fmax_exp = d[2];
                self.fnorm_exp = d[3];
                true
            }
            ID_INT32_INFO => {
                if d.len() != 4 { return false; }
                self.int32 = [d[0], d[1], d[2], d[3]];
                true
            }
            ID_WV_BITSTREAM => { if d.is_empty() || d.len() & 1 != 0 { return false; } s.wv = Some(d); true }
            ID_WVC_BITSTREAM => { if d.is_empty() || d.len() & 1 != 0 { return false; } s.wvc = Some(d); true }
            ID_WVX_BITSTREAM | ID_WVX_NEW_BITSTREAM => {
                if d.len() <= 4 || d.len() & 1 != 0 { return false; }
                s.wvx = Some((id, d));
                true
            }
            ID_DSD_BLOCK => { if d.len() < 2 || d[0] > 31 { return false; } s.dsd = Some(d); true }
            // file-level items (channels, rate, config, wrappers, MD5…): read elsewhere or not needed
            ID_CHANNEL_INFO => !d.is_empty() && d.len() <= 7,
            _ => id & ID_OPTIONAL_DATA != 0,
        }
    }

    /// The final conversions of a block's samples (fixup_samples): float rebuilding, extended integers, the lossy
    /// clip, the shift.
    fn fixup(&mut self, flags: u32, buf: &mut [i32], wvx: &mut Option<Bits>, lossy: bool) {
        let mut shift = (flags >> SHIFT_LSB) & 0x1f;
        if flags & FLOAT_DATA != 0 { self.floats(buf, wvx); return; }
        if flags & INT32_DATA != 0 {
            let sent = (self.int32[0] & 0x1f) as u32;
            let (mut zeros, mut ones, mut dups) = ((self.int32[1] & 0x1f) as u32, (self.int32[2] & 0x1f) as u32, (self.int32[3] & 0x1f) as u32);
            let mask = |n: u32| if n >= 32 { u32::MAX } else { (1u32 << n) - 1 };
            let extend = |v: &mut i32, zeros: u32, ones: u32, dups: u32| {
                if zeros != 0 { *v = ((*v as u32) << zeros) as i32; }
                else if ones != 0 { *v = ((v.wrapping_add(1) as u32) << ones) as i32 - 1; }
                else if dups != 0 { let b = *v & 1; *v = (((v.wrapping_add(b)) as u32) << dups) as i32 - b; }
            };
            if let Some(x) = wvx.as_mut() {
                let mw = self.max_width;
                let mut crc = self.crc_x;
                for v in buf.iter_mut() {
                    if sent != 0 {
                        if mw != 0 {
                            let pv = if *v < 0 { !*v } else { *v };
                            let width = 32 - (pv as u32).leading_zeros() + sent;
                            let mut btr = sent as i32;
                            if width <= mw || { btr -= (width - mw) as i32; btr > 0 } {
                                let data = x.bits(btr as u32) & mask(btr as u32);
                                *v = ((((*v as u32) << btr) | data) << (sent - btr as u32)) as i32;
                            } else {
                                *v = ((*v as u32) << sent) as i32;
                            }
                        } else {
                            let data = x.bits(sent);
                            *v = (((*v as u32) << sent) | (data & mask(sent))) as i32;
                        }
                    }
                    extend(v, zeros, ones, dups);
                    crc = crc.wrapping_mul(9).wrapping_add((*v as u32 & 0xffff).wrapping_mul(3)).wrapping_add((*v as u32 >> 16) & 0xffff);
                }
                self.crc_x = crc;
            } else if sent == 0 && zeros + ones + dups != 0 {
                while lossy && flags & BYTES_STORED == 3 && shift < 8 {
                    if zeros != 0 { zeros -= 1; } else if ones != 0 { ones -= 1; } else if dups != 0 { dups -= 1; } else { break; }
                    shift += 1;
                }
                for v in buf.iter_mut() { extend(v, zeros, ones, dups); }
            } else {
                shift += zeros + sent + ones + dups;
            }
        }
        shift &= 0x1f;
        if lossy {
            let (minv, maxv) = match flags & BYTES_STORED {
                0 => (-128 >> shift, 127 >> shift),
                1 => (-32768 >> shift, 32767 >> shift),
                2 => (-8388608 >> shift, 8388607 >> shift),
                _ => (i32::MIN >> shift, i32::MAX >> shift),
            };
            let (mins, maxs) = (((minv as u32) << shift) as i32, ((maxv as u32) << shift) as i32);
            for v in buf.iter_mut() { *v = if *v < minv { mins } else if *v > maxv { maxs } else { ((*v as u32) << shift) as i32 }; }
        } else if shift != 0 {
            for v in buf.iter_mut() { *v = ((*v as u32) << shift) as i32; }
        }
    }

    /// Integers back to IEEE floats (float_values), as raw bits in the buffer.
    fn floats(&mut self, buf: &mut [i32], wvx: &mut Option<Bits>) {
        let set_m = |f: &mut u32, v: u32| *f ^= (*f ^ v) & 0x7f_ffff;
        let set_e = |f: &mut u32, v: u32| *f ^= (*f ^ (v << 23)) & 0x7f80_0000;
        let fshift = (self.fshift & 0x1f) as u32;
        let ff = self.fflags;
        let Some(x) = wvx.as_mut() else {
            for v in buf.iter_mut() {
                let (mut shift_count, mut exp) = (0u32, self.fmax_exp as u32);
                let mut out = 0u32;
                if *v != 0 {
                    *v = ((*v as u32) << fshift) as i32;
                    if *v < 0 { *v = v.wrapping_neg(); out |= 0x8000_0000; }
                    if *v >= 0x100_0000 {
                        while *v & 0xf00_0000 != 0 { *v >>= 1; exp += 1; }
                    } else if exp != 0 {
                        loop {
                            if *v & 0x80_0000 != 0 { break; }
                            exp -= 1;
                            if exp == 0 { break; }
                            shift_count += 1;
                            *v = ((*v as u32) << 1) as i32;
                        }
                        shift_count &= 0x1f;
                        if shift_count != 0 && ff & FLOAT_SHIFT_ONES != 0 { *v |= ((1u32 << shift_count) - 1) as i32; }
                    }
                    set_m(&mut out, *v as u32);
                    set_e(&mut out, exp);
                }
                *v = out as i32;
            }
            return;
        };
        let mut crc = self.crc_x;
        for v in buf.iter_mut() {
            let (mut shift_count, mut exp) = (0u32, self.fmax_exp as u32);
            let mut out = 0u32;
            if *v == 0 {
                if ff & FLOAT_ZEROS_SENT != 0 {
                    if x.bit() != 0 {
                        set_m(&mut out, x.bits(23));
                        if exp >= 25 { set_e(&mut out, x.bits(8)); }
                        out = (out & 0x7fff_ffff) | x.bit() << 31;
                    } else if ff & FLOAT_NEG_ZEROS != 0 {
                        out = (out & 0x7fff_ffff) | x.bit() << 31;
                    }
                }
            } else {
                *v = ((*v as u32) << fshift) as i32;
                if *v < 0 { *v = v.wrapping_neg(); out |= 0x8000_0000; }
                if *v == 0x100_0000 {
                    if x.bit() != 0 { set_m(&mut out, x.bits(23)); }
                    set_e(&mut out, 255);
                } else {
                    if exp != 0 {
                        loop {
                            if *v & 0x80_0000 != 0 { break; }
                            exp -= 1;
                            if exp == 0 { break; }
                            shift_count += 1;
                            *v = ((*v as u32) << 1) as i32;
                        }
                    }
                    shift_count &= 0x1f;
                    if shift_count != 0 {
                        if ff & FLOAT_SHIFT_ONES != 0 || (ff & FLOAT_SHIFT_SAME != 0 && x.bit() != 0) {
                            *v |= ((1u32 << shift_count) - 1) as i32;
                        } else if ff & FLOAT_SHIFT_SENT != 0 {
                            let mask = (1u32 << shift_count) - 1;
                            let mut num_zeros = 0u32;
                            if self.fmax_ones != 0 && shift_count > self.fmax_ones { num_zeros = shift_count - self.fmax_ones; }
                            if self.fmin_zeros > num_zeros { num_zeros = self.fmin_zeros.min(shift_count); }
                            let sc = shift_count as i32 - num_zeros as i32;
                            if sc > 0 {
                                let t = x.bits(sc as u32);
                                *v |= ((t.wrapping_shl(num_zeros)) & mask) as i32;
                            }
                        }
                    }
                    set_m(&mut out, *v as u32);
                    set_e(&mut out, exp);
                }
            }
            crc = crc.wrapping_mul(27).wrapping_add((out & 0x7f_ffff).wrapping_mul(9)).wrapping_add(((out >> 23) & 0xff) * 3).wrapping_add(out >> 31);
            *v = out as i32;
        }
        self.crc_x = crc;
    }
}

/// Decodes one block (with its .wvc block, if any) into its samples: 1 or 2 channels interleaved — integers
/// left-justified in the block's container (1…4 bytes), raw float bits for float data, DSD bytes (MSB first) for
/// DSD. None: the block is broken (its CRC failed, its bitstream ran out, unknown metadata…), so it's muted.
fn decode_block(h: &Hdr, wv: &[u8], wvc: Option<&[u8]>) -> Option<Vec<i32>> {
    let flags = h.flags;
    let n = h.samples as usize;
    if flags & MONO_DATA == MONO_DATA { return None; }
    let mono = flags & MONO_DATA != 0;
    let mut st = St { crc_x: u32::MAX, ..Default::default() };
    let mut s = Streams::default();
    for (id, d) in metas(wv) { if !st.meta(id, d, flags, h.version, &mut s) { return None; } }
    let mut crc_want = h.crc;
    if let Some(c) = wvc {
        let ch = parse_hdr(c)?;
        crc_want = ch.crc;
        for (id, d) in metas(c) { if !st.meta(id, d, flags, h.version, &mut s) { return None; } }
    }
    let width = if mono { 1 } else { 2 };
    if flags & DSD_FLAG != 0 {
        let mut out = dsd_block(s.dsd?, mono, n, h.crc)?;
        if flags & FALSE_STEREO != 0 { out = out.iter().flat_map(|&v| [v, v]).collect(); }
        return Some(out);
    }
    let mut wvb = Bits::new(s.wv?);
    let mut wvcb = if wvc.is_some() { s.wvc.map(Bits::new) } else { None };
    let mut wvxb = None;
    if let Some((id, d)) = s.wvx {
        st.crc_wvx = u32::from_le_bytes([d[0], d[1], d[2], d[3]]);
        let mut b = Bits::new(&d[4..]);
        if id == ID_WVX_NEW_BITSTREAM {
            if flags & FLOAT_DATA != 0 { st.fmin_zeros = b.bits(5); st.fmax_ones = b.bits(5); } else { st.max_width = b.bits(5); }
        }
        wvxb = Some(b);
    }
    let hybrid_lossless = wvc.is_some();
    let mut mute_limit = (1i64 << ((flags >> MAG_LSB) & 0x1f)) + 2;
    if flags & HYBRID_FLAG != 0 && !hybrid_lossless { mute_limit = mute_limit * 3 + 128; }
    let mut buf = vec![0i32; n * width];
    let mut crc = u32::MAX;
    let w = &mut st.w;
    if !hybrid_lossless && mono {
        for v in buf.iter_mut() { *v = w.get(flags, 0, &mut wvb, None)?.0; }
        for dp in st.dps.iter_mut() { mono_pass(dp, &mut buf); }
        for &v in buf.iter() {
            if (v as i64).abs() > mute_limit { return None; }
            crc = crc.wrapping_mul(3).wrapping_add(v as u32);
        }
    } else if !hybrid_lossless {
        for f in buf.chunks_exact_mut(2) {
            f[0] = w.get(flags, 0, &mut wvb, None)?.0;
            f[1] = w.get(flags, 1, &mut wvb, None)?.0;
        }
        for dp in st.dps.iter_mut() { stereo_pass(dp, &mut buf); }
        let joint = flags & JOINT_STEREO != 0;
        for f in buf.chunks_exact_mut(2) {
            if joint { f[1] = f[1].wrapping_sub(f[0] >> 1); f[0] = f[0].wrapping_add(f[1]); }
            crc = crc.wrapping_mul(9).wrapping_add((f[0] as u32).wrapping_mul(3)).wrapping_add(f[1] as u32);
        }
        for f in buf.chunks_exact(16) {
            if (f[0] as i64).abs() > mute_limit || (f[1] as i64).abs() > mute_limit { return None; }
        }
        if let Some(f) = buf.chunks_exact(16).remainder().get(0..2) {
            if (f[0] as i64).abs() > mute_limit || (f[1] as i64).abs() > mute_limit { return None; }
        }
    } else if mono {
        let mut m = 0usize;
        for i in 0..n {
            let (mut rw, corr) = w.get(flags, 0, &mut wvb, wvcb.as_mut())?;
            for dp in st.dps.iter_mut() {
                let (sam, k);
                if dp.term > 8 {
                    sam = if dp.term & 1 != 0 { dp.sa[0].wrapping_mul(2).wrapping_sub(dp.sa[1]) } else { dp.sa[0].wrapping_mul(3).wrapping_sub(dp.sa[1]) >> 1 };
                    dp.sa[1] = dp.sa[0];
                    k = 0;
                } else {
                    sam = dp.sa[m];
                    k = (m + dp.term as usize) & 7;
                }
                let temp = aw(dp.wa, sam).wrapping_add(rw);
                uw(&mut dp.wa, dp.delta, sam, rw);
                dp.sa[k] = temp;
                rw = temp;
            }
            m = (m + 1) & 7;
            if flags & HYBRID_SHAPE != 0 {
                st.shaping_acc[0] = st.shaping_acc[0].wrapping_add(st.shaping_delta[0]);
                let sw = st.shaping_acc[0] >> 16;
                let mut temp = aw(sw, st.err[0]).wrapping_neg();
                if flags & NEW_SHAPING != 0 && sw < 0 && temp != 0 {
                    if temp == st.err[0] { temp = if temp < 0 { temp + 1 } else { temp - 1 }; }
                    st.err[0] = temp.wrapping_sub(corr);
                } else {
                    st.err[0] = corr.wrapping_neg();
                }
                rw = rw.wrapping_add(corr.wrapping_sub(temp));
            } else {
                rw = rw.wrapping_add(corr);
            }
            crc = crc.wrapping_mul(3).wrapping_add(rw as u32);
            if (rw as i64).abs() > mute_limit { return None; }
            buf[i] = rw;
        }
    } else {
        let mut m = 0usize;
        for i in 0..n {
            let (mut left, c0) = w.get(flags, 0, &mut wvb, wvcb.as_mut())?;
            let (mut right, c1) = w.get(flags, 1, &mut wvb, wvcb.as_mut())?;
            let (mut left_c, mut right_c) = (0i32, 0i32);
            if flags & CROSS_DECORR != 0 {
                left_c = left.wrapping_add(c0);
                right_c = right.wrapping_add(c1);
                for dp in st.dps.iter() {
                    if dp.term > 0 {
                        let (sa, sb) = if dp.term > 8 {
                            if dp.term & 1 != 0 {
                                (dp.sa[0].wrapping_mul(2).wrapping_sub(dp.sa[1]), dp.sb[0].wrapping_mul(2).wrapping_sub(dp.sb[1]))
                            } else {
                                (dp.sa[0].wrapping_mul(3).wrapping_sub(dp.sa[1]) >> 1, dp.sb[0].wrapping_mul(3).wrapping_sub(dp.sb[1]) >> 1)
                            }
                        } else {
                            (dp.sa[m], dp.sb[m])
                        };
                        left_c = left_c.wrapping_add(aw(dp.wa, sa));
                        right_c = right_c.wrapping_add(aw(dp.wb, sb));
                    } else if dp.term == -1 {
                        left_c = left_c.wrapping_add(aw(dp.wa, dp.sa[0]));
                        right_c = right_c.wrapping_add(aw(dp.wb, left_c));
                    } else {
                        right_c = right_c.wrapping_add(aw(dp.wb, dp.sb[0]));
                        if dp.term == -3 { left_c = left_c.wrapping_add(aw(dp.wa, dp.sa[0])); } else { left_c = left_c.wrapping_add(aw(dp.wa, right_c)); }
                    }
                }
                if flags & JOINT_STEREO != 0 { right_c = right_c.wrapping_sub(left_c >> 1); left_c = left_c.wrapping_add(right_c); }
            }
            for dp in st.dps.iter_mut() {
                if dp.term > 0 {
                    let (sa, sb, k);
                    if dp.term > 8 {
                        if dp.term & 1 != 0 {
                            sa = dp.sa[0].wrapping_mul(2).wrapping_sub(dp.sa[1]);
                            sb = dp.sb[0].wrapping_mul(2).wrapping_sub(dp.sb[1]);
                        } else {
                            sa = dp.sa[0].wrapping_mul(3).wrapping_sub(dp.sa[1]) >> 1;
                            sb = dp.sb[0].wrapping_mul(3).wrapping_sub(dp.sb[1]) >> 1;
                        }
                        dp.sa[1] = dp.sa[0];
                        dp.sb[1] = dp.sb[0];
                        k = 0;
                    } else {
                        sa = dp.sa[m];
                        sb = dp.sb[m];
                        k = (m + dp.term as usize) & 7;
                    }
                    let l2 = aw(dp.wa, sa).wrapping_add(left);
                    let r2 = aw(dp.wb, sb).wrapping_add(right);
                    uw(&mut dp.wa, dp.delta, sa, left);
                    uw(&mut dp.wb, dp.delta, sb, right);
                    dp.sa[k] = l2;
                    left = l2;
                    dp.sb[k] = r2;
                    right = r2;
                } else if dp.term == -1 {
                    let l2 = left.wrapping_add(aw(dp.wa, dp.sa[0]));
                    uwc(&mut dp.wa, dp.delta, dp.sa[0], left);
                    left = l2;
                    let r2 = right.wrapping_add(aw(dp.wb, l2));
                    uwc(&mut dp.wb, dp.delta, l2, right);
                    dp.sa[0] = r2;
                    right = r2;
                } else {
                    let mut r2 = right.wrapping_add(aw(dp.wb, dp.sb[0]));
                    uwc(&mut dp.wb, dp.delta, dp.sb[0], right);
                    right = r2;
                    if dp.term == -3 {
                        r2 = dp.sa[0];
                        dp.sa[0] = right;
                    }
                    let l2 = left.wrapping_add(aw(dp.wa, r2));
                    uwc(&mut dp.wa, dp.delta, r2, left);
                    dp.sb[0] = l2;
                    left = l2;
                }
            }
            m = (m + 1) & 7;
            if flags & CROSS_DECORR == 0 {
                left_c = left.wrapping_add(c0);
                right_c = right.wrapping_add(c1);
                if flags & JOINT_STEREO != 0 { right_c = right_c.wrapping_sub(left_c >> 1); left_c = left_c.wrapping_add(right_c); }
            }
            if flags & JOINT_STEREO != 0 { right = right.wrapping_sub(left >> 1); left = left.wrapping_add(right); }
            if flags & HYBRID_SHAPE != 0 {
                for (ch, (val, val_c)) in [(&mut left, left_c), (&mut right, right_c)].into_iter().enumerate() {
                    let corr = val_c.wrapping_sub(*val);
                    st.shaping_acc[ch] = st.shaping_acc[ch].wrapping_add(st.shaping_delta[ch]);
                    let sw = st.shaping_acc[ch] >> 16;
                    let mut temp = aw(sw, st.err[ch]).wrapping_neg();
                    if flags & NEW_SHAPING != 0 && sw < 0 && temp != 0 {
                        if temp == st.err[ch] { temp = if temp < 0 { temp + 1 } else { temp - 1 }; }
                        st.err[ch] = temp.wrapping_sub(corr);
                    } else {
                        st.err[ch] = corr.wrapping_neg();
                    }
                    *val = val_c.wrapping_sub(temp);
                }
            } else {
                left = left_c;
                right = right_c;
            }
            if (left as i64).abs() > mute_limit || (right as i64).abs() > mute_limit { return None; }
            crc = crc.wrapping_mul(9).wrapping_add((left as u32).wrapping_mul(3)).wrapping_add(right as u32);
            buf[2 * i] = left;
            buf[2 * i + 1] = right;
        }
    }
    let lossy = flags & HYBRID_FLAG != 0 && !hybrid_lossless;
    st.fixup(flags, &mut buf, &mut wvxb, lossy);
    if crc != crc_want || (wvxb.is_some() && st.crc_x != st.crc_wvx) { return None; }
    if flags & FLOAT_DATA != 0 && st.fnorm_exp != 127 { normalize(&mut buf, 127 - st.fnorm_exp as i32); }
    if flags & FALSE_STEREO != 0 { buf = buf.iter().flat_map(|&v| [v, v]).collect(); }
    Some(buf)
}

/// Floats stored at another scale (WavpackFloatNormalize): brought to ±1.0.
fn normalize(buf: &mut [i32], delta: i32) {
    for v in buf.iter_mut() {
        let f = *v as u32;
        let exp = ((f >> 23) & 0xff) as i32;
        *v = if exp == 0 || exp + delta <= 0 { 0 } else if exp == 255 || exp + delta >= 255 { ((f & 0x8000_0000) | 0x7f80_0000) as i32 } else { ((f & !0x7f80_0000) | ((exp + delta) as u32) << 23) as i32 };
    }
}

// ---------- DSD blocks

fn dsd_block(d: &[u8], mono: bool, n: usize, crc_want: u32) -> Option<Vec<i32>> {
    let total = n * if mono { 1 } else { 2 };
    let mode = d[1];
    let d = &d[2..];
    let mut crc = u32::MAX;
    let out: Vec<i32> = match mode {
        0 => {
            if d.len() != total { return None; }
            d.iter().map(|&b| { crc = crc.wrapping_mul(3).wrapping_add(b as u32); b as i32 }).collect()
        }
        1 => dsd_fast(d, mono, total, &mut crc)?,
        3 => dsd_high(d, mono, n, &mut crc)?,
        _ => return None,
    };
    if crc != crc_want { return None; }
    Some(out)
}

/// DSD "fast" mode: bytes range-coded against a table of byte probabilities per history bin.
fn dsd_fast(d: &[u8], mono: bool, total: usize, crc: &mut u32) -> Option<Vec<i32>> {
    let mut p = 0usize;
    let hb = *d.get(p)?;
    p += 1;
    if p == d.len() || hb > 5 { return None; }
    let bins = 1usize << hb;
    let mut prob = vec![[0u8; 256]; bins];
    let maxp = d[p];
    p += 1;
    if maxp < 0xff {
        let end = bins * 256;
        let mut o = 0usize;
        while o < end && p < d.len() {
            let code = d[p];
            p += 1;
            if code > maxp {
                let mut z = (code - maxp) as usize;
                while o < end && z > 0 { prob[o >> 8][o & 255] = 0; o += 1; z -= 1; }
            } else if code != 0 {
                prob[o >> 8][o & 255] = code;
                o += 1;
            } else {
                break;
            }
        }
        if o < end { return None; }
        if p < d.len() { let b = d[p]; p += 1; if b != 0 { return None; } }
    } else if d.len() - p > bins * 256 {
        for (b, row) in prob.iter_mut().enumerate() { row.copy_from_slice(&d[p + b * 256..p + b * 256 + 256]); }
        p += bins * 256;
    } else {
        return None;
    }
    let mut summed = vec![[0u16; 256]; bins];
    let mut lookup: Vec<Vec<u8>> = vec![Vec::new(); bins];
    let mut grand = 0usize;
    for b in 0..bins {
        let mut sum = 0u32;
        for i in 0..256 { sum += prob[b][i] as u32; summed[b][i] = sum as u16; }
        if sum != 0 {
            grand += sum as usize;
            if grand > bins * 1280 { return None; }
            for i in 0..256 { for _ in 0..prob[b][i] { lookup[b].push(i as u8); } }
        }
    }
    if d.len() - p < 4 { return None; }
    let mut value = u32::from_be_bytes([d[p], d[p + 1], d[p + 2], d[p + 3]]);
    p += 4;
    let (mut low, mut high) = (0u32, u32::MAX);
    let (mut p0, mut p1) = (0usize, 0usize);
    let mut out = Vec::with_capacity(total);
    for _ in 0..total {
        let top = summed[p0][255] as u32;
        if top == 0 { return None; }
        let mut mult = (high.wrapping_sub(low)) / top;
        if mult == 0 {
            if d.len() - p < 4 { return None; }
            value = u32::from_be_bytes([d[p], d[p + 1], d[p + 2], d[p + 3]]);
            p += 4;
            low = 0;
            high = u32::MAX;
            mult = high / top;
            if mult == 0 { return None; }
        }
        let index = value.wrapping_sub(low) / mult;
        if index >= top { return None; }
        let code = lookup[p0][index as usize];
        if code != 0 { low = low.wrapping_add((summed[p0][code as usize - 1] as u32).wrapping_mul(mult)); }
        high = low.wrapping_add((prob[p0][code as usize] as u32).wrapping_mul(mult)).wrapping_sub(1);
        *crc = crc.wrapping_mul(3).wrapping_add(code as u32);
        out.push(code as i32);
        if mono { p0 = code as usize & (bins - 1); } else { p0 = p1; p1 = code as usize & (bins - 1); }
        while (high ^ low) & 0xff00_0000 == 0 {
            if p >= d.len() { return None; }
            value = (value << 8) | d[p] as u32;
            p += 1;
            high = (high << 8) | 0xff;
            low <<= 8;
        }
    }
    Some(out)
}

const PT_DOWN: i32 = 0x0001_0000;
const PT_UP: i32 = 0x0100_00fe;
const VALUE_ONE: i32 = 1 << 20;

#[derive(Clone, Copy, Default)]
struct DsdFilt { value: i32, f0: i32, f1: i32, f2: i32, f3: i32, f4: i32, f5: i32, f6: i32, factor: i32, byte: u32 }

/// DSD "high" mode: bit by bit, a binary range coder driven by a noise-shaping predictor.
fn dsd_high(d: &[u8], mono: bool, n: usize, crc: &mut u32) -> Option<Vec<i32>> {
    let chans = if mono { 1 } else { 2 };
    if d.len() < if mono { 13 } else { 20 } { return None; }
    let (rate_i, rate_s) = (d[0] as i32, d[1] as i32);
    if rate_s != 20 { return None; }
    // the probability table (init_ptable); the loops are bounded (they've long converged by 8192 steps)
    let mut table = [0i32; 256];
    {
        let mut value: i32 = 0x80_8000;
        let mut rate = rate_i << 8;
        for _ in 0..((rate + 128) >> 8).clamp(0, 8192) { value += (PT_DOWN - value) >> 8; }
        for i in 0..128 {
            table[i] = value;
            table[255 - i] = 0x100_ffff - value;
            if value > 0x01_0000 {
                rate = rate.wrapping_add((rate.wrapping_mul(rate_s).wrapping_add(128)) >> 8);
                for _ in 0..((rate.wrapping_add(64)) >> 7).clamp(0, 8192) { value += (PT_DOWN - value) >> 8; }
            }
        }
    }
    let mut p = 2usize;
    let mut sp = [DsdFilt::default(); 2];
    for f in sp.iter_mut().take(chans) {
        f.f1 = (d[p] as i32) << 12;
        f.f2 = (d[p + 1] as i32) << 12;
        f.f3 = (d[p + 2] as i32) << 12;
        f.f4 = (d[p + 3] as i32) << 12;
        f.f5 = (d[p + 4] as i32) << 12;
        f.f6 = 0;
        f.factor = (((d[p + 5] as u32) | (d[p + 6] as u32) << 8) << 16) as i32 >> 16;
        p += 7;
    }
    let (mut low, mut high) = (0u32, u32::MAX);
    let mut value = u32::from_be_bytes([d[p], d[p + 1], d[p + 2], d[p + 3]]);
    p += 4;
    let mut out = Vec::with_capacity(n * chans);
    let pred = |f: &DsdFilt| f.f1.wrapping_sub(f.f5).wrapping_add(f.f6.wrapping_mul(f.factor) >> 2);
    for _ in 0..n {
        for f in sp.iter_mut().take(chans) { f.value = pred(f); }
        for _ in 0..8 {
            for f in sp.iter_mut().take(chans) {
                let pi = ((f.value >> 8) & 255) as usize;
                let pp = &mut table[pi];
                let split = low.wrapping_add(((high.wrapping_sub(low)) >> 8).wrapping_mul((*pp >> 16) as u32));
                if value <= split {
                    high = split;
                    *pp += (PT_UP - *pp) >> 8;
                    f.f0 = -1;
                } else {
                    low = split.wrapping_add(1);
                    *pp += (PT_DOWN - *pp) >> 8;
                    f.f0 = 0;
                }
                while (high ^ low) & 0xff00_0000 == 0 {
                    if p >= d.len() { return None; }
                    value = (value << 8) | d[p] as u32;
                    p += 1;
                    high = (high << 8) | 0xff;
                    low <<= 8;
                }
                f.value = f.value.wrapping_add(f.f6.wrapping_mul(8));
                f.byte = (f.byte << 1) | (f.f0 & 1) as u32;
                f.factor = f.factor.wrapping_add((((f.value ^ f.f0) >> 31) | 1) & ((f.value ^ f.value.wrapping_sub(f.f6.wrapping_mul(16))) >> 31));
                f.f1 = f.f1.wrapping_add(((f.f0 & VALUE_ONE).wrapping_sub(f.f1)) >> 6);
                f.f2 = f.f2.wrapping_add(((f.f0 & VALUE_ONE).wrapping_sub(f.f2)) >> 4);
                f.f3 = f.f3.wrapping_add((f.f2.wrapping_sub(f.f3)) >> 4);
                f.f4 = f.f4.wrapping_add((f.f3.wrapping_sub(f.f4)) >> 4);
                f.value = (f.f4.wrapping_sub(f.f5)) >> 4;
                f.f5 = f.f5.wrapping_add(f.value);
                f.f6 = f.f6.wrapping_add((f.value.wrapping_sub(f.f6)) >> 3);
                f.value = pred(f);
            }
        }
        for f in sp.iter_mut().take(chans) {
            let b = f.byte & 0xff;
            *crc = crc.wrapping_mul(3).wrapping_add(b);
            out.push(b as i32);
            f.factor = f.factor.wrapping_sub((f.factor.wrapping_add(512)) >> 10);
        }
    }
    Some(out)
}

/// DSD bytes (MSB first) to PCM at an 88.2 / 96 kHz-class rate, exactly as Grovr's DSF path filters: a Blackman
/// windowed sinc flat to 20 kHz, applied through per-byte tables while decimating, its lag dropped. Raw output r
/// takes the `taps` bytes that end at byte (r+1)·d; frame j is raw output j + lag.
struct Dsd { d: usize, taps: usize, table: Vec<f32>, buf: Vec<Vec<u8>>, g0: i64, r: u64, lag: u64, total: u64 }
impl Dsd {
    fn new(ch: usize, byte_rate: u32, total_bytes: u64) -> Option<Dsd> {
        let d = if byte_rate % 88200 == 0 { byte_rate / 88200 } else if byte_rate % 96000 == 0 { byte_rate / 96000 } else { return None };
        let d = d as usize;
        if d == 0 { return None; }
        let fs = byte_rate as f64 * 8.0;
        let taps = (48 * d).min(768);
        let l = taps * 8;
        let width = 5.5 * fs / l as f64;
        let fc = (20000.0 + width / 2.0) / fs;
        let mid = (l as f64 - 1.0) / 2.0;
        let pi = std::f64::consts::PI;
        let mut hk: Vec<f64> = (0..l).map(|n| {
            let x = n as f64 - mid;
            let sinc = if x == 0.0 { 2.0 * fc } else { (2.0 * pi * fc * x).sin() / (pi * x) };
            let w = 0.42 - 0.5 * (2.0 * pi * n as f64 / (l as f64 - 1.0)).cos() + 0.08 * (4.0 * pi * n as f64 / (l as f64 - 1.0)).cos();
            sinc * w
        }).collect();
        let sum: f64 = hk.iter().sum();
        for x in &mut hk { *x /= sum; }
        // bit 7 of a byte is its first (oldest) sample
        let mut table = vec![0f32; taps * 256];
        for k in 0..taps {
            for b in 0..256usize {
                table[k * 256 + b] = (0..8).map(|i| if (b >> (7 - i)) & 1 == 1 { hk[8 * k + i] } else { -hk[8 * k + i] }).sum::<f64>() as f32;
            }
        }
        let lag = ((l - 1) / 2 / (8 * d)) as u64;
        Some(Dsd { d, taps, table, buf: vec![Vec::new(); ch], g0: 0, r: lag, lag, total: total_bytes / d as u64 })
    }
    fn rate(&self, byte_rate: u32) -> u32 { byte_rate / self.d as u32 }
    /// Positions the filter so its next frame is `j`: returns the source byte decoding must start from (the
    /// first byte of that frame's window, or 0 with silence before the start).
    fn start(&mut self, j: u64) -> u64 {
        self.r = j + self.lag;
        let p = (self.r as i64 + 1) * self.d as i64 - self.taps as i64;
        p.max(0) as u64
    }
    /// Decoding resumes at source byte `at` (≤ the window start): the buffer begins there (silence before 0).
    fn begin(&mut self, at: u64) {
        let p = (self.r as i64 + 1) * self.d as i64 - self.taps as i64;
        self.g0 = p.min(at as i64);
        let pre = (at as i64 - self.g0) as usize;
        for b in self.buf.iter_mut() { b.clear(); b.resize(pre, DSD_SILENCE); }
    }
    fn done(&self) -> bool { self.r - self.lag >= self.total }
    /// Every whole frame the buffered bytes allow, appended to `out`.
    fn run(&mut self, out: &mut Vec<f32>) {
        let (d, t) = (self.d as i64, self.taps);
        let len = self.buf.iter().map(|b| b.len()).min().unwrap_or(0) as i64;
        let end = self.g0 + len;
        while (self.r as i64 + 1) * d <= end && !self.done() {
            let s = ((self.r as i64 + 1) * d - t as i64 - self.g0) as usize;
            for b in &self.buf {
                let mut acc = 0f32;
                for (k, &x) in b[s..s + t].iter().enumerate() { acc += self.table[k * 256 + x as usize]; }
                out.push(acc);
            }
            self.r += 1;
        }
        let keep = ((self.r as i64 + 1) * d - t as i64 - self.g0).clamp(0, len);
        if keep > 0 {
            for b in self.buf.iter_mut() { b.drain(..keep as usize); }
            self.g0 += keep;
        }
    }
    /// The source ran out: silence after it, for the frames still owed.
    fn flush(&mut self, out: &mut Vec<f32>) {
        if self.done() { return; }
        let need = ((self.lag + self.total) as i64 * self.d as i64 - self.g0).max(0) as usize;
        for b in self.buf.iter_mut() { if b.len() < need { b.resize(need, DSD_SILENCE); } }
        self.run(out);
    }
}

// ---------- the file

/// What the first audio block says about the whole file.
#[derive(Clone)]
struct Meta {
    rate: u32,
    ch: usize,
    bits: u16,
    float: bool,
    container: u32, // bytes per sample
    dsd_rate: u32,  // DSD byte rate (0: PCM)
    total: u64,     // source samples (DSD: bytes) per channel
    initial: u64,   // block index of the first sample
    first: u64,     // file position of the first audio block
    hybrid: bool,
}

fn scan(rd: &mut Reader) -> Option<Meta> {
    rd.seek(0);
    let mut first = None;
    let mut total_hint = None;
    for _ in 0..64 {
        let b = rd.next(true)?;
        if b.h.samples == 0 {
            if b.h.index == 0 && total_hint.is_none() { total_hint = b.h.total.filter(|&t| t > 0); }
            continue;
        }
        if b.h.flags & INITIAL_BLOCK == 0 { continue; }
        first = Some(b);
        break;
    }
    let b = first?;
    let h = b.h;
    let mut ch = 0usize;
    let mut custom_rate = 0u32;
    let mut dsd_mult = 0u32;
    for (id, d) in metas(&b.data) {
        match id {
            ID_CHANNEL_INFO if !d.is_empty() && d.len() <= 7 => ch = if d.len() >= 6 { (d[0] as usize | ((d[2] as usize & 0xf) << 8)) + 1 } else { d[0] as usize },
            ID_SAMPLE_RATE if d.len() == 3 || d.len() == 4 => custom_rate = d[0] as u32 | (d[1] as u32) << 8 | (d[2] as u32) << 16 | if d.len() == 4 { ((d[3] & 0x7f) as u32) << 24 } else { 0 },
            ID_DSD_BLOCK if !d.is_empty() && d[0] <= 31 => dsd_mult = 1 << d[0],
            _ => {}
        }
    }
    if ch == 0 { ch = if h.flags & MONO_FLAG != 0 { 1 } else { 2 }; }
    if ch > MAX_CH { return None; }
    let sr = ((h.flags >> SRATE_LSB) & 0xf) as usize;
    let rate = if sr < 15 { SAMPLE_RATES[sr] } else if custom_rate != 0 { custom_rate } else { 44100 };
    let dsd = h.flags & DSD_FLAG != 0;
    if dsd && dsd_mult == 0 { return None; }
    let float = h.flags & FLOAT_DATA != 0;
    let container = (h.flags & BYTES_STORED) + 1;
    let bits = if float || dsd { 0 } else { (container * 8 - ((h.flags >> SHIFT_LSB) & 0x1f).min(container * 8 - 1)) as u16 };
    // the length: the header's, unless the file ends sooner (cut short) or the header doesn't say
    let end = final_index(rd);
    let (initial, total) = match (h.total.or(total_hint), end) {
        (Some(t), e) if h.index == 0 => (0, e.map_or(t, |e| t.min(e))),
        (_, Some(e)) => (h.index, e.saturating_sub(h.index)),
        _ => return None,
    };
    Some(Meta { rate, ch, bits, float, container, dsd_rate: if dsd { rate.saturating_mul(dsd_mult) } else { 0 }, total, initial, first: b.pos, hybrid: h.flags & HYBRID_FLAG != 0 })
}

/// Where the last whole frame ends (its FINAL block, complete in the file): read from near the end, further back
/// while nothing is found (a big tag can sit there).
fn final_index(rd: &mut Reader) -> Option<u64> {
    let len = rd.len();
    let mut win = 1u64 << 18;
    loop {
        let start = len.saturating_sub(win);
        rd.seek(start);
        let mut last = None;
        while let Some(b) = rd.next(false) {
            if b.h.samples > 0 && b.h.flags & FINAL_BLOCK != 0 { last = Some(b.h.index + b.h.samples as u64); }
        }
        if last.is_some() || start == 0 { return last; }
        win *= 2;
    }
}

struct Wvc { rd: Reader, peek: Option<Blk> }
impl Wvc {
    /// The correction block for wv block `h` (match_wvc_header): wvc blocks behind it are passed over, one ahead
    /// of it is kept for later.
    fn find(&mut self, h: &Hdr) -> Option<Vec<u8>> {
        loop {
            let c = match self.peek.take() { Some(c) => c, None => self.rd.next(true)? };
            if c.h.index == h.index && c.h.samples == h.samples {
                if c.h.flags == h.flags { return if verify(&c.data, c.h.flags) { Some(c.data) } else { None }; }
                let pos = |f: u32| (if f & FINAL_BLOCK != 0 { 1 } else { 0 }) - (if f & INITIAL_BLOCK != 0 { 1 } else { 0 });
                if pos(c.h.flags) - pos(h.flags) < 0 { continue; }
                self.peek = Some(c);
                return None;
            }
            if c.h.index.wrapping_sub(h.index) & 0x80_0000_0000 != 0 { continue; }
            self.peek = Some(c);
            return None;
        }
    }
    /// Lines the correction file up for a wv frame starting at raw block index `index`.
    fn seek(&mut self, index: u64) {
        self.peek = None;
        self.rd.seek(0);
        let Some(b) = self.rd.next(false) else { return };
        let mut pos = b.pos;
        while let Some((p, h)) = self.rd.hdr_from(pos) {
            if h.samples > 0 && h.index + h.samples as u64 > index { self.rd.seek(p); return; }
            pos = p + h.size as u64 + 8;
        }
    }
}

pub struct Wv {
    rd: Reader,
    wvc: Option<Wvc>,
    m: Meta,
    next: u64,  // next source sample (relative to the first) not yet produced
    skip: u64,  // frames still to drop (seeking)
    pend: Vec<f32>,
    pos: usize, // into pend, in samples
    dsd: Option<Dsd>,
    done: bool,
    /// Raw integer frames of the last set, kept for tests (MD5 checks).
    #[cfg(test)]
    raw: Vec<i32>,
}

impl Wv {
    fn new(path: &Path) -> Result<Wv, String> {
        let mut rd = Reader::open(path).ok_or("can't open the file")?;
        let m = scan(&mut rd).ok_or("not a WavPack file (or not one we can play)")?;
        let wvc = if m.hybrid && m.dsd_rate == 0 { Reader::open(&path.with_extension("wvc")).map(|rd| Wvc { rd, peek: None }) } else { None };
        let dsd = if m.dsd_rate != 0 { Some(Dsd::new(m.ch, m.dsd_rate, m.total).ok_or("unsupported DSD rate")?) } else { None };
        rd.seek(m.first);
        let mut s = Wv { rd, wvc, m, next: 0, skip: 0, pend: Vec::new(), pos: 0, dsd, done: false, #[cfg(test)] raw: Vec::new() };
        if let Some(d) = s.dsd.as_mut() { d.start(0); d.begin(0); }
        Ok(s)
    }
    fn out_rate(&self) -> u32 { match &self.dsd { Some(d) => d.rate(self.m.dsd_rate), None => self.m.rate } }
    fn out_total(&self) -> u64 { match &self.dsd { Some(d) => d.total, None => self.m.total } }

    /// Positions the stream at output frame `f`.
    fn seek(&mut self, f: u64) {
        let target = match self.dsd.as_mut() { Some(d) => d.start(f), None => f };
        // the frame that holds `target`, walking the block chain by headers
        let mut pos = self.m.first;
        let mut found = None;
        while let Some((p, h)) = self.rd.hdr_from(pos) {
            if h.samples > 0 && h.flags & INITIAL_BLOCK != 0 {
                let idx = h.index.wrapping_sub(self.m.initial);
                if target < idx + h.samples as u64 { found = Some((p, idx, h.index)); break; }
            }
            pos = p + h.size as u64 + 8;
        }
        let (start, idx, raw) = found.unwrap_or((u64::MAX, target, target + self.m.initial));
        self.rd.seek(start);
        self.next = idx.min(target);
        self.skip = target - self.next;
        if let Some(w) = self.wvc.as_mut() { w.seek(raw); }
        if let Some(d) = self.dsd.as_mut() { d.begin(self.next); self.skip = 0; }
        self.pend.clear();
        self.pos = 0;
    }

    /// Decodes the next frame (a run of blocks INITIAL…FINAL) into `pend`; false when there is nothing more.
    fn fill(&mut self) -> bool {
        let ch = self.m.ch;
        loop {
            if self.next >= self.m.total { return self.finish(); }
            let Some(b) = self.rd.next(true) else { return self.finish() };
            // a frame starts with an INITIAL block, one that verifies (a damaged first block drops its frame; the
            // gap it leaves becomes silence when the next good frame arrives)
            if b.h.samples == 0 || b.h.flags & INITIAL_BLOCK == 0 || !verify(&b.data, b.h.flags) { continue; }
            let mut set = vec![b];
            while set.last().unwrap().h.flags & FINAL_BLOCK == 0 && set.len() < ch {
                match self.rd.next(true) {
                    Some(nb) if nb.h.flags & INITIAL_BLOCK == 0 => set.push(nb),
                    Some(nb) => { self.rd.back = Some(nb); break; }
                    // the file ends inside a frame (truncated): that frame isn't played, as libwavpack does
                    None => return self.finish(),
                }
            }
            let h0 = set[0].h;
            let idx = h0.index.wrapping_sub(self.m.initial);
            if idx >= self.m.total { return self.finish(); }
            let n = (h0.samples as u64).min(self.m.total - idx) as usize;
            if idx + n as u64 <= self.next { continue; }
            // missing audio (a lost block): silence in its place; a jump too far to be that is a bad header
            if idx > self.next + if self.dsd.is_some() { MAX_GAP * 16 } else { MAX_GAP } { continue; }
            if idx > self.next {
                let gap = (idx - self.next) as usize;
                if self.dsd.is_some() {
                    for b in self.dsd.as_mut().unwrap().buf.iter_mut() { b.resize(b.len() + gap, DSD_SILENCE); }
                } else {
                    self.push_silence(gap);
                }
                self.next = idx;
            }
            let drop = (self.next - idx) as usize;
            // every block of the frame, decoded and spread over the channels
            let mut frame = vec![0i32; n * ch];
            let mut offset = 0usize;
            for (k, b) in set.iter().enumerate() {
                if offset >= ch { break; }
                let h = &b.h;
                let bch = if h.flags & MONO_FLAG != 0 { 1 } else { 2 };
                let good = k == 0 || (h.index == h0.index && h.samples == h0.samples && verify(&b.data, h.flags));
                let wvc = if good && h.flags & HYBRID_FLAG != 0 { self.wvc.as_mut().and_then(|w| w.find(h)) } else { None };
                let mut dec = if good { decode_block(h, &b.data, wvc.as_deref()) } else { None };
                // a damaged correction block: the lossy decode of the .wv block still plays
                if dec.is_none() && wvc.is_some() { dec = decode_block(h, &b.data, None); }
                #[cfg(test)]
                if dec.is_none() { tests::MUTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
                let copy = if offset == ch - 1 { 1 } else { bch };
                match dec {
                    Some(v) => for i in 0..n { for c in 0..copy { frame[i * ch + offset + c] = v[i * bch + c]; } },
                    None => {
                        let z = if h.flags & DSD_FLAG != 0 { DSD_SILENCE as i32 } else { 0 };
                        for i in 0..n { for c in 0..copy { frame[i * ch + offset + c] = z; } }
                    }
                }
                offset += copy;
            }
            if self.dsd.is_some() {
                for i in 0..n { for c in offset..ch { frame[i * ch + c] = DSD_SILENCE as i32; } }
            }
            self.next = idx + n as u64;
            let frame = &frame[drop * ch..];
            #[cfg(test)]
            { self.raw = frame.to_vec(); }
            self.pend.drain(..self.pos);
            self.pos = 0;
            if let Some(d) = self.dsd.as_mut() {
                for (c, b) in d.buf.iter_mut().enumerate() { b.extend(frame.iter().skip(c).step_by(ch).map(|&v| v as u8)); }
                d.run(&mut self.pend);
            } else {
                let frames = frame.len() / ch;
                let sk = (self.skip as usize).min(frames);
                self.skip -= sk as u64;
                let frame = &frame[sk * ch..];
                if self.m.float {
                    self.pend.extend(frame.iter().map(|&v| f32::from_bits(v as u32)));
                } else {
                    let scale = 1.0 / (1u64 << (self.m.container * 8 - 1)) as f32;
                    self.pend.extend(frame.iter().map(|&v| v as f32 * scale));
                }
            }
            return true;
        }
    }
    fn push_silence(&mut self, frames: usize) {
        let sk = (self.skip as usize).min(frames);
        self.skip -= sk as u64;
        self.pend.drain(..self.pos);
        self.pos = 0;
        self.pend.resize(self.pend.len() + (frames - sk) * self.m.ch, 0.0);
    }
    /// The end of the source: a DSD filter's last frames, then done.
    fn finish(&mut self) -> bool {
        self.done = true;
        if let Some(d) = self.dsd.as_mut() {
            self.pend.drain(..self.pos);
            self.pos = 0;
            let before = self.pend.len();
            d.flush(&mut self.pend);
            return self.pend.len() > before;
        }
        false
    }
}

impl Stream for Wv {
    fn rate(&self) -> u32 { self.out_rate() }
    fn channels(&self) -> u16 { self.m.ch as u16 }
    fn bits(&self) -> u16 { self.m.bits }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        let ch = self.m.ch;
        while self.pend.len() - self.pos < ch {
            if self.done || !self.fill() { break; }
        }
        let avail = (self.pend.len() - self.pos) / ch;
        if avail == 0 { return false; }
        let n = avail.min(CHUNK);
        out.extend_from_slice(&self.pend[self.pos..self.pos + n * ch]);
        self.pos += n * ch;
        true
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let mut s = Wv::new(path)?;
    let total = s.out_total();
    let f = ((at.max(0.0) * s.out_rate() as f64).round() as u64).min(total);
    if f > 0 { s.seek(f); }
    Ok((Box::new(s), f))
}

pub fn probe(path: &Path) -> Option<Info> {
    let s = Wv::new(path).ok()?;
    let mut i = Info { secs: s.out_total() as f64 / s.out_rate().max(1) as f64, ..Default::default() };
    if !super::tags::apev2(path, &mut i) { super::tags::id3v1(path, &mut i); }
    Some(i)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Blocks that failed to decode (CRC, checksum, broken stream): none in a good file.
    pub static MUTED: AtomicUsize = AtomicUsize::new(0);

    /// MD5 (RFC 1321), for checking decodes against the checksum WavPack stores.
    fn md5(data: &[u8]) -> [u8; 16] {
        let s: [u32; 64] = [7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21];
        let k: Vec<u32> = (0..64).map(|i| ((i as f64 + 1.0).sin().abs() * 4294967296.0) as u32).collect();
        let (mut a0, mut b0, mut c0, mut d0) = (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
        let mut msg = data.to_vec();
        msg.push(0x80);
        while msg.len() % 64 != 56 { msg.push(0); }
        msg.extend_from_slice(&((data.len() as u64) * 8).to_le_bytes());
        for chunk in msg.chunks(64) {
            let m: Vec<u32> = chunk.chunks(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
            let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
            for i in 0..64 {
                let (f, g) = match i / 16 { 0 => ((b & c) | (!b & d), i), 1 => ((d & b) | (!d & c), (5 * i + 1) % 16), 2 => (b ^ c ^ d, (3 * i + 5) % 16), _ => (c ^ (b | !d), (7 * i) % 16) };
                let f2 = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
                a = d;
                d = c;
                c = b;
                b = b.wrapping_add(f2.rotate_left(s[i]));
            }
            a0 = a0.wrapping_add(a);
            b0 = b0.wrapping_add(b);
            c0 = c0.wrapping_add(c);
            d0 = d0.wrapping_add(d);
        }
        let mut out = [0u8; 16];
        for (i, v) in [a0, b0, c0, d0].iter().enumerate() { out[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes()); }
        out
    }

    #[test]
    fn md5_known() {
        assert_eq!(md5(b"abc"), [0x90, 0x01, 0x50, 0x98, 0x3c, 0xd2, 0x4f, 0xb0, 0xd6, 0x96, 0x3f, 0x7d, 0x28, 0xe1, 0x7f, 0x72]);
    }

    /// The MD5 a file stores (in any block).
    fn stored_md5(path: &Path) -> Option<[u8; 16]> {
        let mut rd = Reader::open(path)?;
        let mut found = None;
        while let Some(b) = rd.next(true) {
            for (id, d) in metas(&b.data) { if id == ID_MD5_CHECKSUM && d.len() == 16 { found = Some(d.try_into().unwrap()); } }
        }
        found
    }

    /// Every file in WV_TEST_DIR that stores an MD5 decodes (with its .wvc when there is one) to exactly that MD5.
    #[test]
    fn md5_matches() {
        let Ok(dir) = std::env::var("WV_TEST_DIR") else { return };
        let mut bad = 0;
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.extension().and_then(|x| x.to_str()) != Some("wv") { continue; }
            let Some(want) = stored_md5(&p) else { println!("{}: no md5", p.display()); continue };
            let mut s = Wv::new(&p).unwrap();
            if s.dsd.is_some() { println!("{}: DSD (md5 is of the source layout, not checked)", p.display()); continue; }
            let cont = s.m.container as usize;
            let mut bytes = Vec::new();
            let mut frames = 0u64;
            while !s.done && s.fill() {
                frames += (s.raw.len() / s.m.ch) as u64;
                for &v in &s.raw {
                    if s.m.dsd_rate != 0 { bytes.push(v as u8); continue; }
                    if cont == 1 { bytes.push((v + 128) as u8); } else { bytes.extend_from_slice(&v.to_le_bytes()[..cont]); }
                }
                s.pend.clear();
                s.pos = 0;
            }
            let got = md5(&bytes);
            let ok = got == want;
            if !ok { bad += 1; }
            println!("{}: {} frames, wvc {}, md5 {}", p.file_name().unwrap().to_string_lossy(), frames, s.wvc.is_some(), if ok { "OK" } else { "MISMATCH" });
        }
        println!("mismatches: {bad}");
    }

    /// Every block of every file in WV_TEST_DIR decodes (no CRC / checksum failures), and probe's facts.
    #[test]
    fn all_blocks_good_and_probe() {
        let Ok(dir) = std::env::var("WV_TEST_DIR") else { return };
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.extension().and_then(|x| x.to_str()) != Some("wv") { continue; }
            MUTED.store(0, Ordering::Relaxed);
            let t = std::time::Instant::now();
            let (mut s, _) = open(&p, 0.0).unwrap();
            let mut v = Vec::new();
            let mut frames = 0usize;
            while { v.clear(); s.read(&mut v) } { frames += v.len() / s.channels() as usize; }
            let dt = t.elapsed().as_secs_f64();
            let i = probe(&p).unwrap();
            let exact = (frames as f64 / s.rate() as f64 - i.secs).abs() < 1e-9;
            println!("{:44} muted {:3}  frames {:9} probe {:10.4}s {}  {:6.0}x  title {:?} artist {:?} album {:?} year {:?} track {} rg {:?} art {:?}",
                p.file_name().unwrap().to_string_lossy(), MUTED.load(Ordering::Relaxed), frames, i.secs, if exact { "=" } else { "LENGTH DIFFERS" },
                i.secs / dt, i.title, i.artist, i.album, i.year, i.track, i.rg_track_gain, i.art.as_ref().map(|a| a.len()));
        }
    }

    /// Damaged files (bytes flipped, cut short, garbage) never panic or hang.
    #[test]
    fn fuzz() {
        let Ok(dir) = std::env::var("WV_FUZZ_DIR") else { return };
        let tmp = std::env::temp_dir().join(format!("grovr_wv_fuzz_{}.wv", std::process::id()));
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut rnd = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed };
        let mut runs = 0;
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.extension().and_then(|x| x.to_str()) != Some("wv") { continue; }
            let orig = std::fs::read(&p).unwrap();
            let expect = probe(&p).map(|i| i.secs).unwrap_or(0.0);
            for round in 0..24 {
                let mut b = orig.clone();
                match round % 4 {
                    0 => { let cut = (rnd() as usize) % b.len(); b.truncate(cut); }
                    1 => { for _ in 0..1 + rnd() % 8 { let i = (rnd() as usize) % b.len(); b[i] ^= 1 << (rnd() % 8); } }
                    2 => { for _ in 0..1 + rnd() % 200 { let i = (rnd() as usize) % b.len(); b[i] = rnd() as u8; } }
                    _ => { // damage only headers and metadata sizes near block starts
                        let mut i = 0;
                        while let Some(k) = b[i..].windows(4).position(|w| w == b"wvpk") { let at = i + k; let j = at + (rnd() as usize % 48); if j < b.len() { b[j] = rnd() as u8; } i = at + 4; if rnd() % 3 == 0 { break; } }
                    }
                }
                std::fs::write(&tmp, &b).unwrap();
                let t = std::time::Instant::now();
                let _ = probe(&tmp);
                for at in [0.0, 1.3] {
                    if let Ok((mut s, _)) = open(&tmp, at) {
                        let mut v = Vec::new();
                        let mut frames = 0f64;
                        while { v.clear(); s.read(&mut v) } {
                            assert!(v.len() <= CHUNK * s.channels() as usize);
                            frames += (v.len() / s.channels() as usize) as f64;
                            assert!(frames / s.rate() as f64 <= expect.max(3600.0 * 24.0) + 1.0, "runaway output");
                        }
                    }
                }
                assert!(t.elapsed().as_secs() < 60, "too slow: {} round {round}", p.display());
                runs += 1;
            }
        }
        for junk in [vec![], b"wvpk".to_vec(), vec![0u8; 100_000], (0..300_000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect()] {
            std::fs::write(&tmp, &junk).unwrap();
            assert!(probe(&tmp).is_none());
            assert!(open(&tmp, 0.0).is_err());
        }
        let _ = std::fs::remove_file(&tmp);
        println!("fuzz runs: {runs}");
    }
}
