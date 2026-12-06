//! Dolby Digital (AC-3, ATSC A/52) and Dolby Digital Plus (E-AC-3, A/52 Annex E) raw streams: .ac3, .ec3, .eac3,
//! in either byte order. Every bit rate and sample rate (also the half / quarter rate AC-3 of bsid 9 and 10), all
//! channel modes from 1+1 to 3/2 with LFE, coupling, rematrixing, every exponent strategy, delta bit allocation,
//! dither, block switching; for E-AC-3 also 1/2/3-block frames, spectral extension, adaptive hybrid transform
//! (vector and gain-adaptive quantisation) and a dependent substream adding channels up to 7.1 (Blu-ray style
//! AC-3 core + E-AC-3 extension too). Not decoded, as in FFmpeg: enhanced coupling and E-AC-3's reduced sample
//! rates (such frames play as silence), transient pre-noise processing (ignored), independent substreams other
//! than the first (skipped).
//!
//! Output follows FFmpeg's decoder so the two compare: all channels in WAV / FFmpeg order, no downmix; the
//! dynamic range words apply in full (FFmpeg's default drc_scale 1, heavy compression off, no dialogue
//! normalisation); zero-bit mantissas are dithered with FFmpeg's generator seeded from each packet's bytes, i.e.
//! FFmpeg's `-cons_noisegen 1`, which makes every packet decode the same wherever playback started (FFmpeg's
//! default instead runs one generator through the whole file, so its noise differs, at the dither level).
//! A stream has no tags; its length is exact (the frames are indexed: blocks × 256 samples each).
mod dec;
mod tables;

use super::{Info, Stream};
use dec::{Bits, Dec, FT_DEPENDENT};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const EXTS: &[&str] = &["ac3", "ec3", "eac3"];

// speakers, as FFmpeg's channel bits (whose order is the WAV order)
const FL: u8 = 0;
const FR: u8 = 1;
const FC: u8 = 2;
const LFE: u8 = 3;
const BL: u8 = 4;
const BR: u8 = 5;
const FLC: u8 = 6;
const FRC: u8 = 7;
const BC: u8 = 8;
const SL: u8 = 9;
const SR: u8 = 10;
const TC: u8 = 11;
const TFL: u8 = 12;
const TFC: u8 = 13;
const TFR: u8 = 14;
const TBL: u8 = 15;
const TBR: u8 = 17;
const WL: u8 = 31;
const WR: u8 = 32;
const SDL: u8 = 33;
const SDR: u8 = 34;
const LFE2: u8 = 35;

/// The speakers of a frame's coded channels, in bitstream order.
fn acmod_speakers(acmod: u8, lfe: bool) -> Vec<u8> {
    let mut v: Vec<u8> = match acmod {
        0 | 2 => vec![FL, FR],
        1 => vec![FC],
        3 => vec![FL, FC, FR],
        4 => vec![FL, FR, BC],
        5 => vec![FL, FC, FR, BC],
        6 => vec![FL, FR, SL, SR],
        _ => vec![FL, FC, FR, SL, SR],
    };
    if lfe { v.push(LFE); }
    v
}

/// The speakers a dependent substream's channels go to: by its channel map (bit 15 first: L, C, R, Ls, Rs,
/// Lc/Rc, Lrs/Rrs, Cs, Ts, Lsd/Rsd, Lw/Rw, Vhl/Vhr, Vhc, Lts/Rts, LFE2, LFE), else by its own channel mode.
fn dependent_speakers(acmod: u8, lfe: bool, map: u16, n: usize) -> Vec<u8> {
    if map == 0 { return acmod_speakers(acmod, lfe); }
    const LOC: [&[u8]; 16] = [&[FL], &[FC], &[FR], &[SL], &[SR], &[FLC, FRC], &[BL, BR], &[BC], &[TC], &[SDL, SDR], &[WL, WR], &[TFL, TFR], &[TFC], &[TBL, TBR], &[LFE2], &[LFE]];
    let mut v = Vec::new();
    for (i, l) in LOC.iter().enumerate() {
        if map & (1 << (15 - i)) != 0 { v.extend_from_slice(l); }
    }
    v.truncate(n);
    v
}

