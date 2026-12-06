//! True Audio (TTA1). The file: optional ID3v2 tag(s), a 22-byte header (CRC-checked), a seek table of every
//! frame's size in bytes (+ CRC), then the frames, then optional APEv2 / ID3v1 tags. A frame holds
//! 256 × rate / 245 samples per channel (the last one fewer) and is coded independently: per channel an adaptive
//! Rice code, an 8-tap sign-LMS filter and a fixed first-order predictor, then inter-channel decorrelation;
//! it ends with a CRC32 of its bytes. A frame whose CRC fails is played as silence (keeping the timing).
//! Encrypted (password) files are refused.
use super::{tags, Info, Stream};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub const EXTS: &[&str] = &["tta"];

/// Frames handed out per `read` (a TTA frame is ~46k frames at 44.1 kHz, so it goes out in pieces).
const CHUNK: usize = 16384;

fn crc_table() -> &'static [u32; 256] {
    static T: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 { c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 }; }
            *e = c;
        }
        t
    })
}
fn crc32(b: &[u8]) -> u32 {
    let t = crc_table();
    !b.iter().fold(!0u32, |c, &x| t[((c ^ x as u32) & 0xFF) as usize] ^ (c >> 8))
}

struct Hdr { ch: usize, bits: u16, rate: u32, len: u64, frame_len: usize, sizes: Vec<u32>, data_at: u64 }

/// Where the TTA header starts: after any ID3v2 tags at the front.
fn skip_id3v2(f: &mut File) -> Result<u64, String> {
    let mut at = 0u64;
    loop {
        let mut h = [0u8; 10];
        f.seek(SeekFrom::Start(at)).map_err(|e| e.to_string())?;
        if f.read_exact(&mut h).is_err() || &h[0..3] != b"ID3" { return Ok(at); }
        if h[6..10].iter().any(|&b| b & 0x80 != 0) { return Ok(at); }
        let size = h[6..10].iter().fold(0u64, |s, &b| (s << 7) | b as u64);
        at += 10 + size + if h[5] & 0x10 != 0 { 10 } else { 0 };
    }
}

fn header(path: &Path, table: bool) -> Result<(Hdr, File), String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let flen = f.metadata().map_err(|e| e.to_string())?.len();
    let start = skip_id3v2(&mut f)?;
    f.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
    let mut h = [0u8; 22];
    f.read_exact(&mut h).map_err(|_| "not a TTA file")?;
    if &h[0..4] != b"TTA1" { return Err("not a TTA file".into()); }
    let u16at = |o: usize| u16::from_le_bytes([h[o], h[o + 1]]);
    let u32at = |o: usize| u32::from_le_bytes([h[o], h[o + 1], h[o + 2], h[o + 3]]);
    if crc32(&h[0..18]) != u32at(18) { return Err("TTA header CRC mismatch".into()); }
    match u16at(4) {
        1 => {}
        2 => return Err("encrypted TTA (password) is not supported".into()),
        n => return Err(format!("unsupported TTA format {n}")),
    }
    let (ch, bits, rate, len) = (u16at(6) as usize, u16at(8), u32at(10), u32at(14) as u64);
    if ch == 0 || ch > 16 { return Err(format!("unsupported TTA channel count {ch}")); }
    if !(8..=24).contains(&bits) { return Err(format!("unsupported TTA bit depth {bits}")); }
    if rate < 1000 || rate > 768_000 { return Err(format!("unsupported TTA sample rate {rate}")); }
    let frame_len = (256 * rate as u64 / 245) as usize;
    let frames = len.div_ceil(frame_len as u64);
    let table_bytes = frames * 4 + 4;
    let data_at = start + 22 + table_bytes;
    if data_at > flen { return Err("truncated TTA file (seek table)".into()); }
    let mut sizes = Vec::new();
    if table {
        let mut t = vec![0u8; table_bytes as usize];
        f.read_exact(&mut t).map_err(|e| e.to_string())?;
        // the table's own CRC isn't required: every frame carries one
        sizes = t[..t.len() - 4].chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
    }
    Ok((Hdr { ch, bits, rate, len, frame_len, sizes, data_at }, f))
}

/// One channel's decoder state; all of it starts over at every frame.
#[derive(Clone, Copy)]
struct Ch { pred: i32, err: i32, qm: [i32; 8], dx: [i32; 8], dl: [i32; 8], k0: u32, k1: u32, s0: u32, s1: u32 }
impl Ch {
    const NEW: Ch = Ch { pred: 0, err: 0, qm: [0; 8], dx: [0; 8], dl: [0; 8], k0: 10, k1: 10, s0: 1 << 14, s1: 1 << 14 };
}
/// 2^n, saturating at 2^31 (the reference table's padding)
#[inline]
fn sh1(n: u32) -> u32 { if n >= 31 { 0x8000_0000 } else { 1 << n } }

