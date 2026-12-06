//! Speech codecs: Speex in Ogg (.spx, and .ogg files whose first stream is Speex) and AMR in its storage format
//! (.amr "#!AMR\n" narrowband, .awb "#!AMR-WB\n" wideband; RFC 4867 §5). The decoders are float renditions of the
//! reference algorithms (speex.rs, amrnb.rs, amrwb.rs); output is at the codec's rate, ±1.0 full scale.
//!
//! Lengths: Speex from the Ogg granule positions (the first audio page's granule against the samples its packets
//! hold gives the encoder delay to drop, the last granule the end); AMR from its frame count (20 ms each).
//! Seeking decodes from about a second before the target so the decoder's state has settled when output starts.
use super::{tags, Info, Stream};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

mod amrnb;
mod amrwb;
mod celp;
mod nb_tab;
mod speex;
mod spx_tab;
mod wb_tab;

pub const EXTS: &[&str] = &["spx", "amr", "awb"];

/// Samples (per channel) handed out per `read`, about.
const CHUNK: usize = 16384;
/// How much is decoded ahead of a seek target, in seconds.
const PREROLL_SECS: f64 = 1.0;

fn read_up_to(r: &mut impl Read, b: &mut [u8]) -> usize {
    let mut n = 0;
    while n < b.len() {
        match r.read(&mut b[n..]) { Ok(0) | Err(_) => break, Ok(k) => n += k }
    }
    n
}

// ---------------------------------------------------------------- AMR ----

#[derive(Clone, Copy, PartialEq)]
enum AmrKind { Nb, Wb }

fn amr_magic(path: &Path) -> Result<(AmrKind, BufReader<File>), String> {
    let mut f = BufReader::with_capacity(1 << 16, File::open(path).map_err(|e| e.to_string())?);
    let mut m = [0u8; 12];
    let n = read_up_to(&mut f, &mut m);
    let m = &m[..n];
    if m.starts_with(b"#!AMR_MC") || m.starts_with(b"#!AMR-WB_MC") { return Err("multichannel AMR is not supported".into()); }
    let (kind, at) = if m.starts_with(b"#!AMR-WB\n") { (AmrKind::Wb, 9) } else if m.starts_with(b"#!AMR\n") { (AmrKind::Nb, 6) } else { return Err("not an AMR file".into()) };
    f.seek(SeekFrom::Start(at)).map_err(|e| e.to_string())?;
    Ok((kind, f))
}

/// The next frame's header byte and payload size; None at the end. A byte that can't be a frame header (padding bits
/// set) is skipped, so a damaged file finds its way back to the frames.
fn amr_next(r: &mut BufReader<File>, kind: AmrKind) -> Option<(u8, usize)> {
    loop {
        let mut h = [0u8; 1];
        if read_up_to(r, &mut h) == 0 { return None; }
        if h[0] & 0x83 != 0 { continue; }
        let ft = (h[0] >> 3 & 15) as usize;
        return Some((h[0], if kind == AmrKind::Nb { amrnb::FRAME_BYTES[ft] } else { amrwb::FRAME_BYTES[ft] }));
    }
}

enum AmrDec { Nb(Box<amrnb::AmrNb>), Wb(Box<amrwb::AmrWb>) }

struct Amr { r: BufReader<File>, kind: AmrKind, dec: AmrDec, buf: Vec<u8>, pending: Vec<f32>, end: bool }

impl Amr {
    fn frame_len(&self) -> usize { if self.kind == AmrKind::Nb { 160 } else { 320 } }
    /// Decodes the next frame onto `pending`; false at the end of the file.
    fn frame(&mut self) -> bool {
        if self.end { return false; }
        let Some((h, size)) = amr_next(&mut self.r, self.kind) else { self.end = true; return false };
        self.buf.clear();
        self.buf.resize(1 + size, 0);
        self.buf[0] = h;
        let got = read_up_to(&mut self.r, &mut self.buf[1..]);
        // a frame cut short by the end of the file still takes its 20 ms (decoded as lost)
        self.buf.truncate(1 + got);
        if got < size { self.end = true; }
        match &mut self.dec {
            AmrDec::Nb(d) => { let mut o = [0f32; 160]; d.decode(&self.buf, &mut o); self.pending.extend_from_slice(&o); }
            AmrDec::Wb(d) => { let mut o = [0f32; 320]; d.decode(&self.buf, &mut o); self.pending.extend_from_slice(&o); }
        }
        true
    }
}

