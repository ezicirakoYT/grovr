//! AAC: Grovr's own decoder for MPEG-4 AAC (ISO/IEC 14496-3) — AAC-LC, Main and LTP, HE-AAC (SBR, also signalled
//! implicitly: an LC stream at 22.05 / 24 kHz carrying SBR data plays at 44.1 / 48 kHz) and HE-AAC v2 (parametric
//! stereo); mono to 7.1 in WAV channel order. Containers: raw ADTS (.aac / .adts, with ID3v2 / APEv2 / ID3v1
//! tags) and MP4 / M4A / M4B (the first audio track, its iTunes tags and art). MP4 output is gapless: the edit
//! list (or else iTunSMPB) trims the encoder's priming and padding. Seeking decodes from a frame or more earlier,
//! so the overlap, SBR and PS state is the same as in a decode from the start.
//!
//! xHE-AAC / USAC (object type 42) in MP4 goes to the usac module, which shares the demuxer, the bit reader and
//! SBR.
//!
//! Parts: bits (bit reader, Huffman), config (AudioSpecificConfig, channel layouts), core (the AAC syntax and
//! tools), filterbank (IMDCT, windows), sbr, ps, mp4 (the demuxer), tables (the standard's data) and usac.
use super::{tags, Info, Stream};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

mod bits;
mod config;
mod syntax;
mod filterbank;
mod mp4;
mod ps;
mod sbr;
mod tables;
mod usac;

use config::{Asc, Slot};

pub const EXTS: &[&str] = &["aac", "adts"];

/// Frames handed out per `read` at most.
const CHUNK: usize = 16384;

/// Where the access units are.
struct Unit { at: u64, len: u32, /// raw data blocks inside (ADTS can hold up to 4)
    blocks: u8, /// bytes of ADTS header before the first block, and whether blocks are followed by a CRC
    head: u8, crc: bool }

struct Setup {
    f: File,
    units: Vec<Unit>,
    asc: Asc,
    layout: Vec<Slot>,
    sbr: bool,
    ps: bool,
    rate: u32,
    channels: usize,
    /// output frames per raw data block
    frame_out: u64,
    /// output frames to drop at the start (the encoder's priming)
    delay: u64,
    /// output frames after trimming
    len: u64,
    info: Info,
}

fn skip_id3v2(f: &mut File) -> u64 {
    let mut at = 0u64;
    loop {
        let mut h = [0u8; 10];
        if f.seek(SeekFrom::Start(at)).is_err() || f.read_exact(&mut h).is_err() || &h[0..3] != b"ID3" || h[6..10].iter().any(|&b| b & 0x80 != 0) { return at; }
        let size = h[6..10].iter().fold(0u64, |s, &b| (s << 7) | b as u64);
        at += 10 + size + if h[5] & 0x10 != 0 { 10 } else { 0 };
    }
}

/// An ADTS header at b: (profile, sf index, channel config, frame length, header length, blocks, crc).
fn adts_header(b: &[u8]) -> Option<(u8, u8, u8, usize, usize, u8, bool)> {
    if b.len() < 7 || b[0] != 0xFF || b[1] & 0xF6 != 0xF0 { return None; }
    let crc = b[1] & 1 == 0;
    let profile = b[2] >> 6;
    let sf = (b[2] >> 2) & 15;
    let ch = ((b[2] & 1) << 2) | (b[3] >> 6);
    let len = (((b[3] & 3) as usize) << 11) | ((b[4] as usize) << 3) | (b[5] >> 5) as usize;
    let blocks = (b[6] & 3) + 1;
    let head = if crc { 9 + if blocks > 1 { 2 * (blocks as usize - 1) } else { 0 } } else { 7 };
    if sf > 12 || len < head + 1 { return None; }
    Some((profile, sf, ch, len, head, blocks, crc))
}