// ---------- framing

/// The first bytes of a frame, enough for its size and kind.
#[derive(Clone, Copy, Debug)]
struct Sync { size: usize, start: bool, blocks: usize }

/// Frame information from the first 8 bytes (big-endian form).
fn sync_info(h: &[u8]) -> Option<Sync> {
    if h.len() < 8 || h[0] != 0x0B || h[1] != 0x77 { return None; }
    let bsid = h[5] >> 3;
    if bsid <= 10 {
        let fscod = (h[4] >> 6) as usize;
        let code = (h[4] & 0x3f) as usize;
        if fscod == 3 || code > 37 { return None; }
        return Some(Sync { size: dec::ac3_frame_words(code, fscod) * 2, start: true, blocks: 6 });
    }
    if bsid > 16 { return None; }
    let ft = h[2] >> 6;
    let sub = (h[2] >> 3) & 7;
    let size = ((((h[2] & 7) as usize) << 8 | h[3] as usize) + 1) * 2;
    if ft == 3 || size < 7 { return None; }
    let fscod = h[4] >> 6;
    let blocks = if fscod == 3 {
        if (h[4] >> 4) & 3 == 3 { return None; }
        6
    } else {
        [1, 2, 3, 6][((h[4] >> 4) & 3) as usize]
    };
    Some(Sync { size, start: ft != 1 && sub == 0, blocks })
}

/// One packet: an independent frame (AC-3, or E-AC-3 substream 0) with what follows it up to the next one (its
/// dependent frame, other substreams, stray bytes), as FFmpeg's parser cuts the stream.
#[derive(Clone, Copy)]
struct Packet { off: u64, len: u32, blocks: u8 }

struct Index {
    swapped: bool,
    packets: Vec<Packet>,
    /// the first sample of each packet
    starts: Vec<u64>,
    total: u64,
}

/// A sliding window over the file for the scan.
struct Win<'a> { r: std::io::BufReader<&'a mut std::fs::File>, win: Vec<u8>, at: u64, len: u64, swapped: bool }

impl Win<'_> {
    /// Makes [at, at + need) available.
    fn fill(&mut self, at: u64, need: usize) -> bool {
        if at >= self.at && at + need as u64 <= self.at + self.win.len() as u64 { return true; }
        let n = (need.max(1 << 20) as u64).min(self.len.saturating_sub(at)) as usize;
        if n < need { return false; }
        self.win.resize(n, 0);
        if self.r.seek(SeekFrom::Start(at)).is_err() || self.r.read_exact(&mut self.win).is_err() { self.win.clear(); return false; }
        self.at = at;
        true
    }
    /// The frame information at `at` (None: no frame starts there, or the file ends first).
    fn sync(&mut self, at: u64) -> Option<Sync> {
        if !self.fill(at, 8) { return None; }
        let o = (at - self.at) as usize;
        let mut h = [0u8; 8];
        h.copy_from_slice(&self.win[o..o + 8]);
        if self.swapped { for k in 0..4 { h.swap(2 * k, 2 * k + 1); } }
        sync_info(&h)
    }
    /// A frame start: a valid header followed by another one (or by the end of the file).
    fn confirmed(&mut self, at: u64) -> Option<Sync> {
        let s = self.sync(at)?;
        let next = at + s.size as u64;
        if next > self.len { return None; }
        if next + 8 > self.len { return Some(s); }
        self.sync(next).map(|_| s)
    }
}

