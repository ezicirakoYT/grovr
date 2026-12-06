//! Shorten (.shn), versions 0–3: Tony Robinson's lossless coder. After "ajkg" and a version byte the whole file is
//! one MSB-first bit stream of Rice codes: a header (file type, channels, block size, LPC order, mean blocks, skip
//! bytes), then commands: per channel and block an audio command (DIFF0–3 fixed predictors, QLPC, ZERO) predicting
//! from the previous samples plus a running mean of the last blocks, and between them BLOCKSIZE, BITSHIFT, VERBATIM
//! (the source WAV/AIFF header, where the sample rate comes from) and QUIT.
//!
//! Seeking: from a checkpoint (this process remembers the decoder's state every 64k frames of each recently
//! decoded file), else from an appended seek table ("SHNAMPSK", stereo/mono files of shorten 3.5+), else from the
//! start, decoding and discarding up to the wanted frame.
use super::{Info, Stream};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const EXTS: &[&str] = &["shn"];

// commands
const FN_DIFF0: u32 = 0;
const FN_DIFF3: u32 = 3;
const FN_QUIT: u32 = 4;
const FN_BLOCKSIZE: u32 = 5;
const FN_BITSHIFT: u32 = 6;
const FN_QLPC: u32 = 7;
const FN_ZERO: u32 = 8;
const FN_VERBATIM: u32 = 9;
// code widths
const FNSIZE: u32 = 2;
const ENERGYSIZE: u32 = 3;
const LPCQSIZE: u32 = 2;
const LPCQUANT: u32 = 5;
const BITSHIFTSIZE: u32 = 2;
const VERBATIM_CKSIZE: u32 = 5;
const VERBATIM_BYTE: u32 = 8;
const NWRAP: usize = 3;
const MAX_BLOCK: usize = 65535;
const MAX_CH: usize = 16;
/// Frames between remembered checkpoints.
const CK_EVERY: u64 = 1 << 16;
/// Frames per read, at most.
const CHUNK: usize = 16384;

// ---------- the bit reader

/// MSB-first bits from the file, through a 64 KiB buffer and a 64-bit cache (left-aligned, `n` bits valid, the rest 0).
struct Bits { f: File, buf: Box<[u8]>, pos: usize, len: usize, end: u64, cache: u64, n: u32 }
impl Bits {
    fn new(mut f: File, at_bit: u64) -> Option<Bits> {
        f.seek(SeekFrom::Start(at_bit / 8)).ok()?;
        let mut b = Bits { f, buf: vec![0u8; 1 << 16].into_boxed_slice(), pos: 0, len: 0, end: at_bit / 8, cache: 0, n: 0 };
        b.bits((at_bit % 8) as u32)?;
        Some(b)
    }
    /// The bit position in the file of the next unread bit.
    fn at(&self) -> u64 { (self.end - (self.len - self.pos) as u64) * 8 - self.n as u64 }
    fn fill(&mut self) {
        self.buf.copy_within(self.pos..self.len, 0);
        self.len -= self.pos;
        self.pos = 0;
        while self.len < self.buf.len() {
            match self.f.read(&mut self.buf[self.len..]) {
                Ok(0) | Err(_) => break,
                Ok(k) => { self.len += k; self.end += k as u64; }
            }
        }
    }
    #[inline]
    fn refill(&mut self) {
        if self.n > 56 { return; }
        if self.len - self.pos < 8 { self.fill(); }
        if self.len - self.pos >= 8 {
            let w = u64::from_be_bytes(self.buf[self.pos..self.pos + 8].try_into().unwrap());
            let bytes = (64 - self.n) / 8;
            self.cache |= w >> self.n;
            self.pos += bytes as usize;
            self.n += bytes * 8;
            if self.n < 64 { self.cache &= !(u64::MAX >> self.n); }
        } else {
            while self.n <= 56 && self.pos < self.len {
                self.cache |= (self.buf[self.pos] as u64) << (56 - self.n);
                self.pos += 1;
                self.n += 8;
            }
        }
    }
    /// The next k bits (k ≤ 32).
    #[inline]
    fn bits(&mut self, k: u32) -> Option<u32> {
        if k == 0 { return Some(0); }
        if self.n < k { self.refill(); if self.n < k { return None; } }
        let v = (self.cache >> (64 - k)) as u32;
        self.cache <<= k;
        self.n -= k;
        Some(v)
    }
    /// A Rice code: zeros ended by a one (the high part), then k low bits (k ≤ 32).
    #[inline]
    fn rice(&mut self, k: u32) -> Option<u32> {
        if self.n < 40 { self.refill(); }
        let lz = self.cache.leading_zeros();
        if lz + 1 + k <= self.n {
            // the common case: the whole code is in the cache
            self.cache <<= lz;
            self.cache <<= 1;
            let low = if k == 0 { 0 } else { (self.cache >> (64 - k)) as u32 };
            self.cache <<= k;
            self.n -= lz + 1 + k;
            return Some(((lz as u64) << k | low as u64) as u32);
        }
        let mut q = 0u64;
        loop {
            if self.n == 0 { self.refill(); if self.n == 0 { return None; } }
            let lz = self.cache.leading_zeros();
            if lz < self.n {
                self.cache <<= lz;
                self.cache <<= 1;
                self.n -= lz + 1;
                q += lz as u64;
                break;
            }
            q += self.n as u64;
            self.cache = 0;
            self.n = 0;
            if q > 1 << 32 { return None; }
        }
        let low = self.bits(k)?;
        Some((q << k | low as u64) as u32)
    }
    /// A signed Rice code: k+1 low bits, the sign in the lowest.
    #[inline]
    fn srice(&mut self, k: u32) -> Option<i32> {
        let u = self.rice(k + 1)?;
        Some((u >> 1) as i32 ^ -((u & 1) as i32))
    }
}

