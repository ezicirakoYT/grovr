//! RF64 / BW64 (EBU Tech 3306 and ITU-R BS.2088: a WAV whose ds64 chunk carries the 64-bit sizes, for files over
//! 4 GB) and Sony Wave64 (.w64: GUID chunk ids, 64-bit sizes that include the 24-byte header, 8-byte alignment).
//! Integer PCM 8/16/24/32-bit and float 32/64-bit, plain or WAVE_FORMAT_EXTENSIBLE, any channel count, in the
//! file's channel order. Tags from LIST/INFO (and Wave64's summary list) and an 'id3 ' chunk.
//! A plain RIFF WAVE opens too (same chunks), though `sniff` only claims RF64, BW64 and Wave64.
use super::{tags, Info, Stream};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub const EXTS: &[&str] = &["w64", "rf64"];

// Wave64's GUIDs as stored (little-endian fields): the four-character code, then one of two tails
const TAIL_A: [u8; 12] = [0xF3, 0xAC, 0xD3, 0x11, 0x8C, 0xD1, 0x00, 0xC0, 0x4F, 0x8E, 0xDB, 0x8A];
const TAIL_RIFF: [u8; 12] = [0x2E, 0x91, 0xCF, 0x11, 0xA5, 0xD6, 0x28, 0xDB, 0x04, 0xC1, 0x00, 0x00];
const TAIL_LIST: [u8; 12] = [0x2F, 0x91, 0xCF, 0x11, 0xA5, 0xD6, 0x28, 0xDB, 0x04, 0xC1, 0x00, 0x00];
const SUMMARY_LIST: [u8; 16] = [0xBC, 0x94, 0x5F, 0x92, 0x5A, 0x52, 0xD2, 0x11, 0x86, 0xDC, 0x00, 0xC0, 0x4F, 0x8E, 0xDB, 0x8A];

fn guid_is(g: &[u8], cc: &[u8; 4], tail: &[u8; 12]) -> bool { &g[..4] == cc && &g[4..16] == tail }

/// Whether a file is RF64, BW64 or Wave64 by its contents (whatever its extension).
#[allow(dead_code)] // for the caller that routes .wav files here
pub fn sniff(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else { return false };
    let mut h = [0u8; 40];
    if f.read_exact(&mut h).is_err() { return false; }
    ((&h[..4] == b"RF64" || &h[..4] == b"BW64") && &h[8..12] == b"WAVE")
        || (guid_is(&h[..16], b"riff", &TAIL_RIFF) && guid_is(&h[24..40], b"wave", &TAIL_A))
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind { U8, I16, I24, I32, F32, F64 }
impl Kind {
    fn bytes(self) -> usize { match self { Kind::U8 => 1, Kind::I16 => 2, Kind::I24 => 3, Kind::I32 | Kind::F32 => 4, Kind::F64 => 8 } }
}

/// What the chunk walk found: the format, where the samples are, and (when asked for) the tags' places.
struct Layout { rate: u32, ch: u16, kind: Kind, data: u64, frames: u64, id3: Vec<u64>, info: Vec<([u8; 4], String)> }

fn u16at(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn u32at(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
fn u64at(b: &[u8], o: usize) -> u64 { u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) }

/// Up to `max` bytes at `off` (fewer at the end of the file).
fn read_at(f: &mut File, off: u64, max: u64) -> Option<Vec<u8>> {
    f.seek(SeekFrom::Start(off)).ok()?;
    let mut b = Vec::new();
    f.take(max).read_to_end(&mut b).ok()?;
    Some(b)
}

/// WAVEFORMATEX / WAVEFORMATEXTENSIBLE → (rate, channels, sample kind).
fn format(b: &[u8]) -> Result<(u32, u16, Kind), String> {
    if b.len() < 16 { return Err("fmt chunk too short".into()); }
    let mut code = u16at(b, 0);
    let (ch, rate, bits) = (u16at(b, 2), u32at(b, 4), u16at(b, 14));
    // EXTENSIBLE: the real format code is the sub-format GUID's first two bytes (bits is the container size)
    if code == 0xFFFE { if b.len() < 40 { return Err("extensible fmt chunk too short".into()); } code = u16at(b, 24); }
    if ch == 0 || rate == 0 { return Err("no channels or no rate".into()); }
    let kind = match (code, (bits as usize + 7) / 8) {
        (1, 1) => Kind::U8,
        (1, 2) => Kind::I16,
        (1, 3) => Kind::I24,
        (1, 4) => Kind::I32,
        (3, 4) => Kind::F32,
        (3, 8) => Kind::F64,
        _ => return Err(format!("unsupported sample format {code:#06x}, {bits} bit")),
    };
    Ok((rate, ch, kind))
}

/// LIST/INFO-style sub-chunks (four-character id, 32-bit size, text, padded to even) into (id, text).
fn info_items(b: &[u8], pad: bool, out: &mut Vec<([u8; 4], String)>) {
    let mut p = 0usize;
    while p + 8 <= b.len() {
        let id: [u8; 4] = b[p..p + 4].try_into().unwrap();
        let n = u32at(b, p + 4) as usize;
        let v0 = p + 8;
        let Some(v1) = v0.checked_add(n).filter(|&e| e <= b.len()) else { break };
        out.push((id, text(&b[v0..v1])));
        p = v1 + (pad && n & 1 == 1) as usize;
    }
}

/// Tag text: up to the first NUL, UTF-8 when it is, Latin-1 otherwise.
fn text(b: &[u8]) -> String {
    let b = &b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())];
    match std::str::from_utf8(b) { Ok(s) => s.to_string(), Err(_) => b.iter().map(|&c| c as char).collect() }
}

