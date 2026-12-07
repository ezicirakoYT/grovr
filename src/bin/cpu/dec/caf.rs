//! Apple Core Audio Format (.caf): linear PCM (integer or float, either byte order, any channel count), G.711 µ-law /
//! A-law, IMA4 (Apple's IMA ADPCM, the decoder in aiff.rs) and ALAC (Apple Lossless), decoded here following Apple's
//! open-source ALAC reference (ALACDecoder, ag_dec, dp_dec, matrix_dec).
//! Chunks read: desc (the format), data (the audio), pakt (ALAC packet sizes, priming and remainder frames),
//! kuki (the ALACSpecificConfig), info (tags); chan and the rest are skipped.
//!
//! ALAC's multichannel element order (C L R Ls Rs LFE …) is put in the WAV order every other source uses
//! (L R C LFE Ls Rs …), the same mapping FFmpeg applies.
use super::{tags, Info, Stream};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

pub const EXTS: &[&str] = &["caf"];

/// Frames handed out per read at most.
const CHUNK: usize = 16384;

fn be32(b: &[u8], o: usize) -> u32 { u32::from_be_bytes(b[o..o + 4].try_into().unwrap()) }

// ---------- container

#[derive(Clone, Copy)]
struct Cfg { frame_len: u32, bits: u32, pb: u32, mb: u32, kb: u32, ch: usize }

enum Kind {
    /// `size` bytes per sample, `bpp` bytes per frame.
    Pcm { size: usize, bpp: usize, float: bool, le: bool },
    /// G.711, one byte per sample, `bpp` bytes per frame.
    Law { alaw: bool, bpp: usize },
    /// IMA4 packets of 64 frames, and the priming frames to drop at the start.
    Ima4 { priming: u64 },
    /// Packets as (offset in the audio data, bytes), the stream frame each starts at, and the priming frames.
    Alac { cfg: Cfg, pk: Vec<(u64, u32)>, fstart: Vec<u64>, priming: u64 },
}

struct Caf { rate: u32, ch: usize, kind: Kind, data: u64, total: u64, info: Info }

fn io<E: std::fmt::Display>(e: E) -> String { e.to_string() }

fn read_at(f: &mut File, at: u64, n: usize) -> Option<Vec<u8>> {
    f.seek(SeekFrom::Start(at)).ok()?;
    let mut b = vec![0u8; n];
    f.read_exact(&mut b).ok()?;
    Some(b)
}

/// A BER-style number of the packet table (7 bits a byte, high bit = more follow).
fn varint(b: &[u8], p: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for _ in 0..9 {
        let c = *b.get(*p)?;
        *p += 1;
        v = (v << 7) | (c & 0x7f) as u64;
        if c & 0x80 == 0 { return Some(v); }
    }
    None
}

/// The ALACSpecificConfig in a magic cookie, which may sit inside 'frma' and 'alac' atoms.
fn cookie(mut k: &[u8]) -> Option<Cfg> {
    if k.len() >= 12 && &k[4..8] == b"frma" { k = &k[12..]; }
    if k.len() >= 12 && &k[4..8] == b"alac" { k = &k[12..]; }
    if k.len() < 24 || k[4] != 0 { return None; }
    let c = Cfg { frame_len: be32(k, 0), bits: k[5] as u32, pb: k[6] as u32, mb: k[7] as u32, kb: k[8] as u32, ch: k[9] as usize };
    if !matches!(c.bits, 16 | 20 | 24 | 32) || c.ch == 0 || c.ch > 8 || c.frame_len == 0 || c.frame_len > 1 << 18 || c.kb == 0 || c.kb > 31 { return None; }
    Some(c)
}

fn info_chunk(b: &[u8], i: &mut Info) {
    if b.len() < 4 { return; }
    let mut parts = b[4..].split(|&c| c == 0);
    for _ in 0..be32(b, 0).min(4096) {
        let (Some(k), Some(v)) = (parts.next(), parts.next()) else { break };
        let key = String::from_utf8_lossy(k).to_ascii_lowercase();
        let key = match key.as_str() { "track number" => "track", "recorded date" => "date", k => k };
        tags::set(i, key, &String::from_utf8_lossy(v));
    }
}

