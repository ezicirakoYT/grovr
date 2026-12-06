//! Monkey's Audio (.ape): file versions 3.80 to 3.99 (every Monkey's Audio release since 2004 still writes 3.99),
//! all five compression levels, 8/16/24-bit, mono and stereo, bit-exact.
//!
//! A file is a header, a seek table (one byte offset per frame) and frames of 9216 to 1.2M blocks, each coded on its
//! own: an entropy stage (Rice codes before 3.90, a range coder after), a stack of adaptive sign-sign NN filters
//! (16 taps at normal up to 16 + 256 + 1280 at insane: the hot loop, done 16 lanes at a time with AVX2, 8 with
//! SSE2), then a short adaptive predictor and mid/side to left/right. A frame is decoded whole and checked against
//! its CRC before any of it is played: a frame that fails plays as silence (the timeline stays right); a frame cut
//! short by the end of a truncated file plays as far as it decodes, then the stream ends. The CRC also settles how
//! the arithmetic wraps, which differs between encoders for 24-bit audio (see `Dec::mode`).
//! Not handled (open says so): 32-bit and floating-point files, more than two channels, versions before 3.80.
use super::{tags, Info, Stream};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub const EXTS: &[&str] = &["ape"];

/// Blocks per predictor pass, as the reference decoder runs them (24-bit's interim-mode choice is made per pass).
const CHUNK: usize = 4608;
/// The largest frame accepted (insane writes 73728 × 16).
const MAX_BLOCKS: u64 = 73728 * 32;
/// Frames handed out per read.
const OUT_MAX: usize = 16384;

// ---------- container

struct Frame { pos: u64, size: i64, skip: u32, blocks: u32 }

struct Header { ver: u32, level: u32, flags: u32, bits: u32, ch: u32, rate: u32, bpf: u32, total: u64, frames: Vec<Frame>, id3v2: bool }

fn u16at(b: &[u8], o: usize) -> Option<u32> { b.get(o..o + 2).map(|s| u16::from_le_bytes([s[0], s[1]]) as u32) }
fn u32at(b: &[u8], o: usize) -> Option<u32> { b.get(o..o + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]])) }

/// Up to `n` bytes at `at` (fewer at the end of the file).
fn read_at(f: &mut File, at: u64, n: u64, v: &mut Vec<u8>) -> bool {
    v.clear();
    f.seek(SeekFrom::Start(at)).is_ok() && f.take(n).read_to_end(v).is_ok()
}

fn parse(f: &mut File) -> Result<Header, String> {
    let bad = || "not a Monkey's Audio file".to_string();
    let len = f.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    let mut b = Vec::new();
    // leading junk: an ID3v2 tag, or a little of anything (the reference looks for "MAC " too)
    read_at(f, 0, 10, &mut b);
    let (mut junk, mut id3v2) = (0u64, false);
    if b.len() == 10 && &b[0..3] == b"ID3" {
        let sz = b[6..10].iter().fold(0u64, |a, &c| a << 7 | (c & 0x7f) as u64);
        junk = 10 + sz + if b[5] & 0x10 != 0 { 10 } else { 0 };
        id3v2 = true;
    }
    read_at(f, junk, 65536, &mut b);
    let at = b.windows(4).position(|w| w == b"MAC ").ok_or_else(bad)?;
    junk += at as u64;
    read_at(f, junk, 128, &mut b);
    let ver = u16at(&b, 4).ok_or_else(bad)?;
    if !(3800..=3990).contains(&ver) { return Err(format!("Monkey's Audio version {}.{:02} is not supported", ver / 1000, ver % 1000 / 10)); }
    let (level, flags, bpf, fin, nf, bits, ch, rate, wtail, seek_at, slen, first);
    if ver >= 3980 {
        let g = |o| u32at(&b, o).ok_or_else(bad);
        let (desc, hlen, sl, wlen) = (g(8)? as u64, g(12)? as u64, g(16)? as u64, g(20)? as u64);
        wtail = g(32)? as u64;
        let mut hb = Vec::new();
        read_at(f, junk + desc, 24, &mut hb);
        let h16 = |o| u16at(&hb, o).ok_or_else(bad);
        let h32 = |o| u32at(&hb, o).ok_or_else(bad);
        level = h16(0)?; flags = h16(2)?; bpf = h32(4)?; fin = h32(8)?; nf = h32(12)?; bits = h16(16)?; ch = h16(18)?; rate = h32(20)?;
        seek_at = junk + desc + hlen;
        slen = sl;
        first = junk + desc + hlen + sl + wlen;
    } else {
        let g16 = |o| u16at(&b, o).ok_or_else(bad);
        let g32 = |o| u32at(&b, o).ok_or_else(bad);
        level = g16(6)?; flags = g16(8)?; ch = g16(10)?; rate = g32(12)?;
        let wlen = g32(16)? as u64;
        wtail = g32(20)? as u64;
        nf = g32(24)?; fin = g32(28)?;
        let (mut hlen, mut p) = (32u64, 32usize);
        if flags & 4 != 0 { hlen += 4; p += 4; } // peak level
        slen = if flags & 16 != 0 { hlen += 4; g32(p)? as u64 * 4 } else { nf as u64 * 4 };
        bits = if flags & 1 != 0 { 8 } else if flags & 8 != 0 { 24 } else { 16 };
        bpf = if ver >= 3950 { 73728 * 4 } else if ver >= 3900 || level >= 4000 { 73728 } else { 9216 };
        // a stored WAV header sits between the header and the seek table
        seek_at = junk + hlen + if flags & 32 == 0 { wlen } else { 0 };
        first = junk + hlen + slen + wlen + if ver < 3810 { nf as u64 } else { 0 };
    }
    if nf == 0 || bpf == 0 || rate == 0 || ch == 0 { return Err("no audio in this Monkey's Audio file".into()); }
    if bpf as u64 > MAX_BLOCKS || fin as u64 > MAX_BLOCKS || nf as u64 * 4 > slen || nf as u64 * 4 > len { return Err("damaged Monkey's Audio header".into()); }
    let n = nf as usize;
    let mut st = Vec::new();
    read_at(f, seek_at, n as u64 * 4, &mut st);
    if st.len() < n * 4 { return Err("Monkey's Audio seek table cut short".into()); }
    let mut pos = vec![first as i64; n];
    let (mut hi, mut prev) = (0i64, 0u32);
    for i in 1..n {
        let e = u32::from_le_bytes([st[4 * i], st[4 * i + 1], st[4 * i + 2], st[4 * i + 3]]);
        // the table is 32-bit: past 4 GiB it wraps
        if e < prev && len > 1 << 32 { hi += 1 << 32; }
        prev = e;
        pos[i] = e as i64 + hi + junk as i64;
    }
    let mut fr: Vec<Frame> = (0..n).map(|i| Frame { pos: 0, size: 0, skip: ((pos[i] - pos[0]) & 3) as u32, blocks: if i + 1 == n { fin } else { bpf } }).collect();
    for i in 0..n {
        let size = if i + 1 < n { pos[i + 1] - pos[i] } else {
            let mut s = len as i64 - pos[i] - wtail as i64;
            s -= s & 3;
            if s <= 0 { fin as i64 * 8 } else { s }
        };
        // frames start on 32-bit words counted from the first frame: back up to the word, skip into it
        let sk = (fr[i].skip & 3) as i64;
        fr[i].pos = (pos[i] - sk).max(0) as u64;
        fr[i].size = (size + sk + 3) & !3;
    }
    if ver < 3810 {
        // the bit table: frames that start inside a byte
        let mut bt = Vec::new();
        read_at(f, seek_at + n as u64 * 4 + (slen / 4 - n as u64), n as u64, &mut bt);
        if bt.len() < n { return Err("Monkey's Audio bit table cut short".into()); }
        for i in 0..n {
            if i > 0 && bt[i] != 0 { fr[i - 1].size += 4; }
            fr[i].skip = (fr[i].skip << 3) + bt[i] as u32;
        }
    }
    let total = (nf as u64 - 1) * bpf as u64 + fin as u64;
    Ok(Header { ver, level, flags, bits, ch, rate, bpf, total, frames: fr, id3v2 })
}

fn playable(h: &Header) -> Result<(), String> {
    if h.flags & 4096 != 0 { return Err("floating-point Monkey's Audio is not supported".into()); }
    if !matches!(h.bits, 8 | 16 | 24) { return Err(format!("{}-bit Monkey's Audio is not supported", h.bits)); }
    if h.ch > 2 { return Err(format!("{}-channel Monkey's Audio is not supported", h.ch)); }
    if h.level % 1000 != 0 || !(1000..=5000).contains(&h.level) || (h.ver < 3930 && h.level == 5000) { return Err(format!("unknown Monkey's Audio compression level {}", h.level)); }
    Ok(())
}

// ---------- entropy decoding

#[derive(Clone, Copy)]
struct Rice { k: u32, ksum: u32 }

/// The range decoder, over a frame's bytes (32-bit words already byte-swapped to stream order).
struct Rc<'a> { d: &'a [u8], p: usize, low: u32, range: u32, help: u32, buf: u32, err: bool }

impl<'a> Rc<'a> {
    fn start(&mut self) {
        self.buf = match self.d.get(self.p) { Some(&b) => b as u32, None => { self.err = true; 0 } };
        self.p += 1;
        self.low = self.buf >> 1;
        self.range = 1 << 7;
    }
    #[inline(always)]
    fn norm(&mut self) {
        while self.range <= 1 << 23 {
            self.buf <<= 8;
            match self.d.get(self.p) { Some(&b) => { self.buf += b as u32; self.p += 1; } None => self.err = true }
            self.low = (self.low << 8) | ((self.buf >> 1) & 0xff);
            self.range <<= 8;
        }
    }
    #[inline(always)]
    fn div(&mut self) -> u32 {
        if self.help == 0 { self.err = true; self.help = 1; }
        self.low / self.help
    }
    #[inline(always)]
    fn culfreq(&mut self, tot: u32) -> u32 { self.norm(); self.help = self.range / tot.max(1); self.div() }
    #[inline(always)]
    fn culshift(&mut self, s: u32) -> u32 { self.norm(); self.help = self.range >> s; self.div() }
    #[inline(always)]
    fn update(&mut self, sy: u32, lt: u32) { self.low = self.low.wrapping_sub(self.help.wrapping_mul(lt)); self.range = self.help.wrapping_mul(sy); }
    #[inline(always)]
    fn bits(&mut self, n: u32) -> u32 { let s = self.culshift(n); self.update(1, s); s }
    #[inline(always)]
    fn symbol(&mut self, counts: &[u16; 22], diff: &[u16; 21]) -> u32 {
        let cf = self.culshift(16);
        if cf > 65492 {
            self.update(1, cf);
            if cf > 65535 { self.err = true; }
            return cf.wrapping_sub(65535 - 63);
        }
        let mut s = 0;
        while counts[s + 1] as u32 <= cf { s += 1; }
        self.update(diff[s] as u32, counts[s] as u32);
        s as u32
    }
}

