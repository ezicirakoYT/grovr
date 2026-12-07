//! AIFF and AIFF-C: a FORM of chunks, COMM (channels, frames, sample size, the rate as an 80-bit IEEE extended,
//! and for AIFF-C a compression type) and SSND (an offset, a block size, then the interleaved frames).
//! Plays big-endian PCM of 1…32 bits (left-justified in whole bytes), and the AIFF-C types NONE / twos / in24 /
//! in32 (big-endian), sowt / 23ni (little-endian), raw (unsigned 8-bit), fl32 / fl64 (float), ulaw / alaw
//! (G.711) and ima4 (Apple's IMA ADPCM, also used by caf.rs). Tags: the 'ID3 ' chunk, then the NAME / AUTH / ANNO /
//! (c) text chunks for what it left empty.
use super::{tags, Info, Stream};
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

pub const EXTS: &[&str] = &["aif", "aiff", "aifc"];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Enc {
    /// signed integers of `bytes` bytes, big- or little-endian, holding `bits` significant bits (left-justified)
    Int { le: bool },
    /// unsigned 8-bit ('raw ')
    U8,
    F32,
    F64,
    Ulaw,
    Alaw,
    /// IMA ADPCM in 34-byte blocks per channel of 64 frames (`bytes` is the block size, COMM counts packets)
    Ima4,
    /// a compression type Grovr doesn't decode (length and tags still read)
    Other([u8; 4]),
}

struct Hdr {
    rate: u32,
    ch: usize,
    /// significant bits (integer PCM), or 0
    bits: u32,
    /// bytes per sample in the file
    bytes: usize,
    enc: Enc,
    frames: u64,
    /// where frame 0 starts
    data: u64,
    id3: Option<u64>,
    text: Vec<(&'static str, Vec<u8>)>,
}

fn be16(b: &[u8]) -> u16 { u16::from_be_bytes([b[0], b[1]]) }
fn be32(b: &[u8]) -> u32 { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) }

/// An 80-bit IEEE 754 extended float (sign, 15-bit exponent, 64-bit mantissa with its integer bit) as f64.
fn ext80(b: &[u8]) -> f64 {
    let se = be16(b);
    let m = u64::from_be_bytes(b[2..10].try_into().unwrap());
    let e = (se & 0x7fff) as i32;
    if e == 0x7fff { return f64::NAN; }
    if m == 0 { return 0.0; }
    let v = m as f64 * 2f64.powi(e - 16383 - 63);
    if se & 0x8000 != 0 { -v } else { v }
}

/// Reads up to `buf.len()` bytes (fewer only at the end of the file or on an error); the count read.
fn fill(f: &mut File, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    n
}

