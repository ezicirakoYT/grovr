//! An MP4 / M4A / M4B reader for the first audio track: the sample tables (stsz/stz2, stsc, stco/co64), the
//! esds decoder config, the edit list and the iTunes tags (ilst, with the iTunSMPB gapless info and freeform
//! ReplayGain). Everything comes from the moov box, read whole; samples are then read straight from the file.
use super::super::{tags, Info};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

pub struct Track {
    /// sample entry type: mp4a, alac, Opus …
    pub format: [u8; 4],
    /// the esds objectTypeIndication (0x40 MPEG-4 audio, 0x66–0x68 MPEG-2 AAC)
    pub oti: u8,
    pub asc: Vec<u8>,
    pub timescale: u32,
    pub sample_rate: u32,
    pub channels: u16,
    pub offsets: Vec<u64>,
    pub sizes: Vec<u32>,
    /// the first non-empty edit: (media time in the track's timescale, duration in the movie's timescale)
    pub edit: Option<(i64, u64)>,
}

pub struct Mp4 {
    pub track: Option<Track>,
    pub movie_timescale: u32,
    pub info: Info,
    /// iTunSMPB: (priming, padding, original length), in output samples
    pub smpb: Option<(u64, u64, u64)>,
}

fn be16(b: &[u8], o: usize) -> u16 { b.get(o..o + 2).map_or(0, |s| u16::from_be_bytes([s[0], s[1]])) }
fn be32(b: &[u8], o: usize) -> u32 { b.get(o..o + 4).map_or(0, |s| u32::from_be_bytes([s[0], s[1], s[2], s[3]])) }
fn be64(b: &[u8], o: usize) -> u64 { b.get(o..o + 8).map_or(0, |s| u64::from_be_bytes(s.try_into().unwrap())) }

/// The child boxes in b: (type, payload).
fn boxes(b: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut v = Vec::new();
    let mut at = 0usize;
    while at + 8 <= b.len() {
        let mut size = be32(b, at) as u64;
        let kind: [u8; 4] = b[at + 4..at + 8].try_into().unwrap();
        let mut hdr = 8u64;
        if size == 1 { if at + 16 > b.len() { break; } size = be64(b, at + 8); hdr = 16; }
        if size == 0 { size = (b.len() - at) as u64; }
        if size < hdr || at as u64 + size > b.len() as u64 { break; }
        v.push((kind, &b[at + hdr as usize..at + size as usize]));
        at += size as usize;
    }
    v
}
fn child<'a>(b: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> { boxes(b).into_iter().find(|x| &x.0 == name).map(|x| x.1) }

/// An MPEG-4 descriptor's length (up to 4 bytes of 7 bits).
fn desc_len(b: &[u8], at: &mut usize) -> usize {
    let mut n = 0usize;
    for _ in 0..4 {
        let Some(&c) = b.get(*at) else { return 0 };
        *at += 1;
        n = (n << 7) | (c & 0x7F) as usize;
        if c & 0x80 == 0 { break; }
    }
    n
}

/// (objectTypeIndication, DecoderSpecificInfo) from an esds payload.
fn esds(b: &[u8]) -> Option<(u8, Vec<u8>)> {
    let mut at = 4; // version, flags
    if *b.get(at)? != 3 { return None; }
    at += 1;
    desc_len(b, &mut at);
    at += 2;
    let flags = *b.get(at)?;
    at += 1;
    if flags & 0x80 != 0 { at += 2; }
    if flags & 0x40 != 0 { at += 1 + *b.get(at)? as usize; }
    if flags & 0x20 != 0 { at += 2; }
    if *b.get(at)? != 4 { return None; }
    at += 1;
    let dlen = desc_len(b, &mut at);
    let dstart = at;
    let oti = *b.get(at)?;
    at += 13;
    let mut asc = Vec::new();
    if at < dstart + dlen && b.get(at) == Some(&5) {
        at += 1;
        let n = desc_len(b, &mut at);
        asc = b.get(at..at + n)?.to_vec();
    }
    Some((oti, asc))
}