const COUNTS_3970: [u16; 22] = [0, 14824, 28224, 39348, 47855, 53994, 58171, 60926, 62682, 63786, 64463, 64878, 65126, 65276, 65365, 65419, 65450, 65469, 65480, 65487, 65491, 65493];
const DIFF_3970: [u16; 21] = [14824, 13400, 11124, 8507, 6139, 4177, 2755, 1756, 1104, 677, 415, 248, 150, 89, 54, 31, 19, 11, 7, 4, 2];
const COUNTS_3980: [u16; 22] = [0, 19578, 36160, 48417, 56323, 60899, 63265, 64435, 64971, 65232, 65351, 65416, 65447, 65466, 65476, 65482, 65485, 65488, 65490, 65491, 65492, 65493];
const DIFF_3980: [u16; 21] = [19578, 16582, 12257, 7906, 4576, 2366, 1170, 536, 261, 119, 65, 31, 19, 10, 6, 3, 3, 2, 1, 1, 1];

#[inline(always)]
fn unzig(x: u32) -> i32 { ((x >> 1) ^ (x & 1).wrapping_sub(1)).wrapping_add(1) as i32 }

#[inline(always)]
fn update_rice(r: &mut Rice, x: u32) {
    let lim = if r.k != 0 { 1u32 << (r.k + 4) } else { 0 };
    r.ksum = r.ksum.wrapping_add(x.wrapping_add(1) / 2).wrapping_sub(r.ksum.wrapping_add(16) >> 5);
    if r.ksum < lim { r.k -= 1; } else if r.k < 24 && r.ksum >= 1 << (r.k + 5) { r.k += 1; }
}

#[inline(always)]
fn val3990(rc: &mut Rc, r: &mut Rice) -> i32 {
    let pivot = (r.ksum >> 5).max(1);
    let mut over = rc.symbol(&COUNTS_3980, &DIFF_3980);
    if over == 63 { over = rc.bits(16) << 16; over |= rc.bits(16); }
    let base = if pivot < 0x10000 {
        let b = rc.culfreq(pivot);
        rc.update(1, b);
        b
    } else {
        let (mut hi, mut bb) = (pivot, 0);
        while hi & !0xffff != 0 { hi >>= 1; bb += 1; }
        let h = rc.culfreq(hi + 1);
        rc.update(1, h);
        let l = rc.culfreq(1 << bb);
        rc.update(1, l);
        (h << bb).wrapping_add(l)
    };
    let x = base.wrapping_add(over.wrapping_mul(pivot));
    update_rice(r, x);
    unzig(x)
}

#[inline(always)]
fn val3900(rc: &mut Rc, r: &mut Rice, ver: u32) -> i32 {
    let mut over = rc.symbol(&COUNTS_3970, &DIFF_3970);
    let k = if over == 63 { over = 0; rc.bits(5) } else { r.k.saturating_sub(1) };
    let mut x = if k <= 16 || ver < 3910 {
        if k > 23 { rc.err = true; return 0; }
        rc.bits(k)
    } else if k <= 31 {
        let lo = rc.bits(16);
        lo | rc.bits(k - 16) << 16
    } else { rc.err = true; return 0 };
    x = x.wrapping_add(over.wrapping_shl(k));
    update_rice(r, x);
    unzig(x)
}

/// MSB-first bits (versions before 3.90).
struct Bits<'a> { d: &'a [u8], pos: usize, over: bool }

impl<'a> Bits<'a> {
    fn left(&self) -> usize { (self.d.len() * 8).saturating_sub(self.pos) }
    fn get(&mut self, k: u32) -> u32 {
        if k == 0 { return 0; }
        let at = self.pos >> 3;
        let mut w = 0u64;
        for i in 0..8 { w = w << 8 | *self.d.get(at + i).unwrap_or(&0) as u64; }
        let v = ((w << (self.pos & 7)) >> (64 - k)) as u32;
        self.pos += k as usize;
        if self.pos > self.d.len() * 8 { self.over = true; }
        v
    }
    /// Zeros before a one, at most `left` of them.
    fn unary(&mut self) -> u32 {
        let lim = self.left();
        let mut i = 0;
        while i < lim && self.get(1) != 1 { i += 1; }
        i as u32
    }
    fn rice(&mut self, k: u32) -> u32 { let x = self.unary(); if k != 0 { x.wrapping_shl(k) | self.get(k) } else { x } }
}

fn val3860(b: &mut Bits, r: &mut Rice, ver: u32) -> Option<i32> {
    let mut over = b.unary();
    if ver > 3880 { while over >= 16 { over -= 16; r.k = r.k.saturating_add(4); } }
    let x = if r.k == 0 { over } else if r.k <= 25 { (over << r.k).wrapping_add(b.get(r.k)) } else { return None };
    r.ksum = r.ksum.wrapping_add(x).wrapping_sub(r.ksum.wrapping_add(8) >> 4);
    if r.ksum < if r.k != 0 { 1 << (r.k + 4) } else { 0 } { r.k -= 1; } else if r.k < 24 && r.ksum >= 1 << (r.k + 5) { r.k += 1; }
    Some(unzig(x))
}

fn getk(x: u32) -> u32 { if x == 0 { 0 } else { 32 - x.leading_zeros() } }

/// Versions before 3.86: a whole channel's Rice codes with a running k. False on damage.
fn arr0000(b: &mut Bits, out: &mut [i32], r: &mut Rice) -> bool {
    let n = out.len();
    r.ksum = 0;
    let mut i = 0;
    while i < n.min(5) { let v = b.rice(10); out[i] = v as i32; r.ksum = r.ksum.wrapping_add(v); i += 1; }
    if n > 5 {
        r.k = getk(r.ksum / 10);
        if r.k >= 24 { return true; }
        while i < n.min(64) {
            let v = b.rice(r.k);
            out[i] = v as i32;
            r.ksum = r.ksum.wrapping_add(v);
            r.k = getk(r.ksum / ((i as u32 + 1) * 2));
            if r.k >= 24 { return true; }
            i += 1;
        }
        if n > 64 {
            r.k = getk(r.ksum >> 7);
            if r.k > 24 { return true; }
            let mut kmax = 1u32 << (r.k + 7);
            let mut kmin = if r.k != 0 { 1u32 << (r.k + 6) } else { 0 };
            while i < n {
                if b.left() < 1 { return false; }
                let v = b.rice(r.k);
                out[i] = v as i32;
                r.ksum = r.ksum.wrapping_add(v).wrapping_sub(out[i - 64] as u32);
                while r.ksum < kmin { r.k -= 1; kmin = if r.k != 0 { kmin >> 1 } else { 0 }; kmax >>= 1; }
                while r.ksum >= kmax {
                    r.k += 1;
                    if r.k > 24 { return true; }
                    kmax <<= 1;
                    kmin = if kmin != 0 { kmin << 1 } else { 128 };
                }
                i += 1;
            }
        }
    }
    for v in out.iter_mut() { *v = unzig(*v as u32); }
    true
}

// ---------- NN filters

/// Samples of filter history kept before sliding the window back (any size works; bigger slides less often).
const NN_HIST: usize = 4096;

/// One filter: coefficients (32-byte aligned within `cb`, from `co`), and the input and adaption histories as
/// sliding windows of `order` ending at `p + order`.
struct Nn { order: usize, frac: u32, cb: Vec<i16>, co: usize, x: Vec<i16>, a: Vec<i16>, p: usize, avg: u32 }

#[inline(always)]
fn sg(x: i32) -> i32 { (x < 0) as i32 - (x > 0) as i32 }
#[inline(always)]
fn sg64(x: i64) -> i64 { (x < 0) as i64 - (x > 0) as i64 }

/// One sample through a filter: one dot product and one coefficient update (`$dot`).
macro_rules! nn_step {
    ($s:expr, $v:expr, $new:ident, $wide:ident, $dot:path) => {{
        let s = &mut *$s;
        let o = s.order;
        let frac = s.frac;
        let x = *$v;
        let p = s.p;
        let co = s.co;
        #[allow(unused_unsafe)]
        let dot = unsafe { $dot(&mut s.cb[co..co + o], &s.x[p..p + o], &s.a[p..p + o], sg(x)) };
        // the rounding term: added in 32 bits (wrapping) by the encoder, in 64 by its interim mode
        let res = if $wide { ((dot as i64 + (1i64 << (frac - 1))) >> frac) as i32 } else { dot.wrapping_add(1 << (frac - 1)) >> frac }.wrapping_add(x);
        *$v = res;
        s.x[p + o] = res.clamp(-32768, 32767) as i16;
        if $new {
            let ab = res.unsigned_abs();
            let avg = s.avg;
            s.a[p + o] = if ab == 0 { 0 } else {
                let sh = (ab as u64 > avg as u64 * 3) as u32 + (ab > avg.wrapping_add(avg / 3)) as u32;
                (sg(res) * (8 << sh)) as i16
            };
            s.avg = avg.wrapping_add((ab.wrapping_sub(avg) as i32 / 16) as u32);
            s.a[p + o - 1] >>= 1;
            s.a[p + o - 2] >>= 1;
            s.a[p + o - 8] >>= 1;
        } else {
            s.a[p + o] = if res == 0 { 0 } else { (((res >> 28) & 8) - 4) as i16 };
            s.a[p + o - 4] >>= 1;
            s.a[p + o - 8] >>= 1;
        }
        s.p = p + 1;
        if s.p == NN_HIST {
            s.x.copy_within(NN_HIST..NN_HIST + o, 0);
            s.a.copy_within(NN_HIST..NN_HIST + o, 0);
            s.p = 0;
        }
    }};
}