fn index_file(f: &mut std::fs::File, len: u64) -> Result<Index, String> {
    let mut w = Win { r: std::io::BufReader::with_capacity(1 << 16, f), win: Vec::new(), at: 0, len, swapped: false };
    // the first frame (within the first MiB), and the byte order
    let mut pos = 0u64;
    let limit = len.min(1 << 20);
    let mut found = false;
    while pos + 8 <= limit {
        if !w.fill(pos, 8) { break; }
        let o = (pos - w.at) as usize;
        let (a, b) = (w.win[o], w.win[o + 1]);
        if (a, b) == (0x0B, 0x77) || (a, b) == (0x77, 0x0B) {
            w.swapped = a == 0x77;
            if let Some(s) = w.confirmed(pos) { if s.start { found = true; break; } }
        }
        pos += 1;
    }
    if !found { return Err("no AC-3 frame found".into()); }
    let mut packets: Vec<Packet> = Vec::new();
    let mut tail_end = len;
    loop {
        if pos + 8 > len { break; }
        match w.sync(pos) {
            Some(s) if pos + s.size as u64 <= len => {
                if s.start {
                    if let Some(p) = packets.last_mut() { p.len = (pos - p.off).min(u32::MAX as u64) as u32; }
                    packets.push(Packet { off: pos, len: 0, blocks: s.blocks as u8 });
                }
                pos += s.size as u64;
            }
            Some(s) => {
                // a cut last frame: it still counts (it plays as silence), as FFmpeg conceals it
                if s.start {
                    if let Some(p) = packets.last_mut() { p.len = (pos - p.off).min(u32::MAX as u64) as u32; }
                    packets.push(Packet { off: pos, len: 0, blocks: s.blocks as u8 });
                } else {
                    tail_end = pos;
                }
                break;
            }
            None => {
                // lost sync: the next confirmed frame start
                let mut p = pos + 1;
                let mut next = None;
                while p + 8 <= len {
                    if !w.fill(p, 8) { break; }
                    let o = (p - w.at) as usize;
                    let (a, b) = if w.swapped { (w.win[o + 1], w.win[o]) } else { (w.win[o], w.win[o + 1]) };
                    if (a, b) == (0x0B, 0x77) && w.confirmed(p).is_some() { next = Some(p); break; }
                    p += 1;
                }
                match next { Some(p) => pos = p, None => break }
            }
        }
    }
    if let Some(p) = packets.last_mut() { p.len = (tail_end.max(p.off) - p.off).min(u32::MAX as u64) as u32; }
    if packets.is_empty() { return Err("no complete AC-3 frame".into()); }
    let mut starts = Vec::with_capacity(packets.len());
    let mut total = 0u64;
    for p in &packets { starts.push(total); total += p.blocks as u64 * 256; }
    Ok(Index { swapped: w.swapped, packets, starts, total })
}

/// Recently indexed files (a seek reopens the file; the index of a long stream takes a full read to build).
fn cached_index(path: &Path, f: &mut std::fs::File) -> Result<Arc<Index>, String> {
    static CACHE: Mutex<Vec<(PathBuf, u64, Option<std::time::SystemTime>, Arc<Index>)>> = Mutex::new(Vec::new());
    let meta = f.metadata().map_err(|e| e.to_string())?;
    let (len, mtime) = (meta.len(), meta.modified().ok());
    if let Ok(c) = CACHE.lock() {
        if let Some(e) = c.iter().find(|e| e.0 == path && e.1 == len && e.2 == mtime) { return Ok(e.3.clone()); }
    }
    let ix = Arc::new(index_file(f, len)?);
    if let Ok(mut c) = CACHE.lock() {
        c.retain(|e| e.0 != path);
        if c.len() >= 4 { c.remove(0); }
        c.push((path.to_path_buf(), len, mtime, ix.clone()));
    }
    Ok(ix)
}

// ---------- the stream

/// Packets decoded (and dropped) before a seek target: the overlap needs the previous one.
const PREROLL: usize = 2;

pub struct Ac3 {
    file: std::io::BufReader<std::fs::File>,
    file_pos: u64,
    ix: Arc<Index>,
    dec: Box<Dec>,
    rate: u32,
    /// the output speakers, in order
    layout: Vec<u8>,
    buf: Vec<u8>,
    next: usize,
    skip: u64,
    left: u64,
    /// per output channel, the decoder slot of the last packet (or none: silence)
    route: Vec<Option<usize>>,
}