fn parse(f: &mut File, want_tags: bool) -> Result<Caf, String> {
    let flen = f.metadata().map_err(io)?.len();
    let mut h = [0u8; 8];
    f.read_exact(&mut h).map_err(io)?;
    if &h[0..4] != b"caff" { return Err("not a CAF file".into()); }
    let (mut desc, mut kuki, mut pakt, mut data, mut info) = (None, None, None, None, Info::default());
    let mut at = 8u64;
    while at + 12 <= flen {
        let Some(c) = read_at(f, at, 12) else { break };
        let size = i64::from_be_bytes(c[4..12].try_into().unwrap());
        let body = at + 12;
        let to_end = size < 0;
        if to_end && &c[0..4] != b"data" { break; }
        let len = if to_end { flen - body } else { size as u64 };
        let avail = len.min(flen - body);
        match &c[0..4] {
            b"desc" if avail >= 32 => desc = read_at(f, body, 32),
            b"kuki" if avail <= 1 << 20 => kuki = read_at(f, body, avail as usize),
            b"pakt" if avail <= 64 << 20 => pakt = read_at(f, body, avail as usize),
            b"info" if want_tags && avail <= 4 << 20 => if let Some(b) = read_at(f, body, avail as usize) { info_chunk(&b, &mut info) },
            b"data" if data.is_none() && avail >= 4 => data = Some((body + 4, avail - 4)), // after the edit count
            _ => {}
        }
        if to_end { break; }
        at = body.saturating_add(len);
    }
    let d = desc.ok_or("no desc chunk")?;
    let (data, dlen) = data.ok_or("no data chunk")?;
    let rate = f64::from_be_bytes(d[0..8].try_into().unwrap());
    if !(rate >= 1.0 && rate <= 1.6e6) { return Err("bad sample rate".into()); }
    let rate = rate.round() as u32;
    let (fmt, flags, bpp, fpp, ch, bits) = (&d[8..12], be32(&d, 12), be32(&d, 16) as usize, be32(&d, 20) as u64, be32(&d, 24) as usize, be32(&d, 28));
    match fmt {
        b"lpcm" => {
            if ch == 0 || ch > 255 { return Err("bad channel count".into()); }
            let float = flags & 1 != 0;
            let size = match (float, bits) { (true, 32) => 4, (true, 64) => 8, (false, 1..=32) => (bits as usize + 7) / 8, _ => return Err("unsupported PCM layout".into()) };
            let bpp = if bpp == 0 { size * ch } else { bpp };
            if bpp < size * ch { return Err("bad PCM frame size".into()); }
            Ok(Caf { rate, ch, kind: Kind::Pcm { size, bpp, float, le: flags & 2 != 0 }, data, total: dlen / bpp as u64, info })
        }
        b"ulaw" | b"alaw" => {
            if ch == 0 || ch > 255 { return Err("bad channel count".into()); }
            let bpp = if bpp == 0 { ch } else { bpp };
            if bpp < ch { return Err("bad G.711 frame size".into()); }
            Ok(Caf { rate, ch, kind: Kind::Law { alaw: fmt == b"alaw", bpp }, data, total: dlen / bpp as u64, info })
        }
        b"ima4" => {
            if ch == 0 || ch > 255 { return Err("bad channel count".into()); }
            let packets = dlen / (super::aiff::IMA4_BLOCK * ch) as u64;
            // the packet table's valid frames leave out the encoder's priming and the last packet's padding (afconvert
            // writes it; FFmpeg ignores it and plays the padding too)
            let (valid, priming, remainder) = match &pakt {
                Some(p) if p.len() >= 24 => (i64::from_be_bytes(p[8..16].try_into().unwrap()).max(0) as u64,
                    i32::from_be_bytes(p[16..20].try_into().unwrap()).max(0) as u64, i32::from_be_bytes(p[20..24].try_into().unwrap()).max(0) as u64),
                _ => (0, 0, 0),
            };
            let all = packets * 64;
            let priming = priming.min(all);
            let total = if valid > 0 { valid.min(all - priming) } else { all.saturating_sub(priming + remainder) };
            Ok(Caf { rate, ch, kind: Kind::Ima4 { priming }, data, total, info })
        }
        b"alac" => {
            let cfg = cookie(&kuki.ok_or("no ALAC cookie")?).ok_or("bad ALAC cookie")?;
            let p = pakt.ok_or("no packet table")?;
            if p.len() < 24 { return Err("bad packet table".into()); }
            let npk = i64::from_be_bytes(p[0..8].try_into().unwrap()).max(0) as u64;
            let valid = i64::from_be_bytes(p[8..16].try_into().unwrap()).max(0) as u64;
            let priming = (i32::from_be_bytes(p[16..20].try_into().unwrap()).max(0)) as u64;
            let remainder = (i32::from_be_bytes(p[20..24].try_into().unwrap()).max(0)) as u64;
            let max_pkt = cfg.frame_len as u64 * cfg.ch as u64 * 5 + 65536;
            let (mut pk, mut fstart) = (Vec::new(), Vec::new());
            let (mut q, mut off, mut fr) = (24usize, 0u64, 0u64);
            for _ in 0..npk.min(p.len() as u64) {
                let Some(size) = (if bpp == 0 { varint(&p, &mut q) } else { Some(bpp as u64) }) else { break };
                let Some(n) = (if fpp == 0 { varint(&p, &mut q) } else { Some(fpp) }) else { break };
                if size == 0 || size > max_pkt || off + size > dlen { break; }
                pk.push((off, size as u32));
                fstart.push(fr);
                off += size;
                fr += n.min(cfg.frame_len as u64);
            }
            // the last packet's real length: its partial-frame header (FFmpeg's pakt counts it as a whole packet)
            if pk.len() as u64 == npk && !pk.is_empty() {
                let (o, s) = *pk.last().unwrap();
                if let Some(b) = read_at(f, data + o, (s as usize).min(16)) {
                    if let Some(n) = partial_frames(&b) { fr = fstart[pk.len() - 1] + n.min(fr - fstart[pk.len() - 1]); }
                }
            }
            let total = if valid > 0 { valid.min(fr.saturating_sub(priming)) } else { fr.saturating_sub(priming + remainder) };
            Ok(Caf { rate, ch: cfg.ch, kind: Kind::Alac { cfg, pk, fstart, priming }, data, total, info })
        }
        _ => Err(format!("unsupported CAF format '{}'", String::from_utf8_lossy(fmt))),
    }
}

