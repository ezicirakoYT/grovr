//! CRI HCA. A header of chunks ("HCA", fmt, comp or dec, then optional vbr, ath, loop, ciph, rva, comm, pad;
//! names masked with 0x7F7F7F7F, the whole CRC-16 checked), then fixed-size frames of 1024 samples per channel,
//! each with a sync word and its own CRC-16. A frame holds per channel the scalefactors, the intensity-stereo
//! (or high-frequency) parameters and 8 subframes × 128 quantized spectral lines, decoded as: resolutions from
//! scalefactors against a noise level and the ATH curve, dequantize, fill unsent lines with noise (v3) and the high
//! band from the low one, intensity / mid-side stereo, then a 128-line IMDCT (DCT-IV + window) overlapping the
//! previous subframe. Cipher type 1 (a fixed byte table) is undone; type 56 needs the game's key and is refused.
//! The fmt chunk's encoder delay and padding are trimmed. The rva chunk's volume is read but not applied: CRI's reference
//! decoder (clHCA) doesn't apply it either (the level is already in the coded audio; applying it would play it too quietly).
//!
//! Written from clHCA (vgmstream's reverse-engineered reference) and FFmpeg's hcadec. Frames depend on one another
//! only through the IMDCT overlap and (v3 noise filling) a random generator, so a seek decodes the frame before the
//! target for the overlap and, when noise filling is on, replays the generator over the frames before.
use super::super::Stream;
use super::hca_tab::*;
use super::{frame_at, CHUNK};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::OnceLock;

const SUB: usize = 8;
const N: usize = 128;
const SPF: usize = SUB * N;

#[inline]
fn f(bits: u32) -> f32 { f32::from_bits(bits) }

fn crc_table() -> &'static [u16; 256] {
    static T: OnceLock<[u16; 256]> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = [0u16; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = (i as u16) << 8;
            for _ in 0..8 { c = if c & 0x8000 != 0 { (c << 1) ^ 0x8005 } else { c << 1 }; }
            *e = c;
        }
        t
    })
}
/// CRC-16 (poly 0x8005, MSB first): 0 over a header or frame that ends with its own CRC.
fn crc16(d: &[u8]) -> u16 {
    let t = crc_table();
    d.iter().fold(0u16, |s, &b| (s << 8) ^ t[((s >> 8) as u8 ^ b) as usize])
}

