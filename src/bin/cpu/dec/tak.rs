//! TAK (Tom's lossless Audio Kompressor) 2.x, Grovr's own decoder, written from the format as FFmpeg's reverse-engineered
//! decoder documents it. A file is "tBaK", metadata blocks (stream info, the last frame's position, the wave header, …,
//! each with a CRC-24), an end block, then frames: a CRC'd header (sync 0xA0FF, flags, frame number, the last frame's
//! sample count, optionally the stream info again), then per channel a warm-up sample, a cumulative-sum ("LPC") mode and
//! up to 8 subframes, each a block of Rice-like coded residuals optionally run through an adaptive lattice predictor
//! (order 4…256); then inter-channel decorrelation (stereo: 7 modes, multichannel: a per-pair list), a CRC-24 over the
//! frame. Bits are read LSB first. Seeking finds the frame by its header (frame number × the fixed frame length),
//! bisecting the file; tags are APEv2 at the end.
use super::{tags, Info, Stream};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub const EXTS: &[&str] = &["tak"];

const MAX_CH: usize = 16;
const CHUNK: usize = 1 << 16;

// ---------- CRC-24 (OpenPGP's: poly 0x864CFB, init 0xB704CE), stored little-endian right after the bytes it covers

const CRC_T: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u32) << 16;
        let mut j = 0;
        while j < 8 {
            c <<= 1;
            if c & 0x100_0000 != 0 { c ^= 0x186_4CFB; }
            j += 1;
        }
        t[i] = c & 0xFF_FFFF;
        i += 1;
    }
    t
};
fn crc24(d: &[u8]) -> u32 {
    let mut c = 0xB7_04CEu32;
    for &b in d { c = ((c << 8) & 0xFF_FFFF) ^ CRC_T[(((c >> 16) as u8) ^ b) as usize]; }
    c
}
/// Whether the last 3 bytes of `d` are the CRC of the bytes before them.
fn crc_ok(d: &[u8]) -> bool {
    let n = d.len();
    n >= 3 && crc24(&d[..n - 3]) == (d[n - 3] as u32 | (d[n - 2] as u32) << 8 | (d[n - 1] as u32) << 16)
}

// ---------- the bit reader: LSB first; past the end it reads zeros (the caller checks the position afterwards)

struct Bits<'a> { d: &'a [u8], pos: usize }
impl Bits<'_> {
    /// At least the next 57 bits, the next one lowest.
    #[inline(always)]
    fn peek(&self) -> u64 {
        let i = self.pos >> 3;
        let w = match self.d.get(i..i + 8) {
            Some(s) => u64::from_le_bytes(s.try_into().unwrap()),
            None => {
                let mut t = [0u8; 8];
                if i < self.d.len() { t[..self.d.len() - i].copy_from_slice(&self.d[i..]); }
                u64::from_le_bytes(t)
            }
        };
        w >> (self.pos & 7)
    }
    /// n ≤ 32 bits as an unsigned number.
    #[inline(always)]
    fn bits(&mut self, n: u32) -> u32 {
        let v = (self.peek() & ((1u64 << n) - 1)) as u32;
        self.pos += n as usize;
        v
    }
    #[inline(always)]
    fn bit(&mut self) -> u32 { self.bits(1) }
    /// n ≤ 32 bits as a two's complement number.
    fn sbits(&mut self, n: u32) -> i32 {
        if n == 0 { return 0; }
        let v = self.bits(n);
        ((v << (32 - n)) as i32) >> (32 - n)
    }
    /// The count of 0 bits before a 1, at most `len` (the 1 is consumed only when it came first).
    #[inline(always)]
    fn unary(&mut self, len: u32) -> u32 {
        let z = self.peek().trailing_zeros().min(len);
        self.pos += if z < len { z as usize + 1 } else { len as usize };
        z
    }
    /// A flag, then 4 bits + 1 when it is set (0 when not).
    fn esc4(&mut self) -> u32 { if self.bit() == 1 { self.bits(4) + 1 } else { 0 } }
    fn align(&mut self) { self.pos = (self.pos + 7) & !7; }
}

// ---------- stream info and frame headers

#[derive(Clone, Copy, Debug, PartialEq)]
struct Si { codec: u32, data_type: u32, rate: u32, bps: u32, ch: usize, fs: u32, samples: u64 }

