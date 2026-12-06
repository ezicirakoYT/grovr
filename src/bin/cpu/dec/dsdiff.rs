//! DSDIFF (.dff): Philips' 1-bit DSD container, plain (the "DSD " chunk: MSB-first bytes, channels byte-interleaved)
//! or DST-compressed (the "DST " chunk: one DSTF frame per 1/75 s, ISO/IEC 14496-3 subpart 10, decoded here).
//! DSD becomes 88.2 kHz-class PCM exactly the way the DSF path in audio.rs does it (the same windowed-sinc FIR,
//! the same per-byte tables and summation order, the same start-up history and lag), so a .dff and a .dsf of the
//! same bits give the same samples. Tags: an "ID3 " chunk (top level or inside PROP) and DIIN's DITI / DIAR.
use super::{tags, Info, Stream};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

pub const EXTS: &[&str] = &["dff"];

/// Output PCM frames per read for plain DSD (the DST path gives one frame of 1/75 s at a time).
const CHUNK_FRAMES: usize = 1024;

// ---------- the container

enum Body {
    /// Plain DSD: `len` bytes of interleaved data at `at`.
    Dsd { at: u64, len: u64 },
    /// DST: the "DST " chunk's sub-chunks at `at..end`, `frames` frames (FRTE), an optional DSTI index (at, entries).
    Dst { at: u64, end: u64, frames: u64, index: Option<(u64, u64)> },
}

struct Dff {
    fs: u32,
    ch: usize,
    /// Output channel c is the file's channel order[c] (WAVE order when the CHNL ids say so).
    order: Vec<usize>,
    body: Body,
    id3: Vec<u64>,
    title: String,
    artist: String,
}

fn be16(b: &[u8]) -> u16 { u16::from_be_bytes([b[0], b[1]]) }
fn be32(b: &[u8]) -> u32 { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) }
fn be64(b: &[u8]) -> u64 { u64::from_be_bytes(b[..8].try_into().unwrap()) }

/// DSDIFF text: UTF-8 when it is, otherwise Latin-1.
fn text(b: &[u8]) -> String {
    let b = &b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())];
    match std::str::from_utf8(b) { Ok(s) => s.trim().to_string(), Err(_) => b.iter().map(|&c| c as char).collect::<String>().trim().to_string() }
}

/// Sub-chunks of an in-memory chunk body: (id, data).
fn subchunks(b: &[u8]) -> Vec<([u8; 4], usize, &[u8])> {
    let mut v = Vec::new();
    let mut p = 0usize;
    while p + 12 <= b.len() {
        let id: [u8; 4] = b[p..p + 4].try_into().unwrap();
        let size = be64(&b[p + 4..]);
        let start = p + 12;
        let Some(end) = (start as u64).checked_add(size).filter(|&e| e <= b.len() as u64) else { break };
        v.push((id, start, &b[start..end as usize]));
        p = end as usize + (size & 1) as usize;
    }
    v
}

fn read_at(f: &mut File, at: u64, n: usize) -> Option<Vec<u8>> {
    let mut b = vec![0u8; n];
    f.seek(SeekFrom::Start(at)).ok()?;
    f.read_exact(&mut b).ok()?;
    Some(b)
}