impl Stream for Amr {
    fn rate(&self) -> u32 { if self.kind == AmrKind::Nb { 8000 } else { 16000 } }
    fn channels(&self) -> u16 { 1 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        let fl = self.frame_len();
        while self.pending.len() + fl <= CHUNK && self.frame() {}
        if self.pending.is_empty() { return false; }
        out.extend(self.pending.drain(..).map(|v| v.clamp(-1.0, 1.0)));
        true
    }
}

fn amr_open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let (kind, mut r) = amr_magic(path)?;
    let (rate, fl) = if kind == AmrKind::Nb { (8000u64, 160u64) } else { (16000, 320) };
    let mut want = if at.is_finite() && at > 0.0 { (at * rate as f64).round() as u64 } else { 0 };
    let first = (want / fl).saturating_sub((PREROLL_SECS * rate as f64 / fl as f64).ceil() as u64);
    // whole frames before the pre-roll are skipped by their headers
    // (and for AMR-WB, how many of them drew noise: all but the bad or empty ones while speech is on, which play as
    // silence; a SID frame starts comfort noise, which lasts until good speech)
    let (mut n, mut noisy, mut cn, mut dtx) = (0u64, 0u64, 0u64, false);
    while n < first {
        let Some((h, size)) = amr_next(&mut r, kind) else { break };
        if r.seek_relative(size as i64).is_err() { break; }
        n += 1;
        let (ft, good) = (h >> 3 & 15, h & 4 != 0);
        if ft == 9 { dtx = true; } else if ft < 9 && good { dtx = false; }
        if dtx { cn += 1; }
        if dtx || ft < 9 && good { noisy += 1; }
    }
    let dec = if kind == AmrKind::Nb {
        AmrDec::Nb(amrnb::AmrNb::new())
    } else {
        let mut d = amrwb::AmrWb::new();
        d.skip_noise(noisy, cn);
        if dtx { d.start_in_dtx(); }
        AmrDec::Wb(d)
    };
    let mut s = Amr { r, kind, dec, buf: Vec::new(), pending: Vec::new(), end: n < first };
    // decode up to the target; a file ending first puts the target at its end
    let pos = n * fl;
    while pos + s.pending.len() as u64 <= want && s.frame() {}
    let avail = pos + s.pending.len() as u64;
    if avail <= want {
        want = avail;
        s.pending.clear();
        s.end = true;
    } else {
        s.pending.drain(..(want - pos) as usize);
    }
    Ok((Box::new(s), want))
}

fn amr_probe(path: &Path) -> Option<Info> {
    let (kind, mut r) = amr_magic(path).ok()?;
    let (rate, fl) = if kind == AmrKind::Nb { (8000.0, 160.0) } else { (16000.0, 320.0) };
    let mut n = 0u64;
    while let Some((_, size)) = amr_next(&mut r, kind) {
        n += 1;
        if r.seek_relative(size as i64).is_err() { break; }
    }
    Some(Info { secs: n as f64 * fl / rate, ..Default::default() })
}

// ---------------------------------------------------------------- Ogg ----

fn ogg_crc(d: &[u8]) -> u32 {
    static T: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = T.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = (i as u32) << 24;
            for _ in 0..8 { c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04c1_1db7 } else { c << 1 }; }
            *e = c;
        }
        t
    });
    d.iter().fold(0u32, |c, &b| (c << 8) ^ t[((c >> 24) as u8 ^ b) as usize])
}

struct Page { at: u64, serial: u32, granule: i64, flags: u8, lacing: Vec<u8>, body: Vec<u8> }

/// An Ogg reader for one logical stream: pages (CRC-checked, resynchronized after damage) into packets.
struct Ogg {
    r: BufReader<File>,
    serial: Option<u32>,
    partial: Vec<u8>,
    have_partial: bool,
    queue: VecDeque<Vec<u8>>,
    /// packets completed so far (the queue's included)
    done: u64,
}

impl Ogg {
    fn new(f: File) -> Self { Ogg { r: BufReader::with_capacity(1 << 16, f), serial: None, partial: Vec::new(), have_partial: false, queue: VecDeque::new(), done: 0 } }

    /// The index of the packet `packet` returns next.
    fn next_index(&self) -> u64 { self.done - self.queue.len() as u64 }