const TAG_MAX: u64 = 1 << 20; // a LIST chunk read for tags (INFO text is small)

fn parse(path: &Path, want_tags: bool) -> Result<Layout, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let mut h = [0u8; 40];
    f.read_exact(&mut h[..12]).map_err(|_| "file too short".to_string())?;
    let mut fmt: Option<(u32, u16, Kind)> = None;
    let mut data: Option<(u64, u64)> = None; // (offset, bytes)
    let (mut id3, mut info) = (Vec::new(), Vec::new());
    let riff = &h[8..12] == b"WAVE" && matches!(&h[..4], b"RF64" | b"BW64" | b"RIFF");
    if riff {
        let rf64 = &h[..4] != b"RIFF";
        let mut ds64_data: Option<u64> = None;
        let mut table: Vec<([u8; 4], u64)> = Vec::new();
        let mut pos = 12u64;
        while pos.saturating_add(8) <= len {
            let Some(hd) = read_at(&mut f, pos, 8).filter(|b| b.len() == 8) else { break };
            let id: [u8; 4] = hd[..4].try_into().unwrap();
            let sz32 = u32at(&hd, 4);
            let body = pos + 8;
            let left = len - body;
            let mut size = sz32 as u64;
            if sz32 == u32::MAX {
                // RF64: the real size is in ds64 (data) or its table (any other chunk); a stream still being
                // written (no ds64, or a zero size) runs to the end of the file
                size = if &id == b"data" { ds64_data.filter(|&s| s > 0).unwrap_or(left) }
                       else { table.iter().find(|t| t.0 == id).map(|t| t.1).unwrap_or(left) };
            }
            match &id {
                b"ds64" if rf64 => {
                    let b = read_at(&mut f, body, size.min(1 << 16)).unwrap_or_default();
                    if b.len() < 24 { return Err("ds64 chunk too short".into()); }
                    ds64_data = Some(u64at(&b, 8));
                    if b.len() >= 28 {
                        let n = u32at(&b, 24) as usize;
                        for e in b[28..].chunks_exact(12).take(n) { table.push((e[..4].try_into().unwrap(), u64at(e, 4))); }
                    }
                }
                b"fmt " => fmt = Some(format(&read_at(&mut f, body, size.min(256)).unwrap_or_default())?),
                b"data" if data.is_none() => {
                    data = Some((body, size.min(left)));
                    if !want_tags || size >= left { break; }
                }
                b"LIST" if want_tags && size >= 4 => {
                    let b = read_at(&mut f, body, size.min(TAG_MAX)).unwrap_or_default();
                    if b.len() >= 4 && &b[..4] == b"INFO" { info_items(&b[4..], true, &mut info); }
                }
                b"id3 " | b"ID3 " if want_tags => id3.push(body),
                _ => {}
            }
            let Some(next) = body.checked_add(size).and_then(|e| e.checked_add(size & 1)) else { break };
            pos = next;
        }
    } else {
        f.read_exact(&mut h[12..40]).map_err(|_| "not an RF64 or Wave64 file".to_string())?;
        if !(guid_is(&h[..16], b"riff", &TAIL_RIFF) && guid_is(&h[24..40], b"wave", &TAIL_A)) { return Err("not an RF64 or Wave64 file".into()); }
        let mut pos = 40u64;
        while pos.saturating_add(24) <= len {
            let Some(hd) = read_at(&mut f, pos, 24).filter(|b| b.len() == 24) else { break };
            let size = u64at(&hd, 16); // includes this 24-byte header
            if size < 24 { break; }
            let (body, bsize) = (pos + 24, size - 24);
            let left = len - body;
            let g = &hd[..16];
            if guid_is(g, b"fmt ", &TAIL_A) {
                fmt = Some(format(&read_at(&mut f, body, bsize.min(256)).unwrap_or_default())?);
            } else if guid_is(g, b"data", &TAIL_A) && data.is_none() {
                data = Some((body, bsize.min(left)));
                if !want_tags || bsize >= left { break; }
            } else if want_tags && guid_is(g, b"list", &TAIL_LIST) {
                let b = read_at(&mut f, body, bsize.min(TAG_MAX)).unwrap_or_default();
                if b.len() >= 4 && &b[..4] == b"INFO" { info_items(&b[4..], true, &mut info); }
            } else if want_tags && g == SUMMARY_LIST {
                // a count, then (four-character id, 32-bit size, text) entries
                let b = read_at(&mut f, body, bsize.min(TAG_MAX)).unwrap_or_default();
                if b.len() >= 4 { info_items(&b[4..], false, &mut info); }
            } else if want_tags && (&g[..4] == b"id3 " || &g[..4] == b"ID3 ") && (g[4..] == TAIL_A || g[4..] == TAIL_RIFF) {
                id3.push(body);
            }
            let Some(next) = pos.checked_add(size).and_then(|e| e.checked_add((8 - size % 8) % 8)) else { break };
            pos = next;
        }
    }
    let (rate, ch, kind) = fmt.ok_or("no fmt chunk")?;
    let (data, bytes) = data.ok_or("no data chunk")?;
    let frames = bytes / (ch as u64 * kind.bytes() as u64);
    Ok(Layout { rate, ch, kind, data, frames, id3, info })
}