// ---------- the decoder

/// The decoder's state at a block boundary.
#[derive(Clone)]
struct Ck { frame: u64, bit: u64, bs: u32, shift: u32, wrap: Vec<i32>, means: Vec<i32> }

/// What the bit stream's header and the embedded WAV/AIFF header say.
#[derive(Clone)]
struct Head { version: u8, ftype: u32, ch: usize, bs: usize, nmean: usize, nwrap: usize, rate: u32, frames: Option<u64>, body: u64 }

struct Dec {
    b: Bits,
    h: Head,
    bs: usize,
    shift: u32,
    /// per channel: nwrap samples of history, then the block
    buf: Vec<Vec<i32>>,
    /// per channel: the means of the last blocks (at least one)
    means: Vec<Vec<i32>>,
    coefs: Vec<i32>,
    /// frames decoded so far
    frame: u64,
    done: bool,
    cks: Arc<Mutex<Vec<Ck>>>,
    next_ck: u64,
}

fn uint(b: &mut Bits, version: u8, k: u32) -> Option<u32> {
    let k = if version != 0 { let k = b.rice(2)?; if k > 31 { return None; } k } else { k };
    b.rice(k)
}

/// Bits per sample, and the value a sample's mean starts at, of a Shorten file type (None: not linear PCM).
fn ftype_info(t: u32) -> Option<(u16, i32)> {
    match t {
        1 => Some((8, 0)),       // signed 8
        2 => Some((8, 0x80)),    // unsigned 8
        3 | 5 => Some((16, 0)),  // signed 16, big / little endian
        4 | 6 => Some((16, 0x8000)), // unsigned 16
        _ => None,
    }
}

fn le16(b: &[u8], o: usize) -> u32 { u16::from_le_bytes([b[o], b[o + 1]]) as u32 }
fn le32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }
fn be32(b: &[u8], o: usize) -> u32 { u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }

/// The sample rate and length in frames a WAV or AIFF header gives.
fn pcm_header(h: &[u8], frame_bytes: u64) -> Option<(u32, Option<u64>)> {
    if h.len() < 12 { return None; }
    let (mut rate, mut frames) = (None, None);
    if &h[0..4] == b"RIFF" && &h[8..12] == b"WAVE" {
        let mut p = 12usize;
        while p + 8 <= h.len() {
            let sz = le32(h, p + 4) as usize;
            let body = p + 8;
            match &h[p..p + 4] {
                b"fmt " if body + 16 <= h.len() => rate = Some(le32(h, body + 4)),
                b"data" => {
                    if sz != 0 && sz != u32::MAX as usize && frame_bytes > 0 { frames = Some(sz as u64 / frame_bytes); }
                    break;
                }
                _ => {}
            }
            p = body.saturating_add(sz).saturating_add(sz & 1);
        }
    } else if &h[0..4] == b"FORM" && (&h[8..12] == b"AIFF" || &h[8..12] == b"AIFC") {
        let mut p = 12usize;
        while p + 8 <= h.len() {
            let sz = be32(h, p + 4) as usize;
            let body = p + 8;
            if &h[p..p + 4] == b"COMM" && body + 18 <= h.len() {
                frames = Some(be32(h, body + 2) as u64);
                let e = (u16::from_be_bytes([h[body + 8], h[body + 9]]) & 0x7fff) as i32;
                let m = u64::from_be_bytes(h[body + 10..body + 18].try_into().unwrap());
                rate = Some((m as f64 * 2f64.powi(e - 16383 - 63)).round() as u32);
                break;
            }
            p = body.saturating_add(sz).saturating_add(sz & 1);
        }
    } else {
        return None;
    }
    Some((rate?, frames))
}

/// Where the Shorten data starts: after an ID3v2 tag, if one leads the file.
fn data_start(f: &mut File) -> Option<u64> {
    let mut h = [0u8; 10];
    f.seek(SeekFrom::Start(0)).ok()?;
    f.read_exact(&mut h).ok()?;
    if &h[0..3] == b"ID3" {
        let sz = h[6..10].iter().fold(0u64, |a, &c| a << 7 | (c & 0x7f) as u64);
        return Some(10 + sz + if h[5] & 0x10 != 0 { 10 } else { 0 });
    }
    Some(0)
}

/// Opens the file and reads its headers; the bit reader is left at the first command after the WAV/AIFF header.
fn read_head(path: &Path) -> Result<(Bits, Head), String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let start = data_start(&mut f).ok_or("not a Shorten file")?;
    let mut m = [0u8; 5];
    f.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
    f.read_exact(&mut m).map_err(|_| "not a Shorten file")?;
    if &m[0..4] != b"ajkg" { return Err("not a Shorten file".into()); }
    let version = m[4];
    if version > 3 { return Err(format!("unsupported Shorten version {version}")); }
    let mut b = Bits::new(f, (start + 5) * 8).ok_or("truncated Shorten header")?;
    let bad = || "bad Shorten header".to_string();
    let ftype = uint(&mut b, version, 4).ok_or_else(bad)?;
    let ch = uint(&mut b, version, 0).ok_or_else(bad)? as usize;
    if ch == 0 || ch > MAX_CH { return Err(format!("unsupported channel count {ch}")); }
    let (mut bs, mut nmean, mut maxnlpc) = (256usize, 0usize, 0usize);
    if version > 0 {
        bs = uint(&mut b, version, 8).ok_or_else(bad)? as usize;
        maxnlpc = uint(&mut b, version, 2).ok_or_else(bad)? as usize;
        nmean = uint(&mut b, version, 0).ok_or_else(bad)? as usize;
        let skip = uint(&mut b, version, 1).ok_or_else(bad)?;
        if bs == 0 || bs > MAX_BLOCK || maxnlpc > 1024 || nmean > 32768 || skip > 1 << 20 { return Err(bad()); }
        for _ in 0..skip { b.bits(8).ok_or_else(bad)?; }
    }
    let (bits, _) = ftype_info(ftype).ok_or_else(|| format!("unsupported Shorten sample type {ftype}"))?;
    // the source file's header, kept verbatim
    if b.rice(FNSIZE) != Some(FN_VERBATIM) { return Err("Shorten file without a WAV/AIFF header".into()); }
    let len = b.rice(VERBATIM_CKSIZE).ok_or_else(bad)? as usize;
    if len > 1 << 16 { return Err(bad()); }
    let mut hdr = Vec::with_capacity(len);
    for _ in 0..len { hdr.push(b.rice(VERBATIM_BYTE).ok_or_else(bad)? as u8); }
    let (rate, frames) = pcm_header(&hdr, ch as u64 * (bits / 8) as u64).ok_or("Shorten file without a WAV/AIFF header")?;
    if rate == 0 || rate > 1_536_000 { return Err(format!("bad sample rate {rate}")); }
    let body = b.at();
    Ok((b, Head { version, ftype, ch, bs, nmean, nwrap: NWRAP.max(maxnlpc), rate, frames, body }))
}