    /// The next page of any stream; `body`: read and check it (else skip over it).
    fn page(&mut self, body: bool) -> Option<Page> {
        loop {
            let at = self.r.stream_position().ok()?;
            let mut h = [0u8; 27];
            if read_up_to(&mut self.r, &mut h) < 27 { return None; }
            if &h[0..4] != b"OggS" || h[4] != 0 {
                // damage: look for the next capture pattern
                let mut w = [0u8; 4];
                let mut pos = at + 1;
                self.r.seek(SeekFrom::Start(pos)).ok()?;
                if read_up_to(&mut self.r, &mut w[..3]) < 3 { return None; }
                loop {
                    if read_up_to(&mut self.r, &mut w[3..]) == 0 { return None; }
                    if &w == b"OggS" { break; }
                    w.copy_within(1.., 0);
                    pos += 1;
                }
                self.r.seek(SeekFrom::Start(pos)).ok()?;
                continue;
            }
            let ns = h[26] as usize;
            let mut lacing = vec![0u8; ns];
            if read_up_to(&mut self.r, &mut lacing) < ns { return None; }
            let len: usize = lacing.iter().map(|&x| x as usize).sum();
            let serial = u32::from_le_bytes(h[14..18].try_into().unwrap());
            let granule = i64::from_le_bytes(h[6..14].try_into().unwrap());
            let mut b = Vec::new();
            if body {
                b.resize(len, 0);
                if read_up_to(&mut self.r, &mut b) < len { return None; }
                let crc = u32::from_le_bytes(h[22..26].try_into().unwrap());
                let mut all = Vec::with_capacity(27 + ns + len);
                all.extend_from_slice(&h);
                all[22..26].fill(0);
                all.extend_from_slice(&lacing);
                all.extend_from_slice(&b);
                if ogg_crc(&all) != crc {
                    // a damaged page is dropped (and with it any packet spanning into it); its start may hide a page
                    if self.serial == Some(serial) { self.partial.clear(); self.have_partial = false; }
                    self.r.seek(SeekFrom::Start(at + 1)).ok()?;
                    continue;
                }
            } else if self.r.seek_relative(len as i64).is_err() {
                return None;
            }
            return Some(Page { at, serial, granule, flags: h[5], lacing, body: b });
        }
    }

    /// Splits a page of our stream into packets onto the queue. A packet whose start was lost comes out empty.
    fn take(&mut self, p: &Page) {
        let cont = p.flags & 1 != 0;
        if !cont && self.have_partial { self.partial.clear(); self.have_partial = false; }
        let mut lost_start = cont && !self.have_partial;
        let mut off = 0usize;
        for &l in &p.lacing {
            let end = (off + l as usize).min(p.body.len());
            self.partial.extend_from_slice(&p.body[off..end]);
            off = end;
            self.have_partial = true;
            if l < 255 {
                let pk = std::mem::take(&mut self.partial);
                self.have_partial = false;
                self.done += 1;
                self.queue.push_back(if lost_start { Vec::new() } else { pk });
                lost_start = false;
            }
        }
    }

    /// The next packet of our stream (the first stream seen, unless set); None at the end.
    fn packet(&mut self) -> Option<Vec<u8>> {
        loop {
            if let Some(p) = self.queue.pop_front() { return Some(p); }
            let p = self.page(true)?;
            if self.serial.is_none() { self.serial = Some(p.serial); }
            if Some(p.serial) != self.serial { continue; }
            self.take(&p);
        }
    }
}

// -------------------------------------------------------------- Speex ----

struct SpxHeader { rate: u32, mode: usize, channels: usize, fpp: usize, extra: u64, serial: u32 }

fn spx_header(p: &[u8]) -> Option<SpxHeader> {
    if p.len() < 80 || &p[..8] != b"Speex   " { return None; }
    let u = |o: usize| u32::from_le_bytes(p[o..o + 4].try_into().unwrap());
    let mode = u(40) as usize;
    let channels = u(48) as usize;
    if mode > 2 || !(1..=2).contains(&channels) { return None; }
    let mut rate = u(36);
    if !(1000..=192_000).contains(&rate) { rate = 8000 << mode; }
    Some(SpxHeader { rate, mode, channels, fpp: (u(64) as usize).clamp(1, 64), extra: (u(68) as u64).min(64), serial: 0 })
}

/// Whether the first logical stream of an Ogg file is Speex (for routing .ogg / .oga files here).
#[allow(dead_code)]
pub fn sniff_ogg(path: &Path) -> bool {
    let Ok(f) = File::open(path) else { return false };
    let mut o = Ogg::new(f);
    let Some(p) = o.page(true) else { return false };
    p.flags & 2 != 0 && p.body.len() >= 80 && &p.body[..8] == b"Speex   "
}