fn sample_entry(stsd: &[u8]) -> Option<([u8; 4], u16, u32, Option<(u8, Vec<u8>)>)> {
    // version/flags, entry count, then the first entry box
    let entries = boxes(stsd.get(8..)?);
    let (format, e) = entries.into_iter().next()?;
    let version = be16(e, 8);
    let channels = be16(e, 16);
    let rate = be32(e, 24) >> 16;
    let skip = 28 + match version { 1 => 16, 2 => 36, _ => 0 };
    let kids = e.get(skip..).unwrap_or(&[]);
    let mut es = child(kids, b"esds").and_then(esds);
    if es.is_none() { if let Some(w) = child(kids, b"wave") { es = child(w, b"esds").and_then(esds); } }
    Some((format, channels, rate, es))
}

fn track(trak: &[u8]) -> Option<Track> {
    let mdia = child(trak, b"mdia")?;
    let hdlr = child(mdia, b"hdlr")?;
    if hdlr.get(8..12)? != b"soun" { return None; }
    let mdhd = child(mdia, b"mdhd")?;
    let timescale = if mdhd.first() == Some(&1) { be32(mdhd, 20) } else { be32(mdhd, 12) };
    let stbl = child(child(mdia, b"minf")?, b"stbl")?;
    let (format, channels, sample_rate, es) = sample_entry(child(stbl, b"stsd")?)?;
    let (oti, asc) = es.unwrap_or((0, Vec::new()));
    // sizes
    let mut sizes: Vec<u32> = Vec::new();
    if let Some(stsz) = child(stbl, b"stsz") {
        let fixed = be32(stsz, 4);
        let n = be32(stsz, 8) as usize;
        if n > 50_000_000 { return None; }
        if fixed != 0 { sizes = vec![fixed; n]; } else {
            let n = n.min(stsz.len().saturating_sub(12) / 4);
            sizes = (0..n).map(|i| be32(stsz, 12 + 4 * i)).collect();
        }
    } else if let Some(stz2) = child(stbl, b"stz2") {
        let field = stz2.get(7).copied().unwrap_or(0) as usize;
        let n = (be32(stz2, 8) as usize).min(50_000_000);
        for i in 0..n {
            let v = match field {
                4 => { let byte = stz2.get(12 + i / 2).copied().unwrap_or(0); (if i % 2 == 0 { byte >> 4 } else { byte & 15 }) as u32 }
                8 => stz2.get(12 + i).copied().unwrap_or(0) as u32,
                16 => be16(stz2, 12 + 2 * i) as u32,
                _ => 0,
            };
            sizes.push(v);
        }
    }
    // chunk offsets
    let chunks: Vec<u64> = if let Some(stco) = child(stbl, b"stco") {
        let n = (be32(stco, 4) as usize).min(stco.len().saturating_sub(8) / 4);
        (0..n).map(|i| be32(stco, 8 + 4 * i) as u64).collect()
    } else if let Some(co64) = child(stbl, b"co64") {
        let n = (be32(co64, 4) as usize).min(co64.len().saturating_sub(8) / 8);
        (0..n).map(|i| be64(co64, 8 + 8 * i)).collect()
    } else { Vec::new() };
    // sample → chunk
    let stsc = child(stbl, b"stsc").unwrap_or(&[]);
    let ne = (be32(stsc, 4) as usize).min(stsc.len().saturating_sub(8) / 12);
    let runs: Vec<(u32, u32)> = (0..ne).map(|i| (be32(stsc, 8 + 12 * i), be32(stsc, 12 + 12 * i))).collect();
    let mut offsets = Vec::with_capacity(sizes.len());
    let mut s = 0usize;
    'outer: for (ci, &off) in chunks.iter().enumerate() {
        let c1 = ci as u32 + 1;
        let per = runs.iter().rev().find(|r| r.0 <= c1).map_or(0, |r| r.1) as usize;
        let mut o = off;
        for _ in 0..per {
            if s >= sizes.len() { break 'outer; }
            offsets.push(o);
            o += sizes[s] as u64;
            s += 1;
        }
    }
    sizes.truncate(offsets.len());
    // edit list
    let mut edit = None;
    if let Some(elst) = child(trak, b"edts").and_then(|e| child(e, b"elst")) {
        let v1 = elst.first() == Some(&1);
        let n = be32(elst, 4) as usize;
        let sz = if v1 { 20 } else { 12 };
        for i in 0..n {
            let at = 8 + i * sz;
            if at + sz > elst.len() { break; }
            let (dur, mt) = if v1 { (be64(elst, at), be64(elst, at + 8) as i64) } else { (be32(elst, at) as u64, be32(elst, at + 4) as i32 as i64) };
            if mt == -1 { continue; }
            edit = Some((mt, dur));
            break;
        }
    }
    Some(Track { format, oti, asc, timescale, sample_rate, channels, offsets, sizes, edit })
}