impl Dec {
    fn new(b: Bits, h: Head, cks: Arc<Mutex<Vec<Ck>>>) -> Dec {
        let (_, mean0) = ftype_info(h.ftype).unwrap_or((16, 0));
        let size = h.nwrap + h.bs.max(1);
        Dec {
            b, bs: h.bs, shift: 0,
            buf: vec![vec![0; size]; h.ch],
            means: vec![vec![mean0; h.nmean.max(1)]; h.ch],
            coefs: vec![0; h.nwrap],
            frame: 0, done: false, cks, next_ck: CK_EVERY,
            h,
        }
    }

    fn state(&self) -> Ck {
        let nw = self.h.nwrap;
        Ck {
            frame: self.frame, bit: self.b.at(), bs: self.bs as u32, shift: self.shift,
            wrap: self.buf.iter().flat_map(|c| c[..nw].iter().copied()).collect(),
            means: self.means.iter().flat_map(|c| c.iter().copied()).collect(),
        }
    }

    fn restore(&mut self, c: &Ck) -> bool {
        let Ok(f) = self.b.f.try_clone() else { return false };
        let Some(b) = Bits::new(f, c.bit) else { return false };
        let (nw, nm) = (self.h.nwrap, self.h.nmean.max(1));
        if c.wrap.len() != nw * self.h.ch || c.means.len() != nm * self.h.ch || c.bs == 0 || c.bs as usize > MAX_BLOCK { return false; }
        self.b = b;
        self.bs = c.bs as usize;
        self.shift = c.shift;
        for ch in 0..self.h.ch {
            if self.buf[ch].len() < nw + self.bs { self.buf[ch].resize(nw + self.bs, 0); }
            self.buf[ch][..nw].copy_from_slice(&c.wrap[ch * nw..(ch + 1) * nw]);
            self.means[ch].copy_from_slice(&c.means[ch * nm..(ch + 1) * nm]);
        }
        self.frame = c.frame;
        self.next_ck = (c.frame / CK_EVERY + 1) * CK_EVERY;
        true
    }

    /// Decodes the next block of every channel (into `buf`): true when there is one.
    fn block(&mut self) -> bool {
        if self.done { return false; }
        let ok = self.block_inner();
        if ok != Some(true) { self.done = true; return false; }
        self.frame += self.bs as u64;
        if self.frame >= self.next_ck {
            self.next_ck = (self.frame / CK_EVERY + 1) * CK_EVERY;
            let st = self.state();
            if let Ok(mut v) = self.cks.lock() {
                if v.last().map_or(true, |l| l.frame < st.frame) { v.push(st); }
            }
        }
        true
    }