struct SpxInfo { h: SpxHeader, comments: Vec<u8>, /// decoded samples to drop at the start
    preskip: u64, /// samples after that (None: no granule to tell)
    length: Option<u64> }

fn spx_scan(path: &Path) -> Result<SpxInfo, String> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    let flen = f.metadata().map_err(|e| e.to_string())?.len();
    let mut o = Ogg::new(f);
    let hp = o.packet().ok_or("not an Ogg file")?;
    let mut h = spx_header(&hp).ok_or("not a Speex stream")?;
    h.serial = o.serial.unwrap_or(0);
    let heads = 2 + h.extra;
    let n = ((160usize << h.mode) * h.fpp) as u64;
    let mut comments = Vec::new();
    // the first page that completes an audio packet: its granule against the samples its packets hold
    let (mut preskip, mut offset) = (0u64, 0u64);
    let drain = |o: &mut Ogg, comments: &mut Vec<u8>| while !o.queue.is_empty() { let i = o.next_index(); let pk = o.queue.pop_front().unwrap(); if i == 1 { *comments = pk; } };
    loop {
        drain(&mut o, &mut comments);
        let Some(p) = o.page(true) else { break };
        if Some(p.serial) != o.serial { continue; }
        o.take(&p);
        if o.done > heads && p.granule >= 0 {
            let decoded = (o.done - heads) * n;
            let g = p.granule as u64;
            if p.flags & 4 == 0 && decoded >= g { preskip = decoded - g; } else if g > decoded { offset = g - decoded; }
            drain(&mut o, &mut comments);
            break;
        }
    }
    let length = last_granule(&mut o.r, flen, h.serial).map(|g| (g.max(0) as u64).saturating_sub(offset));
    Ok(SpxInfo { h, comments, preskip, length })
}

/// The granule of the last page of a stream that has one (from the file's tail).
fn last_granule(r: &mut BufReader<File>, flen: u64, serial: u32) -> Option<i64> {
    let mut back = 1u64 << 16;
    loop {
        let start = flen.saturating_sub(back);
        r.seek(SeekFrom::Start(start)).ok()?;
        let mut b = vec![0u8; (flen - start) as usize];
        let n = read_up_to(r, &mut b);
        b.truncate(n);
        let mut best = None;
        for i in 0..b.len().saturating_sub(26) {
            if &b[i..i + 4] == b"OggS" && b[i + 4] == 0 {
                let s = u32::from_le_bytes(b[i + 14..i + 18].try_into().unwrap());
                let g = i64::from_le_bytes(b[i + 6..i + 14].try_into().unwrap());
                // only a whole page whose CRC holds
                let ns = b[i + 26] as usize;
                let Some(lacing) = b.get(i + 27..i + 27 + ns) else { continue };
                let end = i + 27 + ns + lacing.iter().map(|&x| x as usize).sum::<usize>();
                let Some(page) = b.get(i..end) else { continue };
                let mut c = page.to_vec();
                c[22..26].fill(0);
                if s == serial && g != -1 && ogg_crc(&c) == u32::from_le_bytes(page[22..26].try_into().unwrap()) { best = Some(g); }
            }
        }
        if best.is_some() || start == 0 || back >= 1 << 26 { return best; }
        back <<= 2;
    }
}

struct Spx {
    o: Ogg, dec: speex::Decoder, rate: u32, ch: usize, fpp: usize, n: usize,
    /// decoded samples still to drop (encoder delay, seek pre-roll), and still to give (up to the length)
    skip: u64, left: u64,
    pcm: Vec<f32>,
    given: u64,
}

impl Spx {
    fn left_given(&self) -> u64 { self.left - self.given }
    /// Decodes the next packet onto `pcm`; false at the end.
    fn packet(&mut self) -> bool {
        let Some(pk) = self.o.packet() else { return false };
        let fs = self.dec.frame_size();
        let start = self.pcm.len();
        if pk.is_empty() {
            // a packet lost to damage: its time as silence
            self.pcm.resize(start + self.n * self.ch, 0.0);
            return true;
        }
        let mut b = speex::Bits::new(&pk);
        let mut buf = [0f32; 2 * 640];
        for _ in 0..self.fpp {
            match self.dec.decode(&mut b, &mut buf) {
                speex::Frame::Ok => {}
                speex::Frame::End => break,
                speex::Frame::Bad => { self.pcm.resize(start + self.n * self.ch, 0.0); break; }
            }
            if self.ch == 2 { self.dec.stereo(&mut buf, fs); }
            self.pcm.extend(buf[..fs * self.ch].iter().map(|v| (v * (1.0 / 32768.0)).clamp(-1.0, 1.0)));
            if b.left() < 5 || b.peek(5) == 15 { break; }
        }
        true
    }
}