fn streaminfo(b: &mut Bits) -> Option<Si> {
    let codec = b.bits(6);
    b.bits(4); // the encoder profile
    let ft = b.bits(4) as usize;
    let samples = b.bits(32) as u64 | (b.bits(3) as u64) << 32;
    let data_type = b.bits(3);
    let rate = b.bits(18) + 6000;
    let bps = b.bits(5) + 8;
    let ch = b.bits(4) as usize + 1;
    if b.bit() == 1 {
        b.bits(5); // valid bits
        if b.bit() == 1 { for _ in 0..ch { b.bits(6); } } // the speaker of each channel
    }
    // the frame length: a duration (in 1/32 s) or a sample count, each with its own ceiling
    const Q: [u32; 10] = [3, 4, 6, 8, 4096, 8192, 16384, 512, 1024, 2048];
    let (fs, max) = match ft { 0..=3 => (rate * Q[ft] >> 5, 16384), 4..=9 => (Q[ft], rate * Q[3] >> 5), _ => return None };
    if fs == 0 || fs > max { return None; }
    Some(Si { codec, data_type, rate, bps, ch, fs, samples })
}

struct Hdr { num: u32, last: u32, len: usize, info: Option<Si> }

/// The frame header at the start of `d` (sync, flags, number, CRC all valid), or None.
fn header(d: &[u8]) -> Option<Hdr> {
    if d.len() < 8 || d[0] != 0xFF || d[1] != 0xA0 { return None; }
    let mut b = Bits { d, pos: 16 };
    let flags = b.bits(3);
    let num = b.bits(21);
    let last = if flags & 1 != 0 { let n = b.bits(14) + 1; b.bits(2); n } else { 0 };
    let info = if flags & 2 != 0 {
        let s = streaminfo(&mut b)?;
        if b.bits(6) != 0 { b.bits(25); }
        b.align();
        Some(s)
    } else { None };
    if flags & 4 != 0 { return None; } // in-frame metadata: not a thing TAK 2.x encoders write
    let len = b.pos / 8 + 3;
    if len > d.len() || !crc_ok(&d[..len]) { return None; }
    Some(Hdr { num, last, len, info })
}

// ---------- the frame decoder

/// The residual codes: (bits read first, escape threshold, scale, second escape, bias), by coding mode 1…50.
const XCODES: [(u32, u32, u32, u32, u32); 50] = {
    // past the first two, each mode's parameters double those two modes earlier (the even and odd rows each a series)
    let mut t = [(0u32, 0u32, 0u32, 0u32, 0u32); 50];
    t[0] = (1, 1, 1, 3, 8);
    t[1] = (2, 3, 1, 7, 6);
    let mut m = 2;
    while m < 50 {
        let k = m / 2; // 1…24
        if m % 2 == 0 {
            t[m] = if k == 1 { (3, 5, 2, 0xE, 0xD) } else { (k as u32 + 2, 0xB << (k - 2), 1 << k, 0x1C << (k - 2), 0x19 << (k - 2)) };
        } else {
            t[m] = (k as u32 + 2, 3 << (k - 1), 3 << (k - 1), 0xD << (k - 1), 0x18 << (k - 1));
        }
        m += 1;
    }
    t
};

const PRED_SIZES: [usize; 16] = [4, 8, 12, 16, 24, 32, 48, 64, 80, 96, 128, 160, 192, 224, 256, 0];

#[derive(Clone, Copy)]
struct Cfg { codec: u32, bps: u32, ch: usize, fs: usize, uval: usize, sscale: i32 }

struct Scratch { hist: Vec<i16>, filt: [i16; 256], tf: [i32; 256], pred: [i32; 256], modes: [i32; 128] }

type R = Result<(), ()>;

/// The predictors' sum of products, wrapping like the 32-bit sums it reproduces (the compiler vectorizes it).
#[inline]
fn dot(a: &[i16], b: &[i16]) -> i32 {
    let mut acc = [0i32; 16];
    let (ca, cb) = (a.chunks_exact(16), b.chunks_exact(16));
    let (ra, rb) = (ca.remainder(), cb.remainder());
    for (x, y) in ca.zip(cb) { for k in 0..16 { acc[k] = acc[k].wrapping_add(x[k] as i32 * y[k] as i32); } }
    let s = acc.iter().fold(0i32, |s, &v| s.wrapping_add(v));
    ra.iter().zip(rb).fold(s, |s, (x, y)| s.wrapping_add(*x as i32 * *y as i32))
}

/// Undoes the cumulative sums ("LPC" modes 1…3: one, two or three running sums).
fn lpc(c: &mut [i32], mode: u32) {
    let n = c.len();
    if n < 2 { return; }
    match mode {
        1 => { for k in 1..n { c[k] = c[k].wrapping_add(c[k - 1]); } }
        2 => {
            let mut a1 = c[1];
            let mut a2 = a1.wrapping_add(c[0]);
            c[1] = a2;
            if n > 2 {
                let mut k = 2;
                for _ in 0..(n - 2) / 2 {
                    let a3 = c[k].wrapping_add(a1);
                    let a4 = a3.wrapping_add(a2);
                    c[k] = a4;
                    a1 = c[k + 1].wrapping_add(a3);
                    a2 = a1.wrapping_add(a4);
                    c[k + 1] = a2;
                    k += 2;
                }
                if n & 1 == 1 { c[k] = c[k].wrapping_add(a1.wrapping_add(a2)); }
            }
        }
        3 => {
            let a1 = c[1];
            let a2 = a1.wrapping_add(c[0]);
            c[1] = a2;
            if n > 2 {
                let mut a3 = c[2];
                let mut a4 = a3.wrapping_add(a1);
                let mut a5 = a4.wrapping_add(a2);
                c[2] = a5;
                for v in &mut c[3..] {
                    a3 = a3.wrapping_add(*v);
                    a4 = a4.wrapping_add(a3);
                    a5 = a5.wrapping_add(a4);
                    *v = a5;
                }
            }
        }
        _ => {}
    }
}