    fn block_inner(&mut self) -> Option<bool> {
        let (version, nw, nmean) = (self.h.version, self.h.nwrap, self.h.nmean);
        let mut c = 0;
        while c < self.h.ch {
            let cmd = self.b.rice(FNSIZE)?;
            match cmd {
                FN_QUIT => return Some(false),
                FN_VERBATIM => {
                    let len = self.b.rice(VERBATIM_CKSIZE)?;
                    for _ in 0..len { self.b.rice(VERBATIM_BYTE)?; }
                }
                FN_BITSHIFT => {
                    let s = self.b.rice(BITSHIFTSIZE)?;
                    if s > 32 { return None; }
                    self.shift = s;
                }
                FN_BLOCKSIZE => {
                    let log2 = usize::BITS - 1 - self.bs.leading_zeros();
                    let bs = uint(&mut self.b, version, log2)? as usize;
                    if bs == 0 || bs > MAX_BLOCK { return None; }
                    self.bs = bs;
                    for v in &mut self.buf { if v.len() < nw + bs { v.resize(nw + bs, 0); } }
                }
                FN_DIFF0..=FN_DIFF3 | FN_QLPC | FN_ZERO => {
                    let bs = self.bs;
                    let k = if cmd != FN_ZERO {
                        let mut k = self.b.rice(ENERGYSIZE)?;
                        if version == 0 { k = k.wrapping_sub(1); }
                        if k > 30 { return None; }
                        k
                    } else { 0 };
                    // the offset: the mean of the last blocks
                    let m = &self.means[c];
                    let coffset = if nmean == 0 { m[0] } else {
                        let mut sum: i32 = if version < 2 { 0 } else { (nmean / 2) as i32 };
                        for &o in &m[..nmean] { sum = sum.wrapping_add(o); }
                        let co = sum / nmean as i32;
                        if version >= 2 && self.shift != 0 { (co >> (self.shift - 1)) >> 1 } else { co }
                    };
                    let d = &mut self.buf[c];
                    let b = &mut self.b;
                    match cmd {
                        FN_ZERO => d[nw..nw + bs].fill(0),
                        FN_DIFF0 => for i in nw..nw + bs { d[i] = b.srice(k)?.wrapping_add(coffset); },
                        1 => for i in nw..nw + bs { d[i] = b.srice(k)?.wrapping_add(d[i - 1]); },
                        2 => for i in nw..nw + bs {
                            let p = d[i - 1].wrapping_mul(2).wrapping_sub(d[i - 2]);
                            d[i] = b.srice(k)?.wrapping_add(p);
                        },
                        3 => for i in nw..nw + bs {
                            let p = d[i - 1].wrapping_sub(d[i - 2]).wrapping_mul(3).wrapping_add(d[i - 3]);
                            d[i] = b.srice(k)?.wrapping_add(p);
                        },
                        _ => {
                            // QLPC
                            let order = b.rice(LPCQSIZE)? as usize;
                            if order > nw { return None; }
                            for j in 0..order { self.coefs[j] = b.srice(LPCQUANT)?; }
                            let co = &self.coefs[..order];
                            if coffset != 0 { for x in &mut d[nw - order..nw] { *x = x.wrapping_sub(coffset); } }
                            let init = if version > 1 { 1 << LPCQUANT } else { 0 };
                            for i in nw..nw + bs {
                                let mut sum: i32 = init;
                                for (j, &q) in co.iter().enumerate() { sum = sum.wrapping_add(q.wrapping_mul(d[i - j - 1])); }
                                d[i] = b.srice(k)?.wrapping_add(sum >> LPCQUANT);
                            }
                            if coffset != 0 { for x in &mut d[nw..nw + bs] { *x = x.wrapping_add(coffset); } }
                        }
                    }
                    // the new mean
                    if nmean > 0 {
                        let mut sum: i64 = if version < 2 { 0 } else { (bs / 2) as i64 };
                        for &x in &d[nw..nw + bs] { sum += x as i64; }
                        let mean = sum / bs as i64;
                        let m = &mut self.means[c];
                        m.copy_within(1..nmean, 0);
                        m[nmean - 1] = if version < 2 { mean as i32 } else if self.shift == 32 { 0 } else { mean.wrapping_mul(1i64 << self.shift) as i32 };
                    }
                    // the history for the next block
                    for i in 0..nw { d[i] = d[i + bs]; }
                    c += 1;
                }
                _ => return None,
            }
        }
        Some(true)
    }

    /// The last decoded block's frames from `from` on, interleaved, as f32.
    fn emit(&self, from: usize, out: &mut Vec<f32>) {
        let (bits, mean0) = ftype_info(self.h.ftype).unwrap_or((16, 0));
        let (lo, hi) = if mean0 != 0 { (0i64, (1i64 << bits) - 1) } else { (-(1i64 << (bits - 1)), (1i64 << (bits - 1)) - 1) };
        let scale = 1.0 / (1u32 << (bits - 1)) as f32;
        let nw = self.h.nwrap;
        let sh = self.shift;
        out.reserve((self.bs - from.min(self.bs)) * self.h.ch);
        for i in from..self.bs {
            for c in 0..self.h.ch {
                let x = if sh >= 32 { 0 } else { (self.buf[c][nw + i] as i64) << sh } as i32 as i64;
                out.push((x.clamp(lo, hi) - mean0 as i64) as f32 * scale);
            }
        }
    }