impl Ac3 {
    fn load(&mut self, i: usize) -> bool {
        let p = self.ix.packets[i];
        if self.file_pos != p.off && self.file.seek(SeekFrom::Start(p.off)).is_err() { self.file_pos = u64::MAX; return false; }
        self.buf.resize(p.len as usize, 0);
        if self.file.read_exact(&mut self.buf).is_err() { self.file_pos = u64::MAX; return false; }
        self.file_pos = p.off + p.len as u64;
        if self.ix.swapped { for c in self.buf.chunks_exact_mut(2) { c.swap(0, 1); } }
        true
    }

    /// Decodes packet i into the decoder's planes; the speakers of its slots (indexed by slot), or None.
    fn decode(&mut self, i: usize) -> Option<Vec<(usize, u8)>> {
        if !self.load(i) { return None; }
        let buf = std::mem::take(&mut self.buf);
        let r = self.decode_buf(&buf);
        self.buf = buf;
        r
    }

    fn decode_buf(&mut self, buf: &[u8]) -> Option<Vec<(usize, u8)>> {
        let d = &mut self.dec;
        d.lfg.seed(&buf[..buf.len().min(32768)]);
        d.frame(buf, 0).ok()?;
        let mut slots: Vec<(usize, u8)> = acmod_speakers(d.acmod, d.lfe_on).into_iter().enumerate().collect();
        let (fs, blocks, rate) = (d.frame_size, d.num_blocks, d.sample_rate);
        if buf.len() > fs + 16 {
            if let Ok(h) = dec::parse_header(&mut Bits::new(&buf[fs..])) {
                if h.frame_type == FT_DEPENDENT && h.num_blocks == blocks && h.sample_rate == rate && d.frame(&buf[fs..], 7).is_ok() {
                    let spk = dependent_speakers(d.acmod, d.lfe_on, d.channel_map, d.channels);
                    for (k, s) in spk.into_iter().enumerate() {
                        slots.retain(|e| e.1 != s);
                        slots.push((7 + k, s));
                    }
                }
            }
            let d = &mut self.dec;
            // the context's header fields describe the independent frame again for the caller
            d.num_blocks = blocks;
            d.sample_rate = rate;
        }
        Some(slots)
    }

    fn seek_to(&mut self, frame: u64) {
        let ix = &self.ix;
        let i = match ix.starts.binary_search(&frame) { Ok(i) => i, Err(i) => i.saturating_sub(1) }.min(ix.packets.len() - 1);
        let first = i.saturating_sub(PREROLL);
        self.dec.reset();
        self.next = first;
        self.skip = frame - ix.starts[first];
    }
}

struct Opened { s: Ac3, total: u64 }

fn open_stream(path: &Path) -> Result<Opened, String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let ix = cached_index(path, &mut f)?;
    let mut s = Ac3 {
        file: std::io::BufReader::with_capacity(1 << 16, f), file_pos: u64::MAX, ix, dec: Dec::new(), rate: 0,
        layout: Vec::new(), buf: Vec::new(), next: 0, skip: 0, left: u64::MAX, route: Vec::new(),
    };
    // the first packet that decodes says what the stream is
    let mut found = None;
    for i in 0..s.ix.packets.len().min(64) {
        if let Some(slots) = s.decode(i) { found = Some(slots); break; }
    }
    let slots = found.ok_or("no decodable AC-3 frame")?;
    s.rate = s.dec.sample_rate;
    let mut layout: Vec<u8> = slots.iter().map(|e| e.1).collect();
    layout.sort_unstable();
    layout.dedup();
    if layout.is_empty() || s.rate == 0 { return Err("unsupported AC-3 stream".into()); }
    s.layout = layout;
    s.dec = Dec::new();
    let total = s.ix.total;
    Ok(Opened { s, total })
}