/// `out.len()` residuals of one coding mode.
fn segment(b: &mut Bits, mode: i32, out: &mut [i32]) -> R {
    if mode == 0 { out.fill(0); return Ok(()); }
    if !(1..=50).contains(&mode) { return Err(()); }
    let (init, esc, scale, aesc, bias) = XCODES[mode as usize - 1];
    for o in out {
        let mut x = b.bits(init);
        if x >= esc && b.bit() == 1 {
            x |= 1 << init;
            if x >= aesc {
                let mut s = b.unary(9);
                if s == 9 {
                    let mut sb = b.bits(3);
                    if sb > 0 {
                        if sb == 7 {
                            sb += b.bits(5);
                            if sb > 29 { return Err(()); }
                        }
                        s = b.bits(sb) + 1;
                        x = x.wrapping_add(scale.wrapping_mul(s));
                    }
                    x = x.wrapping_add(bias);
                } else {
                    x = x.wrapping_add(scale.wrapping_mul(s)).wrapping_sub(esc);
                }
            } else {
                x = x.wrapping_sub(esc);
            }
        }
        *o = ((x >> 1) ^ (x & 1).wrapping_neg()) as i32;
    }
    Ok(())
}

/// A block of residuals: one coding mode, or (adaptive) a mode per stretch of `uval` samples, delta coded.
fn residues(b: &mut Bits, out: &mut [i32], nb: usize, uval: usize, modes: &mut [i32; 128]) -> R {
    let length = out.len();
    if length > nb { return Err(()); }
    if b.bit() == 0 { let m = b.bits(6) as i32; return segment(b, m, out); }
    let mut w = length / uval;
    let mut rval = length - w * uval;
    if rval < uval / 2 { rval += uval; } else { w += 1; }
    if w <= 1 || w > 128 { return Err(()); }
    let mut mode = b.bits(6) as i32;
    modes[0] = mode;
    for m in modes.iter_mut().take(w).skip(1) {
        match b.unary(6) {
            6 => mode = b.bits(6) as i32,
            c @ 3..=5 => { let c = c as i32; mode += if b.bit() == 1 { 1 - c } else { c - 1 }; }
            2 => mode += 1,
            1 => mode -= 1,
            _ => {}
        }
        *m = mode;
    }
    let (mut i, mut p) = (0usize, 0usize);
    while i < w {
        let m = modes[i];
        let mut len = 0;
        loop {
            len += if i >= w - 1 { rval } else { uval };
            i += 1;
            if i == w || modes[i] != m { break; }
        }
        segment(b, m, &mut out[p..p + len])?;
        p += len;
    }
    Ok(())
}