/// Walks the chunks: the format, where the frames are, and (with `tags`) where the tags are.
fn parse(f: &mut File, want_tags: bool) -> Result<Hdr, String> {
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let mut h = [0u8; 12];
    f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    if fill(f, &mut h) < 12 || &h[0..4] != b"FORM" { return Err("not an AIFF file".into()); }
    let aifc = match &h[8..12] { b"AIFF" => false, b"AIFC" => true, _ => return Err("not an AIFF file".into()) };
    let mut comm: Option<Vec<u8>> = None;
    let mut ssnd: Option<(u64, u64)> = None; // (start of the frames, bytes there)
    let (mut id3, mut text) = (None, Vec::new());
    let mut pos = 12u64;
    for _ in 0..100_000 {
        if pos + 8 > len { break; }
        let mut c = [0u8; 8];
        if f.seek(SeekFrom::Start(pos)).is_err() || fill(f, &mut c) < 8 { break; }
        let (id, size) = ([c[0], c[1], c[2], c[3]], be32(&c[4..8]) as u64);
        let body = pos + 8;
        let mut last = body + size > len; // a size past the end: a truncated file, nothing after this chunk
        match &id {
            b"COMM" if comm.is_none() => {
                let mut b = vec![0u8; size.min(256) as usize];
                let n = fill(f, &mut b);
                b.truncate(n);
                if b.len() < 18 { return Err("short COMM chunk".into()); }
                comm = Some(b);
            }
            b"SSND" if ssnd.is_none() => {
                let mut b = [0u8; 8];
                if fill(f, &mut b) == 8 {
                    let start = body + 8 + be32(&b[0..4]) as u64;
                    let in_file = len.saturating_sub(start);
                    // size 0: a writer that never came back to fill it in; the frames run to the end of the file
                    let avail = if size == 0 { last = true; in_file } else { size.saturating_sub(8 + be32(&b[0..4]) as u64).min(in_file) };
                    ssnd = Some((start, avail));
                }
            }
            b"ID3 " | b"id3 " if want_tags && id3.is_none() => id3 = Some(body),
            b"NAME" | b"AUTH" | b"ANNO" | b"(c) " if want_tags => {
                let mut b = vec![0u8; size.min(64 << 10) as usize];
                let n = fill(f, &mut b);
                b.truncate(n);
                let key = match &id { b"NAME" => "title", b"AUTH" => "artist", b"ANNO" => "comment", _ => "copyright" };
                text.push((key, b));
            }
            _ => {}
        }
        if last { break; }
        pos = body + size + (size & 1);
    }
    let c = comm.ok_or("no COMM chunk")?;
    let (start, avail) = ssnd.ok_or("no SSND chunk")?;
    let ch = be16(&c[0..2]) as i16;
    let comm_frames = be32(&c[2..6]) as u64;
    let size = be16(&c[6..8]) as i16;
    let r = ext80(&c[8..18]);
    if ch <= 0 { return Err("bad channel count".into()); }
    if !(r >= 1.0 && r <= 10_000_000.0) { return Err("bad sample rate".into()); }
    let ct: [u8; 4] = if aifc && c.len() >= 22 { c[18..22].try_into().unwrap() } else { *b"NONE" };
    let int_bits = || if (1..=32).contains(&size) { Ok(size as u32) } else { Err(format!("unsupported sample size {size}")) };
    let (enc, bits, bytes) = match &ct {
        b"NONE" | b"twos" => { let b = int_bits()?; (Enc::Int { le: false }, b, b.div_ceil(8) as usize) }
        b"sowt" => { let b = int_bits()?; (Enc::Int { le: true }, b, b.div_ceil(8) as usize) }
        b"in24" => (Enc::Int { le: false }, 24, 3),
        b"in32" => (Enc::Int { le: false }, 32, 4),
        b"23ni" => (Enc::Int { le: true }, 24, 3),
        b"raw " => (Enc::U8, 8, 1),
        b"fl32" | b"FL32" => (Enc::F32, 0, 4),
        b"fl64" | b"FL64" => (Enc::F64, 0, 8),
        b"ulaw" | b"ULAW" => (Enc::Ulaw, 0, 1),
        b"alaw" | b"ALAW" => (Enc::Alaw, 0, 1),
        b"ima4" => (Enc::Ima4, 0, IMA4_BLOCK),
        _ => (Enc::Other(ct), 0, 1),
    };
    let align = ch as u64 * bytes as u64;
    let frames = match enc {
        // IMA4: COMM counts 64-frame packets. libsndfile's files hold a few more in SSND than COMM counts: FFmpeg
        // plays those too, here COMM wins as it does for PCM
        Enc::Ima4 => if comm_frames == 0 { avail / align * 64 } else { comm_frames.min(avail / align) * 64 },
        Enc::Other(_) => comm_frames,
        // the frames COMM promises, as far as SSND holds them (all of SSND when COMM left 0)
        _ => if comm_frames == 0 { avail / align } else { comm_frames.min(avail / align) },
    };
    Ok(Hdr { rate: r.round() as u32, ch: ch as usize, bits, bytes, enc, frames, data: start, id3, text })
}

/// G.711 µ-law and A-law expanded to 16-bit linear, as f32 at full scale.
pub(super) fn law_table(alaw: bool) -> Box<[f32; 256]> {
    let mut t = Box::new([0f32; 256]);
    for (i, o) in t.iter_mut().enumerate() {
        let v: i32 = if alaw {
            let a = i as u8 ^ 0x55;
            let (q, seg) = ((a & 0x0f) as i32, ((a & 0x70) >> 4) as i32);
            let m = if seg == 0 { (2 * q + 1) << 3 } else { (2 * q + 1 + 32) << (seg + 2) };
            if a & 0x80 != 0 { m } else { -m }
        } else {
            let u = !(i as u8);
            let m = ((((u & 0x0f) as i32) << 3) + 0x84) << ((u & 0x70) >> 4);
            if u & 0x80 != 0 { 0x84 - m } else { m - 0x84 }
        };
        *o = v as f32 / 32768.0;
    }
    t
}