struct Pcm { f: File, rate: u32, ch: u16, kind: Kind, left: u64, chunk: usize, buf: Vec<u8> }

impl Stream for Pcm {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.ch }
    fn bits(&self) -> u16 { match self.kind { Kind::F32 | Kind::F64 => 0, k => 8 * k.bytes() as u16 } }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        if self.left == 0 { return false; }
        let stride = self.ch as usize * self.kind.bytes();
        let want = self.left.min(self.chunk as u64) as usize;
        let need = want * stride;
        self.buf.resize(need, 0);
        let mut got = 0;
        while got < need {
            match self.f.read(&mut self.buf[got..need]) {
                Ok(0) => break,
                Ok(k) => got += k,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let n = got / stride;
        // a short read is the end of a truncated file
        self.left = if n < want { 0 } else { self.left - n as u64 };
        if n == 0 { return false; }
        let b = &self.buf[..n * stride];
        out.reserve(n * self.ch as usize);
        match self.kind {
            Kind::U8 => out.extend(b.iter().map(|&x| (x as i32 - 128) as f32 * (1.0 / 128.0))),
            Kind::I16 => out.extend(b.chunks_exact(2).map(|x| i16::from_le_bytes([x[0], x[1]]) as f32 * (1.0 / 32768.0))),
            Kind::I24 => out.extend(b.chunks_exact(3).map(|x| (i32::from_le_bytes([0, x[0], x[1], x[2]]) >> 8) as f32 * (1.0 / 8388608.0))),
            Kind::I32 => out.extend(b.chunks_exact(4).map(|x| i32::from_le_bytes([x[0], x[1], x[2], x[3]]) as f32 * (1.0 / 2147483648.0))),
            Kind::F32 => out.extend(b.chunks_exact(4).map(|x| f32::from_le_bytes([x[0], x[1], x[2], x[3]]))),
            Kind::F64 => out.extend(b.chunks_exact(8).map(|x| f64::from_le_bytes(x.try_into().unwrap()) as f32)),
        }
        true
    }
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let l = parse(path, false)?;
    let start = if at > 0.0 { ((at * l.rate as f64).round() as u64).min(l.frames) } else { 0 };
    let stride = l.ch as u64 * l.kind.bytes() as u64;
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    f.seek(SeekFrom::Start(l.data + start * stride)).map_err(|e| e.to_string())?;
    // ~16k frames per read, fewer when frames are wide (many channels), so a read stays near 1 MB at most
    let chunk = (16384usize).min(((1usize << 20) / stride as usize).max(1));
    let s = Pcm { f, rate: l.rate, ch: l.ch, kind: l.kind, left: l.frames - start, chunk, buf: Vec::new() };
    Ok((Box::new(s), start))
}

