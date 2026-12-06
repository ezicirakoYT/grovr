//! Musepack (.mpc / .mp+ / .mpp), stream versions 7 ("MP+") and 8 ("MPCK"). Both code 32 subbands of an
//! MPEG-1 polyphase filterbank, 36 samples each per 1152-sample frame: per band and channel a resolution (which
//! quantizer, or −1 = noise), three scale factors (one per 12 samples, delta-coded against the band's previous
//! ones), and the quantized samples; a band may be mid/side coded. Synthesis is the MPEG-1 one, which delays the
//! signal by 481 samples; that delay is dropped, as are SV8's leading silence and the padding at the end, so the
//! output is exactly the encoded length.
//!
//! SV7: a header of six 32-bit words, then the frames as one bit stream read MSB-first out of little-endian words,
//! each frame led by its length in bits (20 bits). Scale factors carry over between frames, so a seek re-reads
//! the scale-factor part of every frame before the target (cheap: no samples) and synthesises one frame early.
//! SV8: packets (two-letter key + size): SH header, RG ReplayGain, EI encoder, SO → ST seek table, AP audio
//! (2^n frames, the first coded on its own), SE end. A seek starts at the audio packet holding the frame before
//! the target. Both ways a seek gives exactly the samples a decode from the start gives.
//! Noise bands use a generator seeded per frame for the same reason. SV4–SV6 files are refused.
mod tables;

use super::{tags, Info, Stream};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::OnceLock;
use tables::*;

pub const EXTS: &[&str] = &["mpc", "mp+", "mpp"];

const FRAME: usize = 1152;
/// The synthesis filterbank's delay, in samples.
const DELAY: u64 = 481;
/// Frames handed out per `read`, at most.
const CHUNK: usize = 16384;
const RATES: [u32; 4] = [44100, 48000, 37800, 32000];

// ---------------------------------------------------------------------------------------------------------------
// bits

/// MSB-first bit reader over bytes; reads past the end give zeros (`pos` keeps counting).
struct Br<'a> { d: &'a [u8], pos: usize }
impl Br<'_> {
    /// The next 32 bits, left-aligned.
    #[inline]
    fn peek(&self) -> u32 {
        let i = self.pos >> 3;
        let v = match self.d.get(i..i + 8) {
            Some(w) => u64::from_be_bytes([w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7]]),
            None => {
                let mut b = [0u8; 8];
                for (k, x) in b.iter_mut().enumerate() { *x = self.d.get(i + k).copied().unwrap_or(0); }
                u64::from_be_bytes(b)
            }
        };
        ((v << (self.pos & 7)) >> 32) as u32
    }
    /// n ≤ 32 bits
    #[inline]
    fn bits(&mut self, n: u32) -> u32 {
        if n == 0 { return 0; }
        let v = self.peek() >> (32 - n);
        self.pos += n as usize;
        v
    }
    #[inline]
    fn bit(&mut self) -> u32 { self.bits(1) }
    /// A byte-wise size (7 bits a byte, high bit = more follow).
    fn varint(&mut self) -> u64 {
        let mut v = 0u64;
        for _ in 0..10 {
            let b = self.bits(8);
            v = (v << 7) | (b & 0x7F) as u64;
            if b & 0x80 == 0 { break; }
        }
        v
    }
}

/// A value in 0..n, coded in ⌈log2 n⌉ bits or one fewer (the short codes for the low values).
#[inline]
fn trunc(b: &mut Br, n: u32) -> u32 {
    if n <= 1 { return 0; }
    let len = 32 - (n - 1).leading_zeros();
    let lost = ((1u64 << len) - n as u64) as u32;
    let v = b.bits(len - 1);
    if v >= lost { ((v << 1) | b.bit()) - lost } else { v }
}

/// An n-bit mask with k bits set, coded as its rank among all such masks (k ≤ n / 2, n ≤ 32).
fn enum_dec(b: &mut Br, t: &Tabs, k: u32, n: u32) -> u32 {
    let (mut k, mut n) = (k as usize, n as usize);
    let mut code = trunc(b, t.binom[n][k]);
    let mut bits = 0u32;
    while k > 0 && n > 0 {
        n -= 1;
        if code >= t.binom[n][k] {
            bits |= 1 << n;
            code -= t.binom[n][k];
            k -= 1;
        }
    }
    bits
}

/// A mask of `size` bits of which `cnt` are set.
fn mask_dec(b: &mut Br, t: &Tabs, size: u32, cnt: u32) -> u32 {
    let mut m = 0;
    if cnt != 0 && cnt != size { m = enum_dec(b, t, cnt.min(size - cnt), size); }
    if cnt * 2 > size { !m } else { m }
}

// ---------------------------------------------------------------------------------------------------------------
// Huffman codes

/// A prefix code whose codes run in symbol-list order (each the previous plus one at its length).
struct Vlc { lb: u32, lut: Vec<(i16, u8)>, codes: Vec<u32>, lens: Vec<u8>, syms: Vec<i16> }
impl Vlc {
    fn new(list: &[(i16, u8)]) -> Vlc {
        let maxlen = list.iter().map(|e| e.1).max().unwrap_or(1) as u32;
        let lb = maxlen.min(9);
        let mut lut = vec![(0i16, 0u8); 1 << lb];
        let (mut codes, mut lens, mut syms) = (Vec::new(), Vec::new(), Vec::new());
        let mut code = 0u64;
        for &(s, l) in list {
            let c = code as u32;
            if (l as u32) <= lb {
                let first = (c >> (32 - lb)) as usize;
                for e in &mut lut[first..first + (1 << (lb - l as u32))] { *e = (s, l); }
            }
            codes.push(c);
            lens.push(l);
            syms.push(s);
            code += 1u64 << (32 - l as u32);
        }
        Vlc { lb, lut, codes, lens, syms }
    }
    /// SV7 tables: (symbol, length) pairs, symbols shifted by `off`.
    fn pairs(p: &[u8], off: i16) -> Vlc {
        Vlc::new(&p.chunks_exact(2).map(|c| (c[0] as i16 + off, c[1])).collect::<Vec<_>>())
    }
    /// SV8 tables: counts of codes per length (index = length − 1), longest first, taking their symbols from `syms`.
    fn counts(counts: &[u8], syms: &mut &[u8], off: i16) -> Vlc {
        let mut list = Vec::new();
        for len in (1..=16u8).rev() {
            for _ in 0..counts[len as usize - 1] {
                list.push((syms[0] as i16 + off, len));
                *syms = &syms[1..];
            }
        }
        Vlc::new(&list)
    }
    #[inline]
    fn dec(&self, b: &mut Br) -> i32 {
        let p = b.peek();
        let (s, l) = self.lut[(p >> (32 - self.lb)) as usize];
        if l != 0 {
            b.pos += l as usize;
            return s as i32;
        }
        let i = self.codes.partition_point(|&c| c <= p).max(1) - 1;
        b.pos += self.lens[i] as usize;
        self.syms[i] as i32
    }
}