/// The frame count a packet's first element header declares, when it is a partial frame.
fn partial_frames(b: &[u8]) -> Option<u64> {
    let mut br = Bits::new(b);
    if !matches!(br.read(3), 0 | 1 | 3) { return None; }
    br.read(4);
    br.read(12);
    let partial = br.read(4) >> 3 != 0;
    let n = br.read(32) as u64;
    (partial && !br.over()).then_some(n)
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let mut f = File::open(path).map_err(io)?;
    let c = parse(&mut f, false)?;
    let start = ((at.max(0.0) * c.rate as f64).round() as u64).min(c.total);
    let left = c.total - start;
    match c.kind {
        Kind::Pcm { size, bpp, float, le } => {
            f.seek(SeekFrom::Start(c.data + start * bpp as u64)).map_err(io)?;
            let bits = if float { 0 } else { size as u16 * 8 };
            Ok((Box::new(Pcm { r: BufReader::with_capacity(1 << 16, f), rate: c.rate, ch: c.ch, bits, size, bpp, float, le, left, buf: Vec::new(), law: None }), start))
        }
        Kind::Law { alaw, bpp } => {
            f.seek(SeekFrom::Start(c.data + start * bpp as u64)).map_err(io)?;
            let law = Some(super::aiff::law_table(alaw));
            Ok((Box::new(Pcm { r: BufReader::with_capacity(1 << 16, f), rate: c.rate, ch: c.ch, bits: 0, size: 1, bpp, float: false, le: false, left, buf: Vec::new(), law }), start))
        }
        Kind::Ima4 { priming } => Ok((Box::new(super::aiff::Ima4::new(f, c.data, c.rate, c.ch, start + priming, left)?), start)),
        Kind::Alac { cfg, pk, fstart, priming } => {
            let s = start + priming;
            let next = fstart.partition_point(|&x| x <= s).saturating_sub(1);
            let skip = s - fstart.get(next).copied().unwrap_or(s);
            if let Some(&(o, _)) = pk.get(next) { f.seek(SeekFrom::Start(c.data + o)).map_err(io)?; }
            let s = AlacStream { r: BufReader::with_capacity(1 << 16, f), rate: c.rate, dec: Alac::new(cfg), pk, fstart, next, skip, left, pend: Vec::new(), cur: 0, pkt: Vec::new() };
            Ok((Box::new(s), start))
        }
    }
}

pub fn probe(path: &Path) -> Option<Info> {
    let mut f = File::open(path).ok()?;
    let c = parse(&mut f, true).ok()?;
    let mut i = c.info;
    i.secs = c.total as f64 / c.rate as f64;
    Some(i)
}

// ---------- PCM

struct Pcm { r: BufReader<File>, rate: u32, ch: usize, bits: u16, size: usize, bpp: usize, float: bool, le: bool, left: u64, buf: Vec<u8>, law: Option<Box<[f32; 256]>> }