/// One tag by name (a freeform ---- item's, or a QuickTime metadata key's).
fn named(m: &mut Mp4, name: &str, v: &str, val: &[u8], ty: u32) {
    let name = name.strip_prefix("com.apple.quicktime.").unwrap_or(name);
    let i = &mut m.info;
    match name.to_ascii_lowercase().as_str() {
        "itunsmpb" => {
            let f: Vec<u64> = v.split_whitespace().filter_map(|x| u64::from_str_radix(x, 16).ok()).collect();
            if f.len() >= 4 { m.smpb = Some((f[1], f[2], f[3])); }
        }
        "displayname" | "title" => tags::set(i, "title", v),
        "album_artist" | "albumartist" | "album artist" => tags::set(i, "albumartist", v),
        "creationdate" | "date" | "year" => tags::set(i, "date", v),
        "track" | "tracknumber" => if ty == 21 && val.len() >= 4 { if i.track == 0 { i.track = be32(val, val.len() - 4) } } else { tags::set(i, "track", v) },
        "disc" | "discnumber" => tags::set(i, "disc", v),
        "artwork" => if i.art.is_none() && !val.is_empty() { i.art = Some(val.to_vec()) },
        n => tags::set(i, n, v),
    }
}

/// The ilst items; `keys` names them when the meta box is QuickTime's (items typed by key index).
fn ilst(b: &[u8], m: &mut Mp4, keys: &[String]) {
    for (kind, item) in boxes(b) {
        let idx = u32::from_be_bytes(kind) as usize;
        if !keys.is_empty() && idx >= 1 && idx <= keys.len() {
            if let Some(d) = boxes(item).into_iter().find(|x| &x.0 == b"data").map(|x| x.1) {
                if d.len() >= 8 {
                    let ty = be32(d, 0) & 0xFF_FFFF;
                    let v = String::from_utf8_lossy(&d[8..]).trim_end_matches('\0').to_string();
                    named(m, &keys[idx - 1].clone(), &v, &d[8..], ty);
                }
            }
            continue;
        }
        let datas: Vec<&[u8]> = boxes(item).into_iter().filter(|x| &x.0 == b"data").map(|x| x.1).collect();
        let Some(d) = datas.first() else { continue };
        if d.len() < 8 { continue; }
        let ty = be32(d, 0) & 0xFF_FFFF;
        let val = &d[8..];
        let text = || String::from_utf8_lossy(val).trim_end_matches('\0').to_string();
        let i = &mut m.info;
        match &kind {
            b"\xa9nam" => tags::set(i, "title", &text()),
            b"\xa9ART" => tags::set(i, "artist", &text()),
            b"\xa9alb" => tags::set(i, "album", &text()),
            b"aART" => tags::set(i, "albumartist", &text()),
            b"\xa9day" => tags::set(i, "date", &text()),
            b"trkn" => if val.len() >= 4 && i.track == 0 { i.track = be16(val, 2) as u32 },
            b"disk" => if val.len() >= 4 && i.disc == 0 { i.disc = be16(val, 2) as u32 },
            b"\xa9gen" => tags::set(i, "genre", &text()),
            // iTunes' older numbered genre: ID3's list, counted from 1 (the scanner names "(n)")
            b"gnre" => if val.len() >= 2 && be16(val, 0) > 0 { tags::set(i, "genre", &format!("({})", be16(val, 0) - 1)) },
            b"covr" => if i.art.is_none() && (ty == 13 || ty == 14 || ty == 0 || ty == 27) && !val.is_empty() { i.art = Some(val.to_vec()) },
            b"----" => {
                let name = boxes(item).into_iter().find(|x| &x.0 == b"name").map(|x| String::from_utf8_lossy(x.1.get(4..).unwrap_or(&[])).to_string()).unwrap_or_default();
                let v = text();
                named(m, &name, &v, val, ty);
            }
            _ => {}
        }
    }
}