/// The keyless cipher (type 1): a fixed byte substitution, 0 and 0xFF kept.
fn cipher1() -> [u8; 256] {
    let mut t = [0u8; 256];
    let mut v = 0u32;
    for e in t.iter_mut().take(255).skip(1) {
        v = (v * 13 + 11) & 0xFF;
        if v == 0 || v == 0xFF { v = (v * 13 + 11) & 0xFF; }
        *e = v as u8;
    }
    t[255] = 0xFF;
    t
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
enum ChType { #[default] Discrete, Primary, Secondary }

#[derive(Clone, Debug)]
pub(super) struct Hdr {
    version: u16,
    header_size: u64,
    ch: usize,
    rate: u32,
    frames: u64,
    delay: u64,
    padding: u64,
    frame_size: usize,
    min_res: u8,
    max_res: u8,
    channel_config: u8,
    total_bands: usize,
    base_bands: usize,
    stereo_bands: usize,
    bands_per_hfr: usize,
    hfr_groups: usize,
    ms_stereo: bool,
    ath: [u8; N],
    cipher: Option<[u8; 256]>,
    #[allow(dead_code)] // read, not applied (see the note at the top)
    volume: f32,
    types: Vec<ChType>,
}
impl Hdr {
    fn len(&self) -> u64 { (self.frames * SPF as u64).saturating_sub(self.delay + self.padding) }
}

fn header(f: &mut File) -> Result<Hdr, String> {
    let flen = f.metadata().map_err(|e| e.to_string())?.len();
    let mut h8 = [0u8; 8];
    f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    f.read_exact(&mut h8).map_err(|_| "not an HCA file")?;
    let id = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) & 0x7F7F_7F7F;
    if id(&h8) != 0x4843_4100 { return Err("not an HCA file".into()); }
    let version = u16::from_be_bytes([h8[4], h8[5]]);
    let header_size = u16::from_be_bytes([h8[6], h8[7]]) as usize;
    if !matches!(version, 0x0101 | 0x0102 | 0x0103 | 0x0200 | 0x0300) { return Err(format!("unsupported HCA version {version:x}")); }
    if header_size < 8 + 0x10 + 0x0C + 2 || header_size as u64 > flen { return Err("bad HCA header size".into()); }
    let mut hd = vec![0u8; header_size];
    f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    f.read_exact(&mut hd).map_err(|e| e.to_string())?;
    if crc16(&hd) != 0 { return Err("HCA header CRC mismatch".into()); }
    let b = &hd[..];
    let u16at = |o: usize| u16::from_be_bytes([b[o], b[o + 1]]);
    let u32at = |o: usize| u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    // chunks in their fixed order; `has(o, name, size)` is whether one of that size fits before the CRC
    let end = header_size - 2;
    let has = |o: usize, name: u32, size: usize| o + size <= end && id(&b[o..]) == name;
    let mut o = 8;
    if !has(o, 0x666D_7400, 0x10) { return Err("HCA header without fmt".into()); }
    let ch = b[o + 4] as usize;
    let rate = u32at(o + 4) & 0xFF_FFFF;
    let frames = u32at(o + 8) as u64;
    let (delay, padding) = (u16at(o + 12) as u64, u16at(o + 14) as u64);
    if !(1..=16).contains(&ch) { return Err(format!("unsupported HCA channel count {ch}")); }
    if !(1000..=192_000).contains(&rate) { return Err(format!("unsupported HCA sample rate {rate}")); }
    if frames == 0 { return Err("empty HCA".into()); }
    o += 0x10;
    let (frame_size, min_res, max_res, mut track_count, channel_config, total_bands, mut base_bands, stereo_bands, bands_per_hfr, ms_stereo);
    if has(o, 0x636F_6D70, 0x10) {
        frame_size = u16at(o + 4) as usize;
        (min_res, max_res, track_count, channel_config) = (b[o + 6], b[o + 7], b[o + 8] as usize, b[o + 9]);
        (total_bands, base_bands, stereo_bands, bands_per_hfr) = (b[o + 10] as usize, b[o + 11] as usize, b[o + 12] as usize, b[o + 13] as usize);
        ms_stereo = b[o + 14] != 0;
        o += 0x10;
    } else if has(o, 0x6465_6300, 0x0C) {
        frame_size = u16at(o + 4) as usize;
        (min_res, max_res) = (b[o + 6], b[o + 7]);
        total_bands = b[o + 8] as usize + 1;
        base_bands = b[o + 9] as usize + 1;
        (track_count, channel_config) = ((b[o + 10] >> 4) as usize, b[o + 10] & 15);
        if b[o + 11] == 0 { base_bands = total_bands; }
        stereo_bands = total_bands - base_bands.min(total_bands);
        bands_per_hfr = 0;
        ms_stereo = false;
        o += 0x0C;
    } else {
        return Err("HCA header without comp / dec".into());
    }
    if has(o, 0x7662_7200, 8) { return Err("VBR HCA is not supported".into()); }
    let mut ath_type = if version < 0x0200 { 1 } else { 0 };
    if has(o, 0x6174_6800, 6) { ath_type = u16at(o + 4); o += 6; }
    if has(o, 0x6C6F_6F70, 0x10) { o += 0x10; } // loop points: played through, so unused
    let mut cipher = None;
    if has(o, 0x6369_7068, 6) {
        match u16at(o + 4) {
            0 => {}
            1 => cipher = Some(cipher1()),
            56 => return Err("encrypted HCA (needs key)".into()),
            t => return Err(format!("unsupported HCA cipher {t}")),
        }
        o += 6;
    }
    let mut volume = 1.0f32;
    if has(o, 0x7276_6100, 8) {
        let v = f32::from_bits(u32at(o + 4));
        if v.is_finite() && v > 0.0 && v <= 16.0 { volume = v; }
    }

    if !(8..=0xFFFF).contains(&frame_size) { return Err(format!("bad HCA frame size {frame_size}")); }
    if version <= 0x0200 { if min_res != 1 || max_res != 15 { return Err("bad HCA resolution range".into()); } }
    else if min_res > max_res || max_res > 15 { return Err("bad HCA resolution range".into()); }
    if track_count == 0 { track_count = 1; }
    if track_count > ch { return Err("bad HCA track count".into()); }
    if total_bands > N || total_bands == 0 || base_bands + stereo_bands > total_bands || base_bands + stereo_bands == 0
        || stereo_bands > base_bands || bands_per_hfr > N {
        return Err("bad HCA band counts".into());
    }
    let hfr_groups = if bands_per_hfr > 0 { (total_bands - base_bands - stereo_bands).div_ceil(bands_per_hfr) } else { 0 };
    if base_bands + stereo_bands + hfr_groups > N { return Err("bad HCA band counts".into()); }

    let mut ath = [0u8; N];
    match ath_type {
        0 => {}
        1 => {
            let mut acc = 0u32;
            for (i, a) in ath.iter_mut().enumerate() {
                acc += rate;
                let idx = (acc >> 13) as usize;
                if idx >= 654 { ath[i..].fill(0xFF); break; }
                *a = ATH[idx];
            }
        }
        t => return Err(format!("unsupported HCA ATH type {t}")),
    }

    // channel types: stereo pairs (primary codes both, secondary only its intensity) where stereo bands exist
    let mut types = vec![ChType::Discrete; ch];
    let per = ch / track_count;
    if stereo_bands > 0 && per > 1 {
        use ChType::{Discrete as D, Primary as P, Secondary as S};
        for t in 0..track_count {
            let set: &[ChType] = match per {
                2 => &[P, S],
                3 => &[P, S, D],
                4 => if channel_config == 0 { &[P, S, P, S] } else { &[P, S, D, D] },
                5 => if channel_config <= 2 { &[P, S, D, P, S] } else { &[P, S, D, D, D] },
                6 => &[P, S, D, D, P, S],
                7 => &[P, S, D, D, P, S, D],
                8 => &[P, S, D, D, P, S, P, S],
                _ => &[],
            };
            for (k, &ty) in set.iter().enumerate() { types[t * per + k] = ty; }
        }
    }
    Ok(Hdr {
        version, header_size: header_size as u64, ch, rate, frames, delay, padding, frame_size, min_res, max_res, channel_config,
        total_bands, base_bands, stereo_bands, bands_per_hfr, hfr_groups, ms_stereo, ath, cipher, volume, types,
    })
}

/// clHCA's bit reader: MSB first; a read past the end gives 0 (and still moves on); skips may go back.
struct Br<'a> { d: &'a [u8], bit: usize, size: usize }
impl Br<'_> {
    #[inline]
    fn peek(&self, n: u32) -> u32 {
        if n == 0 || self.bit + n as usize > self.size { return 0; }
        let i = self.bit >> 3;
        let g = |k: usize| *self.d.get(i + k).unwrap_or(&0) as u32;
        let w = (g(0) << 16) | (g(1) << 8) | g(2);
        (w >> (24 - (self.bit & 7) as u32 - n)) & ((1 << n) - 1)
    }
    #[inline]
    fn read(&mut self, n: u32) -> u32 { let v = self.peek(n); self.bit += n as usize; v }
    #[inline]
    fn skip(&mut self, n: i32) { self.bit = (self.bit as isize + n as isize).max(0) as usize; }
}