fn parse(f: &mut File) -> Result<Dff, String> {
    let flen = f.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    let h = read_at(f, 0, 16).ok_or("not a DSDIFF file")?;
    if &h[0..4] != b"FRM8" || &h[12..16] != b"DSD " { return Err("not a DSDIFF file".into()); }
    let end = 12u64.saturating_add(be64(&h[4..])).min(flen);
    let (mut fs, mut ch, mut ids, mut cmpr) = (0u32, 0usize, Vec::new(), *b"DSD ");
    let (mut body, mut dst_chunk, mut index) = (None, None, None);
    let (mut id3, mut title, mut artist) = (Vec::new(), String::new(), String::new());
    let mut pos = 16u64;
    while pos.saturating_add(12) <= end {
        let Some(c) = read_at(f, pos, 12) else { break };
        let size = be64(&c[4..]);
        let data = pos + 12;
        // the chunk as far as the file goes (a truncated file still plays what it has)
        let avail = size.min(flen.saturating_sub(data));
        match &c[0..4] {
            b"PROP" if avail <= 1 << 20 => {
                let b = read_at(f, data, avail as usize).ok_or("unreadable PROP")?;
                if b.len() < 4 || &b[0..4] != b"SND " { return Err("bad PROP chunk".into()); }
                for (id, off, d) in subchunks(&b[4..]) {
                    match &id {
                        b"FS  " if d.len() >= 4 => fs = be32(d),
                        b"CHNL" if d.len() >= 2 => {
                            ch = be16(d) as usize;
                            ids = d[2..].chunks_exact(4).take(ch).map(|x| <[u8; 4]>::try_from(x).unwrap()).collect();
                        }
                        b"CMPR" if d.len() >= 4 => cmpr = d[0..4].try_into().unwrap(),
                        b"ID3 " => id3.push(data + 4 + off as u64),
                        _ => {} // ABSS (start time code) and LSCO (speaker setup) don't change decoding
                    }
                }
            }
            b"DSD " => body = Some(Body::Dsd { at: data, len: avail }),
            b"DST " => dst_chunk = Some((data, data + avail, avail == size)),
            b"DSTI" => index = Some((data, avail / 12)),
            b"ID3 " => id3.push(data),
            b"DIIN" if avail <= 1 << 20 => {
                if let Some(b) = read_at(f, data, avail as usize) {
                    for (id, _, d) in subchunks(&b) {
                        let s = || if d.len() >= 4 { text(&d[4..(4 + be32(d) as usize).min(d.len())]) } else { String::new() };
                        match &id { b"DITI" => title = s(), b"DIAR" => artist = s(), _ => {} } // EMID: an id, no tag
                    }
                }
            }
            _ => {}
        }
        let Some(next) = data.checked_add(size).and_then(|n| n.checked_add(size & 1)) else { break };
        pos = next;
    }
    if fs == 0 || ch == 0 { return Err("DSDIFF without FS / CHNL".into()); }
    if ch > 8 { return Err("too many channels".into()); }
    let body = match (&cmpr, body, dst_chunk) {
        (b"DSD ", Some(b), _) => b,
        (b"DST ", _, Some((at, e, whole))) => {
            if ch > 6 { return Err("DST with more than 6 channels".into()); }
            // FRTE (the frame count) leads the DST chunk
            let mut frames = None;
            if let Some(c) = read_at(f, at, 18) {
                if &c[0..4] == b"FRTE" && be64(&c[4..]) >= 6 && be16(&c[16..]) == 75 { frames = Some(be32(&c[12..]) as u64); }
            }
            // a truncated file (or no FRTE): count the frames that are there
            let frames = match frames { Some(n) if whole => n, _ => count_frames(f, at, e, (fs / 75 / 8) as usize * ch + 64) };
            Body::Dst { at, end: e, frames, index }
        }
        _ => return Err(format!("unsupported DSDIFF compression '{}'", String::from_utf8_lossy(&cmpr))),
    };
    // WAVE channel order from the CHNL ids, when they are all known and distinct
    let rank = |id: &[u8; 4]| match id { b"SLFT" | b"MLFT" => Some(0), b"SRGT" | b"MRGT" => Some(1), b"C   " => Some(2), b"LFE " => Some(3), b"LS  " => Some(4), b"RS  " => Some(5), _ => None };
    let mut order: Vec<usize> = (0..ch).collect();
    let ranks: Option<Vec<u8>> = ids.iter().map(rank).collect();
    if let Some(r) = ranks.filter(|r| r.len() == ch) {
        let mut s = r.clone();
        s.sort();
        s.dedup();
        if s.len() == ch { order.sort_by_key(|&i| r[i]); }
    }
    Ok(Dff { fs, ch, order, body, id3, title, artist })
}

/// The DSTF chunks in a DST chunk body (scanning headers only).
fn count_frames(f: &mut File, at: u64, end: u64, max: usize) -> u64 {
    let Some(mut fr) = f.try_clone().ok().and_then(|f| Frames::new(f, at, end, 0, u64::MAX)) else { return 0 };
    while fr.read(None, max) {}
    fr.frame
}

/// The rate class and decimation: output fs / (8·d) at 88.2 kHz (or 96 kHz for 48k-family DSD).
fn rates(fs: u32) -> Option<(u32, usize)> {
    for base in [88200u32, 96000] {
        if fs % base == 0 && (fs / base) % 8 == 0 && fs / base >= 8 { return Some((base, (fs / base / 8) as usize)); }
    }
    None
}

// ---------- DSD to PCM: audio.rs's Dsf filter, unchanged

/// The FIR as per-byte tables: table[k·256 + b] is window byte k's share of the sum (LSB = earliest bit), as audio.rs
/// builds it for DSF.
fn fir_table(fs: u32, d: usize) -> (usize, Vec<f32>) {
    let taps = (48 * d).min(768);
    let l = taps * 8;
    let width = 5.5 * fs as f64 / l as f64;
    let fc = (20000.0 + width / 2.0) / fs as f64;
    let mid = (l as f64 - 1.0) / 2.0;
    let mut hk: Vec<f64> = (0..l).map(|n| {
        let x = n as f64 - mid;
        let sinc = if x == 0.0 { 2.0 * fc } else { (2.0 * std::f64::consts::PI * fc * x).sin() / (std::f64::consts::PI * x) };
        let w = 0.42 - 0.5 * (2.0 * std::f64::consts::PI * n as f64 / (l as f64 - 1.0)).cos() + 0.08 * (4.0 * std::f64::consts::PI * n as f64 / (l as f64 - 1.0)).cos();
        sinc * w
    }).collect();
    let sum: f64 = hk.iter().sum();
    for x in &mut hk { *x /= sum; }
    let mut table = vec![0f32; taps * 256];
    for k in 0..taps { for b in 0..256usize { table[k * 256 + b] = (0..8).map(|i| if (b >> i) & 1 == 1 { hk[8 * k + i] } else { -hk[8 * k + i] }).sum::<f64>() as f32; } }
    (taps, table)
}