pub fn probe(path: &Path) -> Option<Info> {
    let l = parse(path, true).ok()?;
    let mut i = Info { secs: l.frames as f64 / l.rate as f64, ..Default::default() };
    for &off in &l.id3 { tags::id3v2_at(path, off, &mut i); }
    for (id, v) in &l.info {
        let key = match id {
            b"INAM" => "title",
            b"IART" => "artist",
            b"IPRD" => "album",
            b"ICRD" => "date",
            b"IGNR" => "genre",
            b"ITRK" | b"IPRT" => "tracknumber",
            _ => continue,
        };
        tags::set(&mut i, key, v);
    }
    Some(i)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str, b: &[u8]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("grovr_wav64_{}_{name}", std::process::id()));
        std::fs::write(&p, b).unwrap();
        p
    }
    fn fmt16(code: u16, ch: u16, rate: u32, bits: u16) -> Vec<u8> {
        let ba = ch * bits / 8;
        let mut v = Vec::new();
        v.extend(code.to_le_bytes()); v.extend(ch.to_le_bytes()); v.extend(rate.to_le_bytes());
        v.extend((rate * ba as u32).to_le_bytes()); v.extend(ba.to_le_bytes()); v.extend(bits.to_le_bytes());
        v
    }
    fn w64_chunk(cc: &[u8; 4], tail: &[u8; 12], body: &[u8]) -> Vec<u8> {
        let mut v = cc.to_vec(); v.extend(tail); v.extend((body.len() as u64 + 24).to_le_bytes()); v.extend(body);
        while v.len() % 8 != 0 { v.push(0); }
        v
    }

    #[test]
    fn rf64_odd_u8_with_info_after_data() {
        // RF64, mono 8-bit, 3 frames (odd data, padded), data size only in ds64, LIST/INFO after the data
        let samples = [0u8, 128, 255];
        let mut ds64 = Vec::new();
        ds64.extend(0u64.to_le_bytes()); ds64.extend(3u64.to_le_bytes()); ds64.extend(3u64.to_le_bytes()); ds64.extend(0u32.to_le_bytes());
        let mut list = b"INFO".to_vec();
        list.extend(b"INAM"); list.extend(5u32.to_le_bytes()); list.extend(b"Song\0\0");
        list.extend(b"ITRK"); list.extend(2u32.to_le_bytes()); list.extend(b"7\0");
        let mut f = b"RF64".to_vec(); f.extend(u32::MAX.to_le_bytes()); f.extend(b"WAVE");
        f.extend(b"ds64"); f.extend((ds64.len() as u32).to_le_bytes()); f.extend(&ds64);
        let fm = fmt16(1, 1, 8000, 8);
        f.extend(b"fmt "); f.extend((fm.len() as u32).to_le_bytes()); f.extend(&fm);
        f.extend(b"data"); f.extend(u32::MAX.to_le_bytes()); f.extend(samples); f.push(0);
        f.extend(b"LIST"); f.extend((list.len() as u32).to_le_bytes()); f.extend(&list);
        let p = tmp("a.rf64", &f);
        assert!(sniff(&p));
        let i = probe(&p).unwrap();
        assert_eq!((i.title.as_str(), i.track), ("Song", 7));
        assert_eq!(i.secs, 3.0 / 8000.0);
        let (mut s, at) = open(&p, 0.0).unwrap();
        let mut v = Vec::new();
        while s.read(&mut v) {}
        assert_eq!((at, v), (0, vec![-1.0, 0.0, 127.0 / 128.0]));
        let (_, at) = open(&p, 1.0).unwrap();
        assert_eq!(at, 3);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn w64_stereo16_seek_and_truncation() {
        let mut pcm = Vec::new();
        for k in 0..100i16 { pcm.extend((k * 100).to_le_bytes()); pcm.extend((-k).to_le_bytes()); }
        let mut body = w64_chunk(b"fmt ", &TAIL_A, &fmt16(1, 2, 100, 16));
        body.extend(w64_chunk(b"data", &TAIL_A, &pcm));
        let mut f = b"riff".to_vec(); f.extend(TAIL_RIFF); f.extend((body.len() as u64 + 40).to_le_bytes());
        f.extend(b"wave"); f.extend(TAIL_A); f.extend(&body);
        let p = tmp("b.w64", &f);
        assert!(sniff(&p));
        assert_eq!(probe(&p).unwrap().secs, 1.0);
        let (mut s, at) = open(&p, 0.505).unwrap();
        assert_eq!(at, 51); // round(50.5)
        let mut v = Vec::new();
        assert!(s.read(&mut v));
        assert_eq!(&v[..2], &[5100.0 / 32768.0, -51.0 / 32768.0]);
        // cut mid-frame: whole frames only, then the end
        let q = tmp("c.w64", &f[..f.len() - 3]);
        let (mut s, _) = open(&q, 0.0).unwrap();
        let mut v = Vec::new();
        while s.read(&mut v) {}
        assert_eq!(v.len(), 99 * 2);
        for p in [p, q] { let _ = std::fs::remove_file(p); }
    }

    #[test]
    fn garbage_is_an_error() {
        let p = tmp("d.rf64", b"RF64\xff\xff\xff\xffWAVEds64\x01\x00\x00\x00");
        assert!(open(&p, 0.0).is_err());
        assert!(probe(&p).is_none());
        let _ = std::fs::remove_file(p);
    }

    /// WAV64_DIR=<folder>: probes, sniffs and fully reads every file in it (run with --ignored --nocapture).
    #[test]
    #[ignore]
    fn probe_dir() {
        let Ok(d) = std::env::var("WAV64_DIR") else { return };
        let mut names: Vec<_> = std::fs::read_dir(d).unwrap().flatten().map(|e| e.path()).collect();
        names.sort();
        for p in names {
            let t = std::time::Instant::now();
            let n = match open(&p, 0.0) { Ok((mut s, _)) => { let mut v = Vec::new(); let mut n = 0; while { v.clear(); s.read(&mut v) } { n += v.len(); } format!("{n} samples") } Err(e) => format!("err: {e}") };
            let i = probe(&p);
            let i = i.map(|i| format!("secs={} title={:?} artist={:?} album={:?} year={:?} track={} art={:?}", i.secs, i.title, i.artist, i.album, i.year, i.track, i.art.map(|a| a.len()))).unwrap_or("probe: None".into());
            println!("{:<18} sniff={:<5} {} | {} ({:?})", p.file_name().unwrap().to_string_lossy(), sniff(&p), n, i, t.elapsed());
        }
    }
}