struct Aiff {
    f: File,
    rate: u32,
    ch: usize,
    bits: u32,
    bytes: usize,
    enc: Enc,
    left: u64,
    per_read: usize,
    buf: Vec<u8>,
    law: Option<Box<[f32; 256]>>,
}

/// N-byte integers, big- or little-endian, with `bits` significant bits, into f32 (x / 2^(bits-1)).
#[inline(always)]
fn ints<const N: usize>(src: &[u8], dst: &mut [f32], le: bool, bits: u32) {
    let sh = 32 - bits;
    let k = 1.0 / (1u64 << (bits - 1)) as f32;
    for (o, s) in dst.iter_mut().zip(src.chunks_exact(N)) {
        let mut v = 0u32;
        if le { for j in (0..N).rev() { v = v << 8 | s[j] as u32; } } else { for &b in s { v = v << 8 | b as u32; } }
        // left-justify at bit 31, then shift back down arithmetically: sign-extended, padding bits dropped
        let x = ((v << (32 - 8 * N as u32)) as i32) >> sh;
        *o = x as f32 * k;
    }
}

impl Stream for Aiff {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.ch.min(u16::MAX as usize) as u16 }
    fn bits(&self) -> u16 { self.bits as u16 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        if self.left == 0 { return false; }
        let want = (self.per_read as u64).min(self.left) as usize;
        let align = self.ch * self.bytes;
        let got = fill(&mut self.f, &mut self.buf[..want * align]) / align;
        if got == 0 { self.left = 0; return false; }
        // a short read is the end of a truncated file
        self.left = if got < want { 0 } else { self.left - got as u64 };
        let src = &self.buf[..got * align];
        let base = out.len();
        out.resize(base + got * self.ch, 0.0);
        let dst = &mut out[base..];
        match self.enc {
            Enc::Int { le } => match self.bytes {
                1 => ints::<1>(src, dst, le, self.bits),
                2 => ints::<2>(src, dst, le, self.bits),
                3 => ints::<3>(src, dst, le, self.bits),
                _ => ints::<4>(src, dst, le, self.bits),
            },
            Enc::U8 => for (o, &b) in dst.iter_mut().zip(src) { *o = (b as i32 - 128) as f32 / 128.0 },
            Enc::F32 => for (o, s) in dst.iter_mut().zip(src.chunks_exact(4)) {
                let x = f32::from_be_bytes(s.try_into().unwrap());
                *o = if x.is_finite() { x } else { 0.0 };
            },
            Enc::F64 => for (o, s) in dst.iter_mut().zip(src.chunks_exact(8)) {
                let x = f64::from_be_bytes(s.try_into().unwrap()) as f32;
                *o = if x.is_finite() { x } else { 0.0 };
            },
            Enc::Ulaw | Enc::Alaw => {
                let t = self.law.as_deref().unwrap();
                for (o, &b) in dst.iter_mut().zip(src) { *o = t[b as usize]; }
            }
            Enc::Ima4 | Enc::Other(_) => {}
        }
        true
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let h = parse(&mut f, false)?;
    if let Enc::Other(c) = h.enc { return Err(format!("unsupported AIFF-C compression '{}'", String::from_utf8_lossy(&c))); }
    let start = ((at * h.rate as f64).round().max(0.0) as u64).min(h.frames);
    if h.enc == Enc::Ima4 { return Ok((Box::new(Ima4::new(f, h.data, h.rate, h.ch, start, h.frames - start)?), start)); }
    let align = h.ch * h.bytes;
    f.seek(SeekFrom::Start(h.data + start * align as u64)).map_err(|e| e.to_string())?;
    let per_read = ((256 << 10) / align).clamp(1, 4096);
    let law = match h.enc { Enc::Ulaw => Some(law_table(false)), Enc::Alaw => Some(law_table(true)), _ => None };
    let s = Aiff { f, rate: h.rate, ch: h.ch, bits: h.bits, bytes: h.bytes, enc: h.enc, left: h.frames - start, per_read, buf: vec![0; per_read * align], law };
    Ok((Box::new(s), start))
}

pub fn probe(path: &Path) -> Option<Info> {
    let mut f = File::open(path).ok()?;
    let h = parse(&mut f, true).ok()?;
    drop(f);
    let mut i = Info { secs: h.frames as f64 / h.rate as f64, ..Default::default() };
    if let Some(at) = h.id3 { tags::id3v2_at(path, at, &mut i); }
    for (key, b) in &h.text {
        let b = &b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())];
        // the spec's text is plain ASCII; UTF-8 when it is that, else one char per byte
        let s = match std::str::from_utf8(b) { Ok(s) => s.to_string(), Err(_) => b.iter().map(|&c| c as char).collect() };
        tags::set(&mut i, key, &s);
    }
    Some(i)
}