/// The decimating filter's state. Output m (counting from the file's start, before the lag is dropped) is the window
/// of bytes [(m+1)·d − taps, (m+1)·d); bytes before the file's start are 0x69 (DSD silence), as in audio.rs.
struct Pcm {
    ch: usize,
    d: usize,
    taps: usize,
    /// fir_table's rows, one per window byte.
    table: Vec<[f32; 256]>,
    order: Vec<usize>,
    /// Per file channel: bit-reversed (LSB-first) bytes from global byte `w0` on.
    w: Vec<Vec<u8>>,
    w0: i64,
    /// The next filter output, and the end (the file's whole outputs).
    m: u64,
    m_end: u64,
}
impl Pcm {
    fn need(&self) -> i64 { (self.m as i64 + 1) * self.d as i64 - self.taps as i64 }
    fn have(&self) -> i64 { self.w0 + self.w[0].len() as i64 }
    /// The first byte the source must deliver.
    fn start(&self) -> u64 { self.have().max(0) as u64 }
    /// Takes interleaved MSB-first bytes (`data.len() / ch` per channel) starting at global byte `pos`, and appends
    /// the outputs they complete.
    fn push(&mut self, data: &[u8], pos: u64, out: &mut Vec<f32>) {
        let ch = self.ch;
        let n = data.len() / ch;
        let have = self.have();
        if (pos as i64) > have { return; } // a gap never happens: sources deliver contiguously
        let skip = (have - pos as i64) as usize;
        if skip >= n { return; }
        for c in 0..ch {
            let w = &mut self.w[c];
            w.reserve(n - skip);
            w.extend(data[skip * ch + c..n * ch].iter().step_by(ch).map(|b| b.reverse_bits()));
        }
        let (d, t) = (self.d as i64, self.taps);
        let lim = (self.have() / d).max(0) as u64; // outputs m < lim have their whole window
        let count = lim.min(self.m_end).saturating_sub(self.m) as usize;
        if count > 0 {
            let base = out.len();
            out.resize(base + count * ch, 0.0);
            for (oc, &c) in self.order.iter().enumerate() {
                let w = &self.w[c];
                let first = ((self.m as i64 + 1) * d - t as i64 - self.w0) as usize;
                let table = &self.table[..t];
                let dd = self.d;
                let mut j = 0;
                // eight outputs at a time: independent sums (each still adds its taps in order, so the result is
                // exactly the one-at-a-time sum) that share each table row while it is in cache
                while j + 8 <= count {
                    let a = first + j * dd;
                    let s: [&[u8]; 8] = std::array::from_fn(|i| &w[a + i * dd..a + i * dd + t]);
                    let mut acc = [0f32; 8];
                    for k in 0..t {
                        let row = &table[k];
                        for i in 0..8 { acc[i] += row[s[i][k] as usize]; }
                    }
                    for i in 0..8 { out[base + (j + i) * ch + oc] = acc[i]; }
                    j += 8;
                }
                for j in j..count {
                    let s = &w[first + j * dd..first + j * dd + t];
                    let mut acc = 0f32;
                    for (row, &b) in table.iter().zip(s) { acc += row[b as usize]; }
                    out[base + j * ch + oc] = acc;
                }
            }
            self.m += count as u64;
        }
        let drop = (self.need() - self.w0).clamp(0, self.w[0].len() as i64) as usize;
        if drop > 0 { for w in &mut self.w { w.drain(..drop); } self.w0 += drop as i64; }
    }
    fn done(&self) -> bool { self.m >= self.m_end }
}

// ---------- DST (ISO/IEC 14496-3 subpart 10), bit-exact with FFmpeg's dstdec.c

struct Bits<'a> { b: &'a [u8], p: usize }
impl<'a> Bits<'a> {
    #[inline(always)]
    fn bits(&mut self, n: u32) -> u32 {
        if n == 0 { return 0; }
        let i = self.p >> 3;
        let w = if i + 8 <= self.b.len() { u64::from_be_bytes(self.b[i..i + 8].try_into().unwrap()) } else {
            let mut t = [0u8; 8];
            for (k, x) in t.iter_mut().enumerate() { *x = *self.b.get(i + k).unwrap_or(&0); }
            u64::from_be_bytes(t)
        };
        self.p += n as usize;
        ((w << (self.p - n as usize & 7)) >> (64 - n)) as u32
    }
    fn bit(&mut self) -> bool { self.bits(1) == 1 }
    fn sbits(&mut self, n: u32) -> i32 { ((self.bits(n) << (32 - n)) as i32) >> (32 - n) }
    fn left(&self) -> i64 { self.b.len() as i64 * 8 - self.p as i64 }
    /// FFmpeg's get_ur_golomb_jpegls(k, limit = bits left, esc_len = 0).
    fn golomb(&mut self, k: u32) -> i32 {
        let limit = self.left();
        let mut i = 0i64;
        while i < limit && self.left() > 0 && self.bits_peek1() == 0 { self.p += 1; i += 1; }
        self.p += 1;
        if i < limit - 1 { ((i as u32) << k).wrapping_add(self.bits(k)) as i32 } else if i == limit - 1 { 1 } else { -1 }
    }
    fn bits_peek1(&self) -> u32 { self.b.get(self.p >> 3).map_or(0, |&x| (x >> (7 - (self.p & 7))) as u32 & 1) }
}