/// Walks an ADTS stream: its frames, and the first header's (profile, sf index, channel config).
fn scan_adts(f: &mut File, start: u64) -> Option<(Vec<Unit>, (u8, u8, u8))> {
    let end = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut r = BufReader::with_capacity(1 << 16, &mut *f);
    let mut units = Vec::new();
    let mut at = start;
    let mut first: Option<(u8, u8, u8)> = None;
    let mut resync = 0u64;
    let mut h = [0u8; 9];
    while at + 7 <= end {
        let n = (end - at).min(9) as usize;
        if r.read_exact(&mut h[..n]).is_err() { break; }
        let hdr = adts_header(&h[..n]).filter(|x| first.map_or(true, |p| p.1 == x.1 && p.0 == x.0) && at + x.3 as u64 <= end + 0);
        match hdr {
            Some((profile, sf, ch, len, head, blocks, crc)) => {
                if first.is_none() { first = Some((profile, sf, ch)); }
                units.push(Unit { at, len: len as u32, blocks, head: head as u8, crc });
                if r.seek_relative(len as i64 - n as i64).is_err() { break; }
                at += len as u64;
            }
            None => {
                // lost sync (or junk before the first frame): look for the next sync word, a byte on
                if units.is_empty() && first.is_none() && at - start > 1 << 16 { return None; }
                resync += 1;
                if resync > 1 << 22 { break; }
                if r.seek_relative(1 - n as i64).is_err() { break; }
                at += 1;
            }
        }
    }
    Some((units, first?))
}

fn read_unit(f: &mut File, u: &Unit, buf: &mut Vec<u8>) -> bool {
    if u.len as usize > 1 << 20 { return false; }
    buf.resize(u.len as usize, 0);
    f.seek(SeekFrom::Start(u.at)).is_ok() && f.read_exact(buf).is_ok()
}

/// The AudioSpecificConfig of an MP4 track (synthesised for MPEG-2 AAC object types).
fn track_asc(t: &mp4::Track) -> Option<Vec<u8>> {
    if &t.format != b"mp4a" { return None; }
    match t.oti {
        0x40 if !t.asc.is_empty() => Some(t.asc.clone()),
        0x66..=0x68 => {
            let aot = (t.oti - 0x65) as u32;
            let sfi = config::RATES.iter().position(|&r| r == t.sample_rate).unwrap_or(4) as u32;
            let v = (aot << 11) | (sfi << 7) | ((t.channels.min(7) as u32) << 3);
            Some(vec![(v >> 8) as u8, v as u8])
        }
        _ => None,
    }
}

/// Whether an MP4 file's first audio track is AAC (object types 1, 2, 4, 5, 29) or USAC (42) — this decoder's
/// to play.
#[allow(dead_code)] // the caller routes .m4a / .m4b / .mp4 here with it
pub fn sniff_mp4(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else { return false };
    let Some(m) = mp4::read(&mut f) else { return false };
    let Some(t) = m.track else { return false };
    let Some(asc) = track_asc(&t) else { return false };
    if asc.is_empty() { return false; }
    let mut aot = asc[0] >> 3;
    if aot == 31 && asc.len() > 1 { aot = 32 + (((asc[0] & 7) << 3) | (asc[1] >> 5)); }
    ((matches!(aot, 1 | 2 | 4 | 5 | 29) && config::parse_asc(&asc).is_ok()) || (aot == 42 && usac::sniff_asc(&asc))) && !t.sizes.is_empty()
}

/// Whether a file is MP4 with a USAC (xHE-AAC) track, which the usac module plays.
fn is_usac(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else { return false };
    mp4::read(&mut f).and_then(|m| m.track).and_then(|t| track_asc(&t)).is_some_and(|asc| usac::sniff_asc(&asc))
}