/// Everything constant, built once.
struct Tabs {
    v7_scfi: Vlc, v7_dscf: Vlc, v7_hdr: Vlc, v7_q: Vec<[Vlc; 2]>,
    v8_bands: Vlc, v8_scfi: [Vlc; 2], v8_dscf: [Vlc; 2], v8_res: [Vlc; 2],
    v8_q1: Vlc, v8_q9up: Vlc, v8_q2: [Vlc; 2], v8_q34: [Vlc; 2], v8_q58: Vec<[Vlc; 2]>,
    /// scale factor by index (& 0xFF), × 1/32768 so that full-scale subband samples come out at ±1
    scf: [f32; 256],
    /// step size by resolution + 1 (resolution −1 = noise)
    cc: [f32; 19],
    /// the synthesis window: [i][j] = D[64i + j]
    win: [[f32; 64]; 8],
    /// cos(m (2k + 1) π / 64), [k][m]
    cos: [[f32; 32]; 32],
    binom: [[u32; 33]; 33],
}

fn tabs() -> &'static Tabs {
    static T: OnceLock<Tabs> = OnceLock::new();
    T.get_or_init(|| {
        let mut q7 = &SV7_QUANT[..];
        let q7off = [0i16, 0, -3, -4, -7, -15, -31];
        let q7len = [27usize, 25, 7, 9, 15, 31, 63];
        let v7_q = (0..7).map(|i| {
            let mut take = || { let v = Vlc::pairs(&q7[..q7len[i] * 2], q7off[i]); q7 = &q7[q7len[i] * 2..]; v };
            [take(), take()]
        }).collect();
        let mut qs = &SV8_Q_SYMS[..];
        let (mut scfis, mut dscfs, mut ress) = (&SV8_SCFI_SYMS[..], &SV8_DSCF_SYMS[..], &SV8_RES_SYMS[..]);
        let v8_q1 = Vlc::counts(&SV8_Q1_LEN_COUNTS, &mut qs, 0);
        let v8_q9up = Vlc::counts(&SV8_Q9UP_LEN_COUNTS, &mut qs, 0);
        let mut v8_scfi = Vec::new();
        let mut v8_dscf = Vec::new();
        let mut v8_res = Vec::new();
        let mut v8_q2 = Vec::new();
        let mut v8_q34 = Vec::new();
        let mut q58: Vec<Vec<Vlc>> = (0..4).map(|_| Vec::new()).collect();
        for i in 0..2 {
            v8_scfi.push(Vlc::counts(&SV8_SCFI_LEN_COUNTS[i * 16..], &mut scfis, 0));
            v8_dscf.push(Vlc::counts(&SV8_DSCF_LEN_COUNTS[i * 16..], &mut dscfs, 0));
            v8_res.push(Vlc::counts(&SV8_RES_LEN_COUNTS[i * 16..], &mut ress, 0));
            v8_q2.push(Vlc::counts(&SV8_Q2_LEN_COUNTS[i * 16..], &mut qs, 0));
            v8_q34.push(Vlc::counts(&SV8_Q34_LEN_COUNTS[i * 16..], &mut qs, -48 - 16 * i as i16));
            for (j, q) in q58.iter_mut().enumerate() {
                q.push(Vlc::counts(&SV8_Q5_8_LEN_COUNTS[(i * 4 + j) * 16..], &mut qs, -((8i16 << j) - 1)));
            }
        }
        let two = |v: Vec<Vlc>| -> [Vlc; 2] { let mut it = v.into_iter(); [it.next().unwrap(), it.next().unwrap()] };
        // scale factors: index 1 is 1.0 (before the 1/32768), each step 0.83298… (≈ −1.586 dB), wrapping at 256
        let mut scf = [0f32; 256];
        const R: f64 = 0.832_980_664_765_826_739_61;
        let f = 1.0 / 32768.0;
        let mut sc = [0f64; 256];
        sc[1] = f;
        let (mut f1, mut f2) = (f * R, f * (1.0 / R));
        for n in 1..=128i32 {
            sc[(1 + n) as u8 as usize] = f1;
            sc[(1 - n) as u8 as usize] = f2;
            f1 *= R;
            f2 *= 1.0 / R;
        }
        for (d, s) in scf.iter_mut().zip(sc) { *d = s as f32; }
        let mut cc = [0f32; 19];
        cc[0] = 111.285_962_475_327; // 32768 / 2 / 255 × √3: noise
        cc[1] = 65536.0;
        for r in 1..=17usize { cc[r + 1] = (65536.0 / (2.0 * dc(r as i32) as f64 + 1.0)) as f32; }
        let mut d = [0f64; 512];
        for (i, &e) in ENWINDOW.iter().enumerate() {
            let v = e as f64 / 65536.0;
            d[i] = v;
            if i != 0 { d[512 - i] = if i & 63 != 0 { -v } else { v }; }
        }
        let mut win = [[0f32; 64]; 8];
        for (i, w) in win.iter_mut().enumerate() { for (j, x) in w.iter_mut().enumerate() { *x = d[64 * i + j] as f32; } }
        let mut cos = [[0f32; 32]; 32];
        for (k, row) in cos.iter_mut().enumerate() {
            for (m, x) in row.iter_mut().enumerate() { *x = ((m * (2 * k + 1)) as f64 * std::f64::consts::PI / 64.0).cos() as f32; }
        }
        let mut binom = [[0u32; 33]; 33];
        for n in 0..33 {
            binom[n][0] = 1;
            for k in 1..=n { binom[n][k] = binom[n - 1][k - 1].saturating_add(if k < n { binom[n - 1][k] } else { 0 }); }
        }
        Tabs {
            v7_scfi: Vlc::pairs(&SV7_SCFI, 0), v7_dscf: Vlc::pairs(&SV7_DSCF, -7), v7_hdr: Vlc::pairs(&SV7_HDR, -5), v7_q,
            v8_bands: Vlc::counts(&SV8_BANDS_LEN_COUNTS, &mut &SV8_BANDS_SYMS[..], 0),
            v8_scfi: two(v8_scfi), v8_dscf: two(v8_dscf), v8_res: two(v8_res), v8_q1, v8_q9up,
            v8_q2: two(v8_q2), v8_q34: two(v8_q34), v8_q58: q58.into_iter().map(two).collect(),
            scf, cc, win, cos, binom,
        }
    })
}

/// A quantizer's offset: its levels run −dc..=dc.
fn dc(res: i32) -> i32 { if res <= 4 { res } else { (1 << (res - 2)) - 1 } }

// ---------------------------------------------------------------------------------------------------------------
// frames

/// The coded state: this frame's bands, plus what carries over between frames.
struct Dec {
    max_band: usize,
    ms: bool,
    used: usize,
    last_used: usize,
    res: [[i32; 32]; 2],
    scfi: [[u32; 32]; 2],
    scf: [[[i32; 3]; 32]; 2],
    /// SV8: the band's next scale factor is coded absolutely
    fresh: [[bool; 32]; 2],
    msf: [bool; 32],
    q: [[[i32; 36]; 32]; 2],
    r1: u32,
    r2: u32,
}