#[derive(Clone)]
struct Chan {
    ty: ChType,
    coded: usize,
    intensity: [u8; SUB],
    sf: [u8; N],
    res: [u8; N],
    /// resolution-0 lines from the front, coded lines from the back
    noises: [u8; N],
    noise_count: usize,
    valid_count: usize,
    gain: [f32; N],
    spec: [[f32; N]; SUB],
    prev: [f32; N],
}

/// DCT-IV twiddles for 128 points through a 64-point complex FFT.
struct Tw { pre: [(f32, f32); 64], post: [(f32, f32); 64], fft: [(f32, f32); 32], rev: [u8; 64] }
fn tw() -> &'static Tw {
    static T: OnceLock<Tw> = OnceLock::new();
    T.get_or_init(|| {
        use std::f64::consts::PI;
        let cis = |a: f64, s: f64| ((a.cos() * s) as f32, (a.sin() * s) as f32);
        let mut t = Tw { pre: [(0.0, 0.0); 64], post: [(0.0, 0.0); 64], fft: [(0.0, 0.0); 32], rev: [0; 64] };
        for m in 0..64 {
            t.pre[m] = cis(-PI * (m as f64 + 0.25) / N as f64, 1.0);
            // CRI's transform is the DCT-IV scaled by 1/8
            t.post[m] = cis(-PI * m as f64 / N as f64, 0.125);
            t.rev[m] = ((m as u8).reverse_bits() >> 2) as u8;
        }
        for k in 0..32 { t.fft[k] = cis(-2.0 * PI * k as f64 / 64.0, 1.0); }
        t
    })
}