impl Stream for Ac3 {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.layout.len() as u16 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        let ch = self.layout.len();
        loop {
            if self.left == 0 || self.next >= self.ix.packets.len() { return false; }
            let i = self.next;
            self.next += 1;
            let n = self.ix.packets[i].blocks as usize * 256;
            let slots = self.decode(i).filter(|_| self.dec.sample_rate == self.rate && self.dec.num_blocks * 256 == n);
            let drop = self.skip.min(n as u64) as usize;
            self.skip -= drop as u64;
            let give = ((n - drop) as u64).min(self.left) as usize;
            if give == 0 { continue; }
            self.left -= give as u64;
            let base = out.len();
            out.resize(base + give * ch, 0.0);
            // a damaged packet plays as silence, keeping the timing
            let Some(slots) = slots else { return true };
            self.route.clear();
            for &spk in &self.layout { self.route.push(slots.iter().find(|e| e.1 == spk).map(|e| e.0)); }
            for (c, r) in self.route.iter().enumerate() {
                let Some(slot) = *r else { continue };
                let p = &self.dec.out[slot];
                for k in 0..give { out[base + k * ch + c] = p[drop + k]; }
            }
            return true;
        }
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let Opened { mut s, total } = open_stream(path)?;
    let want = ((at.max(0.0) * s.rate as f64).round() as u64).min(total);
    s.seek_to(want);
    s.left = total - want;
    Ok((Box::new(s), want))
}