/// A run of samples through one filter, or through two at once (a stereo pair: each sample depends on the one
/// before through the filter, so two independent chains keep the core busy).
macro_rules! nn_runs {
    ($one:ident, $two:ident, $dot:path $(, #[$attr:meta])*) => {
        $(#[$attr])*
        unsafe fn $one(f: &mut Nn, d: &mut [i32], new: bool, wide: bool) {
            match (new, wide) {
                (true, false) => for v in d.iter_mut() { nn_step!(f, v, true, false, $dot) },
                (true, true) => for v in d.iter_mut() { nn_step!(f, v, true, true, $dot) },
                (false, false) => for v in d.iter_mut() { nn_step!(f, v, false, false, $dot) },
                (false, true) => for v in d.iter_mut() { nn_step!(f, v, false, true, $dot) },
            }
        }
        $(#[$attr])*
        unsafe fn $two(f: &mut [Nn; 2], d0: &mut [i32], d1: &mut [i32], new: bool, wide: bool) {
            let [f0, f1] = f;
            macro_rules! both { ($n:ident, $w:ident) => { for (v0, v1) in d0.iter_mut().zip(d1.iter_mut()) { nn_step!(f0, v0, $n, $w, $dot); nn_step!(f1, v1, $n, $w, $dot); } } }
            match (new, wide) {
                (true, false) => both!(true, false),
                (true, true) => both!(true, true),
                (false, false) => both!(false, false),
                (false, true) => both!(false, true),
            }
        }
    };
}

#[cfg(target_arch = "x86_64")]
nn_runs!(run1_avx2, run2_avx2, simd::dot_avx2, #[target_feature(enable = "avx2")]);
#[cfg(target_arch = "x86_64")]
nn_runs!(run1_sse2, run2_sse2, simd::dot_sse2);
#[cfg(not(target_arch = "x86_64"))]
nn_runs!(run1_scalar, run2_scalar, dot_scalar);

impl Nn {
    fn new(order: usize, frac: u32) -> Nn {
        let cb = vec![0i16; order + 16];
        let co = (32 - (cb.as_ptr() as usize & 31)) % 32 / 2;
        Nn { order, frac, cb, co, x: vec![0; NN_HIST + order], a: vec![0; NN_HIST + order], p: 0, avg: 0 }
    }
    fn reset(&mut self) {
        self.cb.fill(0);
        self.x[..self.order].fill(0);
        self.a[..self.order].fill(0);
        self.p = 0;
        self.avg = 0;
    }
    #[cfg(test)]
    fn c(&mut self) -> &mut [i16] { let (co, o) = (self.co, self.order); &mut self.cb[co..co + o] }
    /// `new`: the 3.98+ adaption (scaled by how the residual compares with its running average); `wide`: round
    /// in 64 bits.
    fn run(&mut self, d: &mut [i32], new: bool, wide: bool, avx2: bool) {
        #[cfg(target_arch = "x86_64")]
        unsafe { if avx2 { run1_avx2(self, d, new, wide) } else { run1_sse2(self, d, new, wide) } }
        #[cfg(not(target_arch = "x86_64"))]
        unsafe { let _ = avx2; run1_scalar(self, d, new, wide) }
    }
    fn run2(f: &mut [Nn; 2], d0: &mut [i32], d1: &mut [i32], new: bool, wide: bool, avx2: bool) {
        #[cfg(target_arch = "x86_64")]
        unsafe { if avx2 { run2_avx2(f, d0, d1, new, wide) } else { run2_sse2(f, d0, d1, new, wide) } }
        #[cfg(not(target_arch = "x86_64"))]
        unsafe { let _ = avx2; run2_scalar(f, d0, d1, new, wide) }
    }
}

/// Σ c·x (wrapping, as 16×16→32 multiply-adds), then c += m·a.
#[cfg(any(test, not(target_arch = "x86_64")))]
#[inline(always)]
fn dot_scalar(c: &mut [i16], x: &[i16], a: &[i16], m: i32) -> i32 {
    let mut s = 0i32;
    for j in 0..c.len() {
        s = s.wrapping_add(c[j] as i32 * x[j] as i32);
        c[j] = c[j].wrapping_add((m as i16).wrapping_mul(a[j]));
    }
    s
}

#[cfg(target_arch = "x86_64")]
mod simd {
    use std::arch::x86_64::*;

    /// Lengths: equal, a multiple of 16 (every filter order is).
    #[inline]
    #[target_feature(enable = "avx2")]
    pub unsafe fn dot_avx2(c: &mut [i16], x: &[i16], a: &[i16], m: i32) -> i32 {
        let n = c.len().min(x.len()).min(a.len()) & !15;
        let (cp, xp, ap) = (c.as_mut_ptr(), x.as_ptr(), a.as_ptr());
        let mut acc = _mm256_setzero_si256();
        let mut j = 0;
        if m == 0 {
            while j < n {
                let cv = _mm256_loadu_si256(cp.add(j) as *const __m256i);
                let xv = _mm256_loadu_si256(xp.add(j) as *const __m256i);
                acc = _mm256_add_epi32(acc, _mm256_madd_epi16(cv, xv));
                j += 16;
            }
        } else {
            let mv = _mm256_set1_epi16(m as i16);
            while j < n {
                let cv = _mm256_loadu_si256(cp.add(j) as *const __m256i);
                let xv = _mm256_loadu_si256(xp.add(j) as *const __m256i);
                let av = _mm256_loadu_si256(ap.add(j) as *const __m256i);
                acc = _mm256_add_epi32(acc, _mm256_madd_epi16(cv, xv));
                _mm256_storeu_si256(cp.add(j) as *mut __m256i, _mm256_add_epi16(cv, _mm256_sign_epi16(av, mv)));
                j += 16;
            }
        }
        let s = _mm_add_epi32(_mm256_castsi256_si128(acc), _mm256_extracti128_si256(acc, 1));
        let s = _mm_add_epi32(s, _mm_shuffle_epi32(s, 0b01_00_11_10));
        let s = _mm_add_epi32(s, _mm_shuffle_epi32(s, 0b10_11_00_01));
        _mm_cvtsi128_si32(s)
    }

    /// Lengths: equal, a multiple of 8.
    #[inline]
    pub unsafe fn dot_sse2(c: &mut [i16], x: &[i16], a: &[i16], m: i32) -> i32 {
        let n = c.len().min(x.len()).min(a.len()) & !7;
        let (cp, xp, ap) = (c.as_mut_ptr(), x.as_ptr(), a.as_ptr());
        let mut acc = _mm_setzero_si128();
        let mut j = 0;
        if m == 0 {
            while j < n {
                let cv = _mm_loadu_si128(cp.add(j) as *const __m128i);
                let xv = _mm_loadu_si128(xp.add(j) as *const __m128i);
                acc = _mm_add_epi32(acc, _mm_madd_epi16(cv, xv));
                j += 8;
            }
        } else {
            // m·a as (a ^ s) - s, s = 0 or -1
            let sv = _mm_set1_epi16(if m < 0 { -1 } else { 0 });
            while j < n {
                let cv = _mm_loadu_si128(cp.add(j) as *const __m128i);
                let xv = _mm_loadu_si128(xp.add(j) as *const __m128i);
                let av = _mm_loadu_si128(ap.add(j) as *const __m128i);
                acc = _mm_add_epi32(acc, _mm_madd_epi16(cv, xv));
                let ma = _mm_sub_epi16(_mm_xor_si128(av, sv), sv);
                _mm_storeu_si128(cp.add(j) as *mut __m128i, _mm_add_epi16(cv, ma));
                j += 8;
            }
        }
        let s = _mm_add_epi32(acc, _mm_shuffle_epi32(acc, 0b01_00_11_10));
        let s = _mm_add_epi32(s, _mm_shuffle_epi32(s, 0b10_11_00_01));
        _mm_cvtsi128_si32(s)
    }
}

/// Filter (order, fraction bits) per level, applied in this order.
const FILTERS: [&[(usize, u32)]; 5] = [&[], &[(16, 11)], &[(64, 11)], &[(32, 10), (256, 13)], &[(16, 11), (256, 13), (1280, 15)]];

// ---------- predictors

const HIST: usize = 512;
const PSIZE: usize = 50;
const YDA: usize = 50;
const YDB: usize = 42;
const XDA: usize = 34;
const XDB: usize = 26;
const YAA: usize = 18;
const XAA: usize = 14;
const YAB: usize = 10;
const XAB: usize = 5;

/// The 3.95+ predictor (64-bit state; 16-bit audio truncates to 32 bits where the encoder does).
#[derive(Clone)]
struct P64 { h: [i64; HIST + PSIZE], b: usize, last: [i64; 2], fa: [i64; 2], fb: [i64; 2], ca: [[i64; 4]; 2], cb: [[i64; 5]; 2] }

impl P64 {
    fn reset(&mut self) {
        self.h = [0; HIST + PSIZE];
        self.b = 0;
        self.last = [0; 2];
        self.fa = [0; 2];
        self.fb = [0; 2];
        self.ca = [[360, 317, -109, 98]; 2];
        self.cb = [[0; 5]; 2];
    }
    #[inline(always)]
    fn step(&mut self) {
        self.b += 1;
        if self.b == HIST { self.h.copy_within(HIST..HIST + PSIZE, 0); self.b = 0; }
    }
    /// Mono: the A stage alone, 32-bit unless `wide`.
    #[inline(always)]
    fn mono(&mut self, a: i32, wide: bool) -> i32 {
        let b = self.b;
        let h = &mut self.h;
        h[b + YDA] = self.last[0] as i32 as i64;
        h[b + YDA - 1] = h[b + YDA].wrapping_sub(h[b + YDA - 1]);
        let ca = &mut self.ca[0];
        let pa = h[b + YDA].wrapping_mul(ca[0])
            .wrapping_add(h[b + YDA - 1].wrapping_mul(ca[1]))
            .wrapping_add(h[b + YDA - 2].wrapping_mul(ca[2]))
            .wrapping_add(h[b + YDA - 3].wrapping_mul(ca[3]));
        let cur = if wide { (a as i64).wrapping_add(pa >> 10) as i32 } else { a.wrapping_add(pa as i32 >> 10) };
        h[b + YAA] = sg64(h[b + YDA]);
        h[b + YAA - 1] = sg64(h[b + YDA - 1]);
        let s = sg(a) as i64;
        for k in 0..4 { ca[k] = ca[k].wrapping_add(h[b + YAA - k].wrapping_mul(s)); }
        self.step();
        self.last[0] = cur as i64;
        self.fa[0] = (cur as i64).wrapping_add(self.fa[0].wrapping_mul(31) >> 5);
        self.fa[0] as i32
    }
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn upd(&mut self, x: i32, f: usize, da: usize, db: usize, aa: usize, ab: usize, wide: bool) -> i32 {
        let b = self.b;
        let h = &mut self.h;
        h[b + da] = self.last[f];
        h[b + aa] = sg64(h[b + da]);
        h[b + da - 1] = h[b + da].wrapping_sub(h[b + da - 1]);
        h[b + aa - 1] = sg64(h[b + da - 1]);
        let ca = &mut self.ca[f];
        let pa = h[b + da].wrapping_mul(ca[0])
            .wrapping_add(h[b + da - 1].wrapping_mul(ca[1]))
            .wrapping_add(h[b + da - 2].wrapping_mul(ca[2]))
            .wrapping_add(h[b + da - 3].wrapping_mul(ca[3]));
        h[b + db] = self.fa[f ^ 1].wrapping_sub(self.fb[f].wrapping_mul(31) >> 5);
        h[b + ab] = sg64(h[b + db]);
        h[b + db - 1] = h[b + db].wrapping_sub(h[b + db - 1]);
        h[b + ab - 1] = sg64(h[b + db - 1]);
        self.fb[f] = self.fa[f ^ 1];
        let cb = &mut self.cb[f];
        let pb = h[b + db].wrapping_mul(cb[0])
            .wrapping_add(h[b + db - 1].wrapping_mul(cb[1]))
            .wrapping_add(h[b + db - 2].wrapping_mul(cb[2]))
            .wrapping_add(h[b + db - 3].wrapping_mul(cb[3]))
            .wrapping_add(h[b + db - 4].wrapping_mul(cb[4]));
        let last = if wide {
            (x as i64).wrapping_add(pa.wrapping_add(pb >> 1) >> 10)
        } else {
            let (pa, pb) = (pa as i32 as i64, pb as i32 as i64);
            (x as u32).wrapping_add(((pa + (pb >> 1)) as i32 >> 10) as u32) as i32 as i64
        };
        self.last[f] = last;
        self.fa[f] = last.wrapping_add(self.fa[f].wrapping_mul(31) >> 5);
        let s = sg(x) as i64;
        for k in 0..4 { ca[k] = ca[k].wrapping_add(h[b + aa - k].wrapping_mul(s)); }
        for k in 0..5 { cb[k] = cb[k].wrapping_add(h[b + ab - k].wrapping_mul(s)); }
        self.fa[f] as i32
    }
}

/// The 3.80–3.94 predictors (32-bit).
struct P32 { h: [i32; HIST + PSIZE], b: usize, last: [i32; 2], fa: [i32; 2], fb: [i32; 2], ca: [[i32; 4]; 2], cb: [[i32; 5]; 2], pos: u32 }

impl P32 {
    fn reset(&mut self, ver: u32, level: u32) {
        self.h = [0; HIST + PSIZE];
        self.b = 0;
        for f in 0..2 {
            if ver < 3930 {
                if level == 1000 { self.ca[f][0] = 375; } else { self.ca[f][..3].copy_from_slice(&[64, 115, 64]); }
            } else {
                self.ca[f] = [360, 317, -109, 98];
            }
            self.cb[f] = [0; 5];
            if ver < 3930 { self.cb[f][0] = 740; }
        }
        self.last = [0; 2];
        self.fa = [0; 2];
        self.fb = [0; 2];
        self.pos = 0;
    }
    #[inline(always)]
    fn step(&mut self) {
        self.b += 1;
        self.pos = self.pos.wrapping_add(1);
        if self.b == HIST { self.h.copy_within(HIST..HIST + PSIZE, 0); self.b = 0; }
    }
    fn fast(&mut self, x: i32, f: usize, da: usize) -> i32 {
        let b = self.b;
        self.h[b + da] = self.last[f];
        if self.pos < 3 { self.last[f] = x; self.fa[f] = x; return x; }
        let pa = self.h[b + da].wrapping_mul(2).wrapping_sub(self.h[b + da - 1]);
        self.last[f] = x.wrapping_add(pa.wrapping_mul(self.ca[f][0]) >> 9);
        if (x ^ pa) > 0 { self.ca[f][0] = self.ca[f][0].wrapping_add(1); } else { self.ca[f][0] = self.ca[f][0].wrapping_sub(1); }
        self.fa[f] = self.fa[f].wrapping_add(self.last[f]);
        self.fa[f]
    }
    #[allow(clippy::too_many_arguments)]
    fn f3800(&mut self, x: i32, f: usize, da: usize, db: usize, start: u32, shift: u32) -> i32 {
        let b = self.b;
        let h = &mut self.h;
        h[b + da] = self.last[f];
        h[b + db] = self.fb[f];
        if self.pos < start {
            let pa = x.wrapping_add(self.fa[f]);
            self.last[f] = x;
            self.fb[f] = x;
            self.fa[f] = pa;
            return pa;
        }
        let d2 = h[b + da];
        let d1 = h[b + da].wrapping_sub(h[b + da - 1]).wrapping_mul(2);
        let d0 = h[b + da].wrapping_add(h[b + da - 2].wrapping_sub(h[b + da - 1]).wrapping_mul(8));
        let d3 = h[b + db].wrapping_mul(2).wrapping_sub(h[b + db - 1]);
        let d4 = h[b + db];
        let ca = &mut self.ca[f];
        let pa = d0.wrapping_mul(ca[0]).wrapping_add(d1.wrapping_mul(ca[1])).wrapping_add(d2.wrapping_mul(ca[2]));
        let s = sg(x);
        ca[0] = ca[0].wrapping_add((((d0 >> 30) & 2) - 1) * s);
        ca[1] = ca[1].wrapping_add((((d1 >> 28) & 8) - 4) * s);
        ca[2] = ca[2].wrapping_add((((d2 >> 28) & 8) - 4) * s);
        let cb = &mut self.cb[f];
        let pb = d3.wrapping_mul(cb[0]).wrapping_sub(d4.wrapping_mul(cb[1]));
        self.last[f] = x.wrapping_add(pa >> 11);
        let s = sg(self.last[f]);
        cb[0] = cb[0].wrapping_add((((d3 >> 29) & 4) - 2) * s);
        cb[1] = cb[1].wrapping_sub((((d4 >> 30) & 2) - 1) * s);
        self.fb[f] = self.last[f].wrapping_add(pb >> shift);
        self.fa[f] = self.fb[f].wrapping_add(self.fa[f].wrapping_mul(31) >> 5);
        self.fa[f]
    }
    fn f3930(&mut self, x: i32, f: usize, da: usize) -> i32 {
        let b = self.b;
        let h = &mut self.h;
        h[b + da] = self.last[f];
        let d0 = h[b + da];
        let d1 = h[b + da].wrapping_sub(h[b + da - 1]);
        let d2 = h[b + da - 1].wrapping_sub(h[b + da - 2]);
        let d3 = h[b + da - 2].wrapping_sub(h[b + da - 3]);
        let ca = &mut self.ca[f];
        let pa = d0.wrapping_mul(ca[0]).wrapping_add(d1.wrapping_mul(ca[1])).wrapping_add(d2.wrapping_mul(ca[2])).wrapping_add(d3.wrapping_mul(ca[3]));
        self.last[f] = x.wrapping_add(pa >> 9);
        self.fa[f] = self.last[f].wrapping_add(self.fa[f].wrapping_mul(31) >> 5);
        let s = sg(x);
        for (c, d) in ca.iter_mut().zip([d0, d1, d2, d3]) { *c = c.wrapping_add(((d < 0) as i32 * 2 - 1) * s); }
        self.fa[f]
    }
}

/// The 3.80–3.92 long filters, run over a whole frame before the predictor.
fn long_high_3800(buf: &mut [i32], order: usize, shift: u32) {
    let len = buf.len();
    if order >= len { return; }
    let mut c = vec![0i32; order];
    let mut dl = vec![0i32; order + 256];
    dl[..order].copy_from_slice(&buf[..order]);
    let mut dp = 0;
    for i in order..len {
        let s = sg(buf[i]);
        let mut dot = 0i32;
        let w = &dl[dp..dp + order];
        for j in 0..order {
            dot = dot.wrapping_add(w[j].wrapping_mul(c[j]));
            if s == 1 { c[j] = c[j].wrapping_add((w[j] >> 31) | 1); } else if s == -1 { c[j] = c[j].wrapping_sub((w[j] >> 31) | 1); }
        }
        buf[i] = buf[i].wrapping_sub(dot >> shift);
        dp += 1;
        dl[dp + order - 1] = buf[i];
        if dp == 256 { dl.copy_within(256..256 + order, 0); dp = 0; }
    }
}

fn long_ehigh_3830(buf: &mut [i32]) {
    let (mut dl, mut c) = ([0i32; 8], [0i32; 8]);
    for v in buf.iter_mut() {
        let s = sg(*v);
        let mut dot = 0i32;
        for j in (0..8).rev() {
            dot = dot.wrapping_add(dl[j].wrapping_mul(c[j]));
            c[j] = c[j].wrapping_add(((dl[j] >> 31) | 1).wrapping_mul(s));
        }
        dl.copy_within(0..7, 1);
        dl[0] = *v;
        *v = v.wrapping_sub(dot >> 9);
    }
}

// ---------- frames

/// CRC-32 (IEEE, reflected) tables for 8 bytes a step.
const CRC: [[u32; 256]; 8] = {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 { c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 }; k += 1; }
        t[0][i] = c;
        i += 1;
    }
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 { t[k][i] = (t[k - 1][i] >> 8) ^ t[0][(t[k - 1][i] & 0xff) as usize]; i += 1; }
        k += 1;
    }
    t
};

fn crc_bytes(mut c: u32, b: &[u8]) -> u32 {
    let mut w8 = b.chunks_exact(8);
    for w in &mut w8 {
        let lo = u32::from_le_bytes([w[0], w[1], w[2], w[3]]) ^ c;
        let hi = u32::from_le_bytes([w[4], w[5], w[6], w[7]]);
        c = CRC[7][(lo & 0xff) as usize] ^ CRC[6][(lo >> 8 & 0xff) as usize] ^ CRC[5][(lo >> 16 & 0xff) as usize] ^ CRC[4][(lo >> 24) as usize]
            ^ CRC[3][(hi & 0xff) as usize] ^ CRC[2][(hi >> 8 & 0xff) as usize] ^ CRC[1][(hi >> 16 & 0xff) as usize] ^ CRC[0][(hi >> 24) as usize];
    }
    for &x in w8.remainder() { c = CRC[0][((c ^ x as u32) & 0xff) as usize] ^ (c >> 8); }
    c
}

/// The frame CRC over its samples as WAV bytes (mode 0); 1: big-endian, 2: signed 8-bit (AIFF sources, in case).
fn crc_of(pcm: &[i32], bits: u32, mode: u8) -> u32 {
    let mut b = Vec::with_capacity(pcm.len() * 3);
    match (bits, mode) {
        (8, 2) => b.extend(pcm.iter().map(|&v| v as u8)),
        (8, _) => b.extend(pcm.iter().map(|&v| v.wrapping_add(128) as u8)),
        (16, 1) => for &v in pcm { b.extend_from_slice(&(v as u16).to_be_bytes()); },
        (16, _) => for &v in pcm { b.extend_from_slice(&(v as u16).to_le_bytes()); },
        (_, 1) => for &v in pcm { b.extend_from_slice(&v.to_be_bytes()[1..]); },
        _ => for &v in pcm { b.extend_from_slice(&v.to_le_bytes()[..3]); },
    }
    crc_bytes(u32::MAX, &b)
}

enum Bad { Data, Crc }

const NORMAL: u8 = 0;
const INTERIM: u8 = 1;
const LIKE_FFMPEG: u8 = 2;

struct Dec {
    ver: u32, level: u32, ch: usize, bits: u32,
    /// How the arithmetic wraps, settled per frame by its CRC and kept for the next: NORMAL (what Monkey's Audio
    /// writes), INTERIM (64-bit, 24-bit files from MAC 5.01 to 8.50) or LIKE_FFMPEG (64-bit rounding, the predictor
    /// chosen by FFmpeg's overflow watch).
    mode: u8,
    /// Whether a frame's CRC has settled `mode` yet
    sure: bool,
    /// LIKE_FFMPEG's watch (24-bit stereo): -1 undecided (decode both ways), 0 32-bit, 1 64-bit predictor
    interim: i8,
    nn: Vec<[Nn; 2]>,
    p32: Box<P32>,
    p64: Box<P64>,
    rice: [Rice; 2],
    d: [Vec<i32>; 2],
    t: [Vec<i32>; 2],
    avx2: bool,
}

impl Dec {
    fn new(h: &Header) -> Dec {
        let fset = (h.level / 1000).clamp(1, 5) as usize - 1;
        #[cfg(target_arch = "x86_64")]
        let avx2 = std::is_x86_feature_detected!("avx2");
        #[cfg(not(target_arch = "x86_64"))]
        let avx2 = false;
        Dec {
            ver: h.ver, level: h.level, ch: h.ch as usize, bits: h.bits,
            mode: NORMAL,
            sure: false,
            interim: if h.bits == 24 { -1 } else { 0 },
            nn: if h.ver >= 3930 { FILTERS[fset].iter().map(|&(o, f)| [Nn::new(o, f), Nn::new(o, f)]).collect() } else { Vec::new() },
            p32: Box::new(P32 { h: [0; HIST + PSIZE], b: 0, last: [0; 2], fa: [0; 2], fb: [0; 2], ca: [[0; 4]; 2], cb: [[0; 5]; 2], pos: 0 }),
            p64: Box::new(P64 { h: [0; HIST + PSIZE], b: 0, last: [0; 2], fa: [0; 2], fb: [0; 2], ca: [[0; 4]; 2], cb: [[0; 5]; 2] }),
            rice: [Rice { k: 10, ksum: 16 << 10 }; 2],
            d: [Vec::new(), Vec::new()],
            t: [Vec::new(), Vec::new()],
            avx2,
        }
    }

    /// One frame (its words byte-swapped to stream order) appended to `out` as interleaved samples cut to the bit
    /// depth. On damage, `out` keeps the whole passes decoded before it. `short`: cut off by the end of the file.
    fn frame(&mut self, data: &[u8], skip: u32, blocks: usize, out: &mut Vec<i32>, short: bool) -> Result<(), Bad> {
        let start = out.len();
        // without a CRC (before 3.90) there's nothing to choose by
        if self.ver < 3900 { return self.frame_as(data, skip, blocks, out); }
        // a frame without its CRC can't choose: until one has, decode it the way FFmpeg does
        let prev = self.mode;
        let first = if short && !self.sure { LIKE_FFMPEG } else { prev };
        let tries: &[u8] = if self.bits == 24 { &[NORMAL, INTERIM, LIKE_FFMPEG] } else { &[NORMAL, LIKE_FFMPEG] };
        let watch = self.interim;
        let mut r = Err(Bad::Crc);
        for m in std::iter::once(first).chain(tries.iter().copied().filter(|&m| m != first)) {
            out.truncate(start);
            self.mode = m;
            self.interim = watch;
            r = self.frame_as(data, skip, blocks, out);
            if !matches!(r, Err(Bad::Crc)) { break; }
        }
        if r.is_ok() { self.sure = true; } else { self.mode = prev; self.interim = watch; }
        r
    }

    fn frame_as(&mut self, data: &[u8], skip: u32, blocks: usize, out: &mut Vec<i32>) -> Result<(), Bad> {
        let ver = self.ver;
        if blocks == 0 || (ver < 3930 && blocks > 73728) { return Err(Bad::Data); }
        let be32 = |p: usize| data.get(p..p + 4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]));
        let mut rc = Rc { d: data, p: 0, low: 0, range: 0, help: 0, buf: 0, err: false };
        let mut bits = Bits { d: data, pos: 0, over: false };
        let mut flags = 0u32;
        let mut crc;
        if ver >= 3900 {
            if skip > 3 { return Err(Bad::Data); }
            let mut p = skip as usize;
            if data.len() < p + 6 { return Err(Bad::Data); }
            crc = be32(p).ok_or(Bad::Data)?;
            p += 4;
            if crc & 0x8000_0000 != 0 {
                crc &= 0x7fff_ffff;
                if data.len() < p + 6 { return Err(Bad::Data); }
                flags = be32(p).ok_or(Bad::Data)?;
                p += 4;
            }
            rc.p = p + 1; // the first byte is unused
            rc.start();
        } else {
            bits.pos = if ver > 3800 { skip as usize * 8 } else { skip as usize };
            crc = bits.get(32);
            if ver > 3820 && crc & 0x8000_0000 != 0 {
                crc &= 0x7fff_ffff;
                if data.len() < 6 { return Err(Bad::Data); }
                flags = be32(0).ok_or(Bad::Data)?;
            }
        }
        self.rice = [Rice { k: 10, ksum: 16 << 10 }; 2];
        self.p32.reset(ver, self.level);
        self.p64.reset();
        for f in &mut self.nn { f[0].reset(); f[1].reset(); }

        let start = out.len();
        let per = if ver >= 3930 { CHUNK } else { blocks };
        for c in 0..2 {
            if self.d[c].len() < per { self.d[c].resize(per, 0); }
            if self.bits == 24 && self.t[c].len() < per { self.t[c].resize(per, 0); }
        }
        let mono = self.ch == 1 || flags & 4 != 0;
        let mut done = 0;
        while done < blocks {
            let n = per.min(blocks - done);
            self.d[0][..n].fill(0);
            self.d[1][..n].fill(0);
            if mono {
                if flags & 3 == 0 {
                    if !self.entropy(&mut rc, &mut bits, true, n) { return Err(Bad::Data); }
                    self.predict(n, false);
                }
                if self.ch == 2 { let (a, b) = self.d.split_at_mut(1); b[0][..n].copy_from_slice(&a[0][..n]); }
            } else if flags & 3 != 3 {
                if !self.entropy(&mut rc, &mut bits, false, n) { return Err(Bad::Data); }
                self.predict(n, true);
                let [d0, d1] = &mut self.d;
                for (x, y) in d0[..n].iter_mut().zip(&mut d1[..n]) {
                    let l = y.wrapping_sub(*x / 2);
                    *y = l.wrapping_add(*x);
                    *x = l;
                }
            }
            let sh = 32 - self.bits;
            if self.ch == 2 {
                for i in 0..n { out.push(self.d[0][i] << sh >> sh); out.push(self.d[1][i] << sh >> sh); }
            } else {
                out.extend(self.d[0][..n].iter().map(|&v| v << sh >> sh));
            }
            done += n;
        }
        if ver >= 3900 {
            let pcm = &out[start..];
            if (!crc_of(pcm, self.bits, 0) >> 1) != crc && (!crc_of(pcm, self.bits, 1) >> 1) != crc && (self.bits != 8 || (!crc_of(pcm, 8, 2) >> 1) != crc) {
                return Err(Bad::Crc);
            }
        }
        Ok(())
    }

    /// Residuals for `n` blocks into d[0] (and d[1]); false on damage.
    fn entropy(&mut self, rc: &mut Rc, b: &mut Bits, mono: bool, n: usize) -> bool {
        let ver = self.ver;
        let [ry, rx] = &mut self.rice;
        let [d0, d1] = &mut self.d;
        let (d0, d1) = (&mut d0[..n], &mut d1[..n]);
        if ver < 3860 {
            if !arr0000(b, d0, ry) || (!mono && !arr0000(b, d1, rx)) { return false; }
        } else if ver < 3900 {
            for v in d0.iter_mut() { match val3860(b, ry, ver) { Some(x) => *v = x, None => return false } }
            if !mono { for v in d1.iter_mut() { match val3860(b, rx, ver) { Some(x) => *v = x, None => return false } } }
            if b.over { return false; }
        } else if ver < 3930 {
            for v in d0.iter_mut() { *v = val3900(rc, ry, ver); }
            if !mono {
                // the second channel restarts the range coder one byte back
                rc.norm();
                rc.p = rc.p.saturating_sub(1);
                rc.start();
                for v in d1.iter_mut() { *v = val3900(rc, rx, ver); }
            }
        } else if ver < 3990 {
            if mono { for v in d0.iter_mut() { *v = val3900(rc, ry, ver); } } else {
                for (y, x) in d0.iter_mut().zip(d1.iter_mut()) { *y = val3900(rc, ry, ver); *x = val3900(rc, rx, ver); }
            }
        } else if mono {
            for v in d0.iter_mut() { *v = val3990(rc, ry); }
        } else {
            for (y, x) in d0.iter_mut().zip(d1.iter_mut()) { *y = val3990(rc, ry); *x = val3990(rc, rx); }
        }
        !rc.err
    }

    fn predict(&mut self, n: usize, stereo: bool) {
        let ver = self.ver;
        if ver < 3930 { return self.pred3800(n, stereo); }
        let new = ver >= 3980;
        let wide = self.mode != NORMAL;
        let [d0, d1] = &mut self.d;
        for f in &mut self.nn {
            if stereo { Nn::run2(f, &mut d0[..n], &mut d1[..n], new, wide, self.avx2); } else { f[0].run(&mut d0[..n], new, wide, self.avx2); }
        }
        let [d0, d1] = &mut self.d;
        if ver < 3950 {
            let p = &mut *self.p32;
            for i in 0..n {
                if stereo {
                    let (x, y) = (d0[i], d1[i]);
                    d0[i] = p.f3930(y, 0, YDA);
                    d1[i] = p.f3930(x, 1, XDA);
                } else {
                    d0[i] = p.f3930(d0[i], 0, YDA);
                }
                p.step();
            }
        } else if stereo {
            self.pred3950_stereo(n);
        } else {
            let p = &mut *self.p64;
            let wide = self.mode == INTERIM;
            for v in d0[..n].iter_mut() { *v = p.mono(*v, wide); }
        }
    }

    /// 3.95+ stereo. 24-bit audio was coded with 32-bit or 64-bit prediction depending on the encoder; until it
    /// shows, each pass is decoded both ways and the one that leaves 24 bits is dropped.
    fn pred3950_stereo(&mut self, n: usize) {
        if self.mode != LIKE_FFMPEG {
            // one way through: 32-bit, or 64-bit in interim mode
            let wide = self.mode == INTERIM;
            let p = &mut *self.p64;
            let [a, b] = &mut self.d;
            for i in 0..n {
                let a0 = p.upd(a[i], 0, YDA, YDB, YAA, YAB, wide);
                let a1 = p.upd(b[i], 1, XDA, XDB, XAA, XAB, wide);
                a[i] = a0;
                b[i] = a1;
                p.step();
            }
            return;
        }
        let both = self.interim == -1;
        let mut alt = if both {
            for c in 0..2 { let (d, t) = (&self.d[c], &mut self.t[c]); t[..n].copy_from_slice(&d[..n]); }
            Some(self.p64.clone())
        } else { None };
        let mut interim = self.interim;
        for pass in 0..if both { 2 } else { 1 } {
            let wide = interim > 0 || pass == 1;
            let (p, [a, b]) = match (pass, alt.as_mut()) {
                (1, Some(q)) => (&mut **q, &mut self.t),
                _ => (&mut *self.p64, &mut self.d),
            };
            for i in 0..n {
                let a0 = p.upd(a[i], 0, YDA, YDB, YAA, YAB, wide);
                let a1 = p.upd(b[i], 1, XDA, XDB, XAA, XAB, wide);
                a[i] = a0;
                b[i] = a1;
                if both {
                    let l = a1.wrapping_sub(a0 / 2);
                    let r = l.wrapping_add(a0);
                    let nabs = |v: i32| if v > 0 { -v } else { v };
                    if nabs(l).min(nabs(r)) < -(1 << 23) { interim = (!wide) as i8; break; }
                }
                p.step();
            }
        }
        self.interim = interim;
        if both && interim > 0 {
            if let Some(q) = alt { self.p64 = q; }
            for c in 0..2 { let (d, t) = (&mut self.d[c], &self.t[c]); d[..n].copy_from_slice(&t[..n]); }
        }
    }

    fn pred3800(&mut self, n: usize, stereo: bool) {
        let (ver, level) = (self.ver, self.level);
        let (mut start, mut shift) = (4u32, 10u32);
        let chans = if stereo { 2 } else { 1 };
        if level == 3000 {
            start = 16;
            for c in 0..chans { long_high_3800(&mut self.d[c][..n], 16, 9); }
        } else if level == 4000 {
            let (mut order, mut sh2) = (128usize, 11u32);
            if ver >= 3830 {
                order = 256;
                shift += 1;
                sh2 += 1;
                for c in 0..chans { if n > order { long_ehigh_3830(&mut self.d[c][order..n]); } }
            }
            start = order as u32;
            for c in 0..chans { long_high_3800(&mut self.d[c][..n], order, sh2); }
        }
        let fast = level == 1000;
        let p = &mut *self.p32;
        let [d0, d1] = &mut self.d;
        for i in 0..n {
            if stereo {
                let (x, y) = (d0[i], d1[i]);
                if fast {
                    d0[i] = p.fast(y, 0, YDA);
                    d1[i] = p.fast(x, 1, XDA);
                } else {
                    d0[i] = p.f3800(y, 0, YDA, YDB, start, shift);
                    d1[i] = p.f3800(x, 1, XDA, XDB, start, shift);
                }
            } else {
                d0[i] = if fast { p.fast(d0[i], 0, YDA) } else { p.f3800(d0[i], 0, YDA, YDB, start, shift) };
            }
            p.step();
        }
    }
}