impl Dec {
    fn new(max_band: usize, ms: bool) -> Dec {
        Dec {
            max_band, ms, used: 0, last_used: 0, res: [[0; 32]; 2], scfi: [[0; 32]; 2], scf: [[[0; 3]; 32]; 2],
            fresh: [[true; 32]; 2], msf: [false; 32], q: [[[0; 36]; 32]; 2], r1: 1, r2: 1,
        }
    }
    /// Noise bands' generator starts over at each frame (from the frame's index), so any frame decodes the same
    /// however it was reached.
    fn seed(&mut self, frame: u64) {
        let h = (frame + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.r1 = (h >> 32) as u32 | 1;
        self.r2 = h as u32 | 1;
    }
    /// Two counter-rotating polynomial counters; the sum of the 4 bytes of their XOR, centred.
    fn noise(&mut self) -> i32 {
        let p = |x: u32| x.count_ones() & 1;
        self.r1 = (self.r1 >> 1) | (p(self.r1 & 0xF5) << 31);
        self.r2 = (self.r2 << 1) | p((self.r2 >> 25) & 0x63);
        let t = self.r1 ^ self.r2;
        ((t >> 24) + ((t >> 16) & 0xFF) + ((t >> 8) & 0xFF) + (t & 0xFF)) as i32 - 510
    }
    fn silence(&mut self) {
        self.used = 0;
    }

    /// One SV7 frame. `full` false reads only as far as the scale factors (what carries to the next frame).
    fn sv7(&mut self, b: &mut Br, t: &Tabs, full: bool) -> Result<(), ()> {
        let mb = self.max_band;
        let mut used = 0;
        for n in 0..=mb {
            for ch in 0..2 {
                let r = if n == 0 { 4 } else { t.v7_hdr.dec(b) };
                let r = if r == 4 { b.bits(4) as i32 } else { self.res[ch][n - 1] + r };
                if !(-1..=17).contains(&r) { return Err(()); }
                self.res[ch][n] = r;
            }
            self.msf[n] = false;
            if self.res[0][n] != 0 || self.res[1][n] != 0 {
                if self.ms { self.msf[n] = b.bit() != 0; }
                used = n + 1;
            }
        }
        for n in mb + 1..32 { self.res[0][n] = 0; self.res[1][n] = 0; }
        self.used = used;
        for n in 0..used {
            for ch in 0..2 {
                if self.res[ch][n] != 0 { self.scfi[ch][n] = t.v7_scfi.dec(b) as u32 & 3; }
            }
        }
        for n in 0..used {
            for ch in 0..2 {
                if self.res[ch][n] == 0 { continue; }
                let d = |b: &mut Br, r: i32| { let x = t.v7_dscf.dec(b); if x == 8 { b.bits(6) as i32 } else { r + x } };
                let s = &mut self.scf[ch][n];
                s[0] = d(b, s[2]);
                match self.scfi[ch][n] {
                    0 => { s[1] = d(b, s[0]); s[2] = d(b, s[1]); }
                    1 => { s[1] = d(b, s[0]); s[2] = s[1]; }
                    2 => { s[1] = s[0]; s[2] = d(b, s[1]); }
                    _ => { s[1] = s[0]; s[2] = s[0]; }
                }
                for x in s.iter_mut() { if *x > 1024 { *x = 0x8080; } }
            }
        }
        if !full { return Ok(()); }
        for n in 0..used {
            for ch in 0..2 {
                let r = self.res[ch][n];
                if r == -1 {
                    for k in 0..36 { let v = self.noise(); self.q[ch][n][k] = v; }
                    continue;
                }
                let q = &mut self.q[ch][n];
                match r {
                    1 => {
                        let v = &t.v7_q[0][b.bit() as usize];
                        for k in (0..36).step_by(3) {
                            let i = v.dec(b);
                            q[k] = i % 3 - 1;
                            q[k + 1] = (i / 3) % 3 - 1;
                            q[k + 2] = i / 9 - 1;
                        }
                    }
                    2 => {
                        let v = &t.v7_q[1][b.bit() as usize];
                        for k in (0..36).step_by(2) {
                            let i = v.dec(b);
                            q[k] = i % 5 - 2;
                            q[k + 1] = i / 5 - 2;
                        }
                    }
                    3..=7 => {
                        let v = &t.v7_q[r as usize - 1][b.bit() as usize];
                        for x in q.iter_mut() { *x = v.dec(b); }
                    }
                    8..=17 => {
                        let d = dc(r);
                        for x in q.iter_mut() { *x = b.bits(r as u32 - 1) as i32 - d; }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// One SV8 frame; `key` for the first of an audio packet (coded without reference to the frame before).
    fn sv8(&mut self, b: &mut Br, t: &Tabs, key: bool) -> Result<(), ()> {
        let used = if key {
            trunc(b, self.max_band as u32 + 2) as usize
        } else {
            let u = self.last_used + t.v8_bands.dec(b) as usize;
            if u > 32 { u - 33 } else { u }
        };
        if used > self.max_band + 1 || used > 32 { return Err(()); }
        self.last_used = used;
        self.used = used;
        if used > 0 {
            for ch in 0..2 {
                let mut r = t.v8_res[0].dec(b);
                if r > 15 { r -= 17; }
                self.res[ch][used - 1] = r;
            }
            for n in (0..used - 1).rev() {
                for ch in 0..2 {
                    let prev = self.res[ch][n + 1];
                    let mut r = t.v8_res[(prev > 2) as usize].dec(b) + prev;
                    if r > 15 { r -= 17; }
                    self.res[ch][n] = r;
                }
            }
            if self.ms {
                let tot = (0..used).filter(|&n| self.res[0][n] != 0 || self.res[1][n] != 0).count() as u32;
                let cnt = trunc(b, tot + 1);
                let mut m = mask_dec(b, t, tot, cnt);
                for n in (0..used).rev() {
                    self.msf[n] = false;
                    if self.res[0][n] != 0 || self.res[1][n] != 0 {
                        self.msf[n] = m & 1 != 0;
                        m >>= 1;
                    }
                }
            }
        }
        for n in used..32 { self.res[0][n] = 0; self.res[1][n] = 0; }
        if key { self.fresh = [[true; 32]; 2]; }
        for n in 0..used {
            let (l, r) = (self.res[0][n] != 0, self.res[1][n] != 0);
            let cnt = l as usize + r as usize;
            if cnt == 0 { continue; }
            let x = t.v8_scfi[cnt - 1].dec(b) as u32;
            if l { self.scfi[0][n] = (x >> (2 * (cnt - 1))) & 3; }
            if r { self.scfi[1][n] = x & 3; }
        }
        for n in 0..used {
            for ch in 0..2 {
                if self.res[ch][n] == 0 { continue; }
                let s = &mut self.scf[ch][n];
                if self.fresh[ch][n] {
                    s[0] = b.bits(7) as i32 - 6;
                    self.fresh[ch][n] = false;
                } else {
                    let mut x = t.v8_dscf[1].dec(b);
                    if x == 64 { x += b.bits(6) as i32; }
                    s[0] = ((s[2] - 25 + x) & 127) - 6;
                }
                for m in 0..2 {
                    if (self.scfi[ch][n] << m) & 2 == 0 {
                        let mut x = t.v8_dscf[0].dec(b);
                        if x == 31 { x = 64 + b.bits(6) as i32; }
                        s[m + 1] = ((s[m] - 25 + x) & 127) - 6;
                    } else {
                        s[m + 1] = s[m];
                    }
                }
            }
        }
        const THRES: [i32; 9] = [0, 0, 3, 0, 0, 1, 3, 4, 8];
        for n in 0..used {
            for ch in 0..2 {
                let r = self.res[ch][n];
                match r {
                    0 => {}
                    -1 => for k in 0..36 { let v = self.noise(); self.q[ch][n][k] = v; },
                    1 => {
                        let q = &mut self.q[ch][n];
                        for half in 0..2 {
                            let cnt = t.v8_q1.dec(b) as u32;
                            let mut m = mask_dec(b, t, 18, cnt);
                            for x in &mut q[half * 18..half * 18 + 18] {
                                *x = if m & (1 << 17) != 0 { (b.bit() as i32) * 2 - 1 } else { 0 };
                                m <<= 1;
                            }
                        }
                    }
                    2 => {
                        let q = &mut self.q[ch][n];
                        let mut c = 2 * THRES[2];
                        for k in (0..36).step_by(3) {
                            let i = t.v8_q2[(c > THRES[2]) as usize].dec(b);
                            q[k] = i % 5 - 2;
                            q[k + 1] = (i / 5) % 5 - 2;
                            q[k + 2] = i / 25 - 2;
                            c = (c >> 1) + (q[k].abs() + q[k + 1].abs() + q[k + 2].abs());
                        }
                    }
                    3 | 4 => {
                        let q = &mut self.q[ch][n];
                        let v = &t.v8_q34[r as usize - 3];
                        for k in (0..36).step_by(2) {
                            let i = v.dec(b);
                            q[k] = (i << 28) >> 28;
                            q[k + 1] = i >> 4;
                        }
                    }
                    5..=8 => {
                        let q = &mut self.q[ch][n];
                        let th = THRES[r as usize];
                        let v = &t.v8_q58[r as usize - 5];
                        let mut c = 2 * th;
                        for x in q.iter_mut() {
                            *x = v[(c > th) as usize].dec(b);
                            c = (c >> 1) + x.abs();
                        }
                    }
                    _ => {
                        let q = &mut self.q[ch][n];
                        let (extra, d) = (r as u32 - 9, dc(r));
                        for x in q.iter_mut() {
                            let v = t.v8_q9up.dec(b);
                            *x = ((v << extra) | b.bits(extra) as i32) - d;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Dequantises this frame's bands into subband samples, [ch][time][band].
    fn subbands(&self, t: &Tabs, y: &mut [[[f32; 32]; 36]; 2]) {
        for ch in y.iter_mut() { for row in ch.iter_mut() { row.fill(0.0); } }
        for n in 0..self.used {
            for ch in 0..2 {
                let r = self.res[ch][n];
                if r == 0 { continue; }
                let c = t.cc[(r + 1) as usize];
                for k in 0..3 {
                    let f = c * t.scf[(self.scf[ch][n][k] & 0xFF) as usize];
                    for j in 0..12 { y[ch][k * 12 + j][n] = f * self.q[ch][n][k * 12 + j] as f32; }
                }
            }
            if self.msf[n] {
                for i in 0..36 {
                    let (m, s) = (y[0][i][n], y[1][i][n]);
                    y[0][i][n] = m + s;
                    y[1][i][n] = m - s;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// synthesis

/// The MPEG-1 polyphase synthesis filterbank for one channel: the last 16 matrixed blocks (newest at `head`).
struct Synth { v: [[f32; 64]; 16], head: usize }
impl Synth {
    fn new() -> Synth { Synth { v: [[0.0; 64]; 16], head: 0 } }
    /// 32 subband samples (only the first `used` can be non-zero) in, 32 output samples out.
    #[inline]
    fn block(&mut self, s: &[f32; 32], used: usize, t: &Tabs, out: &mut [f32; 32]) {
        // V[i] = Σ_k s[k] cos((16 + i)(2k + 1)π/64), from the 32 values c[m] = Σ_k s[k] cos(m(2k + 1)π/64)
        let mut c = [0f32; 32];
        for (x, row) in s[..used].iter().zip(&t.cos) {
            if *x != 0.0 { for (c, r) in c.iter_mut().zip(row) { *c += x * r; } }
        }
        self.head = (self.head + 15) & 15;
        let v = &mut self.v[self.head];
        v[..16].copy_from_slice(&c[16..]);
        v[16] = 0.0;
        for i in 17..48 { v[i] = -c[48 - i]; }
        for i in 48..64 { v[i] = -c[i - 48]; }
        *out = [0.0; 32];
        for i in 0..8 {
            let a = &self.v[(self.head + 2 * i) & 15];
            let b = &self.v[(self.head + 2 * i + 1) & 15];
            let w = &t.win[i];
            for j in 0..32 { out[j] += a[j] * w[j] + b[32 + j] * w[32 + j]; }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// files

struct Hdr {
    sv8: bool,
    rate: u32,
    ch: usize,
    ms: bool,
    max_band: usize,
    /// the output's length in frames, and how many synthesised samples come before it
    len: u64,
    skip: u64,
    /// where the stream starts (after an ID3v2 tag) and where the audio data ends (before APE / ID3v1 tags)
    base: u64,
    end: u64,
    id3v2: bool,
    /// SV7: the frame count, and the first frame's bit offset from `base`
    frames7: u64,
    bit0: u64,
    /// SV8: the first audio packet's file offset, frames per packet (log2), the seek table's offset
    ap0: u64,
    pwr: u32,
    st: Option<u64>,
    rg: [Option<f32>; 4],
}

fn rd<const N: usize>(f: &mut File, at: u64) -> Option<[u8; N]> {
    let mut b = [0u8; N];
    f.seek(SeekFrom::Start(at)).ok()?;
    f.read_exact(&mut b).ok()?;
    Some(b)
}

/// Where the audio data ends: before an ID3v1 tag and an APEv2 tag at the end, if there are.
fn data_end(f: &mut File, flen: u64) -> u64 {
    let mut end = flen;
    if flen >= 128 && rd::<3>(f, flen - 128).map_or(false, |t| &t == b"TAG") { end = flen - 128; }
    if end >= 32 {
        if let Some(ft) = rd::<32>(f, end - 32) {
            if &ft[0..8] == b"APETAGEX" {
                let size = u32::from_le_bytes([ft[12], ft[13], ft[14], ft[15]]) as u64;
                let flags = u32::from_le_bytes([ft[20], ft[21], ft[22], ft[23]]);
                let total = size + if flags & 0x8000_0000 != 0 { 32 } else { 0 };
                if size >= 32 && total <= end { end -= total; }
            }
        }
    }
    end
}

fn skip_id3v2(f: &mut File) -> u64 {
    let mut at = 0u64;
    while let Some(h) = rd::<10>(f, at) {
        if &h[0..3] != b"ID3" || h[6..10].iter().any(|&b| b & 0x80 != 0) { break; }
        let size = h[6..10].iter().fold(0u64, |s, &b| (s << 7) | b as u64);
        at += 10 + size + if h[5] & 0x10 != 0 { 10 } else { 0 };
    }
    at
}

fn crc32(b: &[u8]) -> u32 {
    static T: OnceLock<[u32; 256]> = OnceLock::new();
    let t = T.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 { c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 }; }
            *e = c;
        }
        t
    });
    !b.iter().fold(!0u32, |c, &x| t[((c ^ x as u32) & 0xFF) as usize] ^ (c >> 8))
}

/// Moves a buffered reader to `at`, keeping its buffer when `at` is inside it.
fn goto(f: &mut BufReader<File>, at: u64) -> Option<()> {
    let cur = f.stream_position().ok()?;
    f.seek_relative(at as i64 - cur as i64).ok()
}

/// An SV8 packet header at `at`: its key, header length, and whole length (header included).
fn packet_at(f: &mut BufReader<File>, at: u64, end: u64) -> Option<([u8; 2], u64, u64)> {
    if at + 3 > end { return None; }
    goto(f, at)?;
    let mut key = [0u8; 2];
    f.read_exact(&mut key).ok()?;
    if !key.iter().all(|c| c.is_ascii_uppercase()) { return None; }
    let (mut size, mut n) = (0u64, 2u64);
    loop {
        let mut b = [0u8; 1];
        f.read_exact(&mut b).ok()?;
        n += 1;
        size = (size << 7) | (b[0] & 0x7F) as u64;
        if b[0] & 0x80 == 0 { break; }
        if n > 10 { return None; }
    }
    if size < n || at + size > end { return None; }
    Some((key, n, size))
}

fn header(path: &Path) -> Result<Hdr, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let flen = f.metadata().map_err(|e| e.to_string())?.len();
    let base = skip_id3v2(&mut f);
    let end = data_end(&mut f, flen).max(base);
    let magic = rd::<4>(&mut f, base).ok_or("not a Musepack file")?;
    if &magic[0..3] == b"MP+" {
        if magic[3] & 15 != 7 { return Err(format!("unsupported Musepack stream version {}", magic[3] & 15)); }
        let h = rd::<28>(&mut f, base).ok_or("truncated Musepack header")?;
        let w = |i: usize| u32::from_le_bytes([h[4 * i], h[4 * i + 1], h[4 * i + 2], h[4 * i + 3]]);
        let frames = w(1) as u64;
        let ms = w(2) & 0x4000_0000 != 0;
        let max_band = ((w(2) >> 24) & 63) as usize;
        let rate = RATES[((w(2) >> 16) & 3) as usize];
        if max_band >= 32 { return Err(format!("bad Musepack band count {max_band}")); }
        let (tg, lfs) = (w(5) >> 31 != 0, ((w(5) >> 20) & 0x7FF) as u64);
        if lfs > FRAME as u64 { return Err("bad Musepack last frame length".into()); }
        let lfs = if lfs == 0 { FRAME as u64 } else { lfs };
        let len = if frames == 0 { 0 } else if tg { frames * FRAME as u64 - FRAME as u64 + lfs } else { (frames * FRAME as u64).saturating_sub(DELAY) };
        let gain = |g: u32| { let g = g as i16; if g != 0 { Some(g as f32 / 100.0) } else { None } };
        let peak = |p: u32| { let p = p as u16; if p != 0 { Some(p as f32 / 32768.0) } else { None } };
        let rg = [gain(w(3) >> 16), peak(w(3) & 0xFFFF), gain(w(4) >> 16), peak(w(4) & 0xFFFF)];
        return Ok(Hdr {
            sv8: false, rate, ch: 2, ms, max_band, len, skip: DELAY, base, end, id3v2: base > 0,
            frames7: frames, bit0: 6 * 32 + 8, ap0: 0, pwr: 0, st: None, rg,
        });
    }
    if &magic != b"MPCK" {
        return Err("not a Musepack SV7 / SV8 stream (SV4–SV6 are not supported)".into());
    }
    let mut f = BufReader::new(f);
    let mut at = base + 4;
    let mut sh: Option<(u32, usize, usize, bool, u32, u64, u64)> = None;
    let mut rg = [None; 4];
    let mut st = None;
    for _ in 0..4096 {
        let (key, hl, size) = packet_at(&mut f, at, end).ok_or("bad Musepack SV8 packet")?;
        if &key == b"AP" {
            let (rate, ch, max_band, ms, pwr, samples, silence) = sh.ok_or("Musepack SV8 stream header missing")?;
            return Ok(Hdr {
                sv8: true, rate, ch, ms, max_band, len: samples - silence, skip: DELAY + silence, base, end,
                id3v2: base > 0, frames7: 0, bit0: 0, ap0: at, pwr, st, rg,
            });
        }
        if &key == b"SE" { break; }
        let n = (size - hl) as usize;
        if matches!(&key, b"SH" | b"RG" | b"SO") && n <= 1024 {
            let mut p = vec![0u8; n];
            goto(&mut f, at + hl).ok_or("read error")?;
            f.read_exact(&mut p).map_err(|e| e.to_string())?;
            let mut b = Br { d: &p, pos: 0 };
            match &key {
                b"SH" => {
                    if n < 6 || crc32(&p[4..]) != u32::from_be_bytes([p[0], p[1], p[2], p[3]]) {
                        return Err("Musepack SV8 header CRC mismatch".into());
                    }
                    b.pos = 32;
                    if b.bits(8) != 8 { return Err("unsupported Musepack SV8 stream version".into()); }
                    let samples = b.varint();
                    let silence = b.varint();
                    let fi = b.bits(3) as usize;
                    let max_band = b.bits(5) as usize + 1;
                    let ch = b.bits(4) as usize + 1;
                    let ms = b.bit() != 0;
                    let pwr = b.bits(3) * 2;
                    if b.pos > n * 8 { return Err("truncated Musepack SV8 header".into()); }
                    if fi >= 4 { return Err("bad Musepack sample rate".into()); }
                    if ch > 2 { return Err(format!("Musepack with {ch} channels is not supported")); }
                    if silence > samples || samples > 1 << 48 { return Err("bad Musepack length".into()); }
                    sh = Some((RATES[fi], ch, max_band, ms, pwr, samples, silence));
                }
                b"RG" => {
                    if b.bits(8) == 1 && n >= 9 {
                        let mut v = [0u32; 4];
                        for x in &mut v { *x = b.bits(16); }
                        // loudness in dB × 256 against 64.82 dB, peaks as 20·log10(16-bit peak) × 256
                        let gain = |g: u32| if g != 0 { Some(64.82 - g as f32 / 256.0) } else { None };
                        let peak = |p: u32| if p != 0 { Some(10f32.powf(p as f32 / 5120.0) / 32768.0) } else { None };
                        rg = [gain(v[0]), peak(v[1]), gain(v[2]), peak(v[3])];
                    }
                }
                _ => {
                    // SO: the seek table's offset from this packet
                    let off = b.varint();
                    if off > 0 { st = Some(at + off); }
                }
            }
        } else if &key == b"ST" {
            st = Some(at);
        }
        at += size;
    }
    Err("no audio in Musepack SV8 stream".into())
}

/// SV8 seek table: the file offset of every 2^`d`-th audio packet (packet i << d at entry i).
fn seek_table(f: &mut BufReader<File>, h: &Hdr, at: u64) -> Option<(u32, Vec<u64>)> {
    let (key, hl, size) = packet_at(f, at, h.end)?;
    if &key != b"ST" || size - hl > 16 << 20 { return None; }
    let mut p = vec![0u8; (size - hl) as usize];
    goto(f, at + hl)?;
    f.read_exact(&mut p).ok()?;
    let mut b = Br { d: &p, pos: 0 };
    let n = b.varint();
    let d = b.bits(4);
    let blocks = (h.len + h.skip) / (FRAME as u64) / (1u64 << h.pwr) + 2;
    if n == 0 || n > blocks { return None; }
    let mut pos = Vec::with_capacity(n as usize);
    pos.push(h.base + b.varint());
    if n > 1 { pos.push(h.base + b.varint()); }
    let limit = p.len() * 8;
    for _ in 2..n {
        if b.pos + 13 > limit { return None; }
        let mut z = 0i64;
        while b.bit() == 0 {
            z += 1;
            if z > 33 { return None; }
        }
        let mut t = (z << 12) + b.bits(12) as i64;
        if t & 1 != 0 { t = -(t & !1); }
        let (p0, p1) = (pos[pos.len() - 1] as i64, pos[pos.len() - 2] as i64);
        let v = (t >> 1) + 2 * p0 - p1;
        if v < 0 { return None; }
        pos.push(v as u64);
    }
    Some((d, pos))
}

// ---------------------------------------------------------------------------------------------------------------
// the stream

/// SV7's bit stream: 32-bit little-endian words, read MSB first. `buf` holds words byte-swapped (so a plain
/// MSB-first byte reader reads them) from absolute bit `buf_bit` (bits count from the stream's start).
struct Sv7 { f: File, base: u64, end: u64, buf: Vec<u8>, buf_bit: u64, data_bits: u64, pos: u64, next: u64, frames: u64 }
impl Sv7 {
    /// Makes `buf` hold the stream's bits [from, to); false when the stream ends first.
    fn fill(&mut self, from: u64, to: u64) -> bool {
        let keep = from / 32 * 4; // byte offset of the word holding `from`
        let drop = (keep - self.buf_bit / 8) as usize;
        if drop >= 1 << 18 {
            self.buf.drain(..drop.min(self.buf.len()));
            self.buf_bit += drop as u64 * 8;
        }
        while self.buf_bit + self.buf.len() as u64 * 8 < to {
            let at = self.base + self.buf_bit / 8 + self.buf.len() as u64;
            if at >= self.end { return false; }
            let want = (self.end - at).min(1 << 18) as usize;
            let old = self.buf.len();
            self.buf.resize(old + want, 0);
            if self.f.seek(SeekFrom::Start(at)).is_err() || self.f.read_exact(&mut self.buf[old..]).is_err() {
                self.buf.truncate(old);
                return false;
            }
            self.buf.resize(old + want.div_ceil(4) * 4, 0);
            for w in self.buf[old..].chunks_exact_mut(4) { w.reverse(); }
        }
        to <= self.data_bits
    }
}

/// SV8's packets: the current audio packet's bytes, where its next frame starts, and how many frames it has left.
struct Sv8 { f: BufReader<File>, end: u64, at: u64, pay: Vec<u8>, bit: usize, left: u32, broken: bool, pwr: u32 }
impl Sv8 {
    /// Loads the next audio packet; false at the stream's end (or where it stops making sense).
    fn packet(&mut self) -> bool {
        loop {
            let Some((key, hl, size)) = packet_at(&mut self.f, self.at, self.end) else { return false };
            let at = self.at;
            self.at += size;
            match &key {
                b"AP" => {
                    if size - hl > 1 << 28 { return false; }
                    self.pay.resize((size - hl) as usize, 0);
                    if goto(&mut self.f, at + hl).is_none() || self.f.read_exact(&mut self.pay).is_err() { return false; }
                    self.bit = 0;
                    self.left = 1 << self.pwr;
                    self.broken = false;
                    return true;
                }
                b"SE" => return false,
                _ => {}
            }
        }
    }
}

enum Src { V7(Sv7), V8(Sv8) }

/// SV7 seeking re-reads the scale factors of every frame before the target; the state is remembered every `SNAP`
/// frames for the last few files (taken by any decode, playback included), so a seek scans only from the nearest.
const SNAP: u64 = 256;
struct Snap { pos: u64, scf: [[[i32; 3]; 32]; 2] }
struct Known { id: FileId, snaps: Vec<Snap> }
type FileId = (std::path::PathBuf, u64, Option<std::time::SystemTime>);

fn known() -> &'static std::sync::Mutex<Vec<Known>> {
    static K: OnceLock<std::sync::Mutex<Vec<Known>>> = OnceLock::new();
    K.get_or_init(Default::default)
}

fn file_id(path: &Path) -> Option<FileId> {
    let m = std::fs::metadata(path).ok()?;
    Some((path.to_path_buf(), m.len(), m.modified().ok()))
}

/// Notes the state before frame `frame` (a multiple of SNAP) if it extends what is known of the file.
fn remember(id: &FileId, frame: u64, pos: u64, scf: &[[[i32; 3]; 32]; 2]) {
    let Ok(mut k) = known().lock() else { return };
    let i = match k.iter().position(|e| &e.id == id) {
        Some(i) => i,
        None => {
            if frame != 0 { return; }
            if k.len() >= 8 { k.remove(0); }
            k.push(Known { id: id.clone(), snaps: Vec::new() });
            k.len() - 1
        }
    };
    let s = &mut k[i].snaps;
    if s.len() as u64 * SNAP == frame { s.push(Snap { pos, scf: *scf }); }
}

/// The latest remembered state at or before frame `frame`: (frame, bit position, scale factors).
fn recall(id: &FileId, frame: u64) -> Option<(u64, u64, [[[i32; 3]; 32]; 2])> {
    let k = known().lock().ok()?;
    let e = k.iter().find(|e| &e.id == id)?;
    let i = ((frame / SNAP) as usize).min(e.snaps.len().checked_sub(1)?);
    Some((i as u64 * SNAP, e.snaps[i].pos, e.snaps[i].scf))
}

struct Mpc {
    rate: u32,
    ch: usize,
    src: Src,
    /// SV7: the file, for the remembered seek states
    id: Option<FileId>,
    dec: Dec,
    syn: [Synth; 2],
    /// the next frame to read, the first one to synthesise (those before only carry state), and how many there are
    frame: u64,
    synth_from: u64,
    frames: u64,
    /// in synthesised samples: the next one to hand out, and the end
    want: u64,
    stop: u64,
    /// frames of silence put in after the data ran out (to flush the filterbank)
    flushed: u32,
    y: Box<[[[f32; 32]; 36]; 2]>,
    pcm: Vec<f32>,
    have: usize,
    pos: usize,
}

impl Mpc {
    /// Reads the next frame into `dec`: Some(true) decoded, Some(false) decoded as silence (broken), None: no more.
    fn next_frame(&mut self, full: bool) -> Option<bool> {
        let t = tabs();
        let frame = self.frame;
        self.dec.seed(frame);
        match &mut self.src {
            Src::V7(s) => {
                if s.next >= s.frames { return None; }
                if s.next % SNAP == 0 {
                    if let Some(id) = &self.id { remember(id, s.next, s.pos, &self.dec.scf); }
                }
                if !s.fill(s.pos, s.pos + 20) { return None; }
                let size = Br { d: &s.buf, pos: (s.pos - s.buf_bit) as usize }.bits(20) as u64;
                // shorter than the band header alone, or longer than every band at 16 bits: the stream is lost
                if size < 8 + 2 * self.dec.max_band as u64 || size > 1 << 17 { return None; }
                let (start, end) = (s.pos + 20, s.pos + 20 + size);
                if !s.fill(s.pos, end) { return None; }
                s.pos = end;
                s.next += 1;
                let mut b = Br { d: &s.buf, pos: (start - s.buf_bit) as usize };
                let ok = self.dec.sv7(&mut b, t, full).is_ok() && (b.pos as u64) <= end - s.buf_bit;
                if !ok { self.dec.silence(); }
                Some(ok)
            }
            Src::V8(s) => {
                let key = s.left == 0;
                if key && !s.packet() { return None; }
                s.left -= 1;
                if s.broken {
                    self.dec.silence();
                    return Some(false);
                }
                let mut b = Br { d: &s.pay, pos: s.bit };
                let ok = self.dec.sv8(&mut b, t, key).is_ok() && b.pos <= s.pay.len() * 8;
                s.bit = b.pos;
                if !ok {
                    s.broken = true;
                    self.dec.silence();
                }
                Some(ok)
            }
        }
    }

    /// Decodes and synthesises the next frame into `pcm`; false at the end.
    fn step(&mut self) -> bool {
        loop {
            if self.frame >= self.frames { return false; }
            let render = self.frame >= self.synth_from;
            match self.next_frame(render) {
                Some(_) => {}
                // the data ended: one frame of silence lets the filterbank's tail out, then that's all
                None if self.flushed == 0 && render => {
                    self.flushed = 1;
                    self.dec.silence();
                    if let Src::V7(s) = &mut self.src { s.next = s.frames; }
                }
                None => { self.frames = self.frame; return false; }
            }
            let f0 = self.frame * FRAME as u64;
            self.frame += 1;
            if !render { continue; }
            let t = tabs();
            self.dec.subbands(t, &mut self.y);
            let ch = self.ch;
            self.pcm.resize(FRAME * ch, 0.0);
            let mut o = [0f32; 32];
            for c in 0..ch {
                for i in 0..36 {
                    self.syn[c].block(&self.y[c][i], self.dec.used, t, &mut o);
                    for (j, x) in o.iter().enumerate() { self.pcm[(i * 32 + j) * ch + c] = *x; }
                }
            }
            let lo = self.want.max(f0);
            let hi = self.stop.min(f0 + FRAME as u64);
            if self.flushed == 1 { self.frames = self.frame; }
            if lo >= hi { continue; }
            self.pos = (lo - f0) as usize;
            self.have = (hi - f0) as usize;
            self.want = hi;
            return true;
        }
    }
}

impl Stream for Mpc {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.ch as u16 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        if self.pos >= self.have && !self.step() { return false; }
        let n = (self.have - self.pos).min(CHUNK);
        out.extend_from_slice(&self.pcm[self.pos * self.ch..(self.pos + n) * self.ch]);
        self.pos += n;
        true
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let h = header(path)?;
    let want = if at.is_finite() && at > 0.0 { ((at * h.rate as f64).round() as u64).min(h.len) } else { 0 };
    let stop = h.skip + h.len;
    let frames = stop.div_ceil(FRAME as u64);
    // the target's frame, and the one before it to settle the filterbank
    let target = (h.skip + want) / FRAME as u64;
    let synth_from = target.saturating_sub(1);
    let f = File::open(path).map_err(|e| e.to_string())?;
    let mut dec = Dec::new(h.max_band, h.ms);
    let id = if h.sv8 { None } else { file_id(path) };
    let (src, frame) = if !h.sv8 {
        let data_bits = (h.end - h.base) * 8;
        let (mut pos, mut next) = (h.bit0, 0);
        if let Some((fr, p, scf)) = id.as_ref().and_then(|id| recall(id, synth_from)) {
            (pos, next) = (p, fr);
            dec.scf = scf;
        }
        (Src::V7(Sv7 { f, base: h.base, end: h.end, buf: Vec::new(), buf_bit: 0, data_bits, pos, next, frames: h.frames7 }), next)
    } else {
        let mut f = BufReader::with_capacity(1 << 16, f);
        // the audio packet holding `synth_from`: from the seek table if there is a usable one, else by walking
        let block = synth_from >> h.pwr;
        let (mut at, mut i) = (h.ap0, 0u64);
        if block > 0 {
            if let Some((d, pos)) = h.st.and_then(|st| seek_table(&mut f, &h, st)) {
                let j = ((block >> d) as usize).min(pos.len() - 1);
                if j > 0 && packet_at(&mut f, pos[j], h.end).map_or(false, |p| &p.0 == b"AP") {
                    at = pos[j];
                    i = (j as u64) << d;
                }
            }
            while i < block {
                let Some((key, _, size)) = packet_at(&mut f, at, h.end) else { break };
                if &key == b"SE" { break; }
                if &key == b"AP" { i += 1; }
                at += size;
            }
        }
        (Src::V8(Sv8 { f, end: h.end, at, pay: Vec::new(), bit: 0, left: 0, broken: false, pwr: h.pwr }), i << h.pwr)
    };
    let s = Mpc {
        rate: h.rate, ch: h.ch, src, id, dec, syn: [Synth::new(), Synth::new()],
        frame, synth_from, frames, want: h.skip + want, stop, flushed: 0,
        y: Box::new([[[0.0; 32]; 36]; 2]), pcm: Vec::new(), have: 0, pos: 0,
    };
    Ok((Box::new(s), want))
}

pub fn probe(path: &Path) -> Option<Info> {
    let h = header(path).ok()?;
    let mut i = Info { secs: h.len as f64 / h.rate as f64, ..Default::default() };
    tags::apev2(path, &mut i);
    if h.id3v2 { tags::id3v2_at(path, 0, &mut i); }
    tags::id3v1(path, &mut i);
    // ReplayGain from the stream header when no tag gave it
    if i.rg_track_gain.is_none() && i.rg_album_gain.is_none() {
        [i.rg_track_gain, i.rg_track_peak, i.rg_album_gain, i.rg_album_peak] = h.rg;
    }
    Some(i)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kraft(v: &Vlc) -> f64 { v.lens.iter().map(|&l| 0.5f64.powi(l as i32)).sum() }

    #[test]
    fn codes_are_complete() {
        let t = tabs();
        let mut all: Vec<&Vlc> = vec![&t.v7_scfi, &t.v7_dscf, &t.v7_hdr, &t.v8_bands, &t.v8_q1, &t.v8_q9up];
        for p in t.v7_q.iter().chain(&t.v8_q58) { all.extend(p.iter()); }
        for p in [&t.v8_scfi, &t.v8_dscf, &t.v8_res, &t.v8_q2, &t.v8_q34] { all.extend(p.iter()); }
        for v in all { assert!((kraft(v) - 1.0).abs() < 1e-12, "incomplete code: {}", kraft(v)); }
        // every symbol consumed, sizes as the format has them
        assert_eq!(t.v8_q9up.syms.len(), 256);
        assert_eq!(t.v8_dscf[1].syms.len(), 65);
        assert_eq!(t.v7_q[6][1].syms.len(), 63);
    }

    #[test]
    fn vlc_roundtrip() {
        // encode each symbol of a table with its code, then decode the concatenation
        let t = tabs();
        for v in [&t.v8_q9up, &t.v7_q[6][1], &t.v8_bands] {
            let mut bits: Vec<bool> = Vec::new();
            for (i, &l) in v.lens.iter().enumerate() {
                for k in 0..l { bits.push(v.codes[i] >> (31 - k) & 1 != 0); }
            }
            let bytes: Vec<u8> = bits.chunks(8).map(|c| c.iter().enumerate().fold(0u8, |a, (k, &b)| a | ((b as u8) << (7 - k)))).collect();
            let mut b = Br { d: &bytes, pos: 0 };
            for &s in &v.syms { assert_eq!(v.dec(&mut b), s as i32); }
        }
    }

    #[test]
    fn truncated_binary() {
        // n = 5: 0,1,2 in 2 bits; 3,4 in 3 bits
        let d = [0b1111_0000u8, 0];
        let mut b = Br { d: &d, pos: 0 };
        assert_eq!(trunc(&mut b, 5), 4); // "11" ≥ lost (3): one more bit, (3 << 1 | 1) − 3
        assert_eq!(trunc(&mut b, 5), 2); // "10" < 3
        assert_eq!(b.pos, 5);
        let t = tabs();
        assert_eq!(t.binom[32][16], 601_080_390);
        assert_eq!(t.binom[18][9], 48620);
    }

    #[test]
    fn synthesis_passes_a_subband_tone() {
        // a constant in subband 0 comes out as a constant (DC) once the filter fills, at ~the same level
        let t = tabs();
        let mut s = Synth::new();
        let mut x = [0f32; 32];
        x[0] = 0.5;
        let mut o = [0f32; 32];
        for _ in 0..40 { s.block(&x, 1, t, &mut o); }
        for v in o { assert!((v - 0.5).abs() < 0.01, "{v}"); }
    }

    #[test]
    fn garbage_frames_dont_panic() {
        let t = tabs();
        let mut x = 0x1234_5678u32;
        for len in [0usize, 1, 7, 64, 1000, 20000] {
            let d: Vec<u8> = (0..len).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect();
            for mb in [0usize, 15, 31] {
                for ms in [false, true] {
                    let mut dec = Dec::new(mb, ms);
                    let mut y = Box::new([[[0f32; 32]; 36]; 2]);
                    for k in 0..4 {
                        let mut b = Br { d: &d, pos: k * 13 };
                        let _ = dec.sv7(&mut b, t, true);
                        dec.subbands(t, &mut y);
                        let mut b = Br { d: &d, pos: k * 7 };
                        let _ = dec.sv8(&mut b, t, k == 0);
                        dec.subbands(t, &mut y);
                    }
                    let ones = vec![0xFFu8; len];
                    let mut b = Br { d: &ones, pos: 0 };
                    let _ = dec.sv7(&mut b, t, true);
                    let mut b = Br { d: &ones, pos: 0 };
                    let _ = dec.sv8(&mut b, t, true);
                }
            }
        }
    }

    fn all(s: &mut Box<dyn Stream>) -> Vec<f32> {
        let mut v = Vec::new();
        let mut guard = 0;
        while s.read(&mut v) { guard += 1; assert!(guard < 10_000_000); }
        v
    }

    /// MPC_SEEK=<file>;<file>… decodes each whole, then opens it at many points (in one process, so the SV7
    /// remembered states are used too) and checks every seek against the whole decode, sample for sample.
    #[test]
    fn seek_env() {
        let Ok(v) = std::env::var("MPC_SEEK") else { return };
        for p in v.split(';').filter(|p| !p.is_empty()) {
            let p = Path::new(p);
            let h = header(p).unwrap();
            if let Some(st) = h.st {
                let mut f = BufReader::new(File::open(p).unwrap());
                let t = seek_table(&mut f, &h, st);
                let ok = t.as_ref().map(|(_, pos)| pos.iter().all(|&a| packet_at(&mut f, a, h.end).map_or(false, |k| &k.0 == b"AP")));
                println!("{}: seek table 2^{:?} packets apart, {:?} entries, all at audio packets: {:?}", p.display(), t.as_ref().map(|t| t.0), t.as_ref().map(|t| t.1.len()), ok);
            }
            let t0 = std::time::Instant::now();
            let (mut s, _) = open(p, 0.0).unwrap();
            let ch = s.channels() as usize;
            let full = all(&mut s);
            println!("{}: {} frames (header says {}), {:.0} ms", p.display(), full.len() / ch, h.len, t0.elapsed().as_secs_f64() * 1000.0);
            assert_eq!((full.len() / ch) as u64, h.len);
            let rate = h.rate as f64;
            let n = h.len as f64 / rate;
            let mut pts: Vec<f64> = (0..23).map(|i| n * i as f64 / 22.0).collect();
            pts.extend([0.001, 480.0 / rate, 481.0 / rate, 671.0 / rate, 1152.0 / rate, 1633.0 / rate, n - 1.0 / rate, n * 0.73, n * 0.31, n * 0.99]);
            for at in pts {
                let t0 = std::time::Instant::now();
                let (mut s, k) = open(p, at).unwrap();
                let open_ms = t0.elapsed().as_secs_f64() * 1000.0;
                let mut first = Vec::new();
                s.read(&mut first);
                let first_ms = t0.elapsed().as_secs_f64() * 1000.0;
                let mut rest = all(&mut s);
                first.append(&mut rest);
                let want = &full[(k as usize * ch).min(full.len())..];
                assert_eq!(k, ((at * rate).round() as u64).min(h.len));
                assert!(first.len() == want.len() && first.iter().zip(want).all(|(a, b)| a.to_bits() == b.to_bits()), "{} @ {at}: {} vs {}", p.display(), first.len(), want.len());
                println!("  @{at:.4}s → frame {k}: exact, open {open_ms:.1} ms, first read {first_ms:.1} ms");
            }
        }
    }

    /// MPC_PROBE=<file>;<file>… prints what probe finds (run with --nocapture)
    #[test]
    fn probe_env() {
        let Ok(v) = std::env::var("MPC_PROBE") else { return };
        for p in v.split(';').filter(|p| !p.is_empty()) {
            let i = probe(Path::new(p));
            println!("{p}: {:?}", i.map(|i| (i.secs, i.title, i.artist, i.album, i.year, i.track, i.art.map(|a| a.len()), i.rg_track_gain, i.rg_track_peak, i.rg_album_gain, i.rg_album_peak)));
        }
    }
}