    /// Decodes and drops frames up to `want` (from wherever the decoder is), leaving the rest of that block in `out`.
    fn skip_to(&mut self, want: u64, out: &mut Vec<f32>) {
        while self.frame < want {
            if !self.block() { return; }
            if self.frame > want {
                let from = self.bs - (self.frame - want) as usize;
                self.emit(from, out);
                return;
            }
        }
    }
}

// ---------- checkpoints remembered per file, and the appended seek table

type Key = (PathBuf, u64, Option<std::time::SystemTime>);
static CKS: Mutex<Vec<(Key, Arc<Mutex<Vec<Ck>>>)>> = Mutex::new(Vec::new());

fn checkpoints(path: &Path) -> Arc<Mutex<Vec<Ck>>> {
    let md = std::fs::metadata(path).ok();
    let key: Key = (path.to_path_buf(), md.as_ref().map_or(0, |m| m.len()), md.and_then(|m| m.modified().ok()));
    let Ok(mut all) = CKS.lock() else { return Arc::new(Mutex::new(Vec::new())) };
    if let Some(i) = all.iter().position(|e| e.0 == key) {
        let e = all.remove(i);
        let v = e.1.clone();
        all.push(e);
        return v;
    }
    let v = Arc::new(Mutex::new(Vec::new()));
    all.push((key, v.clone()));
    if all.len() > 8 { all.remove(0); }
    v
}

/// The seek table shorten 3.5+ appends ("SEEK" header, 80-byte entries, a trailer ending "SHNAMPSK"), as
/// checkpoints: mono or stereo files with 3 history samples and 4 means (or none). Trusted only when the size it
/// records is where it starts.
fn seek_table(path: &Path, h: &Head) -> Vec<Ck> {
    let mut out = Vec::new();
    if h.ch > 2 || h.nwrap != NWRAP || (h.nmean != 4 && h.nmean != 0) { return out; }
    let Ok(mut f) = File::open(path) else { return out };
    let Ok(len) = f.seek(SeekFrom::End(0)) else { return out };
    // the trailer: at the end, or before an ID3v1 tag / APEv2 tag
    let mut ends = vec![len];
    if len >= 128 { ends.push(len - 128); }
    for end in ends {
        if end < 12 { continue; }
        let mut t = [0u8; 12];
        if f.seek(SeekFrom::Start(end - 12)).is_err() || f.read_exact(&mut t).is_err() || &t[4..12] != b"SHNAMPSK" { continue; }
        let size = le32(&t, 0) as u64;
        if size < 24 || size > end || size > 64 << 20 || (size - 24) % 80 != 0 { continue; }
        let start = end - size;
        let mut b = vec![0u8; size as usize];
        if f.seek(SeekFrom::Start(start)).is_err() || f.read_exact(&mut b).is_err() { continue; }
        if &b[0..4] != b"SEEK" || le32(&b, 4) != 1 || le32(&b, 8) as u64 != start { continue; }
        let nm = h.nmean.max(1);
        for e in b[12..b.len() - 12].chunks_exact(80) {
            let int = |o: usize| le32(e, o) as i32;
            let frame = le32(e, 0) as u64;
            let bit = (le32(e, 8) as u64 + le16(e, 14) as u64) * 8;
            let left = le16(e, 16) as u64;
            if left > 32 || bit < left + h.body || bit / 8 >= start { break; }
            let shift = le16(e, 22);
            if shift > 32 { break; }
            let mut wrap = Vec::with_capacity(3 * h.ch);
            let mut means = Vec::with_capacity(nm * h.ch);
            for c in 0..h.ch {
                // history newest first in the table, oldest first here; means oldest first in both
                for j in (0..3).rev() { wrap.push(int(24 + 12 * c + 4 * j)); }
                for j in 0..nm { means.push(if h.nmean == 0 { ftype_info(h.ftype).map_or(0, |t| t.1) } else { int(48 + 16 * c + 4 * j) }); }
            }
            if out.last().map_or(false, |l: &Ck| l.frame >= frame) { break; }
            out.push(Ck { frame, bit: bit - left, bs: h.bs as u32, shift, wrap, means });
        }
        break;
    }
    out
}

// ---------- the stream