fn setup(path: &Path) -> Result<Setup, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut info = Info::default();
    let (units, asc_bytes, edit, smpb, timescale, movie_ts) = match mp4::read(&mut f) {
        Some(m) => {
            let t = m.track.ok_or("no audio track")?;
            let asc = track_asc(&t).ok_or("not an AAC track")?;
            info = m.info;
            let units = t.offsets.iter().zip(&t.sizes).map(|(&at, &len)| Unit { at, len, blocks: 1, head: 0, crc: false }).collect();
            (units, asc, t.edit, m.smpb, t.timescale, m.movie_timescale)
        }
        None => {
            let start = skip_id3v2(&mut f);
            let (units, (profile, sf, ch)) = scan_adts(&mut f, start).ok_or("not an AAC file")?;
            let v = (((profile + 1) as u32) << 11) | ((sf as u32) << 7) | ((ch as u32) << 3);
            if start > 0 { tags::id3v2_at(path, 0, &mut info); }
            tags::apev2(path, &mut info);
            tags::id3v1(path, &mut info);
            (units, vec![(v >> 8) as u8, v as u8], None, None, 0, 0)
        }
    };
    if units.is_empty() { return Err("no audio frames".into()); }
    let asc = config::parse_asc(&asc_bytes)?;
    // a look at the first frames: implicit SBR / PS, and the elements (for streams that don't say their layout)
    let mut probe = syntax::Decoder::new(asc.clone(), asc.sbr != 0, asc.ps != 0);
    probe.set_layout(Vec::new());
    let mut buf = Vec::new();
    let mut scratch = Vec::new();
    for u in units.iter().take(3) {
        if !read_unit(&mut f, u, &mut buf) { break; }
        let mut pos = u.head as usize;
        for _ in 0..u.blocks {
            if pos >= buf.len() { break; }
            scratch.clear();
            pos += probe.decode(&buf[pos..], &mut scratch) + if u.crc && u.blocks > 1 { 2 } else { 0 };
        }
    }
    let mut layout = if let Some(l) = config::config_layout(asc.chan_config) { l }
        else if let Some(p) = asc.pce.as_ref().or(probe.pce_seen.as_ref()) { config::pce_layout(p) }
        else {
            let mut p = config::Pce::default();
            for &(k, id) in &probe.first_elems {
                match k { config::LFE => p.lfe.push(id), config::CPE => p.front.push((true, id)), _ => p.front.push((false, id)) }
            }
            if p.front.is_empty() && p.lfe.is_empty() { return Err("no audio channels".into()); }
            config::pce_layout(&p)
        };
    // elements the layout names but the stream doesn't carry (two SCEs in a stereo stream, say): the stream's
    // channels take the layout's positions in order
    if !probe.first_elems.is_empty() && layout.iter().any(|s| !probe.first_elems.contains(&(s.kind, s.id))) {
        let pos: Vec<u32> = layout.iter().flat_map(|s| if s.kind == config::CPE { vec![s.pos[0], s.pos[1]] } else { vec![s.pos[0]] }).collect();
        let mut i = 0;
        let mut v = Vec::new();
        for &(k, id) in &probe.first_elems {
            let n = if k == config::CPE { 2 } else { 1 };
            let p = [pos.get(i).copied().unwrap_or(100 + i as u32), pos.get(i + 1).copied().unwrap_or(101 + i as u32)];
            v.push(Slot { kind: k, id, pos: if n == 2 { p } else { [p[0], 0] } });
            i += n;
        }
        layout = v;
    }
    let sbr = asc.sbr == 1 || (asc.sbr == -1 && probe.saw_sbr);
    let mono = layout.len() == 1 && layout[0].kind == config::SCE;
    // mono HE-AAC plays as stereo unless the config rules PS out: its PS data (and the header PS needs) may
    // first come many frames in, and the channel count can't change then (FFmpeg does the same)
    let ps = sbr && mono && asc.ps != 0;
    let n = if asc.short_frame { 960u64 } else { 1024 };
    let downsampled = sbr && asc.sbr == 1 && asc.ext_rate > 0 && asc.ext_rate < 2 * asc.rate;
    let up = sbr && !downsampled;
    let frame_out = if up { 2 * n } else { n };
    let rate = if up { asc.rate * 2 } else { asc.rate };
    let mut channels = layout.iter().map(|s| if s.kind == config::CPE { 2 } else { 1 }).sum::<usize>();
    if ps { channels = 2; }
    let blocks: u64 = units.iter().map(|u| u.blocks as u64).sum();
    let total = blocks * frame_out;
    let scale = |v: u64, from: u32| if from == 0 { v } else { ((v as u128 * rate as u128 + from as u128 / 2) / from as u128) as u64 };
    let (delay, len) = match (edit, smpb) {
        (Some((mt, dur)), _) if mt >= 0 => {
            let d = scale(mt as u64, timescale);
            let l = if dur > 0 && movie_ts > 0 { scale(dur, movie_ts) } else { total.saturating_sub(d) };
            (d, l)
        }
        (_, Some((pri, pad, orig))) => {
            let l = if orig > 0 { orig } else { total.saturating_sub(pri + pad) };
            (pri, l)
        }
        // libfaac's ADTS streams start with a frame of priming (FFmpeg drops it too)
        _ if probe.libfaac => (1024, total),
        _ => (0, total),
    };
    let delay = delay.min(total);
    let len = len.min(total - delay);
    info.secs = len as f64 / rate as f64;
    Ok(Setup { f, units, asc, layout, sbr, ps, rate, channels, frame_out, delay, len, info })
}