/// y = DCT-IV(x) / 8
fn dct4(x: &[f32; N], y: &mut [f32; N]) {
    let t = tw();
    let mut re = [0f32; 64];
    let mut im = [0f32; 64];
    for m in 0..64 {
        let (a, b) = (x[2 * m], x[N - 1 - 2 * m]);
        let (c, s) = t.pre[m];
        let r = t.rev[m] as usize;
        re[r] = a * c - b * s;
        im[r] = a * s + b * c;
    }
    let mut len = 2;
    while len <= 64 {
        let half = len / 2;
        let step = 64 / len;
        for st in (0..64).step_by(len) {
            for k in 0..half {
                let (c, s) = t.fft[k * step];
                let (i, j) = (st + k, st + k + half);
                let (xr, xi) = (re[j] * c - im[j] * s, re[j] * s + im[j] * c);
                re[j] = re[i] - xr;
                im[j] = im[i] - xi;
                re[i] += xr;
                im[i] += xi;
            }
        }
        len *= 2;
    }
    for k in 0..64 {
        let (c, s) = t.post[k];
        y[2 * k] = re[k] * c - im[k] * s;
        y[N - 1 - 2 * k] = -(re[k] * s + im[k] * c);
    }
}

const RAND_MUL: u32 = 0x343FD;
const RAND_ADD: u32 = 0x269EC3;
/// The noise generator moved on n steps.
fn rand_skip(mut x: u32, mut n: u64) -> u32 {
    let (mut a, mut c) = (RAND_MUL, RAND_ADD);
    while n > 0 {
        if n & 1 != 0 { x = a.wrapping_mul(x).wrapping_add(c); }
        c = a.wrapping_mul(c).wrapping_add(c);
        a = a.wrapping_mul(a);
        n >>= 1;
    }
    x
}

/// The decoder: channel states and the noise generator.
struct Dec { h: Hdr, chans: Vec<Chan>, random: u32, frame: Vec<u8> }
impl Dec {
    fn new(h: Hdr) -> Dec {
        let mut chans = Vec::with_capacity(h.ch);
        for c in 0..h.ch {
            let ty = h.types[c];
            let coded = h.base_bands + if ty == ChType::Secondary { 0 } else { h.stereo_bands };
            chans.push(Chan {
                ty, coded, intensity: [0; SUB], sf: [0; N], res: [0; N], noises: [0; N], noise_count: 0, valid_count: 0,
                gain: [0.0; N], spec: [[0.0; N]; SUB], prev: [0.0; N],
            });
        }
        Dec { h, chans, random: 1, frame: Vec::new() }
    }