struct Shn { d: Dec, pend: Vec<f32>, pos: usize }
impl Stream for Shn {
    fn rate(&self) -> u32 { self.d.h.rate }
    fn channels(&self) -> u16 { self.d.h.ch as u16 }
    fn bits(&self) -> u16 { ftype_info(self.d.h.ftype).map_or(16, |t| t.0) }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        let ch = self.d.h.ch;
        if self.pos >= self.pend.len() {
            self.pend.clear();
            self.pos = 0;
            while self.pend.len() < 4096 * ch && self.d.block() { self.d.emit(0, &mut self.pend); }
            if self.pend.is_empty() { return false; }
        }
        let n = (self.pend.len() - self.pos).min(CHUNK * ch);
        out.extend_from_slice(&self.pend[self.pos..self.pos + n]);
        self.pos += n;
        true
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let (b, h) = read_head(path)?;
    let want = if at > 0.0 { (at * h.rate as f64).round() as u64 } else { 0 };
    let want = h.frames.map_or(want, |n| want.min(n));
    let cks = checkpoints(path);
    let mut d = Dec::new(b, h, cks.clone());
    let mut pend = Vec::new();
    if want > 0 {
        // the nearest known state at or before the wanted frame: a remembered checkpoint, else the seek table's
        let mut best = cks.lock().ok().and_then(|v| v.iter().rev().find(|c| c.frame <= want).cloned());
        if best.as_ref().map_or(true, |c| want - c.frame > CK_EVERY) {
            if let Some(t) = seek_table(path, &d.h).into_iter().rev().find(|c| c.frame <= want) {
                if best.as_ref().map_or(true, |c| t.frame > c.frame) { best = Some(t); }
            }
        }
        if let Some(c) = best { if !d.restore(&c) { return Err("seek failed".into()); } }
        d.skip_to(want, &mut pend);
    }
    // past the real end (a header that promised more): where the stream ended
    let at_frame = if d.frame < want { d.frame } else { want };
    Ok((Box::new(Shn { d, pend, pos: 0 }), at_frame))
}