/// One subframe of a channel: `x[at..at + size]` (the samples before `at` are this channel's, already decoded).
#[allow(clippy::too_many_arguments)]
fn subframe(b: &mut Bits, x: &mut [i32], mut at: usize, mut size: usize, prev: usize, nb: usize, uval: usize, s: &mut Scratch) -> R {
    if b.bit() == 0 { return residues(b, &mut x[at..at + size], nb, uval, &mut s.modes); }
    let order = PRED_SIZES[b.bits(4) as usize];
    if prev > 0 && b.bit() == 1 {
        // the warm-up is the previous subframe's tail
        if order > prev { return Err(()); }
        at -= order;
        size += order;
    } else {
        if order > size { return Err(()); }
        let m = b.bits(2);
        if m > 2 { return Err(()); }
        residues(b, &mut x[at..at + order], nb, uval, &mut s.modes)?;
        if m != 0 { lpc(&mut x[at..at + order], m); }
    }
    let dshift = b.esc4();
    let qsize = b.bit() + 6;
    let mut fq = 10u32;
    if b.bit() == 1 {
        let d = b.bits(3) + 1;
        if d > 7 { return Err(()); }
        fq -= d;
    }
    // the predictor's reflection-like coefficients, then turned into the direct-form filter
    let p = &mut s.pred;
    p[0] = b.sbits(10);
    p[1] = b.sbits(10);
    p[2] = b.sbits(qsize) << (10 - qsize);
    p[3] = b.sbits(qsize) << (10 - qsize);
    if order > 4 {
        let tmp = qsize - b.bit();
        let mut w = 0;
        for i in 4..order {
            if i & 3 == 0 { w = tmp - b.bits(2); }
            p[i] = b.sbits(w) << (10 - qsize);
        }
    }
    let tf = &mut s.tf;
    tf[0] = p[0] * 64;
    for i in 1..order {
        let k = p[i];
        for j in 0..(i + 1) / 2 {
            let (t1, t2) = (tf[j], tf[i - 1 - j]);
            let v = t1.wrapping_add(k.wrapping_mul(t2).wrapping_add(256) >> 9);
            tf[i - 1 - j] = t2.wrapping_add(k.wrapping_mul(t1).wrapping_add(256) >> 9);
            tf[j] = v;
        }
        tf[i] = k * 64;
    }
    let sh = 15 - fq;
    let (xx, y) = (1i32 << (32 - sh), 1i32 << (sh - 1));
    for i in 0..order / 2 {
        let j = order - 1 - i;
        s.filt[j] = xx.wrapping_sub(tf[i].wrapping_add(y) >> sh) as i16;
        s.filt[i] = xx.wrapping_sub(tf[j].wrapping_add(y) >> sh) as i16;
    }
    residues(b, &mut x[at + order..at + size], nb, uval, &mut s.modes)?;
    let h = &mut s.hist;
    h.clear();
    h.reserve(size);
    h.extend(x[at..at + order].iter().map(|&v| (v >> dshift) as i16));
    let f = &s.filt[..order];
    let round = 1i32 << (fq - 1);
    for i in 0..size - order {
        let v = round.wrapping_add(dot(&h[i..i + order], f));
        let o = &mut x[at + order + i];
        let r = ((v >> fq).clamp(-8192, 8191) << dshift).wrapping_sub(*o);
        *o = r;
        h.push((r >> dshift) as i16);
    }
    Ok(())
}

/// Decorrelation modes 6/7: `p1` = a prediction from `p2` (8 or 16 taps) − `p1`.
fn mix_filter(b: &mut Bits, p1: &mut [i32], p2: &[i32], s: &mut Scratch) -> R {
    let len = p1.len();
    if len < 256 { return Err(()); }
    let sh = b.esc4();
    let fo = 8usize << b.bit();
    let (d1, d2) = (b.bit(), b.bit());
    let mut cs = 0;
    for i in 0..fo {
        if i & 3 == 0 { cs = 14 - b.bits(3); }
        s.filt[i] = b.sbits(cs) as i16;
    }
    let half = fo / 2;
    let len2 = len - (fo - 1);
    if d1 == 1 { for i in 0..half { p1[i] = p1[i].wrapping_add(p2[i]); } }
    if d2 == 1 { for i in len2 + half..len { p1[i] = p1[i].wrapping_add(p2[i]); } }
    s.hist.clear();
    s.hist.extend(p2.iter().map(|&v| (v >> sh) as i16));
    let f = &s.filt[..fo];
    for k in 0..len2 {
        let v = 512i32.wrapping_add(dot(&s.hist[k..k + fo], f));
        let o = &mut p1[half + k];
        *o = ((v >> 10).clamp(-8192, 8191) << sh).wrapping_sub(*o);
    }
    Ok(())
}

/// Two different channels' buffers, mutably.
fn two(ch: &mut [Vec<i32>], a: usize, b: usize) -> (&mut [i32], &mut [i32]) {
    if a < b { let (l, r) = ch.split_at_mut(b); (&mut l[a], &mut r[0]) } else { let (l, r) = ch.split_at_mut(a); (&mut r[0], &mut l[b]) }
}

struct Dec { c: Cfg, ch: Vec<Vec<i32>>, lpc: [u32; MAX_CH], shift: [u32; MAX_CH], s: Scratch }

impl Dec {
    fn new(c: Cfg) -> Dec {
        Dec {
            c,
            ch: vec![Vec::with_capacity(c.fs); c.ch],
            lpc: [0; MAX_CH],
            shift: [0; MAX_CH],
            s: Scratch { hist: Vec::with_capacity(c.fs + 256), filt: [0; 256], tf: [0; 256], pred: [0; 256], modes: [0; 128] },
        }
    }

    fn channel(&mut self, b: &mut Bits, c: usize, nb: usize) -> R {
        let cfg = self.c;
        let shift = b.esc4();
        if shift >= cfg.bps { return Err(()); }
        self.shift[c] = shift;
        let x = &mut self.ch[c];
        x[0] = b.sbits(cfg.bps - shift);
        self.lpc[c] = b.bits(2);
        let nsub = b.bits(3) as usize + 1;
        let mut lens = [0usize; 8];
        let mut left = nb as i32 - 1;
        if nsub > 1 {
            let mut prev = 0i32;
            for l in lens.iter_mut().take(nsub - 1) {
                let v = b.bits(6) as i32;
                let n = (v - prev) * cfg.sscale;
                if n <= 0 { return Err(()); }
                *l = n as usize;
                left -= n;
                prev = v;
            }
            if left <= 0 { return Err(()); }
        }
        lens[nsub - 1] = left as usize;
        let (mut at, mut prev) = (1usize, 0usize);
        for &l in &lens[..nsub] {
            subframe(b, x, at, l, prev, nb, cfg.uval, &mut self.s)?;
            at += l;
            prev = l;
        }
        Ok(())
    }