const MAXE: usize = 12; // 2 × 6 channels

struct Table { elements: usize, length: [usize; MAXE], coeff: [[i32; 128]; MAXE] }

struct Dst {
    ch: usize,
    spf: usize,
    fsets: Table,
    probs: Table,
    filter: Vec<[[i16; 256]; 16]>,
}

impl Dst {
    fn new(ch: usize, spf: usize) -> Dst {
        let t = || Table { elements: 0, length: [0; MAXE], coeff: [[0; 128]; MAXE] };
        Dst { ch, spf, fsets: t(), probs: t(), filter: vec![[[0; 256]; 16]; MAXE] }
    }

    fn read_map(g: &mut Bits, t: &mut Table, map: &mut [usize; 6], ch: usize) -> Option<()> {
        t.elements = 1;
        *map = [0; 6];
        if !g.bit() {
            for m in map.iter_mut().take(ch).skip(1) {
                let bits = (31 - (t.elements as u32).leading_zeros()) + 1;
                *m = g.bits(bits) as usize;
                if *m == t.elements {
                    t.elements += 1;
                    if t.elements >= MAXE { return None; }
                } else if *m > t.elements { return None; }
            }
        }
        Some(())
    }

    fn read_table(g: &mut Bits, t: &mut Table, pred: &[[i32; 3]; 3], length_bits: u32, coeff_bits: u32, signed: bool, offset: i32) -> Option<()> {
        let raw = |g: &mut Bits| (if signed { g.sbits(coeff_bits) } else { g.bits(coeff_bits) as i32 }).wrapping_add(offset);
        for i in 0..t.elements {
            let len = g.bits(length_bits) as usize + 1;
            t.length[i] = len;
            let c = &mut t.coeff[i];
            if !g.bit() {
                for x in c.iter_mut().take(len) { *x = raw(g); }
            } else {
                let method = g.bits(2) as usize;
                if method == 3 { return None; }
                for x in c.iter_mut().take(method + 1) { *x = raw(g); } // method+1 even when longer than the set
                let lsb = g.bits(3);
                for j in method + 1..len {
                    let mut x = 0i32;
                    for k in 0..=method { x = x.wrapping_add(pred[method][k].wrapping_mul(c[j - k - 1])); }
                    let mut v = g.golomb(lsb);
                    if v != 0 && g.bit() { v = v.wrapping_neg(); }
                    if x >= 0 { v = v.wrapping_sub(x.wrapping_add(4) / 8); } else { v = v.wrapping_add(x.wrapping_neg().wrapping_add(3) / 8); }
                    if !signed && (v < offset || v >= offset + (1 << coeff_bits)) { return None; }
                    c[j] = v;
                }
            }
        }
        Some(())
    }