pub fn probe(path: &Path) -> Option<Info> {
    let (b, h) = read_head(path).ok()?;
    let mut i = Info::default();
    let frames = match h.frames {
        Some(n) => n,
        None => {
            // no length in the header: count the frames (up to a day's worth, against endless ZERO blocks)
            let mut d = Dec::new(b, h.clone(), checkpoints(path));
            while d.frame < h.rate as u64 * 86400 && d.block() {}
            d.frame
        }
    };
    i.secs = frames as f64 / h.rate as f64;
    super::tags::apev2(path, &mut i);
    super::tags::id3v1(path, &mut i);
    if let Ok(mut f) = File::open(path) {
        if data_start(&mut f).map_or(false, |s| s > 0) { super::tags::id3v2_at(path, 0, &mut i); }
    }
    Some(i)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// The .shn files in $SHN_SAMPLES (the tests do nothing without it).
    fn samples() -> Vec<PathBuf> {
        let Ok(d) = std::env::var("SHN_SAMPLES") else { return vec![] };
        let mut v: Vec<PathBuf> = std::fs::read_dir(d).unwrap().filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().map_or(false, |e| e == "shn")).collect();
        v.sort();
        v
    }
    fn all(path: &Path, at: f64) -> (Vec<f32>, u64) {
        let (mut s, f) = open(path, at).unwrap();
        let mut v = Vec::new();
        let mut o = Vec::new();
        while { o.clear(); s.read(&mut o) } { assert!(o.len() <= CHUNK * s.channels() as usize); v.extend_from_slice(&o); }
        (v, f)
    }

    #[test]
    fn probe_speed_and_seeks() {
        for p in samples() {
            let t = Instant::now();
            let i = probe(&p).unwrap();
            let tp = t.elapsed();
            let (b, h) = read_head(&p).unwrap();
            let t = Instant::now();
            let mut d = Dec::new(b, h.clone(), Arc::new(Mutex::new(Vec::new())));
            let mut sink = Vec::new();
            while d.block() { sink.clear(); d.emit(0, &mut sink); }
            let td = t.elapsed().as_secs_f64();
            let secs = d.frame as f64 / h.rate as f64;
            println!("{}: v{} type {} {} ch bs {} nmean {} nwrap {} | probe {:.6} s in {:?} | decoded {} frames = {:.6} s in {:.3} s = {:.0}x realtime",
                p.display(), h.version, h.ftype, h.ch, h.bs, h.nmean, h.nwrap, i.secs, tp, d.frame, secs, td, secs / td);
            // seeks after a full decode (checkpoints), checked against the full decode
            let (full, _) = all(&p, 0.0);
            let ch = h.ch;
            for at in [0.0, 0.01, 1.0, 1.4861, 7.77, secs * 0.5, secs - 0.3, secs + 5.0] {
                if at < 0.0 { continue; }
                let t = Instant::now();
                let (v, f) = all(&p, at);
                let want = ((at * h.rate as f64).round() as u64).min(d.frame);
                assert_eq!(f, want, "{} @{at}", p.display());
                assert!(v[..] == full[(want as usize * ch).min(full.len())..], "{} @{at}", p.display());
                println!("  seek {at:.3} s -> frame {f} ok in {:?}", t.elapsed());
            }
        }
    }

    /// The appended seek table says what the decoder's own state is at its entries.
    #[test]
    fn seek_table_matches() {
        for p in samples() {
            let (b, h) = read_head(&p).unwrap();
            let t = seek_table(&p, &h);
            if t.is_empty() { continue; }
            let mut d = Dec::new(b, h, Arc::new(Mutex::new(Vec::new())));
            let mut k = 0;
            let mut checked = 0;
            while k < t.len() {
                if d.frame == t[k].frame {
                    let s = d.state();
                    assert_eq!((s.bit, &s.wrap, &s.means, s.shift), (t[k].bit, &t[k].wrap, &t[k].means, t[k].shift), "{} entry {k}", p.display());
                    k += 1;
                    checked += 1;
                } else if d.frame > t[k].frame { k += 1; continue; }
                if !d.block() { break; }
            }
            println!("{}: {checked} of {} seek table entries match", p.display(), t.len());
            assert!(checked == t.len());
        }
    }

    /// Truncated and damaged copies end (or fail to open) without panicking or hanging.
    #[test]
    fn damaged() {
        let Ok(base) = std::env::var("SHN_SAMPLES") else { return };
        let dir = Path::new(&base).join("damaged");
        let _ = std::fs::create_dir_all(&dir);
        for p in samples() {
            let b = std::fs::read(&p).unwrap();
            let mut cases: Vec<(String, Vec<u8>)> = vec![];
            for cut in [3usize, 5, 7, 20, 60, b.len() / 3, b.len() - 1] { cases.push((format!("cut{cut}"), b[..cut.min(b.len())].to_vec())); }
            let mut x = 0x1234_5678u32;
            for n in [1usize, 10, 1000] {
                let mut c = b.clone();
                for _ in 0..n { x ^= x << 13; x ^= x >> 17; x ^= x << 5; let i = 5 + x as usize % (c.len() - 5); c[i] ^= (x >> 24) as u8 | 1; }
                cases.push((format!("flip{n}"), c));
            }
            let mut c = b.clone();
            for v in &mut c[100..] { *v = 0; }
            cases.push(("zeros".into(), c));
            let mut c = b.clone();
            for v in &mut c[100..] { *v = 0xff; }
            cases.push(("ones".into(), c));
            for (name, data) in cases {
                let q = dir.join(format!("{}_{name}.shn", p.file_stem().unwrap().to_string_lossy()));
                std::fs::write(&q, &data).unwrap();
                let t = Instant::now();
                let pr = probe(&q).map(|i| i.secs);
                let r = open(&q, 0.0).map(|(mut s, _)| { let mut o = Vec::new(); let mut n = 0usize; while { o.clear(); s.read(&mut o) } { n += o.len(); } n / s.channels() as usize });
                let r2 = open(&q, 20.0).map(|(_, f)| f);
                println!("{name}: probe {pr:?} decode {:?} seek {:?} in {:?}", r.as_ref().map_err(|e| e.as_str()), r2.as_ref().map_err(|e| e.as_str()), t.elapsed());
                assert!(t.elapsed().as_secs() < 20);
            }
        }
    }
}