// ---------- the stream

struct Ape { f: File, h: Header, dec: Dec, next: usize, pcm: Vec<i32>, pos: usize, drop: u64, raw: Vec<u8>, end: bool, scale: f32 }

impl Ape {
    /// The next frame into `pcm`; false when there is none.
    fn load(&mut self) -> bool {
        if self.end || self.next >= self.h.frames.len() { return false; }
        let fr = &self.h.frames[self.next];
        self.next += 1;
        self.pcm.clear();
        self.pos = 0;
        let ch = self.h.ch as usize;
        let blocks = fr.blocks as usize;
        if blocks == 0 { self.end = true; return false; }
        // what the frame can need at most: bigger is a damaged table (or the last frame running into the tags)
        let cap = (blocks * ch * (self.h.bits as usize / 8 + 2) + 65536) as i64;
        let want = fr.size.min(cap);
        let ok = want > 0 && read_at(&mut self.f, fr.pos, want as u64, &mut self.raw);
        let short = !ok || (self.raw.len() as i64) < want;
        if want > 0 {
            let n = self.raw.len() & !3;
            self.raw.truncate(n);
            for w in self.raw.chunks_exact_mut(4) { w.reverse(); }
            // the older decoders read two bytes past the frame
            if self.h.ver < 3950 { self.raw.extend_from_slice(&[0, 0]); }
        }
        let r = if want > 0 { self.dec.frame(&self.raw, fr.skip, blocks, &mut self.pcm, short) } else { Err(Bad::Data) };
        match r {
            Ok(()) => {}
            // cut short by the end of the file: what decoded, then the end
            Err(Bad::Data) if short => self.end = true,
            Err(Bad::Crc) if short => { self.pcm.clear(); self.end = true; }
            // damaged: a frame of silence, and on with the next
            Err(_) => { self.pcm.clear(); self.pcm.resize(blocks * ch, 0); }
        }
        true
    }
}