impl Stream for Pcm {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.ch as u16 }
    fn bits(&self) -> u16 { self.bits }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        let n = self.left.min(4096) as usize;
        if n == 0 { return false; }
        self.buf.resize(n * self.bpp, 0);
        let mut got = 0;
        while got < self.buf.len() {
            match self.r.read(&mut self.buf[got..]) { Ok(0) | Err(_) => break, Ok(k) => got += k }
        }
        let n = got / self.bpp;
        if n < self.left.min(4096) as usize { self.left = 0; } else { self.left -= n as u64; }
        if n == 0 { return false; }
        let (ch, size, bpp) = (self.ch, self.size, self.bpp);
        out.reserve(n * ch);
        let b = &self.buf[..n * bpp];
        let scale = 1.0 / (1u64 << (size * 8 - 1)) as f32;
        macro_rules! each { ($f:expr) => { for fr in b.chunks_exact(bpp) { for s in fr[..ch * size].chunks_exact(size) { out.push($f(s)); } } } }
        if let Some(t) = self.law.as_deref() { each!(|s: &[u8]| t[s[0] as usize]); return true; }
        match (self.float, size, self.le) {
            (true, 4, true) => each!(|s: &[u8]| f32::from_le_bytes(s.try_into().unwrap())),
            (true, 4, false) => each!(|s: &[u8]| f32::from_be_bytes(s.try_into().unwrap())),
            (true, _, true) => each!(|s: &[u8]| f64::from_le_bytes(s.try_into().unwrap()) as f32),
            (true, _, false) => each!(|s: &[u8]| f64::from_be_bytes(s.try_into().unwrap()) as f32),
            (false, 1, _) => each!(|s: &[u8]| s[0] as i8 as f32 * scale),
            (false, 2, true) => each!(|s: &[u8]| i16::from_le_bytes([s[0], s[1]]) as f32 * scale),
            (false, 2, false) => each!(|s: &[u8]| i16::from_be_bytes([s[0], s[1]]) as f32 * scale),
            (false, 3, true) => each!(|s: &[u8]| (i32::from_le_bytes([0, s[0], s[1], s[2]]) >> 8) as f32 * scale),
            (false, 3, false) => each!(|s: &[u8]| (i32::from_be_bytes([s[0], s[1], s[2], 0]) >> 8) as f32 * scale),
            (false, _, true) => each!(|s: &[u8]| i32::from_le_bytes(s.try_into().unwrap()) as f32 * scale),
            (false, _, false) => each!(|s: &[u8]| i32::from_be_bytes(s.try_into().unwrap()) as f32 * scale),
        }
        true
    }
}

// ---------- ALAC

struct AlacStream {
    r: BufReader<File>, rate: u32, dec: Alac,
    pk: Vec<(u64, u32)>, fstart: Vec<u64>, next: usize,
    /// frames still to drop (the seek's lead-in, or priming), frames still to hand out
    skip: u64, left: u64,
    /// the decoded packet not yet handed out (interleaved), and how far into it we are
    pend: Vec<f32>, cur: usize, pkt: Vec<u8>,
}

impl AlacStream {
    /// Decodes the next packet into `pend`; false when there is none.
    fn decode_next(&mut self) -> bool {
        let Some(&(_, size)) = self.pk.get(self.next) else { return false };
        let p = self.next;
        self.next += 1;
        self.pkt.resize(size as usize, 0);
        if self.r.read_exact(&mut self.pkt).is_err() { self.next = self.pk.len(); return false; }
        let ch = self.dec.cfg.ch;
        let n = match self.dec.decode(&self.pkt) {
            Ok(n) => n,
            // a damaged packet plays as silence for its length
            Err(()) => {
                let want = self.fstart.get(p + 1).map_or(self.left + self.skip, |&e| e - self.fstart[p]).min(self.dec.cfg.frame_len as u64) as usize;
                self.dec.out[..want * ch].fill(0);
                want
            }
        };
        let drop = self.skip.min(n as u64) as usize;
        self.skip -= drop as u64;
        let keep = ((n - drop) as u64).min(self.left) as usize;
        self.left -= keep as u64;
        let scale = 1.0 / (1u64 << (self.dec.cfg.bits - 1)) as f32;
        self.pend.clear();
        self.pend.extend(self.dec.out[drop * ch..(drop + keep) * ch].iter().map(|&v| v as f32 * scale));
        self.cur = 0;
        true
    }
}