    /// One DST frame into `out` (spf/8 interleaved MSB-first bytes per channel). None: a frame this can't decode.
    fn frame(&mut self, pkt: &[u8], out: &mut [u8]) -> Option<()> {
        let ch = self.ch;
        let total = self.spf / 8 * ch;
        if pkt.len() <= 1 || out.len() != total { return None; }
        let mut g = Bits { b: pkt, p: 0 };
        if !g.bit() {
            // not DST-coded: plain DSD after the first byte
            g.bit();
            if g.bits(6) != 0 { return None; }
            let n = (pkt.len() - 1).min(total);
            out[..n].copy_from_slice(&pkt[1..1 + n]);
            out[n..].fill(0x69);
            return Some(());
        }
        // segmentation: only "same, for all channels, end of channel" exists in practice (and in FFmpeg)
        if !g.bit() || !g.bit() || !g.bit() { return None; }
        let same_map = g.bit();
        let (mut fmap, mut pmap) = ([0usize; 6], [0usize; 6]);
        Self::read_map(&mut g, &mut self.fsets, &mut fmap, ch)?;
        if same_map { self.probs.elements = self.fsets.elements; pmap = fmap; } else { Self::read_map(&mut g, &mut self.probs, &mut pmap, ch)?; }
        let mut half = [false; 6];
        for h in half.iter_mut().take(ch) { *h = g.bit(); }
        Self::read_table(&mut g, &mut self.fsets, &[[-8, 0, 0], [-16, 8, 0], [-9, -5, 6]], 7, 9, true, 0)?;
        Self::read_table(&mut g, &mut self.probs, &[[-8, 0, 0], [-16, 8, 0], [-24, 24, -8]], 6, 7, false, 1)?;
        if g.bit() { return None; }
        // the prediction filters as 16 lookups of 8 taps each (bit l of a status byte: the sample l+8j back)
        let mut groups = [0usize; MAXE];
        for e in 0..self.fsets.elements {
            let len = self.fsets.length[e];
            groups[e] = len.div_ceil(8);
            for j in 0..16 {
                let n = len.saturating_sub(j * 8).min(8);
                for k in 0..256 {
                    let mut v = 0i64;
                    for l in 0..n { v += (((k >> l) & 1) as i64 * 2 - 1) * self.fsets.coeff[e][j * 8 + l] as i64; }
                    if v != v as i16 as i64 { return None; }
                    self.filter[e][j][k] = v as i16;
                }
            }
        }
        // arithmetic decoding
        let (mut a, mut c) = (4095u32, g.bits(12));
        macro_rules! ac_get { ($p:expr) => {{
            let k = (a >> 8) | ((a >> 7) & 1);
            let q = k.wrapping_mul($p);
            let a_q = a.wrapping_sub(q);
            let e = c < a_q;
            if e { a = a_q; } else { a = q; c = c.wrapping_sub(a_q); }
            if a < 2048 {
                let n = 11 - (31 - (a | 1).leading_zeros());
                a <<= n;
                c = (c << n) | g.bits(n);
            }
            e
        }}}
        let x = self.fsets.coeff[0][0];
        let _dst_x_bit = ac_get!(((((x & 127) as u8).reverse_bits() >> 1) + 1) as u32);
        out.fill(0);
        // per channel: its filter's lookups, until when it uses probability ½, its probability table
        let chans: Vec<(&[[i16; 256]], usize, &[i32])> = (0..ch).map(|c_| {
            let fe = fmap[c_];
            let half_until = if half[c_] { self.fsets.length[fe] } else { 0 };
            (&self.filter[fe][..groups[fe]], half_until, &self.probs.coeff[pmap[c_]][..self.probs.length[pmap[c_]]])
        }).collect();
        let mut status = [u128::from_le_bytes([0xAA; 16]); 6];
        for i in 0..self.spf {
            let byte = (i >> 3) * ch;
            let shift = 7 - (i & 7);
            for (c_, &(f, half_until, pt)) in chans.iter().enumerate() {
                let st = status[c_];
                let sb = st.to_le_bytes();
                let mut sum = 0i32;
                for (row, &b) in f.iter().zip(&sb) { sum += row[b as usize] as i32; }
                let predict = sum as i16;
                let prob = if i >= half_until {
                    let idx = ((predict as i32).unsigned_abs() >> 3) as usize;
                    pt[idx.min(pt.len() - 1)] as u32
                } else { 128 };
                let residual = ac_get!(prob);
                let v = (predict < 0) as u8 ^ residual as u8;
                out[byte + c_] |= v << shift;
                status[c_] = (st << 1) | v as u128;
            }
        }
        Some(())
    }
}

// ---------- the stream

enum Source {
    Plain { f: File, at: u64, bytes: u64, pos: u64, buf: Vec<u8> },
    Dst(Box<DstSrc>),
}

/// The DSTF chunks in order, read from `next` on.
struct Frames { f: BufReader<File>, next: u64, end: u64, frame: u64, frames: u64, last: u64 }
impl Frames {
    fn new(f: File, at: u64, end: u64, frame: u64, frames: u64) -> Option<Frames> {
        let mut f = BufReader::with_capacity(1 << 16, f);
        f.seek(SeekFrom::Start(at)).ok()?;
        Some(Frames { f, next: at, end, frame, frames, last: at })
    }
    /// The next frame: its data into `pkt` (skipped when None), at most `max` bytes. A chunk header that makes no
    /// sense (corruption) is passed over by searching on for the next plausible DSTF header. False at the end.
    fn read(&mut self, mut pkt: Option<&mut Vec<u8>>, max: usize) -> bool {
        while self.frame < self.frames && self.next + 12 <= self.end {
            let mut h = [0u8; 12];
            if self.f.read_exact(&mut h).is_err() { return false; }
            let size = be64(&h[4..]);
            let room = self.end - self.next - 12;
            let ok = size <= room && match &h[0..4] { b"DSTF" => size > 0 && size <= max as u64, b"DSTC" | b"FRTE" => size <= 64, _ => false };
            if !ok {
                if !self.resync(max) { return false; }
                continue;
            }
            let at = self.next;
            let skip = size + (size & 1);
            self.next += 12 + skip;
            let is_frame = &h[0..4] == b"DSTF";
            match pkt.as_deref_mut() {
                Some(p) if is_frame => {
                    p.resize(size as usize, 0);
                    if self.f.read_exact(p).is_err() { return false; }
                    if size & 1 == 1 && self.f.seek_relative(1).is_err() { return false; }
                }
                _ => if self.f.seek_relative(skip as i64).is_err() { return false; },
            }
            if is_frame {
                self.frame += 1;
                self.last = at;
                return true;
            }
        }
        false
    }
    /// Moves `next` to the next "DSTF" header after it whose size is plausible; false when there is none.
    fn resync(&mut self, max: usize) -> bool {
        let mut p = self.next + 1;
        let mut buf = vec![0u8; 1 << 16];
        while p + 12 <= self.end {
            let n = ((self.end - p) as usize).min(buf.len());
            if self.f.seek(SeekFrom::Start(p)).is_err() || self.f.read_exact(&mut buf[..n]).is_err() { return false; }
            for i in 0..=n - 12 {
                if &buf[i..i + 4] == b"DSTF" {
                    let (q, size) = (p + i as u64, be64(&buf[i + 4..]));
                    if size > 0 && size <= max as u64 && size <= self.end - q - 12 {
                        self.next = q;
                        return self.f.seek(SeekFrom::Start(q)).is_ok();
                    }
                }
            }
            p += (n - 11) as u64;
        }
        false
    }
}