/// Reads the moov box of an MP4 file (None: not an MP4, or no moov).
pub fn read(f: &mut File) -> Option<Mp4> {
    let end = f.metadata().ok()?.len();
    let mut at = 0u64;
    let mut first = true;
    while at + 8 <= end {
        f.seek(SeekFrom::Start(at)).ok()?;
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8]).ok()?;
        let mut size = u32::from_be_bytes(h[..4].try_into().unwrap()) as u64;
        let kind: [u8; 4] = h[4..8].try_into().unwrap();
        let mut hdr = 8;
        if size == 1 { f.read_exact(&mut h[8..16]).ok()?; size = u64::from_be_bytes(h[8..16].try_into().unwrap()); hdr = 16; }
        if size == 0 { size = end - at; }
        if size < hdr { return None; }
        if first && !matches!(&kind, b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"pnot" | b"uuid") { return None; }
        first = false;
        if &kind == b"moov" {
            let len = (size - hdr).min(end - at - hdr);
            if len > 512 << 20 { return None; }
            let mut b = vec![0u8; len as usize];
            f.read_exact(&mut b).ok()?;
            return Some(parse_moov(&b));
        }
        at += size;
    }
    None
}

fn parse_moov(b: &[u8]) -> Mp4 {
    let mut m = Mp4 { track: None, movie_timescale: 0, info: Info::default(), smpb: None };
    for (kind, p) in boxes(b) {
        match &kind {
            b"mvhd" => m.movie_timescale = if p.first() == Some(&1) { be32(p, 20) } else { be32(p, 12) },
            b"trak" => if m.track.is_none() { m.track = track(p) },
            b"udta" => {
                if let Some(meta) = child(p, b"meta") {
                    // meta is a full box (4 bytes of version/flags) in MP4, a plain one in QuickTime
                    let kids = if boxes(meta).iter().any(|x| &x.0 == b"hdlr" || &x.0 == b"ilst") { meta } else { meta.get(4..).unwrap_or(&[]) };
                    if let Some(l) = child(kids, b"ilst") { ilst(l, &mut m, &keys(kids)); }
                }
            }
            b"meta" => {
                let kids = meta_kids(p);
                if let Some(l) = child(kids, b"ilst") { ilst(l, &mut m, &keys(kids)); }
            }
            _ => {}
        }
    }
    m
}

/// QuickTime metadata key names (meta/keys), in order.
fn keys(meta: &[u8]) -> Vec<String> {
    let Some(k) = child(meta, b"keys") else { return Vec::new() };
    let n = be32(k, 4) as usize;
    let mut v = Vec::new();
    let mut at = 8;
    for _ in 0..n.min(1000) {
        let size = be32(k, at) as usize;
        if size < 8 || at + size > k.len() { break; }
        v.push(String::from_utf8_lossy(&k[at + 8..at + size]).to_string());
        at += size;
    }
    v
}

fn meta_kids(meta: &[u8]) -> &[u8] {
    if boxes(meta).iter().any(|x| &x.0 == b"hdlr" || &x.0 == b"ilst") { meta } else { meta.get(4..).unwrap_or(&[]) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn garbage_boxes() {
        let mut x = 0x9E37_79B9u32;
        for len in [0usize, 3, 8, 17, 100, 5000] {
            let d: Vec<u8> = (0..len).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect();
            let _ = parse_moov(&d);
            let _ = esds(&d);
            let _ = sample_entry(&d);
            let _ = track(&d);
        }
    }
}