    /// Checks and decrypts the frame in `self.frame`, and reads its per-channel parameters; the reader then stands
    /// at the spectra. None for a broken frame (bad sync or CRC, impossible values).
    fn unpack_head(&mut self) -> Option<usize> {
        let h = &self.h;
        let d = &mut self.frame[..];
        if d.len() < h.frame_size || d[0] != 0xFF || d[1] != 0xFF || crc16(&d[..h.frame_size]) != 0 { return None; }
        if let Some(t) = &h.cipher { for x in d.iter_mut() { *x = t[*x as usize]; } }
        let mut br = Br { d: &self.frame[..h.frame_size], bit: 16, size: h.frame_size * 8 };
        let noise_level = br.read(9);
        let boundary = br.read(7);
        let packed = (noise_level << 8).wrapping_sub(boundary);
        let v3 = h.version > 0x0200;
        for c in self.chans.iter_mut() {
            // scalefactors (v3 adds the high-frequency groups' to them)
            let delta_bits = br.read(3);
            let hs = if c.ty == ChType::Secondary || h.hfr_groups == 0 || !v3 { 0 } else { h.hfr_groups };
            let count = c.coded + hs;
            if delta_bits >= 6 {
                for i in 0..count { c.sf[i] = br.read(6) as u8; }
            } else if delta_bits > 0 {
                let esc = (1u32 << delta_bits) - 1;
                let mut v = br.read(6) as i32;
                c.sf[0] = v as u8;
                for i in 1..count {
                    let delta = br.read(delta_bits);
                    if delta == esc { v = br.read(6) as i32; } else {
                        v += delta as i32 - (esc >> 1) as i32;
                        if !(0..64).contains(&v) { return None; }
                    }
                    c.sf[i] = v as u8;
                }
            } else {
                c.sf = [0; N];
            }
            // v3: the high-frequency scalefactors go to the end
            for i in (1..=hs).rev() { c.sf[N - 1 - hs + i] = c.sf[c.coded - 1 + i]; }

            // intensity (secondary) or v2 high-frequency scalefactors
            if c.ty == ChType::Secondary {
                let v = br.peek(4);
                if !v3 {
                    c.intensity[0] = v as u8;
                    if v < 15 {
                        br.skip(4);
                        for i in 1..SUB { c.intensity[i] = br.read(4) as u8; }
                    }
                } else if v < 15 {
                    br.skip(4);
                    let db = br.read(2);
                    c.intensity[0] = v as u8;
                    if db == 3 {
                        for i in 1..SUB { c.intensity[i] = br.read(4) as u8; }
                    } else {
                        let bmax = (2u32 << db) - 1;
                        let mut val = v as i32;
                        for i in 1..SUB {
                            let delta = br.read(db + 1);
                            if delta == bmax { val = br.read(4) as i32; } else {
                                val = val - (bmax >> 1) as i32 + delta as i32;
                                if !(0..=15).contains(&val) { return None; }
                            }
                            c.intensity[i] = val as u8;
                        }
                    }
                } else {
                    br.skip(4);
                    c.intensity = [7; SUB];
                }
            } else if !v3 {
                for i in 0..h.hfr_groups { c.sf[N - h.hfr_groups + i] = br.read(6) as u8; }
            }

            // resolutions
            let (mut nc, mut vc) = (0usize, 0usize);
            for i in 0..c.coded {
                let s = c.sf[i] as i32;
                let mut r = 0u8;
                if s > 0 {
                    let level = h.ath[i] as i32 + (packed.wrapping_add(i as u32) >> 8) as i32;
                    let pos = level + 1 - ((5 * s) >> 1);
                    r = if pos < 0 { 15 } else if pos <= 65 { INVERT[pos as usize] } else { 0 };
                    r = r.clamp(h.min_res, h.max_res);
                    if r < 1 { c.noises[nc] = i as u8; nc += 1; } else { c.noises[N - 1 - vc] = i as u8; vc += 1; }
                }
                c.res[i] = r;
            }
            c.noise_count = nc;
            c.valid_count = vc;
            c.res[c.coded..].fill(0);
            for i in 0..c.coded { c.gain[i] = f(SCALING[c.sf[i] as usize]) * f(RANGE[c.res[i] as usize]); }
        }
        Some(br.bit)
    }

    /// Noise-generator steps this (unpacked) frame takes.
    fn noise_steps(&self) -> u64 {
        if self.h.min_res > 0 { return 0; }
        let hfr_ch = if self.h.channel_config & 0x80 != 0 { 1 } else { self.h.ch };
        self.chans[..hfr_ch.min(self.h.ch)].iter()
            .filter(|c| c.valid_count > 0 && c.noise_count > 0 && (!self.h.ms_stereo || c.ty == ChType::Primary))
            .map(|c| c.noise_count as u64 * SUB as u64).sum()
    }