/// DST frames are independent, so a batch of them decodes on several threads at once.
struct DstSrc { io: Frames, fb: usize, work: Vec<(Dst, Vec<u8>, Vec<u8>)>, first: u64, ready: usize, cur: usize }
impl DstSrc {
    fn new(io: Frames, ch: usize, fb: usize) -> DstSrc {
        let n = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 8);
        let work = (0..n).map(|_| (Dst::new(ch, fb * 8), Vec::new(), vec![0u8; fb * ch])).collect();
        DstSrc { io, fb, work, first: 0, ready: 0, cur: 0 }
    }
    fn next(&mut self) -> Option<(u64, &[u8])> {
        if self.cur == self.ready {
            let mut n = 0;
            while n < self.work.len() {
                let max = self.work[n].2.len() + 64;
                if !self.io.read(Some(&mut self.work[n].1), max) { break; }
                n += 1;
            }
            if n == 0 { return None; }
            // a frame that won't decode plays as silence rather than ending the track
            let one = |w: &mut (Dst, Vec<u8>, Vec<u8>)| if w.0.frame(&w.1, &mut w.2).is_none() { w.2.fill(0x69); };
            let (head, rest) = self.work[..n].split_first_mut().unwrap();
            if rest.is_empty() { one(head); } else {
                std::thread::scope(|s| {
                    for w in rest.iter_mut() { s.spawn(move || one(w)); }
                    one(head);
                });
            }
            self.first = self.io.frame - n as u64;
            self.ready = n;
            self.cur = 0;
        }
        let i = self.cur;
        self.cur += 1;
        Some(((self.first + i as u64) * self.fb as u64, &self.work[i].2[..]))
    }
}

impl Source {
    /// The next run of interleaved bytes and its global byte position per channel; None at the end.
    fn next(&mut self, ch: usize, d: usize) -> Option<(u64, &[u8])> {
        match self {
            Source::Plain { f, at, bytes, pos, buf } => {
                let n = ((CHUNK_FRAMES * d) as u64).min(bytes.saturating_sub(*pos)) as usize;
                if n == 0 { return None; }
                buf.resize(n * ch, 0);
                f.seek(SeekFrom::Start(*at + *pos * ch as u64)).ok()?;
                let mut got = 0;
                while got < buf.len() { match f.read(&mut buf[got..]) { Ok(0) | Err(_) => break, Ok(k) => got += k } }
                let n = got / ch;
                if n == 0 { *bytes = *pos; return None; }
                let p = *pos;
                *pos += n as u64;
                if n * ch < buf.len() { *bytes = *pos; }
                Some((p, &buf[..n * ch]))
            }
            Source::Dst(s) => s.next(),
        }
    }
}

struct DffStream { pcm: Pcm, src: Source, rate: u32 }

impl Stream for DffStream {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.pcm.ch as u16 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        let base = out.len();
        let (ch, d) = (self.pcm.ch, self.pcm.d);
        while out.len() == base && !self.pcm.done() {
            let Some((pos, data)) = self.src.next(ch, d) else { break };
            self.pcm.push(data, pos, out);
        }
        out.len() > base
    }
}