pub fn probe(path: &Path) -> Option<Info> {
    let o = open_stream(path).ok()?;
    Some(Info { secs: o.total as f64 / o.s.rate as f64, ..Default::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(p: &Path, at: f64) -> (Vec<f32>, u64, usize) {
        let (mut s, landed) = open(p, at).unwrap();
        let ch = s.channels() as usize;
        let mut v = Vec::new();
        while s.read(&mut v) {}
        (v, landed, ch)
    }

    /// AC3_SEEK=<file;file...>: a seek lands on the same samples as the full decode, bit for bit.
    #[test]
    #[ignore]
    fn seeks_match_full_decode() {
        let Ok(v) = std::env::var("AC3_SEEK") else { return };
        for p in v.split(';') {
            let p = Path::new(p);
            let (full, _, ch) = decode_all(p, 0.0);
            let rate = open(p, 0.0).unwrap().0.rate() as f64;
            let secs = full.len() as f64 / ch as f64 / rate;
            for frac in [0.0, 0.013, 0.37, 0.5, 0.81, 0.999] {
                let at = secs * frac;
                let (part, landed, _) = decode_all(p, at);
                assert_eq!(landed, ((at * rate).round() as u64).min((full.len() / ch) as u64));
                let o = landed as usize * ch;
                assert_eq!(part.len(), full.len() - o, "{} @ {at}", p.display());
                let diff = part.iter().zip(&full[o..]).filter(|(a, b)| a.to_bits() != b.to_bits()).count();
                println!("{} @ {at:.3}s: landed {landed}, {} samples, {diff} differ", p.display(), part.len());
                assert_eq!(diff, 0);
            }
        }
    }

    /// AC3_PARITY=<file>=<ffmpeg -cons_noisegen 1 f32le output>;...: the full decode against FFmpeg's, with FFmpeg's
    /// one-off overlap disturbance reproduced (see Dec::ffmpeg_upmix_quirk). Prints length, max difference, SNR.
    #[test]
    #[ignore]
    fn ffmpeg_parity() {
        let Ok(v) = std::env::var("AC3_PARITY") else { return };
        for pair in v.split(';') {
            let (p, r) = pair.rsplit_once('=').unwrap();
            let Opened { mut s, total } = open_stream(Path::new(p)).unwrap();
            s.dec.ffmpeg_upmix_quirk = true;
            s.seek_to(0);
            s.left = total;
            let ch = s.channels() as usize;
            let mut ours = Vec::new();
            while s.read(&mut ours) {}
            let refr: Vec<f32> = std::fs::read(r).unwrap().chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect();
            let n = ours.len().min(refr.len());
            let (mut sig, mut err, mut max) = (0f64, 0f64, 0f64);
            for i in 0..n {
                let d = ours[i] as f64 - refr[i] as f64;
                sig += refr[i] as f64 * refr[i] as f64;
                err += d * d;
                max = max.max(d.abs());
            }
            let snr = if err > 0.0 { 10.0 * (sig / err).log10() } else { f64::INFINITY };
            println!("PARITY {} | frames ours {} ffmpeg {} | max diff {max:.3e} | SNR {snr:.1} dB", Path::new(p).file_name().unwrap().to_string_lossy(), ours.len() / ch, refr.len() / ch);
        }
    }

    /// AC3_PROBE=<file;...>: the probed length against the decoded one, and the time a probe and a seek take.
    #[test]
    #[ignore]
    fn probe_lengths() {
        let Ok(v) = std::env::var("AC3_PROBE") else { return };
        for p in v.split(';') {
            let p = Path::new(p);
            let t = std::time::Instant::now();
            let i = probe(p).unwrap();
            let tp = t.elapsed().as_secs_f64();
            let (mut s, _) = open(p, 0.0).unwrap();
            let (rate, ch) = (s.rate() as f64, s.channels() as usize);
            let mut n = 0usize;
            let mut b = Vec::new();
            while { b.clear(); s.read(&mut b) } { n += b.len() / ch; }
            let t = std::time::Instant::now();
            let (mut s2, at) = open(p, i.secs * 0.6).unwrap();
            b.clear();
            s2.read(&mut b);
            let ts = t.elapsed().as_secs_f64();
            println!("PROBE {} | {:.6} s = {} frames, decoded {n} {} | probe {:.1} ms, seek to {at} + first read {:.1} ms",
                p.file_name().unwrap().to_string_lossy(), i.secs, (i.secs * rate).round(), if (i.secs * rate).round() as usize == n { "OK" } else { "MISMATCH" }, tp * 1e3, ts * 1e3);
        }
    }

    /// AC3_BENCH=<file>: decode speed.
    #[test]
    #[ignore]
    fn bench() {
        let Ok(p) = std::env::var("AC3_BENCH") else { return };
        let t = std::time::Instant::now();
        let (mut s, _) = open(Path::new(&p), 0.0).unwrap();
        let t_open = t.elapsed().as_secs_f64();
        let mut v = Vec::new();
        let mut n = 0usize;
        while { v.clear(); s.read(&mut v) } { n += v.len(); }
        let el = t.elapsed().as_secs_f64();
        let secs = n as f64 / s.channels() as f64 / s.rate() as f64;
        println!("{p}: {secs:.1} s audio, open {t_open:.3} s, total {el:.3} s, {:.0}x realtime", secs / el);
    }

    /// AC3_ROBUST=<file;...>: cut and damaged copies decode to the end without a panic.
    #[test]
    #[ignore]
    fn damaged_copies() {
        let Ok(v) = std::env::var("AC3_ROBUST") else { return };
        let dir = std::env::temp_dir().join(format!("ac3_robust_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for p in v.split(';') {
            let data = std::fs::read(p).unwrap();
            let ext = Path::new(p).extension().unwrap().to_str().unwrap().to_string();
            let mut seed = 0x1234_5678u32;
            let mut rnd = || { seed ^= seed << 13; seed ^= seed >> 17; seed ^= seed << 5; seed };
            for k in 0..24 {
                let mut d = data.clone();
                match k % 4 {
                    0 => d.truncate(rnd() as usize % d.len().max(1)),
                    1 => { for _ in 0..50 { let i = rnd() as usize % d.len(); d[i] ^= (rnd() & 0xff) as u8; } }
                    2 => { let i = rnd() as usize % d.len(); let n = (rnd() as usize % 4000).min(d.len() - i); for b in &mut d[i..i + n] { *b = rnd() as u8; } }
                    _ => { for _ in 0..2000 { let i = rnd() as usize % d.len(); d[i] = rnd() as u8; } }
                }
                let f = dir.join(format!("c{k}.{ext}"));
                std::fs::write(&f, &d).unwrap();
                let t = std::time::Instant::now();
                let info = probe(&f);
                let n = match open(&f, 0.0) {
                    Ok((mut s, _)) => { let mut v = Vec::new(); let mut n = 0; while { v.clear(); s.read(&mut v) } { n += v.len(); assert!(v.iter().all(|x| x.is_finite())); } n }
                    Err(_) => 0,
                };
                if let Some(i) = &info { let _ = open(&f, i.secs * 0.5); }
                println!("{p} copy {k}: probe {:?} s, {n} samples, {:.0} ms", info.map(|i| i.secs), t.elapsed().as_secs_f64() * 1e3);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