impl Stream for Spx {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.ch as u16 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        let ch = self.ch;
        while ((self.pcm.len() / ch) as u64) < self.left_given().min(CHUNK.saturating_sub(self.n).max(1) as u64) {
            if !self.packet() { break; }
            if self.skip > 0 {
                let k = (self.skip as usize).min(self.pcm.len() / ch);
                self.pcm.drain(..k * ch);
                self.skip -= k as u64;
            }
        }
        let give = ((self.pcm.len() / ch) as u64).min(self.left_given()) as usize;
        if give == 0 { self.pcm.clear(); return false; }
        out.extend_from_slice(&self.pcm[..give * ch]);
        self.pcm.drain(..give * ch);
        self.given += give as u64;
        true
    }
}

fn spx_open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let si = spx_scan(path)?;
    let h = &si.h;
    let n = ((160usize << h.mode) * h.fpp) as u64;
    let length = si.length.unwrap_or(u64::MAX);
    let want = if at.is_finite() && at > 0.0 { ((at * h.rate as f64).round() as u64).min(length) } else { 0 };
    // the audio packet holding the target (on the decoded timeline, delay included), less the pre-roll
    let preroll = (PREROLL_SECS * h.rate as f64 / n as f64).ceil() as u64 + 1;
    let first = ((want + si.preskip) / n).saturating_sub(preroll);
    let k = first + 2 + h.extra; // its packet index in the stream
    let f = File::open(path).map_err(|e| e.to_string())?;
    let mut o = Ogg::new(f);
    o.serial = Some(h.serial);
    // the last page on which the first packet starting there is at or before packet k
    let (mut done, mut start_at, mut start_done) = (0u64, 0u64, 0u64);
    while let Some(p) = o.page(false) {
        if p.serial != h.serial { continue; }
        if done + (p.flags & 1) as u64 > k { break; }
        start_at = p.at;
        start_done = done;
        done += p.lacing.iter().filter(|&&l| l < 255).count() as u64;
    }
    o.r.seek(SeekFrom::Start(start_at)).map_err(|e| e.to_string())?;
    o.done = start_done;
    while o.next_index() < k && o.packet().is_some() {}
    let decoded_at = o.next_index().saturating_sub(2 + h.extra) * n; // where this decode starts on the decoded timeline
    let skip = (want + si.preskip).saturating_sub(decoded_at);
    let s = Spx { o, dec: speex::Decoder::new(h.mode), rate: h.rate, ch: h.channels, fpp: h.fpp, n: n as usize, skip, left: length - want, pcm: Vec::new(), given: 0 };
    Ok((Box::new(s), want))
}

fn vorbis_comments(p: &[u8], i: &mut Info) {
    let u32at = |at: &mut usize| -> Option<usize> { let v = p.get(*at..*at + 4)?; *at += 4; Some(u32::from_le_bytes(v.try_into().unwrap()) as usize) };
    let mut at = 0usize;
    let Some(vl) = u32at(&mut at) else { return };
    at = at.saturating_add(vl);
    let Some(n) = u32at(&mut at) else { return };
    for _ in 0..n.min(100_000) {
        let Some(l) = u32at(&mut at) else { return };
        let Some(c) = p.get(at..at.saturating_add(l)) else { return };
        at += l;
        let s = String::from_utf8_lossy(c);
        let Some((k, v)) = s.split_once('=') else { continue };
        if k.eq_ignore_ascii_case("METADATA_BLOCK_PICTURE") {
            if i.art.is_none() { i.art = flac_picture(&base64(v)); }
        } else {
            tags::set(i, k, v);
        }
    }
}

fn base64(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut n) = (0u32, 0);
    for c in s.bytes() {
        let v = match c { b'A'..=b'Z' => c - b'A', b'a'..=b'z' => c - b'a' + 26, b'0'..=b'9' => c - b'0' + 52, b'+' => 62, b'/' => 63, _ => continue };
        acc = (acc << 6) | v as u32;
        n += 6;
        if n >= 8 { n -= 8; out.push((acc >> n) as u8); }
    }
    out
}