impl Stream for Ape {
    fn rate(&self) -> u32 { self.h.rate }
    fn channels(&self) -> u16 { self.h.ch as u16 }
    fn bits(&self) -> u16 { self.h.bits as u16 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        let ch = self.h.ch as usize;
        loop {
            // the frames before a seek's target, decoded with their frame and dropped
            if self.drop > 0 {
                let k = (self.drop as usize).min((self.pcm.len() - self.pos) / ch);
                self.pos += k * ch;
                self.drop -= k as u64;
            }
            let left = self.pcm.len() - self.pos;
            if left > 0 {
                let k = left.min(OUT_MAX * ch);
                out.extend(self.pcm[self.pos..self.pos + k].iter().map(|&v| v as f32 * self.scale));
                self.pos += k;
                return true;
            }
            if !self.load() { return false; }
        }
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let h = parse(&mut f)?;
    playable(&h)?;
    let want = ((at * h.rate as f64).round().max(0.0) as u64).min(h.total);
    let idx = (want / h.bpf as u64) as usize;
    let drop = want - idx as u64 * h.bpf as u64;
    let dec = Dec::new(&h);
    let scale = 1.0 / (1u32 << (h.bits - 1)) as f32;
    let next = idx.min(h.frames.len());
    Ok((Box::new(Ape { f, h, dec, next, pcm: Vec::new(), pos: 0, drop, raw: Vec::new(), end: false, scale }), want))
}

pub fn probe(path: &Path) -> Option<Info> {
    let mut f = File::open(path).ok()?;
    let h = parse(&mut f).ok()?;
    playable(&h).ok()?;
    let mut i = Info { secs: h.total as f64 / h.rate as f64, ..Default::default() };
    if !tags::apev2(path, &mut i) { tags::id3v1(path, &mut i); }
    if h.id3v2 { tags::id3v2_at(path, 0, &mut i); }
    Some(i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_check_value() {
        assert_eq!(!crc_bytes(u32::MAX, b"123456789"), 0xCBF4_3926);
        assert_eq!(!crc_bytes(u32::MAX, b"The quick brown fox jumps over the lazy dog"), 0x414F_A339);
    }

    /// The NN filters alone, ns per sample by order (cargo test --release -- --ignored nn_speed).
    #[test]
    #[ignore]
    fn nn_speed() {
        let mut seed = 5u32;
        let src: Vec<i32> = (0..1 << 20).map(|_| { seed = seed.wrapping_mul(1664525).wrapping_add(1013904223); (seed as i32) >> 20 }).collect();
        for (o, fr) in [(16, 11), (32, 10), (64, 11), (256, 13), (1280, 15)] {
            for avx2 in [false, true] {
                let mut f = Nn::new(o, fr);
                let mut d = src.clone();
                let t = std::time::Instant::now();
                f.run(&mut d, true, false, avx2 && std::is_x86_feature_detected!("avx2"));
                println!("NN order {o} avx2 {avx2}: {:.1} ns/sample (checksum {})", t.elapsed().as_nanos() as f64 / d.len() as f64, d.iter().fold(0i32, |a, &v| a.wrapping_add(v)));
            }
        }
    }

    /// APE_PROBE="a.ape;b.ape": what probe reads.
    #[test]
    #[ignore]
    fn probe_files() {
        let Ok(list) = std::env::var("APE_PROBE") else { return };
        for p in list.split(';').filter(|s| !s.is_empty()) {
            match probe(Path::new(p)) {
                Some(i) => println!("PROBE {}: {:.6}s title={:?} artist={:?} album={:?} year={:?} track={} art={:?}", Path::new(p).file_name().unwrap().to_string_lossy(), i.secs, i.title, i.artist, i.album, i.year, i.track, i.art.as_ref().map(|a| a.len())),
                None => println!("PROBE {p}: None"),
            }
        }
    }

    /// APE_FUZZ="a.ape;b.ape": cut and damaged copies decode to the end without panicking or hanging.
    #[test]
    #[ignore]
    fn fuzz() {
        let Ok(list) = std::env::var("APE_FUZZ") else { return };
        let tmp = std::env::temp_dir().join(format!("ape_fuzz_{}", std::process::id()));
        let mut seed = 99u32;
        let mut rnd = move || { seed = seed.wrapping_mul(1664525).wrapping_add(1013904223); seed };
        let (mut runs, mut worst) = (0, 0f64);
        for p in list.split(';').filter(|s| !s.is_empty()) {
            let orig = std::fs::read(p).unwrap();
            let mut variants: Vec<Vec<u8>> = Vec::new();
            for k in 1..24 { variants.push(orig[..orig.len() * k / 24].to_vec()); } // cuts, header included
            for len in [0, 3, 30, 60, 90] { variants.push(orig[..len.min(orig.len())].to_vec()); }
            for _ in 0..40 {
                let mut v = orig.clone();
                let hits = 1 + rnd() % 8;
                for _ in 0..hits { let i = rnd() as usize % v.len(); v[i] = rnd() as u8; } // anywhere: header, table, audio
                variants.push(v);
            }
            for v in variants {
                std::fs::write(&tmp, &v).unwrap();
                let t = std::time::Instant::now();
                let _ = probe(&tmp);
                for at in [0.0, 1.7] {
                    if let Ok((mut s, _)) = open(&tmp, at) {
                        let mut out = Vec::new();
                        let mut n = 0u64;
                        while { out.clear(); s.read(&mut out) } { n += out.len() as u64; assert!(out.len() <= OUT_MAX * 2 && n < 1 << 34); }
                    }
                }
                worst = worst.max(t.elapsed().as_secs_f64());
                runs += 1;
            }
        }
        let _ = std::fs::remove_file(&tmp);
        println!("FUZZ {runs} damaged files decoded, slowest {:.3}s", worst);
    }

    /// APE_BENCH="a.ape;b.ape": decode speed in-process, x realtime (cargo test --release -- --ignored bench).
    #[test]
    #[ignore]
    fn bench() {
        let Ok(list) = std::env::var("APE_BENCH") else { return };
        for p in list.split(';').filter(|s| !s.is_empty()) {
            let path = Path::new(p);
            let Ok(mut f) = File::open(path) else { continue };
            let Ok(h) = parse(&mut f) else { continue };
            let (mut frames, mut runs) = (0u64, 0u32);
            let t = std::time::Instant::now();
            while runs < 3 || t.elapsed().as_secs_f64() < 2.0 {
                let Ok((mut s, _)) = open(path, 0.0) else { break };
                let mut v = Vec::new();
                while { v.clear(); s.read(&mut v) } { frames += (v.len() / h.ch as usize) as u64; }
                runs += 1;
            }
            let secs = t.elapsed().as_secs_f64();
            println!("BENCH {} v{} level {} {}-bit {}ch: {:.1}x realtime", path.file_name().unwrap().to_string_lossy(), h.ver, h.level, h.bits, h.ch, frames as f64 / h.rate as f64 / secs);
        }
    }

    #[test]
    fn simd_matches_scalar() {
        let mut seed = 12345u32;
        let mut rnd = || { seed = seed.wrapping_mul(1664525).wrapping_add(1013904223); (seed >> 16) as i16 };
        for &o in &[16usize, 32, 256, 1280] {
            let c0: Vec<i16> = (0..o).map(|_| rnd()).collect();
            let x: Vec<i16> = (0..o).map(|_| rnd()).collect();
            let a: Vec<i16> = (0..o).map(|_| rnd() >> 10).collect();
            for m in [-1, 0, 1] {
                let (mut c1, mut c2) = (c0.clone(), c0.clone());
                let s1 = dot_scalar(&mut c1, &x, &a, m);
                let s2 = unsafe { simd::dot_sse2(&mut c2, &x, &a, m) };
                assert_eq!((s1, &c1), (s2, &c2));
                if std::is_x86_feature_detected!("avx2") {
                    let mut c3 = c0.clone();
                    let s3 = unsafe { simd::dot_avx2(&mut c3, &x, &a, m) };
                    assert_eq!((s1, &c1), (s3, &c3));
                }
            }
        }
    }

    // ---- a small 3.99 encoder (NORMAL arithmetic), to make test files for what no sample covers

    struct Re { out: Vec<u8>, low: u32, range: u32, buf: u32, help: u32 }
    impl Re {
        fn new() -> Re { Re { out: Vec::new(), low: 0, range: 1 << 31, buf: 0, help: 0 } }
        fn shift(&mut self) {
            if self.low < 0xff << 23 {
                self.out.push(self.buf as u8);
                for _ in 0..self.help { self.out.push(0xff); }
                self.help = 0;
                self.buf = self.low >> 23;
            } else if self.low & 1 << 31 != 0 {
                self.out.push((self.buf + 1) as u8);
                for _ in 0..self.help { self.out.push(0); }
                self.help = 0;
                self.buf = (self.low >> 23) & 0xff;
            } else {
                self.help += 1;
            }
            self.range = self.range.wrapping_shl(8);
            self.low = (self.low << 8) & 0x7fff_ffff;
        }
        fn norm(&mut self) { while self.range <= 1 << 23 { self.shift(); } }
        fn freq(&mut self, sy: u32, lt: u32, tot: u32) { self.norm(); let r = self.range / tot; self.low += r * lt; self.range = r * sy; }
        fn sh(&mut self, sy: u32, lt: u32, s: u32) { self.norm(); let r = self.range >> s; self.low += r * lt; self.range = r * sy; }
        fn finish(mut self) -> Vec<u8> {
            self.norm();
            for _ in 0..5 { self.shift(); }
            self.out.push(self.buf as u8);
            for _ in 0..self.help { self.out.push(0xff); }
            self.out
        }
    }

    fn put3990(e: &mut Re, r: &mut Rice, v: i32) {
        let x = if v > 0 { (2 * v as i64 - 1) as u32 } else { (-2 * v as i64) as u32 };
        let pivot = (r.ksum >> 5).max(1);
        let (over, base) = (x / pivot, x % pivot);
        if over < 21 { e.sh(DIFF_3980[over as usize] as u32, COUNTS_3980[over as usize] as u32, 16); }
        else if over < 63 { e.sh(1, over + 65472, 16); }
        else { e.sh(1, 65535, 16); e.sh(1, over >> 16, 16); e.sh(1, over & 0xffff, 16); }
        if pivot < 0x10000 { e.freq(1, base, pivot); } else {
            let mut bb = 0;
            while pivot >> bb > 0xffff { bb += 1; }
            e.freq(1, base >> bb, (pivot >> bb) + 1);
            e.freq(1, base & ((1 << bb) - 1), 1 << bb);
        }
        update_rice(r, x);
    }

    /// The inverse of Nn::run (3.98+ adaption, 32-bit rounding): filter outputs in, filter inputs out.
    fn nn_enc(f: &mut Nn, d: &mut [i32]) {
        let (o, frac) = (f.order, f.frac);
        let round = 1i32 << (frac - 1);
        for v in d.iter_mut() {
            let res = *v;
            let p = f.p;
            let (xw, aw) = (f.x[p..p + o].to_vec(), f.a[p..p + o].to_vec());
            let dot = dot_scalar(f.c(), &xw, &aw, 0);
            let x = res.wrapping_sub(dot.wrapping_add(round) >> frac);
            let m = sg(x) as i16;
            for (c, a) in f.c().iter_mut().zip(&aw) { *c = c.wrapping_add(m.wrapping_mul(*a)); }
            *v = x;
            f.x[p + o] = res.clamp(-32768, 32767) as i16;
            let ab = res.unsigned_abs();
            let avg = f.avg;
            f.a[p + o] = if ab == 0 { 0 } else { (sg(res) * (8 << ((ab as u64 > avg as u64 * 3) as u32 + (ab > avg.wrapping_add(avg / 3)) as u32))) as i16 };
            f.avg = avg.wrapping_add((ab.wrapping_sub(avg) as i32 / 16) as u32);
            f.a[p + o - 1] >>= 1;
            f.a[p + o - 2] >>= 1;
            f.a[p + o - 8] >>= 1;
            f.p = p + 1;
            if f.p == NN_HIST { f.x.copy_within(NN_HIST..NN_HIST + o, 0); f.a.copy_within(NN_HIST..NN_HIST + o, 0); f.p = 0; }
        }
    }

    /// One frame's stream bytes (padded to whole words). `pcm`: per channel. flags: 3 silence, 4 pseudo-stereo.
    fn enc_frame(pcm: &[Vec<i32>], level: u32, bits: u32, flags: u32) -> Vec<u8> {
        let (ch, n) = (pcm.len(), pcm[0].len());
        let inter: Vec<i32> = (0..n).flat_map(|i| (0..ch).map(move |c| (i, c))).map(|(i, c)| pcm[c][i]).collect();
        let crc = !crc_of(&inter, bits, 0) >> 1;
        let mut out = Vec::new();
        if flags != 0 { out.extend((crc | 0x8000_0000).to_be_bytes()); out.extend(flags.to_be_bytes()); } else { out.extend(crc.to_be_bytes()); }
        let mut e = Re::new();
        if flags & 3 != 3 {
            let mono = ch == 1 || flags & 4 != 0;
            let mut t: Vec<Vec<i32>> = if mono { vec![pcm[0].clone()] } else {
                let s: Vec<i32> = (0..n).map(|i| pcm[1][i].wrapping_sub(pcm[0][i])).collect();
                let m: Vec<i32> = (0..n).map(|i| pcm[0][i].wrapping_add(s[i] / 2)).collect();
                vec![s, m]
            };
            let mut p = P64 { h: [0; HIST + PSIZE], b: 0, last: [0; 2], fa: [0; 2], fb: [0; 2], ca: [[0; 4]; 2], cb: [[0; 5]; 2] };
            p.reset();
            for i in 0..n {
                if mono {
                    let o = p.clone().mono(0, false);
                    let r = t[0][i].wrapping_sub(o);
                    assert_eq!(p.mono(r, false), t[0][i]);
                    t[0][i] = r;
                } else {
                    let o = p.clone().upd(0, 0, YDA, YDB, YAA, YAB, false);
                    let r0 = t[0][i].wrapping_sub(o);
                    assert_eq!(p.upd(r0, 0, YDA, YDB, YAA, YAB, false), t[0][i]);
                    let o = p.clone().upd(0, 1, XDA, XDB, XAA, XAB, false);
                    let r1 = t[1][i].wrapping_sub(o);
                    assert_eq!(p.upd(r1, 1, XDA, XDB, XAA, XAB, false), t[1][i]);
                    t[0][i] = r0;
                    t[1][i] = r1;
                    p.step();
                }
            }
            for &(o, fr) in FILTERS[(level / 1000 - 1) as usize].iter().rev() {
                for c in t.iter_mut() { let mut f = Nn::new(o, fr); nn_enc(&mut f, c); }
            }
            let mut rice = [Rice { k: 10, ksum: 16 << 10 }; 2];
            for i in 0..n { for c in 0..t.len() { put3990(&mut e, &mut rice[c], t[c][i]); } }
        }
        out.extend(e.finish());
        out.extend([0u8; 4]);
        while out.len() % 4 != 0 { out.push(0); }
        out
    }

    fn apev2(items: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (k, v, fl) in items { body.extend((v.len() as u32).to_le_bytes()); body.extend(fl.to_le_bytes()); body.extend(k.as_bytes()); body.push(0); body.extend(*v); }
        let mut t = body.clone();
        t.extend(b"APETAGEX");
        for x in [2000u32, body.len() as u32 + 32, items.len() as u32, 0] { t.extend(x.to_le_bytes()); }
        t.extend([0u8; 8]);
        t
    }

    #[allow(clippy::too_many_arguments)]
    fn write_ape(path: &Path, pcm: &[Vec<i32>], rate: u32, bits: u32, level: u32, bpf: usize, frame_flags: &dyn Fn(usize) -> u32, tag: &[u8]) {
        let (ch, n) = (pcm.len(), pcm[0].len());
        let nf = n.div_ceil(bpf);
        let mut frames = Vec::new();
        for k in 0..nf {
            let part: Vec<Vec<i32>> = pcm.iter().map(|c| c[k * bpf..((k + 1) * bpf).min(n)].to_vec()).collect();
            let mut fb = enc_frame(&part, level, bits, frame_flags(k));
            for w in fb.chunks_exact_mut(4) { w.reverse(); }
            frames.push(fb);
        }
        let first = 52 + 24 + nf * 4;
        let data: usize = frames.iter().map(|f| f.len()).sum();
        let mut f = Vec::new();
        f.extend(b"MAC ");
        f.extend(3990u16.to_le_bytes());
        f.extend(0u16.to_le_bytes());
        for x in [52u32, 24, nf as u32 * 4, 0, data as u32, 0, 0] { f.extend(x.to_le_bytes()); }
        f.extend([0u8; 16]);
        f.extend((level as u16).to_le_bytes());
        f.extend(32u16.to_le_bytes());
        for x in [bpf as u32, (n - (nf - 1) * bpf) as u32, nf as u32] { f.extend(x.to_le_bytes()); }
        f.extend((bits as u16).to_le_bytes());
        f.extend((ch as u16).to_le_bytes());
        f.extend(rate.to_le_bytes());
        let mut at = first;
        for fr in &frames { f.extend((at as u32).to_le_bytes()); at += fr.len(); }
        for fr in &frames { f.extend(fr); }
        f.extend(tag);
        std::fs::write(path, f).unwrap();
    }

    fn signal(n: usize, ch: usize, bits: u32, seed: u32, loud: bool) -> Vec<Vec<i32>> {
        let full = (1i64 << (bits - 1)) as f64;
        let mut s = seed;
        let mut rnd = move || { s = s.wrapping_mul(1664525).wrapping_add(1013904223); (s >> 8) as f64 / (1u32 << 24) as f64 - 0.5 };
        let mut out = vec![vec![0i32; n]; ch];
        let tau = 2.0 * std::f64::consts::PI;
        for i in 0..n {
            let t = i as f64 / 44100.0;
            let env = 0.5 + 0.45 * (tau * 0.37 * t).sin();
            for (c, o) in out.iter_mut().enumerate() {
                let mut v = 0.45 * (tau * (220.0 + 90.0 * c as f64 + 400.0 * t) * t).sin() + 0.2 * (tau * (3100.0 + 17.0 * c as f64) * t).sin() + 0.08 * rnd();
                v *= env;
                if loud && (i / 7000) % 3 == 1 { v *= 2.5; } // driven into clipping
                o[i] = (v * full).round().clamp(-full, full - 1.0) as i32;
            }
        }
        out
    }

    /// APE_GEN=<dir>: writes gen-*.ape plus their PCM (.pcm.s32: s32le interleaved, sample << (32 - bits)), and
    /// checks this decoder against each.
    #[test]
    #[ignore]
    fn gen() {
        let Ok(dir) = std::env::var("APE_GEN") else { return };
        let dir = Path::new(&dir);
        let mut cases: Vec<(u32, u32, usize, bool, bool)> = Vec::new(); // level, bits, channels, loud, flagged frames
        for level in [1000, 2000, 3000, 4000, 5000] {
            cases.push((level, 16, 2, false, false));
            cases.push((level, 24, 2, false, false));
            cases.push((level, 16, 1, false, false));
        }
        cases.extend([(2000, 8, 2, false, false), (4000, 8, 1, false, false), (5000, 24, 1, false, false), (3000, 16, 2, true, false), (5000, 24, 2, true, false), (2000, 16, 2, false, true), (5000, 24, 2, false, true)]);
        for (k, &(level, bits, ch, loud, special)) in cases.iter().enumerate() {
            let (bpf, n) = (40000, 104_321);
            let mut pcm = signal(n, ch, bits, 777 + k as u32, loud);
            // flagged: frame 1 digital silence (flag 3), frame 2 left == right (flag 4)
            if special {
                for c in pcm.iter_mut() { c[bpf..2 * bpf].fill(0); }
                let l = pcm[0][2 * bpf..].to_vec();
                pcm[1][2 * bpf..].copy_from_slice(&l);
            }
            let flags = move |f: usize| if special && f == 1 { 3 } else if special && f == 2 { 4 } else { 0 };
            let name = format!("gen-c{level}-{bits}b-{ch}ch{}{}", if loud { "-loud" } else { "" }, if special { "-flags" } else { "" });
            let title = format!("{name} title");
            let track = format!("{}/30", k + 1);
            let tag = apev2(&[("Title", title.as_bytes(), 0), ("Artist", b"Grovr Test", 0), ("Album", b"APE Gen", 0), ("Track", track.as_bytes(), 0), ("Year", b"2026", 0), ("Cover Art (Front)", b"c.jpg\0\xff\xd8\xff\xe0fakejpeg", 2)]);
            let path = dir.join(format!("{name}.ape"));
            write_ape(&path, &pcm, 44100, bits, level, bpf, &flags, &tag);
            let mut raw = Vec::new();
            for i in 0..n { for c in pcm.iter() { raw.extend(((c[i] as u32) << (32 - bits)).to_le_bytes()); } }
            std::fs::write(dir.join(format!("{name}.pcm.s32")), raw).unwrap();
            let (mut s, _) = open(&path, 0.0).unwrap();
            let mut got = Vec::new();
            while s.read(&mut got) {}
            let want: Vec<f32> = (0..n).flat_map(|i| pcm.iter().map(move |c| c[i] as f32 / (1u32 << (bits - 1)) as f32)).collect();
            let bad = got.iter().zip(&want).filter(|(a, b)| a != b).count();
            println!("GEN {name}: {} frames, {} differ, length ok {}", got.len() / ch, bad, got.len() == want.len());
            assert!(bad == 0 && got.len() == want.len());
        }
    }
}