    /// Decodes the frame in `self.frame` into `out` (1024 × ch interleaved). A broken frame gives silence and
    /// restarts the overlap.
    fn decode(&mut self, out: &mut [f32]) {
        let Some(bit) = self.unpack_head() else {
            out.fill(0.0);
            for c in self.chans.iter_mut() { c.prev = [0.0; N]; }
            return;
        };
        let h = &self.h;
        let mut br = Br { d: &self.frame[..h.frame_size], bit, size: h.frame_size * 8 };
        for s in 0..SUB {
            for c in self.chans.iter_mut() {
                for i in 0..c.coded {
                    let r = c.res[i] as usize;
                    let bits = MAX_BITS[r] as u32;
                    let code = br.read(bits);
                    let q = if r > 7 {
                        let v = (1 - ((code & 1) as i32 * 2)) * (code >> 1) as i32;
                        if v == 0 { br.skip(-1); }
                        v as f32
                    } else {
                        let idx = (r << 4) + code as usize;
                        br.skip(CODE_BITS[idx] as i32 - bits as i32);
                        CODE_VALS[idx] as f32
                    };
                    c.spec[s][i] = c.gain[i] * q;
                }
                c.spec[s][c.coded..].fill(0.0);
            }
        }

        let ch = h.ch;
        let hfr_ch = if h.channel_config & 0x80 != 0 { 1 } else { ch };
        let mut dct = [0f32; N];
        for s in 0..SUB {
            for c in self.chans[..hfr_ch].iter_mut() {
                // noise filling (v3: lines below the resolution floor, copied from a random coded line)
                if h.min_res == 0 && c.valid_count > 0 && c.noise_count > 0 && (!h.ms_stereo || c.ty == ChType::Primary) {
                    for i in 0..c.noise_count {
                        self.random = self.random.wrapping_mul(RAND_MUL).wrapping_add(RAND_ADD);
                        let ro = (self.random >> 16) & 0x7FFF;
                        let ri = N - c.valid_count + ((ro as usize * c.valid_count) >> 15);
                        let (ti, si) = (c.noises[i] as usize, c.noises[ri] as usize);
                        let k = (c.sf[ti] as i32 - c.sf[si] as i32 + 62).max(0) as usize;
                        c.spec[s][ti] = f(CONVERT[k]) * c.spec[s][si];
                    }
                }
                // high-frequency reconstruction from the band below
                if h.bands_per_hfr > 0 && c.ty != ChType::Secondary {
                    let start = h.stereo_bands + h.base_bands;
                    let (mut hi, mut lo) = (start, start as isize - 1);
                    let limit = if h.version <= 0x0200 { h.hfr_groups } else { h.hfr_groups >> 1 };
                    'groups: for g in 0..h.hfr_groups {
                        let adj = if g < limit { -1 } else { 1 };
                        for _ in 0..h.bands_per_hfr {
                            if hi >= h.total_bands || lo < 0 { break 'groups; }
                            let k = (c.sf[N - h.hfr_groups + g] as i32 - c.sf[lo as usize] as i32 + 63).max(0) as usize;
                            c.spec[s][hi] = f(CONVERT[k]) * c.spec[s][lo as usize];
                            hi += 1;
                            lo += adj;
                        }
                    }
                    c.spec[s][hi - 1] = 0.0;
                }
            }
            if h.stereo_bands > 0 {
                for k in 0..ch - 1 {
                    if self.chans[k].ty != ChType::Primary { continue; }
                    let (a, b) = self.chans.split_at_mut(k + 1);
                    let (l, r) = (&mut a[k], &mut b[0]);
                    let ratio_l = f(INTENSITY[r.intensity[s] as usize & 15]);
                    let ratio_r = 2.0 - ratio_l;
                    for band in h.base_bands..h.total_bands {
                        let m = l.spec[s][band];
                        l.spec[s][band] = m * ratio_l;
                        r.spec[s][band] = m * ratio_r;
                    }
                    if h.ms_stereo {
                        const R: f32 = 0.707_106_77;
                        for band in 0..h.base_bands {
                            let (x, y) = (l.spec[s][band], r.spec[s][band]);
                            l.spec[s][band] = (x + y) * R;
                            r.spec[s][band] = (x - y) * R;
                        }
                    }
                }
            }
            // IMDCT: DCT-IV, then the window and the previous subframe's second half
            let vol = 1.0f32; // (h.volume: see the note at the top)
            for (ci, c) in self.chans.iter_mut().enumerate() {
                dct4(&c.spec[s], &mut dct);
                let o = &mut out[s * N * ch..(s + 1) * N * ch];
                for i in 0..N / 2 {
                    let a = f(WINDOW[i]) * dct[i + N / 2] + c.prev[i];
                    let b = f(WINDOW[i + N / 2]) * dct[N - 1 - i] - c.prev[i + N / 2];
                    o[i * ch + ci] = a * vol;
                    o[(i + N / 2) * ch + ci] = b * vol;
                }
                for i in 0..N / 2 {
                    c.prev[i] = f(WINDOW[N - 1 - i]) * dct[N / 2 - 1 - i];
                    c.prev[i + N / 2] = f(WINDOW[N / 2 - 1 - i]) * dct[i];
                }
            }
        }
    }
}