struct Aac {
    f: File,
    units: Vec<Unit>,
    dec: syntax::Decoder,
    rate: u32,
    ch: usize,
    next: usize,
    buf: Vec<u8>,
    pcm: Vec<f32>,
    pos: usize,
    have: usize,
    /// output frames still to drop (pre-roll and priming)
    skip: u64,
    /// output frames still to hand out
    left: u64,
}

impl Aac {
    /// Decodes the next unit into pcm; false at the end.
    fn unit(&mut self) -> bool {
        let Some(u) = self.units.get(self.next) else { return false };
        self.next += 1;
        self.pcm.clear();
        if !read_unit(&mut self.f, u, &mut self.buf) {
            // a unit past the end of a truncated file: stop here
            return false;
        }
        let mut pos = u.head as usize;
        for _ in 0..u.blocks {
            if pos >= self.buf.len() {
                let n = self.dec.frame_len() * self.ch;
                self.pcm.resize(self.pcm.len() + n, 0.0);
                self.dec.frame_index += 1;
                continue;
            }
            pos += self.dec.decode(&self.buf[pos..], &mut self.pcm) + if u.crc && u.blocks > 1 { 2 } else { 0 };
        }
        self.pos = 0;
        self.have = self.pcm.len() / self.ch;
        true
    }
}

impl Stream for Aac {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.ch as u16 }
    fn bits(&self) -> u16 { 0 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        loop {
            if self.left == 0 { return false; }
            if self.pos >= self.have {
                if !self.unit() { self.left = 0; return false; }
                continue;
            }
            let avail = (self.have - self.pos) as u64;
            if self.skip > 0 {
                let d = self.skip.min(avail);
                self.skip -= d;
                self.pos += d as usize;
                continue;
            }
            let n = avail.min(CHUNK as u64).min(self.left) as usize;
            out.extend_from_slice(&self.pcm[self.pos * self.ch..(self.pos + n) * self.ch]);
            self.pos += n;
            self.left -= n as u64;
            return true;
        }
    }
}