/// The picture bytes of a FLAC picture block (type, MIME, description, size, colours, then the data).
fn flac_picture(b: &[u8]) -> Option<Vec<u8>> {
    let be = |o: usize| -> Option<usize> { Some(u32::from_be_bytes(b.get(o..o + 4)?.try_into().ok()?) as usize) };
    let mut at: usize = 4;
    at = at.checked_add(4 + be(at)?)?;
    at = at.checked_add(4 + be(at)? + 16)?;
    let len = be(at)?;
    Some(b.get(at + 4..(at + 4).checked_add(len)?)?.to_vec())
}

fn spx_probe(path: &Path) -> Option<Info> {
    let si = spx_scan(path).ok()?;
    let mut i = Info { secs: si.length.unwrap_or(0) as f64 / si.h.rate as f64, ..Default::default() };
    vorbis_comments(&si.comments, &mut i);
    Some(i)
}

// --------------------------------------------------------------- entry ----

fn is_ogg(path: &Path) -> bool {
    let mut m = [0u8; 4];
    File::open(path).map(|mut f| read_up_to(&mut f, &mut m) == 4 && &m == b"OggS").unwrap_or(false)
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    if is_ogg(path) { spx_open(path, at) } else { amr_open(path, at) }
}

pub fn probe(path: &Path) -> Option<Info> {
    if is_ogg(path) { spx_probe(path) } else { amr_probe(path) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(len: usize, seed: &mut u32) -> Vec<u8> {
        (0..len).map(|_| { *seed ^= *seed << 13; *seed ^= *seed >> 17; *seed ^= *seed << 5; *seed as u8 }).collect()
    }

    #[test]
    fn ogg_crc_known() {
        // the CRC of an all-zero page header is 0 (no init / xor-out), of "OggS" a fixed value
        assert_eq!(ogg_crc(&[0u8; 27]), 0);
        assert_ne!(ogg_crc(b"OggS"), 0);
    }

    #[test]
    fn amr_garbage_frames_dont_panic() {
        let mut s = 0x1234_5678u32;
        let mut nb = amrnb::AmrNb::new();
        let mut wb = amrwb::AmrWb::new();
        let (mut o1, mut o2) = ([0f32; 160], [0f32; 320]);
        for i in 0..4000 {
            let mut f = noise(1 + (i % 62), &mut s);
            f[0] &= 0x7C; // a valid header shape, any frame type and quality
            nb.decode(&f, &mut o1);
            wb.decode(&f, &mut o2);
            assert!(o1.iter().chain(o2.iter()).all(|v| v.is_finite()));
        }
        nb.decode(&[], &mut o1);
        wb.decode(&[], &mut o2);
    }

    #[test]
    fn speex_garbage_frames_dont_panic() {
        let mut s = 0x9E37_79B9u32;
        for mode in 0..3 {
            let mut d = speex::Decoder::new(mode);
            let mut buf = [0f32; 1280];
            for i in 0..3000 {
                let p = noise(i % 200, &mut s);
                let mut b = speex::Bits::new(&p);
                for _ in 0..4 {
                    if !matches!(d.decode(&mut b, &mut buf), speex::Frame::Ok) { break; }
                    d.stereo(&mut buf, d.frame_size());
                }
            }
        }
    }

    #[test]
    fn comments_and_picture() {
        let mut c = Vec::new();
        c.extend_from_slice(&3u32.to_le_bytes());
        c.extend_from_slice(b"enc");
        c.extend_from_slice(&2u32.to_le_bytes());
        for t in ["TITLE=Song", "ARTIST=Someone"] { c.extend_from_slice(&(t.len() as u32).to_le_bytes()); c.extend_from_slice(t.as_bytes()); }
        let mut i = Info::default();
        vorbis_comments(&c, &mut i);
        assert_eq!((i.title.as_str(), i.artist.as_str()), ("Song", "Someone"));
        assert_eq!(base64("aGVsbG8="), b"hello");
    }

    /// SPEECH_PROBE=<file>;<file>… prints what probe finds (run with --nocapture)
    #[test]
    fn probe_env() {
        let Ok(v) = std::env::var("SPEECH_PROBE") else { return };
        for p in v.split(';').filter(|p| !p.is_empty()) {
            let i = probe(Path::new(p));
            println!("{p}: {:?} sniff_ogg={}", i.map(|i| (i.secs, i.title, i.artist, i.album)), sniff_ogg(Path::new(p)));
        }
    }
}