struct Hca {
    f: File,
    dec: Dec,
    /// frames read ahead (whole frames), and the next one's offset in it
    buf: Vec<u8>,
    bpos: usize,
    /// frames still in the file
    frames_left: u64,
    pcm: Vec<f32>,
    have: usize,
    pos: usize,
    /// output frames still to give out
    left: u64,
}
impl Hca {
    /// Moves the next frame's bytes into the decoder; false at the end of the data.
    fn next(&mut self) -> bool {
        let fs = self.dec.h.frame_size;
        if self.frames_left == 0 { return false; }
        if self.bpos + fs > self.buf.len() {
            let n = self.frames_left.min(16) as usize;
            self.buf.resize(n * fs, 0);
            if self.f.read_exact(&mut self.buf).is_err() { self.frames_left = 0; return false; }
            self.bpos = 0;
        }
        self.dec.frame.clear();
        self.dec.frame.extend_from_slice(&self.buf[self.bpos..self.bpos + fs]);
        self.bpos += fs;
        self.frames_left -= 1;
        true
    }
}
impl Stream for Hca {
    fn rate(&self) -> u32 { self.dec.h.rate }
    fn channels(&self) -> u16 { self.dec.h.ch as u16 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        let ch = self.dec.h.ch;
        let mut got = 0usize;
        while self.left > 0 && got < CHUNK {
            if self.pos >= self.have {
                let skip = self.pos - self.have;
                if !self.next() { self.left = 0; break; }
                self.pcm.resize(SPF * ch, 0.0);
                self.dec.decode(&mut self.pcm);
                self.have = SPF;
                self.pos = skip;
                if self.pos >= self.have { continue; }
            }
            let n = (self.have - self.pos).min(CHUNK - got).min(self.left as usize);
            out.extend_from_slice(&self.pcm[self.pos * ch..(self.pos + n) * ch]);
            self.pos += n;
            self.left -= n as u64;
            got += n;
        }
        got > 0
    }
}

pub(super) fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let h = header(&mut f)?;
    let flen = f.metadata().map_err(|e| e.to_string())?.len();
    let in_file = ((flen - h.header_size) / h.frame_size as u64).min(h.frames);
    let len = h.len().min((in_file * SPF as u64).saturating_sub(h.delay));
    let want = frame_at(at, h.rate, len);
    let abs = want + h.delay;
    let target = abs / SPF as u64;
    // decode from the frame before (its overlap), replaying the noise generator over the ones before that
    let first = target.saturating_sub(1);
    let mut s = Hca {
        f, dec: Dec::new(h), buf: Vec::new(), bpos: 0, frames_left: 0, pcm: Vec::new(), have: 0, pos: 0, left: len - want,
    };
    let fs = s.dec.h.frame_size as u64;
    if s.dec.h.min_res == 0 && first > 0 {
        s.f.seek(SeekFrom::Start(s.dec.h.header_size)).map_err(|e| e.to_string())?;
        s.frames_left = first;
        let mut steps = 0u64;
        while s.next() { if s.dec.unpack_head().is_some() { steps += s.dec.noise_steps(); } }
        s.dec.random = rand_skip(s.dec.random, steps);
        s.buf.clear();
        s.bpos = 0;
    }
    s.f.seek(SeekFrom::Start(s.dec.h.header_size + first * fs)).map_err(|e| e.to_string())?;
    s.frames_left = in_file.saturating_sub(first);
    s.pos = (abs - first * SPF as u64) as usize;
    Ok((Box::new(s), want))
}