/// Where frame `k`'s DSTF chunk header is: from the DSTI index when it checks out, else by walking the chunks.
fn find_frame(f: &mut File, at: u64, end: u64, index: Option<(u64, u64)>, k: u64, max: usize) -> Option<u64> {
    if k == 0 { return Some(at); }
    if let Some((ia, n)) = index {
        if k < n {
            if let Some(e) = read_at(f, ia + k * 12, 12) {
                let (off, len) = (be64(&e), be32(&e[8..]) as u64);
                // the offset of the frame's data, or of its chunk (writers differ): take whichever is a DSTF chunk
                for c in [off.wrapping_sub(12), off] {
                    if c >= at && c.saturating_add(12) <= end {
                        if let Some(h) = read_at(f, c, 12) { if &h[0..4] == b"DSTF" && be64(&h[4..]) == len { return Some(c); } }
                    }
                }
            }
        }
    }
    let mut fr = Frames::new(f.try_clone().ok()?, at, end, 0, u64::MAX)?;
    for _ in 0..=k { if !fr.read(None, max) { return None; } }
    Some(fr.last)
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let h = parse(&mut f)?;
    let (base, d) = rates(h.fs).ok_or("unsupported DSD rate")?;
    let ch = h.ch;
    let rate = base;
    let (bytes, fb) = match &h.body {
        Body::Dsd { len, .. } => (len / ch as u64, 0usize),
        Body::Dst { frames, .. } => {
            if h.fs % 75 != 0 || (h.fs / 75) % 8 != 0 { return Err("unsupported DST rate".into()); }
            let fb = (h.fs / 75 / 8) as usize;
            (frames * fb as u64, fb)
        }
    };
    let total = bytes / d as u64; // whole outputs, as audio.rs counts them for DSF
    let (taps, table) = fir_table(h.fs, d);
    let table: Vec<[f32; 256]> = table.chunks_exact(256).map(|r| r.try_into().unwrap()).collect();
    let lag = ((taps * 8 - 1) / 2 / (8 * d)) as u64; // the filter's delay, dropped so the timing is the file's
    let want = ((at.max(0.0) * rate as f64).round() as u64).min(total);
    let mut pcm = Pcm { ch, d, taps, table, order: h.order.clone(), w: vec![Vec::new(); ch], w0: 0, m: want + lag, m_end: total };
    pcm.w0 = pcm.need();
    if pcm.w0 < 0 { for w in &mut pcm.w { w.resize((-pcm.w0) as usize, 0x69); } }
    let start = pcm.start();
    let src = match h.body {
        Body::Dsd { at, .. } => Source::Plain { f, at, bytes, pos: start.min(bytes), buf: Vec::new() },
        Body::Dst { at, end, frames, index } => {
            let k = start / fb as u64;
            let next = if k >= frames { end } else { find_frame(&mut f, at, end, index, k, fb * ch + 64).unwrap_or(end) };
            let io = Frames::new(f, next, end, k, frames).ok_or("unreadable DST chunk")?;
            Source::Dst(Box::new(DstSrc::new(io, ch, fb)))
        }
    };
    Ok((Box::new(DffStream { pcm, src, rate }), want))
}