    fn decorrelate(&mut self, b: &mut Bits, c1: usize, c2: usize, nb: usize, dm: u32) -> R {
        if dm == 0 { return Ok(()); }
        if c1 == c2 { return Err(()); }
        let (a, z) = two(&mut self.ch, c1, c2);
        let (s1, s2) = (a[0], z[0]);
        {
            // modes 1…5 run over the whole frame (the first samples restored after), 6/7 from the second sample
            let (off, len) = if dm > 5 { (1, nb - 1) } else { (0, nb) };
            let (mut p1, mut p2) = (&mut a[off..off + len], &mut z[off..off + len]);
            match dm {
                1 => { for i in 0..len { p2[i] = p1[i].wrapping_add(p2[i]); } }
                2 => { for i in 0..len { p1[i] = p2[i].wrapping_sub(p1[i]); } }
                3 => {
                    for i in 0..len {
                        let v = p1[i].wrapping_sub(p2[i] >> 1);
                        p1[i] = v;
                        p2[i] = v.wrapping_add(p2[i]);
                    }
                }
                4 | 5 => {
                    if dm == 4 { std::mem::swap(&mut p1, &mut p2); }
                    let sh = b.esc4();
                    let f = b.sbits(10);
                    for i in 0..len {
                        let v = (f.wrapping_mul(p2[i] >> sh).wrapping_add(128) >> 8).wrapping_shl(sh);
                        p1[i] = v.wrapping_sub(p1[i]);
                    }
                }
                _ => {
                    if dm == 6 { std::mem::swap(&mut p1, &mut p2); }
                    mix_filter(b, p1, p2, &mut self.s)?;
                }
            }
        }
        if dm < 6 { a[0] = s1; z[0] = s2; }
        Ok(())
    }

    /// Decodes the frame at the start of `d` (its header `h` already checked) into `self.ch`: the frame's length in
    /// bytes and whether its CRC held. Err when it doesn't parse (or runs past the end of `d`).
    fn frame(&mut self, d: &[u8], h: &Hdr) -> Result<(usize, bool), ()> {
        let cfg = self.c;
        let nb = if h.last > 0 { h.last as usize } else { cfg.fs };
        for v in &mut self.ch { v.clear(); v.resize(nb, 0); }
        let mut b = Bits { d, pos: h.len * 8 };
        if nb < 16 {
            // a tiny frame: plain samples
            for c in 0..cfg.ch { for i in 0..nb { self.ch[c][i] = b.sbits(cfg.bps); } }
        } else {
            if cfg.codec == 2 {
                for c in 0..cfg.ch { self.channel(&mut b, c, nb)?; }
                if cfg.ch == 2 {
                    if b.bit() == 1 { b.bits(6); }
                    let dm = b.bits(3);
                    self.decorrelate(&mut b, 0, 1, nb, dm)?;
                }
            } else {
                let n = cfg.ch;
                // (channel, decorrelated?, how, against which channel)
                let mut list = [(0usize, false, 0usize, 0usize); MAX_CH];
                let cnt;
                if b.bit() == 1 {
                    cnt = b.bits(4) as usize + 1;
                    if cnt > n { return Err(()); }
                    let mut mask = 0u32;
                    for e in list.iter_mut().take(cnt) {
                        let c1 = b.bits(4) as usize;
                        if c1 >= n || mask & 1 << c1 != 0 { return Err(()); }
                        let present = b.bit() == 1;
                        let (mut idx, mut c2) = (0, 0);
                        if present {
                            idx = b.bits(2) as usize;
                            c2 = b.bits(4) as usize;
                            if c2 >= n { return Err(()); }
                            if idx == 1 {
                                if c1 == c2 || mask & 1 << c2 != 0 { return Err(()); }
                                mask |= 1 << c2;
                            } else if mask & 1 << c2 == 0 {
                                return Err(());
                            }
                        }
                        *e = (c1, present, idx, c2);
                        mask |= 1 << c1;
                    }
                    if mask != (1u32 << n) - 1 { return Err(()); }
                } else {
                    cnt = n;
                    for (i, e) in list.iter_mut().take(n).enumerate() { *e = (i, false, 0, 0); }
                }
                for &(c1, present, idx, c2) in &list[..cnt] {
                    if present && idx == 1 { self.channel(&mut b, c2, nb)?; }
                    self.channel(&mut b, c1, nb)?;
                    if present { self.decorrelate(&mut b, c2, c1, nb, [1, 3, 4, 6][idx])?; }
                }
            }
            for c in 0..cfg.ch {
                let x = &mut self.ch[c][..nb];
                if self.lpc[c] != 0 { lpc(x, self.lpc[c]); }
                let sh = self.shift[c];
                if sh > 0 { for v in x { *v = v.wrapping_shl(sh); } }
            }
        }
        b.align();
        let end = b.pos / 8 + 3;
        if end > d.len() { return Err(()); }
        Ok((end, crc_ok(&d[h.len..end])))
    }
}