// ---------- IMA4

/// Bytes of one channel's IMA4 block, and the frames it holds.
pub(super) const IMA4_BLOCK: usize = 34;
const IMA4_FRAMES: usize = 64;

const IMA_STEP: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107, 118,
    130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724, 796, 876, 963, 1060,
    1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132,
    7845, 8630, 9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];
const IMA_INDEX: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

/// One channel's IMA4 block: a big-endian header (the predictor's top 9 bits, the step index in the low 7), then 64
/// 4-bit codes, low nibble first; into `out` at every `stride`th place. `st` is the channel's (predictor, step index)
/// from the block before: as FFmpeg (and QuickTime before it) does, the header only replaces it when the step index
/// differs or the predictor is more than 127 off, so the full 16-bit predictor carries over from block to block (the
/// encoder keeps it too; restarting from the 9-bit header every block is up to 127 steps off, a DC shift).
pub(super) fn ima4_block(b: &[u8], st: &mut (i32, i32), out: &mut [f32], stride: usize) {
    let h = u16::from_be_bytes([b[0], b[1]]);
    let (hp, hi) = ((h & 0xff80) as i16 as i32, ((h & 0x7f) as i32).min(88));
    if st.1 != hi || (hp - st.0).abs() > 0x7f { *st = (hp, hi); }
    let (mut pred, mut idx) = *st;
    for (i, &byte) in b[2..IMA4_BLOCK].iter().enumerate() {
        for (k, nib) in [byte & 15, byte >> 4].into_iter().enumerate() {
            let step = IMA_STEP[idx as usize];
            let mut d = step >> 3;
            if nib & 4 != 0 { d += step; }
            if nib & 2 != 0 { d += step >> 1; }
            if nib & 1 != 0 { d += step >> 2; }
            pred = (if nib & 8 != 0 { pred - d } else { pred + d }).clamp(-32768, 32767);
            idx = (idx + IMA_INDEX[nib as usize]).clamp(0, 88);
            out[(2 * i + k) * stride] = pred as f32 / 32768.0;
        }
    }
    *st = (pred, idx);
}

/// IMA4 packets (one block per channel, channel after channel) as a stream.
pub(super) struct Ima4 { f: File, rate: u32, ch: usize, skip: usize, left: u64, st: Vec<(i32, i32)>, raw: Vec<u8>, pcm: Vec<f32> }

impl Ima4 {
    /// Positioned at stream frame `first` (counted from the first packet at `data`), handing out `left` frames.
    /// The predictor carried from block to block makes a packet depend on all before it, so a seek runs the state
    /// through every packet before the target (no output; a seek 9:54 into 10 minutes of stereo, with the rest decoded,
    /// takes a quarter of a second) to play exactly the samples playing through gives.
    pub(super) fn new(mut f: File, data: u64, rate: u32, ch: usize, first: u64, left: u64) -> Result<Ima4, String> {
        let pkt = IMA4_BLOCK * ch;
        f.seek(SeekFrom::Start(data)).map_err(|e| e.to_string())?;
        let mut s = Ima4 { f, rate, ch, skip: (first % IMA4_FRAMES as u64) as usize, left, st: vec![(0, 0); ch], raw: Vec::new(), pcm: vec![0.0; IMA4_FRAMES] };
        let mut before = first / IMA4_FRAMES as u64;
        while before > 0 {
            let n = before.min(256) as usize;
            s.raw.resize(n * pkt, 0);
            let got = fill(&mut s.f, &mut s.raw) / pkt;
            for (k, b) in s.raw[..got * pkt].chunks_exact(IMA4_BLOCK).enumerate() { ima4_block(b, &mut s.st[k % ch], &mut s.pcm, 1); }
            if got < n { s.left = 0; break; }
            before -= n as u64;
        }
        Ok(s)
    }
}