/// LSB-first bit reader; reads past the end give zeros, and `over` tells afterwards whether that happened.
struct Bits<'a> { d: &'a [u8], pos: usize, cache: u64, n: u32 }
impl<'a> Bits<'a> {
    #[inline]
    fn refill(&mut self) {
        if self.n > 56 { return; }
        if let Some(w) = self.d.get(self.pos..self.pos + 8) {
            // whole bytes that fit above the bits still held
            let take = (63 - self.n) / 8;
            self.cache |= u64::from_le_bytes([w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7]]) << self.n;
            self.cache &= u64::MAX >> (64 - (self.n + take * 8));
            self.n += take * 8;
            self.pos += take as usize;
            return;
        }
        while self.n <= 56 {
            let b = if self.pos < self.d.len() { self.d[self.pos] } else { 0 };
            self.cache |= (b as u64) << self.n;
            self.n += 8;
            self.pos += 1;
        }
    }
    /// The count of 1 bits before the next 0 (which is consumed).
    #[inline]
    fn unary(&mut self) -> u32 {
        let mut u = 0u32;
        loop {
            self.refill();
            let t = (!self.cache).trailing_zeros();
            if t < self.n {
                u = u.saturating_add(t);
                self.cache = if t + 1 >= 64 { 0 } else { self.cache >> (t + 1) };
                self.n -= t + 1;
                return u;
            }
            u = u.saturating_add(self.n);
            self.cache = 0;
            self.n = 0;
        }
    }
    /// k ≤ 32 bits
    #[inline]
    fn get(&mut self, k: u32) -> u64 {
        self.refill();
        let v = self.cache & ((1u64 << k) - 1);
        self.cache >>= k;
        self.n -= k;
        v
    }
    fn over(&self) -> bool { (self.pos as u64 * 8).saturating_sub(self.n as u64) > self.d.len() as u64 * 8 }
}

/// Decodes one frame's bitstream (without its CRC) into `out` (n × ch interleaved samples).
fn decode_frame(data: &[u8], ch: usize, bytes: usize, out: &mut [i32]) -> Result<(), ()> {
    let shift: u32 = [10, 9, 10, 12][bytes - 1];
    let round: i32 = 1 << (shift - 1);
    let pk: u32 = if bytes == 1 { 4 } else { 5 };
    let mut st = [Ch::NEW; 16];
    let st = &mut st[..ch];
    let mut b = Bits { d: data, pos: 0, cache: 0, n: 0 };
    for frame in out.chunks_exact_mut(ch) {
        for (c, o) in st.iter_mut().zip(frame.iter_mut()) {
            // adaptive Rice
            let mut unary = b.unary();
            let (depth, k) = if unary == 0 { (0, c.k0) } else { unary -= 1; (1, c.k1) };
            if k > 32 { return Err(()); }
            let mut value = if k > 0 { (((unary as u64) << k) + b.get(k)) as u32 } else { unary };
            if depth == 1 {
                c.s1 = c.s1.wrapping_add(value.wrapping_sub(c.s1 >> 4));
                if c.k1 > 0 && c.s1 < sh1(c.k1 + 4) { c.k1 -= 1; } else if c.s1 > sh1(c.k1 + 5) { c.k1 += 1; }
                value = value.wrapping_add(sh1(c.k0));
            }
            c.s0 = c.s0.wrapping_add(value.wrapping_sub(c.s0 >> 4));
            if c.k0 > 0 && c.s0 < sh1(c.k0 + 4) { c.k0 -= 1; } else if c.s0 > sh1(c.k0 + 5) { c.k0 += 1; }
            let v = value as i32;
            let mut x = 1i32.wrapping_add((v >> 1) ^ ((v & 1).wrapping_sub(1)));
            // the adaptive filter
            // qm moves by dx in the sign of the last error: dx·sign is (dx ^ m) − m with m = 0 / −1, or 0
            let (m, on) = (c.err >> 31, -((c.err != 0) as i32));
            for j in 0..8 { c.qm[j] = c.qm[j].wrapping_add(((c.dx[j] ^ m).wrapping_sub(m)) & on); }
            let mut sum = round;
            for j in 0..8 { sum = sum.wrapping_add(c.dl[j].wrapping_mul(c.qm[j])); }
            let (dx, dl) = (&mut c.dx, &mut c.dl);
            dx.copy_within(1..5, 0);
            dl.copy_within(1..5, 0);
            dx[4] = (dl[4] >> 30) | 1;
            dx[5] = ((dl[5] >> 30) | 2) & !1;
            dx[6] = ((dl[6] >> 30) | 2) & !1;
            dx[7] = ((dl[7] >> 30) | 4) & !3;
            c.err = x;
            x = x.wrapping_add(sum >> shift);
            dl[4] = dl[5].wrapping_neg();
            dl[5] = dl[6].wrapping_neg();
            dl[6] = x.wrapping_sub(dl[7]);
            dl[7] = x;
            dl[5] = dl[5].wrapping_add(dl[6]);
            dl[4] = dl[4].wrapping_add(dl[5]);
            // the fixed predictor
            x = x.wrapping_add(((c.pred as i64 * ((1i64 << pk) - 1)) >> pk) as i32);
            c.pred = x;
            *o = x;
        }
        // inter-channel decorrelation
        if ch > 1 {
            frame[ch - 1] = frame[ch - 1].wrapping_add(frame[ch - 2] / 2);
            for i in (0..ch - 1).rev() { frame[i] = frame[i + 1].wrapping_sub(frame[i]); }
        }
    }
    if b.over() { Err(()) } else { Ok(()) }
}