/// Frames of decoding before the one wanted after a seek, so the output matches a decode from the start: the
/// overlap needs one; SBR envelopes are coded relative to the frame before (chains of them) and its filterbanks
/// have memory; PS adds a decorrelator with long tails; Main-profile prediction adapts slowly unless the encoder
/// resets it; LTP predicts from the last two frames' output.
fn preroll(s: &Setup) -> u64 {
    match (s.asc.aot, s.sbr, s.ps) {
        (1, _, _) => 256,
        (_, _, true) => 32,
        (4, _, _) => 32,
        (_, true, _) => 8,
        _ => 1,
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let s = match setup(path) { Ok(s) => s, Err(e) => return if is_usac(path) { usac::open(path, at) } else { Err(e) } };
    let want = if at.is_finite() && at > 0.0 { ((at * s.rate as f64).round() as u64).min(s.len) } else { 0 };
    let abs = want + s.delay;
    // the unit holding output frame `abs` (and the raw data blocks before it), then the one to start decoding at
    let mut unit = s.units.len();
    let mut blocks_before = 0u64;
    for (i, u) in s.units.iter().enumerate() {
        if (blocks_before + u.blocks as u64) * s.frame_out > abs { unit = i; break; }
        blocks_before += u.blocks as u64;
    }
    let pre = preroll(&s);
    let mut start = unit;
    let mut back = 0u64;
    while start > 0 && back < pre { start -= 1; back += s.units[start].blocks as u64; }
    let start_blocks = blocks_before - back.min(blocks_before);
    let first_frame = start_blocks * s.frame_out;
    let mut dec = syntax::Decoder::new(s.asc.clone(), s.sbr, s.ps);
    let ch = dec.set_layout(s.layout.clone());
    if ch != s.channels { return Err("AAC channel layout mismatch".into()); }
    let mut a = Aac { f: s.f, units: s.units, dec, rate: s.rate, ch, next: start, buf: Vec::new(), pcm: Vec::new(), pos: 0, have: 0, skip: abs - first_frame, left: s.len - want };
    if start > 0 && s.sbr {
        // SBR and PS headers may come only every few frames: decode the nearest frames before the pre-roll
        // that carry them, so the decoder knows the stream's set-up when the pre-roll starts
        let mut scan = syntax::Decoder::new(s.asc.clone(), true, s.ps);
        scan.set_layout(Vec::new());
        let mut want_ps = s.ps;
        let mut want_sbr = true;
        let mut todo = Vec::new();
        let mut buf = Vec::new();
        let mut scratch = Vec::new();
        // nearest first, going back; then (a stream that sends them once, at its start) from the start on
        let order: Vec<usize> = (start.saturating_sub(64)..start).rev().chain(0..start.saturating_sub(64).min(64)).collect();
        for k in order {
            if !(want_sbr || want_ps) { break; }
            let before = scan.headers();
            if !read_unit(&mut a.f, &a.units[k], &mut buf) { continue; }
            scratch.clear();
            let h = a.units[k].head as usize;
            if h < buf.len() { scan.decode(&buf[h..], &mut scratch); }
            let after = scan.headers();
            let (got_sbr, got_ps) = (after.0 > before.0, after.1 > before.1);
            if (got_sbr && want_sbr) || (got_ps && want_ps) { todo.push(k); }
            if got_sbr { want_sbr = false; }
            if got_ps { want_ps = false; }
        }
        todo.sort_unstable();
        for &k in &todo {
            a.next = k;
            a.unit();
        }
        a.next = start;
        a.pos = 0;
        a.have = 0;
    }
    // PNS noise and SBR's noise phase follow the frame's place in the stream
    a.dec.jump(start_blocks);
    Ok((Box::new(a), want))
}

pub fn probe(path: &Path) -> Option<Info> {
    match setup(path) { Ok(s) => Some(s.info), Err(_) => if is_usac(path) { usac::probe(path) } else { None } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_shapes() {
        for (i, t) in tables::SWB_1024.iter().enumerate() { assert!(t.len() >= 41 && t.len() <= 52, "{i}"); }
        assert_eq!(tables::SWB_1024[4].len() - 1, 49);
        assert_eq!(tables::SWB_128[4].len() - 1, 14);
    }

    #[test]
    fn garbage_frames_dont_panic() {
        let mut x = 0x1234_5678u32;
        // LC stereo, and with 960-sample frames; plain, and with SBR
        for (asc, sbr) in [([0x12u8, 0x10], false), ([0x12, 0x10], true), ([0x12, 0x14], false), ([0x12, 0x14], true)] {
            let asc = config::parse_asc(&asc).unwrap();
            let mut d = syntax::Decoder::new(asc.clone(), sbr, false);
            d.set_layout(config::config_layout(2).unwrap());
            for len in [0usize, 1, 7, 64, 300, 1000, 6000] {
                for _ in 0..20 {
                    let b: Vec<u8> = (0..len).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect();
                    let mut out = Vec::new();
                    d.decode(&b, &mut out);
                    assert_eq!(out.len(), d.frame_len() * 2);
                }
            }
        }
        // mono with PS
        let asc = config::parse_asc(&[0x13, 0x88, 0x56, 0xE5, 0xA5, 0x48, 0x80]).unwrap();
        let mut d = syntax::Decoder::new(asc, true, true);
        assert_eq!(d.set_layout(config::config_layout(1).unwrap()), 2);
        for len in [3usize, 50, 400, 2000] {
            for _ in 0..30 {
                let b: Vec<u8> = (0..len).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect();
                let mut out = Vec::new();
                d.decode(&b, &mut out);
            }
        }
    }

    /// AAC_PROBE=<file>;<file>… prints what probe finds (run with --nocapture)
    #[test]
    fn probe_env() {
        let Ok(v) = std::env::var("AAC_PROBE") else { return };
        for p in v.split(';').filter(|p| !p.is_empty()) {
            let t = std::time::Instant::now();
            let i = probe(Path::new(p));
            println!("{p}: sniff={} {:?} ({:.1} ms)", sniff_mp4(Path::new(p)), i.map(|i| (i.secs, i.title, i.artist, i.album, i.album_artist, i.year, i.track, i.disc, i.art.map(|a| a.len()), i.rg_track_gain, i.rg_track_peak, i.rg_album_gain)), t.elapsed().as_secs_f64() * 1e3);
        }
    }
}