impl Stream for Ima4 {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.ch.min(u16::MAX as usize) as u16 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        if self.left == 0 { return false; }
        let (ch, pkt) = (self.ch, IMA4_BLOCK * self.ch);
        // 64 packets (4096 frames) a read, fewer near the end
        let want = (self.left + self.skip as u64).div_ceil(IMA4_FRAMES as u64).min(64) as usize;
        self.raw.resize(want * pkt, 0);
        let got = fill(&mut self.f, &mut self.raw) / pkt;
        if got == 0 { self.left = 0; return false; }
        self.pcm.resize(got * IMA4_FRAMES * ch, 0.0);
        for (p, b) in self.raw[..got * pkt].chunks_exact(pkt).enumerate() {
            for (c, blk) in b.chunks_exact(IMA4_BLOCK).enumerate() { ima4_block(blk, &mut self.st[c], &mut self.pcm[p * IMA4_FRAMES * ch + c..], ch); }
        }
        let n = ((got * IMA4_FRAMES - self.skip) as u64).min(self.left) as usize;
        out.extend_from_slice(&self.pcm[self.skip * ch..(self.skip + n) * ch]);
        // a short read is the end of a truncated file
        self.left = if got < want { 0 } else { self.left - n as u64 };
        self.skip = 0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = id.to_vec();
        v.extend((body.len() as u32).to_be_bytes());
        v.extend(body);
        if body.len() & 1 == 1 { v.push(0); }
        v
    }

    /// AIFF_PROBE="<file>;<file>…" prints what probe reads from each (run with --nocapture).
    #[test]
    fn probe_files() {
        for p in std::env::var("AIFF_PROBE").unwrap_or_default().split(';').filter(|p| !p.is_empty()) {
            match probe(Path::new(p)) {
                Some(i) => println!("{p}: {:.6} s | {} | {} | {} | {} | {} | {} | art {:?}", i.secs, i.title, i.artist, i.album, i.album_artist, i.year, i.track, i.art.as_ref().map(|a| a.len())),
                None => println!("{p}: None"),
            }
        }
    }

    /// An AIFF-C file of `ch` channels and `pk` IMA4 packets (COMM counting `comm` of them), from a byte generator.
    fn ima4_file(ch: usize, pk: usize, comm: u32, mut g: impl FnMut() -> u8) -> Vec<u8> {
        let mut c = (ch as u16).to_be_bytes().to_vec();
        c.extend(comm.to_be_bytes());
        c.extend(16u16.to_be_bytes());
        c.extend([0x40, 0x0e, 0xac, 0x44, 0, 0, 0, 0, 0, 0]);
        c.extend(b"ima4\0\0");
        let mut ssnd = vec![0u8; 8];
        ssnd.extend((0..pk * ch * IMA4_BLOCK).map(|_| g()));
        let mut body = b"AIFC".to_vec();
        body.extend(chunk(b"COMM", &c));
        body.extend(chunk(b"SSND", &ssnd));
        let mut file = b"FORM".to_vec();
        file.extend((body.len() as u32).to_be_bytes());
        file.extend(body);
        file
    }

    /// One block by hand: predictor -256, step index 0; codes 7 (up 11, index +8), then 8 (down 1 at step 16 → 2).
    #[test]
    fn ima4_by_hand() {
        let mut b = vec![0xff, 0x00];
        b.extend([0x87u8; 32]);
        let (mut o, mut st) = ([0f32; 64], (0, 0));
        ima4_block(&b, &mut st, &mut o, 1);
        // 7 at step 7: 0 + 7 + 3 + 1 = 11; then 8 at step 16 (index 8): -(16 >> 3) = -2
        assert_eq!((o[0] * 32768.0, o[1] * 32768.0), (-245.0, -247.0));
        // the next block's header (predictor 0, index 0) within 127 of a carried (100, 0): 100 stays, code 0 adds 0
        let mut b = vec![0u8; IMA4_BLOCK];
        st = (100, 0);
        ima4_block(&b, &mut st, &mut o, 1);
        assert_eq!(o[0] * 32768.0, 100.0);
        // 128 off: the header wins
        st = (128, 0);
        ima4_block(&b, &mut st, &mut o, 1);
        assert_eq!(o[0], 0.0);
        b[1] = 1; // index 1 against a carried 0: the header wins
        st = (100, 0);
        ima4_block(&b, &mut st, &mut o, 1);
        assert_eq!(o[0] * 32768.0, 1.0);
    }

    /// Stereo IMA4: COMM's packet count wins over a longer SSND, every seek lands on its frame with the same samples
    /// as playing through, and truncated files neither panic nor play past their end.
    #[test]
    fn ima4_seek_and_cut() {
        let mut s = 0x9e37_79b9u32;
        let file = ima4_file(2, 7, 6, || { s ^= s << 13; s ^= s >> 17; s ^= s << 5; s as u8 });
        let p = std::env::temp_dir().join(format!("grovr_aiff_ima4_{}.aifc", std::process::id()));
        std::fs::write(&p, &file).unwrap();
        let (mut st, _) = open(&p, 0.0).unwrap();
        let mut all = Vec::new();
        while st.read(&mut all) {}
        assert_eq!((all.len(), st.channels(), st.bits()), (6 * 64 * 2, 2, 0));
        assert_eq!(probe(&p).unwrap().secs, 384.0 / 44100.0);
        for at in [1u64, 63, 64, 65, 200, 383, 384] {
            let (mut st, got) = open(&p, at as f64 / 44100.0).unwrap();
            let mut v = Vec::new();
            while st.read(&mut v) {}
            assert_eq!((got, &v[..]), (at, &all[at as usize * 2..]));
        }
        for cut in 0..file.len() {
            std::fs::write(&p, &file[..cut]).unwrap();
            let _ = probe(&p);
            if let Ok((mut st, _)) = open(&p, 0.0) { let mut v = Vec::new(); while st.read(&mut v) {} assert_eq!(&v[..], &all[..v.len()]); }
        }
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn rate80() {
        assert_eq!(ext80(&[0x40, 0x0e, 0xac, 0x44, 0, 0, 0, 0, 0, 0]), 44100.0);
        assert_eq!(ext80(&[0x40, 0x0e, 0xbb, 0x80, 0, 0, 0, 0, 0, 0]), 48000.0);
    }

    #[test]
    fn g711() {
        let (u, a) = (law_table(false), law_table(true));
        assert_eq!((u[0] * 32768.0, u[0x80] * 32768.0, u[0xff] * 32768.0), (-32124.0, 32124.0, 0.0));
        assert_eq!((a[0xd5] * 32768.0, a[0x2a] * 32768.0), (8.0, -32256.0));
    }

    /// 12-bit mono with an SSND offset, an odd-sized chunk before COMM, a NAME tag; then a seek and a truncation.
    #[test]
    fn offset_and_odd_chunks() {
        let mut comm = 1u16.to_be_bytes().to_vec();
        comm.extend(5u32.to_be_bytes());
        comm.extend(12u16.to_be_bytes());
        comm.extend([0x40, 0x0e, 0xac, 0x44, 0, 0, 0, 0, 0, 0]);
        let samples: [i16; 5] = [0, 1, -1, 2047, -2048];
        let mut ssnd = 3u32.to_be_bytes().to_vec();
        ssnd.extend(0u32.to_be_bytes());
        ssnd.extend([9, 9, 9]);
        for s in samples { ssnd.extend(((s as i32) << 4).to_be_bytes()[2..].iter()); }
        let mut body = b"AIFF".to_vec();
        body.extend(chunk(b"NAME", b"Odd"));
        body.extend(chunk(b"COMM", &comm));
        body.extend(chunk(b"SSND", &ssnd));
        let mut file = b"FORM".to_vec();
        file.extend((body.len() as u32).to_be_bytes());
        file.extend(body);
        let p = std::env::temp_dir().join(format!("grovr_aiff_test_{}.aif", std::process::id()));
        std::fs::write(&p, &file).unwrap();
        let (mut s, at) = open(&p, 0.0).unwrap();
        let mut v = Vec::new();
        while s.read(&mut v) {}
        assert_eq!((at, s.bits()), (0, 12));
        assert_eq!(v, samples.iter().map(|&x| x as f32 / 2048.0).collect::<Vec<_>>());
        let (mut s, at) = open(&p, 3.0 / 44100.0).unwrap();
        let mut w = Vec::new();
        while s.read(&mut w) {}
        assert_eq!((at, &w[..]), (3, &v[3..]));
        let i = probe(&p).unwrap();
        assert_eq!((i.title.as_str(), i.secs), ("Odd", 5.0 / 44100.0));
        // cut off inside the last sample (before SSND's pad byte): four frames, then the end
        std::fs::write(&p, &file[..file.len() - 2]).unwrap();
        let (mut s, _) = open(&p, 0.0).unwrap();
        let mut w = Vec::new();
        while s.read(&mut w) {}
        assert_eq!(&w[..], &v[..4]);
        for cut in 0..file.len() { std::fs::write(&p, &file[..cut]).unwrap(); let _ = probe(&p); if let Ok((mut s, _)) = open(&p, 0.0) { while s.read(&mut w) {} } }
        let _ = std::fs::remove_file(&p);
    }
}