impl Stream for AlacStream {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.dec.cfg.ch as u16 }
    fn bits(&self) -> u16 { self.dec.cfg.bits as u16 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        let ch = self.dec.cfg.ch;
        while self.cur >= self.pend.len() {
            if self.left == 0 || !self.decode_next() { return false; }
        }
        let n = (self.pend.len() - self.cur).min(CHUNK * ch);
        out.extend_from_slice(&self.pend[self.cur..self.cur + n]);
        self.cur += n;
        true
    }
}

/// Where each ALAC element channel goes in the WAV channel order, by channel count (FFmpeg's table).
const REMAP: [[usize; 8]; 8] = [
    [0, 0, 0, 0, 0, 0, 0, 0],
    [0, 1, 0, 0, 0, 0, 0, 0],
    [2, 0, 1, 0, 0, 0, 0, 0],
    [2, 0, 1, 3, 0, 0, 0, 0],
    [2, 0, 1, 3, 4, 0, 0, 0],
    [2, 0, 1, 4, 5, 3, 0, 0],
    [2, 0, 1, 4, 5, 6, 3, 0],
    [2, 6, 7, 0, 1, 4, 5, 3],
];

/// MSB-first bit reader; reads past the end give zeros (callers check `over`).
struct Bits<'a> { b: &'a [u8], pos: usize, end: usize }
impl<'a> Bits<'a> {
    fn new(b: &'a [u8]) -> Self { Bits { b, pos: 0, end: b.len() * 8 } }
    /// The next 57 or more bits at the top of a u64.
    #[inline(always)]
    fn peek(&self) -> u64 {
        let i = self.pos >> 3;
        let w = match self.b.get(i..i.saturating_add(8)) {
            Some(s) => u64::from_be_bytes(s.try_into().unwrap()),
            None => { let mut t = [0u8; 8]; for (k, x) in t.iter_mut().enumerate() { *x = self.b.get(i.saturating_add(k)).copied().unwrap_or(0); } u64::from_be_bytes(t) }
        };
        w << (self.pos & 7)
    }
    #[inline(always)]
    fn read(&mut self, n: u32) -> u32 {
        if n == 0 { return 0; }
        let n = n.min(32);
        let v = (self.peek() >> (64 - n)) as u32;
        self.skip(n as usize);
        v
    }
    #[inline(always)]
    fn skip(&mut self, n: usize) { self.pos = self.pos.saturating_add(n).min(usize::MAX / 2); }
    fn over(&self) -> bool { self.pos > self.end }
}

#[inline(always)]
fn sext(v: u32, bits: u32) -> i32 { let s = 32 - bits.min(32); ((v as i32).wrapping_shl(s)).wrapping_shr(s) }

/// Adaptive Golomb (Rice) value with a 32-bit escape (ag_dec's dyn_get_32bit).
#[inline(always)]
fn get32(br: &mut Bits, m: u32, k: u32, max_bits: u32) -> u32 {
    let w = br.peek();
    let pre = (!w).leading_zeros();
    if pre >= 9 { br.skip(9); return br.read(max_bits); }
    if k <= 1 { br.skip(pre as usize + 1); return pre; }
    let v = ((w << (pre + 1)) >> (64 - k)) as u32;
    let r = pre.wrapping_mul(m);
    if v >= 2 { br.skip((pre + 1 + k) as usize); r.wrapping_add(v - 1) } else { br.skip((pre + k) as usize); r }
}

/// The same with a 16-bit escape, for zero-run lengths (ag_dec's dyn_get).
#[inline(always)]
fn get16(br: &mut Bits, m: u32, k: u32) -> u32 {
    let w = br.peek();
    let pre = (!w).leading_zeros();
    if pre >= 9 { br.skip(9); return br.read(16); }
    if k == 0 { br.skip(pre as usize); return pre.wrapping_mul(m); }
    let v = ((w << (pre + 1)) >> (64 - k)) as u32;
    let r = pre.wrapping_mul(m);
    if v >= 2 { br.skip((pre + 1 + k) as usize); r.wrapping_add(v - 1) } else { br.skip((pre + k) as usize); r }
}

/// ag_dec's dyn_decomp: `out.len()` prediction residuals.
fn dyn_decomp(br: &mut Bits, out: &mut [i32], max_bits: u32, mb0: u32, pb: u32, kb: u32) -> Result<(), ()> {
    let n_samples = out.len();
    let wb = (1u32 << kb) - 1;
    let (mut mb, mut zmode, mut c) = (mb0, 0u32, 0usize);
    while c < n_samples {
        if br.pos >= br.end { return Err(()); }
        let m = mb >> 9;
        let k = (31 - m.wrapping_add(3).leading_zeros()).min(kb);
        let n = get32(br, (1u32 << k) - 1, k, max_bits);
        let nd = n.wrapping_add(zmode);
        let mag = (nd.wrapping_add(1) >> 1) as i32;
        out[c] = if nd & 1 != 0 { mag.wrapping_neg() } else { mag };
        c += 1;
        mb = pb.wrapping_mul(nd).wrapping_add(mb).wrapping_sub(pb.wrapping_mul(mb) >> 9);
        if n > 0xffff { mb = 0xffff; }
        zmode = 0;
        if (mb << 2) < 512 && c < n_samples {
            zmode = 1;
            let k = (mb.leading_zeros().wrapping_sub(24).wrapping_add(mb.wrapping_add(16) >> 6)).min(31);
            let z = get16(br, ((1u32 << k) - 1) & wb, k) as usize;
            if c + z > n_samples { return Err(()); }
            out[c..c + z].fill(0);
            c += z;
            if z >= 65535 { zmode = 0; }
            mb = 0;
        }
    }
    if br.over() { Err(()) } else { Ok(()) }
}

/// dp_dec's unpc_block: undoes the adaptive FIR prediction (`na` = 31 is plain first-order, in place).
fn unpc(pc: &[i32], out: &mut [i32], coefs: &mut [i16; 32], na: usize, chan_bits: u32, den: u32) {
    let num = out.len();
    if num == 0 { return; }
    let cs = 32 - chan_bits.min(32);
    let ext = |x: i32| x.wrapping_shl(cs).wrapping_shr(cs);
    out[0] = pc[0];
    if na == 0 { out[1..].copy_from_slice(&pc[1..num]); return; }
    if na == 31 {
        let mut prev = out[0];
        for j in 1..num { prev = ext(pc[j].wrapping_add(prev)); out[j] = prev; }
        return;
    }
    for j in 1..(na + 1).min(num) { out[j] = ext(pc[j].wrapping_add(out[j - 1])); }
    let den = den.min(31);
    // the common orders get loops the compiler can unroll
    match na {
        1 => lpc::<1>(pc, out, coefs, 1, cs, den),
        2 => lpc::<2>(pc, out, coefs, 2, cs, den),
        3 => lpc::<3>(pc, out, coefs, 3, cs, den),
        4 => lpc::<4>(pc, out, coefs, 4, cs, den),
        5 => lpc::<5>(pc, out, coefs, 5, cs, den),
        6 => lpc::<6>(pc, out, coefs, 6, cs, den),
        7 => lpc::<7>(pc, out, coefs, 7, cs, den),
        8 => lpc::<8>(pc, out, coefs, 8, cs, den),
        _ => lpc::<0>(pc, out, coefs, na, cs, den),
    }
}

/// unpc's adaptive FIR past the warm-up: order `N` when N > 0, else `na`.
#[inline(always)]
fn lpc<const N: usize>(pc: &[i32], out: &mut [i32], coefs: &mut [i16; 32], na: usize, cs: u32, den: u32) {
    let na = if N > 0 { N } else { na };
    let num = out.len();
    let half = if den == 0 { 0 } else { 1i32 << (den - 1) };
    let co = &mut coefs[..na];
    for j in na + 1..num {
        let top = out[j - na - 1];
        // win[na-1-k] is out[j-1-k], the sample coefs[k] weighs
        let win = &out[j - na..j];
        let mut sum = 0i32;
        for k in 0..na { sum = sum.wrapping_add((co[k] as i32).wrapping_mul(win[na - 1 - k].wrapping_sub(top))); }
        let del = pc[j];
        let mut del0 = del;
        let v = del.wrapping_add(top).wrapping_add(sum.wrapping_add(half) >> den);
        if del > 0 {
            for k in (0..na).rev() {
                let dd = top.wrapping_sub(win[na - 1 - k]);
                let sgn = dd.signum();
                co[k] = co[k].wrapping_sub(sgn as i16);
                del0 = del0.wrapping_sub(((na - k) as i32).wrapping_mul(sgn.wrapping_mul(dd) >> den));
                if del0 <= 0 { break; }
            }
        } else if del < 0 {
            for k in (0..na).rev() {
                let dd = top.wrapping_sub(win[na - 1 - k]);
                let sgn = dd.signum();
                co[k] = co[k].wrapping_add(sgn as i16);
                del0 = del0.wrapping_sub(((na - k) as i32).wrapping_mul(sgn.wrapping_neg().wrapping_mul(dd) >> den));
                if del0 >= 0 { break; }
            }
        }
        out[j] = v.wrapping_shl(cs).wrapping_shr(cs);
    }
}

struct Alac { cfg: Cfg, pred: Vec<i32>, mix: [Vec<i32>; 2], shift: Vec<u32>, out: Vec<i32> }

/// One channel's predictor parameters.
struct Chan { mode: u32, den: u32, pbf: u32, num: usize, coefs: [i16; 32] }
fn chan_params(br: &mut Bits) -> Chan {
    let h = br.read(8);
    let (mode, den) = (h >> 4, h & 15);
    let h = br.read(8);
    let (pbf, num) = (h >> 5, (h & 31) as usize);
    let mut coefs = [0i16; 32];
    for c in coefs.iter_mut().take(num) { *c = br.read(16) as u16 as i16; }
    Chan { mode, den, pbf, num, coefs }
}

impl Alac {
    fn new(cfg: Cfg) -> Alac {
        let n = cfg.frame_len as usize;
        Alac { cfg, pred: vec![0; n], mix: [vec![0; n], vec![0; n]], shift: vec![0; 2 * n], out: vec![0; n * cfg.ch] }
    }