struct Tta {
    f: File, ch: usize, bits: u16, bytes: usize, rate: u32, scale: f32,
    sizes: Vec<u32>, next: usize, frame_len: usize, len: u64, flen: u64, at: u64,
    pcm: Vec<i32>, have: usize, pos: usize, buf: Vec<u8>,
}
impl Tta {
    /// Decodes the next TTA frame into `pcm`; false at the end (or on a truncated / broken file).
    fn frame(&mut self) -> bool {
        let i = self.next;
        if i >= self.sizes.len() { return false; }
        let n = (self.len - i as u64 * self.frame_len as u64).min(self.frame_len as u64) as usize;
        let size = self.sizes[i] as u64;
        // a size no coder could produce, or bytes beyond the file: the file ends here
        if size < 4 || size > (n * self.ch) as u64 * 8 + 4096 || self.at + size > self.flen { return false; }
        self.buf.resize(size as usize, 0);
        if self.f.read_exact(&mut self.buf).is_err() { return false; }
        self.at += size;
        self.next += 1;
        self.pcm.resize(n * self.ch, 0);
        let (data, crc) = self.buf.split_at(size as usize - 4);
        let ok = crc32(data) == u32::from_le_bytes([crc[0], crc[1], crc[2], crc[3]])
            && decode_frame(data, self.ch, self.bytes, &mut self.pcm).is_ok();
        if !ok { self.pcm.fill(0); }
        self.have = n;
        true
    }
}
impl Stream for Tta {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.ch as u16 }
    fn bits(&self) -> u16 { self.bits }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        while self.pos >= self.have {
            let skip = self.pos - self.have; // what a seek still wants dropped
            if !self.frame() { return false; }
            self.pos = skip;
        }
        let n = (self.have - self.pos).min(CHUNK);
        let s = self.scale;
        out.extend(self.pcm[self.pos * self.ch..(self.pos + n) * self.ch].iter().map(|&x| x as f32 * s));
        self.pos += n;
        true
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let (h, mut f) = header(path, true)?;
    let flen = f.metadata().map_err(|e| e.to_string())?.len();
    let want = if at.is_finite() && at > 0.0 { ((at * h.rate as f64).round() as u64).min(h.len) } else { 0 };
    let fi = (want / h.frame_len as u64) as usize;
    // the frame's offset: the sizes before it
    let mut off = h.data_at;
    for &s in &h.sizes[..fi.min(h.sizes.len())] { off += s as u64; }
    let skip = (want - fi as u64 * h.frame_len as u64) as usize;
    let (next, pos) = if off > flen { (h.sizes.len(), 0) } else { (fi, skip) };
    f.seek(SeekFrom::Start(off.min(flen))).map_err(|e| e.to_string())?;
    let s = Tta {
        f, ch: h.ch, bits: h.bits, bytes: (h.bits as usize).div_ceil(8), rate: h.rate, scale: 1.0 / (1u32 << (h.bits - 1)) as f32,
        sizes: h.sizes, next, frame_len: h.frame_len, len: h.len, flen, at: off,
        pcm: Vec::new(), have: 0, pos, buf: Vec::new(),
    };
    Ok((Box::new(s), want))
}

pub fn probe(path: &Path) -> Option<Info> {
    let (h, mut f) = header(path, false).ok()?;
    let mut i = Info { secs: h.len as f64 / h.rate as f64, ..Default::default() };
    let mut id3 = [0u8; 3];
    let front = f.seek(SeekFrom::Start(0)).is_ok() && f.read_exact(&mut id3).is_ok() && &id3 == b"ID3";
    drop(f);
    tags::apev2(path, &mut i);
    if front { tags::id3v2_at(path, 0, &mut i); }
    tags::id3v1(path, &mut i);
    Some(i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_known() { assert_eq!(crc32(b"123456789"), 0xCBF4_3926); }

    #[test]
    fn garbage_frames_dont_panic() {
        let mut x = 0x1234_5678u32;
        for len in [0usize, 1, 7, 64, 1000, 20000] {
            let d: Vec<u8> = (0..len).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect();
            for (ch, bytes) in [(1, 1), (2, 2), (6, 3)] {
                let mut out = vec![0i32; 4096 * ch];
                let _ = decode_frame(&d, ch, bytes, &mut out);
                let ones = vec![0xFFu8; len];
                let _ = decode_frame(&ones, ch, bytes, &mut out);
            }
        }
    }

    /// TTA_PROBE=<file>;<file>… prints what probe finds (run with --nocapture)
    #[test]
    fn probe_env() {
        let Ok(v) = std::env::var("TTA_PROBE") else { return };
        for p in v.split(';').filter(|p| !p.is_empty()) {
            let i = probe(Path::new(p));
            println!("{p}: {:?}", i.map(|i| (i.secs, i.title, i.artist, i.album, i.album_artist, i.year, i.track, i.disc, i.art.map(|a| a.len()), i.rg_track_gain)));
        }
    }
}