// ---------- the file: metadata, frame search

/// `base`: the first frame's number (0, unless the file was cut out of a longer stream)
struct Meta { si: Si, data_start: u64, end: u64, total: u64, base: u32 }

fn read_full(f: &mut File, buf: &mut [u8]) -> usize {
    let mut got = 0;
    while got < buf.len() {
        match f.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    got
}

fn read_at(f: &mut File, pos: u64, buf: &mut [u8]) -> usize {
    if f.seek(SeekFrom::Start(pos)).is_err() { return 0; }
    read_full(f, buf)
}

fn meta(f: &mut File) -> Result<Meta, String> {
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let mut magic = [0u8; 4];
    if read_at(f, 0, &mut magic) < 4 { return Err("not a TAK file".into()); }
    let mut si: Option<Si> = None;
    let mut last_end = None;
    let mut data_start = 0u64;
    if &magic == b"tBaK" {
        let mut pos = 4u64;
        loop {
            let mut h = [0u8; 4];
            if read_at(f, pos, &mut h) < 4 { return Err("truncated TAK metadata".into()); }
            let (ty, size) = (h[0] & 0x7F, (h[1] as u64) | (h[2] as u64) << 8 | (h[3] as u64) << 16);
            pos += 4;
            if ty == 0 { data_start = pos; break; }
            if pos + size > len { return Err("truncated TAK metadata".into()); }
            if (ty == 1 || ty == 7) && (4..=4096).contains(&size) {
                let mut b = vec![0u8; size as usize];
                if read_at(f, pos, &mut b) < b.len() { return Err("truncated TAK metadata".into()); }
                if crc_ok(&b) {
                    let mut r = Bits { d: &b[..b.len() - 3], pos: 0 };
                    if ty == 1 && si.is_none() {
                        si = streaminfo(&mut r);
                    } else if ty == 7 && size == 11 {
                        // the last frame's offset (from the first frame) and size: where the audio ends
                        let at = r.bits(32) as u64 | (r.bits(8) as u64) << 32;
                        last_end = Some(at + r.bits(24) as u64);
                    }
                }
            }
            pos += size;
        }
    }
    let mut first = [0u8; 256];
    let n = read_at(f, data_start, &mut first);
    let h = header(&first[..n]);
    let base = h.as_ref().map_or(0, |h| h.num);
    if si.is_none() { si = h.and_then(|h| h.info); }
    let si = si.ok_or("no TAK stream info")?;
    let end = match last_end { Some(e) if data_start + e <= len && e > 0 => data_start + e, _ => len };
    let total = if si.samples > 0 { si.samples } else { last_total(f, data_start, end, si.fs, base).unwrap_or(u64::MAX) };
    Ok(Meta { si, data_start, end, total, base })
}

/// The length from the last frame's header, when the stream info doesn't give it.
fn last_total(f: &mut File, start: u64, end: u64, fs: u32, base: u32) -> Option<u64> {
    let from = end.saturating_sub(4 << 20).max(start);
    let mut b = vec![0u8; (end - from) as usize];
    let n = read_at(f, from, &mut b);
    let mut t = None;
    for i in 0..n {
        if b[i] == 0xFF {
            if let Some(h) = header(&b[i..n]) { if h.last > 0 { t = Some(h.num.saturating_sub(base) as u64 * fs as u64 + h.last as u64); } }
        }
    }
    t
}

/// The first valid frame header starting in [from, to): its position and number.
fn find(f: &mut File, mut from: u64, to: u64) -> Option<(u64, u32)> {
    let mut buf = vec![0u8; CHUNK + 256];
    while from < to {
        let n = read_at(f, from, &mut buf);
        if n < 8 { return None; }
        let lim = (if n == buf.len() { CHUNK } else { n }).min((to - from) as usize);
        for i in 0..lim {
            if buf[i] == 0xFF && buf.get(i + 1) == Some(&0xA0) {
                if let Some(h) = header(&buf[i..n]) { return Some((from + i as u64, h.num)); }
            }
        }
        if n < buf.len() { return None; }
        from += lim as u64;
    }
    None
}

/// Where frame `k` starts: bisecting the file on frame numbers, then walking the last stretch.
fn locate(f: &mut File, m: &Meta, k: u32) -> Option<u64> {
    let (p0, n0) = find(f, m.data_start, m.end)?;
    if n0 >= k { return (n0 == k).then_some(p0); }
    let (mut lo, mut hi) = (p0, m.end);
    while hi - lo > 2 * CHUNK as u64 {
        let mid = lo + (hi - lo) / 2;
        match find(f, mid, hi) {
            Some((p, n)) if n <= k => {
                if n == k { return Some(p); }
                lo = p;
            }
            _ => hi = mid,
        }
    }
    let mut pos = lo;
    loop {
        let (p, n) = find(f, pos, m.end)?;
        if n == k { return Some(p); }
        if n > k { return None; }
        pos = p + 1;
    }
}

// ---------- the stream

struct Tak {
    f: File,
    /// file bytes from `file_pos - buf.len()`; the next frame at `start`
    buf: Vec<u8>,
    start: usize,
    file_pos: u64,
    end: u64,
    eof: bool,
    need: usize,
    dec: Dec,
    si: Si,
    /// the next frame's number, the next frame index to come out, the length
    next: u32,
    at: u64,
    total: u64,
    /// frames still to drop (seeking into a frame), silent frames still to give (in place of broken frames)
    skip: u64,
    silence: u64,
    done: bool,
}

impl Tak {
    /// Keeps at least `need` bytes (a whole frame) buffered past `start`, unless the audio ends sooner.
    fn fill(&mut self) {
        if self.eof || self.buf.len() - self.start >= self.need { return; }
        self.buf.drain(..self.start);
        self.start = 0;
        let want = (self.need * 2).saturating_sub(self.buf.len()).min(self.end.saturating_sub(self.file_pos) as usize);
        let old = self.buf.len();
        self.buf.resize(old + want, 0);
        let got = read_full(&mut self.f, &mut self.buf[old..]);
        self.buf.truncate(old + got);
        self.file_pos += got as u64;
        if got < want || self.file_pos >= self.end { self.eof = true; }
    }

    /// Moves to the next valid frame header numbered `next` or later; its number, None when there is none.
    fn resync(&mut self) -> Option<u32> {
        self.start = (self.start + 1).min(self.buf.len());
        loop {
            self.fill();
            let d = &self.buf[self.start..];
            if d.len() < 8 { return None; }
            let lim = if self.eof { d.len() } else { d.len().saturating_sub(256).max(1) };
            let mut found = None;
            for i in 0..lim {
                if d[i] == 0xFF && d.get(i + 1) == Some(&0xA0) {
                    if let Some(h) = header(&d[i..]) { if h.num >= self.next { found = Some((i, h.num)); break; } }
                }
            }
            match found {
                Some((i, n)) => { self.start += i; return Some(n); }
                None => { self.start += lim; if self.eof { return None; } }
            }
        }
    }

    /// Appends frames `skip.. n` of the decoded frame (or silence); whether anything was appended.
    fn put(&mut self, out: &mut Vec<f32>, real: bool, n: usize) -> bool {
        let drop = self.skip.min(n as u64) as usize;
        self.skip -= drop as u64;
        self.at += n as u64;
        if drop >= n { return false; }
        let ch = self.si.ch;
        let base = out.len();
        out.resize(base + (n - drop) * ch, 0.0);
        if real {
            let sh = 32 - self.si.bps;
            let k = 1.0 / (1u32 << (self.si.bps - 1)) as f32;
            for c in 0..ch {
                let x = &self.dec.ch[c][drop..n];
                for (o, &v) in out[base + c..].iter_mut().step_by(ch).zip(x) { *o = ((v << sh) >> sh) as f32 * k; }
            }
        }
        true
    }
}

impl Stream for Tak {
    fn rate(&self) -> u32 { self.si.rate }
    fn channels(&self) -> u16 { self.si.ch as u16 }
    fn bits(&self) -> u16 { self.si.bps as u16 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        loop {
            if self.at >= self.total { return false; }
            let room = self.total - self.at;
            if self.silence > 0 {
                let n = self.silence.min(self.si.fs as u64).min(room);
                self.silence -= n;
                if self.put(out, false, n as usize) { return true; }
                continue;
            }
            if self.done { return false; }
            self.fill();
            let d = &self.buf[self.start..];
            let h = match header(d) {
                Some(h) if h.num == self.next => h,
                _ => match self.resync() {
                    // frames lost to damage: their length in silence, so the timing holds
                    Some(n) => { self.silence = (n - self.next) as u64 * self.si.fs as u64; self.next = n; continue; }
                    None => { self.done = true; return false; }
                },
            };
            if let Some(i) = h.info {
                if (i.rate, i.ch, i.bps, i.fs, i.codec) != (self.si.rate, self.si.ch, self.si.bps, self.si.fs, self.si.codec) { self.done = true; return false; }
            }
            let nb = if h.last > 0 { h.last as usize } else { self.si.fs as usize };
            self.next += 1;
            if h.last > 0 { self.done = true; }
            // a frame that doesn't decode or fails its CRC plays as silence
            let ok = match self.dec.frame(d, &h) {
                Ok((len, crc)) => { self.start += len; crc }
                Err(()) => { self.start += h.len; false }
            };
            let n = (nb as u64).min(room) as usize;
            if self.put(out, ok, n) { return true; }
        }
    }
}

fn supported(si: &Si) -> Result<(), String> {
    if si.codec != 2 && si.codec != 4 { return Err(format!("TAK codec {} (TAK 1.x) isn't supported", si.codec)); }
    if si.data_type != 0 { return Err("TAK float/unsupported sample data".into()); }
    if si.ch > MAX_CH || (si.codec == 2 && si.ch > 2) { return Err("unsupported TAK channel layout".into()); }
    if !(8..=24).contains(&si.bps) { return Err(format!("unsupported TAK bit depth {}", si.bps)); }
    Ok(())
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let m = meta(&mut f)?;
    let si = m.si;
    supported(&si)?;
    let want = if at > 0.0 { ((at * si.rate as f64).round() as u64).min(m.total) } else { 0 };
    let fs = si.fs as u64;
    let k = want / fs;
    let end = want >= m.total; // at the end: nothing to find, nothing to play
    let (pos, first) = match k {
        _ if end => (m.data_start, 0),
        0 => (m.data_start, 0),
        _ => match u32::try_from(k).ok().and_then(|k| locate(&mut f, &m, m.base.checked_add(k)?)) { Some(p) => (p, k), None => (m.data_start, 0) },
    };
    f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
    // the sample-rate dependent block lengths of the residual coding and of the subframe split
    let shift = match si.rate { 0..=11024 => 3, 11025..=22049 => 2, 22050..=44099 => 1, _ => 0 };
    let base = (((si.rate as usize + 511) >> 9) + 3) & !3;
    let cfg = Cfg { codec: si.codec, bps: si.bps, ch: si.ch, fs: si.fs as usize, uval: base << shift, sscale: (base << 1) as i32 };
    let need = si.fs as usize * si.ch * (si.bps as usize + 8) / 8 + CHUNK;
    let s = Tak {
        f,
        buf: Vec::with_capacity(need * 2),
        start: 0,
        file_pos: pos,
        end: m.end,
        eof: false,
        need,
        dec: Dec::new(cfg),
        si,
        next: m.base + first as u32,
        at: if end { m.total } else { first * fs },
        total: m.total,
        skip: if end { 0 } else { want - first * fs },
        silence: 0,
        done: false,
    };
    Ok((Box::new(s), want))
}

pub fn probe(path: &Path) -> Option<Info> {
    let mut f = File::open(path).ok()?;
    let m = meta(&mut f).ok()?;
    let mut i = Info::default();
    if !tags::apev2(path, &mut i) { tags::id3v1(path, &mut i); }
    if m.total != u64::MAX { i.secs = m.total as f64 / m.si.rate as f64; }
    Some(i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_a_real_block() {
        // a stream info block from a TAK 2.x file, its CRC after it
        let b = [0x02, 0x8d, 0x21, 0x99, 0x01, 0x00, 0x40, 0x4d, 0x09, 0x0a, 0xcd, 0x59, 0xb8];
        assert!(crc_ok(&b));
        let si = streaminfo(&mut Bits { d: &b[..10], pos: 0 }).unwrap();
        assert_eq!((si.codec, si.rate, si.bps, si.ch), (2, 44100, 16, 2));
    }

    #[test]
    fn xcodes_table() {
        // spot checks against the published table
        assert_eq!(XCODES[2], (0x03, 0x05, 0x02, 0x0E, 0x0D));
        assert_eq!(XCODES[3], (0x03, 0x03, 0x03, 0x0D, 0x18));
        assert_eq!(XCODES[4], (0x04, 0x0B, 0x04, 0x1C, 0x19));
        assert_eq!(XCODES[47], (0x19, 0x0C00000, 0x0C00000, 0x3400000, 0x6000000));
        assert_eq!(XCODES[48], (0x1A, 0x2C00000, 0x1000000, 0x7000000, 0x6400000));
        assert_eq!(XCODES[49], (0x1A, 0x1800000, 0x1800000, 0x6800000, 0xC000000));
    }

    #[test]
    fn bits_lsb_first() {
        let d = [0b1010_0110u8, 0xFF];
        let mut b = Bits { d: &d, pos: 0 };
        assert_eq!(b.bits(3), 0b110);
        assert_eq!(b.sbits(3), -4); // 100
        assert_eq!(b.unary(9), 1); // 0 then 1
        assert_eq!(b.bits(8), 0xFF);
        assert_eq!(b.bits(8), 0); // past the end: zeros
    }
}