    /// Residuals then prediction for one channel into mix[which].
    fn channel(&mut self, br: &mut Bits, p: &mut Chan, n: usize, chan_bits: u32, which: usize) -> Result<(), ()> {
        let c = self.cfg;
        dyn_decomp(br, &mut self.pred[..n], chan_bits, c.mb, (c.pb * p.pbf) / 4, c.kb)?;
        if p.mode != 0 {
            // Apple's decoder runs a first-order pass first for any non-zero mode
            let cs = 32 - chan_bits.min(32);
            let b = &mut self.pred[..n];
            for j in 1..n { b[j] = b[j].wrapping_add(b[j - 1]).wrapping_shl(cs).wrapping_shr(cs); }
        }
        unpc(&self.pred[..n], &mut self.mix[which][..n], &mut p.coefs, p.num, chan_bits, p.den);
        Ok(())
    }

    /// Decodes one packet into `out` (interleaved, WAV order); the frame count.
    fn decode(&mut self, pkt: &[u8]) -> Result<usize, ()> {
        let c = self.cfg;
        let mut br = Bits::new(pkt);
        let mut ci = 0usize;
        let mut frames: Option<usize> = None;
        let remap = &REMAP[c.ch - 1];
        while ci < c.ch {
            if br.over() { return Err(()); }
            let tag = br.read(3);
            match tag {
                0 | 1 | 3 => {
                    let stereo = tag == 1;
                    if stereo && ci + 2 > c.ch { return Err(()); }
                    br.read(4); // element instance
                    if br.read(12) != 0 { return Err(()); }
                    let hb = br.read(4);
                    let bytes_shifted = (hb >> 1) & 3;
                    if bytes_shifted == 3 { return Err(()); }
                    let mut shift = bytes_shifted * 8;
                    let mut n = c.frame_len as usize;
                    if hb >> 3 != 0 { n = br.read(32) as usize; }
                    if n > c.frame_len as usize || frames.map_or(false, |f| f != n) { return Err(()); }
                    frames = Some(n);
                    let nch = if stereo { 2 } else { 1 };
                    let (mut mix_bits, mut mix_res) = (0u32, 0i32);
                    if hb & 1 == 0 {
                        mix_bits = br.read(8);
                        mix_res = br.read(8) as u8 as i8 as i32;
                        let mut pu = chan_params(&mut br);
                        let mut pv = if stereo { Some(chan_params(&mut br)) } else { None };
                        if c.bits < shift { return Err(()); }
                        let chan_bits = c.bits - shift + if stereo { 1 } else { 0 };
                        let shift_at = br.pos;
                        if shift != 0 { br.skip(shift as usize * n * nch); }
                        if br.over() { return Err(()); }
                        self.channel(&mut br, &mut pu, n, chan_bits, 0)?;
                        if let Some(pv) = pv.as_mut() { self.channel(&mut br, pv, n, chan_bits, 1)?; }
                        if shift != 0 {
                            let mut sb = Bits { b: br.b, pos: shift_at, end: br.end };
                            for v in self.shift[..n * nch].iter_mut() { *v = sb.read(shift); }
                        }
                    } else {
                        // uncompressed
                        let cb = c.bits;
                        for i in 0..n {
                            for k in 0..nch { self.mix[k][i] = sext(br.read(cb), cb); }
                        }
                        if br.over() { return Err(()); }
                        shift = 0;
                    }
                    let ch = c.ch;
                    if stereo {
                        let (u, v) = (&self.mix[0][..n], &self.mix[1][..n]);
                        let (pl, pr) = (remap[ci], remap[ci + 1]);
                        for i in 0..n {
                            let (mut l, mut r) = (u[i], v[i]);
                            if mix_res != 0 {
                                l = u[i].wrapping_add(v[i]).wrapping_sub(mix_res.wrapping_mul(v[i]).wrapping_shr(mix_bits));
                                r = l.wrapping_sub(v[i]);
                            }
                            if shift != 0 {
                                l = l.wrapping_shl(shift) | self.shift[2 * i] as i32;
                                r = r.wrapping_shl(shift) | self.shift[2 * i + 1] as i32;
                            }
                            self.out[i * ch + pl] = l;
                            self.out[i * ch + pr] = r;
                        }
                    } else {
                        let pos = remap[ci];
                        for i in 0..n {
                            let mut x = self.mix[0][i];
                            if shift != 0 { x = x.wrapping_shl(shift) | self.shift[i] as i32; }
                            self.out[i * ch + pos] = x;
                        }
                    }
                    ci += nch;
                }
                4 => {
                    // data stream element: skipped
                    br.read(4);
                    let align = br.read(1);
                    let mut count = br.read(8) as usize;
                    if count == 255 { count += br.read(8) as usize; }
                    if align != 0 { br.skip((8 - (br.pos & 7)) & 7); }
                    br.skip(count * 8);
                }
                6 => {
                    // fill element: skipped
                    let mut count = br.read(4) as usize;
                    if count == 15 { count += br.read(8) as usize; count -= 1; }
                    br.skip(count * 8);
                }
                7 => break,
                _ => return Err(()), // CCE / PCE: not used by ALAC
            }
        }
        let n = frames.ok_or(())?;
        // channels the packet didn't carry stay silent
        if ci < c.ch { for i in 0..n { for k in ci..c.ch { self.out[i * c.ch + remap[k]] = 0; } } }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints() {
        let b = [0x81, 0x00, 0x7f, 0xff, 0x7f];
        let mut p = 0;
        assert_eq!(varint(&b, &mut p), Some(128));
        assert_eq!(varint(&b, &mut p), Some(127));
        assert_eq!(varint(&b, &mut p), Some(0x3fff));
        assert_eq!(varint(&b, &mut p), None);
    }

    /// CAF_PROBE="a.caf;b.caf" cargo test -- --nocapture: prints what probe finds.
    #[test]
    fn probe_files() {
        let Ok(v) = std::env::var("CAF_PROBE") else { return };
        for p in v.split(';').filter(|p| !p.is_empty()) {
            match probe(Path::new(p)) {
                Some(i) => println!("{p}: {:.6} s, title {:?}, artist {:?}, album {:?}, year {:?}, track {}", i.secs, i.title, i.artist, i.album, i.year, i.track),
                None => println!("{p}: none"),
            }
        }
    }

    /// CAF_BENCH="a.caf;b.caf" cargo test --release -- --nocapture: decode speed (no output written).
    #[test]
    fn bench_files() {
        let Ok(v) = std::env::var("CAF_BENCH") else { return };
        for p in v.split(';').filter(|p| !p.is_empty()) {
            let t = std::time::Instant::now();
            let Ok((mut s, _)) = open(Path::new(p), 0.0) else { println!("{p}: open failed"); continue };
            let (mut out, mut n) = (Vec::new(), 0usize);
            while { out.clear(); s.read(&mut out) } { n += out.len(); }
            let secs = (n / s.channels() as usize) as f64 / s.rate() as f64;
            let el = t.elapsed().as_secs_f64();
            println!("{p}: {secs:.1} s of audio in {el:.3} s = {:.0}x realtime", secs / el);
        }
    }

    #[test]
    fn garbage_packets_dont_panic() {
        for ch in 1..=8 {
            for bits in [16, 20, 24, 32] {
                let mut d = Alac::new(Cfg { frame_len: 4096, bits, pb: 40, mb: 10, kb: 14, ch });
                let mut s = 0x1234_5678u32 ^ (ch as u32 * 977 + bits);
                for len in [0usize, 1, 3, 8, 40, 300, 5000, 30000] {
                    for _ in 0..20 {
                        let pkt: Vec<u8> = (0..len).map(|_| { s ^= s << 13; s ^= s >> 17; s ^= s << 5; (s >> 3) as u8 }).collect();
                        let _ = d.decode(&pkt);
                        let mut z = pkt.clone();
                        if !z.is_empty() { z[0] &= 0x1f; } // an SCE/CPE tag, to get past the first check
                        let _ = d.decode(&z);
                    }
                }
            }
        }
    }
}