pub fn probe(path: &Path) -> Option<Info> {
    let mut f = File::open(path).ok()?;
    let h = parse(&mut f).ok()?;
    let samples = match h.body {
        Body::Dsd { len, .. } => len / h.ch as u64 * 8,
        Body::Dst { frames, .. } => frames * (h.fs / 75) as u64,
    };
    let mut i = Info { secs: samples as f64 / h.fs as f64, ..Default::default() };
    drop(f);
    for &at in &h.id3 { tags::id3v2_at(path, at, &mut i); }
    tags::set(&mut i, "title", &h.title);
    tags::set(&mut i, "artist", &h.artist);
    Some(i)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole file decoded to interleaved MSB-first DSD bytes (file channel order).
    fn decode_dsd(path: &Path) -> (usize, Vec<u8>) {
        let mut f = File::open(path).unwrap();
        let h = parse(&mut f).unwrap();
        let ch = h.ch;
        let mut src = match h.body {
            Body::Dsd { at, len } => Source::Plain { f, at, bytes: len / ch as u64, pos: 0, buf: Vec::new() },
            Body::Dst { at, end, frames, .. } => {
                let fb = (h.fs / 75 / 8) as usize;
                Source::Dst(Box::new(DstSrc::new(Frames::new(f, at, end, 0, frames).unwrap(), ch, fb)))
            }
        };
        let mut all = Vec::new();
        while let Some((_, b)) = src.next(ch, 4) { all.extend_from_slice(b); }
        (ch, all)
    }

    /// FFmpeg's ff_dsd2pcm_translate (libavcodec/dsd.c, MSB-first tables): what its dsd_msbf and dst decoders
    /// output, one float per DSD byte.
    fn ffmpeg_dsd2pcm(dsd: &[u8], ch: usize) -> Vec<f32> {
        const HTAPS: [f64; 48] = [
            0.09950731974056658, 0.09562845727714668, 0.08819647126516944, 0.07782552527068175, 0.06534876523171299, 0.05172629311427257,
            0.0379429484910187, 0.02490921351762261, 0.0133774746265897, 0.003883043418804416, -0.003284703416210726, -0.008080250212687497,
            -0.01067241812471033, -0.01139427235000863, -0.0106813877974587, -0.009007905078766049, -0.006828859761015335, -0.004535184322001496,
            -0.002425035959059578, -0.0006922187080790708, 0.0005700762133516592, 0.001353838005269448, 0.001713709169690937, 0.001742046839472948,
            0.001545601648013235, 0.001226696225277855, 0.0008704322683580222, 0.0005381636200535649, 0.000266446345425276, 7.002968738383528e-05,
            -5.279407053811266e-05, -0.0001140625650874684, -0.0001304796361231895, -0.0001189970287491285, -9.396247155265073e-05, -6.577634378272832e-05,
            -4.07492895872535e-05, -2.17407957554587e-05, -9.163058931391722e-06, -2.017460145032201e-06, 1.249721855219005e-06, 2.166655190537392e-06,
            1.930520892991082e-06, 1.319400334374195e-06, 7.410039764949091e-07, 3.423230509967409e-07, 1.244182214744588e-07, 3.130441005359396e-08,
        ];
        const CT: usize = 6;
        let mut ct = [[0f64; 256]; CT];
        for e in 0..256usize {
            let mut acc = [0f64; CT];
            for m in 0..8 {
                let sign = (((e >> (7 - m)) & 1) as i32 * 2 - 1) as f64;
                for t in 0..CT { acc[t] += sign * HTAPS[t * 8 + m]; }
            }
            for t in 0..CT { ct[CT - 1 - t][e] = acc[t]; }
        }
        let n = dsd.len() / ch;
        let mut out = vec![0f32; n * ch];
        for c in 0..ch {
            let (mut buf, mut pos) = ([0x69u8; 16], 0usize);
            for j in 0..n {
                buf[pos] = dsd[j * ch + c];
                let p = (pos.wrapping_sub(CT)) & 15;
                buf[p] = buf[p].reverse_bits();
                let mut sum = 0f64;
                for i in 0..CT {
                    let a = buf[(pos.wrapping_sub(i)) & 15];
                    let b = buf[(pos.wrapping_sub(CT * 2 - 1).wrapping_add(i)) & 15];
                    sum += ct[i][a as usize] + ct[i][b as usize];
                }
                out[j * ch + c] = sum as f32;
                pos = (pos + 1) & 15;
            }
        }
        out
    }

    /// DSDIFF_CMP="<file.dff>;<ffmpeg -f f32le output>": our DSD through FFmpeg's DSD→PCM must equal FFmpeg's output.
    #[test]
    fn dsd_matches_ffmpeg() {
        let Ok(v) = std::env::var("DSDIFF_CMP") else { return };
        for pair in v.split('|') {
            let (dff, refp) = pair.split_once(';').unwrap();
            let (ch, dsd) = decode_dsd(Path::new(dff));
            let ours = ffmpeg_dsd2pcm(&dsd, ch);
            let rb = std::fs::read(refp).unwrap();
            let theirs: Vec<f32> = rb.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect();
            let n = ours.len().min(theirs.len());
            let exact = (0..n).filter(|&i| ours[i].to_bits() == theirs[i].to_bits()).count();
            let maxd = (0..n).map(|i| (ours[i] - theirs[i]).abs()).fold(0f32, f32::max);
            let mut hsh = 0xcbf29ce484222325u64;
            for &b in &dsd { hsh = (hsh ^ b as u64).wrapping_mul(0x100000001b3); }
            println!("{dff}: {ch} ch, {} DSD bytes (fnv {hsh:016x}); samples ours {} ffmpeg {}; bit-identical {exact}/{n}; max |diff| {maxd:e}", dsd.len(), ours.len(), theirs.len());
            assert_eq!(exact, n);
        }
    }

    /// A frame must decode the same however we got to it (seeking by DSTI vs walking the chunks).
    #[test]
    fn dsti_lookup() {
        let Ok(v) = std::env::var("DSDIFF_DSTI") else { return };
        for p in v.split('|') {
            let mut f = File::open(p).unwrap();
            let h = parse(&mut f).unwrap();
            let Body::Dst { at, end, frames, index } = h.body else { panic!() };
            assert!(index.is_some());
            for k in 0..frames {
                let max = (h.fs / 75 / 8) as usize * h.ch + 64;
                assert_eq!(find_frame(&mut f, at, end, index, k, max), find_frame(&mut f, at, end, None, k, max), "frame {k}");
            }
            println!("{p}: {frames} frames, DSTI agrees with the chunk walk");
        }
    }

    /// DSDIFF_PROBE="<a.dff>|<b.dff>": print what the library scan gets.
    #[test]
    fn probe_print() {
        let Ok(v) = std::env::var("DSDIFF_PROBE") else { return };
        for p in v.split('|') {
            match probe(Path::new(p)) {
                Some(i) => println!("{p}: secs {:.6} title {:?} artist {:?} album {:?} year {:?} track {} art {:?}", i.secs, i.title, i.artist, i.album, i.year, i.track, i.art.as_ref().map(|a| a.len())),
                None => println!("{p}: None"),
            }
        }
    }

    /// DSDIFF_BENCH="<dst.dff>": single-thread DST decoding speed (frames only, no PCM).
    #[test]
    fn dst_bench() {
        let Ok(p) = std::env::var("DSDIFF_BENCH") else { return };
        let mut f = File::open(&p).unwrap();
        let h = parse(&mut f).unwrap();
        let Body::Dst { at, end, frames, .. } = h.body else { panic!() };
        let fb = (h.fs / 75 / 8) as usize;
        let mut io = Frames::new(f, at, end, 0, frames).unwrap();
        let mut pkts = Vec::new();
        let mut pk = Vec::new();
        while io.read(Some(&mut pk), usize::MAX) { pkts.push(pk.clone()); }
        let mut dec = Dst::new(h.ch, fb * 8);
        let mut out = vec![0u8; fb * h.ch];
        let t = std::time::Instant::now();
        for pk in &pkts { dec.frame(pk, &mut out).unwrap(); }
        let dt = t.elapsed().as_secs_f64();
        println!("{p}: {} frames ({:.2} s of audio) in {dt:.3} s single-threaded = {:.1}x realtime", pkts.len(), pkts.len() as f64 / 75.0, pkts.len() as f64 / 75.0 / dt);
    }
}