/// (frames, rate)
pub(super) fn length(path: &Path) -> Result<(u64, u32), String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let h = header(&mut f)?;
    let flen = f.metadata().map_err(|e| e.to_string())?.len();
    let in_file = ((flen - h.header_size) / h.frame_size as u64).min(h.frames);
    Ok((h.len().min((in_file * SPF as u64).saturating_sub(h.delay)), h.rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_table_matches_cri() {
        let t = crc_table();
        assert_eq!(&t[..4], &[0x0000, 0x8005, 0x800F, 0x000A]);
        assert_eq!(t[255], 0x0202);
    }

    #[test]
    fn dct4_is_scaled_dct4() {
        let mut x = [0f32; N];
        let mut s = 0x1357_9BDFu32;
        for v in x.iter_mut() { s ^= s << 13; s ^= s >> 17; s ^= s << 5; *v = (s as i32 as f32) / 2.0e9; }
        let mut y = [0f32; N];
        dct4(&x, &mut y);
        for (n, &yn) in y.iter().enumerate() {
            let r: f64 = (0..N).map(|k| x[k] as f64 * (std::f64::consts::PI / N as f64 * (n as f64 + 0.5) * (k as f64 + 0.5)).cos()).sum::<f64>() / 8.0;
            assert!((yn as f64 - r).abs() < 1e-5, "{n}: {yn} vs {r}");
        }
    }

    #[test]
    fn rand_skip_matches_steps() {
        let mut x = 1u32;
        for n in 0..300u64 {
            assert_eq!(rand_skip(1, n), x);
            x = x.wrapping_mul(RAND_MUL).wrapping_add(RAND_ADD);
        }
    }

    #[test]
    fn cipher1_is_a_permutation() {
        let t = cipher1();
        let mut seen = [false; 256];
        for &v in &t { seen[v as usize] = true; }
        assert!(seen.iter().all(|&s| s));
        assert_eq!((t[0], t[255]), (0, 255));
    }

    #[test]
    fn garbage_frames_dont_panic() {
        let mut x = 0x1234_5678u32;
        let mut hd = vec![0u8; 0x60];
        let mut w = |o: usize, b: &[u8]| hd[o..o + b.len()].copy_from_slice(b);
        w(0, b"HCA\0\x03\x00\x00\x60fmt\0\x02\x00\xBB\x80\x00\x00\x00\x10\x00\x80\x00\x00");
        w(0x18, b"comp\x01\x00\x00\x0F\x01\x00\x80\x40\x10\x08\x00\x00");
        w(0x28, b"pad\0");
        for (frame_size, min_res) in [(0x100usize, 0u8), (0x40, 1), (0x400, 0)] {
            let mut h = hd.clone();
            h[0x1C..0x1E].copy_from_slice(&(frame_size as u16).to_be_bytes());
            h[0x1E] = min_res;
            let n = h.len();
            let c = crc16(&h[..n - 2]);
            h[n - 2..].copy_from_slice(&c.to_be_bytes());
            let p = std::env::temp_dir().join(format!("grovr_hca_garbage_{frame_size}.hca"));
            std::fs::write(&p, &h).unwrap();
            let hdr = header(&mut File::open(&p).unwrap()).unwrap();
            let mut d = Dec::new(hdr);
            let mut out = vec![0f32; SPF * 2];
            for _ in 0..200 {
                let mut fr: Vec<u8> = (0..frame_size).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect();
                fr[0] = 0xFF;
                fr[1] = 0xFF;
                let c = crc16(&fr[..frame_size - 2]);
                fr[frame_size - 2..].copy_from_slice(&c.to_be_bytes());
                d.frame = fr;
                d.decode(&mut out);
                assert!(out.iter().all(|v| v.is_finite()));
            }
        }
    }
}
